//! Antigravity 解封申诉纯协议双通路
//!
//! 100% 对齐 `xieyi/appeal_protocol.go`：
//! - 通路 A（官网 Wiz RPC）：引导 `https://antigravity.google.com/appeal` -> `x1XYxc` 查前置状态 -> `UA1Goc` 提交申诉
//! - 通路 B（Google Forms 直交）：`GET viewform?pli=1` -> 解析 `action` / hidden inputs / `FB_PUBLIC_LOAD_DATA_` -> `POST formResponse`
//! - 支持模式：`"both"`（默认）、`"appeal"`（alias: `"rpc"`, `"page"`）、`"form"`（alias: `"docs"`）

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, ORIGIN, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};

use super::client::{build_protocol_client, is_accounts_google_host, read_body_limited};
use super::cookies::GoogleCookieJar;
use super::wiz::WizSession;
use super::{ProtocolError, ProtocolRuntimeConfig};

pub const DEFAULT_APPEAL_PAGE_URL: &str = "https://antigravity.google.com/appeal";
pub const DEFAULT_APPEAL_BATCH_URL: &str =
    "https://antigravity.google.com/_/GoogleAntigravity/data/batchexecute";
pub const DEFAULT_APPEAL_FORM_URL: &str =
    "https://docs.google.com/forms/d/e/1FAIpQLScOJWibQ_-hYuVv63kJTgEqlgAaOwRLGFTbXm-QY1gz8U0CGA/viewform?pli=1";
pub const DEFAULT_APPEAL_FORM_ENTRY_FIELD: &str = "entry.172966166";
pub const DEFAULT_APPEAL_FORM_ENTRY_VALUE: &str = "Yes, I understand";

const FORM_VIEW_LIMIT_BYTES: usize = 5 * 1024 * 1024;
const FORM_SUBMIT_LIMIT_BYTES: usize = 4 * 1024 * 1024;

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(120);
/// 停止时提交请求已发出的，最多再等这么久取回执
const CANCEL_RECEIPT_GRACE: Duration = Duration::from_secs(3);

/// Antigravity 协议解封申诉结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AntigravityAppealResult {
    pub mode: String, // "both" | "appeal" | "form"
    pub ok: bool,
    pub needs_login: bool,
    pub appeal_page_ok: bool,
    pub appeal_page_outcome: String, // "approved" | "not_banned" | "submitted" | "family_restricted" | "failed" | ""
    pub appeal_page_message: String,
    pub form_ok: bool,
    pub form_already_submitted: bool,
    pub form_message: String,
    pub summary_outcome: String,
    pub checked_at: String,
    /// 有通路因停止/跳过而未跑完
    pub cancelled: bool,
    /// 有提交请求已发出，但没有拿到明确回执
    pub unconfirmed: bool,
}

impl AntigravityAppealResult {
    /// 是否有值得落库的结论；提交前就已停止且没有任何通路回执时为 false
    pub fn has_reportable_outcome(&self) -> bool {
        !self.cancelled || self.unconfirmed || !self.appeal_page_outcome.is_empty()
    }

    /// 落库与展示用的说明，包含各通路的实际结果
    pub fn db_message(&self) -> String {
        let summary = self.summary_outcome.trim();
        if !summary.is_empty() {
            summary.to_string()
        } else if self.ok {
            "解封申诉已提交".to_string()
        } else {
            "解封申诉未完全成功".to_string()
        }
    }
}

/// 将纯协议解封申诉的结构化结果统一映射为落库 `appeal_outcome` 枚举值：
/// - `result.ok == true`，或官网通路已受理（表单的问题只写进说明）：按 `appeal_page_outcome` 映射 `"approved"` / `"not_banned"` / `"submitted"`，其余统一 `"submitted"`
/// - 提交已发出但没有明确回执：`"unconfirmed"`
/// - 其余：仅 `"family_restricted"` 保留专属枚举，其余统一 `"failed"`
pub fn resolve_appeal_db_outcome_from_result(result: &AntigravityAppealResult) -> &'static str {
    if result.ok || result.appeal_page_ok || result.form_ok {
        match result.appeal_page_outcome.trim() {
            "approved" => "approved",
            "not_banned" => "not_banned",
            "submitted" => "submitted",
            _ => "submitted",
        }
    } else if result.unconfirmed {
        "unconfirmed"
    } else if result.appeal_page_outcome.trim() == "family_restricted" {
        "family_restricted"
    } else {
        "failed"
    }
}

/// 将纯协议解封申诉错误统一映射为落库 `appeal_outcome` 枚举值（登录态失效由 `account_cookies.status` 与 `appeal_message` 表达）
pub fn resolve_appeal_db_outcome_from_error(_err: &ProtocolError) -> &'static str {
    "failed"
}

fn normalize_appeal_mode(mode: &str) -> &'static str {
    match mode.trim().to_ascii_lowercase().as_str() {
        "appeal" | "rpc" | "page" => "appeal",
        "form" | "docs" => "form",
        _ => "both",
    }
}

fn is_login_protocol_err(err: &ProtocolError) -> bool {
    matches!(
        err,
        ProtocolError::Unauthenticated(_) | ProtocolError::ReauthRequired(_)
    )
}

/// 单条通路的停止信号与「提交请求是否已发出」标记
struct SubmitGate<'a> {
    is_cancelled: &'a (dyn Fn() -> bool + Sync),
    submitted: AtomicBool,
    unconfirmed: AtomicBool,
}

impl<'a> SubmitGate<'a> {
    fn new(is_cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self {
            is_cancelled,
            submitted: AtomicBool::new(false),
            unconfirmed: AtomicBool::new(false),
        }
    }

    /// 发出提交请求前必须调用。已停止时永不返回，由 `run_channel` 丢弃整条通路
    async fn begin_submit(&self) {
        if (self.is_cancelled)() {
            std::future::pending::<()>().await;
        }
        self.submitted.store(true, Ordering::SeqCst);
    }

    /// 提交已发出但无法判断对方是否受理
    fn mark_unconfirmed(&self) {
        self.unconfirmed.store(true, Ordering::SeqCst);
    }

    fn is_unconfirmed(&self) -> bool {
        self.unconfirmed.load(Ordering::SeqCst)
    }
}

enum ChannelOutcome<T> {
    Done(T),
    /// 停止时提交请求尚未发出
    NotSubmitted,
    /// 停止时提交请求已发出，宽限期内未等到回执
    Unconfirmed,
}

async fn run_channel<F: Future>(gate: &SubmitGate<'_>, channel: F) -> ChannelOutcome<F::Output> {
    if (gate.is_cancelled)() {
        return ChannelOutcome::NotSubmitted;
    }
    let mut channel = pin!(channel);
    let mut deadline: Option<Instant> = None;
    loop {
        if let Ok(output) = tokio::time::timeout(CANCEL_POLL_INTERVAL, channel.as_mut()).await {
            return ChannelOutcome::Done(output);
        }
        if !(gate.is_cancelled)() {
            continue;
        }
        if !gate.submitted.load(Ordering::SeqCst) {
            return ChannelOutcome::NotSubmitted;
        }
        if Instant::now() >= *deadline.get_or_insert_with(|| Instant::now() + CANCEL_RECEIPT_GRACE) {
            return ChannelOutcome::Unconfirmed;
        }
    }
}

/// 解析 Wiz 响应中的首个整数（例如 `"[1]"` / `"[3]"`）
fn parse_wiz_first_int(raw: &str) -> Option<i64> {
    let parsed: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let first = parsed.as_array()?.first()?;
    if let Some(i) = first.as_i64() {
        return Some(i);
    }
    first.as_f64().map(|f| f as i64)
}

/// 通路 A：执行官网申诉 Wiz RPC（`bootstrap /appeal` -> `x1XYxc` -> `UA1Goc`）
async fn submit_appeal_rpc(
    jar: Arc<GoogleCookieJar>,
    config: &ProtocolRuntimeConfig,
    gate: &SubmitGate<'_>,
) -> Result<(String, String), (String, String, ProtocolError)> {
    let mut session = WizSession::new(jar, config)
        .map_err(|e| ("failed".to_string(), e.to_string(), e))?;

    session
        .bootstrap_page(DEFAULT_APPEAL_PAGE_URL)
        .await
        .map_err(|e| ("failed".to_string(), e.to_string(), e))?;

    // Step 1: x1XYxc 查询申诉前置状态（失败静默忽略，继续提交 UA1Goc）
    let mut status_before = String::new();
    if let Ok(frames) = session
        .exec_wiz_batch(
            DEFAULT_APPEAL_BATCH_URL,
            "/appeal",
            "https://antigravity.google.com",
            DEFAULT_APPEAL_PAGE_URL,
            None,
            &[("x1XYxc", "[]")],
        )
        .await
    {
        if let Some(frame) = frames.get("x1XYxc") {
            status_before = frame.raw_inner.trim().to_string();
        }
    }

    if let Some(code) = parse_wiz_first_int(&status_before) {
        if code == 1 {
            return Ok((
                "not_banned".to_string(),
                "官网当前未封禁，无需申诉 (x1XYxc=[1])".to_string(),
            ));
        }
        if code == 3 {
            let msg = "家庭组管理员受限，需由母号登录申诉 (x1XYxc=[3])".to_string();
            return Err((
                "family_restricted".to_string(),
                msg.clone(),
                ProtocolError::Parse(msg),
            ));
        }
    }

    // Step 2: UA1Goc 提交解封申请
    gate.begin_submit().await;
    let submit_frames = session
        .exec_wiz_batch(
            DEFAULT_APPEAL_BATCH_URL,
            "/appeal",
            "https://antigravity.google.com",
            DEFAULT_APPEAL_PAGE_URL,
            None,
            &[("UA1Goc", "[1]")],
        )
        .await
        .map_err(|e| {
            let rejected = session
                .last_batch_status()
                .is_some_and(|code| (400..500).contains(&code));
            if !rejected && !e.is_login_error() {
                gate.mark_unconfirmed();
            }
            ("failed".to_string(), e.to_string(), e)
        })?;

    let Some(frame) = submit_frames.get("UA1Goc") else {
        gate.mark_unconfirmed();
        let msg = "官网申诉接口未返回 UA1Goc 响应帧".to_string();
        return Err(("failed".to_string(), msg.clone(), ProtocolError::Parse(msg)));
    };

    let submit_resp = frame.raw_inner.trim().to_string();
    let trimmed_err = frame.error_detail.trim();
    if !trimmed_err.is_empty() && submit_resp.is_empty() {
        let msg = "官网申诉接口返回错误".to_string();
        return Err(("failed".to_string(), msg.clone(), ProtocolError::Parse(msg)));
    }
    let code = serde_json::from_str::<serde_json::Value>(&submit_resp)
        .ok().and_then(|v| v.get(0)?.as_i64()).filter(|_| trimmed_err.is_empty());
    match code {
        Some(3) => Ok(("approved".into(), "官网申诉已批准".into())),
        Some(2) => Ok(("not_banned".into(), "官网反馈账号未封禁".into())),
        Some(1) => Ok(("submitted".into(), "官网申诉已提交审核中".into())),
        _ => {
            gate.mark_unconfirmed();
            let msg = "未取得明确回执".to_string();
            Err(("unconfirmed".into(), msg.clone(), ProtocolError::Parse(msg)))
        }
    }
}

/// 解码常见 HTML 实体
fn unescape_html_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let bytes = raw.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = raw[i..].find(';') {
                if semi_rel <= 12 {
                    let entity = &raw[i + 1..i + semi_rel];
                    let decoded: Option<char> = match entity {
                        "amp" => Some('&'),
                        "lt" => Some('<'),
                        "gt" => Some('>'),
                        "quot" => Some('"'),
                        "apos" => Some('\''),
                        "nbsp" => Some(' '),
                        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                            u32::from_str_radix(&entity[2..], 16)
                                .ok()
                                .and_then(char::from_u32)
                        }
                        _ if entity.starts_with('#') => {
                            entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                        }
                        _ => None,
                    };
                    if let Some(ch) = decoded {
                        out.push(ch);
                        i += semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 解析单个 HTML 开始标签内的所有属性键值对（键转小写，值做 HTML 实体解码）
fn parse_html_tag_attrs(tag: &str) -> BTreeMap<String, String> {
    let mut attrs = BTreeMap::new();
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    // 跳过 `<tagname`
    while i < len && bytes[i] != b'<' {
        i += 1;
    }
    if i < len && bytes[i] == b'<' {
        i += 1;
    }
    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len || bytes[i] == b'>' {
            break;
        }

        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = tag[name_start..i].trim().to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            if !name.is_empty() {
                attrs.insert(name, String::new());
            }
            continue;
        }
        i += 1; // 跳过 '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let val_raw = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < len && bytes[i] != quote {
                i += 1;
            }
            let slice = &tag[val_start..i];
            if i < len && bytes[i] == quote {
                i += 1;
            }
            slice
        } else {
            let val_start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'>'
                && !(bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'>'))
            {
                i += 1;
            }
            &tag[val_start..i]
        };

        if !name.is_empty() {
            attrs.insert(name, unescape_html_entities(val_raw));
        }
    }

    attrs
}

/// 扫描 HTML 中所有匹配标签名（如 `form` / `input`）的原始开始标签
fn scan_open_tags<'a>(html: &'a str, tag_name: &str) -> Vec<&'a str> {
    let lower = html.to_ascii_lowercase();
    let needle = format!("<{}", tag_name);
    let bytes = html.as_bytes();
    let mut tags = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = lower[cursor..].find(&needle) {
        let start = cursor + rel;
        let after_name = start + needle.len();
        let next_b = bytes.get(after_name).copied();
        if !matches!(
            next_b,
            Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b'>') | Some(b'/')
        ) {
            cursor = after_name;
            continue;
        }

        // 扫描到闭合 `>`，跳过属性值引号中的 `>`
        let mut i = after_name;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let b = bytes[i];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                tags.push(&html[start..=i]);
                i += 1;
                break;
            }
            i += 1;
        }
        cursor = i;
    }

    tags
}

/// 匹配 `"<key>"\s*:\s*"(<allowed chars>{min_len..=max_len})"`（用于补提 `token` / `tag`）
fn extract_json_string_field(
    html: &str,
    field: &str,
    min_len: usize,
    max_len: usize,
    allow_base64_chars: bool,
) -> Option<String> {
    let marker = format!("\"{}\"", field);
    let bytes = html.as_bytes();
    let mut cursor = 0usize;

    while let Some(rel) = html[cursor..].find(&marker) {
        let mut i = cursor + rel + marker.len();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            cursor = i;
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            cursor = i;
            continue;
        }
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != b'"' {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let candidate = &html[val_start..i];
        let valid_len = candidate.len() >= min_len && candidate.len() <= max_len;
        let valid_chars = candidate.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'.' | b'_' | b'-')
                || (allow_base64_chars && matches!(b, b'+' | b'/' | b'='))
        });
        if valid_len && valid_chars {
            return Some(candidate.to_string());
        }
        cursor = i + 1;
    }

    None
}

/// 从 `FB_PUBLIC_LOAD_DATA_` 解析第一个问题的 `entry.<id>` 与默认选项文案
fn extract_appeal_form_entry_from_load_data(page_html: &str) -> Option<(String, String)> {
    let idx = page_html.find("FB_PUBLIC_LOAD_DATA_")?;
    let rest = &page_html[idx..];
    let eq = rest.find('=')?;
    if eq > 40 {
        return None;
    }
    let after_eq = rest[eq + 1..].trim_start();
    if !after_eq.starts_with('[') {
        return None;
    }

    // 括号配对截取完整 JSON 数组，避免尾部 `;` / `</script>` 干扰反序列化
    let bytes = after_eq.as_bytes();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut esc = false;
    let mut end = None;
    let limit = bytes.len().min(2 * 1024 * 1024);

    for (pos, &b) in bytes[..limit].iter().enumerate() {
        if in_str {
            if esc {
                esc = false;
            } else if b == b'\\' {
                esc = true;
            } else if b == b'"' {
                in_str = false;
            }
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(pos + 1);
                    break;
                }
            }
            _ => {}
        }
    }

    let json_slice = after_eq.get(..end?)?;
    let root: serde_json::Value = serde_json::from_str(json_slice).ok()?;
    let questions = root
        .as_array()?
        .get(1)?
        .as_array()?
        .get(1)?
        .as_array()?;

    for q in questions {
        let Some(q_arr) = q.as_array() else {
            continue;
        };
        let Some(fields) = q_arr.get(4).and_then(|v| v.as_array()) else {
            continue;
        };
        let Some(first_field) = fields.first().and_then(|v| v.as_array()) else {
            continue;
        };
        let id_str = match first_field.first() {
            Some(serde_json::Value::Number(n)) => n.to_string(),
            Some(serde_json::Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            _ => continue,
        };
        if id_str.is_empty() {
            continue;
        }

        let entry_key = format!("entry.{}", id_str);
        let entry_val = first_field
            .get(1)
            .and_then(|v| v.as_array())
            .and_then(|opts| opts.first())
            .and_then(|opt0| opt0.as_array())
            .and_then(|opt0_arr| opt0_arr.first())
            .and_then(|s| s.as_str())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        return Some((entry_key, entry_val));
    }

    None
}

fn parse_appeal_google_form_html(
    page_html: &str,
    base_url: &url::Url,
) -> (String, BTreeMap<String, String>, String, String) {
    let mut hidden_inputs: BTreeMap<String, String> = BTreeMap::new();
    let mut action_url = String::new();
    let mut entry_field = DEFAULT_APPEAL_FORM_ENTRY_FIELD.to_string();
    let mut entry_value = DEFAULT_APPEAL_FORM_ENTRY_VALUE.to_string();

    let base_pli = base_url
        .query_pairs()
        .find(|(k, v)| k == "pli" && !v.trim().is_empty())
        .map(|(_, v)| v.into_owned());

    let mut fallback_action: Option<String> = None;
    let mut preferred_action: Option<String> = None;
    for form_tag in scan_open_tags(page_html, "form") {
        let attrs = parse_html_tag_attrs(form_tag);
        if let Some(raw_action) = attrs.get("action").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let resolved_action = if let Ok(mut resolved) = base_url.join(raw_action) {
                let has_pli = resolved
                    .query_pairs()
                    .any(|(k, v)| k == "pli" && !v.trim().is_empty());
                if !has_pli {
                    if let Some(ref pli) = base_pli {
                        resolved.query_pairs_mut().append_pair("pli", pli);
                    }
                }
                resolved.to_string()
            } else {
                raw_action.to_string()
            };

            if raw_action.to_ascii_lowercase().contains("formresponse")
                || resolved_action.to_ascii_lowercase().contains("formresponse")
            {
                preferred_action = Some(resolved_action);
                break;
            }
            if fallback_action.is_none() {
                fallback_action = Some(resolved_action);
            }
        }
    }
    if let Some(chosen) = preferred_action.or(fallback_action) {
        action_url = chosen;
    }

    if action_url.is_empty() && base_url.path().to_ascii_lowercase().contains("/viewform") {
        let mut cloned = base_url.clone();
        let replaced = cloned.path().replacen("/viewform", "/formResponse", 1);
        cloned.set_path(&replaced);
        action_url = cloned.to_string();
    }

    for input_tag in scan_open_tags(page_html, "input") {
        let attrs = parse_html_tag_attrs(input_tag);
        let is_hidden = attrs
            .get("type")
            .is_some_and(|t| t.eq_ignore_ascii_case("hidden"));
        if !is_hidden {
            continue;
        }
        if let Some(name) = attrs.get("name").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let val = attrs.get("value").cloned().unwrap_or_default();
            hidden_inputs.insert(name.to_string(), val);
        }
    }

    if hidden_inputs
        .get("token")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        if let Some(tok) = extract_json_string_field(page_html, "token", 20, 160, false) {
            hidden_inputs.insert("token".to_string(), tok);
        }
    }
    if hidden_inputs
        .get("tag")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        if let Some(tag) = extract_json_string_field(page_html, "tag", 16, 160, true) {
            hidden_inputs.insert("tag".to_string(), tag);
        }
    }

    if let Some((f, v)) = extract_appeal_form_entry_from_load_data(page_html) {
        if !f.is_empty() {
            entry_field = f;
        }
        if !v.is_empty() {
            entry_value = v;
        }
    }

    (action_url, hidden_inputs, entry_field, entry_value)
}

fn is_google_form_already_submitted_html(page_html: &str) -> bool {
    let low = page_html.to_ascii_lowercase();
    low.contains("you've already responded")
        || low.contains("you&#39;ve already responded")
        || low.contains("you’ve already responded")
        || page_html.contains("您已回复")
        || low.contains("alreadyresponded")
}

fn is_google_form_submit_confirmed_html(
    page_html: &str,
    _resp_path: &str,
    entry_field: &str,
) -> bool {
    let low = page_html.to_ascii_lowercase();
    if low.contains("this is a required question") || page_html.contains("此问题为必答题") {
        return false;
    }
    if low.contains("freebirdformviewercomponentsquestionbaseerrormessage")
        && low.contains("role=\"alert\"")
        && page_html.contains(entry_field)
    {
        return false;
    }
    // URL、空数据和缺少输入框均不是已受理的证据。
    low.contains("thanks. we will review your submission")
        || low.contains("your response has been recorded")
        || page_html.contains("已记录您的回复")
        || low.contains("freebirdformviewerviewresponseconfirmationmessage")
}

/// 只有明确的校验错误才算拒绝，不能从页面包含字段名推断失败。
fn is_google_form_rejected_html(page_html: &str, _entry_field: &str) -> bool {
    page_html.to_ascii_lowercase().contains("this is a required question")
        || page_html.contains("此问题为必答题")
}

/// 通路 B：Google Forms 解封表单直交（`GET viewform?pli=1` -> `POST formResponse`）
async fn submit_appeal_form(
    jar: Arc<GoogleCookieJar>,
    email: &str,
    config: &ProtocolRuntimeConfig,
    gate: &SubmitGate<'_>,
) -> Result<(bool, String), ProtocolError> {
    let client = build_protocol_client(jar, config)?;
    let ua = config.effective_user_agent();

    // Step 1: GET viewform 页面
    let resp = client
        .get(DEFAULT_APPEAL_FORM_URL)
        .header(USER_AGENT, ua)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.5")
        .header("Upgrade-Insecure-Requests", "1")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "none")
        .header("Sec-Fetch-User", "?1")
        .send()
        .await
        .map_err(|e| ProtocolError::Network(format!("访问 Google 解封表单失败: {}", e)))?;

    let final_page_url = resp.url().clone();
    if final_page_url.host_str().is_some_and(is_accounts_google_host) {
        return Err(ProtocolError::Unauthenticated(
            "网页登录态已失效，打开 Google 解封表单时跳转登录".to_string(),
        ));
    }

    let status = resp.status().as_u16();
    if status == 429 {
        return Err(ProtocolError::RateLimited(
            "打开 Google 解封表单触发限流（HTTP 429）".to_string(),
        ));
    }
    if status != 200 {
        return Err(ProtocolError::Network(format!(
            "打开 Google 解封表单返回 HTTP {}",
            status
        )));
    }

    let page_html = read_body_limited(resp, FORM_VIEW_LIMIT_BYTES).await?;
    if is_google_form_already_submitted_html(&page_html) {
        return Ok((true, "解封表单此前已提交（无需重复）".to_string()));
    }

    let (action_url, hidden_inputs, mut entry_field, mut entry_value) =
        parse_appeal_google_form_html(&page_html, &final_page_url);
    if action_url.is_empty() {
        return Err(ProtocolError::Parse(
            "未能从解封表单页面解析提交地址 (formResponse)".to_string(),
        ));
    }
    let has_fbzx = hidden_inputs
        .get("fbzx")
        .is_some_and(|v| !v.trim().is_empty());
    if !has_fbzx && !page_html.contains("FB_PUBLIC_LOAD_DATA_") {
        return Err(ProtocolError::Unauthenticated(
            "解封表单页面缺少 fbzx / FB_PUBLIC_LOAD_DATA_，网页登录态可能未生效".to_string(),
        ));
    }

    // Step 2: 组装 application/x-www-form-urlencoded 参数
    let mut form_vals = hidden_inputs;
    if form_vals.get("fvv").map(|s| s.is_empty()).unwrap_or(true) {
        form_vals.insert("fvv".to_string(), "1".to_string());
    }
    if form_vals.get("hud").map(|s| s.is_empty()).unwrap_or(true) {
        form_vals.insert("hud".to_string(), "true".to_string());
    }
    if form_vals
        .get("pageHistory")
        .map(|s| s.is_empty())
        .unwrap_or(true)
    {
        form_vals.insert("pageHistory".to_string(), "0".to_string());
    }
    if let Some(fbzx) = form_vals.get("fbzx").cloned() {
        if !fbzx.is_empty()
            && form_vals
                .get("partialResponse")
                .map(|s| s.is_empty())
                .unwrap_or(true)
        {
            let encoded_fbzx = serde_json::to_string(&fbzx).unwrap_or_else(|_| format!("\"{}\"", fbzx));
            form_vals.insert(
                "partialResponse".to_string(),
                format!("[null,null,{}]", encoded_fbzx),
            );
        }
    }
    let trimmed_email = email.trim();
    if !trimmed_email.is_empty() {
        form_vals.insert("emailAddress".to_string(), trimmed_email.to_string());
    }
    if entry_field.is_empty() {
        entry_field = DEFAULT_APPEAL_FORM_ENTRY_FIELD.to_string();
    }
    if entry_value.is_empty() {
        entry_value = DEFAULT_APPEAL_FORM_ENTRY_VALUE.to_string();
    }
    form_vals.insert(entry_field.clone(), entry_value);
    form_vals.insert(format!("{}_sentinel", entry_field), String::new());
    form_vals.insert(
        "submissionTimestamp".to_string(),
        Utc::now().timestamp_millis().to_string(),
    );

    let encoded_body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form_vals.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();

    // Step 3: POST formResponse
    let origin = url::Url::parse(&action_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| format!("{}://{}", u.scheme(), h)))
        .unwrap_or_else(|| "https://docs.google.com".to_string());

    gate.begin_submit().await;
    let post_resp = client
        .post(&action_url)
        .header(USER_AGENT, ua)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header(ACCEPT_LANGUAGE, "en-US,en;q=0.5")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(ORIGIN, origin)
        .header(REFERER, final_page_url.as_str())
        .header("Upgrade-Insecure-Requests", "1")
        .header("Sec-Fetch-Dest", "document")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "same-origin")
        .header("Sec-Fetch-User", "?1")
        .body(encoded_body)
        .send()
        .await
        .map_err(|e| {
            gate.mark_unconfirmed();
            ProtocolError::Network(format!("提交 Google 解封表单网络失败: {}", e))
        })?;

    let post_final_url = post_resp.url().clone();
    if post_final_url.host_str().is_some_and(is_accounts_google_host) {
        return Err(ProtocolError::Unauthenticated(
            "网页登录态已失效，提交解封表单时跳转登录".to_string(),
        ));
    }

    let post_status = post_resp.status().as_u16();
    if post_status == 429 {
        return Err(ProtocolError::RateLimited(
            "提交 Google 解封表单触发限流（HTTP 429）".to_string(),
        ));
    }
    if post_status != 200 {
        if !(400..500).contains(&post_status) {
            gate.mark_unconfirmed();
        }
        return Err(ProtocolError::Network(format!(
            "提交 Google 解封表单返回 HTTP {}",
            post_status
        )));
    }
    let post_html = read_body_limited(post_resp, FORM_SUBMIT_LIMIT_BYTES)
        .await
        .inspect_err(|_| gate.mark_unconfirmed())?;
    if post_html.trim().is_empty() {
        gate.mark_unconfirmed();
        return Err(ProtocolError::Parse("解封表单提交后返回空响应".to_string()));
    }
    if is_google_form_already_submitted_html(&post_html) {
        return Ok((true, "解封表单此前已提交（无需重复）".to_string()));
    }
    if !is_google_form_submit_confirmed_html(&post_html, post_final_url.path(), &entry_field) {
        if !is_google_form_rejected_html(&post_html, &entry_field) {
            gate.mark_unconfirmed();
        }
        return Err(ProtocolError::Parse(
            "解封表单提交后未收到确认页面（可能缺少校验字段或表单已更新）".to_string(),
        ));
    }

    Ok((false, "Google 解封表单已提交成功".to_string()))
}

/// 纯协议执行 Antigravity 解封申诉（支持 `"both"` / `"appeal"` / `"form"`）
///
/// `is_cancelled` 变为 true 后不再发起新的提交，并返回带 `cancelled` 标记的结果，其中保留已拿到的通路回执。
pub async fn submit_antigravity_appeal(
    jar: Arc<GoogleCookieJar>,
    email: &str,
    mode: &str,
    config: &ProtocolRuntimeConfig,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<AntigravityAppealResult, ProtocolError> {
    let checked_at = Utc::now().to_rfc3339();
    let norm_mode = normalize_appeal_mode(mode);
    let run_rpc = norm_mode == "both" || norm_mode == "appeal";
    let run_form = norm_mode == "both" || norm_mode == "form";

    let mut result = AntigravityAppealResult {
        mode: norm_mode.to_string(),
        ok: false,
        needs_login: false,
        appeal_page_ok: false,
        appeal_page_outcome: String::new(),
        appeal_page_message: String::new(),
        form_ok: false,
        form_already_submitted: false,
        form_message: String::new(),
        summary_outcome: String::new(),
        checked_at,
        cancelled: false,
        unconfirmed: false,
    };

    let mut msgs: Vec<String> = Vec::new();
    let mut first_err: Option<ProtocolError> = None;

    // 通路 A: antigravity.google.com/appeal 官网 Wiz RPC (x1XYxc -> UA1Goc)
    if run_rpc {
        let gate = SubmitGate::new(is_cancelled);
        match run_channel(&gate, submit_appeal_rpc(Arc::clone(&jar), config, &gate)).await {
            ChannelOutcome::NotSubmitted => {
                result.cancelled = true;
                result.appeal_page_message = "官网申诉未提交（已停止）".to_string();
                msgs.push(result.appeal_page_message.clone());
            }
            ChannelOutcome::Unconfirmed => {
                result.cancelled = true;
                result.unconfirmed = true;
                result.appeal_page_outcome = "unconfirmed".to_string();
                result.appeal_page_message =
                    "官网申诉请求已发出，结果未确认，重跑可能重复提交".to_string();
                msgs.push(result.appeal_page_message.clone());
            }
            ChannelOutcome::Done(Ok((outcome, page_msg))) => {
                result.appeal_page_ok = true;
                result.appeal_page_outcome = outcome;
                result.appeal_page_message = page_msg.clone();
                if !page_msg.is_empty() {
                    msgs.push(page_msg);
                }
            }
            ChannelOutcome::Done(Err((_, _, err))) if gate.is_unconfirmed() => {
                result.unconfirmed = true;
                result.appeal_page_outcome = "unconfirmed".to_string();
                result.appeal_page_message = "官网申诉请求已发出，结果未确认，重跑可能重复提交".into();
                msgs.push(result.appeal_page_message.clone());
                first_err = Some(err);
            }
            ChannelOutcome::Done(Err((outcome, page_msg, err))) => {
                result.appeal_page_outcome = outcome;
                result.appeal_page_message = page_msg.clone();
                if is_login_protocol_err(&err) {
                    return Err(err);
                }
                let fallback_msg = if !page_msg.is_empty() {
                    page_msg
                } else {
                    format!("官网申诉失败: {}", err)
                };
                msgs.push(fallback_msg);
                first_err = Some(err);
            }
        }
    }

    // 通路 B: Google Forms 解封表单直交 (viewform -> formResponse)
    if run_form && !result.unconfirmed && !result.cancelled {
        let gate = SubmitGate::new(is_cancelled);
        match run_channel(&gate, submit_appeal_form(jar, email, config, &gate)).await {
            ChannelOutcome::NotSubmitted => {
                result.cancelled = true;
                result.form_message = "解封表单未提交（已停止）".to_string();
                msgs.push(result.form_message.clone());
            }
            ChannelOutcome::Unconfirmed => {
                result.cancelled = true;
                result.unconfirmed = true;
                result.form_message =
                    "解封表单请求已发出，结果未确认，重跑可能重复提交".to_string();
                msgs.push(result.form_message.clone());
            }
            ChannelOutcome::Done(Ok((already_submitted, form_msg))) => {
                result.form_ok = true;
                result.form_already_submitted = already_submitted;
                result.form_message = form_msg.clone();
                if !form_msg.is_empty() {
                    msgs.push(form_msg);
                }
            }
            ChannelOutcome::Done(Err(err)) if gate.is_unconfirmed() => {
                result.unconfirmed = true;
                result.form_message = "解封表单请求已发出，结果未确认，重跑可能重复提交".into();
                msgs.push(result.form_message.clone());
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
            ChannelOutcome::Done(Err(err)) => {
                let err_text = err.to_string();
                result.form_message = err_text.clone();
                if is_login_protocol_err(&err) {
                    result.needs_login = true;
                    // 若未跑官网 RPC 或官网 RPC 也未成功，直接返回登录态失效错误（对齐 appeal_protocol.go:177-180）
                    if !run_rpc || !(result.appeal_page_ok || result.unconfirmed) {
                        return Err(err);
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                } else if first_err.is_none() {
                    first_err = Some(err);
                }
                msgs.push(format!("解封表单失败: {}", err_text));
            }
        }
    }

    result.ok = (!run_rpc || result.appeal_page_ok) && (!run_form || result.form_ok);
    result.summary_outcome = msgs.join("；");

    if result.ok || result.cancelled || result.unconfirmed {
        return Ok(result);
    }

    // 若其中一条通路已产生有意义的部分结果（例如官网 RPC 成功但表单失败），保留结构化结果返回；
    // 否则在完全失败时直接返回首个协议错误
    if (run_rpc && result.appeal_page_ok) || (run_form && result.form_ok) || result.appeal_page_outcome == "family_restricted" {
        return Ok(result);
    }

    Err(first_err.unwrap_or_else(|| ProtocolError::Network(result.summary_outcome)))
}
