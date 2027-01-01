import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import api from '../services/api';
import { formatMembershipPlanLabel, hasMembershipData, hasOAuthEntitlement } from '../utils/accountProbeUtils';

const DEFAULT_SETTINGS = {
    autoSyncStatus: true,
    respectManualStatus: true,
    openOauthInAccountBrowser: true,
    batchDelayMs: 2000,
    autoRefreshHours: 0,
};

function sleepAbortable(ms, abortRef) {
    return new Promise((resolve) => {
        if (!ms || ms <= 0 || abortRef.current) {
            resolve();
            return;
        }
        const start = Date.now();
        const timer = setInterval(() => {
            if (abortRef.current || Date.now() - start >= ms) {
                clearInterval(timer);
                resolve();
            }
        }, 80);
    });
}

function jitteredDelayMs(baseMs) {
    const clamped = Math.max(500, Math.min(10000, Number(baseMs) || 2000));
    const factor = 0.75 + Math.random() * 0.5;
    return Math.round(clamped * factor);
}

function stripErrorCodePrefix(text) {
    return String(text || '').replace(/^[A-Z0-9_]+:/, '').trim();
}

const MEMBERSHIP_FIELDS = [
    'membershipPlan', 'membershipChannel', 'membershipAutoRenew', 'membershipExpiresOn', 'membershipRenewsOn',
];

function membershipChanged(next, prev) {
    return MEMBERSHIP_FIELDS.some(key => (next?.[key] ?? null) !== (prev?.[key] ?? null));
}

// 与后端一致：系统时钟曾偏快时留下的未来时间不可信，不能挡住之后的新结果。
function isAheadOfClock(ms) {
    return ms > Date.now() + 2 * 60 * 1000;
}

// Date.parse 统一时区，但只精确到毫秒；Rust RFC3339 还可能携带微秒、纳秒。
function compareProbeTime(next, prev, field = 'membershipCheckedAt') {
    const a = next?.[field];
    const b = prev?.[field];
    if (a === b) return 0;
    const msA = Date.parse(a);
    const msB = Date.parse(b);
    if (!Number.isFinite(msA)) return Number.isFinite(msB) ? -1 : 0;
    if (!Number.isFinite(msB)) return 1;
    if (isAheadOfClock(msA) !== isAheadOfClock(msB)) return isAheadOfClock(msA) ? -1 : 1;
    const fraction = value => Number((value.match(/\.(\d+)/)?.[1] || '').padEnd(9, '0'));
    return msA - msB || fraction(a) - fraction(b);
}

function canReplaceEntitlement(next, current) {
    return hasOAuthEntitlement(next) && (!hasOAuthEntitlement(current)
        || compareProbeTime(next, current, 'antigravityCheckedAt') >= 0);
}

function canReplaceMembership(next, current, atStart = current) {
    if (!current) return true;
    if (!hasMembershipData(next) && hasMembershipData(current)) return false;
    const order = compareProbeTime(next, current);
    if (order !== 0) return order > 0;
    return !membershipChanged(current, atStart) || !membershipChanged(next, current);
}

// 订阅资料、OAuth 等级与家庭组独立更新，订阅时间不参与等级判断。
function mergeProbe(next, current, acceptMembership = canReplaceMembership(next, current),
    acceptEntitlement = canReplaceEntitlement(next, current)) {
    if (!current || !next || (acceptMembership && acceptEntitlement)) return next;
    const merged = { ...next };
    if (!acceptMembership) {
        for (const key of [...MEMBERSHIP_FIELDS, 'membershipCheckedAt']) merged[key] = current[key];
    }
    if (!acceptEntitlement && hasOAuthEntitlement(current)) {
        for (const key of ['detectedStatus', 'entitlementSource', 'detectedTierId', 'detectedTierName', 'detectedCredits']) {
            merged[key] = current[key];
        }
    }
    if (compareProbeTime(next, current, 'antigravityCheckedAt') < 0) {
        for (const key of Object.keys(current)) {
            if (key.startsWith('antigravity')) merged[key] = current[key];
        }
    }
    return merged;
}

function accountEmail(account) {
    return account?.email?.trim().toLowerCase();
}

function probeScope(options) {
    return String(options?.scope || 'all').trim().toLowerCase() || 'all';
}

/**
 * 综合评估单次 probeAccount 结果：区分全部成功、部分失败与全部失败，
 * 避免后端返回 Ok(AccountProbeRunResult) 但实际探测出错时误报绿色成功。
 */
function analyzeProbeOutcome(data, options = {}, prevProbe = null, current = prevProbe) {
    const scope = probeScope(options);
    const runAgy = scope === 'all' || scope === 'antigravity';
    const runColab = scope === 'all' || scope === 'colab';
    const runSubscription = scope === 'subscription';
    const runEntitlement = runAgy || scope === 'membership';
    const probe = data?.probe || {};
    const rawWarnings = Array.isArray(data?.warnings) ? data.warnings.map(String) : [];
    const colabSkippedWarn = rawWarnings.find(w => w.startsWith('COLAB_OAUTH_REQUIRED:'));
    const colabSkipped = Boolean(colabSkippedWarn);
    const actionableWarnings = rawWarnings.filter(w => !w.startsWith('COLAB_OAUTH_REQUIRED:'));

    let agyFailed = false;
    let agySucceeded = false;
    let agyErrorMsg = '';
    if (runAgy) {
        const missingOauthWarn = actionableWarnings.find(w => w.includes('未绑定 Google'));
        if (missingOauthWarn) {
            agyFailed = true;
            agyErrorMsg = stripErrorCodePrefix(missingOauthWarn);
        } else if (probe.antigravityStatus === 'error' || probe.antigravityStatus === 'token_revoked') {
            agyFailed = true;
            agyErrorMsg = stripErrorCodePrefix(
                probe.antigravityMessage
                || probe.lastError
                || (probe.antigravityStatus === 'token_revoked' ? 'OAuth 授权已失效，请重新授权' : '反重力检测失败'),
            );
        } else if (probe.antigravityStatus && probe.antigravityStatus !== 'unknown') {
            agySucceeded = true;
        }
    }

    const colabStaleFromPrev = Boolean(
        prevProbe
        && prevProbe.colabCheckedAt
        && probe.colabCheckedAt === prevProbe.colabCheckedAt
        && probe.colabComputeUnits === prevProbe.colabComputeUnits,
    );

    let colabFailed = false;
    let colabSucceeded = false;
    let colabErrorMsg = '';
    if (runColab && !colabSkipped) {
        const colabWarn = actionableWarnings.find(w => w.includes('Colab'));
        if (probe.colabError || colabWarn) {
            colabFailed = true;
            colabErrorMsg = stripErrorCodePrefix(probe.colabError || colabWarn || 'Colab 探测失败');
        } else if (!colabStaleFromPrev && (probe.colabComputeUnits != null || probe.colabCheckedAt)) {
            colabSucceeded = true;
        }
    }

    let membershipSucceeded = false;
    let membershipError = '';
    const needsAuthorization = runEntitlement && (probe.hasGeminiOauth === false
        || [probe.antigravityStatus, probe.antigravityReasonCode, probe.antigravityMessage, probe.lastError, ...rawWarnings]
            .some(value => /\b(?:OAUTH_CLIENT_MISMATCH|token_revoked)\b/i.test(value || '')));
    const entitlementSucceeded = runEntitlement && !needsAuthorization && data.entitlementRefreshed === true
        && canReplaceEntitlement(probe, current);
    if (runEntitlement && !entitlementSucceeded) {
        const detail = actionableWarnings.find(w => !/Colab|Google One|家庭组/i.test(w));
        const reason = needsAuthorization
            ? '请先手动授权 Google / 反重力 OAuth'
            : stripErrorCodePrefix(detail || agyErrorMsg || probe.antigravityMessage);
        membershipError = `本次未确认会员等级${reason ? `：${reason}` : '，请检查反重力 OAuth 授权后重试'}`;
    }
    if (runSubscription) {
        const warnings = actionableWarnings;
        // 仅家庭组异常或已取得部分订阅信息不否定订阅更新。
        const failure = warnings.find(w => !/已获取部分订阅信息/.test(w)
            && (!w.includes('家庭组') || /保留上次|仅获取到家庭组|家庭组\/会员纯协议探测失败|会员检测失败|无法执行/.test(w)));
        // 与点击时的快照比较刷新证据；等待期间列表可能已先收到同一份结果。
        const refreshed = data.membershipRefreshed ?? (!failure && Number.isFinite(Date.parse(probe.membershipCheckedAt))
            && (compareProbeTime(probe, prevProbe) > 0 || membershipChanged(probe, prevProbe)));
        membershipSucceeded = refreshed === true && hasMembershipData(probe)
            && canReplaceMembership(probe, current, prevProbe);
        const warning = failure || warnings[0];
        if (warning) {
            membershipError = stripErrorCodePrefix(warning);
        } else if (!membershipSucceeded) {
            membershipError = '本次未获取到新的 Google One 订阅信息';
        } else if (!formatMembershipPlanLabel(probe.membershipPlan)) {
            membershipError = '本次未识别到 Google One 订阅方案';
        }
    }

    const errors = [agyErrorMsg, colabErrorMsg, membershipError].filter(Boolean);
    if (errors.length === 0 && actionableWarnings.length > 0) {
        errors.push(stripErrorCodePrefix(actionableWarnings[0]));
    }

    const agyNotRefreshed = !probe.antigravityCheckedAt
        || Boolean(prevProbe && prevProbe.antigravityCheckedAt && probe.antigravityCheckedAt === prevProbe.antigravityCheckedAt);

    const agyUnknownWithoutSuccess = runAgy
        && (!probe.antigravityStatus || probe.antigravityStatus === 'unknown')
        && !agySucceeded
        && !colabSucceeded;

    const agyStaleWithStaleColab = runAgy
        && (!probe.antigravityStatus || probe.antigravityStatus === 'unknown')
        && agyNotRefreshed
        && colabStaleFromPrev;

    if ((agyUnknownWithoutSuccess || agyStaleWithStaleColab) && errors.length === 0) {
        errors.push(stripErrorCodePrefix(probe.antigravityMessage || probe.lastError || '未获取到有效检测结果'));
    }

    const anySucceeded = agySucceeded || colabSucceeded || membershipSucceeded || entitlementSucceeded;
    const colabSkippedOnly = colabSkipped && !anySucceeded && !agyFailed && !colabFailed && !agyUnknownWithoutSuccess && !membershipError;
    const anyFailed = agyFailed
        || colabFailed
        || Boolean(membershipError)
        || agyUnknownWithoutSuccess
        || agyStaleWithStaleColab
        || (!anySucceeded && actionableWarnings.length > 0);
    const allFailed = anyFailed && !anySucceeded && !agyStaleWithStaleColab;
    const warnOnly = colabSkippedOnly || agyStaleWithStaleColab;

    return {
        anySucceeded,
        membershipSucceeded: runSubscription ? membershipSucceeded : undefined,
        entitlementSucceeded,
        needsAuthorization,
        anyFailed,
        allFailed,
        warnOnly,
        agyError: agyFailed,
        colabSkipped,
        colabSkippedOnly,
        colabSkippedMessage: colabSkippedWarn
            ? (stripErrorCodePrefix(colabSkippedWarn) || '未绑定 Colab OAuth，已跳过检测')
            : '',
        firstError: needsAuthorization ? membershipError : (errors[0] || ''),
    };
}

/**
 * 谷歌账号自动探测 Hook
 * - 维护全量探针状态映射与设置
 * - 单号检测默认允许 Colab 独立浏览器无头兜底
 * - 批量检测默认纯 OAuth 零压力（allowBrowserFallback = false），支持随机防风控抖动与随时停止
 * - 可选低频纯 OAuth 静默刷新（默认关闭，且强制禁止自动拉起无头浏览器）
 */
export default function useAccountProbes({
    accounts = [],
    probeVersion = 0,
    onAccountSynced,
    onNotify,
    isBatchLocked = false,
} = {}) {
    const [probesById, setProbesById] = useState({});
    const [settings, setSettings] = useState(DEFAULT_SETTINGS);
    const [probingIds, setProbingIds] = useState(() => new Set());
    const [batchProgress, setBatchProgress] = useState({
        running: false,
        current: 0,
        total: 0,
        currentAccountId: null,
        allowBrowserFallback: false,
    });

    const batchAbortRef = useRef(false);
    const batchRunningRef = useRef(false);
    const silentRunningRef = useRef(false);
    const settingsRef = useRef(settings);
    settingsRef.current = settings;
    const probesRef = useRef(probesById);
    // 异步响应可能在同一轮渲染前连续到达，提交时同步更新比较基准。
    const publishProbes = useCallback(map => {
        probesRef.current = map;
        setProbesById(map);
    }, []);
    const identitiesRef = useRef(new Map());
    const accountsRef = useRef(accounts);
    accountsRef.current = accounts;
    const onAccountSyncedRef = useRef(onAccountSynced);
    onAccountSyncedRef.current = onAccountSynced;
    const onNotifyRef = useRef(onNotify);
    onNotifyRef.current = onNotify;

    const refreshProbes = useCallback(async () => {
        if (typeof api?.getAccountProbes !== 'function') return;
        const atStart = probesRef.current;
        const identities = identitiesRef.current;
        const res = await api.getAccountProbes();
        if (res?.success && Array.isArray(res.data)) {
            const current = probesRef.current;
            const map = {};
            for (const item of res.data) {
                const id = item?.accountId;
                if (!identities.has(id) || !identitiesRef.current.has(id)
                    || identities.get(id) !== identitiesRef.current.get(id)) continue;
                if (atStart[id] && !current[id]) continue;
                const accept = canReplaceMembership(item, current[id], atStart[id] ?? null);
                map[id] = mergeProbe(item, current[id], accept);
            }
            // 列表缺行表示删除，但不覆盖请求发出后才收到的更新。
            for (const [id, probe] of Object.entries(current)) {
                if (!map[id] && probe !== atStart[id]) map[id] = probe;
            }
            publishProbes(map);
        }
    }, [publishProbes]);

    const refreshSettings = useCallback(async () => {
        if (typeof api?.getAccountProbeSettings !== 'function') return;
        const res = await api.getAccountProbeSettings();
        if (res?.success && res.data) {
            setSettings({ ...DEFAULT_SETTINGS, ...res.data });
        }
    }, []);

    // 删除或换邮箱后，在下一帧展示前解除旧快照与账号 ID 的关联。
    useLayoutEffect(() => {
        const identities = new Map(accounts.map(account => [account.id, accountEmail(account)]));
        let retained;
        for (const [id, email] of identitiesRef.current) {
            if (identities.has(id) && identities.get(id) === email) continue;
            retained ??= { ...probesRef.current };
            delete retained[id];
        }
        identitiesRef.current = identities;
        if (retained) publishProbes(retained);
    }, [accounts, publishProbes]);

    useEffect(() => {
        refreshProbes();
    }, [refreshProbes, probeVersion, accounts.length]);

    useEffect(() => {
        refreshSettings();
    }, [refreshSettings]);

    const upsertProbe = useCallback((probe, acceptMembership, acceptEntitlement) => {
        if (!probe || !identitiesRef.current.has(probe.accountId)) return;
        const current = probesRef.current;
        const merged = mergeProbe(probe, current[probe.accountId], acceptMembership, acceptEntitlement);
        publishProbes({ ...current, [probe.accountId]: merged });
        return merged;
    }, [publishProbes]);

    const setRowProbing = useCallback((accountId, active) => {
        setProbingIds(prev => {
            const next = new Set(prev);
            if (active) next.add(accountId);
            else next.delete(accountId);
            return next;
        });
    }, []);

    const probeAccount = useCallback(async (
        accountId,
        options = { scope: 'all', allowBrowserFallback: true },
        { silent = false } = {},
    ) => {
        if (typeof api?.probeAccount !== 'function') {
            return { success: false, message: '当前环境不支持账号自动探测' };
        }
        setRowProbing(accountId, true);
        const prevProbe = probesRef.current[accountId] || null;
        const identities = identitiesRef.current;
        const email = identities.get(accountId);
        try {
            const res = await api.probeAccount(accountId, options);
            if (res?.success && res.data) {
                const current = probesRef.current[accountId];
                const returnedEmail = accountEmail(res.data.account);
                if (!identities.has(accountId) || !identitiesRef.current.has(accountId)
                    || email !== identitiesRef.current.get(accountId) || (email && returnedEmail && email !== returnedEmail)
                    || (probeScope(options) === 'membership' && res.data.probe?.accountId !== accountId)
                    || (prevProbe && !current)) {
                    const message = '账号或检测记录已变更，请重新检测';
                    if (!silent) onNotifyRef.current?.(message, 'error');
                    return { success: false, message };
                }
                // 先判断原始结果，避免把失败时携带的历史会员写入缓存，或把缓存误认成本次结果。
                const summary = analyzeProbeOutcome(res.data, options, prevProbe, current);
                const scope = probeScope(options);
                let next = res.data.probe;
                if (current && next && (scope === 'membership' || scope === 'antigravity')) {
                    // 纯 OAuth 检测不读取会话或更新订阅资料，保留响应到达时的展示摘要。
                    next = { ...next };
                    for (const key of [
                        'hasCookies', 'cookieCount', 'cookieSource', 'cookieStatus', 'cookieVerifiedEmail',
                        'cookieSourcePath', 'cookieUpdatedAt', 'cookieVerifiedAt',
                        ...MEMBERSHIP_FIELDS, 'membershipCheckedAt', 'familyRole', 'familyMemberCount',
                    ]) next[key] = current[key];
                }
                if (summary.needsAuthorization && next) {
                    // 失效授权下即使带回了新档位也不采信，只保留本地已确认过的历史权益。
                    const history = hasOAuthEntitlement(current) ? current : null;
                    next = { ...next };
                    for (const key of ['detectedStatus', 'entitlementSource', 'detectedTierId', 'detectedTierName', 'detectedCredits']) {
                        next[key] = history?.[key] ?? null;
                    }
                }
                const probe = upsertProbe(next, summary.membershipSucceeded, summary.entitlementSucceeded);
                const data = {
                    ...res.data,
                    probe,
                    membershipRefreshed: summary.membershipSucceeded === true,
                    entitlementRefreshed: summary.entitlementSucceeded,
                };
                if (!summary.entitlementSucceeded) {
                    data.statusSynced = false;
                    data.account = null;
                }
                // 会员单项由详情调用方同步账号和首页，不走触发全表刷新的通用回调。
                if (scope !== 'membership' && data.account) onAccountSyncedRef.current?.(data.account);
                if (!silent) {
                    if (summary.allFailed) {
                        onNotifyRef.current?.(summary.firstError || '账号检测失败', 'error');
                    } else if (summary.colabSkippedOnly) {
                        onNotifyRef.current?.(
                            summary.colabSkippedMessage || '未绑定 Colab OAuth，已跳过检测',
                            'warning',
                        );
                    } else if (summary.warnOnly) {
                        onNotifyRef.current?.(
                            summary.firstError || '未获取到有效检测结果',
                            'warning',
                        );
                    } else if (summary.anyFailed) {
                        const detail = summary.firstError || '部分通道未返回有效结果';
                        onNotifyRef.current?.(
                            data.statusSynced
                                ? `状态已同步，但部分检测异常：${detail}`
                                : `部分检测异常：${detail}`,
                            'warning',
                        );
                    } else if (probeScope(options) === 'membership') {
                        onNotifyRef.current?.(data.statusSynced ? '会员等级已确认，账号状态已同步' : '已通过反重力 OAuth 确认会员等级');
                    } else if (data.statusSynced) {
                        onNotifyRef.current?.('检测完成，账号状态已自动同步');
                    } else {
                        onNotifyRef.current?.('账号检测完成');
                    }
                }
                return { ...res, data, summary };
            } else if (!silent) {
                onNotifyRef.current?.(res?.message || '账号检测失败', 'error');
            }
            return res;
        } finally {
            setRowProbing(accountId, false);
        }
    }, [setRowProbing, upsertProbe]);

    const probeAccountRef = useRef(probeAccount);
    probeAccountRef.current = probeAccount;

    const cancelBatchProbe = useCallback(() => {
        batchAbortRef.current = true;
    }, []);

    const probeBatch = useCallback(async (
        accountIds,
        { scope = 'all', allowBrowserFallback = false } = {},
    ) => {
        const ids = Array.isArray(accountIds) ? accountIds.filter(id => id != null) : [];
        if (ids.length === 0 || batchRunningRef.current) return null;

        batchAbortRef.current = false;
        batchRunningRef.current = true;
        setBatchProgress({
            running: true,
            current: 0,
            total: ids.length,
            currentAccountId: ids[0],
            allowBrowserFallback: Boolean(allowBrowserFallback),
        });

        let succeeded = 0;
        let partialFailed = 0;
        let failed = 0;
        let synced = 0;
        let colabOauthSkipped = 0;
        let stoppedEarly = false;

        try {
            for (let i = 0; i < ids.length; i += 1) {
                if (batchAbortRef.current) {
                    stoppedEarly = true;
                    break;
                }
                const accountId = ids[i];
                setBatchProgress({
                    running: true,
                    current: i + 1,
                    total: ids.length,
                    currentAccountId: accountId,
                    allowBrowserFallback: Boolean(allowBrowserFallback),
                });

                const runOpts = { scope, allowBrowserFallback: Boolean(allowBrowserFallback) };
                const res = await probeAccountRef.current(
                    accountId,
                    runOpts,
                    { silent: true },
                );
                if (res?.success && res.data) {
                    if (res.data.statusSynced) synced += 1;
                    const { summary } = res;
                    if (summary.colabSkipped) {
                        colabOauthSkipped += 1;
                    }
                    if (summary.allFailed) {
                        failed += 1;
                    } else if (summary.warnOnly && !summary.anySucceeded) {
                        if (!summary.colabSkippedOnly) {
                            failed += 1;
                        }
                    } else if (summary.anyFailed) {
                        succeeded += 1;
                        partialFailed += 1;
                    } else {
                        succeeded += 1;
                    }
                } else {
                    failed += 1;
                }

                if (i + 1 < ids.length && !batchAbortRef.current) {
                    const delay = jitteredDelayMs(settingsRef.current.batchDelayMs);
                    await sleepAbortable(delay, batchAbortRef);
                }
            }
        } finally {
            batchRunningRef.current = false;
            setBatchProgress({
                running: false,
                current: 0,
                total: 0,
                currentAccountId: null,
                allowBrowserFallback: false,
            });
        }

        const parts = [
            stoppedEarly
                ? `已停止批量检测（成功 ${succeeded}/${ids.length}）`
                : `批量检测完成：成功 ${succeeded} 个`,
        ];
        if (synced > 0) parts.push(`同步状态 ${synced} 个`);
        if (partialFailed > 0) parts.push(`部分失败 ${partialFailed} 个`);
        if (failed > 0) parts.push(`失败 ${failed} 个`);
        if (colabOauthSkipped > 0 && !allowBrowserFallback) {
            parts.push(`${colabOauthSkipped} 个未授权 Colab OAuth 已跳过无头浏览器`);
        }
        const notifyLevel = failed > 0 && succeeded === 0
            ? 'error'
            : (partialFailed > 0 || failed > 0 || (colabOauthSkipped > 0 && succeeded === 0))
                ? 'warning'
                : 'success';
        onNotifyRef.current?.(parts.join('，'), notifyLevel);

        return { succeeded, partialFailed, failed, synced, colabOauthSkipped, stoppedEarly };
    }, []);

    // 可选低频纯 OAuth 静默刷新（默认关闭；即使开启也严格禁止自动拉起无头浏览器）
    useEffect(() => {
        const hours = Number(settings.autoRefreshHours) || 0;
        if (hours <= 0 || isBatchLocked) return undefined;

        const localAbort = { current: false };
        const thresholdMs = hours * 3600 * 1000;

        const runTick = async () => {
            if (localAbort.current || batchRunningRef.current || silentRunningRef.current) return;
            if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;

            const now = Date.now();
            const dueIds = [];
            for (const acc of accountsRef.current) {
                const p = probesRef.current[acc.id];
                if (!p || (!p.hasGeminiOauth && !p.hasColabOauth)) continue;
                const lastTs = p.lastCheckedAt ? Date.parse(p.lastCheckedAt) : NaN;
                if (Number.isNaN(lastTs) || isAheadOfClock(lastTs) || now - lastTs >= thresholdMs) {
                    dueIds.push(acc.id);
                }
            }
            if (dueIds.length === 0) return;

            silentRunningRef.current = true;
            try {
                for (let i = 0; i < dueIds.length; i += 1) {
                    if (localAbort.current || batchRunningRef.current) break;
                    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') break;
                    await probeAccountRef.current(
                        dueIds[i],
                        { scope: 'all', allowBrowserFallback: false },
                        { silent: true },
                    );
                    if (i + 1 < dueIds.length && !localAbort.current) {
                        await sleepAbortable(
                            jitteredDelayMs(Math.max(2000, settingsRef.current.batchDelayMs)),
                            localAbort,
                        );
                    }
                }
            } finally {
                silentRunningRef.current = false;
            }
        };

        const initialTimer = setTimeout(runTick, 15000);
        const intervalTimer = setInterval(runTick, 15 * 60 * 1000);
        return () => {
            localAbort.current = true;
            clearTimeout(initialTimer);
            clearInterval(intervalTimer);
        };
    }, [settings.autoRefreshHours, isBatchLocked]);

    useEffect(() => () => {
        batchAbortRef.current = true;
    }, []);

    return {
        probesById,
        settings,
        setSettings,
        probingIds,
        batchProgress,
        refreshProbes,
        refreshSettings,
        upsertProbe,
        probeAccount,
        probeBatch,
        cancelBatchProbe,
    };
}
