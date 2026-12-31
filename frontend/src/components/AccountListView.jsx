import { useMemo, useState, useCallback, useEffect, useLayoutEffect, useRef } from 'react';
import { save } from '@tauri-apps/plugin-dialog';
import {
    FluentIcon,
    GlassButton,
    GlassSearch,
    PageToolbar,
} from './glass';
import Pagination from './Pagination';
import usePagination from '../hooks/usePagination';
import useInlineEdit from '../hooks/useInlineEdit';
import useAccountSelection from '../hooks/useAccountSelection';
import useTwoFA from '../hooks/useTwoFA';
import useSmsCodes from '../hooks/useSmsCodes';
import useBrowserStatus, { queryBrowserStatuses } from '../hooks/useBrowserStatus';
import useAccountProbes from '../hooks/useAccountProbes';
import useBrowserAutomation from '../hooks/useBrowserAutomation';
import { getAutomationLocks } from '../utils/automationState';
import HistoryDrawer from './HistoryDrawer';
import ExportDialog from './ExportDialog';
import PromptDialog from './PromptDialog';
import AccountCategoryDialog from './AccountCategoryDialog';
import AccountProbeDialog from './AccountProbeDialog';
import AccountProbeSettingsDialog from './AccountProbeSettingsDialog';
import AutomationCenterModal, { AutomationFloatingPill } from './AutomationCenterModal';
import BatchToolbar from './BatchToolbar';
import AccountTable from './AccountTable';
import api from '../services/api';
import {
    computeProbeSortScore,
    matchesProbeFilter,
    PROBE_QUICK_FILTERS,
} from '../utils/accountProbeUtils';
import {
    getCategoryColorMeta,
    joinMultiValueLines,
    splitDelimitedGroupNames,
    splitGroupNameValues,
    splitMultiValueLines,
    UNCATEGORIZED_FILTER_KEY,
} from '../utils/multiValueField';
import {
    describeClearCacheResult,
    describeResetProfilesResult,
    hasResetProfilesIssue,
} from '../utils/browserUtils';
import { ACCOUNT_STATUS_RANK } from '../utils/accountStatus';
import { isTauriRuntime } from '../utils/tauriRuntime';
import { confirmDialog, messageDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';

const REUSABLE_INLINE_FIELDS = ['recovery', 'phone', 'groupName', 'remark', 'regYear', 'country'];
const DEFAULT_EXPORT_CATEGORY_LABEL_TEMPLATE = '{index}. {groupField}: {groupValue}（共 {count} 条）';
const DEFAULT_EXPORT_CONFIG = Object.freeze({
    separator: '----',
    fields: ['email', 'password', 'recovery', 'secret'],
    includeStats: true,
    accountOrder: {
        field: 'id',
        direction: 'desc',
    },
    categorySort: {
        field: '',
        direction: 'asc',
    },
    categoryLabelTemplate: DEFAULT_EXPORT_CATEGORY_LABEL_TEMPLATE,
});

const buildEmptyRecentValues = () =>
    Object.fromEntries(REUSABLE_INLINE_FIELDS.map(field => [field, []]));

const extractReusableCandidates = (field, value, knownCategories = null) => {
    if (!REUSABLE_INLINE_FIELDS.includes(field)) return [];
    if (value === null || value === undefined) return [];
    return splitMultiValueLines(field, value, knownCategories);
};

const normalizeSortDirection = (direction, fallbackDirection) =>
    direction === 'asc' || direction === 'desc' ? direction : fallbackDirection;

const pad2 = (value) => String(value).padStart(2, '0');

/** 本机日期 YYYY-MM-DD（toISOString 是 UTC，东八区凌晨会得到前一天） */
const formatLocalDate = (date) =>
    `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;

/** 路径中的文件名（兼容 / 与 \） */
const baseName = (path) => String(path || '').split(/[\\/]/).pop();

const normalizeExportConfig = (rawConfig) => {
    const rawFields = Array.isArray(rawConfig?.fields)
        ? rawConfig.fields.filter(field => typeof field === 'string' && field.trim() !== '')
        : [];

    const separator = typeof rawConfig?.separator === 'string' && rawConfig.separator !== ''
        ? rawConfig.separator
        : DEFAULT_EXPORT_CONFIG.separator;

    const includeStats = typeof rawConfig?.includeStats === 'boolean'
        ? rawConfig.includeStats
        : DEFAULT_EXPORT_CONFIG.includeStats;

    const accountOrderField = typeof rawConfig?.accountOrder?.field === 'string'
        ? rawConfig.accountOrder.field
        : DEFAULT_EXPORT_CONFIG.accountOrder.field;

    const categorySortField = typeof rawConfig?.categorySort?.field === 'string'
        ? rawConfig.categorySort.field
        : DEFAULT_EXPORT_CONFIG.categorySort.field;

    const categoryLabelTemplate = typeof rawConfig?.categoryLabelTemplate === 'string'
        && rawConfig.categoryLabelTemplate.trim() !== ''
        ? rawConfig.categoryLabelTemplate
        : DEFAULT_EXPORT_CONFIG.categoryLabelTemplate;

    return {
        separator,
        fields: rawFields.length > 0 ? rawFields : [...DEFAULT_EXPORT_CONFIG.fields],
        includeStats,
        accountOrder: {
            field: accountOrderField,
            direction: normalizeSortDirection(
                rawConfig?.accountOrder?.direction,
                DEFAULT_EXPORT_CONFIG.accountOrder.direction
            ),
        },
        categorySort: {
            field: categorySortField,
            direction: normalizeSortDirection(
                rawConfig?.categorySort?.direction,
                DEFAULT_EXPORT_CONFIG.categorySort.direction
            ),
        },
        categoryLabelTemplate,
    };
};

/**
 * 账号列表视图组件（主容器）
 */
const AccountListView = ({
    accounts,
    allAccounts = accounts, // 显式传 null 表示完整列表不可用
    knownAccountsById = null,
    accountCategories = [],
    onCreateCategory,
    onUpdateCategory,
    onDeleteCategory,
    search,
    setSearch,
    groupFilter,
    setGroupFilter,
    allGroups,
    copyToClipboard,
    twoFACodes: externalTwoFACodes,
    toggleStatus,
    onEdit,
    onDelete,
    onInlineEdit,
    onInlineEditMany,
    onBatchDelete,
    onBeginAccountBatch,
    onRefreshAccounts,
    onUpsertAccount,
    onSilentRefreshAccounts,
    loading,
    resultReady: queryReady = true,
    resultFailed = false,
    onRetrySearch,
    onSearchChange,
    onNotify,
    openBrowserSettings,
    browserStatusVersion = 0,
    onBrowserStateChanged,
    probeVersion = 0,
    onProbeStateChanged,
    onMembershipProbeUpdated,
    pendingAction = null,
    onConsumePendingAction,
    pendingRotateAccountRequest = null,
    onConsumePendingRotateAccount,
    externalAutomation = null,
    onAutomationModalOpenChange,
    onFloatbarVisibleChange,
}) => {
    const [sortConfig, setSortConfig] = useState({ key: null, direction: null });
    const [probeFilter, setProbeFilter] = useState('all');
    const [probeDialogAccountId, setProbeDialogAccountId] = useState(null);
    const [probeSettingsOpen, setProbeSettingsOpen] = useState(false);
    const resultReady = queryReady && !loading && !resultFailed;
    const [automationModal, setAutomationModal] = useState({
        isOpen: false,
        mode: 'full_probe',
        scope: 'filtered',
        initialViewMode: 'auto',
        singleTargetAccountId: null,
        openSeq: 0,
    });
    const [inlineRecentValuesByField, setInlineRecentValuesByField] = useState(() => buildEmptyRecentValues());
    const [categoryDialogOpen, setCategoryDialogOpen] = useState(false);
    const searchInputRef = useRef(null);
    const handledActionIdRef = useRef(0);
    const handledRotateSeqRef = useRef(0);
    const silentRefreshTimerRef = useRef(null);

    const knownCategoryNames = useMemo(
        () => accountCategories.map(cat => cat.name).filter(Boolean),
        [accountCategories],
    );

    const categoryColorMap = useMemo(() => {
        const map = {};
        for (const cat of accountCategories) {
            if (cat?.name) map[cat.name] = cat.color || 'blue';
        }
        return map;
    }, [accountCategories]);

    const fullListReady = Array.isArray(allAccounts);
    // 完整列表不可用时仅用于查找和校验已加载的账号，不能当作「全部账号」或计数来源
    const countSourceAccounts = fullListReady ? allAccounts : accounts;

    const { categoryCounts, uncategorizedCount, adHocTags } = useMemo(() => {
        const counts = {};
        let uncategorized = 0;
        const formalByLower = new Map();
        for (const name of knownCategoryNames) {
            formalByLower.set(name.toLowerCase(), name);
        }
        const adHocSet = new Set();
        const adHocLowerSet = new Set();

        for (const acc of countSourceAccounts) {
            const tags = splitGroupNameValues(acc?.groupName, knownCategoryNames);
            if (tags.length === 0) {
                uncategorized += 1;
                continue;
            }
            const accountCountedKeys = new Set();
            for (const tag of tags) {
                const lower = tag.toLowerCase();
                const canonical = formalByLower.get(lower) || tag;
                if (!accountCountedKeys.has(canonical.toLowerCase())) {
                    accountCountedKeys.add(canonical.toLowerCase());
                    counts[canonical] = (counts[canonical] || 0) + 1;
                }
                if (!formalByLower.has(lower) && !adHocLowerSet.has(lower)) {
                    adHocLowerSet.add(lower);
                    adHocSet.add(tag);
                }
            }
        }

        return {
            categoryCounts: counts,
            uncategorizedCount: uncategorized,
            adHocTags: Array.from(adHocSet).sort((a, b) => a.localeCompare(b, 'zh-CN', { sensitivity: 'base' })),
        };
    }, [countSourceAccounts, knownCategoryNames]);

    const mergedGroups = useMemo(() => {
        const seenLower = new Set();
        const list = [];
        for (const name of knownCategoryNames) {
            const lower = name.toLowerCase();
            if (!seenLower.has(lower)) {
                seenLower.add(lower);
                list.push(name);
            }
        }
        for (const name of (allGroups || [])) {
            const lower = String(name || '').toLowerCase();
            if (name && !seenLower.has(lower)) {
                seenLower.add(lower);
                list.push(name);
            }
        }
        return list;
    }, [knownCategoryNames, allGroups]);

    // 错误提示：优先用右上角提示条，没有时退回系统提示框
    const notifyError = useCallback((msg) => {
        if (onNotify) {
            onNotify(msg, 'error');
        } else {
            messageDialog(msg, { kind: 'error' });
        }
    }, [onNotify]);

    const [isBatchProcessing, setIsBatchProcessing] = useState(false);
    const isBatchProcessingRef = useRef(false);

    useEffect(() => () => {
        if (silentRefreshTimerRef.current) {
            clearTimeout(silentRefreshTimerRef.current);
            silentRefreshTimerRef.current = null;
        }
    }, []);

    const scheduleSilentRefreshAccounts = useCallback(() => {
        if (typeof onSilentRefreshAccounts === 'function') {
            if (silentRefreshTimerRef.current) {
                clearTimeout(silentRefreshTimerRef.current);
            }
            silentRefreshTimerRef.current = setTimeout(() => {
                silentRefreshTimerRef.current = null;
                onSilentRefreshAccounts();
            }, 400);
        } else {
            onRefreshAccounts?.();
        }
    }, [onSilentRefreshAccounts, onRefreshAccounts]);

    const handleProbeAccountSynced = useCallback((updatedAccount) => {
        if (updatedAccount && typeof updatedAccount === 'object' && updatedAccount.id != null) {
            if (typeof onUpsertAccount === 'function') {
                onUpsertAccount(updatedAccount);
            } else {
                onRefreshAccounts?.();
            }
        } else {
            scheduleSilentRefreshAccounts();
        }
        onProbeStateChanged?.();
    }, [onUpsertAccount, onRefreshAccounts, scheduleSilentRefreshAccounts, onProbeStateChanged]);

    const accountProbes = useAccountProbes({
        accounts: countSourceAccounts,
        probeVersion,
        onAccountSynced: handleProbeAccountSynced,
        onNotify,
        isBatchLocked: isBatchProcessing,
    });

    const accountsById = useMemo(() => {
        const map = knownAccountsById && typeof knownAccountsById === 'object'
            ? { ...knownAccountsById }
            : {};
        for (const acc of countSourceAccounts) {
            if (acc && acc.id != null) map[acc.id] = acc;
        }
        return map;
    }, [knownAccountsById, countSourceAccounts]);

    const allAccountIds = useMemo(
        () => countSourceAccounts.map(acc => acc.id),
        [countSourceAccounts],
    );

    const probeFilterCounts = useMemo(() => {
        const counts = {
            all: accounts.length,
            banned: 0,
            verify_required: 0,
            has_colab_cu: 0,
            unprobed: 0,
        };
        for (const acc of accounts) {
            const p = accountProbes.probesById[acc.id];
            if (matchesProbeFilter(p, 'banned')) counts.banned += 1;
            if (matchesProbeFilter(p, 'verify_required')) counts.verify_required += 1;
            if (matchesProbeFilter(p, 'has_colab_cu')) counts.has_colab_cu += 1;
            if (matchesProbeFilter(p, 'unprobed')) counts.unprobed += 1;
        }
        return counts;
    }, [accounts, accountProbes.probesById]);

    const probeFilteredAccounts = useMemo(() => {
        if (!probeFilter || probeFilter === 'all') return accounts;
        return accounts.filter(acc => matchesProbeFilter(accountProbes.probesById[acc.id], probeFilter));
    }, [accounts, accountProbes.probesById, probeFilter]);

    const sortedAccounts = useMemo(() => {
        if (!sortConfig.key || !sortConfig.direction) return probeFilteredAccounts;

        const isEmpty = (value) => value === null || value === undefined || String(value).trim() === '';
        const compareNullableText = (a, b, direction) => {
            const aEmpty = isEmpty(a);
            const bEmpty = isEmpty(b);
            if (aEmpty && bEmpty) return 0;
            if (aEmpty) return direction === 'asc' ? 1 : -1;
            if (bEmpty) return direction === 'asc' ? -1 : 1;
            const result = String(a).localeCompare(String(b), 'zh-CN', { numeric: true, sensitivity: 'base' });
            return direction === 'asc' ? result : -result;
        };

        const direction = sortConfig.direction;
        const sorted = [...probeFilteredAccounts].sort((a, b) => {
            switch (sortConfig.key) {
                case 'id': {
                    const aId = Number(a.id) || 0;
                    const bId = Number(b.id) || 0;
                    return direction === 'asc' ? aId - bId : bId - aId;
                }
                case 'email':
                case 'recovery':
                case 'secret':
                case 'phone':
                case 'groupName':
                case 'remark':
                case 'country': {
                    return compareNullableText(a[sortConfig.key], b[sortConfig.key], direction);
                }
                case 'regYear': {
                    const aYear = Number.parseInt(a.regYear, 10);
                    const bYear = Number.parseInt(b.regYear, 10);
                    const aValid = Number.isFinite(aYear) ? aYear : null;
                    const bValid = Number.isFinite(bYear) ? bYear : null;
                    if (aValid === null && bValid === null) return 0;
                    if (aValid === null) return direction === 'asc' ? 1 : -1;
                    if (bValid === null) return direction === 'asc' ? -1 : 1;
                    return direction === 'asc' ? aValid - bValid : bValid - aValid;
                }
                case 'status': {
                    const aStatus = ACCOUNT_STATUS_RANK[a.status] ?? -1;
                    const bStatus = ACCOUNT_STATUS_RANK[b.status] ?? -1;
                    return direction === 'asc' ? aStatus - bStatus : bStatus - aStatus;
                }
                case 'probe': {
                    const aScore = computeProbeSortScore(accountProbes.probesById[a.id]);
                    const bScore = computeProbeSortScore(accountProbes.probesById[b.id]);
                    return direction === 'asc' ? aScore - bScore : bScore - aScore;
                }
                case 'createdAt': {
                    const aTs = Date.parse(a.createdAt || '');
                    const bTs = Date.parse(b.createdAt || '');
                    const aValid = Number.isNaN(aTs) ? null : aTs;
                    const bValid = Number.isNaN(bTs) ? null : bTs;
                    if (aValid === null && bValid === null) {
                        return compareNullableText(a.createdAt, b.createdAt, direction);
                    }
                    if (aValid === null) return direction === 'asc' ? 1 : -1;
                    if (bValid === null) return direction === 'asc' ? -1 : 1;
                    return direction === 'asc' ? aValid - bValid : bValid - aValid;
                }
                default:
                    return 0;
            }
        });

        return sorted;
    }, [probeFilteredAccounts, sortConfig, accountProbes.probesById]);

    const pagination = usePagination(sortedAccounts, 100);
    const visiblePage = useMemo(() => resultReady ? pagination.paginatedData : [], [resultReady, pagination.paginatedData]);
    const selection = useAccountSelection();
    const currentResultAccountIds = useMemo(() => sortedAccounts.map(a => a.id), [sortedAccounts]);
    const selectedAccountsForExport = useMemo(
        () => probeFilteredAccounts.filter(a => selection.selectedIds.has(a.id)),
        [probeFilteredAccounts, selection.selectedIds],
    );
    const selectedAccountIds = useMemo(() => selectedAccountsForExport.map(a => a.id), [selectedAccountsForExport]);

    // 相同数量不代表同一范围。分页、排序不改变范围；查询失效后即使返回同一组账号也需要重新确认。
    const queryKey = JSON.stringify([search || '', groupFilter, probeFilter]);
    const sourceKey = useMemo(
        () => JSON.stringify([fullListReady, countSourceAccounts.map(a => [a.id, a.email])]),
        [fullListReady, countSourceAccounts],
    );
    const resultKey = useMemo(() => JSON.stringify(probeFilteredAccounts.map(a => a.id)), [probeFilteredAccounts]);
    const selectionKey = useMemo(() => JSON.stringify(selectedAccountIds), [selectedAccountIds]);
    const scopeToken = useMemo(() => resultReady ? {} : null, [resultReady, queryKey, sourceKey, resultKey, selectionKey]);
    const liveScope = useRef(null);
    useLayoutEffect(() => {
        liveScope.current = scopeToken;
        return () => { liveScope.current = null; };
    }, [scopeToken]);
    const scopeIsCurrent = useCallback(() => Boolean(scopeToken && scopeToken === liveScope.current), [scopeToken]);
    const singleInScope = useCallback(acc => scopeIsCurrent() && probeFilteredAccounts.some(
        row => row.id === acc?.id && row.email === acc.email,
    ), [scopeIsCurrent, probeFilteredAccounts]);

    const probeDialogAccount = useMemo(
        () => {
            if (probeDialogAccountId == null) return null;
            return accounts.find(a => a.id === probeDialogAccountId)
                || countSourceAccounts.find(a => a.id === probeDialogAccountId)
                || accountsById[probeDialogAccountId]
                || null;
        },
        [accounts, countSourceAccounts, accountsById, probeDialogAccountId],
    );

    const handleAutomationProbeUpdated = useCallback((probe) => {
        accountProbes.upsertProbe(probe);
        if (probe?.detectedStatus && probe?.accountId != null) {
            const currentAcc = accountsById[probe.accountId];
            if (currentAcc && currentAcc.status !== probe.detectedStatus) {
                scheduleSilentRefreshAccounts();
            }
        }
        onProbeStateChanged?.();
    }, [accountProbes.upsertProbe, accountsById, scheduleSilentRefreshAccounts, onProbeStateChanged]);

    // 账号独立浏览器：只查当前页账号的配置目录状态（默认 3 秒一轮）
    const { browserStatuses, loading: browserStatusLoading, refresh: refreshBrowserStatus } = useBrowserStatus({
        accounts: visiblePage,
        getBrowserStatuses: api.getBrowserStatuses,
    });

    const handleAutomationBrowserChanged = useCallback(() => {
        refreshBrowserStatus();
        onBrowserStateChanged?.();
    }, [refreshBrowserStatus, onBrowserStateChanged]);

    const localAutomation = useBrowserAutomation({
        enabled: !externalAutomation,
        onProbeUpdated: handleAutomationProbeUpdated,
        onAccountSynced: handleProbeAccountSynced,
        onNotify,
        onBrowserStateChanged: handleAutomationBrowserChanged,
    });
    const automation = externalAutomation || localAutomation;

    // 弹窗打开期间即使该账号因筛选变化离开当前分页列表，以及处于自动化「待人工验证」的跨页账号，均保留在 2FA/短信跟踪集合中
    const smsTrackedAccounts = useMemo(() => {
        const list = [...visiblePage];
        const seenIds = new Set(list.map(a => a.id));
        if (probeDialogAccount && !seenIds.has(probeDialogAccount.id)) {
            seenIds.add(probeDialogAccount.id);
            list.push(probeDialogAccount);
        }
        if (Array.isArray(automation.waitingHumanItems) && automation.waitingHumanItems.length > 0) {
            for (const item of automation.waitingHumanItems) {
                const id = item?.accountId;
                if (id == null || seenIds.has(id)) continue;
                const acc = accountsById[id];
                if (acc) {
                    seenIds.add(id);
                    list.push(acc);
                }
            }
        }
        return list;
    }, [visiblePage, probeDialogAccount, automation.waitingHumanItems, accountsById]);

    // 2FA 验证码：只处理当前页可见账号（含正在打开详情弹窗与待人工验证的账号）
    const { twoFACodes: visibleTwoFACodes } = useTwoFA(smsTrackedAccounts, null, { cellCountdown: true });
    const twoFACodes = externalTwoFACodes ?? visibleTwoFACodes;

    // 手机短信验证码：只轮询当前页、且已配置接码地址的账号（默认 5 秒一轮；含详情弹窗与待人工验证账号）
    const { smsCodes, refresh: refreshSmsCode } = useSmsCodes({
        accounts: smsTrackedAccounts,
        fetchSmsCode: api.fetchSmsCode,
        cellCountdown: true,
    });

    const automationRunning = Boolean(automation.isRunning || automation.waitingHumanItems.length > 0);

    // 将当前活跃任务中所有非终态账号（含排队 pending）统一纳入锁定集合，防止排队期间打开编辑窗与后续改密冲突
    const { ids: automatingAccountIds, itemsById: activeAutomationItems } = useMemo(
        () => getAutomationLocks(automation.job?.status, automation.job?.items),
        [automation.job?.items, automation.job?.status],
    );
    const automatingAccountIdsRef = useRef(automatingAccountIds);
    automatingAccountIdsRef.current = automatingAccountIds;

    const openAutomationCenter = useCallback((mode = 'full_probe', scope = 'filtered', options = {}) => {
        const isStartingNewTask = Boolean(options?.startNew);
        if (isStartingNewTask && !scopeIsCurrent()) return;
        if (isStartingNewTask && !automation.isRunning && automation.waitingHumanItems.length === 0) {
            if (!isTauriRuntime()) {
                onNotify?.('浏览器自动化仅在桌面端应用中可用', 'warning');
                return;
            }
            const totalAvailable = countSourceAccounts.length;
            if (totalAvailable === 0) {
                onNotify?.('当前没有可执行的账号，请先导入账号', 'warning');
                return;
            }
        }
        const resolvedViewMode = options?.initialViewMode
            || (isStartingNewTask && !automation.isRunning && automation.waitingHumanItems.length === 0
                ? 'config'
                : 'auto');
        setAutomationModal(prev => ({
            isOpen: true,
            scopeToken,
            mode,
            scope,
            initialViewMode: resolvedViewMode,
            singleTargetAccountId: options?.singleTargetAccountId ?? null,
            openSeq: (prev?.openSeq || 0) + 1,
        }));
    }, [automation.isRunning, automation.waitingHumanItems.length, countSourceAccounts.length, onNotify, scopeToken, scopeIsCurrent]);

    const handleOpenSingleRotateSecurity = useCallback((acc) => {
        if (!acc?.id) return;
        if (!automationRunning && !singleInScope(acc)) {
            onNotify?.('账号不在当前查询结果中，请重新选择', 'warning');
            return;
        }
        setProbeDialogAccountId(null);
        if (automationRunning) {
            openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' });
            return;
        }
        openAutomationCenter('rotate_security', 'selected', {
            startNew: true,
            singleTargetAccountId: acc.id,
        });
    }, [automation.job?.mode, automationRunning, openAutomationCenter, onNotify, singleInScope]);

    const handleRunSingleAutomation = useCallback(async (acc) => {
        if (!acc?.id) return;
        if (!isTauriRuntime()) {
            onNotify?.('浏览器自动化仅在桌面端应用中可用', 'warning');
            return;
        }
        if (!automationRunning && !singleInScope(acc)) {
            onNotify?.('账号不在当前查询结果中，请重新选择', 'warning');
            return;
        }
        setProbeDialogAccountId(null);
        if (automationRunning) {
            openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' });
            return;
        }
        setAutomationModal(prev => ({
            isOpen: true,
            scopeToken,
            mode: 'full_probe',
            scope: 'selected',
            initialViewMode: 'monitor',
            singleTargetAccountId: null,
            openSeq: (prev?.openSeq || 0) + 1,
        }));
        await automation.startJob({
            mode: 'full_probe',
            accountIds: [acc.id],
            concurrency: 1,
            closeBrowserAfterLogin: Boolean(automation.settings?.closeBrowserAfterLogin),
            enablePreflight: automation.settings?.enablePreflight !== false,
            enableMembershipScan: automation.settings?.enableMembershipScan === true,
            enableFlowProbe: true,
            allowBrowserFallback: true,
            skipAlreadyLoggedIn: false,
            forceRecheck: true,
        });
    }, [automation, automationRunning, onNotify, openAutomationCenter, singleInScope, scopeToken]);
    const [openingBrowserIds, setOpeningBrowserIds] = useState(() => new Set());
    const openingBrowserIdsRef = useRef(new Set());
    const [resettingBrowserIds, setResettingBrowserIds] = useState(() => new Set());
    const resettingBrowserIdsRef = useRef(new Set());
    const savingInlineEditCountRef = useRef(new Map());
    const inlineEditRef = useRef({ editingCell: null, cancelEdit: null });
    const lastBrowserStatusVersionRef = useRef(browserStatusVersion);
    const pendingSelfVersionSyncRef = useRef(0);

    const setBatchProcessing = useCallback((processing) => {
        isBatchProcessingRef.current = processing;
        setIsBatchProcessing(processing);
    }, []);

    const isInlineSaving = useCallback(
        (accountId) => (savingInlineEditCountRef.current.get(accountId) || 0) > 0,
        [],
    );

    const hasInlineSavingInIds = useCallback((ids) => {
        for (const id of ids) {
            if ((savingInlineEditCountRef.current.get(id) || 0) > 0) {
                return true;
            }
        }
        return false;
    }, []);

    const incrementInlineSaving = useCallback((accountId) => {
        const current = savingInlineEditCountRef.current.get(accountId) || 0;
        savingInlineEditCountRef.current.set(accountId, current + 1);
    }, []);

    const decrementInlineSaving = useCallback((accountId) => {
        const current = savingInlineEditCountRef.current.get(accountId) || 0;
        if (current <= 1) {
            savingInlineEditCountRef.current.delete(accountId);
        } else {
            savingInlineEditCountRef.current.set(accountId, current - 1);
        }
    }, []);

    const isAccountBusy = useCallback((accountId) => (
        isBatchProcessingRef.current
        || resettingBrowserIdsRef.current.has(accountId)
        || openingBrowserIdsRef.current.has(accountId)
        || automatingAccountIdsRef.current.has(accountId)
        || isInlineSaving(accountId)
    ), [isInlineSaving]);

    const hasBusyBrowserInIds = useCallback((ids) => {
        for (const id of ids) {
            if (
                openingBrowserIdsRef.current.has(id)
                || resettingBrowserIdsRef.current.has(id)
                || automatingAccountIdsRef.current.has(id)
                || isInlineSaving(id)
            ) {
                return true;
            }
        }
        return false;
    }, [isInlineSaving]);

    useEffect(() => {
        if (browserStatusVersion !== lastBrowserStatusVersionRef.current) {
            const delta = browserStatusVersion - lastBrowserStatusVersionRef.current;
            lastBrowserStatusVersionRef.current = browserStatusVersion;
            if (pendingSelfVersionSyncRef.current > 0 && delta > 0) {
                const consumed = Math.min(pendingSelfVersionSyncRef.current, delta);
                pendingSelfVersionSyncRef.current -= consumed;
                if (delta <= consumed) return;
            }
            refreshBrowserStatus();
        }
    }, [browserStatusVersion, refreshBrowserStatus]);

    const syncBrowserStatusAfterMutation = useCallback(async () => {
        await refreshBrowserStatus();
        if (typeof onBrowserStateChanged === 'function') {
            pendingSelfVersionSyncRef.current += 1;
            onBrowserStateChanged();
        }
    }, [onBrowserStateChanged, refreshBrowserStatus]);

    const setBrowserOpening = useCallback((accountId, opening) => {
        if (opening) openingBrowserIdsRef.current.add(accountId);
        else openingBrowserIdsRef.current.delete(accountId);
        setOpeningBrowserIds(new Set(openingBrowserIdsRef.current));
    }, []);

    const setBrowserResetting = useCallback((accountId, resetting) => {
        if (resetting) resettingBrowserIdsRef.current.add(accountId);
        else resettingBrowserIdsRef.current.delete(accountId);
        setResettingBrowserIds(new Set(resettingBrowserIdsRef.current));
    }, []);

    const canFocusAutomation = useCallback((acc) => {
        const item = activeAutomationItems[acc.id];
        return browserStatuses[acc.email] === 'running'
            && ['login_only', 'full_probe', 'rotate_security'].includes(automation.job?.mode)
            && item?.windowOpen === true && item.status !== 'pending'
            && typeof automation.focusWindow === 'function';
    }, [activeAutomationItems, automation.job?.mode, automation.focusWindow, browserStatuses]);

    const handleOpenBrowser = useCallback(async (acc, taskLocked = false) => {
        if (taskLocked || automatingAccountIdsRef.current.has(acc.id)) {
            if (canFocusAutomation(acc)) await automation.focusWindow(acc.id);
            else openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered');
            return;
        }
        if (
            isBatchProcessingRef.current
            || openingBrowserIdsRef.current.has(acc.id)
            || resettingBrowserIdsRef.current.has(acc.id)
        ) return;
        if (isInlineSaving(acc.id)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (inlineEditRef.current.editingCell?.accountId === acc.id) {
            notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        setBrowserOpening(acc.id, true);
        try {
            const settingsResult = await api.getBrowserSettings();
            if (settingsResult.success && !settingsResult.data?.configured && openBrowserSettings) {
                const saved = await openBrowserSettings({ firstRun: true });
                if (!saved) return;
            }

            const copyEmail = async () => {
                try {
                    await copyToClipboard(acc.email, '邮箱');
                } catch (error) {
                    console.warn('复制邮箱失败:', error);
                }
            };

            const expectFirstLaunch = browserStatuses[acc.email] === 'none';
            if (expectFirstLaunch) await copyEmail();
            if (automatingAccountIdsRef.current.has(acc.id)) {
                openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered');
                return;
            }

            const result = await api.openAccountBrowser(acc.id);
            if (!result.success) {
                notifyError(result.message || '打开浏览器失败');
                return;
            }

            if (result.data?.firstLaunch) {
                if (!expectFirstLaunch) await copyEmail();
                onNotify?.('已打开 Google 登录页并复制邮箱；密码、2FA 码和短信码可在表格里点击复制');
            }

            refreshBrowserStatus();
            setTimeout(refreshBrowserStatus, 1500);
        } finally {
            setBrowserOpening(acc.id, false);
        }
    }, [automation.focusWindow, automation.job?.mode, canFocusAutomation, openAutomationCenter, browserStatuses, copyToClipboard, isInlineSaving, notifyError, onNotify, openBrowserSettings, refreshBrowserStatus, setBrowserOpening]);

    // 确认框和即时查询期间，列表可能换页、卸载或收到最新任务状态。
    const resetContextRef = useRef(null);
    useEffect(() => {
        resetContextRef.current = {
            rows: visiblePage,
            statuses: browserStatuses,
            batchProbing: accountProbes.batchProgress.running,
            probingIds: accountProbes.probingIds,
        };
        return () => { resetContextRef.current = null; };
    }, [visiblePage, browserStatuses, accountProbes.batchProgress.running, accountProbes.probingIds]);

    const handleResetBrowser = useCallback(async (acc) => {
        if (automatingAccountIdsRef.current.has(acc.id)) {
            notifyError('该账号正在执行浏览器自动化任务，请先在任务中心管理');
            return;
        }
        if (
            isBatchProcessingRef.current
            || resettingBrowserIdsRef.current.has(acc.id)
            || openingBrowserIdsRef.current.has(acc.id)
        ) return;
        if (isInlineSaving(acc.id)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (inlineEditRef.current.editingCell?.accountId === acc.id) {
            notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        const status = browserStatuses[acc.email];
        if (!['created', 'running', 'background'].includes(status)) return;
        const runningHint = status === 'background'
            ? '\n浏览器当前在后台驻留，重置前将自动关闭该账号的后台实例。'
            : '\n如有运行中的窗口或后台驻留实例，重置前将自动关闭（不影响其他账号与系统默认浏览器）。';

        setBrowserResetting(acc.id, true);
        try {
            const confirmed = await confirmDialog(
                `确定完全重置账号「${acc.email}」的独立浏览器吗？\n\n此操作将彻底删除其浏览器配置目录（包含登录状态、Cookie、书签、扩展与全部本地数据），恢复为首次打开时的全新状态；账号记录本身不受影响。${runningHint}\n此操作不可撤销。`,
                {
                    title: '完全重置账号浏览器',
                    kind: 'warning',
                    okLabel: '确认完全重置',
                    cancelLabel: '取消',
                },
            );
            if (!confirmed) return;
            if (isBatchProcessingRef.current) {
                notifyError('批量操作进行中，已取消本次浏览器重置，请稍后再试');
                return;
            }
            if (isInlineSaving(acc.id)) {
                notifyError('账号正在保存修改，请稍后再执行操作');
                return;
            }
            if (inlineEditRef.current.editingCell?.accountId === acc.id) {
                notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
                return;
            }

            const latest = await queryBrowserStatuses(api.getBrowserStatuses, [acc.email]);
            const context = resetContextRef.current;
            if (!context) return;
            if (latest?.[acc.email] !== status || context.statuses[acc.email] !== status
                || !context.rows.some(row => row.id === acc.id && row.email === acc.email)
                || context.batchProbing || context.probingIds?.has(acc.id)
                || isBatchProcessingRef.current || openingBrowserIdsRef.current.has(acc.id)
                || !resettingBrowserIdsRef.current.has(acc.id) || automatingAccountIdsRef.current.has(acc.id)
                || isInlineSaving(acc.id) || inlineEditRef.current.editingCell?.accountId === acc.id) {
                refreshBrowserStatus();
                notifyError('浏览器状态已变化、无法确认或账号正忙，已取消重置，请核对后重试');
                return;
            }
            const result = await api.resetBrowserProfiles([acc.id], true);
            if (!result.success) {
                notifyError(result.message || '完全重置浏览器失败');
                return;
            }
            const data = result.data || {};
            const hasIssue = hasResetProfilesIssue(data);
            onNotify?.(describeResetProfilesResult(data), hasIssue ? 'error' : 'success');
            await syncBrowserStatusAfterMutation();
        } finally {
            setBrowserResetting(acc.id, false);
        }
    }, [browserStatuses, isInlineSaving, notifyError, onNotify, refreshBrowserStatus, setBrowserResetting, syncBrowserStatusAfterMutation]);

    // 可复用列的最近 5 条值（用于行内编辑自动补全）
    const accountRecentValuesByField = useMemo(() => {
        const byField = Object.fromEntries(REUSABLE_INLINE_FIELDS.map(field => [field, []]));
        const seenByField = Object.fromEntries(REUSABLE_INLINE_FIELDS.map(field => [field, new Set()]));

        for (const account of accounts) {
            for (const field of REUSABLE_INLINE_FIELDS) {
                if (byField[field].length >= 5) continue;

                const rawValue = account?.[field];
                if (!rawValue) continue;

                const candidates = splitMultiValueLines(field, rawValue, knownCategoryNames);

                for (const candidate of candidates) {
                    if (!candidate || seenByField[field].has(candidate)) continue;
                    seenByField[field].add(candidate);
                    byField[field].push(candidate);
                    if (byField[field].length >= 5) break;
                }
            }

            if (REUSABLE_INLINE_FIELDS.every(field => byField[field].length >= 5)) break;
        }

        return byField;
    }, [accounts, knownCategoryNames]);

    const recentValuesByField = useMemo(() => {
        const merged = buildEmptyRecentValues();

        for (const field of REUSABLE_INLINE_FIELDS) {
            const result = [];
            const seen = new Set();
            const sources = [
                inlineRecentValuesByField[field] || [],
                accountRecentValuesByField[field] || [],
            ];

            for (const source of sources) {
                for (const item of source) {
                    const normalized = String(item || '').trim();
                    if (!normalized || seen.has(normalized)) continue;
                    seen.add(normalized);
                    result.push(normalized);
                    if (result.length >= 5) break;
                }
                if (result.length >= 5) break;
            }

            merged[field] = result;
        }

        return merged;
    }, [inlineRecentValuesByField, accountRecentValuesByField]);

    const trackRecentInlineValue = useCallback((field, value) => {
        const candidates = extractReusableCandidates(field, value, knownCategoryNames);
        if (candidates.length === 0) return;

        setInlineRecentValuesByField(prev => {
            const next = { ...prev };
            const current = Array.isArray(prev[field]) ? prev[field] : [];
            const updated = [...current];

            for (const candidate of candidates) {
                const existingIndex = updated.indexOf(candidate);
                if (existingIndex >= 0) {
                    updated.splice(existingIndex, 1);
                }
                updated.unshift(candidate);
            }

            next[field] = updated.slice(0, 5);
            return next;
        });
    }, [knownCategoryNames]);

    const handleInlineEditWithRecent = useCallback((id, field, value) => {
        trackRecentInlineValue(field, value);
        if (typeof onInlineEdit === 'function') {
            return onInlineEdit(id, field, value);
        }
        return Promise.resolve(false);
    }, [onInlineEdit, trackRecentInlineValue]);

    const handleInlineEditManyWithRecent = useCallback((id, patch) => {
        if (!patch || typeof onInlineEditMany !== 'function') return Promise.resolve(false);
        for (const [field, value] of Object.entries(patch)) {
            trackRecentInlineValue(field, value);
        }
        return onInlineEditMany(id, patch);
    }, [onInlineEditMany, trackRecentInlineValue]);

    const handleGuardedInlineEdit = useCallback(async (id, field, value) => {
        if (isAccountBusy(id)) {
            notifyError(isInlineSaving(id)
                ? '账号正在保存修改，请稍后再执行操作'
                : '该账号正在执行浏览器或批量操作，请稍后再编辑');
            return false;
        }
        incrementInlineSaving(id);
        try {
            return await handleInlineEditWithRecent(id, field, value);
        } finally {
            decrementInlineSaving(id);
        }
    }, [isAccountBusy, isInlineSaving, notifyError, incrementInlineSaving, decrementInlineSaving, handleInlineEditWithRecent]);

    const handleGuardedInlineEditMany = useCallback(async (id, patch) => {
        if (isAccountBusy(id)) {
            notifyError(isInlineSaving(id)
                ? '账号正在保存修改，请稍后再执行操作'
                : '该账号正在执行浏览器或批量操作，请稍后再编辑');
            return false;
        }
        incrementInlineSaving(id);
        try {
            return await handleInlineEditManyWithRecent(id, patch);
        } finally {
            decrementInlineSaving(id);
        }
    }, [isAccountBusy, isInlineSaving, notifyError, incrementInlineSaving, decrementInlineSaving, handleInlineEditManyWithRecent]);

    const inlineEdit = useInlineEdit({
        onInlineEdit: handleGuardedInlineEdit,
        onInlineEditMany: handleGuardedInlineEditMany,
        getAccount: (id) => accounts.find(account => account.id === id),
        allGroups: mergedGroups,
        knownCategoryNames,
        recentValuesByField,
    });

    inlineEditRef.current = {
        editingCell: inlineEdit.editingCell,
        cancelEdit: inlineEdit.cancelEdit,
    };

    const handleGuardedCellDoubleClick = useCallback((event, accountId, field, currentValue) => {
        if (isAccountBusy(accountId)) {
            event?.stopPropagation?.();
            event?.preventDefault?.();
            notifyError(isInlineSaving(accountId)
                ? '账号正在保存修改，请稍后再执行操作'
                : '该账号正在执行浏览器或批量操作，请稍后再编辑');
            return;
        }
        inlineEdit.handleCellDoubleClick(event, accountId, field, currentValue);
    }, [isAccountBusy, isInlineSaving, notifyError, inlineEdit.handleCellDoubleClick]);

    const handleGuardedToggleStatus = useCallback((accountId, ...rest) => {
        if (automatingAccountIdsRef.current.has(accountId)) {
            notifyError('该账号正在执行浏览器自动化任务，请稍后再试');
            return;
        }
        if (
            isBatchProcessingRef.current
            || openingBrowserIdsRef.current.has(accountId)
            || resettingBrowserIdsRef.current.has(accountId)
        ) {
            notifyError('该账号正在执行浏览器或批量操作，请稍后再试');
            return;
        }
        if (inlineEditRef.current?.editingCell?.accountId === accountId) {
            notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        if (isInlineSaving(accountId)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        return toggleStatus(accountId, ...rest);
    }, [isInlineSaving, notifyError, toggleStatus]);

    const handleSmsRefresh = useCallback((accountOrId) => {
        const accountId = (accountOrId && typeof accountOrId === 'object') ? accountOrId.id : accountOrId;
        if (accountId === undefined || accountId === null) return Promise.resolve(null);
        return refreshSmsCode(accountId);
    }, [refreshSmsCode]);

    const handleSmsCopy = useCallback((code, label, meta) => {
        if (!code) return;
        if (meta?.stale) {
            copyToClipboard(code, '手机验证码（上次获取）');
            return;
        }
        copyToClipboard(code, label || '手机验证码');
    }, [copyToClipboard]);

    const copyPhoneWithSmsUrl = useCallback((acc) => {
        const smsUrl = String(acc?.smsUrl || '').trim();
        const phone = String(acc?.phone || '').trim();
        if (!smsUrl && !phone) return;
        copyToClipboard(`${phone}|${smsUrl}`.replace(/\|$/, ''), '手机号+接码地址');
    }, [copyToClipboard]);

    // 历史抽屉状态
    const [historyDrawer, setHistoryDrawer] = useState({ isOpen: false, account: null });

    // 导出对话框状态
    const [exportDialog, setExportDialog] = useState({ isOpen: false, mode: 'all' });

    // 预览与写入共用同一集合，不让后端根据搜索串二次推断导出范围。
    const exportMode = selection.selectedIds.size ? 'selected'
        : search || groupFilter || probeFilter !== 'all' ? 'filtered' : 'all';
    const exportScopeCounts = {
        selected: selectedAccountsForExport.length,
        filtered: probeFilteredAccounts.length,
        all: countSourceAccounts.length,
    };
    const previewAccountsForExport = exportDialog.mode === 'selected'
        ? selectedAccountsForExport
        : exportDialog.mode === 'all' ? countSourceAccounts : probeFilteredAccounts;

    useLayoutEffect(() => {
        if (resultReady) selection.keepOnlyCurrentResultIds(currentResultAccountIds);
    }, [resultReady, selection.keepOnlyCurrentResultIds, currentResultAccountIds]);

    const handleSelectAllCurrentResult = useCallback(() => {
        if (isBatchProcessingRef.current) return;
        selection.selectAllCurrentResult(currentResultAccountIds);
    }, [selection.selectAllCurrentResult, currentResultAccountIds]);

    const canSelectAllCurrentResult = (
        selection.selectedIds.size > 0 &&
        selection.selectedIds.size < currentResultAccountIds.length
    );

    const handleSortChange = (key) => {
        setSortConfig(prev => {
            if (prev.key === key) {
                return { key, direction: prev.direction === 'asc' ? 'desc' : 'asc' };
            }
            return { key, direction: 'asc' };
        });
        pagination.resetPage();
    };

    const handleSearchChange = (e) => {
        setSearch(e.target.value);
        pagination.resetPage();
        if (onSearchChange) onSearchChange(e.target.value);
    };

    const openHistoryDrawer = (account) => setHistoryDrawer({ isOpen: true, account });
    const closeHistoryDrawer = () => setHistoryDrawer({ isOpen: false, account: null });

    const copyAllInfo = (acc) => {
        const cleanSecret = acc.secret ? acc.secret.replace(/\s/g, '') : '';
        const twoFALink = cleanSecret ? `https://2fa.run/2fa/${cleanSecret}` : '无';
        const fullInfo = `邮箱账号：${acc.email}\n密码：${acc.password}\n恢复邮箱：${acc.recovery || '无'}\n手机号：${acc.phone || '无'}\n注册年份：${acc.regYear || '无'}\n国家：${acc.country || '无'}\n谷歌验证码获取：${twoFALink}\n【账号到手后必备工作】：https://qcn4p837qb99.feishu.cn/wiki/S2bFwQ5vBifHgCkrmgrcAUzlnJd?from=from_copylink`;
        copyToClipboard(fullInfo, '全部信息');
    };

    const handleBatchDelete = async () => {
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return;
        const editingAccountId = inlineEditRef.current?.editingCell?.accountId;
        if (editingAccountId != null && selection.selectedIds.has(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        if (hasInlineSavingInIds(selection.selectedIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (hasBusyBrowserInIds(selection.selectedIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return;
        }
        setBatchProcessing(true);
        try {
            const targetIds = Array.from(selection.selectedIds);
            const result = await onBatchDelete(selection.selectedIds);
            if (result?.failedCount > 0) {
                const deleted = new Set(result.successfulIds);
                selection.keepOnlyCurrentResultIds(targetIds.filter(id => !deleted.has(id)));
            } else {
                selection.clearSelection();
            }
        } catch (error) {
            console.error('批量删除失败:', error);
        } finally {
            setBatchProcessing(false);
        }
    };

    const [batchEditPrompt, setBatchEditPrompt] = useState(null);
    const [batchCategoryModal, setBatchCategoryModal] = useState(null); // { count }
    const [batchSelectedCats, setBatchSelectedCats] = useState([]);
    const [batchCustomTagInput, setBatchCustomTagInput] = useState('');
    const [batchCategoryMode, setBatchCategoryMode] = useState('replace'); // 'replace' | 'append'
    const [batchQuickCatName, setBatchQuickCatName] = useState('');
    const [batchQuickCatError, setBatchQuickCatError] = useState('');
    const [batchCategoryError, setBatchCategoryError] = useState('');
    const [creatingBatchQuickCat, setCreatingBatchQuickCat] = useState(false);

    const handleCloseCategoryDialog = useCallback(() => {
        setCategoryDialogOpen(false);
    }, []);

    const handleQuickProbeAccount = useCallback(async (acc) => {
        if (!acc || isBatchProcessingRef.current || !singleInScope(acc)) return;
        if (automatingAccountIdsRef.current.has(acc.id)) {
            notifyError('该账号正在执行浏览器自动化任务，请在任务中心查看进度');
            return;
        }
        const probe = accountProbes.probesById[acc.id];
        const hasAnyChannel = Boolean(
            probe?.hasCookies
            || probe?.hasGeminiOauth
            || probe?.hasColabOauth
            || browserStatuses?.[acc.email] === 'created',
        );
        if (!hasAnyChannel) {
            setProbeDialogAccountId(acc.id);
            return;
        }
        await accountProbes.probeAccount(acc.id, {
            scope: 'all',
            allowProtocol: true,
            allowBrowserFallback: true,
            forceRefresh: true,
        });
        onProbeStateChanged?.();
    }, [accountProbes, browserStatuses, notifyError, onProbeStateChanged, singleInScope]);

    const handleOpenProbeActionUrl = useCallback(async (acc, url) => {
        if (!acc || !url) return;
        const res = await api.openAccountBrowserUrl(acc.id, url);
        if (!res?.success) {
            const extRes = await api.openExternalUrl(url);
            if (!extRes?.success) {
                notifyError(res?.message || extRes?.message || '打开验证链接失败');
            }
        }
    }, [notifyError]);

    const handleBatchAutoLogin = useCallback(() => {
        if (selectedAccountIds.length === 0) {
            onNotify?.('请先勾选至少一个账号后再执行批量自动登录', 'warning');
            return;
        }
        openAutomationCenter('login_only', 'selected', { startNew: true });
    }, [onNotify, openAutomationCenter, selectedAccountIds.length]);

    const handleBatchAutoProbe = useCallback(() => {
        if (selectedAccountIds.length === 0) {
            onNotify?.('请先勾选至少一个账号后再执行批量全面检测', 'warning');
            return;
        }
        openAutomationCenter('full_probe', 'selected', { startNew: true });
    }, [onNotify, openAutomationCenter, selectedAccountIds.length]);

    const handleBatchProtocolProbe = useCallback(() => {
        if (selectedAccountIds.length === 0) {
            onNotify?.('请先勾选至少一个账号后再执行批量协议全检', 'warning');
            return;
        }
        openAutomationCenter('protocol_probe', 'selected', { startNew: true });
    }, [onNotify, openAutomationCenter, selectedAccountIds.length]);

    const handleBatchProtocolAppeal = useCallback(() => {
        if (selectedAccountIds.length === 0) {
            onNotify?.('请先勾选至少一个账号后再执行批量协议申诉', 'warning');
            return;
        }
        openAutomationCenter('protocol_appeal', 'selected', { startNew: true });
    }, [onNotify, openAutomationCenter, selectedAccountIds.length]);

    const handleBatchRotateSecurity = useCallback(() => {
        if (selectedAccountIds.length === 0) {
            onNotify?.('请先勾选至少一个账号后再执行批量改密 / 换 2FA', 'warning');
            return;
        }
        openAutomationCenter('rotate_security', 'selected', { startNew: true });
    }, [onNotify, openAutomationCenter, selectedAccountIds.length]);

    const handleBatchProbeOAuth = useCallback(async () => {
        if (!scopeIsCurrent() || selectedAccountIds.length === 0 || isBatchProcessingRef.current || accountProbes.batchProgress.running) {
            return;
        }
        const targetIds = (automation.isRunning || automation.waitingHumanItems.length > 0)
            ? selectedAccountIds.filter(id => !automatingAccountIdsRef.current.has(id))
            : selectedAccountIds;
        if (targetIds.length === 0) {
            onNotify?.('所选账号正在执行浏览器自动化任务，请等待完成后再手动批量检测', 'info');
            return;
        }
        await accountProbes.probeBatch(targetIds, {
            scope: 'all',
            allowBrowserFallback: false,
        });
        onProbeStateChanged?.();
    }, [accountProbes, automation.isRunning, automation.waitingHumanItems.length, onNotify, onProbeStateChanged, selectedAccountIds, scopeIsCurrent]);

    const handleBatchProbeWithBrowser = useCallback(async () => {
        if (!scopeIsCurrent() || selectedAccountIds.length === 0 || isBatchProcessingRef.current || accountProbes.batchProgress.running) {
            return;
        }
        const targetIds = (automation.isRunning || automation.waitingHumanItems.length > 0)
            ? selectedAccountIds.filter(id => !automatingAccountIdsRef.current.has(id))
            : selectedAccountIds;
        if (targetIds.length === 0) {
            onNotify?.('所选账号正在执行浏览器自动化任务，请等待完成后再手动批量检测', 'info');
            return;
        }
        const headlessCount = targetIds.filter((id) => {
            const p = accountProbes.probesById[id];
            return !p?.hasCookies && !p?.hasColabOauth;
        }).length;
        const estMin = headlessCount * 3;
        const estMax = headlessCount * 5;
        const extraWarn = headlessCount > 10
            ? `\n\n⚠️ 本次涉及 ${headlessCount} 个无头浏览器兜底任务（超过 10 个），持续冷启可能带来较长时间的 CPU/磁盘负载，建议优先导入 Cookie、配置 Colab OAuth 或分批勾选。`
            : '';
        const ok = await confirmDialog(
            headlessCount > 0
                ? `仅 Colab 按需回退浏览器；会员等级不启动浏览器，只使用已有反重力 OAuth。\n\n本次选中的 ${targetIds.length} 个账号中，有 ${headlessCount} 个将按全局单实例串行启动无头浏览器兜底（预计耗时 ${estMin}~${estMax} 秒，最多占用 1 个浏览器实例内存，随时可点「停止检测」）。${extraWarn}\n\n确认继续？`
                : `优先走纯协议 Cookie 与 OAuth 探测：选中的 ${targetIds.length} 个账号均已具备协议 Cookie 或 Colab OAuth，将全部免浏览器极速串行检测。确认继续？`,
            { title: '协议+浏览器全检', kind: headlessCount > 10 ? 'warning' : 'info' },
        );
        if (!ok || !scopeIsCurrent() || targetIds.some(id => automatingAccountIdsRef.current.has(id))) return;
        await accountProbes.probeBatch(targetIds, {
            scope: 'all',
            allowBrowserFallback: true,
        });
        onProbeStateChanged?.();
    }, [accountProbes, automation.isRunning, automation.waitingHumanItems.length, onNotify, onProbeStateChanged, selectedAccountIds, scopeIsCurrent]);

    const handleDialogProbeAccount = useCallback(async (id, opts) => {
        if (!scopeIsCurrent() || !currentResultAccountIds.includes(id)) return;
        const res = await accountProbes.probeAccount(id, opts);
        if (opts?.scope === 'membership') {
            // 列表已由 hook 局部更新，只向首页传递身份校验后合并的结果。
            if (res?.success && res.data?.probe?.accountId === id) {
                onMembershipProbeUpdated?.(res.data.probe);
                if (res.data.account?.id === id) onUpsertAccount?.(res.data.account);
            }
        } else {
            onProbeStateChanged?.();
        }
        return res;
    }, [accountProbes.probeAccount, onMembershipProbeUpdated, onUpsertAccount, onProbeStateChanged, scopeIsCurrent, currentResultAccountIds]);

    useEffect(() => {
        if (!batchCategoryModal) return undefined;
        const onKeyDown = (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                setBatchCategoryModal(null);
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [batchCategoryModal]);

    const handleBatchEdit = useCallback((field, fieldLabel) => {
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return;
        const editingAccountId = inlineEditRef.current?.editingCell?.accountId;
        if (editingAccountId != null && selection.selectedIds.has(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        if (hasInlineSavingInIds(selection.selectedIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (hasBusyBrowserInIds(selection.selectedIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return;
        }
        if (field === 'groupName') {
            setBatchSelectedCats([]);
            setBatchCustomTagInput('');
            setBatchCategoryMode('replace');
            setBatchQuickCatName('');
            setBatchQuickCatError('');
            setBatchCategoryError('');
            setBatchCategoryModal({ count: selection.selectedIds.size });
            return;
        }
        setBatchEditPrompt({ field, fieldLabel, count: selection.selectedIds.size });
    }, [selection, hasInlineSavingInIds, hasBusyBrowserInIds, notifyError, scopeIsCurrent]);

    const toggleBatchSelectedCat = (catName) => {
        if (batchCategoryError) setBatchCategoryError('');
        setBatchSelectedCats(prev =>
            prev.includes(catName) ? prev.filter(n => n !== catName) : [...prev, catName],
        );
    };

    const handleCreateBatchQuickCategory = async () => {
        const trimmed = batchQuickCatName.trim();
        if (!trimmed || creatingBatchQuickCat || typeof onCreateCategory !== 'function') return;
        setBatchQuickCatError('');
        setCreatingBatchQuickCat(true);
        try {
            const res = await onCreateCategory({ name: trimmed, color: 'blue' });
            if (res?.success && res.data?.name) {
                setBatchSelectedCats(prev => (prev.includes(res.data.name) ? prev : [...prev, res.data.name]));
                setBatchQuickCatName('');
                if (batchCategoryError) setBatchCategoryError('');
            } else {
                setBatchQuickCatError(res?.message || '添加分类失败');
            }
        } finally {
            setCreatingBatchQuickCat(false);
        }
    };

    const applyBatchCategoryAssignment = async (e) => {
        e.preventDefault();
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return;
        const editingAccountId = inlineEditRef.current?.editingCell?.accountId;
        if (editingAccountId != null && selection.selectedIds.has(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }
        if (hasInlineSavingInIds(selection.selectedIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (hasBusyBrowserInIds(selection.selectedIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return;
        }

        const extraTags = splitDelimitedGroupNames(batchCustomTagInput);
        const chosenTags = [];
        const seen = new Set();
        for (const tag of [...batchSelectedCats, ...extraTags]) {
            const clean = String(tag || '').trim();
            if (clean && !seen.has(clean)) {
                seen.add(clean);
                chosenTags.push(clean);
            }
        }

        const mode = batchCategoryMode;
        if (mode === 'append' && chosenTags.length === 0) {
            setBatchCategoryError('追加模式下请至少选择一个分类或输入自定义标签');
            return;
        }

        setBatchCategoryError('');
        const selectedIds = Array.from(selection.selectedIds);
        setBatchCategoryModal(null);
        const finish = onBeginAccountBatch?.();
        setBatchProcessing(true);
        try {
            const accountMap = new Map(accounts.map(acc => [acc.id, acc]));
            const updatePromises = selectedIds.map(id => {
                let nextVal;
                if (mode === 'append') {
                    const existing = splitGroupNameValues(accountMap.get(id)?.groupName, knownCategoryNames);
                    nextVal = joinMultiValueLines([...existing, ...chosenTags]);
                } else {
                    nextVal = joinMultiValueLines(chosenTags);
                }
                return handleInlineEditWithRecent(id, 'groupName', nextVal)
                    .then(success => ({ id, success }))
                    .catch(error => {
                        console.error(`更新账号 ${id} 分类失败:`, error);
                        return { id, success: false, error };
                    });
            });

            const results = await Promise.allSettled(updatePromises);
            const successCount = results.filter(r => r.status === 'fulfilled' && r.value.success).length;
            const failCount = results.length - successCount;

            if (failCount > 0 && successCount === 0) {
                notifyError(`批量分类失败，共 ${failCount} 个账号`);
            } else if (failCount > 0) {
                notifyError(`成功更新 ${successCount} 个账号，${failCount} 个失败`);
            } else {
                onNotify?.(`已更新 ${successCount} 个账号`);
            }
            selection.clearSelection();
        } finally {
            setBatchProcessing(false);
            finish?.();
        }
    };

    const applyBatchEdit = useCallback(async (field, value) => {
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return undefined;
        const editingAccountId = inlineEditRef.current?.editingCell?.accountId;
        if (editingAccountId != null && selection.selectedIds.has(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return undefined;
        }
        if (hasInlineSavingInIds(selection.selectedIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return undefined;
        }
        if (hasBusyBrowserInIds(selection.selectedIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return undefined;
        }
        if (field === 'regYear' && value.trim() !== '') {
            if (!/^\d{4}$/.test(value.trim())) {
                return '注册年份必须是4位数字（如：2021）';
            }
        }

        const selectedIds = Array.from(selection.selectedIds);
        setBatchEditPrompt(null);
        const finish = onBeginAccountBatch?.();
        setBatchProcessing(true);
        try {
            const updatePromises = selectedIds.map(id =>
                handleInlineEditWithRecent(id, field, value)
                    .then(success => ({ id, success }))
                    .catch(error => {
                        console.error(`更新账号 ${id} 失败:`, error);
                        return { id, success: false, error };
                    })
            );

            const results = await Promise.allSettled(updatePromises);
            const successCount = results.filter(r => r.status === 'fulfilled' && r.value.success).length;
            const failCount = results.length - successCount;

            if (failCount > 0 && successCount === 0) {
                notifyError(`批量更新失败，共 ${failCount} 个账号`);
            } else if (failCount > 0) {
                notifyError(`成功更新 ${successCount} 个账号，${failCount} 个失败`);
            } else {
                onNotify?.(`已更新 ${successCount} 个账号`);
            }

            selection.clearSelection();
        } catch (error) {
            console.error('批量编辑失败:', error);
            notifyError('批量编辑失败');
        } finally {
            setBatchProcessing(false);
            finish?.();
        }
        return undefined;
    }, [selection, hasInlineSavingInIds, hasBusyBrowserInIds, handleInlineEditWithRecent, notifyError, onNotify, setBatchProcessing, onBeginAccountBatch, scopeIsCurrent]);

    useLayoutEffect(() => {
        setBatchEditPrompt(null);
        setBatchCategoryModal(null);
    }, [scopeToken]);

    // 保存位置对话框返回时，原查询或导出弹窗可能已经失效。
    const activeExportRef = useRef(null);
    useLayoutEffect(() => {
        if (!resultReady) {
            setExportDialog(prev => prev.isOpen ? { isOpen: false, mode: 'all' } : prev);
            return;
        }
        if (!exportDialog.isOpen) return;
        if (exportDialog.scopeToken !== scopeToken) {
            setExportDialog({ isOpen: false, mode: 'all' });
            notifyError('导出范围已变化，请重新确认后导出');
            return;
        }
        activeExportRef.current = exportDialog;
        return () => { activeExportRef.current = null; };
    }, [resultReady, exportDialog, scopeToken, notifyError]);

    const exportCount = exportScopeCounts[exportMode];
    const handleOpenExportDialog = useCallback(() => {
        if (!scopeIsCurrent()) {
            notifyError('当前查询尚未就绪，请在结果加载成功后导出');
            return;
        }
        if (!exportCount) {
            notifyError('当前范围无符合条件的账号可导出');
            return;
        }
        setExportDialog({ isOpen: true, mode: exportMode, scopeToken });
    }, [exportMode, exportCount, scopeIsCurrent, scopeToken, notifyError]);

    const handleExportAccounts = async (config) => {
        if (!resultReady || activeExportRef.current !== exportDialog) return;
        try {
            const accountIds = previewAccountsForExport.map(a => a.id);
            const searchParam = null;
            if (!accountIds.length || !accountIds.every(Number.isSafeInteger)) {
                notifyError('当前范围无符合条件的账号可导出');
                return;
            }
            const normalizedConfig = normalizeExportConfig(config);
            const fileName = `accounts_export_${formatLocalDate(new Date())}.txt`;

            if (isTauriRuntime()) {
                const filePath = await save({
                    defaultPath: fileName,
                    filters: [{ name: '文本文件', extensions: ['txt'] }]
                });
                if (!filePath || activeExportRef.current !== exportDialog) return;

                const result = await api.exportAccountsToFile(accountIds, searchParam, normalizedConfig, filePath);
                if (activeExportRef.current !== exportDialog) return;
                if (!result.success) {
                    notifyError('导出失败：' + (result.message || '未知错误'));
                    return;
                }
                setExportDialog({ isOpen: false, mode: 'all' });
                onNotify?.(`已导出 ${result.data.count} 个账号到 ${baseName(result.data.path)}`);
                return;
            }

            const result = await api.exportAccountsText(accountIds, searchParam, normalizedConfig);
            if (activeExportRef.current !== exportDialog) return;
            const textContent = typeof result === 'string' ? result : (result?.data ?? '');
            if (typeof result === 'object' && result !== null && !result.success) {
                notifyError('导出失败：' + result.message);
                return;
            }
            const blob = new Blob([textContent], { type: 'text/plain;charset=utf-8' });
            const url = URL.createObjectURL(blob);
            const a = document.createElement('a');
            a.href = url;
            a.download = fileName;
            document.body.appendChild(a);
            a.click();
            document.body.removeChild(a);
            URL.revokeObjectURL(url);
            setExportDialog({ isOpen: false, mode: 'all' });
        } catch (error) {
            console.error('导出账号失败:', error);
            notifyError('导出失败：' + (error?.message || String(error)));
        }
    };

    // 同步自动化弹窗开关状态与批量工具条可见性到 App 层，避免全局悬浮胶囊重叠
    useEffect(() => {
        onAutomationModalOpenChange?.(automationModal.isOpen);
        return () => {
            onAutomationModalOpenChange?.(false);
        };
    }, [automationModal.isOpen, onAutomationModalOpenChange]);

    const isFloatbarVisible = (resultReady && selection.selectedIds.size > 0) || accountProbes.batchProgress.running;
    useEffect(() => {
        onFloatbarVisibleChange?.(isFloatbarVisible);
        return () => {
            onFloatbarVisibleChange?.(false);
        };
    }, [isFloatbarVisible, onFloatbarVisibleChange]);

    // 快捷导出等待原查询成功（含失败后重试）；用户改了范围则取消，不迁移到新结果。
    const pendingExport = useRef(null);
    const intentKey = useMemo(() => JSON.stringify([queryKey, [...selection.selectedIds]]), [queryKey, selection.selectedIds]);
    useEffect(() => {
        if (!pendingAction?.id || pendingAction.id === handledActionIdRef.current) return;
        if (pendingAction.type === 'export') {
            if (pendingExport.current?.id !== pendingAction.id) {
                pendingExport.current = { id: pendingAction.id, intentKey };
            }
            if (pendingExport.current.intentKey !== intentKey) {
                handledActionIdRef.current = pendingAction.id;
                onConsumePendingAction?.(pendingAction.id);
                notifyError('查询范围已变化，请重新发起导出');
                return;
            }
            if (!scopeIsCurrent()) return;
        }
        handledActionIdRef.current = pendingAction.id;
        onConsumePendingAction?.(pendingAction.id);

        if (pendingAction.type === 'search') {
            searchInputRef.current?.focus();
            searchInputRef.current?.select?.();
        } else if (pendingAction.type === 'export') {
            handleOpenExportDialog();
        } else if (pendingAction.type === 'automation_monitor') {
            openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' });
        }
    }, [pendingAction, onConsumePendingAction, handleOpenExportDialog, openAutomationCenter, automation.job?.mode, intentKey, scopeIsCurrent, notifyError]);

    // 响应来自 App（EditModal）的单账号改密 / 换 2FA 触发请求（等待自动化快照与账号列表加载完成，避免挂载竞态）
    useEffect(() => {
        if (!pendingRotateAccountRequest?.seq) {
            handledRotateSeqRef.current = null;
            return;
        }
        if (pendingRotateAccountRequest.seq === handledRotateSeqRef.current) return;
        if (automation.loading || loading) return;
        handledRotateSeqRef.current = pendingRotateAccountRequest.seq;
        const targetAccount = pendingRotateAccountRequest.account;
        onConsumePendingRotateAccount?.();
        if (targetAccount?.id) {
            handleOpenSingleRotateSecurity(targetAccount);
        }
    }, [
        pendingRotateAccountRequest,
        automation.loading,
        loading,
        onConsumePendingRotateAccount,
        handleOpenSingleRotateSecurity,
    ]);

    // 选中项可能跨页，仅对刚确认过状态且未被任务占用的配置执行操作。
    const resolveBatchProfiles = async (ids, cacheOnly) => {
        const byId = new Map(accounts.map(acc => [acc.id, acc.email]));
        const emails = ids.map(id => byId.get(id));
        const latest = await queryBrowserStatuses(api.getBrowserStatuses, emails.filter(Boolean));
        if (!latest || emails.some(email => !email || !Object.prototype.hasOwnProperty.call(latest, email))
            || ids.some(id => automatingAccountIdsRef.current.has(id))) {
            notifyError('部分浏览器状态无法确认或账号已被任务占用，请稍后重试');
            return null;
        }
        const eligible = ids.filter(id => cacheOnly ? latest[byId.get(id)] === 'created' : latest[byId.get(id)] !== 'none');
        if (!eligible.length) {
            onNotify?.(cacheOnly ? '没有可清理的配置，请先退出运行中或后台驻留的浏览器' : '选中的账号均未创建浏览器配置，无需重置');
            return null;
        }
        return eligible;
    };

    const handleBatchClearBrowserCache = async () => {
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return;
        const targetIds = Array.from(selection.selectedIds);
        if (hasInlineSavingInIds(targetIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (hasBusyBrowserInIds(targetIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return;
        }
        const editingAccountId = inlineEditRef.current.editingCell?.accountId;
        if (editingAccountId !== undefined && editingAccountId !== null && targetIds.includes(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }

        setBatchProcessing(true);
        try {
            const eligible = await resolveBatchProfiles(targetIds, true);
            if (!eligible || !scopeIsCurrent()) return;
            const result = await api.clearBrowserCache(eligible);
            if (!result.success) {
                notifyError(result.message || '清理浏览器缓存失败');
                return;
            }
            const skipped = targetIds.length - eligible.length;
            onNotify?.(describeClearCacheResult(result.data) + (skipped ? `；另跳过 ${skipped} 个未创建、运行中或后台驻留的配置` : ''));
        } finally {
            setBatchProcessing(false);
        }
    };

    const handleBatchResetBrowser = async () => {
        if (!scopeIsCurrent() || selection.selectedIds.size === 0 || isBatchProcessingRef.current) return;
        const targetIds = Array.from(selection.selectedIds);
        if (hasInlineSavingInIds(targetIds)) {
            notifyError('账号正在保存修改，请稍后再执行操作');
            return;
        }
        if (hasBusyBrowserInIds(targetIds)) {
            notifyError('部分选中账号正在打开或重置浏览器，请稍后再试');
            return;
        }
        const editingAccountId = inlineEditRef.current.editingCell?.accountId;
        if (editingAccountId !== undefined && editingAccountId !== null && targetIds.includes(editingAccountId)) {
            notifyError('部分选中账号正在行内编辑，请先完成或取消编辑后再操作');
            return;
        }

        const accountById = new Map(accounts.map(acc => [acc.id, acc]));
        const allKnownNone = targetIds.length > 0 && targetIds.every(id => {
            const acc = accountById.get(id);
            if (!acc?.email) return false;
            return Object.prototype.hasOwnProperty.call(browserStatuses, acc.email)
                && browserStatuses[acc.email] === 'none';
        });
        if (allKnownNone) {
            onNotify?.('选中的账号均未创建浏览器配置，无需重置');
            return;
        }

        const addedResetIds = [];
        for (const id of targetIds) {
            if (!resettingBrowserIdsRef.current.has(id)) {
                resettingBrowserIdsRef.current.add(id);
                addedResetIds.push(id);
            }
        }
        if (addedResetIds.length > 0) {
            setResettingBrowserIds(new Set(resettingBrowserIdsRef.current));
        }
        setBatchProcessing(true);

        try {
            const count = targetIds.length;
            const confirmed = await confirmDialog(
                `确定完全重置选中的 ${count} 个账号的独立浏览器吗？\n\n此操作将彻底删除所选账号的浏览器配置目录（包含登录状态、Cookie、书签、扩展与全部本地数据），恢复为首次打开时的全新状态；对应的浏览器窗口或后台驻留实例将被自动关闭（不影响其他账号与系统默认浏览器）。\n账号记录本身不受影响，此操作不可撤销。`,
                {
                    title: '批量完全重置浏览器',
                    kind: 'warning',
                    okLabel: '确认完全重置',
                    cancelLabel: '取消',
                },
            );
            if (!confirmed) return;

            const eligible = await resolveBatchProfiles(targetIds, false);
            if (!eligible || !scopeIsCurrent()) return;
            const result = await api.resetBrowserProfiles(eligible, true);
            if (!result.success) {
                notifyError(result.message || '批量重置浏览器失败');
                return;
            }
            const data = result.data || {};
            const hasIssue = hasResetProfilesIssue(data);
            onNotify?.(
                describeResetProfilesResult(data, { includeNotFound: true }),
                hasIssue ? 'error' : 'success',
            );
            await syncBrowserStatusAfterMutation();
        } finally {
            if (addedResetIds.length > 0) {
                for (const id of addedResetIds) {
                    resettingBrowserIdsRef.current.delete(id);
                }
                setResettingBrowserIds(new Set(resettingBrowserIdsRef.current));
            }
            setBatchProcessing(false);
        }
    };

    return (
        <>
            <PageToolbar
                title="账号库"
                subtitle="管理您的所有谷歌账号资产"
                left={<span className="chip font-mono">{resultReady ? `${accounts.length} 条` : resultFailed ? '加载失败' : '查询中'}</span>}
                right={
                    <div className="flex items-center gap-2 flex-wrap">
                        <GlassSearch
                            ref={searchInputRef}
                            value={search}
                            onChange={handleSearchChange}
                            onClear={() => {
                                setSearch('');
                                pagination.resetPage();
                                onSearchChange?.('');
                                searchInputRef.current?.focus();
                            }}
                            placeholder="搜索邮箱或备注内容..."
                            ariaLabel="搜索邮箱或备注内容"
                            shortcutHint="Ctrl+K"
                        />
                        {automation.isRunning || automation.waitingHumanItems.length > 0 ? (
                            <GlassButton
                                glass
                                pill
                                prominent={automation.waitingHumanItems.length > 0}
                                onClick={() => openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' })}
                                title="点击打开浏览器自动化任务中心"
                            >
                                <FluentIcon name="bot" size={16} />
                                <span>
                                    自动化 {(automation.job?.succeeded || 0) + (automation.job?.skipped || 0) + (automation.job?.failed || 0)}/{automation.job?.total || 0}
                                    {automation.waitingHumanItems.length > 0 ? ` · ${automation.waitingHumanItems.length} 待人工` : ''}
                                </span>
                            </GlassButton>
                        ) : (
                            <>
                                <GlassButton
                                    glass
                                    pill
                                    disabled={!resultReady}
                                    onClick={() => openAutomationCenter(
                                        'login_only',
                                        selectedAccountIds.length > 0 ? 'selected' : 'filtered',
                                        { startNew: true },
                                    )}
                                    title="批量自动打开独立浏览器登录 Google 账号"
                                >
                                    <FluentIcon name="browser" size={16} />
                                    <span>一键登录</span>
                                </GlassButton>
                                <GlassButton
                                    glass
                                    pill
                                    disabled={!resultReady}
                                    onClick={() => openAutomationCenter(
                                        'protocol_probe',
                                        selectedAccountIds.length > 0 ? 'selected' : 'filtered',
                                        { startNew: true },
                                    )}
                                    title="免启动 Chrome，高并发纯协议校验 Cookie 会话、反重力、Colab、Flow 积分，可选订阅与家庭组；等级仅用已有反重力 OAuth"
                                >
                                    <FluentIcon name="shield" size={16} />
                                    <span>纯协议全检</span>
                                </GlassButton>
                                <GlassButton
                                    glass
                                    pill
                                    disabled={!resultReady}
                                    onClick={() => openAutomationCenter(
                                        'full_probe',
                                        selectedAccountIds.length > 0 ? 'selected' : 'filtered',
                                        { startNew: true },
                                    )}
                                    title="仅 Colab 按需回退浏览器；会员等级不启动浏览器，缺少反重力 OAuth 请手动授权"
                                >
                                    <FluentIcon name="sparkle" size={16} />
                                    <span>一键全检</span>
                                </GlassButton>
                                <GlassButton
                                    glass
                                    pill
                                    disabled={!resultReady}
                                    onClick={() => openAutomationCenter(
                                        'rotate_security',
                                        selectedAccountIds.length > 0 ? 'selected' : 'filtered',
                                        { startNew: true },
                                    )}
                                    title="批量自动修改 Google 登录密码与更换 Authenticator 2FA 密钥并写回管理器"
                                >
                                    <FluentIcon name="key" size={16} />
                                    <span>改密/换2FA</span>
                                </GlassButton>
                            </>
                        )}
                        <GlassButton
                            glass
                            pill
                            onClick={() => setProbeSettingsOpen(true)}
                            title="配置账号自动检测、OAuth 凭据与状态同步策略"
                        >
                            <FluentIcon name="settings" size={16} />
                            <span>检测设置</span>
                        </GlassButton>
                        <GlassButton
                            glass
                            pill
                            disabled={!resultReady}
                            onClick={handleOpenExportDialog}
                            title="导出账号为文本文件"
                        >
                            <FluentIcon name="export" size={16} />
                            <span>导出账号</span>
                        </GlassButton>
                    </div>
                }
            />

            <div className={`list-wrap page-in space-y-3.5 ${((resultReady && selection.selectedIds.size > 0) || accountProbes.batchProgress.running) ? 'has-floatbar' : ''}`}>
                {!resultReady ? (
                    <div className="group p-8 text-center gm-text-2" role="status">
                        {resultFailed ? (
                            <>账号查询失败，请重试或修改搜索条件。 <button type="button" className="btn" onClick={onRetrySearch}>重试</button></>
                        ) : '正在查询账号…'}
                    </div>
                ) : <>
                {/* 横向液态玻璃分类筛选条（常驻显示，支持添加/管理自定义分类与未分类筛选） */}
                <div className="gm-filter-strip" role="group" aria-label="账号分类筛选">
                    <button
                        type="button"
                        onClick={() => { setGroupFilter(null); pagination.resetPage(); }}
                        className={`gm-filter-pill inline-flex items-center gap-1.5 ${!groupFilter ? 'is-active' : ''}`}
                    >
                        <span>全部</span>
                        <span className="font-mono text-[10.5px] opacity-75">{fullListReady ? countSourceAccounts.length : '—'}</span>
                    </button>

                    {mergedGroups.map(group => {
                        const isActive = groupFilter === group;
                        const catColor = categoryColorMap[group];
                        const colorMeta = catColor ? getCategoryColorMeta(catColor) : null;
                        const count = fullListReady ? categoryCounts[group] || 0 : '—';
                        return (
                            <button
                                key={group}
                                type="button"
                                onClick={() => {
                                    setGroupFilter(isActive ? null : group);
                                    pagination.resetPage();
                                }}
                                className={`gm-filter-pill inline-flex items-center gap-1.5 ${isActive ? 'is-active' : ''}`}
                                style={isActive && colorMeta ? {
                                    background: colorMeta.bg,
                                    borderColor: colorMeta.border,
                                    color: colorMeta.text,
                                } : undefined}
                            >
                                {colorMeta && (
                                    <span
                                        className="w-1.5 h-1.5 rounded-full shrink-0"
                                        style={{ background: colorMeta.dot }}
                                        aria-hidden="true"
                                    />
                                )}
                                <span>{group}</span>
                                <span className="font-mono text-[10.5px] opacity-70">{count}</span>
                            </button>
                        );
                    })}

                    {(uncategorizedCount > 0 || groupFilter === UNCATEGORIZED_FILTER_KEY) && mergedGroups.length > 0 && (
                        <button
                            type="button"
                            onClick={() => {
                                setGroupFilter(groupFilter === UNCATEGORIZED_FILTER_KEY ? null : UNCATEGORIZED_FILTER_KEY);
                                pagination.resetPage();
                            }}
                            className={`gm-filter-pill inline-flex items-center gap-1.5 ${groupFilter === UNCATEGORIZED_FILTER_KEY ? 'is-active' : ''}`}
                        >
                            <span>未分类</span>
                            <span className="font-mono text-[10.5px] opacity-70">{fullListReady ? uncategorizedCount : '—'}</span>
                        </button>
                    )}

                    {typeof onCreateCategory === 'function' && (
                        <button
                            type="button"
                            onClick={() => setCategoryDialogOpen(true)}
                            className="gm-filter-pill inline-flex items-center gap-1"
                            style={{
                                borderStyle: 'dashed',
                                color: 'var(--accent)',
                                borderColor: 'color-mix(in srgb, var(--accent) 40%, transparent)',
                            }}
                            title="添加或自定义谷歌邮箱分类"
                        >
                            <FluentIcon name="add" size={13} />
                            <span>添加分类</span>
                        </button>
                    )}

                    {typeof onCreateCategory === 'function' && (accountCategories.length > 0 || adHocTags.length > 0) && (
                        <button
                            type="button"
                            onClick={() => setCategoryDialogOpen(true)}
                            className="gm-filter-pill inline-flex items-center gap-1"
                            title="重命名、改色或删除分类"
                        >
                            <FluentIcon name="settings" size={13} />
                            <span>管理分类</span>
                        </button>
                    )}
                </div>

                {/* 健康与权益快捷筛选条 */}
                <div className="gm-filter-strip" role="group" aria-label="检测状态快捷筛选">
                    {PROBE_QUICK_FILTERS.map(item => {
                        const active = probeFilter === item.id;
                        const count = probeFilterCounts[item.id] ?? 0;
                        return (
                            <button
                                key={item.id}
                                type="button"
                                onClick={() => {
                                    setProbeFilter(active && item.id !== 'all' ? 'all' : item.id);
                                    pagination.resetPage();
                                }}
                                className={`gm-filter-pill inline-flex items-center gap-1.5 ${active ? 'is-active' : ''}`}
                            >
                                <span>{item.label}</span>
                                <span className="font-mono text-[10.5px] opacity-70">{count}</span>
                            </button>
                        );
                    })}
                </div>

                {/* 表格 */}
                <AccountTable
                    paginatedData={visiblePage}
                    pagination={pagination}
                    loading={loading}
                    sortConfig={sortConfig}
                    onSortChange={handleSortChange}
                    selectedIds={selection.selectedIds}
                    onToggleSelectAll={(items) => {
                        if (!isBatchProcessingRef.current) selection.toggleSelectAll(items);
                    }}
                    onToggleCheckbox={(id) => {
                        if (!isBatchProcessingRef.current) selection.toggleCheckbox(id);
                    }}
                    onRowMouseDown={(e, accId) => {
                        if (!isBatchProcessingRef.current) {
                            selection.handleRowMouseDown(e, accId, visiblePage, inlineEdit.editingCell);
                        }
                    }}
                    onRowMouseEnter={(accId) => {
                        if (!isBatchProcessingRef.current) {
                            selection.handleRowMouseEnter(accId, visiblePage);
                        }
                    }}
                    editingCell={inlineEdit.editingCell}
                    editValue={inlineEdit.editValue}
                    setEditValue={inlineEdit.setEditValue}
                    inputRef={inlineEdit.inputRef}
                    showSuggestions={inlineEdit.showSuggestions}
                    filteredSuggestions={inlineEdit.filteredSuggestions}
                    onCellClick={(value, label) => inlineEdit.handleCellClick(value, label, copyToClipboard)}
                    onCellDoubleClick={handleGuardedCellDoubleClick}
                    onEditableInputBlur={inlineEdit.handleEditableInputBlur}
                    onKeyDown={inlineEdit.handleKeyDown}
                    onSelectSuggestion={inlineEdit.selectSuggestion}
                    toggleStatus={handleGuardedToggleStatus}
                    onEdit={(acc) => {
                        if (
                            isBatchProcessingRef.current
                            || openingBrowserIdsRef.current.has(acc.id)
                            || resettingBrowserIdsRef.current.has(acc.id)
                            || automatingAccountIdsRef.current.has(acc.id)
                        ) return;
                        if (inlineEditRef.current?.editingCell?.accountId === acc.id) {
                            notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
                            return;
                        }
                        if (isInlineSaving(acc.id)) {
                            notifyError('账号正在保存修改，请稍后再执行操作');
                            return;
                        }
                        onEdit(acc);
                    }}
                    onDelete={(id) => {
                        if (
                            isBatchProcessingRef.current
                            || openingBrowserIdsRef.current.has(id)
                            || resettingBrowserIdsRef.current.has(id)
                            || automatingAccountIdsRef.current.has(id)
                        ) return;
                        if (inlineEditRef.current?.editingCell?.accountId === id) {
                            notifyError('该账号正在行内编辑，请先完成或取消编辑后再操作');
                            return;
                        }
                        if (isInlineSaving(id)) {
                            notifyError('账号正在保存修改，请稍后再执行操作');
                            return;
                        }
                        onDelete(id);
                    }}
                    copyToClipboard={copyToClipboard}
                    copyAllInfo={copyAllInfo}
                    copyPhoneWithSmsUrl={copyPhoneWithSmsUrl}
                    openHistoryDrawer={openHistoryDrawer}
                    twoFACodes={twoFACodes}
                    smsCodes={smsCodes}
                    onSmsRefresh={handleSmsRefresh}
                    onSmsCopy={handleSmsCopy}
                    browserStatuses={browserStatuses}
                    browserStatusLoading={browserStatusLoading}
                    canFocusAutomation={canFocusAutomation}
                    openingBrowserIds={openingBrowserIds}
                    resettingBrowserIds={resettingBrowserIds}
                    isBatchProcessing={isBatchProcessing || accountProbes.batchProgress.running}
                    onOpenBrowser={handleOpenBrowser}
                    onResetBrowser={handleResetBrowser}
                    categoryColorMap={categoryColorMap}
                    knownCategoryNames={knownCategoryNames}
                    accountProbes={accountProbes.probesById}
                    probingIds={accountProbes.probingIds}
                    automationItemsById={activeAutomationItems}
                    automatingAccountIds={automatingAccountIds}
                    onOpenAutomationCenter={() => openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered')}
                    onProbeAccount={handleQuickProbeAccount}
                    onOpenProbeDialog={(acc) => setProbeDialogAccountId(acc.id)}
                    onOpenProbeActionUrl={handleOpenProbeActionUrl}
                />

                {/* 分页 */}
                {!loading && probeFilteredAccounts.length > 0 && (
                    <Pagination
                        currentPage={pagination.currentPage}
                        totalPages={pagination.totalPages}
                        totalItems={pagination.totalItems}
                        pageSize={pagination.pageSize}
                        onPageChange={pagination.goToPage}
                        onPageSizeChange={pagination.changePageSize}
                        hasNextPage={pagination.hasNextPage}
                        hasPrevPage={pagination.hasPrevPage}
                    />
                )}
                </>}
            </div>

            {/* 悬浮液态玻璃批量操作条（位于 .page-in 外层避免 transform 影响 fixed 定位） */}
            <BatchToolbar
                selectedCount={resultReady ? selection.selectedIds.size : 0}
                totalResultCount={resultReady ? currentResultAccountIds.length : 0}
                canSelectAllCurrentResult={canSelectAllCurrentResult}
                isBatchProcessing={isBatchProcessing}
                onSelectAllCurrentResult={handleSelectAllCurrentResult}
                onBatchEdit={handleBatchEdit}
                onBatchDelete={handleBatchDelete}
                onBatchClearBrowserCache={handleBatchClearBrowserCache}
                onBatchResetBrowser={handleBatchResetBrowser}
                onBatchAutoLogin={handleBatchAutoLogin}
                onBatchAutoProbe={handleBatchAutoProbe}
                onBatchProtocolProbe={handleBatchProtocolProbe}
                onBatchProtocolAppeal={handleBatchProtocolAppeal}
                onBatchRotateSecurity={handleBatchRotateSecurity}
                onBatchProbe={handleBatchProbeOAuth}
                onBatchProbeWithBrowser={handleBatchProbeWithBrowser}
                batchProbeProgress={accountProbes.batchProgress}
                onCancelBatchProbe={accountProbes.cancelBatchProbe}
                onClearSelection={() => {
                    if (!isBatchProcessingRef.current && !accountProbes.batchProgress.running) {
                        selection.clearSelection();
                    }
                }}
            />

            {/* 历史记录抽屉 */}
            <HistoryDrawer
                isOpen={historyDrawer.isOpen}
                onClose={closeHistoryDrawer}
                account={historyDrawer.account}
            />

            {/* 导出配置对话框 */}
            <ExportDialog
                isOpen={resultReady && exportDialog.isOpen}
                onClose={() => setExportDialog({ isOpen: false, mode: 'all' })}
                onExport={handleExportAccounts}
                exportMode={exportDialog.mode}
                exportScopeCounts={exportScopeCounts}
                previewAccounts={previewAccountsForExport}
            />

            <PromptDialog
                isOpen={Boolean(batchEditPrompt)}
                title={batchEditPrompt ? `批量设置${batchEditPrompt.fieldLabel}` : ''}
                description={batchEditPrompt ? `将应用到选中的 ${batchEditPrompt.count} 个账号；留空表示清空该字段。` : ''}
                label={batchEditPrompt?.fieldLabel || ''}
                submitLabel="应用"
                onSubmit={(value) => applyBatchEdit(batchEditPrompt.field, value)}
                onCancel={() => setBatchEditPrompt(null)}
            />

            {/* 批量设置分类 / 标签弹窗 */}
            {batchCategoryModal && renderInBody(
                <div
                    className="gm-overlay"
                    role="dialog"
                    aria-modal="true"
                    aria-label="批量设置分类"
                    onClick={() => setBatchCategoryModal(null)}
                >
                    <div
                        className="gm-modal glass w-full max-w-md"
                        data-lens="sheet"
                        onClick={(e) => e.stopPropagation()}
                    >
                        <div className="gm-modal-header">
                            <h3 className="gm-title text-base">批量设置分类 / 标签</h3>
                            <button
                                type="button"
                                onClick={() => setBatchCategoryModal(null)}
                                className="gbtn icon"
                                style={{ width: 30, height: 30, minWidth: 30 }}
                                aria-label="关闭批量分类"
                            >
                                <FluentIcon name="dismiss" size={16} />
                            </button>
                        </div>
                        <form onSubmit={applyBatchCategoryAssignment}>
                            <div className="gm-modal-body space-y-3.5">
                                <p className="text-xs gm-text-2">
                                    将应用到选中的 {batchCategoryModal.count} 个账号；不勾选且输入框留空时，覆盖模式会清空原有分类。
                                </p>

                                {mergedGroups.length > 0 && (
                                    <div className="space-y-1.5">
                                        <span className="text-xs font-medium gm-text-2 block">点击选择分类（可多选）</span>
                                        <div className="flex flex-wrap gap-1.5">
                                            {mergedGroups.map(name => {
                                                const active = batchSelectedCats.includes(name);
                                                const catColor = categoryColorMap[name];
                                                const meta = catColor ? getCategoryColorMeta(catColor) : null;
                                                return (
                                                    <button
                                                        key={name}
                                                        type="button"
                                                        onClick={() => toggleBatchSelectedCat(name)}
                                                        className={`gm-filter-pill inline-flex items-center gap-1.5 ${active ? 'is-active' : ''}`}
                                                        style={active && meta ? {
                                                            background: meta.bg,
                                                            borderColor: meta.border,
                                                            color: meta.text,
                                                        } : undefined}
                                                    >
                                                        {meta && (
                                                            <span
                                                                className="w-1.5 h-1.5 rounded-full"
                                                                style={{ background: meta.dot }}
                                                                aria-hidden="true"
                                                            />
                                                        )}
                                                        <span>{name}</span>
                                                        {active && <FluentIcon name="check" size={12} />}
                                                    </button>
                                                );
                                            })}
                                        </div>
                                    </div>
                                )}

                                {typeof onCreateCategory === 'function' && (
                                    <div className="space-y-1">
                                        <span className="text-xs font-medium gm-text-2 block">快速新建自定义分类</span>
                                        <div className="flex items-center gap-1.5">
                                            <input
                                                type="text"
                                                maxLength={40}
                                                value={batchQuickCatName}
                                                onChange={(e) => {
                                                    setBatchQuickCatName(e.target.value);
                                                    if (batchQuickCatError) setBatchQuickCatError('');
                                                }}
                                                onKeyDown={(e) => {
                                                    if (e.key === 'Enter') {
                                                        e.preventDefault();
                                                        handleCreateBatchQuickCategory();
                                                    }
                                                }}
                                                placeholder="输入新分类名，如：AI 订阅"
                                                className="gm-input flex-1 h-8 text-xs"
                                            />
                                            <button
                                                type="button"
                                                onClick={handleCreateBatchQuickCategory}
                                                disabled={creatingBatchQuickCat || !batchQuickCatName.trim()}
                                                className="gm-btn gm-btn-secondary gm-btn-sm shrink-0"
                                            >
                                                <FluentIcon name="add" size={13} />
                                                <span>新建并选中</span>
                                            </button>
                                        </div>
                                        {batchQuickCatError && (
                                            <p role="alert" className="text-xs" style={{ color: 'var(--danger)' }}>
                                                {batchQuickCatError}
                                            </p>
                                        )}
                                    </div>
                                )}

                                <label className="block space-y-1">
                                    <span className="text-xs font-medium gm-text-2">其他自定义标签（可选）</span>
                                    <input
                                        type="text"
                                        value={batchCustomTagInput}
                                        onChange={(e) => {
                                            setBatchCustomTagInput(e.target.value);
                                            if (batchCategoryError) setBatchCategoryError('');
                                        }}
                                        placeholder="多个可用逗号分隔，留空则仅使用上方所选分类"
                                        className="gm-input w-full text-xs"
                                    />
                                </label>

                                <div className="flex items-center gap-3 pt-1">
                                    <label className="flex items-center gap-1.5 text-xs gm-text-2 cursor-pointer">
                                        <input
                                            type="radio"
                                            name="batchCategoryMode"
                                            value="replace"
                                            checked={batchCategoryMode === 'replace'}
                                            onChange={() => {
                                                setBatchCategoryMode('replace');
                                                if (batchCategoryError) setBatchCategoryError('');
                                            }}
                                        />
                                        <span>覆盖原有分类</span>
                                    </label>
                                    <label className="flex items-center gap-1.5 text-xs gm-text-2 cursor-pointer">
                                        <input
                                            type="radio"
                                            name="batchCategoryMode"
                                            value="append"
                                            checked={batchCategoryMode === 'append'}
                                            onChange={() => {
                                                setBatchCategoryMode('append');
                                                if (batchCategoryError) setBatchCategoryError('');
                                            }}
                                        />
                                        <span>追加到现有分类</span>
                                    </label>
                                </div>
                                {batchCategoryError && (
                                    <p role="alert" className="text-xs" style={{ color: 'var(--danger)' }}>
                                        {batchCategoryError}
                                    </p>
                                )}
                            </div>
                            <div className="gm-modal-footer">
                                <button
                                    type="button"
                                    onClick={() => setBatchCategoryModal(null)}
                                    className="gbtn glass flex-1"
                                    data-lens="cap"
                                >
                                    取消
                                </button>
                                <button type="submit" className="gbtn glass prominent flex-1" data-lens="cap">
                                    应用
                                </button>
                            </div>
                        </form>
                    </div>
                </div>,
            )}

            {/* 账号自定义分类管理弹窗 */}
            <AccountCategoryDialog
                isOpen={categoryDialogOpen}
                categories={accountCategories}
                categoryCounts={fullListReady ? categoryCounts : null}
                adHocTags={adHocTags}
                onCreateCategory={onCreateCategory}
                onUpdateCategory={onUpdateCategory}
                onDeleteCategory={onDeleteCategory}
                onClose={handleCloseCategoryDialog}
            />

            {/* 单账号检测与授权详情弹窗 */}
            <AccountProbeDialog
                isOpen={Boolean(probeDialogAccount)}
                account={probeDialogAccount}
                probe={probeDialogAccount ? accountProbes.probesById[probeDialogAccount.id] : null}
                probing={probeDialogAccount ? accountProbes.probingIds.has(probeDialogAccount.id) : false}
                twoFAInfo={probeDialogAccount ? twoFACodes[probeDialogAccount.id] : null}
                smsEntry={probeDialogAccount ? smsCodes[probeDialogAccount.id] : null}
                onSmsRefresh={handleSmsRefresh}
                onCopy={copyToClipboard}
                onProbeAccount={handleDialogProbeAccount}
                onProbeUpdated={(updated) => {
                    accountProbes.upsertProbe(updated);
                    onProbeStateChanged?.();
                }}
                onRefreshProbe={() => {
                    accountProbes.refreshProbes?.();
                    onProbeStateChanged?.();
                }}
                onAccountSynced={handleProbeAccountSynced}
                onOpenSettings={() => {
                    setProbeDialogAccountId(null);
                    setProbeSettingsOpen(true);
                }}
                automationRunning={automationRunning}
                accountAutomating={Boolean(probeDialogAccount && automatingAccountIds.has(probeDialogAccount.id))}
                onOpenAutomationCenter={() => {
                    setProbeDialogAccountId(null);
                    openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' });
                }}
                onRunSingleAutomation={resultReady && currentResultAccountIds.includes(probeDialogAccountId) ? handleRunSingleAutomation : undefined}
                onOpenSingleRotateSecurity={resultReady && currentResultAccountIds.includes(probeDialogAccountId) ? handleOpenSingleRotateSecurity : undefined}
                onNotify={onNotify}
                onClose={() => setProbeDialogAccountId(null)}
            />

            {/* 账号自动检测全局设置弹窗 */}
            <AccountProbeSettingsDialog
                isOpen={probeSettingsOpen}
                onSaved={(saved) => {
                    if (saved && typeof saved === 'object' && 'cookiesSynced' in saved) {
                        accountProbes.refreshProbes?.();
                        onProbeStateChanged?.();
                        return;
                    }
                    const nextProbeSettings = saved && typeof saved === 'object'
                        ? ('probeSettings' in saved
                            ? saved.probeSettings
                            : ('autoSyncStatus' in saved ? saved : null))
                        : null;
                    if (nextProbeSettings && typeof nextProbeSettings === 'object') {
                        accountProbes.setSettings(nextProbeSettings);
                    }
                    if (saved && typeof saved === 'object' && saved.automationSettings) {
                        automation.applyLocalSettings?.(saved.automationSettings);
                        automation.setSettings?.(saved.automationSettings);
                    }
                    automation.refreshSettings?.();
                    onProbeStateChanged?.();
                }}
                onNotify={onNotify}
                onClose={() => setProbeSettingsOpen(false)}
            />

            {/* 浏览器自动化任务中心弹窗 */}
            <AutomationCenterModal
                isOpen={automationModal.isOpen}
                scopeReady={Boolean(scopeToken && automationModal.scopeToken === scopeToken)}
                isScopeCurrent={scopeIsCurrent}
                onClose={() => setAutomationModal(prev => ({ ...prev, isOpen: false }))}
                initialMode={automationModal.mode}
                initialScope={automationModal.scope}
                initialViewMode={automationModal.initialViewMode}
                singleTargetAccountId={automationModal.singleTargetAccountId ?? null}
                openSeq={automationModal.openSeq}
                selectedIds={selectedAccountIds}
                filteredIds={currentResultAccountIds}
                allIds={allAccountIds}
                allScopeReady={fullListReady}
                accountsById={accountsById}
                probesById={accountProbes.probesById}
                smsCodes={smsCodes}
                onSmsRefresh={handleSmsRefresh}
                onOpenProbeActionUrl={handleOpenProbeActionUrl}
                onOpenSettings={() => setProbeSettingsOpen(true)}
                onCopy={copyToClipboard}
                onNotify={onNotify}
                automation={automation}
            />

            {/* 后台运行悬浮进度胶囊（外部由 App 统一托管时不再重复渲染） */}
            {!externalAutomation && (
                <AutomationFloatingPill
                    isModalOpen={automationModal.isOpen}
                    job={automation.job}
                    isRunning={automation.isRunning}
                    isPaused={automation.isPaused}
                    waitingHumanItems={automation.waitingHumanItems}
                    liftAboveFloatbar={(resultReady && selection.selectedIds.size > 0) || accountProbes.batchProgress.running}
                    onOpenModal={() => openAutomationCenter(automation.job?.mode || 'full_probe', 'filtered', { initialViewMode: 'auto' })}
                />
            )}
        </>
    );
};

export default AccountListView;
