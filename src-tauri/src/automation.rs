//! 浏览器自动化并发调度中心
//!
//! - 统一调度三种任务模式：`login_only` / `full_probe` / `probe_fast_oauth`
//! - 严格遵循锁纪律：所有 `Database` Mutex 读写均在独立短块内完成，绝不跨 `.await` 持锁
//! - 支持多账号并发 worker、错峰启动、项间随机抖动节流、暂停/恢复/停止、单账号跳过、窗口聚焦与人工卡点自动扫描续跑
//! - 实时向前端发射 `automation-job-updated` / `automation-item-updated` / `automation-human-required` 三类事件

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use rand::Rng;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::time::sleep;

use crate::account_probe::{
    AccountProbeInFlight, persist_antigravity_probe_if_consistent,
    persist_colab_probe_if_consistent,
};
use crate::ai_quota::{self, AiOAuthManager};
use crate::assets_db::{
    self, AccountColabPatch, AccountMembershipPatch, AccountProbeView,
};
use crate::browser;
use crate::browser_probe::{self, BrowserProbeCoordinator, verify_google_session_on_cdp};
use crate::cdp::{self, CdpClient};
use crate::colab_probe;
use crate::database::{self, Account, Database};
use crate::google_auto_login::{
    self, GoogleLoginCredentials, HumanTakeoverInfo, LoginControl, LoginGoal,
};
use crate::membership_probe;
use crate::sms::SmsService;

const MAX_ITEM_LOGS: usize = 30;
const CDP_WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const OAUTH_CALLBACK_POLL_TIMEOUT: Duration = Duration::from_secs(8);
const OAUTH_MANUAL_FALLBACK_AFTER: Duration = Duration::from_millis(1500);

pub const EVENT_AUTOMATION_JOB_UPDATED: &str = "automation-job-updated";
pub const EVENT_AUTOMATION_ITEM_UPDATED: &str = "automation-item-updated";
pub const EVENT_AUTOMATION_HUMAN_REQUIRED: &str = "automation-human-required";

#[derive(Debug, Clone, Deserialize)]
pub struct StartAutomationJobRequest {
    pub mode: String, // "login_only" | "full_probe" | "probe_fast_oauth"
    #[serde(default)]
    pub account_ids: Option<Vec<i64>>,
    #[serde(default)]
    pub concurrency: Option<u32>,
    #[serde(default)]
    pub close_browser_after_login: Option<bool>,
    #[serde(default, alias = "enable_1token_preflight")]
    pub enable_preflight: Option<bool>,
    #[serde(default)]
    pub enable_membership_scan: Option<bool>,
    #[serde(default)]
    pub skip_already_logged_in: Option<bool>,
    #[serde(default)]
    pub force_recheck: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomationItemSnapshot {
    pub account_id: i64,
    pub email: String,
    pub status: String, // "pending" | "launching" | "logging_in" | "waiting_human" | "resuming" | "oauth" | "probing_antigravity" | "probing_membership" | "probing_colab" | "succeeded" | "skipped" | "failed" | "cancelled"
    pub step: String,
    pub message: Option<String>,
    pub human_reason: Option<String>,
    pub current_url: Option<String>,
    pub window_open: bool,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub logs: Vec<String>, // 最多保留最近 30 条
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomationJobSnapshot {
    pub job_id: String,
    pub mode: String,
    pub status: String, // "idle" | "running" | "paused" | "stopping" | "completed" | "stopped"
    pub concurrency: u32,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub total: usize,
    pub pending: usize,
    pub running: usize,
    pub waiting_human: usize,
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub items: Vec<AutomationItemSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
struct AutomationItemUpdatedEvent {
    job_id: String,
    item: AutomationItemSnapshot,
    probe: Option<AccountProbeView>,
    account: Option<Account>,
    status_synced: bool,
    browser_state_changed: bool,
}

#[derive(Debug, Clone, Serialize)]
struct AutomationHumanRequiredEvent {
    job_id: String,
    account_id: i64,
    email: String,
    human_reason: String,
    message: String,
    current_url: Option<String>,
}

#[derive(Debug, Clone)]
struct EffectiveJobConfig {
    mode: String,
    concurrency: u32,
    stagger_ms: u64,
    item_delay_ms: u64,
    human_timeout_sec: u64,
    max_waiting_human: u32,
    close_browser_after_login: bool,
    enable_preflight: bool,
    enable_membership_scan: bool,
    skip_already_logged_in: bool,
    force_recheck: bool,
}

#[derive(Clone)]
struct ActiveItemRuntime {
    pid: Option<u32>,
    profile_dir: PathBuf,
    control: LoginControl,
    skip_requested: Arc<AtomicBool>,
}

struct AutomationInner {
    job: Mutex<Option<AutomationJobSnapshot>>,
    job_running: AtomicBool,
    paused: AtomicBool,
    stopping: AtomicBool,
    active_items: Mutex<HashMap<i64, ActiveItemRuntime>>,
}

pub struct BrowserAutomationManager {
    inner: Arc<AutomationInner>,
}

impl BrowserAutomationManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AutomationInner {
                job: Mutex::new(None),
                job_running: AtomicBool::new(false),
                paused: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
                active_items: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn get_job_state(&self) -> Option<AutomationJobSnapshot> {
        let guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
        guard.clone()
    }

    pub fn start_job(
        &self,
        app: AppHandle,
        request: StartAutomationJobRequest,
    ) -> Result<AutomationJobSnapshot, String> {
        let mode = request.mode.trim().to_ascii_lowercase();
        if !matches!(
            mode.as_str(),
            "login_only" | "full_probe" | "probe_fast_oauth"
        ) {
            return Err(format!(
                "不支持的自动化模式：{}（仅允许 login_only / full_probe / probe_fast_oauth）",
                request.mode
            ));
        }

        // 先用 CAS 占位，防止并发重复启动两个任务；若后续校验失败再回滚标志
        if self
            .inner
            .job_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("已有自动化任务正在运行，请先等待完成或点击停止".to_string());
        }

        let init_result = (|| -> Result<(EffectiveJobConfig, Vec<(i64, String)>), String> {
            let db = app.state::<Database>();
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let saved = assets_db::get_automation_settings(&conn)?;
            let target_accounts = resolve_target_accounts(&conn, request.account_ids.as_deref())?;
            if target_accounts.is_empty() {
                return Err("没有可执行的账号".to_string());
            }
            if mode == "full_probe" && !ai_quota::get_gemini_oauth_config(&conn).configured {
                return Err("未配置 Gemini OAuth 客户端，请在「检测设置」中配置后重试".to_string());
            }

            let effective = EffectiveJobConfig {
                mode: mode.clone(),
                concurrency: request
                    .concurrency
                    .unwrap_or(saved.concurrency)
                    .clamp(1, 8),
                stagger_ms: saved.stagger_ms,
                item_delay_ms: saved.item_delay_ms,
                human_timeout_sec: saved.human_timeout_sec,
                max_waiting_human: saved.max_waiting_human.clamp(1, 8),
                close_browser_after_login: request
                    .close_browser_after_login
                    .unwrap_or(saved.close_browser_after_login),
                enable_preflight: request
                    .enable_preflight
                    .unwrap_or(saved.enable_preflight),
                enable_membership_scan: request
                    .enable_membership_scan
                    .unwrap_or(saved.enable_membership_scan),
                skip_already_logged_in: request
                    .skip_already_logged_in
                    .unwrap_or(saved.skip_already_logged_in),
                force_recheck: request.force_recheck.unwrap_or(false),
            };
            Ok((effective, target_accounts))
        })();

        let (config, target_accounts) = match init_result {
            Ok(v) => v,
            Err(err) => {
                self.inner.job_running.store(false, Ordering::SeqCst);
                return Err(err);
            }
        };

        self.inner.paused.store(false, Ordering::SeqCst);
        self.inner.stopping.store(false, Ordering::SeqCst);
        {
            let mut active = self
                .inner
                .active_items
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active.clear();
        }

        let job_id = uuid::Uuid::new_v4().to_string();
        let started_at = Utc::now().to_rfc3339();
        let items: Vec<AutomationItemSnapshot> = target_accounts
            .iter()
            .map(|(account_id, email)| AutomationItemSnapshot {
                account_id: *account_id,
                email: email.clone(),
                status: "pending".to_string(),
                step: "pending".to_string(),
                message: None,
                human_reason: None,
                current_url: None,
                window_open: false,
                started_at: None,
                finished_at: None,
                logs: Vec::new(),
            })
            .collect();

        let mut initial_snapshot = AutomationJobSnapshot {
            job_id: job_id.clone(),
            mode: config.mode.clone(),
            status: "running".to_string(),
            concurrency: config.concurrency,
            started_at: Some(started_at),
            finished_at: None,
            total: items.len(),
            pending: items.len(),
            running: 0,
            waiting_human: 0,
            succeeded: 0,
            skipped: 0,
            failed: 0,
            items,
        };
        recompute_job_counts(&mut initial_snapshot);

        {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(initial_snapshot.clone());
        }
        emit_job_updated(&app, &initial_snapshot);

        let inner = self.inner.clone();
        let app_for_task = app.clone();
        tauri::async_runtime::spawn(async move {
            run_scheduler_loop(app_for_task, inner, job_id, config, target_accounts).await;
        });

        Ok(initial_snapshot)
    }

    pub fn pause_job(&self, app: &AppHandle) -> Option<AutomationJobSnapshot> {
        self.inner.paused.store(true, Ordering::SeqCst);
        let updated = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                if job.status == "running" {
                    job.status = "paused".to_string();
                }
                Some(job.clone())
            } else {
                None
            }
        };
        if let Some(ref snap) = updated {
            emit_job_updated(app, snap);
        }
        updated
    }

    pub fn resume_job(&self, app: &AppHandle) -> Option<AutomationJobSnapshot> {
        self.inner.paused.store(false, Ordering::SeqCst);
        let updated = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                if job.status == "paused" && !self.inner.stopping.load(Ordering::SeqCst) {
                    job.status = "running".to_string();
                }
                Some(job.clone())
            } else {
                None
            }
        };
        if let Some(ref snap) = updated {
            emit_job_updated(app, snap);
        }
        updated
    }

    pub fn stop_job(&self, app: &AppHandle) -> Option<AutomationJobSnapshot> {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        cancel_all_active_controls(&self.inner);

        let updated = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                if matches!(job.status.as_str(), "running" | "paused") {
                    job.status = "stopping".to_string();
                }
                Some(job.clone())
            } else {
                None
            }
        };
        if let Some(ref snap) = updated {
            emit_job_updated(app, snap);
        }
        updated
    }

    pub fn stop_all_sync(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.paused.store(false, Ordering::SeqCst);
        cancel_all_active_controls(&self.inner);
    }

    pub fn focus_window(&self, db: &Database, account_id: i64) -> Result<bool, String> {
        let active_entry = {
            let active = self
                .inner
                .active_items
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active
                .get(&account_id)
                .map(|r| (r.pid, r.profile_dir.clone()))
        };

        if let Some((pid_opt, profile_dir)) = active_entry {
            if let Some(pid) = pid_opt {
                if browser::focus_browser_window(pid) {
                    return Ok(true);
                }
            }
            if !profile_dir.as_os_str().is_empty() && browser::focus_profile_window(&profile_dir) {
                return Ok(true);
            }
        }

        // 不在 active_items 中（如登录完成后留窗场景）：短锁从 DB 读取邮箱和配置目录兜底聚焦
        let profile_dir_opt = {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            match database::get_account_by_id(&conn, account_id) {
                Ok(acc) => {
                    let b_settings = browser::BrowserSettings {
                        browser_path: database::get_setting(&conn, browser::SETTING_BROWSER_PATH)?,
                        profiles_root: database::get_setting(
                            &conn,
                            browser::SETTING_PROFILES_ROOT,
                        )?,
                    };
                    let root = browser::profiles_root(&b_settings);
                    Some(browser::profile_dir(&root, &acc.email))
                }
                Err(_) => None,
            }
        };

        if let Some(profile_dir) = profile_dir_opt {
            return Ok(browser::focus_profile_window(&profile_dir));
        }
        Ok(false)
    }

    pub fn scan_resume_item(&self, app: &AppHandle, account_id: i64) -> Result<bool, String> {
        let control_opt = {
            let active = self
                .inner
                .active_items
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active.get(&account_id).map(|r| r.control.clone())
        };

        let Some(control) = control_opt else {
            return Ok(false);
        };
        control.trigger_manual_scan();

        let emitted = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                let job_id = job.job_id.clone();
                let mut found_item = None;
                if let Some(item) = job.items.iter_mut().find(|it| it.account_id == account_id) {
                    if item.status == "waiting_human" {
                        push_item_log(item, "用户点击「立即扫描继续」，正在重新扫描页面...");
                        found_item = Some(item.clone());
                    }
                }
                found_item.map(|item| (job_id, item))
            } else {
                None
            }
        };

        if let Some((job_id, item)) = emitted {
            emit_item_updated(app, job_id, item, None, None, false, false);
        }
        Ok(true)
    }

    pub fn skip_item(&self, account_id: i64) -> Result<bool, String> {
        let entry = {
            let active = self
                .inner
                .active_items
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active
                .get(&account_id)
                .map(|r| (r.skip_requested.clone(), r.control.clone()))
        };

        let Some((skip_flag, control)) = entry else {
            return Ok(false);
        };
        skip_flag.store(true, Ordering::SeqCst);
        control.request_cancel();
        Ok(true)
    }
}

fn cancel_all_active_controls(inner: &AutomationInner) {
    let controls: Vec<LoginControl> = {
        let active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
        active.values().map(|r| r.control.clone()).collect()
    };
    for control in controls {
        control.request_cancel();
    }
}

fn resolve_target_accounts(
    conn: &rusqlite::Connection,
    account_ids: Option<&[i64]>,
) -> Result<Vec<(i64, String)>, String> {
    let all_accounts = database::query_accounts(conn, None)?;
    if let Some(ids) = account_ids {
        let by_id: HashMap<i64, String> = all_accounts
            .into_iter()
            .map(|a| (a.id, a.email))
            .collect();
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if seen.insert(id) {
                if let Some(email) = by_id.get(&id) {
                    out.push((id, email.clone()));
                }
            }
        }
        return Ok(out);
    }
    Ok(all_accounts.into_iter().map(|a| (a.id, a.email)).collect())
}

fn is_running_item_status(status: &str) -> bool {
    matches!(
        status,
        "launching"
            | "logging_in"
            | "resuming"
            | "oauth"
            | "probing_antigravity"
            | "probing_membership"
            | "probing_colab"
    )
}

fn recompute_job_counts(job: &mut AutomationJobSnapshot) {
    let mut pending = 0usize;
    let mut running = 0usize;
    let mut waiting_human = 0usize;
    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;

    for item in &job.items {
        match item.status.as_str() {
            "pending" => pending += 1,
            "waiting_human" => waiting_human += 1,
            "succeeded" => succeeded += 1,
            "skipped" => skipped += 1,
            "failed" | "cancelled" => failed += 1,
            s if is_running_item_status(s) => running += 1,
            _ => {}
        }
    }

    job.total = job.items.len();
    job.pending = pending;
    job.running = running;
    job.waiting_human = waiting_human;
    job.succeeded = succeeded;
    job.skipped = skipped;
    job.failed = failed;
}

fn push_item_log(item: &mut AutomationItemSnapshot, msg: &str) {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return;
    }
    let ts = chrono::Local::now().format("%H:%M:%S");
    let line = format!("[{}] {}", ts, trimmed);
    if item.logs.last().map(String::as_str) == Some(line.as_str()) {
        return;
    }
    item.logs.push(line);
    if item.logs.len() > MAX_ITEM_LOGS {
        let excess = item.logs.len() - MAX_ITEM_LOGS;
        item.logs.drain(0..excess);
    }
}

fn emit_job_updated(app: &AppHandle, snapshot: &AutomationJobSnapshot) {
    let _ = app.emit(EVENT_AUTOMATION_JOB_UPDATED, snapshot);
}

fn emit_item_updated(
    app: &AppHandle,
    job_id: String,
    item: AutomationItemSnapshot,
    probe: Option<AccountProbeView>,
    account: Option<Account>,
    status_synced: bool,
    browser_state_changed: bool,
) {
    let payload = AutomationItemUpdatedEvent {
        job_id,
        item,
        probe,
        account,
        status_synced,
        browser_state_changed,
    };
    let _ = app.emit(EVENT_AUTOMATION_ITEM_UPDATED, &payload);
}

fn emit_human_required(
    app: &AppHandle,
    job_id: &str,
    account_id: i64,
    email: &str,
    info: &HumanTakeoverInfo,
) {
    let payload = AutomationHumanRequiredEvent {
        job_id: job_id.to_string(),
        account_id,
        email: email.to_string(),
        human_reason: info.reason.clone(),
        message: info.message.clone(),
        current_url: if info.url.trim().is_empty() {
            None
        } else {
            Some(info.url.clone())
        },
    };
    let _ = app.emit(EVENT_AUTOMATION_HUMAN_REQUIRED, &payload);
}

fn update_item_state<F>(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    account_id: i64,
    probe: Option<AccountProbeView>,
    account: Option<Account>,
    status_synced: bool,
    browser_state_changed: bool,
    mutate: F,
) where
    F: FnOnce(&mut AutomationItemSnapshot),
{
    let updated_item = {
        let mut guard = inner.job.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ref mut job) = *guard else {
            return;
        };
        if job.job_id != job_id {
            return;
        }
        let Some(item) = job.items.iter_mut().find(|it| it.account_id == account_id) else {
            return;
        };
        mutate(item);
        let cloned = item.clone();
        recompute_job_counts(job);
        cloned
    };

    emit_item_updated(
        app,
        job_id.to_string(),
        updated_item,
        probe,
        account,
        status_synced,
        browser_state_changed,
    );
}

fn current_waiting_human_count(inner: &AutomationInner, job_id: &str) -> usize {
    let guard = inner.job.lock().unwrap_or_else(|e| e.into_inner());
    match *guard {
        Some(ref job) if job.job_id == job_id => job.waiting_human,
        _ => 0,
    }
}

async fn sleep_interruptible(total: Duration, stopping: &AtomicBool) -> bool {
    if total.is_zero() {
        return !stopping.load(Ordering::SeqCst);
    }
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stopping.load(Ordering::SeqCst) {
            return false;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        sleep(remain.min(Duration::from_millis(120))).await;
    }
    !stopping.load(Ordering::SeqCst)
}

fn compute_jittered_delay(base_ms: u64) -> Duration {
    if base_ms == 0 {
        return Duration::ZERO;
    }
    let low = (base_ms as f64 * 0.75).round().max(0.0) as u64;
    let high = (base_ms as f64 * 1.25).round().max(low as f64) as u64;
    let ms = if high > low {
        rand::thread_rng().gen_range(low..=high)
    } else {
        low
    };
    Duration::from_millis(ms)
}

async fn run_scheduler_loop(
    app: AppHandle,
    inner: Arc<AutomationInner>,
    job_id: String,
    config: EffectiveJobConfig,
    target_accounts: Vec<(i64, String)>,
) {
    let cursor = Arc::new(AtomicUsize::new(0));
    let accounts_arc = Arc::new(target_accounts);
    let worker_count = (config.concurrency as usize).min(accounts_arc.len()).max(1);

    let mut handles = Vec::with_capacity(worker_count);
    for worker_idx in 0..worker_count {
        let app_w = app.clone();
        let inner_w = inner.clone();
        let job_id_w = job_id.clone();
        let config_w = config.clone();
        let cursor_w = cursor.clone();
        let accounts_w = accounts_arc.clone();

        handles.push(tauri::async_runtime::spawn(async move {
            // 错峰启动
            if worker_idx > 0 && config_w.stagger_ms > 0 {
                let stagger = Duration::from_millis(
                    config_w.stagger_ms.saturating_mul(worker_idx as u64),
                );
                if !sleep_interruptible(stagger, &inner_w.stopping).await {
                    return;
                }
            }

            let mut handled_any = false;
            loop {
                if inner_w.stopping.load(Ordering::SeqCst) {
                    break;
                }

                // 暂停门控
                while inner_w.paused.load(Ordering::SeqCst) {
                    if inner_w.stopping.load(Ordering::SeqCst) {
                        return;
                    }
                    sleep(Duration::from_millis(250)).await;
                }

                // 人工待处理上限门控（仅浏览器模式生效）
                if config_w.mode != "probe_fast_oauth" {
                    while current_waiting_human_count(&inner_w, &job_id_w)
                        >= config_w.max_waiting_human as usize
                    {
                        if inner_w.stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        sleep(Duration::from_millis(300)).await;
                    }
                }

                // 同 worker 项间随机抖动节流（±25%）
                if handled_any && config_w.item_delay_ms > 0 {
                    let delay = compute_jittered_delay(config_w.item_delay_ms);
                    if !sleep_interruptible(delay, &inner_w.stopping).await {
                        break;
                    }
                    // 节流睡醒后再复查一次暂停与停止
                    while inner_w.paused.load(Ordering::SeqCst) {
                        if inner_w.stopping.load(Ordering::SeqCst) {
                            return;
                        }
                        sleep(Duration::from_millis(250)).await;
                    }
                    if inner_w.stopping.load(Ordering::SeqCst) {
                        break;
                    }
                }

                let idx = cursor_w.fetch_add(1, Ordering::SeqCst);
                let Some((account_id, _email)) = accounts_w.get(idx) else {
                    break;
                };

                handled_any = true;
                execute_automation_item(&app_w, &inner_w, &job_id_w, &config_w, *account_id).await;
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    // 全部 worker 结束，收尾剩余 pending -> cancelled 并发布最终快照
    {
        let mut active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
        active.clear();
    }
    let was_stopping = inner.stopping.load(Ordering::SeqCst);
    let finished_at = Utc::now().to_rfc3339();
    let final_snapshot = {
        let mut guard = inner.job.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut job) = *guard {
            if job.job_id == job_id {
                for item in &mut job.items {
                    if item.status == "pending" {
                        item.status = "cancelled".to_string();
                        item.step = "cancelled".to_string();
                        item.message = Some("任务已停止，未执行".to_string());
                        item.finished_at = Some(finished_at.clone());
                        item.window_open = false;
                    }
                }
                recompute_job_counts(job);
                job.status = if was_stopping {
                    "stopped".to_string()
                } else {
                    "completed".to_string()
                };
                job.finished_at = Some(finished_at);
                Some(job.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    inner.paused.store(false, Ordering::SeqCst);
    inner.stopping.store(false, Ordering::SeqCst);
    inner.job_running.store(false, Ordering::SeqCst);

    if let Some(snap) = final_snapshot {
        emit_job_updated(&app, &snap);
    }
}

struct ActiveItemGuard {
    inner: Arc<AutomationInner>,
    account_id: i64,
}

impl Drop for ActiveItemGuard {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .active_items
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        active.remove(&self.account_id);
    }
}

fn register_active_item_pid(inner: &AutomationInner, account_id: i64, pid: u32) {
    let mut active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = active.get_mut(&account_id) {
        entry.pid = Some(pid);
    }
}

fn clear_active_item_pid(inner: &AutomationInner, account_id: i64) {
    let mut active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = active.get_mut(&account_id) {
        entry.pid = None;
    }
}

fn extract_primary_recovery_email(recovery: Option<&str>) -> Option<String> {
    let text = recovery?;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.contains('@') {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn read_final_account_and_probe(
    db: &Database,
    account_id: i64,
    old_status: &str,
) -> (Option<AccountProbeView>, Option<Account>, bool) {
    let Ok(conn) = db.0.lock() else {
        return (None, None, false);
    };
    let probe = assets_db::get_account_probe_by_id(&conn, account_id).ok();
    let account = database::get_account_by_id(&conn, account_id).ok();
    let status_synced = account
        .as_ref()
        .is_some_and(|acc| acc.status != old_status);
    (probe, account, status_synced)
}

fn save_login_status_short_lock(
    db: &Database,
    account_id: i64,
    expected_email: &str,
    status: &str,
) {
    let now = Utc::now().to_rfc3339();
    if let Ok(conn) = db.0.lock() {
        if assets_db::verify_account_email_unchanged(&conn, account_id, expected_email)
            .unwrap_or(false)
        {
            let _ = assets_db::save_account_browser_login_status(&conn, account_id, status, &now);
        }
    }
}

async fn execute_automation_item(
    app: &AppHandle,
    inner: &Arc<AutomationInner>,
    job_id: &str,
    config: &EffectiveJobConfig,
    account_id: i64,
) {
    let db = app.state::<Database>();
    let oauth = app.state::<AiOAuthManager>();
    let browser_coord = app.state::<BrowserProbeCoordinator>();
    let sms = app.state::<SmsService>();
    let in_flight = app.state::<AccountProbeInFlight>();

    // 1. 抢占单号防重入锁
    let _in_flight_guard = match in_flight.try_acquire(account_id) {
        Ok(g) => g,
        Err(_) => {
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "skipped".to_string();
                    it.step = "skipped".to_string();
                    it.message = Some("该账号正在执行单号检测，已跳过".to_string());
                    it.started_at.get_or_insert_with(|| now.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, "该账号正在执行单号检测，已跳过");
                },
            );
            return;
        }
    };

    // 2. 短锁读取账号、OAuth 令牌与浏览器设置快照
    let snapshot_res = {
        let conn = db.0.lock().map_err(|e| e.to_string());
        match conn {
            Ok(conn) => (|| -> Result<_, String> {
                let account = database::get_account_by_id(&conn, account_id)?;
                let prev_antigravity_status = assets_db::get_account_probe_by_id(&conn, account_id)
                    .ok()
                    .map(|p| p.antigravity_status);
                let gemini_tokens = assets_db::resolve_account_gemini_tokens(&conn, account_id)?;
                let colab_tokens = assets_db::get_account_colab_tokens(&conn, account_id)?;
                let gemini_override = ai_quota::load_gemini_oauth_override(&conn);
                let colab_override = colab_probe::load_colab_oauth_override(&conn);
                let browser_settings = browser::BrowserSettings {
                    browser_path: database::get_setting(&conn, browser::SETTING_BROWSER_PATH)?,
                    profiles_root: database::get_setting(&conn, browser::SETTING_PROFILES_ROOT)?,
                };
                Ok((
                    account,
                    prev_antigravity_status,
                    gemini_tokens,
                    colab_tokens,
                    gemini_override,
                    colab_override,
                    browser_settings,
                ))
            })(),
            Err(e) => Err(e),
        }
    };

    let (
        account_before,
        prev_antigravity_status,
        gemini_tokens_opt,
        colab_tokens_opt,
        gemini_override,
        colab_override,
        browser_settings,
    ) = match snapshot_res {
        Ok(v) => v,
        Err(err) => {
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "failed".to_string();
                    it.step = "load_failed".to_string();
                    it.message = Some(format!("读取账号信息失败：{}", err));
                    it.started_at.get_or_insert_with(|| now.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &format!("读取账号信息失败：{}", err));
                },
            );
            return;
        }
    };

    let email = account_before.email.clone();
    let old_status = account_before.status.clone();
    let effective_browser = browser::effective_browser(&browser_settings);
    let profiles_root = browser::profiles_root(&browser_settings);
    let profile_dir = browser::profile_dir(&profiles_root, &email);

    let creds = GoogleLoginCredentials {
        email: email.clone(),
        password: account_before.password.clone(),
        totp_secret: account_before
            .secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        recovery_email: extract_primary_recovery_email(account_before.recovery.as_deref()),
        sms_url: account_before
            .sms_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
    };

    let control = LoginControl::new();
    let skip_requested = Arc::new(AtomicBool::new(false));
    {
        let mut active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
        active.insert(
            account_id,
            ActiveItemRuntime {
                pid: None,
                profile_dir: profile_dir.clone(),
                control: control.clone(),
                skip_requested: skip_requested.clone(),
            },
        );
    }
    let _active_guard = ActiveItemGuard {
        inner: inner.clone(),
        account_id,
    };

    // 若登记前刚好触发停止，直接取消
    if inner.stopping.load(Ordering::SeqCst) {
        control.request_cancel();
        let now = Utc::now().to_rfc3339();
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            None,
            None,
            false,
            false,
            |it| {
                it.status = "cancelled".to_string();
                it.step = "cancelled".to_string();
                it.message = Some("任务已停止".to_string());
                it.started_at.get_or_insert_with(|| now.clone());
                it.finished_at = Some(now);
                it.window_open = false;
            },
        );
        return;
    }

    let started_at = Utc::now().to_rfc3339();
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        false,
        |it| {
            it.started_at = Some(started_at);
            it.human_reason = None;
            it.current_url = None;
            it.message = None;
        },
    );

    match config.mode.as_str() {
        "probe_fast_oauth" => {
            execute_probe_fast_oauth(
                app,
                inner,
                job_id,
                config,
                &db,
                account_id,
                &email,
                &old_status,
                prev_antigravity_status.as_deref(),
                gemini_tokens_opt,
                gemini_override.as_ref(),
                colab_tokens_opt,
                colab_override.as_ref(),
            )
            .await;
        }
        "login_only" => {
            execute_login_only(
                app,
                inner,
                job_id,
                config,
                &db,
                &browser_coord,
                &sms,
                account_id,
                &email,
                &old_status,
                &creds,
                effective_browser.as_deref(),
                &profiles_root,
                &control,
                &skip_requested,
            )
            .await;
        }
        "full_probe" => {
            execute_full_probe(
                app,
                inner,
                job_id,
                config,
                &db,
                &oauth,
                &browser_coord,
                &sms,
                account_id,
                &email,
                &old_status,
                prev_antigravity_status.as_deref(),
                &creds,
                gemini_tokens_opt,
                gemini_override.as_ref(),
                colab_tokens_opt,
                colab_override.as_ref(),
                effective_browser.as_deref(),
                &profiles_root,
                &control,
                &skip_requested,
            )
            .await;
        }
        _ => {}
    }
}

fn should_force_refresh_antigravity_token(
    force_recheck: bool,
    prev_antigravity_status: Option<&str>,
) -> bool {
    force_recheck
        || matches!(
            prev_antigravity_status,
            Some("verify_required" | "banned" | "error" | "token_revoked" | "ineligible")
        )
}

fn antigravity_probe_failure_reason(outcome: &ai_quota::CloudCodeProbeOutcome) -> Option<String> {
    let status = outcome.health.status.as_str();
    let is_fatal_health = matches!(status, "token_revoked" | "error");
    let is_business_status = matches!(
        status,
        "verify_required" | "banned" | "region_blocked" | "ineligible"
    );
    if !is_fatal_health && !(outcome.usage.is_err() && !is_business_status) {
        return None;
    }

    let reason_code = outcome
        .health
        .reason_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let detail = outcome
        .health
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            outcome
                .usage
                .as_ref()
                .err()
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or(reason_code);

    let msg = match (reason_code, detail) {
        (Some(code), Some(msg)) if msg != code => format!("反重力检测失败（{}）：{}", code, msg),
        (Some(code), _) => format!("反重力检测失败（{}）", code),
        (None, Some(msg)) => format!("反重力检测失败：{}", msg),
        (None, None) => format!("反重力检测失败（{}）", status),
    };
    Some(msg)
}

fn format_gemini_oauth_start_error(err: &str) -> String {
    let trimmed = err.trim();
    if trimmed.starts_with("GEMINI_OAUTH_NOT_CONFIGURED:") {
        "发起 Gemini OAuth 失败：未配置 Gemini OAuth 客户端，请在「检测设置」中配置后重试"
            .to_string()
    } else {
        format!("发起 Gemini OAuth 失败：{}", trimmed)
    }
}

fn format_browser_launch_error(err: &str) -> String {
    let trimmed = err.trim();
    if let Some(rest) = trimmed.strip_prefix("BROWSER_RUNNING:") {
        let rest = rest.trim();
        if rest.is_empty() {
            "该账号独立浏览器窗口正在运行，请先关闭该账号的独立浏览器窗口后再执行自动化任务"
                .to_string()
        } else {
            format!("{}（请先关闭该账号独立浏览器窗口后重试）", rest)
        }
    } else {
        trimmed.to_string()
    }
}

fn format_family_role_label(raw: &str) -> &str {
    match raw.trim() {
        "solo" => "独立账号",
        "manager" => "家庭管理员",
        "member" => "家庭成员",
        "parent" => "家长",
        "invited" | "pending_invitation" => "待接受邀请",
        "in_family" => "家庭组中",
        other => other,
    }
}

fn format_membership_plan_label(raw: Option<&str>) -> &str {
    match raw.map(str::trim) {
        Some("ultra_lite") => "Ultra Lite",
        Some("ultra") => "Ultra",
        Some("pro") => "Pro",
        Some("inactive") => "普通账号",
        Some(other) if !other.is_empty() => other,
        _ => "未识别套餐",
    }
}

fn format_antigravity_probe_note(outcome: &ai_quota::CloudCodeProbeOutcome) -> String {
    let status = outcome.health.status.as_str();
    if let Some(pf) = outcome
        .preflight_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("反重力：{}（1-Token：{}）", status, pf)
    } else if let Some(code) = outcome
        .health
        .reason_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("反重力：{}（{}）", status, code)
    } else {
        format!("反重力：{}", status)
    }
}

fn format_antigravity_probe_detail_log(outcome: &ai_quota::CloudCodeProbeOutcome) -> Option<String> {
    let mut parts: Vec<String> = vec![outcome.health.status.clone()];
    if let Some(pf) = outcome
        .preflight_status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("1-Token:{}", pf));
    }
    if let Some(code) = outcome
        .health
        .reason_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(code.to_string());
    }
    if let Some(msg) = outcome
        .health
        .message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(msg.chars().take(180).collect());
    }
    if outcome.health.status != "normal" || outcome.preflight_status.is_some() {
        Some(format!("反重力判定：{}", parts.join(" · ")))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_probe_fast_oauth(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    config: &EffectiveJobConfig,
    db: &Database,
    account_id: i64,
    email: &str,
    old_status: &str,
    prev_antigravity_status: Option<&str>,
    gemini_tokens_opt: Option<(ai_quota::StoredOAuthTokens, Option<i64>)>,
    gemini_override: Option<&ai_quota::GeminiOAuthOverride>,
    colab_tokens_opt: Option<ai_quota::StoredOAuthTokens>,
    colab_override: Option<&ai_quota::GeminiOAuthOverride>,
) {
    if gemini_tokens_opt.is_none() && colab_tokens_opt.is_none() {
        let now = Utc::now().to_rfc3339();
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            None,
            None,
            false,
            false,
            |it| {
                it.status = "skipped".to_string();
                it.step = "skipped".to_string();
                it.message = Some("未绑定 OAuth 凭据，纯 OAuth 快检已跳过".to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, "未绑定 OAuth 凭据，纯 OAuth 快检已跳过");
            },
        );
        return;
    }

    let mut errors: Vec<String> = Vec::new();
    let mut summary_parts: Vec<String> = Vec::new();

    if let Some((mut tokens, inherited_sub_id)) = gemini_tokens_opt {
        if tokens.email.is_none() {
            tokens.email = Some(email.to_string());
        }
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            None,
            None,
            false,
            false,
            |it| {
                it.status = "probing_antigravity".to_string();
                it.step = "probing_antigravity".to_string();
                it.message = Some("正在通过 Gemini OAuth 探测权益与反重力健康度...".to_string());
                push_item_log(it, "开始纯 OAuth 探测反重力与四档权益");
            },
        );

        let force_refresh = should_force_refresh_antigravity_token(
            config.force_recheck,
            prev_antigravity_status,
        );
        let (updated_tokens, outcome) = ai_quota::fetch_gemini_cloud_code_with_options(
            tokens,
            gemini_override,
            force_refresh,
            config.enable_preflight,
        )
        .await;

        let persist_res = {
            let conn = db.0.lock().map_err(|e| e.to_string());
            match conn {
                Ok(conn) => persist_antigravity_probe_if_consistent(
                    &conn,
                    account_id,
                    email,
                    inherited_sub_id,
                    &updated_tokens,
                    &outcome,
                ),
                Err(e) => Err(e),
            }
        };

        if let Some(detail_log) = format_antigravity_probe_detail_log(&outcome) {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    push_item_log(it, &detail_log);
                },
            );
        }

        match persist_res {
            Ok(Some(warn)) => summary_parts.push(warn),
            Ok(None) => {
                if let Some(fail_msg) = antigravity_probe_failure_reason(&outcome) {
                    errors.push(fail_msg);
                } else {
                    summary_parts.push(format_antigravity_probe_note(&outcome));
                }
            }
            Err(err) => errors.push(err),
        }
    }

    if !inner.stopping.load(Ordering::SeqCst) {
        if let Some(tokens) = colab_tokens_opt {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "probing_colab".to_string();
                    it.step = "probing_colab".to_string();
                    it.message = Some("正在通过 Colab OAuth 查询剩余计算单元...".to_string());
                    push_item_log(it, "开始纯 OAuth 查询 Colab 剩余计算单元");
                },
            );

            let checked_at = Utc::now().to_rfc3339();
            let (updated_tokens, res) = colab_probe::fetch_colab_usage_oauth_with_options(
                tokens,
                colab_override,
                config.force_recheck,
            )
            .await;
            let patch = match res {
                Ok(r) => {
                    summary_parts.push(match r.compute_units {
                        Some(cu) => format!("Colab {:.2} CU", cu),
                        None => "Colab 已探测".to_string(),
                    });
                    AccountColabPatch {
                        colab_compute_units: r.compute_units,
                        colab_consumption_rate: r.consumption_rate,
                        colab_tier: r.subscription_tier,
                        colab_source: Some(r.source),
                        colab_error: None,
                        colab_checked_at: r.checked_at,
                        clear_balance_on_error: false,
                    }
                }
                Err(err) => {
                    errors.push(format!("Colab OAuth 查询失败：{}", err));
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

            let persist_res = {
                let conn = db.0.lock().map_err(|e| e.to_string());
                match conn {
                    Ok(conn) => persist_colab_probe_if_consistent(
                        &conn,
                        account_id,
                        email,
                        Some(&updated_tokens),
                        &patch,
                    ),
                    Err(e) => Err(e),
                }
            };
            if let Err(err) = persist_res {
                errors.push(err);
            }
        }
    }

    let (probe, account, status_synced) = read_final_account_and_probe(db, account_id, old_status);
    let finished_at = Utc::now().to_rfc3339();
    let final_status = if inner.stopping.load(Ordering::SeqCst) {
        "cancelled"
    } else if errors.is_empty() {
        "succeeded"
    } else {
        "failed"
    };
    let final_msg = if final_status == "cancelled" {
        "任务已停止".to_string()
    } else if !errors.is_empty() {
        errors.join("；")
    } else if !summary_parts.is_empty() {
        summary_parts.join(" · ")
    } else {
        "纯 OAuth 快检完成".to_string()
    };

    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        probe,
        account,
        status_synced,
        false,
        |it| {
            it.status = final_status.to_string();
            it.step = final_status.to_string();
            it.message = Some(final_msg.clone());
            it.finished_at = Some(finished_at);
            it.window_open = false;
            push_item_log(it, &final_msg);
        },
    );
}

/// 若当前主标签页停留在 `accounts.google.com/ListAccounts` 原始 JSON 页，
/// 在留窗交还给用户前切回干净的 Google 账号主页（人工介入卡点时不调用）。
async fn leave_list_accounts_page_if_needed(cdp_client: &CdpClient) {
    let cur_url = cdp_client
        .eval_string("String(location.href || '')", false)
        .await
        .unwrap_or_default();
    if cur_url.to_ascii_lowercase().contains("/listaccounts") {
        let _ = cdp_client
            .send_with_timeout(
                "Page.navigate",
                serde_json::json!({ "url": "https://myaccount.google.com/" }),
                Duration::from_secs(3),
            )
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_login_only(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    config: &EffectiveJobConfig,
    db: &Database,
    browser_coord: &BrowserProbeCoordinator,
    sms: &SmsService,
    account_id: i64,
    email: &str,
    old_status: &str,
    creds: &GoogleLoginCredentials,
    effective_browser: Option<&std::path::Path>,
    profiles_root: &std::path::Path,
    control: &LoginControl,
    skip_requested: &AtomicBool,
) {
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        true,
        |it| {
            it.status = "launching".to_string();
            it.step = "launching".to_string();
            it.message = Some("正在启动账号独立浏览器...".to_string());
            push_item_log(it, "正在启动账号独立浏览器");
        },
    );

    let mut managed_proc = match cdp::launch_visible_automation_browser(
        effective_browser,
        profiles_root,
        email,
        "about:blank",
        browser_coord,
    ) {
        Ok(p) => p,
        Err(err) => {
            let err_msg = format_browser_launch_error(&err);
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                true,
                |it| {
                    it.status = "failed".to_string();
                    it.step = "launch_failed".to_string();
                    it.message = Some(err_msg.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &format!("启动浏览器失败：{}", err_msg));
                },
            );
            return;
        }
    };

    register_active_item_pid(inner, account_id, managed_proc.pid());
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        true,
        |it| {
            it.window_open = true;
            it.message = Some("正在连接浏览器调试通道...".to_string());
        },
    );

    let cdp_client = match connect_and_prepare_cdp(managed_proc.cdp_port()).await {
        Ok(c) => c,
        Err(err) => {
            managed_proc.close_gracefully(None).await;
            clear_active_item_pid(inner, account_id);
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                true,
                |it| {
                    it.status = "failed".to_string();
                    it.step = "cdp_failed".to_string();
                    it.message = Some(err.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &err);
                },
            );
            return;
        }
    };

    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        false,
        |it| {
            it.status = "logging_in".to_string();
            it.step = "logging_in".to_string();
            it.message = Some("正在执行 Google 自动登录...".to_string());
            push_item_log(it, "开始执行 Google 自动登录");
        },
    );

    let human_timeout = Duration::from_secs(config.human_timeout_sec);
    let login_res = google_auto_login::run_google_login_with_takeover(
        &cdp_client,
        creds,
        LoginGoal::GoogleSession,
        "https://accounts.google.com/",
        Some(sms),
        human_timeout,
        control,
        |step, msg| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    if it.status != "waiting_human" {
                        it.status = "logging_in".to_string();
                    }
                    it.step = step.to_string();
                    it.message = Some(msg.to_string());
                    push_item_log(it, msg);
                },
            );
        },
        |info| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                true,
                |it| {
                    it.status = "waiting_human".to_string();
                    it.step = info.reason.clone();
                    it.human_reason = Some(info.reason.clone());
                    it.current_url = if info.url.trim().is_empty() {
                        None
                    } else {
                        Some(info.url.clone())
                    };
                    it.message = Some(info.message.clone());
                    push_item_log(it, &format!("需要人工接管：{}", info.message));
                },
            );
            emit_human_required(app, job_id, account_id, email, &info);
        },
        |resume_msg| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "resuming".to_string();
                    it.step = "resuming".to_string();
                    it.human_reason = None;
                    it.message = Some(resume_msg.to_string());
                    push_item_log(it, resume_msg);
                },
            );
        },
    )
    .await;

    let mut final_window_open = false;
    let (final_status, final_step, final_msg) = if skip_requested.load(Ordering::SeqCst) {
        managed_proc.close_gracefully(Some(&cdp_client)).await;
        clear_active_item_pid(inner, account_id);
        (
            "skipped".to_string(),
            "skipped".to_string(),
            "用户已跳过该账号".to_string(),
        )
    } else {
        match login_res {
            Ok(outcome) => match outcome.status.as_str() {
                "already_logged_in" => {
                    save_login_status_short_lock(db, account_id, email, "logged_in");
                    if config.close_browser_after_login {
                        managed_proc.close_gracefully(Some(&cdp_client)).await;
                        clear_active_item_pid(inner, account_id);
                    } else {
                        leave_list_accounts_page_if_needed(&cdp_client).await;
                        managed_proc.set_keep_open(true);
                        final_window_open = true;
                    }
                    if config.skip_already_logged_in {
                        (
                            "skipped".to_string(),
                            "already_logged_in".to_string(),
                            "已登录，自动跳过".to_string(),
                        )
                    } else {
                        (
                            "succeeded".to_string(),
                            "logged_in".to_string(),
                            outcome.message,
                        )
                    }
                }
                "done" => {
                    save_login_status_short_lock(db, account_id, email, "logged_in");
                    if config.close_browser_after_login {
                        managed_proc.close_gracefully(Some(&cdp_client)).await;
                        clear_active_item_pid(inner, account_id);
                    } else {
                        leave_list_accounts_page_if_needed(&cdp_client).await;
                        managed_proc.set_keep_open(true);
                        final_window_open = true;
                    }
                    (
                        "succeeded".to_string(),
                        "logged_in".to_string(),
                        outcome.message,
                    )
                }
                "manual_action_needed" => {
                    save_login_status_short_lock(db, account_id, email, "needs_human");
                    managed_proc.set_keep_open(true);
                    final_window_open = true;
                    ("failed".to_string(), outcome.step, outcome.message)
                }
                "cancelled" => {
                    managed_proc.close_gracefully(Some(&cdp_client)).await;
                    clear_active_item_pid(inner, account_id);
                    (
                        "cancelled".to_string(),
                        "cancelled".to_string(),
                        outcome.message,
                    )
                }
                _ => {
                    if outcome.message.contains("BROWSER_ACCOUNT_MISMATCH:") {
                        save_login_status_short_lock(db, account_id, email, "mismatch");
                    }
                    managed_proc.close_gracefully(Some(&cdp_client)).await;
                    clear_active_item_pid(inner, account_id);
                    ("failed".to_string(), outcome.step, outcome.message)
                }
            },
            Err(err) => {
                if err.contains("BROWSER_ACCOUNT_MISMATCH:") {
                    save_login_status_short_lock(db, account_id, email, "mismatch");
                }
                managed_proc.close_gracefully(Some(&cdp_client)).await;
                clear_active_item_pid(inner, account_id);
                ("failed".to_string(), "login_error".to_string(), err)
            }
        }
    };

    let (probe, account, status_synced) = read_final_account_and_probe(db, account_id, old_status);
    let finished_at = Utc::now().to_rfc3339();
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        probe,
        account,
        status_synced,
        true,
        |it| {
            it.status = final_status.clone();
            it.step = final_step;
            it.human_reason = None;
            it.message = Some(final_msg.clone());
            it.finished_at = Some(finished_at);
            it.window_open = final_window_open;
            push_item_log(it, &final_msg);
        },
    );
}

#[allow(clippy::too_many_arguments)]
async fn execute_full_probe(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    config: &EffectiveJobConfig,
    db: &Database,
    oauth: &AiOAuthManager,
    browser_coord: &BrowserProbeCoordinator,
    sms: &SmsService,
    account_id: i64,
    email: &str,
    old_status: &str,
    prev_antigravity_status: Option<&str>,
    creds: &GoogleLoginCredentials,
    gemini_tokens_opt: Option<(ai_quota::StoredOAuthTokens, Option<i64>)>,
    gemini_override: Option<&ai_quota::GeminiOAuthOverride>,
    colab_tokens_opt: Option<ai_quota::StoredOAuthTokens>,
    colab_override: Option<&ai_quota::GeminiOAuthOverride>,
    effective_browser: Option<&std::path::Path>,
    profiles_root: &std::path::Path,
    control: &LoginControl,
    skip_requested: &AtomicBool,
) {
    let mut agy_done = false;
    let mut colab_done = false;
    let mut notes: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    // ─── Step C1：已有 OAuth 先尝试纯 HTTP 直连快检 ───────────────
    if let Some((mut tokens, inherited_sub_id)) = gemini_tokens_opt {
        if tokens.email.is_none() {
            tokens.email = Some(email.to_string());
        }
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            None,
            None,
            false,
            false,
            |it| {
                it.status = "probing_antigravity".to_string();
                it.step = "probing_antigravity".to_string();
                it.message = Some("已有 Gemini OAuth，正在直连探测反重力与权益...".to_string());
                push_item_log(it, "已有 Gemini OAuth，先尝试纯 HTTP 直连探测");
            },
        );

        let force_refresh = should_force_refresh_antigravity_token(
            config.force_recheck,
            prev_antigravity_status,
        );
        let (updated_tokens, outcome) = ai_quota::fetch_gemini_cloud_code_with_options(
            tokens,
            gemini_override,
            force_refresh,
            config.enable_preflight,
        )
        .await;

        let persist_res = {
            let conn = db.0.lock().map_err(|e| e.to_string());
            match conn {
                Ok(conn) => persist_antigravity_probe_if_consistent(
                    &conn,
                    account_id,
                    email,
                    inherited_sub_id,
                    &updated_tokens,
                    &outcome,
                ),
                Err(e) => Err(e),
            }
        };

        if let Some(detail_log) = format_antigravity_probe_detail_log(&outcome) {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    push_item_log(it, &detail_log);
                },
            );
        }

        match persist_res {
            Ok(warn_opt) => {
                if let Some(warn) = warn_opt.as_ref() {
                    notes.push(warn.clone());
                    update_item_state(
                        app,
                        inner,
                        job_id,
                        account_id,
                        None,
                        None,
                        false,
                        false,
                        |it| {
                            push_item_log(it, warn);
                        },
                    );
                }
                let need_reauth = outcome.health.status == "token_revoked"
                    || outcome.health.reason_code.as_deref() == Some("OAUTH_CLIENT_MISMATCH");
                if need_reauth {
                    agy_done = false;
                    notes.push("原有 Gemini OAuth 已失效，将自动重新授权".to_string());
                } else {
                    agy_done = true;
                    if let Some(fail_msg) = antigravity_probe_failure_reason(&outcome) {
                        errors.push(fail_msg);
                    } else if warn_opt.is_none() {
                        notes.push(format_antigravity_probe_note(&outcome));
                    }
                }
            }
            Err(err) => {
                errors.push(err);
            }
        }
    }

    if !inner.stopping.load(Ordering::SeqCst) && !skip_requested.load(Ordering::SeqCst) {
        if let Some(tokens) = colab_tokens_opt {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "probing_colab".to_string();
                    it.step = "probing_colab".to_string();
                    it.message = Some("已有 Colab OAuth，正在直连查询计算单元...".to_string());
                    push_item_log(it, "已有 Colab OAuth，先尝试纯 HTTP 直连查询");
                },
            );

            let checked_at = Utc::now().to_rfc3339();
            let (updated_tokens, res) = colab_probe::fetch_colab_usage_oauth_with_options(
                tokens,
                colab_override,
                config.force_recheck,
            )
            .await;
            let patch = match res {
                Ok(r) => {
                    colab_done = true;
                    notes.push(match r.compute_units {
                        Some(cu) => format!("Colab {:.2} CU", cu),
                        None => "Colab 已探测".to_string(),
                    });
                    AccountColabPatch {
                        colab_compute_units: r.compute_units,
                        colab_consumption_rate: r.consumption_rate,
                        colab_tier: r.subscription_tier,
                        colab_source: Some(r.source),
                        colab_error: None,
                        colab_checked_at: r.checked_at,
                        clear_balance_on_error: false,
                    }
                }
                Err(err) => {
                    notes.push(format!("Colab OAuth 查询失败（将由浏览器兜底）：{}", err));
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

            let persist_res = {
                let conn = db.0.lock().map_err(|e| e.to_string());
                match conn {
                    Ok(conn) => persist_colab_probe_if_consistent(
                        &conn,
                        account_id,
                        email,
                        Some(&updated_tokens),
                        &patch,
                    ),
                    Err(e) => Err(e),
                }
            };
            if let Err(err) = persist_res {
                errors.push(err);
            }
        }
    }

    // 若全部已通过纯 HTTP 完成且无需会员扫描，免开浏览器直接收尾
    if agy_done && colab_done && !config.enable_membership_scan {
        let (probe, account, status_synced) =
            read_final_account_and_probe(db, account_id, old_status);
        let finished_at = Utc::now().to_rfc3339();
        let final_status = if errors.is_empty() {
            "succeeded"
        } else {
            "failed"
        };
        let final_msg = if !errors.is_empty() {
            errors.join("；")
        } else if !notes.is_empty() {
            format!("免开窗直连完成（{}）", notes.join(" · "))
        } else {
            "免开窗直连探测完成".to_string()
        };
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            probe,
            account,
            status_synced,
            false,
            |it| {
                it.status = final_status.to_string();
                it.step = final_status.to_string();
                it.message = Some(final_msg.clone());
                it.finished_at = Some(finished_at);
                it.window_open = false;
                push_item_log(it, &final_msg);
            },
        );
        return;
    }

    if inner.stopping.load(Ordering::SeqCst) || skip_requested.load(Ordering::SeqCst) {
        let (probe, account, status_synced) =
            read_final_account_and_probe(db, account_id, old_status);
        let finished_at = Utc::now().to_rfc3339();
        let st = if skip_requested.load(Ordering::SeqCst) {
            "skipped"
        } else {
            "cancelled"
        };
        update_item_state(
            app,
            inner,
            job_id,
            account_id,
            probe,
            account,
            status_synced,
            false,
            |it| {
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(if st == "skipped" {
                    "用户已跳过该账号".to_string()
                } else {
                    "任务已停止".to_string()
                });
                it.finished_at = Some(finished_at);
                it.window_open = false;
            },
        );
        return;
    }

    // ─── Step C2：打开单个有头可见窗口一站式完成剩余所有步骤 ───────
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        true,
        |it| {
            it.status = "launching".to_string();
            it.step = "launching".to_string();
            it.message = Some("正在启动账号独立浏览器进行一站式自动探测...".to_string());
            push_item_log(it, "正在启动账号独立浏览器");
        },
    );

    let mut managed_proc = match cdp::launch_visible_automation_browser(
        effective_browser,
        profiles_root,
        email,
        "about:blank",
        browser_coord,
    ) {
        Ok(p) => p,
        Err(err) => {
            let err_msg = format_browser_launch_error(&err);
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                probe,
                account,
                status_synced,
                true,
                |it| {
                    it.status = "failed".to_string();
                    it.step = "launch_failed".to_string();
                    it.message = Some(err_msg.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &format!("启动浏览器失败：{}", err_msg));
                },
            );
            return;
        }
    };

    let cdp_port = managed_proc.cdp_port();
    register_active_item_pid(inner, account_id, managed_proc.pid());
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        true,
        |it| {
            it.window_open = true;
            it.message = Some("正在连接浏览器调试通道...".to_string());
        },
    );

    let cdp_client = match connect_and_prepare_cdp(cdp_port).await {
        Ok(c) => c,
        Err(err) => {
            managed_proc.close_gracefully(None).await;
            clear_active_item_pid(inner, account_id);
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let now = Utc::now().to_rfc3339();
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                probe,
                account,
                status_synced,
                true,
                |it| {
                    it.status = "failed".to_string();
                    it.step = "cdp_failed".to_string();
                    it.message = Some(err.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &err);
                },
            );
            return;
        }
    };

    let human_timeout = Duration::from_secs(config.human_timeout_sec);
    let mut keep_window_open_for_human = false;
    let mut aborted_status: Option<(&'static str, String, String)> = None;

    // ─── 阶段 1：确保登录 Google 并校验目标邮箱 ────────────────────
    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        None,
        None,
        false,
        false,
        |it| {
            it.status = "logging_in".to_string();
            it.step = "logging_in".to_string();
            it.message = Some("正在校验并自动登录 Google 账号...".to_string());
            push_item_log(it, "阶段 1：确保 Google 登录会话");
        },
    );

    let login_res = google_auto_login::run_google_login_with_takeover(
        &cdp_client,
        creds,
        LoginGoal::GoogleSession,
        "https://accounts.google.com/",
        Some(sms),
        human_timeout,
        control,
        |step, msg| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    if it.status != "waiting_human" {
                        it.status = "logging_in".to_string();
                    }
                    it.step = step.to_string();
                    it.message = Some(msg.to_string());
                    push_item_log(it, msg);
                },
            );
        },
        |info| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                true,
                |it| {
                    it.status = "waiting_human".to_string();
                    it.step = info.reason.clone();
                    it.human_reason = Some(info.reason.clone());
                    it.current_url = if info.url.trim().is_empty() {
                        None
                    } else {
                        Some(info.url.clone())
                    };
                    it.message = Some(info.message.clone());
                    push_item_log(it, &format!("需要人工接管：{}", info.message));
                },
            );
            emit_human_required(app, job_id, account_id, email, &info);
        },
        |resume_msg| {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "resuming".to_string();
                    it.step = "resuming".to_string();
                    it.human_reason = None;
                    it.message = Some(resume_msg.to_string());
                    push_item_log(it, resume_msg);
                },
            );
        },
    )
    .await;

    let verified_email_opt: Option<String> = if skip_requested.load(Ordering::SeqCst) {
        aborted_status = Some((
            "skipped",
            "skipped".to_string(),
            "用户已跳过该账号".to_string(),
        ));
        None
    } else {
        match login_res {
            Ok(outcome) => match outcome.status.as_str() {
                "already_logged_in" | "done" => {
                    if outcome.status == "already_logged_in" {
                        update_item_state(
                            app,
                            inner,
                            job_id,
                            account_id,
                            None,
                            None,
                            false,
                            false,
                            |it| {
                                push_item_log(
                                    it,
                                    "浏览器已登录目标账号，跳过登录步骤继续执行授权与检测",
                                );
                            },
                        );
                    }
                    save_login_status_short_lock(db, account_id, email, "logged_in");
                    match verify_google_session_on_cdp(&cdp_client, email).await {
                        Ok(verified) => Some(verified),
                        Err(err) => {
                            if err.contains("BROWSER_ACCOUNT_MISMATCH:") {
                                save_login_status_short_lock(db, account_id, email, "mismatch");
                            }
                            aborted_status =
                                Some(("failed", "verify_session_failed".to_string(), err));
                            None
                        }
                    }
                }
                "manual_action_needed" => {
                    save_login_status_short_lock(db, account_id, email, "needs_human");
                    keep_window_open_for_human = true;
                    aborted_status = Some(("failed", outcome.step, outcome.message));
                    None
                }
                "cancelled" => {
                    aborted_status =
                        Some(("cancelled", "cancelled".to_string(), outcome.message));
                    None
                }
                _ => {
                    if outcome.message.contains("BROWSER_ACCOUNT_MISMATCH:") {
                        save_login_status_short_lock(db, account_id, email, "mismatch");
                    }
                    aborted_status = Some(("failed", outcome.step, outcome.message));
                    None
                }
            },
            Err(err) => {
                if err.contains("BROWSER_ACCOUNT_MISMATCH:") {
                    save_login_status_short_lock(db, account_id, email, "mismatch");
                }
                aborted_status = Some(("failed", "login_error".to_string(), err));
                None
            }
        }
    };

    if let Some(verified_email) = verified_email_opt.as_deref() {
        // ─── 阶段 2：若 !agy_done，自动完成 Gemini OAuth + 反重力 1-Token 验封 ──
        if !agy_done && !control.is_cancelled() && !inner.stopping.load(Ordering::SeqCst) {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "oauth".to_string();
                    it.step = "oauth".to_string();
                    it.message = Some("正在自动完成 Gemini OAuth 授权...".to_string());
                    push_item_log(it, "阶段 2：开始自动 Gemini OAuth 授权");
                },
            );

            match ai_quota::start_account_oauth_session(
                oauth,
                "gemini",
                account_id,
                email,
                gemini_override,
            )
            .await
            {
                Ok(oauth_start) => {
                    let sid = oauth_start.session_id.clone();
                    let oauth_login_res = google_auto_login::run_google_login_with_takeover(
                        &cdp_client,
                        creds,
                        LoginGoal::OAuthAuthorize,
                        &oauth_start.authorize_url,
                        Some(sms),
                        human_timeout,
                        control,
                        |step, msg| {
                            update_item_state(
                                app,
                                inner,
                                job_id,
                                account_id,
                                None,
                                None,
                                false,
                                false,
                                |it| {
                                    if it.status != "waiting_human" {
                                        it.status = "oauth".to_string();
                                    }
                                    it.step = step.to_string();
                                    it.message = Some(msg.to_string());
                                    push_item_log(it, msg);
                                },
                            );
                        },
                        |info| {
                            update_item_state(
                                app,
                                inner,
                                job_id,
                                account_id,
                                None,
                                None,
                                false,
                                true,
                                |it| {
                                    it.status = "waiting_human".to_string();
                                    it.step = info.reason.clone();
                                    it.human_reason = Some(info.reason.clone());
                                    it.current_url = if info.url.trim().is_empty() {
                                        None
                                    } else {
                                        Some(info.url.clone())
                                    };
                                    it.message = Some(info.message.clone());
                                    push_item_log(it, &format!("OAuth 需要人工接管：{}", info.message));
                                },
                            );
                            emit_human_required(app, job_id, account_id, email, &info);
                        },
                        |resume_msg| {
                            update_item_state(
                                app,
                                inner,
                                job_id,
                                account_id,
                                None,
                                None,
                                false,
                                false,
                                |it| {
                                    it.status = "resuming".to_string();
                                    it.step = "resuming".to_string();
                                    it.human_reason = None;
                                    it.message = Some(resume_msg.to_string());
                                    push_item_log(it, resume_msg);
                                },
                            );
                        },
                    )
                    .await;

                    let new_tokens_res = match oauth_login_res {
                        Ok(outcome) if outcome.status == "done" => {
                            collect_and_save_oauth_tokens(
                                db,
                                oauth,
                                &sid,
                                account_id,
                                email,
                                outcome.oauth_callback_url.as_deref(),
                                control,
                            )
                            .await
                        }
                        Ok(outcome) if outcome.status == "manual_action_needed" => {
                            keep_window_open_for_human = true;
                            aborted_status = Some(("failed", outcome.step, outcome.message));
                            Err(String::new())
                        }
                        Ok(outcome) if outcome.status == "cancelled" => {
                            aborted_status = Some((
                                if skip_requested.load(Ordering::SeqCst) {
                                    "skipped"
                                } else {
                                    "cancelled"
                                },
                                "cancelled".to_string(),
                                outcome.message,
                            ));
                            Err(String::new())
                        }
                        Ok(outcome) => Err(format!("OAuth 授权未完成：{}", outcome.message)),
                        Err(err) => Err(format!("OAuth 授权失败：{}", err)),
                    };

                    oauth.cancel(&sid);

                    match new_tokens_res {
                        Ok(mut new_tokens) => {
                            if new_tokens.email.is_none() {
                                new_tokens.email = Some(email.to_string());
                            }
                            update_item_state(
                                app,
                                inner,
                                job_id,
                                account_id,
                                None,
                                None,
                                false,
                                false,
                                |it| {
                                    it.status = "probing_antigravity".to_string();
                                    it.step = "probing_antigravity".to_string();
                                    it.message =
                                        Some("OAuth 已完成，正在执行反重力 1-Token 验封与权益探测...".to_string());
                                    push_item_log(it, "OAuth 已落盘，开始反重力 1-Token 验封与权益探测");
                                },
                            );

                            let (updated_tokens, outcome) =
                                ai_quota::fetch_gemini_cloud_code_with_options(
                                    new_tokens,
                                    gemini_override,
                                    false,
                                    config.enable_preflight,
                                )
                                .await;

                            let persist_res = {
                                let conn = db.0.lock().map_err(|e| e.to_string());
                                match conn {
                                    Ok(conn) => persist_antigravity_probe_if_consistent(
                                        &conn,
                                        account_id,
                                        email,
                                        None,
                                        &updated_tokens,
                                        &outcome,
                                    ),
                                    Err(e) => Err(e),
                                }
                            };
                            if let Some(detail_log) = format_antigravity_probe_detail_log(&outcome) {
                                update_item_state(
                                    app,
                                    inner,
                                    job_id,
                                    account_id,
                                    None,
                                    None,
                                    false,
                                    false,
                                    |it| {
                                        push_item_log(it, &detail_log);
                                    },
                                );
                            }
                            match persist_res {
                                Ok(Some(warn)) => {
                                    notes.push(warn.clone());
                                    update_item_state(
                                        app,
                                        inner,
                                        job_id,
                                        account_id,
                                        None,
                                        None,
                                        false,
                                        false,
                                        |it| {
                                            push_item_log(it, &warn);
                                        },
                                    );
                                    if let Some(fail_msg) =
                                        antigravity_probe_failure_reason(&outcome)
                                    {
                                        errors.push(fail_msg);
                                    }
                                }
                                Ok(None) => {
                                    if let Some(fail_msg) =
                                        antigravity_probe_failure_reason(&outcome)
                                    {
                                        errors.push(fail_msg);
                                    } else {
                                        notes.push(format_antigravity_probe_note(&outcome));
                                    }
                                }
                                Err(err) => errors.push(err),
                            }
                        }
                        Err(err) => {
                            if !err.is_empty() {
                                errors.push(err);
                            }
                        }
                    }
                }
                Err(err) => {
                    errors.push(format_gemini_oauth_start_error(&err));
                }
            }
        }

        // ─── 阶段 3：Google One / 家庭组会员探测 ─────────────────────
        if aborted_status.is_none()
            && config.enable_membership_scan
            && !control.is_cancelled()
            && !inner.stopping.load(Ordering::SeqCst)
            && !skip_requested.load(Ordering::SeqCst)
        {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "probing_membership".to_string();
                    it.step = "probing_membership".to_string();
                    it.message = Some("正在后台标签页扫描家庭组与 Google One 会员方案...".to_string());
                    push_item_log(it, "阶段 3：开始扫描家庭组与 Google One 会员");
                },
            );

            match membership_probe::probe_membership_on_open_cdp(
                &cdp_client,
                cdp_port,
                verified_email,
            )
            .await
            {
                Ok(mem) => {
                    if mem.family_status == "not_logged_in" {
                        errors.push("家庭组探测提示未登录".to_string());
                    } else if mem.family_status == "error" {
                        errors.push(format!(
                            "家庭组/会员扫描失败：{}",
                            mem.error
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("未能解析家庭组页面")
                        ));
                    } else {
                        let patch = AccountMembershipPatch {
                            membership_plan: mem.membership_plan.clone(),
                            family_role: mem.family_role.clone(),
                            family_member_count: mem.family_member_count,
                            detected_status_fallback: mem.membership_plan.clone(),
                            entitlement_source: Some("membership_probe".to_string()),
                            checked_at: mem.checked_at.clone(),
                        };
                        let save_res = {
                            let conn = db.0.lock().map_err(|e| e.to_string());
                            match conn {
                                Ok(conn) => {
                                    match assets_db::verify_account_email_unchanged(
                                        &conn,
                                        account_id,
                                        email,
                                    ) {
                                        Ok(true) => assets_db::save_account_membership_result(
                                            &conn,
                                            account_id,
                                            &patch,
                                        )
                                        .map(|_| ()),
                                        Ok(false) => {
                                            Err("检测期间该账号邮箱已变更或已删除".to_string())
                                        }
                                        Err(e) => Err(e),
                                    }
                                }
                                Err(e) => Err(e),
                            }
                        };
                        match save_res {
                            Ok(()) => {
                                let role_raw = mem
                                    .family_role
                                    .as_deref()
                                    .unwrap_or(mem.family_status.as_str());
                                let role_label = format_family_role_label(role_raw);
                                let plan_label =
                                    format_membership_plan_label(mem.membership_plan.as_deref());
                                if let Some(warn_msg) = mem
                                    .error
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    let log_line =
                                        format!("会员补充探测提示：{}", warn_msg);
                                    update_item_state(
                                        app,
                                        inner,
                                        job_id,
                                        account_id,
                                        None,
                                        None,
                                        false,
                                        false,
                                        |it| {
                                            push_item_log(it, &log_line);
                                        },
                                    );
                                    notes.push(format!(
                                        "会员：{} / 家庭：{}（补充提示：{}）",
                                        plan_label, role_label, warn_msg
                                    ));
                                } else {
                                    notes.push(format!(
                                        "会员：{} / 家庭：{}",
                                        plan_label, role_label
                                    ));
                                }
                            }
                            Err(err) => errors.push(err),
                        }
                    }
                }
                Err(err) => {
                    errors.push(format!("家庭组/会员扫描失败：{}", err));
                }
            }
        }

        // ─── 阶段 4：若 !colab_done，同窗后台标签页直采 Colab CU ──────
        if aborted_status.is_none()
            && !colab_done
            && !control.is_cancelled()
            && !inner.stopping.load(Ordering::SeqCst)
            && !skip_requested.load(Ordering::SeqCst)
        {
            update_item_state(
                app,
                inner,
                job_id,
                account_id,
                None,
                None,
                false,
                false,
                |it| {
                    it.status = "probing_colab".to_string();
                    it.step = "probing_colab".to_string();
                    it.message = Some("正在后台标签页采集 Colab 剩余计算单元...".to_string());
                    push_item_log(it, "阶段 4：开始同窗采集 Colab 剩余计算单元");
                },
            );

            let checked_at = Utc::now().to_rfc3339();
            let colab_res =
                browser_probe::probe_colab_on_open_cdp(&cdp_client, cdp_port, verified_email)
                    .await;
            let patch = match colab_res {
                Ok(r) => {
                    notes.push(match r.compute_units {
                        Some(cu) => format!("Colab {:.2} CU", cu),
                        None => "Colab 已探测".to_string(),
                    });
                    AccountColabPatch {
                        colab_compute_units: r.compute_units,
                        colab_consumption_rate: r.consumption_rate,
                        colab_tier: r.subscription_tier,
                        colab_source: Some(r.source),
                        colab_error: None,
                        colab_checked_at: r.checked_at,
                        clear_balance_on_error: false,
                    }
                }
                Err(err) => {
                    errors.push(format!("Colab 采集失败：{}", err));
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

            let persist_res = {
                let conn = db.0.lock().map_err(|e| e.to_string());
                match conn {
                    Ok(conn) => {
                        persist_colab_probe_if_consistent(&conn, account_id, email, None, &patch)
                    }
                    Err(e) => Err(e),
                }
            };
            if let Err(err) = persist_res {
                errors.push(err);
            }
        }
    }

    // ─── 阶段 5：清理浏览器窗口与终态广播 ────────────────────────────
    let should_keep_by_config = !keep_window_open_for_human
        && !config.close_browser_after_login
        && aborted_status.is_none()
        && !skip_requested.load(Ordering::SeqCst)
        && !inner.stopping.load(Ordering::SeqCst)
        && verified_email_opt.is_some();
    let final_window_open = if keep_window_open_for_human || should_keep_by_config {
        if should_keep_by_config && !keep_window_open_for_human {
            leave_list_accounts_page_if_needed(&cdp_client).await;
        }
        managed_proc.set_keep_open(true);
        true
    } else {
        managed_proc.close_gracefully(Some(&cdp_client)).await;
        clear_active_item_pid(inner, account_id);
        false
    };

    let (probe, account, status_synced) = read_final_account_and_probe(db, account_id, old_status);
    let finished_at = Utc::now().to_rfc3339();

    let (final_status, final_step, final_msg) = if let Some((st, step, msg)) = aborted_status {
        (st.to_string(), step, msg)
    } else if skip_requested.load(Ordering::SeqCst) {
        (
            "skipped".to_string(),
            "skipped".to_string(),
            "用户已跳过该账号".to_string(),
        )
    } else if inner.stopping.load(Ordering::SeqCst) {
        (
            "cancelled".to_string(),
            "cancelled".to_string(),
            "任务已停止".to_string(),
        )
    } else if errors.is_empty() {
        let msg = if notes.is_empty() {
            "全自动检测完成".to_string()
        } else {
            notes.join(" · ")
        };
        ("succeeded".to_string(), "succeeded".to_string(), msg)
    } else {
        let msg = if notes.is_empty() {
            errors.join("；")
        } else {
            format!("{}（部分异常：{}）", notes.join(" · "), errors.join("；"))
        };
        ("failed".to_string(), "partial_error".to_string(), msg)
    };

    update_item_state(
        app,
        inner,
        job_id,
        account_id,
        probe,
        account,
        status_synced,
        true,
        |it| {
            it.status = final_status;
            it.step = final_step;
            it.human_reason = None;
            it.message = Some(final_msg.clone());
            it.finished_at = Some(finished_at);
            it.window_open = final_window_open;
            if should_keep_by_config {
                push_item_log(it, "按设置保留已登录浏览器窗口");
            }
            push_item_log(it, &final_msg);
        },
    );
}

async fn connect_and_prepare_cdp(cdp_port: u16) -> Result<CdpClient, String> {
    let ws_url = cdp::wait_for_cdp_page_ws(cdp_port, CDP_WS_CONNECT_TIMEOUT).await?;
    let cdp_client = CdpClient::connect(&ws_url).await?;
    cdp_client.apply_anti_detection().await?;
    Ok(cdp_client)
}

async fn collect_and_save_oauth_tokens(
    db: &Database,
    oauth: &AiOAuthManager,
    session_id: &str,
    account_id: i64,
    expected_email: &str,
    callback_url: Option<&str>,
    control: &LoginControl,
) -> Result<ai_quota::StoredOAuthTokens, String> {
    let started = Instant::now();
    let deadline = started + OAUTH_CALLBACK_POLL_TIMEOUT;
    let mut manual_tried = false;

    while Instant::now() < deadline {
        if control.is_cancelled() {
            return Err("已取消 OAuth 授权".to_string());
        }

        let status = oauth.get_status(session_id);
        if status.status == "connected" {
            if let Some((tok_acc_id, provider, tokens)) = oauth.take_account_tokens(session_id) {
                let conn = db.0.lock().map_err(|e| e.to_string())?;
                if !assets_db::verify_account_email_unchanged(&conn, account_id, expected_email)? {
                    return Err("授权期间该账号邮箱已变更或已删除".to_string());
                }
                assets_db::save_account_oauth_tokens(&conn, tok_acc_id, &provider, &tokens)?;
                return Ok(tokens);
            }
            return Err("OAuth 已连接但未获取到令牌".to_string());
        }

        if status.status == "error" || status.status == "expired" || status.status == "cancelled" {
            return Err(if status.error.trim().is_empty() {
                format!("OAuth 授权异常退出（{}）", status.status)
            } else {
                status.error
            });
        }

        // 超过 1.5s 仍 pending 且已捕获到 localhost 回调 URL 时，主动走手动换码兜底
        if !manual_tried
            && status.status == "pending"
            && started.elapsed() >= OAUTH_MANUAL_FALLBACK_AFTER
        {
            if let Some(cb_url) = callback_url.map(str::trim).filter(|s| !s.is_empty()) {
                manual_tried = true;
                match ai_quota::complete_account_oauth_manual(oauth, session_id, cb_url).await {
                    Ok((tok_acc_id, provider, tokens)) => {
                        let save_res = {
                            let conn = db.0.lock().map_err(|e| e.to_string())?;
                            if !assets_db::verify_account_email_unchanged(
                                &conn,
                                account_id,
                                expected_email,
                            )? {
                                Err("授权期间该账号邮箱已变更或已删除".to_string())
                            } else {
                                assets_db::save_account_oauth_tokens(
                                    &conn,
                                    tok_acc_id,
                                    &provider,
                                    &tokens,
                                )
                                .map(|_| ())
                            }
                        };
                        match save_res {
                            Ok(()) => {
                                oauth.mark_session_connected(session_id);
                                return Ok(tokens);
                            }
                            Err(err) => {
                                oauth.mark_session_error(session_id, err.clone());
                                return Err(err);
                            }
                        }
                    }
                    Err(err) => {
                        // 若此时 loopback 监听恰好并发接管进入 exchanging/connected，继续下一轮轮询；否则报错
                        let after = oauth.get_status(session_id);
                        if after.status != "connected" && after.status != "exchanging" {
                            return Err(format!("OAuth 回调换码失败：{}", err));
                        }
                    }
                }
            }
        }

        sleep(Duration::from_millis(200)).await;
    }

    Err("等待 OAuth 回调换码超时（8秒）".to_string())
}
