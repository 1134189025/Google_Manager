//! Google Flow (AI Sandbox) 积分纯协议探测
//!
//! 对齐 `xieyi/flow_colab.go`：
//! - 基于 `SAPISID` / `__Secure-1PAPISID` / `__Secure-3PAPISID` 生成 `Authorization: SAPISIDHASH ...`
//! - `GET https://aisandbox-pa.clients6.google.com/v1/credits?key=<api_key>`
//! - 遇到 HTTP 400 / 403 时，自动请求 `https://flow.google.com/?pli=1` 刷新 `"K21R3e":"AIza..."` 前端 Key 并重试一次

use std::sync::{Arc, OnceLock, RwLock};

use chrono::Utc;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, ORIGIN, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};

use super::client::{build_protocol_client, build_sapisid_auth_header, read_body_limited};
use super::cookies::GoogleCookieJar;
use super::{ProtocolError, ProtocolRuntimeConfig, DEFAULT_DESKTOP_UA};

pub const DEFAULT_FLOW_FRONTEND_API_KEY: &str = "AIzaSyDSjGxWlo68HcGt6mbaIq9YbkKhFQnt3sk";
const FLOW_CREDITS_BASE_URL: &str = "https://aisandbox-pa.clients6.google.com/v1/credits";
const FLOW_ORIGIN: &str = "https://flow.google.com";
const FLOW_REFERER: &str = "https://flow.google.com/";
const FLOW_HOME_URL: &str = "https://flow.google.com/?pli=1";

const FLOW_HOME_LIMIT_BYTES: usize = 2 * 1024 * 1024;
const FLOW_CREDITS_LIMIT_BYTES: usize = 512 * 1024;

static CACHED_FLOW_API_KEY: OnceLock<RwLock<String>> = OnceLock::new();

/// Google Flow (AI Sandbox) 积分探测结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowCreditsResult {
    pub state: String, // "ok" | "unauthenticated" | "error"
    pub credits: Option<f64>,
    pub subscription_credits: Option<f64>,
    pub top_up_credits: Option<f64>,
    pub user_paygate_tier: Option<String>,
    pub sku: Option<String>,
    pub service_tier: Option<String>,
    pub refresh_time: Option<String>,
    pub error: Option<String>,
    pub checked_at: String,
}

fn api_key_cache() -> &'static RwLock<String> {
    CACHED_FLOW_API_KEY.get_or_init(|| RwLock::new(DEFAULT_FLOW_FRONTEND_API_KEY.to_string()))
}

fn get_cached_flow_api_key() -> String {
    match api_key_cache().read() {
        Ok(guard) => {
            let trimmed = guard.trim();
            if trimmed.is_empty() {
                DEFAULT_FLOW_FRONTEND_API_KEY.to_string()
            } else {
                trimmed.to_string()
            }
        }
        Err(_) => DEFAULT_FLOW_FRONTEND_API_KEY.to_string(),
    }
}

fn set_cached_flow_api_key(key: &str) {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Ok(mut guard) = api_key_cache().write() {
        *guard = trimmed.to_string();
    }
}

/// 严格按 `"K21R3e"\s*:\s*"(AIza[0-9A-Za-z\-_]{35})"` 规则从 Flow 首页 HTML 提取前端 API Key
fn extract_flow_frontend_api_key(html: &str) -> Option<String> {
    const MARKER: &str = "\"K21R3e\"";
    let mut search_from = 0usize;

    while let Some(rel) = html[search_from..].find(MARKER) {
        let mut cursor = search_from + rel + MARKER.len();
        let bytes = html.as_bytes();

        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b':' {
            search_from = cursor;
            continue;
        }
        cursor += 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'"' {
            search_from = cursor;
            continue;
        }
        cursor += 1;

        let val_start = cursor;
        while cursor < bytes.len() && bytes[cursor] != b'"' {
            cursor += 1;
        }
        if cursor >= bytes.len() {
            break;
        }

        let candidate = &html[val_start..cursor];
        if is_valid_google_api_key(candidate) {
            return Some(candidate.to_string());
        }
        search_from = cursor + 1;
    }

    None
}

/// 校验是否符合 `AIza[0-9A-Za-z\-_]{35}`（总长度 39 字节）
fn is_valid_google_api_key(candidate: &str) -> bool {
    let Some(rest) = candidate.strip_prefix("AIza") else {
        return false;
    };
    rest.len() == 35
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 访问 `https://flow.google.com/?pli=1` 刷新前端 API Key 并写入进程缓存
async fn refresh_flow_frontend_api_key(client: &reqwest::Client, ua: &str) -> Option<String> {
    let resp = client
        .get(FLOW_HOME_URL)
        .header(USER_AGENT, ua)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.5")
        .send()
        .await
        .ok()?;

    if resp.status().as_u16() != 200 {
        return None;
    }

    let body = read_body_limited(resp, FLOW_HOME_LIMIT_BYTES).await.ok()?;
    let key = extract_flow_frontend_api_key(&body)?;
    set_cached_flow_api_key(&key);
    Some(key)
}

fn build_flow_credits_url(api_key: &str) -> Result<String, ProtocolError> {
    let mut parsed = url::Url::parse(FLOW_CREDITS_BASE_URL)
        .map_err(|e| ProtocolError::Protocol(format!("构造 Flow 积分地址失败: {}", e)))?;
    parsed.query_pairs_mut().append_pair("key", api_key);
    Ok(parsed.to_string())
}

async fn fetch_flow_credits_once(
    client: &reqwest::Client,
    ua: &str,
    auth_header: &str,
    api_key: &str,
) -> Result<(u16, String), ProtocolError> {
    let endpoint = build_flow_credits_url(api_key)?;
    let resp = client
        .get(&endpoint)
        .header(USER_AGENT, ua)
        .header(ACCEPT, "application/json")
        .header(ORIGIN, FLOW_ORIGIN)
        .header(REFERER, FLOW_REFERER)
        .header(AUTHORIZATION, auth_header)
        .header("X-Goog-AuthUser", "0")
        .send()
        .await
        .map_err(|e| ProtocolError::Network(format!("请求 Google Flow 积分接口失败: {}", e)))?;

    let status = resp.status().as_u16();
    let body = read_body_limited(resp, FLOW_CREDITS_LIMIT_BYTES).await?;
    Ok((status, body))
}

fn clamp_round_2dp(v: f64) -> f64 {
    if !v.is_finite() || v < 0.0 {
        return 0.0;
    }
    let rounded = (v * 100.0).round() / 100.0;
    if !rounded.is_finite() || rounded <= 0.0 {
        0.0
    } else {
        rounded
    }
}

fn extract_optional_number(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    if v.is_null() {
        return None;
    }
    if let Some(n) = v.as_f64() {
        return Some(clamp_round_2dp(n));
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            if let Ok(n) = trimmed.parse::<f64>() {
                return Some(clamp_round_2dp(n));
            }
        }
    }
    None
}

fn extract_optional_non_empty_str(val: Option<&serde_json::Value>) -> Option<String> {
    val.and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_flow_credits_json(raw: &str, checked_at: &str) -> Result<FlowCreditsResult, ProtocolError> {
    let val: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| ProtocolError::Parse(format!("解析 Flow 积分响应 JSON 失败: {}", e)))?;
    if !val.is_object() {
        return Err(ProtocolError::Parse(
            "Flow 积分响应格式无效（预期为 JSON 对象）".to_string(),
        ));
    }

    let credits_raw = extract_optional_number(val.get("credits"));
    let subscription_credits = extract_optional_number(val.get("subscriptionCredits"));
    let top_up_credits = extract_optional_number(val.get("topUpCredits"));

    let total_credits = match credits_raw {
        Some(c) => clamp_round_2dp(c),
        None => clamp_round_2dp(
            subscription_credits.unwrap_or(0.0) + top_up_credits.unwrap_or(0.0),
        ),
    };

    Ok(FlowCreditsResult {
        state: "ok".to_string(),
        credits: Some(total_credits),
        subscription_credits,
        top_up_credits,
        user_paygate_tier: extract_optional_non_empty_str(val.get("userPaygateTier")),
        sku: extract_optional_non_empty_str(val.get("sku")),
        service_tier: extract_optional_non_empty_str(val.get("serviceTier")),
        refresh_time: extract_optional_non_empty_str(val.get("refreshTime")),
        error: None,
        checked_at: checked_at.to_string(),
    })
}

fn excerpt_body(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    let mut out = String::new();
    for (idx, ch) in trimmed.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}

/// 纯协议探测 Google Flow 积分余额与付费档位
pub async fn probe_flow_credits(
    jar: Arc<GoogleCookieJar>,
    config: &ProtocolRuntimeConfig,
) -> Result<FlowCreditsResult, ProtocolError> {
    let auth_header = build_sapisid_auth_header(&jar, FLOW_ORIGIN).ok_or_else(|| {
        ProtocolError::Unauthenticated("缺少 Google SAPISID 登录 Cookie".to_string())
    })?;
    if auth_header.trim().is_empty() {
        return Err(ProtocolError::Unauthenticated(
            "缺少 Google SAPISID 登录 Cookie".to_string(),
        ));
    }

    let client = build_protocol_client(jar, config)?;
    let ua = if config.user_agent.trim().is_empty() {
        DEFAULT_DESKTOP_UA
    } else {
        config.user_agent.trim()
    };

    let api_key = get_cached_flow_api_key();
    let (mut status, mut body) =
        fetch_flow_credits_once(&client, ua, &auth_header, &api_key).await?;

    // 若返回 400/403，尝试从 flow.google.com 刷新最新前端 API Key 后重试一次
    if status == 400 || status == 403 {
        if let Some(fresh_key) = refresh_flow_frontend_api_key(&client, ua).await {
            if fresh_key != api_key {
                let (retry_status, retry_body) =
                    fetch_flow_credits_once(&client, ua, &auth_header, &fresh_key).await?;
                status = retry_status;
                body = retry_body;
            }
        }
    }

    if status == 401 {
        return Err(ProtocolError::Unauthenticated(
            "Google 网页登录态已过期，Flow 接口返回 HTTP 401".to_string(),
        ));
    }

    if status == 200 {
        let checked_at = Utc::now().to_rfc3339();
        return parse_flow_credits_json(&body, &checked_at);
    }

    let excerpt = excerpt_body(&body, 180);
    Err(ProtocolError::HttpStatus {
        status,
        message: if excerpt.is_empty() {
            format!("Flow 积分接口返回 HTTP {}", status)
        } else {
            format!("Flow 积分接口返回 HTTP {}: {}", status, excerpt)
        },
    })
}
