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

    match crate::browser_probe::verify_list_accounts_payload(&body, target_email) {
        Ok(matched) => Ok(ProtocolSessionVerifyResult {
            ok: true,
            status: "valid".to_string(),
            verified_email: Some(matched),
            message: None,
            checked_at,
        }),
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
