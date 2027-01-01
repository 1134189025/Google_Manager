//! 账号独立浏览器轻量无头 CDP 兜底探测（Colab 计算单元）
//!
//! 资源与安全硬约束：
//! - 全局互斥信号量（并发度 = 1）：任何时刻最多运行 1 个无头 Chrome/Edge，防止连点打爆内存
//! - 竞态协调器（BrowserProbeCoordinator）：登记进程号，隔离 `get_browser_statuses` 绿灯闪烁；配置目录互斥由 `profile_occupancy` 负责
//! - 不强杀用户正在使用的浏览器窗口：运行中返回 `BROWSER_RUNNING`
//! - 极简零重型前端协议：先经 `accounts.google.com/ListAccounts` 核验当前登录账号防串号，再直达 `/tun/m/ccu-info?authuser=<email>`（不注入跨域自定义请求头）
//! - Windows 绑定 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) + `CREATE_NO_WINDOW`，防止闪窗与僵尸进程残留

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use crate::browser;
use crate::colab_probe::{self, ColabProbeResult};
use crate::profile_occupancy::{self, ProfileUse};

const COLAB_BROWSER_CCU_INFO_BASE_URL: &str = "https://colab.research.google.com/tun/m/ccu-info";
pub const GOOGLE_LIST_ACCOUNTS_URL: &str =
    "https://accounts.google.com/ListAccounts?gpsia=1&source=ogb&mo=1&origin=https://accounts.google.com";
const BROWSER_NOT_LOGGED_IN_ERR: &str =
    "BROWSER_NOT_LOGGED_IN:该账号独立浏览器尚未登录 Google，请先打开独立浏览器登录后重试";
const TOTAL_PROBE_TIMEOUT: Duration = Duration::from_secs(22);
const CDP_READY_TIMEOUT: Duration = Duration::from_secs(6);
const PAGE_LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BUFFERED_CDP_EVENTS: usize = 256;

const BLOCKED_RESOURCE_URLS: &[&str] = &[
    "*.png",
    "*.jpg",
    "*.jpeg",
    "*.gif",
    "*.webp",
    "*.svg",
    "*.ico",
    "*.woff",
    "*.woff2",
    "*.ttf",
    "*.css",
    "*.mp4",
    "*.webm",
    "*://*.google-analytics.com/*",
    "*://google-analytics.com/*",
    "*://*.doubleclick.net/*",
    "*://doubleclick.net/*",
    "*://play.google.com/log*",
];

/// 全局浏览器探测与可见自动化进程协调器：
/// - 强制无头探测并发度 = 1
/// - 拆分无头探测（`active_profiles`）与可见自动化窗口（`visible_automation_profiles`），
///   使 `get_browser_statuses` 仅屏蔽无头进程而不隐藏可见自动化窗口绿灯
/// - 应用退出兜底清理（跳过用户明确保留 `keep_open == true` 的可见窗口）
pub struct BrowserProbeCoordinator {
    semaphore: Arc<Semaphore>,
    /// 仅用于无头探测进程登记（`profile_key -> pid`）
    active_profiles: Arc<Mutex<HashMap<String, u32>>>,
    /// 可见自动化浏览器进程登记（`profile_key -> (pid, keep_open_on_exit)`）
    visible_automation_profiles: Arc<Mutex<HashMap<String, (u32, bool)>>>,
}

impl BrowserProbeCoordinator {
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(1)),
            active_profiles: Arc::new(Mutex::new(HashMap::new())),
            visible_automation_profiles: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[allow(dead_code)]
    pub fn is_profile_probing(&self, profile_key: &str) -> bool {
        let guard = self
            .active_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.contains_key(profile_key)
    }

    pub fn active_profile_keys(&self) -> HashSet<String> {
        let guard = self
            .active_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.keys().cloned().collect()
    }

    fn register(&self, profile_key: &str, pid: u32) {
        let mut guard = self
            .active_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(profile_key.to_string(), pid);
    }

    pub fn register_visible_automation(&self, profile_key: &str, pid: u32) {
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(profile_key.to_string(), (pid, false));
    }

    #[allow(dead_code)]
    pub fn set_visible_keep_open(&self, profile_key: &str, keep_open: bool) {
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(profile_key) {
            entry.1 = keep_open;
        }
    }

    #[allow(dead_code)]
    pub fn unregister_visible_automation(&self, profile_key: &str) {
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(profile_key);
    }

    #[allow(dead_code)]
    pub fn register_external(&self, profile_key: &str, pid: u32) {
        self.register_visible_automation(profile_key, pid);
    }

    #[allow(dead_code)]
    pub fn unregister_external(&self, profile_key: &str) {
        self.unregister_visible_automation(profile_key);
    }

    pub fn get_active_pid(&self, profile_key: &str) -> Option<u32> {
        {
            let guard = self
                .visible_automation_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&(pid, _)) = guard.get(profile_key) {
                return Some(pid);
            }
        }
        let guard = self
            .active_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(profile_key).copied()
    }

    #[allow(dead_code)]
    pub(crate) fn active_profiles_arc(&self) -> Arc<Mutex<HashMap<String, u32>>> {
        self.active_profiles.clone()
    }

    pub(crate) fn visible_automation_arc(&self) -> Arc<Mutex<HashMap<String, (u32, bool)>>> {
        self.visible_automation_profiles.clone()
    }

    pub fn kill_all_active(&self) {
        let mut pids: Vec<u32> = {
            let mut guard = self
                .active_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let list = guard.values().copied().collect();
            guard.clear();
            list
        };
        {
            let mut guard = self
                .visible_automation_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for &(pid, keep_open) in guard.values() {
                // 跳过 keep_open == true 的用户保留窗口（只从 map 移出，绝不强杀）
                if !keep_open {
                    pids.push(pid);
                }
            }
            guard.clear();
        }
        for pid in pids {
            terminate_pid_best_effort(pid);
        }
    }
}

#[cfg(windows)]
fn terminate_pid_best_effort(pid: u32) {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_TERMINATE,
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();

    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if !handle.is_null() {
            let _ = TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[cfg(unix)]
fn terminate_pid_best_effort(pid: u32) {
    unsafe {
        // spawn_headless_browser 已将其放入独立进程组（pgid == pid），负 PID 可一次性清理整棵进程树
        let pgid = pid as libc::pid_t;
        if pgid > 0 {
            let _ = libc::kill(-pgid, libc::SIGKILL);
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(any(windows, unix)))]
fn terminate_pid_best_effort(_pid: u32) {}

#[cfg(windows)]
struct WinJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for WinJobGuard {}

#[cfg(windows)]
impl WinJobGuard {
    fn create_and_assign(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            let proc_handle = child.as_raw_handle() as HANDLE;
            if AssignProcessToJobObject(job, proc_handle) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self { handle: job })
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

struct ProbeProcessGuard {
    child: Child,
    #[cfg(unix)]
    pid: u32,
    profile_key: String,
    active_profiles: Arc<Mutex<HashMap<String, u32>>>,
    #[cfg(windows)]
    job: Option<WinJobGuard>,
}

impl ProbeProcessGuard {
    async fn wait_briefly_async(&mut self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
    }
}

impl Drop for ProbeProcessGuard {
    fn drop(&mut self) {
        // 先彻底销毁整棵无头浏览器进程树（Windows 关闭 Job Object / Unix 清理进程组），
        // 再从 active_profiles 移除登记，避免提前释放锁导致状态竞态
        #[cfg(windows)]
        {
            drop(self.job.take());
        }
        #[cfg(unix)]
        {
            terminate_pid_best_effort(self.pid);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut guard = self
            .active_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.profile_key);
    }
}

/// 构造无头极简探测启动参数（隐藏窗口、屏蔽扩展与后台网络、启用本地 CDP 端口）
pub fn build_headless_probe_args(profile_dir: &Path, debug_port: u16) -> Vec<OsString> {
    let mut user_data_dir = OsString::from("--user-data-dir=");
    user_data_dir.push(profile_dir.as_os_str());

    vec![
        user_data_dir,
        OsString::from(format!("--remote-debugging-port={}", debug_port)),
        OsString::from("--headless=new"),
        OsString::from("--no-first-run"),
        OsString::from("--no-default-browser-check"),
        OsString::from("--disable-gpu"),
        OsString::from("--mute-audio"),
        OsString::from("--disable-extensions"),
        OsString::from("--disable-background-networking"),
        OsString::from("--disable-sync"),
        OsString::from("--metrics-recording-only"),
        OsString::from("--window-position=-32000,-32000"),
        OsString::from("about:blank"),
    ]
}

fn allocate_ephemeral_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("无法分配本机临时调试端口: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取调试端口失败: {}", e))?
        .port();
    drop(listener);
    Ok(port)
}

fn spawn_headless_browser(
    binary: &Path,
    profile_dir: &Path,
    debug_port: u16,
    profile_key: &str,
    coord: &BrowserProbeCoordinator,
) -> Result<ProbeProcessGuard, String> {
    let mut cmd = Command::new(binary);
    cmd.args(build_headless_probe_args(profile_dir, debug_port))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("启动无头浏览器失败 {}: {}", binary.display(), e))?;
    let pid = child.id();

    #[cfg(windows)]
    let job = WinJobGuard::create_and_assign(&child);

    coord.register(profile_key, pid);

    Ok(ProbeProcessGuard {
        child,
        #[cfg(unix)]
        pid,
        profile_key: profile_key.to_string(),
        active_profiles: coord.active_profiles.clone(),
        #[cfg(windows)]
        job,
    })
}

async fn wait_for_cdp_page_ws(client: &reqwest::Client, port: u16) -> Result<String, String> {
    let deadline = Instant::now() + CDP_READY_TIMEOUT;
    let list_url = format!("http://127.0.0.1:{}/json/list", port);
    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&list_url).send().await {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<Vec<serde_json::Value>>().await {
                    if let Some(ws) = arr.iter().find_map(|item| {
                        (item.get("type").and_then(|v| v.as_str()) == Some("page"))
                            .then(|| {
                                item.get("webSocketDebuggerUrl")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string)
                            })
                            .flatten()
                    }) {
                        return Ok(ws);
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    Err("等待无头浏览器调试接口就绪超时".to_string())
}

struct CdpClient {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: u64,
    buffered_events: VecDeque<serde_json::Value>,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("连接无头浏览器调试通道失败: {}", e))?;
        Ok(Self {
            ws,
            next_id: 1,
            buffered_events: VecDeque::new(),
        })
    }

    fn clear_buffered_events(&mut self) {
        self.buffered_events.clear();
    }

    fn push_buffered_event(&mut self, val: serde_json::Value) {
        if !is_relevant_cdp_event(&val) {
            return;
        }
        if self.buffered_events.len() >= MAX_BUFFERED_CDP_EVENTS {
            self.buffered_events.pop_front();
        }
        self.buffered_events.push_back(val);
    }

    async fn send_cmd(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params
        })
        .to_string();
        self.ws
            .send(Message::Text(payload))
            .await
            .map_err(|e| format!("发送 CDP 命令 {} 失败: {}", method, e))?;

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let next_msg = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| format!("等待 CDP 命令 {} 响应超时", method))?;
            let Some(msg_res) = next_msg else {
                return Err("无头浏览器调试连接意外关闭".to_string());
            };
            let msg = msg_res.map_err(|e| format!("读取 CDP 消息失败: {}", e))?;
            if let Message::Text(text) = msg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(|v| v.as_str())
                                .unwrap_or("未知错误");
                            return Err(format!("CDP {} 报错: {}", method, msg));
                        }
                        return Ok(val.get("result").cloned().unwrap_or_default());
                    }
                    if val.get("method").is_some() {
                        self.push_buffered_event(val);
                    }
                }
            }
        }
        Err(format!("等待 CDP 命令 {} 响应超时", method))
    }

    async fn send_browser_close(&mut self) -> bool {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::json!({
            "id": id,
            "method": "Browser.close",
            "params": {}
        })
        .to_string();
        let sent_ok = matches!(
            tokio::time::timeout(
                Duration::from_millis(500),
                self.ws.send(Message::Text(payload))
            )
            .await,
            Ok(Ok(()))
        );
        if !sent_ok {
            return false;
        }
        match tokio::time::timeout(Duration::from_millis(800), async {
            while let Some(msg_res) = self.ws.next().await {
                match msg_res {
                    Ok(Message::Text(text)) => {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if val.get("id").and_then(|v| v.as_u64()) == Some(id) {
                                return val.get("error").is_none();
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => return true,
                    _ => {}
                }
            }
            true
        })
        .await
        {
            Ok(closed_ok) => closed_ok,
            Err(_) => false,
        }
    }

    async fn eval_string(&mut self, expression: &str, await_promise: bool) -> Result<String, String> {
        let res = self
            .send_cmd(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expression,
                    "awaitPromise": await_promise,
                    "returnByValue": true
                }),
            )
            .await?;
        if let Some(exc) = res.get("exceptionDetails") {
            let detail = exc
                .get("exception")
                .and_then(|e| e.get("description").or_else(|| e.get("value")))
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("页面脚本执行异常");
            return Err(format!("无头浏览器脚本异常: {}", detail));
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn inspect_navigation_event(
        val: &serde_json::Value,
        target_frame_id: Option<&str>,
        committed_non_blank: &mut bool,
    ) -> bool {
        Self::inspect_navigation_event_with_loader(val, target_frame_id, None, committed_non_blank)
    }

    fn inspect_navigation_event_with_loader(
        val: &serde_json::Value,
        target_frame_id: Option<&str>,
        target_loader_id: Option<&str>,
        committed_non_blank: &mut bool,
    ) -> bool {
        let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = val.get("params");
        match method {
            "Page.frameNavigated" => {
                let frame = params.and_then(|p| p.get("frame"));
                let fid = frame.and_then(|f| f.get("id")).and_then(|v| v.as_str());
                let lid = frame
                    .and_then(|f| f.get("loaderId"))
                    .and_then(|v| v.as_str());
                let url = frame
                    .and_then(|f| f.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let frame_ok = target_frame_id.is_none() || fid == target_frame_id;
                let loader_ok = match (target_loader_id, lid) {
                    (Some(expected), Some(actual)) => actual == expected,
                    _ => true,
                };
                if frame_ok && loader_ok && !url.is_empty() && url != "about:blank" {
                    *committed_non_blank = true;
                }
                false
            }
            "Page.frameStoppedLoading" => {
                let fid = params
                    .and_then(|p| p.get("frameId"))
                    .and_then(|v| v.as_str());
                let frame_ok = target_frame_id.is_none() || fid == target_frame_id;
                frame_ok && *committed_non_blank
            }
            "Page.loadEventFired" => *committed_non_blank,
            _ => false,
        }
    }

    fn record_main_doc_response(
        val: &serde_json::Value,
        target_frame_id: Option<&str>,
        target_loader_id: Option<&str>,
        info: &mut NavResponseInfo,
    ) {
        let Some(method) = val.get("method").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(params) = val.get("params") else {
            return;
        };
        match method {
            "Network.requestWillBeSent" => {
                if params.get("type").and_then(|v| v.as_str()) != Some("Document") {
                    return;
                }
                let fid = params.get("frameId").and_then(|v| v.as_str());
                if target_frame_id.is_some() && fid != target_frame_id {
                    return;
                }
                let lid = params.get("loaderId").and_then(|v| v.as_str());
                if target_loader_id.is_some() && lid != target_loader_id {
                    return;
                }
                let req_url = params
                    .get("request")
                    .and_then(|r| r.get("url"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(req_id) = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    let changed = info.main_doc_request_id.as_deref() != Some(req_id);
                    if changed {
                        info.main_doc_request_id = Some(req_id.to_string());
                        info.main_doc_status = info.get_pending_extra_status(req_id);
                        if info.main_doc_status.is_some() {
                            info.remove_pending_extra_status(req_id);
                        }
                        info.main_doc_url = req_url;
                    } else if let Some(url) = req_url {
                        info.main_doc_url = Some(url);
                    }
                } else if let Some(url) = req_url {
                    info.main_doc_url = Some(url);
                }
            }
            "Network.responseReceived" => {
                if params.get("type").and_then(|v| v.as_str()) != Some("Document") {
                    return;
                }
                let fid = params.get("frameId").and_then(|v| v.as_str());
                if target_frame_id.is_some() && fid != target_frame_id {
                    return;
                }
                let lid = params.get("loaderId").and_then(|v| v.as_str());
                if target_loader_id.is_some() && lid != target_loader_id {
                    return;
                }
                let req_id = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if let Some(req_id) = req_id {
                    let changed = info.main_doc_request_id.as_deref() != Some(req_id);
                    if changed {
                        info.main_doc_request_id = Some(req_id.to_string());
                        info.main_doc_status = info.get_pending_extra_status(req_id);
                        info.main_doc_url = None;
                    }
                }
                if let Some(resp) = params.get("response") {
                    if let Some(status) = resp
                        .get("status")
                        .and_then(|v| v.as_u64())
                        .and_then(|s| u16::try_from(s).ok())
                        .filter(|&s| s > 0)
                    {
                        info.main_doc_status = Some(status);
                    }
                    if let Some(url) = resp.get("url").and_then(|v| v.as_str()) {
                        if !url.is_empty() {
                            info.main_doc_url = Some(url.to_string());
                        }
                    }
                }
                if info.main_doc_status.is_some() {
                    if let Some(req_id) = req_id {
                        info.remove_pending_extra_status(req_id);
                    }
                }
            }
            "Network.responseReceivedExtraInfo" => {
                let Some(req_id) = params
                    .get("requestId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                let Some(status_code) = params
                    .get("statusCode")
                    .or_else(|| params.get("status"))
                    .and_then(|v| v.as_u64())
                    .and_then(|s| u16::try_from(s).ok())
                    .filter(|&s| s > 0)
                else {
                    return;
                };
                if is_intermediate_extra_status(status_code) {
                    return;
                }
                if info.main_doc_request_id.as_deref() == Some(req_id) {
                    if info.main_doc_status.is_none() {
                        info.main_doc_status = Some(status_code);
                    }
                    info.remove_pending_extra_status(req_id);
                } else {
                    info.push_pending_extra_status(req_id, status_code);
                }
            }
            _ => {}
        }
    }

    fn extract_header_case_insensitive(
        headers: Option<&serde_json::Value>,
        name: &str,
    ) -> Option<String> {
        let map = headers?.as_object()?;
        for (k, v) in map {
            if k.eq_ignore_ascii_case(name) {
                if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(s.to_string());
                }
            }
        }
        None
    }

    fn event_matches_fetch_fragment(
        ev: &serde_json::Value,
        expected_url_fragment: &str,
    ) -> Option<String> {
        if ev.get("method").and_then(|v| v.as_str()) != Some("Network.requestWillBeSent") {
            return None;
        }
        let params = ev.get("params")?;
        let req_id = params
            .get("requestId")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())?;
        let req_url = params
            .get("request")
            .and_then(|r| r.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let redir_url = params
            .get("redirectResponse")
            .and_then(|r| r.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if req_url.contains(expected_url_fragment) || redir_url.contains(expected_url_fragment) {
            Some(req_id.to_string())
        } else {
            None
        }
    }

    fn extract_redirect_location_for_requests(
        ev: &serde_json::Value,
        matched_request_ids: &HashSet<String>,
    ) -> Option<String> {
        let method = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = ev.get("params")?;
        let req_id = params.get("requestId").and_then(|v| v.as_str())?;
        if !matched_request_ids.contains(req_id) {
            return None;
        }
        match method {
            "Network.requestWillBeSent" => {
                let headers = params
                    .get("redirectResponse")
                    .and_then(|r| r.get("headers"));
                Self::extract_header_case_insensitive(headers, "location")
            }
            "Network.responseReceivedExtraInfo" => {
                let status = params
                    .get("statusCode")
                    .or_else(|| params.get("status"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if (300..=399).contains(&status) {
                    Self::extract_header_case_insensitive(params.get("headers"), "location")
                } else {
                    None
                }
            }
            "Network.responseReceived" => {
                let resp = params.get("response");
                let status = resp
                    .and_then(|r| r.get("status"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                if (300..=399).contains(&status) {
                    let headers = resp.and_then(|r| r.get("headers"));
                    Self::extract_header_case_insensitive(headers, "location")
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    async fn wait_for_fetch_redirect_location(
        &mut self,
        expected_url_fragment: &str,
        base_url: &str,
        timeout: Duration,
    ) -> Option<String> {
        let mut matched_request_ids = HashSet::new();
        for ev in &self.buffered_events {
            if let Some(req_id) = Self::event_matches_fetch_fragment(ev, expected_url_fragment) {
                matched_request_ids.insert(req_id);
            }
        }
        if !matched_request_ids.is_empty() {
            for ev in self.buffered_events.iter().rev() {
                if let Some(loc) =
                    Self::extract_redirect_location_for_requests(ev, &matched_request_ids)
                {
                    return Some(resolve_redirect_location(base_url, &loc));
                }
            }
        }

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(Some(Ok(msg))) = tokio::time::timeout(remaining, self.ws.next()).await else {
                break;
            };
            if let Message::Text(text) = msg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(req_id) =
                        Self::event_matches_fetch_fragment(&val, expected_url_fragment)
                    {
                        matched_request_ids.insert(req_id);
                    }
                    let found = (!matched_request_ids.is_empty())
                        .then(|| {
                            Self::extract_redirect_location_for_requests(
                                &val,
                                &matched_request_ids,
                            )
                        })
                        .flatten();
                    if val.get("method").is_some() {
                        self.push_buffered_event(val);
                    }
                    if let Some(loc) = found {
                        return Some(resolve_redirect_location(base_url, &loc));
                    }
                    if !matched_request_ids.is_empty() {
                        for ev in self.buffered_events.iter().rev() {
                            if let Some(loc) = Self::extract_redirect_location_for_requests(
                                ev,
                                &matched_request_ids,
                            ) {
                                return Some(resolve_redirect_location(base_url, &loc));
                            }
                        }
                    }
                }
            }
        }
        None
    }

    fn is_next_navigation_event(
        ev: &serde_json::Value,
        target_frame_id: Option<&str>,
        effective_loader_id: Option<&str>,
    ) -> bool {
        let method = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let Some(params) = ev.get("params") else {
            return false;
        };
        match method {
            "Page.frameStartedLoading" => {
                let fid = params.get("frameId").and_then(|v| v.as_str());
                target_frame_id.is_none() || fid == target_frame_id
            }
            "Page.frameNavigated" => {
                let frame = params.get("frame");
                let fid = frame.and_then(|f| f.get("id")).and_then(|v| v.as_str());
                if target_frame_id.is_some() && fid != target_frame_id {
                    return false;
                }
                match (
                    effective_loader_id,
                    frame
                        .and_then(|f| f.get("loaderId"))
                        .and_then(|v| v.as_str()),
                ) {
                    (Some(expected), Some(actual)) => actual != expected,
                    _ => true,
                }
            }
            "Network.requestWillBeSent" | "Network.responseReceived" => {
                if params.get("type").and_then(|v| v.as_str()) != Some("Document") {
                    return false;
                }
                let fid = params.get("frameId").and_then(|v| v.as_str());
                if target_frame_id.is_some() && fid != target_frame_id {
                    return false;
                }
                match (
                    effective_loader_id,
                    params.get("loaderId").and_then(|v| v.as_str()),
                ) {
                    (Some(expected), Some(actual)) => actual != expected,
                    _ => false,
                }
            }
            _ => false,
        }
    }

    async fn wait_for_navigation_complete(
        &mut self,
        target_frame_id: Option<&str>,
        target_loader_id: Option<&str>,
        timeout: Duration,
    ) -> NavResponseInfo {
        let mut committed_non_blank = false;
        let mut effective_loader_id: Option<String> = target_loader_id.map(str::to_string);
        let mut info = NavResponseInfo::default();
        let pending = std::mem::take(&mut self.buffered_events);
        let mut iter = pending.into_iter();
        while let Some(ev) = iter.next() {
            let active_loader = target_loader_id.or(effective_loader_id.as_deref());
            if committed_non_blank
                && active_loader.is_some()
                && Self::is_next_navigation_event(&ev, target_frame_id, active_loader)
            {
                self.push_buffered_event(ev);
                for rest_ev in iter {
                    self.push_buffered_event(rest_ev);
                }
                return info;
            }
            Self::record_main_doc_response(&ev, target_frame_id, active_loader, &mut info);
            let prev_committed = committed_non_blank;
            let done = Self::inspect_navigation_event_with_loader(
                &ev,
                target_frame_id,
                active_loader,
                &mut committed_non_blank,
            );
            if !prev_committed && committed_non_blank && effective_loader_id.is_none() {
                effective_loader_id = ev
                    .get("params")
                    .and_then(|p| p.get("frame"))
                    .and_then(|f| f.get("loaderId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if done {
                let active_loader = target_loader_id.or(effective_loader_id.as_deref());
                let mut same_nav = true;
                for rest_ev in iter {
                    if same_nav
                        && Self::is_next_navigation_event(&rest_ev, target_frame_id, active_loader)
                    {
                        same_nav = false;
                    }
                    if same_nav {
                        Self::record_main_doc_response(
                            &rest_ev,
                            target_frame_id,
                            active_loader,
                            &mut info,
                        );
                    } else {
                        self.push_buffered_event(rest_ev);
                    }
                }
                return info;
            }
        }

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(Some(Ok(msg))) = tokio::time::timeout(remaining, self.ws.next()).await else {
                break;
            };
            if let Message::Text(text) = msg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    let active_loader = target_loader_id.or(effective_loader_id.as_deref());
                    if committed_non_blank
                        && active_loader.is_some()
                        && Self::is_next_navigation_event(&val, target_frame_id, active_loader)
                    {
                        self.push_buffered_event(val);
                        break;
                    }
                    Self::record_main_doc_response(
                        &val,
                        target_frame_id,
                        active_loader,
                        &mut info,
                    );
                    let prev_committed = committed_non_blank;
                    let done = Self::inspect_navigation_event_with_loader(
                        &val,
                        target_frame_id,
                        active_loader,
                        &mut committed_non_blank,
                    );
                    if !prev_committed && committed_non_blank && effective_loader_id.is_none() {
                        effective_loader_id = val
                            .get("params")
                            .and_then(|p| p.get("frame"))
                            .and_then(|f| f.get("loaderId"))
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                    }
                    if done {
                        break;
                    }
                }
            }
        }
        info
    }

    fn drain_buffered_doc_responses(
        &mut self,
        target_frame_id: Option<&str>,
        info: &mut NavResponseInfo,
    ) {
        let mut committed_req_id = info.main_doc_request_id.clone();
        let mut committed_status = info.main_doc_status;
        let mut committed_url = info.main_doc_url.clone();
        let mut candidate = NavResponseInfo {
            main_doc_request_id: info.main_doc_request_id.clone(),
            main_doc_status: info.main_doc_status,
            main_doc_url: info.main_doc_url.clone(),
            pending_extra_statuses: info.pending_extra_statuses.clone(),
        };
        let mut candidate_loader_id: Option<String> = None;
        let mut candidate_committed = false;
        for ev in &self.buffered_events {
            let prev_req_id = candidate.main_doc_request_id.clone();
            Self::record_main_doc_response(ev, target_frame_id, None, &mut candidate);
            if candidate.main_doc_request_id != prev_req_id {
                candidate_committed = false;
                candidate_loader_id = ev
                    .get("params")
                    .and_then(|p| p.get("loaderId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
            if ev.get("method").and_then(|v| v.as_str()) == Some("Page.frameNavigated") {
                let frame = ev.get("params").and_then(|p| p.get("frame"));
                let fid = frame.and_then(|f| f.get("id")).and_then(|v| v.as_str());
                let url = frame
                    .and_then(|f| f.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let nav_loader_id = frame
                    .and_then(|f| f.get("loaderId"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                if (target_frame_id.is_none() || fid == target_frame_id)
                    && !url.is_empty()
                    && url != "about:blank"
                    && (candidate_loader_id.is_none()
                        || nav_loader_id.is_none()
                        || candidate_loader_id.as_deref() == nav_loader_id)
                {
                    candidate_committed = true;
                }
            }
            let can_promote = candidate.main_doc_request_id == committed_req_id
                || candidate.main_doc_status.is_some()
                || candidate_committed
                || (committed_req_id.is_none() && committed_status.is_none());
            if can_promote {
                if candidate.main_doc_request_id == committed_req_id {
                    if candidate.main_doc_status.is_some() {
                        committed_status = candidate.main_doc_status;
                    }
                    if candidate.main_doc_url.is_some() {
                        committed_url = candidate.main_doc_url.clone();
                    }
                } else {
                    committed_req_id = candidate.main_doc_request_id.clone();
                    committed_status = candidate.main_doc_status;
                    committed_url = candidate.main_doc_url.clone();
                }
            }
        }
        info.main_doc_request_id = committed_req_id;
        info.main_doc_status = committed_status;
        info.main_doc_url = committed_url;
        info.pending_extra_statuses = candidate.pending_extra_statuses;
        if info.main_doc_status.is_none() {
            if let Some(req_id) = info.main_doc_request_id.clone() {
                if let Some(st) = info.get_pending_extra_status(&req_id) {
                    info.main_doc_status = Some(st);
                    info.remove_pending_extra_status(&req_id);
                }
            }
        } else if let Some(req_id) = info.main_doc_request_id.clone() {
            info.remove_pending_extra_status(&req_id);
        }
        while info.pending_extra_statuses.len() > MAX_PENDING_EXTRA_STATUSES {
            info.pending_extra_statuses.pop_front();
        }
    }

    async fn wait_for_main_doc_status_briefly(
        &mut self,
        target_frame_id: Option<&str>,
        target_loader_id: Option<&str>,
        timeout: Duration,
    ) -> NavResponseInfo {
        let mut info = NavResponseInfo::default();
        for ev in &self.buffered_events {
            Self::record_main_doc_response(ev, target_frame_id, target_loader_id, &mut info);
        }
        if info.main_doc_status.is_some() {
            return info;
        }

        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Ok(Some(Ok(msg))) = tokio::time::timeout(remaining, self.ws.next()).await else {
                break;
            };
            if let Message::Text(text) = msg {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    Self::record_main_doc_response(
                        &val,
                        target_frame_id,
                        target_loader_id,
                        &mut info,
                    );
                    if val.get("method").is_some() {
                        self.push_buffered_event(val);
                    }
                    if info.main_doc_status.is_some() {
                        break;
                    }
                }
            }
        }
        info
    }
}

fn is_relevant_cdp_event(val: &serde_json::Value) -> bool {
    let Some(method) = val.get("method").and_then(|v| v.as_str()) else {
        return false;
    };
    let url_is_target = |u: &str| u.contains("/tun/m/ccu-info") || u.contains("/ListAccounts");
    match method {
        "Page.frameStartedLoading"
        | "Page.frameNavigated"
        | "Page.frameStoppedLoading"
        | "Page.loadEventFired"
        | "Network.responseReceivedExtraInfo" => true,
        "Network.requestWillBeSent" => {
            let Some(params) = val.get("params") else {
                return false;
            };
            if params.get("type").and_then(|v| v.as_str()) == Some("Document") {
                return true;
            }
            let req_url = params
                .get("request")
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let redir_url = params
                .get("redirectResponse")
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            url_is_target(req_url) || url_is_target(redir_url)
        }
        "Network.responseReceived" => {
            let Some(params) = val.get("params") else {
                return false;
            };
            if params.get("type").and_then(|v| v.as_str()) == Some("Document") {
                return true;
            }
            let resp_url = params
                .get("response")
                .and_then(|r| r.get("url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            url_is_target(resp_url)
        }
        _ => false,
    }
}

const MAX_PENDING_EXTRA_STATUSES: usize = 64;

fn is_intermediate_extra_status(status_code: u16) -> bool {
    (100..=199).contains(&status_code)
        || (300..=399).contains(&status_code)
        || status_code == 407
}

#[derive(Debug, Default, PartialEq, Eq)]
struct NavResponseInfo {
    main_doc_request_id: Option<String>,
    main_doc_status: Option<u16>,
    main_doc_url: Option<String>,
    pending_extra_statuses: VecDeque<(String, u16)>,
}

impl NavResponseInfo {
    fn push_pending_extra_status(&mut self, req_id: &str, status_code: u16) {
        if is_intermediate_extra_status(status_code) {
            return;
        }
        if let Some(pos) = self
            .pending_extra_statuses
            .iter()
            .position(|(id, _)| id == req_id)
        {
            self.pending_extra_statuses.remove(pos);
        }
        while self.pending_extra_statuses.len() >= MAX_PENDING_EXTRA_STATUSES {
            self.pending_extra_statuses.pop_front();
        }
        self.pending_extra_statuses
            .push_back((req_id.to_string(), status_code));
    }

    fn remove_pending_extra_status(&mut self, req_id: &str) {
        self.pending_extra_statuses.retain(|(id, _)| id != req_id);
    }

    fn get_pending_extra_status(&self, req_id: &str) -> Option<u16> {
        self.pending_extra_statuses
            .iter()
            .rev()
            .find(|(id, _)| id == req_id)
            .map(|(_, st)| *st)
            .filter(|&st| !is_intermediate_extra_status(st))
    }

    fn merge_pending_extra_statuses(&mut self, other: &VecDeque<(String, u16)>) {
        for (req_id, status_code) in other {
            if !is_intermediate_extra_status(*status_code) {
                self.push_pending_extra_status(req_id, *status_code);
            }
        }
    }

    fn merge_from(&mut self, extra: &NavResponseInfo) {
        if let Some(extra_req_id) = extra.main_doc_request_id.as_deref() {
            if self.main_doc_request_id.as_deref() == Some(extra_req_id) {
                self.merge_pending_extra_statuses(&extra.pending_extra_statuses);
                if extra.main_doc_status.is_some() {
                    self.main_doc_status = extra.main_doc_status;
                    self.remove_pending_extra_status(extra_req_id);
                } else if self.main_doc_status.is_none() {
                    if let Some(st) = self.get_pending_extra_status(extra_req_id) {
                        self.main_doc_status = Some(st);
                        self.remove_pending_extra_status(extra_req_id);
                    }
                } else {
                    self.remove_pending_extra_status(extra_req_id);
                }
                if extra.main_doc_url.is_some() {
                    self.main_doc_url = extra.main_doc_url.clone();
                }
            } else {
                let carried_status = extra
                    .main_doc_status
                    .or_else(|| self.get_pending_extra_status(extra_req_id));
                self.main_doc_request_id = Some(extra_req_id.to_string());
                self.main_doc_status = carried_status;
                self.main_doc_url = extra.main_doc_url.clone();
                self.pending_extra_statuses.clear();
                self.merge_pending_extra_statuses(&extra.pending_extra_statuses);
                if self.main_doc_status.is_none() {
                    if let Some(st) = self.get_pending_extra_status(extra_req_id) {
                        self.main_doc_status = Some(st);
                        self.remove_pending_extra_status(extra_req_id);
                    }
                } else {
                    self.remove_pending_extra_status(extra_req_id);
                }
            }
        } else {
            self.merge_pending_extra_statuses(&extra.pending_extra_statuses);
            if extra.main_doc_status.is_some() {
                self.main_doc_status = extra.main_doc_status;
                if let Some(req_id) = self.main_doc_request_id.clone() {
                    self.remove_pending_extra_status(&req_id);
                }
            } else if self.main_doc_status.is_none() {
                if let Some(req_id) = self.main_doc_request_id.clone() {
                    if let Some(st) = self.get_pending_extra_status(&req_id) {
                        self.main_doc_status = Some(st);
                        self.remove_pending_extra_status(&req_id);
                    }
                }
            } else if let Some(req_id) = self.main_doc_request_id.clone() {
                self.remove_pending_extra_status(&req_id);
            }
            if extra.main_doc_url.is_some() {
                self.main_doc_url = extra.main_doc_url.clone();
            }
        }
    }
}

fn resolve_redirect_location(base_url: &str, raw_loc: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .and_then(|b| b.join(raw_loc).ok())
        .map(|u| u.to_string())
        .unwrap_or_else(|| raw_loc.to_string())
}

#[allow(dead_code)]
pub fn build_colab_ccu_info_url(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return COLAB_BROWSER_CCU_INFO_BASE_URL.to_string();
    }
    url::Url::parse_with_params(
        COLAB_BROWSER_CCU_INFO_BASE_URL,
        &[("authuser", normalized.as_str())],
    )
    .map(|u| u.to_string())
    .unwrap_or_else(|_| COLAB_BROWSER_CCU_INFO_BASE_URL.to_string())
}

fn build_colab_ccu_info_url_checked(email: &str) -> Result<String, String> {
    let normalized = email.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("目标账号邮箱为空，无法构造 Colab 探测地址".to_string());
    }
    url::Url::parse_with_params(
        COLAB_BROWSER_CCU_INFO_BASE_URL,
        &[("authuser", normalized.as_str())],
    )
    .map(|u| u.to_string())
    .map_err(|e| format!("构造 Colab 探测地址失败: {}", e))
}

fn is_exact_https_host(raw_url: &str, expected_host: &str) -> bool {
    url::Url::parse(raw_url).is_ok_and(|u| {
        u.scheme() == "https"
            && u.port().is_none()
            && u.host_str()
                .is_some_and(|h| h.eq_ignore_ascii_case(expected_host))
    })
}

fn is_accounts_google_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "accounts.google.com" {
        return true;
    }
    let Some(suffix) = lower.strip_prefix("accounts.google.") else {
        return false;
    };
    let is_cc = |s: &str| s.len() == 2 && s.bytes().all(|b| b.is_ascii_lowercase());
    if is_cc(suffix) {
        return true;
    }
    if let Some(cc) = suffix.strip_prefix("co.") {
        return is_cc(cc);
    }
    if let Some(cc) = suffix.strip_prefix("com.") {
        return is_cc(cc);
    }
    false
}

fn is_google_com_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower == "colab.research.google.com" {
        return false;
    }
    if lower == "google.com" {
        return true;
    }
    lower
        .strip_suffix(".google.com")
        .is_some_and(|sub| !sub.is_empty() && sub.split('.').all(|seg| !seg.is_empty()))
}

pub(crate) fn is_google_passive_auth_url(raw_url: &str) -> bool {
    let Ok(u) = url::Url::parse(raw_url) else {
        return false;
    };
    if u.scheme() != "https" || u.port().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let host_ok =
        is_accounts_google_host(host) || host.eq_ignore_ascii_case("accounts.youtube.com");
    if !host_ok {
        return false;
    }
    let path_lower = u.path().to_ascii_lowercase();
    path_lower.contains("checkcookie")
        || path_lower.contains("setsid")
        || path_lower.contains("rotatecookies")
        || path_lower.contains("setosid")
        || path_lower.contains("postmessagerelay")
        || (path_lower.contains("servicelogin")
            && u.query_pairs().any(|(k, v)| {
                if !k.eq_ignore_ascii_case("passive") {
                    return false;
                }
                let vt = v.trim();
                vt.eq_ignore_ascii_case("true")
                    || (!vt.is_empty()
                        && vt.bytes().all(|b| b.is_ascii_digit())
                        && vt.bytes().any(|b| b != b'0'))
            }))
}

pub(crate) fn is_interactive_google_login_url(raw_url: &str) -> bool {
    if is_google_passive_auth_url(raw_url) {
        return false;
    }
    let Ok(u) = url::Url::parse(raw_url) else {
        return false;
    };
    if u.scheme() != "https" || u.port().is_some() {
        return false;
    }
    let Some(host) = u.host_str() else {
        return false;
    };
    let path_lower = u.path().to_ascii_lowercase();
    if is_accounts_google_host(host) {
        return path_lower.contains("/v3/signin")
            || path_lower.contains("/servicelogin")
            || path_lower.contains("/interactive/")
            || path_lower.contains("/signin")
            || path_lower.contains("/accountchooser")
            || path_lower.contains("/interactivelogin");
    }
    is_google_com_host(host) && path_lower.contains("servicelogin")
}

fn map_colab_http_status_error(status: u16) -> String {
    match status {
        401 => BROWSER_NOT_LOGGED_IN_ERR.to_string(),
        403 => "Colab 拒绝访问（HTTP 403，可能当前地区/代理受限或账号无 Colab 权限）".to_string(),
        other => format!("Colab 接口返回 HTTP {}", other),
    }
}

pub fn canonicalize_google_email(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if let Some((local, domain)) = lower.split_once('@') {
        if domain == "gmail.com" || domain == "googlemail.com" {
            let clean_local: String = local.chars().filter(|&c| c != '.').collect();
            return format!("{}@gmail.com", clean_local);
        }
    }
    lower
}

fn parse_gaia_flag(val: Option<&serde_json::Value>) -> Option<bool> {
    let v = val?;
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => {
            if n.as_i64() == Some(1) || n.as_f64() == Some(1.0) {
                Some(true)
            } else if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                Some(false)
            } else {
                None
            }
        }
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn is_active_list_account_row(row: &[serde_json::Value]) -> bool {
    parse_gaia_flag(row.get(9)) == Some(true) && parse_gaia_flag(row.get(14)) != Some(true)
}

pub fn verify_list_accounts_payload(raw_text: &str, target_email: &str) -> Result<String, String> {
    let cleaned = colab_probe::strip_xssi_prefix(raw_text);
    let parsed: serde_json::Value = serde_json::from_str(cleaned)
        .map_err(|_| "Google 会话核验接口返回了无法识别的响应格式".to_string())?;
    let Some(arr) = parsed.as_array() else {
        return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
    };
    if arr.first().and_then(|v| v.as_str()) != Some("gaia.l.a.r") {
        return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
    }
    let Some(accounts) = arr.get(1).and_then(|v| v.as_array()) else {
        return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
    };
    if accounts.iter().any(|entry| !entry.is_array()) {
        return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
    }
    if accounts.is_empty() {
        return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
    }
    let has_valid_email_row = accounts.iter().any(|entry| {
        entry
            .as_array()
            .and_then(|row| row.get(3))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
    });
    if !has_valid_email_row {
        return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
    }

    let target_canonical = canonicalize_google_email(target_email);
    if target_canonical.is_empty() {
        return Err("目标账号邮箱为空，无法核验 Google 会话".to_string());
    }

    let mut active_target_email: Option<String> = None;
    let mut active_target_index: Option<usize> = None;
    let mut inactive_target_found = false;
    let mut other_active_found = false;

    for (idx, entry) in accounts.iter().enumerate() {
        let Some(row) = entry.as_array() else {
            return Err("Google 会话核验接口返回了无法识别的响应格式".to_string());
        };
        let entry_email_raw = row
            .get(3)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if entry_email_raw.is_empty() {
            continue;
        }
        let entry_canonical = canonicalize_google_email(entry_email_raw);
        let is_active = is_active_list_account_row(row);
        if entry_canonical == target_canonical {
            if is_active {
                if active_target_email.is_none() {
                    active_target_email = Some(entry_email_raw.to_ascii_lowercase());
                    active_target_index = Some(idx);
                }
            } else {
                inactive_target_found = true;
            }
        } else if is_active {
            other_active_found = true;
        }
    }

    if let Some(matched_email) = active_target_email {
        if other_active_found && active_target_index != Some(0) {
            log::warn!(
                "[browser_probe] 独立浏览器同时登录了多个活跃 Google 账号，目标账号 {} 位于 authuser={}（非默认主账号 authuser=0），后续探测需显式保持 authuser / /u/<n>/ 隔离",
                matched_email,
                active_target_index.unwrap_or(0)
            );
        }
        Ok(matched_email)
    } else if inactive_target_found {
        Err(
            "BROWSER_NOT_LOGGED_IN:该账号在独立浏览器中的 Google 登录态已失效，请打开独立浏览器重新登录后重试"
                .to_string(),
        )
    } else if other_active_found {
        Err(
            "BROWSER_ACCOUNT_MISMATCH:该账号独立浏览器当前登录的是其他 Google 账号，未登录目标账号，请打开独立浏览器切回目标账号后重试"
                .to_string(),
        )
    } else {
        Err(BROWSER_NOT_LOGGED_IN_ERR.to_string())
    }
}

async fn verify_google_session_account(cdp: &mut CdpClient, email: &str) -> Result<String, String> {
    cdp.clear_buffered_events();
    let nav_res = cdp
        .send_cmd(
            "Page.navigate",
            serde_json::json!({ "url": GOOGLE_LIST_ACCOUNTS_URL }),
        )
        .await?;
    let target_frame_id = nav_res
        .get("frameId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let target_loader_id = nav_res
        .get("loaderId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if let Some(nav_err) = nav_res
        .get("errorText")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if nav_err.eq_ignore_ascii_case("net::ERR_HTTP_RESPONSE_CODE_FAILURE") {
            let err_nav = cdp
                .wait_for_main_doc_status_briefly(
                    target_frame_id.as_deref(),
                    target_loader_id.as_deref(),
                    Duration::from_millis(300),
                )
                .await;
            if let Some(st) = err_nav
                .main_doc_status
                .filter(|st| !(200..=299).contains(st))
            {
                if st == 401 {
                    return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
                }
                return Err(format!("Google 会话核验接口返回 HTTP {}", st));
            }
        }
        return Err(format!("无头浏览器访问 Google 会话核验失败: {}", nav_err));
    }
    let _ = cdp
        .wait_for_navigation_complete(
            target_frame_id.as_deref(),
            target_loader_id.as_deref(),
            PAGE_LOAD_TIMEOUT,
        )
        .await;

    let (list_url, _) = read_page_snapshot(cdp, target_frame_id.as_deref(), None)
        .await
        .unwrap_or_default();
    let list_url_trimmed = list_url.trim();
    let list_url_lower = list_url_trimmed.to_ascii_lowercase();
    if list_url_trimmed.is_empty()
        || list_url_lower == "about:blank"
        || list_url_lower.starts_with("chrome-error://")
    {
        return Err("无头浏览器未能打开 Google 会话核验页面（请检查网络或代理设置）".to_string());
    }
    if !is_exact_https_host(list_url_trimmed, "accounts.google.com") {
        return Err(format!(
            "Google 会话核验跳转到了非预期地址：{}",
            list_url_trimmed
        ));
    }

    cdp.clear_buffered_events();
    let url_js = serde_json::to_string(GOOGLE_LIST_ACCOUNTS_URL)
        .map_err(|e| format!("序列化核验地址失败: {}", e))?;
    let expr = format!(
        "(async () => {{ try {{ const r = await fetch({url_js}, {{ method: 'POST', credentials: 'include', redirect: 'manual' }}); const text = r.type === 'opaqueredirect' ? '' : await r.text(); return JSON.stringify({{ type: String(r.type || ''), status: r.status, url: String(r.url || ''), text, fetchError: '' }}); }} catch (e) {{ return JSON.stringify({{ type: '', status: 0, url: '', text: '', fetchError: String(e && e.message ? e.message : e) }}); }} }})()"
    );
    let raw_resp = cdp.eval_string(&expr, true).await.map_err(|_| {
        "无头浏览器无法核验 Google 登录账号（请检查网络或代理设置）".to_string()
    })?;
    let snap: serde_json::Value = serde_json::from_str(&raw_resp).map_err(|_| {
        "无头浏览器无法核验 Google 登录账号（请检查网络或代理设置）".to_string()
    })?;
    let fetch_err = snap
        .get("fetchError")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !fetch_err.is_empty() {
        return Err("无头浏览器无法核验 Google 登录账号（请检查网络或代理设置）".to_string());
    }
    let resp_type = snap.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let status = snap.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
    if resp_type == "opaqueredirect" {
        return match cdp
            .wait_for_fetch_redirect_location(
                "/ListAccounts",
                GOOGLE_LIST_ACCOUNTS_URL,
                Duration::from_millis(250),
            )
            .await
        {
            Some(loc) if is_interactive_google_login_url(&loc) => {
                Err(BROWSER_NOT_LOGGED_IN_ERR.to_string())
            }
            Some(loc) if is_google_passive_auth_url(&loc) => {
                Err("Google 会话核验遇到被动认证中转，请稍后重试".to_string())
            }
            Some(loc) => Err(format!("Google 会话核验接口被重定向到非预期地址：{}", loc)),
            None => Err(
                "Google 会话核验接口发生了重定向（请打开独立浏览器确认 Google 登录与网络状态后重试）"
                    .to_string(),
            ),
        };
    }
    if status == 401 {
        return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
    }
    if !(200..=299).contains(&status) {
        if status == 0 {
            return Err("无头浏览器无法核验 Google 登录账号（请检查网络或代理设置）".to_string());
        }
        return Err(format!("Google 会话核验接口返回 HTTP {}", status));
    }
    let text = snap.get("text").and_then(|v| v.as_str()).unwrap_or("");
    verify_list_accounts_payload(text, email)
}

fn is_transient_nav_eval_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("execution context was destroyed")
        || lower.contains("cannot find context with specified id")
        || lower.contains("inspected target navigated or closed")
        || lower.contains("frame was detached")
}

async fn read_page_snapshot(
    cdp: &mut CdpClient,
    target_frame_id: Option<&str>,
    mut nav_info: Option<&mut NavResponseInfo>,
) -> Result<(String, String), String> {
    const MAX_ATTEMPTS: usize = 3;
    let mut last_err = String::new();
    for attempt in 0..MAX_ATTEMPTS {
        match cdp
            .eval_string(
                "JSON.stringify({ url: String(location.href || ''), text: document.body ? String(document.body.innerText || '') : '' })",
                false,
            )
            .await
        {
            Ok(raw_json_str) => {
                let page_snap: serde_json::Value = serde_json::from_str(&raw_json_str)
                    .unwrap_or_else(|_| serde_json::json!({}));
                let url = page_snap
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let text = page_snap
                    .get("text")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                return Ok((url, text));
            }
            Err(err) if is_transient_nav_eval_error(&err) && attempt + 1 < MAX_ATTEMPTS => {
                let extra = cdp
                    .wait_for_navigation_complete(
                        target_frame_id,
                        None,
                        Duration::from_millis(600),
                    )
                    .await;
                if let Some(info) = nav_info.as_deref_mut() {
                    info.merge_from(&extra);
                }
                last_err = err;
            }
            Err(err) => return Err(err),
        }
    }
    Err(last_err)
}

async fn execute_colab_cdp_session(
    cdp: &mut CdpClient,
    email: &str,
) -> Result<ColabProbeResult, String> {
    let checked_at = Utc::now().to_rfc3339();

    let _ = cdp.send_cmd("Page.enable", serde_json::json!({})).await;
    let _ = cdp.send_cmd("Network.enable", serde_json::json!({})).await;
    let _ = cdp
        .send_cmd(
            "Network.setBlockedURLs",
            serde_json::json!({ "urls": BLOCKED_RESOURCE_URLS }),
        )
        .await;

    // 去除 Headless UA 标识，避免简单风控拦截
    if let Ok(ver) = cdp
        .send_cmd("Browser.getVersion", serde_json::json!({}))
        .await
    {
        if let Some(ua) = ver.get("userAgent").and_then(|v| v.as_str()) {
            let clean_ua = ua.replace("HeadlessChrome/", "Chrome/");
            if clean_ua != ua {
                let _ = cdp
                    .send_cmd(
                        "Network.setUserAgentOverride",
                        serde_json::json!({ "userAgent": clean_ua }),
                    )
                    .await;
            }
        }
    }

    // 步骤 1：实时会话账号强核验（Fail-Closed，彻底封堵多账号串号）
    let verified_email = verify_google_session_account(cdp, email).await?;

    // 步骤 2：定向探测 /tun/m/ccu-info?authuser=<url编码email>（Cookie 模式下不注入跨域自定义头）
    let ccu_url = build_colab_ccu_info_url_checked(&verified_email)?;
    cdp.clear_buffered_events();
    let nav_res = cdp
        .send_cmd("Page.navigate", serde_json::json!({ "url": ccu_url }))
        .await?;
    let target_frame_id = nav_res
        .get("frameId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let target_loader_id = nav_res
        .get("loaderId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    if let Some(nav_err) = nav_res
        .get("errorText")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if nav_err.eq_ignore_ascii_case("net::ERR_HTTP_RESPONSE_CODE_FAILURE") {
            let err_nav = cdp
                .wait_for_main_doc_status_briefly(
                    target_frame_id.as_deref(),
                    target_loader_id.as_deref(),
                    Duration::from_millis(300),
                )
                .await;
            if err_nav
                .main_doc_url
                .as_deref()
                .is_some_and(is_interactive_google_login_url)
            {
                return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
            }
            if let Some(st) = err_nav
                .main_doc_status
                .filter(|st| !(200..=299).contains(st))
            {
                return Err(map_colab_http_status_error(st));
            }
        }
        return Err(format!("无头浏览器访问 Colab 失败: {}", nav_err));
    }

    let mut nav_info = cdp
        .wait_for_navigation_complete(
            target_frame_id.as_deref(),
            target_loader_id.as_deref(),
            PAGE_LOAD_TIMEOUT,
        )
        .await;
    let (mut final_url, mut body_text) =
        read_page_snapshot(cdp, target_frame_id.as_deref(), Some(&mut nav_info)).await?;
    cdp.drain_buffered_doc_responses(target_frame_id.as_deref(), &mut nav_info);

    // 被动认证中转容错（passive=true / passive=<正整数> / CheckCookie / SetSID 等多跳短暂跳回 Colab，总上限 4s）
    let passive_deadline = Instant::now() + Duration::from_secs(4);
    while is_google_passive_auth_url(&final_url) && Instant::now() < passive_deadline {
        let prev_url = final_url.clone();
        let prev_req_id = nav_info.main_doc_request_id.clone();
        let step_started = Instant::now();
        let step_timeout = passive_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(1200));
        let extra = cdp
            .wait_for_navigation_complete(target_frame_id.as_deref(), None, step_timeout)
            .await;
        nav_info.merge_from(&extra);
        let snap = read_page_snapshot(cdp, target_frame_id.as_deref(), Some(&mut nav_info)).await?;
        cdp.drain_buffered_doc_responses(target_frame_id.as_deref(), &mut nav_info);
        final_url = snap.0;
        body_text = snap.1;
        if final_url == prev_url
            && nav_info.main_doc_request_id == prev_req_id
            && extra.main_doc_url.is_none()
            && extra.main_doc_request_id.is_none()
            && step_started.elapsed() >= Duration::from_millis(1150)
        {
            break;
        }
    }

    let final_url_lower = final_url.to_ascii_lowercase();
    let is_blank_or_error_page = final_url.is_empty()
        || final_url_lower == "about:blank"
        || final_url_lower.starts_with("chrome-error://");

    let passive_non_2xx = is_google_passive_auth_url(&final_url)
        && nav_info
            .main_doc_status
            .is_some_and(|st| !(200..=299).contains(&st));

    if (!passive_non_2xx && is_interactive_google_login_url(&final_url))
        || (is_blank_or_error_page
            && nav_info
                .main_doc_url
                .as_deref()
                .is_some_and(is_interactive_google_login_url))
    {
        Err(BROWSER_NOT_LOGGED_IN_ERR.to_string())
    } else if !passive_non_2xx && is_google_passive_auth_url(&final_url) {
        Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string())
    } else if let Some(st) = nav_info
        .main_doc_status
        .filter(|st| !(200..=299).contains(st))
    {
        Err(map_colab_http_status_error(st))
    } else if is_blank_or_error_page {
        Err("无头浏览器未能打开 Colab 页面（请检查网络或代理设置）".to_string())
    } else if !is_exact_https_host(&final_url, "colab.research.google.com") {
        Err(format!("Colab 页面跳转到了非预期地址：{}", final_url))
    } else if let Ok(parsed) =
        colab_probe::parse_colab_response_text(&body_text, "browser_probe", &checked_at)
    {
        Ok(parsed)
    } else {
        // 仅当页面已处于 colab.research.google.com 同源 2xx 上下文时兜底一次 fetch
        cdp.clear_buffered_events();
        let ccu_url_js = serde_json::to_string(&ccu_url)
            .map_err(|e| format!("序列化 Colab 探测地址失败: {}", e))?;
        let expr = format!(
            "(async () => {{ try {{ const r = await fetch({ccu_url_js}, {{ credentials: 'include', redirect: 'manual', headers: {{ 'Accept': 'application/json' }} }}); const text = r.type === 'opaqueredirect' ? '' : await r.text(); return JSON.stringify({{ type: String(r.type || ''), status: r.status, url: String(r.url || ''), text, fetchError: '' }}); }} catch (e) {{ return JSON.stringify({{ type: '', status: 0, url: '', text: '', fetchError: String(e && e.message ? e.message : e) }}); }} }})()"
        );
        match cdp.eval_string(&expr, true).await {
            Ok(txt) => {
                let snap: serde_json::Value =
                    serde_json::from_str(&txt).unwrap_or_else(|_| serde_json::json!({}));
                let fetch_err = snap
                    .get("fetchError")
                    .and_then(|s| s.as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if !fetch_err.is_empty() {
                    return Err(
                        "无头浏览器未能获取有效的 Colab 接口响应（请检查网络或代理设置）"
                            .to_string(),
                    );
                }
                let resp_type = snap.get("type").and_then(|s| s.as_str()).unwrap_or("");
                if resp_type == "opaqueredirect" {
                    return match cdp
                        .wait_for_fetch_redirect_location(
                            "/tun/m/ccu-info",
                            &ccu_url,
                            Duration::from_millis(250),
                        )
                        .await
                    {
                        Some(loc) if is_interactive_google_login_url(&loc) => {
                            Err(BROWSER_NOT_LOGGED_IN_ERR.to_string())
                        }
                        Some(loc) if is_google_passive_auth_url(&loc) => {
                            Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string())
                        }
                        Some(loc) => Err(format!("Colab 接口被重定向到非预期地址：{}", loc)),
                        None => Err(
                            "Colab 接口发生了重定向（请打开独立浏览器确认 Google 登录与网络状态后重试）"
                                .to_string(),
                        ),
                    };
                }
                let st = snap.get("status").and_then(|s| s.as_u64()).unwrap_or(0);
                let u = snap.get("url").and_then(|s| s.as_str()).unwrap_or("");
                let t = snap.get("text").and_then(|s| s.as_str()).unwrap_or("");
                if st == 401 || is_interactive_google_login_url(u) {
                    Err(map_colab_http_status_error(401))
                } else if st == 403 {
                    Err(map_colab_http_status_error(403))
                } else if (200..=299).contains(&st) {
                    colab_probe::parse_colab_response_text(t, "browser_probe", &checked_at)
                } else if let Some(code) = u16::try_from(st).ok().filter(|&c| c > 0) {
                    Err(map_colab_http_status_error(code))
                } else {
                    Err(
                        "无头浏览器未能获取有效的 Colab 接口响应（请检查网络或代理设置）"
                            .to_string(),
                    )
                }
            }
            Err(_) => Err(
                "无头浏览器未能获取有效的 Colab 接口响应（请检查网络或代理设置）".to_string(),
            ),
        }
    }
}

async fn run_colab_cdp_session_with_client(
    port: u16,
    email: &str,
) -> (Result<ColabProbeResult, String>, Option<CdpClient>) {
    let http = match reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(e) => return (Err(e.to_string()), None),
    };

    let ws_url = match wait_for_cdp_page_ws(&http, port).await {
        Ok(url) => url,
        Err(e) => return (Err(e), None),
    };
    let mut cdp = match CdpClient::connect(&ws_url).await {
        Ok(client) => client,
        Err(e) => return (Err(e), None),
    };

    let res = execute_colab_cdp_session(&mut cdp, email).await;
    (res, Some(cdp))
}

/// 通过账号独立浏览器轻量无头 CDP 探测 Colab 剩余计算单元
pub async fn probe_colab_via_browser(
    coord: &BrowserProbeCoordinator,
    browser_path: Option<&Path>,
    profiles_root: &Path,
    email: &str,
) -> Result<ColabProbeResult, String> {
    let browser_raw = browser_path.ok_or_else(|| {
        "BROWSER_NOT_FOUND:未找到 Chrome 或 Edge，请先在「账号浏览器设置」中指定浏览器".to_string()
    })?;
    let binary = browser::resolve_browser_binary(browser_raw).ok_or_else(|| {
        format!(
            "BROWSER_NOT_FOUND:浏览器可执行文件不存在：{}",
            browser_raw.display()
        )
    })?;

    let profile_key = browser::profile_key(email);
    let profile_dir = profiles_root.join(&profile_key);
    if !profile_dir.is_dir() {
        return Err(
            "BROWSER_PROFILE_NOT_FOUND:该账号尚未创建独立浏览器配置，请先点击浏览器图标打开并登录 Google"
                .to_string(),
        );
    }

    // 全局并发度硬锁为 1：排队等待上一个无头探测彻底销毁
    let _permit = coord
        .semaphore
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| "浏览器探测信号量已关闭".to_string())?;

    // 声明在 proc_guard 之前：future 被取消时先结束进程，再释放占用
    let _lease = profile_occupancy::try_acquire(&profile_key, ProfileUse::Probe)
        .map_err(ProfileUse::busy_message)?;
    // 排队期间目录可能已被删除或随邮箱改名
    if !profile_dir.is_dir() {
        return Err(
            "BROWSER_PROFILE_NOT_FOUND:该账号的独立浏览器配置已被移除，请重新打开并登录 Google"
                .to_string(),
        );
    }

    // 拿到占用后再核查是否正在运行（绝不强杀用户已打开的浏览器窗口）
    if browser::find_running_pid(&profile_dir).is_some() {
        return Err(
            "BROWSER_RUNNING:该账号独立浏览器正在运行，请先关闭窗口后再用无头浏览器探测，或改用 Colab OAuth 直连"
                .to_string(),
        );
    }

    browser::mark_profile_owner(&profile_dir);
    let port = allocate_ephemeral_port()?;
    let mut proc_guard = spawn_headless_browser(&binary, &profile_dir, port, &profile_key, coord)?;

    let (res, maybe_cdp) = match tokio::time::timeout(
        TOTAL_PROBE_TIMEOUT,
        run_colab_cdp_session_with_client(port, email),
    )
    .await
    {
        Ok((inner, client)) => (inner, client),
        Err(_) => (
            Err("无头浏览器探测 Colab 超时（已自动回收进程）".to_string()),
            None,
        ),
    };

    // 仅在业务未超时且成功建立 CDP 会话时，于 TOTAL_PROBE_TIMEOUT 外部发送 Browser.close 并短暂等待优雅退出；
    // 业务超时则直接交由 Drop 立即强杀回收（0ms 额外等待），且绝不因关停耗时丢弃已成功结果
    if let Some(mut cdp) = maybe_cdp {
        if cdp.send_browser_close().await {
            proc_guard.wait_briefly_async(Duration::from_millis(1200)).await;
        }
    }
    drop(proc_guard);
    res
}

#[allow(dead_code)]
fn is_transient_eval_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("cannot find default execution context")
        || lower.contains("cannot find context with specified id")
        || lower.contains("execution context was destroyed")
        || lower.contains("execution context")
        || lower.contains("inspected target navigated or closed")
        || lower.contains("target closed")
    {
        return true;
    }
    lower.contains("-32000") && (lower.contains("context") || lower.contains("navigat"))
}

#[allow(dead_code)]
async fn eval_string_with_transient_retry(
    cdp: &crate::cdp::CdpClient,
    expr: &str,
    await_promise: bool,
    max_attempts: usize,
    retry_delay: Duration,
) -> Result<String, String> {
    let attempts = max_attempts.max(1);
    let mut last_err = String::new();
    for attempt in 0..attempts {
        match cdp.eval_string(expr, await_promise).await {
            Ok(val) => return Ok(val),
            Err(err) => {
                let transient = is_transient_eval_error(&err);
                last_err = err;
                if transient && attempt + 1 < attempts {
                    tokio::time::sleep(retry_delay).await;
                    continue;
                }
                return Err(last_err);
            }
        }
    }
    Err(last_err)
}

/// 在共享 `crate::cdp::CdpClient` 上执行 `ListAccounts` 会话核验，
/// 返回规范化后的活跃目标邮箱，或 `BROWSER_NOT_LOGGED_IN` / `BROWSER_ACCOUNT_MISMATCH`。
#[allow(dead_code)]
pub async fn verify_google_session_on_cdp(
    cdp: &crate::cdp::CdpClient,
    email: &str,
) -> Result<String, String> {
    let cur_url = eval_string_with_transient_retry(
        cdp,
        "String(location.href || '')",
        false,
        3,
        Duration::from_millis(300),
    )
    .await
    .unwrap_or_default();

    let url_js = serde_json::to_string(GOOGLE_LIST_ACCOUNTS_URL)
        .map_err(|e| format!("序列化核验地址失败: {}", e))?;

    // 如果当前不在 accounts.google.com，先尝试在同源或通过导航打开 ListAccounts
    if !is_exact_https_host(cur_url.trim(), "accounts.google.com") {
        let nav_res = cdp
            .send(
                "Page.navigate",
                serde_json::json!({ "url": GOOGLE_LIST_ACCOUNTS_URL }),
            )
            .await?;
        if let Some(nav_err) = nav_res
            .get("errorText")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Err(format!("访问 Google 会话核验失败: {}", nav_err));
        }

        let nav_deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < nav_deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
            match cdp
                .eval_string(
                    "JSON.stringify({ url: String(location.href || ''), ready: String(document.readyState || ''), text: document.body ? String(document.body.innerText || '') : '' })",
                    false,
                )
                .await
            {
                Ok(raw) => {
                    if let Ok(snap) = serde_json::from_str::<serde_json::Value>(&raw) {
                        let u = snap.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                        let ready = snap.get("ready").and_then(|v| v.as_str()).unwrap_or("");
                        let body = snap.get("text").and_then(|v| v.as_str()).unwrap_or("");
                        if is_exact_https_host(u, "accounts.google.com") {
                            if !body.trim().is_empty() {
                                if let Ok(matched) = verify_list_accounts_payload(body, email) {
                                    return Ok(matched);
                                }
                            }
                            if ready == "complete" || ready == "interactive" {
                                break;
                            }
                        }
                    }
                }
                Err(err) if is_transient_eval_error(&err) => continue,
                Err(_) => continue,
            }
        }
    }

    let final_url = eval_string_with_transient_retry(
        cdp,
        "String(location.href || '')",
        false,
        3,
        Duration::from_millis(300),
    )
    .await
    .unwrap_or_default();
    let final_url_trimmed = final_url.trim();
    let final_url_lower = final_url_trimmed.to_ascii_lowercase();
    if final_url_trimmed.is_empty()
        || final_url_lower == "about:blank"
        || final_url_lower.starts_with("chrome-error://")
    {
        return Err("未能打开 Google 会话核验页面（请检查网络或代理设置）".to_string());
    }
    if !is_exact_https_host(final_url_trimmed, "accounts.google.com") {
        return Err(format!(
            "Google 会话核验跳转到了非预期地址：{}",
            final_url_trimmed
        ));
    }

    let _ = cdp.send("Network.enable", serde_json::json!({})).await;
    let mut net_rx = cdp.subscribe_events();
    let expr = format!(
        "(async () => {{ try {{ const r = await fetch({url_js}, {{ method: 'POST', credentials: 'include', redirect: 'manual' }}); const text = r.type === 'opaqueredirect' ? '' : await r.text(); return JSON.stringify({{ type: String(r.type || ''), status: r.status, url: String(r.url || ''), text, fetchError: '' }}); }} catch (e) {{ return JSON.stringify({{ type: '', status: 0, url: '', text: '', fetchError: String(e && e.message ? e.message : e) }}); }} }})()"
    );
    let raw_resp = eval_string_with_transient_retry(
        cdp,
        &expr,
        true,
        3,
        Duration::from_millis(300),
    )
    .await
    .map_err(|_| "无法核验 Google 登录账号（请检查网络或代理设置）".to_string())?;
    let snap: serde_json::Value = serde_json::from_str(&raw_resp)
        .map_err(|_| "无法核验 Google 登录账号（请检查网络或代理设置）".to_string())?;
    let fetch_err = snap
        .get("fetchError")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    if !fetch_err.is_empty() {
        return Err("无法核验 Google 登录账号（请检查网络或代理设置）".to_string());
    }
    let resp_type = snap.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let status = snap.get("status").and_then(|v| v.as_u64()).unwrap_or(0);
    if resp_type == "opaqueredirect" {
        return match wait_for_shared_cdp_fetch_redirect_location(
            &mut net_rx,
            "/ListAccounts",
            GOOGLE_LIST_ACCOUNTS_URL,
            Duration::from_millis(250),
        )
        .await
        {
            Some(loc) if is_interactive_google_login_url(&loc) => {
                Err(BROWSER_NOT_LOGGED_IN_ERR.to_string())
            }
            Some(loc) if is_google_passive_auth_url(&loc) => Err(
                "Google 会话核验遇到被动认证中转，请稍后重试".to_string(),
            ),
            Some(loc) => Err(format!("Google 会话核验接口被重定向到非预期地址：{}", loc)),
            None => Err(BROWSER_NOT_LOGGED_IN_ERR.to_string()),
        };
    }
    if status == 401 {
        return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
    }
    if !(200..=299).contains(&status) {
        if status == 0 {
            return Err("无法核验 Google 登录账号（请检查网络或代理设置）".to_string());
        }
        return Err(format!("Google 会话核验接口返回 HTTP {}", status));
    }
    let text = snap.get("text").and_then(|v| v.as_str()).unwrap_or("");
    verify_list_accounts_payload(text, email)
}

/// 异步取消安全的后台标签页清理守卫：
/// - 正常路径显式调用 `close().await`
/// - 若外层 future 被 `timeout`/`select`/abort 取消或发生 panic，`Drop` 通过当前 Tokio runtime 异步补发 `Target.closeTarget`，防止后台标签页泄漏
struct OpenTabCloseGuard {
    cdp_port: u16,
    target_id: String,
    closed: bool,
}

impl OpenTabCloseGuard {
    fn new(cdp_port: u16, target_id: String) -> Self {
        Self {
            cdp_port,
            target_id,
            closed: false,
        }
    }

    async fn close(mut self, main_cdp: &crate::cdp::CdpClient) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = main_cdp
            .send_with_timeout(
                "Target.closeTarget",
                serde_json::json!({ "targetId": self.target_id }),
                Duration::from_secs(4),
            )
            .await;
    }
}

impl Drop for OpenTabCloseGuard {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let port = self.cdp_port;
        let target_id = self.target_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let close_url = format!("http://127.0.0.1:{}/json/close/{}", port, target_id);
                if let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(3))
                    .no_proxy()
                    .build()
                {
                    let _ = client.get(&close_url).send().await;
                }
            });
        }
    }
}

/// 从 `crate::cdp::CdpClient` 的 `Network.*` 广播事件中提取某次 fetch 请求的 3xx `Location` 头
async fn wait_for_shared_cdp_fetch_redirect_location(
    rx: &mut tokio::sync::broadcast::Receiver<crate::cdp::CdpEvent>,
    expected_url_fragment: &str,
    base_url: &str,
    timeout: Duration,
) -> Option<String> {
    let mut matched_request_ids: HashSet<String> = HashSet::new();
    let deadline = Instant::now() + timeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(ev)) => {
                let val = serde_json::json!({
                    "method": ev.method,
                    "params": ev.params,
                });
                if let Some(req_id) =
                    CdpClient::event_matches_fetch_fragment(&val, expected_url_fragment)
                {
                    matched_request_ids.insert(req_id);
                }
                if !matched_request_ids.is_empty() {
                    if let Some(loc) = CdpClient::extract_redirect_location_for_requests(
                        &val,
                        &matched_request_ids,
                    ) {
                        return Some(resolve_redirect_location(base_url, &loc));
                    }
                }
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break,
            Err(_) => break,
        }
    }
    None
}

/// 在已登录且通过 `ListAccounts` 校验的可见浏览器中，用后台临时标签页采集 Colab 剩余计算单元，
/// 无论成功、失败或异步取消都保证关闭该临时标签页。
#[allow(dead_code)]
pub async fn probe_colab_on_open_cdp(
    main_cdp: &crate::cdp::CdpClient,
    cdp_port: u16,
    verified_email: &str,
) -> Result<ColabProbeResult, String> {
    let ccu_url = build_colab_ccu_info_url_checked(verified_email)?;
    let checked_at = Utc::now().to_rfc3339();

    let created = main_cdp
        .send(
            "Target.createTarget",
            serde_json::json!({
                "url": ccu_url,
                "background": true
            }),
        )
        .await
        .map_err(|e| format!("创建 Colab 后台采集标签页失败: {}", e))?;

    let target_id = created
        .get("targetId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "创建 Colab 后台标签页未返回 targetId".to_string())?
        .to_string();

    let tab_guard = OpenTabCloseGuard::new(cdp_port, target_id.clone());

    let res = async {
        probe_colab_in_target_tab(cdp_port, &target_id, &ccu_url, &checked_at).await
    }
    .await;

    tab_guard.close(main_cdp).await;

    res
}

#[allow(dead_code)]
async fn probe_colab_in_target_tab(
    cdp_port: u16,
    target_id: &str,
    ccu_url: &str,
    checked_at: &str,
) -> Result<ColabProbeResult, String> {
    let ws_url = crate::cdp::wait_for_target_ws(cdp_port, target_id, Duration::from_secs(5)).await?;
    let tab_cdp = crate::cdp::CdpClient::connect(&ws_url).await?;
    let _ = tab_cdp.send("Page.enable", serde_json::json!({})).await;
    let _ = tab_cdp.send("Runtime.enable", serde_json::json!({})).await;
    let _ = tab_cdp.send("Network.enable", serde_json::json!({})).await;

    const SNAP_EXPR: &str = "JSON.stringify({ url: String(location.href || ''), ready: String(document.readyState || ''), text: document.body ? String(document.body.innerText || '') : '' })";
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut final_url = String::new();
    let mut body_text = String::new();
    let mut interactive_login_hits: u8 = 0;

    while Instant::now() < deadline {
        if tab_cdp.is_closed() {
            return Err("Colab 采集标签页已被提前关闭".to_string());
        }
        match tab_cdp.eval_string(SNAP_EXPR, false).await {
            Ok(raw) => {
                if let Ok(snap) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let url = snap
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let ready = snap
                        .get("ready")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let text = snap
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();

                    if !url.is_empty() && !url.eq_ignore_ascii_case("about:blank") {
                        final_url = url.clone();
                        body_text = text.clone();
                    }

                    if url.is_empty()
                        || url.eq_ignore_ascii_case("about:blank")
                        || is_google_passive_auth_url(&url)
                    {
                        interactive_login_hits = 0;
                    } else if is_exact_https_host(&url, "colab.research.google.com") {
                        interactive_login_hits = 0;
                        if let Ok(parsed) =
                            colab_probe::parse_colab_response_text(&text, "browser_probe", checked_at)
                        {
                            return Ok(parsed);
                        }
                        if ready == "complete" {
                            // 稳定确认期 250ms，确认仍停留在 colab.research.google.com 再跳出进入同源 fetch 兜底
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            if let Ok(confirm_raw) = eval_string_with_transient_retry(
                                &tab_cdp,
                                SNAP_EXPR,
                                false,
                                2,
                                Duration::from_millis(150),
                            )
                            .await
                            {
                                if let Ok(csnap) =
                                    serde_json::from_str::<serde_json::Value>(&confirm_raw)
                                {
                                    let curl = csnap
                                        .get("url")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .trim()
                                        .to_string();
                                    let ctext = csnap
                                        .get("text")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("")
                                        .to_string();
                                    if !curl.is_empty() && !curl.eq_ignore_ascii_case("about:blank") {
                                        final_url = curl.clone();
                                        body_text = ctext.clone();
                                    }
                                    if is_exact_https_host(&curl, "colab.research.google.com") {
                                        if let Ok(parsed) = colab_probe::parse_colab_response_text(
                                            &ctext,
                                            "browser_probe",
                                            checked_at,
                                        ) {
                                            return Ok(parsed);
                                        }
                                        break;
                                    }
                                    continue;
                                }
                            }
                            break;
                        }
                    } else if is_interactive_google_login_url(&url) && ready == "complete" {
                        interactive_login_hits = interactive_login_hits.saturating_add(1);
                        if interactive_login_hits >= 2 {
                            return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
                        }
                    } else {
                        interactive_login_hits = 0;
                    }
                }
            }
            Err(err) if is_transient_eval_error(&err) => {
                // 页面跳转或执行上下文瞬态重建，继续轮询等待
                if tab_cdp.is_closed() {
                    return Err("Colab 采集标签页已被提前关闭".to_string());
                }
            }
            Err(_) => {
                if tab_cdp.is_closed() {
                    return Err("Colab 采集标签页已被提前关闭".to_string());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let final_url_lower = final_url.to_ascii_lowercase();
    if final_url.is_empty()
        || final_url_lower == "about:blank"
        || final_url_lower.starts_with("chrome-error://")
    {
        return Err("未能打开 Colab 采集标签页（请检查网络或代理设置）".to_string());
    }
    if is_google_passive_auth_url(&final_url) {
        return Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string());
    }
    if is_interactive_google_login_url(&final_url) {
        return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
    }
    if !is_exact_https_host(&final_url, "colab.research.google.com") {
        return Err(format!("Colab 页面跳转到了非预期地址：{}", final_url));
    }

    if let Ok(parsed) =
        colab_probe::parse_colab_response_text(&body_text, "browser_probe", checked_at)
    {
        return Ok(parsed);
    }

    // 同源 fetch 兜底（瞬态执行上下文错误最多重试 3 次，配合 CDP Network 事件检查真实重定向目标）
    let mut active_fetch_url = ccu_url.to_string();
    let mut snap: serde_json::Value = serde_json::json!({});
    let mut opaque_attempts: u8 = 0;
    loop {
        if tab_cdp.is_closed() {
            return Err("Colab 采集标签页已被提前关闭".to_string());
        }
        let mut net_rx = tab_cdp.subscribe_events();
        let ccu_url_js = serde_json::to_string(&active_fetch_url)
            .map_err(|e| format!("序列化 Colab 探测地址失败: {}", e))?;
        let expr = format!(
            "(async () => {{ try {{ const r = await fetch({ccu_url_js}, {{ credentials: 'include', redirect: 'manual', headers: {{ 'Accept': 'application/json' }} }}); const text = r.type === 'opaqueredirect' ? '' : await r.text(); return JSON.stringify({{ type: String(r.type || ''), status: r.status, url: String(r.url || ''), text, fetchError: '' }}); }} catch (e) {{ return JSON.stringify({{ type: '', status: 0, url: '', text: '', fetchError: String(e && e.message ? e.message : e) }}); }} }})()"
        );
        let txt = eval_string_with_transient_retry(
            &tab_cdp,
            &expr,
            true,
            3,
            Duration::from_millis(350),
        )
        .await
        .map_err(|_| {
            if tab_cdp.is_closed() {
                "Colab 采集标签页已被提前关闭".to_string()
            } else {
                "未能获取有效的 Colab 接口响应（请检查网络或代理设置）".to_string()
            }
        })?;
        snap = serde_json::from_str(&txt).unwrap_or_else(|_| serde_json::json!({}));
        let fetch_err = snap
            .get("fetchError")
            .and_then(|s| s.as_str())
            .map(str::trim)
            .unwrap_or("");
        if !fetch_err.is_empty() {
            return Err("未能获取有效的 Colab 接口响应（请检查网络或代理设置）".to_string());
        }
        let resp_type = snap.get("type").and_then(|s| s.as_str()).unwrap_or("");
        if resp_type != "opaqueredirect" {
            break;
        }

        // 先通过 CDP Network 响应头确认真实重定向 Location，区分交互登录页、被动跳与同域规范化重定向
        let redirect_loc = wait_for_shared_cdp_fetch_redirect_location(
            &mut net_rx,
            "/tun/m/ccu-info",
            &active_fetch_url,
            Duration::from_millis(300),
        )
        .await;
        if let Some(loc) = redirect_loc {
            if is_interactive_google_login_url(&loc) {
                return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
            }
            if is_exact_https_host(&loc, "colab.research.google.com")
                && loc != active_fetch_url
                && opaque_attempts < 2
            {
                active_fetch_url = loc;
                opaque_attempts = opaque_attempts.saturating_add(1);
                continue;
            }
            if is_google_passive_auth_url(&loc) {
                if opaque_attempts >= 2 {
                    return Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string());
                }
                opaque_attempts = opaque_attempts.saturating_add(1);
                tokio::time::sleep(Duration::from_millis(800)).await;
                continue;
            }
            return Err(format!("Colab 接口被重定向到非预期地址：{}", loc));
        }

        // 未捕获到 Location 头时再检查顶层标签页 URL，绝不把未知重定向静默误判为未登录
        let cur_href = eval_string_with_transient_retry(
            &tab_cdp,
            "String(location.href || '')",
            false,
            2,
            Duration::from_millis(150),
        )
        .await
        .unwrap_or_default();
        if is_google_passive_auth_url(cur_href.trim()) {
            return Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string());
        }
        if is_interactive_google_login_url(cur_href.trim()) {
            return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
        }
        if opaque_attempts >= 1 {
            return Err(
                "Colab 接口发生了重定向（请打开独立浏览器确认 Google 登录与网络状态后重试）"
                    .to_string(),
            );
        }
        opaque_attempts = opaque_attempts.saturating_add(1);
        tokio::time::sleep(Duration::from_millis(800)).await;
        if tab_cdp.is_closed() {
            return Err("Colab 采集标签页已被提前关闭".to_string());
        }
        let recheck_href = eval_string_with_transient_retry(
            &tab_cdp,
            "String(location.href || '')",
            false,
            2,
            Duration::from_millis(150),
        )
        .await
        .unwrap_or_default();
        if is_google_passive_auth_url(recheck_href.trim()) {
            return Err("Colab 页面登录态跳转超时，请检查网络或代理设置".to_string());
        }
        if is_interactive_google_login_url(recheck_href.trim()) {
            return Err(BROWSER_NOT_LOGGED_IN_ERR.to_string());
        }
    }
    let st = snap.get("status").and_then(|s| s.as_u64()).unwrap_or(0);
    let u = snap.get("url").and_then(|s| s.as_str()).unwrap_or("");
    let t = snap.get("text").and_then(|s| s.as_str()).unwrap_or("");
    if st == 401 || is_interactive_google_login_url(u) {
        Err(map_colab_http_status_error(401))
    } else if st == 403 {
        Err(map_colab_http_status_error(403))
    } else if (200..=299).contains(&st) {
        colab_probe::parse_colab_response_text(t, "browser_probe", checked_at)
    } else if let Some(code) = u16::try_from(st).ok().filter(|&c| c > 0) {
        Err(map_colab_http_status_error(code))
    } else {
        Err("未能获取有效的 Colab 接口响应（请检查网络或代理设置）".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_headless_probe_args_include_silence_and_isolation_flags() {
        let dir = Path::new("E:\\Profiles\\abcdef123456");
        let args: Vec<String> = build_headless_probe_args(dir, 9333)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.iter().any(|a| a == "--user-data-dir=E:\\Profiles\\abcdef123456"));
        assert!(args.iter().any(|a| a == "--remote-debugging-port=9333"));
        assert!(args.iter().any(|a| a == "--headless=new"));
        assert!(args.iter().any(|a| a == "--mute-audio"));
        assert!(args.iter().any(|a| a == "--disable-extensions"));
        assert!(args.iter().any(|a| a == "--window-position=-32000,-32000"));
    }

    #[test]
    fn test_coordinator_tracks_active_profiles_for_status_isolation() {
        let coord = BrowserProbeCoordinator::new();
        assert!(!coord.is_profile_probing("abcdef123456"));
        coord.register("abcdef123456", 999999);
        assert!(coord.is_profile_probing("abcdef123456"));
        assert!(coord.active_profile_keys().contains("abcdef123456"));
    }

    #[tokio::test]
    async fn test_probe_rejects_missing_profile_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let fake_exe = tmp.path().join("chrome.exe");
        std::fs::write(&fake_exe, b"bin").unwrap();
        let coord = BrowserProbeCoordinator::new();
        let err = probe_colab_via_browser(&coord, Some(&fake_exe), tmp.path(), "none@gmail.com")
            .await
            .unwrap_err();
        assert!(err.starts_with("BROWSER_PROFILE_NOT_FOUND:"));
    }

    #[test]
    fn test_navigation_event_ignores_about_blank_and_matches_target_frame() {
        let mut committed = false;
        let blank_nav = serde_json::json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "url": "about:blank" } }
        });
        assert!(!CdpClient::inspect_navigation_event(&blank_nav, Some("F1"), &mut committed));
        assert!(!committed);

        let premature_stop = serde_json::json!({
            "method": "Page.frameStoppedLoading",
            "params": { "frameId": "F1" }
        });
        assert!(!CdpClient::inspect_navigation_event(&premature_stop, Some("F1"), &mut committed));

        let real_nav = serde_json::json!({
            "method": "Page.frameNavigated",
            "params": { "frame": { "id": "F1", "url": "https://colab.research.google.com/tun/m/ccu-info" } }
        });
        assert!(!CdpClient::inspect_navigation_event(&real_nav, Some("F1"), &mut committed));
        assert!(committed);

        // 其他子 frame 完成事件不会误触发主 frame 结束
        let subframe_stop = serde_json::json!({
            "method": "Page.frameStoppedLoading",
            "params": { "frameId": "F2" }
        });
        assert!(!CdpClient::inspect_navigation_event(&subframe_stop, Some("F1"), &mut committed));

        assert!(CdpClient::inspect_navigation_event(&premature_stop, Some("F1"), &mut committed));
    }
}
