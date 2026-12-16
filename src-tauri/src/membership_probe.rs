//! Google 家庭组与 Google One 会员计划同窗后台标签页探测
//!
//! 设计要点：
//! - 复用已打开账号独立浏览器的 CDP 会话，通过 `Target.createTarget(..., background: true)` 打开后台临时标签页，
//!   零额外窗口闪烁、不启动第二个浏览器进程
//! - 通过 `TabGuard` 在成功、报错或超时路径均显式调用 `Target.closeTarget` 清理临时标签页
//! - 完整采集 `myaccount.google.com/family/details`（Layer 1 `AF_initDataCallback` 树解析 + Layer 1.5 待确认邀请 + Layer 2 solo 判定）
//! - 当家庭组页未识别到明确付费套餐时，在同一后台标签页补充探测 `one.google.com/settings`，
//!   并严格限定在当前方案上下文区域匹配，避免把页面推销升级广告误判为已订阅

use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::time::sleep;

use crate::browser_probe::canonicalize_google_email;
use crate::cdp::{wait_for_target_ws, CdpClient};

const TARGET_WS_TIMEOUT: Duration = Duration::from_secs(8);
const FAMILY_EVAL_TIMEOUT: Duration = Duration::from_secs(24);
const GOOGLE_ONE_RENDER_WAIT: Duration = Duration::from_secs(6);
const GOOGLE_ONE_EVAL_TIMEOUT: Duration = Duration::from_secs(12);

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
    pub plan_source: Option<String>,     // "family_details" | "google_one"
    pub checked_at: String,
    pub error: Option<String>,
}

/// 临时后台标签页清理守卫：确保任何返回路径都不残留后台 tab
struct TabGuard<'a> {
    main_cdp: &'a CdpClient,
    target_id: String,
    closed: bool,
}

impl<'a> TabGuard<'a> {
    fn new(main_cdp: &'a CdpClient, target_id: String) -> Self {
        Self {
            main_cdp,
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

    let tab_guard = TabGuard::new(main_cdp, target_id.clone());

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

    // 1) 在 /family/details 执行多层家庭组采集脚本
    let family_val = tab_cdp
        .eval_json_async_timeout(FAMILY_GROUP_PROBE_JS, FAMILY_EVAL_TIMEOUT)
        .await
        .map_err(|e| format!("采集 Google 家庭组页面失败: {}", e))?;

    let mut result = parse_family_probe_payload(&family_val, target_email, checked_at);

    // 若未登录，无需继续探测 Google One
    if result.family_status == "not_logged_in" {
        return Ok(result);
    }

    // 2) 若从 /family/details 尚未识别到明确的付费套餐，在同一后台标签页补充探测 Google One 设置页
    if result.membership_plan.is_none() {
        if let Ok(one_url) =
            build_authuser_url("https://one.google.com/settings", target_email)
        {
            if tab_cdp
                .send_with_timeout(
                    "Page.navigate",
                    json!({ "url": one_url }),
                    Duration::from_secs(8),
                )
                .await
                .is_ok()
            {
                sleep(GOOGLE_ONE_RENDER_WAIT).await;
                if let Ok(one_val) = tab_cdp
                    .eval_json_async_timeout(GOOGLE_ONE_PLAN_PROBE_JS, GOOGLE_ONE_EVAL_TIMEOUT)
                    .await
                {
                    if let Some(plan) = parse_google_one_plan(&one_val) {
                        result.membership_plan = Some(plan);
                        result.plan_source = Some("google_one".to_string());
                    }
                }
            }
        }
    }

    Ok(result)
}

fn build_authuser_url(base: &str, email: &str) -> Result<String, String> {
    let mut parsed = url::Url::parse(base).map_err(|e| format!("构造探测 URL 失败: {}", e))?;
    parsed
        .query_pairs_mut()
        .append_pair("hl", "en")
        .append_pair("authuser", email);
    Ok(parsed.to_string())
}

/// 家庭组采集脚本：
/// - 等待文档渲染完成（最多 18×500ms + 900ms 稳定期）
/// - 登录重定向检查
/// - Layer 1: 扫描 `a[href*="family/member/"], a[href*="family/pendingmember/"]`，同源 fetch 解析 `AF_initDataCallback(` JSON 树
/// - Layer 1.5: 无成员时查 `/family/pendinginvitations?hl=en` 判定 `pending_invitation`
/// - Layer 2: 检测 `/family/create` 或 `create a family group` -> `solo`
/// - 检测家庭组共享 AI 套餐（ultra_lite / ultra / pro）
const FAMILY_GROUP_PROBE_JS: &str = r##"(async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const EMAIL_RE = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/;

  // 等待文档渲染完成（最多 18 * 500ms）
  for (let i = 0; i < 18; i++) {
    const href = String(window.location.href || '');
    const lowerHref = href.toLowerCase();
    if (lowerHref.includes('accounts.google.com/v3/signin')
        || lowerHref.includes('accounts.google.com/servicelogin')
        || lowerHref.includes('accounts.google.com/interactive/')) {
      return { family_status: 'not_logged_in', url: href, members: [], plan_hint: null, error: null };
    }
    const textLen = (document.body && document.body.innerText) ? document.body.innerText.trim().length : 0;
    const hasLinks = !!document.querySelector('a[href*="family/member/"], a[href*="family/pendingmember/"], a[href*="family/create"]');
    if (document.readyState === 'complete' && (hasLinks || textLen > 80)) {
      break;
    }
    await sleep(500);
  }
  await sleep(900);

  const finalHref = String(window.location.href || '');
  const finalLowerHref = finalHref.toLowerCase();
  if (finalLowerHref.includes('accounts.google.com/v3/signin')
      || finalLowerHref.includes('accounts.google.com/servicelogin')
      || finalLowerHref.includes('accounts.google.com/signin')) {
    return { family_status: 'not_logged_in', url: finalHref, members: [], plan_hint: null, error: null };
  }

  const bodyText = (document.body && document.body.innerText) ? String(document.body.innerText) : '';
  const bodyLower = bodyText.toLowerCase();

  // 从页面文本识别家庭共享套餐（先判 ultra_lite，再判 ultra，最后判 pro）
  let planHint = null;
  if (bodyLower.includes('google ai ultra lite') || bodyLower.includes('google ai ultra-lite') || bodyLower.includes('ai ultra lite')) {
    planHint = 'ultra_lite';
  } else if (bodyLower.includes('google ai ultra')) {
    planHint = 'ultra';
  } else if (bodyLower.includes('google ai pro') || bodyLower.includes('google one ai premium')) {
    planHint = 'pro';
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
    if (s.includes('manager') || s.includes('管理员') || s.includes('head of household')) return 'manager';
    if (s.includes('parent') || s.includes('家长')) return 'parent';
    if (s.includes('invit') || s.includes('pending') || s.includes('受邀') || s.includes('待处理')) return 'invited';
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
                || sl.includes('管理员') || sl.includes('家长') || sl.includes('成员')) {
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

  // 同源 fetch 第一个成员详情页（带 ?hl=en）深度解析 AF_initDataCallback 树
  if (memberAnchors.length > 0) {
    const firstHref = memberAnchors[0].getAttribute('href') || '';
    if (firstHref) {
      try {
        const u = new URL(firstHref, window.location.origin);
        u.searchParams.set('hl', 'en');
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
          const roleLine = lines.find((l) => /manager|parent|member|invit|pending|管理员|家长|成员|受邀/i.test(l)) || '';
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
      plan_hint: planHint,
      error: null
    };
  }

  // Layer 1.5: 无成员时查 /family/pendinginvitations?hl=en 判定 pending_invitation
  try {
    const invUrl = new URL('/family/pendinginvitations', window.location.origin);
    invUrl.searchParams.set('hl', 'en');
    const authuser = new URL(finalHref).searchParams.get('authuser');
    if (authuser) invUrl.searchParams.set('authuser', authuser);
    const invResp = await fetch(invUrl.toString(), { credentials: 'include' });
    if (invResp.ok) {
      const invHtml = await invResp.text();
      const invLower = invHtml.toLowerCase();
      const hasInvitation = (invLower.includes('accept invitation')
        || invLower.includes('join family')
        || invLower.includes('invited you to join')
        || invLower.includes('family/invitation/')
        || invLower.includes('接受邀请'))
        && !invLower.includes('no pending invitations')
        && !invLower.includes('don\'t have any pending invitations');
      if (hasInvitation) {
        return {
          family_status: 'pending_invitation',
          url: finalHref,
          members: [],
          dom_member_link_count: 0,
          plan_hint: planHint,
          error: null
        };
      }
    }
  } catch (_) {}

  // Layer 2: 检测 /family/create 或 "create a family group" -> solo
  const hasCreateLink = !!document.querySelector('a[href*="family/create"], [data-href*="family/create"]');
  const hasSoloPhrase = finalLowerHref.includes('/family/create')
    || bodyLower.includes('create a family group')
    || bodyLower.includes('get started with a family group')
    || bodyLower.includes('your family on google')
    || bodyLower.includes('创建家庭群组')
    || bodyLower.includes('开始使用家庭群组');

  if (hasCreateLink || hasSoloPhrase) {
    return {
      family_status: 'solo',
      url: finalHref,
      members: [],
      dom_member_link_count: 0,
      plan_hint: planHint,
      error: null
    };
  }

  return {
    family_status: 'error',
    url: finalHref,
    members: [],
    dom_member_link_count: 0,
    plan_hint: planHint,
    error: '未能从 Google 家庭组页面识别明确的家庭组状态'
  };
})()"##;

/// Google One 设置页补充探测脚本：
/// 仅在包含当前方案上下文标记的区域（current plan / your plan / 当前方案 / 已订阅 / manage 等）中匹配，
/// 严格过滤页面底部的升级/推销广告卡片，宁可返回 null 也绝不误判已订阅。
const GOOGLE_ONE_PLAN_PROBE_JS: &str = r##"(async () => {
  const href = String(window.location.href || '');
  const lowerHref = href.toLowerCase();
  if (lowerHref.includes('accounts.google.com/v3/signin')
      || lowerHref.includes('accounts.google.com/servicelogin')
      || lowerHref.includes('accounts.google.com/signin')) {
    return { not_logged_in: true, plan: null };
  }

  function isVisible(el) {
    if (!el) return false;
    const st = window.getComputedStyle(el);
    if (!st || st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity || '1') < 0.05) {
      return false;
    }
    const r = el.getBoundingClientRect();
    return r.width > 10 && r.height > 10;
  }

  const CURRENT_MARKERS = [
    'current plan',
    'your plan',
    'your current plan',
    'active plan',
    '当前方案',
    '当前套餐',
    '您的方案',
    '已订阅'
  ];

  const MANAGE_MARKERS = [
    'manage',
    'member',
    'renews',
    'next billing',
    'cancel membership',
    '管理',
    '活跃',
    '续订',
    '取消会员'
  ];

  const PROMO_MARKERS = [
    'upgrade to',
    'upgrade now',
    'try google ai',
    'get offer',
    'start trial',
    'free trial',
    'get started',
    'explore plans',
    '立即升级',
    '升级到',
    '免费试用',
    '查看方案'
  ];

  function detectPlanInBlock(textLower) {
    if (textLower.includes('google ai ultra lite') || textLower.includes('google ai ultra-lite') || textLower.includes('ai ultra lite')) {
      return 'ultra_lite';
    }
    if (textLower.includes('google ai ultra')) {
      return 'ultra';
    }
    if (textLower.includes('google ai pro') || textLower.includes('ai premium')) {
      return 'pro';
    }
    return null;
  }

  // 逐块扫描卡片/区块容器，只接受明确带“当前方案”上下文且非推销块的命中
  const blocks = Array.from(document.querySelectorAll('section, article, [role="region"], [role="listitem"], main div'));
  const candidates = [];
  for (const el of blocks) {
    if (!isVisible(el)) continue;
    const raw = (el.innerText || '').trim();
    if (raw.length < 12 || raw.length > 900) continue;
    const lower = raw.toLowerCase();
    const plan = detectPlanInBlock(lower);
    if (!plan) continue;

    const hasCurrent = CURRENT_MARKERS.some((m) => lower.includes(m));
    const hasManage = MANAGE_MARKERS.some((m) => lower.includes(m));
    const hasPromo = PROMO_MARKERS.some((m) => lower.includes(m));

    // 必须包含明确的当前方案标记；若无当前方案标记，仅在含管理/续订状态且完全不含推销文案的小卡片内放行
    if (hasCurrent && !hasPromo) {
      candidates.push({ plan, score: 3, len: raw.length });
    } else if (hasCurrent && hasManage) {
      candidates.push({ plan, score: 2, len: raw.length });
    } else if (hasManage && !hasPromo && raw.length <= 320 && lowerHref.includes('/settings')) {
      candidates.push({ plan, score: 1, len: raw.length });
    }
  }

  if (candidates.length === 0) {
    return { not_logged_in: false, plan: null };
  }

  // 优先取置信度最高、上下文块最紧凑（更贴近当前方案卡片）的结果
  candidates.sort((a, b) => (b.score - a.score) || (a.len - b.len));
  return { not_logged_in: false, plan: candidates[0].plan };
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
        plan_source,
        checked_at: checked_at.to_string(),
        error,
    }
}

fn parse_google_one_plan(val: &serde_json::Value) -> Option<String> {
    if val
        .get("not_logged_in")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    val.get("plan")
        .and_then(|v| v.as_str())
        .and_then(normalize_plan_str)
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
