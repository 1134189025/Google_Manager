//! 账号独立浏览器：每个账号对应一个 Chrome / Edge 配置目录（--user-data-dir）
//!
//! 运行检测：
//! - Windows（已在本机 Chrome 与 Edge 实测确认）：
//!   Chromium 在 Windows 上用一个隐藏的消息窗口实现单实例，
//!   类名 `Chrome_MessageWindow`，标题为配置目录的绝对路径。
//!   标题比较不区分大小写，但必须是反斜杠分隔、无结尾分隔符的形式。
//!   用 FindWindowExW(HWND_MESSAGE, ...) 按目录查找即可拿到浏览器主进程号，
//!   不必扫描进程，也不会与浏览器争抢 lockfile；管理器重启后同样有效。
//! - macOS（已在本机 Chrome 实测确认）：
//!   Chromium 在配置目录里放一个符号链接 `SingletonLock`，指向 `<主机名>-<主进程号>`。
//!   读链接拿到进程号，再核对该进程仍存在、且启动时间不晚于链接的创建时间
//!   （浏览器崩溃后链接会残留，进程号可能已被别的程序复用）。
//!
//! 本模块不访问数据库：设置由命令层读出后以 `BrowserSettings` 传入。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::profile_occupancy::ProfileUse;

/// 设置键：浏览器程序路径（未设置时自动检测）
pub const SETTING_BROWSER_PATH: &str = "browser.path";
/// 设置键：配置根目录（首次保存设置后写入）
pub const SETTING_PROFILES_ROOT: &str = "browser.profiles_root";

/// 设置键：本套数据的随机标识，用来辨认配置目录归属
pub const SETTING_PROFILES_OWNER: &str = "browser.profiles_owner";

/// 配置目录内的归属标记文件，内容只有标识本身
const OWNER_MARKER_FILE: &str = ".gm-owner";
const OWNER_MARKER_MAX_BYTES: u64 = 128;

/// 未设置时不写标记，也不把任何目录认作自己的
static OWNER_ID: OnceLock<String> = OnceLock::new();

/// 首次打开时进入的 Google 登录页
pub const LOGIN_URL: &str = "https://accounts.google.com/";

/// 配置目录名长度（sha256 十六进制前缀）
const PROFILE_KEY_LEN: usize = 12;

/// 原子重置用的同级暂存目录前缀（不满足 12 位十六进制 profile_key，不会被误统计或打开）
const RESET_STAGING_PREFIX: &str = ".gm-resetting-";
/// 重置结果中最多保留的错误详情条数
const MAX_RESET_ERRORS: usize = 10;
/// 优雅关闭等待超时
const GRACEFUL_CLOSE_TIMEOUT: Duration = Duration::from_millis(3500);
/// 强杀兜底后等待进程退出的超时
const FORCE_CLOSE_TIMEOUT: Duration = Duration::from_millis(2000);
/// 轮询进程退出间隔
const CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// 目录原子重命名遇短暂句柄占用时的最大重试次数（总计约 2 秒）
const REMOVE_RETRY_ATTEMPTS: usize = 20;
/// 目录重命名重试间隔
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(100);

static RESET_STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

pub const STATUS_NONE: &str = "none";
pub const STATUS_CREATED: &str = "created";
#[cfg(windows)]
pub const STATUS_BACKGROUND: &str = "background";
#[cfg(windows)]
pub const STATUS_UNKNOWN: &str = "unknown";
pub const STATUS_RUNNING: &str = "running";

pub const ACTION_LAUNCHED: &str = "launched";
pub const ACTION_FOCUSED: &str = "focused";
pub const ACTION_NEW_WINDOW: &str = "new_window";

/// 配置根目录下可安全删除的缓存目录
const ROOT_CACHE_DIRS: &[&str] = &[
    "GrShaderCache",
    "ShaderCache",
    "GraphiteDawnCache",
    "BrowserMetrics",
    "DeferredBrowserMetrics",
];

/// 每个 Chrome 用户（Default / Profile N）下可安全删除的缓存目录；
/// 刻意不含 Network（cookie）、Local Storage、IndexedDB、Login Data、Preferences
const PROFILE_CACHE_DIRS: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnWebGPUCache",
    "DawnGraphiteCache",
    "Service Worker/CacheStorage",
    "Service Worker/ScriptCache",
];

/// 已保存的浏览器设置（均为规范化后的值）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserSettings {
    pub browser_path: Option<String>,
    pub profiles_root: Option<String>,
}

/// 前端提交的设置（嵌套载荷，字段为 snake_case）
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BrowserSettingsInput {
    #[serde(default)]
    pub browser_path: Option<String>,
    #[serde(default)]
    pub profiles_root: Option<String>,
}

/// 返回给前端的设置视图
#[derive(Debug, Clone, Serialize)]
pub struct BrowserSettingsView {
    /// 用户手动指定的浏览器程序（未指定为 None）
    pub browser_path: Option<String>,
    /// 自动检测到的浏览器程序
    pub detected_browser_path: Option<String>,
    /// 实际将使用的浏览器程序
    pub effective_browser_path: Option<String>,
    /// 已保存的配置根目录（未保存为 None）
    pub profiles_root: Option<String>,
    /// 默认配置根目录
    pub default_profiles_root: String,
    /// 实际使用的配置根目录
    pub effective_profiles_root: String,
    /// 是否已确认过配置根目录（首次打开前需要确认）
    pub configured: bool,
    /// 运行平台：`windows` / `macos` / `linux`，前端据此决定选择框的文件类型与提示文案
    pub platform: String,
}

#[derive(Debug, Serialize)]
pub struct OpenBrowserResult {
    pub action: String,
    pub first_launch: bool,
    /// 新启动的浏览器进程；经 macOS `open` 启动时无法跟踪，为 None
    #[serde(skip)]
    pub process: Option<LaunchedProcess>,
}

/// 已启动的浏览器进程，只用来判断是否退出；丢弃时不影响浏览器
#[derive(Debug)]
pub struct LaunchedProcess {
    /// Unix 上由回收线程 wait 之后置位
    #[cfg(unix)]
    exited: Arc<AtomicBool>,
    #[cfg(not(unix))]
    child: std::process::Child,
}

impl LaunchedProcess {
    pub fn has_exited(&mut self) -> bool {
        #[cfg(unix)]
        {
            self.exited.load(Ordering::SeqCst)
        }
        #[cfg(not(unix))]
        {
            matches!(self.child.try_wait(), Ok(Some(_)))
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ClearCacheResult {
    pub cleared: usize,
    pub skipped_running: usize,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct DeleteProfilesResult {
    pub deleted: usize,
    pub skipped: usize,
}

/// 完全重置配置目录的结果
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ResetProfilesResult {
    /// 成功彻底重置（删除）的配置目录数量
    pub reset: usize,
    /// 重置前自动关闭的运行中浏览器数量
    pub closed_running: usize,
    /// 因正在运行且未关闭（或关闭失败）而跳过的数量
    pub skipped_running: usize,
    /// 未找到配置目录（本来就是全新未创建状态）的数量
    pub not_found: usize,
    /// 因目录占用、权限等原因删除失败的数量
    pub failed: usize,
    /// 释放的磁盘字节数（含 macOS 缓存镜像）
    pub freed_bytes: u64,
    /// 失败项的简要原因（最多保留若干条供前端提示）
    pub errors: Vec<String>,
}

impl ResetProfilesResult {
    pub fn merge(&mut self, other: Self) {
        self.reset += other.reset;
        self.closed_running += other.closed_running;
        self.skipped_running += other.skipped_running;
        self.not_found += other.not_found;
        self.failed += other.failed;
        self.freed_bytes += other.freed_bytes;
        for message in other.errors {
            push_reset_error(&mut self.errors, message);
        }
    }
}

/// 配置目录的归属
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileOwnership {
    Ours,
    Foreign,
    Unmarked,
    /// 标记读取失败、超长或内容异常
    Unverified,
}

/// 批量操作结果，附带因被占用或无法确认归属而跳过的配置
#[derive(Debug, Clone, Default, Serialize)]
pub struct WithSkips<T> {
    #[serde(flatten)]
    pub result: T,
    pub skipped_busy: usize,
    /// 跳过原因（最多保留若干条供前端提示）
    pub skip_reasons: Vec<String>,
    pub skipped_unmarked: usize,
    pub skipped_foreign: usize,
    pub skipped_unverified: usize,
    /// 因归属而保留的目录名及原因（最多保留若干条）
    pub unowned_dirs: Vec<String>,
}

impl<T> WithSkips<T> {
    pub fn skip_busy(&mut self, label: &str, holder: ProfileUse) {
        self.skipped_busy += 1;
        push_reset_error(&mut self.skip_reasons, format!("{} {}", label, holder.describe()));
    }

    /// `account` 为目录对应的账号邮箱，没有对应账号时为 None
    pub fn skip_unowned(
        &mut self,
        profile_key: &str,
        account: Option<&str>,
        ownership: ProfileOwnership,
    ) {
        let (count, reason) = match ownership {
            ProfileOwnership::Ours => return,
            ProfileOwnership::Foreign => (&mut self.skipped_foreign, "属于另一套数据"),
            ProfileOwnership::Unmarked => (&mut self.skipped_unmarked, "没有归属标记"),
            ProfileOwnership::Unverified => (&mut self.skipped_unverified, "归属标记无法读取"),
        };
        *count += 1;
        let detail = match account {
            Some(email) => format!("{}（{}，{}）", profile_key, email, reason),
            None => format!("{}（{}）", profile_key, reason),
        };
        push_reset_error(&mut self.unowned_dirs, detail);
    }
}

/// 关闭运行中独立浏览器实例的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    /// 目标配置本就未运行
    NotRunning,
    /// 已成功关闭（优雅退出或强杀兜底）
    Closed,
    /// 超时后依然检测到运行中
    StillRunning,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct BrowserUsage {
    pub profiles: usize,
    pub total_bytes: u64,
    pub orphan_profiles: usize,
    pub orphan_bytes: u64,
}

// ─── 纯函数 ─────────────────────────────────────────────────────────

/// 由邮箱计算配置目录名：sha256(小写(去首尾空格(email))) 的前 12 位十六进制
pub fn profile_key(email: &str) -> String {
    let normalized = email.trim().to_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    digest
        .iter()
        .take(PROFILE_KEY_LEN / 2)
        .map(|byte| format!("{:02x}", byte))
        .collect()
}

/// 是否是本模块生成的配置目录名（12 位小写十六进制），用于「清理全部」时避开无关目录
pub fn is_profile_key(name: &str) -> bool {
    name.len() == PROFILE_KEY_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// 对 Windows 路径段做词法归约：折叠空段、丢弃 `.`、遇到 `..` 弹出上一普通段（有根时不越过根）
fn reduce_windows_segments<'a>(rest: &'a str, has_root: bool) -> Vec<&'a str> {
    let mut segments: Vec<&'a str> = Vec::new();
    for seg in rest.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if matches!(segments.last(), Some(last) if *last != "..") {
                segments.pop();
            } else if !has_root {
                segments.push("..");
            }
        } else {
            segments.push(seg);
        }
    }
    segments
}

/// 字节安全地剥离纯 ASCII 前缀（忽略大小写），避免在 UTF-8 多字节字符中间按固定字节索引切片触发 Panic
fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let bytes = s.as_bytes();
    let pbytes = prefix.as_bytes();
    if bytes.len() >= pbytes.len() && bytes[..pbytes.len()].eq_ignore_ascii_case(pbytes) {
        Some(&s[pbytes.len()..])
    } else {
        None
    }
}

/// Windows 路径词法规范化（不裁剪首尾空白，供路径比较与 `normalize_windows_path` 共用）：
/// 统一 `/` 为 `\`、保留 `\\?\` / `\\.\` / UNC / 盘符根、折叠连续 `\`、归约 `.` 与 `..`、去掉末尾 `\`（保留盘符根 `X:\` 或根 `\`）。
fn normalize_windows_lexical(value: &str) -> String {
    let raw = value.replace('/', "\\");
    if raw.is_empty() {
        return String::new();
    }

    // 1. 扩展 / 设备前缀：`\\?\...` 或 `\\.\...`
    if raw.starts_with("\\\\?\\") || raw.starts_with("\\\\.\\") {
        let prefix_tag = &raw[..4];
        let after = &raw[4..];

        // 1a. Verbatim UNC：`\\?\UNC\server\share...`
        if prefix_tag == "\\\\?\\" {
            if let Some(rest_after_unc) = strip_ascii_prefix_ignore_case(after, "UNC\\") {
                let unc_tag = &after[..3];
                let mut parts = rest_after_unc.split('\\').filter(|s| !s.is_empty());
                return match (parts.next(), parts.next()) {
                    (Some(server), Some(share))
                        if server != "." && server != ".." && share != "." && share != ".." =>
                    {
                        let tail_rest = parts.collect::<Vec<_>>().join("\\");
                        let segments = reduce_windows_segments(&tail_rest, true);
                        if segments.is_empty() {
                            format!("{}{}\\{}\\{}", prefix_tag, unc_tag, server, share)
                        } else {
                            format!(
                                "{}{}\\{}\\{}\\{}",
                                prefix_tag,
                                unc_tag,
                                server,
                                share,
                                segments.join("\\")
                            )
                        }
                    }
                    _ => {
                        let segments = reduce_windows_segments(rest_after_unc, true);
                        if segments.is_empty() {
                            format!("{}{}\\", prefix_tag, unc_tag)
                        } else {
                            format!("{}{}\\{}", prefix_tag, unc_tag, segments.join("\\"))
                        }
                    }
                };
            }
        }

        // 1b. 带盘符：`\\?\E:\...` 或 `\\.\E:\...`
        let after_bytes = after.as_bytes();
        if after_bytes.len() >= 2
            && after_bytes[0].is_ascii_alphabetic()
            && after_bytes[1] == b':'
        {
            let drive = &after[..2];
            let rest = &after[2..];
            let has_root = rest.starts_with('\\');
            let segments = reduce_windows_segments(rest, has_root);
            return if has_root {
                if segments.is_empty() {
                    format!("{}{}\\", prefix_tag, drive)
                } else {
                    format!("{}{}\\{}", prefix_tag, drive, segments.join("\\"))
                }
            } else if segments.is_empty() {
                format!("{}{}", prefix_tag, drive)
            } else {
                format!("{}{}{}", prefix_tag, drive, segments.join("\\"))
            };
        }

        // 1c. 其他设备 / 卷路径：`\\?\Volume{...}\...` 或 `\\.\Pipe\foo`
        let mut parts = after.split('\\').filter(|s| !s.is_empty());
        if let Some(root_seg) = parts.next() {
            let tail_rest = parts.collect::<Vec<_>>().join("\\");
            let has_trailing_after_root = after.trim_start_matches('\\').len() > root_seg.len();
            let segments = reduce_windows_segments(&tail_rest, true);
            return if segments.is_empty() {
                if has_trailing_after_root && prefix_tag == "\\\\?\\" {
                    format!("{}{}\\", prefix_tag, root_seg)
                } else {
                    format!("{}{}", prefix_tag, root_seg)
                }
            } else {
                format!("{}{}\\{}", prefix_tag, root_seg, segments.join("\\"))
            };
        }
        return prefix_tag.to_string();
    }

    // 2. 标准 UNC 前缀：`\\server\share...`（排除 3 个及以上前导反斜杠，后者交由根路径折叠）
    if let Some(after) = raw
        .strip_prefix("\\\\")
        .filter(|rest| !rest.starts_with('\\'))
    {
        if after.is_empty() {
            return "\\".to_string();
        }
        let mut parts = after.split('\\').filter(|s| !s.is_empty());
        return match (parts.next(), parts.next()) {
            (Some(server), Some(share))
                if server != "." && server != ".." && share != "." && share != ".." =>
            {
                let tail_rest = parts.collect::<Vec<_>>().join("\\");
                let segments = reduce_windows_segments(&tail_rest, true);
                if segments.is_empty() {
                    format!("\\\\{}\\{}", server, share)
                } else {
                    format!("\\\\{}\\{}\\{}", server, share, segments.join("\\"))
                }
            }
            _ => {
                let segments = reduce_windows_segments(after, true);
                if segments.is_empty() {
                    "\\".to_string()
                } else {
                    format!("\\\\{}", segments.join("\\"))
                }
            }
        };
    }

    // 3. 盘符路径：`E:\...` 或 `E:foo`
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive = &raw[..2];
        let rest = &raw[2..];
        let has_root = rest.starts_with('\\');
        let segments = reduce_windows_segments(rest, has_root);
        return if has_root {
            if segments.is_empty() {
                format!("{}\\", drive)
            } else {
                format!("{}\\{}", drive, segments.join("\\"))
            }
        } else if segments.is_empty() {
            drive.to_string()
        } else {
            format!("{}{}", drive, segments.join("\\"))
        };
    }

    // 4. 单反斜杠根路径：`\...`
    if let Some(rest) = raw.strip_prefix('\\') {
        let segments = reduce_windows_segments(rest, true);
        return if segments.is_empty() {
            "\\".to_string()
        } else {
            format!("\\{}", segments.join("\\"))
        };
    }

    // 5. 相对路径
    let segments = reduce_windows_segments(&raw, false);
    if segments.is_empty() {
        ".".to_string()
    } else {
        segments.join("\\")
    }
}

/// Windows 路径规范化：去首尾空格、统一为反斜杠、完整词法归约（折叠重复分隔符与 `.`/`..`）、
/// 保留 `\\?\` / `\\.\` / UNC / 盘符根、去掉结尾分隔符（保留盘符根 `X:\` 或根 `\`）。
/// 浏览器消息窗口的标题就是这种形式，路径不一致会导致找不到运行中的窗口。
pub fn normalize_windows_path(value: &str) -> String {
    normalize_windows_lexical(value.trim())
}

/// POSIX 路径词法规范化（折叠重复 `/`、归约 `.` 与 `..`、去掉结尾 `/` 保留根 `/`）
fn normalize_posix_lexical(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let has_root = value.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for seg in value.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if matches!(segments.last(), Some(last) if *last != "..") {
                segments.pop();
            } else if !has_root {
                segments.push("..");
            }
        } else {
            segments.push(seg);
        }
    }
    if has_root {
        if segments.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", segments.join("/"))
        }
    } else if segments.is_empty() {
        ".".to_string()
    } else {
        segments.join("/")
    }
}

/// 词法规范化路径用于比较托管目录归属与进程内路径跟踪（Windows 额外剥离 `\\?\` 前缀）
fn normalize_lexical_for_compare(path: &Path) -> String {
    if cfg!(windows) {
        let normalized = normalize_windows_lexical(&path.to_string_lossy());
        let stripped =
            if let Some(rest) = strip_ascii_prefix_ignore_case(&normalized, "\\\\?\\UNC\\") {
                format!("\\\\{}", rest)
            } else if let Some(rest) = normalized.strip_prefix("\\\\?\\") {
                rest.to_string()
            } else {
                normalized
            };
        normalize_windows_lexical(&stripped)
    } else {
        normalize_posix_lexical(&path.to_string_lossy())
    }
}

/// 生成进程内活跃暂存路径跟踪键（Windows 上大小写不敏感）
fn staging_tracking_key(path: &Path) -> PathBuf {
    let norm = normalize_lexical_for_compare(path);
    if cfg!(windows) {
        PathBuf::from(norm.to_lowercase())
    } else {
        PathBuf::from(norm)
    }
}

/// macOS / Linux 路径规范化：去首尾空格、去掉结尾的 `/`（保留根目录 `/`）
pub fn normalize_posix_path(value: &str) -> String {
    let mut path = value.trim().to_string();
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

/// 按当前平台规范化路径字符串
pub fn normalize_path_str(value: &str) -> String {
    if cfg!(windows) {
        normalize_windows_path(value)
    } else {
        normalize_posix_path(value)
    }
}

/// 默认配置根目录：设置了数据目录环境变量时放在其下（便于开发隔离），否则放在本地应用数据目录
pub fn default_profiles_root(env_data_dir: Option<&str>, local_app_data: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = env_data_dir.map(str::trim).filter(|v| !v.is_empty()) {
        return PathBuf::from(normalize_path_str(dir)).join("profiles");
    }
    local_app_data
        .unwrap_or_else(|| PathBuf::from("."))
        .join("googlemanager")
        .join("profiles")
}

/// 实际配置根目录：已保存的设置优先，否则用默认值
pub fn resolve_profiles_root(
    saved: Option<&str>,
    env_data_dir: Option<&str>,
    local_app_data: Option<PathBuf>,
) -> PathBuf {
    match saved.map(str::trim).filter(|v| !v.is_empty()) {
        Some(root) => PathBuf::from(normalize_path_str(root)),
        None => default_profiles_root(env_data_dir, local_app_data),
    }
}

/// Windows 候选浏览器路径：Chrome 优先，其次 Edge
pub fn windows_browser_candidates(
    program_files: Option<PathBuf>,
    program_files_x86: Option<PathBuf>,
    local_app_data: Option<PathBuf>,
) -> Vec<PathBuf> {
    let chrome = ["Google", "Chrome", "Application", "chrome.exe"];
    let edge = ["Microsoft", "Edge", "Application", "msedge.exe"];
    let join = |base: &Option<PathBuf>, parts: &[&str]| {
        base.as_ref()
            .map(|base| parts.iter().fold(base.clone(), |path, part| path.join(part)))
    };

    [
        join(&program_files, &chrome),
        join(&program_files_x86, &chrome),
        join(&local_app_data, &chrome),
        join(&program_files_x86, &edge),
        join(&program_files, &edge),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// macOS 候选浏览器（`.app` 应用包）：Chrome 优先，其次 Edge；
/// 每种先找 `/Applications`，再找用户自己的 `~/Applications`
pub fn macos_browser_candidates(home: Option<PathBuf>) -> Vec<PathBuf> {
    let system = PathBuf::from("/Applications");
    let user = home.map(|home| home.join("Applications"));
    ["Google Chrome.app", "Microsoft Edge.app"]
        .iter()
        .flat_map(|app| {
            [Some(system.join(app)), user.as_ref().map(|dir| dir.join(app))]
                .into_iter()
                .flatten()
        })
        .collect()
}

/// 是否是 macOS 应用包（以 `.app` 结尾的目录）
pub fn is_app_bundle(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.eq_ignore_ascii_case("app"))
        .unwrap_or(false)
        && path.is_dir()
}

/// 浏览器程序是否存在：可执行文件；macOS 上也可以是 `.app` 应用包
pub fn browser_program_exists(path: &Path) -> bool {
    path.is_file() || (cfg!(target_os = "macos") && is_app_bundle(path))
}

/// macOS 上包含该程序的应用包：本身就是 `.app` 时返回自身，
/// 是 `.app` 内部的可执行文件时返回外层应用包
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn enclosing_app_bundle(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|candidate| is_app_bundle(candidate))
        .map(Path::to_path_buf)
}

/// 对路径组件做词法归约（折叠 `.` 与 `..`，不越过根或前缀）
fn lexical_components(path: &Path) -> Vec<std::path::Component<'_>> {
    use std::path::Component;
    let mut stack: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => stack.push(comp),
            },
            other => stack.push(other),
        }
    }
    stack
}

/// macOS 上 Chromium 的缓存目录：配置目录在 `~/Library/Application Support` 下时，
/// 浏览器会把磁盘缓存放到 `~/Library/Caches` 下相同的相对路径（已在本机 Chrome 实测确认）。
/// 先尝试精确前缀匹配，失败时按规范化组件做 ASCII 大小写不敏感匹配（兼容默认大小写不敏感 APFS）。
/// 返回值只是推算的路径，可能并不存在。
pub fn macos_cache_mirror(profile_dir: &Path, home: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let app_support = home.join("Library").join("Application Support");
    let caches = home.join("Library").join("Caches");

    // 词法规范化，防止 `.` / `..` 逃逸或多余分隔符影响匹配
    let profile_comps = lexical_components(profile_dir);
    let base_comps = lexical_components(&app_support);

    if let Ok(relative) = profile_dir.strip_prefix(&app_support) {
        let rel_comps = lexical_components(relative);
        let escaped = rel_comps
            .iter()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)));
        if !escaped && !rel_comps.is_empty() {
            let mut out = caches;
            for comp in rel_comps {
                out.push(comp.as_os_str());
            }
            return Some(out);
        }
    }

    if profile_comps.len() <= base_comps.len() {
        return None;
    }

    let prefix_matches = base_comps
        .iter()
        .zip(profile_comps.iter())
        .all(|(a, b)| match (a, b) {
            (Component::Normal(oa), Component::Normal(ob)) => oa.eq_ignore_ascii_case(ob),
            _ => a == b,
        });
    if !prefix_matches {
        return None;
    }

    let tail = &profile_comps[base_comps.len()..];
    if tail.is_empty() {
        return None;
    }
    let mut out = caches;
    for comp in tail {
        out.push(comp.as_os_str());
    }
    Some(out)
}

/// 本机上该配置目录对应的额外缓存目录路径（只有 macOS 有，可能尚未创建）
fn cache_mirror_path(profile_dir: &Path) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    dirs::home_dir().and_then(|home| macos_cache_mirror(profile_dir, &home))
}

/// 本机上该配置目录对应的额外缓存目录（只有 macOS 有，且需为实际存在的真实目录）
fn cache_mirror(profile_dir: &Path) -> Option<PathBuf> {
    cache_mirror_path(profile_dir).filter(|mirror| is_real_dir(mirror))
}

/// 按顺序返回第一个存在的浏览器程序
pub fn detect_browser(candidates: &[PathBuf], exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    candidates.iter().find(|path| exists(path)).cloned()
}

/// 解析可直接执行的浏览器二进制路径（macOS `.app` 会解析到 `Contents/MacOS/` 内部可执行文件）
pub fn resolve_browser_binary(path: &Path) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }
    if is_app_bundle(path) {
        let macos_dir = path.join("Contents").join("MacOS");
        for known in ["Google Chrome", "Microsoft Edge", "Chromium", "Brave Browser"] {
            let candidate = macos_dir.join(known);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Ok(entries) = fs::read_dir(&macos_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// 校验允许在账号独立浏览器中打开的 Google 域 HTTPS 链接（防止开放重定向到第三方站点）
pub fn validate_allowed_google_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 8192 {
        return Err("链接为空或长度超限".to_string());
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "链接格式不正确".to_string())?;
    if parsed.scheme() != "https" {
        return Err("只允许打开 HTTPS 的 Google 链接".to_string());
    }
    let host = parsed
        .host_str()
        .map(|h| h.to_ascii_lowercase())
        .ok_or_else(|| "链接缺少主机名".to_string())?;
    let allowed = host == "google.com" || host.ends_with(".google.com");
    if !allowed {
        return Err(format!("不允许在账号独立浏览器打开非 Google 域名：{}", host));
    }
    Ok(parsed.to_string())
}

/// 启动参数；可选指定打开 URL（首次打开且未指定 URL 时进入 Google 登录页）
pub fn build_launch_args_with_url(
    profile_dir: &Path,
    email: &str,
    url: Option<&str>,
    first_launch: bool,
) -> Vec<OsString> {
    let mut user_data_dir = OsString::from("--user-data-dir=");
    user_data_dir.push(profile_dir.as_os_str());

    let mut args = vec![
        user_data_dir,
        OsString::from("--no-first-run"),
        OsString::from("--no-default-browser-check"),
        OsString::from(format!("--window-name={}", email.trim())),
    ];
    if let Some(target_url) = url.map(str::trim).filter(|s| !s.is_empty()) {
        args.push(OsString::from(target_url));
    } else if first_launch {
        args.push(OsString::from(LOGIN_URL));
    }
    args
}

/// 启动参数；首次打开时直接进入 Google 登录页
pub fn build_launch_args(profile_dir: &Path, email: &str, first_launch: bool) -> Vec<OsString> {
    build_launch_args_with_url(profile_dir, email, None, first_launch)
}

// ─── 运行环境解析 ─────────────────────────────────────────────────────

fn env_data_dir() -> Option<String> {
    std::env::var(crate::app_paths::DATA_DIR_ENV).ok()
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// 本机的默认配置根目录
pub fn system_default_profiles_root() -> PathBuf {
    default_profiles_root(env_data_dir().as_deref(), dirs::data_local_dir())
}

/// 按设置解析配置根目录
pub fn profiles_root(settings: &BrowserSettings) -> PathBuf {
    resolve_profiles_root(
        settings.profiles_root.as_deref(),
        env_data_dir().as_deref(),
        dirs::data_local_dir(),
    )
}

/// 自动检测本机浏览器
pub fn detect_system_browser() -> Option<PathBuf> {
    let candidates = if cfg!(windows) {
        windows_browser_candidates(
            env_path("ProgramFiles"),
            env_path("ProgramFiles(x86)"),
            dirs::data_local_dir(),
        )
    } else if cfg!(target_os = "macos") {
        macos_browser_candidates(dirs::home_dir())
    } else {
        Vec::new()
    };
    detect_browser(&candidates, browser_program_exists)
}

/// 实际使用的浏览器程序：手动指定优先，其次自动检测
pub fn effective_browser(settings: &BrowserSettings) -> Option<PathBuf> {
    settings
        .browser_path
        .as_deref()
        .map(PathBuf::from)
        .or_else(detect_system_browser)
}

pub fn profile_dir(root: &Path, email: &str) -> PathBuf {
    root.join(profile_key(email))
}

pub fn settings_view(settings: &BrowserSettings) -> BrowserSettingsView {
    let detected = detect_system_browser().map(|p| p.to_string_lossy().into_owned());
    BrowserSettingsView {
        browser_path: settings.browser_path.clone(),
        effective_browser_path: settings.browser_path.clone().or_else(|| detected.clone()),
        detected_browser_path: detected,
        profiles_root: settings.profiles_root.clone(),
        default_profiles_root: system_default_profiles_root().to_string_lossy().into_owned(),
        effective_profiles_root: profiles_root(settings).to_string_lossy().into_owned(),
        configured: settings.profiles_root.is_some(),
        platform: std::env::consts::OS.to_string(),
    }
}

/// 校验手动指定的浏览器程序（已规范化的绝对路径）
fn check_browser_program(path: &str) -> Result<(), String> {
    let candidate = Path::new(path);
    let ok = if cfg!(windows) {
        let is_exe = candidate
            .extension()
            .map(|ext| ext.eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
        candidate.is_absolute() && is_exe && candidate.is_file()
    } else {
        candidate.is_absolute() && browser_program_exists(candidate)
    };
    if ok {
        return Ok(());
    }
    Err(if cfg!(windows) {
        format!("浏览器程序不存在或不是 .exe 文件：{}", path)
    } else if cfg!(target_os = "macos") {
        format!("浏览器程序不存在：{}（请选择 .app 应用，例如 /Applications/Google Chrome.app）", path)
    } else {
        format!("浏览器程序不存在：{}", path)
    })
}

/// 校验并规范化前端提交的设置；配置根目录留空时写入默认值（视为已确认）
pub fn validate_settings(
    input: &BrowserSettingsInput,
    default_root: &Path,
) -> Result<BrowserSettings, String> {
    let browser_path = match input.browser_path.as_deref().map(normalize_path_str) {
        Some(path) if !path.is_empty() => {
            check_browser_program(&path)?;
            Some(path)
        }
        _ => None,
    };

    let root = match input.profiles_root.as_deref().map(normalize_path_str) {
        Some(root) if !root.is_empty() => root,
        _ => normalize_path_str(&default_root.to_string_lossy()),
    };
    if !Path::new(&root).is_absolute() {
        return Err(format!("配置目录必须是绝对路径：{}", root));
    }
    fs::create_dir_all(&root).map_err(|e| format!("无法创建配置目录 {}：{}", root, e))?;

    Ok(BrowserSettings {
        browser_path,
        profiles_root: Some(root),
    })
}

// ─── 文件系统操作 ─────────────────────────────────────────────────────

/// 目录总大小（不跟随符号链接，读取失败的条目按 0 计）
pub fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| dir_size(&entry.path()))
                .sum()
        })
        .unwrap_or(0)
}

/// 校验路径是否为真实目录（不跟随符号链接与 Windows NTFS Junction）
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_dir() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

pub fn set_owner_id(id: String) {
    let _ = OWNER_ID.set(id);
}

fn read_owner_marker(dir: &Path) -> ProfileOwnership {
    let path = dir.join(OWNER_MARKER_FILE);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() <= OWNER_MARKER_MAX_BYTES => {}
        Ok(_) => return ProfileOwnership::Unverified,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ProfileOwnership::Unmarked,
        Err(_) => return ProfileOwnership::Unverified,
    }
    let mut content = String::new();
    let read = fs::File::open(&path)
        .and_then(|file| file.take(OWNER_MARKER_MAX_BYTES).read_to_string(&mut content));
    let marker = content.trim();
    match OWNER_ID.get() {
        Some(owner) if read.is_ok() && uuid::Uuid::parse_str(marker).is_ok() => {
            if marker == owner {
                ProfileOwnership::Ours
            } else {
                ProfileOwnership::Foreign
            }
        }
        _ => ProfileOwnership::Unverified,
    }
}

/// 没有标记时补写，已有标记一律不改写；返回写入后的归属
fn ensure_owner_marker(dir: &Path) -> ProfileOwnership {
    let current = read_owner_marker(dir);
    let (ProfileOwnership::Unmarked, Some(owner)) = (current, OWNER_ID.get()) else {
        return current;
    };
    let path = dir.join(OWNER_MARKER_FILE);
    // create_new 保证两个管理器同时补写时，后者不会覆盖前者
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            if let Err(e) = file.write_all(owner.as_bytes()) {
                drop(file);
                let _ = fs::remove_file(&path);
                log::warn!("写入配置目录归属标记失败 {}: {}", path.display(), e);
            }
        }
        Err(e) => log::warn!("写入配置目录归属标记失败 {}: {}", path.display(), e),
    }
    read_owner_marker(dir)
}

/// 使用配置目录时补写归属标记，调用方需持有该目录的占用。失败不影响使用，清理时会按无法确认归属处理
pub fn mark_profile_owner(profile_dir: &Path) {
    if !is_real_dir(profile_dir) || ensure_owner_marker(profile_dir) != ProfileOwnership::Ours {
        return;
    }
    // 配置目录被移走后可能只剩缓存镜像，镜像要有自己的标记才能辨认归属
    if let Some(mirror) = cache_mirror_path(profile_dir) {
        if let Err(e) = fs::create_dir_all(&mirror) {
            log::warn!("创建浏览器缓存目录失败 {}: {}", mirror.display(), e);
        } else if is_real_dir(&mirror) {
            ensure_owner_marker(&mirror);
        }
    }
}

/// 删除判定：本套数据的目录可删；没有标记的旧目录仅在有账号对应时可删；属于另一套或标记异常的一律保留。
/// 用户明确选中账号重置时不经过此判定
pub fn check_removable(profile_dir: &Path, has_account: bool) -> Result<(), ProfileOwnership> {
    let absent = fs::symlink_metadata(profile_dir)
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if absent && cache_mirror(profile_dir).is_none() {
        return Ok(());
    }
    match profile_ownership(profile_dir) {
        ProfileOwnership::Ours => Ok(()),
        ProfileOwnership::Unmarked if has_account => Ok(()),
        other => Err(other),
    }
}

/// 配置目录（含 macOS 缓存镜像）的归属；镜像属于另一套或标记异常时以镜像为准
fn profile_ownership(profile_dir: &Path) -> ProfileOwnership {
    let mirror = cache_mirror(profile_dir).map(|dir| read_owner_marker(&dir));
    if !is_real_dir(profile_dir) {
        return mirror.unwrap_or(ProfileOwnership::Unverified);
    }
    match (read_owner_marker(profile_dir), mirror) {
        (
            ProfileOwnership::Ours | ProfileOwnership::Unmarked,
            Some(other @ (ProfileOwnership::Foreign | ProfileOwnership::Unverified)),
        ) => other,
        (own, _) => own,
    }
}

/// 按 `/` 逐段向下解析子目录，每一步均要求为真实目录，防止穿透中间符号链接或 NTFS Junction
fn resolve_real_subpath(parent: &Path, rel: &str) -> Option<PathBuf> {
    let mut current = parent.to_path_buf();
    for segment in rel.split('/') {
        if segment.is_empty() {
            continue;
        }
        current.push(segment);
        if !is_real_dir(&current) {
            return None;
        }
    }
    Some(current)
}

/// 某个配置目录中实际存在的缓存目录（macOS 上包括 `~/Library/Caches` 下对应目录里的缓存）。
/// 每一层（base、根缓存、Default/Profile *、中间子目录与最终目标）均以 `is_real_dir` 校验，
/// 严禁穿透 NTFS Junction 或符号链接越界删除外部文件。
pub fn cache_targets(profile_dir: &Path) -> Vec<PathBuf> {
    let mut bases = vec![profile_dir.to_path_buf()];
    bases.extend(cache_mirror(profile_dir));

    let mut targets = Vec::new();
    for base in &bases {
        if !is_real_dir(base) {
            continue;
        }
        for name in ROOT_CACHE_DIRS {
            let candidate = base.join(name);
            if is_real_dir(&candidate) {
                targets.push(candidate);
            }
        }
        if let Ok(entries) = fs::read_dir(base) {
            for entry in entries.flatten() {
                let user_dir = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let is_user_dir = name == "Default" || name.starts_with("Profile ");
                if is_user_dir && is_real_dir(&user_dir) {
                    for sub in PROFILE_CACHE_DIRS {
                        if let Some(target) = resolve_real_subpath(&user_dir, sub) {
                            targets.push(target);
                        }
                    }
                }
            }
        }
    }

    targets
}

/// 删除配置目录对应的额外缓存目录（只有 macOS 有；目录里只有缓存，失败只记日志）
fn remove_cache_mirror(profile_dir: &Path) {
    if let Some(mirror) = cache_mirror(profile_dir) {
        if let Err(e) = fs::remove_dir_all(&mirror) {
            log::warn!("删除浏览器缓存目录失败 {}: {}", mirror.display(), e);
        }
    }
}

/// 配置目录占用（含 macOS 上 `~/Library/Caches` 下的对应缓存）
pub fn profile_size(profile_dir: &Path) -> u64 {
    dir_size(profile_dir) + cache_mirror(profile_dir).map(|m| dir_size(&m)).unwrap_or(0)
}

/// 删除一个配置目录中的缓存，返回释放的字节数（调用方需确保浏览器未运行）
pub fn clear_cache_dir(profile_dir: &Path) -> u64 {
    let mut freed = 0;
    for target in cache_targets(profile_dir) {
        let before = dir_size(&target);
        if let Err(e) = fs::remove_dir_all(&target) {
            log::warn!("清理缓存目录失败 {}: {}", target.display(), e);
        }
        freed += before.saturating_sub(dir_size(&target));
    }
    freed
}

/// 配置根目录下由本模块创建的全部配置目录
pub fn list_profile_dirs(root: &Path) -> Vec<PathBuf> {
    fs::read_dir(root)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| is_real_dir(&entry.path()))
                .filter(|entry| is_profile_key(&entry.file_name().to_string_lossy()))
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

/// 列出配置根目录下可重置的全部配置目录（在 macOS 上同时合并仅剩缓存镜像的配置目录）
pub fn list_resettable_profile_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs = list_profile_dirs(root);
    let mut seen_keys: HashSet<String> = dirs
        .iter()
        .filter_map(|dir| dir.file_name().and_then(|n| n.to_str()).map(str::to_string))
        .collect();

    if let Some(mirror_root) = cache_mirror(root) {
        if let Ok(entries) = fs::read_dir(mirror_root) {
            for entry in entries.flatten() {
                if !is_real_dir(&entry.path()) {
                    continue;
                }
                if let Some(key) = entry.file_name().to_str() {
                    if is_profile_key(key) && seen_keys.insert(key.to_string()) {
                        dirs.push(root.join(key));
                    }
                }
            }
        }
    }

    dirs
}

/// 清理若干配置目录的缓存；运行中的跳过
pub fn clear_profiles_cache(dirs: &[PathBuf], is_running: impl Fn(&Path) -> bool) -> ClearCacheResult {
    let mut result = ClearCacheResult::default();
    for dir in dirs.iter().filter(|dir| dir.is_dir()) {
        if is_running(dir) {
            result.skipped_running += 1;
            continue;
        }
        result.freed_bytes += clear_cache_dir(dir);
        result.cleared += 1;
    }
    result
}

/// 按邮箱删除配置目录。仍有账号记录使用该邮箱、或浏览器正在运行时跳过
pub fn delete_profiles(
    root: &Path,
    emails: &[String],
    in_use: impl Fn(&str) -> bool,
    is_running: impl Fn(&Path) -> bool,
) -> DeleteProfilesResult {
    let mut result = DeleteProfilesResult::default();
    let mut seen = std::collections::HashSet::new();
    for email in emails {
        let dir = profile_dir(root, email);
        if !seen.insert(dir.clone()) || !is_real_dir(&dir) {
            continue;
        }
        if in_use(email) || is_running(&dir) {
            result.skipped += 1;
            continue;
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => {
                remove_cache_mirror(&dir);
                result.deleted += 1
            }
            Err(e) => {
                log::warn!("删除浏览器配置目录失败 {}: {}", dir.display(), e);
                result.skipped += 1;
            }
        }
    }
    result
}

/// 修改邮箱时同步重命名配置目录。返回 (旧目录, 新目录) 以便数据库更新失败时回滚
pub fn rename_for_email_change(
    root: &Path,
    old_email: &str,
    new_email: &str,
    is_running: impl Fn(&Path) -> bool,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let old_dir = profile_dir(root, old_email);
    let new_dir = profile_dir(root, new_email);
    if old_dir == new_dir || !old_dir.is_dir() {
        return Ok(None);
    }
    if is_running(&old_dir) {
        return Err("该账号的浏览器正在运行，请先关闭窗口再修改邮箱".to_string());
    }
    if new_dir.exists() {
        return Err(format!(
            "新邮箱已有浏览器配置目录，未自动合并：{}",
            new_dir.display()
        ));
    }
    fs::rename(&old_dir, &new_dir).map_err(|e| format!("重命名浏览器配置目录失败: {}", e))?;
    // 旧路径对应的缓存不会再被使用，直接删掉；浏览器会在新路径下重建
    remove_cache_mirror(&old_dir);
    Ok(Some((old_dir, new_dir)))
}

/// 回滚 `rename_for_email_change` 的重命名
pub fn rollback_rename(renamed: &(PathBuf, PathBuf)) {
    let (old_dir, new_dir) = renamed;
    if let Err(e) = fs::rename(new_dir, old_dir) {
        log::error!(
            "回滚浏览器配置目录失败 {} -> {}: {}",
            new_dir.display(),
            old_dir.display(),
            e
        );
    }
}

/// 递归清除目录内普通文件与目录的只读属性（不跟随符号链接），避免 Windows 上 remove_dir_all 报 PermissionDenied
fn clear_readonly_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.permissions().readonly() {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(path, perms);
    }
    if meta.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_readonly_recursive(&entry.path());
            }
        }
    }
}

/// 强制删除目录树；若遇到 PermissionDenied（如 Windows 只读文件）则清除只读属性后重试一次
fn remove_dir_all_force(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            clear_readonly_recursive(path);
            fs::remove_dir_all(path)
        }
        Err(err) => Err(err),
    }
}

/// 进程内正在被某个重置线程使用的活跃暂存目录集合，防止并发重置相互抢删
static ACTIVE_STAGING_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

/// 按目标配置目录键粒度的进程内互斥锁表：同一目录并发重置严格串行，不同目录保持 100% 并行
static PROFILE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// 按目标配置目录粒度的读写锁表：协调单目录体积统计（读锁）与目录原子重命名（微秒级写锁），
/// 避免大目录扫描时阻塞其他配置目录的原子重命名，同时防止 Windows 上同目录并发 `usage` 导致 `fs::rename` 报 `os error 5`
static PROFILE_FS_RWLOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<RwLock<()>>>>> = OnceLock::new();

fn lock_profile_dir(target_dir: &Path) -> Arc<Mutex<()>> {
    let key = staging_tracking_key(target_dir);
    let mut table = PROFILE_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

fn profile_fs_rwlock_for(target_dir: &Path) -> Arc<RwLock<()>> {
    let key = staging_tracking_key(target_dir);
    let mut table = PROFILE_FS_RWLOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    table
        .entry(key)
        .or_insert_with(|| Arc::new(RwLock::new(())))
        .clone()
}

fn active_staging_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    ACTIVE_STAGING_DIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

struct ActiveStagingGuard {
    key: PathBuf,
}

impl ActiveStagingGuard {
    fn register(path: &Path) -> Self {
        let key = staging_tracking_key(path);
        let mut guard = active_staging_dirs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(key.clone());
        Self { key }
    }
}

impl Drop for ActiveStagingGuard {
    fn drop(&mut self) {
        let mut guard = active_staging_dirs()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&self.key);
    }
}

fn is_active_staging_dir(path: &Path) -> bool {
    let key = staging_tracking_key(path);
    let guard = active_staging_dirs()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.contains(&key)
}

/// 校验目录是否属于 `root` 下由本模块管理的直接子目录（12 位小写十六进制配置名），防止误删无关目录。
/// 对 `root` 与 `dir` 先做词法规范化（剥离 Windows `\\?\`、折叠 `.`/`..` 与重复分隔符，Windows 父路径忽略大小写）；
/// 若目标已在磁盘上存在，在大小写不敏感平台（Windows / macOS）额外核对磁盘真实文件名与小写目录名逐字符相等。
fn is_managed_profile_dir(root: &Path, dir: &Path) -> bool {
    let norm_root = normalize_lexical_for_compare(root);
    let norm_dir = normalize_lexical_for_compare(dir);
    if norm_root.is_empty() || norm_dir.is_empty() {
        return false;
    }

    let norm_dir_path = Path::new(&norm_dir);
    let Some(dir_name) = norm_dir_path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !is_profile_key(dir_name) {
        return false;
    }

    let Some(parent) = norm_dir_path.parent() else {
        return false;
    };
    let norm_parent = normalize_lexical_for_compare(parent);
    let parent_matches = if cfg!(windows) {
        norm_parent.to_lowercase() == norm_root.to_lowercase()
    } else {
        norm_parent == norm_root
    };
    if !parent_matches {
        return false;
    }

    let target = root.join(dir_name);
    if cfg!(any(windows, target_os = "macos")) && fs::symlink_metadata(&target).is_ok() {
        let Ok(entries) = fs::read_dir(root) else {
            return false;
        };
        let exact_match = entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_str()
                .map(|actual| actual == dir_name)
                .unwrap_or(false)
        });
        if !exact_match && fs::symlink_metadata(&target).is_ok() {
            return false;
        }
    }

    true
}

/// 生成同级唯一暂存目录名（位于 `root` 下，保证同文件系统原子重命名）
fn next_staging_path(root: &Path, dir_name: &str) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RESET_STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    root.join(format!(
        "{}{}-{}-{}",
        RESET_STAGING_PREFIX, dir_name, millis, seq
    ))
}

/// 尽力清扫历史异常中断遗留的 `.gm-resetting-*` 暂存目录（跳过其他并发线程正在使用的活暂存目录与另一套数据的暂存目录，且不跟随符号链接）
pub fn cleanup_stale_staging_dirs(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with(RESET_STAGING_PREFIX)
            || !is_real_dir(&path)
            || is_active_staging_dir(&path)
        {
            continue;
        }
        if read_owner_marker(&path) == ProfileOwnership::Foreign {
            log::info!("保留属于另一套数据的重置暂存目录 {}", path.display());
            continue;
        }
        if let Err(e) = remove_dir_all_force(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                log::warn!("清理残留浏览器重置暂存目录失败 {}: {}", path.display(), e);
            }
        }
    }
}

enum RemoveOutcome {
    Removed(u64),
    NotFound,
}

struct RemoveError {
    freed_bytes: u64,
    message: String,
}

/// 原子擦除单个配置目录及其 macOS 缓存镜像：
/// 先带重试把原目录重命名为同级 `.gm-resetting-*`（任一子进程仍持锁时保持原目录完整），
/// 若遇 `NotFound`（如并发重置已被其他线程移走）立即短路返回 `RemoveOutcome::NotFound`；
/// 重命名成功后再递归清只读并删除暂存目录和镜像目录，若仍有残留绝不吞错。
fn remove_profile_dir_completely(
    root: &Path,
    dir: &Path,
    retry_attempts: usize,
    retry_delay: Duration,
) -> Result<RemoveOutcome, RemoveError> {
    // 必须在重命名原目录前推算 macOS 缓存镜像路径
    let mirror = cache_mirror(dir);
    let dir_exists = is_real_dir(dir);
    if !dir_exists && mirror.is_none() {
        return Ok(RemoveOutcome::NotFound);
    }

    let mut dir_before_bytes = 0u64;
    let mut mirror_before_bytes = 0u64;

    let dir_name = dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("profile");

    let mut moved_dir = false;
    let mut mirror_removed = false;
    let mut remaining_bytes = 0u64;
    let mut leftover_errors: Vec<String> = Vec::new();
    let mut _staging_guard: Option<ActiveStagingGuard> = None;

    if dir_exists {
        let staging = next_staging_path(root, dir_name);
        _staging_guard = Some(ActiveStagingGuard::register(&staging));

        let attempts = retry_attempts.max(1);
        let mut last_err = None;
        let mut dir_vanished = false;

        let dir_rwlock = profile_fs_rwlock_for(dir);
        for attempt in 0..attempts {
            let rename_res = {
                let _write_guard = dir_rwlock
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                fs::rename(dir, &staging)
            };
            match rename_res {
                Ok(()) => {
                    moved_dir = true;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    dir_vanished = true;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < attempts && !retry_delay.is_zero() {
                        std::thread::sleep(retry_delay);
                    }
                }
            }
        }

        if dir_vanished && mirror.is_none() {
            return Ok(RemoveOutcome::NotFound);
        }

        if !moved_dir && !dir_vanished {
            let reason = last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "未知错误".to_string());
            return Err(RemoveError {
                freed_bytes: 0,
                message: format!(
                    "配置目录 {} 仍被占用，请关闭相关文件夹窗口或残留进程后重试（{}）",
                    dir_name, reason
                ),
            });
        }

        if moved_dir {
            // 原目录已原子移入暂存目录并由 ActiveStagingGuard 保护，此时统计体积既精准又避免重命名前自持读句柄
            dir_before_bytes = dir_size(&staging);
            // 已决定删除的目录若带着另一套的标记，删除中断后会被清扫逻辑当作对方的而永久残留
            if read_owner_marker(&staging) == ProfileOwnership::Foreign {
                let _ = fs::remove_file(staging.join(OWNER_MARKER_FILE));
            }
            // 原路径已瞬间恢复空白；尽力彻底删除暂存目录（遇短暂杀软占用重试数次）
            let cleanup_attempts = attempts.min(5);
            let mut staging_last_err: Option<std::io::Error> = None;
            for attempt in 0..cleanup_attempts {
                match remove_dir_all_force(&staging) {
                    Ok(()) => {
                        staging_last_err = None;
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        staging_last_err = None;
                        break;
                    }
                    Err(e) => {
                        staging_last_err = Some(e);
                        if attempt + 1 < cleanup_attempts && !retry_delay.is_zero() {
                            std::thread::sleep(retry_delay);
                        }
                    }
                }
            }
            if fs::symlink_metadata(&staging).is_ok() {
                remaining_bytes += dir_size(&staging);
                let err_text = staging_last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "暂存目录依然存在".to_string());
                log::warn!(
                    "删除浏览器重置暂存目录失败 {}（原配置已移出，下次将自动清扫）: {}",
                    staging.display(),
                    err_text
                );
                leftover_errors.push(err_text);
            }
        }
    }

    if let Some(mirror_dir) = mirror {
        mirror_before_bytes = dir_size(&mirror_dir);
        let mut mirror_last_err: Option<std::io::Error> = None;
        match remove_dir_all_force(&mirror_dir) {
            Ok(()) => {
                mirror_removed = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                mirror_last_err = Some(e);
            }
        }
        if fs::symlink_metadata(&mirror_dir).is_ok() {
            remaining_bytes += dir_size(&mirror_dir);
            let err_text = mirror_last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "缓存镜像目录依然存在".to_string());
            log::warn!(
                "删除浏览器缓存镜像目录失败 {}: {}",
                mirror_dir.display(),
                err_text
            );
            if !moved_dir {
                return Err(RemoveError {
                    freed_bytes: mirror_before_bytes.saturating_sub(remaining_bytes),
                    message: format!(
                        "配置目录 {} 已移出但仍有残留文件未能删除（可能被杀毒软件或进程占用），下次重置时将继续清理：{}",
                        dir_name, err_text
                    ),
                });
            }
            leftover_errors.push(format!("缓存镜像({})", err_text));
        }
    }

    if !moved_dir && !mirror_removed {
        return Ok(RemoveOutcome::NotFound);
    }

    let before_bytes = (if moved_dir { dir_before_bytes } else { 0 }) + mirror_before_bytes;
    let freed_bytes = before_bytes.saturating_sub(remaining_bytes);

    if !leftover_errors.is_empty() {
        let last_err = leftover_errors.join("；");
        return Err(RemoveError {
            freed_bytes,
            message: format!(
                "配置目录 {} 已移出但仍有残留文件未能删除（可能被杀毒软件或进程占用），下次重置时将继续清理：{}",
                dir_name, last_err
            ),
        });
    }

    Ok(RemoveOutcome::Removed(freed_bytes))
}

fn push_reset_error(errors: &mut Vec<String>, message: String) {
    if errors.len() < MAX_RESET_ERRORS {
        errors.push(message);
    }
}

/// 批量完全重置指定配置目录（可注入运行检测与关闭逻辑，便于单元测试）
pub fn reset_profiles_with<FRun, FClose>(
    root: &Path,
    dirs: &[PathBuf],
    close_running: bool,
    is_running: FRun,
    close_profile: FClose,
    retry_attempts: usize,
    retry_delay: Duration,
) -> ResetProfilesResult
where
    FRun: Fn(&Path) -> bool,
    FClose: Fn(&Path) -> CloseOutcome,
{
    cleanup_stale_staging_dirs(root);

    let mut result = ResetProfilesResult::default();
    let mut seen = HashSet::new();

    for dir in dirs {
        if !is_managed_profile_dir(root, dir) {
            result.failed += 1;
            push_reset_error(
                &mut result.errors,
                format!("拒绝重置非托管目录：{}", dir.display()),
            );
            continue;
        }

        let norm_dir = normalize_lexical_for_compare(dir);
        let dir_name = Path::new(&norm_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("profile");
        let target_dir = root.join(dir_name);

        if !seen.insert(staging_tracking_key(&target_dir)) {
            continue;
        }

        // 对同一目标配置目录全程持锁：不同目录保持并行，同一目录并发重置严格串行
        let profile_lock = lock_profile_dir(&target_dir);
        let _profile_guard = profile_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let dir_exists = is_real_dir(&target_dir);
        if !dir_exists && fs::symlink_metadata(&target_dir).is_ok() {
            result.failed += 1;
            push_reset_error(
                &mut result.errors,
                format!(
                    "配置路径 {} 不是常规目录（可能是同名文件或符号链接），请手动检查后重试",
                    dir_name
                ),
            );
            continue;
        }

        let mirror_exists = cache_mirror(&target_dir).is_some();
        if !dir_exists && !mirror_exists {
            result.not_found += 1;
            continue;
        }

        if dir_exists && is_running(&target_dir) {
            if !close_running {
                result.skipped_running += 1;
                continue;
            }
            match close_profile(&target_dir) {
                CloseOutcome::Closed => {
                    result.closed_running += 1;
                }
                CloseOutcome::NotRunning => {}
                CloseOutcome::StillRunning => {
                    result.skipped_running += 1;
                    push_reset_error(
                        &mut result.errors,
                        format!("配置 {} 对应的浏览器未能关闭，已跳过重置", dir_name),
                    );
                    continue;
                }
            }
        }

        match remove_profile_dir_completely(root, &target_dir, retry_attempts, retry_delay) {
            Ok(RemoveOutcome::Removed(freed)) => {
                result.reset += 1;
                result.freed_bytes += freed;
            }
            Ok(RemoveOutcome::NotFound) => {
                result.not_found += 1;
            }
            Err(err) => {
                result.failed += 1;
                result.freed_bytes += err.freed_bytes;
                push_reset_error(&mut result.errors, err.message);
            }
        }
    }

    result
}

/// 完全重置指定配置目录（使用本机真实的运行检测与跨平台关闭逻辑）
pub fn reset_profiles(root: &Path, dirs: &[PathBuf], close_running: bool) -> ResetProfilesResult {
    reset_profiles_with(
        root,
        dirs,
        close_running,
        is_running,
        |dir| close_running_profile(dir, GRACEFUL_CLOSE_TIMEOUT, FORCE_CLOSE_TIMEOUT),
        REMOVE_RETRY_ATTEMPTS,
        REMOVE_RETRY_DELAY,
    )
}

/// 从已扫描的配置目录列表中过滤出不再归属任何账号记录（含回收站）的孤立目录
pub fn filter_orphan_profile_dirs(dirs: Vec<PathBuf>, active_emails: &[String]) -> Vec<PathBuf> {
    let active_keys: HashSet<String> = active_emails.iter().map(|email| profile_key(email)).collect();
    dirs.into_iter()
        .filter(|dir| {
            dir.file_name()
                .and_then(|name| name.to_str())
                .map(|name| !active_keys.contains(name))
                .unwrap_or(false)
        })
        .collect()
}

/// 列出配置根目录下不再归属任何账号记录（含回收站）的孤立配置目录
#[cfg_attr(not(test), allow(dead_code))]
pub fn list_orphan_profile_dirs(root: &Path, active_emails: &[String]) -> Vec<PathBuf> {
    filter_orphan_profile_dirs(list_profile_dirs(root), active_emails)
}

#[cfg_attr(not(test), allow(dead_code))]
pub fn usage(root: &Path) -> BrowserUsage {
    let dirs = list_profile_dirs(root);
    let total_bytes = dirs
        .iter()
        .map(|dir| {
            let rw = profile_fs_rwlock_for(dir);
            let _read_guard = rw
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            profile_size(dir)
        })
        .sum();
    BrowserUsage {
        profiles: dirs.len(),
        total_bytes,
        orphan_profiles: 0,
        orphan_bytes: 0,
    }
}

/// 统计配置目录占用，并按全部账号邮箱（含回收站）拆分孤立配置数量与体积
pub fn usage_with_emails(root: &Path, active_emails: &[String]) -> BrowserUsage {
    let active_keys: HashSet<String> = active_emails.iter().map(|email| profile_key(email)).collect();
    let dirs = list_profile_dirs(root);
    let mut result = BrowserUsage::default();

    for dir in &dirs {
        let size = {
            let rw = profile_fs_rwlock_for(dir);
            let _read_guard = rw
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            profile_size(dir)
        };
        result.profiles += 1;
        result.total_bytes += size;
        let is_orphan = dir
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| !active_keys.contains(name))
            .unwrap_or(false);
        if is_orphan {
            result.orphan_profiles += 1;
            result.orphan_bytes += size;
        }
    }

    result
}

// ─── 进程与窗口 ─────────────────────────────────────────────────────

/// 配置目录是否有浏览器正在运行
pub fn is_running(profile_dir: &Path) -> bool {
    find_running_pid(profile_dir).is_some()
}

/// 只用于展示；配置占用仍以 is_running 为准。每批首次发现进程时才枚举桌面。
#[derive(Default)]
struct ProfileStatusQuery {
    #[cfg(windows)]
    visible_pids: std::cell::OnceCell<Option<HashSet<u32>>>,
}

impl ProfileStatusQuery {
    fn status(&mut self, profile_dir: &Path) -> &'static str {
        if !profile_dir.is_dir() {
            return STATUS_NONE;
        }
        match find_running_pid(profile_dir) {
            None => STATUS_CREATED,
            #[cfg(windows)]
            Some(pid) => {
                // 枚举失败时只确定进程占用，无法判断是否有可见主窗口。
                match self.visible_pids.get_or_init(win::visible_browser_pids) {
                    Some(visible) if visible.contains(&pid) => STATUS_RUNNING,
                    Some(_) => STATUS_BACKGROUND,
                    None => STATUS_UNKNOWN,
                }
            }
            #[cfg(not(windows))]
            Some(_) => STATUS_RUNNING,
        }
    }
}

#[allow(dead_code)]
pub fn profile_status(profile_dir: &Path) -> &'static str {
    ProfileStatusQuery::default().status(profile_dir)
}

/// 批量查询状态，键为调用方传入的原始邮箱；可排除正在进行临时无头探测的配置目录键
pub fn statuses_excluding(
    root: &Path,
    emails: &[String],
    hidden_probe_keys: &HashSet<String>,
) -> HashMap<String, String> {
    let mut query = ProfileStatusQuery::default();
    emails
        .iter()
        .map(|email| {
            let key = profile_key(email);
            let dir = root.join(&key);
            let status = if hidden_probe_keys.contains(&key) {
                if dir.is_dir() {
                    STATUS_CREATED
                } else {
                    STATUS_NONE
                }
            } else {
                query.status(&dir)
            };
            (email.clone(), status.to_string())
        })
        .collect()
}

/// 批量查询状态，键为调用方传入的原始邮箱
#[allow(dead_code)]
pub fn statuses(root: &Path, emails: &[String]) -> HashMap<String, String> {
    statuses_excluding(root, emails, &HashSet::new())
}

/// 以独立进程启动浏览器，不等待其退出；关闭管理器不影响已打开的浏览器
fn spawn_detached(browser: &Path, args: &[OsString]) -> Result<Option<LaunchedProcess>, String> {
    #[cfg(target_os = "macos")]
    if let Some(bundle) = enclosing_app_bundle(browser) {
        return open_app_bundle(&bundle, args).map(|()| None);
    }

    let mut command = Command::new(browser);
    // 仅限制 Windows 手动启动实例的扩展后台驻留，不改配置目录里的用户偏好。
    #[cfg(windows)]
    command.arg("--disable-background-mode");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    #[cfg(unix)]
    {
        // 放进独立的进程组，管理器收到的终端信号不会连带结束浏览器
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = command
        .spawn()
        .map_err(|e| format!("启动浏览器失败 {}: {}", browser.display(), e))?;

    #[cfg(unix)]
    let process = {
        let mut child = child;
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = exited.clone();
        // 回收直系子进程，防止非 .app 独立二进制退出后变僵尸进程（SZOMB）
        std::thread::spawn(move || {
            let _ = child.wait();
            exited_flag.store(true, Ordering::SeqCst);
        });
        LaunchedProcess { exited }
    };

    #[cfg(not(unix))]
    let process = LaunchedProcess { child };

    Ok(Some(process))
}

/// macOS：用 `open -n -a <应用包> --args ...` 启动一个新的浏览器实例。
/// 由 LaunchServices 启动，浏览器不是管理器的子进程，系统权限弹窗也会算在浏览器自己名下。
/// 该配置目录已有实例在运行时，新实例会把参数转交给它（由它新开窗口）然后立即退出。
#[cfg(target_os = "macos")]
fn open_app_bundle(bundle: &Path, args: &[OsString]) -> Result<(), String> {
    let output = Command::new("/usr/bin/open")
        .arg("-n")
        .arg("-a")
        .arg(bundle)
        .arg("--args")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("启动浏览器失败 {}: {}", bundle.display(), e))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "启动浏览器失败 {}: {}",
        bundle.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// 打开账号浏览器：未运行则启动；运行中则把已有窗口切到前台
pub fn open_profile(
    browser: Option<&Path>,
    root: &Path,
    email: &str,
) -> Result<OpenBrowserResult, String> {
    let browser = browser.ok_or("未找到 Chrome 或 Edge，请在设置里指定浏览器程序")?;
    if !browser_program_exists(browser) {
        return Err(format!("浏览器程序不存在：{}", browser.display()));
    }
    let dir = profile_dir(root, email);

    if let Some(pid) = find_running_pid(&dir) {
        if focus_visible_browser_window(pid) {
            return Ok(OpenBrowserResult {
                action: ACTION_FOCUSED.to_string(),
                first_launch: false,
                process: None,
            });
        }
        // 浏览器在后台运行但没有可见窗口：再次启动会由已运行的实例新开一个窗口
        spawn_detached(browser, &build_launch_args(&dir, email, false))?;
        return Ok(OpenBrowserResult {
            action: ACTION_NEW_WINDOW.to_string(),
            first_launch: false,
            process: None,
        });
    }

    let first_launch = !dir.is_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建浏览器配置目录失败: {}", e))?;
    let process = spawn_detached(browser, &build_launch_args(&dir, email, first_launch))?;
    Ok(OpenBrowserResult {
        action: ACTION_LAUNCHED.to_string(),
        first_launch,
        process,
    })
}

/// 打开账号浏览器并导航到指定 Google URL：
/// - 未运行：直接以该配置目录启动并打开 URL
/// - 运行中：将 URL 交给同一配置目录的 Chromium 单实例新开标签页，并把窗口切到前台
pub fn open_profile_with_url(
    browser: Option<&Path>,
    root: &Path,
    email: &str,
    url: &str,
) -> Result<OpenBrowserResult, String> {
    let valid_url = validate_allowed_google_url(url)?;
    let browser = browser.ok_or("未找到 Chrome 或 Edge，请在设置里指定浏览器程序")?;
    if !browser_program_exists(browser) {
        return Err(format!("浏览器程序不存在：{}", browser.display()));
    }
    let dir = profile_dir(root, email);

    if let Some(pid) = find_running_pid(&dir) {
        spawn_detached(
            browser,
            &build_launch_args_with_url(&dir, email, Some(&valid_url), false),
        )?;
        let _ = focus_browser_window(pid);
        return Ok(OpenBrowserResult {
            action: ACTION_FOCUSED.to_string(),
            first_launch: false,
            process: None,
        });
    }

    let first_launch = !dir.is_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("创建浏览器配置目录失败: {}", e))?;
    let process = spawn_detached(
        browser,
        &build_launch_args_with_url(&dir, email, Some(&valid_url), first_launch),
    )?;
    Ok(OpenBrowserResult {
        action: ACTION_LAUNCHED.to_string(),
        first_launch,
        process,
    })
}

/// 用系统文件管理器（Windows 资源管理器 / macOS 访达）打开配置目录
pub fn open_in_file_manager(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("该账号还没有浏览器配置目录".to_string());
    }
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let child = Command::new(program)
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("打开目录失败: {}", e))?;

    #[cfg(unix)]
    {
        let mut child = child;
        // 回收子进程（open / xdg-open），防止退出后遗留僵尸进程
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }

    #[cfg(not(unix))]
    let _ = child;

    Ok(())
}

#[cfg(windows)]
pub use win::{close_running_profile, find_running_pid, focus_browser_window};

#[cfg(target_os = "macos")]
pub use mac::{close_running_profile, focus_browser_window};

#[cfg(unix)]
pub use unix_lock::find_running_pid;

#[cfg(all(unix, not(target_os = "macos")))]
pub use unix_lock::close_running_profile;

#[cfg(not(any(windows, unix)))]
pub fn find_running_pid(_profile_dir: &Path) -> Option<u32> {
    None
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn focus_browser_window(_pid: u32) -> bool {
    false
}

#[cfg(target_os = "macos")]
fn focus_visible_browser_window(pid: u32) -> bool {
    mac::focus_visible_browser_window(pid)
}

#[cfg(not(target_os = "macos"))]
fn focus_visible_browser_window(pid: u32) -> bool {
    focus_browser_window(pid)
}

#[cfg(not(any(windows, unix)))]
pub fn close_running_profile(
    _profile_dir: &Path,
    _graceful_timeout: Duration,
    _force_timeout: Duration,
) -> CloseOutcome {
    CloseOutcome::NotRunning
}

/// 按配置目录查找运行中的账号浏览器窗口并尝试聚焦到前台
#[allow(dead_code)]
pub fn focus_profile_window(profile_dir: &Path) -> bool {
    let Some(pid) = find_running_pid(profile_dir) else {
        return false;
    };
    focus_browser_window(pid)
}

/// 解析 `SingletonLock` 符号链接的目标 `<主机名>-<进程号>`（主机名里也可能有 `-`）
#[cfg_attr(not(unix), allow(dead_code))]
pub fn parse_singleton_lock(target: &str) -> Option<(&str, u32)> {
    let (host, pid) = target.rsplit_once('-')?;
    let pid: u32 = pid.parse().ok()?;
    (!host.is_empty() && pid != 0).then_some((host, pid))
}

/// macOS / Linux：按配置目录里的 `SingletonLock` 判断浏览器是否在运行
#[cfg(unix)]
mod unix_lock {
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    /// 进程启动时间与链接创建时间的比较容差
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        allow(dead_code)
    )]
    const START_TIME_TOLERANCE: Duration = Duration::from_secs(2);

    pub fn find_running_pid(profile_dir: &Path) -> Option<u32> {
        let lock = profile_dir.join("SingletonLock");
        let target = std::fs::read_link(&lock).ok()?;
        let (_host, pid) = super::parse_singleton_lock(&target.to_string_lossy())?;
        let lock_created = std::fs::symlink_metadata(&lock)
            .and_then(|meta| meta.modified())
            .ok();
        process_is_lock_owner(pid, profile_dir, lock_created).then_some(pid)
    }

    fn kill_zero_alive(pid: u32) -> bool {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: 信号 0 只检查进程是否存在，不会发送任何信号
        if unsafe { libc::kill(pid, 0) == 0 } {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }

    #[cfg(target_os = "macos")]
    enum MacProcInfo {
        Alive(SystemTime),
        Zombie,
        Unavailable,
    }

    #[cfg(target_os = "macos")]
    fn query_mac_proc_info(pid: u32) -> MacProcInfo {
        let Ok(pid) = libc::c_int::try_from(pid) else {
            return MacProcInfo::Unavailable;
        };
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: info 是大小为 size 的可写缓冲区
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
                size,
            )
        };
        if written != size {
            return MacProcInfo::Unavailable;
        }
        if info.pbi_status == libc::SZOMB {
            return MacProcInfo::Zombie;
        }
        MacProcInfo::Alive(
            SystemTime::UNIX_EPOCH
                + Duration::from_secs(info.pbi_start_tvsec)
                + Duration::from_micros(info.pbi_start_tvusec),
        )
    }

    /// 进程存在（非僵尸），且启动时间不晚于锁链接的创建时间；
    /// 浏览器崩溃后锁链接会残留，进程号可能已被之后启动的其他程序复用；
    /// 无法取得锁链接时间时保守返回 false。
    /// 非测试构建下额外校验 `KERN_PROCARGS2` 命令行参数是否指向本配置目录，
    /// 彻底避免残留锁恰好指向更早启动的无关系统进程（如 Finder/launchd）造成永久假运行。
    #[cfg(target_os = "macos")]
    fn process_is_lock_owner(
        pid: u32,
        profile_dir: &Path,
        lock_created: Option<SystemTime>,
    ) -> bool {
        let Some(started) = process_start_time(pid) else {
            return false;
        };
        let time_ok = match lock_created {
            Some(created) => started <= created + START_TIME_TOLERANCE,
            None => false,
        };
        if !time_ok {
            return false;
        }
        // 单测 `find_running_pid_accepts_live_owner` 会用测试进程自身 PID 造合成锁；
        // 生产运行时若目标 PID 不是本进程自身，则必须校验命令行参数不明确冲突
        if pid != std::process::id() && macos_process_args_match_profile(pid, profile_dir) == Some(false) {
            return false;
        }
        true
    }

    #[cfg(target_os = "macos")]
    pub fn process_start_time(pid: u32) -> Option<SystemTime> {
        match query_mac_proc_info(pid) {
            MacProcInfo::Alive(started) => Some(started),
            MacProcInfo::Zombie | MacProcInfo::Unavailable => None,
        }
    }

    /// 通过 macOS `KERN_PROCARGS2` 读取目标进程命令行参数，核验是否指向指定配置目录或其 12 位 `profile_key`；
    /// 无法读取时返回 `None`，明确读取成功但完全不匹配时返回 `Some(false)`（用于关闭前防误杀无辜进程）。
    #[cfg(target_os = "macos")]
    pub fn macos_process_args_match_profile(pid: u32, profile_dir: &Path) -> Option<bool> {
        const MAX_PROCARGS_BYTES: usize = 4 * 1024 * 1024;
        let pid_c = libc::c_int::try_from(pid).ok()?;
        let int_len = std::mem::size_of::<libc::c_int>();

        let mut mib: [libc::c_int; 3] = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid_c];
        let mut size: libc::size_t = 0;
        // SAFETY: 首次 sysctl 传入空指针仅查询 KERN_PROCARGS2 缓冲区所需字节数
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < int_len {
            return None;
        }
        let alloc_size = size.min(MAX_PROCARGS_BYTES);
        let mut buf = vec![0u8; alloc_size];
        let mut out_size: libc::size_t = alloc_size;
        // SAFETY: buf 已按 out_size 字节分配且可写
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                mib.len() as libc::c_uint,
                buf.as_mut_ptr() as *mut libc::c_void,
                &mut out_size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || out_size < int_len {
            return None;
        }
        buf.truncate(out_size);

        let argc = libc::c_int::from_ne_bytes(buf[..int_len].try_into().ok()?);
        if argc <= 0 {
            return None;
        }

        let mut pos = int_len;
        // 跳过 exec_path 及其后的对齐 NUL 字节
        while pos < buf.len() && buf[pos] != 0 {
            pos += 1;
        }
        while pos < buf.len() && buf[pos] == 0 {
            pos += 1;
        }
        if pos >= buf.len() {
            return None;
        }

        let mut args: Vec<String> = Vec::new();
        for _ in 0..argc {
            if pos >= buf.len() {
                break;
            }
            let start = pos;
            while pos < buf.len() && buf[pos] != 0 {
                pos += 1;
            }
            args.push(String::from_utf8_lossy(&buf[start..pos]).into_owned());
            if pos < buf.len() {
                pos += 1;
            }
        }
        if args.is_empty() {
            return None;
        }

        let normalized_dir = super::normalize_posix_lexical(&profile_dir.to_string_lossy());
        let key = Path::new(&normalized_dir)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|name| super::is_profile_key(name));
        if normalized_dir.is_empty() && key.is_none() {
            return None;
        }

        let normalized_dir_lower = normalized_dir.to_ascii_lowercase();
        let matched = args.iter().any(|arg| {
            let by_dir = !normalized_dir.is_empty()
                && (arg.contains(&normalized_dir)
                    || arg.to_ascii_lowercase().contains(&normalized_dir_lower));
            let by_key = key.map(|k| arg.contains(k)).unwrap_or(false);
            by_dir || by_key
        });
        Some(matched)
    }

    /// macOS 进程是否仍存活：优先查内核状态（僵尸进程直接视为已退出），查询失败时退回 `kill(pid, 0)` 并正确处理 `EPERM`
    #[cfg(target_os = "macos")]
    pub fn is_pid_alive(pid: u32) -> bool {
        match query_mac_proc_info(pid) {
            MacProcInfo::Alive(_) => true,
            MacProcInfo::Zombie => false,
            MacProcInfo::Unavailable => kill_zero_alive(pid),
        }
    }

    #[cfg(target_os = "linux")]
    fn linux_proc_is_zombie(pid: u32) -> Option<bool> {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        let rest = stat.rsplit_once(')')?.1.trim_start();
        let state = rest.chars().next()?;
        Some(matches!(state, 'Z' | 'X' | 'x'))
    }

    #[cfg(target_os = "linux")]
    fn linux_cmdline_matches_profile(pid: u32, profile_dir: &Path) -> Option<bool> {
        let raw = std::fs::read(format!("/proc/{}/cmdline", pid)).ok()?;
        if raw.is_empty() || raw.iter().all(|&b| b == 0) {
            return None;
        }
        let normalized_dir = super::normalize_posix_lexical(&profile_dir.to_string_lossy());
        if normalized_dir.is_empty() {
            return None;
        }
        let matched = raw.split(|&b| b == 0).any(|arg| {
            if arg.is_empty() {
                return false;
            }
            let text = String::from_utf8_lossy(arg);
            text.contains(&normalized_dir)
        });
        Some(matched)
    }

    #[cfg(target_os = "linux")]
    fn linux_proc_start_time(pid: u32) -> Option<SystemTime> {
        let from_stat = (|| {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
            let rest = stat.rsplit_once(')')?.1;
            // field 3 (state) 在 index 0，field 22 (starttime) 在 index 19
            let start_ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
            let proc_stat = std::fs::read_to_string("/proc/stat").ok()?;
            let btime: u64 = proc_stat
                .lines()
                .find_map(|line| line.strip_prefix("btime "))?
                .trim()
                .parse()
                .ok()?;
            // SAFETY: 读取系统时钟频率常量
            let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
            if ticks_per_sec <= 0 {
                return None;
            }
            let ticks_per_sec = ticks_per_sec as u128;
            let micros = (start_ticks as u128).saturating_mul(1_000_000) / ticks_per_sec;
            let secs = (micros / 1_000_000) as u64;
            let rem_micros = (micros % 1_000_000) as u64;
            Some(
                SystemTime::UNIX_EPOCH
                    + Duration::from_secs(btime.saturating_add(secs))
                    + Duration::from_micros(rem_micros),
            )
        })();
        from_stat.or_else(|| {
            std::fs::metadata(format!("/proc/{}", pid))
                .and_then(|meta| meta.modified())
                .ok()
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn process_start_time(pid: u32) -> Option<SystemTime> {
        #[cfg(target_os = "linux")]
        {
            linux_proc_start_time(pid)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = pid;
            None
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn process_is_lock_owner(
        pid: u32,
        profile_dir: &Path,
        lock_created: Option<SystemTime>,
    ) -> bool {
        if !is_pid_alive(pid) {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            let proc_dir = Path::new("/proc").join(pid.to_string());
            if !proc_dir.exists() || linux_proc_is_zombie(pid) == Some(true) {
                return false;
            }
            match linux_cmdline_matches_profile(pid, profile_dir) {
                Some(true) => true,
                Some(false) => false,
                None => match (linux_proc_start_time(pid), lock_created) {
                    (Some(started), Some(created)) => started <= created + START_TIME_TOLERANCE,
                    _ => false,
                },
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (profile_dir, lock_created);
            true
        }
    }

    /// 进程是否仍存活（正确处理 `EPERM`，并在 Linux 下排除 `/proc/<pid>/stat` 状态 `'Z'` 的僵尸进程）
    #[cfg(not(target_os = "macos"))]
    pub fn is_pid_alive(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        if linux_proc_is_zombie(pid) == Some(true) {
            return false;
        }
        kill_zero_alive(pid)
    }

    #[cfg(not(target_os = "macos"))]
    pub fn close_running_profile(
        profile_dir: &Path,
        graceful_timeout: Duration,
        force_timeout: Duration,
    ) -> super::CloseOutcome {
        use std::time::Instant;

        let Some(pid) = find_running_pid(profile_dir) else {
            return super::CloseOutcome::NotRunning;
        };
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return super::CloseOutcome::StillRunning;
        };
        let initial_start = process_start_time(pid);
        let is_exited = || !is_pid_alive(pid) && find_running_pid(profile_dir).is_none();

        // SAFETY: 仅向目标配置目录对应的独立浏览器进程发送 SIGTERM
        unsafe { libc::kill(pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + graceful_timeout;
        while Instant::now() < deadline {
            if is_exited() {
                return super::CloseOutcome::Closed;
            }
            std::thread::sleep(super::CLOSE_POLL_INTERVAL);
        }

        if is_exited() {
            return super::CloseOutcome::Closed;
        }

        // 核验仍是同一初始主进程（包含先删 SingletonLock 但主进程仍在写盘未退出的情形，同时防 PID 复用误杀）
        let current_owner = find_running_pid(profile_dir);
        let same_instance = current_owner == Some(pid)
            || (current_owner.is_none()
                && is_pid_alive(pid)
                && initial_start.is_some()
                && process_start_time(pid) == initial_start);
        if !same_instance {
            return if is_exited() {
                super::CloseOutcome::Closed
            } else {
                super::CloseOutcome::StillRunning
            };
        }

        // SAFETY: 二次核对仍归属该配置目录的同一初始主进程后发送 SIGKILL 兜底
        unsafe { libc::kill(pid_t, libc::SIGKILL) };
        let force_deadline = Instant::now() + force_timeout;
        while Instant::now() < force_deadline {
            if is_exited() {
                return super::CloseOutcome::Closed;
            }
            std::thread::sleep(super::CLOSE_POLL_INTERVAL);
        }

        if is_exited() {
            super::CloseOutcome::Closed
        } else {
            super::CloseOutcome::StillRunning
        }
    }
}

/// macOS：把浏览器实例切到前台或关闭指定独立实例
#[cfg(target_os = "macos")]
mod mac {
    use std::path::Path;
    use std::time::{Duration, Instant};
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    use objc2_core_foundation::{CFArray, CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use objc2_core_graphics::{
        kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowOwnerPID,
        CGWindowListCopyWindowInfo, CGWindowListOption,
    };

    /// 小于这个尺寸的窗口视为辅助窗口，不算浏览器窗口
    const MIN_WINDOW_SIZE: f64 = 100.0;

    fn number(dict: &CFDictionary<CFString, CFType>, key: &CFString) -> Option<f64> {
        let value = dict.get(key)?;
        value.downcast_ref::<CFNumber>()?.as_f64()
    }

    /// 该进程在当前桌面（Space）上是否有可见的普通窗口。
    /// 只读取进程号、层级与尺寸，不需要「屏幕录制」权限。
    pub(super) fn has_visible_window(pid: u32) -> bool {
        let options =
            CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
            return false;
        };
        // SAFETY: CGWindowListCopyWindowInfo 返回的是「字符串键 → 任意值」字典的数组
        let list: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
            unsafe { CFRetained::cast_unchecked(list) };
        // SAFETY: 以下均为 CoreGraphics 导出的常量字符串
        let (owner_key, layer_key, bounds_key) =
            unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds) };
        let width_key = CFString::from_static_str("Width");
        let height_key = CFString::from_static_str("Height");

        (0..list.len()).filter_map(|i| list.get(i)).any(|window| {
            if number(&window, owner_key) != Some(f64::from(pid)) {
                return false;
            }
            if number(&window, layer_key) != Some(0.0) {
                return false;
            }
            let Some(bounds) = window.get(bounds_key) else {
                return false;
            };
            let Some(bounds) = bounds.downcast_ref::<CFDictionary>() else {
                return false;
            };
            // SAFETY: kCGWindowBounds 的值是「字符串键 → 数字」字典
            let bounds: &CFDictionary<CFString, CFType> = unsafe { bounds.cast_unchecked() };
            let width = number(bounds, &width_key).unwrap_or(0.0);
            let height = number(bounds, &height_key).unwrap_or(0.0);
            width >= MIN_WINDOW_SIZE && height >= MIN_WINDOW_SIZE
        })
    }

    /// 该进程在任意桌面（Space）或最小化状态下是否存在普通浏览器窗口（layer 0 且尺寸 ≥ 100×100）。
    /// 用于区分「无任何窗口（例如 macOS 关掉最后一个窗口后驻留后台 / `--no-startup-window`）」与「窗口最小化或在另一桌面」。
    fn has_any_normal_window(pid: u32) -> bool {
        let options = CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements;
        let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
            return false;
        };
        // SAFETY: CGWindowListCopyWindowInfo 返回的是「字符串键 → 任意值」字典的数组
        let list: CFRetained<CFArray<CFDictionary<CFString, CFType>>> =
            unsafe { CFRetained::cast_unchecked(list) };
        // SAFETY: 以下均为 CoreGraphics 导出的常量字符串
        let (owner_key, layer_key, bounds_key) =
            unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds) };
        let width_key = CFString::from_static_str("Width");
        let height_key = CFString::from_static_str("Height");

        (0..list.len()).filter_map(|i| list.get(i)).any(|window| {
            if number(&window, owner_key) != Some(f64::from(pid)) {
                return false;
            }
            if number(&window, layer_key) != Some(0.0) {
                return false;
            }
            let Some(bounds) = window.get(bounds_key) else {
                return false;
            };
            let Some(bounds) = bounds.downcast_ref::<CFDictionary>() else {
                return false;
            };
            // SAFETY: kCGWindowBounds 的值是「字符串键 → 数字」字典
            let bounds: &CFDictionary<CFString, CFType> = unsafe { bounds.cast_unchecked() };
            let width = number(bounds, &width_key).unwrap_or(0.0);
            let height = number(bounds, &height_key).unwrap_or(0.0);
            width >= MIN_WINDOW_SIZE && height >= MIN_WINDOW_SIZE
        })
    }

    #[allow(deprecated)]
    fn activate_app(app: &NSRunningApplication) -> bool {
        let opts = NSApplicationActivationOptions::ActivateAllWindows
            | NSApplicationActivationOptions::ActivateIgnoringOtherApps;
        app.activateWithOptions(opts)
    }

    /// 仅在当前桌面存在可见窗口（或被 ⌘H 隐藏）时聚焦到前台；
    /// 若无可见窗口返回 false，供 `open_profile` 决策新开一个窗口。
    pub(super) fn focus_visible_browser_window(pid: u32) -> bool {
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return false;
        };
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid_t) else {
            return false;
        };
        if app.isHidden() {
            // 被「隐藏」(⌘H) 的应用窗口不在屏幕上，先取消隐藏
            app.unhide();
        } else if !has_visible_window(pid) {
            return false;
        }
        activate_app(&app)
    }

    /// 把浏览器实例的窗口切到前台（供「切到浏览器窗口」/ 自动化任务聚焦调用）：
    /// - 支持当前桌面可见窗口、被 ⌘H 隐藏的窗口，以及最小化到 Dock 或位于其他 Space 的普通窗口；
    /// - 仅当进程根本不存在或没有任何普通窗口时返回 false。
    pub fn focus_browser_window(pid: u32) -> bool {
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return false;
        };
        let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid_t) else {
            return false;
        };
        if app.isHidden() {
            app.unhide();
        } else if !has_visible_window(pid) && !has_any_normal_window(pid) {
            return false;
        }
        activate_app(&app)
    }

    /// 优雅关闭指定配置目录对应的 macOS 浏览器实例，超时后二次核对并强制退出兜底
    pub fn close_running_profile(
        profile_dir: &Path,
        graceful_timeout: Duration,
        force_timeout: Duration,
    ) -> super::CloseOutcome {
        let Some(pid) = super::find_running_pid(profile_dir) else {
            return super::CloseOutcome::NotRunning;
        };
        // 防跨机拷贝/恢复配置残留旧 PID 撞车误杀无关进程：命令行明确不匹配时拒绝发送任何信号
        if super::unix_lock::macos_process_args_match_profile(pid, profile_dir) == Some(false) {
            return super::CloseOutcome::NotRunning;
        }
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            return super::CloseOutcome::StillRunning;
        };
        let initial_start = super::unix_lock::process_start_time(pid);

        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid_t);
        let terminated_sent = app
            .as_ref()
            .map(|running_app| running_app.terminate())
            .unwrap_or(false);
        if !terminated_sent {
            // SAFETY: AppKit 句柄不存在或 terminate() 返回 false 时退回 SIGTERM 请求优雅退出
            unsafe { libc::kill(pid_t, libc::SIGTERM) };
        }

        // 完全以内核真实状态为准（不依赖 NSRunningApplication::isTerminated()，后台线程无主 RunLoop 会滞后）
        let is_exited = || {
            !super::unix_lock::is_pid_alive(pid) && super::find_running_pid(profile_dir).is_none()
        };

        let deadline = Instant::now() + graceful_timeout;
        while Instant::now() < deadline {
            if is_exited() {
                return super::CloseOutcome::Closed;
            }
            std::thread::sleep(super::CLOSE_POLL_INTERVAL);
        }

        if is_exited() {
            return super::CloseOutcome::Closed;
        }

        // 强杀前二次核验仍是同一初始主进程（覆盖 Chrome 先删 SingletonLock 但主进程仍在写盘未退出的情形）
        let current_owner = super::find_running_pid(profile_dir);
        let same_instance = current_owner == Some(pid)
            || (current_owner.is_none()
                && super::unix_lock::is_pid_alive(pid)
                && initial_start.is_some()
                && super::unix_lock::process_start_time(pid) == initial_start);
        if !same_instance {
            return if is_exited() {
                super::CloseOutcome::Closed
            } else {
                super::CloseOutcome::StillRunning
            };
        }

        let force_sent = app
            .as_ref()
            .map(|running_app| running_app.forceTerminate())
            .unwrap_or(false);
        if !force_sent {
            // SAFETY: 二次核对仍属于目标配置目录的同一初始实例后退回 SIGKILL 强制结束
            unsafe { libc::kill(pid_t, libc::SIGKILL) };
        }

        let force_deadline = Instant::now() + force_timeout;
        while Instant::now() < force_deadline {
            if is_exited() {
                return super::CloseOutcome::Closed;
            }
            std::thread::sleep(super::CLOSE_POLL_INTERVAL);
        }

        if is_exited() {
            super::CloseOutcome::Closed
        } else {
            super::CloseOutcome::StillRunning
        }
    }
}

#[cfg(windows)]
mod win {
    use std::path::Path;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        AttachThreadInput, GetCurrentThreadId, OpenProcess, TerminateProcess, WaitForSingleObject,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow,
        GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostMessageW,
        SetForegroundWindow, ShowWindow, GW_OWNER, HWND_MESSAGE, SW_MINIMIZE, SW_RESTORE, WM_CLOSE,
    };

    const MESSAGE_WINDOW_CLASS: &str = "Chrome_MessageWindow";
    const BROWSER_WINDOW_CLASS: &str = "Chrome_WidgetWin_1";

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn find_running_pid_by_title(title_str: &str) -> Option<u32> {
        let class = wide(MESSAGE_WINDOW_CLASS);
        let title = wide(title_str);
        // SAFETY: 两个字符串均以 0 结尾且在调用期间有效
        let hwnd = unsafe {
            FindWindowExW(
                HWND_MESSAGE,
                std::ptr::null_mut(),
                class.as_ptr(),
                title.as_ptr(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let mut pid = 0u32;
        // SAFETY: hwnd 为刚查到的窗口句柄，pid 指向有效内存
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        (pid != 0).then_some(pid)
    }

    /// 按配置目录查找浏览器主进程号（自动兼容是否携带 `\\?\` / `\\?\UNC\` 前缀）
    pub fn find_running_pid(profile_dir: &Path) -> Option<u32> {
        let norm = super::normalize_path_str(&profile_dir.to_string_lossy());
        if let Some(pid) = find_running_pid_by_title(&norm) {
            return Some(pid);
        }

        let alt = if let Some(rest) =
            super::strip_ascii_prefix_ignore_case(&norm, "\\\\?\\UNC\\")
        {
            Some(format!("\\\\{}", rest))
        } else if let Some(rest) = norm.strip_prefix("\\\\?\\") {
            Some(rest.to_string())
        } else if let Some(rest) = norm.strip_prefix("\\\\") {
            if !norm.starts_with("\\\\.\\") {
                Some(format!("\\\\?\\UNC\\{}", rest))
            } else {
                None
            }
        } else if norm.as_bytes().len() >= 2
            && norm.as_bytes()[0].is_ascii_alphabetic()
            && norm.as_bytes()[1] == b':'
        {
            Some(format!("\\\\?\\{}", norm))
        } else {
            None
        };

        alt.and_then(|candidate| find_running_pid_by_title(&candidate))
    }

    struct FindContext {
        pid: u32,
        found: HWND,
    }

    unsafe fn is_visible_browser_window(hwnd: HWND) -> bool {
        // 最小化仍有可见标志；排除「要恢复页面吗？」等同类名但有所有者的气泡。
        if IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
            return false;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        len > 0 && buf[..len as usize].iter().copied().eq(BROWSER_WINDOW_CLASS.encode_utf16())
    }

    unsafe extern "system" fn collect_visible_pid(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if is_visible_browser_window(hwnd) {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 {
                (*(lparam as *mut super::HashSet<u32>)).insert(pid);
            }
        }
        1
    }

    pub(super) fn visible_browser_pids() -> Option<super::HashSet<u32>> {
        let mut pids = super::HashSet::new();
        // SAFETY: EnumWindows 同步调用回调，集合在整个枚举期间有效且仅由回调写入。
        let complete = unsafe {
            EnumWindows(
                Some(collect_visible_pid),
                &mut pids as *mut super::HashSet<u32> as LPARAM,
            )
        };
        (complete != 0).then_some(pids)
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut FindContext);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == ctx.pid && is_visible_browser_window(hwnd) {
            // EnumWindows 按 Z 序从上到下枚举，第一个命中的就是最上层窗口
            ctx.found = hwnd;
            return 0;
        }
        1
    }

    /// 把浏览器进程最上层的可见主窗口还原并切到前台；没有可见窗口时返回 false
    pub fn focus_browser_window(pid: u32) -> bool {
        let mut ctx = FindContext {
            pid,
            found: std::ptr::null_mut(),
        };
        // SAFETY: 回调只在 EnumWindows 调用期间使用 ctx 指针
        unsafe { EnumWindows(Some(enum_proc), &mut ctx as *mut FindContext as LPARAM) };
        if ctx.found.is_null() {
            return false;
        }
        // SAFETY: found 为枚举得到的有效窗口句柄
        unsafe {
            if IsIconic(ctx.found) != 0 {
                ShowWindow(ctx.found, SW_RESTORE);
            }
            BringWindowToTop(ctx.found);
            if SetForegroundWindow(ctx.found) == 0 {
                // 系统焦点规则拒绝时，先尝试临时附加到当前前台线程的输入队列再置前
                let fg_hwnd = GetForegroundWindow();
                let fg_tid = if fg_hwnd.is_null() {
                    0
                } else {
                    GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut())
                };
                let cur_tid = GetCurrentThreadId();
                let mut focused = false;
                if fg_tid != 0 && fg_tid != cur_tid {
                    if AttachThreadInput(cur_tid, fg_tid, 1) != 0 {
                        BringWindowToTop(ctx.found);
                        focused = SetForegroundWindow(ctx.found) != 0;
                        AttachThreadInput(cur_tid, fg_tid, 0);
                    }
                }
                if !focused {
                    // 仍被拒绝时，最小化后再还原会让窗口重新激活到前台（已在本机实测）
                    ShowWindow(ctx.found, SW_MINIMIZE);
                    ShowWindow(ctx.found, SW_RESTORE);
                    BringWindowToTop(ctx.found);
                    let _ = SetForegroundWindow(ctx.found);
                }
            }
        }
        true
    }

    struct OwnedHandle(HANDLE);

    impl OwnedHandle {
        fn open(access: u32, pid: u32) -> Option<Self> {
            // SAFETY: Win32 OpenProcess 调用，返回空指针表示失败
            let handle = unsafe { OpenProcess(access, 0, pid) };
            (!handle.is_null()).then_some(Self(handle))
        }

        fn is_exited(&self, wait_ms: u32) -> bool {
            // SAFETY: self.0 为有效进程句柄
            unsafe { WaitForSingleObject(self.0, wait_ms) == WAIT_OBJECT_0 }
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: 释放由 OpenProcess 获取的句柄
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct CloseWindowsContext {
        pid: u32,
        sent: usize,
    }

    unsafe extern "system" fn close_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut CloseWindowsContext);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.pid || IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        if !GetWindow(hwnd, GW_OWNER).is_null() {
            return 1;
        }
        let mut buf = [0u16; 64];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 && String::from_utf16_lossy(&buf[..len as usize]) == BROWSER_WINDOW_CLASS {
            if PostMessageW(hwnd, WM_CLOSE, 0, 0) != 0 {
                ctx.sent += 1;
            }
        }
        1
    }

    fn force_kill_process_tree(pid: u32) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let taskkill_ok = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);

        if !taskkill_ok {
            if let Some(handle) = OwnedHandle::open(PROCESS_TERMINATE, pid) {
                // SAFETY: handle 为 PROCESS_TERMINATE 权限打开的目标浏览器主进程句柄
                unsafe {
                    TerminateProcess(handle.0, 1);
                }
            }
        }
    }

    /// 优雅关闭指定配置目录对应的 Windows 独立浏览器实例，超时后二次核对并强杀该实例进程树
    pub fn close_running_profile(
        profile_dir: &Path,
        graceful_timeout: Duration,
        force_timeout: Duration,
    ) -> super::CloseOutcome {
        let Some(pid) = find_running_pid(profile_dir) else {
            return super::CloseOutcome::NotRunning;
        };

        // 提前打开 SYNCHRONIZE 句柄，确保主进程彻底落盘退出（而非仅销毁消息窗口）
        let sync_handle = OwnedHandle::open(PROCESS_SYNCHRONIZE, pid);

        let mut close_ctx = CloseWindowsContext { pid, sent: 0 };
        // SAFETY: 回调仅在 EnumWindows 调用期间使用 close_ctx
        unsafe {
            EnumWindows(
                Some(close_enum_proc),
                &mut close_ctx as *mut CloseWindowsContext as LPARAM,
            );
        }

        // 若没有顶级浏览器窗口（如后台驻留），只需短暂等待即可进入强杀兜底
        let effective_graceful = if close_ctx.sent > 0 {
            graceful_timeout
        } else {
            graceful_timeout.min(Duration::from_millis(300))
        };

        let wait_exited = |timeout: Duration, handle: &Option<OwnedHandle>| -> bool {
            let deadline = Instant::now() + timeout;
            loop {
                let proc_done = handle.as_ref().map(|h| h.is_exited(0)).unwrap_or(true);
                if proc_done && find_running_pid(profile_dir).is_none() {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                let step = super::CLOSE_POLL_INTERVAL
                    .min(deadline.saturating_duration_since(Instant::now()));
                if let Some(h) = handle {
                    let _ = h.is_exited(step.as_millis().min(u32::MAX as u128) as u32);
                } else {
                    std::thread::sleep(step);
                }
            }
        };

        if wait_exited(effective_graceful, &sync_handle) {
            return super::CloseOutcome::Closed;
        }

        // 二次核对仍属于同一配置目录的实例，防止 PID 复用误杀无关进程
        let target_pid = match find_running_pid(profile_dir) {
            Some(current) => current,
            None => {
                if sync_handle
                    .as_ref()
                    .map(|h| !h.is_exited(0))
                    .unwrap_or(false)
                {
                    pid
                } else {
                    return super::CloseOutcome::Closed;
                }
            }
        };

        let kill_sync = if target_pid == pid {
            sync_handle
        } else {
            OwnedHandle::open(PROCESS_SYNCHRONIZE, target_pid)
        };

        force_kill_process_tree(target_pid);

        if wait_exited(force_timeout, &kill_sync) {
            super::CloseOutcome::Closed
        } else {
            super::CloseOutcome::StillRunning
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    #[test]
    fn profile_key_is_stable_case_insensitive_and_trimmed() {
        let key = profile_key("User@Gmail.com");
        assert_eq!(key.len(), 12);
        assert!(is_profile_key(&key));
        assert_eq!(key, profile_key("  user@gmail.com "));
        assert_ne!(key, profile_key("other@gmail.com"));
        // 固定值：防止哈希方式被意外修改，导致已有配置目录与账号失联
        assert_eq!(profile_key("user@gmail.com"), "02ee7bdc4ccf");
    }

    #[test]
    fn is_profile_key_rejects_other_names() {
        assert!(!is_profile_key("Default"));
        assert!(!is_profile_key("ABCDEF123456"));
        assert!(!is_profile_key("abcdef12345"));
        assert!(is_profile_key("abcdef123456"));
    }

    #[test]
    fn normalize_windows_path_uses_backslashes_without_trailing_separator() {
        assert_eq!(normalize_windows_path(" E:/Profiles/ "), "E:\\Profiles");
        assert_eq!(normalize_windows_path("E:\\Profiles\\\\"), "E:\\Profiles");
        assert_eq!(normalize_windows_path("E:\\"), "E:\\");
        assert_eq!(normalize_windows_path("E:/"), "E:\\");
    }

    #[test]
    fn normalize_posix_path_trims_trailing_slashes_but_keeps_root() {
        assert_eq!(
            normalize_posix_path(" /Users/me/Profiles// "),
            "/Users/me/Profiles"
        );
        assert_eq!(normalize_posix_path("/Users/me/My Profiles"), "/Users/me/My Profiles");
        assert_eq!(normalize_posix_path("/"), "/");
        assert_eq!(normalize_posix_path("///"), "/");
        // 反斜杠在 macOS 上是普通文件名字符，不能改写
        assert_eq!(normalize_posix_path("/tmp/a\\b"), "/tmp/a\\b");
    }

    #[cfg(windows)]
    #[test]
    fn resolve_profiles_root_prefers_saved_then_env_then_local() {
        let local = Some(PathBuf::from("C:\\Users\\me\\AppData\\Local"));
        assert_eq!(
            resolve_profiles_root(Some("E:/GoogleManagerProfiles/"), Some("D:\\data"), local.clone()),
            PathBuf::from("E:\\GoogleManagerProfiles")
        );
        assert_eq!(
            resolve_profiles_root(Some("  "), Some("D:\\data"), local.clone()),
            PathBuf::from("D:\\data").join("profiles")
        );
        assert_eq!(
            resolve_profiles_root(None, Some(" "), local.clone()),
            local.unwrap().join("googlemanager").join("profiles")
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_profiles_root_prefers_saved_then_env_then_local_posix() {
        let local = Some(PathBuf::from("/Users/me/Library/Application Support"));
        assert_eq!(
            resolve_profiles_root(Some("/Volumes/Data/GMProfiles/"), Some("/tmp/data"), local.clone()),
            PathBuf::from("/Volumes/Data/GMProfiles")
        );
        assert_eq!(
            resolve_profiles_root(Some("  "), Some("/tmp/data/"), local.clone()),
            PathBuf::from("/tmp/data/profiles")
        );
        assert_eq!(
            resolve_profiles_root(None, Some(" "), local.clone()),
            local.unwrap().join("googlemanager").join("profiles")
        );
    }

    #[test]
    fn detect_browser_prefers_chrome_then_falls_back_to_edge() {
        let candidates = windows_browser_candidates(
            Some(PathBuf::from("C:\\PF")),
            Some(PathBuf::from("C:\\PF86")),
            Some(PathBuf::from("C:\\Local")),
        );
        assert_eq!(candidates.len(), 5);
        assert!(candidates[0].ends_with(
            Path::new("Google")
                .join("Chrome")
                .join("Application")
                .join("chrome.exe")
        ));

        let only_edge = |p: &Path| p.to_string_lossy().ends_with("msedge.exe");
        let found = detect_browser(&candidates, only_edge).unwrap();
        assert!(found.starts_with("C:\\PF86"));

        let local_chrome_and_edge = |p: &Path| {
            let s = p.to_string_lossy();
            s.starts_with("C:\\Local") || s.ends_with("msedge.exe")
        };
        let found = detect_browser(&candidates, local_chrome_and_edge).unwrap();
        assert!(found.starts_with("C:\\Local"));

        assert_eq!(detect_browser(&candidates, |_| false), None);
    }

    #[test]
    fn build_launch_args_includes_login_url_only_on_first_launch() {
        let dir = PathBuf::from("E:\\Profiles\\abcdef123456");
        let first = build_launch_args(&dir, " demo@gmail.com ", true);
        assert_eq!(first[0], OsString::from("--user-data-dir=E:\\Profiles\\abcdef123456"));
        assert!(first.contains(&OsString::from("--no-first-run")));
        assert!(first.contains(&OsString::from("--no-default-browser-check")));
        assert!(first.contains(&OsString::from("--window-name=demo@gmail.com")));
        assert_eq!(first.last().unwrap(), &OsString::from(LOGIN_URL));

        let later = build_launch_args(&dir, "demo@gmail.com", false);
        assert!(!later.contains(&OsString::from(LOGIN_URL)));
        assert_eq!(later.len(), first.len() - 1);
    }

    #[test]
    fn clear_cache_only_removes_whitelisted_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("abcdef123456");
        write_file(&profile.join("GrShaderCache/data"), 100);
        write_file(&profile.join("Default/Cache/Cache_Data/f1"), 200);
        write_file(&profile.join("Default/Service Worker/CacheStorage/x"), 50);
        write_file(&profile.join("Profile 1/GPUCache/y"), 30);
        write_file(&profile.join("Default/Network/Cookies"), 10);
        write_file(&profile.join("Default/Local Storage/leveldb/z"), 10);
        write_file(&profile.join("Default/Service Worker/Database/db"), 10);
        write_file(&profile.join("optimization_guide_model_store/m"), 10);

        let targets = cache_targets(&profile);
        assert_eq!(targets.len(), 4);

        let freed = clear_cache_dir(&profile);
        assert_eq!(freed, 380);
        assert!(!profile.join("GrShaderCache").exists());
        assert!(!profile.join("Default/Cache").exists());
        assert!(!profile.join("Profile 1/GPUCache").exists());
        assert!(profile.join("Default/Network/Cookies").exists());
        assert!(profile.join("Default/Local Storage/leveldb/z").exists());
        assert!(profile.join("Default/Service Worker/Database/db").exists());
        assert!(profile.join("optimization_guide_model_store/m").exists());
    }

    #[test]
    fn clear_profiles_cache_skips_running() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("aaaaaaaaaaaa");
        let b = tmp.path().join("bbbbbbbbbbbb");
        write_file(&a.join("Default/Cache/f"), 10);
        write_file(&b.join("Default/Cache/f"), 20);
        let missing = tmp.path().join("cccccccccccc");

        let result = clear_profiles_cache(&[a.clone(), b.clone(), missing], |dir| dir == b);
        assert_eq!(
            result,
            ClearCacheResult {
                cleared: 1,
                skipped_running: 1,
                freed_bytes: 10
            }
        );
        assert!(b.join("Default/Cache/f").exists());
    }

    #[test]
    fn list_profile_dirs_ignores_unrelated_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let key = profile_key("a@gmail.com");
        fs::create_dir_all(tmp.path().join(&key)).unwrap();
        fs::create_dir_all(tmp.path().join("my-notes")).unwrap();
        write_file(&tmp.path().join("abcdef123456"), 1); // 同名文件而非目录
        let dirs = list_profile_dirs(tmp.path());
        assert_eq!(dirs, vec![tmp.path().join(key)]);
    }

    #[test]
    fn delete_profiles_skips_in_use_and_running() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for email in ["free@gmail.com", "used@gmail.com", "run@gmail.com"] {
            write_file(&profile_dir(root, email).join("Default/Preferences"), 1);
        }
        let emails: Vec<String> = [
            "free@gmail.com",
            "FREE@gmail.com",
            "used@gmail.com",
            "run@gmail.com",
            "none@gmail.com",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let running = profile_dir(root, "run@gmail.com");

        let result = delete_profiles(root, &emails, |e| e == "used@gmail.com", |d| d == running);
        assert_eq!(result, DeleteProfilesResult { deleted: 1, skipped: 2 });
        assert!(!profile_dir(root, "free@gmail.com").exists());
        assert!(profile_dir(root, "used@gmail.com").exists());
        assert!(profile_dir(root, "run@gmail.com").exists());
    }

    #[test]
    fn rename_for_email_change_moves_dir_and_can_roll_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old_dir = profile_dir(root, "old@gmail.com");
        write_file(&old_dir.join("Default/Preferences"), 1);

        // 仅大小写变化：同一目录，不改名
        assert_eq!(
            rename_for_email_change(root, "old@gmail.com", "OLD@gmail.com", |_| false).unwrap(),
            None
        );

        let renamed = rename_for_email_change(root, "old@gmail.com", "new@gmail.com", |_| false)
            .unwrap()
            .unwrap();
        let new_dir = profile_dir(root, "new@gmail.com");
        assert!(!old_dir.exists());
        assert!(new_dir.join("Default/Preferences").exists());

        rollback_rename(&renamed);
        assert!(old_dir.join("Default/Preferences").exists());
        assert!(!new_dir.exists());
    }

    #[test]
    fn rename_for_email_change_refuses_running_or_existing_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_file(&profile_dir(root, "old@gmail.com").join("f"), 1);

        let err = rename_for_email_change(root, "old@gmail.com", "new@gmail.com", |_| true)
            .unwrap_err();
        assert!(err.contains("正在运行"));

        write_file(&profile_dir(root, "taken@gmail.com").join("f"), 1);
        let err = rename_for_email_change(root, "old@gmail.com", "taken@gmail.com", |_| false)
            .unwrap_err();
        assert!(err.contains("未自动合并"));

        // 旧目录不存在：无需处理
        assert_eq!(
            rename_for_email_change(root, "nobody@gmail.com", "x@gmail.com", |_| true).unwrap(),
            None
        );
    }

    /// 路径规范化按 Windows 语义（统一为反斜杠），只在 Windows 上验证
    #[cfg(windows)]
    #[test]
    fn validate_settings_defaults_root_and_checks_browser() {
        let tmp = tempfile::tempdir().unwrap();
        let default_root = tmp.path().join("default-profiles");

        let saved = validate_settings(&BrowserSettingsInput::default(), &default_root).unwrap();
        assert_eq!(saved.browser_path, None);
        assert_eq!(
            saved.profiles_root.as_deref(),
            Some(normalize_path_str(&default_root.to_string_lossy()).as_str())
        );
        assert!(default_root.is_dir());

        let custom = tmp.path().join("custom");
        let fake_exe = tmp.path().join("browser.exe");
        write_file(&fake_exe, 1);
        let saved = validate_settings(
            &BrowserSettingsInput {
                browser_path: Some(fake_exe.to_string_lossy().into_owned()),
                profiles_root: Some(format!("{}/", custom.to_string_lossy())),
            },
            &default_root,
        )
        .unwrap();
        assert_eq!(
            saved.browser_path.as_deref(),
            Some(normalize_path_str(&fake_exe.to_string_lossy()).as_str())
        );
        assert!(!saved.profiles_root.unwrap().ends_with('\\'));
        assert!(custom.is_dir());

        let err = validate_settings(
            &BrowserSettingsInput {
                browser_path: Some(tmp.path().join("missing.exe").to_string_lossy().into_owned()),
                profiles_root: None,
            },
            &default_root,
        )
        .unwrap_err();
        assert!(err.contains("浏览器程序不存在"));

        let err = validate_settings(
            &BrowserSettingsInput {
                browser_path: None,
                profiles_root: Some("relative\\dir".to_string()),
            },
            &default_root,
        )
        .unwrap_err();
        assert!(err.contains("绝对路径"));
    }

    #[test]
    fn macos_browser_candidates_prefer_chrome_and_system_applications() {
        let candidates = macos_browser_candidates(Some(PathBuf::from("/Users/me")));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/Applications/Google Chrome.app"),
                PathBuf::from("/Users/me/Applications/Google Chrome.app"),
                PathBuf::from("/Applications/Microsoft Edge.app"),
                PathBuf::from("/Users/me/Applications/Microsoft Edge.app"),
            ]
        );
        assert_eq!(macos_browser_candidates(None).len(), 2);
    }

    #[test]
    fn enclosing_app_bundle_accepts_bundle_or_inner_executable() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("Google Chrome.app");
        let exe = bundle.join("Contents/MacOS/Google Chrome");
        write_file(&exe, 1);
        let plain = tmp.path().join("chromium");
        write_file(&plain, 1);

        assert!(is_app_bundle(&bundle));
        assert!(!is_app_bundle(&exe));
        assert_eq!(enclosing_app_bundle(&bundle), Some(bundle.clone()));
        assert_eq!(enclosing_app_bundle(&exe), Some(bundle.clone()));
        assert_eq!(enclosing_app_bundle(&plain), None);
        // 名字以 .app 结尾的普通文件不是应用包
        let fake = tmp.path().join("fake.app");
        write_file(&fake, 1);
        assert!(!is_app_bundle(&fake));
    }

    #[test]
    fn macos_cache_mirror_maps_application_support_to_caches() {
        let home = Path::new("/Users/me");
        assert_eq!(
            macos_cache_mirror(
                Path::new("/Users/me/Library/Application Support/googlemanager/profiles/abcdef123456"),
                home
            ),
            Some(PathBuf::from("/Users/me/Library/Caches/googlemanager/profiles/abcdef123456"))
        );
        // 不在 Application Support 下（例如外置磁盘）：缓存就在配置目录里
        assert_eq!(macos_cache_mirror(Path::new("/Volumes/Data/abcdef123456"), home), None);
        assert_eq!(
            macos_cache_mirror(Path::new("/Users/me/Library/Application Support"), home),
            None
        );
    }

    #[test]
    fn parse_singleton_lock_reads_host_and_pid() {
        assert_eq!(
            parse_singleton_lock("macdeMacBook-Air.local-92322"),
            Some(("macdeMacBook-Air.local", 92322))
        );
        assert_eq!(parse_singleton_lock("host-0"), None);
        assert_eq!(parse_singleton_lock("host-abc"), None);
        assert_eq!(parse_singleton_lock("-123"), None);
        assert_eq!(parse_singleton_lock("nohyphen"), None);
    }

    #[cfg(unix)]
    #[test]
    fn find_running_pid_ignores_missing_or_stale_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("abcdef123456");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(find_running_pid(&dir), None);

        // 指向不存在进程的残留锁（进程号取一个几乎不可能存在的值）
        std::os::unix::fs::symlink("somehost-999999", dir.join("SingletonLock")).unwrap();
        assert_eq!(find_running_pid(&dir), None);
        assert_eq!(profile_status(&dir), STATUS_CREATED);
    }

    /// 锁指向本测试进程：进程存在且早于锁创建，应判为运行中
    #[cfg(unix)]
    #[test]
    fn find_running_pid_accepts_live_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("abcdef123456");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        std::os::unix::fs::symlink(format!("my-host-{}", pid), dir.join("SingletonLock")).unwrap();
        assert_eq!(find_running_pid(&dir), Some(pid));
        assert_eq!(profile_status(&dir), STATUS_RUNNING);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn validate_settings_accepts_app_bundle_on_macos() {
        let tmp = tempfile::tempdir().unwrap();
        let default_root = tmp.path().join("default-profiles");
        let bundle = tmp.path().join("Google Chrome.app");
        write_file(&bundle.join("Contents/MacOS/Google Chrome"), 1);

        let saved = validate_settings(
            &BrowserSettingsInput {
                browser_path: Some(format!("{}/", bundle.to_string_lossy())),
                profiles_root: Some(format!(" {}/ ", tmp.path().join("custom").to_string_lossy())),
            },
            &default_root,
        )
        .unwrap();
        assert_eq!(saved.browser_path, Some(bundle.to_string_lossy().into_owned()));
        assert_eq!(
            saved.profiles_root,
            Some(tmp.path().join("custom").to_string_lossy().into_owned())
        );
        assert!(tmp.path().join("custom").is_dir());

        let saved = validate_settings(&BrowserSettingsInput::default(), &default_root).unwrap();
        assert_eq!(saved.browser_path, None);
        assert!(default_root.is_dir());

        let err = validate_settings(
            &BrowserSettingsInput {
                browser_path: Some(tmp.path().join("Missing.app").to_string_lossy().into_owned()),
                profiles_root: None,
            },
            &default_root,
        )
        .unwrap_err();
        assert!(err.contains("浏览器程序不存在"));

        let err = validate_settings(
            &BrowserSettingsInput {
                browser_path: None,
                profiles_root: Some("relative/dir".to_string()),
            },
            &default_root,
        )
        .unwrap_err();
        assert!(err.contains("绝对路径"));
    }

    /// 手动验证：在本机真实启动 Chrome，检查运行检测、聚焦与「无窗口时新开窗口」。
    /// 运行：`cargo test -- --ignored macos_real_chrome --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn macos_real_chrome_detection_and_focus() {
        use std::thread::sleep;
        use std::time::Duration;

        let browser = detect_system_browser().expect("本机未安装 Chrome / Edge");
        let home = dirs::home_dir().unwrap();
        let root = home.join("Library/Application Support/googlemanager-selftest/profiles");
        let email = "selftest@example.com";
        let dir = profile_dir(&root, email);
        let _ = fs::remove_dir_all(&root);

        let first = open_profile(Some(&browser), &root, email).unwrap();
        println!("首次打开: {:?}", first);
        assert_eq!(first.action, ACTION_LAUNCHED);
        assert!(first.first_launch);

        let pid = (0..40)
            .find_map(|_| {
                sleep(Duration::from_millis(250));
                find_running_pid(&dir)
            })
            .expect("浏览器启动后应能检测到运行中");
        println!("运行中，主进程号 {}", pid);
        sleep(Duration::from_secs(2));

        let again = open_profile(Some(&browser), &root, email).unwrap();
        println!("再次打开: {:?}", again);
        assert_eq!(again.action, ACTION_FOCUSED);

        println!("缓存目录: {:?}", cache_mirror(&dir));
        println!("缓存清理目标: {:?}", cache_targets(&dir));

        // SAFETY: 结束本测试启动的浏览器进程
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        let stopped = (0..40).any(|_| {
            sleep(Duration::from_millis(250));
            find_running_pid(&dir).is_none()
        });
        assert!(stopped, "浏览器退出后应检测为未运行");
        assert_eq!(profile_status(&dir), STATUS_CREATED);

        let result = delete_profiles(&root, &[email.to_string()], |_| false, |_| false);
        assert_eq!(result.deleted, 1);
        assert!(macos_cache_mirror(&dir, &home).map_or(true, |m| !m.exists()));
        let _ = fs::remove_dir_all(home.join("Library/Application Support/googlemanager-selftest"));
        let _ = fs::remove_dir_all(home.join("Library/Caches/googlemanager-selftest"));
    }

    /// 手动验证：浏览器在运行但没有窗口（macOS 关掉最后一个窗口时浏览器不退出）时，
    /// 再次打开应让该实例新开窗口。运行：`cargo test -- --ignored macos_real_chrome --nocapture`
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn macos_real_chrome_opens_new_window_when_none_visible() {
        use std::thread::sleep;
        use std::time::Duration;

        let browser = detect_system_browser().expect("本机未安装 Chrome / Edge");
        let home = dirs::home_dir().unwrap();
        let base = home.join("Library/Application Support/googlemanager-selftest2");
        let root = base.join("profiles");
        let email = "nowindow@example.com";
        let dir = profile_dir(&root, email);
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&dir).unwrap();

        let mut args = build_launch_args(&dir, email, false);
        args.push(OsString::from("--no-startup-window"));
        spawn_detached(&browser, &args).unwrap();
        let pid = (0..40)
            .find_map(|_| {
                sleep(Duration::from_millis(250));
                find_running_pid(&dir)
            })
            .expect("浏览器启动后应能检测到运行中");
        sleep(Duration::from_secs(2));
        assert!(!mac::has_visible_window(pid), "--no-startup-window 不应有窗口");

        let result = open_profile(Some(&browser), &root, email).unwrap();
        println!("无窗口时打开: {:?}", result);
        assert_eq!(result.action, ACTION_NEW_WINDOW);
        let shown = (0..40).any(|_| {
            sleep(Duration::from_millis(250));
            mac::has_visible_window(pid)
        });
        assert!(shown, "已运行的实例应新开一个窗口");
        assert_eq!(find_running_pid(&dir), Some(pid), "不应启动第二个实例");

        // SAFETY: 结束本测试启动的浏览器进程
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        sleep(Duration::from_secs(2));
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(home.join("Library/Caches/googlemanager-selftest2"));
    }

    #[test]
    fn usage_counts_profile_dirs_and_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        write_file(&profile_dir(tmp.path(), "a@gmail.com").join("Default/x"), 40);
        write_file(&profile_dir(tmp.path(), "b@gmail.com").join("Default/y"), 2);
        write_file(&tmp.path().join("unrelated/z"), 1000);
        assert_eq!(
            usage(tmp.path()),
            BrowserUsage {
                profiles: 2,
                total_bytes: 42,
                orphan_profiles: 0,
                orphan_bytes: 0,
            }
        );

        let with_emails = usage_with_emails(tmp.path(), &[" A@GMAIL.COM ".to_string()]);
        assert_eq!(
            with_emails,
            BrowserUsage {
                profiles: 2,
                total_bytes: 42,
                orphan_profiles: 1,
                orphan_bytes: 2,
            }
        );

        let orphans = list_orphan_profile_dirs(tmp.path(), &["a@gmail.com".to_string()]);
        assert_eq!(orphans, vec![profile_dir(tmp.path(), "b@gmail.com")]);
    }

    #[test]
    fn reset_profiles_deletes_entire_dir_including_cookies_and_readonly_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = profile_dir(root, "user@gmail.com");
        write_file(&dir.join("Default/Network/Cookies"), 120);
        write_file(&dir.join("Default/Local Storage/leveldb/000003.log"), 80);
        write_file(&dir.join("Default/Extensions/ext1/manifest.json"), 50);
        write_file(&dir.join("Local State"), 30);

        // 模拟 Windows 只读文件
        let ro_file = dir.join("Default/readonly.dat");
        write_file(&ro_file, 20);
        let mut perms = fs::metadata(&ro_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro_file, perms).unwrap();

        // 预先放一个历史遗留暂存目录，确认重置时会顺带清扫
        let stale = root.join(format!("{}old-1", RESET_STAGING_PREFIX));
        write_file(&stale.join("leftover"), 10);

        let result = reset_profiles_with(
            root,
            &[dir.clone(), dir.clone()], // 重复路径应自动去重
            true,
            |_| false,
            |_| CloseOutcome::NotRunning,
            2,
            Duration::ZERO,
        );

        assert_eq!(
            result,
            ResetProfilesResult {
                reset: 1,
                closed_running: 0,
                skipped_running: 0,
                not_found: 0,
                failed: 0,
                freed_bytes: 300,
                errors: Vec::new(),
            }
        );
        assert!(!dir.exists());
        assert!(!stale.exists());
        assert_eq!(profile_status(&dir), STATUS_NONE);
    }

    #[test]
    fn reset_profiles_closes_running_and_handles_skip_or_close_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let run_ok = profile_dir(root, "run-ok@gmail.com");
        let run_stuck = profile_dir(root, "run-stuck@gmail.com");
        let missing = profile_dir(root, "missing@gmail.com");
        write_file(&run_ok.join("Default/Cookies"), 100);
        write_file(&run_stuck.join("Default/Cookies"), 200);

        // close_running = false：跳过所有运行中目录
        let skipped = reset_profiles_with(
            root,
            &[run_ok.clone(), missing.clone()],
            false,
            |d| d == run_ok,
            |_| unreachable!("不应调用关闭"),
            1,
            Duration::ZERO,
        );
        assert_eq!(skipped.reset, 0);
        assert_eq!(skipped.skipped_running, 1);
        assert_eq!(skipped.not_found, 1);
        assert!(run_ok.exists());

        // close_running = true：能关闭的自动关闭并删除，关不掉的跳过并记录错误
        let result = reset_profiles_with(
            root,
            &[run_ok.clone(), run_stuck.clone(), missing.clone()],
            true,
            |d| d == run_ok || d == run_stuck,
            |d| {
                if d == run_ok {
                    CloseOutcome::Closed
                } else {
                    CloseOutcome::StillRunning
                }
            },
            1,
            Duration::ZERO,
        );
        assert_eq!(result.reset, 1);
        assert_eq!(result.closed_running, 1);
        assert_eq!(result.skipped_running, 1);
        assert_eq!(result.not_found, 1);
        assert_eq!(result.failed, 0);
        assert_eq!(result.freed_bytes, 100);
        assert_eq!(result.errors.len(), 1);
        assert!(!run_ok.exists());
        assert!(run_stuck.exists());
    }

    #[test]
    fn reset_profiles_rejects_unmanaged_or_outside_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("profiles");
        let outside = tmp.path().join("other").join("abcdef123456");
        let non_key = root.join("my-personal-folder");
        write_file(&outside.join("data"), 10);
        write_file(&non_key.join("data"), 10);

        let result = reset_profiles_with(
            &root,
            &[root.clone(), outside.clone(), non_key.clone()],
            true,
            |_| false,
            |_| CloseOutcome::NotRunning,
            1,
            Duration::ZERO,
        );

        assert_eq!(result.reset, 0);
        assert_eq!(result.failed, 3);
        assert_eq!(result.errors.len(), 3);
        assert!(outside.exists());
        assert!(non_key.exists());
    }

    #[test]
    fn status_is_none_or_created_for_idle_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let emails = vec!["a@gmail.com".to_string(), "b@gmail.com".to_string()];
        fs::create_dir_all(profile_dir(tmp.path(), "a@gmail.com")).unwrap();
        let result = statuses(tmp.path(), &emails);
        assert_eq!(result.get("a@gmail.com").map(String::as_str), Some(STATUS_CREATED));
        assert_eq!(result.get("b@gmail.com").map(String::as_str), Some(STATUS_NONE));
    }

    #[test]
    fn validate_allowed_google_url_and_statuses_excluding() {
        assert!(validate_allowed_google_url("https://accounts.google.com/o/oauth2/v2/auth?x=1").is_ok());
        assert!(validate_allowed_google_url("https://colab.research.google.com/tun/m/ccu-info").is_ok());
        assert!(validate_allowed_google_url("https://support.google.com/accounts").is_ok());
        assert!(validate_allowed_google_url("http://accounts.google.com/insecure").is_err());
        assert!(validate_allowed_google_url("https://evil-google.com/phish").is_err());

        let args = build_launch_args_with_url(
            Path::new("E:\\Profiles\\abcdef123456"),
            "user@gmail.com",
            Some("https://accounts.google.com/verify"),
            true,
        );
        assert_eq!(args.last().unwrap(), &OsString::from("https://accounts.google.com/verify"));

        let tmp = tempfile::tempdir().unwrap();
        let email = "probe@gmail.com".to_string();
        fs::create_dir_all(profile_dir(tmp.path(), &email)).unwrap();
        let mut hidden = HashSet::new();
        hidden.insert(profile_key(&email));
        let st = statuses_excluding(tmp.path(), &[email.clone()], &hidden);
        assert_eq!(st.get(&email).map(String::as_str), Some(STATUS_CREATED));
    }
}
