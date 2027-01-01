use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{params, types::ValueRef, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use url::Url;

use crate::assets_db;
use crate::database;
use crate::fx;

pub const SETTING_AGENT_BASE_URL: &str = "agent.base_url";
pub const SETTING_AGENT_API_KEY: &str = "agent.api_key";
pub const SETTING_AGENT_MODEL: &str = "agent.model";
pub const SETTING_AGENT_MAX_TOKENS: &str = "agent.max_tokens";
pub const SETTING_AGENT_CONTEXT_WINDOW: &str = "agent.context_window";
pub const SETTING_AGENT_TEMPERATURE: &str = "agent.temperature";
pub const SETTING_AGENT_AUTO_COMPACT: &str = "agent.auto_compact";
pub const SETTING_AGENT_RESERVE_TOKENS: &str = "agent.reserve_tokens";
pub const SETTING_AGENT_KEEP_RECENT_TOKENS: &str = "agent.keep_recent_tokens";
pub const SETTING_AGENT_MEMORY_ENABLED: &str = "agent.memory_enabled";
pub const SETTING_AGENT_CUSTOM_SYSTEM_PROMPT: &str = "agent.custom_system_prompt";

pub const DEFAULT_MAX_TOKENS: u32 = 16384;
pub const MIN_EXPLICIT_MAX_TOKENS: u32 = 256;
pub const MAX_TOKENS_UPPER: u32 = 1_000_000;
pub const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
pub const MIN_CONTEXT_WINDOW: u32 = 4_096;
pub const MAX_CONTEXT_WINDOW: u32 = 2_000_000;
pub const DEFAULT_TEMPERATURE: f64 = 0.2;
pub const DEFAULT_RESERVE_TOKENS: u32 = 16_384;
pub const DEFAULT_KEEP_RECENT_TOKENS: u32 = 20_000;
pub const MAX_CUSTOM_SYSTEM_PROMPT_CHARS: usize = 4_000;
const MAX_TOOL_STEPS: usize = 10;
const AGENT_HTTP_TIMEOUT_SECS: u64 = 300;
#[allow(dead_code)]
const HISTORY_CONTEXT_LIMIT: usize = 20;

/// 0 表示不显式传 max_tokens（交由服务端/推理模型自动使用默认上限）；否则约束在 256..=1_000_000
pub fn normalize_max_tokens(raw: u32) -> u32 {
    if raw == 0 {
        0
    } else {
        raw.clamp(MIN_EXPLICIT_MAX_TOKENS, MAX_TOKENS_UPPER)
    }
}

pub fn normalize_context_window(raw: u32) -> u32 {
    if raw == 0 {
        DEFAULT_CONTEXT_WINDOW
    } else {
        raw.clamp(MIN_CONTEXT_WINDOW, MAX_CONTEXT_WINDOW)
    }
}

pub fn normalize_temperature(raw: f64) -> f64 {
    if !raw.is_finite() {
        DEFAULT_TEMPERATURE
    } else {
        let clamped = raw.clamp(0.0, 2.0);
        (clamped * 100.0).round() / 100.0
    }
}

pub fn normalize_reserve_tokens(raw: u32) -> u32 {
    if raw == 0 {
        DEFAULT_RESERVE_TOKENS
    } else {
        raw.clamp(1_024, 256_000)
    }
}

pub fn normalize_keep_recent_tokens(raw: u32) -> u32 {
    if raw == 0 {
        DEFAULT_KEEP_RECENT_TOKENS
    } else {
        raw.clamp(1_000, 500_000)
    }
}

fn parse_bool_setting(raw: Option<String>, default: bool) -> bool {
    match raw
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("1") | Some("true") | Some("yes") | Some("on") => true,
        Some("0") | Some("false") | Some("no") | Some("off") => false,
        _ => default,
    }
}

pub struct AgentStreamManager {
    active: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

impl AgentStreamManager {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
        }
    }

    /// 同一时间只允许一轮生成，检查与登记必须在同一次加锁内完成。
    pub fn register(&self, stream_id: &str) -> Result<Arc<AtomicBool>, String> {
        let flag = Arc::new(AtomicBool::new(false));
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.is_empty() {
            return Err("上一轮回答仍在生成，请等待完成或先停止".to_string());
        }
        guard.insert(stream_id.to_string(), flag.clone());
        Ok(flag)
    }

    pub fn remove(&self, stream_id: &str) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(stream_id);
    }

    pub fn cancel(&self, stream_id: Option<&str>) -> bool {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = stream_id {
            if let Some(flag) = guard.get(id) {
                flag.store(true, Ordering::SeqCst);
                return true;
            }
            return false;
        }
        let mut any = false;
        for flag in guard.values() {
            flag.store(true, Ordering::SeqCst);
            any = true;
        }
        any
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSettingsView {
    pub base_url: String,
    pub model: String,
    pub max_tokens: u32,
    pub has_api_key: bool,
    pub api_key_hint: Option<String>,
    pub context_window: u32,
    pub temperature: f64,
    pub auto_compact: bool,
    pub reserve_tokens: u32,
    pub keep_recent_tokens: u32,
    pub memory_enabled: bool,
    pub custom_system_prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSettingsInput {
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: Option<bool>,
    pub model: String,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub auto_compact: Option<bool>,
    #[serde(default)]
    pub reserve_tokens: Option<u32>,
    #[serde(default)]
    pub keep_recent_tokens: Option<u32>,
    #[serde(default)]
    pub memory_enabled: Option<bool>,
    #[serde(default)]
    pub custom_system_prompt: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentConnectionTestResult {
    pub ok: bool,
    pub model: String,
    pub latency_ms: u64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentModelInfo {
    pub id: String,
    pub owned_by: Option<String>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentModelListResult {
    pub models: Vec<AgentModelInfo>,
    pub source_url: String,
    pub fetched_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProposalDiffRow {
    pub field: String,
    pub label: String,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProposal {
    pub id: String,
    pub kind: String, // "create_reminder" | "update_asset"
    pub target_label: String,
    pub reason: String,
    pub status: String, // "pending" | "applied" | "rejected" | "stale"
    pub payload: Value,
    pub diffs: Vec<AgentProposalDiffRow>,
    /// diffs 为展示做过格式化和截断，不能用于写入前比对。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<AgentProposalBaseline>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProposalBaseline {
    pub digest: String,
    /// 改名或删除分组时允许同步的活动账号。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub member_ids: Vec<i64>,
}

impl AgentProposal {
    fn with_baseline(mut self, conn: &Connection) -> Result<Self, String> {
        let baseline = capture_proposal_baseline(conn, &self.kind, &self.payload)?
            .ok_or_else(|| "提案目标已不存在".to_string())?;
        self.baseline = Some(baseline);
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessageItem {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub proposals: Vec<AgentProposal>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct LoadedAgentConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub max_tokens: u32,
    #[allow(dead_code)]
    pub context_window: u32,
    pub temperature: f64,
    pub auto_compact: bool,
    pub reserve_tokens: u32,
    pub keep_recent_tokens: u32,
    pub memory_enabled: bool,
    pub custom_system_prompt: String,
}

pub fn validate_agent_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("AI 接口地址不能为空".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|_| "模型接口地址不是合法的 URL".to_string())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("模型接口地址不能包含用户名或密码凭据".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("模型接口地址不能包含查询参数或片段".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "模型接口地址缺少主机名".to_string())?;
    let is_local = matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => {}
        "http" if is_local => {}
        "http" => {
            return Err("远程模型地址必须使用 HTTPS（仅 localhost / 127.0.0.1 / ::1 允许 HTTP）".to_string());
        }
        _ => {
            return Err("模型接口地址仅支持 HTTPS 或本机 HTTP 协议".to_string());
        }
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

// 保存、测试连接和拉取模型共用同一条规则：仅合法的同源接口可以沿用已存密钥。
pub(crate) fn urls_share_origin(a: &str, b: &str) -> bool {
    fn origin(raw: &str) -> Option<url::Origin> {
        let normalized = validate_agent_base_url(raw).ok()?;
        Some(Url::parse(&normalized).ok()?.origin())
    }
    matches!((origin(a), origin(b)), (Some(left), Some(right)) if left == right)
}

pub fn mask_api_key(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let prefix: String = chars.iter().take(4).collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{}***{}", prefix, suffix)
}

pub fn get_agent_settings(conn: &Connection) -> Result<AgentSettingsView, String> {
    let base_url = database::get_setting(conn, SETTING_AGENT_BASE_URL)?.unwrap_or_default();
    let model = database::get_setting(conn, SETTING_AGENT_MODEL)?.unwrap_or_default();
    let max_tokens = database::get_setting(conn, SETTING_AGENT_MAX_TOKENS)?
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(normalize_max_tokens)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let context_window = database::get_setting(conn, SETTING_AGENT_CONTEXT_WINDOW)?
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(normalize_context_window)
        .unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let temperature = database::get_setting(conn, SETTING_AGENT_TEMPERATURE)?
        .and_then(|s| s.trim().parse::<f64>().ok())
        .map(normalize_temperature)
        .unwrap_or(DEFAULT_TEMPERATURE);
    let auto_compact = parse_bool_setting(
        database::get_setting(conn, SETTING_AGENT_AUTO_COMPACT)?,
        true,
    );
    let reserve_tokens = database::get_setting(conn, SETTING_AGENT_RESERVE_TOKENS)?
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(normalize_reserve_tokens)
        .unwrap_or(DEFAULT_RESERVE_TOKENS);
    let keep_recent_tokens = database::get_setting(conn, SETTING_AGENT_KEEP_RECENT_TOKENS)?
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map(normalize_keep_recent_tokens)
        .unwrap_or(DEFAULT_KEEP_RECENT_TOKENS);
    let memory_enabled = parse_bool_setting(
        database::get_setting(conn, SETTING_AGENT_MEMORY_ENABLED)?,
        true,
    );
    let custom_system_prompt = database::get_setting(conn, SETTING_AGENT_CUSTOM_SYSTEM_PROMPT)?
        .unwrap_or_default();
    let key_raw = database::get_setting(conn, SETTING_AGENT_API_KEY)?
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(AgentSettingsView {
        base_url,
        model,
        max_tokens,
        has_api_key: key_raw.is_some(),
        api_key_hint: key_raw.as_deref().map(mask_api_key),
        context_window,
        temperature,
        auto_compact,
        reserve_tokens,
        keep_recent_tokens,
        memory_enabled,
        custom_system_prompt,
    })
}

pub fn load_agent_config(conn: &Connection) -> Result<LoadedAgentConfig, String> {
    let view = get_agent_settings(conn)?;
    if view.base_url.trim().is_empty() {
        return Err("请先在「系统设置 -> AI 模型配置」填写兼容 OpenAI 的接口地址".to_string());
    }
    let base_url = validate_agent_base_url(&view.base_url)?;
    if view.model.trim().is_empty() {
        return Err("请先在「系统设置 -> AI 模型配置」填写模型名称".to_string());
    }
    let api_key = database::get_setting(conn, SETTING_AGENT_API_KEY)?
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    Ok(LoadedAgentConfig {
        base_url,
        api_key,
        model: view.model,
        max_tokens: view.max_tokens,
        context_window: view.context_window,
        temperature: view.temperature,
        auto_compact: view.auto_compact,
        reserve_tokens: view.reserve_tokens,
        keep_recent_tokens: view.keep_recent_tokens,
        memory_enabled: view.memory_enabled,
        custom_system_prompt: view.custom_system_prompt,
    })
}

pub fn save_agent_settings(
    conn: &Connection,
    input: &AgentSettingsInput,
) -> Result<AgentSettingsView, String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let conn = &*tx;
    let existing = get_agent_settings(conn)?;
    let base_trimmed = input.base_url.trim();
    let clear_key = input.clear_api_key == Some(true);
    let new_key = input.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty());
    if !clear_key && new_key.is_none() && existing.has_api_key
        && !urls_share_origin(&existing.base_url, base_trimmed)
    {
        return Err("接口地址已更换，请填写新 API Key，或勾选清除已存 Key".to_string());
    }
    let base_url = if base_trimmed.is_empty() {
        if !clear_key && new_key.is_some() {
            return Err("请先填写接口地址，再保存 API Key".to_string());
        }
        None
    } else {
        Some(validate_agent_base_url(base_trimmed)?)
    };
    // 截断可能产生尾部空格，按 set_setting 的实际存储规则再次规范化。
    let capped = |text: &str, limit: usize| {
        let value: String = text.trim().chars().take(limit).collect();
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let max_tokens = normalize_max_tokens(input.max_tokens.unwrap_or(existing.max_tokens));
    let mut writes = vec![
        (SETTING_AGENT_BASE_URL, base_url),
        (SETTING_AGENT_MODEL, capped(&input.model, 200)),
        (SETTING_AGENT_MAX_TOKENS, Some(max_tokens.to_string())),
    ];
    if let Some(cw) = input.context_window {
        writes.push((SETTING_AGENT_CONTEXT_WINDOW, Some(normalize_context_window(cw).to_string())));
    }
    if let Some(temp) = input.temperature {
        writes.push((SETTING_AGENT_TEMPERATURE, Some(format!("{:.2}", normalize_temperature(temp)))));
    }
    if let Some(auto) = input.auto_compact {
        writes.push((SETTING_AGENT_AUTO_COMPACT, Some(u8::from(auto).to_string())));
    }
    if let Some(reserve) = input.reserve_tokens {
        writes.push((SETTING_AGENT_RESERVE_TOKENS, Some(normalize_reserve_tokens(reserve).to_string())));
    }
    if let Some(keep) = input.keep_recent_tokens {
        writes.push((SETTING_AGENT_KEEP_RECENT_TOKENS, Some(normalize_keep_recent_tokens(keep).to_string())));
    }
    if let Some(enabled) = input.memory_enabled {
        writes.push((SETTING_AGENT_MEMORY_ENABLED, Some(u8::from(enabled).to_string())));
    }
    if let Some(prompt) = &input.custom_system_prompt {
        writes.push((SETTING_AGENT_CUSTOM_SYSTEM_PROMPT, capped(prompt, MAX_CUSTOM_SYSTEM_PROMPT_CHARS)));
    }
    if clear_key || new_key.is_some() {
        writes.push((SETTING_AGENT_API_KEY, if clear_key { None } else { new_key.map(str::to_owned) }));
    }

    const SAVE_ERROR: &str = "保存 AI 设置失败，原设置未更改";
    for (key, value) in &writes {
        database::set_setting(conn, key, value.as_deref()).map_err(|_| SAVE_ERROR)?;
    }
    // 逐一回读原始存储值，避免被忽略的写入被视图默认值或后续写入掩盖。
    for (key, expected) in writes {
        if database::get_setting(conn, key).map_err(|_| SAVE_ERROR)? != expected {
            return Err(SAVE_ERROR.to_string());
        }
    }
    let saved = get_agent_settings(conn).map_err(|_| SAVE_ERROR)?;
    tx.commit().map_err(|_| SAVE_ERROR)?;
    Ok(saved)
}

fn json_u32(val: Option<&Value>) -> Option<u32> {
    let v = val?;
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok().filter(|&x| x > 0);
    }
    if let Some(f) = v.as_f64() {
        if f.is_finite() && f >= 1.0 && f <= u32::MAX as f64 && f.fract() == 0.0 {
            return Some(f as u32);
        }
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Ok(n) = trimmed.parse::<u32>() {
            return (n > 0).then_some(n);
        }
        if let Ok(f) = trimmed.parse::<f64>() {
            if f.is_finite() && f >= 1.0 && f <= u32::MAX as f64 && f.fract() == 0.0 {
                return Some(f as u32);
            }
        }
    }
    None
}

// 网关可能在错误正文、响应头或请求异常里回显凭据。只传递本地文案和状态码。
async fn send_agent_request(req: reqwest::RequestBuilder) -> Result<reqwest::Response, String> {
    let response = req.send().await.map_err(|err| {
        if err.is_timeout() { "AI 接口请求超时" } else { "AI 接口请求失败，请检查网络和接口配置" }
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let code = status.as_u16();
    let reason = match code {
        300..=399 => "不允许重定向",
        401 => "鉴权失败，请检查 API Key",
        403 => "权限不足",
        404 => "未找到接口或模型",
        408 | 504 => "请求超时",
        429 => "请求受到限制，请稍后重试",
        500..=599 => "服务暂时不可用",
        _ => "请求失败",
    };
    Err(format!("AI 接口{reason}（HTTP {code}）"))
}

fn check_agent_payload(value: &Value) -> Result<(), String> {
    match value.get("error") {
        None | Some(Value::Null | Value::Bool(false)) => Ok(()),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(()),
        _ => Err("AI 接口返回错误，请检查接口配置或稍后重试".to_string()),
    }
}

async fn read_agent_json(response: reqwest::Response) -> Result<Value, String> {
    let text = response.text().await.map_err(|_| "读取 AI 接口响应失败")?;
    let value = serde_json::from_str(&text).map_err(|_| "AI 接口未返回有效的 JSON")?;
    check_agent_payload(&value)?;
    Ok(value)
}

#[cfg(test)]
fn extract_api_error_message(val: &Value) -> Option<String> {
    let err = val.get("error")?;
    if err.is_null() || err == &Value::Bool(false) {
        return None;
    }
    let msg = err
        .as_str()
        .or_else(|| err.get("message").and_then(|v| v.as_str()))
        .or_else(|| err.get("detail").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(240).collect::<String>())
        .unwrap_or_else(|| err.to_string().chars().take(240).collect::<String>());
    Some(msg)
}

pub fn parse_models_response(val: &Value) -> Vec<AgentModelInfo> {
    let items: Option<&Vec<Value>> = val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("models").and_then(|v| v.as_array()))
        .or_else(|| val.as_array());

    let Some(list) = items else {
        return Vec::new();
    };

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<AgentModelInfo> = Vec::new();

    for item in list {
        let raw_id = if let Some(s) = item.as_str() {
            s
        } else if let Some(s) = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
        {
            s
        } else {
            continue;
        };

        let id = raw_id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }

        let owned_by = item
            .get("owned_by")
            .or_else(|| item.get("provider"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let context_window = json_u32(item.get("context_window"))
            .or_else(|| json_u32(item.get("context_length")))
            .or_else(|| json_u32(item.get("max_context_length")))
            .or_else(|| json_u32(item.get("input_token_limit")))
            .or_else(|| json_u32(item.pointer("/top_provider/context_length")));

        let max_output_tokens = json_u32(item.get("max_completion_tokens"))
            .or_else(|| json_u32(item.get("max_output_tokens")))
            .or_else(|| json_u32(item.get("output_token_limit")))
            .or_else(|| json_u32(item.pointer("/top_provider/max_completion_tokens")));

        out.push(AgentModelInfo {
            id: id.to_string(),
            owned_by,
            context_window,
            max_output_tokens,
        });
    }

    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

pub async fn fetch_agent_models(
    base_url: &str,
    api_key: &str,
) -> Result<AgentModelListResult, String> {
    let normalized = validate_agent_base_url(base_url)?;
    let endpoint = format!("{}/models", normalized.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "初始化 AI 接口客户端失败".to_string())?;

    let mut req = client.get(&endpoint).header("Accept", "application/json");
    let key = api_key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }

    let parsed = read_agent_json(send_agent_request(req).await?).await?;
    let models = parse_models_response(&parsed);
    let fetched_count = models.len();
    Ok(AgentModelListResult {
        models,
        source_url: endpoint,
        fetched_count,
    })
}

// ─── 严格允许字段白名单脱敏结构体 ──────────────────────────────────
// 安全边界：任何密码、密钥、2FA secret、SMS 接码 URL、卡号/CVV、OAuth token、SSH 凭据/口令、CF Token
// 都不允许出现在这些结构体中，保证底层结构上无法被序列化发送给模型。

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedGoogleAccount {
    pub id: i64,
    pub email: String,
    pub status: String,
    pub reg_year: Option<String>,
    pub country: Option<String>,
    pub group_name: Option<String>,
    pub groups: Vec<String>,
    pub remark: Option<String>,
    pub has_2fa: bool,
    pub has_sms_url: bool,
    pub antigravity_status: Option<String>,
    pub colab_compute_units: Option<f64>,
    pub deleted: bool,
    pub updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedAccountCategory {
    pub id: i64,
    pub name: String,
    pub color: Option<String>,
    pub sort_order: i64,
    pub account_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedUnregisteredTag {
    pub name: String,
    pub account_count: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedPaymentCard {
    pub id: i64,
    pub name: String,
    pub issuer: Option<String>,
    pub bank_code: Option<String>,
    pub network: Option<String>,
    pub funding: Option<String>,
    pub form_factor: Option<String>,
    pub region: Option<String>,
    pub region_group: String,
    pub last4: Option<String>,
    pub expiry_month: Option<String>,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub tags: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedQuotaWindow {
    pub label: String,
    pub used_pct: Option<f64>,
    pub remaining_pct: Option<f64>,
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedAiSubscription {
    pub id: i64,
    pub name: String,
    pub provider: String,
    pub plan: Option<String>,
    pub account_email: Option<String>,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub renews_at: Option<String>,
    pub oauth_connected: bool,
    pub usage_summary: Vec<SanitizedQuotaWindow>,
    pub tags: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedContainerSummary {
    pub name: String,
    pub image: String,
    pub state: String,
    pub health: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedServer {
    pub id: i64,
    pub name: String,
    pub host: String,
    pub port: i64,
    pub region: Option<String>,
    pub os: Option<String>,
    pub kernel: Option<String>,
    pub collect_enabled: bool,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub status: String,
    pub cpu: Option<f64>,
    pub memory: Option<f64>,
    pub disk: Option<f64>,
    pub loadavg: Option<String>,
    pub uptime: Option<String>,
    pub ports_count: usize,
    pub containers_summary: Vec<SanitizedContainerSummary>,
    pub tags: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedDomain {
    pub id: i64,
    pub name: String,
    pub registrar: Option<String>,
    pub nameservers: Vec<String>,
    pub auto_renew: bool,
    pub billing_amount: Option<f64>,
    pub billing_currency: String,
    pub billing_cycle: String,
    pub expires_at: Option<String>,
    pub cf_linked: bool,
    pub server_id: Option<i64>,
    pub tags: Option<String>,
    pub notes: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SanitizedReminder {
    pub id: i64,
    pub title: String,
    pub note: Option<String>,
    pub due_at: String,
    pub repeat: String,
    pub lead_days: i64,
    pub done: bool,
    pub ref_kind: Option<String>,
    pub ref_id: Option<i64>,
}

fn sanitize_server(srv: &assets_db::ServerItem) -> SanitizedServer {
    let mut ports_count = 0usize;
    let mut containers_summary = Vec::new();
    if let Some(ref raw) = srv.services_json {
        if let Ok(snap) = serde_json::from_str::<crate::ssh_client::ServerServicesSnapshot>(raw) {
            ports_count = snap.ports.len();
            containers_summary = snap
                .containers
                .into_iter()
                .take(20)
                .map(|c| SanitizedContainerSummary {
                    name: c.name,
                    image: c.image,
                    state: c.state,
                    health: c.health,
                })
                .collect();
        }
    }
    SanitizedServer {
        id: srv.id,
        name: srv.name.clone(),
        host: srv.host.clone(),
        port: srv.port,
        region: srv.region.clone(),
        os: srv.os.clone(),
        kernel: srv.kernel.clone(),
        collect_enabled: srv.collect_enabled,
        billing_amount: srv.billing_amount,
        billing_currency: srv.billing_currency.clone(),
        billing_cycle: srv.billing_cycle.clone(),
        expires_at: srv.expires_at.clone(),
        status: srv.status.clone(),
        cpu: srv.cpu,
        memory: srv.memory,
        disk: srv.disk,
        loadavg: srv.loadavg.clone(),
        uptime: srv.uptime.clone(),
        ports_count,
        containers_summary,
        tags: srv.tags.clone(),
        notes: srv.notes.clone(),
    }
}

fn current_usd_cny_rate(conn: &Connection) -> f64 {
    fx::read_cached_rate(conn)
        .map(|r| r.rate)
        .unwrap_or(fx::DEFAULT_USD_CNY_RATE)
}

pub fn execute_get_workspace_summary(conn: &Connection) -> Result<Value, String> {
    let overview = assets_db::get_workspace_overview(conn, assets_db::today_local())?;
    let spend = assets_db::get_renewals_summary(conn, 90, assets_db::today_local())?;
    let rate = current_usd_cny_rate(conn);
    let unified_cny_monthly = ((spend.spend.cny.monthly + spend.spend.usd.monthly * rate) * 100.0).round() / 100.0;
    let unified_cny_yearly = ((spend.spend.cny.yearly + spend.spend.usd.yearly * rate) * 100.0).round() / 100.0;
    Ok(json!({
        "today": assets_db::today_local().format("%Y-%m-%d").to_string(),
        "usd_cny_rate": rate,
        "unified_cny_monthly": unified_cny_monthly,
        "unified_cny_yearly": unified_cny_yearly,
        "overview": overview,
        "upcoming_90d_count": spend.timeline.len(),
        "spend": spend.spend,
    }))
}

pub fn execute_search_assets(
    conn: &Connection,
    query: &str,
    kind: Option<&str>,
) -> Result<Value, String> {
    let kw = query.trim().to_lowercase();
    let kind_filter = kind
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let matches_kw = |fields: &[Option<&str>]| -> bool {
        if kw.is_empty() {
            return true;
        }
        fields
            .iter()
            .flatten()
            .any(|v| v.to_lowercase().contains(&kw))
    };
    let wants = |target: &str| -> bool {
        kind_filter
            .as_deref()
            .map(|f| f == target || f == "all")
            .unwrap_or(true)
    };

    let max_results: usize = if kind_filter.as_deref().is_some_and(|k| k != "all") {
        50
    } else {
        30
    };
    let mut total = 0usize;
    let mut results = Map::new();

    if wants("google") && total < max_results {
        let known_lower = assets_db::load_known_category_names_lower(conn)?;
        let mut stmt = conn
            .prepare(
                "SELECT a.id, a.email, a.status, a.reg_year, a.country, a.group_name, a.remark,
                        COALESCE(NULLIF(TRIM(a.secret), ''), '') != '' AS has_2fa,
                        COALESCE(NULLIF(TRIM(a.sms_url), ''), '') != '' AS has_sms_url,
                        p.antigravity_status,
                        p.colab_compute_units,
                        a.updated_at
                 FROM accounts a
                 LEFT JOIN account_probes p ON p.account_id = a.id
                 WHERE a.deleted_at IS NULL ORDER BY a.id DESC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                let group_name: Option<String> = r.get(5)?;
                let groups = group_name
                    .as_deref()
                    .map(|raw| assets_db::split_group_name_values(raw, &known_lower))
                    .unwrap_or_default();
                Ok(SanitizedGoogleAccount {
                    id: r.get(0)?,
                    email: r.get(1)?,
                    status: r.get::<_, Option<String>>(2)?.unwrap_or_else(|| "inactive".to_string()),
                    reg_year: r.get(3)?,
                    country: r.get(4)?,
                    group_name,
                    groups,
                    remark: r.get(6)?,
                    has_2fa: r.get::<_, i64>(7)? != 0,
                    has_sms_url: r.get::<_, i64>(8)? != 0,
                    antigravity_status: r.get(9)?,
                    colab_compute_units: r.get(10)?,
                    deleted: false,
                    updated_at: r.get(11)?,
                })
            })
            .map_err(|e| e.to_string())?;
        let mut matched = Vec::new();
        for item in rows {
            let item = item.map_err(|e| e.to_string())?;
            if matches_kw(&[
                Some(item.email.as_str()),
                Some(item.status.as_str()),
                item.country.as_deref(),
                item.reg_year.as_deref(),
                item.group_name.as_deref(),
                item.remark.as_deref(),
            ]) {
                matched.push(item);
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("google_accounts".to_string(), json!(matched));
        }
    }

    if wants("card") && total < max_results {
        let cards = assets_db::query_payment_cards(conn)?;
        let mut matched = Vec::new();
        for c in cards {
            if matches_kw(&[
                Some(c.name.as_str()),
                c.issuer.as_deref(),
                c.network.as_deref(),
                c.region.as_deref(),
                c.last4.as_deref(),
                c.tags.as_deref(),
            ]) {
                matched.push(SanitizedPaymentCard {
                    id: c.id,
                    name: c.name,
                    issuer: c.issuer,
                    bank_code: c.bank_code,
                    network: c.network,
                    funding: c.funding,
                    form_factor: c.form_factor,
                    region: c.region,
                    region_group: c.region_group,
                    last4: c.last4,
                    expiry_month: c.expiry_month,
                    billing_amount: c.billing_amount,
                    billing_currency: c.billing_currency,
                    billing_cycle: c.billing_cycle,
                    expires_at: c.expires_at,
                    tags: c.tags,
                });
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("payment_cards".to_string(), json!(matched));
        }
    }

    if wants("ai") && total < max_results {
        let subs = assets_db::query_ai_subscriptions(conn)?;
        let mut matched = Vec::new();
        for s in subs {
            if matches_kw(&[
                Some(s.name.as_str()),
                Some(s.provider.as_str()),
                s.plan.as_deref(),
                s.account_email.as_deref(),
                s.tags.as_deref(),
                s.notes.as_deref(),
            ]) {
                let usage_summary = s
                    .usage
                    .map(|u| {
                        u.windows
                            .into_iter()
                            .map(|w| SanitizedQuotaWindow {
                                label: w.label,
                                used_pct: w.used_percent,
                                remaining_pct: w
                                    .used_percent
                                    .map(|u| (100.0 - u).clamp(0.0, 100.0))
                                    .or(w.remaining),
                                resets_at: w.resets_at,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                matched.push(SanitizedAiSubscription {
                    id: s.id,
                    name: s.name,
                    provider: s.provider,
                    plan: s.plan,
                    account_email: s.account_email,
                    billing_amount: s.billing_amount,
                    billing_currency: s.billing_currency,
                    billing_cycle: s.billing_cycle,
                    renews_at: s.renews_at,
                    oauth_connected: s.oauth_connected,
                    usage_summary,
                    tags: s.tags,
                    notes: s.notes,
                });
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("ai_subscriptions".to_string(), json!(matched));
        }
    }

    if wants("server") && total < max_results {
        let servers = assets_db::query_servers(conn, None)?;
        let mut matched = Vec::new();
        for s in servers {
            if matches_kw(&[
                Some(s.name.as_str()),
                Some(s.host.as_str()),
                s.region.as_deref(),
                s.os.as_deref(),
                s.tags.as_deref(),
                s.notes.as_deref(),
            ]) {
                matched.push(sanitize_server(&s));
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("servers".to_string(), json!(matched));
        }
    }

    if wants("domain") && total < max_results {
        let domains = assets_db::query_domains(conn)?;
        let mut matched = Vec::new();
        for d in domains {
            if matches_kw(&[
                Some(d.name.as_str()),
                d.registrar.as_deref(),
                d.tags.as_deref(),
                d.notes.as_deref(),
            ]) {
                matched.push(SanitizedDomain {
                    id: d.id,
                    name: d.name,
                    registrar: d.registrar,
                    nameservers: d.nameservers,
                    auto_renew: d.auto_renew,
                    billing_amount: d.billing_amount,
                    billing_currency: d.billing_currency,
                    billing_cycle: d.billing_cycle,
                    expires_at: d.expires_at,
                    cf_linked: d.cf_connection_id.is_some(),
                    server_id: d.server_id,
                    tags: d.tags,
                    notes: d.notes,
                });
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("domains".to_string(), json!(matched));
        }
    }

    if wants("reminder") && total < max_results {
        let reminders = assets_db::query_reminders(conn)?;
        let mut matched = Vec::new();
        for r in reminders {
            if matches_kw(&[Some(r.title.as_str()), r.note.as_deref(), Some(r.due_at.as_str())]) {
                matched.push(SanitizedReminder {
                    id: r.id,
                    title: r.title,
                    note: r.note,
                    due_at: r.due_at,
                    repeat: r.repeat,
                    lead_days: r.lead_days,
                    done: r.done,
                    ref_kind: r.ref_kind,
                    ref_id: r.ref_id,
                });
                total += 1;
                if total >= max_results {
                    break;
                }
            }
        }
        if !matched.is_empty() {
            results.insert("reminders".to_string(), json!(matched));
        }
    }

    Ok(json!({
        "total_returned": total,
        "truncated": total >= max_results,
        "results": results,
    }))
}

pub fn execute_list_account_categories(conn: &Connection) -> Result<Value, String> {
    let raw_categories = assets_db::query_account_categories(conn)?;
    let known_lower = assets_db::load_known_category_names_lower(conn)?;

    let mut stmt = conn
        .prepare("SELECT group_name FROM accounts WHERE deleted_at IS NULL")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, Option<String>>(0))
        .map_err(|e| e.to_string())?;

    let mut total_active_accounts = 0usize;
    let mut uncategorized_count = 0usize;
    let mut formal_counts: HashMap<String, usize> = HashMap::new();
    let mut extra_counts: HashMap<String, (String, usize)> = HashMap::new();

    for row in rows {
        let group_name = row.map_err(|e| e.to_string())?;
        total_active_accounts += 1;
        let groups = group_name
            .as_deref()
            .map(|raw| assets_db::split_group_name_values(raw, &known_lower))
            .unwrap_or_default();
        if groups.is_empty() {
            uncategorized_count += 1;
            continue;
        }
        let mut seen_in_account = HashSet::new();
        for g in groups {
            let lower = g.to_lowercase();
            if !seen_in_account.insert(lower.clone()) {
                continue;
            }
            if known_lower.contains(&lower) {
                *formal_counts.entry(lower).or_insert(0) += 1;
            } else {
                let entry = extra_counts.entry(lower).or_insert((g, 0));
                entry.1 += 1;
            }
        }
    }

    let categories: Vec<SanitizedAccountCategory> = raw_categories
        .into_iter()
        .map(|cat| {
            let count = formal_counts
                .get(&cat.name.to_lowercase())
                .copied()
                .unwrap_or(0);
            SanitizedAccountCategory {
                id: cat.id,
                name: cat.name,
                color: cat.color,
                sort_order: cat.sort_order,
                account_count: count,
            }
        })
        .collect();

    let mut unregistered_tags: Vec<SanitizedUnregisteredTag> = extra_counts
        .into_values()
        .map(|(name, account_count)| SanitizedUnregisteredTag {
            name,
            account_count,
        })
        .collect();
    unregistered_tags.sort_by(|a, b| {
        b.account_count
            .cmp(&a.account_count)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(json!({
        "total_active_accounts": total_active_accounts,
        "uncategorized_count": uncategorized_count,
        "categories": categories,
        "unregistered_tags": unregistered_tags,
        "allowed_colors": assets_db::ALLOWED_CATEGORY_COLORS,
    }))
}

pub fn execute_list_google_accounts(conn: &Connection, args: &Value) -> Result<Value, String> {
    let query_kw = match args.get("query") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_lowercase())
            }
        }
        Some(_) => return Err("query 必须是字符串".to_string()),
    };
    let group_filter = match args.get("group") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        Some(_) => return Err("group 必须是字符串".to_string()),
    };
    let status_filter = match args.get("status") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(database::normalize_account_status(t)?)
            }
        }
        Some(_) => return Err("status 必须是字符串".to_string()),
    };
    let country_filter = match args.get("country") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_lowercase())
            }
        }
        Some(_) => return Err("country 必须是字符串".to_string()),
    };
    let deleted_only = match args.get("deleted_only") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("deleted_only 必须是布尔值".to_string()),
    };
    let limit = match args.get("limit") {
        None | Some(Value::Null) => 50,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| "limit 必须是非负整数".to_string())?
            .clamp(1, 200) as usize,
    };
    let offset = match args.get("offset") {
        None | Some(Value::Null) => 0,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "offset 必须是非负整数".to_string())?;
            usize::try_from(n).unwrap_or(usize::MAX)
        }
    };

    let known_lower = assets_db::load_known_category_names_lower(conn)?;
    let sql = if deleted_only {
        "SELECT a.id, a.email, a.status, a.reg_year, a.country, a.group_name, a.remark,
                COALESCE(NULLIF(TRIM(a.secret), ''), '') != '' AS has_2fa,
                COALESCE(NULLIF(TRIM(a.sms_url), ''), '') != '' AS has_sms_url,
                p.antigravity_status,
                p.colab_compute_units,
                a.updated_at
         FROM accounts a
         LEFT JOIN account_probes p ON p.account_id = a.id
         WHERE a.deleted_at IS NOT NULL ORDER BY a.id DESC"
    } else {
        "SELECT a.id, a.email, a.status, a.reg_year, a.country, a.group_name, a.remark,
                COALESCE(NULLIF(TRIM(a.secret), ''), '') != '' AS has_2fa,
                COALESCE(NULLIF(TRIM(a.sms_url), ''), '') != '' AS has_sms_url,
                p.antigravity_status,
                p.colab_compute_units,
                a.updated_at
         FROM accounts a
         LEFT JOIN account_probes p ON p.account_id = a.id
         WHERE a.deleted_at IS NULL ORDER BY a.id DESC"
    };

    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            let group_name: Option<String> = r.get(5)?;
            let groups = group_name
                .as_deref()
                .map(|raw| assets_db::split_group_name_values(raw, &known_lower))
                .unwrap_or_default();
            Ok(SanitizedGoogleAccount {
                id: r.get(0)?,
                email: r.get(1)?,
                status: r.get::<_, Option<String>>(2)?.unwrap_or_else(|| "inactive".to_string()),
                reg_year: r.get(3)?,
                country: r.get(4)?,
                group_name,
                groups,
                remark: r.get(6)?,
                has_2fa: r.get::<_, i64>(7)? != 0,
                has_sms_url: r.get::<_, i64>(8)? != 0,
                antigravity_status: r.get(9)?,
                colab_compute_units: r.get(10)?,
                deleted: deleted_only,
                updated_at: r.get(11)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut matched = Vec::new();
    for row in rows {
        let item = row.map_err(|e| e.to_string())?;
        if let Some(target_status) = status_filter {
            if item.status.to_ascii_lowercase() != target_status {
                continue;
            }
        }
        if let Some(ref c_kw) = country_filter {
            let hit = item
                .country
                .as_deref()
                .map(|c| c.to_lowercase().contains(c_kw))
                .unwrap_or(false);
            if !hit {
                continue;
            }
        }
        if let Some(g_filter) = group_filter {
            if g_filter.eq_ignore_ascii_case("__uncategorized__") || g_filter == "未分类" {
                if !item.groups.is_empty() {
                    continue;
                }
            } else {
                let target_lower = g_filter.to_lowercase();
                if !item.groups.iter().any(|g| g.to_lowercase() == target_lower) {
                    continue;
                }
            }
        }
        if let Some(ref kw) = query_kw {
            let fields = [
                Some(item.email.as_str()),
                Some(item.status.as_str()),
                item.country.as_deref(),
                item.reg_year.as_deref(),
                item.group_name.as_deref(),
                item.remark.as_deref(),
            ];
            if !fields
                .iter()
                .flatten()
                .any(|v| v.to_lowercase().contains(kw))
            {
                continue;
            }
        }
        matched.push(item);
    }

    let total_matched = matched.len();
    let accounts: Vec<SanitizedGoogleAccount> = matched.into_iter().skip(offset).take(limit).collect();
    let returned = accounts.len();
    let has_more = offset.saturating_add(returned) < total_matched;

    Ok(json!({
        "total_matched": total_matched,
        "returned": returned,
        "offset": offset,
        "has_more": has_more,
        "deleted_only": deleted_only,
        "accounts": accounts,
    }))
}

pub fn execute_get_renewals_and_spend(
    conn: &Connection,
    within_days: Option<i64>,
) -> Result<Value, String> {
    let days = within_days.unwrap_or(90).clamp(1, 365);
    let summary = assets_db::get_renewals_summary(conn, days, assets_db::today_local())?;
    let rate = current_usd_cny_rate(conn);
    let unified_cny_monthly = ((summary.spend.cny.monthly + summary.spend.usd.monthly * rate) * 100.0).round() / 100.0;
    let unified_cny_yearly = ((summary.spend.cny.yearly + summary.spend.usd.yearly * rate) * 100.0).round() / 100.0;
    Ok(json!({
        "today": assets_db::today_local().format("%Y-%m-%d").to_string(),
        "within_days": days,
        "usd_cny_rate": rate,
        "unified_cny_monthly": unified_cny_monthly,
        "unified_cny_yearly": unified_cny_yearly,
        "timeline": summary.timeline,
        "spend": summary.spend,
    }))
}

pub fn execute_get_server_status(
    conn: &Connection,
    server_id: Option<i64>,
) -> Result<Value, String> {
    if let Some(id) = server_id {
        let server = assets_db::require_server_by_id(conn, id)?;
        return Ok(json!({ "servers": [sanitize_server(&server)] }));
    }
    let servers: Vec<SanitizedServer> = assets_db::query_servers(conn, None)?
        .iter()
        .map(sanitize_server)
        .collect();
    Ok(json!({ "servers": servers }))
}

// ─── 可确认写提案构造与事务落地 ───────────────────────────────────

const ALLOWED_PATCH_FIELDS: &[&str] = &[
    "billing_amount",
    "billing_currency",
    "billing_cycle",
    "expires_at",
    "renews_at",
    "notes",
    "tags",
    "group_name",
    "status",
    "country",
    "reg_year",
    "remark",
];

fn field_label(field: &str) -> &'static str {
    match field {
        "billing_amount" => "费用金额",
        "billing_currency" => "币种",
        "billing_cycle" => "计费周期",
        "expires_at" => "到期日期",
        "renews_at" => "下次续费日",
        "notes" => "备注",
        "tags" => "标签",
        "group_name" => "分组/标签",
        "status" => "账号等级",
        "country" => "地区/国家",
        "reg_year" => "注册年份",
        "remark" => "账号备注",
        "title" => "提醒标题",
        "due_at" => "提醒日期",
        "repeat" => "重复周期",
        "lead_days" => "提前天数",
        "note" => "提醒备注",
        "name" => "名称",
        "color" => "颜色",
        "sort_order" => "排序",
        _ => "字段",
    }
}

fn format_group_display(raw: Option<&str>, known_lower: &HashSet<String>) -> String {
    match raw {
        Some(s) if !s.trim().is_empty() => {
            let parts = assets_db::split_group_name_values(s, known_lower);
            if parts.is_empty() {
                "未分类".to_string()
            } else {
                parts.join(" / ")
            }
        }
        _ => "未分类".to_string(),
    }
}

fn compute_moved_group_name(
    raw_group: Option<&str>,
    mode: &str,
    target_groups: &[String],
    known_lower: &HashSet<String>,
) -> Option<String> {
    let existing = raw_group
        .map(|raw| assets_db::split_group_name_values(raw, known_lower))
        .unwrap_or_default();

    let next: Vec<String> = match mode {
        "replace" => target_groups.to_vec(),
        "add" => {
            let mut out = existing;
            let mut seen: HashSet<String> = out.iter().map(|g| g.to_lowercase()).collect();
            for g in target_groups {
                if seen.insert(g.to_lowercase()) {
                    out.push(g.clone());
                }
            }
            out
        }
        "remove" => {
            let remove_set: HashSet<String> =
                target_groups.iter().map(|g| g.to_lowercase()).collect();
            existing
                .into_iter()
                .filter(|g| !remove_set.contains(&g.to_lowercase()))
                .collect()
        }
        _ => existing,
    };

    if next.is_empty() {
        None
    } else {
        Some(next.join("\n"))
    }
}

fn count_active_accounts_in_category(
    conn: &Connection,
    category_name: &str,
    known_lower: &HashSet<String>,
) -> Result<usize, String> {
    let target_lower = category_name.to_lowercase();
    let mut stmt = conn
        .prepare("SELECT group_name FROM accounts WHERE deleted_at IS NULL AND group_name IS NOT NULL AND TRIM(group_name) != ''")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut count = 0usize;
    for row in rows {
        let raw = row.map_err(|e| e.to_string())?;
        if assets_db::split_group_name_values(&raw, known_lower)
            .iter()
            .any(|g| g.to_lowercase() == target_lower)
        {
            count += 1;
        }
    }
    Ok(count)
}

fn resolve_google_accounts_by_ids_or_emails(
    conn: &Connection,
    args: &Value,
    deleted_only: bool,
    max_count: usize,
) -> Result<Vec<(i64, String, Option<String>)>, String> {
    let mut requested_ids: Vec<i64> = Vec::new();
    match args.get("account_ids") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for item in arr {
                let id = item
                    .as_i64()
                    .ok_or_else(|| "account_ids 必须为整数数组".to_string())?;
                requested_ids.push(id);
            }
        }
        Some(_) => return Err("account_ids 必须为整数数组".to_string()),
    }
    let mut requested_emails: Vec<String> = Vec::new();
    match args.get("emails") {
        None | Some(Value::Null) => {}
        Some(Value::Array(arr)) => {
            for item in arr {
                let email = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "emails 必须为非空字符串数组".to_string())?;
                requested_emails.push(email.to_string());
            }
        }
        Some(_) => return Err("emails 必须为非空字符串数组".to_string()),
    }
    if requested_ids.is_empty() && requested_emails.is_empty() {
        return Err("请至少提供 account_ids 或 emails 中的一项".to_string());
    }

    let condition = if deleted_only {
        "deleted_at IS NOT NULL"
    } else {
        "deleted_at IS NULL"
    };
    let label_scope = if deleted_only { "回收站" } else { "正常列表" };
    let mut seen_ids = HashSet::new();
    let mut resolved = Vec::new();

    for id in requested_ids {
        let sql = format!(
            "SELECT id, email, group_name FROM accounts WHERE id = ?1 AND {}",
            condition
        );
        let row: Option<(i64, String, Option<String>)> = conn
            .query_row(&sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()
            .map_err(|e| e.to_string())?;
        let Some(rec) = row else {
            return Err(format!("{}中未找到账号 ID：{}", label_scope, id));
        };
        if seen_ids.insert(rec.0) {
            resolved.push(rec);
        }
    }

    if !requested_emails.is_empty() {
        let sql = format!(
            "SELECT id, email, group_name FROM accounts WHERE {} ORDER BY id ASC",
            condition
        );
        let scope_accounts: Vec<(i64, String, Option<String>)> = {
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(|e| e.to_string())?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?
        };

        for email in requested_emails {
            let email_lower = email.to_lowercase();
            let matches: Vec<(i64, String, Option<String>)> = scope_accounts
                .iter()
                .filter(|(_, row_email, _)| row_email.to_lowercase() == email_lower)
                .cloned()
                .collect();
            let rec = match matches.len() {
                0 => return Err(format!("{}中未找到账号邮箱：{}", label_scope, email)),
                1 => matches.into_iter().next().unwrap(),
                _ => {
                    let exact: Vec<(i64, String, Option<String>)> = matches
                        .iter()
                        .filter(|(_, e, _)| e == &email)
                        .cloned()
                        .collect();
                    if exact.len() == 1 {
                        exact.into_iter().next().unwrap()
                    } else {
                        let ids_text = matches
                            .iter()
                            .map(|(id, _, _)| id.to_string())
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(format!(
                            "{}中邮箱「{}」存在多条匹配记录（账号 ID：{}），请改用 account_ids 精确指定",
                            label_scope, email, ids_text
                        ));
                    }
                }
            };
            if seen_ids.insert(rec.0) {
                resolved.push(rec);
            }
        }
    }

    if resolved.len() > max_count {
        return Err(format!("单次提案最多操作 {} 个账号", max_count));
    }
    Ok(resolved)
}

fn validate_optional_category_color(
    val: Option<&Value>,
    default_color: Option<String>,
) -> Result<Option<String>, String> {
    match val {
        None => Ok(default_color),
        Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                assets_db::normalize_category_color(Some(trimmed))
                    .map(Some)
                    .ok_or_else(|| {
                        format!(
                            "不支持的颜色：{}，可选值：{}",
                            trimmed,
                            assets_db::ALLOWED_CATEGORY_COLORS.join(" / ")
                        )
                    })
            }
        }
        Some(_) => Err("color 必须是字符串或 null".to_string()),
    }
}

pub fn build_manage_account_category_proposal(
    conn: &Connection,
    args: &Value,
) -> Result<AgentProposal, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "缺少 action (create / update / delete)".to_string())?;

    let known_lower = assets_db::load_known_category_names_lower(conn)?;

    match action.as_str() {
        "create" => {
            let raw_name = args
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "创建分组必须提供 name".to_string())?;
            let name = assets_db::validate_account_category_name(raw_name)?;
            if assets_db::find_account_category_by_name_ci(conn, &name)?.is_some() {
                return Err(format!("分组「{}」已存在", name));
            }
            let color = validate_optional_category_color(
                args.get("color"),
                Some("blue".to_string()),
            )?
            .unwrap_or_else(|| "blue".to_string());
            let sort_order = match args.get("sort_order") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| "sort_order 必须是整数".to_string())?,
                ),
            };
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议新建账号分组")
                .to_string();

            let mut diffs = vec![
                AgentProposalDiffRow {
                    field: "name".to_string(),
                    label: field_label("name").to_string(),
                    before: Value::Null,
                    after: json!(name),
                },
                AgentProposalDiffRow {
                    field: "color".to_string(),
                    label: field_label("color").to_string(),
                    before: Value::Null,
                    after: json!(color),
                },
            ];
            if let Some(order) = sort_order {
                diffs.push(AgentProposalDiffRow {
                    field: "sort_order".to_string(),
                    label: field_label("sort_order").to_string(),
                    before: Value::Null,
                    after: json!(order),
                });
            }

            Ok(AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "create_account_category".to_string(),
                target_label: format!("新建账号分组：{}", name),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: json!({
                    "name": name,
                    "color": color,
                    "sort_order": sort_order,
                }),
                diffs,
            })
        }
        "update" => {
            let category_id = match args.get("category_id") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| "category_id 必须是整数".to_string())?,
                ),
            };
            let existing = if let Some(cid) = category_id {
                assets_db::get_account_category_by_id(conn, cid)?
            } else if let Some(cname) = args
                .get("current_name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                assets_db::find_account_category_by_name_ci(conn, cname)?
                    .ok_or_else(|| format!("未找到分组「{}」", cname))?
            } else {
                return Err("更新分组必须提供 category_id 或 current_name".to_string());
            };

            let new_name = match args.get("name") {
                None | Some(Value::Null) => existing.name.clone(),
                Some(Value::String(raw)) => {
                    if raw.trim().is_empty() {
                        existing.name.clone()
                    } else {
                        assets_db::validate_account_category_name(raw)?
                    }
                }
                Some(_) => return Err("name 必须是字符串".to_string()),
            };
            if new_name.to_lowercase() != existing.name.to_lowercase() {
                if let Some(conflict) = assets_db::find_account_category_by_name_ci(conn, &new_name)? {
                    if conflict.id != existing.id {
                        return Err(format!("分组「{}」已存在", new_name));
                    }
                }
            }
            let new_color = validate_optional_category_color(
                args.get("color"),
                existing.color.clone(),
            )?;
            let new_sort_order = match args.get("sort_order") {
                None | Some(Value::Null) => existing.sort_order,
                Some(v) => v
                    .as_i64()
                    .ok_or_else(|| "sort_order 必须是整数".to_string())?,
            };

            if new_name == existing.name
                && new_color == existing.color
                && new_sort_order == existing.sort_order
            {
                return Err("分组名称、颜色与排序均未发生变化".to_string());
            }

            let mut diffs = Vec::new();
            let mut payload = Map::new();
            payload.insert("category_id".to_string(), json!(existing.id));

            if new_name != existing.name {
                payload.insert("name".to_string(), json!(new_name));
                diffs.push(AgentProposalDiffRow {
                    field: "name".to_string(),
                    label: field_label("name").to_string(),
                    before: json!(existing.name),
                    after: json!(new_name),
                });
                // 人数由下方采集的同一份成员依据生成，不再单独扫描。
            }
            if new_color != existing.color {
                payload.insert(
                    "color".to_string(),
                    match new_color {
                        Some(ref c) => json!(c),
                        None => Value::Null,
                    },
                );
                diffs.push(AgentProposalDiffRow {
                    field: "color".to_string(),
                    label: field_label("color").to_string(),
                    before: json!(existing.color),
                    after: json!(new_color),
                });
            }
            if new_sort_order != existing.sort_order {
                payload.insert("sort_order".to_string(), json!(new_sort_order));
                diffs.push(AgentProposalDiffRow {
                    field: "sort_order".to_string(),
                    label: field_label("sort_order").to_string(),
                    before: json!(existing.sort_order),
                    after: json!(new_sort_order),
                });
            }

            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议更新账号分组")
                .to_string();

            let mut proposal = AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "update_account_category".to_string(),
                target_label: format!("更新账号分组：{}", existing.name),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: Value::Object(payload),
                diffs,
            }
            .with_baseline(conn)?;
            if new_name != existing.name {
                let count = proposal.baseline.as_ref().map_or(0, |b| b.member_ids.len());
                proposal.diffs.insert(1, rename_scope_diff(&existing.name, &new_name, count));
            }
            Ok(proposal)
        }
        "delete" => {
            let category_id = match args.get("category_id") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| "category_id 必须是整数".to_string())?,
                ),
            };
            let existing = if let Some(cid) = category_id {
                assets_db::get_account_category_by_id(conn, cid)?
            } else if let Some(cname) = args
                .get("current_name")
                .or_else(|| args.get("name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                assets_db::find_account_category_by_name_ci(conn, cname)?
                    .ok_or_else(|| format!("未找到分组「{}」", cname))?
            } else {
                return Err("删除分组必须提供 category_id 或 current_name/name".to_string());
            };

            let affected_count = count_active_accounts_in_category(conn, &existing.name, &known_lower)?;
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议删除账号分组（保留账号本身）")
                .to_string();

            AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "delete_account_category".to_string(),
                target_label: format!("删除账号分组：{}", existing.name),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: json!({
                    "category_id": existing.id,
                    "name": existing.name,
                }),
                diffs: vec![
                    AgentProposalDiffRow {
                        field: "delete_category".to_string(),
                        label: "删除分组".to_string(),
                        before: json!(existing.name),
                        after: Value::Null,
                    },
                    AgentProposalDiffRow {
                        field: "affected_accounts".to_string(),
                        label: "影响账号数".to_string(),
                        before: json!(format!("{} 个", affected_count)),
                        after: json!("移除该分组标签（账号保留）"),
                    },
                ],
            }
            .with_baseline(conn)
        }
        other => Err(format!("不支持的分组操作：{}，仅允许 create / update / delete", other)),
    }
}

fn move_accounts_mode_label(mode: &str) -> &'static str {
    match mode {
        "replace" => "设为",
        "add" => "追加",
        "remove" => "移除",
        _ => "调整",
    }
}

fn format_move_accounts_groups_summary(groups: &[String]) -> String {
    if groups.is_empty() {
        "未分类".to_string()
    } else {
        groups.join(" / ")
    }
}

fn format_move_accounts_target_label(
    account_count: usize,
    mode: &str,
    groups: &[String],
) -> String {
    let mode_label = move_accounts_mode_label(mode);
    let groups_summary = format_move_accounts_groups_summary(groups);
    if account_count == 1 {
        format!("移动 1 个账号分组（{}「{}」）", mode_label, groups_summary)
    } else {
        format!(
            "批量调整 {} 个账号分组（{}「{}」）",
            account_count, mode_label, groups_summary
        )
    }
}

fn build_move_accounts_to_group_proposal_with_pending(
    conn: &Connection,
    args: &Value,
    pending_proposals: &[AgentProposal],
) -> Result<AgentProposal, String> {
    let mode = match args.get("mode") {
        None | Some(Value::Null) => "replace",
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "" | "replace" => "replace",
            "add" => "add",
            "remove" => "remove",
            other => {
                return Err(format!(
                    "不支持的移动模式：{}，仅允许 replace / add / remove",
                    other
                ));
            }
        },
        Some(_) => return Err("mode 必须是字符串 (replace / add / remove)".to_string()),
    };

    let raw_groups = args
        .get("groups")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "提案缺少 groups 字符串数组".to_string())?;

    let formal_by_lower: HashMap<String, String> = assets_db::query_account_categories(conn)?
        .into_iter()
        .map(|c| (c.name.to_lowercase(), c.name))
        .collect();
    let known_lower: HashSet<String> = formal_by_lower.keys().cloned().collect();

    let mut pending_create_lower: HashMap<String, String> = HashMap::new();
    for prop in pending_proposals {
        if prop.kind == "create_account_category" && prop.status == "pending" {
            if let Some(name) = prop.payload.get("name").and_then(|v| v.as_str()) {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    pending_create_lower
                        .entry(trimmed.to_lowercase())
                        .or_insert_with(|| trimmed.to_string());
                }
            }
        }
    }

    let mut target_groups = Vec::new();
    let mut seen_groups = HashSet::new();
    for item in raw_groups {
        let g = item
            .as_str()
            .ok_or_else(|| "groups 必须为字符串数组".to_string())?;
        let valid = assets_db::validate_account_category_name(g)?;
        let lower = valid.to_lowercase();
        let canonical = formal_by_lower
            .get(&lower)
            .or_else(|| pending_create_lower.get(&lower))
            .cloned()
            .unwrap_or(valid);
        if seen_groups.insert(lower) {
            target_groups.push(canonical);
        }
    }
    if mode != "replace" && target_groups.is_empty() {
        return Err(format!("{} 模式必须指定至少一个目标分组", mode));
    }

    let create_missing_categories = match args.get("create_missing_categories") {
        None | Some(Value::Null) => mode != "remove" && !target_groups.is_empty(),
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err("create_missing_categories 必须是布尔值".to_string()),
    };

    if mode != "remove" && !create_missing_categories {
        for g in &target_groups {
            let lower = g.to_lowercase();
            if !formal_by_lower.contains_key(&lower) && !pending_create_lower.contains_key(&lower) {
                return Err(format!(
                    "目标分组「{}」尚未创建，请将 create_missing_categories 设为 true，或先调用 propose_manage_account_category 创建该分组",
                    g
                ));
            }
        }
    }

    let accounts = resolve_google_accounts_by_ids_or_emails(conn, args, false, 200)?;

    let auto_create_categories: Vec<String> = if create_missing_categories && mode != "remove" {
        target_groups
            .iter()
            .filter(|g| {
                let lower = g.to_lowercase();
                !formal_by_lower.contains_key(&lower) && !pending_create_lower.contains_key(&lower)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    let mut known_after_lower = known_lower.clone();
    for g in &target_groups {
        known_after_lower.insert(g.to_lowercase());
    }

    let mut changed_ids = Vec::new();
    let mut changed_rows: Vec<(String, String, String)> = Vec::new();
    for (acc_id, email, current_group) in accounts {
        let before_vec = current_group
            .as_deref()
            .map(|raw| assets_db::split_group_name_values(raw, &known_lower))
            .unwrap_or_default();
        let next_group = compute_moved_group_name(
            current_group.as_deref(),
            mode,
            &target_groups,
            &known_lower,
        );
        let after_vec = next_group
            .as_deref()
            .map(|raw| assets_db::split_group_name_values(raw, &known_after_lower))
            .unwrap_or_default();
        if before_vec != after_vec {
            let before_display = format_group_display(current_group.as_deref(), &known_lower);
            let after_display = format_group_display(next_group.as_deref(), &known_after_lower);
            changed_ids.push(acc_id);
            changed_rows.push((email, before_display, after_display));
        }
    }

    if changed_ids.is_empty() {
        return Err(
            "所选账号当前已处于目标分组状态，无需移动；若仅需登记正式分组，请使用 propose_manage_account_category"
                .to_string(),
        );
    }

    let mode_label = move_accounts_mode_label(mode);
    let groups_summary = format_move_accounts_groups_summary(&target_groups);

    let mut diffs = Vec::new();
    if !auto_create_categories.is_empty() {
        diffs.push(AgentProposalDiffRow {
            field: "create_categories".to_string(),
            label: "自动新建分组".to_string(),
            before: Value::Null,
            after: json!(auto_create_categories.join("、")),
        });
    }
    if changed_rows.len() <= 10 {
        for (email, before, after) in changed_rows {
            diffs.push(AgentProposalDiffRow {
                field: "group_name".to_string(),
                label: email,
                before: json!(before),
                after: json!(after),
            });
        }
    } else {
        let total_changed = changed_rows.len();
        diffs.push(AgentProposalDiffRow {
            field: "scope".to_string(),
            label: "操作范围".to_string(),
            before: json!(format!("共 {} 个账号", total_changed)),
            after: json!(format!("{}「{}」", mode_label, groups_summary)),
        });
        for (email, before, after) in changed_rows.iter().take(8) {
            diffs.push(AgentProposalDiffRow {
                field: "group_name".to_string(),
                label: email.clone(),
                before: json!(before),
                after: json!(after),
            });
        }
        diffs.push(AgentProposalDiffRow {
            field: "more".to_string(),
            label: "其余账号".to_string(),
            before: Value::Null,
            after: json!(format!("还有 {} 个账号将一并变更", total_changed - 8)),
        });
    }

    let target_label = format_move_accounts_target_label(changed_ids.len(), mode, &target_groups);
    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("AI 助手建议调整账号分组")
        .to_string();

    AgentProposal {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "move_accounts_group".to_string(),
        target_label,
        reason,
        status: "pending".to_string(),
        baseline: None,
        payload: json!({
            "account_ids": changed_ids,
            "mode": mode,
            "groups": target_groups,
            "create_missing_categories": !auto_create_categories.is_empty(),
            "auto_create_categories": auto_create_categories,
        }),
        diffs,
    }
    .with_baseline(conn)
}

#[allow(dead_code)]
pub fn build_move_accounts_to_group_proposal(
    conn: &Connection,
    args: &Value,
) -> Result<AgentProposal, String> {
    build_move_accounts_to_group_proposal_with_pending(conn, args, &[])
}

pub fn build_manage_reminder_proposal(
    conn: &Connection,
    args: &Value,
) -> Result<AgentProposal, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "缺少 action (update / complete / reopen / delete)".to_string())?;
    let reminder_id = args
        .get("reminder_id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "提案缺少 reminder_id".to_string())?;
    let existing = assets_db::get_reminder_by_id(conn, reminder_id)
        .map_err(|_| format!("未找到提醒 ID：{}", reminder_id))?;

    let proposal: Result<AgentProposal, String> = match action.as_str() {
        "update" => {
            let next_title = match args.get("title") {
                None | Some(Value::Null) => existing.title.clone(),
                Some(Value::String(raw)) => {
                    let t = raw.trim();
                    if t.is_empty() {
                        existing.title.clone()
                    } else {
                        if t.chars().count() > 80 {
                            return Err("提醒标题不能超过 80 个字符".to_string());
                        }
                        t.to_string()
                    }
                }
                Some(_) => return Err("title 必须是字符串".to_string()),
            };
            let next_due_at = match args.get("due_at") {
                None | Some(Value::Null) => existing.due_at.clone(),
                Some(Value::String(raw)) => {
                    if raw.trim().is_empty() {
                        existing.due_at.clone()
                    } else {
                        assets_db::validate_calendar_day(raw)?
                    }
                }
                Some(_) => return Err("due_at 必须是 YYYY-MM-DD 字符串".to_string()),
            };
            let next_repeat = match args.get("repeat") {
                None | Some(Value::Null) => existing.repeat.clone(),
                Some(Value::String(raw)) => match raw.trim() {
                    "" => existing.repeat.clone(),
                    "none" => "none".to_string(),
                    "week" => "week".to_string(),
                    "month" => "month".to_string(),
                    "year" => "year".to_string(),
                    other => return Err(format!("不支持的重复周期：{}", other)),
                },
                Some(_) => return Err("repeat 必须是字符串 (none / week / month / year)".to_string()),
            };
            let next_lead_days = match args.get("lead_days") {
                None | Some(Value::Null) => existing.lead_days,
                Some(v) => v
                    .as_i64()
                    .ok_or_else(|| "lead_days 必须是整数".to_string())?
                    .clamp(0, 90),
            };
            let next_note = match args.get("note") {
                None => existing.note.clone(),
                Some(Value::Null) => None,
                Some(Value::String(raw)) => {
                    let t = raw.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.chars().take(1000).collect::<String>())
                    }
                }
                Some(_) => return Err("note 必须是字符串或 null".to_string()),
            };

            let mut diffs = Vec::new();
            let mut payload = Map::new();
            payload.insert("reminder_id".to_string(), json!(reminder_id));

            if next_title != existing.title {
                payload.insert("title".to_string(), json!(next_title));
                diffs.push(AgentProposalDiffRow {
                    field: "title".to_string(),
                    label: field_label("title").to_string(),
                    before: json!(existing.title),
                    after: json!(next_title),
                });
            }
            if next_due_at != existing.due_at {
                payload.insert("due_at".to_string(), json!(next_due_at));
                diffs.push(AgentProposalDiffRow {
                    field: "due_at".to_string(),
                    label: field_label("due_at").to_string(),
                    before: json!(existing.due_at),
                    after: json!(next_due_at),
                });
            }
            if next_repeat != existing.repeat {
                payload.insert("repeat".to_string(), json!(next_repeat));
                diffs.push(AgentProposalDiffRow {
                    field: "repeat".to_string(),
                    label: field_label("repeat").to_string(),
                    before: json!(existing.repeat),
                    after: json!(next_repeat),
                });
            }
            if next_lead_days != existing.lead_days {
                payload.insert("lead_days".to_string(), json!(next_lead_days));
                diffs.push(AgentProposalDiffRow {
                    field: "lead_days".to_string(),
                    label: field_label("lead_days").to_string(),
                    before: json!(existing.lead_days),
                    after: json!(next_lead_days),
                });
            }
            if next_note != existing.note {
                payload.insert(
                    "note".to_string(),
                    match next_note {
                        Some(ref n) => json!(n),
                        None => Value::Null,
                    },
                );
                diffs.push(AgentProposalDiffRow {
                    field: "note".to_string(),
                    label: field_label("note").to_string(),
                    before: json!(existing.note),
                    after: json!(next_note),
                });
            }
            if diffs.is_empty() {
                return Err("提醒内容未发生变化".to_string());
            }

            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议更新备忘提醒")
                .to_string();

            Ok(AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "update_reminder".to_string(),
                target_label: format!("更新提醒：{}", existing.title),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: Value::Object(payload),
                diffs,
            })
        }
        "complete" => {
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议标记提醒为已完成")
                .to_string();
            let after_text = if existing.repeat == "none" {
                "已完成".to_string()
            } else {
                format!("推进至下一周期（repeat={}）", existing.repeat)
            };
            Ok(AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "complete_reminder".to_string(),
                target_label: format!("完成提醒：{}", existing.title),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: json!({ "reminder_id": reminder_id }),
                diffs: vec![AgentProposalDiffRow {
                    field: "done".to_string(),
                    label: "状态".to_string(),
                    before: json!(if existing.done { "已完成" } else { "未完成" }),
                    after: json!(after_text),
                }],
            })
        }
        "reopen" => {
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议重新打开提醒")
                .to_string();
            Ok(AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "reopen_reminder".to_string(),
                target_label: format!("重开提醒：{}", existing.title),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: json!({ "reminder_id": reminder_id }),
                diffs: vec![AgentProposalDiffRow {
                    field: "done".to_string(),
                    label: "状态".to_string(),
                    before: json!(if existing.done { "已完成" } else { "未完成" }),
                    after: json!("未完成"),
                }],
            })
        }
        "delete" => {
            let reason = args
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("AI 助手建议删除备忘提醒")
                .to_string();
            Ok(AgentProposal {
                id: uuid::Uuid::new_v4().to_string(),
                kind: "delete_reminder".to_string(),
                target_label: format!("删除提醒：{}", existing.title),
                reason,
                status: "pending".to_string(),
                baseline: None,
                payload: json!({ "reminder_id": reminder_id }),
                diffs: vec![AgentProposalDiffRow {
                    field: "delete_reminder".to_string(),
                    label: "删除提醒".to_string(),
                    before: json!(format!("{}（{}）", existing.title, existing.due_at)),
                    after: Value::Null,
                }],
            })
        }
        other => Err(format!(
            "不支持的提醒操作：{}，仅允许 update / complete / reopen / delete",
            other
        )),
    };
    proposal?.with_baseline(conn)
}

pub fn build_google_accounts_lifecycle_proposal(
    conn: &Connection,
    args: &Value,
) -> Result<AgentProposal, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "缺少 action (soft_delete / restore)".to_string())?;
    let (deleted_only, kind, before_text, after_text, title_prefix, default_reason) = match action
        .as_str()
    {
        "soft_delete" => (
            false,
            "soft_delete_accounts",
            "正常",
            "回收站（可随时恢复）",
            "移入回收站",
            "AI 助手建议将账号软删除至回收站",
        ),
        "restore" => (
            true,
            "restore_accounts",
            "回收站",
            "正常",
            "从回收站恢复",
            "AI 助手建议从回收站恢复账号",
        ),
        other => {
            return Err(format!(
                "不支持的账号生命周期操作：{}，仅允许 soft_delete / restore（禁止永久彻底删除）",
                other
            ));
        }
    };

    let accounts = resolve_google_accounts_by_ids_or_emails(conn, args, deleted_only, 100)?;
    let ids: Vec<i64> = accounts.iter().map(|(id, _, _)| *id).collect();
    let mut diffs = Vec::new();
    if accounts.len() <= 10 {
        for (_, email, _) in &accounts {
            diffs.push(AgentProposalDiffRow {
                field: "lifecycle".to_string(),
                label: email.clone(),
                before: json!(before_text),
                after: json!(after_text),
            });
        }
    } else {
        diffs.push(AgentProposalDiffRow {
            field: "scope".to_string(),
            label: "操作范围".to_string(),
            before: json!(format!("共 {} 个账号（{}）", accounts.len(), before_text)),
            after: json!(after_text),
        });
        for (_, email, _) in accounts.iter().take(8) {
            diffs.push(AgentProposalDiffRow {
                field: "lifecycle".to_string(),
                label: email.clone(),
                before: json!(before_text),
                after: json!(after_text),
            });
        }
        diffs.push(AgentProposalDiffRow {
            field: "more".to_string(),
            label: "其余账号".to_string(),
            before: Value::Null,
            after: json!(format!("还有 {} 个账号将一并处理", accounts.len() - 8)),
        });
    }

    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_reason)
        .to_string();

    AgentProposal {
        id: uuid::Uuid::new_v4().to_string(),
        kind: kind.to_string(),
        target_label: format!("{}：{} 个谷歌账号", title_prefix, ids.len()),
        reason,
        status: "pending".to_string(),
        baseline: None,
        payload: json!({ "account_ids": ids }),
        diffs,
    }
    .with_baseline(conn)
}

pub fn build_create_reminder_proposal(args: &Value) -> Result<AgentProposal, String> {
    let title = args
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "提案缺少有效的提醒标题".to_string())?;
    if title.chars().count() > 80 {
        return Err("提醒标题不能超过 80 个字符".to_string());
    }
    let due_at_raw = args
        .get("due_at")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "提案缺少 due_at (YYYY-MM-DD)".to_string())?;
    let due_at = assets_db::validate_calendar_day(due_at_raw)?;
    let repeat = match args.get("repeat").and_then(|v| v.as_str()).map(str::trim) {
        None | Some("") | Some("none") => "none".to_string(),
        Some("week") => "week".to_string(),
        Some("month") => "month".to_string(),
        Some("year") => "year".to_string(),
        Some(other) => return Err(format!("不支持的重复周期：{}", other)),
    };
    let lead_days = args
        .get("lead_days")
        .and_then(|v| v.as_i64())
        .unwrap_or(3)
        .clamp(0, 90);
    let note = args
        .get("note")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(1000).collect::<String>());
    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("AI 助手建议新增备忘提醒")
        .to_string();

    let payload = json!({
        "title": title,
        "due_at": due_at,
        "repeat": repeat,
        "lead_days": lead_days,
        "note": note,
    });
    let mut diffs = vec![
        AgentProposalDiffRow {
            field: "title".to_string(),
            label: field_label("title").to_string(),
            before: Value::Null,
            after: json!(title),
        },
        AgentProposalDiffRow {
            field: "due_at".to_string(),
            label: field_label("due_at").to_string(),
            before: Value::Null,
            after: json!(due_at),
        },
        AgentProposalDiffRow {
            field: "repeat".to_string(),
            label: field_label("repeat").to_string(),
            before: Value::Null,
            after: json!(repeat),
        },
    ];
    if let Some(ref n) = note {
        diffs.push(AgentProposalDiffRow {
            field: "note".to_string(),
            label: field_label("note").to_string(),
            before: Value::Null,
            after: json!(n),
        });
    }

    Ok(AgentProposal {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "create_reminder".to_string(),
        target_label: format!("备忘提醒：{}", title),
        reason,
        status: "pending".to_string(),
        baseline: None,
        payload,
        diffs,
    })
}

pub fn build_update_asset_proposal(
    conn: &Connection,
    args: &Value,
) -> Result<AgentProposal, String> {
    let asset_kind = args
        .get("asset_kind")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .ok_or_else(|| "提案缺少 asset_kind".to_string())?;
    let asset_id = args
        .get("asset_id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "提案缺少 asset_id".to_string())?;
    let raw_patch = args
        .get("patch")
        .and_then(|v| v.as_object())
        .ok_or_else(|| "提案缺少 patch 对象".to_string())?;
    if raw_patch.is_empty() {
        return Err("patch 不能为空".to_string());
    }

    let allow_set: HashSet<&str> = ALLOWED_PATCH_FIELDS.iter().copied().collect();
    for key in raw_patch.keys() {
        if !allow_set.contains(key.as_str()) {
            return Err(format!("禁止通过 AI 提案修改敏感或未授权字段：{}", key));
        }
    }

    // 加载目标资产当前值（只取允许修改的元数据字段）
    let (target_label, current_map): (String, HashMap<&str, Value>) = match asset_kind {
        "google" => {
            let row = conn
                .query_row(
                    "SELECT email, group_name, status, country, reg_year, remark
                     FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
                    [asset_id],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?
                                .unwrap_or_else(|| "inactive".to_string()),
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .map_err(|_| "谷歌账号不存在或已在回收站中".to_string())?;
            let mut m = HashMap::new();
            m.insert("group_name", json!(row.1));
            m.insert("status", json!(row.2));
            m.insert("country", json!(row.3));
            m.insert("reg_year", json!(row.4));
            m.insert("remark", json!(row.5));
            (format!("谷歌账号：{}", row.0), m)
        }
        "server" => {
            let s = assets_db::require_server_by_id(conn, asset_id)?;
            let mut m = HashMap::new();
            m.insert("billing_amount", json!(s.billing_amount));
            m.insert("billing_currency", json!(s.billing_currency));
            m.insert("billing_cycle", json!(s.billing_cycle));
            m.insert("expires_at", json!(s.expires_at));
            m.insert("tags", json!(s.tags));
            m.insert("notes", json!(s.notes));
            (format!("服务器：{}", s.name), m)
        }
        "domain" => {
            let d = assets_db::get_domain_by_id(conn, asset_id)?;
            let mut m = HashMap::new();
            m.insert("billing_amount", json!(d.billing_amount));
            m.insert("billing_currency", json!(d.billing_currency));
            m.insert("billing_cycle", json!(d.billing_cycle));
            m.insert("expires_at", json!(d.expires_at));
            m.insert("tags", json!(d.tags));
            m.insert("notes", json!(d.notes));
            (format!("域名：{}", d.name), m)
        }
        "ai" => {
            let a = assets_db::get_ai_subscription_by_id(conn, asset_id)?;
            let mut m = HashMap::new();
            m.insert("billing_amount", json!(a.billing_amount));
            m.insert("billing_currency", json!(a.billing_currency));
            m.insert("billing_cycle", json!(a.billing_cycle));
            m.insert("renews_at", json!(a.renews_at));
            m.insert("tags", json!(a.tags));
            m.insert("notes", json!(a.notes));
            (format!("AI 订阅：{}", a.name), m)
        }
        "card" => {
            let cards = assets_db::query_payment_cards(conn)?;
            let c = cards
                .into_iter()
                .find(|x| x.id == asset_id)
                .ok_or_else(|| "支付卡不存在".to_string())?;
            let mut m = HashMap::new();
            m.insert("billing_amount", json!(c.billing_amount));
            m.insert("billing_currency", json!(c.billing_currency));
            m.insert("billing_cycle", json!(c.billing_cycle));
            m.insert("expires_at", json!(c.expires_at));
            m.insert("tags", json!(c.tags));
            (format!("支付卡：{}", c.name), m)
        }
        other => return Err(format!("不支持修改的资产类型：{}", other)),
    };

    let formal_by_lower: HashMap<String, String> = if asset_kind == "google" {
        assets_db::query_account_categories(conn)?
            .into_iter()
            .map(|c| (c.name.to_lowercase(), c.name))
            .collect()
    } else {
        HashMap::new()
    };
    let mut clean_patch = Map::new();
    let mut diffs = Vec::new();
    for (k, v) in raw_patch {
        let is_google_field = matches!(
            k.as_str(),
            "group_name" | "status" | "country" | "reg_year" | "remark"
        );
        if asset_kind == "google" && !is_google_field {
            return Err(format!("谷歌账号仅允许修改 group_name / status / country / reg_year / remark，禁止修改 {}", k));
        }
        if asset_kind != "google" && is_google_field {
            return Err(format!("字段 {} 仅适用于谷歌账号", k));
        }

        let normalized_val = match k.as_str() {
            "group_name" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let raw_str = v
                        .as_str()
                        .ok_or_else(|| "group_name 必须是字符串或 null".to_string())?;
                    let normalized_raw = raw_str.replace("\r\n", "\n");
                    let s = normalized_raw.trim();
                    if s.is_empty() {
                        Value::Null
                    } else if s.chars().count() > 500 {
                        return Err("group_name 不能超过 500 个字符".to_string());
                    } else {
                        const EXPLICIT_GROUP_SEPARATORS: [char; 5] = ['\n', ',', '，', ';', '；'];
                        let raw_parts: Vec<&str> = if s.contains(EXPLICIT_GROUP_SEPARATORS) {
                            s.split(EXPLICIT_GROUP_SEPARATORS)
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                                .collect()
                        } else {
                            vec![s]
                        };
                        let mut parts = Vec::new();
                        let mut seen_lower = HashSet::new();
                        for part in raw_parts {
                            let valid = assets_db::validate_account_category_name(part)?;
                            let lower = valid.to_lowercase();
                            if valid.chars().any(char::is_whitespace)
                                && !formal_by_lower.contains_key(&lower)
                            {
                                return Err(format!(
                                    "分组「{}」含空格且尚未登记为正式分组，请改用 propose_move_accounts_to_group（自动建组）或先调用 propose_manage_account_category 创建正式分组",
                                    valid
                                ));
                            }
                            let canonical = formal_by_lower
                                .get(&lower)
                                .cloned()
                                .unwrap_or(valid);
                            if seen_lower.insert(lower) {
                                parts.push(canonical);
                            }
                        }
                        if parts.is_empty() {
                            Value::Null
                        } else {
                            json!(parts.join("\n"))
                        }
                    }
                }
            }
            "status" => {
                let s = v
                    .as_str()
                    .ok_or_else(|| "status 必须是字符串 (inactive / pro / ultra_lite / ultra)".to_string())?;
                json!(database::normalize_account_status(s)?)
            }
            "country" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "country 必须是字符串或 null".to_string())?
                        .trim();
                    if s.is_empty() {
                        Value::Null
                    } else {
                        json!(s.chars().take(80).collect::<String>())
                    }
                }
            }
            "reg_year" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "reg_year 必须是字符串或 null".to_string())?
                        .trim();
                    if s.is_empty() {
                        Value::Null
                    } else {
                        json!(s.chars().take(20).collect::<String>())
                    }
                }
            }
            "remark" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| "remark 必须是字符串或 null".to_string())?
                        .trim();
                    if s.is_empty() {
                        Value::Null
                    } else {
                        json!(s.chars().take(2000).collect::<String>())
                    }
                }
            }
            "billing_amount" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let n = v
                        .as_f64()
                        .filter(|x| x.is_finite() && *x >= 0.0)
                        .ok_or_else(|| "billing_amount 必须是非负数字".to_string())?;
                    json!(n)
                }
            }
            "billing_currency" => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_uppercase)
                    .ok_or_else(|| "billing_currency 必须是字符串".to_string())?;
                if s != "CNY" && s != "USD" {
                    return Err("billing_currency 只支持 CNY 或 USD".to_string());
                }
                json!(s)
            }
            "billing_cycle" => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .map(str::to_ascii_lowercase)
                    .ok_or_else(|| "billing_cycle 必须是字符串".to_string())?;
                if !matches!(s.as_str(), "month" | "year" | "once") {
                    return Err("billing_cycle 只支持 month / year / once".to_string());
                }
                json!(s)
            }
            "expires_at" | "renews_at" => {
                if k == "expires_at" && asset_kind == "ai" {
                    return Err("AI 订阅请使用 renews_at 更新续费日".to_string());
                }
                if k == "renews_at" && asset_kind != "ai" {
                    return Err("非 AI 订阅资产请使用 expires_at 更新到期日".to_string());
                }
                if v.is_null() {
                    Value::Null
                } else {
                    let s = v
                        .as_str()
                        .ok_or_else(|| format!("{} 必须是 YYYY-MM-DD 字符串", k))?
                        .trim();
                    if s.is_empty() {
                        Value::Null
                    } else {
                        let day = assets_db::validate_calendar_day(s)?;
                        json!(day)
                    }
                }
            }
            "notes" => {
                if asset_kind == "card" {
                    return Err("支付卡备注不可通过 AI 提案修改".to_string());
                }
                if v.is_null() {
                    Value::Null
                } else {
                    let trimmed = v
                        .as_str()
                        .ok_or_else(|| "notes 必须是字符串".to_string())?
                        .trim();
                    if trimmed.is_empty() {
                        Value::Null
                    } else {
                        let s: String = trimmed.chars().take(2000).collect();
                        json!(s)
                    }
                }
            }
            "tags" => {
                if v.is_null() {
                    Value::Null
                } else {
                    let trimmed = v
                        .as_str()
                        .ok_or_else(|| "tags 必须是字符串".to_string())?
                        .trim();
                    if trimmed.is_empty() {
                        Value::Null
                    } else {
                        let s: String = trimmed.chars().take(500).collect();
                        json!(s)
                    }
                }
            }
            _ => return Err(format!("不允许的字段：{}", k)),
        };

        let before = current_map.get(k.as_str()).cloned().unwrap_or(Value::Null);
        clean_patch.insert(k.clone(), normalized_val.clone());
        diffs.push(AgentProposalDiffRow {
            field: k.clone(),
            label: field_label(k).to_string(),
            before,
            after: normalized_val,
        });
    }

    let reason = args
        .get("reason")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("AI 助手建议更新资产元数据")
        .to_string();

    AgentProposal {
        id: uuid::Uuid::new_v4().to_string(),
        kind: "update_asset".to_string(),
        target_label,
        reason,
        status: "pending".to_string(),
        baseline: None,
        payload: json!({
            "asset_kind": asset_kind,
            "asset_id": asset_id,
            "patch": clean_patch,
        }),
        diffs,
    }
    .with_baseline(conn)
}

pub fn query_agent_messages(conn: &Connection) -> Result<Vec<AgentMessageItem>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, role, content, proposals_json, created_at
             FROM agent_messages
             WHERE session_id = 'default'
             ORDER BY id ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            let proposals_raw: Option<String> = row.get(4)?;
            let proposals = proposals_raw
                .and_then(|raw| serde_json::from_str::<Vec<AgentProposal>>(&raw).ok())
                .unwrap_or_default();
            Ok(AgentMessageItem {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                proposals,
                created_at: row.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
}

pub fn clear_agent_messages(conn: &Connection) -> Result<(), String> {
    conn.execute("DELETE FROM agent_messages WHERE session_id = 'default'", [])
        .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM agent_compactions WHERE session_id = 'default'",
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

// ─── Hermes Agent 风格本地持久化记忆（USER.md + MEMORY.md）───────────────

pub const MEMORY_TARGET_USER: &str = "user";
pub const MEMORY_TARGET_MEMORY: &str = "memory";
pub const MEMORY_USER_CHAR_BUDGET: usize = 1_500;
pub const MEMORY_NOTES_CHAR_BUDGET: usize = 2_500;
pub const MEMORY_ENTRY_MAX_CHARS: usize = 300;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMemoryEntry {
    pub id: i64,
    pub target: String,
    pub content: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMemorySnapshot {
    pub memory_enabled: bool,
    pub memory_dir: String,
    pub user_budget: usize,
    pub memory_budget: usize,
    pub user_used_chars: usize,
    pub memory_used_chars: usize,
    pub user_entries: Vec<AgentMemoryEntry>,
    pub memory_entries: Vec<AgentMemoryEntry>,
    pub user_markdown: String,
    pub memory_markdown: String,
}

pub fn normalize_memory_target(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "user" | "user.md" => Ok(MEMORY_TARGET_USER),
        "memory" | "memory.md" | "notes" => Ok(MEMORY_TARGET_MEMORY),
        other => Err(format!("不支持的记忆分区（仅支持 user / memory）：{}", other)),
    }
}

fn memory_budget_for_target(target: &str) -> usize {
    if target == MEMORY_TARGET_USER {
        MEMORY_USER_CHAR_BUDGET
    } else {
        MEMORY_NOTES_CHAR_BUDGET
    }
}

fn normalize_memory_entry_text(raw: &str) -> Result<String, String> {
    let normalized = raw
        .replace(['\r', '\n', '\t'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err("记忆内容不能为空".to_string());
    }
    if trimmed.chars().count() > MEMORY_ENTRY_MAX_CHARS {
        return Err(format!(
            "单条记忆不能超过 {} 个字符，请精简后再保存",
            MEMORY_ENTRY_MAX_CHARS
        ));
    }
    Ok(trimmed.to_string())
}

fn has_token_after_prefix(text: &str, prefix: &str, min_len: usize, allow_dash: bool) -> bool {
    let bytes = text.as_bytes();
    let mut search_from = 0usize;
    while let Some(pos) = text[search_from..].find(prefix) {
        let abs_pos = search_from + pos;
        let boundary_ok = abs_pos == 0 || {
            let prev = bytes[abs_pos - 1];
            !(prev.is_ascii_alphanumeric() || prev == b'_')
        };
        let after = &text[abs_pos + prefix.len()..];
        let tok_len = after
            .chars()
            .take_while(|c| {
                c.is_ascii_alphanumeric()
                    || *c == '_'
                    || (allow_dash && (*c == '-' || *c == '.'))
            })
            .count();
        if boundary_ok && tok_len >= min_len {
            return true;
        }
        search_from = abs_pos + prefix.len();
    }
    false
}

fn passes_luhn(digits: &[u8]) -> bool {
    if digits.len() < 13 || digits.len() > 19 || digits.iter().all(|&d| d == 0) {
        return false;
    }
    let mut sum = 0u32;
    let mut double = false;
    for &d in digits.iter().rev() {
        let mut v = d as u32;
        if double {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
        double = !double;
    }
    sum.is_multiple_of(10)
}

fn contains_bank_card_pattern(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();

    // 1. 完整连续 15~19 位数字且通过 Luhn 校验（避免误伤 16~32 位订单号、Snowflake ID、GCP ID）
    let mut idx = 0usize;
    while idx < chars.len() {
        if chars[idx].is_ascii_digit() {
            let start = idx;
            while idx < chars.len() && chars[idx].is_ascii_digit() {
                idx += 1;
            }
            let len = idx - start;
            if (15..=19).contains(&len) {
                let digits: Vec<u8> = chars[start..idx]
                    .iter()
                    .map(|c| *c as u8 - b'0')
                    .collect();
                if passes_luhn(&digits) {
                    return true;
                }
            }
        } else {
            idx += 1;
        }
    }

    // 2. 分组格式银行卡号：4-4-4-4 或 Amex 4-6-5（支持横杠/空格连接，含混用分隔符）
    let is_sep = |c: char| c == '-' || c == ' ';
    for i in 0..chars.len() {
        if !chars[i].is_ascii_digit() {
            continue;
        }
        if i > 0 && chars[i - 1].is_ascii_digit() {
            continue;
        }
        if i + 19 <= chars.len() {
            let slice = &chars[i..i + 19];
            if is_sep(slice[4])
                && is_sep(slice[9])
                && is_sep(slice[14])
                && slice[0..4].iter().all(|c| c.is_ascii_digit())
                && slice[5..9].iter().all(|c| c.is_ascii_digit())
                && slice[10..14].iter().all(|c| c.is_ascii_digit())
                && slice[15..19].iter().all(|c| c.is_ascii_digit())
            {
                let after_ok = i + 19 == chars.len() || !chars[i + 19].is_ascii_digit();
                if after_ok {
                    return true;
                }
            }
        }
        if i + 17 <= chars.len() {
            let slice = &chars[i..i + 17];
            if is_sep(slice[4])
                && is_sep(slice[11])
                && slice[0..4].iter().all(|c| c.is_ascii_digit())
                && slice[5..11].iter().all(|c| c.is_ascii_digit())
                && slice[12..17].iter().all(|c| c.is_ascii_digit())
            {
                let after_ok = i + 17 == chars.len() || !chars[i + 17].is_ascii_digit();
                if after_ok {
                    let digits: Vec<u8> = slice
                        .iter()
                        .filter(|c| c.is_ascii_digit())
                        .map(|c| *c as u8 - b'0')
                        .collect();
                    if passes_luhn(&digits) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn contains_cvv_pattern(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for kw in ["cvv", "cvc"] {
        let mut from = 0usize;
        while let Some(pos) = lower[from..].find(kw) {
            let abs = from + pos;
            let before_ok = abs == 0 || {
                let prev = bytes[abs - 1];
                !(prev.is_ascii_alphanumeric() || prev == b'_')
            };
            if before_ok {
                let after = lower[abs + kw.len()..].trim_start_matches(|c: char| {
                    c == ':' || c == '=' || c == ' ' || c == '：'
                });
                let digits = after.chars().take_while(|c| c.is_ascii_digit()).count();
                if (3..=4).contains(&digits) {
                    let after_digits_ok = after[digits..]
                        .chars()
                        .next()
                        .map(|c| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(true);
                    if after_digits_ok {
                        return true;
                    }
                }
            }
            from = abs + kw.len();
        }
    }
    false
}

fn contains_jwt_pattern(text: &str) -> bool {
    let is_b64url = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    for token in text.split(|c: char| !(is_b64url(c) || c == '.')) {
        if !token.starts_with("eyJ") {
            continue;
        }
        let mut parts = token.split('.');
        if let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            if h.len() >= 10
                && p.len() >= 10
                && s.len() >= 10
                && h.chars().all(is_b64url)
                && p.chars().all(is_b64url)
                && s.chars().all(is_b64url)
            {
                return true;
            }
        }
    }
    false
}

fn is_base32_totp_char(c: char) -> bool {
    matches!(c, 'A'..='Z' | 'a'..='z' | '2'..='7')
}

fn looks_like_base32_secret_chars(raw: &str) -> bool {
    let trimmed = raw.trim_end_matches('=');
    let len = trimmed.len();
    if !(16..=64).contains(&len) {
        return false;
    }
    if !trimmed.chars().all(is_base32_totp_char) {
        return false;
    }
    // 至少包含字母和 Base32 数字(2-7)，避免误拦纯英文长词（如 INTERNATIONALIZATION）或纯数字串
    let has_letter = trimmed.chars().any(|c| c.is_ascii_alphabetic());
    let has_digit = trimmed.chars().any(|c| matches!(c, '2'..='7'));
    if !has_letter || !has_digit {
        return false;
    }
    // 至少 5 个不同字符，排除简单重复占位符
    let mut seen = std::collections::HashSet::new();
    for ch in trimmed.chars() {
        seen.insert(ch.to_ascii_uppercase());
    }
    seen.len() >= 5
}

/// 检测裸 Base32 2FA 密钥（支持连续 16~64 位或 4 字符空格/连字符分组形式，如 `JBSW Y3DP EHPK 3PXP`）
fn contains_bare_base32_secret_pattern(text: &str) -> bool {
    // 1. 连续无分隔 token（排除 URL / 邮箱 / 文件路径等带斜杠/点/@ 的片段）
    for raw in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ',' | ';' | '，' | '；' | '。' | ':' | '：' | '=' | '(' | ')' | '[' | ']' | '"' | '\'' | '`'
            )
    }) {
        if raw.is_empty() {
            continue;
        }
        // 只对纯大写+数字，或全小写且长度>=24 的连续 Base32 串触发，避免误伤常规英文/驼峰标识符
        let stripped = raw.trim_end_matches('=');
        let all_upper_or_digit = stripped
            .chars()
            .all(|c| matches!(c, 'A'..='Z' | '2'..='7'));
        let all_lower_or_digit = stripped
            .chars()
            .all(|c| matches!(c, 'a'..='z' | '2'..='7'));
        if (all_upper_or_digit || (all_lower_or_digit && stripped.len() >= 24))
            && looks_like_base32_secret_chars(raw)
        {
            return true;
        }
    }

    // 2. 4 字符分组 Base32（至少 4 组，即 16+ 位，如 `DFBO FYMH R2L7 LBBP ...` 或 `DFBO-FYMH-R2L7-LBBP`，末组允许合法 `=` 填充如 `JBSW Y3DP EHPK 3P==`）
    let tokens: Vec<&str> = text
        .split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '-' | ',' | ';' | '，' | '；' | '。' | ':' | '：' | '(' | ')' | '[' | ']' | '"' | '\'' | '`'
                )
        })
        .filter(|s| !s.is_empty())
        .collect();
    let mut run = String::new();
    let mut group_count = 0usize;
    for raw_tok in tokens {
        // 允许像 `secret=JBSW` 这种带前缀 `=` 的赋值形式取右侧片段；保留末尾 `=` 以支持末组 Base32 填充
        let tok = if let Some(eq_pos) = raw_tok.find('=') {
            if raw_tok[eq_pos..].chars().all(|c| c == '=') {
                raw_tok
            } else {
                &raw_tok[eq_pos + 1..]
            }
        } else {
            raw_tok
        };
        let is_four_base32 = tok.len() == 4
            && (tok.chars().all(|c| matches!(c, 'A'..='Z' | '2'..='7'))
                || tok.chars().all(|c| matches!(c, 'a'..='z' | '2'..='7')));
        if is_four_base32 {
            run.push_str(tok);
            group_count += 1;
            if group_count >= 4 && looks_like_base32_secret_chars(&run) {
                return true;
            }
            continue;
        }
        // 末组允许携带 1~3 个末尾 `=` 填充（如 `3P==` / `3PX=`），满足总 4 字符且有效前缀为纯 Base32 字符
        let trimmed_pad = tok.trim_end_matches('=');
        let pad_len = tok.len().saturating_sub(trimmed_pad.len());
        let is_padded_tail_group = tok.len() == 4
            && (1..=3).contains(&pad_len)
            && !trimmed_pad.is_empty()
            && (trimmed_pad.chars().all(|c| matches!(c, 'A'..='Z' | '2'..='7'))
                || trimmed_pad.chars().all(|c| matches!(c, 'a'..='z' | '2'..='7')));
        if is_padded_tail_group && group_count >= 3 {
            run.push_str(tok);
            let stripped = run.trim_end_matches('=');
            if stripped.len() >= 16 && looks_like_base32_secret_chars(&run) {
                return true;
            }
            // 兼容 16 位 4 组末组带 `=` 填充（去 `=` 后 13~15 位，仍含字母+Base32数字+≥5种字符，如 `JBSW Y3DP EHPK 3P==`）
            if group_count >= 3 && stripped.len() >= 13 {
                let has_letter = stripped.chars().any(|c| c.is_ascii_alphabetic());
                let has_digit = stripped.chars().any(|c| matches!(c, '2'..='7'));
                let mut seen = std::collections::HashSet::new();
                for ch in stripped.chars() {
                    seen.insert(ch.to_ascii_uppercase());
                }
                if has_letter && has_digit && seen.len() >= 5 {
                    return true;
                }
            }
        }
        run.clear();
        group_count = 0;
    }
    false
}

/// 检测显式凭据标签（密码 / password / pwd / 2fa / totp / secret 等）后紧跟的高熵疑似明文凭据
fn contains_labeled_credential_pattern(content: &str, lower: &str) -> bool {
    let keywords = [
        ("密码", false),
        ("口令", false),
        ("password", true),
        ("passwd", true),
        ("passphrase", true),
        ("pwd", true),
        ("totp", true),
        ("2fa", true),
        ("secret", true),
    ];
    let lower_bytes = lower.as_bytes();
    for (kw, ascii_boundary) in keywords {
        let mut from = 0usize;
        while let Some(pos) = lower[from..].find(kw) {
            let abs = from + pos;
            let before_ok = !ascii_boundary
                || abs == 0
                || {
                    let prev = lower_bytes[abs - 1];
                    !(prev.is_ascii_alphanumeric() || prev == b'_')
                };
            let after_idx = abs + kw.len();
            let after_kw = &lower[after_idx..];
            // 标签词后必须紧跟分隔符（可选空白 + `:` / `：` / `=` / `是` / `为`）才视为键值凭据，避免误伤“不要保存密码”等普通说明
            let trimmed_ws = after_kw.trim_start_matches([' ', '\t']);
            let sep_len = if trimmed_ws.starts_with(':') || trimmed_ws.starts_with('=') {
                1
            } else if trimmed_ws.starts_with('：')
                || trimmed_ws.starts_with('是')
                || trimmed_ws.starts_with('为')
            {
                trimmed_ws.chars().next().map_or(0, char::len_utf8)
            } else {
                0
            };
            if before_ok && sep_len > 0 {
                let ws_offset = after_kw.len() - trimmed_ws.len();
                let val_start = after_idx + ws_offset + sep_len;
                if let Some(orig_after) = content.get(val_start..) {
                    let val_trimmed = orig_after.trim_start_matches([' ', '\t', '"', '\'', '`']);
                    let token: String = val_trimmed
                        .chars()
                        .take_while(|c| {
                            !c.is_whitespace()
                                && !matches!(c, ',' | ';' | '，' | '；' | '。' | '"' | '\'' | '`' | ')' | ']')
                        })
                        .collect();
                    if token.len() >= 8 && token.is_ascii() {
                        let has_upper = token.chars().any(|c| c.is_ascii_uppercase());
                        let has_lower = token.chars().any(|c| c.is_ascii_lowercase());
                        let has_digit = token.chars().any(|c| c.is_ascii_digit());
                        let has_punct = token.chars().any(|c| c.is_ascii_punctuation());
                        let classes = usize::from(has_upper)
                            + usize::from(has_lower)
                            + usize::from(has_digit)
                            + usize::from(has_punct);
                        if classes >= 2 || looks_like_base32_secret_chars(&token) {
                            return true;
                        }
                    }
                }
            }
            from = after_idx;
        }
    }
    false
}

pub fn validate_memory_content_safety(content: &str) -> Result<(), String> {
    let lower = content.to_ascii_lowercase();
    let has_pem = lower.contains("-----begin ") && lower.contains("private key-----");
    let has_otp = lower.contains("otpauth://");
    let has_secret_prefix = has_token_after_prefix(&lower, "sk-", 20, true)
        || has_token_after_prefix(&lower, "gocspx-", 10, true)
        || has_token_after_prefix(&lower, "ghp_", 16, false)
        || has_token_after_prefix(&lower, "gho_", 16, false)
        || has_token_after_prefix(&lower, "github_pat_", 16, false)
        || has_token_after_prefix(&lower, "xoxb-", 12, true)
        || has_token_after_prefix(&lower, "xoxp-", 12, true)
        || has_token_after_prefix(&lower, "aiza", 25, true)
        || has_token_after_prefix(&lower, "xai-", 20, true)
        || has_token_after_prefix(&lower, "akia", 16, false)
        || has_token_after_prefix(&lower, "ya29.", 20, true)
        || has_token_after_prefix(&lower, "1//0", 20, true)
        || has_token_after_prefix(&lower, "bearer ", 20, true);

    if has_pem
        || has_otp
        || has_secret_prefix
        || contains_jwt_pattern(content)
        || contains_bank_card_pattern(content)
        || contains_cvv_pattern(&lower)
        || contains_bare_base32_secret_pattern(content)
        || contains_labeled_credential_pattern(content, &lower)
    {
        return Err(
            "为保护资产安全，本地记忆禁止保存私钥、API Key、OAuth 令牌、2FA 密钥或银行卡号等敏感凭据"
                .to_string(),
        );
    }
    Ok(())
}

pub fn query_memory_entries(
    conn: &Connection,
    target: Option<&str>,
) -> Result<Vec<AgentMemoryEntry>, String> {
    if let Some(t) = target {
        let normalized = normalize_memory_target(t)?;
        let mut stmt = conn
            .prepare(
                "SELECT id, target, content, created_at, updated_at
                 FROM agent_memory_entries
                 WHERE target = ?1
                 ORDER BY id ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([normalized], |row| {
                Ok(AgentMemoryEntry {
                    id: row.get(0)?,
                    target: row.get(1)?,
                    content: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT id, target, content, created_at, updated_at
                 FROM agent_memory_entries
                 ORDER BY target ASC, id ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |row| {
                Ok(AgentMemoryEntry {
                    id: row.get(0)?,
                    target: row.get(1)?,
                    content: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())
    }
}

pub fn memory_used_chars(entries: &[AgentMemoryEntry]) -> usize {
    if entries.is_empty() {
        return 0;
    }
    entries
        .iter()
        .enumerate()
        .map(|(idx, e)| e.content.chars().count() + 2 + usize::from(idx > 0))
        .sum()
}

pub fn render_memory_markdown(target: &str, entries: &[AgentMemoryEntry]) -> String {
    let title = if target == MEMORY_TARGET_USER {
        "# 用户偏好与档案 (USER.md)\n\n> Hermes 风格有界记忆：仅记录用户的称呼、偏好、币种/汇报习惯与工作准则，严禁保存敏感凭据。"
    } else {
        "# 工作区关键笔记 (MEMORY.md)\n\n> Hermes 风格有界记忆：沉淀资产拓扑、常用节点约定、域名用途与持续观察事项，严禁保存敏感凭据。"
    };
    if entries.is_empty() {
        return format!("{}\n\n（暂无记忆条目）\n", title);
    }
    let body = entries
        .iter()
        .map(|e| format!("- {}", e.content))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{}\n\n{}\n", title, body)
}

fn require_memory_entry_by_id(conn: &Connection, id: i64) -> Result<AgentMemoryEntry, String> {
    conn.query_row(
        "SELECT id, target, content, created_at, updated_at
         FROM agent_memory_entries WHERE id = ?1",
        [id],
        |row| {
            Ok(AgentMemoryEntry {
                id: row.get(0)?,
                target: row.get(1)?,
                content: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        },
    )
    .map_err(|_| "记忆条目不存在".to_string())
}

pub fn add_memory_entry(
    conn: &Connection,
    target: &str,
    content: &str,
) -> Result<AgentMemoryEntry, String> {
    let normalized_target = normalize_memory_target(target)?;
    let normalized_content = normalize_memory_entry_text(content)?;
    validate_memory_content_safety(&normalized_content)?;

    let existing = query_memory_entries(conn, Some(normalized_target))?;
    if let Some(dup) = existing
        .iter()
        .find(|e| e.content.eq_ignore_ascii_case(&normalized_content))
    {
        return Ok(dup.clone());
    }

    let budget = memory_budget_for_target(normalized_target);
    let projected = if existing.is_empty() {
        normalized_content.chars().count() + 2
    } else {
        memory_used_chars(&existing) + 1 + 2 + normalized_content.chars().count()
    };
    if projected > budget {
        return Err(format!(
            "{} 分区字符预算已接近上限（{} / {} 字符），请先合并或删除旧记忆后再写入",
            if normalized_target == MEMORY_TARGET_USER {
                "USER.md"
            } else {
                "MEMORY.md"
            },
            projected,
            budget
        ));
    }

    conn.execute(
        "INSERT INTO agent_memory_entries (target, content) VALUES (?1, ?2)",
        params![normalized_target, normalized_content],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    require_memory_entry_by_id(conn, id)
}

pub fn update_memory_entry(
    conn: &Connection,
    id: i64,
    content: &str,
) -> Result<AgentMemoryEntry, String> {
    let current = require_memory_entry_by_id(conn, id)?;
    let normalized_content = normalize_memory_entry_text(content)?;
    validate_memory_content_safety(&normalized_content)?;

    let all = query_memory_entries(conn, Some(&current.target))?;
    let simulated: Vec<AgentMemoryEntry> = all
        .into_iter()
        .map(|mut e| {
            if e.id == id {
                e.content = normalized_content.clone();
            }
            e
        })
        .collect();
    let budget = memory_budget_for_target(&current.target);
    let projected = memory_used_chars(&simulated);
    if projected > budget {
        return Err(format!(
            "{} 分区更新后超出字符预算（{} / {} 字符），请精简内容",
            if current.target == MEMORY_TARGET_USER {
                "USER.md"
            } else {
                "MEMORY.md"
            },
            projected,
            budget
        ));
    }

    conn.execute(
        "UPDATE agent_memory_entries
         SET content = ?1, updated_at = CURRENT_TIMESTAMP
         WHERE id = ?2",
        params![normalized_content, id],
    )
    .map_err(|e| e.to_string())?;
    require_memory_entry_by_id(conn, id)
}

pub fn delete_memory_entry(conn: &Connection, id: i64) -> Result<(), String> {
    let affected = conn
        .execute("DELETE FROM agent_memory_entries WHERE id = ?1", [id])
        .map_err(|e| e.to_string())?;
    if affected == 0 {
        return Err("记忆条目不存在".to_string());
    }
    Ok(())
}

pub fn clear_memory_entries(conn: &Connection, target: Option<&str>) -> Result<usize, String> {
    let affected = if let Some(t) = target {
        let normalized = normalize_memory_target(t)?;
        conn.execute(
            "DELETE FROM agent_memory_entries WHERE target = ?1",
            [normalized],
        )
        .map_err(|e| e.to_string())?
    } else {
        conn.execute("DELETE FROM agent_memory_entries", [])
            .map_err(|e| e.to_string())?
    };
    Ok(affected)
}

fn find_memory_entry_for_tool(
    conn: &Connection,
    target: &str,
    match_text: Option<&str>,
    entry_id: Option<i64>,
) -> Result<AgentMemoryEntry, String> {
    if let Some(id) = entry_id {
        let found = require_memory_entry_by_id(conn, id)?;
        if found.target != target {
            return Err(format!("记忆条目 #{} 不属于 {} 分区", id, target));
        }
        return Ok(found);
    }
    let needle = match_text
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "替换或删除记忆时请提供 entry_id 或 match_text 子串".to_string())?
        .to_ascii_lowercase();
    let entries = query_memory_entries(conn, Some(target))?;
    let matches: Vec<AgentMemoryEntry> = entries
        .into_iter()
        .filter(|e| e.content.to_ascii_lowercase().contains(&needle))
        .collect();
    if matches.is_empty() {
        return Err(format!("未在 {} 分区找到包含「{}」的记忆条目", target, needle));
    }
    if matches.len() > 1 {
        return Err(format!(
            "匹配到 {} 条记忆，请提供更精确的 match_text 或直接传入 entry_id",
            matches.len()
        ));
    }
    Ok(matches.into_iter().next().unwrap())
}

pub fn replace_memory_entry_by_match(
    conn: &Connection,
    target: &str,
    match_text: Option<&str>,
    entry_id: Option<i64>,
    new_content: &str,
) -> Result<AgentMemoryEntry, String> {
    let normalized_target = normalize_memory_target(target)?;
    let existing = find_memory_entry_for_tool(conn, normalized_target, match_text, entry_id)?;
    update_memory_entry(conn, existing.id, new_content)
}

pub fn remove_memory_entry_by_match(
    conn: &Connection,
    target: &str,
    match_text: Option<&str>,
    entry_id: Option<i64>,
) -> Result<AgentMemoryEntry, String> {
    let normalized_target = normalize_memory_target(target)?;
    let existing = find_memory_entry_for_tool(conn, normalized_target, match_text, entry_id)?;
    delete_memory_entry(conn, existing.id)?;
    Ok(existing)
}

pub fn agent_memory_dir() -> std::path::PathBuf {
    crate::app_paths::data_dir().join("agent_memory")
}

pub fn sync_memory_files_to_dir(conn: &Connection, dir: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("创建本地记忆目录失败: {}", e))?;
    let user_entries = query_memory_entries(conn, Some(MEMORY_TARGET_USER))?;
    let memory_entries = query_memory_entries(conn, Some(MEMORY_TARGET_MEMORY))?;
    let user_md = render_memory_markdown(MEMORY_TARGET_USER, &user_entries);
    let memory_md = render_memory_markdown(MEMORY_TARGET_MEMORY, &memory_entries);
    std::fs::write(dir.join("USER.md"), user_md.as_bytes())
        .map_err(|e| format!("写入 USER.md 失败: {}", e))?;
    std::fs::write(dir.join("MEMORY.md"), memory_md.as_bytes())
        .map_err(|e| format!("写入 MEMORY.md 失败: {}", e))?;
    Ok(())
}

pub fn get_agent_memory_snapshot(
    conn: &Connection,
    dir: &std::path::Path,
) -> Result<AgentMemorySnapshot, String> {
    let settings = get_agent_settings(conn)?;
    let user_entries = query_memory_entries(conn, Some(MEMORY_TARGET_USER))?;
    let memory_entries = query_memory_entries(conn, Some(MEMORY_TARGET_MEMORY))?;
    let user_used_chars = memory_used_chars(&user_entries);
    let memory_used_chars = memory_used_chars(&memory_entries);
    let user_markdown = render_memory_markdown(MEMORY_TARGET_USER, &user_entries);
    let memory_markdown = render_memory_markdown(MEMORY_TARGET_MEMORY, &memory_entries);
    Ok(AgentMemorySnapshot {
        memory_enabled: settings.memory_enabled,
        memory_dir: dir.to_string_lossy().to_string(),
        user_budget: MEMORY_USER_CHAR_BUDGET,
        memory_budget: MEMORY_NOTES_CHAR_BUDGET,
        user_used_chars,
        memory_used_chars,
        user_entries,
        memory_entries,
        user_markdown,
        memory_markdown,
    })
}

pub fn build_frozen_memory_prompt_block(conn: &Connection) -> Result<String, String> {
    let user_entries = query_memory_entries(conn, Some(MEMORY_TARGET_USER))?;
    let memory_entries = query_memory_entries(conn, Some(MEMORY_TARGET_MEMORY))?;
    if user_entries.is_empty() && memory_entries.is_empty() {
        return Ok(String::new());
    }
    let mut parts: Vec<String> = Vec::new();
    parts.push("以下是本轮会话启动时注入的本地长期记忆冻结快照（Hermes 风格，条目前的数字为 entry_id）：".to_string());
    if !user_entries.is_empty() {
        let user_lines = user_entries
            .iter()
            .map(|e| format!("- [#{}] {}", e.id, e.content))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("### 用户画像 (USER.md)\n{}", user_lines));
    }
    if !memory_entries.is_empty() {
        let note_lines = memory_entries
            .iter()
            .map(|e| format!("- [#{}] {}", e.id, e.content))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("### 工作区笔记 (MEMORY.md)\n{}", note_lines));
    }
    Ok(parts.join("\n\n"))
}

// ─── Pi Agent 风格上下文估算与迭代压缩（Compaction）──────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCompactionItem {
    pub id: i64,
    pub session_id: String,
    pub summary: String,
    pub first_kept_message_id: i64,
    pub compacted_message_count: usize,
    pub tokens_before: u32,
    pub tokens_after: u32,
    pub custom_instructions: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentContextStatus {
    pub estimated_tokens: u32,
    pub context_window: u32,
    pub reserve_tokens: u32,
    pub keep_recent_tokens: u32,
    pub threshold_tokens: u32,
    pub usage_percent: f64,
    pub active_message_count: usize,
    pub total_message_count: usize,
    pub compacted_message_count: usize,
    pub auto_compact: bool,
    pub needs_compaction: bool,
    pub latest_compaction: Option<AgentCompactionItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentCompactionResult {
    pub compaction: AgentCompactionItem,
    pub status: AgentContextStatus,
}

pub fn estimate_text_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    let mut non_ascii = 0usize;
    let mut ascii_bytes = 0usize;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii += 1;
        }
    }
    let ascii_tokens = ascii_bytes.div_ceil(4);
    (non_ascii + ascii_tokens).max(1) as u32
}

pub fn effective_threshold_tokens(context_window: u32, reserve_tokens: u32) -> u32 {
    let cw = normalize_context_window(context_window);
    let effective_reserve = normalize_reserve_tokens(reserve_tokens).min(cw / 2);
    cw.saturating_sub(effective_reserve).max(2_048)
}

pub fn query_latest_compaction(conn: &Connection) -> Result<Option<AgentCompactionItem>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT id, session_id, summary, first_kept_message_id, compacted_message_count,
                    tokens_before, tokens_after, custom_instructions, created_at
             FROM agent_compactions
             WHERE session_id = 'default'
             ORDER BY id DESC
             LIMIT 1",
        )
        .map_err(|e| e.to_string())?;
    let mut rows = stmt
        .query_map([], |row| {
            Ok(AgentCompactionItem {
                id: row.get(0)?,
                session_id: row.get(1)?,
                summary: row.get(2)?,
                first_kept_message_id: row.get(3)?,
                compacted_message_count: usize::try_from(row.get::<_, i64>(4)?.max(0)).unwrap_or(0),
                tokens_before: u32::try_from(row.get::<_, i64>(5)?.max(0)).unwrap_or(0),
                tokens_after: u32::try_from(row.get::<_, i64>(6)?.max(0)).unwrap_or(0),
                custom_instructions: row.get(7)?,
                created_at: row.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?;
    match rows.next() {
        Some(res) => res.map(Some).map_err(|e| e.to_string()),
        None => Ok(None),
    }
}

fn split_messages_by_compaction(
    all_msgs: Vec<AgentMessageItem>,
    latest: Option<&AgentCompactionItem>,
) -> (Vec<AgentMessageItem>, Vec<AgentMessageItem>) {
    let Some(comp) = latest else {
        return (Vec::new(), all_msgs);
    };
    let mut compacted = Vec::new();
    let mut active = Vec::new();
    for m in all_msgs {
        if m.id < comp.first_kept_message_id {
            compacted.push(m);
        } else {
            active.push(m);
        }
    }
    (compacted, active)
}

fn estimate_context_tokens_breakdown(
    system_prompt: &str,
    active_msgs: &[AgentMessageItem],
) -> u32 {
    const TOOL_DEFS_OVERHEAD_TOKENS: u32 = 950;
    let sys_tokens = estimate_text_tokens(system_prompt);
    let msg_tokens: u32 = active_msgs
        .iter()
        .map(|m| estimate_text_tokens(&m.content) + 8)
        .sum();
    sys_tokens + TOOL_DEFS_OVERHEAD_TOKENS + msg_tokens
}

pub fn compute_agent_context_status(
    conn: &Connection,
    settings: &AgentSettingsView,
) -> Result<AgentContextStatus, String> {
    let all_msgs = query_agent_messages(conn)?;
    let total_message_count = all_msgs.len();
    let latest_compaction = query_latest_compaction(conn)?;
    let (compacted_msgs, active_msgs) =
        split_messages_by_compaction(all_msgs, latest_compaction.as_ref());

    let today_str = assets_db::today_local().format("%Y-%m-%d").to_string();
    let fx_rate = current_usd_cny_rate(conn);
    let frozen_memory = if settings.memory_enabled {
        build_frozen_memory_prompt_block(conn)?
    } else {
        String::new()
    };
    let sys_prompt = build_agent_system_prompt(
        &today_str,
        fx_rate,
        settings.memory_enabled,
        &frozen_memory,
        &settings.custom_system_prompt,
        latest_compaction.as_ref().map(|c| c.summary.as_str()),
    );

    let estimated_tokens = estimate_context_tokens_breakdown(&sys_prompt, &active_msgs);
    let threshold_tokens =
        effective_threshold_tokens(settings.context_window, settings.reserve_tokens);
    let cw = normalize_context_window(settings.context_window).max(1) as f64;
    let usage_percent = ((estimated_tokens as f64 / cw) * 1000.0).round() / 10.0;
    let needs_compaction = active_msgs.len() >= 2 && estimated_tokens > threshold_tokens;

    Ok(AgentContextStatus {
        estimated_tokens,
        context_window: normalize_context_window(settings.context_window),
        reserve_tokens: normalize_reserve_tokens(settings.reserve_tokens),
        keep_recent_tokens: normalize_keep_recent_tokens(settings.keep_recent_tokens),
        threshold_tokens,
        usage_percent,
        active_message_count: active_msgs.len(),
        total_message_count,
        compacted_message_count: compacted_msgs.len(),
        auto_compact: settings.auto_compact,
        needs_compaction,
        latest_compaction,
    })
}

const COMPACTION_TRANSCRIPT_MAX_CHARS: usize = 60_000;

/// Pi Agent 切分点算法：从末尾向回累计 keep_recent_tokens，确保切分点严格落在 user 消息边界（index >= 1）
pub fn select_compaction_cut_index(
    active_msgs: &[AgentMessageItem],
    keep_recent_tokens: u32,
    threshold_tokens: u32,
    force_manual: bool,
) -> Option<usize> {
    let _ = force_manual;
    if active_msgs.len() < 2 {
        return None;
    }
    let keep_budget = normalize_keep_recent_tokens(keep_recent_tokens)
        .min((threshold_tokens / 2).max(512))
        .max(512);

    let mut accumulated: u32 = 0;
    let mut cut_idx = active_msgs.len();
    for idx in (0..active_msgs.len()).rev() {
        let msg_tokens = estimate_text_tokens(&active_msgs[idx].content) + 8;
        if accumulated > 0 && accumulated.saturating_add(msg_tokens) > keep_budget {
            break;
        }
        accumulated = accumulated.saturating_add(msg_tokens);
        cut_idx = idx;
    }

    if cut_idx == 0 {
        let fallback_keep = if active_msgs.len() >= 4 { 2 } else { 1 };
        cut_idx = active_msgs.len().saturating_sub(fallback_keep);
    }

    if cut_idx >= active_msgs.len() {
        cut_idx = active_msgs.len() - 1;
    }

    // 严格对齐到 index >= 1 的 user 消息边界，避免保留孤立的 assistant 回复却失去对应问题
    if active_msgs[cut_idx].role != "user" {
        if let Some(rel) = active_msgs[cut_idx..]
            .iter()
            .position(|m| m.role == "user")
        {
            cut_idx += rel;
        } else {
            let prev = active_msgs[1..cut_idx]
                .iter()
                .rposition(|m| m.role == "user")?;
            cut_idx = 1 + prev;
        }
    }

    (cut_idx >= 1 && cut_idx < active_msgs.len() && active_msgs[cut_idx].role == "user")
        .then_some(cut_idx)
}

#[cfg(test)]
pub fn build_compaction_prompt(
    previous_summary: Option<&str>,
    to_compact: &[AgentMessageItem],
    custom_instructions: Option<&str>,
) -> Vec<Value> {
    compaction_prompt_with_prefix(previous_summary, to_compact, custom_instructions).0
}

/// 候选区间的右端已对齐下一轮用户消息。请求与实际归档条数必须来自同一次序列化。
fn compaction_prompt_with_prefix(
    previous_summary: Option<&str>,
    to_compact: &[AgentMessageItem],
    custom_instructions: Option<&str>,
) -> (Vec<Value>, usize) {
    let mut transcript = String::new();
    let mut remaining = COMPACTION_TRANSCRIPT_MAX_CHARS;
    let mut prefix_len = 0;
    let mut complete_bytes = 0;
    for (idx, m) in to_compact.iter().enumerate() {
        let role_label = if m.role == "user" { "用户" } else { "助手" };
        let mut entry = format!("### [{} #{}]\n{}\n", role_label, m.id, m.content);
        if !m.proposals.is_empty() {
            let prop_notes: Vec<String> = m
                .proposals
                .iter()
                .map(|p| format!("{}（{}）", p.target_label, p.status))
                .collect();
            entry.push_str(&format!("关联提案：{}\n", prop_notes.join("；")));
        }
        entry.push('\n');
        let entry_chars = entry.chars().count();
        if entry_chars > remaining {
            break;
        }
        remaining -= entry_chars;
        transcript.push_str(&entry);
        if to_compact.get(idx + 1).is_none_or(|next| next.role == "user") {
            prefix_len = idx + 1;
            complete_bytes = transcript.len();
        }
    }
    // 只回退到完整轮次末尾记录的 UTF-8 字节边界，不裁剪正文。
    transcript.truncate(complete_bytes);
    if prefix_len == 0 {
        return (Vec::new(), 0);
    }

    let mut user_blocks: Vec<String> = Vec::new();
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        user_blocks.push(format!(
            "## 既有压缩摘要（请在此基础上增量合并，保留仍有效的事实与 ID）\n{}",
            prev
        ));
    }
    user_blocks.push(format!("## 需要归档压缩的历史对话\n{}", transcript));

    if let Some(inst) = custom_instructions.map(str::trim).filter(|s| !s.is_empty()) {
        user_blocks.push(format!("## 本次压缩补充聚焦要求\n{}", inst));
    }

    let messages = vec![
        json!({
            "role": "system",
            "content": "你是上下文压缩器，负责把多轮历史对话提炼为高信息密度的结构化交接摘要（中文）。
严格使用以下 5 个 Markdown 标题输出，保留所有关键实体名称、资产 ID、金额（CNY/USD）、日期、状态和待办约束，以便后续对话无缝接力：
## 目标与关注点
## 关键约束与偏好
## 已查证事实与进展
## 提案与决策记录
## 待办与下一步

安全禁令：摘要中绝对不得编造或记录任何密码、2FA 密钥、接码链接、卡号/CVV、OAuth 令牌或 SSH 私钥。如果历史对话已为空或某章节无内容，简写「无」。"
        }),
        json!({
            "role": "user",
            "content": user_blocks.join("\n\n"),
        }),
    ];
    (messages, prefix_len)
}

/// 压缩请求的输出上限：当用户显式设置 max_tokens == 0（交由推理模型/服务端自动决定上限）时不强行覆盖
fn compaction_max_tokens_override(cfg: &LoadedAgentConfig) -> Option<u32> {
    if cfg.max_tokens == 0 {
        None
    } else {
        let summary_cap = (cfg.reserve_tokens / 2).clamp(1_024, 4_096);
        Some(cfg.max_tokens.min(summary_cap).max(256))
    }
}

// 每次网络唤醒前后核对原代际；无回包时也能及时丢弃旧请求。读许可不跨网络等待。
async fn await_agent_generation<T>(
    generation: u64,
    fut: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let mut fut = std::pin::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    std::future::poll_fn(|cx| {
        drop(crate::commands::account_operation(generation)?);
        let result = fut.as_mut().poll(cx);
        drop(crate::commands::account_operation(generation)?);
        if result.is_pending() {
            while ticker.poll_tick(cx).is_ready() {}
        }
        result
    })
    .await
}

async fn await_with_cancel<T>(
    fut: impl std::future::Future<Output = Result<T, String>>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<T, String> {
    let Some(flag) = cancel_flag else {
        return fut.await;
    };
    if flag.load(Ordering::SeqCst) {
        return Err("已手动停止生成".to_string());
    }
    let mut fut = std::pin::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    std::future::poll_fn(|cx| {
        if flag.load(Ordering::SeqCst) {
            return std::task::Poll::Ready(Err("已手动停止生成".to_string()));
        }
        if let std::task::Poll::Ready(res) = fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(res);
        }
        while ticker.poll_tick(cx).is_ready() {
            if flag.load(Ordering::SeqCst) {
                return std::task::Poll::Ready(Err("已手动停止生成".to_string()));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

#[cfg(test)]
fn persist_compaction_checked(
    conn: &Connection,
    prev_compaction_id: Option<i64>,
    first_kept_message_id: i64,
    summary_text: &str,
    tokens_before: u32,
    custom_clean: Option<&str>,
) -> Result<AgentCompactionResult, String> {
    persist_compaction_with_cancel(
        conn, prev_compaction_id, first_kept_message_id, summary_text, tokens_before, custom_clean, None,
    )
}

fn persist_compaction_with_cancel(
    conn: &Connection,
    prev_compaction_id: Option<i64>,
    first_kept_message_id: i64,
    summary_text: &str,
    tokens_before: u32,
    custom_clean: Option<&str>,
    cancel_flag: Option<&AtomicBool>,
) -> Result<AgentCompactionResult, String> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("开启压缩写入事务失败: {}", e))?;

    let kept_exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_messages WHERE session_id = 'default' AND id = ?1)",
            [first_kept_message_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !kept_exists {
        return Err("会话已清空或消息已变更，已放弃写入过期压缩摘要".to_string());
    }

    let current_latest_id = query_latest_compaction(&tx)?.map(|c| c.id);
    if current_latest_id != prev_compaction_id {
        return Err("检测到并发上下文压缩已完成，已放弃重复写入".to_string());
    }

    let total_compacted: i64 = tx
        .query_row(
            "SELECT COUNT(1) FROM agent_messages WHERE session_id = 'default' AND id < ?1",
            [first_kept_message_id],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;

    tx.execute(
        "INSERT INTO agent_compactions
         (session_id, summary, first_kept_message_id, compacted_message_count, tokens_before, tokens_after, custom_instructions)
         VALUES ('default', ?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            summary_text,
            first_kept_message_id,
            total_compacted,
            tokens_before as i64,
            0i64,
            custom_clean,
        ],
    )
    .map_err(|e| e.to_string())?;
    let compaction_id = tx.last_insert_rowid();

    let settings = get_agent_settings(&tx)?;
    let updated_status = compute_agent_context_status(&tx, &settings)?;
    tx.execute(
        "UPDATE agent_compactions SET tokens_after = ?1 WHERE id = ?2",
        params![updated_status.estimated_tokens as i64, compaction_id],
    )
    .map_err(|e| e.to_string())?;

    // 等待数据库锁或重算上下文期间也可能被取消，此时丢弃整个事务。
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("已手动停止生成".to_string());
    }
    tx.commit().map_err(|e| format!("提交压缩事务失败: {}", e))?;

    let settings = get_agent_settings(conn)?;
    let refreshed_status = compute_agent_context_status(conn, &settings)?;
    let compaction = query_latest_compaction(conn)?
        .ok_or_else(|| "读取刚保存的压缩摘要失败".to_string())?;

    Ok(AgentCompactionResult {
        compaction,
        status: refreshed_status,
    })
}

// 压缩必须整份有效，不能把拒答或错误分段里的 text 当成交接摘要。
fn validate_compaction_response(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(fields) => {
            check_agent_payload(value)?;
            let refused = match fields.get("refusal") {
                None | Some(Value::Null | Value::Bool(false)) => false,
                Some(Value::String(s)) => !s.trim().is_empty(),
                _ => true,
            };
            let invalid_type = fields.get("type").and_then(Value::as_str).is_some_and(|kind| {
                matches!(kind.trim().to_ascii_lowercase().as_str(), "refusal" | "error")
            });
            if refused || invalid_type || fields.get("finish_reason").is_some_and(|v| v != "stop") {
                return Err("模型压缩失败、被拒绝或输出不完整，未归档任何消息".to_string());
            }
            fields.values().try_for_each(validate_compaction_response)
        }
        Value::Array(items) => items.iter().try_for_each(validate_compaction_response),
        _ => Ok(()),
    }
}

pub async fn compact_agent_context(
    db: &crate::database::Database,
    generation: u64,
    cfg: &LoadedAgentConfig,
    custom_instructions: Option<&str>,
    force_manual: bool,
    cancel_flag: Option<&AtomicBool>,
) -> Result<AgentCompactionResult, String> {
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("已手动停止生成".to_string());
    }

    let custom_clean = custom_instructions
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(500).collect::<String>());

    let (prev_compaction_id, compact_messages, first_kept_message_id, tokens_before) = {
        let conn = crate::commands::account_connection(db, generation)?;
        let settings = get_agent_settings(&conn)?;
        let status = compute_agent_context_status(&conn, &settings)?;
        let all_msgs = query_agent_messages(&conn)?;
        let latest = query_latest_compaction(&conn)?;
        let (_, active_msgs) = split_messages_by_compaction(all_msgs, latest.as_ref());

        let Some(cut_idx) = select_compaction_cut_index(
            &active_msgs,
            cfg.keep_recent_tokens,
            status.threshold_tokens,
            force_manual,
        ) else {
            return Err("当前可压缩的活跃对话轮次不足（至少需要 2 轮对话），暂无需压缩".to_string());
        };

        let (messages, prefix_len) = compaction_prompt_with_prefix(
            latest.as_ref().map(|c| c.summary.as_str()),
            &active_msgs[..cut_idx],
            custom_clean.as_deref(),
        );
        if prefix_len == 0 {
            return Err(format!(
                "最早一轮活跃对话超过压缩输入上限（{} 字符），未归档任何消息",
                COMPACTION_TRANSCRIPT_MAX_CHARS
            ));
        }
        (
            latest.as_ref().map(|c| c.id),
            messages,
            active_msgs[prefix_len].id,
            status.estimated_tokens,
        )
    };

    let mut compact_cfg = cfg.clone();
    compact_cfg.temperature = 0.1;
    let max_override = compaction_max_tokens_override(cfg);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "初始化 AI 接口客户端失败".to_string())?;

    let request = call_chat_completions(&client, &compact_cfg, &compact_messages, false, max_override);
    let resp = await_agent_generation(generation, await_with_cancel(request, cancel_flag))
    .await?;

    if cancel_flag.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Err("已手动停止生成".to_string());
    }

    validate_compaction_response(&resp)?;
    let message = resp.pointer("/choices/0/message").ok_or("模型未返回压缩摘要")?;
    let summary_text = extract_delta_content(message)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "模型未返回有效的压缩摘要内容".to_string())?;

    let conn = crate::commands::account_connection(db, generation)?;
    persist_compaction_with_cancel(
        &conn,
        prev_compaction_id,
        first_kept_message_id,
        &summary_text,
        tokens_before,
        custom_clean.as_deref(),
        cancel_flag,
    )
}

pub fn active_history_messages(
    conn: &Connection,
) -> Result<(Option<AgentCompactionItem>, Vec<Value>), String> {
    let all = query_agent_messages(conn)?;
    let latest = query_latest_compaction(conn)?;
    let (_, active) = split_messages_by_compaction(all, latest.as_ref());
    let history = active
        .into_iter()
        .filter(|m| m.role == "user" || m.role == "assistant")
        .map(|m| json!({ "role": m.role, "content": m.content }))
        .collect();
    Ok((latest, history))
}

pub fn insert_agent_message(
    conn: &Connection,
    role: &str,
    content: &str,
    proposals: &[AgentProposal],
) -> Result<AgentMessageItem, String> {
    let proposals_json = if proposals.is_empty() {
        None
    } else {
        Some(serde_json::to_string(proposals).map_err(|e| e.to_string())?)
    };
    conn.execute(
        "INSERT INTO agent_messages (session_id, role, content, proposals_json)
         VALUES ('default', ?1, ?2, ?3)",
        params![role, content, proposals_json],
    )
    .map_err(|e| e.to_string())?;
    let id = conn.last_insert_rowid();
    conn.query_row(
        "SELECT id, session_id, role, content, proposals_json, created_at
         FROM agent_messages WHERE id = ?1",
        [id],
        |row| {
            let raw: Option<String> = row.get(4)?;
            let parsed = raw
                .and_then(|s| serde_json::from_str::<Vec<AgentProposal>>(&s).ok())
                .unwrap_or_default();
            Ok(AgentMessageItem {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                proposals: parsed,
                created_at: row.get(5)?,
            })
        },
    )
    .map_err(|e| e.to_string())
}

fn load_message_with_proposals(conn: &Connection, message_id: i64) -> Result<AgentMessageItem, String> {
    conn.query_row(
        "SELECT id, session_id, role, content, proposals_json, created_at
         FROM agent_messages WHERE id = ?1",
        [message_id],
        |row| {
            let raw: Option<String> = row.get(4)?;
            let parsed = raw
                .and_then(|s| serde_json::from_str::<Vec<AgentProposal>>(&s).ok())
                .unwrap_or_default();
            Ok(AgentMessageItem {
                id: row.get(0)?,
                session_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                proposals: parsed,
                created_at: row.get(5)?,
            })
        },
    )
    .map_err(|_| "对话消息不存在".to_string())
}

fn execute_allowed_patch_in_tx(
    tx: &rusqlite::Transaction<'_>,
    asset_kind: &str,
    asset_id: i64,
    patch: &Map<String, Value>,
) -> Result<(), String> {
    if asset_kind == "google" {
        for (key, val) in patch {
            if !ALLOWED_PATCH_FIELDS.contains(&key.as_str()) {
                return Err(format!("拒绝写入未授权字段：{}", key));
            }
            let column = match key.as_str() {
                "group_name" | "status" | "country" | "reg_year" | "remark" => key.as_str(),
                _ => return Err(format!("字段 {} 不适用于谷歌账号", key)),
            };
            let select_sql = format!(
                "SELECT {} FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
                column
            );
            let before_val: Option<String> = tx
                .query_row(&select_sql, [asset_id], |r| r.get(0))
                .optional()
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "目标谷歌账号已不存在或位于回收站中，无法写入".to_string())?;
            let after_val: Option<String> = match val {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                _ => return Err(format!("字段 {} 值类型不合法", key)),
            };
            let sql = format!(
                "UPDATE accounts SET {} = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2 AND deleted_at IS NULL",
                column
            );
            let changed = tx
                .execute(&sql, params![after_val, asset_id])
                .map_err(|e| format!("更新字段失败: {}", e))?;
            if changed == 0 {
                return Err("目标谷歌账号已不存在，无法写入".to_string());
            }
            if before_val != after_val {
                tx.execute(
                    "INSERT INTO account_history (account_id, field_name, old_value, new_value)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![asset_id, column, before_val, after_val],
                )
                .map_err(|e| format!("记录账号变更历史失败: {}", e))?;
                if column == "status" {
                    database::mark_manual_status_lock_in_tx(tx, asset_id);
                }
            }
        }
        return Ok(());
    }

    let table = match asset_kind {
        "server" => "servers",
        "domain" => "domains",
        "ai" => "ai_subscriptions",
        "card" => "payment_cards",
        other => return Err(format!("不支持的资产类型：{}", other)),
    };

    for (key, val) in patch {
        if !ALLOWED_PATCH_FIELDS.contains(&key.as_str()) {
            return Err(format!("拒绝写入未授权字段：{}", key));
        }
        let column = match (table, key.as_str()) {
            ("servers", "billing_amount" | "billing_currency" | "billing_cycle" | "expires_at" | "notes" | "tags") => key.as_str(),
            ("domains", "billing_amount" | "billing_currency" | "billing_cycle" | "expires_at" | "notes" | "tags") => key.as_str(),
            ("ai_subscriptions", "billing_amount" | "billing_currency" | "billing_cycle" | "renews_at" | "notes" | "tags") => key.as_str(),
            ("payment_cards", "billing_amount" | "billing_currency" | "billing_cycle" | "expires_at" | "tags") => key.as_str(),
            _ => return Err(format!("字段 {} 不适用于资产类型 {}", key, asset_kind)),
        };

        let sql = format!(
            "UPDATE {} SET {} = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2",
            table, column
        );
        let changed = match val {
            Value::Null => tx.execute(&sql, params![Option::<String>::None, asset_id]),
            Value::Number(n) => tx.execute(&sql, params![n.as_f64(), asset_id]),
            Value::String(s) => tx.execute(&sql, params![s, asset_id]),
            _ => return Err(format!("字段 {} 值类型不合法", key)),
        }
        .map_err(|e| format!("更新字段失败: {}", e))?;
        if changed == 0 {
            return Err("目标资产已不存在，无法写入".to_string());
        }
    }
    Ok(())
}

fn read_baseline_row(
    conn: &Connection,
    table: &str,
    columns: &[&str],
    id: i64,
    in_recycle_bin: bool,
) -> Result<Option<Vec<Value>>, String> {
    let scope = match (table, in_recycle_bin) {
        ("accounts", true) => " AND deleted_at IS NOT NULL",
        ("accounts", false) => " AND deleted_at IS NULL",
        _ => "",
    };
    let sql = format!("SELECT {} FROM {} WHERE id = ?1{}", columns.join(", "), table, scope);
    conn.query_row(&sql, [id], |row| {
        (0..columns.len())
            .map(|i| {
                Ok(match row.get_ref(i)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(n) => json!(n.to_string()),
                    ValueRef::Text(raw) | ValueRef::Blob(raw) => json!(String::from_utf8_lossy(raw)),
                })
            })
            .collect()
    })
    .optional()
    .map_err(|e| e.to_string())
}

fn rename_scope_diff(before: &str, after: &str, count: usize) -> AgentProposalDiffRow {
    AgentProposalDiffRow {
        field: "affected_accounts".to_string(),
        label: "同步更新账号数".to_string(),
        before: json!(format!("{} 个（{}）", count, before)),
        after: json!(format!("{} 个（{}）", count, after)),
    }
}

/// 与分类改名、删除同步标签的范围一致，只考虑正常列表，并保留含空格的正式名称。
fn active_category_members(conn: &Connection, name: &str) -> Result<Vec<i64>, String> {
    let name = name.to_lowercase();
    let known_lower = assets_db::load_known_category_names_lower(conn)?;
    let mut stmt = conn
        .prepare("SELECT id, group_name FROM accounts WHERE deleted_at IS NULL AND group_name IS NOT NULL")
        .map_err(|e| e.to_string())?;
    let accounts = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| e.to_string())?;
    let mut members = Vec::new();
    for account in accounts {
        let (id, raw) = account.map_err(|e| e.to_string())?;
        if assets_db::split_group_name_values(&raw, &known_lower)
            .iter()
            .any(|g| g.to_lowercase() == name)
        {
            members.push(id);
        }
    }
    Ok(members)
}

/// 目标已不存在，或不在提案要求的正常列表 / 回收站中时返回 None。只取归属字段和提案要改的字段，无关字段变化不影响执行。
fn capture_proposal_baseline(
    conn: &Connection,
    kind: &str,
    payload: &Value,
) -> Result<Option<AgentProposalBaseline>, String> {
    let read_id = |key: &str| {
        payload
            .get(key)
            .and_then(|v| v.as_i64())
            .ok_or_else(|| format!("提案缺少 {}", key))
    };
    let mut member_ids = Vec::new();
    let mut rows = Vec::new();
    match kind {
        "update_asset" => {
            let (table, owner) = match payload.get("asset_kind").and_then(|v| v.as_str()) {
                Some("google") => ("accounts", "email"),
                Some("server") => ("servers", "name"),
                Some("domain") => ("domains", "name"),
                Some("ai") => ("ai_subscriptions", "name"),
                Some("card") => ("payment_cards", "name"),
                _ => return Err("提案资产类型不合法".to_string()),
            };
            let patch = payload
                .get("patch")
                .and_then(|v| v.as_object())
                .ok_or_else(|| "提案缺少 patch".to_string())?;
            let mut columns = vec![owner, "created_at"];
            for key in patch.keys() {
                if !ALLOWED_PATCH_FIELDS.contains(&key.as_str()) {
                    return Err(format!("拒绝写入未授权字段：{}", key));
                }
                columns.push(key);
            }
            let Some(row) = read_baseline_row(conn, table, &columns, read_id("asset_id")?, false)? else {
                return Ok(None);
            };
            rows.push(row);
        }
        "update_account_category" | "delete_account_category" => {
            let mut columns = vec!["name", "created_at"];
            if kind == "update_account_category" {
                columns.extend(["color", "sort_order"].into_iter().filter(|key| payload.get(*key).is_some()));
            }
            let category_id = read_id("category_id")?;
            let Some(row) = read_baseline_row(conn, "account_categories", &columns, category_id, false)? else {
                return Ok(None);
            };
            let Some(name) = row.first().and_then(Value::as_str) else {
                return Ok(None);
            };
            let target = payload.get("name").and_then(Value::as_str);
            if kind == "delete_account_category" {
                // 旧版可能已把删除依据刷新成改名后的对象，仍须核对卡片原名。
                if target != Some(name) {
                    return Ok(None);
                }
                member_ids = active_category_members(conn, name)?;
            } else if target.is_some() {
                // 改名绑定完整成员集合，包括只改大小写。空集合也入摘要，区别于无依据的旧卡。
                member_ids = active_category_members(conn, name)?;
                member_ids.sort_unstable();
                rows.push(vec![json!("rename_members"), json!(member_ids)]);
            }
            rows.push(row);
        }
        "move_accounts_group" => {
            let account_ids = payload
                .get("account_ids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 account_ids".to_string())?;
            let strict = payload.get("mode").and_then(|v| v.as_str()) == Some("replace");
            let targets: Vec<String> = payload
                .get("groups")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 groups".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect();
            // 同批的新建分组提案可能先执行，含空格的目标分组在登记前后须得到相同的拆分结果。
            let mut known_lower = assets_db::load_known_category_names_lower(conn)?;
            known_lower.extend(targets.iter().cloned());
            for id in account_ids.iter().filter_map(|v| v.as_i64()) {
                let Some(mut row) =
                    read_baseline_row(conn, "accounts", &["email", "created_at", "group_name"], id, false)?
                else {
                    return Ok(None);
                };
                if !strict {
                    let current: HashSet<String> = row
                        .pop()
                        .as_ref()
                        .and_then(|v| v.as_str())
                        .map(|raw| assets_db::split_group_name_values(raw, &known_lower))
                        .unwrap_or_default()
                        .iter()
                        .map(|g| g.to_lowercase())
                        .collect();
                    row.extend(targets.iter().map(|g| json!(current.contains(g))));
                }
                rows.push(row);
            }
        }
        "update_reminder" | "complete_reminder" | "reopen_reminder" | "delete_reminder" => {
            let mut columns = vec!["title", "created_at"];
            match kind {
                "update_reminder" => columns.extend(
                    ["due_at", "repeat", "lead_days", "note"]
                        .into_iter()
                        .filter(|key| payload.get(*key).is_some()),
                ),
                "delete_reminder" => columns.extend(["note", "due_at", "repeat", "lead_days", "done"]),
                "complete_reminder" => columns.extend(["done", "repeat", "due_at"]),
                _ => columns.push("done"),
            }
            let Some(mut row) = read_baseline_row(conn, "reminders", &columns, read_id("reminder_id")?, false)? else {
                return Ok(None);
            };
            // 单次提醒完成时只置完成状态，到期日仅在重复提醒顺延时参与计算。
            if kind == "complete_reminder" && row.get(3).and_then(|v| v.as_str()) == Some("none") {
                row.pop();
            }
            rows.push(row);
        }
        "soft_delete_accounts" | "restore_accounts" => {
            let restoring = kind == "restore_accounts";
            let account_ids = payload
                .get("account_ids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 account_ids".to_string())?;
            for id in account_ids.iter().filter_map(|v| v.as_i64()) {
                let Some(row) =
                    read_baseline_row(conn, "accounts", &["email", "created_at", "deleted_at"], id, restoring)?
                else {
                    return Ok(None);
                };
                rows.push(row);
            }
        }
        other => return Err(format!("未知提案类型：{}", other)),
    }

    // 目标名绑定正式分类 ID；不存在也是依据，不能把外部新建当成同批建组。
    // 仅在本地摘要追加稳定排序的行，旧版缺少目标依据的卡片自然失效。
    if let Some((_, _, targets)) = proposal_group_change(kind, payload) {
        if !targets.is_empty() {
            let mut names: Vec<_> = targets.into_iter().collect();
            names.sort_unstable();
            let mut categories = HashMap::new();
            for category in assets_db::query_account_categories(conn)? {
                let key = category.name.to_lowercase();
                if names.binary_search(&key).is_ok() && categories.insert(key, category.id).is_some() {
                    return Ok(None); // 大小写折叠后不唯一，无法确认对象
                }
            }
            for name in names {
                rows.push(vec![json!("category"), json!(name), json!(categories.get(&name))]);
            }
        }
    }
    let raw = serde_json::to_vec(&rows).map_err(|e| e.to_string())?;
    let digest = Sha256::digest(&raw).iter().map(|byte| format!("{:02x}", byte)).collect();
    Ok(Some(AgentProposalBaseline { digest, member_ids }))
}

fn is_proposal_stale(conn: &Connection, proposal: &AgentProposal) -> Result<bool, String> {
    if matches!(proposal.kind.as_str(), "create_reminder" | "create_account_category") {
        return Ok(false);
    }
    // 先取当前值再看有无基线：未知类型须在此报错，不能因缺少基线被标成已失效。
    let current = capture_proposal_baseline(conn, &proposal.kind, &proposal.payload)?;
    let (Some(saved), Some(current)) = (&proposal.baseline, current) else {
        return Ok(true);
    };
    if current.digest != saved.digest {
        return Ok(true);
    }
    // 删除只允许范围收缩；改名需集合完全一致，后续冲突判断可直接复用已核对的成员。
    if proposal.kind == "delete_account_category" {
        let allowed: HashSet<_> = saved.member_ids.iter().copied().collect();
        return Ok(current.member_ids.iter().any(|id| !allowed.contains(id)));
    }
    Ok(current.member_ids != saved.member_ids)
}

/// 本条执行后，其余未失效且不矛盾的提案能否按新数据重新记录依据。
/// 完成、重开、删除提醒后不刷新，避免同一重复提醒被多次顺延。
fn can_rebase(executed_kind: &str, other_kind: &str) -> bool {
    let is_asset_kind = |kind: &str| {
        matches!(
            kind,
            "update_asset" | "update_account_category" | "delete_account_category" | "move_accounts_group"
        )
    };
    (is_asset_kind(executed_kind) && is_asset_kind(other_kind))
        || (executed_kind == "create_account_category" && matches!(other_kind, "move_accounts_group" | "update_asset"))
        || (executed_kind == "update_reminder"
            && matches!(
                other_kind,
                "update_reminder" | "complete_reminder" | "reopen_reminder" | "delete_reminder"
            ))
}

/// 提案直接改写的目标与字段取值。
fn proposal_field_changes(proposal: &AgentProposal) -> Option<(String, &Map<String, Value>)> {
    let payload = &proposal.payload;
    match proposal.kind.as_str() {
        "update_asset" => Some((
            format!("{}:{}", payload.get("asset_kind")?.as_str()?, payload.get("asset_id")?.as_i64()?),
            payload.get("patch")?.as_object()?,
        )),
        "update_account_category" => Some((
            format!("category:{}", payload.get("category_id")?.as_i64()?),
            payload.as_object()?,
        )),
        "update_reminder" => Some((
            format!("reminder:{}", payload.get("reminder_id")?.as_i64()?),
            payload.as_object()?,
        )),
        _ => None,
    }
}

/// 提案对账号分组的改动：账号、模式、小写分组名。
fn proposal_group_change<'a>(kind: &str, payload: &'a Value) -> Option<(HashSet<i64>, &'a str, HashSet<String>)> {
    match kind {
        "move_accounts_group" => Some((
            payload.get("account_ids")?.as_array()?.iter().filter_map(|v| v.as_i64()).collect(),
            payload.get("mode")?.as_str()?,
            payload
                .get("groups")?
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect(),
        )),
        "update_asset" if payload.get("asset_kind")?.as_str()? == "google" => Some((
            HashSet::from([payload.get("asset_id")?.as_i64()?]),
            "replace",
            payload
                .pointer("/patch/group_name")?
                .as_str()
                .unwrap_or("")
                .split('\n')
                .map(|g| g.trim().to_lowercase())
                .filter(|g| !g.is_empty())
                .collect(),
        )),
        _ => None,
    }
}

/// 后执行的 other 是否会撤销或否定 executed 的结果。判断区分先后：先整体设置再追加其他分组不算矛盾。
fn proposals_conflict(
    executed: &AgentProposal,
    category_before: Option<&str>,
    other: &AgentProposal,
) -> bool {
    // 改名（包括仅改大小写）与删除同一分类互斥，不以改名后的文字替换删除授权。
    if matches!(
        (executed.kind.as_str(), other.kind.as_str()),
        ("update_account_category", "delete_account_category") | ("delete_account_category", "update_account_category")
    ) && executed.payload.get("category_id") == other.payload.get("category_id")
        && executed.payload.get("name").is_some()
        && other.payload.get("name").is_some()
    {
        return true;
    }
    if let (Some((done_target, done)), Some((target, next))) =
        (proposal_field_changes(executed), proposal_field_changes(other))
    {
        // group_name 由下方按分组集合比较，不受顺序和大小写影响。
        if done_target == target
            && done
                .iter()
                .any(|(k, v)| k != "group_name" && next.get(k).is_some_and(|n| n != v))
        {
            return true;
        }
    }

    let done_change = proposal_group_change(&executed.kind, &executed.payload);
    if other.kind == "delete_account_category" {
        let Some(name) = other.payload.get("name").and_then(|v| v.as_str()) else {
            return false;
        };
        return done_change
            .is_some_and(|(_, mode, groups)| mode != "remove" && groups.contains(&name.to_lowercase()));
    }

    let Some((ids, mode, groups)) = proposal_group_change(&other.kind, &other.payload) else {
        return false;
    };
    if let Some((done_ids, done_mode, done_groups)) = done_change {
        return !ids.is_disjoint(&done_ids)
            && match (done_mode, mode) {
                ("replace", "replace") => groups != done_groups,
                ("add", "replace") => !done_groups.is_subset(&groups),
                ("replace" | "add", "remove") | ("remove", "add" | "replace") => {
                    !groups.is_disjoint(&done_groups)
                }
                _ => false,
            };
    }

    let Some(before) = category_before.filter(|name| groups.contains(*name)) else {
        return false;
    };
    let renamed = executed
        .payload
        .get("name")
        .and_then(|v| v.as_str())
        .is_some_and(|name| name.to_lowercase() != before);
    // 旧名失去原身份；即使稍后同名重建，也不再是这张卡片的目标。
    executed.kind == "delete_account_category" || renamed
}

fn commit_proposal_status(
    conn: &Connection,
    tx: rusqlite::Transaction<'_>,
    mut msg: AgentMessageItem,
    idx: usize,
    status: &str,
) -> Result<AgentMessageItem, String> {
    msg.proposals[idx].status = status.to_string();
    let next_json = serde_json::to_string(&msg.proposals).map_err(|e| e.to_string())?;
    tx.execute(
        "UPDATE agent_messages SET proposals_json = ?1 WHERE id = ?2",
        params![next_json, msg.id],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    load_message_with_proposals(conn, msg.id)
}

/// 数据已变时不写入业务数据，返回的提案状态为 stale，调用方须据此区分是否执行。
pub fn apply_agent_proposal(
    conn: &Connection,
    message_id: i64,
    proposal_id: &str,
) -> Result<AgentMessageItem, String> {
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let mut msg = load_message_with_proposals(&tx, message_id)?;
    let idx = msg
        .proposals
        .iter()
        .position(|p| p.id == proposal_id)
        .ok_or_else(|| "提案不存在".to_string())?;
    if msg.proposals[idx].status != "pending" {
        return Err("该提案已被处理，不能重复执行".to_string());
    }
    if is_proposal_stale(&tx, &msg.proposals[idx])? {
        return commit_proposal_status(conn, tx, msg, idx, "stale");
    }

    let proposal_kind = msg.proposals[idx].kind.clone();
    let payload = msg.proposals[idx].payload.clone();

    // 必须在写入前筛选：此刻已失效的提案是被外部改动的，执行后不得重新记录依据。
    let category_before = match payload.get("category_id").and_then(|v| v.as_i64()) {
        Some(id) => Some(assets_db::get_account_category_by_id(&tx, id)?.name.to_lowercase()),
        None => None,
    };
    // 改名把当前全部成员带到新名（含同批此前加入、历次改名带来的成员）。
    // 移除卡不能因此扩大范围；反序时也不能借改名恢复已确认移除的标签。
    let rename = match (category_before.as_deref(), payload.get("name").and_then(Value::as_str)) {
        (Some(before), Some(after)) if proposal_kind == "update_account_category" && before != after.to_lowercase() => {
            msg.proposals[idx].baseline.as_ref().map(|b| (after.to_lowercase(), &b.member_ids))
        }
        _ => None,
    };
    let undoes_removal = |other: &AgentProposal| {
        let Some((after, members)) = &rename else { return false };
        let Some((ids, "remove", groups)) = proposal_group_change(&other.kind, &other.payload) else {
            return false;
        };
        groups.contains(after) && members.iter().any(|id| ids.contains(id))
    };
    if msg.proposals.iter().any(|p| p.status == "applied" && undoes_removal(p)) {
        return commit_proposal_status(conn, tx, msg, idx, "stale");
    }
    let group_change = proposal_group_change(&proposal_kind, &payload);
    let mut conflicting = Vec::new();
    let mut rebase = Vec::new();
    for (i, other) in msg.proposals.iter().enumerate() {
        if i == idx || other.status != "pending" {
            continue;
        }
        if undoes_removal(other) || proposals_conflict(&msg.proposals[idx], category_before.as_deref(), other) {
            conflicting.push(i);
        } else if can_rebase(&proposal_kind, &other.kind) {
            // 备注等无关写入不刷新改名范围，也不为它们扫描全表。
            if other.kind == "update_account_category" && other.payload.get("name").is_some()
                && group_change.is_none() && payload.get("category_id") != other.payload.get("category_id")
            {
                continue;
            }
            if !is_proposal_stale(&tx, other).unwrap_or(true) {
                rebase.push(i);
            }
        }
    }

    match proposal_kind.as_str() {
        "create_reminder" => {
            let title = payload
                .get("title")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "提案缺少 title".to_string())?
                .to_string();
            let due_at = payload
                .get("due_at")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "提案缺少 due_at".to_string())?
                .to_string();
            let repeat = payload
                .get("repeat")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let lead_days = payload.get("lead_days").and_then(|v| v.as_i64());
            let note = payload
                .get("note")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            assets_db::create_reminder(
                &tx,
                &assets_db::ReminderInput {
                    title,
                    note,
                    due_at,
                    repeat,
                    lead_days,
                    ref_kind: None,
                    ref_id: None,
                },
            )?;
        }
        "update_asset" => {
            let asset_kind = payload
                .get("asset_kind")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "提案缺少 asset_kind".to_string())?;
            let asset_id = payload
                .get("asset_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 asset_id".to_string())?;
            let patch = payload
                .get("patch")
                .and_then(|v| v.as_object())
                .ok_or_else(|| "提案缺少 patch".to_string())?;
            execute_allowed_patch_in_tx(&tx, asset_kind, asset_id, patch)?;
        }
        "create_account_category" => {
            let name = payload
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "提案缺少 name".to_string())?
                .to_string();
            let color = payload
                .get("color")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let sort_order = payload.get("sort_order").and_then(|v| v.as_i64());
            assets_db::create_account_category(
                &tx,
                &assets_db::AccountCategoryInput {
                    name,
                    color,
                    sort_order,
                },
            )?;
        }
        "update_account_category" => {
            let category_id = payload
                .get("category_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 category_id".to_string())?;
            let name_patch = match payload.get("name") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return Err("提案 name 字段类型不合法".to_string()),
            };
            let color_update = match payload.get("color") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(Value::String(s)) => Some(Some(s.as_str())),
                Some(_) => return Err("提案 color 字段类型不合法".to_string()),
            };
            let sort_order_patch = match payload.get("sort_order") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| "提案 sort_order 字段类型不合法".to_string())?,
                ),
            };
            assets_db::update_account_category_patch_in_tx(
                &tx,
                category_id,
                name_patch,
                color_update,
                sort_order_patch,
                true,
            )?;
        }
        "delete_account_category" => {
            let category_id = payload
                .get("category_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 category_id".to_string())?;
            assets_db::delete_account_category_in_tx_with_options(&tx, category_id, true, true)?;
        }
        "move_accounts_group" => {
            let account_ids: Vec<i64> = payload
                .get("account_ids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 account_ids".to_string())?
                .iter()
                .filter_map(|v| v.as_i64())
                .collect();
            let mode = payload
                .get("mode")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "提案缺少 mode".to_string())?;
            if !matches!(mode, "replace" | "add" | "remove") {
                return Err(format!("不支持的移动模式：{}", mode));
            }
            let groups: Vec<String> = payload
                .get("groups")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 groups".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let auto_create_categories: Vec<String> = payload
                .get("auto_create_categories")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();

            let effective_groups: Vec<String> = if mode != "remove" {
                for g in &auto_create_categories {
                    if assets_db::find_account_category_by_name_ci(&tx, g)?.is_none() {
                        assets_db::create_account_category(
                            &tx,
                            &assets_db::AccountCategoryInput {
                                name: g.clone(),
                                color: Some("blue".to_string()),
                                sort_order: None,
                            },
                        )?;
                    }
                }
                let mut resolved = Vec::with_capacity(groups.len());
                for g in &groups {
                    let cat = assets_db::find_account_category_by_name_ci(&tx, g)?.ok_or_else(
                        || {
                            format!(
                                "目标分组「{}」不存在，请先确认新建分组提案或重新生成提案",
                                g
                            )
                        },
                    )?;
                    resolved.push(cat.name);
                }
                resolved
            } else {
                groups
            };

            let known_lower = assets_db::load_known_category_names_lower(&tx)?;
            for acc_id in account_ids {
                let current_group: Option<String> = tx
                    .query_row(
                        "SELECT group_name FROM accounts WHERE id = ?1 AND deleted_at IS NULL",
                        [acc_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("账号 ID {} 已不存在或位于回收站中", acc_id))?;
                let next_group = compute_moved_group_name(
                    current_group.as_deref(),
                    mode,
                    &effective_groups,
                    &known_lower,
                );
                if current_group != next_group {
                    tx.execute(
                        "UPDATE accounts SET group_name = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2 AND deleted_at IS NULL",
                        params![next_group, acc_id],
                    )
                    .map_err(|e| e.to_string())?;
                    tx.execute(
                        "INSERT INTO account_history (account_id, field_name, old_value, new_value)
                         VALUES (?1, 'group_name', ?2, ?3)",
                        params![acc_id, current_group, next_group],
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
        }
        "update_reminder" => {
            let reminder_id = payload
                .get("reminder_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 reminder_id".to_string())?;
            let existing = assets_db::get_reminder_by_id(&tx, reminder_id)
                .map_err(|_| "提醒已不存在，无法更新".to_string())?;
            let title = match payload.get("title") {
                None | Some(Value::Null) => existing.title,
                Some(Value::String(s)) => s.clone(),
                Some(_) => return Err("提案 title 字段类型不合法".to_string()),
            };
            let due_at = match payload.get("due_at") {
                None | Some(Value::Null) => existing.due_at,
                Some(Value::String(s)) => s.clone(),
                Some(_) => return Err("提案 due_at 字段类型不合法".to_string()),
            };
            let repeat = match payload.get("repeat") {
                None | Some(Value::Null) => Some(existing.repeat),
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err("提案 repeat 字段类型不合法".to_string()),
            };
            let lead_days = match payload.get("lead_days") {
                None | Some(Value::Null) => Some(existing.lead_days),
                Some(v) => Some(
                    v.as_i64()
                        .ok_or_else(|| "提案 lead_days 字段类型不合法".to_string())?,
                ),
            };
            let note = match payload.get("note") {
                None => existing.note,
                Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    let t = s.trim();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    }
                }
                Some(_) => return Err("提案 note 字段类型不合法".to_string()),
            };
            assets_db::update_reminder(
                &tx,
                reminder_id,
                &assets_db::ReminderInput {
                    title,
                    note,
                    due_at,
                    repeat,
                    lead_days,
                    ref_kind: existing.ref_kind,
                    ref_id: existing.ref_id,
                },
            )?;
        }
        "complete_reminder" => {
            let reminder_id = payload
                .get("reminder_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 reminder_id".to_string())?;
            assets_db::complete_reminder(&tx, reminder_id, assets_db::today_local())?;
        }
        "reopen_reminder" => {
            let reminder_id = payload
                .get("reminder_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 reminder_id".to_string())?;
            let changed = tx
                .execute(
                    "UPDATE reminders SET done = 0, done_at = NULL, updated_at = CURRENT_TIMESTAMP WHERE id = ?1",
                    [reminder_id],
                )
                .map_err(|e| e.to_string())?;
            if changed == 0 {
                return Err("提醒已不存在，无法重开".to_string());
            }
        }
        "delete_reminder" => {
            let reminder_id = payload
                .get("reminder_id")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| "提案缺少 reminder_id".to_string())?;
            assets_db::delete_reminder(&tx, reminder_id)?;
        }
        "soft_delete_accounts" => {
            let account_ids = payload
                .get("account_ids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 account_ids".to_string())?;
            for item in account_ids {
                if let Some(id) = item.as_i64() {
                    database::delete_account(&tx, id)?;
                }
            }
        }
        "restore_accounts" => {
            let account_ids = payload
                .get("account_ids")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "提案缺少 account_ids".to_string())?;
            for item in account_ids {
                if let Some(id) = item.as_i64() {
                    database::restore_account(&tx, id)?;
                }
            }
        }
        other => return Err(format!("未知提案类型：{}", other)),
    }

    for i in conflicting {
        msg.proposals[i].status = "stale".to_string();
    }
    for i in rebase {
        let other = &mut msg.proposals[i];
        let Some(mut current) = capture_proposal_baseline(&tx, &other.kind, &other.payload)? else {
            // 目标已被本条删除
            other.status = "stale".to_string();
            continue;
        };
        // 删除分组的账号范围只减不增，本条新移入的账号不能被顺带移除标签。
        if let Some(saved) = &other.baseline {
            if other.kind == "delete_account_category" {
                let allowed: HashSet<_> = saved.member_ids.iter().copied().collect();
                current.member_ids.retain(|id| allowed.contains(id));
            } else if other.kind == "update_account_category" && current.member_ids != saved.member_ids {
                // 写入前已核对完整集合。只接纳本次明确调整的账号，防止建组改变空格拆分等副作用扩权。
                let before: HashSet<_> = saved.member_ids.iter().copied().collect();
                let after: HashSet<_> = current.member_ids.iter().copied().collect();
                let (Some(category_id), Some(name)) = (
                    other.payload.get("category_id").and_then(Value::as_i64),
                    other.payload.get("name").and_then(Value::as_str),
                ) else {
                    other.status = "stale".to_string();
                    continue;
                };
                let category = assets_db::get_account_category_by_id(&tx, category_id)?;
                let authorized = group_change.as_ref().is_some_and(|(ids, mode, groups)| {
                    let included = groups.contains(&category.name.to_lowercase());
                    before.symmetric_difference(&after).all(|id| {
                        ids.contains(id) && match *mode {
                            "add" => included && after.contains(id),
                            "remove" => included && before.contains(id),
                            "replace" => included == after.contains(id),
                            _ => false,
                        }
                    })
                });
                if !authorized {
                    other.status = "stale".to_string();
                    continue;
                }
                if let Some(diff) = other.diffs.iter_mut().find(|d| d.field == "affected_accounts") {
                    *diff = rename_scope_diff(&category.name, name, after.len());
                }
            }
        }
        other.baseline = Some(current);
    }

    commit_proposal_status(conn, tx, msg, idx, "applied")
}

pub fn reject_agent_proposal(
    conn: &Connection,
    message_id: i64,
    proposal_id: &str,
) -> Result<AgentMessageItem, String> {
    let mut msg = load_message_with_proposals(conn, message_id)?;
    let idx = msg
        .proposals
        .iter()
        .position(|p| p.id == proposal_id)
        .ok_or_else(|| "提案不存在".to_string())?;
    if msg.proposals[idx].status != "pending" {
        return Err("该提案已被处理".to_string());
    }
    msg.proposals[idx].status = "rejected".to_string();
    let next_json = serde_json::to_string(&msg.proposals).map_err(|e| e.to_string())?;
    conn.execute(
        "UPDATE agent_messages SET proposals_json = ?1 WHERE id = ?2",
        params![next_json, message_id],
    )
    .map_err(|e| e.to_string())?;
    load_message_with_proposals(conn, message_id)
}

// ─── Pi Agent 风格精炼提示词、SSE 流式 Tool-Calling 循环与测试连接 ────────

pub fn build_agent_system_prompt(
    today: &str,
    usd_cny_rate: f64,
    memory_enabled: bool,
    frozen_memory_block: &str,
    custom_system_prompt: &str,
    compaction_summary: Option<&str>,
) -> String {
    let mut prompt = format!(
        "你是 GoogleManager 的本地数字资产代理（Pi-Agent 极简务实风格），始终使用中文回答。
当前环境：本地日期 {today} | 结算汇率 1 USD = ¥{usd_cny_rate:.4}（默认统一以人民币 CNY 汇报费用）。

工作准则：
1. **先查后答**：任何涉及资产数量、费用、续费、服务器负载、域名、提醒的问题，先调用只读工具获取实时数据再作答，绝不猜测或编造。
2. **桌面客户端原生排版**：
   - 结论先行：开头先用一句引用块 `> ...` 概括核心结论或人民币总计。
   - 多条目对比（服务器、域名、到期续费、费用明细）优先使用紧凑标准 Markdown 表格（列数 <= 5），单条要点用简洁 `- ` 列表，分区用 `## ` / `### ` 标题。
   - **严禁**使用 `*****`、`=====`、`-----`、`~~~~~` 等连续字符分隔线，也不要用过多星号修饰整段文字；日期、金额、IP、域名用反引号标注。
   - 保持高信噪比：不寒暄、不赘述、不重复隐私声明。
3. **统一人民币结算**：统计总支出时优先给出折算后的人民币月/年总额，美元项可在括号内注明原价。
4. **严格隐私边界**：你只能访问脱敏白名单元数据，无法读取或修改密码、2FA 密钥、接码链接、辅助邮箱、绑定手机号、卡号/CVV、OAuth 令牌、SSH 私钥或 Cloudflare Token，也不允许永久清空/彻底删除账号。仅当用户明确索要这些敏感值时，用一句话说明本地隔离限制并告知对应管理页。
5. **变更走提案确认**：所有写操作均须先调用只读工具查清目标 ID/名称，再调用对应提案工具生成待审 Diff 卡片，并提示用户在下方点击「确认写入」（或「一键应用全部」）后生效：
   - 账号分组管理：先调用 `list_account_categories` / `list_google_accounts` 盘点，再调用 `propose_manage_account_category`（新建/重命名/改色/排序/删除分组）或 `propose_move_accounts_to_group`（批量移动/追加/移除账号分组；若要求“新建分组并把账号移过去”且未指定自定义颜色，直接用 `propose_move_accounts_to_group` 并设 `create_missing_categories: true` 一次完成）。
   - 谷歌账号元数据与生命周期：调用 `propose_update_asset(asset_kind=\"google\")` 修改非敏感字段（`group_name`/`status`/`country`/`reg_year`/`remark`）；移入回收站或恢复使用 `propose_manage_google_accounts_lifecycle`（仅限软删除与恢复）。
   - 备忘提醒与其他资产：新建用 `propose_create_reminder`，更新/完成/重开/删除用 `propose_manage_reminder`；更新服务器/域名/AI 订阅/支付卡的非敏感字段（费用/周期/到期日/续费日/备注/标签）用 `propose_update_asset`。"
    );

    if memory_enabled {
        prompt.push_str(
            "\n6. **Hermes 本地长期记忆**：若用户在对话中表达了长期偏好（称呼、汇报风格、常用节点约定等）或要求你记住某条非敏感工作区事实时，主动调用 `manage_memory` 工具保存、替换或删除记忆条目（分为 `user` 用户画像与 `memory` 工作区笔记两区）。绝对禁止往记忆中写入任何密码、API Key、2FA 密钥、卡号或私钥。"
        );
        let mem = frozen_memory_block.trim();
        if !mem.is_empty() {
            prompt.push_str("\n\n---\n\n");
            prompt.push_str(mem);
        }
    }

    let custom = custom_system_prompt.trim();
    if !custom.is_empty() {
        prompt.push_str("\n\n---\n\n## 用户附加指令\n");
        prompt.push_str(custom);
    }

    if let Some(summary) = compaction_summary.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str("\n\n---\n\n## 历史对话压缩摘要（Pi-Agent Compaction）\n");
        prompt.push_str(summary);
    }

    prompt
}

fn tool_display_label(tool_name: &str) -> &'static str {
    match tool_name {
        "get_workspace_summary" => "读取工作区总览",
        "search_assets" => "检索脱敏资产",
        "list_account_categories" => "读取账号分组",
        "list_google_accounts" => "检索谷歌账号",
        "get_renewals_and_spend" => "统计续费与支出",
        "get_server_status" => "检查服务器状态",
        "propose_create_reminder" => "生成提醒提案",
        "propose_manage_reminder" => "生成提醒管理提案",
        "propose_update_asset" => "生成变更提案",
        "propose_manage_account_category" => "生成分组管理提案",
        "propose_move_accounts_to_group" => "生成账号分组迁移提案",
        "propose_manage_google_accounts_lifecycle" => "生成回收站/恢复提案",
        "manage_memory" => "读写本地记忆",
        _ => "调用工具",
    }
}

pub fn agent_tool_definitions_for(memory_enabled: bool) -> Value {
    let mut defs = vec![
        json!({
            "type": "function",
            "function": {
                "name": "get_workspace_summary",
                "description": "获取工作区资产概览统计与最近 30 天续费支出聚合（不含任何敏感凭据）。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "search_assets",
                "description": "按关键词搜索脱敏后的各类资产元数据（google/card/ai/server/domain/reminder），综合查询最多 30 条，单类查询最多 50 条。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "搜索关键词，留空可列出最近记录" },
                        "kind": {
                            "type": "string",
                            "enum": ["all", "google", "card", "ai", "server", "domain", "reminder"]
                        }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_renewals_and_spend",
                "description": "获取未来 N 天内的续费时间线与 CNY/USD 月度及年度固定支出。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "within_days": { "type": "integer", "minimum": 1, "maximum": 365 }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "get_server_status",
                "description": "查询已配置服务器的在线状态、系统版本、CPU/内存/磁盘指标及容器摘要（不含用户名与凭据）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server_id": { "type": "integer" }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_create_reminder",
                "description": "生成一个新增备忘提醒的待确认提案。不会直接写入数据库，需要用户在界面确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "maxLength": 80 },
                        "due_at": { "type": "string", "description": "YYYY-MM-DD" },
                        "repeat": { "type": "string", "enum": ["none", "week", "month", "year"] },
                        "lead_days": { "type": "integer", "minimum": 0, "maximum": 90 },
                        "note": { "type": "string", "maxLength": 1000 },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["title", "due_at", "reason"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_account_categories",
                "description": "读取全部正式谷歌账号分组（含 ID、名称、颜色、排序、活跃账号数）、未分类账号数，以及账号上存在但未登记的自由标签。",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "list_google_accounts",
                "description": "按关键词、分组、账号等级、国家/地区或回收站状态分页查询脱敏谷歌账号列表（含分组数组与备注，不含密码/2FA/接码URL/辅助邮箱/手机号）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "可选关键词，匹配邮箱/状态/国家/年份/分组/备注" },
                        "group": { "type": "string", "description": "可选分组名；传入 __uncategorized__ 或 未分类 可筛选未分类账号" },
                        "status": { "type": "string", "enum": ["inactive", "pro", "ultra_lite", "ultra"] },
                        "country": { "type": "string" },
                        "deleted_only": { "type": "boolean", "description": "true 仅查回收站账号，默认 false" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "offset": { "type": "integer", "minimum": 0 }
                    },
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_manage_account_category",
                "description": "生成创建、重命名/改色/排序或删除谷歌账号分组的待确认提案。删除分组仅移除账号上的该标签，保留账号本身。需要用户确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["create", "update", "delete"] },
                        "category_id": { "type": "integer", "description": "update/delete 可选：分组 ID" },
                        "current_name": { "type": "string", "description": "update/delete 可选：当前分组名（忽略大小写）" },
                        "name": { "type": "string", "maxLength": 40, "description": "create 为新分组名，update 为修改后的名称" },
                        "color": { "type": "string", "enum": ["blue", "emerald", "amber", "rose", "violet", "cyan", "orange", "slate", ""], "description": "可选颜色；更新时传空字符串 \"\" 可清空颜色" },
                        "sort_order": { "type": "integer" },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["action", "reason"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_move_accounts_to_group",
                "description": "生成单条或批量调整谷歌账号分组的待确认提案（replace 替换 / add 追加 / remove 移除）。groups 为空配合 replace 可移至未分类；create_missing_categories 默认在非 remove 且 groups 非空时为 true。需要用户确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "account_ids": { "type": "array", "items": { "type": "integer" } },
                        "emails": { "type": "array", "items": { "type": "string" } },
                        "mode": { "type": "string", "enum": ["replace", "add", "remove"] },
                        "groups": { "type": "array", "items": { "type": "string" } },
                        "create_missing_categories": { "type": "boolean" },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["groups", "reason"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_manage_reminder",
                "description": "生成更新、完成、重开或删除已有备忘提醒的待确认提案。需要用户确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["update", "complete", "reopen", "delete"] },
                        "reminder_id": { "type": "integer" },
                        "title": { "type": "string", "maxLength": 80 },
                        "due_at": { "type": "string", "description": "YYYY-MM-DD" },
                        "repeat": { "type": "string", "enum": ["none", "week", "month", "year"] },
                        "lead_days": { "type": "integer", "minimum": 0, "maximum": 90 },
                        "note": { "type": "string", "maxLength": 1000, "description": "提醒备注；更新时传空字符串 \"\" 可清空" },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["action", "reminder_id", "reason"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_manage_google_accounts_lifecycle",
                "description": "生成将谷歌账号软删除至回收站（soft_delete）或从回收站恢复（restore）的待确认提案。禁止永久彻底删除。需要用户确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["soft_delete", "restore"] },
                        "account_ids": { "type": "array", "items": { "type": "integer" } },
                        "emails": { "type": "array", "items": { "type": "string" } },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["action", "reason"],
                    "additionalProperties": false
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "propose_update_asset",
                "description": "生成更新资产非敏感元数据的待确认提案。google 仅允许 group_name/status/country/reg_year/remark；server/domain/ai/card 仅允许 billing_amount/billing_currency/billing_cycle/expires_at/renews_at/notes/tags。需要用户确认后才生效。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "asset_kind": { "type": "string", "enum": ["google", "server", "domain", "ai", "card"] },
                        "asset_id": { "type": "integer" },
                        "patch": {
                            "type": "object",
                            "properties": {
                                "billing_amount": { "type": "number", "description": "费用金额（非负数字）" },
                                "billing_currency": { "type": "string", "enum": ["CNY", "USD"] },
                                "billing_cycle": { "type": "string", "enum": ["month", "year", "once"] },
                                "expires_at": { "type": "string", "description": "到期日期 YYYY-MM-DD；传空字符串 \"\" 可清空" },
                                "renews_at": { "type": "string", "description": "下次续费日期 YYYY-MM-DD；传空字符串 \"\" 可清空" },
                                "notes": { "type": "string", "description": "备注；传空字符串 \"\" 可清空" },
                                "tags": { "type": "string", "description": "标签；传空字符串 \"\" 可清空" },
                                "group_name": { "type": "string", "description": "谷歌账号分组/标签；多个分组可用换行或逗号分隔，传空字符串 \"\" 可清空" },
                                "status": { "type": "string", "enum": ["inactive", "pro", "ultra_lite", "ultra"] },
                                "country": { "type": "string", "description": "国家/地区；传空字符串 \"\" 可清空" },
                                "reg_year": { "type": "string", "description": "注册年份；传空字符串 \"\" 可清空" },
                                "remark": { "type": "string", "description": "账号备注；传空字符串 \"\" 可清空" }
                            },
                            "additionalProperties": false
                        },
                        "reason": { "type": "string", "maxLength": 500 }
                    },
                    "required": ["asset_kind", "asset_id", "patch", "reason"],
                    "additionalProperties": false
                }
            }
        }),
    ];

    if memory_enabled {
        defs.push(json!({
            "type": "function",
            "function": {
                "name": "manage_memory",
                "description": "读写 Hermes 本地长期记忆（USER.md 用户画像或 MEMORY.md 工作区笔记），下轮对话自动冻结注入。禁止写入密码、API Key、2FA、卡号或私钥。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["add", "replace", "remove"] },
                        "target": { "type": "string", "enum": ["user", "memory"] },
                        "content": { "type": "string", "maxLength": 300, "description": "add 或 replace 时的精简记忆内容" },
                        "match_text": { "type": "string", "description": "replace 或 remove 时用于匹配已有条目的关键词" },
                        "entry_id": { "type": "integer", "description": "可选：已有条目的精确 #ID" }
                    },
                    "required": ["action", "target"],
                    "additionalProperties": false
                }
            }
        }));
    }

    Value::Array(defs)
}

#[allow(dead_code)]
pub fn agent_tool_definitions() -> Value {
    agent_tool_definitions_for(true)
}

fn execute_manage_memory_tool(
    conn: &Connection,
    args: &Value,
    memory_enabled: bool,
) -> Result<Value, String> {
    if !memory_enabled {
        return Err("当前设置已关闭本地长期记忆功能，无法写入。".to_string());
    }
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .ok_or_else(|| "缺少 action (add / replace / remove)".to_string())?;
    let target = args
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "缺少 target (user / memory)".to_string())?;
    let normalized_target = normalize_memory_target(target)?;
    let entry_id = args.get("entry_id").and_then(|v| v.as_i64());
    let match_text = args.get("match_text").and_then(|v| v.as_str());

    let affected_entry = match action {
        "add" => {
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "add 操作必须提供 content".to_string())?;
            add_memory_entry(conn, normalized_target, content)?
        }
        "replace" => {
            let content = args
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "replace 操作必须提供 content".to_string())?;
            replace_memory_entry_by_match(conn, normalized_target, match_text, entry_id, content)?
        }
        "remove" => remove_memory_entry_by_match(conn, normalized_target, match_text, entry_id)?,
        other => return Err(format!("不支持的记忆操作：{}", other)),
    };

    let entries = query_memory_entries(conn, Some(normalized_target))?;
    let used_chars = memory_used_chars(&entries);
    let budget = memory_budget_for_target(normalized_target);

    Ok(json!({
        "saved": true,
        "action": action,
        "target": normalized_target,
        "entry": affected_entry,
        "used_chars": used_chars,
        "budget_chars": budget,
        "remaining_chars": budget.saturating_sub(used_chars),
        "note": "记忆已写入本地数据库并将同步到 USER.md / MEMORY.md，下轮会话生效。"
    }))
}

pub fn dispatch_agent_tool_with_options(
    conn: &Connection,
    tool_name: &str,
    args: &Value,
    proposals: &mut Vec<AgentProposal>,
    memory_enabled: bool,
) -> Value {
    let result = match tool_name {
        "get_workspace_summary" => execute_get_workspace_summary(conn),
        "search_assets" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let kind = args.get("kind").and_then(|v| v.as_str());
            execute_search_assets(conn, query, kind)
        }
        "list_account_categories" => execute_list_account_categories(conn),
        "list_google_accounts" => execute_list_google_accounts(conn, args),
        "get_renewals_and_spend" => {
            let days = args.get("within_days").and_then(|v| v.as_i64());
            execute_get_renewals_and_spend(conn, days)
        }
        "get_server_status" => {
            let server_id = args.get("server_id").and_then(|v| v.as_i64());
            execute_get_server_status(conn, server_id)
        }
        "propose_create_reminder" => match build_create_reminder_proposal(args) {
            Ok(prop) => {
                let id = prop.id.clone();
                let label = prop.target_label.clone();
                proposals.push(prop);
                Ok(json!({
                    "queued_for_confirmation": true,
                    "proposal_id": id,
                    "target": label,
                    "note": "提案已放入待确认卡片，尚未写入数据库。"
                }))
            }
            Err(e) => Err(e),
        },
        "propose_manage_reminder" => match build_manage_reminder_proposal(conn, args) {
            Ok(prop) => {
                let id = prop.id.clone();
                let label = prop.target_label.clone();
                proposals.push(prop);
                Ok(json!({
                    "queued_for_confirmation": true,
                    "proposal_id": id,
                    "target": label,
                    "note": "提案已放入待确认卡片，尚未写入数据库。"
                }))
            }
            Err(e) => Err(e),
        },
        "propose_manage_account_category" => {
            match build_manage_account_category_proposal(conn, args) {
                Ok(prop) => {
                    let id = prop.id.clone();
                    let label = prop.target_label.clone();
                    if prop.kind == "create_account_category" {
                        if let Some(new_cat_name) = prop
                            .payload
                            .get("name")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                        {
                            let new_cat_lower = new_cat_name.to_lowercase();
                            let mut first_dependent_idx: Option<usize> = None;
                            for (idx, existing_prop) in proposals.iter_mut().enumerate() {
                                if existing_prop.kind != "move_accounts_group" {
                                    continue;
                                }
                                let mode = existing_prop
                                    .payload
                                    .get("mode")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("replace")
                                    .to_string();
                                let groups_has = mode != "remove"
                                    && existing_prop
                                        .payload
                                        .get("groups")
                                        .and_then(|v| v.as_array())
                                        .is_some_and(|arr| {
                                            arr.iter()
                                                .filter_map(|v| v.as_str())
                                                .any(|g| g.to_lowercase() == new_cat_lower)
                                        });
                                let auto_has = existing_prop
                                    .payload
                                    .get("auto_create_categories")
                                    .and_then(|v| v.as_array())
                                    .is_some_and(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str())
                                            .any(|g| g.to_lowercase() == new_cat_lower)
                                    });
                                if !groups_has && !auto_has {
                                    continue;
                                }
                                if first_dependent_idx.is_none() {
                                    first_dependent_idx = Some(idx);
                                }
                                let account_count = existing_prop
                                    .payload
                                    .get("account_ids")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| arr.len())
                                    .unwrap_or(0);
                                let mut renamed_case = false;
                                let mut updated_groups: Vec<String> = Vec::new();
                                if let Some(obj) = existing_prop.payload.as_object_mut() {
                                    if groups_has {
                                        if let Some(arr) =
                                            obj.get_mut("groups").and_then(|v| v.as_array_mut())
                                        {
                                            for item in arr.iter_mut() {
                                                if let Some(old_name) = item.as_str() {
                                                    if old_name.to_lowercase() == new_cat_lower {
                                                        if old_name != new_cat_name {
                                                            renamed_case = true;
                                                        }
                                                        *item = json!(new_cat_name);
                                                    }
                                                }
                                            }
                                            updated_groups = arr
                                                .iter()
                                                .filter_map(|v| v.as_str().map(str::to_string))
                                                .collect();
                                        }
                                    }
                                    if auto_has {
                                        let filtered: Vec<String> = obj
                                            .get("auto_create_categories")
                                            .and_then(|v| v.as_array())
                                            .map(|arr| {
                                                arr.iter()
                                                    .filter_map(|v| v.as_str())
                                                    .filter(|s| s.to_lowercase() != new_cat_lower)
                                                    .map(str::to_string)
                                                    .collect()
                                            })
                                            .unwrap_or_default();
                                        obj.insert(
                                            "auto_create_categories".to_string(),
                                            json!(filtered),
                                        );
                                        obj.insert(
                                            "create_missing_categories".to_string(),
                                            json!(!filtered.is_empty()),
                                        );
                                        if filtered.is_empty() {
                                            existing_prop
                                                .diffs
                                                .retain(|d| d.field != "create_categories");
                                        } else {
                                            for diff in existing_prop.diffs.iter_mut() {
                                                if diff.field == "create_categories" {
                                                    diff.after = json!(filtered.join("、"));
                                                }
                                            }
                                        }
                                    }
                                }
                                if renamed_case {
                                    existing_prop.target_label =
                                        format_move_accounts_target_label(
                                            account_count,
                                            &mode,
                                            &updated_groups,
                                        );
                                    let scope_after = format!(
                                        "{}「{}」",
                                        move_accounts_mode_label(&mode),
                                        format_move_accounts_groups_summary(&updated_groups)
                                    );
                                    for diff in existing_prop.diffs.iter_mut() {
                                        if diff.field == "scope" {
                                            diff.after = json!(scope_after);
                                        } else if diff.field == "group_name" {
                                            if let Some(after_str) = diff.after.as_str() {
                                                let updated_after = if after_str.to_lowercase()
                                                    == new_cat_lower
                                                {
                                                    new_cat_name.clone()
                                                } else {
                                                    after_str
                                                        .split(" / ")
                                                        .map(|seg| {
                                                            if seg.to_lowercase() == new_cat_lower {
                                                                new_cat_name.as_str()
                                                            } else {
                                                                seg
                                                            }
                                                        })
                                                        .collect::<Vec<_>>()
                                                        .join(" / ")
                                                };
                                                diff.after = json!(updated_after);
                                            }
                                        }
                                    }
                                }
                            }
                            if let Some(insert_idx) = first_dependent_idx {
                                proposals.insert(insert_idx, prop);
                            } else {
                                proposals.push(prop);
                            }
                        } else {
                            proposals.push(prop);
                        }
                    } else {
                        proposals.push(prop);
                    }
                    Ok(json!({
                        "queued_for_confirmation": true,
                        "proposal_id": id,
                        "target": label,
                        "note": "提案已放入待确认卡片，尚未写入数据库。"
                    }))
                }
                Err(e) => Err(e),
            }
        }
        "propose_move_accounts_to_group" => {
            match build_move_accounts_to_group_proposal_with_pending(conn, args, proposals) {
                Ok(prop) => {
                    let id = prop.id.clone();
                    let label = prop.target_label.clone();
                    proposals.push(prop);
                    Ok(json!({
                        "queued_for_confirmation": true,
                        "proposal_id": id,
                        "target": label,
                        "note": "提案已放入待确认卡片，尚未写入数据库。"
                    }))
                }
                Err(e) => Err(e),
            }
        }
        "propose_manage_google_accounts_lifecycle" => {
            match build_google_accounts_lifecycle_proposal(conn, args) {
                Ok(prop) => {
                    let id = prop.id.clone();
                    let label = prop.target_label.clone();
                    proposals.push(prop);
                    Ok(json!({
                        "queued_for_confirmation": true,
                        "proposal_id": id,
                        "target": label,
                        "note": "提案已放入待确认卡片，尚未写入数据库。"
                    }))
                }
                Err(e) => Err(e),
            }
        }
        "propose_update_asset" => match build_update_asset_proposal(conn, args) {
            Ok(prop) => {
                let id = prop.id.clone();
                let label = prop.target_label.clone();
                proposals.push(prop);
                Ok(json!({
                    "queued_for_confirmation": true,
                    "proposal_id": id,
                    "target": label,
                    "note": "提案已放入待确认卡片，尚未写入数据库。"
                }))
            }
            Err(e) => Err(e),
        },
        "manage_memory" => execute_manage_memory_tool(conn, args, memory_enabled),
        other => Err(format!("未知工具：{}", other)),
    };

    match result {
        Ok(val) => val,
        Err(err) => json!({ "error": err }),
    }
}

#[allow(dead_code)]
pub fn dispatch_agent_tool(
    conn: &Connection,
    tool_name: &str,
    args: &Value,
    proposals: &mut Vec<AgentProposal>,
) -> Value {
    dispatch_agent_tool_with_options(conn, tool_name, args, proposals, true)
}

#[allow(dead_code)]
pub fn recent_history_messages(conn: &Connection) -> Result<Vec<Value>, String> {
    let (_, active) = active_history_messages(conn)?;
    Ok(active)
}

fn build_chat_request_body(
    cfg: &LoadedAgentConfig,
    messages: &[Value],
    with_tools: bool,
    max_tokens_override: Option<u32>,
    stream: bool,
) -> Value {
    let effective_max = max_tokens_override.unwrap_or(cfg.max_tokens);
    let mut obj = Map::new();
    obj.insert("model".to_string(), json!(cfg.model));
    obj.insert("messages".to_string(), json!(messages));
    obj.insert("temperature".to_string(), json!(normalize_temperature(cfg.temperature)));
    if stream {
        obj.insert("stream".to_string(), json!(true));
    }
    if effective_max > 0 {
        obj.insert("max_tokens".to_string(), json!(effective_max));
    }
    if with_tools {
        obj.insert("tools".to_string(), agent_tool_definitions_for(cfg.memory_enabled));
        obj.insert("tool_choice".to_string(), json!("auto"));
    }
    Value::Object(obj)
}

async fn call_chat_completions(
    client: &reqwest::Client,
    cfg: &LoadedAgentConfig,
    messages: &[Value],
    with_tools: bool,
    max_tokens_override: Option<u32>,
) -> Result<Value, String> {
    let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let body = build_chat_request_body(cfg, messages, with_tools, max_tokens_override, false);

    let mut req = client.post(&endpoint).json(&body);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }

    read_agent_json(send_agent_request(req).await?).await
}

#[derive(Debug, Default)]
struct StreamToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
pub struct StreamedTurnOutcome {
    pub content: String,
    #[allow(dead_code)]
    pub reasoning: String,
    pub tool_calls: Vec<Value>,
    pub cancelled: bool,
}

fn extract_delta_reasoning(delta: &Value) -> Option<&str> {
    delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .or_else(|| delta.get("thinking"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

fn extract_delta_content(delta: &Value) -> Option<String> {
    let val = delta.get("content")?;
    if let Some(s) = val.as_str() {
        return (!s.is_empty()).then(|| s.to_string());
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for part in arr {
            if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                out.push_str(t);
            }
        }
        return (!out.is_empty()).then_some(out);
    }
    None
}

fn apply_sse_json_chunk(
    chunk: &Value,
    content_acc: &mut String,
    reasoning_acc: &mut String,
    tool_acc: &mut BTreeMap<usize, StreamToolCallAcc>,
    emit_event: &mut impl FnMut(&str, &str),
) {
    let Some(choice) = chunk.pointer("/choices/0") else {
        return;
    };

    // 兼容部分服务端忽略 stream:true 直接返回非流式 choices[0].message
    if let Some(msg) = choice.get("message") {
        if let Some(r) = extract_delta_reasoning(msg) {
            reasoning_acc.push_str(r);
            emit_event("reasoning", r);
        }
        if let Some(c) = extract_delta_content(msg) {
            content_acc.push_str(&c);
            emit_event("delta", &c);
        }
        if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for (idx, tc) in tcs.iter().enumerate() {
                let entry = tool_acc.entry(idx).or_default();
                if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                    entry.id = id.to_string();
                }
                if let Some(name) = tc.pointer("/function/name").and_then(|v| v.as_str()) {
                    entry.name = name.to_string();
                }
                if let Some(args) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                    entry.arguments = args.to_string();
                }
            }
        }
        return;
    }

    let Some(delta) = choice.get("delta") else {
        return;
    };

    if let Some(r) = extract_delta_reasoning(delta) {
        reasoning_acc.push_str(r);
        emit_event("reasoning", r);
    }
    if let Some(c) = extract_delta_content(delta) {
        content_acc.push_str(&c);
        emit_event("delta", &c);
    }
    if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for (fallback_idx, tc) in tcs.iter().enumerate() {
            let idx = tc
                .get("index")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize)
                .unwrap_or(fallback_idx);
            let entry = tool_acc.entry(idx).or_default();
            if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                if !id.is_empty() {
                    entry.id = id.to_string();
                }
            }
            if let Some(name) = tc.pointer("/function/name").and_then(|v| v.as_str()) {
                entry.name.push_str(name);
            }
            if let Some(args) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                entry.arguments.push_str(args);
            }
        }
    }
}

#[cfg(test)]
pub fn parse_sse_stream_text_for_test(raw_sse: &str) -> StreamedTurnOutcome {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_acc: BTreeMap<usize, StreamToolCallAcc> = BTreeMap::new();
    let mut noop = |_: &str, _: &str| {};

    for line in raw_sse.lines() {
        let trimmed = line.trim();
        let Some(payload) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(payload) {
            apply_sse_json_chunk(&val, &mut content, &mut reasoning, &mut tool_acc, &mut noop);
        }
    }
    let tool_calls = tool_acc
        .into_iter()
        .filter(|(_, tc)| !tc.name.is_empty())
        .map(|(idx, tc)| {
            json!({
                "id": if tc.id.is_empty() { format!("call_{}", idx) } else { tc.id },
                "type": "function",
                "function": {
                    "name": tc.name,
                    "arguments": if tc.arguments.is_empty() { "{}".to_string() } else { tc.arguments },
                }
            })
        })
        .collect();
    StreamedTurnOutcome {
        content,
        reasoning,
        tool_calls,
        cancelled: false,
    }
}

async fn call_chat_completions_streaming(
    client: &reqwest::Client,
    cfg: &LoadedAgentConfig,
    messages: &[Value],
    with_tools: bool,
    cancel_flag: &AtomicBool,
    mut on_chunk: impl FnMut(&str, &str),
) -> Result<StreamedTurnOutcome, String> {
    let endpoint = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let body = build_chat_request_body(cfg, messages, with_tools, None, true);

    let mut req = client
        .post(&endpoint)
        .header("Accept", "text/event-stream")
        .json(&body);
    if !cfg.api_key.is_empty() {
        req = req.bearer_auth(&cfg.api_key);
    }

    let mut content_acc = String::new();
    let mut reasoning_acc = String::new();
    let mut tool_acc: BTreeMap<usize, StreamToolCallAcc> = BTreeMap::new();

    let mut resp = match await_with_cancel(send_agent_request(req), Some(cancel_flag)).await {
        Err(_) if cancel_flag.load(Ordering::SeqCst) => {
            return Ok(StreamedTurnOutcome { cancelled: true, ..Default::default() });
        }
        result => result?,
    };

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // 兼容服务端忽略 stream:true 返回 application/json 的场景
    if content_type.contains("application/json") {
        let val = match await_with_cancel(read_agent_json(resp), Some(cancel_flag)).await {
            Err(_) if cancel_flag.load(Ordering::SeqCst) => {
                return Ok(StreamedTurnOutcome { cancelled: true, ..Default::default() });
            }
            result => result?,
        };
        apply_sse_json_chunk(
            &val,
            &mut content_acc,
            &mut reasoning_acc,
            &mut tool_acc,
            &mut on_chunk,
        );
    } else {
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut raw_fallback: Vec<u8> = Vec::new();
        let mut saw_sse_data = false;
        let mut previous_cr = false;

        'stream: loop {
            if cancel_flag.load(Ordering::SeqCst) {
                return Ok(StreamedTurnOutcome {
                    content: content_acc,
                    reasoning: reasoning_acc,
                    tool_calls: Vec::new(),
                    cancelled: true,
                });
            }
            let read_chunk = async {
                tokio::time::timeout(Duration::from_secs(90), resp.chunk())
                    .await
                    .map_err(|_| "模型流式响应超时".to_string())?
                    .map_err(|_| "读取流式响应失败".to_string())
            };
            let next_chunk = match await_with_cancel(read_chunk, Some(cancel_flag)).await {
                Err(_) if cancel_flag.load(Ordering::SeqCst) => continue,
                result => result?,
            };
            if let Some(bytes) = &next_chunk {
                // CR 立即结束当前行；只跳过紧跟它的 LF，即使两者跨网络块。
                for &byte in bytes.iter() {
                    let skip_lf = previous_cr && byte == b'\n';
                    previous_cr = byte == b'\r';
                    if !skip_lf {
                        pending_bytes.push(if previous_cr { b'\n' } else { byte });
                    }
                }
                if !saw_sse_data && raw_fallback.len() < 256 * 1024 {
                    raw_fallback.extend_from_slice(bytes);
                }
            } else if !pending_bytes.is_empty() {
                // 末行没有换行符时，仍按正常 SSE 行处理。
                pending_bytes.push(b'\n');
            }

            while let Some(pos) = pending_bytes.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = pending_bytes.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with(':') {
                    continue;
                }
                if line.strip_prefix("event:").is_some_and(|name| name.trim() == "error") {
                    return Err("AI 接口返回错误，请检查接口配置或稍后重试".to_string());
                }
                if let Some(payload) = trimmed.strip_prefix("data:") {
                    saw_sse_data = true;
                    let payload = payload.trim();
                    if payload == "[DONE]" {
                        break 'stream;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(payload) {
                        check_agent_payload(&val)?;
                        apply_sse_json_chunk(
                            &val,
                            &mut content_acc,
                            &mut reasoning_acc,
                            &mut tool_acc,
                            &mut on_chunk,
                        );
                    }
                }
            }
            if next_chunk.is_none() {
                break;
            }
        }

        // 兼容无 Content-Type 但实际返回纯 JSON 的网关。
        if !saw_sse_data && !raw_fallback.is_empty() {
            if let Ok(val) = serde_json::from_slice::<Value>(&raw_fallback) {
                check_agent_payload(&val)?;
                apply_sse_json_chunk(
                    &val,
                    &mut content_acc,
                    &mut reasoning_acc,
                    &mut tool_acc,
                    &mut on_chunk,
                );
            }
        }
    }

    let tool_calls = tool_acc
        .into_iter()
        .filter(|(_, tc)| !tc.name.is_empty())
        .map(|(idx, tc)| {
            json!({
                "id": if tc.id.is_empty() { format!("call_{}", idx) } else { tc.id },
                "type": "function",
                "function": {
                    "name": tc.name,
                    "arguments": if tc.arguments.is_empty() { "{}".to_string() } else { tc.arguments },
                }
            })
        })
        .collect();

    Ok(StreamedTurnOutcome {
        content: content_acc,
        reasoning: reasoning_acc,
        tool_calls,
        cancelled: cancel_flag.load(Ordering::SeqCst),
    })
}

pub async fn test_agent_connection(
    cfg: &LoadedAgentConfig,
) -> Result<AgentConnectionTestResult, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "初始化 AI 接口客户端失败".to_string())?;
    let start = Instant::now();
    let messages = vec![json!({ "role": "user", "content": "请回复 OK" })];
    let resp = call_chat_completions(&client, cfg, &messages, false, Some(64)).await?;
    // 仅测试连接要求实质文字，正常聊天的增量空白和工具调用仍按原样处理。
    let has_text = |s: &str| !s.trim().is_empty();
    let valid_choice = resp.get("choices").and_then(Value::as_array).is_some_and(|choices| {
        choices.iter().any(|choice| {
            choice.get("text").and_then(Value::as_str).is_some_and(has_text)
                || ["message", "delta"].iter().any(|&field| {
                    let Some(msg) = choice.get(field) else { return false };
                    extract_delta_content(msg).as_deref().is_some_and(has_text)
                        || ["reasoning_content", "reasoning", "thinking"].iter().any(|&key| {
                            msg.get(key).and_then(Value::as_str).is_some_and(has_text)
                        })
                })
        })
    });
    if !valid_choice {
        return Err("AI 接口未返回有效的模型回复，请检查接口地址和模型名称".to_string());
    }
    let model = resp
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(&cfg.model)
        .to_string();
    let latency_ms = start.elapsed().as_millis() as u64;
    Ok(AgentConnectionTestResult {
        ok: true,
        model: model.clone(),
        latency_ms,
        message: format!("连接成功（模型 {}，耗时 {} ms）", model, latency_ms),
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn run_agent_chat_turn(
    app: Option<&AppHandle>,
    db: &crate::database::Database,
    generation: u64,
    cfg: LoadedAgentConfig,
    compaction_summary: Option<String>,
    history_before_user: Vec<Value>,
    user_text: &str,
    stream_id: &str,
    cancel_flag: &AtomicBool,
) -> Result<AgentMessageItem, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(AGENT_HTTP_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "初始化 AI 接口客户端失败".to_string())?;

    let (today_str, fx_rate, frozen_memory_block) = {
        let conn = crate::commands::account_connection(db, generation)?;
        let mem = if cfg.memory_enabled {
            build_frozen_memory_prompt_block(&conn)?
        } else {
            String::new()
        };
        (
            assets_db::today_local().format("%Y-%m-%d").to_string(),
            current_usd_cny_rate(&conn),
            mem,
        )
    };

    let mut messages: Vec<Value> = Vec::new();
    messages.push(json!({
        "role": "system",
        "content": build_agent_system_prompt(
            &today_str,
            fx_rate,
            cfg.memory_enabled,
            &frozen_memory_block,
            &cfg.custom_system_prompt,
            compaction_summary.as_deref(),
        ),
    }));
    messages.extend(history_before_user);
    messages.push(json!({ "role": "user", "content": user_text }));

    let mut proposals: Vec<AgentProposal> = Vec::new();
    let mut final_text = String::new();
    let mut was_cancelled = false;

    for step in 0..=MAX_TOOL_STEPS {
        if cancel_flag.load(Ordering::SeqCst) {
            was_cancelled = true;
            if final_text.trim().is_empty() {
                final_text = "已停止生成。".to_string();
            }
            break;
        }
        let allow_tools = step < MAX_TOOL_STEPS;
        let request = call_chat_completions_streaming(
            &client,
            &cfg,
            &messages,
            allow_tools,
            cancel_flag,
            |kind, chunk_text| {
                let Ok(_permit) = crate::commands::account_operation(generation) else { return };
                if let Some(handle) = app {
                    let _ = handle.emit(
                        "agent-stream",
                        json!({
                            "stream_id": stream_id,
                            "type": kind,
                            "text": chunk_text,
                        }),
                    );
                }
            },
        );
        let outcome = await_agent_generation(generation, request).await?;

        if outcome.cancelled {
            was_cancelled = true;
            let trimmed = outcome.content.trim();
            final_text = if trimmed.is_empty() {
                "已停止生成。".to_string()
            } else {
                format!("{}\n\n*（已手动停止生成）*", trimmed)
            };
            break;
        }

        let content_str = outcome.content.trim().to_string();
        let tool_calls = outcome.tool_calls;

        if tool_calls.is_empty() || !allow_tools {
            final_text = if !content_str.is_empty() {
                content_str
            } else if !proposals.is_empty() {
                "已为您生成以下变更提案，请核对差异并点击「确认写入」。".to_string()
            } else {
                "模型未返回文本内容。".to_string()
            };
            break;
        }

        let mut assistant_msg = Map::new();
        assistant_msg.insert("role".to_string(), json!("assistant"));
        assistant_msg.insert(
            "content".to_string(),
            if content_str.is_empty() {
                Value::Null
            } else {
                json!(content_str)
            },
        );
        assistant_msg.insert("tool_calls".to_string(), Value::Array(tool_calls.clone()));
        messages.push(Value::Object(assistant_msg));

        // 通知前端工具执行开始
        if let Some(handle) = app {
            let _permit = crate::commands::account_operation(generation)?;
            for tc in &tool_calls {
                let fn_name = tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let _ = handle.emit(
                    "agent-stream",
                    json!({
                        "stream_id": stream_id,
                        "type": "tool_start",
                        "tool": fn_name,
                        "label": tool_display_label(fn_name),
                    }),
                );
            }
        }

        // 短暂加锁执行本地只读工具、提案与记忆写入，绝不在 .await 期间持有锁
        let mut memory_dirty = false;
        let tool_outputs: Vec<(String, String, String, bool)> = {
            let conn = crate::commands::account_connection(db, generation)?;
            tool_calls
                .iter()
                .map(|tc| {
                    let call_id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("call")
                        .to_string();
                    let fn_name = tc
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let raw_args = tc
                        .pointer("/function/arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    let args = serde_json::from_str::<Value>(raw_args).unwrap_or_else(|_| json!({}));
                    let out = dispatch_agent_tool_with_options(
                        &conn,
                        &fn_name,
                        &args,
                        &mut proposals,
                        cfg.memory_enabled,
                    );
                    let ok = out.get("error").is_none();
                    if fn_name == "manage_memory" && ok {
                        memory_dirty = true;
                    }
                    (
                        call_id,
                        fn_name,
                        serde_json::to_string(&out).unwrap_or_else(|_| "{}".to_string()),
                        ok,
                    )
                })
                .collect()
        };

        if memory_dirty {
            let dir = agent_memory_dir();
            // 与恢复后的记忆文件同步共用 DB 锁，避免旧快照覆盖新文件。
            let conn = crate::commands::account_connection(db, generation)?;
            let sync_res = {
                let user_md = render_memory_markdown(
                    MEMORY_TARGET_USER,
                    &query_memory_entries(&conn, Some(MEMORY_TARGET_USER))?,
                );
                let mem_md = render_memory_markdown(
                    MEMORY_TARGET_MEMORY,
                    &query_memory_entries(&conn, Some(MEMORY_TARGET_MEMORY))?,
                );
                Ok::<(String, String), String>((user_md, mem_md))
            };
            if let Ok((user_md, mem_md)) = sync_res {
                if std::fs::create_dir_all(&dir).is_ok() {
                    let _ = std::fs::write(dir.join("USER.md"), user_md.as_bytes());
                    let _ = std::fs::write(dir.join("MEMORY.md"), mem_md.as_bytes());
                }
            }
            if let Some(handle) = app {
                let _permit = crate::commands::account_operation(generation)?;
                let _ = handle.emit(
                    "agent-stream",
                    json!({
                        "stream_id": stream_id,
                        "type": "memory_updated",
                    }),
                );
            }
        }

        for (call_id, fn_name, out_json, ok) in tool_outputs {
            if let Some(handle) = app {
                let _permit = crate::commands::account_operation(generation)?;
                let _ = handle.emit(
                    "agent-stream",
                    json!({
                        "stream_id": stream_id,
                        "type": "tool_done",
                        "tool": fn_name,
                        "label": tool_display_label(&fn_name),
                        "ok": ok,
                    }),
                );
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": out_json,
            }));
        }
    }

    if let Some(handle) = app {
        let _permit = crate::commands::account_operation(generation)?;
        let _ = handle.emit(
            "agent-stream",
            json!({
                "stream_id": stream_id,
                "type": "done",
                "cancelled": was_cancelled,
            }),
        );
    }

    let conn = crate::commands::account_connection(db, generation)?;
    insert_agent_message(&conn, "assistant", &final_text, &proposals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::init_database_at_for_test;

    fn open_temp_db(dir: &std::path::Path) -> Connection {
        init_database_at_for_test(&dir.join("data.db"), &dir.join("backups")).unwrap()
    }

    #[test]
    fn test_validate_agent_base_url_rules() {
        assert_eq!(
            validate_agent_base_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            validate_agent_base_url("http://127.0.0.1:11434/v1").unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            validate_agent_base_url("http://localhost:8000/v1/").unwrap(),
            "http://localhost:8000/v1"
        );
        assert!(validate_agent_base_url("http://example.com/v1").is_err());
        assert!(validate_agent_base_url("https://user:pass@api.openai.com/v1").is_err());
        assert!(validate_agent_base_url("https://api.openai.com/v1?k=1").is_err());
    }

    #[test]
    fn test_strict_redaction_never_leaks_any_sentinel_secret() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let sentinels = [
            "SENTINEL_GOOGLE_PASS_9182",
            "SENTINEL_GOOGLE_2FA_SECRET_3746",
            "SENTINEL_GOOGLE_SMS_TOKEN_5521",
            "SENTINEL_GOOGLE_RECOVERY_4410",
            "SENTINEL_GOOGLE_PHONE_9911",
            "SENTINEL_CARD_NUMBER_4111222233334455",
            "SENTINEL_CARD_CVV_899",
            "SENTINEL_CARD_HOLDER_2003",
            "SENTINEL_CARD_ADDR_2004",
            "SENTINEL_CARD_NOTES_2005",
            "SENTINEL_AI_KEY_HINT_3001",
            "SENTINEL_AI_OAUTH_TOKEN_3002",
            "SENTINEL_AI_OAUTH_ACCOUNT_3003",
            "SENTINEL_SERVER_SSH_USER_4001",
            "SENTINEL_SERVER_SSH_CRED_4002",
            "SENTINEL_SERVER_PASSPHRASE_4003",
            "SENTINEL_SERVER_FINGERPRINT_4004",
            "SENTINEL_CF_API_TOKEN_5001",
            "SENTINEL_AGENT_API_KEY_6001",
        ];

        conn.execute(
            "INSERT INTO accounts (email, password, recovery, phone, secret, sms_url, status, group_name)
             VALUES ('alpha@gmail.com', 'SENTINEL_GOOGLE_PASS_9182', 'SENTINEL_GOOGLE_RECOVERY_4410',
                     'SENTINEL_GOOGLE_PHONE_9911', 'SENTINEL_GOOGLE_2FA_SECRET_3746',
                     'https://sms.example/api?t=SENTINEL_GOOGLE_SMS_TOKEN_5521', 'pro', 'work')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO payment_cards (name, issuer, last4, card_number, cvv, cardholder, billing_address,
                                        billing_amount, billing_currency, billing_cycle, expires_at, notes)
             VALUES ('alpha-card', 'VisaBank', '4455', 'SENTINEL_CARD_NUMBER_4111222233334455',
                     'SENTINEL_CARD_CVV_899', 'SENTINEL_CARD_HOLDER_2003', 'SENTINEL_CARD_ADDR_2004',
                     10.0, 'USD', 'year', '2026-12-10', 'SENTINEL_CARD_NOTES_2005')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO ai_subscriptions (name, provider, plan, key_hint, oauth_provider, oauth_account_id,
                                           oauth_token_json, billing_amount, billing_currency, billing_cycle, renews_at)
             VALUES ('alpha-ai', 'OpenAI', 'Plus', 'SENTINEL_AI_KEY_HINT_3001', 'codex',
                     'SENTINEL_AI_OAUTH_ACCOUNT_3003', '{\"access_token\":\"SENTINEL_AI_OAUTH_TOKEN_3002\"}',
                     20.0, 'USD', 'month', '2026-12-05')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO servers (name, host, port, username, auth_kind, credential, passphrase, host_fingerprint,
                                  status, cpu, memory, disk, billing_amount, billing_currency, billing_cycle, expires_at)
             VALUES ('alpha-vps', '10.10.0.1', 22, 'SENTINEL_SERVER_SSH_USER_4001', 'key',
                     'SENTINEL_SERVER_SSH_CRED_4002', 'SENTINEL_SERVER_PASSPHRASE_4003',
                     'SENTINEL_SERVER_FINGERPRINT_4004', 'online', 15.0, 40.0, 50.0,
                     5.0, 'USD', 'month', '2026-12-01')",
            [],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO cloudflare_connections (name, api_token) VALUES ('alpha-cf', 'SENTINEL_CF_API_TOKEN_5001')",
            [],
        )
        .unwrap();
        let cf_id = conn.last_insert_rowid();

        conn.execute(
            "INSERT INTO domains (name, registrar, billing_amount, billing_currency, billing_cycle, expires_at, cf_connection_id)
             VALUES ('alpha.dev', 'Cloudflare', 12.0, 'USD', 'year', '2026-12-12', ?1)",
            [cf_id],
        )
        .unwrap();

        database::set_setting(&conn, SETTING_AGENT_API_KEY, Some("SENTINEL_AGENT_API_KEY_6001")).unwrap();

        let outputs = vec![
            execute_get_workspace_summary(&conn).unwrap(),
            execute_search_assets(&conn, "alpha", None).unwrap(),
            execute_search_assets(&conn, "", Some("all")).unwrap(),
            execute_list_account_categories(&conn).unwrap(),
            execute_list_google_accounts(&conn, &json!({})).unwrap(),
            execute_get_renewals_and_spend(&conn, Some(365)).unwrap(),
            execute_get_server_status(&conn, None).unwrap(),
        ];
        let combined = serde_json::to_string(&outputs).unwrap();

        // 确认正常脱敏后的资产名称确实有返回，避免测试空跑
        assert!(combined.contains("alpha@gmail.com"));
        assert!(combined.contains("alpha-vps"));
        assert!(combined.contains("alpha.dev"));

        for sentinel in sentinels {
            assert!(
                !combined.contains(sentinel),
                "发现敏感字段泄露哨兵值: {}",
                sentinel
            );
        }
    }

    #[test]
    fn test_proposal_validation_and_transactional_apply_reject() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let srv = assets_db::create_server(
            &conn,
            assets_db::ServerInput {
                name: "SG-1".to_string(),
                host: "1.1.1.1".to_string(),
                port: Some(22),
                username: Some("root".to_string()),
                auth_kind: Some("password".to_string()),
                credential: Some("my-secret".to_string()),
                passphrase: None,
                region: None,
                os: None,
                kernel: None,
                collect_enabled: None,
                billing_amount: Some(5.0),
                billing_currency: Some("USD".to_string()),
                billing_cycle: Some("month".to_string()),
                expires_at: Some("2026-12-01".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();

        // 拒绝修改敏感字段
        let forbidden = build_update_asset_proposal(
            &conn,
            &json!({
                "asset_kind": "server",
                "asset_id": srv.id,
                "patch": { "credential": "hacked" },
                "reason": "test"
            }),
        );
        assert!(forbidden.is_err());

        // 合法提案队列：新增提醒 + 修改费用与到期日
        let p1 = build_create_reminder_proposal(&json!({
            "title": "检查 SG-1 续费",
            "due_at": "2026-12-20",
            "repeat": "month",
            "reason": "定期提醒"
        }))
        .unwrap();
        let p2 = build_update_asset_proposal(
            &conn,
            &json!({
                "asset_kind": "server",
                "asset_id": srv.id,
                "patch": { "billing_amount": 8.5, "expires_at": "2027-01-01", "tags": "prod,sg" },
                "reason": "续费调价"
            }),
        )
        .unwrap();

        let msg = insert_agent_message(&conn, "assistant", "已生成提案", &[p1.clone(), p2.clone()]).unwrap();
        // 确认尚未点击确认前并未写入数据库
        assert_eq!(assets_db::query_reminders(&conn).unwrap().len(), 0);
        assert_eq!(assets_db::require_server_by_id(&conn, srv.id).unwrap().billing_amount, Some(5.0));

        // 确认应用 p2
        let after_apply = apply_agent_proposal(&conn, msg.id, &p2.id).unwrap();
        assert_eq!(after_apply.proposals[1].status, "applied");
        let updated_srv = assets_db::require_server_by_id(&conn, srv.id).unwrap();
        assert_eq!(updated_srv.billing_amount, Some(8.5));
        assert_eq!(updated_srv.expires_at.as_deref(), Some("2027-01-01"));
        assert_eq!(updated_srv.tags.as_deref(), Some("prod,sg"));
        // 凭据原封不动
        assert_eq!(updated_srv.credential.as_deref(), Some("my-secret"));

        // 禁止重复应用
        assert!(apply_agent_proposal(&conn, msg.id, &p2.id).is_err());

        // 忽略 p1
        let after_reject = reject_agent_proposal(&conn, msg.id, &p1.id).unwrap();
        assert_eq!(after_reject.proposals[0].status, "rejected");
        assert_eq!(assets_db::query_reminders(&conn).unwrap().len(), 0);
    }

    #[test]
    fn test_max_tokens_bounds_and_sse_streaming_parser() {
        assert_eq!(normalize_max_tokens(0), 0);
        assert_eq!(normalize_max_tokens(128_000), 128_000);
        assert_eq!(normalize_max_tokens(2_000_000), 1_000_000);
        assert_eq!(normalize_max_tokens(10), 256);

        let cfg = LoadedAgentConfig {
            base_url: "https://api.example.com/v1".to_string(),
            api_key: String::new(),
            model: "gemini-4-hydrogen-xhigh".to_string(),
            max_tokens: 0,
            context_window: DEFAULT_CONTEXT_WINDOW,
            temperature: DEFAULT_TEMPERATURE,
            auto_compact: true,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            memory_enabled: true,
            custom_system_prompt: String::new(),
        };
        let auto_body = build_chat_request_body(&cfg, &[], false, None, true);
        assert!(auto_body.get("max_tokens").is_none());
        assert_eq!(auto_body.get("stream").and_then(|v| v.as_bool()), Some(true));
        assert_eq!(auto_body.get("temperature").and_then(|v| v.as_f64()), Some(0.2));

        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先检查续费\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"本月合计 \"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"¥205.00\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"search_\",\"arguments\":\"{\\\"query\\\":\"}}]}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"assets\",\"arguments\":\"\\\"vps\\\"}\"}}]}}]}\n",
            "data: [DONE]\n"
        );
        let parsed = parse_sse_stream_text_for_test(sse);
        assert_eq!(parsed.reasoning, "先检查续费");
        assert_eq!(parsed.content, "本月合计 ¥205.00");
        assert_eq!(parsed.tool_calls.len(), 1);
        assert_eq!(parsed.tool_calls[0].pointer("/function/name").and_then(|v| v.as_str()), Some("search_assets"));
        assert_eq!(parsed.tool_calls[0].pointer("/function/arguments").and_then(|v| v.as_str()), Some("{\"query\":\"vps\"}"));
    }

    #[test]
    fn test_agent_settings_extended_roundtrip_and_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let defaults = get_agent_settings(&conn).unwrap();
        assert_eq!(defaults.context_window, DEFAULT_CONTEXT_WINDOW);
        assert!((defaults.temperature - 0.2).abs() < f64::EPSILON);
        assert!(defaults.auto_compact);
        assert_eq!(defaults.reserve_tokens, DEFAULT_RESERVE_TOKENS);
        assert_eq!(defaults.keep_recent_tokens, DEFAULT_KEEP_RECENT_TOKENS);
        assert!(defaults.memory_enabled);
        assert!(defaults.custom_system_prompt.is_empty());

        let saved = save_agent_settings(
            &conn,
            &AgentSettingsInput {
                base_url: "https://api.openai.com/v1/".to_string(),
                api_key: Some("sk-test-secret-1234567890".to_string()),
                clear_api_key: None,
                model: "gpt-4o".to_string(),
                max_tokens: Some(32768),
                context_window: Some(9_999_999), // 钳制上限 2_000_000
                temperature: Some(3.5),           // 钳制上限 2.0
                auto_compact: Some(false),
                reserve_tokens: Some(100),        // 钳制下限 1024
                keep_recent_tokens: Some(900_000), // 钳制上限 500_000
                memory_enabled: Some(false),
                custom_system_prompt: Some("  始终附带服务器所在区域  ".to_string()),
            },
        )
        .unwrap();

        assert_eq!(saved.context_window, 2_000_000);
        assert!((saved.temperature - 2.0).abs() < f64::EPSILON);
        assert!(!saved.auto_compact);
        assert_eq!(saved.reserve_tokens, 1_024);
        assert_eq!(saved.keep_recent_tokens, 500_000);
        assert!(!saved.memory_enabled);
        assert_eq!(saved.custom_system_prompt, "始终附带服务器所在区域");

        // 仅传基础字段时保留扩展字段不丢失
        let partial = save_agent_settings(
            &conn,
            &AgentSettingsInput {
                base_url: "https://api.openai.com/v1".to_string(),
                api_key: None,
                clear_api_key: None,
                model: "gpt-4.1".to_string(),
                max_tokens: Some(65536),
                context_window: None,
                temperature: None,
                auto_compact: None,
                reserve_tokens: None,
                keep_recent_tokens: None,
                memory_enabled: None,
                custom_system_prompt: None,
            },
        )
        .unwrap();
        assert_eq!(partial.model, "gpt-4.1");
        assert_eq!(partial.context_window, 2_000_000);
        assert!(!partial.auto_compact);
    }

    #[test]
    fn test_parse_models_response_variants() {
        let openai = json!({
            "data": [
                { "id": "gpt-4o-mini", "owned_by": "openai", "context_window": 128000, "max_output_tokens": 16384 },
                { "id": "claude-3.7-sonnet", "provider": "anthropic", "top_provider": { "context_length": 200000, "max_completion_tokens": 64000 } },
                { "id": "gpt-4o-mini", "owned_by": "dup" }
            ]
        });
        let parsed = parse_models_response(&openai);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "claude-3.7-sonnet");
        assert_eq!(parsed[0].owned_by.as_deref(), Some("anthropic"));
        assert_eq!(parsed[0].context_window, Some(200_000));
        assert_eq!(parsed[0].max_output_tokens, Some(64_000));
        assert_eq!(parsed[1].id, "gpt-4o-mini");
        assert_eq!(parsed[1].context_window, Some(128_000));

        let ollama = json!({
            "models": [
                { "name": "qwen2.5:14b", "context_length": 32768.0, "max_output_tokens": "8192.0" },
                "llama3.1:8b"
            ]
        });
        let parsed_ollama = parse_models_response(&ollama);
        assert_eq!(parsed_ollama.len(), 2);
        assert_eq!(parsed_ollama[0].id, "llama3.1:8b");
        assert_eq!(parsed_ollama[1].context_window, Some(32_768));
        assert_eq!(parsed_ollama[1].max_output_tokens, Some(8_192));

        // 兼容 HTTP 200 返回 {"error": ...} 的网关错误提取
        let err_payload = json!({ "error": { "message": "Invalid API Key" } });
        assert_eq!(
            extract_api_error_message(&err_payload).as_deref(),
            Some("Invalid API Key")
        );
        assert!(extract_api_error_message(&openai).is_none());
    }

    #[test]
    fn test_pi_compaction_cut_point_and_token_estimation() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        assert_eq!(estimate_text_tokens(""), 0);
        assert!(estimate_text_tokens("测试人民币总支出 12345678") >= 8);
        assert_eq!(effective_threshold_tokens(128_000, 16_384), 111_616);

        let msgs = vec![
            AgentMessageItem {
                id: 1,
                session_id: "default".to_string(),
                role: "user".to_string(),
                content: "第一轮问题：".to_string() + &"资产说明".repeat(350),
                proposals: vec![],
                created_at: String::new(),
            },
            AgentMessageItem {
                id: 2,
                session_id: "default".to_string(),
                role: "assistant".to_string(),
                content: "第一轮回答：".to_string() + &"明细内容".repeat(350),
                proposals: vec![],
                created_at: String::new(),
            },
            AgentMessageItem {
                id: 3,
                session_id: "default".to_string(),
                role: "user".to_string(),
                content: "第二轮问题：查看香港节点".to_string(),
                proposals: vec![],
                created_at: String::new(),
            },
            AgentMessageItem {
                id: 4,
                session_id: "default".to_string(),
                role: "assistant".to_string(),
                content: "第二轮回答：香港节点正常。".to_string(),
                proposals: vec![],
                created_at: String::new(),
            },
        ];

        // keep_budget = 1000 时应保留第 2 轮(id 3, 4)，切分点精确落到 index=2（role == "user"）
        let cut = select_compaction_cut_index(&msgs, 1_000, 8_192, false).unwrap();
        assert_eq!(cut, 2);
        assert_eq!(msgs[cut].role, "user");

        // 自动压缩下全在保留区（cut_idx == 0 回退）也必须对齐到 user 边界，绝不能只留孤立 assistant
        let auto_fallback_cut = select_compaction_cut_index(&msgs, 20_000, 100_000, false).unwrap();
        assert_eq!(auto_fallback_cut, 2);
        assert_eq!(msgs[auto_fallback_cut].role, "user");

        // 仅 1 轮对话 [user, assistant] 不存在 index >= 1 的 user 边界，应返回 None 避免孤立 assistant 开头
        let single_turn = &msgs[2..4];
        assert_eq!(select_compaction_cut_index(single_turn, 20_000, 100_000, true), None);
        assert_eq!(select_compaction_cut_index(single_turn, 20_000, 100_000, false), None);

        // max_tokens == 0 时压缩请求不强行下发 max_tokens；显式 max_tokens > 0 时按 summary_cap 钳位
        let base_cfg = LoadedAgentConfig {
            base_url: "https://api.example.com/v1".to_string(),
            api_key: String::new(),
            model: "gemini-thinking".to_string(),
            max_tokens: 0,
            context_window: DEFAULT_CONTEXT_WINDOW,
            temperature: DEFAULT_TEMPERATURE,
            auto_compact: true,
            reserve_tokens: DEFAULT_RESERVE_TOKENS,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            memory_enabled: true,
            custom_system_prompt: String::new(),
        };
        assert_eq!(compaction_max_tokens_override(&base_cfg), None);
        let mut limited_cfg = base_cfg.clone();
        limited_cfg.max_tokens = 16_384;
        assert_eq!(compaction_max_tokens_override(&limited_cfg), Some(4_096));

        // build_compaction_prompt 总字符上限守卫：从最早的消息开始只归档放得下的完整轮次，其余留待后续压缩
        let huge_msgs: Vec<AgentMessageItem> = (1..=40)
            .map(|idx| AgentMessageItem {
                id: idx,
                session_id: "default".to_string(),
                role: if idx % 2 == 1 { "user" } else { "assistant" }.to_string(),
                content: format!("第 {} 条长日志：", idx) + &"数据".repeat(1_200),
                proposals: vec![],
                created_at: String::new(),
            })
            .collect();
        let prompt = build_compaction_prompt(None, &huge_msgs, None);
        let user_content = prompt[1].get("content").and_then(|v| v.as_str()).unwrap();
        assert!(user_content.chars().count() <= COMPACTION_TRANSCRIPT_MAX_CHARS + 500);
        assert!(user_content.contains("第 1 条长日志"));
        assert!(!user_content.contains("第 40 条长日志"));

        // 事务校验：正常落库、并发冲突拒绝、清空后拒绝幽灵摘要复活
        let u1 = insert_agent_message(&conn, "user", "第一轮问题", &[]).unwrap();
        let _a1 = insert_agent_message(&conn, "assistant", "第一轮回答", &[]).unwrap();
        let u2 = insert_agent_message(&conn, "user", "第二轮问题", &[]).unwrap();
        let _a2 = insert_agent_message(&conn, "assistant", "第二轮回答", &[]).unwrap();

        let saved_comp = persist_compaction_checked(
            &conn,
            None,
            u2.id,
            "## 目标与关注点\n摘要 V1",
            1200,
            None,
        )
        .unwrap();
        assert_eq!(saved_comp.compaction.first_kept_message_id, u2.id);
        assert_eq!(saved_comp.compaction.compacted_message_count, 2);
        assert!(saved_comp.compaction.tokens_after > 0);

        // 模拟并发旧压缩（仍携带 prev_compaction_id = None）晚到：必须被拒绝，不能倒退边界
        let stale_err = persist_compaction_checked(
            &conn,
            None,
            u1.id,
            "## 目标与关注点\n旧摘要",
            1200,
            None,
        );
        assert!(stale_err.is_err());
        assert_eq!(
            query_latest_compaction(&conn).unwrap().unwrap().id,
            saved_comp.compaction.id
        );

        // 验证 clear_agent_messages 同步清空 agent_compactions，且在途压缩落库必须被拒
        clear_agent_messages(&conn).unwrap();
        assert!(query_latest_compaction(&conn).unwrap().is_none());
        let ghost_err = persist_compaction_checked(
            &conn,
            Some(saved_comp.compaction.id),
            u2.id,
            "## 目标与关注点\n幽灵摘要",
            1200,
            None,
        );
        assert!(ghost_err.is_err());
        assert!(query_latest_compaction(&conn).unwrap().is_none());
    }

    #[test]
    fn test_hermes_local_memory_crud_budget_guard_and_markdown_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());
        let mem_dir = tmp.path().join("agent_memory");

        // 敏感凭据守卫：全部拒绝（含大小写绕过、OAuth/xAI/AWS/JWT 与 Luhn 银行卡）
        for bad in [
            "OpenAI Key 是 sk-abcdefghijklmnopqrstuvwxyz123456",
            "大写绕过测试 SK-ABCDEFGHIJKLMNOPQRSTUVWXYZ123456",
            "OAuth Secret: GOCSPX-abc1234567890xyz",
            "Google OAuth Token ya29.a0AfH6SMBx1234567890abcdef",
            "Google Refresh 1//0gAbCdEfGhIjKlMnOpQrStUvWx",
            "xAI Key: xai-abcdefghijklmnopqrstuvwxyz1234",
            "AWS Key AKIAIOSFODNN7EXAMPLE",
            "JWT eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "2FA otpauth://totp/Google:test@gmail.com?secret=JBSWY3DPEHPK3PXP",
            "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1rZXktdjE=",
            "常用卡号 4111-2222-3333-4455 备用",
            "无分隔卡号 4111222233334455 备用",
            "安全码 cvv: 899",
        ] {
            assert!(
                add_memory_entry(&conn, "memory", bad).is_err(),
                "敏感记忆未被拦截: {}",
                bad
            );
        }

        // 正常长业务编号（20位订单号、19位非Luhn Snowflake ID、含 cvc 子串主机名）不得误伤
        for safe in [
            "阿里云续费订单号 20261124000123456789 已核销",
            "告警通知频道 Snowflake ID 1234567890123456780",
            "新加坡反代主机名 mycvc2026.internal 负责静态缓存",
        ] {
            assert!(
                validate_memory_content_safety(safe).is_ok(),
                "正常业务内容被误拦: {}",
                safe
            );
        }

        // 正常偏好与工作区笔记写入 + 幂等去重
        let u1 = add_memory_entry(&conn, "user", "默认统一以人民币（CNY）汇报固定支出总额。").unwrap();
        let u1_dup = add_memory_entry(&conn, "user", "默认统一以人民币（CNY）汇报固定支出总额。").unwrap();
        assert_eq!(u1.id, u1_dup.id);
        let m1 = add_memory_entry(&conn, "memory", "讯猫节点位于香港，用于主博客反代与监控探针。").unwrap();

        // 通过 manage_memory 工具进行 replace（子串匹配）和 add
        let mut proposals = Vec::new();
        let replace_res = dispatch_agent_tool_with_options(
            &conn,
            "manage_memory",
            &json!({
                "action": "replace",
                "target": "memory",
                "match_text": "讯猫节点",
                "content": "讯猫节点（香港）承担主博客反代与长期探针任务。"
            }),
            &mut proposals,
            true,
        );
        assert_eq!(replace_res.get("saved").and_then(|v| v.as_bool()), Some(true));

        let updated_m1 = require_memory_entry_by_id(&conn, m1.id).unwrap();
        assert!(updated_m1.content.contains("长期探针任务"));

        // 预算上限测试（USER.md 1500 字符上限）
        for i in 0..8 {
            let chunk = format!("用户偏好条目 {}：{}", i, "测试".repeat(95));
            let res = add_memory_entry(&conn, "user", &chunk);
            if i >= 7 {
                assert!(res.is_err(), "超出 USER.md 1500 字符预算应拒绝写入");
            }
        }

        // 同步生成 USER.md 和 MEMORY.md 文件到临时目录并验证冻结快照
        sync_memory_files_to_dir(&conn, &mem_dir).unwrap();
        let user_md = std::fs::read_to_string(mem_dir.join("USER.md")).unwrap();
        let memory_md = std::fs::read_to_string(mem_dir.join("MEMORY.md")).unwrap();
        assert!(user_md.contains("人民币（CNY）"));
        assert!(memory_md.contains("讯猫节点（香港）"));

        let frozen = build_frozen_memory_prompt_block(&conn).unwrap();
        let sys = build_agent_system_prompt("2026-11-25", 7.25, true, &frozen, "", None);
        assert!(sys.contains("USER.md"));
        assert!(sys.contains("MEMORY.md"));
        assert!(sys.contains("讯猫节点（香港）"));

        // 工具 remove 删除确认
        let rm_res = dispatch_agent_tool_with_options(
            &conn,
            "manage_memory",
            &json!({
                "action": "remove",
                "target": "memory",
                "entry_id": m1.id
            }),
            &mut proposals,
            true,
        );
        assert_eq!(rm_res.get("saved").and_then(|v| v.as_bool()), Some(true));
        assert!(query_memory_entries(&conn, Some("memory")).unwrap().is_empty());
    }

    #[test]
    fn test_await_with_cancel_aborts_pending_future() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let flag = Arc::new(AtomicBool::new(false));
            let flag_clone = flag.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                flag_clone.store(true, Ordering::SeqCst);
            });
            let pending = async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok::<(), String>(())
            };
            let started = Instant::now();
            let res = await_with_cancel(pending, Some(&flag)).await;
            assert!(res.is_err());
            assert!(started.elapsed() < Duration::from_secs(2));
        });
    }

    #[test]
    fn test_account_categories_and_group_move_proposals() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        let work_cat = assets_db::create_account_category(
            &conn,
            &assets_db::AccountCategoryInput {
                name: "主力工作".to_string(),
                color: Some("emerald".to_string()),
                sort_order: Some(0),
            },
        )
        .unwrap();

        conn.execute(
            "INSERT INTO accounts (email, password, status, country, group_name, remark)
             VALUES ('a@gmail.com', 'pw1', 'pro', 'US', '主力工作', '主用')",
            [],
        )
        .unwrap();
        let id_a = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO accounts (email, password, status, country, group_name)
             VALUES ('b@gmail.com', 'pw2', 'inactive', 'JP', 'free-tag')",
            [],
        )
        .unwrap();
        let id_b = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO accounts (email, password, status, country, group_name)
             VALUES ('c@gmail.com', 'pw3', 'ultra', 'SG', NULL)",
            [],
        )
        .unwrap();
        let id_c = conn.last_insert_rowid();

        // 分组盘点：正式分组计数、未分类计数、未登记自由标签
        let summary = execute_list_account_categories(&conn).unwrap();
        assert_eq!(summary["total_active_accounts"], 3);
        assert_eq!(summary["uncategorized_count"], 1);
        assert_eq!(summary["categories"][0]["name"], "主力工作");
        assert_eq!(summary["categories"][0]["account_count"], 1);
        assert_eq!(summary["unregistered_tags"][0]["name"], "free-tag");
        assert_eq!(summary["unregistered_tags"][0]["account_count"], 1);

        // 账号过滤与分页
        let by_group = execute_list_google_accounts(&conn, &json!({ "group": "主力工作" })).unwrap();
        assert_eq!(by_group["total_matched"], 1);
        assert_eq!(by_group["accounts"][0]["email"], "a@gmail.com");
        assert_eq!(by_group["accounts"][0]["remark"], "主用");

        let uncat = execute_list_google_accounts(&conn, &json!({ "group": "__uncategorized__" })).unwrap();
        assert_eq!(uncat["total_matched"], 1);
        assert_eq!(uncat["accounts"][0]["email"], "c@gmail.com");

        let by_status = execute_list_google_accounts(&conn, &json!({ "status": "ultra" })).unwrap();
        assert_eq!(by_status["total_matched"], 1);
        assert_eq!(by_status["accounts"][0]["email"], "c@gmail.com");

        let paged = execute_list_google_accounts(&conn, &json!({ "limit": 2, "offset": 0 })).unwrap();
        assert_eq!(paged["total_matched"], 3);
        assert_eq!(paged["returned"], 2);
        assert_eq!(paged["has_more"], true);

        // 创建分组提案并应用
        let p_create = build_manage_account_category_proposal(
            &conn,
            &json!({
                "action": "create",
                "name": "备用池",
                "color": "amber",
                "reason": "新增备用池"
            }),
        )
        .unwrap();
        let msg_create = insert_agent_message(&conn, "assistant", "创建分组", &[p_create.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_create.id, &p_create.id).unwrap();
        assert!(assets_db::find_account_category_by_name_ci(&conn, "备用池")
            .unwrap()
            .is_some());

        // 批量 replace 移动并自动创建缺失分组 "AI 测试"
        let p_move_replace = build_move_accounts_to_group_proposal(
            &conn,
            &json!({
                "account_ids": [id_b],
                "emails": ["C@GMAIL.COM"],
                "mode": "replace",
                "groups": ["AI 测试"],
                "create_missing_categories": true,
                "reason": "归档测试号"
            }),
        )
        .unwrap();
        assert!(p_move_replace.diffs.iter().any(|d| d.field == "create_categories"));
        let msg_move = insert_agent_message(&conn, "assistant", "移动分组", &[p_move_replace.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_move.id, &p_move_replace.id).unwrap();
        assert!(assets_db::find_account_category_by_name_ci(&conn, "AI 测试")
            .unwrap()
            .is_some());
        assert_eq!(
            database::get_account_by_id(&conn, id_b).unwrap().group_name.as_deref(),
            Some("AI 测试")
        );
        assert_eq!(
            database::get_account_by_id(&conn, id_c).unwrap().group_name.as_deref(),
            Some("AI 测试")
        );
        let hist_b = database::get_account_history(&conn, id_b).unwrap();
        assert!(hist_b.iter().any(|h| h.field_name == "group_name" && h.new_value.as_deref() == Some("AI 测试")));

        // add 模式追加分组
        let p_add = build_move_accounts_to_group_proposal(
            &conn,
            &json!({
                "account_ids": [id_b],
                "mode": "add",
                "groups": ["备用池"],
                "reason": "追加分组"
            }),
        )
        .unwrap();
        let msg_add = insert_agent_message(&conn, "assistant", "追加分组", &[p_add.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_add.id, &p_add.id).unwrap();
        assert_eq!(
            database::get_account_by_id(&conn, id_b).unwrap().group_name.as_deref(),
            Some("AI 测试\n备用池")
        );

        // remove 模式移除分组
        let p_rm = build_move_accounts_to_group_proposal(
            &conn,
            &json!({
                "account_ids": [id_b],
                "mode": "remove",
                "groups": ["备用池"],
                "reason": "移除备用池"
            }),
        )
        .unwrap();
        let msg_rm = insert_agent_message(&conn, "assistant", "移除分组", &[p_rm.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_rm.id, &p_rm.id).unwrap();
        assert_eq!(
            database::get_account_by_id(&conn, id_b).unwrap().group_name.as_deref(),
            Some("AI 测试")
        );

        // 重命名分组（应同步更新关联账号且不报嵌套事务错误）
        let p_rename = build_manage_account_category_proposal(
            &conn,
            &json!({
                "action": "update",
                "category_id": work_cat.id,
                "name": "核心办公",
                "color": "cyan",
                "reason": "统一命名"
            }),
        )
        .unwrap();
        let msg_rename = insert_agent_message(&conn, "assistant", "重命名分组", &[p_rename.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_rename.id, &p_rename.id).unwrap();
        assert_eq!(
            database::get_account_by_id(&conn, id_a).unwrap().group_name.as_deref(),
            Some("核心办公")
        );

        // 删除分组（仅移除标签，保留账号）
        let p_del = build_manage_account_category_proposal(
            &conn,
            &json!({
                "action": "delete",
                "current_name": "AI 测试",
                "reason": "清理分组"
            }),
        )
        .unwrap();
        let msg_del = insert_agent_message(&conn, "assistant", "删除分组", &[p_del.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_del.id, &p_del.id).unwrap();
        assert!(assets_db::find_account_category_by_name_ci(&conn, "AI 测试")
            .unwrap()
            .is_none());
        assert_eq!(database::get_account_by_id(&conn, id_b).unwrap().group_name, None);
        assert_eq!(database::get_account_by_id(&conn, id_c).unwrap().group_name, None);
    }

    #[test]
    fn test_google_account_patch_reminder_and_lifecycle_proposals() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = open_temp_db(tmp.path());

        conn.execute(
            "INSERT INTO accounts (email, password, secret, sms_url, recovery, phone, status, country, reg_year, remark)
             VALUES ('target@gmail.com', 'pw-stay', 'sec-stay', 'https://sms.example/t=1', 'rec@mail.com', '+1555000', 'inactive', 'US', '2022', '旧备注')",
            [],
        )
        .unwrap();
        let acc_id = conn.last_insert_rowid();

        let srv = assets_db::create_server(
            &conn,
            assets_db::ServerInput {
                name: "JP-1".to_string(),
                host: "2.2.2.2".to_string(),
                port: Some(22),
                username: Some("root".to_string()),
                auth_kind: Some("password".to_string()),
                credential: Some("cred".to_string()),
                passphrase: None,
                region: None,
                os: None,
                kernel: None,
                collect_enabled: None,
                billing_amount: None,
                billing_currency: None,
                billing_cycle: None,
                expires_at: None,
                tags: None,
                notes: None,
            },
        )
        .unwrap();

        // 拒绝修改 Google 敏感字段与跨资产类型字段
        for forbidden_field in ["password", "secret", "sms_url", "recovery", "phone", "email"] {
            let mut patch = Map::new();
            patch.insert(forbidden_field.to_string(), json!("bad"));
            assert!(build_update_asset_proposal(
                &conn,
                &json!({
                    "asset_kind": "google",
                    "asset_id": acc_id,
                    "patch": Value::Object(patch),
                    "reason": "test"
                }),
            )
            .is_err());
        }
        assert!(build_update_asset_proposal(
            &conn,
            &json!({
                "asset_kind": "server",
                "asset_id": srv.id,
                "patch": { "status": "pro" },
                "reason": "cross-kind forbidden"
            }),
        )
        .is_err());

        // 合法修改 Google 非敏感字段
        let p_patch = build_update_asset_proposal(
            &conn,
            &json!({
                "asset_kind": "google",
                "asset_id": acc_id,
                "patch": {
                    "status": "pro",
                    "country": "JP",
                    "reg_year": "2024",
                    "remark": "已续费"
                },
                "reason": "更新非敏感资料"
            }),
        )
        .unwrap();
        let msg_patch = insert_agent_message(&conn, "assistant", "更新账号", &[p_patch.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_patch.id, &p_patch.id).unwrap();

        let updated = database::get_account_by_id(&conn, acc_id).unwrap();
        assert_eq!(updated.status, "pro");
        assert_eq!(updated.country.as_deref(), Some("JP"));
        assert_eq!(updated.reg_year.as_deref(), Some("2024"));
        assert_eq!(updated.remark.as_deref(), Some("已续费"));
        assert_eq!(updated.password, "pw-stay");
        assert_eq!(updated.secret.as_deref(), Some("sec-stay"));

        let hist = database::get_account_history(&conn, acc_id).unwrap();
        assert!(hist.iter().any(|h| h.field_name == "status" && h.new_value.as_deref() == Some("pro")));
        let locked: i64 = conn
            .query_row(
                "SELECT manual_status_locked FROM account_probes WHERE account_id = ?1",
                [acc_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(locked, 1);

        // 提醒全生命周期：update / complete / reopen / delete
        let rem = assets_db::create_reminder(
            &conn,
            &assets_db::ReminderInput {
                title: "续费检查".to_string(),
                note: None,
                due_at: "2026-12-25".to_string(),
                repeat: Some("none".to_string()),
                lead_days: Some(3),
                ref_kind: None,
                ref_id: None,
            },
        )
        .unwrap();
        let p_upd = build_manage_reminder_proposal(
            &conn,
            &json!({ "action": "update", "reminder_id": rem.id, "title": "年度续费检查", "due_at": "2026-12-28", "reason": "延期" }),
        )
        .unwrap();
        let msg_r1 = insert_agent_message(&conn, "assistant", "更新提醒", &[p_upd.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_r1.id, &p_upd.id).unwrap();
        assert_eq!(assets_db::get_reminder_by_id(&conn, rem.id).unwrap().title, "年度续费检查");

        let p_done = build_manage_reminder_proposal(
            &conn,
            &json!({ "action": "complete", "reminder_id": rem.id, "reason": "已完成" }),
        )
        .unwrap();
        let msg_r2 = insert_agent_message(&conn, "assistant", "完成提醒", &[p_done.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_r2.id, &p_done.id).unwrap();
        assert!(assets_db::get_reminder_by_id(&conn, rem.id).unwrap().done);

        let p_reopen = build_manage_reminder_proposal(
            &conn,
            &json!({ "action": "reopen", "reminder_id": rem.id, "reason": "需复查" }),
        )
        .unwrap();
        let msg_r3 = insert_agent_message(&conn, "assistant", "重开提醒", &[p_reopen.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_r3.id, &p_reopen.id).unwrap();
        assert!(!assets_db::get_reminder_by_id(&conn, rem.id).unwrap().done);

        let p_del_r = build_manage_reminder_proposal(
            &conn,
            &json!({ "action": "delete", "reminder_id": rem.id, "reason": "不再需要" }),
        )
        .unwrap();
        let msg_r4 = insert_agent_message(&conn, "assistant", "删除提醒", &[p_del_r.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_r4.id, &p_del_r.id).unwrap();
        assert!(assets_db::get_reminder_by_id(&conn, rem.id).is_err());

        // 账号软删除 / 回收站查询 / 恢复（拒绝永久 purge）
        assert!(build_google_accounts_lifecycle_proposal(
            &conn,
            &json!({ "action": "purge", "account_ids": [acc_id], "reason": "forbidden" }),
        )
        .is_err());

        let p_soft = build_google_accounts_lifecycle_proposal(
            &conn,
            &json!({ "action": "soft_delete", "emails": ["target@gmail.com"], "reason": "暂时停用" }),
        )
        .unwrap();
        let msg_l1 = insert_agent_message(&conn, "assistant", "移入回收站", &[p_soft.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_l1.id, &p_soft.id).unwrap();

        let in_trash = execute_list_google_accounts(&conn, &json!({ "deleted_only": true })).unwrap();
        assert_eq!(in_trash["total_matched"], 1);
        assert_eq!(in_trash["accounts"][0]["deleted"], true);

        let p_restore = build_google_accounts_lifecycle_proposal(
            &conn,
            &json!({ "action": "restore", "account_ids": [acc_id], "reason": "重新启用" }),
        )
        .unwrap();
        let msg_l2 = insert_agent_message(&conn, "assistant", "恢复账号", &[p_restore.clone()]).unwrap();
        apply_agent_proposal(&conn, msg_l2.id, &p_restore.id).unwrap();

        let active = execute_list_google_accounts(&conn, &json!({ "query": "target@gmail.com" })).unwrap();
        assert_eq!(active["total_matched"], 1);
        assert_eq!(active["accounts"][0]["deleted"], false);
    }
}
