//! Google Colab 剩余计算单元（CCU）OAuth 配置与直连接口解析
//!
//! - 对齐官方 `googlecolab/colab-vscode`：`GET https://colab.pa.googleapis.com/v1/user-info`
//! - 兼容回退 `GET https://colab.research.google.com/tun/m/ccu-info`（需 `X-Colab-Tunnel: Google` 并剥离 XSSI 前缀 `)]}'\n`）

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::ai_quota::{
    get_provider_with_override, parse_gemini_oauth_json, refresh_oauth_tokens, GeminiOAuthOverride,
    StoredOAuthTokens,
};
use crate::database;

pub const SETTING_COLAB_CLIENT_ID: &str = "oauth.colab.client_id";
pub const SETTING_COLAB_CLIENT_SECRET: &str = "oauth.colab.client_secret";

pub const COLAB_USER_INFO_URL: &str = "https://colab.pa.googleapis.com/v1/user-info";
pub const COLAB_CCU_INFO_URL: &str = "https://colab.research.google.com/tun/m/ccu-info";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ColabOAuthConfigView {
    pub configured: bool,
    pub source: String,
    pub client_id_hint: Option<String>,
    pub has_client_secret: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct ColabOAuthConfigInput {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub raw_json: Option<String>,
    #[serde(default)]
    pub clear: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct ColabProbeResult {
    pub compute_units: Option<f64>,
    pub consumption_rate: Option<f64>,
    pub subscription_tier: Option<String>,
    pub source: String,
    pub checked_at: String,
}

fn mask_id(id: &str) -> String {
    let chars: Vec<char> = id.trim().chars().collect();
    if chars.len() <= 12 {
        return id.trim().to_string();
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars[chars.len() - 6..].iter().collect();
    format!("{}…{}", head, tail)
}

fn resolve_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn candidate_colab_extension_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(home) = dirs::home_dir() {
        for dir_name in [".vscode", ".vscode-insiders", ".cursor", ".antigravity"] {
            roots.push(home.join(dir_name).join("extensions"));
        }
    }
    roots
}

fn extract_google_client_id_from_text(text: &str) -> Option<String> {
    // 匹配 Google Desktop OAuth Client ID：`<数字>-<字母数字短横线>.apps.googleusercontent.com`
    let suffix = ".apps.googleusercontent.com";
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(suffix) {
        let end_idx = search_from + rel + suffix.len();
        let prefix = &text[..search_from + rel];
        let start_idx = prefix
            .char_indices()
            .rev()
            .find(|&(_, c)| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let candidate = &text[start_idx..end_idx];
        if candidate.len() > suffix.len() + 12
            && candidate
                .split('-')
                .next()
                .is_some_and(|digits| digits.len() >= 8 && digits.chars().all(|c| c.is_ascii_digit()))
        {
            return Some(candidate.to_string());
        }
        search_from = end_idx;
    }
    None
}

fn extract_google_client_secret_from_text(text: &str) -> Option<String> {
    let prefix = "GOCSPX-";
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(prefix) {
        let idx = search_from + rel;
        let rest = &text[idx..];
        let len = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let candidate = &rest[..len];
        if candidate.len() >= 20 && candidate.len() <= 64 {
            return Some(candidate.to_string());
        }
        search_from = idx + len.max(prefix.len());
    }
    None
}

fn scan_colab_extension_dir(ext_dir: &Path) -> Option<GeminiOAuthOverride> {
    let candidate_files = [
        ext_dir.join("dist").join("extension.js"),
        ext_dir.join("out").join("extension.js"),
        ext_dir.join("out").join("auth").join("oauth2.js"),
        ext_dir.join("package.json"),
    ];
    for file in candidate_files {
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        if let Some(client_id) = extract_google_client_id_from_text(&content) {
            let client_secret = extract_google_client_secret_from_text(&content);
            return Some(GeminiOAuthOverride {
                client_id,
                client_secret,
            });
        }
    }
    None
}

fn discover_local_colab_extension_oauth() -> Option<GeminiOAuthOverride> {
    for root in candidate_colab_extension_roots() {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut dirs_found: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|name| name.to_ascii_lowercase().starts_with("google.colab-"))
            })
            .collect();
        dirs_found.sort();
        dirs_found.reverse(); // 优先最新版本
        for dir in dirs_found {
            if let Some(found) = scan_colab_extension_dir(&dir) {
                return Some(found);
            }
        }
    }
    None
}

pub fn load_colab_oauth_override(conn: &Connection) -> Option<GeminiOAuthOverride> {
    let client_id = database::get_setting(conn, SETTING_COLAB_CLIENT_ID)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let client_secret = database::get_setting(conn, SETTING_COLAB_CLIENT_SECRET)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(GeminiOAuthOverride {
        client_id,
        client_secret,
    })
}

pub fn resolve_colab_credentials(
    db_override: Option<&GeminiOAuthOverride>,
) -> Option<(String, Option<String>, &'static str)> {
    if let Some(ov) = db_override {
        let id = ov.client_id.trim();
        if !id.is_empty() {
            return Some((
                id.to_string(),
                ov.client_secret
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                "本地设置",
            ));
        }
    }
    if let Some(env_id) = resolve_env("GOOGLE_MANAGER_COLAB_CLIENT_ID") {
        let env_secret = resolve_env("GOOGLE_MANAGER_COLAB_CLIENT_SECRET");
        return Some((env_id, env_secret, "环境变量"));
    }
    if let Some(built_id) = option_env!("GOOGLE_MANAGER_COLAB_CLIENT_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let built_secret = option_env!("GOOGLE_MANAGER_COLAB_CLIENT_SECRET")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some((built_id.to_string(), built_secret, "内置构建配置"));
    }
    if let Some(ext) = discover_local_colab_extension_oauth() {
        return Some((ext.client_id, ext.client_secret, "本机 Colab 扩展"));
    }
    None
}

pub fn get_colab_oauth_config(conn: &Connection) -> ColabOAuthConfigView {
    let db_override = load_colab_oauth_override(conn);
    if let Some((cid, csec, source)) = resolve_colab_credentials(db_override.as_ref()) {
        ColabOAuthConfigView {
            configured: true,
            source: source.to_string(),
            client_id_hint: Some(mask_id(&cid)),
            has_client_secret: csec.is_some(),
        }
    } else {
        ColabOAuthConfigView {
            configured: false,
            source: "未配置".to_string(),
            client_id_hint: None,
            has_client_secret: false,
        }
    }
}

pub fn save_colab_oauth_config(
    conn: &Connection,
    input: &ColabOAuthConfigInput,
) -> Result<ColabOAuthConfigView, String> {
    if input.clear == Some(true) {
        database::set_setting(conn, SETTING_COLAB_CLIENT_ID, None)?;
        database::set_setting(conn, SETTING_COLAB_CLIENT_SECRET, None)?;
        return Ok(get_colab_oauth_config(conn));
    }

    let (client_id, client_secret) = if let Some(raw) = input
        .raw_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parse_gemini_oauth_json(raw)?
    } else {
        let id = input
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "请填写 Colab OAuth Client ID 或粘贴 Google OAuth JSON".to_string())?
            .to_string();
        let sec = input
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (id, sec)
    };

    let prev_client_id = database::get_setting(conn, SETTING_COLAB_CLIENT_ID)?;
    let used_raw_json = input
        .raw_json
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let client_id_changed = prev_client_id.as_deref() != Some(client_id.as_str());

    database::set_setting(conn, SETTING_COLAB_CLIENT_ID, Some(&client_id))?;
    if let Some(ref sec) = client_secret {
        database::set_setting(conn, SETTING_COLAB_CLIENT_SECRET, Some(sec))?;
    } else if used_raw_json || client_id_changed || input.client_secret.is_some() {
        database::set_setting(conn, SETTING_COLAB_CLIENT_SECRET, None)?;
    }

    Ok(get_colab_oauth_config(conn))
}

/// 剥离 Google 内部接口返回的 XSSI 防护前缀（兼容 `)]}'\n` 与 `)]}',\n`）
pub fn strip_xssi_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if let Some(rest) = trimmed.strip_prefix(")]}'") {
        let rest = rest.strip_prefix(',').unwrap_or(rest);
        rest.trim_start_matches(|c| matches!(c, '\r' | '\n' | ' ' | '\t' | '\u{feff}'))
    } else {
        trimmed
    }
}

fn parse_f64_field(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        return n.is_finite().then_some(n);
    }
    if let Some(s) = v.as_str() {
        let n = s.trim().parse::<f64>().ok()?;
        return n.is_finite().then_some(n);
    }
    None
}

fn round_cu_2dp(n: f64) -> Option<f64> {
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let scaled = n * 100.0;
    if !scaled.is_finite() {
        return None;
    }
    let rounded = scaled.round() / 100.0;
    if !rounded.is_finite() {
        return None;
    }
    Some(if rounded == 0.0 { 0.0 } else { rounded })
}

fn parse_optional_non_neg_cu_field(
    val: Option<&serde_json::Value>,
    field_label: &str,
) -> Result<Option<f64>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let Some(n) = parse_f64_field(Some(v)) else {
        return Err(format!("Colab 响应中的{}字段无效", field_label));
    };
    if n < 0.0 {
        return Err(format!("Colab 响应中的{}不能为负数", field_label));
    }
    let Some(rounded) = round_cu_2dp(n) else {
        return Err(format!("Colab 响应中的{}超出有效范围", field_label));
    };
    Ok(Some(rounded))
}

fn parse_jspb_non_neg_f64(val: &serde_json::Value, field: &str) -> Result<Option<f64>, String> {
    if val.is_null() {
        return Ok(None);
    }
    let Some(n) = parse_f64_field(Some(val)) else {
        return Err(format!("Colab JSPB 响应字段类型无效（{}）", field));
    };
    if n < 0.0 {
        return Err(format!("Colab JSPB 响应包含非法负数（{}）", field));
    }
    let Some(rounded) = round_cu_2dp(n) else {
        return Err(format!("Colab JSPB 响应数值超出有效范围（{}）", field));
    };
    Ok(Some(rounded))
}

fn validate_jspb_assignments_count(val: &serde_json::Value) -> Result<(), String> {
    let valid = if val.is_null() {
        true
    } else if val.as_u64().is_some() {
        true
    } else if let Some(n) = val.as_i64() {
        n >= 0
    } else if let Some(n) = val.as_f64() {
        n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0
    } else if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        !trimmed.is_empty()
            && trimmed.bytes().all(|b| b.is_ascii_digit())
            && trimmed.parse::<u64>().is_ok()
    } else {
        false
    };
    if valid {
        Ok(())
    } else {
        Err("Colab JSPB 响应字段类型无效（assignmentsCount）".to_string())
    }
}

fn validate_jspb_string_list(val: &serde_json::Value, field: &str) -> Result<bool, String> {
    if val.is_null() {
        return Ok(false);
    }
    let Some(items) = val.as_array() else {
        return Err(format!("Colab JSPB 响应字段类型无效（{}）", field));
    };
    if !items.iter().all(|el| {
        el.as_str().is_some_and(|s| {
            !s.is_empty()
                && s.len() <= 24
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && s.bytes().any(|b| b.is_ascii_alphabetic())
                && s.bytes().any(|b| b.is_ascii_digit())
        })
    }) {
        return Err(format!("Colab JSPB 响应字段类型无效（{}）", field));
    }
    Ok(!items.is_empty())
}

fn normalize_colab_tier(val: Option<&serde_json::Value>) -> Option<String> {
    let v = val?;
    if v.is_number() {
        let code: u64 = if let Some(n) = v.as_u64() {
            if n > 100 {
                return None;
            }
            n
        } else if let Some(n) = v.as_i64() {
            if !(0..=100).contains(&n) {
                return None;
            }
            n as u64
        } else if let Some(n) = v.as_f64() {
            if !n.is_finite() || n < 0.0 || n.fract() != 0.0 || n > 100.0 {
                return None;
            }
            n as u64
        } else {
            return None;
        };
        return Some(match code {
            0 => "FREE".to_string(),
            1 => "PRO".to_string(),
            2 => "PRO_PLUS".to_string(),
            other => format!("TIER_{}", other),
        });
    }
    let raw = v.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let upper = raw.to_ascii_uppercase();
    Some(match upper.as_str() {
        "SUBSCRIPTION_TIER_NONE" | "SUBSCRIPTION_TIER_FREE" | "NONE" | "FREE" => "FREE".to_string(),
        "SUBSCRIPTION_TIER_PRO" | "PRO" => "PRO".to_string(),
        "SUBSCRIPTION_TIER_PRO_PLUS" | "PRO_PLUS" => "PRO_PLUS".to_string(),
        _ => raw.to_string(),
    })
}

/// 解析 Colab `/tun/m/ccu-info?authuser=0` 浏览器导航返回的 JSPB 位置数组：
/// `[currentBalance, consumptionRateHourly, assignmentsCount, eligibleGpus, ineligibleGpus, ..., eligibleTpus, ineligibleTpus]`
fn parse_colab_jspb_array(
    arr: &[serde_json::Value],
    source: &str,
    checked_at: &str,
) -> Result<ColabProbeResult, String> {
    if arr.len() < 4 || arr.len() > 16 {
        return Err("Colab JSPB 响应数组格式无效".to_string());
    }

    let compute_units = parse_jspb_non_neg_f64(&arr[0], "currentBalance")?;
    let consumption_rate = parse_jspb_non_neg_f64(&arr[1], "consumptionRateHourly")?;
    validate_jspb_assignments_count(&arr[2])?;

    let mut has_non_empty_accelerator = validate_jspb_string_list(&arr[3], "eligibleGpus")?;
    if let Some(val) = arr.get(4) {
        has_non_empty_accelerator |= validate_jspb_string_list(val, "ineligibleGpus")?;
    }
    if arr.get(5).is_some_and(|val| val.is_object()) {
        return Err("Colab JSPB 响应字段类型无效（slot5）".to_string());
    }
    if let Some(val) = arr.get(6) {
        has_non_empty_accelerator |= validate_jspb_string_list(val, "eligibleTpus")?;
    }
    if let Some(val) = arr.get(7) {
        has_non_empty_accelerator |= validate_jspb_string_list(val, "ineligibleTpus")?;
    }
    if arr.iter().skip(8).any(|v| v.is_object()) {
        return Err("Colab JSPB 响应包含非法尾部对象字段".to_string());
    }

    let has_disabled_accel_anchor = compute_units.is_some()
        && consumption_rate.is_some()
        && !arr[2].is_null()
        && arr[3].is_array()
        && arr.get(4).is_some_and(|v| v.is_array());

    if !has_non_empty_accelerator && !has_disabled_accel_anchor {
        return Err("Colab JSPB 响应缺少有效的加速卡列表特征".to_string());
    }

    Ok(ColabProbeResult {
        compute_units: compute_units.or(Some(0.0)),
        consumption_rate,
        subscription_tier: None,
        source: source.to_string(),
        checked_at: checked_at.to_string(),
    })
}

/// 解析 Colab `v1/user-info` 与 `/tun/m/ccu-info` 响应 JSON（支持 JSON 对象与 JSPB 位置数组）
pub fn parse_colab_user_info(
    val: &serde_json::Value,
    source: &str,
    checked_at: &str,
) -> Result<ColabProbeResult, String> {
    if let Some(arr) = val.as_array() {
        return parse_colab_jspb_array(arr, source, checked_at);
    }
    if !val.is_object() {
        return Err("Colab 响应格式无效（非 JSON 对象或 JSPB 数组）".to_string());
    }

    let balance_val = val
        .get("paidComputeUnitsBalance")
        .filter(|v| !v.is_null())
        .or_else(|| val.get("currentBalance").filter(|v| !v.is_null()))
        .or_else(|| val.get("computeUnitsBalance").filter(|v| !v.is_null()));
    let compute_units = parse_optional_non_neg_cu_field(balance_val, "计算单元")?;

    let rate_val = val
        .get("consumptionRateHourly")
        .filter(|v| !v.is_null())
        .or_else(|| {
            val.get("freeCcuQuotaInfo")
                .and_then(|q| q.as_object())
                .and_then(|q| q.get("consumptionRateHourly"))
                .filter(|v| !v.is_null())
        });
    let consumption_rate = parse_optional_non_neg_cu_field(rate_val, "消耗速率")?;

    let subscription_tier = normalize_colab_tier(val.get("subscriptionTier"))
        .or_else(|| normalize_colab_tier(val.get("subscription_tier")));

    let has_valid_free_quota = val.get("freeCcuQuotaInfo").is_some_and(|v| v.is_object());
    let has_valid_accel = val
        .get("eligibleAccelerators")
        .is_some_and(|v| v.is_array());
    let has_valid_gpus = val
        .get("eligibleGpus")
        .is_some_and(|v| v.as_array().is_some_and(|a| a.iter().all(|e| e.is_string())))
        || val
            .get("ineligibleGpus")
            .is_some_and(|v| v.as_array().is_some_and(|a| a.iter().all(|e| e.is_string())));

    if !(compute_units.is_some()
        || subscription_tier.is_some()
        || consumption_rate.is_some()
        || has_valid_free_quota
        || has_valid_accel
        || has_valid_gpus)
    {
        return Err("Colab 接口未返回可识别的计算单元或订阅字段".to_string());
    }

    // 免费号有时不返回 paidComputeUnitsBalance / currentBalance，但明确返回了订阅、配额或加速卡字段，按 0.0 归一
    let final_cu = compute_units.or(Some(0.0));

    Ok(ColabProbeResult {
        compute_units: final_cu,
        consumption_rate,
        subscription_tier,
        source: source.to_string(),
        checked_at: checked_at.to_string(),
    })
}

pub fn parse_colab_response_text(
    raw_text: &str,
    source: &str,
    checked_at: &str,
) -> Result<ColabProbeResult, String> {
    let cleaned = strip_xssi_prefix(raw_text);
    let val: serde_json::Value = serde_json::from_str(cleaned)
        .map_err(|_| "Colab 响应不是有效的 JSON（可能未登录或会话已失效）".to_string())?;
    parse_colab_user_info(&val, source, checked_at)
}

async fn request_colab_endpoint(
    client: &reqwest::Client,
    url: &str,
    access_token: &str,
    with_tunnel_header: bool,
) -> Result<(u16, String), String> {
    let mut req = client
        .get(url)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json");
    if with_tunnel_header {
        req = req.header("X-Colab-Tunnel", "Google");
    }
    let resp = req
        .send()
        .await
        .map_err(|_| "无法连接 Google Colab 接口，请检查网络或代理".to_string())?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

/// 通过 Colab OAuth 令牌纯后台静默查询剩余计算单元（支持强制刷新令牌）
pub async fn fetch_colab_usage_oauth_with_options(
    tokens: StoredOAuthTokens,
    colab_override: Option<&GeminiOAuthOverride>,
    force_refresh: bool,
) -> (StoredOAuthTokens, Result<ColabProbeResult, String>) {
    let checked_at = Utc::now().to_rfc3339();
    let p = match get_provider_with_override("colab", colab_override) {
        Ok(p) => p,
        Err(e) => return (tokens, Err(e)),
    };
    let client = match reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => return (tokens, Err(e.to_string())),
    };

    let mut current = tokens;
    let has_refresh_token = current
        .refresh_token
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let needs_refresh = force_refresh
        || DateTime::parse_from_rfc3339(&current.token_expires_at)
            .map(|dt| dt.with_timezone(&Utc) < Utc::now() + chrono::Duration::seconds(60))
            .unwrap_or(true);

    let mut did_refresh = false;
    if needs_refresh && has_refresh_token {
        did_refresh = true;
        match refresh_oauth_tokens(&client, "colab", &p, &current).await {
            Ok(updated) => current = updated,
            Err(e) => return (current, Err(e)),
        }
    }

    // 1. 优先官方新接口 v1/user-info，遇 401 且本次尚未刷新过令牌时刷新一次后重试
    let mut last_err = String::new();
    for attempt in 0..2 {
        match request_colab_endpoint(&client, COLAB_USER_INFO_URL, &current.access_token, false).await
        {
            Ok((200..=299, body)) => {
                return (
                    current,
                    parse_colab_response_text(&body, "colab_oauth", &checked_at),
                );
            }
            Ok((401, _)) if attempt == 0 && !did_refresh && has_refresh_token => {
                did_refresh = true;
                match refresh_oauth_tokens(&client, "colab", &p, &current).await {
                    Ok(updated) => {
                        current = updated;
                        continue;
                    }
                    Err(e) => return (current, Err(e)),
                }
            }
            Ok((401, _)) => {
                return (
                    current,
                    Err("Colab OAuth 凭据已失效（HTTP 401），请重新授权".to_string()),
                );
            }
            Ok((403, _)) => {
                last_err = "Colab 拒绝了本次请求（HTTP 403，可能缺少 colaboratory 权限）".to_string();
                break;
            }
            Ok((code, _)) => {
                last_err = format!("Colab user-info 返回 HTTP {}", code);
                break;
            }
            Err(e) => {
                return (current, Err(e));
            }
        }
    }

    // 2. 兼容回退 `/tun/m/ccu-info`（遇 401 且此前尚未刷新过令牌时刷新一次后重试）
    for attempt in 0..2 {
        match request_colab_endpoint(&client, COLAB_CCU_INFO_URL, &current.access_token, true).await
        {
            Ok((200..=299, body)) => {
                return (
                    current,
                    parse_colab_response_text(&body, "colab_oauth", &checked_at),
                );
            }
            Ok((401, _)) if attempt == 0 && !did_refresh && has_refresh_token => {
                did_refresh = true;
                match refresh_oauth_tokens(&client, "colab", &p, &current).await {
                    Ok(updated) => {
                        current = updated;
                        continue;
                    }
                    Err(e) => return (current, Err(e)),
                }
            }
            Ok((401, _)) => {
                return (
                    current,
                    Err("Colab OAuth 凭据已失效（HTTP 401），请重新授权".to_string()),
                );
            }
            Ok((code, _)) => {
                return (
                    current,
                    Err(if last_err.is_empty() {
                        format!("Colab ccu-info 返回 HTTP {}", code)
                    } else {
                        format!("{}；回退 ccu-info 返回 HTTP {}", last_err, code)
                    }),
                );
            }
            Err(e) => return (current, Err(e)),
        }
    }

    (
        current,
        Err("Colab OAuth 凭据已失效（HTTP 401），请重新授权".to_string()),
    )
}

/// 通过 Colab OAuth 令牌纯后台静默查询剩余计算单元
#[allow(dead_code)]
pub async fn fetch_colab_usage_oauth(
    tokens: StoredOAuthTokens,
    colab_override: Option<&GeminiOAuthOverride>,
) -> (StoredOAuthTokens, Result<ColabProbeResult, String>) {
    fetch_colab_usage_oauth_with_options(tokens, colab_override, false).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_xssi_prefix_and_parse_both_colab_schemas() {
        let checked = "2026-12-11T16:00:00Z";
        let raw_ccu = ")]}'\n{\"currentBalance\": 87.456, \"consumptionRateHourly\": 1.95, \"subscriptionTier\": \"SUBSCRIPTION_TIER_PRO\"}";
        let res = parse_colab_response_text(raw_ccu, "browser_probe", checked).unwrap();
        assert_eq!(res.compute_units, Some(87.46));
        assert_eq!(res.consumption_rate, Some(1.95));
        assert_eq!(res.subscription_tier.as_deref(), Some("PRO"));
        assert_eq!(res.source, "browser_probe");

        let raw_v1 = r#"{"paidComputeUnitsBalance": 120.5, "subscriptionTier": 2, "eligibleAccelerators": []}"#;
        let res2 = parse_colab_response_text(raw_v1, "colab_oauth", checked).unwrap();
        assert_eq!(res2.compute_units, Some(120.5));
        assert_eq!(res2.subscription_tier.as_deref(), Some("PRO_PLUS"));

        let raw_free = r#"{"subscriptionTier": "SUBSCRIPTION_TIER_NONE", "freeCcuQuotaInfo": {"consumptionRateHourly": 0}}"#;
        let res3 = parse_colab_response_text(raw_free, "colab_oauth", checked).unwrap();
        assert_eq!(res3.compute_units, Some(0.0));
        assert_eq!(res3.subscription_tier.as_deref(), Some("FREE"));
    }

    #[test]
    fn test_extract_google_client_id_and_secret() {
        let sample = r#"const CLIENT_ID = "123456789012-abcDEF123456.apps.googleusercontent.com"; const S = "GOCSPX-abcdef1234567890XYZ_";"#;
        assert_eq!(
            extract_google_client_id_from_text(sample).as_deref(),
            Some("123456789012-abcDEF123456.apps.googleusercontent.com")
        );
        assert_eq!(
            extract_google_client_secret_from_text(sample).as_deref(),
            Some("GOCSPX-abcdef1234567890XYZ_")
        );

        // 文本前面存在校验/脱敏用的短前缀 "GOCSPX-" 时，应跳过并继续提取后续真实 secret
        let with_prefix_check = r#"const REDACT = "GOCSPX-"; const SHORT = "GOCSPX-abc"; const REAL = "GOCSPX-realSecretToken1234567890";"#;
        assert_eq!(
            extract_google_client_secret_from_text(with_prefix_check).as_deref(),
            Some("GOCSPX-realSecretToken1234567890")
        );
    }

    #[test]
    fn test_extract_google_client_id_utf8_multibyte_boundary() {
        let with_zh_quotes = "配置：“123456789012-abcDEF123456.apps.googleusercontent.com”";
        assert_eq!(
            extract_google_client_id_from_text(with_zh_quotes).as_deref(),
            Some("123456789012-abcDEF123456.apps.googleusercontent.com")
        );
        let with_zh_colon = "中文注释：987654321098-xyz_12345678.apps.googleusercontent.com 结束";
        assert_eq!(
            extract_google_client_id_from_text(with_zh_colon).as_deref(),
            Some("987654321098-xyz_12345678.apps.googleusercontent.com")
        );
    }

    #[test]
    fn test_save_colab_oauth_config_clears_stale_secret_on_switch_and_raw_json() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = crate::database::init_database_at_for_test(
            &tmp.path().join("data.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();

        let v1 = save_colab_oauth_config(
            &conn,
            &ColabOAuthConfigInput {
                client_id: Some("11111111-first.apps.googleusercontent.com".to_string()),
                client_secret: Some("GOCSPX-old-secret-12345678".to_string()),
                raw_json: None,
                clear: None,
            },
        )
        .unwrap();
        assert!(v1.has_client_secret);

        // 切换为无 secret 的新 client_id（client_secret = None）时必须清除旧 secret
        let v2 = save_colab_oauth_config(
            &conn,
            &ColabOAuthConfigInput {
                client_id: Some("22222222-public.apps.googleusercontent.com".to_string()),
                client_secret: None,
                raw_json: None,
                clear: None,
            },
        )
        .unwrap();
        assert!(!v2.has_client_secret);

        // 先写入 secret，再粘贴不含 secret 的 raw_json 也必须清除旧 secret
        let _ = save_colab_oauth_config(
            &conn,
            &ColabOAuthConfigInput {
                client_id: Some("22222222-public.apps.googleusercontent.com".to_string()),
                client_secret: Some("GOCSPX-temp-secret-12345678".to_string()),
                raw_json: None,
                clear: None,
            },
        )
        .unwrap();
        let v3 = save_colab_oauth_config(
            &conn,
            &ColabOAuthConfigInput {
                client_id: None,
                client_secret: None,
                raw_json: Some(r#"{"installed":{"client_id":"22222222-public.apps.googleusercontent.com"}}"#.to_string()),
                clear: None,
            },
        )
        .unwrap();
        assert!(!v3.has_client_secret);
    }
}
