use crate::account_probe::{
    self, AccountProbeInFlight, AccountProbeOptions, AccountProbeRunResult,
};
use crate::agent::{
    self, AgentCompactionResult, AgentConnectionTestResult, AgentContextStatus, AgentMemorySnapshot,
    AgentMessageItem, AgentModelListResult, AgentSettingsInput, AgentSettingsView,
    AgentStreamManager,
};
use crate::ai_quota::{
    self, AiOAuthManager, AntigravityQuotaResult, GeminiOAuthConfigInput, GeminiOAuthConfigView,
    OAuthStartInfo, OAuthStatusInfo,
};
use crate::assets_db::{
    self, AccountAppealPatch, AccountCategory, AccountCategoryInput, AccountCookieSummary,
    AccountFlowPatch, AccountProbeSettings, AccountProbeSettingsInput, AccountProbeView,
    AiSubscription, AiSubscriptionInput, AppMonitorSettings, AutomationSettings,
    AutomationSettingsInput, CloudflareConnectionInput, CloudflareConnectionView, DomainInput,
    DomainItem, PaymentCard, PaymentCardInput, ProtocolSettings, ProtocolSettingsInput, Reminder,
    ReminderInput, RenewalsSummary, ServerInput, ServerItem, ServerProbeUpdate,
    StoredAccountCookies, WorkspaceOverview,
};
use crate::automation::{
    AutomationJobSnapshot, BrowserAutomationManager, StartAutomationJobRequest,
};
use crate::browser;
use crate::browser_probe::BrowserProbeCoordinator;
use crate::cloudflare::{CloudflareDnsRecord, CloudflareZone, DnsRecordInput};
use crate::colab_probe::{self, ColabOAuthConfigInput, ColabOAuthConfigView};
use crate::database::{self, Account, Database};
use crate::fx::{self, ExchangeRateInfo};
use crate::google_protocol::{
    self,
    cookies::{GoogleCookie, GoogleCookieJar},
    ProtocolError, ProtocolRuntimeConfig,
};
use crate::ssh_client::{self, SftpDirListing, SshSessionInfo, SshSessionManager};
use crate::tray::{self, WindowCloseSettings};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::{AppHandle, State};

const MAX_TEXT_FILE_BYTES: usize = 10 * 1024 * 1024;

/// 获取实时 USD -> CNY 汇率（6 小时内复用本地缓存，网络等待期间不持有数据库锁）
#[tauri::command]
pub async fn get_usd_cny_rate(
    db: State<'_, Database>,
    force_refresh: Option<bool>,
) -> Result<ExchangeRateInfo, String> {
    let force = force_refresh.unwrap_or(false);
    let cached = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        fx::read_cached_rate(&conn)
    };

    if !force {
        if let Some(ref info) = cached {
            if fx::is_cache_fresh(info, chrono::Utc::now()) {
                return Ok(info.clone());
            }
        }
    }

    match fx::fetch_live_usd_cny_rate().await {
        Ok((rate, source)) => {
            let fresh = ExchangeRateInfo {
                rate,
                updated_at: chrono::Utc::now().to_rfc3339(),
                source,
                is_fallback: false,
            };
            if let Ok(conn) = db.0.lock() {
                let _ = fx::save_cached_rate(&conn, &fresh);
            }
            Ok(fresh)
        }
        Err(_) => Ok(fx::fallback_rate_info(cached)),
    }
}

#[tauri::command]
pub fn get_workspace_overview(db: State<Database>) -> Result<WorkspaceOverview, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_workspace_overview(&conn, assets_db::today_local())
}

#[derive(Serialize)]
pub struct RenewalsSnapshot {
    generation: u64,
    #[serde(flatten)]
    summary: RenewalsSummary,
}

#[tauri::command]
pub fn get_renewals_summary(
    db: State<Database>,
    within_days: Option<i64>,
) -> Result<RenewalsSnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let days = within_days.unwrap_or(90).clamp(1, 3650);
    Ok(RenewalsSnapshot {
        generation: *crate::commands::generation()?,
        summary: assets_db::get_renewals_page_summary(&conn, days, assets_db::today_local())?,
    })
}

#[tauri::command]
pub fn advance_renewal(
    db: State<Database>,
    generation: u64,
    kind: String,
    id: i64,
) -> Result<String, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::advance_renewal(&conn, &kind, id)
}

#[tauri::command]
pub fn get_reminders(db: State<Database>) -> Result<Vec<Reminder>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_reminders(&conn)
}

#[tauri::command]
pub fn create_reminder(db: State<Database>, reminder: ReminderInput) -> Result<Reminder, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_reminder(&conn, &reminder)
}

#[tauri::command]
pub fn update_reminder(
    db: State<Database>,
    id: i64,
    reminder: ReminderInput,
) -> Result<Reminder, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_reminder(&conn, id, &reminder)
}

#[tauri::command]
pub fn delete_reminder(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_reminder(&conn, id)
}

#[tauri::command]
pub fn complete_reminder(db: State<Database>, id: i64) -> Result<Reminder, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::complete_reminder(&conn, id, assets_db::today_local())
}

/// 将前端生成的文本（如 .ics / CSV）直接写入绝对路径文件
#[tauri::command]
pub async fn write_text_file(path: String, content: String) -> Result<String, String> {
    if content.len() > MAX_TEXT_FILE_BYTES {
        return Err("文件内容超过 10 MiB 限制".to_string());
    }
    let trimmed = path.trim().to_string();
    let target = Path::new(&trimmed).to_path_buf();
    if !target.is_absolute() {
        return Err(format!("导出路径必须是绝对路径：{}", target.display()));
    }
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::write(&target, content)
            .map_err(|e| format!("写入文件失败 {}：{}", target.display(), e))?;
        Ok(target.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("后台任务失败: {}", e))?
}

/// 读取用户选中的文本文件（如浏览器导出的密码 CSV，上限 10 MiB）
#[tauri::command]
pub async fn read_text_file(path: String) -> Result<String, String> {
    let trimmed = path.trim().to_string();
    let target = Path::new(&trimmed).to_path_buf();
    if !target.is_absolute() {
        return Err(format!("读取路径必须是绝对路径：{}", target.display()));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let meta = std::fs::metadata(&target)
            .map_err(|e| format!("无法访问文件 {}：{}", target.display(), e))?;
        if meta.len() as usize > MAX_TEXT_FILE_BYTES {
            return Err("文件大小不能超过 10 MiB".to_string());
        }
        std::fs::read_to_string(&target)
            .map_err(|e| format!("读取文件失败 {}：{}", target.display(), e))
    })
    .await
    .map_err(|e| format!("后台任务失败: {}", e))?
}

/// 在系统默认浏览器中打开外部 HTTPS 链接（如 OAuth 授权页）
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://") {
        return Err("仅允许打开 https:// 开头的安全链接".to_string());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("链接包含非法控制字符".to_string());
    }
    open_external_url_os(trimmed)
}

#[cfg(target_os = "windows")]
fn open_external_url_os(url: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开系统浏览器失败: {}", e))
}

#[cfg(target_os = "macos")]
fn open_external_url_os(url: &str) -> Result<(), String> {
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开系统浏览器失败: {}", e))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn open_external_url_os(url: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开系统浏览器失败: {}", e))
}

// ─── U 卡与支付卡命令 ──────────────────────────────────────────────

#[tauri::command]
pub fn get_payment_cards(db: State<Database>) -> Result<Vec<PaymentCard>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_payment_cards(&conn)
}

#[tauri::command]
pub fn create_payment_card(
    db: State<Database>,
    card: PaymentCardInput,
) -> Result<PaymentCard, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_payment_card(&conn, &card)
}

#[tauri::command]
pub fn update_payment_card(
    db: State<Database>,
    id: i64,
    card: PaymentCardInput,
) -> Result<PaymentCard, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_payment_card(&conn, id, &card)
}

#[tauri::command]
pub fn delete_payment_card(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_payment_card(&conn, id)
}

// ─── 域名管理与 Cloudflare DNS 命令 ───────────────────────────────

#[tauri::command]
pub fn get_domains(db: State<Database>) -> Result<Vec<DomainItem>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_domains(&conn)
}

#[tauri::command]
pub fn create_domain(db: State<Database>, domain: DomainInput) -> Result<DomainItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_domain(&conn, &domain)
}

#[tauri::command]
pub fn update_domain(
    db: State<Database>,
    id: i64,
    domain: DomainInput,
) -> Result<DomainItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_domain(&conn, id, &domain)
}

#[tauri::command]
pub fn delete_domain(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_domain(&conn, id)
}

#[tauri::command]
pub async fn probe_domain(db: State<'_, Database>, id: i64) -> Result<DomainItem, String> {
    let domain_name = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        assets_db::get_domain_by_id(&conn, id)?.name
    };
    let res = crate::domain_probe::probe_domain(&domain_name).await;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    match res {
        Ok(ref info) => assets_db::save_domain_probe_result(&conn, id, Ok(info)),
        Err(ref err) => assets_db::save_domain_probe_result(&conn, id, Err(err)),
    }
}

#[tauri::command]
pub fn get_cloudflare_connections(
    db: State<Database>,
) -> Result<Vec<CloudflareConnectionView>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_cloudflare_connections(&conn)
}

#[tauri::command]
pub async fn save_cloudflare_connection(
    db: State<'_, Database>,
    id: Option<i64>,
    connection: CloudflareConnectionInput,
) -> Result<CloudflareConnectionView, String> {
    let token_to_verify = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if let Some(t) = assets_db::normalize_optional(connection.api_token.as_deref()) {
            crate::cloudflare::validate_cf_token(&t)?
        } else if let Some(eid) = id {
            assets_db::get_cloudflare_connection(&conn, eid)?.api_token
        } else {
            return Err("请填写 Cloudflare API Token".to_string());
        }
    };

    let (_zones, summary) = crate::cloudflare::list_cloudflare_zones(&token_to_verify).await?;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::save_cloudflare_connection(&conn, id, &connection, summary.as_deref())
}

#[tauri::command]
pub fn delete_cloudflare_connection(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_cloudflare_connection(&conn, id)
}

#[tauri::command]
pub async fn list_cloudflare_zones(
    db: State<'_, Database>,
    connection_id: i64,
) -> Result<Vec<CloudflareZone>, String> {
    let token = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        assets_db::get_cloudflare_connection(&conn, connection_id)?.api_token
    };
    let (zones, summary) = crate::cloudflare::list_cloudflare_zones(&token).await?;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_cloudflare_sync_summary(&conn, connection_id, summary.as_deref())?;
    Ok(zones)
}

#[tauri::command]
pub fn import_cloudflare_zones(
    db: State<Database>,
    connection_id: i64,
    zones: Vec<CloudflareZone>,
) -> Result<usize, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::upsert_cloudflare_domains(&conn, connection_id, &zones)
}

#[tauri::command]
pub async fn list_domain_dns_records(
    db: State<'_, Database>,
    domain_id: i64,
) -> Result<Vec<CloudflareDnsRecord>, String> {
    let (token, zone_id) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let domain = assets_db::get_domain_by_id(&conn, domain_id)?;
        let cf_id = domain
            .cf_connection_id
            .ok_or_else(|| "该域名未绑定 Cloudflare 连接".to_string())?;
        let zone_id = domain
            .cf_zone_id
            .filter(|z| !z.trim().is_empty())
            .ok_or_else(|| "该域名缺少 Cloudflare Zone ID".to_string())?;
        let cf = assets_db::get_cloudflare_connection(&conn, cf_id)?;
        (cf.api_token, zone_id)
    };
    crate::cloudflare::list_dns_records(&token, &zone_id).await
}

#[tauri::command]
pub async fn apply_domain_dns_record(
    db: State<'_, Database>,
    domain_id: i64,
    action: String,
    record_id: Option<String>,
    record: Option<DnsRecordInput>,
) -> Result<Option<CloudflareDnsRecord>, String> {
    let (token, zone_id) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let domain = assets_db::get_domain_by_id(&conn, domain_id)?;
        let cf_id = domain
            .cf_connection_id
            .ok_or_else(|| "该域名未绑定 Cloudflare 连接".to_string())?;
        let zone_id = domain
            .cf_zone_id
            .filter(|z| !z.trim().is_empty())
            .ok_or_else(|| "该域名缺少 Cloudflare Zone ID".to_string())?;
        let cf = assets_db::get_cloudflare_connection(&conn, cf_id)?;
        (cf.api_token, zone_id)
    };
    crate::cloudflare::apply_dns_record(
        &token,
        &zone_id,
        &action,
        record_id.as_deref(),
        record.as_ref(),
    )
    .await
}

// ─── AI 订阅与 OAuth / CLI 额度命令 ────────────────────────────────

#[tauri::command]
pub fn get_ai_subscriptions(db: State<Database>) -> Result<Vec<AiSubscription>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_ai_subscriptions(&conn)
}

#[tauri::command]
pub fn create_ai_subscription(
    db: State<Database>,
    subscription: AiSubscriptionInput,
) -> Result<AiSubscription, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_ai_subscription(&conn, &subscription)
}

#[tauri::command]
pub fn update_ai_subscription(
    db: State<Database>,
    id: i64,
    subscription: AiSubscriptionInput,
) -> Result<AiSubscription, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_ai_subscription(&conn, id, &subscription)
}

#[tauri::command]
pub fn delete_ai_subscription(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_ai_subscription(&conn, id)
}

#[tauri::command]
pub fn get_gemini_oauth_config(db: State<Database>) -> Result<GeminiOAuthConfigView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(ai_quota::get_gemini_oauth_config(&conn))
}

#[tauri::command]
pub fn save_gemini_oauth_config(
    db: State<Database>,
    config: GeminiOAuthConfigInput,
) -> Result<GeminiOAuthConfigView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    ai_quota::save_gemini_oauth_config(&conn, &config)
}

#[tauri::command]
pub async fn start_ai_oauth(
    db: State<'_, Database>,
    oauth: State<'_, AiOAuthManager>,
    provider: String,
    subscription_id: i64,
) -> Result<OAuthStartInfo, String> {
    let gemini_override = if provider == "gemini" {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        ai_quota::load_gemini_oauth_override(&conn)
    } else {
        None
    };
    let info = ai_quota::start_oauth_session(
        &oauth,
        &provider,
        subscription_id,
        gemini_override.as_ref(),
    )
    .await?;
    open_external_url(info.authorize_url.clone())?;
    Ok(info)
}

#[tauri::command]
pub fn get_ai_oauth_status(
    db: State<Database>,
    oauth: State<AiOAuthManager>,
    session_id: String,
) -> Result<OAuthStatusInfo, String> {
    let status = oauth.get_status(&session_id);
    if status.status == "connected" {
        if let Some((sub_id, provider, tokens)) = oauth.take_tokens(&session_id) {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            assets_db::save_ai_oauth_tokens(&conn, sub_id, &provider, &tokens)?;
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn complete_ai_oauth(
    db: State<'_, Database>,
    oauth: State<'_, AiOAuthManager>,
    session_id: String,
    callback_input: String,
) -> Result<AiSubscription, String> {
    let (sub_id, provider, tokens) =
        ai_quota::complete_oauth_manual(&oauth, &session_id, &callback_input).await?;
    let save_res = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        assets_db::save_ai_oauth_tokens(&conn, sub_id, &provider, &tokens)
    };
    match save_res {
        Ok(sub) => {
            oauth.mark_session_connected(&session_id);
            Ok(sub)
        }
        Err(err) => {
            oauth.mark_session_error(&session_id, err.clone());
            Err(err)
        }
    }
}

#[tauri::command]
pub fn cancel_ai_oauth(oauth: State<AiOAuthManager>, session_id: String) -> Result<(), String> {
    oauth.cancel(&session_id);
    Ok(())
}

#[tauri::command]
pub fn disconnect_ai_oauth(db: State<Database>, id: i64) -> Result<AiSubscription, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::disconnect_ai_oauth(&conn, id)
}

#[tauri::command]
pub async fn refresh_ai_subscription_quota(
    db: State<'_, Database>,
    id: i64,
) -> Result<AiSubscription, String> {
    let (provider, tokens, origin, gemini_override) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let (provider, tokens, origin) = assets_db::get_ai_oauth_credentials(&conn, id)?;
        let ov = if provider == "gemini" {
            ai_quota::load_gemini_oauth_override(&conn)
        } else {
            None
        };
        (provider, tokens, origin, ov)
    };
    let start = tokens.clone();
    if provider == "gemini" {
        let (updated_tokens, outcome) =
            ai_quota::fetch_gemini_cloud_code_with_outcome(tokens, gemini_override.as_ref()).await;
        let patch =
            account_probe::build_antigravity_patch_from_outcome(&outcome, "ai_subscription_sync");
        let err_opt = outcome.usage.as_ref().err().map(String::as_str);

        let mut conn = db.0.lock().map_err(|e| e.to_string())?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        let updated_sub = match assets_db::save_ai_usage_result_if_token_unchanged(
            &tx,
            &origin,
            &provider,
            &start,
            &updated_tokens,
            outcome.usage.as_ref().map_err(String::as_str),
        )? {
            assets_db::AiUsageWrite::Applied(sub) => sub,
            assets_db::AiUsageWrite::Stale => {
                tx.commit().map_err(|e| e.to_string())?;
                return assets_db::get_ai_subscription_by_id(&conn, id);
            }
            assets_db::AiUsageWrite::AuthorizationChanged => {
                log::info!("AI 订阅授权在刷新期间已变更，已放弃旧结果 (sub_id={})", id);
                return assets_db::get_ai_subscription_by_id(&tx, id);
            }
        };
        // 双向联动：将识别出的四档权益与反重力健康状态自动回写关联的谷歌账号
        if let Err(e) = assets_db::sync_account_probe_from_ai_subscription(
            &tx,
            id,
            &updated_tokens,
            &patch,
            err_opt,
        ) {
            log::warn!("AI 订阅刷新同步谷歌账号探针失败 (sub_id={}): {}", id, e);
        }
        tx.commit().map_err(|e| e.to_string())?;
        return Ok(updated_sub);
    }

    let (updated_tokens, usage_res) =
        ai_quota::fetch_provider_usage(&provider, tokens, gemini_override.as_ref()).await;
    let mut conn = db.0.lock().map_err(|e| e.to_string())?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let saved = assets_db::save_ai_usage_result_if_token_unchanged(
        &tx,
        &origin,
        &provider,
        &start,
        &updated_tokens,
        usage_res.as_ref().map_err(String::as_str),
    )?;
    match saved {
        assets_db::AiUsageWrite::Applied(updated_sub) => {
            tx.commit().map_err(|e| e.to_string())?;
            Ok(updated_sub)
        }
        assets_db::AiUsageWrite::Stale => {
            tx.commit().map_err(|e| e.to_string())?;
            assets_db::get_ai_subscription_by_id(&conn, id)
        }
        assets_db::AiUsageWrite::AuthorizationChanged => {
            log::info!("AI 订阅授权在刷新期间已变更，已放弃旧结果 (sub_id={})", id);
            assets_db::get_ai_subscription_by_id(&tx, id)
        }
    }
}

#[tauri::command]
pub async fn read_antigravity_cli_quota() -> Result<AntigravityQuotaResult, String> {
    ai_quota::read_antigravity_quota().await
}

// ─── 服务器台账、SSH 探针、交互式终端与 SFTP ─────────────────────

fn load_server_snapshot(db: &State<'_, Database>, server_id: i64) -> Result<ServerItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::require_server_by_id(&conn, server_id)
}

fn persist_pinned_fingerprint(
    db: &State<'_, Database>,
    server_id: i64,
    pinned: Option<String>,
) -> Result<(), String> {
    if let Some(fp) = pinned {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        assets_db::set_server_host_fingerprint(&conn, server_id, &fp)?;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct ServerSnapshot {
    generation: u64,
    data: Vec<ServerItem>,
}

#[tauri::command]
pub fn get_servers(db: State<Database>, search: Option<String>) -> Result<ServerSnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(ServerSnapshot {
        generation: *crate::commands::generation()?,
        data: assets_db::query_servers(&conn, search.as_deref())?,
    })
}

#[tauri::command]
pub fn create_server(db: State<Database>, server: ServerInput) -> Result<ServerItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_server(&conn, server)
}

#[tauri::command]
pub fn update_server(
    db: State<Database>,
    id: i64,
    server: ServerInput,
) -> Result<ServerItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_server(&conn, id, server)
}

#[tauri::command]
pub fn delete_server(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::delete_server(&conn, id)
}

fn check_server_generation(expected: u64) -> Result<(), String> {
    if *crate::commands::generation()? != expected {
        return Err("服务器列表已因恢复备份而失效，请重新打开服务器页".to_string());
    }
    Ok(())
}

#[tauri::command]
pub async fn probe_server(
    window: tauri::WebviewWindow,
    db: State<'_, Database>,
    id: i64,
    generation: u64,
    automatic: bool,
    monitor_minutes: Option<u64>,
) -> Result<Option<ServerItem>, String> {
    let server = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        check_server_generation(generation)?;
        let server = assets_db::require_server_by_id(&conn, id)?;
        if automatic {
            let minutes = assets_db::get_app_monitor_settings(&conn)?.server_monitor_minutes;
            if !server.collect_enabled || minutes == 0 || Some(minutes) != monitor_minutes {
                return Ok(None);
            }
        }
        server
    };
    // 每次出队都向发起命令的原生主窗口取证，不依赖 WebView 的缓存或焦点。
    // 查询窗口时也不能持库锁，以免与主线程上的同步命令互等。
    if automatic && (window.label() != "main"
        || !matches!(window.is_minimized(), Ok(false))
        || !matches!(window.is_visible(), Ok(true)))
    {
        return Ok(None);
    }
    check_server_generation(generation)?;
    let result = ssh_client::probe_server_remote(&server).await;

    // 网络期间不持库锁或恢复许可。恢复、删除或更换主机后丢弃旧结果及首次指纹。
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    check_server_generation(generation)?;
    let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
    let current = assets_db::require_server_by_id(&tx, id)?;
    if current.host != server.host || current.port != server.port
        || current.host_fingerprint != server.host_fingerprint
    {
        return Err("主机信息已变更，请重新探测".to_string());
    }
    let update = match result {
        Ok((update, pinned)) => {
            if let Some(fp) = pinned {
                assets_db::set_server_host_fingerprint(&tx, id, &fp)?;
            }
            update
        }
        Err(err) => ServerProbeUpdate {
            status: "offline".to_string(),
            os: None,
            kernel: None,
            cpu: None,
            memory: None,
            disk: None,
            mem_total_kb: None,
            disk_total_kb: None,
            loadavg: None,
            uptime: None,
            services_json: None,
            probe_error: Some(err),
        },
    };
    let saved = assets_db::save_server_probe_result(&tx, id, &update)?;
    tx.commit().map_err(|e| e.to_string())?;
    if let Some(err) = update.probe_error.filter(|e| e.starts_with("HOST_KEY_CHANGED:")) {
        return Err(err);
    }
    Ok(Some(saved))
}

#[tauri::command]
pub fn reset_server_host_fingerprint(
    db: State<Database>,
    id: i64,
) -> Result<ServerItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::reset_server_host_fingerprint(&conn, id)
}

#[tauri::command]
pub fn get_app_monitor_settings(db: State<Database>) -> Result<AppMonitorSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_app_monitor_settings(&conn)
}

#[tauri::command]
pub fn save_app_monitor_settings(
    db: State<Database>,
    server_monitor_minutes: u64,
) -> Result<AppMonitorSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::save_app_monitor_settings(&conn, server_monitor_minutes)
}

#[tauri::command]
pub async fn ssh_open_session(
    app: AppHandle,
    db: State<'_, Database>,
    ssh: State<'_, SshSessionManager>,
    server_id: i64,
    cols: Option<u32>,
    rows: Option<u32>,
) -> Result<SshSessionInfo, String> {
    // 仅持有非阻塞代际读许可；服务器快照和指纹写回各自短暂取得数据库锁。
    let _permit = crate::commands::generation()?;
    let server = load_server_snapshot(&db, server_id)?;
    let (info, pinned) = ssh
        .open_session(app, &server, cols.unwrap_or(100), rows.unwrap_or(30))
        .await?;
    if let Err(error) = persist_pinned_fingerprint(&db, server_id, pinned) {
        if ssh.close_session(&info.session_id).await.is_err() {
            eprintln!("保存主机指纹失败后未能关闭 SSH 会话");
        }
        return Err(error);
    }
    Ok(info)
}

#[tauri::command]
pub async fn ssh_write_session(
    ssh: State<'_, SshSessionManager>,
    session_id: String,
    data: String,
) -> Result<(), String> {
    ssh.write_session(&session_id, &data).await
}

#[tauri::command]
pub async fn ssh_resize_session(
    ssh: State<'_, SshSessionManager>,
    session_id: String,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    ssh.resize_session(&session_id, cols, rows).await
}

#[tauri::command]
pub async fn ssh_close_session(
    ssh: State<'_, SshSessionManager>,
    session_id: String,
) -> Result<(), String> {
    ssh.close_session(&session_id).await
}

#[tauri::command]
pub async fn ssh_list_sessions(
    ssh: State<'_, SshSessionManager>,
) -> Result<Vec<SshSessionInfo>, String> {
    Ok(ssh.list_sessions().await)
}

#[tauri::command]
pub async fn sftp_list_dir(
    db: State<'_, Database>,
    server_id: i64,
    path: Option<String>,
) -> Result<SftpDirListing, String> {
    let server = load_server_snapshot(&db, server_id)?;
    let (listing, pinned) = ssh_client::sftp_list_dir(&server, path).await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
    Ok(listing)
}

#[tauri::command]
pub async fn sftp_download_file(
    db: State<'_, Database>,
    server_id: i64,
    remote_path: String,
    local_path: String,
) -> Result<u64, String> {
    let server = load_server_snapshot(&db, server_id)?;
    let (bytes, pinned) =
        ssh_client::sftp_download_file(&server, &remote_path, &local_path).await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
    Ok(bytes)
}

#[tauri::command]
pub async fn sftp_upload_file(
    db: State<'_, Database>,
    server_id: i64,
    local_path: String,
    remote_path: String,
    overwrite: Option<bool>,
) -> Result<ssh_client::SftpUploadResult, String> {
    let server = load_server_snapshot(&db, server_id)?;
    let (upload, pinned) = ssh_client::sftp_upload_file(
        &server,
        &local_path,
        &remote_path,
        overwrite.unwrap_or(false),
    )
    .await?;
    persist_pinned_fingerprint(&db, server_id, pinned)
        .map_err(|e| format!("{}\n保存主机指纹失败: {}", upload.uploaded_paths(), e))?;
    Ok(upload)
}

#[tauri::command]
pub async fn sftp_mkdir(
    db: State<'_, Database>,
    server_id: i64,
    remote_path: String,
) -> Result<(), String> {
    let server = load_server_snapshot(&db, server_id)?;
    let pinned = ssh_client::sftp_mkdir(&server, &remote_path).await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
    Ok(())
}

#[tauri::command]
pub async fn sftp_remove(
    db: State<'_, Database>,
    server_id: i64,
    remote_path: String,
    is_dir: bool,
) -> Result<(), String> {
    let server = load_server_snapshot(&db, server_id)?;
    let pinned = ssh_client::sftp_remove(&server, &remote_path, is_dir).await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
    Ok(())
}

// ─── AI 助手（严格脱敏 + 可确认写提案）────────────────────────────

#[tauri::command]
pub fn get_agent_settings(db: State<Database>) -> Result<AgentSettingsView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::get_agent_settings(&conn)
}

#[tauri::command]
pub fn save_agent_settings(
    db: State<Database>,
    settings: AgentSettingsInput,
) -> Result<AgentSettingsView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::save_agent_settings(&conn, &settings)
}

/// 解析测试连接 / 拉取模型时最终使用的 API Key：
/// - 入参为 `Some(raw)`（含前端勾选「清除密钥」时显式传入的 `Some("")`）时直接使用，绝不回退已保存密钥；
/// - 入参为 `None` 时，仅当目标 URL 与已保存 URL 同源（scheme + host + port 一致）才回退复用 `saved_key`。
fn resolve_effective_agent_api_key(
    effective_url: &str,
    saved_url: &str,
    api_key: Option<&str>,
    saved_key: &str,
) -> String {
    match api_key {
        Some(raw) => raw.trim().to_string(),
        None => {
            if agent::urls_share_origin(effective_url, saved_url) {
                saved_key.trim().to_string()
            } else {
                String::new()
            }
        }
    }
}

struct StreamRegistrationGuard<'a> {
    streams: &'a AgentStreamManager,
    stream_id: String,
}

impl<'a> StreamRegistrationGuard<'a> {
    fn new(streams: &'a AgentStreamManager, stream_id: String) -> Self {
        Self { streams, stream_id }
    }
}

impl Drop for StreamRegistrationGuard<'_> {
    fn drop(&mut self) {
        self.streams.remove(&self.stream_id);
    }
}

#[tauri::command]
pub async fn test_agent_connection(
    db: State<'_, Database>,
    base_url: Option<String>,
    api_key: Option<String>,
    model: Option<String>,
) -> Result<AgentConnectionTestResult, String> {
    let cfg = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let saved_key = crate::database::get_setting(&conn, agent::SETTING_AGENT_API_KEY)?
            .unwrap_or_default();
        let saved_url = crate::database::get_setting(&conn, agent::SETTING_AGENT_BASE_URL)?
            .unwrap_or_default();
        let saved_model = crate::database::get_setting(&conn, agent::SETTING_AGENT_MODEL)?
            .unwrap_or_default();
        let settings = agent::get_agent_settings(&conn)?;

        let effective_url = base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(saved_url.trim());
        let normalized_url = agent::validate_agent_base_url(effective_url)?;
        let effective_model = model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(saved_model.trim())
            .to_string();
        if effective_model.is_empty() {
            return Err("请填写要测试的模型名称".to_string());
        }
        let effective_key = resolve_effective_agent_api_key(
            &normalized_url,
            &saved_url,
            api_key.as_deref(),
            &saved_key,
        );

        agent::LoadedAgentConfig {
            base_url: normalized_url,
            api_key: effective_key,
            model: effective_model,
            max_tokens: 16,
            context_window: settings.context_window,
            temperature: 0.2,
            auto_compact: settings.auto_compact,
            reserve_tokens: settings.reserve_tokens,
            keep_recent_tokens: settings.keep_recent_tokens,
            memory_enabled: settings.memory_enabled,
            custom_system_prompt: String::new(),
        }
    };
    agent::test_agent_connection(&cfg).await
}

#[tauri::command]
pub async fn fetch_agent_models(
    db: State<'_, Database>,
    base_url: Option<String>,
    api_key: Option<String>,
) -> Result<AgentModelListResult, String> {
    let (effective_url, effective_key) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let saved_url = crate::database::get_setting(&conn, agent::SETTING_AGENT_BASE_URL)?
            .unwrap_or_default();
        let saved_key = crate::database::get_setting(&conn, agent::SETTING_AGENT_API_KEY)?
            .unwrap_or_default();
        let raw_url = base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(saved_url.trim());
        let normalized_url = agent::validate_agent_base_url(raw_url)?;
        let key = resolve_effective_agent_api_key(
            &normalized_url,
            &saved_url,
            api_key.as_deref(),
            &saved_key,
        );
        (normalized_url, key)
    };
    agent::fetch_agent_models(&effective_url, &effective_key).await
}

#[tauri::command]
pub fn get_agent_context_status(db: State<Database>) -> Result<AgentContextStatus, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let settings = agent::get_agent_settings(&conn)?;
    agent::compute_agent_context_status(&conn, &settings)
}

#[tauri::command]
pub async fn compact_agent_context(
    db: State<'_, Database>,
    instructions: Option<String>,
) -> Result<AgentCompactionResult, String> {
    let (generation, cfg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let generation = *crate::commands::generation()?;
        (generation, agent::load_agent_config(&conn)?)
    };
    let result = agent::compact_agent_context(&db, generation, &cfg, instructions.as_deref(), true, None).await;
    drop(crate::commands::account_operation(generation)?);
    result
}

#[tauri::command]
pub fn get_agent_memory(db: State<Database>) -> Result<AgentMemorySnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let dir = agent::agent_memory_dir();
    agent::get_agent_memory_snapshot(&conn, &dir)
}

#[tauri::command]
pub fn add_agent_memory_entry(
    db: State<Database>,
    target: String,
    content: String,
) -> Result<AgentMemorySnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::add_memory_entry(&conn, &target, &content)?;
    let dir = agent::agent_memory_dir();
    agent::sync_memory_files_to_dir(&conn, &dir)?;
    agent::get_agent_memory_snapshot(&conn, &dir)
}

#[tauri::command]
pub fn update_agent_memory_entry(
    db: State<Database>,
    id: i64,
    content: String,
) -> Result<AgentMemorySnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::update_memory_entry(&conn, id, &content)?;
    let dir = agent::agent_memory_dir();
    agent::sync_memory_files_to_dir(&conn, &dir)?;
    agent::get_agent_memory_snapshot(&conn, &dir)
}

#[tauri::command]
pub fn delete_agent_memory_entry(
    db: State<Database>,
    id: i64,
) -> Result<AgentMemorySnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::delete_memory_entry(&conn, id)?;
    let dir = agent::agent_memory_dir();
    agent::sync_memory_files_to_dir(&conn, &dir)?;
    agent::get_agent_memory_snapshot(&conn, &dir)
}

#[tauri::command]
pub fn clear_agent_memory(
    db: State<Database>,
    target: Option<String>,
) -> Result<AgentMemorySnapshot, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::clear_memory_entries(&conn, target.as_deref())?;
    let dir = agent::agent_memory_dir();
    agent::sync_memory_files_to_dir(&conn, &dir)?;
    agent::get_agent_memory_snapshot(&conn, &dir)
}

#[tauri::command]
pub fn open_agent_memory_dir(db: State<Database>) -> Result<(), String> {
    let dir = agent::agent_memory_dir();
    {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        agent::sync_memory_files_to_dir(&conn, &dir)?;
    }
    crate::browser::open_in_file_manager(&dir)
}

#[tauri::command]
pub fn get_agent_messages(db: State<Database>) -> Result<Vec<AgentMessageItem>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::query_agent_messages(&conn)
}

#[tauri::command]
pub fn clear_agent_messages(db: State<Database>) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::clear_agent_messages(&conn)
}

#[tauri::command]
pub async fn send_agent_message(
    app: AppHandle,
    db: State<'_, Database>,
    streams: State<'_, AgentStreamManager>,
    message: String,
) -> Result<Vec<AgentMessageItem>, String> {
    use tauri::Emitter;

    let trimmed = message.trim().to_string();
    if trimmed.is_empty() || trimmed.chars().count() > 32000 {
        return Err("提问内容不能为空且不能超过 32000 个字符".to_string());
    }

    let (generation, cfg, pre_status) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let generation = *crate::commands::generation()?;
        let cfg = agent::load_agent_config(&conn)?;
        let settings = agent::get_agent_settings(&conn)?;
        let status = agent::compute_agent_context_status(&conn, &settings)?;
        (generation, cfg, status)
    };

    let stream_id = uuid::Uuid::new_v4().to_string();
    let cancel_flag = streams.register(&stream_id);
    let _stream_guard = StreamRegistrationGuard::new(&streams, stream_id.clone());

    // Pi-Agent 自动上下文压缩检查：estimated_tokens + 本次提问 > context_window - reserve_tokens
    let incoming_tokens = agent::estimate_text_tokens(&trimmed) + 8;
    if cfg.auto_compact
        && pre_status.active_message_count >= 2
        && pre_status.estimated_tokens.saturating_add(incoming_tokens) > pre_status.threshold_tokens
    {
        {
            let _permit = crate::commands::account_operation(generation)?;
            let _ = app.emit(
                "agent-stream",
                serde_json::json!({
                    "stream_id": stream_id,
                    "type": "compacting",
                    "reason": "auto",
                    "tokens_before": pre_status.estimated_tokens,
                }),
            );
        }
        let result = agent::compact_agent_context(
            &db, generation, &cfg, None, false, Some(&cancel_flag),
        ).await;
        // 仅在原代际允许压缩失败后继续使用未归档的历史。
        let _permit = crate::commands::account_operation(generation)?;
        match result {
            Ok(compacted) => {
                let _ = app.emit(
                    "agent-stream",
                    serde_json::json!({
                        "stream_id": stream_id,
                        "type": "compacted",
                        "compaction": compacted.compaction,
                        "status": compacted.status,
                    }),
                );
            }
            Err(err) => {
                log::warn!("自动上下文压缩跳过: {}", err);
            }
        }
    }

    // 若用户在自动压缩期间点击停止生成，不再写入用户消息或空助手回复，直接结束本轮
    if cancel_flag.load(std::sync::atomic::Ordering::SeqCst) {
        let conn = crate::commands::account_connection(&db, generation)?;
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "done",
                "cancelled": true,
            }),
        );
        return agent::query_agent_messages(&conn);
    }

    let (compaction_summary, history) = {
        let conn = crate::commands::account_connection(&db, generation)?;
        let (latest_comp, history) = agent::active_history_messages(&conn)?;
        let user_msg = agent::insert_agent_message(&conn, "user", &trimmed, &[])?;
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "start",
                "user_message": user_msg,
            }),
        );
        (latest_comp.map(|c| c.summary), history)
    };

    let turn_res = agent::run_agent_chat_turn(
        Some(&app),
        &db,
        generation,
        cfg,
        compaction_summary,
        history,
        &trimmed,
        &stream_id,
        &cancel_flag,
    )
    .await;
    drop(_stream_guard);

    let conn = crate::commands::account_connection(&db, generation)?;
    if let Err(err) = turn_res {
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "error",
                "error": err,
            }),
        );
        let _ = agent::insert_agent_message(
            &conn,
            "assistant",
            &format!("请求失败：{}", err),
            &[],
        );
    }
    agent::query_agent_messages(&conn)
}

#[tauri::command]
pub fn cancel_agent_stream(
    streams: State<AgentStreamManager>,
    stream_id: Option<String>,
) -> Result<bool, String> {
    Ok(streams.cancel(stream_id.as_deref()))
}

#[tauri::command]
pub fn apply_agent_proposal(
    db: State<Database>,
    message_id: i64,
    proposal_id: String,
) -> Result<AgentMessageItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::apply_agent_proposal(&conn, message_id, &proposal_id)
}

#[tauri::command]
pub fn reject_agent_proposal(
    db: State<Database>,
    message_id: i64,
    proposal_id: String,
) -> Result<AgentMessageItem, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    agent::reject_agent_proposal(&conn, message_id, &proposal_id)
}

// ─── 系统托盘与窗口关闭行为 ──────────────────────────────────────

#[tauri::command]
pub fn get_window_close_settings(db: State<Database>) -> Result<WindowCloseSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    tray::get_window_close_settings(&conn)
}

#[tauri::command]
pub fn save_window_close_settings(
    db: State<Database>,
    close_behavior: String,
) -> Result<WindowCloseSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    tray::save_window_close_settings(&conn, &close_behavior)
}

#[tauri::command]
pub fn handle_window_close(
    app: AppHandle,
    db: State<Database>,
    action: String,
    remember: bool,
) -> Result<(), String> {
    let normalized = action.trim().to_ascii_lowercase();
    if normalized != tray::CLOSE_BEHAVIOR_MINIMIZE && normalized != tray::CLOSE_BEHAVIOR_QUIT {
        return Err("无效的关闭操作，仅允许 minimize 或 quit".to_string());
    }
    if remember {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        tray::save_window_close_settings(&conn, &normalized)?;
    }
    if normalized == tray::CLOSE_BEHAVIOR_MINIMIZE {
        tray::hide_main_window(&app);
    } else {
        tray::quit_app(&app);
    }
    Ok(())
}

// ─── 谷歌账号自定义分类 ──────────────────────────────────────────

#[tauri::command]
pub fn get_account_categories(db: State<Database>) -> Result<Vec<AccountCategory>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_account_categories(&conn)
}

#[tauri::command]
pub fn create_account_category(
    db: State<Database>,
    category: AccountCategoryInput,
    generation: u64,
) -> Result<AccountCategory, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::create_account_category(&conn, &category)
}

#[tauri::command]
pub fn update_account_category(
    db: State<Database>,
    id: i64,
    category: AccountCategoryInput,
    generation: u64,
) -> Result<AccountCategory, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::update_account_category(&conn, id, &category)
}

#[tauri::command]
pub fn delete_account_category(db: State<Database>, generation: u64, id: i64) -> Result<(), String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::delete_account_category(&conn, id)
}

// ─── 谷歌账号权益 / 反重力 / Colab 自动探测与账号级 OAuth ─────────

#[derive(Debug, serde::Serialize, Clone)]
pub struct ApplyDetectedStatusResult {
    pub account: Account,
    pub probe: AccountProbeView,
}

#[tauri::command]
pub fn get_account_probes(
    db: State<Database>,
    account_ids: Option<Vec<i64>>,
) -> Result<Vec<AccountProbeView>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_account_probes(&conn, account_ids.as_deref())
}

#[tauri::command]
pub fn get_account_probe_settings(db: State<Database>) -> Result<AccountProbeSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_account_probe_settings(&conn)
}

#[tauri::command]
pub fn save_account_probe_settings(
    db: State<Database>,
    settings: AccountProbeSettingsInput,
) -> Result<AccountProbeSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::save_account_probe_settings(&conn, &settings)
}

#[tauri::command]
pub fn get_colab_oauth_config(db: State<Database>) -> Result<ColabOAuthConfigView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(colab_probe::get_colab_oauth_config(&conn))
}

#[tauri::command]
pub fn save_colab_oauth_config(
    db: State<Database>,
    config: ColabOAuthConfigInput,
) -> Result<ColabOAuthConfigView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    colab_probe::save_colab_oauth_config(&conn, &config)
}

#[tauri::command]
pub async fn start_account_oauth(
    db: State<'_, Database>,
    oauth: State<'_, AiOAuthManager>,
    browser_coord: State<'_, BrowserProbeCoordinator>,
    account_id: i64,
    provider: String,
    use_account_browser: Option<bool>,
) -> Result<OAuthStartInfo, String> {
    let (email, provider_override, prefer_account_browser, browser_settings) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        let probe_settings = assets_db::get_account_probe_settings(&conn)?;
        let ov = match provider.as_str() {
            "gemini" => ai_quota::load_gemini_oauth_override(&conn),
            "colab" => colab_probe::load_colab_oauth_override(&conn),
            _ => None,
        };
        let b_settings = browser::BrowserSettings {
            browser_path: database::get_setting(&conn, browser::SETTING_BROWSER_PATH)?,
            profiles_root: database::get_setting(&conn, browser::SETTING_PROFILES_ROOT)?,
        };
        (
            account.email,
            ov,
            use_account_browser.unwrap_or(probe_settings.open_oauth_in_account_browser),
            b_settings,
        )
    };

    let info = ai_quota::start_account_oauth_session(
        &oauth,
        &provider,
        account_id,
        &email,
        provider_override.as_ref(),
    )
    .await?;

    let mut opened_in_profile = false;
    if prefer_account_browser && !browser_coord.is_profile_probing(&browser::profile_key(&email)) {
        let auth_url = info.authorize_url.clone();
        let email_clone = email.clone();
        let open_res = tauri::async_runtime::spawn_blocking(move || {
            let browser_path = browser::effective_browser(&browser_settings);
            browser::open_profile_with_url(
                browser_path.as_deref(),
                &browser::profiles_root(&browser_settings),
                &email_clone,
                &auth_url,
            )
        })
        .await;
        if matches!(open_res, Ok(Ok(_))) {
            opened_in_profile = true;
        }
    }

    if !opened_in_profile {
        open_external_url(info.authorize_url.clone())?;
    }
    Ok(info)
}

#[tauri::command]
pub fn get_account_oauth_status(
    db: State<Database>,
    oauth: State<AiOAuthManager>,
    session_id: String,
) -> Result<OAuthStatusInfo, String> {
    let status = oauth.get_status(&session_id);
    if status.status == "connected" {
        if let Some((account_id, provider, tokens)) = oauth.take_account_tokens(&session_id) {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            assets_db::save_account_oauth_tokens(&conn, account_id, &provider, &tokens)?;
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn complete_account_oauth(
    db: State<'_, Database>,
    oauth: State<'_, AiOAuthManager>,
    session_id: String,
    callback_input: String,
) -> Result<AccountProbeView, String> {
    let (account_id, provider, tokens) =
        ai_quota::complete_account_oauth_manual(&oauth, &session_id, &callback_input).await?;
    let save_res = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        assets_db::save_account_oauth_tokens(&conn, account_id, &provider, &tokens)
    };
    match save_res {
        Ok(view) => {
            oauth.mark_session_connected(&session_id);
            Ok(view)
        }
        Err(err) => {
            oauth.mark_session_error(&session_id, err.clone());
            Err(err)
        }
    }
}

#[tauri::command]
pub fn cancel_account_oauth(oauth: State<AiOAuthManager>, session_id: String) -> Result<(), String> {
    oauth.cancel(&session_id);
    Ok(())
}

#[tauri::command]
pub fn disconnect_account_oauth(
    db: State<Database>,
    account_id: i64,
    provider: String,
) -> Result<AccountProbeView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::disconnect_account_oauth(&conn, account_id, &provider)
}

#[tauri::command]
pub async fn probe_account(
    db: State<'_, Database>,
    in_flight: State<'_, AccountProbeInFlight>,
    browser_coord: State<'_, BrowserProbeCoordinator>,
    account_id: i64,
    options: Option<AccountProbeOptions>,
    generation: u64,
) -> Result<AccountProbeRunResult, String> {
    let _operation = crate::commands::account_operation(generation)?;
    account_probe::probe_single_account(
        &db,
        &in_flight,
        &browser_coord,
        account_id,
        options.unwrap_or_default(),
    )
    .await
}

#[tauri::command]
pub fn apply_detected_account_status(
    db: State<Database>,
    generation: u64,
    account_id: i64,
) -> Result<ApplyDetectedStatusResult, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    let (account, probe) = assets_db::apply_detected_account_status_manual(&conn, account_id)?;
    Ok(ApplyDetectedStatusResult { account, probe })
}

#[tauri::command]
pub fn set_account_manual_status_lock(
    db: State<Database>,
    account_id: i64,
    locked: bool,
    generation: u64,
) -> Result<AccountProbeView, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::set_account_manual_status_lock(&conn, account_id, locked)
}

// ─── 浏览器自动化调度中心 ────────────────────────────────────────

#[tauri::command]
pub fn get_automation_settings(db: State<Database>) -> Result<AutomationSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_automation_settings(&conn)
}

#[tauri::command]
pub fn save_automation_settings(
    db: State<Database>,
    settings: AutomationSettingsInput,
) -> Result<AutomationSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::save_automation_settings(&conn, &settings)
}

#[tauri::command]
pub async fn start_automation_job(
    app: AppHandle,
    mgr: State<'_, BrowserAutomationManager>,
    request: StartAutomationJobRequest,
    generation: u64,
) -> Result<AutomationJobSnapshot, String> {
    let inner_mgr = (*mgr).clone();
    tauri::async_runtime::spawn_blocking(move || inner_mgr.start_job(app, request, generation))
        .await
        .map_err(|e| format!("启动自动化任务线程异常：{}", e))?
}

#[tauri::command]
pub fn get_automation_job_state(
    mgr: State<BrowserAutomationManager>,
) -> Result<Option<AutomationJobSnapshot>, String> {
    Ok(mgr.get_job_state())
}

#[tauri::command]
pub fn pause_automation_job(
    app: AppHandle,
    mgr: State<BrowserAutomationManager>,
) -> Result<Option<AutomationJobSnapshot>, String> {
    Ok(mgr.pause_job(&app))
}

#[tauri::command]
pub fn resume_automation_job(
    app: AppHandle,
    mgr: State<BrowserAutomationManager>,
) -> Result<Option<AutomationJobSnapshot>, String> {
    Ok(mgr.resume_job(&app))
}

#[tauri::command]
pub fn stop_automation_job(
    app: AppHandle,
    mgr: State<BrowserAutomationManager>,
) -> Result<Option<AutomationJobSnapshot>, String> {
    Ok(mgr.stop_job(&app))
}

#[tauri::command]
pub fn focus_automation_window(
    db: State<Database>,
    mgr: State<BrowserAutomationManager>,
    account_id: i64,
) -> Result<bool, String> {
    mgr.focus_window(&db, account_id)
}

#[tauri::command]
pub fn scan_resume_automation_item(
    app: AppHandle,
    mgr: State<BrowserAutomationManager>,
    account_id: i64,
) -> Result<bool, String> {
    mgr.scan_resume_item(&app, account_id)
}

#[tauri::command]
pub fn skip_automation_item(
    mgr: State<BrowserAutomationManager>,
    account_id: i64,
) -> Result<bool, String> {
    mgr.skip_item(account_id)
}

// ─── Google 协议直连与 Cookie 会话仓 ────────────────────────────────

const MAX_FIREFOX_SYNC_DETAILS: usize = 30;
const MAX_FIREFOX_SYNC_CANDIDATES: usize = 200;
const MAX_RAW_COOKIES_IMPORT_BYTES: usize = 2 * 1024 * 1024;
const FIREFOX_LIST_ACCOUNTS_URL: &str =
    "https://accounts.google.com/ListAccounts?gpsia=1&source=ogb&mo=1&origin=https://accounts.google.com";
const MAX_LIST_ACCOUNTS_DISCOVERY_BYTES: usize = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ProtocolProxyTestResult {
    pub ok: bool,
    pub status_code: Option<u16>,
    pub elapsed_ms: u64,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ImportAccountCookiesInput {
    #[serde(default)]
    pub raw_cookies: Option<String>,
    #[serde(default)]
    pub firefox_profile_path: Option<String>,
    #[serde(default)]
    pub verify_now: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SyncFirefoxCookiesResult {
    pub scanned: usize,
    pub matched: usize,
    pub imported: usize,
    pub failed: usize,
    pub details: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ProtocolSessionVerifyCommandResult {
    pub ok: bool,
    pub status: String,
    pub verified_email: Option<String>,
    pub message: Option<String>,
    pub checked_at: String,
    pub summary: AccountCookieSummary,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct AntigravityAppealCommandResult {
    pub mode: String,
    pub ok: bool,
    pub needs_login: bool,
    pub appeal_page_ok: bool,
    pub appeal_page_outcome: String,
    pub appeal_page_message: String,
    pub form_ok: bool,
    pub form_already_submitted: bool,
    pub form_message: String,
    pub summary_outcome: String,
    pub checked_at: String,
    pub probe: AccountProbeView,
}

fn protocol_runtime_config_from_settings(settings: &ProtocolSettings) -> ProtocolRuntimeConfig {
    ProtocolRuntimeConfig {
        proxy_url: settings.proxy_url.clone(),
        timeout_secs: settings.request_timeout_sec,
        user_agent: None,
    }
}

async fn parse_stored_cookies_or_reload_firefox(
    stored: Option<&StoredAccountCookies>,
) -> Result<(Vec<GoogleCookie>, bool, Option<String>), String> {
    if let Some(record) = stored {
        if record.status.trim().eq_ignore_ascii_case("mismatch") {
            return Err(
                "已保存的 Cookie 与当前账号不匹配，请重新导入该账号的正确 Cookie".to_string(),
            );
        }
        let raw_json = record.cookies_json.trim();
        if !raw_json.is_empty() {
            if let Ok(parsed) = serde_json::from_str::<Vec<GoogleCookie>>(raw_json) {
                let cleaned = google_protocol::cookies::sanitize_and_dedupe_cookies(parsed);
                if google_protocol::cookies::has_valid_google_auth_cookies(&cleaned) {
                    return Ok((cleaned, false, record.source_path.clone()));
                }
            }
        }
        if let Some(ref src_path) = record.source_path {
            let trimmed = src_path.trim().to_string();
            if !trimmed.is_empty() {
                let path_for_io = PathBuf::from(&trimmed);
                let reloaded_res = tokio::task::spawn_blocking(move || {
                    google_protocol::cookies::read_firefox_profile_cookies(&path_for_io)
                })
                .await
                .map_err(|e| format!("读取 Firefox Cookie 线程异常: {e}"))?;
                if let Ok(reloaded) = reloaded_res {
                    if google_protocol::cookies::has_valid_google_auth_cookies(&reloaded) {
                        return Ok((reloaded, true, Some(trimmed)));
                    }
                }
            }
        }
    }
    Err("该账号尚未保存 Google Cookie，请先导入 Cookie 或运行自动登录".to_string())
}

fn stored_cookies_verified_for_email(
    stored: Option<&StoredAccountCookies>,
    reloaded_from_firefox: bool,
    target_email: &str,
) -> bool {
    if reloaded_from_firefox {
        return false;
    }
    let Some(record) = stored else {
        return false;
    };
    if !record.status.trim().eq_ignore_ascii_case("valid") {
        return false;
    }
    let Some(verified) = record
        .verified_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    canonicalize_google_email_local(verified) == canonicalize_google_email_local(target_email)
}

async fn ensure_session_verified_before_protocol_op(
    db: &State<'_, Database>,
    account_id: i64,
    email: &str,
    stored: Option<&StoredAccountCookies>,
    reloaded_from_firefox: bool,
    reloaded_source_path: Option<&str>,
    jar: &Arc<GoogleCookieJar>,
    runtime_cfg: &ProtocolRuntimeConfig,
) -> Result<(), String> {
    if stored_cookies_verified_for_email(stored, reloaded_from_firefox, email) {
        return Ok(());
    }

    let verify_res =
        google_protocol::session::verify_google_session(Arc::clone(jar), email, runtime_cfg).await;
    let checked_at = Utc::now().to_rfc3339();

    match verify_res {
        Ok(res) => {
            let final_verified_email = res.verified_email.as_deref().or(Some(email));
            let snapshot = jar.snapshot();
            let snapshot_json = serde_json::to_string(&snapshot)
                .map_err(|e| format!("序列化 Cookie 失败: {e}"))?;

            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if !assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
                return Err("校验期间该账号邮箱已变更或账号已删除，已中止操作".to_string());
            }
            if reloaded_from_firefox {
                let _ = assets_db::save_account_cookies(
                    &conn,
                    account_id,
                    &snapshot_json,
                    snapshot.len() as i64,
                    "firefox_sqlite",
                    reloaded_source_path,
                    final_verified_email,
                    "valid",
                    &checked_at,
                );
            }
            let _ = assets_db::update_account_cookie_status(
                &conn,
                account_id,
                &res.status,
                final_verified_email,
                &res.checked_at,
            );
            if res.status == "valid" {
                let _ = assets_db::save_account_browser_login_status(
                    &conn,
                    account_id,
                    "logged_in",
                    &res.checked_at,
                );
            }
            if !reloaded_from_firefox {
                persist_dirty_cookies_if_changed(&conn, account_id, jar);
            }
            Ok(())
        }
        Err(err) => {
            if let Some(cookie_status) = map_protocol_err_to_cookie_status(&err) {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
                    let _ = assets_db::update_account_cookie_status(
                        &conn,
                        account_id,
                        cookie_status,
                        None,
                        &checked_at,
                    );
                }
            }
            Err(format!("会话归属核验未通过，已中止操作：{}", err.to_user_message()))
        }
    }
}

fn persist_dirty_cookies_if_changed(
    conn: &rusqlite::Connection,
    account_id: i64,
    jar: &GoogleCookieJar,
) {
    if !jar.is_dirty() {
        return;
    }
    let snapshot = jar.snapshot();
    if snapshot.is_empty() {
        return;
    }
    if let Ok(json) = serde_json::to_string(&snapshot) {
        let _ = assets_db::update_account_cookies_json_only(
            conn,
            account_id,
            &json,
            snapshot.len() as i64,
        );
    }
}

fn map_protocol_err_to_cookie_status(err: &ProtocolError) -> Option<&'static str> {
    match err {
        ProtocolError::Unauthenticated(_) | ProtocolError::NoCookies(_) => Some("expired"),
        ProtocolError::ReauthRequired(_) => Some("reauth_required"),
        ProtocolError::AccountMismatch(_) => Some("mismatch"),
        ProtocolError::RateLimited(_) | ProtocolError::Network(_) | ProtocolError::Parse(_) => None,
    }
}

fn canonicalize_google_email_local(email: &str) -> String {
    let lower = email.trim().to_ascii_lowercase();
    if let Some((local, domain)) = lower.split_once('@') {
        if domain == "gmail.com" || domain == "googlemail.com" {
            let clean_local: String = local.chars().filter(|&c| c != '.').collect();
            return format!("{}@gmail.com", clean_local);
        }
    }
    lower
}

fn parse_gaia_flag_local(val: Option<&serde_json::Value>) -> Option<bool> {
    let v = val?;
    match v {
        serde_json::Value::Bool(b) => Some(*b),
        serde_json::Value::Number(n) => {
            if n.as_i64() == Some(1) || n.as_f64() == Some(1.0) {
                Some(true)
            } else if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                Some(false)
            } else {
                None
            }
        }
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

async fn discover_active_google_emails_from_cookies(
    jar: Arc<GoogleCookieJar>,
    config: &ProtocolRuntimeConfig,
) -> Result<Vec<String>, ProtocolError> {
    let client = google_protocol::client::build_protocol_client(jar, config)?;
    let resp = client
        .post(FIREFOX_LIST_ACCOUNTS_URL)
        .header("User-Agent", config.effective_user_agent())
        .header("Origin", "https://accounts.google.com")
        .header("Referer", "https://accounts.google.com/")
        .header("Accept", "*/*")
        .header("X-Same-Domain", "1")
        .header(
            "Content-Type",
            "application/x-www-form-urlencoded;charset=utf-8",
        )
        .body("")
        .send()
        .await
        .map_err(|e| ProtocolError::Network(format!("反查 Google 账号列表失败: {e}")))?;

    if !resp.status().is_success() {
        return Err(ProtocolError::Network(format!(
            "反查 Google 账号列表返回 HTTP {}",
            resp.status().as_u16()
        )));
    }

    let body =
        google_protocol::client::read_body_limited(resp, MAX_LIST_ACCOUNTS_DISCOVERY_BYTES).await?;
    let cleaned = colab_probe::strip_xssi_prefix(&body);
    let parsed: serde_json::Value = serde_json::from_str(cleaned)
        .map_err(|_| ProtocolError::Parse("ListAccounts 响应格式无法解析".to_string()))?;
    let Some(arr) = parsed.as_array() else {
        return Ok(Vec::new());
    };
    if arr.first().and_then(|v| v.as_str()) != Some("gaia.l.a.r") {
        return Ok(Vec::new());
    }
    let Some(accounts) = arr.get(1).and_then(|v| v.as_array()) else {
        return Ok(Vec::new());
    };

    let mut emails = Vec::new();
    for entry in accounts {
        let Some(row) = entry.as_array() else {
            continue;
        };
        let is_active = parse_gaia_flag_local(row.get(9)) == Some(true)
            && parse_gaia_flag_local(row.get(14)) != Some(true);
        if !is_active {
            continue;
        }
        if let Some(email) = row
            .get(3)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            emails.push(email.to_ascii_lowercase());
        }
    }
    Ok(emails)
}

fn push_sync_detail(details: &mut Vec<String>, msg: String) {
    if details.len() < MAX_FIREFOX_SYNC_DETAILS {
        details.push(msg);
    }
}

#[tauri::command]
pub fn get_protocol_settings(db: State<Database>) -> Result<ProtocolSettings, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_protocol_settings(&conn)
}

#[tauri::command]
pub fn save_protocol_settings(
    db: State<Database>,
    settings: ProtocolSettingsInput,
) -> Result<ProtocolSettings, String> {
    let mut normalized_input = settings;
    if let Some(ref raw) = normalized_input.proxy_url {
        if !raw.trim().is_empty() {
            let normalized = google_protocol::client::normalize_proxy_url(raw)?;
            normalized_input.proxy_url = Some(normalized.unwrap_or_default());
        }
    }

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::save_protocol_settings(&conn, &normalized_input)
}

#[tauri::command]
pub async fn test_protocol_proxy(
    db: State<'_, Database>,
    proxy_url: Option<String>,
) -> Result<ProtocolProxyTestResult, String> {
    let (saved_proxy, timeout_secs) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        (settings.proxy_url, settings.request_timeout_sec)
    };

    let effective_raw: Option<String> = match proxy_url {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
        None => saved_proxy,
    };

    let effective_proxy = match effective_raw.as_deref() {
        Some(raw) => match google_protocol::client::normalize_proxy_url(raw) {
            Ok(norm) => norm,
            Err(err) => {
                return Ok(ProtocolProxyTestResult {
                    ok: false,
                    status_code: None,
                    elapsed_ms: 0,
                    message: err,
                });
            }
        },
        None => None,
    };

    match google_protocol::client::test_proxy_connectivity(effective_proxy.as_deref(), timeout_secs)
        .await
    {
        Ok((status_code, elapsed_ms)) => {
            let mode_label = if effective_proxy.is_some() {
                "代理"
            } else {
                "直连"
            };
            let ok = (200..400).contains(&status_code);
            let message = if ok {
                format!(
                    "{}连通正常（HTTP {}，耗时 {} ms）",
                    mode_label, status_code, elapsed_ms
                )
            } else {
                format!(
                    "{}返回异常状态码 HTTP {}（耗时 {} ms）",
                    mode_label, status_code, elapsed_ms
                )
            };
            Ok(ProtocolProxyTestResult {
                ok,
                status_code: Some(status_code),
                elapsed_ms,
                message,
            })
        }
        Err(err) => Ok(ProtocolProxyTestResult {
            ok: false,
            status_code: None,
            elapsed_ms: 0,
            message: err,
        }),
    }
}

#[tauri::command]
pub fn get_account_cookie_summary(
    db: State<Database>,
    account_id: i64,
) -> Result<AccountCookieSummary, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::get_account_cookie_summary(&conn, account_id)
}

#[tauri::command]
pub async fn import_account_cookies(
    db: State<'_, Database>,
    account_id: i64,
    input: ImportAccountCookiesInput,
    generation: u64,
) -> Result<AccountCookieSummary, String> {
    let _operation = crate::commands::account_operation(generation)?;
    let raw_cookies_opt = input
        .raw_cookies
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let firefox_path_opt = input
        .firefox_profile_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (cookies, source, source_path): (Vec<GoogleCookie>, &'static str, Option<String>) =
        if let Some(raw) = raw_cookies_opt {
            if raw.len() > MAX_RAW_COOKIES_IMPORT_BYTES {
                return Err(
                    "Cookie 文本过大（上限 2MB），请仅粘贴 Google 域名相关 Cookie".to_string(),
                );
            }
            let parsed = google_protocol::cookies::parse_manual_cookies_auto(raw)?;
            (parsed, "manual_import", None)
        } else if let Some(path_str) = firefox_path_opt {
            let path_owned = PathBuf::from(path_str);
            let parsed = tokio::task::spawn_blocking(move || {
                google_protocol::cookies::read_firefox_profile_cookies(&path_owned)
            })
            .await
            .map_err(|e| format!("后台读取 Firefox Cookie 失败: {e}"))??;
            (parsed, "firefox_sqlite", Some(path_str.to_string()))
        } else {
            return Err("请提供 Cookie 文本或 Firefox 配置目录路径".to_string());
        };

    if cookies.is_empty() {
        return Err("未解析到任何有效的未过期 Google Cookie".to_string());
    }
    if !google_protocol::cookies::has_valid_google_auth_cookies(&cookies) {
        return Err(
            "未检测到关键 Google 鉴权 Cookie（SID / HSID / SSID / SAPISID / __Secure-1PSID / __Secure-3PSID），请确认已登录 Google 账号后重新导出"
                .to_string(),
        );
    }

    let (email, runtime_cfg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        (
            account.email,
            protocol_runtime_config_from_settings(&settings),
        )
    };

    if input.verify_now.unwrap_or(true) {
        let jar = Arc::new(GoogleCookieJar::new(cookies.clone()));
        let verify_res =
            google_protocol::session::verify_google_session(Arc::clone(&jar), &email, &runtime_cfg)
                .await;
        let now_rfc3339 = Utc::now().to_rfc3339();

        match verify_res {
            Err(ProtocolError::AccountMismatch(msg)) => {
                let detail = if msg.trim().is_empty() {
                    "导入的 Cookie 属于其他 Google 账号，已拒绝写入以保护当前账号原有 Cookie"
                        .to_string()
                } else {
                    format!(
                        "导入的 Cookie 与目标账号不匹配（{}），已拒绝写入以保护当前账号原有 Cookie",
                        msg.trim()
                    )
                };
                return Err(detail);
            }
            Ok(res) => {
                let final_cookies = jar.snapshot();
                let to_save = if final_cookies.is_empty() {
                    &cookies
                } else {
                    &final_cookies
                };
                let cookies_json = serde_json::to_string(to_save)
                    .map_err(|e| format!("序列化 Cookie 失败: {e}"))?;
                let verified_email = res.verified_email.as_deref().or(Some(email.as_str()));

                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if !assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
                    return Err("导入校验期间该账号邮箱已变更或账号已删除，已放弃写入".to_string());
                }
                let _ = assets_db::save_account_cookies(
                    &conn,
                    account_id,
                    &cookies_json,
                    to_save.len() as i64,
                    source,
                    source_path.as_deref(),
                    verified_email,
                    "valid",
                    &now_rfc3339,
                )?;
                let _ = assets_db::update_account_cookie_status(
                    &conn,
                    account_id,
                    "valid",
                    verified_email,
                    &res.checked_at,
                );
                let _ = assets_db::save_account_browser_login_status(
                    &conn,
                    account_id,
                    "logged_in",
                    &res.checked_at,
                );
                return assets_db::get_account_cookie_summary(&conn, account_id);
            }
            Err(err) => {
                let cookies_json = serde_json::to_string(&cookies)
                    .map_err(|e| format!("序列化 Cookie 失败: {e}"))?;
                let cookie_status_opt = map_protocol_err_to_cookie_status(&err);
                let save_status = cookie_status_opt.unwrap_or("unknown");

                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if !assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
                    return Err("导入校验期间该账号邮箱已变更或账号已删除，已放弃写入".to_string());
                }
                let _ = assets_db::save_account_cookies(
                    &conn,
                    account_id,
                    &cookies_json,
                    cookies.len() as i64,
                    source,
                    source_path.as_deref(),
                    None,
                    save_status,
                    &now_rfc3339,
                )?;
                if let Some(cookie_status) = cookie_status_opt {
                    let _ = assets_db::update_account_cookie_status(
                        &conn,
                        account_id,
                        cookie_status,
                        None,
                        &now_rfc3339,
                    );
                }
                return assets_db::get_account_cookie_summary(&conn, account_id);
            }
        }
    }

    let cookies_json =
        serde_json::to_string(&cookies).map_err(|e| format!("序列化 Cookie 失败: {e}"))?;
    let now_rfc3339 = Utc::now().to_rfc3339();
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if !assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
        return Err("导入期间该账号邮箱已变更或账号已删除，已放弃写入".to_string());
    }
    assets_db::save_account_cookies(
        &conn,
        account_id,
        &cookies_json,
        cookies.len() as i64,
        source,
        source_path.as_deref(),
        None,
        "unknown",
        &now_rfc3339,
    )
}

#[tauri::command]
pub async fn sync_firefox_profile_cookies(
    db: State<'_, Database>,
    root_dir: Option<String>,
    generation: u64,
) -> Result<SyncFirefoxCookiesResult, String> {
    let _operation = crate::commands::account_operation(generation)?;
    let (settings, accounts) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        let accounts = database::query_accounts(&conn, None)?;
        (settings, accounts)
    };

    let resolved_root = root_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| settings.firefox_profile_root.clone())
        .ok_or_else(|| "请先指定或保存 Firefox 配置根目录路径".to_string())?;

    let root_path = PathBuf::from(&resolved_root);
    if !root_path.exists() {
        return Err(format!(
            "指定的目录不存在: {}",
            root_path.display()
        ));
    }

    let mut candidate_dirs: Vec<PathBuf> = Vec::new();
    let mut candidate_truncated = false;
    if root_path.is_file() {
        if root_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("cookies.sqlite"))
        {
            if let Some(parent) = root_path.parent() {
                candidate_dirs.push(parent.to_path_buf());
            }
        } else {
            return Err("请选择 Camoufox/Firefox 配置目录或 cookies.sqlite 文件".to_string());
        }
    } else {
        if root_path.join("cookies.sqlite").is_file() {
            candidate_dirs.push(root_path.clone());
        }
        let entries = std::fs::read_dir(&root_path)
            .map_err(|e| format!("读取 Firefox 配置目录失败 {}: {}", root_path.display(), e))?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() && p.join("cookies.sqlite").is_file() {
                candidate_dirs.push(p);
            }
        }
    }
    candidate_dirs.sort();
    let total_candidates = candidate_dirs.len();
    if total_candidates > MAX_FIREFOX_SYNC_CANDIDATES {
        candidate_dirs.truncate(MAX_FIREFOX_SYNC_CANDIDATES);
        candidate_truncated = true;
    }

    let mut by_full_email: HashMap<String, (i64, String)> = HashMap::new();
    let mut by_canonical_email: HashMap<String, (i64, String)> = HashMap::new();
    let mut by_profile_key: HashMap<String, (i64, String)> = HashMap::new();
    let mut by_local_prefix: HashMap<String, Option<(i64, String)>> = HashMap::new();

    for acc in &accounts {
        let email_lower = acc.email.trim().to_ascii_lowercase();
        if email_lower.is_empty() {
            continue;
        }
        let pair = (acc.id, acc.email.clone());
        by_full_email.insert(email_lower.clone(), pair.clone());
        by_canonical_email.insert(canonicalize_google_email_local(&email_lower), pair.clone());
        by_profile_key.insert(browser::profile_key(&acc.email), pair.clone());
        if let Some((local, _)) = email_lower.split_once('@') {
            if !local.is_empty() {
                by_local_prefix
                    .entry(local.to_string())
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(pair));
            }
        }
    }

    let runtime_cfg = protocol_runtime_config_from_settings(&settings);
    let mut result = SyncFirefoxCookiesResult {
        scanned: candidate_dirs.len(),
        matched: 0,
        imported: 0,
        failed: 0,
        details: Vec::new(),
    };
    if candidate_truncated {
        push_sync_detail(
            &mut result.details,
            format!(
                "[提示] 候选目录共 {} 个，已达单次扫描上限，仅扫描前 {} 个",
                total_candidates, MAX_FIREFOX_SYNC_CANDIDATES
            ),
        );
    }

    for dir in candidate_dirs {
        let dir_str = dir.to_string_lossy().to_string();
        let dir_name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        let dir_for_read = dir.clone();
        let cookies = match tokio::task::spawn_blocking(move || {
            google_protocol::cookies::read_firefox_profile_cookies(&dir_for_read)
        })
        .await
        .map_err(|e| format!("后台读取失败: {e}"))
        .and_then(|inner| inner)
        {
            Ok(c) => c,
            Err(err) => {
                result.failed += 1;
                push_sync_detail(
                    &mut result.details,
                    format!("[读取失败] {}: {}", dir_name, err),
                );
                continue;
            }
        };

        if cookies.is_empty() || !google_protocol::cookies::has_valid_google_auth_cookies(&cookies)
        {
            push_sync_detail(
                &mut result.details,
                format!("[跳过] {}: 无有效 Google 鉴权 Cookie", dir_name),
            );
            continue;
        }

        let mut matched_account: Option<(i64, String)> = by_full_email
            .get(&dir_name)
            .cloned()
            .or_else(|| by_profile_key.get(&dir_name).cloned())
            .or_else(|| {
                by_local_prefix
                    .get(&dir_name)
                    .and_then(|slot| slot.clone())
            });
        let mut verified_email: Option<String> = None;
        let mut status = "unknown";
        let mut multi_account_skipped = false;

        if matched_account.is_none() {
            let jar = Arc::new(GoogleCookieJar::new(cookies.clone()));
            match discover_active_google_emails_from_cookies(jar, &runtime_cfg).await {
                Ok(active_emails) => {
                    if let Some(primary) = active_emails.first() {
                        let canonical_primary = canonicalize_google_email_local(primary);
                        if let Some(found) = by_full_email
                            .get(primary)
                            .or_else(|| by_canonical_email.get(&canonical_primary))
                            .cloned()
                        {
                            matched_account = Some(found);
                            verified_email = Some(primary.clone());
                            status = "valid";
                        } else if active_emails.len() > 1 {
                            let secondary_in_db = active_emails[1..].iter().any(|sec| {
                                let canonical_sec = canonicalize_google_email_local(sec);
                                by_full_email.contains_key(sec)
                                    || by_canonical_email.contains_key(&canonical_sec)
                            });
                            if secondary_in_db {
                                multi_account_skipped = true;
                                push_sync_detail(
                                    &mut result.details,
                                    format!(
                                        "[跳过] {}: 跳过（多账号会话，默认主账号不在本库）",
                                        dir_name
                                    ),
                                );
                            }
                        }
                    }
                }
                Err(err) => {
                    push_sync_detail(
                        &mut result.details,
                        format!("[反查失败] {}: {}", dir_name, err),
                    );
                }
            }
        }

        if multi_account_skipped {
            continue;
        }

        let Some((account_id, account_email)) = matched_account else {
            push_sync_detail(
                &mut result.details,
                format!("[未匹配] {}: 未找到对应的本库账号", dir_name),
            );
            continue;
        };

        result.matched += 1;

        let cookies_json = match serde_json::to_string(&cookies) {
            Ok(j) => j,
            Err(err) => {
                result.failed += 1;
                push_sync_detail(
                    &mut result.details,
                    format!("[序列化失败] {}: {}", account_email, err),
                );
                continue;
            }
        };

        let extracted_at = Utc::now().to_rfc3339();
        let save_res: Result<bool, String> = {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if !assets_db::verify_account_email_unchanged(&conn, account_id, &account_email)? {
                Ok(false)
            } else {
                assets_db::save_account_cookies(
                    &conn,
                    account_id,
                    &cookies_json,
                    cookies.len() as i64,
                    "firefox_sqlite",
                    Some(&dir_str),
                    verified_email.as_deref(),
                    status,
                    &extracted_at,
                )?;
                if status == "valid" {
                    let _ = assets_db::update_account_cookie_status(
                        &conn,
                        account_id,
                        "valid",
                        verified_email.as_deref(),
                        &extracted_at,
                    );
                    let _ = assets_db::save_account_browser_login_status(
                        &conn,
                        account_id,
                        "logged_in",
                        &extracted_at,
                    );
                }
                Ok(true)
            }
        };

        match save_res {
            Ok(true) => {
                result.imported += 1;
                push_sync_detail(
                    &mut result.details,
                    format!(
                        "[已导入] {} ← {} ({} 条 Cookie)",
                        account_email,
                        dir_name,
                        cookies.len()
                    ),
                );
            }
            Ok(false) => {
                push_sync_detail(
                    &mut result.details,
                    format!(
                        "[跳过] {}: 同步期间该账号邮箱已变更或账号已删除，已放弃写入",
                        account_email
                    ),
                );
            }
            Err(err) => {
                result.failed += 1;
                push_sync_detail(
                    &mut result.details,
                    format!("[保存失败] {}: {}", account_email, err),
                );
            }
        }
    }

    Ok(result)
}

#[tauri::command]
pub async fn verify_account_cookie_session(
    db: State<'_, Database>,
    account_id: i64,
    generation: u64,
) -> Result<ProtocolSessionVerifyCommandResult, String> {
    let _operation = crate::commands::account_operation(generation)?;
    let (email, stored, runtime_cfg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        let stored = assets_db::get_account_cookies(&conn, account_id)?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        (
            account.email,
            stored,
            protocol_runtime_config_from_settings(&settings),
        )
    };

    let (cookies, reloaded_from_firefox, reloaded_source_path) =
        parse_stored_cookies_or_reload_firefox(stored.as_ref()).await?;

    let jar = Arc::new(GoogleCookieJar::new(cookies));
    let verify_res =
        google_protocol::session::verify_google_session(Arc::clone(&jar), &email, &runtime_cfg)
            .await;
    let checked_at = Utc::now().to_rfc3339();

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let email_unchanged = assets_db::verify_account_email_unchanged(&conn, account_id, &email)?;

    match verify_res {
        Ok(res) => {
            if email_unchanged {
                let final_verified_email = res.verified_email.as_deref().or(Some(email.as_str()));
                if reloaded_from_firefox {
                    let snapshot = jar.snapshot();
                    let snapshot_json = serde_json::to_string(&snapshot)
                        .map_err(|e| format!("序列化 Cookie 失败: {e}"))?;
                    let _ = assets_db::save_account_cookies(
                        &conn,
                        account_id,
                        &snapshot_json,
                        snapshot.len() as i64,
                        "firefox_sqlite",
                        reloaded_source_path.as_deref(),
                        final_verified_email,
                        &res.status,
                        &res.checked_at,
                    );
                }
                let _ = assets_db::update_account_cookie_status(
                    &conn,
                    account_id,
                    &res.status,
                    final_verified_email,
                    &res.checked_at,
                );
                if res.status == "valid" {
                    let _ = assets_db::save_account_browser_login_status(
                        &conn,
                        account_id,
                        "logged_in",
                        &res.checked_at,
                    );
                }
                if !reloaded_from_firefox {
                    persist_dirty_cookies_if_changed(&conn, account_id, &jar);
                }
            }
            let summary = assets_db::get_account_cookie_summary(&conn, account_id)?;
            Ok(ProtocolSessionVerifyCommandResult {
                ok: res.ok,
                status: res.status,
                verified_email: res.verified_email,
                message: res.message,
                checked_at: res.checked_at,
                summary,
            })
        }
        Err(err) => {
            let status_str = map_protocol_err_to_cookie_status(&err)
                .unwrap_or("error")
                .to_string();
            if email_unchanged {
                if let Some(cookie_status) = map_protocol_err_to_cookie_status(&err) {
                    let _ = assets_db::update_account_cookie_status(
                        &conn,
                        account_id,
                        cookie_status,
                        None,
                        &checked_at,
                    );
                }
            }
            let summary = assets_db::get_account_cookie_summary(&conn, account_id)?;
            Ok(ProtocolSessionVerifyCommandResult {
                ok: false,
                status: status_str,
                verified_email: None,
                message: Some(err.to_user_message()),
                checked_at,
                summary,
            })
        }
    }
}

#[tauri::command]
pub fn clear_account_cookies(
    db: State<Database>,
    account_id: i64,
    generation: u64,
) -> Result<AccountCookieSummary, String> {
    let conn = crate::commands::account_connection(&db, generation)?;
    assets_db::clear_account_cookies(&conn, account_id)
}

#[tauri::command]
pub async fn submit_antigravity_appeal(
    db: State<'_, Database>,
    account_id: i64,
    mode: Option<String>,
    generation: u64,
) -> Result<AntigravityAppealCommandResult, String> {
    let _operation = crate::commands::account_operation(generation)?;
    let (email, stored, runtime_cfg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        let stored = assets_db::get_account_cookies(&conn, account_id)?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        (
            account.email,
            stored,
            protocol_runtime_config_from_settings(&settings),
        )
    };

    let (cookies, reloaded_from_firefox, reloaded_source_path) =
        parse_stored_cookies_or_reload_firefox(stored.as_ref()).await?;
    let jar = Arc::new(GoogleCookieJar::new(cookies));

    ensure_session_verified_before_protocol_op(
        &db,
        account_id,
        &email,
        stored.as_ref(),
        reloaded_from_firefox,
        reloaded_source_path.as_deref(),
        &jar,
        &runtime_cfg,
    )
    .await?;

    let requested_mode = mode
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("both");

    let appeal_res = google_protocol::appeal::submit_antigravity_appeal(
        Arc::clone(&jar),
        &email,
        requested_mode,
        &runtime_cfg,
    )
    .await;
    let now_rfc3339 = Utc::now().to_rfc3339();

    match appeal_res {
        Ok(res) => {
            let db_outcome =
                google_protocol::appeal::resolve_appeal_db_outcome_from_result(&res).to_string();

            let db_message = if res.mode == "both" && !res.ok && res.appeal_page_ok && !res.form_ok
            {
                let form_detail = if !res.form_message.trim().is_empty() {
                    res.form_message.trim()
                } else {
                    "表单提交失败"
                };
                if res.summary_outcome.trim().is_empty() {
                    format!("官网已提交但表单失败：{}", form_detail)
                } else {
                    format!(
                        "官网已提交但表单失败：{}（{}）",
                        form_detail,
                        res.summary_outcome.trim()
                    )
                }
            } else if res.mode == "form" && !res.ok && res.needs_login {
                if res.summary_outcome.trim().is_empty() {
                    "Google 网页登录态已失效，请重新登录或更新 Cookie 后再提交表单".to_string()
                } else {
                    format!("登录态已失效：{}", res.summary_outcome.trim())
                }
            } else {
                res.summary_outcome.clone()
            };

            let patch = AccountAppealPatch {
                appeal_outcome: Some(db_outcome),
                appeal_mode: Some(res.mode.clone()),
                appeal_message: if db_message.trim().is_empty() {
                    None
                } else {
                    Some(db_message)
                },
                appeal_checked_at: res.checked_at.clone(),
            };

            let probe = {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if !assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
                    return Err("申诉期间该账号邮箱已变更或账号已删除，已放弃写入结果".to_string());
                }
                if res.needs_login {
                    let _ = assets_db::update_account_cookie_status(
                        &conn,
                        account_id,
                        "expired",
                        None,
                        &res.checked_at,
                    );
                } else {
                    persist_dirty_cookies_if_changed(&conn, account_id, &jar);
                }
                assets_db::save_account_appeal_result(&conn, account_id, &patch)?
            };

            Ok(AntigravityAppealCommandResult {
                mode: res.mode,
                ok: res.ok,
                needs_login: res.needs_login,
                appeal_page_ok: res.appeal_page_ok,
                appeal_page_outcome: res.appeal_page_outcome,
                appeal_page_message: res.appeal_page_message,
                form_ok: res.form_ok,
                form_already_submitted: res.form_already_submitted,
                form_message: res.form_message,
                summary_outcome: res.summary_outcome,
                checked_at: res.checked_at,
                probe,
            })
        }
        Err(err) => {
            let err_msg = err.to_user_message();
            let needs_login = err.is_login_error();
            let is_form_mode = requested_mode.eq_ignore_ascii_case("form")
                || requested_mode.eq_ignore_ascii_case("docs");
            let db_outcome =
                google_protocol::appeal::resolve_appeal_db_outcome_from_error(&err).to_string();
            let db_msg = if needs_login && is_form_mode {
                format!("登录态已失效，无法提交解封表单：{}", err_msg)
            } else {
                err_msg.clone()
            };
            let patch = AccountAppealPatch {
                appeal_outcome: Some(db_outcome),
                appeal_mode: Some(requested_mode.to_string()),
                appeal_message: Some(db_msg),
                appeal_checked_at: now_rfc3339.clone(),
            };

            let probe = {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
                    if let Some(cookie_status) = map_protocol_err_to_cookie_status(&err) {
                        let _ = assets_db::update_account_cookie_status(
                            &conn,
                            account_id,
                            cookie_status,
                            None,
                            &now_rfc3339,
                        );
                    }
                    if !err.is_login_error() {
                        persist_dirty_cookies_if_changed(&conn, account_id, &jar);
                    }
                    assets_db::save_account_appeal_result(&conn, account_id, &patch)?
                } else {
                    return Err("申诉期间该账号邮箱已变更或账号已删除，已放弃写入结果".to_string());
                }
            };

            Ok(AntigravityAppealCommandResult {
                mode: requested_mode.to_string(),
                ok: false,
                needs_login,
                appeal_page_ok: false,
                appeal_page_outcome: if needs_login {
                    "needs_login".to_string()
                } else {
                    "failed".to_string()
                },
                appeal_page_message: err_msg.clone(),
                form_ok: false,
                form_already_submitted: false,
                form_message: err_msg.clone(),
                summary_outcome: err_msg,
                checked_at: now_rfc3339,
                probe,
            })
        }
    }
}

#[tauri::command]
pub async fn probe_account_flow(
    db: State<'_, Database>,
    in_flight: State<'_, AccountProbeInFlight>,
    account_id: i64,
    generation: u64,
) -> Result<AccountProbeRunResult, String> {
    let _operation = crate::commands::account_operation(generation)?;
    let _guard = in_flight.try_acquire(account_id)?;

    let (email, stored, runtime_cfg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        let stored = assets_db::get_account_cookies(&conn, account_id)?;
        let settings = assets_db::get_protocol_settings(&conn)?;
        (
            account.email,
            stored,
            protocol_runtime_config_from_settings(&settings),
        )
    };

    let (cookies, reloaded_from_firefox, reloaded_source_path) =
        parse_stored_cookies_or_reload_firefox(stored.as_ref()).await?;
    let jar = Arc::new(GoogleCookieJar::new(cookies));

    ensure_session_verified_before_protocol_op(
        &db,
        account_id,
        &email,
        stored.as_ref(),
        reloaded_from_firefox,
        reloaded_source_path.as_deref(),
        &jar,
        &runtime_cfg,
    )
    .await?;

    let flow_res = google_protocol::flow::probe_flow_credits(Arc::clone(&jar), &runtime_cfg).await;
    let now_rfc3339 = Utc::now().to_rfc3339();

    let mut warnings: Vec<String> = Vec::new();
    let (patch, err_cookie_status, allow_persist_dirty) = match flow_res {
        Ok(res) => (
            AccountFlowPatch {
                flow_credits: res.credits,
                flow_subscription_credits: res.subscription_credits,
                flow_topup_credits: res.top_up_credits,
                flow_paygate_tier: res.user_paygate_tier,
                flow_sku: res.sku,
                flow_service_tier: res.service_tier,
                flow_refresh_time: res.refresh_time,
                flow_status: Some(res.state),
                flow_error: res.error,
                flow_checked_at: res.checked_at,
                clear_credits_on_error: false,
            },
            None,
            true,
        ),
        Err(err) => {
            let msg = err.to_user_message();
            warnings.push(format!("Flow 积分探测失败：{}", msg));
            let flow_status = if err.is_login_error() {
                "unauthenticated"
            } else {
                "error"
            };
            let cookie_status = map_protocol_err_to_cookie_status(&err);
            let can_persist = !err.is_login_error();
            (
                AccountFlowPatch {
                    flow_credits: None,
                    flow_subscription_credits: None,
                    flow_topup_credits: None,
                    flow_paygate_tier: None,
                    flow_sku: None,
                    flow_service_tier: None,
                    flow_refresh_time: None,
                    flow_status: Some(flow_status.to_string()),
                    flow_error: Some(msg),
                    flow_checked_at: now_rfc3339.clone(),
                    clear_credits_on_error: false,
                },
                cookie_status,
                can_persist,
            )
        }
    };

    let (probe, account) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        if !assets_db::verify_account_email_unchanged(&conn, account_id, &email)? {
            return Err("检测期间该账号邮箱已变更或账号已删除，已放弃写入旧检测结果".to_string());
        }
        if let Some(cookie_status) = err_cookie_status {
            let _ = assets_db::update_account_cookie_status(
                &conn,
                account_id,
                cookie_status,
                None,
                &now_rfc3339,
            );
        }
        if allow_persist_dirty {
            persist_dirty_cookies_if_changed(&conn, account_id, &jar);
        }
        let probe = assets_db::save_account_flow_result(&conn, account_id, &patch)?;
        let account = database::get_account_by_id(&conn, account_id)?;
        (probe, account)
    };

    Ok(AccountProbeRunResult {
        probe,
        account,
        status_synced: false,
        membership_refreshed: false,
        entitlement_refreshed: false,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_effective_agent_api_key_prevents_cross_origin_and_clear_leak() {
        let saved_url = "https://api.openai.com/v1";
        let saved_key = "sk-saved-openai-secret-123456";

        // 同源且未传 api_key (None)：允许复用已保存密钥（兼容默认端口与路径变化）
        assert_eq!(
            resolve_effective_agent_api_key("https://api.openai.com/v1", saved_url, None, saved_key),
            saved_key
        );
        assert_eq!(
            resolve_effective_agent_api_key("https://api.openai.com:443/v2", saved_url, None, saved_key),
            saved_key
        );

        // 同源但前端显式传 Some("") / 空白（勾选清除密钥）：绝不回退旧密钥
        assert_eq!(
            resolve_effective_agent_api_key("https://api.openai.com/v1", saved_url, Some(""), saved_key),
            ""
        );
        assert_eq!(
            resolve_effective_agent_api_key("https://api.openai.com/v1", saved_url, Some("   "), saved_key),
            ""
        );

        // 跨源（不同域名、不同端口或不同协议）且未传 api_key (None)：绝不泄露旧密钥
        assert_eq!(
            resolve_effective_agent_api_key("https://other-gateway.example/v1", saved_url, None, saved_key),
            ""
        );
        assert_eq!(
            resolve_effective_agent_api_key("http://127.0.0.1:11434/v1", saved_url, None, saved_key),
            ""
        );
        assert_eq!(
            resolve_effective_agent_api_key("https://api.openai.com:8443/v1", saved_url, None, saved_key),
            ""
        );
        assert_eq!(
            resolve_effective_agent_api_key("http://127.0.0.1:11434/v1", "", None, saved_key),
            ""
        );

        // 跨源但显式提供了新密钥：使用新密钥
        assert_eq!(
            resolve_effective_agent_api_key(
                "https://other-gateway.example/v1",
                saved_url,
                Some("  sk-new-provider-key  "),
                saved_key
            ),
            "sk-new-provider-key"
        );
    }
}
