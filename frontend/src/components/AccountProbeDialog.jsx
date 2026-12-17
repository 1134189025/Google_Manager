import { useCallback, useEffect, useRef, useState } from 'react';
import {
    AlertTriangle,
    Bot,
    Check,
    CheckCircle2,
    Copy,
    Cpu,
    ExternalLink,
    KeyRound,
    Loader2,
    Lock,
    MessageSquare,
    RefreshCw,
    Settings,
    ShieldAlert,
    ShieldCheck,
    Unlink,
    Unlock,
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
    formatFamilyRoleLabel,
    formatMembershipPlanLabel,
    formatPreflightStatusLabel,
    formatProbeSourceLabel,
    getAntigravityStatusMeta,
    hasPendingStatusMismatch,
} from '../utils/accountProbeUtils';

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
    const detectedMeta = probe?.detectedStatus ? getAccountStatusMeta(probe.detectedStatus) : null;
    const mismatch = hasPendingStatusMismatch(account, probe);
    const cuText = formatColabUnits(probe?.colabComputeUnits);
    const colabTierText = formatColabTierLabel(probe?.colabTier);
    const hasSecret = Boolean(String(account.secret || '').trim());
    const hasPassword = Boolean(String(account.password ?? '').length > 0);
    const recoveryPrimary = extractPrimaryRecoveryEmail(account.recovery);
    const hasRecovery = Boolean(recoveryPrimary);
    const membershipPlanLabel = formatMembershipPlanLabel(probe?.membershipPlan);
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
                                            {probe?.hasColabOauth ? '已授权（纯后台）' : '未授权（可无头兜底）'}
                                        </span>
                                    </div>
                                    <p className="text-[11px] gm-text-3 mt-1">
                                        用于零压力直连查询剩余计算单元；未授权时单号可走独立浏览器兜底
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
                                <span>仅测反重力/权益</span>
                            </button>
                        </div>

                        <div className="grid grid-cols-2 gap-2 text-xs">
                            <div className="p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)]">
                                <div className="text-[11px] gm-text-3">识别档位</div>
                                <div className="mt-1 flex items-center gap-1.5 flex-wrap">
                                    {detectedMeta ? (
                                        <span className={`gm-badge ${detectedMeta.badgeClass}`}>{detectedMeta.label}</span>
                                    ) : (
                                        <span className="gm-text-3">未识别</span>
                                    )}
                                    {(probe?.detectedTierId || probe?.detectedTierName) && (
                                        <span className="font-mono text-[10.5px] gm-text-3 truncate" title={probe.detectedTierName || probe.detectedTierId}>
                                            {probe.detectedTierId || probe.detectedTierName}
                                        </span>
                                    )}
                                </div>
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
                                {probe?.antigravityCheckedAt && (
                                    <div className="text-[10.5px] gm-text-3 mt-1">
                                        检测于 {formatDbTimestamp(probe.antigravityCheckedAt)}
                                    </div>
                                )}
                            </div>
                        </div>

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
                                <div className="text-[11px] gm-text-3">Google One / 家庭组</div>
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
                                {membershipPlanLabel && (
                                    <div className="text-[10.5px] gm-text-3 mt-0.5 truncate" title={membershipPlanLabel}>
                                        {membershipPlanLabel}
                                    </div>
                                )}
                                {probe?.membershipCheckedAt && (
                                    <div className="text-[10px] gm-text-3 mt-0.5">
                                        {formatDbTimestamp(probe.membershipCheckedAt)}
                                    </div>
                                )}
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
                    </div>

                    {/* 3. Colab 剩余计算单元 */}
                    <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                        <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-semibold flex items-center gap-1.5">
                                <Cpu size={14} style={{ color: 'var(--primary)' }} />
                                <span>Google Colab 剩余计算单元</span>
                            </span>
                            <button
                                type="button"
                                disabled={probing || isOauthBusy || accountAutomating}
                                onClick={() => onProbeAccount?.(account.id, { scope: 'colab', allowBrowserFallback: true })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title={accountAutomating
                                    ? '该账号正在自动化任务中'
                                    : '优先使用 Colab OAuth；未授权时自动使用该账号已登录的独立浏览器轻量无头探测'}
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

                        {probe?.colabError && (
                            <p className="text-[11.5px] text-amber-400 bg-amber-500/10 border border-amber-500/25 p-2 rounded-lg break-words">
                                {probe.colabError.replace(/^[A-Z0-9_]+:/, '')}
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
                                    : '启动该账号的全自动浏览器登录、OAuth 授权、1-Token 验封与会员/家庭组全面检测'}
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
                            title={accountAutomating ? '该账号正在自动化任务中' : undefined}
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
