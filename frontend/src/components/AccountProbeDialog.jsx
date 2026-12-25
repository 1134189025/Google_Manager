import { useCallback, useEffect, useRef, useState } from 'react';
import {
    AlertTriangle,
    Bot,
    Check,
    CheckCircle2,
    ChevronDown,
    ChevronUp,
    Cookie,
    Copy,
    Cpu,
    ExternalLink,
    KeyRound,
    Loader2,
    Lock,
    MessageSquare,
    RefreshCw,
    Scale,
    Settings,
    ShieldAlert,
    ShieldCheck,
    Sparkles,
    Trash2,
    Unlink,
    Unlock,
    Upload,
    X,
} from 'lucide-react';
import api from '../services/api';
import { confirmDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';
import { getAccountStatusMeta } from '../utils/accountStatus';
import { formatDbTimestamp } from '../utils/timeUtils';
import { computeLocalTotp } from '../utils/totpUtils';
import { CountdownBar } from './glass';
import {
    extractPrimaryRecoveryEmail,
    formatBrowserLoginStatusLabel,
    formatColabTierLabel,
    formatColabUnits,
    formatCookieSourceLabel,
    formatFamilyRoleLabel,
    formatFlowCredits,
    getMembershipDetails,
    hasOAuthEntitlement,
    formatPreflightStatusLabel,
    formatProbeSourceLabel,
    getAntigravityStatusMeta,
    getAppealOutcomeMeta,
    getCookieStatusMeta,
    hasPendingStatusMismatch,
} from '../utils/accountProbeUtils';

const MAX_RAW_COOKIES_LENGTH = 2 * 1024 * 1024;

const APPEAL_MODE_OPTIONS = [
    { value: 'both', label: '双通路（官网 RPC + 表单）' },
    { value: 'appeal', label: '仅官网 RPC' },
    { value: 'form', label: '仅解封表单' },
];

const formatAppealModeLabel = (mode) => {
    const found = APPEAL_MODE_OPTIONS.find(opt => opt.value === String(mode || '').trim().toLowerCase());
    return found ? found.label : (mode ? String(mode) : '');
};

const getToneChipClass = (tone) => {
    switch (tone) {
        case 'success':
        case 'normal':
            return 'gm-chip gm-chip-success';
        case 'info':
            return 'gm-chip gm-chip-accent';
        case 'warn':
            return 'gm-chip text-amber-400 border border-amber-500/30 bg-amber-500/10';
        case 'error':
            return 'gm-chip text-red-400 border border-red-500/30 bg-red-500/10';
        default:
            return 'gm-chip';
    }
};

const stripErrorPrefix = (text) => String(text || '').replace(/^[A-Z0-9_]+:/, '').trim();

const isSessionWaiting = (session) => Boolean(
    session && (session.status === 'pending' || session.status === 'exchanging'),
);

const ProbeDialogTotpButton = ({ secret, twoFAInfo, copied, onCopyCode }) => {
    const [localTotp, setLocalTotp] = useState(() => (
        !twoFAInfo?.code && secret ? computeLocalTotp(secret) : null
    ));

    useEffect(() => {
        if (!secret || twoFAInfo?.code) {
            setLocalTotp(null);
            return undefined;
        }
        const refresh = () => setLocalTotp(computeLocalTotp(secret));
        const handleVisibility = () => {
            if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
            refresh();
        };
        refresh();
        const timer = setInterval(refresh, 1000);
        document.addEventListener('visibilitychange', handleVisibility);
        window.addEventListener('focus', refresh);
        return () => {
            clearInterval(timer);
            document.removeEventListener('visibilitychange', handleVisibility);
            window.removeEventListener('focus', refresh);
        };
    }, [secret, Boolean(twoFAInfo?.code)]);

    const activeTwoFA = (twoFAInfo?.code && (!twoFAInfo.secret || twoFAInfo.secret === secret))
        ? twoFAInfo
        : (localTotp?.secret === secret ? localTotp : computeLocalTotp(secret));

    return (
        <button
            type="button"
            onClick={() => {
                if (twoFAInfo?.code && (!twoFAInfo.secret || twoFAInfo.secret === secret)) {
                    onCopyCode(twoFAInfo.code);
                    return;
                }
                const fresh = computeLocalTotp(secret);
                if (fresh) setLocalTotp(fresh);
                const latestCode = fresh?.code || activeTwoFA?.code;
                if (latestCode) onCopyCode(latestCode);
            }}
            disabled={!activeTwoFA?.code}
            className="px-2.5 py-1.5 rounded-lg border border-[color:var(--primary)]/35 bg-[var(--bg-surface)] hover:border-[color:var(--primary)] transition-colors flex flex-col gap-1 min-w-[148px] text-left cursor-pointer disabled:opacity-60"
            title={activeTwoFA?.code ? '点击复制 6 位 2FA 验证码' : '2FA 密钥格式无效或生成中'}
        >
            <span className="flex items-center justify-between gap-2 w-full">
                <span className="text-[10.5px] gm-text-3 font-medium">2FA 验证码</span>
                <span className="text-[10px] font-mono tabular-nums gm-text-3">
                    {copied
                        ? <span className="text-emerald-400">已复制</span>
                        : activeTwoFA ? `${activeTwoFA.expiry}s` : '无效'}
                </span>
            </span>
            <span className="flex items-center justify-between gap-2 w-full">
                <span className="font-mono text-sm font-bold tracking-wider tabular-nums" style={{ color: 'var(--primary)' }}>
                    {activeTwoFA?.code
                        ? `${activeTwoFA.code.slice(0, 3)} ${activeTwoFA.code.slice(3)}`
                        : '------'}
                </span>
                {copied
                    ? <Check size={13} className="text-emerald-400 shrink-0" />
                    : <Copy size={12} className="gm-text-3 shrink-0" />}
            </span>
            {activeTwoFA && <CountdownBar remaining={activeTwoFA.expiry} period={30} />}
        </button>
    );
};

/**
 * 单账号自动检测与授权详情弹窗
 * - 管理该账号的 Google/反重力 OAuth 与 Colab OAuth（支持在独立浏览器一键打开授权页与手动回调兜底）
 * - 展示四档权益映射详情、反重力 7 态健康结果（含一键打开独立浏览器验证/申诉页）与 Colab 剩余计算单元
 */
const AccountProbeDialog = ({
    isOpen,
    account,
    probe,
    probing = false,
    twoFAInfo = null,
    smsEntry = null,
    onSmsRefresh,
    onCopy,
    onProbeAccount,
    onProbeUpdated,
    onRefreshProbe,
    onAccountSynced,
    onOpenSettings,
    automationRunning = false,
    accountAutomating = false,
    onOpenAutomationCenter,
    onRunSingleAutomation,
    onOpenSingleRotateSecurity,
    onNotify,
    onClose,
}) => {
    const [oauthSession, setOauthSession] = useState(null); // { provider, sessionId, authorizeUrl, manualCallback, status, error }
    const [startingOauth, setStartingOauth] = useState(false);
    const [callbackInput, setCallbackInput] = useState('');
    const [completingManual, setCompletingManual] = useState(false);
    const [busyAction, setBusyAction] = useState('');
    const [startingAutomation, setStartingAutomation] = useState(false);
    const [inlineError, setInlineError] = useState('');
    const [copiedKey, setCopiedKey] = useState('');
    const [localSmsEntry, setLocalSmsEntry] = useState(null);
    const [localSmsLoading, setLocalSmsLoading] = useState(false);

    // Google 会话 Cookie 状态与内联导入面板
    const [cookieSummary, setCookieSummary] = useState(null);
    const [cookieVerifyNote, setCookieVerifyNote] = useState(null);
    const [showCookieImport, setShowCookieImport] = useState(false);
    const [cookieImportTab, setCookieImportTab] = useState('paste'); // 'paste' | 'firefox'
    const [rawCookiesInput, setRawCookiesInput] = useState('');
    const [firefoxPathInput, setFirefoxPathInput] = useState('');
    const [verifyAfterImport, setVerifyAfterImport] = useState(true);

    // Antigravity 协议申诉区
    const [appealExpanded, setAppealExpanded] = useState(false);
    const [appealMode, setAppealMode] = useState('both');
    const [appealReceipt, setAppealReceipt] = useState(null);

    const copiedTimerRef = useRef(null);
    const copySeqRef = useRef(0);
    const smsSeqRef = useRef(0);
    const modalBodyRef = useRef(null);
    const closingConfirmingRef = useRef(false);
    const startingOauthRef = useRef(false);
    const dialogEpochRef = useRef(0);

    const onCloseRef = useRef(onClose);
    onCloseRef.current = onClose;
    const onProbeAccountRef = useRef(onProbeAccount);
    onProbeAccountRef.current = onProbeAccount;
    const onNotifyRef = useRef(onNotify);
    onNotifyRef.current = onNotify;
    const oauthSessionRef = useRef(oauthSession);
    oauthSessionRef.current = oauthSession;
    const completingManualRef = useRef(false);
    const handledSessionIdRef = useRef(null);

    const isOauthBusyNow = () => isSessionWaiting(oauthSessionRef.current) || startingOauthRef.current;

    const showInlineError = useCallback((msg) => {
        setInlineError(msg);
        modalBodyRef.current?.scrollTo?.({ top: 0, behavior: 'smooth' });
    }, []);

    useEffect(() => {
        dialogEpochRef.current += 1;
        copySeqRef.current += 1;
        smsSeqRef.current += 1;
        setCopiedKey('');
        setLocalSmsEntry(null);
        setLocalSmsLoading(false);
        setBusyAction('');
        setStartingAutomation(false);
        setStartingOauth(false);
        startingOauthRef.current = false;
        oauthSessionRef.current = null;
        setOauthSession(null);
        setCompletingManual(false);
        completingManualRef.current = false;
        handledSessionIdRef.current = null;
        setCookieSummary(null);
        setCookieVerifyNote(null);
        setShowCookieImport(false);
        setCookieImportTab('paste');
        setRawCookiesInput('');
        setFirefoxPathInput('');
        setVerifyAfterImport(true);
        setAppealExpanded(false);
        setAppealMode('both');
        setAppealReceipt(null);
        if (copiedTimerRef.current) {
            clearTimeout(copiedTimerRef.current);
            copiedTimerRef.current = null;
        }
        if (!isOpen) return undefined;
        setInlineError('');
        setCallbackInput('');
        const onKeyDown = (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                if (isOauthBusyNow()) {
                    onNotifyRef.current?.('OAuth 授权进行中，请先完成授权或点击「取消」', 'info');
                    return;
                }
                onCloseRef.current?.();
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => {
            window.removeEventListener('keydown', onKeyDown);
            dialogEpochRef.current += 1;
            copySeqRef.current += 1;
            smsSeqRef.current += 1;
            setCopiedKey('');
            setLocalSmsEntry(null);
            setLocalSmsLoading(false);
            setBusyAction('');
            setStartingAutomation(false);
            setStartingOauth(false);
            startingOauthRef.current = false;
            const active = oauthSessionRef.current;
            oauthSessionRef.current = null;
            if (copiedTimerRef.current) {
                clearTimeout(copiedTimerRef.current);
                copiedTimerRef.current = null;
            }
            if (active?.sessionId && isSessionWaiting(active)) {
                Promise.resolve(api.cancelAccountOauth?.(active.sessionId)).catch(() => {});
            }
        };
    }, [isOpen, account?.id]);

    // 外部 probe 的 Cookie 字段更新时同步清掉旧的本地覆写，始终与最新 probe 对齐
    useEffect(() => {
        setCookieSummary(null);
    }, [
        probe?.hasCookies,
        probe?.cookieCount,
        probe?.cookieSource,
        probe?.cookieStatus,
        probe?.cookieVerifiedEmail,
        probe?.cookieUpdatedAt,
        probe?.cookieVerifiedAt,
    ]);

    // 反重力处于封禁或需验证状态时，默认展开协议申诉区
    useEffect(() => {
        if (!isOpen) return;
        if (probe?.antigravityStatus === 'banned' || probe?.antigravityStatus === 'verify_required') {
            setAppealExpanded(true);
        }
    }, [isOpen, account?.id, probe?.antigravityStatus]);

    // 外部 smsEntry 有效数据字段更新时清空本地兜底缓存，避免 secondsLeft 每秒递减误清
    useEffect(() => {
        setLocalSmsEntry(null);
    }, [smsEntry?.code, smsEntry?.status, smsEntry?.error, smsEntry?.stale]);

    const isPollingEligible = Boolean(
        isOpen
        && oauthSession?.sessionId
        && !completingManual
        && (oauthSession.status === 'pending' || oauthSession.status === 'exchanging'),
    );

    // 轮询本机 Loopback OAuth 状态（手动提交期间暂停，pending -> exchanging 切换不重置定时器）
    useEffect(() => {
        if (!isPollingEligible || !oauthSession?.sessionId) return undefined;
        const sessionId = oauthSession.sessionId;
        const finishedProvider = oauthSession.provider;
        let cancelled = false;
        let polling = false;
        const timer = setInterval(async () => {
            if (
                cancelled
                || polling
                || completingManualRef.current
                || handledSessionIdRef.current === sessionId
            ) {
                return;
            }
            polling = true;
            try {
                const res = await api.getAccountOauthStatus(sessionId);
                if (
                    cancelled
                    || completingManualRef.current
                    || handledSessionIdRef.current === sessionId
                    || !res?.success
                    || !res.data
                ) {
                    return;
                }
                const st = res.data.status;
                if (st === 'connected') {
                    handledSessionIdRef.current = sessionId;
                    clearInterval(timer);
                    oauthSessionRef.current = null;
                    setOauthSession(null);
                    setCallbackInput('');
                    onNotifyRef.current?.(`${finishedProvider === 'colab' ? 'Colab' : 'Google / 反重力'} OAuth 授权成功，正在检测…`);
                    if (account?.id) {
                        await onProbeAccountRef.current?.(
                            account.id,
                            {
                                scope: finishedProvider === 'colab' ? 'colab' : 'antigravity',
                                allowBrowserFallback: false,
                            },
                        );
                    }
                } else if (st === 'error' || st === 'expired' || st === 'cancelled') {
                    handledSessionIdRef.current = sessionId;
                    clearInterval(timer);
                    oauthSessionRef.current = null;
                    setOauthSession(null);
                    setCallbackInput('');
                    if (st === 'expired') {
                        showInlineError('授权会话已过期（超过 5 分钟），请重新点击授权');
                    } else if (st === 'cancelled') {
                        onNotifyRef.current?.('已取消本次 OAuth 授权');
                    } else {
                        const rawErr = res.data.error || 'OAuth 授权失败，请重试';
                        showInlineError(String(rawErr).replace(/^[A-Z0-9_]+:/, ''));
                    }
                } else if (st && st !== oauthSessionRef.current?.status) {
                    setOauthSession(prev => {
                        if (!prev || prev.status === st) return prev;
                        const next = { ...prev, status: st };
                        oauthSessionRef.current = next;
                        return next;
                    });
                }
            } finally {
                polling = false;
            }
        }, 1200);
        return () => {
            cancelled = true;
            clearInterval(timer);
        };
    }, [isPollingEligible, oauthSession?.sessionId, oauthSession?.provider, account?.id, showInlineError]);

    if (!isOpen || !account) return null;

    const statusMeta = getAccountStatusMeta(account.status);
    const agyMeta = getAntigravityStatusMeta(probe?.antigravityStatus);
    const detectedMeta = hasOAuthEntitlement(probe) ? getAccountStatusMeta(probe.detectedStatus) : null;
    const mismatch = hasPendingStatusMismatch(account, probe);
    const cuText = formatColabUnits(probe?.colabComputeUnits);
    const colabTierText = formatColabTierLabel(probe?.colabTier);
    const hasSecret = Boolean(String(account.secret || '').trim());
    const hasPassword = Boolean(String(account.password ?? '').length > 0);
    const recoveryPrimary = extractPrimaryRecoveryEmail(account.recovery);
    const hasRecovery = Boolean(recoveryPrimary);
    const membershipDetails = getMembershipDetails(probe);
    const hasSmsUrl = Boolean(String(account.smsUrl || '').trim());
    const phoneText = String(account.phone || '').trim();
    const hasPhone = Boolean(phoneText);
    const effectiveSmsEntry = localSmsEntry || smsEntry;
    const isSmsLoading = Boolean(
        effectiveSmsEntry?.loading || effectiveSmsEntry?.status === 'loading' || localSmsLoading,
    );
    const smsCode = effectiveSmsEntry?.code ? String(effectiveSmsEntry.code) : '';
    const isSmsStale = Boolean(effectiveSmsEntry?.stale);
    const smsStatus = effectiveSmsEntry?.status;
    const smsDetail = String(effectiveSmsEntry?.error || effectiveSmsEntry?.message || '').trim();
    const isOauthWaiting = isSessionWaiting(oauthSession);
    const isOauthBusy = isOauthWaiting || startingOauth;

    // 统一合并本地最新 cookieSummary 与外部 probe 摘要
    const effectiveHasCookies = cookieSummary
        ? Boolean(cookieSummary.hasCookies)
        : Boolean(probe?.hasCookies || (typeof probe?.cookieCount === 'number' && probe.cookieCount > 0));
    const effectiveCookieCount = cookieSummary
        ? Number(cookieSummary.cookieCount ?? 0)
        : Number(probe?.cookieCount ?? 0);
    const effectiveCookieStatus = cookieSummary
        ? cookieSummary.status
        : (probe?.cookieStatus || 'unknown');
    const effectiveCookieSource = cookieSummary
        ? cookieSummary.source
        : (probe?.cookieSource || null);
    const effectiveCookieVerifiedEmail = cookieSummary
        ? cookieSummary.verifiedEmail
        : (probe?.cookieVerifiedEmail || null);
    const effectiveCookieUpdatedAt = cookieSummary
        ? (cookieSummary.updatedAt || cookieSummary.lastVerifiedAt || cookieSummary.extractedAt || null)
        : (probe?.cookieUpdatedAt || probe?.cookieVerifiedAt || null);
    const cookieStatusMeta = getCookieStatusMeta(effectiveCookieStatus);

    // Flow 积分展示值
    const flowCreditsText = formatFlowCredits(probe?.flowCredits);
    const flowSubCreditsText = probe?.flowSubscriptionCredits != null
        ? formatFlowCredits(probe.flowSubscriptionCredits)
        : null;
    const flowTopupCreditsText = probe?.flowTopupCredits != null
        ? formatFlowCredits(probe.flowTopupCredits)
        : null;
    const flowTierBadge = probe?.flowPaygateTier || probe?.flowServiceTier || '';

    // Antigravity 申诉展示值
    const isAppealRecommended = probe?.antigravityStatus === 'banned' || probe?.antigravityStatus === 'verify_required';
    const appealOutcomeMeta = probe?.appealOutcome ? getAppealOutcomeMeta(probe.appealOutcome) : null;
    const appealModeLabel = formatAppealModeLabel(probe?.appealMode);

    const smsButtonText = (() => {
        if (copiedKey === 'sms') return '已复制短信码';
        if (smsCode) return isSmsStale ? `上次 ${smsCode}` : `短信 ${smsCode}`;
        if (isSmsLoading) return '取码中…';
        if (smsStatus === 'no_config') return '未配置';
        if (smsStatus === 'invalid_link') return '链接失效';
        if (smsStatus === 'error') return '取码失败';
        if (smsStatus === 'unparsable') return '未识别到码';
        return '暂无短信';
    })();

    const smsButtonTitle = (() => {
        if (smsCode && isSmsStale) {
            return `网络失败，保留上次获取的旧验证码：${smsCode}${smsDetail ? `（${smsDetail}）` : ''}，点击复制`;
        }
        if (smsCode) {
            return `点击复制短信验证码：${smsCode}${smsDetail ? `（${smsDetail}）` : ''}`;
        }
        if (isSmsLoading) return '正在获取短信验证码…';
        if (smsStatus === 'no_config') return '未配置接码地址';
        if (smsStatus === 'invalid_link') return `接码链接已失效${smsDetail ? `：${smsDetail}` : ''}`;
        if (smsStatus === 'error') return `获取短信验证码失败${smsDetail ? `：${smsDetail}` : ''}，点击右侧按钮重试`;
        if (smsStatus === 'unparsable') return `收到短信但未识别到验证码${smsDetail ? `：${smsDetail}` : ''}`;
        return `${smsDetail ? `${smsDetail}；` : ''}暂无短信验证码，点击右侧按钮刷新获取`;
    })();

    const handleQuickCopy = async (key, value, label, { preserveWhitespace = false } = {}) => {
        const text = preserveWhitespace ? String(value ?? '') : String(value ?? '').trim();
        if (!text) return false;
        const seq = ++copySeqRef.current;
        let copied = false;
        try {
            if (typeof onCopy === 'function') {
                const ret = await onCopy(text, label);
                copied = ret !== false;
            } else {
                try {
                    if (navigator?.clipboard?.writeText) {
                        await navigator.clipboard.writeText(text);
                        copied = true;
                    }
                } catch {
                    copied = false;
                }
                if (!copied && typeof document !== 'undefined') {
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
                if (seq !== copySeqRef.current) return false;
                if (copied) {
                    onNotifyRef.current?.(`已复制${label}`);
                } else {
                    onNotifyRef.current?.(`复制${label}失败`, 'error');
                }
            }
        } catch {
            copied = false;
            if (seq === copySeqRef.current) {
                onNotifyRef.current?.(`复制${label}失败`, 'error');
            }
        }
        if (seq !== copySeqRef.current) return false;
        if (!copied) {
            if (copiedTimerRef.current) {
                clearTimeout(copiedTimerRef.current);
                copiedTimerRef.current = null;
            }
            setCopiedKey('');
            return false;
        }
        setCopiedKey(key);
        if (copiedTimerRef.current) clearTimeout(copiedTimerRef.current);
        copiedTimerRef.current = setTimeout(() => {
            if (seq === copySeqRef.current) {
                setCopiedKey('');
            }
            copiedTimerRef.current = null;
        }, 1200);
        return true;
    };

    const handleSmsRefreshClick = async () => {
        if (!account?.id || !hasSmsUrl || isSmsLoading) return;
        const seq = ++smsSeqRef.current;
        setLocalSmsLoading(true);
        try {
            if (typeof onSmsRefresh === 'function') {
                try {
                    const ret = await onSmsRefresh(account);
                    if (ret || smsEntry) return;
                } catch {
                    // 外部刷新异常时回退到弹窗内直接取码
                }
            }
            if (seq !== smsSeqRef.current) return;
            const prevCode = (localSmsEntry || smsEntry)?.code || null;
            try {
                const res = await api.fetchSmsCode(account.id);
                if (seq !== smsSeqRef.current) return;
                const payload = res && typeof res === 'object' && 'data' in res && res.data
                    ? res.data
                    : res;
                const status = String(payload?.status || 'error');
                if (status === 'error') {
                    setLocalSmsEntry({
                        status: 'error',
                        code: prevCode,
                        stale: Boolean(prevCode),
                        message: payload?.message ? String(payload.message) : null,
                        error: String(payload?.error || payload?.message || res?.message || '获取失败'),
                        fetchedAt: payload?.fetchedAt ? String(payload.fetchedAt) : null,
                        loading: false,
                    });
                    return;
                }
                setLocalSmsEntry({
                    status,
                    code: payload?.code ? String(payload.code) : null,
                    stale: false,
                    message: payload?.message ? String(payload.message) : null,
                    error: payload?.error ? String(payload.error) : null,
                    fetchedAt: payload?.fetchedAt ? String(payload.fetchedAt) : new Date().toISOString(),
                    loading: false,
                });
            } catch (err) {
                if (seq !== smsSeqRef.current) return;
                setLocalSmsEntry({
                    status: 'error',
                    code: prevCode,
                    stale: Boolean(prevCode),
                    message: null,
                    error: err instanceof Error ? err.message : String(err || '获取失败'),
                    fetchedAt: null,
                    loading: false,
                });
            }
        } finally {
            if (seq === smsSeqRef.current) {
                setLocalSmsLoading(false);
            }
        }
    };

    const cancelActiveOauthSession = async () => {
        const active = oauthSessionRef.current;
        if (active?.sessionId && isSessionWaiting(active)) {
            handledSessionIdRef.current = active.sessionId;
            oauthSessionRef.current = null;
            setOauthSession(null);
            setCallbackInput('');
            await Promise.resolve(api.cancelAccountOauth?.(active.sessionId)).catch(() => {});
        }
    };

    const handleRequestClose = async () => {
        if (isOauthBusyNow()) {
            if (closingConfirmingRef.current) return;
            const myEpoch = dialogEpochRef.current;
            const targetSid = oauthSessionRef.current?.sessionId || null;
            const wasStarting = startingOauthRef.current;
            closingConfirmingRef.current = true;
            try {
                const confirmed = await confirmDialog(
                    '当前正在等待 OAuth 授权回调，关闭将取消本次授权会话，确定关闭吗？',
                    { title: '取消授权并关闭', kind: 'warning' },
                );
                if (!confirmed) return;
            } finally {
                closingConfirmingRef.current = false;
            }
            if (dialogEpochRef.current !== myEpoch) return;
            if (!wasStarting && targetSid && oauthSessionRef.current?.sessionId !== targetSid) {
                return;
            }
            if (
                wasStarting
                && !startingOauthRef.current
                && !isSessionWaiting(oauthSessionRef.current)
                && handledSessionIdRef.current
            ) {
                return;
            }
            if (startingOauthRef.current) {
                dialogEpochRef.current += 1;
                startingOauthRef.current = false;
                setStartingOauth(false);
                setBusyAction('');
            }
            await cancelActiveOauthSession();
        }
        onCloseRef.current?.();
    };

    const handleRequestOpenSettings = async () => {
        if (isOauthBusyNow()) {
            if (closingConfirmingRef.current) return;
            const myEpoch = dialogEpochRef.current;
            const targetSid = oauthSessionRef.current?.sessionId || null;
            const wasStarting = startingOauthRef.current;
            closingConfirmingRef.current = true;
            try {
                const confirmed = await confirmDialog(
                    '当前正在等待 OAuth 授权回调，前往检测设置将取消本次授权会话，确定继续吗？',
                    { title: '取消授权并打开设置', kind: 'warning' },
                );
                if (!confirmed) return;
            } finally {
                closingConfirmingRef.current = false;
            }
            if (dialogEpochRef.current !== myEpoch) return;
            if (!wasStarting && targetSid && oauthSessionRef.current?.sessionId !== targetSid) {
                return;
            }
            if (
                wasStarting
                && !startingOauthRef.current
                && !isSessionWaiting(oauthSessionRef.current)
                && handledSessionIdRef.current
            ) {
                return;
            }
            if (startingOauthRef.current) {
                dialogEpochRef.current += 1;
                startingOauthRef.current = false;
                setStartingOauth(false);
                setBusyAction('');
            }
            await cancelActiveOauthSession();
        }
        onOpenSettings?.();
    };

    const handleStartOauth = async (provider) => {
        if (startingOauthRef.current || isOauthWaiting || isSessionWaiting(oauthSessionRef.current)) return;
        const myEpoch = dialogEpochRef.current;
        const targetAccountId = account.id;
        startingOauthRef.current = true;
        setStartingOauth(true);
        setInlineError('');
        setBusyAction(`oauth-${provider}`);
        try {
            const res = await api.startAccountOauth(targetAccountId, provider);
            if (myEpoch !== dialogEpochRef.current) {
                if (res?.data?.sessionId) {
                    Promise.resolve(api.cancelAccountOauth?.(res.data.sessionId)).catch(() => {});
                }
                return;
            }
            if (res?.success && res.data) {
                const nextSession = {
                    provider,
                    sessionId: res.data.sessionId,
                    authorizeUrl: res.data.authorizeUrl,
                    manualCallback: Boolean(res.data.manualCallback),
                    status: 'pending',
                    error: '',
                };
                handledSessionIdRef.current = null;
                oauthSessionRef.current = nextSession;
                setCallbackInput('');
                setOauthSession(nextSession);
                modalBodyRef.current?.scrollTo?.({ top: 0, behavior: 'smooth' });
            } else {
                const msg = res?.message || '发起 OAuth 授权失败';
                showInlineError(msg.replace(/^[A-Z0-9_]+:/, ''));
                if (msg.includes('OAUTH_NOT_CONFIGURED')) {
                    onNotifyRef.current?.('请先在检测设置中配置 OAuth 客户端凭据', 'error');
                }
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = err instanceof Error ? err.message : String(err || '发起 OAuth 授权失败');
                showInlineError(msg.replace(/^[A-Z0-9_]+:/, ''));
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                startingOauthRef.current = false;
                setStartingOauth(false);
                setBusyAction('');
            }
        }
    };

    const handleCompleteManual = async (e) => {
        e.preventDefault();
        const sessionId = oauthSession?.sessionId;
        const finishedProvider = oauthSession?.provider;
        if (
            !sessionId
            || !callbackInput.trim()
            || completingManual
            || completingManualRef.current
            || handledSessionIdRef.current === sessionId
        ) {
            return;
        }
        const myEpoch = dialogEpochRef.current;
        const targetAccountId = account.id;
        completingManualRef.current = true;
        setCompletingManual(true);
        setInlineError('');
        try {
            const res = await api.completeAccountOauth(sessionId, callbackInput.trim());
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                if (handledSessionIdRef.current === sessionId) return;
                handledSessionIdRef.current = sessionId;
                oauthSessionRef.current = null;
                onProbeUpdated?.(res.data);
                setOauthSession(null);
                setCallbackInput('');
                onNotifyRef.current?.('手动回调授权成功，正在检测…');
                await onProbeAccountRef.current?.(
                    targetAccountId,
                    {
                        scope: finishedProvider === 'colab' ? 'colab' : 'antigravity',
                        allowBrowserFallback: false,
                    },
                );
            } else {
                showInlineError((res?.message || '完成授权失败').replace(/^[A-Z0-9_]+:/, ''));
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = err instanceof Error ? err.message : String(err || '完成授权失败');
                showInlineError(msg.replace(/^[A-Z0-9_]+:/, ''));
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                completingManualRef.current = false;
                setCompletingManual(false);
            }
        }
    };

    const handleCancelOauth = async () => {
        if (completingManualRef.current) return;
        const sessionId = oauthSession?.sessionId || oauthSessionRef.current?.sessionId;
        oauthSessionRef.current = null;
        setOauthSession(null);
        setCallbackInput('');
        if (sessionId) {
            handledSessionIdRef.current = sessionId;
            await Promise.resolve(api.cancelAccountOauth?.(sessionId)).catch(() => {});
        }
    };

    const handleDisconnectOauth = async (provider) => {
        if (isOauthBusyNow()) return;
        const myEpoch = dialogEpochRef.current;
        setBusyAction(`disconnect-${provider}`);
        setInlineError('');
        try {
            const res = await api.disconnectAccountOauth(account.id, provider);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                onProbeUpdated?.(res.data);
                onNotify?.(`已断开 ${provider === 'colab' ? 'Colab' : 'Google / 反重力'} OAuth`);
            } else {
                showInlineError(res?.message || '断开授权失败');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleToggleLock = async () => {
        const myEpoch = dialogEpochRef.current;
        const nextLocked = !probe?.manualStatusLocked;
        setBusyAction('lock');
        try {
            const res = await api.setAccountManualStatusLock(account.id, nextLocked);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                onProbeUpdated?.(res.data);
                onNotify?.(nextLocked ? '已锁定手动状态（检测将不自动覆写）' : '已解除手动状态锁定');
            } else {
                showInlineError(res?.message || '更新状态锁失败');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleApplyDetected = async () => {
        const myEpoch = dialogEpochRef.current;
        setBusyAction('apply-status');
        setInlineError('');
        try {
            const res = await api.applyDetectedAccountStatus(account.id);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                if (res.data.probe) onProbeUpdated?.(res.data.probe);
                if (res.data.account) onAccountSynced?.(res.data.account);
                onNotify?.('已应用识别到的账号权益档位');
            } else {
                showInlineError(res?.message || '应用档位失败');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleOpenActionUrl = async (url) => {
        if (!url) return;
        const res = await api.openAccountBrowserUrl(account.id, url);
        if (!res?.success) {
            await api.openExternalUrl(url);
        }
    };

    const handleRunSingleAutomationClick = async () => {
        if (startingAutomation || probing || isOauthBusy || typeof onRunSingleAutomation !== 'function') return;
        const myEpoch = dialogEpochRef.current;
        setStartingAutomation(true);
        try {
            await onRunSingleAutomation(account);
        } catch (err) {
            onNotifyRef.current?.(err?.message || '启动自动登录并检测失败', 'error');
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setStartingAutomation(false);
            }
        }
    };

    const syncCookieSummaryToProbe = (summary) => {
        if (!summary) return;
        setCookieSummary(summary);
        if (typeof onProbeUpdated === 'function') {
            onProbeUpdated({
                ...(probe || { accountId: account.id }),
                accountId: account.id,
                hasCookies: Boolean(summary.hasCookies),
                cookieCount: Number(summary.cookieCount ?? 0),
                cookieSource: summary.source ?? null,
                cookieSourcePath: summary.sourcePath ?? null,
                cookieStatus: summary.status ?? 'unknown',
                cookieVerifiedEmail: summary.verifiedEmail ?? null,
                cookieUpdatedAt: summary.updatedAt ?? summary.extractedAt ?? null,
                cookieVerifiedAt: summary.lastVerifiedAt ?? null,
            });
        }
        onRefreshProbe?.(account.id);
    };

    const handleVerifyCookieSession = async () => {
        if (Boolean(busyAction) || probing || isOauthBusy || accountAutomating) return;
        const myEpoch = dialogEpochRef.current;
        setBusyAction('cookie-verify');
        setInlineError('');
        setCookieVerifyNote(null);
        try {
            const res = await api.verifyAccountCookieSession(account.id);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                const data = res.data;
                if (data.summary) {
                    syncCookieSummaryToProbe(data.summary);
                } else {
                    onRefreshProbe?.(account.id);
                }
                const meta = getCookieStatusMeta(data.status);
                const msg = data.message
                    ? stripErrorPrefix(data.message)
                    : (data.ok
                        ? `协议会话核验有效${data.verifiedEmail ? `（${data.verifiedEmail}）` : ''}`
                        : `协议会话核验状态：${meta.label}`);
                setCookieVerifyNote({ ok: Boolean(data.ok), message: msg });
                onNotifyRef.current?.(msg, data.ok ? 'success' : 'error');
            } else {
                const msg = stripErrorPrefix(res?.message || '协议验活失败');
                setCookieVerifyNote({ ok: false, message: msg });
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = stripErrorPrefix(err instanceof Error ? err.message : String(err || '协议验活失败'));
                setCookieVerifyNote({ ok: false, message: msg });
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const closeCookieImportPanel = () => {
        setShowCookieImport(false);
        setRawCookiesInput('');
        setFirefoxPathInput('');
    };

    const handleImportCookiesSubmit = async (e) => {
        e.preventDefault();
        if (Boolean(busyAction) || probing || isOauthBusy || accountAutomating) return;
        const rawText = rawCookiesInput.trim();
        const firefoxPath = firefoxPathInput.trim();
        if (cookieImportTab === 'paste' && !rawText) {
            showInlineError('请粘贴 Cookie 内容（支持 Cookie 头 / JSON / Netscape cookies.txt）');
            return;
        }
        if (cookieImportTab === 'paste' && rawCookiesInput.length > MAX_RAW_COOKIES_LENGTH) {
            const msg = 'Cookie 文本过大（上限 2MB），请仅粘贴 Google 域名相关 Cookie';
            showInlineError(msg);
            onNotifyRef.current?.(msg, 'error');
            return;
        }
        if (cookieImportTab === 'firefox' && !firefoxPath) {
            showInlineError('请填写 Camoufox / Firefox 配置目录或 cookies.sqlite 路径');
            return;
        }
        const myEpoch = dialogEpochRef.current;
        setBusyAction('cookie-import');
        setInlineError('');
        setCookieVerifyNote(null);
        try {
            const input = cookieImportTab === 'paste'
                ? { rawCookies: rawText, firefoxProfilePath: null, verifyNow: Boolean(verifyAfterImport) }
                : { rawCookies: null, firefoxProfilePath: firefoxPath, verifyNow: Boolean(verifyAfterImport) };
            const res = await api.importAccountCookies(account.id, input);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                syncCookieSummaryToProbe(res.data);
                setRawCookiesInput('');
                setFirefoxPathInput('');
                setShowCookieImport(false);
                const meta = getCookieStatusMeta(res.data.status);
                onNotifyRef.current?.(
                    `已导入 ${res.data.cookieCount ?? 0} 条 Cookie（当前状态：${meta.label}）`,
                );
            } else {
                const msg = stripErrorPrefix(res?.message || '导入 Cookie 失败');
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = stripErrorPrefix(err instanceof Error ? err.message : String(err || '导入 Cookie 失败'));
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleClearCookies = async () => {
        if (Boolean(busyAction) || probing || isOauthBusy || accountAutomating) return;
        const myEpoch = dialogEpochRef.current;
        const confirmed = await confirmDialog(
            `确定要清除账号 ${account.email} 已保存的 Google 会话 Cookie 吗？清除后纯协议探测将需重新导入或登录提取。`,
            { title: '清除协议会话 Cookie', kind: 'warning' },
        );
        if (!confirmed || myEpoch !== dialogEpochRef.current) return;
        setBusyAction('cookie-clear');
        setInlineError('');
        setCookieVerifyNote(null);
        try {
            const res = await api.clearAccountCookies(account.id);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success) {
                syncCookieSummaryToProbe(res.data || {
                    accountId: account.id,
                    hasCookies: false,
                    cookieCount: 0,
                    source: null,
                    sourcePath: null,
                    verifiedEmail: null,
                    status: 'unknown',
                    extractedAt: null,
                    lastVerifiedAt: null,
                    updatedAt: null,
                });
                setShowCookieImport(false);
                onNotifyRef.current?.('已清除该账号的 Google 会话 Cookie');
            } else {
                const msg = stripErrorPrefix(res?.message || '清除会话 Cookie 失败');
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = stripErrorPrefix(err instanceof Error ? err.message : String(err || '清除会话 Cookie 失败'));
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleProbeFlow = async () => {
        if (Boolean(busyAction) || probing || isOauthBusy || accountAutomating) return;
        const myEpoch = dialogEpochRef.current;
        setBusyAction('probe-flow');
        setInlineError('');
        try {
            const res = await api.probeAccountFlow(account.id);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                if (res.data.probe) onProbeUpdated?.(res.data.probe);
                if (res.data.account) onAccountSynced?.(res.data.account);
                onRefreshProbe?.(account.id);
                const updatedProbe = res.data.probe || {};
                const warnMsg = Array.isArray(res.data.warnings) && res.data.warnings.length > 0
                    ? stripErrorPrefix(res.data.warnings[0])
                    : '';
                if (updatedProbe.flowError || warnMsg) {
                    const errText = stripErrorPrefix(updatedProbe.flowError || warnMsg);
                    onNotifyRef.current?.(`Flow 刷新异常：${errText}`, 'error');
                } else {
                    onNotifyRef.current?.(
                        `Flow 积分已刷新：${formatFlowCredits(updatedProbe.flowCredits)}`,
                    );
                }
            } else {
                const msg = stripErrorPrefix(res?.message || '刷新 Flow 积分失败');
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = stripErrorPrefix(err instanceof Error ? err.message : String(err || '刷新 Flow 积分失败'));
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    const handleSubmitAppeal = async () => {
        if (Boolean(busyAction) || probing || isOauthBusy || accountAutomating) return;
        const myEpoch = dialogEpochRef.current;
        setBusyAction('submit-appeal');
        setInlineError('');
        setAppealReceipt(null);
        try {
            const res = await api.submitAntigravityAppeal(account.id, appealMode);
            if (myEpoch !== dialogEpochRef.current) return;
            if (res?.success && res.data) {
                const receipt = res.data;
                setAppealReceipt(receipt);
                if (receipt.probe) {
                    onProbeUpdated?.(receipt.probe);
                }
                onRefreshProbe?.(account.id);
                const summaryMeta = getAppealOutcomeMeta(receipt.summaryOutcome);
                if (receipt.needsLogin) {
                    onNotifyRef.current?.('申诉需要有效登录态，请先协议验活或导入最新 Cookie', 'error');
                } else if (receipt.ok) {
                    onNotifyRef.current?.(`协议申诉已完成：${summaryMeta.label}`);
                } else {
                    onNotifyRef.current?.(
                        `协议申诉返回：${summaryMeta.label}${receipt.appealPageMessage ? `（${stripErrorPrefix(receipt.appealPageMessage)}）` : ''}`,
                        'error',
                    );
                }
            } else {
                const msg = stripErrorPrefix(res?.message || '提交协议申诉失败');
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } catch (err) {
            if (myEpoch === dialogEpochRef.current) {
                const msg = stripErrorPrefix(err instanceof Error ? err.message : String(err || '提交协议申诉失败'));
                showInlineError(msg);
                onNotifyRef.current?.(msg, 'error');
            }
        } finally {
            if (myEpoch === dialogEpochRef.current) {
                setBusyAction('');
            }
        }
    };

    return renderInBody(
        <div
            className="gm-overlay"
            role="dialog"
            aria-modal="true"
            aria-label="账号权益与状态检测"
            onClick={(e) => {
                if (e.target !== e.currentTarget) return;
                if (isOauthBusyNow()) {
                    onNotifyRef.current?.('OAuth 授权进行中，请先完成授权或点击「取消」', 'info');
                    return;
                }
                onCloseRef.current?.();
            }}
        >
            <div className="gm-modal w-full max-w-[600px] max-h-[88vh] flex flex-col">
                <div className="gm-modal-header">
                    <div className="flex items-center gap-2 min-w-0">
                        <ShieldCheck size={17} style={{ color: 'var(--primary)' }} className="shrink-0" />
                        <div className="min-w-0">
                            <h3 className="gm-title text-base truncate">账号检测与授权</h3>
                            <div className="flex items-center gap-2 mt-0.5">
                                <button
                                    type="button"
                                    onClick={() => handleQuickCopy('email', account.email, '邮箱')}
                                    className="font-mono text-xs gm-text-2 truncate hover:text-[color:var(--primary)] transition-colors inline-flex items-center gap-1 min-w-0"
                                    title="点击复制邮箱"
                                >
                                    <span className="truncate">{account.email}</span>
                                    {copiedKey === 'email' ? <Check size={11} className="text-emerald-400 shrink-0" /> : <Copy size={11} className="opacity-60 shrink-0" />}
                                </button>
                                <span className={`gm-badge shrink-0 ${statusMeta.badgeClass}`}>{statusMeta.label}</span>
                            </div>
                        </div>
                    </div>
                    <button
                        type="button"
                        onClick={handleRequestClose}
                        className="gm-icon-btn shrink-0"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭检测详情"
                    >
                        <X size={16} />
                    </button>
                </div>

                {/* 登录 / 二次验证凭据速取条（固定置顶于弹窗头部正下方，滚动各检测模块时始终一键触达） */}
                {(hasSecret || hasPassword || hasRecovery || hasSmsUrl || hasPhone) && (
                    <div
                        className="shrink-0 px-6 py-2.5 border-b border-[var(--border-light)] bg-[var(--bg-elevated)] flex items-center justify-between gap-2.5 flex-wrap"
                        aria-label="登录验证凭据速取"
                    >
                        {hasSecret ? (
                            <ProbeDialogTotpButton
                                secret={account.secret}
                                twoFAInfo={twoFAInfo}
                                copied={copiedKey === 'totp'}
                                onCopyCode={(code) => handleQuickCopy('totp', code, '2FA 验证码')}
                            />
                        ) : (
                            <span className="text-[11px] gm-text-3 px-1">未配置 2FA 密钥</span>
                        )}

                        <div className="flex items-center gap-1.5 flex-wrap justify-end flex-1">
                            {hasPassword && (
                                <button
                                    type="button"
                                    onClick={() => handleQuickCopy('password', account.password, '密码', { preserveWhitespace: true })}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                    title="点击复制账号密码"
                                >
                                    {copiedKey === 'password' ? <Check size={12} className="text-emerald-400" /> : <Copy size={12} />}
                                    <span>{copiedKey === 'password' ? '已复制密码' : '复制密码'}</span>
                                </button>
                            )}
                            {hasRecovery && (
                                <button
                                    type="button"
                                    onClick={() => handleQuickCopy('recovery', recoveryPrimary, '辅助邮箱')}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                    title={`点击复制辅助邮箱：${recoveryPrimary}`}
                                >
                                    {copiedKey === 'recovery' ? <Check size={12} className="text-emerald-400" /> : <Copy size={12} />}
                                    <span>{copiedKey === 'recovery' ? '已复制辅助邮箱' : '辅助邮箱'}</span>
                                </button>
                            )}
                            {hasSmsUrl ? (
                                <div className="inline-flex items-center gap-1">
                                    <button
                                        type="button"
                                        disabled={!smsCode}
                                        onClick={() => smsCode && handleQuickCopy('sms', smsCode, isSmsStale ? '手机验证码（上次获取）' : '手机验证码')}
                                        className="gm-btn gm-btn-secondary text-xs py-1 px-2 font-mono"
                                        title={smsButtonTitle}
                                    >
                                        <MessageSquare size={12} />
                                        <span>{smsButtonText}</span>
                                    </button>
                                    <button
                                        type="button"
                                        disabled={isSmsLoading}
                                        onClick={handleSmsRefreshClick}
                                        className="gm-btn gm-btn-secondary text-xs py-1 px-1.5"
                                        title={isSmsLoading ? '正在获取手机短信验证码' : '立即刷新手机短信验证码'}
                                        aria-label="刷新短信验证码"
                                    >
                                        <RefreshCw size={12} className={isSmsLoading ? 'animate-spin' : ''} />
                                    </button>
                                </div>
                            ) : hasPhone ? (
                                <button
                                    type="button"
                                    onClick={() => handleQuickCopy('phone', phoneText, '手机号')}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2 font-mono"
                                    title={`点击复制手机号：${phoneText}`}
                                >
                                    {copiedKey === 'phone' ? <Check size={12} className="text-emerald-400" /> : <Copy size={12} />}
                                    <span>{copiedKey === 'phone' ? '已复制手机号' : '复制手机号'}</span>
                                </button>
                            ) : null}
                        </div>
                    </div>
                )}

                <div ref={modalBodyRef} className="gm-modal-body space-y-3.5 overflow-y-auto">
                    {accountAutomating && (
                        <div className="p-2.5 rounded-lg text-xs flex items-center justify-between gap-2 border border-[color:var(--primary)]/35 bg-[color:var(--primary)]/10">
                            <span className="inline-flex items-center gap-1.5 font-medium">
                                <Bot size={14} style={{ color: 'var(--primary)' }} className="shrink-0" />
                                <span>该账号正在自动化任务中，已锁定手动检测操作</span>
                            </span>
                            {typeof onOpenAutomationCenter === 'function' && (
                                <button
                                    type="button"
                                    onClick={() => onOpenAutomationCenter()}
                                    className="underline font-medium shrink-0 hover:opacity-80"
                                >
                                    打开任务中心
                                </button>
                            )}
                        </div>
                    )}
                    {inlineError && (
                        <div className="p-2.5 rounded-lg text-xs flex items-start gap-2 border border-red-500/30 bg-red-500/10 text-red-400">
                            <AlertTriangle size={14} className="shrink-0 mt-0.5" />
                            <div className="flex-1 min-w-0 break-words">
                                <span>{inlineError}</span>
                                {inlineError.includes('OAuth') && onOpenSettings && (
                                    <button
                                        type="button"
                                        onClick={handleRequestOpenSettings}
                                        className="ml-2 underline font-medium hover:opacity-80"
                                    >
                                        打开检测设置
                                    </button>
                                )}
                            </div>
                        </div>
                    )}

                    {/* 正在等待 OAuth 回调的引导卡片 */}
                    {oauthSession && (
                        <div className="p-3 rounded-xl border border-[color:var(--primary)]/40 bg-[var(--bg-elevated)] space-y-2.5">
                            <div className="flex items-center justify-between gap-2">
                                <div className="flex items-center gap-2 text-xs font-medium">
                                    <Loader2 size={14} className="animate-spin" style={{ color: 'var(--primary)' }} />
                                    <span>
                                        正在等待 {oauthSession.provider === 'colab' ? 'Colab' : 'Google / 反重力'} OAuth 授权完成…
                                    </span>
                                </div>
                                <button
                                    type="button"
                                    disabled={completingManual}
                                    onClick={handleCancelOauth}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                >
                                    取消
                                </button>
                            </div>
                            <p className="text-[11px] gm-text-3">
                                已尝试在该账号的独立浏览器中打开授权页并预填邮箱；完成点击「允许」后将自动回传。如果浏览器未自动跳回，也可复制回调链接粘贴到下方手动完成：
                            </p>
                            <form onSubmit={handleCompleteManual} className="flex items-center gap-2">
                                <input
                                    type="text"
                                    value={callbackInput}
                                    onChange={(e) => setCallbackInput(e.target.value)}
                                    placeholder="可选：粘贴 http://localhost:.../oauth2callback?code=... 完整链接"
                                    className="gm-input flex-1 text-xs"
                                />
                                <button
                                    type="submit"
                                    disabled={completingManual || !callbackInput.trim()}
                                    className="gm-btn gm-btn-primary text-xs shrink-0"
                                >
                                    {completingManual ? '提交中…' : '手动提交'}
                                </button>
                            </form>
                        </div>
                    )}

                    {/* 1. OAuth 授权连接 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                <KeyRound size={14} style={{ color: 'var(--primary)' }} />
                                <span>账号级 OAuth 授权（一次授权，后续纯后台静默刷新）</span>
                            </span>
                        </div>

                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                            {/* Gemini / 反重力 OAuth */}
                            <div className="p-2.5 rounded-lg border border-[var(--border-light)] bg-[var(--bg-surface)] flex flex-col justify-between gap-2">
                                <div>
                                    <div className="flex items-center justify-between gap-1.5">
                                        <span className="text-xs font-medium">Google / 反重力</span>
                                        <span className={`text-[11px] font-medium ${probe?.hasGeminiOauth ? 'text-emerald-400' : 'gm-text-3'}`}>
                                            {probe?.hasGeminiOauth
                                                ? (probe.geminiOauthInherited ? '已就绪（复用订阅）' : '已授权')
                                                : '未授权'}
                                        </span>
                                    </div>
                                    <p className="text-[11px] gm-text-3 mt-1">
                                        用于自动识别四档权益与反重力封禁/验证状态
                                    </p>
                                </div>
                                <div className="flex items-center gap-1.5">
                                    <button
                                        type="button"
                                        disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                        onClick={() => handleStartOauth('gemini')}
                                        className="gm-btn gm-btn-primary text-xs py-1 px-2.5 flex-1 justify-center"
                                        title={accountAutomating ? '该账号正在自动化任务中' : undefined}
                                    >
                                        {busyAction === 'oauth-gemini' ? '打开中…' : (probe?.hasGeminiOauth && !probe.geminiOauthInherited ? '重新授权' : '一键授权')}
                                    </button>
                                    {probe?.hasGeminiOauth && !probe.geminiOauthInherited && (
                                        <button
                                            type="button"
                                            disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                            onClick={() => handleDisconnectOauth('gemini')}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                            title={accountAutomating ? '该账号正在自动化任务中' : '断开该账号的 Google/反重力 OAuth'}
                                        >
                                            <Unlink size={12} />
                                        </button>
                                    )}
                                </div>
                            </div>

                            {/* Colab OAuth */}
                            <div className="p-2.5 rounded-lg border border-[var(--border-light)] bg-[var(--bg-surface)] flex flex-col justify-between gap-2">
                                <div>
                                    <div className="flex items-center justify-between gap-1.5">
                                        <span className="text-xs font-medium">Google Colab</span>
                                        <span className={`text-[11px] font-medium ${probe?.hasColabOauth ? 'text-emerald-400' : 'gm-text-3'}`}>
                                            {probe?.hasColabOauth ? '已授权（纯后台）' : '未授权（协议/无头兜底）'}
                                        </span>
                                    </div>
                                    <p className="text-[11px] gm-text-3 mt-1">
                                        优先 Colab OAuth → 纯协议 Cookie 探测 → 按需无头浏览器兜底
                                    </p>
                                </div>
                                <div className="flex items-center gap-1.5">
                                    <button
                                        type="button"
                                        disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                        onClick={() => handleStartOauth('colab')}
                                        className="gm-btn gm-btn-secondary text-xs py-1 px-2.5 flex-1 justify-center"
                                        title={accountAutomating ? '该账号正在自动化任务中' : undefined}
                                    >
                                        {busyAction === 'oauth-colab' ? '打开中…' : (probe?.hasColabOauth ? '重新授权' : 'Colab 授权')}
                                    </button>
                                    {probe?.hasColabOauth && (
                                        <button
                                            type="button"
                                            disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                            onClick={() => handleDisconnectOauth('colab')}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                            title={accountAutomating ? '该账号正在自动化任务中' : '断开该账号的 Colab OAuth'}
                                        >
                                            <Unlink size={12} />
                                        </button>
                                    )}
                                </div>
                            </div>
                        </div>
                    </div>

                    {/* 1.5 Google 会话 Cookie 状态卡片 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2 flex-wrap">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                <Cookie size={14} style={{ color: 'var(--primary)' }} />
                                <span>Google 会话 Cookie（纯协议引擎）</span>
                                <span className={getToneChipClass(cookieStatusMeta.tone)}>
                                    {cookieStatusMeta.label}
                                </span>
                            </span>
                            <div className="flex items-center gap-1.5 flex-wrap">
                                <button
                                    type="button"
                                    disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                    onClick={handleVerifyCookieSession}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                    title={accountAutomating ? '该账号正在自动化任务中' : '通过纯 HTTP 协议实时核验当前已存 Cookie 登录态'}
                                >
                                    <RefreshCw size={12} className={busyAction === 'cookie-verify' ? 'animate-spin' : ''} />
                                    <span>{busyAction === 'cookie-verify' ? '验活中…' : '协议验活'}</span>
                                </button>
                                <button
                                    type="button"
                                    disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                    onClick={() => {
                                        if (showCookieImport) {
                                            closeCookieImportPanel();
                                        } else {
                                            setShowCookieImport(true);
                                        }
                                    }}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                    title={accountAutomating ? '该账号正在自动化任务中' : '粘贴 Cookie 或从 Camoufox / Firefox 目录导入'}
                                >
                                    <Upload size={12} />
                                    <span>{showCookieImport ? '收起导入' : '导入 Cookie'}</span>
                                </button>
                                {effectiveHasCookies && (
                                    <button
                                        type="button"
                                        disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                        onClick={handleClearCookies}
                                        className="gm-btn gm-btn-secondary text-xs py-1 px-2 text-red-400"
                                        title={accountAutomating ? '该账号正在自动化任务中' : '清除该账号已保存的会话 Cookie'}
                                    >
                                        <Trash2 size={12} />
                                        <span>清除会话</span>
                                    </button>
                                )}
                            </div>
                        </div>

                        <div className="grid grid-cols-2 sm:grid-cols-4 gap-2 text-xs">
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[10.5px] gm-text-3">Cookie 条数</div>
                                <div className="mt-0.5 font-mono font-semibold tabular-nums">
                                    {effectiveHasCookies ? `${effectiveCookieCount} 条` : '未导入'}
                                </div>
                            </div>
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[10.5px] gm-text-3">来源</div>
                                <div className="mt-0.5 font-medium truncate" title={formatCookieSourceLabel(effectiveCookieSource)}>
                                    {formatCookieSourceLabel(effectiveCookieSource)}
                                </div>
                            </div>
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[10.5px] gm-text-3">核验邮箱</div>
                                <div className="mt-0.5 font-mono text-[11px] truncate" title={effectiveCookieVerifiedEmail || '未核验'}>
                                    {effectiveCookieVerifiedEmail || '—'}
                                </div>
                            </div>
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[10.5px] gm-text-3">更新时间</div>
                                <div className="mt-0.5 text-[11px] truncate">
                                    {effectiveCookieUpdatedAt ? formatDbTimestamp(effectiveCookieUpdatedAt) : '—'}
                                </div>
                            </div>
                        </div>

                        {cookieVerifyNote && (
                            <div
                                className={`text-[11px] px-2.5 py-1.5 rounded-lg border break-words ${
                                    cookieVerifyNote.ok
                                        ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-400'
                                        : 'border-amber-500/30 bg-amber-500/10 text-amber-400'
                                }`}
                            >
                                {cookieVerifyNote.message}
                            </div>
                        )}

                        {showCookieImport && (
                            <form
                                onSubmit={handleImportCookiesSubmit}
                                className="p-3 rounded-lg border border-[color:var(--primary)]/35 bg-[var(--bg-surface)] space-y-2.5"
                            >
                                <div className="flex items-center gap-1.5 flex-wrap">
                                    <button
                                        type="button"
                                        onClick={() => setCookieImportTab('paste')}
                                        className={`gm-btn text-xs py-1 px-2.5 ${
                                            cookieImportTab === 'paste' ? 'gm-btn-primary' : 'gm-btn-secondary'
                                        }`}
                                    >
                                        粘贴 Cookie
                                    </button>
                                    <button
                                        type="button"
                                        onClick={() => setCookieImportTab('firefox')}
                                        className={`gm-btn text-xs py-1 px-2.5 ${
                                            cookieImportTab === 'firefox' ? 'gm-btn-primary' : 'gm-btn-secondary'
                                        }`}
                                    >
                                        Camoufox / Firefox 路径
                                    </button>
                                </div>

                                {cookieImportTab === 'paste' ? (
                                    <textarea
                                        rows={4}
                                        value={rawCookiesInput}
                                        onChange={(e) => setRawCookiesInput(e.target.value)}
                                        placeholder="支持粘贴原始 Cookie: 头（SID=...; HSID=...）、Cookie-Editor JSON 数组或 Netscape cookies.txt"
                                        className="gm-input w-full text-xs font-mono"
                                    />
                                ) : (
                                    <input
                                        type="text"
                                        value={firefoxPathInput}
                                        onChange={(e) => setFirefoxPathInput(e.target.value)}
                                        placeholder="输入 Camoufox / Firefox 配置目录或 cookies.sqlite 文件完整路径"
                                        className="gm-input w-full text-xs font-mono"
                                    />
                                )}

                                <div className="flex items-center justify-between gap-2 flex-wrap">
                                    <label className="flex items-center gap-2 text-xs cursor-pointer">
                                        <input
                                            type="checkbox"
                                            checked={verifyAfterImport}
                                            onChange={(e) => setVerifyAfterImport(e.target.checked)}
                                            className="gm-checkbox"
                                        />
                                        <span>导入后立即协议验活</span>
                                    </label>
                                    <div className="flex items-center gap-1.5">
                                        <button
                                            type="button"
                                            onClick={closeCookieImportPanel}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                        >
                                            取消
                                        </button>
                                        <button
                                            type="submit"
                                            disabled={
                                                busyAction !== ''
                                                || probing
                                                || isOauthBusy
                                                || accountAutomating
                                                || (cookieImportTab === 'paste' ? !rawCookiesInput.trim() : !firefoxPathInput.trim())
                                            }
                                            className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                        >
                                            {busyAction === 'cookie-import' ? '导入中…' : '确认导入'}
                                        </button>
                                    </div>
                                </div>
                            </form>
                        )}
                    </div>

                    <section className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2 flex-wrap">
                            <div className="flex items-center gap-1.5 flex-wrap">
                                <Sparkles size={14} style={{ color: 'var(--primary)' }} />
                                <h4 className="text-xs font-semibold">Google One 订阅</h4>
                                <span className="text-[10.5px] gm-text-3">
                                    {probe?.membershipCheckedAt
                                        ? `上次检测 ${formatDbTimestamp(probe.membershipCheckedAt)}`
                                        : !membershipDetails.length && '未检测'}
                                </span>
                            </div>
                            <button
                                type="button"
                                disabled={!onProbeAccount || probing || busyAction !== '' || isOauthBusy || accountAutomating}
                                onClick={() => onProbeAccount?.(account.id, {
                                    scope: 'subscription',
                                    allowBrowserFallback: false,
                                })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating ? '该账号正在自动化任务中' : '通过 Google 会话获取订阅资料与家庭组，不用于判断会员等级'}
                            >
                                <RefreshCw size={12} className={probing ? 'animate-spin' : ''} />
                                <span>更新订阅与家庭组</span>
                            </button>
                        </div>
                        {membershipDetails.length > 0 && (
                            <dl className="flex flex-wrap justify-between gap-x-3 gap-y-2 text-xs">
                                {membershipDetails.map(([label, value]) => (
                                    <div key={label}>
                                        <dt className="text-[11px] gm-text-3">{label}</dt>
                                        <dd className="mt-1 font-medium tabular-nums">{value}</dd>
                                    </div>
                                ))}
                            </dl>
                        )}
                    </section>

                    {/* 2. 四档权益与反重力封禁状态 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                {probe?.antigravityStatus === 'banned' ? (
                                    <ShieldAlert size={14} className="text-red-400" />
                                ) : (
                                    <CheckCircle2 size={14} style={{ color: 'var(--primary)' }} />
                                )}
                                <span>账号权益与反重力状态</span>
                            </span>
                            <button
                                type="button"
                                disabled={probing || isOauthBusy || accountAutomating}
                                onClick={() => onProbeAccount?.(account.id, {
                                    scope: 'antigravity',
                                    allowBrowserFallback: false,
                                    forceRefresh: true,
                                })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating ? '该账号正在自动化任务中' : undefined}
                            >
                                <RefreshCw size={12} className={probing ? 'animate-spin' : ''} />
                                <span>仅测反重力</span>
                            </button>
                        </div>

                        <div className="grid grid-cols-2 gap-2 text-xs">
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">
                                    会员等级{detectedMeta && ` · 上次确认来自 ${formatProbeSourceLabel(probe.entitlementSource)}`}
                                </div>
                                <div className="mt-1 flex items-center gap-1.5 flex-wrap">
                                    {detectedMeta ? (
                                        <span className={`gm-badge ${detectedMeta.badgeClass}`}>{detectedMeta.label}</span>
                                    ) : (
                                        <span className="gm-text-3">未确认</span>
                                    )}
                                    {detectedMeta && (probe.detectedTierId || probe.detectedTierName) && (
                                        <span className="font-mono text-[10.5px] gm-text-3 truncate" title={probe.detectedTierName || probe.detectedTierId}>
                                            {probe.detectedTierId || probe.detectedTierName}
                                        </span>
                                    )}
                                </div>
                                <div className="mt-1 text-[10.5px] gm-text-3">
                                    {probe?.hasGeminiOauth ? '仅使用已有反重力 OAuth，不启动浏览器' : '请先手动授权 Google / 反重力 OAuth'}
                                </div>
                                <button
                                    type="button"
                                    disabled={!onProbeAccount || probing || busyAction !== '' || isOauthBusy || accountAutomating}
                                    onClick={() => onProbeAccount?.(account.id, {
                                        scope: 'membership',
                                        allowBrowserFallback: false,
                                        allowProtocol: false,
                                        runPreflight: false,
                                    })}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2 mt-1"
                                    title="仅使用已有反重力 OAuth，不启动浏览器或发起授权"
                                >
                                    <RefreshCw size={12} className={probing ? 'animate-spin' : ''} />
                                    <span>检测会员等级</span>
                                </button>
                                {typeof probe?.detectedCredits === 'number' && (
                                    <div className="text-[11px] gm-text-3 mt-1 font-mono">
                                        AI 积分：{probe.detectedCredits}
                                    </div>
                                )}
                            </div>

                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">反重力健康状态</div>
                                <div className="mt-1 flex items-center gap-1.5 flex-wrap">
                                    <span className={agyMeta.badgeClass}>{agyMeta.label}</span>
                                    {probe?.antigravityReasonCode && (
                                        <span className="font-mono text-[10px] gm-text-3">{probe.antigravityReasonCode}</span>
                                    )}
                                </div>
                            </div>
                        </div>
                        {probe?.antigravityCheckedAt && (
                            <div className="text-[10.5px] gm-text-3">
                                反重力上次检测：{formatDbTimestamp(probe.antigravityCheckedAt)}
                            </div>
                        )}

                        <div className="grid grid-cols-1 sm:grid-cols-3 gap-2 text-xs">
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">1-Token 推理验封</div>
                                <div className="mt-1 font-medium">
                                    {probe?.antigravityPreflightStatus
                                        ? formatPreflightStatusLabel(probe.antigravityPreflightStatus)
                                        : <span className="gm-text-3 font-normal">未检测</span>}
                                </div>
                            </div>

                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">家庭组</div>
                                <div className="mt-1 flex items-center gap-1.5 flex-wrap">
                                    {probe?.familyRole ? (
                                        <span className="font-medium">
                                            {formatFamilyRoleLabel(probe.familyRole)}
                                            {typeof probe.familyMemberCount === 'number' ? ` (${probe.familyMemberCount} 人)` : ''}
                                        </span>
                                    ) : (
                                        <span className="gm-text-3">未识别</span>
                                    )}
                                </div>
                            </div>

                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">独立浏览器登录态</div>
                                <div className="mt-1 font-medium">
                                    {probe?.browserLoginStatus
                                        ? formatBrowserLoginStatusLabel(probe.browserLoginStatus)
                                        : <span className="gm-text-3 font-normal">未检测</span>}
                                </div>
                                {probe?.browserLoginCheckedAt && (
                                    <div className="text-[10px] gm-text-3 mt-0.5">
                                        {formatDbTimestamp(probe.browserLoginCheckedAt)}
                                    </div>
                                )}
                            </div>
                        </div>

                        {probe?.antigravityMessage && (
                            <p className="text-[11.5px] gm-text-2 bg-[var(--bg-surface)] p-2 rounded-lg border border-[var(--border-light)] break-words">
                                {probe.antigravityMessage}
                            </p>
                        )}

                        <div className="flex items-center justify-between gap-2 flex-wrap pt-0.5">
                            <button
                                type="button"
                                disabled={busyAction === 'lock' || accountAutomating}
                                onClick={handleToggleLock}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '锁定后，若开启了「不覆盖手动状态」，自动检测将不会覆写该账号状态列'}
                            >
                                {probe?.manualStatusLocked ? <Lock size={12} /> : <Unlock size={12} />}
                                <span>{probe?.manualStatusLocked ? '已锁定手动状态' : '允许自动覆写状态'}</span>
                            </button>

                            <div className="flex items-center gap-2">
                                {mismatch && detectedMeta && (
                                    <button
                                        type="button"
                                        disabled={busyAction === 'apply-status' || accountAutomating}
                                        onClick={handleApplyDetected}
                                        className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                        title={accountAutomating ? '该账号正在自动化任务中' : undefined}
                                    >
                                        应用为「{detectedMeta.label}」
                                    </button>
                                )}
                                {probe?.antigravityActionUrl && (
                                    <button
                                        type="button"
                                        onClick={() => handleOpenActionUrl(probe.antigravityActionUrl)}
                                        className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                    >
                                        <ExternalLink size={12} />
                                        <span>
                                            {probe.antigravityStatus === 'banned' ? '独立浏览器打开申诉页' : '独立浏览器打开验证页'}
                                        </span>
                                    </button>
                                )}
                            </div>
                        </div>

                        {/* Antigravity 协议申诉区 */}
                        <div className="pt-2.5 mt-1 border-t border-[var(--border-light)] space-y-2">
                            <div className="flex items-center justify-between gap-2 flex-wrap">
                                <span className="text-xs font-medium flex items-center gap-1.5">
                                    <Scale size={13} style={{ color: 'var(--primary)' }} />
                                    <span>Antigravity 协议申诉</span>
                                    {appealOutcomeMeta && (
                                        <span className={getToneChipClass(appealOutcomeMeta.tone)}>
                                            {appealOutcomeMeta.label}
                                        </span>
                                    )}
                                </span>
                                <button
                                    type="button"
                                    onClick={() => setAppealExpanded(prev => !prev)}
                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                >
                                    {appealExpanded ? <ChevronUp size={12} /> : <ChevronDown size={12} />}
                                    <span>{appealExpanded ? '收起协议申诉' : '展开协议申诉'}</span>
                                </button>
                            </div>

                            {!appealExpanded && (probe?.appealOutcome || probe?.appealMessage) && (
                                <div className="text-[11px] gm-text-3 flex items-center justify-between gap-2 flex-wrap">
                                    <span className="truncate">
                                        {appealModeLabel ? `模式：${appealModeLabel}` : ''}
                                        {appealModeLabel && probe?.appealMessage ? ' · ' : ''}
                                        {probe?.appealMessage ? stripErrorPrefix(probe.appealMessage) : ''}
                                    </span>
                                    {probe?.appealCheckedAt && (
                                        <span className="shrink-0">{formatDbTimestamp(probe.appealCheckedAt)}</span>
                                    )}
                                </div>
                            )}

                            {appealExpanded && (
                                <div className="p-2.5 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)] space-y-2.5">
                                    {(probe?.appealOutcome || probe?.appealMessage || probe?.appealCheckedAt) && (
                                        <div className="text-[11px] space-y-1 pb-2 border-b border-[var(--border-light)]">
                                            <div className="flex items-center justify-between gap-2 flex-wrap">
                                                <div className="flex items-center gap-1.5 flex-wrap">
                                                    <span className="gm-text-3">上次申诉：</span>
                                                    {appealOutcomeMeta ? (
                                                        <span className={getToneChipClass(appealOutcomeMeta.tone)}>
                                                            {appealOutcomeMeta.label}
                                                        </span>
                                                    ) : (
                                                        <span className="gm-text-3">—</span>
                                                    )}
                                                    {appealModeLabel && (
                                                        <span className="gm-chip">{appealModeLabel}</span>
                                                    )}
                                                </div>
                                                {probe?.appealCheckedAt && (
                                                    <span className="text-[10.5px] gm-text-3">
                                                        {formatDbTimestamp(probe.appealCheckedAt)}
                                                    </span>
                                                )}
                                            </div>
                                            {probe?.appealMessage && (
                                                <p className="gm-text-2 break-words">{stripErrorPrefix(probe.appealMessage)}</p>
                                            )}
                                        </div>
                                    )}

                                    <div className="flex items-center gap-2 flex-wrap">
                                        <select
                                            value={appealMode}
                                            onChange={(e) => setAppealMode(e.target.value)}
                                            disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                            aria-label="协议申诉模式"
                                            className="gm-input flex-1 min-w-[180px] text-xs"
                                        >
                                            {APPEAL_MODE_OPTIONS.map(opt => (
                                                <option key={opt.value} value={opt.value}>{opt.label}</option>
                                            ))}
                                        </select>
                                        <button
                                            type="button"
                                            disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                            onClick={handleSubmitAppeal}
                                            className="gm-btn gm-btn-primary text-xs py-1.5 px-3 shrink-0"
                                            title={accountAutomating
                                                ? '该账号正在自动化任务中'
                                                : (isAppealRecommended
                                                    ? '使用已存 Google Cookie 通过纯 HTTP 协议提交 Antigravity 申诉'
                                                    : '无需启动浏览器，直接通过纯 HTTP 协议向官网或申诉表单提交')}
                                        >
                                            {busyAction === 'submit-appeal'
                                                ? <Loader2 size={12} className="animate-spin" />
                                                : <Scale size={12} />}
                                            <span>{busyAction === 'submit-appeal' ? '申诉提交中…' : '协议一键申诉'}</span>
                                        </button>
                                    </div>

                                    {appealReceipt && (
                                        <div className="p-2 rounded-lg bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-1.5 text-[11px]">
                                            <div className="flex items-center justify-between gap-2 flex-wrap">
                                                <span className="font-medium flex items-center gap-1.5">
                                                    <span>本次申诉回执</span>
                                                    <span className={getToneChipClass(getAppealOutcomeMeta(appealReceipt.summaryOutcome).tone)}>
                                                        {getAppealOutcomeMeta(appealReceipt.summaryOutcome).label}
                                                    </span>
                                                    {appealReceipt.needsLogin && (
                                                        <span className={getToneChipClass('warn')}>需要重登</span>
                                                    )}
                                                </span>
                                                {appealReceipt.checkedAt && (
                                                    <span className="text-[10.5px] gm-text-3">
                                                        {formatDbTimestamp(appealReceipt.checkedAt)}
                                                    </span>
                                                )}
                                            </div>
                                            {(appealReceipt.mode === 'both' || appealReceipt.mode === 'appeal') && (
                                                <div className="gm-text-2 break-words">
                                                    <span className="gm-text-3">官网 RPC：</span>
                                                    <span>
                                                        {getAppealOutcomeMeta(appealReceipt.appealPageOutcome).label}
                                                        {appealReceipt.appealPageMessage
                                                            ? ` — ${stripErrorPrefix(appealReceipt.appealPageMessage)}`
                                                            : ''}
                                                    </span>
                                                </div>
                                            )}
                                            {(appealReceipt.mode === 'both' || appealReceipt.mode === 'form') && (
                                                <div className="gm-text-2 break-words">
                                                    <span className="gm-text-3">解封表单：</span>
                                                    <span>
                                                        {appealReceipt.formAlreadySubmitted
                                                            ? '已提交过审核'
                                                            : (appealReceipt.formOk ? '已提交' : '未通过/失败')}
                                                        {appealReceipt.formMessage
                                                            ? ` — ${stripErrorPrefix(appealReceipt.formMessage)}`
                                                            : ''}
                                                    </span>
                                                </div>
                                            )}
                                        </div>
                                    )}
                                </div>
                            )}
                        </div>
                    </div>

                    {/* 3. Colab 剩余计算单元与 Google Flow 积分 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                <Cpu size={14} style={{ color: 'var(--primary)' }} />
                                <span>Google Colab 剩余计算单元</span>
                            </span>
                            <button
                                type="button"
                                disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                onClick={() => onProbeAccount?.(account.id, { scope: 'colab', allowBrowserFallback: true })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '优先 Colab OAuth → 纯协议 Cookie 探测 → 按需无头浏览器兜底'}
                            >
                                <RefreshCw size={12} className={probing ? 'animate-spin' : ''} />
                                <span>检测 Colab</span>
                            </button>
                        </div>

                        <div className="flex items-baseline justify-between gap-3 p-2.5 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                            <div className="flex items-baseline gap-2">
                                <span className="font-mono text-lg font-semibold tabular-nums">
                                    {cuText || '未检测'}
                                </span>
                                {colabTierText && (
                                    <span className="gm-chip gm-chip-accent">{colabTierText}</span>
                                )}
                                {typeof probe?.colabConsumptionRate === 'number' && probe.colabConsumptionRate > 0 && (
                                    <span className="text-[11px] gm-text-3 font-mono">
                                        消耗 {probe.colabConsumptionRate}/h
                                    </span>
                                )}
                            </div>
                            <div className="text-right text-[10.5px] gm-text-3">
                                {probe?.colabSource && <div>来源：{formatProbeSourceLabel(probe.colabSource)}</div>}
                                {probe?.colabCheckedAt && <div>{formatDbTimestamp(probe.colabCheckedAt)}</div>}
                            </div>
                        </div>

                        <div className="text-[10.5px] gm-text-3">
                            探测顺序：优先 Colab OAuth → 纯协议 Cookie 探测 → 按需无头浏览器兜底
                        </div>

                        {probe?.colabError && (
                            <p className="text-[11.5px] text-amber-400 bg-amber-500/10 border border-amber-500/25 p-2 rounded-lg break-words">
                                {probe.colabError.replace(/^[A-Z0-9_]+:/, '')}
                            </p>
                        )}
                    </div>

                    {/* 4. Google Flow 积分卡片 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                <Sparkles size={14} style={{ color: 'var(--primary)' }} />
                                <span>Google Flow 积分</span>
                                {flowTierBadge && (
                                    <span className="gm-chip gm-chip-accent font-mono">{flowTierBadge}</span>
                                )}
                            </span>
                            <button
                                type="button"
                                disabled={Boolean(busyAction) || probing || isOauthBusy || accountAutomating}
                                onClick={handleProbeFlow}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '通过纯协议 Cookie 查询该账号的 Google Flow 积分余额与套餐等级'}
                            >
                                <RefreshCw size={12} className={busyAction === 'probe-flow' ? 'animate-spin' : ''} />
                                <span>{busyAction === 'probe-flow' ? '刷新中…' : '刷新 Flow'}</span>
                            </button>
                        </div>

                        <div className="flex items-baseline justify-between gap-3 p-2.5 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)] flex-wrap">
                            <div className="flex items-baseline gap-2.5 flex-wrap">
                                <span className="font-mono text-lg font-semibold tabular-nums">
                                    {flowCreditsText}
                                </span>
                                {flowSubCreditsText !== null && (
                                    <span className="text-[11px] gm-text-3 font-mono">
                                        订阅 {flowSubCreditsText}
                                    </span>
                                )}
                                {flowTopupCreditsText !== null && (
                                    <span className="text-[11px] gm-text-3 font-mono">
                                        充值 {flowTopupCreditsText}
                                    </span>
                                )}
                            </div>
                            <div className="text-right text-[10.5px] gm-text-3">
                                {probe?.flowPaygateTier && probe?.flowServiceTier && probe.flowPaygateTier !== probe.flowServiceTier && (
                                    <div className="font-mono">{probe.flowServiceTier}</div>
                                )}
                                {probe?.flowRefreshTime && (
                                    <div>下次刷新：{probe.flowRefreshTime}</div>
                                )}
                                {probe?.flowCheckedAt && (
                                    <div>检测于 {formatDbTimestamp(probe.flowCheckedAt)}</div>
                                )}
                            </div>
                        </div>

                        {probe?.flowError && (
                            <p className="text-[11.5px] text-amber-400 bg-amber-500/10 border border-amber-500/25 p-2 rounded-lg break-words">
                                {stripErrorPrefix(probe.flowError)}
                            </p>
                        )}
                    </div>
                </div>

                <div className="gm-modal-footer justify-between flex-wrap gap-2">
                    <button
                        type="button"
                        onClick={handleRequestOpenSettings}
                        className="gm-btn gm-btn-secondary text-xs shrink-0"
                    >
                        <Settings size={13} />
                        <span>全局检测设置</span>
                    </button>
                    <div className="flex items-center gap-2 flex-wrap justify-end">
                        <button
                            type="button"
                            onClick={handleRequestClose}
                            className="gm-btn gm-btn-secondary text-xs"
                        >
                            关闭
                        </button>
                        {automationRunning && typeof onOpenAutomationCenter === 'function' ? (
                            <button
                                type="button"
                                disabled={isOauthBusy}
                                onClick={() => onOpenAutomationCenter()}
                                className="gm-btn gm-btn-secondary text-xs"
                                title="当前已有浏览器自动化任务在运行或等待人工，点击打开任务中心查看"
                            >
                                <Bot size={13} />
                                <span>查看自动化任务</span>
                            </button>
                        ) : typeof onRunSingleAutomation === 'function' ? (
                            <button
                                type="button"
                                disabled={probing || isOauthBusy || startingAutomation || accountAutomating}
                                onClick={handleRunSingleAutomationClick}
                                className="gm-btn gm-btn-secondary text-xs"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '仅 Colab 按需回退浏览器；会员等级不启动浏览器，缺少反重力 OAuth 请手动授权'}
                            >
                                {startingAutomation ? <Loader2 size={13} className="animate-spin" /> : <Bot size={13} />}
                                <span>{startingAutomation ? '正在启动…' : '全自动登录并检测'}</span>
                            </button>
                        ) : null}
                        {!automationRunning && typeof onOpenSingleRotateSecurity === 'function' && (
                            <button
                                type="button"
                                disabled={probing || isOauthBusy || startingAutomation || accountAutomating}
                                onClick={() => onOpenSingleRotateSecurity(account)}
                                className="gm-btn gm-btn-secondary text-xs"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '自动修改该账号的 Google 登录密码或更换 Authenticator 2FA 密钥并写回管理器'}
                            >
                                <KeyRound size={13} />
                                <span>改密 / 换 2FA</span>
                            </button>
                        )}
                        <button
                            type="button"
                            disabled={probing || isOauthBusy || accountAutomating}
                            onClick={() => onProbeAccount?.(account.id, {
                                scope: 'all',
                                allowBrowserFallback: true,
                                forceRefresh: true,
                            })}
                            className="gm-btn gm-btn-primary text-xs"
                            title={accountAutomating ? '该账号正在自动化任务中' : '仅 Colab 按需回退浏览器；会员等级不启动浏览器'}
                        >
                            {probing ? <Loader2 size={13} className="animate-spin" /> : <RefreshCw size={13} />}
                            <span>{probing ? '检测中…' : '立即全面检测'}</span>
                        </button>
                    </div>
                </div>
            </div>
        </div>,
    );
};

export default AccountProbeDialog;
