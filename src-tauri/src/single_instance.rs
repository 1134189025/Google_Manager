use std::path::Path;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::fs::{self, File, OpenOptions};
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::thread::{self, JoinHandle};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::thread::{self, JoinHandle};
#[cfg(windows)]
use std::time::{Duration, Instant};

pub enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    ExistingNotified,
}

/// 托管单实例守护句柄，确保退出事件时可主动释放系统锁（兼容更新后重启）
pub struct SingleInstanceState(Mutex<Option<SingleInstanceGuard>>);

impl SingleInstanceState {
    pub fn new(guard: SingleInstanceGuard) -> Self {
        Self(Mutex::new(Some(guard)))
    }

    pub fn release(&self) {
        if let Ok(mut slot) = self.0.lock() {
            let _ = slot.take();
        }
    }
}

fn strip_ascii_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value.len() < prefix.len() {
        return None;
    }
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&value[prefix.len()..])
    } else {
        None
    }
}

pub(crate) fn normalize_instance_path(raw: &str, is_windows: bool) -> String {
    let trimmed = raw.trim();
    if is_windows {
        let replaced = trimmed.replace('/', "\\");
        let mut norm =
            if let Some(rest) = strip_ascii_prefix_ignore_case(&replaced, "\\\\?\\UNC\\") {
                format!("\\\\{}", rest)
            } else if let Some(rest) = strip_ascii_prefix_ignore_case(&replaced, "\\\\?\\") {
                rest.to_string()
            } else {
                replaced
            };
        while norm.ends_with('\\') {
            let is_drive_root = norm.len() == 3
                && norm.as_bytes()[0].is_ascii_alphabetic()
                && norm.as_bytes()[1] == b':';
            let is_unc_root = norm == "\\\\";
            if is_drive_root || is_unc_root {
                break;
            }
            norm.pop();
        }
        norm.to_lowercase()
    } else {
        let mut norm = trimmed.to_string();
        while norm.len() > 1 && norm.ends_with('/') {
            norm.pop();
        }
        norm
    }
}

pub(crate) fn instance_key(data_dir: &Path) -> String {
    let resolved = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let norm = normalize_instance_path(&resolved.to_string_lossy(), cfg!(windows));
    let digest = Sha256::digest(norm.as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push_str(&format!("{:02x}", byte));
    }
    out
}

#[cfg(windows)]
mod platform {
    use super::*;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, ResetEvent, SetEvent, WaitForMultipleObjects,
        WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

    /// Win32 标准对象访问权限 `SYNCHRONIZE`，用于 `WaitForSingleObject` 等待事件
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_SLICE_MS: u32 = 25;
    const TAKEOVER_WAIT_BUDGET_MS: u64 = 3000;

    #[derive(Clone, Copy)]
    struct SendHandle(usize);

    impl SendHandle {
        fn from_raw(handle: HANDLE) -> Self {
            Self(handle as usize)
        }

        fn is_valid(self) -> bool {
            self.0 != 0
        }

        fn as_raw(self) -> HANDLE {
            self.0 as HANDLE
        }
    }

    pub struct SingleInstanceGuard {
        mutex_handle: SendHandle,
        wake_event: SendHandle,
        ack_event: SendHandle,
        stop_event: SendHandle,
        pid_file: Option<PathBuf>,
        worker: Option<JoinHandle<()>>,
    }

    impl SingleInstanceGuard {
        fn noop() -> Self {
            Self {
                mutex_handle: SendHandle(0),
                wake_event: SendHandle(0),
                ack_event: SendHandle(0),
                stop_event: SendHandle(0),
                pid_file: None,
                worker: None,
            }
        }

        #[allow(dead_code)]
        pub fn start_listening<F>(&mut self, on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
            self.start_listening_with_confirm(move || {
                on_activate();
                true
            });
        }

        pub fn start_listening_with_confirm<F>(&mut self, on_activate: F)
        where
            F: Fn() -> bool + Send + 'static,
        {
            if !self.wake_event.is_valid() || !self.stop_event.is_valid() || self.worker.is_some() {
                return;
            }
            let stop = self.stop_event;
            let wake = self.wake_event;
            let ack = self.ack_event;
            match thread::Builder::new()
                .name("single-instance-wake".into())
                .spawn(move || {
                    let handles = [stop.as_raw(), wake.as_raw()];
                    loop {
                        // SAFETY: 事件句柄在 worker 线程 join 之前不会被关闭
                        let wait = unsafe {
                            WaitForMultipleObjects(
                                handles.len() as u32,
                                handles.as_ptr(),
                                0,
                                INFINITE,
                            )
                        };
                        if wait == WAIT_OBJECT_0 {
                            break;
                        }
                        if wait == WAIT_OBJECT_0 + 1 {
                            // 主动复位以防外部预置 manual-reset 同名事件导致无限触发与单核空转
                            // SAFETY: wake 有效且在 worker join 之前不会关闭
                            if unsafe { ResetEvent(wake.as_raw()) } == 0 {
                                log::warn!("重置单实例唤醒事件失败，停止监听以避免空转");
                                break;
                            }
                            let confirmed = on_activate();
                            // SAFETY: stop 有效且在 worker join 之前不会关闭
                            let stopping =
                                unsafe { WaitForSingleObject(stop.as_raw(), 0) } == WAIT_OBJECT_0;
                            if stopping {
                                break;
                            }
                            if confirmed && ack.is_valid() {
                                // SAFETY: ack 有效且在 worker join 之前不会关闭
                                unsafe {
                                    SetEvent(ack.as_raw());
                                }
                            }
                            continue;
                        }
                        log::warn!("单实例唤醒监听异常退出，WaitForMultipleObjects={}", wait);
                        break;
                    }
                }) {
                Ok(handle) => self.worker = Some(handle),
                Err(err) => log::warn!("启动单实例唤醒监听线程失败: {}", err),
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if self.stop_event.is_valid() {
                // SAFETY: stop_event 有效且尚未关闭
                unsafe {
                    SetEvent(self.stop_event.as_raw());
                }
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            for slot in [
                &mut self.stop_event,
                &mut self.ack_event,
                &mut self.wake_event,
            ] {
                if slot.is_valid() {
                    let handle = *slot;
                    *slot = SendHandle(0);
                    // SAFETY: 监听线程已退出，句柄仅在此处关闭一次
                    unsafe {
                        CloseHandle(handle.as_raw());
                    }
                }
            }
            if let Some(pid_file) = self.pid_file.take() {
                remove_pid_file_if_owned(&pid_file, std::process::id());
            }
            // 最后释放互斥锁，确保旧监听线程与旧同名事件句柄均已彻底关闭后再允许新主实例接管
            if self.mutex_handle.is_valid() {
                let handle = self.mutex_handle;
                self.mutex_handle = SendHandle(0);
                // SAFETY: 监听线程已退出且事件句柄已关闭，互斥量句柄仅在此处关闭一次
                unsafe {
                    CloseHandle(handle.as_raw());
                }
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pid_file_path(data_dir: &Path) -> PathBuf {
        data_dir.join(".instance.pid")
    }

    fn read_pid_file(data_dir: &Path) -> Option<u32> {
        let content = fs::read_to_string(pid_file_path(data_dir)).ok()?;
        let pid = content.trim().parse::<u32>().ok()?;
        (pid != 0).then_some(pid)
    }

    fn write_pid_file(data_dir: &Path) -> PathBuf {
        let _ = fs::create_dir_all(data_dir);
        let path = pid_file_path(data_dir);
        if let Err(err) = fs::write(&path, format!("{}\n", std::process::id())) {
            log::warn!("写入单实例 PID 文件失败（{}）: {}", path.display(), err);
        }
        path
    }

    fn remove_pid_file_if_owned(path: &Path, expected_pid: u32) {
        if let Ok(content) = fs::read_to_string(path) {
            if content.trim().parse::<u32>().ok() == Some(expected_pid) {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn allow_primary_foreground(data_dir: &Path) {
        let target_pid = read_pid_file(data_dir).unwrap_or(ASFW_ANY);
        // SAFETY: AllowSetForegroundWindow 接受目标进程 PID 或 ASFW_ANY
        unsafe {
            AllowSetForegroundWindow(target_pid);
        }
    }

    fn signal_wake_event(wake_name: &[u16]) {
        // SAFETY: wake_name 以 0 结尾且在调用期间有效
        unsafe {
            let mut wake = OpenEventW(EVENT_MODIFY_STATE, 0, wake_name.as_ptr());
            if wake.is_null() {
                wake = CreateEventW(std::ptr::null(), 0, 0, wake_name.as_ptr());
            }
            if !wake.is_null() {
                SetEvent(wake);
                CloseHandle(wake);
            }
        }
    }

    fn open_or_create_ack_event(ack_name: &[u16]) -> HANDLE {
        // SAFETY: ack_name 以 0 结尾且在调用期间有效
        unsafe {
            let mut ack = OpenEventW(SYNCHRONIZE | EVENT_MODIFY_STATE, 0, ack_name.as_ptr());
            if ack.is_null() {
                ack = CreateEventW(std::ptr::null(), 0, 0, ack_name.as_ptr());
            }
            if !ack.is_null() {
                let _ = ResetEvent(ack);
            }
            ack
        }
    }

    fn init_primary(
        data_dir: &Path,
        mutex_handle: HANDLE,
        wake_name: &[u16],
        ack_name: &[u16],
    ) -> SingleInstanceOutcome {
        let pid_file = write_pid_file(data_dir);

        // SAFETY: wake_name 以 0 结尾且在调用期间有效
        let wake_event = unsafe { CreateEventW(std::ptr::null(), 0, 0, wake_name.as_ptr()) };
        if wake_event.is_null() {
            log::warn!("创建单实例唤醒事件失败，仅保留互斥锁保护");
            return SingleInstanceOutcome::Primary(SingleInstanceGuard {
                mutex_handle: SendHandle::from_raw(mutex_handle),
                wake_event: SendHandle(0),
                ack_event: SendHandle(0),
                stop_event: SendHandle(0),
                pid_file: Some(pid_file),
                worker: None,
            });
        }

        // 清除可能预置的信号态；若无修改权限则不启动监听线程，避免单核空转
        // SAFETY: wake_event 有效且尚未关闭
        if unsafe { ResetEvent(wake_event) } == 0 {
            log::warn!("重置单实例唤醒事件失败，跳过监听以避免空转，仅保留互斥锁保护");
            // SAFETY: wake_event 有效且仅在此关闭一次
            unsafe {
                CloseHandle(wake_event);
            }
            return SingleInstanceOutcome::Primary(SingleInstanceGuard {
                mutex_handle: SendHandle::from_raw(mutex_handle),
                wake_event: SendHandle(0),
                ack_event: SendHandle(0),
                stop_event: SendHandle(0),
                pid_file: Some(pid_file),
                worker: None,
            });
        }

        // SAFETY: stop_event 为匿名手动重置事件
        let stop_event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if stop_event.is_null() {
            log::warn!("创建单实例停止事件失败，仅保留互斥锁保护");
            // SAFETY: wake_event 有效且仅在此关闭一次
            unsafe {
                CloseHandle(wake_event);
            }
            return SingleInstanceOutcome::Primary(SingleInstanceGuard {
                mutex_handle: SendHandle::from_raw(mutex_handle),
                wake_event: SendHandle(0),
                ack_event: SendHandle(0),
                stop_event: SendHandle(0),
                pid_file: Some(pid_file),
                worker: None,
            });
        }

        // SAFETY: ack_name 以 0 结尾且在调用期间有效
        let mut ack_event = unsafe { CreateEventW(std::ptr::null(), 0, 0, ack_name.as_ptr()) };
        if !ack_event.is_null() && unsafe { ResetEvent(ack_event) } == 0 {
            log::warn!("重置单实例确认事件失败，忽略确认通道");
            // SAFETY: ack_event 有效且仅在此关闭一次
            unsafe {
                CloseHandle(ack_event);
            }
            ack_event = std::ptr::null_mut();
        }

        SingleInstanceOutcome::Primary(SingleInstanceGuard {
            mutex_handle: SendHandle::from_raw(mutex_handle),
            wake_event: SendHandle::from_raw(wake_event),
            ack_event: SendHandle::from_raw(ack_event),
            stop_event: SendHandle::from_raw(stop_event),
            pid_file: Some(pid_file),
            worker: None,
        })
    }

    fn notify_or_takeover_existing(
        data_dir: &Path,
        mutex_name: &[u16],
        wake_name: &[u16],
        ack_name: &[u16],
    ) -> SingleInstanceOutcome {
        allow_primary_foreground(data_dir);
        let ack_event = open_or_create_ack_event(ack_name);
        signal_wake_event(wake_name);

        let deadline = Instant::now() + Duration::from_millis(TAKEOVER_WAIT_BUDGET_MS);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let slice_ms = (remaining.as_millis().min(WAIT_SLICE_MS as u128) as u32).max(1);
            if !ack_event.is_null() {
                // SAFETY: ack_event 有效且尚未关闭
                let wait = unsafe { WaitForSingleObject(ack_event, slice_ms) };
                if wait == WAIT_OBJECT_0 {
                    // SAFETY: ack_event 有效且仅在此关闭一次
                    unsafe {
                        CloseHandle(ack_event);
                    }
                    return SingleInstanceOutcome::ExistingNotified;
                }
                if wait != WAIT_TIMEOUT {
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(WAIT_SLICE_MS as u64));
                    if !sleep_for.is_zero() {
                        thread::sleep(sleep_for);
                    }
                }
            } else {
                thread::sleep(remaining.min(Duration::from_millis(WAIT_SLICE_MS as u64)));
            }

            // SAFETY: mutex_name 以 0 结尾且在调用期间有效
            let retry = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
            if !retry.is_null() {
                // SAFETY: 紧跟 CreateMutexW 读取线程最后错误码
                if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
                    if !ack_event.is_null() {
                        // SAFETY: ack_event 有效且仅在此关闭一次
                        unsafe {
                            CloseHandle(ack_event);
                        }
                    }
                    log::info!("原主实例退出期间释放单实例锁，当前进程接管为主实例");
                    return init_primary(data_dir, retry, wake_name, ack_name);
                }
                // SAFETY: retry 为刚返回的有效句柄
                unsafe {
                    CloseHandle(retry);
                }
            } else {
                // SAFETY: 紧跟 CreateMutexW 读取线程最后错误码
                if unsafe { GetLastError() } == ERROR_ACCESS_DENIED {
                    if !ack_event.is_null() {
                        // SAFETY: ack_event 有效且仅在此关闭一次
                        unsafe {
                            CloseHandle(ack_event);
                        }
                    }
                    return SingleInstanceOutcome::ExistingNotified;
                }
            }
        }

        if !ack_event.is_null() {
            // SAFETY: ack_event 有效且仅在此关闭一次
            unsafe {
                CloseHandle(ack_event);
            }
        }
        SingleInstanceOutcome::ExistingNotified
    }

    pub fn acquire(data_dir: &Path) -> SingleInstanceOutcome {
        let key = super::instance_key(data_dir);
        let mutex_name = wide(&format!("Local\\GoogleManager.SingleInstance.Mutex.{}", key));
        let wake_name = wide(&format!("Local\\GoogleManager.SingleInstance.Wake.{}", key));
        let ack_name = wide(&format!("Local\\GoogleManager.SingleInstance.Ack.{}", key));

        // SAFETY: mutex_name 以 0 结尾且在调用期间有效
        let mutex_handle = unsafe { CreateMutexW(std::ptr::null(), 0, mutex_name.as_ptr()) };
        if mutex_handle.is_null() {
            // SAFETY: 紧跟 CreateMutexW 读取线程最后错误码
            let err = unsafe { GetLastError() };
            if err == ERROR_ACCESS_DENIED {
                log::info!("单实例互斥量访问被拒绝（可能已有高权限实例运行），尝试唤醒已有实例");
                allow_primary_foreground(data_dir);
                signal_wake_event(&wake_name);
                return SingleInstanceOutcome::ExistingNotified;
            }
            log::warn!("创建单实例互斥量失败（GetLastError={}），退化为允许启动", err);
            return SingleInstanceOutcome::Primary(SingleInstanceGuard::noop());
        }

        // SAFETY: 紧跟 CreateMutexW 读取线程最后错误码
        let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already_exists {
            // SAFETY: mutex_handle 为刚返回的有效句柄
            unsafe {
                CloseHandle(mutex_handle);
            }
            return notify_or_takeover_existing(data_dir, &mutex_name, &wake_name, &ack_name);
        }

        init_primary(data_dir, mutex_handle, &wake_name, &ack_name)
    }
}

#[cfg(unix)]
mod platform {
    use super::*;

    const MAX_UNIX_SOCKET_PATH_LEN: usize = 96;
    const TAKEOVER_WAIT_BUDGET_MS: u64 = 2500;
    const WAIT_SLICE_MS: u64 = 25;
    const NOTIFY_WRITE_TIMEOUT_MS: u64 = 200;
    const NOTIFY_READ_TIMEOUT_MS: u64 = 900;

    pub struct SingleInstanceGuard {
        _lock_file: Option<File>,
        socket_path: Option<PathBuf>,
        listener: Option<UnixListener>,
        stopped: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl SingleInstanceGuard {
        fn noop() -> Self {
            Self {
                _lock_file: None,
                socket_path: None,
                listener: None,
                stopped: Arc::new(AtomicBool::new(false)),
                worker: None,
            }
        }

        #[allow(dead_code)]
        pub fn start_listening<F>(&mut self, on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
            self.start_listening_with_confirm(move || {
                on_activate();
                true
            });
        }

        pub fn start_listening_with_confirm<F>(&mut self, on_activate: F)
        where
            F: Fn() -> bool + Send + 'static,
        {
            if self.worker.is_some() {
                return;
            }
            let Some(listener) = self.listener.take() else {
                return;
            };
            if let Err(err) = listener.set_nonblocking(true) {
                log::warn!("设置单实例 Unix Socket 非阻塞失败: {}", err);
                return;
            }
            let stopped = self.stopped.clone();
            match thread::Builder::new()
                .name("single-instance-wake".into())
                .spawn(move || {
                    let fd = listener.as_raw_fd();
                    loop {
                        if stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        let mut pfd = libc::pollfd {
                            fd,
                            events: libc::POLLIN,
                            revents: 0,
                        };
                        // SAFETY: pfd 指向有效 pollfd，fd 属于当前线程持有的 listener
                        let ready = unsafe { libc::poll(&mut pfd, 1, 50) };
                        if stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        if ready == 0 {
                            continue;
                        }
                        if ready < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            log::warn!("单实例 Unix Socket poll 失败: {}", err);
                            thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                        if (pfd.revents & libc::POLLIN) == 0 {
                            if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
                            {
                                log::warn!("单实例 Unix Socket 异常事件: revents={}", pfd.revents);
                                break;
                            }
                            continue;
                        }
                        loop {
                            match listener.accept() {
                                Ok((mut stream, _)) => {
                                    if stopped.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    let ok = on_activate();
                                    if ok && !stopped.load(Ordering::SeqCst) {
                                        // 非阻塞排空对端请求字节，避免关闭时触发 ECONNRESET
                                        let _ = stream.set_nonblocking(true);
                                        let mut drain = [0u8; 32];
                                        let _ = stream.read(&mut drain);
                                        let _ = stream.set_nonblocking(false);
                                        let _ = stream
                                            .set_write_timeout(Some(Duration::from_millis(200)));
                                        let _ = stream.write_all(b"OK");
                                        let _ = stream.flush();
                                    }
                                }
                                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                                Err(err) => {
                                    if stopped.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    log::warn!("单实例 Unix Socket 接收失败: {}", err);
                                    thread::sleep(Duration::from_millis(50));
                                    break;
                                }
                            }
                        }
                    }
                }) {
                Ok(handle) => self.worker = Some(handle),
                Err(err) => log::warn!("启动单实例唤醒监听线程失败: {}", err),
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
            if let Some(socket_path) = self.socket_path.take() {
                let _ = fs::remove_file(socket_path);
            }
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            drop(self.listener.take());
            drop(self._lock_file.take());
        }
    }

    fn validate_private_dir(dir: &Path, uid: u32) -> bool {
        let meta = match fs::symlink_metadata(dir) {
            Ok(meta) => meta,
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    log::warn!("读取单实例私有目录元数据失败（{}）: {}", dir.display(), err);
                }
                return false;
            }
        };
        let safe = !meta.file_type().is_symlink()
            && meta.is_dir()
            && meta.uid() == uid
            && (meta.mode() & 0o077) == 0;
        if !safe {
            log::warn!(
                "单实例私有目录安全校验未通过（{}，symlink={}，dir={}，uid={}，mode={:o}），跳过该目录",
                dir.display(),
                meta.file_type().is_symlink(),
                meta.is_dir(),
                meta.uid(),
                meta.mode()
            );
        }
        safe
    }

    fn resolve_socket_path(
        data_dir: &Path,
        key: &str,
        create_fallback_dir: bool,
    ) -> Option<PathBuf> {
        let in_data_dir = data_dir.join(".instance.sock");
        if in_data_dir.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN {
            return Some(in_data_dir);
        }
        // SAFETY: geteuid 是只读且线程安全的 POSIX 调用
        let uid = unsafe { libc::geteuid() };
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let dir = PathBuf::from(runtime_dir);
            let candidate = dir.join(format!("gm-{}.sock", key));
            if candidate.as_os_str().len() <= MAX_UNIX_SOCKET_PATH_LEN
                && validate_private_dir(&dir, uid)
            {
                return Some(candidate);
            }
        }
        let dir = std::env::temp_dir().join(format!("gm-uid-{}", uid));
        if create_fallback_dir {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            if let Err(err) = builder.create(&dir) {
                if err.kind() != io::ErrorKind::AlreadyExists {
                    log::warn!("创建单实例回退目录失败（{}）: {}", dir.display(), err);
                    return None;
                }
            }
        }
        if !validate_private_dir(&dir, uid) {
            if create_fallback_dir {
                log::warn!(
                    "单实例回退目录不可用（{}），退化为仅保留文件锁",
                    dir.display()
                );
            }
            return None;
        }
        let candidate = dir.join(format!("gm-{}.sock", key));
        if candidate.as_os_str().len() > MAX_UNIX_SOCKET_PATH_LEN {
            log::warn!(
                "单实例回退 Socket 路径过长（{}），退化为仅保留文件锁",
                candidate.display()
            );
            return None;
        }
        Some(candidate)
    }

    fn try_flock_nb(file: &File) -> Result<(), io::Error> {
        loop {
            // SAFETY: file 为已打开的有效文件描述符
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }

    enum NotifyAttempt {
        NotConnected,
        ConnectedNoAck,
        Acked,
    }

    fn try_notify_unix_primary(socket_path: &Path, read_timeout: Duration) -> NotifyAttempt {
        let Ok(mut stream) = UnixStream::connect(socket_path) else {
            return NotifyAttempt::NotConnected;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(NOTIFY_WRITE_TIMEOUT_MS)));
        let _ = stream.set_read_timeout(Some(read_timeout));
        if stream.write_all(b"SHOW\n").is_err() || stream.flush().is_err() {
            return NotifyAttempt::ConnectedNoAck;
        }
        let mut ack = [0u8; 2];
        match stream.read_exact(&mut ack) {
            Ok(()) if &ack == b"OK" => NotifyAttempt::Acked,
            _ => NotifyAttempt::ConnectedNoAck,
        }
    }

    pub fn acquire(data_dir: &Path) -> SingleInstanceOutcome {
        let _ = fs::create_dir_all(data_dir);
        let key = super::instance_key(data_dir);
        let lock_path = data_dir.join(".instance.lock");

        let file = match OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                log::warn!(
                    "打开单实例锁文件被拒绝（{}），可能已有更高权限或不同属主实例运行，拒绝重复启动",
                    err
                );
                return SingleInstanceOutcome::ExistingNotified;
            }
            Err(err) => {
                log::warn!("打开单实例锁文件失败（{}），退化为允许启动", err);
                return SingleInstanceOutcome::Primary(SingleInstanceGuard::noop());
            }
        };

        if let Err(err) = try_flock_nb(&file) {
            let errno = err.raw_os_error();
            if errno == Some(libc::EWOULDBLOCK) || errno == Some(libc::EAGAIN) {
                let deadline = Instant::now() + Duration::from_millis(TAKEOVER_WAIT_BUDGET_MS);
                let mut notified_once = false;
                let mut acquired = false;
                let mut socket_path = resolve_socket_path(data_dir, &key, false);
                let mut recheck_socket = socket_path.is_none() && {
                    // 仅当回退目录尚未创建时在循环中补查一次，避免安全校验失败时重复告警
                    // SAFETY: geteuid 是只读且线程安全的 POSIX 调用
                    let uid = unsafe { libc::geteuid() };
                    let dir = std::env::temp_dir().join(format!("gm-uid-{}", uid));
                    matches!(
                        fs::symlink_metadata(&dir),
                        Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound
                    )
                };
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    if !notified_once {
                        if recheck_socket {
                            // SAFETY: geteuid 是只读且线程安全的 POSIX 调用
                            let uid = unsafe { libc::geteuid() };
                            let dir = std::env::temp_dir().join(format!("gm-uid-{}", uid));
                            if fs::symlink_metadata(&dir).is_ok() {
                                socket_path = resolve_socket_path(data_dir, &key, false);
                                recheck_socket = false;
                            }
                        }
                        if let Some(ref path) = socket_path {
                            let read_timeout = remaining
                                .min(Duration::from_millis(NOTIFY_READ_TIMEOUT_MS))
                                .max(Duration::from_millis(1));
                            match try_notify_unix_primary(path, read_timeout) {
                                NotifyAttempt::Acked => {
                                    return SingleInstanceOutcome::ExistingNotified;
                                }
                                NotifyAttempt::ConnectedNoAck => {
                                    notified_once = true;
                                }
                                NotifyAttempt::NotConnected => {}
                            }
                        }
                    }
                    if try_flock_nb(&file).is_ok() {
                        acquired = true;
                        log::info!("原主实例退出期间释放单实例锁，当前进程接管为主实例");
                        break;
                    }
                    let sleep_for = deadline
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(WAIT_SLICE_MS));
                    if sleep_for.is_zero() {
                        break;
                    }
                    thread::sleep(sleep_for);
                }
                if !acquired {
                    return SingleInstanceOutcome::ExistingNotified;
                }
            } else {
                log::warn!("获取单实例文件锁失败（{}），退化为允许启动", err);
                return SingleInstanceOutcome::Primary(SingleInstanceGuard::noop());
            }
        }

        let socket_path = resolve_socket_path(data_dir, &key, true);
        let listener = socket_path.as_ref().and_then(|path| {
            let _ = fs::remove_file(path);
            match UnixListener::bind(path) {
                Ok(l) => {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
                    Some(l)
                }
                Err(err) => {
                    log::warn!("绑定单实例 Unix Socket 失败（{}），仅保留文件锁", err);
                    None
                }
            }
        });

        let saved_socket = listener.is_some().then_some(socket_path).flatten();
        SingleInstanceOutcome::Primary(SingleInstanceGuard {
            _lock_file: Some(file),
            socket_path: saved_socket,
            listener,
            stopped: Arc::new(AtomicBool::new(false)),
            worker: None,
        })
    }
}

pub use platform::SingleInstanceGuard;

pub fn acquire(data_dir: &Path) -> SingleInstanceOutcome {
    platform::acquire(data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn instance_key_normalizes_paths_consistently() {
        let win_a = normalize_instance_path(r"C:\Users\Demo\AppData\Roaming\googlemanager\", true);
        let win_b = normalize_instance_path(r"\\?\c:/users/demo/appdata/roaming/googlemanager", true);
        assert_eq!(win_a, win_b);

        let win_unc_a = normalize_instance_path(r"\\?\UNC\server\share\data\", true);
        let win_unc_b = normalize_instance_path(r"\\SERVER\Share\Data", true);
        assert_eq!(win_unc_a, win_unc_b);

        let win_root = normalize_instance_path(r"C:\", true);
        assert_eq!(win_root, r"c:\");

        let posix_a = normalize_instance_path("/tmp/google-manager///", false);
        let posix_b = normalize_instance_path("/tmp/google-manager", false);
        assert_eq!(posix_a, posix_b);
        assert_eq!(normalize_instance_path("/", false), "/");

        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        let k1 = instance_key(tmp1.path());
        let k2 = instance_key(tmp2.path());
        assert_eq!(k1.len(), 16);
        assert_ne!(k1, k2);
    }

    #[test]
    fn primary_and_secondary_acquire_and_wake_callback() {
        let tmp = tempfile::tempdir().unwrap();
        let mut guard = match acquire(tmp.path()) {
            SingleInstanceOutcome::Primary(g) => g,
            SingleInstanceOutcome::ExistingNotified => panic!("首次获取应为主实例"),
        };

        let (tx, rx) = mpsc::channel();
        guard.start_listening(move || {
            let _ = tx.send(());
        });

        assert!(matches!(
            acquire(tmp.path()),
            SingleInstanceOutcome::ExistingNotified
        ));
        assert!(matches!(
            acquire(tmp.path()),
            SingleInstanceOutcome::ExistingNotified
        ));

        rx.recv_timeout(Duration::from_secs(2))
            .expect("应收到第 1 次唤醒通知");
        rx.recv_timeout(Duration::from_secs(2))
            .expect("应收到第 2 次唤醒通知");

        drop(guard);
    }

    #[test]
    fn drop_releases_lock_allowing_relaunch() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = match acquire(tmp.path()) {
            SingleInstanceOutcome::Primary(g) => g,
            SingleInstanceOutcome::ExistingNotified => panic!("首次获取应为主实例"),
        };

        let state = SingleInstanceState::new(guard);
        assert!(matches!(
            acquire(tmp.path()),
            SingleInstanceOutcome::ExistingNotified
        ));

        state.release();

        assert!(matches!(
            acquire(tmp.path()),
            SingleInstanceOutcome::Primary(_)
        ));
    }
}
