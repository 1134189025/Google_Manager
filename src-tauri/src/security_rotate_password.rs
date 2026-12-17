//! Google 自动改密码状态机引擎（高容灾版）
//!
//! 设计要点：
//! - 生成符合 Google 强密码规范且避开账号导入分隔符（`|` / `--` / 引号 / 空白）与易混淆字符的随机强密码
//! - 校验自定义密码，拦截首尾空白、非可打印 ASCII / 控制字符及与当前密码相同的提交
//! - 驱动已登录目标账号的可见浏览器 CDP 会话进入 Google 改密页（含 Reauth / 突发验证 / 插页恢复）
//! - 单账号自动执行看门狗时钟（180s），暂停扣除人工接管耗时
//! - 2 框 / 3 框改密表单语义定位（中英繁兼容 + 显示密码 `type="text"` 兼容 + open Shadow DOM + 反诱饵）
//! - 写入长度/一致二次校验 + 提交后多设备二次确认弹窗自动处理 + 15s 多信号确认与歧义兜底
//! - 全程绝不在日志、报错或步骤回调中泄露明文密码

use std::time::{Duration, Instant};

use rand::seq::SliceRandom;
use rand::Rng;
use serde::Deserialize;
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
const MAX_CONFIRM_DIALOG_CLICKS: usize = 2;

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
    bytes.push(
        *UPPER_CHARSET
            .choose(&mut rng)
            .ok_or_else(|| "字符集为空".to_string())?,
    );
    bytes.push(
        *LOWER_CHARSET
            .choose(&mut rng)
            .ok_or_else(|| "字符集为空".to_string())?,
    );
    bytes.push(
        *DIGIT_CHARSET
            .choose(&mut rng)
            .ok_or_else(|| "字符集为空".to_string())?,
    );
    bytes.push(
        *SYMBOL_CHARSET
            .choose(&mut rng)
            .ok_or_else(|| "字符集为空".to_string())?,
    );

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

/// 校验用户输入的自定义密码：
/// - 长度 8..=100 字符
/// - 非空且首尾不能包含空白字符（Google 明确禁止首尾空格）
/// - 仅允许 Google 支持的可打印 ASCII 字符（0x20..=0x7E），拒绝控制字符与非 ASCII 字符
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
    if pwd.chars().next().is_some_and(char::is_whitespace)
        || pwd.chars().last().is_some_and(char::is_whitespace)
    {
        return Err("Google 密码不能以空格或空白字符开头或结尾".to_string());
    }
    if pwd
        .chars()
        .any(|c| !c.is_ascii() || c.is_ascii_control() || (c as u32) < 0x20 || (c as u32) > 0x7E)
    {
        return Err("Google 密码仅支持 ASCII 字母、数字和常见英文标点符号，不能包含中文或全角字符".to_string());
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
    is_password_change_path: bool,
    #[serde(default)]
    is_myaccount_non_password: bool,
    #[serde(default)]
    is_chrome_error: bool,
    #[serde(default)]
    page_busy: bool,
    #[serde(default)]
    password_inputs: Vec<ElementBox>,
    /// 表单语义模式："two_field" | "three_field" | "ambiguous" | "none"
    #[serde(default)]
    form_kind: String,
    /// 各语义角色对应的输入坐标（用于回退测量）
    #[serde(default)]
    current_input: Option<ElementBox>,
    #[serde(default)]
    new_input: Option<ElementBox>,
    #[serde(default)]
    confirm_input: Option<ElementBox>,
    #[allow(dead_code)]
    #[serde(default)]
    submit_btn: Option<ElementBox>,
    /// 提交后可能弹出的「其他设备将退出登录 / Change password」模态确认弹窗
    #[serde(default)]
    confirm_dialog_open: bool,
    #[serde(default)]
    confirm_dialog_btn: Option<ElementBox>,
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

/// 滚动按钮入视口并重新测量坐标的结果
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

/// 改密页输入框校验结果（仅返回长度和是否相等，严禁返回明文）
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilledFormCheck {
    #[serde(default)]
    form_kind: String,
    #[serde(default)]
    count: usize,
    #[serde(default)]
    has_current: bool,
    #[serde(default)]
    current_len: usize,
    #[serde(default)]
    new_len: usize,
    #[serde(default)]
    confirm_len: usize,
    #[serde(default)]
    new_matches_confirm: bool,
}

/// 公共 JS 辅助逻辑（供扫描、定位、校验、按钮测量与点击共享）：
/// - 支持 open Shadow DOM 穿透
/// - 支持「显示密码」切换为 `type="text"` 后的密码框识别
/// - 基于 autocomplete / name / id / aria-label / placeholder / label 语义识别 2 框与 3 框改密表单
/// - 提交按钮优先限定在密码框所在 `<form>` 内查找，避免误点顶部导航/返回/弹窗外干扰按钮
const PWD_DOM_HELPERS_JS: &str = r##"
  const queryAllDeep = (selector, root = document) => {
    const out = [];
    const seen = new Set();
    const visit = (node) => {
      if (!node || !node.querySelectorAll) return;
      try {
        for (const el of node.querySelectorAll(selector)) {
          if (!seen.has(el)) {
            seen.add(el);
            out.push(el);
          }
        }
      } catch (_) {}
      let all = [];
      try { all = node.querySelectorAll('*'); } catch (_) { all = []; }
      for (const el of all) {
        if (el && el.shadowRoot) {
          visit(el.shadowRoot);
        }
      }
    };
    visit(root);
    return out;
  };

  const hasHiddenOrInertAncestor = (el) => {
    let cur = el;
    let depth = 0;
    while (cur && cur.nodeType === 1 && depth < 32) {
      if (cur.hasAttribute && (cur.hasAttribute('inert') || cur.getAttribute('aria-hidden') === 'true')) {
        return true;
      }
      const st = window.getComputedStyle(cur);
      if (!st) return true;
      if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) {
        return true;
      }
      if (cur.parentElement) {
        cur = cur.parentElement;
      } else if (cur.getRootNode && cur.getRootNode().host) {
        cur = cur.getRootNode().host;
      } else {
        cur = null;
      }
      depth++;
    }
    return false;
  };

  const isVisible = (el) => {
    if (!el || el.disabled || (el.matches && el.matches(':disabled'))) return false;
    if (hasHiddenOrInertAncestor(el)) return false;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 10 || r.height < 10) return false;
    return true;
  };

  const getElLabelText = (el) => {
    if (!el) return '';
    const parts = [];
    const push = (s) => {
      if (!s) return;
      const t = String(s).trim().replace(/\s+/g, ' ');
      if (t) parts.push(t);
    };
    push(el.getAttribute && el.getAttribute('aria-label'));
    push(el.getAttribute && el.getAttribute('placeholder'));
    const labelledBy = el.getAttribute && el.getAttribute('aria-labelledby');
    if (labelledBy) {
      const rootNode = (el.getRootNode && el.getRootNode().getElementById) ? el.getRootNode() : document;
      for (const id of labelledBy.split(/\s+/)) {
        const ref = id ? (rootNode.getElementById(id) || document.getElementById(id)) : null;
        if (ref) push(ref.innerText || ref.textContent);
      }
    }
    if (el.labels && el.labels.length > 0) {
      for (const lb of el.labels) {
        push(lb.innerText || lb.textContent);
      }
    }
    if (el.id) {
      try {
        const lb = document.querySelector(`label[for="${CSS.escape(el.id)}"]`);
        if (lb) push(lb.innerText || lb.textContent);
      } catch (_) {}
    }
    const wrapLabel = el.closest ? el.closest('label') : null;
    if (wrapLabel) push(wrapLabel.innerText || wrapLabel.textContent);
    // Google Material / Wiz 字段容器常将标题放在相邻元素或父级容器顶部
    try {
      const container = el.closest && el.closest('[data-field], [jscontroller], .rFrNMe, .Xb9hP, .aCsJod');
      if (container) {
        const labelCandidate = container.querySelector('.AxOyFc, .snByac, label, [jsname="YRMmle"]');
        if (labelCandidate) push(labelCandidate.innerText || labelCandidate.textContent);
      }
    } catch (_) {}
    return parts.join(' ').replace(/[\u2018\u2019]/g, "'").toLowerCase();
  };

  const getUrlInfo = () => {
    const url = String(window.location.href || '');
    let host = '';
    let pathname = '';
    try {
      const parsed = new URL(url);
      host = (parsed.hostname || '').toLowerCase();
      pathname = (parsed.pathname || '').toLowerCase();
    } catch (_) {}
    return { url, host, pathname };
  };

  const isPasswordFieldCandidate = (el, isPasswordChangePath) => {
    if (!el || el.disabled || el.readOnly || (el.matches && el.matches(':disabled'))) return false;
    if (hasHiddenOrInertAncestor(el)) return false;
    if (el.getAttribute('tabindex') === '-1') return false;
    const nm = (el.name || '').toLowerCase();
    const id = (el.id || '').toLowerCase();
    if (nm.includes('hidden') || id.includes('hidden')) return false;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 40 || r.height < 20) return false;

    const typ = (el.type || '').toLowerCase();
    if (typ === 'password') return true;
    // 兼容用户或页面触发「显示密码」导致 type 切换为 text 的情况
    if (typ === 'text') {
      const ac = (el.getAttribute('autocomplete') || '').toLowerCase();
      const labelTxt = getElLabelText(el);
      if (ac === 'new-password' || ac === 'current-password') return true;
      if (
        nm === 'password'
        || nm === 'new_password'
        || nm === 'newpassword'
        || nm === 'confirmation_password'
        || nm === 'confirm_password'
        || nm === 'current_password'
        || nm === 'old_password'
        || nm.includes('passwd')
        || nm.includes('password')
      ) {
        return true;
      }
      if (
        isPasswordChangePath
        && (labelTxt.includes('password') || labelTxt.includes('密码') || labelTxt.includes('密碼'))
        && !labelTxt.includes('search')
        && !labelTxt.includes('搜索')
        && !labelTxt.includes('搜尋')
      ) {
        return true;
      }
    }
    return false;
  };

  const classifyPasswordRole = (el) => {
    const ac = (el.getAttribute('autocomplete') || '').toLowerCase().trim();
    const nm = (el.name || '').toLowerCase();
    const id = (el.id || '').toLowerCase();
    const labelTxt = getElLabelText(el);
    const meta = `${nm} ${id} ${labelTxt}`;

    if (
      ac === 'current-password'
      || nm.includes('current')
      || nm.includes('old_pass')
      || nm.includes('oldpass')
      || labelTxt.includes('current password')
      || labelTxt.includes('existing password')
      || labelTxt.includes('old password')
      || labelTxt.includes('当前密码')
      || labelTxt.includes('目前密码')
      || labelTxt.includes('目前的密码')
      || labelTxt.includes('目前的密碼')
      || labelTxt.includes('舊密碼')
      || labelTxt.includes('旧密码')
      || labelTxt.includes('原密码')
      || labelTxt.includes('原密碼')
    ) {
      return 'current';
    }
    if (
      nm.includes('confirm')
      || nm.includes('repeat')
      || nm.includes('retype')
      || id.includes('confirm')
      || labelTxt.includes('confirm')
      || labelTxt.includes('re-enter')
      || labelTxt.includes('reenter')
      || labelTxt.includes('verify')
      || labelTxt.includes('确认')
      || labelTxt.includes('確認')
      || labelTxt.includes('再次输入')
      || labelTxt.includes('再次輸入')
      || labelTxt.includes('重新输入')
      || labelTxt.includes('重新輸入')
    ) {
      return 'confirm';
    }
    if (
      ac === 'new-password'
      || nm === 'password'
      || nm.includes('new_pass')
      || nm.includes('newpass')
      || meta.includes('new password')
      || labelTxt.includes('新密码')
      || labelTxt.includes('新密碼')
    ) {
      return 'new';
    }
    return 'unknown';
  };

  const resolvePasswordForm = () => {
    const { host, pathname } = getUrlInfo();
    const isPasswordChangePath = host === 'myaccount.google.com' && pathname.includes('/signinoptions/password');
    const allInputs = queryAllDeep('input[type="password"], input[type="text"]');
    const visiblePwdEls = [];
    for (const el of allInputs) {
      if (isPasswordFieldCandidate(el, isPasswordChangePath)) {
        visiblePwdEls.push(el);
      }
    }
    if (visiblePwdEls.length < 2) {
      return {
        formKind: visiblePwdEls.length === 0 ? 'none' : 'ambiguous',
        all: visiblePwdEls,
        currentEl: null,
        newEl: null,
        confirmEl: null,
      };
    }

    // 若页面中存在多个密码框，优先按所属 <form> 分组，取最像改密表单的一组（2 或 3 框）
    let formEls = visiblePwdEls;
    if (visiblePwdEls.length > 3) {
      const byForm = new Map();
      for (const el of visiblePwdEls) {
        const f = el.closest('form') || document.body;
        if (!byForm.has(f)) byForm.set(f, []);
        byForm.get(f).push(el);
      }
      for (const group of byForm.values()) {
        if (group.length === 2 || group.length === 3) {
          formEls = group;
          break;
        }
      }
    }

    const roles = formEls.map((el) => classifyPasswordRole(el));

    if (formEls.length === 2) {
      // 若其中任意一个被明确标为 current（如单旧密码+未知框），绝不盲填
      if (roles.includes('current')) {
        return { formKind: 'ambiguous', all: formEls, currentEl: null, newEl: null, confirmEl: null };
      }
      let newIdx = roles.indexOf('new');
      let confirmIdx = roles.indexOf('confirm');
      if (confirmIdx !== -1 && newIdx === -1) {
        newIdx = confirmIdx === 0 ? 1 : 0;
      } else if (newIdx !== -1 && confirmIdx === -1) {
        confirmIdx = newIdx === 0 ? 1 : 0;
      } else if (newIdx === -1 && confirmIdx === -1) {
        // 典型 2 框改密页（两框都为 new-password 或未标特殊词）：按文档顺序 [0]=新密码, [1]=确认新密码
        newIdx = 0;
        confirmIdx = 1;
      }
      if (newIdx === confirmIdx) {
        newIdx = 0;
        confirmIdx = 1;
      }
      return {
        formKind: 'two_field',
        all: formEls,
        currentEl: null,
        newEl: formEls[newIdx],
        confirmEl: formEls[confirmIdx],
      };
    }

    if (formEls.length === 3) {
      const currentIndices = [];
      const confirmIndices = [];
      const newIndices = [];
      roles.forEach((r, idx) => {
        if (r === 'current') currentIndices.push(idx);
        else if (r === 'confirm') confirmIndices.push(idx);
        else if (r === 'new') newIndices.push(idx);
      });

      // 情况 A：明确识别出 1 个 current 框
      if (currentIndices.length === 1) {
        const curIdx = currentIndices[0];
        const remaining = [0, 1, 2].filter((i) => i !== curIdx);
        let confirmIdx = confirmIndices.find((i) => i !== curIdx);
        let newIdx = newIndices.find((i) => i !== curIdx && i !== confirmIdx);
        if (confirmIdx !== undefined && newIdx === undefined) {
          newIdx = remaining.find((i) => i !== confirmIdx);
        } else if (newIdx !== undefined && confirmIdx === undefined) {
          confirmIdx = remaining.find((i) => i !== newIdx);
        } else if (newIdx === undefined && confirmIdx === undefined) {
          newIdx = remaining[0];
          confirmIdx = remaining[1];
        }
        if (newIdx !== undefined && confirmIdx !== undefined && newIdx !== confirmIdx) {
          return {
            formKind: 'three_field',
            all: formEls,
            currentEl: formEls[curIdx],
            newEl: formEls[newIdx],
            confirmEl: formEls[confirmIdx],
          };
        }
      }

      // 情况 B：第 0 框未显式标 current，但后两框明确对应 new + confirm（经典 Google 3 框顺序）
      if (
        currentIndices.length === 0
        && roles[0] !== 'confirm'
        && roles[1] === 'new'
        && (roles[2] === 'confirm' || roles[2] === 'new')
        && (el => {
          const ac0 = (el.getAttribute('autocomplete') || '').toLowerCase();
          return ac0 !== 'new-password' || roles[2] === 'confirm';
        })(formEls[0])
      ) {
        // 仅在能够明确区分第 0 框不是 new-password（或有明确 confirm 语义且第 0 框不是 new-password）时认作 3 框
        const ac0 = (formEls[0].getAttribute('autocomplete') || '').toLowerCase();
        if (ac0 !== 'new-password') {
          return {
            formKind: 'three_field',
            all: formEls,
            currentEl: formEls[0],
            newEl: formEls[1],
            confirmEl: formEls[2],
          };
        }
      }

      return { formKind: 'ambiguous', all: formEls, currentEl: null, newEl: null, confirmEl: null };
    }

    return { formKind: 'ambiguous', all: formEls, currentEl: null, newEl: null, confirmEl: null };
  };

  const toBox = (el) => {
    if (!el) return null;
    const r = el.getBoundingClientRect();
    if (!r || r.width < 10 || r.height < 10) return null;
    return {
      x: Math.round(r.left + r.width / 2),
      y: Math.round(r.top + r.height / 2),
    };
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
    '取消',
    'back',
    '返回'
  ];

  const getBtnLabel = (el) => {
    const raw = (el.innerText || el.textContent || el.value || el.getAttribute('aria-label') || '')
      .trim()
      .replace(/\s+/g, ' ');
    return raw;
  };

  const findButtonInScope = (root, allowGenericSubmit) => {
    if (!root) return null;
    const candidates = queryAllDeep('button, [role="button"], input[type="submit"]', root);
    const isUsable = (el) => {
      if (!isVisible(el)) return false;
      if (el.getAttribute('aria-disabled') === 'true') return false;
      // 跳过模态弹窗内部的按钮（弹窗确认按钮由独立逻辑处理）
      if (root === document && el.closest && el.closest('[role="dialog"], [aria-modal="true"]')) {
        return false;
      }
      return true;
    };
    for (const el of candidates) {
      if (!isUsable(el)) continue;
      const lowerTxt = getBtnLabel(el).toLowerCase();
      if (exactSubmitKeywords.includes(lowerTxt)) return el;
    }
    for (const el of candidates) {
      if (!isUsable(el)) continue;
      const lowerTxt = getBtnLabel(el).toLowerCase();
      if (excludedSubmitTerms.some((ex) => lowerTxt.includes(ex))) continue;
      if (containsSubmitKeywords.some((kw) => lowerTxt.includes(kw))) return el;
    }
    if (allowGenericSubmit) {
      const formSubmits = queryAllDeep('button[type="submit"], input[type="submit"]', root);
      for (const el of formSubmits) {
        if (!isUsable(el)) continue;
        const lowerTxt = getBtnLabel(el).toLowerCase();
        if (excludedSubmitTerms.some((ex) => lowerTxt.includes(ex))) continue;
        return el;
      }
    }
    return null;
  };

  const findFormSubmitBtn = (formInfo) => {
    const anchor = formInfo.confirmEl || formInfo.newEl || formInfo.all[0] || null;
    const pwdForm = anchor ? anchor.closest('form') : null;
    if (pwdForm) {
      const inForm = findButtonInScope(pwdForm, true);
      if (inForm) return inForm;
    }
    const mainScope = anchor ? anchor.closest('main, [role="main"]') : null;
    if (mainScope) {
      const inMain = findButtonInScope(mainScope, false);
      if (inMain) return inMain;
    }
    return findButtonInScope(document, false);
  };

  // 检测改密后的二次确认模态弹窗（例如「其他设备将退出登录 / Change password」）
  const findConfirmDialogInfo = () => {
    const dialogs = queryAllDeep('[role="dialog"], [aria-modal="true"]').filter((d) => isVisible(d));
    if (dialogs.length === 0) {
      return { open: false, btn: null };
    }
    const dialogConfirmExact = [
      'change password',
      '更改密码',
      '變更密碼',
      'confirm',
      '确认',
      '確認',
      'ok',
      '确定',
      '確定',
      'continue',
      '继续',
      '繼續'
    ];
    const dialogConfirmContains = [
      'change password',
      '更改密码',
      '變更密碼',
      'confirm',
      '确认更改',
      '確認變更'
    ];
    const dialogContextKeywords = [
      'password',
      'signed out',
      'sign out',
      'other devices',
      'stay signed in',
      '密码',
      '密碼',
      '退出登录',
      '登出',
      '其他设备',
      '其他裝置'
    ];
    // 取最后一个可见弹窗（后挂载通常在最上层）
    for (let i = dialogs.length - 1; i >= 0; i--) {
      const dlg = dialogs[i];
      const dlgText = (dlg.innerText || dlg.textContent || '').replace(/[\u2018\u2019]/g, "'").toLowerCase();
      if (!dialogContextKeywords.some((kw) => dlgText.includes(kw))) {
        continue;
      }
      const btns = queryAllDeep('button, [role="button"], input[type="submit"]', dlg).filter(
        (b) => isVisible(b) && b.getAttribute('aria-disabled') !== 'true'
      );
      let matched = null;
      for (const b of btns) {
        const lt = getBtnLabel(b).toLowerCase();
        if (excludedSubmitTerms.some((ex) => lt === ex || lt.includes(ex))) continue;
        if (dialogConfirmExact.includes(lt)) {
          matched = b;
          break;
        }
      }
      if (!matched) {
        for (const b of btns) {
          const lt = getBtnLabel(b).toLowerCase();
          if (excludedSubmitTerms.some((ex) => lt === ex || lt.includes(ex))) continue;
          if (dialogConfirmContains.some((kw) => lt.includes(kw))) {
            matched = b;
            break;
          }
        }
      }
      if (matched) {
        return { open: true, btn: matched };
      }
    }
    return { open: false, btn: null };
  };

  const dispatchRealishClick = (target) => {
    try { target.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' }); } catch (_) {}
    try { target.focus(); } catch (_) {}
    const r = target.getBoundingClientRect();
    const cx = r.left + r.width / 2;
    const cy = r.top + r.height / 2;
    for (const evType of ['pointerdown', 'mousedown', 'pointerup', 'mouseup']) {
      try {
        target.dispatchEvent(new MouseEvent(evType, {
          bubbles: true,
          cancelable: true,
          view: window,
          clientX: cx,
          clientY: cy,
          button: 0,
        }));
      } catch (_) {}
    }
    try { target.click(); return true; } catch (_) {}
    return false;
  };
"##;

fn build_scan_password_page_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const {{ url, host, pathname }} = getUrlInfo();
  const lowerUrl = url.toLowerCase();
  const readyState = String(document.readyState || '');
  const title = String(document.title || '').trim();
  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = bodyText.replace(/[\u2018\u2019]/g, "'").toLowerCase();

  const isChromeError = lowerUrl.startsWith('chrome-error://')
    || lowerUrl.startsWith('about:blank')
    || lowerUrl === '';
  // 严格按 hostname 判断，避免 myaccount URL 的 query 参数带有 accounts.google.com/ 时误判
  const isAccountsHost = host === 'accounts.google.com' || host.endsWith('.accounts.google.com');
  const isPasswordChangePath = host === 'myaccount.google.com' && pathname.includes('/signinoptions/password');

  const blockedMyaccountPaths = [
    '/signinoptions/password',
    '/intro',
    '/error',
    '/disabled',
    '/deletedaccount',
    '/notfound',
    '/unsupported',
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
    "couldn't change",
    'cannot change',
    'try again later',
    '无法更改',
    '無法變更',
    '无法修改',
    '無法修改'
  ];
  const hasPageLevelError = pageErrorPhrases.some((p) => bodyLower.includes(p));
  const isMyaccountNonPassword = host === 'myaccount.google.com'
    && !blockedMyaccountPaths.some((p) => pathname.includes(p))
    && !hasPageLevelError
    && bodyText.trim().length > 20;

  let pageBusy = false;
  try {{
    const busyNodes = queryAllDeep('[aria-busy="true"], [role="progressbar"]:not([aria-hidden="true"])');
    for (const n of busyNodes) {{
      if (isVisible(n)) {{
        pageBusy = true;
        break;
      }}
    }}
  }} catch (_) {{}}

  const formInfo = resolvePasswordForm();
  const passwordInputs = formInfo.all
    .map((el) => toBox(el))
    .filter(Boolean);
  const currentInput = toBox(formInfo.currentEl);
  const newInput = toBox(formInfo.newEl);
  const confirmInput = toBox(formInfo.confirmEl);

  let submitBtn = null;
  try {{
    const matchedEl = findFormSubmitBtn(formInfo);
    if (matchedEl) {{
      submitBtn = toBox(matchedEl);
    }}
  }} catch (_) {{}}

  const dialogInfo = findConfirmDialogInfo();
  const confirmDialogOpen = dialogInfo.open;
  const confirmDialogBtn = toBox(dialogInfo.btn);

  // Google 改密页默认静态密码规则说明（绝对不能当作提交后的 inlineError！）
  const isStaticPasswordHelpText = (rawText) => {{
    const t = String(rawText || '').replace(/[\u2018\u2019]/g, "'").trim().toLowerCase();
    if (!t) return true;
    const staticHelpPatterns = [
      'use at least 8 characters',
      "don't use a password from another site",
      'something too obvious like your pet',
      'password strength:',
      '至少包含 8 个字符。请勿使用',
      '请勿使用其他网站的密码',
      '过于明显的字词',
      '密碼強度',
      '密码强度',
      '至少包含 8 個字元。請勿使用',
      '請勿使用其他網站的密碼',
      '太過明顯的字詞'
    ];
    return staticHelpPatterns.some((p) => t.includes(p));
  }};

  // 明确命中真实拒绝关键词的文本绝不因同段含静态规则说明而被整条丢弃
  const hasRealRejectionKeyword = (rawText) => {{
    const tl = String(rawText || '').replace(/[\u2018\u2019]/g, "'").trim().toLowerCase();
    if (!tl) return false;
    const realRejectPatterns = [
      'stronger password',
      'wrong password',
      'incorrect password',
      'used before',
      "don't match",
      'do not match',
      'cannot be',
      "can't be",
      'too short',
      '密码不正确',
      '密码错误',
      '两次输入',
      '使用过',
      '更强的密码'
    ];
    return realRejectPatterns.some((p) => tl.includes(p));
  }};

  // 严格提取真正的错误元素（绝不扫普通静态说明文案！）
  const errParts = [];
  const pushErr = (text, isStrictErrorNode) => {{
    const t = String(text || '').trim().replace(/\s+/g, ' ');
    if (!t || t.length > 260) return;
    if (!hasRealRejectionKeyword(t) && isStaticPasswordHelpText(t)) return;
    // 排除成功提示被误放入 alert/live 区域
    const tl = t.replace(/[\u2018\u2019]/g, "'").toLowerCase();
    if (
      tl.includes('password changed successfully')
      || tl === 'password changed'
      || tl === 'your password was changed'
      || tl === '您的密码已更改'
      || tl === '密码已更改'
      || tl === '密码更改成功'
      || tl === '您的密碼已變更'
      || tl === '密碼已變更'
    ) {{
      return;
    }}
    if (!isStrictErrorNode && tl.length < 4) return;
    if (!errParts.includes(t)) {{
      errParts.push(t);
    }}
  }};

  // 1) 明确的错误语义节点（role="alert" / aria-live="assertive" / Google 错误类名）
  const strictErrSelectors = [
    '[role="alert"]',
    '[aria-live="assertive"]',
    '[jsname="B34EJ"]',
    '.o6cuMc',
    '.OyEIQ',
    '.Ekjuhf',
    '.LXRPh'
  ];
  for (const sel of strictErrSelectors) {{
    const nodes = queryAllDeep(sel);
    for (const el of nodes) {{
      if (!isVisible(el)) continue;
      // 跳过仅呈现密码强度评级的 live 节点
      const txt = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
      pushErr(txt, true);
    }}
  }}

  // 2) 通过 aria-invalid="true" 绑定的输入框错误描述（aria-errormessage / aria-describedby）
  for (const inputEl of formInfo.all) {{
    if (inputEl.getAttribute('aria-invalid') !== 'true') continue;
    const ids = []
      .concat((inputEl.getAttribute('aria-errormessage') || '').split(/\s+/))
      .concat((inputEl.getAttribute('aria-describedby') || '').split(/\s+/))
      .filter(Boolean);
    for (const id of ids) {{
      const ref = document.getElementById(id);
      if (ref && isVisible(ref)) {{
        pushErr(ref.innerText || ref.textContent || '', true);
      }}
    }}
    // 兜底：若 aria-invalid="true" 所在字段容器内有明显的红色错误提示文本（且不是静态规则帮助）
    try {{
      const fieldBox = inputEl.closest('[jscontroller], .rFrNMe, .Xb9hP, .aCsJod, [data-field]');
      if (fieldBox) {{
        const msgNodes = fieldBox.querySelectorAll('[aria-live], .dEOOab, .LXRPh, .jibhHc, [jsname="h9d3hd"]');
        for (const mn of msgNodes) {{
          if (!isVisible(mn)) continue;
          pushErr(mn.innerText || mn.textContent || '', true);
        }}
      }}
    }} catch (_) {{}}
  }}

  // 3) aria-live="polite" 仅在明确包含拒绝/错误关键词且不是静态帮助提示时采信
  if (errParts.length === 0) {{
    const politeNodes = queryAllDeep('[aria-live="polite"]');
    const politeErrHints = [
      'stronger password',
      'more secure password',
      'used this password',
      'used before',
      'recently used',
      'previously used',
      "don't match",
      "didn't match",
      'password is too',
      'choose a different password',
      'try another password',
      "can't start or end with a blank space",
      "can't contain",
      'only use letters, numbers',
      'wrong password',
      'incorrect password',
      'too common',
      'easy to guess',
      '密码太弱',
      '更强的密码',
      '使用过此密码',
      '曾使用过',
      '不一致',
      '不匹配',
      '不能以空格开头',
      '不能以空格结尾',
      '只能使用字母',
      '密码不正确',
      '密码错误',
      '过于常见',
      '太常见',
      '容易被猜到',
      '密碼強度不足',
      '更強的密碼',
      '曾經使用過',
      '不相符',
      '開頭或結尾不能有空格',
      '只能使用字母',
      '密碼不正確',
      '密碼錯誤'
    ];
    for (const el of politeNodes) {{
      if (!isVisible(el)) continue;
      const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
      if (!t || t.length > 260 || (!hasRealRejectionKeyword(t) && isStaticPasswordHelpText(t))) continue;
      const tl = t.replace(/[\u2018\u2019]/g, "'").toLowerCase();
      if (politeErrHints.some((kw) => tl.includes(kw))) {{
        pushErr(t, false);
      }}
    }}
  }}
  const inlineError = errParts.join(' | ').slice(0, 320);

  // 成功提示文案检测：仅在 myaccount.google.com 下才判定，且严格排除历史改密提示（如 "Your password was changed 5 days ago" / "Password changed Oct 12, 2025"）
  const successPhrases = [
    'your password was changed',
    'password changed successfully',
    'password changed',
    '您的密码已更改',
    '密码已更改',
    '密码更改成功',
    '您的密碼已變更',
    '已變更密碼',
    '密碼已變更'
  ];
  const strictBodySuccessPhrases = [
    'your password was changed',
    'password changed successfully',
    '您的密码已更改',
    '密码已更改',
    '密码更改成功',
    '您的密碼已變更',
    '已變更密碼',
    '密碼已變更'
  ];
  const isHistoricalChangedText = (text) => {{
    const tl = String(text || '').replace(/[\u2018\u2019]/g, "'").toLowerCase();
    return /\bwas changed\b[\s\S]{{0,40}}\bago\b/.test(tl)
      || /changed\s+\d+\s+(second|minute|hour|day|week|month|year)s?\s+ago/.test(tl)
      || /changed\s+(?:on\s+)?(?:jan|feb|mar|apr|may|jun|jul|aug|sep|oct|nov|dec|\d{{4}}|\d{{1,2}}[\/\-.]\d{{1,2}})/.test(tl)
      || /(?:分钟|小时|小時|天|周|週|个月|個月|年)前(?:更改|變更|修改)/.test(tl)
      || /(?:更改|變更|修改)\s*\d+\s*(?:分钟|小时|小時|天|周|週|个月|個月|年)前/.test(tl)
      || /last changed/.test(tl)
      || /上次更改/.test(tl)
      || /上次變更/.test(tl);
  }};

  let hasSuccessBanner = false;
  if (host === 'myaccount.google.com' && !isAccountsHost && !hasPageLevelError) {{
    try {{
      const statusNodes = queryAllDeep('[role="status"], [aria-live="polite"], [aria-live="assertive"], [role="alert"], .VfPpkd-gIZMF, [jsname="fmcmS"]');
      for (const el of statusNodes) {{
        if (!isVisible(el)) continue;
        const t = (el.innerText || el.textContent || '').trim().replace(/\s+/g, ' ');
        if (!t || t.length > 200 || isHistoricalChangedText(t)) continue;
        const tl = t.replace(/[\u2018\u2019]/g, "'").toLowerCase();
        if (successPhrases.some((p) => tl.includes(p))) {{
          hasSuccessBanner = true;
          break;
        }}
      }}
    }} catch (_) {{}}
    if (!hasSuccessBanner && !isPasswordChangePath && !isHistoricalChangedText(bodyLower)) {{
      for (const p of strictBodySuccessPhrases) {{
        const idx = bodyLower.indexOf(p);
        if (idx !== -1) {{
          const snippet = bodyLower.slice(Math.max(0, idx - 32), idx + p.length + 48);
          if (!isHistoricalChangedText(snippet)) {{
            hasSuccessBanner = true;
            break;
          }}
        }}
      }}
    }}
  }}

  return {{
    url,
    readyState,
    title,
    isAccountsHost,
    isPasswordChangePath,
    isMyaccountNonPassword,
    isChromeError,
    pageBusy,
    passwordInputs,
    formKind: formInfo.formKind,
    currentInput,
    newInput,
    confirmInput,
    submitBtn,
    confirmDialogOpen,
    confirmDialogBtn,
    inlineError,
    hasSuccessBanner
  }};
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

fn build_password_role_selector_js(role: &str) -> String {
    let field_expr = match role {
        "current" => "info.currentEl",
        "new" => "info.newEl",
        "confirm" => "info.confirmEl",
        _ => "null",
    };
    format!(
        r##"(() => {{
{helpers}
  const info = resolvePasswordForm();
  return {field_expr} || null;
}})()"##,
        helpers = PWD_DOM_HELPERS_JS,
        field_expr = field_expr
    )
}

fn build_verify_pwd_form_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const info = resolvePasswordForm();
  const vc = info.currentEl ? String(info.currentEl.value || '') : '';
  const vn = info.newEl ? String(info.newEl.value || '') : '';
  const vf = info.confirmEl ? String(info.confirmEl.value || '') : '';
  return {{
    formKind: info.formKind,
    count: info.all.length,
    hasCurrent: Boolean(info.currentEl),
    currentLen: vc.length,
    newLen: vn.length,
    confirmLen: vf.length,
    newMatchesConfirm: Boolean(info.newEl && info.confirmEl) && vn === vf
  }};
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

fn build_scroll_and_measure_submit_btn_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const formInfo = resolvePasswordForm();
  const target = findFormSubmitBtn(formInfo);
  if (!target) {{
    return {{ found: false, x: 0, y: 0, inViewport: false }};
  }}
  try {{ target.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
  const r = target.getBoundingClientRect();
  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const x = Math.round(r.left + r.width / 2);
  const y = Math.round(r.top + r.height / 2);
  const inViewport = x > 0 && x < vw && y > 0 && y < vh;
  return {{ found: true, x, y, inViewport }};
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

fn build_click_submit_btn_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const formInfo = resolvePasswordForm();
  const target = findFormSubmitBtn(formInfo);
  if (target && dispatchRealishClick(target)) {{
    return 'clicked';
  }}
  return '';
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

fn build_scroll_and_measure_confirm_dialog_btn_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const info = findConfirmDialogInfo();
  const target = info.btn;
  if (!info.open || !target) {{
    return {{ found: false, x: 0, y: 0, inViewport: false }};
  }}
  try {{ target.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); }} catch (_) {{}}
  const r = target.getBoundingClientRect();
  const vw = window.innerWidth || document.documentElement.clientWidth || 0;
  const vh = window.innerHeight || document.documentElement.clientHeight || 0;
  const x = Math.round(r.left + r.width / 2);
  const y = Math.round(r.top + r.height / 2);
  const inViewport = x > 0 && x < vw && y > 0 && y < vh;
  return {{ found: true, x, y, inViewport }};
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

fn build_click_confirm_dialog_btn_js() -> String {
    format!(
        r##"(() => {{
{helpers}
  const info = findConfirmDialogInfo();
  if (info.open && info.btn && dispatchRealishClick(info.btn)) {{
    return 'clicked';
  }}
  return '';
}})()"##,
        helpers = PWD_DOM_HELPERS_JS
    )
}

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
    let script = build_scan_password_page_js();
    let val = cdp.eval_json(&script).await?;
    serde_json::from_value::<PasswordPageScan>(val)
        .map_err(|e| format!("解析改密页扫描结果失败: {}", e))
}

async fn scroll_and_measure_submit_btn(cdp: &CdpClient) -> SubmitBtnMeasure {
    let script = build_scroll_and_measure_submit_btn_js();
    match cdp.eval_json(&script).await {
        Ok(val) => serde_json::from_value::<SubmitBtnMeasure>(val).unwrap_or_default(),
        Err(_) => SubmitBtnMeasure::default(),
    }
}

async fn scroll_and_measure_confirm_dialog_btn(cdp: &CdpClient) -> SubmitBtnMeasure {
    let script = build_scroll_and_measure_confirm_dialog_btn_js();
    match cdp.eval_json(&script).await {
        Ok(val) => serde_json::from_value::<SubmitBtnMeasure>(val).unwrap_or_default(),
        Err(_) => SubmitBtnMeasure::default(),
    }
}

/// 检查页面快照是否已命中的 A 类风控 / 不可继续死路
/// - `account_disabled` 属于单号状态（与 `automation.rs::is_risk_login_step` 口径一致），不计为环境风控熔断信号
/// - `browser_not_secure` / `identity_unverifiable` / `security_change_blocked` 均计为环境风控信号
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
    if snap.has_browser_not_secure {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "browser_not_secure".to_string(),
            message: "Google 拦截当前浏览器会话（此浏览器或应用可能不安全）".to_string(),
            is_risk_signal: true,
        });
    }
    if snap.has_account_disabled {
        return Some(SecurityRotateStepOutcome::TerminalFailed {
            reason_code: "account_disabled".to_string(),
            message: "该 Google 账号已被停用，无法修改密码".to_string(),
            is_risk_signal: false,
        });
    }
    None
}

fn map_reauth_outcome(outcome: AutoLoginOutcome) -> Option<SecurityRotateStepOutcome> {
    match outcome.status.as_str() {
        "done" | "already_logged_in" => None,
        "cancelled" => Some(SecurityRotateStepOutcome::Cancelled(
            if outcome.message.is_empty() {
                "用户已取消改密任务".to_string()
            } else {
                outcome.message
            },
        )),
        "terminal_failed" => {
            let reason_code = match outcome.step.as_str() {
                "identity_unverifiable" => "identity_unverifiable",
                "security_change_blocked" => "security_change_blocked",
                "browser_not_secure" => "browser_not_secure",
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
                is_risk_signal: reason_code != "account_disabled",
            })
        }
        "manual_action_needed" => {
            if outcome.step == "browser_not_secure" {
                Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "browser_not_secure".to_string(),
                    message: if outcome.message.is_empty() {
                        "Google 拦截当前浏览器会话（browser_not_secure）".to_string()
                    } else {
                        outcome.message
                    },
                    is_risk_signal: true,
                })
            } else if outcome.step == "account_disabled" {
                Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "account_disabled".to_string(),
                    message: if outcome.message.is_empty() {
                        "该 Google 账号已被停用，无法修改密码".to_string()
                    } else {
                        outcome.message
                    },
                    is_risk_signal: false,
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
                || outcome.step == "browser_not_secure"
                || outcome.step == "account_disabled"
            {
                let is_risk = outcome.step != "account_disabled";
                return Some(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: outcome.step,
                    message: if outcome.message.is_empty() {
                        "Google 拦截或拒绝当前安全操作".to_string()
                    } else {
                        outcome.message
                    },
                    is_risk_signal: is_risk,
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

/// 判断文本是否是 Google 改密页默认静态规则提示（绝不可误判为密码被拒绝）
fn is_static_password_help_text(text: &str) -> bool {
    let normalized = text.replace(['\u{2018}', '\u{2019}'], "'").to_lowercase();
    const STATIC_HELP_PHRASES: &[&str] = &[
        "use at least 8 characters",
        "don't use a password from another site",
        "something too obvious like your pet",
        "password strength:",
        "至少包含 8 个字符。请勿使用",
        "请勿使用其他网站的密码",
        "过于明显的字词",
        "至少包含 8 個字元。請勿使用",
        "請勿使用其他網站的密碼",
        "太過明顯的字詞",
    ];
    STATIC_HELP_PHRASES.iter().any(|p| normalized.contains(p))
}

fn is_password_rejection_error(inline_error: &str) -> bool {
    if inline_error.trim().is_empty() {
        return false;
    }
    let normalized = inline_error
        .replace(['\u{2018}', '\u{2019}'], "'")
        .to_lowercase();
    // 与 JS 侧 `hasRealRejectionKeyword` 同口径：命中明确强拒绝关键词时直接返回 true，
    // 绝不因同段夹带静态规则帮助文案而被 `is_static_password_help_text` 否掉。
    const STRONG_REJECT_KEYWORDS: &[&str] = &[
        "stronger password",
        "more secure password",
        "used this password",
        "used before",
        "recently used",
        "previously used",
        "don't match",
        "do not match",
        "didn't match",
        "cannot be",
        "can't be",
        "too short",
        "password is too",
        "choose a different password",
        "try another password",
        "can't start or end with a blank space",
        "can't contain",
        "only use letters, numbers",
        "wrong password",
        "incorrect password",
        "too common",
        "easy to guess",
        "密码太弱",
        "更强的密码",
        "使用过",
        "两次输入",
        "不一致",
        "不匹配",
        "不能以空格开头",
        "不能以空格结尾",
        "只能使用字母",
        "密码不正确",
        "密码错误",
        "过于常见",
        "太常见",
        "容易被猜到",
        "密碼強度不足",
        "更強的密碼",
        "曾經使用過",
        "不相符",
        "開頭或結尾不能有空格",
        "密碼不正確",
        "密碼錯誤",
    ];
    if STRONG_REJECT_KEYWORDS
        .iter()
        .any(|kw| normalized.contains(kw))
    {
        return true;
    }
    if is_static_password_help_text(inline_error) {
        return false;
    }
    const WEAK_KEYWORDS: &[&str] = &[
        "at least 8",
        "至少包含 8 个字符",
        "至少 8 个字符",
        "至少包含 8 個字元",
    ];
    WEAK_KEYWORDS.iter().any(|kw| normalized.contains(kw))
}

/// 严格按 URL host 与 pathname 判断是否为 myaccount.google.com 改密路径（不检查 query）
fn is_myaccount_password_change_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    path.contains("/signinoptions/password")
}

/// 严格按 URL host 与 pathname 判断是否安全落在 myaccount.google.com 的明确成功落地页
/// - 仅检查 host 与 path，绝不对 query 参数做子串匹配（防止 `?continue=.../signinoptions/password` 误伤）
/// - 使用白名单/安全前缀（如 `/security`、`/`、`/u/<n>/security`、`/u/<n>`），排除异常/错误/挑战/不支持路径
fn is_safe_myaccount_non_password_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    const BLOCKED_PATHS: &[&str] = &[
        "/signinoptions/password",
        "/intro",
        "/error",
        "/disabled",
        "/deletedaccount",
        "/notfound",
        "/unsupported",
        "/security-checkup",
        "/signin/rejected",
        "/challenge/",
    ];
    if BLOCKED_PATHS.iter().any(|p| path.contains(p)) {
        return false;
    }

    // 规范化掉多账号前缀 `/u/<数字>` 后核验落地路径，仅接受明确的改密 `continue` 目标页（/security 或根首页）
    let normalized_path = strip_google_u_prefix(&path);
    matches!(
        normalized_path,
        "" | "/" | "/security" | "/security/" | "/personal-info" | "/personal-info/"
    )
}

fn strip_google_u_prefix(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("/u/") {
        if let Some(idx) = rest.find('/') {
            let digits = &rest[..idx];
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                return &rest[idx..];
            }
        } else if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return "/";
        }
    }
    path
}

fn is_accounts_host_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    host == "accounts.google.com" || host.ends_with(".accounts.google.com")
}

/// 严密判定改密是否已明确生效：
/// 1) 绝对禁止在 `accounts.google.com` 或非 `myaccount.google.com` 域名下判成功
/// 2) 必须不存在密码拒绝报错、不处于 `page_busy`、不处于二次确认弹窗中
/// 3) 正向成功信号二选一：
///    - 信号 A：`myaccount.google.com` 上明确捕获到成功 banner/toast 且密码输入框已消失
///    - 信号 B：提交前确实位于 `/signinoptions/password`，提交后真正发生了页面跳转并稳定落到
///      `myaccount.google.com` 的安全目标页（如 `/security`）且密码框已消失、页面无错误
fn is_confirmed_password_change_scan(
    scan: &PasswordPageScan,
    url_before_click: &str,
    started_on_password_page: bool,
) -> bool {
    if scan.is_accounts_host || is_accounts_host_url(&scan.url) {
        return false;
    }
    if scan.is_chrome_error || scan.page_busy || scan.confirm_dialog_open {
        return false;
    }
    if !scan.inline_error.is_empty() && is_password_rejection_error(&scan.inline_error) {
        return false;
    }

    let Ok(parsed) = url::Url::parse(scan.url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "myaccount.google.com" {
        return false;
    }

    // 正向信号 A：在 myaccount.google.com 上捕获到明确成功 banner 且改密输入框已消失
    if scan.has_success_banner && scan.password_inputs.is_empty() {
        return true;
    }

    // 正向信号 B：确实从改密页提交并导航离开，稳定落到安全目标页（如 continue=/security），且密码框已消失
    if started_on_password_page
        && scan.is_myaccount_non_password
        && !scan.is_password_change_path
        && scan.password_inputs.is_empty()
        && scan.url != url_before_click
        && is_safe_myaccount_non_password_url(&scan.url)
    {
        return true;
    }

    false
}

fn is_reauth_signin_required_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    if host != "accounts.google.com" && !host.ends_with(".accounts.google.com") {
        return false;
    }
    let path = parsed.path().to_ascii_lowercase();
    path.starts_with("/v3/signin")
        || path.starts_with("/signin")
        || path.starts_with("/servicelogin")
        || path.starts_with("/accountchooser")
        || path.starts_with("/interactivelogin")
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

/// 尝试等待改密页表单出现（支持 2 框或 3 框语义识别），自动处理 speedbump 与突发 Reauth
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
                if scan.is_accounts_host || is_accounts_host_url(&scan.url) {
                    if *sudden_reauth_count < MAX_SUDDEN_REAUTH_INTERCEPTS {
                        *sudden_reauth_count += 1;
                        on_step("sudden_reauth", "检测到 Google 二次身份验证跳转，正在自动处理...");
                        // 始终传干净的 PASSWORD_CHANGE_URL，避免重复导航一次性 accounts.google.com 挑战 URL
                        // 并保证 MyAccountReauth 的落地页判断准确匹配 /signinoptions/password
                        let outcome = run_reauth_with_watchdog(
                            cdp,
                            PASSWORD_CHANGE_URL,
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

                if !scan.page_busy && scan.password_inputs.len() >= 2 {
                    if scan.form_kind == "two_field" || scan.form_kind == "three_field" {
                        return Ok(Ok(scan));
                    }
                    return Ok(Err(SecurityRotateStepOutcome::Failed {
                        reason_code: "unexpected_password_form".to_string(),
                        message: format!(
                            "检测到无法明确识别字段语义的改密表单（共 {} 个密码框），已中止以避免错填",
                            scan.password_inputs.len()
                        ),
                    }));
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

/// 填写单个语义角色密码框（每次填写前实时定位/测量坐标，防止密码强度条动态展开导致旧坐标过期）
async fn fill_password_role_field(
    cdp: &CdpClient,
    role: &str,
    value: &str,
    fallback_box: Option<&ElementBox>,
) -> Result<bool, String> {
    let selector_js = build_password_role_selector_js(role);
    // 先尝试重新测量当前实时坐标（避免前一个框填写后展开密码强度条导致坐标下移）
    let (fx, fy) = match cdp.scroll_and_wait_stable_box(&selector_js).await {
        Some((x, y)) => (x, y),
        None => match fallback_box {
            Some(b) => (b.x, b.y),
            None => return Ok(false),
        },
    };
    cdp.fill_input_without_submit(&selector_js, value, fx, fy)
        .await
}

/// 在已登录目标账号的可见浏览器 CDP 会话上执行 Google 自动改密码（含 Reauth、突发验证拦截、看门狗与提交歧义自校验）
#[allow(clippy::too_many_arguments)]
pub async fn rotate_google_password_on_cdp<FStep, FHuman, FResumed, FPreSubmit>(
    cdp: &CdpClient,
    creds: &GoogleLoginCredentials,
    new_password: &str,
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

    // 阶段 2：等待改密表单就绪，非预期页 / 白屏 / chrome-error 最多执行 1 次重载恢复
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
                // 直接委托 run_reauth_with_watchdog 导航到 PASSWORD_CHANGE_URL，避免连续两次 Page.navigate 互相打断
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

    // 阶段 3：按表单语义（2 框或 3 框）填写密码并做长度与一致性二次校验（严禁泄露明文）
    let is_three_field = form_scan.form_kind == "three_field";
    if is_three_field {
        if creds.password.is_empty() {
            return Ok(SecurityRotateStepOutcome::Failed {
                reason_code: "missing_current_password".to_string(),
                message: "Google 改密页要求输入当前密码，但本地未保存当前密码".to_string(),
            });
        }
        on_step(
            "fill_new_password",
            "检测到 3 框改密表单，正在填写当前密码与新密码...",
        );
        let filled_current = fill_password_role_field(
            cdp,
            "current",
            &creds.password,
            form_scan.current_input.as_ref(),
        )
        .await
        .map_err(|_| "填写当前密码输入框失败（CDP 通信异常或输入框已消失）".to_string())?;
        if !filled_current {
            return Ok(SecurityRotateStepOutcome::Failed {
                reason_code: "fill_password_failed".to_string(),
                message: "未能向当前密码输入框写入内容".to_string(),
            });
        }
        sleep(Duration::from_millis(160)).await;
    } else if form_scan.form_kind == "two_field" {
        on_step("fill_new_password", "正在填写新密码并核验双框一致...");
    } else {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "unexpected_password_form".to_string(),
            message: format!(
                "无法确认改密表单字段语义（检测到 {} 个密码框，类型：{}）",
                form_scan.password_inputs.len(),
                form_scan.form_kind
            ),
        });
    }

    let filled_new = fill_password_role_field(
        cdp,
        "new",
        new_password,
        form_scan.new_input.as_ref(),
    )
    .await
    .map_err(|_| "填写新密码输入框失败（CDP 通信异常或输入框已消失）".to_string())?;
    if !filled_new {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "fill_password_failed".to_string(),
            message: "未能向新密码输入框写入内容".to_string(),
        });
    }

    // 等待可能动态展开的密码强度条稳定后再测量并填写确认新密码框
    sleep(Duration::from_millis(200)).await;

    let filled_confirm = fill_password_role_field(
        cdp,
        "confirm",
        new_password,
        form_scan.confirm_input.as_ref(),
    )
    .await
    .map_err(|_| "填写确认新密码输入框失败（CDP 通信异常或输入框已消失）".to_string())?;
    if !filled_confirm {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "fill_password_failed".to_string(),
            message: "未能向确认新密码输入框写入内容".to_string(),
        });
    }

    sleep(Duration::from_millis(120)).await;

    // JS 长度与一致性校验（以 UTF-16 code units 对比 JS String.length，绝不返回明文）
    let expected_new_utf16_len = new_password.encode_utf16().count();
    let expected_cur_utf16_len = creds.password.encode_utf16().count();
    let verify_script = build_verify_pwd_form_js();
    let check_val = cdp
        .eval_json(&verify_script)
        .await
        .map_err(|e| format!("校验改密表单输入状态失败: {}", e))?;
    let form_check: FilledFormCheck = serde_json::from_value(check_val)
        .map_err(|e| format!("解析改密表单校验结果失败: {}", e))?;

    let current_ok = if is_three_field {
        form_check.has_current && form_check.current_len == expected_cur_utf16_len
    } else {
        true
    };
    if form_check.count < 2
        || !current_ok
        || !form_check.new_matches_confirm
        || form_check.new_len != expected_new_utf16_len
        || form_check.confirm_len != expected_new_utf16_len
    {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "password_fill_mismatch".to_string(),
            message: format!(
                "密码框写入校验未通过（模式 {}，检测到 {} 个框，当前/新/确认长度 {} / {} / {}，期望新密码长度 {}）",
                form_check.form_kind,
                form_check.count,
                form_check.current_len,
                form_check.new_len,
                form_check.confirm_len,
                expected_new_utf16_len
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

    // 阶段 4：滚动提交按钮入视口并重新测量坐标 -> 确认找到提交按钮后再写 WAL -> 视口内坐标点击，否则或无反应时 JS 兜底点击
    on_step("submit_new_password", "正在提交更改密码请求...");
    let latest_before_click = scan_password_page(cdp).await.unwrap_or(form_scan);
    let url_before_click = latest_before_click.url.clone();
    let started_on_password_page =
        latest_before_click.is_password_change_path || is_myaccount_password_change_url(&url_before_click);
    let mut submitted = false;
    let mut used_coord_click = false;
    let mut pre_submit_wal_written = false;

    let initial_measure = scroll_and_measure_submit_btn(cdp).await;
    if initial_measure.found {
        sleep(Duration::from_millis(180)).await;
        let remeasured = scroll_and_measure_submit_btn(cdp).await;
        if remeasured.found && remeasured.in_viewport {
            // Write-Ahead 预落盘：确认提交按钮在视口内即将点击前写入恢复黑匣子，避免 submit_button_not_found 产生无效 WAL
            on_candidate_before_submit(new_password);
            pre_submit_wal_written = true;
            if cdp.click_point(remeasured.x, remeasured.y).await.is_ok() {
                submitted = true;
                used_coord_click = true;
            }
        }
    }
    if !submitted {
        // 兜底 JS 点击前先探测提交按钮是否存在，存在才写 WAL 再点击
        let fallback_measure = if initial_measure.found {
            initial_measure
        } else {
            scroll_and_measure_submit_btn(cdp).await
        };
        if fallback_measure.found {
            if !pre_submit_wal_written {
                on_candidate_before_submit(new_password);
                pre_submit_wal_written = true;
            }
            let click_script = build_click_submit_btn_js();
            let clicked = cdp
                .eval_string(&click_script, false)
                .await
                .unwrap_or_default();
            if clicked == "clicked" {
                submitted = true;
            }
        }
    }
    let _ = pre_submit_wal_written;
    if !submitted {
        return Ok(SecurityRotateStepOutcome::Failed {
            reason_code: "submit_button_not_found".to_string(),
            message: "未在改密页面找到可点击的「更改密码」提交按钮".to_string(),
        });
    }

    // 阶段 5：提交后 15 秒多信号确认（含多设备二次确认弹窗处理；绝不早写、绝不误写）
    on_step("confirm_password_change", "已提交新密码，正在等待 Google 确认生效...");
    let mut confirm_started = Instant::now();
    let mut last_url = url_before_click.clone();
    let mut saw_post_submit_reaction = false;
    let mut js_fallback_reclicked = false;
    let mut confirm_dialog_clicks: usize = 0;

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
            // 仅在仍停留在改密页时采信密码被拒绝行内报错（避免误把 accounts 页旧密码错误当密码被拒）
            if is_myaccount_password_change_url(&snap.url)
                && !snap.inline_error.is_empty()
                && is_password_rejection_error(&snap.inline_error)
            {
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

            // 优先判断：提交后若已跳转 accounts.google.com，绝不可走成功判定，也绝不可用旧密码盲目 Reauth 丢失候选新密码
            if scan.is_accounts_host || is_accounts_host_url(&scan.url) {
                let detail_hint = if is_reauth_signin_required_url(&scan.url) {
                    "提交更改密码后页面跳转到 Google 登录/重认证页"
                } else {
                    "提交更改密码后页面跳转到 Google 身份验证域"
                };
                return Ok(SecurityRotateStepOutcome::Ambiguous {
                    candidate_value: new_password.to_string(),
                    reason: format!(
                        "{}（{}），密码可能已变更并使旧会话失效，或触发了额外身份验证；为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志",
                        detail_hint, scan.url
                    ),
                });
            }

            // 处理多设备「其他设备将退出登录 / Change password」二次确认模态弹窗
            if scan.confirm_dialog_open {
                saw_post_submit_reaction = true;
                if confirm_dialog_clicks < MAX_CONFIRM_DIALOG_CLICKS {
                    confirm_dialog_clicks += 1;
                    on_step(
                        "confirm_password_dialog",
                        "检测到 Google 更改密码二次确认弹窗（退出其他设备），正在自动确认...",
                    );
                    let mut dialog_clicked = false;
                    let m1 = scroll_and_measure_confirm_dialog_btn(cdp).await;
                    if m1.found {
                        sleep(Duration::from_millis(120)).await;
                        let m2 = scroll_and_measure_confirm_dialog_btn(cdp).await;
                        if m2.found
                            && m2.in_viewport
                            && cdp.click_point(m2.x, m2.y).await.is_ok()
                        {
                            dialog_clicked = true;
                        }
                    }
                    if !dialog_clicked {
                        let click_dlg_script = build_click_confirm_dialog_btn_js();
                        let res = cdp
                            .eval_string(&click_dlg_script, false)
                            .await
                            .unwrap_or_default();
                        if res == "clicked" {
                            dialog_clicked = true;
                        }
                    }
                    if !dialog_clicked {
                        if let Some(btn) = &scan.confirm_dialog_btn {
                            let _ = cdp.click_point(btn.x, btn.y).await;
                        }
                    }
                    // 二次确认点击后重新起算 15s 确认超时窗口
                    confirm_started = Instant::now();
                    sleep(Duration::from_millis(700)).await;
                    continue;
                }
            }

            // 明确错误（仅在改密页或非成功态下的真实密码拒绝报错）
            if !scan.inline_error.is_empty() && is_password_rejection_error(&scan.inline_error) {
                return Ok(SecurityRotateStepOutcome::TerminalFailed {
                    reason_code: "password_rejected".to_string(),
                    message: format!("Google 拒绝了新密码：{}", scan.inline_error),
                    is_risk_signal: false,
                });
            }

            // 明确成功信号（严格限定 myaccount.google.com，排除历史旧错与误跳转）
            if is_confirmed_password_change_scan(&scan, &url_before_click, started_on_password_page)
            {
                return Ok(SecurityRotateStepOutcome::Confirmed {
                    value: new_password.to_string(),
                    detail: "Google 已确认密码修改生效".to_string(),
                });
            }

            // 记录页面是否对提交点击产生了任何反应
            if scan.page_busy
                || scan.confirm_dialog_open
                || (!scan.url.is_empty() && scan.url != url_before_click)
                || !scan.inline_error.is_empty()
                || scan.password_inputs.len() < 2
            {
                saw_post_submit_reaction = true;
            }

            // 坐标点击后 1.2s 页面无任何反应（无弹窗、无 page_busy、无 URL 变化、无报错、密码框仍在），自动补发一次 JS 兜底点击（最多 1 次）
            if used_coord_click
                && !js_fallback_reclicked
                && !saw_post_submit_reaction
                && confirm_started.elapsed() >= Duration::from_millis(1200)
                && !scan.page_busy
                && !scan.confirm_dialog_open
                && scan.url == url_before_click
                && scan.inline_error.is_empty()
                && scan.password_inputs.len() >= 2
            {
                js_fallback_reclicked = true;
                let click_script = build_click_submit_btn_js();
                let _ = cdp.eval_string(&click_script, false).await;
            }
        }

        sleep(SUBMIT_POLL_INTERVAL).await;
    }

    // 阶段 6：15 秒结束后的轻量自校验（必须先查风控死胡同与 accounts 跳转，再严格核验成功态）
    if let Ok(snap) = scan_page_snapshot(cdp).await {
        if !snap.url.is_empty() {
            last_url = snap.url.clone();
        }
        if let Some(terminal) = check_snapshot_terminal_deadend(&snap) {
            return Ok(terminal);
        }
        if is_myaccount_password_change_url(&snap.url)
            && !snap.inline_error.is_empty()
            && is_password_rejection_error(&snap.inline_error)
        {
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
        if final_scan.is_accounts_host || is_accounts_host_url(&final_scan.url) {
            return Ok(SecurityRotateStepOutcome::Ambiguous {
                candidate_value: new_password.to_string(),
                reason: format!(
                    "提交更改密码后停留在 Google 认证页（{}），无法确认是否生效，为防账号失联暂未覆盖旧密码，候选新密码已备份至恢复日志",
                    final_scan.url
                ),
            });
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
        if is_confirmed_password_change_scan(
            &final_scan,
            &url_before_click,
            started_on_password_page,
        ) {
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
