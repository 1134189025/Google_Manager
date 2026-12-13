import { useCallback, useEffect, useRef, useState } from 'react';
import api from '../services/api';

const DEFAULT_SETTINGS = {
    autoSyncStatus: true,
    respectManualStatus: false,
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

/**
 * 综合评估单次 probeAccount 结果：区分全部成功、部分失败与全部失败，
 * 避免后端返回 Ok(AccountProbeRunResult) 但实际探测出错时误报绿色成功。
 */
function analyzeProbeOutcome(data, options = {}) {
    const scope = String(options?.scope || 'all').trim().toLowerCase();
    const runAgy = scope === '' || scope === 'all' || scope === 'antigravity';
    const runColab = scope === '' || scope === 'all' || scope === 'colab';
    const probe = data?.probe || {};
    const rawWarnings = Array.isArray(data?.warnings) ? data.warnings.map(String) : [];
    const colabSkipped = rawWarnings.some(w => w.startsWith('COLAB_OAUTH_REQUIRED:'));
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
            agyErrorMsg = stripErrorCodePrefix(probe.antigravityMessage || probe.lastError || '反重力检测失败');
        } else if (probe.antigravityStatus && probe.antigravityStatus !== 'unknown') {
            agySucceeded = true;
        }
    }

    let colabFailed = false;
    let colabSucceeded = false;
    let colabErrorMsg = '';
    if (runColab && !colabSkipped) {
        const colabWarn = actionableWarnings.find(w => w.includes('Colab'));
        if (probe.colabError || colabWarn) {
            colabFailed = true;
            colabErrorMsg = stripErrorCodePrefix(probe.colabError || colabWarn || 'Colab 探测失败');
        } else if (probe.colabComputeUnits != null || probe.colabCheckedAt) {
            colabSucceeded = true;
        }
    }

    const errors = [agyErrorMsg, colabErrorMsg].filter(Boolean);
    if (errors.length === 0 && actionableWarnings.length > 0) {
        errors.push(stripErrorCodePrefix(actionableWarnings[0]));
    }

    const anySucceeded = agySucceeded || colabSucceeded;
    const anyFailed = agyFailed || colabFailed || (!anySucceeded && actionableWarnings.length > 0);
    const allFailed = anyFailed && !anySucceeded;

    return {
        anySucceeded,
        anyFailed,
        allFailed,
        colabSkipped,
        firstError: errors[0] || '',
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
    probesRef.current = probesById;
    const accountsRef = useRef(accounts);
    accountsRef.current = accounts;
    const onAccountSyncedRef = useRef(onAccountSynced);
    onAccountSyncedRef.current = onAccountSynced;
    const onNotifyRef = useRef(onNotify);
    onNotifyRef.current = onNotify;

    const refreshProbes = useCallback(async () => {
        if (typeof api?.getAccountProbes !== 'function') return;
        const res = await api.getAccountProbes();
        if (res?.success && Array.isArray(res.data)) {
            const map = {};
            for (const item of res.data) {
                if (item && item.accountId != null) {
                    map[item.accountId] = item;
                }
            }
            setProbesById(map);
        }
    }, []);

    const refreshSettings = useCallback(async () => {
        if (typeof api?.getAccountProbeSettings !== 'function') return;
        const res = await api.getAccountProbeSettings();
        if (res?.success && res.data) {
            setSettings({ ...DEFAULT_SETTINGS, ...res.data });
        }
    }, []);

    useEffect(() => {
        refreshProbes();
    }, [refreshProbes, probeVersion, accounts.length]);

    useEffect(() => {
        refreshSettings();
    }, [refreshSettings]);

    const upsertProbe = useCallback((probe) => {
        if (!probe || probe.accountId == null) return;
        setProbesById(prev => ({ ...prev, [probe.accountId]: probe }));
    }, []);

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
        try {
            const res = await api.probeAccount(accountId, options);
            if (res?.success && res.data) {
                if (res.data.probe) upsertProbe(res.data.probe);
                if (res.data.statusSynced && res.data.account) {
                    onAccountSyncedRef.current?.(res.data.account);
                }
                if (!silent) {
                    const summary = analyzeProbeOutcome(res.data, options);
                    if (summary.allFailed && summary.firstError) {
                        onNotifyRef.current?.(summary.firstError, 'error');
                    } else if (summary.anyFailed && summary.firstError) {
                        onNotifyRef.current?.(
                            res.data.statusSynced
                                ? `状态已同步，但部分检测失败：${summary.firstError}`
                                : `部分检测失败：${summary.firstError}`,
                            'error',
                        );
                    } else if (res.data.statusSynced) {
                        onNotifyRef.current?.('检测完成，账号状态已自动同步');
                    } else {
                        onNotifyRef.current?.('账号检测完成');
                    }
                }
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
                    const summary = analyzeProbeOutcome(res.data, runOpts);
                    if (summary.colabSkipped) {
                        colabOauthSkipped += 1;
                    }
                    if (summary.allFailed) {
                        failed += 1;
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
        onNotifyRef.current?.(parts.join('，'), failed > 0 && succeeded === 0 ? 'error' : 'success');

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
                if (Number.isNaN(lastTs) || now - lastTs >= thresholdMs) {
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
