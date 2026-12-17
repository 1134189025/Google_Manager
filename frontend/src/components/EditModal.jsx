import React, { useEffect, useMemo, useRef, useState } from 'react';
import { X, Plus, FolderOpen, Eraser, RotateCcw, Loader2, KeyRound } from 'lucide-react';
import api from '../services/api';
import { extractPhoneAndSmsUrl, normalizeSmsUrlInput } from '../utils/smsUtils';
import { normalizePhoneNumber } from '../utils/phoneUtils';
import { ACCOUNT_STATUS_OPTIONS, normalizeAccountStatus } from '../utils/accountStatus';
import {
    describeClearCacheResult,
    describeResetProfilesResult,
    hasResetProfilesIssue,
    toNonNegativeInt,
} from '../utils/browserUtils';
import { confirmDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';
import {
    getCategoryColorMeta,
    joinMultiValueLines,
    splitDelimitedGroupNames,
} from '../utils/multiValueField';

const textareaClassName = 'gm-input resize-y min-h-[100px] leading-6';
const inputClassName = 'gm-input';

const BROWSER_STATUS_META = {
    loading: { label: '读取中…', color: 'var(--text-3)' },
    none: { label: '未创建', color: 'var(--text-3)' },
    created: { label: '已创建', color: 'var(--text)' },
    running: { label: '运行中', color: 'var(--accent)' },
};

const VALID_BROWSER_STATUSES = new Set(['none', 'created', 'running']);

const EditModal = ({
    account,
    accountCategories = [],
    onCreateCategory,
    onClose,
    onSubmit,
    onNotify,
    onBrowserStateChanged,
    onOpenRotateSecurity,
    isAutomating = false,
}) => {
    const phoneRef = useRef(null);
    const smsUrlRef = useRef(null);
    const passwordRef = useRef(null);
    const secretRef = useRef(null);
    const currentAccountId = account?.id ?? null;
    const currentEmail = account?.email ?? '';
    const mountedRef = useRef(true);
    const activeAccountIdRef = useRef(currentAccountId);
    const activeEmailRef = useRef(currentEmail);
    const modalSessionRef = useRef(0);
    const browserBusyRef = useRef(null);
    const initialCredentialsRef = useRef({
        accountId: currentAccountId,
        password: account?.password ?? '',
        secret: String(account?.secret ?? '').replace(/\s/g, ''),
    });
    if (activeAccountIdRef.current !== currentAccountId) {
        modalSessionRef.current += 1;
        activeAccountIdRef.current = currentAccountId;
        initialCredentialsRef.current = {
            accountId: currentAccountId,
            password: account?.password ?? '',
            secret: String(account?.secret ?? '').replace(/\s/g, ''),
        };
        if (browserBusyRef.current && browserBusyRef.current.accountId !== currentAccountId) {
            browserBusyRef.current = null;
        }
    }
    activeEmailRef.current = currentEmail;
    const currentSession = modalSessionRef.current;

    const [smsError, setSmsError] = useState('');
    const [emailDraft, setEmailDraft] = useState(() => ({
        session: currentSession,
        accountId: currentAccountId,
        baseEmail: currentEmail,
        value: currentEmail,
    }));
    const [groupText, setGroupText] = useState(account?.groupName || '');
    const [quickCatName, setQuickCatName] = useState('');
    const [quickCatError, setQuickCatError] = useState('');
    const [addingQuickCat, setAddingQuickCat] = useState(false);
    const [browserStatusState, setBrowserStatusState] = useState(() => ({
        session: currentSession,
        accountId: currentAccountId,
        email: currentEmail,
        status: (currentEmail && typeof api?.getBrowserStatuses === 'function') ? 'loading' : 'none',
    }));
    const [browserBusyState, setBrowserBusyState] = useState(null);
    const [externalCredNotice, setExternalCredNotice] = useState('');

    // 外部（例如后台自动化改密/换 2FA）更新了账号密码或 2FA 时：
    // 若用户尚未在输入框内改动该字段，自动同步为最新值；若已改动则明确提示避免静默覆盖
    useEffect(() => {
        if (!account?.id || initialCredentialsRef.current.accountId !== account.id) return;
        const latestPassword = account.password ?? '';
        const latestSecret = String(account.secret ?? '').replace(/\s/g, '');
        const prev = initialCredentialsRef.current;
        const notices = [];

        if (latestPassword !== prev.password) {
            const inputVal = passwordRef.current?.value;
            if (passwordRef.current && inputVal === prev.password) {
                passwordRef.current.value = latestPassword;
                prev.password = latestPassword;
                notices.push('登录密码已由外部/自动化同步更新');
            } else {
                prev.password = latestPassword;
                notices.push('登录密码已在外部更新，请核对后再保存');
            }
        }
        if (latestSecret !== prev.secret) {
            const inputVal = String(secretRef.current?.value ?? '').replace(/\s/g, '');
            if (secretRef.current && inputVal === prev.secret) {
                secretRef.current.value = account.secret ?? '';
                prev.secret = latestSecret;
                notices.push('2FA 密钥已由外部/自动化同步更新');
            } else {
                prev.secret = latestSecret;
                notices.push('2FA 密钥已在外部更新，请核对后再保存');
            }
        }
        if (notices.length > 0) {
            setExternalCredNotice(notices.join('；'));
        }
    }, [account?.id, account?.password, account?.secret]);

    useEffect(() => {
        setExternalCredNotice('');
    }, [account?.id]);

    const browserStatus = (
        browserStatusState.session === currentSession
        && browserStatusState.accountId === currentAccountId
        && browserStatusState.email === currentEmail
    )
        ? browserStatusState.status
        : (currentEmail && typeof api?.getBrowserStatuses === 'function' ? 'loading' : 'none');

    const emailInput = (
        emailDraft.session === currentSession
        && emailDraft.accountId === currentAccountId
        && emailDraft.baseEmail === currentEmail
    )
        ? emailDraft.value
        : currentEmail;

    const browserBusyAction = browserBusyState
        && browserBusyState.accountId === currentAccountId
        && browserBusyState.session === currentSession
        ? browserBusyState.action
        : null;

    useEffect(() => {
        mountedRef.current = true;
        return () => {
            mountedRef.current = false;
            modalSessionRef.current += 1;
            browserBusyRef.current = null;
        };
    }, []);

    useEffect(() => {
        if (browserBusyRef.current && browserBusyRef.current.accountId !== (account?.id ?? null)) {
            browserBusyRef.current = null;
        }
        setBrowserBusyState(null);
    }, [account?.id]);

    useEffect(() => {
        setEmailDraft({
            session: modalSessionRef.current,
            accountId: account?.id ?? null,
            baseEmail: account?.email ?? '',
            value: account?.email || '',
        });
    }, [account?.id, account?.email]);

    useEffect(() => {
        setGroupText(account?.groupName || '');
        setQuickCatName('');
        setQuickCatError('');
        setSmsError('');
    }, [account?.id, account?.groupName]);

    useEffect(() => {
        const targetSession = modalSessionRef.current;
        const targetAccountId = account?.id ?? null;
        const targetEmail = account?.email ?? '';
        const updateStatus = (nextStatus) => {
            setBrowserStatusState(prev => (
                prev.session === targetSession
                && prev.accountId === targetAccountId
                && prev.email === targetEmail
                && prev.status === nextStatus
                    ? prev
                    : {
                        session: targetSession,
                        accountId: targetAccountId,
                        email: targetEmail,
                        status: nextStatus,
                    }
            ));
        };

        if (!targetEmail || typeof api?.getBrowserStatuses !== 'function') {
            updateStatus('none');
            return undefined;
        }
        let cancelled = false;
        updateStatus('loading');
        Promise.resolve()
            .then(() => api.getBrowserStatuses([targetEmail]))
            .then(result => {
                if (cancelled || !mountedRef.current || modalSessionRef.current !== targetSession) return;
                const status = result?.success ? (result.data?.[targetEmail] || 'none') : 'none';
                const next = VALID_BROWSER_STATUSES.has(status) ? status : 'none';
                updateStatus(next);
            })
            .catch(() => {
                if (cancelled || !mountedRef.current || modalSessionRef.current !== targetSession) return;
                updateStatus('none');
            });
        return () => { cancelled = true; };
    }, [account?.id, account?.email]);

    const activeTags = useMemo(
        () => splitDelimitedGroupNames(groupText),
        [groupText],
    );

    if (!account) return null;

    const isActiveTarget = (targetAccountId, targetSession, targetEmail) =>
        mountedRef.current
        && activeAccountIdRef.current === targetAccountId
        && modalSessionRef.current === targetSession
        && (targetEmail === undefined || activeEmailRef.current === targetEmail);

    const refreshModalBrowserStatus = async (targetAccountId, targetEmail, targetSession) => {
        if (!targetEmail || typeof api?.getBrowserStatuses !== 'function') return;
        try {
            const statusRes = await api.getBrowserStatuses([targetEmail]);
            if (!isActiveTarget(targetAccountId, targetSession, targetEmail)) return;
            if (statusRes?.success) {
                const status = statusRes.data?.[targetEmail] || 'none';
                const next = VALID_BROWSER_STATUSES.has(status) ? status : 'none';
                setBrowserStatusState({
                    session: targetSession,
                    accountId: targetAccountId,
                    email: targetEmail,
                    status: next,
                });
            }
        } catch {
            // 忽略状态刷新异常
        }
    };

    const handleOpenProfileDir = async () => {
        if (browserBusyRef.current || browserBusyAction) return;
        const targetAccountId = account.id;
        const targetSession = modalSessionRef.current;
        const token = { accountId: targetAccountId, session: targetSession, action: 'openDir' };
        browserBusyRef.current = token;
        setBrowserBusyState(token);
        try {
            const result = await api.openBrowserProfileDir(targetAccountId);
            if (!result?.success) {
                onNotify?.(result?.message || '打开配置目录失败', 'error');
            }
        } catch (err) {
            if (isActiveTarget(targetAccountId, targetSession)) {
                onNotify?.(err?.message || '打开配置目录失败', 'error');
            }
        } finally {
            if (browserBusyRef.current === token) {
                browserBusyRef.current = null;
                if (mountedRef.current) setBrowserBusyState(null);
            }
        }
    };

    const handleClearAccountCache = async () => {
        if (browserBusyRef.current || browserBusyAction) return;
        const targetAccountId = account.id;
        const targetEmail = account.email;
        const targetSession = modalSessionRef.current;
        const token = { accountId: targetAccountId, session: targetSession, action: 'clearCache' };
        browserBusyRef.current = token;
        setBrowserBusyState(token);
        try {
            const result = await api.clearBrowserCache([targetAccountId]);
            if (!result?.success) {
                onNotify?.(result?.message || '清理浏览器缓存失败', 'error');
                return;
            }
            onNotify?.(describeClearCacheResult(result.data));
            if (isActiveTarget(targetAccountId, targetSession, targetEmail)) {
                await refreshModalBrowserStatus(targetAccountId, targetEmail, targetSession);
            }
        } catch (err) {
            if (isActiveTarget(targetAccountId, targetSession, targetEmail)) {
                onNotify?.(err?.message || '清理浏览器缓存失败', 'error');
            }
        } finally {
            if (browserBusyRef.current === token) {
                browserBusyRef.current = null;
                if (mountedRef.current) setBrowserBusyState(null);
            }
        }
    };

    const handleResetAccountBrowser = async () => {
        if (browserBusyRef.current || browserBusyAction) return;
        const targetAccountId = account.id;
        const targetEmail = account.email;
        const targetSession = modalSessionRef.current;
        const confirmToken = { accountId: targetAccountId, session: targetSession, action: 'confirmReset' };
        browserBusyRef.current = confirmToken;
        setBrowserBusyState(confirmToken);
        try {
            const runningHint = browserStatus === 'running'
                ? '\n该账号浏览器当前正在运行，重置前将自动关闭其窗口（不影响其他账号与系统默认浏览器）。'
                : '';
            const confirmed = await confirmDialog(
                `确定完全重置账号「${targetEmail}」的独立浏览器吗？\n\n此操作将彻底删除其浏览器配置目录（包含登录状态、Cookie、书签、扩展与全部本地数据），恢复为首次打开时的全新状态；账号记录本身不受影响。${runningHint}\n此操作不可撤销。`,
                {
                    title: '完全重置账号浏览器',
                    kind: 'warning',
                    okLabel: '确认完全重置',
                    cancelLabel: '取消',
                },
            );
            if (!confirmed || !isActiveTarget(targetAccountId, targetSession, targetEmail)) return;

            const resetToken = { accountId: targetAccountId, session: targetSession, action: 'reset' };
            browserBusyRef.current = resetToken;
            setBrowserBusyState(resetToken);
            try {
                const result = await api.resetBrowserProfiles([targetAccountId], true);
                if (!result?.success) {
                    onNotify?.(result?.message || '完全重置浏览器失败', 'error');
                    return;
                }
                const data = result.data || {};
                const hasIssue = hasResetProfilesIssue(data);
                onNotify?.(describeResetProfilesResult(data), hasIssue ? 'error' : 'success');
                if (isActiveTarget(targetAccountId, targetSession, targetEmail)) {
                    if (toNonNegativeInt(data.reset) > 0) {
                        setBrowserStatusState({
                            session: targetSession,
                            accountId: targetAccountId,
                            email: targetEmail,
                            status: 'none',
                        });
                    }
                    await refreshModalBrowserStatus(targetAccountId, targetEmail, targetSession);
                }
                onBrowserStateChanged?.();
            } finally {
                if (browserBusyRef.current === resetToken) {
                    browserBusyRef.current = null;
                    if (mountedRef.current) setBrowserBusyState(null);
                }
            }
        } catch (err) {
            if (isActiveTarget(targetAccountId, targetSession, targetEmail)) {
                onNotify?.(err?.message || '完全重置浏览器失败', 'error');
            }
        } finally {
            if (browserBusyRef.current === confirmToken) {
                browserBusyRef.current = null;
                if (mountedRef.current) setBrowserBusyState(null);
            }
        }
    };

    const statusMeta = BROWSER_STATUS_META[browserStatus] || BROWSER_STATUS_META.none;
    const hasProfile = browserStatus === 'created' || browserStatus === 'running';
    const hasUnsavedEmailChange = emailInput.trim().toLowerCase() !== (account.email || '').trim().toLowerCase();

    const hasTag = (catName) => {
        const lower = String(catName || '').toLowerCase();
        return activeTags.some(t => t.toLowerCase() === lower);
    };

    const toggleCategory = (catName) => {
        const lower = String(catName || '').toLowerCase();
        if (hasTag(catName)) {
            setGroupText(joinMultiValueLines(activeTags.filter(t => t.toLowerCase() !== lower)));
        } else {
            setGroupText(joinMultiValueLines([...activeTags, catName]));
        }
    };

    const handleQuickCreateCategory = async () => {
        const trimmed = quickCatName.trim();
        if (!trimmed || addingQuickCat || typeof onCreateCategory !== 'function') return;
        const targetAccountId = account.id;
        const targetSession = modalSessionRef.current;
        setQuickCatError('');
        setAddingQuickCat(true);
        try {
            const res = await onCreateCategory({ name: trimmed, color: 'blue' });
            if (!isActiveTarget(targetAccountId, targetSession)) return;
            if (res?.success && res.data?.name) {
                const nextTags = hasTag(res.data.name) ? activeTags : [...activeTags, res.data.name];
                setGroupText(joinMultiValueLines(nextTags));
                setQuickCatName('');
            } else {
                setQuickCatError(res?.message || '添加分类失败');
            }
        } catch (err) {
            if (isActiveTarget(targetAccountId, targetSession)) {
                const message = err?.message || '添加分类失败';
                setQuickCatError(message);
                onNotify?.(message, 'error');
            }
        } finally {
            if (mountedRef.current) {
                setAddingQuickCat(false);
            }
        }
    };

    const handlePaste = (event) => {
        const text = event.clipboardData?.getData('text') || '';
        if (!text.includes('|') && !/https?:\/\//i.test(text)) return;

        const { phone, smsUrl } = extractPhoneAndSmsUrl(text);
        if (!phone && !smsUrl) return;

        event.preventDefault();
        if (phone && phoneRef.current) {
            phoneRef.current.value = phone;
        }
        if (smsUrl && smsUrlRef.current) {
            smsUrlRef.current.value = smsUrl;
            setSmsError('');
        }
    };

    const handleSubmit = (event) => {
        if (isAutomating) {
            event.preventDefault();
            onNotify?.('该账号正在执行浏览器自动化任务（含排队中），暂不可保存编辑', 'warning');
            return;
        }
        if (browserBusyRef.current || browserBusyAction) {
            event.preventDefault();
            return;
        }
        const rawSmsInput = smsUrlRef.current?.value ?? '';
        const normalizedSmsUrl = normalizeSmsUrlInput(rawSmsInput);

        const parsed = extractPhoneAndSmsUrl(rawSmsInput);
        const finalSmsUrl = normalizedSmsUrl || parsed.smsUrl;

        if (rawSmsInput.trim() && !finalSmsUrl) {
            setSmsError('接码地址必须是 https 链接');
            event.preventDefault();
            return;
        }

        if (parsed.phone && phoneRef.current) {
            const currentPhone = phoneRef.current.value.trim();
            if (!currentPhone || currentPhone !== parsed.phone) {
                phoneRef.current.value = normalizePhoneNumber(parsed.phone) || parsed.phone;
            }
        }
        if (finalSmsUrl && smsUrlRef.current) {
            smsUrlRef.current.value = finalSmsUrl;
        }
        const currentPwdVal = passwordRef.current?.value ?? '';
        const currentSecretNormalized = String(secretRef.current?.value ?? '').replace(/\s/g, '');
        const meta = {
            passwordDirty: currentPwdVal !== initialCredentialsRef.current.password,
            secretDirty: currentSecretNormalized !== initialCredentialsRef.current.secret,
        };
        setSmsError('');
        onSubmit(event, meta);
    };

    return renderInBody(
        <div className="gm-overlay">
            <div className="gm-modal glass w-full max-w-2xl" data-lens="sheet" role="dialog" aria-label="编辑账号信息">
                <div className="gm-modal-header">
                    <h3 className="gm-title text-base">编辑账号信息</h3>
                    <button
                        type="button"
                        onClick={() => { if (!browserBusyRef.current && !browserBusyAction) onClose(); }}
                        disabled={Boolean(browserBusyAction)}
                        className="gm-icon-btn"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭"
                        title={browserBusyAction ? '浏览器操作进行中，请等待完成' : '关闭'}
                    >
                        <X size={16} />
                    </button>
                </div>
                <form key={account.id} onSubmit={handleSubmit}>
                    <div className="gm-modal-body space-y-4">
                        {isAutomating && (
                            <div
                                role="alert"
                                className="px-3 py-2 rounded-lg text-xs border border-amber-500/45 bg-amber-500/12"
                                style={{ color: 'var(--warning)' }}
                            >
                                该账号当前处于浏览器自动化任务队列中，已锁定保存操作以防与后台自动改密 / 换 2FA 冲突。
                            </div>
                        )}
                        {externalCredNotice && (
                            <div
                                role="status"
                                className="px-3 py-2 rounded-lg text-xs border border-[color:var(--primary)]/35 bg-[color:var(--primary)]/10 gm-text-1"
                            >
                                {externalCredNotice}
                            </div>
                        )}
                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-3.5">
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">邮箱账号</label>
                                <input
                                    name="email"
                                    value={emailInput}
                                    onChange={(e) => setEmailDraft({
                                        session: modalSessionRef.current,
                                        accountId: currentAccountId,
                                        baseEmail: currentEmail,
                                        value: e.target.value,
                                    })}
                                    required
                                    className={inputClassName}
                                />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">登录密码</label>
                                <input ref={passwordRef} name="password" defaultValue={account.password} required className={inputClassName} />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">恢复邮箱</label>
                                <input name="recovery" defaultValue={account.recovery} className={inputClassName} />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">2FA 密钥</label>
                                <input ref={secretRef} name="secret" defaultValue={account.secret} className={inputClassName} />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">手机号</label>
                                <input
                                    ref={phoneRef}
                                    name="phone"
                                    defaultValue={account.phone}
                                    onPaste={handlePaste}
                                    placeholder="如：+12192731268，或直接粘贴 手机号|接码地址"
                                    className={inputClassName}
                                />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">手机接码地址</label>
                                <input
                                    ref={smsUrlRef}
                                    name="smsUrl"
                                    defaultValue={account.smsUrl || ''}
                                    onPaste={handlePaste}
                                    placeholder="https://sms6688.com/api/sms/recordText?token=...&tpl=1"
                                    className={inputClassName}
                                />
                                {smsError
                                    ? <p className="mt-1 text-xs" style={{ color: 'var(--danger)' }}>{smsError}</p>
                                    : <p className="mt-1 text-[11px] gm-text-3">粘贴「手机号|接码地址」会自动拆分。</p>}
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">注册年份</label>
                                <input name="regYear" defaultValue={account.regYear} placeholder="如：2021" className={inputClassName} />
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">国家</label>
                                <input name="country" defaultValue={account.country} placeholder="如：China" className={inputClassName} />
                            </div>
                            <div className="sm:col-span-2">
                                <label htmlFor="gm-edit-status" className="block text-xs font-medium gm-text-2 mb-1">账号状态</label>
                                <select
                                    id="gm-edit-status"
                                    name="status"
                                    defaultValue={normalizeAccountStatus(account.status)}
                                    className={inputClassName}
                                >
                                    {ACCOUNT_STATUS_OPTIONS.map(opt => (
                                        <option key={opt.value} value={opt.value}>{opt.label}</option>
                                    ))}
                                </select>
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">分类 / 标签</label>
                                {accountCategories.length > 0 && (
                                    <div className="flex flex-wrap gap-1.5 mb-2" role="group" aria-label="快捷选择分类">
                                        {accountCategories.map(cat => {
                                            const active = hasTag(cat.name);
                                            const meta = getCategoryColorMeta(cat.color);
                                            return (
                                                <button
                                                    key={cat.id}
                                                    type="button"
                                                    onClick={() => toggleCategory(cat.name)}
                                                    className={`gm-filter-pill inline-flex items-center gap-1.5 ${active ? 'is-active' : ''}`}
                                                    style={active ? {
                                                        background: meta.bg,
                                                        borderColor: meta.border,
                                                        color: meta.text,
                                                    } : undefined}
                                                >
                                                    <span
                                                        className="w-1.5 h-1.5 rounded-[1px]"
                                                        style={{ background: meta.dot }}
                                                        aria-hidden="true"
                                                    />
                                                    <span>{cat.name}</span>
                                                </button>
                                            );
                                        })}
                                    </div>
                                )}
                                {typeof onCreateCategory === 'function' && (
                                    <div className="mb-2 space-y-1">
                                        <div className="flex items-center gap-1.5">
                                            <input
                                                type="text"
                                                maxLength={40}
                                                value={quickCatName}
                                                onChange={(e) => {
                                                    setQuickCatName(e.target.value);
                                                    if (quickCatError) setQuickCatError('');
                                                }}
                                                onKeyDown={(e) => {
                                                    if (e.key === 'Enter') {
                                                        e.preventDefault();
                                                        handleQuickCreateCategory();
                                                    }
                                                }}
                                                placeholder="输入新分类名快速添加..."
                                                className="gm-input flex-1 h-8 text-xs"
                                            />
                                            <button
                                                type="button"
                                                onClick={handleQuickCreateCategory}
                                                disabled={addingQuickCat || !quickCatName.trim()}
                                                className="gm-btn gm-btn-secondary gm-btn-sm shrink-0"
                                            >
                                                <Plus size={12} />
                                                <span>添加分类</span>
                                            </button>
                                        </div>
                                        {quickCatError && (
                                            <p role="alert" className="text-xs" style={{ color: 'var(--danger)' }}>
                                                {quickCatError}
                                            </p>
                                        )}
                                    </div>
                                )}
                                <textarea
                                    name="groupName"
                                    value={groupText}
                                    onChange={(e) => setGroupText(e.target.value)}
                                    placeholder="每行一个分类或标签，支持点击上方快捷勾选"
                                    className={textareaClassName}
                                />
                                <p className="mt-1 text-[11px] gm-text-3">每行一个分类/标签，保存时自动去空、去重。</p>
                            </div>
                            <div>
                                <label className="block text-xs font-medium gm-text-2 mb-1">备注信息</label>
                                <textarea
                                    name="remark"
                                    defaultValue={account.remark || ''}
                                    placeholder="每行一条备注，例如：推特绑定、备用机登录等"
                                    className={textareaClassName}
                                />
                                <p className="mt-1 text-[11px] gm-text-3">每行一条，便于逐项管理和后续查看。</p>
                            </div>
                        </div>

                        {account?.id && typeof onOpenRotateSecurity === 'function' && (
                            <div className="gm-browser-panel flex items-center justify-between gap-2.5 flex-wrap">
                                <div className="min-w-0">
                                    <div className="text-xs font-medium gm-text-1">自动安全换密 / 换 2FA</div>
                                    <p className="text-[11px] gm-text-3 leading-5">
                                        {hasUnsavedEmailChange
                                            ? '邮箱已修改但尚未保存，请先保存后再执行自动改密 / 换 2FA'
                                            : '通过该账号的独立浏览器自动修改 Google 登录密码或更换 Authenticator 2FA 密钥，并同步写回本地数据库。'}
                                    </p>
                                </div>
                                <button
                                    type="button"
                                    disabled={hasUnsavedEmailChange || Boolean(browserBusyAction) || isAutomating}
                                    onClick={() => {
                                        if (hasUnsavedEmailChange || browserBusyRef.current || browserBusyAction || isAutomating) return;
                                        onClose?.();
                                        onOpenRotateSecurity(account);
                                    }}
                                    className="gm-btn gm-btn-secondary gm-btn-sm shrink-0"
                                    title={isAutomating
                                        ? '该账号正在自动化任务队列中'
                                        : hasUnsavedEmailChange
                                            ? '请先保存修改后的邮箱'
                                            : '打开自动化任务中心为该账号自动修改密码或更换 2FA'}
                                >
                                    <KeyRound size={13} />
                                    <span>自动改密 / 换 2FA</span>
                                </button>
                            </div>
                        )}

                        <div className="gm-browser-panel space-y-2.5">
                            <div className="flex items-center justify-between gap-2 flex-wrap">
                                <div className="flex items-center gap-2">
                                    <span className="text-xs font-medium gm-text-1">账号独立浏览器</span>
                                    <span
                                        className="text-[11px] font-mono px-2 py-0.5 rounded-full"
                                        style={{
                                            color: statusMeta.color,
                                            background: 'var(--fill-2)',
                                        }}
                                    >
                                        {statusMeta.label}
                                    </span>
                                </div>
                                <div className="flex flex-wrap items-center gap-1.5">
                                    <button
                                        type="button"
                                        onClick={handleOpenProfileDir}
                                        disabled={!hasProfile || Boolean(browserBusyAction)}
                                        className="gm-btn gm-btn-secondary gm-btn-sm"
                                        title={browserStatus === 'loading'
                                            ? '正在读取浏览器状态…'
                                            : hasProfile
                                                ? '在系统文件管理器中打开该账号的配置目录'
                                                : '尚未创建浏览器配置目录'}
                                    >
                                        <FolderOpen size={13} />
                                        <span>打开配置目录</span>
                                    </button>
                                    <button
                                        type="button"
                                        onClick={handleClearAccountCache}
                                        disabled={!hasProfile || browserStatus === 'running' || Boolean(browserBusyAction)}
                                        className="gm-btn gm-btn-secondary gm-btn-sm"
                                        title={browserStatus === 'loading'
                                            ? '正在读取浏览器状态…'
                                            : browserStatus === 'running'
                                                ? '浏览器运行中，请先关闭再清理缓存'
                                                : !hasProfile
                                                    ? '尚未创建浏览器配置，无需清理缓存'
                                                    : '仅清理缓存，保留登录状态与扩展'}
                                    >
                                        <Eraser size={13} />
                                        <span>{browserBusyAction === 'clearCache' ? '清理中…' : '清理缓存'}</span>
                                    </button>
                                    <button
                                        type="button"
                                        onClick={handleResetAccountBrowser}
                                        disabled={!hasProfile || Boolean(browserBusyAction)}
                                        className="gm-btn gm-btn-danger-outline gm-btn-sm"
                                        title={browserStatus === 'loading'
                                            ? '正在读取浏览器状态…'
                                            : hasProfile
                                                ? '彻底删除该账号的浏览器配置目录（清空登录态、Cookie 与全部本地数据；运行中会自动关闭）'
                                                : '尚未创建浏览器配置，无需重置'}
                                    >
                                        {browserBusyAction === 'reset'
                                            ? <Loader2 size={13} className="animate-spin" />
                                            : <RotateCcw size={13} />}
                                        <span>{browserBusyAction === 'reset' ? '重置中…' : '完全重置浏览器'}</span>
                                    </button>
                                </div>
                            </div>
                            {hasUnsavedEmailChange && (
                                <p className="text-[11px] leading-5" style={{ color: 'var(--warning)' }}>
                                    邮箱已修改但尚未保存，下方浏览器操作仍作用于原邮箱（{account.email}）
                                </p>
                            )}
                            <p className="text-[11px] gm-text-3 leading-5">
                                「清理缓存」保留登录态与 Cookie；「完全重置浏览器」会彻底删除配置目录（运行中将自动关闭），下次打开回到首次登录状态，不影响上方账号记录。
                            </p>
                        </div>
                    </div>
                    <div className="gm-modal-footer">
                        <button
                            type="button"
                            onClick={() => { if (!browserBusyRef.current && !browserBusyAction) onClose(); }}
                            disabled={Boolean(browserBusyAction)}
                            className="gm-btn gm-btn-secondary flex-1"
                            title={browserBusyAction ? '浏览器操作进行中，请等待完成' : undefined}
                        >
                            取消
                        </button>
                        <button
                            type="submit"
                            disabled={Boolean(browserBusyAction) || isAutomating}
                            className="gm-btn gm-btn-primary flex-1"
                            title={isAutomating
                                ? '该账号正在自动化任务队列中，暂不可保存编辑'
                                : (browserBusyAction ? '浏览器操作进行中，请等待完成' : undefined)}
                        >
                            确认保存
                        </button>
                    </div>
                </form>
            </div>
        </div>
    );
};

export default EditModal;
