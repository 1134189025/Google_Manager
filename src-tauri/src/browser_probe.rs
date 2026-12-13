//! 账号独立浏览器轻量无头 CDP 兜底探测（Colab 计算单元）
//!
//! 资源与安全硬约束：
//! - 全局互斥信号量（并发度 = 1）：任何时刻最多运行 1 个无头 Chrome/Edge，防止连点打爆内存
//! - 竞态协调器（BrowserProbeCoordinator）：隔离 `get_browser_statuses` 绿灯闪烁，并阻止打开/重置操作与探测碰撞
//! - 不强杀用户正在使用的浏览器窗口：运行中返回 `BROWSER_RUNNING`
//! - 极简零重型前端协议：通过 CDP `Network.setExtraHTTPHeaders` 带 `X-Colab-Tunnel: Google` 直达 `/tun/m/ccu-info`
//! - Windows 绑定 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) + `CREATE_NO_WINDOW`，防止闪窗与僵尸进程残留

use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use crate::browser;
use crate::colab_probe::{self, ColabProbeResult, COLAB_CCU_INFO_URL};

const TOTAL_PROBE_TIMEOUT: Duration = Duration::from_secs(18);
const CDP_READY_TIMEOUT: Duration = Duration::from_secs(6);
const PAGE_LOAD_TIMEOUT: Duration = Duration::from_secs(10);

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
    "*google-analytics*",
    "*doubleclick*",
    "*play.google.com/log*",
];

/// 全局无头浏览器探测协调器：强制并发度=1、隔离运行态检测、应用退出兜底清理
pub struct BrowserProbeCoordinator {
    semaphore: Arc<Semaphore>,
    active_profiles: Arc<Mutex<HashMap<String, u32>>>,
}

impl BrowserProbeCoordinator {
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(1)),
            active_profiles: Arc::new(Mutex::new(HashMap::new())),
        }
    }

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

    pub fn kill_all_active(&self) {
        let pids: Vec<u32> = {
            let mut guard = self
                .active_profiles
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let list = guard.values().copied().collect();
            guard.clear();
            list
        };
        for pid in pids {
            terminate_pid_best_effort(pid);
        }
    }
}

#[cfg(windows)]
fn terminate_pid_best_effort(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_TERMINATE,
    };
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
    buffered_events: Vec<serde_json::Value>,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("连接无头浏览器调试通道失败: {}", e))?;
        Ok(Self {
            ws,
            next_id: 1,
            buffered_events: Vec::new(),
        })
    }

    fn clear_buffered_events(&mut self) {
        self.buffered_events.clear();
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
                    if val.get("method").is_some() && self.buffered_events.len() < 128 {
                        self.buffered_events.push(val);
                    }
                }
            }
        }
        Err(format!("等待 CDP 命令 {} 响应超时", method))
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

    fn inspect_navigation_event(
        val: &serde_json::Value,
        target_frame_id: Option<&str>,
        committed_non_blank: &mut bool,
    ) -> bool {
        let method = val.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = val.get("params");
        match method {
            "Page.frameNavigated" => {
                let frame = params.and_then(|p| p.get("frame"));
                let fid = frame.and_then(|f| f.get("id")).and_then(|v| v.as_str());
                let url = frame
                    .and_then(|f| f.get("url"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let frame_ok = target_frame_id.is_none() || fid == target_frame_id;
                if frame_ok && !url.is_empty() && url != "about:blank" {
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

    async fn wait_for_navigation_complete(
        &mut self,
        target_frame_id: Option<&str>,
        timeout: Duration,
    ) {
        let mut committed_non_blank = false;
        let pending = std::mem::take(&mut self.buffered_events);
        for ev in &pending {
            if Self::inspect_navigation_event(ev, target_frame_id, &mut committed_non_blank) {
                return;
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
                    if Self::inspect_navigation_event(
                        &val,
                        target_frame_id,
                        &mut committed_non_blank,
                    ) {
                        break;
                    }
                }
            }
        }
    }
}

async fn run_colab_cdp_probe(port: u16) -> Result<ColabProbeResult, String> {
    let checked_at = Utc::now().to_rfc3339();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .no_proxy()
        .build()
        .map_err(|e| e.to_string())?;

    let ws_url = wait_for_cdp_page_ws(&http, port).await?;
    let mut cdp = CdpClient::connect(&ws_url).await?;

    let _ = cdp.send_cmd("Page.enable", serde_json::json!({})).await;
    let _ = cdp.send_cmd("Network.enable", serde_json::json!({})).await;
    let _ = cdp
        .send_cmd(
            "Network.setBlockedURLs",
            serde_json::json!({ "urls": BLOCKED_RESOURCE_URLS }),
        )
        .await;

    // 去除 Headless UA 标识，避免简单风控拦截
    if let Ok(ver) = cdp.send_cmd("Browser.getVersion", serde_json::json!({})).await {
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

    // 直接附带 X-Colab-Tunnel 头直达 /tun/m/ccu-info（约 1KB JSON 文本，跳过重型 Colab Notebook 前端）
    let _ = cdp
        .send_cmd(
            "Network.setExtraHTTPHeaders",
            serde_json::json!({ "headers": { "X-Colab-Tunnel": "Google" } }),
        )
        .await;
    cdp.clear_buffered_events();
    let nav_res = cdp
        .send_cmd(
            "Page.navigate",
            serde_json::json!({ "url": COLAB_CCU_INFO_URL }),
        )
        .await?;
    if let Some(nav_err) = nav_res
        .get("errorText")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let _ = cdp.send_cmd("Browser.close", serde_json::json!({})).await;
        return Err(format!("无头浏览器访问 Colab 失败: {}", nav_err));
    }
    let target_frame_id = nav_res
        .get("frameId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    cdp.wait_for_navigation_complete(target_frame_id.as_deref(), PAGE_LOAD_TIMEOUT)
        .await;

    let raw_json_str = cdp
        .eval_string(
            "JSON.stringify({ url: String(location.href || ''), text: document.body ? String(document.body.innerText || '') : '' })",
            false,
        )
        .await?;

    let page_snap: serde_json::Value =
        serde_json::from_str(&raw_json_str).unwrap_or_else(|_| serde_json::json!({}));
    let final_url = page_snap
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body_text = page_snap.get("text").and_then(|v| v.as_str()).unwrap_or("");

    let result = if final_url.contains("accounts.google.com") || final_url.contains("servicelogin")
    {
        Err(
            "BROWSER_NOT_LOGGED_IN:该账号独立浏览器尚未登录 Google，请先打开独立浏览器登录后重试"
                .to_string(),
        )
    } else if final_url.is_empty()
        || final_url == "about:blank"
        || final_url.starts_with("chrome-error://")
    {
        Err("无头浏览器未能打开 Colab 页面（请检查网络或代理设置）".to_string())
    } else if let Ok(parsed) =
        colab_probe::parse_colab_response_text(body_text, "browser_probe", &checked_at)
    {
        Ok(parsed)
    } else if final_url.starts_with("https://colab.research.google.com") {
        // 仅当页面已处于 colab.research.google.com 同源上下文时兜底一次 fetch
        let expr = format!(
            "(async () => {{ const r = await fetch('{}', {{ credentials: 'include', headers: {{ 'X-Colab-Tunnel': 'Google' }} }}); return JSON.stringify({{ status: r.status, url: r.url, text: await r.text() }}); }})()",
            COLAB_CCU_INFO_URL
        );
        match cdp.eval_string(&expr, true).await {
            Ok(txt) => {
                let snap: serde_json::Value =
                    serde_json::from_str(&txt).unwrap_or_else(|_| serde_json::json!({}));
                let st = snap.get("status").and_then(|s| s.as_u64()).unwrap_or(0);
                let u = snap
                    .get("url")
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let t = snap.get("text").and_then(|s| s.as_str()).unwrap_or("");
                if st == 401 || u.contains("accounts.google.com") || u.contains("servicelogin") {
                    Err("BROWSER_NOT_LOGGED_IN:该账号独立浏览器尚未登录 Google，请先打开独立浏览器登录后重试".to_string())
                } else {
                    colab_probe::parse_colab_response_text(t, "browser_probe", &checked_at)
                }
            }
            Err(e) => Err(e),
        }
    } else {
        Err(format!("Colab 页面跳转到了非预期地址：{}", final_url))
    };

    let _ = cdp.send_cmd("Browser.close", serde_json::json!({})).await;
    result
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

    // 拿到信号量后再核查是否正在运行（绝不强杀用户已打开的浏览器窗口）
    if browser::find_running_pid(&profile_dir).is_some() {
        return Err(
            "BROWSER_RUNNING:该账号独立浏览器正在运行，请先关闭窗口后再用无头浏览器探测，或改用 Colab OAuth 直连"
                .to_string(),
        );
    }

    let port = allocate_ephemeral_port()?;
    let mut proc_guard = spawn_headless_browser(&binary, &profile_dir, port, &profile_key, coord)?;

    let (res, timed_out) =
        match tokio::time::timeout(TOTAL_PROBE_TIMEOUT, run_colab_cdp_probe(port)).await {
            Ok(inner) => (inner, false),
            Err(_) => (Err("无头浏览器探测 Colab 超时（已自动回收进程）".to_string()), true),
        };

    // 仅在正常完成并已发送 Browser.close 时异步短暂等待优雅退出；超时时直接交由 Drop 立即强杀回收
    if !timed_out {
        proc_guard.wait_briefly_async(Duration::from_millis(1200)).await;
    }
    drop(proc_guard);
    res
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
