import { getCurrentWindow } from '@tauri-apps/api/window';
import { isTauriRuntime } from '../utils/tauriRuntime';

// WebView2 最小化后仍可能报告 visible。仅在有展示订阅时共享一份原生状态。
const subscribers = new Set();
let visible = false;
let stop;

export function isWindowVisible() {
    return visible && document.visibilityState !== 'hidden';
}

function publish(next) {
    if (visible === next) return;
    visible = next;
    for (const notify of subscribers) notify(next);
}

function observe() {
    let disposed = false;
    let epoch = 0; // 只有窗口事件改变恢复许可，定时重试不撤销同一状态下的慢回包。
    let revision = 0; // 查询轮次；仅最新轮可以续排定时器。
    let confirmed = 0; // 已采纳的最新明确判定。
    let reviewTimer;
    let lastStart = -Infinity;
    let waitMs = 1500;
    // IPC 不可取消。只统计最近 3 秒尚未完成的轮次来限速，不永久占用名额。
    const leases = new Map();
    let fallback;
    const cleanups = [];
    let win;
    try {
        if (isTauriRuntime()) win = getCurrentWindow();
    } catch { /* 非完整桌面环境使用文档状态 */ }

    async function check() {
        if (disposed) return;
        const id = ++revision;
        const startedEpoch = epoch;
        clearTimeout(reviewTimer);
        reviewTimer = undefined;
        clearTimeout(fallback);
        if (document.visibilityState === 'hidden') {
            confirmed = id;
            return publish(false);
        }
        if (!win) return publish(true);
        lastStart = performance.now();
        for (const [round, expires] of leases) {
            if (expires <= lastStart) leases.delete(round);
        }
        leases.set(id, lastStart + 3000);

        // 无事件时允许慢 IPC 退避；超时不改变展示状态，也不无限延长重试。
        fallback = setTimeout(() => {
            if (id !== revision) return;
            waitMs = Math.min(waitMs * 2, 3000);
            check();
        }, waitMs);
        function decide(next) {
            if (disposed || id <= confirmed) return;
            // 连续 resize 可能快于 IPC；隐藏证据仍可暂停，但旧事件前的可见不能恢复。
            if (next && (startedEpoch !== epoch || document.visibilityState === 'hidden')) return;
            confirmed = id;
            if (id === revision) {
                waitMs = 1500;
                clearTimeout(fallback);
                fallback = setTimeout(check, 3000);
            }
            publish(next);
        }
        async function probe(method, hiddenValue) {
            let value;
            try {
                value = await win[method]();
            } catch {
                return undefined;
            }
            if (value === hiddenValue) decide(false);
            return value;
        }
        const [minimized, shown] = await Promise.all([
            probe('isMinimized', true),
            probe('isVisible', false),
        ]);
        leases.delete(id);
        if (minimized === false && shown === true) decide(true);
    }

    function changed() {
        if (disposed) return;
        epoch++;
        if (reviewTimer !== undefined || document.visibilityState === 'hidden') return;
        // 固定合并窗口，不随事件续期。积压时每秒最多补一轮，不等旧 Promise 释放。
        reviewTimer = setTimeout(() => {
            const gap = leases.size >= 3 ? 1000 : leases.has(revision) ? 250 : 0;
            const left = gap - (performance.now() - lastStart);
            if (left > 0) reviewTimer = setTimeout(check, left);
            else check();
        }, 80);
    }
    function documentChanged() {
        if (win && document.visibilityState !== 'hidden') return changed();
        epoch++;
        check();
    }
    async function listen(register) {
        try {
            const unlisten = await register();
            if (disposed) await unlisten();
            else cleanups.push(unlisten);
        } catch { /* 注册失败仍有低频查询兜底 */ }
    }
    document.addEventListener('visibilitychange', documentChanged);
    if (win) {
        listen(() => win.onResized(changed));
        listen(() => win.onFocusChanged(changed));
        listen(() => win.listen('main-window-visibility-changed', changed));
        window.addEventListener('focus', changed);
        window.addEventListener('blur', changed);
        window.addEventListener('resize', changed);
    }
    check();
    return () => {
        disposed = true;
        revision++;
        leases.clear();
        clearTimeout(reviewTimer);
        clearTimeout(fallback);
        document.removeEventListener('visibilitychange', documentChanged);
        window.removeEventListener('focus', changed);
        window.removeEventListener('blur', changed);
        window.removeEventListener('resize', changed);
        for (const unlisten of cleanups) Promise.resolve().then(unlisten).catch(() => {});
    };
}

// 只通知切换；订阅者挂载后自行读取当前状态，避免初次读取与恢复重复。
export function subscribeVisibility(notify) {
    if (!subscribers.size) stop = observe();
    subscribers.add(notify);
    return () => {
        if (!subscribers.delete(notify) || subscribers.size) return;
        stop();
        visible = false;
    };
}
