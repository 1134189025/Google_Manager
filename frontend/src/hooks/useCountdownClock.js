import { useCallback, useSyncExternalStore } from 'react';

import { isWindowVisible, subscribeVisibility } from './windowVisibility';

let unsubscribeVisibility;
// 仅负责展示。整秒与各短信截止时间可能不同相，共用一个最近变更点的定时器。
const listeners = new Set();
let timer;
let displayTime = Date.now();

// 隐藏时即使父层因其他业务重绘，也不从墙钟读取新的倒计时快照。
function clockTime() {
    if (!listeners.size || isWindowVisible()) displayTime = Date.now();
    return displayTime;
}

function secondsUntil(deadline, now) {
    return Math.max(0, Math.ceil((deadline - now) / 1000));
}

function nextChange(deadline, now) {
    if (deadline == null) return now + 1000 - now % 1000;
    const left = secondsUntil(deadline, now);
    return left > 0 ? deadline - (left - 1) * 1000 : Infinity;
}

function schedule() {
    clearTimeout(timer);
    if (!isWindowVisible()) return;
    let earliest = Infinity;
    for (const item of listeners) earliest = Math.min(earliest, item.nextAt);
    if (Number.isFinite(earliest)) {
        timer = setTimeout(tick, Math.max(0, earliest - Date.now()));
    }
}

function tick(event) {
    if (isWindowVisible()) {
        const now = Date.now();
        for (const item of listeners) {
            // 焦点/可见性变化时即使墙钟回拨也要重新校准。
            if (!event && item.nextAt > now && item.nextAt <= now + 1000) continue;
            if (!event && item.nextAt === Infinity) continue;
            item.nextAt = nextChange(item.deadline, now);
            item.notify();
        }
    }
    schedule();
}

function subscribe(notify, deadline) {
    const item = { notify, deadline, nextAt: nextChange(deadline, Date.now()) };
    listeners.add(item);
    if (listeners.size === 1) {
        unsubscribeVisibility = subscribeVisibility(tick);
        window.addEventListener('focus', tick);
    }
    schedule();
    return () => {
        listeners.delete(item);
        schedule();
        if (listeners.size) return;
        unsubscribeVisibility();
        window.removeEventListener('focus', tick);
    };
}

export function subscribeClock(notify) {
    return subscribe(notify);
}

const idle = () => () => {};
const zero = () => 0;
const currentSecond = () => Math.floor(clockTime() / 1000);

export function useCountdownClock(enabled = true) {
    return useSyncExternalStore(enabled ? subscribeClock : idle, enabled ? currentSecond : zero, zero);
}

// 短信有效期以毫秒为准，不将请求完成时刻截到上一整秒。
export function useSecondsUntil(deadline) {
    const subscribeUntil = useCallback(notify => subscribe(notify, deadline), [deadline]);
    const remaining = () => secondsUntil(deadline, clockTime());
    const enabled = Number.isFinite(deadline) && deadline > 0;
    return useSyncExternalStore(enabled ? subscribeUntil : idle, enabled ? remaining : zero, zero);
}
