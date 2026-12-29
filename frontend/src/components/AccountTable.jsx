import {
    ArrowDown,
    ArrowUp,
    ArrowUpDown,
    Loader2,
    RotateCcw,
    ShieldCheck,
} from 'lucide-react';
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { splitPhoneParts, formatCountryDisplay } from '../utils/phoneUtils';
import { isMultilineField, splitMultiValueLines, getCategoryColorMeta } from '../utils/multiValueField';
import { describeSmsUrl } from '../utils/smsUtils';
import { formatDbTimestamp } from '../utils/timeUtils';
import { getAccountStatusMeta } from '../utils/accountStatus';
import {
    formatBrowserLoginStatusLabel,
    formatColabTierLabel,
    formatColabUnits,
    formatFamilyRoleLabel,
    getMembershipDetails,
    hasOAuthEntitlement,
    formatProbeSourceLabel,
    formatPreflightStatusLabel,
    getAntigravityStatusMeta,
    getAutomationItemStatusMeta,
    hasPendingStatusMismatch,
} from '../utils/accountProbeUtils';
import { renderInBody } from '../utils/portal';
import SmsCodeCell from './SmsCodeCell';
import { useDisplayedTwoFA } from '../hooks/useTwoFA';
import { CountdownBar, EmptyState, FluentIcon } from './glass';

const TwoFACodeButton = ({ secret, info, onCopy, onEdit, flashed }) => {
    const { activeTwoFA, getCurrentCode } = useDisplayedTwoFA(secret, info);
    return (
        <button
            type="button"
            onClick={() => {
                const code = getCurrentCode();
                if (code) onCopy(code);
            }}
            onDoubleClick={onEdit}
            onMouseDown={(e) => e.stopPropagation()}
            className={`gm-cell gm-code-pill select-none flex flex-col items-stretch gap-1 ${flashed ? 'gm-copy-flash' : ''}`}
            title="单击复制2FA验证码，双击编辑密钥"
        >
            <span className="flex items-baseline justify-between gap-1 w-full min-w-0">
                <span className="gm-code-text otp truncate min-w-0">{activeTwoFA?.code || '生成中…'}</span>
                <span className="text-[10px] font-mono gm-text-3 tabular-nums shrink-0">{activeTwoFA ? `${activeTwoFA.expiry}s` : ''}</span>
            </span>
            <CountdownBar remaining={activeTwoFA?.expiry ?? 0} period={30} />
        </button>
    );
};

const BROWSER_STATUS_LABELS = {
    none: '未创建',
    created: '已关闭',
    running: '运行中',
    background: '后台驻留',
    loading: '读取中…',
    unknown: '状态未知',
};

const BROWSER_STATUS_TITLES = {
    none: '打开浏览器（首次打开会新建独立配置并进入 Google 登录页）',
    created: '浏览器已关闭，点击使用该账号的独立配置打开',
    background: '浏览器后台驻留，点击打开新窗口',
    loading: '正在读取浏览器状态…',
    unknown: '浏览器状态未知，点击尝试打开浏览器',
    running: '浏览器运行中，点击切换到该窗口',
};

/** 账号独立浏览器按钮：颜色表示配置目录状态 */
const BrowserButton = ({
    account,
    status,
    loginStatus = null,
    opening,
    resetting,
    disabled = false,
    automating = false,
    canFocus = false,
    onOpen,
}) => {
    const browserStatus = BROWSER_STATUS_LABELS[status] ? status : 'unknown';
    const busy = Boolean(opening || resetting || disabled || (!automating && browserStatus === 'loading'));
    const loginLabel = formatBrowserLoginStatusLabel(loginStatus);
    const baseTitle = resetting
        ? '正在重置浏览器…'
        : opening
            ? '正在打开浏览器…'
            : disabled
                ? '批量操作进行中，请稍候…'
                : automating
                    ? (canFocus ? '点击聚焦自动化浏览器窗口' : `浏览器：${BROWSER_STATUS_LABELS[browserStatus]}｜账号有任务，点击查看任务中心`)
                    : BROWSER_STATUS_TITLES[browserStatus];
    const title = loginLabel && !resetting && !opening && !disabled && !automating
        ? `${baseTitle}｜上次登录态：${loginLabel}`
        : baseTitle;
    return (
        <button
            type="button"
            onClick={() => onOpen(account, automating)}
            onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
            className="gm-icon-btn gm-row-action-btn gm-browser-btn"
            data-status={browserStatus}
            title={title}
            aria-label={baseTitle}
            disabled={busy}
        >
            <FluentIcon name="browser" size={15} />
        </button>
    );
};

/** 单账号完全重置独立浏览器按钮 */
const ResetBrowserButton = ({ account, status, resetting, busy, automating = false, onReset }) => {
    const browserStatus = BROWSER_STATUS_LABELS[status] ? status : 'unknown';
    const hasProfile = ['created', 'running', 'background'].includes(browserStatus);
    const missingHint = {
        loading: '正在读取浏览器状态…',
        unknown: '浏览器状态未知，暂不可重置',
        none: '尚未创建浏览器配置，无需重置',
    }[browserStatus];
    const disabled = !hasProfile || Boolean(resetting || busy || automating);
    const title = resetting
        ? '正在完全重置浏览器…'
        : automating
            ? '账号有任务，暂不可重置'
            : !hasProfile
                ? missingHint
                : busy
                    ? '浏览器或批量操作进行中，请稍候…'
                    : browserStatus === 'background'
                        ? '完全重置浏览器（将关闭后台驻留实例并清空全部本地数据）'
                        : '完全重置浏览器（将关闭该账号的浏览器并清空登录态、Cookie 与全部本地数据）';
    return (
        <button
            type="button"
            onClick={() => onReset(account)}
            onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
            className="gm-icon-btn gm-row-action-btn gm-browser-reset-btn"
            data-status={browserStatus}
            title={title}
            aria-label={title}
            disabled={disabled}
        >
            {resetting ? <Loader2 size={13} className="animate-spin" /> : <RotateCcw size={13} />}
        </button>
    );
};

const splitDateTime = (value) => {
    const raw = formatDbTimestamp(value);
    if (!raw) return { date: '-', time: '' };

    const normalized = raw.replace('T', ' ');
    const match = normalized.match(/^(\d{4}-\d{2}-\d{2})(?:\s+(\d{2}:\d{2}:\d{2}))?/);
    if (match) {
        return {
            date: match[1],
            time: match[2] || '--:--:--',
        };
    }

    const ts = Date.parse(raw);
    if (Number.isNaN(ts)) return { date: raw, time: '--:--:--' };
    const date = new Date(ts);
    return {
        date: date.toISOString().slice(0, 10),
        time: date.toTimeString().slice(0, 8),
    };
};

const SINGLE_LINE_EDITOR_CONFIG = {
    default: { minWidth: 220, maxWidth: 520, minChars: 18, align: 'left' },
    email: { minWidth: 280, maxWidth: 680, minChars: 28, align: 'left' },
    password: { minWidth: 240, maxWidth: 560, minChars: 22, align: 'left' },
    recovery: { minWidth: 280, maxWidth: 680, minChars: 28, align: 'left' },
    secret: { minWidth: 260, maxWidth: 620, minChars: 24, align: 'right' },
    phone: { minWidth: 280, maxWidth: 620, minChars: 24, align: 'right' },
    smsUrl: { minWidth: 280, maxWidth: 560, minChars: 24, align: 'right' },
    regYear: { minWidth: 120, maxWidth: 180, minChars: 10, align: 'right' },
    country: { minWidth: 160, maxWidth: 320, minChars: 12, align: 'right' },
};

const getSingleLineEditorWidth = (field, currentValue, placeholder = '') => {
    const config = SINGLE_LINE_EDITOR_CONFIG[field] || SINGLE_LINE_EDITOR_CONFIG.default;
    const placeholderLength = Math.min(String(placeholder || '').trim().length, 24);
    const contentLength = Math.max(
        String(currentValue || '').trim().length,
        placeholderLength,
        config.minChars,
    );
    return Math.min(Math.max(contentLength * 9 + 44, config.minWidth), config.maxWidth);
};

/** 行内编辑浮层（Portal 挂载到 document.body，按真实面板高度与主工作区安全边界智能定位） */
const InlineCellEditorPortal = ({
    field,
    multiline,
    placeholder,
    editValue,
    setEditValue,
    inputRef,
    onKeyDown,
    onBlur,
    onAppendLine,
    showSuggestions,
    filteredSuggestions,
    onSelectSuggestion,
}) => {
    const anchorRef = useRef(null);
    const panelRef = useRef(null);
    const lockedWidthRef = useRef(null);
    const lockedSessionKeyRef = useRef('');

    const sessionKey = `${field}:${multiline ? 'multiline' : 'single'}`;
    if (lockedSessionKeyRef.current !== sessionKey) {
        lockedSessionKeyRef.current = sessionKey;
        lockedWidthRef.current = multiline
            ? null
            : getSingleLineEditorWidth(field, editValue, placeholder);
    }

    const computePosition = useCallback(() => {
        const viewportWidth = typeof window !== 'undefined' && window.innerWidth > 0 ? window.innerWidth : 1024;
        const viewportHeight = typeof window !== 'undefined' && window.innerHeight > 0 ? window.innerHeight : 768;
        const anchorEl = anchorRef.current;
        const rect = anchorEl?.getBoundingClientRect?.() || {
            top: 12,
            left: 12,
            right: 12,
            bottom: 46,
            width: 0,
            height: 34,
        };
        const hasLayoutRect = Boolean(anchorEl && (rect.width > 0 || rect.height > 0));

        const scrollerEl = anchorEl?.closest?.('.scroller') || null;
        const mainEl = anchorEl?.closest?.('.main') || scrollerEl?.closest?.('.main') || null;
        const scrollerRect = scrollerEl?.getBoundingClientRect?.() || null;
        const mainRect = mainEl?.getBoundingClientRect?.() || scrollerRect || null;
        const hasMainRect = Boolean(mainRect && mainRect.width > 0);
        const hasScrollerRect = Boolean(scrollerRect && scrollerRect.height > 0);

        const toolbarEl = mainEl?.querySelector?.('.toolbar') || null;
        const toolbarRect = toolbarEl?.getBoundingClientRect?.() || null;
        const hasToolbarRect = Boolean(toolbarRect && toolbarRect.height > 0);

        const minLeft = Math.max(12, Math.round((hasMainRect ? mainRect.left : 4) + 8));
        const maxRight = Math.min(viewportWidth - 12, Math.round((hasMainRect ? mainRect.right : viewportWidth) - 12));
        const minTop = Math.max(
            12,
            Math.round(
                hasToolbarRect
                    ? Math.max(toolbarRect.bottom, hasScrollerRect ? scrollerRect.top : 0) + 4
                    : (hasScrollerRect ? scrollerRect.top : 8) + 4,
            ),
        );

        const baseMaxBottom = Math.min(
            viewportHeight - 12,
            Math.round((hasScrollerRect ? scrollerRect.bottom : viewportHeight) - 12),
        );
        const floatbarEl = typeof document !== 'undefined' ? document.querySelector('.floatbar') : null;
        const floatbarRect = floatbarEl?.getBoundingClientRect?.() || null;
        const hasFloatbar = Boolean(floatbarRect && floatbarRect.height > 0 && floatbarRect.top > minTop + 120);
        const maxBottom = hasFloatbar
            ? Math.min(baseMaxBottom, Math.round(floatbarRect.top - 8))
            : baseMaxBottom;

        const outOfView = hasLayoutRect && (
            rect.bottom < minTop - 8
            || rect.top > maxBottom + 8
            || (hasMainRect && (rect.right < mainRect.left - 8 || rect.left > mainRect.right + 8))
        );

        const config = SINGLE_LINE_EDITOR_CONFIG[field] || SINGLE_LINE_EDITOR_CONFIG.default;
        const availableWidth = Math.max(120, maxRight - minLeft);
        const lockedWidth = multiline
            ? Math.max(
                Math.min(320, availableWidth),
                Math.min(Math.round(viewportWidth * 0.42), 520),
            )
            : (lockedWidthRef.current ?? getSingleLineEditorWidth(field, '', placeholder));
        const width = Math.min(lockedWidth, availableWidth);

        const rawLeft = !multiline && config.align === 'right'
            ? rect.right - width
            : rect.left;
        const maxLeft = Math.max(minLeft, maxRight - width);
        const left = Math.max(minLeft, Math.min(Math.round(rawLeft), maxLeft));

        const measuredHeight = panelRef.current?.offsetHeight || 0;
        const actualEditorHeight = measuredHeight > 0 ? measuredHeight : (multiline ? 176 : 56);
        const maxTop = Math.max(minTop, maxBottom - actualEditorHeight);
        const top = Math.max(minTop, Math.min(Math.round(rect.top - 4), maxTop));

        const spaceBelow = Math.max(0, maxBottom - (top + actualEditorHeight) - 4);
        const spaceAbove = Math.max(0, top - minTop - 4);
        const openUpward = spaceBelow < 130 && spaceAbove > spaceBelow;
        const availableSuggestionSpace = openUpward ? spaceAbove : spaceBelow;
        const suggestionsMaxHeight = Math.min(180, Math.max(0, Math.floor(availableSuggestionSpace)));

        return {
            top,
            left,
            width,
            openUpward,
            suggestionsMaxHeight,
            outOfView,
        };
    }, [field, multiline, placeholder]);

    const computePosRef = useRef(computePosition);
    computePosRef.current = computePosition;

    const [pos, setPos] = useState(() => computePosition());

    const applyPosition = useCallback(() => {
        const next = computePosRef.current();
        setPos((prev) => (
            prev.top === next.top
            && prev.left === next.left
            && prev.width === next.width
            && prev.openUpward === next.openUpward
            && prev.suggestionsMaxHeight === next.suggestionsMaxHeight
            && prev.outOfView === next.outOfView
                ? prev
                : next
        ));
    }, []);

    const revealFrameRef = useRef(null);

    useEffect(() => () => {
        if (
            revealFrameRef.current !== null
            && typeof window !== 'undefined'
            && typeof window.cancelAnimationFrame === 'function'
        ) {
            window.cancelAnimationFrame(revealFrameRef.current);
            revealFrameRef.current = null;
        }
    }, []);

    const revealAnchorIntoView = useCallback(() => {
        anchorRef.current?.scrollIntoView?.({ block: 'nearest' });
        if (typeof window !== 'undefined' && typeof window.requestAnimationFrame === 'function') {
            if (revealFrameRef.current !== null && typeof window.cancelAnimationFrame === 'function') {
                window.cancelAnimationFrame(revealFrameRef.current);
            }
            revealFrameRef.current = window.requestAnimationFrame(() => {
                revealFrameRef.current = null;
                applyPosition();
            });
            return;
        }
        applyPosition();
    }, [applyPosition]);

    const handleEditorKeyDown = (e) => {
        if (pos.outOfView && e?.key !== 'Escape') {
            revealAnchorIntoView();
        }
        onKeyDown?.(e);
    };

    const handleEditorFocus = () => {
        if (pos.outOfView) {
            revealAnchorIntoView();
        }
    };

    useLayoutEffect(() => {
        applyPosition();
        if (typeof window === 'undefined' || typeof window.requestAnimationFrame !== 'function') {
            return undefined;
        }
        const frameId = window.requestAnimationFrame(() => {
            applyPosition();
        });
        return () => window.cancelAnimationFrame(frameId);
    }, [applyPosition, editValue, showSuggestions, filteredSuggestions?.length, multiline]);

    useEffect(() => {
        if (typeof window === 'undefined') return undefined;
        const updatePos = () => applyPosition();
        window.addEventListener('resize', updatePos);
        window.addEventListener('scroll', updatePos, true);

        let observer = null;
        if (typeof ResizeObserver !== 'undefined' && panelRef.current) {
            observer = new ResizeObserver(updatePos);
            observer.observe(panelRef.current);
        }

        return () => {
            window.removeEventListener('resize', updatePos);
            window.removeEventListener('scroll', updatePos, true);
            observer?.disconnect();
        };
    }, [applyPosition, multiline]);

    const popover = (
        <div
            data-inline-editor-field={field}
            onMouseDown={(e) => {
                const tag = e.target?.tagName;
                if (tag !== 'INPUT' && tag !== 'TEXTAREA') {
                    e.preventDefault();
                }
                e.stopPropagation();
            }}
            style={{
                position: 'fixed',
                zIndex: 60,
                top: `${pos.top}px`,
                left: `${pos.left}px`,
                width: `${pos.width}px`,
                opacity: pos.outOfView ? 0 : 1,
                pointerEvents: pos.outOfView ? 'none' : 'auto',
            }}
        >
            <div className="relative w-full">
                {multiline ? (
                    <div ref={panelRef} className="gm-panel w-full px-2.5 py-2 shadow-xl">
                        <textarea
                            ref={inputRef}
                            value={editValue}
                            onChange={(e) => setEditValue(e.target.value)}
                            onKeyDown={handleEditorKeyDown}
                            onFocus={handleEditorFocus}
                            onBlur={onBlur}
                            onMouseDown={(e) => e.stopPropagation()}
                            rows={4}
                            className="gm-input w-full min-h-[96px] resize-none overflow-y-auto text-sm leading-6"
                            placeholder={placeholder}
                        />
                        <div className="mt-2 flex items-center justify-between gap-3">
                            <button
                                type="button"
                                onMouseDown={(e) => {
                                    e.preventDefault();
                                    e.stopPropagation();
                                    onAppendLine();
                                }}
                                className="gm-btn gm-btn-ghost gm-btn-sm text-xs font-medium"
                            >
                                + 添加一行
                            </button>
                            <span className="text-[11px] gm-text-3">
                                {field === 'groupName' ? '每行一个标签' : '每行一条备注'}，`Ctrl/Cmd + Enter` 保存
                            </span>
                        </div>
                    </div>
                ) : (
                    <div ref={panelRef} className="gm-panel w-full px-2 py-2 shadow-xl">
                        <input
                            ref={inputRef}
                            type="text"
                            value={editValue}
                            onChange={(e) => setEditValue(e.target.value)}
                            onKeyDown={handleEditorKeyDown}
                            onFocus={handleEditorFocus}
                            onBlur={onBlur}
                            onMouseDown={(e) => e.stopPropagation()}
                            className="gm-input block h-9 w-full text-sm leading-5"
                            placeholder={placeholder}
                        />
                    </div>
                )}
                {showSuggestions && filteredSuggestions?.length > 0 && pos.suggestionsMaxHeight > 0 && (
                    <div
                        className="gm-panel absolute left-0 z-20 w-full overflow-y-auto p-1"
                        style={pos.openUpward
                            ? { bottom: '100%', marginBottom: '4px', maxHeight: `${pos.suggestionsMaxHeight}px` }
                            : { top: '100%', marginTop: '4px', maxHeight: `${pos.suggestionsMaxHeight}px` }}
                    >
                        {filteredSuggestions.map((item) => (
                            <button
                                key={item}
                                type="button"
                                onMouseDown={(e) => {
                                    e.preventDefault();
                                    e.stopPropagation();
                                    onSelectSuggestion?.(item);
                                }}
                                className="gm-cell text-xs truncate"
                                title={item}
                            >
                                {item}
                            </button>
                        ))}
                    </div>
                )}
            </div>
        </div>
    );

    return (
        <>
            <div ref={anchorRef} className="min-h-[34px] w-full" />
            {renderInBody(popover)}
        </>
    );
};

/**
 * 账号表格组件 - MosMos 暗黑高密表格
 */
const AccountTable = ({
    paginatedData,
    pagination,
    loading,
    sortConfig,
    onSortChange,
    // 选择相关
    selectedIds,
    onToggleSelectAll,
    onToggleCheckbox,
    onRowMouseDown,
    onRowMouseEnter,
    // 编辑相关
    editingCell,
    editValue,
    setEditValue,
    inputRef,
    showSuggestions,
    filteredSuggestions,
    onCellClick,
    onCellDoubleClick,
    onEditableInputBlur,
    onKeyDown,
    onSelectSuggestion,
    // 操作相关
    toggleStatus,
    onEdit,
    onDelete,
    copyToClipboard,
    copyAllInfo,
    copyPhoneWithSmsUrl,
    openHistoryDrawer,
    twoFACodes,
    // 手机验证码（短信）
    smsCodes,
    onSmsRefresh,
    onSmsCopy,
    // 账号独立浏览器
    browserStatuses,
    browserStatusLoading = false,
    canFocusAutomation,
    openingBrowserIds,
    resettingBrowserIds,
    isBatchProcessing = false,
    onOpenBrowser,
    onResetBrowser,
    // 自定义分类配色与名称列表
    categoryColorMap = {},
    knownCategoryNames = [],
    // 账号权益 / 反重力 / Colab 自动探测
    accountProbes = {},
    probingIds,
    automationItemsById = {},
    automatingAccountIds = null,
    onOpenAutomationCenter,
    onProbeAccount,
    onOpenProbeDialog,
    onOpenProbeActionUrl,
}) => {
    const selectAllCheckboxRef = useRef(null);
    const [flashedCellKey, setFlashedCellKey] = useState(null);
    const flashTimerRef = useRef(null);

    const triggerCopyFlash = useCallback((cellKey) => {
        if (flashTimerRef.current) clearTimeout(flashTimerRef.current);
        setFlashedCellKey(cellKey);
        flashTimerRef.current = setTimeout(() => {
            setFlashedCellKey(null);
            flashTimerRef.current = null;
        }, 380);
    }, []);

    useEffect(() => () => {
        if (flashTimerRef.current) clearTimeout(flashTimerRef.current);
    }, []);

    const handleCopyCell = useCallback((cellKey, value, label) => {
        if (value) triggerCopyFlash(cellKey);
        onCellClick?.(value, label);
    }, [onCellClick, triggerCopyFlash]);

    const currentPageSelectedCount = paginatedData.reduce(
        (count, account) => count + (selectedIds.has(account.id) ? 1 : 0),
        0
    );
    const allCurrentPageSelected = paginatedData.length > 0 && currentPageSelectedCount === paginatedData.length;
    const partiallySelectedCurrentPage = currentPageSelectedCount > 0 && !allCurrentPageSelected;

    useEffect(() => {
        if (selectAllCheckboxRef.current) {
            selectAllCheckboxRef.current.indeterminate = partiallySelectedCurrentPage;
        }
    }, [partiallySelectedCurrentPage]);

    const primaryColorStyle = { color: 'var(--primary)' };

    const renderSortIcon = (key) => {
        if (!sortConfig || sortConfig.key !== key) {
            return <ArrowUpDown size={12} className="shrink-0 gm-text-3 gm-sort-icon-idle" />;
        }
        if (sortConfig.direction === 'asc') {
            return <ArrowUp size={12} className="shrink-0" style={primaryColorStyle} />;
        }
        return <ArrowDown size={12} className="shrink-0" style={primaryColorStyle} />;
    };

    const renderSortableHeader = (label, key, className, align = 'left') => (
        <th className={className}>
            <button
                type="button"
                onClick={() => onSortChange?.(key)}
                className={`w-full min-w-0 flex items-center gap-0.5 font-semibold transition-colors gm-text-2 hover:text-[color:var(--primary)] ${align === 'center' ? 'justify-center' : 'justify-start'}`}
                title={`按${label}排序`}
            >
                <span className="truncate">{label}</span>
                {renderSortIcon(key)}
            </button>
        </th>
    );

    const wrappedPreviewStyle = {
        display: '-webkit-box',
        WebkitBoxOrient: 'vertical',
        WebkitLineClamp: 2,
        overflow: 'hidden',
        whiteSpace: 'normal',
        wordBreak: 'break-all',
    };

    const focusEditorToEnd = () => {
        queueMicrotask(() => {
            if (!inputRef.current || typeof inputRef.current.setSelectionRange !== 'function') return;
            const length = String(inputRef.current.value || '').length;
            inputRef.current.focus();
            inputRef.current.setSelectionRange(length, length);
        });
    };

    const appendLineForEditing = () => {
        setEditValue((previous) => {
            const current = String(previous || '');
            if (!current.trim()) return current;
            return current.endsWith('\n') ? current : `${current}\n`;
        });
        focusEditorToEnd();
    };

    const renderEditingInput = (field, placeholder = '') => (
        <InlineCellEditorPortal
            field={field}
            multiline={isMultilineField(field)}
            placeholder={placeholder}
            editValue={editValue}
            setEditValue={setEditValue}
            inputRef={inputRef}
            onKeyDown={onKeyDown}
            onBlur={onEditableInputBlur}
            onAppendLine={appendLineForEditing}
            showSuggestions={showSuggestions}
            filteredSuggestions={filteredSuggestions}
            onSelectSuggestion={onSelectSuggestion}
        />
    );

    const renderEditableCell = (acc, field, value, label, maxWidth = '200px', placeholder = '') => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === field;
        const allowWrappedPreview = field === 'recovery';
        const cellKey = `${acc.id}-${field}`;

        if (isEditing) {
            return renderEditingInput(field, placeholder);
        }

        return (
            <span
                onClick={() => handleCopyCell(cellKey, value, label)}
                onDoubleClick={(e) => onCellDoubleClick(e, acc.id, field, value)}
                onMouseDown={(e) => e.stopPropagation()}
                className={`gm-cell block w-full text-xs ${flashedCellKey === cellKey ? 'gm-copy-flash' : ''} ${allowWrappedPreview
                    ? 'min-h-[34px] py-1 leading-4 whitespace-normal break-all'
                    : 'truncate leading-5 min-h-[20px]'}`}
                style={allowWrappedPreview ? { maxWidth, ...wrappedPreviewStyle } : { maxWidth }}
                title={`单击复制，双击编辑：${value || '无'}`}
            >
                {value || <span className="gm-text-3 italic">无</span>}
            </span>
        );
    };

    const renderGroupNameCell = (acc) => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === 'groupName';
        const tags = splitMultiValueLines('groupName', acc.groupName, knownCategoryNames);

        return isEditing ? (
            renderEditingInput('groupName', '每行一个标签，支持逗号或换行粘贴')
        ) : (
            <div className="flex flex-wrap gap-1 items-start">
                {tags.length > 0 ? (
                    tags.map((tag, i) => {
                        const cellKey = `${acc.id}-tag-${i}`;
                        const catColor = categoryColorMap?.[tag];
                        const colorMeta = catColor ? getCategoryColorMeta(catColor) : null;
                        return (
                            <button
                                key={`${acc.id}-tag-${i}-${tag}`}
                                type="button"
                                onClick={() => handleCopyCell(cellKey, tag, '标签')}
                                onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'groupName', acc.groupName)}
                                onMouseDown={(e) => e.stopPropagation()}
                                className={`gm-tag-pill truncate max-w-full inline-flex items-center gap-1.5 ${flashedCellKey === cellKey ? 'gm-copy-flash' : ''}`}
                                style={colorMeta ? {
                                    borderColor: colorMeta.border,
                                    background: colorMeta.bg,
                                } : undefined}
                                title={`单击复制该分类/标签，双击编辑：${tag}`}
                            >
                                {colorMeta && (
                                    <span
                                        className="w-1.5 h-1.5 rounded-[1px] shrink-0"
                                        style={{ background: colorMeta.dot }}
                                        aria-hidden="true"
                                    />
                                )}
                                <span className="truncate">{tag}</span>
                            </button>
                        );
                    })
                ) : (
                    <button
                        type="button"
                        onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'groupName', '')}
                        onMouseDown={(e) => e.stopPropagation()}
                        className="gm-cell h-7 italic gm-text-3 text-xs"
                        title="双击添加标签"
                    >
                        无
                    </button>
                )}
            </div>
        );
    };

    const renderRemarkCell = (acc) => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === 'remark';
        const lines = splitMultiValueLines('remark', acc.remark);

        if (isEditing) {
            return renderEditingInput('remark', '每行一条备注，便于逐条查看和编辑');
        }

        if (lines.length === 0) {
            return (
                <button
                    type="button"
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'remark', '')}
                    onMouseDown={(e) => e.stopPropagation()}
                    className="gm-cell h-7 italic gm-text-3 text-xs"
                    title="双击添加备注"
                >
                    无
                </button>
            );
        }

        return (
            <div className="flex flex-col gap-1">
                {lines.map((line, index) => {
                    const cellKey = `${acc.id}-remark-${index}`;
                    return (
                        <button
                            key={`${acc.id}-remark-${index}`}
                            type="button"
                            onClick={() => handleCopyCell(cellKey, line, '备注')}
                            onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'remark', acc.remark)}
                            onMouseDown={(e) => e.stopPropagation()}
                            className={`gm-cell text-xs leading-4 break-words ${flashedCellKey === cellKey ? 'gm-copy-flash' : ''}`}
                            title={`单击复制该条备注，双击编辑全部备注：${line}`}
                        >
                            {line}
                        </button>
                    );
                })}
            </div>
        );
    };

    const renderPhoneCell = (acc) => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === 'phone';
        if (isEditing) {
            return renderEditingInput('phone', '支持格式：+86 138 1234 5678 / 13812345678 / 0086...');
        }

        if (!acc.phone) {
            return (
                <button
                    type="button"
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'phone', '')}
                    onMouseDown={(e) => e.stopPropagation()}
                    className="gm-cell h-7 italic gm-text-3 text-xs"
                    title="双击编辑手机号"
                >
                    无
                </button>
            );
        }

        const { countryCode, localNumber, normalized } = splitPhoneParts(acc.phone);
        const numberOnly = localNumber || normalized.replace(/^\+/, '');
        const ccKey = `${acc.id}-phone-cc`;
        const numKey = `${acc.id}-phone-num`;

        return (
            <div className="flex flex-col gap-0.5">
                <button
                    type="button"
                    onClick={() => handleCopyCell(ccKey, normalized || acc.phone, '国别+手机号')}
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'phone', acc.phone)}
                    onMouseDown={(e) => e.stopPropagation()}
                    className={`gm-cell h-6 text-[11px] select-none truncate flex items-center gm-text-2 ${flashedCellKey === ccKey ? 'gm-copy-flash' : ''}`}
                    title="单击复制国别+手机号，双击编辑"
                >
                    {formatCountryDisplay(countryCode || '+86')}
                </button>
                <button
                    type="button"
                    onClick={() => handleCopyCell(numKey, numberOnly, '手机号')}
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'phone', acc.phone)}
                    onMouseDown={(e) => e.stopPropagation()}
                    className={`gm-cell min-h-[34px] py-1 text-xs font-mono font-medium select-none whitespace-normal break-all ${flashedCellKey === numKey ? 'gm-copy-flash' : ''}`}
                    style={wrappedPreviewStyle}
                    title="单击仅复制手机号，双击编辑"
                >
                    {numberOnly}
                </button>
            </div>
        );
    };

    const renderSmsCell = (acc) => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === 'smsUrl';
        if (isEditing) {
            return renderEditingInput('smsUrl', '粘贴 https://sms6688.com/... 或 手机号|接码地址');
        }

        const smsUrl = String(acc.smsUrl || '').trim();

        return (
            <SmsCodeCell
                account={acc}
                entry={smsCodes?.[acc.id]}
                host={describeSmsUrl(smsUrl)}
                hasUrl={Boolean(smsUrl)}
                onCopy={onSmsCopy}
                onEdit={(event, account) => onCellDoubleClick?.(event, account.id, 'smsUrl', smsUrl)}
                onRefresh={onSmsRefresh}
            />
        );
    };

    const renderTwoFACell = (acc) => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === 'secret';
        if (isEditing) {
            return renderEditingInput('secret', '输入 2FA 密钥');
        }

        if (!acc.secret) {
            return (
                <button
                    type="button"
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'secret', '')}
                    onMouseDown={(e) => e.stopPropagation()}
                    className="gm-cell h-7 italic gm-text-3 text-xs"
                    title="双击编辑2FA密钥"
                >
                    无
                </button>
            );
        }

        const codeInfo = twoFACodes[acc.id];
        const secretKey = `${acc.id}-secret`;
        const codeKey = `${acc.id}-totp`;

        return (
            <div className="flex flex-col gap-0.5 min-w-0">
                <button
                    type="button"
                    onClick={() => handleCopyCell(secretKey, acc.secret, '2FA密钥')}
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, 'secret', acc.secret)}
                    onMouseDown={(e) => e.stopPropagation()}
                    className={`gm-cell py-0.5 text-[10.5px] font-mono gm-text-3 select-none whitespace-normal break-all ${flashedCellKey === secretKey ? 'gm-copy-flash' : ''}`}
                    style={{ ...wrappedPreviewStyle, WebkitLineClamp: 1 }}
                    title={`单击复制2FA密钥，双击编辑：${acc.secret}`}
                >
                    {acc.secret}
                </button>
                {codeInfo ? (
                    <TwoFACodeButton
                        secret={acc.secret}
                        info={codeInfo}
                        flashed={flashedCellKey === codeKey}
                        onCopy={(code) => handleCopyCell(codeKey, code, '2FA验证码')}
                        onEdit={(e) => onCellDoubleClick(e, acc.id, 'secret', acc.secret)}
                    />
                ) : (
                    <span className="gm-text-3 text-[11px] px-1.5 py-1">
                        生成中…
                    </span>
                )}
            </div>
        );
    };

    const renderAccountLine = (acc, field, value, label, maxWidth, placeholder = '', variant = 'email') => {
        const isEditing = editingCell?.accountId === acc.id && editingCell?.field === field;
        const allowWrappedPreview = field === 'email' || field === 'password';
        if (isEditing) {
            return renderEditingInput(field, placeholder);
        }

        const textValue = String(value || '').trim();
        if (!textValue) {
            return (
                <button
                    type="button"
                    onDoubleClick={(e) => onCellDoubleClick(e, acc.id, field, '')}
                    onMouseDown={(e) => e.stopPropagation()}
                    className="gm-cell h-7 italic gm-text-3 text-xs"
                    title={`双击编辑${label}`}
                >
                    无
                </button>
            );
        }

        const variantClass = variant === 'password'
            ? 'text-xs font-mono gm-text-2'
            : 'text-[13px] font-medium gm-text-1';
        const cellKey = `${acc.id}-${field}`;

        return (
            <button
                type="button"
                onClick={() => handleCopyCell(cellKey, textValue, label)}
                onDoubleClick={(e) => onCellDoubleClick(e, acc.id, field, textValue)}
                onMouseDown={(e) => e.stopPropagation()}
                className={`gm-cell select-none ${flashedCellKey === cellKey ? 'gm-copy-flash' : ''} ${allowWrappedPreview
                    ? `min-h-[34px] py-1 whitespace-normal break-all ${variantClass}`
                    : `h-7 truncate flex items-center ${variantClass}`}`}
                style={allowWrappedPreview ? { maxWidth, ...wrappedPreviewStyle } : { maxWidth }}
                title={`单击复制，双击编辑：${textValue}`}
            >
                {textValue}
            </button>
        );
    };

    const renderCreatedAtCell = (createdAt) => {
        const { date, time } = splitDateTime(createdAt);
        return (
            <div className="flex flex-col gap-0.5 leading-tight font-mono">
                <span className="text-[11.5px] whitespace-nowrap gm-text-2">
                    {date}
                </span>
                <span className="text-[10.5px] whitespace-nowrap gm-text-3">
                    {time || '-'}
                </span>
            </div>
        );
    };

    return (
        <div className="gm-table-wrap">
            <div className="overflow-x-auto">
                <table className="gm-table w-full text-left table-fixed">
                    <thead>
                        <tr>
                            <th className="gm-col-check px-1 py-2.5 !text-center">
                                <input
                                    ref={selectAllCheckboxRef}
                                    type="checkbox"
                                    checked={allCurrentPageSelected}
                                    disabled={Boolean(isBatchProcessing)}
                                    onChange={() => onToggleSelectAll(paginatedData)}
                                    className="gm-checkbox"
                                />
                            </th>
                            {renderSortableHeader('序号', 'id', 'gm-col-id px-1 py-2.5 !text-center', 'center')}
                            {renderSortableHeader('账号', 'email', 'gm-col-account px-2.5 py-2.5')}
                            {renderSortableHeader('恢复', 'recovery', 'gm-col-recovery px-2 py-2.5')}
                            {renderSortableHeader('2FA', 'secret', 'gm-col-2fa px-2 py-2.5')}
                            {renderSortableHeader('手机', 'phone', 'gm-col-phone px-2 py-2.5')}
                            <th className="gm-col-sms px-2 py-2.5" title="短信验证码：双击配置接码地址"><span className="block truncate">手机验证码</span></th>
                            {renderSortableHeader('标签', 'groupName', 'gm-col-tags px-1.5 py-2.5')}
                            {/* 备注不设宽度：占用其余全部空间（各比例档位与 min-width 保证始终充足，绝不压瘪重叠） */}
                            {renderSortableHeader('备注', 'remark', 'gm-col-remark px-2 py-2.5')}
                            {renderSortableHeader('状态', 'status', 'gm-col-status px-1.5 py-2.5 !text-center', 'center')}
                            {renderSortableHeader('反重力 / Colab', 'probe', 'gm-col-probe px-1.5 py-2.5 !text-center', 'center')}
                            {renderSortableHeader('年份', 'regYear', 'gm-col-year px-1 py-2.5 !text-center', 'center')}
                            {renderSortableHeader('国家', 'country', 'gm-col-country px-1.5 py-2.5 !text-center', 'center')}
                            <th className="gm-col-actions px-1.5 py-2.5 !text-center">操作</th>
                            {renderSortableHeader('导入', 'createdAt', 'gm-col-created px-2 py-2.5')}
                        </tr>
                    </thead>
                    <tbody>
                        {!loading && paginatedData.length > 0 ? paginatedData.map((acc, index) => {
                            const statusMeta = getAccountStatusMeta(acc.status);
                            const probe = accountProbes?.[acc.id] || null;
                            const agyMeta = getAntigravityStatusMeta(probe?.antigravityStatus);
                            const cuText = formatColabUnits(probe?.colabComputeUnits);
                            const colabTierText = formatColabTierLabel(probe?.colabTier);
                            const preflightLabel = formatPreflightStatusLabel(probe?.antigravityPreflightStatus);
                            const familyRoleKey = String(probe?.familyRole || '').trim().toLowerCase();
                            const familyBadgeText = familyRoleKey === 'manager'
                                ? '家主'
                                : familyRoleKey === 'parent'
                                    ? '家长'
                                    : familyRoleKey === 'member'
                                        ? '成员'
                                        : '';
                            const isRowAutomating = Boolean(automatingAccountIds?.has(acc.id));
                            const autoItem = isRowAutomating ? automationItemsById?.[acc.id] : null;
                            const isAutoActive = Boolean(autoItem && autoItem.status !== 'pending');
                            const autoMeta = isAutoActive ? getAutomationItemStatusMeta(autoItem.status) : null;
                            const statusMismatch = hasPendingStatusMismatch(acc, probe);
                            const isRowProbing = Boolean(probingIds?.has(acc.id));
                            const membershipTooltip = getMembershipDetails(probe)
                                .map(([label, value]) => `${label}：${value}`)
                                .join('｜');
                            const entitlementTooltip = hasOAuthEntitlement(probe)
                                ? `上次确认的会员等级：${getAccountStatusMeta(probe.detectedStatus).label} · ${formatProbeSourceLabel(probe.entitlementSource)}`
                                : '会员等级：反重力 OAuth 未确认';
                            const probeTooltipParts = [
                                entitlementTooltip,
                                ...(probe?.antigravityCheckedAt ? [`反重力上次检测：${formatDbTimestamp(probe.antigravityCheckedAt)}`] : []),
                                probe?.antigravityMessage
                                    ? `${agyMeta.label}：${probe.antigravityMessage}`
                                    : `${agyMeta.description}${probe?.detectedTierId ? `（档位：${probe.detectedTierId}）` : ''}`,
                            ];
                            if (probe?.antigravityReasonCode) probeTooltipParts.push(`原因码：${probe.antigravityReasonCode}`);
                            if (preflightLabel) probeTooltipParts.push(`1-Token 预检：${preflightLabel}`);
                            if (membershipTooltip) probeTooltipParts.push(`Google One 订阅 · ${membershipTooltip}`);
                            if (probe?.familyRole) {
                                const roleLabel = formatFamilyRoleLabel(probe.familyRole);
                                const memberCount = typeof probe.familyMemberCount === 'number'
                                    ? `（${probe.familyMemberCount} 人）`
                                    : '';
                                probeTooltipParts.push(`家庭组：${roleLabel}${memberCount}`);
                            }
                            const probeTooltip = probeTooltipParts.join('｜');
                            const isRowOpening = Boolean(openingBrowserIds?.has(acc.id));
                            const isRowResetting = Boolean(resettingBrowserIds?.has(acc.id));
                            const isRowActionLocked = Boolean(
                                isBatchProcessing || isRowOpening || isRowResetting || isRowAutomating,
                            );
                            return (
                            <tr
                                key={acc.id}
                                className={`group ${selectedIds.has(acc.id) ? 'is-selected' : ''}`}
                                onMouseDown={(e) => onRowMouseDown(e, acc.id)}
                                onMouseEnter={() => onRowMouseEnter(acc.id)}
                            >
                                {/* 复选框 */}
                                <td className="gm-col-check px-1 py-2.5 text-center">
                                    <input
                                        type="checkbox"
                                        checked={selectedIds.has(acc.id)}
                                        disabled={Boolean(isBatchProcessing)}
                                        onChange={(e) => {
                                            e.stopPropagation();
                                            onToggleCheckbox(acc.id);
                                        }}
                                        onMouseDown={(e) => e.stopPropagation()}
                                        className="gm-checkbox check"
                                    />
                                </td>
                                {/* 序号 */}
                                <td className="gm-col-id px-1.5 py-2.5 text-center">
                                    <span className="font-mono text-[11px] gm-text-3 tabular-nums">
                                        {(pagination.currentPage - 1) * pagination.pageSize + index + 1}
                                    </span>
                                </td>
                                {/* 账号 */}
                                <td className="gm-col-account px-2.5 py-2.5 align-top">
                                    <div className="flex flex-col gap-0.5">
                                        <div className="flex items-center gap-1.5">
                                            <span
                                                className={`gm-row-signal signal ${browserStatuses?.[acc.email] === 'running' ? 'is-running running' : statusMeta.signalClass}`}
                                                style={{ marginTop: 0 }}
                                                aria-hidden="true"
                                            />
                                            <div className="flex-1 min-w-0">
                                                {renderAccountLine(acc, 'email', acc.email, '邮箱', '100%', 'example@gmail.com', 'email')}
                                            </div>
                                            <button
                                                onClick={() => openHistoryDrawer(acc)}
                                                onMouseDown={(e) => e.stopPropagation()}
                                                className="gm-icon-btn gm-row-action-btn gm-history-trigger flex-shrink-0"
                                                style={{ width: 22, height: 22 }}
                                                title="查看修改历史"
                                            >
                                                <FluentIcon name="clock" size={13} />
                                            </button>
                                        </div>
                                        <div className="pl-3">
                                            {renderAccountLine(acc, 'password', acc.password, '密码', '100%', 'password123', 'password')}
                                        </div>
                                    </div>
                                </td>
                                {/* 恢复邮箱 */}
                                <td className="gm-col-recovery px-2 py-2 align-top">
                                    {renderEditableCell(acc, 'recovery', acc.recovery, '恢复邮箱', '100%', 'recovery@example.com')}
                                </td>
                                {/* 2FA密钥 */}
                                <td className="gm-col-2fa px-2 py-2 align-top">
                                    {renderTwoFACell(acc)}
                                </td>
                                {/* 手机号 */}
                                <td className="gm-col-phone px-2 py-2 align-top">
                                    {renderPhoneCell(acc)}
                                </td>
                                {/* 手机验证码（短信） */}
                                <td className="gm-col-sms px-2 py-2 align-top">
                                    {renderSmsCell(acc)}
                                </td>
                                {/* 标签 */}
                                <td className="gm-col-tags px-1.5 py-2 align-top">
                                    {renderGroupNameCell(acc)}
                                </td>
                                {/* 备注 */}
                                <td className="gm-col-remark px-2 py-2 align-top">
                                    {renderRemarkCell(acc)}
                                </td>
                                {/* 状态（普通 / Pro / Ultra Lite / Ultra） */}
                                <td className="gm-col-status px-1.5 py-2 text-center">
                                    <button
                                        type="button"
                                        disabled={isRowActionLocked}
                                        onClick={() => toggleStatus(acc.id)}
                                        onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                        title={isRowAutomating
                                            ? '账号有任务，暂不可切换状态'
                                            : `${entitlementTooltip}\n${membershipTooltip ? `Google One 订阅 · ${membershipTooltip}\n` : ''}点击切换状态（普通 → Pro → Ultra Lite → Ultra）`}
                                        className={`gm-badge pro-toggle whitespace-nowrap ${statusMeta.badgeClass}`}
                                    >
                                        {statusMeta.label}
                                    </button>
                                </td>
                                {/* 检测状态（反重力健康 + Colab 剩余计算单元） */}
                                <td className="gm-col-probe px-1.5 py-2 text-center">
                                    <div className="gm-probe-cell">
                                        {isAutoActive && autoMeta ? (
                                            <button
                                                type="button"
                                                onClick={() => onOpenAutomationCenter?.()}
                                                onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                                className={`gm-probe-pill ${autoMeta.tone === 'human' ? 'is-verify' : 'is-auto-running'}`}
                                                title={autoItem?.message || `自动化任务：${autoMeta.label}（点击查看任务中心）`}
                                            >
                                                {autoMeta.spinning ? (
                                                    <Loader2 size={11} className="animate-spin" />
                                                ) : autoMeta.tone === 'human' ? (
                                                    <span className="gm-auto-pulse-dot is-xs" aria-hidden="true" />
                                                ) : null}
                                                <span className="truncate">{autoMeta.label}</span>
                                            </button>
                                        ) : (
                                            <button
                                                type="button"
                                                onClick={() => {
                                                    if (probe?.antigravityStatus === 'verify_required' && probe?.antigravityActionUrl && onOpenProbeActionUrl) {
                                                        onOpenProbeActionUrl(acc, probe.antigravityActionUrl);
                                                    } else {
                                                        onOpenProbeDialog?.(acc);
                                                    }
                                                }}
                                                onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                                className={agyMeta.badgeClass}
                                                title={probeTooltip}
                                            >
                                                {isRowProbing ? (
                                                    <Loader2 size={11} className="animate-spin" />
                                                ) : null}
                                                <span>{isRowProbing ? '检测中' : agyMeta.label}</span>
                                                {statusMismatch && (
                                                    <span
                                                        className="gm-probe-mismatch-dot"
                                                        title={`识别到新档位「${getAccountStatusMeta(probe.detectedStatus).label}」（${probe.manualStatusLocked ? '已锁定手动状态，' : ''}点击查看并应用）`}
                                                    />
                                                )}
                                            </button>
                                        )}
                                        <div className="inline-flex items-center justify-center gap-1 max-w-full">
                                            <button
                                                type="button"
                                                onClick={() => onOpenProbeDialog?.(acc)}
                                                onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                                className={`gm-probe-cu font-mono tabular-nums ${
                                                    cuText ? '' : (probe?.colabError ? 'is-error' : 'is-empty')
                                                }`}
                                                title={
                                                    probe?.colabError
                                                        ? `Colab 探测异常：${probe.colabError.replace(/^[A-Z0-9_]+:/, '')}`
                                                        : cuText
                                                            ? `Colab 剩余 ${cuText}${colabTierText ? `（${colabTierText}）` : ''}${probe?.colabConsumptionRate ? ` · 速率 ${probe.colabConsumptionRate}/h` : ''}`
                                                            : '点击配置或检测 Colab 剩余计算单元'
                                                }
                                            >
                                                <span className="truncate max-w-full">Colab {cuText || (probe?.colabError ? '异常' : '-')}</span>
                                            </button>
                                            {familyBadgeText && (
                                                <span
                                                    className={`gm-family-micro-badge is-${familyRoleKey}`}
                                                    title={`家庭组角色：${formatFamilyRoleLabel(probe?.familyRole)}${typeof probe?.familyMemberCount === 'number' ? `（${probe.familyMemberCount} 人）` : ''}${membershipTooltip ? `\n${membershipTooltip}` : ''}`}
                                                >
                                                    {familyBadgeText}
                                                </span>
                                            )}
                                        </div>
                                    </div>
                                </td>
                                {/* 年份 */}
                                <td className="gm-col-year px-1.5 py-2 text-center align-top">
                                    {renderEditableCell(acc, 'regYear', acc.regYear, '注册年份', '100%')}
                                </td>
                                {/* 国家 */}
                                <td className="gm-col-country px-1.5 py-2 text-center align-top">
                                    {renderEditableCell(acc, 'country', acc.country, '国家', '100%')}
                                </td>
                                {/* 操作 */}
                                <td className="gm-col-actions px-1.5 py-2.5">
                                    <div className="gm-action-cluster">
                                        {onOpenBrowser && (
                                            <BrowserButton
                                                account={acc}
                                                status={browserStatuses?.[acc.email] ?? (browserStatusLoading ? 'loading' : 'unknown')}
                                                loginStatus={probe?.browserLoginStatus}
                                                opening={isRowOpening}
                                                resetting={isRowResetting}
                                                disabled={Boolean(isBatchProcessing)}
                                                automating={isRowAutomating}
                                                canFocus={isRowAutomating && canFocusAutomation?.(acc)}
                                                onOpen={onOpenBrowser}
                                            />
                                        )}
                                        {onResetBrowser && (
                                            <ResetBrowserButton
                                                account={acc}
                                                status={browserStatuses?.[acc.email] ?? (browserStatusLoading ? 'loading' : 'unknown')}
                                                resetting={isRowResetting}
                                                busy={Boolean(isBatchProcessing || isRowOpening)}
                                                automating={isRowAutomating}
                                                onReset={onResetBrowser}
                                            />
                                        )}
                                        {onProbeAccount && (
                                            <button
                                                type="button"
                                                onClick={() => { if (!isRowActionLocked && !isRowProbing) onProbeAccount(acc); }}
                                                onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                                disabled={isRowActionLocked || isRowProbing}
                                                className="gm-icon-btn gm-row-action-btn"
                                                title={
                                                    isRowAutomating
                                                        ? '账号有任务，请在任务中心查看进度'
                                                        : isRowProbing
                                                            ? '正在检测权益 / 反重力 / Colab…'
                                                            : '自动检测账号权益、反重力与 Colab 计算单元'
                                                }
                                                aria-label="自动检测账号"
                                            >
                                                {isRowProbing
                                                    ? <Loader2 size={13} className="animate-spin" />
                                                    : <ShieldCheck size={14} />}
                                            </button>
                                        )}
                                        <button
                                            type="button"
                                            onClick={() => { if (!isRowActionLocked) onEdit(acc); }}
                                            onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                            disabled={isRowActionLocked}
                                            className="gm-icon-btn gm-row-action-btn"
                                            title={isRowAutomating ? '账号有任务，暂不可编辑' : (isRowActionLocked ? '浏览器或批量操作进行中，请稍候…' : '编辑')}
                                        >
                                            <FluentIcon name="edit" size={14} />
                                        </button>
                                        <button
                                            type="button"
                                            onClick={() => { if (!isRowActionLocked) onDelete(acc.id); }}
                                            onMouseDown={(e) => { e.preventDefault(); e.stopPropagation(); }}
                                            disabled={isRowActionLocked}
                                            className="gm-icon-btn gm-row-action-btn"
                                            title={isRowAutomating ? '账号有任务，暂不可删除' : (isRowActionLocked ? '浏览器或批量操作进行中，请稍候…' : '删除')}
                                        >
                                            <FluentIcon name="trash" size={14} />
                                        </button>
                                        <button
                                            onClick={() => copyAllInfo(acc)}
                                            onMouseDown={(e) => e.stopPropagation()}
                                            className="gm-icon-btn gm-row-action-btn"
                                            title="复制全部信息"
                                        >
                                            <FluentIcon name="copy" size={14} />
                                        </button>
                                        <button
                                            onClick={() => copyPhoneWithSmsUrl(acc)}
                                            onMouseDown={(e) => e.stopPropagation()}
                                            className="gm-icon-btn gm-row-action-btn"
                                            title="复制号码与接码地址"
                                            disabled={!acc.smsUrl}
                                        >
                                            <FluentIcon name="link" size={14} />
                                        </button>
                                    </div>
                                </td>
                                {/* 导入时间 */}
                                <td className="gm-col-created px-2 py-2 align-top">
                                    {renderCreatedAtCell(acc.createdAt)}
                                </td>
                            </tr>
                            );
                        }) : null}
                    </tbody>
                </table>
            </div>
            {loading ? (
                <div className="w-full py-2">
                    <div className="gm-empty flex flex-col items-center gap-2">
                        <Loader2 size={20} className="animate-spin gm-text-3" />
                        <span className="text-xs gm-text-3">加载中...</span>
                    </div>
                </div>
            ) : paginatedData.length === 0 ? (
                <div className="w-full py-2">
                    <EmptyState
                        icon="people"
                        title="未找到相关账号"
                        description="尝试更换关键词或导入新账号"
                    />
                </div>
            ) : null}
        </div>
    );
};

export default AccountTable;
