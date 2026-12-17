//! Google Authenticator 2FA 密钥自动换绑 / 新增状态机引擎
//!
//! 职责：
//! - 在已登录目标账号的可见浏览器 CDP 会话上自动访问
//!   `https://myaccount.google.com/two-step-verification/authenticator`，
//!   完成入口及步骤间突发 Reauth、弹窗操作、Base32 密钥抓取、跨周期防抖 6 位验证码校验与结果判定。
//! - 严格遵循「先确认后落库」：
//!   - 仅当 Google 页面确认新密钥已生效（弹窗关闭 / 出现 `Done` / 出现生效提示且无错误）才返回 `Confirmed`；
//!   - 若提交 6 位验证码后无法确认页面完成状态，返回 `Ambiguous { candidate_value, reason }` 交由上层保留恢复记录而不盲目覆写旧密钥；
//!   - 全程绝不在日志或报错字符串中输出完整 2FA 密钥。

#![allow(dead_code)]

use std::time::{Duration, Instant};

use serde_json::json;
use tokio::time::sleep;

use crate::cdp::CdpClient;
use crate::google_auto_login::{
    run_google_login_with_takeover, scan_page_snapshot, wait_for_custom_human_action,
    AutoLoginOutcome, GoogleLoginCredentials, HumanTakeoverInfo, HumanWaitOutcome, LoginControl,
    LoginGoal,
};
use crate::security_rotate_password::SecurityRotateStepOutcome;
use crate::sms::SmsService;
use crate::totp::{generate_totp, normalize_secret};

const AUTHENTICATOR_URL: &str = "https://myaccount.google.com/two-step-verification/authenticator";
const AUTO_DEADLINE: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const VERIFY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(12);
const STAGE_LOCAL_TIMEOUT: Duration = Duration::from_secs(20);
const CLICK_SETTLE_DELAY: Duration = Duration::from_millis(450);
const CONFIRM_CLOSE_STABLE_DELAY: Duration = Duration::from_millis(1200);
const MAX_MIDFLOW_REAUTHS: usize = 2;
const MAX_UNKNOWN_RELOADS: usize = 1;
const TOTP_FLIP_GUARD_REMAINING_SECS: u32 = 5;

const SCAN_AUTHENTICATOR_PAGE_JS: &str = r##"(() => {
  function isShown(el) {
    if (!el) return false;
    if (el.disabled) return false;
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('aria-disabled') === 'true')) {
      return false;
    }
    if (el.closest && el.closest('[aria-hidden="true"]')) return false;
    const style = window.getComputedStyle(el);
    if (!style) return false;
    if (style.display === 'none' || style.visibility === 'hidden') return false;
    if (parseFloat(style.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    if (r.width < 6 || r.height < 6) return false;
    if (r.right < -4 || r.bottom < -4) return false;
    return true;
  }

  function centerOf(el) {
    const r = el.getBoundingClientRect();
    return [Math.round(r.left + r.width / 2), Math.round(r.top + r.height / 2)];
  }

  function normText(s) {
    return String(s || '').replace(/[\u2018\u2019\u2032`]/g, "'").replace(/\s+/g, ' ').trim();
  }

  function clickTargetOf(el) {
    if (!el) return null;
    const interactive = el.closest
      ? el.closest('button, a, [role="button"], [role="link"], [tabindex]')
      : null;
    if (interactive && isShown(interactive)) return interactive;
    return el;
  }

  function findButtonByPatterns(root, exactList, includesList) {
    const scope = root || document;
    const interactiveSelector = 'button, a, [role="button"], [role="link"]';

    // 第 1 轮：优先扫描真实交互元素，避免外层容器 div 抢先命中
    const interactiveNodes = Array.from(scope.querySelectorAll(interactiveSelector));
    let interactiveFallback = null;
    for (const el of interactiveNodes) {
      if (!isShown(el)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const target = clickTargetOf(el);
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) {
        return { x: centerOf(target)[0], y: centerOf(target)[1], text: raw };
      }
      if (!interactiveFallback && includesList.some((p) => low.includes(p))) {
        interactiveFallback = { x: centerOf(target)[0], y: centerOf(target)[1], text: raw };
      }
    }
    if (interactiveFallback) return interactiveFallback;

    // 第 2 轮：仅当第 1 轮零命中时兜底扫描 span / div，跳过包裹交互子元素的容器
    const fallbackNodes = Array.from(scope.querySelectorAll('span, div'));
    let fallback = null;
    for (const el of fallbackNodes) {
      if (!isShown(el)) continue;
      if (el.querySelector && el.querySelector(interactiveSelector)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const interactiveAncestor = el.closest ? el.closest(interactiveSelector) : null;
      const target = (interactiveAncestor && isShown(interactiveAncestor)) ? interactiveAncestor : el;
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) {
        return { x: centerOf(target)[0], y: centerOf(target)[1], text: raw };
      }
      if (!fallback && includesList.some((p) => low.includes(p))) {
        const isInteractive = target.matches && target.matches(interactiveSelector);
        if (isInteractive || raw.length <= 48) {
          fallback = { x: centerOf(target)[0], y: centerOf(target)[1], text: raw };
        }
      }
    }
    return fallback;
  }

  const url = String(window.location.href || '');
  const title = String(document.title || '');
  const readyState = String(document.readyState || '');
  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = normText(bodyText).toLowerCase();

  // 查找可见的最上层模态弹窗
  const dialogNodes = Array.from(document.querySelectorAll('div[role="dialog"], [role="dialog"], [aria-modal="true"]'))
    .filter((d) => {
      if (!isShown(d)) return false;
      const r = d.getBoundingClientRect();
      return r.width >= 180 && r.height >= 120;
    });
  const activeDialog = dialogNodes.length > 0 ? dialogNodes[dialogNodes.length - 1] : null;
  const hasDialog = Boolean(activeDialog);
  const dialogText = activeDialog ? String(activeDialog.innerText || activeDialog.textContent || '') : '';
  const dialogLower = normText(dialogText).toLowerCase();

  // 无弹窗时的入口操作按钮：优先 Change authenticator app，其次 Set up / Add authenticator
  let actionBtn = null;
  let actionKind = '';
  if (!hasDialog) {
    const changeBtn = findButtonByPatterns(
      document,
      [
        'change authenticator app',
        '更改身份验证器应用',
        '變更驗證器應用程式',
        '变更验证器应用'
      ],
      [
        'change authenticator app',
        'change authenticator',
        '更改身份验证器应用',
        '更改身份验证器',
        '變更驗證器應用程式',
        '變更驗證器',
        '更换身份验证器'
      ]
    );
    if (changeBtn) {
      actionBtn = changeBtn;
      actionKind = 'change';
    } else {
      const setupBtn = findButtonByPatterns(
        document,
        [
          'set up authenticator',
          'set up authenticator app',
          'add authenticator',
          'add authenticator app',
          '设置身份验证器',
          '设置身份验证器应用',
          '設定驗證器',
          '設定驗證器應用程式',
          '添加身份验证器',
          '添加身份验证器应用',
          '新增驗證器',
          '新增驗證器應用程式'
        ],
        [
          'set up authenticator',
          'add authenticator',
          '设置身份验证器',
          '設定驗證器',
          '添加身份验证器',
          '新增驗證器'
        ]
      );
      if (setupBtn) {
        actionBtn = setupBtn;
        actionKind = 'setup';
      }
    }
  }

  // 页面未出现 Change / Set up 按钮时，检测是否需要开启两步验证
  const needsTurnOn2sv = !hasDialog && !actionBtn && (
    bodyLower.includes('turn on 2-step verification')
    || bodyLower.includes('turn on 2sv')
    || bodyLower.includes('开启两步验证')
    || bodyLower.includes('启用两步验证')
    || bodyLower.includes('開啟兩步驟驗證')
    || bodyLower.includes('啟用兩步驟驗證')
    || (bodyLower.includes('2-step verification') && bodyLower.includes('get started'))
    || (bodyLower.includes('两步验证') && bodyLower.includes('开始使用'))
    || (bodyLower.includes('兩步驟驗證') && bodyLower.includes('開始使用'))
  );

  // 弹窗内按钮与控件扫描
  let cantScanBtn = null;
  let nextBtn = null;
  let verifyBtn = null;
  let doneBtn = null;
  let codeInputBox = null;
  const keyCandidates = [];
  let dialogError = '';

  if (activeDialog) {
    cantScanBtn = findButtonByPatterns(
      activeDialog,
      [
        "can't scan it?",
        "can't scan it",
        'enter a setup key',
        'enter setup key',
        '手动输入',
        '手動輸入',
        '无法扫描？',
        '无法扫描',
        '无法扫描二维码？',
        '无法扫描二维码',
        '無法掃描？',
        '無法掃描',
        '無法掃描條碼？',
        '無法掃描條碼'
      ],
      [
        "can't scan it",
        'cant scan it',
        'enter a setup key',
        'enter setup key',
        '手动输入',
        '手動輸入',
        '无法扫描',
        '無法掃描'
      ]
    );

    nextBtn = findButtonByPatterns(
      activeDialog,
      ['next', 'continue', '下一步', '继续', '繼續'],
      []
    );

    verifyBtn = findButtonByPatterns(
      activeDialog,
      ['verify', '验证', '驗證'],
      []
    );

    // 严格仅匹配明确成功确认按钮，绝不匹配 Close / 关闭（避免右上角关闭按钮误判为 Confirmed）
    doneBtn = findButtonByPatterns(
      activeDialog,
      ['done', '完成', 'ok', '确定', '確定'],
      []
    );

    // 弹窗内可见 6 位码输入框
    const inputSels = [
      'input[autocomplete="one-time-code"]',
      'input[inputmode="numeric"]',
      'input[type="tel"]',
      'input[type="text"]',
      'input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]):not([type="password"]):not([type="button"]):not([type="submit"])'
    ];
    for (const sel of inputSels) {
      let inputs = [];
      try { inputs = Array.from(activeDialog.querySelectorAll(sel)); } catch (_) { continue; }
      for (const inp of inputs) {
        if (!isShown(inp)) continue;
        if (inp.getAttribute && inp.getAttribute('tabindex') === '-1') continue;
        const pt = centerOf(inp);
        codeInputBox = { x: pt[0], y: pt[1], value: String(inp.value || '') };
        break;
      }
      if (codeInputBox) break;
    }

    // 采集弹窗内可能的 Base32 密钥候选（优先 strong/b/code/pre/粗体，其次叶子 span/div/p）
    const seen = new Set();
    const base32LikeRe = /^[A-Za-z2-7=\-\s]{14,96}$/;
    const pushCandidate = (rawText) => {
      const t = String(rawText || '').replace(/\u00a0/g, ' ').replace(/\s+/g, ' ').trim();
      if (t.length < 14 || t.length > 96) return;
      if (!t.toLowerCase().includes('otpauth://') && !base32LikeRe.test(t)) return;
      if (!seen.has(t)) {
        seen.add(t);
        keyCandidates.push(t);
      }
    };

    const priorityNodes = Array.from(
      activeDialog.querySelectorAll('strong, b, code, pre, [style*="font-weight"]')
    );
    for (const node of priorityNodes) {
      if (!isShown(node)) continue;
      pushCandidate(node.innerText || node.textContent || '');
    }

    const secondaryNodes = Array.from(activeDialog.querySelectorAll('span, div, p, li'));
    for (const node of secondaryNodes) {
      if (!isShown(node)) continue;
      // 跳过包含大量子元素的容器节点，仅采集叶子或短文本节点
      if (node.children && node.children.length > 2) continue;
      const st = window.getComputedStyle(node);
      const fw = st ? parseInt(st.fontWeight || '400', 10) : 400;
      const ff = st ? String(st.fontFamily || '').toLowerCase() : '';
      const txt = node.innerText || node.textContent || '';
      if (fw >= 600 || ff.includes('mono') || ff.includes('courier') || txt.trim().length <= 64) {
        pushCandidate(txt);
      }
    }

    // 弹窗内错误提示
    const errParts = [];
    const errSels = ['[role="alert"]', '[aria-live="assertive"]', '.o6cuMc', '.OyEIQ', '.Ekjuhf', '[jsname="B34EJ"]'];
    for (const sel of errSels) {
      let nodes = [];
      try { nodes = Array.from(activeDialog.querySelectorAll(sel)); } catch (_) { continue; }
      for (const el of nodes) {
        if (!isShown(el)) continue;
        const t = normText(el.innerText || el.textContent || '');
        if (t && t.length <= 240 && !errParts.includes(t)) {
          errParts.push(t);
        }
      }
    }
    if (errParts.length === 0) {
      const errorKeywords = [
        'wrong code',
        'invalid code',
        'incorrect code',
        'try again',
        'code is invalid',
        '验证码错误',
        '验证码不正确',
        '验证码无效',
        '驗證碼錯誤',
        '驗證碼不正確',
        '驗證碼無效',
        '不正确',
        '不正確',
        '请重试',
        '請重試'
      ];
      if (errorKeywords.some((kw) => dialogLower.includes(kw))) {
        const lines = dialogText.split(/\r?\n/).map(normText).filter(Boolean);
        for (const ln of lines) {
          const lnLow = ln.toLowerCase();
          if (errorKeywords.some((kw) => lnLow.includes(kw))) {
            errParts.push(ln.slice(0, 200));
            break;
          }
        }
      }
    }
    dialogError = errParts.join(' | ').slice(0, 300);
  }

  // 拆分弹窗内与页面级生效提示，避免页面背景旧的 "Changed just now" 污染当前验证弹窗判断
  const successPhrases = [
    'authenticator app changed',
    'authenticator added',
    'authenticator app added',
    'authenticator app set up',
    'authenticator has been set up',
    'changed just now',
    'added just now',
    '身份验证器应用已更改',
    '已更改身份验证器应用',
    '已添加身份验证器',
    '已设置身份验证器',
    '已變更驗證器',
    '已新增驗證器',
    '已設定驗證器',
    '刚刚添加',
    '刚刚更改',
    '剛剛新增',
    '剛剛變更'
  ];
  const dialogSuccessToast = Boolean(activeDialog) && successPhrases.some((p) => dialogLower.includes(p));
  const pageSuccessToast = successPhrases.some((p) => bodyLower.includes(p));

  const hasSecurityDelayHint = bodyLower.includes("there's a security delay")
    || bodyLower.includes('security delay before you can use a new authenticator')
    || bodyLower.includes('安全延迟')
    || bodyLower.includes('安全延遲');

  const hasInvalidLinkOrError = url.toLowerCase().startsWith('chrome-error://')
    || url.toLowerCase() === 'about:blank'
    || bodyLower.includes('something went wrong')
    || bodyLower.includes('出了点问题')
    || bodyLower.includes('發生錯誤');

  return {
    url,
    title,
    readyState,
    hasDialog,
    dialogText: dialogText.slice(0, 4000),
    actionBtn,
    actionKind,
    needsTurnOn2sv,
    cantScanBtn,
    keyCandidates: keyCandidates.slice(0, 40),
    nextBtn,
    codeInputBox,
    verifyBtn,
    doneBtn,
    dialogError,
    dialogSuccessToast,
    pageSuccessToast,
    hasSecurityDelayHint,
    hasInvalidLinkOrError
  };
})()"##;

const DIALOG_CODE_INPUT_SELECTOR_JS: &str = r##"(() => {
  const isShown = (el) => {
    if (!el || el.disabled) return false;
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('aria-disabled') === 'true')) return false;
    if (el.closest && el.closest('[aria-hidden="true"]')) return false;
    const st = getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 10 && r.height >= 10;
  };
  const dialogs = Array.from(document.querySelectorAll('div[role="dialog"], [role="dialog"], [aria-modal="true"]'))
    .filter((d) => isShown(d) && d.getBoundingClientRect().width >= 180);
  const root = dialogs.length > 0 ? dialogs[dialogs.length - 1] : document;
  const sels = [
    'input[autocomplete="one-time-code"]',
    'input[inputmode="numeric"]',
    'input[type="tel"]',
    'input[type="text"]',
    'input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]):not([type="password"]):not([type="button"]):not([type="submit"])'
  ];
  for (const s of sels) {
    let nodes = [];
    try { nodes = Array.from(root.querySelectorAll(s)); } catch (_) { continue; }
    for (const el of nodes) {
      if (el.getAttribute && el.getAttribute('tabindex') === '-1') continue;
      if (isShown(el)) return el;
    }
  }
  return null;
})()"##;

#[derive(Debug, Clone)]
struct PointBtn {
    x: f64,
    y: f64,
    text: String,
}

#[derive(Debug, Clone, Default)]
struct AuthenticatorPageState {
    url: String,
    title: String,
    ready_state: String,
    has_dialog: bool,
    dialog_text: String,
    action_btn: Option<PointBtn>,
    action_kind: String,
    needs_turn_on_2sv: bool,
    cant_scan_btn: Option<PointBtn>,
    key_candidates: Vec<String>,
    next_btn: Option<PointBtn>,
    code_input_box: Option<(f64, f64)>,
    verify_btn: Option<PointBtn>,
    done_btn: Option<PointBtn>,
    dialog_error: String,
    dialog_success_toast: bool,
    page_success_toast: bool,
    has_security_delay_hint: bool,
    has_invalid_link_or_error: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TotpRotateStage {
    OpenDialog,
    RevealKey,
    ExtractAndNext,
    FillAndVerify,
    ConfirmDone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TotpButtonKind {
    Action,
    CantScan,
    Next,
    Verify,
    Done,
}

const SETUP_KEY_UI_BLACKLIST_WORDS: &[&str] = &[
    "step",
    "verification",
    "verify",
    "enter",
    "digit",
    "code",
    "make",
    "sure",
    "time",
    "based",
    "select",
    "selected",
    "finish",
    "authenticator",
    "google",
    "account",
    "email",
    "address",
    "space",
    "spaces",
    "matter",
    "setup",
    "secret",
    "scan",
    "camera",
    "phone",
    "device",
    "cancel",
    "next",
    "back",
    "change",
    "continue",
    "confirm",
    "added",
    "changed",
    "security",
    "delay",
    "install",
    "download",
    "store",
    "tap",
    "mode",
    "will",
    "work",
    "this",
    "your",
    "with",
    "from",
    "that",
    "have",
    "been",
    "into",
];

/// 判断字符是否属于 RFC 4648 Base32 字符集（允许大小写与填充符 `=`）
fn is_base32_char(ch: char) -> bool {
    matches!(ch.to_ascii_uppercase(), 'A'..='Z' | '2'..='7' | '=')
}

/// 统计文本按非字母数字分词后命中常见英文 UI/说明词的数量（大小写无关）
fn count_ui_blacklist_words(text: &str) -> usize {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|word| {
            let low = word.to_ascii_lowercase();
            SETUP_KEY_UI_BLACKLIST_WORDS.contains(&low.as_str())
        })
        .count()
}

/// 要求候选片段中所有 ASCII 字母大小写一致（全大写或全小写，或无字母），拒绝 `"Make sure Time code"` 这类混合大小写短语
fn has_consistent_ascii_case(text: &str) -> bool {
    let mut has_upper = false;
    let mut has_lower = false;
    for ch in text.chars() {
        if ch.is_ascii_uppercase() {
            has_upper = true;
        } else if ch.is_ascii_lowercase() {
            has_lower = true;
        }
        if has_upper && has_lower {
            return false;
        }
    }
    true
}

/// 检查字符串是否包含 `otpauth://`（忽略大小写），若是则裁剪出以 `otpauth://` 开头的那段 URI
fn extract_otpauth_uri_slice(raw: &str) -> Option<&str> {
    let low = raw.to_ascii_lowercase();
    let idx = low.find("otpauth://")?;
    let tail = raw[idx..].trim();
    let uri = tail.split_whitespace().next().unwrap_or(tail);
    if uri.len() > 10 {
        Some(uri)
    } else {
        None
    }
}

/// 评估单段候选文本的密钥可信度；返回 `Some((priority, normalized_secret))`
///
/// 规则：
/// - 若包含 `otpauth://`（忽略大小写），直接交给 `totp::normalize_secret` 校验并返回最高优先级（5）；
/// - 拒绝包含任意常见英文 UI/说明词的句子（大小写无关、按非字母数字分词检查）；
/// - 严禁把带 `-` 的多词短语或任意非 4 字符分组的多词句子当密钥：
///   - 形态 A（Google 标准 4 字符分组 Base32，优先级 4/3）：按空白切分 `tokens.len() >= 4`，
///     前 `n-1` 组长度恰为 4、末尾组长度 `2..=4`（不含 `-`），去空格与末尾 `=` 后长度 `16..=64`，
///     全为合法 Base32 字符且字母大小写一致；含 `2..=7` 给优先级 4，否则给优先级 3；
///   - 形态 B（无空白、无连字符的连续单 token Base32，优先级 3/2）：整段不含任何空白与 `-`，
///     去除尾部 `=` 后全为 Base32 字符，长度 `16..=64`，大小写一致，且未命中英文词黑名单；
///     含 `2..=7` 给优先级 3，否则给优先级 2；
/// - 最终必须通过 `crate::totp::normalize_secret` 校验。
fn score_and_validate_setup_key_segment(raw: &str) -> Option<(u8, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 最高优先级：otpauth:// URI 直接提取并校验
    if let Some(uri) = extract_otpauth_uri_slice(trimmed) {
        let normalized = normalize_secret(uri).ok()?;
        if (16..=64).contains(&normalized.len()) {
            return Some((5, normalized));
        }
        return None;
    }

    // 形态 A/B 均严禁连字符 '-'
    if trimmed.contains('-') {
        return None;
    }

    // 仅允许 Base32 字符与空白；遇到标点/非 ASCII/0/1/8/9 直接淘汰
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        if !is_base32_char(ch) {
            return None;
        }
    }

    // 必须大小写一致（全大写或全小写）
    if !has_consistent_ascii_case(trimmed) {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }

    let mut is_valid_shape_a = false;
    let mut is_valid_shape_b = false;

    if tokens.len() >= 4 {
        // 形态 A：Google 标准 4 字符分组 Base32（前 n-1 组恰为 4 字符，末尾组允许 2..=4 且尾部允许 '=' 填充）
        let all_valid_groups = tokens.iter().enumerate().all(|(idx, tok)| {
            let is_last = idx + 1 == tokens.len();
            if !is_last {
                tok.len() == 4 && !tok.contains('=')
            } else {
                let no_pad = tok.trim_end_matches('=');
                !no_pad.contains('=') && (2..=4).contains(&no_pad.len()) && tok.len() <= 4
            }
        });
        if all_valid_groups {
            is_valid_shape_a = true;
        }
    } else if tokens.len() == 1 {
        // 形态 B：无空白、无连字符的连续单 token Base32（允许尾部 '=' 填充）
        let tok = tokens[0];
        let no_pad = tok.trim_end_matches('=');
        if !no_pad.contains('=') && no_pad.chars().all(|c| is_base32_char(c) && c != '=') {
            is_valid_shape_b = true;
        }
    }

    if !is_valid_shape_a && !is_valid_shape_b {
        return None;
    }

    let stripped: String = trimmed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .collect();
    if !(16..=64).contains(&stripped.len()) {
        return None;
    }

    let has_base32_digit = stripped.chars().any(|c| matches!(c, '2'..='7'));
    let blacklist_hits = count_ui_blacklist_words(trimmed);
    let high_confidence_grouped_key =
        is_valid_shape_a && tokens.len() >= 6 && has_base32_digit;
    if blacklist_hits > 0 {
        // 对 6+ 组 4 字符且含 2..=7 数字的高置信度标准分组密钥（如 Google 8x4 = 32 位随机密钥），
        // 放行极小概率随机撞上 1~2 组 4 字母常见词（如 `code`/`time`/`next`/`back`），仅当命中 >= 3 组才拒；
        // 其他所有形态（纯字母、短分组、单 token）只要命中任意 1 个黑名单词即拒绝。
        if !(high_confidence_grouped_key && blacklist_hits <= 2) {
            return None;
        }
    }

    let priority: u8 = if is_valid_shape_a {
        if has_base32_digit {
            4
        } else {
            3
        }
    } else if has_base32_digit {
        3
    } else {
        2
    };

    let normalized = normalize_secret(&stripped).ok()?;
    if !(16..=64).contains(&normalized.len()) {
        return None;
    }

    Some((priority, normalized))
}

/// 从冒号后的片段中裁剪出可能紧跟的密钥文本（同时兼容 ASCII `:` 与中文全角冒号 `：`）
fn extract_tail_after_colon(line: &str) -> Option<&str> {
    let idx = line.rfind([':', '：'])?;
    let colon_len = line[idx..].chars().next()?.len_utf8();
    let tail = line[idx + colon_len..].trim();
    if tail.len() >= 16 {
        Some(tail)
    } else {
        None
    }
}

/// 从 Google Authenticator 弹窗文本中提取并规范化 Base32 密钥（纯 Rust 兜底解析器，兼供独立验证）
pub fn extract_and_normalize_google_setup_key(
    candidates: &[String],
    dialog_text: &str,
) -> Result<String, String> {
    let mut best_candidate: Option<(u8, bool, String)> = None;

    let update_best = |best: &mut Option<(u8, bool, String)>,
                       segment: &str,
                       from_high_weight: bool| {
        if let Some((priority, normalized)) = score_and_validate_setup_key_segment(segment) {
            let prefer_len_32 = normalized.len() == 32;
            let replace = match best.as_ref() {
                None => true,
                Some((best_p, best_hw, best_val)) => {
                    let best_is_32 = best_val.len() == 32;
                    (priority, from_high_weight, prefer_len_32, normalized.len())
                        > (*best_p, *best_hw, best_is_32, best_val.len())
                }
            };
            if replace {
                *best = Some((priority, from_high_weight, normalized));
            }
        }
    };

    // 1) 优先扫描弹窗内加粗/等宽等高权重候选片段
    for raw in candidates {
        update_best(&mut best_candidate, raw, true);
        if let Some(tail) = extract_tail_after_colon(raw) {
            update_best(&mut best_candidate, tail, true);
        }
    }

    // 若高权重候选中已命中 otpauth:// 或含数字的标准 4 字符分组（优先级 >= 4），直接返回
    if let Some((priority, true, secret)) = &best_candidate {
        if *priority >= 4 {
            return Ok(secret.clone());
        }
    }

    // 2) 兜底逐行扫描完整 dialog_text
    for line in dialog_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        update_best(&mut best_candidate, trimmed, false);
        if let Some(tail) = extract_tail_after_colon(trimmed) {
            update_best(&mut best_candidate, tail, false);
        }
    }

    match best_candidate {
        Some((_, _, secret)) => Ok(secret),
        None => Err("未在 Google Authenticator 设置弹窗中识别到有效的 Base32 密钥".to_string()),
    }
}

fn parse_point_btn(val: &serde_json::Value) -> Option<PointBtn> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    if !x.is_finite() || !y.is_finite() || x <= 0.0 || y <= 0.0 {
        return None;
    }
    let text = obj
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    Some(PointBtn { x, y, text })
}

fn parse_code_input_box(val: &serde_json::Value) -> Option<(f64, f64)> {
    let obj = val.as_object()?;
    let x = obj.get("x")?.as_f64()?;
    let y = obj.get("y")?.as_f64()?;
    (x.is_finite() && y.is_finite() && x > 0.0 && y > 0.0).then_some((x, y))
}

async fn scan_authenticator_page(cdp: &CdpClient) -> Result<AuthenticatorPageState, String> {
    let val = cdp.eval_json(SCAN_AUTHENTICATOR_PAGE_JS).await?;
    let key_candidates = val
        .get("keyCandidates")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    Ok(AuthenticatorPageState {
        url: val
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        title: val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        ready_state: val
            .get("readyState")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        has_dialog: val
            .get("hasDialog")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        dialog_text: val
            .get("dialogText")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        action_btn: val.get("actionBtn").and_then(parse_point_btn),
        action_kind: val
            .get("actionKind")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        needs_turn_on_2sv: val
            .get("needsTurnOn2sv")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        cant_scan_btn: val.get("cantScanBtn").and_then(parse_point_btn),
        key_candidates,
        next_btn: val.get("nextBtn").and_then(parse_point_btn),
        code_input_box: val.get("codeInputBox").and_then(parse_code_input_box),
        verify_btn: val.get("verifyBtn").and_then(parse_point_btn),
        done_btn: val.get("doneBtn").and_then(parse_point_btn),
        dialog_error: val
            .get("dialogError")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        dialog_success_toast: val
            .get("dialogSuccessToast")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        page_success_toast: val
            .get("pageSuccessToast")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_security_delay_hint: val
            .get("hasSecurityDelayHint")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_invalid_link_or_error: val
            .get("hasInvalidLinkOrError")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    })
}

fn is_accounts_reauth_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.starts_with("https://accounts.google.com/") || low.starts_with("http://accounts.google.com/")
}

fn is_myaccount_authenticator_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.contains("myaccount.google.com")
        && (low.contains("two-step-verification/authenticator")
            || low.contains("signinoptions/twosv")
            || low.contains("two-step-verification"))
}

fn is_myaccount_two_step_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.contains("myaccount.google.com/two-step-verification")
}

/// 生成与 `SCAN_AUTHENTICATOR_PAGE_JS` 完全一致的按钮定位 + 滚入视口 JS 脚本
fn build_locate_and_scroll_button_js(kind: TotpButtonKind) -> String {
    let kind_str = match kind {
        TotpButtonKind::Action => "action",
        TotpButtonKind::CantScan => "cant_scan",
        TotpButtonKind::Next => "next",
        TotpButtonKind::Verify => "verify",
        TotpButtonKind::Done => "done",
    };

    format!(
        r##"((kind) => {{
  function isShown(el) {{
    if (!el) return false;
    if (el.disabled) return false;
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('aria-disabled') === 'true')) return false;
    if (el.closest && el.closest('[aria-hidden="true"]')) return false;
    const style = window.getComputedStyle(el);
    if (!style) return false;
    if (style.display === 'none' || style.visibility === 'hidden') return false;
    if (parseFloat(style.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 6 && r.height >= 6;
  }}
  function normText(s) {{
    return String(s || '').replace(/[\u2018\u2019\u2032`]/g, "'").replace(/\s+/g, ' ').trim();
  }}
  function clickTargetOf(el) {{
    if (!el) return null;
    const interactive = el.closest ? el.closest('button, a, [role="button"], [role="link"], [tabindex]') : null;
    if (interactive && isShown(interactive)) return interactive;
    return el;
  }}
  function findButtonEl(root, exactList, includesList) {{
    const scope = root || document;
    const interactiveSelector = 'button, a, [role="button"], [role="link"]';

    // 第 1 轮：优先扫描真实交互元素，避免外层容器 div 抢先命中
    const interactiveNodes = Array.from(scope.querySelectorAll(interactiveSelector));
    let interactiveFallback = null;
    for (const el of interactiveNodes) {{
      if (!isShown(el)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const target = clickTargetOf(el);
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) return target;
      if (!interactiveFallback && includesList.some((p) => low.includes(p))) {{
        interactiveFallback = target;
      }}
    }}
    if (interactiveFallback) return interactiveFallback;

    // 第 2 轮：仅当第 1 轮零命中时兜底扫描 span / div，跳过包裹交互子元素的容器
    const fallbackNodes = Array.from(scope.querySelectorAll('span, div'));
    let fallback = null;
    for (const el of fallbackNodes) {{
      if (!isShown(el)) continue;
      if (el.querySelector && el.querySelector(interactiveSelector)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const interactiveAncestor = el.closest ? el.closest(interactiveSelector) : null;
      const target = (interactiveAncestor && isShown(interactiveAncestor)) ? interactiveAncestor : el;
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) return target;
      if (!fallback && includesList.some((p) => low.includes(p))) {{
        const isInteractive = target.matches && target.matches(interactiveSelector);
        if (isInteractive || raw.length <= 48) fallback = target;
      }}
    }}
    return fallback;
  }}

  const dialogs = Array.from(document.querySelectorAll('div[role="dialog"], [role="dialog"], [aria-modal="true"]'))
    .filter((d) => {{
      if (!isShown(d)) return false;
      const r = d.getBoundingClientRect();
      return r.width >= 180 && r.height >= 120;
    }});
  const activeDialog = dialogs.length > 0 ? dialogs[dialogs.length - 1] : null;

  let target = null;
  if (kind === 'action') {{
    target = findButtonEl(
      document,
      ['change authenticator app', '更改身份验证器应用', '變更驗證器應用程式', '变更验证器应用'],
      ['change authenticator app', 'change authenticator', '更改身份验证器应用', '更改身份验证器', '變更驗證器應用程式', '變更驗證器', '更换身份验证器']
    ) || findButtonEl(
      document,
      ['set up authenticator', 'set up authenticator app', 'add authenticator', 'add authenticator app', '设置身份验证器', '设置身份验证器应用', '設定驗證器', '設定驗證器應用程式', '添加身份验证器', '添加身份验证器应用', '新增驗證器', '新增驗證器應用程式'],
      ['set up authenticator', 'add authenticator', '设置身份验证器', '設定驗證器', '添加身份验证器', '新增驗證器']
    );
  }} else if (kind === 'cant_scan' && activeDialog) {{
    target = findButtonEl(
      activeDialog,
      ["can't scan it?", "can't scan it", 'enter a setup key', 'enter setup key', '手动输入', '手動輸入', '无法扫描？', '无法扫描', '无法扫描二维码？', '无法扫描二维码', '無法掃描？', '無法掃描', '無法掃描條碼？', '無法掃描條碼'],
      ["can't scan it", 'cant scan it', 'enter a setup key', 'enter setup key', '手动输入', '手動輸入', '无法扫描', '無法掃描']
    );
  }} else if (kind === 'next' && activeDialog) {{
    target = findButtonEl(activeDialog, ['next', 'continue', '下一步', '继续', '繼續'], []);
  }} else if (kind === 'verify' && activeDialog) {{
    target = findButtonEl(activeDialog, ['verify', '验证', '驗證'], []);
  }} else if (kind === 'done' && activeDialog) {{
    target = findButtonEl(activeDialog, ['done', '完成', 'ok', '确定', '確定'], []);
  }}

  if (!target) return {{ found: false }};
  try {{
    target.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  }} catch (_) {{
    try {{ target.scrollIntoView(true); }} catch (_) {{}}
  }}
  return {{ found: true }};
}})({kind_json})"##,
        kind_json = serde_json::to_string(kind_str).unwrap_or_else(|_| "\"action\"".to_string())
    )
}

/// 滚动后重新测量目标按钮视口坐标、校验 `elementFromPoint` 并在无法坐标点击时触发 JS `el.click()` 兜底
fn build_measure_or_js_click_button_js(kind: TotpButtonKind) -> String {
    let kind_str = match kind {
        TotpButtonKind::Action => "action",
        TotpButtonKind::CantScan => "cant_scan",
        TotpButtonKind::Next => "next",
        TotpButtonKind::Verify => "verify",
        TotpButtonKind::Done => "done",
    };

    format!(
        r##"((kind) => {{
  function isShown(el) {{
    if (!el) return false;
    if (el.disabled) return false;
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('aria-disabled') === 'true')) return false;
    if (el.closest && el.closest('[aria-hidden="true"]')) return false;
    const style = window.getComputedStyle(el);
    if (!style) return false;
    if (style.display === 'none' || style.visibility === 'hidden') return false;
    if (parseFloat(style.opacity || '1') < 0.05) return false;
    const r = el.getBoundingClientRect();
    return r.width >= 6 && r.height >= 6;
  }}
  function normText(s) {{
    return String(s || '').replace(/[\u2018\u2019\u2032`]/g, "'").replace(/\s+/g, ' ').trim();
  }}
  function clickTargetOf(el) {{
    if (!el) return null;
    const interactive = el.closest ? el.closest('button, a, [role="button"], [role="link"], [tabindex]') : null;
    if (interactive && isShown(interactive)) return interactive;
    return el;
  }}
  function findButtonEl(root, exactList, includesList) {{
    const scope = root || document;
    const interactiveSelector = 'button, a, [role="button"], [role="link"]';

    // 第 1 轮：优先扫描真实交互元素，避免外层容器 div 抢先命中
    const interactiveNodes = Array.from(scope.querySelectorAll(interactiveSelector));
    let interactiveFallback = null;
    for (const el of interactiveNodes) {{
      if (!isShown(el)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const target = clickTargetOf(el);
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) return target;
      if (!interactiveFallback && includesList.some((p) => low.includes(p))) {{
        interactiveFallback = target;
      }}
    }}
    if (interactiveFallback) return interactiveFallback;

    // 第 2 轮：仅当第 1 轮零命中时兜底扫描 span / div，跳过包裹交互子元素的容器
    const fallbackNodes = Array.from(scope.querySelectorAll('span, div'));
    let fallback = null;
    for (const el of fallbackNodes) {{
      if (!isShown(el)) continue;
      if (el.querySelector && el.querySelector(interactiveSelector)) continue;
      const raw = normText(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!raw || raw.length > 90) continue;
      const low = raw.toLowerCase();
      const interactiveAncestor = el.closest ? el.closest(interactiveSelector) : null;
      const target = (interactiveAncestor && isShown(interactiveAncestor)) ? interactiveAncestor : el;
      if (!target || !isShown(target)) continue;
      if (exactList.includes(low)) return target;
      if (!fallback && includesList.some((p) => low.includes(p))) {{
        const isInteractive = target.matches && target.matches(interactiveSelector);
        if (isInteractive || raw.length <= 48) fallback = target;
      }}
    }}
    return fallback;
  }}

  const dialogs = Array.from(document.querySelectorAll('div[role="dialog"], [role="dialog"], [aria-modal="true"]'))
    .filter((d) => {{
      if (!isShown(d)) return false;
      const r = d.getBoundingClientRect();
      return r.width >= 180 && r.height >= 120;
    }});
  const activeDialog = dialogs.length > 0 ? dialogs[dialogs.length - 1] : null;

  let target = null;
  if (kind === 'action') {{
    target = findButtonEl(
      document,
      ['change authenticator app', '更改身份验证器应用', '變更驗證器應用程式', '变更验证器应用'],
      ['change authenticator app', 'change authenticator', '更改身份验证器应用', '更改身份验证器', '變更驗證器應用程式', '變更驗證器', '更换身份验证器']
    ) || findButtonEl(
      document,
      ['set up authenticator', 'set up authenticator app', 'add authenticator', 'add authenticator app', '设置身份验证器', '设置身份验证器应用', '設定驗證器', '設定驗證器應用程式', '添加身份验证器', '添加身份验证器应用', '新增驗證器', '新增驗證器應用程式'],
      ['set up authenticator', 'add authenticator', '设置身份验证器', '設定驗證器', '添加身份验证器', '新增驗證器']
    );
  }} else if (kind === 'cant_scan' && activeDialog) {{
    target = findButtonEl(
      activeDialog,
      ["can't scan it?", "can't scan it", 'enter a setup key', 'enter setup key', '手动输入', '手動輸入', '无法扫描？', '无法扫描', '无法扫描二维码？', '无法扫描二维码', '無法掃描？', '無法掃描', '無法掃描條碼？', '無法掃描條碼'],
      ["can't scan it", 'cant scan it', 'enter a setup key', 'enter setup key', '手动输入', '手動輸入', '无法扫描', '無法掃描']
    );
  }} else if (kind === 'next' && activeDialog) {{
    target = findButtonEl(activeDialog, ['next', 'continue', '下一步', '继续', '繼續'], []);
  }} else if (kind === 'verify' && activeDialog) {{
    target = findButtonEl(activeDialog, ['verify', '验证', '驗證'], []);
  }} else if (kind === 'done' && activeDialog) {{
    target = findButtonEl(activeDialog, ['done', '完成', 'ok', '确定', '確定'], []);
  }}

  if (!target) return {{ status: 'not_found' }};
  const r = target.getBoundingClientRect();
  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const x = Math.round(r.left + r.width / 2);
  const y = Math.round(r.top + r.height / 2);
  const inViewport = x > 0 && x < vw && y > 0 && y < vh && r.width > 0 && r.height > 0;
  if (inViewport) {{
    const topEl = document.elementFromPoint(x, y);
    const hitMatches = Boolean(topEl && (topEl === target || target.contains(topEl) || topEl.contains(target)));
    if (hitMatches) {{
      return {{ status: 'point', x, y }};
    }}
  }}
  try {{
    target.click();
    return {{ status: 'js_clicked' }};
  }} catch (_) {{
    return {{ status: 'click_failed' }};
  }}
}})({kind_json})"##,
        kind_json = serde_json::to_string(kind_str).unwrap_or_else(|_| "\"action\"".to_string())
    )
}

/// 所有按钮点击统一入口：滚入视口中央 -> 等 120ms -> 校验视口内坐标与 `elementFromPoint` -> CDP 点击或 JS `el.click()` 兜底
async fn click_totp_button_safely(
    cdp: &CdpClient,
    kind: TotpButtonKind,
    fallback_box: Option<&PointBtn>,
) -> Result<bool, String> {
    let _ = cdp.send("Page.bringToFront", json!({})).await;
    let scroll_js = build_locate_and_scroll_button_js(kind);
    let scrolled = cdp
        .eval_json(&scroll_js)
        .await
        .ok()
        .and_then(|v| v.get("found").and_then(|b| b.as_bool()))
        .unwrap_or(false);

    if scrolled {
        sleep(Duration::from_millis(120)).await;
        let measure_js = build_measure_or_js_click_button_js(kind);
        if let Ok(res) = cdp.eval_json(&measure_js).await {
            let status = res.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status == "point" {
                if let (Some(x), Some(y)) = (
                    res.get("x").and_then(|v| v.as_f64()),
                    res.get("y").and_then(|v| v.as_f64()),
                ) {
                    if x.is_finite() && y.is_finite() && x > 0.0 && y > 0.0 {
                        cdp.click_point(x, y).await?;
                        return Ok(true);
                    }
                }
            } else if status == "js_clicked" {
                return Ok(true);
            }
        }
    }

    if let Some(btn) = fallback_box {
        if btn.x.is_finite() && btn.y.is_finite() && btn.x > 0.0 && btn.y > 0.0 {
            cdp.click_point(btn.x, btn.y).await?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_wrong_code_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("wrong code")
        || low.contains("invalid code")
        || low.contains("incorrect code")
        || low.contains("code is invalid")
        || low.contains("try again")
        || low.contains("验证码错误")
        || low.contains("验证码不正确")
        || low.contains("验证码无效")
        || low.contains("驗證碼錯誤")
        || low.contains("驗證碼不正確")
        || low.contains("驗證碼無效")
        || low.contains("不正确")
        || low.contains("不正確")
}

fn is_terminal_risk_step(step: &str) -> bool {
    matches!(
        step,
        "identity_unverifiable"
            | "security_change_blocked"
            | "account_disabled"
            | "browser_not_secure"
    )
}

fn map_reauth_outcome_to_failure(outcome: AutoLoginOutcome) -> Option<SecurityRotateStepOutcome> {
    match outcome.status.as_str() {
        "done" | "already_logged_in" => None,
        "cancelled" => Some(SecurityRotateStepOutcome::Cancelled(if outcome.message.is_empty() {
            "用户取消了 2FA 换绑流程".to_string()
        } else {
            outcome.message
        })),
        "terminal_failed" => Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: if outcome.step.is_empty() {
                "security_reauth_blocked".to_string()
            } else {
                outcome.step
            },
            message: if outcome.message.is_empty() {
                "Google 拒绝了本次身份核验或安全变更操作".to_string()
            } else {
                outcome.message
            },
            is_risk_signal: true,
        }),
        _ => {
            if is_terminal_risk_step(&outcome.step) {
                Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: outcome.step,
                    message: outcome.message,
                    is_risk_signal: true,
                })
            } else {
                Some(SecurityRotateStepOutcome::Failed {
                    reason_code: if outcome.step.is_empty() {
                        "reauth_failed".to_string()
                    } else {
                        outcome.step
                    },
                    message: if outcome.message.is_empty() {
                        "Google 身份重验证未能完成".to_string()
                    } else {
                        outcome.message
                    },
                })
            }
        }
    }
}

fn watchdog_timeout_outcome() -> SecurityRotateStepOutcome {
    SecurityRotateStepOutcome::TerminalFailed {
        reason_code: "watchdog_timeout".to_string(),
        message: "2FA 换绑自动执行超过 180 秒硬熔断上限，已安全中止".to_string(),
        is_risk_signal: false,
    }
}

/// 提交 6 位验证码进入 `ConfirmDone` 后，任何取消 / 断连 / 突发 Reauth / 错误页 / 超时均转为 `Ambiguous` 保全候选密钥
fn maybe_ambiguous_after_verify(
    stage: TotpRotateStage,
    captured_secret: &Option<String>,
    reason: String,
) -> Option<SecurityRotateStepOutcome> {
    if !matches!(stage, TotpRotateStage::ConfirmDone) {
        return None;
    }
    captured_secret
        .as_ref()
        .map(|secret| SecurityRotateStepOutcome::Ambiguous {
            candidate_value: secret.clone(),
            reason,
        })
}

/// 扣除人工等待时间后的可取消睡眠（每 250ms 检查取消、CDP 存活与剩余看门狗预算）
async fn cancellable_sleep(
    cdp: &CdpClient,
    control: &LoginControl,
    duration: Duration,
    remaining_budget: Duration,
) -> Result<(), SecurityRotateStepOutcome> {
    if remaining_budget.is_zero() {
        return Err(watchdog_timeout_outcome());
    }
    let effective = duration.min(remaining_budget);
    let hit_budget = effective < duration;
    let end = Instant::now() + effective;
    while Instant::now() < end {
        if control.is_cancelled() {
            return Err(SecurityRotateStepOutcome::Cancelled(
                "用户取消了 2FA 换绑流程".to_string(),
            ));
        }
        if cdp.is_closed() {
            return Err(SecurityRotateStepOutcome::Failed {
                reason_code: "browser_closed".to_string(),
                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
            });
        }
        let slice = end
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        if !slice.is_zero() {
            sleep(slice).await;
        }
    }
    if hit_budget {
        return Err(watchdog_timeout_outcome());
    }
    Ok(())
}

/// 将 `cancellable_sleep` 的提前退出在 `ConfirmDone` 阶段统一映射为 `Ambiguous` 以保全候选密钥
fn map_sleep_exit_for_stage(
    stage: TotpRotateStage,
    captured_secret: &Option<String>,
    exit: SecurityRotateStepOutcome,
) -> SecurityRotateStepOutcome {
    if !matches!(stage, TotpRotateStage::ConfirmDone) {
        return exit;
    }
    let reason = match &exit {
        SecurityRotateStepOutcome::Cancelled(_) => "已提交新 2FA 验证码后收到取消/跳过指令，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
        SecurityRotateStepOutcome::TerminalFailed { reason_code, .. } if reason_code == "watchdog_timeout" => "已提交新 2FA 验证码后达到 180 秒看门狗上限，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
        _ => "已提交新 2FA 验证码后浏览器断开或状态异常，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
    };
    maybe_ambiguous_after_verify(stage, captured_secret, reason).unwrap_or(exit)
}

/// 检测死胡同页（身份不可验证 / 安全变更拦截 / 账号停用）
async fn check_terminal_dead_end(cdp: &CdpClient) -> Option<SecurityRotateStepOutcome> {
    let snap = scan_page_snapshot(cdp).await.ok()?;
    if snap.has_account_disabled {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "account_disabled".to_string(),
            message: "Google 提示该账号已被停用，已立即终止 2FA 换绑".to_string(),
            is_risk_signal: true,
        });
    }
    if snap.has_identity_unverifiable {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "identity_unverifiable".to_string(),
            message: "Google 提示无法验证您的身份，无法继续修改 2FA 密钥".to_string(),
            is_risk_signal: true,
        });
    }
    if snap.has_security_change_blocked {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "security_change_blocked".to_string(),
            message: "Google 风控拦截了当前安全设置变更，已立即终止".to_string(),
            is_risk_signal: true,
        });
    }
    None
}

/// 跨周期防抖生成 6 位 TOTP 验证码（若剩余秒数 <= 5s，自动等待翻窗再生成）
async fn generate_fresh_totp_code<FStep>(
    cdp: &CdpClient,
    control: &LoginControl,
    normalized_secret: &str,
    remaining_budget: Duration,
    on_step: &mut FStep,
) -> Result<(String, u32), SecurityRotateStepOutcome>
where
    FStep: FnMut(&str, &str),
{
    let first = generate_totp(normalized_secret).map_err(|_| SecurityRotateStepOutcome::Failed {
        reason_code: "totp_generate_failed".to_string(),
        message: "根据抓取的 2FA 密钥生成 6 位验证码失败".to_string(),
    })?;

    if first.remaining <= TOTP_FLIP_GUARD_REMAINING_SECS {
        on_step(
            "totp_wait_window",
            "等待当前 2FA 周期翻窗以防提交临界过期...",
        );
        let wait_secs = (first.remaining as u64).saturating_add(1).min(8);
        cancellable_sleep(
            cdp,
            control,
            Duration::from_secs(wait_secs),
            remaining_budget,
        )
        .await?;
        let refreshed =
            generate_totp(normalized_secret).map_err(|_| SecurityRotateStepOutcome::Failed {
                reason_code: "totp_generate_failed".to_string(),
                message: "翻窗后重新生成 6 位验证码失败".to_string(),
            })?;
        return Ok((refreshed.code, refreshed.remaining));
    }

    Ok((first.code, first.remaining))
}

/// 在弹窗内回填 6 位验证码并点击 Verify（所有点击均走视口滚动 + JS 兜底）
async fn fill_and_submit_totp_code(
    cdp: &CdpClient,
    code: &str,
    input_box: (f64, f64),
    verify_btn: Option<&PointBtn>,
) -> Result<bool, String> {
    let filled = cdp
        .fill_input_without_submit(DIALOG_CODE_INPUT_SELECTOR_JS, code, input_box.0, input_box.1)
        .await?;
    if !filled {
        return Ok(false);
    }
    sleep(Duration::from_millis(120)).await;
    if click_totp_button_safely(cdp, TotpButtonKind::Verify, verify_btn).await? {
        return Ok(true);
    }
    // 兜底：若页面刚重绘丢失 Verify 按钮，尝试重新扫描或回车提交
    if let Ok(fresh) = scan_authenticator_page(cdp).await {
        if click_totp_button_safely(cdp, TotpButtonKind::Verify, fresh.verify_btn.as_ref()).await? {
            return Ok(true);
        }
    }
    let _ = cdp.press_enter().await;
    Ok(true)
}

/// 在已登录目标账号的可见浏览器 CDP 会话上自动换绑或新增 Google Authenticator 2FA 密钥，
/// 全程包含入口与步骤间突发 Reauth 拦截、32 位 Base32 密钥抓取、跨周期防抖 6 位验证码回填与提交歧义自校验。
#[allow(clippy::too_many_arguments)]
pub async fn rotate_google_totp_on_cdp<FStep, FHuman, FResumed>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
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
            "用户取消了 2FA 换绑流程".to_string(),
        ));
    }
    if cdp.is_closed() {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "browser_closed".to_string(),
            message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
        });
    }

    // 1) 入口导航与 Google Reauth（人工接管耗时计入 paused_total，不计入 180s 自动执行硬熔断）
    let mut auto_elapsed = Duration::ZERO;
    let mut segment_started;

    on_step("totp_reauth", "正在打开 Google Authenticator 设置页并校验身份...");
    let reauth_started = Instant::now();
    let human_tracker = std::sync::Mutex::new((Duration::ZERO, Option::<Instant>::None));

    let entry_outcome = run_google_login_with_takeover(
        cdp,
        creds,
        LoginGoal::MyAccountReauth,
        AUTHENTICATOR_URL,
        sms_service,
        human_timeout,
        control,
        |step, msg| on_step(step, msg),
        |info| {
            if let Ok(mut guard) = human_tracker.lock() {
                guard.1 = Some(Instant::now());
            }
            on_human_required(info);
        },
        |reason| {
            if let Ok(mut guard) = human_tracker.lock() {
                if let Some(mark) = guard.1.take() {
                    guard.0 += mark.elapsed();
                }
            }
            on_human_resumed(reason);
        },
    )
    .await?;

    let human_paused_in_reauth = if let Ok(mut guard) = human_tracker.lock() {
        if let Some(mark) = guard.1.take() {
            guard.0 += mark.elapsed();
        }
        guard.0
    } else {
        Duration::ZERO
    };
    auto_elapsed += reauth_started
        .elapsed()
        .saturating_sub(human_paused_in_reauth);
    segment_started = Instant::now();

    if let Some(early_exit) = map_reauth_outcome_to_failure(entry_outcome) {
        return Ok(early_exit);
    }

    if let Some(terminal) = check_terminal_dead_end(cdp).await {
        return Ok(terminal);
    }

    // 2) 主状态机循环
    let mut stage = TotpRotateStage::OpenDialog;
    let mut stage_entered_at = Instant::now();
    let mut midflow_reauth_count: usize = 0;
    let mut unknown_reload_count: usize = 0;
    let mut captured_secret: Option<String> = None;
    let mut verify_retried = false;
    let mut verify_submitted = false;
    let mut verify_submitted_at: Option<Instant> = None;
    let mut last_verify_remaining: u32 = 30;
    let mut unknown_page_since: Option<Instant> = None;
    let mut did_2sv_human_takeover = false;
    let mut had_preexisting_page_success = false;
    let mut initial_action_kind: Option<String> = None;
    let mut returned_from_reauth_in_fill = false;

    loop {
        if control.is_cancelled() {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                "已提交新 2FA 验证码后收到取消/跳过指令，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            return Ok(SecurityRotateStepOutcome::Cancelled(
                "用户取消了 2FA 换绑流程".to_string(),
            ));
        }
        if cdp.is_closed() {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                "已提交新 2FA 验证码后浏览器窗口关闭或 CDP 断开，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            return Ok(SecurityRotateStepOutcome::Failed {
                reason_code: "browser_closed".to_string(),
                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
            });
        }

        let current_auto_elapsed = auto_elapsed + segment_started.elapsed();
        let remaining_budget = AUTO_DEADLINE.saturating_sub(current_auto_elapsed);
        if remaining_budget.is_zero() {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                "2FA 换绑自动执行超过 180 秒且未能确认最终生效状态，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            return Ok(watchdog_timeout_outcome());
        }

        let state = match scan_authenticator_page(cdp).await {
            Ok(s) => s,
            Err(_) if cdp.is_closed() => {
                if let Some(ambiguous) = maybe_ambiguous_after_verify(
                    stage,
                    &captured_secret,
                    "已提交新 2FA 验证码后浏览器断开，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                ) {
                    return Ok(ambiguous);
                }
                return Ok(SecurityRotateStepOutcome::Failed {
                    reason_code: "browser_closed".to_string(),
                    message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                });
            }
            Err(_) => {
                if let Some(ambiguous) = maybe_ambiguous_after_verify(
                    stage,
                    &captured_secret,
                    "已提交新 2FA 验证码后页面扫描失败，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                ) {
                    return Ok(ambiguous);
                }
                if let Err(exit) =
                    cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                {
                    return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
                }
                continue;
            }
        };

        // 2.1) 死胡同风控页秒结（若 ConfirmDone 已提交，仍需先判定风控死胡同并保护现场）
        if let Some(terminal) = check_terminal_dead_end(cdp).await {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                "已提交新 2FA 验证码后页面出现风控/异常状态，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            return Ok(terminal);
        }

        // 2.2) 步骤间突发 Reauth 拦截（页面突然跳回 accounts.google.com）
        if is_accounts_reauth_url(&state.url) {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                "提交新 2FA 验证码后页面跳转触发重新验证，无法确认是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            if midflow_reauth_count >= MAX_MIDFLOW_REAUTHS {
                return Ok(SecurityRotateStepOutcome::Failed {
                    reason_code: "totp_midflow_reauth_limit".to_string(),
                    message: "操作过程中多次触发 Google 身份重验证仍未回到 Authenticator 页面"
                        .to_string(),
                });
            }
            midflow_reauth_count += 1;
            auto_elapsed += segment_started.elapsed();
            on_step(
                "totp_midflow_reauth",
                "检测到步骤间触发 Google 身份重验证，正在自动完成验证...",
            );

            let sub_started = Instant::now();
            let sub_tracker = std::sync::Mutex::new((Duration::ZERO, Option::<Instant>::None));
            let sub_outcome = run_google_login_with_takeover(
                cdp,
                creds,
                LoginGoal::MyAccountReauth,
                AUTHENTICATOR_URL,
                sms_service,
                human_timeout,
                control,
                |step, msg| on_step(step, msg),
                |info| {
                    if let Ok(mut guard) = sub_tracker.lock() {
                        guard.1 = Some(Instant::now());
                    }
                    on_human_required(info);
                },
                |reason| {
                    if let Ok(mut guard) = sub_tracker.lock() {
                        if let Some(mark) = guard.1.take() {
                            guard.0 += mark.elapsed();
                        }
                    }
                    on_human_resumed(reason);
                },
            )
            .await?;
            let sub_human_paused = if let Ok(mut guard) = sub_tracker.lock() {
                if let Some(mark) = guard.1.take() {
                    guard.0 += mark.elapsed();
                }
                guard.0
            } else {
                Duration::ZERO
            };
            auto_elapsed += sub_started.elapsed().saturating_sub(sub_human_paused);
            segment_started = Instant::now();

            if let Some(early_exit) = map_reauth_outcome_to_failure(sub_outcome) {
                return Ok(early_exit);
            }
            // 重验证返回后重置步骤：若原在 RevealKey / ExtractAndNext 直接回 OpenDialog；
            // 若原在 FillAndVerify（尚未点 Verify），标记返回后如弹窗消失则复位到 OpenDialog 重走
            if matches!(
                stage,
                TotpRotateStage::RevealKey | TotpRotateStage::ExtractAndNext
            ) {
                stage = TotpRotateStage::OpenDialog;
                stage_entered_at = Instant::now();
                captured_secret = None;
            } else if matches!(stage, TotpRotateStage::FillAndVerify) {
                returned_from_reauth_in_fill = true;
            }
            unknown_page_since = None;
            continue;
        }

        // 2.3) 未知页面 / chrome-error:// 看门狗（ConfirmDone 绝不豁免；若 ConfirmDone 遇异常/错误页立刻转 Ambiguous）
        let is_error_or_unknown = state.has_invalid_link_or_error
            || (!is_myaccount_authenticator_url(&state.url) && !state.has_dialog);
        if is_error_or_unknown {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                &captured_secret,
                format!(
                    "已提交新 2FA 验证码后页面跳转至错误页或非目标页（{}），无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志",
                    if state.url.is_empty() {
                        "unknown"
                    } else {
                        &state.url
                    }
                ),
            ) {
                return Ok(ambiguous);
            }
            let started = *unknown_page_since.get_or_insert_with(Instant::now);
            if state.url.to_ascii_lowercase().starts_with("chrome-error://")
                || state.url.eq_ignore_ascii_case("about:blank")
                || started.elapsed() >= Duration::from_secs(6)
            {
                if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                    unknown_reload_count += 1;
                    unknown_page_since = None;
                    on_step(
                        "totp_reload_page",
                        "检测到页面未停留在 Authenticator 设置页，正在重新加载...",
                    );
                    let _ = cdp
                        .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                        .await;
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        Duration::from_millis(1200),
                        remaining_budget,
                    )
                    .await
                    {
                        return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
                    }
                    continue;
                }
                return Ok(SecurityRotateStepOutcome::Failed {
                    reason_code: "totp_unexpected_page".to_string(),
                    message: format!(
                        "页面未能停留在 Google Authenticator 设置页（当前页：{}）",
                        if state.title.is_empty() {
                            &state.url
                        } else {
                            &state.title
                        }
                    ),
                });
            }
            if let Err(exit) =
                cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
            {
                return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
            }
            continue;
        } else {
            unknown_page_since = None;
        }

        // 2.4) 分阶段状态推进
        match stage {
            TotpRotateStage::OpenDialog => {
                // 记录进入前页面基线状态（是否有历史 success toast、初始动作是 setup 还是 change）
                if initial_action_kind.is_none() && !state.action_kind.is_empty() {
                    initial_action_kind = Some(state.action_kind.clone());
                }
                if state.page_success_toast {
                    had_preexisting_page_success = true;
                }

                // 若弹窗已经打开（例如人工开启 2SV 后顺手点开），直接进入下一阶段
                if state.has_dialog {
                    stage = TotpRotateStage::RevealKey;
                    stage_entered_at = Instant::now();
                    continue;
                }

                if let Some(btn) = state.action_btn.as_ref() {
                    let msg = if state.action_kind == "setup" {
                        "正在点击「Set up authenticator」打开 2FA 绑定弹窗..."
                    } else {
                        "正在点击「Change authenticator app」打开 2FA 换绑弹窗..."
                    };
                    on_step("totp_open_dialog", msg);
                    click_totp_button_safely(cdp, TotpButtonKind::Action, Some(btn)).await?;
                    stage = TotpRotateStage::RevealKey;
                    stage_entered_at = Instant::now();
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, CLICK_SETTLE_DELAY, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 未开启两步验证（B 类人工接管）
                if state.needs_turn_on_2sv {
                    if did_2sv_human_takeover {
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_2sv_not_enabled".to_string(),
                            message: "账号仍未完成两步验证前置开启，无法设置身份验证器".to_string(),
                        });
                    }
                    did_2sv_human_takeover = true;
                    auto_elapsed += segment_started.elapsed();
                    on_step(
                        "totp_setup_required",
                        "检测到账号尚未开启两步验证，等待人工完成前置开启...",
                    );
                    on_human_required(HumanTakeoverInfo {
                        reason: "totp_setup_required".to_string(),
                        message: "该账号尚未开启两步验证，请在浏览器中完成前置开启并进入 Authenticator 页面，完成后将自动继续".to_string(),
                        url: state.url.clone(),
                    });

                    // 1.2s 只读扫描等待人工开启 2SV：
                    // 避免 URL 仍停在 /two-step-verification 时刚醒又睡的 busy-spin；
                    // 唤醒后统一只读复核是否已出现弹窗/按钮，命中风险立刻返回，未完成则扣减剩余时间继续等待。
                    let wait_deadline = if human_timeout.is_zero() {
                        None
                    } else {
                        Some(Instant::now() + human_timeout)
                    };
                    let mut last_notice_at: Option<Instant> = None;
                    let wait_outcome = loop {
                        let remaining_wait = match wait_deadline {
                            Some(dl) => {
                                let rem = dl.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break HumanWaitOutcome::Timeout;
                                }
                                rem
                            }
                            None => Duration::ZERO,
                        };
                        let round_started = Instant::now();
                        let sub_wait = wait_for_custom_human_action(
                            cdp,
                            control,
                            remaining_wait,
                            |snap| {
                                if snap.has_account_disabled
                                    || snap.has_identity_unverifiable
                                    || snap.has_security_change_blocked
                                {
                                    return Some("terminal_risk".to_string());
                                }
                                let low_url = snap.url.to_ascii_lowercase();
                                if !snap.page_busy
                                    && (low_url.contains("two-step-verification/authenticator")
                                        || !low_url.contains("/two-step-verification"))
                                {
                                    Some("authenticator_page_candidate".to_string())
                                } else {
                                    None
                                }
                            },
                        )
                        .await;
                        match sub_wait {
                            HumanWaitOutcome::Resumed { ref reason, .. } => {
                                if reason == "terminal_risk" {
                                    break sub_wait;
                                }
                                if let Some(terminal) = check_terminal_dead_end(cdp).await {
                                    on_human_resumed("terminal_risk");
                                    return Ok(terminal);
                                }
                                if let Ok(st) = scan_authenticator_page(cdp).await {
                                    if st.has_dialog || st.action_btn.is_some() {
                                        break HumanWaitOutcome::Resumed {
                                            reason: if reason == "manual_scan_requested" {
                                                "manual_scan_requested".to_string()
                                            } else {
                                                "authenticator_ready".to_string()
                                            },
                                            oauth_callback_url: None,
                                        };
                                    }
                                    if reason == "manual_scan_requested" || st.needs_turn_on_2sv {
                                        let should_log = last_notice_at
                                            .map(|t| t.elapsed() >= Duration::from_secs(5))
                                            .unwrap_or(true);
                                        if should_log {
                                            last_notice_at = Some(Instant::now());
                                            on_step(
                                                "totp_setup_still_waiting",
                                                "页面仍显示需要开启两步验证，继续等待人工操作...",
                                            );
                                        }
                                    }
                                }
                                // 每轮至少节流 1.2s，杜绝 busy-spin
                                let min_tick = Duration::from_millis(1200);
                                let spent = round_started.elapsed();
                                if spent < min_tick {
                                    let sleep_len = match wait_deadline {
                                        Some(dl) => (min_tick - spent)
                                            .min(dl.saturating_duration_since(Instant::now())),
                                        None => min_tick - spent,
                                    };
                                    if !sleep_len.is_zero() {
                                        sleep(sleep_len).await;
                                    }
                                }
                                continue;
                            }
                            other => {
                                break other;
                            }
                        }
                    };
                    segment_started = Instant::now();

                    match wait_outcome {
                        HumanWaitOutcome::Resumed { reason, .. } => {
                            on_human_resumed(&reason);
                            if reason == "terminal_risk" {
                                if let Some(terminal) = check_terminal_dead_end(cdp).await {
                                    return Ok(terminal);
                                }
                            }
                            on_step(
                                "totp_2sv_resumed",
                                "检测到已进入 Authenticator 页面，正在自动继续...",
                            );
                            let post_rem =
                                AUTO_DEADLINE.saturating_sub(auto_elapsed + segment_started.elapsed());
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(400),
                                post_rem,
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        HumanWaitOutcome::Cancelled(msg) => {
                            return Ok(SecurityRotateStepOutcome::Cancelled(msg));
                        }
                        HumanWaitOutcome::Timeout => {
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "human_timeout".to_string(),
                                message: "等待人工开启两步验证超时".to_string(),
                            });
                        }
                        HumanWaitOutcome::BrowserClosed => {
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "browser_closed".to_string(),
                                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                            });
                        }
                    }
                }

                // 页面仍在加载或按钮尚未渲染，短暂轮询
                if let Err(exit) =
                    cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                {
                    return Ok(exit);
                }
            }

            TotpRotateStage::RevealKey => {
                if !state.has_dialog {
                    // 可能刚才点击触发了二次 Reauth 或尚未弹出；先等一拍，如按钮仍在则回到 OpenDialog
                    if state.action_btn.is_some() {
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                    }
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 只要弹窗中仍有「Can't scan it? / 无法扫描」按钮，说明仍在二维码页，强制先点它，绝不提前提取误抓 UI 文案！
                if let Some(cant_scan) = state.cant_scan_btn.as_ref() {
                    on_step(
                        "totp_click_cant_scan",
                        "正在点击「Can't scan it?」展开纯文本 2FA 密钥...",
                    );
                    click_totp_button_safely(cdp, TotpButtonKind::CantScan, Some(cant_scan))
                        .await?;
                    stage = TotpRotateStage::ExtractAndNext;
                    stage_entered_at = Instant::now();
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, CLICK_SETTLE_DELAY, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 仅当不存在 `cant_scan_btn` 且弹窗已直接展示合法 Base32 密钥时，才进入提取步
                if extract_and_normalize_google_setup_key(&state.key_candidates, &state.dialog_text)
                    .is_ok()
                {
                    stage = TotpRotateStage::ExtractAndNext;
                    stage_entered_at = Instant::now();
                    continue;
                }

                // 局部 20s 超时保护：避免二维码弹窗无按钮时傻等 180s
                if stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT {
                    if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                        unknown_reload_count += 1;
                        on_step(
                            "totp_reveal_timeout_reload",
                            "等待展开 2FA 密钥超时（20s），正在重载 Authenticator 页面恢复...",
                        );
                        let _ = cdp
                            .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                            .await;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        captured_secret = None;
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            remaining_budget,
                        )
                        .await
                        {
                            return Ok(exit);
                        }
                        continue;
                    }
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_reveal_key_timeout".to_string(),
                        message: "等待展开纯文本 2FA 密钥超过 20 秒，未找到「Can't scan it?」按钮或有效密钥".to_string(),
                    });
                }

                if let Err(exit) =
                    cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                {
                    return Ok(exit);
                }
            }

            TotpRotateStage::ExtractAndNext => {
                if !state.has_dialog {
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_dialog_closed_unexpectedly".to_string(),
                        message: "Google Authenticator 设置弹窗意外关闭，未能提取新密钥"
                            .to_string(),
                    });
                }

                // 如果密钥尚未提取，尝试提取并规范化（绝不在日志打印明文密钥）
                if captured_secret.is_none() {
                    // 若仍停留在二维码步且存在 Can't scan it?，强制先退回点击
                    if state.cant_scan_btn.is_some() {
                        stage = TotpRotateStage::RevealKey;
                        stage_entered_at = Instant::now();
                        continue;
                    }
                    match extract_and_normalize_google_setup_key(
                        &state.key_candidates,
                        &state.dialog_text,
                    ) {
                        Ok(secret) => {
                            let secret_len = secret.len();
                            captured_secret = Some(secret);
                            on_step(
                                "totp_key_extracted",
                                &format!(
                                    "已成功抓取并校验新 2FA 密钥（{} 位 Base32，已脱敏保护）",
                                    secret_len
                                ),
                            );
                        }
                        Err(_) => {
                            if stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT {
                                if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                                    unknown_reload_count += 1;
                                    on_step(
                                        "totp_extract_timeout_reload",
                                        "提取 2FA 密钥超时（20s），正在重载 Authenticator 页面恢复...",
                                    );
                                    let _ = cdp
                                        .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                        .await;
                                    stage = TotpRotateStage::OpenDialog;
                                    stage_entered_at = Instant::now();
                                    captured_secret = None;
                                    if let Err(exit) = cancellable_sleep(
                                        cdp,
                                        control,
                                        Duration::from_millis(1200),
                                        remaining_budget,
                                    )
                                    .await
                                    {
                                        return Ok(exit);
                                    }
                                    continue;
                                }
                                return Ok(SecurityRotateStepOutcome::Failed {
                                    reason_code: "totp_extract_key_timeout".to_string(),
                                    message: "超过 20 秒未能从设置弹窗识别到有效的 Base32 密钥"
                                        .to_string(),
                                });
                            }
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                POLL_INTERVAL,
                                remaining_budget,
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                    }
                }

                // 如果已经出现 6 位码输入框且出现 Verify，说明已切入下一步
                if state.code_input_box.is_some() && state.verify_btn.is_some() {
                    stage = TotpRotateStage::FillAndVerify;
                    stage_entered_at = Instant::now();
                    continue;
                }

                if let Some(next_btn) = state.next_btn.as_ref() {
                    on_step(
                        "totp_click_next",
                        "正在点击「Next」进入 6 位验证码核验步骤...",
                    );
                    click_totp_button_safely(cdp, TotpButtonKind::Next, Some(next_btn)).await?;
                    stage = TotpRotateStage::FillAndVerify;
                    stage_entered_at = Instant::now();
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, CLICK_SETTLE_DELAY, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                if stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT {
                    if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                        unknown_reload_count += 1;
                        on_step(
                            "totp_next_timeout_reload",
                            "等待「Next」按钮超时（20s），正在重载 Authenticator 页面恢复...",
                        );
                        let _ = cdp
                            .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                            .await;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        captured_secret = None;
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            remaining_budget,
                        )
                        .await
                        {
                            return Ok(exit);
                        }
                        continue;
                    }
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_next_btn_timeout".to_string(),
                        message: "已提取密钥但超过 20 秒未找到「Next」按钮或验证码输入框"
                            .to_string(),
                    });
                }

                if let Err(exit) =
                    cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                {
                    return Ok(exit);
                }
            }

            TotpRotateStage::FillAndVerify => {
                let Some(secret) = captured_secret.clone() else {
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_secret_missing".to_string(),
                        message: "未能获取到新 2FA 密钥，已中止校验步骤".to_string(),
                    });
                };

                if !state.has_dialog {
                    // 若刚刚在 FillAndVerify（尚未点 Verify）遭遇突发 Reauth 返回主页面导致弹窗消失，复位到 OpenDialog 重走
                    if returned_from_reauth_in_fill {
                        returned_from_reauth_in_fill = false;
                        captured_secret = None;
                        verify_retried = false;
                        verify_submitted = false;
                        verify_submitted_at = None;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        on_step(
                            "totp_reopen_after_reauth",
                            "重验证返回后设置弹窗已重置，正在重新打开 2FA 设置弹窗...",
                        );
                        continue;
                    }
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_dialog_closed_before_verify".to_string(),
                        message: "尚未提交 6 位验证码前设置弹窗已关闭".to_string(),
                    });
                }
                returned_from_reauth_in_fill = false;

                let Some(input_box) = state.code_input_box else {
                    // 可能 Next 点击尚未生效，如仍在密钥页则回退再点 Next
                    if state.next_btn.is_some()
                        && extract_and_normalize_google_setup_key(
                            &state.key_candidates,
                            &state.dialog_text,
                        )
                        .is_ok()
                    {
                        stage = TotpRotateStage::ExtractAndNext;
                        stage_entered_at = Instant::now();
                    }
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                };

                // 在点击 Verify 前记录当前页面是否已存在旧的 page_success_toast
                if state.page_success_toast {
                    had_preexisting_page_success = true;
                }

                let (code, remaining) = match generate_fresh_totp_code(
                    cdp,
                    control,
                    &secret,
                    remaining_budget,
                    on_step,
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(exit) => return Ok(exit),
                };
                last_verify_remaining = remaining;

                on_step(
                    "totp_submit_code",
                    if verify_retried {
                        "正在重填新周期 6 位验证码并点击「Verify」..."
                    } else {
                        "正在填入新 2FA 生成的 6 位验证码并点击「Verify」..."
                    },
                );

                let filled_ok =
                    fill_and_submit_totp_code(cdp, &code, input_box, state.verify_btn.as_ref())
                        .await?;
                if !filled_ok {
                    if let Err(exit) =
                        cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                verify_submitted = true;
                verify_submitted_at = Some(Instant::now());
                stage = TotpRotateStage::ConfirmDone;
                stage_entered_at = Instant::now();
                let post_submit_rem =
                    AUTO_DEADLINE.saturating_sub(auto_elapsed + segment_started.elapsed());
                if let Err(exit) =
                    cancellable_sleep(cdp, control, CLICK_SETTLE_DELAY, post_submit_rem).await
                {
                    return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
                }
            }

            TotpRotateStage::ConfirmDone => {
                let Some(secret) = captured_secret.clone() else {
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_secret_missing".to_string(),
                        message: "内部状态缺少新 2FA 密钥".to_string(),
                    });
                };

                // 1) 优先检查弹窗内明确错误
                if state.has_dialog && !state.dialog_error.is_empty() {
                    if is_wrong_code_error(&state.dialog_error) && !verify_retried {
                        verify_retried = true;
                        verify_submitted = false;
                        on_step(
                            "totp_retry_next_window",
                            "Google 提示验证码未通过，等待下一 30 秒周期后自动重试一次...",
                        );
                        let wait_secs = generate_totp(&secret)
                            .map(|r| (r.remaining as u64).saturating_add(1))
                            .unwrap_or_else(|_| (last_verify_remaining as u64).saturating_add(1))
                            .clamp(2, 32);
                        // 注意：此时 Google 已明确返回验证码错误（未生效），切换回 FillAndVerify 语义再睡眠，避免预算用尽误报 Ambiguous
                        verify_submitted_at = None;
                        stage = TotpRotateStage::FillAndVerify;
                        stage_entered_at = Instant::now();
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_secs(wait_secs),
                            remaining_budget,
                        )
                        .await
                        {
                            return Ok(exit);
                        }
                        continue;
                    }
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_verify_rejected".to_string(),
                        message: format!(
                            "Google 拒绝了新 2FA 验证码校验：{}",
                            state.dialog_error
                        ),
                    });
                }

                // 2) 严格生效判定：绝不把右上角 Close、背景旧 toast、错误页或意外关闭误判为 Confirmed
                if state.has_dialog {
                    // 弹窗仍在时：必须弹窗内明确出现 dialog_success_toast 且无错误，才允许点击 Done 或确认
                    if state.dialog_success_toast {
                        if let Some(done_btn) = state.done_btn.as_ref() {
                            on_step("totp_click_done", "检测到生效确认弹窗，正在点击「Done」...");
                            let _ =
                                click_totp_button_safely(cdp, TotpButtonKind::Done, Some(done_btn))
                                    .await;
                            let post_rem = AUTO_DEADLINE
                                .saturating_sub(auto_elapsed + segment_started.elapsed());
                            let _ = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(350),
                                post_rem,
                            )
                            .await;
                            on_step("totp_confirmed", "Google 已确认新 2FA 密钥生效");
                            return Ok(SecurityRotateStepOutcome::Confirmed {
                                value: secret,
                                detail: "Google 已确认新 2FA 密钥生效".to_string(),
                            });
                        }

                        if state.code_input_box.is_none() {
                            on_step("totp_confirmed", "Google 已确认新 2FA 密钥生效");
                            return Ok(SecurityRotateStepOutcome::Confirmed {
                                value: secret,
                                detail: "Google 已确认新 2FA 密钥生效".to_string(),
                            });
                        }
                    }
                } else {
                    // 弹窗已关闭：必须逐条核验全部前置条件 + 至少命中一条正生效证据
                    let base_url_and_clean_ok = verify_submitted
                        && is_myaccount_two_step_url(&state.url)
                        && !state.has_invalid_link_or_error
                        && state.dialog_error.is_empty();

                    if !base_url_and_clean_ok {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "提交新 2FA 验证码后弹窗关闭但当前页面状态不满足确认条件，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }

                    // 再次确认无风控死胡同信号
                    if check_terminal_dead_end(cdp).await.is_some() {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "提交新 2FA 验证码后页面出现身份/风控异常提示，无法确认是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }

                    let has_new_page_toast =
                        !had_preexisting_page_success && state.page_success_toast;
                    let transitioned_setup_to_change = initial_action_kind.as_deref()
                        == Some("setup")
                        && state.action_kind == "change";

                    if has_new_page_toast || transitioned_setup_to_change {
                        on_step("totp_confirmed", "设置弹窗已关闭，Google 已确认新 2FA 密钥生效");
                        return Ok(SecurityRotateStepOutcome::Confirmed {
                            value: secret,
                            detail: "Google 已确认新 2FA 密钥生效".to_string(),
                        });
                    }

                    // 无单独新 toast 且原本就是 change 流程：等待 1.2s 稳定后二次扫描核验主卡片完好无报错
                    let stable_rem =
                        AUTO_DEADLINE.saturating_sub(auto_elapsed + segment_started.elapsed());
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        CONFIRM_CLOSE_STABLE_DELAY,
                        stable_rem,
                    )
                    .await
                    {
                        return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
                    }

                    let stable_ok = match scan_authenticator_page(cdp).await {
                        Ok(stable_st) => {
                            let no_risk = check_terminal_dead_end(cdp).await.is_none();
                            let card_intact = (stable_st.action_btn.is_some()
                                && stable_st.action_kind == "change")
                                || stable_st.has_security_delay_hint
                                || (!had_preexisting_page_success && stable_st.page_success_toast);
                            no_risk
                                && is_myaccount_two_step_url(&stable_st.url)
                                && !stable_st.has_dialog
                                && !stable_st.has_invalid_link_or_error
                                && stable_st.dialog_error.is_empty()
                                && card_intact
                        }
                        Err(_) => false,
                    };

                    if stable_ok {
                        on_step(
                            "totp_confirmed",
                            "设置弹窗关闭且主卡片稳定无报错，Google 已确认新 2FA 密钥生效",
                        );
                        return Ok(SecurityRotateStepOutcome::Confirmed {
                            value: secret,
                            detail: "Google 已确认新 2FA 密钥生效".to_string(),
                        });
                    }

                    return Ok(SecurityRotateStepOutcome::Ambiguous {
                        candidate_value: secret,
                        reason: "提交新 2FA 验证码后弹窗已关闭，但稳定复核未确认主卡片生效状态，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                    });
                }

                // 3) 12 秒内仍未关闭且无明确错误 -> 返回 Ambiguous（不覆写旧密钥）
                if verify_submitted_at
                    .map(|t| t.elapsed() >= VERIFY_CONFIRM_TIMEOUT)
                    .unwrap_or(false)
                {
                    return Ok(SecurityRotateStepOutcome::Ambiguous {
                        candidate_value: secret,
                        reason: "已提交新 2FA 验证码但未能确认弹窗完成关闭，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                    });
                }

                if let Err(exit) =
                    cancellable_sleep(cdp, control, POLL_INTERVAL, remaining_budget).await
                {
                    return Ok(map_sleep_exit_for_stage(stage, &captured_secret, exit));
                }
            }
        }
    }
}
