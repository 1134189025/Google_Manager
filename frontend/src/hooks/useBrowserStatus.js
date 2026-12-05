import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

/**
 * 账号独立浏览器的配置目录状态轮询
 *
 * - 只查当前页账号（一次批量请求），默认 3 秒一轮
 * - 页面隐藏时暂停，恢复可见时立即刷新一次
 * - 状态表以原始邮箱为键：none / created / running
 */
const DEFAULT_INTERVAL_MS = 3000;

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
    const [statuses, setStatuses] = useState({});

    const emailsKey = useMemo(
        () => (accounts || []).map(account => account?.email).filter(Boolean).join('\n'),
        [accounts]
    );

    const emailsRef = useRef([]);
    const fetcherRef = useRef(getBrowserStatuses);
    const enabledRef = useRef(Boolean(enabled));
    const requestIdRef = useRef(0);
    const inFlightRef = useRef(false);
    const visibleRef = useRef(typeof document === 'undefined' ? true : document.visibilityState !== 'hidden');
    const mountedRef = useRef(true);
    const lastEmailsKeyRef = useRef(emailsKey);

    emailsRef.current = emailsKey ? emailsKey.split('\n') : [];
    fetcherRef.current = getBrowserStatuses;
    enabledRef.current = Boolean(enabled);

    /** 立即查询一次；较新的请求会让较早的响应作废 */
    const refresh = useCallback(async () => {
        if (!enabledRef.current) return null;
        const emails = emailsRef.current;
        const fetcher = fetcherRef.current;
        if (emails.length === 0 || typeof fetcher !== 'function') return null;

        const requestId = ++requestIdRef.current;
        inFlightRef.current = true;
        try {
            const result = await fetcher(emails);
            if (!mountedRef.current || !enabledRef.current || requestId !== requestIdRef.current) return null;
            if (result?.success && result.data) {
                setStatuses(prev => (sameStatuses(prev, result.data) ? prev : result.data));
            }
            return result?.data ?? null;
        } catch (error) {
            console.error('查询浏览器状态失败:', error);
            return null;
        } finally {
            if (requestId === requestIdRef.current) inFlightRef.current = false;
        }
    }, []);

    // 当前页或启用状态变化：先作废上一轮在途请求，再按可见性决定立即刷新或清空旧页状态
    useEffect(() => {
        const emailsChanged = lastEmailsKeyRef.current !== emailsKey;
        lastEmailsKeyRef.current = emailsKey;

        requestIdRef.current += 1;
        inFlightRef.current = false;

        if (!enabled || !emailsKey) {
            setStatuses(prev => (Object.keys(prev).length === 0 ? prev : {}));
            return undefined;
        }

        if (visibleRef.current) {
            refresh();
        } else if (emailsChanged) {
            setStatuses(prev => (Object.keys(prev).length === 0 ? prev : {}));
        }

        const timer = setInterval(() => {
            if (!visibleRef.current || inFlightRef.current) return;
            refresh();
        }, Number(intervalMs) > 0 ? Number(intervalMs) : DEFAULT_INTERVAL_MS);

        return () => clearInterval(timer);
    }, [enabled, emailsKey, intervalMs, refresh]);

    useEffect(() => {
        if (typeof document === 'undefined') return undefined;

        visibleRef.current = document.visibilityState !== 'hidden';
        const handleVisibilityChange = () => {
            visibleRef.current = document.visibilityState !== 'hidden';
            if (visibleRef.current) refresh();
        };

        document.addEventListener('visibilitychange', handleVisibilityChange);
        return () => document.removeEventListener('visibilitychange', handleVisibilityChange);
    }, [refresh]);

    useEffect(() => {
        mountedRef.current = true;
        return () => {
            mountedRef.current = false;
            requestIdRef.current += 1;
            inFlightRef.current = false;
        };
    }, []);

    return { browserStatuses: statuses, refresh };
};

export { DEFAULT_INTERVAL_MS };
export default useBrowserStatus;
