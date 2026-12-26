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
const FINAL_ITEM_STATUSES = new Set(['succeeded', 'failed', 'skipped', 'cancelled']);
const RUNNING_ITEM_STATUSES = new Set([
    'preparing',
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

function remember(set, key, limit) {
    if (set.has(key)) return false;
    set.add(key);
    if (set.size > limit) set.delete(set.values().next().value);
    return true;
}

function regresses(before, after) {
    return before && before !== after && (FINAL_ITEM_STATUSES.has(before) || after === 'pending');
}

function matchesItem(before, after) {
    return before.status === after.status && (before.finishedAt ?? null) === (after.finishedAt ?? null);
}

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

    // IPC 回包和事件可能落在同一次 React 批处理内，不能拿上一次渲染值做版本判断。
    const current = useRef(null);
    const retired = useRef(new Set());
    const orphan = useRef(null);
    const synced = useRef(new Map());
    const starting = useRef(false);
    const pull = useRef(null);
    const refreshState = useCallback(async () => pull.current?.() ?? null, []);

    // 跨任务、缺事件或版本有缺口时只重读本地权威数据，绝不回放旧账号值。
    // App 的 null 回调同时刷新账号和探针版本；这里只保留有界的去重键。
    const recentFinals = useRef(new Set());
    const reloadTimer = useRef(null);
    const scheduleReload = useCallback(() => {
        if (reloadTimer.current != null || !pull.current) return;
        reloadTimer.current = setTimeout(() => {
            reloadTimer.current = null;
            onAccountSyncedRef.current?.(null);
            onBrowserStateChangedRef.current?.();
        }, 100);
    }, []);
    const compensate = useCallback((jobId, item) => {
        if (FINAL_ITEM_STATUSES.has(item.status) && remember(recentFinals.current, `${jobId}:${item.accountId}`, 4096)) {
            scheduleReload();
        }
    }, [scheduleReload]);

    // 从已接纳的状态派生提醒。人工事件仅用于唤醒补拉，不直接弹窗。
    const publish = useCallback((snapshot) => {
        const prev = current.current;
        current.current = snapshot;
        setJob(snapshot);
        if (!ACTIVE_JOB_STATUSES.has(snapshot.status) || !snapshot.waitingHuman) return;
        const waiting = new Set(prev?.jobId === snapshot.jobId
            ? prev.items?.filter(it => it.status === 'waiting_human').map(it => it.accountId) : []);
        for (const it of snapshot.items ?? []) {
            if (it.status !== 'waiting_human' || waiting.has(it.accountId)) continue;
            const email = it.email || `账号 #${it.accountId}`;
            const reason = formatAutomationHumanReason(it.humanReason);
            onNotifyRef.current?.(`${email} 需要人工验证：${reason}，完成后系统将自动扫描继续`, 'warning');
        }
    }, []);

    // 完整快照不含 probe/account。终态事件即使晚于整包，也需要按账号补交一次。
    const syncItem = useCallback((payload, item) => {
        const { accountId, status } = item;
        const last = synced.current.get(accountId);
        if (last?.final || last?.revision >= payload.revision) return;
        synced.current.set(accountId, {
            revision: payload.revision,
            final: FINAL_ITEM_STATUSES.has(status),
        });
        if (FINAL_ITEM_STATUSES.has(status)) {
            if (payload.account || payload.statusSynced) remember(recentFinals.current, `${payload.jobId}:${accountId}`, 4096);
            else compensate(payload.jobId, item);
        }
        if (payload.probe) onProbeUpdatedRef.current?.(payload.probe);
        if (payload.account || payload.statusSynced) onAccountSyncedRef.current?.(payload.account ?? null);
        if (payload.probe?.browserLoginStatus || payload.browserStateChanged || LOGIN_STATE_TOUCHING_STATUSES.has(status)) {
            onBrowserStateChangedRef.current?.();
        }
    }, [compensate]);

    const acceptSnapshot = useCallback((next, source, base) => {
        const prev = current.current;
        if (!next?.jobId || retired.current.has(next.jobId)) return;
        const same = prev?.jobId === next.jobId;
        const pending = orphan.current;
        const versioned = Number.isFinite(next.revision);
        if (same && !ACTIVE_JOB_STATUSES.has(prev.status) && next.status !== prev.status) return;
        if (Number.isFinite(prev?.revision) && (!versioned || next.revision < prev.revision)) return;
        if (Number.isFinite(pending?.revision) && (!versioned || next.revision < pending.revision)) return;
        if (!versioned) {
            if (source !== 'event' && prev !== base) return;
            if (same) {
                if (source === 'get' && pending?.jobId !== next.jobId) orphan.current = null;
                if (source === 'start' || !ACTIVE_JOB_STATUSES.has(prev.status)) return;
                if (prev.status === 'stopping' && ['running', 'paused'].includes(next.status)) return;
                const before = new Map(prev.items?.map(it => [it.accountId, it.status]));
                if (next.items?.some(it => regresses(before.get(it.accountId), it.status))) return;
            } else if (prev) {
                const delta = Date.parse(next.startedAt) - Date.parse(prev.startedAt);
                if (delta < 0) return;
                // 旧事件没有可比较的时间，先由最新 get 确认归属。
                if (source === 'event' && !(delta > 0)) {
                    refreshState();
                    return;
                }
            }
        }
        if (!same) {
            if (prev) {
                remember(retired.current, prev.jobId, 128);
                if (ACTIVE_JOB_STATUSES.has(prev.status)) scheduleReload();
            }
            synced.current.clear();
        }
        if (!pending || pending.jobId === next.jobId || versioned || source === 'get') orphan.current = null;
        const buffered = pending?.jobId === next.jobId ? pending.events : null;
        let items = next.items;
        if (items && buffered && !versioned && ACTIVE_JOB_STATUSES.has(next.status)) {
            items = items.map(it => {
                const update = buffered.get(it.accountId);
                return update && regresses(update.status, it.status) ? { ...it, ...update } : it;
            });
        }
        const snapshot = items ? { ...next, items, ...recomputeCounts(items) } : next;
        publish(snapshot);
        for (const it of items ?? []) {
            if (!FINAL_ITEM_STATUSES.has(it.status)) continue;
            const last = synced.current.get(it.accountId);
            if (last?.final || last?.reloaded) continue;
            compensate(snapshot.jobId, it);
            synced.current.set(it.accountId, { ...last, reloaded: true });
        }
        return snapshot;
    }, [refreshState, publish, compensate, scheduleReload]);

    const acceptItem = useCallback((payload) => {
        const { jobId, revision } = payload;
        const item = payload.item ?? {
            accountId: payload.accountId, status: payload.status, email: payload.email,
            step: payload.step, message: payload.message, humanReason: payload.humanReason,
            startedAt: payload.startedAt, finishedAt: payload.finishedAt,
        };
        if (!jobId || item.accountId == null) return;
        if (retired.current.has(jobId)) return compensate(jobId, item);
        const prev = current.current;
        const versioned = Number.isFinite(revision);
        const index = prev?.jobId === jobId ? prev.items?.findIndex(it => it.accountId === item.accountId) : -1;
        const before = prev?.items?.[index];
        const pending = orphan.current;
        if (Number.isFinite(pending?.revision) && pending.jobId !== jobId && (!versioned || revision <= pending.revision)) {
            return compensate(jobId, item);
        }
        if (Number.isFinite(prev?.revision) && !versioned) return compensate(jobId, item);
        if (revision <= prev?.revision || (prev?.jobId === jobId && !ACTIVE_JOB_STATUSES.has(prev.status))) {
            if (before && FINAL_ITEM_STATUSES.has(item.status) && matchesItem(before, item)) syncItem(payload, item);
            else compensate(jobId, item);
            return;
        }
        // 缺口先独立补偿副作用。新版只记水位，旧版只留合并初态所需的任务项。
        if (!before || versioned && (revision !== prev.revision + 1 || pending)) {
            if (FINAL_ITEM_STATUSES.has(item.status)) compensate(jobId, item);
            else if (payload.account || payload.probe || payload.statusSynced || payload.browserStateChanged) scheduleReload();
            if (pending?.jobId !== jobId) orphan.current = { jobId, revision, events: new Map() };
            const buffer = orphan.current;
            if (versioned) buffer.revision = Math.max(revision, buffer.revision ?? revision);
            else {
                const old = buffer.events.get(item.accountId);
                if (!old || !regresses(old.status, item.status)) buffer.events.set(item.accountId, item);
            }
            refreshState();
            return;
        }
        if (regresses(before.status, item.status)) return;
        const items = prev.items.slice();
        items[index] = { ...before, ...item };
        const snapshot = { ...prev, revision, items, ...recomputeCounts(items) };
        publish(snapshot);
        syncItem(payload, item);
    }, [refreshState, syncItem, publish, compensate, scheduleReload]);

    const settingsRequest = useRef(0);
    const refreshSettings = useCallback(async () => {
        if (typeof api?.getAutomationSettings !== 'function') return null;
        const id = ++settingsRequest.current;
        const res = await api.getAutomationSettings();
        if (id === settingsRequest.current && res?.success && res.data) {
            const merged = { ...DEFAULT_AUTOMATION_SETTINGS, ...res.data };
            setSettings(merged);
            return merged;
        }
        return null;
    }, []);

    // 同一挂载周期最多一个在途读取和一个合并的尾随读取。超时释放队列，迟到回包不再消费。
    useEffect(() => {
        if (!enabled) {
            setLoading(false);
            return undefined;
        }
        let active = true;
        let inFlight = null;
        let queued = null;
        let retry = false;
        let lastRead = 0;
        let timer;
        let release;
        const wait = ms => new Promise(resolve => {
            release = resolve;
            timer = setTimeout(resolve, ms);
        });
        const read = async () => {
            const base = current.current;
            const pending = orphan.current;
            lastRead = Date.now();
            try {
                const res = await Promise.race([wait(4500), Promise.resolve().then(() => api.getAutomationJobState())]);
                if (!active) return null;
                retry = !res?.success;
                if (retry || res.data == null) return null;
                const snapshot = res.data;
                if (!snapshot.jobId || !snapshot.status || !Array.isArray(snapshot.items)) {
                    retry = true;
                    return null;
                }
                if (!Number.isFinite(snapshot.revision) && pending !== orphan.current) return null;
                return acceptSnapshot(snapshot, 'get', base) ?? null;
            } catch {
                retry = true;
                return null;
            } finally {
                clearTimeout(timer);
                inFlight = null;
            }
        };
        const request = () => {
            if (!active || typeof api.getAutomationJobState !== 'function') return null;
            if (!queued) {
                queued = Promise.resolve(inFlight).then(async () => {
                    const delay = lastRead + 300 - Date.now();
                    if (active && delay > 0) await wait(delay);
                    queued = null;
                    if (!active) return null;
                    inFlight = read();
                    return inFlight;
                });
            }
            return queued;
        };
        pull.current = request;
        const wake = () => { if (!document.hidden) request(); };
        const interval = setInterval(() => {
            if (!inFlight && (retry || starting.current || orphan.current || ACTIVE_JOB_STATUSES.has(current.current?.status))) wake();
        }, 2000);
        window.addEventListener('focus', wake);
        document.addEventListener('visibilitychange', wake);
        setLoading(true);
        Promise.allSettled([refreshSettings(), request()]).finally(() => {
            if (active) setLoading(false);
        });
        return () => {
            active = false;
            pull.current = null;
            clearTimeout(reloadTimer.current);
            reloadTimer.current = null;
            settingsRequest.current += 1;
            clearTimeout(timer);
            release?.();
            clearInterval(interval);
            window.removeEventListener('focus', wake);
            document.removeEventListener('visibilitychange', wake);
        };
    }, [enabled, refreshSettings, acceptSnapshot]);

    // 订阅 Tauri 后端 3 个自动化实时事件（AgentView 同款安全挂载/卸载模式）
    useEffect(() => {
        if (!enabled || !isTauriRuntime()) return undefined;
        let active = true;
        const unlisteners = [];

        // 每项独立退避重试两次，不重订已经成功的监听；耗尽后由轮询兜底。
        const subscribe = async (name, receive, attempt = 0) => {
            try {
                const mod = await import('@tauri-apps/api/event');
                if (!active) return;
                const stop = await mod.listen(name, ({ payload }) => {
                    if (active && payload && typeof payload === 'object') receive(snakeToCamel(payload));
                });
                if (!active) return await stop();
                unlisteners.push(stop);
                refreshState();
            } catch {
                if (!active) return;
                if (attempt >= 2) return refreshState();
                const timer = setTimeout(() => subscribe(name, receive, attempt + 1), 500 * 3 ** attempt);
                unlisteners.push(() => clearTimeout(timer));
            }
        };
        subscribe('automation-job-updated', payload => acceptSnapshot(payload.job ?? payload, 'event'));
        subscribe('automation-item-updated', acceptItem);
        subscribe('automation-human-required', ({ jobId }) => {
            if (retired.current.has(jobId)) return;
            if (current.current?.jobId !== jobId || ACTIVE_JOB_STATUSES.has(current.current?.status)) refreshState();
        });

        return () => {
            active = false;
            while (unlisteners.length > 0) {
                const fn = unlisteners.pop();
                if (typeof fn === 'function') {
                    try {
                        Promise.resolve(fn()).catch(() => {});
                    } catch {
                        // ignore
                    }
                }
            }
        };
    }, [enabled, acceptSnapshot, acceptItem, refreshState]);

    const startJob = useCallback(async (request) => {
        if (typeof api?.startAutomationJob !== 'function') {
            return { success: false, message: '当前环境不支持浏览器自动化' };
        }
        const base = current.current;
        if (starting.current || ACTIVE_JOB_STATUSES.has(base?.status)) {
            const message = '自动化任务正在启动或执行中';
            onNotifyRef.current?.(message, 'warning');
            return { success: false, message };
        }
        starting.current = true;
        try {
            const res = await api.startAutomationJob(request);
            if (res?.success) acceptSnapshot(res.data, 'start', base);
            else if (res?.message) onNotifyRef.current?.(res.message, 'error');
            return res;
        } finally {
            starting.current = false;
            refreshState();
        }
    }, [acceptSnapshot, refreshState]);

    const control = useCallback(async (invoke, expected, message, level) => {
        const base = current.current;
        const res = await invoke();
        if (!base || current.current?.jobId !== base.jobId || !ACTIVE_JOB_STATUSES.has(current.current.status)) return res;
        if (res?.success) {
            if (res.data?.jobId !== base.jobId) return res;
            const accepted = acceptSnapshot(res.data, 'control', base);
            if (accepted?.status === expected) onNotifyRef.current?.(message, level);
        } else if (res?.message) {
            onNotifyRef.current?.(res.message, 'error');
        }
        return res;
    }, [acceptSnapshot]);
    const pauseJob = useCallback(() => control(() => api.pauseAutomationJob?.(), 'paused',
        '已暂停自动化调度（运行中窗口将完成当前步骤）', 'info'), [control]);
    const resumeJob = useCallback(() => control(() => api.resumeAutomationJob?.(), 'running',
        '已恢复自动化任务执行'), [control]);
    const stopJob = useCallback(() => control(() => api.stopAutomationJob?.(), 'stopping',
        '已发送停止指令，正在收尾当前自动化任务', 'info'), [control]);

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
