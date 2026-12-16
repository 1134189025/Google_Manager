//! 多路复用 Chrome DevTools Protocol (CDP) 客户端、真实有头自动化浏览器启动器与页面交互原语
//!
//! - 支持 Windows 与 macOS 双平台编译运行
//! - `CdpClient` 通过读写分离 + `HashMap<u64, oneshot>` + `broadcast::Sender<CdpEvent>` 实现安全多路复用
//! - `ManagedBrowserProcess` 通过 `keep_open_on_drop` 控制 Drop 时是否保留用户窗口（登录后保留窗口不被误杀）

#![allow(dead_code)]

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::ffi::OsString;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, oneshot, Mutex as TokioMutex};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::browser;
use crate::browser_probe::BrowserProbeCoordinator;

type WsSink = SplitSink<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, Message>;
type PendingMap = HashMap<u64, oneshot::Sender<Result<serde_json::Value, String>>>;

const DEFAULT_CDP_TIMEOUT: Duration = Duration::from_secs(12);
const BROWSER_CLOSE_TIMEOUT: Duration = Duration::from_millis(1200);
const EVENT_CHANNEL_CAPACITY: usize = 256;

const ANTI_DETECTION_BLOCKED_URLS: &[&str] = &[
    "*://*.doubleclick.net/*",
    "*://doubleclick.net/*",
    "*://*.google-analytics.com/*",
    "*://google-analytics.com/*",
    "*://*.googletagmanager.com/*",
    "*://googletagmanager.com/*",
];

const WEBDRIVER_STEALTH_SCRIPT: &str = r#"
(() => {
  try {
    Object.defineProperty(navigator, 'webdriver', {
      get: () => undefined,
      configurable: true
    });
  } catch (_) {}
})();
"#;

static WINDOW_SLOT_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub method: String,
    pub params: serde_json::Value,
}

/// 并发安全、可跨协程共享的多路复用 CDP 客户端
pub struct CdpClient {
    ws_tx: Arc<TokioMutex<WsSink>>,
    pending: Arc<TokioMutex<PendingMap>>,
    next_id: AtomicU64,
    events_tx: broadcast::Sender<CdpEvent>,
    closed: Arc<AtomicBool>,
}

impl CdpClient {
    /// 连接到指定 CDP WebSocket 地址并启动后台读循环
    pub async fn connect(ws_url: &str) -> Result<Self, String> {
        let (ws, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("连接 CDP WebSocket 失败: {}", e))?;
        let (ws_tx, mut ws_rx) = ws.split();

        let ws_tx = Arc::new(TokioMutex::new(ws_tx));
        let pending: Arc<TokioMutex<PendingMap>> = Arc::new(TokioMutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));

        let pending_reader = pending.clone();
        let events_reader = events_tx.clone();
        let closed_reader = closed.clone();

        tokio::spawn(async move {
            while let Some(frame_res) = ws_rx.next().await {
                match frame_res {
                    Ok(Message::Text(txt)) => {
                        let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
                            continue;
                        };
                        if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                            let sender = {
                                let mut map = pending_reader.lock().await;
                                map.remove(&id)
                            };
                            if let Some(tx) = sender {
                                let reply = if let Some(err) = val.get("error") {
                                    Err(err.to_string())
                                } else {
                                    Ok(val.get("result").cloned().unwrap_or(serde_json::Value::Null))
                                };
                                let _ = tx.send(reply);
                            }
                        } else if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                            let params = val
                                .get("params")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}));
                            let _ = events_reader.send(CdpEvent {
                                method: method.to_string(),
                                params,
                            });
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }

            closed_reader.store(true, Ordering::SeqCst);
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err("CDP WebSocket 连接已断开".to_string()));
            }
        });

        Ok(Self {
            ws_tx,
            pending,
            next_id: AtomicU64::new(1),
            events_tx,
            closed,
        })
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub async fn send(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.send_with_timeout(method, params, DEFAULT_CDP_TIMEOUT)
            .await
    }

    pub async fn send_with_timeout(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        if self.is_closed() {
            return Err("CDP WebSocket 连接已断开".to_string());
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending.lock().await;
            if self.is_closed() {
                return Err("CDP WebSocket 连接已断开".to_string());
            }
            map.insert(id, tx);
        }

        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params
        })
        .to_string();

        let send_res = {
            let mut sink = self.ws_tx.lock().await;
            tokio::time::timeout(timeout, sink.send(Message::Text(payload))).await
        };

        match send_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let mut map = self.pending.lock().await;
                map.remove(&id);
                return Err(format!("发送 CDP 命令 {} 失败: {}", method, e));
            }
            Err(_) => {
                let mut map = self.pending.lock().await;
                map.remove(&id);
                return Err(format!("发送 CDP 命令 {} 超时", method));
            }
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err_msg))) => Err(format!("CDP {} 报错: {}", method, err_msg)),
            Ok(Err(_)) => Err("CDP WebSocket 连接已断开".to_string()),
            Err(_) => {
                let mut map = self.pending.lock().await;
                map.remove(&id);
                Err(format!("等待 CDP 命令 {} 响应超时", method))
            }
        }
    }

    /// 尝试发送 `Browser.close`（1.2s 超时），发送并被接受或连接随即关闭视为成功
    pub async fn send_browser_close(&self) -> bool {
        match self
            .send_with_timeout("Browser.close", serde_json::json!({}), BROWSER_CLOSE_TIMEOUT)
            .await
        {
            Ok(_) => true,
            Err(err) => err.contains("连接已断开") && self.is_closed(),
        }
    }

    pub async fn eval_json(&self, expression: &str) -> Result<serde_json::Value, String> {
        self.eval_json_impl(expression, false, DEFAULT_CDP_TIMEOUT)
            .await
    }

    pub async fn eval_json_async(&self, expression: &str) -> Result<serde_json::Value, String> {
        self.eval_json_impl(expression, true, DEFAULT_CDP_TIMEOUT)
            .await
    }

    pub async fn eval_json_async_timeout(
        &self,
        expression: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        self.eval_json_impl(expression, true, timeout).await
    }

    async fn eval_json_impl(
        &self,
        expression: &str,
        await_promise: bool,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let res = self
            .send_with_timeout(
                "Runtime.evaluate",
                serde_json::json!({
                    "expression": expression,
                    "awaitPromise": await_promise,
                    "returnByValue": true
                }),
                timeout,
            )
            .await?;

        if let Some(exc) = res.get("exceptionDetails") {
            let detail = exc
                .get("exception")
                .and_then(|e| e.get("description").or_else(|| e.get("value")))
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("页面脚本执行异常");
            return Err(format!("CDP 脚本异常: {}", detail));
        }

        let val = res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        Ok(val)
    }

    pub async fn eval_string(
        &self,
        expression: &str,
        await_promise: bool,
    ) -> Result<String, String> {
        let val = self
            .eval_json_impl(expression, await_promise, DEFAULT_CDP_TIMEOUT)
            .await?;
        Ok(match val {
            serde_json::Value::String(s) => s,
            serde_json::Value::Null => String::new(),
            other => other.to_string(),
        })
    }

    /// 模拟真实鼠标点击：`mouseMoved` -> `mousePressed` -> 35ms -> `mouseReleased`
    pub async fn click_point(&self, x: f64, y: f64) -> Result<(), String> {
        self.send(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
                "button": "none",
                "clickCount": 0
            }),
        )
        .await?;

        self.send(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;

        tokio::time::sleep(Duration::from_millis(35)).await;

        self.send(
            "Input.dispatchMouseEvent",
            serde_json::json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1
            }),
        )
        .await?;
        Ok(())
    }

    /// 清空当前聚焦输入框：Windows 发送 Ctrl+A (`modifiers: 2`)，macOS 发送 Meta+A (`modifiers: 4`)，随后 Backspace
    pub async fn clear_focused_input(&self) -> Result<(), String> {
        let select_all_mod: u32 = if cfg!(target_os = "macos") { 4 } else { 2 };

        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                serde_json::json!({
                    "type": "keyDown",
                    "modifiers": select_all_mod,
                    "key": "a",
                    "code": "KeyA",
                    "windowsVirtualKeyCode": 65,
                    "nativeVirtualKeyCode": 65
                }),
            )
            .await;
        let _ = self
            .send(
                "Input.dispatchKeyEvent",
                serde_json::json!({
                    "type": "keyUp",
                    "modifiers": select_all_mod,
                    "key": "a",
                    "code": "KeyA",
                    "windowsVirtualKeyCode": 65,
                    "nativeVirtualKeyCode": 65
                }),
            )
            .await;

        tokio::time::sleep(Duration::from_millis(20)).await;

        self.send(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "keyDown",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8
            }),
        )
        .await?;
        self.send(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "keyUp",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8
            }),
        )
        .await?;
        Ok(())
    }

    /// 发送 Enter 按键（`windowsVirtualKeyCode: 13`）
    pub async fn press_enter(&self) -> Result<(), String> {
        self.send(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "rawKeyDown",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13,
                "text": "\r",
                "unmodifiedText": "\r"
            }),
        )
        .await?;
        self.send(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "char",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13,
                "text": "\r",
                "unmodifiedText": "\r"
            }),
        )
        .await?;
        self.send(
            "Input.dispatchKeyEvent",
            serde_json::json!({
                "type": "keyUp",
                "key": "Enter",
                "code": "Enter",
                "windowsVirtualKeyCode": 13,
                "nativeVirtualKeyCode": 13
            }),
        )
        .await?;
        Ok(())
    }

    /// 将目标元素瞬间滚动到视口中央，并最多轮询 6×120ms 直至中心点坐标变化 `< 2.0px`
    pub async fn scroll_and_wait_stable_box(&self, selector_js: &str) -> Option<(f64, f64)> {
        let scroll_expr = format!(
            r#"(() => {{
                const el = ({selector_js});
                if (!el) return null;
                try {{
                    el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
                }} catch (_) {{
                    try {{ el.scrollIntoView(true); }} catch (_) {{}}
                }}
                const r = el.getBoundingClientRect();
                if (!r || r.width <= 0 || r.height <= 0) return null;
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2 }};
            }})()"#
        );

        let measure_expr = format!(
            r#"(() => {{
                const el = ({selector_js});
                if (!el) return null;
                const r = el.getBoundingClientRect();
                if (!r || r.width <= 0 || r.height <= 0) return null;
                return {{ x: r.left + r.width / 2, y: r.top + r.height / 2 }};
            }})()"#
        );

        let parse_pt = |val: serde_json::Value| -> Option<(f64, f64)> {
            let x = val.get("x").and_then(|v| v.as_f64())?;
            let y = val.get("y").and_then(|v| v.as_f64())?;
            (x.is_finite() && y.is_finite() && x > 0.0 && y > 0.0).then_some((x, y))
        };

        let mut prev = self.eval_json(&scroll_expr).await.ok().and_then(parse_pt)?;

        for _ in 0..6 {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let Some(curr) = self.eval_json(&measure_expr).await.ok().and_then(parse_pt) else {
                continue;
            };
            if (curr.0 - prev.0).abs() < 2.0 && (curr.1 - prev.1).abs() < 2.0 {
                return Some(curr);
            }
            prev = curr;
        }
        Some(prev)
    }

    /// 聚焦并填写可见输入框（不触发提交）：
    /// `Page.bringToFront` -> 稳态点击 -> `focus/select` + `clear_focused_input` + prototype setter 清空
    /// -> `Input.insertText` -> 校验 `el.value === value` 否则 prototype setter + `InputEvent` + `Event('change')`
    pub async fn fill_input_without_submit(
        &self,
        selector_js: &str,
        value: &str,
        fallback_x: f64,
        fallback_y: f64,
    ) -> Result<bool, String> {
        let _ = self.send("Page.bringToFront", serde_json::json!({})).await;

        let exists_expr = format!("Boolean(({selector_js}))");
        let exists = self
            .eval_json(&exists_expr)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !exists {
            return Ok(false);
        }

        let (click_x, click_y) = self
            .scroll_and_wait_stable_box(selector_js)
            .await
            .unwrap_or((fallback_x, fallback_y));

        if click_x > 0.0 && click_y > 0.0 {
            let _ = self.click_point(click_x, click_y).await;
        }

        let focus_expr = format!(
            r#"(() => {{
                const el = ({selector_js});
                if (!el) return false;
                try {{ el.focus(); }} catch (_) {{}}
                try {{ if (typeof el.select === 'function') el.select(); }} catch (_) {{}}
                return true;
            }})()"#
        );
        let _ = self.eval_json(&focus_expr).await;

        let _ = self.clear_focused_input().await;

        let clear_proto_expr = format!(
            r#"(() => {{
                const el = ({selector_js});
                if (!el) return false;
                try {{
                    const proto = el instanceof HTMLTextAreaElement
                        ? HTMLTextAreaElement.prototype
                        : HTMLInputElement.prototype;
                    const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                    if (desc && typeof desc.set === 'function') {{
                        desc.set.call(el, '');
                    }} else {{
                        el.value = '';
                    }}
                    el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    el.focus();
                }} catch (_) {{}}
                return true;
            }})()"#
        );
        let _ = self.eval_json(&clear_proto_expr).await;

        let _ = self
            .send("Input.insertText", serde_json::json!({ "text": value }))
            .await;

        let value_js = serde_json::to_string(value)
            .map_err(|e| format!("序列化输入值失败: {}", e))?;

        let verify_and_fix_expr = format!(
            r#"(() => {{
                const el = ({selector_js});
                if (!el) return false;
                const target = {value_js};
                if (String(el.value || '') === target) {{
                    return true;
                }}
                try {{
                    const proto = el instanceof HTMLTextAreaElement
                        ? HTMLTextAreaElement.prototype
                        : HTMLInputElement.prototype;
                    const desc = Object.getOwnPropertyDescriptor(proto, 'value');
                    if (desc && typeof desc.set === 'function') {{
                        desc.set.call(el, target);
                    }} else {{
                        el.value = target;
                    }}
                    try {{
                        el.dispatchEvent(new InputEvent('input', {{
                            bubbles: true,
                            cancelable: true,
                            data: target,
                            inputType: 'insertText'
                        }}));
                    }} catch (_) {{
                        el.dispatchEvent(new Event('input', {{ bubbles: true }}));
                    }}
                    el.dispatchEvent(new Event('change', {{ bubbles: true }}));
                }} catch (_) {{}}
                return String(el.value || '') === target;
            }})()"#
        );

        let matched = self
            .eval_json(&verify_and_fix_expr)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        Ok(matched)
    }

    /// 点击页面的“下一步”按钮，支持 JS 点击 / Enter / CDP 真实坐标点击兜底
    pub async fn click_live_next_btn(
        &self,
        next_btn_js: &str,
        input_selector_js: &str,
        prefer_js_and_enter: bool,
    ) -> Result<bool, String> {
        let _ = self.send("Page.bringToFront", serde_json::json!({})).await;

        let js_click_expr = format!(
            r#"(() => {{
                const btn = ({next_btn_js});
                if (!btn) return false;
                try {{
                    btn.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
                }} catch (_) {{}}
                try {{ btn.focus(); }} catch (_) {{}}
                try {{ btn.click(); return true; }} catch (_) {{ return false; }}
            }})()"#
        );

        let refocus_input_expr = format!(
            r#"(() => {{
                const el = ({input_selector_js});
                if (!el) return false;
                try {{ el.focus(); return true; }} catch (_) {{ return false; }}
            }})()"#
        );

        if prefer_js_and_enter {
            let clicked_js = self
                .eval_json(&js_click_expr)
                .await
                .ok()
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if clicked_js {
                return Ok(true);
            }
            let _ = self.eval_json(&refocus_input_expr).await;
            if self.press_enter().await.is_ok() {
                return Ok(true);
            }
            if let Some((bx, by)) = self.scroll_and_wait_stable_box(next_btn_js).await {
                self.click_point(bx, by).await?;
                return Ok(true);
            }
            return Ok(false);
        }

        if let Some((bx, by)) = self.scroll_and_wait_stable_box(next_btn_js).await {
            self.click_point(bx, by).await?;
            return Ok(true);
        }

        let clicked_js = self
            .eval_json(&js_click_expr)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if clicked_js {
            return Ok(true);
        }

        let focused = self
            .eval_json(&refocus_input_expr)
            .await
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if focused {
            self.press_enter().await?;
            return Ok(true);
        }

        Ok(false)
    }

    /// 填写可见输入框并尝试点击下一步（或回车提交）
    pub async fn type_into_visible_box(
        &self,
        selector_js: &str,
        next_btn_js: &str,
        value: &str,
        fallback_x: f64,
        fallback_y: f64,
    ) -> Result<bool, String> {
        let filled = self
            .fill_input_without_submit(selector_js, value, fallback_x, fallback_y)
            .await?;
        if !filled {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        let clicked = self
            .click_live_next_btn(next_btn_js, selector_js, false)
            .await?;
        if !clicked {
            let _ = self.press_enter().await;
        }
        Ok(true)
    }

    /// 启用基础 CDP 域并应用轻量化反检测与追踪脚本屏蔽
    pub async fn apply_anti_detection(&self) -> Result<(), String> {
        self.send("Page.enable", serde_json::json!({})).await?;
        self.send("Network.enable", serde_json::json!({})).await?;
        self.send("Runtime.enable", serde_json::json!({})).await?;

        if let Ok(ver) = self.send("Browser.getVersion", serde_json::json!({})).await {
            if let Some(ua) = ver.get("userAgent").and_then(|v| v.as_str()) {
                let clean_ua = ua.replace("HeadlessChrome/", "Chrome/");
                let _ = self
                    .send(
                        "Emulation.setUserAgentOverride",
                        serde_json::json!({ "userAgent": clean_ua }),
                    )
                    .await;
            }
        }

        let _ = self
            .send(
                "Page.addScriptToEvaluateOnNewDocument",
                serde_json::json!({ "source": WEBDRIVER_STEALTH_SCRIPT }),
            )
            .await;

        let _ = self
            .send(
                "Network.setBlockedURLs",
                serde_json::json!({ "urls": ANTI_DETECTION_BLOCKED_URLS }),
            )
            .await;

        Ok(())
    }
}

/// 绑定 `127.0.0.1:0` 分配一个当前可用的本机临时端口
pub fn allocate_ephemeral_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("无法分配本机临时调试端口: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取调试端口失败: {}", e))?
        .port();
    drop(listener);
    Ok(port)
}

/// 轮询 `http://127.0.0.1:{port}/json/list`，查找可交互 `page` target 的 `webSocketDebuggerUrl`
pub async fn wait_for_cdp_page_ws(port: u16, timeout: Duration) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .map_err(|e| format!("构造本地 CDP HTTP 客户端失败: {}", e))?;

    let list_url = format!("http://127.0.0.1:{}/json/list", port);
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&list_url).send().await {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<Vec<serde_json::Value>>().await {
                    if let Some(ws) = arr.iter().find_map(|item| {
                        let is_page = item.get("type").and_then(|v| v.as_str()) == Some("page");
                        if !is_page {
                            return None;
                        }
                        let page_url = item
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_ascii_lowercase();
                        if page_url.starts_with("chrome://")
                            || page_url.starts_with("devtools://")
                            || page_url.starts_with("chrome-extension://")
                        {
                            return None;
                        }
                        item.get("webSocketDebuggerUrl")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }) {
                        return Ok(ws);
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    Err(format!("等待浏览器 CDP 页面接口就绪超时（端口 {}）", port))
}

/// 轮询 `http://127.0.0.1:{port}/json/list`，按 `id == target_id` 查找对应的 `webSocketDebuggerUrl`
pub async fn wait_for_target_ws(
    port: u16,
    target_id: &str,
    timeout: Duration,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .map_err(|e| format!("构造本地 CDP HTTP 客户端失败: {}", e))?;

    let list_url = format!("http://127.0.0.1:{}/json/list", port);
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&list_url).send().await {
            if resp.status().is_success() {
                if let Ok(arr) = resp.json::<Vec<serde_json::Value>>().await {
                    if let Some(ws) = arr.iter().find_map(|item| {
                        let id_match =
                            item.get("id").and_then(|v| v.as_str()) == Some(target_id);
                        if !id_match {
                            return None;
                        }
                        item.get("webSocketDebuggerUrl")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    }) {
                        return Ok(ws);
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    Err(format!(
        "等待标签页 Target {} 的 CDP WebSocket 就绪超时",
        target_id
    ))
}

/// 清理 `<profile_dir>/Default/Preferences` 中的异常退出标记，避免弹出“恢复页面”气泡干扰自动化
pub fn sanitize_profile_preferences(profile_dir: &Path) {
    let pref_path = profile_dir.join("Default").join("Preferences");
    let Ok(raw) = std::fs::read_to_string(&pref_path) else {
        return;
    };
    let Ok(mut root) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(obj) = root.as_object_mut() else {
        return;
    };

    let profile_entry = obj
        .entry("profile".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if let Some(profile_obj) = profile_entry.as_object_mut() {
        profile_obj.insert(
            "exit_type".to_string(),
            serde_json::Value::String("Normal".to_string()),
        );
        profile_obj.insert("exited_cleanly".to_string(), serde_json::Value::Bool(true));
    }

    if let Ok(serialized) = serde_json::to_string(&root) {
        let _ = std::fs::write(&pref_path, serialized);
    }
}

/// 阶梯式分配并发可见自动化浏览器窗口坐标（8 个槽位循环）
pub fn next_window_slot() -> (usize, i32, i32) {
    let slot = WINDOW_SLOT_COUNTER.fetch_add(1, Ordering::Relaxed) % 8;
    let win_x = 36 + ((slot % 4) as i32) * 120;
    let win_y = 32 + ((slot / 4) as i32) * 90 + ((slot % 4) as i32) * 38;
    (slot, win_x, win_y)
}

#[cfg(windows)]
fn terminate_pid_tree(pid: u32) {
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
fn terminate_pid_tree(pid: u32) {
    unsafe {
        let pgid = pid as libc::pid_t;
        if pgid > 0 {
            let _ = libc::kill(-pgid, libc::SIGKILL);
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(any(windows, unix)))]
fn terminate_pid_tree(_pid: u32) {}

/// 托管的真实有头自动化浏览器进程
///
/// 不强制绑定不可解绑的 `KILL_ON_JOB_CLOSE` Job Object，而是通过 `keep_open_on_drop`
/// 与 `BrowserProbeCoordinator::visible_automation_profiles` 精确控制生命周期：
/// - `keep_open_on_drop == false`：Drop 时自动结束整棵子进程树并从 `visible_automation_profiles` 注销
/// - `keep_open_on_drop == true`：同步标记协调器 `keep_open = true`（退出应用也不强杀），
///   Drop 时仅从 `visible_automation_profiles` 注销，让窗口转为普通用户浏览器保留
pub struct ManagedBrowserProcess {
    child: Child,
    pid: u32,
    cdp_port: u16,
    profile_key: String,
    visible_automation_profiles: Arc<Mutex<HashMap<String, (u32, bool)>>>,
    keep_open_on_drop: AtomicBool,
}

impl ManagedBrowserProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn cdp_port(&self) -> u16 {
        self.cdp_port
    }

    pub fn profile_key(&self) -> &str {
        &self.profile_key
    }

    pub fn set_keep_open(&self, keep: bool) {
        self.keep_open_on_drop.store(keep, Ordering::SeqCst);
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&self.profile_key) {
            if entry.0 == self.pid {
                entry.1 = keep;
            }
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// 优先通过 CDP `Browser.close` 优雅退出（最多等 1500ms），超时或未传 CDP 时强杀进程树并注销登记
    pub async fn close_gracefully(&mut self, cdp: Option<&CdpClient>) {
        self.set_keep_open(false);
        if let Some(client) = cdp {
            let _ = client.send_browser_close().await;
            let deadline = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < deadline {
                if !self.is_alive() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
        }
        if self.is_alive() {
            terminate_pid_tree(self.pid);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(&self.profile_key).map(|&(pid, _)| pid) == Some(self.pid) {
            guard.remove(&self.profile_key);
        }
    }
}

impl Drop for ManagedBrowserProcess {
    fn drop(&mut self) {
        let keep_open = self.keep_open_on_drop.load(Ordering::SeqCst);
        if !keep_open {
            if matches!(self.child.try_wait(), Ok(None)) {
                terminate_pid_tree(self.pid);
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        let mut guard = self
            .visible_automation_profiles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(&self.profile_key).map(|&(pid, _)| pid) == Some(self.pid) {
            guard.remove(&self.profile_key);
        }
    }
}

/// 启动真实有头 Chrome/Edge 自动化浏览器实例（禁止 `--headless`）
pub fn launch_visible_automation_browser(
    browser_path: Option<&Path>,
    profiles_root: &Path,
    email: &str,
    initial_url: &str,
    coord: &BrowserProbeCoordinator,
) -> Result<ManagedBrowserProcess, String> {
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
    std::fs::create_dir_all(&profile_dir)
        .map_err(|e| format!("创建账号浏览器配置目录失败 {}: {}", profile_dir.display(), e))?;

    if browser::find_running_pid(&profile_dir).is_some() {
        return Err(
            "BROWSER_RUNNING:该账号独立浏览器正在运行，请先关闭窗口后再启动自动任务".to_string(),
        );
    }

    sanitize_profile_preferences(&profile_dir);

    let cdp_port = allocate_ephemeral_port()?;
    let (_slot, win_x, win_y) = next_window_slot();

    let mut user_data_dir = OsString::from("--user-data-dir=");
    user_data_dir.push(profile_dir.as_os_str());

    let args = vec![
        user_data_dir,
        OsString::from(format!("--remote-debugging-port={}", cdp_port)),
        OsString::from("--no-first-run"),
        OsString::from("--no-default-browser-check"),
        OsString::from("--disable-session-crashed-bubble"),
        OsString::from("--hide-crash-restore-bubble"),
        OsString::from("--disable-sync"),
        OsString::from("--disable-features=CalculateNativeWinOcclusion"),
        OsString::from("--disable-backgrounding-occluded-windows"),
        OsString::from("--disable-background-timer-throttling"),
        OsString::from("--disable-renderer-backgrounding"),
        OsString::from("--window-size=1180,820"),
        OsString::from(format!("--window-position={},{}", win_x, win_y)),
        OsString::from(format!("--window-name={}", email.trim())),
        OsString::from(initial_url),
    ];

    let mut cmd = Command::new(&binary);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("启动自动化浏览器失败 {}: {}", binary.display(), e))?;
    let pid = child.id();

    coord.register_visible_automation(&profile_key, pid);

    Ok(ManagedBrowserProcess {
        child,
        pid,
        cdp_port,
        profile_key,
        visible_automation_profiles: coord.visible_automation_arc(),
        keep_open_on_drop: AtomicBool::new(false),
    })
}
