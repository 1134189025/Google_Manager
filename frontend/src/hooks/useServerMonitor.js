import { useEffect, useRef } from 'react';
import api from '../services/api';
import { isWindowVisible, subscribeVisibility } from './windowVisibility';

// 返回 false 表示本轮一台都没采到，窗口恢复可见时可以立即补采。
async function runBatch({ minutes, probeLocks, canContinue, onSettled }) {
    if (probeLocks.batch) return true;
    probeLocks.batch = true;
    probeLocks.publish?.();
    let probed = false;
    let reload = false;
    let stopped = false;
    try {
        const list = await api.getServers();
        if (!list.success || !canContinue()) return false;
        const source = list.data;
        const targets = source.filter(row => row.collectEnabled);
        if (!targets.length) return true;
        // 本批次的候选只减不增；暂停后即使马上恢复，也等下个周期。
        const queue = new Set(targets.map(row => row.id));
        probeLocks.autoQueue = queue;

        const probe = async target => {
            probeLocks.running.add(target.id);
            probeLocks.publish?.();
            try {
                const res = await api.probeServer(target.id, source, minutes);
                if (res.success && res.data) {
                    probed = true;
                    probeLocks.applyProbe?.(res.data);
                    return;
                }
                if (res.message?.startsWith('HOST_KEY_CHANGED:')) {
                    // 指纹失配已写入节点状态，但按协议不返回快照；整批只补读一次。
                    probed = reload = true;
                    return;
                }
            } finally {
                probeLocks.running.delete(target.id);
                probeLocks.publish?.();
            }
            if (!canContinue()) return;
            // 单台被删除、停用或更换主机时只跳过它；其余拒绝原因丢弃剩余队列。
            const latest = await api.getServers();
            const row = latest.success && latest.data.find(item => item.id === target.id);
            if (!latest.success || (row && row.collectEnabled
                && row.host === target.host && row.port === target.port)) stopped = true;
        };

        let cursor = 0;
        const worker = async () => {
            while (cursor < targets.length && !stopped && canContinue()) {
                const target = targets[cursor++];
                if (!queue.delete(target.id) || probeLocks.editing.has(target.id)
                    || probeLocks.running.has(target.id)) continue;
                await probe(target);
            }
        };
        await Promise.allSettled([worker(), worker()]);
        if (reload) await probeLocks.reload?.();
        return probed;
    } finally {
        probeLocks.autoQueue = null;
        probeLocks.batch = false;
        probeLocks.publish?.();
        if (probed) onSettled();
    }
}

// 服务器自动采集的唯一定时器，须挂在不随切页卸载的组件上。
export default function useServerMonitor({ schedule, probeLocks, onSettled }) {
    const settledRef = useRef(onSettled);
    settledRef.current = onSettled;

    useEffect(() => {
        if (!schedule?.minutes) return undefined;
        const period = schedule.minutes * 60 * 1000;
        let active = true;
        let visibility = 0;
        let timer;
        let dueAt = Date.now() + period;
        const arm = () => {
            clearTimeout(timer);
            // 系统时钟回拨时，等待也不超过一个周期。
            timer = setTimeout(tick, Math.min(period, Math.max(0, dueAt - Date.now())));
        };
        const tick = async () => {
            // 隐藏期间保留到期时间且不再续排，恢复可见时只补一次。
            if (!isWindowVisible()) return;
            dueAt = Date.now() + period;
            arm();
            const startedAt = visibility;
            const canContinue = () => active && schedule.isActive()
                && startedAt === visibility && isWindowVisible();
            if (!canContinue()) return;
            const done = await runBatch({
                minutes: schedule.minutes,
                probeLocks,
                canContinue,
                onSettled: () => settledRef.current?.(),
            }).catch(() => false);
            if (done || !active) return;
            dueAt = Date.now();
            // 等待期间窗口可能已经隐藏又恢复，不会再有可见通知。
            if (startedAt !== visibility && isWindowVisible()) arm();
        };
        // WebView2 在最小化、隐藏到托盘后仍可能报告文档可见。
        const unsubscribe = subscribeVisibility(visible => {
            visibility++;
            if (visible) arm();
        });
        arm();
        return () => {
            active = false;
            clearTimeout(timer);
            unsubscribe();
        };
    }, [schedule, probeLocks]);
}
