//! Google 自动改密码状态机引擎（高容灾版）
//!
//! 设计要点：
//! - 生成符合 Google 强密码规范且避开账号导入分隔符（`|` / `--` / 引号 / 空白）与易混淆字符的随机强密码
//! - 校验自定义密码，拦截与当前密码相同的提交
//! - 驱动已登录目标账号的可见浏览器 CDP 会话进入 Google 改密页（含 Reauth / 突发验证 / 插页恢复）
//! - 单账号自动执行看门狗时钟（180s），暂停扣除人工接管耗时
//! - 双密码框精准定位（中英繁兼容 + 反诱饵）+ 写入长度/一致二次校验 + 提交后 15s 多信号确认与歧义兜底
//! - 全程绝不在日志、报错或步骤回调中泄露明文密码

use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use rand::Rng;
use serde::Deserialize;
use serde_json::json;
use tokio::time::sleep;

use crate::cdp::CdpClient;
use crate::google_auto_login::{
    run_google_login_with_takeover, scan_page_snapshot, AutoLoginOutcome, GoogleLoginCredentials,
    HumanTakeoverInfo, LoginControl, LoginGoal, PageSnapshot,
};
use crate::sms::SmsService;

const PASSWORD_CHANGE_URL: &str =
    "https://myaccount.google.com/signinoptions/password?continue=https://myaccount.google.com/security";
const ACTIVE_WATCHDOG_LIMIT: Duration = Duration::from_secs(180);
const FORM_READY_WAIT_LIMIT: Duration = Duration::from_secs(12);
const FORM_POLL_INTERVAL: Duration = Duration::from_millis(500);
const SUBMIT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(15);
const SUBMIT_POLL_INTERVAL: Duration = Duration::from_millis(600);
const MAX_RELOAD_RECOVERIES: usize = 1;
const MAX_SUDDEN_REAUTH_INTERCEPTS: usize = 2;

const DEFAULT_GENERATED_PASSWORD_LEN: usize = 16;
const MIN_GENERATED_PASSWORD_LEN: usize = 12;
const MAX_GENERATED_PASSWORD_LEN: usize = 32;
const MIN_CUSTOM_PASSWORD_CHARS: usize = 8;
const MAX_CUSTOM_PASSWORD_CHARS: usize = 100;

/// 排除易混淆字符 0/O/1/l/I，同时绝不含 `|` / `-` / 引号 / 空白
const UPPER_CHARSET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
const LOWER_CHARSET: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
const DIGIT_CHARSET: &[u8] = b"23456789";
const SYMBOL_CHARSET: &[u8] = b"!@#$%^&*+=?";

#[derive(Clone)]
pub enum SecurityRotateStepOutcome {
    /// Google 页面已明确确认生效，携带应当写入数据库的新值（新密码或规范化新 2FA 密钥）
    Confirmed {
        value: String,
        #[allow(dead_code)]
        detail: String,
    },
    /// A 类死胡同：Google 提示「无法验证你的身份」/ 停用 / 风控禁止修改，必须立即结束该账号并关窗
    TerminalFailed {
        reason_code: String, // "identity_unverifiable" | "security_change_blocked" | "account_disabled" | "password_rejected" | "watchdog_timeout" | "unexpected_page"
        message: String,
        is_risk_signal: bool, // true 表示计入批量连续风控熔断计数
    },
    /// 提交后因断网/无明确成功标志导致结果不明，绝不可覆盖原库字段，由调用方写入 recovery.jsonl
    Ambiguous {
        candidate_value: String,
        reason: String,
    },
    /// 用户取消或跳过
    Cancelled(String),
    /// 一般可重试或非风控失败
    Failed {
        reason_code: String,
        message: String,
    },
}

impl std::fmt::Debug for SecurityRotateStepOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Confirmed { value, detail } => f
                .debug_struct("Confirmed")
                .field("value", &format!("<redacted len={}>", value.len()))
                .field("detail", detail)
                .finish(),
            Self::TerminalFailed {
                reason_code,
                message,
                is_risk_signal,
            } => f
                .debug_struct("TerminalFailed")
                .field("reason_code", reason_code)
                .field("message", message)
                .field("is_risk_signal", is_risk_signal)
                .finish(),
            Self::Ambiguous {
                candidate_value,
                reason,
            } => f
                .debug_struct("Ambiguous")
                .field(
                    "candidate_value",
                    &format!("<redacted len={}>", candidate_value.len()),
                )
                .field("reason", reason)
                .finish(),
            Self::Cancelled(msg) => f.debug_tuple("Cancelled").field(msg).finish(),
            Self::Failed {
                reason_code,
                message,
            } => f
                .debug_struct("Failed")
                .field("reason_code", reason_code)
                .field("message", message)
                .finish(),
        }
    }
}

/// 生成符合 Google 强密码规范且安全避开管理器导入分隔符（| / -- / 引号 / 空白）的随机强密码
/// 长度夹紧到 12..=32（默认 16），保证至少包含 1 个大写、1 个小写、1 个数字、1 个安全符号（!@#$%^&*+=?），排除 0/O/1/l/I 等易混淆字符，Fisher-Yates 洗牌。
pub fn generate_strong_password(len: usize) -> Result<String, String> {
    let target_len = if len == 0 {
        DEFAULT_GENERATED_PASSWORD_LEN
    } else {
        len.clamp(MIN_GENERATED_PASSWORD_LEN, MAX_GENERATED_PASSWORD_LEN)
    };

    let mut all_chars: Vec<u8> = Vec::with_capacity(
        UPPER_CHARSET.len() + LOWER_CHARSET.len() + DIGIT_CHARSET.len() + SYMBOL_CHARSET.len(),
    );
    all_chars.extend_from_slice(UPPER_CHARSET);
    all_chars.extend_from_slice(LOWER_CHARSET);
    all_chars.extend_from_slice(DIGIT_CHARSET);
    all_chars.extend_from_slice(SYMBOL_CHARSET);

    let mut rng = rand::thread_rng();
    let mut bytes = Vec::with_capacity(target_len);

    // 至少各 1 个大写、小写、数字、安全符号
    bytes.push(*UPPER_CHARSET.choose(&mut rng).ok_or_else(|| "字符集为空".to_string())?);
    bytes.push(*LOWER_CHARSET.choose(&mut rng).ok_or_else(|| "字符集为空".to_string())?);
    bytes.push(*DIGIT_CHARSET.choose(&mut rng).ok_or_else(|| "字符集为空".to_string())?);
    bytes.push(*SYMBOL_CHARSET.choose(&mut rng).ok_or_else(|| "字符集为空".to_string())?);

    while bytes.len() < target_len {
        let idx = rng.gen_range(0..all_chars.len());
        bytes.push(all_chars[idx]);
    }

    // 显式 Fisher-Yates 洗牌
    for i in (1..bytes.len()).rev() {
        let j = rng.gen_range(0..=i);
        bytes.swap(i, j);
    }

    String::from_utf8(bytes).map_err(|_| "生成强密码失败".to_string())
}

/// 校验用户输入的自定义密码（至少 8 字符、最多 100 字符、非纯空白、不含 \r/\n/\0 控制字符、且不能全是空白）
pub fn validate_custom_password(pwd: &str) -> Result<String, String> {
    if pwd.is_empty() || pwd.trim().is_empty() {
        return Err("密码不能为空或仅包含空白字符".to_string());
    }
    if pwd
        .chars()
        .any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_control())
    {
        return Err("密码不能包含换行或控制字符".to_string());
    }
    let char_count = pwd.chars().count();
    if char_count < MIN_CUSTOM_PASSWORD_CHARS {
        return Err(format!(
            "密码长度至少需要 {} 个字符（当前 {} 个字符）",
            MIN_CUSTOM_PASSWORD_CHARS, char_count
        ));
    }
    if char_count > MAX_CUSTOM_PASSWORD_CHARS {
        return Err(format!(
            "密码长度不能超过 {} 个字符（当前 {} 个字符）",
            MAX_CUSTOM_PASSWORD_CHARS, char_count
        ));
    }
    Ok(pwd.to_string())
}

/// 改密页只读扫描结果
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PasswordPageScan {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    is_accounts_host: bool,
    #[serde(default)]
    is_myaccount_non_password: bool,
    #[serde(default)]
    is_chrome_error: bool,
    #[serde(default)]
    page_busy: bool,
    #[serde(default)]
    password_inputs: Vec<ElementBox>,
    #[allow(dead_code)]
    #[serde(default)]
    submit_btn: Option<ElementBox>,
    #[serde(default)]
    inline_error: String,
    #[serde(default)]
    has_success_banner: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ElementBox {
    x: f64,
    y: f64,
}

/// 滚动提交按钮入视口并重新测量坐标的结果
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SubmitBtnMeasure {
    #[serde(default)]
    found: bool,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    in_viewport: bool,
}

/// 改密页双输入框校验结果（仅返回长度和是否相等，严禁返回明文）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilledPairCheck {
    #[serde(default)]
    count: usize,
    #[serde(default)]
    first_len: usize,
    #[serde(default)]
    second_len: usize,
    #[serde(default)]
    equal: bool,
}

/// 只读扫描 Google 改密页 DOM（中英繁全兼容，反诱饵，不泄露密码值）
const SCAN_PASSWORD_PAGE_JS: &str = r##"(() => {
  const url = String(window.location.href || '');
  const lowerUrl = url.toLowerCase();
  const readyState = String(document.readyState || '');
  const title = String(document.title || '').trim();
  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = bodyText.replace(/[\u2018\u2019]/g, "'").toLowerCase();

  let host = '';
  let pathname = '';
  try {
    const parsed = new URL(url);
    host = (parsed.hostname || '').toLowerCase();
    pathname = (parsed.pathname || '').toLowerCase();
  } catch (_) {}

  const isChromeError = lowerUrl.startsWith('chrome-error://')
    || lowerUrl.startsWith('about:blank')
    || lowerUrl === '';
  const isAccountsHost = host === 'accounts.google.com' || lowerUrl.includes('accounts.google.com/');
  const isPasswordChangePath = host === 'myaccount.google.com' && pathname.includes('/signinoptions/password');

  const blockedMyaccountPaths = [
    '/signinoptions/password',
    '/intro',
    '/error',
    '/disabled',
    '/deletedaccount',
    '/notfound',
    '/security-checkup',
    '/signin/rejected',
    '/challenge/'
  ];
  const pageErrorPhrases = [
    'something went wrong',
    '出了点问题',
    '發生錯誤',
    'page not found',
    '404',
    "can't change",
    '无法更改',
    '無法變更'
  ];
  const hasPageLevelError = pageErrorPhrases.some((p) => bodyLower.includes(p));
  const isMyaccountNonPassword = host === 'myaccount.google.com'
    && !blockedMyaccountPaths.some((p) => pathname.includes(p))
    && !hasPageLevelError;

  const isVisible = (el) => {
    if (!el || el.disabled) return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]'))) {
      return false;
    }
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) {
      return false;
    }
    const r = el.getBoundingClientRect();
    if (!r || r.width < 10 || r.height < 10) return false;
    return true;
  };

  let pageBusy = false;
  try {
    const busyNodes = document.querySelectorAll('[aria-busy="true"], [role="progressbar"]:not([aria-hidden="true"])');
    for (const n of busyNodes) {
      if (isVisible(n)) {
        pageBusy = true;
        break;
      }
    }
  } catch (_) {}

  // 过滤所有可见且非诱饵的 input[type="password"]
  const passwordInputEls = [];
  const passwordInputs = [];
  try {
    const nodes = document.querySelectorAll('input[type="password"]');
    for (const el of nodes) {
      if (!el || el.disabled) continue;
      if ((el.type || '').toLowerCase() !== 'password') continue;
      if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
      if (el.getAttribute('tabindex') === '-1') continue;
      const nm = (el.name || '').toLowerCase();
      const id = (el.id || '').toLowerCase();
      if (nm.includes('hidden') || id.includes('hidden')) continue;
      const st = window.getComputedStyle(el);
      if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
      const r = el.getBoundingClientRect();
      if (!r || r.width < 40 || r.height < 20) continue;
      passwordInputEls.push(el);
      passwordInputs.push({
        x: Math.round(r.left + r.width / 2),
        y: Math.round(r.top + r.height / 2),
        text: ''
      });
    }
  } catch (_) {}

  // 匹配改密提交按钮（两轮：精确匹配优先 -> 包含匹配并排除 help/cancel -> 限定密码框所属 form 的 submit）
  const exactSubmitKeywords = [
    'change password',
    '更改密码',
    '變更密碼',
    'save password',
    '保存密码',
    '儲存密碼'
  ];
  const containsSubmitKeywords = [
    'change password',
    'save password',
    '更改密码',
    '变更密码',
    '變更密碼',
    '保存密码',
    '储存密码',
    '儲存密碼'
  ];
  const excludedSubmitTerms = [
    'help',
    'learn more',
    '帮助',
    '說明',
    'cancel',
    '取消'
  ];
  let submitBtn = null;
  try {
    const candidates = Array.from(document.querySelectorAll('button, [role="button"], input[type="submit"]'));
    let matchedEl = null;
    // 第 1 轮：精确匹配优先
    for (const el of candidates) {
      if (!isVisible(el)) continue;
      if (el.getAttribute('aria-disabled') === 'true') continue;
      const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ');
      const lowerTxt = txt.toLowerCase();
      if (exactSubmitKeywords.includes(lowerTxt)) {
        matchedEl = el;
        break;
      }
    }
    // 第 2 轮：包含匹配且排除干扰按钮
    if (!matchedEl) {
      for (const el of candidates) {
        if (!isVisible(el)) continue;
        if (el.getAttribute('aria-disabled') === 'true') continue;
        const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ');
        const lowerTxt = txt.toLowerCase();
        if (excludedSubmitTerms.some((ex) => lowerTxt.includes(ex))) continue;
        if (containsSubmitKeywords.some((kw) => lowerTxt.includes(kw))) {
          matchedEl = el;
          break;
        }
      }
    }
    // 第 3 轮：仅在密码框所属 <form> 内查找 submit 按钮
    if (!matchedEl) {
      const pwdForm = passwordInputEls[0] ? passwordInputEls[0].closest('form') : null;
      if (pwdForm) {
        const formSubmits = pwdForm.querySelectorAll('button[type="submit"], input[type="submit"]');
        for (const el of formSubmits) {
          if (!isVisible(el)) continue;
          if (el.getAttribute('aria-disabled') === 'true') continue;
          const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ');
          const lowerTxt = txt.toLowerCase();
          if (excludedSubmitTerms.some((ex) => lowerTxt.includes(ex))) continue;
          matchedEl = el;
          break;
        }
      }
    }
    if (matchedEl) {
      const txt = (matchedEl.innerText || matchedEl.textContent || matchedEl.value || '').trim().replace(/\s+/g, ' ');
      const r = matchedEl.getBoundingClientRect();
      submitBtn = {
        x: Math.round(r.left + r.width / 2),
        y: Math.round(r.top + r.height / 2),
        text: txt.slice(0, 60)
      };
    }
  } catch (_) {}

  // 提取行内错误（含 [aria-live="polite"] 及仍在改密页时的表单容器兜底扫描）
  const errParts = [];
  const errSelectors = [
    '[role="alert"]',
    '[aria-live="assertive"]',
    '[aria-live="polite"]',
    '[jsname="B34EJ"]',
    '.o6cuMc',
    '.OyEIQ'
  ];
  for (const sel of errSelectors) {
    let nodes = [];
    try { nodes = Array.from(document.querySelectorAll(sel)); } catch (_) { continue; }
    for (const el of nodes) {
      if (!isVisible(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
      if (t && t.length <= 260 && !errParts.includes(t)) {
        errParts.push(t);
      }
    }
  }
  if (errParts.length === 0 && passwordInputEls.length >= 2) {
    const rejectionHints = [
      'stronger password',
      'more secure password',
      'used this password',
      'used before',
      'recently used',
      'previously used',
      "don't match",
      "didn't match",
      'at least 8',
      'password is too',
      'choose a different password',
      'try another password',
      "can't start or end with a blank space",
      "can't contain",
      'too common',
      'easy to guess',
      '密码太弱',
      '更强的密码',
      '使用过此密码',
      '曾使用过',
      '不一致',
      '不匹配',
      '至少包含 8 个字符',
      '至少 8 个字符',
      '不能以空格开头',
      '不能以空格结尾',
      '过于常见',
      '太常见',
      '容易被猜到',
      '密碼強度不足',
      '更強的密碼',
      '曾經使用過這個密碼',
      '曾經使用過',
      '不相符',
      '至少包含 8 個字元',
      '開頭或結尾不能有空格'
    ];
    try {
      const container = (passwordInputEls[0] && (passwordInputEls[0].closest('form') || passwordInputEls[0].closest('main'))) || document.body;
      const rawText = (container && container.innerText) ? String(container.innerText) : '';
      const lines = rawText.split(/\r?\n/);
      for (const rawLine of lines) {
        const line = rawLine.trim().replace(/\s+/g, ' ');
        if (line.length < 6 || line.length > 180) continue;
        const normLine = line.replace(/[\u2018\u2019]/g, "'").toLowerCase();
        if (rejectionHints.some((kw) => normLine.includes(kw)) && !errParts.includes(line)) {
          errParts.push(line);
          if (errParts.length >= 2) break;
        }
      }
    } catch (_) {}
  }
  const inlineError = errParts.join(' | ').slice(0, 320);

  // 成功提示文案检测（含 toast / snackbar / status 与整页正文）
  const successPhrases = [
    'your password was changed',
    'password changed',
    'password changed successfully',
    '您的密码已更改',
    '密码已更改',
    '密码更改成功',
    '您的密碼已變更',
    '已變更密碼',
    '密碼已變更'
  ];
  let hasSuccessBanner = false;
  let successBannerText = '';
  try {
    const statusNodes = document.querySelectorAll('[role="status"], [aria-live="polite"], [aria-live="assertive"], [role="alert"]');
    for (const el of statusNodes) {
      if (!isVisible(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
      const tl = t.toLowerCase();
      if (successPhrases.some((p) => tl.includes(p))) {
        hasSuccessBanner = true;
        successBannerText = t.slice(0, 160);
        break;
      }
    }
  } catch (_) {}
  if (!hasSuccessBanner) {
    for (const p of successPhrases) {
      if (bodyLower.includes(p)) {
        hasSuccessBanner = true;
        successBannerText = p;
        break;
      }
    }
  }

  return {
    url,
    readyState,
    title,
    isAccountsHost,
    isPasswordChangePath,
    isMyaccountNonPassword,
    isChromeError,
    pageBusy,
    passwordInputs,
    submitBtn,
    inlineError,
    hasSuccessBanner,
    successBannerText
  };
})()"##;

/// 第 0 个可见非诱饵密码框定位器（新密码）
const VISIBLE_PWD_INPUT_0_JS: &str = r##"(() => {
  const list = [];
  for (const el of document.querySelectorAll('input[type="password"]')) {
    if (!el || el.disabled) continue;
    if ((el.type || '').toLowerCase() !== 'password') continue;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
    if (el.getAttribute('tabindex') === '-1') continue;
    const nm = (el.name || '').toLowerCase();
    const id = (el.id || '').toLowerCase();
    if (nm.includes('hidden') || id.includes('hidden')) continue;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 40 || r.height < 20) continue;
    list.push(el);
  }
  return list[0] || null;
})()"##;

/// 第 1 个可见非诱饵密码框定位器（确认新密码）
const VISIBLE_PWD_INPUT_1_JS: &str = r##"(() => {
  const list = [];
  for (const el of document.querySelectorAll('input[type="password"]')) {
    if (!el || el.disabled) continue;
    if ((el.type || '').toLowerCase() !== 'password') continue;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
    if (el.getAttribute('tabindex') === '-1') continue;
    const nm = (el.name || '').toLowerCase();
    const id = (el.id || '').toLowerCase();
    if (nm.includes('hidden') || id.includes('hidden')) continue;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 40 || r.height < 20) continue;
    list.push(el);
  }
  return list[1] || null;
})()"##;

/// 提交前校验双密码框长度与相等性（绝不返回密码原文）
const VERIFY_PWD_PAIR_JS: &str = r##"(() => {
  const list = [];
  for (const el of document.querySelectorAll('input[type="password"]')) {
    if (!el || el.disabled) continue;
    if ((el.type || '').toLowerCase() !== 'password') continue;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
    if (el.getAttribute('tabindex') === '-1') continue;
    const nm = (el.name || '').toLowerCase();
    const id = (el.id || '').toLowerCase();
    if (nm.includes('hidden') || id.includes('hidden')) continue;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 40 || r.height < 20) continue;
    list.push(el);
  }
  const v0 = list[0] ? String(list[0].value || '') : '';
  const v1 = list[1] ? String(list[1].value || '') : '';
  return {
    count: list.length,
    firstLen: v0.length,
    secondLen: v1.length,
    equal: list.length >= 2 && v0 === v1
  };
})()"##;

/// 滚动改密提交按钮入视口并重新测量坐标（与 SCAN_PASSWORD_PAGE_JS 保持完全一致的两轮匹配与 form 限定逻辑）
const SCROLL_AND_MEASURE_SUBMIT_BTN_JS: &str = r##"(() => {
  const isVisible = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return Boolean(r && r.width >= 10 && r.height >= 10);
  };
  const findPwdInputs = () => {
    const list = [];
    for (const el of document.querySelectorAll('input[type="password"]')) {
      if (!el || el.disabled) continue;
      if ((el.type || '').toLowerCase() !== 'password') continue;
      if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
      if (el.getAttribute('tabindex') === '-1') continue;
      const nm = (el.name || '').toLowerCase();
      const id = (el.id || '').toLowerCase();
      if (nm.includes('hidden') || id.includes('hidden')) continue;
      const st = window.getComputedStyle(el);
      if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
      const r = el.getBoundingClientRect();
      if (!r || r.width < 40 || r.height < 20) continue;
      list.push(el);
    }
    return list;
  };
  const exactSubmitKeywords = [
    'change password',
    '更改密码',
    '變更密碼',
    'save password',
    '保存密码',
    '儲存密碼'
  ];
  const containsSubmitKeywords = [
    'change password',
    'save password',
    '更改密码',
    '变更密码',
    '變更密碼',
    '保存密码',
    '储存密码',
    '儲存密碼'
  ];
  const excludedSubmitTerms = [
    'help',
    'learn more',
    '帮助',
    '說明',
    'cancel',
    '取消'
  ];
  const candidates = Array.from(document.querySelectorAll('button, [role="button"], input[type="submit"]'));
  let target = null;
  for (const el of candidates) {
    if (!isVisible(el)) continue;
    const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
    if (exactSubmitKeywords.includes(txt)) {
      target = el;
      break;
    }
  }
  if (!target) {
    for (const el of candidates) {
      if (!isVisible(el)) continue;
      const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
      if (excludedSubmitTerms.some((ex) => txt.includes(ex))) continue;
      if (containsSubmitKeywords.some((kw) => txt.includes(kw))) {
        target = el;
        break;
      }
    }
  }
  if (!target) {
    const pwdInputs = findPwdInputs();
    const pwdForm = pwdInputs[0] ? pwdInputs[0].closest('form') : null;
    if (pwdForm) {
      for (const el of pwdForm.querySelectorAll('button[type="submit"], input[type="submit"]')) {
        if (!isVisible(el)) continue;
        const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
        if (excludedSubmitTerms.some((ex) => txt.includes(ex))) continue;
        target = el;
        break;
      }
    }
  }
  if (!target) {
    return { found: false, x: 0, y: 0, inViewport: false };
  }
  try { target.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
  const r = target.getBoundingClientRect();
  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const x = Math.round(r.left + r.width / 2);
  const y = Math.round(r.top + r.height / 2);
  const inViewport = x > 0 && x < vw && y > 0 && y < vh;
  return { found: true, x, y, inViewport };
})()"##;

/// 查找并 JS 点击改密提交按钮（与 SCAN_PASSWORD_PAGE_JS 保持一致的两轮匹配与 form 限定逻辑，作为真实坐标点击后的补充或回退）
const CLICK_SUBMIT_BTN_JS: &str = r##"(() => {
  const isVisible = (el) => {
    if (!el || el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) return false;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return Boolean(r && r.width >= 10 && r.height >= 10);
  };
  const findPwdInputs = () => {
    const list = [];
    for (const el of document.querySelectorAll('input[type="password"]')) {
      if (!el || el.disabled) continue;
      if ((el.type || '').toLowerCase() !== 'password') continue;
      if (el.getAttribute('aria-hidden') === 'true' || el.closest('[aria-hidden="true"]')) continue;
      if (el.getAttribute('tabindex') === '-1') continue;
      const nm = (el.name || '').toLowerCase();
      const id = (el.id || '').toLowerCase();
      if (nm.includes('hidden') || id.includes('hidden')) continue;
      const st = window.getComputedStyle(el);
      if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) continue;
      const r = el.getBoundingClientRect();
      if (!r || r.width < 40 || r.height < 20) continue;
      list.push(el);
    }
    return list;
  };
  const exactSubmitKeywords = [
    'change password',
    '更改密码',
    '變更密碼',
    'save password',
    '保存密码',
    '儲存密碼'
  ];
  const containsSubmitKeywords = [
    'change password',
    'save password',
    '更改密码',
    '变更密码',
    '變更密碼',
    '保存密码',
    '储存密码',
    '儲存密碼'
  ];
  const excludedSubmitTerms = [
    'help',
    'learn more',
    '帮助',
    '說明',
    'cancel',
    '取消'
  ];
  const candidates = Array.from(document.querySelectorAll('button, [role="button"], input[type="submit"]'));
  let target = null;
  for (const el of candidates) {
    if (!isVisible(el)) continue;
    const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
    if (exactSubmitKeywords.includes(txt)) {
      target = el;
      break;
    }
  }
  if (!target) {
    for (const el of candidates) {
      if (!isVisible(el)) continue;
      const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
      if (excludedSubmitTerms.some((ex) => txt.includes(ex))) continue;
      if (containsSubmitKeywords.some((kw) => txt.includes(kw))) {
        target = el;
        break;
      }
    }
  }
  if (!target) {
    const pwdInputs = findPwdInputs();
    const pwdForm = pwdInputs[0] ? pwdInputs[0].closest('form') : null;
    if (pwdForm) {
      for (const el of pwdForm.querySelectorAll('button[type="submit"], input[type="submit"]')) {
        if (!isVisible(el)) continue;
        const txt = (el.innerText || el.textContent || el.value || '').trim().replace(/\s+/g, ' ').toLowerCase();
        if (excludedSubmitTerms.some((ex) => txt.includes(ex))) continue;
        target = el;
        break;
      }
    }
  }
  if (target) {
    try { target.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
    try { target.focus(); } catch (_) {}
    try { target.click(); return 'clicked'; } catch (_) {}
  }
  return '';
})()"##;

/// 非人工等待阶段的看门狗时钟（人工接管期间暂停计费）
struct ActiveWatchdog {
    limit: Duration,
    active_elapsed: Duration,
    running_since: Option<Instant>,
}

impl ActiveWatchdog {
    fn new(limit: Duration) -> Self {
        Self {
            limit,
            active_elapsed: Duration::ZERO,
            running_since: Some(Instant::now()),
        }
    }

    fn pause(&mut self) {
        if let Some(since) = self.running_since.take() {
            self.active_elapsed = self.active_elapsed.saturating_add(since.elapsed());
        }
    }

    fn resume(&mut self) {
        if self.running_since.is_none() {
            self.running_since = Some(Instant::now());
        }
    }

    fn total_active(&self) -> Duration {
        match self.running_since {
            Some(since) => self.active_elapsed.saturating_add(since.elapsed()),
            None => self.active_elapsed,
        }
    }

    fn is_expired(&self) -> bool {
        self.total_active() >= self.limit
    }
}

fn watchdog_timeout_outcome(stage: &str) -> SecurityRotateStepOutcome {
    SecurityRotateStepOutcome::TerminalFailed {
        reason_code: "watchdog_timeout".to_string(),
        message: format!(
            "改密流程自动执行超过 {} 秒未完成（卡在：{}）",
            ACTIVE_WATCHDOG_LIMIT.as_secs(),
            stage
        ),
        is_risk_signal: false,
    }
}

async fn scan_password_page(cdp: &CdpClient) -> Result<PasswordPageScan, String> {
    let val = cdp.eval_json(SCAN_PASSWORD_PAGE_JS).await?;
    serde_json::from_value::<PasswordPageScan>(val)
        .map_err(|e| format!("解析改密页扫描结果失败: {}", e))
}

async fn scroll_and_measure_submit_btn(cdp: &CdpClient) -> SubmitBtnMeasure {
    match cdp.eval_json(SCROLL_AND_MEASURE_SUBMIT_BTN_JS).await {
        Ok(val) => serde_json::from_value::<SubmitBtnMeasure>(val).unwrap_or_default(),
        Err(_) => SubmitBtnMeasure::default(),
    }
}

fn check_snapshot_terminal_deadend(snap: &PageSnapshot) -> Option<SecurityRotateStepOutcome> {
    if snap.has_identity_unverifiable {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "identity_unverifiable".to_string(),
            message: "Google 提示无法验证您的身份，无法继续修改密码".to_string(),
            is_risk_signal: true,
        });
    }
    if snap.has_security_change_blocked {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "security_change_blocked".to_string(),
            message: "Google 风控限制当前环境修改安全设置".to_string(),
            is_risk_signal: true,
        });
    }
    if snap.has_account_disabled {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "account_disabled".to_string(),
            message: "该 Google 账号已被停用，无法修改密码".to_string(),
            is_risk_signal: true,
        });
    }
    None
}

fn map_reauth_outcome(outcome: AutoLoginOutcome) -> Option<SecurityRotateStepOutcome> {
    match outcome.status.as_str() {
        "done" | "already_logged_in" => None,
        "cancelled" => Some(SecurityRotateStepOutcome::Cancelled(if outcome.message.is_empty() {
            "用户已取消改密任务".to_string()
        } else {
            outcome.message
        })),
        "terminal_failed" => {
            let reason_code = match outcome.step.as_str() {
                "identity_unverifiable" => "identity_unverifiable",
                "security_change_blocked" => "security_change_blocked",
                "account_disabled" => "account_disabled",
                _ => "security_change_blocked",
            };
            Some(SecurityRotateStepOutcome::TerminalFailed {
                reason_code: reason_code.to_string(),
                message: if outcome.message.is_empty() {
                    format!("Google 拒绝身份验证（{}）", reason_code)
                } else {
                    outcome.message
                },
                is_risk_signal: true,
            })
        }
        "manual_action_needed" => {
            if outcome.step == "browser_not_secure" {
                Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "security_change_blocked".to_string(),
                    message: if outcome.message.is_empty() {
                        "Google 拦截当前浏览器会话（browser_not_secure）".to_string()
                    } else {
                        outcome.message
                    },
                    is_risk_signal: true,
                })
            } else {
                Some(SecurityRotateStepOutcome::Failed {
                    reason_code: if outcome.step.is_empty() {
                        "manual_action_needed".to_string()
                    } else {
                        outcome.step
                    },
                    message: if outcome.message.is_empty() {
                        "身份验证需要人工处理但未能完成".to_string()
                    } else {
                        outcome.message
                    },
                })
            }
        }
        _ => {
            if outcome.step == "identity_unverifiable"
                || outcome.step == "security_change_blocked"
                || outcome.step == "account_disabled"
            {
                return Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: outcome.step,
                    message: outcome.message,
                    is_risk_signal: true,
                });
            }
            if outcome.step == "browser_not_secure" {
                return Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "security_change_blocked".to_string(),
                    message: if outcome.message.is_empty() {
                        "Google 拦截当前浏览器会话（browser_not_secure）".to_string()
                    } else {
                        outcome.message
                    },
                    is_risk_signal: true,
                });
            }
            Some(SecurityRotateStepOutcome::Failed {
                reason_code: if outcome.step.is_empty() {
                    "reauth_failed".to_string()
                } else {
                    outcome.step
                },
                message: if outcome.message.is_empty() {
                    "进入改密页或二次身份验证失败".to_string()
                } else {
                    outcome.message
                },
            })
        }
    }
}

fn is_password_rejection_error(inline_error: &str) -> bool {
    let normalized = inline_error
        .replace(['\u{2018}', '\u{2019}'], "'")
        .to_lowercase();
    const KEYWORDS: &[&str] = &[
        "stronger password",
        "more secure password",
        "used this password",
        "used before",
        "recently used",
        "previously used",
        "don't match",
        "didn't match",
        "at least 8",
        "password is too",
        "choose a different password",
        "try another password",
        "can't start or end with a blank space",
        "can't contain",
        "too common",
        "easy to guess",
        "密码太弱",
        "更强的密码",
        "使用过此密码",
        "曾使用过",
        "不一致",
        "不匹配",
        "至少包含 8 个字符",
        "至少 8 个字符",
        "不能以空格开头",
        "不能以空格结尾",
        "过于常见",
        "太常见",
        "容易被猜到",
        "密碼強度不足",
        "更強的密碼",
        "曾經使用過這個密碼",
        "曾經使用過",
        "不相符",
        "至少包含 8 個字元",
        "開頭或結尾不能有空格",
    ];
    KEYWORDS.iter().any(|kw| normalized.contains(kw))
}

fn is_safe_myaccount_non_password_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    if !lower.contains("://myaccount.google.com") {
        return false;
    }
    const BLOCKED_PATHS: &[&str] = &[
        "/signinoptions/password",
        "/intro",
        "/error",
        "/disabled",
        "/deletedaccount",
        "/notfound",
        "/security-checkup",
        "/signin/rejected",
        "/challenge/",
    ];
    !BLOCKED_PATHS.iter().any(|p| lower.contains(p))
}

fn is_confirmed_password_change_scan(scan: &PasswordPageScan) -> bool {
    if !scan.inline_error.is_empty() && is_password_rejection_error(&scan.inline_error) {
        return false;
    }
    if scan.is_myaccount_non_password
        && !scan.page_busy
        && is_safe_myaccount_non_password_url(&scan.url)
    {
        return true;
    }
    scan.password_inputs.is_empty() && scan.has_success_banner && !scan.page_busy
}

fn is_reauth_signin_required_url(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("accounts.google.com/v3/signin")
        || lower.contains("accounts.google.com/signin")
        || lower.contains("accounts.google.com/servicelogin")
}

/// 辅助包装：执行 `run_google_login_with_takeover`，并在人工接管期间暂停看门狗计费
async fn run_reauth_with_watchdog<FStep, FHuman, FResumed>(
    cdp: &CdpClient,
    target_url: &str,
    creds: &GoogleLoginCredentials,
    sms_service: Option<&SmsService>,
    control: &LoginControl,
    human_timeout: Duration,
    watchdog: &mut ActiveWatchdog,
    on_step: &mut FStep,
    on_human_required: &mut FHuman,
    on_human_resumed: &mut FResumed,
) -> Result<AutoLoginOutcome, String>
where
    FStep: FnMut(&str, &str),
    FHuman: FnMut(HumanTakeoverInfo),
    FResumed: FnMut(&str),
{
    let human_tracker = std::sync::Mutex::new((Duration::ZERO, Option::<Instant>::None));
    let call_started = Instant::now();

    // 暂停外部 watchdog，本次调用结束后只计入非人工等待净耗时
    watchdog.pause();

    let res = run_google_login_with_takeover(
        cdp,
        creds,
        LoginGoal::MyAccountReauth,
        target_url,
        sms_service,
        human_timeout,
        control,
        |step, msg| on_step(step, msg),
        |info| {
            if let Ok(mut guard) = human_tracker.lock() {
                if guard.1.is_none() {
                    guard.1 = Some(Instant::now());
                }
            }
            on_human_required(info);
        },
        |reason| {
            if let Ok(mut guard) = human_tracker.lock() {
                if let Some(started) = guard.1.take() {
                    guard.0 = guard.0.saturating_add(started.elapsed());
                }
            }
            on_human_resumed(reason);
        },
    )
    .await;

    let total_human_elapsed = if let Ok(mut guard) = human_tracker.lock() {
        if let Some(started) = guard.1.take() {
            guard.0 = guard.0.saturating_add(started.elapsed());
        }
        guard.0
    } else {
        Duration::ZERO
    };
    let net_active = call_started.elapsed().saturating_sub(total_human_elapsed);
    watchdog.active_elapsed = watchdog.active_elapsed.saturating_add(net_active);
    watchdog.resume();

    res
}

/// 尝试等待改密页表单出现（2 个可见密码框），自动处理 speedbump 与突发 Reauth
async fn wait_for_password_form<FStep, FHuman, FResumed>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    sms_service: Option<&SmsService>,
    control: &LoginControl,
    human_timeout: Duration,
    watchdog: &mut ActiveWatchdog,
    sudden_reauth_count: &mut usize,
    on_step: &mut FStep,
    on_human_required: &mut FHuman,
    on_human_resumed: &mut FResumed,
) -> Result<Result<PasswordPageScan, SecurityRotateStepOutcome>, String>
where
    FStep: FnMut(&str, &str),
    FHuman: FnMut(HumanTakeoverInfo),
    FResumed: FnMut(&str),
{
    let mut form_wait_elapsed = Duration::ZERO;
    let mut last_scan = PasswordPageScan::default();

    while form_wait_elapsed < FORM_READY_WAIT_LIMIT {
        let iter_started = Instant::now();
        if control.is_cancelled() {
            return Ok(Err(SecurityRotateStepOutcome::Cancelled(
                "用户已取消改密任务".to_string(),
            )));
        }
        if cdp.is_closed() {
            return Ok(Err(SecurityRotateStepOutcome::Failed {
                reason_code: "browser_closed".to_string(),
                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
            }));
        }
        if watchdog.is_expired() {
            return Ok(Err(watchdog_timeout_outcome("等待改密表单就绪")));
        }

        if let Ok(snap) = scan_page_snapshot(cdp).await {
            if let Some(terminal) = check_snapshot_terminal_deadend(&snap) {
                return Ok(Err(terminal));
            }
            if snap.has_speedbump {
                if let Some((sx, sy)) = snap.speedbump_btn_box {
                    on_step("dismiss_speedbump", "检测到 Google 过渡提示页，正在自动继续...");
                    let _ = cdp.click_point(sx, sy).await;
                    sleep(Duration::from_millis(800)).await;
                    form_wait_elapsed = form_wait_elapsed.saturating_add(iter_started.elapsed());
                    continue;
                }
            }
        }

        match scan_password_page(cdp).await {
            Ok(scan) => {
                last_scan = scan.clone();
                if scan.is_accounts_host {
                    if *sudden_reauth_count < MAX_SUDDEN_REAUTH_INTERCEPTS {
                        *sudden_reauth_count += 1;
                        on_step("sudden_reauth", "检测到 Google 二次身份验证跳转，正在自动处理...");
                        let current_url = if scan.url.is_empty() {
                            PASSWORD_CHANGE_URL.to_string()
                        } else {
                            scan.url.clone()
                        };
                        let outcome = run_reauth_with_watchdog(
                            cdp,
                            &current_url,
                            creds,
                            sms_service,
                            control,
                            human_timeout,
                            watchdog,
                            on_step,
                            on_human_required,
                            on_human_resumed,
                        )
                        .await?;
                        if let Some(mapped) = map_reauth_outcome(outcome) {
                            return Ok(Err(mapped));
                        }
                        if watchdog.is_expired() {
                            return Ok(Err(watchdog_timeout_outcome("二次验证后返回改密页")));
                        }
                        // Reauth/人工接管耗时不计入表单等待上限，成功后重置 12s 等待窗口
                        form_wait_elapsed = Duration::ZERO;
                        continue;
                    }
                    return Ok(Err(SecurityRotateStepOutcome::TerminalFailed {
                        reason_code: "unexpected_page".to_string(),
                        message: format!(
                            "多次触发身份验证后仍未到达 Google 改密表单（当前页面：{} | {}）",
                            scan.url, scan.title
                        ),
                        is_risk_signal: false,
                    }));
                }

                if scan.is_chrome_error {
                    break;
                }

                if scan.password_inputs.len() >= 2 && !scan.page_busy {
                    return Ok(Ok(scan));
                }
            }
            Err(_) => {
                // 页面跳转瞬间可能暂时无法执行脚本，短暂重试
            }
        }

        sleep(FORM_POLL_INTERVAL).await;
        form_wait_elapsed = form_wait_elapsed.saturating_add(iter_started.elapsed());
    }

    // 超时后返回最后一次扫描结果（供上层决定是否执行 1 次重载恢复）
    Ok(Err(SecurityRotateStepOutcome::TerminalFailed {
        reason_code: "unexpected_page".to_string(),
        message: format!(
            "未到达 Google 改密表单（当前页面：{} | {}）",
            last_scan.url, last_scan.title
        ),
        is_risk_signal: false,
    }))
}

/// 在已登录目标账号的可见浏览器 CDP 会话上执行 Google 自动改密码（含 Reauth、突发验证拦截、看门狗与提交歧义自校验）
pub async fn rotate_google_password_on_cdp<FStep, FHuman, FResumed>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    new_password: &str,
    sms_service: Option<&SmsService>,
    control: &LoginControl,
    human_timeout: Duration,
    on_step: &mut FStep,
    on_human_required: &mut FHuman,
    on_human_resumed: &mut FResumed,
) -> Result<SecurityRotateStepOutcome, String>
where
    FStep: FnMut(&str, &str),
    FHuman: FnMut(HumanTakeoverInfo),
    FResumed: FnMut(&str),
{
    if control.is_cancelled() {
        return Ok(SecurityRotateStepOutcome::Cancelled(
            "用户已取消改密任务".to_string(),
        ));
    }

    // 校验新密码格式及是否与旧密码相同（严禁打印明文密码）
    if let Err(msg) = validate_custom_password(new_password) {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "invalid_new_password".to_string(),
            message: msg,
        });
    }
    if new_password == creds.password {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "password_same_as_old".to_string(),
            message: "新密码不能与当前密码相同，请更换自定义密码".to_string(),
        });
    }

    if cdp.is_closed() {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "browser_closed".to_string(),
            message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
        });
    }

    let mut watchdog = ActiveWatchdog::new(ACTIVE_WATCHDOG_LIMIT);
    let mut sudden_reauth_count: usize = 0;

    // 阶段 1：通过 MyAccountReauth 进入 Google 改密页（含自动二次验证与人机接管）
    on_step("enter_password_page", "正在打开 Google 改密页面并校验身份...");
    let initial_reauth = run_reauth_with_watchdog(
        cdp,
        PASSWORD_CHANGE_URL,
        creds,
        sms_service,
        control,
        human_timeout,
        &mut watchdog,
        on_step,
        on_human_required,
        on_human_resumed,
    )
    .await?;

    if let Some(mapped) = map_reauth_outcome(initial_reauth) {
        return Ok(mapped);
    }
    if watchdog.is_expired() {
        return Ok(watchdog_timeout_outcome("进入改密页"));
    }

    // 阶段 2：等待改密双输入框就绪，非预期页 / 白屏 / chrome-error 最多执行 1 次重载恢复
    on_step("scan_password_form", "正在定位 Google 改密表单...");
    let mut form_scan = None;
    for attempt in 0..=MAX_RELOAD_RECOVERIES {
        match wait_for_password_form(
            cdp,
            creds,
            sms_service,
            control,
            human_timeout,
            &mut watchdog,
            &mut sudden_reauth_count,
            on_step,
            on_human_required,
            on_human_resumed,
        )
        .await?
        {
            Ok(scan) => {
                form_scan = Some(scan);
                break;
            }
            Err(SecurityRotateStepOutcome::TerminalFailed {
                reason_code,
                message,
                is_risk_signal,
            }) if reason_code == "unexpected_page" && attempt < MAX_RELOAD_RECOVERIES => {
                on_step(
                    "reload_password_page",
                    "未检测到改密表单，正在重新导航并重试一次...",
                );
                let _ = cdp
                    .send_with_timeout(
                        "Page.navigate",
                        json!({ "url": PASSWORD_CHANGE_URL }),
                        Duration::from_secs(12),
                    )
                    .await;
                sleep(Duration::from_millis(800)).await;

                let retry_reauth = run_reauth_with_watchdog(
                    cdp,
                    PASSWORD_CHANGE_URL,
                    creds,
                    sms_service,
                    control,
                    human_timeout,
                    &mut watchdog,
                    on_step,
                    on_human_required,
                    on_human_resumed,
                )
                .await?;
                if let Some(mapped) = map_reauth_outcome(retry_reauth) {
                    return Ok(mapped);
                }
                if watchdog.is_expired() {
                    return Ok(watchdog_timeout_outcome("重载改密页"));
                }
                let _ = (message, is_risk_signal);
            }
            Err(other) => return Ok(other),
        }
    }

    let form_scan = match form_scan {
        Some(s) => s,
        None => {
            let latest = scan_password_page(cdp).await.unwrap_or_default();
            return Ok(SecurityRotateStepOutcome::TerminalFailed {
                reason_code: "unexpected_page".to_string(),
                message: format!(
                    "未到达 Google 改密表单（当前页面：{} | {}）",
                    latest.url, latest.title
                ),
                is_risk_signal: false,
            });
        }
    };

    if control.is_cancelled() {
        return Ok(SecurityRotateStepOutcome::Cancelled(
            "用户已取消改密任务".to_string(),
        ));
    }
    if watchdog.is_expired() {
        return Ok(watchdog_timeout_outcome("准备填写新密码"));
    }

    // 阶段 3：填写新密码框与确认密码框，并做长度与一致性二次校验（严禁泄露明文）
    on_step("fill_new_password", "正在填写新密码并核验双框一致...");
    let box0 = &form_scan.password_inputs[0];
    let filled0 = cdp
        .fill_input_without_submit(VISIBLE_PWD_INPUT_0_JS, new_password, box0.x, box0.y)
        .await
        .map_err(|_| "填写新密码输入框失败（CDP 通信异常或输入框已消失）".to_string())?;
    if !filled0 {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "fill_password_failed".to_string(),
            message: "未能向第一个新密码输入框写入内容".to_string(),
        });
    }

    sleep(Duration::from_millis(160)).await;

    let box1 = &form_scan.password_inputs[1];
    let filled1 = cdp
        .fill_input_without_submit(VISIBLE_PWD_INPUT_1_JS, new_password, box1.x, box1.y)
        .await
        .map_err(|_| "填写确认新密码输入框失败（CDP 通信异常或输入框已消失）".to_string())?;
    if !filled1 {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "fill_password_failed".to_string(),
            message: "未能向第二个确认密码输入框写入内容".to_string(),
        });
    }

    sleep(Duration::from_millis(120)).await;

    // JS 长度与双框一致性校验（以 UTF-16 code units 对比 JS String.length）
    let expected_utf16_len = new_password.encode_utf16().count();
    let pair_val = cdp
        .eval_json(VERIFY_PWD_PAIR_JS)
        .await
        .map_err(|e| format!("校验改密双框输入状态失败: {}", e))?;
    let pair_check: FilledPairCheck = serde_json::from_value(pair_val)
        .map_err(|e| format!("解析改密双框校验结果失败: {}", e))?;

    if pair_check.count < 2
        || !pair_check.equal
        || pair_check.first_len != expected_utf16_len
        || pair_check.second_len != expected_utf16_len
    {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "password_fill_mismatch".to_string(),
            message: format!(
                "双密码框写入校验未通过（检测到 {} 个框，长度 {} / {}，期望 {}）",
                pair_check.count, pair_check.first_len, pair_check.second_len, expected_utf16_len
            ),
        });
    }

    if control.is_cancelled() {
        return Ok(SecurityRotateStepOutcome::Cancelled(
            "用户已取消改密任务".to_string(),
        ));
    }
    if watchdog.is_expired() {
        return Ok(watchdog_timeout_outcome("提交新密码前"));
    }

    // 阶段 4：滚动提交按钮入视口并重新测量坐标 -> 视口内坐标点击，否则或无反应时 JS 兜底点击
    on_step("submit_new_password", "正在提交更改密码请求...");
    let latest_before_click = scan_password_page(cdp).await.unwrap_or(form_scan);
    let url_before_click = latest_before_click.url.clone();
    let mut submitted = false;
    let mut used_coord_click = false;

    let initial_measure = scroll_and_measure_submit_btn(cdp).await;
    if initial_measure.found {
        sleep(Duration::from_millis(120)).await;
        let remeasured = scroll_and_measure_submit_btn(cdp).await;
        if remeasured.found
            && remeasured.in_viewport
            && cdp.click_point(remeasured.x, remeasured.y).await.is_ok()
        {
            submitted = true;
            used_coord_click = true;
        }
    }
    if !submitted {
        let clicked = cdp
            .eval_string(CLICK_SUBMIT_BTN_JS, false)
            .await
            .unwrap_or_default();
        if clicked == "clicked" {
            submitted = true;
        }
    }
    if !submitted {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "submit_button_not_found".to_string(),
            message: "未在改密页面找到可点击的「更改密码」提交按钮".to_string(),
        });
    }

    // 阶段 5：提交后 15 秒多信号确认（绝不早写、绝不误写）
    on_step("confirm_password_change", "已提交新密码，正在等待 Google 确认生效...");
    let confirm_started = Instant::now();
    let mut last_url = url_before_click.clone();
    let mut post_submit_reauth_triggered = false;
    let mut saw_post_submit_reaction = false;
    let mut js_fallback_reclicked = false;

    while confirm_started.elapsed() < SUBMIT_CONFIRM_TIMEOUT {
        if control.is_cancelled() {
            // 已点击提交，不可直接判定原密码仍有效，按歧义保全候选密码
            return Ok(SecurityRotateStepOutcome::Ambiguous {
                candidate_value: new_password.to_string(),
                reason: "已在点击提交更改密码后收到取消指令，结果尚未确认，为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志".to_string(),
            });
        }
        if cdp.is_closed() {
            return Ok(SecurityRotateStepOutcome::Ambiguous {
                candidate_value: new_password.to_string(),
                reason: "提交更改密码后浏览器连接中断，无法确认是否生效，为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志".to_string(),
            });
        }
        if watchdog.is_expired() {
            return Ok(SecurityRotateStepOutcome::Ambiguous {
                candidate_value: new_password.to_string(),
                reason: format!(
                    "提交更改密码后触发看门狗超时（当前页面：{}），无法确认是否生效，候选新密码已备份至恢复日志",
                    last_url
                ),
            });
        }

        if let Ok(snap) = scan_page_snapshot(cdp).await {
            if !snap.url.is_empty() {
                last_url = snap.url.clone();
            }
            if let Some(terminal) = check_snapshot_terminal_deadend(&snap) {
                return Ok(terminal);
            }
            if !snap.inline_error.is_empty() && is_password_rejection_error(&snap.inline_error) {
                return Ok(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "password_rejected".to_string(),
                    message: format!("Google 拒绝了新密码：{}", snap.inline_error),
                    is_risk_signal: false,
                });
            }
        }

        if let Ok(scan) = scan_password_page(cdp).await {
            if !scan.url.is_empty() {
                last_url = scan.url.clone();
            }

            // 明确错误（密码被拒绝）
            if !scan.inline_error.is_empty() && is_password_rejection_error(&scan.inline_error) {
                return Ok(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "password_rejected".to_string(),
                    message: format!("Google 拒绝了新密码：{}", scan.inline_error),
                    is_risk_signal: false,
                });
            }

            // 明确成功信号（离开改密页落地安全页且无报错且 !page_busy，或双框消失且有明确成功文案）
            if is_confirmed_password_change_scan(&scan) {
                return Ok(SecurityRotateStepOutcome::Confirmed {
                    value: new_password.to_string(),
                    detail: "Google 已确认密码修改生效".to_string(),
                });
            }

            // 记录页面是否对提交点击产生了任何反应
            if scan.page_busy
                || (!scan.url.is_empty() && scan.url != url_before_click)
                || !scan.inline_error.is_empty()
                || scan.password_inputs.len() < 2
            {
                saw_post_submit_reaction = true;
            }

            // 坐标点击后 1.2s 页面无任何反应（无 page_busy、无 URL 变化、无报错、双框仍在），自动补发一次 JS 兜底点击（最多 1 次）
            if used_coord_click
                && !js_fallback_reclicked
                && !saw_post_submit_reaction
                && confirm_started.elapsed() >= Duration::from_millis(1200)
                && !scan.page_busy
                && scan.url == url_before_click
                && scan.inline_error.is_empty()
                && scan.password_inputs.len() >= 2
            {
                js_fallback_reclicked = true;
                let _ = cdp.eval_string(CLICK_SUBMIT_BTN_JS, false).await;
            }

            // 提交后突发跳转 accounts.google.com
            if scan.is_accounts_host {
                // 若跳回重新登录页，可能是改密已生效使旧会话失效，也可能是二次验证；
                // 严禁直接误覆盖，先谨慎判断：如仍未超突发 Reauth 上限且非纯登录失效提示，尝试 MyAccountReauth
                if is_reauth_signin_required_url(&scan.url) {
                    if scan.has_success_banner {
                        return Ok(SecurityRotateStepOutcome::Confirmed {
                            value: new_password.to_string(),
                            detail: "Google 已确认密码修改生效".to_string(),
                        });
                    }
                    // 改密提交后被踢回登录页时，旧密码可能已失效导致 Reauth 用旧密码报错；
                    // 为防止误写或误判失败，返回 Ambiguous 写入恢复日志由用户核验
                    return Ok(SecurityRotateStepOutcome::Ambiguous {
                        candidate_value: new_password.to_string(),
                        reason: format!(
                            "提交更改密码后页面跳转到 Google 登录页（{}），可能密码已变更并使旧会话失效或触发二次验证，为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志",
                            scan.url
                        ),
                    });
                }

                if !post_submit_reauth_triggered
                    && sudden_reauth_count < MAX_SUDDEN_REAUTH_INTERCEPTS
                {
                    post_submit_reauth_triggered = true;
                    sudden_reauth_count += 1;
                    on_step(
                        "post_submit_reauth",
                        "提交后触发 Google 二次身份验证，正在自动处理...",
                    );
                    let reauth_res = run_reauth_with_watchdog(
                        cdp,
                        &scan.url,
                        creds,
                        sms_service,
                        control,
                        human_timeout,
                        &mut watchdog,
                        on_step,
                        on_human_required,
                        on_human_resumed,
                    )
                    .await?;
                    if let Some(mapped) = map_reauth_outcome(reauth_res) {
                        return Ok(match mapped {
                            SecurityRotateStepOutcome::TerminalFailed {
                                reason_code,
                                message,
                                is_risk_signal,
                            } => SecurityRotateStepOutcome::TerminalFailed {
                                reason_code,
                                message,
                                is_risk_signal,
                            },
                            _ => SecurityRotateStepOutcome::Ambiguous {
                                candidate_value: new_password.to_string(),
                                reason: format!(
                                    "提交更改密码后触发二次验证且未能完成确认（当前页面：{}），为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志",
                                    last_url
                                ),
                            },
                        });
                    }
                    continue;
                }
            }
        }

        sleep(SUBMIT_POLL_INTERVAL).await;
    }

    // 阶段 6：15 秒结束后的轻量自校验（必须先查风控死胡同并严格校验 !page_busy 与收窄后的安全页状态）
    if let Ok(snap) = scan_page_snapshot(cdp).await {
        if !snap.url.is_empty() {
            last_url = snap.url.clone();
        }
        if let Some(terminal) = check_snapshot_terminal_deadend(&snap) {
            return Ok(terminal);
        }
        if !snap.inline_error.is_empty() && is_password_rejection_error(&snap.inline_error) {
            return Ok(SecurityRotateStepOutcome::TerminalFailed {
                reason_code: "password_rejected".to_string(),
                message: format!("Google 拒绝了新密码：{}", snap.inline_error),
                is_risk_signal: false,
            });
        }
    }

    if let Ok(final_scan) = scan_password_page(cdp).await {
        if !final_scan.url.is_empty() {
            last_url = final_scan.url.clone();
        }
        if !final_scan.inline_error.is_empty()
            && is_password_rejection_error(&final_scan.inline_error)
        {
            return Ok(SecurityRotateStepOutcome::TerminalFailed {
                reason_code: "password_rejected".to_string(),
                message: format!("Google 拒绝了新密码：{}", final_scan.inline_error),
                is_risk_signal: false,
            });
        }
        if is_confirmed_password_change_scan(&final_scan) {
            return Ok(SecurityRotateStepOutcome::Confirmed {
                value: new_password.to_string(),
                detail: "Google 已确认密码修改生效".to_string(),
            });
        }
    }

    Ok(SecurityRotateStepOutcome::Ambiguous {
        candidate_value: new_password.to_string(),
        reason: format!(
            "已点击更改密码但未能确认页面生效（当前页面：{}），为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志",
            last_url
        ),
    })
}
