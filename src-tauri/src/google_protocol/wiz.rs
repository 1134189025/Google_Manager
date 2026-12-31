use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::{form_urlencoded, Url};

use super::client::{
    build_protocol_client, is_accounts_google_host, is_reauth_url, read_body_limited,
};
use super::cookies::GoogleCookieJar;
use super::{ProtocolError, ProtocolRuntimeConfig};

const MAX_BOOTSTRAP_HTML_BYTES: usize = 5 * 1024 * 1024;
const MAX_BATCH_RESP_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_WIZ_ENDPOINT: &str =
    "https://myaccount.google.com/_/AccountSettingsUi/data/batchexecute";

fn re_snlm0e() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""SNlM0e"\s*:\s*"([^"]+)""#).expect("valid SNlM0e regex"))
}

fn re_cfb2h() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""cfb2h"\s*:\s*"([^"]+)""#).expect("valid cfb2h regex"))
}

fn re_fdrfje() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""FdrFJe"\s*:\s*"([^"]+)""#).expect("valid FdrFJe regex"))
}

fn re_thykhd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""thykhd"\s*:\s*"([^"]+)""#).expect("valid thykhd regex"))
}

/// 从 `wrb.fr` 帧解析出的单条 Google Wiz RPC 响应
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WizBatchFrame {
    pub rpc_id: String,
    pub raw_inner: String,
    pub error_detail: String,
}

/// Google Boq / Wiz 协议会话（复用于会员探测、家庭组、Antigravity 申诉等）
pub struct WizSession {
    client: reqwest::Client,
    jar: Arc<GoogleCookieJar>,
    user_agent: String,
    at_token: String,
    build_label: String,
    f_sid: String,
    thykhd_token: String,
    rapt_token: String,
    req_seq: AtomicU64,
    last_batch_status: AtomicU16,
}

impl WizSession {
    /// 创建 WizSession，内部构建挂载 `GoogleCookieJar` 的 HTTP 客户端
    pub fn new(
        jar: Arc<GoogleCookieJar>,
        config: &ProtocolRuntimeConfig,
    ) -> Result<Self, ProtocolError> {
        let client = build_protocol_client(Arc::clone(&jar), config)?;
        Ok(Self {
            client,
            jar,
            user_agent: config.effective_user_agent().to_string(),
            at_token: String::new(),
            build_label: String::new(),
            f_sid: String::new(),
            thykhd_token: String::new(),
            rapt_token: String::new(),
            req_seq: AtomicU64::new(100_000),
            last_batch_status: AtomicU16::new(0),
        })
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn jar(&self) -> &Arc<GoogleCookieJar> {
        &self.jar
    }

    /// 最近一次 `exec_wiz_batch` 收到的 HTTP 状态码；未收到响应时为 `None`
    pub fn last_batch_status(&self) -> Option<u16> {
        match self.last_batch_status.load(Ordering::Relaxed) {
            0 => None,
            code => Some(code),
        }
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// 引导访问指定 Google Boq/Wiz 页面，自动提取 `SNlM0e` (at)、`cfb2h` (bl)、`FdrFJe` (f.sid)、`thykhd` 与 `rapt`
    pub async fn bootstrap_page(&mut self, page_url: &str) -> Result<String, ProtocolError> {
        let resp = self
            .client
            .get(page_url)
            .header("User-Agent", &self.user_agent)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Accept-Language", "en-US,en;q=0.5")
            .header("Upgrade-Insecure-Requests", "1")
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "none")
            .header("Sec-Fetch-User", "?1")
            .send()
            .await
            .map_err(|e| ProtocolError::Network(format!("访问 Google 页面失败: {e}")))?;

        let final_url = resp.url().clone();
        let host = final_url.host_str().unwrap_or("");
        if is_accounts_google_host(host) {
            if is_reauth_url(&final_url) {
                return Err(ProtocolError::ReauthRequired(
                    "Google 要求重新验证身份（RAPT），请打开独立浏览器完成验证后重试".to_string(),
                ));
            }
            return Err(ProtocolError::Unauthenticated(
                "Google 网页登录态已失效或未完成登录，请更新 Cookie 或在独立浏览器重新登录"
                    .to_string(),
            ));
        }

        let status = resp.status();
        if status.as_u16() == 429 {
            return Err(ProtocolError::RateLimited(
                "访问 Google 页面触发限流（HTTP 429），请稍后重试".to_string(),
            ));
        }
        if !status.is_success() {
            return Err(ProtocolError::Network(format!(
                "Google 页面返回异常状态码 HTTP {}",
                status.as_u16()
            )));
        }

        for (k, v) in final_url.query_pairs() {
            if k == "rapt" {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    self.rapt_token = trimmed.to_string();
                }
                break;
            }
        }

        let body = read_body_limited(resp, MAX_BOOTSTRAP_HTML_BYTES).await?;

        if let Some(caps) = re_snlm0e().captures(&body) {
            if let Some(m) = caps.get(1) {
                self.at_token = unescape_wiz_json_string(m.as_str());
            }
        }
        if let Some(caps) = re_cfb2h().captures(&body) {
            if let Some(m) = caps.get(1) {
                self.build_label = unescape_wiz_json_string(m.as_str());
            }
        }
        if let Some(caps) = re_fdrfje().captures(&body) {
            if let Some(m) = caps.get(1) {
                self.f_sid = unescape_wiz_json_string(m.as_str());
            }
        }
        if let Some(caps) = re_thykhd().captures(&body) {
            if let Some(m) = caps.get(1) {
                self.thykhd_token = unescape_wiz_json_string(m.as_str());
            }
        }

        if self.at_token.is_empty() || self.build_label.is_empty() {
            return Err(ProtocolError::Unauthenticated(
                "未能从页面提取有效的 XSRF (SNlM0e) 或 Boq 构建标识 (cfb2h)，网页登录态可能已过期"
                    .to_string(),
            ));
        }

        Ok(body)
    }

    /// 通用 Google Wiz `batchexecute` RPC 批量调用
    pub async fn exec_wiz_batch(
        &self,
        endpoint: &str,
        source_path: &str,
        origin: &str,
        referer: &str,
        ext_header: Option<&str>,
        calls: &[(&str, &str)],
    ) -> Result<HashMap<String, WizBatchFrame>, ProtocolError> {
        if calls.is_empty() {
            return Err(ProtocolError::Parse("Wiz RPC 批量调用列表不能为空".to_string()));
        }

        let effective_endpoint = if endpoint.trim().is_empty() {
            DEFAULT_WIZ_ENDPOINT
        } else {
            endpoint.trim()
        };

        let parsed_endpoint = Url::parse(effective_endpoint)
            .map_err(|e| ProtocolError::Parse(format!("Wiz endpoint URL 无效: {e}")))?;

        let host = parsed_endpoint.host_str().unwrap_or("");
        let effective_origin = if !origin.trim().is_empty() {
            origin.trim().to_string()
        } else {
            format!("{}://{}", parsed_endpoint.scheme(), host)
        };

        // 与 xieyi/wiz_session.go:282-292 保持一致：
        // antigravity.google.com 不传 soc-app / soc-platform / soc-device；
        // one.google.com 传 soc-app=727；其余传 soc-app=1
        let (include_soc_params, soc_app) = if host.eq_ignore_ascii_case("antigravity.google.com") {
            (false, "")
        } else if host.eq_ignore_ascii_case("one.google.com") {
            (true, "727")
        } else {
            (true, "1")
        };

        let mut rpc_ids = Vec::with_capacity(calls.len());
        let mut envelope_inner = Vec::with_capacity(calls.len());
        for (i, (rpc_id, payload)) in calls.iter().enumerate() {
            rpc_ids.push(*rpc_id);
            let idx = if calls.len() == 1 {
                "generic".to_string()
            } else {
                (i + 1).to_string()
            };
            envelope_inner.push(serde_json::json!([*rpc_id, *payload, Value::Null, idx]));
        }

        let f_req_str = serde_json::to_string(&vec![envelope_inner])
            .map_err(|e| ProtocolError::Parse(format!("序列化 Wiz f.req 失败: {e}")))?;

        // 每次调用递增 100000（首调为 200000，与 Go atomic.AddInt64(&s.reqSeq, 100000) 一致）
        let req_id = self.req_seq.fetch_add(100_000, Ordering::Relaxed) + 100_000;

        let mut full_url = parsed_endpoint;
        {
            let mut pairs = full_url.query_pairs_mut();
            pairs.append_pair("rpcids", &rpc_ids.join(","));
            if !source_path.is_empty() {
                pairs.append_pair("source-path", source_path);
            }
            if !self.f_sid.is_empty() {
                pairs.append_pair("f.sid", &self.f_sid);
            }
            pairs.append_pair("bl", &self.build_label);
            pairs.append_pair("hl", "en");
            if include_soc_params {
                pairs.append_pair("soc-app", soc_app);
                pairs.append_pair("soc-platform", "1");
                pairs.append_pair("soc-device", "1");
            }
            let rapt = self.rapt_token.trim();
            if !rapt.is_empty() {
                pairs.append_pair("rapt", rapt);
            }
            pairs.append_pair("_reqid", &req_id.to_string());
            pairs.append_pair("rt", "c");
        }

        let form_body = form_urlencoded::Serializer::new(String::new())
            .append_pair("f.req", &f_req_str)
            .append_pair("at", &self.at_token)
            .finish();

        let mut req_builder = self
            .client
            .post(full_url)
            .header("User-Agent", &self.user_agent)
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.5")
            .header(
                "Content-Type",
                "application/x-www-form-urlencoded;charset=utf-8",
            )
            .header("Origin", &effective_origin)
            .header("X-Same-Domain", "1")
            .header("Sec-Fetch-Dest", "empty")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Site", "same-origin")
            .body(form_body);

        if !referer.trim().is_empty() {
            req_builder = req_builder.header("Referer", referer.trim());
        }
        if let Some(ext) = ext_header.map(str::trim).filter(|s| !s.is_empty()) {
            req_builder = req_builder.header("X-Goog-Ext-525002608-Jspb", ext);
        }

        self.last_batch_status.store(0, Ordering::Relaxed);
        let resp = req_builder.send().await.map_err(|e| {
            ProtocolError::Network(format!("调用 Wiz RPC ({}) 网络失败: {e}", rpc_ids.join(",")))
        })?;

        let final_url = resp.url().clone();
        if is_accounts_google_host(final_url.host_str().unwrap_or("")) {
            if is_reauth_url(&final_url) {
                return Err(ProtocolError::ReauthRequired(
                    "调用 Wiz RPC 时触发 Google 安全重验（RAPT）".to_string(),
                ));
            }
            return Err(ProtocolError::Unauthenticated(
                "调用 Wiz RPC 时登录态已失效，被重定向到登录页".to_string(),
            ));
        }

        let status = resp.status();
        self.last_batch_status
            .store(status.as_u16(), Ordering::Relaxed);
        let body = read_body_limited(resp, MAX_BATCH_RESP_BYTES).await?;

        if status.as_u16() == 429 {
            return Err(ProtocolError::RateLimited(format!(
                "调用 Wiz RPC ({}) 触发限流（HTTP 429）",
                rpc_ids.join(",")
            )));
        }
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ProtocolError::Unauthenticated(format!(
                "调用 Wiz RPC ({}) 未授权（HTTP {}），登录态可能已过期",
                rpc_ids.join(","),
                status.as_u16()
            )));
        }
        if !status.is_success() {
            return Err(ProtocolError::Network(format!(
                "调用 Wiz RPC ({}) 返回 HTTP {}",
                rpc_ids.join(","),
                status.as_u16()
            )));
        }

        parse_wiz_batch_execute_resp(&body)
    }
}

/// 反转义页面内嵌 JSON 字符串中的 `\uXXXX` / `\/` 等转义序列
fn unescape_wiz_json_string(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let quoted = format!("\"{s}\"");
    if let Ok(decoded) = serde_json::from_str::<String>(&quoted) {
        return decoded;
    }
    s.replace("\\u003d", "=")
        .replace("\\u0026", "&")
        .replace("\\u003c", "<")
        .replace("\\u003e", ">")
        .replace("\\/", "/")
}

/// 解析 Google `batchexecute` (`rt=c`) 响应体，剥离 `)]}'` 前缀后递归提取全部 `wrb.fr` 帧
pub fn parse_wiz_batch_execute_resp(body: &str) -> Result<HashMap<String, WizBatchFrame>, ProtocolError> {
    let mut s = body.trim();
    if s.is_empty() {
        return Err(ProtocolError::Parse("Wiz batchexecute 返回空响应".to_string()));
    }
    if let Some(rest) = s.strip_prefix(")]}'") {
        if let Some(nl) = rest.find('\n') {
            s = rest[nl + 1..].trim();
        } else {
            s = rest.trim();
        }
    }

    let normalized = s.replace("\r\n", "\n");
    let mut frames: Vec<WizBatchFrame> = Vec::new();
    let mut parsed_any_array = false;

    for raw_line in normalized.split('\n') {
        let line = raw_line.trim();
        if !line.starts_with('[') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if val.is_array() {
                parsed_any_array = true;
                collect_wrb_frames(&val, &mut frames);
            }
        }
    }

    if !parsed_any_array {
        return Err(ProtocolError::Parse(
            "无法解析 Wiz batchexecute 响应（未找到合法 JSON 数组帧）".to_string(),
        ));
    }

    let mut out = HashMap::with_capacity(frames.len());
    for frame in frames {
        out.insert(frame.rpc_id.clone(), frame);
    }
    Ok(out)
}

fn collect_wrb_frames(node: &Value, out: &mut Vec<WizBatchFrame>) {
    let Some(arr) = node.as_array() else {
        return;
    };
    if arr.is_empty() {
        return;
    }
    if arr.first().and_then(|v| v.as_str()) == Some("wrb.fr") && arr.len() >= 3 {
        let rpc_id = arr
            .get(1)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let raw_inner = arr
            .get(2)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let error_detail = arr
            .get(5)
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::to_string(v).ok())
            .unwrap_or_default();

        out.push(WizBatchFrame {
            rpc_id,
            raw_inner,
            error_detail,
        });
        return;
    }
    for child in arr {
        collect_wrb_frames(child, out);
    }
}
