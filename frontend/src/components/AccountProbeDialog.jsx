import { useEffect, useRef, useState } from 'react';
import {
    AlertTriangle,
    CheckCircle2,
    Cpu,
    ExternalLink,
    KeyRound,
    Loader2,
    Lock,
    RefreshCw,
    Settings,
    ShieldAlert,
    ShieldCheck,
    Unlink,
    Unlock,
    X,
} from 'lucide-react';
import api from '../services/api';
import { renderInBody } from '../utils/portal';
import { getAccountStatusMeta } from '../utils/accountStatus';
import { formatDbTimestamp } from '../utils/timeUtils';
import {
    formatColabTierLabel,
    formatColabUnits,
    formatProbeSourceLabel,
    getAntigravityStatusMeta,
    hasPendingStatusMismatch,
} from '../utils/accountProbeUtils';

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
    onProbeAccount,
    onProbeUpdated,
    onAccountSynced,
    onOpenSettings,
    onNotify,
    onClose,
}) => {
    const [oauthSession, setOauthSession] = useState(null); // { provider, sessionId, authorizeUrl, manualCallback, status, error }
    const [callbackInput, setCallbackInput] = useState('');
    const [completingManual, setCompletingManual] = useState(false);
    const [busyAction, setBusyAction] = useState('');
    const [inlineError, setInlineError] = useState('');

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

    useEffect(() => {
        if (!isOpen) return undefined;
        setInlineError('');
        setCallbackInput('');
        setOauthSession(null);
        completingManualRef.current = false;
        handledSessionIdRef.current = null;
        const onKeyDown = (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                onCloseRef.current?.();
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => {
            window.removeEventListener('keydown', onKeyDown);
            const active = oauthSessionRef.current;
            if (active?.sessionId && (active.status === 'pending' || active.status === 'exchanging')) {
                api.cancelAccountOauth?.(active.sessionId).catch(() => {});
            }
        };
    }, [isOpen, account?.id]);

    // 轮询本机 Loopback OAuth 状态（手动提交期间暂停，并防止慢响应重入或与手动回调重复触发探测）
    useEffect(() => {
        if (!isOpen || !oauthSession?.sessionId || completingManual) return undefined;
        if (oauthSession.status !== 'pending' && oauthSession.status !== 'exchanging') {
            return undefined;
        }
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
                    clearInterval(timer);
                    const msg = res.data.error || (st === 'expired' ? '授权会话已过期，请重试' : '授权已取消');
                    setOauthSession(prev => (prev ? { ...prev, status: st, error: msg } : null));
                    if (st === 'error') {
                        setInlineError(msg.replace(/^[A-Z0-9_]+:/, ''));
                    }
                } else if (st !== oauthSession.status) {
                    setOauthSession(prev => (prev ? { ...prev, status: st } : null));
                }
            } finally {
                polling = false;
            }
        }, 1200);
        return () => {
            cancelled = true;
            clearInterval(timer);
        };
    }, [isOpen, oauthSession?.sessionId, oauthSession?.status, oauthSession?.provider, completingManual, account?.id]);

    if (!isOpen || !account) return null;

    const statusMeta = getAccountStatusMeta(account.status);
    const agyMeta = getAntigravityStatusMeta(probe?.antigravityStatus);
    const detectedMeta = probe?.detectedStatus ? getAccountStatusMeta(probe.detectedStatus) : null;
    const mismatch = hasPendingStatusMismatch(account, probe);
    const cuText = formatColabUnits(probe?.colabComputeUnits);
    const colabTierText = formatColabTierLabel(probe?.colabTier);

    const handleStartOauth = async (provider) => {
        setInlineError('');
        setBusyAction(`oauth-${provider}`);
        try {
            const res = await api.startAccountOauth(account.id, provider);
            if (res?.success && res.data) {
                handledSessionIdRef.current = null;
                setCallbackInput('');
                setOauthSession({
                    provider,
                    sessionId: res.data.sessionId,
                    authorizeUrl: res.data.authorizeUrl,
                    manualCallback: Boolean(res.data.manualCallback),
                    status: 'pending',
                    error: '',
                });
            } else {
                const msg = res?.message || '发起 OAuth 授权失败';
                setInlineError(msg.replace(/^[A-Z0-9_]+:/, ''));
                if (msg.includes('OAUTH_NOT_CONFIGURED')) {
                    onNotify?.('请先在检测设置中配置 OAuth 客户端凭据', 'error');
                }
            }
        } finally {
            setBusyAction('');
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
        completingManualRef.current = true;
        setCompletingManual(true);
        setInlineError('');
        try {
            const res = await api.completeAccountOauth(sessionId, callbackInput.trim());
            if (res?.success && res.data) {
                if (handledSessionIdRef.current === sessionId) return;
                handledSessionIdRef.current = sessionId;
                onProbeUpdated?.(res.data);
                setOauthSession(null);
                setCallbackInput('');
                onNotifyRef.current?.('手动回调授权成功，正在检测…');
                await onProbeAccountRef.current?.(
                    account.id,
                    {
                        scope: finishedProvider === 'colab' ? 'colab' : 'antigravity',
                        allowBrowserFallback: false,
                    },
                );
            } else {
                setInlineError((res?.message || '完成授权失败').replace(/^[A-Z0-9_]+:/, ''));
            }
        } finally {
            completingManualRef.current = false;
            setCompletingManual(false);
        }
    };

    const handleCancelOauth = async () => {
        if (oauthSession?.sessionId) {
            await api.cancelAccountOauth(oauthSession.sessionId);
        }
        setOauthSession(null);
        setCallbackInput('');
    };

    const handleDisconnectOauth = async (provider) => {
        setBusyAction(`disconnect-${provider}`);
        setInlineError('');
        try {
            const res = await api.disconnectAccountOauth(account.id, provider);
            if (res?.success && res.data) {
                onProbeUpdated?.(res.data);
                onNotify?.(`已断开 ${provider === 'colab' ? 'Colab' : 'Google / 反重力'} OAuth`);
            } else {
                setInlineError(res?.message || '断开授权失败');
            }
        } finally {
            setBusyAction('');
        }
    };

    const handleToggleLock = async () => {
        const nextLocked = !probe?.manualStatusLocked;
        setBusyAction('lock');
        try {
            const res = await api.setAccountManualStatusLock(account.id, nextLocked);
            if (res?.success && res.data) {
                onProbeUpdated?.(res.data);
                onNotify?.(nextLocked ? '已锁定手动状态（检测将不自动覆写）' : '已解除手动状态锁定');
            } else {
                setInlineError(res?.message || '更新状态锁失败');
            }
        } finally {
            setBusyAction('');
        }
    };

    const handleApplyDetected = async () => {
        setBusyAction('apply-status');
        setInlineError('');
        try {
            const res = await api.applyDetectedAccountStatus(account.id);
            if (res?.success && res.data) {
                if (res.data.probe) onProbeUpdated?.(res.data.probe);
                if (res.data.account) onAccountSynced?.(res.data.account);
                onNotify?.('已应用识别到的账号权益档位');
            } else {
                setInlineError(res?.message || '应用档位失败');
            }
        } finally {
            setBusyAction('');
        }
    };

    const handleOpenActionUrl = async (url) => {
        if (!url) return;
        const res = await api.openAccountBrowserUrl(account.id, url);
        if (!res?.success) {
            await api.openExternalUrl(url);
        }
    };

    return renderInBody(
        <div
            className="gm-overlay"
            role="dialog"
            aria-modal="true"
            aria-label="账号权益与状态检测"
            onClick={(e) => {
                if (e.target === e.currentTarget) onClose?.();
            }}
        >
            <div className="gm-modal w-full max-w-[600px] max-h-[88vh] flex flex-col">
                <div className="gm-modal-header">
                    <div className="flex items-center gap-2 min-w-0">
                        <ShieldCheck size={17} style={{ color: 'var(--primary)' }} className="shrink-0" />
                        <div className="min-w-0">
                            <h3 className="gm-title text-base truncate">账号检测与授权</h3>
                            <div className="flex items-center gap-2 mt-0.5">
                                <span className="font-mono text-xs gm-text-2 truncate">{account.email}</span>
                                <span className={`gm-badge ${statusMeta.badgeClass}`}>{statusMeta.label}</span>
                            </div>
                        </div>
                    </div>
                    <button
                        type="button"
                        onClick={onClose}
                        className="gm-icon-btn shrink-0"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭检测详情"
                    >
                        <X size={16} />
                    </button>
                </div>

                <div className="gm-modal-body space-y-3.5 overflow-y-auto">
                    {inlineError && (
                        <div className="p-2.5 rounded-lg text-xs flex items-start gap-2 border border-red-500/30 bg-red-500/10 text-red-400">
                            <AlertTriangle size={14} className="shrink-0 mt-0.5" />
                            <div className="flex-1 min-w-0 break-words">
                                <span>{inlineError}</span>
                                {inlineError.includes('OAuth') && onOpenSettings && (
                                    <button
                                        type="button"
                                        onClick={() => onOpenSettings()}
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
                                        disabled={Boolean(busyAction) || probing}
                                        onClick={() => handleStartOauth('gemini')}
                                        className="gm-btn gm-btn-primary text-xs py-1 px-2.5 flex-1 justify-center"
                                    >
                                        {busyAction === 'oauth-gemini' ? '打开中…' : (probe?.hasGeminiOauth && !probe.geminiOauthInherited ? '重新授权' : '一键授权')}
                                    </button>
                                    {probe?.hasGeminiOauth && !probe.geminiOauthInherited && (
                                        <button
                                            type="button"
                                            disabled={Boolean(busyAction)}
                                            onClick={() => handleDisconnectOauth('gemini')}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                            title="断开该账号的 Google/反重力 OAuth"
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
                                        disabled={Boolean(busyAction) || probing}
                                        onClick={() => handleStartOauth('colab')}
                                        className="gm-btn gm-btn-secondary text-xs py-1 px-2.5 flex-1 justify-center"
                                    >
                                        {busyAction === 'oauth-colab' ? '打开中…' : (probe?.hasColabOauth ? '重新授权' : 'Colab 授权')}
                                    </button>
                                    {probe?.hasColabOauth && (
                                        <button
                                            type="button"
                                            disabled={Boolean(busyAction)}
                                            onClick={() => handleDisconnectOauth('colab')}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                            title="断开该账号的 Colab OAuth"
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
                                disabled={probing}
                                onClick={() => onProbeAccount?.(account.id, { scope: 'antigravity', allowBrowserFallback: false })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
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

                        {probe?.antigravityMessage && (
                            <p className="text-[11.5px] gm-text-2 bg-[var(--bg-surface)] p-2 rounded-lg border border-[var(--border-light)] break-words">
                                {probe.antigravityMessage}
                            </p>
                        )}

                        <div className="flex items-center justify-between gap-2 flex-wrap pt-0.5">
                            <button
                                type="button"
                                disabled={busyAction === 'lock'}
                                onClick={handleToggleLock}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title="锁定后，若开启了「不覆盖手动状态」，自动检测将不会覆写该账号状态列"
                            >
                                {probe?.manualStatusLocked ? <Lock size={12} /> : <Unlock size={12} />}
                                <span>{probe?.manualStatusLocked ? '已锁定手动状态' : '允许自动覆写状态'}</span>
                            </button>

                            <div className="flex items-center gap-2">
                                {mismatch && detectedMeta && (
                                    <button
                                        type="button"
                                        disabled={busyAction === 'apply-status'}
                                        onClick={handleApplyDetected}
                                        className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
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
                                disabled={probing}
                                onClick={() => onProbeAccount?.(account.id, { scope: 'colab', allowBrowserFallback: true })}
                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                title="优先使用 Colab OAuth；未授权时自动使用该账号已登录的独立浏览器轻量无头探测"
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

                <div className="gm-modal-footer justify-between">
                    <button
                        type="button"
                        onClick={() => onOpenSettings?.()}
                        className="gm-btn gm-btn-secondary text-xs"
                    >
                        <Settings size={13} />
                        <span>全局检测设置</span>
                    </button>
                    <div className="flex items-center gap-2">
                        <button
                            type="button"
                            onClick={onClose}
                            className="gm-btn gm-btn-secondary text-xs"
                        >
                            关闭
                        </button>
                        <button
                            type="button"
                            disabled={probing}
                            onClick={() => onProbeAccount?.(account.id, { scope: 'all', allowBrowserFallback: true })}
                            className="gm-btn gm-btn-primary text-xs"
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
