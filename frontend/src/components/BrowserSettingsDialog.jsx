import { useEffect, useRef, useState } from 'react';
import { X, FolderOpen, HardDrive, Eraser, Trash2, RotateCcw, RefreshCw } from 'lucide-react';
import { open } from '@tauri-apps/plugin-dialog';
import api from '../services/api';
import {
    formatBytes,
    describeClearCacheResult,
    describeResetProfilesResult,
    getUnownedProfiles,
    hasResetProfilesIssue,
} from '../utils/browserUtils';
import { confirmDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';

const EMPTY_FORM = { browserPath: '', profilesRoot: '' };

/** 对路径段做词法归约：折叠空段、丢弃 `.`、遇到 `..` 弹出上一普通段（有根时不越过根） */
const reducePathSegments = (parts, hasRoot) => {
    const segments = [];
    for (const seg of parts) {
        if (!seg || seg === '.') continue;
        if (seg === '..') {
            if (segments.length > 0 && segments[segments.length - 1] !== '..') {
                segments.pop();
            } else if (!hasRoot) {
                segments.push('..');
            }
        } else {
            segments.push(seg);
        }
    }
    return segments;
};

/** 规范化路径用于比较是否有未保存的配置目录变更（与后端词法规范化完全对齐） */
const normalizeComparablePath = (rawPath, isMac) => {
    const trimmed = String(rawPath || '').trim();
    if (!trimmed) return '';
    if (isMac) {
        const hasRoot = trimmed.startsWith('/');
        const segments = reducePathSegments(trimmed.split('/'), hasRoot);
        if (hasRoot) {
            return segments.length > 0 ? `/${segments.join('/')}` : '/';
        }
        return segments.length > 0 ? segments.join('/') : '.';
    }

    let raw = trimmed.replace(/\//g, '\\');
    // 比较规范化先剥离 Verbatim 前缀（与后端 normalize_lexical_for_compare 对齐）
    if (/^\\\\\?\\unc\\/i.test(raw)) {
        raw = `\\\\${raw.slice(8).replace(/^\\+/, '')}`;
    } else if (raw.startsWith('\\\\?\\')) {
        raw = raw.slice(4);
    }
    if (!raw) return '';

    // 1. 设备前缀：`\\.\...`
    if (raw.startsWith('\\\\.\\')) {
        const prefixTag = raw.slice(0, 4);
        const after = raw.slice(4);

        // 1a. 带盘符：`\\.\E:\...`
        if (/^[a-zA-Z]:/.test(after)) {
            const drive = after.slice(0, 2);
            const rest = after.slice(2);
            const hasRoot = rest.startsWith('\\');
            const segments = reducePathSegments(rest.split('\\'), hasRoot);
            if (hasRoot) {
                return (segments.length > 0
                    ? `${prefixTag}${drive}\\${segments.join('\\')}`
                    : `${prefixTag}${drive}\\`
                ).toLowerCase();
            }
            return (segments.length > 0
                ? `${prefixTag}${drive}${segments.join('\\')}`
                : `${prefixTag}${drive}`
            ).toLowerCase();
        }

        // 1b. 其他设备路径：`\\.\Pipe\foo`
        const parts = after.split('\\').filter(Boolean);
        if (parts.length > 0) {
            const [rootSeg, ...tail] = parts;
            const segments = reducePathSegments(tail, true);
            if (segments.length === 0) {
                return `${prefixTag}${rootSeg}`.toLowerCase();
            }
            return `${prefixTag}${rootSeg}\\${segments.join('\\')}`.toLowerCase();
        }
        return prefixTag;
    }

    // 2. 标准 UNC 前缀：仅当恰好以 2 个反斜杠开头且 (server, share) 均非空且不为 `.` / `..` 时走 UNC
    if (raw.startsWith('\\\\') && !raw.startsWith('\\\\\\')) {
        const parts = raw.slice(2).split('\\').filter(Boolean);
        const [server, share, ...tail] = parts;
        if (
            server && share
            && server !== '.' && server !== '..'
            && share !== '.' && share !== '..'
        ) {
            const segments = reducePathSegments(tail, true);
            return (segments.length > 0
                ? `\\\\${server}\\${share}\\${segments.join('\\')}`
                : `\\\\${server}\\${share}`
            ).toLowerCase();
        }
    }

    // 3. 盘符路径：`E:\...` 或 `E:foo`
    if (/^[a-zA-Z]:/.test(raw)) {
        const drive = raw.slice(0, 2);
        const rest = raw.slice(2);
        const hasRoot = rest.startsWith('\\');
        const segments = reducePathSegments(rest.split('\\'), hasRoot);
        if (hasRoot) {
            return (segments.length > 0
                ? `${drive}\\${segments.join('\\')}`
                : `${drive}\\`
            ).toLowerCase();
        }
        return (segments.length > 0
            ? `${drive}${segments.join('\\')}`
            : drive
        ).toLowerCase();
    }

    // 4. 单反斜杠根路径：`\...`
    if (raw.startsWith('\\')) {
        const segments = reducePathSegments(raw.slice(1).split('\\'), true);
        return (segments.length > 0 ? `\\${segments.join('\\')}` : '\\').toLowerCase();
    }

    // 5. 相对路径
    const segments = reducePathSegments(raw.split('\\'), false);
    return (segments.length > 0 ? segments.join('\\') : '.').toLowerCase();
};

/**
 * 账号浏览器设置：浏览器程序、配置目录、占用统计、缓存清理与完全重置
 */
const BrowserSettingsDialog = ({
    isOpen,
    firstRun = false,
    onClose,
    onNotify,
    onBrowserStateChanged,
}) => {
    const mountedRef = useRef(true);
    const isOpenRef = useRef(isOpen);
    isOpenRef.current = isOpen;
    const opLockRef = useRef(null);
    const modalSessionRef = useRef(0);
    const prevIsOpenRef = useRef(false);
    if (isOpen !== prevIsOpenRef.current) {
        prevIsOpenRef.current = isOpen;
        modalSessionRef.current += 1;
        if (opLockRef.current && opLockRef.current.session !== modalSessionRef.current) {
            opLockRef.current = null;
        }
    }
    const currentSession = modalSessionRef.current;

    const [settingsState, setSettingsState] = useState({ session: 0, value: null });
    const [formState, setFormState] = useState({ session: 0, value: EMPTY_FORM });
    const [errorState, setErrorState] = useState({ session: 0, value: '' });
    const [usageState, setUsageState] = useState({ session: 0, value: null });
    const [unownedState, setUnownedState] = useState({ session: 0, value: null });
    const [activeOp, setActiveOp] = useState(null);

    const settings = settingsState.session === currentSession ? settingsState.value : null;
    const form = formState.session === currentSession ? formState.value : EMPTY_FORM;
    const error = errorState.session === currentSession ? errorState.value : '';
    const usage = usageState.session === currentSession ? usageState.value : null;
    const unowned = unownedState.session === currentSession ? unownedState.value : null;
    const settingsRef = useRef(settings);
    settingsRef.current = settings;

    const setSettingsForSession = (value, snapshotSession = modalSessionRef.current) => {
        setSettingsState({ session: snapshotSession, value });
    };
    const setFormForSession = (updater, snapshotSession = modalSessionRef.current) => {
        setFormState(prev => {
            const base = prev.session === snapshotSession ? prev.value : EMPTY_FORM;
            const nextValue = typeof updater === 'function' ? updater(base) : updater;
            return { session: snapshotSession, value: nextValue };
        });
    };
    const setErrorForSession = (value, snapshotSession = modalSessionRef.current) => {
        setErrorState({ session: snapshotSession, value });
    };
    const setUsageForSession = (value, snapshotSession = modalSessionRef.current) => {
        setUsageState({ session: snapshotSession, value });
    };
    const setUnownedForSession = (result, root, snapshotSession = modalSessionRef.current) => {
        const report = getUnownedProfiles(result);
        setUnownedState({ session: snapshotSession, value: report.total > 0 ? { ...report, root } : null });
    };

    const currentOpKind = activeOp?.session === currentSession ? activeOp.kind : null;
    const dialogLocked = Boolean(currentOpKind);
    const saving = currentOpKind === 'saving';
    const usageLoading = currentOpKind === 'usage';
    const clearing = currentOpKind === 'clearing';
    const cleaningOrphans = currentOpKind === 'cleaningOrphans';
    const resettingAll = currentOpKind === 'resettingAll';
    const resettingSettings = currentOpKind === 'resettingSettings';

    const isActiveSession = (snapshotSession) => (
        mountedRef.current && isOpenRef.current && modalSessionRef.current === snapshotSession
    );

    useEffect(() => {
        mountedRef.current = true;
        return () => {
            mountedRef.current = false;
            modalSessionRef.current += 1;
            opLockRef.current = null;
        };
    }, []);

    useEffect(() => {
        if (!isOpen) return undefined;
        let cancelled = false;
        const snapshotSession = modalSessionRef.current;

        setSettingsForSession(null, snapshotSession);
        setFormForSession(EMPTY_FORM, snapshotSession);
        setErrorForSession('', snapshotSession);
        setUsageForSession(null, snapshotSession);
        setActiveOp(null);

        Promise.resolve()
            .then(() => api.getBrowserSettings())
            .then(result => {
                if (cancelled || !isActiveSession(snapshotSession)) return;
                if (!result?.success) {
                    setErrorForSession(result?.message || '读取浏览器设置失败', snapshotSession);
                    return;
                }
                const data = result.data || {};
                setSettingsForSession(data, snapshotSession);
                setFormForSession({
                    browserPath: data.browserPath || '',
                    profilesRoot: data.profilesRoot || data.defaultProfilesRoot || '',
                }, snapshotSession);
            })
            .catch(() => {
                if (cancelled || !isActiveSession(snapshotSession)) return;
                setErrorForSession('读取浏览器设置失败', snapshotSession);
            });

        return () => { cancelled = true; };
    }, [isOpen]);

    if (!isOpen) return null;

    const updateField = (field) => (event) => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession || dialogLocked) return;
        const { value } = event.target;
        setFormForSession(prev => ({ ...prev, [field]: value }), snapshotSession);
    };

    const isMac = settings?.platform === 'macos';

    const pickBrowser = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const token = { session: snapshotSession, kind: 'picking' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            const selected = await open({
                multiple: false,
                directory: false,
                defaultPath: isMac ? '/Applications' : undefined,
                filters: [isMac
                    ? { name: '应用程序', extensions: ['app'] }
                    : { name: '浏览器程序', extensions: ['exe'] }],
            });
            if (isActiveSession(snapshotSession) && typeof selected === 'string') {
                setFormForSession(prev => ({ ...prev, browserPath: selected }), snapshotSession);
            }
        } catch (err) {
            console.error('选择浏览器程序失败:', err);
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const pickProfilesRoot = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const token = { session: snapshotSession, kind: 'picking' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            const selected = await open({
                multiple: false,
                directory: true,
                defaultPath: form.profilesRoot || undefined,
            });
            if (isActiveSession(snapshotSession) && typeof selected === 'string') {
                setFormForSession(prev => ({ ...prev, profilesRoot: selected }), snapshotSession);
            }
        } catch (err) {
            console.error('选择配置目录失败:', err);
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const refreshUsageInternal = async (snapshotSession = modalSessionRef.current, ownerToken = null) => {
        if (isActiveSession(snapshotSession) && (!ownerToken || opLockRef.current === ownerToken)) {
            setActiveOp({ session: snapshotSession, kind: 'usage' });
        }
        try {
            const result = await api.getBrowserUsage();
            if (result?.success) {
                if (isActiveSession(snapshotSession)) setUsageForSession(result.data, snapshotSession);
                return result.data;
            }
            if (isActiveSession(snapshotSession)) {
                onNotify?.(result?.message || '统计占用失败', 'error');
            }
            return null;
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                onNotify?.(err?.message || '统计占用失败', 'error');
            }
            return null;
        }
    };

    const handleSave = async (event) => {
        event.preventDefault();
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession || dialogLocked) return;
        const token = { session: snapshotSession, kind: 'saving' };
        opLockRef.current = token;
        setActiveOp(token);
        setErrorForSession('', snapshotSession);
        try {
            const result = await api.saveBrowserSettings({
                browserPath: form.browserPath.trim() || null,
                profilesRoot: form.profilesRoot.trim() || null,
            });
            if (!result?.success) {
                if (isActiveSession(snapshotSession)) setErrorForSession(result?.message || '保存浏览器设置失败', snapshotSession);
                return;
            }
            onNotify?.('浏览器设置已保存');
            onBrowserStateChanged?.();
            if (isActiveSession(snapshotSession)) onClose(true);
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                setErrorForSession(err?.message || '保存浏览器设置失败', snapshotSession);
            }
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const handleComputeUsage = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const token = { session: snapshotSession, kind: 'usage' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            return await refreshUsageInternal(snapshotSession, token);
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const handleClearAll = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const token = { session: snapshotSession, kind: 'confirming' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            const confirmed = await confirmDialog(
                '清理全部账号浏览器的缓存吗？\n不会影响登录状态；正在运行的浏览器会被跳过。',
                { okLabel: '清理' },
            );
            if (!confirmed || !isActiveSession(snapshotSession)) return;

            setActiveOp({ session: snapshotSession, kind: 'clearing' });
            const result = await api.clearBrowserCache(null);
            if (!result?.success) {
                onNotify?.(result?.message || '清理缓存失败', 'error');
                return;
            }
            onNotify?.(describeClearCacheResult(result.data));
            if (usage && isActiveSession(snapshotSession)) await refreshUsageInternal(snapshotSession, token);
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                onNotify?.(err?.message || '清理缓存失败', 'error');
            }
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const handleCleanOrphans = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const snapshotRoot = settingsRef.current.effectiveProfilesRoot;
        const effectiveRootLine = snapshotRoot
            ? `\n当前操作目录：${snapshotRoot}`
            : '';
        const token = { session: snapshotSession, kind: 'confirming' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            const confirmed = await confirmDialog(
                `确定清理全部孤立浏览器配置吗？${effectiveRootLine}\n\n仅删除带有本套数据标记、且不再属于任何账号（含回收站）的残留配置目录；在用账号与回收站账号的浏览器数据不受影响。没有标记或属于另一套数据的目录会保留并列出。若孤立配置仍在运行将自动关闭。`,
                { title: '清理孤立配置', kind: 'warning', okLabel: '确认清理', cancelLabel: '取消' },
            );
            if (!confirmed || !isActiveSession(snapshotSession) || settingsRef.current?.effectiveProfilesRoot !== snapshotRoot) return;

            setActiveOp({ session: snapshotSession, kind: 'cleaningOrphans' });
            const result = await api.cleanOrphanBrowserProfiles(true);
            if (!result?.success) {
                onNotify?.(result?.message || '清理孤立配置失败', 'error');
                return;
            }
            const data = result.data || {};
            const hasIssue = hasResetProfilesIssue(data);
            if (isActiveSession(snapshotSession)) setUnownedForSession(data, snapshotRoot, snapshotSession);
            onNotify?.(
                describeResetProfilesResult(data, { mode: 'orphan' }),
                hasIssue ? 'error' : 'success',
            );
            if (usage && isActiveSession(snapshotSession)) await refreshUsageInternal(snapshotSession, token);
            onBrowserStateChanged?.();
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                onNotify?.(err?.message || '清理孤立配置失败', 'error');
            }
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const handleResetAllProfiles = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const snapshotRoot = settingsRef.current.effectiveProfilesRoot;
        const token = { session: snapshotSession, kind: 'usage' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            let currentUsage = null;
            try {
                const usageRes = await api.getBrowserUsage();
                if (usageRes?.success && usageRes.data) {
                    currentUsage = usageRes.data;
                    if (isActiveSession(snapshotSession)) setUsageForSession(usageRes.data, snapshotSession);
                }
            } catch (err) {
                console.error('查询浏览器占用失败:', err);
            }

            if (!isActiveSession(snapshotSession) || settingsRef.current?.effectiveProfilesRoot !== snapshotRoot) return;

            if (currentUsage && Number(currentUsage.profiles) === 0) {
                onNotify?.('当前配置目录下没有可重置的浏览器配置');
                return;
            }

            setActiveOp({ session: snapshotSession, kind: 'confirming' });
            const scopeLine = currentUsage
                ? `确定完全重置本套数据的全部独立浏览器配置吗？\n当前目录下共有 ${currentUsage.profiles} 个配置（${formatBytes(currentUsage.totalBytes)}），其中无法确认属于本套数据的会保留并列出。`
                : '确定完全重置本套数据的全部独立浏览器配置吗？无法确认属于本套数据的目录会保留并列出。';
            const effectiveRootLine = snapshotRoot
                ? `\n当前操作目录：${snapshotRoot}`
                : '';
            const confirmed = await confirmDialog(
                `${scopeLine}${effectiveRootLine}\n\n此操作将自动关闭这些配置正在运行的独立浏览器（不影响系统默认浏览器），并彻底删除其登录状态、Cookie、书签、扩展与本地数据。\n数据库中的账号记录本身不受影响，此操作不可撤销。`,
                { title: '完全重置全部浏览器', kind: 'warning', okLabel: '确认重置全部', cancelLabel: '取消' },
            );
            if (!confirmed || !isActiveSession(snapshotSession) || settingsRef.current?.effectiveProfilesRoot !== snapshotRoot) return;

            setActiveOp({ session: snapshotSession, kind: 'resettingAll' });
            const result = await api.resetBrowserProfiles(null, true);
            if (!result?.success) {
                onNotify?.(result?.message || '完全重置全部浏览器失败', 'error');
                return;
            }
            const data = result.data || {};
            const hasIssue = hasResetProfilesIssue(data);
            if (isActiveSession(snapshotSession)) setUnownedForSession(data, snapshotRoot, snapshotSession);
            onNotify?.(describeResetProfilesResult(data), hasIssue ? 'error' : 'success');
            if (isActiveSession(snapshotSession)) await refreshUsageInternal(snapshotSession, token);
            onBrowserStateChanged?.();
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                onNotify?.(err?.message || '完全重置全部浏览器失败', 'error');
            }
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const handleResetSettings = async () => {
        const snapshotSession = modalSessionRef.current;
        if (!settingsRef.current || opLockRef.current?.session === snapshotSession) return;
        const token = { session: snapshotSession, kind: 'confirming' };
        opLockRef.current = token;
        setActiveOp(token);
        try {
            const confirmed = await confirmDialog(
                '确定恢复默认浏览器设置吗？\n\n将清除手动指定的浏览器程序与配置根目录，恢复为自动检测与默认路径；不会删除已存在的配置目录。',
                { title: '恢复默认浏览器设置', kind: 'warning', okLabel: '恢复默认', cancelLabel: '取消' },
            );
            if (!confirmed || !isActiveSession(snapshotSession)) return;

            setActiveOp({ session: snapshotSession, kind: 'resettingSettings' });
            setErrorForSession('', snapshotSession);
            const result = await api.resetBrowserSettings();
            if (!result?.success) {
                if (isActiveSession(snapshotSession)) setErrorForSession(result?.message || '恢复默认浏览器设置失败', snapshotSession);
                return;
            }
            const nextData = result?.data && typeof result.data === 'object' && !Array.isArray(result.data)
                ? result.data
                : null;
            if (!nextData) {
                if (isActiveSession(snapshotSession)) setErrorForSession(result?.message || '恢复默认浏览器设置失败', snapshotSession);
                return;
            }
            if (isActiveSession(snapshotSession)) {
                setSettingsForSession(nextData, snapshotSession);
                setFormForSession({
                    browserPath: nextData.browserPath || '',
                    profilesRoot: nextData.profilesRoot || nextData.defaultProfilesRoot || '',
                }, snapshotSession);
                setUsageForSession(null, snapshotSession);
            }
            onNotify?.('已恢复默认浏览器设置');
            onBrowserStateChanged?.();
        } catch (err) {
            if (isActiveSession(snapshotSession)) {
                setErrorForSession(err?.message || '恢复默认浏览器设置失败', snapshotSession);
            }
        } finally {
            if (opLockRef.current === token) {
                opLockRef.current = null;
                if (mountedRef.current && isActiveSession(snapshotSession)) {
                    setActiveOp(null);
                }
            }
        }
    };

    const intendedRoot = form.profilesRoot.trim() || settings?.defaultProfilesRoot || '';
    const hasUnsavedRootChange = Boolean(
        settings?.effectiveProfilesRoot
        && intendedRoot
        && normalizeComparablePath(intendedRoot, isMac)
            !== normalizeComparablePath(settings.effectiveProfilesRoot, isMac)
    );

    const detectedText = settings?.detectedBrowserPath
        ? `自动检测到：${settings.detectedBrowserPath}`
        : '未检测到 Chrome 或 Edge，请手动指定浏览器程序';

    return renderInBody(
        <div className="gm-overlay">
            <div className="gm-modal glass w-full max-w-2xl" data-lens="sheet" role="dialog" aria-label={firstRun ? '首次使用：确认浏览器设置' : '账号浏览器设置'}>
                <div className="gm-modal-header">
                    <h3 className="gm-title text-base">{firstRun ? '首次使用：确认浏览器设置' : '账号浏览器设置'}</h3>
                    <button
                        type="button"
                        onClick={() => { if (!dialogLocked && opLockRef.current?.session !== modalSessionRef.current) onClose(false); }}
                        disabled={dialogLocked}
                        className="gm-icon-btn"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭"
                        title={dialogLocked ? '浏览器操作或保存进行中，请等待完成' : '关闭'}
                    >
                        <X size={16} />
                    </button>
                </div>
                <form onSubmit={handleSave}>
                    <div className="gm-modal-body space-y-4">
                        {firstRun && (
                            <p className="text-xs gm-text-2 leading-relaxed">
                                每个账号会在配置目录下建一个独立的浏览器配置，用来保存登录状态。
                                每个配置刚创建时约 75 MB，日常使用后大约一两百 MB，请选一个空间充足的位置。
                            </p>
                        )}

                        <div>
                            <label htmlFor="gm-browser-path" className="block text-xs font-medium gm-text-2 mb-1">浏览器程序</label>
                            <div className="flex gap-2">
                                <input
                                    id="gm-browser-path"
                                    value={form.browserPath}
                                    onChange={updateField('browserPath')}
                                    disabled={dialogLocked || !settings}
                                    placeholder="留空则自动检测（优先 Chrome，其次 Edge）"
                                    className="gm-input flex-1"
                                />
                                <button type="button" onClick={pickBrowser} disabled={dialogLocked || !settings} className="gm-btn gm-btn-secondary" title="选择浏览器程序">
                                    <FolderOpen size={15} />
                                    <span>选择</span>
                                </button>
                            </div>
                            <p className="mt-1 text-[11px] gm-text-3">{settings ? detectedText : '正在读取设置…'}</p>
                        </div>

                        <div>
                            <label htmlFor="gm-profiles-root" className="block text-xs font-medium gm-text-2 mb-1">配置目录</label>
                            <div className="flex gap-2">
                                <input
                                    id="gm-profiles-root"
                                    value={form.profilesRoot}
                                    onChange={updateField('profilesRoot')}
                                    disabled={dialogLocked || !settings}
                                    placeholder={settings?.defaultProfilesRoot || ''}
                                    className="gm-input flex-1"
                                />
                                <button type="button" onClick={pickProfilesRoot} disabled={dialogLocked || !settings} className="gm-btn gm-btn-secondary" title="选择配置目录">
                                    <FolderOpen size={15} />
                                    <span>选择</span>
                                </button>
                            </div>
                            <p className="mt-1 text-[11px] gm-text-3">
                                留空使用默认位置{settings?.defaultProfilesRoot ? `：${settings.defaultProfilesRoot}` : ''}。修改目录不会迁移已有配置。
                            </p>
                        </div>

                        {!firstRun && (
                            <div className="space-y-3">
                                <div className="gm-browser-panel space-y-2">
                                    <div className="flex flex-wrap items-center gap-2">
                                        <button type="button" onClick={handleComputeUsage} disabled={dialogLocked || !settings} className="gm-btn gm-btn-secondary gm-btn-sm">
                                            <HardDrive size={13} />
                                            <span>{usageLoading ? '统计中…' : '计算占用'}</span>
                                        </button>
                                        <button type="button" onClick={handleClearAll} disabled={dialogLocked || !settings} className="gm-btn gm-btn-secondary gm-btn-sm">
                                            <Eraser size={13} />
                                            <span>{clearing ? '清理中…' : '清理全部缓存'}</span>
                                        </button>
                                        <button type="button" onClick={handleCleanOrphans} disabled={dialogLocked || !settings} className="gm-btn gm-btn-secondary gm-btn-sm" title="仅清理带有本套数据标记、且不再归属任何账号（含回收站）的残留配置目录">
                                            <Trash2 size={13} />
                                            <span>{cleaningOrphans ? '清理中…' : '清理孤立配置'}</span>
                                        </button>
                                    </div>
                                    {usage && (
                                        <p className="text-xs font-mono gm-text-2">
                                            {usage.profiles} 个配置，共 {formatBytes(usage.totalBytes)}
                                            {Number(usage.orphanProfiles) > 0
                                                ? `（含 ${usage.orphanProfiles} 个孤立配置，${formatBytes(usage.orphanBytes)}）`
                                                : ''}
                                        </p>
                                    )}
                                    {unowned && (
                                        <div className="text-[11px] leading-5" style={{ color: 'var(--warning)' }}>
                                            <p>
                                                已保留 {unowned.total} 个无法确认属于本套数据的配置（{unowned.reason}）。
                                                请在 {unowned.root || '配置目录'} 中核对，确认不再需要后可手动删除；有账号对应的也可在账号列表中单独重置。
                                            </p>
                                            {unowned.dirs.length > 0 && (
                                                <p className="font-mono">
                                                    {unowned.dirs.join('、')}{unowned.total > unowned.dirs.length ? ' 等' : ''}
                                                </p>
                                            )}
                                        </div>
                                    )}
                                </div>

                                <div className="gm-browser-danger-zone space-y-2">
                                    <div className="flex items-center justify-between gap-2 flex-wrap">
                                        <span className="text-xs font-medium" style={{ color: 'var(--danger)' }}>完全重置（不可撤销）</span>
                                        <div className="flex flex-wrap items-center gap-2">
                                            <button
                                                type="button"
                                                onClick={handleResetAllProfiles}
                                                disabled={dialogLocked || !settings}
                                                className="gm-btn gm-btn-danger-outline gm-btn-sm"
                                                title="自动关闭运行中的账号浏览器，并彻底清空本套数据的全部浏览器数据"
                                            >
                                                <RotateCcw size={13} />
                                                <span>{resettingAll ? '重置中…' : '完全重置全部浏览器'}</span>
                                            </button>
                                            <button
                                                type="button"
                                                onClick={handleResetSettings}
                                                disabled={dialogLocked || !settings}
                                                className="gm-btn gm-btn-secondary gm-btn-sm"
                                                title="恢复浏览器程序自动检测与默认配置根目录，不删除已有配置"
                                            >
                                                <RefreshCw size={13} />
                                                <span>{resettingSettings ? '恢复中…' : '恢复默认设置'}</span>
                                            </button>
                                        </div>
                                    </div>
                                    <p className="text-[11px] gm-text-3 leading-5">
                                        「完全重置全部浏览器」会彻底删除本套数据各账号的独立配置目录（登录态、Cookie、扩展与本地数据）并自动关闭运行中的账号窗口；属于另一套数据或归属标记异常的目录会保留并列出；数据库账号记录本身不受影响。
                                    </p>
                                    {hasUnsavedRootChange && (
                                        <p className="text-[11px]" style={{ color: 'var(--warning)' }}>
                                            提示：上述清理/重置操作作用于当前已生效的配置目录（{settings.effectiveProfilesRoot}），若要切换目录请先点击下方「保存」。
                                        </p>
                                    )}
                                </div>
                            </div>
                        )}

                        <p className="text-[11px] gm-text-3 leading-5">
                            配置目录不在数据库备份范围内。浏览器的登录 cookie 由系统加密并绑定当前系统用户
                            {isMac ? '（macOS 钥匙串）' : '（Windows DPAPI）'}，
                            复制到其他电脑或重装系统后需要重新登录。
                        </p>

                        {error && <p className="text-xs" style={{ color: 'var(--danger)' }}>{error}</p>}
                    </div>
                    <div className="gm-modal-footer">
                        <button
                            type="button"
                            onClick={() => { if (!dialogLocked && opLockRef.current?.session !== modalSessionRef.current) onClose(false); }}
                            disabled={dialogLocked}
                            className="gm-btn gm-btn-secondary flex-1"
                            title={dialogLocked ? '浏览器操作或保存进行中，请等待完成' : undefined}
                        >
                            取消
                        </button>
                        <button
                            type="submit"
                            disabled={dialogLocked || !settings}
                            className="gm-btn gm-btn-primary flex-1"
                            title={dialogLocked ? '浏览器操作或保存进行中，请等待完成' : undefined}
                        >
                            {saving ? '保存中…' : firstRun ? '保存并打开浏览器' : '保存'}
                        </button>
                    </div>
                </form>
            </div>
        </div>
    );
};

export default BrowserSettingsDialog;
