//! Google Colab 剩余计算单元（CCU）纯协议探测
//!
//! 复用账号 CookieJar 直接请求 `https://colab.research.google.com/tun/m/ccu-info`，
//! 携带 `X-Colab-Tunnel: Google` 与完整浏览器请求头，并复接 `crate::colab_probe::parse_colab_response_text`
//! 兼容对象 JSON 与 JSPB 位置数组两种响应格式。

use std::sync::Arc;

use chrono::Utc;
use reqwest::header::{ACCEPT, REFERER, USER_AGENT};

use super::client::{build_protocol_client, is_accounts_google_host, read_body_limited};
use super::cookies::GoogleCookieJar;
use super::{ProtocolError, ProtocolRuntimeConfig, DEFAULT_DESKTOP_UA};
use crate::colab_probe::{parse_colab_response_text, ColabProbeResult};

const COLAB_CCU_BASE_URL: &str = "https://colab.research.google.com/tun/m/ccu-info";
const COLAB_REFERER: &str = "https://colab.research.google.com/";
const COLAB_RESPONSE_LIMIT_BYTES: usize = 512 * 1024;

/// 构造带 `authuser` 参数的 Colab CCU 探测地址
fn build_colab_ccu_url(target_email: Option<&str>) -> Result<String, ProtocolError> {
    let mut parsed = url::Url::parse(COLAB_CCU_BASE_URL)
        .map_err(|e| ProtocolError::Protocol(format!("构造 Colab 探测地址失败: {}", e)))?;
    let authuser = target_email
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0");
    parsed.query_pairs_mut().append_pair("authuser", authuser);
    Ok(parsed.to_string())
}

/// 检查 HTTP 403 响应正文是否明确提示登录或会话失效
fn looks_like_colab_signin_prompt(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("accounts.google.com")
        || lower.contains("servicelogin")
        || lower.contains("sign in")
        || lower.contains("signin")
        || lower.contains("not logged in")
        || lower.contains("unauthenticated")
        || body.contains("登录")
}

/// 纯协议探测 Google Colab 计算单元（CCU）余额与消耗速率
pub async fn probe_colab_ccu(
    jar: Arc<GoogleCookieJar>,
    target_email: Option<&str>,
    config: &ProtocolRuntimeConfig,
) -> Result<ColabProbeResult, ProtocolError> {
    let endpoint = build_colab_ccu_url(target_email)?;
    let client = build_protocol_client(jar, config)?;
    let ua = if config.user_agent.trim().is_empty() {
        DEFAULT_DESKTOP_UA
    } else {
        config.user_agent.trim()
    };

    let resp = client
        .get(&endpoint)
        .header(USER_AGENT, ua)
        .header("X-Colab-Tunnel", "Google")
        .header(ACCEPT, "application/json")
        .header(REFERER, COLAB_REFERER)
        .send()
        .await
        .map_err(|e| ProtocolError::Network(format!("请求 Colab CCU 接口失败: {}", e)))?;

    let final_url = resp.url().clone();
    if is_accounts_google_host(final_url.host_str()) {
        return Err(ProtocolError::Unauthenticated(
            "Google 网页登录态未生效或已过期（Colab 跳转至登录页）".to_string(),
        ));
    }

    let status = resp.status().as_u16();
    let body = read_body_limited(resp, COLAB_RESPONSE_LIMIT_BYTES).await?;

    match status {
        200 => {
            let checked_at = Utc::now().to_rfc3339();
            parse_colab_response_text(&body, "protocol_cookie", &checked_at)
                .map_err(ProtocolError::Parse)
        }
        401 => Err(ProtocolError::Unauthenticated(
            "Colab 未授权或 Google 登录态已失效（HTTP 401）".to_string(),
        )),
        403 => {
            if looks_like_colab_signin_prompt(&body) {
                Err(ProtocolError::Unauthenticated(
                    "Colab 拒绝访问（HTTP 403，会话已失效或需重新登录）".to_string(),
                ))
            } else {
                Err(ProtocolError::Unauthenticated(
                    "Colab 拒绝访问（HTTP 403，可能登录态已失效、账号无 Colab 权限或当前地区/代理受限）"
                        .to_string(),
                ))
            }
        }
        code => Err(ProtocolError::HttpStatus {
            status: code,
            message: format!("Colab CCU 接口返回异常状态码 HTTP {}", code),
        }),
    }
}
