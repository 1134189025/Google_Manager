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
    self, AccountCategory, AccountCategoryInput, AccountProbeSettings, AccountProbeSettingsInput,
    AccountProbeView, AiSubscription, AiSubscriptionInput, AppMonitorSettings, AutomationSettings,
    AutomationSettingsInput, CloudflareConnectionInput, CloudflareConnectionView, DomainInput,
    DomainItem, PaymentCard, PaymentCardInput, Reminder, ReminderInput, RenewalsSummary,
    ServerInput, ServerItem, ServerProbeUpdate, WorkspaceOverview,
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
use crate::ssh_client::{self, SftpDirListing, SshSessionInfo, SshSessionManager};
use crate::tray::{self, WindowCloseSettings};
use std::path::Path;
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

#[tauri::command]
pub fn get_renewals_summary(
    db: State<Database>,
    within_days: Option<i64>,
) -> Result<RenewalsSummary, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let days = within_days.unwrap_or(90).clamp(1, 3650);
    assets_db::get_renewals_summary(&conn, days, assets_db::today_local())
}

#[tauri::command]
pub fn advance_renewal(
    db: State<Database>,
    kind: String,
    id: i64,
) -> Result<String, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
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
    let (provider, tokens, gemini_override) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let (provider, tokens) = assets_db::get_ai_oauth_credentials(&conn, id)?;
        let ov = if provider == "gemini" {
            ai_quota::load_gemini_oauth_override(&conn)
        } else {
            None
        };
        (provider, tokens, ov)
    };
    if provider == "gemini" {
        let (updated_tokens, outcome) =
            ai_quota::fetch_gemini_cloud_code_with_outcome(tokens, gemini_override.as_ref()).await;
        let patch =
            account_probe::build_antigravity_patch_from_outcome(&outcome, "ai_subscription_sync");
        let err_opt = outcome.usage.as_ref().err().map(String::as_str);

        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let updated_sub = match outcome.usage {
            Ok(ref usage) => assets_db::save_ai_usage_result(&conn, id, &updated_tokens, Ok(usage))?,
            Err(ref err) => assets_db::save_ai_usage_result(&conn, id, &updated_tokens, Err(err))?,
        };
        // 双向联动：将识别出的四档权益与反重力健康状态自动回写关联的谷歌账号
        if let Err(e) = assets_db::sync_account_probe_from_ai_subscription(
            &conn,
            id,
            &updated_tokens,
            &patch,
            err_opt,
        ) {
            log::warn!("AI 订阅刷新同步谷歌账号探针失败 (sub_id={}): {}", id, e);
        }
        return Ok(updated_sub);
    }

    let (updated_tokens, usage_res) =
        ai_quota::fetch_provider_usage(&provider, tokens, gemini_override.as_ref()).await;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    match usage_res {
        Ok(ref usage) => assets_db::save_ai_usage_result(&conn, id, &updated_tokens, Ok(usage)),
        Err(ref err) => assets_db::save_ai_usage_result(&conn, id, &updated_tokens, Err(err)),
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

#[tauri::command]
pub fn get_servers(db: State<Database>, search: Option<String>) -> Result<Vec<ServerItem>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::query_servers(&conn, search.as_deref())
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

#[tauri::command]
pub async fn probe_server(db: State<'_, Database>, id: i64) -> Result<ServerItem, String> {
    let server = load_server_snapshot(&db, id)?;
    match ssh_client::probe_server_remote(&server).await {
        Ok((probe_update, pinned)) => {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if let Some(fp) = pinned {
                assets_db::set_server_host_fingerprint(&conn, id, &fp)?;
            }
            assets_db::save_server_probe_result(&conn, id, &probe_update)
        }
        Err(err) => {
            let is_host_key_changed = err.starts_with("HOST_KEY_CHANGED:");
            let offline_update = ServerProbeUpdate {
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
                probe_error: Some(err.clone()),
            };
            let saved = {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                assets_db::save_server_probe_result(&conn, id, &offline_update)
            };
            if is_host_key_changed {
                Err(err)
            } else {
                saved
            }
        }
    }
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
    let server = load_server_snapshot(&db, server_id)?;
    let (info, pinned) = ssh
        .open_session(app, &server, cols.unwrap_or(100), rows.unwrap_or(30))
        .await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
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
) -> Result<u64, String> {
    let server = load_server_snapshot(&db, server_id)?;
    let (bytes, pinned) =
        ssh_client::sftp_upload_file(&server, &local_path, &remote_path).await?;
    persist_pinned_fingerprint(&db, server_id, pinned)?;
    Ok(bytes)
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

fn urls_share_origin(a: &str, b: &str) -> bool {
    let Ok(ua) = url::Url::parse(a.trim()) else {
        return false;
    };
    let Ok(ub) = url::Url::parse(b.trim()) else {
        return false;
    };
    ua.origin().is_tuple() && ua.origin() == ub.origin()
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
            if urls_share_origin(effective_url, saved_url) {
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
    let cfg = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        agent::load_agent_config(&conn)?
    };
    agent::compact_agent_context(&db, &cfg, instructions.as_deref(), true, None).await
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

    let (cfg, pre_status) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let cfg = agent::load_agent_config(&conn)?;
        let settings = agent::get_agent_settings(&conn)?;
        let status = agent::compute_agent_context_status(&conn, &settings)?;
        (cfg, status)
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
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "compacting",
                "reason": "auto",
                "tokens_before": pre_status.estimated_tokens,
            }),
        );
        match agent::compact_agent_context(&db, &cfg, None, false, Some(&cancel_flag)).await {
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
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "done",
                "cancelled": true,
            }),
        );
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        return agent::query_agent_messages(&conn);
    }

    let (compaction_summary, history, user_msg) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let (latest_comp, history) = agent::active_history_messages(&conn)?;
        let user_msg = agent::insert_agent_message(&conn, "user", &trimmed, &[])?;
        (latest_comp.map(|c| c.summary), history, user_msg)
    };

    let _ = app.emit(
        "agent-stream",
        serde_json::json!({
            "stream_id": stream_id,
            "type": "start",
            "user_message": user_msg,
        }),
    );

    let turn_res = agent::run_agent_chat_turn(
        Some(&app),
        &db,
        cfg,
        compaction_summary,
        history,
        &trimmed,
        &stream_id,
        &cancel_flag,
    )
    .await;
    drop(_stream_guard);

    if let Err(err) = turn_res {
        let _ = app.emit(
            "agent-stream",
            serde_json::json!({
                "stream_id": stream_id,
                "type": "error",
                "error": err,
            }),
        );
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let _ = agent::insert_agent_message(
            &conn,
            "assistant",
            &format!("请求失败：{}", err),
            &[],
        );
    }
    let conn = db.0.lock().map_err(|e| e.to_string())?;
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
) -> Result<AccountCategory, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::create_account_category(&conn, &category)
}

#[tauri::command]
pub fn update_account_category(
    db: State<Database>,
    id: i64,
    category: AccountCategoryInput,
) -> Result<AccountCategory, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    assets_db::update_account_category(&conn, id, &category)
}

#[tauri::command]
pub fn delete_account_category(db: State<Database>, id: i64) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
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
) -> Result<AccountProbeRunResult, String> {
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
    account_id: i64,
) -> Result<ApplyDetectedStatusResult, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let (account, probe) = assets_db::apply_detected_account_status_manual(&conn, account_id)?;
    Ok(ApplyDetectedStatusResult { account, probe })
}

#[tauri::command]
pub fn set_account_manual_status_lock(
    db: State<Database>,
    account_id: i64,
    locked: bool,
) -> Result<AccountProbeView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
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
) -> Result<AutomationJobSnapshot, String> {
    let inner_mgr = (*mgr).clone();
    tauri::async_runtime::spawn_blocking(move || inner_mgr.start_job(app, request))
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
