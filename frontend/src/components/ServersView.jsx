import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { isWindowVisible, subscribeVisibility } from '../hooks/windowVisibility';
import {
    Server,
    Terminal,
    FolderOpen,
    Folder,
    File as FileIcon,
    Network,
    RefreshCw,
    Plus,
    Edit2,
    Trash2,
    Search,
    X,
    ShieldAlert,
    Cpu,
    HardDrive,
    Activity,
    Upload,
    Download,
    ArrowUp,
    Eye,
    EyeOff,
    Power,
    Box,
} from 'lucide-react';
import { open as openFileDialog, save as saveFileDialog } from '@tauri-apps/plugin-dialog';
import api from '../services/api';
import {
    BrandLogo,
    EmptyState,
    FluentIcon,
    GlassButton,
    GlassCapsule,
    GlassSearch,
    PageToolbar,
    SegmentedControl,
} from './glass';
import { confirmDialog, messageDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';
import { formatDbTimestamp } from '../utils/timeUtils';
import {
    DATE_INPUT_MAX,
    DATE_INPUT_MIN,
    DEFAULT_USD_CNY_RATE,
    clampDateInputValue,
    convertToCny,
    daysUntilDay,
    finalizeDateInputValue,
    formatCnyAmount,
    formatCycleLabel,
    formatDaysBadge,
    formatMoney,
} from '../utils/renewalUtils';

const EMPTY_SERVER_FORM = {
    name: '',
    host: '',
    port: '22',
    username: 'root',
    authKind: 'password',
    credential: '',
    passphrase: '',
    region: '',
    collectEnabled: true,
    billingAmount: '',
    billingCurrency: 'USD',
    billingCycle: 'month',
    expiresAt: '',
    tags: '',
    notes: '',
};

const EXPOSURE_STYLE = {
    public: { background: 'var(--danger-soft)', color: 'var(--danger)', label: '公网' },
    private: { background: 'var(--warning-soft)', color: 'var(--warning)', label: '内网' },
    local: { background: 'var(--bg-elevated)', color: 'var(--text-secondary)', label: '本机' },
};

function formatKbSize(kb) {
    if (!Number.isFinite(kb) || kb <= 0) return null;
    const gb = kb / (1024 * 1024);
    if (gb >= 1) return `${gb.toFixed(1)} GB`;
    const mb = kb / 1024;
    return `${Math.round(mb)} MB`;
}

function formatBytes(bytes) {
    if (!Number.isFinite(bytes) || bytes < 0) return '-';
    if (bytes < 1024) return `${bytes} B`;
    if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
    if (bytes < 1024 * 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

function parseServicesJson(raw) {
    if (!raw) return null;
    try {
        const obj = typeof raw === 'string' ? JSON.parse(raw) : raw;
        if (!obj || typeof obj !== 'object') return null;
        return {
            ports: Array.isArray(obj.ports) ? obj.ports : [],
            dockerAvailable: Boolean(obj.dockerAvailable ?? obj.docker_available),
            dockerReason: obj.dockerReason ?? obj.docker_reason ?? null,
            containers: Array.isArray(obj.containers) ? obj.containers : [],
        };
    } catch {
        return null;
    }
}

export function parseHostKeyMismatch(message) {
    if (typeof message !== 'string' || !message.startsWith('HOST_KEY_CHANGED:')) return null;
    const rest = message.slice('HOST_KEY_CHANGED:'.length);
    const idx = rest.indexOf(':SHA256:');
    if (idx > 0) {
        return {
            expected: rest.slice(0, idx),
            actual: rest.slice(idx + 1),
        };
    }
    const parts = rest.split(':');
    return {
        expected: parts.slice(0, 2).join(':') || rest,
        actual: parts.slice(2).join(':') || '',
    };
}

const REMOTE_FILE_EXISTS_PREFIX = 'REMOTE_FILE_EXISTS:';
// 与 ssh_client.rs 的上传错误文案对应：需要用户核实或手动处理远端文件
const UPLOAD_ATTENTION_PATTERN = /结果未确认|残留|\.gm-(backup|upload)-/;

function joinRemotePath(base, name) {
    const cleanBase = !base || base === '/' ? '' : base.replace(/\/+$/, '');
    return `${cleanBase}/${name}`;
}

function parentRemotePath(path) {
    if (!path || path === '/') return '/';
    const trimmed = path.replace(/\/+$/, '');
    const idx = trimmed.lastIndexOf('/');
    if (idx <= 0) return '/';
    return trimmed.slice(0, idx);
}

const MetricBar = ({ label, value, totalText }) => {
    const hasVal = typeof value === 'number' && Number.isFinite(value);
    const pct = hasVal ? Math.max(0, Math.min(100, Math.round(value))) : 0;
    const barColor =
        pct >= 90 ? 'var(--danger)' : pct >= 75 ? 'var(--warning)' : 'var(--primary)';
    const segments = 10;
    const activeCount = hasVal ? Math.round((pct / 100) * segments) : 0;

    return (
        <div className="space-y-1.5">
            <div className="flex items-center justify-between text-[11px]">
                <span className="text-[var(--text-secondary)]">
                    {label}
                    {totalText ? ` (${totalText})` : ''}
                </span>
                <span className="font-mono font-semibold text-[var(--text-primary)]">
                    {hasVal ? `${pct}%` : '-'}
                </span>
            </div>
            <div className="gm-pixel-meter" aria-hidden="true">
                {Array.from({ length: segments }).map((_, idx) => (
                    <span
                        key={idx}
                        className="gm-pixel-meter-seg"
                        style={
                            idx < activeCount
                                ? { background: barColor, opacity: 0.92 }
                                : undefined
                        }
                    />
                ))}
            </div>
        </div>
    );
};

const looksLikePublicSshKey = (text) => {
    const trimmed = String(text || '').trim();
    return /^(ssh-(ed25519|rsa|dss)|ecdsa-sha2-|sk-ssh-)/i.test(trimmed);
};

export const createProbeLocks = () => ({ running: new Set(), editing: new Set(), batch: false });

// 只合并探测输出，不用整个返回快照覆盖编辑、暂停或指纹设置。
const probeFields = [
    'status', 'os', 'kernel', 'cpu', 'memory', 'disk', 'memTotalKb', 'diskTotalKb',
    'loadavg', 'uptime', 'servicesJson', 'probeError', 'probedAt',
];

const mergeProbe = (row, result) => {
    if (!row || row.id !== result.id || row.host !== result.host || row.port !== result.port
        || (row.probedAt && row.probedAt > result.probedAt)) return row;
    const next = { ...row };
    for (const key of probeFields) next[key] = result[key];
    return next;
};

const ServersView = ({
    schedule,
    probeLocks: sharedLocks,
    fxRate = DEFAULT_USD_CNY_RATE,
    onNotify,
    onOverviewChanged,
    onOpenTerminal,
    onOpenSystemSettings,
}) => {
    const [servers, setServers] = useState([]);
    const [loading, setLoading] = useState(true);
    const [search, setSearch] = useState('');
    const [statusFilter, setStatusFilter] = useState('all');
    const monitorMinutes = schedule?.minutes;
    const probeLocks = useMemo(() => sharedLocks ?? createProbeLocks(), [sharedLocks]);
    const [busy, setBusy] = useState(() => ({ ...probeLocks }));
    const probingAll = busy.batch;
    const probingIds = busy.running;

    // 新增 / 编辑弹窗
    const [formOpen, setFormOpen] = useState(false);
    const [editingId, setEditingId] = useState(null);
    const [form, setForm] = useState(EMPTY_SERVER_FORM);
    const [showCred, setShowCred] = useState(false);
    const [saving, setSaving] = useState(false);

    // 主机指纹变更重置弹窗
    const [fpResetTarget, setFpResetTarget] = useState(null); // { server, expected, actual }
    const [fpConfirmText, setFpConfirmText] = useState('');
    const [fpResetting, setFpResetting] = useState(false);

    // 端口与容器抽屉
    const [servicesDrawerServer, setServicesDrawerServer] = useState(null);

    // SFTP 文件浏览器弹窗
    const [sftpServer, setSftpServer] = useState(null);
    const [sftpPath, setSftpPath] = useState('.');
    const [sftpPathInput, setSftpPathInput] = useState('.');
    const [sftpEntries, setSftpEntries] = useState([]);
    const [sftpTruncated, setSftpTruncated] = useState(false);
    const [sftpLoading, setSftpLoading] = useState(false);
    const [sftpBusy, setSftpBusy] = useState(false);
    const [mkdirName, setMkdirName] = useState('');
    const [showMkdirInput, setShowMkdirInput] = useState(false);

    // 目录请求开始即使旧请求失效，不等新路径渲染；关闭后重开同一目录也视为新面板。
    const sftpRevision = useRef(0);
    useEffect(() => () => { sftpRevision.current += 1; }, []);
    const closeSftpBrowser = () => {
        sftpRevision.current += 1;
        setSftpServer(null);
    };

    const serversRef = useRef([]);
    const mounted = useRef(false);
    const listRead = useRef(null);
    const listSource = useRef(null);
    const autoQueue = useRef(null);
    useLayoutEffect(() => {
        serversRef.current = servers;
        if (!autoQueue.current) return;
        const enabled = new Set(servers.filter(row => row.collectEnabled).map(row => row.id));
        for (const id of autoQueue.current) {
            if (!enabled.has(id)) autoQueue.current.delete(id);
        }
    }, [servers]);

    useLayoutEffect(() => {
        mounted.current = true;
        probeLocks.publish = () => setBusy({
            batch: probeLocks.batch,
            running: new Set(probeLocks.running),
            editing: new Set(probeLocks.editing),
        });
        probeLocks.publish();
        // 写入可能跨越切页；同步更新队列依据，并保护尚未返回的列表读取。
        probeLocks.applyCollect = (id, collectEnabled) => {
            if (!collectEnabled) autoQueue.current?.delete(id);
            listRead.current?.collect.set(id, collectEnabled);
            const update = rows => rows.map(row => row.id === id ? { ...row, collectEnabled } : row);
            serversRef.current = update(serversRef.current);
            setServers(update);
        };
        probeLocks.applyProbe = result => {
            listRead.current?.probes.set(result.id, result);
            setServers(rows => rows.map(row => mergeProbe(row, result)));
            setServicesDrawerServer(row => mergeProbe(row, result));
        };
        probeLocks.removeRow = id => {
            listRead.current?.deleted.add(id);
            autoQueue.current?.delete(id);
            setServicesDrawerServer(prev => prev?.id === id ? null : prev);
            setServers(rows => rows.filter(row => row.id !== id));
        };
        return () => {
            mounted.current = false;
            listRead.current = listSource.current = null;
            probeLocks.publish = probeLocks.applyCollect = null;
            probeLocks.applyProbe = probeLocks.removeRow = null;
        };
    }, [probeLocks]);

    const loadServers = useCallback(async () => {
        if (!mounted.current) return;
        const changed = { collect: new Map(), probes: new Map(), deleted: new Set() };
        listRead.current = changed;
        setLoading(true);
        try {
            const res = await api.getServers();
            if (listRead.current !== changed) return;
            if (res.success && Array.isArray(res.data)) {
                listSource.current = res.data;
                const rows = res.data.filter(row => !changed.deleted.has(row.id)).map(row => {
                    const probe = changed.probes.get(row.id);
                    const next = probe ? mergeProbe(row, probe) : row;
                    return changed.collect.has(row.id)
                        ? { ...next, collectEnabled: changed.collect.get(row.id) } : next;
                });
                setServers(rows);
                setServicesDrawerServer(prev => prev && (rows.find(row => row.id === prev.id) ?? null));
            }
        } catch (err) {
            if (listRead.current === changed) onNotify?.(`加载服务器列表失败: ${err?.message || err}`, 'error');
        } finally {
            if (listRead.current === changed) {
                listRead.current = null;
                setLoading(false);
            }
        }
    }, [onNotify]);

    useLayoutEffect(() => {
        probeLocks.reload = loadServers;
        return () => { probeLocks.reload = null; };
    }, [loadServers, probeLocks]);

    useEffect(() => {
        loadServers();
    }, [loadServers]);

    const handleProbeOne = useCallback(
        async (server, { batch = null, minutes = null } = {}) => {
            if (!mounted.current || probeLocks.running.has(server.id)) return;
            autoQueue.current?.delete(server.id);
            probeLocks.running.add(server.id);
            probeLocks.publish?.();
            try {
                const res = await api.probeServer(server.id, listSource.current, minutes);
                if (res.success && res.data) {
                    // 切页后原组件不再持有发布函数，结果仅发给同库代际当前挂载的页面。
                    probeLocks.applyProbe?.(res.data);
                    if (!batch && mounted.current) {
                        if (res.data.status === 'online') {
                            onNotify?.(`${server.name} 探测成功`);
                        } else {
                            onNotify?.(`${server.name} 离线：${res.data.probeError || '连接失败'}`, 'error');
                        }
                    }
                    return;
                }
                const mismatch = parseHostKeyMismatch(res.message);
                if (mismatch) {
                    // 指纹失配按原协议返回错误而非节点快照；整批只补读一次。
                    if (batch) batch.reload = true;
                    else await probeLocks.reload?.();
                    if (!batch && mounted.current) {
                        setFpResetTarget({
                            server,
                            expected: mismatch.expected,
                            actual: mismatch.actual,
                        });
                        setFpConfirmText('');
                    }
                    return;
                }
                // 自动项未获许可（空结果）或 IPC 失败：两个协程共同丢弃剩余队列。
                if (minutes !== null) batch.stopped = true;
                if (!batch && mounted.current) {
                    onNotify?.(res.message || `探测 ${server.name} 失败`, 'error');
                }
            } finally {
                probeLocks.running.delete(server.id);
                probeLocks.publish?.();
            }
        },
        [onNotify, probeLocks],
    );

    const handleProbeAll = useCallback(
        async (canContinue = null) => {
            const batch = { stopped: false, reload: false };
            if (probeLocks.batch || probeLocks.running.size || !mounted.current) return;
            const targets = serversRef.current.filter(row => !canContinue || row.collectEnabled);
            if (!targets.length) return;
            // 本批次的候选只减不增；暂停后即使马上恢复，也等下个周期。
            if (canContinue) autoQueue.current = new Set(targets.map(row => row.id));
            probeLocks.batch = true;
            probeLocks.publish?.();
            try {
                // 两个工作协程共享游标。仅自动批次受周期、可见性与单项开关约束。
                let cursor = 0;
                const worker = async () => {
                    while (cursor < targets.length && mounted.current && !batch.stopped) {
                        if (canContinue && !canContinue()) return;
                        const target = targets[cursor++];
                        if (canContinue && (probeLocks.editing.has(target.id) || !autoQueue.current.has(target.id))) continue;
                        await handleProbeOne(target, { batch, minutes: canContinue ? monitorMinutes : null });
                    }
                };
                const results = await Promise.allSettled([worker(), worker()]);
                if (batch.reload) await probeLocks.reload?.();
                if (!canContinue && mounted.current) {
                    if (results.some(result => result.status === 'rejected')) {
                        onNotify?.('部分服务器未完成探测，请重试', 'error');
                    } else {
                        onNotify?.(`已完成 ${targets.length} 台服务器探测`);
                    }
                }
            } finally {
                autoQueue.current = null;
                probeLocks.batch = false;
                probeLocks.publish?.();
            }
        },
        [handleProbeOne, monitorMinutes, onNotify, probeLocks],
    );

    useLayoutEffect(() => {
        if (!monitorMinutes) return;
        let active = true;
        let visibility = 0;
        const invalidate = () => { visibility++; };
        // WebView2 在最小化、隐藏到托盘后仍可能报告文档可见。
        const unsubscribe = subscribeVisibility(invalidate);
        const timer = setInterval(() => {
            const startedAt = visibility;
            const canContinue = () => active && schedule.isActive() && startedAt === visibility
                && !document.hidden && isWindowVisible();
            if (canContinue()) void handleProbeAll(canContinue);
        }, monitorMinutes * 60 * 1000);
        return () => {
            active = false;
            clearInterval(timer);
            unsubscribe();
        };
    }, [schedule, monitorMinutes, handleProbeAll]);

    const openCreateModal = () => {
        setEditingId(null);
        setForm(EMPTY_SERVER_FORM);
        setShowCred(false);
        setFormOpen(true);
    };

    const openEditModal = (server) => {
        setEditingId(server.id);
        setForm({
            name: server.name || '',
            host: server.host || '',
            port: String(server.port || 22),
            username: server.username || 'root',
            authKind: server.authKind === 'key' ? 'key' : 'password',
            credential: server.credential || '',
            passphrase: server.passphrase || '',
            region: server.region || '',
            collectEnabled: server.collectEnabled !== false,
            billingAmount: server.billingAmount ?? '',
            billingCurrency: server.billingCurrency || 'USD',
            billingCycle: server.billingCycle || 'month',
            expiresAt: server.expiresAt || '',
            tags: server.tags || '',
            notes: server.notes || '',
        });
        setShowCred(false);
        setFormOpen(true);
    };

    const handleImportPrivateKeyFile = async () => {
        try {
            const selected = await openFileDialog({
                title: '选择 SSH 私钥文件',
                multiple: false,
            });
            if (!selected || Array.isArray(selected)) return;
            const res = await api.readTextFile(selected);
            if (!res.success) {
                onNotify?.(res.message || '读取私钥文件失败', 'error');
                return;
            }
            setForm(prev => ({ ...prev, authKind: 'key', credential: res.data || '' }));
            onNotify?.('已导入私钥内容');
        } catch (err) {
            onNotify?.(err?.message || '读取私钥文件失败', 'error');
        }
    };

    const updateServer = async (id, payload) => {
        if (probeLocks.editing.has(id)) return { success: false, message: '正在保存服务器设置，请稍后重试' };
        probeLocks.editing.add(id);
        probeLocks.publish?.();
        try {
            const res = await api.updateServer(id, payload);
            if (res.success) probeLocks.applyCollect?.(id, res.data?.collectEnabled ?? payload.collectEnabled);
            return res;
        } finally {
            probeLocks.editing.delete(id);
            probeLocks.publish?.();
        }
    };

    const handleSaveServer = async (e) => {
        e.preventDefault();
        if (!form.name.trim() || !form.host.trim()) {
            onNotify?.('请填写服务器名称与主机地址', 'error');
            return;
        }
        const portNum = Number.parseInt(form.port, 10);
        if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
            onNotify?.('SSH 端口必须为 1-65535 的整数', 'error');
            return;
        }
        const payload = {
            name: form.name.trim(),
            host: form.host.trim(),
            port: portNum,
            username: form.username.trim() || 'root',
            authKind: form.authKind === 'key' ? 'key' : 'password',
            credential: form.credential || null,
            passphrase: form.passphrase || null,
            region: form.region.trim() || null,
            collectEnabled: Boolean(form.collectEnabled),
            billingAmount: form.billingAmount === '' ? null : Number(form.billingAmount),
            billingCurrency: form.billingCurrency || 'USD',
            billingCycle: form.billingCycle || 'month',
            expiresAt: form.expiresAt.trim() || null,
            tags: form.tags.trim() || null,
            notes: form.notes.trim() || null,
        };
        setSaving(true);
        try {
            const res = editingId
                ? await updateServer(editingId, payload)
                : await api.createServer(payload);
            if (!res.success) {
                onNotify?.(res.message || '保存服务器失败', 'error');
                return;
            }
            setFormOpen(false);
            await loadServers();
            onOverviewChanged?.();
            onNotify?.(editingId ? '服务器配置已更新' : '服务器已添加');
        } finally {
            setSaving(false);
        }
    };

    const handleToggleCollect = async (server) => {
        const res = await updateServer(server.id, {
            name: server.name,
            host: server.host,
            port: server.port,
            username: server.username,
            authKind: server.authKind,
            credential: server.credential,
            passphrase: server.passphrase,
            region: server.region,
            os: server.os,
            kernel: server.kernel,
            collectEnabled: !server.collectEnabled,
            billingAmount: server.billingAmount,
            billingCurrency: server.billingCurrency,
            billingCycle: server.billingCycle,
            expiresAt: server.expiresAt,
            tags: server.tags,
            notes: server.notes,
        });
        if (res.success && res.data) {
            onNotify?.(res.data.collectEnabled ? '已启用定期采集' : '已暂停定期采集');
        } else {
            onNotify?.(res.message || '切换采集状态失败', 'error');
        }
    };

    const handleDeleteServer = async (server) => {
        const ok = await confirmDialog(
            `确定要删除服务器 "${server.name}" (${server.host}:${server.port}) 吗？`,
            { title: '删除服务器', okLabel: '删除', cancelLabel: '取消', kind: 'warning' },
        );
        if (!ok) return;
        const res = await api.deleteServer(server.id);
        if (!res.success) {
            onNotify?.(res.message || '删除服务器失败', 'error');
            return;
        }
        probeLocks.removeRow?.(server.id);
        onOverviewChanged?.();
        onNotify?.('服务器已删除');
    };

    const handleConfirmFingerprintReset = async (e) => {
        e.preventDefault();
        if (!fpResetTarget) return;
        const expectedText = `${fpResetTarget.server.host}:${fpResetTarget.server.port}`;
        if (fpConfirmText.trim() !== expectedText) {
            onNotify?.(`请输入完整的 ${expectedText} 以确认重置`, 'error');
            return;
        }
        setFpResetting(true);
        try {
            const res = await api.resetServerHostFingerprint(fpResetTarget.server.id);
            if (!res.success || !res.data) {
                onNotify?.(res.message || '重置指纹失败', 'error');
                return;
            }
            setServers(prev => prev.map(s => (s.id === res.data.id ? res.data : s)));
            const target = res.data;
            setFpResetTarget(null);
            onNotify?.('已清除旧指纹，正在重新校验连接…');
            await handleProbeOne(target);
        } finally {
            setFpResetting(false);
        }
    };

    // ─── SFTP 操作 ────────────────────────────────────────────────
    const loadSftpDir = useCallback(
        async (server, path = '.', { silent = false } = {}) => {
            const revision = ++sftpRevision.current;
            setSftpLoading(true);
            try {
                const res = await api.sftpListDir(server.id, path);
                if (revision !== sftpRevision.current) return false;
                if (!res.success || !res.data) {
                    if (silent) return false;
                    const mismatch = parseHostKeyMismatch(res.message);
                    if (mismatch) {
                        setFpResetTarget({
                            server,
                            expected: mismatch.expected,
                            actual: mismatch.actual,
                        });
                        setFpConfirmText('');
                    }
                    onNotify?.(res.message || '读取远端目录失败', 'error');
                    return false;
                }
                setSftpPath(res.data.path);
                setSftpPathInput(res.data.path);
                setSftpEntries(res.data.entries || []);
                setSftpTruncated(Boolean(res.data.truncated));
                return true;
            } finally {
                if (revision === sftpRevision.current) setSftpLoading(false);
            }
        },
        [onNotify],
    );

    const openSftpBrowser = async (server) => {
        setSftpServer(server);
        setSftpPath('.');
        setSftpPathInput('.');
        setSftpEntries([]);
        setShowMkdirInput(false);
        setMkdirName('');
        await loadSftpDir(server, '.');
    };

    const handleSftpDownload = async (entry) => {
        if (!sftpServer) return;
        try {
            const savePath = await saveFileDialog({
                title: `下载 ${entry.name}`,
                defaultPath: entry.name,
            });
            if (!savePath) return;
            setSftpBusy(true);
            const remote = joinRemotePath(sftpPath, entry.name);
            const res = await api.sftpDownloadFile(sftpServer.id, remote, savePath);
            if (res.success) {
                onNotify?.(`已下载 ${entry.name} (${formatBytes(res.data)})`);
            } else {
                onNotify?.(res.message || '下载失败', 'error');
            }
        } finally {
            setSftpBusy(false);
        }
    };

    const handleSftpUpload = async () => {
        if (!sftpServer || sftpLoading || sftpBusy) return;
        const revision = sftpRevision.current;
        const sourceServer = `${sftpServer.host}:${sftpServer.port}`;
        try {
            const localPath = await openFileDialog({
                title: '选择要上传的本地文件',
                multiple: false,
            });
            if (!localPath || Array.isArray(localPath) || revision !== sftpRevision.current) return;
            const fileName = localPath.split(/[\\/]/).pop() || 'upload.bin';
            const remote = joinRemotePath(sftpPath, fileName);
            setSftpBusy(true);
            let res = await api.sftpUploadFile(sftpServer.id, localPath, remote, false);
            if (!res.success && res.message?.startsWith(REMOTE_FILE_EXISTS_PREFIX)) {
                if (revision !== sftpRevision.current) {
                    onNotify?.(`上传已停止：${sftpServer.host} 已存在同名文件 ${remote}`, 'error');
                    return;
                }
                const ok = await confirmDialog(
                    `确定要覆盖远端同名文件吗？\n服务器：${sourceServer}\n目标路径：${remote}\n\n` +
                    '服务器支持原子替换时，直接覆盖，不另存备份。\n' +
                    '不支持时，原件会保留为备份，占用远端空间。请核对后手动清理备份。',
                    { title: '覆盖远端文件', okLabel: '覆盖', cancelLabel: '取消', kind: 'warning' },
                );
                if (!ok || revision !== sftpRevision.current) return;
                res = await api.sftpUploadFile(sftpServer.id, localPath, remote, true);
            }
            if (res.success) {
                if (res.backupPath) {
                    await messageDialog(
                        `服务器：${sourceServer}\n目标路径：${remote}\n已上传：${res.data} 字节\n\n` +
                        `远端原件备份路径：\n${res.backupPath}\n\n备份占用远端空间，请核对后手动清理备份。`,
                        { title: '上传成功，已保留原件备份', kind: 'info' },
                    );
                } else {
                    onNotify?.(`已上传 ${fileName} (${formatBytes(res.data)})`);
                }
            } else {
                const message = res.message?.startsWith(REMOTE_FILE_EXISTS_PREFIX)
                    ? res.message.slice(REMOTE_FILE_EXISTS_PREFIX.length)
                    : res.message;
                if (UPLOAD_ATTENTION_PATTERN.test(message || '')) {
                    await messageDialog(`服务器：${sftpServer.host}:${sftpServer.port}\n${message}`, {
                        title: '上传未正常完成', kind: 'error',
                    });
                } else {
                    onNotify?.(message || '上传失败', 'error');
                }
            }
            if (revision === sftpRevision.current) {
                await loadSftpDir(sftpServer, sftpPath, { silent: !res.success });
            }
        } finally {
            setSftpBusy(false);
        }
    };

    const handleSftpMkdir = async (e) => {
        e.preventDefault();
        if (!sftpServer) return;
        const name = mkdirName.trim();
        if (!name || name.includes('/')) {
            onNotify?.('请输入有效的新目录名称（不能含 /）', 'error');
            return;
        }
        setSftpBusy(true);
        try {
            const res = await api.sftpMkdir(sftpServer.id, joinRemotePath(sftpPath, name));
            if (res.success) {
                setShowMkdirInput(false);
                setMkdirName('');
                onNotify?.(`已创建目录 ${name}`);
                await loadSftpDir(sftpServer, sftpPath);
            } else {
                onNotify?.(res.message || '创建目录失败', 'error');
            }
        } finally {
            setSftpBusy(false);
        }
    };

    const handleSftpRemove = async (entry) => {
        if (!sftpServer) return;
        const ok = await confirmDialog(
            `确定要删除远端${entry.isDir ? '目录' : '文件'} "${entry.name}" 吗？此操作不可撤销。`,
            { title: '删除远端文件', okLabel: '删除', cancelLabel: '取消', kind: 'warning' },
        );
        if (!ok) return;
        setSftpBusy(true);
        try {
            const res = await api.sftpRemove(
                sftpServer.id,
                joinRemotePath(sftpPath, entry.name),
                Boolean(entry.isDir),
            );
            if (res.success) {
                onNotify?.(`已删除 ${entry.name}`);
                await loadSftpDir(sftpServer, sftpPath);
            } else {
                onNotify?.(res.message || '删除失败', 'error');
            }
        } finally {
            setSftpBusy(false);
        }
    };

    const filteredServers = useMemo(() => {
        const kw = search.trim().toLowerCase();
        return servers.filter(s => {
            if (statusFilter !== 'all' && s.status !== statusFilter) return false;
            if (!kw) return true;
            return [s.name, s.host, s.region, s.os, s.tags, s.notes]
                .filter(Boolean)
                .some(v => String(v).toLowerCase().includes(kw));
        });
    }, [servers, search, statusFilter]);

    const summary = useMemo(() => {
        let online = 0;
        let monthlyCny = 0;
        let yearlyCny = 0;
        let usdCount = 0;
        for (const s of servers) {
            if (s.status === 'online') online += 1;
            const amt = Number(s.billingAmount);
            if (!Number.isFinite(amt) || amt <= 0) continue;
            if (s.billingCurrency === 'USD') usdCount += 1;
            const cnyAmt = convertToCny(amt, s.billingCurrency, fxRate) || 0;
            if (s.billingCycle === 'month') {
                monthlyCny += cnyAmt;
                yearlyCny += cnyAmt * 12;
            } else if (s.billingCycle === 'year') {
                monthlyCny += cnyAmt / 12;
                yearlyCny += cnyAmt;
            }
        }
        return {
            total: servers.length,
            online,
            usdCount,
            monthlyCny: Math.round(monthlyCny * 100) / 100,
            yearlyCny: Math.round(yearlyCny * 100) / 100,
        };
    }, [servers, fxRate]);

    const drawerServices = useMemo(
        () => (servicesDrawerServer ? parseServicesJson(servicesDrawerServer.servicesJson) : null),
        [servicesDrawerServer],
    );

    return (
        <>
            <PageToolbar
                title="服务器台账与监控"
                subtitle="纯 Rust SSH 负载采集 · TOFU 主机指纹校验 · SFTP 管理"
                right={
                    <div className="flex flex-wrap items-center gap-2">
                        <GlassCapsule>
                            <GlassButton
                                onClick={() => onOpenSystemSettings?.('monitor')}
                                title="调整服务器采集周期"
                            >
                                <Activity size={14} />
                                <span>{monitorMinutes == null
                                    ? (schedule ? '自动采集：读取失败' : '自动采集：读取中…')
                                    : monitorMinutes > 0 ? `自动采集：每 ${monitorMinutes} 分钟` : '自动采集：已关闭'}</span>
                            </GlassButton>
                            <GlassButton
                                onClick={() => handleProbeAll()}
                                disabled={probingAll || probingIds.size > 0 || servers.length === 0}
                            >
                                <FluentIcon name="sync" size={16} className={probingAll ? 'animate-spin' : ''} />
                                <span>全部探测</span>
                            </GlassButton>
                        </GlassCapsule>
                        <GlassButton glass pill prominent onClick={openCreateModal}>
                            <FluentIcon name="add" size={16} />
                            <span>新增服务器</span>
                        </GlassButton>
                    </div>
                }
            />

            <div className="page page-wide page-in space-y-5">
                {/* 概览排版数字条（统一人民币结算） */}
                <section className="figures" style={{ marginTop: 8 }} aria-label="服务器概览">
                    <div className="figure">
                        <span className="v">{summary.total}</span>
                        <span className="k">服务器总数</span>
                    </div>
                    <div className="figure">
                        <span className="v" style={{ color: 'var(--green)' }}>{summary.online}</span>
                        <span className="k">在线节点</span>
                    </div>
                    <div className="figure">
                        <span className="v">{formatCnyAmount(summary.monthlyCny)}</span>
                        <span className="k">折合月支出（人民币）</span>
                    </div>
                    <div className="figure">
                        <span className="v" style={{ color: 'var(--accent)' }}>
                            {formatCnyAmount(summary.yearlyCny)}
                        </span>
                        <span className="k">折合年支出（人民币）</span>
                    </div>
                </section>

                {/* 搜索与状态筛选 */}
                <div className="flex flex-wrap items-center justify-between gap-3">
                    <GlassSearch
                        value={search}
                        onChange={e => setSearch(e.target.value)}
                        onClear={() => setSearch('')}
                        placeholder="按名称、IP、区域、标签搜索..."
                        ariaLabel="搜索服务器"
                    />
                    <SegmentedControl
                        label="服务器状态筛选"
                        value={statusFilter}
                        onChange={setStatusFilter}
                        options={[
                            { value: 'all', label: '全部' },
                            { value: 'online', label: '在线' },
                            { value: 'offline', label: '离线' },
                            { value: 'unknown', label: '未探测' },
                        ]}
                    />
                </div>

                {/* 服务器卡片列表 */}
                {loading ? (
                    <div className="group p-8 text-center muted">正在加载服务器列表...</div>
                ) : filteredServers.length === 0 ? (
                    <div className="group">
                        <EmptyState
                            icon="server"
                            title="暂无符合条件的服务器"
                            description="点击右上角「新增服务器」即可接入 VPS 监控、多标签终端与 SFTP。"
                        />
                    </div>
                ) : (
                    <div className="grid grid-cols-1 lg:grid-cols-2 gap-4">
                        {filteredServers.map(server => {
                            const isProbing = probingIds.has(server.id);
                            const mismatch = parseHostKeyMismatch(server.probeError);
                            const days = server.expiresAt ? daysUntilDay(server.expiresAt) : null;
                            const dueBadge = days !== null ? formatDaysBadge(days) : null;
                            const services = parseServicesJson(server.servicesJson);
                            const dotColor =
                                server.status === 'online'
                                    ? 'var(--success)'
                                    : server.status === 'offline'
                                        ? 'var(--danger)'
                                        : 'var(--text-muted)';

                            return (
                                <div key={server.id} className="gm-card p-4 space-y-3">
                                    <div className="flex items-start justify-between gap-2">
                                        <div className="flex items-start gap-3 min-w-0">
                                            <BrandLogo
                                                name={server.name}
                                                hints={[server.provider, server.os, server.name]}
                                            />
                                            <div className="min-w-0">
                                                <div className="flex items-center gap-2 flex-wrap">
                                                    <span
                                                        className="inline-block w-2 h-2 rounded-full shrink-0"
                                                        style={{ background: dotColor }}
                                                        title={`状态: ${server.status}`}
                                                    />
                                                    <h3 className="font-semibold text-[var(--text-primary)] truncate">
                                                        {server.name}
                                                    </h3>
                                                    {server.region && (
                                                        <span className="gm-badge text-[11px]">{server.region}</span>
                                                    )}
                                                    <span className="gm-badge text-[11px]">
                                                        {server.authKind === 'key' ? '私钥' : '密码'}
                                                    </span>
                                                    {dueBadge && (
                                                        <span
                                                            className="gm-badge text-[11px]"
                                                            style={{
                                                                background:
                                                                    dueBadge.tone === 'danger'
                                                                        ? 'var(--danger-soft)'
                                                                        : dueBadge.tone === 'warning'
                                                                            ? 'var(--warning-soft)'
                                                                            : 'var(--bg-elevated)',
                                                                color:
                                                                    dueBadge.tone === 'danger'
                                                                        ? 'var(--danger)'
                                                                        : dueBadge.tone === 'warning'
                                                                            ? 'var(--warning)'
                                                                            : 'var(--text-secondary)',
                                                            }}
                                                        >
                                                            {dueBadge.text}
                                                        </span>
                                                    )}
                                                </div>
                                                <div className="mt-1 text-xs font-mono text-[var(--text-secondary)]">
                                                    {server.username}@{server.host}:{server.port}
                                                </div>
                                            </div>
                                        </div>
                                        <button
                                            type="button"
                                            onClick={() => handleToggleCollect(server)}
                                            disabled={busy.editing.has(server.id)}
                                            className={`gm-btn text-[11px] px-2 py-1 ${
                                                server.collectEnabled ? 'gm-btn-ghost' : 'gm-btn-ghost opacity-60'
                                            }`}
                                            title={server.collectEnabled ? '定期采集中（点击暂停）' : '已暂停定期采集（点击启用）'}
                                        >
                                            <Power size={12} />
                                            {server.collectEnabled ? '定期采集' : '已暂停'}
                                        </button>
                                    </div>

                                {(server.os || server.uptime || server.loadavg) && (
                                    <div className="text-xs text-[var(--text-secondary)] flex flex-wrap gap-x-4 gap-y-1">
                                        {server.os && <span>系统: {server.os}</span>}
                                        {server.uptime && <span>运行: {server.uptime}</span>}
                                        {server.loadavg && <span className="font-mono">负载: {server.loadavg}</span>}
                                    </div>
                                )}

                                <div className="grid grid-cols-3 gap-3">
                                    <MetricBar label="CPU" value={server.cpu} />
                                    <MetricBar
                                        label="内存"
                                        value={server.memory}
                                        totalText={formatKbSize(server.memTotalKb)}
                                    />
                                    <MetricBar
                                        label="磁盘"
                                        value={server.disk}
                                        totalText={formatKbSize(server.diskTotalKb)}
                                    />
                                </div>

                                {server.probeError && (
                                    <div
                                        className="rounded-lg px-3 py-2 text-xs flex items-center justify-between gap-2"
                                        style={{ background: 'var(--danger-soft)', color: 'var(--danger)' }}
                                    >
                                        <div className="flex items-center gap-1.5 min-w-0">
                                            <ShieldAlert size={14} className="shrink-0" />
                                            <span className="truncate">
                                                {mismatch
                                                    ? `主机指纹已变更 (${mismatch.actual})`
                                                    : server.probeError}
                                            </span>
                                        </div>
                                        {mismatch && (
                                            <button
                                                type="button"
                                                className="gm-btn gm-btn-ghost text-xs shrink-0"
                                                onClick={() => {
                                                    setFpResetTarget({
                                                        server,
                                                        expected: mismatch.expected,
                                                        actual: mismatch.actual,
                                                    });
                                                    setFpConfirmText('');
                                                }}
                                            >
                                                重置指纹
                                            </button>
                                        )}
                                    </div>
                                )}

                                <div className="flex flex-wrap items-center justify-between gap-2 pt-1 border-t border-[var(--border-subtle)] text-xs text-[var(--text-secondary)]">
                                    <div className="flex flex-wrap items-center gap-3">
                                        {server.billingAmount != null && (
                                            <span>
                                                费用: {formatMoney(server.billingAmount, server.billingCurrency)}/
                                                {formatCycleLabel(server.billingCycle)}
                                            </span>
                                        )}
                                        {server.probedAt && (
                                            <span>上次探测: {formatDbTimestamp(server.probedAt)}</span>
                                        )}
                                        {services && (
                                            <span>
                                                端口 {services.ports.length} · 容器 {services.containers.length}
                                            </span>
                                        )}
                                    </div>
                                    <div className="flex flex-wrap items-center gap-1.5">
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-primary text-xs px-2.5 py-1"
                                            onClick={() => onOpenTerminal?.(server)}
                                        >
                                            <Terminal size={13} />
                                            打开终端
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1"
                                            onClick={() => openSftpBrowser(server)}
                                        >
                                            <FolderOpen size={13} />
                                            SFTP 文件
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1"
                                            onClick={() => setServicesDrawerServer(server)}
                                        >
                                            <Network size={13} />
                                            端口与容器
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1"
                                            onClick={() => handleProbeOne(server)}
                                            disabled={probingAll || isProbing}
                                        >
                                            <RefreshCw size={13} className={isProbing ? 'animate-spin' : ''} />
                                            探测
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1"
                                            onClick={() => openEditModal(server)}
                                            title="编辑服务器"
                                            aria-label={`编辑 ${server.name}`}
                                        >
                                            <Edit2 size={13} />
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1 text-[var(--danger)]"
                                            onClick={() => handleDeleteServer(server)}
                                            title="删除服务器"
                                            aria-label={`删除 ${server.name}`}
                                        >
                                            <Trash2 size={13} />
                                        </button>
                                    </div>
                                </div>
                            </div>
                        );
                    })}
                </div>
            )}

            {/* 新增 / 编辑服务器弹窗 */}
            {formOpen &&
                renderInBody(
                    <div className="gm-overlay" role="dialog" aria-modal="true" aria-label={editingId ? '编辑服务器' : '新增服务器'}>
                        <div className="gm-modal w-full max-w-2xl max-h-[90vh] overflow-y-auto p-6 space-y-4">
                            <div className="flex items-center justify-between">
                                <h2 className="text-base font-semibold text-[var(--text-primary)]">
                                    {editingId ? '编辑服务器' : '新增服务器'}
                                </h2>
                                <button type="button" className="gm-btn gm-btn-ghost p-1" onClick={() => setFormOpen(false)}>
                                    <X size={16} />
                                </button>
                            </div>
                            <form onSubmit={handleSaveServer} className="space-y-3 text-xs">
                                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">名称 *</span>
                                        <input
                                            className="gm-input w-full"
                                            value={form.name}
                                            onChange={e => setForm(prev => ({ ...prev, name: e.target.value }))}
                                            placeholder="如：Tokyo 生产节点"
                                            required
                                        />
                                    </label>
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">区域 / 节点说明</span>
                                        <input
                                            className="gm-input w-full"
                                            value={form.region}
                                            onChange={e => setForm(prev => ({ ...prev, region: e.target.value }))}
                                            placeholder="日本东京 / Oracle Cloud"
                                        />
                                    </label>
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">主机 IP / 域名 *</span>
                                        <input
                                            className="gm-input w-full font-mono"
                                            value={form.host}
                                            onChange={e => setForm(prev => ({ ...prev, host: e.target.value }))}
                                            placeholder="203.0.113.10"
                                            required
                                        />
                                    </label>
                                    <div className="grid grid-cols-2 gap-2">
                                        <label className="space-y-1">
                                            <span className="text-[var(--text-secondary)]">SSH 端口</span>
                                            <input
                                                type="number"
                                                min={1}
                                                max={65535}
                                                className="gm-input w-full font-mono"
                                                value={form.port}
                                                onChange={e => setForm(prev => ({ ...prev, port: e.target.value }))}
                                            />
                                        </label>
                                        <label className="space-y-1">
                                            <span className="text-[var(--text-secondary)]">用户名</span>
                                            <input
                                                className="gm-input w-full font-mono"
                                                value={form.username}
                                                onChange={e => setForm(prev => ({ ...prev, username: e.target.value }))}
                                                placeholder="root"
                                            />
                                        </label>
                                    </div>
                                </div>

                                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">认证方式</span>
                                        <select
                                            className="gm-input w-full"
                                            value={form.authKind}
                                            onChange={e => setForm(prev => ({ ...prev, authKind: e.target.value }))}
                                        >
                                            <option value="password">密码认证</option>
                                            <option value="key">OpenSSH 私钥认证</option>
                                        </select>
                                    </label>
                                    {form.authKind === 'key' && (
                                        <label className="space-y-1">
                                            <span className="text-[var(--text-secondary)]">私钥口令（如未加密可留空）</span>
                                            <input
                                                type="password"
                                                className="gm-input w-full"
                                                value={form.passphrase}
                                                onChange={e => setForm(prev => ({ ...prev, passphrase: e.target.value }))}
                                                placeholder="可选"
                                            />
                                        </label>
                                    )}
                                </div>

                                {form.authKind === 'password' ? (
                                    <label className="block space-y-1">
                                        <span className="text-[var(--text-secondary)]">SSH 密码（明文存于本地 SQLite）</span>
                                        <div className="relative">
                                            <input
                                                type={showCred ? 'text' : 'password'}
                                                className="gm-input w-full pr-9 font-mono"
                                                value={form.credential}
                                                onChange={e => setForm(prev => ({ ...prev, credential: e.target.value }))}
                                                placeholder="输入 SSH 登录密码"
                                            />
                                            <button
                                                type="button"
                                                className="absolute right-2 top-1/2 -translate-y-1/2 text-[var(--text-muted)]"
                                                onClick={() => setShowCred(v => !v)}
                                                aria-label={showCred ? '隐藏密码' : '显示密码'}
                                            >
                                                {showCred ? <EyeOff size={14} /> : <Eye size={14} />}
                                            </button>
                                        </div>
                                    </label>
                                ) : (
                                    <div className="space-y-1">
                                        <div className="flex items-center justify-between">
                                            <span className="text-[var(--text-secondary)]">SSH 私钥全文</span>
                                            <button
                                                type="button"
                                                className="gm-btn gm-btn-ghost text-xs py-0.5 px-2"
                                                onClick={handleImportPrivateKeyFile}
                                            >
                                                从文件导入私钥
                                            </button>
                                        </div>
                                        <textarea
                                            rows={4}
                                            className="gm-input w-full font-mono"
                                            value={form.credential}
                                            onChange={e => setForm(prev => ({ ...prev, credential: e.target.value }))}
                                            placeholder="-----BEGIN OPENSSH PRIVATE KEY-----"
                                        />
                                        {looksLikePublicSshKey(form.credential) && (
                                            <div
                                                role="alert"
                                                className="flex items-start gap-2 rounded-md px-2.5 py-2 text-[11.5px]"
                                                style={{
                                                    background: 'var(--warning-soft)',
                                                    color: 'var(--warning)',
                                                    border: '1px solid rgba(251, 191, 36, 0.3)',
                                                }}
                                            >
                                                <ShieldAlert size={14} className="shrink-0 mt-0.5" />
                                                <span>
                                                    检测到您粘贴的似乎是 SSH 公钥（如 ssh-ed25519 / .pub）。连接服务器需要填写私钥文件（通常以 -----BEGIN OPENSSH PRIVATE KEY----- 开头）。
                                                </span>
                                            </div>
                                        )}
                                    </div>
                                )}

                                <div className="grid grid-cols-2 sm:grid-cols-4 gap-2">
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">费用金额</span>
                                        <input
                                            type="number"
                                            step="0.01"
                                            min="0"
                                            className="gm-input w-full"
                                            value={form.billingAmount}
                                            onChange={e => setForm(prev => ({ ...prev, billingAmount: e.target.value }))}
                                            placeholder="如：5.00"
                                        />
                                    </label>
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">币种</span>
                                        <select
                                            className="gm-input w-full"
                                            value={form.billingCurrency}
                                            onChange={e => setForm(prev => ({ ...prev, billingCurrency: e.target.value }))}
                                        >
                                            <option value="USD">USD</option>
                                            <option value="CNY">CNY</option>
                                        </select>
                                    </label>
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">计费周期</span>
                                        <select
                                            className="gm-input w-full"
                                            value={form.billingCycle}
                                            onChange={e => setForm(prev => ({ ...prev, billingCycle: e.target.value }))}
                                        >
                                            <option value="month">按月</option>
                                            <option value="year">按年</option>
                                            <option value="once">一次性</option>
                                        </select>
                                    </label>
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">到期日期</span>
                                        <input
                                            type="date"
                                            min={DATE_INPUT_MIN}
                                            max={DATE_INPUT_MAX}
                                            className="gm-input w-full"
                                            value={form.expiresAt}
                                            onChange={e => setForm(prev => ({
                                                ...prev,
                                                expiresAt: clampDateInputValue(e.target.value),
                                            }))}
                                            onBlur={e => setForm(prev => ({
                                                ...prev,
                                                expiresAt: finalizeDateInputValue(e.target.value),
                                            }))}
                                        />
                                    </label>
                                </div>

                                <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                                    <label className="space-y-1">
                                        <span className="text-[var(--text-secondary)]">标签</span>
                                        <input
                                            className="gm-input w-full"
                                            value={form.tags}
                                            onChange={e => setForm(prev => ({ ...prev, tags: e.target.value }))}
                                            placeholder="prod, blog"
                                        />
                                    </label>
                                    <label className="flex items-center gap-2 pt-5 cursor-pointer">
                                        <input
                                            type="checkbox"
                                            checked={form.collectEnabled}
                                            onChange={e => setForm(prev => ({ ...prev, collectEnabled: e.target.checked }))}
                                        />
                                        <span className="text-[var(--text-primary)]">纳入定期监控采集</span>
                                    </label>
                                </div>

                                <label className="block space-y-1">
                                    <span className="text-[var(--text-secondary)]">备注</span>
                                    <textarea
                                        rows={2}
                                        className="gm-input w-full"
                                        value={form.notes}
                                        onChange={e => setForm(prev => ({ ...prev, notes: e.target.value }))}
                                    />
                                </label>

                                <div className="flex justify-end gap-2 pt-2">
                                    <button type="button" className="gm-btn gm-btn-ghost" onClick={() => setFormOpen(false)}>
                                        取消
                                    </button>
                                    <button type="submit" className="gm-btn gm-btn-primary" disabled={saving}>
                                        {saving ? '保存中...' : '保存'}
                                    </button>
                                </div>
                            </form>
                        </div>
                    </div>,
                )}

            {/* 主机指纹变更重置确认弹窗 */}
            {fpResetTarget &&
                renderInBody(
                    <div className="gm-overlay" role="dialog" aria-modal="true" aria-label="重置服务器主机指纹">
                        <div className="gm-modal w-full max-w-lg p-6 space-y-4">
                            <div className="flex items-center justify-between">
                                <h2 className="text-base font-semibold text-[var(--danger)] flex items-center gap-2">
                                    <ShieldAlert size={18} />
                                    SSH 主机指纹已变更
                                </h2>
                                <button type="button" className="gm-btn gm-btn-ghost p-1" onClick={() => setFpResetTarget(null)}>
                                    <X size={16} />
                                </button>
                            </div>
                            <p className="text-xs text-[var(--text-secondary)] leading-relaxed">
                                服务器 <span className="font-mono text-[var(--text-primary)]">{fpResetTarget.server.host}:{fpResetTarget.server.port}</span> 返回的公钥指纹与此前首次信任（TOFU）记录的不一致。若您刚重装系统或更换了实例，可核对指纹后重置；否则请勿信任该连接。
                            </p>
                            <div className="rounded-lg p-3 bg-[var(--bg-elevated)] space-y-1.5 text-xs font-mono">
                                <div>此前记录：{fpResetTarget.expected || '未知'}</div>
                                <div className="text-[var(--danger)]">本次收到：{fpResetTarget.actual || '未知'}</div>
                            </div>
                            <form onSubmit={handleConfirmFingerprintReset} className="space-y-3">
                                <label className="block space-y-1 text-xs">
                                    <span className="text-[var(--text-secondary)]">
                                        请输入 <code className="font-mono text-[var(--text-primary)]">{fpResetTarget.server.host}:{fpResetTarget.server.port}</code> 以确认重置旧指纹：
                                    </span>
                                    <input
                                        className="gm-input w-full font-mono"
                                        value={fpConfirmText}
                                        onChange={e => setFpConfirmText(e.target.value)}
                                        placeholder={`${fpResetTarget.server.host}:${fpResetTarget.server.port}`}
                                    />
                                </label>
                                <div className="flex justify-end gap-2">
                                    <button type="button" className="gm-btn gm-btn-ghost" onClick={() => setFpResetTarget(null)}>
                                        取消
                                    </button>
                                    <button
                                        type="submit"
                                        className="gm-btn gm-btn-danger"
                                        disabled={
                                            fpResetting ||
                                            fpConfirmText.trim() !== `${fpResetTarget.server.host}:${fpResetTarget.server.port}`
                                        }
                                    >
                                        {fpResetting ? '重置中...' : '确认重置指纹'}
                                    </button>
                                </div>
                            </form>
                        </div>
                    </div>,
                )}

            {/* 端口与 Docker 容器只读详情抽屉 */}
            {servicesDrawerServer &&
                renderInBody(
                    <div className="gm-overlay" role="dialog" aria-modal="true" aria-label="端口与容器详情">
                        <div className="gm-modal w-full max-w-4xl max-h-[88vh] overflow-y-auto p-6 space-y-5">
                            <div className="flex items-center justify-between gap-3">
                                <div>
                                    <h2 className="text-base font-semibold text-[var(--text-primary)] flex items-center gap-2">
                                        <Network size={18} className="text-[var(--primary)]" />
                                        {servicesDrawerServer.name} — 监听端口与 Docker 容器
                                    </h2>
                                    <p className="text-xs text-[var(--text-secondary)] font-mono mt-0.5">
                                        {servicesDrawerServer.username}@{servicesDrawerServer.host}:{servicesDrawerServer.port}
                                        {servicesDrawerServer.probedAt
                                            ? ` · 采集于 ${formatDbTimestamp(servicesDrawerServer.probedAt)}`
                                            : ''}
                                    </p>
                                </div>
                                <div className="flex items-center gap-2">
                                    <button
                                        type="button"
                                        className="gm-btn gm-btn-ghost text-xs"
                                        onClick={() => handleProbeOne(servicesDrawerServer)}
                                        disabled={probingAll || probingIds.has(servicesDrawerServer.id)}
                                    >
                                        <RefreshCw
                                            size={13}
                                            className={probingIds.has(servicesDrawerServer.id) ? 'animate-spin' : ''}
                                        />
                                        立即刷新
                                    </button>
                                    <button
                                        type="button"
                                        className="gm-btn gm-btn-ghost p-1"
                                        onClick={() => setServicesDrawerServer(null)}
                                    >
                                        <X size={16} />
                                    </button>
                                </div>
                            </div>

                            {!drawerServices ? (
                                <div className="text-xs text-[var(--text-secondary)] py-6 text-center">
                                    暂无端口与容器数据，请点击「立即刷新」执行一次探测。
                                </div>
                            ) : (
                                <>
                                    {/* 监听端口表 */}
                                    <div className="space-y-2">
                                        <h3 className="text-xs font-semibold text-[var(--text-primary)] flex items-center gap-1.5">
                                            <Cpu size={14} /> 监听端口 ({drawerServices.ports.length})
                                        </h3>
                                        {drawerServices.ports.length === 0 ? (
                                            <div className="text-xs text-[var(--text-secondary)]">未检测到监听端口</div>
                                        ) : (
                                            <div className="overflow-x-auto border border-[var(--border-subtle)] rounded-lg">
                                                <table className="w-full text-xs">
                                                    <thead>
                                                        <tr className="bg-[var(--bg-elevated)] text-left text-[var(--text-secondary)]">
                                                            <th className="px-3 py-2">协议</th>
                                                            <th className="px-3 py-2">端口</th>
                                                            <th className="px-3 py-2">暴露面</th>
                                                            <th className="px-3 py-2">监听地址</th>
                                                            <th className="px-3 py-2">进程 / PID</th>
                                                        </tr>
                                                    </thead>
                                                    <tbody className="divide-y divide-[var(--border-subtle)]">
                                                        {drawerServices.ports.map((p, idx) => {
                                                            const exp = EXPOSURE_STYLE[p.exposure] || EXPOSURE_STYLE.private;
                                                            return (
                                                                <tr key={`${p.proto}-${p.port}-${idx}`}>
                                                                    <td className="px-3 py-1.5 font-mono uppercase">{p.proto}</td>
                                                                    <td className="px-3 py-1.5 font-mono font-semibold">{p.port}</td>
                                                                    <td className="px-3 py-1.5">
                                                                        <span
                                                                            className="gm-badge text-[11px]"
                                                                            style={{ background: exp.background, color: exp.color }}
                                                                        >
                                                                            {exp.label}
                                                                        </span>
                                                                    </td>
                                                                    <td className="px-3 py-1.5 font-mono">{p.address}</td>
                                                                    <td className="px-3 py-1.5 font-mono">
                                                                        {p.process ? `${p.process}${p.pid ? ` (${p.pid})` : ''}` : '-'}
                                                                    </td>
                                                                </tr>
                                                            );
                                                        })}
                                                    </tbody>
                                                </table>
                                            </div>
                                        )}
                                    </div>

                                    {/* Docker 容器表 */}
                                    <div className="space-y-2">
                                        <h3 className="text-xs font-semibold text-[var(--text-primary)] flex items-center gap-1.5">
                                            <Box size={14} /> Docker 容器 ({drawerServices.containers.length})
                                        </h3>
                                        {!drawerServices.dockerAvailable ? (
                                            <div className="text-xs text-[var(--text-secondary)] rounded-lg bg-[var(--bg-elevated)] px-3 py-2">
                                                {drawerServices.dockerReason || 'Docker 不可用'}
                                            </div>
                                        ) : drawerServices.containers.length === 0 ? (
                                            <div className="text-xs text-[var(--text-secondary)]">暂无容器实例</div>
                                        ) : (
                                            <div className="overflow-x-auto border border-[var(--border-subtle)] rounded-lg">
                                                <table className="w-full text-xs">
                                                    <thead>
                                                        <tr className="bg-[var(--bg-elevated)] text-left text-[var(--text-secondary)]">
                                                            <th className="px-3 py-2">名称</th>
                                                            <th className="px-3 py-2">镜像</th>
                                                            <th className="px-3 py-2">状态</th>
                                                            <th className="px-3 py-2">CPU / 内存</th>
                                                            <th className="px-3 py-2">端口映射</th>
                                                        </tr>
                                                    </thead>
                                                    <tbody className="divide-y divide-[var(--border-subtle)]">
                                                        {drawerServices.containers.map(c => {
                                                            const restartCount = c.restartCount ?? c.restart_count;
                                                            const memoryUsage = c.memoryUsage ?? c.memory_usage;
                                                            const ports = Array.isArray(c.ports) ? c.ports : [];
                                                            return (
                                                                <tr key={c.id || c.name}>
                                                                    <td className="px-3 py-1.5 font-medium">
                                                                        <div>{c.name}</div>
                                                                        {c.health && (
                                                                            <span className="text-[10px] text-[var(--text-secondary)]">
                                                                                健康: {c.health}
                                                                            </span>
                                                                        )}
                                                                    </td>
                                                                    <td className="px-3 py-1.5 font-mono max-w-[200px] truncate">
                                                                        {c.image}
                                                                    </td>
                                                                    <td className="px-3 py-1.5">
                                                                        <span
                                                                            className="gm-badge text-[11px]"
                                                                            style={{
                                                                                background:
                                                                                    c.state === 'running'
                                                                                        ? 'var(--success-soft)'
                                                                                        : 'var(--danger-soft)',
                                                                                color:
                                                                                    c.state === 'running'
                                                                                        ? 'var(--success)'
                                                                                        : 'var(--danger)',
                                                                            }}
                                                                        >
                                                                            {c.state}
                                                                        </span>
                                                                        {restartCount > 0 && (
                                                                            <span className="ml-1 text-[10px] text-[var(--text-secondary)]">
                                                                                重启 {restartCount} 次
                                                                            </span>
                                                                        )}
                                                                    </td>
                                                                    <td className="px-3 py-1.5 font-mono">
                                                                        {c.cpu != null ? `${c.cpu}%` : '-'} / {memoryUsage || '-'}
                                                                    </td>
                                                                    <td className="px-3 py-1.5 font-mono">
                                                                        {ports.length === 0
                                                                            ? '-'
                                                                            : ports
                                                                                  .map(p => {
                                                                                      const hp = p.hostPort ?? p.host_port;
                                                                                      const cp = p.containerPort ?? p.container_port;
                                                                                      return hp ? `${hp}->${cp}/${p.proto}` : `${cp}/${p.proto}`;
                                                                                  })
                                                                                  .join(', ')}
                                                                    </td>
                                                                </tr>
                                                            );
                                                        })}
                                                    </tbody>
                                                </table>
                                            </div>
                                        )}
                                    </div>
                                </>
                            )}
                        </div>
                    </div>,
                )}

            {/* SFTP 文件管理弹窗 */}
            {sftpServer &&
                renderInBody(
                    <div className="gm-overlay" role="dialog" aria-modal="true" aria-label="SFTP 文件管理">
                        <div className="gm-modal w-full max-w-4xl max-h-[88vh] flex flex-col p-6 space-y-4">
                            <div className="flex items-center justify-between gap-2">
                                <div>
                                    <h2 className="text-base font-semibold text-[var(--text-primary)] flex items-center gap-2">
                                        <HardDrive size={18} className="text-[var(--primary)]" />
                                        SFTP 文件管理 — {sftpServer.name}
                                    </h2>
                                    <p className="text-xs font-mono text-[var(--text-secondary)]">
                                        {sftpServer.username}@{sftpServer.host}:{sftpServer.port}
                                    </p>
                                </div>
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-ghost p-1"
                                    onClick={closeSftpBrowser}
                                >
                                    <X size={16} />
                                </button>
                            </div>

                            {/* 路径与操作栏 */}
                            <div className="flex flex-wrap items-center gap-2">
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-ghost text-xs"
                                    onClick={() => loadSftpDir(sftpServer, parentRemotePath(sftpPath))}
                                    disabled={sftpLoading || sftpBusy || sftpPath === '/'}
                                    title="上一级目录"
                                >
                                    <ArrowUp size={14} />
                                    上级
                                </button>
                                <form
                                    className="flex-1 flex items-center gap-1.5 min-w-[200px]"
                                    onSubmit={e => {
                                        e.preventDefault();
                                        loadSftpDir(sftpServer, sftpPathInput.trim() || '.');
                                    }}
                                >
                                    <input
                                        className="gm-input w-full font-mono text-xs"
                                        value={sftpPathInput}
                                        onChange={e => setSftpPathInput(e.target.value)}
                                        aria-label="远端路径"
                                    />
                                    <button type="submit" className="gm-btn gm-btn-ghost text-xs shrink-0">
                                        前往
                                    </button>
                                </form>
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-ghost text-xs"
                                    onClick={() => loadSftpDir(sftpServer, sftpPath)}
                                    disabled={sftpLoading || sftpBusy}
                                >
                                    <RefreshCw size={14} className={sftpLoading ? 'animate-spin' : ''} />
                                    刷新
                                </button>
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-ghost text-xs"
                                    onClick={() => setShowMkdirInput(v => !v)}
                                    disabled={sftpBusy}
                                >
                                    <Plus size={14} />
                                    新建目录
                                </button>
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-primary text-xs"
                                    onClick={handleSftpUpload}
                                    disabled={sftpBusy || sftpLoading}
                                >
                                    <Upload size={14} />
                                    上传文件
                                </button>
                            </div>

                            {showMkdirInput && (
                                <form onSubmit={handleSftpMkdir} className="flex items-center gap-2">
                                    <input
                                        className="gm-input flex-1 text-xs font-mono"
                                        placeholder="输入新目录名称..."
                                        value={mkdirName}
                                        onChange={e => setMkdirName(e.target.value)}
                                        autoFocus
                                    />
                                    <button type="submit" className="gm-btn gm-btn-primary text-xs" disabled={sftpBusy}>
                                        创建
                                    </button>
                                    <button
                                        type="button"
                                        className="gm-btn gm-btn-ghost text-xs"
                                        onClick={() => {
                                            setShowMkdirInput(false);
                                            setMkdirName('');
                                        }}
                                    >
                                        取消
                                    </button>
                                </form>
                            )}

                            {/* 文件列表 */}
                            <div className="flex-1 overflow-y-auto border border-[var(--border-subtle)] rounded-lg">
                                {sftpLoading ? (
                                    <div className="p-8 text-center text-xs text-[var(--text-secondary)]">
                                        正在读取远端目录...
                                    </div>
                                ) : sftpEntries.length === 0 ? (
                                    <div className="p-8 text-center text-xs text-[var(--text-secondary)]">
                                        当前目录为空
                                    </div>
                                ) : (
                                    <table className="w-full text-xs">
                                        <thead>
                                            <tr className="bg-[var(--bg-elevated)] text-left text-[var(--text-secondary)]">
                                                <th className="px-3 py-2">名称</th>
                                                <th className="px-3 py-2">大小</th>
                                                <th className="px-3 py-2 text-right">操作</th>
                                            </tr>
                                        </thead>
                                        <tbody className="divide-y divide-[var(--border-subtle)]">
                                            {sftpEntries.map(entry => (
                                                <tr key={entry.name} className="hover:bg-[var(--bg-hover)]">
                                                    <td className="px-3 py-2">
                                                        {entry.isDir ? (
                                                            <button
                                                                type="button"
                                                                className="flex items-center gap-2 font-mono text-[var(--primary)] hover:underline"
                                                                onClick={() =>
                                                                    loadSftpDir(
                                                                        sftpServer,
                                                                        joinRemotePath(sftpPath, entry.name),
                                                                    )
                                                                }
                                                            >
                                                                <Folder size={14} />
                                                                {entry.name}/
                                                            </button>
                                                        ) : (
                                                            <span className="flex items-center gap-2 font-mono text-[var(--text-primary)]">
                                                                <FileIcon size={14} className="text-[var(--text-muted)]" />
                                                                {entry.name}
                                                            </span>
                                                        )}
                                                    </td>
                                                    <td className="px-3 py-2 font-mono text-[var(--text-secondary)]">
                                                        {entry.isDir ? '-' : formatBytes(entry.size)}
                                                    </td>
                                                    <td className="px-3 py-2 text-right space-x-1.5">
                                                        {!entry.isDir && (
                                                            <button
                                                                type="button"
                                                                className="gm-btn gm-btn-ghost text-xs px-2 py-1"
                                                                onClick={() => handleSftpDownload(entry)}
                                                                disabled={sftpBusy}
                                                            >
                                                                <Download size={12} />
                                                                下载
                                                            </button>
                                                        )}
                                                        <button
                                                            type="button"
                                                            className="gm-btn gm-btn-ghost text-xs px-2 py-1 text-[var(--danger)]"
                                                            onClick={() => handleSftpRemove(entry)}
                                                            disabled={sftpBusy}
                                                        >
                                                            <Trash2 size={12} />
                                                            删除
                                                        </button>
                                                    </td>
                                                </tr>
                                            ))}
                                        </tbody>
                                    </table>
                                )}
                            </div>
                            {sftpTruncated && (
                                <p className="text-[11px] text-[var(--warning)]">
                                    目录条目超过 10,000 项，仅显示前 10,000 项。
                                </p>
                            )}
                        </div>
                    </div>,
                )}
            </div>
        </>
    );
};

export default ServersView;
