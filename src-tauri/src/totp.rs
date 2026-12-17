use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use totp_rs::{Algorithm, TOTP};

pub struct TotpResult {
    pub code: String,
    pub remaining: u32,
}

static TOTP_REPLAY_GUARD: OnceLock<Mutex<HashMap<[u8; 32], u64>>> = OnceLock::new();

fn totp_replay_guard() -> &'static Mutex<HashMap<[u8; 32], u64>> {
    TOTP_REPLAY_GUARD.get_or_init(|| Mutex::new(HashMap::new()))
}

fn email_replay_key(email: &str) -> Option<[u8; 32]> {
    let lower = email.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let normalized = if let Some((local, domain)) = lower.split_once('@') {
        if domain == "gmail.com" || domain == "googlemail.com" {
            let clean_local: String = local.chars().filter(|&c| c != '.').collect();
            format!("{}@gmail.com", clean_local)
        } else {
            lower
        }
    } else {
        lower
    };
    let mut hasher = Sha256::new();
    hasher.update(b"email:");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Some(key)
}

fn secret_replay_key(secret: Option<&str>) -> Option<[u8; 32]> {
    let raw = secret?;
    let normalized = normalize_secret(raw).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(b"secret:");
    hasher.update(normalized.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    Some(key)
}

/// 返回当前 30 秒 TOTP 周期 `(step = now / 30, remaining = 30 - (now % 30))`
#[allow(dead_code)]
pub fn current_totp_step() -> Result<(u64, u32), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("系统时间异常: {}", e))?
        .as_secs();
    Ok((now / 30, 30 - (now % 30) as u32))
}

/// 进程级账号 + 密钥双索引 TOTP 防重放检查：
/// - 若该账号或该密钥在本 30 秒周期已经提交过 TOTP（无论旧密钥还是新密钥），返回需要等待进入下一周期的秒数与原因；
/// - 若当前周期剩余秒数 `<= min_remaining_secs`，也返回等待秒数与原因；
/// - 否则返回 `Ok(None)` 表示当前周期可安全提交。
#[allow(dead_code)]
pub fn totp_wait_secs_for_account(
    email: &str,
    secret: Option<&str>,
    min_remaining_secs: u32,
) -> Result<Option<(u64, String)>, String> {
    let (step, remaining) = current_totp_step()?;
    let e_key = email_replay_key(email);
    let s_key = secret_replay_key(secret);

    let last_used = {
        let map = totp_replay_guard()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let email_used = e_key.and_then(|k| map.get(&k).copied());
        let secret_used = s_key.and_then(|k| map.get(&k).copied());
        match (email_used, secret_used) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    };

    if let Some(used) = last_used.filter(|&used| step <= used) {
        let wait_secs = (used - step)
            .saturating_mul(30)
            .saturating_add(remaining as u64)
            .saturating_add(1)
            .min(61);
        return Ok(Some((
            wait_secs,
            "同周期已使用过 2FA，等待进入下一 30 秒周期".to_string(),
        )));
    }

    if remaining <= min_remaining_secs {
        let wait_secs = (remaining as u64).saturating_add(1).min(31);
        return Ok(Some((
            wait_secs,
            "当前 2FA 周期临近过期，等待下一 30 秒周期".to_string(),
        )));
    }

    Ok(None)
}

/// 记录某账号与密钥在 `used_step` 周期已向 Google 提交过 TOTP（单调递增写入并清理 10 分钟以上旧条目）
#[allow(dead_code)]
pub fn mark_totp_step_used(email: &str, secret: Option<&str>, used_step: u64) {
    let e_key = email_replay_key(email);
    let s_key = secret_replay_key(secret);
    if e_key.is_none() && s_key.is_none() {
        return;
    }

    let mut map = totp_replay_guard()
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if let Some(k) = e_key {
        map.entry(k)
            .and_modify(|prev| {
                if used_step > *prev {
                    *prev = used_step;
                }
            })
            .or_insert(used_step);
    }
    if let Some(k) = s_key {
        map.entry(k)
            .and_modify(|prev| {
                if used_step > *prev {
                    *prev = used_step;
                }
            })
            .or_insert(used_step);
    }

    // 清理 10 分钟（20 个 30 秒周期）以前的老旧条目，防止长时间运行内存增长
    let prune_before = used_step.saturating_sub(20);
    map.retain(|_, v| *v >= prune_before);
}

/// 一次采样系统时间并返回 `(TotpResult, step = now / 30)`，消除生成验证码与记录 `used_step` 之间的翻窗竞态
#[allow(dead_code)]
pub fn generate_totp_for_current_step(secret: &str) -> Result<(TotpResult, u64), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("系统时间异常: {}", e))?
        .as_secs();
    let res = generate_totp_at(secret, now)?;
    Ok((res, now / 30))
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
