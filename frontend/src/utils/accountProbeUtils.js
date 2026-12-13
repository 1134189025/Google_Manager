/**
 * 谷歌账号自动检测结果（反重力健康 + Colab 计算单元 + 四档权益）展示与筛选工具
 */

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
            return 'AI 订阅同步';
        default:
            return source || '-';
    }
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
    if (!account || !probe?.detectedStatus) return false;
    return String(account.status || 'inactive').toLowerCase()
        !== String(probe.detectedStatus).toLowerCase();
}
