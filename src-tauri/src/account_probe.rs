//! 账号级自动探测调度器（四档权益 + 反重力健康/封禁 + Colab 剩余计算单元 + Flow 积分 + 家庭组/会员）
//!
//! 锁纪律：全程遵循「短锁读快照 -> 释放锁执行网络/浏览器 I/O -> 短锁写回结果」，绝不跨 await 持 DB 锁。

use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tauri::State;

use crate::ai_quota;
use crate::assets_db::{
    self, AccountAntigravityPatch, AccountColabPatch, AccountFlowPatch, AccountMembershipPatch,
    AccountProbeView,
};
use crate::browser;
use crate::browser_probe::{self, BrowserProbeCoordinator};
use crate::colab_probe;
use crate::cookie_session::CookieSession;
use crate::database::{self, Account, Database};
use crate::google_protocol::cookies::{
    has_valid_google_auth_cookies, read_firefox_profile_cookies, sanitize_and_dedupe_cookies,
    GoogleCookie,
};
use crate::google_protocol::{self, ProtocolError, ProtocolRuntimeConfig};
use crate::membership_probe::MembershipProbeResult;

fn default_scope() -> String {
    "all".to_string()
}

fn default_allow_browser_fallback() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountProbeOptions {
    /// membership 仅查 OAuth 权益；subscription 单独查订阅和家庭组，不包含在 all 中。
    #[serde(default = "default_scope")]
    pub scope: String,
    /// 未授权 Colab OAuth 时，是否允许降级使用账号独立浏览器无头兜底探测
    /// （单号默认 true；前端批量检测默认传 false 以零压力只跑纯 OAuth）
    #[serde(default = "default_allow_browser_fallback")]
    pub allow_browser_fallback: bool,
    /// 是否强制用 refresh_token 刷新 access_token（解决验证/解封后旧 token 缓存 403）
    #[serde(default)]
    pub force_refresh: bool,
    /// 是否执行 1-Token 推理验封预检；None 时默认读取 automation.enable_1token_preflight
    #[serde(default)]
    pub run_preflight: Option<bool>,
    /// 是否允许使用纯 HTTP 协议引擎（None 时读取 protocol.enabled，默认 true）
    #[serde(default)]
    pub allow_protocol: Option<bool>,
}

impl Default for AccountProbeOptions {
    fn default() -> Self {
        Self {
            scope: default_scope(),
            allow_browser_fallback: default_allow_browser_fallback(),
            force_refresh: false,
            run_preflight: None,
            allow_protocol: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountProbeRunResult {
    pub probe: AccountProbeView,
    pub account: Account,
    pub status_synced: bool,
    #[serde(default)]
    pub membership_refreshed: bool,
    #[serde(default)]
    pub entitlement_refreshed: bool,
    pub warnings: Vec<String>,
}

/// 单账号防重入守卫：避免对同一账号重复触发并发探测
pub struct AccountProbeInFlight {
    ids: Arc<Mutex<HashSet<i64>>>,
}

impl AccountProbeInFlight {
    pub fn new() -> Self {
        Self {
            ids: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn try_acquire(&self, account_id: i64) -> Result<InFlightGuard, String> {
        let mut guard = self.ids.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(account_id) {
            return Err("该账号正在检测中，请稍候".to_string());
        }
        Ok(InFlightGuard {
            account_id,
            ids: self.ids.clone(),
        })
    }
}

pub struct InFlightGuard {
    account_id: i64,
    ids: Arc<Mutex<HashSet<i64>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.ids.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&self.account_id);
    }
}

pub(crate) fn invalid_entitlement_auth(status: &str, reason: Option<&str>) -> bool {
    [Some(status), reason].into_iter().flatten().any(|value| {
        let code = value.trim();
        code.eq_ignore_ascii_case("token_revoked") || code.eq_ignore_ascii_case("OAUTH_CLIENT_MISMATCH")
    })
}

pub fn build_antigravity_patch_from_outcome(
    outcome: &ai_quota::CloudCodeProbeOutcome,
    source: &str,
) -> AccountAntigravityPatch {
    // 授权异常时只更新健康信息，不让响应附带的旧档位覆盖历史权益。
    let entitlement = Some(outcome).filter(|o| {
        !invalid_entitlement_auth(&o.health.status, o.health.reason_code.as_deref())
    });
    AccountAntigravityPatch {
        detected_status: entitlement.and_then(|o| o.detected_status.clone()),
        detected_tier_id: entitlement.and_then(|o| o.detected_tier_id.clone()),
        detected_tier_name: entitlement.and_then(|o| o.detected_tier_name.clone()),
        detected_credits: entitlement.and_then(|o| o.detected_credits),
        entitlement_source: entitlement.and_then(|o| o.detected_status.as_ref()).map(|_| source.to_string()),
        antigravity_status: outcome.health.status.clone(),
        antigravity_reason_code: outcome.health.reason_code.clone(),
        antigravity_message: outcome.health.message.clone(),
        antigravity_action_url: outcome.health.action_url.clone(),
        antigravity_checked_at: outcome.checked_at.clone(),
        preflight_status: outcome.preflight_status.clone(),
    }
}

const ERR_ACCOUNT_CHANGED_DURING_PROBE: &str =
    "检测期间该账号邮箱已变更或账号已删除，已放弃写入旧检测结果";

/// 检测结果没有写入的原因。写入成功时不返回。
#[derive(Debug)]
pub(crate) enum ProbeSkip {
    /// 授权已断开、重新授权或换绑，本次结果作废。
    AuthorizationChanged(String),
    /// 库中已有同源的更新结果，数据仍是新的。
    Superseded(String),
}

impl ProbeSkip {
    fn authorization_changed(label: &str) -> Self {
        Self::AuthorizationChanged(format!(
            "检测期间 {label} OAuth 已断开或变更，本次结果未写入，请重新检测"
        ))
    }

    fn superseded(label: &str) -> Self {
        Self::Superseded(format!("已有更新的 {label} 检测结果，已跳过写入本次结果"))
    }

    pub(crate) fn into_message(self) -> String {
        match self {
            Self::AuthorizationChanged(message) | Self::Superseded(message) => message,
        }
    }
}

const GEMINI_LABEL: &str = "Google / 反重力";
const INHERITED_LABEL: &str = "关联 AI 订阅的 Google";

/// 先于账号校验写回继承授权：即使账号改邮箱或删除，也不能丢掉订阅已轮换的令牌。
/// origin 保存补齐邮箱、发出请求之前的原始授权，不能从当前数据库反推。
pub(crate) fn persist_antigravity_probe(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    origin: &assets_db::GeminiRequestOrigin,
    updated_tokens: &ai_quota::StoredOAuthTokens,
    outcome: &ai_quota::CloudCodeProbeOutcome,
) -> Result<Option<ProbeSkip>, String> {
    let (origin, start) = match origin {
        assets_db::GeminiRequestOrigin::Own(own) => {
            return persist_own_probe(
                conn,
                account_id,
                expected_email,
                own,
                updated_tokens,
                &outcome.checked_at,
                outcome.usage.is_err(),
                GEMINI_LABEL,
                |tx| {
                    assets_db::save_account_antigravity_result(
                        tx,
                        account_id,
                        None,
                        &build_antigravity_patch_from_outcome(outcome, "cloud_code_oauth"),
                        outcome.usage.as_ref().err().map(String::as_str),
                    )?;
                    let _ = assets_db::sync_ai_subscriptions_from_account_probe(
                        tx,
                        account_id,
                        updated_tokens,
                        outcome.usage.as_ref().map_err(String::as_str),
                    );
                    Ok(())
                },
            );
        }
        assets_db::GeminiRequestOrigin::Inherited(origin, start) => (origin, start),
    };
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let saved = assets_db::save_ai_usage_result_if_token_unchanged(
        &tx,
        origin,
        "gemini",
        start,
        updated_tokens,
        outcome.usage.as_ref().map_err(String::as_str),
    )?;
    let (skip, recovered) = match saved {
        assets_db::AiUsageWrite::AuthorizationChanged => {
            (Some(ProbeSkip::authorization_changed(INHERITED_LABEL)), false)
        }
        assets_db::AiUsageWrite::Stale => (Some(ProbeSkip::superseded(GEMINI_LABEL)), false),
        assets_db::AiUsageWrite::Applied { recovered, .. } => (None, recovered),
    };
    if let Some(skip) = skip {
        tx.commit().map_err(|e| e.to_string())?;
        if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
            return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
        }
        return Ok(Some(skip));
    }
    let result = database::with_savepoint(&tx, || {
        persist_antigravity_probe_if_consistent(
            &tx,
            account_id,
            expected_email,
            origin.subscription_id,
            updated_tokens,
            outcome,
            recovered,
        )
    });
    // 即使账号已删除或改名导致联动失败，也应保留已验证归属的订阅轮换。
    tx.commit().map_err(|e| e.to_string())?;
    result
}

/// 在同一短事务内核对账号自有授权的归属、保存合法轮换并写入检测结果。
#[allow(clippy::too_many_arguments)]
fn persist_own_probe(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    origin: &assets_db::AccountOAuthOrigin,
    updated_tokens: &ai_quota::StoredOAuthTokens,
    checked_at: &str,
    failed: bool,
    label: &str,
    save_result: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<(), String>,
) -> Result<Option<ProbeSkip>, String> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let write = assets_db::save_account_oauth_rotation(
        &tx, origin, expected_email, updated_tokens, checked_at, failed,
    )?;
    let result = if !assets_db::verify_account_email_unchanged(&tx, account_id, expected_email)? {
        Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string())
    } else {
        match write {
            assets_db::AccountOAuthWrite::AuthorizationChanged => {
                Ok(Some(ProbeSkip::authorization_changed(label)))
            }
            assets_db::AccountOAuthWrite::Stale => Ok(Some(ProbeSkip::superseded(label))),
            assets_db::AccountOAuthWrite::Current => {
                database::with_savepoint(&tx, || save_result(&tx)).map(|_| None)
            }
        }
    };
    // 检测结果写入失败时也应保留已验证归属的轮换。
    tx.commit().map_err(|e| e.to_string())?;
    result
}

/// 在写回继承授权的 Antigravity 探测结果前执行状态一致性校验：
/// 1) 账号未被删除且邮箱未变更（防跨账号串号污染）；
/// 2) 继承自 AI 订阅的令牌不落入 account_probes.gemini_oauth_json，仅在源订阅仍连接时更新结果与订阅配额。
fn persist_antigravity_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    inherited_sub_id: i64,
    updated_tokens: &ai_quota::StoredOAuthTokens,
    outcome: &ai_quota::CloudCodeProbeOutcome,
    recovered: bool,
) -> Result<Option<ProbeSkip>, String> {
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }
    if !assets_db::is_ai_subscription_oauth_connected_for_email(
        conn,
        inherited_sub_id,
        expected_email,
    ) {
        return Ok(Some(ProbeSkip::authorization_changed(INHERITED_LABEL)));
    }

    let mut patch = build_antigravity_patch_from_outcome(outcome, "cloud_code_oauth");
    let Some(write_time) = assets_db::inherited_probe_write_time(
        conn, account_id, &patch.antigravity_checked_at, recovered,
    )?
    else {
        return Ok(Some(ProbeSkip::superseded(GEMINI_LABEL)));
    };
    patch.antigravity_checked_at = write_time;
    let err_opt = outcome.usage.as_ref().err().map(String::as_str);
    let _ = assets_db::save_account_antigravity_result(conn, account_id, None, &patch, err_opt)?;
    let usage_res_ref = match &outcome.usage {
        Ok(u) => Ok(u),
        Err(e) => Err(e.as_str()),
    };
    let _ = assets_db::sync_ai_subscriptions_from_account_probe(
        conn,
        account_id,
        updated_tokens,
        usage_res_ref,
    );
    Ok(None)
}

/// 在写回 Colab 探测结果前执行状态一致性校验（防邮箱变更串号污染 & 防旧授权覆盖新授权）。
/// own_oauth 为 None 表示结果来自网页会话，不涉及自有授权。
pub(crate) fn persist_colab_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    own_oauth: Option<(&assets_db::AccountOAuthOrigin, &ai_quota::StoredOAuthTokens)>,
    patch: &AccountColabPatch,
) -> Result<Option<ProbeSkip>, String> {
    if let Some((origin, updated_tokens)) = own_oauth {
        return persist_own_probe(
            conn,
            account_id,
            expected_email,
            origin,
            updated_tokens,
            &patch.colab_checked_at,
            patch.colab_error.is_some(),
            "Colab",
            |tx| assets_db::save_account_colab_result(tx, account_id, None, patch).map(|_| ()),
        );
    }
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }
    let _ = assets_db::save_account_colab_result(conn, account_id, None, patch)?;
    Ok(None)
}

/// 读取账号 Cookie 容器的详细结果：
/// - `session`：可用 Google 会话（若已标记为 `mismatch` 则强制为 `None`，防止串号请求）
/// - `source_path`：Cookie 来源目录（如 Firefox/Camoufox 配置目录）
/// - `runtime_config`：协议运行配置（代理/超时）
/// - `protocol_enabled`：全局 `protocol.enabled` 开关
/// - `is_mismatch`：本地 `account_cookies.status` 是否为 `mismatch`
/// - `is_previously_verified`：本地 `account_cookies` 是否曾通过核验（`status == "valid"` 且 `verified_email` 经 canonicalize 匹配目标邮箱）
#[derive(Default)]
pub(crate) struct LoadedAccountCookieContext {
    pub session: Option<CookieSession>,
    pub source_path: Option<String>,
    pub runtime_config: ProtocolRuntimeConfig,
    pub protocol_enabled: bool,
    pub is_mismatch: bool,
    pub is_previously_verified: bool,
}

/// 读取账号 Cookie 容器、来源路径、协议运行配置及全局 `protocol.enabled` 开关。
/// 若库中 `cookies_json` 为空或无效但记录了 Firefox/Camoufox `source_path`，会自动尝试只读提取。
/// 若本地状态已为 `mismatch`，绝不加载 CookieJar，防止误拿串号 Cookie 发请求。
pub(crate) fn load_account_cookie_jar_and_config(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
) -> Result<LoadedAccountCookieContext, String> {
    let settings = assets_db::get_protocol_settings(conn)?;
    let runtime_config = ProtocolRuntimeConfig {
        proxy_url: settings.proxy_url,
        timeout_secs: settings.request_timeout_sec,
        user_agent: None,
    };

    let stored_opt = assets_db::get_account_cookies(conn, account_id)?;
    let Some(stored) = stored_opt else {
        return Ok(LoadedAccountCookieContext {
            session: None,
            source_path: None,
            runtime_config,
            protocol_enabled: settings.enabled,
            is_mismatch: false,
            is_previously_verified: false,
        });
    };

    let source_path = stored
        .source_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if stored.status.eq_ignore_ascii_case("mismatch") {
        return Ok(LoadedAccountCookieContext {
            session: None,
            source_path,
            runtime_config,
            protocol_enabled: settings.enabled,
            is_mismatch: true,
            is_previously_verified: false,
        });
    }

    let expected_canon = browser_probe::canonicalize_google_email(expected_email);
    let is_previously_verified = stored.status.eq_ignore_ascii_case("valid")
        && !expected_canon.is_empty()
        && stored
            .verified_email
            .as_deref()
            .map(browser_probe::canonicalize_google_email)
            .is_some_and(|v| !v.is_empty() && v == expected_canon);

    let mut cookies: Vec<GoogleCookie> = if !stored.cookies_json.trim().is_empty() {
        serde_json::from_str::<Vec<GoogleCookie>>(&stored.cookies_json).unwrap_or_default()
    } else {
        Vec::new()
    };

    // 来源目录可能已换号，旧记录的核验结论不适用于重新读取的 Cookie
    let mut reloaded_from_firefox = false;
    if cookies.is_empty() {
        if let Some(ref src_path) = source_path {
            if let Ok(ff_cookies) = read_firefox_profile_cookies(Path::new(src_path)) {
                cookies = ff_cookies;
                reloaded_from_firefox = true;
            }
        }
    }

    let cleaned = sanitize_and_dedupe_cookies(cookies);
    let session = has_valid_google_auth_cookies(&cleaned)
        .then(|| CookieSession::new(&stored, expected_email, cleaned, reloaded_from_firefox));

    Ok(LoadedAccountCookieContext {
        session,
        source_path,
        runtime_config,
        protocol_enabled: settings.enabled,
        is_mismatch: false,
        is_previously_verified: is_previously_verified && !reloaded_from_firefox,
    })
}

/// 在写回 Google Flow 积分探测结果前执行账号邮箱一致性校验。
pub(crate) fn persist_flow_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    patch: &AccountFlowPatch,
) -> Result<Option<String>, String> {
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }
    let _ = assets_db::save_account_flow_result(conn, account_id, patch)?;
    Ok(None)
}

/// 各探测入口共享的写入条件。家庭组页面未能解析时，仍可保存本人 Google One 的独立证据。
pub(crate) fn membership_patch(
    result: &MembershipProbeResult,
) -> Option<AccountMembershipPatch> {
    let (family_role, family_member_count) = match result.family_status.as_str() {
        "in_family" | "solo" | "pending_invitation" => {
            (result.family_role.clone(), result.family_member_count)
        }
        "error" => (None, None),
        _ => return None, // 未登录或非预期状态禁止写入
    };
    let text = |value: &Option<String>| AccountMembershipPatch::membership_text(value).map(str::to_owned);
    let patch = AccountMembershipPatch {
        membership_plan: text(&result.membership_plan),
        membership_expires_on: text(&result.membership_expires_on),
        membership_renews_on: text(&result.membership_renews_on),
        membership_channel: text(&result.membership_channel),
        membership_auto_renew: result.membership_auto_renew,
        family_role,
        family_member_count,
        checked_at: result.checked_at.clone(),
    };
    (patch.family_role.is_some() || patch.has_membership()).then_some(patch)
}

/// 写回家庭组与 Google One 会员探测结果前执行账号邮箱一致性校验。
pub(crate) fn persist_membership_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    result: &MembershipProbeResult,
) -> Result<(Option<AccountProbeView>, Option<String>), String> {
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }

    let Some(patch) = membership_patch(result) else {
        return Ok((
            None,
            Some("未取得有效的家庭组或会员信息，保留上次检测结果".to_string()),
        ));
    };

    let saved = assets_db::save_account_membership_result(conn, account_id, &patch)?;
    let has_membership = patch.has_membership();
    let warning = if patch.membership_plan.is_some() {
        None
    } else if has_membership {
        Some("已获取部分订阅信息，未识别到 Google One 当前订阅方案".to_string())
    } else {
        Some("仅获取到家庭组信息，保留上次会员检测结果".to_string())
    };
    Ok((has_membership.then_some(saved), warning))
}

pub async fn probe_single_account(
    db: &State<'_, Database>,
    in_flight: &State<'_, AccountProbeInFlight>,
    browser_coord: &State<'_, BrowserProbeCoordinator>,
    account_id: i64,
    options: AccountProbeOptions,
) -> Result<AccountProbeRunResult, String> {
    let _guard = in_flight.try_acquire(account_id)?;
    let scope = options.scope.trim().to_ascii_lowercase();
    let entitlement_only = scope == "membership";
    let oauth_only = entitlement_only || scope == "antigravity";
    let run_antigravity = oauth_only || matches!(scope.as_str(), "" | "all");
    let run_colab = matches!(scope.as_str(), "" | "all" | "colab");
    let run_flow = matches!(scope.as_str(), "" | "all" | "flow");
    let run_membership = scope == "subscription";
    if !run_antigravity && !run_colab && !run_flow && !run_membership {
        return Err(
            "不支持的检测范围，仅允许 all / antigravity / colab / flow / membership / subscription".to_string(),
        );
    }

    // 1. 短锁读取账号、OAuth 令牌、协议 Cookie 与浏览器设置快照
    let (
        account_before,
        gemini_tokens_opt,
        gemini_override,
        colab_tokens_opt,
        colab_override,
        browser_settings,
        effective_run_preflight,
        prev_agy_status,
        prev_colab_has_error,
        cookie_ctx,
    ) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let acc = database::get_account_by_id(&conn, account_id)?;
        let prev_probe = assets_db::get_probe_snapshot(&conn, account_id, !oauth_only).ok();
        let prev_status = prev_probe.as_ref().map(|p| p.antigravity_status.clone());
        let prev_col_err = prev_probe
            .as_ref()
            .and_then(|p| p.colab_error.as_deref())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let gem_tok = if run_antigravity {
            assets_db::resolve_account_gemini_request(&conn, account_id)?
        } else {
            None
        };
        let gem_ov = if run_antigravity {
            ai_quota::load_gemini_oauth_override(&conn)
        } else {
            None
        };
        let col_tok = if run_colab {
            assets_db::resolve_account_colab_request(&conn, account_id)?
        } else {
            None
        };
        let col_ov = if run_colab {
            colab_probe::load_colab_oauth_override(&conn)
        } else {
            None
        };
        let b_settings = if run_colab && options.allow_browser_fallback {
            browser::BrowserSettings {
                browser_path: database::get_setting(&conn, browser::SETTING_BROWSER_PATH)?,
                profiles_root: database::get_setting(&conn, browser::SETTING_PROFILES_ROOT)?,
            }
        } else {
            browser::BrowserSettings::default()
        };
        let run_pf = run_antigravity && !entitlement_only && options.run_preflight.unwrap_or_else(|| {
            assets_db::get_automation_settings(&conn)
                .map(|s| s.enable_preflight)
                .unwrap_or(true)
        });
        let loaded_cookie_ctx = if oauth_only {
            LoadedAccountCookieContext::default()
        } else {
            load_account_cookie_jar_and_config(&conn, account_id, &acc.email)?
        };
        (
            acc,
            gem_tok,
            gem_ov,
            col_tok,
            col_ov,
            b_settings,
            run_pf,
            prev_status,
            prev_col_err,
            loaded_cookie_ctx,
        )
    };
    let LoadedAccountCookieContext {
        session: cookie_session_opt,
        source_path: _cookie_source_path,
        runtime_config: proto_config,
        protocol_enabled,
        is_mismatch: stored_cookie_is_mismatch,
        is_previously_verified: stored_cookie_is_previously_verified,
    } = cookie_ctx;

    // 解耦 Antigravity 与 Colab 的强刷策略：各自仅按自身历史异常态触发强刷，避免互相牵连导致无谓刷新或漏刷
    let agy_force_refresh = options.force_refresh
        || matches!(
            prev_agy_status.as_deref(),
            Some("verify_required" | "banned" | "error" | "token_revoked" | "ineligible")
        );
    let colab_force_refresh = options.force_refresh || prev_colab_has_error;
    let effective_allow_protocol = options.allow_protocol.unwrap_or(protocol_enabled);

    let mut warnings: Vec<String> = Vec::new();
    let old_status = account_before.status.clone();
    let mut saved_entitlement = None;

    // 阶段 A：执行 Antigravity / 账号权益探测（纯后台 HTTP OAuth + 可选 1-Token 预检）
    if run_antigravity {
        if let Some((mut tokens, origin)) = gemini_tokens_opt {
            if tokens.email.is_none() {
                tokens.email = Some(account_before.email.clone());
            }
            let (updated_tokens, outcome) = ai_quota::fetch_gemini_cloud_code_with_options(
                tokens,
                gemini_override.as_ref(),
                agy_force_refresh,
                effective_run_preflight,
            )
            .await;

            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if let Some(skip_warn) = persist_antigravity_probe(
                &conn,
                account_id,
                &account_before.email,
                &origin,
                &updated_tokens,
                &outcome,
            )? {
                warnings.push(skip_warn.into_message());
            } else if outcome.detected_status.is_some() {
                let mut saved = build_antigravity_patch_from_outcome(&outcome, "cloud_code_oauth");
                // 实际写入的时间可能沿用库中较晚的失败记录。
                if let Some(at) = assets_db::get_probe_snapshot(&conn, account_id, false)?
                    .antigravity_checked_at
                {
                    saved.antigravity_checked_at = at;
                }
                saved_entitlement = Some(saved);
            } else if entitlement_only {
                warnings.push("本次未取得有效的 Cloud Code 权益等级，请检查反重力 OAuth 授权；历史等级未更新".to_string());
            }
        } else {
            warnings.push(
                "未绑定 Google / 反重力 OAuth，跳过权益与反重力封禁检测（请先点击账号检测弹窗完成授权）"
                    .to_string(),
            );
        }
    }

    if oauth_only {
        return finish_probe(db, account_id, &old_status, saved_entitlement, None, warnings, false);
    }

    // 阶段 B：协议会话预校验（仅用于 colab / flow / subscription）
    let need_protocol_session =
        (run_colab && colab_tokens_opt.is_none()) || run_flow || run_membership;
    let mut protocol_session_valid = false;
    let mut protocol_session_reason: Option<String> = None;
    let mut protocol_session_poisoned = false;
    // 检测期间库中 Cookie 已被换掉时，本次的登录失败结论与现有会话无关，不得落库
    let mut superseded = false;

    if effective_allow_protocol && need_protocol_session {
        if stored_cookie_is_mismatch {
            protocol_session_valid = false;
            protocol_session_poisoned = true;
            let detail = "本地协议 Cookie 已标记为账号不匹配（mismatch），已拒绝加载以防串号，请重新导入对应账号的 Cookie 或使用独立浏览器重新登录".to_string();
            protocol_session_reason = Some(detail.clone());
            warnings.push(detail);
        } else if let Some(ref session) = cookie_session_opt {
            {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                session.require_current(&conn)?;
            }
            let verify_res = google_protocol::session::verify_google_session(
                session.jar(),
                &account_before.email,
                &proto_config,
            )
            .await;
            let now_ts = Utc::now().to_rfc3339();

            match verify_res {
                Ok(res) => {
                    protocol_session_valid = true;
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    session.record_verified(
                        &conn,
                        res.verified_email.as_deref().filter(|_| res.ok),
                        &res.checked_at,
                    )?;
                }
                Err(ProtocolError::AccountMismatch(msg)) => {
                    protocol_session_valid = false;
                    protocol_session_poisoned = true;
                    let detail = format!("协议 Cookie 账号不匹配（已中止协议探测以防串号）：{}", msg);
                    protocol_session_reason = Some(detail.clone());
                    warnings.push(detail);
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    superseded = !session.record_failure(&conn, "mismatch", None, &now_ts)?;
                }
                Err(ProtocolError::ReauthRequired(msg)) => {
                    protocol_session_valid = false;
                    protocol_session_poisoned = true;
                    let detail = format!("Google 要求重新验证身份（RAPT）：{}", msg);
                    protocol_session_reason = Some(detail.clone());
                    warnings.push(detail);
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    superseded = !session.record_failure(&conn, "reauth_required", None, &now_ts)?;
                }
                Err(ProtocolError::Unauthenticated(msg)) | Err(ProtocolError::NoCookies(msg)) => {
                    protocol_session_valid = false;
                    protocol_session_poisoned = true;
                    let detail = format!("Google 协议会话未登录或 Cookie 已失效：{}", msg);
                    protocol_session_reason = Some(detail.clone());
                    warnings.push(detail);
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    superseded = !session.record_failure(&conn, "expired", None, &now_ts)?;
                }
                Err(err) => {
                    // 网络抖动、限流或解析异常：
                    // 仅当本地 Cookie 曾通过归属核验（status == "valid" 且 verified_email 匹配当前邮箱）才容错继续；
                    // 否则 fail-closed，绝不拿未验过归属的 Cookie 去打 Colab/Flow/Membership
                    if stored_cookie_is_previously_verified {
                        protocol_session_valid = true;
                        warnings.push(format!(
                            "Google 协议会话预校验异常（本地 Cookie 曾验证归属，继续容错尝试单项探测）：{}",
                            err
                        ));
                    } else {
                        protocol_session_valid = false;
                        let detail = format!(
                            "Google 协议会话预校验异常，且本地 Cookie 尚未验证归属（已按安全策略中止协议探测）：{}",
                            err
                        );
                        protocol_session_reason = Some(detail.clone());
                        warnings.push(detail);
                    }
                }
            }
        }
    }

    // 阶段 C：Colab 剩余计算单元三级链路（OAuth 优先 -> 纯协议 Cookie -> 可选独立浏览器兜底）
    if run_colab {
        let checked_at = Utc::now().to_rfc3339();
        if let Some((tokens, colab_origin)) = colab_tokens_opt {
            // 链路 1：Colab OAuth
            let (updated_tokens, res) = colab_probe::fetch_colab_usage_oauth_with_options(
                tokens,
                colab_override.as_ref(),
                colab_force_refresh,
            )
            .await;
            let patch = match res {
                Ok(r) => AccountColabPatch {
                    colab_compute_units: r.compute_units,
                    colab_consumption_rate: r.consumption_rate,
                    colab_tier: r.subscription_tier,
                    colab_source: Some(r.source),
                    colab_error: None,
                    colab_checked_at: r.checked_at,
                    clear_balance_on_error: false,
                },
                Err(err) => {
                    warnings.push(format!("Colab OAuth 查询失败：{}", err));
                    AccountColabPatch {
                        colab_compute_units: None,
                        colab_consumption_rate: None,
                        colab_tier: None,
                        colab_source: Some("colab_oauth".to_string()),
                        colab_error: Some(err),
                        colab_checked_at: checked_at,
                        clear_balance_on_error: false,
                    }
                }
            };
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if let Some(skip_warn) = persist_colab_probe_if_consistent(
                &conn,
                account_id,
                &account_before.email,
                Some((&colab_origin, &updated_tokens)),
                &patch,
            )? {
                warnings.push(skip_warn.into_message());
            }
        } else {
            let mut colab_completed = false;

            // 链路 2：纯协议 Cookie 直连
            if effective_allow_protocol && protocol_session_valid {
                if let Some(ref session) = cookie_session_opt {
                    let proto_res = google_protocol::colab::probe_colab_ccu(
                        session.jar(),
                        Some(&account_before.email),
                        &proto_config,
                    )
                    .await;
                    let proto_checked_at = Utc::now().to_rfc3339();

                    match proto_res {
                        Ok(r) => {
                            let patch = AccountColabPatch {
                                colab_compute_units: r.compute_units,
                                colab_consumption_rate: r.consumption_rate,
                                colab_tier: r.subscription_tier,
                                colab_source: Some("protocol_cookie".to_string()),
                                colab_error: None,
                                colab_checked_at: r.checked_at,
                                clear_balance_on_error: false,
                            };
                            let conn = db.0.lock().map_err(|e| e.to_string())?;
                            session.require_current(&conn)?;
                            if let Some(skip_warn) = persist_colab_probe_if_consistent(
                                &conn,
                                account_id,
                                &account_before.email,
                                None,
                                &patch,
                            )? {
                                warnings.push(skip_warn.into_message());
                            }
                            colab_completed = true;
                        }
                        Err(err) if err.is_login_error() => {
                            protocol_session_poisoned = true;
                            let err_msg = err.to_user_message();
                            let status_str = match &err {
                                ProtocolError::AccountMismatch(_) => "mismatch",
                                ProtocolError::ReauthRequired(_) => "reauth_required",
                                _ => "expired",
                            };
                            {
                                let conn = db.0.lock().map_err(|e| e.to_string())?;
                                superseded = !session.record_failure(
                                    &conn,
                                    status_str,
                                    None,
                                    &proto_checked_at,
                                )?;
                            }
                            if options.allow_browser_fallback {
                                warnings.push(format!(
                                    "Colab 纯协议登录态失效（{}），自动降级使用浏览器兜底探测",
                                    err_msg
                                ));
                            } else {
                                warnings.push(format!("Colab 纯协议查询失败：{}", err_msg));
                                let patch = AccountColabPatch {
                                    colab_compute_units: None,
                                    colab_consumption_rate: None,
                                    colab_tier: None,
                                    colab_source: Some("protocol_cookie".to_string()),
                                    colab_error: Some(err_msg),
                                    colab_checked_at: proto_checked_at,
                                    clear_balance_on_error: false,
                                };
                                if !superseded {
                                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                                    if let Some(skip_warn) = persist_colab_probe_if_consistent(
                                        &conn,
                                        account_id,
                                        &account_before.email,
                                        None,
                                        &patch,
                                    )? {
                                        warnings.push(skip_warn.into_message());
                                    }
                                }
                                colab_completed = true;
                            }
                        }
                        Err(err) => {
                            let err_msg = err.to_user_message();
                            warnings.push(format!("Colab 纯协议查询失败：{}", err_msg));
                            let patch = AccountColabPatch {
                                colab_compute_units: None,
                                colab_consumption_rate: None,
                                colab_tier: None,
                                colab_source: Some("protocol_cookie".to_string()),
                                colab_error: Some(err_msg),
                                colab_checked_at: proto_checked_at,
                                clear_balance_on_error: false,
                            };
                            let conn = db.0.lock().map_err(|e| e.to_string())?;
                            session.require_current(&conn)?;
                            if let Some(skip_warn) = persist_colab_probe_if_consistent(
                                &conn,
                                account_id,
                                &account_before.email,
                                None,
                                &patch,
                            )? {
                                warnings.push(skip_warn.into_message());
                            }
                            colab_completed = true;
                        }
                    }
                }
            }

            // 链路 3：独立浏览器无头兜底
            if !colab_completed {
                if options.allow_browser_fallback {
                    let effective_browser = browser::effective_browser(&browser_settings);
                    let profiles_root = browser::profiles_root(&browser_settings);
                    let res = browser_probe::probe_colab_via_browser(
                        browser_coord,
                        effective_browser.as_deref(),
                        &profiles_root,
                        &account_before.email,
                    )
                    .await;
                    let patch = match res {
                        Ok(r) => AccountColabPatch {
                            colab_compute_units: r.compute_units,
                            colab_consumption_rate: r.consumption_rate,
                            colab_tier: r.subscription_tier,
                            colab_source: Some(r.source),
                            colab_error: None,
                            colab_checked_at: r.checked_at,
                            clear_balance_on_error: false,
                        },
                        Err(err) => {
                            warnings.push(format!("Colab 浏览器兜底失败：{}", err));
                            AccountColabPatch {
                                colab_compute_units: None,
                                colab_consumption_rate: None,
                                colab_tier: None,
                                colab_source: Some("browser_probe".to_string()),
                                colab_error: Some(err),
                                colab_checked_at: checked_at,
                                clear_balance_on_error: false,
                            }
                        }
                    };
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    if let Some(skip_warn) = persist_colab_probe_if_consistent(
                        &conn,
                        account_id,
                        &account_before.email,
                        None,
                        &patch,
                    )? {
                        warnings.push(skip_warn.into_message());
                    }
                } else {
                    warnings.push(
                        "COLAB_OAUTH_REQUIRED:该账号未授权 Colab OAuth，批量纯 OAuth 模式已跳过无头浏览器兜底（可授权 Colab OAuth 或导入账号 Cookie 走纯协议探测）"
                            .to_string(),
                    );
                }
            }
        }
    }

    // 阶段 D：Google Flow 积分纯协议探测
    if run_flow {
        let checked_at = Utc::now().to_rfc3339();
        if effective_allow_protocol && protocol_session_valid {
            if let Some(ref session) = cookie_session_opt {
                let mut flow_login_failed = false;
                let flow_res =
                    google_protocol::flow::probe_flow_credits(session.jar(), &proto_config).await;
                let patch = match flow_res {
                    Ok(r) => {
                        warnings.extend(r.error.clone());
                        AccountFlowPatch {
                            flow_credits: r.credits,
                            flow_subscription_credits: r.subscription_credits,
                            flow_topup_credits: r.top_up_credits,
                            flow_paygate_tier: r.user_paygate_tier,
                            flow_sku: r.sku,
                            flow_service_tier: r.service_tier,
                            flow_refresh_time: r.refresh_time,
                            flow_status: Some(r.state),
                            flow_error: r.error,
                            flow_checked_at: r.checked_at,
                            clear_credits_on_error: false,
                        }
                    }
                    Err(err) => {
                        let is_unauth = matches!(
                            err,
                            ProtocolError::Unauthenticated(_)
                                | ProtocolError::NoCookies(_)
                                | ProtocolError::ReauthRequired(_)
                                | ProtocolError::AccountMismatch(_)
                        );
                        if is_unauth {
                            protocol_session_poisoned = true;
                        }
                        let err_msg = err.to_user_message();
                        warnings.push(format!("Google Flow 积分探测失败：{}", err_msg));
                        if is_unauth {
                            let status_str = match &err {
                                ProtocolError::AccountMismatch(_) => "mismatch",
                                ProtocolError::ReauthRequired(_) => "reauth_required",
                                _ => "expired",
                            };
                            let conn = db.0.lock().map_err(|e| e.to_string())?;
                            superseded =
                                !session.record_failure(&conn, status_str, None, &checked_at)?;
                            flow_login_failed = true;
                        }
                        AccountFlowPatch {
                            flow_credits: None,
                            flow_subscription_credits: None,
                            flow_topup_credits: None,
                            flow_paygate_tier: None,
                            flow_sku: None,
                            flow_service_tier: None,
                            flow_refresh_time: None,
                            flow_status: Some(
                                if is_unauth {
                                    "unauthenticated"
                                } else {
                                    "error"
                                }
                                .to_string(),
                            ),
                            flow_error: Some(err_msg),
                            flow_checked_at: checked_at,
                            clear_credits_on_error: false,
                        }
                    }
                };
                if !(flow_login_failed && superseded) {
                    let conn = db.0.lock().map_err(|e| e.to_string())?;
                    session.require_current(&conn)?;
                    if let Some(skip_warn) = persist_flow_probe_if_consistent(
                        &conn,
                        account_id,
                        &account_before.email,
                        &patch,
                    )? {
                        warnings.push(skip_warn);
                    }
                }
            }
        } else if scope == "flow" {
            let reason = if !effective_allow_protocol {
                "已关闭纯 HTTP 协议探测开关，无法执行 Google Flow 积分探测".to_string()
            } else if let Some(ref session_err) = protocol_session_reason {
                session_err.clone()
            } else {
                "缺少有效的 Google 登录 Cookie，无法执行 Google Flow 积分探测（请先导入 Cookie 或从独立浏览器提取）"
                    .to_string()
            };
            warnings.push(reason.clone());
            let patch = AccountFlowPatch {
                flow_credits: None,
                flow_subscription_credits: None,
                flow_topup_credits: None,
                flow_paygate_tier: None,
                flow_sku: None,
                flow_service_tier: None,
                flow_refresh_time: None,
                flow_status: Some("unauthenticated".to_string()),
                flow_error: Some(reason),
                flow_checked_at: checked_at,
                clear_credits_on_error: false,
            };
            if !superseded {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if let Some(skip_warn) = persist_flow_probe_if_consistent(
                    &conn,
                    account_id,
                    &account_before.email,
                    &patch,
                )? {
                    warnings.push(skip_warn);
                }
            }
        }
    }

    // 阶段 E：家庭组 & Google One 会员纯协议探测
    let mut saved_membership = None;
    if run_membership {
        if effective_allow_protocol && protocol_session_valid {
            if let Some(ref session) = cookie_session_opt {
                let mem_res = google_protocol::membership::probe_membership(
                    session.jar(),
                    &account_before.email,
                    &proto_config,
                )
                .await;
                let checked_at = Utc::now().to_rfc3339();
                match mem_res {
                    Ok(res) => {
                        if let Some(ref err_msg) = res.error {
                            if !err_msg.trim().is_empty() {
                                warnings.push(format!("家庭组/会员纯协议探测告警：{}", err_msg));
                            }
                        }
                        let conn = db.0.lock().map_err(|e| e.to_string())?;
                        session.require_current(&conn)?;
                        let (saved, warning) = persist_membership_probe_if_consistent(
                            &conn,
                            account_id,
                            &account_before.email,
                            &res,
                        )?;
                        saved_membership = saved;
                        if let Some(skip_warn) = warning {
                            warnings.push(skip_warn);
                        }
                    }
                    Err(err) => {
                        let status_to_mark = match &err {
                            ProtocolError::ReauthRequired(_) => Some("reauth_required"),
                            ProtocolError::AccountMismatch(_) => Some("mismatch"),
                            ProtocolError::Unauthenticated(_) | ProtocolError::NoCookies(_) => {
                                Some("expired")
                            }
                            _ => None,
                        };
                        warnings.push(format!("家庭组/会员纯协议探测失败：{}", err));
                        if let Some(status_str) = status_to_mark {
                            protocol_session_poisoned = true;
                            let conn = db.0.lock().map_err(|e| e.to_string())?;
                            superseded =
                                !session.record_failure(&conn, status_str, None, &checked_at)?;
                        }
                    }
                }
            }
        } else {
            let reason = if !effective_allow_protocol {
                "已关闭纯 HTTP 协议探测开关，无法执行家庭组与会员纯协议探测".to_string()
            } else if let Some(ref session_err) = protocol_session_reason {
                session_err.clone()
            } else {
                "缺少有效的 Google 登录 Cookie，无法执行家庭组与会员纯协议探测（请先导入 Cookie 或从独立浏览器提取）"
                    .to_string()
            };
            warnings.push(reason);
        }
    }

    // 阶段 F：仅当会话有效且未触发串号/登录失效时，短锁回写被 Set-Cookie 刷新的 Cookie 快照
    if protocol_session_valid && !protocol_session_poisoned {
        if let Some(ref session) = cookie_session_opt {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if let Err(err) = session.record_refreshed(&conn) {
                warnings.push(format!("回写刷新后的 Cookie 失败：{}", err));
            }
        }
    }

    if superseded {
        warnings.push("检测期间该账号的 Cookie 已被更换或清除，本次登录失败结论未写入".to_string());
    }

    finish_probe(db, account_id, &old_status, saved_entitlement, saved_membership, warnings, true)
}

fn finish_probe(
    db: &State<'_, Database>,
    account_id: i64,
    old_status: &str,
    saved_entitlement: Option<AccountAntigravityPatch>,
    saved_membership: Option<AccountProbeView>,
    mut warnings: Vec<String>,
    include_cookie_summary: bool,
) -> Result<AccountProbeRunResult, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let account_after = database::get_account_by_id(&conn, account_id)?;
    let probe = assets_db::get_probe_snapshot(&conn, account_id, include_cookie_summary)?;
    let status_synced = account_after.status != old_status;
    // 仅核对实际写入的 OAuth 响应；健康状态、旧档位都不能证明本次刷新。
    let entitlement_refreshed = saved_entitlement.as_ref().is_some_and(|saved| {
        probe.has_gemini_oauth
            && !invalid_entitlement_auth(
                &probe.antigravity_status,
                probe.antigravity_reason_code.as_deref(),
            )
            && probe.detected_status.is_some()
            && saved.detected_status == probe.detected_status
            && saved.entitlement_source == probe.entitlement_source
            && saved.detected_tier_id == probe.detected_tier_id
            && saved.detected_tier_name == probe.detected_tier_name
            && saved.detected_credits == probe.detected_credits
            && probe.antigravity_checked_at.as_ref() == Some(&saved.antigravity_checked_at)
    });
    if saved_entitlement.is_some() && !entitlement_refreshed {
        warnings.push("本次 OAuth 权益与最终快照不一致，未确认等级刷新".to_string());
    }
    // 写入与最终读取之间已释放数据库锁，只核对本次写入的会员快照。
    let membership_refreshed = saved_membership.is_some_and(|saved| {
        saved.account_id == probe.account_id
            && saved.membership_checked_at == probe.membership_checked_at
            && saved.membership_plan == probe.membership_plan
            && saved.membership_expires_on == probe.membership_expires_on
            && saved.membership_renews_on == probe.membership_renews_on
            && saved.membership_channel == probe.membership_channel
            && saved.membership_auto_renew == probe.membership_auto_renew
    });

    Ok(AccountProbeRunResult {
        probe,
        account: account_after,
        status_synced,
        entitlement_refreshed,
        membership_refreshed,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_token(email: &str) -> ai_quota::StoredOAuthTokens {
        ai_quota::StoredOAuthTokens {
            access_token: "acc-tok".to_string(),
            refresh_token: Some("ref-tok".to_string()),
            id_token: None,
            token_expires_at: "2030-01-01T00:00:00Z".to_string(),
            account_id: "sub-id".to_string(),
            email: Some(email.to_string()),
            plan: Some("Google AI Ultra".to_string()),
            oauth_client_id: Some("cid".to_string()),
            project_id: None,
            is_gcp_tos: None,
        }
    }

    fn sample_outcome(status: &str) -> ai_quota::CloudCodeProbeOutcome {
        ai_quota::CloudCodeProbeOutcome {
            usage: Ok(ai_quota::NormalizedUsage {
                source: "oauth".to_string(),
                scope: "cloud_code".to_string(),
                scope_note: String::new(),
                plan: Some("Google AI Ultra".to_string()),
                status: "available".to_string(),
                unavailable_reason: None,
                checked_at: "2026-12-12T00:00:00Z".to_string(),
                windows: vec![],
            }),
            detected_status: Some(status.to_string()),
            detected_tier_id: Some("g1-ultra-tier".to_string()),
            detected_tier_name: Some("Google AI Ultra".to_string()),
            detected_credits: Some(25000.0),
            health: ai_quota::AntigravityHealth {
                status: "normal".to_string(),
                reason_code: None,
                message: None,
                action_url: None,
            },
            preflight_status: None,
            checked_at: "2026-12-12T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn test_persist_probe_guards_email_change_disconnect_and_inherited_tokens() {
        let tmp = tempfile::tempdir().unwrap();
        let conn = database::init_database_at_for_test(
            &tmp.path().join("data.db"),
            &tmp.path().join("backups"),
        )
        .unwrap();

        let acc = database::create_account(
            &conn,
            &database::AccountInput {
                email: "old@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: Some("inactive".to_string()),
            },
        )
        .unwrap();

        let tok = sample_token("old@gmail.com");
        assets_db::save_account_oauth_tokens(&conn, acc.id, "gemini", &tok).unwrap();
        assets_db::save_account_oauth_tokens(&conn, acc.id, "colab", &tok).unwrap();

        let (_, own_g) = assets_db::resolve_account_gemini_request(&conn, acc.id).unwrap().unwrap();
        let (_, own_c) = assets_db::resolve_account_colab_request(&conn, acc.id).unwrap().unwrap();

        // 1. 探测期间断开 OAuth：写回必须跳过，绝不复活已断开的 Gemini / Colab 令牌
        assets_db::disconnect_account_oauth(&conn, acc.id, "gemini").unwrap();
        let warn_g = persist_antigravity_probe(
            &conn,
            acc.id,
            "old@gmail.com",
            &own_g,
            &tok,
            &sample_outcome("ultra"),
        )
        .unwrap();
        assert!(warn_g.is_some());
        let p_after_g = assets_db::get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(!p_after_g.has_gemini_oauth);
        assert_eq!(database::get_account_by_id(&conn, acc.id).unwrap().status, "inactive");

        assets_db::disconnect_account_oauth(&conn, acc.id, "colab").unwrap();
        let colab_patch = AccountColabPatch {
            colab_compute_units: Some(88.0),
            colab_consumption_rate: Some(1.0),
            colab_tier: Some("PRO".to_string()),
            colab_source: Some("colab_oauth".to_string()),
            colab_error: None,
            colab_checked_at: "2026-12-12T00:00:00Z".to_string(),
            clear_balance_on_error: false,
        };
        let warn_c = persist_colab_probe_if_consistent(
            &conn,
            acc.id,
            "old@gmail.com",
            Some((&own_c, &tok)),
            &colab_patch,
        )
        .unwrap();
        assert!(warn_c.is_some());
        let p_after_c = assets_db::get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(!p_after_c.has_colab_oauth);
        assert_eq!(p_after_c.colab_compute_units, None);

        // 2. 继承 AI 订阅令牌探测写回：不落入 account_probes.gemini_oauth_json，订阅断开后账号立即可见未绑定
        let sub = assets_db::create_ai_subscription(
            &conn,
            &assets_db::AiSubscriptionInput {
                name: "Inherited Sub".to_string(),
                provider: "Google".to_string(),
                plan: None,
                account_email: Some("old@gmail.com".to_string()),
                key_hint: None,
                billing_amount: None,
                billing_currency: None,
                billing_cycle: None,
                renews_at: None,
                google_account_id: Some(acc.id),
                payment_card_id: None,
                oauth_provider: Some("gemini".to_string()),
                tags: None,
                notes: None,
            },
        )
        .unwrap();
        assets_db::save_ai_oauth_tokens(&conn, sub.id, "gemini", &tok).unwrap();

        let warn_inh = persist_antigravity_probe_if_consistent(
            &conn,
            acc.id,
            "old@gmail.com",
            sub.id,
            &tok,
            &sample_outcome("pro"),
            false,
        )
        .unwrap();
        assert!(warn_inh.is_none());
        let p_inh = assets_db::get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(p_inh.has_gemini_oauth);
        assert!(p_inh.gemini_oauth_inherited);
        assert!(!assets_db::has_own_account_oauth_token(&conn, acc.id, "gemini"));

        assets_db::disconnect_ai_oauth(&conn, sub.id).unwrap();
        let p_sub_disc = assets_db::get_account_probe_by_id(&conn, acc.id).unwrap();
        assert!(!p_sub_disc.has_gemini_oauth);

        // 3. 探测期间修改账号邮箱：必须拒绝写回，绝不跨账号串号污染新邮箱状态或 Colab CU
        database::update_account(
            &conn,
            acc.id,
            &database::AccountInput {
                email: "new-user@gmail.com".to_string(),
                password: "pw".to_string(),
                recovery: None,
                phone: None,
                secret: None,
                sms_url: None,
                reg_year: None,
                country: None,
                group_name: None,
                remark: None,
                status: Some("inactive".to_string()),
            },
        )
        .unwrap();
        assert!(persist_antigravity_probe(
            &conn,
            acc.id,
            "old@gmail.com",
            &own_g,
            &tok,
            &sample_outcome("ultra"),
        )
        .is_err());
        assert!(persist_colab_probe_if_consistent(
            &conn,
            acc.id,
            "old@gmail.com",
            None,
            &colab_patch,
        )
        .is_err());
        let acc_new = database::get_account_by_id(&conn, acc.id).unwrap();
        assert_eq!(acc_new.status, "inactive");
        let p_new = assets_db::get_account_probe_by_id(&conn, acc.id).unwrap();
        assert_eq!(p_new.antigravity_status, "unknown");
        assert_eq!(p_new.colab_compute_units, None);
    }
}
