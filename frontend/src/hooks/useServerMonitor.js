import { useEffect, useRef } from 'react';
import api from '../services/api';
import { isWindowVisible, subscribeVisibility } from './windowVisibility';

const REFUSED_RETRY_MS = 5000;

// 返回 true 表示本轮待补名单已清空；false 表示中断，未探测的仍留在 probeLocks.autoQueue。
async function runBatch({ minutes, probeLocks, skip, canContinue, onSettled }) {
    probeLocks.batch = true;
    probeLocks.publish?.();
    let probed = false;
    let reload = false;
    let stopped = false;
    try {
        const list = await api.getServers();
        if (!list.success || !canContinue()) return false;
        const source = list.data;
        const enabled = source.filter(row => row.collectEnabled);
        // 名单在一轮内只减不增；停用后即使马上恢复，也等下个周期。
        const previous = probeLocks.autoQueue;
        const targets = enabled.filter(row => (previous ? previous.has(row.id) : !skip?.has(row.id)));
        const queue = new Set(targets.map(row => row.id));
        probeLocks.autoQueue = queue;

        const probe = async target => {
            let res;
            probeLocks.running.add(target.id);
            probeLocks.publish?.();
            try {
                res = await api.probeServer(target.id, source, minutes);
                if (res.success && res.data) {
                    probed = true;
                    probeLocks.applyProbe?.(res.data);
                } else if (res.message?.startsWith('HOST_KEY_CHANGED:')) {
                    // 指纹失配已写入节点状态，但按协议不返回快照；整批只补读一次。
                    probed = reload = true;
                }
            } finally {
                probeLocks.running.delete(target.id);
                probeLocks.publish?.();
            }
            // 报错只影响这一台；空结果才是后端拒绝自动采集。
            if (!res.success || res.data) return;
            if (canContinue()) {
                const latest = await api.getServers();
                if (latest.success && !latest.data.some(row => row.id === target.id && row.collectEnabled)) return;
            }
            queue.add(target.id);
            stopped = true;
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
        return queue.size === 0;
    } finally {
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
        let unfinished = false;
        let skip = null;

        const arm = (delay = period) => {
            clearTimeout(timer);
            const now = Date.now();
            // 系统时钟回拨时，到期时间不能被推远。
            dueAt = Math.min(dueAt, now + period);
            timer = setTimeout(tick, Math.max(0, Math.min(delay, dueAt - now)));
        };
        const run = async () => {
            const startedAt = visibility;
            const canContinue = () => active && schedule.isActive()
                && startedAt === visibility && isWindowVisible();
            unfinished = !await runBatch({
                minutes: schedule.minutes,
                probeLocks,
                skip,
                canContinue,
                onSettled: () => settledRef.current?.(),
            }).catch(() => false);
            // 条件未变却没做完，是读取失败或后端拒绝，须隔一会儿再试以免空转。
            if (unfinished && canContinue()) arm(REFUSED_RETRY_MS);
            else probeLocks.onIdle?.();
        };
        const tick = () => {
            // 隐藏期间不续排，恢复可见时再判断是续采还是整轮重来。
            if (!active || !schedule.isActive() || !isWindowVisible()) return;
            const manual = probeLocks.manualDone;
            // 自动批次未结束时不能换名单，由 onIdle 再次进入。
            if (probeLocks.batch && !manual) return;
            if (Date.now() >= dueAt) {
                dueAt = Date.now() + period;
                unfinished = true;
                probeLocks.autoQueue = null;
                // 手动批次会继续往同一集合里添加，等它结束后只补剩下的。
                skip = manual;
            }
            arm();
            if (unfinished && !manual) void run();
        };
        probeLocks.onIdle = tick;
        // WebView2 在最小化、隐藏到托盘后仍可能报告文档可见。
        const unsubscribe = subscribeVisibility(visible => {
            visibility++;
            if (visible) arm(0);
        });
        arm();
        return () => {
            active = false;
            probeLocks.onIdle = null;
            clearTimeout(timer);
            unsubscribe();
        };
    }, [schedule, probeLocks]);
}
