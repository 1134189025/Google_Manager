use std::time::{SystemTime, UNIX_EPOCH};
use totp_rs::{Algorithm, TOTP};

pub struct TotpResult {
    pub code: String,
    pub remaining: u32,
}

fn is_otpauth_uri(trimmed: &str) -> bool {
    trimmed
        .as_bytes()
        .get(..10)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"otpauth://"))
}

fn extract_otpauth_secret(trimmed: &str) -> Option<String> {
    if let Ok(parsed) = url::Url::parse(trimmed) {
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("secret") {
                let s = v.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    // 兜底：若 URL 中含非法字符导致 Url::parse 失败，直接从 query 中解析 secret 参数
    if let Some((_, query)) = trimmed.split_once('?') {
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.trim().eq_ignore_ascii_case("secret") {
                    let s = v.trim();
                    if !s.is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

fn extract_secret_checked(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if is_otpauth_uri(trimmed) {
        extract_otpauth_secret(trimmed)
            .ok_or_else(|| "otpauth 链接缺少有效的 secret 参数".to_string())
    } else {
        Ok(trimmed.to_string())
    }
}

/// 从 `otpauth://...&secret=XXXX` 提取 `secret` 参数（大小写不敏感）；非 `otpauth://` 原样 trim 返回
#[allow(dead_code)]
pub fn extract_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    if is_otpauth_uri(trimmed) {
        if let Some(secret) = extract_otpauth_secret(trimmed) {
            return secret;
        }
    }
    trimmed.to_string()
}

/// 宽松 RFC 4648 Base32 解码（兼容无填充及 34 位末位非零的 Google 2FA 密钥）
pub fn decode_base32_permissive(cleaned: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(cleaned.len() * 5 / 8 + 1);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut saw_any = false;

    for ch in cleaned.chars() {
        if ch.is_whitespace() || ch == '-' || ch == '=' {
            continue;
        }
        let val: u32 = match ch.to_ascii_uppercase() {
            c @ 'A'..='Z' => (c as u32) - ('A' as u32),
            c @ '2'..='7' => (c as u32) - ('2' as u32) + 26,
            other => {
                return Err(format!("2FA 密钥包含无效 Base32 字符: '{}'", other));
            }
        };
        saw_any = true;
        buffer = (buffer << 5) | val;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }

    if !saw_any || out.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }
    Ok(out)
}

/// 规范化并校验 TOTP Base32 密钥（兼容 `otpauth://` URI 与 Google 展示的带空格小写 32 字符格式，
/// 如 `dfbo fymh r2l7 lbbp znno csho ljfs x7xp` -> `DFBOFYMHR2L7LBBPZNNOCSHOLJFSX7XP`）。
/// 返回连续大写 Base32 密钥，若为空、含非法字符或解码不足 8 字节（64 位）则返回 Err。
#[allow(dead_code)]
pub fn normalize_secret(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if is_otpauth_uri(trimmed) && extract_otpauth_secret(trimmed).is_none() {
        return Err("otpauth 链接缺少有效的 secret 参数".to_string());
    }
    let extracted = extract_secret(raw);
    let normalized: String = extracted
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '=')
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if normalized.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }

    let bytes = decode_base32_permissive(&normalized)?;
    if bytes.len() < 8 {
        return Err("2FA 密钥长度过短（至少需要 8 字节 / 64 位）".to_string());
    }

    let _ = generate_totp(&normalized)?;
    Ok(normalized)
}

/// 共享 TOTP 生成逻辑（供 commands 和自动化引擎共用）
pub fn generate_totp(secret: &str) -> Result<TotpResult, String> {
    let extracted = extract_secret_checked(secret)?;
    let secret_clean: String = extracted
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-' && *c != '=')
        .map(|c| c.to_ascii_uppercase())
        .collect();

    if secret_clean.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }

    let secret_bytes = decode_base32_permissive(&secret_clean)?;

    if secret_bytes.len() < 8 {
        return Err("2FA 密钥长度过短（至少需要 8 字节 / 64 位）".to_string());
    }

    let totp = TOTP::new_unchecked(Algorithm::SHA1, 6, 1, 30, secret_bytes);

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("系统时间异常: {}", e))?
        .as_secs();
    let code = totp.generate(now);
    let remaining = 30 - (now % 30) as u32;

    Ok(TotpResult { code, remaining })
}
