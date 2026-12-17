//! Google Authenticator 2FA 密钥自动换绑 / 新增状态机引擎
//!
//! 职责：
//! - 在已登录目标账号的可见浏览器 CDP 会话上自动访问
//!   `https://myaccount.google.com/two-step-verification/authenticator`，
//!   完成入口及步骤间突发 Reauth、弹窗操作、Base32 密钥抓取、跨周期防抖 / 时钟偏差补偿 6 位验证码校验与结果判定。
//! - 严格遵循「先确认后落库」：
//!   - 仅当 Google 页面确认新密钥已生效（弹窗内明确成功确认、或弹窗关闭且具备正向增量证据且无失败提示）才返回 `Confirmed`；
//!   - `change` 流程若弹窗静默关闭且无明确正向增量证据，一律返回 `Ambiguous { candidate_value, reason }` 交由上层保留恢复记录而绝不覆写旧密钥；
//!   - 一旦进入 `Verify` 提交阶段，任何后续 CDP 异常/断连/取消/超限均结合 `captured_secret` 转为 `Ambiguous`；
//!   - 全程绝不在日志或报错字符串中输出完整 2FA 密钥。

#![allow(dead_code)]

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
use crate::totp::{
    self, generate_totp, generate_totp_at, generate_totp_for_current_step, normalize_secret,
};

const AUTHENTICATOR_URL: &str = "https://myaccount.google.com/two-step-verification/authenticator";
const AUTO_DEADLINE: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
const VERIFY_CONFIRM_TIMEOUT: Duration = Duration::from_secs(12);
const STAGE_LOCAL_TIMEOUT: Duration = Duration::from_secs(20);
const CLICK_SETTLE_DELAY: Duration = Duration::from_millis(450);
const CONFIRM_CLOSE_STABLE_DELAY: Duration = Duration::from_millis(1200);
const RETRY_ERROR_GRACE_WINDOW: Duration = Duration::from_millis(1200);
const STALE_ERROR_IGNORE_WINDOW: Duration = Duration::from_millis(2200);
const STALE_UNMUTATED_ERROR_GRACE: Duration = Duration::from_secs(6);
const OVERVIEW_AUTO_NAV_WAIT: Duration = Duration::from_secs(3);
const MAX_MIDFLOW_REAUTHS: usize = 2;
const MAX_UNKNOWN_RELOADS: usize = 1;
const MAX_STAGE_BUTTON_RETRIES: usize = 3;
const MAX_FILL_RETRIES: usize = 3;
const MAX_CONFIRM_SCAN_TRANSIENT_ERRORS: usize = 4;
const MAX_2SV_POST_RESUME_POLLS: usize = 5;
const TOTP_FLIP_GUARD_REMAINING_SECS: u32 = 5;

/// 共享 DOM 工具与多语言按钮/状态模式（单一真源，消除三份 JS 副本漂移）
const SHARED_DOM_HELPERS_JS: &str = r##"
  const INVISIBLE_BIDI_RE = /[\u200B-\u200F\u202A-\u202E\u2066-\u2069\uFEFF]/g;

  function stripInvisible(s) {
    return String(s || '').replace(INVISIBLE_BIDI_RE, '');
  }

  function normText(s) {
    return stripInvisible(s)
      .replace(/\u00a0/g, ' ')
      .replace(/[\u2018\u2019\u2032`]/g, "'")
      .replace(/\s+/g, ' ')
      .trim();
  }

  function hasHiddenOrInertAncestor(el) {
    let cur = el;
    let depth = 0;
    while (cur && cur.nodeType === 1 && depth < 32) {
      if (cur.hasAttribute && (cur.hasAttribute('inert') || cur.getAttribute('aria-hidden') === 'true')) {
        return true;
      }
      const st = window.getComputedStyle(cur);
      if (!st) return true;
      if (st.display === 'none' || st.visibility === 'hidden') return true;
      if (parseFloat(st.opacity || '1') < 0.05) return true;
      cur = cur.parentElement;
      depth++;
    }
    return false;
  }

  function isShown(el, requireInViewport) {
    if (!el || el.nodeType !== 1) return false;
    if (el.disabled || (el.matches && el.matches(':disabled'))) return false;
    if (el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'hidden') return false;
    if (el.getAttribute && (el.getAttribute('aria-hidden') === 'true' || el.getAttribute('aria-disabled') === 'true')) {
      return false;
    }
    if (el.closest && el.closest('[aria-hidden="true"], [inert]')) return false;
    if (hasHiddenOrInertAncestor(el)) return false;
    const style = window.getComputedStyle(el);
    if (!style) return false;
    if (style.pointerEvents === 'none') return false;
    const r = el.getBoundingClientRect();
    if (r.width < 6 || r.height < 6) return false;
    if (r.right < -4 || r.bottom < -4) return false;
    if (requireInViewport) {
      const vw = window.innerWidth || document.documentElement.clientWidth || 1920;
      const vh = window.innerHeight || document.documentElement.clientHeight || 1080;
      if (r.right <= 0 || r.bottom <= 0 || r.left >= vw || r.top >= vh) return false;
    }
    return true;
  }

  function effectiveZIndex(el) {
    let maxZ = 0;
    let cur = el;
    let depth = 0;
    while (cur && cur.nodeType === 1 && depth < 24) {
      const st = window.getComputedStyle(cur);
      if (st && st.zIndex && st.zIndex !== 'auto') {
        const z = parseInt(st.zIndex, 10);
        if (!Number.isNaN(z) && z > maxZ) maxZ = z;
      }
      cur = cur.parentElement;
      depth++;
    }
    return maxZ;
  }

  function pickActiveDialog() {
    const vw = window.innerWidth || document.documentElement.clientWidth || 1920;
    const vh = window.innerHeight || document.documentElement.clientHeight || 1080;
    const rawDialogs = Array.from(document.querySelectorAll('div[role="dialog"], [role="dialog"], [aria-modal="true"]'));
    const candidates = [];
    for (let idx = 0; idx < rawDialogs.length; idx++) {
      const d = rawDialogs[idx];
      if (!isShown(d, true)) continue;
      const r = d.getBoundingClientRect();
      if (r.width < 180 || r.height < 120) continue;
      const ariaModal = (d.getAttribute && d.getAttribute('aria-modal') === 'true')
        || Boolean(d.querySelector && d.querySelector('[aria-modal="true"]'));
      const cx = Math.max(1, Math.min(vw - 2, Math.round(r.left + r.width / 2)));
      const cy = Math.max(1, Math.min(vh - 2, Math.round(r.top + r.height / 2)));
      let centerHit = false;
      try {
        const topEl = document.elementFromPoint(cx, cy);
        centerHit = Boolean(topEl && (topEl === d || d.contains(topEl)));
      } catch (_) {}
      const z = effectiveZIndex(d);
      candidates.push({ d, ariaModal, centerHit, z, idx });
    }
    if (candidates.length === 0) return null;
    candidates.sort((a, b) => {
      if (a.centerHit !== b.centerHit) return a.centerHit ? 1 : -1;
      if (a.ariaModal !== b.ariaModal) return a.ariaModal ? 1 : -1;
      if (a.z !== b.z) return a.z - b.z;
      return a.idx - b.idx;
    });
    return candidates[candidates.length - 1].d;
  }

  function centerOf(el) {
    const r = el.getBoundingClientRect();
    return [Math.round(r.left + r.width / 2), Math.round(r.top + r.height / 2)];
  }

  function getMatchLabels(el) {
    const labels = [];
    const seen = new Set();
    const push = (v) => {
      const t = normText(v);
      if (t && t.length <= 100 && !seen.has(t)) {
        seen.add(t);
        labels.push(t);
      }
    };
    if (el.getAttribute) {
      push(el.getAttribute('aria-label'));
      push(el.getAttribute('title'));
    }
    push(el.innerText);
    push(el.textContent);
    return labels;
  }

  function hasClickableSemantics(el) {
    if (!el || el.nodeType !== 1) return false;
    if (el.getAttribute) {
      const ti = el.getAttribute('tabindex');
      if (ti !== null && ti !== '-1') return true;
      if (el.getAttribute('jsaction') || el.getAttribute('onclick') || el.getAttribute('data-action')) return true;
    }
    const st = window.getComputedStyle(el);
    return Boolean(st && st.cursor === 'pointer');
  }

  function clickTargetOf(el) {
    if (!el) return null;
    const interactive = el.closest
      ? el.closest('button, a, [role="button"], [role="link"], [aria-disabled="true"], [disabled]')
      : null;
    if (interactive) {
      return isShown(interactive, false) ? interactive : null;
    }
    return isShown(el, false) ? el : null;
  }

  function findButtonEl(root, exactList, includesList) {
    const scope = root || document;
    const interactiveSelector = 'button, a, [role="button"], [role="link"]';
    const ancestorSelector = 'button, a, [role="button"], [role="link"], [aria-disabled="true"], [disabled]';

    // 第 1 轮：优先扫描真实交互元素，同时独立检查 aria-label 与可见文本
    const interactiveNodes = Array.from(scope.querySelectorAll(interactiveSelector));
    let interactiveFallback = null;
    for (const el of interactiveNodes) {
      if (!isShown(el, false)) continue;
      const target = clickTargetOf(el);
      if (!target || !isShown(target, false)) continue;
      const labels = getMatchLabels(el);
      if (labels.length === 0) continue;
      for (const raw of labels) {
        const low = raw.toLowerCase();
        if (exactList.includes(low)) {
          return { el: target, text: raw };
        }
      }
      if (!interactiveFallback && includesList.length > 0) {
        for (const raw of labels) {
          const low = raw.toLowerCase();
          if (includesList.some((p) => low.includes(p))) {
            interactiveFallback = { el: target, text: raw };
            break;
          }
        }
      }
    }
    if (interactiveFallback) return interactiveFallback;

    // 第 2 轮：兜底 span / div，严禁穿透禁用按钮祖先，且纯文本节点须具备明确交互语义
    const fallbackNodes = Array.from(scope.querySelectorAll('span, div'));
    let fallback = null;
    for (const el of fallbackNodes) {
      if (!isShown(el, false)) continue;
      if (el.querySelector && el.querySelector(interactiveSelector)) continue;
      const ancestor = el.closest ? el.closest(ancestorSelector) : null;
      let target = null;
      if (ancestor) {
        if (!isShown(ancestor, false)) continue;
        target = ancestor;
      } else {
        if (!hasClickableSemantics(el)) continue;
        target = el;
      }
      const labels = getMatchLabels(el);
      if (labels.length === 0) continue;
      for (const raw of labels) {
        const low = raw.toLowerCase();
        if (exactList.includes(low)) {
          return { el: target, text: raw };
        }
      }
      if (!fallback && includesList.length > 0) {
        const isInteractive = target.matches && target.matches(interactiveSelector);
        for (const raw of labels) {
          const low = raw.toLowerCase();
          if (includesList.some((p) => low.includes(p)) && (isInteractive || raw.length <= 48)) {
            fallback = { el: target, text: raw };
            break;
          }
        }
      }
    }
    return fallback;
  }

  const CHANGE_EXACT = [
    'change authenticator app',
    '更改身份验证器应用',
    '更改验证器应用',
    '更换身份验证器应用',
    '更换验证器应用',
    '换用身份验证器应用',
    '变更验证器应用',
    '變更驗證器應用程式',
    '變更驗證器應用',
    '認証システム アプリを変更',
    '認証システムアプリを変更',
    'otp 앱 변경',
    'google otp 앱 변경',
    'сменить приложение authenticator',
    'изменить приложение authenticator',
    'cambiar aplicación de autenticación',
    'cambiar la app de autenticación',
    'changer d\'application d\'authentification',
    'authentifikator-app ändern',
    'alterar app autenticador',
    'thay đổi ứng dụng xác thực',
    'ubah aplikasi autentikator',
    'เปลี่ยนแอป authenticator'
  ];
  const CHANGE_INCLUDES = [
    'change authenticator app',
    'change authenticator',
    '更改身份验证器',
    '更改验证器',
    '更换身份验证器',
    '更换验证器',
    '换用身份验证器',
    '變更驗證器',
    '認証システム',
    'otp 앱 변경',
    'сменить приложение authenticator',
    'изменить приложение authenticator',
    'cambiar aplicación de autenticación',
    'cambiar la app de autenticación',
    'changer d\'application d\'authentification',
    'authentifikator-app ändern',
    'alterar app autenticador',
    'thay đổi ứng dụng xác thực',
    'ubah aplikasi autentikator'
  ];
  const SETUP_EXACT = [
    'set up authenticator',
    'set up authenticator app',
    'add authenticator',
    'add authenticator app',
    '设置身份验证器',
    '设置身份验证器应用',
    '设置验证器',
    '设置验证器应用',
    '添加身份验证器',
    '添加身份验证器应用',
    '添加验证器',
    '添加验证器应用',
    '設定驗證器',
    '設定驗證器應用程式',
    '新增驗證器',
    '新增驗證器應用程式',
    '認証システムを設定',
    '認証システム アプリを設定',
    '認証システムを追加',
    'otp 설정',
    'otp 앱 설정',
    'google otp 설정',
    'настроить authenticator',
    'добавить authenticator',
    'configurar autenticador',
    'configurar aplicación de autenticación',
    'añadir autenticador',
    'configurer l\'application d\'authentification',
    'authentifikator einrichten',
    'configurar app autenticador',
    'thiết lập ứng dụng xác thực',
    'siapkan aplikasi autentikator',
    'ตั้งค่าแอป authenticator'
  ];
  const SETUP_INCLUDES = [
    'set up authenticator',
    'add authenticator',
    '设置身份验证器',
    '设置验证器',
    '添加身份验证器',
    '添加验证器',
    '設定驗證器',
    '新增驗證器',
    '認証システムを設定',
    '認証システムを追加',
    'otp 설정',
    'настроить authenticator',
    'добавить authenticator',
    'configurar autenticador',
    'configurer l\'application',
    'authentifikator einrichten',
    'thiết lập ứng dụng xác thực',
    'siapkan aplikasi autentikator'
  ];
  const CANT_SCAN_EXACT = [
    "can't scan it?",
    "can't scan it",
    'enter a setup key',
    'enter setup key',
    '手动输入',
    '手動輸入',
    '输入设置密钥',
    '輸入設定金鑰',
    '无法扫描？',
    '无法扫描',
    '无法扫描二维码？',
    '无法扫描二维码',
    '无法扫描条形码？',
    '无法扫描条形码',
    '無法掃描？',
    '無法掃描',
    '無法掃描條碼？',
    '無法掃描條碼',
    'スキャンできない場合',
    'スキャンできませんか？',
    'セットアップ キーを入力',
    '스캔할 수 없나요?',
    '설정 키 입력',
    'не удается отсканировать?',
    'не удаётся отсканировать?',
    '¿no puedes escanearlo?',
    'no puedes escanearlo',
    'impossible de le scanner ?',
    'scan nicht möglich?',
    'não é possível ler?',
    'không thể quét?',
    'tidak dapat memindai?',
    'สแกนไม่ได้ใช่ไหม'
  ];
  const CANT_SCAN_INCLUDES = [
    "can't scan it",
    'cant scan it',
    'enter a setup key',
    'enter setup key',
    '手动输入',
    '手動輸入',
    '输入设置密钥',
    '輸入設定金鑰',
    '无法扫描',
    '無法掃描',
    'スキャンでき',
    '스캔할 수 없',
    'не удается отсканировать',
    'не удаётся отсканировать',
    'no puedes escanear',
    'impossible de le scanner',
    'scan nicht möglich',
    'não é possível ler',
    'không thể quét',
    'tidak dapat memindai'
  ];
  const NEXT_EXACT = [
    'next', 'continue', '下一步', '继续', '繼續',
    '次へ', '続行', '다음', '계속', 'далее', 'продолжить',
    'siguiente', 'continuar', 'suivant', 'weiter', 'fortfahren',
    'próximo', 'avançar', 'tiếp theo', 'berikutnya', 'ถัดไป'
  ];
  const VERIFY_EXACT = [
    'verify', 'confirm', 'save', '验证', '立即验证', '确认', '保存', '驗證', '確認', '儲存',
    '検証', '認証', '次へ', '확인', '인증', 'подтвердить', 'проверить', 'сохранить',
    'verificar', 'confirmar', 'guardar', 'vérifier', 'confirmer', 'enregistrer',
    'bestätigen', 'überprüfen', 'speichern', 'xác minh', 'verifikasi', 'ยืนยัน'
  ];
  const VERIFY_STRICT_EXACT = [
    'verify', 'confirm', '验证', '立即验证', '确认', '驗證', '確認',
    '検証', '認証', '확인', '인증', 'подтвердить', 'проверить',
    'verificar', 'confirmar', 'vérifier', 'confirmer',
    'bestätigen', 'überprüfen', 'xác minh', 'verifikasi', 'ยืนยัน'
  ];
  const DONE_EXACT = [
    'done', '完成', 'ok', '确定', '確定', '完了', '완료', 'готово',
    'listo', 'hecho', 'terminé', 'fertig', 'concluído', 'xong', 'selesai', 'เสร็จสิ้น'
  ];
  const OVERVIEW_AUTH_EXACT = [
    'authenticator',
    'authenticator app',
    'google authenticator',
    '身份验证器',
    '身份验证器应用',
    '验证器',
    '驗證器',
    '驗證器應用程式',
    '認証システム',
    'google otp',
    'otp',
    'приложение authenticator',
    'autenticador',
    'authentifikator'
  ];
  const OVERVIEW_AUTH_INCLUDES = [
    'authenticator',
    '身份验证器',
    '验证器',
    '驗證器',
    '認証システム',
    'google otp',
    'autenticador',
    'authentifikator'
  ];

  function findDialogCodeInput(dialog) {
    if (!dialog) return null;
    const sels = [
      'input[autocomplete="one-time-code"]',
      'input[inputmode="numeric"]',
      'input[type="tel"]',
      'input[type="text"]',
      'input:not([type="hidden"]):not([type="checkbox"]):not([type="radio"]):not([type="password"]):not([type="button"]):not([type="submit"]):not([type="search"])'
    ];
    for (const sel of sels) {
      let inputs = [];
      try { inputs = Array.from(dialog.querySelectorAll(sel)); } catch (_) { continue; }
      for (const inp of inputs) {
        if (!isShown(inp, false)) continue;
        if (inp.readOnly) continue;
        if ((inp.type || '').toLowerCase() === 'search') continue;
        if (inp.closest && inp.closest('[role="search"]')) continue;
        const role = (inp.getAttribute && inp.getAttribute('role') || '').toLowerCase();
        if (role === 'searchbox') continue;
        const ariaLabel = normText((inp.getAttribute && inp.getAttribute('aria-label')) || '').toLowerCase();
        const placeholder = normText((inp.getAttribute && inp.getAttribute('placeholder')) || '').toLowerCase();
        if (ariaLabel.includes('search') || ariaLabel.includes('搜索') || ariaLabel.includes('搜尋')
          || placeholder.includes('search') || placeholder.includes('搜索') || placeholder.includes('搜尋')) {
          continue;
        }
        if (inp.getAttribute && inp.getAttribute('tabindex') === '-1') continue;
        return inp;
      }
    }
    return null;
  }

  function findButtonByKind(kind, activeDialog) {
    if (kind === 'action') {
      const ch = findButtonEl(document, CHANGE_EXACT, CHANGE_INCLUDES);
      if (ch) return { el: ch.el, text: ch.text, actionKind: 'change' };
      const su = findButtonEl(document, SETUP_EXACT, SETUP_INCLUDES);
      if (su) return { el: su.el, text: su.text, actionKind: 'setup' };
      return null;
    }
    if (kind === 'overview_auth') {
      return findButtonEl(document, OVERVIEW_AUTH_EXACT, OVERVIEW_AUTH_INCLUDES);
    }
    if (!activeDialog) return null;
    if (kind === 'cant_scan') {
      return findButtonEl(activeDialog, CANT_SCAN_EXACT, CANT_SCAN_INCLUDES);
    }
    if (kind === 'next') {
      return findButtonEl(activeDialog, NEXT_EXACT, []);
    }
    if (kind === 'verify') {
      return findButtonEl(activeDialog, VERIFY_STRICT_EXACT, [])
        || findButtonEl(activeDialog, VERIFY_EXACT, []);
    }
    if (kind === 'done') {
      return findButtonEl(activeDialog, DONE_EXACT, []);
    }
    return null;
  }
"##;

fn build_scan_authenticator_page_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const url = String(window.location.href || '');
  const lowerUrl = url.toLowerCase();
  const title = String(document.title || '');
  const readyState = String(document.readyState || '');
  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = normText(bodyText).toLowerCase();

  // 页面加载繁忙检测
  let pageBusy = readyState !== 'complete';
  if (!pageBusy) {{
    const busyNodes = Array.from(document.querySelectorAll('[role="progressbar"], [aria-busy="true"]'));
    for (const bn of busyNodes) {{
      if (isShown(bn, true)) {{
        pageBusy = true;
        break;
      }}
    }}
  }}

  // 终端风控死胡同检测合并在同一次扫描中，消除每轮额外一次 CDP eval
  const hasCouldnt = bodyLower.includes("couldn't sign you in") || bodyLower.includes("could not sign you in");
  const hasNotSecurePhrase = bodyLower.includes('browser or app may not be secure')
    || bodyLower.includes('try using a different browser')
    || bodyLower.includes('此浏览器或应用可能不安全')
    || bodyLower.includes('该浏览器或应用可能不安全')
    || bodyLower.includes('瀏覽器或應用程式可能不安全');
  const hasBrowserNotSecure = (hasCouldnt && hasNotSecurePhrase)
    || bodyLower.includes('this browser or app may not be secure')
    || bodyLower.includes('browser or app may not be secure')
    || bodyLower.includes('此浏览器或应用可能不安全')
    || bodyLower.includes('该浏览器或应用可能不安全')
    || bodyLower.includes('浏览器或应用可能不安全')
    || bodyLower.includes('該瀏覽器或應用程式可能不安全')
    || bodyLower.includes('這個瀏覽器或應用程式可能不安全')
    || bodyLower.includes('此瀏覽器或應用程式可能不安全');

  const hasAccountDisabled = !hasBrowserNotSecure && (
    lowerUrl.includes('/disabled/')
    || bodyLower.includes('account has been disabled')
    || bodyLower.includes('your google account was disabled')
    || bodyLower.includes('账号已被停用')
    || bodyLower.includes('账户已被停用')
    || bodyLower.includes('帳戶已被停用')
    || bodyLower.includes('帳號已被停用')
  );

  const isIdentityDeadEndUrl = lowerUrl.includes('/signin/v2/deniedsigninrejected')
    || lowerUrl.includes('/signin/rejected')
    || lowerUrl.includes('/v3/signin/rejected');
  const hasIdentityDeadEndPhrase = bodyLower.includes("google couldn't verify this account belongs to you")
    || bodyLower.includes("couldn't verify it's you")
    || bodyLower.includes("we couldn't verify it's you")
    || bodyLower.includes("you didn't provide enough info")
    || bodyLower.includes('too many failed attempts')
    || bodyLower.includes('无法验证您的身份')
    || bodyLower.includes('无法验证这是您的账号')
    || bodyLower.includes('google 无法验证此账号归您所有')
    || bodyLower.includes('您提供的信息不足')
    || bodyLower.includes('失败尝试次数过多')
    || bodyLower.includes('無法驗證您的身分')
    || bodyLower.includes('google 無法驗證這個帳號屬於您')
    || bodyLower.includes('您提供的資訊不足')
    || bodyLower.includes('嘗試失敗次數過多');
  const hasIdentityUnverifiable = !hasBrowserNotSecure && (
    isIdentityDeadEndUrl || hasIdentityDeadEndPhrase
  );

  const isGoogleSecurityDomain = lowerUrl.includes('myaccount.google.com')
    || lowerUrl.includes('accounts.google.com');
  const hasSecurityChangeBlockedPhrase = bodyLower.includes("for your security, you can't change")
    || bodyLower.includes("you can't change this setting right now")
    || bodyLower.includes("you can't change your password right now")
    || (bodyLower.includes('unusual activity')
      && (bodyLower.includes('try again later') || bodyLower.includes("can't change")))
    || bodyLower.includes('由于存在异常活动')
    || bodyLower.includes('出于安全考虑，您目前无法更改')
    || bodyLower.includes('出于安全原因，您目前无法更改')
    || bodyLower.includes('你目前无法更改')
    || bodyLower.includes('目前无法更改此设置')
    || bodyLower.includes('基於安全考量，您目前無法變更')
    || bodyLower.includes('目前無法變更這項設定')
    || bodyLower.includes('为了保障您的账号安全，您目前无法更改')
    || bodyLower.includes('使用这台设备的时间还不够长')
    || bodyLower.includes('使用這部裝置的時間還不夠長')
    || bodyLower.includes("haven't used this device long enough");
  const hasSecurityChangeBlocked = !hasBrowserNotSecure
    && isGoogleSecurityDomain
    && hasSecurityChangeBlockedPhrase;

  // 查找最顶层可见模态弹窗
  const activeDialog = pickActiveDialog();
  const hasDialog = Boolean(activeDialog);
  const dialogText = activeDialog ? stripInvisible(activeDialog.innerText || activeDialog.textContent || '') : '';
  const dialogLower = normText(dialogText).toLowerCase();

  // 无弹窗时的入口操作按钮
  let actionBtn = null;
  let actionKind = '';
  let overviewAuthBtn = null;
  if (!hasDialog) {{
    const foundAction = findButtonByKind('action', null);
    if (foundAction) {{
      const pt = centerOf(foundAction.el);
      actionBtn = {{ x: pt[0], y: pt[1], text: foundAction.text }};
      actionKind = foundAction.actionKind;
    }} else {{
      const ov = findButtonByKind('overview_auth', null);
      if (ov) {{
        const pt = centerOf(ov.el);
        overviewAuthBtn = {{ x: pt[0], y: pt[1], text: ov.text }};
      }}
    }}
  }}

  // 采集主卡片元信息指纹（例如 "Added ..." / "Changed ..."，供 change 流程增量确认）
  let cardMetaFingerprint = '';
  if (!hasDialog) {{
    const mainArea = document.querySelector('main, [role="main"]') || document.body;
    if (mainArea) {{
      const lines = stripInvisible(mainArea.innerText || '')
        .split(/\r?\n/)
        .map(normText)
        .filter((ln) => ln.length >= 4 && ln.length <= 140);
      const metaHints = [
        'added', 'changed', 'updated', 'just now', 'today', 'authenticator',
        '添加', '更改', '更新', '刚刚', '新增', '變更', '剛剛', '验证器', '驗證器',
        '追加', '変更', '추가', '변경', 'добавлено', 'изменено'
      ];
      const matched = [];
      for (const ln of lines) {{
        const low = ln.toLowerCase();
        if (metaHints.some((h) => low.includes(h))) {{
          matched.push(ln);
          if (matched.length >= 12) break;
        }}
      }}
      cardMetaFingerprint = matched.join(' || ').slice(0, 600);
    }}
  }}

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
    || bodyLower.includes('2 段階認証プロセスを有効にする')
    || bodyLower.includes('2단계 인증 사용')
    || bodyLower.includes('включить двухэтапную аутентификацию')
    || bodyLower.includes('activar la verificación en dos pasos')
    || bodyLower.includes('activer la validation en deux étapes')
    || bodyLower.includes('bestätigung in zwei schritten aktivieren')
  );

  let cantScanBtn = null;
  let nextBtn = null;
  let verifyBtn = null;
  let doneBtn = null;
  let codeInputBox = null;
  const priorityKeyCandidates = [];
  const secondaryKeyCandidates = [];
  let dialogError = '';
  const dialogAlerts = [];

  if (activeDialog) {{
    const cs = findButtonByKind('cant_scan', activeDialog);
    if (cs) {{
      const pt = centerOf(cs.el);
      cantScanBtn = {{ x: pt[0], y: pt[1], text: cs.text }};
    }}
    const nx = findButtonByKind('next', activeDialog);
    if (nx) {{
      const pt = centerOf(nx.el);
      nextBtn = {{ x: pt[0], y: pt[1], text: nx.text }};
    }}
    const vf = findButtonByKind('verify', activeDialog);
    if (vf) {{
      const pt = centerOf(vf.el);
      verifyBtn = {{ x: pt[0], y: pt[1], text: vf.text }};
    }}
    const dn = findButtonByKind('done', activeDialog);
    if (dn) {{
      const pt = centerOf(dn.el);
      doneBtn = {{ x: pt[0], y: pt[1], text: dn.text }};
    }}

    const inp = findDialogCodeInput(activeDialog);
    if (inp) {{
      const pt = centerOf(inp);
      codeInputBox = {{ x: pt[0], y: pt[1], value: String(inp.value || '') }};
    }}

    // 拆分高权重与次级密钥候选，并支持 readonly input/textarea 与多短子元素分组密钥拼接
    const seenPri = new Set();
    const seenSec = new Set();
    const base32LikeRe = /^[A-Za-z2-7=\-\s]{{14,96}}$/;
    const pushCandidate = (bucket, seen, rawText) => {{
      const t = normText(rawText);
      if (t.length < 14 || t.length > 160) return;
      const low = t.toLowerCase();
      if (!low.includes('otpauth://') && !base32LikeRe.test(t) && !/[A-Za-z2-7]{{4}}(?:\s+[A-Za-z2-7]{{4}}){{3,}}/.test(t)) {{
        return;
      }}
      if (!seen.has(t)) {{
        seen.add(t);
        bucket.push(t);
      }}
    }};

    const priorityNodes = Array.from(
      activeDialog.querySelectorAll('strong, b, code, pre, [style*="font-weight"], input[readonly], textarea[readonly]')
    );
    for (const node of priorityNodes) {{
      if (!isShown(node, false)) continue;
      const val = (node.tagName === 'INPUT' || node.tagName === 'TEXTAREA')
        ? String(node.value || '')
        : (node.innerText || node.textContent || '');
      pushCandidate(priorityKeyCandidates, seenPri, val);
    }}

    // 采集由多个短子元素（如 4 字符 span 块）拼成的分组密钥容器
    const groupContainers = Array.from(activeDialog.querySelectorAll('div, p, span, li, strong, code'));
    for (const node of groupContainers) {{
      if (!isShown(node, false)) continue;
      if (node.children && node.children.length >= 4 && node.children.length <= 16) {{
        const parts = Array.from(node.children)
          .filter((c) => isShown(c, false))
          .map((c) => normText(c.innerText || c.textContent || ''))
          .filter(Boolean);
        if (parts.length >= 4 && parts.every((p) => /^[A-Za-z2-7=]{{2,8}}$/.test(p))) {{
          const st = window.getComputedStyle(node);
          const fw = st ? parseInt(st.fontWeight || '400', 10) : 400;
          const ff = st ? String(st.fontFamily || '').toLowerCase() : '';
          const joined = parts.join(' ');
          if (fw >= 600 || ff.includes('mono') || ff.includes('courier')) {{
            pushCandidate(priorityKeyCandidates, seenPri, joined);
          }} else {{
            pushCandidate(secondaryKeyCandidates, seenSec, joined);
          }}
        }}
      }}
    }}

    const secondaryNodes = Array.from(activeDialog.querySelectorAll('span, div, p, li'));
    for (const node of secondaryNodes) {{
      if (!isShown(node, false)) continue;
      if (node.children && node.children.length > 3) continue;
      const st = window.getComputedStyle(node);
      const fw = st ? parseInt(st.fontWeight || '400', 10) : 400;
      const ff = st ? String(st.fontFamily || '').toLowerCase() : '';
      const txt = node.innerText || node.textContent || '';
      if (fw >= 600 || ff.includes('mono') || ff.includes('courier')) {{
        pushCandidate(priorityKeyCandidates, seenPri, txt);
      }} else if (txt.trim().length <= 120) {{
        pushCandidate(secondaryKeyCandidates, seenSec, txt);
      }}
    }}

    // 弹窗内告警/错误节点（记录全部可见告警用于做基线 diff，忽略静态初始提示）
    const errSels = ['[role="alert"]', '[aria-live="assertive"]', '.o6cuMc', '.OyEIQ', '.Ekjuhf', '[jsname="B34EJ"]'];
    for (const sel of errSels) {{
      let nodes = [];
      try {{ nodes = Array.from(activeDialog.querySelectorAll(sel)); }} catch (_) {{ continue; }}
      for (const el of nodes) {{
        if (!isShown(el, false)) continue;
        const t = normText(el.innerText || el.textContent || '');
        if (t && t.length <= 240 && !dialogAlerts.includes(t)) {{
          dialogAlerts.push(t);
        }}
      }}
    }}
    const errParts = [...dialogAlerts];
    if (errParts.length === 0) {{
      const errorKeywords = [
        'wrong code',
        'invalid code',
        'incorrect code',
        'code is invalid',
        'is incorrect',
        "didn't work",
        'did not work',
        'something went wrong',
        "couldn't verify",
        "couldn't update",
        "couldn't save",
        'network error',
        '验证码错误',
        '验证码不正确',
        '验证码无效',
        '驗證碼錯誤',
        '驗證碼不正確',
        '驗證碼無效',
        '不正确',
        '不正確',
        '出错了',
        '出了点问题',
        '發生錯誤',
        'コードが正しくありません',
        '잘못된 코드',
        'неверный код',
        'código incorrecto',
        'code incorrect',
        'falscher code'
      ];
      if (errorKeywords.some((kw) => dialogLower.includes(kw))) {{
        const lines = dialogText.split(/\r?\n/).map(normText).filter(Boolean);
        for (const ln of lines) {{
          const lnLow = ln.toLowerCase();
          if (errorKeywords.some((kw) => lnLow.includes(kw))) {{
            errParts.push(ln.slice(0, 200));
            break;
          }}
        }}
      }}
    }}
    dialogError = errParts.join(' | ').slice(0, 300);
  }}

  // 页面级失败 snackbar / live region 检测（防止 change 流程失败静默关窗后误判成功）
  const pageFailurePhrases = [
    "couldn't update",
    "could not update",
    "couldn't save",
    "could not save",
    "couldn't change",
    "could not change",
    "couldn't set up",
    "could not set up",
    "couldn't add",
    'session expired',
    'your session has expired',
    'try again later',
    'something went wrong',
    'network error',
    'unable to save',
    'unable to update',
    'failed to update',
    'failed to save',
    '无法更新',
    '无法更改',
    '无法保存',
    '无法设置',
    '更新失败',
    '更改失败',
    '保存失败',
    '会话已过期',
    '出了点问题',
    '出错了',
    '請稍後再試',
    '请稍后再试',
    '無法更新',
    '無法變更',
    '無法儲存',
    '發生錯誤',
    '更新できませんでした',
    '업데이트할 수 없습니다',
    'не удалось обновить',
    'no se pudo actualizar',
    'impossible de mettre à jour',
    'konnte nicht aktualisiert werden'
  ];
  let pageFailureToast = '';
  const liveNodes = Array.from(document.querySelectorAll('[role="status"], [role="alert"], [aria-live]'));
  for (const el of liveNodes) {{
    if (activeDialog && activeDialog.contains(el)) continue;
    if (!isShown(el, false)) continue;
    const t = normText(el.innerText || el.textContent || '');
    if (!t || t.length > 260) continue;
    const low = t.toLowerCase();
    if (pageFailurePhrases.some((p) => low.includes(p))) {{
      pageFailureToast = t.slice(0, 240);
      break;
    }}
  }}

  // 拆分弹窗内与页面级生效提示（支持多语言）
  const successPhrases = [
    'authenticator app has been changed',
    'authenticator has been changed',
    'authenticator app changed',
    'authenticator app has been added',
    'authenticator has been added',
    'authenticator added',
    'authenticator app added',
    'authenticator app set up',
    'authenticator has been set up',
    'authenticator set up',
    'changed just now',
    'added just now',
    '身份验证器应用已更改',
    '已更改身份验证器应用',
    '已更换身份验证器',
    '已更改身份验证器',
    '已添加身份验证器',
    '已设置身份验证器',
    '验证器已更改',
    '验证器已添加',
    '验证器已设置',
    '已變更驗證器',
    '已新增驗證器',
    '已設定驗證器',
    '刚刚添加',
    '刚刚更改',
    '剛剛新增',
    '剛剛變更',
    '認証システム アプリを変更しました',
    '認証システムを追加しました',
    'otp 앱이 변경되었습니다',
    'otp 앱이 추가되었습니다',
    'приложение authenticator изменено',
    'приложение authenticator добавлено',
    'se cambió la app de autenticación',
    'se agregó la app de autenticación',
    'application d\'authentification modifiée',
    'authentifikator-app geändert'
  ];
  const dialogSuccessToast = Boolean(activeDialog) && successPhrases.some((p) => dialogLower.includes(p));
  const pageSuccessToast = successPhrases.some((p) => bodyLower.includes(p));

  const verifyAlertMutated = (window.__gmTotpVerifyProbe && typeof window.__gmTotpVerifyProbe.alertMutated === 'boolean')
    ? Boolean(window.__gmTotpVerifyProbe.alertMutated)
    : true;

  const hasSecurityDelayHint = bodyLower.includes("there's a security delay")
    || bodyLower.includes('security delay before you can use a new authenticator')
    || bodyLower.includes('安全延迟')
    || bodyLower.includes('安全延遲');

  const hasInvalidLinkOrError = lowerUrl.startsWith('chrome-error://')
    || lowerUrl === 'about:blank'
    || (!hasDialog && (
      bodyLower.includes('something went wrong')
      || bodyLower.includes('出了点问题')
      || bodyLower.includes('發生錯誤')
    ));

  return {{
    url,
    title,
    readyState,
    pageBusy,
    hasDialog,
    dialogText: dialogText.slice(0, 6000),
    actionBtn,
    actionKind,
    overviewAuthBtn,
    cardMetaFingerprint,
    needsTurnOn2sv,
    cantScanBtn,
    priorityKeyCandidates: priorityKeyCandidates.slice(0, 40),
    secondaryKeyCandidates: secondaryKeyCandidates.slice(0, 40),
    nextBtn,
    codeInputBox,
    verifyBtn,
    doneBtn,
    dialogError,
    dialogAlerts: dialogAlerts.slice(0, 12),
    verifyAlertMutated,
    dialogSuccessToast,
    pageSuccessToast,
    pageFailureToast,
    hasSecurityDelayHint,
    hasInvalidLinkOrError,
    hasAccountDisabled,
    hasIdentityUnverifiable,
    hasSecurityChangeBlocked
  }};
}})()"##,
        helpers = SHARED_DOM_HELPERS_JS
    )
}

fn build_install_totp_verify_probe_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  try {{
    if (window.__gmTotpVerifyProbe && typeof window.__gmTotpVerifyProbe.disconnect === 'function') {{
      window.__gmTotpVerifyProbe.disconnect();
    }}
  }} catch (_) {{}}
  const activeDialog = pickActiveDialog();
  if (!activeDialog) {{
    window.__gmTotpVerifyProbe = {{ alertMutated: false, disconnect() {{}} }};
    return false;
  }}
  const probe = {{
    alertMutated: false,
    observer: null,
    disconnect() {{
      try {{ if (this.observer) this.observer.disconnect(); }} catch (_) {{}}
      this.observer = null;
    }}
  }};
  const errSel = '[role="alert"], [aria-live="assertive"], .o6cuMc, .OyEIQ, .Ekjuhf, [jsname="B34EJ"]';
  const describedErrorNodes = new Set();
  const rootNode = (activeDialog.getRootNode && activeDialog.getRootNode()) || document;
  try {{
    const describedInputs = Array.from(activeDialog.querySelectorAll('input[aria-describedby]'));
    for (const inp of describedInputs) {{
      const rawIds = String(inp.getAttribute('aria-describedby') || '').trim();
      if (!rawIds) continue;
      for (const id of rawIds.split(/\s+/)) {{
        if (!id) continue;
        let target = null;
        try {{
          if (rootNode && typeof rootNode.getElementById === 'function') {{
            target = rootNode.getElementById(id);
          }}
          if (!target && typeof document.getElementById === 'function') {{
            target = document.getElementById(id);
          }}
        }} catch (_) {{}}
        if (target && activeDialog.contains(target)) {{
          describedErrorNodes.add(target);
        }}
      }}
    }}
  }} catch (_) {{}}

  const isDescribedByError = (el) => {{
    if (!el || describedErrorNodes.size === 0) return false;
    for (const dn of describedErrorNodes) {{
      if (dn === el || (dn.contains && dn.contains(el))) return true;
    }}
    return false;
  }};
  const containsDescribedByError = (el) => {{
    if (!el || describedErrorNodes.size === 0) return false;
    for (const dn of describedErrorNodes) {{
      if (dn === el || (el.contains && el.contains(dn))) return true;
    }}
    return false;
  }};
  // 仅判断节点自身或其祖先属于错误区域（绝不向下 querySelector，避免向 activeDialog 挂载无关子节点误触发）
  const isInsideError = (node) => {{
    if (!node) return false;
    const el = node.nodeType === 1 ? node : node.parentElement;
    if (!el || !el.matches) return false;
    return el.matches(errSel) || Boolean(el.closest && el.closest(errSel)) || isDescribedByError(el);
  }};
  // 仅用于 childList 的 addedNodes / removedNodes，检测被整棵插入或移除的子树是否包含错误容器
  const containsError = (node) => {{
    if (!node) return false;
    if (isInsideError(node)) return true;
    if (node.nodeType !== 1) return false;
    return Boolean(node.querySelector && node.querySelector(errSel)) || containsDescribedByError(node);
  }};

  const observedErrorTargets = new Set();
  try {{
    const obs = new MutationObserver((mutations) => {{
      for (const m of mutations) {{
        if (m.type === 'characterData') {{
          if (isInsideError(m.target)) {{
            probe.alertMutated = true;
            break;
          }}
        }} else if (m.type === 'attributes') {{
          if (m.attributeName === 'aria-invalid') {{
            if (m.target && m.target.getAttribute && m.target.getAttribute('aria-invalid') === 'true') {{
              probe.alertMutated = true;
              break;
            }}
          }} else if (
            (m.attributeName === 'aria-hidden'
              || m.attributeName === 'class'
              || m.attributeName === 'style'
              || m.attributeName === 'hidden')
            && isInsideError(m.target)
          ) {{
            probe.alertMutated = true;
            break;
          }}
        }} else if (m.type === 'childList') {{
          if (isInsideError(m.target)) {{
            probe.alertMutated = true;
            break;
          }}
          for (const n of m.addedNodes || []) {{
            if (containsError(n)) {{
              probe.alertMutated = true;
              break;
            }}
          }}
          if (probe.alertMutated) break;
          for (const n of m.removedNodes || []) {{
            if (containsError(n)) {{
              probe.alertMutated = true;
              break;
            }}
          }}
          if (probe.alertMutated) break;
        }}
      }}
    }});
    obs.observe(activeDialog, {{
      subtree: true,
      childList: true,
      characterData: true,
      attributes: true,
      attributeFilter: ['aria-invalid', 'aria-hidden']
    }});
    try {{
      for (const el of Array.from(activeDialog.querySelectorAll(errSel))) {{
        observedErrorTargets.add(el);
      }}
    }} catch (_) {{}}
    for (const dn of describedErrorNodes) {{
      observedErrorTargets.add(dn);
    }}
    for (const errNode of observedErrorTargets) {{
      try {{
        obs.observe(errNode, {{
          attributes: true,
          attributeFilter: ['class', 'style', 'hidden', 'aria-hidden']
        }});
      }} catch (_) {{}}
    }}
    probe.observer = obs;
  }} catch (_) {{
    probe.alertMutated = true;
  }}
  window.__gmTotpVerifyProbe = probe;
  return true;
}})()"##,
        helpers = SHARED_DOM_HELPERS_JS
    )
}

fn build_dialog_code_input_selector_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const activeDialog = pickActiveDialog();
  if (!activeDialog) return null;
  return findDialogCodeInput(activeDialog);
}})()"##,
        helpers = SHARED_DOM_HELPERS_JS
    )
}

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
    page_busy: bool,
    has_dialog: bool,
    dialog_text: String,
    action_btn: Option<PointBtn>,
    action_kind: String,
    overview_auth_btn: Option<PointBtn>,
    card_meta_fingerprint: String,
    needs_turn_on_2sv: bool,
    cant_scan_btn: Option<PointBtn>,
    priority_key_candidates: Vec<String>,
    secondary_key_candidates: Vec<String>,
    next_btn: Option<PointBtn>,
    code_input_box: Option<(f64, f64)>,
    verify_btn: Option<PointBtn>,
    done_btn: Option<PointBtn>,
    dialog_error: String,
    dialog_alerts: Vec<String>,
    verify_alert_mutated: bool,
    dialog_success_toast: bool,
    page_success_toast: bool,
    page_failure_toast: String,
    has_security_delay_hint: bool,
    has_invalid_link_or_error: bool,
    has_account_disabled: bool,
    has_identity_unverifiable: bool,
    has_security_change_blocked: bool,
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
    OverviewAuth,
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
    "copy",
    "done",
    "save",
    "open",
    "menu",
    "help",
];

fn strip_bidi_and_invisible(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\u{00A0}' { ' ' } else { c })
        .filter(|&c| {
            !matches!(
                c,
                '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{FEFF}'
            )
        })
        .collect()
}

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

/// 判断纯字母单 token 是否疑似英文长单词/拼接词（高元音比例 + 常见词根），用于收窄形态 B 假阳性
fn looks_like_plain_english_word(tok: &str) -> bool {
    if tok.chars().any(|c| matches!(c, '2'..='7')) {
        return false;
    }
    let low = tok.to_ascii_lowercase();
    if SETUP_KEY_UI_BLACKLIST_WORDS
        .iter()
        .any(|w| w.len() >= 4 && low.contains(w))
    {
        return true;
    }
    let common_roots = [
        "tion", "ment", "ness", "able", "ible", "auth", "pass", "word", "mail", "user", "sign",
        "page", "link", "form", "text", "info", "view", "list", "card", "icon", "name", "type",
    ];
    if common_roots.iter().any(|r| low.contains(r)) {
        return true;
    }
    false
}

/// 评估单段候选文本的密钥可信度；返回 `Some((priority, normalized_secret))`
fn score_and_validate_setup_key_segment(raw: &str) -> Option<(u8, String)> {
    let cleaned_bidi = strip_bidi_and_invisible(raw);
    let trimmed = cleaned_bidi.trim();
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

    if is_valid_shape_a {
        // 16/20 位（4~5 组）含数字的随机分组密钥也可能偶发撞上 1 组 4 字母常见词（如 `code`/`time`/`next`/`back`），
        // 放行含数字的 4~5 组命中 1 词、以及 6+ 组命中 <= 2 词；纯字母分组只要命中黑名单即拒。
        if blacklist_hits > 0 {
            let allowed = if has_base32_digit && tokens.len() >= 6 {
                blacklist_hits <= 2
            } else if has_base32_digit && tokens.len() >= 4 {
                blacklist_hits <= 1
            } else {
                false
            };
            if !allowed {
                return None;
            }
        }
    } else {
        // 形态 B 单 token：命中黑名单直接拒；纯字母单 token 收窄假阳性（要求全大写或长度 >= 26 且不像英文词）
        if blacklist_hits > 0 {
            return None;
        }
        if !has_base32_digit {
            let is_all_upper = stripped.chars().all(|c| c.is_ascii_uppercase());
            if (!is_all_upper && stripped.len() < 26) || looks_like_plain_english_word(&stripped) {
                return None;
            }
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
        1
    };

    let normalized = normalize_secret(&stripped).ok()?;
    if !(16..=64).contains(&normalized.len()) {
        return None;
    }

    Some((priority, normalized))
}

/// 枚举一行中每个冒号（`:` / `：`）之后的片段，避免多冒号行用 `rfind` 截断真正的密钥
fn extract_colon_tails(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for (idx, ch) in line.char_indices() {
        if ch == ':' || ch == '：' {
            let tail = line[idx + ch.len_utf8()..].trim();
            if tail.len() >= 16 {
                out.push(tail);
            }
        }
    }
    out
}

/// 行内滑窗提取连续 `>= 4` 组 4 字符分组 Base32 子串（免疫前后说明词、末尾句号及同节点 Copy 按钮文本）
fn extract_inline_grouped_key_windows(line: &str) -> Vec<String> {
    let cleaned = strip_bidi_and_invisible(line);
    let raw_tokens: Vec<&str> = cleaned.split_whitespace().collect();
    if raw_tokens.len() < 4 {
        return Vec::new();
    }

    let is_group_tok = |s: &str, allow_short_or_pad: bool| -> bool {
        if s.is_empty() || s.len() > 4 {
            return false;
        }
        if allow_short_or_pad {
            let no_pad = s.trim_end_matches('=');
            !no_pad.contains('=')
                && (2..=4).contains(&no_pad.len())
                && no_pad.chars().all(|c| is_base32_char(c) && c != '=')
        } else {
            s.len() == 4 && s.chars().all(|c| is_base32_char(c) && c != '=')
        }
    };

    fn strip_edge_punct(tok: &str) -> &str {
        tok.trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | ';' | ':' | '：' | '。' | '(' | ')' | '[' | ']' | '"' | '\'' | '`'
            )
        })
    }

    let mut results = Vec::new();
    let mut i = 0;
    while i < raw_tokens.len() {
        let first = strip_edge_punct(raw_tokens[i]);
        if !is_group_tok(first, false) {
            i += 1;
            continue;
        }
        let mut run: Vec<&str> = vec![first];
        let mut j = i + 1;
        while j < raw_tokens.len() && run.len() < 16 {
            let raw_t = raw_tokens[j];
            let stripped = strip_edge_punct(raw_t);
            let had_trailing_punct = raw_t.len() != stripped.len();
            if is_group_tok(stripped, false) {
                run.push(stripped);
                j += 1;
                if had_trailing_punct {
                    break;
                }
            } else if run.len() >= 3 && is_group_tok(stripped, true) {
                run.push(stripped);
                j += 1;
                break;
            } else {
                break;
            }
        }
        if run.len() >= 4 {
            let candidate = run.join(" ");
            if has_consistent_ascii_case(&candidate) {
                results.push(candidate);
            } else {
                // 若首/尾混入了首字母大写的 UI 词（如 "Key" 或 "Copy"），裁掉首/尾再检查
                let mut trimmed_run = run.as_slice();
                while trimmed_run.len() >= 4
                    && !has_consistent_ascii_case(&trimmed_run.join(" "))
                {
                    if trimmed_run[0].chars().any(|c| c.is_ascii_uppercase())
                        && trimmed_run[0].chars().any(|c| c.is_ascii_lowercase())
                    {
                        trimmed_run = &trimmed_run[1..];
                    } else if let Some(last) = trimmed_run.last() {
                        if last.chars().any(|c| c.is_ascii_uppercase())
                            && last.chars().any(|c| c.is_ascii_lowercase())
                        {
                            trimmed_run = &trimmed_run[..trimmed_run.len() - 1];
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                if trimmed_run.len() >= 4 {
                    let sub = trimmed_run.join(" ");
                    if has_consistent_ascii_case(&sub) {
                        results.push(sub);
                    }
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    results
}

fn update_best_setup_key(
    best_candidate: &mut Option<(u8, bool, String)>,
    matched_only_old_secret: &mut bool,
    segment: &str,
    from_high_weight: bool,
    excluded_secret: Option<&str>,
) {
    if let Some((priority, normalized)) = score_and_validate_setup_key_segment(segment) {
        if let Some(old) = excluded_secret {
            if normalized.eq_ignore_ascii_case(old) {
                *matched_only_old_secret = true;
                return;
            }
        }
        let prefer_len_32 = normalized.len() == 32;
        let replace = match best_candidate.as_ref() {
            None => true,
            Some((best_p, best_hw, best_val)) => {
                let best_is_32 = best_val.len() == 32;
                (priority, from_high_weight, prefer_len_32, normalized.len())
                    > (*best_p, *best_hw, best_is_32, best_val.len())
            }
        };
        if replace {
            *best_candidate = Some((priority, from_high_weight, normalized));
        }
    }
}

fn scan_setup_key_line(
    best_candidate: &mut Option<(u8, bool, String)>,
    matched_only_old_secret: &mut bool,
    raw: &str,
    from_high_weight: bool,
    excluded_secret: Option<&str>,
) {
    let cleaned = strip_bidi_and_invisible(raw);
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return;
    }
    update_best_setup_key(
        best_candidate,
        matched_only_old_secret,
        trimmed,
        from_high_weight,
        excluded_secret,
    );
    for tail in extract_colon_tails(trimmed) {
        update_best_setup_key(
            best_candidate,
            matched_only_old_secret,
            tail,
            from_high_weight,
            excluded_secret,
        );
    }
    for win in extract_inline_grouped_key_windows(trimmed) {
        update_best_setup_key(
            best_candidate,
            matched_only_old_secret,
            &win,
            from_high_weight,
            excluded_secret,
        );
    }
}

fn extract_setup_key_with_tiers(
    priority_candidates: &[String],
    secondary_candidates: &[String],
    dialog_text: &str,
    excluded_secret: Option<&str>,
) -> Result<String, String> {
    let mut best_candidate: Option<(u8, bool, String)> = None;
    let mut matched_only_old_secret = false;

    // 1) 优先扫描加粗/等宽/readonly 等高权重候选片段
    for raw in priority_candidates {
        scan_setup_key_line(
            &mut best_candidate,
            &mut matched_only_old_secret,
            raw,
            true,
            excluded_secret,
        );
    }

    if let Some((priority, true, secret)) = &best_candidate {
        if *priority >= 4 {
            return Ok(secret.clone());
        }
    }

    // 2) 扫描次级 DOM 候选片段（from_high_weight = false）
    for raw in secondary_candidates {
        scan_setup_key_line(
            &mut best_candidate,
            &mut matched_only_old_secret,
            raw,
            false,
            excluded_secret,
        );
    }

    // 3) 兜底逐行扫描完整 dialog_text
    for line in dialog_text.lines() {
        scan_setup_key_line(
            &mut best_candidate,
            &mut matched_only_old_secret,
            line,
            false,
            excluded_secret,
        );
    }

    match best_candidate {
        Some((_, _, secret)) => Ok(secret),
        None if matched_only_old_secret => {
            Err("识别到的 2FA 密钥与当前旧密钥相同，拒绝重复写入".to_string())
        }
        None => Err("未在 Google Authenticator 设置弹窗中识别到有效的 Base32 密钥".to_string()),
    }
}

/// 从 Google Authenticator 弹窗文本中提取并规范化 Base32 密钥（纯 Rust 兜底解析器，兼供独立验证）
pub fn extract_and_normalize_google_setup_key(
    candidates: &[String],
    dialog_text: &str,
) -> Result<String, String> {
    extract_setup_key_with_tiers(candidates, &[], dialog_text, None)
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

fn parse_string_array(val: &serde_json::Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

async fn scan_authenticator_page(cdp: &CdpClient) -> Result<AuthenticatorPageState, String> {
    let script = build_scan_authenticator_page_js();
    let val = cdp.eval_json(&script).await?;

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
        page_busy: val
            .get("pageBusy")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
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
        overview_auth_btn: val.get("overviewAuthBtn").and_then(parse_point_btn),
        card_meta_fingerprint: val
            .get("cardMetaFingerprint")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        needs_turn_on_2sv: val
            .get("needsTurnOn2sv")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        cant_scan_btn: val.get("cantScanBtn").and_then(parse_point_btn),
        priority_key_candidates: parse_string_array(&val, "priorityKeyCandidates"),
        secondary_key_candidates: parse_string_array(&val, "secondaryKeyCandidates"),
        next_btn: val.get("nextBtn").and_then(parse_point_btn),
        code_input_box: val.get("codeInputBox").and_then(parse_code_input_box),
        verify_btn: val.get("verifyBtn").and_then(parse_point_btn),
        done_btn: val.get("doneBtn").and_then(parse_point_btn),
        dialog_error: val
            .get("dialogError")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        dialog_alerts: parse_string_array(&val, "dialogAlerts"),
        verify_alert_mutated: val
            .get("verifyAlertMutated")
            .and_then(|v| v.as_bool())
            .unwrap_or(true),
        dialog_success_toast: val
            .get("dialogSuccessToast")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        page_success_toast: val
            .get("pageSuccessToast")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        page_failure_toast: val
            .get("pageFailureToast")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string(),
        has_security_delay_hint: val
            .get("hasSecurityDelayHint")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        has_invalid_link_or_error: val
            .get("hasInvalidLinkOrError")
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
    })
}

fn is_accounts_reauth_url(url: &str) -> bool {
    let low = url.to_ascii_lowercase();
    low.starts_with("https://accounts.google.com/") || low.starts_with("http://accounts.google.com/")
}

fn parse_myaccount_path(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return None;
    }
    Some(parsed.path().to_ascii_lowercase())
}

/// 精确判断是否为 Authenticator 子页（兼容 `/u/0/` 多账号前缀）
fn is_myaccount_authenticator_subpage(url: &str) -> bool {
    let Some(path) = parse_myaccount_path(url) else {
        return false;
    };
    path.contains("/two-step-verification/authenticator")
}

/// 判断是否为 2SV 总览页（非 `/authenticator` 子页，兼容 `/u/0/` 与 `/signinoptions/twosv`）
fn is_myaccount_2sv_overview_url(url: &str) -> bool {
    let Some(path) = parse_myaccount_path(url) else {
        return false;
    };
    if path.contains("/two-step-verification/authenticator") {
        return false;
    }
    path.contains("/two-step-verification")
        || path.contains("/signinoptions/two-step-verification")
        || path.contains("/signinoptions/twosv")
}

/// 判断是否位于 myaccount 的 2SV / Authenticator 相关页面（兼容 `/u/<n>/` 与旧版 `/signinoptions/twosv`）
fn is_myaccount_two_step_url(url: &str) -> bool {
    is_myaccount_authenticator_subpage(url) || is_myaccount_2sv_overview_url(url)
}

/// 兼容旧名：判断当前是否在允许的 Authenticator 或 2SV 总览页域内
fn is_myaccount_authenticator_url(url: &str) -> bool {
    is_myaccount_two_step_url(url)
}

/// 根据已扫描页面状态零额外开销判定终端风控死胡同
fn terminal_dead_end_from_state(state: &AuthenticatorPageState) -> Option<SecurityRotateStepOutcome> {
    if state.has_account_disabled {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "account_disabled".to_string(),
            message: "Google 提示该账号已被停用，已立即终止 2FA 换绑".to_string(),
            is_risk_signal: true,
        });
    }
    if state.has_identity_unverifiable {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "identity_unverifiable".to_string(),
            message: "Google 提示无法验证您的身份，无法继续修改 2FA 密钥".to_string(),
            is_risk_signal: true,
        });
    }
    if state.has_security_change_blocked {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "security_change_blocked".to_string(),
            message: "Google 风控拦截了当前安全设置变更，已立即终止".to_string(),
            is_risk_signal: true,
        });
    }
    None
}

/// 入口或人工接管恢复时使用的完整 `scan_page_snapshot` 死胡同复核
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

fn button_kind_str(kind: TotpButtonKind) -> &'static str {
    match kind {
        TotpButtonKind::Action => "action",
        TotpButtonKind::OverviewAuth => "overview_auth",
        TotpButtonKind::CantScan => "cant_scan",
        TotpButtonKind::Next => "next",
        TotpButtonKind::Verify => "verify",
        TotpButtonKind::Done => "done",
    }
}

/// 生成与 `SCAN_AUTHENTICATOR_PAGE_JS` 共享同一份定位助手的滚动脚本
fn build_locate_and_scroll_button_js(kind: TotpButtonKind) -> String {
    let kind_json =
        serde_json::to_string(button_kind_str(kind)).unwrap_or_else(|_| "\"action\"".to_string());
    format!(
        r##"((kind) => {{
{helpers}
  const activeDialog = pickActiveDialog();
  const found = findButtonByKind(kind, activeDialog);
  if (!found || !found.el) return {{ found: false }};
  try {{
    found.el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }});
  }} catch (_) {{
    try {{ found.el.scrollIntoView(true); }} catch (_) {{}}
  }}
  return {{ found: true }};
}})({kind_json})"##,
        helpers = SHARED_DOM_HELPERS_JS,
        kind_json = kind_json
    )
}

/// 滚动后重新测量目标按钮视口坐标、校验 `elementFromPoint` 并在无法坐标点击时触发 JS `el.click()` 兜底
fn build_measure_or_js_click_button_js(kind: TotpButtonKind) -> String {
    let kind_json =
        serde_json::to_string(button_kind_str(kind)).unwrap_or_else(|_| "\"action\"".to_string());
    format!(
        r##"((kind) => {{
{helpers}
  const activeDialog = pickActiveDialog();
  const found = findButtonByKind(kind, activeDialog);
  if (!found || !found.el) return {{ status: 'not_found' }};
  const target = found.el;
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
        helpers = SHARED_DOM_HELPERS_JS,
        kind_json = kind_json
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

/// 过滤掉弹窗打开时原本就存在的静态 `[role="alert"]` 提示，仅返回新增的动态错误文案
fn compute_effective_dialog_error(
    state: &AuthenticatorPageState,
    baseline_alerts: &[String],
) -> String {
    if !state.dialog_alerts.is_empty() {
        let novel: Vec<&str> = state
            .dialog_alerts
            .iter()
            .filter(|a| !baseline_alerts.iter().any(|b| b == *a))
            .map(String::as_str)
            .collect();
        if !novel.is_empty() {
            return novel.join(" | ");
        }
        // 全部告警均与打开弹窗时的静态告警完全一致，忽略静态提示
        return String::new();
    }
    state.dialog_error.clone()
}

/// 对可能拼入错误日志的弹窗文案脱敏，避免极端异常下泄露类似 Base32 密钥片段
fn sanitize_dialog_error_for_log(err: &str) -> String {
    let cleaned = strip_bidi_and_invisible(err);
    if score_and_validate_setup_key_segment(&cleaned).is_some()
        || !extract_inline_grouped_key_windows(&cleaned).is_empty()
    {
        return "<redacted dialog error>".to_string();
    }
    cleaned.chars().take(180).collect()
}

fn is_wrong_code_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("wrong code")
        || low.contains("invalid code")
        || low.contains("incorrect code")
        || low.contains("code is invalid")
        || low.contains("is incorrect")
        || low.contains("didn't work")
        || low.contains("did not work")
        || low.contains("验证码错误")
        || low.contains("验证码不正确")
        || low.contains("验证码无效")
        || low.contains("驗證碼錯誤")
        || low.contains("驗證碼不正確")
        || low.contains("驗證碼無效")
        || low.contains("不正确")
        || low.contains("不正確")
        || low.contains("コードが正しくありません")
        || low.contains("잘못된 코드")
        || low.contains("неверный код")
        || low.contains("código incorrecto")
        || low.contains("code incorrect")
        || low.contains("falscher code")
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
        "cancelled" => Some(SecurityRotateStepOutcome::Cancelled(
            if outcome.message.is_empty() {
                "用户取消了 2FA 换绑流程".to_string()
            } else {
                outcome.message
            },
        )),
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

/// 提交 6 位验证码进入 `ConfirmDone` 或历史上已执行过 Verify 提交后，
/// 任何取消 / 断连 / 突发 Reauth / 错误页 / 超时均转为 `Ambiguous` 保全候选密钥
fn maybe_ambiguous_after_verify(
    stage: TotpRotateStage,
    ever_submitted_verify: bool,
    captured_secret: &Option<String>,
    reason: String,
) -> Option<SecurityRotateStepOutcome> {
    if !matches!(stage, TotpRotateStage::ConfirmDone) && !ever_submitted_verify {
        return None;
    }
    captured_secret
        .as_ref()
        .map(|secret| SecurityRotateStepOutcome::Ambiguous {
            candidate_value: secret.clone(),
            reason,
        })
}

fn compute_remaining_budget(auto_elapsed: Duration, segment_started: Instant) -> Duration {
    AUTO_DEADLINE.saturating_sub(auto_elapsed + segment_started.elapsed())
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

/// 将 `cancellable_sleep` 的提前退出在 `ConfirmDone` 或已提交过 Verify 阶段统一映射为 `Ambiguous` 以保全候选密钥
fn map_sleep_exit_for_stage(
    stage: TotpRotateStage,
    ever_submitted_verify: bool,
    captured_secret: &Option<String>,
    exit: SecurityRotateStepOutcome,
) -> SecurityRotateStepOutcome {
    if !matches!(stage, TotpRotateStage::ConfirmDone) && !ever_submitted_verify {
        return exit;
    }
    let reason = match &exit {
        SecurityRotateStepOutcome::Cancelled(_) => "已提交新 2FA 验证码后收到取消/跳过指令，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
        SecurityRotateStepOutcome::TerminalFailed { reason_code, .. } if reason_code == "watchdog_timeout" => "已提交新 2FA 验证码后达到 180 秒看门狗上限，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
        _ => "已提交新 2FA 验证码后浏览器断开或状态异常，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
    };
    maybe_ambiguous_after_verify(stage, ever_submitted_verify, captured_secret, reason)
        .unwrap_or(exit)
}

/// 跨周期防抖生成 6 位 TOTP 验证码（接入进程级账号/密钥双索引防重放守卫；支持时钟偏移步长 `step_offset`：0=当前窗口，+1=未来30s，-1=过去30s）
/// 返回 `(code, remaining, used_step, waited)`；若 `waited == true`，调用方应回到主循环重扫页面后再填写提交。
#[allow(clippy::too_many_arguments)]
async fn generate_fresh_totp_code<FStep>(
    cdp: &CdpClient,
    control: &LoginControl,
    email: &str,
    normalized_secret: &str,
    step_offset: i64,
    auto_elapsed: Duration,
    segment_started: Instant,
    on_step: &mut FStep,
) -> Result<(String, u32, u64, bool), SecurityRotateStepOutcome>
where
    FStep: FnMut(&str, &str),
{
    if step_offset == 0 {
        let mut waited = false;
        for _ in 0..3 {
            let wait_opt = totp::totp_wait_secs_for_account(
                email,
                Some(normalized_secret),
                TOTP_FLIP_GUARD_REMAINING_SECS,
            )
            .map_err(|_| SecurityRotateStepOutcome::Failed {
                reason_code: "totp_generate_failed".to_string(),
                message: "系统时钟异常，无法生成 6 位验证码".to_string(),
            })?;

            if let Some((wait_secs, reason)) = wait_opt {
                waited = true;
                let msg = if reason.contains("同周期已使用") {
                    format!(
                        "该账号在本 30 秒周期已使用过 2FA（登录/重验证），正在等待进入下一 30 秒周期再提交新 2FA 校验（约 {} 秒）...",
                        wait_secs
                    )
                } else {
                    format!("等待当前 2FA 周期翻窗以防提交临界过期（约 {} 秒）...", wait_secs)
                };
                on_step("totp_wait_window", &msg);
                cancellable_sleep(
                    cdp,
                    control,
                    Duration::from_secs(wait_secs),
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await?;
                continue;
            }
            break;
        }

        let (res, used_step) = generate_totp_for_current_step(normalized_secret).map_err(|_| {
            SecurityRotateStepOutcome::Failed {
                reason_code: "totp_generate_failed".to_string(),
                message: "根据抓取的 2FA 密钥生成 6 位验证码失败".to_string(),
            }
        })?;
        return Ok((res.code, res.remaining, used_step, waited));
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| SecurityRotateStepOutcome::Failed {
            reason_code: "totp_generate_failed".to_string(),
            message: "系统时钟异常，无法生成 6 位验证码".to_string(),
        })?
        .as_secs();
    let shifted = if step_offset >= 0 {
        now.saturating_add((step_offset as u64).saturating_mul(30))
    } else {
        now.saturating_sub((step_offset.unsigned_abs()).saturating_mul(30))
    };
    let res = generate_totp_at(normalized_secret, shifted).map_err(|_| {
        SecurityRotateStepOutcome::Failed {
            reason_code: "totp_generate_failed".to_string(),
            message: "根据抓取的 2FA 密钥生成 6 位验证码失败".to_string(),
        }
    })?;
    Ok((res.code, res.remaining, shifted / 30, false))
}

/// 校验弹窗内 6 位验证码输入框已成功填入目标数字（兼容带自动格式化空格的 OTP 输入框）
async fn verify_dialog_code_input_digits(cdp: &CdpClient, code: &str) -> Result<bool, String> {
    let selector_js = build_dialog_code_input_selector_js();
    let code_json = serde_json::to_string(code).map_err(|e| format!("序列化验证码失败: {}", e))?;
    let expr = format!(
        r#"(() => {{
            const el = ({selector_js});
            if (!el) return false;
            const digits = String(el.value || '').replace(/\s+/g, '');
            return digits === {code_json} && /^\d{{6}}$/.test(digits);
        }})()"#
    );
    let val = cdp.eval_json(&expr).await?;
    Ok(val.as_bool().unwrap_or(false))
}

/// 确认焦点当前仍位于弹窗 6 位验证码输入框内（供 Enter 兜底前强守卫，杜绝误触 Cancel）
async fn focus_dialog_code_input_strict(cdp: &CdpClient) -> Result<bool, String> {
    let selector_js = build_dialog_code_input_selector_js();
    let expr = format!(
        r#"(() => {{
            const el = ({selector_js});
            if (!el) return false;
            try {{ el.focus(); }} catch (_) {{}}
            return document.activeElement === el;
        }})()"#
    );
    let val = cdp.eval_json(&expr).await?;
    Ok(val.as_bool().unwrap_or(false))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubmitTotpOutcome {
    /// 输入框填充失败或未找到合法提交方式（确定未提交，可安全重试填表）
    NotSubmitted,
    /// 已尝试触发提交动作（点击 Verify 或在输入框聚焦态按 Enter）
    Submitted,
    /// 在触发 Verify 提交动作过程中发生 CDP 异常，无法确认服务端是否已收到请求
    SubmittedButUncertain,
}

/// 在弹窗内回填 6 位验证码并点击 Verify：
/// - 严禁无弹窗回退 `document`；
/// - 兼容带自动格式化空格的 OTP 输入框，并强制核验最终 DOM 值为 6 位纯数字且等于目标验证码；
/// - 点击 Verify 前注入轻量一次性 `MutationObserver` 探针 `window.__gmTotpVerifyProbe`，避免慢网误读残留旧错；
/// - 未命中 Verify 按钮时，仅在重新聚焦弹窗验证码输入框成功后才发 Enter，且失败返回 `NotSubmitted`；
/// - 一旦开始点击 Verify，后续任何 CDP 异常均返回 `SubmittedButUncertain` 以防新密钥丢失。
async fn fill_and_submit_totp_code(
    cdp: &CdpClient,
    code: &str,
    input_box: (f64, f64),
    verify_btn: Option<&PointBtn>,
) -> Result<SubmitTotpOutcome, String> {
    if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(SubmitTotpOutcome::NotSubmitted);
    }

    let selector_js = build_dialog_code_input_selector_js();
    let _filled = cdp
        .fill_input_without_submit(&selector_js, code, input_box.0, input_box.1)
        .await?;
    // 严格核验弹窗输入框的最终值（去空白后必须是精确匹配的 6 位纯数字）
    let effective_filled = verify_dialog_code_input_digits(cdp, code)
        .await
        .unwrap_or(false);
    if !effective_filled {
        return Ok(SubmitTotpOutcome::NotSubmitted);
    }

    // 在点击 Verify 前挂载轻量一次性 MutationObserver，检测弹窗错误区域是否真正发生新变更
    let probe_js = build_install_totp_verify_probe_js();
    let _ = cdp.eval_json(&probe_js).await;

    sleep(Duration::from_millis(120)).await;

    match click_totp_button_safely(cdp, TotpButtonKind::Verify, verify_btn).await {
        Ok(true) => return Ok(SubmitTotpOutcome::Submitted),
        Ok(false) => {}
        Err(_) => return Ok(SubmitTotpOutcome::SubmittedButUncertain),
    }

    // 兜底 1：若页面刚重绘丢失 Verify 按钮，重新扫描一次弹窗
    if let Ok(fresh) = scan_authenticator_page(cdp).await {
        if !fresh.has_dialog {
            return Ok(SubmitTotpOutcome::NotSubmitted);
        }
        if fresh.verify_btn.is_some() {
            match click_totp_button_safely(cdp, TotpButtonKind::Verify, fresh.verify_btn.as_ref())
                .await
            {
                Ok(true) => return Ok(SubmitTotpOutcome::Submitted),
                Ok(false) => {}
                Err(_) => return Ok(SubmitTotpOutcome::SubmittedButUncertain),
            }
        }
    }

    // 兜底 2：未命中 Verify 时，必须先确认焦点位于弹窗 6 位码输入框内才按 Enter，绝不盲按 Enter
    let focused_input = focus_dialog_code_input_strict(cdp).await.unwrap_or(false);
    if !focused_input {
        return Ok(SubmitTotpOutcome::NotSubmitted);
    }
    match cdp.press_enter().await {
        Ok(()) => Ok(SubmitTotpOutcome::Submitted),
        Err(_) => Ok(SubmitTotpOutcome::SubmittedButUncertain),
    }
}

/// 在已登录目标账号的可见浏览器 CDP 会话上自动换绑或新增 Google Authenticator 2FA 密钥，
/// 全程包含入口与步骤间突发 Reauth 拦截、32 位 Base32 密钥抓取、跨周期防抖与时钟偏差补偿 6 位验证码回填与提交歧义自校验。
#[allow(clippy::too_many_arguments)]
pub async fn rotate_google_totp_on_cdp<FStep, FHuman, FResumed, FPreSubmit>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    sms_service: Option<&SmsService>,
    control: &LoginControl,
    human_timeout: Duration,
    on_step: &mut FStep,
    on_human_required: &mut FHuman,
    on_human_resumed: &mut FResumed,
    on_candidate_before_submit: &mut FPreSubmit,
) -> Result<SecurityRotateStepOutcome, String>
where
    FStep: FnMut(&str, &str),
    FHuman: FnMut(HumanTakeoverInfo),
    FResumed: FnMut(&str),
    FPreSubmit: FnMut(&str),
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

    // 规范化旧 2FA 密钥（用于校验新提取的密钥不可与旧密钥相同）
    let old_normalized_secret = creds
        .totp_secret
        .as_deref()
        .and_then(|raw| normalize_secret(raw).ok());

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
    // 独立进度看门狗：仅在 URL/弹窗/关键步骤真正推进时重置，防止阶段双向回跳架空 20s 局部超时
    let mut progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
    let mut action_click_attempts: usize = 0;
    let mut cant_scan_click_attempts: usize = 0;
    let mut next_click_attempts: usize = 0;
    let mut fill_attempts: usize = 0;
    let mut overview_nav_attempts: usize = 0;
    let mut overview_stuck_since: Option<Instant> = None;

    let mut midflow_reauth_count: usize = 0;
    let mut unknown_reload_count: usize = 0;
    let mut captured_secret: Option<String> = None;

    // 验证码校验重试阶段：0=首次当前窗口, 1=下一30s周期重试, 2=时钟+30s补偿, 3=时钟-30s补偿
    let mut verify_attempt_stage: u8 = 0;
    let mut next_totp_step_offset: i64 = 0;
    let mut verify_submitted = false;
    let mut verify_submitted_at: Option<Instant> = None;
    let mut last_verify_remaining: u32 = 30;
    let mut pre_submit_error_text: Option<String> = None;
    let mut pre_submit_logged_secret: Option<String> = None;
    let mut ever_submitted_verify = false;
    let mut baseline_dialog_alerts: Option<Vec<String>> = None;
    let mut confirm_scan_transient_errors: usize = 0;
    let mut saw_dialog_success_before_close = false;

    let mut unknown_page_since: Option<Instant> = None;
    let mut did_2sv_human_takeover = false;
    let mut post_resume_2sv_polls: usize = 0;
    let mut had_preexisting_page_success = false;
    let mut had_preexisting_security_delay = false;
    let mut initial_action_kind: Option<String> = None;
    let mut initial_card_meta_fingerprint: Option<String> = None;
    let mut returned_from_reauth_in_fill = false;

    loop {
        if control.is_cancelled() {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                ever_submitted_verify,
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
                ever_submitted_verify,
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

        if compute_remaining_budget(auto_elapsed, segment_started).is_zero() {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                ever_submitted_verify,
                &captured_secret,
                "2FA 换绑自动执行超过 180 秒且未能确认最终生效状态，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
            ) {
                return Ok(ambiguous);
            }
            return Ok(watchdog_timeout_outcome());
        }

        let state = match scan_authenticator_page(cdp).await {
            Ok(s) => {
                confirm_scan_transient_errors = 0;
                s
            }
            Err(_) if cdp.is_closed() => {
                if let Some(ambiguous) = maybe_ambiguous_after_verify(
                    stage,
                    ever_submitted_verify,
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
                // ConfirmDone 或已提交过 Verify 后容忍短时导航/上下文销毁导致的瞬时扫描报错（最多重试 4 次且受 12s 超时兜底）
                if matches!(stage, TotpRotateStage::ConfirmDone) || ever_submitted_verify {
                    confirm_scan_transient_errors += 1;
                    let timed_out = verify_submitted_at
                        .map(|t| t.elapsed() >= VERIFY_CONFIRM_TIMEOUT)
                        .unwrap_or(false);
                    if confirm_scan_transient_errors > MAX_CONFIRM_SCAN_TRANSIENT_ERRORS
                        || timed_out
                    {
                        if let Some(ambiguous) = maybe_ambiguous_after_verify(
                            stage,
                            ever_submitted_verify,
                            &captured_secret,
                            "已提交新 2FA 验证码后多次页面扫描失败，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        ) {
                            return Ok(ambiguous);
                        }
                    }
                }
                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    POLL_INTERVAL,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
                {
                    return Ok(map_sleep_exit_for_stage(
                        stage,
                        ever_submitted_verify,
                        &captured_secret,
                        exit,
                    ));
                }
                continue;
            }
        };

        // 2.1) 死胡同风控页秒结（复用单次扫描结果，避免每轮二次 CDP eval）
        if let Some(terminal) = terminal_dead_end_from_state(&state) {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                ever_submitted_verify,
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
                ever_submitted_verify,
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
            if matches!(
                stage,
                TotpRotateStage::RevealKey | TotpRotateStage::ExtractAndNext
            ) {
                stage = TotpRotateStage::OpenDialog;
                stage_entered_at = Instant::now();
                progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                action_click_attempts = 0;
                cant_scan_click_attempts = 0;
                next_click_attempts = 0;
                captured_secret = None;
                baseline_dialog_alerts = None;
            } else if matches!(stage, TotpRotateStage::FillAndVerify) {
                returned_from_reauth_in_fill = true;
                progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
            }
            unknown_page_since = None;
            overview_stuck_since = None;
            continue;
        }

        // 2.3) 未知页面 / chrome-error:// 看门狗
        // 注意：若 ConfirmDone 阶段弹窗仍打开且弹窗内已明确报错，交由 2.4 先精确判定失败/错码重试，不被全局错误抢先打成 Ambiguous
        let has_active_dialog_error_in_confirm = matches!(stage, TotpRotateStage::ConfirmDone)
            && state.has_dialog
            && !compute_effective_dialog_error(
                &state,
                baseline_dialog_alerts.as_deref().unwrap_or(&[]),
            )
            .is_empty();

        let is_error_or_unknown = !has_active_dialog_error_in_confirm
            && (state.has_invalid_link_or_error
                || (!is_myaccount_authenticator_url(&state.url) && !state.has_dialog));
        if is_error_or_unknown {
            if let Some(ambiguous) = maybe_ambiguous_after_verify(
                stage,
                ever_submitted_verify,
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
                    overview_stuck_since = None;
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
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
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(map_sleep_exit_for_stage(
                            stage,
                            ever_submitted_verify,
                            &captured_secret,
                            exit,
                        ));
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
            if let Err(exit) = cancellable_sleep(
                cdp,
                control,
                POLL_INTERVAL,
                compute_remaining_budget(auto_elapsed, segment_started),
            )
            .await
            {
                return Ok(map_sleep_exit_for_stage(
                    stage,
                    ever_submitted_verify,
                    &captured_secret,
                    exit,
                ));
            }
            continue;
        } else {
            unknown_page_since = None;
        }

        // 2.4) 分阶段状态推进
        match stage {
            TotpRotateStage::OpenDialog => {
                // 记录进入前页面基线状态（历史 success toast、security delay 横幅、初始动作类型与卡片元信息指纹）
                if initial_action_kind.is_none() && !state.action_kind.is_empty() {
                    initial_action_kind = Some(state.action_kind.clone());
                }
                if initial_card_meta_fingerprint.is_none() && !state.card_meta_fingerprint.is_empty()
                {
                    initial_card_meta_fingerprint = Some(state.card_meta_fingerprint.clone());
                }
                if state.page_success_toast {
                    had_preexisting_page_success = true;
                }
                if state.has_security_delay_hint {
                    had_preexisting_security_delay = true;
                }

                // 若弹窗已经打开（例如人工开启 2SV 后顺手点开），直接进入下一阶段
                if state.has_dialog {
                    overview_stuck_since = None;
                    baseline_dialog_alerts = Some(state.dialog_alerts.clone());
                    stage = TotpRotateStage::RevealKey;
                    stage_entered_at = Instant::now();
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                    continue;
                }

                if let Some(btn) = state.action_btn.as_ref() {
                    overview_stuck_since = None;
                    post_resume_2sv_polls = 0;
                    if action_click_attempts >= MAX_STAGE_BUTTON_RETRIES {
                        if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                            unknown_reload_count += 1;
                            action_click_attempts = 0;
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                            on_step(
                                "totp_open_retry_reload",
                                "多次点击 Authenticator 设置按钮未弹出弹窗，正在重载页面重试...",
                            );
                            let _ = cdp
                                .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                .await;
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(1200),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_open_dialog_failed".to_string(),
                            message: "多次点击 Google Authenticator 设置入口均未弹出设置弹窗"
                                .to_string(),
                        });
                    }
                    action_click_attempts += 1;
                    let msg = if state.action_kind == "setup" {
                        "正在点击「Set up authenticator」打开 2FA 绑定弹窗..."
                    } else {
                        "正在点击「Change authenticator app」打开 2FA 换绑弹窗..."
                    };
                    on_step("totp_open_dialog", msg);
                    click_totp_button_safely(cdp, TotpButtonKind::Action, Some(btn)).await?;
                    stage = TotpRotateStage::RevealKey;
                    stage_entered_at = Instant::now();
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        CLICK_SETTLE_DELAY,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 停留在 /two-step-verification 总览页且无 needs_turn_on_2sv：自动点进 Authenticator 入口或直达子页
                if is_myaccount_2sv_overview_url(&state.url) && !state.needs_turn_on_2sv {
                    let stuck = *overview_stuck_since.get_or_insert_with(Instant::now);
                    if stuck.elapsed() >= OVERVIEW_AUTO_NAV_WAIT && overview_nav_attempts < 2 {
                        overview_nav_attempts += 1;
                        overview_stuck_since = None;
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                        if let Some(ov_btn) = state.overview_auth_btn.as_ref() {
                            on_step(
                                "totp_enter_authenticator_card",
                                "检测到停留在两步验证总览页，正在进入 Authenticator 子页...",
                            );
                            let _ = click_totp_button_safely(
                                cdp,
                                TotpButtonKind::OverviewAuth,
                                Some(ov_btn),
                            )
                            .await;
                        } else {
                            on_step(
                                "totp_navigate_authenticator",
                                "检测到停留在两步验证总览页，正在直接跳转 Authenticator 子页...",
                            );
                            let _ = cdp
                                .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                .await;
                        }
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            compute_remaining_budget(auto_elapsed, segment_started),
                        )
                        .await
                        {
                            return Ok(exit);
                        }
                        continue;
                    }
                } else {
                    overview_stuck_since = None;
                }

                // 未开启两步验证（B 类人工接管）
                if state.needs_turn_on_2sv {
                    if did_2sv_human_takeover {
                        // 人工恢复后增加短暂防抖，避免页面切换瞬间误判 totp_2sv_not_enabled
                        post_resume_2sv_polls += 1;
                        if post_resume_2sv_polls < MAX_2SV_POST_RESUME_POLLS {
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                POLL_INTERVAL,
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_2sv_not_enabled".to_string(),
                            message: "账号仍未完成两步验证前置开启，无法设置身份验证器".to_string(),
                        });
                    }
                    did_2sv_human_takeover = true;
                    post_resume_2sv_polls = 0;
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

                    // 人工开启 2SV 等待循环：
                    // 仅在回到 myaccount.google.com 2SV/Authenticator 页面时触发复核，对 accounts.google.com 保持静默等待（保留 terminal_risk 检测）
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
                                // 人工流程中跳往 accounts.google.com 验证/绑手机时保持静默等待
                                if is_accounts_reauth_url(&snap.url) {
                                    return None;
                                }
                                if !snap.page_busy && is_myaccount_two_step_url(&snap.url) {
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
                                    if let Some(terminal) = terminal_dead_end_from_state(&st) {
                                        on_human_resumed("terminal_risk");
                                        return Ok(terminal);
                                    }
                                    if st.has_dialog
                                        || st.action_btn.is_some()
                                        || (is_myaccount_two_step_url(&st.url)
                                            && !st.needs_turn_on_2sv
                                            && st.overview_auth_btn.is_some())
                                    {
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
                                // 可响应取消与手动扫描通知的节流等待（1.2s）
                                let min_tick = Duration::from_millis(1200);
                                let spent = round_started.elapsed();
                                if spent < min_tick {
                                    let sleep_len = match wait_deadline {
                                        Some(dl) => (min_tick - spent)
                                            .min(dl.saturating_duration_since(Instant::now())),
                                        None => min_tick - spent,
                                    };
                                    if !sleep_len.is_zero() {
                                        tokio::select! {
                                            _ = sleep(sleep_len) => {}
                                            _ = control.manual_scan_notify.notified() => {}
                                        }
                                        if control.is_cancelled() {
                                            break HumanWaitOutcome::Cancelled(
                                                "用户取消了 2FA 换绑流程".to_string(),
                                            );
                                        }
                                        if cdp.is_closed() {
                                            break HumanWaitOutcome::BrowserClosed;
                                        }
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
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;

                    match wait_outcome {
                        HumanWaitOutcome::Resumed { reason, .. } => {
                            on_human_resumed(&reason);
                            if reason == "terminal_risk" {
                                if let Some(terminal) = check_terminal_dead_end(cdp).await {
                                    return Ok(terminal);
                                }
                                // 绝不吞掉 terminal_risk：若二次复核瞬间返回 None，重新扫描确认再决定
                                if let Ok(st) = scan_authenticator_page(cdp).await {
                                    if let Some(terminal) = terminal_dead_end_from_state(&st) {
                                        return Ok(terminal);
                                    }
                                    if !st.has_dialog && st.action_btn.is_none() {
                                        return Ok(SecurityRotateStepOutcome::TerminalFailed {
                                            reason_code: "security_change_blocked".to_string(),
                                            message: "Google 触发风控或无法验证身份，已终止 2FA 换绑"
                                                .to_string(),
                                            is_risk_signal: true,
                                        });
                                    }
                                }
                            }
                            on_step(
                                "totp_2sv_resumed",
                                "检测到已进入 Authenticator 页面，正在自动继续...",
                            );
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(400),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        HumanWaitOutcome::Cancelled(msg) => {
                            on_human_resumed("cancelled");
                            return Ok(SecurityRotateStepOutcome::Cancelled(msg));
                        }
                        HumanWaitOutcome::Timeout => {
                            on_human_resumed("timeout");
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "human_timeout".to_string(),
                                message: "等待人工开启两步验证超时".to_string(),
                            });
                        }
                        HumanWaitOutcome::BrowserClosed => {
                            on_human_resumed("browser_closed");
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "browser_closed".to_string(),
                                message: "浏览器窗口已关闭或 CDP 连接已断开".to_string(),
                            });
                        }
                    }
                }

                // OpenDialog 阶段局部 20s 超时保护（防止非中英界面或总览页无按钮时干等 180s）
                if Instant::now() >= progress_deadline
                    || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                {
                    if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                        unknown_reload_count += 1;
                        action_click_attempts = 0;
                        overview_stuck_since = None;
                        stage_entered_at = Instant::now();
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                        on_step(
                            "totp_open_timeout_reload",
                            "等待 Authenticator 操作入口超时（20s），正在重载页面恢复...",
                        );
                        let _ = cdp
                            .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                            .await;
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            compute_remaining_budget(auto_elapsed, segment_started),
                        )
                        .await
                        {
                            return Ok(exit);
                        }
                        continue;
                    }
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_open_dialog_timeout".to_string(),
                        message: "等待 Google Authenticator 设置入口超时（20s），未找到操作按钮"
                            .to_string(),
                    });
                }

                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    POLL_INTERVAL,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
                {
                    return Ok(exit);
                }
            }

            TotpRotateStage::RevealKey => {
                if !state.has_dialog {
                    // 弹窗尚未弹出或回退；绝不重置 progress_deadline，并执行局部超时保护
                    if Instant::now() >= progress_deadline
                        || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                    {
                        if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                            unknown_reload_count += 1;
                            action_click_attempts = 0;
                            stage = TotpRotateStage::OpenDialog;
                            stage_entered_at = Instant::now();
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                            on_step(
                                "totp_dialog_open_timeout_reload",
                                "等待 2FA 设置弹窗出现超时（20s），正在重载页面恢复...",
                            );
                            let _ = cdp
                                .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                .await;
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(1200),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_dialog_not_opened".to_string(),
                            message: "点击设置按钮后超过 20 秒未弹出 Google Authenticator 设置弹窗"
                                .to_string(),
                        });
                    }
                    if state.action_btn.is_some()
                        && stage_entered_at.elapsed() >= Duration::from_secs(2)
                    {
                        // 回退 OpenDialog 重试点击，但不重置 progress_deadline，受 action_click_attempts 上限约束
                        stage = TotpRotateStage::OpenDialog;
                    }
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        POLL_INTERVAL,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 首次看到弹窗时记录静态告警基线并推进 progress_deadline
                if baseline_dialog_alerts.is_none() {
                    baseline_dialog_alerts = Some(state.dialog_alerts.clone());
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                }

                // 只要弹窗中仍有「Can't scan it? / 无法扫描」按钮，说明仍在二维码页，强制先点它
                if let Some(cant_scan) = state.cant_scan_btn.as_ref() {
                    if cant_scan_click_attempts >= MAX_STAGE_BUTTON_RETRIES {
                        if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                            unknown_reload_count += 1;
                            action_click_attempts = 0;
                            cant_scan_click_attempts = 0;
                            next_click_attempts = 0;
                            captured_secret = None;
                            baseline_dialog_alerts = None;
                            stage = TotpRotateStage::OpenDialog;
                            stage_entered_at = Instant::now();
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                            on_step(
                                "totp_cant_scan_retry_reload",
                                "多次点击「Can't scan it?」未展开纯文本密钥，正在重载页面恢复...",
                            );
                            let _ = cdp
                                .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                .await;
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(1200),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_reveal_key_click_limit".to_string(),
                            message: "多次点击「Can't scan it?」均未能展开纯文本 2FA 密钥"
                                .to_string(),
                        });
                    }
                    cant_scan_click_attempts += 1;
                    on_step(
                        "totp_click_cant_scan",
                        "正在点击「Can't scan it?」展开纯文本 2FA 密钥...",
                    );
                    click_totp_button_safely(cdp, TotpButtonKind::CantScan, Some(cant_scan))
                        .await?;
                    stage = TotpRotateStage::ExtractAndNext;
                    stage_entered_at = Instant::now();
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        CLICK_SETTLE_DELAY,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                // 仅当不存在 `cant_scan_btn` 且弹窗已直接展示合法 Base32 密钥时，才进入提取步
                if extract_setup_key_with_tiers(
                    &state.priority_key_candidates,
                    &state.secondary_key_candidates,
                    &state.dialog_text,
                    old_normalized_secret.as_deref(),
                )
                .is_ok()
                {
                    stage = TotpRotateStage::ExtractAndNext;
                    stage_entered_at = Instant::now();
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                    continue;
                }

                // 局部 20s 超时保护
                if Instant::now() >= progress_deadline
                    || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                {
                    if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                        unknown_reload_count += 1;
                        action_click_attempts = 0;
                        cant_scan_click_attempts = 0;
                        next_click_attempts = 0;
                        captured_secret = None;
                        baseline_dialog_alerts = None;
                        on_step(
                            "totp_reveal_timeout_reload",
                            "等待展开 2FA 密钥超时（20s），正在重载 Authenticator 页面恢复...",
                        );
                        let _ = cdp
                            .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                            .await;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            compute_remaining_budget(auto_elapsed, segment_started),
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

                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    POLL_INTERVAL,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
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

                // 如果密钥尚未提取，尝试提取并规范化（校验不可与旧密钥相同）
                if captured_secret.is_none() {
                    if state.cant_scan_btn.is_some() {
                        // 回退到 RevealKey 但不重置 progress_deadline，防止乒乓架空超时
                        if Instant::now() >= progress_deadline {
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "totp_reveal_key_timeout".to_string(),
                                message: "点击「Can't scan it?」后超过 20 秒仍停留在二维码页"
                                    .to_string(),
                            });
                        }
                        stage = TotpRotateStage::RevealKey;
                        continue;
                    }
                    match extract_setup_key_with_tiers(
                        &state.priority_key_candidates,
                        &state.secondary_key_candidates,
                        &state.dialog_text,
                        old_normalized_secret.as_deref(),
                    ) {
                        Ok(secret) => {
                            let secret_len = secret.len();
                            captured_secret = Some(secret);
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                            on_step(
                                "totp_key_extracted",
                                &format!(
                                    "已成功抓取并校验新 2FA 密钥（{} 位 Base32，已脱敏保护）",
                                    secret_len
                                ),
                            );
                        }
                        Err(extract_err) => {
                            if Instant::now() >= progress_deadline
                                || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                            {
                                if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                                    unknown_reload_count += 1;
                                    action_click_attempts = 0;
                                    cant_scan_click_attempts = 0;
                                    next_click_attempts = 0;
                                    captured_secret = None;
                                    baseline_dialog_alerts = None;
                                    on_step(
                                        "totp_extract_timeout_reload",
                                        "提取 2FA 密钥超时（20s），正在重载 Authenticator 页面恢复...",
                                    );
                                    let _ = cdp
                                        .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                        .await;
                                    stage = TotpRotateStage::OpenDialog;
                                    stage_entered_at = Instant::now();
                                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                                    if let Err(exit) = cancellable_sleep(
                                        cdp,
                                        control,
                                        Duration::from_millis(1200),
                                        compute_remaining_budget(auto_elapsed, segment_started),
                                    )
                                    .await
                                    {
                                        return Ok(exit);
                                    }
                                    continue;
                                }
                                return Ok(SecurityRotateStepOutcome::Failed {
                                    reason_code: "totp_extract_key_timeout".to_string(),
                                    message: format!("超过 20 秒未能提取有效新密钥：{}", extract_err),
                                });
                            }
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                POLL_INTERVAL,
                                compute_remaining_budget(auto_elapsed, segment_started),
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
                    baseline_dialog_alerts = Some(state.dialog_alerts.clone());
                    stage = TotpRotateStage::FillAndVerify;
                    stage_entered_at = Instant::now();
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                    continue;
                }

                if let Some(next_btn) = state.next_btn.as_ref() {
                    if next_click_attempts >= MAX_STAGE_BUTTON_RETRIES {
                        if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                            unknown_reload_count += 1;
                            action_click_attempts = 0;
                            cant_scan_click_attempts = 0;
                            next_click_attempts = 0;
                            captured_secret = None;
                            baseline_dialog_alerts = None;
                            stage = TotpRotateStage::OpenDialog;
                            stage_entered_at = Instant::now();
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                            on_step(
                                "totp_next_retry_reload",
                                "多次点击「Next」未进入验证码输入步，正在重载页面恢复...",
                            );
                            let _ = cdp
                                .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                                .await;
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(1200),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(exit);
                            }
                            continue;
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_next_click_limit".to_string(),
                            message: "多次点击「Next」均未进入 6 位验证码校验步".to_string(),
                        });
                    }
                    next_click_attempts += 1;
                    on_step(
                        "totp_click_next",
                        "正在点击「Next」进入 6 位验证码核验步骤...",
                    );
                    click_totp_button_safely(cdp, TotpButtonKind::Next, Some(next_btn)).await?;
                    stage = TotpRotateStage::FillAndVerify;
                    stage_entered_at = Instant::now();
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        CLICK_SETTLE_DELAY,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(exit);
                    }
                    continue;
                }

                if Instant::now() >= progress_deadline
                    || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                {
                    if unknown_reload_count < MAX_UNKNOWN_RELOADS {
                        unknown_reload_count += 1;
                        action_click_attempts = 0;
                        cant_scan_click_attempts = 0;
                        next_click_attempts = 0;
                        captured_secret = None;
                        baseline_dialog_alerts = None;
                        on_step(
                            "totp_next_timeout_reload",
                            "等待「Next」按钮超时（20s），正在重载 Authenticator 页面恢复...",
                        );
                        let _ = cdp
                            .send("Page.navigate", json!({ "url": AUTHENTICATOR_URL }))
                            .await;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            Duration::from_millis(1200),
                            compute_remaining_budget(auto_elapsed, segment_started),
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

                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    POLL_INTERVAL,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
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
                    if ever_submitted_verify {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "此前已提交过新 2FA 验证码，重试前设置弹窗已关闭，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }
                    if returned_from_reauth_in_fill {
                        returned_from_reauth_in_fill = false;
                        captured_secret = None;
                        verify_attempt_stage = 0;
                        next_totp_step_offset = 0;
                        verify_submitted = false;
                        verify_submitted_at = None;
                        pre_submit_error_text = None;
                        baseline_dialog_alerts = None;
                        action_click_attempts = 0;
                        cant_scan_click_attempts = 0;
                        next_click_attempts = 0;
                        fill_attempts = 0;
                        stage = TotpRotateStage::OpenDialog;
                        stage_entered_at = Instant::now();
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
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
                    // FillAndVerify 等待输入框局部超时保护
                    if Instant::now() >= progress_deadline
                        || stage_entered_at.elapsed() >= STAGE_LOCAL_TIMEOUT
                    {
                        if ever_submitted_verify {
                            return Ok(SecurityRotateStepOutcome::Ambiguous {
                                candidate_value: secret,
                                reason: "此前已提交过新 2FA 验证码，重试时超过 20 秒未在设置弹窗中出现 6 位验证码输入框，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                            });
                        }
                        return Ok(SecurityRotateStepOutcome::Failed {
                            reason_code: "totp_code_input_timeout".to_string(),
                            message: "超过 20 秒未在设置弹窗中出现 6 位验证码输入框".to_string(),
                        });
                    }
                    // 可能 Next 点击尚未生效，如仍在密钥页则回退再点 Next（不重置 progress_deadline）
                    if state.next_btn.is_some()
                        && extract_setup_key_with_tiers(
                            &state.priority_key_candidates,
                            &state.secondary_key_candidates,
                            &state.dialog_text,
                            old_normalized_secret.as_deref(),
                        )
                        .is_ok()
                    {
                        stage = TotpRotateStage::ExtractAndNext;
                    }
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        POLL_INTERVAL,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(map_sleep_exit_for_stage(
                            stage,
                            ever_submitted_verify,
                            &captured_secret,
                            exit,
                        ));
                    }
                    continue;
                };

                // 首次进入验证码输入步时更新告警基线（忽略重试前已经有的错码提示，因为那个由 pre_submit_error_text 跟踪）
                if verify_attempt_stage == 0 && fill_attempts == 0 {
                    baseline_dialog_alerts = Some(state.dialog_alerts.clone());
                }

                // 在点击 Verify 前记录当前页面基线状态
                if state.page_success_toast {
                    had_preexisting_page_success = true;
                }
                if state.has_security_delay_hint {
                    had_preexisting_security_delay = true;
                }

                // 记录本次提交前弹窗内残留的旧错误文本，避免提交后误读上次旧报错
                let current_err_before_submit = compute_effective_dialog_error(
                    &state,
                    baseline_dialog_alerts.as_deref().unwrap_or(&[]),
                );
                pre_submit_error_text = if current_err_before_submit.is_empty() {
                    None
                } else {
                    Some(current_err_before_submit)
                };

                let gen_started = Instant::now();
                let (code, remaining, used_step, waited_for_window) = match generate_fresh_totp_code(
                    cdp,
                    control,
                    &creds.email,
                    &secret,
                    next_totp_step_offset,
                    auto_elapsed,
                    segment_started,
                    on_step,
                )
                .await
                {
                    Ok(quad) => quad,
                    Err(exit) => {
                        return Ok(map_sleep_exit_for_stage(
                            stage,
                            ever_submitted_verify,
                            &captured_secret,
                            exit,
                        ));
                    }
                };
                // 只要经历过翻窗等待（可能长达 30 秒），同步重置阶段超时并立即回到主循环重新扫描最新页面/坐标，
                // 绝不拿着等待前的旧坐标盲填，也绝不在未确认弹窗仍在时提前写 WAL
                if waited_for_window || gen_started.elapsed() >= Duration::from_secs(1) {
                    stage_entered_at = Instant::now();
                    progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                    continue;
                }
                last_verify_remaining = remaining;

                // Write-Ahead 预落盘：首次向 Google 提交当前候选新 2FA Verify 前先写入恢复黑匣子，100% 永不丢密钥
                if pre_submit_logged_secret.as_deref() != Some(secret.as_str()) {
                    on_candidate_before_submit(&secret);
                    pre_submit_logged_secret = Some(secret.clone());
                }

                on_step(
                    "totp_submit_code",
                    match verify_attempt_stage {
                        0 => "正在填入新 2FA 生成的 6 位验证码并点击「Verify」...",
                        1 => "正在重填新周期 6 位验证码并点击「Verify」...",
                        2 => "正在尝试 +30s 时钟偏移补偿验证码并点击「Verify」...",
                        _ => "正在尝试 -30s 时钟偏移补偿验证码并点击「Verify」...",
                    },
                );

                let submit_outcome = match fill_and_submit_totp_code(
                    cdp,
                    &code,
                    input_box,
                    state.verify_btn.as_ref(),
                )
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        // 若输入框已开始交互但 CDP 报错，若已到提交风险边界直接保护候选密钥
                        if fill_attempts > 0 || verify_attempt_stage > 0 || ever_submitted_verify {
                            return Ok(SecurityRotateStepOutcome::Ambiguous {
                                candidate_value: secret,
                                reason: "提交新 2FA 验证码期间发生 CDP 通信异常，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                            });
                        }
                        SubmitTotpOutcome::NotSubmitted
                    }
                };

                match submit_outcome {
                    SubmitTotpOutcome::NotSubmitted => {
                        fill_attempts += 1;
                        if fill_attempts >= MAX_FILL_RETRIES
                            || Instant::now() >= progress_deadline
                        {
                            if ever_submitted_verify {
                                return Ok(SecurityRotateStepOutcome::Ambiguous {
                                    candidate_value: secret,
                                    reason: "重试提交新 2FA 验证码失败，但此前已向 Google 发送过 Verify 请求，无法确认是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                                });
                            }
                            return Ok(SecurityRotateStepOutcome::Failed {
                                reason_code: "totp_fill_submit_failed".to_string(),
                                message: "多次尝试填写 6 位验证码或点击「Verify」按钮均未成功"
                                    .to_string(),
                            });
                        }
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            POLL_INTERVAL,
                            compute_remaining_budget(auto_elapsed, segment_started),
                        )
                        .await
                        {
                            if ever_submitted_verify {
                                return Ok(SecurityRotateStepOutcome::Ambiguous {
                                    candidate_value: secret,
                                    reason: "此前已向 Google 提交过新 2FA 验证码，重试等待期间中断，无法确认是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                                });
                            }
                            return Ok(exit);
                        }
                        continue;
                    }
                    SubmitTotpOutcome::SubmittedButUncertain => {
                        totp::mark_totp_step_used(&creds.email, Some(&secret), used_step);
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "点击「Verify」提交新 2FA 验证码时发生 CDP 断连或异常，无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }
                    SubmitTotpOutcome::Submitted => {
                        totp::mark_totp_step_used(&creds.email, Some(&secret), used_step);
                        ever_submitted_verify = true;
                    }
                }

                fill_attempts = 0;
                verify_submitted = true;
                verify_submitted_at = Some(Instant::now());
                saw_dialog_success_before_close = false;
                stage = TotpRotateStage::ConfirmDone;
                stage_entered_at = Instant::now();
                progress_deadline = Instant::now() + VERIFY_CONFIRM_TIMEOUT;

                // 重试提交时（存在 pre_submit_error_text）拉长宽限等待至少 1200ms，避免瞬间读到旧报错
                let settle_delay = if pre_submit_error_text.is_some() {
                    RETRY_ERROR_GRACE_WINDOW
                } else {
                    CLICK_SETTLE_DELAY
                };
                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    settle_delay,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
                {
                    return Ok(map_sleep_exit_for_stage(
                        stage,
                        ever_submitted_verify,
                        &captured_secret,
                        exit,
                    ));
                }
            }

            TotpRotateStage::ConfirmDone => {
                let Some(secret) = captured_secret.clone() else {
                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_secret_missing".to_string(),
                        message: "内部状态缺少新 2FA 密钥".to_string(),
                    });
                };

                let effective_dialog_error = compute_effective_dialog_error(
                    &state,
                    baseline_dialog_alerts.as_deref().unwrap_or(&[]),
                );
                let since_submit = verify_submitted_at
                    .map(|t| t.elapsed())
                    .unwrap_or(Duration::ZERO);

                // 1) 优先检查弹窗内明确错误（结合 MutationObserver 探针，彻底防止慢网误读残留旧错）
                if state.has_dialog && !effective_dialog_error.is_empty() {
                    let is_same_stale_error = pre_submit_error_text
                        .as_deref()
                        .is_some_and(|prev| prev == effective_dialog_error);
                    let stale_grace = if is_same_stale_error && !state.verify_alert_mutated {
                        STALE_UNMUTATED_ERROR_GRACE
                    } else {
                        STALE_ERROR_IGNORE_WINDOW
                    };
                    if is_same_stale_error && (state.page_busy || since_submit < stale_grace) {
                        // 仍是重试前残留的旧报错且 DOM 错误区尚未更新（或仍在请求中），继续轮询等服务端新响应
                        if let Err(exit) = cancellable_sleep(
                            cdp,
                            control,
                            POLL_INTERVAL,
                            compute_remaining_budget(auto_elapsed, segment_started),
                        )
                        .await
                        {
                            return Ok(map_sleep_exit_for_stage(
                                stage,
                                ever_submitted_verify,
                                &captured_secret,
                                exit,
                            ));
                        }
                        continue;
                    }

                    // 重试阶段若达到 6s 宽限仍只有未发生任何 DOM 变更的残留旧错，绝不误判 Failed 扔掉新密钥，升级 Ambiguous 保全
                    if verify_attempt_stage >= 1
                        && is_same_stale_error
                        && !state.verify_alert_mutated
                    {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "重试提交新 2FA 验证码后超过 6 秒弹窗错误区未产生新变更，无法确认 Google 是否已接受本次 Verify；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }

                    // 检测到全新错误或宽限窗口已过且页面稳定：允许进入重试逻辑（翻窗 -> +30s -> -30s）
                    if is_wrong_code_error(&effective_dialog_error) && verify_attempt_stage < 3 {
                        verify_attempt_stage += 1;
                        verify_submitted = false;
                        verify_submitted_at = None;
                        stage = TotpRotateStage::FillAndVerify;
                        stage_entered_at = Instant::now();
                        progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;

                        if verify_attempt_stage == 1 {
                            next_totp_step_offset = 0;
                            on_step(
                                "totp_retry_next_window",
                                "Google 提示验证码未通过，等待下一 30 秒周期后自动重试...",
                            );
                            let wait_secs = generate_totp(&secret)
                                .map(|r| (r.remaining as u64).saturating_add(1))
                                .unwrap_or_else(|_| (last_verify_remaining as u64).saturating_add(1))
                                .clamp(2, 32);
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_secs(wait_secs),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(SecurityRotateStepOutcome::Ambiguous {
                                    candidate_value: secret,
                                    reason: format!(
                                        "此前已提交过新 2FA 验证码，等待下一周期重试期间中断（{:?}），无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志",
                                        std::mem::discriminant(&exit)
                                    ),
                                });
                            }
                            stage_entered_at = Instant::now();
                            progress_deadline = Instant::now() + STAGE_LOCAL_TIMEOUT;
                        } else if verify_attempt_stage == 2 {
                            next_totp_step_offset = 1;
                            on_step(
                                "totp_retry_clock_plus",
                                "下一周期仍提示错码，尝试 +30 秒时钟偏移补偿验证码...",
                            );
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(600),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(SecurityRotateStepOutcome::Ambiguous {
                                    candidate_value: secret,
                                    reason: format!(
                                        "此前已提交过新 2FA 验证码，准备 +30s 偏移重试期间中断（{:?}），无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志",
                                        std::mem::discriminant(&exit)
                                    ),
                                });
                            }
                        } else {
                            next_totp_step_offset = -1;
                            on_step(
                                "totp_retry_clock_minus",
                                "继续尝试 -30 秒时钟偏移补偿验证码...",
                            );
                            if let Err(exit) = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(600),
                                compute_remaining_budget(auto_elapsed, segment_started),
                            )
                            .await
                            {
                                return Ok(SecurityRotateStepOutcome::Ambiguous {
                                    candidate_value: secret,
                                    reason: format!(
                                        "此前已提交过新 2FA 验证码，准备 -30s 偏移重试期间中断（{:?}），无法确认 Google 是否已生效；为防账号失联未覆盖旧密钥，候选新密钥已备份至恢复日志",
                                        std::mem::discriminant(&exit)
                                    ),
                                });
                            }
                        }
                        continue;
                    }

                    return Ok(SecurityRotateStepOutcome::Failed {
                        reason_code: "totp_verify_rejected".to_string(),
                        message: format!(
                            "Google 拒绝了新 2FA 验证码校验：{}",
                            sanitize_dialog_error_for_log(&effective_dialog_error)
                        ),
                    });
                }

                // 2) 严格生效判定：绝不把右上角 Close、背景旧 toast、错误页或 change 流程静默关窗误判为 Confirmed
                if state.has_dialog {
                    if state.dialog_success_toast {
                        saw_dialog_success_before_close = true;
                        if let Some(done_btn) = state.done_btn.as_ref() {
                            on_step("totp_click_done", "检测到生效确认弹窗，正在点击「Done」...");
                            let _ =
                                click_totp_button_safely(cdp, TotpButtonKind::Done, Some(done_btn))
                                    .await;
                            let _ = cancellable_sleep(
                                cdp,
                                control,
                                Duration::from_millis(350),
                                compute_remaining_budget(auto_elapsed, segment_started),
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
                    // 弹窗已关闭：先检查页面级失败 snackbar（如 "Couldn't update" / "Session expired"）
                    if !state.page_failure_toast.is_empty() {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: format!(
                                "提交新 2FA 验证码后弹窗关闭但页面出现失败提示（{}），未覆盖旧密钥，候选新密钥已备份至恢复日志",
                                sanitize_dialog_error_for_log(&state.page_failure_toast)
                            ),
                        });
                    }

                    let base_url_and_clean_ok = verify_submitted
                        && is_myaccount_two_step_url(&state.url)
                        && !state.has_invalid_link_or_error
                        && effective_dialog_error.is_empty()
                        && state.page_failure_toast.is_empty();

                    if !base_url_and_clean_ok {
                        return Ok(SecurityRotateStepOutcome::Ambiguous {
                            candidate_value: secret,
                            reason: "提交新 2FA 验证码后弹窗关闭但当前页面状态不满足确认条件，为防账号失联暂未覆盖旧密钥，候选新密钥已备份至恢复日志".to_string(),
                        });
                    }

                    let has_positive_evidence = |st: &AuthenticatorPageState| -> bool {
                        let new_page_toast = !had_preexisting_page_success && st.page_success_toast;
                        let setup_to_change = initial_action_kind.as_deref() == Some("setup")
                            && st.action_kind == "change";
                        let new_security_delay =
                            !had_preexisting_security_delay && st.has_security_delay_hint;
                        let card_meta_changed = initial_card_meta_fingerprint
                            .as_deref()
                            .is_some_and(|before| {
                                !st.card_meta_fingerprint.is_empty()
                                    && st.card_meta_fingerprint != before
                            });
                        saw_dialog_success_before_close
                            || new_page_toast
                            || setup_to_change
                            || new_security_delay
                            || card_meta_changed
                    };

                    if has_positive_evidence(&state) {
                        on_step("totp_confirmed", "设置弹窗已关闭，Google 已确认新 2FA 密钥生效");
                        return Ok(SecurityRotateStepOutcome::Confirmed {
                            value: secret,
                            detail: "Google 已确认新 2FA 密钥生效".to_string(),
                        });
                    }

                    // 尚未观察到正向增量证据：等待 1.2s 稳定后二次扫描检查延迟出现的 toast / 卡片元信息变化 / security delay
                    if let Err(exit) = cancellable_sleep(
                        cdp,
                        control,
                        CONFIRM_CLOSE_STABLE_DELAY,
                        compute_remaining_budget(auto_elapsed, segment_started),
                    )
                    .await
                    {
                        return Ok(map_sleep_exit_for_stage(
                            stage,
                            ever_submitted_verify,
                            &captured_secret,
                            exit,
                        ));
                    }

                    let stable_confirmed = match scan_authenticator_page(cdp).await {
                        Ok(stable_st) => {
                            let no_risk = terminal_dead_end_from_state(&stable_st).is_none();
                            // 严禁仅凭 action_kind == "change" 判 Confirmed！必须有正向增量证据且无失败提示
                            no_risk
                                && is_myaccount_two_step_url(&stable_st.url)
                                && !stable_st.has_dialog
                                && !stable_st.has_invalid_link_or_error
                                && stable_st.page_failure_toast.is_empty()
                                && has_positive_evidence(&stable_st)
                        }
                        Err(_) => false,
                    };

                    if stable_confirmed {
                        on_step(
                            "totp_confirmed",
                            "设置弹窗关闭且检测到明确生效增量证据，Google 已确认新 2FA 密钥生效",
                        );
                        return Ok(SecurityRotateStepOutcome::Confirmed {
                            value: secret,
                            detail: "Google 已确认新 2FA 密钥生效".to_string(),
                        });
                    }

                    return Ok(SecurityRotateStepOutcome::Ambiguous {
                        candidate_value: secret,
                        reason: "提交新 2FA 验证码后弹窗静默关闭但缺少明确生效增量证据（为防 change 流程假阳性锁号未覆盖旧密钥），候选新密钥已备份至恢复日志".to_string(),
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

                if let Err(exit) = cancellable_sleep(
                    cdp,
                    control,
                    POLL_INTERVAL,
                    compute_remaining_budget(auto_elapsed, segment_started),
                )
                .await
                {
                    return Ok(map_sleep_exit_for_stage(
                        stage,
                        ever_submitted_verify,
                        &captured_secret,
                        exit,
                    ));
                }
            }
        }
    }
}
