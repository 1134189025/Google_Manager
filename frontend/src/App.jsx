import React, { Suspense, lazy, useState, useEffect, useMemo, useRef, useCallback } from 'react';

// 导入服务和组件
import api from './services/api';
import TitleBar from './components/TitleBar';
import SideNav from './components/SideNav';
import HomeView from './components/HomeView';
import AccountListView from './components/AccountListView';
import ImportView from './components/ImportView';
import RecycleView from './components/RecycleView';
import RenewalsView from './components/RenewalsView';
import CardsView from './components/CardsView';
import DomainsView from './components/DomainsView';
import AiSubscriptionsView from './components/AiSubscriptionsView';
import ServersView, { createProbeLocks } from './components/ServersView';
import AgentView from './components/AgentView';
import EditModal from './components/EditModal';
import BrowserSettingsDialog from './components/BrowserSettingsDialog';
import SystemSettingsDialog, { useMonitorSettings } from './components/SystemSettingsDialog';
import CloseConfirmDialog from './components/CloseConfirmDialog';
import UpdateDialog from './components/UpdateDialog';
import { AutomationFloatingPill } from './components/AutomationCenterModal';
import { FluentIcon, LiquidGlassProvider, useLiquidGlass } from './components/glass';
import { isTauriRuntime } from './utils/tauriRuntime';

const TerminalView = lazy(() => import('./components/TerminalView'));
import useAppUpdater from './hooks/useAppUpdater';
import useBrowserStatus from './hooks/useBrowserStatus';
import useBrowserAutomation from './hooks/useBrowserAutomation';
import { getAutomationLocks } from './utils/automationState';
import { normalizePhoneNumber } from './utils/phoneUtils';
import { normalizeSmsUrlInput } from './utils/smsUtils';
import {
    joinMultiValueLines,
    normalizeMultiValueValue,
    splitDelimitedGroupNames,
    splitGroupNameValues,
    UNCATEGORIZED_FILTER_KEY,
} from './utils/multiValueField';
import { DEFAULT_USD_CNY_RATE } from './utils/renewalUtils';

const isTypingTarget = (target) => {
    if (!target || typeof target.tagName !== 'string') return false;
    const tag = target.tagName.toUpperCase();
    return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT' || target.isContentEditable;
};

// 只给读取设期限，不取消底层 IPC，也不重发写操作。
const readAccountsWithTimeout = async (request) => {
    let timer;
    try {
        return await Promise.race([
            request,
            new Promise((_, reject) => {
                timer = setTimeout(() => reject(new Error('读取账号超时')), 10000);
            }),
        ]);
    } finally {
        clearTimeout(timer);
    }
};

const THEME_STORAGE_KEY = 'gm.lg.theme';

const getSystemScheme = () => {
    if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
        try {
            return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
        } catch {
            return 'dark';
        }
    }
    return 'dark';
};

const readInitialThemeMode = () => {
    try {
        const raw = localStorage.getItem(THEME_STORAGE_KEY);
        if (raw !== null) {
            const parsed = JSON.parse(raw);
            if (parsed === 'light' || parsed === 'dark' || parsed === 'auto') {
                return parsed;
            }
        }
        const legacy = localStorage.getItem('darkMode');
        if (legacy !== null) {
            return JSON.parse(legacy) === false ? 'light' : 'dark';
        }
    } catch {
        // 忽略不可用或损坏的本地存储
    }
    // 暗黑优先：无记录时默认暗色模式
    return 'dark';
};

const applyDocumentTheme = (mode, scheme) => {
    if (typeof document === 'undefined') return;
    document.documentElement.dataset.theme = scheme;
    document.documentElement.dataset.scheme = scheme;
    document.documentElement.dataset.themePref = mode;
};

// 单独重挂任务监听，恢复数据库时保留窗口、更新器与已连接的终端。
const AutomationBridge = React.memo(function AutomationBridge({ publish, ...callbacks }) {
    const automation = useBrowserAutomation(callbacks);
    React.useLayoutEffect(() => { publish(automation); }, [automation, publish]);
    return null;
});

const AppShell = () => {
    const updater = useAppUpdater();
    const { navOpen, closeNav, scrolled, setScrolled } = useLiquidGlass();
    const scrollerRef = useRef(null);

    const [view, setView] = useState('home');
    const [accounts, setAccounts] = useState([]);
    // 库中全部未删除账号，与 accounts 同批读取；null 表示本次未能取得，不得用搜索结果代替。
    const [fullAccounts, setFullAccounts] = useState(null);
    const [allKnownAccountsById, setAllKnownAccountsById] = useState({});
    const [search, setSearch] = useState('');
    const [debouncedSearch, setDebouncedSearch] = useState('');
    const [groupFilter, setGroupFilter] = useState(null);
    const [notification, setNotification] = useState(null);
    const [loading, setLoading] = useState(false);
    // 回调捕获发起时的库代际；恢复备份后旧库的同号账号不再有效。
    const generationRef = useRef(0);
    const generation = generationRef.current;
    const isCurrent = useCallback(() => generation === generationRef.current, [generation]);
    // 顺延属于当前数据库，不随续费页卸载而取消；恢复备份后另起一组。
    const renewalWrites = useMemo(() => ({ pending: new Set(), page: null, isCurrent }), [isCurrent]);
    const [loadedSearch, setLoadedSearch] = useState(null);
    const accountsReady = loadedSearch !== null;
    const [accountsFailed, setAccountsFailed] = useState(false);
    const requestedSearchRef = useRef(null);
    const failedSearchRef = useRef(null);
    const [homeSummary, setHomeSummary] = useState(null);
    const [summaryFailed, setSummaryFailed] = useState(false);
    const summaryRequestRef = useRef(0);
    const [importing, setImporting] = useState(false);
    const notificationTimerRef = useRef(null);
    const latestLoadRequestIdRef = useRef(0);

    // 跨视图待消费的一次性动作（搜索聚焦 / 导出弹窗 / 回收站抽屉）
    const [pendingListAction, setPendingListAction] = useState(null);
    const listActionSeqRef = useRef(0);
    const [pendingRotateAccountRequest, setPendingRotateAccountRequest] = useState(null);
    const [automationModalOpen, setAutomationModalOpen] = useState(false);
    const [listFloatbarVisible, setListFloatbarVisible] = useState(false);

    // Modals state
    const [editingAccount, setEditingAccount] = useState(null);
    const [savingEdit, setSavingEdit] = useState(false);
    const savingEditRef = useRef(null);
    const importDraftRef = useRef(false);

    // Undo state
    const [deletedAccounts, setDeletedAccounts] = useState([]);
    const [accountCategories, setAccountCategories] = useState([]);
    const [workspaceOverview, setWorkspaceOverview] = useState(null);
    const [fxInfo, setFxInfo] = useState({
        rate: DEFAULT_USD_CNY_RATE,
        updatedAt: '',
        source: '默认参考汇率',
        isFallback: true,
        loading: false,
    });
    const [paymentCardsCache, setPaymentCardsCache] = useState([]);
    const [serversCache, setServersCache] = useState([]);
    const [terminalMounted, setTerminalMounted] = useState(false);
    const [agentMounted, setAgentMounted] = useState(false);
    const [pendingTerminalTarget, setPendingTerminalTarget] = useState(null);
    const terminalTargetSeqRef = useRef(0);
    const [agentSettingsVersion, setAgentSettingsVersion] = useState(0);
    const [agentReloadVersion, setAgentReloadVersion] = useState(0);
    const [probeVersion, setProbeVersion] = useState(0);
    const [homeAccountProbes, setHomeAccountProbes] = useState({});
    const activeSearchRef = useRef(debouncedSearch);
    activeSearchRef.current = debouncedSearch;
    const groupFilterRef = useRef(groupFilter);
    groupFilterRef.current = groupFilter;
    const accountCategoriesRef = useRef(accountCategories);
    accountCategoriesRef.current = accountCategories;

    const bumpProbeVersion = useCallback(() => {
        if (isCurrent()) setProbeVersion(v => v + 1);
    }, [isCurrent]);

    const updateHomeMembershipProbe = useCallback(probe => {
        if (!isCurrent() || probe?.accountId == null) return;
        setHomeAccountProbes(current => ({ ...current, [probe.accountId]: probe }));
    }, [isCurrent]);

    const probeRequestRef = useRef(0);
    const refreshHomeAccountProbes = useCallback(async () => {
        if (typeof api?.getAccountProbes !== 'function') return true;
        const id = ++probeRequestRef.current;
        try {
            const res = await api.getAccountProbes();
            if (id !== probeRequestRef.current) return true;
            if (res?.success && Array.isArray(res.data)) {
                const map = {};
                for (const item of res.data) {
                    if (item && item.accountId != null) map[item.accountId] = item;
                }
                setHomeAccountProbes(map);
                return true;
            }
            return res ? res.success !== false : true;
        } catch {
            // 测试 mock 未提供探针接口时静默跳过
            return false;
        }
    }, []);

    useEffect(() => {
        refreshHomeAccountProbes();
    }, [refreshHomeAccountProbes, probeVersion, accounts.length]);

    const overviewRequestId = useRef(0);
    const refreshOverview = useCallback(async () => {
        if (!isCurrent() || typeof api?.getWorkspaceOverview !== 'function') return true;
        const id = ++overviewRequestId.current;
        try {
            const res = await api.getWorkspaceOverview();
            if (!isCurrent()) return false;
            // 多笔顺延都会刷新概览，迟到的旧快照不能覆盖最新日期。
            if (id !== overviewRequestId.current) return true;
            if (res?.success && res.data) {
                setWorkspaceOverview(res.data);
                return true;
            }
            return res ? res.success !== false : true;
        } catch {
            // 测试 mock 未提供扩展接口时静默跳过
            return false;
        }
    }, [isCurrent]);

    const refreshAccountCategories = useCallback(async () => {
        if (typeof api?.getAccountCategories !== 'function') return [];
        try {
            const startedIn = generationRef.current;
            const res = await api.getAccountCategories();
            if (startedIn !== generationRef.current) return null;
            if (res?.success && Array.isArray(res.data)) {
                accountCategoriesRef.current = res.data;
                setAccountCategories(res.data);
                return res.data;
            }
            return null;
        } catch {
            // 测试 mock 未提供分类接口时静默跳过
            return null;
        }
    }, []);

    const refreshFxRate = useCallback(async (force = false) => {
        if (typeof api?.getUsdCnyRate !== 'function') return;
        setFxInfo(prev => ({ ...prev, loading: true }));
        try {
            const res = await api.getUsdCnyRate(force);
            if (res?.success && res.data && Number.isFinite(Number(res.data.rate))) {
                setFxInfo({
                    rate: Number(res.data.rate),
                    updatedAt: res.data.updatedAt || '',
                    source: res.data.source || '实时汇率',
                    isFallback: Boolean(res.data.isFallback),
                    loading: false,
                });
                return;
            }
        } catch {
            // 测试 mock 未提供或离线时静默回退
        }
        setFxInfo(prev => ({ ...prev, loading: false }));
    }, []);

    // 账号浏览器设置弹窗；首次打开浏览器时由列表页/首页等待其结果（是否已保存）
    const [browserSettingsDialog, setBrowserSettingsDialog] = useState({ isOpen: false, firstRun: false });
    const [browserStatusVersion, setBrowserStatusVersion] = useState(0);
    const [systemSettingsDialog, setSystemSettingsDialog] = useState({ isOpen: false, tab: 'ai' });
    const monitor = useMonitorSettings(view === 'servers' || systemSettingsDialog.isOpen, isCurrent);
    // 切页不释放已发出的探测占位，恢复数据库后不复用旧节点 ID。
    const probeLocks = useMemo(createProbeLocks, [generation]);
    const [closeDialogOpen, setCloseDialogOpen] = useState(false);
    const browserSettingsResolveRef = useRef(null);

    const openBrowserSettings = useCallback(({ firstRun = false } = {}) => new Promise(resolve => {
        if (!isCurrent()) return resolve(false);
        browserSettingsResolveRef.current?.(false);
        browserSettingsResolveRef.current = resolve;
        setBrowserSettingsDialog({ isOpen: true, firstRun });
    }), [isCurrent]);

    const closeBrowserSettings = useCallback((saved) => {
        setBrowserSettingsDialog({ isOpen: false, firstRun: false });
        browserSettingsResolveRef.current?.(saved === true);
        browserSettingsResolveRef.current = null;
    }, []);

    // 主题模式：支持 light / dark / auto，默认 dark，并同步旧键 darkMode 与 data-theme / data-scheme
    const [themeMode, setThemeMode] = useState(readInitialThemeMode);
    const [systemScheme, setSystemScheme] = useState(getSystemScheme);
    const resolvedScheme = themeMode === 'auto' ? systemScheme : themeMode;
    const darkMode = resolvedScheme === 'dark';

    useEffect(() => {
        applyDocumentTheme(themeMode, resolvedScheme);
        try {
            localStorage.setItem(THEME_STORAGE_KEY, JSON.stringify(themeMode));
            localStorage.setItem('darkMode', JSON.stringify(darkMode));
        } catch {
            // 忽略受限存储环境
        }
    }, [themeMode, resolvedScheme, darkMode]);

    useEffect(() => {
        if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return undefined;
        let mql;
        try {
            mql = window.matchMedia('(prefers-color-scheme: dark)');
        } catch {
            return undefined;
        }
        const onChange = (event) => setSystemScheme(event.matches ? 'dark' : 'light');
        mql.addEventListener?.('change', onChange);
        return () => mql.removeEventListener?.('change', onChange);
    }, []);

    const handleToggleDarkMode = useCallback(() => {
        const nextMode = darkMode ? 'light' : 'dark';
        applyDocumentTheme(nextMode, nextMode);
        setThemeMode(nextMode);
    }, [darkMode]);

    const handleChangeThemeMode = useCallback((nextMode) => {
        if (nextMode !== 'light' && nextMode !== 'dark' && nextMode !== 'auto') return;
        const nextScheme = nextMode === 'auto' ? getSystemScheme() : nextMode;
        applyDocumentTheme(nextMode, nextScheme);
        setThemeMode(nextMode);
    }, []);

    // 切换视图时重置滚动容器顶部并复位工具栏溶解态
    useEffect(() => {
        if (scrollerRef.current) {
            scrollerRef.current.scrollTop = 0;
        }
        setScrolled(false);
    }, [view, setScrolled]);

    const handleScrollerScroll = useCallback((e) => {
        setScrolled((e.currentTarget?.scrollTop || 0) > 4);
    }, [setScrolled]);

    useEffect(() => {
        return () => {
            if (notificationTimerRef.current) {
                clearTimeout(notificationTimerRef.current);
                notificationTimerRef.current = null;
            }
        };
    }, []);

    // 搜索防抖，避免每次按键都触发后端查询
    useEffect(() => {
        const timer = setTimeout(() => {
            setDebouncedSearch(search);
        }, 250);
        return () => clearTimeout(timer);
    }, [search]);

    // 首页只持有展示摘要，绝不参与完整账号的合并或写回。
    const refreshHomeSummary = useCallback(async () => {
        if (!isCurrent() || writesRef.current?.dirty) return;
        const id = ++summaryRequestRef.current;
        setSummaryFailed(false);
        try {
            const data = await readAccountsWithTimeout(api.getHomeAccountSummary());
            if (id !== summaryRequestRef.current) return;
            if (!Array.isArray(data?.browserAccounts) || data.browserAccounts.length !== data.total ||
                !Array.isArray(data.recentAccounts) || data.recentAccounts.length !== Math.min(5, data.total)) {
                throw new Error('账号摘要格式错误');
            }
            setHomeSummary(data);
            return true;
        } catch {
            if (id !== summaryRequestRef.current) return;
            setHomeSummary(null);
            setSummaryFailed(true);
            return false;
        }
    }, [isCurrent]);

    useEffect(() => {
        refreshHomeSummary();
    }, [refreshHomeSummary]);

    useEffect(() => {
        refreshOverview();
    }, [refreshOverview, accounts.length]);

    useEffect(() => {
        refreshFxRate(false);
        refreshAccountCategories();
    }, [refreshFxRate, refreshAccountCategories, generation]);

    useEffect(() => {
        if (view === 'ai' && typeof api?.getPaymentCards === 'function') {
            api.getPaymentCards().then(res => {
                if (isCurrent() && res?.success && Array.isArray(res.data)) setPaymentCardsCache(res.data);
            }).catch(() => {});
        }
        if ((view === 'domains' || view === 'servers' || view === 'terminal') && typeof api?.getServers === 'function') {
            api.getServers().then(res => {
                if (isCurrent() && res?.success && Array.isArray(res.data)) setServersCache(res.data);
            }).catch(() => {});
        }
        if (view === 'terminal') {
            setTerminalMounted(true);
        }
        if (view === 'agent') {
            setAgentMounted(true);
        }
    }, [view, isCurrent]);

    // --- Helpers ---
    const showNotification = useCallback((msg, type = 'success', options = {}) => {
        if (!isCurrent()) return;
        setNotification({ msg, type, allowUndo: Boolean(options?.allowUndo), id: Date.now() });

        if (notificationTimerRef.current) {
            clearTimeout(notificationTimerRef.current);
        }

        notificationTimerRef.current = setTimeout(() => {
            setNotification(null);
            notificationTimerRef.current = null;
        }, 5000);
    }, [isCurrent]);

    // 每次恢复都替换队列；旧批次的 finally 只能结束原队列。
    const writesRef = useRef(null);
    if (!writesRef.current) writesRef.current = { depth: 0, patches: new Map() };
    const fullRequestPendingRef = useRef(false);
    const patchAccountRows = useCallback((updater) => {
        setAccounts(updater);
        setFullAccounts(prev => (prev ? updater(prev) : prev));
    }, []);
    const requestAccounts = useCallback(async (searchValue, silent = false) => {
        if (!isCurrent()) return;
        const queue = writesRef.current;
        if (queue.depth && queue.dirty) {
            queue.reload = true;
            setLoading(true);
            return;
        }
        queue.reload = false;
        const requestId = ++latestLoadRequestIdRef.current;
        if (!silent || searchValue || requestedSearchRef.current !== searchValue) setLoading(true);
        requestedSearchRef.current = searchValue;
        fullRequestPendingRef.current = true;
        setAccountsFailed(false);
        try {
            const [data, full] = await Promise.all([
                readAccountsWithTimeout(api.getAccounts(searchValue)),
                searchValue ? readAccountsWithTimeout(api.getAccounts('')).catch(error => {
                    console.error('加载完整账号列表失败:', error);
                    return null;
                }) : null,
            ]);
            if (requestId !== latestLoadRequestIdRef.current) return;
            if (!Array.isArray(data)) throw new Error('账号列表格式错误');
            setAccounts(data);
            setFullAccounts(searchValue ? (Array.isArray(full) ? full : null) : data);
            const byId = {};
            for (const acc of data) {
                if (acc?.id != null) byId[acc.id] = acc;
            }
            setAllKnownAccountsById(prev => searchValue ? { ...prev, ...byId } : byId);
            if (silent) {
                setEditingAccount(prev => prev && byId[prev.id] ? { ...prev, ...byId[prev.id] } : prev);
            }
            setLoadedSearch(searchValue);
            return data;
        } catch (error) {
            if (requestId !== latestLoadRequestIdRef.current) return;
            requestedSearchRef.current = null;
            failedSearchRef.current = searchValue;
            setAccountsFailed(true);
            console.error('加载账号失败:', error);
            if (!silent) showNotification('加载账号失败', 'error');
            return null;
        } finally {
            if (requestId === latestLoadRequestIdRef.current) {
                fullRequestPendingRef.current = false;
                setLoading(false);
            }
        }
    }, [showNotification, isCurrent]);

    // 订阅只需完整的 id/email；仅在摘要失败且没有完整列表时回退。
    const subscriptionAccounts = homeSummary?.browserAccounts ?? (loadedSearch === '' && !accountsFailed ? accounts : null);
    const awaitingAccounts = view === 'list' ? !accountsReady : view === 'ai' && !subscriptionAccounts;
    const needsAccounts = view === 'list' || (view === 'ai' && awaitingAccounts && summaryFailed);
    const targetSearch = view === 'ai' ? '' : debouncedSearch;
    const targetRef = useRef(null);
    targetRef.current = { view, needsAccounts, targetSearch };
    // 防抖期间保留上次结果以维持分页和选择，但不能作为新查询的操作范围。
    const searchSettled = search === debouncedSearch;
    const resultReady = searchSettled && loadedSearch === search && !loading && !accountsFailed;
    const previousViewRef = useRef(view);
    useEffect(() => {
        const entered = previousViewRef.current !== view;
        previousViewRef.current = view;
        if (entered && view !== 'list') setPendingListAction(null);
        if (!needsAccounts || (view === 'list' && !searchSettled)) return;
        if (requestedSearchRef.current !== targetSearch && (!accountsFailed || entered || failedSearchRef.current !== targetSearch)) {
            requestAccounts(targetSearch);
        }
    }, [view, needsAccounts, targetSearch, searchSettled, accountsFailed, requestAccounts]);

    // 延迟回调始终读取当前目标，不重放旧闭包中的搜索值。
    const loadAccounts = useCallback(async (_searchValue, silent = false) => {
        if (!isCurrent()) return;
        const queue = writesRef.current;
        const { needsAccounts: needsList, targetSearch: target } = targetRef.current;
        const reload = needsList || requestedSearchRef.current !== null;
        if (queue.depth) {
            queue.dirty = true;
            queue.reload ||= reload;
            if (reload) setLoading(true);
            latestLoadRequestIdRef.current++;
            summaryRequestRef.current++;
            return;
        }
        clearTimeout(queue.timer);
        queue.dirty = false;
        const summary = refreshHomeSummary();
        if (!reload) return (await summary) === false ? null : undefined;
        return requestAccounts(target, silent);
    }, [refreshHomeSummary, requestAccounts, isCurrent]);

    const refreshAccountsSilently = useCallback(() => loadAccounts(undefined, true), [loadAccounts]);

    const flushWrites = useCallback(() => {
        const queue = writesRef.current;
        if (!isCurrent() || queue.depth || !queue.dirty) return;
        clearTimeout(queue.timer);
        queue.dirty = false;
        if (queue.patches.size) {
            const patches = queue.patches;
            queue.patches = new Map();
            // 任务补丁可能仅携带部分字段，保留原行的读取来源。
            patchAccountRows(prev => prev.map(acc => patches.has(acc.id) ? { ...acc, ...patches.get(acc.id) } : acc));
            setAllKnownAccountsById(prev => {
                const next = { ...prev };
                for (const [id, patch] of patches) next[id] = { ...prev[id], ...patch };
                return next;
            });
        }
        if (queue.probes) {
            queue.probes = false;
            bumpProbeVersion();
        }
        refreshHomeSummary();
        if (queue.reload) requestAccounts(targetRef.current.targetSearch, true);
    }, [isCurrent, bumpProbeVersion, refreshHomeSummary, requestAccounts, patchAccountRows]);

    const beginAccountBatch = useCallback(() => {
        if (!isCurrent()) return () => {};
        const queue = writesRef.current;
        clearTimeout(queue.timer);
        queue.depth++;
        let done = false;
        return () => {
            if (done || !isCurrent()) return;
            done = true;
            if (--queue.depth === 0) flushWrites();
        };
    }, [flushWrites, isCurrent]);

    const afterAccountWrite = useCallback((affectsSearch = false) => {
        const queue = writesRef.current;
        queue.dirty = true;
        ++summaryRequestRef.current;
        // 写入作废飞行中的快照；LIKE 的成员关系只能由 SQLite 重新判定。
        if (fullRequestPendingRef.current || (affectsSearch && requestedSearchRef.current)) {
            ++latestLoadRequestIdRef.current;
            fullRequestPendingRef.current = false;
            queue.reload = true;
            setLoading(true);
        }
        clearTimeout(queue.timer);
        if (!queue.depth) queue.timer = setTimeout(flushWrites, 180);
    }, [flushWrites]);

    useEffect(() => () => clearTimeout(writesRef.current?.timer), []);

    const upsertAccount = useCallback((updatedAccount) => {
        if (!isCurrent() || !updatedAccount || updatedAccount.id == null) return;
        afterAccountWrite('email' in updatedAccount || 'remark' in updatedAccount);
        if (requestedSearchRef.current === null) return;
        if (writesRef.current.depth) {
            const patches = writesRef.current.patches;
            patches.set(updatedAccount.id, { ...patches.get(updatedAccount.id), ...updatedAccount });
            writesRef.current.reload = true;
            setLoading(true);
            return;
        }
        const targetId = updatedAccount.id;
        patchAccountRows((prev) => {
            if (!Array.isArray(prev)) return prev;
            const idx = prev.findIndex(acc => acc && acc.id === targetId);
            if (idx < 0) return prev;
            const next = [...prev];
            next[idx] = { ...prev[idx], ...updatedAccount };
            return next;
        });
        setAllKnownAccountsById((prev) => ({
            ...prev,
            [targetId]: prev[targetId]
                ? { ...prev[targetId], ...updatedAccount }
                : updatedAccount,
        }));
        setEditingAccount((prev) => (
            prev && prev.id === targetId ? { ...prev, ...updatedAccount } : prev
        ));
    }, [afterAccountWrite, isCurrent, patchAccountRows]);

    // 首页轮询运行中的浏览器，支撑「活跃浏览器」卡片与统计
    const { browserStatuses: homeBrowserStatuses, refresh: refreshHomeBrowserStatus } = useBrowserStatus({
        accounts: homeSummary?.browserAccounts,
        getBrowserStatuses: api?.getBrowserStatuses,
        enabled: view === 'home',
    });

    const browserRefreshRef = useRef(refreshHomeBrowserStatus);
    browserRefreshRef.current = refreshHomeBrowserStatus;
    const handleBrowserStateChanged = useCallback(() => {
        if (!isCurrent()) return;
        setBrowserStatusVersion(v => v + 1);
        browserRefreshRef.current();
    }, [isCurrent]);

    const automationSilentRefreshTimerRef = useRef(null);
    useEffect(() => () => {
        if (automationSilentRefreshTimerRef.current) {
            clearTimeout(automationSilentRefreshTimerRef.current);
            automationSilentRefreshTimerRef.current = null;
        }
    }, []);

    const scheduleAutomationSilentRefresh = useCallback(() => {
        if (automationSilentRefreshTimerRef.current) {
            clearTimeout(automationSilentRefreshTimerRef.current);
        }
        automationSilentRefreshTimerRef.current = setTimeout(() => {
            automationSilentRefreshTimerRef.current = null;
            refreshAccountsSilently();
        }, 400);
    }, [refreshAccountsSilently]);

    const handleGlobalAutomationProbeUpdated = useCallback((probe) => {
        if (!isCurrent()) return;
        if (probe && probe.accountId != null) {
            setHomeAccountProbes(prev => ({
                ...prev,
                [probe.accountId]: prev[probe.accountId]
                    ? { ...prev[probe.accountId], ...probe }
                    : probe,
            }));
        }
        bumpProbeVersion();
    }, [bumpProbeVersion, isCurrent]);

    const handleGlobalAutomationAccountSynced = useCallback((updatedAccount) => {
        if (!isCurrent()) return;
        if (updatedAccount && typeof updatedAccount === 'object' && updatedAccount.id != null) {
            upsertAccount(updatedAccount);
        } else {
            scheduleAutomationSilentRefresh();
        }
        bumpProbeVersion();
    }, [upsertAccount, scheduleAutomationSilentRefresh, bumpProbeVersion]);

    // 将浏览器自动化事件监听与悬浮胶囊提升至 App 层，切换左侧任意视图不中断实时同步与人工验证提醒
    const [globalAutomation, setGlobalAutomation] = useState({});
    const publishAutomation = useCallback(snapshot => {
        if (isCurrent()) setGlobalAutomation(snapshot);
    }, [isCurrent]);

    const globalAutomatingAccountIds = useMemo(
        () => getAutomationLocks(globalAutomation.job?.status, globalAutomation.job?.items).ids,
        [globalAutomation.job?.items, globalAutomation.job?.status],
    );

    const openAutomationCenterFromPill = useCallback(() => {
        listActionSeqRef.current += 1;
        setPendingListAction({ type: 'automation_monitor', id: listActionSeqRef.current });
        setView('list');
    }, []);

    const knownCategoryNames = useMemo(
        () => accountCategories.map(cat => cat.name).filter(Boolean),
        [accountCategories],
    );

    // 获取所有唯一分类与标签（自定义分类按排序置前，账号中已有的自由标签按忽略大小写去重跟在后面）
    const allGroups = useMemo(() => {
        const ordered = [];
        const seenLower = new Set();
        for (const name of knownCategoryNames) {
            const lower = name.toLowerCase();
            if (!seenLower.has(lower)) {
                seenLower.add(lower);
                ordered.push(name);
            }
        }
        const extra = [];
        for (const acc of accounts) {
            for (const tag of splitGroupNameValues(acc.groupName, knownCategoryNames)) {
                const lower = tag.toLowerCase();
                if (!seenLower.has(lower)) {
                    seenLower.add(lower);
                    extra.push(tag);
                }
            }
        }
        extra.sort((left, right) => left.localeCompare(right, 'zh-CN', { sensitivity: 'base' }));
        return [...ordered, ...extra];
    }, [accounts, knownCategoryNames]);

    const copyToClipboard = useCallback(async (text, label) => {
        let copied = false;
        try {
            if (navigator?.clipboard?.writeText) {
                await navigator.clipboard.writeText(text);
                copied = true;
            }
        } catch {
            copied = false;
        }
        if (!copied) {
            const el = document.createElement('textarea');
            el.value = text;
            el.style.position = 'fixed';
            el.style.opacity = '0';
            document.body.appendChild(el);
            try {
                el.select();
                copied = Boolean(document.execCommand?.('copy'));
            } catch {
                copied = false;
            } finally {
                document.body.removeChild(el);
            }
        }
        if (!copied) {
            showNotification(`复制 ${label} 失败`, 'error');
            return false;
        }
        showNotification(`已复制 ${label} 到剪切板`);
        return true;
    }, [showNotification]);

    // 跨视图动作分发：写入一次性动作并在 AccountListView 消费后清除，避免重新挂载时重放旧动作
    const navigateToView = useCallback((nextView) => {
        setPendingListAction(null);
        if (nextView === 'terminal') {
            setTerminalMounted(true);
        }
        setView(nextView);
    }, []);

    const handleOpenTerminalForServer = useCallback((server) => {
        if (!server || !isCurrent()) return;
        terminalTargetSeqRef.current += 1;
        setPendingTerminalTarget({ server, serverId: server.id, seq: terminalTargetSeqRef.current });
        setTerminalMounted(true);
        setView('terminal');
    }, [isCurrent]);

    const consumePendingTerminalTarget = useCallback((seq) => {
        setPendingTerminalTarget(prev => (prev && prev.seq === seq ? null : prev));
    }, []);

    const dispatchListAction = useCallback((type) => {
        listActionSeqRef.current += 1;
        setPendingListAction({ type, id: listActionSeqRef.current });
        setView('list');
    }, []);

    const consumePendingListAction = useCallback((actionId) => {
        setPendingListAction(prev => (prev && prev.id === actionId ? null : prev));
    }, []);

    const triggerSearchAction = useCallback(() => {
        dispatchListAction('search');
    }, [dispatchListAction]);

    const triggerImportAction = useCallback(() => {
        navigateToView('import');
    }, [navigateToView]);

    const triggerExportAction = useCallback(() => {
        dispatchListAction('export');
    }, [dispatchListAction]);

    // 屏蔽桌面端 WebView 默认网页右键菜单（输入框或已选中文本时保留原生复制/粘贴菜单）及 F5/Ctrl+R 刷新
    useEffect(() => {
        const handleContextMenu = (event) => {
            if (isTypingTarget(event.target)) return;
            const selected = typeof window.getSelection === 'function'
                ? String(window.getSelection()?.toString() || '').trim()
                : '';
            if (selected.length > 0) return;
            event.preventDefault();
        };
        const handleRefreshBlock = (event) => {
            const key = String(event.key || '').toLowerCase();
            if (key === 'f5' || ((event.ctrlKey || event.metaKey) && key === 'r')) {
                event.preventDefault();
            }
        };
        window.addEventListener('contextmenu', handleContextMenu);
        window.addEventListener('keydown', handleRefreshBlock);
        return () => {
            window.removeEventListener('contextmenu', handleContextMenu);
            window.removeEventListener('keydown', handleRefreshBlock);
        };
    }, []);

    // 监听 Tauri 主窗口关闭拦截事件（弹出最小化至托盘 / 直接退出选择窗）
    useEffect(() => {
        if (!isTauriRuntime()) return undefined;
        let active = true;
        let unlisten = null;
        (async () => {
            try {
                const mod = await import('@tauri-apps/api/event');
                if (typeof mod?.listen !== 'function' || !active) return;
                const stop = await mod.listen('window-close-requested', () => {
                    if (active) setCloseDialogOpen(true);
                });
                if (active) {
                    unlisten = stop;
                } else if (typeof stop === 'function') {
                    stop();
                }
            } catch {
                // 非桌面或测试环境静默忽略
            }
        })();
        return () => {
            active = false;
            if (typeof unlisten === 'function') unlisten();
        };
    }, []);

    // 全局快捷键：Ctrl/Cmd+K 搜索、Alt+N 导入、Alt+E 导出
    useEffect(() => {
        const handleGlobalKeyDown = (event) => {
            if (typeof document !== 'undefined' && document.querySelector('.gm-overlay')) return;
            const key = String(event.key || '').toLowerCase();
            if ((event.ctrlKey || event.metaKey) && key === 'k') {
                event.preventDefault();
                if (importDraftRef.current) {
                    showNotification('导入页还有未导入的内容，请先导入或清空后再搜索', 'warning');
                    return;
                }
                triggerSearchAction();
                return;
            }
            if (isTypingTarget(event.target)) return;
            if (event.altKey && !event.ctrlKey && !event.metaKey && key === 'n') {
                event.preventDefault();
                triggerImportAction();
            } else if (event.altKey && !event.ctrlKey && !event.metaKey && key === 'e') {
                event.preventDefault();
                triggerExportAction();
            }
        };
        window.addEventListener('keydown', handleGlobalKeyDown);
        return () => window.removeEventListener('keydown', handleGlobalKeyDown);
    }, [triggerSearchAction, triggerImportAction, triggerExportAction, showNotification]);

    const handleImportDraftChange = useCallback((hasDraft) => {
        importDraftRef.current = hasDraft;
    }, []);

    // 首页点击活跃浏览器条目切回/打开浏览器
    const handleHomeOpenBrowser = useCallback(async (acc) => {
        try {
            if (!isCurrent()) return;
            const settingsResult = await api.getBrowserSettings();
            if (!isCurrent()) return;
            if (settingsResult.success && !settingsResult.data?.configured) {
                const saved = await openBrowserSettings({ firstRun: true });
                if (!saved || !isCurrent()) return;
            }
            const result = await api.openAccountBrowser(acc.id);
            if (!isCurrent()) return;
            if (!result.success) {
                showNotification(result.message || '打开浏览器失败', 'error');
                return;
            }
            refreshHomeBrowserStatus();
        } catch {
            showNotification('打开浏览器失败', 'error');
        }
    }, [openBrowserSettings, refreshHomeBrowserStatus, showNotification]);

    const handleCreateAccountCategory = useCallback(async (input) => {
        if (!isCurrent()) return;
        if (typeof api?.createAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const res = await api.createAccountCategory(input);
        if (!isCurrent()) return;
        if (res?.success && res.data) {
            await refreshAccountCategories();
            if (!isCurrent()) return;
            showNotification(`已添加分类「${res.data.name}」`);
        }
        return res;
    }, [refreshAccountCategories, showNotification, isCurrent]);

    const handleUpdateAccountCategory = useCallback(async (id, input) => {
        if (!isCurrent()) return;
        if (typeof api?.updateAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const prev = accountCategories.find(c => c.id === id);
        const res = await api.updateAccountCategory(id, input);
        if (!isCurrent()) return;
        if (res?.success && res.data) {
            if (prev && groupFilter && groupFilter.toLowerCase() === prev.name.toLowerCase() && res.data.name !== prev.name) {
                setGroupFilter(res.data.name);
            }
            await Promise.all([refreshAccountCategories(), loadAccounts(activeSearchRef.current)]);
            if (!isCurrent()) return;
            showNotification(`已更新分类「${res.data.name}」`);
        }
        return res;
    }, [accountCategories, groupFilter, loadAccounts, refreshAccountCategories, showNotification, isCurrent]);

    const handleAgentDataChanged = useCallback(async () => {
        if (!isCurrent()) return { refreshFailed: true };
        let refreshFailed = false;
        let latestCategories = null;
        let latestAccounts = null;
        const prevCategories = Array.isArray(accountCategoriesRef.current)
            ? accountCategoriesRef.current
            : [];
        const searchSnapshot = activeSearchRef.current;
        const hasActiveSearch = Boolean(String(searchSnapshot || '').trim());

        const tasks = [
            (async () => {
                try {
                    const ok = await refreshOverview();
                    if (ok === false) refreshFailed = true;
                } catch {
                    refreshFailed = true;
                }
            })(),
            (async () => {
                try {
                    const ok = await refreshHomeAccountProbes();
                    if (ok === false) refreshFailed = true;
                } catch {
                    refreshFailed = true;
                }
            })(),
            (async () => {
                try {
                    const categories = await refreshAccountCategories();
                    if (categories === null) {
                        refreshFailed = true;
                    } else {
                        latestCategories = categories;
                    }
                } catch {
                    refreshFailed = true;
                }
            })(),
            (async () => {
                try {
                    const list = await loadAccounts(searchSnapshot);
                    if (list === null) {
                        refreshFailed = true;
                    } else if (Array.isArray(list)) {
                        latestAccounts = list;
                    }
                } catch {
                    refreshFailed = true;
                }
            })(),
        ];
        if (typeof api?.getServers === 'function') {
            tasks.push(
                api.getServers().then(res => {
                    if (!isCurrent()) return;
                    if (res?.success && Array.isArray(res.data)) {
                        setServersCache(res.data);
                    } else if (res && res.success === false) {
                        refreshFailed = true;
                    }
                }).catch(() => {
                    refreshFailed = true;
                }),
            );
        }
        if (typeof api?.getPaymentCards === 'function') {
            tasks.push(
                api.getPaymentCards().then(res => {
                    if (!isCurrent()) return;
                    if (res?.success && Array.isArray(res.data)) {
                        setPaymentCardsCache(res.data);
                    } else if (res && res.success === false) {
                        refreshFailed = true;
                    }
                }).catch(() => {
                    refreshFailed = true;
                }),
            );
        }

        await Promise.allSettled(tasks);
        if (!isCurrent()) return { refreshFailed: true };
        bumpProbeVersion();

        const curGroup = groupFilterRef.current;
        if (
            curGroup &&
            curGroup !== UNCATEGORIZED_FILTER_KEY &&
            Array.isArray(latestCategories)
        ) {
            const curGroupLower = String(curGroup).toLowerCase();
            const latestCategoryNames = latestCategories
                .map(cat => cat?.name)
                .filter(Boolean);
            const matchedFormalName = latestCategoryNames.find(
                name => String(name).toLowerCase() === curGroupLower,
            );
            const prevFormal = matchedFormalName
                ? null
                : prevCategories.find(
                      cat => cat?.name && String(cat.name).toLowerCase() === curGroupLower,
                  );
            const renamedFormal =
                prevFormal && prevFormal.id != null
                    ? latestCategories.find(cat => cat?.id === prevFormal.id && cat?.name)
                    : null;
            if (matchedFormalName) {
                if (matchedFormalName !== curGroup) {
                    setGroupFilter(matchedFormalName);
                }
            } else if (renamedFormal) {
                setGroupFilter(renamedFormal.name);
            } else {
                // 与 allGroups 胶囊首见大小写规则 1:1 对齐：返回账号列表中首个大小写不敏感命中的自由标签
                const findViewPillFreeTag = (accountList, targetGroup) => {
                    const targetLower = String(targetGroup).toLowerCase();
                    for (const acc of accountList) {
                        const tags = splitGroupNameValues(acc?.groupName, latestCategoryNames);
                        for (const tag of tags) {
                            if (String(tag).toLowerCase() === targetLower) {
                                return tag;
                            }
                        }
                    }
                    return null;
                };

                if (Array.isArray(latestAccounts)) {
                    const viewPillTag = findViewPillFreeTag(latestAccounts, curGroup);
                    if (viewPillTag) {
                        if (viewPillTag !== curGroup) {
                            setGroupFilter(viewPillTag);
                        }
                    } else if (!hasActiveSearch) {
                        setGroupFilter(null);
                    } else if (typeof api?.getAccounts === 'function') {
                        try {
                            const fullAccounts = await readAccountsWithTimeout(api.getAccounts(''));
                            if (!isCurrent()) return { refreshFailed: true };
                            if (Array.isArray(fullAccounts)) {
                                if (groupFilterRef.current === curGroup) {
                                    const fullPillTag = findViewPillFreeTag(fullAccounts, curGroup);
                                    if (fullPillTag) {
                                        if (fullPillTag !== curGroup) {
                                            setGroupFilter(fullPillTag);
                                        }
                                    } else {
                                        setGroupFilter(null);
                                    }
                                }
                            } else {
                                refreshFailed = true;
                            }
                        } catch {
                            refreshFailed = true;
                        }
                    }
                }
            }
        }

        return { refreshFailed };
    }, [bumpProbeVersion, loadAccounts, refreshAccountCategories, refreshHomeAccountProbes, refreshOverview, isCurrent]);

    const handleDeleteAccountCategory = useCallback(async (id, categoryName) => {
        if (!isCurrent()) return;
        if (typeof api?.deleteAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const res = await api.deleteAccountCategory(id);
        if (!isCurrent()) return;
        if (res?.success) {
            if (categoryName && groupFilter && groupFilter.toLowerCase() === categoryName.toLowerCase()) {
                setGroupFilter(null);
            }
            await Promise.all([refreshAccountCategories(), loadAccounts(activeSearchRef.current)]);
            if (!isCurrent()) return;
            showNotification(`已删除分类「${categoryName || ''}」`);
        }
        return res;
    }, [groupFilter, loadAccounts, refreshAccountCategories, showNotification, isCurrent]);

    // 撤回删除
    const undoDelete = async () => {
        if (!isCurrent() || deletedAccounts.length === 0) return;
        try {
            const restoreResults = await Promise.allSettled(
                deletedAccounts.map(acc => api.restoreAccount(acc.id, acc))
            );
            if (!isCurrent()) return;
            const successCount = restoreResults.filter(
                item => item.status === 'fulfilled' && item.value?.success
            ).length;

            if (successCount > 0) {
                await loadAccounts();
                if (!isCurrent()) return;
                bumpProbeVersion();
                showNotification(`已撤回 ${successCount} 个账号的删除`);
            } else {
                showNotification('撤回失败', 'error');
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('撤回删除失败:', error);
            showNotification('撤回失败', 'error');
        }
        setDeletedAccounts([]);
    };

    const toggleStatus = async (id, nextStatus) => {
        if (!isCurrent()) return false;
        try {
            const result = await api.toggleStatus(id, nextStatus, allKnownAccountsById[id]);
            if (!isCurrent()) return false;
            if (result.success) {
                afterAccountWrite();
                patchAccountRows(prev => prev.map(acc =>
                    acc.id === id ? result.data : acc
                ));
                if (result.data && result.data.id != null) {
                    setAllKnownAccountsById(prev => ({ ...prev, [result.data.id]: result.data }));
                }
                bumpProbeVersion();
            } else {
                showNotification(result.message || '切换状态失败', 'error');
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('切换状态失败:', error);
            showNotification('切换状态失败', 'error');
        }
    };

    // --- Handlers ---
    const handleDelete = async (id) => {
        if (!isCurrent()) return false;
        try {
            const accountToDelete = accounts.find(acc => acc.id === id);

            const result = await api.deleteAccount(id, accountToDelete);
            if (!isCurrent()) return false;
            if (result.success) {
                if (accountToDelete) {
                    setDeletedAccounts([accountToDelete]);
                }
                afterAccountWrite();
                patchAccountRows(prevAccounts => prevAccounts.filter(acc => acc.id !== id));
                setAllKnownAccountsById(prev => {
                    if (!(id in prev)) return prev;
                    const next = { ...prev };
                    delete next[id];
                    return next;
                });
                setTimeout(() => isCurrent() && showNotification('账号已删除', 'success', { allowUndo: Boolean(accountToDelete) }), 0);
            } else {
                showNotification(result.message || '删除失败', 'error');
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('删除失败:', error);
            showNotification('删除失败', 'error');
        }
    };

    const handleUpdate = async (e, submitMeta = null) => {
        e.preventDefault();
        if (!isCurrent() || !editingAccount || savingEditRef.current) return;
        if (globalAutomatingAccountIds.has(editingAccount.id)) {
            showNotification('该账号正在执行浏览器自动化任务，已阻止覆盖保存', 'warning');
            return;
        }
        const formData = new FormData(e.target);
        const statusDirty = submitMeta ? Boolean(submitMeta.statusDirty) : true;
        const statusValue = statusDirty ? formData.get('status') : null;
        const latestAccount = accounts.find(acc => acc.id === editingAccount.id)
            || allKnownAccountsById[editingAccount.id]
            || editingAccount;
        const passwordDirty = submitMeta ? Boolean(submitMeta.passwordDirty) : true;
        const secretDirty = submitMeta ? Boolean(submitMeta.secretDirty) : true;
        const updated = {
            ...(passwordDirty ? { password: formData.get('password') } : {}),
            ...(secretDirty ? { secret: (formData.get('secret') || '').replace(/\s/g, '') } : {}),
            ...(statusValue ? { status: statusValue } : {}),
        };
        // 先比较表单原值，再规范化改动项。省略表示保留数据库现值，空串表示主动清空。
        const patchField = (name, normalize) => {
            const value = formData.get(name);
            const original = submitMeta?.initialFields?.[name] ?? editingAccount[name] ?? '';
            if (value === null || value === String(original).replace(/\r\n?/g, '\n')) return;
            updated[name] = normalize ? normalize(value) : value;
        };
        for (const name of ['email', 'recovery', 'regYear', 'country']) patchField(name);
        patchField('phone', value => normalizePhoneNumber(value) || '');
        patchField('smsUrl', normalizeSmsUrlInput);
        patchField('groupName', value => joinMultiValueLines(splitDelimitedGroupNames(value)));
        patchField('remark', value => normalizeMultiValueValue('remark', value));

        const saveToken = {};
        savingEditRef.current = saveToken;
        setSavingEdit(true);
        try {
            const prevEmail = String(latestAccount.email || '').trim().toLowerCase();
            const nextEmail = String(updated.email ?? prevEmail).trim().toLowerCase();
            const statusChanged = Boolean(updated.status && updated.status !== latestAccount.status);
            const result = await api.updateAccount(editingAccount.id, updated, editingAccount);
            if (!isCurrent()) return false;
            if (result.success) {
                upsertAccount(result.data);
                if (prevEmail !== nextEmail || statusChanged) {
                    bumpProbeVersion();
                }
                showNotification('账号信息已更新');
                setEditingAccount(prev => (prev?.id === editingAccount.id ? null : prev));
            } else {
                showNotification(result.message || '更新失败', 'error');
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
        } finally {
            if (savingEditRef.current === saveToken) {
                savingEditRef.current = null;
                setSavingEdit(false);
            }
        }
    };

    const handleImport = async (importedList) => {
        if (!isCurrent() || importing) return;
        setImporting(true);
        try {
            const result = await api.batchImport(importedList);
            if (!isCurrent()) return false;
            if (result.success) {
                setView('list');
                setSearch('');
                setDebouncedSearch('');
                setGroupFilter(null);
                refreshHomeSummary();
                await requestAccounts('');
                if (!isCurrent()) return;

                const successCount = result.successCount || 0;
                const failCount = result.failCount || 0;
                if (failCount > 0) {
                    showNotification(
                        `成功导入 ${successCount} 个账号，${failCount} 个账号导入失败（可能重复或格式不合法）`,
                        successCount > 0 ? 'success' : 'error'
                    );
                } else {
                    showNotification(`成功导入 ${successCount} 个账号`);
                }
            } else {
                showNotification(result.message || '导入失败', 'error');
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('导入失败:', error);
            showNotification('导入失败', 'error');
        } finally {
            if (isCurrent()) setImporting(false);
        }
    };

    // 批量写时只记录逐行结果，最后一次性合并，避免每个成功项都复制并重筛整表。
    const commitInlineEdit = (account, result, patch, message) => {
        const updated = result.data || { ...account, ...patch };
        const queue = writesRef.current;
        afterAccountWrite('email' in patch || 'remark' in patch);
        if (queue.depth) {
            queue.patches.set(account.id, updated);
            if ('email' in patch) queue.probes = true;
        } else {
            patchAccountRows(prev => prev.map(acc => acc.id === account.id ? updated : acc));
            setAllKnownAccountsById(prev => ({ ...prev, [account.id]: updated }));
            if ('email' in patch) bumpProbeVersion();
            showNotification(message);
        }
        return true;
    };

    // 行内编辑保存
    const handleInlineEdit = async (id, field, value) => {
        try {
            if (!isCurrent()) return false;
            const queued = writesRef.current.patches.get(id);
            const account = queued ? { ...allKnownAccountsById[id], ...queued } : allKnownAccountsById[id];
            if (!account) return false;

            const editableFields = new Set(['email', 'password', 'recovery', 'phone', 'secret', 'groupName', 'remark', 'regYear', 'country', 'smsUrl']);
            if (!editableFields.has(field)) {
                return false;
            }

            const normalizedValue = field === 'secret'
                ? String(value || '').replace(/\s/g, '')
                : field === 'phone'
                    ? (normalizePhoneNumber(value) || '')
                    : field === 'smsUrl'
                        ? normalizeSmsUrlInput(value)
                        : field === 'groupName'
                            ? joinMultiValueLines(splitDelimitedGroupNames(value))
                            : field === 'remark'
                                ? normalizeMultiValueValue(field, value)
                                : value;

            const result = await api.updateAccount(id, { [field]: normalizedValue }, account);
            if (!isCurrent()) return false;
            if (result.success) {
                return commitInlineEdit(account, result, { [field]: normalizedValue }, field + ' 已更新');
            } else {
                showNotification(result.message || '更新失败', 'error');
                return false;
            }
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
            return false;
        }
    };

    const handleInlineEditMany = async (id, patch) => {
        try {
            if (!isCurrent()) return false;
            const queued = writesRef.current.patches.get(id);
            const account = queued ? { ...allKnownAccountsById[id], ...queued } : allKnownAccountsById[id];
            if (!account || !patch || typeof patch !== 'object') return false;

            const editableFields = new Set(['email', 'password', 'recovery', 'phone', 'secret', 'groupName', 'remark', 'regYear', 'country', 'smsUrl']);
            const payload = {};
            for (const [field, value] of Object.entries(patch)) {
                if (!editableFields.has(field)) continue;
                payload[field] = field === 'phone'
                    ? (normalizePhoneNumber(value) || '')
                    : field === 'smsUrl'
                        ? normalizeSmsUrlInput(value)
                        : field === 'groupName'
                            ? joinMultiValueLines(splitDelimitedGroupNames(value))
                            : field === 'remark'
                                ? normalizeMultiValueValue(field, value)
                                : value;
            }
            if (Object.keys(payload).length === 0) return false;

            const result = await api.updateAccount(id, payload, account);
            if (!isCurrent()) return false;
            if (result.success) {
                return commitInlineEdit(account, result, payload, '账号信息已更新');
            }

            showNotification(result.message || '更新失败', 'error');
            return false;
        } catch (error) {
            if (!isCurrent()) return false;
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
            return false;
        }
    };

    const handleBatchDelete = async (ids) => {
        const idsArray = Array.from(ids);
        if (!isCurrent()) return { successfulIds: [], failedCount: idsArray.length };
        const selected = new Set(idsArray);
        const accountsToDelete = accounts.filter(acc => selected.has(acc.id));

        const deletePromises = idsArray.map(id =>
            api.deleteAccount(id, allKnownAccountsById[id])
                .then(result => ({ id, success: result.success }))
                .catch(error => {
                    console.error(`删除账号 ${id} 失败:`, error);
                    return { id, success: false, error };
                })
        );

        const results = await Promise.allSettled(deletePromises);
        if (!isCurrent()) return { successfulIds: [], failedCount: idsArray.length };
        const successfulIds = results
            .filter(r => r.status === 'fulfilled' && r.value.success)
            .map(r => r.value.id);
        const failedCount = results.length - successfulIds.length;
        let canUndo = false;

        if (successfulIds.length > 0) {
            afterAccountWrite();
            const removed = new Set(successfulIds);
            const deletedItems = accountsToDelete.filter(acc => removed.has(acc.id));
            canUndo = deletedItems.length > 0;
            setDeletedAccounts(deletedItems);
            patchAccountRows(prevAccounts =>
                prevAccounts.filter(acc => !removed.has(acc.id))
            );
            setAllKnownAccountsById(prev => {
                const next = { ...prev };
                for (const id of successfulIds) {
                    delete next[id];
                }
                return next;
            });
        }

        if (failedCount === 0) {
            showNotification(`已删除 ${successfulIds.length} 个账号`, 'success', { allowUndo: canUndo });
        } else if (successfulIds.length > 0) {
            showNotification(
                `已删除 ${successfulIds.length} 个账号，${failedCount} 个删除失败，失败的账号仍保持选中`,
                'warning',
                { allowUndo: canUndo },
            );
        } else {
            showNotification(`${failedCount} 个账号删除失败，仍保持选中`, 'error');
        }

        return { successfulIds, failedCount };
    };

    // 账号已由后端筛选搜索，前端额外过滤分类与标签（忽略大小写，与后端 COLLATE NOCASE 一致）
    const filteredAccounts = useMemo(() => {
        if (!groupFilter) return accounts;
        if (groupFilter === UNCATEGORIZED_FILTER_KEY) {
            return accounts.filter(acc => splitGroupNameValues(acc.groupName, knownCategoryNames).length === 0);
        }
        const filterLower = String(groupFilter).toLowerCase();
        return accounts.filter(acc => {
            const tags = splitGroupNameValues(acc.groupName, knownCategoryNames);
            return tags.some(tag => tag.toLowerCase() === filterLower);
        });
    }, [accounts, groupFilter, knownCategoryNames]);

    return (
        <div className="window">
            <AutomationBridge
                key={generation}
                publish={publishAutomation}
                onProbeUpdated={handleGlobalAutomationProbeUpdated}
                onAccountSynced={handleGlobalAutomationAccountSynced}
                onNotify={showNotification}
                onBrowserStateChanged={handleBrowserStateChanged}
            />
            <div className="mica" aria-hidden="true" />

            <TitleBar
                view={view}
                darkMode={darkMode}
                onToggleDarkMode={handleToggleDarkMode}
                onRequestClose={() => setCloseDialogOpen(true)}
            />

            <div className="shell">
                <SideNav
                    view={view}
                    accountsCount={homeSummary?.total ?? (accountsReady ? Object.keys(allKnownAccountsById).length : 0)}
                    overview={workspaceOverview}
                    updater={updater}
                    onNavigate={navigateToView}
                    onOpenBrowserSettings={() => openBrowserSettings()}
                    onOpenSystemSettings={() => setSystemSettingsDialog({ isOpen: true, tab: 'ai' })}
                />

                <main className={`main main-wrapper ${scrolled ? 'scrolled' : ''}`}>
                    <div
                        className="scroller"
                        ref={scrollerRef}
                        onScroll={handleScrollerScroll}
                    >
                        <React.Fragment key={generation}>
                        {awaitingAccounts ? (
                            <div className="page">
                                <div className="group p-8 text-center gm-text-2" role="status">
                                    {accountsFailed ? (
                                        <>账号加载失败 <button className="btn" type="button" onClick={() => requestAccounts(targetSearch)}>重试</button></>
                                    ) : '正在加载账号数据…'}
                                </div>
                            </div>
                        ) : view === 'home' ? (
                            <HomeView
                                summary={homeSummary}
                                summaryFailed={summaryFailed}
                                onRetrySummary={refreshHomeSummary}
                                accountCategories={accountCategories}
                                browserStatuses={homeBrowserStatuses}
                                accountProbes={homeAccountProbes}
                                overview={workspaceOverview}
                                fxInfo={fxInfo}
                                onRefreshFxRate={refreshFxRate}
                                loading={!homeSummary && !summaryFailed}
                                onTriggerSearch={triggerSearchAction}
                                onTriggerImport={triggerImportAction}
                                onTriggerExport={triggerExportAction}
                                onNavigateList={() => navigateToView('list')}
                                onNavigate={navigateToView}
                                onOpenBrowser={handleHomeOpenBrowser}
                                onCopyEmail={(email) => copyToClipboard(email, '邮箱')}
                            />
                        ) : view === 'renewals' ? (
                            <RenewalsView
                                renewalWrites={renewalWrites}
                                fxInfo={fxInfo}
                                onRefreshFxRate={refreshFxRate}
                                onNotify={showNotification}
                                onNavigate={navigateToView}
                                onOverviewChanged={refreshOverview}
                            />
                        ) : view === 'cards' ? (
                            <CardsView
                                darkMode={darkMode}
                                fxRate={fxInfo.rate}
                                onNotify={showNotification}
                                onCopy={copyToClipboard}
                                onOverviewChanged={refreshOverview}
                            />
                        ) : view === 'domains' ? (
                            <DomainsView
                                servers={serversCache}
                                fxRate={fxInfo.rate}
                                onNotify={showNotification}
                                onOverviewChanged={refreshOverview}
                            />
                        ) : view === 'ai' ? (
                            <AiSubscriptionsView
                                googleAccounts={subscriptionAccounts}
                                paymentCards={paymentCardsCache}
                                fxRate={fxInfo.rate}
                                onNotify={showNotification}
                                onOverviewChanged={refreshOverview}
                                onGoogleAccountSynced={() => {
                                    loadAccounts();
                                    setProbeVersion(v => v + 1);
                                }}
                            />
                        ) : view === 'servers' ? (
                            <ServersView
                                schedule={monitor.schedule}
                                probeLocks={probeLocks}
                                fxRate={fxInfo.rate}
                                onNotify={showNotification}
                                onOverviewChanged={() => {
                                    refreshOverview();
                                    if (typeof api?.getServers === 'function') {
                                        api.getServers().then(res => {
                                            if (isCurrent() && res?.success && Array.isArray(res.data)) setServersCache(res.data);
                                        }).catch(() => {});
                                    }
                                }}
                                onOpenTerminal={handleOpenTerminalForServer}
                                onOpenSystemSettings={(tab = 'monitor') => setSystemSettingsDialog({ isOpen: true, tab })}
                            />
                        ) : view === 'agent' || view === 'terminal' ? null : view === 'list' ? (
                            <AccountListView
                                accounts={filteredAccounts}
                                allAccounts={fullAccounts}
                                knownAccountsById={allKnownAccountsById}
                                accountCategories={accountCategories}
                                onCreateCategory={handleCreateAccountCategory}
                                onUpdateCategory={handleUpdateAccountCategory}
                                onDeleteCategory={handleDeleteAccountCategory}
                                search={search}
                                setSearch={setSearch}
                                groupFilter={groupFilter}
                                setGroupFilter={setGroupFilter}
                                allGroups={allGroups}
                                copyToClipboard={copyToClipboard}
                                toggleStatus={toggleStatus}
                                onEdit={account => { if (isCurrent()) setEditingAccount(account); }}
                                onDelete={handleDelete}
                                onBatchDelete={handleBatchDelete}
                                onBeginAccountBatch={beginAccountBatch}
                                onInlineEdit={handleInlineEdit}
                                onInlineEditMany={handleInlineEditMany}
                                onRefreshAccounts={loadAccounts}
                                onUpsertAccount={upsertAccount}
                                onSilentRefreshAccounts={refreshAccountsSilently}
                                loading={loading}
                                resultReady={resultReady}
                                resultFailed={searchSettled && accountsFailed}
                                onRetrySearch={() => requestAccounts(search)}
                                onNotify={showNotification}
                                openBrowserSettings={openBrowserSettings}
                                browserStatusVersion={browserStatusVersion}
                                onBrowserStateChanged={handleBrowserStateChanged}
                                probeVersion={probeVersion}
                                onProbeStateChanged={bumpProbeVersion}
                                onMembershipProbeUpdated={updateHomeMembershipProbe}
                                pendingAction={pendingListAction}
                                onConsumePendingAction={consumePendingListAction}
                                pendingRotateAccountRequest={pendingRotateAccountRequest}
                                onConsumePendingRotateAccount={() => setPendingRotateAccountRequest(null)}
                                externalAutomation={globalAutomation}
                                onAutomationModalOpenChange={setAutomationModalOpen}
                                onFloatbarVisibleChange={setListFloatbarVisible}
                            />
                        ) : view === 'recycle' ? (
                            <RecycleView
                                accountCategories={accountCategories}
                                onRefreshAccounts={() => {
                                    loadAccounts();
                                    bumpProbeVersion();
                                }}
                                onNotify={showNotification}
                                onNavigateList={() => navigateToView('list')}
                                onBrowserStateChanged={handleBrowserStateChanged}
                            />
                        ) : view === 'import' ? (
                            <ImportView
                                onImport={handleImport}
                                onCancel={() => navigateToView('list')}
                                onDraftChange={handleImportDraftChange}
                                importing={importing}
                                accountCategories={accountCategories}
                                onCreateCategory={handleCreateAccountCategory}
                            />
                        ) : (
                            <div className="page page-in">
                                <div className="empty">
                                    <FluentIcon name="inbox" />
                                    <h3>模块建设中</h3>
                                    <p>该工作区模块将在后续阶段接入。</p>
                                </div>
                            </div>
                        )}

                        </React.Fragment>
                        {/* 持久挂载助手，切换左侧视图不中断生成；contents 保持工具栏相对滚动容器吸顶 */}
                        {(agentMounted || view === 'agent') && (
                            <div style={{ display: view === 'agent' ? 'contents' : 'none' }}>
                                <AgentView
                                    key={generation}
                                    isActiveView={view === 'agent'}
                                    onNotify={showNotification}
                                    onOpenSystemSettings={(tab = 'ai') => setSystemSettingsDialog({ isOpen: true, tab })}
                                    onOverviewChanged={handleAgentDataChanged}
                                    settingsVersion={agentSettingsVersion}
                                    reloadVersion={agentReloadVersion}
                                />
                            </div>
                        )}
                        {/* 持久挂载懒加载终端，切换左侧视图不中断已连会话 */}
                        {terminalMounted && (
                            <div style={{ display: view === 'terminal' ? 'block' : 'none', height: '100%' }}>
                                <Suspense
                                    fallback={
                                        <div className="page">
                                            <div className="group p-8 text-center text-xs gm-text-2">
                                                正在加载 SSH 终端组件...
                                            </div>
                                        </div>
                                    }
                                >
                                    <TerminalView
                                        key={generation}
                                        isCurrent={isCurrent}
                                        settingsOpen={systemSettingsDialog.isOpen}
                                        servers={serversCache}
                                        darkMode={darkMode}
                                        isActiveView={view === 'terminal'}
                                        pendingOpenServer={pendingTerminalTarget}
                                        onConsumePendingOpen={consumePendingTerminalTarget}
                                        onNotify={showNotification}
                                        onNavigateServers={() => navigateToView('servers')}
                                    />
                                </Suspense>
                            </div>
                        )}
                    </div>
                </main>
            </div>

            <div className="scrim" hidden={!navOpen} onClick={closeNav} />

            {/* Liquid Glass Notification Toast */}
            {notification && (
                <div
                    key={notification.id}
                    className={`gm-toast toast glass ${
                        notification.type === 'error'
                            ? 'gm-toast-error is-error'
                            : notification.type === 'warning'
                                ? 'gm-toast-warning is-warning'
                                : notification.type === 'info'
                                    ? 'gm-toast-info'
                                    : 'gm-toast-success'
                    }`}
                    data-lens="cap"
                    role="status"
                >
                    <FluentIcon
                        name={
                            notification.type === 'error' || notification.type === 'warning'
                                ? 'warning'
                                : notification.type === 'info'
                                    ? 'alert'
                                    : 'checkCircle'
                        }
                        filled
                        style={notification.type === 'info' ? { color: 'var(--accent)' } : undefined}
                    />
                    <span className="text-[13px] font-medium">{notification.msg}</span>
                    {notification.allowUndo && deletedAccounts.length > 0 && (
                        <button type="button" onClick={undoDelete} className="gm-toast-action">
                            撤回
                        </button>
                    )}
                    <span className="gm-toast-bar" aria-hidden="true" />
                </div>
            )}

            {/* Edit Modal */}
            <EditModal
                account={editingAccount}
                accountCategories={accountCategories}
                onCreateCategory={handleCreateAccountCategory}
                onClose={() => setEditingAccount(null)}
                onSubmit={handleUpdate}
                isSaving={savingEdit}
                onNotify={showNotification}
                onBrowserStateChanged={handleBrowserStateChanged}
                isAutomating={Boolean(editingAccount && globalAutomatingAccountIds.has(editingAccount.id))}
                onOpenRotateSecurity={(acc) => {
                    if (!isCurrent()) return;
                    setEditingAccount(null);
                    setView('list');
                    setPendingRotateAccountRequest(prev => ({ account: acc, seq: (prev?.seq || 0) + 1 }));
                }}
            />

            {/* 全局后台自动化悬浮进度胶囊（切离账号库视图后仍常驻提醒） */}
            <AutomationFloatingPill
                isModalOpen={view === 'list' && automationModalOpen}
                job={globalAutomation.job}
                isRunning={globalAutomation.isRunning}
                isPaused={globalAutomation.isPaused}
                waitingHumanItems={globalAutomation.waitingHumanItems}
                liftAboveFloatbar={view === 'list' && listFloatbarVisible}
                onOpenModal={openAutomationCenterFromPill}
            />

            <UpdateDialog updater={updater} />

            <BrowserSettingsDialog
                isOpen={browserSettingsDialog.isOpen}
                firstRun={browserSettingsDialog.firstRun}
                onClose={closeBrowserSettings}
                onNotify={showNotification}
                onBrowserStateChanged={handleBrowserStateChanged}
            />

            <SystemSettingsDialog
                monitor={monitor}
                generation={generation}
                isOpen={systemSettingsDialog.isOpen}
                initialTab={systemSettingsDialog.tab}
                themeMode={themeMode}
                onChangeThemeMode={handleChangeThemeMode}
                onClose={() => setSystemSettingsDialog(prev => ({ ...prev, isOpen: false }))}
                onNotify={showNotification}
                onAgentSettingsSaved={() => setAgentSettingsVersion(v => v + 1)}
                onBackupRestored={() => {
                    if (!isCurrent()) return;
                    showNotification('备份恢复成功，正在刷新本地数据');
                    generationRef.current++;
                    latestLoadRequestIdRef.current++;
                    summaryRequestRef.current++;
                    probeRequestRef.current++;
                    clearTimeout(automationSilentRefreshTimerRef.current);
                    clearTimeout(writesRef.current.timer);
                    writesRef.current = { depth: 0, patches: new Map() };
                    requestedSearchRef.current = failedSearchRef.current = null;
                    fullRequestPendingRef.current = false;
                    accountCategoriesRef.current = [];
                    setAccountCategories([]);
                    setWorkspaceOverview(null);
                    setPaymentCardsCache([]);
                    setServersCache([]);
                    setPendingTerminalTarget(null);
                    setGroupFilter(null);
                    setSearch('');
                    setDebouncedSearch('');
                    setGlobalAutomation({});
                    setAutomationModalOpen(false);
                    setListFloatbarVisible(false);
                    setPendingListAction(null);
                    setPendingRotateAccountRequest(null);
                    closeBrowserSettings(false);
                    setImporting(false);
                    setLoading(false);
                    setAccountsFailed(false);
                    setSummaryFailed(false);
                    setHomeSummary(null);
                    setLoadedSearch(null);
                    setAccounts([]);
                    setFullAccounts(null);
                    setAllKnownAccountsById({});
                    setDeletedAccounts([]);
                    setEditingAccount(null);
                    savingEditRef.current = null;
                    setSavingEdit(false);
                    setHomeAccountProbes({});
                    setProbeVersion(v => v + 1);
                    setAgentReloadVersion(v => v + 1);
                }}
            />

            <CloseConfirmDialog
                isOpen={closeDialogOpen}
                onClose={() => setCloseDialogOpen(false)}
                onNotify={showNotification}
            />
        </div>
    );
};

const App = () => (
    <LiquidGlassProvider>
        <AppShell />
    </LiquidGlassProvider>
);

export default App;
