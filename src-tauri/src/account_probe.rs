//! 账号级自动探测调度器（四档权益 + 反重力健康/封禁 + Colab 剩余计算单元）
//!
//! 锁纪律：全程遵循「短锁读快照 -> 释放锁执行网络/浏览器 I/O -> 短锁写回结果」，绝不跨 await 持 DB 锁。

use chrono::Utc;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tauri::State;

use crate::ai_quota;
use crate::assets_db::{
    self, AccountAntigravityPatch, AccountColabPatch, AccountProbeView,
};
use crate::browser;
use crate::browser_probe::{self, BrowserProbeCoordinator};
use crate::colab_probe;
use crate::database::{self, Account, Database};

fn default_scope() -> String {
    "all".to_string()
}

fn default_allow_browser_fallback() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountProbeOptions {
    /// "all" | "antigravity" | "colab"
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
}

impl Default for AccountProbeOptions {
    fn default() -> Self {
        Self {
            scope: default_scope(),
            allow_browser_fallback: default_allow_browser_fallback(),
            force_refresh: false,
            run_preflight: None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AccountProbeRunResult {
    pub probe: AccountProbeView,
    pub account: Account,
    pub status_synced: bool,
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

pub fn build_antigravity_patch_from_outcome(
    outcome: &ai_quota::CloudCodeProbeOutcome,
    source: &str,
) -> AccountAntigravityPatch {
    AccountAntigravityPatch {
        detected_status: outcome.detected_status.clone(),
        detected_tier_id: outcome.detected_tier_id.clone(),
        detected_tier_name: outcome.detected_tier_name.clone(),
        detected_credits: outcome.detected_credits,
        entitlement_source: outcome.detected_status.as_ref().map(|_| source.to_string()),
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

/// 在写回 Antigravity 探测结果前执行状态一致性校验：
/// 1) 账号未被删除且邮箱未变更（防跨账号串号污染）；
/// 2) 自有 OAuth 令牌未被断开（防静默复活）；
/// 3) 继承自 AI 订阅的令牌不落入 account_probes.gemini_oauth_json，仅在源订阅仍连接时更新结果与订阅配额。
pub(crate) fn persist_antigravity_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    inherited_sub_id: Option<i64>,
    updated_tokens: &ai_quota::StoredOAuthTokens,
    outcome: &ai_quota::CloudCodeProbeOutcome,
) -> Result<Option<String>, String> {
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }

    let token_to_store = match inherited_sub_id {
        None => {
            if !assets_db::has_own_account_oauth_token(conn, account_id, "gemini") {
                return Ok(Some(
                    "检测期间 Google / 反重力 OAuth 已断开，已跳过写入旧检测结果".to_string(),
                ));
            }
            Some(updated_tokens)
        }
        Some(sub_id) => {
            if !assets_db::is_ai_subscription_oauth_connected_for_email(
                conn,
                sub_id,
                expected_email,
            ) {
                return Ok(Some(
                    "检测期间关联 AI 订阅的 Google OAuth 已断开或变更，已跳过写入旧检测结果"
                        .to_string(),
                ));
            }
            None
        }
    };

    let patch = build_antigravity_patch_from_outcome(outcome, "cloud_code_oauth");
    let err_opt = outcome.usage.as_ref().err().map(String::as_str);
    let _ = assets_db::save_account_antigravity_result(
        conn,
        account_id,
        token_to_store,
        &patch,
        err_opt,
    )?;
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

/// 在写回 Colab 探测结果前执行状态一致性校验（防邮箱变更串号污染 & 防已断开 OAuth 复活）。
pub(crate) fn persist_colab_probe_if_consistent(
    conn: &Connection,
    account_id: i64,
    expected_email: &str,
    updated_tokens: Option<&ai_quota::StoredOAuthTokens>,
    patch: &AccountColabPatch,
) -> Result<Option<String>, String> {
    if !assets_db::verify_account_email_unchanged(conn, account_id, expected_email)? {
        return Err(ERR_ACCOUNT_CHANGED_DURING_PROBE.to_string());
    }
    if updated_tokens.is_some() && !assets_db::has_own_account_oauth_token(conn, account_id, "colab")
    {
        return Ok(Some(
            "检测期间 Colab OAuth 已断开，已跳过写入旧检测结果".to_string(),
        ));
    }
    let _ = assets_db::save_account_colab_result(conn, account_id, updated_tokens, patch)?;
    Ok(None)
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
    let run_antigravity = matches!(scope.as_str(), "" | "all" | "antigravity");
    let run_colab = matches!(scope.as_str(), "" | "all" | "colab");
    if !run_antigravity && !run_colab {
        return Err("不支持的检测范围，仅允许 all / antigravity / colab".to_string());
    }

    // 1. 短锁读取账号、OAuth 令牌与浏览器设置快照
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
    ) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let acc = database::get_account_by_id(&conn, account_id)?;
        let prev_probe = assets_db::get_account_probe_by_id(&conn, account_id).ok();
        let prev_status = prev_probe.as_ref().map(|p| p.antigravity_status.clone());
        let prev_col_err = prev_probe
            .as_ref()
            .and_then(|p| p.colab_error.as_deref())
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let gem_tok = if run_antigravity {
            assets_db::resolve_account_gemini_tokens(&conn, account_id)?
        } else {
            None
        };
        let gem_ov = if run_antigravity {
            ai_quota::load_gemini_oauth_override(&conn)
        } else {
            None
        };
        let col_tok = if run_colab {
            assets_db::get_account_colab_tokens(&conn, account_id)?
        } else {
            None
        };
        let col_ov = if run_colab {
            colab_probe::load_colab_oauth_override(&conn)
        } else {
            None
        };
        let b_settings = browser::BrowserSettings {
            browser_path: database::get_setting(&conn, browser::SETTING_BROWSER_PATH)?,
            profiles_root: database::get_setting(&conn, browser::SETTING_PROFILES_ROOT)?,
        };
        let run_pf = match options.run_preflight {
            Some(v) => v,
            None => assets_db::get_automation_settings(&conn)
                .map(|s| s.enable_preflight)
                .unwrap_or(true),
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
        )
    };

    // 解耦 Antigravity 与 Colab 的强刷策略：各自仅按自身历史异常态触发强刷，避免互相牵连导致无谓刷新或漏刷
    let agy_force_refresh = options.force_refresh
        || matches!(
            prev_agy_status.as_deref(),
            Some("verify_required" | "banned" | "error" | "token_revoked" | "ineligible")
        );
    let colab_force_refresh = options.force_refresh || prev_colab_has_error;

    let mut warnings: Vec<String> = Vec::new();
    let old_status = account_before.status.clone();

    // 2. 执行 Antigravity / 账号权益探测（纯后台 HTTP）
    if run_antigravity {
        if let Some((mut tokens, inherited_sub_id)) = gemini_tokens_opt {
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
            if let Some(skip_warn) = persist_antigravity_probe_if_consistent(
                &conn,
                account_id,
                &account_before.email,
                inherited_sub_id,
                &updated_tokens,
                &outcome,
            )? {
                warnings.push(skip_warn);
            }
        } else {
            warnings.push(
                "未绑定 Google / 反重力 OAuth，跳过权益与反重力封禁检测（请先点击账号检测弹窗完成授权）"
                    .to_string(),
            );
        }
    }

    // 3. 执行 Colab 剩余计算单元探测（OAuth 优先，可选独立浏览器无头兜底）
    if run_colab {
        let checked_at = Utc::now().to_rfc3339();
        if let Some(tokens) = colab_tokens_opt {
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
                Some(&updated_tokens),
                &patch,
            )? {
                warnings.push(skip_warn);
            }
        } else if options.allow_browser_fallback {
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
                warnings.push(skip_warn);
            }
        } else {
            warnings.push(
                "COLAB_OAUTH_REQUIRED:该账号未授权 Colab OAuth，批量纯 OAuth 模式已跳过无头浏览器兜底"
                    .to_string(),
            );
        }
    }

    // 4. 读取最终账号与探针快照返回
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let account_after = database::get_account_by_id(&conn, account_id)?;
    let probe = assets_db::get_account_probe_by_id(&conn, account_id)?;
    let status_synced = account_after.status != old_status;

    Ok(AccountProbeRunResult {
        probe,
        account: account_after,
        status_synced,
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

        // 1. 探测期间断开 OAuth：写回必须跳过，绝不复活已断开的 Gemini / Colab 令牌
        assets_db::disconnect_account_oauth(&conn, acc.id, "gemini").unwrap();
        let warn_g = persist_antigravity_probe_if_consistent(
            &conn,
            acc.id,
            "old@gmail.com",
            None,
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
            Some(&tok),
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
            Some(sub.id),
            &tok,
            &sample_outcome("pro"),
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
        assert!(persist_antigravity_probe_if_consistent(
            &conn,
            acc.id,
            "old@gmail.com",
            None,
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
