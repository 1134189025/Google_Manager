//! Google 家庭组与 Google One 会员计划纯协议探测
//!
//! 零浏览器启动，完全基于 CookieJar 直接请求：
//! - Layer 1: `GET https://myaccount.google.com/family/details?hl=en&authuser=<email>`，
//!   解析 `AF_initDataCallback` JSON 树与成员链接（必要时同源补查首个 `family/member/` 详情页）
//! - Layer 1.5: 无成员时查 `/family/pendinginvitations?hl=en`（保留 `/u/<n>/` 与 `authuser`）判定 `pending_invitation`
//! - Layer 2: 检查 `/family/create` 链接或明确的 solo 文案判定 `solo`
//! - 补充探测: 尚未识别出付费 AI 套餐时，请求 `GET https://one.google.com/settings?hl=en&authuser=<email>`，
//!   先解析 `AF_initDataCallback` 明确订阅标识，再结合去标签后的紧凑段落严格判定，绝不误判推销卡片

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::Utc;
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, USER_AGENT};

use super::client::{
    build_protocol_client, is_accounts_google_host, is_reauth_url, read_body_limited,
};
use super::cookies::GoogleCookieJar;
use super::{ProtocolError, ProtocolRuntimeConfig};
use crate::browser_probe::{
    canonicalize_google_email, is_google_passive_auth_url, is_interactive_google_login_url,
};
use crate::membership_probe::{FamilyMemberInfo, MembershipProbeResult};

const FAMILY_DETAILS_BASE_URL: &str = "https://myaccount.google.com/family/details";
const GOOGLE_ONE_SETTINGS_BASE_URL: &str = "https://one.google.com/settings";
const HTML_BODY_LIMIT_BYTES: usize = 5 * 1024 * 1024;
const AF_CALLBACK_MAX_SLICE_BYTES: usize = 512 * 1024;

const FAMILY_PROMO_MARKERS: &[&str] = &[
    "upgrade to",
    "upgrade now",
    "try google ai",
    "try for free",
    "try it free",
    "get offer",
    "get more storage",
    "start trial",
    "free trial",
    "get started",
    "explore plans",
    "learn more",
    "subscribe now",
    "subscribe to",
    "buy now",
    "choose plan",
    "立即升级",
    "升级到",
    "升级至",
    "免费试用",
    "查看方案",
    "了解更多",
    "立即订阅",
    "订阅即可",
    "立即购买",
    "選擇方案",
    "立即升級",
    "升級到",
    "升級至",
    "免費試用",
    "立即訂閱",
    "訂閱即可",
    "立即購買",
];

const FAMILY_SHARED_CONTEXT_MARKERS: &[&str] = &[
    "shared with family",
    "sharing with family",
    "shared with your family",
    "share with your family",
    "family plan",
    "family storage",
    "family benefits",
    "your family",
    "google one",
    "已共享",
    "共享",
    "與家人共享",
    "与家人共享",
    "家庭方案",
    "家庭群组",
    "家庭群組",
    "家庭共享",
];

const NO_PENDING_INVITATION_PHRASES: &[&str] = &[
    "no pending invitations",
    "don't have any pending invitations",
    "do not have any pending invitations",
    "没有待处理的邀请",
    "没有待处理的家庭组邀请",
    "沒有待處理的邀請",
    "目前沒有待處理的邀請",
    "尚無待處理的邀請",
];

const PENDING_INVITATION_PHRASES: &[&str] = &[
    "accept invitation",
    "join family",
    "invited you to join",
    "接受邀请",
    "接受邀請",
    "邀请你加入家庭",
    "邀請你加入家庭",
];

const SOLO_PHRASES: &[&str] = &[
    "create a family group",
    "get started with a family group",
    "you're not in a family group",
    "you are not in a family group",
    "创建家庭群组",
    "开始使用家庭群组",
    "创建家庭组",
    "开始使用家庭组",
    "建立家庭群組",
    "開始使用家庭群組",
    "尚未加入家庭群組",
    "您不在家庭群組中",
    "您不在家庭群组中",
];

const CURRENT_MARKERS: &[&str] = &[
    "current plan",
    "your plan",
    "your current plan",
    "active plan",
    "当前方案",
    "当前套餐",
    "您的方案",
    "已订阅",
    "已訂閱",
    "目前方案",
    "目前的方案",
    "目前的訂閱",
    "目前計劃",
];

const MANAGE_MARKERS: &[&str] = &[
    "manage membership",
    "manage plan",
    "manage your plan",
    "manage subscription",
    "active member",
    "member since",
    "renews",
    "next billing",
    "cancel membership",
    "管理方案",
    "管理会员",
    "管理會員",
    "管理订阅",
    "管理訂閱",
    "活跃",
    "续订",
    "取消会员",
    "續訂",
    "取消會員",
];

const HARD_PROMO_MARKERS: &[&str] = &[
    "upgrade to",
    "upgrade now",
    "try google ai",
    "try it free",
    "try it for free",
    "get offer",
    "start trial",
    "free trial",
    "get started",
    "buy now",
    "get plan",
    "subscribe now",
    "subscribe to",
    "立即升级",
    "升级到",
    "升级至",
    "立即升級",
    "升級到",
    "升級至",
    "立即体验",
    "立即體驗",
    "免费体验",
    "免費體驗",
    "免费试用",
    "免費試用",
    "立即购买",
    "立即購買",
    "立即订阅",
    "立即訂閱",
    "订阅即可",
    "訂閱即可",
    "获取方案",
    "取得方案",
];

const SOFT_NAV_MARKERS: &[&str] = &[
    "switch plan",
    "explore plans",
    "choose plan",
    "learn more",
    "查看方案",
    "选择方案",
    "選擇方案",
    "了解更多",
];

fn build_authuser_url(base: &str, target_email: &str) -> Result<String, ProtocolError> {
    let mut parsed = url::Url::parse(base)
        .map_err(|e| ProtocolError::Parse(format!("构造探测地址失败: {}", e)))?;
    let trimmed = target_email.trim();
    parsed.query_pairs_mut().append_pair("hl", "en");
    if !trimmed.is_empty() {
        parsed.query_pairs_mut().append_pair("authuser", trimmed);
    }
    Ok(parsed.to_string())
}

fn check_navigation_auth(final_url: &url::Url, scene: &str) -> Result<(), ProtocolError> {
    let raw = final_url.as_str();
    if is_reauth_url(final_url) {
        return Err(ProtocolError::ReauthRequired(format!(
            "{}触发 Google 安全重验 (RAPT/Challenge)",
            scene
        )));
    }
    let interactive = is_interactive_google_login_url(raw);
    let on_accounts_non_passive =
        final_url.host_str().is_some_and(is_accounts_google_host) && !is_google_passive_auth_url(raw);
    if interactive || on_accounts_non_passive {
        return Err(ProtocolError::Unauthenticated(format!(
            "Google 网页登录态已失效，{}时跳转至登录页",
            scene
        )));
    }
    Ok(())
}

async fn fetch_html_page(
    client: &reqwest::Client,
    ua: &str,
    page_url: &str,
    scene: &str,
) -> Result<(url::Url, u16, String), ProtocolError> {
    let resp = client
        .get(page_url)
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
        .map_err(|e| ProtocolError::Network(format!("{}请求失败: {}", scene, e)))?;

    let final_url = resp.url().clone();
    check_navigation_auth(&final_url, scene)?;

    let status = resp.status().as_u16();
    let body = read_body_limited(resp, HTML_BODY_LIMIT_BYTES).await?;
    Ok((final_url, status, body))
}

/// 纯 Rust 状态机提取 HTML 中所有 `AF_initDataCallback({..., data: ...})` 的 JSON 树
fn extract_af_init_data_callbacks(html: &str) -> Vec<serde_json::Value> {
    const MARKER: &str = "AF_initDataCallback(";
    let mut trees = Vec::new();
    let bytes = html.as_bytes();
    let mut idx = 0usize;

    while let Some(rel) = html[idx..].find(MARKER) {
        let start = idx + rel + MARKER.len();
        let search_end = (start + 320).min(html.len());
        // 确保切片落在合法 UTF-8 字符边界
        let safe_end = floor_char_boundary(html, search_end);

        // 在 320 字节窗口内循环搜索 `data:`，跳过前置字段字符串中出现的误命中（例如 `"data:notjson"`）
        let mut scan_from = start;
        let mut found_json_start: Option<usize> = None;
        while scan_from < safe_end {
            let Some(data_rel) = html[scan_from..safe_end].find("data:") else {
                break;
            };
            let after_key = scan_from + data_rel + "data:".len();
            let mut p = after_key;
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
            if p < bytes.len() && (bytes[p] == b'[' || bytes[p] == b'{') {
                found_json_start = Some(p);
                break;
            }
            scan_from = after_key;
        }

        let Some(p) = found_json_start else {
            idx = start;
            continue;
        };

        let open_b = bytes[p];
        let close_b = if open_b == b'[' { b']' } else { b'}' };

        let mut depth: i32 = 0;
        let mut in_str = false;
        let mut esc = false;
        let mut end = None;
        let limit = (p + AF_CALLBACK_MAX_SLICE_BYTES).min(bytes.len());

        let mut j = p;
        while j < limit {
            let b = bytes[j];
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                }
                j += 1;
                continue;
            }
            match b {
                b'"' => in_str = true,
                x if x == open_b => depth += 1,
                x if x == close_b => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(j + 1);
                        break;
                    }
                }
                _ => {}
            }
            j += 1;
        }

        if let Some(end_idx) = end {
            if let Some(slice) = html.get(p..end_idx) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(slice) {
                    trees.push(val);
                }
            }
            idx = end_idx;
        } else {
            idx = p + 1;
        }
    }

    trees
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// 校验单个字符串是否为标准邮箱格式（等价于 `[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}`）
fn is_valid_email_token(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.len() > 254 || trimmed.contains(' ') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return false;
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        return false;
    };
    if local.is_empty() || domain.len() < 4 || domain.contains('@') {
        return false;
    }
    if !local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'))
    {
        return false;
    }
    if !domain
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return false;
    }
    let Some(tld) = domain.rsplit('.').next() else {
        return false;
    };
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

/// 检查文本中是否包含标准邮箱，返回首个匹配的小写邮箱
fn find_first_email_in_text(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for (at_pos, &b) in bytes.iter().enumerate() {
        if b != b'@' {
            continue;
        }
        let mut start = at_pos;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'.' | b'_' | b'%' | b'+' | b'-'))
        {
            start -= 1;
        }
        let mut end = at_pos + 1;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'.' || bytes[end] == b'-')
        {
            end += 1;
        }
        let candidate = &text[start..end];
        if is_valid_email_token(candidate) {
            return Some(candidate.to_ascii_lowercase());
        }
    }
    None
}

fn is_hex_or_id_token(s: &str) -> bool {
    s.len() >= 16
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'_' || b == b'-')
}

fn normalize_role_from_code(code: i64) -> Option<&'static str> {
    match code {
        1 => Some("manager"),
        2 => Some("parent"),
        3 | 4 => Some("member"),
        5 => Some("invited"),
        _ => None,
    }
}

fn normalize_role_from_text(raw: &str, is_pending: bool) -> String {
    if is_pending {
        return "invited".to_string();
    }
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("manager")
        || raw.contains("管理员")
        || raw.contains("管理員")
        || lower.contains("head of household")
    {
        return "manager".to_string();
    }
    if lower.contains("parent") || raw.contains("家长") || raw.contains("家長") {
        return "parent".to_string();
    }
    if lower.contains("invit")
        || lower.contains("pending")
        || raw.contains("受邀")
        || raw.contains("待处理")
        || raw.contains("待處理")
    {
        return "invited".to_string();
    }
    "member".to_string()
}

fn is_role_text_hint(s: &str) -> bool {
    let sl = s.to_ascii_lowercase();
    sl.contains("family manager")
        || sl == "manager"
        || sl == "parent"
        || sl == "member"
        || sl.contains("invited")
        || sl.contains("pending")
        || s.contains("管理员")
        || s.contains("管理員")
        || s.contains("家长")
        || s.contains("家長")
        || s.contains("成员")
        || s.contains("成員")
        || s.contains("受邀")
        || s.contains("待处理")
        || s.contains("待處理")
}

fn role_priority(role: &str) -> u8 {
    match role {
        "manager" => 4,
        "parent" => 3,
        "invited" => 2,
        "member" => 1,
        _ => 0,
    }
}

/// 递归遍历 `AF_initDataCallback` JSON 树提取家庭组成员
fn collect_members_from_tree(root: &serde_json::Value) -> Vec<FamilyMemberInfo> {
    let mut found: BTreeMap<String, FamilyMemberInfo> = BTreeMap::new();
    collect_members_recursive(root, &mut found, 0);
    found.into_values().collect()
}

fn collect_members_recursive(
    node: &serde_json::Value,
    found: &mut BTreeMap<String, FamilyMemberInfo>,
    depth: usize,
) {
    if depth > 48 {
        return;
    }
    match node {
        serde_json::Value::Array(arr) => {
            let mut emails_here: Vec<String> = Vec::new();
            let mut strings_here: Vec<&str> = Vec::new();
            let mut nums_here: Vec<i64> = Vec::new();

            for item in arr {
                match item {
                    serde_json::Value::String(s) => {
                        let t = s.trim();
                        if is_valid_email_token(t) {
                            emails_here.push(t.to_ascii_lowercase());
                        } else if !t.is_empty()
                            && t.chars().count() <= 120
                            && !t.starts_with("http://")
                            && !t.starts_with("https://")
                            && !t.starts_with('/')
                        {
                            strings_here.push(t);
                        }
                    }
                    serde_json::Value::Number(n) => {
                        if let Some(i) = n.as_i64() {
                            nums_here.push(i);
                        }
                    }
                    _ => {}
                }
            }

            if emails_here.len() == 1 {
                let email = &emails_here[0];
                if !email.ends_with("@gtempaccount.com") && !email.contains("noreply") {
                    let mut display_name = String::new();
                    let mut role_text = String::new();

                    for s in &strings_here {
                        if is_role_text_hint(s) {
                            if role_text.is_empty() {
                                role_text = (*s).to_string();
                            }
                        } else if display_name.is_empty()
                            && !s.eq_ignore_ascii_case(email)
                            && !is_hex_or_id_token(s)
                        {
                            display_name = (*s).to_string();
                        }
                    }

                    let role = if !role_text.is_empty() {
                        normalize_role_from_text(&role_text, false)
                    } else if let Some(code_role) = nums_here
                        .iter()
                        .copied()
                        .find_map(normalize_role_from_code)
                    {
                        code_role.to_string()
                    } else {
                        "member".to_string()
                    };

                    if let Some(existing) = found.get_mut(email) {
                        if existing.display_name.is_empty() && !display_name.is_empty() {
                            existing.display_name = display_name;
                        }
                        if existing.role == "member" && role != "member" {
                            existing.role = role;
                        }
                    } else {
                        found.insert(
                            email.clone(),
                            FamilyMemberInfo {
                                display_name,
                                email: email.clone(),
                                role,
                            },
                        );
                    }
                }
            }

            for item in arr {
                if item.is_array() || item.is_object() {
                    collect_members_recursive(item, found, depth + 1);
                }
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                if val.is_array() || val.is_object() {
                    collect_members_recursive(val, found, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn merge_members(base: Vec<FamilyMemberInfo>, extra: Vec<FamilyMemberInfo>) -> Vec<FamilyMemberInfo> {
    let mut map: HashMap<String, FamilyMemberInfo> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for m in base.into_iter().chain(extra.into_iter()) {
        let key = m.email.trim().to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        let clean_name = m.display_name.trim().to_string();
        let clean_role = match m.role.trim().to_ascii_lowercase().as_str() {
            "manager" => "manager".to_string(),
            "parent" => "parent".to_string(),
            "invited" => "invited".to_string(),
            _ => "member".to_string(),
        };

        if let Some(prev) = map.get_mut(&key) {
            if prev.display_name.is_empty() && !clean_name.is_empty() {
                prev.display_name = clean_name;
            }
            if role_priority(&clean_role) > role_priority(&prev.role) {
                prev.role = clean_role;
            }
        } else {
            order.push(key.clone());
            map.insert(
                key.clone(),
                FamilyMemberInfo {
                    display_name: clean_name,
                    email: key,
                    role: clean_role,
                },
            );
        }
    }

    order.into_iter().filter_map(|k| map.remove(&k)).collect()
}

/// 解码常见 HTML 实体（供 href/文本提取复用）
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

/// 提取 HTML 中 `href="..."` / `data-href="..."` 含指定子串的链接列表
fn extract_matching_hrefs(html: &str, patterns: &[&str]) -> Vec<String> {
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();

    for attr_name in ["href=", "data-href="] {
        let mut cursor = 0usize;
        while let Some(rel) = lower[cursor..].find(attr_name) {
            let attr_start = cursor + rel;
            // 确保属性名前不是字母或连字符（避免误匹配 xxxhref=）
            if attr_start > 0 {
                let prev = bytes[attr_start - 1];
                if prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'-' {
                    cursor = attr_start + attr_name.len();
                    continue;
                }
            }
            let mut val_start = attr_start + attr_name.len();
            while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                val_start += 1;
            }
            if val_start >= bytes.len() {
                break;
            }
            let (raw_val, next_cursor) = if bytes[val_start] == b'"' || bytes[val_start] == b'\'' {
                let quote = bytes[val_start];
                let inner_start = val_start + 1;
                if let Some(end_rel) = html[inner_start..].find(quote as char) {
                    (
                        &html[inner_start..inner_start + end_rel],
                        inner_start + end_rel + 1,
                    )
                } else {
                    break;
                }
            } else {
                let mut end = val_start;
                while end < bytes.len()
                    && !bytes[end].is_ascii_whitespace()
                    && bytes[end] != b'>'
                {
                    end += 1;
                }
                (&html[val_start..end], end)
            };

            let unescaped = unescape_html_entities(raw_val.trim());
            let low_val = unescaped.to_ascii_lowercase();
            if patterns.iter().any(|p| low_val.contains(p)) && seen.insert(unescaped.clone()) {
                results.push(unescaped);
            }
            cursor = next_cursor;
        }
    }

    results
}

fn extract_user_prefix(url: &url::Url) -> Option<String> {
    let path = url.path();
    let rest = path
        .strip_prefix("/u/")
        .or_else(|| path.strip_prefix("/U/"))?;
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len == 0 {
        return None;
    }
    let after = &rest[digits_len..];
    if after.is_empty() || after.starts_with('/') {
        Some(format!("/u/{}", &rest[..digits_len]))
    } else {
        None
    }
}

fn is_allowed_family_detail_host(host: Option<&str>) -> bool {
    let Some(h) = host else {
        return false;
    };
    let lower = h.to_ascii_lowercase();
    lower == "myaccount.google.com" || lower == "families.google.com"
}

fn resolve_scoped_family_member_url(
    raw_href: &str,
    base_url: &url::Url,
    target_email: &str,
) -> Option<String> {
    let mut resolved = base_url.join(raw_href).ok()?;
    if resolved.scheme() != "https" || !is_allowed_family_detail_host(resolved.host_str()) {
        return None;
    }
    if let Some(u_prefix) = extract_user_prefix(base_url) {
        if extract_user_prefix(&resolved).is_none() {
            let old_path = resolved.path().to_string();
            let new_path = if old_path.starts_with('/') {
                format!("{}{}", u_prefix, old_path)
            } else {
                format!("{}/{}", u_prefix, old_path)
            };
            resolved.set_path(&new_path);
        }
    }

    let existing_pairs: Vec<(String, String)> = resolved
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let has_authuser = existing_pairs
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("authuser") && !v.trim().is_empty());

    let base_authuser = base_url
        .query_pairs()
        .find(|(k, v)| k.eq_ignore_ascii_case("authuser") && !v.trim().is_empty())
        .map(|(_, v)| v.into_owned());

    let resolved_has_user_prefix = extract_user_prefix(&resolved).is_some();

    {
        let mut qp = resolved.query_pairs_mut();
        qp.clear();
        for (k, v) in &existing_pairs {
            if !k.eq_ignore_ascii_case("hl") {
                qp.append_pair(k, v);
            }
        }
        qp.append_pair("hl", "en");
        if !has_authuser {
            if let Some(au) = base_authuser {
                qp.append_pair("authuser", &au);
            } else if !resolved_has_user_prefix && !target_email.trim().is_empty() {
                qp.append_pair("authuser", target_email.trim());
            }
        }
    }

    Some(resolved.to_string())
}

fn build_pending_invitations_url(base_url: &url::Url, target_email: &str) -> Option<String> {
    let u_prefix = extract_user_prefix(base_url).unwrap_or_default();
    let rel_path = format!("{}/family/pendinginvitations", u_prefix);
    let mut resolved = base_url.join(&rel_path).ok()?;
    if resolved.scheme() != "https" || !is_allowed_family_detail_host(resolved.host_str()) {
        return None;
    }
    let base_authuser = base_url
        .query_pairs()
        .find(|(k, v)| k.eq_ignore_ascii_case("authuser") && !v.trim().is_empty())
        .map(|(_, v)| v.into_owned());

    {
        let mut qp = resolved.query_pairs_mut();
        qp.clear();
        qp.append_pair("hl", "en");
        if let Some(au) = base_authuser {
            qp.append_pair("authuser", &au);
        } else if u_prefix.is_empty() && !target_email.trim().is_empty() {
            qp.append_pair("authuser", target_email.trim());
        }
    }
    Some(resolved.to_string())
}

/// 剥离 HTML 中的 `<script>` / `<style>` / `<noscript>` / `<template>` 块与所有标签，
/// 按块级标签分隔返回可读文本段落
fn extract_visible_text_blocks(html: &str) -> Vec<String> {
    let cleaned = strip_non_visible_elements(html);
    let mut blocks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_tag = false;
    let mut tag_buf = String::new();

    for ch in cleaned.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let tag_name = tag_buf
                    .trim_start_matches('/')
                    .split(|c: char| c.is_ascii_whitespace() || c == '/')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if matches!(
                    tag_name.as_str(),
                    "section"
                        | "article"
                        | "div"
                        | "p"
                        | "li"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "header"
                        | "footer"
                        | "aside"
                        | "tr"
                        | "br"
                ) {
                    push_normalized_block(&mut blocks, &mut current);
                } else if !current.ends_with(' ') && !current.is_empty() {
                    current.push(' ');
                }
                tag_buf.clear();
            } else if tag_buf.len() < 48 {
                tag_buf.push(ch);
            }
        } else if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else {
            current.push(ch);
        }
    }
    push_normalized_block(&mut blocks, &mut current);
    blocks
}

fn push_normalized_block(blocks: &mut Vec<String>, current: &mut String) {
    if current.is_empty() {
        return;
    }
    let decoded = unescape_html_entities(current);
    let collapsed: String = decoded.split_whitespace().collect::<Vec<_>>().join(" ");
    current.clear();
    if !collapsed.is_empty() {
        blocks.push(collapsed);
    }
}

/// 移除 `<script>` / `<style>` / `<noscript>` / `<template>` 整段内容与 HTML 注释
fn strip_non_visible_elements(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len() / 2);
    let mut cursor = 0usize;

    while cursor < html.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            out.push_str(&html[cursor..]);
            break;
        };
        let tag_start = cursor + rel_lt;
        out.push_str(&html[cursor..tag_start]);

        let rest_lower = &lower[tag_start..];
        if rest_lower.starts_with("<!--") {
            if let Some(end_rel) = rest_lower[4..].find("-->") {
                cursor = tag_start + 4 + end_rel + 3;
                continue;
            }
            break;
        }

        let mut skipped = false;
        for tag in ["script", "style", "noscript", "template"] {
            let open_prefix = format!("<{}", tag);
            if rest_lower.starts_with(&open_prefix) {
                let next_byte = rest_lower.as_bytes().get(open_prefix.len()).copied();
                if matches!(next_byte, Some(b'>') | Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(b'/')) {
                    let close_tag = format!("</{}", tag);
                    if let Some(close_rel) = rest_lower[open_prefix.len()..].find(&close_tag) {
                        let after_close = tag_start + open_prefix.len() + close_rel + close_tag.len();
                        if let Some(gt_rel) = lower[after_close..].find('>') {
                            cursor = after_close + gt_rel + 1;
                        } else {
                            cursor = html.len();
                        }
                    } else {
                        cursor = html.len();
                    }
                    skipped = true;
                    break;
                }
            }
        }
        if skipped {
            continue;
        }

        // 普通标签保留交给后续提取器处理
        out.push('<');
        cursor = tag_start + 1;
    }

    out
}

fn contains_any(text_lower: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| text_lower.contains(p))
}

fn strip_ultra_lite_phrases(lower: &str) -> String {
    lower
        .replace("google ai ultra lite", "")
        .replace("google ai ultra-lite", "")
        .replace("google ai ultralite", "")
        .replace("ai ultra lite", "")
        .replace("ai ultra-lite", "")
        .replace("ai ultralite", "")
}

fn detect_family_plan_in_text(lower: &str) -> Option<&'static str> {
    if lower.contains("google ai ultra lite")
        || lower.contains("google ai ultra-lite")
        || lower.contains("ai ultra lite")
    {
        return Some("ultra_lite");
    }
    let without_ul = strip_ultra_lite_phrases(lower);
    if without_ul.contains("google ai ultra")
        || without_ul.contains("ai 超级版")
        || without_ul.contains("ai 超級版")
    {
        return Some("ultra");
    }
    if lower.contains("google ai pro")
        || lower.contains("google one ai premium")
        || lower.contains("google one ai 進階版")
        || lower.contains("google ai 專業版")
        || lower.contains("ai 进阶版")
        || lower.contains("ai 進階版")
    {
        return Some("pro");
    }
    None
}

fn detect_google_one_plans_in_text(lower: &str) -> Vec<&'static str> {
    let mut matched = Vec::new();
    if lower.contains("google ai ultra lite")
        || lower.contains("google ai ultra-lite")
        || lower.contains("ai ultra lite")
    {
        matched.push("ultra_lite");
    }
    let without_ul = strip_ultra_lite_phrases(lower);
    if without_ul.contains("google ai ultra")
        || without_ul.contains("ai 超级版")
        || without_ul.contains("ai 超級版")
    {
        matched.push("ultra");
    }
    if lower.contains("google ai pro")
        || lower.contains("ai premium")
        || lower.contains("google one ai 進階版")
        || lower.contains("google ai 專業版")
        || lower.contains("ai 进阶版")
        || lower.contains("ai 進階版")
    {
        matched.push("pro");
    }
    matched
}

/// 从家庭组页面 `AF_initDataCallback` 树与可见文本块中提取共享 AI 套餐（严格排除促销块）
fn extract_family_plan_hint(trees: &[serde_json::Value], visible_blocks: &[String]) -> Option<String> {
    // 1) 先查可读文本块（含邻近窗口上下文，对应 DOM 卡片父子语境）
    let mut candidates: Vec<(&'static str, u8, usize)> = Vec::new();

    for (idx, block) in visible_blocks.iter().enumerate() {
        let char_len = block.chars().count();
        if !(10..=420).contains(&char_len) {
            continue;
        }
        let lower = block.to_ascii_lowercase();
        if contains_any(&lower, FAMILY_PROMO_MARKERS) {
            continue;
        }
        let Some(plan) = detect_family_plan_in_text(&lower) else {
            continue;
        };

        // 检查紧邻的上一块与下一块，避免促销按钮/引导卡紧挨着导致误判
        let prev_lower = idx
            .checked_sub(1)
            .and_then(|i| visible_blocks.get(i))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let next_lower = visible_blocks
            .get(idx + 1)
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if contains_any(&prev_lower, FAMILY_PROMO_MARKERS)
            || contains_any(&next_lower, FAMILY_PROMO_MARKERS)
        {
            continue;
        }

        let has_shared = contains_any(&lower, FAMILY_SHARED_CONTEXT_MARKERS);
        let neighbor_shared = contains_any(&prev_lower, FAMILY_SHARED_CONTEXT_MARKERS)
            || contains_any(&next_lower, FAMILY_SHARED_CONTEXT_MARKERS);

        if !has_shared && !neighbor_shared {
            continue;
        }
        let score = if has_shared { 2 } else { 1 };
        candidates.push((plan, score, char_len));
    }

    if !candidates.is_empty() {
        candidates.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        return Some(candidates[0].0.to_string());
    }

    // 2) 回退检查 AF_initDataCallback JSON 树中带共享语义的单档数组
    let mut tree_plans: Vec<&'static str> = Vec::new();
    for tree in trees {
        collect_family_plan_from_tree(tree, &mut tree_plans, 0);
    }
    tree_plans.sort_unstable();
    tree_plans.dedup();
    if tree_plans.len() == 1 {
        return Some(tree_plans[0].to_string());
    }

    None
}

fn collect_family_plan_from_tree(
    node: &serde_json::Value,
    out: &mut Vec<&'static str>,
    depth: usize,
) {
    if depth > 36 {
        return;
    }
    match node {
        serde_json::Value::Array(arr) => {
            let mut local_strings: Vec<String> = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && trimmed.chars().count() <= 200 {
                        local_strings.push(trimmed.to_ascii_lowercase());
                    }
                }
            }
            if !local_strings.is_empty() {
                let joined = local_strings.join(" | ");
                if !contains_any(&joined, FAMILY_PROMO_MARKERS)
                    && contains_any(&joined, FAMILY_SHARED_CONTEXT_MARKERS)
                {
                    let plans = detect_google_one_plans_in_text(&joined);
                    if plans.len() == 1 {
                        out.push(plans[0]);
                    }
                }
            }
            for item in arr {
                if item.is_array() || item.is_object() {
                    collect_family_plan_from_tree(item, out, depth + 1);
                }
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                if val.is_array() || val.is_object() {
                    collect_family_plan_from_tree(val, out, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// 检查字符串中是否存在 `family/invitation/<至少6位字母数字下划线短横线>`
fn contains_callback_invitation_path(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    let needle = "family/invitation/";
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(needle) {
        let token_start = cursor + rel + needle.len();
        let token_len = s.as_bytes()[token_start..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b'-')
            .count();
        if token_len >= 6 {
            return true;
        }
        cursor = token_start;
    }
    false
}

/// 词边界大小写不敏感子串检查（用于精确匹配 `15 gb` / `100 gb` / `free plan` 等）
fn has_ascii_word_phrase(lower: &str, phrase: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(phrase) {
        let start = cursor + rel;
        let end = start + phrase.len();
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        cursor = start + 1;
    }
    false
}

fn has_storage_gb_phrase(lower: &str, number: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find(number) {
        let start = cursor + rel;
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let mut idx = start + number.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if left_ok && lower[idx..].starts_with("gb") {
            let end = idx + 2;
            let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
            if right_ok {
                return true;
            }
        }
        cursor = start + 1;
    }
    false
}

/// 等价于 `membership_probe.rs::FREE_MARKER_PATTERNS`
fn matches_free_marker(lower: &str) -> bool {
    if has_storage_gb_phrase(lower, "15")
        || has_ascii_word_phrase(lower, "free plan")
        || has_ascii_word_phrase(lower, "free tier")
        || has_ascii_word_phrase(lower, "no-cost")
        || has_ascii_word_phrase(lower, "nocost")
        || lower.contains("免费方案")
        || lower.contains("免费版")
        || lower.contains("免費方案")
        || lower.contains("免費版")
    {
        return true;
    }
    lower.lines().any(|line| line.trim() == "free")
}

/// 等价于 `membership_probe.rs::NON_AI_PLAN_PATTERNS`
fn matches_non_ai_plan_marker(lower: &str) -> bool {
    if has_storage_gb_phrase(lower, "15")
        || has_storage_gb_phrase(lower, "100")
        || has_storage_gb_phrase(lower, "200")
        || has_ascii_word_phrase(lower, "free plan")
        || has_ascii_word_phrase(lower, "free tier")
        || has_ascii_word_phrase(lower, "basic plan")
        || has_ascii_word_phrase(lower, "basic tier")
        || has_ascii_word_phrase(lower, "basic 100 gb")
        || has_ascii_word_phrase(lower, "basic (100 gb)")
        || has_ascii_word_phrase(lower, "standard plan")
        || has_ascii_word_phrase(lower, "standard tier")
        || has_ascii_word_phrase(lower, "standard 200 gb")
        || has_ascii_word_phrase(lower, "standard (200 gb)")
        || lower.contains("基础方案")
        || lower.contains("基本方案")
        || lower.contains("标准方案")
        || lower.contains("基礎方案")
        || lower.contains("標準方案")
        || lower.contains("免费方案")
        || lower.contains("免費方案")
    {
        return true;
    }
    false
}

/// 从 Google One 设置页解析会员档位（先 `AF_initDataCallback` 明确单档订阅，再紧凑文本段落）
fn parse_google_one_plan_from_html(html: &str, final_url: &url::Url) -> Option<String> {
    let pathname = final_url.path().to_ascii_lowercase();
    let final_lower_href = final_url.as_str().to_ascii_lowercase();
    let is_pure_marketing = pathname.contains("/about") || pathname.contains("/getstarted");

    let visible_blocks = extract_visible_text_blocks(html);
    let body_lower = visible_blocks.join("\n").to_ascii_lowercase();

    if is_pure_marketing
        && !contains_any(&body_lower, CURRENT_MARKERS)
        && !contains_any(&body_lower, MANAGE_MARKERS)
    {
        return None;
    }

    // 1) 解析 AF_initDataCallback 中的明确已订阅结构（严格排除多档混排的报价/推销数组）
    let trees = extract_af_init_data_callbacks(html);
    if let Some(plan) = extract_google_one_plan_from_callbacks(&trees) {
        return Some(plan);
    }

    // 2) 紧凑文本段落与双段滑窗校验（严格对齐 GOOGLE_ONE_PLAN_PROBE_JS）
    let mut windows: Vec<String> = Vec::new();
    for (idx, block) in visible_blocks.iter().enumerate() {
        windows.push(block.clone());
        if let Some(next) = visible_blocks.get(idx + 1) {
            let combined = format!("{} {}", block, next);
            if combined.chars().count() <= 420 {
                windows.push(combined);
            }
        }
    }

    let mut candidates: Vec<(&'static str, u8, usize)> = Vec::new();
    let mut has_free_current_card = false;

    for raw in &windows {
        let char_len = raw.chars().count();
        if !(12..=900).contains(&char_len) {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        let plans = detect_google_one_plans_in_text(&lower);
        let has_current = contains_any(&lower, CURRENT_MARKERS);
        let has_manage = contains_any(&lower, MANAGE_MARKERS);
        let has_hard_promo = contains_any(&lower, HARD_PROMO_MARKERS);
        let has_soft_nav = contains_any(&lower, SOFT_NAV_MARKERS);
        let has_free_marker = matches_free_marker(&lower);
        let has_non_ai_marker = matches_non_ai_plan_marker(&lower);

        if plans.is_empty() {
            if has_current && has_free_marker && char_len <= 420 {
                has_free_current_card = true;
            }
            continue;
        }

        if plans.len() > 1 || has_non_ai_marker || has_hard_promo {
            continue;
        }

        let plan = plans[0];
        if has_current && !has_soft_nav {
            candidates.push((plan, 3, char_len));
        } else if has_current && has_manage {
            candidates.push((plan, 2, char_len));
        } else if has_manage
            && !has_soft_nav
            && char_len <= 320
            && final_lower_href.contains("/settings")
        {
            candidates.push((plan, 1, char_len));
        }
    }

    let effective: Vec<(&'static str, u8, usize)> = if has_free_current_card {
        candidates.into_iter().filter(|c| c.1 > 1).collect()
    } else {
        candidates
    };

    if effective.is_empty() {
        let is_logged_in_settings_or_storage = !is_pure_marketing
            && (pathname.contains("/settings")
                || pathname.contains("/storage")
                || pathname.contains("/home"));
        if is_logged_in_settings_or_storage && has_free_current_card {
            return Some("inactive".to_string());
        }
        return None;
    }

    let mut sorted = effective;
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
    Some(sorted[0].0.to_string())
}

/// 从 Google One 页面的 `AF_initDataCallback` 树提取明确订阅方案（跳过多档报价数组与促销数组）
fn extract_google_one_plan_from_callbacks(trees: &[serde_json::Value]) -> Option<String> {
    let mut hits: Vec<(&'static str, u8)> = Vec::new();
    for tree in trees {
        scan_google_one_tree(tree, &mut hits, 0);
    }
    if hits.is_empty() {
        return None;
    }
    // 若同时出现多种不同套餐，说明可能命中了报价目录而非当前方案，宁可保守放弃
    let distinct: HashSet<&'static str> = hits.iter().map(|(p, _)| *p).collect();
    if distinct.len() != 1 {
        return None;
    }
    hits.sort_by(|a, b| b.1.cmp(&a.1));
    Some(hits[0].0.to_string())
}

fn scan_google_one_tree(
    node: &serde_json::Value,
    hits: &mut Vec<(&'static str, u8)>,
    depth: usize,
) {
    if depth > 40 {
        return;
    }
    match node {
        serde_json::Value::Array(arr) => {
            // 如果当前数组整体序列化后混杂多个档位名称，大概率是升级方案报价列表，整棵子树跳过
            let mut local_strings: Vec<String> = Vec::new();
            for item in arr {
                if let Some(s) = item.as_str() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && trimmed.chars().count() <= 240 {
                        local_strings.push(trimmed.to_ascii_lowercase());
                    }
                }
            }

            if !local_strings.is_empty() {
                let joined = local_strings.join(" | ");
                let plans = detect_google_one_plans_in_text(&joined);
                if plans.len() > 1 {
                    return;
                }
                if plans.len() == 1
                    && !contains_any(&joined, HARD_PROMO_MARKERS)
                    && !matches_non_ai_plan_marker(&joined)
                {
                    let has_current = contains_any(&joined, CURRENT_MARKERS);
                    let has_manage = contains_any(&joined, MANAGE_MARKERS);
                    let has_soft_nav = contains_any(&joined, SOFT_NAV_MARKERS);
                    if has_current && !has_soft_nav {
                        hits.push((plans[0], 3));
                    } else if has_current && has_manage {
                        hits.push((plans[0], 2));
                    }
                }
            }

            for item in arr {
                if item.is_array() || item.is_object() {
                    scan_google_one_tree(item, hits, depth + 1);
                }
            }
        }
        serde_json::Value::Object(map) => {
            for val in map.values() {
                if val.is_array() || val.is_object() {
                    scan_google_one_tree(val, hits, depth + 1);
                }
            }
        }
        _ => {}
    }
}

/// 从 `<a>` 标签文本中补提可见成员信息（纯字符串扫描兜底）
fn extract_members_from_anchor_snippets(html: &str) -> Vec<FamilyMemberInfo> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = lower[cursor..].find("<a") {
        let a_start = cursor + rel;
        let next_b = lower.as_bytes().get(a_start + 2).copied();
        if !matches!(next_b, Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r')) {
            cursor = a_start + 2;
            continue;
        }
        let Some(tag_end_rel) = html[a_start..].find('>') else {
            break;
        };
        let open_tag = &html[a_start..a_start + tag_end_rel + 1];
        let open_tag_lower = open_tag.to_ascii_lowercase();
        let is_member_link = open_tag_lower.contains("family/member/")
            || open_tag_lower.contains("family/pendingmember/");
        let after_open = a_start + tag_end_rel + 1;
        if !is_member_link {
            cursor = after_open;
            continue;
        }
        let Some(close_rel) = lower[after_open..].find("</a>") else {
            break;
        };
        let inner_html = &html[after_open..after_open + close_rel];
        let is_pending = open_tag_lower.contains("pendingmember");
        let lines = extract_visible_text_blocks(inner_html);

        if let Some(email) = lines.iter().find_map(|l| find_first_email_in_text(l)) {
            let role_line = lines
                .iter()
                .find(|l| is_role_text_hint(l))
                .map(String::as_str)
                .unwrap_or("");
            let name_line = lines
                .iter()
                .find(|l| !l.to_ascii_lowercase().contains(&email) && l.as_str() != role_line)
                .cloned()
                .unwrap_or_default();
            out.push(FamilyMemberInfo {
                display_name: name_line,
                email,
                role: normalize_role_from_text(role_line, is_pending),
            });
        }
        cursor = after_open + close_rel + 4;
    }

    out
}

/// 纯协议探测 Google 家庭组状态、成员列表与 Google One AI 会员计划
pub async fn probe_membership(
    jar: Arc<GoogleCookieJar>,
    target_email: &str,
    config: &ProtocolRuntimeConfig,
) -> Result<MembershipProbeResult, ProtocolError> {
    let checked_at = Utc::now().to_rfc3339();
    let trimmed_email = target_email.trim();
    if trimmed_email.is_empty() {
        return Err(ProtocolError::Parse("目标账号邮箱不能为空".to_string()));
    }

    let client = build_protocol_client(jar, config)?;
    let ua = config.effective_user_agent();

    // Step 1: GET https://myaccount.google.com/family/details?hl=en&authuser=<email>
    let family_url = build_authuser_url(FAMILY_DETAILS_BASE_URL, trimmed_email)?;
    let (final_family_url, status, family_html) =
        fetch_html_page(&client, ua, &family_url, "访问 Google 家庭组详情页").await?;
    if status == 429 {
        return Err(ProtocolError::RateLimited(
            "Google 家庭组页面触发限流（HTTP 429），请稍后重试".to_string(),
        ));
    }
    if status != 200 {
        return Err(ProtocolError::Network(format!(
            "Google 家庭组页面返回异常状态码 HTTP {}",
            status
        )));
    }

    // Step 2: 提取 AF_initDataCallback JSON 树并收集成员
    let family_trees = extract_af_init_data_callbacks(&family_html);
    let mut members: Vec<FamilyMemberInfo> = Vec::new();
    for tree in &family_trees {
        members = merge_members(members, collect_members_from_tree(tree));
    }

    // 扫描成员详情链接，并兜底从 <a> 标签补齐可见成员
    let member_links =
        extract_matching_hrefs(&family_html, &["family/member/", "family/pendingmember/"]);
    let anchor_members = extract_members_from_anchor_snippets(&family_html);
    members = merge_members(members, anchor_members);

    // Step 3: 若成员为空或尚未识别到 manager 角色，且存在成员详情链接，同源补查首个详情页 1 次
    let roles_incomplete = members.is_empty() || !members.iter().any(|m| m.role == "manager");
    if roles_incomplete && !member_links.is_empty() {
        if let Some(detail_url) =
            resolve_scoped_family_member_url(&member_links[0], &final_family_url, trimmed_email)
        {
            if let Ok((_, 200, detail_html)) =
                fetch_html_page(&client, ua, &detail_url, "访问家庭组成员详情页").await
            {
                let detail_trees = extract_af_init_data_callbacks(&detail_html);
                for tree in &detail_trees {
                    members = merge_members(members, collect_members_from_tree(tree));
                }
            }
        }
    }

    let visible_blocks = extract_visible_text_blocks(&family_html);
    let body_lower = visible_blocks.join("\n").to_ascii_lowercase();
    let final_lower_href = final_family_url.as_str().to_ascii_lowercase();

    // Step 4: 判定家庭组状态（Layer 1 -> Layer 1.5 -> Layer 2）
    let mut result = if !members.is_empty() || !member_links.is_empty() {
        let manager_email = members
            .iter()
            .find(|m| m.role == "manager")
            .map(|m| m.email.clone());
        let target_canonical = canonicalize_google_email(trimmed_email);

        let family_role = if let Some(self_member) = members
            .iter()
            .find(|m| canonicalize_google_email(&m.email) == target_canonical)
        {
            Some(self_member.role.clone())
        } else if manager_email
            .as_deref()
            .is_some_and(|mgr| canonicalize_google_email(mgr) == target_canonical)
        {
            Some("manager".to_string())
        } else {
            Some("member".to_string())
        };

        let count = if !members.is_empty() {
            members.len() as i64
        } else {
            member_links.len() as i64
        };
        let plan_hint = extract_family_plan_hint(&family_trees, &visible_blocks);
        let plan_source = plan_hint.as_ref().map(|_| "family_details".to_string());

        MembershipProbeResult {
            family_status: "in_family".to_string(),
            family_role,
            family_member_count: (count > 0).then_some(count),
            manager_email,
            members,
            membership_plan: plan_hint,
            plan_source,
            checked_at: checked_at.clone(),
            error: None,
        }
    } else {
        // Layer 1.5: 检查 /family/pendinginvitations?hl=en
        let mut is_pending_invitation = false;
        if let Some(inv_url) = build_pending_invitations_url(&final_family_url, trimmed_email) {
            if let Ok((_, 200, inv_html)) =
                fetch_html_page(&client, ua, &inv_url, "访问家庭组待处理邀请页").await
            {
                let inv_visible_lower = extract_visible_text_blocks(&inv_html)
                    .join(" ")
                    .to_ascii_lowercase();
                let has_no_pending =
                    contains_any(&inv_visible_lower, NO_PENDING_INVITATION_PHRASES);
                if !has_no_pending {
                    let has_inv_link =
                        !extract_matching_hrefs(&inv_html, &["family/invitation/"]).is_empty();
                    let has_pending_text =
                        contains_any(&inv_visible_lower, PENDING_INVITATION_PHRASES);
                    let mut has_callback_inv = false;
                    if !has_inv_link && !has_pending_text {
                        let inv_trees = extract_af_init_data_callbacks(&inv_html);
                        for t in &inv_trees {
                            if let Ok(serialized) = serde_json::to_string(t) {
                                if contains_callback_invitation_path(&serialized) {
                                    has_callback_inv = true;
                                    break;
                                }
                            }
                        }
                    }
                    is_pending_invitation = has_inv_link || has_pending_text || has_callback_inv;
                }
            }
        }

        if is_pending_invitation {
            MembershipProbeResult {
                family_status: "pending_invitation".to_string(),
                family_role: Some("pending_invitation".to_string()),
                family_member_count: None,
                manager_email: None,
                members: Vec::new(),
                membership_plan: None,
                plan_source: None,
                checked_at: checked_at.clone(),
                error: None,
            }
        } else {
            // Layer 2: 检查 /family/create 链接或明确 solo 文案
            let has_create_link =
                !extract_matching_hrefs(&family_html, &["family/create"]).is_empty();
            let has_solo_phrase = final_lower_href.contains("/family/create")
                || contains_any(&body_lower, SOLO_PHRASES);

            if has_create_link || has_solo_phrase {
                MembershipProbeResult {
                    family_status: "solo".to_string(),
                    family_role: Some("solo".to_string()),
                    family_member_count: Some(1),
                    manager_email: None,
                    members: Vec::new(),
                    membership_plan: None,
                    plan_source: None,
                    checked_at: checked_at.clone(),
                    error: None,
                }
            } else {
                MembershipProbeResult {
                    family_status: "error".to_string(),
                    family_role: None,
                    family_member_count: None,
                    manager_email: None,
                    members: Vec::new(),
                    membership_plan: None,
                    plan_source: None,
                    checked_at: checked_at.clone(),
                    error: Some("未能从 Google 家庭组页面识别明确的家庭组状态".to_string()),
                }
            }
        }
    };

    // Step 5: 若尚未拿到明确付费档位（ultra / ultra_lite / pro），补充探测 Google One 设置页
    let has_paid_plan = matches!(
        result.membership_plan.as_deref(),
        Some("ultra" | "ultra_lite" | "pro")
    );
    if !has_paid_plan {
        if let Ok(one_url) = build_authuser_url(GOOGLE_ONE_SETTINGS_BASE_URL, trimmed_email) {
            if let Ok((final_one_url, 200, one_html)) =
                fetch_html_page(&client, ua, &one_url, "访问 Google One 设置页").await
            {
                if let Some(plan) = parse_google_one_plan_from_html(&one_html, &final_one_url) {
                    result.membership_plan = Some(plan);
                    result.plan_source = Some("google_one".to_string());
                }
            }
        }
    }

    Ok(result)
}
