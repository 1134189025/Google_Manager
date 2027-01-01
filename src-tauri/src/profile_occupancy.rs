//! 账号浏览器配置目录的进程内占用表：检测、自动化、手动打开、重置、清缓存、删除与改名都从这里取得占用。
//!
//! 取得占用只做即时尝试，从不排队，因此持有数据库锁时也可以调用，不会与数据库锁互相等待。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::browser;

/// 浏览器启动后到能被运行检测识别为止的最长等待
const LAUNCH_REGISTER_TIMEOUT: Duration = Duration::from_secs(60);
/// 无法跟踪启动进程时（macOS 经 open 启动）的最长等待
const UNTRACKED_REGISTER_TIMEOUT: Duration = Duration::from_secs(15);
/// 启动进程可能转交给另一个进程后退出，退出后再留一小段时间等待识别
const EXIT_GRACE: Duration = Duration::from_secs(3);
const LAUNCH_REGISTER_POLL: Duration = Duration::from_millis(100);
/// 连续点击「打开」时，等待上一次打开完成的最长时间；须长于 EXIT_GRACE
const OPEN_RETRY_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileUse {
    Probe,
    Automation,
    Open,
    Reset,
    ClearCache,
    Delete,
    CleanOrphan,
    Rename,
}

impl ProfileUse {
    pub fn describe(self) -> &'static str {
        match self {
            Self::Probe => "正在进行后台检测",
            Self::Automation => "正在执行自动化任务",
            Self::Open => "正在打开浏览器",
            Self::Reset => "正在重置浏览器配置",
            Self::ClearCache => "正在清理浏览器缓存",
            Self::Delete => "正在删除浏览器配置",
            Self::CleanOrphan => "正在清理孤立浏览器配置",
            Self::Rename => "正在修改邮箱",
        }
    }

    pub fn busy_message(self) -> String {
        format!("该账号{}，请等待完成后再试", self.describe())
    }
}

static HOLDERS: Mutex<BTreeMap<String, ProfileUse>> = Mutex::new(BTreeMap::new());

fn holders() -> MutexGuard<'static, BTreeMap<String, ProfileUse>> {
    HOLDERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// 一个配置目录的占用，丢弃时释放
#[derive(Debug)]
pub struct ProfileLease {
    profile_key: String,
}

impl Drop for ProfileLease {
    fn drop(&mut self) {
        holders().remove(&self.profile_key);
    }
}

/// 取得占用；已被占用时返回当前用途
pub fn try_acquire(profile_key: &str, usage: ProfileUse) -> Result<ProfileLease, ProfileUse> {
    let mut table = holders();
    if let Some(current) = table.get(profile_key) {
        return Err(*current);
    }
    table.insert(profile_key.to_string(), usage);
    Ok(ProfileLease {
        profile_key: profile_key.to_string(),
    })
}

/// 任意一个正在进行的占用
pub fn any_active() -> Option<ProfileUse> {
    holders().values().next().copied()
}

/// 为手动打开取得占用；上一次打开尚未完成时稍候重试。会阻塞线程，不能在持有数据库锁时调用
pub fn acquire_for_open(profile_key: &str) -> Result<ProfileLease, ProfileUse> {
    let deadline = Instant::now() + OPEN_RETRY_TIMEOUT;
    loop {
        match try_acquire(profile_key, ProfileUse::Open) {
            Err(ProfileUse::Open) if Instant::now() < deadline => {
                std::thread::sleep(LAUNCH_REGISTER_POLL);
            }
            outcome => return outcome,
        }
    }
}

/// 等到浏览器能被识别为运行；启动进程已退出且仍未识别到时提前结束
fn wait_until_registered(dir: &Path, mut process: Option<browser::LaunchedProcess>) {
    let mut deadline = Instant::now()
        + if process.is_some() {
            LAUNCH_REGISTER_TIMEOUT
        } else {
            UNTRACKED_REGISTER_TIMEOUT
        };
    while !browser::is_running(dir) {
        if process.as_mut().is_some_and(|p| p.has_exited()) {
            process = None;
            deadline = deadline.min(Instant::now() + EXIT_GRACE);
        }
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(LAUNCH_REGISTER_POLL);
    }
}

/// 持有占用打开浏览器，并为配置目录补写归属标记。新启动的浏览器要过一会儿才能被运行检测识别，期间由后台线程继续持有占用
pub fn open_with_lease(
    lease: ProfileLease,
    profile_dir: &Path,
    open: impl FnOnce() -> Result<browser::OpenBrowserResult, String>,
) -> Result<browser::OpenBrowserResult, String> {
    let result = open();
    browser::mark_profile_owner(profile_dir);
    let mut result = result?;
    if result.action == browser::ACTION_LAUNCHED {
        let dir = profile_dir.to_path_buf();
        let process = result.process.take();
        // 线程创建失败时闭包连同占用一起被丢弃，不会残留
        let _ = std::thread::Builder::new()
            .name("gm-browser-open".to_string())
            .spawn(move || {
                let _lease = lease;
                wait_until_registered(&dir, process);
            });
    }
    Ok(result)
}
