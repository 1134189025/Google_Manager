import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { isWindowVisible, subscribeVisibility } from './windowVisibility';

/**
 * 账号独立浏览器的配置目录状态轮询
 *
 * - 只查当前页账号（一次批量请求），默认 3 秒一轮
 * - 页面隐藏时暂停，恢复可见时立即刷新一次
 * - 状态表以原始邮箱为键；缺项表示未知，不能推断配置不存在
 */
const DEFAULT_INTERVAL_MS = 3000;
const REQUEST_TIMEOUT_MS = 8000;
const EMPTY = Object.freeze({});
const VALID = new Set(['none', 'created', 'running', 'background']);

// 跨页批量操作也需要有时限的即时查询，不依赖当前页快照。
export async function queryBrowserStatuses(fetcher, emails) {
    let timer;
    try {
        const result = await Promise.race([
            fetcher(emails),
            new Promise(resolve => { timer = setTimeout(() => resolve(null), REQUEST_TIMEOUT_MS); }),
        ]);
        if (!result?.success || !result.data) return null;
        return Object.fromEntries(emails.flatMap(email => {
            const status = result.data[email];
            return VALID.has(status) ? [[email, status]] : [];
        }));
    } catch {
        return null;
    } finally {
        clearTimeout(timer);
    }
}

const sameStatuses = (a, b) => {
    const aKeys = Object.keys(a);
    if (aKeys.length !== Object.keys(b).length) return false;
    return aKeys.every(key => a[key] === b[key]);
};

const useBrowserStatus = ({
    accounts = [],
    getBrowserStatuses,
    intervalMs = DEFAULT_INTERVAL_MS,
    enabled = true,
} = {}) => {
    const [snapshot, setSnapshot] = useState(null);
    const key = useMemo(() => enabled && JSON.stringify(
        (accounts || []).filter(a => a?.email).map(a => [a.id, a.email]),
    ), [enabled, accounts]);
    const fetcherRef = useRef(getBrowserStatuses);
    fetcherRef.current = getBrowserStatuses;
    const refreshRef = useRef(null);
    const refresh = useCallback(async () => refreshRef.current?.() ?? null, []);

    useEffect(() => {
        setSnapshot(null);
        if (!key || key === '[]') return undefined;
        const emails = JSON.parse(key).map(([, email]) => email);
        const period = Number(intervalMs) > 0 ? Number(intervalMs) : DEFAULT_INTERVAL_MS;
        let requestId = 0;
        let inFlight = false;
        let expiry;
        let timer;
        let disposed = false;
        let queued;
        let lastStart = -Infinity;
        const read = async () => {
            if (disposed || !isWindowVisible()) return null;
            lastStart = performance.now();
            const id = ++requestId;
            inFlight = true;
            const result = await queryBrowserStatuses(fetcherRef.current, emails);
            if (id !== requestId) return null;
            inFlight = false;
            const statuses = result ?? EMPTY;
            setSnapshot(prev => prev?.key === key && sameStatuses(prev.statuses, statuses)
                ? prev : { key, statuses });
            // 连续手动刷新也不能无限延长上一次快照的有效期。
            clearTimeout(expiry);
            if (result) expiry = setTimeout(() => setSnapshot({ key, statuses: EMPTY }), period + REQUEST_TIMEOUT_MS);
            return result;
        };
        // 合并同轮刷新；显式操作后的刷新仍须使操作前已发出的查询失效。
        const enqueue = () => {
            if (!queued) queued = Promise.resolve().then(() => {
                queued = undefined;
                return read();
            });
            return queued;
        };
        const poll = () => {
            if (!inFlight && performance.now() - lastStart >= Math.min(250, period / 2)) enqueue();
        };
        const onVisibility = () => {
            requestId++;
            inFlight = false;
            clearInterval(timer);
            clearTimeout(expiry);
            setSnapshot(null);
            if (!isWindowVisible()) return;
            enqueue();
            timer = setInterval(poll, period);
        };
        refreshRef.current = enqueue;
        const unsubscribe = subscribeVisibility(onVisibility);
        onVisibility();
        window.addEventListener('focus', poll);
        return () => {
            disposed = true;
            requestId++;
            refreshRef.current = null;
            clearInterval(timer);
            clearTimeout(expiry);
            unsubscribe();
            window.removeEventListener('focus', poll);
        };
    }, [key, intervalMs]);

    const current = snapshot?.key === key ? snapshot : null;
    return {
        browserStatuses: current?.statuses ?? EMPTY,
        loading: Boolean(key && key !== '[]' && !current),
        refresh,
    };
};

export { DEFAULT_INTERVAL_MS };
export default useBrowserStatus;
