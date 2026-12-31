use base64::engine::general_purpose::{URL_SAFE_NO_PAD};
use base64::Engine;
use chrono::{DateTime, Utc};
use rand::RngCore;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

use crate::database;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const OAUTH_SESSION_TIMEOUT: Duration = Duration::from_secs(300);

const CLOUD_CODE_DAILY_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
const CLOUD_CODE_PROD_BASE_URL: &str = "https://cloudcode-pa.googleapis.com";
const LOAD_CODE_ASSIST_PATH: &str = "v1internal:loadCodeAssist";
const ONBOARD_USER_PATH: &str = "v1internal:onboardUser";
const FETCH_AVAILABLE_MODELS_PATH: &str = "v1internal:fetchAvailableModels";
const RETRIEVE_USER_QUOTA_SUMMARY_PATH: &str = "v1internal:retrieveUserQuotaSummary";
const DEFAULT_CLOUD_CODE_IDE_VERSION: &str = "2.25.0";
const DEFAULT_CLOUD_CODE_CL: &str = "1003475615";
const DEFAULT_GOOGLE_API_NODEJS_CLIENT_VERSION: &str = "10.3.0";
const DEFAULT_X_GOOG_API_CLIENT_NODE_VERSION: &str = "22.21.1";
const NATIVE_OAUTH_USER_AGENT: &str = "vscode/1.X.X (Antigravity/4.3.0)";
const ONBOARD_POLL_DELAY_MS: u64 = 500;
const ONBOARD_MAX_POLLS: usize = 12;

const STREAM_GENERATE_CONTENT_PATH: &str = "v1internal:streamGenerateContent?alt=sse";
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(12);
const PREFLIGHT_USER_AGENT: &str =
    "antigravity/2.25.0 (aidev_client; os_type=linux; arch=amd64; cl=1003475615)";
const PREFLIGHT_CANDIDATE_MODELS: &[&str] = &[
    "gemini-2.5-flash-lite",
    "gemini-2.5-flash",
    "gemini-3-flash",
];
const ANTIGRAVITY_SYSTEM_PROMPT: &str = "You are Antigravity, a powerful agentic AI coding assistant designed by the Google Deepmind team working on Advanced Agentic Coding.You are pair programming with a USER to solve their coding task.The task may require creating a new codebase, modifying or debugging an existing codebase, or simply answering a question.**Absolute paths only****Proactiveness**";

pub const SETTING_GEMINI_CLIENT_ID: &str = "oauth.gemini.client_id";
pub const SETTING_GEMINI_CLIENT_SECRET: &str = "oauth.gemini.client_secret";

#[derive(Debug, Clone)]
pub struct GeminiOAuthOverride {
    pub client_id: String,
    pub client_secret: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GeminiOAuthConfigView {
    pub configured: bool,
    pub source: String,
    pub client_id_hint: Option<String>,
    pub has_client_secret: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct GeminiOAuthConfigInput {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub raw_json: Option<String>,
    #[serde(default)]
    pub clear: Option<bool>,
}

fn mask_client_id(id: &str) -> String {
    let chars: Vec<char> = id.trim().chars().collect();
    if chars.len() <= 12 {
        return id.trim().to_string();
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars[chars.len() - 6..].iter().collect();
    format!("{}…{}", head, tail)
}

/// 解析 Google Cloud Console 下载的 OAuth 客户端 JSON 或扁平 JSON
pub fn parse_gemini_oauth_json(raw: &str) -> Result<(String, Option<String>), String> {
    let val: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|_| "OAuth 配置不是有效的 JSON 格式".to_string())?;
    let section = val
        .get("installed")
        .or_else(|| val.get("web"))
        .unwrap_or(&val);
    let client_id = section
        .get("client_id")
        .or_else(|| section.get("clientId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "JSON 中缺少 client_id 字段".to_string())?
        .to_string();
    let client_secret = section
        .get("client_secret")
        .or_else(|| section.get("clientSecret"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok((client_id, client_secret))
}

fn extract_js_string_const(source: &str, name: &str) -> Option<String> {
    let idx = source.find(name)?;
    let rest = &source[idx + name.len()..];
    let eq_idx = rest.find('=')?;
    let after_eq = rest[eq_idx + 1..].trim_start();
    let quote = after_eq.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let inner = &after_eq[1..];
    let end = inner.find(quote)?;
    let val = inner[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
}

fn candidate_gemini_cli_oauth_files() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let rel = Path::new("@google")
        .join("gemini-cli-core")
        .join("dist")
        .join("src")
        .join("code_assist")
        .join("oauth2.js");

    if let Ok(appdata) = std::env::var("APPDATA") {
        paths.push(PathBuf::from(&appdata).join("npm").join("node_modules").join(&rel));
        paths.push(
            PathBuf::from(&appdata)
                .join("npm")
                .join("node_modules")
                .join("@google")
                .join("gemini-cli")
                .join("node_modules")
                .join(&rel),
        );
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        paths.push(
            PathBuf::from(&local_app)
                .join("pnpm")
                .join("global")
                .join("5")
                .join("node_modules")
                .join(&rel),
        );
    }
    if let Some(home) = dirs::home_dir() {
        paths.push(home.join(".npm-global").join("lib").join("node_modules").join(&rel));
        paths.push(home.join(".pnpm-global").join("node_modules").join(&rel));
    }
    paths.push(PathBuf::from("/opt/homebrew/lib/node_modules").join(&rel));
    paths.push(PathBuf::from("/usr/local/lib/node_modules").join(&rel));
    paths
}

fn discover_local_gemini_cli_oauth() -> Option<GeminiOAuthOverride> {
    for path in candidate_gemini_cli_oauth_files() {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Some(client_id) = extract_js_string_const(&content, "OAUTH_CLIENT_ID") {
            let client_secret = extract_js_string_const(&content, "OAUTH_CLIENT_SECRET");
            return Some(GeminiOAuthOverride {
                client_id,
                client_secret,
            });
        }
    }
    None
}

pub fn load_gemini_oauth_override(conn: &Connection) -> Option<GeminiOAuthOverride> {
    let client_id = database::get_setting(conn, SETTING_GEMINI_CLIENT_ID)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let client_secret = database::get_setting(conn, SETTING_GEMINI_CLIENT_SECRET)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some(GeminiOAuthOverride {
        client_id,
        client_secret,
    })
}

fn resolve_gemini_credentials(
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
    if let Some(env_id) = resolve_oauth_env("GOOGLE_MANAGER_GEMINI_CLIENT_ID", None) {
        let env_secret = resolve_oauth_env("GOOGLE_MANAGER_GEMINI_CLIENT_SECRET", None);
        return Some((env_id, env_secret, "环境变量"));
    }
    if let Some(built_id) = option_env!("GOOGLE_MANAGER_GEMINI_CLIENT_ID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let built_secret = option_env!("GOOGLE_MANAGER_GEMINI_CLIENT_SECRET")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return Some((built_id.to_string(), built_secret, "内置构建配置"));
    }
    if let Some(cli) = discover_local_gemini_cli_oauth() {
        return Some((cli.client_id, cli.client_secret, "本机 Gemini CLI"));
    }
    None
}

pub fn get_gemini_oauth_config(conn: &Connection) -> GeminiOAuthConfigView {
    let db_override = load_gemini_oauth_override(conn);
    if let Some((cid, csec, source)) = resolve_gemini_credentials(db_override.as_ref()) {
        GeminiOAuthConfigView {
            configured: true,
            source: source.to_string(),
            client_id_hint: Some(mask_client_id(&cid)),
            has_client_secret: csec.is_some(),
        }
    } else {
        GeminiOAuthConfigView {
            configured: false,
            source: "未配置".to_string(),
            client_id_hint: None,
            has_client_secret: false,
        }
    }
}

pub fn save_gemini_oauth_config(
    conn: &Connection,
    input: &GeminiOAuthConfigInput,
) -> Result<GeminiOAuthConfigView, String> {
    if input.clear == Some(true) {
        database::set_setting(conn, SETTING_GEMINI_CLIENT_ID, None)?;
        database::set_setting(conn, SETTING_GEMINI_CLIENT_SECRET, None)?;
        return Ok(get_gemini_oauth_config(conn));
    }

    let (client_id, client_secret) = if let Some(ref raw) = input.raw_json {
        if !raw.trim().is_empty() {
            parse_gemini_oauth_json(raw)?
        } else {
            let id = input
                .client_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "请填写 Gemini OAuth Client ID 或粘贴 Google OAuth JSON".to_string())?
                .to_string();
            let sec = input
                .client_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            (id, sec)
        }
    } else {
        let id = input
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "请填写 Gemini OAuth Client ID 或粘贴 Google OAuth JSON".to_string())?
            .to_string();
        let sec = input
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (id, sec)
    };

    let prev_client_id = database::get_setting(conn, SETTING_GEMINI_CLIENT_ID)?;
    let used_raw_json = input
        .raw_json
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let client_id_changed = prev_client_id.as_deref() != Some(client_id.as_str());

    database::set_setting(conn, SETTING_GEMINI_CLIENT_ID, Some(&client_id))?;
    if let Some(ref sec) = client_secret {
        database::set_setting(conn, SETTING_GEMINI_CLIENT_SECRET, Some(sec))?;
    } else if used_raw_json || client_id_changed || input.client_secret.is_some() {
        database::set_setting(conn, SETTING_GEMINI_CLIENT_SECRET, None)?;
    }

    Ok(get_gemini_oauth_config(conn))
}

#[derive(Clone)]
pub struct AiOAuthProvider {
    pub mode: &'static str, // "loopback" | "code"
    pub client_id: String,
    pub client_secret: Option<String>,
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub redirect_uri: &'static str,
    pub scope: &'static str,
    pub userinfo_url: Option<&'static str>,
    pub usage_url: &'static str,
    pub monthly_usage_url: Option<&'static str>,
    #[allow(dead_code)]
    pub profile_url: Option<&'static str>,
}

fn resolve_oauth_env(name: &str, compile_time: Option<&'static str>) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            compile_time
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

#[allow(dead_code)]
pub fn get_provider(id: &str) -> Result<AiOAuthProvider, String> {
    get_provider_with_override(id, None)
}

pub fn get_provider_with_override(
    id: &str,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> Result<AiOAuthProvider, String> {
    match id {
        "openai" => Ok(AiOAuthProvider {
            mode: "loopback",
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".to_string(),
            client_secret: None,
            authorize_url: "https://auth.openai.com/oauth/authorize",
            token_url: "https://auth.openai.com/oauth/token",
            redirect_uri: "http://localhost:1455/auth/callback",
            scope: "openid profile email offline_access",
            userinfo_url: None,
            usage_url: "https://chatgpt.com/backend-api/wham/usage",
            monthly_usage_url: None,
            profile_url: None,
        }),
        "claude" => Ok(AiOAuthProvider {
            mode: "code",
            client_id: "9d1c250a-e61b-44d9-88ed-5944d1962f5e".to_string(),
            client_secret: None,
            authorize_url: "https://claude.com/cai/oauth/authorize",
            token_url: "https://platform.claude.com/v1/oauth/token",
            redirect_uri: "https://platform.claude.com/oauth/code/callback",
            scope: "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload",
            userinfo_url: None,
            usage_url: "https://api.anthropic.com/api/oauth/usage",
            monthly_usage_url: None,
            profile_url: None,
        }),
        "grok" => Ok(AiOAuthProvider {
            mode: "loopback",
            client_id: "b1a00492-073a-47ea-816f-4c329264a828".to_string(),
            client_secret: None,
            authorize_url: "https://auth.x.ai/oauth2/authorize",
            token_url: "https://auth.x.ai/oauth2/token",
            redirect_uri: "http://127.0.0.1:56121/callback",
            scope: "openid profile email offline_access grok-cli:access api:access",
            userinfo_url: Some("https://auth.x.ai/oauth2/userinfo"),
            usage_url: "https://cli-chat-proxy.grok.com/v1/billing?format=credits",
            monthly_usage_url: Some("https://cli-chat-proxy.grok.com/v1/billing"),
            profile_url: None,
        }),
        "gemini" => {
            let (client_id, client_secret, _source) = resolve_gemini_credentials(gemini_override)
                .ok_or_else(|| {
                    "GEMINI_OAUTH_NOT_CONFIGURED:Gemini OAuth 尚未配置凭据。请点击「Gemini OAuth 配置」粘贴 Client ID / JSON，或在发布仓库 Secrets 中设置 GOOGLE_MANAGER_GEMINI_CLIENT_ID。".to_string()
                })?;
            Ok(AiOAuthProvider {
                mode: "loopback",
                client_id,
                client_secret,
                authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
                token_url: "https://oauth2.googleapis.com/token",
                redirect_uri: "http://localhost:0/oauth2callback",
                scope: "openid https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile https://www.googleapis.com/auth/cclog https://www.googleapis.com/auth/experimentsandconfigs https://www.googleapis.com/auth/aicode",
                userinfo_url: Some("https://openidconnect.googleapis.com/v1/userinfo"),
                usage_url: "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary",
                monthly_usage_url: None,
                profile_url: Some("https://daily-cloudcode-pa.googleapis.com/v1internal:loadCodeAssist"),
            })
        }
        "colab" => {
            let (client_id, client_secret, _source) = crate::colab_probe::resolve_colab_credentials(gemini_override)
                .ok_or_else(|| {
                    "COLAB_OAUTH_NOT_CONFIGURED:Colab OAuth 尚未配置凭据。可在「检测设置」粘贴 Colab OAuth Client ID / JSON，或安装 VS Code Colab 扩展自动发现；也可直接使用独立浏览器兜底探测。".to_string()
                })?;
            Ok(AiOAuthProvider {
                mode: "loopback",
                client_id,
                client_secret,
                authorize_url: "https://accounts.google.com/o/oauth2/v2/auth",
                token_url: "https://oauth2.googleapis.com/token",
                redirect_uri: "http://localhost:0/oauth2callback",
                scope: "openid https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/colaboratory",
                userinfo_url: Some("https://openidconnect.googleapis.com/v1/userinfo"),
                usage_url: "https://colab.pa.googleapis.com/v1/user-info",
                monthly_usage_url: Some("https://colab.research.google.com/tun/m/ccu-info"),
                profile_url: None,
            })
        }
        _ => Err("不支持的 AI 授权服务商".to_string()),
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct QuotaWindow {
    pub label: String,
    pub used_percent: Option<f64>,
    pub remaining: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub unit: Option<String>,
    pub model: Option<String>,
    pub resets_at: Option<String>,
    pub window_seconds: Option<i64>,
    #[serde(default)]
    pub stale: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NormalizedUsage {
    pub source: String,
    pub scope: String,
    pub scope_note: String,
    pub plan: Option<String>,
    pub status: String, // "available" | "unavailable" | "stale"
    pub unavailable_reason: Option<String>,
    pub checked_at: String,
    pub windows: Vec<QuotaWindow>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct StoredOAuthTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub id_token: Option<String>,
    pub token_expires_at: String,
    pub account_id: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_gcp_tos: Option<bool>,
}

/// 仅在一次请求内保留历次轮换前的令牌，错误脱敏后即释放，不随结果返回。
#[derive(Default)]
struct TokenHistory(Vec<String>);

impl TokenHistory {
    fn replace(&mut self, current: &mut StoredOAuthTokens, updated: StoredOAuthTokens) {
        let old = std::mem::replace(current, updated);
        self.0.push(old.access_token);
        self.0.extend(old.refresh_token);
        self.0.extend(old.id_token);
    }
}

const REDACTED_TOKEN: &str = "[令牌已隐藏]";
/// 错误正文可能截断令牌或改写其中的分隔符，与令牌连续相同达到这么多字符即隐去。
const REDACT_MIN_FRAGMENT: usize = 12;

/// 把本次请求用过的全部令牌从错误文本中隐去，保留下来的令牌连续片段必短于 REDACT_MIN_FRAGMENT 个字符。
fn redact_request_tokens(text: &str, tokens: &StoredOAuthTokens, history: &TokenHistory) -> String {
    let secrets: Vec<Vec<char>> = [
        Some(&tokens.access_token),
        tokens.refresh_token.as_ref(),
        tokens.id_token.as_ref(),
    ]
        .into_iter()
        .flatten()
        .chain(&history.0)
        .filter(|s| !s.is_empty())
        .flat_map(|s| {
            let trimmed = s.trim();
            let extra = (!trimmed.is_empty() && trimmed != s.as_str()).then_some(trimmed);
            std::iter::once(s.as_str()).chain(extra)
        })
        .map(|value| value.chars().collect::<Vec<char>>())
        .collect();
    // 遮蔽符与令牌字符不相交，避免文案自身或它与前后正文拼出敏感值。
    let mut buffer = [0; 4];
    let marker: &str = if secrets.iter().flatten().any(|&ch| REDACTED_TOKEN.contains(ch)) {
        let used: HashSet<char> = secrets.iter().flatten().copied().collect();
        ('█'..=char::MAX)
            .chain('!'..'█')
            .find(|ch| !used.contains(ch))
            .map(|ch| ch.encode_utf8(&mut buffer))
            .unwrap_or_default()
    } else {
        REDACTED_TOKEN
    };
    let (long, short): (Vec<_>, Vec<_>) =
        secrets.iter().partition(|s| s.len() >= REDACT_MIN_FRAGMENT);
    let fragments: HashSet<&[char]> = long
        .iter()
        .flat_map(|s| s.windows(REDACT_MIN_FRAGMENT))
        .collect();

    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut hidden_until = 0;
    for (i, ch) in chars.iter().enumerate() {
        let rest = &chars[i..];
        let mut matched = short
            .iter()
            .filter(|s| rest.starts_with(s.as_slice()))
            .map(|s| s.len())
            .max()
            .unwrap_or(0);
        if rest
            .get(..REDACT_MIN_FRAGMENT)
            .is_some_and(|window| fragments.contains(window))
        {
            matched = REDACT_MIN_FRAGMENT;
        }
        if matched > 0 {
            if i >= hidden_until && !out.ends_with(marker) {
                out.push_str(marker);
            }
            hidden_until = hidden_until.max(i + matched);
        }
        if i >= hidden_until {
            out.push(*ch);
        }
    }
    out
}

const MAX_TOKEN_LIFETIME_SECS: i64 = 365 * 24 * 3600;

/// expires_in 由服务商给出，过大的值直接相加会 panic，故先限制上限。
fn token_expires_at(expires_in: i64) -> String {
    let now = Utc::now();
    chrono::Duration::try_seconds(expires_in.min(MAX_TOKEN_LIFETIME_SECS))
        .and_then(|lifetime| now.checked_add_signed(lifetime))
        .unwrap_or(now)
        .to_rfc3339()
}

/// 授权范围不足是令牌自身的问题；Google 可能只给出通用的 PERMISSION_DENIED，此时靠错误文案识别。
pub(crate) fn is_scope_insufficient(reason_code: Option<&str>, message: Option<&str>) -> bool {
    reason_code.is_some_and(|r| r.trim().eq_ignore_ascii_case("ACCESS_TOKEN_SCOPE_INSUFFICIENT"))
        || message.is_some_and(|m| {
            m.to_ascii_lowercase()
                .contains("insufficient authentication scopes")
        })
}

fn scope_meta(provider: &str) -> (&'static str, &'static str, &'static str) {
    match provider {
        "openai" => (
            "openai-wham",
            "codex",
            "此处为 Codex 额度，不包含 ChatGPT 网页聊天、图片或深度研究的分类额度。",
        ),
        "claude" => (
            "anthropic-oauth",
            "claude",
            "此处为 Claude OAuth 返回的共享窗口及模型额度；服务商未提供完整的网页功能用量明细。",
        ),
        "grok" => (
            "xai-cli-billing",
            "grok-cli",
            "此处为 Grok CLI 周额度、产品额度与月度账单，不等同于 Grok 网页所有功能权益。",
        ),
        "gemini" => (
            "google-cloud-code",
            "antigravity-cloud-code",
            "此处为 Antigravity / Google Cloud Code 返回的 5 小时、周额度及各模型剩余配额。",
        ),
        _ => ("unknown", "unknown", ""),
    }
}

fn iso_from_value(val: Option<&serde_json::Value>) -> Option<String> {
    let v = val?;
    if let Some(sec) = v.as_f64() {
        let dt = DateTime::<Utc>::from_timestamp(sec as i64, 0)?;
        return Some(dt.to_rfc3339());
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            return Some(dt.with_timezone(&Utc).to_rfc3339());
        }
    }
    None
}

fn num_from_value(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    let raw = if let Some(inner) = v.get("val") { inner } else { v };
    if let Some(n) = raw.as_f64() {
        return (n.is_finite() && n >= 0.0).then_some(n);
    }
    if let Some(s) = raw.as_str() {
        if let Ok(n) = s.trim().parse::<f64>() {
            return (n.is_finite() && n >= 0.0).then_some(n);
        }
    }
    None
}

pub fn normalize_usage(
    provider: &str,
    value: &serde_json::Value,
    checked_at: &str,
) -> NormalizedUsage {
    let (source, scope, scope_note) = scope_meta(provider);
    let mut windows = Vec::new();
    let plan = value
        .get("plan_type")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    match provider {
        "openai" => {
            let add_rate_limit = |windows: &mut Vec<QuotaWindow>,
                                  prefix: &str,
                                  limit_obj: Option<&serde_json::Value>,
                                  model: Option<String>| {
                let Some(map) = limit_obj.and_then(|v| v.as_object()) else {
                    return;
                };
                for (label, entry) in map {
                    let Some(used_pct) = entry.get("used_percent").and_then(|v| v.as_f64()) else {
                        continue;
                    };
                    let resets_at = iso_from_value(entry.get("reset_at")).or_else(|| {
                        let after = num_from_value(entry.get("reset_after_seconds"))?;
                        let base = DateTime::parse_from_rfc3339(checked_at).ok()?.timestamp();
                        DateTime::<Utc>::from_timestamp(base + after as i64, 0).map(|d| d.to_rfc3339())
                    });
                    windows.push(QuotaWindow {
                        label: if prefix.is_empty() {
                            label.clone()
                        } else {
                            format!("{}/{}", prefix, label)
                        },
                        used_percent: Some(used_pct),
                        remaining: None,
                        used: None,
                        limit: None,
                        unit: None,
                        model: model.clone(),
                        resets_at,
                        window_seconds: entry.get("limit_window_seconds").and_then(|v| v.as_i64()),
                        stale: false,
                    });
                }
            };

            add_rate_limit(&mut windows, "", value.get("rate_limit"), None);
            add_rate_limit(&mut windows, "code_review", value.get("code_review_rate_limit"), None);
            if let Some(arr) = value.get("additional_rate_limits").and_then(|v| v.as_array()) {
                for entry in arr {
                    let prefix = entry
                        .get("limit_name")
                        .or_else(|| entry.get("metered_feature"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("additional");
                    let model = entry
                        .get("normal_model_slug")
                        .or_else(|| entry.get("metered_feature"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    add_rate_limit(&mut windows, prefix, entry.get("rate_limit"), model);
                }
            }
            if let Some(bal) = num_from_value(value.get("credits").and_then(|c| c.get("balance"))) {
                let unlimited = value
                    .get("credits")
                    .and_then(|c| c.get("unlimited"))
                    .and_then(|u| u.as_bool())
                    == Some(true);
                if !unlimited {
                    windows.push(QuotaWindow {
                        label: "credits".to_string(),
                        used_percent: None,
                        remaining: Some(bal),
                        used: None,
                        limit: None,
                        unit: Some("credits".to_string()),
                        model: None,
                        resets_at: None,
                        window_seconds: None,
                        stale: false,
                    });
                }
            }
        }
        "grok" => {
            if let Some(cfg) = value.get("config") {
                let period_end = iso_from_value(cfg.get("currentPeriod").and_then(|p| p.get("end")));
                if let Some(pct) = cfg.get("creditUsagePercent").and_then(|v| v.as_f64()) {
                    windows.push(QuotaWindow {
                        label: "weekly".to_string(),
                        used_percent: Some(pct),
                        remaining: None,
                        used: None,
                        limit: None,
                        unit: None,
                        model: None,
                        resets_at: period_end.clone(),
                        window_seconds: None,
                        stale: false,
                    });
                }
                if let Some(arr) = cfg.get("productUsage").and_then(|v| v.as_array()) {
                    for entry in arr {
                        if let Some(pct) = entry.get("usagePercent").and_then(|v| v.as_f64()) {
                            let prod = entry
                                .get("product")
                                .and_then(|v| v.as_str())
                                .unwrap_or("product");
                            windows.push(QuotaWindow {
                                label: format!("product/{}", prod),
                                used_percent: Some(pct),
                                remaining: None,
                                used: None,
                                limit: None,
                                unit: None,
                                model: None,
                                resets_at: period_end.clone(),
                                window_seconds: None,
                                stale: false,
                            });
                        }
                    }
                }
                let billing_end = iso_from_value(cfg.get("billingPeriodEnd"));
                for (label, used_key, limit_key, div) in [
                    ("monthly", "used", "monthlyLimit", 100.0),
                    ("on_demand", "onDemandUsed", "onDemandCap", 1.0),
                ] {
                    let used = num_from_value(cfg.get(used_key));
                    let limit = num_from_value(cfg.get(limit_key));
                    if used.is_some() || limit.is_some() {
                        let pct = match (used, limit) {
                            (Some(u), Some(l)) if l > 0.0 => Some((u / l) * 100.0),
                            _ => None,
                        };
                        windows.push(QuotaWindow {
                            label: label.to_string(),
                            used_percent: pct,
                            remaining: None,
                            used: used.map(|u| u / div),
                            limit: limit.map(|l| l / div),
                            unit: Some("USD".to_string()),
                            model: None,
                            resets_at: billing_end.clone(),
                            window_seconds: None,
                            stale: false,
                        });
                    }
                }
                if let Some(prepaid) = num_from_value(cfg.get("prepaidBalance")) {
                    windows.push(QuotaWindow {
                        label: "prepaid".to_string(),
                        used_percent: None,
                        remaining: Some(prepaid),
                        used: None,
                        limit: None,
                        unit: Some("USD".to_string()),
                        model: None,
                        resets_at: None,
                        window_seconds: None,
                        stale: false,
                    });
                }
            }
        }
        "gemini" => {
            // 1. 优先解析新版 Cloud Code `retrieveUserQuotaSummary` 的 5 小时 / 周额度窗口
            let mut summary_entries: Vec<(u8, String, QuotaWindow)> = Vec::new();
            if let Some(groups) = value
                .get("quota_summary")
                .and_then(|s| s.get("groups"))
                .or_else(|| value.get("groups"))
                .and_then(|v| v.as_array())
            {
                for group in groups {
                    let Some(buckets) = group.get("buckets").and_then(|v| v.as_array()) else {
                        continue;
                    };
                    for bucket in buckets {
                        let bucket_id = bucket
                            .get("bucketId")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        let frac = bucket
                            .get("remainingFraction")
                            .and_then(|v| v.as_f64())
                            .filter(|f| f.is_finite() && (0.0..=1.0).contains(f));
                        if bucket_id.is_empty() || frac.is_none() {
                            continue;
                        }
                        let display_name = bucket
                            .get("displayName")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let (label, window_seconds, rank) =
                            format_gemini_summary_bucket(bucket_id, display_name);
                        summary_entries.push((
                            rank,
                            bucket_id.to_string(),
                            QuotaWindow {
                                label,
                                used_percent: frac.map(|f| ((1.0 - f) * 10000.0).round() / 100.0),
                                remaining: None,
                                used: None,
                                limit: None,
                                unit: None,
                                model: Some(bucket_id.to_string()),
                                resets_at: iso_from_value(bucket.get("resetTime")),
                                window_seconds,
                                stale: false,
                            },
                        ));
                    }
                }
            }
            summary_entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let mut seen_labels: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for (_, _, w) in summary_entries {
                if seen_labels.insert(w.label.clone()) {
                    windows.push(w);
                }
            }

            // 2. 解析新版 `fetchAvailableModels` 分模型剩余配额
            if let Some(models_map) = value.get("models").and_then(|v| v.as_object()) {
                let mut model_entries: Vec<(String, QuotaWindow)> = Vec::new();
                for (model_id, info) in models_map {
                    let lower = model_id.to_ascii_lowercase();
                    if !(lower.contains("gemini")
                        || lower.contains("claude")
                        || lower.contains("argon")
                        || lower.contains("carbon")
                        || lower.contains("gpt"))
                    {
                        continue;
                    }
                    let Some(qinfo) = info.get("quotaInfo") else {
                        continue;
                    };
                    let Some(frac) = qinfo
                        .get("remainingFraction")
                        .and_then(|v| v.as_f64())
                        .filter(|f| f.is_finite() && (0.0..=1.0).contains(f))
                    else {
                        continue;
                    };
                    let display_name = info
                        .get("displayName")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(model_id.as_str());
                    model_entries.push((
                        model_id.clone(),
                        QuotaWindow {
                            label: display_name.to_string(),
                            used_percent: Some(((1.0 - frac) * 10000.0).round() / 100.0),
                            remaining: None,
                            used: None,
                            limit: None,
                            unit: None,
                            model: Some(model_id.clone()),
                            resets_at: iso_from_value(qinfo.get("resetTime")),
                            window_seconds: None,
                            stale: false,
                        },
                    ));
                }
                model_entries.sort_by(|a, b| a.0.cmp(&b.0));
                for (_, w) in model_entries {
                    if seen_labels.insert(w.label.clone()) {
                        windows.push(w);
                    }
                }
            }

            // 3. 兼容旧版 `retrieveUserQuota` 的 buckets 格式
            if let Some(buckets) = value.get("buckets").and_then(|v| v.as_array()) {
                for entry in buckets {
                    let frac = entry
                        .get("remainingFraction")
                        .and_then(|v| v.as_f64())
                        .filter(|f| (0.0..=1.0).contains(f));
                    let remaining = num_from_value(entry.get("remainingAmount"));
                    if frac.is_none() && remaining.is_none() {
                        continue;
                    }
                    let model_id = entry
                        .get("modelId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let token_type = entry
                        .get("tokenType")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let label = format!("{} {}", model_id, token_type).trim().to_string();
                    let final_label = if label.is_empty() {
                        "gemini".to_string()
                    } else {
                        label
                    };
                    if !seen_labels.insert(final_label.clone()) {
                        continue;
                    }
                    windows.push(QuotaWindow {
                        label: final_label,
                        used_percent: frac.map(|f| ((1.0 - f) * 10000.0).round() / 100.0),
                        remaining,
                        used: None,
                        limit: None,
                        unit: (!token_type.is_empty()).then(|| token_type.to_string()),
                        model: (!model_id.is_empty()).then(|| model_id.to_string()),
                        resets_at: iso_from_value(entry.get("resetTime")),
                        window_seconds: None,
                        stale: false,
                    });
                }
            }

            // 4. AI 积分信息（来自 loadCodeAssist paidTier.availableCredits）
            if let Some(credits) = value.get("availableCredits").and_then(|v| v.as_array()) {
                for entry in credits {
                    if let Some(rem) = num_from_value(entry.get("creditAmount")) {
                        let ctype = entry
                            .get("creditType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("default");
                        windows.push(QuotaWindow {
                            label: format!("credits/{}", ctype),
                            used_percent: None,
                            remaining: Some(rem),
                            used: None,
                            limit: None,
                            unit: Some("credits".to_string()),
                            model: None,
                            resets_at: None,
                            window_seconds: None,
                            stale: false,
                        });
                    }
                }
            }
        }
        "claude" => {
            if let Some(map) = value.as_object() {
                for (label, entry) in map {
                    let Some(util) = entry.get("utilization").and_then(|v| v.as_f64()) else {
                        continue;
                    };
                    let window_seconds = if label.starts_with("five_hour") {
                        Some(18000)
                    } else if label.starts_with("seven_day") {
                        Some(604800)
                    } else {
                        None
                    };
                    windows.push(QuotaWindow {
                        label: label.clone(),
                        used_percent: Some(util),
                        remaining: None,
                        used: None,
                        limit: None,
                        unit: None,
                        model: None,
                        resets_at: iso_from_value(entry.get("resets_at")),
                        window_seconds,
                        stale: false,
                    });
                }
            }
        }
        _ => {}
    }

    windows.truncate(64);
    let has_windows = !windows.is_empty();
    NormalizedUsage {
        source: source.to_string(),
        scope: scope.to_string(),
        scope_note: scope_note.to_string(),
        plan,
        status: if has_windows {
            "available".to_string()
        } else {
            "unavailable".to_string()
        },
        unavailable_reason: (!has_windows)
            .then(|| "额度接口未返回当前账号可读取的用量数据。".to_string()),
        checked_at: checked_at.to_string(),
        windows,
    }
}

// ─── Antigravity CLI 额度解析与执行 ────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AntigravityQuotaResult {
    pub checked_at: String,
    pub windows: Vec<QuotaWindow>,
}

pub fn parse_antigravity_quota(stdout: &str) -> Vec<QuotaWindow> {
    let mut windows: Vec<QuotaWindow> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.trim().split('\t').map(str::trim).collect();
        if parts.len() < 3 {
            continue;
        }
        let pool = parts[0];
        let period = parts[1];
        let quota_raw = parts[2];
        let reset_raw = parts.get(3).copied().unwrap_or("");

        let seconds = if period.eq_ignore_ascii_case("Five Hour Limit Remaining") {
            Some(18000)
        } else if period.eq_ignore_ascii_case("Weekly Limit Remaining") {
            Some(604800)
        } else {
            None
        };
        let Some(window_seconds) = seconds else {
            continue;
        };

        let Some(pct_str) = quota_raw.strip_suffix('%') else {
            continue;
        };
        let Ok(rem_pct) = pct_str.trim().parse::<f64>() else {
            continue;
        };
        if pool.is_empty() || !rem_pct.is_finite() || !(0.0..=100.0).contains(&rem_pct) {
            continue;
        }

        let model: String = pool.chars().take(100).collect();
        let label = format!(
            "{}/{}",
            model,
            if window_seconds == 18000 {
                "five_hour"
            } else {
                "seven_day"
            }
        );
        let resets_at = DateTime::parse_from_rfc3339(reset_raw)
            .ok()
            .map(|d| d.with_timezone(&Utc).to_rfc3339())
            .or_else(|| {
                DateTime::parse_from_str(reset_raw, "%Y-%m-%d %H:%M:%S %z")
                    .ok()
                    .map(|d| d.with_timezone(&Utc).to_rfc3339())
            });

        let window = QuotaWindow {
            label: label.clone(),
            used_percent: Some(((100.0 - rem_pct) * 100.0).round() / 100.0),
            remaining: None,
            used: None,
            limit: None,
            unit: None,
            model: Some(model),
            resets_at,
            window_seconds: Some(window_seconds),
            stale: false,
        };

        if let Some(&idx) = seen.get(&label) {
            windows[idx] = window;
        } else if windows.len() < 64 {
            seen.insert(label, windows.len());
            windows.push(window);
        }
    }
    windows
}

struct TempDirGuard(std::path::PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub async fn read_antigravity_quota() -> Result<AntigravityQuotaResult, String> {
    let bin = if cfg!(target_os = "windows") {
        "agy.exe"
    } else {
        "agy"
    };
    let tmp_path = std::env::temp_dir().join(format!("gm-agy-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_path).map_err(|e| format!("创建临时目录失败: {}", e))?;
    let _guard = TempDirGuard(tmp_path.clone());

    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["-p", "/usage", "--print-timeout", "20s"])
        .current_dir(&tmp_path);

    #[cfg(target_os = "windows")]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = tokio::time::timeout(Duration::from_secs(25), cmd.output())
        .await
        .map_err(|_| "读取 Antigravity CLI 额度超时".to_string())?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "找不到 Antigravity CLI (agy)。安装后请重新启动应用。".to_string()
            } else {
                "读取 Antigravity CLI 额度失败，请检查本机 CLI 登录状态。".to_string()
            }
        })?;

    if !output.status.success() {
        return Err("读取 Antigravity CLI 额度失败，请确认本机 CLI 已登录。".to_string());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let windows = parse_antigravity_quota(&stdout);
    if windows.is_empty() {
        return Err("Antigravity CLI 未返回可识别的额度，请确认 CLI 已登录且支持额度查询。".to_string());
    }
    Ok(AntigravityQuotaResult {
        checked_at: Utc::now().to_rfc3339(),
        windows,
    })
}

// ─── OAuth 会话管理与令牌交换 ────────────────────────────────────

#[derive(Debug, Serialize, Clone)]
pub struct OAuthStartInfo {
    pub session_id: String,
    pub mode: String,
    pub authorize_url: String,
    pub redirect_uri: String,
    pub manual_callback: bool,
}

#[derive(Debug, Serialize, Clone)]
pub struct OAuthStatusInfo {
    pub status: String, // "pending" | "exchanging" | "connected" | "error" | "cancelled" | "expired"
    pub error: String,
    pub subscription_id: i64,
    pub account_id: i64,
}

#[derive(Debug, Clone)]
enum OAuthTarget {
    Subscription(i64),
    Account {
        account_id: i64,
        expected_email: String,
    },
}

struct OAuthSession {
    provider: String,
    resolved_provider: AiOAuthProvider,
    target: OAuthTarget,
    state: String,
    verifier: String,
    redirect_uri: String,
    status: String,
    error: String,
    created_at: std::time::Instant,
    tokens_result: Option<StoredOAuthTokens>,
}

pub struct AiOAuthManager {
    sessions: Arc<Mutex<HashMap<String, OAuthSession>>>,
}

impl AiOAuthManager {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn get_status(&self, session_id: &str) -> OAuthStatusInfo {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(sess) = guard.get_mut(session_id) else {
            return OAuthStatusInfo {
                status: "expired".to_string(),
                error: "授权会话不存在或已过期".to_string(),
                subscription_id: 0,
                account_id: 0,
            };
        };
        if sess.status == "pending" && sess.created_at.elapsed() > OAUTH_SESSION_TIMEOUT {
            sess.status = "expired".to_string();
        }
        let (subscription_id, account_id) = match sess.target {
            OAuthTarget::Subscription(sid) => (sid, 0),
            OAuthTarget::Account { account_id, .. } => (0, account_id),
        };
        OAuthStatusInfo {
            status: sess.status.clone(),
            error: sess.error.clone(),
            subscription_id,
            account_id,
        }
    }

    pub fn take_tokens(&self, session_id: &str) -> Option<(i64, String, StoredOAuthTokens)> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sess = guard.get_mut(session_id)?;
        let OAuthTarget::Subscription(subscription_id) = sess.target else {
            return None;
        };
        let tokens = sess.tokens_result.take()?;
        Some((subscription_id, sess.provider.clone(), tokens))
    }

    pub fn take_account_tokens(&self, session_id: &str) -> Option<(i64, String, StoredOAuthTokens)> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sess = guard.get_mut(session_id)?;
        let OAuthTarget::Account { account_id, .. } = sess.target else {
            return None;
        };
        let tokens = sess.tokens_result.take()?;
        Some((account_id, sess.provider.clone(), tokens))
    }

    pub fn cancel(&self, session_id: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.get_mut(session_id) {
            sess.status = "cancelled".to_string();
        }
    }

    pub fn mark_session_connected(&self, session_id: &str) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.get_mut(session_id) {
            sess.status = "connected".to_string();
            sess.error.clear();
        }
    }

    pub fn mark_session_error(&self, session_id: &str, err: String) {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(sess) = guard.get_mut(session_id) {
            sess.error = err;
            sess.status = "error".to_string();
        }
    }
}

/// 校验 OAuth 返回邮箱是否与目标谷歌账号一致，避免浏览器切错号导致令牌串号
pub fn verify_oauth_email_match(
    expected_email: &str,
    actual_email: Option<&str>,
) -> Result<(), String> {
    let expected = expected_email.trim().to_ascii_lowercase();
    if expected.is_empty() {
        return Ok(());
    }
    let Some(actual_raw) = actual_email.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if actual_raw.to_ascii_lowercase() != expected {
        return Err(format!(
            "OAUTH_EMAIL_MISMATCH:授权账号（{}）与当前行邮箱（{}）不一致，请确认未在浏览器中切换错账号",
            actual_raw,
            expected_email.trim()
        ));
    }
    Ok(())
}

fn random_base64url(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn is_equivalent_oauth_host(a: Option<&str>, b: Option<&str>) -> bool {
    let norm = |h: Option<&str>| -> Option<String> {
        h.map(|s| {
            let low = s.trim().to_ascii_lowercase();
            if matches!(low.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
                "127.0.0.1".to_string()
            } else {
                low
            }
        })
    };
    norm(a) == norm(b)
}

pub fn parse_oauth_callback_input(
    input: &str,
    expected_redirect: &str,
    expected_state: &str,
) -> Result<(String, String), String> {
    let raw = input.trim();
    if raw.is_empty() || raw.len() > 16384 {
        return Err("请粘贴完整回调链接或 code#state".to_string());
    }
    let (code, state) = if raw.to_ascii_lowercase().starts_with("http://")
        || raw.to_ascii_lowercase().starts_with("https://")
    {
        let cb = Url::parse(raw).map_err(|_| "回调链接格式不正确".to_string())?;
        let exp = Url::parse(expected_redirect).map_err(|_| "预期回调链接无效".to_string())?;
        if cb.scheme() != exp.scheme()
            || !is_equivalent_oauth_host(cb.host_str(), exp.host_str())
            || cb.port_or_known_default() != exp.port_or_known_default()
            || cb.path() != exp.path()
        {
            return Err("回调地址与本次授权不匹配，请粘贴本次登录生成的完整链接".to_string());
        }
        let mut states = Vec::new();
        let mut codes = Vec::new();
        let mut has_error = false;
        for (k, v) in cb.query_pairs() {
            if k == "state" {
                states.push(v.into_owned());
            } else if k == "code" {
                codes.push(v.into_owned());
            } else if k == "error" {
                has_error = true;
            }
        }
        if has_error {
            return Err("授权已被拒绝".to_string());
        }
        if states.len() != 1 || states[0] != expected_state || codes.len() != 1 {
            return Err("授权码或 state 不匹配，请粘贴本次登录的完整回调".to_string());
        }
        (codes[0].clone(), states[0].clone())
    } else {
        let Some((c, s)) = raw.split_once('#') else {
            return Err("请粘贴完整回调链接或 code#state".to_string());
        };
        (c.to_string(), s.to_string())
    };

    if code.is_empty()
        || state != expected_state
        || code.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("授权码或 state 不匹配，请粘贴本次登录的完整回调".to_string());
    }
    Ok((code, state))
}

fn decode_jwt_payload(token: &str) -> serde_json::Value {
    let Some(part) = token.split('.').nth(1) else {
        return serde_json::Value::Object(Default::default());
    };
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(part) else {
        return serde_json::Value::Object(Default::default());
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|_| serde_json::Value::Object(Default::default()))
}

fn extract_identity(provider: &str, tokens: &serde_json::Value) -> (String, Option<String>, Option<String>) {
    if provider == "claude" {
        let aid = tokens
            .get("account")
            .and_then(|a| a.get("uuid"))
            .or_else(|| tokens.get("organization").and_then(|o| o.get("uuid")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let email = tokens
            .get("account")
            .and_then(|a| a.get("email_address"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        return (aid, email, None);
    }

    let access_claims = tokens
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(decode_jwt_payload)
        .unwrap_or_default();
    let id_claims = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(decode_jwt_payload)
        .unwrap_or_default();

    let auth_id = id_claims
        .get("https://api.openai.com/auth")
        .or_else(|| access_claims.get("https://api.openai.com/auth"));
    let account_id = if provider == "openai" {
        auth_id
            .and_then(|a| a.get("chatgpt_account_id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    } else {
        id_claims
            .get("sub")
            .or_else(|| access_claims.get("sub"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let email = id_claims
        .get("email")
        .or_else(|| access_claims.get("email"))
        .or_else(|| {
            access_claims
                .get("https://api.openai.com/profile")
                .and_then(|p| p.get("email"))
        })
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let plan = auth_id
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    (account_id, email, plan)
}

struct TokenExchangeError {
    error_code: Option<String>,
    message: String,
}

async fn exchange_token(
    client: &reqwest::Client,
    provider_id: &str,
    p: &AiOAuthProvider,
    params: Vec<(&str, String)>,
) -> Result<serde_json::Value, TokenExchangeError> {
    let mut body_pairs = params;
    if let Some(ref secret) = p.client_secret {
        body_pairs.push(("client_secret", secret.clone()));
    }
    let mut req = if p.mode == "loopback" {
        client
            .post(p.token_url)
            .form(&body_pairs)
            .header("Accept", "application/json")
    } else {
        let map: serde_json::Map<String, serde_json::Value> = body_pairs
            .into_iter()
            .map(|(k, v)| (k.to_string(), serde_json::Value::String(v)))
            .collect();
        client
            .post(p.token_url)
            .json(&serde_json::Value::Object(map))
            .header("Accept", "application/json")
    };
    if provider_id == "gemini" {
        req = req.header(reqwest::header::USER_AGENT, NATIVE_OAUTH_USER_AGENT);
    }

    let resp = req.send().await.map_err(|_| TokenExchangeError {
        error_code: None,
        message: "无法连接授权服务，请检查网络或重试".to_string(),
    })?;
    let status = resp.status();
    if !status.is_success() {
        let raw_body = resp.text().await.unwrap_or_default();
        let error_code = serde_json::from_str::<serde_json::Value>(&raw_body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string));
        let message = match error_code.as_deref() {
            Some("unauthorized_client") | Some("invalid_client") => {
                "当前授权令牌与最新 OAuth 客户端不匹配，请点击「断开」后重新进行 OAuth 授权"
                    .to_string()
            }
            Some("invalid_grant") => {
                "登录凭据已失效或被撤销（invalid_grant），请点击「断开」后重新进行 OAuth 授权"
                    .to_string()
            }
            _ => format!("授权令牌交换失败 (HTTP {})", status.as_u16()),
        };
        return Err(TokenExchangeError {
            error_code,
            message,
        });
    }
    let json: serde_json::Value = resp.json().await.map_err(|_| TokenExchangeError {
        error_code: None,
        message: "授权服务未返回有效 JSON".to_string(),
    })?;
    if json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return Err(TokenExchangeError {
            error_code: None,
            message: "授权服务返回的令牌不完整".to_string(),
        });
    }
    Ok(json)
}

async fn complete_code_exchange(
    provider_id: &str,
    p: &AiOAuthProvider,
    redirect_uri: &str,
    verifier: &str,
    code: &str,
    state: &str,
) -> Result<StoredOAuthTokens, String> {
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;

    let mut params = vec![
        ("grant_type", "authorization_code".to_string()),
        ("client_id", p.client_id.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("code_verifier", verifier.to_string()),
        ("code", code.to_string()),
    ];
    if provider_id == "claude" {
        params.push(("state", state.to_string()));
    }

    let tokens = exchange_token(&client, provider_id, p, params)
        .await
        .map_err(|e| e.message)?;
    let access_token = tokens["access_token"].as_str().unwrap_or("").to_string();
    let refresh_token = tokens
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let id_token = tokens
        .get("id_token")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let expires_in = tokens
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(3600)
        .max(60);

    let (mut account_id, mut email, plan) = extract_identity(provider_id, &tokens);
    if let Some(uinfo_url) = p.userinfo_url {
        if let Ok(resp) = client
            .get(uinfo_url)
            .bearer_auth(&access_token)
            .header("Accept", "application/json")
            .send()
            .await
        {
            if resp.status().is_success() {
                if let Ok(info) = resp.json::<serde_json::Value>().await {
                    if let Some(sub) = info.get("sub").and_then(|v| v.as_str()) {
                        account_id = sub.to_string();
                    }
                    if let Some(em) = info.get("email").and_then(|v| v.as_str()) {
                        email = Some(em.to_string());
                    }
                }
            }
        }
    }

    if account_id.is_empty() {
        return Err("授权服务没有返回账号标识".to_string());
    }

    Ok(StoredOAuthTokens {
        access_token,
        refresh_token,
        id_token,
        token_expires_at: token_expires_at(expires_in),
        account_id,
        email,
        plan,
        oauth_client_id: Some(p.client_id.clone()),
        project_id: None,
        is_gcp_tos: None,
    })
}

pub async fn start_oauth_session(
    manager: &AiOAuthManager,
    provider_id: &str,
    subscription_id: i64,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> Result<OAuthStartInfo, String> {
    start_oauth_session_for_target(
        manager,
        provider_id,
        OAuthTarget::Subscription(subscription_id),
        None,
        gemini_override,
    )
    .await
}

pub async fn start_account_oauth_session(
    manager: &AiOAuthManager,
    provider_id: &str,
    account_id: i64,
    expected_email: &str,
    provider_override: Option<&GeminiOAuthOverride>,
) -> Result<OAuthStartInfo, String> {
    if provider_id != "gemini" && provider_id != "colab" {
        return Err("账号级授权只支持 gemini 或 colab".to_string());
    }
    start_oauth_session_for_target(
        manager,
        provider_id,
        OAuthTarget::Account {
            account_id,
            expected_email: expected_email.trim().to_string(),
        },
        Some(expected_email.trim()),
        provider_override,
    )
    .await
}

async fn start_oauth_session_for_target(
    manager: &AiOAuthManager,
    provider_id: &str,
    target: OAuthTarget,
    login_hint: Option<&str>,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> Result<OAuthStartInfo, String> {
    let p = get_provider_with_override(provider_id, gemini_override)?;
    let session_id = uuid::Uuid::new_v4().to_string();
    let state = random_base64url(24);
    let verifier = random_base64url(32);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));

    let mut redirect_uri = p.redirect_uri.to_string();
    let mut manual_callback = p.mode == "code";
    let mut listener_opt: Option<TcpListener> = None;

    if p.mode == "loopback" {
        let parsed = Url::parse(p.redirect_uri).map_err(|e| e.to_string())?;
        let port = parsed.port().unwrap_or(0);
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(listener) => {
                let bound_port = listener.local_addr().map_err(|e| e.to_string())?.port();
                let mut updated = parsed;
                let _ = updated.set_port(Some(bound_port));
                redirect_uri = updated.to_string();
                listener_opt = Some(listener);
            }
            Err(_) if port != 0 => {
                // 固定端口被占用时退回手动粘贴回调 URL 模式
                manual_callback = true;
            }
            Err(e) => {
                return Err(format!("无法启动本机授权回调监听: {}", e));
            }
        }
    }

    let mut auth_url = Url::parse(p.authorize_url).map_err(|e| e.to_string())?;
    {
        let mut qp = auth_url.query_pairs_mut();
        qp.append_pair("client_id", &p.client_id);
        qp.append_pair("response_type", "code");
        qp.append_pair("redirect_uri", &redirect_uri);
        qp.append_pair("scope", p.scope);
        qp.append_pair("state", &state);
        qp.append_pair("code_challenge_method", "S256");
        qp.append_pair("code_challenge", &challenge);
        if provider_id == "openai" {
            qp.append_pair("codex_cli_simplified_flow", "true");
            qp.append_pair("id_token_add_organizations", "true");
        } else if provider_id == "claude" {
            qp.append_pair("code", "true");
        } else if provider_id == "gemini" || provider_id == "colab" {
            qp.append_pair("access_type", "offline");
            qp.append_pair("prompt", "consent");
            qp.append_pair("include_granted_scopes", "true");
            if let Some(hint) = login_hint.filter(|s| !s.is_empty()) {
                qp.append_pair("login_hint", hint);
                qp.append_pair("authuser", hint);
            }
        }
    }

    let expected_email_for_task = match &target {
        OAuthTarget::Account { expected_email, .. } => Some(expected_email.clone()),
        OAuthTarget::Subscription(_) => None,
    };

    {
        let mut guard = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.created_at.elapsed() <= OAUTH_SESSION_TIMEOUT + Duration::from_secs(120));
        guard.insert(
            session_id.clone(),
            OAuthSession {
                provider: provider_id.to_string(),
                resolved_provider: p.clone(),
                target,
                state: state.clone(),
                verifier: verifier.clone(),
                redirect_uri: redirect_uri.clone(),
                status: "pending".to_string(),
                error: String::new(),
                created_at: std::time::Instant::now(),
                tokens_result: None,
            },
        );
    }

    if let Some(listener) = listener_opt {
        let sessions_arc = manager.sessions.clone();
        let sid = session_id.clone();
        let redir_for_task = redirect_uri.clone();
        let state_for_task = state.clone();
        let verifier_for_task = verifier.clone();
        let prov_for_task = provider_id.to_string();
        let resolved_for_task = p.clone();
        let expected_redir_path = Url::parse(&redir_for_task)
            .map(|u| u.path().trim_end_matches('/').to_string())
            .unwrap_or_default();

        tauri::async_runtime::spawn(async move {
            let deadline = std::time::Instant::now() + OAUTH_SESSION_TIMEOUT;
            loop {
                {
                    let guard = sessions_arc.lock().unwrap_or_else(|e| e.into_inner());
                    let still_pending = guard
                        .get(&sid)
                        .is_some_and(|s| s.status == "pending");
                    if !still_pending {
                        return;
                    }
                }

                let now = std::time::Instant::now();
                if now >= deadline {
                    return;
                }
                let remaining = deadline.saturating_duration_since(now);
                let accept_res = tokio::time::timeout(remaining, listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accept_res else {
                    return;
                };

                let mut buf = [0u8; 8192];
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(5), socket.read(&mut buf)).await
                else {
                    continue;
                };
                if n == 0 {
                    continue;
                }
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let first_line = req_text.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let req_method = parts.next().unwrap_or("");
                let req_path = parts.next().unwrap_or("/");
                let (path_only, query_only) = req_path
                    .split_once('?')
                    .map(|(p, q)| (p, q))
                    .unwrap_or((req_path, ""));
                let path_trimmed = path_only.trim_end_matches('/');
                let has_oauth_query = query_only.contains("code=") || query_only.contains("error=");

                let is_ignored_noise = req_method.eq_ignore_ascii_case("OPTIONS")
                    || path_only.eq_ignore_ascii_case("/favicon.ico")
                    || path_only.eq_ignore_ascii_case("/robots.txt")
                    || (!expected_redir_path.is_empty()
                        && path_trimmed != expected_redir_path
                        && !has_oauth_query);

                if is_ignored_noise {
                    let body = "Not Found";
                    let resp = format!(
                        "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                    continue;
                }

                let full_url = if let Ok(base) = Url::parse(&redir_for_task) {
                    format!("{}://{}{}", base.scheme(), base.authority(), req_path)
                } else {
                    req_path.to_string()
                };

                match parse_oauth_callback_input(&full_url, &redir_for_task, &state_for_task) {
                    Ok((code, st)) => {
                        let body = "已收到授权结果，请返回 GoogleManager 查看连接状态。";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;

                        {
                            let mut guard = sessions_arc.lock().unwrap_or_else(|e| e.into_inner());
                            let Some(s) = guard.get_mut(&sid) else {
                                return;
                            };
                            if s.status != "pending" {
                                return;
                            }
                            s.status = "exchanging".to_string();
                        }

                        match complete_code_exchange(
                            &prov_for_task,
                            &resolved_for_task,
                            &redir_for_task,
                            &verifier_for_task,
                            &code,
                            &st,
                        )
                        .await
                        {
                            Ok(tokens) => {
                                let email_check = match expected_email_for_task.as_deref() {
                                    Some(exp) => verify_oauth_email_match(exp, tokens.email.as_deref()),
                                    None => Ok(()),
                                };
                                let mut guard = sessions_arc.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(s) = guard.get_mut(&sid) {
                                    if s.status != "exchanging" {
                                        return;
                                    }
                                    match email_check {
                                        Ok(()) => {
                                            s.tokens_result = Some(tokens);
                                            s.status = "connected".to_string();
                                        }
                                        Err(err) => {
                                            s.error = err;
                                            s.status = "error".to_string();
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                let mut guard = sessions_arc.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(s) = guard.get_mut(&sid) {
                                    if s.status != "exchanging" {
                                        return;
                                    }
                                    s.error = err;
                                    s.status = "error".to_string();
                                }
                            }
                        }
                        return;
                    }
                    Err(err) => {
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            err.len(),
                            err
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                        let mut guard = sessions_arc.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(s) = guard.get_mut(&sid) {
                            if s.status == "pending" {
                                s.error = err;
                                s.status = "error".to_string();
                            }
                        }
                        return;
                    }
                }
            }
        });
    }

    Ok(OAuthStartInfo {
        session_id,
        mode: p.mode.to_string(),
        authorize_url: auth_url.to_string(),
        redirect_uri,
        manual_callback,
    })
}

pub async fn complete_oauth_manual(
    manager: &AiOAuthManager,
    session_id: &str,
    callback_input: &str,
) -> Result<(i64, String, StoredOAuthTokens), String> {
    let (target, provider_id, tokens) =
        complete_oauth_manual_target(manager, session_id, callback_input).await?;
    match target {
        OAuthTarget::Subscription(sub_id) => Ok((sub_id, provider_id, tokens)),
        OAuthTarget::Account { .. } => Err("当前授权会话属于谷歌账号，请使用账号授权接口".to_string()),
    }
}

pub async fn complete_account_oauth_manual(
    manager: &AiOAuthManager,
    session_id: &str,
    callback_input: &str,
) -> Result<(i64, String, StoredOAuthTokens), String> {
    let (target, provider_id, tokens) =
        complete_oauth_manual_target(manager, session_id, callback_input).await?;
    match target {
        OAuthTarget::Account { account_id, .. } => Ok((account_id, provider_id, tokens)),
        OAuthTarget::Subscription(_) => Err("当前授权会话属于 AI 订阅，请使用订阅授权接口".to_string()),
    }
}

async fn complete_oauth_manual_target(
    manager: &AiOAuthManager,
    session_id: &str,
    callback_input: &str,
) -> Result<(OAuthTarget, String, StoredOAuthTokens), String> {
    let (provider_id, resolved_provider, target, redirect_uri, verifier, state) = {
        let mut guard = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sess = guard
            .get_mut(session_id)
            .ok_or_else(|| "授权会话不存在或已过期".to_string())?;
        if sess.status != "pending" {
            return Err("授权已结束，请重新发起".to_string());
        }
        sess.status = "exchanging".to_string();
        (
            sess.provider.clone(),
            sess.resolved_provider.clone(),
            sess.target.clone(),
            sess.redirect_uri.clone(),
            sess.verifier.clone(),
            sess.state.clone(),
        )
    };

    let (code, st) = match parse_oauth_callback_input(callback_input, &redirect_uri, &state) {
        Ok(pair) => pair,
        Err(err) => {
            let mut guard = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = guard.get_mut(session_id) {
                s.status = "pending".to_string();
            }
            return Err(err);
        }
    };

    match complete_code_exchange(&provider_id, &resolved_provider, &redirect_uri, &verifier, &code, &st).await {
        Ok(tokens) => {
            if let OAuthTarget::Account { ref expected_email, .. } = target {
                if let Err(err) = verify_oauth_email_match(expected_email, tokens.email.as_deref()) {
                    let mut guard = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(s) = guard.get_mut(session_id) {
                        s.error = err.clone();
                        s.status = "error".to_string();
                    }
                    return Err(err);
                }
            }
            // 保持 status = "exchanging"，待调用方将令牌落库后再调用 mark_session_connected，
            // 避免并发轮询抢先看到 connected 时数据库尚未写入令牌。
            Ok((target, provider_id, tokens))
        }
        Err(err) => {
            let mut guard = manager.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(s) = guard.get_mut(session_id) {
                s.error = err.clone();
                s.status = "error".to_string();
            }
            Err(err)
        }
    }
}

async fn send_usage_request(
    client: &reqwest::Client,
    provider_id: &str,
    tokens: &StoredOAuthTokens,
    url: &str,
    method: reqwest::Method,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, (u16, String)> {
    let mut req = client
        .request(method, url)
        .bearer_auth(&tokens.access_token)
        .header("Accept", "application/json");
    match provider_id {
        "claude" => {
            req = req.header("anthropic-beta", "oauth-2025-04-20");
        }
        "openai" => {
            req = req
                .header("ChatGPT-Account-Id", &tokens.account_id)
                .header("OpenAI-Beta", "codex-1");
        }
        "grok" => {
            req = req
                .header("x-xai-token-auth", "xai-grok-cli")
                .header("x-grok-client-version", "0.2.120");
        }
        _ => {}
    }
    if let Some(b) = body {
        req = req.json(&b);
    }

    let resp = req
        .send()
        .await
        .map_err(|_| (0, "无法连接服务商额度接口，请检查网络".to_string()))?;
    let status = resp.status().as_u16();
    if status < 200 || status >= 300 {
        let msg = match status {
            401 => "登录凭据已失效（HTTP 401），请重新授权".to_string(),
            403 => "服务商拒绝了本次请求（HTTP 403）".to_string(),
            429 => "请求过于频繁（HTTP 429），请稍后重试".to_string(),
            _ => format!("额度请求失败（HTTP {}）", status),
        };
        return Err((status, msg));
    }
    let json: serde_json::Value = resp
        .json()
        .await
        .map_err(|_| (status, "额度响应不是有效 JSON".to_string()))?;
    Ok(json)
}

// ─── Gemini / Antigravity Cloud Code 协议适配（对齐 cockpit-tools）────

fn valid_cloud_code_project_id(project_id: Option<&str>) -> Option<&str> {
    project_id
        .map(str::trim)
        .filter(|value| !value.is_empty() && *value != "aicode-consumers")
}

fn parse_semver_tuple(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version
        .trim()
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn resolve_cloud_code_ide_version(detected: Option<&str>) -> String {
    if let Some(raw) = detected.map(str::trim).filter(|s| !s.is_empty()) {
        if let (Some(det), Some(min_req)) = (
            parse_semver_tuple(raw),
            parse_semver_tuple(DEFAULT_CLOUD_CODE_IDE_VERSION),
        ) {
            if det >= min_req {
                return raw.to_string();
            }
        }
    }
    DEFAULT_CLOUD_CODE_IDE_VERSION.to_string()
}

fn read_json_version_field(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&content).ok()?;
    value
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn detect_local_antigravity_version() -> Option<String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(&local_app)
                .join("Programs")
                .join("Antigravity")
                .join("resources")
                .join("app")
                .join("package.json"),
        );
    }
    if let Ok(prog) = std::env::var("PROGRAMFILES") {
        candidates.push(
            PathBuf::from(&prog)
                .join("Antigravity")
                .join("resources")
                .join("app")
                .join("package.json"),
        );
    }
    candidates.push(PathBuf::from(
        "/Applications/Antigravity.app/Contents/Resources/app/package.json",
    ));
    if let Some(home) = dirs::home_dir() {
        candidates.push(
            home.join("Applications")
                .join("Antigravity.app")
                .join("Contents")
                .join("Resources")
                .join("app")
                .join("package.json"),
        );
    }
    for path in candidates {
        if let Some(ver) = read_json_version_field(&path) {
            return Some(ver);
        }
    }
    None
}

fn cloud_code_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "windows",
        "linux" => "linux",
        _ => "windows",
    }
}

fn cloud_code_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => "amd64",
    }
}

fn cloud_code_platform_name() -> &'static str {
    match (cloud_code_os(), cloud_code_arch()) {
        ("darwin", "amd64") => "DARWIN_AMD64",
        ("darwin", "arm64") => "DARWIN_ARM64",
        ("linux", "amd64") => "LINUX_AMD64",
        ("linux", "arm64") => "LINUX_ARM64",
        ("windows", "amd64") => "WINDOWS_AMD64",
        _ => "PLATFORM_UNSPECIFIED",
    }
}

fn build_load_code_assist_user_agent(ide_version: &str) -> String {
    format!(
        "antigravity/{} {}/{} google-api-nodejs-client/{}",
        ide_version,
        cloud_code_os(),
        cloud_code_arch(),
        DEFAULT_GOOGLE_API_NODEJS_CLIENT_VERSION
    )
}

fn build_cloud_code_user_agent(ide_version: &str) -> String {
    format!(
        "antigravity/{} (aidev_client; os_type={}; arch={}; cl={})",
        ide_version,
        cloud_code_os(),
        cloud_code_arch(),
        DEFAULT_CLOUD_CODE_CL
    )
}

fn load_code_assist_x_goog_api_client() -> String {
    if let Ok(raw) = std::env::var("AG_LOAD_CODE_ASSIST_NODE_VERSION") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return format!("gl-node/{}", trimmed);
        }
    }
    format!("gl-node/{}", DEFAULT_X_GOOG_API_CLIENT_NODE_VERSION)
}

fn build_cloud_code_metadata(ide_version: &str, duet_project: Option<&str>) -> serde_json::Value {
    let mut metadata = serde_json::Map::new();
    metadata.insert(
        "ideName".to_string(),
        serde_json::Value::String("antigravity".to_string()),
    );
    metadata.insert(
        "ideType".to_string(),
        serde_json::Value::String("ANTIGRAVITY".to_string()),
    );
    metadata.insert(
        "ideVersion".to_string(),
        serde_json::Value::String(ide_version.to_string()),
    );
    metadata.insert(
        "pluginVersion".to_string(),
        serde_json::Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );
    metadata.insert(
        "platform".to_string(),
        serde_json::Value::String(cloud_code_platform_name().to_string()),
    );
    metadata.insert(
        "updateChannel".to_string(),
        serde_json::Value::String("stable".to_string()),
    );
    metadata.insert(
        "pluginType".to_string(),
        serde_json::Value::String("GEMINI".to_string()),
    );
    if let Some(proj) = valid_cloud_code_project_id(duet_project) {
        metadata.insert(
            "duetProject".to_string(),
            serde_json::Value::String(proj.to_string()),
        );
    }
    serde_json::Value::Object(metadata)
}

fn build_load_code_assist_payload(
    ide_version: &str,
    project_id: Option<&str>,
) -> serde_json::Value {
    let clean_proj = valid_cloud_code_project_id(project_id);
    let mut payload = serde_json::json!({
        "metadata": build_cloud_code_metadata(ide_version, clean_proj),
        "mode": "FULL_ELIGIBILITY_CHECK"
    });
    if let Some(proj) = clean_proj {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "cloudaicompanionProject".to_string(),
                serde_json::Value::String(proj.to_string()),
            );
        }
    }
    payload
}

fn select_cloud_code_base_url(
    project_id: Option<&str>,
    is_gcp_tos: bool,
    override_url: Option<&str>,
) -> String {
    if let Some(url) = override_url.map(str::trim).filter(|s| !s.is_empty()) {
        return url.trim_end_matches('/').to_string();
    }
    if is_gcp_tos && valid_cloud_code_project_id(project_id).is_some() {
        return CLOUD_CODE_PROD_BASE_URL.to_string();
    }
    CLOUD_CODE_DAILY_BASE_URL.to_string()
}

fn extract_cloud_code_project_id(value: Option<&serde_json::Value>) -> Option<String> {
    let val = value?;
    if let Some(s) = val.as_str() {
        return valid_cloud_code_project_id(Some(s)).map(str::to_string);
    }
    if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
        return valid_cloud_code_project_id(Some(id)).map(str::to_string);
    }
    None
}

fn extract_uses_gcp_tos(profile: &serde_json::Value) -> Option<bool> {
    let current = profile.get("currentTier")?;
    if let Some(flag) = current.get("usesGcpTos").and_then(|v| v.as_bool()) {
        return Some(flag);
    }
    let current_id = current.get("id").and_then(|v| v.as_str())?;
    profile
        .get("allowedTiers")
        .and_then(|v| v.as_array())?
        .iter()
        .find_map(|tier| {
            (tier.get("id").and_then(|v| v.as_str()) == Some(current_id))
                .then(|| tier.get("usesGcpTos").and_then(|v| v.as_bool()))
                .flatten()
        })
}

fn pick_onboard_tier(profile: &serde_json::Value, fallback_tier: Option<&str>) -> Option<String> {
    if let Some(allowed) = profile.get("allowedTiers").and_then(|v| v.as_array()) {
        if let Some(default_id) = allowed
            .iter()
            .find(|t| t.get("isDefault").and_then(|v| v.as_bool()) == Some(true))
            .and_then(|t| t.get("id").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
        {
            return Some(default_id.to_string());
        }
        if let Some(first_id) = allowed
            .iter()
            .find_map(|t| t.get("id").and_then(|v| v.as_str()))
            .filter(|s| !s.trim().is_empty())
        {
            return Some(first_id.to_string());
        }
        if !allowed.is_empty() {
            return Some("LEGACY".to_string());
        }
    }
    fallback_tier
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn format_gemini_summary_bucket(
    bucket_id: &str,
    display_name: Option<&str>,
) -> (String, Option<i64>, u8) {
    let normalized = bucket_id.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "gemini-5h" | "gemini:5h" => ("Gemini 5小时额度".to_string(), Some(18000), 10),
        "gemini-weekly" | "gemini:weekly" => ("Gemini 周额度".to_string(), Some(604800), 11),
        "3p-5h" | "claude:5h" => ("Claude 5小时额度".to_string(), Some(18000), 20),
        "3p-weekly" | "claude:weekly" => ("Claude 周额度".to_string(), Some(604800), 21),
        "argon:5h" => ("Gemini 4 Argon 5小时额度".to_string(), Some(18000), 30),
        "argon:weekly" => ("Gemini 4 Argon 周额度".to_string(), Some(604800), 31),
        "carbon:weekly" | "gemini-carbon-wtu-weekly" => {
            ("Gemini 4 Carbon 周额度".to_string(), Some(604800), 40)
        }
        other if other.starts_with("gemini-argon-") && other.ends_with("-5h") => {
            ("Gemini 4 Argon 5小时额度".to_string(), Some(18000), 30)
        }
        other if other.starts_with("gemini-argon-") && other.ends_with("-weekly") => {
            ("Gemini 4 Argon 周额度".to_string(), Some(604800), 31)
        }
        other => {
            let secs = if other.ends_with("5h") || other.contains("five_hour") {
                Some(18000)
            } else if other.ends_with("weekly") || other.contains("seven_day") {
                Some(604800)
            } else {
                None
            };
            let label = display_name
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(bucket_id)
                .to_string();
            (label, secs, 50)
        }
    }
}

pub fn format_google_validation_url(raw_url: &str, email: &str) -> String {
    let email = email.trim();
    if raw_url.trim().is_empty() || email.is_empty() {
        return raw_url.to_string();
    }
    let Ok(mut parsed) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return raw_url.to_string();
    };
    let is_google_host =
        host == "accounts.google.com" || host == "google.com" || host.ends_with(".google.com");
    if !is_google_host {
        return raw_url.to_string();
    }

    let mut pairs: Vec<(String, String)> = parsed.query_pairs().into_owned().collect();
    let has_valid_authuser = pairs.iter().any(|(k, v)| {
        k == "authuser" && !v.trim().is_empty() && !v.trim().chars().all(|c| c.is_ascii_digit())
    });
    let has_login_hint = pairs
        .iter()
        .any(|(k, v)| k == "login_hint" && !v.trim().is_empty());
    let has_email = pairs
        .iter()
        .any(|(k, v)| k == "Email" && !v.trim().is_empty());

    if !has_valid_authuser {
        pairs.retain(|(k, _)| k != "authuser");
        pairs.push(("authuser".to_string(), email.to_string()));
    }
    if !has_login_hint {
        pairs.retain(|(k, _)| k != "login_hint");
        pairs.push(("login_hint".to_string(), email.to_string()));
    }
    if !has_email {
        pairs.retain(|(k, _)| k != "Email");
        pairs.push(("Email".to_string(), email.to_string()));
    }

    parsed.query_pairs_mut().clear().extend_pairs(pairs);
    parsed.to_string()
}

#[derive(Debug, Clone)]
pub(crate) struct GoogleApiError {
    pub code: u16,
    pub message: String,
    pub status_name: Option<String>,
    pub reason: Option<String>,
    pub validation_url: Option<String>,
    pub appeal_url: Option<String>,
    pub help_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AntigravityHealth {
    pub status: String, // normal | banned | verify_required | region_blocked | ineligible | token_revoked | error
    pub reason_code: Option<String>,
    pub message: Option<String>,
    pub action_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InferencePreflightResult {
    pub status: String,
    pub reason_code: Option<String>,
    pub message: Option<String>,
    pub action_url: Option<String>,
    pub model_used: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CloudCodeProbeOutcome {
    pub usage: Result<NormalizedUsage, String>,
    pub detected_status: Option<String>,
    pub detected_tier_id: Option<String>,
    pub detected_tier_name: Option<String>,
    pub detected_credits: Option<f64>,
    pub health: AntigravityHealth,
    pub preflight_status: Option<String>,
    pub checked_at: String,
}

fn is_age_verification_signal(
    reason: Option<&str>,
    message: &str,
    validation_url: Option<&str>,
) -> bool {
    let combined = format!(
        "{} {} {}",
        reason.unwrap_or(""),
        message,
        validation_url.unwrap_or("")
    )
    .to_lowercase();
    combined.contains("age-verification")
        || combined.contains("age_verification")
        || combined.contains("age verification")
        || combined.contains("verify your age")
        || combined.contains("confirm your age")
        || combined.contains("age_check")
        || combined.contains("年龄验证")
        || combined.contains("年龄认证")
}

fn is_subscription_license_error(reason: Option<&str>, message: &str) -> bool {
    if reason
        .map(|r| r.trim().eq_ignore_ascii_case("SUBSCRIPTION_REQUIRED"))
        .unwrap_or(false)
    {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("subscription required")
        || lower.contains("valid license")
        || lower.contains("#3501")
}

fn is_explicit_appeal_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.contains("appeal")
        || lower.contains("/contact/disabled")
        || lower.contains("account_disabled")
        || lower.contains("suspended")
}

fn parse_google_api_error(status: u16, text: &str, email: Option<&str>) -> GoogleApiError {
    let mut message = if text.trim().is_empty() {
        format!("Google 接口返回 HTTP {}", status)
    } else {
        text.trim().chars().take(240).collect()
    };
    let mut status_name: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut validation_url: Option<String> = None;
    let mut appeal_url: Option<String> = None;
    let mut help_url: Option<String> = None;

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(text) {
        if let Some(err_obj) = val.get("error") {
            if let Some(msg) = err_obj.get("message").and_then(|v| v.as_str()) {
                message = msg.to_string();
            }
            if let Some(st) = err_obj.get("status").and_then(|v| v.as_str()) {
                status_name = Some(st.to_string());
            }
            if let Some(r) = err_obj
                .get("reason")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                reason = Some(r.to_string());
            }
            if let Some(details) = err_obj.get("details").and_then(|v| v.as_array()) {
                for detail in details {
                    if reason.is_none() {
                        if let Some(r) = detail
                            .get("reason")
                            .and_then(|v| v.as_str())
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            reason = Some(r.to_string());
                        }
                    }
                    if let Some(meta) = detail.get("metadata") {
                        if validation_url.is_none() {
                            for key in ["validation_url", "validationUrl"] {
                                if let Some(url) = meta
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    validation_url = Some(url.to_string());
                                    break;
                                }
                            }
                        }
                        if appeal_url.is_none() {
                            for key in ["appeal_url", "appealUrl"] {
                                if let Some(url) = meta
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    appeal_url = Some(url.to_string());
                                    break;
                                }
                            }
                        }
                        if help_url.is_none() {
                            for key in ["help_url", "support_url"] {
                                if let Some(url) = meta
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    help_url = Some(url.to_string());
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(links) = detail.get("links").and_then(|v| v.as_array()) {
                        for link in links {
                            if let Some(url) = link
                                .get("url")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                let lower_url = url.to_ascii_lowercase();
                                if appeal_url.is_none() && is_explicit_appeal_link(url) {
                                    appeal_url = Some(url.to_string());
                                } else if help_url.is_none()
                                    && lower_url.contains("support.google.com")
                                {
                                    help_url = Some(url.to_string());
                                } else if validation_url.is_none()
                                    && (lower_url.contains("accounts.google.com/")
                                        || lower_url.contains("myaccount.google.com/"))
                                    && !lower_url.contains("support.google.com")
                                    && !is_explicit_appeal_link(url)
                                {
                                    validation_url = Some(url.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let lower_msg = message.to_ascii_lowercase();
    if is_age_verification_signal(reason.as_deref(), &message, validation_url.as_deref()) {
        reason = Some("AGE_VERIFICATION_REQUIRED".to_string());
        if validation_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            let base_url = "https://myaccount.google.com/age-verification";
            validation_url = Some(match email {
                Some(em) => format_google_validation_url(base_url, em),
                None => base_url.to_string(),
            });
        }
    } else if reason.is_none() {
        if lower_msg.contains("verify your account")
            || lower_msg.contains("account verification is required")
            || lower_msg.contains("verification is required")
        {
            reason = Some("VALIDATION_REQUIRED".to_string());
        } else if lower_msg.contains("violation of terms of service")
            || lower_msg.contains("terms of service") && lower_msg.contains("disabled")
        {
            reason = Some("TOS_VIOLATION".to_string());
        } else if lower_msg.contains("service has been disabled")
            || lower_msg.contains("account is disabled")
            || lower_msg.contains("account has been suspended")
            || lower_msg.contains("permanently banned")
        {
            reason = Some("ACCOUNT_DISABLED".to_string());
        } else if is_subscription_license_error(None, &message) {
            reason = Some("SUBSCRIPTION_REQUIRED".to_string());
        } else if lower_msg.contains("unsupported location")
            || lower_msg.contains("not available in your country")
            || lower_msg.contains("not available in your region")
        {
            reason = Some("UNSUPPORTED_LOCATION".to_string());
        }
    }

    if let (Some(url), Some(em)) = (validation_url.as_ref(), email) {
        validation_url = Some(format_google_validation_url(url, em));
    }
    if let (Some(url), Some(em)) = (appeal_url.as_ref(), email) {
        appeal_url = Some(format_google_validation_url(url, em));
    }
    if let (Some(url), Some(em)) = (help_url.as_ref(), email) {
        help_url = Some(format_google_validation_url(url, em));
    }

    GoogleApiError {
        code: status,
        message,
        status_name,
        reason,
        validation_url,
        appeal_url,
        help_url,
    }
}

fn classify_refresh_error_health(err: &str) -> AntigravityHealth {
    let is_revoked = err.contains("invalid_grant")
        || err.contains("unauthorized_client")
        || err.contains("invalid_client")
        || err.contains("已失效")
        || err.contains("已过期")
        || err.contains("不匹配");
    AntigravityHealth {
        status: if is_revoked {
            "token_revoked".to_string()
        } else {
            "error".to_string()
        },
        reason_code: Some(if is_revoked {
            "INVALID_GRANT".to_string()
        } else {
            "REFRESH_FAILED".to_string()
        }),
        message: Some(err.to_string()),
        action_url: None,
    }
}

fn is_verify_reason_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_uppercase().as_str(),
        "VALIDATION_REQUIRED"
            | "VERIFICATION_REQUIRED"
            | "ACCOUNT_VERIFICATION_REQUIRED"
            | "IDENTITY_VERIFICATION_REQUIRED"
            | "REAUTH_REQUIRED"
            | "CHALLENGE_REQUIRED"
            | "AGE_VERIFICATION_REQUIRED"
    )
}

fn is_ban_reason_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_uppercase().as_str(),
        "TOS_VIOLATION"
            | "ACCOUNT_DISABLED"
            | "USER_SUSPENDED"
            | "ACCOUNT_SUSPENDED"
            | "SERVICE_DISABLED"
            | "ABUSE_DETECTED"
            | "PROHIBITED_USER"
            | "RESTRICTED_USER"
            | "BANNED"
    )
}

fn is_region_reason_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_uppercase().as_str(),
        "UNSUPPORTED_LOCATION"
            | "GEO_RESTRICTED"
            | "COUNTRY_NOT_SUPPORTED"
            | "LOCATION_NOT_SUPPORTED"
            | "REGION_NOT_SUPPORTED"
    )
}

fn is_ineligible_reason_code(code: &str) -> bool {
    matches!(
        code.trim().to_ascii_uppercase().as_str(),
        "SUBSCRIPTION_REQUIRED"
            | "UNSUPPORTED_CLIENT"
            | "WORKSPACE_NOT_SUPPORTED"
            | "AGE_RESTRICTED"
            | "INELIGIBLE_ACCOUNT"
            | "INELIGIBLE"
            | "PERMISSION_DENIED"
            | "CONSUMER_INVALID"
    )
}

fn is_ban_error(err: &GoogleApiError) -> bool {
    if err.reason.as_deref().is_some_and(is_ban_reason_code) {
        return true;
    }
    if err.appeal_url.as_deref().is_some_and(|u| !u.trim().is_empty()) {
        return true;
    }
    let lower = err.message.to_ascii_lowercase();
    lower.contains("violation of terms of service")
        || lower.contains("service has been disabled")
        || lower.contains("account has been suspended")
        || lower.contains("account is disabled")
        || lower.contains("account was disabled")
        || lower.contains("permanently banned")
        || (err.code == 403 && lower.contains("suspended"))
}

fn is_verify_error(err: &GoogleApiError) -> bool {
    let lower_msg = err.message.to_ascii_lowercase();
    err.reason.as_deref().is_some_and(is_verify_reason_code)
        || is_age_verification_signal(
            err.reason.as_deref(),
            &err.message,
            err.validation_url.as_deref(),
        )
        || err
            .validation_url
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty())
        || lower_msg.contains("verify your account")
        || lower_msg.contains("account verification is required")
        || lower_msg.contains("verification is required")
}

fn is_explicit_quota_denial(err: &GoogleApiError) -> bool {
    is_verify_error(err)
        || is_ban_error(err)
        || matches!(err.reason.as_deref(), Some("SUBSCRIPTION_REQUIRED"))
}

fn format_google_api_error_message(err: &GoogleApiError) -> String {
    if let Some(ref url) = err.validation_url {
        return format!("Google 需要验证此账号后才能查询额度：{}", url);
    }
    if is_ban_error(err) {
        if let Some(ref url) = err.appeal_url {
            return format!("反重力服务已被封禁或禁用（{}），申诉链接：{}", err.message, url);
        }
        return format!("反重力服务已被封禁或禁用（{}）", err.message);
    }
    match err.reason.as_deref() {
        Some("AGE_VERIFICATION_REQUIRED") => {
            format!("Google 需要完成年龄验证后才能使用反重力（{}）", err.message)
        }
        Some("VALIDATION_REQUIRED") => {
            format!("Google 需要验证此账号后才能查询额度（{}）", err.message)
        }
        Some("SUBSCRIPTION_REQUIRED") => {
            format!("当前 Google 账号暂无可用订阅配额（{}）", err.message)
        }
        _ => format!("Google 配额接口返回 HTTP {}：{}", err.code, err.message),
    }
}

/// 汇总 loadCodeAssist 返回的 availableCredits（用于辅助核对权益）
pub fn extract_available_credits_total(value: Option<&serde_json::Value>) -> Option<f64> {
    let arr = value?.as_array()?;
    let mut sum = 0.0f64;
    let mut found = false;
    for entry in arr {
        if let Some(amount) = num_from_value(entry.get("creditAmount")) {
            if amount.is_finite() && amount >= 0.0 {
                sum += amount;
                found = true;
            }
        }
    }
    found.then(|| (sum * 100.0).round() / 100.0)
}

fn classify_tier_text(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    // 必须先判 Ultra Lite，再判 Ultra
    if lower.contains("ultra_lite")
        || lower.contains("ultra-lite")
        || lower.contains("ultra lite")
        || lower.contains("ultralite")
        || lower.contains("ultra-5x")
        || lower.contains("ultra_5x")
        || lower.contains("ultra 5x")
    {
        return Some("ultra_lite");
    }
    if lower.contains("ultra") {
        return Some("ultra");
    }
    if lower == "g1-pro-tier" || lower.contains("-pro-") || lower.ends_with("-pro") || lower.contains("ai pro") || lower == "pro" {
        return Some("pro");
    }
    if matches!(
        lower.as_str(),
        "free-tier" | "standard-tier" | "legacy-tier" | "legacy" | "free" | "inactive"
    ) || lower.contains("free tier")
        || lower.contains("standard tier")
    {
        return Some("inactive");
    }
    None
}

/// 将 Cloud Code `loadCodeAssist` 的 paidTier / currentTier 映射为本应用四档账号状态
/// 优先使用 paidTier（避免 Google 已知的 currentTier=free-tier 脱同步 bug）
pub fn map_cloud_code_tier_to_account_status(
    paid_tier: Option<&serde_json::Value>,
    current_tier: Option<&serde_json::Value>,
    _credits: Option<f64>,
) -> Option<&'static str> {
    for tier in [paid_tier, current_tier].into_iter().flatten() {
        if let Some(id) = tier.get("id").and_then(|v| v.as_str()) {
            if let Some(mapped) = classify_tier_text(id) {
                return Some(mapped);
            }
        }
        if let Some(name) = tier.get("name").and_then(|v| v.as_str()) {
            if let Some(mapped) = classify_tier_text(name) {
                return Some(mapped);
            }
        }
    }
    None
}

/// 将 loadCodeAssist + fetchAvailableModels + retrieveUserQuotaSummary 的综合信号分类为 7 态反重力健康结果
pub(crate) fn classify_antigravity_health(
    load_profile: Option<&serde_json::Value>,
    load_err: Option<&GoogleApiError>,
    models_err: Option<&GoogleApiError>,
    summary_err: Option<&GoogleApiError>,
    has_usable_models: bool,
    email: Option<&str>,
) -> AntigravityHealth {
    let all_errs = [load_err, models_err, summary_err];

    // 1. 授权失效 (401)
    for err in all_errs.into_iter().flatten() {
        if err.code == 401 {
            return AntigravityHealth {
                status: "token_revoked".to_string(),
                reason_code: err.reason.clone().or_else(|| Some("UNAUTHORIZED".to_string())),
                message: Some("OAuth 授权已失效或被撤销，请重新授权".to_string()),
                action_url: None,
            };
        }
    }

    // 2. 需账号验证 (VALIDATION_REQUIRED / validation_url，可挽救非永久封号)
    for err in all_errs.into_iter().flatten() {
        if is_verify_error(err) {
            return AntigravityHealth {
                status: "verify_required".to_string(),
                reason_code: err
                    .reason
                    .clone()
                    .or_else(|| Some("VALIDATION_REQUIRED".to_string())),
                message: Some(format_google_api_error_message(err)),
                action_url: err.validation_url.clone(),
            };
        }
    }

    // 3. 明确封禁 / 违反条款禁用 (TOS_VIOLATION / ACCOUNT_DISABLED / 显式 appeal_url)
    for err in all_errs.into_iter().flatten() {
        if is_ban_error(err) {
            return AntigravityHealth {
                status: "banned".to_string(),
                reason_code: err
                    .reason
                    .clone()
                    .or_else(|| err.status_name.clone())
                    .or_else(|| Some("ACCOUNT_DISABLED".to_string())),
                message: Some(format_google_api_error_message(err)),
                action_url: err.appeal_url.clone().or_else(|| err.help_url.clone()),
            };
        }
    }

    // 4. 检查 loadCodeAssist 返回的 ineligibleTiers（地区受限 / 违规封禁 / 资格受限）
    if let Some(profile) = load_profile {
        let has_active_tier = profile.get("paidTier").is_some_and(|v| v.is_object())
            || profile.get("currentTier").is_some_and(|v| v.is_object());
        if let Some(ineligible) = profile.get("ineligibleTiers").and_then(|v| v.as_array()) {
            let mut region_hit: Option<(String, Option<String>)> = None;
            let mut verify_hit: Option<(String, Option<String>, Option<String>)> = None;
            let mut ban_hit: Option<(String, Option<String>)> = None;
            let mut other_hit: Option<(String, Option<String>)> = None;

            for item in ineligible {
                let code = item
                    .get("reasonCode")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let msg = item
                    .get("reasonMessage")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let msg_lower = msg.as_deref().unwrap_or("").to_ascii_lowercase();
                let vurl = item
                    .get("validationUrl")
                    .or_else(|| item.get("validation_url"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|u| match email {
                        Some(em) => format_google_validation_url(u, em),
                        None => u.to_string(),
                    });

                let is_verify_tier = is_verify_reason_code(code)
                    || vurl.is_some()
                    || msg_lower.contains("verify your account")
                    || msg_lower.contains("account verification is required")
                    || msg_lower.contains("verification is required");
                let is_ban_tier = is_ban_reason_code(code)
                    || msg_lower.contains("violation of terms")
                    || msg_lower.contains("disabled in this account")
                    || msg_lower.contains("account has been suspended");

                if is_age_verification_signal(
                    Some(code),
                    msg.as_deref().unwrap_or(""),
                    vurl.as_deref(),
                ) {
                    let age_url = vurl.unwrap_or_else(|| {
                        let base_url = "https://myaccount.google.com/age-verification";
                        match email {
                            Some(em) => format_google_validation_url(base_url, em),
                            None => base_url.to_string(),
                        }
                    });
                    let merged_msg = msg.or_else(|| {
                        verify_hit.as_ref().and_then(|(_, existing_msg, _)| existing_msg.clone())
                    });
                    verify_hit = Some((
                        "AGE_VERIFICATION_REQUIRED".to_string(),
                        merged_msg,
                        Some(age_url),
                    ));
                } else if is_verify_tier {
                    match &mut verify_hit {
                        None => {
                            verify_hit = Some((
                                if code.is_empty() {
                                    "VALIDATION_REQUIRED".to_string()
                                } else {
                                    code.to_string()
                                },
                                msg,
                                vurl,
                            ));
                        }
                        Some((existing_code, existing_msg, existing_vurl)) => {
                            if existing_code.is_empty() && !code.is_empty() {
                                *existing_code = code.to_string();
                            }
                            if existing_msg.is_none() && msg.is_some() {
                                *existing_msg = msg;
                            }
                            if existing_vurl.is_none() && vurl.is_some() {
                                *existing_vurl = vurl;
                            }
                        }
                    }
                } else if is_ban_tier {
                    if ban_hit.is_none() {
                        ban_hit = Some((
                            if code.is_empty() {
                                "ACCOUNT_DISABLED".to_string()
                            } else {
                                code.to_string()
                            },
                            msg,
                        ));
                    }
                } else if is_region_reason_code(code) {
                    region_hit = Some((code.to_string(), msg));
                } else if !code.is_empty() && other_hit.is_none() {
                    other_hit = Some((code.to_string(), msg));
                }
            }

            // 验证要求与明确封禁不受 has_usable_models 抑制：Google 对未过验证/封禁的号，
            // fetchAvailableModels 仍可能返回模型配额列表，但实际客户端会在 Select plan 拦截。
            if let Some((code, msg, vurl)) = verify_hit {
                return AntigravityHealth {
                    status: "verify_required".to_string(),
                    reason_code: Some(code),
                    message: msg.or_else(|| Some("Google 要求验证此账号后才能使用反重力".to_string())),
                    action_url: vurl,
                };
            }
            if let Some((code, msg)) = ban_hit {
                return AntigravityHealth {
                    status: "banned".to_string(),
                    reason_code: Some(code),
                    message: msg.or_else(|| Some("该账号已被反重力服务禁用或限制访问".to_string())),
                    action_url: Some("https://antigravity.google.com/appeal".to_string()),
                };
            }

            if !has_usable_models {
                if let Some((code, msg)) = region_hit {
                    return AntigravityHealth {
                        status: "region_blocked".to_string(),
                        reason_code: Some(code),
                        message: msg.or_else(|| Some("当前地区或代理出口 IP 不在反重力支持范围内（非封禁）".to_string())),
                        action_url: None,
                    };
                }
                if !has_active_tier {
                    if let Some((code, msg)) = other_hit {
                        return AntigravityHealth {
                            status: "ineligible".to_string(),
                            reason_code: Some(code),
                            message: msg.or_else(|| Some("当前账号暂不满足反重力资格条件".to_string())),
                            action_url: None,
                        };
                    }
                }
            }
        }
    }

    // 5. 错误响应中的地区受限 / 资格受限
    // 当 fetchAvailableModels 已返回可用模型时，跳过可选汇总接口 summary_err 的非致命 403（如免费号返回 SUBSCRIPTION_REQUIRED）
    let eligibility_errs: &[Option<&GoogleApiError>] = if has_usable_models {
        &[load_err, models_err]
    } else {
        &[load_err, models_err, summary_err]
    };
    for err in eligibility_errs.iter().copied().flatten() {
        if err.reason.as_deref().is_some_and(is_region_reason_code) {
            return AntigravityHealth {
                status: "region_blocked".to_string(),
                reason_code: err.reason.clone(),
                message: Some("当前地区或代理出口 IP 不支持反重力（非封禁）".to_string()),
                action_url: None,
            };
        }
        if err.reason.as_deref().is_some_and(is_ineligible_reason_code) {
            return AntigravityHealth {
                status: "ineligible".to_string(),
                reason_code: err.reason.clone(),
                message: Some(format_google_api_error_message(err)),
                action_url: None,
            };
        }
    }

    // 6. 正常可用
    if has_usable_models {
        return AntigravityHealth {
            status: "normal".to_string(),
            reason_code: None,
            message: None,
            action_url: None,
        };
    }

    // 7. 未拿到可用模型且存在 403 拒绝 -> 若无具体原因，标记为 ineligible/受限而非误报正常
    if let Some(err) = models_err.or(load_err).or(summary_err) {
        if err.code == 403 {
            return AntigravityHealth {
                status: "ineligible".to_string(),
                reason_code: err
                    .reason
                    .clone()
                    .or_else(|| err.status_name.clone())
                    .or_else(|| Some("FORBIDDEN".to_string())),
                message: Some(format_google_api_error_message(err)),
                action_url: err.appeal_url.clone().or_else(|| err.validation_url.clone()),
            };
        }
        return AntigravityHealth {
            status: "error".to_string(),
            reason_code: err.reason.clone().or_else(|| Some(format!("HTTP_{}", err.code))),
            message: Some(format_google_api_error_message(err)),
            action_url: None,
        };
    }

    if load_profile.is_some() {
        return AntigravityHealth {
            status: "error".to_string(),
            reason_code: Some("EMPTY_MODELS_RESPONSE".to_string()),
            message: Some("Google Cloud Code 未返回任何可用模型列表，请稍后重试或重新授权".to_string()),
            action_url: None,
        };
    }

    AntigravityHealth {
        status: "error".to_string(),
        reason_code: Some("NETWORK_ERROR".to_string()),
        message: Some("无法连接 Google Cloud Code 接口，请检查网络或代理设置".to_string()),
        action_url: None,
    }
}

async fn try_onboard_user(
    client: &reqwest::Client,
    base_url: &str,
    access_token: &str,
    ide_version: &str,
    load_ua: &str,
    tier_id: &str,
    project_id: Option<&str>,
) -> Option<String> {
    let clean_proj = valid_cloud_code_project_id(project_id);
    let mut payload = serde_json::json!({
        "tierId": tier_id,
        "metadata": build_cloud_code_metadata(ide_version, clean_proj)
    });
    if let Some(proj) = clean_proj {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "cloudaicompanionProject".to_string(),
                serde_json::Value::String(proj.to_string()),
            );
        }
    }

    let resp = client
        .post(format!("{}/{}", base_url, ONBOARD_USER_PATH))
        .bearer_auth(access_token)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, load_ua)
        .json(&payload)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let mut data: serde_json::Value = resp.json().await.ok()?;

    for _ in 0..ONBOARD_MAX_POLLS {
        if data.get("done").and_then(|v| v.as_bool()) == Some(true) {
            return extract_cloud_code_project_id(
                data.get("response")
                    .and_then(|r| r.get("cloudaicompanionProject")),
            );
        }
        let op_name = data
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        tokio::time::sleep(Duration::from_millis(ONBOARD_POLL_DELAY_MS)).await;
        let poll = client
            .get(format!("{}/v1internal/{}", base_url, op_name))
            .bearer_auth(access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, load_ua)
            .send()
            .await
            .ok()?;
        if !poll.status().is_success() {
            return None;
        }
        data = poll.json().await.ok()?;
    }
    None
}

fn random_6_alnum() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut buf = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut buf);
    buf.iter()
        .map(|b| ALPHABET[(*b as usize) % ALPHABET.len()] as char)
        .collect()
}

/// 按 1-Token 推理预检优先级将已解析的错误归类为对应预检结果（严格区分封禁/年龄验证/地区受限/资格受限/未知错误）
fn classify_preflight_error(
    parsed: &GoogleApiError,
    email_hint: Option<&str>,
    model: &str,
    from_sse_200: bool,
) -> Option<InferencePreflightResult> {
    // 1. 年龄验证最高优先级
    if is_age_verification_signal(
        parsed.reason.as_deref(),
        &parsed.message,
        parsed.validation_url.as_deref(),
    ) {
        let action_url = parsed.validation_url.clone().or_else(|| {
            let base = "https://myaccount.google.com/age-verification";
            Some(match email_hint {
                Some(em) => format_google_validation_url(base, em),
                None => base.to_string(),
            })
        });
        return Some(InferencePreflightResult {
            status: "age_verify".to_string(),
            reason_code: Some("AGE_VERIFICATION_REQUIRED".to_string()),
            message: Some(format_google_api_error_message(parsed)),
            action_url,
            model_used: Some(model.to_string()),
        });
    }
    // 2. 订阅许可缺失（Free 号无许可，不判封禁）
    if is_subscription_license_error(parsed.reason.as_deref(), &parsed.message) {
        return Some(InferencePreflightResult {
            status: "subscription_required".to_string(),
            reason_code: Some("SUBSCRIPTION_REQUIRED".to_string()),
            message: Some(format_google_api_error_message(parsed)),
            action_url: None,
            model_used: Some(model.to_string()),
        });
    }
    // 3. 需账号验证（优先于永久封禁：若同时存在 validation_url 与封禁信号，可验证解封优先）
    if is_verify_error(parsed) || parsed.validation_url.is_some() {
        return Some(InferencePreflightResult {
            status: "verify_required".to_string(),
            reason_code: parsed
                .reason
                .clone()
                .or_else(|| Some("VALIDATION_REQUIRED".to_string())),
            message: Some(format_google_api_error_message(parsed)),
            action_url: parsed.validation_url.clone(),
            model_used: Some(model.to_string()),
        });
    }
    // 4. 明确封禁 / ToS 违规 / 申诉链接
    let is_tos = parsed.reason.as_deref().is_some_and(|r| {
        r.eq_ignore_ascii_case("TOS_VIOLATION") || r.eq_ignore_ascii_case("TERMS_OF_SERVICE")
    });
    if is_ban_error(parsed) || is_tos || parsed.appeal_url.is_some() {
        return Some(InferencePreflightResult {
            status: "banned".to_string(),
            reason_code: parsed
                .reason
                .clone()
                .or_else(|| parsed.status_name.clone())
                .or_else(|| Some("ACCOUNT_DISABLED".to_string())),
            message: Some(format_google_api_error_message(parsed)),
            action_url: parsed
                .appeal_url
                .clone()
                .or_else(|| Some("https://antigravity.google.com/appeal".to_string())),
            model_used: Some(model.to_string()),
        });
    }
    // 4.5 地区受限 / 资格受限（严禁误判为封禁，不设 appeal_url）
    let lower_msg = parsed.message.to_ascii_lowercase();
    let is_region_blocked = parsed.reason.as_deref().is_some_and(is_region_reason_code)
        || parsed
            .status_name
            .as_deref()
            .is_some_and(is_region_reason_code)
        || lower_msg.contains("unsupported location")
        || lower_msg.contains("not available in your country")
        || lower_msg.contains("not available in your region")
        || lower_msg.contains("country is not supported")
        || lower_msg.contains("region is not supported")
        || lower_msg.contains("geo restricted")
        || lower_msg.contains("location is not supported");
    if is_region_blocked {
        return Some(InferencePreflightResult {
            status: "region_blocked".to_string(),
            reason_code: parsed
                .reason
                .clone()
                .or_else(|| Some("UNSUPPORTED_LOCATION".to_string())),
            message: Some("当前地区或代理出口 IP 不支持反重力（非封禁）".to_string()),
            action_url: None,
            model_used: Some(model.to_string()),
        });
    }

    let is_ineligible = parsed.reason.as_deref().is_some_and(is_ineligible_reason_code)
        || parsed
            .status_name
            .as_deref()
            .is_some_and(is_ineligible_reason_code)
        || lower_msg.contains("workspace is not supported")
        || lower_msg.contains("workspace not supported")
        || lower_msg.contains("not eligible");
    if is_ineligible {
        return Some(InferencePreflightResult {
            status: "ineligible".to_string(),
            reason_code: parsed
                .reason
                .clone()
                .or_else(|| parsed.status_name.clone())
                .or_else(|| Some("INELIGIBLE".to_string())),
            message: Some(format_google_api_error_message(parsed)),
            action_url: None,
            model_used: Some(model.to_string()),
        });
    }

    if from_sse_200 {
        return None;
    }

    // 5. 其余未明确归类的 403 兜底为 error（严禁伪造 banned 与 appeal_url）
    Some(InferencePreflightResult {
        status: "error".to_string(),
        reason_code: parsed
            .reason
            .clone()
            .or_else(|| parsed.status_name.clone())
            .or_else(|| Some("FORBIDDEN".to_string())),
        message: Some(format_google_api_error_message(parsed)),
        action_url: None,
        model_used: Some(model.to_string()),
    })
}

/// 判断 SSE 累积缓冲中去除空白和 SSE 注释行（以 `:` 开头）后是否包含有效数据内容
fn sse_has_meaningful_data(buf: &str) -> bool {
    buf.lines().any(|line| {
        let l = line.trim();
        !l.is_empty() && !l.starts_with(':')
    })
}

/// 将原始字节切片解码为合法 UTF-8 文本，保留末尾最多 3 字节的不完整 UTF-8 尾部等待下个 chunk 拼接；
/// `flush == true` 时（流结束/超时）把所有剩余字节以 `from_utf8_lossy` 兜底刷出。
fn decode_utf8_streaming(raw_buf: &mut Vec<u8>, out: &mut String, flush: bool) {
    if raw_buf.is_empty() {
        return;
    }
    match std::str::from_utf8(raw_buf) {
        Ok(valid) => {
            out.push_str(valid);
            raw_buf.clear();
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to > 0 {
                if let Ok(valid) = std::str::from_utf8(&raw_buf[..valid_up_to]) {
                    out.push_str(valid);
                }
            }
            if err.error_len().is_none() && !flush {
                // 尾部是不完整的多字节 UTF-8 序列，保留至下个 chunk 拼接
                raw_buf.drain(..valid_up_to);
            } else if let Some(invalid_len) = err.error_len() {
                out.push('\u{FFFD}');
                raw_buf.drain(..valid_up_to + invalid_len);
                decode_utf8_streaming(raw_buf, out, flush);
            } else {
                // flush == true 且尾部不完整
                out.push_str(&String::from_utf8_lossy(&raw_buf[valid_up_to..]));
                raw_buf.clear();
            }
        }
    }
}

/// 枚举 SSE 缓冲中的所有完整（以及流结束时的尾部）事件载荷与单行载荷
fn collect_sse_json_values(buf: &str) -> Vec<(String, serde_json::Value)> {
    let mut results: Vec<(String, serde_json::Value)> = Vec::new();
    let mut event_data = String::new();
    let mut joined_data = String::new();

    let mut try_push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if val.is_object() {
                results.push((trimmed.to_string(), val));
            }
        }
    };

    for line in buf.lines() {
        let l = line.trim();
        if l.is_empty() {
            if !event_data.is_empty() {
                try_push(&event_data);
                event_data.clear();
            }
            continue;
        }
        if l.starts_with(':') {
            continue;
        }
        // 忽略标准 SSE 元数据字段（event:/id:/retry:），避免污染 JSON 拼接
        if l.starts_with("event:") || l.starts_with("id:") || l.starts_with("retry:") {
            continue;
        }
        let payload = l.strip_prefix("data:").map(str::trim).unwrap_or(l);
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        try_push(payload);
        if !event_data.is_empty() {
            event_data.push('\n');
        }
        event_data.push_str(payload);
        try_push(&event_data);
        if !joined_data.is_empty() {
            joined_data.push('\n');
        }
        joined_data.push_str(payload);
    }
    if !event_data.is_empty() {
        try_push(&event_data);
    }
    drop(try_push);
    if results.is_empty() && !joined_data.is_empty() {
        let trimmed = joined_data.trim();
        if !trimmed.is_empty() && trimmed != "[DONE]" {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                if val.is_object() {
                    results.push((trimmed.to_string(), val));
                }
            }
        }
    }
    results
}

/// 判断已解析的 JSON 对象是否为有效的推理响应载荷（必须含非空 candidates 且不含 error）
fn is_valid_preflight_response_json(val: &serde_json::Value) -> bool {
    if val.get("error").is_some_and(|e| !e.is_null()) {
        return false;
    }
    if let Some(cands) = val.get("candidates").and_then(|v| v.as_array()) {
        if !cands.is_empty() {
            return true;
        }
    }
    if let Some(resp) = val.get("response").and_then(|v| v.as_object()) {
        if resp.get("error").is_some_and(|e| !e.is_null()) {
            return false;
        }
        if let Some(cands) = resp.get("candidates").and_then(|v| v.as_array()) {
            if !cands.is_empty() {
                return true;
            }
        }
    }
    false
}

/// 尝试从累积的 SSE 文本中提取已完整可解析的 JSON `{"error": ...}`
fn try_parse_complete_sse_error_json(buf: &str) -> Option<String> {
    for (raw, val) in collect_sse_json_values(buf) {
        if val.get("error").is_some_and(|e| !e.is_null()) {
            return Some(raw);
        }
        if let Some(resp) = val.get("response").and_then(|v| v.as_object()) {
            if resp.get("error").is_some_and(|e| !e.is_null()) {
                return Some(raw);
            }
        }
    }
    None
}

/// 尝试从累积的 SSE 文本中确认是否已收到完整的有效推理响应 JSON（且不含 error）
fn has_complete_sse_valid_response(buf: &str) -> bool {
    let parsed = collect_sse_json_values(buf);
    if parsed.iter().any(|(_, v)| {
        v.get("error").is_some_and(|e| !e.is_null())
            || v.get("response")
                .and_then(|r| r.get("error"))
                .is_some_and(|e| !e.is_null())
    }) {
        return false;
    }
    parsed.iter().any(|(_, v)| is_valid_preflight_response_json(v))
}

/// 从 200 SSE 响应中提取嵌入的 JSON error（如有）；支持跨块拼接与兜底返回原始片段
fn extract_sse_chunk_error_json(chunk_text: &str) -> Option<String> {
    if !sse_has_meaningful_data(chunk_text) {
        return None;
    }
    if let Some(parsed) = try_parse_complete_sse_error_json(chunk_text) {
        return Some(parsed);
    }
    let trimmed = chunk_text.trim();
    if !trimmed.contains("\"error\"") {
        return None;
    }
    Some(trimmed.to_string())
}

fn strip_model_prefix(model: &str) -> &str {
    let t = model.trim();
    t.strip_prefix("models/").unwrap_or(t)
}

fn is_non_text_generation_model(model_lower: &str) -> bool {
    model_lower.contains("embedding")
        || model_lower.contains("imagen")
        || model_lower.contains("veo")
        || model_lower.contains("aqa")
        || model_lower.contains("image")
        || model_lower.contains("tts")
        || model_lower.contains("audio")
        || model_lower.contains("live")
}

/// 1-Token 推理验封预检：绕过仅查配额端点可能漏判隐性封禁/年龄验证的问题
pub async fn run_antigravity_inference_preflight(
    client: &reqwest::Client,
    access_token: &str,
    effective_base: &str,
    effective_project_id: Option<&str>,
    email_hint: Option<&str>,
    available_models: &[String],
) -> InferencePreflightResult {
    const SSE_READ_DEADLINE: Duration = Duration::from_secs(4);
    const SSE_MAX_BYTES: usize = 64 * 1024;

    let url = format!(
        "{}/{}",
        effective_base.trim_end_matches('/'),
        STREAM_GENERATE_CONTENT_PATH
    );
    let clean_project = valid_cloud_code_project_id(effective_project_id);
    let mut last_error_msg: Option<String> = None;
    let mut saw_rate_limited = false;
    let mut last_rate_limited_model: Option<String> = None;
    let mut saw_timeout = false;
    let mut last_timeout_model: Option<String> = None;

    let mut candidate_models: Vec<String> = Vec::new();
    for preferred in PREFLIGHT_CANDIDATE_MODELS {
        if let Some(matched) = available_models
            .iter()
            .map(|m| strip_model_prefix(m))
            .find(|m| m.eq_ignore_ascii_case(preferred))
        {
            if !matched.is_empty()
                && !candidate_models
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(matched))
            {
                candidate_models.push(matched.to_string());
            }
        }
    }
    let mut extra_gemini_added = 0usize;
    for raw_model in available_models {
        if extra_gemini_added >= 3 {
            break;
        }
        let cleaned = strip_model_prefix(raw_model);
        if cleaned.is_empty() {
            continue;
        }
        let lower = cleaned.to_ascii_lowercase();
        if !lower.contains("gemini") || is_non_text_generation_model(&lower) {
            continue;
        }
        if candidate_models
            .iter()
            .any(|x| x.eq_ignore_ascii_case(cleaned))
        {
            continue;
        }
        candidate_models.push(cleaned.to_string());
        extra_gemini_added += 1;
    }
    // 仅在 available_models 为空或未命中任何文本生成 Gemini 模型时才回退到内置默认候选列表
    if candidate_models.is_empty() {
        for fallback in PREFLIGHT_CANDIDATE_MODELS {
            if !candidate_models
                .iter()
                .any(|x| x.eq_ignore_ascii_case(fallback))
            {
                candidate_models.push((*fallback).to_string());
            }
        }
    }

    for model in &candidate_models {
        let unix_ms = Utc::now().timestamp_millis();
        let req_id = format!("req_{}_{}", unix_ms, random_6_alnum());
        let sess_id = format!("sess_{}_{}", unix_ms, random_6_alnum());

        let mut payload = serde_json::json!({
            "requestId": req_id,
            "model": model,
            "userAgent": "antigravity",
            "requestType": "agent",
            "request": {
                "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }],
                "session_id": sess_id,
                "systemInstruction": {
                    "parts": [{ "text": ANTIGRAVITY_SYSTEM_PROMPT }]
                },
                "generationConfig": { "temperature": 0, "maxOutputTokens": 1 }
            }
        });
        if let Some(proj) = clean_project {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert(
                    "project".to_string(),
                    serde_json::Value::String(proj.to_string()),
                );
            }
        }

        let mut resp = match client
            .post(&url)
            .timeout(PREFLIGHT_TIMEOUT)
            .bearer_auth(access_token)
            .header(reqwest::header::USER_AGENT, PREFLIGHT_USER_AGENT)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                if e.is_timeout() {
                    // 单模型超时可能是单个后端路由慢，记录并尝试下一个候选模型；全部失败时再报超时
                    saw_timeout = true;
                    last_timeout_model = Some(model.clone());
                    last_error_msg = Some(format!("模型 {} 1-Token 推理预检超时：{}", model, e));
                    continue;
                }
                return InferencePreflightResult {
                    status: "error".to_string(),
                    reason_code: Some("PREFLIGHT_NETWORK_ERROR".to_string()),
                    message: Some(format!("1-Token 推理预检请求失败：{}", e)),
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }
        };

        let status = resp.status();
        if status.is_success() {
            // 在 4s 总截止时间与 64 KiB 有效数据缓冲上限内循环读取 SSE 字节块：
            // 1) 使用 Vec<u8> 缓冲并按 UTF-8 边界流式解码，防止多字节字符跨 TCP chunk 切分损坏；
            // 2) 仅在收到完整可解析的 SSE data JSON 且包含有效 candidates（且无 error）时才判 passed；
            // 3) 读流超时、读流 I/O 错误、空流或内嵌未归类 error 绝不静默放行成 passed。
            let sse_deadline = tokio::time::Instant::now() + SSE_READ_DEADLINE;
            let mut raw_pending: Vec<u8> = Vec::new();
            let mut sse_buf = String::new();
            let mut line_pending = String::new();
            let mut dropping_comment_line = false;
            let mut total_raw_read: usize = 0;
            const SSE_MAX_RAW_BYTES: usize = 256 * 1024;
            const SSE_MAX_LINE_BYTES: usize = 64 * 1024;
            let mut complete_err_json: Option<String> = None;
            let mut saw_valid_output = false;
            let mut saw_eof = false;
            let mut timed_out = false;
            let mut read_err_msg: Option<String> = None;

            let push_sse_line = |buf: &mut String, line: &str| {
                if line.trim_start().starts_with(':') || buf.len() >= SSE_MAX_BYTES {
                    return;
                }
                let allow = SSE_MAX_BYTES.saturating_sub(buf.len());
                if line.len() <= allow {
                    buf.push_str(line);
                } else {
                    let clipped: String = line
                        .char_indices()
                        .take_while(|(idx, ch)| idx + ch.len_utf8() <= allow)
                        .map(|(_, ch)| ch)
                        .collect();
                    buf.push_str(&clipped);
                }
            };

            let feed_sse_text = |text: &str,
                                 line_pending: &mut String,
                                 dropping_comment: &mut bool,
                                 buf: &mut String| {
                for piece in text.split_inclusive('\n') {
                    let ends_nl = piece.ends_with('\n');
                    if *dropping_comment {
                        if ends_nl {
                            *dropping_comment = false;
                        }
                        continue;
                    }
                    let line_allow = SSE_MAX_LINE_BYTES.saturating_sub(line_pending.len());
                    if piece.len() <= line_allow {
                        line_pending.push_str(piece);
                    } else if line_allow > 0 {
                        let clipped: String = piece
                            .char_indices()
                            .take_while(|(idx, ch)| idx + ch.len_utf8() <= line_allow)
                            .map(|(_, ch)| ch)
                            .collect();
                        line_pending.push_str(&clipped);
                    }
                    // 仅当收到整行结束或超长行触发上限时判定该整行是否为 `:` 注释
                    if ends_nl {
                        push_sse_line(buf, line_pending);
                        line_pending.clear();
                    } else if line_pending.trim_start().starts_with(':') {
                        // 行首已确认是 SSE 注释，丢弃本行后续片段，防止超大心跳/注释行膨胀内存
                        line_pending.clear();
                        *dropping_comment = true;
                    } else if line_pending.len() >= SSE_MAX_LINE_BYTES {
                        // 超长非注释行直接刷出至 sse_buf（受 SSE_MAX_BYTES 上限保护）
                        push_sse_line(buf, line_pending);
                        line_pending.clear();
                    }
                }
            };

            while sse_buf.len() < SSE_MAX_BYTES && total_raw_read < SSE_MAX_RAW_BYTES {
                let now = tokio::time::Instant::now();
                if now >= sse_deadline {
                    timed_out = true;
                    break;
                }
                let remaining = sse_deadline.saturating_duration_since(now);
                match tokio::time::timeout(remaining, resp.chunk()).await {
                    Ok(Ok(Some(chunk))) => {
                        total_raw_read = total_raw_read.saturating_add(chunk.len());
                        raw_pending.extend_from_slice(&chunk);

                        let mut decoded = String::new();
                        decode_utf8_streaming(&mut raw_pending, &mut decoded, false);

                        // 跨 TCP chunk 维护行首状态机：仅按完整行首判定 `: keepalive` 注释，避免 JSON 在 `:` 处断包被误丢弃
                        feed_sse_text(
                            &decoded,
                            &mut line_pending,
                            &mut dropping_comment_line,
                            &mut sse_buf,
                        );

                        if !sse_has_meaningful_data(&sse_buf) {
                            continue;
                        }

                        if let Some(parsed_err) = try_parse_complete_sse_error_json(&sse_buf) {
                            complete_err_json = Some(parsed_err);
                            break;
                        }

                        if has_complete_sse_valid_response(&sse_buf) {
                            saw_valid_output = true;
                            break;
                        }
                    }
                    Ok(Ok(None)) => {
                        saw_eof = true;
                        break;
                    }
                    Ok(Err(e)) => {
                        read_err_msg = Some(e.to_string());
                        break;
                    }
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            }

            // 刷出末尾残留字节与未换行尾部（如有），并在最终文本上补做一次完整 JSON 判定
            if !raw_pending.is_empty() {
                let mut tail = String::new();
                decode_utf8_streaming(&mut raw_pending, &mut tail, true);
                feed_sse_text(
                    &tail,
                    &mut line_pending,
                    &mut dropping_comment_line,
                    &mut sse_buf,
                );
            }
            if !dropping_comment_line && !line_pending.is_empty() {
                push_sse_line(&mut sse_buf, &line_pending);
                line_pending.clear();
            }

            if !saw_valid_output && complete_err_json.is_none() {
                if let Some(parsed_err) = try_parse_complete_sse_error_json(&sse_buf) {
                    complete_err_json = Some(parsed_err);
                } else if has_complete_sse_valid_response(&sse_buf) {
                    saw_valid_output = true;
                }
            }

            if saw_valid_output {
                return InferencePreflightResult {
                    status: "passed".to_string(),
                    reason_code: None,
                    message: None,
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }

            let err_json_opt =
                complete_err_json.or_else(|| extract_sse_chunk_error_json(&sse_buf));
            if let Some(err_json) = err_json_opt {
                let err_val = serde_json::from_str::<serde_json::Value>(&err_json).ok();
                let err_obj = err_val
                    .as_ref()
                    .and_then(|v| {
                        v.get("error")
                            .or_else(|| v.get("response").and_then(|r| r.get("error")))
                    });
                let err_code = err_obj
                    .and_then(|e| e.get("code"))
                    .and_then(|v| v.as_u64())
                    .map(|c| c as u16)
                    .unwrap_or(500);
                let err_status_str = err_obj
                    .and_then(|e| e.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if err_code == 401 {
                    return InferencePreflightResult {
                        status: "auth_expired".to_string(),
                        reason_code: Some("UNAUTHORIZED".to_string()),
                        message: Some("OAuth 授权已失效或被撤销，请重新授权".to_string()),
                        action_url: None,
                        model_used: Some(model.clone()),
                    };
                }
                let parsed = parse_google_api_error(err_code, &err_json, email_hint);
                if let Some(classified) =
                    classify_preflight_error(&parsed, email_hint, model, true)
                {
                    return classified;
                }
                if err_code == 429 || err_status_str.eq_ignore_ascii_case("RESOURCE_EXHAUSTED") {
                    saw_rate_limited = true;
                    last_rate_limited_model = Some(model.clone());
                    continue;
                }
                if err_code == 400 || err_code == 404 {
                    last_error_msg = Some(format!(
                        "模型 {} SSE 返回错误 {}：{}",
                        model, err_code, parsed.message
                    ));
                    continue;
                }
                return InferencePreflightResult {
                    status: "error".to_string(),
                    reason_code: parsed
                        .reason
                        .clone()
                        .or_else(|| parsed.status_name.clone())
                        .or_else(|| Some(format!("PREFLIGHT_SSE_ERROR_{}", err_code))),
                    message: Some(format_google_api_error_message(&parsed)),
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }

            if let Some(io_err) = read_err_msg {
                return InferencePreflightResult {
                    status: "error".to_string(),
                    reason_code: Some("PREFLIGHT_STREAM_ERROR".to_string()),
                    message: Some(format!("1-Token 推理预检读取响应流失败：{}", io_err)),
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }
            if timed_out {
                return InferencePreflightResult {
                    status: "error".to_string(),
                    reason_code: Some("PREFLIGHT_STREAM_TIMEOUT".to_string()),
                    message: Some("1-Token 推理预检响应流读取超时，未收到有效推理输出".to_string()),
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }
            if saw_eof && !sse_has_meaningful_data(&sse_buf) {
                return InferencePreflightResult {
                    status: "error".to_string(),
                    reason_code: Some("PREFLIGHT_EMPTY_STREAM".to_string()),
                    message: Some("1-Token 推理预检收到空响应流，请稍后重试".to_string()),
                    action_url: None,
                    model_used: Some(model.clone()),
                };
            }
            return InferencePreflightResult {
                status: "error".to_string(),
                reason_code: Some("PREFLIGHT_INVALID_STREAM".to_string()),
                message: Some("1-Token 推理预检未收到有效的推理响应内容，请稍后重试".to_string()),
                action_url: None,
                model_used: Some(model.clone()),
            };
        }

        let code = status.as_u16();
        let body = resp.text().await.unwrap_or_default();

        if code == 401 {
            return InferencePreflightResult {
                status: "auth_expired".to_string(),
                reason_code: Some("UNAUTHORIZED".to_string()),
                message: Some("OAuth 授权已失效或被撤销，请重新授权".to_string()),
                action_url: None,
                model_used: Some(model.clone()),
            };
        }

        if code == 403 {
            let parsed = parse_google_api_error(403, &body, email_hint);
            if let Some(classified) = classify_preflight_error(&parsed, email_hint, model, false) {
                return classified;
            }
        }

        if code == 429 {
            saw_rate_limited = true;
            last_rate_limited_model = Some(model.clone());
            continue;
        }

        if code == 400 || code == 404 {
            let parsed = parse_google_api_error(code, &body, email_hint);
            // 若 400/404 响应中携带明确的验证/封禁/地区/资格拒绝信号，立即返回，不当作模型不兼容跳过
            if let Some(classified) = classify_preflight_error(&parsed, email_hint, model, true) {
                return classified;
            }
            last_error_msg = Some(format!(
                "模型 {} 返回 HTTP {}：{}",
                model, code, parsed.message
            ));
            continue;
        }

        let parsed = parse_google_api_error(code, &body, email_hint);
        return InferencePreflightResult {
            status: "error".to_string(),
            reason_code: parsed
                .reason
                .clone()
                .or_else(|| Some(format!("HTTP_{}", code))),
            message: Some(format_google_api_error_message(&parsed)),
            action_url: None,
            model_used: Some(model.clone()),
        };
    }

    if saw_rate_limited {
        return InferencePreflightResult {
            status: "rate_limited".to_string(),
            reason_code: Some("RESOURCE_EXHAUSTED".to_string()),
            message: Some("推理接口暂时限流冷却（429），非封禁".to_string()),
            action_url: None,
            model_used: last_rate_limited_model,
        };
    }

    if saw_timeout {
        return InferencePreflightResult {
            status: "error".to_string(),
            reason_code: Some("PREFLIGHT_TIMEOUT".to_string()),
            message: last_error_msg.or_else(|| Some("1-Token 推理预检请求超时".to_string())),
            action_url: None,
            model_used: last_timeout_model,
        };
    }

    InferencePreflightResult {
        status: "error".to_string(),
        reason_code: Some("PREFLIGHT_MODELS_UNAVAILABLE".to_string()),
        message: last_error_msg.or_else(|| Some("所有候选预检模型均不可用".to_string())),
        action_url: None,
        model_used: None,
    }
}

fn sanitize_detected_tier_for_health(
    health: &AntigravityHealth,
    has_paid_tier: bool,
    detected_status: &mut Option<String>,
    detected_tier_id: &mut Option<String>,
    detected_tier_name: &mut Option<String>,
) {
    if health.status != "normal"
        && !has_paid_tier
        && detected_status.as_deref() == Some("inactive")
    {
        *detected_status = None;
        *detected_tier_id = None;
        *detected_tier_name = None;
    }
}

async fn probe_gemini_cloud_code_inner(
    client: &reqwest::Client,
    p: &AiOAuthProvider,
    current: &mut StoredOAuthTokens,
    history: &mut TokenHistory,
    checked_at: &str,
    run_preflight: bool,
    did_refresh: &mut bool,
) -> CloudCodeProbeOutcome {
    let ide_version = resolve_cloud_code_ide_version(detect_local_antigravity_version().as_deref());
    let load_ua = build_load_code_assist_user_agent(&ide_version);
    let cloud_ua = build_cloud_code_user_agent(&ide_version);
    let x_goog = load_code_assist_x_goog_api_client();
    let url_override = std::env::var("ANTIGRAVITY_CLOUD_CODE_URL_OVERRIDE").ok();
    let email_hint = current.email.clone();

    let initial_proj = valid_cloud_code_project_id(current.project_id.as_deref()).map(str::to_string);
    let initial_gcp_tos = current.is_gcp_tos.unwrap_or(false);
    let initial_base = select_cloud_code_base_url(
        initial_proj.as_deref(),
        initial_gcp_tos,
        url_override.as_deref(),
    );

    // Step 1: loadCodeAssist（解析订阅档位、积分、GCP ToS 路由、项目 ID 与 ineligibleTiers）
    let load_payload = build_load_code_assist_payload(&ide_version, initial_proj.as_deref());
    let mut resolved_project_id: Option<String> = None;
    let mut resolved_is_gcp_tos: Option<bool> = None;
    let mut detected_plan: Option<String> = None;
    let mut detected_tier_id: Option<String> = None;
    let mut detected_tier_name: Option<String> = None;
    let mut detected_status: Option<String> = None;
    let mut detected_credits: Option<f64> = None;
    let mut available_credits: Option<serde_json::Value> = None;
    let mut load_profile: Option<serde_json::Value> = None;
    let mut load_error: Option<GoogleApiError> = None;
    let mut unsupported_client_seen = false;
    let mut has_paid_tier = false;

    for load_try in 0..2 {
        let resp_res = client
            .post(format!("{}/{}", initial_base, LOAD_CODE_ASSIST_PATH))
            .bearer_auth(&current.access_token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::USER_AGENT, &load_ua)
            .header("x-goog-api-client", &x_goog)
            .header(reqwest::header::ACCEPT, "*/*")
            .json(&load_payload)
            .send()
            .await;

        let Ok(resp) = resp_res else {
            break;
        };
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            && load_try == 0
            && current.refresh_token.is_some()
        {
            *did_refresh = true;
            match refresh_oauth_tokens(client, "gemini", p, current).await {
                Ok(updated) => {
                    history.replace(current, updated);
                    continue;
                }
                Err(e) => {
                    return CloudCodeProbeOutcome {
                        usage: Err(e.clone()),
                        detected_status: None,
                        detected_tier_id: None,
                        detected_tier_name: None,
                        detected_credits: None,
                        health: classify_refresh_error_health(&e),
                        preflight_status: None,
                        checked_at: checked_at.to_string(),
                    };
                }
            }
        }
        if status.is_success() {
            if let Ok(profile) = resp.json::<serde_json::Value>().await {
                let paid_tier = profile.get("paidTier").filter(|v| v.is_object());
                has_paid_tier = paid_tier.is_some();
                let current_tier = profile.get("currentTier").filter(|v| v.is_object());
                let primary_tier = paid_tier.or(current_tier);
                if let Some(tid) = primary_tier
                    .and_then(|t| t.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    detected_tier_id = Some(tid.to_string());
                }
                if let Some(tname) = primary_tier
                    .and_then(|t| t.get("name"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    detected_tier_name = Some(tname.to_string());
                }
                if let Some(pname) = detected_tier_name.as_deref().or(detected_tier_id.as_deref()) {
                    detected_plan = Some(pname.to_string());
                    current.plan = Some(pname.to_string());
                }
                if let Some(ac) = paid_tier
                    .and_then(|t| t.get("availableCredits"))
                    .or_else(|| current_tier.and_then(|t| t.get("availableCredits")))
                {
                    detected_credits = extract_available_credits_total(Some(ac));
                    available_credits = Some(ac.clone());
                }
                detected_status = map_cloud_code_tier_to_account_status(
                    paid_tier,
                    current_tier,
                    detected_credits,
                )
                .map(str::to_string);

                resolved_is_gcp_tos = extract_uses_gcp_tos(&profile);
                if let Some(flag) = resolved_is_gcp_tos {
                    current.is_gcp_tos = Some(flag);
                }

                unsupported_client_seen = profile
                    .get("ineligibleTiers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter().any(|t| {
                            t.get("reasonCode").and_then(|r| r.as_str())
                                == Some("UNSUPPORTED_CLIENT")
                        })
                    })
                    .unwrap_or(false);

                let has_ineligible_block = profile
                    .get("ineligibleTiers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter().any(|t| {
                            let has_vurl = t
                                .get("validationUrl")
                                .or_else(|| t.get("validation_url"))
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .is_some_and(|s| !s.is_empty());
                            let code = t
                                .get("reasonCode")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .trim();
                            let msg_lower = t
                                .get("reasonMessage")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            has_vurl
                                || is_verify_reason_code(code)
                                || is_ban_reason_code(code)
                                || is_region_reason_code(code)
                                || is_age_verification_signal(Some(code), &msg_lower, None)
                                || msg_lower.contains("verify your account")
                                || msg_lower.contains("account verification is required")
                                || msg_lower.contains("verification is required")
                                || msg_lower.contains("violation of terms")
                                || msg_lower.contains("disabled in this account")
                                || msg_lower.contains("account has been suspended")
                        })
                    })
                    .unwrap_or(false);

                resolved_project_id =
                    extract_cloud_code_project_id(profile.get("cloudaicompanionProject"));
                if resolved_project_id.is_none() && !has_ineligible_block {
                    if let Some(tier_id) = pick_onboard_tier(&profile, detected_plan.as_deref()) {
                        resolved_project_id = try_onboard_user(
                            client,
                            &initial_base,
                            &current.access_token,
                            &ide_version,
                            &load_ua,
                            &tier_id,
                            initial_proj.as_deref(),
                        )
                        .await;
                    }
                }
                if let Some(ref pid) = resolved_project_id {
                    current.project_id = Some(pid.clone());
                }
                load_profile = Some(profile);
            }
        } else {
            let err_text = resp.text().await.unwrap_or_default();
            load_error = Some(parse_google_api_error(
                status.as_u16(),
                &err_text,
                email_hint.as_deref(),
            ));
        }
        break;
    }

    let effective_project_id = resolved_project_id
        .or(initial_proj)
        .filter(|id| valid_cloud_code_project_id(Some(id)).is_some());
    let effective_gcp_tos = resolved_is_gcp_tos.unwrap_or(initial_gcp_tos);
    let effective_base = select_cloud_code_base_url(
        effective_project_id.as_deref(),
        effective_gcp_tos,
        url_override.as_deref(),
    );
    let quota_payload = effective_project_id
        .as_ref()
        .map(|id| serde_json::json!({ "project": id }))
        .unwrap_or_else(|| serde_json::json!({}));

    // Step 2: fetchAvailableModels（返回分模型剩余配额；遇到非明确封禁的 403 继续查 retrieveUserQuotaSummary）
    let mut combined = serde_json::json!({ "models": {} });
    let mut models_error: Option<GoogleApiError> = None;

    for attempt in 0..2 {
        let resp = match client
            .post(format!("{}/{}", effective_base, FETCH_AVAILABLE_MODELS_PATH))
            .bearer_auth(&current.access_token)
            .header(reqwest::header::USER_AGENT, &cloud_ua)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&quota_payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => {
                let msg = "无法连接 Google Cloud Code 配额接口，请检查网络".to_string();
                let net_err = GoogleApiError {
                    code: 0,
                    message: msg.clone(),
                    status_name: None,
                    reason: Some("NETWORK_ERROR".to_string()),
                    validation_url: None,
                    appeal_url: None,
                    help_url: None,
                };
                let health = classify_antigravity_health(
                    load_profile.as_ref(),
                    load_error.as_ref(),
                    Some(&net_err),
                    None,
                    false,
                    email_hint.as_deref(),
                );
                sanitize_detected_tier_for_health(
                    &health,
                    has_paid_tier,
                    &mut detected_status,
                    &mut detected_tier_id,
                    &mut detected_tier_name,
                );
                return CloudCodeProbeOutcome {
                    usage: Err(msg),
                    detected_status,
                    detected_tier_id,
                    detected_tier_name,
                    detected_credits,
                    health,
                    preflight_status: None,
                    checked_at: checked_at.to_string(),
                };
            }
        };

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            && attempt == 0
            && current.refresh_token.is_some()
        {
            *did_refresh = true;
            match refresh_oauth_tokens(client, "gemini", p, current).await {
                Ok(updated) => {
                    history.replace(current, updated);
                    continue;
                }
                Err(e) => {
                    let health = classify_refresh_error_health(&e);
                    sanitize_detected_tier_for_health(
                        &health,
                        has_paid_tier,
                        &mut detected_status,
                        &mut detected_tier_id,
                        &mut detected_tier_name,
                    );
                    return CloudCodeProbeOutcome {
                        usage: Err(e.clone()),
                        detected_status,
                        detected_tier_id,
                        detected_tier_name,
                        detected_credits,
                        health,
                        preflight_status: None,
                        checked_at: checked_at.to_string(),
                    };
                }
            }
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            let err_text = resp.text().await.unwrap_or_default();
            let parsed = parse_google_api_error(status.as_u16(), &err_text, email_hint.as_deref());
            if is_explicit_quota_denial(&parsed) {
                let err_msg = format_google_api_error_message(&parsed);
                let health = classify_antigravity_health(
                    load_profile.as_ref(),
                    load_error.as_ref(),
                    Some(&parsed),
                    None,
                    false,
                    email_hint.as_deref(),
                );
                sanitize_detected_tier_for_health(
                    &health,
                    has_paid_tier,
                    &mut detected_status,
                    &mut detected_tier_id,
                    &mut detected_tier_name,
                );
                return CloudCodeProbeOutcome {
                    usage: Err(err_msg),
                    detected_status,
                    detected_tier_id,
                    detected_tier_name,
                    detected_credits,
                    health,
                    preflight_status: None,
                    checked_at: checked_at.to_string(),
                };
            }
            models_error = Some(parsed);
            break;
        }
        if status.is_success() {
            let body_text = resp.text().await.unwrap_or_default();
            match serde_json::from_str::<serde_json::Value>(&body_text) {
                Ok(val) if val.is_object() => {
                    combined = val;
                }
                _ => {
                    models_error = Some(GoogleApiError {
                        code: status.as_u16(),
                        message: "Google Cloud Code 配额接口返回了非 JSON 响应（可能被代理拦截或会话异常）".to_string(),
                        status_name: Some("INVALID_RESPONSE".to_string()),
                        reason: Some("INVALID_MODELS_RESPONSE".to_string()),
                        validation_url: None,
                        appeal_url: None,
                        help_url: None,
                    });
                }
            }
            break;
        }
        if (status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.as_u16() >= 500)
            && attempt == 0
        {
            tokio::time::sleep(Duration::from_millis(800)).await;
            continue;
        }
        let err_text = resp.text().await.unwrap_or_default();
        models_error = Some(parse_google_api_error(
            status.as_u16(),
            &err_text,
            email_hint.as_deref(),
        ));
        break;
    }

    // Step 3: retrieveUserQuotaSummary（获取 5 小时与周维度汇总配额桶；遇 401 且尚未刷过令牌时原地刷新一次）
    let mut summary_error: Option<GoogleApiError> = None;
    let mut explicit_summary_denial: Option<GoogleApiError> = None;
    for summary_attempt in 0..2 {
        let Ok(res) = client
            .post(format!(
                "{}/{}",
                effective_base, RETRIEVE_USER_QUOTA_SUMMARY_PATH
            ))
            .bearer_auth(&current.access_token)
            .header(reqwest::header::USER_AGENT, &cloud_ua)
            .header(reqwest::header::ACCEPT, "application/json")
            .json(&quota_payload)
            .send()
            .await
        else {
            break;
        };
        let status = res.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            && summary_attempt == 0
            && !*did_refresh
            && current
                .refresh_token
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        {
            *did_refresh = true;
            match refresh_oauth_tokens(client, "gemini", p, current).await {
                Ok(updated) => {
                    history.replace(current, updated);
                    continue;
                }
                Err(e) => {
                    let health = classify_refresh_error_health(&e);
                    sanitize_detected_tier_for_health(
                        &health,
                        has_paid_tier,
                        &mut detected_status,
                        &mut detected_tier_id,
                        &mut detected_tier_name,
                    );
                    return CloudCodeProbeOutcome {
                        usage: Err(e),
                        detected_status,
                        detected_tier_id,
                        detected_tier_name,
                        detected_credits,
                        health,
                        preflight_status: None,
                        checked_at: checked_at.to_string(),
                    };
                }
            }
        }
        if status.is_success() {
            if let Ok(summary_val) = res.json::<serde_json::Value>().await {
                if let Some(obj) = combined.as_object_mut() {
                    obj.insert("quota_summary".to_string(), summary_val);
                }
            }
        } else {
            let err_text = res.text().await.unwrap_or_default();
            let parsed = parse_google_api_error(status.as_u16(), &err_text, email_hint.as_deref());
            let explicitly_denied = if models_error.is_some() {
                is_explicit_quota_denial(&parsed)
            } else {
                is_verify_error(&parsed) || is_ban_error(&parsed)
            };
            if explicitly_denied {
                explicit_summary_denial = Some(parsed.clone());
            }
            // 仅当主配额接口已失败，或汇总接口返回 401/明确拒绝（需验证/封禁）时才纳入健康错误；
            // 避免免费号在 fetchAvailableModels 正常但 retrieveUserQuotaSummary 返回 403 SUBSCRIPTION_REQUIRED 时被误判为 ineligible。
            if models_error.is_some() || parsed.code == 401 || explicitly_denied {
                summary_error = Some(parsed);
            }
        }
        break;
    }

    if let Some(err) = explicit_summary_denial {
        let err_msg = format_google_api_error_message(&err);
        let health = classify_antigravity_health(
            load_profile.as_ref(),
            load_error.as_ref(),
            models_error.as_ref(),
            Some(&err),
            false,
            email_hint.as_deref(),
        );
        sanitize_detected_tier_for_health(
            &health,
            has_paid_tier,
            &mut detected_status,
            &mut detected_tier_id,
            &mut detected_tier_name,
        );
        return CloudCodeProbeOutcome {
            usage: Err(err_msg),
            detected_status,
            detected_tier_id,
            detected_tier_name,
            detected_credits,
            health,
            preflight_status: None,
            checked_at: checked_at.to_string(),
        };
    }

    if let Some(ac) = available_credits {
        if let Some(obj) = combined.as_object_mut() {
            obj.insert("availableCredits".to_string(), ac);
        }
    }

    let mut norm = normalize_usage("gemini", &combined, checked_at);
    if norm.plan.is_none() {
        norm.plan = detected_plan.or_else(|| current.plan.clone());
    }

    let has_usable_models = !norm.windows.is_empty();
    let mut health = classify_antigravity_health(
        load_profile.as_ref(),
        load_error.as_ref(),
        models_error.as_ref(),
        summary_error.as_ref(),
        has_usable_models,
        email_hint.as_deref(),
    );

    if !has_usable_models {
        let client_mismatch = current.oauth_client_id.as_deref() != Some(p.client_id.as_str());
        if client_mismatch || unsupported_client_seen {
            let msg = "当前授权令牌来自旧版 OAuth 客户端或权限不足，请先点击「断开」再重新「OAuth 授权」以使用新版 Gemini 额度刷新。".to_string();
            let adjusted_health = if health.status == "normal"
                || health.reason_code.as_deref() == Some("EMPTY_MODELS_RESPONSE")
            {
                AntigravityHealth {
                    status: if client_mismatch {
                        "token_revoked".to_string()
                    } else {
                        "ineligible".to_string()
                    },
                    reason_code: Some(if unsupported_client_seen {
                        "UNSUPPORTED_CLIENT".to_string()
                    } else {
                        "OAUTH_CLIENT_MISMATCH".to_string()
                    }),
                    message: Some(msg.clone()),
                    action_url: None,
                }
            } else {
                health
            };
            sanitize_detected_tier_for_health(
                &adjusted_health,
                has_paid_tier,
                &mut detected_status,
                &mut detected_tier_id,
                &mut detected_tier_name,
            );
            return CloudCodeProbeOutcome {
                usage: Err(msg),
                detected_status,
                detected_tier_id,
                detected_tier_name,
                detected_credits,
                health: adjusted_health,
                preflight_status: None,
                checked_at: checked_at.to_string(),
            };
        }
        if let Some(err) = models_error.or(load_error) {
            sanitize_detected_tier_for_health(
                &health,
                has_paid_tier,
                &mut detected_status,
                &mut detected_tier_id,
                &mut detected_tier_name,
            );
            return CloudCodeProbeOutcome {
                usage: Err(format_google_api_error_message(&err)),
                detected_status,
                detected_tier_id,
                detected_tier_name,
                detected_credits,
                health,
                preflight_status: None,
                checked_at: checked_at.to_string(),
            };
        }
    }

    let mut preflight_status: Option<String> = None;
    let empty_models_needs_preflight =
        !has_usable_models && health.reason_code.as_deref() == Some("EMPTY_MODELS_RESPONSE");
    if run_preflight && (health.status == "normal" || empty_models_needs_preflight) {
        let available_models: Vec<String> = combined
            .get("models")
            .and_then(|v| v.as_object())
            .map(|obj| obj.keys().cloned().collect())
            .unwrap_or_default();
        let mut pf = run_antigravity_inference_preflight(
            client,
            &current.access_token,
            &effective_base,
            effective_project_id.as_deref(),
            email_hint.as_deref(),
            &available_models,
        )
        .await;
        let mut preflight_refresh_failed_health: Option<AntigravityHealth> = None;
        if pf.status == "auth_expired"
            && current
                .refresh_token
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
        {
            *did_refresh = true;
            match refresh_oauth_tokens(client, "gemini", p, current).await {
                Ok(updated) => {
                    history.replace(current, updated);
                    pf = run_antigravity_inference_preflight(
                        client,
                        &current.access_token,
                        &effective_base,
                        effective_project_id.as_deref(),
                        email_hint.as_deref(),
                        &available_models,
                    )
                    .await;
                }
                Err(e) => {
                    preflight_refresh_failed_health = Some(classify_refresh_error_health(&e));
                }
            }
        }
        preflight_status = Some(pf.status.clone());
        if let Some(refresh_health) = preflight_refresh_failed_health {
            health = refresh_health;
        } else {
            match pf.status.as_str() {
                "passed" | "subscription_required" => {
                    if empty_models_needs_preflight && pf.status == "passed" {
                        health = AntigravityHealth {
                            status: "normal".to_string(),
                            reason_code: None,
                            message: None,
                            action_url: None,
                        };
                    }
                }
                "rate_limited" => {
                    if health.message.is_none() {
                        health.message = pf.message;
                    }
                }
                "banned" => {
                    health = AntigravityHealth {
                        status: "banned".to_string(),
                        reason_code: pf.reason_code,
                        message: pf.message,
                        action_url: pf.action_url,
                    };
                }
                "age_verify" | "verify_required" => {
                    health = AntigravityHealth {
                        status: "verify_required".to_string(),
                        reason_code: pf.reason_code,
                        message: pf.message,
                        action_url: pf.action_url,
                    };
                }
                "auth_expired" => {
                    health = AntigravityHealth {
                        status: "token_revoked".to_string(),
                        reason_code: pf.reason_code.or_else(|| Some("UNAUTHORIZED".to_string())),
                        message: pf.message,
                        action_url: None,
                    };
                }
                "region_blocked" => {
                    health = AntigravityHealth {
                        status: "region_blocked".to_string(),
                        reason_code: pf
                            .reason_code
                            .or_else(|| Some("UNSUPPORTED_LOCATION".to_string())),
                        message: pf.message,
                        action_url: None,
                    };
                }
                "ineligible" => {
                    health = AntigravityHealth {
                        status: "ineligible".to_string(),
                        reason_code: pf.reason_code.or_else(|| Some("INELIGIBLE".to_string())),
                        message: pf.message,
                        action_url: None,
                    };
                }
                _ => {
                    health = AntigravityHealth {
                        status: "error".to_string(),
                        reason_code: pf.reason_code.or_else(|| Some("PREFLIGHT_FAILED".to_string())),
                        message: pf
                            .message
                            .or_else(|| Some("1-Token 推理验封未通过，请稍后重试或检查详情".to_string())),
                        action_url: pf.action_url,
                    };
                }
            }
        }
    }

    sanitize_detected_tier_for_health(
        &health,
        has_paid_tier,
        &mut detected_status,
        &mut detected_tier_id,
        &mut detected_tier_name,
    );

    CloudCodeProbeOutcome {
        usage: Ok(norm),
        detected_status,
        detected_tier_id,
        detected_tier_name,
        detected_credits,
        health,
        preflight_status,
        checked_at: checked_at.to_string(),
    }
}

async fn fetch_gemini_cloud_code_usage(
    client: &reqwest::Client,
    p: &AiOAuthProvider,
    current: &mut StoredOAuthTokens,
    history: &mut TokenHistory,
    checked_at: &str,
) -> Result<NormalizedUsage, String> {
    let mut did_refresh = false;
    probe_gemini_cloud_code_inner(client, p, current, history, checked_at, false, &mut did_refresh)
        .await
        .usage
}

/// 公开的 Gemini / Antigravity 完整探针（支持强刷 Token 与可选 1-Token 推理验封预检）
pub async fn fetch_gemini_cloud_code_with_options(
    tokens: StoredOAuthTokens,
    gemini_override: Option<&GeminiOAuthOverride>,
    force_refresh: bool,
    run_preflight: bool,
) -> (StoredOAuthTokens, CloudCodeProbeOutcome) {
    let mut history = TokenHistory::default();
    let (updated, mut outcome) = run_gemini_cloud_code_probe(
        tokens,
        &mut history,
        gemini_override,
        force_refresh,
        run_preflight,
    )
    .await;
    let redact = |text: String| redact_request_tokens(&text, &updated, &history);
    outcome.usage = outcome.usage.map_err(redact);
    outcome.health.reason_code = outcome.health.reason_code.map(redact);
    outcome.health.message = outcome.health.message.map(redact);
    outcome.health.action_url = outcome.health.action_url.map(redact);
    (updated, outcome)
}

async fn run_gemini_cloud_code_probe(
    tokens: StoredOAuthTokens,
    history: &mut TokenHistory,
    gemini_override: Option<&GeminiOAuthOverride>,
    force_refresh: bool,
    run_preflight: bool,
) -> (StoredOAuthTokens, CloudCodeProbeOutcome) {
    let checked_at = Utc::now().to_rfc3339();
    let p = match get_provider_with_override("gemini", gemini_override) {
        Ok(p) => p,
        Err(e) => {
            return (
                tokens,
                CloudCodeProbeOutcome {
                    usage: Err(e.clone()),
                    detected_status: None,
                    detected_tier_id: None,
                    detected_tier_name: None,
                    detected_credits: None,
                    health: AntigravityHealth {
                        status: "error".to_string(),
                        reason_code: Some("OAUTH_NOT_CONFIGURED".to_string()),
                        message: Some(e),
                        action_url: None,
                    },
                    preflight_status: None,
                    checked_at,
                },
            );
        }
    };
    let client = match reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            let msg = e.to_string();
            return (
                tokens,
                CloudCodeProbeOutcome {
                    usage: Err(msg.clone()),
                    detected_status: None,
                    detected_tier_id: None,
                    detected_tier_name: None,
                    detected_credits: None,
                    health: AntigravityHealth {
                        status: "error".to_string(),
                        reason_code: Some("HTTP_CLIENT_ERROR".to_string()),
                        message: Some(msg),
                        action_url: None,
                    },
                    preflight_status: None,
                    checked_at,
                },
            );
        }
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
        match refresh_oauth_tokens(&client, "gemini", &p, &current).await {
            Ok(updated) => {
                history.replace(&mut current, updated);
            }
            Err(e) => {
                return (
                    current,
                    CloudCodeProbeOutcome {
                        usage: Err(e.clone()),
                        detected_status: None,
                        detected_tier_id: None,
                        detected_tier_name: None,
                        detected_credits: None,
                        health: classify_refresh_error_health(&e),
                        preflight_status: None,
                        checked_at,
                    },
                );
            }
        }
    }

    let mut outcome = probe_gemini_cloud_code_inner(
        &client,
        &p,
        &mut current,
        history,
        &checked_at,
        run_preflight,
        &mut did_refresh,
    )
    .await;

    // 防止用户刚完成网页验证/解封后，1 小时内未过期的旧 access_token 仍命中服务端缓存的 403/封禁态；
    // 若探测前及探针内层均未刷过令牌且存在 refresh_token，自动拿最新令牌复核一次。
    if !did_refresh
        && has_refresh_token
        && matches!(
            outcome.health.status.as_str(),
            "verify_required" | "banned" | "ineligible" | "token_revoked"
        )
    {
        did_refresh = true;
        match refresh_oauth_tokens(&client, "gemini", &p, &current).await {
            Ok(updated) => {
                history.replace(&mut current, updated);
                outcome = probe_gemini_cloud_code_inner(
                    &client,
                    &p,
                    &mut current,
                    history,
                    &checked_at,
                    run_preflight,
                    &mut did_refresh,
                )
                .await;
            }
            Err(e) => {
                let refresh_health = classify_refresh_error_health(&e);
                if refresh_health.status == "token_revoked" {
                    outcome = CloudCodeProbeOutcome {
                        usage: Err(e),
                        detected_status: None,
                        detected_tier_id: None,
                        detected_tier_name: None,
                        detected_credits: None,
                        health: refresh_health,
                        preflight_status: None,
                        checked_at,
                    };
                }
            }
        }
    }

    (current, outcome)
}

/// 公开的 Gemini / Antigravity 完整探针（同时返回用量、四档权益与反重力 7 态健康结果，默认开启 1-Token 验封）
pub async fn fetch_gemini_cloud_code_with_outcome(
    tokens: StoredOAuthTokens,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> (StoredOAuthTokens, CloudCodeProbeOutcome) {
    fetch_gemini_cloud_code_with_options(tokens, gemini_override, false, true).await
}

pub(crate) async fn refresh_oauth_tokens(
    client: &reqwest::Client,
    provider_id: &str,
    p: &AiOAuthProvider,
    current: &StoredOAuthTokens,
) -> Result<StoredOAuthTokens, String> {
    let refresh_token = current
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "登录已过期，请重新授权".to_string())?;
    let mut last_err = String::new();
    let mut refreshed: Option<serde_json::Value> = None;
    for attempt in 0..2 {
        match exchange_token(
            client,
            provider_id,
            p,
            vec![
                ("grant_type", "refresh_token".to_string()),
                ("client_id", p.client_id.to_string()),
                ("refresh_token", refresh_token.to_string()),
            ],
        )
        .await
        {
            Ok(val) => {
                refreshed = Some(val);
                break;
            }
            Err(err) => {
                if attempt == 0 && err.error_code.as_deref() == Some("invalid_grant") {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                last_err = err.message;
                break;
            }
        }
    }
    let new_tokens = refreshed.ok_or(last_err)?;

    let (aid, email, plan) = extract_identity(provider_id, &new_tokens);
    if !aid.is_empty() && aid != current.account_id {
        return Err("服务商返回了其他账号的令牌，请重新授权当前账号".to_string());
    }
    let expires_in = new_tokens
        .get("expires_in")
        .and_then(|v| v.as_i64())
        .unwrap_or(3600)
        .max(60);

    Ok(StoredOAuthTokens {
        access_token: new_tokens["access_token"].as_str().unwrap_or("").to_string(),
        refresh_token: new_tokens
            .get("refresh_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .or_else(|| current.refresh_token.clone()),
        id_token: new_tokens
            .get("id_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .or_else(|| current.id_token.clone()),
        token_expires_at: token_expires_at(expires_in),
        account_id: current.account_id.clone(),
        email: email.or_else(|| current.email.clone()),
        plan: plan.or_else(|| current.plan.clone()),
        oauth_client_id: Some(p.client_id.clone()),
        project_id: current.project_id.clone(),
        is_gcp_tos: current.is_gcp_tos,
    })
}

/// 刷新并返回新令牌（如有轮换）与归一化额度；调用方负责在请求前/后短锁持久化
pub async fn fetch_provider_usage(
    provider_id: &str,
    tokens: StoredOAuthTokens,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> (StoredOAuthTokens, Result<NormalizedUsage, String>) {
    let mut history = TokenHistory::default();
    let (updated, usage_res) =
        run_provider_usage(provider_id, tokens, &mut history, gemini_override).await;
    let usage_res = usage_res.map_err(|text| redact_request_tokens(&text, &updated, &history));
    (updated, usage_res)
}

async fn run_provider_usage(
    provider_id: &str,
    tokens: StoredOAuthTokens,
    history: &mut TokenHistory,
    gemini_override: Option<&GeminiOAuthOverride>,
) -> (StoredOAuthTokens, Result<NormalizedUsage, String>) {
    let p = match get_provider_with_override(provider_id, gemini_override) {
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
    let needs_refresh = DateTime::parse_from_rfc3339(&current.token_expires_at)
        .map(|dt| dt.with_timezone(&Utc) < Utc::now() + chrono::Duration::seconds(60))
        .unwrap_or(true);

    if needs_refresh && current.refresh_token.is_some() {
        match refresh_oauth_tokens(&client, provider_id, &p, &current).await {
            Ok(updated) => history.replace(&mut current, updated),
            Err(e) => return (current, Err(e)),
        }
    }

    let checked_at = Utc::now().to_rfc3339();
    let res = if provider_id == "gemini" {
        fetch_gemini_cloud_code_usage(&client, &p, &mut current, history, &checked_at).await
    } else if provider_id == "grok" && p.monthly_usage_url.is_some() {
        let mut all_windows: Vec<QuotaWindow> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        for url in [p.usage_url, p.monthly_usage_url.unwrap()] {
            let r = match send_usage_request(
                &client,
                provider_id,
                &current,
                url,
                reqwest::Method::GET,
                None,
            )
            .await
            {
                Ok(v) => Ok(v),
                Err((401, _)) if current.refresh_token.is_some() => {
                    match refresh_oauth_tokens(&client, provider_id, &p, &current).await {
                        Ok(updated) => {
                            history.replace(&mut current, updated);
                            send_usage_request(
                                &client,
                                provider_id,
                                &current,
                                url,
                                reqwest::Method::GET,
                                None,
                            )
                            .await
                            .map_err(|(_, m)| m)
                        }
                        Err(e) => Err(e),
                    }
                }
                Err((_, m)) => Err(m),
            };
            match r {
                Ok(val) => {
                    let norm = normalize_usage("grok", &val, &checked_at);
                    all_windows.extend(norm.windows);
                }
                Err(e) => errors.push(e),
            }
        }
        if all_windows.is_empty() && !errors.is_empty() {
            Err(errors.remove(0))
        } else {
            let mut norm = normalize_usage("grok", &serde_json::json!({}), &checked_at);
            norm.windows = all_windows.into_iter().take(64).collect();
            norm.status = if norm.windows.is_empty() {
                "unavailable".to_string()
            } else {
                "available".to_string()
            };
            norm.unavailable_reason = None;
            Ok(norm)
        }
    } else {
        let r = match send_usage_request(
            &client,
            provider_id,
            &current,
            p.usage_url,
            reqwest::Method::GET,
            None,
        )
        .await
        {
            Ok(v) => Ok(v),
            Err((401, _)) if current.refresh_token.is_some() => {
                match refresh_oauth_tokens(&client, provider_id, &p, &current).await {
                    Ok(updated) => {
                        history.replace(&mut current, updated);
                        send_usage_request(
                            &client,
                            provider_id,
                            &current,
                            p.usage_url,
                            reqwest::Method::GET,
                            None,
                        )
                        .await
                        .map_err(|(_, m)| m)
                    }
                    Err(e) => Err(e),
                }
            }
            Err((_, m)) => Err(m),
        };
        r.map(|val| {
            let norm = normalize_usage(provider_id, &val, &checked_at);
            if let Some(ref p) = norm.plan {
                current.plan = Some(p.clone());
            }
            norm
        })
    };

    (current, res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_usage_all_4_providers() {
        let checked = "2026-11-24T10:00:00Z";

        let openai = normalize_usage(
            "openai",
            &serde_json::json!({
                "plan_type": "plus",
                "rate_limit": {
                    "primary_window": { "used_percent": 25.0, "reset_after_seconds": 3600, "limit_window_seconds": 18000 }
                },
                "credits": { "balance": "12.5", "unlimited": false }
            }),
            checked,
        );
        assert_eq!(openai.status, "available");
        assert_eq!(openai.plan.as_deref(), Some("plus"));
        assert_eq!(openai.windows.len(), 2);
        assert_eq!(openai.windows[0].used_percent, Some(25.0));

        let claude = normalize_usage(
            "claude",
            &serde_json::json!({
                "five_hour": { "utilization": 42.5, "resets_at": "2026-11-24T15:00:00Z" },
                "seven_day": { "utilization": 10.0, "resets_at": "2026-12-01T00:00:00Z" }
            }),
            checked,
        );
        assert_eq!(claude.windows.len(), 2);
        assert_eq!(claude.windows[0].window_seconds, Some(18000));

        let grok = normalize_usage(
            "grok",
            &serde_json::json!({
                "config": {
                    "creditUsagePercent": 30.0,
                    "used": 500,
                    "monthlyLimit": 2000,
                    "prepaidBalance": 8.0
                }
            }),
            checked,
        );
        assert_eq!(grok.windows.len(), 3);
        assert_eq!(grok.windows[1].used, Some(5.0));
        assert_eq!(grok.windows[1].limit, Some(20.0));

        let gemini = normalize_usage(
            "gemini",
            &serde_json::json!({
                "buckets": [
                    { "modelId": "gemini-2.5-pro", "tokenType": "REQUESTS", "remainingFraction": 0.85, "resetTime": "2026-11-25T00:00:00Z" }
                ]
            }),
            checked,
        );
        assert_eq!(gemini.windows.len(), 1);
        assert_eq!(gemini.windows[0].used_percent, Some(15.0));
    }

    #[test]
    fn test_parse_antigravity_quota() {
        let out = "Claude\tFive Hour Limit Remaining\t80%\t2026-11-24T15:00:00Z\nGemini Pro\tWeekly Limit Remaining\t95.5%\t2026-11-30T00:00:00Z\nBad\tOther\t50%\t";
        let windows = parse_antigravity_quota(out);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, Some(20.0));
        assert_eq!(windows[1].used_percent, Some(4.5));
    }

    #[test]
    fn test_parse_oauth_callback_input() {
        let (c, s) = parse_oauth_callback_input(
            "http://localhost:1455/auth/callback?code=abc123&state=st1",
            "http://localhost:1455/auth/callback",
            "st1",
        )
        .unwrap();
        assert_eq!(c, "abc123");
        assert_eq!(s, "st1");

        let (c2, s2) = parse_oauth_callback_input("xyz#st2", "https://claude/cb", "st2").unwrap();
        assert_eq!(c2, "xyz");
        assert_eq!(s2, "st2");

        assert!(parse_oauth_callback_input(
            "http://evil.com/auth/callback?code=a&state=st1",
            "http://localhost:1455/auth/callback",
            "st1"
        )
        .is_err());

        // 支持解析 Google Cloud Desktop OAuth JSON 与本地配置覆盖
        let (gid, gsec) = parse_gemini_oauth_json(
            r#"{"installed":{"client_id":"demo-client-id.apps.googleusercontent.com","client_secret":"demo-secret"}}"#,
        )
        .unwrap();
        assert_eq!(gid, "demo-client-id.apps.googleusercontent.com");
        assert_eq!(gsec.as_deref(), Some("demo-secret"));

        let ov = GeminiOAuthOverride {
            client_id: gid,
            client_secret: gsec,
        };
        let gp = get_provider_with_override("gemini", Some(&ov)).unwrap();
        assert_eq!(gp.client_id, "demo-client-id.apps.googleusercontent.com");
        assert_eq!(gp.client_secret.as_deref(), Some("demo-secret"));

        let tmp = tempfile::tempdir().unwrap();
        let conn = crate::database::init_database_at_for_test(
            &tmp.path().join("data.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();
        let saved = save_gemini_oauth_config(
            &conn,
            &GeminiOAuthConfigInput {
                client_id: Some("demo-local-client.apps.googleusercontent.com".to_string()),
                client_secret: Some("test-local-sec".to_string()),
                raw_json: None,
                clear: None,
            },
        )
        .unwrap();
        assert!(saved.configured);
        assert_eq!(saved.source, "本地设置");
        assert!(saved.has_client_secret);

        let cleared = save_gemini_oauth_config(
            &conn,
            &GeminiOAuthConfigInput {
                client_id: None,
                client_secret: None,
                raw_json: None,
                clear: Some(true),
            },
        )
        .unwrap();
        assert!(load_gemini_oauth_override(&conn).is_none());
        let _ = cleared;
    }

    #[test]
    fn test_gemini_cloud_code_routing_ua_and_summary_merge() {
        assert_eq!(
            select_cloud_code_base_url(None, false, None),
            CLOUD_CODE_DAILY_BASE_URL
        );
        assert_eq!(
            select_cloud_code_base_url(Some("aicode-consumers"), true, None),
            CLOUD_CODE_DAILY_BASE_URL
        );
        assert_eq!(
            select_cloud_code_base_url(Some("my-enterprise-proj"), true, None),
            CLOUD_CODE_PROD_BASE_URL
        );
        assert_eq!(
            select_cloud_code_base_url(None, false, Some("https://custom.example/")),
            "https://custom.example"
        );

        assert_eq!(resolve_cloud_code_ide_version(Some("2.10.0")), DEFAULT_CLOUD_CODE_IDE_VERSION);
        assert_eq!(resolve_cloud_code_ide_version(Some("2.28.1")), "2.28.1");
        let cloud_ua = build_cloud_code_user_agent("2.25.0");
        assert!(cloud_ua.contains("aidev_client"));
        assert!(cloud_ua.contains("cl=1003475615"));
        let load_ua = build_load_code_assist_user_agent("2.25.0");
        assert!(load_ua.contains("google-api-nodejs-client/10.3.0"));

        // 验证 retrieveUserQuotaSummary + fetchAvailableModels + availableCredits 合并
        let combined = serde_json::json!({
            "models": {
                "gemini-2.5-pro": {
                    "displayName": "Gemini 2.5 Pro",
                    "quotaInfo": { "remainingFraction": 0.8, "resetTime": "2026-11-25T00:00:00Z" }
                },
                "claude-sonnet-4-5": {
                    "displayName": "Claude Sonnet 4.5",
                    "quotaInfo": { "remainingFraction": 0.65 }
                },
                "unrelated-model": {
                    "quotaInfo": { "remainingFraction": 0.5 }
                }
            },
            "quota_summary": {
                "groups": [{
                    "buckets": [
                        { "bucketId": "gemini-5h", "remainingFraction": 0.9, "resetTime": "2026-11-24T23:00:00Z" },
                        { "bucketId": "gemini-weekly", "remainingFraction": 0.75 },
                        { "bucketId": "3p-5h", "remainingFraction": 0.5 },
                        { "bucketId": "gemini-argon-wtu-weekly", "remainingFraction": 0.92 }
                    ]
                }]
            },
            "availableCredits": [
                { "creditType": "AI", "creditAmount": "25" }
            ]
        });
        let norm = normalize_usage("gemini", &combined, "2026-11-24T21:00:00Z");
        assert_eq!(norm.status, "available");
        assert_eq!(norm.windows[0].label, "Gemini 5小时额度");
        assert_eq!(norm.windows[0].used_percent, Some(10.0));
        assert_eq!(norm.windows[0].window_seconds, Some(18000));
        assert_eq!(norm.windows[1].label, "Gemini 周额度");
        assert_eq!(norm.windows[1].used_percent, Some(25.0));
        assert_eq!(norm.windows[1].window_seconds, Some(604800));
        assert_eq!(norm.windows[2].label, "Claude 5小时额度");
        assert_eq!(norm.windows[3].label, "Gemini 4 Argon 周额度");
        assert!(norm.windows.iter().any(|w| w.label == "Gemini 2.5 Pro" && w.used_percent == Some(20.0)));
        assert!(norm.windows.iter().any(|w| w.label == "Claude Sonnet 4.5" && w.used_percent == Some(35.0)));
        assert!(!norm.windows.iter().any(|w| w.label == "unrelated-model"));
        assert!(norm.windows.iter().any(|w| w.label == "credits/AI" && w.remaining == Some(25.0)));

        // 验证 Google 验证链接邮箱注入与安全域名白名单
        let formatted = format_google_validation_url(
            "https://accounts.google.com/signin/continue?authuser=0&continue=https%3A%2F%2Fdevelopers.google.com",
            "user@gmail.com",
        );
        assert!(formatted.contains("authuser=user%40gmail.com"));
        assert!(formatted.contains("login_hint=user%40gmail.com"));
        assert_eq!(
            format_google_validation_url("https://evil-google.com/verify", "user@gmail.com"),
            "https://evil-google.com/verify"
        );

        let err = parse_google_api_error(
            403,
            r#"{"error":{"message":"Verify your account","details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/verify?authuser"}} ]}}"#,
            Some("user@gmail.com"),
        );
        assert!(is_explicit_quota_denial(&err));
        assert!(err
            .validation_url
            .as_deref()
            .unwrap_or("")
            .contains("authuser=user%40gmail.com"));
    }

    #[test]
    fn test_map_cloud_code_tier_all_four_levels_and_desync() {
        // paidTier 优先于脱同步的 currentTier=free-tier
        let paid_pro = serde_json::json!({ "id": "g1-pro-tier", "name": "Google AI Pro" });
        let cur_free = serde_json::json!({ "id": "free-tier", "name": "Free" });
        assert_eq!(
            map_cloud_code_tier_to_account_status(Some(&paid_pro), Some(&cur_free), None),
            Some("pro")
        );

        // Ultra Lite 必须优先于 Ultra 命中
        let paid_ul = serde_json::json!({ "id": "g1-ultra-lite-tier", "name": "Google AI Ultra Lite" });
        assert_eq!(
            map_cloud_code_tier_to_account_status(Some(&paid_ul), None, None),
            Some("ultra_lite")
        );
        let paid_5x = serde_json::json!({ "id": "g1-ultra-5x-tier", "name": "Google AI Ultra 5x" });
        assert_eq!(
            map_cloud_code_tier_to_account_status(Some(&paid_5x), None, None),
            Some("ultra_lite")
        );

        // Ultra
        let paid_ultra = serde_json::json!({ "id": "g1-ultra-tier", "name": "Google AI Ultra" });
        assert_eq!(
            map_cloud_code_tier_to_account_status(Some(&paid_ultra), None, Some(25000.0)),
            Some("ultra")
        );

        // 普通 / 免费
        assert_eq!(
            map_cloud_code_tier_to_account_status(None, Some(&cur_free), None),
            Some("inactive")
        );

        // 空响应不误降级
        assert_eq!(map_cloud_code_tier_to_account_status(None, None, None), None);
    }

    #[test]
    fn test_classify_antigravity_health_all_states() {
        // 1. 正常
        let ok = classify_antigravity_health(
            Some(&serde_json::json!({ "paidTier": { "id": "g1-pro-tier" } })),
            None,
            None,
            None,
            true,
            Some("u@gmail.com"),
        );
        assert_eq!(ok.status, "normal");

        // 2. 需验证（可解封）
        let verify_err = parse_google_api_error(
            403,
            r#"{"error":{"message":"Verify your account","details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/verify"}}]}}"#,
            Some("u@gmail.com"),
        );
        let verify = classify_antigravity_health(None, None, Some(&verify_err), None, false, Some("u@gmail.com"));
        assert_eq!(verify.status, "verify_required");
        assert!(verify.action_url.as_deref().unwrap_or("").contains("authuser=u%40gmail.com"));

        // 3. 违反条款封禁 + 申诉链接
        let ban_err = parse_google_api_error(
            403,
            r#"{"error":{"status":"PERMISSION_DENIED","message":"This service has been disabled in this account for violation of Terms of Service","details":[{"reason":"TOS_VIOLATION","metadata":{"appeal_url":"https://support.google.com/accounts/contact/disabled2"}}]}}"#,
            Some("u@gmail.com"),
        );
        let banned = classify_antigravity_health(None, None, Some(&ban_err), None, false, Some("u@gmail.com"));
        assert_eq!(banned.status, "banned");
        assert_eq!(banned.reason_code.as_deref(), Some("TOS_VIOLATION"));
        assert!(banned.action_url.as_deref().unwrap_or("").contains("support.google.com"));

        // 4. 地区受限（非封禁）
        let region = classify_antigravity_health(
            Some(&serde_json::json!({
                "ineligibleTiers": [{ "reasonCode": "UNSUPPORTED_LOCATION", "reasonMessage": "Region unsupported" }]
            })),
            None,
            None,
            None,
            false,
            Some("u@gmail.com"),
        );
        assert_eq!(region.status, "region_blocked");

        // 5. 401 授权失效
        let unauth_err = parse_google_api_error(401, r#"{"error":{"message":"Unauthorized"}}"#, None);
        let revoked = classify_antigravity_health(None, Some(&unauth_err), None, None, false, None);
        assert_eq!(revoked.status, "token_revoked");
    }

    #[test]
    fn test_verify_oauth_email_match_prevents_wrong_account() {
        assert!(verify_oauth_email_match("Alice@gmail.com", Some("alice@gmail.com")).is_ok());
        assert!(verify_oauth_email_match("alice@gmail.com", None).is_ok());
        let err = verify_oauth_email_match("alice@gmail.com", Some("bob@gmail.com")).unwrap_err();
        assert!(err.starts_with("OAUTH_EMAIL_MISMATCH:"));
    }

    #[test]
    fn test_help_url_not_misclassified_as_banned_and_network_error_not_normal() {
        // 带 support.google.com 帮助链接的地区受限错误绝不能误判为封禁 banned
        let geo_err = parse_google_api_error(
            403,
            r#"{"error":{"message":"Not available in your region","details":[{"reason":"UNSUPPORTED_LOCATION","metadata":{"help_url":"https://support.google.com/gemini/answer/13575153"}},{"links":[{"url":"https://support.google.com/gemini/answer/13575153"}]}]}}"#,
            Some("u@gmail.com"),
        );
        assert!(!is_ban_error(&geo_err));
        let geo_health = classify_antigravity_health(None, None, Some(&geo_err), None, false, Some("u@gmail.com"));
        assert_eq!(geo_health.status, "region_blocked");

        // loadCodeAssist 返回 200 但 fetchAvailableModels 网络失败 -> 必须是 error，绝不能误报 normal
        let net_err = GoogleApiError {
            code: 0,
            message: "无法连接 Google Cloud Code 配额接口，请检查网络".to_string(),
            status_name: None,
            reason: Some("NETWORK_ERROR".to_string()),
            validation_url: None,
            appeal_url: None,
            help_url: None,
        };
        let net_health = classify_antigravity_health(
            Some(&serde_json::json!({ "paidTier": { "id": "g1-pro-tier" } })),
            None,
            Some(&net_err),
            None,
            false,
            Some("u@gmail.com"),
        );
        assert_eq!(net_health.status, "error");
        assert_eq!(net_health.reason_code.as_deref(), Some("NETWORK_ERROR"));

        // 401 刷新失败区分临时网络波动与凭据吊销
        assert_eq!(
            classify_refresh_error_health("无法连接授权服务，请检查网络或重试").status,
            "error"
        );
        assert_eq!(
            classify_refresh_error_health("登录凭据已失效或被撤销（invalid_grant）").status,
            "token_revoked"
        );
    }

    #[test]
    fn test_summary_403_subscription_required_does_not_mark_normal_account_ineligible() {
        let summary_403 = parse_google_api_error(
            403,
            r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"Subscription required for summary","details":[{"reason":"SUBSCRIPTION_REQUIRED"}]}}"#,
            Some("free@gmail.com"),
        );

        // 主接口 fetchAvailableModels 已拿到可用模型时，汇总接口的非致命 403 SUBSCRIPTION_REQUIRED 不应误判为 ineligible
        let ok = classify_antigravity_health(
            Some(&serde_json::json!({ "currentTier": { "id": "free-tier" } })),
            None,
            None,
            Some(&summary_403),
            true,
            Some("free@gmail.com"),
        );
        assert_eq!(ok.status, "normal");

        // 若主接口未拿到可用模型，汇总接口的 SUBSCRIPTION_REQUIRED 仍应判定为 ineligible
        let denied = classify_antigravity_health(
            None,
            None,
            None,
            Some(&summary_403),
            false,
            Some("free@gmail.com"),
        );
        assert_eq!(denied.status, "ineligible");

        // 即使已有可用模型，若汇总接口明确返回 VALIDATION_REQUIRED，仍应识别为 verify_required
        let summary_verify = parse_google_api_error(
            403,
            r#"{"error":{"message":"Verify","details":[{"reason":"VALIDATION_REQUIRED","metadata":{"validation_url":"https://accounts.google.com/verify"}}]}}"#,
            Some("free@gmail.com"),
        );
        let verify = classify_antigravity_health(
            None,
            None,
            None,
            Some(&summary_verify),
            true,
            Some("free@gmail.com"),
        );
        assert_eq!(verify.status, "verify_required");
    }
}
