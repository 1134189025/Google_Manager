//! Google 全自动登录 + 人机无缝接管（1.2s 只读扫描自动续跑）状态机
//!
//! 设计要点：
//! - 复用 `crate::cdp::CdpClient` 驱动已打开的账号独立浏览器标签页
//! - 全程严格防串号：登录前/完成后核验 `verify_google_session_on_cdp`
//! - 遇到认证红线（"This browser or app may not be secure"）、图形验证码、未知手机/辅助邮箱验证等场景，
//!   立即停止自动输入并回调 `on_human_required`，切入只读扫描等待模式（绝不 `bringToFront`、绝不注入输入/点击）
//! - 人工完成卡点后，通过 1.2s 节拍只读扫描（含 700ms 二次防抖确认）或 OAuth 回调事件自动唤醒并无缝续跑后续步骤

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{broadcast, Notify};
use tokio::time::sleep;

use crate::browser_probe::{canonicalize_google_email, verify_google_session_on_cdp};
use crate::cdp::{CdpClient, CdpEvent};
use crate::sms::SmsService;
use crate::totp;

const MAX_PASS_ROUNDS: usize = 110;
const MAX_HUMAN_TAKEOVER_CYCLES: usize = 5;
const HUMAN_SCAN_INTERVAL: Duration = Duration::from_millis(1200);
const HUMAN_RESUME_DEBOUNCE: Duration = Duration::from_millis(700);
const OAUTH_CLICK_COOLDOWN: Duration = Duration::from_secs(3);
const OAUTH_CLICK_COOLDOWN_CHANGED: Duration = Duration::from_millis(800);
const SMS_POLL_ATTEMPTS: usize = 4;
const SMS_POLL_INTERVAL: Duration = Duration::from_secs(4);

#[derive(Debug, Clone)]
pub struct GoogleLoginCredentials {
    pub email: String,
    pub password: String,
    pub totp_secret: Option<String>,
    pub recovery_email: Option<String>,
    pub sms_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginGoal {
    /// 目标：确认该账号已在 Google 活跃登录（不强求进入 OAuth 回调）
    GoogleSession,
    /// 目标：完成 Google 登录并自动点击 OAuth 同意，直到回调跳转 localhost 携带 code=
    OAuthAuthorize,
    /// 目标：进入 myaccount.google.com 敏感子页（如改密码 / Authenticator），
    /// 跳过前置会话短路与结尾 ListAccounts 跳转，仅在 accounts.google.com 域内自动完成二次验证，
    /// 落地 myaccount.google.com 且保留 rapt= 令牌后立即返回 done。
    #[allow(dead_code)]
    MyAccountReauth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoLoginOutcome {
    pub status: String, // "done" | "already_logged_in" | "manual_action_needed" | "terminal_failed" | "cancelled" | "error"
    pub step: String, // "logged_in" | "oauth_done" | "reauth_done" | "captcha" | "browser_not_secure" | "identity_unverifiable" | "security_change_blocked" | "phone_verify" | "recovery_verify" | "password_missing" | "password_error" | "totp_missing" | "totp_error" | "email_error" | "account_disabled" | "awaiting_user" | ...
    pub url: String,
    pub message: String,
    pub oauth_callback_url: Option<String>,
    /// 仅在浏览器会话实际核验通过时有值；不得用任务目标邮箱填充
    pub verified_email: Option<String>,
    pub steps_completed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HumanTakeoverInfo {
    pub reason: String, // 与 step 对齐："captcha" | "browser_not_secure" | "phone_verify" | ...
    pub message: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub enum HumanWaitOutcome {
    /// 扫描检测到页面状态已推进（验证码消失 / 跳到下一步 / OAuth 回调到达 / 已登录），自动恢复！
    Resumed {
        reason: String,
        oauth_callback_url: Option<String>,
    },
    /// 用户取消或跳过
    Cancelled(String),
    /// 等待超时
    Timeout,
    /// 浏览器窗口被手动关闭或 CDP 断连
    BrowserClosed,
}

#[derive(Debug, Clone)]
pub struct LoginControl {
    pub cancel: Arc<AtomicBool>,
    pub manual_scan_notify: Arc<Notify>,
}

impl LoginControl {
    pub fn new() -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            manual_scan_notify: Arc::new(Notify::new()),
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.manual_scan_notify.notify_waiters();
    }

    pub fn trigger_manual_scan(&self) {
        self.manual_scan_notify.notify_one();
    }
}

impl Default for LoginControl {
    fn default() -> Self {
        Self::new()
    }
}

/// 共享前端可见性判定与反诱饵 DOM 查询助手（供只读扫描和控件定位复用）
const FIND_HELPERS_JS: &str = r##"
function isShown(el) {
  if (!el) return false;
  if (el.disabled) return false;
  if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
  if (el.getAttribute && el.getAttribute('aria-hidden') === 'true') return false;
  const style = window.getComputedStyle(el);
  if (!style) return false;
  if (style.display === 'none' || style.visibility === 'hidden') return false;
  if (parseFloat(style.opacity || '1') < 0.05) return false;
  const r = el.getBoundingClientRect();
  if (r.width < 10 || r.height < 10) return false;
  if (r.right < -4 || r.bottom < -4) return false;
  const vw = window.innerWidth || 1920;
  const vh = window.innerHeight || 1080;
  if (r.left > vw + 80 || r.top > vh + 800) return false;
  return true;
}

function firstVis(selectors, excludeName) {
  const excl = excludeName ? String(excludeName).toLowerCase() : '';
  for (const sel of selectors) {
    let nodes = [];
    try { nodes = Array.from(document.querySelectorAll(sel)); } catch (_) { continue; }
    for (const el of nodes) {
      if (excl) {
        const nm = (el.name || '').toLowerCase();
        const id = (el.id || '').toLowerCase();
        if (nm.includes(excl) || id.includes(excl)) continue;
      }
      if (el.getAttribute && el.getAttribute('tabindex') === '-1' && el.tagName === 'INPUT') {
        continue;
      }
      if (!isShown(el)) continue;
      const r = el.getBoundingClientRect();
      return {
        el,
        x: Math.round(r.left + r.width / 2),
        y: Math.round(r.top + r.height / 2),
        w: Math.round(r.width),
        h: Math.round(r.height),
        val: typeof el.value === 'string' ? el.value : '',
        name: el.name || '',
        id: el.id || '',
        type: el.type || ''
      };
    }
  }
  return null;
}

function hasRealCaptcha() {
  const imgs = Array.from(document.querySelectorAll('img#captchaimg, img[alt*="CAPTCHA" i], img[src*="/Captcha"]'));
  for (const img of imgs) {
    if (isShown(img) && img.complete && img.naturalWidth > 20 && img.naturalHeight > 10) {
      return true;
    }
  }
  const iframes = Array.from(document.querySelectorAll('iframe[src*="recaptcha"], iframe[src*="captcha"], iframe[title*="reCAPTCHA" i]'));
  for (const f of iframes) {
    if (!isShown(f)) continue;
    const r = f.getBoundingClientRect();
    if (r.width >= 40 && r.height >= 40) return true;
  }
  const caInput = firstVis(['input#ca', 'input[name="ca"]'], '');
  if (caInput) return true;
  return false;
}

function isPageBusy() {
  const busyNodes = Array.from(document.querySelectorAll('[aria-busy="true"], [role="progressbar"]:not([aria-hidden="true"])'));
  for (const node of busyNodes) {
    if (isShown(node)) return true;
  }
  return false;
}
"##;

const EMAIL_INPUT_SELECTOR_JS: &str = r##"(() => {
  const sels = ['input#identifierId', 'input[type="email"]', 'input[name="identifier"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      const st = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      if (!el.disabled && el.type !== 'hidden' && el.getAttribute('aria-hidden') !== 'true'
          && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') >= 0.05
          && r.width >= 10 && r.height >= 10) return el;
    }
  }
  return null;
})()"##;

const EMAIL_NEXT_BTN_JS: &str = r##"(() => {
  const isBtnVis = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const sels = ['#identifierNext button', '#identifierNext', 'button[type="submit"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (isBtnVis(el)) return el;
    }
  }
  for (const b of document.querySelectorAll('button, [role="button"]')) {
    if (!isBtnVis(b)) continue;
    const t = (b.innerText || b.textContent || '').trim().toLowerCase();
    if (t === 'next' || t === '下一步' || t === 'continue' || t === '继续' || t === '繼續') {
      return b;
    }
  }
  return null;
})()"##;

const PASS_INPUT_SELECTOR_JS: &str = r##"(() => {
  const sels = ['input[name="Passwd"]', 'input[type="password"]', 'input[name="password"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      const nm = (el.name || '').toLowerCase();
      const id = (el.id || '').toLowerCase();
      if (nm.includes('hidden') || id.includes('hidden')) continue;
      if (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('tabindex') === '-1') continue;
      const st = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      if (!el.disabled && el.type !== 'hidden'
          && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') >= 0.05
          && r.width >= 10 && r.height >= 10) return el;
    }
  }
  return null;
})()"##;

const PASS_NEXT_BTN_JS: &str = r##"(() => {
  const isBtnVis = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const sels = ['#passwordNext button', '#passwordNext', 'button[type="submit"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (isBtnVis(el)) return el;
    }
  }
  for (const b of document.querySelectorAll('button, [role="button"]')) {
    if (!isBtnVis(b)) continue;
    const t = (b.innerText || b.textContent || '').trim().toLowerCase();
    if (t === 'next' || t === '下一步' || t === 'sign in' || t === '登录' || t === '登入') {
      return b;
    }
  }
  return null;
})()"##;

const TOTP_INPUT_SELECTOR_JS: &str = r##"(() => {
  const sels = ['input#totpPin', 'input[name="totpPin"]', 'input[autocomplete="one-time-code"]', 'input[type="tel"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (el.getAttribute('aria-hidden') === 'true') continue;
      const st = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      if (!el.disabled && el.type !== 'hidden'
          && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') >= 0.05
          && r.width >= 10 && r.height >= 10) return el;
    }
  }
  return null;
})()"##;

const TOTP_NEXT_BTN_JS: &str = r##"(() => {
  const isBtnVis = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const sels = ['#totpNext button', '#totpNext', 'button[type="submit"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (isBtnVis(el)) return el;
    }
  }
  for (const b of document.querySelectorAll('button, [role="button"]')) {
    if (!isBtnVis(b)) continue;
    const t = (b.innerText || b.textContent || '').trim().toLowerCase();
    if (t === 'next' || t === '下一步' || t === 'verify' || t === '验证' || t === '驗證') {
      return b;
    }
  }
  return null;
})()"##;

const RECOVERY_INPUT_SELECTOR_JS: &str = r##"(() => {
  const sels = [
    'input[name="knowledgePreregisteredEmailResponse"]',
    'input#knowledge-preregistered-email-response',
    'input[type="email"]',
    'input[type="text"]'
  ];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (el.getAttribute('aria-hidden') === 'true') continue;
      const st = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      if (!el.disabled && el.type !== 'hidden'
          && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') >= 0.05
          && r.width >= 10 && r.height >= 10) return el;
    }
  }
  return null;
})()"##;

const SMS_PIN_INPUT_SELECTOR_JS: &str = r##"(() => {
  const sels = ['input#idvPin', 'input[name="idvPin"]', 'input[name="Pin"]', 'input[autocomplete="one-time-code"]', 'input[type="tel"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (el.getAttribute('aria-hidden') === 'true') continue;
      const st = getComputedStyle(el);
      const r = el.getBoundingClientRect();
      if (!el.disabled && el.type !== 'hidden'
          && st.display !== 'none' && st.visibility !== 'hidden' && parseFloat(st.opacity || '1') >= 0.05
          && r.width >= 10 && r.height >= 10) return el;
    }
  }
  return null;
})()"##;

const GENERIC_NEXT_BTN_JS: &str = r##"(() => {
  const isBtnVis = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const sels = ['#idvPreregisteredPhoneNext button', '#idvPreregisteredPhoneNext', '#next', 'button[type="submit"]'];
  for (const s of sels) {
    for (const el of document.querySelectorAll(s)) {
      if (isBtnVis(el)) return el;
    }
  }
  for (const b of document.querySelectorAll('button, [role="button"]')) {
    if (!isBtnVis(b)) continue;
    const t = (b.innerText || b.textContent || '').trim().toLowerCase();
    if (t === 'next' || t === '下一步' || t === 'verify' || t === '验证' || t === '驗證' || t === 'continue' || t === '继续' || t === '繼續') {
      return b;
    }
  }
  return null;
})()"##;

const OAUTH_CONSENT_BTN_JS: &str = r##"(() => {
  const isBtnVis = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const preferredSels = ['#submit_approve_access button', '#submit_approve_access'];
  for (const s of preferredSels) {
    for (const el of document.querySelectorAll(s)) {
      if (isBtnVis(el)) return el;
    }
  }
  const exact = new Set([
    'continue', 'allow', 'sign in', 'yes, continue', "yes, i'm in",
    'confirm', 'grant', 'authorize',
    '继续', '继续使用', '允许', '登录', '同意', '确认', '确定', '授权',
    '繼續', '允許', '登入', '確認'
  ]);
  const candidates = [];
  for (const el of document.querySelectorAll('button, [role="button"], input[type="submit"]')) {
    if (!isBtnVis(el)) continue;
    const text = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
    if (exact.has(text)) {
      candidates.push(el);
    }
  }
  return candidates.length > 0 ? candidates[candidates.length - 1] : null;
})()"##;

#[derive(Debug, Clone)]
struct AccountTile {
    email: String,
    x: f64,
    y: f64,
    out_of_viewport: bool,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub(crate) struct PageSnapshot {
    pub(crate) url: String,
    pub(crate) ready_state: String,
    pub(crate) page_busy: bool,
    pub(crate) page_title: String,
    pub(crate) inline_error: String,
    pub(crate) has_captcha: bool,
    pub(crate) has_browser_not_secure: bool,
    pub(crate) has_account_disabled: bool,
    pub(crate) has_identity_unverifiable: bool,
    pub(crate) has_security_change_blocked: bool,
    pub(crate) has_email_input: bool,
    email_box: Option<(f64, f64)>,
    pub(crate) has_pass_input: bool,
    pass_box: Option<(f64, f64)>,
    pub(crate) has_totp_input: bool,
    totp_box: Option<(f64, f64)>,
    has_recovery_input: bool,
    recovery_box: Option<(f64, f64)>,
    has_sms_input: bool,
    sms_box: Option<(f64, f64)>,
    has_totp_option: bool,
    totp_option_box: Option<(f64, f64)>,
    has_recovery_option: bool,
    recovery_option_box: Option<(f64, f64)>,
    has_try_another: bool,
    try_another_box: Option<(f64, f64)>,
    has_use_another_account: bool,
    use_another_account_box: Option<(f64, f64)>,
    has_oauth_consent: bool,
    oauth_btn_box: Option<(f64, f64)>,
    oauth_btn_text: String,
    has_unverified_app_warning: bool,
    unverified_advanced_box: Option<(f64, f64)>,
    unverified_proceed_box: Option<(f64, f64)>,
    unchecked_oauth_checkboxes: usize,
    pub(crate) has_speedbump: bool,
    pub(crate) speedbump_btn_box: Option<(f64, f64)>,
    account_tiles: Vec<AccountTile>,
}

/// 全自动登录 + 自动人机暂停 + 1.2s 扫描自动续跑总入口
pub async fn run_google_login_with_takeover<FStep, FHuman, FResumed>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    goal: LoginGoal,
    target_url: &str,
    sms_service: Option<&SmsService>,
    human_timeout: Duration,
    control: &LoginControl,
    mut on_step: FStep,
    mut on_human_required: FHuman,
    mut on_human_resumed: FResumed,
) -> Result<AutoLoginOutcome, String>
where
    FStep: FnMut(&str, &str),
    FHuman: FnMut(HumanTakeoverInfo),
    FResumed: FnMut(&str),
{
    if control.is_cancelled() {
        return Ok(AutoLoginOutcome {
            status: "cancelled".to_string(),
            step: "cancelled".to_string(),
            url: target_url.to_string(),
            message: "已取消自动登录".to_string(),
            oauth_callback_url: None,
            verified_email: None,
            steps_completed: Vec::new(),
        });
    }

    // 1) 前置核验（仅 GoogleSession）：已登录直接返回；串号立即报错
    if goal == LoginGoal::GoogleSession {
        on_step("preflight_check", "正在核验浏览器当前 Google 登录态...");
        match verify_google_session_on_cdp(cdp, &creds.email).await {
            Ok(matched_email) => {
                leave_list_accounts_page_if_needed(cdp).await;
                on_step("already_logged_in", "检测到目标账号已处于登录态");
                return Ok(AutoLoginOutcome {
                    status: "already_logged_in".to_string(),
                    step: "logged_in".to_string(),
                    url: target_url.to_string(),
                    message: format!("账号 {} 已在独立浏览器中登录", matched_email),
                    oauth_callback_url: None,
                    verified_email: Some(matched_email),
                    steps_completed: vec!["already_logged_in".to_string()],
                });
            }
            Err(err) if err.contains("BROWSER_ACCOUNT_MISMATCH:") => {
                return Err(err);
            }
            Err(_) => {
                // 未登录或会话失效，进入自动登录流程
            }
        }
    }

    // 2) 开启事件订阅并导航到目标 URL
    let mut events_rx = cdp.subscribe_events();
    let _ = cdp.send("Page.enable", json!({})).await;
    if goal == LoginGoal::OAuthAuthorize {
        let _ = cdp.send("Network.enable", json!({})).await;
    }

    // 归一 MyAccountReauth 目标 URL：若调用方传入 accounts.google.com/...?continue=...，
    // 保留原页不二次 Page.navigate（避免破坏一次性挑战 token），同时解码出真实 myaccount 目标供落地校验与根页重导航
    let effective_target_url = if goal == LoginGoal::MyAccountReauth {
        normalize_myaccount_target_url(target_url)
    } else {
        target_url.to_string()
    };

    let should_skip_initial_navigate = if goal == LoginGoal::MyAccountReauth
        && is_accounts_google_host(target_url)
    {
        let cur_url = cdp
            .eval_string("String(location.href || '')", false)
            .await
            .unwrap_or_default();
        is_accounts_google_host(&cur_url)
    } else {
        false
    };

    if !should_skip_initial_navigate {
        on_step("navigate", "正在打开 Google 登录页面...");
        cdp.send("Page.navigate", json!({ "url": target_url }))
            .await
            .map_err(|e| format!("导航至登录页失败: {}", e))?;
        sleep(Duration::from_millis(800)).await;
    } else {
        on_step("reauth_inplace", "已在 Google 身份验证页，直接继续自动二次验证...");
        sleep(Duration::from_millis(250)).await;
    }

    let mut steps_completed: Vec<String> = Vec::new();
    let mut sticky_cred_errors = StickyCredentialErrors::default();

    // 3) 外层恢复循环（最多 5 次人工接管续跑周期）
    for takeover_cycle in 0..=MAX_HUMAN_TAKEOVER_CYCLES {
        let mut outcome = cdp_google_auto_login_pass(
            cdp,
            creds,
            goal,
            &effective_target_url,
            sms_service,
            control,
            &mut events_rx,
            &mut steps_completed,
            &mut sticky_cred_errors,
            &mut on_step,
        )
        .await?;

        match outcome.status.as_str() {
            "done" => {
                if goal == LoginGoal::GoogleSession {
                    on_step("verify_session", "正在二次核验目标账号登录会话...");
                    match verify_session_with_brief_retry(cdp, &creds.email).await {
                        Ok(matched) => {
                            leave_list_accounts_page_if_needed(cdp).await;
                            push_unique_step(&mut steps_completed, "session_verified");
                            outcome.steps_completed = steps_completed;
                            outcome.message = format!("账号 {} 已完成登录并通过会话核验", matched);
                            outcome.verified_email = Some(matched);
                            return Ok(outcome);
                        }
                        Err(err) if err.contains("BROWSER_ACCOUNT_MISMATCH:") => {
                            return Err(err);
                        }
                        Err(err) => {
                            // 页面虽离开了 accounts.google.com，但会话尚未就绪，降级为人工接管确认
                            outcome.status = "manual_action_needed".to_string();
                            outcome.step = "awaiting_user".to_string();
                            outcome.message = format!("登录态核验尚未通过（{}），请检查浏览器窗口", err);
                        }
                    }
                } else {
                    outcome.steps_completed = steps_completed;
                    return Ok(outcome);
                }
            }
            "terminal_failed" | "cancelled" | "error" | "already_logged_in" => {
                outcome.steps_completed = steps_completed;
                return Ok(outcome);
            }
            "manual_action_needed" => {}
            _ => {
                outcome.steps_completed = steps_completed;
                return Ok(outcome);
            }
        }

        // 处理 manual_action_needed
        if takeover_cycle >= MAX_HUMAN_TAKEOVER_CYCLES {
            outcome.steps_completed = steps_completed;
            outcome.message = format!("{}（已达到人工接管续跑上限）", outcome.message);
            return Ok(outcome);
        }

        let takeover_info = HumanTakeoverInfo {
            reason: outcome.step.clone(),
            message: outcome.message.clone(),
            url: outcome.url.clone(),
        };
        on_human_required(takeover_info);

        match wait_for_human_takeover_and_scan(
            cdp,
            goal,
            &effective_target_url,
            &outcome.step,
            &outcome.url,
            human_timeout,
            control,
            &mut events_rx,
        )
        .await
        {
            HumanWaitOutcome::Resumed {
                reason,
                oauth_callback_url,
            } => {
                if let Some(cb_url) = oauth_callback_url {
                    if let Some(err_code) = extract_oauth_callback_error(&cb_url) {
                        return Ok(AutoLoginOutcome {
                            status: "error".to_string(),
                            step: "oauth_denied".to_string(),
                            url: cb_url,
                            message: format!("OAuth 授权被拒绝或取消（error={}）", err_code),
                            oauth_callback_url: None,
                            verified_email: None,
                            steps_completed,
                        });
                    }
                    push_unique_step(&mut steps_completed, "oauth_done");
                    on_human_resumed(&reason);
                    on_step("oauth_done", "检测到 OAuth 授权回调，登录完成");
                    return Ok(AutoLoginOutcome {
                        status: "done".to_string(),
                        step: "oauth_done".to_string(),
                        url: cb_url.clone(),
                        message: "OAuth 授权回调已完成".to_string(),
                        oauth_callback_url: Some(cb_url),
                        verified_email: None,
                        steps_completed,
                    });
                }
                if reason == "identity_unverifiable"
                    || reason == "security_change_blocked"
                    || reason == "account_disabled"
                {
                    let (status, message) = if reason == "identity_unverifiable" {
                        (
                            "terminal_failed",
                            "Google 提示「无法验证你的身份」，已自动终止当前账号，避免无效卡死",
                        )
                    } else if reason == "security_change_blocked" {
                        (
                            "terminal_failed",
                            "Google 风控提示当前暂时无法修改此安全设置，已自动终止当前账号",
                        )
                    } else {
                        (
                            if goal == LoginGoal::MyAccountReauth {
                                "terminal_failed"
                            } else {
                                "manual_action_needed"
                            },
                            "检测到账号被停用或登录被拒绝，请人工检查账号状态",
                        )
                    };
                    on_step(&reason, message);
                    return Ok(AutoLoginOutcome {
                        status: status.to_string(),
                        step: reason,
                        url: outcome.url,
                        message: message.to_string(),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed,
                    });
                }
                push_unique_step(&mut steps_completed, &format!("resumed:{}", reason));
                on_human_resumed(&reason);
                // 短暂等待页面稳定后自动进入下一轮状态机
                sleep(Duration::from_millis(400)).await;
            }
            HumanWaitOutcome::Cancelled(msg) => {
                return Ok(AutoLoginOutcome {
                    status: "cancelled".to_string(),
                    step: "cancelled".to_string(),
                    url: outcome.url,
                    message: msg,
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed,
                });
            }
            HumanWaitOutcome::Timeout => {
                return Ok(AutoLoginOutcome {
                    status: "error".to_string(),
                    step: "human_timeout".to_string(),
                    url: outcome.url,
                    message: "等待人工完成验证超时".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed,
                });
            }
            HumanWaitOutcome::BrowserClosed => {
                return Ok(AutoLoginOutcome {
                    status: "error".to_string(),
                    step: "browser_closed".to_string(),
                    url: outcome.url,
                    message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed,
                });
            }
        }
    }

    Ok(AutoLoginOutcome {
        status: "manual_action_needed".to_string(),
        step: "awaiting_user".to_string(),
        url: target_url.to_string(),
        message: "自动登录未能完成，请在浏览器窗口中人工处理".to_string(),
        oauth_callback_url: None,
        verified_email: None,
        steps_completed,
    })
}

/// 若当前停留在 `accounts.google.com/ListAccounts` 原始 JSON 页，发一条非阻塞导航回 Google 账号主页，
/// 避免留窗模式下把一坨原始 JSON 留给用户。
async fn leave_list_accounts_page_if_needed(cdp: &CdpClient) {
    let cur_url = cdp
        .eval_string("String(location.href || '')", false)
        .await
        .unwrap_or_default();
    if cur_url.to_ascii_lowercase().contains("/listaccounts") {
        let _ = cdp
            .send_with_timeout(
                "Page.navigate",
                json!({ "url": "https://myaccount.google.com/" }),
                Duration::from_secs(3),
            )
            .await;
    }
}

async fn verify_session_with_brief_retry(cdp: &CdpClient, email: &str) -> Result<String, String> {
    let backoff_ms = [800u64, 1200, 1600];
    let mut last_err = match verify_google_session_on_cdp(cdp, email).await {
        Ok(matched) => return Ok(matched),
        Err(err) if err.contains("BROWSER_ACCOUNT_MISMATCH:") => return Err(err),
        Err(err) => err,
    };
    for delay_ms in backoff_ms {
        sleep(Duration::from_millis(delay_ms)).await;
        match verify_google_session_on_cdp(cdp, email).await {
            Ok(matched) => return Ok(matched),
            Err(err) if err.contains("BROWSER_ACCOUNT_MISMATCH:") => return Err(err),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

/// 跨人工接管周期透传的已知凭据失败标记，避免用户未改页面误点「立即扫描」时反复提交同一错误凭据导致风控锁号
#[derive(Debug, Clone, Default)]
struct StickyCredentialErrors {
    email_failed: bool,
    password_failed: bool,
    totp_failed: bool,
}

/// 单轮自动登录状态机（最多 110 轮）
#[allow(clippy::too_many_arguments)]
async fn cdp_google_auto_login_pass<FStep>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    goal: LoginGoal,
    target_url: &str,
    sms_service: Option<&SmsService>,
    control: &LoginControl,
    events_rx: &mut broadcast::Receiver<CdpEvent>,
    steps_completed: &mut Vec<String>,
    sticky_cred_errors: &mut StickyCredentialErrors,
    on_step: &mut FStep,
) -> Result<AutoLoginOutcome, String>
where
    FStep: FnMut(&str, &str),
{
    let expected_oauth_cb = (goal == LoginGoal::OAuthAuthorize)
        .then(|| extract_expected_oauth_redirect(target_url))
        .flatten();
    let target_canonical = canonicalize_google_email(&creds.email);
    let has_totp_secret = creds
        .totp_secret
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    let recovery_email = extract_primary_recovery_email(creds.recovery_email.as_deref());
    let sms_url = creds
        .sms_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut email_attempts: u32 = 0;
    let mut password_attempts: u32 = 0;
    let mut totp_attempts: u32 = 0;
    let mut last_totp_code: Option<String> = None;
    let mut recovery_attempts: u32 = 0;
    let mut sms_attempted = false;
    let mut try_another_clicks: u32 = 0;
    let mut totp_option_clicks: u32 = 0;
    let mut recovery_option_clicks: u32 = 0;
    let mut account_tile_clicks: u32 = 0;
    let mut use_another_clicks: u32 = 0;
    let mut speedbump_clicks: u32 = 0;
    let mut oauth_consent_clicks: u32 = 0;
    let mut last_oauth_click_at: Option<Instant> = None;
    let mut last_oauth_url = String::new();
    let mut last_oauth_btn_text = String::new();
    let mut unverified_advanced_clicks: u32 = 0;
    let mut unverified_proceed_clicks: u32 = 0;
    let mut oauth_checkbox_attempts: u32 = 0;
    let mut oauth_renavigate_attempts: u32 = 0;
    let mut non_google_stable_hits: u32 = 0;
    let mut reauth_stable_hits: u32 = 0;
    let mut reauth_root_renavigate_attempts: u32 = 0;
    let mut eval_failures: u32 = 0;
    let mut stalled_rounds: u32 = 0;
    let mut last_url = String::new();

    for round in 0..MAX_PASS_ROUNDS {
        if control.is_cancelled() {
            return Ok(AutoLoginOutcome {
                status: "cancelled".to_string(),
                step: "cancelled".to_string(),
                url: last_url,
                message: "已取消自动登录".to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }
        if cdp.is_closed() {
            return Ok(AutoLoginOutcome {
                status: "error".to_string(),
                step: "browser_closed".to_string(),
                url: last_url,
                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 先消费挂起的 CDP 事件，第一时间捕捉 OAuth 回调重定向（含 ?code= 与 ?error=）
        if goal == LoginGoal::OAuthAuthorize {
            if let Some(cb_url) =
                drain_events_for_oauth_callback(events_rx, expected_oauth_cb.as_ref())
            {
                if let Some(err_code) = extract_oauth_callback_error(&cb_url) {
                    on_step("oauth_denied", "检测到 OAuth 授权回调返回错误");
                    return Ok(AutoLoginOutcome {
                        status: "error".to_string(),
                        step: "oauth_denied".to_string(),
                        url: cb_url,
                        message: format!("OAuth 授权被拒绝或取消（error={}）", err_code),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed: steps_completed.clone(),
                    });
                }
                push_unique_step(steps_completed, "oauth_done");
                on_step("oauth_done", "已捕获 OAuth 授权回调");
                return Ok(AutoLoginOutcome {
                    status: "done".to_string(),
                    step: "oauth_done".to_string(),
                    url: cb_url.clone(),
                    message: "OAuth 授权回调已完成".to_string(),
                    oauth_callback_url: Some(cb_url),
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
        } else {
            drain_events_discard(events_rx);
        }

        let snap = match scan_page_snapshot_cancellable(cdp, control).await {
            None => {
                return Ok(AutoLoginOutcome {
                    status: "cancelled".to_string(),
                    step: "cancelled".to_string(),
                    url: last_url,
                    message: "已取消自动登录".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            Some(Ok(s)) => {
                eval_failures = 0;
                s
            }
            Some(Err(err)) => {
                eval_failures += 1;
                if cdp.is_closed() {
                    return Ok(AutoLoginOutcome {
                        status: "error".to_string(),
                        step: "browser_closed".to_string(),
                        url: last_url,
                        message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed: steps_completed.clone(),
                    });
                }
                if eval_failures >= 8 {
                    return Ok(AutoLoginOutcome {
                        status: "error".to_string(),
                        step: "eval_error".to_string(),
                        url: last_url,
                        message: format!("读取页面状态持续失败: {}", err),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed: steps_completed.clone(),
                    });
                }
                sleep(Duration::from_millis(500)).await;
                continue;
            }
        };

        last_url = snap.url.clone();

        // 1) OAuth 回调直达检查（同时捕获 ?code= 与 ?error=）
        if goal == LoginGoal::OAuthAuthorize
            && is_oauth_callback_url(&snap.url, expected_oauth_cb.as_ref())
        {
            if let Some(err_code) = extract_oauth_callback_error(&snap.url) {
                on_step("oauth_denied", "OAuth 授权回调返回错误");
                return Ok(AutoLoginOutcome {
                    status: "error".to_string(),
                    step: "oauth_denied".to_string(),
                    url: snap.url,
                    message: format!("OAuth 授权被拒绝或取消（error={}）", err_code),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            push_unique_step(steps_completed, "oauth_done");
            on_step("oauth_done", "已抵达 OAuth 授权回调地址");
            return Ok(AutoLoginOutcome {
                status: "done".to_string(),
                step: "oauth_done".to_string(),
                url: snap.url.clone(),
                message: "OAuth 授权回调已完成".to_string(),
                oauth_callback_url: Some(snap.url),
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 2) 页面水合 / 忙碌等待
        if (round < 8 && snap.ready_state != "complete") || snap.page_busy {
            sleep(Duration::from_millis(550)).await;
            continue;
        }

        // 3) 认证红线检查：浏览器不安全提示 -> 立即停手交人工
        if snap.has_browser_not_secure {
            on_step(
                "browser_not_secure",
                "检测到 Google「浏览器或应用可能不安全」提示，已立即停止自动输入并交由人工处理",
            );
            return Ok(AutoLoginOutcome {
                status: "manual_action_needed".to_string(),
                step: "browser_not_secure".to_string(),
                url: snap.url,
                message: "Google 提示「此浏览器或应用可能不安全」，已停止自动输入，请在浏览器中人工处理".to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 3.5) A 类死胡同终态检查：无法验证身份 / 安全修改受风控锁死 -> 立刻秒结，绝不卡死人工等待
        if snap.has_identity_unverifiable {
            on_step(
                "identity_unverifiable",
                "检测到 Google「无法验证你的身份」死胡同提示，已自动终止当前账号",
            );
            return Ok(AutoLoginOutcome {
                status: "terminal_failed".to_string(),
                step: "identity_unverifiable".to_string(),
                url: snap.url,
                message: "Google 提示「无法验证你的身份」，已自动终止当前账号，避免无效卡死"
                    .to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        if snap.has_security_change_blocked {
            on_step(
                "security_change_blocked",
                "检测到 Google 风控阻止修改安全设置，已自动终止当前账号",
            );
            return Ok(AutoLoginOutcome {
                status: "terminal_failed".to_string(),
                step: "security_change_blocked".to_string(),
                url: snap.url,
                message: "Google 风控提示当前暂时无法修改此安全设置，已自动终止当前账号"
                    .to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 4) 账号停用 / 拒绝检查
        if snap.has_account_disabled {
            on_step("account_disabled", "检测到账号可能被停用或受限");
            let status = if goal == LoginGoal::MyAccountReauth {
                "terminal_failed"
            } else {
                "manual_action_needed"
            };
            return Ok(AutoLoginOutcome {
                status: status.to_string(),
                step: "account_disabled".to_string(),
                url: snap.url,
                message: "检测到账号被停用或登录被拒绝，请人工检查账号状态".to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 5) 图形验证码 / reCAPTCHA -> 暂停交人工
        if snap.has_captcha {
            on_step("captcha", "检测到验证码，等待人工完成后自动继续");
            return Ok(AutoLoginOutcome {
                status: "manual_action_needed".to_string(),
                step: "captcha".to_string(),
                url: snap.url,
                message: "遇到图形验证码 / reCAPTCHA，请在浏览器中完成验证，通过后将自动继续".to_string(),
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        // 6) GoogleSession / MyAccountReauth 终态检查
        if goal == LoginGoal::GoogleSession {
            if is_post_login_landing_url(&snap.url) && !snap.has_speedbump && !snap.page_busy {
                non_google_stable_hits += 1;
                if non_google_stable_hits >= 2 {
                    push_unique_step(steps_completed, "logged_in");
                    on_step("logged_in", "已离开登录页并进入 Google 账号页面");
                    return Ok(AutoLoginOutcome {
                        status: "done".to_string(),
                        step: "logged_in".to_string(),
                        url: snap.url,
                        message: "已完成 Google 登录".to_string(),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed: steps_completed.clone(),
                    });
                }
                sleep(Duration::from_millis(600)).await;
                continue;
            } else {
                non_google_stable_hits = 0;
            }
        } else if goal == LoginGoal::MyAccountReauth {
            if is_myaccount_target_landing_url(&snap.url, target_url) {
                if !snap.has_speedbump && !snap.page_busy && snap.ready_state == "complete" {
                    reauth_stable_hits += 1;
                    // 携带 rapt= 说明刚通过 Reauth（2 轮 × 700ms 稳态即可）；
                    // 不带 rapt= 时可能是 Boq/Wiz 骨架屏刚完成、后端鉴权 XHR 仍在飞（1.5~2.5s 后才客户端 JS 跳往 accounts.google.com），
                    // 需要更长稳态窗口（4 轮 × 700ms ≈ 2.8s）确认未发生延迟跳转
                    let required_hits = if url_has_rapt_param(&snap.url) { 2 } else { 4 };
                    if reauth_stable_hits >= required_hits {
                        push_unique_step(steps_completed, "reauth_done");
                        on_step("reauth_done", "已完成二次验证并稳定落地 myaccount 目标页");
                        return Ok(AutoLoginOutcome {
                            status: "done".to_string(),
                            step: "reauth_done".to_string(),
                            url: snap.url,
                            message: "已完成 myaccount 二次验证".to_string(),
                            oauth_callback_url: None,
                            verified_email: None,
                            steps_completed: steps_completed.clone(),
                        });
                    }
                    sleep(Duration::from_millis(700)).await;
                    continue;
                } else {
                    reauth_stable_hits = 0;
                }
            } else {
                reauth_stable_hits = 0;
                if is_myaccount_root_landing_url(&snap.url)
                    && !is_myaccount_target_landing_url(&snap.url, target_url)
                    && reauth_root_renavigate_attempts == 0
                    && !snap.page_busy
                    && snap.ready_state == "complete"
                {
                    reauth_root_renavigate_attempts += 1;
                    stalled_rounds = 0;
                    on_step(
                        "reauth_renavigate_target",
                        "检测到 Reauth 后落到 myaccount 根页，重新导航回目标安全子页...",
                    );
                    let _ = cdp
                        .send_with_timeout(
                            "Page.navigate",
                            json!({ "url": target_url }),
                            Duration::from_secs(10),
                        )
                        .await;
                    sleep(Duration::from_millis(1200)).await;
                    continue;
                }
            }
        } else if goal == LoginGoal::OAuthAuthorize {
            // 若 OAuth 登录中途被插页/重定向带偏至 myaccount 等普通已登录业务域（非 accounts / OAuth 域），
            // 主动受控重导航回原始 OAuth 授权地址（最多 2 次），彻底杜绝与人工接管形成 5 轮乒乓循环
            if is_post_login_landing_url(&snap.url)
                && !snap.has_speedbump
                && !snap.page_busy
                && snap.ready_state == "complete"
                && oauth_renavigate_attempts < 2
            {
                oauth_renavigate_attempts += 1;
                stalled_rounds = 0;
                on_step(
                    "oauth_renavigate_authorize",
                    "登录已生效但页面偏离 OAuth 授权流，正在重新导航回授权页面...",
                );
                let _ = cdp
                    .send_with_timeout(
                        "Page.navigate",
                        json!({ "url": target_url }),
                        Duration::from_secs(10),
                    )
                    .await;
                if let Some(cb_url) = wait_with_oauth_events(
                    events_rx,
                    expected_oauth_cb.as_ref(),
                    control,
                    cdp,
                    Duration::from_millis(1200),
                )
                .await
                {
                    return handle_captured_oauth_callback(cb_url, steps_completed, on_step);
                }
                continue;
            }
        }

        // 7) Step 4: OAuth 授权页处理（仅 OAuthAuthorize）
        if goal == LoginGoal::OAuthAuthorize && is_oauth_page_url(&snap.url) {
            // 7a) 未验证应用警告页自动展开 Advanced -> 点击 Go to ... (unsafe)
            if snap.has_unverified_app_warning {
                if let Some((px, py)) = snap.unverified_proceed_box {
                    if unverified_proceed_clicks < 2 {
                        on_step("oauth_unverified_proceed", "在未验证应用提示页点击继续前往应用...");
                        let _ = cdp.click_point(px, py).await;
                        unverified_proceed_clicks += 1;
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "oauth_unverified_proceed");
                        sleep(Duration::from_millis(1200)).await;
                        continue;
                    }
                } else if let Some((ax, ay)) = snap.unverified_advanced_box {
                    if unverified_advanced_clicks < 2 {
                        on_step("oauth_unverified_advanced", "在未验证应用提示页展开「高级」选项...");
                        let _ = cdp.click_point(ax, ay).await;
                        unverified_advanced_clicks += 1;
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "oauth_unverified_advanced");
                        sleep(Duration::from_millis(900)).await;
                        continue;
                    }
                }
            }

            // 7b) 若为账号选择页，精准点击匹配 email 的磁贴（超视口时先滚入视口再取坐标）
            if !snap.account_tiles.is_empty() && !snap.has_oauth_consent {
                if let Some(tile) = snap
                    .account_tiles
                    .iter()
                    .find(|t| canonicalize_google_email(&t.email) == target_canonical)
                {
                    if account_tile_clicks < 3 {
                        on_step("oauth_select_account", "在 OAuth 页面选择目标 Google 账号...");
                        let (tx, ty) = resolve_account_tile_click_point(cdp, tile).await;
                        let _ = cdp.click_point(tx, ty).await;
                        account_tile_clicks += 1;
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "oauth_select_account");
                        sleep(Duration::from_millis(1400)).await;
                        continue;
                    }
                } else if snap.has_use_another_account && use_another_clicks < 2 {
                    if let Some((ux, uy)) = snap.use_another_account_box {
                        on_step("oauth_use_another", "当前列表无目标账号，点击使用其他账号...");
                        let _ = cdp.click_point(ux, uy).await;
                        use_another_clicks += 1;
                        stalled_rounds = 0;
                        sleep(Duration::from_millis(1200)).await;
                        continue;
                    }
                }
            }

            // 7c) Granular Consent 权限复选框：在点击同意前先勾选未选中的 OAuth 权限项
            if snap.unchecked_oauth_checkboxes > 0 && oauth_checkbox_attempts < 3 {
                if let Ok(checked_count) = check_oauth_consent_checkboxes(cdp).await {
                    if checked_count > 0 {
                        on_step("oauth_check_scopes", "正在勾选 OAuth 授权范围复选框...");
                        oauth_checkbox_attempts += 1;
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "oauth_check_scopes");
                        sleep(Duration::from_millis(600)).await;
                        continue;
                    }
                }
            }

            // 7d) 若出现继续/允许/登录按钮，滚动稳态后点击（最多 5 次；URL/按钮文本变化时冷却降至 800ms）
            if snap.has_oauth_consent {
                if let Some(last_at) = last_oauth_click_at {
                    let page_or_btn_changed = snap.url != last_oauth_url
                        || (!snap.oauth_btn_text.is_empty()
                            && snap.oauth_btn_text != last_oauth_btn_text);
                    let required_cooldown = if page_or_btn_changed {
                        OAUTH_CLICK_COOLDOWN_CHANGED
                    } else {
                        OAUTH_CLICK_COOLDOWN
                    };
                    if last_at.elapsed() < required_cooldown {
                        sleep(Duration::from_millis(350)).await;
                        continue;
                    }
                }
                if oauth_consent_clicks < 5 {
                    on_step("oauth_consent", "正在点击 OAuth 授权同意按钮...");
                    let pt = match cdp.scroll_and_wait_stable_box(OAUTH_CONSENT_BTN_JS).await {
                        Some(p) => Some(p),
                        None => snap.oauth_btn_box,
                    };
                    if let Some((bx, by)) = pt {
                        let _ = cdp.click_point(bx, by).await;
                        oauth_consent_clicks += 1;
                        last_oauth_click_at = Some(Instant::now());
                        last_oauth_url = snap.url.clone();
                        last_oauth_btn_text = snap.oauth_btn_text.clone();
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "oauth_consent");
                        if let Some(cb_url) = wait_with_oauth_events(
                            events_rx,
                            expected_oauth_cb.as_ref(),
                            control,
                            cdp,
                            Duration::from_millis(1000),
                        )
                        .await
                        {
                            return handle_captured_oauth_callback(cb_url, steps_completed, on_step);
                        }
                        continue;
                    }
                } else {
                    return Ok(AutoLoginOutcome {
                        status: "manual_action_needed".to_string(),
                        step: "oauth_manual".to_string(),
                        url: snap.url,
                        message: "已多次点击 OAuth 同意按钮但页面未完成跳转，请人工确认授权".to_string(),
                        oauth_callback_url: None,
                        verified_email: None,
                        steps_completed: steps_completed.clone(),
                    });
                }
            }
        }

        // 8) Step 3.5: 跳过插页 / Speedbump / Passkey / Precollection / Selfie
        let skip_speedbump_on_reauth_target = goal == LoginGoal::MyAccountReauth
            && is_myaccount_target_landing_url(&snap.url, target_url);
        if snap.has_speedbump && !skip_speedbump_on_reauth_target && speedbump_clicks < 4 {
            if let Some((sx, sy)) = snap.speedbump_btn_box {
                on_step("skip_interstitial", "正在跳过登录插页提示...");
                let _ = cdp.click_point(sx, sy).await;
                speedbump_clicks += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "skip_interstitial");
                sleep(Duration::from_millis(1200)).await;
                continue;
            }
        }

        // 8.5) MyAccountReauth 严格域名隔离：
        // 仅允许在 accounts.google.com 域内执行邮箱/密码/TOTP/辅助邮箱/SMS 等登录动作，
        // 防止在 myaccount.google.com 改密码页误把旧密码填入「新密码」输入框！
        if goal == LoginGoal::MyAccountReauth && !is_accounts_google_host(&snap.url) {
            stalled_rounds += 1;
            if stalled_rounds >= 10 {
                let (step, message) = classify_manual_stall(&snap, goal);
                on_step(step, &message);
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: step.to_string(),
                    url: snap.url,
                    message,
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            sleep(Duration::from_millis(700)).await;
            continue;
        }

        // 9) 通用账号选择磁贴（[data-email] 精确匹配 canonicalize_google_email）
        if !snap.account_tiles.is_empty()
            && !snap.has_email_input
            && !snap.has_pass_input
            && !snap.has_totp_input
            && !snap.has_recovery_input
            && !snap.has_sms_input
        {
            if let Some(tile) = snap
                .account_tiles
                .iter()
                .find(|t| canonicalize_google_email(&t.email) == target_canonical)
            {
                if account_tile_clicks < 3 {
                    on_step("select_account", "正在选择目标账号磁贴...");
                    let (tx, ty) = resolve_account_tile_click_point(cdp, tile).await;
                    let _ = cdp.click_point(tx, ty).await;
                    account_tile_clicks += 1;
                    stalled_rounds = 0;
                    push_unique_step(steps_completed, "select_account");
                    sleep(Duration::from_millis(1300)).await;
                    continue;
                }
            } else if snap.has_use_another_account && use_another_clicks < 2 {
                if let Some((ux, uy)) = snap.use_another_account_box {
                    on_step("use_another_account", "选择「使用其他账号」...");
                    let _ = cdp.click_point(ux, uy).await;
                    use_another_clicks += 1;
                    stalled_rounds = 0;
                    sleep(Duration::from_millis(1200)).await;
                    continue;
                }
            }
        }

        // 10) Step 1: 邮箱输入
        if snap.has_email_input {
            if (email_attempts > 0 || sticky_cred_errors.email_failed)
                && looks_like_email_error(&snap.inline_error)
            {
                sticky_cred_errors.email_failed = true;
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "email_error".to_string(),
                    url: snap.url,
                    message: format!("邮箱校验失败：{}", snap.inline_error),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            if sticky_cred_errors.email_failed {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "email_error".to_string(),
                    url: snap.url,
                    message: "当前仍停留在邮箱错误步骤，请在浏览器中手动修正并推进后再点击继续"
                        .to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            if email_attempts >= 3 {
                sticky_cred_errors.email_failed = true;
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "email_error".to_string(),
                    url: snap.url,
                    message: "邮箱步骤多次提交未推进，请人工检查".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            let (fx, fy) = snap.email_box.unwrap_or((400.0, 300.0));
            on_step("email_input", "正在填写 Google 邮箱...");
            let typed = type_and_submit_step(
                cdp,
                EMAIL_INPUT_SELECTOR_JS,
                EMAIL_NEXT_BTN_JS,
                creds.email.trim(),
                fx,
                fy,
            )
            .await?;
            if typed {
                email_attempts += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "email_submitted");
                sleep(Duration::from_millis(1500)).await;
                continue;
            }
        }

        // 11) Step 3: TOTP 验证码输入（在密码检查之前执行，避免 /challenge/totp 误匹配）
        if snap.has_totp_input {
            let Some(secret) = creds
                .totp_secret
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "totp_missing".to_string(),
                    url: snap.url,
                    message: "需要输入 2FA 动态验证码，但当前账号未配置 2FA 密钥，请人工输入".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            };

            if totp_attempts >= 2 || sticky_cred_errors.totp_failed {
                sticky_cred_errors.totp_failed = true;
                let detail = if snap.inline_error.is_empty() {
                    "2FA 验证码跨窗口重试仍未通过，请人工输入".to_string()
                } else {
                    format!("2FA 验证码校验失败：{}", snap.inline_error)
                };
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "totp_error".to_string(),
                    url: snap.url,
                    message: detail,
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }

            // 账号级 + 密钥级防重放守卫：若同 30s 周期已提交过 2FA 或临近翻窗，先可取消等待进入下一周期；
            // 只要经历过等待，强制返回外层主循环重新扫描最新快照与控件坐标，绝不复用旧 snap，也绝不绕过守卫强行发码
            let mut need_outer_continue = false;
            let mut totp_and_step: Option<(totp::TotpResult, u64)> = None;
            for _ in 0..3 {
                match totp::totp_wait_secs_for_account(&creds.email, Some(secret), 5) {
                    Ok(Some((wait_secs, reason))) => {
                        on_step(
                            "totp_wait_window",
                            &format!("{}（约 {} 秒）...", reason, wait_secs),
                        );
                        let _ = sleep_cancellable(cdp, control, Duration::from_secs(wait_secs)).await;
                        need_outer_continue = true;
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => {
                        return Ok(AutoLoginOutcome {
                            status: "manual_action_needed".to_string(),
                            step: "totp_error".to_string(),
                            url: snap.url,
                            message: format!("生成 2FA 验证码失败（{}），请人工输入", err),
                            oauth_callback_url: None,
                            verified_email: None,
                            steps_completed: steps_completed.clone(),
                        });
                    }
                }

                let (candidate_totp, candidate_step) =
                    match totp::generate_totp_for_current_step(secret) {
                        Ok(pair) => pair,
                        Err(err) => {
                            return Ok(AutoLoginOutcome {
                                status: "manual_action_needed".to_string(),
                                step: "totp_error".to_string(),
                                url: snap.url,
                                message: format!("生成 2FA 验证码失败（{}），请人工输入", err),
                                oauth_callback_url: None,
                                verified_email: None,
                                steps_completed: steps_completed.clone(),
                            });
                        }
                    };

                // 双重兜底：跨窗重试时避免重复提交与上次完全相同的验证码
                if last_totp_code.as_deref() == Some(candidate_totp.code.as_str()) {
                    let wait_secs = (candidate_totp.remaining as u64).saturating_add(1).min(31);
                    on_step(
                        "totp_wait_window",
                        &format!("当前 2FA 验证码已尝试过，等待下一 30 秒周期（约 {} 秒）...", wait_secs),
                    );
                    let _ = sleep_cancellable(cdp, control, Duration::from_secs(wait_secs)).await;
                    need_outer_continue = true;
                    break;
                }

                totp_and_step = Some((candidate_totp, candidate_step));
                break;
            }
            if need_outer_continue {
                continue;
            }
            let Some((totp, used_step)) = totp_and_step else {
                continue;
            };

            let (fx, fy) = snap.totp_box.unwrap_or((400.0, 320.0));
            on_step("totp_input", "正在填写 2FA 动态验证码...");
            let typed = type_and_submit_step(
                cdp,
                TOTP_INPUT_SELECTOR_JS,
                TOTP_NEXT_BTN_JS,
                &totp.code,
                fx,
                fy,
            )
            .await?;
            if typed {
                totp::mark_totp_step_used(&creds.email, Some(secret), used_step);
                last_totp_code = Some(totp.code);
                totp_attempts += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "totp_submitted");
                sleep(Duration::from_millis(1600)).await;
                continue;
            }
        }

        // 12) Step 2: 密码输入（在 /challenge/totp 或 totp_box 存在时已屏蔽）
        if snap.has_pass_input && !snap.url.contains("/challenge/totp") && !snap.has_totp_input {
            if creds.password.trim().is_empty() {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "password_missing".to_string(),
                    url: snap.url,
                    message: "当前账号未保存密码，请在浏览器中人工输入密码".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            if (password_attempts > 0 || sticky_cred_errors.password_failed)
                && looks_like_password_error(&snap.inline_error)
            {
                sticky_cred_errors.password_failed = true;
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "password_error".to_string(),
                    url: snap.url,
                    message: format!("密码验证失败：{}", snap.inline_error),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            if sticky_cred_errors.password_failed {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "password_error".to_string(),
                    url: snap.url,
                    message: "当前仍停留在密码错误步骤，请在浏览器中手动输入正确密码后再点击继续"
                        .to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            if password_attempts >= 2 {
                sticky_cred_errors.password_failed = true;
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "password_error".to_string(),
                    url: snap.url,
                    message: "密码多次提交后未推进，请人工核对密码".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            let (fx, fy) = snap.pass_box.unwrap_or((400.0, 320.0));
            on_step("password_input", "正在填写账号密码...");
            let typed = type_and_submit_step(
                cdp,
                PASS_INPUT_SELECTOR_JS,
                PASS_NEXT_BTN_JS,
                &creds.password,
                fx,
                fy,
            )
            .await?;
            if typed {
                password_attempts += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "password_submitted");
                sleep(Duration::from_millis(1600)).await;
                continue;
            }
        }

        // 13) Step 2.5: /challenge/selection 优先选择 Authenticator（[data-challengetype="6"]）
        if snap.url.contains("/challenge/selection") {
            if has_totp_secret && snap.has_totp_option && totp_option_clicks < 3 {
                if let Some((ox, oy)) = snap.totp_option_box {
                    on_step("select_totp_challenge", "正在选择 Google Authenticator 验证方式...");
                    let _ = cdp.click_point(ox, oy).await;
                    totp_option_clicks += 1;
                    stalled_rounds = 0;
                    push_unique_step(steps_completed, "select_totp_challenge");
                    sleep(Duration::from_millis(1400)).await;
                    continue;
                }
            }
            if recovery_email.is_some() && snap.has_recovery_option && recovery_option_clicks < 2 {
                if let Some((rx, ry)) = snap.recovery_option_box {
                    on_step("select_recovery_challenge", "正在选择辅助邮箱确认方式...");
                    let _ = cdp.click_point(rx, ry).await;
                    recovery_option_clicks += 1;
                    stalled_rounds = 0;
                    push_unique_step(steps_completed, "select_recovery_challenge");
                    sleep(Duration::from_millis(1400)).await;
                    continue;
                }
            }
        }

        // 14) Step 2.6: 辅助邮箱确认（/challenge/kpe 等）
        if snap.has_recovery_input {
            let Some(rec_email) = recovery_email.as_deref() else {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "recovery_verify".to_string(),
                    url: snap.url,
                    message: "Google 要求确认辅助邮箱，但该账号未配置辅助邮箱，请人工处理".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            };
            if recovery_attempts >= 2 || (recovery_attempts > 0 && !snap.inline_error.is_empty()) {
                let msg = if snap.inline_error.is_empty() {
                    "辅助邮箱多次提交未通过，请人工处理".to_string()
                } else {
                    format!("辅助邮箱确认失败：{}", snap.inline_error)
                };
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "recovery_verify".to_string(),
                    url: snap.url,
                    message: msg,
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
            let (fx, fy) = snap.recovery_box.unwrap_or((400.0, 320.0));
            on_step("recovery_email_input", "正在自动填写辅助邮箱...");
            let typed = type_and_submit_step(
                cdp,
                RECOVERY_INPUT_SELECTOR_JS,
                GENERIC_NEXT_BTN_JS,
                rec_email,
                fx,
                fy,
            )
            .await?;
            if typed {
                recovery_attempts += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "recovery_email_submitted");
                sleep(Duration::from_millis(1600)).await;
                continue;
            }
        }

        // 15) Step 2.7: 手机接码自动填写（/challenge/ipp 验证码输入步，最多自动填 1 次）
        let in_sms_auto_eligible = snap.url.contains("/challenge/ipp")
            && snap.has_sms_input
            && sms_service.is_some()
            && sms_url.is_some();

        if snap.url.contains("/challenge/ipp") && snap.has_sms_input {
            if sms_attempted {
                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "phone_verify".to_string(),
                    url: snap.url,
                    message: "已尝试自动填入手机短信验证码但未通过，请在浏览器中人工完成手机验证".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }

            if let (Some(svc), Some(url_str)) = (sms_service, sms_url.as_deref()) {
                sms_attempted = true;
                on_step("sms_fetch", "检测到手机短信验证页，正在从接码地址轮询验证码...");
                let mut fetched_code: Option<String> = None;

                for attempt in 0..SMS_POLL_ATTEMPTS {
                    if control.is_cancelled() || cdp.is_closed() {
                        break;
                    }
                    let res = svc.fetch(url_str).await;
                    if res.status == "success" {
                        if let Some(code) = res
                            .code
                            .as_deref()
                            .map(str::trim)
                            .filter(|c| !c.is_empty())
                        {
                            fetched_code = Some(code.to_string());
                            break;
                        }
                    } else if res.status == "invalid_link" || res.status == "no_config" {
                        break;
                    }
                    if attempt + 1 < SMS_POLL_ATTEMPTS
                        && !sleep_cancellable(cdp, control, SMS_POLL_INTERVAL).await
                    {
                        break;
                    }
                }

                if let Some(code) = fetched_code {
                    let (fx, fy) = snap.sms_box.unwrap_or((400.0, 320.0));
                    on_step("sms_code_input", "已获取短信验证码，正在自动填入...");
                    let typed = type_and_submit_step(
                        cdp,
                        SMS_PIN_INPUT_SELECTOR_JS,
                        GENERIC_NEXT_BTN_JS,
                        &code,
                        fx,
                        fy,
                    )
                    .await?;
                    if typed {
                        stalled_rounds = 0;
                        push_unique_step(steps_completed, "sms_code_submitted");
                        sleep(Duration::from_millis(1600)).await;
                        continue;
                    }
                }

                return Ok(AutoLoginOutcome {
                    status: "manual_action_needed".to_string(),
                    step: "phone_verify".to_string(),
                    url: snap.url,
                    message: "接码地址暂未获取到有效短信验证码，请在浏览器中人工完成手机验证".to_string(),
                    oauth_callback_url: None,
                    verified_email: None,
                    steps_completed: steps_completed.clone(),
                });
            }
        }

        // 16) Step 2.4: Non-TOTP 挑战页点击 "Try another way" 切到 Authenticator 或辅助邮箱
        let has_recovery_email = recovery_email.is_some();
        if snap.url.contains("/challenge/")
            && !snap.url.contains("/challenge/totp")
            && !snap.url.contains("/challenge/selection")
            && (has_totp_secret || has_recovery_email)
            && !in_sms_auto_eligible
            && snap.has_try_another
            && try_another_clicks < 3
        {
            if let Some((tx, ty)) = snap.try_another_box {
                on_step("try_another_way", "当前为非 TOTP 验证方式，尝试切换其他验证方式...");
                let _ = cdp.click_point(tx, ty).await;
                try_another_clicks += 1;
                stalled_rounds = 0;
                push_unique_step(steps_completed, "try_another_way");
                sleep(Duration::from_millis(1400)).await;
                continue;
            }
        }

        // 17) 停滞判定：若当前停在需要人工处理的挑战页或无法自动推进的页面，交给人工接管
        stalled_rounds += 1;
        let is_challenge_page = snap.url.contains("/challenge/");
        let is_selection_without_auto_option = snap.url.contains("/challenge/selection")
            && !snap.has_totp_option
            && !snap.has_recovery_option;
        let stall_threshold = if is_selection_without_auto_option {
            2
        } else if is_challenge_page {
            3
        } else {
            10
        };

        if stalled_rounds >= stall_threshold {
            let (step, message) = classify_manual_stall(&snap, goal);
            on_step(step, &message);
            return Ok(AutoLoginOutcome {
                status: "manual_action_needed".to_string(),
                step: step.to_string(),
                url: snap.url,
                message,
                oauth_callback_url: None,
                verified_email: None,
                steps_completed: steps_completed.clone(),
            });
        }

        if goal == LoginGoal::OAuthAuthorize {
            if let Some(cb_url) = wait_with_oauth_events(
                events_rx,
                expected_oauth_cb.as_ref(),
                control,
                cdp,
                Duration::from_millis(800),
            )
            .await
            {
                return handle_captured_oauth_callback(cb_url, steps_completed, on_step);
            }
        } else {
            sleep(Duration::from_millis(800)).await;
        }
    }

    Ok(AutoLoginOutcome {
        status: "manual_action_needed".to_string(),
        step: "awaiting_user".to_string(),
        url: last_url,
        message: "自动登录轮次已达上限，请在浏览器中继续人工处理".to_string(),
        oauth_callback_url: None,
        verified_email: None,
        steps_completed: steps_completed.clone(),
    })
}

/// 人工接管暂停时的初始页面控件签名（用于同路径人工纠错恢复判定）
#[derive(Debug, Clone, PartialEq, Eq)]
struct InputSignature {
    has_email: bool,
    has_pass: bool,
    has_totp: bool,
    has_recovery: bool,
    has_sms: bool,
    has_oauth_consent: bool,
    had_inline_error: bool,
}

impl InputSignature {
    fn from_snapshot(snap: &PageSnapshot) -> Self {
        Self {
            has_email: snap.has_email_input,
            has_pass: snap.has_pass_input,
            has_totp: snap.has_totp_input,
            has_recovery: snap.has_recovery_input,
            has_sms: snap.has_sms_input,
            has_oauth_consent: snap.has_oauth_consent,
            had_inline_error: !snap.inline_error.trim().is_empty(),
        }
    }
}

/// 人工接管只读扫描等待循环：
/// - 绝不调用 `Page.bringToFront`，绝不向页面注入输入/点击
/// - 1.2s 节拍只读轻扫描 + `manual_scan_notify` 立即唤醒 + `cdp_events` 实时监听 OAuth 回调
#[allow(clippy::too_many_arguments)]
async fn wait_for_human_takeover_and_scan(
    cdp: &CdpClient,
    goal: LoginGoal,
    target_url: &str,
    pause_reason: &str,
    pause_url: &str,
    human_timeout: Duration,
    control: &LoginControl,
    events_rx: &mut broadcast::Receiver<CdpEvent>,
) -> HumanWaitOutcome {
    let expected_oauth_cb = (goal == LoginGoal::OAuthAuthorize)
        .then(|| extract_expected_oauth_redirect(target_url))
        .flatten();
    let deadline: Option<Instant> = if human_timeout.is_zero() {
        None
    } else {
        Some(Instant::now() + human_timeout)
    };
    let pause_path = url_path_key(pause_url);
    let initial_sig: Option<InputSignature> = match scan_page_snapshot_cancellable(cdp, control).await {
        Some(Ok(s)) => Some(InputSignature::from_snapshot(&s)),
        _ => None,
    };
    let mut next_scan_at = Instant::now() + HUMAN_SCAN_INTERVAL;

    loop {
        if control.is_cancelled() {
            return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
        }
        if cdp.is_closed() {
            return HumanWaitOutcome::BrowserClosed;
        }
        let now = Instant::now();
        if let Some(dl) = deadline {
            if now >= dl {
                return HumanWaitOutcome::Timeout;
            }
        }

        let wake_target = match deadline {
            Some(dl) => next_scan_at.min(dl),
            None => next_scan_at,
        };
        let wait_slice = wake_target.saturating_duration_since(now);
        let mut manual_triggered = false;

        if !wait_slice.is_zero() {
            tokio::select! {
                _ = control.manual_scan_notify.notified() => {
                    manual_triggered = true;
                }
                ev_res = events_rx.recv() => {
                    match ev_res {
                        Ok(ev) => {
                            if goal == LoginGoal::OAuthAuthorize {
                                if let Some(cb) = extract_oauth_callback_from_event(&ev, expected_oauth_cb.as_ref()) {
                                    return HumanWaitOutcome::Resumed {
                                        reason: "oauth_callback_event".to_string(),
                                        oauth_callback_url: Some(cb),
                                    };
                                }
                            }
                            // 非终态事件继续等待原定 next_scan_at，不重置定时扫描节拍
                            continue;
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            // 缓冲溢出不影响后续只读扫描，仍沿用原定 next_scan_at
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return HumanWaitOutcome::BrowserClosed;
                        }
                    }
                }
                _ = sleep(wait_slice) => {}
            }
        }

        if control.is_cancelled() {
            return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
        }
        if cdp.is_closed() {
            return HumanWaitOutcome::BrowserClosed;
        }

        // 清空积压事件并顺带检查是否已有 OAuth 回调
        if goal == LoginGoal::OAuthAuthorize {
            if let Some(cb) = drain_events_for_oauth_callback(events_rx, expected_oauth_cb.as_ref()) {
                return HumanWaitOutcome::Resumed {
                    reason: "oauth_callback_event".to_string(),
                    oauth_callback_url: Some(cb),
                };
            }
        } else {
            drain_events_discard(events_rx);
        }

        // 仅在到期扫描或用户手动唤醒时推进下一轮定时扫描时间点
        next_scan_at = Instant::now() + HUMAN_SCAN_INTERVAL;

        let snap = match scan_page_snapshot_cancellable(cdp, control).await {
            None => {
                return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
            }
            Some(Ok(s)) => s,
            Some(Err(_)) => {
                if cdp.is_closed() {
                    return HumanWaitOutcome::BrowserClosed;
                }
                continue;
            }
        };

        // 强信号终态：OAuth 回调地址已到达
        if goal == LoginGoal::OAuthAuthorize
            && is_oauth_callback_url(&snap.url, expected_oauth_cb.as_ref())
        {
            return HumanWaitOutcome::Resumed {
                reason: "oauth_callback_url".to_string(),
                oauth_callback_url: Some(snap.url),
            };
        }

        // 强信号死胡同：人工操作过程中跳入无法验证身份、风控锁死或账号停用，立即唤醒外层优雅终止
        if snap.has_identity_unverifiable {
            return HumanWaitOutcome::Resumed {
                reason: "identity_unverifiable".to_string(),
                oauth_callback_url: None,
            };
        }
        if snap.has_security_change_blocked {
            return HumanWaitOutcome::Resumed {
                reason: "security_change_blocked".to_string(),
                oauth_callback_url: None,
            };
        }
        if snap.has_account_disabled && pause_reason != "account_disabled" {
            return HumanWaitOutcome::Resumed {
                reason: "account_disabled".to_string(),
                oauth_callback_url: None,
            };
        }

        // 用户主动点「立即扫描继续」：只要当前无 CAPTCHA 就放回状态机重扫一次
        if manual_triggered {
            if !snap.has_captcha {
                return HumanWaitOutcome::Resumed {
                    reason: "manual_scan_requested".to_string(),
                    oauth_callback_url: None,
                };
            }
            continue;
        }

        let Some(candidate_reason) = evaluate_resume_candidate(
            &snap,
            goal,
            target_url,
            pause_reason,
            &pause_path,
            initial_sig.as_ref(),
        ) else {
            continue;
        };

        // 防抖：等待 700ms 后二次只读确认状态一致（等待期间实时监听取消/手动扫描通知与 OAuth 事件）
        let confirm_end = Instant::now() + HUMAN_RESUME_DEBOUNCE;
        let mut debounce_manual_triggered = false;
        while Instant::now() < confirm_end {
            if control.is_cancelled() {
                return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
            }
            if cdp.is_closed() {
                return HumanWaitOutcome::BrowserClosed;
            }
            let rem = confirm_end.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            tokio::select! {
                _ = control.manual_scan_notify.notified() => {
                    if control.is_cancelled() {
                        return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
                    }
                    debounce_manual_triggered = true;
                    break;
                }
                ev_res = events_rx.recv() => {
                    match ev_res {
                        Ok(ev) => {
                            if goal == LoginGoal::OAuthAuthorize {
                                if let Some(cb) = extract_oauth_callback_from_event(&ev, expected_oauth_cb.as_ref()) {
                                    return HumanWaitOutcome::Resumed {
                                        reason: "oauth_callback_event".to_string(),
                                        oauth_callback_url: Some(cb),
                                    };
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => {
                            return HumanWaitOutcome::BrowserClosed;
                        }
                    }
                }
                _ = sleep(rem) => {}
            }
        }

        if control.is_cancelled() {
            return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
        }

        let snap2 = match scan_page_snapshot_cancellable(cdp, control).await {
            None => {
                return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
            }
            Some(Ok(s)) => s,
            Some(Err(_)) => {
                if cdp.is_closed() {
                    return HumanWaitOutcome::BrowserClosed;
                }
                continue;
            }
        };

        if goal == LoginGoal::OAuthAuthorize
            && is_oauth_callback_url(&snap2.url, expected_oauth_cb.as_ref())
        {
            return HumanWaitOutcome::Resumed {
                reason: "oauth_callback_url".to_string(),
                oauth_callback_url: Some(snap2.url),
            };
        }

        if snap2.has_identity_unverifiable {
            return HumanWaitOutcome::Resumed {
                reason: "identity_unverifiable".to_string(),
                oauth_callback_url: None,
            };
        }
        if snap2.has_security_change_blocked {
            return HumanWaitOutcome::Resumed {
                reason: "security_change_blocked".to_string(),
                oauth_callback_url: None,
            };
        }
        if snap2.has_account_disabled && pause_reason != "account_disabled" {
            return HumanWaitOutcome::Resumed {
                reason: "account_disabled".to_string(),
                oauth_callback_url: None,
            };
        }

        if debounce_manual_triggered && !snap2.has_captcha {
            return HumanWaitOutcome::Resumed {
                reason: "manual_scan_requested".to_string(),
                oauth_callback_url: None,
            };
        }

        if let Some(confirmed_reason) = evaluate_resume_candidate(
            &snap2,
            goal,
            target_url,
            pause_reason,
            &pause_path,
            initial_sig.as_ref(),
        ) {
            if !snap2.has_captcha && !snap2.has_browser_not_secure {
                let _ = candidate_reason;
                return HumanWaitOutcome::Resumed {
                    reason: confirmed_reason.to_string(),
                    oauth_callback_url: None,
                };
            }
        }
        next_scan_at = Instant::now() + HUMAN_SCAN_INTERVAL;
    }
}

/// 供 `security_rotate_*.rs` 等业务模块复用的通用 1.2s 只读扫描人工接管等待循环：
/// - 响应 `control.cancel` 与 `control.manual_scan_notify`
/// - 检测 `cdp.is_closed()` 与 A 类死胡同风控（`has_identity_unverifiable` / `has_security_change_blocked`）
/// - 当 `is_resolved(&snap)` 返回 `Some(reason)` 时立即恢复执行
#[allow(dead_code)]
pub(crate) async fn wait_for_custom_human_action<FCheck>(
    cdp: &CdpClient,
    control: &LoginControl,
    timeout: Duration,
    mut is_resolved: FCheck,
) -> HumanWaitOutcome
where
    FCheck: FnMut(&PageSnapshot) -> Option<String>,
{
    let deadline: Option<Instant> = if timeout.is_zero() {
        None
    } else {
        Some(Instant::now() + timeout)
    };
    let mut next_scan_at = Instant::now() + HUMAN_SCAN_INTERVAL;

    loop {
        if control.is_cancelled() {
            return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
        }
        if cdp.is_closed() {
            return HumanWaitOutcome::BrowserClosed;
        }
        let now = Instant::now();
        if let Some(dl) = deadline {
            if now >= dl {
                return HumanWaitOutcome::Timeout;
            }
        }

        let wake_target = match deadline {
            Some(dl) => next_scan_at.min(dl),
            None => next_scan_at,
        };
        let wait_slice = wake_target.saturating_duration_since(now);
        let mut manual_triggered = false;

        if !wait_slice.is_zero() {
            tokio::select! {
                _ = control.manual_scan_notify.notified() => {
                    manual_triggered = true;
                }
                _ = sleep(wait_slice) => {}
            }
        }

        if control.is_cancelled() {
            return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
        }
        if cdp.is_closed() {
            return HumanWaitOutcome::BrowserClosed;
        }

        next_scan_at = Instant::now() + HUMAN_SCAN_INTERVAL;

        let snap = match scan_page_snapshot_cancellable(cdp, control).await {
            None => {
                return HumanWaitOutcome::Cancelled("用户取消了人工接管等待".to_string());
            }
            Some(Ok(s)) => s,
            Some(Err(_)) => {
                if cdp.is_closed() {
                    return HumanWaitOutcome::BrowserClosed;
                }
                continue;
            }
        };

        if snap.has_identity_unverifiable
            || snap.has_security_change_blocked
            || snap.has_account_disabled
        {
            return HumanWaitOutcome::Resumed {
                reason: "terminal_risk".to_string(),
                oauth_callback_url: None,
            };
        }

        if let Some(reason) = is_resolved(&snap) {
            return HumanWaitOutcome::Resumed {
                reason,
                oauth_callback_url: None,
            };
        }

        if manual_triggered && !snap.has_captcha {
            return HumanWaitOutcome::Resumed {
                reason: "manual_scan_requested".to_string(),
                oauth_callback_url: None,
            };
        }
    }
}

/// 评估只读页面快照是否已满足“自动恢复”条件
fn evaluate_resume_candidate(
    snap: &PageSnapshot,
    goal: LoginGoal,
    target_url: &str,
    pause_reason: &str,
    pause_path: &str,
    initial_sig: Option<&InputSignature>,
) -> Option<&'static str> {
    if snap.url.is_empty()
        || snap.url.starts_with("about:")
        || snap.url.starts_with("chrome-error:")
        || snap.url.starts_with("data:")
        || snap.url.starts_with("blob:")
    {
        return None;
    }

    let current_path = url_path_key(&snap.url);
    let path_changed = !pause_path.is_empty() && current_path != pause_path;

    // 1) CAPTCHA 人工通过
    if pause_reason == "captcha" {
        if !snap.has_captcha
            && !snap.has_browser_not_secure
            && (path_changed
                || snap.has_pass_input
                || snap.has_totp_input
                || (snap.has_totp_option || snap.has_recovery_option)
                || snap.has_try_another
                || snap.has_speedbump
                || snap.has_oauth_consent
                || is_post_login_landing_url(&snap.url))
        {
            return Some("captcha_cleared");
        }
        return None;
    }

    // 2) 离开 accounts.google.com 登录流并到达受信任的 Google 业务域
    if goal == LoginGoal::MyAccountReauth {
        if is_myaccount_target_landing_url(&snap.url, target_url) {
            return Some("reauth_landed");
        }
    } else if goal == LoginGoal::GoogleSession {
        if is_post_login_landing_url(&snap.url) {
            return Some("left_accounts_login");
        }
    } else if goal == LoginGoal::OAuthAuthorize {
        // OAuthAuthorize 仅在刚从非 post-login 页面离开（例如人工在登录挑战后被带到 myaccount）时才唤醒一次，
        // 避免本来就停在 myaccount 触发停滞暂停后又立即唤醒造成 5 轮乒乓循环
        if is_post_login_landing_url(&snap.url) && path_changed {
            return Some("navigated_after_login");
        }
    }

    // 3) OAuth 目标进入授权同意页
    if goal == LoginGoal::OAuthAuthorize
        && is_oauth_page_url(&snap.url)
        && (snap.has_oauth_consent || !snap.account_tiles.is_empty())
        && (path_changed || pause_reason != "oauth_manual")
        && !snap.has_captcha
        && !snap.has_browser_not_secure
    {
        return Some("reached_oauth_consent");
    }

    // 4) 路径已推进，或同路径下人工纠错后核心控件切换到了新的可操作步骤
    if !snap.has_captcha && !snap.has_browser_not_secure && snap.inline_error.trim().is_empty() {
        let has_actionable = snap.has_pass_input
            || snap.has_totp_input
            || snap.has_recovery_input
            || snap.has_sms_input
            || (snap.has_totp_option || snap.has_recovery_option)
            || snap.has_oauth_consent
            || snap.has_speedbump
            || (snap.has_email_input && pause_reason != "email_error");

        if path_changed && has_actionable {
            return Some("page_advanced_to_next_step");
        }

        if !path_changed && has_actionable {
            let cur_sig = InputSignature::from_snapshot(snap);
            let same_path_advanced = match pause_reason {
                "password_error" => {
                    !snap.has_pass_input
                        && (snap.has_totp_input
                            || (snap.has_totp_option || snap.has_recovery_option)
                            || snap.has_recovery_input
                            || snap.has_sms_input
                            || snap.has_oauth_consent
                            || snap.has_speedbump)
                }
                "email_error" => {
                    !snap.has_email_input
                        && (snap.has_pass_input
                            || snap.has_totp_input
                            || (snap.has_totp_option || snap.has_recovery_option)
                            || snap.has_oauth_consent
                            || snap.has_speedbump)
                }
                "totp_error" => {
                    !snap.has_totp_input
                        && (snap.has_recovery_input
                            || snap.has_recovery_option
                            || snap.has_sms_input
                            || snap.has_oauth_consent
                            || snap.has_speedbump)
                }
                "recovery_verify" => {
                    !snap.has_recovery_input
                        && (snap.has_pass_input
                            || snap.has_totp_input
                            || (snap.has_totp_option || snap.has_recovery_option)
                            || snap.has_sms_input
                            || snap.has_oauth_consent
                            || snap.has_speedbump)
                }
                "phone_verify" => {
                    !snap.has_sms_input
                        && (snap.has_pass_input
                            || snap.has_totp_input
                            || (snap.has_totp_option || snap.has_recovery_option)
                            || snap.has_recovery_input
                            || snap.has_oauth_consent
                            || snap.has_speedbump)
                }
                "oauth_manual" => {
                    !snap.has_oauth_consent
                        && (snap.has_pass_input
                            || snap.has_totp_input
                            || (snap.has_totp_option || snap.has_recovery_option)
                            || snap.has_speedbump)
                }
                _ => false,
            };

            let control_kind_switched = initial_sig.is_some_and(|init| {
                let kind_changed = init.has_email != cur_sig.has_email
                    || init.has_pass != cur_sig.has_pass
                    || init.has_totp != cur_sig.has_totp
                    || init.has_recovery != cur_sig.has_recovery
                    || init.has_sms != cur_sig.has_sms
                    || init.has_oauth_consent != cur_sig.has_oauth_consent;
                let left_initial_control = (init.has_email && !cur_sig.has_email)
                    || (init.has_pass && !cur_sig.has_pass)
                    || (init.has_totp && !cur_sig.has_totp)
                    || (init.has_recovery && !cur_sig.has_recovery)
                    || (init.has_sms && !cur_sig.has_sms)
                    || (init.has_oauth_consent && !cur_sig.has_oauth_consent);
                kind_changed && left_initial_control
            });

            if same_path_advanced || control_kind_switched {
                return Some("page_advanced_to_next_step");
            }
        }
    }

    None
}

/// 填充输入框并提交（优先走 `type_into_visible_box`；仅在返回 `Ok(false)` 时降级重试，
/// 遇到 CDP `Err`（如点击瞬间触发页面导航或连接中断）时不再盲目重写提交，避免错页输入或重复提交）
async fn type_and_submit_step(
    cdp: &CdpClient,
    input_selector_js: &str,
    next_btn_js: &str,
    value: &str,
    fallback_x: f64,
    fallback_y: f64,
) -> Result<bool, String> {
    match cdp
        .type_into_visible_box(input_selector_js, next_btn_js, value, fallback_x, fallback_y)
        .await
    {
        Ok(true) => return Ok(true),
        Ok(false) => {}
        Err(err) => {
            if cdp.is_closed() {
                return Err(err);
            }
            // 若是点击提交瞬间页面发生导航导致 CDP 报错，不盲目二次填写，交给下一轮扫描核验新状态
            log::debug!("type_into_visible_box 返回错误（可能页面已导航），跳过盲目重试: {}", err);
            return Ok(false);
        }
    }

    let filled = cdp
        .fill_input_without_submit(input_selector_js, value, fallback_x, fallback_y)
        .await
        .unwrap_or(false);
    if !filled {
        return Ok(false);
    }

    let clicked = cdp
        .click_live_next_btn(next_btn_js, input_selector_js, true)
        .await
        .unwrap_or(false);
    Ok(clicked)
}

/// 若账号磁贴超出当前视口，先滚动至视口中央并获取最新点击坐标
async fn resolve_account_tile_click_point(cdp: &CdpClient, tile: &AccountTile) -> (f64, f64) {
    if !tile.out_of_viewport {
        return (tile.x, tile.y);
    }
    let email_json = serde_json::to_string(&tile.email).unwrap_or_else(|_| "\"\"".to_string());
    let selector_js = format!(
        r#"(() => {{
            const target = ({email_json}).trim().toLowerCase();
            for (const el of document.querySelectorAll('[data-email], [data-identifier]')) {{
                const em = (el.getAttribute('data-email') || el.getAttribute('data-identifier') || '').trim().toLowerCase();
                if (em === target) return el;
            }}
            return null;
        }})()"#
    );
    cdp.scroll_and_wait_stable_box(&selector_js)
        .await
        .unwrap_or((tile.x, tile.y))
}

/// 勾选 OAuth 授权页中未选中的可见权限复选框（排除“记住”类无关勾选项）
async fn check_oauth_consent_checkboxes(cdp: &CdpClient) -> Result<usize, String> {
    const SCRIPT: &str = r##"(() => {
  const ignoreWords = ['remember', 'stay signed in', 'keep me signed in', '记住', '保持登录', '記住', '保持登入'];
  let clicked = 0;
  for (const el of document.querySelectorAll('input[type="checkbox"]:not(:checked)')) {
    if (el.disabled || el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 2 || r.height < 2) continue;
    const labelEl = el.closest('label') || el.parentElement;
    const labelText = (labelEl ? (labelEl.innerText || labelEl.textContent || '') : '').trim().toLowerCase();
    if (ignoreWords.some((w) => labelText.includes(w))) continue;
    try {
      el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    } catch (_) {}
    el.click();
    clicked += 1;
  }
  return clicked;
})()"##;
    let val = cdp.eval_json(SCRIPT).await?;
    Ok(val.as_u64().unwrap_or(0) as usize)
}

/// 只读扫描当前页面结构化状态（不修改 DOM、不抢焦点、不触发点击）
#[allow(dead_code)]
pub(crate) async fn scan_page_snapshot(cdp: &CdpClient) -> Result<PageSnapshot, String> {
    let script = format!(
        r##"(() => {{
  {helpers}
  const url = String(window.location.href || '');
  const lowerUrl = url.toLowerCase();
  const readyState = String(document.readyState || '');
  const pageTitle = String(document.title || '').trim().slice(0, 160);
  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = bodyText.toLowerCase();

  // 红线检测：浏览器或应用可能不安全（含繁简中英文及 /signin/rejected 风控提示）
  const hasCouldnt = bodyLower.includes("couldn't sign you in")
    || bodyLower.includes("couldn\u2019t sign you in")
    || bodyLower.includes("无法让您登录")
    || bodyLower.includes("无法登录")
    || bodyLower.includes("無法讓您登入")
    || bodyLower.includes("無法登入");
  const hasNotSecurePhrase = bodyLower.includes("browser or app may not be secure")
    || bodyLower.includes("isn't secure")
    || bodyLower.includes("isn\u2019t secure")
    || bodyLower.includes("not secure")
    || bodyLower.includes("此浏览器或应用可能不安全")
    || bodyLower.includes("该浏览器或应用可能不安全")
    || bodyLower.includes("浏览器或应用可能不安全")
    || bodyLower.includes("該瀏覽器或應用程式可能不安全")
    || bodyLower.includes("這個瀏覽器或應用程式可能不安全")
    || bodyLower.includes("此瀏覽器或應用程式可能不安全")
    || bodyLower.includes("不安全")
    || bodyLower.includes("try using a different browser")
    || bodyLower.includes("请尝试使用其他浏览器")
    || bodyLower.includes("請嘗試使用其他瀏覽器");
  const hasBrowserNotSecure = (hasCouldnt && hasNotSecurePhrase)
    || bodyLower.includes("this browser or app may not be secure")
    || bodyLower.includes("browser or app may not be secure")
    || bodyLower.includes("此浏览器或应用可能不安全")
    || bodyLower.includes("该浏览器或应用可能不安全")
    || bodyLower.includes("浏览器或应用可能不安全")
    || bodyLower.includes("該瀏覽器或應用程式可能不安全")
    || bodyLower.includes("這個瀏覽器或應用程式可能不安全")
    || bodyLower.includes("此瀏覽器或應用程式可能不安全")
    || (lowerUrl.includes('/signin/rejected') && (bodyLower.includes('not secure') || bodyLower.includes('不安全')));

  // 账号停用/被拒检测（安全拦截优先，不把纯 /signin/rejected 误当永久禁用账号）
  const hasAccountDisabled = !hasBrowserNotSecure && (
    lowerUrl.includes('/disabled/')
    || bodyLower.includes('account has been disabled')
    || bodyLower.includes('your google account was disabled')
    || bodyLower.includes('账号已被停用')
    || bodyLower.includes('账户已被停用')
    || bodyLower.includes('帳戶已被停用')
    || bodyLower.includes('帳號已被停用')
  );

  // 行内错误提取
  const errParts = [];
  const errSelectors = ['[aria-live="assertive"]', '[jsname="B34EJ"]', '.o6cuMc', '.OyEIQ', '.Ekjuhf', '[role="alert"]'];
  for (const sel of errSelectors) {{
    let nodes = [];
    try {{ nodes = Array.from(document.querySelectorAll(sel)); }} catch (_) {{ continue; }}
    for (const el of nodes) {{
      if (!isShown(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
      if (t && t.length <= 240 && !errParts.includes(t)) {{
        errParts.push(t);
      }}
    }}
  }}
  const inlineError = errParts.join(' | ').slice(0, 300);

  const hasCaptcha = hasRealCaptcha();
  const pageBusy = isPageBusy();

  // TOTP 检测（优先）
  const isTotpUrl = lowerUrl.includes('/challenge/totp');
  const isSmsUrl = lowerUrl.includes('/challenge/ipp')
    || lowerUrl.includes('/challenge/sms')
    || lowerUrl.includes('/challenge/idv');
  const isRecoveryUrl = lowerUrl.includes('/challenge/kpe');

  let totpBox = firstVis(['input#totpPin', 'input[name="totpPin"]'], '');
  if (!totpBox && isTotpUrl) {{
    totpBox = firstVis(['input[autocomplete="one-time-code"]', 'input[type="tel"]', 'input[type="text"]'], '');
  }}

  // 辅助邮箱确认输入框
  let recoveryBox = firstVis(['input[name="knowledgePreregisteredEmailResponse"]', 'input#knowledge-preregistered-email-response'], '');
  if (!recoveryBox && isRecoveryUrl) {{
    recoveryBox = firstVis(['input[type="email"]', 'input[type="text"]'], '');
  }}

  // 短信验证码输入框
  let smsBox = firstVis(['input#idvPin', 'input[name="idvPin"]'], '');
  if (!smsBox && isSmsUrl) {{
    smsBox = firstVis(['input[name="Pin"]', 'input[autocomplete="one-time-code"]', 'input[type="tel"]'], '');
  }}

  // 邮箱输入框（排除辅助邮箱确认页）
  const emailBox = (!isRecoveryUrl && !recoveryBox)
    ? firstVis(['input#identifierId', 'input[name="identifier"]', 'input[type="email"]'], '')
    : null;

  // 密码输入框（在 /challenge/totp 或 totpBox 存在时屏蔽，且 excludeName='hidden' 反诱饵）
  const passBox = (!isTotpUrl && !totpBox)
    ? firstVis(['input[name="Passwd"]', 'input[type="password"]', 'input[name="password"]'], 'hidden')
    : null;

  // 挑战方式选择：Authenticator ([data-challengetype="6"]) 与 辅助邮箱 ([data-challengetype="12"])
  let totpOption = firstVis(['[data-challengetype="6"]'], '');
  if (!totpOption && lowerUrl.includes('/challenge/selection')) {{
    for (const el of document.querySelectorAll('[data-challengetype], li, [role="link"], button')) {{
      if (!isShown(el)) continue;
      const t = (el.innerText || el.textContent || '').toLowerCase();
      if (
        t.includes('authenticator')
        || t.includes('身份验证器')
        || t.includes('验证器应用')
        || t.includes('驗證器應用程式')
        || t.includes('身分驗證器')
        || t.includes('驗證器應用')
      ) {{
        const r = el.getBoundingClientRect();
        totpOption = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
        break;
      }}
    }}
  }}

  let recoveryOption = firstVis(['[data-challengetype="12"]'], '');
  if (!recoveryOption && lowerUrl.includes('/challenge/selection')) {{
    for (const el of document.querySelectorAll('[data-challengetype], li, [role="link"], button')) {{
      if (!isShown(el)) continue;
      const t = (el.innerText || el.textContent || '').toLowerCase();
      if (
        t.includes('confirm your recovery email')
        || t.includes('确认您的辅助邮箱')
        || t.includes('确认你的辅助邮箱')
        || t.includes('確認您的備援電子郵件')
        || t.includes('確認您的備援信箱')
        || t.includes('確認你的備援電子郵件')
      ) {{
        const r = el.getBoundingClientRect();
        recoveryOption = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
        break;
      }}
    }}
  }}

  // "Try another way" 按钮
  let tryAnother = null;
  for (const el of document.querySelectorAll('button, [role="button"], a')) {{
    if (!isShown(el)) continue;
    const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').toLowerCase();
    if (
      t === 'try another way'
      || t.includes('try another way')
      || t.includes('尝试其他方式')
      || t.includes('换一种方式')
      || t.includes('改用其他方式')
      || t.includes('嘗試其他方式')
      || t.includes('換一種方式')
    ) {{
      const r = el.getBoundingClientRect();
      tryAnother = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
      break;
    }}
  }}

  // "Use another account" 按钮
  let useAnotherAccount = null;
  for (const el of document.querySelectorAll('li, [role="link"], button, [role="button"], div[tabindex="0"]')) {{
    if (!isShown(el)) continue;
    const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').toLowerCase();
    if (t === 'use another account' || t === '使用其他账号' || t === '使用其他帐户' || t === '使用其他帳戶' || t === '使用其他帳號') {{
      const r = el.getBoundingClientRect();
      useAnotherAccount = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
      break;
    }}
  }}

  // 账号选择磁贴 [data-email]（不受 vh + 800 截断，长账号列表完整收集并标记是否超视口）
  const isTileVisible = (el) => {{
    if (!el || el.disabled) return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]'))) return false;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 2 && r.height >= 2;
  }};
  const vh = window.innerHeight || 1080;
  const accountTiles = [];
  const seenEmails = new Set();
  for (const el of document.querySelectorAll('[data-email], [data-identifier]')) {{
    if (!isTileVisible(el)) continue;
    const em = (el.getAttribute('data-email') || el.getAttribute('data-identifier') || '').trim();
    if (!em || !em.includes('@')) continue;
    const key = em.toLowerCase();
    if (seenEmails.has(key)) continue;
    seenEmails.add(key);
    const r = el.getBoundingClientRect();
    const cx = Math.round(r.left + r.width / 2);
    const cy = Math.round(r.top + r.height / 2);
    accountTiles.push({{
      email: em,
      x: cx,
      y: cy,
      outOfViewport: cy < 0 || cy > vh
    }});
  }}

  // OAuth 同意/继续按钮、未验证应用警告页与 Granular Consent 复选框
  let oauthBtn = null;
  let oauthBtnText = '';
  let hasUnverifiedAppWarning = false;
  let unverifiedAdvancedBox = null;
  let unverifiedProceedBox = null;
  let uncheckedOauthCheckboxes = 0;

  if (lowerUrl.includes('/signin/oauth') || lowerUrl.includes('/o/oauth2/')) {{
    hasUnverifiedAppWarning = bodyLower.includes("google hasn't verified this app")
      || bodyLower.includes("google hasn\u2019t verified this app")
      || bodyLower.includes("此应用未经 google 验证")
      || bodyLower.includes("這個應用程式未經 google 驗證");

    if (hasUnverifiedAppWarning) {{
      for (const el of document.querySelectorAll('a, button, [role="button"], [role="link"]')) {{
        if (!isShown(el)) continue;
        const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').toLowerCase();
        const r = el.getBoundingClientRect();
        if (!unverifiedAdvancedBox && (t === 'advanced' || t === '高级' || t === '進階')) {{
          unverifiedAdvancedBox = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
        }}
        if (!unverifiedProceedBox && (
          (t.includes('go to ') && t.includes('unsafe'))
          || (t.includes('转至') && t.includes('不安全'))
          || (t.includes('前往') && t.includes('不安全'))
        )) {{
          unverifiedProceedBox = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
        }}
      }}
    }}

    const ignoreCheckboxWords = ['remember', 'stay signed in', 'keep me signed in', '记住', '保持登录', '記住', '保持登入'];
    for (const cb of document.querySelectorAll('input[type="checkbox"]:not(:checked)')) {{
      if (cb.disabled || cb.getAttribute('aria-hidden') === 'true' || cb.closest('[aria-hidden="true"]')) continue;
      const st = getComputedStyle(cb);
      if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
      const r = cb.getBoundingClientRect();
      if (r.width < 2 || r.height < 2) continue;
      const labelEl = cb.closest('label') || cb.parentElement;
      const labelText = (labelEl ? (labelEl.innerText || labelEl.textContent || '') : '').trim().toLowerCase();
      if (ignoreCheckboxWords.some((w) => labelText.includes(w))) continue;
      uncheckedOauthCheckboxes += 1;
    }}

    const pref = document.querySelector('#submit_approve_access button, #submit_approve_access');
    if (pref && isShown(pref) && pref.getAttribute('aria-disabled') !== 'true') {{
      const r = pref.getBoundingClientRect();
      oauthBtn = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
      oauthBtnText = (pref.innerText || pref.textContent || pref.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
    }} else {{
      const exact = new Set([
        'continue', 'allow', 'sign in', 'yes, continue', "yes, i'm in",
        'confirm', 'grant', 'authorize',
        '继续', '继续使用', '允许', '登录', '同意', '确认', '确定', '授权',
        '繼續', '允許', '登入', '確認'
      ]);
      const matched = [];
      for (const el of document.querySelectorAll('button, [role="button"], input[type="submit"]')) {{
        if (!isShown(el) || el.getAttribute('aria-disabled') === 'true') continue;
        const t = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
        if (exact.has(t)) {{
          const r = el.getBoundingClientRect();
          matched.push({{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2), text: t }});
        }}
      }}
      if (matched.length > 0) {{
        const picked = matched[matched.length - 1];
        oauthBtn = {{ x: picked.x, y: picked.y }};
        oauthBtnText = picked.text;
      }}
    }}
  }}

  // 插页 / Speedbump / Passkey / Precollection / Selfie 跳过按钮
  let speedbumpBtn = null;
  const pageHost = (() => {{
    try {{
      return new URL(url).hostname.toLowerCase();
    }} catch (_) {{
      return '';
    }}
  }})();
  const isMyaccountHost = pageHost === 'myaccount.google.com' || pageHost.endsWith('.myaccount.google.com');
  const isAccountsOrGdsHost = pageHost === 'accounts.google.com'
    || pageHost.endsWith('.accounts.google.com')
    || pageHost === 'gds.google.com'
    || pageHost.endsWith('.gds.google.com');
  const isInterstitialUrl = lowerUrl.includes('/interstitials/')
    || lowerUrl.includes('/interstitial')
    || lowerUrl.includes('/speedbump/')
    || lowerUrl.includes('/speedbump/passkey')
    || lowerUrl.includes('/interstitials/passkey')
    || lowerUrl.includes('/recovery/options')
    || lowerUrl.includes('/security-checkup')
    || lowerUrl.includes('/precollection')
    || lowerUrl.includes('/verification/selfie')
    || lowerUrl.includes('/gds/')
    || lowerUrl.includes('gds.google.com')
    || lowerUrl.includes('/signin/chrome/sync');
  const hasBroadProtectPhrase = (isAccountsOrGdsHost || isInterstitialUrl) && !tryAnother && (
    bodyLower.includes('keep your account protected')
    || bodyLower.includes('protect your account')
    || bodyLower.includes('保护您的账号')
    || bodyLower.includes('保护你的账号')
    || bodyLower.includes('保护您的账户')
    || bodyLower.includes('保护你的账户')
  );
  const hasInterstitialPromptText = bodyLower.includes('simplify your sign-in')
    || bodyLower.includes('create a passkey')
    || hasBroadProtectPhrase
    || bodyLower.includes('用通行密钥更快登录')
    || bodyLower.includes('使用通行密钥更快登录')
    || bodyLower.includes('確認您的備援資訊')
    || bodyLower.includes('确认您的恢复信息')
    || bodyLower.includes('确认你的恢复信息');
  const allowSpeedbumpScan = isMyaccountHost
    ? isInterstitialUrl
    : (isInterstitialUrl
      || (hasInterstitialPromptText
        && !emailBox
        && !passBox
        && !totpBox
        && !recoveryBox
        && !smsBox
        && !oauthBtn));
  if (allowSpeedbumpScan) {{
    const skipSet = new Set([
      'not now', 'skip', 'no thanks', 'remind me later', 'dismiss', 'got it',
      '暂不', '以后再说', '跳过', '暂时不用', '不用了', '稍后再说', '知道了',
      '暫不', '以後再說', '略過', '不用了，謝謝'
    ]);
    for (const el of document.querySelectorAll('button, [role="button"], a')) {{
      if (!isShown(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').toLowerCase();
      if (skipSet.has(t)) {{
        const r = el.getBoundingClientRect();
        speedbumpBtn = {{ x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) }};
        break;
      }}
    }}
  }}

  // A 类死胡同终态检测 1：无法验证身份 / 限流锁死 / 手机号不可用且无其他验证方式
  // （绝不误杀仍可输入凭据或可 Try another way 的正常挑战页）
  const hasAnyChallengeAction = hasCaptcha
    || !!passBox
    || !!totpBox
    || !!recoveryBox
    || !!smsBox
    || !!tryAnother
    || !!totpOption
    || !!recoveryOption;
  // 检测 /signin/rejected 等页面上是否仍有明确可点击的“重试/下一步/再次尝试”控件
  let hasRetryAction = false;
  if (lowerUrl.includes('/signin/rejected')) {{
    for (const el of document.querySelectorAll('button, [role="button"], a')) {{
      if (!isShown(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ').toLowerCase();
      if (t === 'try again' || t === 'next' || t === '重试' || t === '再试一次' || t === '下一步' || t === '重試' || t === '再試一次') {{
        hasRetryAction = true;
        break;
      }}
    }}
  }}
  const isStrictIdentityDeadEndUrl = !hasBrowserNotSecure && (
    lowerUrl.includes('/challenge/oof')
    || lowerUrl.includes('/signin/v2/deniedsigninrejected')
  );
  const hasIdentityDeadEndPhrase = bodyLower.includes("couldn't verify it's you")
    || bodyLower.includes("couldn\u2019t verify it\u2019s you")
    || bodyLower.includes("couldn't verify it\u2019s you")
    || bodyLower.includes("couldn\u2019t verify it's you")
    || bodyLower.includes("couldn't verify your identity")
    || bodyLower.includes("couldn\u2019t verify your identity")
    || bodyLower.includes("google couldn't verify this account belongs to you")
    || bodyLower.includes("google couldn\u2019t verify this account belongs to you")
    || bodyLower.includes("google couldn't verify that this account belongs to you")
    || bodyLower.includes("google couldn\u2019t verify that this account belongs to you")
    || bodyLower.includes("google couldn't verify it's you")
    || bodyLower.includes("google couldn\u2019t verify it\u2019s you")
    || bodyLower.includes("you didn't provide enough info")
    || bodyLower.includes("you didn\u2019t provide enough info")
    || bodyLower.includes("we couldn't verify it's you")
    || bodyLower.includes("we couldn\u2019t verify it\u2019s you")
    || bodyLower.includes("can't verify it's you")
    || bodyLower.includes("can\u2019t verify it\u2019s you")
    || bodyLower.includes("unable to verify your identity")
    || bodyLower.includes("you can't recover your account at this time")
    || bodyLower.includes("you can\u2019t recover your account at this time")
    || bodyLower.includes("there are no other ways to verify")
    || bodyLower.includes("too many failed attempts")
    || (bodyLower.includes("too many attempts") && bodyLower.includes("try again in a few hours"))
    || bodyLower.includes("unavailable because of too many failed attempts")
    || bodyLower.includes("try again in a few hours")
    || bodyLower.includes("this phone number cannot be used for verification")
    || bodyLower.includes("this phone number cannot be used")
    || bodyLower.includes("this phone number has already been used too many times")
    || ((bodyLower.includes("verify it's you") || bodyLower.includes("verify it\u2019s you"))
      && bodyLower.includes('try again later'))
    || bodyLower.includes('无法验证你的身份')
    || bodyLower.includes('无法验证您的身份')
    || bodyLower.includes('google 无法验证此账号归您所有')
    || bodyLower.includes('google 无法验证此账户归您所有')
    || bodyLower.includes('无法确认此账号归你所有')
    || bodyLower.includes('您提供的信息不足')
    || bodyLower.includes('你提供的信息不足')
    || bodyLower.includes('失败尝试次数过多')
    || bodyLower.includes('尝试次数过多')
    || bodyLower.includes('請過幾小時再試')
    || bodyLower.includes('请几小时后重试')
    || bodyLower.includes('此电话号码无法用于验证')
    || bodyLower.includes('此電話號碼無法用於驗證')
    || bodyLower.includes('此号码已使用太多次')
    || bodyLower.includes('此號碼已使用太多次')
    || bodyLower.includes('目前无法向此号码发送验证码')
    || bodyLower.includes('没有其他验证方式')
    || bodyLower.includes('沒有其他驗證方式')
    || bodyLower.includes('無法驗證您的身分')
    || bodyLower.includes('無法驗證你的身分')
    || bodyLower.includes('無法驗證您的身份')
    || bodyLower.includes('無法驗證你的身份')
    || bodyLower.includes('google 無法驗證這個帳戶屬於您')
    || bodyLower.includes('google 無法驗證這個帳號屬於您')
    || bodyLower.includes('您提供的資訊不足')
    || bodyLower.includes('嘗試失敗次數過多')
    || bodyLower.includes('嘗試次數過多');
  const isRejectedDeadEnd = !hasBrowserNotSecure
    && lowerUrl.includes('/signin/rejected')
    && !hasAnyChallengeAction
    && (hasIdentityDeadEndPhrase || !hasRetryAction);
  const hasIdentityUnverifiable = !hasBrowserNotSecure && (
    isStrictIdentityDeadEndUrl
    || isRejectedDeadEnd
    || (hasIdentityDeadEndPhrase && !hasAnyChallengeAction)
  );

  // A 类死胡同终态检测 2：Google 敏感修改 7 天保护 / 风控锁死
  const isGoogleSecurityDomain = lowerUrl.includes('myaccount.google.com')
    || lowerUrl.includes('accounts.google.com');
  const hasAnySecurityInput = !!passBox || !!totpBox || !!recoveryBox || !!smsBox;
  const hasSecurityChangeBlockedPhrase = bodyLower.includes("for your security, you can't change")
    || bodyLower.includes("for your security, you can\u2019t change")
    || bodyLower.includes("you can't change this setting right now")
    || bodyLower.includes("you can\u2019t change this setting right now")
    || bodyLower.includes("you can't change your password right now")
    || bodyLower.includes("you can\u2019t change your password right now")
    || (bodyLower.includes('unusual activity')
      && (bodyLower.includes('try again later')
        || bodyLower.includes('wait a few days')
        || bodyLower.includes('7 days')
        || bodyLower.includes("can't change")
        || bodyLower.includes("can\u2019t change")))
    || bodyLower.includes('由于存在异常活动')
    || bodyLower.includes('出于安全考虑，您目前无法更改')
    || bodyLower.includes('出于安全原因，您目前无法更改')
    || bodyLower.includes('你目前无法更改')
    || bodyLower.includes('目前无法更改您的密码')
    || bodyLower.includes('目前無法變更您的密碼')
    || bodyLower.includes('您目前无法更改密码')
    || bodyLower.includes('你目前无法更改密码')
    || bodyLower.includes('目前无法更改此设置')
    || bodyLower.includes('无法更改此设置')
    || bodyLower.includes('基於安全考量，您目前無法變更')
    || bodyLower.includes('目前無法變更這項設定')
    || bodyLower.includes('無法變更這項設定')
    || bodyLower.includes('为了保障您的账号安全，您目前无法更改')
    || bodyLower.includes('过几天再试')
    || bodyLower.includes('過幾天再試')
    || bodyLower.includes('使用这台设备的时间还不够长')
    || bodyLower.includes('使用這部裝置的時間還不夠長')
    || bodyLower.includes("haven't used this device long enough")
    || bodyLower.includes("haven\u2019t used this device long enough");
  const hasSecurityChangeBlocked = !hasBrowserNotSecure
    && isGoogleSecurityDomain
    && !hasAnySecurityInput
    && hasSecurityChangeBlockedPhrase;

  const boxOf = (b) => b ? [b.x, b.y] : null;

  return {{
    url,
    readyState,
    pageBusy,
    pageTitle,
    inlineError,
    hasCaptcha,
    hasBrowserNotSecure,
    hasAccountDisabled,
    hasIdentityUnverifiable,
    hasSecurityChangeBlocked,
    hasEmailInput: !!emailBox,
    emailBox: boxOf(emailBox),
    hasPassInput: !!passBox,
    passBox: boxOf(passBox),
    hasTotpInput: !!totpBox,
    totpBox: boxOf(totpBox),
    hasRecoveryInput: !!recoveryBox,
    recoveryBox: boxOf(recoveryBox),
    hasSmsInput: !!smsBox,
    smsBox: boxOf(smsBox),
    hasTotpOption: !!totpOption,
    totpOptionBox: boxOf(totpOption),
    hasRecoveryOption: !!recoveryOption,
    recoveryOptionBox: boxOf(recoveryOption),
    hasTryAnother: !!tryAnother,
    tryAnotherBox: boxOf(tryAnother),
    hasUseAnotherAccount: !!useAnotherAccount,
    useAnotherAccountBox: boxOf(useAnotherAccount),
    hasOauthConsent: !!oauthBtn,
    oauthBtnBox: boxOf(oauthBtn),
    oauthBtnText,
    hasUnverifiedAppWarning,
    unverifiedAdvancedBox: boxOf(unverifiedAdvancedBox),
    unverifiedProceedBox: boxOf(unverifiedProceedBox),
    uncheckedOauthCheckboxes,
    hasSpeedbump: !!speedbumpBtn,
    speedbumpBtnBox: boxOf(speedbumpBtn),
    accountTiles
  }};
}})()"##,
        helpers = FIND_HELPERS_JS
    );

    let val = cdp.eval_json(&script).await?;
    Ok(parse_page_snapshot(&val))
}

fn parse_point(val: &serde_json::Value) -> Option<(f64, f64)> {
    let arr = val.as_array()?;
    if arr.len() < 2 {
        return None;
    }
    Some((arr[0].as_f64()?, arr[1].as_f64()?))
}

fn parse_page_snapshot(val: &serde_json::Value) -> PageSnapshot {
    let account_tiles = val
        .get("accountTiles")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let email = item.get("email")?.as_str()?.to_string();
                    let x = item.get("x")?.as_f64()?;
                    let y = item.get("y")?.as_f64()?;
                    let out_of_viewport = item
                        .get("outOfViewport")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    Some(AccountTile {
                        email,
                        x,
                        y,
                        out_of_viewport,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    PageSnapshot {
        url: val
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        ready_state: val
            .get("readyState")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        page_busy: val
            .get("pageBusy")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        page_title: val
            .get("pageTitle")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        inline_error: val
            .get("inlineError")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        has_captcha: val
            .get("hasCaptcha")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_browser_not_secure: val
            .get("hasBrowserNotSecure")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_account_disabled: val
            .get("hasAccountDisabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_identity_unverifiable: val
            .get("hasIdentityUnverifiable")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_security_change_blocked: val
            .get("hasSecurityChangeBlocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_email_input: val
            .get("hasEmailInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        email_box: val.get("emailBox").and_then(parse_point),
        has_pass_input: val
            .get("hasPassInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        pass_box: val.get("passBox").and_then(parse_point),
        has_totp_input: val
            .get("hasTotpInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        totp_box: val.get("totpBox").and_then(parse_point),
        has_recovery_input: val
            .get("hasRecoveryInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        recovery_box: val.get("recoveryBox").and_then(parse_point),
        has_sms_input: val
            .get("hasSmsInput")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        sms_box: val.get("smsBox").and_then(parse_point),
        has_totp_option: val
            .get("hasTotpOption")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        totp_option_box: val.get("totpOptionBox").and_then(parse_point),
        has_recovery_option: val
            .get("hasRecoveryOption")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        recovery_option_box: val.get("recoveryOptionBox").and_then(parse_point),
        has_try_another: val
            .get("hasTryAnother")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        try_another_box: val.get("tryAnotherBox").and_then(parse_point),
        has_use_another_account: val
            .get("hasUseAnotherAccount")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        use_another_account_box: val.get("useAnotherAccountBox").and_then(parse_point),
        has_oauth_consent: val
            .get("hasOauthConsent")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        oauth_btn_box: val.get("oauthBtnBox").and_then(parse_point),
        oauth_btn_text: val
            .get("oauthBtnText")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        has_unverified_app_warning: val
            .get("hasUnverifiedAppWarning")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        unverified_advanced_box: val.get("unverifiedAdvancedBox").and_then(parse_point),
        unverified_proceed_box: val.get("unverifiedProceedBox").and_then(parse_point),
        unchecked_oauth_checkboxes: val
            .get("uncheckedOauthCheckboxes")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize,
        has_speedbump: val
            .get("hasSpeedbump")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        speedbump_btn_box: val.get("speedbumpBtnBox").and_then(parse_point),
        account_tiles,
    }
}

#[derive(Debug, Clone)]
struct ExpectedOAuthRedirect {
    host: String,
    port: Option<u16>,
    path: String,
}

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]" | "::1"
    )
}

fn extract_expected_oauth_redirect(authorize_url: &str) -> Option<ExpectedOAuthRedirect> {
    let parsed = url::Url::parse(authorize_url.trim()).ok()?;
    let redirect_raw = parsed
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri")
        .map(|(_, v)| v.into_owned())?;
    let redirect_url = url::Url::parse(redirect_raw.trim()).ok()?;
    let host = redirect_url.host_str()?.to_ascii_lowercase();
    let path = redirect_url.path().trim_end_matches('/').to_string();
    Some(ExpectedOAuthRedirect {
        host,
        port: redirect_url.port_or_known_default(),
        path,
    })
}

fn extract_oauth_callback_error(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    parsed
        .query_pairs()
        .find(|(k, v)| k == "error" && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
}

fn is_oauth_callback_url(raw: &str, expected: Option<&ExpectedOAuthRedirect>) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let target_ok = if let Some(exp) = expected {
        let host_match = if is_loopback_host(&exp.host) && is_loopback_host(host) {
            true
        } else {
            host.eq_ignore_ascii_case(&exp.host)
        };
        let port_match = exp.port.is_none() || parsed.port_or_known_default() == exp.port;
        let path_norm = parsed.path().trim_end_matches('/');
        let path_match = exp.path.is_empty() || path_norm == exp.path;
        host_match && port_match && path_match
    } else {
        is_loopback_host(host)
    };
    if !target_ok {
        return false;
    }
    parsed
        .query_pairs()
        .any(|(k, v)| (k == "code" || k == "error") && !v.trim().is_empty())
}

fn extract_oauth_callback_from_event(
    ev: &CdpEvent,
    expected: Option<&ExpectedOAuthRedirect>,
) -> Option<String> {
    match ev.method.as_str() {
        "Page.frameNavigated" => {
            let url = ev
                .params
                .get("frame")
                .and_then(|f| f.get("url"))
                .and_then(|u| u.as_str())?;
            if is_oauth_callback_url(url, expected) {
                return Some(url.to_string());
            }
        }
        "Page.navigatedWithinDocument" | "Page.frameRequestedNavigation" => {
            let url = ev.params.get("url").and_then(|u| u.as_str())?;
            if is_oauth_callback_url(url, expected) {
                return Some(url.to_string());
            }
        }
        "Network.requestWillBeSent" => {
            if let Some(url) = ev
                .params
                .get("request")
                .and_then(|r| r.get("url"))
                .and_then(|u| u.as_str())
            {
                if is_oauth_callback_url(url, expected) {
                    return Some(url.to_string());
                }
            }
            if let Some(headers) = ev
                .params
                .get("redirectResponse")
                .and_then(|r| r.get("headers"))
                .and_then(|h| h.as_object())
            {
                for (k, v) in headers {
                    if k.eq_ignore_ascii_case("location") {
                        if let Some(loc) = v.as_str() {
                            if is_oauth_callback_url(loc, expected) {
                                return Some(loc.to_string());
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    None
}

fn drain_events_for_oauth_callback(
    events_rx: &mut broadcast::Receiver<CdpEvent>,
    expected: Option<&ExpectedOAuthRedirect>,
) -> Option<String> {
    loop {
        match events_rx.try_recv() {
            Ok(ev) => {
                if let Some(cb) = extract_oauth_callback_from_event(&ev, expected) {
                    return Some(cb);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                return None;
            }
        }
    }
}

fn drain_events_discard(events_rx: &mut broadcast::Receiver<CdpEvent>) {
    loop {
        match events_rx.try_recv() {
            Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                break;
            }
        }
    }
}

fn is_oauth_page_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("/signin/oauth") || lower.contains("/o/oauth2/")
}

fn is_accounts_google_host(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    host_lower == "accounts.google.com" || host_lower.ends_with(".accounts.google.com")
}

fn url_has_rapt_param(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    parsed
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("rapt") && !v.trim().is_empty())
}

/// 剥离 `myaccount.google.com` 的多会话路径前缀 `/u/<数字>`（如 `/u/0/signinoptions/password` -> `/signinoptions/password`）
fn strip_myaccount_session_prefix(path_lower: &str) -> &str {
    if let Some(rest) = path_lower.strip_prefix("/u/") {
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0 {
            let after_digits = &rest[digits_len..];
            if after_digits.is_empty() {
                return "";
            }
            if after_digits.starts_with('/') {
                return after_digits;
            }
        }
    }
    path_lower
}

/// 当 `MyAccountReauth` 传入的 `target_url` 本身是 `accounts.google.com/...?continue=https%3A%2F%2Fmyaccount.google.com%2F...`
/// 时，提取并 URL-decode 其中的 `continue`（或 `rart`）参数指向的真实 `myaccount.google.com` 目标地址；
/// 若本身就是 myaccount 地址或无法提取，则返回原 URL。
fn normalize_myaccount_target_url(target_url: &str) -> String {
    let trimmed = target_url.trim();
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    let host_lower = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host_lower == "accounts.google.com" || host_lower.ends_with(".accounts.google.com") {
        for key in ["continue", "rart"] {
            if let Some((_, val)) = parsed
                .query_pairs()
                .find(|(k, v)| k.eq_ignore_ascii_case(key) && !v.trim().is_empty())
            {
                let decoded = val.trim();
                if let Ok(inner) = url::Url::parse(decoded) {
                    let inner_host = inner.host_str().unwrap_or_default().to_ascii_lowercase();
                    if inner_host == "myaccount.google.com" {
                        return inner.into();
                    }
                }
            }
        }
    }
    trimmed.to_string()
}

fn is_myaccount_root_landing_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return false;
    }
    let raw_path = parsed.path().trim_end_matches('/').to_ascii_lowercase();
    let norm_path = strip_myaccount_session_prefix(&raw_path).trim_end_matches('/');
    let has_rapt = parsed
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("rapt") && !v.trim().is_empty());
    norm_path.is_empty() && !has_rapt
}

fn is_myaccount_target_landing_url(url: &str, target_url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("about:")
        || trimmed.starts_with("chrome:")
        || trimmed.starts_with("chrome-error:")
        || trimmed.starts_with("edge:")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return false;
    }
    let raw_path = parsed.path().to_ascii_lowercase();
    let path = strip_myaccount_session_prefix(&raw_path);
    if path == "/intro"
        || path.starts_with("/intro/")
        || path == "/error"
        || path.starts_with("/error/")
        || path == "/disabled"
        || path.starts_with("/disabled/")
    {
        return false;
    }

    // 先将可能编码了 continue= 的 accounts.google.com URL 归一为真实 myaccount 目标地址
    let effective_target = normalize_myaccount_target_url(target_url);
    let target_lower = effective_target.to_ascii_lowercase();
    let has_rapt = parsed
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("rapt") && !v.trim().is_empty());

    if target_lower.contains("/signinoptions/password") {
        return path.contains("/signinoptions/password");
    }
    if target_lower.contains("/two-step-verification/authenticator") {
        return path.contains("/two-step-verification/authenticator");
    }
    if target_lower.contains("/two-step-verification")
        || target_lower.contains("/signinoptions/twosv")
    {
        return path.contains("/two-step-verification")
            || path.contains("/signinoptions/two-step-verification")
            || path.contains("/signinoptions/twosv");
    }

    if let Ok(target_parsed) = url::Url::parse(&effective_target) {
        let target_host = target_parsed
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if target_host == "myaccount.google.com" {
            let raw_target_path = target_parsed
                .path()
                .trim_end_matches('/')
                .to_ascii_lowercase();
            let target_path = strip_myaccount_session_prefix(&raw_target_path);
            if !target_path.is_empty() {
                return path.contains(target_path) || has_rapt;
            }
        }
    }

    !path.trim_end_matches('/').is_empty() || has_rapt
}

fn is_post_login_landing_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("about:")
        || trimmed.starts_with("chrome:")
        || trimmed.starts_with("chrome-error:")
        || trimmed.starts_with("edge:")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("blob:")
    {
        return false;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();

    // 显式排除登录、帮助、政策、条款、安全宣传等非登录后业务域
    if host == "accounts.google.com"
        || host.ends_with(".accounts.google.com")
        || host == "accounts.youtube.com"
        || host.ends_with(".accounts.youtube.com")
        || host == "support.google.com"
        || host.ends_with(".support.google.com")
        || host == "policies.google.com"
        || host.ends_with(".policies.google.com")
        || host == "safety.google"
        || host.ends_with(".safety.google")
        || host == "about.google"
        || host.ends_with(".about.google")
    {
        return false;
    }

    match host.as_str() {
        "myaccount.google.com" => !(path == "/intro" || path.starts_with("/intro/")),
        "mail.google.com"
        | "drive.google.com"
        | "colab.research.google.com"
        | "one.google.com"
        | "antigravity.google.com"
        | "gemini.google.com"
        | "aistudio.google.com"
        | "console.cloud.google.com" => true,
        "www.google.com" => !(path == "/sorry" || path.starts_with("/sorry/")),
        _ => false,
    }
}

fn url_path_key(raw: &str) -> String {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return raw.trim().to_ascii_lowercase();
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let path = parsed.path().trim_end_matches('/').to_ascii_lowercase();
    format!("{}{}", host, path)
}

fn extract_primary_recovery_email(raw: Option<&str>) -> Option<String> {
    let text = raw?;
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.contains('@') {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn looks_like_email_error(inline_error: &str) -> bool {
    if inline_error.trim().is_empty() {
        return false;
    }
    let lower = inline_error.to_ascii_lowercase();
    lower.contains("couldn't find")
        || lower.contains("couldn’t find")
        || lower.contains("找不到")
        || lower.contains("找不到您的 google 帳戶")
        || lower.contains("enter a valid")
        || lower.contains("无效")
        || lower.contains("無效")
        || lower.contains("格式不正确")
        || lower.contains("格式不正確")
}

fn looks_like_password_error(inline_error: &str) -> bool {
    if inline_error.trim().is_empty() {
        return false;
    }
    let lower = inline_error.to_ascii_lowercase();
    let has_cjk_pwd_changed = (lower.contains("密码") || lower.contains("密碼"))
        && (lower.contains("前更改")
            || lower.contains("前變更")
            || lower.contains("已更改")
            || lower.contains("已變更")
            || lower.contains("已在"));
    lower.contains("wrong password")
        || lower.contains("your password was changed")
        || has_cjk_pwd_changed
        || lower.contains("密码错误")
        || lower.contains("密码不正确")
        || lower.contains("密碼錯誤")
        || lower.contains("密碼不正確")
        || lower.contains("try again")
        || lower.contains("请重试")
        || lower.contains("請重試")
}

fn classify_manual_stall(snap: &PageSnapshot, goal: LoginGoal) -> (&'static str, String) {
    let lower = snap.url.to_ascii_lowercase();
    if lower.contains("/challenge/ipp")
        || lower.contains("/challenge/sms")
        || lower.contains("/challenge/dp")
        || lower.contains("/challenge/iap")
        || lower.contains("/challenge/idv")
    {
        return (
            "phone_verify",
            "需要手机或设备推送验证，请在浏览器窗口中人工完成验证".to_string(),
        );
    }
    if lower.contains("/challenge/kpe") || lower.contains("/challenge/kpp") {
        return (
            "recovery_verify",
            "需要验证辅助邮箱或密保信息，请在浏览器窗口中人工完成".to_string(),
        );
    }
    if goal == LoginGoal::OAuthAuthorize && is_oauth_page_url(&snap.url) {
        return (
            "oauth_manual",
            "停留在 OAuth 授权页面，请在浏览器窗口中人工确认授权".to_string(),
        );
    }
    (
        "awaiting_user",
        "当前页面需要人工交互，请在浏览器窗口中处理，完成后将自动继续".to_string(),
    )
}

fn push_unique_step(steps: &mut Vec<String>, step: &str) {
    if steps.last().map(String::as_str) != Some(step) {
        steps.push(step.to_string());
    }
}

/// 可取消的等待（遇到取消或 CDP 断开立即返回 `false`）
async fn sleep_cancellable(cdp: &CdpClient, control: &LoginControl, total: Duration) -> bool {
    let end = Instant::now() + total;
    while Instant::now() < end {
        if control.is_cancelled() || cdp.is_closed() {
            return false;
        }
        let chunk = Duration::from_millis(250).min(end.saturating_duration_since(Instant::now()));
        if chunk.is_zero() {
            break;
        }
        tokio::select! {
            _ = control.manual_scan_notify.notified() => {
                if control.is_cancelled() {
                    return false;
                }
            }
            _ = sleep(chunk) => {}
        }
    }
    !control.is_cancelled() && !cdp.is_closed()
}

/// 可即时取消的只读快照扫描：在页面卡死或慢加载导致 CDP `eval_json` 阻塞时，响应 `control.request_cancel()` 立即打断并返回 `None`
async fn scan_page_snapshot_cancellable(
    cdp: &CdpClient,
    control: &LoginControl,
) -> Option<Result<PageSnapshot, String>> {
    if control.is_cancelled() {
        return None;
    }
    let cancel_fut = async {
        loop {
            if control.is_cancelled() {
                return;
            }
            tokio::select! {
                _ = control.manual_scan_notify.notified() => {
                    if control.is_cancelled() {
                        return;
                    }
                }
                _ = sleep(Duration::from_millis(200)) => {}
            }
        }
    };
    tokio::select! {
        _ = cancel_fut => None,
        res = scan_page_snapshot(cdp) => Some(res),
    }
}

/// 在等待期间实时监听 OAuth 回调 CDP 事件，避免重页面 `sleep` 期间因广播队列溢出漏捕短命 302 回调
async fn wait_with_oauth_events(
    events_rx: &mut broadcast::Receiver<CdpEvent>,
    expected_oauth_cb: Option<&ExpectedOAuthRedirect>,
    control: &LoginControl,
    cdp: &CdpClient,
    total: Duration,
) -> Option<String> {
    let end = Instant::now() + total;
    while Instant::now() < end {
        if control.is_cancelled() || cdp.is_closed() {
            return None;
        }
        let rem = end.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        tokio::select! {
            ev_res = events_rx.recv() => {
                match ev_res {
                    Ok(ev) => {
                        if let Some(cb) = extract_oauth_callback_from_event(&ev, expected_oauth_cb) {
                            return Some(cb);
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
            _ = sleep(rem) => break,
        }
    }
    None
}

fn handle_captured_oauth_callback<FStep>(
    cb_url: String,
    steps_completed: &mut Vec<String>,
    on_step: &mut FStep,
) -> Result<AutoLoginOutcome, String>
where
    FStep: FnMut(&str, &str),
{
    if let Some(err_code) = extract_oauth_callback_error(&cb_url) {
        on_step("oauth_denied", "检测到 OAuth 授权回调返回错误");
        return Ok(AutoLoginOutcome {
            status: "error".to_string(),
            step: "oauth_denied".to_string(),
            url: cb_url,
            message: format!("OAuth 授权被拒绝或取消（error={}）", err_code),
            oauth_callback_url: None,
            verified_email: None,
            steps_completed: steps_completed.clone(),
        });
    }
    push_unique_step(steps_completed, "oauth_done");
    on_step("oauth_done", "已捕获 OAuth 授权回调");
    Ok(AutoLoginOutcome {
        status: "done".to_string(),
        step: "oauth_done".to_string(),
        url: cb_url.clone(),
        message: "OAuth 授权回调已完成".to_string(),
        oauth_callback_url: Some(cb_url),
        verified_email: None,
        steps_completed: steps_completed.clone(),
    })
}
