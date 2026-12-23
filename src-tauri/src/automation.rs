//! 浏览器与纯协议自动化并发调度中心
//!
//! - 统一调度六种任务模式：`login_only` / `full_probe` / `probe_fast_oauth` / `rotate_security` / `protocol_probe` / `protocol_appeal`
//! - 严格遵循锁纪律：所有 `Database` Mutex 读写均在独立短块内完成，绝不跨 `.await` 持锁
//! - 支持多账号并发 worker、错峰启动、项间随机抖动节流、暂停/恢复/停止、单账号跳过、窗口聚焦、人工卡点自动扫描续跑与连续风控熔断器
//! - 实时向前端发射 `automation-job-updated` / `automation-item-updated` / `automation-human-required` 三类事件

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
    self, AccountAppealPatch, AccountColabPatch, AccountFlowPatch, AccountMembershipPatch,
    AccountProbeView,
};
use crate::browser;
use crate::browser_probe::{self, BrowserProbeCoordinator, verify_google_session_on_cdp};
use crate::cdp::{self, CdpClient};
use crate::colab_probe;
use crate::database::{self, Account, Database};
use crate::google_auto_login::{
    self, GoogleLoginCredentials, HumanTakeoverInfo, LoginControl, LoginGoal,
};
use crate::google_protocol::{
    self, ProtocolError, ProtocolRuntimeConfig, cookies::GoogleCookieJar,
};
use crate::membership_probe;
use crate::security_rotate_password::{self, SecurityRotateStepOutcome};
use crate::security_rotate_totp;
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
    pub mode: String, // "login_only" | "full_probe" | "probe_fast_oauth" | "rotate_security" | "protocol_probe" | "protocol_appeal"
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
    #[serde(default)]
    pub rotate_password: Option<bool>,
    #[serde(default)]
    pub rotate_totp: Option<bool>,
    #[serde(default)]
    pub password_mode: Option<String>, // "random" | "custom"
    #[serde(default)]
    pub custom_password: Option<String>,
    #[serde(default)]
    pub password_length: Option<u32>, // 12..=32，默认 16
    #[serde(default)]
    pub circuit_breaker_threshold: Option<u32>, // 连续风控熔断阈值，默认 4；0 表示关闭
    #[serde(default)]
    pub appeal_mode: Option<String>, // "both" | "appeal" | "form"，默认 "both"
    #[serde(default)]
    pub enable_flow_probe: Option<bool>, // 默认 true
    #[serde(default)]
    pub allow_browser_fallback: Option<bool>, // None 时读取 protocol.fallback_to_browser
}

#[derive(Debug, Clone, Serialize)]
pub struct AutomationItemSnapshot {
    pub account_id: i64,
    pub email: String,
    pub status: String, // "pending" | "launching" | "logging_in" | "waiting_human" | "resuming" | "oauth" | "verifying_cookie" | "probing_antigravity" | "probing_membership" | "probing_colab" | "probing_flow" | "appealing" | "rotating_password" | "rotating_totp" | "succeeded" | "skipped" | "failed" | "cancelled"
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
    pub pause_reason: Option<String>,
    pub pause_message: Option<String>,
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

#[derive(Clone)]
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
    rotate_password: bool,
    rotate_totp: bool,
    password_mode: String,
    custom_password: Option<String>,
    password_length: usize,
    circuit_breaker_threshold: usize,
    appeal_mode: String,
    enable_flow_probe: bool,
    protocol_enabled: bool,
    protocol_fallback_to_browser: bool,
    protocol_runtime: ProtocolRuntimeConfig,
}

impl std::fmt::Debug for EffectiveJobConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EffectiveJobConfig")
            .field("mode", &self.mode)
            .field("concurrency", &self.concurrency)
            .field("stagger_ms", &self.stagger_ms)
            .field("item_delay_ms", &self.item_delay_ms)
            .field("human_timeout_sec", &self.human_timeout_sec)
            .field("max_waiting_human", &self.max_waiting_human)
            .field("close_browser_after_login", &self.close_browser_after_login)
            .field("enable_preflight", &self.enable_preflight)
            .field("enable_membership_scan", &self.enable_membership_scan)
            .field("skip_already_logged_in", &self.skip_already_logged_in)
            .field("force_recheck", &self.force_recheck)
            .field("rotate_password", &self.rotate_password)
            .field("rotate_totp", &self.rotate_totp)
            .field("password_mode", &self.password_mode)
            .field(
                "custom_password",
                &self.custom_password.as_ref().map(|_| "<redacted>"),
            )
            .field("password_length", &self.password_length)
            .field("circuit_breaker_threshold", &self.circuit_breaker_threshold)
            .field("appeal_mode", &self.appeal_mode)
            .field("enable_flow_probe", &self.enable_flow_probe)
            .field("protocol_enabled", &self.protocol_enabled)
            .field(
                "protocol_fallback_to_browser",
                &self.protocol_fallback_to_browser,
            )
            .field("protocol_runtime", &self.protocol_runtime)
            .finish()
    }
}

#[derive(Clone)]
struct ActiveItemRuntime {
    pid: Option<u32>,
    profile_dir: PathBuf,
    control: LoginControl,
    skip_requested: Arc<AtomicBool>,
}

struct BreakerState {
    epoch: usize,
    consecutive_risk_failures: usize,
}

struct AutomationInner {
    job: Mutex<Option<AutomationJobSnapshot>>,
    job_running: AtomicBool,
    paused: AtomicBool,
    stopping: AtomicBool,
    breaker: Mutex<BreakerState>,
    active_items: Mutex<HashMap<i64, ActiveItemRuntime>>,
}

#[derive(Clone)]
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
                breaker: Mutex::new(BreakerState {
                    epoch: 0,
                    consecutive_risk_failures: 0,
                }),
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
            "login_only"
                | "full_probe"
                | "probe_fast_oauth"
                | "rotate_security"
                | "protocol_probe"
                | "protocol_appeal"
        ) {
            return Err(format!(
                "不支持的自动化模式：{}（仅允许 login_only / full_probe / probe_fast_oauth / rotate_security / protocol_probe / protocol_appeal）",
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
            let protocol_settings = assets_db::get_protocol_settings(&conn)?;
            let target_accounts = resolve_target_accounts(&conn, request.account_ids.as_deref())?;
            if target_accounts.is_empty() {
                return Err("没有可执行的账号".to_string());
            }
            let is_pure_protocol_mode = matches!(mode.as_str(), "protocol_probe" | "protocol_appeal");
            let protocol_fallback_to_browser = request
                .allow_browser_fallback
                .unwrap_or(protocol_settings.fallback_to_browser);
            if mode == "full_probe"
                && protocol_fallback_to_browser
                && !ai_quota::get_gemini_oauth_config(&conn).configured
            {
                return Err("未配置 Gemini OAuth 客户端，请在「检测设置」中配置后重试".to_string());
            }

            let appeal_mode = match request
                .appeal_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("both")
                .to_ascii_lowercase()
                .as_str()
            {
                "appeal" | "rpc" | "page" => "appeal".to_string(),
                "form" | "docs" => "form".to_string(),
                "both" => "both".to_string(),
                other => {
                    return Err(format!(
                        "不支持的申诉模式：{}（仅允许 both / appeal / form）",
                        other
                    ));
                }
            };

            let rotate_password = request.rotate_password.unwrap_or(true);
            let rotate_totp = request.rotate_totp.unwrap_or(true);
            let password_mode = request
                .password_mode
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("random")
                .to_ascii_lowercase();
            let mut validated_custom_password: Option<String> = None;

            if mode == "rotate_security" {
                if !rotate_password && !rotate_totp {
                    return Err("请至少勾选「修改密码」或「更换 2FA」其中一项".to_string());
                }
                if !matches!(password_mode.as_str(), "random" | "custom") {
                    return Err(format!(
                        "不支持的密码生成模式：{}（仅允许 random / custom）",
                        password_mode
                    ));
                }
                if rotate_password && password_mode == "custom" {
                    let valid = security_rotate_password::validate_custom_password(
                        request.custom_password.as_deref().unwrap_or(""),
                    )?;
                    validated_custom_password = Some(valid);
                }
                // 任务级自动备份：每批次只执行一次 VACUUM INTO（此时不在活跃事务内）
                database::create_backup(&conn, Some("before_security_rotate"))?;
            }

            let password_length = request.password_length.unwrap_or(16).clamp(12, 32) as usize;
            let circuit_breaker_threshold = request.circuit_breaker_threshold.unwrap_or(4) as usize;
            let concurrency = if is_pure_protocol_mode {
                request
                    .concurrency
                    .unwrap_or(protocol_settings.concurrency)
                    .clamp(1, 20)
            } else {
                request
                    .concurrency
                    .unwrap_or(saved.concurrency)
                    .clamp(1, 8)
            };
            let protocol_runtime = ProtocolRuntimeConfig {
                proxy_url: protocol_settings.proxy_url.clone(),
                timeout_secs: protocol_settings.request_timeout_sec.clamp(5, 60),
                user_agent: None,
            };

            let is_lightweight_http_mode = matches!(
                mode.as_str(),
                "protocol_probe" | "protocol_appeal" | "probe_fast_oauth"
            );
            let stagger_ms = if is_lightweight_http_mode {
                saved.stagger_ms.min(120)
            } else {
                saved.stagger_ms
            };
            let item_delay_ms = if is_lightweight_http_mode {
                saved.item_delay_ms.min(350)
            } else {
                saved.item_delay_ms
            };

            let effective = EffectiveJobConfig {
                mode: mode.clone(),
                concurrency,
                stagger_ms,
                item_delay_ms,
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
                rotate_password,
                rotate_totp,
                password_mode,
                custom_password: validated_custom_password,
                password_length,
                circuit_breaker_threshold,
                appeal_mode,
                enable_flow_probe: request.enable_flow_probe.unwrap_or(true),
                protocol_enabled: protocol_settings.enabled,
                protocol_fallback_to_browser,
                protocol_runtime,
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
            pause_reason: None,
            pause_message: None,
            items,
        };
        recompute_job_counts(&mut initial_snapshot);

        {
            let mut active = self
                .inner
                .active_items
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            active.clear();
        }
        {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.paused.store(false, Ordering::SeqCst);
            self.inner.stopping.store(false, Ordering::SeqCst);
            advance_breaker_epoch(&self.inner);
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
        let updated = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                if job.status == "running" {
                    self.inner.paused.store(true, Ordering::SeqCst);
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
        let updated = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                if job.status == "paused" && !self.inner.stopping.load(Ordering::SeqCst) {
                    advance_breaker_epoch(&self.inner);
                    self.inner.paused.store(false, Ordering::SeqCst);
                    job.status = "running".to_string();
                    job.pause_reason = None;
                    job.pause_message = None;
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
        let (should_cancel, updated) = {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut job) = *guard {
                let active_job = matches!(job.status.as_str(), "running" | "paused");
                if active_job {
                    self.inner.stopping.store(true, Ordering::SeqCst);
                    self.inner.paused.store(false, Ordering::SeqCst);
                    job.status = "stopping".to_string();
                    job.pause_reason = None;
                    job.pause_message = None;
                }
                (active_job || job.status == "stopping", Some(job.clone()))
            } else {
                (false, None)
            }
        };
        if should_cancel {
            cancel_all_active_controls(&self.inner);
        }
        if let Some(ref snap) = updated {
            emit_job_updated(app, snap);
        }
        updated
    }

    pub fn stop_all_sync(&self) {
        {
            let mut guard = self.inner.job.lock().unwrap_or_else(|e| e.into_inner());
            self.inner.stopping.store(true, Ordering::SeqCst);
            self.inner.paused.store(false, Ordering::SeqCst);
            if let Some(ref mut job) = *guard {
                if matches!(job.status.as_str(), "running" | "paused") {
                    job.status = "stopping".to_string();
                    job.pause_reason = None;
                    job.pause_message = None;
                }
            }
        }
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
            | "verifying_cookie"
            | "probing_antigravity"
            | "probing_membership"
            | "probing_colab"
            | "probing_flow"
            | "appealing"
            | "rotating_password"
            | "rotating_totp"
    )
}

fn is_non_browser_mode(mode: &str) -> bool {
    matches!(mode, "probe_fast_oauth" | "protocol_probe" | "protocol_appeal")
}

fn current_breaker_epoch(inner: &AutomationInner) -> usize {
    let breaker = inner.breaker.lock().unwrap_or_else(|e| e.into_inner());
    breaker.epoch
}

fn advance_breaker_epoch(inner: &AutomationInner) {
    let mut breaker = inner.breaker.lock().unwrap_or_else(|e| e.into_inner());
    breaker.epoch = breaker.epoch.wrapping_add(1);
    breaker.consecutive_risk_failures = 0;
}

fn reset_risk_streak(inner: &AutomationInner, item_breaker_epoch: usize) {
    let mut breaker = inner.breaker.lock().unwrap_or_else(|e| e.into_inner());
    if breaker.epoch == item_breaker_epoch {
        breaker.consecutive_risk_failures = 0;
    }
}

fn record_risk_signal_and_maybe_trip_breaker(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    config: &EffectiveJobConfig,
    item_breaker_epoch: usize,
    reason_label: &str,
) {
    let count = {
        let mut breaker = inner.breaker.lock().unwrap_or_else(|e| e.into_inner());
        if breaker.epoch != item_breaker_epoch {
            return;
        }
        breaker.consecutive_risk_failures = breaker.consecutive_risk_failures.saturating_add(1);
        breaker.consecutive_risk_failures
    };
    let threshold = config.circuit_breaker_threshold;
    if threshold == 0 || count < threshold {
        return;
    }
    if inner.stopping.load(Ordering::SeqCst) || inner.paused.load(Ordering::SeqCst) {
        return;
    }

    let snapshot_to_emit = {
        let mut guard = inner.job.lock().unwrap_or_else(|e| e.into_inner());
        let epoch_matches = {
            let breaker = inner.breaker.lock().unwrap_or_else(|e| e.into_inner());
            breaker.epoch == item_breaker_epoch
        };
        if !epoch_matches {
            None
        } else if let Some(ref mut job) = *guard {
            if job.job_id == job_id
                && job.total >= threshold
                && job.pending > 0
                && job.status == "running"
                && !inner.stopping.load(Ordering::SeqCst)
                && inner
                    .paused
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                job.status = "paused".to_string();
                job.pause_reason = Some("circuit_breaker".to_string());
                job.pause_message = Some(format!(
                    "连续 {} 个账号触发 Google 身份验证/风控拦截（{}），已自动暂停队列保护剩余账号。请更换代理 IP 后点击「恢复」继续",
                    count, reason_label
                ));
                Some(job.clone())
            } else {
                None
            }
        } else {
            None
        }
    };

    if let Some(snap) = snapshot_to_emit {
        emit_job_updated(app, &snap);
    }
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

async fn sleep_interruptible(
    total: Duration,
    stopping: &AtomicBool,
    cursor: &AtomicUsize,
    total_accounts: usize,
) -> bool {
    if total.is_zero() {
        return !stopping.load(Ordering::SeqCst)
            && cursor.load(Ordering::SeqCst) < total_accounts;
    }
    let deadline = Instant::now() + total;
    while Instant::now() < deadline {
        if stopping.load(Ordering::SeqCst) || cursor.load(Ordering::SeqCst) >= total_accounts {
            return false;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        sleep(remain.min(Duration::from_millis(120))).await;
    }
    !stopping.load(Ordering::SeqCst) && cursor.load(Ordering::SeqCst) < total_accounts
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
            let total_accounts = accounts_w.len();
            // 错峰启动
            if worker_idx > 0 && config_w.stagger_ms > 0 {
                let stagger = Duration::from_millis(
                    config_w.stagger_ms.saturating_mul(worker_idx as u64),
                );
                if !sleep_interruptible(stagger, &inner_w.stopping, &cursor_w, total_accounts).await
                {
                    return;
                }
            }

            let mut handled_any = false;
            loop {
                if inner_w.stopping.load(Ordering::SeqCst)
                    || cursor_w.load(Ordering::SeqCst) >= total_accounts
                {
                    break;
                }

                // 暂停门控
                while inner_w.paused.load(Ordering::SeqCst) {
                    if inner_w.stopping.load(Ordering::SeqCst)
                        || cursor_w.load(Ordering::SeqCst) >= total_accounts
                    {
                        return;
                    }
                    sleep(Duration::from_millis(250)).await;
                }

                if inner_w.stopping.load(Ordering::SeqCst)
                    || cursor_w.load(Ordering::SeqCst) >= total_accounts
                {
                    break;
                }

                // 人工待处理上限门控（仅浏览器模式生效，纯协议/纯 OAuth 模式不受限制）
                if !is_non_browser_mode(&config_w.mode) {
                    let mut paused_during_wait = false;
                    while current_waiting_human_count(&inner_w, &job_id_w)
                        >= config_w.max_waiting_human as usize
                    {
                        if inner_w.stopping.load(Ordering::SeqCst)
                            || cursor_w.load(Ordering::SeqCst) >= total_accounts
                        {
                            return;
                        }
                        if inner_w.paused.load(Ordering::SeqCst) {
                            paused_during_wait = true;
                            break;
                        }
                        sleep(Duration::from_millis(300)).await;
                    }
                    if paused_during_wait {
                        continue;
                    }
                }

                // 同 worker 项间随机抖动节流（±25%）
                if handled_any && config_w.item_delay_ms > 0 {
                    if cursor_w.load(Ordering::SeqCst) >= total_accounts {
                        break;
                    }
                    let delay = compute_jittered_delay(config_w.item_delay_ms);
                    if !sleep_interruptible(delay, &inner_w.stopping, &cursor_w, total_accounts)
                        .await
                    {
                        break;
                    }
                }

                // 派发前统一复查停止 / 耗尽 / 暂停 / 待人工上限，避免刚离开门控就被暂停或熔断时多拉起一个窗口
                if inner_w.stopping.load(Ordering::SeqCst)
                    || cursor_w.load(Ordering::SeqCst) >= total_accounts
                {
                    break;
                }
                if inner_w.paused.load(Ordering::SeqCst) {
                    continue;
                }
                if !is_non_browser_mode(&config_w.mode)
                    && current_waiting_human_count(&inner_w, &job_id_w)
                        >= config_w.max_waiting_human as usize
                {
                    continue;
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

    // 全部 worker 结束，收尾剩余 pending / 异常遗留运行态并在持有 job 锁期间同步复位控制标志
    {
        let mut active = inner.active_items.lock().unwrap_or_else(|e| e.into_inner());
        active.clear();
    }
    let finished_at = Utc::now().to_rfc3339();
    let final_snapshot = {
        let mut guard = inner.job.lock().unwrap_or_else(|e| e.into_inner());
        let was_stopping = inner.stopping.load(Ordering::SeqCst);
        let snap = if let Some(ref mut job) = *guard {
            if job.job_id == job_id {
                for item in &mut job.items {
                    if item.status == "pending" {
                        item.status = "cancelled".to_string();
                        item.step = "cancelled".to_string();
                        item.message = Some("任务已停止，未执行".to_string());
                        item.human_reason = None;
                        item.finished_at = Some(finished_at.clone());
                        item.window_open = false;
                    } else if is_running_item_status(&item.status)
                        || item.status == "waiting_human"
                    {
                        item.status = "failed".to_string();
                        item.step = "worker_aborted".to_string();
                        item.human_reason = None;
                        item.message = Some("执行工作线程异常退出，任务项已终止".to_string());
                        item.finished_at = Some(finished_at.clone());
                        item.window_open = false;
                        push_item_log(item, "执行工作线程异常退出，任务项已自动标记为失败");
                    }
                }
                recompute_job_counts(job);
                job.status = if was_stopping {
                    "stopped".to_string()
                } else {
                    "completed".to_string()
                };
                job.pause_reason = None;
                job.pause_message = None;
                job.finished_at = Some(finished_at);
                Some(job.clone())
            } else {
                None
            }
        } else {
            None
        };
        inner.paused.store(false, Ordering::SeqCst);
        inner.stopping.store(false, Ordering::SeqCst);
        snap
    };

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

/// 短锁更新账号 Cookie 状态（核对邮箱未变，不跨 await 持锁）
fn update_cookie_status_short_lock(
    db: &Database,
    account_id: i64,
    expected_email: &str,
    status: &str,
    verified_email: Option<&str>,
) {
    let now = Utc::now().to_rfc3339();
    if let Ok(conn) = db.0.lock() {
        if assets_db::verify_account_email_unchanged(&conn, account_id, expected_email)
            .unwrap_or(false)
        {
            let _ = assets_db::update_account_cookie_status(
                &conn,
                account_id,
                status,
                verified_email,
                &now,
            );
        }
    }
}

/// 将 `ProtocolError` 映射为 `account_cookies.status`、人工原因与浏览器登录态同步值
fn classify_protocol_session_error(
    err: &ProtocolError,
) -> (Option<&'static str>, Option<&'static str>, Option<&'static str>) {
    match err {
        ProtocolError::Unauthenticated(_) => (
            Some("expired"),
            Some("cookie_expired"),
            Some("not_logged_in"),
        ),
        ProtocolError::AccountMismatch(_) => {
            (Some("mismatch"), Some("cookie_mismatch"), Some("mismatch"))
        }
        ProtocolError::ReauthRequired(_) => (
            Some("reauth_required"),
            Some("reauth_required"),
            Some("needs_human"),
        ),
        ProtocolError::NoCookies(_) => (Some("expired"), Some("cookie_missing"), None),
        ProtocolError::RateLimited(_) | ProtocolError::Network(_) | ProtocolError::Parse(_) => {
            (None, None, None)
        }
    }
}

/// 从打开的 CDP 会话中抽取 Google 域 Cookie 并自动沉淀到本地 `account_cookies` 表
///
/// 若抽取结果不含有效关键认证 Cookie，直接返回提示错误且不覆盖已有有效 Cookie。
async fn extract_and_save_cookies_from_cdp(
    cdp: &CdpClient,
    db: &Database,
    account_id: i64,
    email: &str,
    verified_email: Option<&str>,
) -> Result<usize, String> {
    let raw_cdp_cookies = cdp.get_google_cookies().await?;
    let cookies = google_protocol::cookies::from_cdp_cookies(raw_cdp_cookies);
    if !google_protocol::cookies::has_valid_google_auth_cookies(&cookies) {
        return Err("浏览器中未检测到有效的 Google 登录认证 Cookie，已保留原有记录".to_string());
    }
    let count = cookies.len();
    let json = serde_json::to_string(&cookies)
        .map_err(|e| format!("序列化 Google Cookie 失败：{}", e))?;
    let now = Utc::now().to_rfc3339();
    let verified = verified_email
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(Some(email));

    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if !assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
        return Err("沉淀 Cookie 时该账号邮箱已变更或已删除，已跳过写入".to_string());
    }
    assets_db::save_account_cookies(
        &conn,
        account_id,
        &json,
        count as i64,
        "cdp_extract",
        None,
        verified,
        "valid",
        &now,
    )?;
    Ok(count)
}

/// 在自动化任务成功节点尝试沉淀浏览器 Cookie：仅写条目日志，绝不让主流程失败
async fn try_extract_cookies_with_log(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    cdp: &CdpClient,
    db: &Database,
    account_id: i64,
    email: &str,
    verified_email: Option<&str>,
    stage_label: &str,
) {
    let log_line = match extract_and_save_cookies_from_cdp(
        cdp,
        db,
        account_id,
        email,
        verified_email,
    )
    .await
    {
        Ok(count) => format!("{}：已自动沉淀 {} 条 Google 会话 Cookie", stage_label, count),
        Err(err) => format!("{}：自动沉淀 Cookie 未写入（{}）", stage_label, err),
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
            push_item_log(it, &log_line);
        },
    );
}

/// 短锁加载账号协议 Cookie 的判定结果（区分可用、缺失与串号 `mismatch`）。
enum LoadedProtocolJar {
    Ready {
        jar: Arc<GoogleCookieJar>,
        /// 本地 Cookie 是否已通过归属核验（`status == "valid"` 且 `verified_email` 经 canonicalize 匹配目标邮箱）
        verified_for_email: bool,
    },
    Mismatch,
    Missing,
}

/// 短锁读取账号已沉淀 Cookie（若 JSON 为空但存在 `source_path` 则尝试读取 Firefox `cookies.sqlite`），
/// 明确拒绝 `status == "mismatch"` 的串号 Cookie，并同时返回是否已通过目标邮箱归属核验。
fn load_protocol_jar_status_for_account(
    db: &Database,
    account_id: i64,
    expected_email: &str,
) -> LoadedProtocolJar {
    let stored = {
        let Ok(conn) = db.0.lock() else {
            return LoadedProtocolJar::Missing;
        };
        match assets_db::get_account_cookies(&conn, account_id) {
            Ok(Some(s)) => s,
            _ => return LoadedProtocolJar::Missing,
        }
    };

    if stored.status.eq_ignore_ascii_case("mismatch") {
        return LoadedProtocolJar::Mismatch;
    }

    let expected_canon = browser_probe::canonicalize_google_email(expected_email);
    let verified_for_email = stored.status.eq_ignore_ascii_case("valid")
        && !expected_canon.is_empty()
        && stored
            .verified_email
            .as_deref()
            .map(browser_probe::canonicalize_google_email)
            .is_some_and(|v| !v.is_empty() && v == expected_canon);

    let mut cookies: Vec<google_protocol::cookies::GoogleCookie> =
        if !stored.cookies_json.trim().is_empty() {
            serde_json::from_str(&stored.cookies_json).unwrap_or_default()
        } else {
            Vec::new()
        };

    if !google_protocol::cookies::has_valid_google_auth_cookies(&cookies) {
        if let Some(ref src_path) = stored.source_path {
            let trimmed = src_path.trim();
            if !trimmed.is_empty() {
                if let Ok(ff_cookies) =
                    google_protocol::cookies::read_firefox_profile_cookies(Path::new(trimmed))
                {
                    if google_protocol::cookies::has_valid_google_auth_cookies(&ff_cookies) {
                        cookies = ff_cookies;
                    }
                }
            }
        }
    }

    if !google_protocol::cookies::has_valid_google_auth_cookies(&cookies) {
        return LoadedProtocolJar::Missing;
    }

    LoadedProtocolJar::Ready {
        jar: Arc::new(GoogleCookieJar::new(cookies)),
        verified_for_email,
    }
}

/// 短锁读取账号已沉淀 Cookie（若状态为 `mismatch` 同样拒绝加载返回 `None`）。
fn load_protocol_jar_for_account(db: &Database, account_id: i64) -> Option<Arc<GoogleCookieJar>> {
    match load_protocol_jar_status_for_account(db, account_id, "") {
        LoadedProtocolJar::Ready { jar, .. } => Some(jar),
        LoadedProtocolJar::Mismatch | LoadedProtocolJar::Missing => None,
    }
}

/// 若协议请求期间通过 `Set-Cookie` 更新了 CookieJar，短锁核对邮箱未变后回写 JSON
fn persist_dirty_protocol_jar(
    db: &Database,
    account_id: i64,
    email: &str,
    jar: &GoogleCookieJar,
) {
    if !jar.is_dirty() {
        return;
    }
    let snapshot = jar.snapshot();
    if !google_protocol::cookies::has_valid_google_auth_cookies(&snapshot) {
        return;
    }
    let Ok(json) = serde_json::to_string(&snapshot) else {
        return;
    };
    if let Ok(conn) = db.0.lock() {
        if assets_db::verify_account_email_unchanged(&conn, account_id, email).unwrap_or(false) {
            let _ = assets_db::update_account_cookies_json_only(
                &conn,
                account_id,
                &json,
                snapshot.len() as i64,
            );
        }
    }
}

/// 短锁将纯协议 Flow 积分探测结果写入 `account_probes`（核对邮箱未变）
fn persist_flow_probe_short_lock(
    db: &Database,
    account_id: i64,
    email: &str,
    patch: &AccountFlowPatch,
) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if !assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
        return Err("检测期间该账号邮箱已变更或已删除".to_string());
    }
    assets_db::save_account_flow_result(&conn, account_id, patch).map(|_| ())
}

/// 短锁将纯协议会员/家庭组探测结果写入 `account_probes`（核对邮箱未变）
fn persist_membership_probe_short_lock(
    db: &Database,
    account_id: i64,
    email: &str,
    patch: &AccountMembershipPatch,
) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if !assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
        return Err("检测期间该账号邮箱已变更或已删除".to_string());
    }
    assets_db::save_account_membership_result(&conn, account_id, patch).map(|_| ())
}

/// 短锁将纯协议申诉结果写入 `account_probes`（核对邮箱未变）
fn persist_appeal_result_short_lock(
    db: &Database,
    account_id: i64,
    email: &str,
    patch: &AccountAppealPatch,
) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| e.to_string())?;
    if !assets_db::verify_account_email_unchanged(&conn, account_id, email)? {
        return Err("申诉期间该账号邮箱已变更或已删除".to_string());
    }
    assets_db::save_account_appeal_result(&conn, account_id, patch).map(|_| ())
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
                &control,
                &skip_requested,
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
        "rotate_security" => {
            execute_rotate_security(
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
        "protocol_probe" => {
            execute_protocol_probe(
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
                &control,
                &skip_requested,
            )
            .await;
        }
        "protocol_appeal" => {
            execute_protocol_appeal(
                app,
                inner,
                job_id,
                config,
                &db,
                account_id,
                &email,
                &old_status,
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
    control: &LoginControl,
    skip_requested: &AtomicBool,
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

    if !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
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
    }

    if !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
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
    let skip_now = skip_requested.load(Ordering::SeqCst);
    let stopping_now = inner.stopping.load(Ordering::SeqCst);
    let final_status = if skip_now {
        "skipped"
    } else if stopping_now || control.is_cancelled() {
        "cancelled"
    } else if errors.is_empty() {
        "succeeded"
    } else {
        "failed"
    };
    let final_msg = if final_status == "skipped" {
        "用户已跳过该账号".to_string()
    } else if final_status == "cancelled" {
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
    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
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
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    // ─── 纯协议验活短路：已开启协议加速且勾选跳过已登录时，优先免开浏览器验活 ────
    if config.protocol_enabled && config.skip_already_logged_in {
        if let Some(jar) = load_protocol_jar_for_account(db, account_id) {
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
                    it.status = "verifying_cookie".to_string();
                    it.step = "verifying_cookie".to_string();
                    it.message = Some("正在通过纯协议校验已保存的 Google 会话 Cookie...".to_string());
                    push_item_log(it, "已命中本地 Cookie，开始纯协议验活");
                },
            );

            match google_protocol::session::verify_google_session(
                Arc::clone(&jar),
                email,
                &config.protocol_runtime,
            )
            .await
            {
                Ok(res) => {
                    let verified = res.verified_email.as_deref().or(Some(email));
                    update_cookie_status_short_lock(db, account_id, email, "valid", verified);
                    save_login_status_short_lock(db, account_id, email, "logged_in");
                    persist_dirty_protocol_jar(db, account_id, email, &jar);
                    let (probe, account, status_synced) =
                        read_final_account_and_probe(db, account_id, old_status);
                    let finished_at = Utc::now().to_rfc3339();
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
                            it.status = "skipped".to_string();
                            it.step = "already_logged_in_protocol".to_string();
                            it.human_reason = None;
                            it.message = Some(
                                "纯协议验活通过（会话有效），跳过启动浏览器".to_string(),
                            );
                            it.finished_at = Some(finished_at);
                            it.window_open = false;
                            push_item_log(it, "纯协议验活通过（会话有效），跳过启动浏览器");
                        },
                    );
                    return;
                }
                Err(err) => {
                    let (cookie_st, _, login_st) = classify_protocol_session_error(&err);
                    if let Some(st) = cookie_st {
                        update_cookie_status_short_lock(db, account_id, email, st, None);
                    }
                    if let Some(lst) = login_st {
                        save_login_status_short_lock(db, account_id, email, lst);
                    }
                    // 仅在非串号/非登录失效时才考虑回写；verify_google_session 未通过意味着会话归属未确认，绝不回写脏 Cookie
                    let log_msg = format!(
                        "纯协议验活未通过（{}），回退至独立浏览器登录并刷新 Cookie",
                        err.to_user_message()
                    );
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
                            push_item_log(it, &log_msg);
                        },
                    );
                }
            }

            if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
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
                        it.status = status.to_string();
                        it.step = status.to_string();
                        it.message = Some(msg.to_string());
                        it.finished_at = Some(now);
                        it.window_open = false;
                        push_item_log(it, msg);
                    },
                );
                return;
            }
        }
    }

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
    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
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
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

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

    let cdp_client = match connect_and_prepare_cdp(
        managed_proc.cdp_port(),
        inner,
        skip_requested,
        control,
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            managed_proc.close_gracefully(None).await;
            clear_active_item_pid(inner, account_id);
            let now = Utc::now().to_rfc3339();
            let (st, step, msg) =
                if let Some((abort_st, abort_msg)) = check_abort_reason(inner, skip_requested, control) {
                    (abort_st.to_string(), abort_st.to_string(), abort_msg.to_string())
                } else {
                    ("failed".to_string(), "cdp_failed".to_string(), err)
                };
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
                    it.status = st;
                    it.step = step;
                    it.message = Some(msg.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &msg);
                },
            );
            return;
        }
    };

    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
        managed_proc.close_gracefully(Some(&cdp_client)).await;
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
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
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
                    try_extract_cookies_with_log(
                        app,
                        inner,
                        job_id,
                        &cdp_client,
                        db,
                        account_id,
                        email,
                        Some(email),
                        "登录确认",
                    )
                    .await;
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
                    try_extract_cookies_with_log(
                        app,
                        inner,
                        job_id,
                        &cdp_client,
                        db,
                        account_id,
                        email,
                        Some(email),
                        "登录完成",
                    )
                    .await;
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
                    if outcome.step == "browser_not_secure" {
                        managed_proc.close_gracefully(Some(&cdp_client)).await;
                        clear_active_item_pid(inner, account_id);
                    } else {
                        managed_proc.set_keep_open(true);
                        final_window_open = true;
                    }
                    ("failed".to_string(), outcome.step, outcome.message)
                }
                "terminal_failed" => {
                    managed_proc.close_gracefully(Some(&cdp_client)).await;
                    clear_active_item_pid(inner, account_id);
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
    let mut membership_done = false;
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

    // ─── Step C1.5：纯协议 Cookie 直连快检（Colab / Flow / 家庭组与 Google One）─
    if config.protocol_enabled
        && !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
        if let Some(jar) = load_protocol_jar_for_account(db, account_id) {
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
                    it.status = "verifying_cookie".to_string();
                    it.step = "verifying_cookie".to_string();
                    it.message = Some("已有本地 Cookie，正在纯协议核验 Google 会话...".to_string());
                    push_item_log(it, "命中本地 Cookie，开始纯协议会话核验与免开窗探测");
                },
            );

            match google_protocol::session::verify_google_session(
                Arc::clone(&jar),
                email,
                &config.protocol_runtime,
            )
            .await
            {
                Ok(res) => {
                    let verified_email = res.verified_email.as_deref().unwrap_or(email);
                    let mut protocol_session_poisoned = false;
                    update_cookie_status_short_lock(
                        db,
                        account_id,
                        email,
                        "valid",
                        Some(verified_email),
                    );
                    save_login_status_short_lock(db, account_id, email, "logged_in");

                    // 1) 未完成 Colab 时走纯协议探测 Colab CCU
                    if !colab_done
                        && !inner.stopping.load(Ordering::SeqCst)
                        && !skip_requested.load(Ordering::SeqCst)
                        && !control.is_cancelled()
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
                                it.message = Some("正在通过纯协议探测 Colab 剩余计算单元...".to_string());
                                push_item_log(it, "纯协议探测 Colab 计算单元...");
                            },
                        );

                        let checked_at = Utc::now().to_rfc3339();
                        match google_protocol::colab::probe_colab_ccu(
                            Arc::clone(&jar),
                            Some(verified_email),
                            &config.protocol_runtime,
                        )
                        .await
                        {
                            Ok(r) => {
                                colab_done = true;
                                notes.push(match r.compute_units {
                                    Some(cu) => format!("Colab {:.2} CU（协议）", cu),
                                    None => "Colab 已探测（协议）".to_string(),
                                });
                                let patch = AccountColabPatch {
                                    colab_compute_units: r.compute_units,
                                    colab_consumption_rate: r.consumption_rate,
                                    colab_tier: r.subscription_tier,
                                    colab_source: Some("protocol_cookie".to_string()),
                                    colab_error: None,
                                    colab_checked_at: r.checked_at,
                                    clear_balance_on_error: false,
                                };
                                let persist_res = {
                                    let conn = db.0.lock().map_err(|e| e.to_string());
                                    match conn {
                                        Ok(conn) => persist_colab_probe_if_consistent(
                                            &conn,
                                            account_id,
                                            email,
                                            None,
                                            &patch,
                                        ),
                                        Err(e) => Err(e),
                                    }
                                };
                                if let Err(err) = persist_res {
                                    errors.push(err);
                                }
                            }
                            Err(err) => {
                                if err.is_login_error() {
                                    protocol_session_poisoned = true;
                                }
                                let err_msg = err.to_user_message();
                                let log_msg = format!("纯协议 Colab 探测失败：{}", err_msg);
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
                                        push_item_log(it, &log_msg);
                                    },
                                );
                                let patch = AccountColabPatch {
                                    colab_compute_units: None,
                                    colab_consumption_rate: None,
                                    colab_tier: None,
                                    colab_source: Some("protocol_cookie".to_string()),
                                    colab_error: Some(err_msg),
                                    colab_checked_at: checked_at,
                                    clear_balance_on_error: false,
                                };
                                if let Ok(conn) = db.0.lock() {
                                    let _ = persist_colab_probe_if_consistent(
                                        &conn,
                                        account_id,
                                        email,
                                        None,
                                        &patch,
                                    );
                                }
                            }
                        }
                    }

                    // 2) 开启 Flow 探测时走纯协议查询 Flow 积分
                    if config.enable_flow_probe
                        && !inner.stopping.load(Ordering::SeqCst)
                        && !skip_requested.load(Ordering::SeqCst)
                        && !control.is_cancelled()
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
                                it.status = "probing_flow".to_string();
                                it.step = "probing_flow".to_string();
                                it.message = Some("正在通过纯协议探测 Google Flow 积分...".to_string());
                                push_item_log(it, "纯协议探测 Google Flow 积分...");
                            },
                        );

                        let checked_at = Utc::now().to_rfc3339();
                        match google_protocol::flow::probe_flow_credits(
                            Arc::clone(&jar),
                            &config.protocol_runtime,
                        )
                        .await
                        {
                            Ok(flow) => {
                                let note_str = match flow.credits {
                                    Some(cr) => format!("Flow {:.0} 积分", cr),
                                    None => "Flow 已探测".to_string(),
                                };
                                notes.push(note_str);
                                let patch = AccountFlowPatch {
                                    flow_credits: flow.credits,
                                    flow_subscription_credits: flow.subscription_credits,
                                    flow_topup_credits: flow.top_up_credits,
                                    flow_paygate_tier: flow.user_paygate_tier,
                                    flow_sku: flow.sku,
                                    flow_service_tier: flow.service_tier,
                                    flow_refresh_time: flow.refresh_time,
                                    flow_status: Some(flow.state),
                                    flow_error: flow.error,
                                    flow_checked_at: flow.checked_at,
                                    clear_credits_on_error: false,
                                };
                                if let Err(err) =
                                    persist_flow_probe_short_lock(db, account_id, email, &patch)
                                {
                                    errors.push(err);
                                }
                            }
                            Err(err) => {
                                if err.is_login_error() {
                                    protocol_session_poisoned = true;
                                }
                                let err_msg = err.to_user_message();
                                let log_msg = format!("纯协议 Flow 积分探测失败：{}", err_msg);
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
                                        push_item_log(it, &log_msg);
                                    },
                                );
                                let flow_status = if err.is_login_error() {
                                    "unauthenticated"
                                } else {
                                    "error"
                                };
                                let patch = AccountFlowPatch {
                                    flow_credits: None,
                                    flow_subscription_credits: None,
                                    flow_topup_credits: None,
                                    flow_paygate_tier: None,
                                    flow_sku: None,
                                    flow_service_tier: None,
                                    flow_refresh_time: None,
                                    flow_status: Some(flow_status.to_string()),
                                    flow_error: Some(err_msg),
                                    flow_checked_at: checked_at,
                                    clear_credits_on_error: false,
                                };
                                let _ =
                                    persist_flow_probe_short_lock(db, account_id, email, &patch);
                            }
                        }
                    }

                    // 3) 开启会员扫描时走纯协议探测家庭组与 Google One 套餐
                    if config.enable_membership_scan
                        && !inner.stopping.load(Ordering::SeqCst)
                        && !skip_requested.load(Ordering::SeqCst)
                        && !control.is_cancelled()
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
                                it.message = Some("正在通过纯协议探测家庭组与 Google One 会员方案...".to_string());
                                push_item_log(it, "纯协议探测家庭组与 Google One 会员...");
                            },
                        );

                        match google_protocol::membership::probe_membership(
                            Arc::clone(&jar),
                            verified_email,
                            &config.protocol_runtime,
                        )
                        .await
                        {
                            Ok(mem) => {
                                if mem.family_status == "not_logged_in" {
                                    protocol_session_poisoned = true;
                                }
                                if mem.family_status == "not_logged_in"
                                    || mem.family_status == "error"
                                {
                                    let reason = mem
                                        .error
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or("未能解析家庭组页面");
                                    let log_msg = format!("纯协议家庭组/会员探测未完成：{}", reason);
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
                                            push_item_log(it, &log_msg);
                                        },
                                    );
                                } else {
                                    let patch = AccountMembershipPatch {
                                        membership_plan: mem.membership_plan.clone(),
                                        family_role: mem.family_role.clone(),
                                        family_member_count: mem.family_member_count,
                                        detected_status_fallback: mem.membership_plan.clone(),
                                        entitlement_source: Some(
                                            "protocol_membership".to_string(),
                                        ),
                                        checked_at: mem.checked_at.clone(),
                                    };
                                    match persist_membership_probe_short_lock(
                                        db, account_id, email, &patch,
                                    ) {
                                        Ok(()) => {
                                            membership_done = true;
                                            let role_raw = mem
                                                .family_role
                                                .as_deref()
                                                .unwrap_or(mem.family_status.as_str());
                                            let role_label = format_family_role_label(role_raw);
                                            let plan_label = format_membership_plan_label(
                                                mem.membership_plan.as_deref(),
                                            );
                                            if let Some(warn_msg) = mem
                                                .error
                                                .as_deref()
                                                .map(str::trim)
                                                .filter(|s| !s.is_empty())
                                            {
                                                notes.push(format!(
                                                    "会员：{} / 家庭：{}（协议；补充提示：{}）",
                                                    plan_label, role_label, warn_msg
                                                ));
                                            } else {
                                                notes.push(format!(
                                                    "会员：{} / 家庭：{}（协议）",
                                                    plan_label, role_label
                                                ));
                                            }
                                        }
                                        Err(err) => errors.push(err),
                                    }
                                }
                            }
                            Err(err) => {
                                if err.is_login_error() {
                                    protocol_session_poisoned = true;
                                }
                                let log_msg = format!(
                                    "纯协议家庭组/会员探测失败：{}",
                                    err.to_user_message()
                                );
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
                                        push_item_log(it, &log_msg);
                                    },
                                );
                            }
                        }
                    }

                    if !protocol_session_poisoned {
                        persist_dirty_protocol_jar(db, account_id, email, &jar);
                    }
                }
                Err(err) => {
                    let (cookie_st, _, login_st) = classify_protocol_session_error(&err);
                    if let Some(st) = cookie_st {
                        update_cookie_status_short_lock(db, account_id, email, st, None);
                    }
                    if let Some(lst) = login_st {
                        save_login_status_short_lock(db, account_id, email, lst);
                    }
                    // 会话核验未通过时绝不回写脏 Cookie，避免串号或失效 Cookie 覆盖本地记录
                    let log_msg = format!(
                        "纯协议会话核验未通过（{}），将视配置决定是否回退浏览器",
                        err.to_user_message()
                    );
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
                            push_item_log(it, &log_msg);
                        },
                    );
                }
            }
        }
    }

    // 决策是否跳过浏览器：若所有目标项均已由纯 HTTP/纯协议完成，免开浏览器直接收尾
    let all_done_without_browser =
        agy_done && colab_done && (!config.enable_membership_scan || membership_done);
    if all_done_without_browser {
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

    // 先校验用户是否已点击停止/跳过，避免把 Step C1/C1.5 期间的取消误报成 browser_fallback_disabled
    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
        let (probe, account, status_synced) =
            read_final_account_and_probe(db, account_id, old_status);
        let finished_at = Utc::now().to_rfc3339();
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
                it.message = Some(msg.to_string());
                it.finished_at = Some(finished_at);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    // 若禁止浏览器回退且仍有缺失项，不启动浏览器，直接给出缺失提示收尾
    if !config.protocol_fallback_to_browser {
        let mut missing_items: Vec<&str> = Vec::new();
        if !agy_done {
            missing_items.push("Gemini OAuth/反重力");
        }
        if !colab_done {
            missing_items.push("Colab");
        }
        if config.enable_membership_scan && !membership_done {
            missing_items.push("家庭组/会员");
        }
        let missing_hint = format!(
            "已关闭浏览器回退，尚有未完成项（{}），请先登录账号补种 Cookie/OAuth 后重试",
            missing_items.join("、")
        );
        let final_msg = if !notes.is_empty() {
            format!("已完成：{}；{}", notes.join(" · "), missing_hint)
        } else if !errors.is_empty() {
            format!("{}；{}", errors.join("；"), missing_hint)
        } else {
            missing_hint
        };
        let (probe, account, status_synced) =
            read_final_account_and_probe(db, account_id, old_status);
        let finished_at = Utc::now().to_rfc3339();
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
                it.status = "failed".to_string();
                it.step = "browser_fallback_disabled".to_string();
                it.human_reason = None;
                it.message = Some(final_msg.clone());
                it.finished_at = Some(finished_at);
                it.window_open = false;
                push_item_log(it, &final_msg);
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
    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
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
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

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

    let cdp_client = match connect_and_prepare_cdp(cdp_port, inner, skip_requested, control).await {
        Ok(c) => c,
        Err(err) => {
            managed_proc.close_gracefully(None).await;
            clear_active_item_pid(inner, account_id);
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let now = Utc::now().to_rfc3339();
            let (st, step, msg) =
                if let Some((abort_st, abort_msg)) = check_abort_reason(inner, skip_requested, control) {
                    (abort_st.to_string(), abort_st.to_string(), abort_msg.to_string())
                } else {
                    ("failed".to_string(), "cdp_failed".to_string(), err)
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
                    it.status = st;
                    it.step = step;
                    it.message = Some(msg.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &msg);
                },
            );
            return;
        }
    };

    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
        managed_proc.close_gracefully(Some(&cdp_client)).await;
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
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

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
                    keep_window_open_for_human = outcome.step != "browser_not_secure";
                    aborted_status = Some(("failed", outcome.step, outcome.message));
                    None
                }
                "terminal_failed" => {
                    keep_window_open_for_human = false;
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
        // 登录确认完成后立即沉淀一次浏览器 Cookie（供后续纯协议探测/申诉复用）
        try_extract_cookies_with_log(
            app,
            inner,
            job_id,
            &cdp_client,
            db,
            account_id,
            email,
            Some(verified_email),
            "登录确认",
        )
        .await;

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
                            keep_window_open_for_human = outcome.step != "browser_not_secure";
                            aborted_status = Some(("failed", outcome.step, outcome.message));
                            Err(String::new())
                        }
                        Ok(outcome) if outcome.status == "terminal_failed" => {
                            keep_window_open_for_human = false;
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
            && !membership_done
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
        // ─── 阶段 4.5：关闭浏览器前再次沉淀最新 Cookie（含 OAuth/探测阶段刷新的会话） ──
        if aborted_status.is_none()
            && !control.is_cancelled()
            && !inner.stopping.load(Ordering::SeqCst)
            && !skip_requested.load(Ordering::SeqCst)
        {
            try_extract_cookies_with_log(
                app,
                inner,
                job_id,
                &cdp_client,
                db,
                account_id,
                email,
                Some(verified_email),
                "探测收尾",
            )
            .await;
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

fn is_risk_login_step(step: &str) -> bool {
    matches!(
        step,
        "identity_unverifiable" | "security_change_blocked" | "browser_not_secure"
    )
}

fn format_risk_reason_label(code: &str) -> &'static str {
    match code {
        "identity_unverifiable" => "无法验证身份",
        "security_change_blocked" => "安全更改被拦截",
        "browser_not_secure" => "浏览器/环境不安全",
        "account_disabled" => "账号已停用",
        _ => "Google 安全风控拦截",
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_rotate_security(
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
    let item_breaker_epoch = current_breaker_epoch(inner);

    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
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
            false,
            |it| {
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    // ─── 阶段 1：启动独立浏览器 + 登录与防串号核验 ──────────────────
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
            it.message = Some("正在启动账号独立浏览器进行安全轮换...".to_string());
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

    register_active_item_pid(inner, account_id, managed_proc.pid());
    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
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
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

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

    let cdp_client = match connect_and_prepare_cdp(
        managed_proc.cdp_port(),
        inner,
        skip_requested,
        control,
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            managed_proc.close_gracefully(None).await;
            clear_active_item_pid(inner, account_id);
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let now = Utc::now().to_rfc3339();
            let (st, step, msg) =
                if let Some((abort_st, abort_msg)) = check_abort_reason(inner, skip_requested, control) {
                    (abort_st.to_string(), abort_st.to_string(), abort_msg.to_string())
                } else {
                    ("failed".to_string(), "cdp_failed".to_string(), err)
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
                    it.status = st;
                    it.step = step;
                    it.message = Some(msg.clone());
                    it.finished_at = Some(now);
                    it.window_open = false;
                    push_item_log(it, &msg);
                },
            );
            return;
        }
    };

    if let Some((st, msg)) = check_abort_reason(inner, skip_requested, control) {
        managed_proc.close_gracefully(Some(&cdp_client)).await;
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
                it.status = st.to_string();
                it.step = st.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    let human_timeout = Duration::from_secs(config.human_timeout_sec);
    let mut keep_window_open_for_human = false;
    let mut aborted_status: Option<(&'static str, String, String)> = None;
    let mut risk_signal_label: Option<&'static str> = None;
    let mut notes: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut password_rotated = false;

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
                                    "浏览器已登录目标账号，继续执行安全凭据轮换",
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
                "terminal_failed" => {
                    if is_risk_login_step(outcome.step.as_str()) {
                        risk_signal_label = Some(format_risk_reason_label(outcome.step.as_str()));
                    }
                    aborted_status = Some(("failed", outcome.step, outcome.message));
                    None
                }
                "manual_action_needed" => {
                    save_login_status_short_lock(db, account_id, email, "needs_human");
                    if outcome.step == "browser_not_secure" {
                        risk_signal_label = Some(format_risk_reason_label("browser_not_secure"));
                        keep_window_open_for_human = false;
                    } else {
                        keep_window_open_for_human = true;
                    }
                    aborted_status = Some(("failed", outcome.step, outcome.message));
                    None
                }
                "cancelled" => {
                    aborted_status = Some((
                        if skip_requested.load(Ordering::SeqCst) {
                            "skipped"
                        } else {
                            "cancelled"
                        },
                        "cancelled".to_string(),
                        outcome.message,
                    ));
                    None
                }
                _ => {
                    if outcome.message.contains("BROWSER_ACCOUNT_MISMATCH:") {
                        save_login_status_short_lock(db, account_id, email, "mismatch");
                    }
                    if is_risk_login_step(outcome.step.as_str()) {
                        risk_signal_label = Some(format_risk_reason_label(outcome.step.as_str()));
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

    if verified_email_opt.is_some()
        && aborted_status.is_none()
        && !control.is_cancelled()
        && !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
    {
        // 登录/重验完成后沉淀一次浏览器 Cookie
        try_extract_cookies_with_log(
            app,
            inner,
            job_id,
            &cdp_client,
            db,
            account_id,
            email,
            verified_email_opt.as_deref(),
            "安全轮换登录确认",
        )
        .await;

        // 可变凭据副本：阶段 2 改密成功后立即热更新密码，确保阶段 3 换 2FA 触发 Reauth 时自动使用新密码
        let mut active_creds = creds.clone();
        let mut continue_to_totp = true;

        // ─── 阶段 2：修改 Google 登录密码 ─────────────────────────────
        if config.rotate_password {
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
                    it.status = "rotating_password".to_string();
                    it.step = "rotating_password".to_string();
                    it.message = Some("正在自动修改 Google 登录密码...".to_string());
                    push_item_log(it, "开始自动修改 Google 登录密码...");
                },
            );

            let candidate_pwd_res: Result<String, String> = if config.password_mode == "custom" {
                Ok(config.custom_password.clone().unwrap_or_default())
            } else {
                match security_rotate_password::generate_strong_password(config.password_length) {
                    Ok(pwd) if pwd == active_creds.password => {
                        security_rotate_password::generate_strong_password(config.password_length)
                    }
                    other => other,
                }
            };

            match candidate_pwd_res {
                Err(err) => {
                    errors.push(format!("生成新密码失败：{}", err));
                    continue_to_totp = false;
                }
                Ok(candidate_pwd) => {
                    let mut on_step = |step: &str, msg: &str| {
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
                                    it.status = "rotating_password".to_string();
                                }
                                it.step = step.to_string();
                                it.message = Some(msg.to_string());
                                push_item_log(it, msg);
                            },
                        );
                    };
                    let mut on_human_required = |info: HumanTakeoverInfo| {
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
                                push_item_log(it, &format!("修改密码需要人工接管：{}", info.message));
                            },
                        );
                        emit_human_required(app, job_id, account_id, email, &info);
                    };
                    let mut on_human_resumed = |resume_msg: &str| {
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
                    };

                    let mut on_pwd_before_submit = |candidate: &str| {
                        if let Err(rec_err) = database::append_security_rotate_recovery_record(
                            account_id,
                            email,
                            "password",
                            candidate,
                            "pre_submit_wal: 即将向 Google 提交新密码前的安全预留（若随后已确认写库可忽略此条）",
                        ) {
                            log::warn!(
                                "改密提交前 WAL 预落盘失败 (account_id={}): {}",
                                account_id,
                                rec_err
                            );
                        }
                    };

                    let pwd_res = security_rotate_password::rotate_google_password_on_cdp(
                        &cdp_client,
                        &active_creds,
                        &candidate_pwd,
                        Some(sms),
                        control,
                        human_timeout,
                        &mut on_step,
                        &mut on_human_required,
                        &mut on_human_resumed,
                        &mut on_pwd_before_submit,
                    )
                    .await;

                    match pwd_res {
                        Ok(SecurityRotateStepOutcome::Confirmed { value: new_pwd, .. }) => {
                            let save_res = {
                                let conn = db.0.lock().map_err(|e| e.to_string());
                                match conn {
                                    Ok(conn) => database::update_account_password_only(
                                        &conn,
                                        account_id,
                                        email,
                                        &new_pwd,
                                    ),
                                    Err(e) => Err(e),
                                }
                            };
                            match save_res {
                                Ok(updated_account) => {
                                    // 立刻热更新内存密码，供阶段 3 2FA Reauth 使用
                                    active_creds.password = new_pwd;
                                    password_rotated = true;
                                    notes.push("密码已更新".to_string());
                                    update_item_state(
                                        app,
                                        inner,
                                        job_id,
                                        account_id,
                                        None,
                                        Some(updated_account),
                                        false,
                                        false,
                                        |it| {
                                            push_item_log(
                                                it,
                                                "Google 登录密码修改成功，已自动写回管理器",
                                            );
                                        },
                                    );
                                    // 改密 Confirmed 且写库成功后立即刷入新会话 Cookie 替代旧 SID
                                    try_extract_cookies_with_log(
                                        app,
                                        inner,
                                        job_id,
                                        &cdp_client,
                                        db,
                                        account_id,
                                        email,
                                        verified_email_opt.as_deref(),
                                        "改密后刷新 Cookie",
                                    )
                                    .await;
                                }
                                Err(err) => {
                                    // 写库失败时将新密码落盘到恢复日志，防止新密码丢失
                                    let rec_hint =
                                        match database::append_security_rotate_recovery_record(
                                            account_id,
                                            email,
                                            "password",
                                            &new_pwd,
                                            &err,
                                        ) {
                                            Ok(path) => {
                                                format!("（候选新密码已备份至恢复文件：{}）", path)
                                            }
                                            Err(rec_err) => {
                                                format!("（备份恢复记录失败：{}）", rec_err)
                                            }
                                        };
                                    let msg = format!(
                                        "Google 密码已修改，但写回本地库失败：{}{}；已中止后续步骤",
                                        err, rec_hint
                                    );
                                    errors.push(msg.clone());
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
                                            push_item_log(it, &msg);
                                        },
                                    );
                                    continue_to_totp = false;
                                }
                            }
                        }
                        Ok(SecurityRotateStepOutcome::TerminalFailed {
                            reason_code,
                            message,
                            is_risk_signal,
                        }) => {
                            if is_risk_signal || is_risk_login_step(reason_code.as_str()) {
                                risk_signal_label =
                                    Some(format_risk_reason_label(reason_code.as_str()));
                            }
                            aborted_status = Some(("failed", reason_code, message));
                            continue_to_totp = false;
                        }
                        Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value,
                            reason,
                        }) => {
                            // 状态不明：保留浏览器窗口方便人工核对，绝不覆写主库旧密码，落盘恢复记录并中止 2FA 步骤
                            keep_window_open_for_human = true;
                            let rec_hint = match database::append_security_rotate_recovery_record(
                                account_id,
                                email,
                                "password",
                                &candidate_value,
                                &reason,
                            ) {
                                Ok(path) => format!(
                                    "已在提交前将候选凭据写入恢复文件：{}（未覆盖本地旧密码，已保留浏览器窗口，请核对当前浏览器窗口后再更新）",
                                    path
                                ),
                                Err(rec_err) => format!(
                                    "未覆盖本地旧密码，已保留浏览器窗口，请核对当前浏览器窗口（写入恢复文件失败：{}）",
                                    rec_err
                                ),
                            };
                            let msg = format!(
                                "修改密码结果未确认（{}）；{}；已跳过后续 2FA 更换",
                                reason, rec_hint
                            );
                            errors.push(msg.clone());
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
                                    push_item_log(it, &msg);
                                },
                            );
                            continue_to_totp = false;
                        }
                        Ok(SecurityRotateStepOutcome::Cancelled(msg)) => {
                            aborted_status = Some((
                                if skip_requested.load(Ordering::SeqCst) {
                                    "skipped"
                                } else {
                                    "cancelled"
                                },
                                "cancelled".to_string(),
                                msg,
                            ));
                            continue_to_totp = false;
                        }
                        Ok(SecurityRotateStepOutcome::Failed {
                            reason_code,
                            message,
                        }) => {
                            if is_risk_login_step(reason_code.as_str()) {
                                risk_signal_label =
                                    Some(format_risk_reason_label(reason_code.as_str()));
                            }
                            errors.push(format!("修改密码失败：{}", message));
                            continue_to_totp = false;
                        }
                        Err(err) => {
                            errors.push(format!("修改密码异常：{}", err));
                            continue_to_totp = false;
                        }
                    }
                }
            }
        }

        // ─── 阶段 3：更换 / 新增 Google Authenticator 2FA 密钥 ────────
        if continue_to_totp
            && config.rotate_totp
            && aborted_status.is_none()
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
                    it.status = "rotating_totp".to_string();
                    it.step = "rotating_totp".to_string();
                    it.message =
                        Some("正在自动更换 / 新增 Google Authenticator 2FA 密钥...".to_string());
                    push_item_log(it, "开始自动更换 / 新增 Google Authenticator 2FA 密钥...");
                },
            );

            let mut on_step = |step: &str, msg: &str| {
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
                            it.status = "rotating_totp".to_string();
                        }
                        it.step = step.to_string();
                        it.message = Some(msg.to_string());
                        push_item_log(it, msg);
                    },
                );
            };
            let mut on_human_required = |info: HumanTakeoverInfo| {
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
                        push_item_log(it, &format!("更换 2FA 需要人工接管：{}", info.message));
                    },
                );
                emit_human_required(app, job_id, account_id, email, &info);
            };
            let mut on_human_resumed = |resume_msg: &str| {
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
            };

            let mut on_totp_before_submit = |candidate: &str| {
                if let Err(rec_err) = database::append_security_rotate_recovery_record(
                    account_id,
                    email,
                    "totp_secret",
                    candidate,
                    "pre_submit_wal: 即将向 Google 提交新 2FA Verify 校验前的安全预留（若随后已确认写库可忽略此条）",
                ) {
                    log::warn!(
                        "2FA 提交前 WAL 预落盘失败 (account_id={}): {}",
                        account_id,
                        rec_err
                    );
                }
            };

            let totp_res = security_rotate_totp::rotate_google_totp_on_cdp(
                &cdp_client,
                &active_creds,
                Some(sms),
                control,
                human_timeout,
                &mut on_step,
                &mut on_human_required,
                &mut on_human_resumed,
                &mut on_totp_before_submit,
            )
            .await;

            match totp_res {
                Ok(SecurityRotateStepOutcome::Confirmed {
                    value: new_secret, ..
                }) => {
                    let save_res = {
                        let conn = db.0.lock().map_err(|e| e.to_string());
                        match conn {
                            Ok(conn) => database::update_account_secret_only(
                                &conn,
                                account_id,
                                email,
                                &new_secret,
                            ),
                            Err(e) => Err(e),
                        }
                    };
                    match save_res {
                        Ok(updated_account) => {
                            notes.push("2FA 已更新".to_string());
                            update_item_state(
                                app,
                                inner,
                                job_id,
                                account_id,
                                None,
                                Some(updated_account),
                                false,
                                false,
                                |it| {
                                    push_item_log(
                                        it,
                                        "Authenticator 2FA 密钥已更换，已自动写回管理器",
                                    );
                                },
                            );
                        }
                        Err(err) => {
                            let rec_hint = match database::append_security_rotate_recovery_record(
                                account_id,
                                email,
                                "totp_secret",
                                &new_secret,
                                &err,
                            ) {
                                Ok(path) => {
                                    format!("（新 2FA 密钥已备份至恢复文件：{}）", path)
                                }
                                Err(rec_err) => {
                                    format!("（备份恢复记录失败：{}）", rec_err)
                                }
                            };
                            let msg = format!(
                                "Authenticator 2FA 已更换，但写回本地库失败：{}{}",
                                err, rec_hint
                            );
                            errors.push(msg.clone());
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
                                    push_item_log(it, &msg);
                                },
                            );
                        }
                    }
                }
                Ok(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code,
                    message,
                    is_risk_signal,
                }) => {
                    if is_risk_signal || is_risk_login_step(reason_code.as_str()) {
                        risk_signal_label = Some(format_risk_reason_label(reason_code.as_str()));
                    }
                    let msg = if password_rotated {
                        format!("密码已修改并保存；2FA 更换被风控中断：{}", message)
                    } else {
                        format!("2FA 更换被风控中断：{}", message)
                    };
                    aborted_status = Some(("failed", reason_code, msg));
                }
                Ok(SecurityRotateStepOutcome::Ambiguous {
                    candidate_value,
                    reason,
                }) => {
                    keep_window_open_for_human = true;
                    let rec_hint = match database::append_security_rotate_recovery_record(
                        account_id,
                        email,
                        "totp_secret",
                        &candidate_value,
                        &reason,
                    ) {
                        Ok(path) => format!(
                            "已在提交前将候选凭据写入恢复文件：{}（未覆盖本地旧 2FA 密钥，已保留浏览器窗口，请核对当前浏览器窗口后再更新）",
                            path
                        ),
                        Err(rec_err) => {
                            format!(
                                "未覆盖本地旧 2FA 密钥，已保留浏览器窗口，请核对当前浏览器窗口（写入恢复文件失败：{}）",
                                rec_err
                            )
                        }
                    };
                    let msg = if password_rotated {
                        format!(
                            "密码已修改并保存；2FA 更换结果未确认（{}）；{}",
                            reason, rec_hint
                        )
                    } else {
                        format!("2FA 更换结果未确认（{}）；{}", reason, rec_hint)
                    };
                    errors.push(msg.clone());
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
                            push_item_log(it, &msg);
                        },
                    );
                }
                Ok(SecurityRotateStepOutcome::Cancelled(msg)) => {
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
                            push_item_log(it, &format!("2FA 更换已取消：{}", msg));
                        },
                    );
                    let cancel_status = if skip_requested.load(Ordering::SeqCst) {
                        "skipped"
                    } else {
                        "cancelled"
                    };
                    if password_rotated {
                        aborted_status = Some((
                            cancel_status,
                            "partial_rotated_totp_cancelled".to_string(),
                            format!("密码已修改并保存；2FA 更换已取消：{}", msg),
                        ));
                    } else {
                        aborted_status = Some((cancel_status, cancel_status.to_string(), msg));
                    }
                }
                Ok(SecurityRotateStepOutcome::Failed {
                    reason_code,
                    message,
                }) => {
                    if is_risk_login_step(reason_code.as_str()) {
                        risk_signal_label = Some(format_risk_reason_label(reason_code.as_str()));
                    }
                    let msg = if password_rotated {
                        format!("密码已修改并保存；2FA 更换失败：{}", message)
                    } else {
                        format!("2FA 更换失败：{}", message)
                    };
                    errors.push(msg);
                }
                Err(err) => {
                    let msg = if password_rotated {
                        format!("密码已修改并保存；2FA 更换异常：{}", err)
                    } else {
                        format!("2FA 更换异常：{}", err)
                    };
                    errors.push(msg);
                }
            }
        }
    }

    // ─── 阶段 4：终态计算 + 风控熔断结算 + 关窗/留窗 + 终态广播 ──────
    let skip_now = skip_requested.load(Ordering::SeqCst);
    let stopping_now = inner.stopping.load(Ordering::SeqCst);

    let (final_status, final_step, final_msg) = if let Some((st, step, msg)) = aborted_status {
        (st.to_string(), step, msg)
    } else if skip_now {
        let (step, msg) = if password_rotated {
            let detail = if !errors.is_empty() {
                format!("密码已修改并保存；用户已跳过后续步骤（{}）", errors.join("；"))
            } else {
                "密码已修改并保存；用户已跳过后续步骤".to_string()
            };
            ("partial_rotated_totp_cancelled".to_string(), detail)
        } else {
            ("skipped".to_string(), "用户已跳过该账号".to_string())
        };
        ("skipped".to_string(), step, msg)
    } else if stopping_now {
        let (step, msg) = if password_rotated {
            let detail = if !errors.is_empty() {
                format!("密码已修改并保存；任务已停止（{}）", errors.join("；"))
            } else {
                "密码已修改并保存；任务已停止".to_string()
            };
            ("partial_rotated_totp_cancelled".to_string(), detail)
        } else {
            ("cancelled".to_string(), "任务已停止".to_string())
        };
        ("cancelled".to_string(), step, msg)
    } else if errors.is_empty() {
        let msg = if notes.is_empty() {
            "安全凭据轮换完成".to_string()
        } else {
            format!("安全轮换完成（{}）", notes.join(" · "))
        };
        ("succeeded".to_string(), "succeeded".to_string(), msg)
    } else {
        let step = if password_rotated {
            "partial_rotated_totp_failed".to_string()
        } else {
            "rotate_error".to_string()
        };
        let msg = errors.join("；");
        ("failed".to_string(), step, msg)
    };

    if let Some(reason_label) = risk_signal_label {
        record_risk_signal_and_maybe_trip_breaker(
            app,
            inner,
            job_id,
            config,
            item_breaker_epoch,
            reason_label,
        );
    } else if final_status == "succeeded" {
        reset_risk_streak(inner, item_breaker_epoch);
    }

    if verified_email_opt.is_some()
        && final_status == "succeeded"
        && !skip_now
        && !stopping_now
    {
        // 轮换收尾关闭浏览器前再刷新一次最新 Cookie（覆盖改密/换 2FA 后的新会话）
        try_extract_cookies_with_log(
            app,
            inner,
            job_id,
            &cdp_client,
            db,
            account_id,
            email,
            verified_email_opt.as_deref(),
            "安全轮换收尾",
        )
        .await;
    }

    let should_keep_by_config = !keep_window_open_for_human
        && !config.close_browser_after_login
        && final_status == "succeeded"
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

/// 纯协议批量探测（绝不启动浏览器）：
/// 1) 如有 Gemini OAuth -> 纯 HTTP 测反重力与 1-Token 预检并落库
/// 2) 如有 Colab OAuth -> 纯 HTTP 测 Colab 并落库
/// 3) 加载本地 `account_cookies` -> `verify_google_session` 核验归属后依次测未完成 Colab / Flow / 家庭组与 Google One
/// 4) 回写 dirty cookie 并广播最终 `automation-item-updated`
#[allow(clippy::too_many_arguments)]
async fn execute_protocol_probe(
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
    control: &LoginControl,
    skip_requested: &AtomicBool,
) {
    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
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
            false,
            |it| {
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    let mut oauth_any_success = false;
    let mut colab_done = false;
    let mut notes: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut final_human_reason: Option<String> = None;
    let mut override_step: Option<String> = None;

    // 1. 如有 Gemini OAuth -> 纯 HTTP 测反重力与 1-Token 预检并落库
    if !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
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
                    it.message = Some("正在通过 Gemini OAuth 探测反重力与四档权益...".to_string());
                    push_item_log(it, "纯协议探测：开始通过 Gemini OAuth 探测反重力与权益");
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
                Ok(Some(warn)) => {
                    oauth_any_success = true;
                    notes.push(warn);
                }
                Ok(None) => {
                    if let Some(fail_msg) = antigravity_probe_failure_reason(&outcome) {
                        errors.push(fail_msg);
                    } else {
                        oauth_any_success = true;
                        notes.push(format_antigravity_probe_note(&outcome));
                    }
                }
                Err(err) => errors.push(err),
            }
        }
    }

    // 2. 如有 Colab OAuth -> 纯 HTTP 测 Colab 并落库
    if !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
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
                    it.message = Some("正在通过 Colab OAuth 查询计算单元...".to_string());
                    push_item_log(it, "纯协议探测：开始通过 Colab OAuth 查询计算单元");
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
                    oauth_any_success = true;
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
                    let log_msg = format!("Colab OAuth 查询失败（将尝试使用 Cookie 探测）：{}", err);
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
                            push_item_log(it, &log_msg);
                        },
                    );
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

    // 3. 加载本地 account_cookies 并执行纯协议会话核验与探测
    if !inner.stopping.load(Ordering::SeqCst)
        && !skip_requested.load(Ordering::SeqCst)
        && !control.is_cancelled()
    {
        match load_protocol_jar_status_for_account(db, account_id, email) {
            LoadedProtocolJar::Mismatch => {
                override_step = Some("cookie_mismatch".to_string());
                final_human_reason = Some("cookie_mismatch".to_string());
                let mismatch_msg = "本地 Cookie 已标记为串号（mismatch），已拒绝加载以防串号，请重新导入对应账号的 Cookie 或运行一次自动登录".to_string();
                errors.push(mismatch_msg.clone());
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
                        push_item_log(it, &mismatch_msg);
                    },
                );
            }
            LoadedProtocolJar::Missing => {
                if oauth_any_success {
                    notes.push("缺少本地 Cookie（已跳过 Colab/Flow/家庭组协议探测）".to_string());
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
                                "未找到本地有效 Google Cookie（cookie_missing），仅保留 OAuth 探测结果",
                            );
                        },
                    );
                } else {
                    override_step = Some("cookie_missing".to_string());
                    final_human_reason = Some("cookie_missing".to_string());
                    errors.push(
                        "缺少有效的 Google 登录 Cookie，且无可用 OAuth 凭据，请先导入 Cookie 或运行一次自动登录"
                            .to_string(),
                    );
                }
            }
            LoadedProtocolJar::Ready { jar, .. } => {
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
                        it.status = "verifying_cookie".to_string();
                        it.step = "verifying_cookie".to_string();
                        it.message = Some("正在核验 Google 会话 Cookie 有效性...".to_string());
                        push_item_log(it, "纯协议探测：开始核验 Google 会话 Cookie");
                    },
                );

                match google_protocol::session::verify_google_session(
                    Arc::clone(&jar),
                    email,
                    &config.protocol_runtime,
                )
                .await
                {
                    Ok(res) => {
                        let verified_email = res.verified_email.as_deref().unwrap_or(email);
                        let mut protocol_session_poisoned = false;
                        update_cookie_status_short_lock(
                            db,
                            account_id,
                            email,
                            "valid",
                            Some(verified_email),
                        );
                        save_login_status_short_lock(db, account_id, email, "logged_in");

                        // 3a) 未完成的 Colab
                        if !colab_done
                            && !inner.stopping.load(Ordering::SeqCst)
                            && !skip_requested.load(Ordering::SeqCst)
                            && !control.is_cancelled()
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
                                    it.message = Some("正在纯协议探测 Colab 计算单元...".to_string());
                                    push_item_log(it, "纯协议探测 Colab 计算单元...");
                                },
                            );

                            let checked_at = Utc::now().to_rfc3339();
                            match google_protocol::colab::probe_colab_ccu(
                                Arc::clone(&jar),
                                Some(verified_email),
                                &config.protocol_runtime,
                            )
                            .await
                            {
                                Ok(r) => {
                                    notes.push(match r.compute_units {
                                        Some(cu) => format!("Colab {:.2} CU", cu),
                                        None => "Colab 已探测".to_string(),
                                    });
                                    let patch = AccountColabPatch {
                                        colab_compute_units: r.compute_units,
                                        colab_consumption_rate: r.consumption_rate,
                                        colab_tier: r.subscription_tier,
                                        colab_source: Some("protocol_cookie".to_string()),
                                        colab_error: None,
                                        colab_checked_at: r.checked_at,
                                        clear_balance_on_error: false,
                                    };
                                    let persist_res = {
                                        let conn = db.0.lock().map_err(|e| e.to_string());
                                        match conn {
                                            Ok(conn) => persist_colab_probe_if_consistent(
                                                &conn,
                                                account_id,
                                                email,
                                                None,
                                                &patch,
                                            ),
                                            Err(e) => Err(e),
                                        }
                                    };
                                    if let Err(err) = persist_res {
                                        errors.push(err);
                                    }
                                }
                                Err(err) => {
                                    if err.is_login_error() {
                                        protocol_session_poisoned = true;
                                    }
                                    let err_msg = err.to_user_message();
                                    errors.push(format!("Colab 探测失败：{}", err_msg));
                                    let patch = AccountColabPatch {
                                        colab_compute_units: None,
                                        colab_consumption_rate: None,
                                        colab_tier: None,
                                        colab_source: Some("protocol_cookie".to_string()),
                                        colab_error: Some(err_msg),
                                        colab_checked_at: checked_at,
                                        clear_balance_on_error: false,
                                    };
                                    if let Ok(conn) = db.0.lock() {
                                        let _ = persist_colab_probe_if_consistent(
                                            &conn,
                                            account_id,
                                            email,
                                            None,
                                            &patch,
                                        );
                                    }
                                }
                            }
                        }

                        // 3b) Flow 积分
                        if config.enable_flow_probe
                            && !inner.stopping.load(Ordering::SeqCst)
                            && !skip_requested.load(Ordering::SeqCst)
                            && !control.is_cancelled()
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
                                    it.status = "probing_flow".to_string();
                                    it.step = "probing_flow".to_string();
                                    it.message = Some("正在纯协议探测 Google Flow 积分...".to_string());
                                    push_item_log(it, "纯协议探测 Google Flow 积分...");
                                },
                            );

                            let checked_at = Utc::now().to_rfc3339();
                            match google_protocol::flow::probe_flow_credits(
                                Arc::clone(&jar),
                                &config.protocol_runtime,
                            )
                            .await
                            {
                                Ok(flow) => {
                                    notes.push(match flow.credits {
                                        Some(cr) => format!("Flow {:.0} 积分", cr),
                                        None => "Flow 已探测".to_string(),
                                    });
                                    let patch = AccountFlowPatch {
                                        flow_credits: flow.credits,
                                        flow_subscription_credits: flow.subscription_credits,
                                        flow_topup_credits: flow.top_up_credits,
                                        flow_paygate_tier: flow.user_paygate_tier,
                                        flow_sku: flow.sku,
                                        flow_service_tier: flow.service_tier,
                                        flow_refresh_time: flow.refresh_time,
                                        flow_status: Some(flow.state),
                                        flow_error: flow.error,
                                        flow_checked_at: flow.checked_at,
                                        clear_credits_on_error: false,
                                    };
                                    if let Err(err) = persist_flow_probe_short_lock(
                                        db, account_id, email, &patch,
                                    ) {
                                        errors.push(err);
                                    }
                                }
                                Err(err) => {
                                    if err.is_login_error() {
                                        protocol_session_poisoned = true;
                                    }
                                    let err_msg = err.to_user_message();
                                    errors.push(format!("Flow 积分探测失败：{}", err_msg));
                                    let flow_status = if err.is_login_error() {
                                        "unauthenticated"
                                    } else {
                                        "error"
                                    };
                                    let patch = AccountFlowPatch {
                                        flow_credits: None,
                                        flow_subscription_credits: None,
                                        flow_topup_credits: None,
                                        flow_paygate_tier: None,
                                        flow_sku: None,
                                        flow_service_tier: None,
                                        flow_refresh_time: None,
                                        flow_status: Some(flow_status.to_string()),
                                        flow_error: Some(err_msg),
                                        flow_checked_at: checked_at,
                                        clear_credits_on_error: false,
                                    };
                                    let _ = persist_flow_probe_short_lock(
                                        db, account_id, email, &patch,
                                    );
                                }
                            }
                        }

                        // 3c) 家庭组与 Google One 会员
                        if config.enable_membership_scan
                            && !inner.stopping.load(Ordering::SeqCst)
                            && !skip_requested.load(Ordering::SeqCst)
                            && !control.is_cancelled()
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
                                    it.message =
                                        Some("正在纯协议探测家庭组与 Google One 会员...".to_string());
                                    push_item_log(it, "纯协议探测家庭组与 Google One 会员...");
                                },
                            );

                            match google_protocol::membership::probe_membership(
                                Arc::clone(&jar),
                                verified_email,
                                &config.protocol_runtime,
                            )
                            .await
                            {
                                Ok(mem) => {
                                    if mem.family_status == "not_logged_in" {
                                        protocol_session_poisoned = true;
                                        errors.push("家庭组探测提示未登录".to_string());
                                    } else if mem.family_status == "error" {
                                        errors.push(format!(
                                            "家庭组/会员探测失败：{}",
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
                                            entitlement_source: Some(
                                                "protocol_membership".to_string(),
                                            ),
                                            checked_at: mem.checked_at.clone(),
                                        };
                                        match persist_membership_probe_short_lock(
                                            db, account_id, email, &patch,
                                        ) {
                                            Ok(()) => {
                                                let role_raw = mem
                                                    .family_role
                                                    .as_deref()
                                                    .unwrap_or(mem.family_status.as_str());
                                                let role_label = format_family_role_label(role_raw);
                                                let plan_label = format_membership_plan_label(
                                                    mem.membership_plan.as_deref(),
                                                );
                                                if let Some(warn_msg) = mem
                                                    .error
                                                    .as_deref()
                                                    .map(str::trim)
                                                    .filter(|s| !s.is_empty())
                                                {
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
                                    if err.is_login_error() {
                                        protocol_session_poisoned = true;
                                    }
                                    errors.push(format!(
                                        "家庭组/会员探测失败：{}",
                                        err.to_user_message()
                                    ));
                                }
                            }
                        }

                        if !protocol_session_poisoned {
                            persist_dirty_protocol_jar(db, account_id, email, &jar);
                        }
                    }
                    Err(err) => {
                        let (cookie_st, human_reason_opt, login_st) =
                            classify_protocol_session_error(&err);
                        if let Some(st) = cookie_st {
                            update_cookie_status_short_lock(db, account_id, email, st, None);
                        }
                        if let Some(lst) = login_st {
                            save_login_status_short_lock(db, account_id, email, lst);
                        }
                        // 核验失败（含串号与登录失效）绝不回写脏 Cookie

                        let err_msg = err.to_user_message();
                        let is_mismatch = matches!(err, ProtocolError::AccountMismatch(_));
                        if is_mismatch {
                            // 串号 Cookie 即使 OAuth 成功也绝不能静默报 succeeded，必须暴露到 errors 引起修正
                            override_step = Some("cookie_mismatch".to_string());
                            final_human_reason = Some("cookie_mismatch".to_string());
                            errors.push(format!("Cookie 串号告警：{}", err_msg));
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
                                        &format!("Cookie 会话归属不匹配（cookie_mismatch）：{}", err_msg),
                                    );
                                },
                            );
                        } else if oauth_any_success {
                            notes.push(format!(
                                "Cookie 核验未通过（{}），已保留 OAuth 探测结果",
                                err_msg
                            ));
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
                                        &format!(
                                            "Cookie 会话核验未通过（{}），保留已有 OAuth 探测结果",
                                            err_msg
                                        ),
                                    );
                                },
                            );
                        } else {
                            if let Some(hr) = human_reason_opt {
                                override_step = Some(hr.to_string());
                                final_human_reason = Some(hr.to_string());
                            }
                            errors.push(err_msg);
                        }
                    }
                }
            }
        }
    }

    // 4. 终态广播（绝不打开浏览器窗口）
    let (probe, account, status_synced) = read_final_account_and_probe(db, account_id, old_status);
    let finished_at = Utc::now().to_rfc3339();
    let skip_now = skip_requested.load(Ordering::SeqCst);
    let stopping_now = inner.stopping.load(Ordering::SeqCst);

    let (final_status, final_step, final_msg) = if skip_now {
        (
            "skipped".to_string(),
            "skipped".to_string(),
            "用户已跳过该账号".to_string(),
        )
    } else if stopping_now || control.is_cancelled() {
        (
            "cancelled".to_string(),
            "cancelled".to_string(),
            "任务已停止".to_string(),
        )
    } else if errors.is_empty() {
        let msg = if notes.is_empty() {
            "纯协议探测完成".to_string()
        } else {
            notes.join(" · ")
        };
        ("succeeded".to_string(), "succeeded".to_string(), msg)
    } else {
        let step = override_step.unwrap_or_else(|| "protocol_probe_error".to_string());
        let msg = if notes.is_empty() {
            errors.join("；")
        } else {
            format!("{}（异常：{}）", notes.join(" · "), errors.join("；"))
        };
        ("failed".to_string(), step, msg)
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
            it.status = final_status;
            it.step = final_step;
            it.human_reason = final_human_reason;
            it.message = Some(final_msg.clone());
            it.finished_at = Some(finished_at);
            it.window_open = false;
            push_item_log(it, &final_msg);
        },
    );
}

/// 纯协议批量执行 Antigravity 解封申诉（绝不启动浏览器）
#[allow(clippy::too_many_arguments)]
async fn execute_protocol_appeal(
    app: &AppHandle,
    inner: &AutomationInner,
    job_id: &str,
    config: &EffectiveJobConfig,
    db: &Database,
    account_id: i64,
    email: &str,
    old_status: &str,
    control: &LoginControl,
    skip_requested: &AtomicBool,
) {
    // 1. 检查取消 / 跳过
    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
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
            false,
            |it| {
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(now);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    // 2. 加载本地 Cookie（拒绝已标记 mismatch 的串号 Cookie，并检查是否已验活归属）
    let (jar, verified_for_email) = match load_protocol_jar_status_for_account(db, account_id, email)
    {
        LoadedProtocolJar::Ready {
            jar,
            verified_for_email,
        } => (jar, verified_for_email),
        LoadedProtocolJar::Mismatch => {
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let finished_at = Utc::now().to_rfc3339();
            let msg = "本地 Cookie 已标记为串号（mismatch），已拒绝发起纯协议解封申诉，请重新导入对应账号的 Cookie 或运行一次自动登录".to_string();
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
                    it.status = "failed".to_string();
                    it.step = "cookie_mismatch".to_string();
                    it.human_reason = Some("cookie_mismatch".to_string());
                    it.message = Some(msg.clone());
                    it.finished_at = Some(finished_at);
                    it.window_open = false;
                    push_item_log(it, &msg);
                },
            );
            return;
        }
        LoadedProtocolJar::Missing => {
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let finished_at = Utc::now().to_rfc3339();
            let msg = "缺少有效的 Google 登录 Cookie，无法发起纯协议解封申诉，请先导入 Cookie 或运行一次自动登录".to_string();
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
                    it.status = "failed".to_string();
                    it.step = "cookie_missing".to_string();
                    it.human_reason = Some("cookie_missing".to_string());
                    it.message = Some(msg.clone());
                    it.finished_at = Some(finished_at);
                    it.window_open = false;
                    push_item_log(it, &msg);
                },
            );
            return;
        }
    };

    // 2.5 防串号强核验：若本地 Cookie 未曾通过归属核验（status != "valid" 或 verified_email 不匹配目标邮箱），
    // 发起申诉前必须先调用 verify_google_session 确认归属，绝不拿未验过归属的 Cookie 替别的账号提交解封申诉
    if !verified_for_email {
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
                it.status = "verifying_cookie".to_string();
                it.step = "verifying_cookie".to_string();
                it.message = Some("申诉前正在核验 Google 会话 Cookie 归属与有效性...".to_string());
                push_item_log(it, "纯协议申诉前：先核验 Google 会话 Cookie 归属");
            },
        );

        let verify_fut = google_protocol::session::verify_google_session(
            Arc::clone(&jar),
            email,
            &config.protocol_runtime,
        );
        let verify_outcome = tokio::select! {
            res = verify_fut => Some(res),
            _ = async {
                loop {
                    if check_abort_reason(inner, skip_requested, control).is_some() {
                        break;
                    }
                    sleep(Duration::from_millis(120)).await;
                }
            } => None,
        };

        let Some(verify_res) = verify_outcome else {
            if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
                let (probe, account, status_synced) =
                    read_final_account_and_probe(db, account_id, old_status);
                let finished_at = Utc::now().to_rfc3339();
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
                        it.status = status.to_string();
                        it.step = status.to_string();
                        it.message = Some(msg.to_string());
                        it.finished_at = Some(finished_at);
                        it.window_open = false;
                        push_item_log(it, msg);
                    },
                );
            }
            return;
        };

        match verify_res {
            Ok(res) => {
                let verified_email = res.verified_email.as_deref().unwrap_or(email);
                update_cookie_status_short_lock(
                    db,
                    account_id,
                    email,
                    "valid",
                    Some(verified_email),
                );
                save_login_status_short_lock(db, account_id, email, "logged_in");
                persist_dirty_protocol_jar(db, account_id, email, &jar);
            }
            Err(err) => {
                let (cookie_st, human_reason_opt, login_st) = classify_protocol_session_error(&err);
                if let Some(st) = cookie_st {
                    update_cookie_status_short_lock(db, account_id, email, st, None);
                }
                if let Some(lst) = login_st {
                    save_login_status_short_lock(db, account_id, email, lst);
                }
                let err_msg = format!("申诉前会话核验未通过（已中止申诉）：{}", err.to_user_message());
                let step = human_reason_opt
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "verify_cookie_failed".to_string());
                let (probe, account, status_synced) =
                    read_final_account_and_probe(db, account_id, old_status);
                let finished_at = Utc::now().to_rfc3339();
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
                        it.status = "failed".to_string();
                        it.step = step;
                        it.human_reason = human_reason_opt.map(ToString::to_string);
                        it.message = Some(err_msg.clone());
                        it.finished_at = Some(finished_at);
                        it.window_open = false;
                        push_item_log(it, &err_msg);
                    },
                );
                return;
            }
        }
    }

    if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
        let (probe, account, status_synced) =
            read_final_account_and_probe(db, account_id, old_status);
        let finished_at = Utc::now().to_rfc3339();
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
                it.status = status.to_string();
                it.step = status.to_string();
                it.message = Some(msg.to_string());
                it.finished_at = Some(finished_at);
                it.window_open = false;
                push_item_log(it, msg);
            },
        );
        return;
    }

    // 3. 发起纯协议双通路申诉（支持请求进行中及时响应停止/跳过；一旦拿到 Ok(result) 必落库回执绝不丢单）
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
            it.status = "appealing".to_string();
            it.step = "appealing".to_string();
            it.message = Some(format!(
                "正在执行 Antigravity 纯协议解封申诉（模式：{}）...",
                config.appeal_mode
            ));
            push_item_log(
                it,
                &format!("开始执行 Antigravity 纯协议解封申诉（模式：{}）", config.appeal_mode),
            );
        },
    );

    let appeal_fut = google_protocol::appeal::submit_antigravity_appeal(
        Arc::clone(&jar),
        email,
        &config.appeal_mode,
        &config.protocol_runtime,
    );
    let appeal_outcome = tokio::select! {
        res = appeal_fut => Some(res),
        _ = async {
            loop {
                if check_abort_reason(inner, skip_requested, control).is_some() {
                    break;
                }
                sleep(Duration::from_millis(120)).await;
            }
        } => None,
    };

    let Some(appeal_res) = appeal_outcome else {
        // 请求尚未完成即被用户取消/跳过，及时释放 worker，不落库未完成的申诉结果
        if let Some((status, msg)) = check_abort_reason(inner, skip_requested, control) {
            let (probe, account, status_synced) =
                read_final_account_and_probe(db, account_id, old_status);
            let finished_at = Utc::now().to_rfc3339();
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
                    it.status = status.to_string();
                    it.step = status.to_string();
                    it.message = Some(msg.to_string());
                    it.finished_at = Some(finished_at);
                    it.window_open = false;
                    push_item_log(it, msg);
                },
            );
        }
        return;
    };

    let mut extra_logs: Vec<String> = Vec::new();
    let mut final_human_reason: Option<String> = None;

    let (final_status, final_step, final_msg) = match appeal_res {
        Ok(result) => {
            if !result.appeal_page_message.trim().is_empty() {
                extra_logs.push(format!("官网 RPC 回执：{}", result.appeal_page_message.trim()));
            }
            if !result.form_message.trim().is_empty() {
                extra_logs.push(format!("解封表单回执：{}", result.form_message.trim()));
            }

            if result.needs_login {
                update_cookie_status_short_lock(db, account_id, email, "expired", None);
                final_human_reason = Some("cookie_expired".to_string());
            } else {
                // 仅在非串号且非登录失效时回写刷新后的 dirty cookie
                persist_dirty_protocol_jar(db, account_id, email, &jar);
            }

            // 统一落库口径：
            // - result.ok == true：按官网 RPC 结果或表单提交状态落 approved / not_banned / submitted / already_submitted
            // - result.ok == false：仅 family_restricted 保留专属码，其余一律落 "failed"（绝不把表单失败的 both 结果标为 approved/submitted）
            let outcome_code = if result.ok {
                if !result.appeal_page_outcome.trim().is_empty() {
                    result.appeal_page_outcome.clone()
                } else if result.form_already_submitted {
                    "already_submitted".to_string()
                } else {
                    "submitted".to_string()
                }
            } else if result.appeal_page_outcome == "family_restricted" {
                "family_restricted".to_string()
            } else {
                "failed".to_string()
            };

            let mut detail_parts: Vec<String> = Vec::new();
            if !result.appeal_page_message.trim().is_empty() {
                detail_parts.push(format!("官网：{}", result.appeal_page_message.trim()));
            }
            if !result.form_message.trim().is_empty() {
                detail_parts.push(format!("表单：{}", result.form_message.trim()));
            }
            let summary_msg = if !result.summary_outcome.trim().is_empty() {
                result.summary_outcome.clone()
            } else if !detail_parts.is_empty() {
                detail_parts.join("；")
            } else if result.ok {
                "解封申诉已提交".to_string()
            } else {
                "解封申诉未完全成功".to_string()
            };

            // 无论随后是否收到停止/跳过信号，只要已拿到 Google 受理回执必先落库，绝不丢单
            let patch = AccountAppealPatch {
                appeal_outcome: Some(outcome_code.clone()),
                appeal_mode: Some(result.mode.clone()),
                appeal_message: Some(summary_msg.clone()),
                appeal_checked_at: result.checked_at.clone(),
            };
            if let Err(db_err) = persist_appeal_result_short_lock(db, account_id, email, &patch) {
                extra_logs.push(format!("写入申诉结果失败：{}", db_err));
            }

            if result.ok {
                ("succeeded".to_string(), outcome_code, summary_msg)
            } else {
                ("failed".to_string(), outcome_code, summary_msg)
            }
        }
        Err(err) => {
            let err_msg = err.to_user_message();
            let (cookie_st, human_reason_opt, login_st) = classify_protocol_session_error(&err);
            if let Some(st) = cookie_st {
                update_cookie_status_short_lock(db, account_id, email, st, None);
            }
            if let Some(lst) = login_st {
                save_login_status_short_lock(db, account_id, email, lst);
            }
            if !err.is_login_error() {
                persist_dirty_protocol_jar(db, account_id, email, &jar);
            }
            if let Some(hr) = human_reason_opt {
                final_human_reason = Some(hr.to_string());
            }

            let outcome_code = if err.is_login_error() {
                "needs_login".to_string()
            } else {
                "failed".to_string()
            };
            let patch = AccountAppealPatch {
                appeal_outcome: Some(outcome_code.clone()),
                appeal_mode: Some(config.appeal_mode.clone()),
                appeal_message: Some(err_msg.clone()),
                appeal_checked_at: Utc::now().to_rfc3339(),
            };
            if let Err(db_err) = persist_appeal_result_short_lock(db, account_id, email, &patch) {
                extra_logs.push(format!("写入申诉结果失败：{}", db_err));
            }

            let step = human_reason_opt
                .map(ToString::to_string)
                .unwrap_or(outcome_code);
            ("failed".to_string(), step, err_msg)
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
        false,
        |it| {
            it.status = final_status;
            it.step = final_step;
            it.human_reason = final_human_reason;
            it.message = Some(final_msg.clone());
            it.finished_at = Some(finished_at);
            it.window_open = false;
            for line in &extra_logs {
                push_item_log(it, line);
            }
            push_item_log(it, &final_msg);
        },
    );
}

fn check_abort_reason(
    inner: &AutomationInner,
    skip_requested: &AtomicBool,
    control: &LoginControl,
) -> Option<(&'static str, &'static str)> {
    if skip_requested.load(Ordering::SeqCst) {
        Some(("skipped", "用户已跳过该账号"))
    } else if inner.stopping.load(Ordering::SeqCst) || control.is_cancelled() {
        Some(("cancelled", "任务已停止"))
    } else {
        None
    }
}

async fn connect_and_prepare_cdp(
    cdp_port: u16,
    inner: &AutomationInner,
    skip_requested: &AtomicBool,
    control: &LoginControl,
) -> Result<CdpClient, String> {
    let deadline = Instant::now() + CDP_WS_CONNECT_TIMEOUT;
    let ws_url = loop {
        if let Some((_, msg)) = check_abort_reason(inner, skip_requested, control) {
            return Err(msg.to_string());
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Err(format!("等待浏览器 CDP 页面接口就绪超时（端口 {}）", cdp_port));
        }
        let slice = remain.min(Duration::from_millis(300));
        match cdp::wait_for_cdp_page_ws(cdp_port, slice).await {
            Ok(url) => break url,
            Err(_) => {
                if let Some((_, msg)) = check_abort_reason(inner, skip_requested, control) {
                    return Err(msg.to_string());
                }
            }
        }
    };

    if let Some((_, msg)) = check_abort_reason(inner, skip_requested, control) {
        return Err(msg.to_string());
    }
    let cdp_client = CdpClient::connect(&ws_url).await?;
    if let Some((_, msg)) = check_abort_reason(inner, skip_requested, control) {
        return Err(msg.to_string());
    }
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
