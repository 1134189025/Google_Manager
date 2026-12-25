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
import ServersView from './components/ServersView';
import AgentView from './components/AgentView';
import EditModal from './components/EditModal';
import BrowserSettingsDialog from './components/BrowserSettingsDialog';
import SystemSettingsDialog from './components/SystemSettingsDialog';
import CloseConfirmDialog from './components/CloseConfirmDialog';
import UpdateDialog from './components/UpdateDialog';
import { AutomationFloatingPill } from './components/AutomationCenterModal';
import { FluentIcon, LiquidGlassProvider, useLiquidGlass } from './components/glass';
import { isTauriRuntime } from './utils/tauriRuntime';

const TerminalView = lazy(() => import('./components/TerminalView'));
import useAppUpdater from './hooks/useAppUpdater';
import useBrowserStatus from './hooks/useBrowserStatus';
import useBrowserAutomation from './hooks/useBrowserAutomation';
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

const AppShell = () => {
    const updater = useAppUpdater();
    const { navOpen, closeNav, scrolled, setScrolled } = useLiquidGlass();
    const scrollerRef = useRef(null);

    const [view, setView] = useState('home');
    const [accounts, setAccounts] = useState([]);
    const [allKnownAccountsById, setAllKnownAccountsById] = useState({});
    const [search, setSearch] = useState('');
    const [debouncedSearch, setDebouncedSearch] = useState('');
    const [groupFilter, setGroupFilter] = useState(null);
    const [notification, setNotification] = useState(null);
    const [loading, setLoading] = useState(true);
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
        setProbeVersion(v => v + 1);
    }, []);

    const updateHomeMembershipProbe = useCallback(probe => {
        if (probe?.accountId == null) return;
        setHomeAccountProbes(current => ({ ...current, [probe.accountId]: probe }));
    }, []);

    const refreshHomeAccountProbes = useCallback(async () => {
        if (typeof api?.getAccountProbes !== 'function') return true;
        try {
            const res = await api.getAccountProbes();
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

    const refreshOverview = useCallback(async () => {
        if (typeof api?.getWorkspaceOverview !== 'function') return true;
        try {
            const res = await api.getWorkspaceOverview();
            if (res?.success && res.data) {
                setWorkspaceOverview(res.data);
                return true;
            }
            return res ? res.success !== false : true;
        } catch {
            // 测试 mock 未提供扩展接口时静默跳过
            return false;
        }
    }, []);

    const refreshAccountCategories = useCallback(async () => {
        if (typeof api?.getAccountCategories !== 'function') return [];
        try {
            const res = await api.getAccountCategories();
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
    const [closeDialogOpen, setCloseDialogOpen] = useState(false);
    const browserSettingsResolveRef = useRef(null);

    const openBrowserSettings = useCallback(({ firstRun = false } = {}) => new Promise(resolve => {
        browserSettingsResolveRef.current?.(false);
        browserSettingsResolveRef.current = resolve;
        setBrowserSettingsDialog({ isOpen: true, firstRun });
    }), []);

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

    // --- 加载账号数据 ---
    useEffect(() => {
        loadAccounts(debouncedSearch);
    }, [debouncedSearch]);

    useEffect(() => {
        refreshOverview();
    }, [refreshOverview, accounts.length]);

    useEffect(() => {
        refreshFxRate(false);
        refreshAccountCategories();
    }, [refreshFxRate, refreshAccountCategories]);

    useEffect(() => {
        if (view === 'ai' && typeof api?.getPaymentCards === 'function') {
            api.getPaymentCards().then(res => {
                if (res?.success && Array.isArray(res.data)) setPaymentCardsCache(res.data);
            }).catch(() => {});
        }
        if ((view === 'domains' || view === 'servers' || view === 'terminal') && typeof api?.getServers === 'function') {
            api.getServers().then(res => {
                if (res?.success && Array.isArray(res.data)) setServersCache(res.data);
            }).catch(() => {});
        }
        if (view === 'terminal') {
            setTerminalMounted(true);
        }
    }, [view]);

    // --- Helpers ---
    const showNotification = useCallback((msg, type = 'success', options = {}) => {
        setNotification({ msg, type, allowUndo: Boolean(options?.allowUndo), id: Date.now() });

        if (notificationTimerRef.current) {
            clearTimeout(notificationTimerRef.current);
        }

        notificationTimerRef.current = setTimeout(() => {
            setNotification(null);
            notificationTimerRef.current = null;
        }, 5000);
    }, []);

    const upsertAccount = useCallback((updatedAccount) => {
        if (!updatedAccount || updatedAccount.id == null) return;
        const targetId = updatedAccount.id;
        setAccounts((prev) => {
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
    }, []);

    const refreshAccountsSilently = useCallback(async (searchValue = activeSearchRef.current) => {
        const requestId = ++latestLoadRequestIdRef.current;
        try {
            const data = await api.getAccounts(searchValue);
            if (requestId !== latestLoadRequestIdRef.current) return;
            setAccounts(data);
            const list = Array.isArray(data) ? data : [];
            const hasSearch = Boolean(String(searchValue ?? '').trim());
            const byId = new Map();
            for (const acc of list) {
                if (acc && acc.id != null) byId.set(acc.id, acc);
            }
            setAllKnownAccountsById((prev) => {
                if (!hasSearch) {
                    const next = {};
                    for (const acc of list) {
                        if (acc && acc.id != null) next[acc.id] = acc;
                    }
                    return next;
                }
                const next = { ...prev };
                for (const acc of list) {
                    if (acc && acc.id != null) next[acc.id] = acc;
                }
                return next;
            });
            setEditingAccount((prev) => (
                prev && byId.has(prev.id) ? { ...prev, ...byId.get(prev.id) } : prev
            ));
        } catch (error) {
            if (requestId !== latestLoadRequestIdRef.current) return;
            console.error('静默刷新账号失败:', error);
        }
    }, []);

    const loadAccounts = useCallback(async (searchValue = activeSearchRef.current) => {
        const requestId = ++latestLoadRequestIdRef.current;
        try {
            setLoading(true);
            const data = await api.getAccounts(searchValue);
            if (requestId !== latestLoadRequestIdRef.current) return undefined;
            setAccounts(data);
            const list = Array.isArray(data) ? data : [];
            const hasSearch = Boolean(String(searchValue ?? '').trim());
            setAllKnownAccountsById((prev) => {
                if (!hasSearch) {
                    const next = {};
                    for (const acc of list) {
                        if (acc && acc.id != null) next[acc.id] = acc;
                    }
                    return next;
                }
                const next = { ...prev };
                for (const acc of list) {
                    if (acc && acc.id != null) next[acc.id] = acc;
                }
                return next;
            });
            return list;
        } catch (error) {
            if (requestId !== latestLoadRequestIdRef.current) return undefined;
            console.error('加载账号失败:', error);
            showNotification('加载账号失败', 'error');
            return null;
        } finally {
            if (requestId !== latestLoadRequestIdRef.current) return;
            setLoading(false);
        }
    }, [showNotification]);

    // 首页轮询运行中的浏览器，支撑「活跃浏览器」卡片与统计
    const { browserStatuses: homeBrowserStatuses, refresh: refreshHomeBrowserStatus } = useBrowserStatus({
        accounts,
        getBrowserStatuses: api?.getBrowserStatuses,
        enabled: view === 'home',
    });

    const handleBrowserStateChanged = useCallback(() => {
        setBrowserStatusVersion(v => v + 1);
        refreshHomeBrowserStatus();
    }, [refreshHomeBrowserStatus]);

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
        if (probe && probe.accountId != null) {
            setHomeAccountProbes(prev => ({
                ...prev,
                [probe.accountId]: prev[probe.accountId]
                    ? { ...prev[probe.accountId], ...probe }
                    : probe,
            }));
        }
        bumpProbeVersion();
    }, [bumpProbeVersion]);

    const handleGlobalAutomationAccountSynced = useCallback((updatedAccount) => {
        if (updatedAccount && typeof updatedAccount === 'object' && updatedAccount.id != null) {
            upsertAccount(updatedAccount);
        } else {
            scheduleAutomationSilentRefresh();
        }
        bumpProbeVersion();
    }, [upsertAccount, scheduleAutomationSilentRefresh, bumpProbeVersion]);

    // 将浏览器自动化事件监听与悬浮胶囊提升至 App 层，切换左侧任意视图不中断实时同步与人工验证提醒
    const globalAutomation = useBrowserAutomation({
        onProbeUpdated: handleGlobalAutomationProbeUpdated,
        onAccountSynced: handleGlobalAutomationAccountSynced,
        onNotify: showNotification,
        onBrowserStateChanged: handleBrowserStateChanged,
    });

    const globalAutomatingAccountIds = useMemo(() => {
        const set = new Set();
        const jobStatus = globalAutomation.job?.status;
        const jobActive = jobStatus === 'running' || jobStatus === 'paused' || jobStatus === 'stopping';
        const items = Array.isArray(globalAutomation.job?.items) ? globalAutomation.job.items : [];
        for (const item of items) {
            const st = item?.status;
            if (item?.accountId == null || !st) continue;
            if (st === 'succeeded' || st === 'skipped' || st === 'failed' || st === 'cancelled') continue;
            if (st === 'pending' && !jobActive) continue;
            set.add(item.accountId);
        }
        return set;
    }, [globalAutomation.job?.items, globalAutomation.job?.status]);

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
        if (!server) return;
        terminalTargetSeqRef.current += 1;
        setPendingTerminalTarget({ server, serverId: server.id, seq: terminalTargetSeqRef.current });
        setTerminalMounted(true);
        setView('terminal');
    }, []);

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
    }, [triggerSearchAction, triggerImportAction, triggerExportAction]);

    // 首页点击活跃浏览器条目切回/打开浏览器
    const handleHomeOpenBrowser = useCallback(async (acc) => {
        try {
            const settingsResult = await api.getBrowserSettings();
            if (settingsResult.success && !settingsResult.data?.configured) {
                const saved = await openBrowserSettings({ firstRun: true });
                if (!saved) return;
            }
            const result = await api.openAccountBrowser(acc.id);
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
        if (typeof api?.createAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const res = await api.createAccountCategory(input);
        if (res?.success && res.data) {
            await refreshAccountCategories();
            showNotification(`已添加分类「${res.data.name}」`);
        }
        return res;
    }, [refreshAccountCategories, showNotification]);

    const handleUpdateAccountCategory = useCallback(async (id, input) => {
        if (typeof api?.updateAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const prev = accountCategories.find(c => c.id === id);
        const res = await api.updateAccountCategory(id, input);
        if (res?.success && res.data) {
            if (prev && groupFilter && groupFilter.toLowerCase() === prev.name.toLowerCase() && res.data.name !== prev.name) {
                setGroupFilter(res.data.name);
            }
            await Promise.all([refreshAccountCategories(), loadAccounts(activeSearchRef.current)]);
            showNotification(`已更新分类「${res.data.name}」`);
        }
        return res;
    }, [accountCategories, groupFilter, loadAccounts, refreshAccountCategories, showNotification]);

    const handleAgentDataChanged = useCallback(async () => {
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
                            const fullAccounts = await api.getAccounts('');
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
    }, [bumpProbeVersion, loadAccounts, refreshAccountCategories, refreshHomeAccountProbes, refreshOverview]);

    const handleDeleteAccountCategory = useCallback(async (id, categoryName) => {
        if (typeof api?.deleteAccountCategory !== 'function') {
            return { success: false, message: '当前环境不支持分类管理' };
        }
        const res = await api.deleteAccountCategory(id);
        if (res?.success) {
            if (categoryName && groupFilter && groupFilter.toLowerCase() === categoryName.toLowerCase()) {
                setGroupFilter(null);
            }
            await Promise.all([refreshAccountCategories(), loadAccounts(activeSearchRef.current)]);
            showNotification(`已删除分类「${categoryName || ''}」`);
        }
        return res;
    }, [groupFilter, loadAccounts, refreshAccountCategories, showNotification]);

    // 撤回删除
    const undoDelete = async () => {
        if (deletedAccounts.length === 0) return;
        try {
            const restoreResults = await Promise.allSettled(
                deletedAccounts.map(acc => api.restoreAccount(acc.id))
            );
            const successCount = restoreResults.filter(
                item => item.status === 'fulfilled' && item.value?.success
            ).length;

            if (successCount > 0) {
                await loadAccounts();
                bumpProbeVersion();
                showNotification(`已撤回 ${successCount} 个账号的删除`);
            } else {
                showNotification('撤回失败', 'error');
            }
        } catch (error) {
            console.error('撤回删除失败:', error);
            showNotification('撤回失败', 'error');
        }
        setDeletedAccounts([]);
    };

    const toggleStatus = async (id, nextStatus) => {
        try {
            const result = nextStatus
                ? await api.toggleStatus(id, nextStatus)
                : await api.toggleStatus(id);
            if (result.success) {
                setAccounts(prev => prev.map(acc =>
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
            console.error('切换状态失败:', error);
            showNotification('切换状态失败', 'error');
        }
    };

    // --- Handlers ---
    const handleDelete = async (id) => {
        try {
            const accountToDelete = accounts.find(acc => acc.id === id);

            const result = await api.deleteAccount(id);
            if (result.success) {
                if (accountToDelete) {
                    setDeletedAccounts([accountToDelete]);
                }
                setAccounts(prevAccounts => prevAccounts.filter(acc => acc.id !== id));
                setAllKnownAccountsById(prev => {
                    if (!(id in prev)) return prev;
                    const next = { ...prev };
                    delete next[id];
                    return next;
                });
                setTimeout(() => showNotification('账号已删除', 'success', { allowUndo: Boolean(accountToDelete) }), 0);
            } else {
                showNotification(result.message || '删除失败', 'error');
            }
        } catch (error) {
            console.error('删除失败:', error);
            showNotification('删除失败', 'error');
        }
    };

    const handleUpdate = async (e, submitMeta = null) => {
        e.preventDefault();
        if (!editingAccount) return;
        if (globalAutomatingAccountIds.has(editingAccount.id)) {
            showNotification('该账号正在执行浏览器自动化任务，已阻止覆盖保存', 'warning');
            return;
        }
        const formData = new FormData(e.target);
        const statusValue = formData.get('status');
        const latestAccount = accounts.find(acc => acc.id === editingAccount.id)
            || allKnownAccountsById[editingAccount.id]
            || editingAccount;
        const passwordDirty = submitMeta ? Boolean(submitMeta.passwordDirty) : true;
        const secretDirty = submitMeta ? Boolean(submitMeta.secretDirty) : true;
        const updated = {
            email: formData.get('email'),
            ...(passwordDirty ? { password: formData.get('password') } : {}),
            recovery: formData.get('recovery'),
            phone: normalizePhoneNumber(formData.get('phone') || '') || '',
            ...(secretDirty ? { secret: (formData.get('secret') || '').replace(/\s/g, '') } : {}),
            smsUrl: normalizeSmsUrlInput(formData.get('smsUrl') || ''),
            regYear: formData.get('regYear'),
            country: formData.get('country'),
            groupName: joinMultiValueLines(splitDelimitedGroupNames(formData.get('groupName') ?? latestAccount.groupName ?? '')),
            remark: normalizeMultiValueValue('remark', formData.get('remark') ?? ''),
            ...(statusValue ? { status: statusValue } : {}),
        };

        try {
            const prevEmail = String(latestAccount.email || '').trim().toLowerCase();
            const nextEmail = String(updated.email || '').trim().toLowerCase();
            const statusChanged = Boolean(updated.status && updated.status !== latestAccount.status);
            const result = await api.updateAccount(editingAccount.id, updated);
            if (result.success) {
                setAccounts(prev => prev.map(acc =>
                    acc.id === editingAccount.id ? result.data : acc
                ));
                if (result.data && result.data.id != null) {
                    setAllKnownAccountsById(prev => ({ ...prev, [result.data.id]: result.data }));
                }
                if (prevEmail !== nextEmail || statusChanged) {
                    bumpProbeVersion();
                }
                showNotification('账号信息已更新');
            } else {
                showNotification(result.message || '更新失败', 'error');
            }
        } catch (error) {
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
        }
        setEditingAccount(null);
    };

    const handleImport = async (importedList) => {
        if (importing) return;
        setImporting(true);
        try {
            const result = await api.batchImport(importedList);
            if (result.success) {
                setView('list');
                setSearch('');
                setGroupFilter(null);
                await loadAccounts('');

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
            console.error('导入失败:', error);
            showNotification('导入失败', 'error');
        } finally {
            setImporting(false);
        }
    };

    // 行内编辑保存
    const handleInlineEdit = async (id, field, value) => {
        try {
            const account = accounts.find(acc => acc.id === id);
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

            const result = await api.updateAccount(id, { [field]: normalizedValue });
            if (result.success) {
                const updatedAccount = result.data || { ...account, [field]: normalizedValue };
                setAccounts(prevAccounts =>
                    prevAccounts.map(acc => (acc.id === id ? updatedAccount : acc))
                );
                if (updatedAccount && updatedAccount.id != null) {
                    setAllKnownAccountsById(prev => ({ ...prev, [updatedAccount.id]: updatedAccount }));
                }
                if (field === 'email') {
                    bumpProbeVersion();
                }
                showNotification(field + ' 已更新');
                return true;
            } else {
                showNotification(result.message || '更新失败', 'error');
                return false;
            }
        } catch (error) {
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
            return false;
        }
    };

    const handleInlineEditMany = async (id, patch) => {
        try {
            const account = accounts.find(acc => acc.id === id);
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

            const result = await api.updateAccount(id, payload);
            if (result.success) {
                const updatedAccount = result.data || { ...account, ...payload };
                setAccounts(prevAccounts =>
                    prevAccounts.map(acc => (acc.id === id ? updatedAccount : acc))
                );
                if (updatedAccount && updatedAccount.id != null) {
                    setAllKnownAccountsById(prev => ({ ...prev, [updatedAccount.id]: updatedAccount }));
                }
                if (Object.prototype.hasOwnProperty.call(payload, 'email')) {
                    bumpProbeVersion();
                }
                showNotification('账号信息已更新');
                return true;
            }

            showNotification(result.message || '更新失败', 'error');
            return false;
        } catch (error) {
            console.error('更新失败:', error);
            showNotification('更新失败', 'error');
            return false;
        }
    };

    const handleBatchDelete = async (ids) => {
        const idsArray = Array.from(ids);
        const accountsToDelete = accounts.filter(acc => idsArray.includes(acc.id));

        const deletePromises = idsArray.map(id =>
            api.deleteAccount(id)
                .then(result => ({ id, success: result.success }))
                .catch(error => {
                    console.error(`删除账号 ${id} 失败:`, error);
                    return { id, success: false, error };
                })
        );

        const results = await Promise.allSettled(deletePromises);
        const successfulIds = results
            .filter(r => r.status === 'fulfilled' && r.value.success)
            .map(r => r.value.id);

        if (successfulIds.length > 0) {
            const deletedItems = accountsToDelete.filter(acc => successfulIds.includes(acc.id));
            setDeletedAccounts(deletedItems);
            setAccounts(prevAccounts =>
                prevAccounts.filter(acc => !successfulIds.includes(acc.id))
            );
            setAllKnownAccountsById(prev => {
                const next = { ...prev };
                for (const id of successfulIds) {
                    delete next[id];
                }
                return next;
            });
            setTimeout(() => showNotification(`已删除 ${successfulIds.length} 个账号`, 'success', { allowUndo: deletedItems.length > 0 }), 0);
        }

        const failedCount = results.length - successfulIds.length;
        if (failedCount > 0) {
            showNotification(`${failedCount} 个账号删除失败`, 'error');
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
                    accountsCount={accounts.length}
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
                        {view === 'home' ? (
                            <HomeView
                                accounts={accounts}
                                accountCategories={accountCategories}
                                browserStatuses={homeBrowserStatuses}
                                accountProbes={homeAccountProbes}
                                overview={workspaceOverview}
                                fxInfo={fxInfo}
                                onRefreshFxRate={refreshFxRate}
                                loading={loading}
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
                                googleAccounts={accounts}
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
                                fxRate={fxInfo.rate}
                                onNotify={showNotification}
                                onOverviewChanged={() => {
                                    refreshOverview();
                                    if (typeof api?.getServers === 'function') {
                                        api.getServers().then(res => {
                                            if (res?.success && Array.isArray(res.data)) setServersCache(res.data);
                                        }).catch(() => {});
                                    }
                                }}
                                onOpenTerminal={handleOpenTerminalForServer}
                                onOpenSystemSettings={(tab = 'monitor') => setSystemSettingsDialog({ isOpen: true, tab })}
                            />
                        ) : view === 'agent' ? (
                            <AgentView
                                onNotify={showNotification}
                                onOpenSystemSettings={(tab = 'ai') => setSystemSettingsDialog({ isOpen: true, tab })}
                                onOverviewChanged={handleAgentDataChanged}
                                settingsVersion={agentSettingsVersion}
                                reloadVersion={agentReloadVersion}
                            />
                        ) : view === 'terminal' ? null : view === 'list' ? (
                            <AccountListView
                                accounts={filteredAccounts}
                                allAccounts={accounts}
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
                                onEdit={setEditingAccount}
                                onDelete={handleDelete}
                                onBatchDelete={handleBatchDelete}
                                onInlineEdit={handleInlineEdit}
                                onInlineEditMany={handleInlineEditMany}
                                onRefreshAccounts={loadAccounts}
                                onUpsertAccount={upsertAccount}
                                onSilentRefreshAccounts={refreshAccountsSilently}
                                loading={loading}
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
                    {notification.allowUndo && deletedAccounts.length > 0 && notification.type === 'success' && (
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
                onNotify={showNotification}
                onBrowserStateChanged={handleBrowserStateChanged}
                isAutomating={Boolean(editingAccount && globalAutomatingAccountIds.has(editingAccount.id))}
                onOpenRotateSecurity={(acc) => {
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
                isOpen={systemSettingsDialog.isOpen}
                initialTab={systemSettingsDialog.tab}
                themeMode={themeMode}
                onChangeThemeMode={handleChangeThemeMode}
                onClose={() => setSystemSettingsDialog(prev => ({ ...prev, isOpen: false }))}
                onNotify={showNotification}
                onAgentSettingsSaved={() => setAgentSettingsVersion(v => v + 1)}
                onBackupRestored={() => {
                    loadAccounts('');
                    refreshOverview();
                    refreshAccountCategories();
                    bumpProbeVersion();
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
