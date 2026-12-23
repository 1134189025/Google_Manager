use std::sync::Arc;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::client::{build_protocol_client, read_body_limited};
use super::cookies::{has_valid_google_auth_cookies, GoogleCookieJar};
use super::{ProtocolError, ProtocolRuntimeConfig};

const LIST_ACCOUNTS_URL: &str =
    "https://accounts.google.com/ListAccounts?gpsia=1&source=ogb&mo=1&origin=https://accounts.google.com";
const MAX_LIST_ACCOUNTS_BYTES: usize = 1024 * 1024;

/// Google 协议会话校验结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolSessionVerifyResult {
    pub ok: bool,
    /// 状态值：`"valid" | "expired" | "mismatch" | "error"`
    pub status: String,
    pub verified_email: Option<String>,
    pub message: Option<String>,
    pub checked_at: String,
}

/// 通过 `accounts.google.com/ListAccounts` 校验给定 `GoogleCookieJar` 的登录态是否有效且与 `target_email` 匹配
pub async fn verify_google_session(
    jar: Arc<GoogleCookieJar>,
    target_email: &str,
    config: &ProtocolRuntimeConfig,
) -> Result<ProtocolSessionVerifyResult, ProtocolError> {
    let checked_at = Utc::now().to_rfc3339();
    let snapshot = jar.snapshot();
    if !has_valid_google_auth_cookies(&snapshot) {
        return Err(ProtocolError::NoCookies(
            "缺少有效的 Google 登录关键 Cookie（SID / HSID / SSID / SAPISID 等）".to_string(),
        ));
    }

    let client = build_protocol_client(jar, config)?;
    let resp = client
        .post(LIST_ACCOUNTS_URL)
        .header("User-Agent", config.effective_user_agent())
        .header("Origin", "https://accounts.google.com")
        .header("Referer", "https://accounts.google.com/")
        .header("Accept", "*/*")
        .header("X-Same-Domain", "1")
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded;charset=utf-8",
        )
        .body("")
        .send()
        .await
        .map_err(|e| ProtocolError::Network(format!("请求 Google 会话核验接口失败: {e}")))?;

    let status = resp.status();
    let body = read_body_limited(resp, MAX_LIST_ACCOUNTS_BYTES).await?;

    if status.as_u16() == 429 {
        return Err(ProtocolError::RateLimited(
            "Google 会话核验接口触发限流（HTTP 429），请稍后重试".to_string(),
        ));
    }
    if status.as_u16() == 401 || status.as_u16() == 403 {
        return Err(ProtocolError::Unauthenticated(format!(
            "Google 会话核验未授权（HTTP {}），登录态已失效",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(ProtocolError::Network(format!(
            "Google 会话核验接口返回 HTTP {}",
            status.as_u16()
        )));
    }

    let first_active_email = extract_first_active_list_account_email(&body);

    match crate::browser_probe::verify_list_accounts_payload(&body, target_email) {
        Ok(matched) => {
            if let Some(primary_email) = first_active_email {
                let target_canonical =
                    crate::browser_probe::canonicalize_google_email(target_email);
                let primary_canonical =
                    crate::browser_probe::canonicalize_google_email(&primary_email);
                if primary_canonical != target_canonical {
                    return Err(ProtocolError::AccountMismatch(format!(
                        "当前 Cookie 会话同时登录了多个 Google 账号，默认主账号并非 {}，为防串号已拒绝纯协议操作",
                        target_email
                    )));
                }
            }
            Ok(ProtocolSessionVerifyResult {
                ok: true,
                status: "valid".to_string(),
                verified_email: Some(matched),
                message: None,
                checked_at,
            })
        }
        Err(err) => {
            if let Some(detail) = err.strip_prefix("BROWSER_ACCOUNT_MISMATCH:") {
                Err(ProtocolError::AccountMismatch(detail.trim().to_string()))
            } else if err.contains("BROWSER_ACCOUNT_MISMATCH:") {
                Err(ProtocolError::AccountMismatch(err))
            } else if let Some(detail) = err.strip_prefix("BROWSER_NOT_LOGGED_IN:") {
                Err(ProtocolError::Unauthenticated(detail.trim().to_string()))
            } else if err.contains("BROWSER_NOT_LOGGED_IN:") {
                Err(ProtocolError::Unauthenticated(err))
            } else {
                Err(ProtocolError::Parse(err))
            }
        }
    }
}

fn parse_gaia_flag_local(val: Option<&serde_json::Value>) -> Option<bool> {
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

/// 从 `ListAccounts` JSON 载荷中提取索引最小的活跃账号邮箱（即默认主账号 `authuser=0` 槽位）
fn extract_first_active_list_account_email(raw_text: &str) -> Option<String> {
    let cleaned = crate::colab_probe::strip_xssi_prefix(raw_text);
    let parsed: serde_json::Value = serde_json::from_str(cleaned).ok()?;
    let accounts = parsed.as_array()?.get(1)?.as_array()?;
    for entry in accounts {
        let Some(row) = entry.as_array() else {
            continue;
        };
        let is_active = parse_gaia_flag_local(row.get(9)) == Some(true)
            && parse_gaia_flag_local(row.get(14)) != Some(true);
        if !is_active {
            continue;
        }
        let email = row
            .get(3)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if !email.is_empty() {
            return Some(email.to_string());
        }
    }
    None
}
