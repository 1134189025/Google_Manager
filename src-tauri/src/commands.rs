use crate::browser::{self, WithSkips};
use crate::database::{
    self, build_export_accounts_output, Account, AccountHistory, AccountInput, BackupInfo,
    Database, ExportConfig,
};
use crate::profile_occupancy::{self, ProfileLease, ProfileUse};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tauri::State;

// 单进程只管理一个库。代际不随备份回滚；读写门闩只尝试获取，不排队等待恢复。
// 普通命令在 DB 锁内取代际；跨 await 写回的操作保留读许可，但不保留 SQLite 锁。
static GENERATION: tokio::sync::RwLock<u64> = tokio::sync::RwLock::const_new(1);

pub(crate) fn generation() -> Result<tokio::sync::RwLockReadGuard<'static, u64>, String> {
    GENERATION.try_read().map_err(|_| "正在恢复备份，请稍后刷新".to_string())
}

pub(crate) fn account_operation(expected: u64) -> Result<tokio::sync::RwLockReadGuard<'static, u64>, String> {
    let current = generation()?;
    if *current != expected {
        return Err("账号数据已因恢复备份而变更，请刷新后重试".to_string());
    }
    Ok(current)
}

pub(crate) fn account_connection(
    db: &Database,
    expected: u64,
) -> Result<std::sync::MutexGuard<'_, rusqlite::Connection>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    drop(account_operation(expected)?);
    Ok(conn)
}

#[derive(serde::Serialize)]
pub struct AccountSnapshot<T> {
    generation: u64,
    data: T,
}

#[tauri::command]
pub fn get_home_account_summary(
    db: State<Database>,
) -> Result<AccountSnapshot<crate::home_account_summary::HomeAccountSummary>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(AccountSnapshot {
        generation: *generation()?,
        data: crate::home_account_summary::query(&conn).map_err(|e| e.to_string())?,
    })
}

#[tauri::command]
pub fn get_accounts(db: State<Database>, search: Option<String>) -> Result<AccountSnapshot<Vec<Account>>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(AccountSnapshot {
        generation: *generation()?,
        data: database::query_accounts(&conn, search.as_deref())?,
    })
}

#[tauri::command]
pub fn create_account(db: State<Database>, generation: u64, account: AccountInput) -> Result<Account, String> {
    let conn = account_connection(&db, generation)?;
    database::create_account(&conn, &account)
}

// 缺省和 null 都保留当前值，空字符串则明确清空。忽略 id、时间戳等非编辑字段。
#[derive(serde::Deserialize)]
pub struct AccountPatch {
    email: Option<String>,
    password: Option<String>,
    recovery: Option<String>,
    phone: Option<String>,
    secret: Option<String>,
    sms_url: Option<String>,
    reg_year: Option<String>,
    country: Option<String>,
    group_name: Option<String>,
    remark: Option<String>,
    status: Option<String>,
}

#[tauri::command]
pub fn update_account(
    db: State<Database>,
    id: i64,
    generation: u64,
    account: AccountPatch,
) -> Result<Account, String> {
    let conn = account_connection(&db, generation)?;
    let old = database::get_account_by_id(&conn, id)?;
    let account = AccountInput {
        email: account.email.unwrap_or_else(|| old.email.clone()),
        password: account.password.unwrap_or(old.password),
        recovery: account.recovery.or(old.recovery),
        phone: account.phone.or(old.phone),
        secret: account.secret.or(old.secret),
        sms_url: account.sms_url.or(old.sms_url),
        reg_year: account.reg_year.or(old.reg_year),
        country: account.country.or(old.country),
        group_name: account.group_name.or(old.group_name),
        remark: account.remark.or(old.remark),
        status: account.status,
    };
    // 邮箱变化时同步重命名浏览器配置目录；数据库更新失败则改回原名
    let root = browser::profiles_root(&read_browser_settings(&conn)?);
    let old_key = browser::profile_key(&old.email);
    let new_key = browser::profile_key(&account.email);
    let _leases = if old_key == new_key {
        None
    } else {
        let acquire = |key: &str| {
            profile_occupancy::try_acquire(key, ProfileUse::Rename).map_err(|holder| {
                format!("该邮箱对应的浏览器{}，请等待完成后再修改邮箱", holder.describe())
            })
        };
        Some((acquire(&old_key)?, acquire(&new_key)?))
    };
    let renamed =
        browser::rename_for_email_change(&root, &old.email, &account.email, browser::is_running)?;
    database::update_account(&conn, id, &account).inspect_err(|_| {
        if let Some(renamed) = &renamed {
            browser::rollback_rename(renamed);
        }
    })
}

#[tauri::command]
pub fn delete_account(db: State<Database>, generation: u64, id: i64) -> Result<(), String> {
    let conn = account_connection(&db, generation)?;
    database::delete_account(&conn, id)
}

#[tauri::command]
pub fn delete_all_accounts(db: State<Database>, generation: u64) -> Result<usize, String> {
    let conn = account_connection(&db, generation)?;
    database::delete_all_accounts(&conn)
}

#[tauri::command]
pub fn get_deleted_accounts(db: State<Database>) -> Result<AccountSnapshot<Vec<Account>>, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    Ok(AccountSnapshot {
        generation: *generation()?,
        data: database::query_deleted_accounts(&conn)?,
    })
}

#[tauri::command]
pub fn restore_account(db: State<Database>, generation: u64, id: i64) -> Result<Account, String> {
    let conn = account_connection(&db, generation)?;
    database::restore_account(&conn, id)
}

#[tauri::command]
pub fn purge_account(db: State<Database>, generation: u64, id: i64) -> Result<(), String> {
    let conn = account_connection(&db, generation)?;
    database::purge_account(&conn, id)
}

#[tauri::command]
pub fn purge_all_deleted(db: State<Database>, generation: u64) -> Result<usize, String> {
    let conn = account_connection(&db, generation)?;
    database::purge_all_deleted(&conn)
}

#[tauri::command]
pub fn create_backup(db: State<Database>, reason: Option<String>) -> Result<String, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    let path = database::create_backup(&conn, reason.as_deref())?;
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
pub fn list_backups(_db: State<Database>) -> Result<AccountSnapshot<Vec<BackupInfo>>, String> {
    // 即使旧库无法查询账号，仍可从备份清单取得仅供恢复使用的代际。
    let current = generation()?;
    Ok(AccountSnapshot {
        generation: *current,
        data: database::list_backups()?,
    })
}

#[tauri::command]
pub fn restore_backup(
    db: State<Database>,
    mgr: State<crate::automation::BrowserAutomationManager>,
    ssh: State<crate::ssh_client::SshSessionManager>,
    generation: u64,
    backup_name: String,
) -> Result<(), String> {
    let mut current = match GENERATION.try_write() {
        Ok(guard) => guard,
        Err(_) => {
            ssh.ensure_restore_idle()?;
            return Err("账号操作进行中，请稍后再恢复备份".to_string());
        }
    };
    ssh.ensure_restore_idle()?;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if *current != generation {
        return Err("备份已恢复过，请先刷新账号数据".to_string());
    }
    mgr.ensure_restore_idle()?;
    database::restore_backup(&conn, &backup_name)?;
    *current += 1;
    mgr.clear_restored_job();
    let dir = crate::agent::agent_memory_dir();
    if let Err(e) = crate::agent::sync_memory_files_to_dir(&conn, &dir) {
        log::warn!("恢复备份后同步本地记忆文件失败: {}", e);
    }
    Ok(())
}

#[tauri::command]
pub fn toggle_status(
    db: State<Database>,
    id: i64,
    status: Option<String>,
    generation: u64,
) -> Result<Account, String> {
    let conn = account_connection(&db, generation)?;
    database::set_or_cycle_status(&conn, id, status.as_deref())
}

#[tauri::command]
pub fn get_account_history(
    db: State<Database>,
    account_id: i64,
    generation: u64,
) -> Result<Vec<AccountHistory>, String> {
    let conn = account_connection(&db, generation)?;
    database::get_account_history(&conn, account_id)
}

#[tauri::command]
pub fn get_account_by_id(db: State<Database>, generation: u64, id: i64) -> Result<Account, String> {
    let conn = account_connection(&db, generation)?;
    database::get_account_by_id(&conn, id)
}

#[derive(serde::Serialize)]
pub struct TotpResult {
    pub code: String,
    pub remaining: u32,
}

#[tauri::command]
pub fn generate_totp(secret: String) -> Result<TotpResult, String> {
    let result = crate::totp::generate_totp(&secret)?;
    Ok(TotpResult {
        code: result.code,
        remaining: result.remaining,
    })
}

#[derive(serde::Serialize)]
pub struct BatchImportResult {
    pub success_count: i32,
    pub failed_count: i32,
}

#[tauri::command]
pub fn batch_import(
    db: State<Database>,
    accounts: Vec<AccountInput>,
    generation: u64,
) -> Result<BatchImportResult, String> {
    let conn = account_connection(&db, generation)?;
    let (success_count, failed_count) = database::batch_import(&conn, &accounts)?;
    Ok(BatchImportResult {
        success_count,
        failed_count,
    })
}

#[tauri::command]
pub async fn fetch_sms_code(
    db: State<'_, Database>,
    sms: State<'_, crate::sms::SmsService>,
    account_id: i64,
    generation: u64,
) -> Result<crate::sms::SmsFetchResult, String> {
    // 只在块作用域内持有数据库锁，await 之前必须释放，避免网络等待期间阻塞其它命令
    let sms_url = {
        let conn = account_connection(&db, generation)?;
        database::get_account_by_id(&conn, account_id)
            .ok()
            .and_then(|account| account.sms_url)
            .filter(|url| !url.trim().is_empty())
    };

    let Some(sms_url) = sms_url else {
        return Ok(crate::sms::SmsFetchResult::no_config(
            "该账号未配置手机接码地址",
        ));
    };

    Ok(sms.fetch(&sms_url).await)
}

#[tauri::command]
pub fn export_accounts_text(
    db: State<Database>,
    account_ids: Option<Vec<i64>>,
    search: Option<String>,
    config: ExportConfig,
    generation: u64,
) -> Result<String, String> {
    let conn = account_connection(&db, generation)?;
    render_export(&conn, account_ids.as_deref(), search.as_deref(), &config).map(|(text, _)| text)
}

/// 导出结果：写入的文件路径与账号条数
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ExportFileResult {
    pub path: String,
    pub count: usize,
}

/// 生成导出文本并直接写入用户在保存对话框中选择的文件（不经过前端 fs 插件）
#[tauri::command]
pub async fn export_accounts_to_file(
    db: State<'_, Database>,
    account_ids: Option<Vec<i64>>,
    search: Option<String>,
    config: ExportConfig,
    path: String,
    generation: u64,
) -> Result<ExportFileResult, String> {
    let _operation = account_operation(generation)?;
    let (text, count) = {
        let conn = account_connection(&db, generation)?;
        render_export(&conn, account_ids.as_deref(), search.as_deref(), &config)?
    };
    let path = std::path::PathBuf::from(path.trim());
    run_blocking(move || {
        write_export_file(&path, &text)?;
        Ok(ExportFileResult {
            path: path.to_string_lossy().into_owned(),
            count,
        })
    })
    .await?
}

/// 写导出文件：路径必须是绝对路径，所在目录必须存在
pub(crate) fn write_export_file(path: &std::path::Path, text: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("导出路径必须是绝对路径：{}", path.display()));
    }
    std::fs::write(path, text).map_err(|e| format!("写入导出文件失败 {}：{}", path.display(), e))
}

/// 生成导出文本，返回 (文本, 账号条数)
fn render_export(
    conn: &rusqlite::Connection,
    account_ids: Option<&[i64]>,
    search: Option<&str>,
    config: &ExportConfig,
) -> Result<(String, usize), String> {
    // 两条 IPC 导出路径都将显式空选择视为零条，不回退到搜索或全量。
    let accounts = match account_ids {
        Some([]) => Vec::new(),
        _ => database::query_accounts_for_export(conn, account_ids, search)?,
    };
    let count = accounts.len();

    let mut output = String::new();

    // 统计汇总
    if config.include_stats {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let total = accounts.len();
        let pro_count = accounts.iter().filter(|a| a.status == "pro").count();
        let ultra_lite_count = accounts.iter().filter(|a| a.status == "ultra_lite").count();
        let ultra_count = accounts.iter().filter(|a| a.status == "ultra").count();
        let normal_count = total - pro_count - ultra_lite_count - ultra_count;

        output.push_str(&format!("========== 账号统计汇总 ==========\n"));
        output.push_str(&format!("导出时间: {}\n", now));
        output.push_str(&format!("总账号数: {}\n", total));
        if ultra_lite_count > 0 || ultra_count > 0 {
            output.push_str(&format!(
                "Ultra账号: {} | Ultra Lite账号: {} | Pro账号: {} | 普通账号: {}\n",
                ultra_count, ultra_lite_count, pro_count, normal_count
            ));
        } else {
            output.push_str(&format!(
                "Pro账号: {} | 普通账号: {}\n",
                pro_count, normal_count
            ));
        }

        // 标签分布（识别已知自定义分类，避免把含空格分类名拆碎统计）
        let known_categories_lower: HashSet<String> =
            crate::assets_db::query_account_categories(conn)
                .unwrap_or_default()
                .into_iter()
                .map(|c| c.name.to_lowercase())
                .collect();
        let mut group_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for acc in &accounts {
            if let Some(ref g) = acc.group_name {
                for tag in crate::assets_db::split_group_name_values(g, &known_categories_lower) {
                    *group_counts.entry(tag).or_insert(0) += 1;
                }
            }
        }
        if !group_counts.is_empty() {
            output.push_str("\n标签分布:\n");
            let mut groups: Vec<_> = group_counts.into_iter().collect();
            groups.sort_by(|a, b| b.1.cmp(&a.1));
            for (name, count) in &groups {
                output.push_str(&format!("  - {}: {} 个\n", name, count));
            }
        }

        // 国家分布
        let mut country_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for acc in &accounts {
            if let Some(ref c) = acc.country {
                if !c.is_empty() {
                    *country_counts.entry(c.clone()).or_insert(0) += 1;
                }
            }
        }
        if !country_counts.is_empty() {
            output.push_str("\n国家分布:\n");
            let mut countries: Vec<_> = country_counts.into_iter().collect();
            countries.sort_by(|a, b| b.1.cmp(&a.1));
            for (name, count) in &countries {
                output.push_str(&format!("  - {}: {} 个\n", name, count));
            }
        }

        // 注册年份分布
        let mut year_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for acc in &accounts {
            if let Some(ref y) = acc.reg_year {
                if !y.is_empty() {
                    *year_counts.entry(y.clone()).or_insert(0) += 1;
                }
            }
        }
        if !year_counts.is_empty() {
            output.push_str("\n注册年份分布:\n");
            let mut years: Vec<_> = year_counts.into_iter().collect();
            years.sort_by(|a, b| a.0.cmp(&b.0));
            for (year, count) in &years {
                output.push_str(&format!("  - {}: {} 个\n", year, count));
            }
        }

        output.push_str("=====================================\n\n");
    }

    // 导出账号数据（在内存中完成排序/分组，避免动态 SQL 带来的注入风险）
    output.push_str(&build_export_accounts_output(accounts, config));

    Ok((output, count))
}

// ─── 账号独立浏览器 ─────────────────────────────────────────────────
// 约定：只在块作用域内持有数据库锁读取设置，启动浏览器、遍历目录等耗时操作前释放

fn read_browser_settings(conn: &rusqlite::Connection) -> Result<browser::BrowserSettings, String> {
    Ok(browser::BrowserSettings {
        browser_path: database::get_setting(conn, browser::SETTING_BROWSER_PATH)?,
        profiles_root: database::get_setting(conn, browser::SETTING_PROFILES_ROOT)?,
    })
}

async fn run_blocking<T: Send + 'static>(
    task: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|e| format!("后台任务失败: {}", e))
}

async fn acquire_open_lease(
    profile_key: String,
) -> Result<Result<ProfileLease, ProfileUse>, String> {
    run_blocking(move || profile_occupancy::acquire_for_open(&profile_key)).await
}

fn dir_profile_key(dir: &Path) -> &str {
    dir.file_name().and_then(|name| name.to_str()).unwrap_or_default()
}

/// 账号对应的配置目录与提示用名称，按目录去重（回收站与在用账号可能是同一邮箱）
fn account_profile_targets(root: &Path, emails: &[String]) -> Vec<(PathBuf, String)> {
    let mut seen = HashSet::new();
    emails
        .iter()
        .map(|email| (browser::profile_dir(root, email), email.trim().to_string()))
        .filter(|(dir, _)| seen.insert(dir.clone()))
        .collect()
}

/// 配置根目录扫描结果与提示用名称：能对应到账号的用邮箱，其余用目录名
fn labeled_profile_targets(dirs: Vec<PathBuf>, emails: &[String]) -> Vec<(PathBuf, String)> {
    let by_key: HashMap<String, &str> = emails
        .iter()
        .map(|email| (browser::profile_key(email), email.trim()))
        .collect();
    dirs.into_iter()
        .map(|dir| {
            let key = dir_profile_key(&dir);
            let label = by_key
                .get(key)
                .map(|email| email.to_string())
                .unwrap_or_else(|| format!("配置 {}", key));
            (dir, label)
        })
        .collect()
}

#[tauri::command]
pub async fn open_account_browser(
    db: State<'_, Database>,
    browser_coord: State<'_, crate::browser_probe::BrowserProbeCoordinator>,
    account_id: i64,
    generation: u64,
) -> Result<browser::OpenBrowserResult, String> {
    let (email, settings) = {
        let conn = account_connection(&db, generation)?;
        let account = database::get_account_by_id(&conn, account_id)?;
        (account.email, read_browser_settings(&conn)?)
    };
    let profile_key = browser::profile_key(&email);
    let lease = match acquire_open_lease(profile_key.clone()).await? {
        Ok(lease) => lease,
        Err(ProfileUse::Automation) => {
            if let Some(pid) = browser_coord.get_active_pid(&profile_key) {
                let focused = run_blocking(move || browser::focus_browser_window(pid)).await?;
                if focused {
                    return Ok(browser::OpenBrowserResult {
                        action: "focused".to_string(),
                        first_launch: false,
                        process: None,
                    });
                }
            }
            return Err("该账号正在执行浏览器自动化任务，请在「自动化任务中心」操作".to_string());
        }
        Err(holder) => return Err(holder.busy_message()),
    };
    run_blocking(move || {
        let browser_path = browser::effective_browser(&settings);
        let root = browser::profiles_root(&settings);
        profile_occupancy::open_with_lease(lease, &browser::profile_dir(&root, &email), || {
            browser::open_profile(browser_path.as_deref(), &root, &email)
        })
    })
    .await?
}

#[tauri::command]
pub async fn open_account_browser_url(
    db: State<'_, Database>,
    account_id: i64,
    url: String,
    generation: u64,
) -> Result<browser::OpenBrowserResult, String> {
    let valid_url = browser::validate_allowed_google_url(&url)?;
    let (email, settings) = {
        let conn = account_connection(&db, generation)?;
        let account = database::get_account_by_id(&conn, account_id)?;
        (account.email, read_browser_settings(&conn)?)
    };
    let lease = acquire_open_lease(browser::profile_key(&email))
        .await?
        .map_err(|holder| match holder {
            ProfileUse::Automation => {
                "该账号正在执行浏览器自动化任务，请待任务完成后或前往「自动化任务中心」操作".to_string()
            }
            other => other.busy_message(),
        })?;
    run_blocking(move || {
        let browser_path = browser::effective_browser(&settings);
        let root = browser::profiles_root(&settings);
        profile_occupancy::open_with_lease(lease, &browser::profile_dir(&root, &email), || {
            browser::open_profile_with_url(browser_path.as_deref(), &root, &email, &valid_url)
        })
    })
    .await?
}

#[tauri::command]
pub fn get_browser_statuses(
    db: State<Database>,
    browser_coord: State<crate::browser_probe::BrowserProbeCoordinator>,
    emails: Vec<String>,
) -> Result<HashMap<String, String>, String> {
    let settings = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        read_browser_settings(&conn)?
    };
    let hidden = browser_coord.active_profile_keys();
    Ok(browser::statuses_excluding(
        &browser::profiles_root(&settings),
        &emails,
        &hidden,
    ))
}

/// account_ids 为空时清理配置根目录下的全部配置
#[tauri::command]
pub async fn clear_browser_cache(
    db: State<'_, Database>,
    account_ids: Option<Vec<i64>>,
    generation: u64,
) -> Result<WithSkips<browser::ClearCacheResult>, String> {
    let _operation = account_operation(generation)?;
    let all = account_ids.is_none();
    let (root, emails) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let root = browser::profiles_root(&read_browser_settings(&conn)?);
        let emails = match account_ids {
            Some(ids) => database::query_accounts_by_ids(&conn, &ids)?
                .into_iter()
                .map(|account| account.email)
                .collect::<Vec<_>>(),
            None => database::list_all_account_emails(&conn)?,
        };
        (root, emails)
    };
    run_blocking(move || {
        let targets = if all {
            labeled_profile_targets(browser::list_profile_dirs(&root), &emails)
        } else {
            account_profile_targets(&root, &emails)
        };
        let mut report = WithSkips::<browser::ClearCacheResult>::default();
        for (dir, label) in targets {
            let _lease = match profile_occupancy::try_acquire(
                dir_profile_key(&dir),
                ProfileUse::ClearCache,
            ) {
                Ok(lease) => lease,
                Err(holder) => {
                    report.skip_busy(&label, holder);
                    continue;
                }
            };
            let single =
                browser::clear_profiles_cache(std::slice::from_ref(&dir), browser::is_running);
            report.result.cleared += single.cleared;
            report.result.skipped_running += single.skipped_running;
            report.result.freed_bytes += single.freed_bytes;
        }
        report
    })
    .await
}

/// 按邮箱删除配置目录；仍有账号记录（含回收站）使用该邮箱的会跳过，属于另一套数据或标记异常的保留并报告
#[tauri::command]
pub async fn delete_browser_profiles(
    db: State<'_, Database>,
    emails: Vec<String>,
    generation: u64,
) -> Result<WithSkips<browser::DeleteProfilesResult>, String> {
    let _operation = account_operation(generation)?;
    let (root, in_use_keys) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let root = browser::profiles_root(&read_browser_settings(&conn)?);
        let in_use_keys: HashSet<String> = database::list_all_account_emails(&conn)?
            .iter()
            .map(|email| browser::profile_key(email))
            .collect();
        (root, in_use_keys)
    };
    run_blocking(move || {
        let mut report = WithSkips::<browser::DeleteProfilesResult>::default();
        for (dir, email) in account_profile_targets(&root, &emails) {
            let _lease = match profile_occupancy::try_acquire(
                dir_profile_key(&dir),
                ProfileUse::Delete,
            ) {
                Ok(lease) => lease,
                Err(holder) => {
                    report.skip_busy(&email, holder);
                    continue;
                }
            };
            let key = dir_profile_key(&dir);
            if !in_use_keys.contains(key) {
                // 没有标记的旧目录按刚删除的账号归属处理
                if let Err(ownership) = browser::check_removable(&dir, true) {
                    report.skip_unowned(key, Some(&email), ownership);
                    continue;
                }
            }
            let single = browser::delete_profiles(
                &root,
                std::slice::from_ref(&email),
                |email| in_use_keys.contains(&browser::profile_key(email)),
                browser::is_running,
            );
            report.result.deleted += single.deleted;
            report.result.skipped += single.skipped;
        }
        report
    })
    .await
}

#[tauri::command]
pub fn get_browser_settings(db: State<Database>) -> Result<browser::BrowserSettingsView, String> {
    let settings = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        read_browser_settings(&conn)?
    };
    Ok(browser::settings_view(&settings))
}

#[tauri::command]
pub fn save_browser_settings(
    db: State<Database>,
    settings: browser::BrowserSettingsInput,
) -> Result<browser::BrowserSettingsView, String> {
    let validated =
        browser::validate_settings(&settings, &browser::system_default_profiles_root())?;
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    database::set_setting(
        &conn,
        browser::SETTING_BROWSER_PATH,
        validated.browser_path.as_deref(),
    )?;
    database::set_setting(
        &conn,
        browser::SETTING_PROFILES_ROOT,
        validated.profiles_root.as_deref(),
    )?;
    Ok(browser::settings_view(&validated))
}

#[tauri::command]
pub async fn get_browser_usage(db: State<'_, Database>) -> Result<browser::BrowserUsage, String> {
    let (root, emails) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let root = browser::profiles_root(&read_browser_settings(&conn)?);
        let emails = database::list_all_account_emails(&conn)?;
        (root, emails)
    };
    run_blocking(move || browser::usage_with_emails(&root, &emails)).await
}

/// 完全重置独立浏览器配置目录（清空登录态、Cookie、扩展与全部本地数据，账号记录不受影响）。
/// - `account_ids = Some(ids)`：重置指定账号（支持单账号或批量）；空数组直接返回空结果，避免误触全量
/// - `account_ids = None`：重置归属标记属于本套数据的目录，以及有账号（含回收站）对应且没有标记的目录；其余跳过并报告
/// - `close_running`：默认 `true`，重置前自动关闭目标账号对应的运行中浏览器实例
#[tauri::command]
pub async fn reset_browser_profiles(
    db: State<'_, Database>,
    account_ids: Option<Vec<i64>>,
    close_running: Option<bool>,
    generation: u64,
) -> Result<WithSkips<browser::ResetProfilesResult>, String> {
    let _operation = account_operation(generation)?;
    if matches!(&account_ids, Some(ids) if ids.is_empty()) {
        return Ok(WithSkips::default());
    }

    let all = account_ids.is_none();
    let (root, emails) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let root = browser::profiles_root(&read_browser_settings(&conn)?);
        let emails = match account_ids {
            Some(ids) => database::query_accounts_by_ids(&conn, &ids)?
                .into_iter()
                .map(|account| account.email)
                .collect::<Vec<_>>(),
            None => database::list_all_account_emails(&conn)?,
        };
        (root, emails)
    };

    if all {
        if let Some(holder) = profile_occupancy::any_active() {
            return Err(format!(
                "有账号{}，请等待完成后再重置全部浏览器",
                holder.describe()
            ));
        }
    }

    let should_close = close_running.unwrap_or(true);
    run_blocking(move || {
        let targets = if all {
            labeled_profile_targets(browser::list_resettable_profile_dirs(&root), &emails)
        } else {
            account_profile_targets(&root, &emails)
        };
        browser::cleanup_stale_staging_dirs(&root);
        let account_keys: HashSet<String> =
            emails.iter().map(|email| browser::profile_key(email)).collect();
        let mut report = WithSkips::<browser::ResetProfilesResult>::default();
        for (dir, label) in targets {
            let _lease = match profile_occupancy::try_acquire(
                dir_profile_key(&dir),
                ProfileUse::Reset,
            ) {
                Ok(lease) => lease,
                Err(holder) => {
                    report.skip_busy(&label, holder);
                    continue;
                }
            };
            let key = dir_profile_key(&dir);
            if all {
                let has_account = account_keys.contains(key);
                if let Err(ownership) = browser::check_removable(&dir, has_account) {
                    report.skip_unowned(key, has_account.then_some(label.as_str()), ownership);
                    continue;
                }
            }
            report.result.merge(browser::reset_profiles(
                &root,
                std::slice::from_ref(&dir),
                should_close,
            ));
        }
        report
    })
    .await
}

/// 清理归属标记属于本套数据、且不再对应任何账号记录（含回收站）的孤立浏览器配置目录；其余跳过并报告
#[tauri::command]
pub async fn clean_orphan_browser_profiles(
    db: State<'_, Database>,
    close_running: Option<bool>,
) -> Result<WithSkips<browser::ResetProfilesResult>, String> {
    // 先在 DB 锁外拍一次磁盘快照（含 macOS 仅剩缓存镜像的目录），再加短 DB 锁核对根目录与全量邮箱并过滤，
    // 消除先查库后扫盘窗口期内新建/改名账号目录被误判为孤立的 TOCTOU 风险
    let root = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        browser::profiles_root(&read_browser_settings(&conn)?)
    };

    let scan_root = root.clone();
    let disk_dirs =
        run_blocking(move || browser::list_resettable_profile_dirs(&scan_root)).await?;

    let (root_now, emails) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let root_now = browser::profiles_root(&read_browser_settings(&conn)?);
        let emails = database::list_all_account_emails(&conn)?;
        (root_now, emails)
    };

    if root_now != root {
        return Ok(WithSkips::default());
    }

    let orphans = browser::filter_orphan_profile_dirs(disk_dirs, &emails);
    let should_close = close_running.unwrap_or(true);
    let mut total = WithSkips::<browser::ResetProfilesResult>::default();

    if orphans.is_empty() {
        let cleanup_root = root.clone();
        run_blocking(move || browser::cleanup_stale_staging_dirs(&cleanup_root)).await?;
        return Ok(total);
    }

    // 逐个候选孤立目录在关闭与删除前短锁复核数据库与根目录，把多目录关闭期间的反向 TOCTOU 窗口收窄到单目录临界点
    for dir in orphans {
        let lease = match profile_occupancy::try_acquire(
            dir_profile_key(&dir),
            ProfileUse::CleanOrphan,
        ) {
            Ok(lease) => lease,
            Err(holder) => {
                total.skip_busy(&format!("配置 {}", dir_profile_key(&dir)), holder);
                continue;
            }
        };
        let check_dir = dir.clone();
        let removable = run_blocking(move || browser::check_removable(&check_dir, false)).await?;
        if let Err(ownership) = removable {
            total.skip_unowned(dir_profile_key(&dir), None, ownership);
            continue;
        }

        let (root_unchanged, still_orphan) = {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let current_root = browser::profiles_root(&read_browser_settings(&conn)?);
            if current_root != root {
                (false, false)
            } else {
                let current_emails = database::list_all_account_emails(&conn)?;
                let is_still_orphan = dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|key| {
                        !current_emails
                            .iter()
                            .any(|email| browser::profile_key(email) == key)
                    })
                    .unwrap_or(false);
                (true, is_still_orphan)
            }
        };

        if !root_unchanged {
            break;
        }
        if !still_orphan {
            continue;
        }

        let target_root = root.clone();
        let single = run_blocking(move || {
            let _lease = lease;
            browser::reset_profiles(&target_root, &[dir], should_close)
        })
        .await?;
        total.result.merge(single);
    }

    Ok(total)
}

/// 恢复默认浏览器设置（清除手动指定的浏览器程序与配置根目录，不删除已有配置目录）
#[tauri::command]
pub fn reset_browser_settings(db: State<Database>) -> Result<browser::BrowserSettingsView, String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    database::set_setting(&conn, browser::SETTING_BROWSER_PATH, None)?;
    database::set_setting(&conn, browser::SETTING_PROFILES_ROOT, None)?;
    Ok(browser::settings_view(&browser::BrowserSettings::default()))
}

#[tauri::command]
pub fn open_browser_profile_dir(db: State<Database>, generation: u64, account_id: i64) -> Result<(), String> {
    let _operation = account_operation(generation)?;
    let (email, settings) = {
        let conn = db.0.lock().map_err(|e| e.to_string())?;
        let account = database::get_account_by_id(&conn, account_id)?;
        (account.email, read_browser_settings(&conn)?)
    };
    browser::open_in_file_manager(&browser::profile_dir(
        &browser::profiles_root(&settings),
        &email,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{ExportAccountOrder, ExportCategorySort};
    use rusqlite::{params, Connection};

    fn setup_export_query_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE IF NOT EXISTS accounts (\
                id INTEGER PRIMARY KEY AUTOINCREMENT,\
                email TEXT NOT NULL,\
                password TEXT NOT NULL,\
                recovery TEXT,\
                phone TEXT,\
                secret TEXT,\
                sms_url TEXT,\
                reg_year TEXT,\
                country TEXT,\
                group_name TEXT,\
                remark TEXT,\
                status TEXT DEFAULT \"inactive\",\
                sold_status TEXT DEFAULT \"unsold\",\
                created_at TEXT DEFAULT CURRENT_TIMESTAMP,\
                updated_at TEXT DEFAULT CURRENT_TIMESTAMP,\
                deleted_at TEXT\
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_email_active ON accounts(email) WHERE deleted_at IS NULL",
            [],
        )
        .unwrap();
        conn
    }

    fn build_test_account(id: i64, email: &str, country: Option<&str>) -> Account {
        Account {
            id,
            email: email.to_string(),
            password: "pwd".to_string(),
            recovery: None,
            phone: None,
            secret: None,
            sms_url: None,
            reg_year: None,
            country: country.map(|value| value.to_string()),
            group_name: None,
            remark: None,
            status: "inactive".to_string(),
            sold_status: "unsold".to_string(),
            created_at: "2026-01-01 00:00:00".to_string(),
            updated_at: "2026-01-01 00:00:00".to_string(),
            deleted_at: None,
        }
    }

    fn build_base_export_config() -> ExportConfig {
        ExportConfig {
            separator: "----".to_string(),
            fields: vec!["email".to_string()],
            include_stats: false,
            account_order: ExportAccountOrder::default(),
            category_sort: ExportCategorySort::default(),
            category_label_template: None,
        }
    }

    #[test]
    fn test_export_query_uses_search_branch_when_account_ids_is_empty() {
        let conn = setup_export_query_test_db();

        conn.execute(
            "INSERT INTO accounts (email, password, remark, status, sold_status) VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["matched@example.com", "pwd1", "target remark", "pro", "sold"],
        )
        .unwrap();

        conn.execute(
            "INSERT INTO accounts (email, password, remark, status, sold_status) VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["other@example.com", "pwd2", "other remark", "inactive", "unsold"],
        )
        .unwrap();

        let empty_ids: [i64; 0] = [];
        let accounts =
            database::query_accounts_for_export(&conn, Some(&empty_ids), Some("target")).unwrap();

        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email, "matched@example.com");
    }

    #[test]
    fn test_render_export_and_write_file_with_chinese_content() {
        let conn = setup_export_query_test_db();
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status) VALUES (?1, ?2, ?3, ?4, ?5)",
            params!["cn@example.com", "中文密码", "组A", "pro", "unsold"],
        )
        .unwrap();
        let mut config = build_base_export_config();
        config.fields = vec!["email".to_string(), "password".to_string()];
        config.include_stats = true;

        let (text, count) = render_export(&conn, None, None, &config).unwrap();
        assert_eq!(count, 1);
        assert!(text.contains("总账号数: 1"));
        assert!(text.contains("组A: 1 个"));
        assert!(text.ends_with("cn@example.com----中文密码\n"));

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("导出 结果.txt");
        write_export_file(&path, &text).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        let err = write_export_file(&tmp.path().join("missing/out.txt"), &text).unwrap_err();
        assert!(err.contains("写入导出文件失败"));
        let err = write_export_file(std::path::Path::new("relative.txt"), &text).unwrap_err();
        assert!(err.contains("绝对路径"));
    }

    #[test]
    fn test_export_output_keeps_original_order_without_sort_or_group() {
        let accounts = vec![
            build_test_account(3, "c@example.com", Some("US")),
            build_test_account(2, "a@example.com", Some("CN")),
        ];
        let config = build_base_export_config();

        let output = build_export_accounts_output(accounts, &config);

        assert_eq!(output, "c@example.com\na@example.com\n");
    }

    #[test]
    fn test_export_output_applies_sort_field_and_direction() {
        let accounts = vec![
            build_test_account(3, "c@example.com", Some("US")),
            build_test_account(2, "a@example.com", Some("CN")),
            build_test_account(1, "b@example.com", Some("CN")),
        ];
        let mut config = build_base_export_config();
        config.account_order.field = Some("email".to_string());
        config.account_order.direction = Some("asc".to_string());

        let asc_output = build_export_accounts_output(accounts.clone(), &config);
        assert_eq!(asc_output, "a@example.com\nb@example.com\nc@example.com\n");

        config.account_order.direction = Some("desc".to_string());
        let desc_output = build_export_accounts_output(accounts, &config);
        assert_eq!(desc_output, "c@example.com\nb@example.com\na@example.com\n");
    }

    #[test]
    fn test_export_output_applies_group_field_direction_and_template() {
        let accounts = vec![
            build_test_account(3, "c@example.com", Some("CN")),
            build_test_account(2, "a@example.com", Some("US")),
            build_test_account(1, "b@example.com", Some("CN")),
        ];
        let mut config = build_base_export_config();
        config.account_order.field = Some("email".to_string());
        config.account_order.direction = Some("asc".to_string());
        config.category_sort.field = Some("country".to_string());
        config.category_sort.direction = Some("desc".to_string());
        config.category_label_template =
            Some("分组:{index}:{groupField}:{groupValue}:{count}".to_string());

        let output = build_export_accounts_output(accounts, &config);

        assert_eq!(
            output,
            "分组:1:country:US:1\na@example.com\n\n分组:2:country:CN:2\nb@example.com\nc@example.com\n"
        );
    }

    #[test]
    fn test_export_output_uses_default_group_template_when_template_empty() {
        let accounts = vec![build_test_account(1, "a@example.com", None)];
        let mut config = build_base_export_config();
        config.category_sort.field = Some("country".to_string());
        config.category_label_template = Some("   ".to_string());

        let output = build_export_accounts_output(accounts, &config);

        assert_eq!(output, "1. country: 未设置（共 1 条）\na@example.com\n");
    }

    #[test]
    fn test_export_output_ignores_invalid_sort_and_group_config() {
        let accounts = vec![
            build_test_account(3, "c@example.com", Some("US")),
            build_test_account(2, "a@example.com", Some("CN")),
        ];
        let mut config = build_base_export_config();
        config.account_order.field = Some("not_exists".to_string());
        config.account_order.direction = Some("invalid_direction".to_string());
        config.category_sort.field = Some("also_not_exists".to_string());
        config.category_sort.direction = Some("invalid_direction".to_string());

        let output = build_export_accounts_output(accounts, &config);

        assert_eq!(output, "c@example.com\na@example.com\n");
    }

    #[test]
    fn test_totp_generation() {
        let secret = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string();
        let result = crate::totp::generate_totp(&secret);

        assert!(result.is_ok());
        let totp_result = result.unwrap();
        assert_eq!(totp_result.code.len(), 6);
        assert!(totp_result.remaining <= 30);
        assert!(totp_result.remaining >= 1);
    }

    #[test]
    fn test_totp_with_spaces() {
        let secret = "JBSW Y3DP EHPK 3PXP JBSW Y3DP EHPK 3PXP".to_string();
        let result = crate::totp::generate_totp(&secret);

        assert!(result.is_ok());
        let totp_result = result.unwrap();
        assert_eq!(totp_result.code.len(), 6);
    }

    #[test]
    fn test_totp_lowercase() {
        let secret = "jbswy3dpehpk3pxpjbswy3dpehpk3pxp".to_string();
        let result = crate::totp::generate_totp(&secret);

        assert!(result.is_ok());
    }

    #[test]
    fn test_totp_invalid_secret() {
        let secret = "invalid!@#".to_string();
        let result = crate::totp::generate_totp(&secret);

        assert!(result.is_err());
    }

    #[test]
    fn test_totp_consistency() {
        let secret = "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".to_string();
        let result1 = crate::totp::generate_totp(&secret).unwrap();
        let result2 = crate::totp::generate_totp(&secret).unwrap();

        if result1.remaining == result2.remaining {
            assert_eq!(result1.code, result2.code);
        }
    }

    /// 无接码地址的账号：必须直接返回 no_config，且不发起任何网络请求
    #[test]
    fn test_sms_command_without_config_returns_no_config() {
        let conn = setup_export_query_test_db();
        conn.execute(
            "INSERT INTO accounts (email, password, status, sold_status) VALUES (?1, ?2, 'inactive', 'unsold')",
            params!["no_sms@example.com", "pwd"],
        )
        .unwrap();

        let account_id: i64 = conn
            .query_row(
                "SELECT id FROM accounts WHERE email = 'no_sms@example.com'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        // 复现命令里「读取 sms_url」的取值逻辑
        let sms_url = database::get_account_by_id(&conn, account_id)
            .ok()
            .and_then(|account| account.sms_url)
            .filter(|url| !url.trim().is_empty());

        assert!(sms_url.is_none(), "未配置接码地址时不应触发网络请求");
    }

    /// 有接码地址的账号：命令应把完整的 URL 交给取码服务（含查询参数）
    #[test]
    fn test_sms_command_reads_full_url_from_database() {
        let conn = setup_export_query_test_db();
        let url = "https://sms6688.com/api/sms/recordText?token=abc123&tpl=1";
        conn.execute(
            "INSERT INTO accounts (email, password, sms_url, status, sold_status) VALUES (?1, ?2, ?3, 'inactive', 'unsold')",
            params!["with_sms@example.com", "pwd", url],
        )
        .unwrap();

        let account_id: i64 = conn
            .query_row(
                "SELECT id FROM accounts WHERE email = 'with_sms@example.com'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let sms_url = database::get_account_by_id(&conn, account_id)
            .ok()
            .and_then(|account| account.sms_url)
            .filter(|value| !value.trim().is_empty());

        // token 与 tpl 必须完整保留，不能被截断
        assert_eq!(sms_url.as_deref(), Some(url));
    }

    #[test]
    fn test_render_export_stats_preserves_spaced_account_category() {
        let conn = setup_export_query_test_db();
        crate::assets_db::init_asset_tables(&conn).unwrap();
        crate::assets_db::create_account_category(
            &conn,
            &crate::assets_db::AccountCategoryInput {
                name: "AI 订阅".to_string(),
                color: Some("violet".to_string()),
                sort_order: None,
            },
        )
        .unwrap();
        conn.execute(
            "INSERT INTO accounts (email, password, group_name, status, sold_status) VALUES (?1, ?2, ?3, 'pro', 'unsold')",
            params!["spaced@example.com", "pwd", "AI 订阅"],
        )
        .unwrap();

        let mut config = build_base_export_config();
        config.include_stats = true;
        let (text, count) = render_export(&conn, None, None, &config).unwrap();
        assert_eq!(count, 1);
        assert!(text.contains("AI 订阅: 1 个"), "actual output:\n{}", text);
        assert!(!text.contains("  - AI: 1 个"));
        assert!(!text.contains("  - 订阅: 1 个"));
    }

    #[test]
    fn test_render_export_stats_includes_ultra_and_ultra_lite() {
        let conn = setup_export_query_test_db();
        for (email, status) in [
            ("u1@example.com", "ultra"),
            ("ul1@example.com", "ultra_lite"),
            ("p1@example.com", "pro"),
            ("n1@example.com", "inactive"),
        ] {
            conn.execute(
                "INSERT INTO accounts (email, password, status, sold_status) VALUES (?1, 'pwd', ?2, 'unsold')",
                params![email, status],
            )
            .unwrap();
        }

        let mut config = build_base_export_config();
        config.include_stats = true;
        let (text, count) = render_export(&conn, None, None, &config).unwrap();
        assert_eq!(count, 4);
        assert!(
            text.contains("Ultra账号: 1 | Ultra Lite账号: 1 | Pro账号: 1 | 普通账号: 1"),
            "actual output:\n{}",
            text
        );
    }
}
