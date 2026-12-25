import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import api from '../services/api';
import { snakeToCamel } from '../services/utils';
import { isTauriRuntime } from '../utils/tauriRuntime';
import { formatAutomationHumanReason } from '../utils/accountProbeUtils';

export const DEFAULT_AUTOMATION_SETTINGS = Object.freeze({
    concurrency: 2,
    staggerMs: 1500,
    itemDelayMs: 2000,
    humanTimeoutSec: 300,
    maxWaitingHuman: 4,
    closeBrowserAfterLogin: true,
    enablePreflight: true,
    enableMembershipScan: false,
    skipAlreadyLoggedIn: true,
});

const ACTIVE_JOB_STATUSES = new Set(['running', 'paused', 'stopping']);
const RUNNING_ITEM_STATUSES = new Set([
    'launching',
    'logging_in',
    'resuming',
    'oauth',
    'probing_antigravity',
    'probing_membership',
    'probing_colab',
    'verifying_cookie',
    'probing_flow',
    'appealing',
    'rotating_password',
    'rotating_totp',
]);
const LOGIN_STATE_TOUCHING_STATUSES = new Set([
    'launching',
    'logged_in',
    'already_logged_in',
    'waiting_human',
    'succeeded',
    'failed',
    'cancelled',
    'skipped',
]);

function recomputeCounts(items = []) {
    let pending = 0;
    let running = 0;
    let waitingHuman = 0;
    let succeeded = 0;
    let skipped = 0;
    let failed = 0;
    for (const item of items) {
        const st = item?.status;
        if (st === 'pending') pending += 1;
        else if (st === 'waiting_human') waitingHuman += 1;
        else if (st === 'succeeded') succeeded += 1;
        else if (st === 'skipped') skipped += 1;
        else if (st === 'failed' || st === 'cancelled') failed += 1;
        else if (RUNNING_ITEM_STATUSES.has(st)) running += 1;
    }
    return {
        total: items.length,
        pending,
        running,
        waitingHuman,
        succeeded,
        skipped,
        failed,
    };
}

/**
 * 浏览器自动化任务状态与 Tauri 实时事件订阅 Hook
 */
export default function useBrowserAutomation({
    enabled = true,
    onProbeUpdated,
    onAccountSynced,
    onNotify,
    onBrowserStateChanged,
} = {}) {
    const [job, setJob] = useState(null);
    const [settings, setSettings] = useState(() => ({ ...DEFAULT_AUTOMATION_SETTINGS }));
    const [loading, setLoading] = useState(false);

    const onProbeUpdatedRef = useRef(onProbeUpdated);
    onProbeUpdatedRef.current = onProbeUpdated;
    const onAccountSyncedRef = useRef(onAccountSynced);
    onAccountSyncedRef.current = onAccountSynced;
    const onNotifyRef = useRef(onNotify);
    onNotifyRef.current = onNotify;
    const onBrowserStateChangedRef = useRef(onBrowserStateChanged);
    onBrowserStateChangedRef.current = onBrowserStateChanged;

    const refreshState = useCallback(async () => {
        if (typeof api?.getAutomationJobState !== 'function') return null;
        const res = await api.getAutomationJobState();
        if (res?.success) {
            setJob(res.data || null);
            return res.data || null;
        }
        return null;
    }, []);

    const refreshSettings = useCallback(async () => {
        if (typeof api?.getAutomationSettings !== 'function') return null;
        const res = await api.getAutomationSettings();
        if (res?.success && res.data) {
            const merged = { ...DEFAULT_AUTOMATION_SETTINGS, ...res.data };
            setSettings(merged);
            return merged;
        }
        return null;
    }, []);

    // 初始化拉取自动化默认配置与运行中任务快照（支持页面刷新无损恢复）
    useEffect(() => {
        if (!enabled) {
            setLoading(false);
            return undefined;
        }
        let cancelled = false;
        setLoading(true);
        Promise.allSettled([refreshSettings(), refreshState()]).finally(() => {
            if (!cancelled) setLoading(false);
        });
        return () => {
            cancelled = true;
        };
    }, [enabled, refreshSettings, refreshState]);

    // 订阅 Tauri 后端 3 个自动化实时事件（AgentView 同款安全挂载/卸载模式）
    useEffect(() => {
        if (!enabled || !isTauriRuntime()) return undefined;
        let active = true;
        const unlisteners = [];

        (async () => {
            try {
                const mod = await import('@tauri-apps/api/event');
                if (!active || typeof mod?.listen !== 'function') return;

                const stopJob = await mod.listen('automation-job-updated', (event) => {
                    if (!active) return;
                    const raw = event?.payload;
                    if (!raw || typeof raw !== 'object') return;
                    const payload = snakeToCamel(raw);
                    const nextJob = payload.job && typeof payload.job === 'object' ? payload.job : payload;
                    if (nextJob && typeof nextJob === 'object' && ('jobId' in nextJob || 'status' in nextJob)) {
                        setJob(nextJob);
                    }
                });
                if (!active) {
                    stopJob();
                    return;
                }
                unlisteners.push(stopJob);

                const stopItem = await mod.listen('automation-item-updated', (event) => {
                    if (!active) return;
                    const raw = event?.payload;
                    if (!raw || typeof raw !== 'object') return;
                    const payload = snakeToCamel(raw);
                    const updatedItem = payload.item && typeof payload.item === 'object'
                        ? payload.item
                        : (payload.accountId != null ? payload : null);

                    if (updatedItem && updatedItem.accountId != null) {
                        setJob((prev) => {
                            if (!prev) return prev;
                            if (payload.jobId && prev.jobId && payload.jobId !== prev.jobId) {
                                return prev;
                            }
                            const prevItems = Array.isArray(prev.items) ? prev.items : [];
                            const idx = prevItems.findIndex(it => it.accountId === updatedItem.accountId);
                            const nextItems = idx >= 0
                                ? prevItems.map((it, i) => (i === idx ? { ...it, ...updatedItem } : it))
                                : [...prevItems, updatedItem];
                            const counts = recomputeCounts(nextItems);
                            return {
                                ...prev,
                                ...counts,
                                items: nextItems,
                            };
                        });
                    }

                    if (payload.probe && typeof payload.probe === 'object') {
                        onProbeUpdatedRef.current?.(payload.probe);
                    }
                    if (payload.account) {
                        onAccountSyncedRef.current?.(payload.account);
                    } else if (payload.statusSynced) {
                        onAccountSyncedRef.current?.(null);
                    }
                    const nextStatus = updatedItem?.status;
                    if (
                        payload.probe?.browserLoginStatus
                        || payload.browserStateChanged
                        || (nextStatus && LOGIN_STATE_TOUCHING_STATUSES.has(nextStatus))
                    ) {
                        onBrowserStateChangedRef.current?.();
                    }
                });
                if (!active) {
                    stopItem();
                    return;
                }
                unlisteners.push(stopItem);

                const stopHuman = await mod.listen('automation-human-required', (event) => {
                    if (!active) return;
                    const raw = event?.payload;
                    if (!raw || typeof raw !== 'object') return;
                    const payload = snakeToCamel(raw);
                    const email = payload.email || payload.item?.email || `账号 #${payload.accountId ?? ''}`;
                    const reason = payload.humanReason || payload.reason || payload.item?.humanReason;
                    const reasonLabel = formatAutomationHumanReason(reason);
                    onNotifyRef.current?.(
                        `${email} 需要人工验证：${reasonLabel}，完成后系统将自动扫描继续`,
                        'warning',
                    );
                });
                if (!active) {
                    stopHuman();
                    return;
                }
                unlisteners.push(stopHuman);
            } catch {
                // 非 Tauri 环境或事件模块不可用时静默降级
            }
        })();

        return () => {
            active = false;
            while (unlisteners.length > 0) {
                const fn = unlisteners.pop();
                if (typeof fn === 'function') {
                    try {
                        fn();
                    } catch {
                        // ignore
                    }
                }
            }
        };
    }, [enabled]);

    const startJob = useCallback(async (request) => {
        if (typeof api?.startAutomationJob !== 'function') {
            return { success: false, message: '当前环境不支持浏览器自动化' };
        }
        const res = await api.startAutomationJob(request);
        if (res?.success && res.data) {
            setJob(res.data);
        } else if (res?.message) {
            onNotifyRef.current?.(res.message, 'error');
        }
        return res;
    }, []);

    const pauseJob = useCallback(async () => {
        const res = await api.pauseAutomationJob?.();
        if (res?.success) {
            if (res.data) setJob(res.data);
            onNotifyRef.current?.('已暂停自动化调度（运行中窗口将完成当前步骤）', 'info');
        } else if (res?.message) {
            onNotifyRef.current?.(res.message, 'error');
        }
        return res;
    }, []);

    const resumeJob = useCallback(async () => {
        const res = await api.resumeAutomationJob?.();
        if (res?.success) {
            if (res.data) setJob(res.data);
            onNotifyRef.current?.('已恢复自动化任务执行');
        } else if (res?.message) {
            onNotifyRef.current?.(res.message, 'error');
        }
        return res;
    }, []);

    const stopJob = useCallback(async () => {
        const res = await api.stopAutomationJob?.();
        if (res?.success) {
            if (res.data) setJob(res.data);
            onNotifyRef.current?.('已发送停止指令，正在收尾当前自动化任务', 'info');
        } else if (res?.message) {
            onNotifyRef.current?.(res.message, 'error');
        }
        return res;
    }, []);

    const focusWindow = useCallback(async (accountId) => {
        const res = await api.focusAutomationWindow?.(accountId);
        if (!res?.success || res.data === false) {
            onNotifyRef.current?.(res?.message || '未能聚焦到对应浏览器窗口，可能已被手动关闭', 'warning');
        }
        return res;
    }, []);

    const scanResumeItem = useCallback(async (accountId) => {
        const res = await api.scanResumeAutomationItem?.(accountId);
        if (res?.success && res.data !== false) {
            onNotifyRef.current?.('已触发立即扫描，正在检查验证状态并接续…', 'info');
        } else {
            onNotifyRef.current?.(res?.message || '触发扫描继续失败', 'error');
        }
        return res;
    }, []);

    const skipItem = useCallback(async (accountId) => {
        const res = await api.skipAutomationItem?.(accountId);
        if (res?.success && res.data !== false) {
            onNotifyRef.current?.('已跳过该账号');
        } else {
            onNotifyRef.current?.(res?.message || '跳过账号失败', 'error');
        }
        return res;
    }, []);

    const applyLocalSettings = useCallback((nextSettings) => {
        if (!nextSettings || typeof nextSettings !== 'object') return;
        setSettings(prev => ({
            ...DEFAULT_AUTOMATION_SETTINGS,
            ...(prev || {}),
            ...nextSettings,
        }));
    }, []);

    const updateSettings = useCallback(async (input) => {
        const res = await api.saveAutomationSettings?.(input);
        if (res?.success && res.data) {
            setSettings({ ...DEFAULT_AUTOMATION_SETTINGS, ...res.data });
        }
        return res;
    }, []);

    const isRunning = Boolean(job && ACTIVE_JOB_STATUSES.has(job.status));
    const isPaused = Boolean(job && job.status === 'paused');

    const waitingHumanItems = useMemo(() => {
        if (!Array.isArray(job?.items)) return [];
        return job.items.filter(it => it?.status === 'waiting_human');
    }, [job?.items]);

    const itemsByAccountId = useMemo(() => {
        const map = {};
        if (Array.isArray(job?.items)) {
            for (const item of job.items) {
                if (item && item.accountId != null) {
                    map[item.accountId] = item;
                }
            }
        }
        return map;
    }, [job?.items]);

    return {
        job,
        settings,
        loading,
        isRunning,
        isPaused,
        waitingHumanItems,
        itemsByAccountId,
        startJob,
        pauseJob,
        resumeJob,
        stopJob,
        focusWindow,
        scanResumeItem,
        skipItem,
        applyLocalSettings,
        updateSettings,
        refreshState,
        refreshSettings,
    };
}
