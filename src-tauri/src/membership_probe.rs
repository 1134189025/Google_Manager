//! Google 家庭组与 Google One 会员计划同窗后台标签页探测
//!
//! 设计要点：
//! - 复用已打开账号独立浏览器的 CDP 会话，通过 `Target.createTarget(..., background: true)` 打开后台临时标签页，
//!   零额外窗口闪烁、不启动第二个浏览器进程
//! - 通过 `TabGuard` 在成功、报错或超时路径均显式调用 `Target.closeTarget` 清理临时标签页
//! - 完整采集 `myaccount.google.com/family/details`（Layer 1 `AF_initDataCallback` 树解析 + Layer 1.5 待确认邀请 + Layer 2 solo 判定）
//! - 在同一后台标签页读取 Google One 主页的当前方案与管理页的订阅信息，复用纯协议入口的解析规则

pub(crate) mod google_one;

use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::sleep;

use crate::browser_probe::{
    canonicalize_google_email, is_google_passive_auth_url, is_interactive_google_login_url,
};
use crate::cdp::{wait_for_target_ws, CdpClient};

const TARGET_WS_TIMEOUT: Duration = Duration::from_secs(8);
const FAMILY_READY_WAIT: Duration = Duration::from_secs(12);
const FAMILY_EVAL_TIMEOUT: Duration = Duration::from_secs(24);
const GOOGLE_ONE_NAV_SETTLE_WAIT: Duration = Duration::from_millis(500);
const GOOGLE_ONE_READY_WAIT: Duration = Duration::from_secs(10);
const GOOGLE_ONE_EVAL_TIMEOUT: Duration = Duration::from_secs(12);
const TAB_READY_POLL_INTERVAL: Duration = Duration::from_millis(350);
const TAB_READY_STABLE_WAIT: Duration = Duration::from_millis(700);
const RETRY_WAIT_BEFORE_RECHECK: Duration = Duration::from_millis(600);
const RETRY_READY_WAIT: Duration = Duration::from_secs(5);
const FAMILY_EXPECTED_HOSTS: &[&str] = &["myaccount.google.com", "families.google.com"];
const GOOGLE_ONE_EXPECTED_HOSTS: &[&str] = &["one.google.com"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FamilyMemberInfo {
    pub display_name: String,
    pub email: String,
    pub role: String, // "manager" | "parent" | "member" | "invited"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembershipProbeResult {
    pub family_status: String, // "in_family" | "solo" | "pending_invitation" | "not_logged_in" | "error"
    pub family_role: Option<String>, // 当前账号自己在家庭组中的角色："manager" | "parent" | "member" | "solo" | "pending_invitation"
    pub family_member_count: Option<i64>,
    pub manager_email: Option<String>,
    pub members: Vec<FamilyMemberInfo>,
    pub membership_plan: Option<String>, // 映射到本应用四档："ultra" | "ultra_lite" | "pro" | "inactive"
    pub membership_expires_on: Option<String>, // 按页面日历日保留 YYYY-MM-DD
    pub membership_renews_on: Option<String>,
    pub membership_channel: Option<String>,
    pub membership_auto_renew: Option<bool>,
    #[serde(skip)]
    pub(crate) conflicts: google_one::Conflicts,
    pub plan_source: Option<String>, // "family_details" | "google_one" | "google_one_card"
    pub checked_at: String,
    pub error: Option<String>,
}

impl MembershipProbeResult {
    pub(crate) fn family_error(checked_at: &str, message: &str) -> Self {
        Self {
            family_status: "error".to_owned(),
            family_role: None,
            family_member_count: None,
            manager_email: None,
            members: Vec::new(),
            membership_plan: None,
            membership_expires_on: None,
            membership_renews_on: None,
            membership_channel: None,
            membership_auto_renew: None,
            conflicts: Default::default(),
            plan_source: None,
            checked_at: checked_at.to_owned(),
            error: Some(message.to_owned()),
        }
    }
}

/// 临时后台标签页清理守卫：
/// - 正常路径显式调用 `close().await` 发送 `Target.closeTarget`
/// - 若外层 future 被取消（timeout/select/abort）或发生 panic，`Drop` 通过 Tokio runtime 经 CDP HTTP `/json/close/{id}` 兜底关闭后台 tab，防止泄漏
struct TabGuard<'a> {
    main_cdp: &'a CdpClient,
    cdp_port: u16,
    target_id: String,
    closed: bool,
}

impl<'a> TabGuard<'a> {
    fn new(main_cdp: &'a CdpClient, cdp_port: u16, target_id: String) -> Self {
        Self {
            main_cdp,
            cdp_port,
            target_id,
            closed: false,
        }
    }

    async fn close(mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let _ = self
            .main_cdp
            .send_with_timeout(
                "Target.closeTarget",
                json!({ "targetId": self.target_id }),
                Duration::from_secs(4),
            )
            .await;
    }
}

impl<'a> Drop for TabGuard<'a> {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        let port = self.cdp_port;
        let target_id = self.target_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let close_url = format!("http://127.0.0.1:{}/json/close/{}", port, target_id);
                if let Ok(client) = reqwest::Client::builder()
                    .timeout(Duration::from_secs(3))
                    .no_proxy()
                    .build()
                {
                    let _ = client.get(&close_url).send().await;
                }
            });
        }
    }
}

/// 在已打开的账号独立浏览器 CDP 上通过后台标签页探测家庭组与 Google One 会员计划
pub async fn probe_membership_on_open_cdp(
    main_cdp: &CdpClient,
    cdp_port: u16,
    target_email: &str,
) -> Result<MembershipProbeResult, String> {
    let checked_at = Utc::now().to_rfc3339();
    let trimmed_email = target_email.trim();
    if trimmed_email.is_empty() {
        return Err("目标账号邮箱不能为空".to_string());
    }

    let family_url = build_authuser_url(
        "https://myaccount.google.com/family/details",
        trimmed_email,
    )?;

    let create_res = main_cdp
        .send_with_timeout(
            "Target.createTarget",
            json!({
                "url": family_url,
                "background": true
            }),
            Duration::from_secs(6),
        )
        .await
        .map_err(|e| format!("创建家庭组探测后台标签页失败: {}", e))?;

    let target_id = create_res
        .get("targetId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Target.createTarget 未返回有效的 targetId".to_string())?
        .to_string();

    let tab_guard = TabGuard::new(main_cdp, cdp_port, target_id.clone());

    // 统一在受保护作用域内执行探测，确保无论任何 Ok/Err 早返回路径都 100% 必经 tab_guard.close().await
    let outcome = async {
        run_probe_in_tab(cdp_port, &target_id, trimmed_email, &checked_at).await
    }
    .await;

    tab_guard.close().await;

    outcome
}

async fn run_probe_in_tab(
    cdp_port: u16,
    target_id: &str,
    target_email: &str,
    checked_at: &str,
) -> Result<MembershipProbeResult, String> {
    let ws_url = wait_for_target_ws(cdp_port, target_id, TARGET_WS_TIMEOUT).await?;
    let tab_cdp = CdpClient::connect(&ws_url).await?;
    let _ = tab_cdp.send("Page.enable", json!({})).await;
    let _ = tab_cdp.send("Runtime.enable", json!({})).await;

    // 家庭页内容缺失时仍可读取本人的 Google One；未登录或账号不符时则停止。
    let family_js = build_family_group_probe_js(target_email)?;
    let family_page = async {
        wait_for_tab_page_ready(&tab_cdp, FAMILY_EXPECTED_HOSTS, FAMILY_READY_WAIT).await?;
        eval_probe_js_with_retry(
            &tab_cdp,
            FAMILY_EXPECTED_HOSTS,
            &family_js,
            FAMILY_EVAL_TIMEOUT,
            4,
        )
        .await
    }
    .await;
    let mut result = match family_page {
        Ok(payload) => {
            let url = payload
                .get("url")
                .and_then(|v| v.as_str())
                .and_then(|s| url::Url::parse(s).ok());
            if url.is_some_and(|u| google_one::account_mismatch(&u, target_email)) {
                return Err("家庭组页面账号与目标账号不一致".to_owned());
            }
            parse_family_probe_payload(&payload, target_email, checked_at)
        }
        Err(_) if !tab_cdp.is_closed() => {
            MembershipProbeResult::family_error(checked_at, "家庭组页面读取失败")
        }
        Err(_) => return Err("家庭组检测标签页已关闭".to_owned()),
    };

    // 若未登录，无需继续探测 Google One
    if result.family_status == "not_logged_in" {
        return Ok(result);
    }

    // 即使已找到家庭共享等级，也需要本人的到期日和渠道。两次导航均复用当前临时标签页。
    let mut management = google_one::SETTINGS.to_owned();
    for (home, scene) in [(true, "Google One 主页"), (false, "Google One 管理页")] {
        let base = if home { google_one::HOME } else { &management };
        let one_url = build_authuser_url(base, target_email)?;
        let page = match read_google_one_page(&tab_cdp, &one_url).await {
            Ok(page) => page,
            Err(_) => {
                google_one::warn(&mut result, &format!("{scene}加载失败"));
                if tab_cdp.is_closed() {
                    break;
                }
                continue;
            }
        };
        let href = page.get("url").and_then(|v| v.as_str()).unwrap_or_default();
        if is_google_interactive_signin(href) {
            google_one::warn(&mut result, "Google One 页面未登录，请重新登录");
            break;
        }
        let Some(url) = url::Url::parse(href)
            .ok()
            .filter(google_one::is_member_page)
        else {
            google_one::warn(&mut result, &format!("{scene}未进入会员页面"));
            continue;
        };
        if google_one::account_mismatch(&url, target_email) {
            return Err("Google One 页面账号与目标账号不一致".to_string());
        }
        if home {
            if let Some(link) = page
                .get("links")
                .and_then(|v| v.as_array())
                .and_then(|links| {
                    links
                        .iter()
                        .find_map(|v| google_one::management_link(&url, v.as_str()?))
                })
            {
                management = link;
            }
        }
        let text = page
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        google_one::parse(text).apply(&mut result);
    }

    Ok(result)
}

async fn read_google_one_page(tab: &CdpClient, url: &str) -> Result<serde_json::Value, String> {
    let nav = tab
        .send_with_timeout(
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(8),
        )
        .await?;
    if nav
        .get("errorText")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
    {
        return Err("导航失败".to_owned());
    }
    sleep(GOOGLE_ONE_NAV_SETTLE_WAIT).await;
    let href =
        wait_for_tab_page_ready(tab, GOOGLE_ONE_EXPECTED_HOSTS, GOOGLE_ONE_READY_WAIT).await?;
    if is_google_interactive_signin(&href) {
        return Ok(json!({ "url": href }));
    }
    eval_probe_js_with_retry(
        tab,
        GOOGLE_ONE_EXPECTED_HOSTS,
        GOOGLE_ONE_PAGE_JS,
        GOOGLE_ONE_EVAL_TIMEOUT,
        3,
    )
    .await
}

fn is_transient_eval_context_err(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    if lower.contains("execution context")
        || lower.contains("cannot find context with specified id")
        || lower.contains("inspected target navigated or closed")
        || lower.contains("target closed")
    {
        return true;
    }
    lower.contains("-32000") && (lower.contains("context") || lower.contains("navigat"))
}

fn is_google_passive_auth_hop(raw_url: &str) -> bool {
    is_google_passive_auth_url(raw_url)
}

fn is_google_interactive_signin(raw_url: &str) -> bool {
    is_interactive_google_login_url(raw_url)
}

fn url_matches_expected_hosts(raw_url: &str, expected_hosts: &[&str]) -> bool {
    if expected_hosts.is_empty() {
        return true;
    }
    let Ok(u) = url::Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = u.host_str() else {
        return false;
    };
    let host_lower = host.to_ascii_lowercase();
    expected_hosts
        .iter()
        .any(|expected| host_lower == expected.to_ascii_lowercase())
}

async fn wait_for_tab_page_ready(
    tab_cdp: &CdpClient,
    expected_hosts: &[&str],
    max_wait: Duration,
) -> Result<String, String> {
    const READY_PROBE_JS: &str = "({ url: String(location.href || ''), ready: String(document.readyState || ''), len: (document.body && document.body.innerText) ? document.body.innerText.trim().length : 0 })";

    let started = Instant::now();
    let deadline = started + max_wait;
    let mut last_url = String::new();
    let mut last_err: Option<String> = None;

    while Instant::now() < deadline {
        match tab_cdp.eval_json(READY_PROBE_JS).await {
            Ok(v) => {
                let url = v
                    .get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let ready = v
                    .get("ready")
                    .and_then(|x| x.as_str())
                    .unwrap_or_default()
                    .trim();
                let len = v.get("len").and_then(|x| x.as_u64()).unwrap_or(0);

                if !url.is_empty() {
                    last_url = url.clone();
                }

                let lower_url = url.to_ascii_lowercase();
                if lower_url.is_empty() || lower_url == "about:blank" {
                    sleep(TAB_READY_POLL_INTERVAL).await;
                    continue;
                }

                if lower_url.starts_with("chrome-error://")
                    || lower_url.starts_with("edge-error://")
                {
                    return Err("页面加载失败（网络或代理异常：chrome-error）".to_string());
                }

                if is_google_passive_auth_hop(&url) {
                    sleep(TAB_READY_POLL_INTERVAL).await;
                    continue;
                }

                if is_google_interactive_signin(&url) && ready == "complete" {
                    return Ok(url);
                }

                if !url_matches_expected_hosts(&url, expected_hosts) {
                    sleep(TAB_READY_POLL_INTERVAL).await;
                    continue;
                }

                let elapsed = started.elapsed();
                let ready_enough = (ready == "complete"
                    || (ready == "interactive" && elapsed >= Duration::from_secs(2)))
                    && len > 80;
                let fallback_complete =
                    ready == "complete" && elapsed >= Duration::from_secs(3);

                if ready_enough || fallback_complete {
                    sleep(TAB_READY_STABLE_WAIT).await;
                    return Ok(url);
                }
            }
            Err(e) => {
                if tab_cdp.is_closed() {
                    return Err(e);
                }
                last_err = Some(e);
            }
        }
        sleep(TAB_READY_POLL_INTERVAL).await;
    }

    let last_lower = last_url.to_ascii_lowercase();
    if last_lower.is_empty() || last_lower == "about:blank" {
        if let Some(err) = last_err {
            return Err(format!("页面等待超时且未加载到目标页: {}", err));
        }
        return Err("页面等待超时（停留在空白页）".to_string());
    }
    if !expected_hosts.is_empty()
        && !url_matches_expected_hosts(&last_url, expected_hosts)
        && !is_google_interactive_signin(&last_url)
    {
        if let Some(err) = last_err {
            return Err(format!(
                "页面等待超时且未进入目标域（当前: {}，最后错误: {}）",
                last_url, err
            ));
        }
        return Err(format!(
            "页面等待超时且未进入目标域（当前: {}）",
            last_url
        ));
    }

    Ok(last_url)
}

async fn eval_probe_js_with_retry(
    tab_cdp: &CdpClient,
    expected_hosts: &[&str],
    js: &str,
    per_attempt_timeout: Duration,
    max_attempts: usize,
) -> Result<serde_json::Value, String> {
    let attempts = max_attempts.max(1);
    let mut last_err = String::new();

    for attempt in 0..attempts {
        match tab_cdp.eval_json_async_timeout(js, per_attempt_timeout).await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if attempt + 1 < attempts
                    && !tab_cdp.is_closed()
                    && is_transient_eval_context_err(&err)
                {
                    sleep(RETRY_WAIT_BEFORE_RECHECK).await;
                    if let Err(wait_err) =
                        wait_for_tab_page_ready(tab_cdp, expected_hosts, RETRY_READY_WAIT).await
                    {
                        if tab_cdp.is_closed() || wait_err.contains("chrome-error") {
                            return Err(wait_err);
                        }
                    }
                    last_err = err;
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(last_err)
}

fn build_authuser_url(base: &str, email: &str) -> Result<String, String> {
    let mut parsed = url::Url::parse(base).map_err(|e| format!("构造探测 URL 失败: {}", e))?;
    parsed
        .query_pairs_mut()
        .append_pair("hl", "en")
        .append_pair("authuser", email);
    Ok(parsed.to_string())
}

fn build_family_group_probe_js(target_email: &str) -> Result<String, String> {
    let email_json =
        serde_json::to_string(target_email).map_err(|e| format!("序列化目标邮箱失败: {}", e))?;
    Ok(FAMILY_GROUP_PROBE_JS.replace("__TARGET_EMAIL_JSON__", &email_json))
}

/// 家庭组采集脚本：
/// - 等待文档渲染完成（外层已就绪，内部保留最多 8×400ms + 500ms 作为第二道保险）
/// - 登录重定向检查
/// - Layer 1: 扫描 `a[href*="family/member/"], a[href*="family/pendingmember/"]`，同源 fetch 解析 `AF_initDataCallback(` JSON 树
/// - Layer 1.5: 无成员时查 `/family/pendinginvitations?hl=en`（保留 `/u/<n>/` 与 `authuser`）判定 `pending_invitation`
/// - Layer 2: 检测 `/family/create` 或 `create a family group` -> `solo`
/// - 检测家庭组共享 AI 套餐（ultra_lite / ultra / pro）
const FAMILY_GROUP_PROBE_JS: &str = r##"(async () => {
  const TARGET_EMAIL = __TARGET_EMAIL_JSON__;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const EMAIL_RE = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/;

  function isAccountsGoogleHost(host) {
    const h = String(host || '').toLowerCase();
    if (h === 'accounts.google.com') return true;
    if (!h.startsWith('accounts.google.')) return false;
    const suffix = h.slice('accounts.google.'.length);
    return /^[a-z]{2}$/.test(suffix) || /^(?:co|com)\.[a-z]{2}$/.test(suffix);
  }

  function isPassiveAuthHop(href) {
    try {
      const u = new URL(String(href || ''));
      if (u.protocol !== 'https:' || u.port) return false;
      const host = u.hostname.toLowerCase();
      if (!isAccountsGoogleHost(host) && host !== 'accounts.youtube.com') return false;
      const p = u.pathname.toLowerCase();
      if (p.includes('checkcookie') || p.includes('setsid') || p.includes('rotatecookies')
          || p.includes('setosid') || p.includes('postmessagerelay')) {
        return true;
      }
      if (p.includes('servicelogin')) {
        for (const [k, v] of u.searchParams.entries()) {
          if (k.toLowerCase() === 'passive') {
            const vt = String(v || '').trim();
            if (vt.toLowerCase() === 'true' || (/^\d+$/.test(vt) && /[1-9]/.test(vt))) return true;
          }
        }
      }
      return false;
    } catch (_) {
      return false;
    }
  }

  function isInteractiveSignIn(href) {
    if (isPassiveAuthHop(href)) return false;
    try {
      const u = new URL(String(href || ''));
      if (u.protocol !== 'https:' || u.port) return false;
      if (!isAccountsGoogleHost(u.hostname)) return false;
      const p = u.pathname.toLowerCase();
      return p.includes('/v3/signin') || p.includes('/servicelogin')
        || p.includes('/interactive/') || p.includes('/signin')
        || p.includes('/accountchooser') || p.includes('/interactivelogin');
    } catch (_) {
      return false;
    }
  }

  // 等待文档渲染与被动 Cookie 同步跳完成（最多 8 * 400ms，作为第二道保险）
  for (let i = 0; i < 8; i++) {
    const href = String(window.location.href || '');
    if (isPassiveAuthHop(href)) {
      await sleep(400);
      continue;
    }
    if (isInteractiveSignIn(href)) {
      return { family_status: 'not_logged_in', url: href, members: [], plan_hint: null, error: null };
    }
    const textLen = (document.body && document.body.innerText) ? document.body.innerText.trim().length : 0;
    const hasLinks = !!document.querySelector('a[href*="family/member/"], a[href*="family/pendingmember/"], a[href*="family/create"]');
    if (document.readyState === 'complete' && (hasLinks || textLen > 80)) {
      break;
    }
    await sleep(400);
  }
  await sleep(500);

  const finalHref = String(window.location.href || '');
  const finalLowerHref = finalHref.toLowerCase();
  if (isInteractiveSignIn(finalHref)) {
    return { family_status: 'not_logged_in', url: finalHref, members: [], plan_hint: null, error: null };
  }

  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = bodyText.toLowerCase();

  // 仅在排除升级/推销广告文案的局部块内提取家庭共享套餐，避免整页底部的 Google One 升级广告条误判
  // 注意：使用精准促销短语，避免泛词「订阅 / 訂閱 / 升级 / 升級」误杀「已共享的订阅」「Google One 订阅」等正常卡片
  const FAMILY_PROMO_MARKERS = [
    'upgrade to', 'upgrade now', 'try google ai', 'try for free', 'try it free', 'get offer',
    'get more storage', 'start trial', 'free trial', 'get started', 'explore plans',
    'learn more', 'subscribe now', 'subscribe to', 'buy now', 'choose plan',
    '立即升级', '升级到', '升级至', '免费试用', '查看方案', '了解更多', '立即订阅',
    '订阅即可', '立即购买', '選擇方案', '立即升級', '升級到', '升級至', '免費試用',
    '立即訂閱', '訂閱即可', '立即購買'
  ];
  const FAMILY_SHARED_CONTEXT_MARKERS = [
    'shared with family', 'sharing with family', 'shared with your family',
    'share with your family', 'family plan', 'family storage', 'family benefits',
    'your family', 'google one', '已共享', '共享', '與家人共享', '与家人共享',
    '家庭方案', '家庭群组', '家庭群組', '家庭共享'
  ];
  const FAMILY_PROMO_CONTAINER_TAGS = new Set([
    'SECTION', 'ARTICLE', 'ASIDE', 'FOOTER', 'LI', 'DIV'
  ]);
  const FAMILY_PROMO_CONTAINER_ROLES = new Set([
    'region', 'banner', 'listitem'
  ]);

  function isFamilyPromoContainer(node) {
    if (!node || !node.tagName) return false;
    if (FAMILY_PROMO_CONTAINER_TAGS.has(node.tagName)) return true;
    const role = String(node.getAttribute && node.getAttribute('role') || '').toLowerCase();
    return FAMILY_PROMO_CONTAINER_ROLES.has(role);
  }

  function isInsideFamilyPromoContainer(el) {
    let cur = el;
    for (let depth = 0; cur && depth <= 5; depth++) {
      if (cur === document.body || cur === document.documentElement || cur.tagName === 'MAIN') {
        break;
      }
      if (isFamilyPromoContainer(cur)) {
        const text = (cur.innerText || '').trim();
        if (text.length > 0 && text.length <= 600) {
          const lower = text.toLowerCase();
          if (FAMILY_PROMO_MARKERS.some((m) => lower.includes(m))) {
            return true;
          }
          const promoLinks = cur.querySelectorAll('a[href*="one.google.com"], button');
          for (const link of promoLinks) {
            const lhref = String(link.getAttribute && link.getAttribute('href') || '').toLowerCase();
            const ltext = (link.innerText || link.textContent || '').trim().toLowerCase();
            if ((lhref.includes('one.google.com') || link.tagName === 'BUTTON')
                && FAMILY_PROMO_MARKERS.some((m) => ltext.includes(m))) {
              return true;
            }
          }
        }
      }
      cur = cur.parentElement;
    }
    return false;
  }

  function detectFamilyPlan(lower) {
    if (lower.includes('google ai ultra lite') || lower.includes('google ai ultra-lite') || lower.includes('ai ultra lite')) {
      return 'ultra_lite';
    }
    const withoutUltraLite = lower
      .replace(/google ai ultra[\s-]*lite/g, '')
      .replace(/ai ultra[\s-]*lite/g, '');
    if (withoutUltraLite.includes('google ai ultra') || withoutUltraLite.includes('ai 超级版') || withoutUltraLite.includes('ai 超級版')) {
      return 'ultra';
    }
    if (lower.includes('google ai pro') || lower.includes('google one ai premium')
        || lower.includes('google one ai 進階版') || lower.includes('google ai 專業版')
        || lower.includes('ai 进阶版') || lower.includes('ai 進階版')) {
      return 'pro';
    }
    return null;
  }

  function extractFamilyPlanHint() {
    const blocks = Array.from(document.querySelectorAll('section, article, [role="region"], [role="listitem"], li, p, h1, h2, h3, div'));
    const candidates = [];
    for (const el of blocks) {
      if (el.tagName === 'DIV' && el.querySelector('section, article')) continue;
      const raw = (el.innerText || '').trim();
      if (raw.length < 10 || raw.length > 420) continue;
      const lower = raw.toLowerCase();
      if (FAMILY_PROMO_MARKERS.some((m) => lower.includes(m))) continue;
      if (isInsideFamilyPromoContainer(el)) continue;
      const plan = detectFamilyPlan(lower);
      if (!plan) continue;
      const hasSharedContext = FAMILY_SHARED_CONTEXT_MARKERS.some((m) => lower.includes(m));
      // 若自身不含已共享/家庭语境，向上检查紧凑父容器是否处于共享服务/家庭方案语境
      let parentSharedContext = false;
      if (!hasSharedContext) {
        let p = el.parentElement;
        for (let d = 0; p && d < 3; d++) {
          if (p === document.body || p === document.documentElement || p.tagName === 'MAIN') break;
          const pt = (p.innerText || '').trim();
          if (pt.length > 0 && pt.length <= 420) {
            const pl = pt.toLowerCase();
            if (FAMILY_PROMO_MARKERS.some((m) => pl.includes(m))) break;
            if (FAMILY_SHARED_CONTEXT_MARKERS.some((m) => pl.includes(m))) {
              parentSharedContext = true;
              break;
            }
          }
          p = p.parentElement;
        }
      }
      if (!hasSharedContext && !parentSharedContext) continue;
      candidates.push({ plan, score: hasSharedContext ? 2 : 1, len: raw.length });
    }
    if (candidates.length === 0) return null;
    candidates.sort((a, b) => (b.score - a.score) || (a.len - b.len));
    return candidates[0].plan;
  }

  function normalizeRole(rawRole, isPending) {
    if (isPending) return 'invited';
    if (typeof rawRole === 'number') {
      if (rawRole === 1) return 'manager';
      if (rawRole === 2) return 'parent';
      if (rawRole === 3 || rawRole === 4) return 'member';
      if (rawRole === 5) return 'invited';
    }
    const s = String(rawRole || '').toLowerCase();
    if (s.includes('manager') || s.includes('管理员') || s.includes('管理員') || s.includes('head of household')) return 'manager';
    if (s.includes('parent') || s.includes('家长') || s.includes('家長')) return 'parent';
    if (s.includes('invit') || s.includes('pending') || s.includes('受邀') || s.includes('待处理') || s.includes('待處理')) return 'invited';
    return 'member';
  }

  function extractCallbacks(html) {
    const trees = [];
    const marker = 'AF_initDataCallback(';
    let idx = 0;
    while ((idx = html.indexOf(marker, idx)) !== -1) {
      const start = idx + marker.length;
      const dataIdx = html.indexOf('data:', start);
      if (dataIdx === -1 || dataIdx - start > 300) {
        idx = start;
        continue;
      }
      let p = dataIdx + 5;
      while (p < html.length && /\s/.test(html[p])) p++;
      const openCh = html[p];
      if (openCh !== '[' && openCh !== '{') {
        idx = p;
        continue;
      }
      const closeCh = openCh === '[' ? ']' : '}';
      let depth = 0;
      let inStr = false;
      let esc = false;
      let end = -1;
      for (let j = p; j < html.length && j - p < 500000; j++) {
        const ch = html[j];
        if (inStr) {
          if (esc) { esc = false; }
          else if (ch === '\\') { esc = true; }
          else if (ch === '"') { inStr = false; }
          continue;
        }
        if (ch === '"') { inStr = true; continue; }
        if (ch === openCh) depth++;
        else if (ch === closeCh) {
          depth--;
          if (depth === 0) { end = j + 1; break; }
        }
      }
      if (end > p) {
        const slice = html.slice(p, end);
        try {
          trees.push(JSON.parse(slice));
        } catch (_) {}
        idx = end;
      } else {
        idx = p + 1;
      }
    }
    return trees;
  }

  function collectMembersFromTree(root) {
    const found = new Map();
    const visited = new Set();

    function inspectArray(arr) {
      if (!Array.isArray(arr) || visited.has(arr)) return;
      visited.add(arr);

      // 查找直接子元素或浅层子元素中含 email 的结构
      const emailsHere = [];
      const stringsHere = [];
      const numsHere = [];

      for (const item of arr) {
        if (typeof item === 'string') {
          const t = item.trim();
          if (EMAIL_RE.test(t) && !t.includes(' ') && !t.startsWith('http')) {
            emailsHere.push(t.toLowerCase());
          } else if (t.length > 0 && t.length <= 120 && !t.startsWith('http') && !t.startsWith('/')) {
            stringsHere.push(t);
          }
        } else if (typeof item === 'number' && Number.isInteger(item)) {
          numsHere.push(item);
        }
      }

      if (emailsHere.length === 1) {
        const email = emailsHere[0];
        // 排除明显非成员的系统邮箱
        if (!email.endsWith('@gtempaccount.com') && !email.includes('noreply')) {
          let displayName = '';
          let roleText = '';
          for (const s of stringsHere) {
            const sl = s.toLowerCase();
            if (sl.includes('family manager') || sl === 'manager' || sl === 'parent'
                || sl === 'member' || sl.includes('invited') || sl.includes('pending')
                || sl.includes('管理员') || sl.includes('管理員')
                || sl.includes('家长') || sl.includes('家長')
                || sl.includes('成员') || sl.includes('成員')
                || sl.includes('受邀') || sl.includes('待处理') || sl.includes('待處理')) {
              if (!roleText) roleText = s;
            } else if (!displayName && s !== email && !/^[0-9a-f_-]{16,}$/i.test(s)) {
              displayName = s;
            }
          }
          let role = 'member';
          if (roleText) {
            role = normalizeRole(roleText, false);
          } else {
            const code = numsHere.find((n) => n >= 1 && n <= 5);
            if (code !== undefined) role = normalizeRole(code, false);
          }
          const existing = found.get(email);
          if (!existing || (existing.role === 'member' && role !== 'member') || (!existing.display_name && displayName)) {
            found.set(email, {
              display_name: displayName || (existing ? existing.display_name : ''),
              email,
              role: existing && existing.role !== 'member' && role === 'member' ? existing.role : role
            });
          }
        }
      }

      for (const item of arr) {
        if (Array.isArray(item)) inspectArray(item);
        else if (item && typeof item === 'object') {
          for (const v of Object.values(item)) {
            if (Array.isArray(v)) inspectArray(v);
          }
        }
      }
    }

    inspectArray(root);
    return Array.from(found.values());
  }

  function mergeMembers(baseList, extraList) {
    const map = new Map();
    const rolePriority = { manager: 4, parent: 3, invited: 2, member: 1 };
    for (const m of [...baseList, ...extraList]) {
      const key = String(m.email || '').trim().toLowerCase();
      if (!key) continue;
      const prev = map.get(key);
      if (!prev) {
        map.set(key, {
          display_name: String(m.display_name || '').trim(),
          email: key,
          role: m.role || 'member'
        });
      } else {
        const pickRole = (rolePriority[m.role] || 0) > (rolePriority[prev.role] || 0) ? m.role : prev.role;
        map.set(key, {
          display_name: prev.display_name || String(m.display_name || '').trim(),
          email: key,
          role: pickRole
        });
      }
    }
    return Array.from(map.values());
  }

  // Layer 1: 扫描 DOM 中的成员链接
  const memberAnchors = Array.from(
    document.querySelectorAll('a[href*="family/member/"], a[href*="family/pendingmember/"]')
  );

  let members = [];

  // 先从当前页面 HTML 的 AF_initDataCallback 树尝试提取
  try {
    const pageTrees = extractCallbacks(document.documentElement.innerHTML || '');
    for (const t of pageTrees) {
      members = mergeMembers(members, collectMembersFromTree(t));
    }
  } catch (_) {}

  // 提取当前页面的多账号路径前缀（如 `/u/1`），防止二次跳转丢失 `/u/<n>/` 串读到 `authuser=0`
  function extractUserPrefix(href) {
    try {
      const p = new URL(String(href || '')).pathname || '';
      const m = p.match(/^\/u\/(\d+)(?:\/|$)/i);
      return m ? `/u/${m[1]}` : '';
    } catch (_) {
      return '';
    }
  }

  function buildScopedFamilyUrl(relativePath) {
    const cleanPath = relativePath.startsWith('/') ? relativePath : `/${relativePath}`;
    const uPrefix = extractUserPrefix(finalHref);
    const fullPath = uPrefix && !cleanPath.toLowerCase().startsWith(`${uPrefix.toLowerCase()}/`)
      ? `${uPrefix}${cleanPath}`
      : cleanPath;
    const u = new URL(fullPath, window.location.origin);
    u.searchParams.set('hl', 'en');
    try {
      const authuser = new URL(finalHref).searchParams.get('authuser');
      if (authuser) {
        u.searchParams.set('authuser', authuser);
      } else if (!uPrefix && TARGET_EMAIL) {
        u.searchParams.set('authuser', TARGET_EMAIL);
      }
    } catch (_) {
      if (!uPrefix && TARGET_EMAIL) u.searchParams.set('authuser', TARGET_EMAIL);
    }
    return u;
  }

  // 同源 fetch 第一个成员详情页（带 ?hl=en，并保留 `/u/<n>/` 或 `authuser`）深度解析 AF_initDataCallback 树
  if (memberAnchors.length > 0) {
    const firstHref = memberAnchors[0].getAttribute('href') || '';
    if (firstHref) {
      try {
        const u = new URL(firstHref, window.location.href);
        const uPrefix = extractUserPrefix(finalHref);
        if (uPrefix && !/^\/u\/\d+(?:\/|$)/i.test(u.pathname)) {
          u.pathname = `${uPrefix}${u.pathname.startsWith('/') ? u.pathname : '/' + u.pathname}`;
        }
        u.searchParams.set('hl', 'en');
        if (!u.searchParams.get('authuser')) {
          const curAuth = (() => { try { return new URL(finalHref).searchParams.get('authuser'); } catch (_) { return null; } })();
          if (curAuth) u.searchParams.set('authuser', curAuth);
          else if (!/^\/u\/\d+(?:\/|$)/i.test(u.pathname) && TARGET_EMAIL) u.searchParams.set('authuser', TARGET_EMAIL);
        }
        const resp = await fetch(u.toString(), { credentials: 'include' });
        if (resp.ok) {
          const html = await resp.text();
          const trees = extractCallbacks(html);
          for (const t of trees) {
            members = mergeMembers(members, collectMembersFromTree(t));
          }
        }
      } catch (_) {}
    }

    // DOM 链接兜底补齐：确保页面上可见成员与角色文本被记录
    const domMembers = [];
    for (const a of memberAnchors) {
      const href = a.getAttribute('href') || '';
      const isPending = href.includes('pendingmember');
      const txt = (a.innerText || a.textContent || '').trim();
      const lines = txt.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
      const emailLine = lines.find((l) => EMAIL_RE.test(l));
      if (emailLine) {
        const match = emailLine.match(EMAIL_RE);
        if (match) {
          const email = match[0].toLowerCase();
          const roleLine = lines.find((l) => /manager|parent|member|invit|pending|管理员|管理員|家长|家長|成员|成員|受邀|待处理|待處理/i.test(l)) || '';
          const nameLine = lines.find((l) => l !== emailLine && l !== roleLine) || '';
          domMembers.push({
            display_name: nameLine,
            email,
            role: normalizeRole(roleLine, isPending)
          });
        }
      }
    }
    members = mergeMembers(members, domMembers);
  }

  if (members.length > 0 || memberAnchors.length > 0) {
    return {
      family_status: 'in_family',
      url: finalHref,
      members,
      dom_member_link_count: memberAnchors.length,
      plan_hint: extractFamilyPlanHint(),
      error: null
    };
  }

  // Layer 1.5: 无成员时查 /family/pendinginvitations?hl=en（保留 /u/<n>/ 与 authuser）判定 pending_invitation
  // 用 DOMParser 解析可见文本与邀请链接，避免原始 HTML 源码中的内联 JS/i18n 字典字符串导致误判
  try {
    const invUrl = buildScopedFamilyUrl('/family/pendinginvitations');
    const invResp = await fetch(invUrl.toString(), { credentials: 'include' });
    if (invResp.ok) {
      const invHtml = await invResp.text();
      let invDoc = null;
      try {
        invDoc = new DOMParser().parseFromString(invHtml, 'text/html');
      } catch (_) {}

      let hasInvLink = false;
      let visibleTextLower = '';
      if (invDoc && invDoc.body) {
        hasInvLink = !!invDoc.querySelector('a[href*="family/invitation/"], [data-href*="family/invitation/"]');
        const clone = invDoc.body.cloneNode(true);
        clone.querySelectorAll('script, style, noscript, template').forEach((n) => n.remove());
        visibleTextLower = String(clone.textContent || '').replace(/\s+/g, ' ').trim().toLowerCase();
      }

      const hasNoPendingPhrase = visibleTextLower.includes('no pending invitations')
        || visibleTextLower.includes('don\'t have any pending invitations')
        || visibleTextLower.includes('do not have any pending invitations')
        || visibleTextLower.includes('没有待处理的邀请')
        || visibleTextLower.includes('没有待处理的家庭组邀请')
        || visibleTextLower.includes('沒有待處理的邀請')
        || visibleTextLower.includes('目前沒有待處理的邀請')
        || visibleTextLower.includes('尚無待處理的邀請');

      const hasPendingText = visibleTextLower.includes('accept invitation')
        || visibleTextLower.includes('join family')
        || visibleTextLower.includes('invited you to join')
        || visibleTextLower.includes('接受邀请')
        || visibleTextLower.includes('接受邀請')
        || visibleTextLower.includes('邀请你加入家庭')
        || visibleTextLower.includes('邀請你加入家庭');

      let hasCallbackInvitation = false;
      if (!hasNoPendingPhrase && !hasInvLink && !hasPendingText) {
        try {
          const invTrees = extractCallbacks(invHtml);
          for (const t of invTrees) {
            const s = JSON.stringify(t);
            if (/family\/invitation\/[A-Za-z0-9_-]{6,}/i.test(s)) {
              hasCallbackInvitation = true;
              break;
            }
          }
        } catch (_) {}
      }

      const hasInvitation = !hasNoPendingPhrase && (hasInvLink || hasPendingText || hasCallbackInvitation);
      if (hasInvitation) {
        return {
          family_status: 'pending_invitation',
          url: finalHref,
          members: [],
          dom_member_link_count: 0,
          plan_hint: null,
          error: null
        };
      }
    }
  } catch (_) {}

  // Layer 2: 检测 /family/create 或明确的创建家庭组动作文案 -> solo（移除过宽的 'your family on google' 防止错误页误判）
  const hasCreateLink = !!document.querySelector('a[href*="family/create"], [data-href*="family/create"]');
  const hasSoloPhrase = finalLowerHref.includes('/family/create')
    || bodyLower.includes('create a family group')
    || bodyLower.includes('get started with a family group')
    || bodyLower.includes('you\'re not in a family group')
    || bodyLower.includes('you are not in a family group')
    || bodyLower.includes('创建家庭群组')
    || bodyLower.includes('开始使用家庭群组')
    || bodyLower.includes('创建家庭组')
    || bodyLower.includes('开始使用家庭组')
    || bodyLower.includes('建立家庭群組')
    || bodyLower.includes('開始使用家庭群組')
    || bodyLower.includes('尚未加入家庭群組')
    || bodyLower.includes('您不在家庭群組中')
    || bodyLower.includes('您不在家庭群组中');

  if (hasCreateLink || hasSoloPhrase) {
    return {
      family_status: 'solo',
      url: finalHref,
      members: [],
      dom_member_link_count: 0,
      plan_hint: null,
      error: null
    };
  }

  return {
    family_status: 'error',
    url: finalHref,
    members: [],
    dom_member_link_count: 0,
    plan_hint: null,
    error: '未能从 Google 家庭组页面识别明确的家庭组状态'
  };
})()"##;

/// 只读取当前页面渲染的文字与站内导航，不触发“续订”“取消”等交互。
const GOOGLE_ONE_PAGE_JS: &str = r##"(async () => {
  // 两页共用侧栏及到期横幅。主页等当前套餐，管理页等渠道或账期详情；
  // 就绪后再等两次采样，避免错过稍后注入的档位后缀、管理链接或付款说明。
  const homeCard = /(?:current plan|active plan|your plan|当前(?:的)?(?:方案|套餐|计划)|目前(?:的)?(?:方案|訂閱|計劃))\s*[:：]?\s*(?:is\s+)?(?:(?:google\s*(?:one\s*)?)?ai\s*(?:ultra|pro|premium|超[级級]版|[进進][阶階]版|[专專][业業]版)|free\b|no-?cost\b|免[费費])/i;
  const billing = /(?:manage your (?:plan|membership|subscription)|purchased|subscribed|billed|通过|透過|在|前往|由)[^\n.。]{0,65}\s*(?:apple\s+app\s+store|app\s+store|google\s+play|苹果应用商店|蘋果應用商店)|(?:next (?:billing|payment|renewal)|下次(?:续费|续订|續訂|付款|扣款))\s*(?:date|日期)?\s*[:：]?\s*(?:[a-z]{3,9}\s+)?\d/i;
  const deadline = Date.now() + 3000;
  let previous = '';
  let stable = 0;
  for (let i = 0; ; i++) {
    const url = String(location.href);
    if (location.origin !== 'https://one.google.com') return { url };
    const path = (location.pathname || url.slice(location.origin.length))
      .split(/[?#]/, 1)[0].replace(/^\/u\/\d+(?=\/|$)/, '').replace(/\/+$/, '');
    const isHome = !path || path === '/home';
    const text = (document.body?.innerText || '').slice(0, 131072);
    const links = Array.from(document.querySelectorAll('a[href], [data-href]'))
      .map(el => el.href || el.getAttribute('data-href') || '')
      .filter(link => /manage|membership/i.test(link))
      .slice(0, 24);
    const ready = isHome ? homeCard.test(text) : billing.test(text);
    const snapshot = ready ? [url, text, ...links].join('\n') : '';
    stable = ready && snapshot === previous ? stable + 1 : 0;
    if (stable >= 2 || i >= 15 || Date.now() >= deadline) return { url, text, links };
    previous = snapshot;
    await new Promise(resolve => setTimeout(resolve, 200));
  }
})()"##;

fn parse_family_probe_payload(
    val: &serde_json::Value,
    target_email: &str,
    checked_at: &str,
) -> MembershipProbeResult {
    let family_status = val
        .get("family_status")
        .and_then(|v| v.as_str())
        .unwrap_or("error")
        .to_string();

    let members: Vec<FamilyMemberInfo> = val
        .get("members")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let email = item.get("email")?.as_str()?.trim().to_string();
                    if email.is_empty() {
                        return None;
                    }
                    let display_name = item
                        .get("display_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let role = normalize_role_str(
                        item.get("role").and_then(|v| v.as_str()).unwrap_or("member"),
                    );
                    Some(FamilyMemberInfo {
                        display_name,
                        email,
                        role,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let dom_member_link_count = val
        .get("dom_member_link_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);

    let manager_email = members
        .iter()
        .find(|m| m.role == "manager")
        .map(|m| m.email.clone());

    let target_canonical = canonicalize_google_email(target_email);

    let family_role = match family_status.as_str() {
        "in_family" => {
            if let Some(self_member) = members
                .iter()
                .find(|m| canonicalize_google_email(&m.email) == target_canonical)
            {
                Some(self_member.role.clone())
            } else if manager_email
                .as_deref()
                .is_some_and(|mgr| canonicalize_google_email(mgr) == target_canonical)
            {
                Some("manager".to_string())
            } else {
                Some("member".to_string())
            }
        }
        "solo" => Some("solo".to_string()),
        "pending_invitation" => Some("pending_invitation".to_string()),
        _ => None,
    };

    let family_member_count = match family_status.as_str() {
        "in_family" => {
            let count = if !members.is_empty() {
                members.len() as i64
            } else if dom_member_link_count > 0 {
                dom_member_link_count
            } else {
                0
            };
            if count > 0 { Some(count) } else { None }
        }
        "solo" => Some(1),
        _ => None,
    };

    let membership_plan = val
        .get("plan_hint")
        .and_then(|v| v.as_str())
        .and_then(normalize_plan_str);

    let plan_source = membership_plan.as_ref().map(|_| "family_details".to_string());

    let error = val
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    MembershipProbeResult {
        family_status,
        family_role,
        family_member_count,
        manager_email,
        members,
        membership_plan,
        membership_expires_on: None,
        membership_renews_on: None,
        membership_channel: None,
        membership_auto_renew: None,
        conflicts: Default::default(),
        plan_source,
        checked_at: checked_at.to_string(),
        error,
    }
}

fn normalize_role_str(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "manager" => "manager".to_string(),
        "parent" => "parent".to_string(),
        "invited" => "invited".to_string(),
        _ => "member".to_string(),
    }
}

fn normalize_plan_str(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ultra" => Some("ultra".to_string()),
        "ultra_lite" => Some("ultra_lite".to_string()),
        "pro" => Some("pro".to_string()),
        "inactive" => Some("inactive".to_string()),
        _ => None,
    }
}
