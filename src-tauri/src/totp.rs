use std::time::{SystemTime, UNIX_EPOCH};
use totp_rs::{Algorithm, Secret, TOTP};

pub struct TotpResult {
    pub code: String,
    pub remaining: u32,
}

/// 共享 TOTP 生成逻辑（供 commands 和 http_server 共用）
pub fn generate_totp(secret: &str) -> Result<TotpResult, String> {
    let secret_clean = secret
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect::<String>()
        .trim_end_matches('=')
        .to_uppercase();

    if secret_clean.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }

    let secret_bytes = Secret::Encoded(secret_clean)
        .to_bytes()
        .map_err(|e| format!("2FA 密钥格式无效: {}", e))?;

    if secret_bytes.is_empty() {
        return Err("2FA 密钥不能为空".to_string());
    }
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
