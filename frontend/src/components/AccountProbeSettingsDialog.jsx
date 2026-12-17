import { useEffect, useRef, useState } from 'react';
import { Bot, Loader2, Settings, ShieldCheck, Trash2, X } from 'lucide-react';
import api from '../services/api';
import { DEFAULT_AUTOMATION_SETTINGS } from '../hooks/useBrowserAutomation';
import { renderInBody } from '../utils/portal';

const parseClampedInt = (raw, fallback, min, max) => {
    const text = String(raw ?? '').trim();
    if (text === '') return fallback;
    const num = Number(text);
    if (!Number.isFinite(num)) return fallback;
    return Math.max(min, Math.min(max, Math.round(num)));
};

const AUTO_REFRESH_OPTIONS = [
    { value: 0, label: '关闭（推荐：纯手动触发，零空闲占用）' },
    { value: 12, label: '每 12 小时（仅纯 OAuth 静默慢刷，不启无头浏览器）' },
    { value: 24, label: '每 24 小时（仅纯 OAuth 静默慢刷，不启无头浏览器）' },
    { value: 48, label: '每 48 小时（仅纯 OAuth 静默慢刷，不启无头浏览器）' },
];

/**
 * 账号自动检测全局设置弹窗
 * - 自动同步状态、不覆盖手动状态、独立浏览器打开 OAuth、批量防风控间隔、低频纯 OAuth 静默刷新
 * - 统一查看与配置 Gemini OAuth / Colab OAuth 客户端凭据
 */
const AccountProbeSettingsDialog = ({
    isOpen,
    onSaved,
    onNotify,
    onClose,
}) => {
    const [loading, setLoading] = useState(false);
    const [saving, setSaving] = useState(false);
    const [error, setError] = useState('');

    const [form, setForm] = useState({
        autoSyncStatus: true,
        respectManualStatus: false,
        openOauthInAccountBrowser: true,
        batchDelayMs: 2000,
        autoRefreshHours: 0,
    });

    const [autoForm, setAutoForm] = useState({
        concurrency: DEFAULT_AUTOMATION_SETTINGS.concurrency,
        staggerMs: DEFAULT_AUTOMATION_SETTINGS.staggerMs,
        itemDelayMs: DEFAULT_AUTOMATION_SETTINGS.itemDelayMs,
        humanTimeoutSec: DEFAULT_AUTOMATION_SETTINGS.humanTimeoutSec,
        maxWaitingHuman: DEFAULT_AUTOMATION_SETTINGS.maxWaitingHuman,
        closeBrowserAfterLogin: DEFAULT_AUTOMATION_SETTINGS.closeBrowserAfterLogin,
        enablePreflight: DEFAULT_AUTOMATION_SETTINGS.enablePreflight,
        enableMembershipScan: DEFAULT_AUTOMATION_SETTINGS.enableMembershipScan,
        skipAlreadyLoggedIn: DEFAULT_AUTOMATION_SETTINGS.skipAlreadyLoggedIn,
    });

    const [geminiConfig, setGeminiConfig] = useState(null);
    const [colabConfig, setColabConfig] = useState(null);

    const [editingProvider, setEditingProvider] = useState(null); // 'gemini' | 'colab' | null
    const [oauthRawJson, setOauthRawJson] = useState('');
    const [oauthClientId, setOauthClientId] = useState('');
    const [oauthClientSecret, setOauthClientSecret] = useState('');
    const [savingOauth, setSavingOauth] = useState(false);

    const onCloseRef = useRef(onClose);
    onCloseRef.current = onClose;
    const editingProviderRef = useRef(editingProvider);
    editingProviderRef.current = editingProvider;

    useEffect(() => {
        if (!isOpen) return undefined;
        let cancelled = false;
        setLoading(true);
        setError('');
        setEditingProvider(null);
        Promise.all([
            api.getAccountProbeSettings?.(),
            api.getGeminiOauthConfig?.(),
            api.getColabOauthConfig?.(),
            api.getAutomationSettings?.(),
        ])
            .then(([settingsRes, gemRes, colRes, autoRes]) => {
                if (cancelled) return;
                if (settingsRes?.success && settingsRes.data) {
                    setForm({
                        autoSyncStatus: settingsRes.data.autoSyncStatus !== false,
                        respectManualStatus: Boolean(settingsRes.data.respectManualStatus),
                        openOauthInAccountBrowser: settingsRes.data.openOauthInAccountBrowser !== false,
                        batchDelayMs: Number(settingsRes.data.batchDelayMs) || 2000,
                        autoRefreshHours: Number(settingsRes.data.autoRefreshHours) || 0,
                    });
                }
                if (gemRes?.success) setGeminiConfig(gemRes.data);
                if (colRes?.success) setColabConfig(colRes.data);
                if (autoRes?.success && autoRes.data) {
                    setAutoForm({
                        concurrency: parseClampedInt(autoRes.data.concurrency, DEFAULT_AUTOMATION_SETTINGS.concurrency, 1, 8),
                        staggerMs: parseClampedInt(autoRes.data.staggerMs, DEFAULT_AUTOMATION_SETTINGS.staggerMs, 300, 10000),
                        itemDelayMs: parseClampedInt(autoRes.data.itemDelayMs, DEFAULT_AUTOMATION_SETTINGS.itemDelayMs, 500, 10000),
                        humanTimeoutSec: parseClampedInt(autoRes.data.humanTimeoutSec, DEFAULT_AUTOMATION_SETTINGS.humanTimeoutSec, 0, 3600),
                        maxWaitingHuman: parseClampedInt(autoRes.data.maxWaitingHuman, DEFAULT_AUTOMATION_SETTINGS.maxWaitingHuman, 1, 8),
                        closeBrowserAfterLogin: autoRes.data.closeBrowserAfterLogin ?? DEFAULT_AUTOMATION_SETTINGS.closeBrowserAfterLogin,
                        enablePreflight: autoRes.data.enablePreflight !== false,
                        enableMembershipScan: autoRes.data.enableMembershipScan !== false,
                        skipAlreadyLoggedIn: autoRes.data.skipAlreadyLoggedIn !== false,
                    });
                }
            })
            .finally(() => {
                if (!cancelled) setLoading(false);
            });

        const onKeyDown = (e) => {
            if (e.key === 'Escape') {
                e.preventDefault();
                if (editingProviderRef.current) {
                    setEditingProvider(null);
                    return;
                }
                onCloseRef.current?.();
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => {
            cancelled = true;
            window.removeEventListener('keydown', onKeyDown);
        };
    }, [isOpen]);

    if (!isOpen) return null;

    const handleSaveSettings = async (e) => {
        e.preventDefault();
        setSaving(true);
        setError('');
        try {
            const payload = {
                autoSyncStatus: Boolean(form.autoSyncStatus),
                respectManualStatus: Boolean(form.respectManualStatus),
                openOauthInAccountBrowser: Boolean(form.openOauthInAccountBrowser),
                batchDelayMs: parseClampedInt(form.batchDelayMs, 2000, 500, 10000),
                autoRefreshHours: Number(form.autoRefreshHours) || 0,
            };
            const autoPayload = {
                concurrency: parseClampedInt(autoForm.concurrency, DEFAULT_AUTOMATION_SETTINGS.concurrency, 1, 8),
                staggerMs: parseClampedInt(autoForm.staggerMs, DEFAULT_AUTOMATION_SETTINGS.staggerMs, 300, 10000),
                itemDelayMs: parseClampedInt(autoForm.itemDelayMs, DEFAULT_AUTOMATION_SETTINGS.itemDelayMs, 500, 10000),
                humanTimeoutSec: parseClampedInt(autoForm.humanTimeoutSec, DEFAULT_AUTOMATION_SETTINGS.humanTimeoutSec, 0, 3600),
                maxWaitingHuman: parseClampedInt(autoForm.maxWaitingHuman, DEFAULT_AUTOMATION_SETTINGS.maxWaitingHuman, 1, 8),
                closeBrowserAfterLogin: Boolean(autoForm.closeBrowserAfterLogin),
                enablePreflight: Boolean(autoForm.enablePreflight),
                enableMembershipScan: Boolean(autoForm.enableMembershipScan),
                skipAlreadyLoggedIn: Boolean(autoForm.skipAlreadyLoggedIn),
            };
            const [res, autoRes] = await Promise.all([
                api.saveAccountProbeSettings(payload),
                typeof api.saveAutomationSettings === 'function'
                    ? api.saveAutomationSettings(autoPayload)
                    : Promise.resolve({ success: true }),
            ]);
            const probeSaved = Boolean(res?.success && res.data);
            const autoSaved = autoRes?.success !== false;
            if (probeSaved && autoSaved) {
                onSaved?.({
                    probeSettings: res.data,
                    automationSettings: autoRes?.data || null,
                });
                onNotify?.('已保存账号检测与自动化设置');
                onClose?.();
            } else {
                if (probeSaved || (autoSaved && autoRes?.data)) {
                    onSaved?.({
                        probeSettings: probeSaved ? res.data : null,
                        automationSettings: autoSaved ? (autoRes?.data || null) : null,
                    });
                }
                setError(
                    !probeSaved && !autoSaved
                        ? (res?.message || autoRes?.message || '保存设置失败')
                        : !probeSaved
                            ? `检测设置保存失败（自动化设置已保存）：${res?.message || '未知错误'}`
                            : `自动化设置保存失败（检测设置已保存）：${autoRes?.message || '未知错误'}`,
                );
            }
        } finally {
            setSaving(false);
        }
    };

    const openOauthEditor = (provider) => {
        setEditingProvider(provider);
        setOauthRawJson('');
        setOauthClientId('');
        setOauthClientSecret('');
        setError('');
    };

    const handleSaveOauthCreds = async (e) => {
        if (e?.preventDefault) e.preventDefault();
        if (!editingProvider || savingOauth || (!oauthRawJson.trim() && !oauthClientId.trim())) return;
        setSavingOauth(true);
        setError('');
        try {
            const hasRawJson = Boolean(oauthRawJson.trim());
            const input = {
                rawJson: hasRawJson ? oauthRawJson.trim() : null,
                clientId: hasRawJson ? null : (oauthClientId.trim() || null),
                // 手动填写模式显式透传空串 ""，确保切换为无 Secret 的公开客户端时清除旧 Secret
                clientSecret: hasRawJson ? null : oauthClientSecret.trim(),
            };
            const res = editingProvider === 'colab'
                ? await api.saveColabOauthConfig(input)
                : await api.saveGeminiOauthConfig(input);
            if (res?.success && res.data) {
                if (editingProvider === 'colab') setColabConfig(res.data);
                else setGeminiConfig(res.data);
                setEditingProvider(null);
                onNotify?.(`已保存 ${editingProvider === 'colab' ? 'Colab' : 'Gemini'} OAuth 客户端配置`);
            } else {
                setError(res?.message || '保存 OAuth 凭据失败');
            }
        } finally {
            setSavingOauth(false);
        }
    };

    const handleClearOauthCreds = async (provider) => {
        setSavingOauth(true);
        setError('');
        try {
            const res = provider === 'colab'
                ? await api.saveColabOauthConfig({ clear: true })
                : await api.saveGeminiOauthConfig({ clear: true });
            if (res?.success && res.data) {
                if (provider === 'colab') setColabConfig(res.data);
                else setGeminiConfig(res.data);
                onNotify?.(`已清除本地 ${provider === 'colab' ? 'Colab' : 'Gemini'} OAuth 覆盖配置`);
            } else {
                setError(res?.message || '清除 OAuth 配置失败');
            }
        } finally {
            setSavingOauth(false);
        }
    };

    return renderInBody(
        <div
            className="gm-overlay"
            role="dialog"
            aria-modal="true"
            aria-label="账号自动检测设置"
            onClick={(e) => {
                if (e.target === e.currentTarget) onClose?.();
            }}
        >
            <div className="gm-modal w-full max-w-[580px] max-h-[88vh] flex flex-col">
                <div className="gm-modal-header">
                    <div className="flex items-center gap-2">
                        <Settings size={16} style={{ color: 'var(--primary)' }} />
                        <h3 className="gm-title text-base">账号自动检测与同步设置</h3>
                    </div>
                    <button
                        type="button"
                        onClick={onClose}
                        className="gm-icon-btn"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭检测设置"
                    >
                        <X size={16} />
                    </button>
                </div>

                <div className="flex flex-col min-h-0 flex-1">
                    <div className="gm-modal-body space-y-4 overflow-y-auto">
                        {loading ? (
                            <div className="py-8 flex items-center justify-center gap-2 text-xs gm-text-3">
                                <Loader2 size={16} className="animate-spin" />
                                <span>加载配置中…</span>
                            </div>
                        ) : (
                            <>
                                {error && (
                                    <div className="p-2.5 rounded-lg text-xs border border-red-500/30 bg-red-500/10 text-red-400">
                                        {error}
                                    </div>
                                )}

                                {/* 同步与防风控设置（独立表单，避免与下方内联 OAuth 凭据输入互相串扰回车提交） */}
                                <form
                                    id="account-probe-settings-form"
                                    onSubmit={handleSaveSettings}
                                    className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-3"
                                >
                                    <div className="text-xs font-semibold flex items-center gap-1.5">
                                        <ShieldCheck size={14} style={{ color: 'var(--primary)' }} />
                                        <span>状态同步与防风控策略</span>
                                    </div>

                                    <label className="flex items-start gap-2.5 cursor-pointer">
                                        <input
                                            type="checkbox"
                                            checked={form.autoSyncStatus}
                                            onChange={(e) => setForm(prev => ({ ...prev, autoSyncStatus: e.target.checked }))}
                                            className="gm-checkbox mt-0.5"
                                        />
                                        <span className="text-xs">
                                            <span className="font-medium block">自动同步识别的四档权益到「状态」列</span>
                                            <span className="text-[11px] gm-text-3">
                                                检测出普通 / Pro / Ultra Lite / Ultra 后自动更新账号状态并写入变更历史（同步联动 AI 订阅刷新）
                                            </span>
                                        </span>
                                    </label>

                                    <label className="flex items-start gap-2.5 cursor-pointer">
                                        <input
                                            type="checkbox"
                                            checked={form.respectManualStatus}
                                            disabled={!form.autoSyncStatus}
                                            onChange={(e) => setForm(prev => ({ ...prev, respectManualStatus: e.target.checked }))}
                                            className="gm-checkbox mt-0.5"
                                        />
                                        <span className={`text-xs ${!form.autoSyncStatus ? 'opacity-50' : ''}`}>
                                            <span className="font-medium block">不覆盖手动修改过或已锁定的账号状态</span>
                                            <span className="text-[11px] gm-text-3">
                                                开启后，手动点过状态切换的账号仅记录识别结果并在弹窗中提供「一键应用」
                                            </span>
                                        </span>
                                    </label>

                                    <label className="flex items-start gap-2.5 cursor-pointer">
                                        <input
                                            type="checkbox"
                                            checked={form.openOauthInAccountBrowser}
                                            onChange={(e) => setForm(prev => ({ ...prev, openOauthInAccountBrowser: e.target.checked }))}
                                            className="gm-checkbox mt-0.5"
                                        />
                                        <span className="text-xs">
                                            <span className="font-medium block">账号 OAuth 授权页优先在对应「独立浏览器」打开</span>
                                            <span className="text-[11px] gm-text-3">
                                                直接复用该账号独立的 Chrome / Edge 登录态并预填邮箱，免去在默认浏览器反复切换账号
                                            </span>
                                        </span>
                                    </label>

                                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-3 pt-1">
                                        <label className="block space-y-1">
                                            <span className="text-xs font-medium">批量防风控基础间隔（毫秒）</span>
                                            <input
                                                type="number"
                                                min={500}
                                                max={10000}
                                                step={250}
                                                value={form.batchDelayMs}
                                                onChange={(e) => setForm(prev => ({
                                                    ...prev,
                                                    batchDelayMs: e.target.value === '' ? '' : e.target.value,
                                                }))}
                                                className="gm-input w-full text-xs font-mono"
                                            />
                                            <span className="text-[10.5px] gm-text-3 block">
                                                默认 2000ms，批量串行时自动叠加 ±25% 随机抖动
                                            </span>
                                        </label>

                                        <label className="block space-y-1">
                                            <span className="text-xs font-medium">低频纯 OAuth 静默自动刷新</span>
                                            <select
                                                value={form.autoRefreshHours}
                                                onChange={(e) => setForm(prev => ({ ...prev, autoRefreshHours: Number(e.target.value) }))}
                                                className="gm-input w-full text-xs"
                                            >
                                                {AUTO_REFRESH_OPTIONS.map(opt => (
                                                    <option key={opt.value} value={opt.value}>{opt.label}</option>
                                                ))}
                                            </select>
                                            <span className="text-[10.5px] gm-text-3 block">
                                                严格仅刷已授权 OAuth，绝不自动拉起无头浏览器
                                            </span>
                                        </label>
                                    </div>

                                    {/* 浏览器自动化默认配置 */}
                                    <div className="pt-3 mt-1 border-t border-[var(--border-light)] space-y-3">
                                        <div className="text-xs font-semibold flex items-center gap-1.5">
                                            <Bot size={14} style={{ color: 'var(--primary)' }} />
                                            <span>浏览器自动化默认配置</span>
                                        </div>

                                        <div className="grid grid-cols-1 sm:grid-cols-3 gap-2.5">
                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">默认并发窗口数</span>
                                                <input
                                                    type="number"
                                                    min={1}
                                                    max={8}
                                                    step={1}
                                                    value={autoForm.concurrency}
                                                    onChange={(e) => setAutoForm(prev => ({
                                                        ...prev,
                                                        concurrency: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">范围 1~8（建议 2~4）</span>
                                            </label>

                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">错峰启动延迟（ms）</span>
                                                <input
                                                    type="number"
                                                    min={300}
                                                    max={10000}
                                                    step={100}
                                                    value={autoForm.staggerMs}
                                                    onChange={(e) => setAutoForm(prev => ({
                                                        ...prev,
                                                        staggerMs: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">300 ~ 10000 ms，并发窗口依次错峰拉起</span>
                                            </label>

                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">人机等待超时（秒）</span>
                                                <input
                                                    type="number"
                                                    min={0}
                                                    max={3600}
                                                    step={30}
                                                    value={autoForm.humanTimeoutSec}
                                                    onChange={(e) => setAutoForm(prev => ({
                                                        ...prev,
                                                        humanTimeoutSec: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">填 0 表示无限等待人工</span>
                                            </label>
                                        </div>

                                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">单号间隔延迟（ms）</span>
                                                <input
                                                    type="number"
                                                    min={500}
                                                    max={10000}
                                                    step={100}
                                                    value={autoForm.itemDelayMs}
                                                    onChange={(e) => setAutoForm(prev => ({
                                                        ...prev,
                                                        itemDelayMs: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">500 ~ 10000 ms，同槽位切换账号防风控缓冲</span>
                                            </label>

                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">待人工队列上限</span>
                                                <input
                                                    type="number"
                                                    min={1}
                                                    max={8}
                                                    step={1}
                                                    value={autoForm.maxWaitingHuman}
                                                    onChange={(e) => setAutoForm(prev => ({
                                                        ...prev,
                                                        maxWaitingHuman: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">范围 1~8，同时挂起等待人工验证的窗口上限</span>
                                            </label>
                                        </div>

                                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                                            <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={autoForm.closeBrowserAfterLogin}
                                                    onChange={(e) => setAutoForm(prev => ({ ...prev, closeBrowserAfterLogin: e.target.checked }))}
                                                    className="gm-checkbox mt-0.5"
                                                />
                                                <span>
                                                    <span className="font-medium block">登录后自动关闭窗口</span>
                                                    <span className="text-[10.5px] gm-text-3">完成单号任务后退出浏览器释放内存</span>
                                                </span>
                                            </label>

                                            <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={autoForm.skipAlreadyLoggedIn}
                                                    onChange={(e) => setAutoForm(prev => ({ ...prev, skipAlreadyLoggedIn: e.target.checked }))}
                                                    className="gm-checkbox mt-0.5"
                                                />
                                                <span>
                                                    <span className="font-medium block">跳过已登录账号</span>
                                                    <span className="text-[10.5px] gm-text-3">自动复用有效登录态，跳过重复登录</span>
                                                </span>
                                            </label>

                                            <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={autoForm.enablePreflight}
                                                    onChange={(e) => setAutoForm(prev => ({ ...prev, enablePreflight: e.target.checked }))}
                                                    className="gm-checkbox mt-0.5"
                                                />
                                                <span>
                                                    <span className="font-medium block">启用 1-Token 推理验封</span>
                                                    <span className="text-[10.5px] gm-text-3">发起极小推理探测确认反重力静默封禁</span>
                                                </span>
                                            </label>

                                            <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={autoForm.enableMembershipScan}
                                                    onChange={(e) => setAutoForm(prev => ({ ...prev, enableMembershipScan: e.target.checked }))}
                                                    className="gm-checkbox mt-0.5"
                                                />
                                                <span>
                                                    <span className="font-medium block">启用 Google One / 家庭组扫描</span>
                                                    <span className="text-[10.5px] gm-text-3">同步识别家庭组角色、成员数与订阅方案</span>
                                                </span>
                                            </label>
                                        </div>
                                    </div>
                                </form>

                                {/* OAuth 客户端凭据配置 */}
                                <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                                    <div className="text-xs font-semibold">OAuth 客户端凭据（与 AI 订阅共享）</div>

                                    {[
                                        { id: 'gemini', title: 'Google / 反重力 (Cloud Code)', cfg: geminiConfig },
                                        { id: 'colab', title: 'Google Colab (VS Code 同款接口)', cfg: colabConfig },
                                    ].map(item => (
                                        <div
                                            key={item.id}
                                            className="p-2.5 rounded-lg border border-[var(--border-light)] bg-[var(--bg-surface)] flex items-center justify-between gap-2 flex-wrap"
                                        >
                                            <div className="min-w-0">
                                                <div className="text-xs font-medium flex items-center gap-2">
                                                    <span>{item.title}</span>
                                                    <span
                                                        className="text-[11px] font-mono"
                                                        style={{ color: item.cfg?.configured ? 'var(--green)' : 'var(--orange)' }}
                                                    >
                                                        {item.cfg?.configured ? `已就绪（${item.cfg.source}）` : '未配置'}
                                                    </span>
                                                </div>
                                                {item.cfg?.clientIdHint && (
                                                    <div className="text-[10.5px] gm-text-3 font-mono mt-0.5">
                                                        Client ID：{item.cfg.clientIdHint}{item.cfg.hasClientSecret ? ' · 含 Secret' : ''}
                                                    </div>
                                                )}
                                            </div>
                                            <div className="flex items-center gap-1.5">
                                                <button
                                                    type="button"
                                                    onClick={() => openOauthEditor(item.id)}
                                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                                >
                                                    {item.cfg?.configured ? '修改凭据' : '配置凭据'}
                                                </button>
                                                {item.cfg?.source === '本地设置' && (
                                                    <button
                                                        type="button"
                                                        disabled={savingOauth}
                                                        onClick={() => handleClearOauthCreds(item.id)}
                                                        className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                                        title="清除本地覆盖配置"
                                                    >
                                                        <Trash2 size={12} />
                                                    </button>
                                                )}
                                            </div>
                                        </div>
                                    ))}

                                    {editingProvider && (
                                        <form
                                            onSubmit={handleSaveOauthCreds}
                                            className="p-3 rounded-lg border border-[color:var(--primary)]/35 bg-[var(--bg-surface)] space-y-2"
                                        >
                                            <div className="text-xs font-medium">
                                                配置 {editingProvider === 'colab' ? 'Colab' : 'Gemini / 反重力'} OAuth 凭据
                                            </div>
                                            <textarea
                                                rows={3}
                                                value={oauthRawJson}
                                                onChange={(e) => setOauthRawJson(e.target.value)}
                                                placeholder='可直接粘贴 Google OAuth JSON（含 client_id / client_secret）'
                                                className="gm-input w-full text-xs font-mono"
                                            />
                                            <div className="grid grid-cols-1 sm:grid-cols-2 gap-2">
                                                <input
                                                    type="text"
                                                    value={oauthClientId}
                                                    onChange={(e) => setOauthClientId(e.target.value)}
                                                    placeholder="或手动填写 Client ID"
                                                    className="gm-input text-xs font-mono"
                                                />
                                                <input
                                                    type="password"
                                                    value={oauthClientSecret}
                                                    onChange={(e) => setOauthClientSecret(e.target.value)}
                                                    placeholder="Client Secret（可选）"
                                                    className="gm-input text-xs font-mono"
                                                />
                                            </div>
                                            <div className="flex items-center justify-end gap-2">
                                                <button
                                                    type="button"
                                                    onClick={() => setEditingProvider(null)}
                                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                                >
                                                    取消
                                                </button>
                                                <button
                                                    type="submit"
                                                    disabled={savingOauth || (!oauthRawJson.trim() && !oauthClientId.trim())}
                                                    className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                                >
                                                    {savingOauth ? '保存中…' : '保存凭据'}
                                                </button>
                                            </div>
                                        </form>
                                    )}
                                </div>
                            </>
                        )}
                    </div>

                    <div className="gm-modal-footer">
                        <button
                            type="button"
                            onClick={onClose}
                            className="gm-btn gm-btn-secondary text-xs"
                        >
                            取消
                        </button>
                        <button
                            type="submit"
                            form="account-probe-settings-form"
                            disabled={loading || saving}
                            className="gm-btn gm-btn-primary text-xs"
                        >
                            {saving ? '保存中…' : '保存设置'}
                        </button>
                    </div>
                </div>
            </div>
        </div>,
    );
};

export default AccountProbeSettingsDialog;
