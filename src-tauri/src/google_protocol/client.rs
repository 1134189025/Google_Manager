use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use sha1::{Digest, Sha1};
use url::Url;

use super::cookies::GoogleCookieJar;
use super::{ProtocolError, ProtocolRuntimeConfig, DEFAULT_DESKTOP_UA};

/// 代理连通性测试目标地址（Google 204 轻量端点）
const PROXY_TEST_URL: &str = "https://www.google.com/generate_204";

/// 标准化并校验代理地址：
/// - trim 后为空返回 `Ok(None)`
/// - 缺少 `://` 默认补 `http://`
/// - 仅允许 `http` / `https` / `socks5` / `socks5h`，且 host 非空、无控制字符/换行
pub fn normalize_proxy_url(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("代理地址包含非法控制字符或换行符".to_string());
    }

    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = Url::parse(&with_scheme).map_err(|e| format!("代理地址格式无效: {e}"))?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
        return Err(format!(
            "不支持的代理协议 \"{scheme}\"（仅支持 http / https / socks5 / socks5h）"
        ));
    }
    if parsed.host_str().map(str::trim).unwrap_or("").is_empty() {
        return Err("代理地址缺少主机名或端口".to_string());
    }

    Ok(Some(with_scheme))
}

/// 构造挂载了 GoogleCookieJar、超时、重定向策略与可选代理的 reqwest::Client
pub fn build_protocol_client(
    jar: Arc<GoogleCookieJar>,
    config: &ProtocolRuntimeConfig,
) -> Result<reqwest::Client, ProtocolError> {
    let timeout_secs = config.effective_timeout_secs();
    let user_agent = config.effective_user_agent();

    let mut builder = reqwest::Client::builder()
        .cookie_provider(jar)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(user_agent);

    if let Some(raw_proxy) = config.proxy_url.as_deref() {
        let normalized = normalize_proxy_url(raw_proxy)
            .map_err(|e| ProtocolError::Network(format!("代理配置无效: {e}")))?;
        if let Some(proxy_url) = normalized {
            let proxy = reqwest::Proxy::all(&proxy_url)
                .map_err(|e| ProtocolError::Network(format!("初始化代理失败: {e}")))?;
            builder = builder.proxy(proxy);
        }
    }

    builder
        .build()
        .map_err(|e| ProtocolError::Network(format!("构建协议 HTTP 客户端失败: {e}")))
}

/// 测试代理（或直连）访问 `https://www.google.com/generate_204` 的连通性，返回 `(http_status, elapsed_ms)`
pub async fn test_proxy_connectivity(
    proxy_url: Option<&str>,
    timeout_secs: u64,
) -> Result<(u16, u64), String> {
    let clamped = timeout_secs.clamp(5, 60);
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10.min(clamped)))
        .timeout(Duration::from_secs(clamped))
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent(DEFAULT_DESKTOP_UA);

    if let Some(raw_proxy) = proxy_url {
        if let Some(normalized) = normalize_proxy_url(raw_proxy)? {
            let proxy =
                reqwest::Proxy::all(&normalized).map_err(|e| format!("代理初始化失败: {e}"))?;
            builder = builder.proxy(proxy);
        }
    }

    let client = builder
        .build()
        .map_err(|e| format!("创建测试客户端失败: {e}"))?;

    let started = Instant::now();
    let resp = client
        .get(PROXY_TEST_URL)
        .send()
        .await
        .map_err(|e| format!("连通性测试请求失败: {e}"))?;

    let status = resp.status().as_u16();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    Ok((status, elapsed_ms))
}

/// 判断主机名是否为 Google 登录域（`accounts.google.com` 及各国别域名 `accounts.google.<cc>` / `.co.<cc>` / `.com.<cc>`）
pub fn is_accounts_google_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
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

/// 判断跳转后的 URL 是否属于 Google 安全重验（RAPT / challenge / interactive login）
pub fn is_reauth_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    if !is_accounts_google_host(host) {
        return false;
    }
    let path_lower = url.path().to_ascii_lowercase();
    let full_lower = url.as_str().to_ascii_lowercase();
    path_lower.contains("challenge")
        || path_lower.contains("reauth")
        || path_lower.contains("interactivelogin")
        || path_lower.contains("confirmidentifier")
        || full_lower.contains("rart=")
}

/// 流式读取 HTTP 响应体并严格限制最大字节数（防超大响应 OOM），非 UTF-8 字节通过 lossy 转换安全处理
pub async fn read_body_limited(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, ProtocolError> {
    let cap = resp
        .content_length()
        .map(|len| (len as usize).min(max_bytes))
        .unwrap_or_else(|| max_bytes.min(64 * 1024));
    let mut buf = Vec::with_capacity(cap);

    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ProtocolError::Network(format!("读取响应体失败: {e}")))?
    {
        if buf.len() >= max_bytes {
            break;
        }
        let remaining = max_bytes - buf.len();
        if chunk.len() <= remaining {
            buf.extend_from_slice(&chunk);
        } else {
            buf.extend_from_slice(&chunk[..remaining]);
            break;
        }
    }

    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// 构造 Google 客户端 `Authorization: SAPISIDHASH ...` 请求头（算法与 `xieyi/flow_colab.go:159-192` 一致）
///
/// 依次尝试 `SAPISID` → `SAPISIDHASH`、`__Secure-1PAPISID` → `SAPISID1PHASH`、`__Secure-3PAPISID` → `SAPISID3PHASH`，
/// 单项格式为 `<SCHEME> <unix_sec>_<hex(SHA1("{unix_sec} {cookie_val} {origin}"))>`。
pub fn build_sapisid_auth_header(jar: &GoogleCookieJar, origin: &str) -> Option<String> {
    let origin_trimmed = origin.trim().trim_end_matches('/');
    if origin_trimmed.is_empty() {
        return None;
    }
    let host = Url::parse(origin_trimmed)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "google.com".to_string());

    let sapisid = jar.get_cookie_value(&["SAPISID"], &host);
    let sapisid_1p = jar.get_cookie_value(&["__Secure-1PAPISID"], &host);
    let sapisid_3p = jar.get_cookie_value(&["__Secure-3PAPISID"], &host);

    let now_sec = Utc::now().timestamp();
    let mut parts = Vec::with_capacity(3);

    for (scheme, secret) in [
        ("SAPISIDHASH", sapisid),
        ("SAPISID1PHASH", sapisid_1p),
        ("SAPISID3PHASH", sapisid_3p),
    ] {
        let Some(val) = secret else {
            continue;
        };
        if val.is_empty() {
            continue;
        }
        let raw = format!("{now_sec} {val} {origin_trimmed}");
        let digest = Sha1::digest(raw.as_bytes());
        let hex_str = bytes_to_lower_hex(&digest);
        parts.push(format!("{scheme} {now_sec}_{hex_str}"));
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
