/**
 * 谷歌账号自动检测结果（反重力健康 + Colab 计算单元 + 四档权益）展示与筛选工具
 */

export const ROTATE_DISABLED_REASON = '自动修改密码和更换 2FA 已停用';

export const ANTIGRAVITY_STATUS_META = {
    normal: {
        value: 'normal',
        label: '反重力 正常',
        shortLabel: '正常',
        tone: 'normal',
        badgeClass: 'gm-probe-pill is-normal',
        rank: 1,
        description: 'Antigravity / Cloud Code 配额与资格正常可用',
    },
    verify_required: {
        value: 'verify_required',
        label: '需验证 ↗',
        shortLabel: '需验证',
        tone: 'verify',
        badgeClass: 'gm-probe-pill is-verify',
        rank: 4,
        description: 'Google 要求完成身份/年龄验证（可解封，点击打开独立浏览器验证页）',
    },
    banned: {
        value: 'banned',
        label: '反重力 封禁',
        shortLabel: '封禁',
        tone: 'banned',
        badgeClass: 'gm-probe-pill is-banned',
        rank: 5,
        description: '该账号反重力服务已被禁用或触发条款违规封禁',
    },
    region_blocked: {
        value: 'region_blocked',
        label: '地区受限',
        shortLabel: '地区受限',
        tone: 'warn',
        badgeClass: 'gm-probe-pill is-warn',
        rank: 3,
        description: '当前出口 IP / 地区不在反重力支持范围内（非封禁）',
    },
    ineligible: {
        value: 'ineligible',
        label: '资格受限',
        shortLabel: '受限',
        tone: 'warn',
        badgeClass: 'gm-probe-pill is-warn',
        rank: 3,
        description: '账号当前暂不满足反重力访问资格或缺少有效订阅',
    },
    token_revoked: {
        value: 'token_revoked',
        label: '需重授权',
        shortLabel: '需重授权',
        tone: 'muted',
        badgeClass: 'gm-probe-pill is-muted',
        rank: 2,
        description: 'OAuth 授权已过期或被撤销，请重新授权',
    },
    error: {
        value: 'error',
        label: '检测失败',
        shortLabel: '失败',
        tone: 'muted',
        badgeClass: 'gm-probe-pill is-muted',
        rank: 2,
        description: '最近一次接口探测遇网络或临时错误',
    },
    unknown: {
        value: 'unknown',
        label: '未检测',
        shortLabel: '-',
        tone: 'idle',
        badgeClass: 'gm-probe-pill is-idle',
        rank: 0,
        description: '尚未检测反重力状态',
    },
};

export function getAntigravityStatusMeta(status) {
    const key = String(status || 'unknown').trim().toLowerCase();
    return ANTIGRAVITY_STATUS_META[key] || ANTIGRAVITY_STATUS_META.unknown;
}

export function formatColabUnits(units) {
    if (typeof units !== 'number' || !Number.isFinite(units)) return null;
    const rounded = Math.round(units * 100) / 100;
    if (Number.isInteger(rounded)) return `${rounded} CU`;
    return `${rounded.toFixed(1).replace(/\.0$/, '')} CU`;
}

export function formatColabTierLabel(tier) {
    const raw = String(tier || '').trim().toUpperCase();
    if (!raw) return '';
    if (raw === 'PRO_PLUS' || raw === 'SUBSCRIPTION_TIER_PRO_PLUS') return 'Pro+';
    if (raw === 'PRO' || raw === 'SUBSCRIPTION_TIER_PRO') return 'Pro';
    if (raw === 'FREE' || raw === 'SUBSCRIPTION_TIER_NONE' || raw === 'SUBSCRIPTION_TIER_FREE') return 'Free';
    return tier;
}

export function formatProbeSourceLabel(source) {
    switch (String(source || '').trim().toLowerCase()) {
        case 'colab_oauth':
            return 'Colab OAuth';
        case 'browser_probe':
            return '独立浏览器无头探测';
        case 'cloud_code_oauth':
            return 'Cloud Code OAuth';
        case 'ai_subscription_sync':
            return 'AI 订阅 OAuth 同步';
        case 'membership_probe':
            return 'Google One / 家庭组';
        case 'browser_automation':
            return '自动化浏览器';
        case 'protocol_cookie':
            return '纯协议 Cookie';
        case 'protocol_membership':
            return '协议订阅查询';
        default:
            return source || '-';
    }
}

export function formatFamilyRoleLabel(role) {
    switch (String(role || '').trim().toLowerCase()) {
        case 'manager':
            return '家主';
        case 'parent':
            return '家长';
        case 'member':
            return '家庭成员';
        case 'solo':
            return '独立账号';
        case 'pending_invitation':
            return '待接受邀请';
        default:
            return role ? String(role) : '';
    }
}

export function formatPreflightStatusLabel(status) {
    switch (String(status || '').trim().toLowerCase()) {
        case 'passed':
            return '1-Token 通过';
        case 'banned':
            return '1-Token 命中封禁';
        case 'age_verify':
            return '1-Token 需年龄验证';
        case 'verify_required':
            return '1-Token 需账号验证';
        case 'rate_limited':
            return '1-Token 暂时限流';
        case 'subscription_required':
            return '1-Token 缺订阅';
        case 'auth_expired':
            return '1-Token 授权过期';
        case 'region_blocked':
            return '1-Token 地区受限';
        case 'ineligible':
            return '1-Token 资格受限';
        case 'error':
            return '1-Token 预检失败';
        case 'skipped':
            return '已跳过';
        default:
            return status ? String(status) : '';
    }
}

export function hasOAuthEntitlement(probe) {
    return ['cloud_code_oauth', 'ai_subscription_sync'].includes(probe?.entitlementSource)
        && ['inactive', 'pro', 'ultra_lite', 'ultra'].includes(probe.detectedStatus);
}

export function formatMembershipPlanLabel(plan) {
    const raw = String(plan || '').trim();
    if (!raw) return '';
    const lower = raw.toLowerCase();
    if (lower === 'unknown' || lower === 'none') return '';
    if (lower === 'inactive' || lower === 'free') return '普通账号';
    if (lower === 'pro') return 'Google AI Pro';
    if (lower === 'ultra_lite' || lower === 'ultralite' || lower === 'ultra lite' || lower === 'ultra-lite') {
        return 'Google AI Ultra Lite';
    }
    if (lower === 'ultra') return 'Google AI Ultra';
    return raw;
}

const MEMBERSHIP_CHANNELS = new Map([
    ['apple_app_store', 'Apple App Store'],
    ['google_play', 'Google Play'],
    ['google_one', 'Google One'],
]);

export function hasMembershipData(probe) {
    return Boolean(probe && (formatMembershipPlanLabel(probe.membershipPlan) || probe.membershipChannel
        || probe.membershipAutoRenew != null || probe.membershipExpiresOn || probe.membershipRenewsOn));
}

export function getMembershipDetails(probe) {
    if (!probe?.membershipCheckedAt && !hasMembershipData(probe)) return [];

    const autoRenew = probe.membershipAutoRenew;
    const details = [
        ['订阅方案', formatMembershipPlanLabel(probe.membershipPlan) || '未识别'],
        ['订阅渠道', MEMBERSHIP_CHANNELS.get(probe.membershipChannel) || '未知'],
        ['自动续费', autoRenew === true ? '已开启' : autoRenew === false ? '已关闭' : '未知'],
    ];
    // Google One 给出的是当地日历日期，直接展示，避免按时间戳换算跨日。
    if (probe.membershipExpiresOn || !probe.membershipRenewsOn) {
        details.push(['到期日期', probe.membershipExpiresOn || '未知']);
    }
    if (probe.membershipRenewsOn) details.push(['下次续订', probe.membershipRenewsOn]);
    return details;
}

export function extractPrimaryRecoveryEmail(raw) {
    const parts = String(raw || '')
        .split(/[\r\n,;，；]+/)
        .map(s => s.trim())
        .filter(Boolean);
    if (parts.length === 0) return '';
    return parts.find(item => item.includes('@')) || parts[0];
}

export function formatBrowserLoginStatusLabel(status) {
    switch (String(status || '').trim().toLowerCase()) {
        case 'logged_in':
            return '已登录';
        case 'not_logged_in':
            return '未登录';
        case 'mismatch':
            return '账号不匹配';
        case 'needs_human':
            return '需人工验证';
        case 'unknown':
            return '未知';
        default:
            return '';
    }
}

export function formatAutomationHumanReason(reason) {
    switch (String(reason || '').trim().toLowerCase()) {
        case 'captcha':
            return '需要完成人机图形验证码';
        case 'phone_verify':
            return '需要手机短信或设备验证';
        case 'recovery_verify':
            return '需要辅助邮箱安全确认';
        case 'password_error':
            return '密码错误，请核对后手动输入';
        case 'password_missing':
            return '未配置账号密码，请手动输入登录';
        case 'totp_error':
            return '2FA 验证码校验失败，请手动核对';
        case 'totp_missing':
            return '账号开启了 2FA 但未配置密钥，请手动输入验证码';
        case 'browser_not_secure':
            return 'Google 提示浏览器安全风控，请手动重试或切换网络';
        case 'oauth_manual':
            return '请在浏览器窗口中手动点击允许完成 OAuth 授权';
        case 'account_disabled':
            return '账号已被 Google 停用或风控限制';
        case 'identity_unverifiable':
            return '无法验证身份（已自动结束）';
        case 'security_change_blocked':
            return 'Google 风控限制修改（已自动结束）';
        case 'totp_setup_required':
            return '未开启两步验证，请先完成前置开启';
        case 'password_rejected':
            return '新密码未通过 Google 强度/历史校验';
        case 'watchdog_timeout':
            return '单账号执行超时（看门狗已自动退出）';
        case 'worker_aborted':
            return '执行工作线程异常退出，任务项已自动终止';
        case 'partial_rotated_totp_failed':
            return '密码已修改并保存，2FA 变更结果未确认。自动换绑已暂停，请手动核对';
        case 'partial_rotated_totp_cancelled':
            return '密码已修改并保存，后续 2FA 换绑已跳过或取消。自动换绑已暂停，请手动核对';
        case 'unexpected_page':
            return '页面跳转异常（已自动退出）';
        case 'cookie_missing':
            return '尚未配置或提取该账号的协议 Cookie，请先导入或登录提取';
        case 'cookie_expired':
            return '账号协议 Cookie 会话已过期，请重新登录或导入有效 Cookie';
        case 'cookie_mismatch':
            return '协议 Cookie 对应的 Google 账号与当前记录不一致，请核对后重新导入';
        case 'reauth_required':
            return 'Google 要求重新验证身份或重新登录，请在独立浏览器完成验证后同步 Cookie';
        case 'unknown_challenge':
            return '触发未知安全验证，请查看浏览器窗口完成操作';
        default:
            return reason ? String(reason) : '需要人工在浏览器中完成验证';
    }
}

const STRONG_PASSWORD_UPPER = 'ABCDEFGHJKLMNPQRSTUVWXYZ';
const STRONG_PASSWORD_LOWER = 'abcdefghjkmnpqrstuvwxyz';
const STRONG_PASSWORD_DIGITS = '23456789';
const STRONG_PASSWORD_SYMBOLS = '!@#$%^&*+=?';
const STRONG_PASSWORD_ALL = `${STRONG_PASSWORD_UPPER}${STRONG_PASSWORD_LOWER}${STRONG_PASSWORD_DIGITS}${STRONG_PASSWORD_SYMBOLS}`;

function randomIndex(max) {
    if (max <= 1) return 0;
    const cryptoApi = typeof globalThis !== 'undefined' ? globalThis.crypto : undefined;
    if (cryptoApi && typeof cryptoApi.getRandomValues === 'function') {
        const limit = Math.floor(0x100000000 / max) * max;
        const buf = new Uint32Array(1);
        let value = 0;
        do {
            cryptoApi.getRandomValues(buf);
            value = buf[0];
        } while (value >= limit);
        return value % max;
    }
    return Math.floor(Math.random() * max);
}

/**
 * 前端自定义密码输入框旁「随机填充」使用的强密码生成器：
 * 含大写 / 小写 / 数字 / 安全符号（!@#$%^&*+=?），排除易混淆字符（I/O/l/o/0/1）以及导入分隔符（| / -）。
 */
export function generateClientPreviewStrongPassword(length = 16) {
    const parsed = Number(length);
    const targetLen = Number.isFinite(parsed)
        ? Math.max(12, Math.min(32, Math.floor(parsed)))
        : 16;

    const chars = [
        STRONG_PASSWORD_UPPER[randomIndex(STRONG_PASSWORD_UPPER.length)],
        STRONG_PASSWORD_LOWER[randomIndex(STRONG_PASSWORD_LOWER.length)],
        STRONG_PASSWORD_DIGITS[randomIndex(STRONG_PASSWORD_DIGITS.length)],
        STRONG_PASSWORD_SYMBOLS[randomIndex(STRONG_PASSWORD_SYMBOLS.length)],
    ];

    while (chars.length < targetLen) {
        chars.push(STRONG_PASSWORD_ALL[randomIndex(STRONG_PASSWORD_ALL.length)]);
    }

    for (let i = chars.length - 1; i > 0; i -= 1) {
        const j = randomIndex(i + 1);
        const tmp = chars[i];
        chars[i] = chars[j];
        chars[j] = tmp;
    }

    return chars.join('');
}

export const AUTOMATION_ITEM_STATUS_META = {
    pending: { label: '排队中', tone: 'muted', spinning: false },
    preparing: { label: '准备中', tone: 'running', spinning: true },
    launching: { label: '启动浏览器', tone: 'running', spinning: true },
    logging_in: { label: '自动登录中', tone: 'running', spinning: true },
    waiting_human: { label: '待人工验证', tone: 'human', spinning: false },
    resuming: { label: '恢复接续中', tone: 'running', spinning: true },
    oauth: { label: 'OAuth 授权', tone: 'running', spinning: true },
    probing_antigravity: { label: '反重力验封中', tone: 'running', spinning: true },
    probing_membership: { label: '查询订阅与家庭组', tone: 'running', spinning: true },
    probing_colab: { label: '采集 Colab CU', tone: 'running', spinning: true },
    verifying_cookie: { label: '协议核验会话', tone: 'running', spinning: true },
    probing_flow: { label: '采集 Flow 积分', tone: 'running', spinning: true },
    appealing: { label: '协议提交申诉', tone: 'running', spinning: true },
    rotating_password: { label: '正在改密码', tone: 'running', spinning: true },
    rotating_totp: { label: '正在换 2FA', tone: 'running', spinning: true },
    succeeded: { label: '已完成', tone: 'success', spinning: false },
    skipped: { label: '已跳过', tone: 'muted', spinning: false },
    failed: { label: '失败', tone: 'error', spinning: false },
    cancelled: { label: '已取消', tone: 'muted', spinning: false },
};

export function getAutomationItemStatusMeta(status) {
    const key = String(status || 'pending').trim().toLowerCase();
    return AUTOMATION_ITEM_STATUS_META[key] || { label: key || '未知', tone: 'muted', spinning: false };
}

export const PROBE_QUICK_FILTERS = [
    { id: 'all', label: '全部检测' },
    { id: 'banned', label: '反重力封禁' },
    { id: 'verify_required', label: '需验证' },
    { id: 'has_colab_cu', label: '有 Colab CU' },
    { id: 'unprobed', label: '未检测' },
];

export function matchesProbeFilter(probe, filterId) {
    if (!filterId || filterId === 'all') return true;
    const status = probe?.antigravityStatus || 'unknown';
    switch (filterId) {
        case 'banned':
            return status === 'banned';
        case 'verify_required':
            return status === 'verify_required';
        case 'has_colab_cu':
            return typeof probe?.colabComputeUnits === 'number'
                && Number.isFinite(probe.colabComputeUnits)
                && probe.colabComputeUnits > 0;
        case 'unprobed':
            return status === 'unknown' && probe?.colabComputeUnits == null;
        default:
            return true;
    }
}

export function computeProbeSortScore(probe) {
    const meta = getAntigravityStatusMeta(probe?.antigravityStatus);
    const cu = typeof probe?.colabComputeUnits === 'number' && Number.isFinite(probe.colabComputeUnits)
        ? Math.min(probe.colabComputeUnits, 99999) / 100000
        : 0;
    return meta.rank * 10 + cu;
}

export function hasPendingStatusMismatch(account, probe) {
    if (!account || !hasOAuthEntitlement(probe)) return false;
    return String(account.status || 'inactive').toLowerCase()
        !== String(probe.detectedStatus).toLowerCase();
}

/**
 * 格式化 Flow 积分数值（整数或最多 2 位小数，空值返回 '—'）
 */
export function formatFlowCredits(value) {
    if (value === null || value === undefined || value === '') return '—';
    const num = Number(value);
    if (!Number.isFinite(num)) return '—';
    const rounded = Math.round(num * 100) / 100;
    if (Number.isInteger(rounded)) return String(rounded);
    return rounded.toFixed(2).replace(/\.?0+$/, '');
}

/**
 * 获取账号协议 Cookie 状态展示元信息
 */
export function getCookieStatusMeta(status) {
    switch (String(status || 'unknown').trim().toLowerCase()) {
        case 'valid':
            return { label: '有效', tone: 'success' };
        case 'expired':
            return { label: '已过期', tone: 'error' };
        case 'reauth_required':
            return { label: '需重验', tone: 'warn' };
        case 'mismatch':
            return { label: '账号不匹配', tone: 'error' };
        case 'unknown':
        default:
            return { label: '未验证', tone: 'muted' };
    }
}

/**
 * 格式化协议 Cookie 来源中文标签
 */
export function formatCookieSourceLabel(source) {
    switch (String(source || '').trim().toLowerCase()) {
        case 'cdp_extract':
            return 'Chrome 登录抽取';
        case 'firefox_sqlite':
            return 'Camoufox / Firefox';
        case 'manual_import':
            return '手动导入';
        default:
            return source ? String(source) : '—';
    }
}

/**
 * 获取 Antigravity 申诉结果展示元信息
 */
export function getAppealOutcomeMeta(outcome) {
    switch (String(outcome || '').trim().toLowerCase()) {
        case 'approved':
            return { label: '秒批解封', tone: 'success' };
        case 'not_banned':
            return { label: '未封禁', tone: 'normal' };
        case 'submitted':
            return { label: '已提交审核', tone: 'info' };
        case 'family_restricted':
            return { label: '家庭组受限', tone: 'warn' };
        case 'unconfirmed':
            return { label: '结果未确认', tone: 'warn' };
        case 'failed':
            return { label: '申诉失败', tone: 'error' };
        default:
            return { label: outcome ? String(outcome) : '—', tone: 'muted' };
    }
}
