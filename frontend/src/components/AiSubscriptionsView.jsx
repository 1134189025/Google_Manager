import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
    Sparkles,
    Plus,
    RefreshCw,
    Edit3,
    Trash2,
    Link,
    X,
    Terminal,
    Clock,
    ExternalLink,
    Settings,
    Upload,
} from 'lucide-react';
import { open as openFileDialog } from '@tauri-apps/plugin-dialog';
import api from '../services/api';
import {
    BrandLogo,
    EmptyState,
    FluentIcon,
    GlassButton,
    GlassCapsule,
    PageToolbar,
} from './glass';
import { confirmDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';
import { resolveBrandIconUrl } from '../utils/brandIcons';
import {
    DATE_INPUT_MAX,
    DATE_INPUT_MIN,
    DEFAULT_USD_CNY_RATE,
    clampDateInputValue,
    convertToCny,
    finalizeDateInputValue,
    formatCnyAmount,
    formatCycleLabel,
    formatMoney,
} from '../utils/renewalUtils';
import { buildQuotaDisplayModel } from '../utils/aiQuotaUtils';

const OAUTH_PROVIDERS = [
    { id: 'openai', label: 'OpenAI / ChatGPT (Codex)' },
    { id: 'claude', label: 'Anthropic / Claude' },
    { id: 'grok', label: 'xAI / Grok' },
    { id: 'gemini', label: 'Google / Gemini (Code Assist)' },
];

const EMPTY_SUB_FORM = {
    name: '',
    provider: 'OpenAI',
    plan: '',
    accountEmail: '',
    keyHint: '',
    billingAmount: '',
    billingCurrency: 'USD',
    billingCycle: 'month',
    renewsAt: '',
    googleAccountId: '',
    paymentCardId: '',
    oauthProvider: 'openai',
    tags: '',
    notes: '',
};

const formatResetTime = (iso) => {
    if (!iso) return '';
    const d = new Date(iso);
    if (Number.isNaN(d.getTime())) return '';
    return d.toLocaleString('zh-CN', { month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit' });
};

const extractGoogleValidationUrl = (text) => {
    if (!text) return null;
    const match = String(text).match(/https:\/\/(?:accounts\.)?google\.com\/[^\s]+/i);
    return match ? match[0] : null;
};

const renderQuotaGroups = (groups, wrapperClassName = 'space-y-2.5') => (
    <div className={wrapperClassName}>
        {groups.map(group => (
            <div key={group.id} className="gm-quota-group">
                <div className="gm-quota-group-title">{group.title}</div>
                <div className={`gm-quota-grid ${group.items.length === 1 ? 'is-single' : ''}`}>
                    {group.items.map(item => (
                        <div
                            key={item.key}
                            className="gm-quota-metric"
                            title={item.usedPercent != null ? `已用 ${item.usedPercent.toFixed(1)}%` : undefined}
                        >
                            <div className="gm-quota-metric-head">
                                <span className="gm-quota-metric-label">{item.label}</span>
                                <span className="gm-quota-metric-pct">
                                    {item.remainingPercent != null
                                        ? `${item.remainingPercent.toFixed(1)}%`
                                        : '—'}
                                </span>
                            </div>
                            <div className="gm-quota-bar">
                                <span
                                    className={`gm-quota-bar-fill is-${item.level}`}
                                    style={{ width: `${item.remainingPercent ?? 0}%` }}
                                />
                            </div>
                            {item.resetsAt && (
                                <div className="gm-quota-metric-foot">
                                    <span>{formatResetTime(item.resetsAt)}</span>
                                </div>
                            )}
                        </div>
                    ))}
                </div>
            </div>
        ))}
    </div>
);

const AiSubscriptionsView = ({
    googleAccounts = [],
    paymentCards = [],
    fxRate = DEFAULT_USD_CNY_RATE,
    onNotify,
    onOverviewChanged,
    onGoogleAccountSynced,
    quotaRefreshes,
}) => {
    const [subs, setSubs] = useState([]);
    const [loading, setLoading] = useState(true);
    const refreshes = useMemo(() => quotaRefreshes ?? {
        pending: new Map(), page: null, isCurrent: () => true,
    }, [quotaRefreshes]);
    const [refreshingIds, setRefreshingIds] = useState(() => new Set(refreshes.pending.keys()));
    const page = useMemo(() => ({
        read: null,
        loaded: false,
        syncPending: () => setRefreshingIds(new Set(refreshes.pending.keys())),
    }), [refreshes]);

    // Antigravity CLI 独立额度
    const [agyQuota, setAgyQuota] = useState(null);
    const [agyLoading, setAgyLoading] = useState(false);
    const [agyError, setAgyError] = useState('');

    // Gemini OAuth 客户端配置弹窗
    const [geminiConfig, setGeminiConfig] = useState(null);
    const [geminiModalOpen, setGeminiModalOpen] = useState(false);
    const [geminiPendingSub, setGeminiPendingSub] = useState(null);
    const [geminiClientId, setGeminiClientId] = useState('');
    const [geminiClientSecret, setGeminiClientSecret] = useState('');
    const [geminiRawJson, setGeminiRawJson] = useState('');
    const [savingGeminiCfg, setSavingGeminiCfg] = useState(false);

    // 新增/编辑弹窗
    const [modalOpen, setModalOpen] = useState(false);
    const [editingId, setEditingId] = useState(null);
    const [form, setForm] = useState(EMPTY_SUB_FORM);
    const [saving, setSaving] = useState(false);

    // OAuth 授权弹窗
    const [oauthDialog, setOauthDialog] = useState(null); // { sub, provider, startInfo, status, error }
    const [callbackInput, setCallbackInput] = useState('');
    const [completingOauth, setCompletingOauth] = useState(false);
    const pollTimerRef = useRef(null);

    const loadSubs = useCallback(async () => {
        if (!refreshes.isCurrent() || refreshes.page !== page) return;
        page.read?.cancel();
        const read = {};
        const deadline = new Promise((resolve, reject) => {
            const timer = setTimeout(() => reject(new Error('加载 AI 订阅超时')), 15000);
            read.cancel = () => {
                clearTimeout(timer);
                resolve();
            };
        });
        page.read = read;
        const current = () => refreshes.isCurrent() && refreshes.page === page && page.read === read;
        setLoading(true);
        try {
            const res = await Promise.race([api.getAiSubscriptions(), deadline]);
            if (!current()) return;
            if (!res.success || !Array.isArray(res.data)) throw new Error(res.message || '加载 AI 订阅失败');
            page.loaded = true;
            setSubs(res.data);
        } catch (err) {
            if (current()) {
                page.loaded = false;
                page.notify?.(err instanceof Error ? err.message : '加载 AI 订阅失败', 'error');
            }
        } finally {
            read.cancel();
            if (current()) {
                page.read = null;
                setLoading(false);
            }
        }
    }, [refreshes, page]);

    // 切页只移交在途 ID。完成时只调用当前挂载页的回调，不保留旧页的订阅列表。
    useLayoutEffect(() => {
        page.notify = onNotify;
        page.load = loadSubs;
        page.update = setSubs;
    }, [page, onNotify, loadSubs]);

    useLayoutEffect(() => {
        refreshes.page = page;
        page.syncPending();
        return () => {
            page.read?.cancel();
            page.read = null;
            if (refreshes.page === page) refreshes.page = null;
        };
    }, [refreshes, page]);

    // 同一行在刷新途中被修改后，以库中现状为准，不回放旧授权的结果。
    const reloadAfterChange = (id, { deleted = false } = {}) => {
        if (!refreshes.isCurrent()) return;
        const task = refreshes.pending.get(id);
        if (task) {
            task.changed = true;
            if (deleted) task.deleted = true;
        }
        return refreshes.page?.load();
    };

    const loadGeminiConfig = useCallback(async () => {
        if (typeof api?.getGeminiOauthConfig !== 'function') return;
        try {
            const res = await api.getGeminiOauthConfig();
            if (res?.success && res.data) setGeminiConfig(res.data);
        } catch {
            // 测试环境未 mock 时忽略
        }
    }, []);

    useEffect(() => {
        loadSubs();
        loadGeminiConfig();
        return () => {
            if (pollTimerRef.current) clearInterval(pollTimerRef.current);
        };
    }, [loadSubs, loadGeminiConfig]);

    const openCreate = () => {
        setEditingId(null);
        setForm(EMPTY_SUB_FORM);
        setModalOpen(true);
    };

    const openEdit = (sub) => {
        setEditingId(sub.id);
        setForm({
            name: sub.name || '',
            provider: sub.provider || '',
            plan: sub.plan || '',
            accountEmail: sub.accountEmail || '',
            keyHint: sub.keyHint || '',
            billingAmount: sub.billingAmount != null ? String(sub.billingAmount) : '',
            billingCurrency: sub.billingCurrency || 'USD',
            billingCycle: sub.billingCycle || 'month',
            renewsAt: sub.renewsAt || '',
            googleAccountId: sub.googleAccountId != null ? String(sub.googleAccountId) : '',
            paymentCardId: sub.paymentCardId != null ? String(sub.paymentCardId) : '',
            oauthProvider: sub.oauthProvider || '',
            tags: sub.tags || '',
            notes: sub.notes || '',
        });
        setModalOpen(true);
    };

    const handleSave = async (e) => {
        e.preventDefault();
        if (!form.name.trim() || !form.provider.trim()) {
            onNotify?.('请填写订阅名称与服务商', 'error');
            return;
        }
        setSaving(true);
        try {
            const amt = form.billingAmount.trim() ? Number(form.billingAmount) : null;
            const payload = {
                name: form.name.trim(),
                provider: form.provider.trim(),
                plan: form.plan.trim() || null,
                accountEmail: form.accountEmail.trim() || null,
                keyHint: form.keyHint.trim() || null,
                billingAmount: Number.isFinite(amt) ? amt : null,
                billingCurrency: form.billingCurrency || 'USD',
                billingCycle: form.billingCycle || 'month',
                renewsAt: form.renewsAt.trim() || null,
                googleAccountId: form.googleAccountId ? Number(form.googleAccountId) : null,
                paymentCardId: form.paymentCardId ? Number(form.paymentCardId) : null,
                oauthProvider: form.oauthProvider || null,
                tags: form.tags.trim() || null,
                notes: form.notes.trim() || null,
            };
            const res = editingId
                ? await api.updateAiSubscription(editingId, payload)
                : await api.createAiSubscription(payload);
            if (res.success) {
                onNotify?.(editingId ? 'AI 订阅已更新' : 'AI 订阅已添加');
                setModalOpen(false);
                await reloadAfterChange(editingId);
                onOverviewChanged?.();
            } else {
                onNotify?.(res.message || '保存失败', 'error');
            }
        } finally {
            setSaving(false);
        }
    };

    const handleDelete = async (sub) => {
        const ok = await confirmDialog(`确定删除 AI 订阅「${sub.name}」吗？`, {
            title: '删除 AI 订阅',
            kind: 'warning',
            okLabel: '删除',
        });
        if (!ok || !refreshes.isCurrent() || refreshes.page !== page) return;
        const res = await api.deleteAiSubscription(sub.id);
        if (!res.success || !refreshes.isCurrent()) return;
        // 删除已经落库，即使随后读列表失败，也不能保留可操作的旧卡片。
        refreshes.page?.update(rows => rows.filter(row => row.id !== sub.id));
        refreshes.page?.notify?.('已删除订阅');
        await reloadAfterChange(sub.id, { deleted: true });
        if (refreshes.isCurrent()) onOverviewChanged?.();
    };

    const openGeminiConfigModal = (pendingSub = null) => {
        setGeminiPendingSub(pendingSub);
        setGeminiClientId('');
        setGeminiClientSecret('');
        setGeminiRawJson('');
        setGeminiModalOpen(true);
        loadGeminiConfig();
    };

    const handleImportGeminiJsonFile = async () => {
        try {
            const selected = await openFileDialog({
                title: '选择 Google OAuth 客户端 JSON 文件',
                multiple: false,
                filters: [{ name: 'JSON', extensions: ['json'] }],
            });
            if (!selected || Array.isArray(selected)) return;
            const res = await api.readTextFile(selected);
            if (!res.success || !res.data) {
                onNotify?.(res.message || '读取 JSON 文件失败', 'error');
                return;
            }
            setGeminiRawJson(res.data);
            onNotify?.('已加载 OAuth JSON，点击保存即可生效');
        } catch (err) {
            onNotify?.(err?.message || '导入文件失败', 'error');
        }
    };

    const handleSaveGeminiConfig = async (e) => {
        e.preventDefault();
        setSavingGeminiCfg(true);
        try {
            const res = await api.saveGeminiOauthConfig({
                clientId: geminiClientId.trim() || null,
                clientSecret: geminiClientSecret.trim() || null,
                rawJson: geminiRawJson.trim() || null,
            });
            if (!res.success || !res.data) {
                onNotify?.(res.message || '保存 Gemini OAuth 配置失败', 'error');
                return;
            }
            setGeminiConfig(res.data);
            setGeminiModalOpen(false);
            onNotify?.('Gemini OAuth 凭据已保存');
            const retrySub = geminiPendingSub;
            setGeminiPendingSub(null);
            if (retrySub) {
                await handleStartOAuth(retrySub, 'gemini');
            }
        } finally {
            setSavingGeminiCfg(false);
        }
    };

    const handleClearGeminiConfig = async () => {
        setSavingGeminiCfg(true);
        try {
            const res = await api.saveGeminiOauthConfig({ clear: true });
            if (res.success && res.data) {
                setGeminiConfig(res.data);
                onNotify?.('已清除本地保存的 Gemini OAuth 凭据');
            }
        } finally {
            setSavingGeminiCfg(false);
        }
    };

    const handleStartOAuth = async (sub, providerId) => {
        const prov = providerId || sub.oauthProvider || 'openai';
        setCallbackInput('');
        const res = await api.startAiOauth(prov, sub.id);
        if (!res.success || !res.data) {
            const errMsg = String(res.message || '启动 OAuth 授权失败');
            if (prov === 'gemini' && errMsg.includes('GEMINI_OAUTH_NOT_CONFIGURED')) {
                openGeminiConfigModal(sub);
                onNotify?.('请先配置 Gemini OAuth Client ID（或导入 Google OAuth JSON）', 'error');
                return;
            }
            onNotify?.(errMsg.replace(/^GEMINI_OAUTH_NOT_CONFIGURED:/, ''), 'error');
            return;
        }
        const startInfo = res.data;
        setOauthDialog({
            sub,
            provider: prov,
            startInfo,
            status: 'pending',
            error: '',
        });

        if (pollTimerRef.current) clearInterval(pollTimerRef.current);
        pollTimerRef.current = setInterval(async () => {
            const stRes = await api.getAiOauthStatus(startInfo.sessionId);
            if (!stRes.success || !stRes.data) return;
            const st = stRes.data;
            if (st.status === 'connected') {
                clearInterval(pollTimerRef.current);
                setOauthDialog(null);
                onNotify?.(`「${sub.name}」OAuth 授权成功`);
                await reloadAfterChange(sub.id);
            } else if (st.status === 'error' || st.status === 'expired' || st.status === 'cancelled') {
                clearInterval(pollTimerRef.current);
                setOauthDialog(prev => (prev ? { ...prev, status: st.status, error: st.error } : null));
            }
        }, 1500);
    };

    const handleCompleteManualOAuth = async (e) => {
        e.preventDefault();
        if (!oauthDialog?.startInfo?.sessionId || !callbackInput.trim()) return;
        setCompletingOauth(true);
        try {
            const res = await api.completeAiOauth(oauthDialog.startInfo.sessionId, callbackInput.trim());
            if (res.success) {
                if (pollTimerRef.current) clearInterval(pollTimerRef.current);
                setOauthDialog(null);
                onNotify?.(`「${oauthDialog.sub.name}」授权成功`);
                await reloadAfterChange(oauthDialog.sub.id);
            } else {
                onNotify?.(res.message || '完成授权失败', 'error');
            }
        } finally {
            setCompletingOauth(false);
        }
    };

    const handleCancelOAuth = async () => {
        if (pollTimerRef.current) clearInterval(pollTimerRef.current);
        if (oauthDialog?.startInfo?.sessionId) {
            await api.cancelAiOauth(oauthDialog.startInfo.sessionId);
        }
        setOauthDialog(null);
    };

    const handleDisconnectOAuth = async (sub) => {
        const res = await api.disconnectAiOauth(sub.id);
        if (res.success) {
            onNotify?.('已断开 OAuth 授权');
            await reloadAfterChange(sub.id);
        }
    };

    const handleRefreshQuota = async (sub) => {
        const { pending } = refreshes;
        if (!refreshes.isCurrent() || refreshes.page !== page || pending.has(sub.id)) return;
        const task = { changed: false };
        pending.set(sub.id, task);
        page.syncPending();
        try {
            const res = await api.refreshAiSubscriptionQuota(sub.id);
            if (!refreshes.isCurrent() || task.changed) return;
            if (!res.success || res.data?.id !== sub.id) throw new Error(res.message || '刷新额度失败');
            const updated = res.data;
            const sameBinding = row => row.id === sub.id && row.oauthConnected
                && row.oauthProvider === sub.oauthProvider && row.oauthAccountId === sub.oauthAccountId
                && row.googleAccountId === sub.googleAccountId;
            if (!sameBinding(updated)) {
                refreshes.page?.load();
                return;
            }
            // 账号联动属于本代 App，切走订阅页也要更新；卡片和提示只交给当前页。
            if (updated.oauthProvider === 'gemini') onGoogleAccountSynced?.();
            const active = refreshes.page;
            if (!active) return;
            // 未完成的列表读取可能早于额度写入。用新读取取代它，不让读库阻塞其他行或解锁。
            if (active.read || !active.loaded) active.load();
            active.update(rows => rows.map(row => {
                if (!sameBinding(row)) return row;
                return {
                    ...row,
                    plan: row.plan === sub.plan ? updated.plan : row.plan,
                    usage: updated.usage,
                    usageCheckedAt: updated.usageCheckedAt,
                    usageError: updated.usageError,
                };
            }));
            if (updated.usageError) active.notify?.(updated.usageError, 'error');
            else active.notify?.(`已刷新「${sub.name}」额度`);
        } catch (err) {
            const active = refreshes.page;
            if (!refreshes.isCurrent() || task.changed || !active) return;
            if (!active.loaded && !active.read) active.load();
            active.notify?.(err?.message || '刷新额度失败', 'error');
        } finally {
            pending.delete(sub.id);
            if (refreshes.isCurrent()) {
                refreshes.page?.syncPending();
                // 编辑后的列表可能早于额度或错误落库。删除则无需再读，避免重复报错。
                if (task.changed && !task.deleted) {
                    refreshes.page?.load();
                    if (sub.oauthProvider === 'gemini') onGoogleAccountSynced?.();
                }
            }
        }
    };

    const handleReadAntigravity = async () => {
        setAgyLoading(true);
        setAgyError('');
        try {
            const res = await api.readAntigravityCliQuota();
            if (res.success && res.data) {
                setAgyQuota(res.data);
                onNotify?.('已读取 Antigravity CLI 额度');
            } else {
                setAgyError(res.message || '读取失败');
            }
        } finally {
            setAgyLoading(false);
        }
    };

    const totalMonthlyCny = useMemo(
        () =>
            subs.reduce((acc, s) => {
                if (typeof s.billingAmount !== 'number') return acc;
                const cny = convertToCny(s.billingAmount, s.billingCurrency, fxRate) || 0;
                if (s.billingCycle === 'month') return acc + cny;
                if (s.billingCycle === 'year') return acc + cny / 12;
                return acc;
            }, 0),
        [subs, fxRate],
    );

    return (
        <>
            <PageToolbar
                title="AI 订阅"
                subtitle={
                    totalMonthlyCny > 0
                        ? `当前折合月费 ${formatCnyAmount(totalMonthlyCny)}/月 · 支持 OAuth 与 CLI 额度刷新`
                        : '管理 AI 会员套餐、OAuth 授权与 Antigravity CLI 额度'
                }
                right={
                    <div className="flex flex-wrap items-center gap-2">
                        <GlassCapsule>
                            <GlassButton
                                onClick={() => openGeminiConfigModal(null)}
                                title={geminiConfig?.configured ? `当前来源：${geminiConfig.source}` : '配置 Gemini OAuth 客户端'}
                            >
                                <FluentIcon name="settings" size={16} />
                                <span>Gemini OAuth{geminiConfig?.configured ? ' ✓' : ''}</span>
                            </GlassButton>
                            <GlassButton
                                onClick={handleReadAntigravity}
                                disabled={agyLoading}
                            >
                                <FluentIcon name="terminal" size={16} />
                                <span>{agyLoading ? '读取中…' : 'Antigravity CLI 额度'}</span>
                            </GlassButton>
                        </GlassCapsule>
                        <GlassButton glass pill prominent onClick={openCreate}>
                            <FluentIcon name="add" size={16} />
                            <span>添加订阅</span>
                        </GlassButton>
                    </div>
                }
            />

            <div className="page page-wide page-in space-y-5">
                {/* Antigravity CLI 结果区 */}
                {(agyQuota || agyError) && (
                    <div className="gm-card p-4 space-y-2.5" aria-label="Antigravity CLI 额度结果">
                        <div className="flex items-center justify-between">
                            <div className="text-[13px] font-semibold gm-text-1 flex items-center gap-2">
                                <Terminal size={14} style={{ color: 'var(--primary)' }} />
                                <span>本机 Antigravity CLI 额度</span>
                                {agyQuota?.checkedAt && (
                                    <span className="text-[11px] font-mono gm-text-3">
                                        · {formatResetTime(agyQuota.checkedAt)}
                                    </span>
                                )}
                            </div>
                            <button
                                type="button"
                                onClick={() => {
                                    setAgyQuota(null);
                                    setAgyError('');
                                }}
                                className="gm-btn gm-btn-ghost p-1"
                                aria-label="收起 Antigravity 结果"
                            >
                                <X size={14} />
                            </button>
                        </div>
                        {agyError && (
                            <div className="text-[12px]" style={{ color: 'var(--danger)' }}>{agyError}</div>
                        )}
                        {agyQuota?.windows?.length > 0 && (() => {
                            const hasKeywordSummary = agyQuota.windows.some(w =>
                                /周额度|5小时额度|gemini-weekly|gemini-5h|3p-weekly|3p-5h|gemini:weekly|gemini:5h|claude:weekly|claude:5h/i
                                    .test(`${w.model || ''} ${w.label || ''}`),
                            );
                            const hasWeeklyCycle = agyQuota.windows.some(w =>
                                w.windowSeconds === 604800 || /seven_day/i.test(`${w.model || ''} ${w.label || ''}`),
                            );
                            const hasGeminiWindow = agyQuota.windows.some(w =>
                                /gemini/i.test(`${w.model || ''} ${w.label || ''}`),
                            );
                            const hasClaudeOrGptWindow = agyQuota.windows.some(w =>
                                /claude|gpt/i.test(`${w.model || ''} ${w.label || ''}`),
                            );
                            const hasRichSummary = hasKeywordSummary
                                || hasWeeklyCycle
                                || (hasGeminiWindow && hasClaudeOrGptWindow);
                            if (hasRichSummary) {
                                const display = buildQuotaDisplayModel(agyQuota, 'gemini');
                                if (display.mode === 'grouped') {
                                    return renderQuotaGroups(display.groups, 'grid grid-cols-1 md:grid-cols-2 gap-3');
                                }
                            }
                            return (
                                <div className="grid grid-cols-1 sm:grid-cols-2 md:grid-cols-3 gap-2.5">
                                    {agyQuota.windows.map(w => {
                                        const safeUsed = typeof w.usedPercent === 'number' && Number.isFinite(w.usedPercent)
                                            ? Math.min(100, Math.max(0, w.usedPercent))
                                            : 0;
                                        return (
                                            <div key={w.label} className="p-2.5 rounded-lg bg-[var(--bg-elevated)] space-y-1">
                                                <div className="flex justify-between text-[12px]">
                                                    <span className="font-mono gm-text-1 truncate">{w.label}</span>
                                                    <span className="font-mono gm-text-2">
                                                        已用 {safeUsed}%
                                                    </span>
                                                </div>
                                                <div className="h-1.5 rounded-full bg-[var(--bg-active)] overflow-hidden">
                                                    <div
                                                        className="h-full rounded-full"
                                                        style={{
                                                            width: `${safeUsed}%`,
                                                            background: safeUsed > 85 ? 'var(--danger)' : 'var(--primary)',
                                                        }}
                                                    />
                                                </div>
                                            </div>
                                        );
                                    })}
                                </div>
                            );
                        })()}
                    </div>
                )}

                {/* 订阅卡片列表 */}
                {subs.length === 0 ? (
                    <div className="group">
                        <EmptyState
                            icon="sparkle"
                            title={loading ? '正在加载 AI 订阅…' : '暂无 AI 订阅'}
                            description="点击右上角「添加订阅」录入会员与 OAuth 额度监控。"
                        />
                    </div>
                ) : (
                    <div className="grid grid-cols-1 md:grid-cols-2 gap-4">
                        {subs.map(sub => {
                            const usage = sub.usage;
                            const isRefreshing = refreshingIds.has(sub.id);
                            return (
                                <div key={sub.id} className="gm-card p-4 space-y-3">
                                    <div className="flex items-start justify-between gap-2">
                                        <div className="flex items-center gap-3 min-w-0">
                                            <BrandLogo
                                                name={sub.name}
                                                hints={[sub.oauthProvider, sub.provider, sub.name]}
                                            />
                                            <div className="min-w-0">
                                                <div className="flex items-center gap-2">
                                                    <h3 className="text-[14.5px] font-semibold gm-text-1 truncate">{sub.name}</h3>
                                                    {sub.plan && <span className="gm-chip gm-chip-accent">{sub.plan}</span>}
                                                </div>
                                                <div className="text-[11.5px] gm-text-3 truncate">
                                                    {sub.provider}
                                                    {sub.accountEmail ? ` · ${sub.accountEmail}` : ''}
                                                </div>
                                            </div>
                                        </div>
                                    <div className="flex items-center gap-1 shrink-0">
                                        <button
                                            type="button"
                                            onClick={() => openEdit(sub)}
                                            className="gm-btn gm-btn-ghost p-1.5"
                                            aria-label={`编辑 ${sub.name}`}
                                        >
                                            <Edit3 size={13} />
                                        </button>
                                        <button
                                            type="button"
                                            onClick={() => handleDelete(sub)}
                                            className="gm-btn gm-btn-ghost p-1.5 hover:text-[var(--danger)]"
                                            aria-label={`删除 ${sub.name}`}
                                        >
                                            <Trash2 size={13} />
                                        </button>
                                    </div>
                                </div>

                                <div className="flex flex-wrap items-center gap-2 text-[11.5px] gm-text-2">
                                    {typeof sub.billingAmount === 'number' && (
                                        <span className="font-mono">
                                            {formatMoney(sub.billingAmount, sub.billingCurrency)}/{formatCycleLabel(sub.billingCycle)}
                                        </span>
                                    )}
                                    {sub.renewsAt && (
                                        <span className="font-mono flex items-center gap-1 gm-text-3">
                                            <Clock size={11} />
                                            续费 {sub.renewsAt}
                                        </span>
                                    )}
                                    {sub.googleAccountEmail && (
                                        <span className="gm-chip">谷歌: {sub.googleAccountEmail}</span>
                                    )}
                                    {sub.paymentCardName && (
                                        <span className="gm-chip">卡: {sub.paymentCardName}</span>
                                    )}
                                </div>

                                {/* OAuth 授权与额度区 */}
                                <div className="p-3 rounded-lg bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                                    <div className="flex items-center justify-between gap-2">
                                        <div className="text-[12px] gm-text-2 flex items-center gap-1.5">
                                            <Link size={12} />
                                            <span>
                                                {sub.oauthConnected
                                                    ? `已连接 ${sub.oauthProvider?.toUpperCase() || ''}`
                                                    : '未连接 OAuth 额度查询'}
                                            </span>
                                            {usage?.status === 'stale' && (
                                                <span className="gm-chip" style={{ background: 'var(--warning-soft)', color: 'var(--warning)' }}>
                                                    上次缓存
                                                </span>
                                            )}
                                        </div>
                                        <div className="flex items-center gap-1.5">
                                            {sub.oauthConnected ? (
                                                <>
                                                    <button
                                                        type="button"
                                                        onClick={() => handleRefreshQuota(sub)}
                                                        disabled={isRefreshing}
                                                        className="gm-btn gm-btn-secondary gm-btn-sm"
                                                    >
                                                        <RefreshCw size={12} className={isRefreshing ? 'animate-spin' : ''} />
                                                        <span>刷新额度</span>
                                                    </button>
                                                    <button
                                                        type="button"
                                                        onClick={() => handleDisconnectOAuth(sub)}
                                                        className="gm-btn gm-btn-ghost gm-btn-sm"
                                                    >
                                                        断开
                                                    </button>
                                                </>
                                            ) : (
                                                <button
                                                    type="button"
                                                    onClick={() => handleStartOAuth(sub)}
                                                    className="gm-btn gm-btn-primary gm-btn-sm"
                                                >
                                                    OAuth 授权
                                                </button>
                                            )}
                                        </div>
                                    </div>

                                    {sub.usageError && (() => {
                                        const validationUrl = extractGoogleValidationUrl(sub.usageError);
                                        return (
                                            <div className="space-y-1.5">
                                                <div className="text-[11.5px] break-all" style={{ color: 'var(--warning)' }}>
                                                    {sub.usageError}
                                                </div>
                                                {validationUrl && (
                                                    <button
                                                        type="button"
                                                        onClick={() => api.openExternalUrl(validationUrl)}
                                                        className="gm-btn gm-btn-secondary gm-btn-sm"
                                                    >
                                                        <ExternalLink size={12} />
                                                        <span>打开 Google 验证页面</span>
                                                    </button>
                                                )}
                                            </div>
                                        );
                                    })()}

                                    {usage?.windows?.length > 0 && (() => {
                                        const display = buildQuotaDisplayModel(usage, sub.oauthProvider);
                                        if (display.mode === 'grouped') {
                                            return (
                                                <div className="space-y-2.5">
                                                    {renderQuotaGroups(display.groups, 'space-y-2.5')}
                                                    {display.credits?.length > 0 && (
                                                        <div className="space-y-1">
                                                            {display.credits.map(c => {
                                                                const hasUsedPct = typeof c.usedPercent === 'number' && Number.isFinite(c.usedPercent);
                                                                const remPct = hasUsedPct
                                                                    ? Math.max(0, Math.min(100, 100 - c.usedPercent))
                                                                    : null;
                                                                const hasRemaining = typeof c.remaining === 'number' && Number.isFinite(c.remaining);
                                                                const hasUsedLimit = typeof c.used === 'number' && Number.isFinite(c.used)
                                                                    && typeof c.limit === 'number' && Number.isFinite(c.limit);
                                                                return (
                                                                    <div
                                                                        key={c.label}
                                                                        className="flex items-center justify-between gap-2 px-2.5 py-1.5 rounded-lg bg-[var(--bg-elevated)] border border-[var(--border-light)] text-[11.5px]"
                                                                    >
                                                                        <span className="font-mono gm-text-2 truncate">{c.label}</span>
                                                                        <span className="font-mono gm-text-1 shrink-0">
                                                                            {hasRemaining && `剩余 ${c.remaining}${c.unit ? ` ${c.unit}` : ''}`}
                                                                            {!hasRemaining && hasUsedLimit && `${c.used.toFixed(2)}/${c.limit.toFixed(2)}${c.unit ? ` ${c.unit}` : ''}`}
                                                                            {!hasRemaining && !hasUsedLimit && hasUsedPct && `剩余 ${remPct.toFixed(1)}%`}
                                                                        </span>
                                                                    </div>
                                                                );
                                                            })}
                                                        </div>
                                                    )}
                                                    {usage.scopeNote && (
                                                        <div className="text-[10.5px] gm-text-3">{usage.scopeNote}</div>
                                                    )}
                                                </div>
                                            );
                                        }

                                        return (
                                            <div className="space-y-2">
                                                {display.flatWindows.map(w => {
                                                    const hasUsedPct = typeof w.usedPercent === 'number' && Number.isFinite(w.usedPercent);
                                                    const remainingPct = hasUsedPct
                                                        ? Math.max(0, Math.min(100, 100 - w.usedPercent))
                                                        : null;
                                                    const hasRemaining = typeof w.remaining === 'number' && Number.isFinite(w.remaining);
                                                    const hasUsedLimit = typeof w.used === 'number' && Number.isFinite(w.used)
                                                        && typeof w.limit === 'number' && Number.isFinite(w.limit);
                                                    return (
                                                        <div key={w.label} className="space-y-1">
                                                            <div className="flex items-center justify-between gap-2 text-[11.5px]">
                                                                <span className="font-mono gm-text-1 truncate">{w.label}</span>
                                                                <span className="font-mono gm-text-2 shrink-0">
                                                                    {hasUsedPct && `剩余 ${remainingPct.toFixed(0)}% · 已用 ${w.usedPercent.toFixed(1)}%`}
                                                                    {hasRemaining && ` 剩余 ${w.remaining} ${w.unit || ''}`}
                                                                    {hasUsedLimit && ` ${w.used.toFixed(2)}/${w.limit.toFixed(2)} ${w.unit || ''}`}
                                                                    {w.resetsAt ? ` · 重置 ${formatResetTime(w.resetsAt)}` : ''}
                                                                </span>
                                                            </div>
                                                            {hasUsedPct && (
                                                                <div className="gm-quota-bar">
                                                                    <span
                                                                        className={`gm-quota-bar-fill ${remainingPct <= 10 ? 'is-crit' : remainingPct <= 25 ? 'is-low' : 'is-normal'}`}
                                                                        style={{ width: `${remainingPct}%` }}
                                                                    />
                                                                </div>
                                                            )}
                                                        </div>
                                                    );
                                                })}
                                                {usage.scopeNote && (
                                                    <div className="text-[10.5px] gm-text-3">{usage.scopeNote}</div>
                                                )}
                                            </div>
                                        );
                                    })()}
                                </div>
                            </div>
                        );
                    })}
                </div>
            )}

            {/* 新增/编辑订阅弹窗 */}
            {modalOpen && renderInBody(
                <div className="gm-overlay" role="dialog" aria-modal="true" aria-label={editingId ? '编辑 AI 订阅' : '添加 AI 订阅'}>
                    <div className="gm-panel w-full max-w-lg p-5 space-y-4 max-h-[90vh] overflow-y-auto">
                        <div className="flex items-center justify-between">
                            <h3 className="text-[15px] font-semibold gm-text-1">
                                {editingId ? '编辑 AI 订阅' : '添加 AI 订阅'}
                            </h3>
                            <button type="button" onClick={() => setModalOpen(false)} className="gm-btn gm-btn-ghost p-1" aria-label="关闭">
                                <X size={16} />
                            </button>
                        </div>

                        <form onSubmit={handleSave} className="space-y-3">
                            <div className="grid grid-cols-2 gap-3">
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">订阅名称 *</label>
                                    <input
                                        type="text"
                                        className="gm-input w-full"
                                        value={form.name}
                                        onChange={(e) => setForm(prev => ({ ...prev, name: e.target.value }))}
                                        placeholder="例如：Claude Max 主号"
                                        required
                                    />
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">服务商 *</label>
                                    <input
                                        type="text"
                                        className="gm-input w-full"
                                        value={form.provider}
                                        onChange={(e) => setForm(prev => ({ ...prev, provider: e.target.value }))}
                                        placeholder="OpenAI / Claude / Cursor / Gemini"
                                        required
                                    />
                                </div>
                            </div>

                            <div className="grid grid-cols-3 gap-3">
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">套餐</label>
                                    <input
                                        type="text"
                                        className="gm-input w-full"
                                        value={form.plan}
                                        onChange={(e) => setForm(prev => ({ ...prev, plan: e.target.value }))}
                                        placeholder="Plus / Pro / Max"
                                    />
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">账号邮箱</label>
                                    <input
                                        type="text"
                                        className="gm-input w-full"
                                        value={form.accountEmail}
                                        onChange={(e) => setForm(prev => ({ ...prev, accountEmail: e.target.value }))}
                                    />
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">OAuth 通道</label>
                                    <select
                                        className="gm-input w-full"
                                        value={form.oauthProvider}
                                        onChange={(e) => setForm(prev => ({ ...prev, oauthProvider: e.target.value }))}
                                    >
                                        <option value="">不绑定</option>
                                        {OAUTH_PROVIDERS.map(p => (
                                            <option key={p.id} value={p.id}>{p.label}</option>
                                        ))}
                                    </select>
                                </div>
                            </div>

                            <div className="grid grid-cols-4 gap-2">
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">费用</label>
                                    <input
                                        type="number"
                                        step="0.01"
                                        min="0"
                                        className="gm-input w-full"
                                        value={form.billingAmount}
                                        onChange={(e) => setForm(prev => ({ ...prev, billingAmount: e.target.value }))}
                                    />
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">币种</label>
                                    <select
                                        className="gm-input w-full"
                                        value={form.billingCurrency}
                                        onChange={(e) => setForm(prev => ({ ...prev, billingCurrency: e.target.value }))}
                                    >
                                        <option value="USD">USD</option>
                                        <option value="CNY">CNY</option>
                                    </select>
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">周期</label>
                                    <select
                                        className="gm-input w-full"
                                        value={form.billingCycle}
                                        onChange={(e) => setForm(prev => ({ ...prev, billingCycle: e.target.value }))}
                                    >
                                        <option value="month">月付</option>
                                        <option value="year">年付</option>
                                        <option value="once">一次性</option>
                                    </select>
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">下次续费日</label>
                                    <input
                                        type="date"
                                        min={DATE_INPUT_MIN}
                                        max={DATE_INPUT_MAX}
                                        className="gm-input w-full"
                                        value={form.renewsAt}
                                        onChange={(e) => setForm(prev => ({
                                            ...prev,
                                            renewsAt: clampDateInputValue(e.target.value),
                                        }))}
                                        onBlur={(e) => setForm(prev => ({
                                            ...prev,
                                            renewsAt: finalizeDateInputValue(e.target.value),
                                        }))}
                                    />
                                </div>
                            </div>

                            <div className="grid grid-cols-2 gap-3">
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">关联谷歌账号</label>
                                    <select
                                        className="gm-input w-full"
                                        value={form.googleAccountId}
                                        onChange={(e) => setForm(prev => ({ ...prev, googleAccountId: e.target.value }))}
                                    >
                                        <option value="">不关联</option>
                                        {googleAccounts.map(acc => (
                                            <option key={acc.id} value={acc.id}>{acc.email}</option>
                                        ))}
                                    </select>
                                </div>
                                <div className="space-y-1">
                                    <label className="text-[12px] gm-text-2">关联支付卡</label>
                                    <select
                                        className="gm-input w-full"
                                        value={form.paymentCardId}
                                        onChange={(e) => setForm(prev => ({ ...prev, paymentCardId: e.target.value }))}
                                    >
                                        <option value="">不关联</option>
                                        {paymentCards.map(c => (
                                            <option key={c.id} value={c.id}>{c.name}</option>
                                        ))}
                                    </select>
                                </div>
                            </div>

                            <div className="space-y-1">
                                <label className="text-[12px] gm-text-2">备注</label>
                                <textarea
                                    rows={2}
                                    className="gm-input w-full"
                                    value={form.notes}
                                    onChange={(e) => setForm(prev => ({ ...prev, notes: e.target.value }))}
                                />
                            </div>

                            <div className="flex justify-end gap-2 pt-2">
                                <button type="button" onClick={() => setModalOpen(false)} className="gm-btn gm-btn-ghost">
                                    取消
                                </button>
                                <button type="submit" disabled={saving} className="gm-btn gm-btn-primary">
                                    {saving ? '保存中…' : '保存'}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>,
            )}

            {/* OAuth 授权进度与回调输入弹窗 */}
            {oauthDialog && renderInBody(
                <div className="gm-overlay" role="dialog" aria-modal="true" aria-label="AI OAuth 授权">
                    <div className="gm-panel w-full max-w-md p-5 space-y-4">
                        <div className="flex items-center justify-between">
                            <h3 className="text-[15px] font-semibold gm-text-1">
                                授权 {oauthDialog.sub.name} ({oauthDialog.provider.toUpperCase()})
                            </h3>
                            <button type="button" onClick={handleCancelOAuth} className="gm-btn gm-btn-ghost p-1" aria-label="关闭">
                                <X size={16} />
                            </button>
                        </div>

                        <p className="text-[12.5px] gm-text-2">
                            已在系统浏览器中打开授权页面。
                            {oauthDialog.startInfo.manualCallback
                                ? ' 授权完成后，请将页面显示的 code#state 或完整回调链接粘贴到下方提交。'
                                : ' 完成授权后将自动回传结果；若端口被占用或未跳转，也可手动粘贴回调链接。'}
                        </p>

                        <button
                            type="button"
                            onClick={() => api.openExternalUrl(oauthDialog.startInfo.authorizeUrl)}
                            className="gm-btn gm-btn-ghost gm-btn-sm"
                        >
                            <ExternalLink size={12} />
                            <span>重新打开授权页</span>
                        </button>

                        {oauthDialog.error && (
                            <div className="p-2.5 rounded text-[12px]" style={{ background: 'var(--danger-soft)', color: 'var(--danger)' }}>
                                {oauthDialog.error}
                            </div>
                        )}

                        <form onSubmit={handleCompleteManualOAuth} className="space-y-3">
                            <input
                                type="text"
                                className="gm-input w-full font-mono text-[12px]"
                                value={callbackInput}
                                onChange={(e) => setCallbackInput(e.target.value)}
                                placeholder={
                                    oauthDialog.startInfo.mode === 'code'
                                        ? '粘贴 code#state'
                                        : '可选：粘贴完整回调 URL (http://localhost:...)'
                                }
                            />
                            <div className="flex justify-end gap-2">
                                <button type="button" onClick={handleCancelOAuth} className="gm-btn gm-btn-ghost">
                                    取消授权
                                </button>
                                <button
                                    type="submit"
                                    disabled={completingOauth || !callbackInput.trim()}
                                    className="gm-btn gm-btn-primary"
                                >
                                    {completingOauth ? '验证中…' : '提交回调'}
                                </button>
                            </div>
                        </form>
                    </div>
                </div>,
            )}

            {/* Gemini OAuth 客户端凭据配置弹窗 */}
            {geminiModalOpen && renderInBody(
                <div className="gm-overlay" role="dialog" aria-modal="true" aria-label="配置 Gemini OAuth 凭据">
                    <div className="gm-panel w-full max-w-lg p-5 space-y-4">
                        <div className="flex items-center justify-between">
                            <h3 className="text-[15px] font-semibold gm-text-1">配置 Gemini OAuth 凭据</h3>
                            <button
                                type="button"
                                onClick={() => setGeminiModalOpen(false)}
                                className="gm-btn gm-btn-ghost p-1"
                                aria-label="关闭"
                            >
                                <X size={16} />
                            </button>
                        </div>

                        <div className="rounded-lg p-3 text-[12px] bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-1">
                            <div className="flex items-center justify-between">
                                <span className="gm-text-2">当前状态</span>
                                <span className="font-mono font-semibold" style={{ color: geminiConfig?.configured ? 'var(--success)' : 'var(--warning)' }}>
                                    {geminiConfig?.configured ? `已就绪（${geminiConfig.source}）` : '未配置'}
                                </span>
                            </div>
                            {geminiConfig?.clientIdHint && (
                                <div className="text-[11px] font-mono gm-text-3">
                                    Client ID：{geminiConfig.clientIdHint}
                                    {geminiConfig.hasClientSecret ? ' · 已含 Secret' : ''}
                                </div>
                            )}
                            <p className="text-[11.5px] gm-text-3 pt-1 leading-relaxed">
                                支持内置 Antigravity Cloud Code 通道（获取 5 小时 / 周窗口与分模型额度），也可导入/粘贴自定义 Google OAuth JSON 覆盖（仅保存在本机 SQLite）。更新客户端后如旧令牌报错，先点「断开」再重新授权即可。
                            </p>
                        </div>

                        <form onSubmit={handleSaveGeminiConfig} className="space-y-3">
                            <div className="space-y-1">
                                <div className="flex items-center justify-between">
                                    <label className="text-[12px] gm-text-2">方式一：粘贴或导入 OAuth 客户端 JSON</label>
                                    <button
                                        type="button"
                                        onClick={handleImportGeminiJsonFile}
                                        className="gm-btn gm-btn-ghost gm-btn-sm"
                                    >
                                        <Upload size={12} />
                                        <span>从文件导入 JSON</span>
                                    </button>
                                </div>
                                <textarea
                                    rows={3}
                                    className="gm-input w-full font-mono text-[11.5px]"
                                    value={geminiRawJson}
                                    onChange={(e) => setGeminiRawJson(e.target.value)}
                                    placeholder='{"installed":{"client_id":"...apps.googleusercontent.com","client_secret":"..."}}'
                                />
                            </div>

                            <div className="space-y-2 pt-1 border-t border-[var(--border-light)]">
                                <div className="text-[12px] gm-text-2">方式二：直接填写 Client ID 与 Secret</div>
                                <input
                                    type="text"
                                    className="gm-input w-full font-mono text-[12px]"
                                    value={geminiClientId}
                                    onChange={(e) => setGeminiClientId(e.target.value)}
                                    placeholder="Client ID (xxx.apps.googleusercontent.com)"
                                />
                                <input
                                    type="password"
                                    className="gm-input w-full font-mono text-[12px]"
                                    value={geminiClientSecret}
                                    onChange={(e) => setGeminiClientSecret(e.target.value)}
                                    placeholder="Client Secret（可选，桌面客户端通常需要）"
                                />
                            </div>

                            <div className="flex items-center justify-between gap-2 pt-2">
                                {geminiConfig?.source === '本地设置' ? (
                                    <button
                                        type="button"
                                        onClick={handleClearGeminiConfig}
                                        disabled={savingGeminiCfg}
                                        className="gm-btn gm-btn-ghost text-[var(--danger)]"
                                    >
                                        清除本地配置
                                    </button>
                                ) : (
                                    <span />
                                )}
                                <div className="flex items-center gap-2">
                                    <button
                                        type="button"
                                        onClick={() => setGeminiModalOpen(false)}
                                        className="gm-btn gm-btn-ghost"
                                    >
                                        取消
                                    </button>
                                    <button
                                        type="submit"
                                        disabled={savingGeminiCfg || (!geminiRawJson.trim() && !geminiClientId.trim())}
                                        className="gm-btn gm-btn-primary"
                                    >
                                        {savingGeminiCfg
                                            ? '保存中…'
                                            : geminiPendingSub
                                                ? '保存并开始授权'
                                                : '保存配置'}
                                    </button>
                                </div>
                            </div>
                        </form>
                    </div>
                </div>,
            )}
            </div>
        </>
    );
};

export default AiSubscriptionsView;
