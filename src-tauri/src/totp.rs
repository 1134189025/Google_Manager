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

fn percent_decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn strip_invisible_and_separators(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_whitespace()
                && c != '-'
                && !matches!(
                    c,
                    '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect()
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
    // 兜底：若 URL 中含非法字符导致 Url::parse 失败，直接从 query 中解析 secret 参数并做百分号解码
    if let Some((_, query)) = trimmed.split_once('?') {
        let query = query.split('#').next().unwrap_or(query);
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.trim().eq_ignore_ascii_case("secret") {
                    let decoded = percent_decode_query_value(v.trim());
                    let s = decoded.trim();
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

/// 宽松 RFC 4648 Base32 解码（兼容无填充及 34 位末位非零的 Google 2FA 密钥；仅允许末尾 `=` 填充）
pub fn decode_base32_permissive(cleaned: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(cleaned.len() * 5 / 8 + 1);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut saw_any = false;
    let mut saw_padding = false;

    for ch in cleaned.chars() {
        if ch.is_whitespace()
            || ch == '-'
            || matches!(
                ch,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        {
            continue;
        }
        if ch == '=' {
            if !saw_any {
                return Err("2FA 密钥包含无效 Base32 字符: '='".to_string());
            }
            saw_padding = true;
            continue;
        }
        if saw_padding {
            return Err("2FA 密钥包含非法中间填充字符 '='".to_string());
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

fn normalize_secret_and_decode(raw: &str) -> Result<(String, Vec<u8>), String> {
    let extracted = extract_secret_checked(raw)?;
    let compact = strip_invisible_and_separators(&extracted);
    if compact.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }

    // 先对含 `=` 的原始紧凑串解码，确保中间非法 `=` 不会被静默滤掉
    let bytes = decode_base32_permissive(&compact)?;
    if bytes.len() < 8 {
        return Err("2FA 密钥长度过短（至少需要 8 字节 / 64 位）".to_string());
    }

    let normalized: String = compact
        .trim_end_matches('=')
        .chars()
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if normalized.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }

    Ok((normalized, bytes))
}

/// 规范化并校验 TOTP Base32 密钥（兼容 `otpauth://` URI 与 Google 展示的带空格小写 32 字符格式，
/// 如 `dfbo fymh r2l7 lbbp znno csho ljfs x7xp` -> `DFBOFYMHR2L7LBBPZNNOCSHOLJFSX7XP`）。
/// 返回连续大写 Base32 密钥，若为空、含非法字符、中间含 `=` 或解码不足 8 字节（64 位）则返回 Err。
#[allow(dead_code)]
pub fn normalize_secret(raw: &str) -> Result<String, String> {
    let (normalized, _) = normalize_secret_and_decode(raw)?;
    Ok(normalized)
}

/// 在指定 Unix 秒时间戳下生成 6 位 TOTP 验证码（供时钟偏差补偿重试与单步验证共用）
#[allow(dead_code)]
pub fn generate_totp_at(secret: &str, unix_secs: u64) -> Result<TotpResult, String> {
    let (_, secret_bytes) = normalize_secret_and_decode(secret)?;
    let totp = TOTP::new_unchecked(Algorithm::SHA1, 6, 1, 30, secret_bytes);
    let code = totp.generate(unix_secs);
    let remaining = 30 - (unix_secs % 30) as u32;
    Ok(TotpResult { code, remaining })
}

/// 共享 TOTP 生成逻辑（供 commands 和自动化引擎共用）
pub fn generate_totp(secret: &str) -> Result<TotpResult, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("系统时间异常: {}", e))?
        .as_secs();
    generate_totp_at(secret, now)
}
