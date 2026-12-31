import { useEffect, useRef, useState } from 'react';
import { Bot, FolderDown, Globe, Loader2, Settings, ShieldCheck, Trash2, Wifi, X } from 'lucide-react';
import api from '../services/api';
import { DEFAULT_AUTOMATION_SETTINGS } from '../hooks/useBrowserAutomation';
import { renderInBody } from '../utils/portal';

const DEFAULT_PROTOCOL_SETTINGS = {
    proxyUrl: '',
    enabled: true,
    fallbackToBrowser: true,
    concurrency: 6,
    requestTimeoutSec: 20,
    firefoxProfileRoot: '',
};

const ALLOWED_PROXY_PROTOCOLS = new Set(['http:', 'https:', 'socks5:', 'socks5h:']);

const validateProtocolProxyUrl = (raw) => {
    const text = String(raw ?? '').trim();
    if (!text) return '';
    if (/[\s\u0000-\u001F\u007F]/.test(text)) {
        return '协议代理地址格式无效：不能包含空白或控制字符';
    }
    const normalized = text.includes('://') ? text : `http://${text}`;
    let parsed;
    try {
        parsed = new URL(normalized);
    } catch {
        return '协议代理地址格式无效，请输入合法的 http / https / socks5 / socks5h 地址';
    }
    if (!ALLOWED_PROXY_PROTOCOLS.has(parsed.protocol.toLowerCase())) {
        return '协议代理地址仅支持 http://、https://、socks5:// 或 socks5h://';
    }
    if (!parsed.hostname) {
        return '协议代理地址缺少有效主机名（host）';
    }
    return '';
};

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
    onSettingsSaved,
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

    const [protocolForm, setProtocolForm] = useState({ ...DEFAULT_PROTOCOL_SETTINGS });
    const [testingProxy, setTestingProxy] = useState(false);
    const [proxyTestResult, setProxyTestResult] = useState(null);
    const [syncingFirefox, setSyncingFirefox] = useState(false);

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

    const notifySettingsSaved = (payload) => {
        onSaved?.(payload);
        onSettingsSaved?.(payload);
    };

    useEffect(() => {
        if (!isOpen) return undefined;
        let cancelled = false;
        setLoading(true);
        setError('');
        setEditingProvider(null);
        setProxyTestResult(null);
        setTestingProxy(false);
        setSyncingFirefox(false);
        Promise.all([
            api.getAccountProbeSettings?.(),
            api.getGeminiOauthConfig?.(),
            api.getColabOauthConfig?.(),
            api.getAutomationSettings?.(),
            api.getProtocolSettings?.(),
        ])
            .then(([settingsRes, gemRes, colRes, autoRes, protoRes]) => {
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
                        enableMembershipScan: autoRes.data.enableMembershipScan === true,
                        skipAlreadyLoggedIn: autoRes.data.skipAlreadyLoggedIn !== false,
                    });
                }
                if (protoRes?.success && protoRes.data) {
                    setProtocolForm({
                        proxyUrl: String(protoRes.data.proxyUrl ?? ''),
                        enabled: protoRes.data.enabled !== false,
                        fallbackToBrowser: protoRes.data.fallbackToBrowser !== false,
                        concurrency: parseClampedInt(protoRes.data.concurrency, DEFAULT_PROTOCOL_SETTINGS.concurrency, 1, 20),
                        requestTimeoutSec: parseClampedInt(protoRes.data.requestTimeoutSec, DEFAULT_PROTOCOL_SETTINGS.requestTimeoutSec, 5, 60),
                        firefoxProfileRoot: String(protoRes.data.firefoxProfileRoot ?? ''),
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
        setError('');
        const trimmedProxyUrl = String(protocolForm.proxyUrl ?? '').trim();
        const proxyValidationError = validateProtocolProxyUrl(trimmedProxyUrl);
        if (proxyValidationError) {
            setError(proxyValidationError);
            onNotify?.(proxyValidationError, 'error');
            return;
        }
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
        const protocolPayload = {
            // 清空后显式传 '' 以清除旧代理 / 旧目录配置
            proxyUrl: trimmedProxyUrl,
            enabled: Boolean(protocolForm.enabled),
            fallbackToBrowser: Boolean(protocolForm.fallbackToBrowser),
            concurrency: parseClampedInt(protocolForm.concurrency, DEFAULT_PROTOCOL_SETTINGS.concurrency, 1, 20),
            requestTimeoutSec: parseClampedInt(protocolForm.requestTimeoutSec, DEFAULT_PROTOCOL_SETTINGS.requestTimeoutSec, 5, 60),
            firefoxProfileRoot: String(protocolForm.firefoxProfileRoot ?? '').trim(),
        };
        // 将夹紧后的合法数值同步回显到表单再提交
        setForm(prev => ({
            ...prev,
            batchDelayMs: payload.batchDelayMs,
            autoRefreshHours: payload.autoRefreshHours,
        }));
        setAutoForm(prev => ({
            ...prev,
            concurrency: autoPayload.concurrency,
            staggerMs: autoPayload.staggerMs,
            itemDelayMs: autoPayload.itemDelayMs,
            humanTimeoutSec: autoPayload.humanTimeoutSec,
            maxWaitingHuman: autoPayload.maxWaitingHuman,
        }));
        setProtocolForm(prev => ({
            ...prev,
            proxyUrl: protocolPayload.proxyUrl,
            concurrency: protocolPayload.concurrency,
            requestTimeoutSec: protocolPayload.requestTimeoutSec,
            firefoxProfileRoot: protocolPayload.firefoxProfileRoot,
        }));

        setSaving(true);
        try {
            // 先串行校验并保存协议与代理设置，失败时立即中止，杜绝代理报错导致其他两组脏写入
            const protoRes = typeof api.saveProtocolSettings === 'function'
                ? await api.saveProtocolSettings(protocolPayload)
                : { success: true };
            if (protoRes?.success === false) {
                const msg = `保存失败 — 协议与代理设置：${protoRes?.message || '未知错误'}`;
                setError(msg);
                onNotify?.(msg, 'error');
                return;
            }
            const [res, autoRes] = await Promise.all([
                api.saveAccountProbeSettings(payload),
                typeof api.saveAutomationSettings === 'function'
                    ? api.saveAutomationSettings(autoPayload)
                    : Promise.resolve({ success: true }),
            ]);
            const probeSaved = Boolean(res?.success && res.data);
            const autoSaved = autoRes?.success !== false;
            const protoSaved = protoRes?.success !== false;
            if (probeSaved && autoSaved && protoSaved) {
                notifySettingsSaved({
                    probeSettings: res.data,
                    automationSettings: autoRes?.data || null,
                    protocolSettings: protoRes?.data || null,
                });
                onNotify?.('已保存账号检测、自动化与协议设置');
                onClose?.();
            } else {
                if (probeSaved || (autoSaved && autoRes?.data) || (protoSaved && protoRes?.data)) {
                    notifySettingsSaved({
                        probeSettings: probeSaved ? res.data : null,
                        automationSettings: autoSaved ? (autoRes?.data || null) : null,
                        protocolSettings: protoSaved ? (protoRes?.data || null) : null,
                    });
                }
                const failedParts = [];
                if (!probeSaved) failedParts.push(`检测设置：${res?.message || '未知错误'}`);
                if (!autoSaved) failedParts.push(`自动化设置：${autoRes?.message || '未知错误'}`);
                if (!protoSaved) failedParts.push(`协议与代理设置：${protoRes?.message || '未知错误'}`);
                const savedParts = [];
                if (probeSaved) savedParts.push('检测设置');
                if (autoSaved) savedParts.push('自动化设置');
                if (protoSaved) savedParts.push('协议设置');
                const savedHint = savedParts.length > 0 ? `（已保存：${savedParts.join('、')}）` : '';
                setError(`保存失败${savedHint} — ${failedParts.join('；')}`);
            }
        } finally {
            setSaving(false);
        }
    };

    const handleTestProtocolProxy = async () => {
        if (testingProxy || typeof api.testProtocolProxy !== 'function') return;
        setTestingProxy(true);
        setProxyTestResult(null);
        try {
            const rawProxy = String(protocolForm.proxyUrl ?? '').trim();
            const res = await api.testProtocolProxy(rawProxy);
            if (res?.success && res.data) {
                setProxyTestResult({
                    ok: Boolean(res.data.ok),
                    statusCode: res.data.statusCode ?? null,
                    elapsedMs: Number(res.data.elapsedMs ?? 0),
                    message: String(res.data.message || ''),
                });
            } else {
                setProxyTestResult({
                    ok: false,
                    statusCode: null,
                    elapsedMs: 0,
                    message: res?.message || '测试代理连通失败',
                });
            }
        } catch (err) {
            setProxyTestResult({
                ok: false,
                statusCode: null,
                elapsedMs: 0,
                message: err instanceof Error ? err.message : String(err || '测试代理连通失败'),
            });
        } finally {
            setTestingProxy(false);
        }
    };

    const handleSyncFirefoxCookies = async () => {
        if (syncingFirefox || typeof api.syncFirefoxProfileCookies !== 'function') return;
        setSyncingFirefox(true);
        setError('');
        try {
            const rootDir = String(protocolForm.firefoxProfileRoot ?? '').trim() || null;
            const res = await api.syncFirefoxProfileCookies(rootDir);
            if (res?.success && res.data) {
                const { scanned = 0, matched = 0, imported = 0, kept = 0, failed = 0, details = [] } = res.data;
                const summary = `Firefox / Camoufox Cookie 导入完成：扫描 ${scanned} 个目录，匹配 ${matched} 个，成功导入 ${imported} 个${kept > 0 ? `，未导入并保留原会话 ${kept} 个` : ''}${failed > 0 ? `，失败 ${failed} 个` : ''}`;
                onNotify?.(summary, failed + kept > 0 && imported === 0 ? 'error' : 'success');
                if (kept > 0) {
                    setError(details.filter((line) => line.startsWith('[保留原会话]')).join('；')
                        || `${kept} 个账号的新 Cookie 未通过归属核验，已保留原有会话`);
                }
                if (imported > 0) {
                    notifySettingsSaved({ cookiesSynced: res.data });
                }
            } else {
                const msg = res?.message || '批量导入 Firefox Cookie 失败';
                setError(msg);
                onNotify?.(msg, 'error');
            }
        } catch (err) {
            const msg = err instanceof Error ? err.message : String(err || '批量导入 Firefox Cookie 失败');
            setError(msg);
            onNotify?.(msg, 'error');
        } finally {
            setSyncingFirefox(false);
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
                                    noValidate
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
                                                    <span className="font-medium block">通过协议更新 Google One 订阅与家庭组</span>
                                                    <span className="text-[10.5px] gm-text-3">仅更新订阅资料与家庭组，会员等级只使用已有反重力 OAuth</span>
                                                </span>
                                            </label>
                                        </div>
                                    </div>

                                    {/* Google 协议与代理配置 */}
                                    <div className="pt-3 mt-1 border-t border-[var(--border-light)] space-y-3">
                                        <div className="text-xs font-semibold flex items-center gap-1.5">
                                            <Globe size={14} style={{ color: 'var(--primary)' }} />
                                            <span>Google 协议与代理配置</span>
                                        </div>

                                        <label className="flex items-start gap-2.5 cursor-pointer">
                                            <input
                                                type="checkbox"
                                                checked={protocolForm.enabled}
                                                onChange={(e) => setProtocolForm(prev => ({ ...prev, enabled: e.target.checked }))}
                                                className="gm-checkbox mt-0.5"
                                            />
                                            <span className="text-xs">
                                                <span className="font-medium block">启用纯 HTTP 协议引擎</span>
                                                <span className="text-[11px] gm-text-3">
                                                    优先使用纯协议完成会话核验、Colab、Flow 积分与可选的订阅与家庭组查询，大幅减少启动浏览器
                                                </span>
                                            </span>
                                        </label>

                                        <label className="flex items-start gap-2.5 cursor-pointer">
                                            <input
                                                type="checkbox"
                                                checked={protocolForm.fallbackToBrowser}
                                                disabled={!protocolForm.enabled}
                                                onChange={(e) => setProtocolForm(prev => ({ ...prev, fallbackToBrowser: e.target.checked }))}
                                                className="gm-checkbox mt-0.5"
                                            />
                                            <span className={`text-xs ${!protocolForm.enabled ? 'opacity-50' : ''}`}>
                                                <span className="font-medium block">允许 Colab 在协议会话失效时回退浏览器</span>
                                                <span className="text-[11px] gm-text-3">
                                                    一键全检时仅 Colab 按需回退浏览器；会员等级不启动浏览器，只使用已有反重力 OAuth
                                                </span>
                                            </span>
                                        </label>

                                        <div className="space-y-1">
                                            <span className="text-xs font-medium block">协议代理地址</span>
                                            <div className="flex items-center gap-2">
                                                <input
                                                    type="text"
                                                    value={protocolForm.proxyUrl}
                                                    onChange={(e) => {
                                                        setProtocolForm(prev => ({ ...prev, proxyUrl: e.target.value }));
                                                        if (proxyTestResult) setProxyTestResult(null);
                                                    }}
                                                    placeholder="http://127.0.0.1:7890 或 socks5h://user:pass@host:port（留空直连）"
                                                    className="gm-input flex-1 text-xs font-mono"
                                                />
                                                <button
                                                    type="button"
                                                    disabled={testingProxy || saving}
                                                    onClick={handleTestProtocolProxy}
                                                    className="gm-btn gm-btn-secondary text-xs py-1.5 px-2.5 shrink-0"
                                                >
                                                    {testingProxy ? <Loader2 size={12} className="animate-spin" /> : <Wifi size={12} />}
                                                    <span>{testingProxy ? '测试中…' : '测试连通'}</span>
                                                </button>
                                            </div>
                                            {proxyTestResult && (
                                                <div
                                                    className={`text-[11px] px-2.5 py-1.5 rounded-lg border ${
                                                        proxyTestResult.ok
                                                            ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-400'
                                                            : 'border-red-500/30 bg-red-500/10 text-red-400'
                                                    }`}
                                                >
                                                    {proxyTestResult.ok
                                                        ? `连通成功${proxyTestResult.statusCode ? ` · HTTP ${proxyTestResult.statusCode}` : ''}${proxyTestResult.elapsedMs > 0 ? ` · ${proxyTestResult.elapsedMs}ms` : ''}${proxyTestResult.message ? `（${proxyTestResult.message}）` : ''}`
                                                        : `连通失败：${proxyTestResult.message || '无法访问目标节点'}`}
                                                </div>
                                            )}
                                        </div>

                                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">纯协议并发数</span>
                                                <input
                                                    type="number"
                                                    min={1}
                                                    max={20}
                                                    step={1}
                                                    value={protocolForm.concurrency}
                                                    onChange={(e) => setProtocolForm(prev => ({
                                                        ...prev,
                                                        concurrency: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">范围 1~20（默认 6）</span>
                                            </label>

                                            <label className="block space-y-1">
                                                <span className="text-xs font-medium">单请求超时（秒）</span>
                                                <input
                                                    type="number"
                                                    min={5}
                                                    max={60}
                                                    step={1}
                                                    value={protocolForm.requestTimeoutSec}
                                                    onChange={(e) => setProtocolForm(prev => ({
                                                        ...prev,
                                                        requestTimeoutSec: e.target.value === '' ? '' : e.target.value,
                                                    }))}
                                                    className="gm-input w-full text-xs font-mono"
                                                />
                                                <span className="text-[10.5px] gm-text-3 block">范围 5~60 秒（默认 20 秒）</span>
                                            </label>
                                        </div>

                                        <div className="space-y-1">
                                            <span className="text-xs font-medium block">Camoufox / Firefox 配置根目录（可选）</span>
                                            <div className="flex items-center gap-2">
                                                <input
                                                    type="text"
                                                    value={protocolForm.firefoxProfileRoot}
                                                    onChange={(e) => setProtocolForm(prev => ({ ...prev, firefoxProfileRoot: e.target.value }))}
                                                    placeholder="留空自动探测常见配置目录，或填入含 cookies.sqlite 子目录的根路径"
                                                    className="gm-input flex-1 text-xs font-mono"
                                                />
                                                <button
                                                    type="button"
                                                    disabled={syncingFirefox || saving}
                                                    onClick={handleSyncFirefoxCookies}
                                                    className="gm-btn gm-btn-secondary text-xs py-1.5 px-2.5 shrink-0"
                                                >
                                                    {syncingFirefox ? <Loader2 size={12} className="animate-spin" /> : <FolderDown size={12} />}
                                                    <span>{syncingFirefox ? '导入中…' : '从目录批量导入 Cookie'}</span>
                                                </button>
                                            </div>
                                            <span className="text-[10.5px] gm-text-3 block">
                                                扫描配置目录下的 Firefox / Camoufox 会话数据库，按邮箱自动匹配并写入账号 Cookie 库
                                            </span>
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
