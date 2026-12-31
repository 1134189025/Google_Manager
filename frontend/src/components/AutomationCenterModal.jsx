import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
    AlertTriangle,
    Bot,
    Check,
    ChevronDown,
    ChevronRight,
    Copy,
    Dice5,
    ExternalLink,
    Eye,
    EyeOff,
    FastForward,
    Globe,
    KeyRound,
    Loader2,
    MessageSquare,
    Minimize2,
    Pause,
    Play,
    Radio,
    RefreshCw,
    RotateCcw,
    Scale,
    ShieldAlert,
    ShieldCheck,
    SkipForward,
    Square,
    UserCheck,
    X,
    Zap,
} from 'lucide-react';
import api from '../services/api';
import useBrowserStatus from '../hooks/useBrowserStatus';
import { DEFAULT_AUTOMATION_SETTINGS } from '../hooks/useBrowserAutomation';
import { confirmDialog } from '../utils/dialogs';
import { renderInBody } from '../utils/portal';
import { isTauriRuntime } from '../utils/tauriRuntime';
import { computeLocalTotp } from '../utils/totpUtils';
import { CountdownBar } from './glass';
import {
    extractPrimaryRecoveryEmail,
    formatAutomationHumanReason,
    generateClientPreviewStrongPassword,
    getAntigravityStatusMeta,
    getAutomationItemStatusMeta,
} from '../utils/accountProbeUtils';

function cleanAutomationLogText(text) {
    return String(text || '').replace(/GEMINI_OAUTH_NOT_CONFIGURED:\s*/g, '');
}

function hasGeminiOauthConfigError(item) {
    if (!item) return false;
    if (String(item.message || '').includes('GEMINI_OAUTH_NOT_CONFIGURED')) return true;
    if (Array.isArray(item.logs)) {
        return item.logs.some(line => String(line || '').includes('GEMINI_OAUTH_NOT_CONFIGURED'));
    }
    return false;
}

const AutoScrollLogBox = ({ logs }) => {
    const containerRef = useRef(null);
    const shouldStickBottomRef = useRef(true);
    const lastLogLine = logs.length > 0 ? logs[logs.length - 1] : '';

    const handleScroll = useCallback(() => {
        const el = containerRef.current;
        if (!el) return;
        const distanceToBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
        shouldStickBottomRef.current = distanceToBottom < 40;
    }, []);

    useEffect(() => {
        const el = containerRef.current;
        if (el && shouldStickBottomRef.current) {
            el.scrollTop = el.scrollHeight;
        }
    }, [logs.length, lastLogLine]);

    return (
        <div
            ref={containerRef}
            onScroll={handleScroll}
            className="mt-2 ml-7 p-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)] space-y-1 font-mono text-[10.5px] gm-text-2 overflow-y-auto"
            style={{ maxHeight: 220 }}
        >
            {logs.map((line, idx) => (
                <div key={idx} className="break-all leading-relaxed">
                    {cleanAutomationLogText(line)}
                </div>
            ))}
        </div>
    );
};

const LiveTotpCopyButton = ({ secret, copied, onCopyCode }) => {
    const [tick, setTick] = useState(() => Math.floor(Date.now() / 1000));

    useEffect(() => {
        if (!secret) return undefined;
        const refreshNow = () => setTick(Math.floor(Date.now() / 1000));
        const handleVisibility = () => {
            if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
            refreshNow();
        };
        refreshNow();
        const timer = setInterval(refreshNow, 1000);
        document.addEventListener('visibilitychange', handleVisibility);
        window.addEventListener('focus', refreshNow);
        return () => {
            clearInterval(timer);
            document.removeEventListener('visibilitychange', handleVisibility);
            window.removeEventListener('focus', refreshNow);
        };
    }, [secret]);

    const totp = useMemo(() => (secret ? computeLocalTotp(secret, tick) : null), [secret, tick]);
    if (!totp) return null;

    return (
        <button
            type="button"
            onClick={() => onCopyCode(totp.code)}
            className="gm-btn gm-btn-secondary text-[11px] py-1 px-2 inline-flex items-center gap-1.5"
            title="点击复制 6 位实时 2FA 验证码"
        >
            <span className="font-mono font-semibold" style={{ color: 'var(--primary)' }}>
                {copied ? '已复制 2FA' : `2FA ${totp.code}`}
            </span>
            <span className="font-mono text-[10px] gm-text-3 tabular-nums">{totp.expiry}s</span>
            <span className="w-8">
                <CountdownBar remaining={totp.expiry} period={30} />
            </span>
        </button>
    );
};

function summarizeUrlHost(url) {
    if (!url) return '';
    try {
        const parsed = new URL(url);
        const path = parsed.pathname && parsed.pathname !== '/' ? parsed.pathname : '';
        const compactPath = path.length > 28 ? `${path.slice(0, 28)}…` : path;
        return `${parsed.host}${compactPath}`;
    } catch {
        const text = String(url);
        return text.length > 48 ? `${text.slice(0, 48)}…` : text;
    }
}

const MODE_CARDS = [
    {
        id: 'protocol_probe',
        title: '纯协议全检',
        badge: '纯协议 · 零浏览器',
        isProtocol: true,
        subtitle: '会话核验 + 反重力 + Colab + Flow，可选订阅与家庭组',
        desc: '无需启动 Chrome，未导入 Cookie 的账号标记为需登录。会员等级只使用已有反重力 OAuth，未授权请手动授权。',
        icon: Radio,
    },
    {
        id: 'protocol_appeal',
        title: '批量协议申诉',
        badge: '纯协议 · 零浏览器',
        isProtocol: true,
        subtitle: 'Antigravity 官网 Wiz RPC + 解封表单双通路批量申诉',
        desc: '免启动 Chrome，批量执行 Antigravity 官网 Wiz RPC 与解封表单双通路申诉。',
        icon: Scale,
    },
    {
        id: 'login_only',
        title: '一键登录浏览器',
        subtitle: '自动登录 Google 账号并保存独立配置登录态',
        desc: '自动填写邮箱、密码、2FA 码与辅助邮箱；遇到人机验证码自动暂停等待人工接管，完成后后台无感扫描自动接续。',
        icon: Globe,
    },
    {
        id: 'full_probe',
        title: '一键全面检测',
        subtitle: '反重力验封与等级 + Colab CU（按需回退浏览器）+ Flow',
        desc: '会员等级只使用已有反重力 OAuth，未授权请先手动授权。Google One 订阅与家庭组可单独勾选，不参与判级。',
        icon: ShieldCheck,
    },
    {
        id: 'probe_fast_oauth',
        title: '纯 OAuth 快速复检',
        subtitle: '不弹浏览器窗口，零内存开销高速刷新',
        desc: '仅对已完成 OAuth 授权的账号走纯后台接口复检反重力、1-Token 验封与 Colab 计算单元。',
        icon: Zap,
    },
    {
        id: 'rotate_security',
        title: '改密与 2FA 设置',
        subtitle: '自动更换或新增 2FA 已暂停',
        desc: '目前无法可靠核实并同步 2FA。包含此项的任务无法启动或重跑。',
        icon: KeyRound,
    },
];

const APPEAL_MODE_OPTIONS = [
    {
        value: 'both',
        label: '双通路申诉（推荐）',
        desc: '同时执行 Antigravity 官网 Wiz RPC 与 Google Forms 解封表单',
    },
    {
        value: 'appeal',
        label: '仅官网 RPC 申诉',
        desc: '只调用 Antigravity 官网 Wiz RPC 提交解封申诉',
    },
    {
        value: 'form',
        label: '仅 Google Forms 表单',
        desc: '只通过 Google Forms 解封表单提交申诉请求',
    },
];

const isProtocolOnlyJobMode = (value) => value === 'protocol_probe' || value === 'protocol_appeal';

// 只认原任务行和同一账号的本地回执，不能把不明确的结果当作未发送。
const APPEAL_REPORT_META = {
    unconfirmed: { label: '结果未确认', tone: 'human' },
    family_restricted: { label: '家庭组受限', tone: 'human' },
    submitted: { label: '已提交审核', tone: 'muted' },
    approved: { label: '秒批解封', tone: 'muted' },
    not_banned: { label: '未封禁', tone: 'muted' },
};

function receiptUnsaved(item) {
    return [item?.message, item?.lastMessage].some(text => typeof text === 'string' && text.includes('回执未保存'));
}

function appealReportMessage({ unsaved, task, local, needsReview }) {
    const parts = [];
    if (unsaved) parts.push('本次回执未保存，请人工核对。');
    if (task) parts.push(`本次任务：${APPEAL_REPORT_META[task].label}。`);
    if (local) parts.push(`本地回执：${APPEAL_REPORT_META[local].label}。`);
    if (!unsaved && needsReview) parts.push('请人工核对。');
    parts.push('此项不参与异常重跑。');
    return parts.join('');
}

function appealReceipt(item, probesById) {
    const completed = item?.status === 'succeeded';
    if (!completed && !['failed', 'skipped', 'cancelled'].includes(item?.status)) return null;
    const unsaved = receiptUnsaved(item);
    const probe = probesById?.[item?.accountId];
    const outcome = probe?.accountId == null || probe.accountId === item?.accountId
        ? probe?.appealOutcome : null;
    const [task, local] = [item?.step, outcome].map(value => {
        const code = String(value || '').trim().toLowerCase();
        return Object.prototype.hasOwnProperty.call(APPEAL_REPORT_META, code) ? code : null;
    });
    const priority = ['unconfirmed', 'family_restricted'].find(code => code === task || code === local);
    const needsReview = Boolean(priority);
    // 完成项只补充来源差异和核对提示，不改变原任务计数。
    if (completed) {
        if (!unsaved && !needsReview && (!local || local === task)) return null;
        return { unsaved, task, local, needsReview, primary: null };
    }
    const code = priority || task || local || (unsaved ? 'unconfirmed' : null);
    if (!code) return null;
    const meta = APPEAL_REPORT_META[code];
    const source = code === task ? '本次任务' : '本地回执';
    const primary = code === 'unconfirmed' || code === 'family_restricted'
        ? meta : { ...meta, label: `${source}：${meta.label}` };
    return { unsaved, task, local, needsReview, primary };
}

function appealReportKey(job, probesById) {
    if (job?.mode !== 'protocol_appeal' || !Array.isArray(job.items)) return null;
    return JSON.stringify(job.items.map(item => [item?.accountId, item?.status, item?.step,
        appealReceipt(item, probesById), probesById?.[item?.accountId]?.appealOutcome, receiptUnsaved(item)]));
}

const DEFAULT_PROTOCOL_CONCURRENCY = 6;

const QUEUE_FILTERS = [
    { id: 'all', label: '全部' },
    { id: 'running', label: '运行中' },
    { id: 'waiting_human', label: '待人工' },
    { id: 'failed', label: '异常/跳过' },
    { id: 'succeeded', label: '已完成' },
];

const RUNNING_STATUS_SET = new Set([
    'preparing',
    'launching',
    'logging_in',
    'resuming',
    'oauth',
    'probing_antigravity',
    'probing_membership',
    'probing_colab',
    'verifying_cookie',
    'probing_flow',
    'appealing',
    'rotating_password',
    'rotating_totp',
]);

const PASSWORD_LENGTH_OPTIONS = [12, 16, 20, 24];

const ROTATE_META_STORAGE_KEY = 'gm.automation.rotateMetaByJobId';
const TOTP_BLOCK_REASON = '目前无法可靠核实并同步 2FA，本次任务未执行，请手动核对。';
const TOTP_RERUN_BLOCK_REASON = '目前无法可靠核实并同步 2FA，本次重跑未执行。原任务结果已保留，请手动核对。';

function formatRerunAlert(reason) {
    return reason === TOTP_RERUN_BLOCK_REASON ? reason : `无法重跑：${reason}`;
}

const JOB_OPTIONS_STORAGE_KEY = 'gm.automation.jobOptionsByJobId';
const VALID_APPEAL_MODES = new Set(['both', 'appeal', 'form']);

function readStoredJobOptions(jobId) {
    if (!jobId || typeof sessionStorage === 'undefined') return null;
    try {
        const raw = sessionStorage.getItem(JOB_OPTIONS_STORAGE_KEY);
        if (!raw) return null;
        const parsed = JSON.parse(raw);
        if (!parsed || typeof parsed !== 'object') return null;
        const entry = parsed[String(jobId)];
        if (!entry || typeof entry !== 'object') return null;
        const appealMode = VALID_APPEAL_MODES.has(entry.appealMode) ? entry.appealMode : null;
        return {
            appealMode,
            enableMembershipScan: typeof entry.enableMembershipScan === 'boolean' ? entry.enableMembershipScan : null,
            enableFlowProbe: typeof entry.enableFlowProbe === 'boolean' ? entry.enableFlowProbe : null,
            allowBrowserFallback: typeof entry.allowBrowserFallback === 'boolean' ? entry.allowBrowserFallback : null,
        };
    } catch {
        return null;
    }
}

function writeStoredJobOptions(jobId, opts) {
    if (!jobId || !opts || typeof sessionStorage === 'undefined') return;
    try {
        let map = {};
        try {
            const raw = sessionStorage.getItem(JOB_OPTIONS_STORAGE_KEY);
            if (raw) {
                const parsed = JSON.parse(raw);
                if (parsed && typeof parsed === 'object') map = parsed;
            }
        } catch {
            map = {};
        }
        // 严格只存非敏感协议/探测参数快照，绝不持久化任何凭据或密码
        map[String(jobId)] = {
            appealMode: VALID_APPEAL_MODES.has(opts.appealMode) ? opts.appealMode : 'both',
            enableMembershipScan: opts.enableMembershipScan === true,
            enableFlowProbe: Boolean(opts.enableFlowProbe),
            allowBrowserFallback: typeof opts.allowBrowserFallback === 'boolean' ? opts.allowBrowserFallback : null,
        };
        const keys = Object.keys(map);
        if (keys.length > 10) {
            for (const oldKey of keys.slice(0, keys.length - 10)) {
                delete map[oldKey];
            }
        }
        sessionStorage.setItem(JOB_OPTIONS_STORAGE_KEY, JSON.stringify(map));
    } catch {
        // 忽略受限存储环境
    }
}

function readStoredRotateMeta(jobId) {
    if (!jobId || typeof sessionStorage === 'undefined') return null;
    try {
        const raw = sessionStorage.getItem(ROTATE_META_STORAGE_KEY);
        if (!raw) return null;
        const parsed = JSON.parse(raw);
        if (!parsed || typeof parsed !== 'object') return null;
        const entry = parsed[String(jobId)];
        if (!entry || typeof entry !== 'object') return null;
        return {
            rotatePassword: Boolean(entry.rotatePassword),
            rotateTotp: entry.rotateTotp !== false,
            passwordMode: entry.passwordMode === 'custom' ? 'custom' : (entry.passwordMode === 'random' ? 'random' : null),
            passwordLength: entry.passwordLength != null ? Number(entry.passwordLength) || 16 : null,
            circuitBreakerThreshold: entry.circuitBreakerThreshold != null ? Number(entry.circuitBreakerThreshold) : 4,
        };
    } catch {
        return null;
    }
}

function writeStoredRotateMeta(jobId, meta) {
    if (!jobId || !meta || typeof sessionStorage === 'undefined') return;
    try {
        let map = {};
        try {
            const raw = sessionStorage.getItem(ROTATE_META_STORAGE_KEY);
            if (raw) {
                const parsed = JSON.parse(raw);
                if (parsed && typeof parsed === 'object') map = parsed;
            }
        } catch {
            map = {};
        }
        // 严格只存非敏感策略元数据，绝不持久化 customPassword 明文
        map[String(jobId)] = {
            rotatePassword: Boolean(meta.rotatePassword),
            rotateTotp: Boolean(meta.rotateTotp),
            passwordMode: meta.passwordMode === 'custom' ? 'custom' : (meta.passwordMode === 'random' ? 'random' : null),
            passwordLength: meta.passwordLength != null ? Number(meta.passwordLength) || 16 : null,
            circuitBreakerThreshold: meta.circuitBreakerThreshold != null ? Number(meta.circuitBreakerThreshold) : 4,
        };
        // 仅保留最近 10 个 jobId 记录，避免 sessionStorage 膨胀
        const keys = Object.keys(map);
        if (keys.length > 10) {
            for (const oldKey of keys.slice(0, keys.length - 10)) {
                delete map[oldKey];
            }
        }
        sessionStorage.setItem(ROTATE_META_STORAGE_KEY, JSON.stringify(map));
    } catch {
        // 忽略受限存储环境
    }
}

function validateCustomPasswordInput(value) {
    const pwd = String(value ?? '');
    if (pwd.length === 0 || pwd.trim().length === 0) {
        return '自定义密码不能为空或纯空白';
    }
    if (pwd !== pwd.trim() || /^\s|\s$/.test(pwd)) {
        return '自定义密码不能以空白字符开头或结尾';
    }
    if (/[\u0000-\u001F\u007F]/.test(pwd)) {
        return '自定义密码不能包含换行或控制字符';
    }
    if (/[^\x20-\x7E]/.test(pwd)) {
        return '自定义密码仅支持可打印 ASCII 字符（英文、数字及常用符号）';
    }
    const charLen = Array.from(pwd).length;
    if (charLen < 8) {
        return '自定义密码长度至少需要 8 个字符';
    }
    if (charLen > 100) {
        return '自定义密码长度不能超过 100 个字符';
    }
    return '';
}

function getCustomPasswordImportWarning(value) {
    const pwd = String(value ?? '');
    if (!pwd) return '';
    if (/[|<>]|--|——/.test(pwd)) {
        return '提示：密码包含 | / -- / < > 等导入分隔或标签字符，导出后重新导入时可能被误拆';
    }
    return '';
}

const DEAD_END_STEP_BADGES = {
    identity_unverifiable: '无法验证 · 已自动结束',
    security_change_blocked: '风控限制 · 已结束',
    account_disabled: '账号停用 · 已结束',
    totp_setup_required: '未开 2FA · 已结束',
    password_rejected: '密码被拒 · 已结束',
    watchdog_timeout: '超时 · 已自动退出',
    worker_aborted: '工作线程中断 · 已终止',
};

const PARTIAL_ROTATE_STEP_BADGES = {
    partial_rotated_totp_failed: '密码已改 · 2FA 待核对',
    partial_rotated_totp_cancelled: '密码已改 · 2FA 已跳过',
};

const JOB_STATUS_LABELS = {
    idle: '空闲',
    running: '运行中',
    paused: '已暂停',
    stopping: '停止中',
    completed: '已完成',
    stopped: '已停止',
};

const MODE_LABELS = {
    protocol_probe: '纯协议全检',
    protocol_appeal: '批量协议申诉',
    login_only: '一键登录浏览器',
    full_probe: '一键全面检测',
    probe_fast_oauth: '纯 OAuth 快速复检',
    rotate_security: '改密 / 换 2FA',
};

function getModeLabel(mode) {
    return MODE_LABELS[mode] || mode || '自动化任务';
}

/**
 * 后台运行悬浮进度胶囊：
 * 弹窗收起但任务仍在运行，或仍有待人工接管项时，固定于右下角呼吸提醒。
 */
export const AutomationFloatingPill = ({
    isModalOpen,
    job,
    isRunning,
    isPaused,
    waitingHumanItems = [],
    liftAboveFloatbar = false,
    onOpenModal,
}) => {
    const waitingCount = waitingHumanItems.length;
    const shouldShow = !isModalOpen && Boolean(job) && (isRunning || waitingCount > 0);
    if (!shouldShow) return null;

    const total = Number(job?.total || 0);
    const done = Number(job?.succeeded || 0) + Number(job?.skipped || 0) + Number(job?.failed || 0);
    const isHumanAlert = waitingCount > 0;
    const isProtocolJob = isProtocolOnlyJobMode(job?.mode);
    const runningLabel = isProtocolJob
        ? getModeLabel(job?.mode)
        : '浏览器自动化';

    return renderInBody(
        <button
            type="button"
            onClick={onOpenModal}
            className={`gm-auto-pill glass ${isHumanAlert ? 'is-human-alert' : ''} ${liftAboveFloatbar ? 'is-lifted' : ''}`}
            data-lens="cap"
            title={isProtocolJob ? '点击打开协议与浏览器自动化任务中心' : '点击打开浏览器自动化任务中心'}
        >
            <span className="gm-auto-pill-indicator" aria-hidden="true">
                {isHumanAlert ? (
                    <span className="gm-auto-pulse-dot" />
                ) : isPaused ? (
                    <Pause size={13} />
                ) : (
                    <Loader2 size={13} className="animate-spin" />
                )}
            </span>
            <span className="gm-auto-pill-text">
                <span className="font-semibold">
                    {isHumanAlert
                        ? `待人工验证 ${waitingCount} 个`
                        : isPaused
                            ? '自动化已暂停'
                            : runningLabel}
                </span>
                <span className="font-mono text-[11px] opacity-80">
                    {done}/{total}
                </span>
            </span>
        </button>,
    );
};

/**
 * 浏览器自动化任务中心弹窗
 */
const AutomationCenterModal = ({
    isOpen,
    onClose,
    initialMode = 'full_probe',
    scopeReady = true,
    isScopeCurrent = () => true,
    initialScope = 'filtered', // 'selected' | 'filtered' | 'all'
    initialViewMode = 'auto', // 'config' | 'monitor' | 'auto'
    singleTargetAccountId = null,
    openSeq = 0,
    selectedIds = [],
    filteredIds = [],
    allIds = [],
    allScopeReady = true, // 为 false 时 allIds 只含已加载账号，不能作为「全部账号」
    accountsById = {},
    probesById = {},
    smsCodes = {},
    onSmsRefresh,
    onOpenProbeActionUrl,
    onOpenSettings,
    onCopy,
    onNotify,
    automation,
}) => {
    const {
        job,
        settings,
        isRunning,
        isPaused,
        waitingHumanItems = [],
        startJob,
        pauseJob,
        resumeJob,
        stopJob,
        focusWindow,
        refreshState,
        scanResumeItem,
        skipItem,
    } = automation || {};

    const [viewMode, setViewMode] = useState('auto'); // 'auto' | 'config' | 'monitor'
    const [mode, setMode] = useState(initialMode);
    const [scope, setScope] = useState(initialScope);
    const [lockedSingleAccountId, setLockedSingleAccountId] = useState(singleTargetAccountId ?? null);
    const [lockedRerun, setLockedRerun] = useState(null);
    const lockedRerunIds = useMemo(() => lockedRerun?.targets.map(t => t.id), [lockedRerun]);
    const [onlyUnprocessed, setOnlyUnprocessed] = useState(false);
    const [concurrency, setConcurrency] = useState(settings?.concurrency ?? DEFAULT_AUTOMATION_SETTINGS.concurrency);
    const [closeBrowserAfterLogin, setCloseBrowserAfterLogin] = useState(
        settings?.closeBrowserAfterLogin ?? DEFAULT_AUTOMATION_SETTINGS.closeBrowserAfterLogin,
    );
    const [skipAlreadyLoggedIn, setSkipAlreadyLoggedIn] = useState(settings?.skipAlreadyLoggedIn !== false);
    const [enablePreflight, setEnablePreflight] = useState(settings?.enablePreflight !== false);
    const [enableMembershipScan, setEnableMembershipScan] = useState(settings?.enableMembershipScan === true);
    const [enableFlowProbe, setEnableFlowProbe] = useState(true);
    const [appealMode, setAppealMode] = useState('both'); // 'both' | 'appeal' | 'form'
    const [forceRecheck, setForceRecheck] = useState(false);
    const [rotatePassword, setRotatePassword] = useState(true);
    const [rotateTotp, setRotateTotp] = useState(true);
    const [passwordMode, setPasswordMode] = useState('random'); // 'random' | 'custom'
    const [passwordLength, setPasswordLength] = useState(16);
    const [customPassword, setCustomPassword] = useState('');
    const [showCustomPassword, setShowCustomPassword] = useState(false);
    const [circuitBreakerEnabled, setCircuitBreakerEnabled] = useState(true);
    const [circuitBreakerThreshold, setCircuitBreakerThreshold] = useState(4);
    const [submitting, setSubmitting] = useState(false);

    const [queueFilter, setQueueFilter] = useState('all');
    const [expandedLogIds, setExpandedLogIds] = useState(() => new Set());
    const [copiedKey, setCopiedKey] = useState('');
    const [localSmsMap, setLocalSmsMap] = useState({});
    const [localSmsLoadingMap, setLocalSmsLoadingMap] = useState({});
    const [fetchedAccountsMap, setFetchedAccountsMap] = useState({});

    const copiedTimerRef = useRef(null);
    const wasOpenRef = useRef(false);
    const lastOpenSeqRef = useRef(openSeq);
    const userEditedConfigRef = useRef(false);
    const userEditedConcurrencyRef = useRef(false);
    // 仅在内存保存最近一次 rotate_security 的策略元数据（按 jobId 索引，绝不跨任务泄漏 customPassword）
    const lastRotateMetaByJobIdRef = useRef({});
    // 仅在内存保存最近一次任务（protocol_probe / protocol_appeal / full_probe）的可选参数元数据，供重跑异常项复用
    const lastJobOptionsByJobIdRef = useRef({});
    const protocolDefaultConcurrencyRef = useRef(DEFAULT_PROTOCOL_CONCURRENCY);
    const modeRef = useRef(mode);
    modeRef.current = mode;
    const confirmingStopRef = useRef(false);
    const fetchingAccountIdsRef = useRef(new Set());
    const prevExternalSmsSigRef = useRef({});
    const onCloseRef = useRef(onClose);
    onCloseRef.current = onClose;

    const isProtocolOnlyMode = isProtocolOnlyJobMode(mode);

    const clampBrowserConcurrency = useCallback(
        (val) => Math.max(1, Math.min(8, Number(val) || DEFAULT_AUTOMATION_SETTINGS.concurrency)),
        [],
    );
    const clampProtocolConcurrency = useCallback(
        (val) => Math.max(1, Math.min(20, Number(val) || DEFAULT_PROTOCOL_CONCURRENCY)),
        [],
    );

    const clearSensitiveRotateInputs = useCallback(() => {
        setCustomPassword('');
        setShowCustomPassword(false);
    }, []);

    const resetRotateConfigToDefault = useCallback(() => {
        setRotatePassword(true);
        setRotateTotp(true);
        setPasswordMode('random');
        setPasswordLength(16);
        setCustomPassword('');
        setShowCustomPassword(false);
        setCircuitBreakerEnabled(true);
        setCircuitBreakerThreshold(4);
    }, []);

    const markConfigEdited = useCallback(() => {
        userEditedConfigRef.current = true;
    }, []);

    // 弹窗打开时加载协议引擎默认并发数（api.getProtocolSettings），回退 6（不随模式切换重复发 IPC）
    useEffect(() => {
        if (!isOpen || typeof api?.getProtocolSettings !== 'function') return undefined;
        let cancelled = false;
        Promise.resolve(api.getProtocolSettings())
            .then((res) => {
                if (cancelled) return;
                const loaded = res?.success && res.data ? res.data : null;
                if (!loaded) return;
                const nextProtoConc = clampProtocolConcurrency(loaded.concurrency);
                protocolDefaultConcurrencyRef.current = nextProtoConc;
                if (!userEditedConcurrencyRef.current && isProtocolOnlyJobMode(modeRef.current)) {
                    setConcurrency(nextProtoConc);
                }
            })
            .catch(() => {
                // 静默回退默认值 6
            });
        return () => {
            cancelled = true;
        };
    }, [isOpen, clampProtocolConcurrency]);

    const hasFinishedJob = Boolean(job && (job.status === 'completed' || job.status === 'stopped'));
    const showMonitor = viewMode === 'monitor'
        || (viewMode === 'auto' && (isRunning || waitingHumanItems.length > 0 || hasFinishedJob));
    const activeJobMode = job?.mode || mode;
    const isMonitorProtocolOnlyMode = isProtocolOnlyJobMode(activeJobMode);
    const focusTargets = useMemo(() => {
        if (!isOpen || !showMonitor || isMonitorProtocolOnlyMode || activeJobMode === 'probe_fast_oauth') return [];
        const emails = new Set();
        for (const item of job?.items || []) {
            if (item.windowOpen === true && item.email?.trim() && !/[\r\n]/.test(item.email)) {
                emails.add(item.email);
            }
        }
        return Array.from(emails, email => ({ email }));
    }, [isOpen, showMonitor, isMonitorProtocolOnlyMode, activeJobMode, job?.items]);
    // 轮询、恢复焦点和目标变更都可能接管手动查询；被取代的 null 不是查询失败。
    const windowReadRef = useRef(0);
    const readWindowStatuses = useCallback(emails => {
        windowReadRef.current++;
        return api.getBrowserStatuses(emails);
    }, []);
    const { browserStatuses, refresh: refreshWindows } = useBrowserStatus({
        accounts: focusTargets,
        getBrowserStatuses: readWindowStatuses,
        enabled: focusTargets.length > 0,
    });
    const canFocus = item => !isMonitorProtocolOnlyMode && activeJobMode !== 'probe_fast_oauth'
        && item.windowOpen === true && browserStatuses[item.email] === 'running';
    const handleFocus = async item => {
        if (!canFocus(item)) return;
        try {
            const result = await focusWindow?.(item.accountId);
            if (result?.success && result.data !== false) return;
        } catch {
            onNotify?.('未能聚焦浏览器窗口，正在重新查询窗口状态', 'warning');
        }
        await refreshWindows();
    };

    const [refreshing, setRefreshing] = useState(false);
    const refreshIdRef = useRef(0);
    const targetKey = JSON.stringify(focusTargets);
    const currentTargetKeyRef = useRef(targetKey);
    currentTargetKeyRef.current = targetKey;
    useEffect(() => {
        setRefreshing(false);
        return () => { refreshIdRef.current++; };
    }, [isOpen, openSeq, job?.jobId, showMonitor]);
    const refreshPanel = useCallback(async ({ manual = false, includeWindows = true } = {}) => {
        const id = ++refreshIdRef.current;
        const checkWindows = includeWindows && focusTargets.length > 0;
        setRefreshing(true);
        let failed = false;
        try {
            const windowRead = windowReadRef.current + 1;
            const [snapshot, windowFailed] = await Promise.all([
                refreshState?.(),
                checkWindows && refreshWindows().then(statuses =>
                    windowReadRef.current === windowRead
                    && document.visibilityState !== 'hidden'
                    && focusTargets.some(({ email }) => !statuses?.[email])),
            ]);
            failed = !Array.isArray(snapshot?.items)
                || (windowFailed && currentTargetKeyRef.current === targetKey);
        } catch {
            failed = true;
        } finally {
            if (refreshIdRef.current === id) {
                setRefreshing(false);
                if (manual && failed) onNotify?.('未能刷新全部状态，请重试', 'warning');
            }
        }
    }, [refreshState, refreshWindows, focusTargets, targetKey, onNotify]);

    // 在弹窗关闭沿清空敏感明文密码输入；在打开沿（!wasOpenRef.current && isOpen）或 openSeq 递增时完整初始化配置
    useEffect(() => {
        const closedNow = wasOpenRef.current && !isOpen;
        const openedNow = !wasOpenRef.current && isOpen;
        const seqChanged = isOpen && openSeq !== lastOpenSeqRef.current;
        wasOpenRef.current = isOpen;
        lastOpenSeqRef.current = openSeq;

        if (closedNow) {
            clearSensitiveRotateInputs();
            setLockedRerun(null);
            return;
        }
        if (!openedNow && !seqChanged) return;
        // 首次启用时窗口轮询会立即查询；面板保持打开时才需要主动补查。
        void refreshPanel({ includeWindows: !openedNow });

        userEditedConfigRef.current = false;
        userEditedConcurrencyRef.current = false;
        const nextMode = initialMode || 'full_probe';
        setMode(nextMode);
        setLockedSingleAccountId(singleTargetAccountId ?? null);
        setLockedRerun(null);
        resetRotateConfigToDefault();
        if (initialScope === 'selected') {
            setScope('selected');
        } else if (initialScope === 'filtered') {
            setScope('filtered');
        } else if (initialScope === 'all') {
            setScope('all');
        } else {
            setScope(selectedIds.length > 0 ? 'selected' : 'filtered');
        }
        setConcurrency(
            isProtocolOnlyJobMode(nextMode)
                ? clampProtocolConcurrency(protocolDefaultConcurrencyRef.current)
                : clampBrowserConcurrency(settings?.concurrency),
        );
        setCloseBrowserAfterLogin(settings?.closeBrowserAfterLogin ?? DEFAULT_AUTOMATION_SETTINGS.closeBrowserAfterLogin);
        setSkipAlreadyLoggedIn(settings?.skipAlreadyLoggedIn !== false);
        setEnablePreflight(settings?.enablePreflight !== false);
        setEnableMembershipScan(settings?.enableMembershipScan === true);
        setEnableFlowProbe(true);
        setAppealMode('both');
        setOnlyUnprocessed(false);
        setForceRecheck(false);
        setQueueFilter('all');
        const resolvedInitialView = initialViewMode === 'config' || initialViewMode === 'monitor'
            ? initialViewMode
            : 'auto';
        setViewMode(resolvedInitialView);
    }, [
        isOpen,
        openSeq,
        refreshPanel,
        initialMode,
        initialScope,
        initialViewMode,
        singleTargetAccountId,
        selectedIds.length,
        settings,
        clampBrowserConcurrency,
        clampProtocolConcurrency,
        clearSensitiveRotateInputs,
        resetRotateConfigToDefault,
    ]);

    // 任务结束时同步清理输入框中的明文自定义密码，防止跨任务残留
    const jobStatusForCleanup = job?.status;
    useEffect(() => {
        if (jobStatusForCleanup === 'completed' || jobStatusForCleanup === 'stopped') {
            clearSensitiveRotateInputs();
        }
    }, [jobStatusForCleanup, clearSensitiveRotateInputs]);

    // settings 异步加载更新时，仅在弹窗打开且用户尚未手动修改配置时同步表单字段，绝不覆盖 viewMode
    useEffect(() => {
        if (!isOpen || userEditedConfigRef.current || !settings) return;
        if (!isProtocolOnlyMode && !userEditedConcurrencyRef.current) {
            setConcurrency(clampBrowserConcurrency(settings.concurrency));
        }
        setCloseBrowserAfterLogin(settings.closeBrowserAfterLogin ?? DEFAULT_AUTOMATION_SETTINGS.closeBrowserAfterLogin);
        setSkipAlreadyLoggedIn(settings.skipAlreadyLoggedIn !== false);
        setEnablePreflight(settings.enablePreflight !== false);
        setEnableMembershipScan(settings.enableMembershipScan === true);
    }, [isOpen, settings, isProtocolOnlyMode, clampBrowserConcurrency]);

    // 弹窗打开期间注册 Escape 关闭监听（停止确认框弹出期间屏蔽 Escape 防连带关闭）
    useEffect(() => {
        if (!isOpen) return undefined;
        const onKeyDown = (e) => {
            if (e.key === 'Escape') {
                if (confirmingStopRef.current) return;
                e.preventDefault();
                onCloseRef.current?.();
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [isOpen]);

    // 双保险兜底：待人工区账号若不在 accountsById 中，自动异步按 ID 拉取一次缓存
    useEffect(() => {
        if (!isOpen || waitingHumanItems.length === 0) return undefined;
        if (typeof api?.getAccountById !== 'function') return undefined;
        let cancelled = false;
        for (const item of waitingHumanItems) {
            const id = item?.accountId;
            if (id == null) continue;
            if (accountsById[id] || fetchedAccountsMap[id] || fetchingAccountIdsRef.current.has(id)) {
                continue;
            }
            fetchingAccountIdsRef.current.add(id);
            Promise.resolve(api.getAccountById(id))
                .then((res) => {
                    if (cancelled) return;
                    const acc = res && typeof res === 'object' && 'data' in res ? res.data : res;
                    if (acc && acc.id != null) {
                        setFetchedAccountsMap(prev => ({ ...prev, [acc.id]: acc }));
                    }
                })
                .catch(() => {
                    // 静默忽略单次兜底拉取失败
                })
                .finally(() => {
                    fetchingAccountIdsRef.current.delete(id);
                });
        }
        return () => {
            cancelled = true;
        };
    }, [isOpen, waitingHumanItems, accountsById, fetchedAccountsMap]);

    useEffect(() => () => {
        if (copiedTimerRef.current) clearTimeout(copiedTimerRef.current);
    }, []);

    // 外部 smsCodes 更新（fetchedAt / code / status 变化或首次到达有效短信）时清除对应账号的 localSmsMap，避免长期遮蔽自动轮询新短信
    useEffect(() => {
        if (!smsCodes || typeof smsCodes !== 'object') return;
        const prevSigs = prevExternalSmsSigRef.current;
        const nextSigs = {};
        const changedIds = [];
        for (const [id, entry] of Object.entries(smsCodes)) {
            const sig = `${entry?.fetchedAt || ''}|${entry?.code || ''}|${entry?.status || ''}`;
            nextSigs[id] = sig;
            const hasMeaningfulExternal = Boolean(entry?.code || entry?.fetchedAt || entry?.status === 'code');
            if (
                (prevSigs[id] !== undefined && prevSigs[id] !== sig)
                || (prevSigs[id] === undefined && hasMeaningfulExternal)
            ) {
                changedIds.push(id);
            }
        }
        prevExternalSmsSigRef.current = nextSigs;
        if (changedIds.length === 0) return;
        setLocalSmsMap((prev) => {
            let mutated = false;
            const next = { ...prev };
            for (const id of changedIds) {
                if (id in next) {
                    delete next[id];
                    mutated = true;
                }
            }
            return mutated ? next : prev;
        });
    }, [smsCodes]);

    const singleTargetAccount = useMemo(() => {
        if (lockedSingleAccountId == null) return null;
        return accountsById[lockedSingleAccountId] || fetchedAccountsMap[lockedSingleAccountId] || null;
    }, [lockedSingleAccountId, accountsById, fetchedAccountsMap]);

    // 单号锁定模式下若账号不在 accountsById 中，兜底拉取一次以展示邮箱
    useEffect(() => {
        if (!isOpen || lockedSingleAccountId == null) return undefined;
        if (accountsById[lockedSingleAccountId] || fetchedAccountsMap[lockedSingleAccountId]) return undefined;
        if (fetchingAccountIdsRef.current.has(lockedSingleAccountId)) return undefined;
        if (typeof api?.getAccountById !== 'function') return undefined;
        let cancelled = false;
        const targetId = lockedSingleAccountId;
        fetchingAccountIdsRef.current.add(targetId);
        Promise.resolve(api.getAccountById(targetId))
            .then((res) => {
                if (cancelled) return;
                const acc = res && typeof res === 'object' && 'data' in res ? res.data : res;
                if (acc && acc.id != null) {
                    setFetchedAccountsMap(prev => ({ ...prev, [acc.id]: acc }));
                }
            })
            .catch(() => {
                // 静默忽略单次兜底拉取失败
            })
            .finally(() => {
                fetchingAccountIdsRef.current.delete(targetId);
            });
        return () => {
            cancelled = true;
        };
    }, [isOpen, lockedSingleAccountId, accountsById, fetchedAccountsMap]);

    const baseTargetIds = useMemo(() => {
        if (scope === 'selected') return selectedIds.length > 0 ? selectedIds : [];
        if (scope === 'filtered') return filteredIds;
        return allScopeReady ? allIds : [];
    }, [scope, selectedIds, filteredIds, allIds, allScopeReady]);

    const effectiveTargetIds = useMemo(() => {
        if (lockedSingleAccountId != null) {
            return [lockedSingleAccountId];
        }
        if (Array.isArray(lockedRerunIds) && lockedRerunIds.length > 0) {
            return lockedRerunIds;
        }
        if (!onlyUnprocessed || mode === 'rotate_security') return baseTargetIds;
        return baseTargetIds.filter((id) => {
            const p = probesById[id];
            if (mode === 'login_only') {
                return p?.browserLoginStatus !== 'logged_in';
            }
            if (mode === 'probe_fast_oauth') {
                return Boolean(p?.hasGeminiOauth || p?.hasColabOauth)
                    && (!p?.antigravityStatus || p.antigravityStatus === 'unknown');
            }
            if (mode === 'protocol_probe') {
                return !p?.antigravityStatus || p.antigravityStatus === 'unknown' || p?.flowCredits == null;
            }
            if (mode === 'protocol_appeal') {
                return !p?.appealOutcome || p.appealOutcome === 'failed';
            }
            return p?.browserLoginStatus !== 'logged_in'
                || !p?.antigravityStatus
                || p.antigravityStatus === 'unknown';
        });
    }, [lockedSingleAccountId, lockedRerunIds, baseTargetIds, onlyUnprocessed, probesById, mode]);

    const customPasswordError = useMemo(() => {
        if (!rotatePassword || passwordMode !== 'custom') return '';
        return validateCustomPasswordInput(customPassword);
    }, [rotatePassword, passwordMode, customPassword]);

    const customPasswordWarning = useMemo(() => {
        if (!rotatePassword || passwordMode !== 'custom' || customPasswordError) return '';
        return getCustomPasswordImportWarning(customPassword);
    }, [rotatePassword, passwordMode, customPassword, customPasswordError]);

    const rotateValidationError = useMemo(() => {
        if (mode !== 'rotate_security') return '';
        if (rotateTotp !== false) return TOTP_BLOCK_REASON;
        if (!rotatePassword) return '未选择变更项，无法启动任务。';
        if (customPasswordError) {
            return customPasswordError;
        }
        return '';
    }, [mode, rotatePassword, rotateTotp, customPasswordError]);

    const buildRotatePayload = useCallback(() => {
        const clampedThreshold = Math.max(2, Math.min(10, Number(circuitBreakerThreshold) || 4));
        return {
            rotatePassword: Boolean(rotatePassword),
            rotateTotp: Boolean(rotateTotp),
            passwordMode: rotatePassword ? passwordMode : null,
            customPassword: rotatePassword && passwordMode === 'custom' ? customPassword : null,
            passwordLength: rotatePassword && passwordMode === 'random' ? Number(passwordLength) || 16 : null,
            circuitBreakerThreshold: circuitBreakerEnabled ? clampedThreshold : 0,
        };
    }, [
        rotatePassword,
        rotateTotp,
        passwordMode,
        customPassword,
        passwordLength,
        circuitBreakerEnabled,
        circuitBreakerThreshold,
    ]);

    // 报告打开期间锁定原名单依据。回执晚到时拒绝旧操作，重新打开后再核对。
    const appealKey = isOpen && hasFinishedJob ? appealReportKey(job, probesById) : null;
    const [appealLock, setAppealLock] = useState(null);
    const latestAppeal = useRef(null);
    latestAppeal.current = { job, probesById, appealKey, appealLock };
    useEffect(() => {
        setAppealLock(previous => {
            if (appealKey == null) return null;
            if (previous && previous.jobId === job.jobId && previous.openSeq === openSeq) {
                return previous.key === appealKey || previous.invalid ? previous : { ...previous, invalid: true };
            }
            return { jobId: job.jobId, openSeq, key: appealKey };
        });
    }, [appealKey, job?.jobId, openSeq]);

    const rerunGuard = useMemo(() => {
        const targets = [];
        const guard = { jobId: job?.jobId, targets };
        if (!Array.isArray(job?.items)) return guard;
        const includeProbeError = job?.mode === 'full_probe'
            || job?.mode === 'probe_fast_oauth'
            || job?.mode === 'protocol_probe';
        for (const it of job.items) {
            const id = it?.accountId;
            const st = it?.status;
            if (job.mode === 'protocol_appeal' && appealReceipt(it, probesById)) continue;
            const probeStatus = includeProbeError ? probesById?.[id]?.antigravityStatus : null;
            if (
                st === 'failed'
                || st === 'cancelled'
                || st === 'skipped'
                || (includeProbeError && probeStatus === 'error')
            ) {
                targets.push({ id, email: it?.email });
            }
        }
        return guard;
    }, [job?.jobId, job?.items, job?.mode, probesById, appealKey]);
    const failedOrCancelledIds = rerunGuard.targets.map(t => t.id);

    const filteredQueueItems = useMemo(() => {
        const list = Array.isArray(job?.items) ? job.items : [];
        if (queueFilter === 'all') return list;
        if (queueFilter === 'running') {
            return list.filter(it => RUNNING_STATUS_SET.has(it.status));
        }
        if (queueFilter === 'waiting_human') {
            return list.filter(it => it.status === 'waiting_human');
        }
        if (queueFilter === 'failed') {
            return list.filter(it => it.status === 'failed' || it.status === 'cancelled' || it.status === 'skipped');
        }
        if (queueFilter === 'succeeded') {
            return list.filter(it => it.status === 'succeeded');
        }
        return list;
    }, [job?.items, queueFilter]);

    const toggleExpandLogs = useCallback((accountId) => {
        setExpandedLogIds(prev => {
            const next = new Set(prev);
            if (next.has(accountId)) next.delete(accountId);
            else next.add(accountId);
            return next;
        });
    }, []);

    const handleQuickCopy = useCallback(async (key, value, label) => {
        const text = String(value ?? '');
        if (!text) return;
        let ok = false;
        try {
            if (typeof onCopy === 'function') {
                const ret = await onCopy(text, label);
                ok = ret !== false;
            } else {
                try {
                    if (navigator?.clipboard?.writeText) {
                        await navigator.clipboard.writeText(text);
                        ok = true;
                    }
                } catch {
                    ok = false;
                }
                if (!ok && typeof document !== 'undefined') {
                    const el = document.createElement('textarea');
                    el.value = text;
                    el.style.position = 'fixed';
                    el.style.opacity = '0';
                    document.body.appendChild(el);
                    try {
                        el.select();
                        ok = Boolean(document.execCommand?.('copy'));
                    } catch {
                        ok = false;
                    } finally {
                        document.body.removeChild(el);
                    }
                }
                if (ok) {
                    onNotify?.(`已复制${label}`);
                } else {
                    onNotify?.('复制失败，请手动复制', 'error');
                }
            }
        } catch {
            ok = false;
            onNotify?.('复制失败，请手动复制', 'error');
        }
        if (ok) {
            setCopiedKey(key);
            if (copiedTimerRef.current) clearTimeout(copiedTimerRef.current);
            copiedTimerRef.current = setTimeout(() => {
                setCopiedKey('');
                copiedTimerRef.current = null;
            }, 1200);
        }
    }, [onCopy, onNotify]);

    const handleRefreshHumanSms = useCallback(async (account) => {
        if (!account?.id || !account.smsUrl) return;
        const id = account.id;
        setLocalSmsLoadingMap(prev => ({ ...prev, [id]: true }));
        try {
            if (typeof onSmsRefresh === 'function') {
                const ret = await onSmsRefresh(account);
                if (ret) return;
            }
            const res = await api.fetchSmsCode(id);
            const payload = res && typeof res === 'object' && 'data' in res && res.data
                ? res.data
                : res;
            const status = String(payload?.status || (res?.success === false ? 'error' : 'empty'));
            const isFailure = res?.success === false || status === 'error' || status === 'invalid_link';
            const errMsg = String(payload?.error || payload?.message || res?.message || '获取失败');
            if (isFailure) {
                onNotify?.(`短信验证码获取失败：${errMsg}`, 'error');
            }
            setLocalSmsMap(prev => {
                const prevEntry = prev[id] || smsCodes[id];
                const prevCode = prevEntry?.code ? String(prevEntry.code) : null;
                if (isFailure) {
                    return {
                        ...prev,
                        [id]: {
                            ...(prevEntry || {}),
                            status,
                            code: prevCode,
                            stale: Boolean(prevCode),
                            error: errMsg,
                            message: payload?.message ? String(payload.message) : (prevEntry?.message || null),
                            fetchedAt: payload?.fetchedAt ? String(payload.fetchedAt) : (prevEntry?.fetchedAt || null),
                        },
                    };
                }
                return {
                    ...prev,
                    [id]: {
                        status,
                        code: payload?.code ? String(payload.code) : null,
                        stale: false,
                        error: payload?.error ? String(payload.error) : null,
                        message: payload?.message ? String(payload.message) : null,
                        fetchedAt: payload?.fetchedAt ? String(payload.fetchedAt) : new Date().toISOString(),
                    },
                };
            });
        } catch (err) {
            const errMsg = err instanceof Error ? err.message : String(err || '获取失败');
            onNotify?.(`短信验证码获取失败：${errMsg}`, 'error');
            setLocalSmsMap(prev => {
                const prevEntry = prev[id] || smsCodes[id];
                const prevCode = prevEntry?.code ? String(prevEntry.code) : null;
                return {
                    ...prev,
                    [id]: {
                        ...(prevEntry || {}),
                        status: 'error',
                        code: prevCode,
                        stale: Boolean(prevCode),
                        error: errMsg,
                    },
                };
            });
        } finally {
            setLocalSmsLoadingMap(prev => ({ ...prev, [id]: false }));
        }
    }, [onNotify, onSmsRefresh, smsCodes]);

    const persistRotateMetaForJob = useCallback((jobId, rotateCfg) => {
        if (!jobId || !rotateCfg) return;
        const meta = {
            rotatePassword: Boolean(rotateCfg.rotatePassword),
            rotateTotp: Boolean(rotateCfg.rotateTotp),
            passwordMode: rotateCfg.passwordMode || null,
            passwordLength: rotateCfg.passwordLength ?? null,
            circuitBreakerThreshold: rotateCfg.circuitBreakerThreshold ?? 4,
        };
        lastRotateMetaByJobIdRef.current[String(jobId)] = meta;
        writeStoredRotateMeta(jobId, meta);
    }, []);

    const persistJobOptionsForJob = useCallback((jobId, opts) => {
        if (!jobId || !opts) return;
        const jobIdKey = String(jobId);
        lastJobOptionsByJobIdRef.current[jobIdKey] = {
            enablePreflight: Boolean(opts.enablePreflight),
            enableMembershipScan: Boolean(opts.enableMembershipScan),
            enableFlowProbe: Boolean(opts.enableFlowProbe),
            appealMode: VALID_APPEAL_MODES.has(opts.appealMode) ? opts.appealMode : 'both',
            allowBrowserFallback: typeof opts.allowBrowserFallback === 'boolean' ? opts.allowBrowserFallback : null,
        };
        writeStoredJobOptions(jobIdKey, {
            appealMode: opts.appealMode,
            enableMembershipScan: opts.enableMembershipScan,
            enableFlowProbe: opts.enableFlowProbe,
            allowBrowserFallback: opts.allowBrowserFallback,
        });
    }, []);

    // 旧弹窗只保留监控能力。异常项必须整组仍属于已加载账号，不能静默缩小或放大范围。
    const availableIds = useMemo(() => new Set(allIds), [allIds]);
    const targetsReady = ids => scopeReady && ids.length > 0 && ids.every(id => Number.isSafeInteger(id) && availableIds.has(id));
    const scopeWarning = !scopeReady ? '查询结果已失效，请在加载完成后重新打开任务中心' : undefined;
    const rerunWarningFor = (guard, ids) => {
        if (scopeWarning) return scopeWarning;
        if (!hasFinishedJob || typeof guard.jobId !== 'string' || !guard.jobId.trim()
            || guard.jobId !== job.jobId || !Array.isArray(job.items)) return '原报告已失效，请发起新任务';
        if (job.mode === 'rotate_security') {
            const meta = lastRotateMetaByJobIdRef.current[guard.jobId] || readStoredRotateMeta(guard.jobId);
            if (meta?.rotateTotp !== false || job.items.some(item =>
                ['partial_rotated_totp_failed', 'partial_rotated_totp_cancelled'].includes(String(item?.step || '').trim().toLowerCase())
            )) return TOTP_RERUN_BLOCK_REASON;
        }
        if (job.mode === 'protocol_appeal') {
            const latest = latestAppeal.current;
            if (!appealLock || appealLock.invalid || latest.appealLock !== appealLock
                || appealLock.jobId !== guard.jobId || appealLock.openSeq !== openSeq
                || appealLock.key !== appealKey || latest.job?.jobId !== guard.jobId
                || latest.appealKey !== appealKey || appealReportKey(latest.job, latest.probesById) !== appealKey
                || ids.length !== failedOrCancelledIds.length || ids.some((id, i) => id !== failedOrCancelledIds[i])
                || ids.some(id => latest.probesById?.[id]?.accountId != null && latest.probesById[id].accountId !== id)) {
                return '申诉记录已变化，请重新打开任务中心核对回执';
            }
        }
        const emailKey = value => typeof value === 'string'
            ? value.trim().replace(/[A-Z]/g, ch => ch.toLowerCase()) : '';
        const original = new Map(job.items.map(item => [item?.accountId, emailKey(item?.email)]));
        if (original.size !== job.items.length || new Set(ids).size !== ids.length
            || ids.length !== guard.targets.length) return '报告中的账号重复或范围冲突，请发起新任务';
        if (!targetsReady(ids)) return '部分异常账号不在当前查询结果中，请调整查询后重试';
        const seen = new Set();
        const wanted = new Set(ids);
        for (const id of allIds) {
            if (!wanted.has(id)) continue;
            if (seen.has(id)) return '当前查询结果中存在重复账号，请刷新列表';
            seen.add(id);
        }
        for (const [index, { id, email }] of guard.targets.entries()) {
            const key = emailKey(email);
            if (!key || !Number.isSafeInteger(id) || id <= 0) return '原报告缺少账号标识或邮箱，请发起新任务';
            const current = accountsById[id];
            if (id !== ids[index] || original.get(id) !== key || current?.id !== id
                || emailKey(current.email) !== key) return '账号或邮箱与原报告不一致，请核对后发起新任务';
        }
        return '';
    };
    const lockedWarning = lockedRerun && rerunWarningFor(lockedRerun, effectiveTargetIds);
    const rerunWarning = hasFinishedJob && failedOrCancelledIds.length > 0
        ? rerunWarningFor(rerunGuard, failedOrCancelledIds) : '';
    const canStart = targetsReady(effectiveTargetIds) && !lockedWarning && !submitting && !rotateValidationError;
    const canRerun = hasFinishedJob && targetsReady(failedOrCancelledIds) && !rerunWarning && !submitting;
    const handleStart = async () => {
        if (!canStart || !isScopeCurrent()) return;
        if (lockedRerun && rerunWarningFor(lockedRerun, effectiveTargetIds)) return;
        if (!isTauriRuntime()) {
            onNotify?.('浏览器自动化仅在桌面端应用中可用', 'warning');
            return;
        }
        setSubmitting(true);
        try {
            const protocolMode = isProtocolOnlyJobMode(mode);
            const resolvedConcurrency = protocolMode
                ? clampProtocolConcurrency(concurrency)
                : clampBrowserConcurrency(concurrency);
            const payload = {
                mode,
                accountIds: effectiveTargetIds,
                ...(lockedRerun ? { rerunGuard: lockedRerun } : {}),
                concurrency: resolvedConcurrency,
                closeBrowserAfterLogin: protocolMode ? false : Boolean(closeBrowserAfterLogin),
                enablePreflight: Boolean(enablePreflight),
                enableMembershipScan: Boolean(enableMembershipScan),
                skipAlreadyLoggedIn: protocolMode ? false : Boolean(skipAlreadyLoggedIn),
                forceRecheck: Boolean(forceRecheck),
                ...(mode === 'protocol_probe' || mode === 'full_probe'
                    ? { enableFlowProbe: Boolean(enableFlowProbe) }
                    : {}),
                ...(mode === 'protocol_appeal'
                    ? { appealMode }
                    : {}),
                ...(protocolMode
                    ? { allowBrowserFallback: false }
                    : mode === 'full_probe'
                        ? { allowBrowserFallback: true }
                        : {}),
            };
            let rotateCfg = null;
            if (mode === 'rotate_security') {
                rotateCfg = buildRotatePayload();
                Object.assign(payload, rotateCfg);
            }
            const res = await startJob?.(payload);
            if (res?.success) {
                if (res.data?.jobId) {
                    persistJobOptionsForJob(res.data.jobId, {
                        enablePreflight: Boolean(enablePreflight),
                        enableMembershipScan: Boolean(enableMembershipScan),
                        enableFlowProbe: Boolean(enableFlowProbe),
                        appealMode,
                        allowBrowserFallback: payload.allowBrowserFallback ?? null,
                    });
                    if (mode === 'rotate_security' && rotateCfg) {
                        persistRotateMetaForJob(res.data.jobId, rotateCfg);
                    }
                }
                // 任务启动成功后立即清空明文自定义密码与一次性重跑锁定，杜绝跨任务残留
                clearSensitiveRotateInputs();
                setLockedRerun(null);
                setViewMode('monitor');
            }
        } finally {
            setSubmitting(false);
        }
    };

    const handleRerunFailed = async () => {
        if (!canRerun || !isScopeCurrent() || rerunWarningFor(rerunGuard, failedOrCancelledIds)) return;
        if (!isTauriRuntime()) {
            onNotify?.('浏览器自动化仅在桌面端应用中可用', 'warning');
            return;
        }
        const rerunMode = job.mode || 'full_probe';
        const rerunIsProtocol = isProtocolOnlyJobMode(rerunMode);
        const memJobOpts = (job.jobId && lastJobOptionsByJobIdRef.current[String(job.jobId)]) || null;
        const storedJobOpts = job.jobId ? readStoredJobOptions(job.jobId) : null;
        const prevJobOpts = memJobOpts || storedJobOpts;

        let rotateCfg = null;
        if (rerunMode === 'rotate_security') {
            const jobIdKey = job.jobId ? String(job.jobId) : '';
            const storedMeta = (jobIdKey && lastRotateMetaByJobIdRef.current[jobIdKey])
                || readStoredRotateMeta(jobIdKey);

            // 策略缺失或未明确排除 2FA 时保留原报告，不重置选择或替换任务。
            if (storedMeta?.rotateTotp !== false) {
                onNotify?.(TOTP_RERUN_BLOCK_REASON, 'warning');
                return;
            }

            // 上次策略为自定义密码，但明文密码已在关闭/结束后清空：禁止静默退回 random，回配置页要求重输
            if (storedMeta.rotatePassword && storedMeta.passwordMode === 'custom') {
                markConfigEdited();
                setMode('rotate_security');
                setLockedSingleAccountId(null);
                setLockedRerun(rerunGuard);
                setRotatePassword(Boolean(storedMeta.rotatePassword));
                setRotateTotp(Boolean(storedMeta.rotateTotp));
                setPasswordMode('custom');
                setPasswordLength(storedMeta.passwordLength || 16);
                const threshold = Number(storedMeta.circuitBreakerThreshold);
                if (threshold === 0) {
                    setCircuitBreakerEnabled(false);
                } else {
                    setCircuitBreakerEnabled(true);
                    setCircuitBreakerThreshold(Math.max(2, Math.min(10, threshold || 4)));
                }
                clearSensitiveRotateInputs();
                setViewMode('config');
                onNotify?.(
                    '自定义密码不会持久保存，已恢复原策略并预选异常账号，请重新输入自定义密码后再执行',
                    'warning',
                );
                return;
            }

            if (!storedMeta.rotatePassword && !storedMeta.rotateTotp) {
                onNotify?.('原任务未选择变更项，无法重跑。', 'error');
                return;
            }

            rotateCfg = {
                rotatePassword: Boolean(storedMeta.rotatePassword),
                rotateTotp: Boolean(storedMeta.rotateTotp),
                passwordMode: storedMeta.rotatePassword ? 'random' : null,
                customPassword: null,
                passwordLength: storedMeta.rotatePassword ? (Number(storedMeta.passwordLength) || 16) : null,
                circuitBreakerThreshold: Number.isFinite(Number(storedMeta.circuitBreakerThreshold))
                    ? Number(storedMeta.circuitBreakerThreshold)
                    : 4,
            };
        }

        setSubmitting(true);
        try {
            const rerunEnablePreflight = memJobOpts ? Boolean(memJobOpts.enablePreflight) : Boolean(enablePreflight);
            const rerunEnableMembership = prevJobOpts?.enableMembershipScan ?? enableMembershipScan;
            const rerunEnableFlow = prevJobOpts && typeof prevJobOpts.enableFlowProbe === 'boolean'
                ? prevJobOpts.enableFlowProbe
                : Boolean(enableFlowProbe);
            const rerunAppealMode = (prevJobOpts?.appealMode && VALID_APPEAL_MODES.has(prevJobOpts.appealMode))
                ? prevJobOpts.appealMode
                : (appealMode || 'both');
            const rerunAllowBrowserFallback = prevJobOpts && typeof prevJobOpts.allowBrowserFallback === 'boolean'
                ? prevJobOpts.allowBrowserFallback
                : (rerunIsProtocol ? false : (rerunMode === 'full_probe' ? true : undefined));
            const rerunConcurrency = rerunIsProtocol
                ? clampProtocolConcurrency(job.concurrency || concurrency)
                : clampBrowserConcurrency(job.concurrency || concurrency);
            const payload = {
                mode: rerunMode,
                accountIds: failedOrCancelledIds,
                rerunGuard,
                concurrency: rerunConcurrency,
                closeBrowserAfterLogin: rerunIsProtocol ? false : Boolean(closeBrowserAfterLogin),
                enablePreflight: rerunEnablePreflight,
                enableMembershipScan: rerunEnableMembership,
                skipAlreadyLoggedIn: false,
                forceRecheck: true,
                ...(rerunMode === 'protocol_probe' || rerunMode === 'full_probe'
                    ? { enableFlowProbe: rerunEnableFlow }
                    : {}),
                ...(rerunMode === 'protocol_appeal'
                    ? { appealMode: rerunAppealMode }
                    : {}),
                ...(rerunAllowBrowserFallback !== undefined
                    ? { allowBrowserFallback: rerunAllowBrowserFallback }
                    : {}),
            };
            if (rotateCfg) {
                Object.assign(payload, rotateCfg);
            }
            const res = await startJob?.(payload);
            if (res?.success) {
                if (res.data?.jobId) {
                    persistJobOptionsForJob(res.data.jobId, {
                        enablePreflight: rerunEnablePreflight,
                        enableMembershipScan: rerunEnableMembership,
                        enableFlowProbe: rerunEnableFlow,
                        appealMode: rerunAppealMode,
                        allowBrowserFallback: rerunAllowBrowserFallback ?? null,
                    });
                    if (rotateCfg) {
                        persistRotateMetaForJob(res.data.jobId, rotateCfg);
                    }
                }
                setQueueFilter('all');
                setViewMode('monitor');
            }
        } finally {
            setSubmitting(false);
        }
    };

    const handleStopConfirm = async () => {
        if (confirmingStopRef.current) return;
        confirmingStopRef.current = true;
        const stopIsProtocol = isProtocolOnlyJobMode(job?.mode);
        try {
            const confirmed = await confirmDialog(
                stopIsProtocol
                    ? '确定要停止当前纯协议批量任务吗？\n\n未开始的排队账号将标记为已取消，进行中的请求将在当前步骤结束后停止。'
                    : '确定要停止当前浏览器自动化任务吗？\n\n未开始的排队账号将标记为已取消，正在等待人工验证的窗口将停止监控。',
                {
                    title: '停止自动化任务',
                    kind: 'warning',
                    okLabel: '确认全部停止',
                    cancelLabel: '继续执行',
                },
            );
            if (!confirmed) return;
            await stopJob?.();
        } finally {
            confirmingStopRef.current = false;
        }
    };

    if (!isOpen) return null;

    const isCurrentContextProtocol = showMonitor ? isMonitorProtocolOnlyMode : isProtocolOnlyMode;
    const modalTitle = isCurrentContextProtocol ? '协议与浏览器自动化任务中心' : '浏览器自动化任务中心';

    const total = Number(job?.total || 0);
    const doneCount = Number(job?.succeeded || 0) + Number(job?.skipped || 0) + Number(job?.failed || 0);
    const receiptCounts = new Map();
    const reclassified = { failed: 0, skipped: 0, cancelled: 0 };
    let cancelledTotal = 0;
    for (const item of job?.items || []) {
        if (item?.status === 'cancelled') cancelledTotal++;
        const receipt = job.mode === 'protocol_appeal' && appealReceipt(item, probesById);
        if (!receipt?.primary) continue;
        const { label, tone } = receipt.primary;
        const count = (receiptCounts.get(label)?.count || 0) + 1;
        receiptCounts.set(label, { tone, count });
        reclassified[item.status]++;
    }
    // 任务失败总数已包含取消项，先拆出全部取消，再分别扣除有回执的行。
    const cancelledCount = cancelledTotal - reclassified.cancelled;
    const skippedCount = Math.max(0, Number(job?.skipped || 0) - reclassified.skipped);
    const failedCount = Math.max(0, Number(job?.failed || 0) - cancelledTotal - reclassified.failed);
    const progressPct = total <= 0 ? 0 : doneCount >= total ? 100 : Math.min(99, Math.round((doneCount / total) * 100));

    return renderInBody(
        <div
            className="gm-overlay"
            role="dialog"
            aria-modal="true"
            aria-label={modalTitle}
            onClick={(e) => {
                if (e.target === e.currentTarget) onClose?.();
            }}
        >
            <div className="gm-modal w-full max-w-[780px] max-h-[90vh] flex flex-col">
                <div className="gm-modal-header">
                    <div className="flex items-center gap-2.5 min-w-0">
                        {isCurrentContextProtocol
                            ? <Radio size={18} style={{ color: 'var(--primary)' }} className="shrink-0" />
                            : <Bot size={18} style={{ color: 'var(--primary)' }} className="shrink-0" />}
                        <div className="min-w-0">
                            <div className="flex items-center gap-2 flex-wrap">
                                <h3 className="gm-title text-base truncate">{modalTitle}</h3>
                                {showMonitor && job && (
                                    <span className={`gm-auto-status-chip is-${job.status || 'idle'}`}>
                                        {getModeLabel(job.mode)} · {JOB_STATUS_LABELS[job.status] || job.status}
                                    </span>
                                )}
                            </div>
                            <p className="text-[11px] gm-text-3 mt-0.5 truncate">
                                {showMonitor
                                    ? (isMonitorProtocolOnlyMode
                                        ? `纯协议 · 零浏览器模式 · 协议并发上限 ${job?.concurrency || concurrency} 并发`
                                        : `并发上限 ${job?.concurrency || concurrency} 窗口 · 遇人机验证自动暂停等待，完成后后台自动扫描续跑`)
                                    : (isProtocolOnlyMode
                                        ? '免启动 Chrome，支持会话核验、反重力、Colab、Flow、可选订阅查询与批量申诉'
                                        : '全检时仅 Colab 按需回退浏览器；会员等级不启动浏览器，缺少反重力 OAuth 请手动授权')}
                            </p>
                        </div>
                    </div>
                    <button
                        type="button"
                        onClick={onClose}
                        className="gm-icon-btn shrink-0"
                        style={{ width: 30, height: 30 }}
                        aria-label="关闭自动化任务中心"
                    >
                        <X size={16} />
                    </button>
                </div>

                {!showMonitor ? (
                    <>
                        <div className="gm-modal-body space-y-4 overflow-y-auto">
                            {/* 模式切换卡片 */}
                            <div className="space-y-2">
                                <div className="text-xs font-semibold gm-text-2">选择执行模式</div>
                                <div className="grid grid-cols-1 md:grid-cols-2 gap-2.5">
                                    {MODE_CARDS.map((card) => {
                                        const Icon = card.icon;
                                        const active = mode === card.id;
                                        return (
                                            <button
                                                key={card.id}
                                                type="button"
                                                onClick={() => {
                                                    markConfigEdited();
                                                    const prevIsProtocol = isProtocolOnlyJobMode(mode);
                                                    const nextIsProtocol = isProtocolOnlyJobMode(card.id);
                                                    if (card.id !== 'rotate_security') {
                                                        clearSensitiveRotateInputs();
                                                    }
                                                    if (prevIsProtocol !== nextIsProtocol) {
                                                        userEditedConcurrencyRef.current = false;
                                                        setConcurrency(
                                                            nextIsProtocol
                                                                ? clampProtocolConcurrency(protocolDefaultConcurrencyRef.current)
                                                                : clampBrowserConcurrency(settings?.concurrency),
                                                        );
                                                    }
                                                    setMode(card.id);
                                                }}
                                                className={`gm-auto-mode-card ${active ? 'is-active' : ''}`}
                                            >
                                                <div className="flex items-center justify-between gap-2">
                                                    <span className="inline-flex items-center gap-1.5 text-xs font-semibold flex-wrap">
                                                        <Icon size={15} style={{ color: active ? 'var(--primary)' : 'var(--text-2)' }} />
                                                        <span>{card.title}</span>
                                                        {card.badge && (
                                                            <span
                                                                className="inline-flex items-center px-1.5 py-0.5 rounded-full text-[10px] font-medium border border-[var(--primary)]/35 bg-[var(--primary)]/10"
                                                                style={{ color: 'var(--primary)' }}
                                                            >
                                                                {card.badge}
                                                            </span>
                                                        )}
                                                    </span>
                                                    {active && <Check size={14} style={{ color: 'var(--primary)' }} className="shrink-0" />}
                                                </div>
                                                <div className="text-[11px] font-medium gm-text-2 mt-1.5 leading-snug">
                                                    {card.subtitle}
                                                </div>
                                                <p className="text-[10.5px] gm-text-3 mt-1.5 leading-relaxed">
                                                    {card.desc}
                                                </p>
                                            </button>
                                        );
                                    })}
                                </div>
                            </div>

                            {/* 目标范围 */}
                            <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                                <div className="flex items-center justify-between gap-2 flex-wrap">
                                    <span className="text-xs font-semibold">目标账号范围</span>
                                    <span className="text-[11px] font-mono gm-text-2">
                                        预计处理 <strong style={{ color: 'var(--primary)' }}>{effectiveTargetIds.length}</strong> 个账号
                                    </span>
                                </div>
                                {lockedSingleAccountId != null ? (
                                    <div className="flex items-center justify-between gap-2.5 flex-wrap px-3 py-2 rounded-lg border border-[var(--primary)]/35 bg-[var(--primary)]/10">
                                        <div className="flex items-center gap-2 min-w-0">
                                            {(() => {
                                                const ActiveModeIcon = MODE_CARDS.find(c => c.id === mode)?.icon || KeyRound;
                                                return <ActiveModeIcon size={14} style={{ color: 'var(--primary)' }} className="shrink-0" />;
                                            })()}
                                            <span className="text-xs gm-text-1 truncate">
                                                当前目标：单个账号{' '}
                                                <strong className="font-mono">
                                                    {singleTargetAccount?.email || `账号 #${lockedSingleAccountId}`}
                                                </strong>
                                            </span>
                                        </div>
                                        <button
                                            type="button"
                                            onClick={() => {
                                                markConfigEdited();
                                                setLockedSingleAccountId(null);
                                            }}
                                            className="gm-btn gm-btn-secondary text-[11px] py-1 px-2 shrink-0"
                                        >
                                            切回批量范围
                                        </button>
                                    </div>
                                ) : Array.isArray(lockedRerunIds) && lockedRerunIds.length > 0 ? (
                                    <div className="flex items-center justify-between gap-2.5 flex-wrap px-3 py-2 rounded-lg border border-[var(--primary)]/35 bg-[var(--primary)]/10">
                                        <div className="flex items-center gap-2 min-w-0">
                                            <RotateCcw size={14} style={{ color: 'var(--primary)' }} className="shrink-0" />
                                            <span className="text-xs gm-text-1 truncate">
                                                已预选上次异常账号（共 <strong className="font-mono">{lockedRerunIds.length}</strong> 个），请确认策略后启动
                                            </span>
                                        </div>
                                        <button
                                            type="button"
                                            onClick={() => {
                                                markConfigEdited();
                                                setLockedRerun(null);
                                            }}
                                            className="gm-btn gm-btn-secondary text-[11px] py-1 px-2 shrink-0"
                                        >
                                            改选其他范围
                                        </button>
                                    </div>
                                ) : (
                                    <div className="space-y-2">
                                        <div className="flex items-center gap-3 flex-wrap">
                                            {selectedIds.length > 0 && (
                                                <label className="inline-flex items-center gap-1.5 text-xs cursor-pointer">
                                                    <input
                                                        type="radio"
                                                        name="autoScope"
                                                        value="selected"
                                                        checked={scope === 'selected'}
                                                        onChange={() => {
                                                            markConfigEdited();
                                                            setScope('selected');
                                                        }}
                                                    />
                                                    <span>选中账号 ({selectedIds.length} 个)</span>
                                                </label>
                                            )}
                                            <label className="inline-flex items-center gap-1.5 text-xs cursor-pointer">
                                                <input
                                                    type="radio"
                                                    name="autoScope"
                                                    value="filtered"
                                                    checked={scope === 'filtered'}
                                                    onChange={() => {
                                                        markConfigEdited();
                                                        setScope('filtered');
                                                    }}
                                                />
                                                <span>当前筛选 ({filteredIds.length} 个)</span>
                                            </label>
                                            <label className="inline-flex items-center gap-1.5 text-xs cursor-pointer">
                                                <input
                                                    type="radio"
                                                    name="autoScope"
                                                    value="all"
                                                    checked={scope === 'all'}
                                                    disabled={!allScopeReady}
                                                    onChange={() => {
                                                        markConfigEdited();
                                                        setScope('all');
                                                    }}
                                                />
                                                <span>{allScopeReady ? `全部账号 (${allIds.length} 个)` : '全部账号（不可用）'}</span>
                                            </label>
                                        </div>
                                        {!allScopeReady && (
                                            <div className="text-[11px] text-amber-500">
                                                完整账号列表加载失败，暂不能选择「全部账号」。请关闭后清空或重新搜索，再打开任务中心。
                                            </div>
                                        )}
                                        {scope === 'selected' && selectedIds.length === 0 && (
                                            <div className="text-[11px] text-amber-500">
                                                当前已勾选账号列表为空，请重新勾选账号或切换到「当前筛选 / 全部账号」后再启动。
                                            </div>
                                        )}
                                    </div>
                                )}

                                {mode !== 'rotate_security' && (
                                    <div className="pt-1 border-t border-[var(--border-light)] flex items-center justify-between gap-3 flex-wrap">
                                        {lockedSingleAccountId == null && !(Array.isArray(lockedRerunIds) && lockedRerunIds.length > 0) && (
                                            <label className="inline-flex items-center gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={onlyUnprocessed}
                                                    onChange={(e) => {
                                                        markConfigEdited();
                                                        setOnlyUnprocessed(e.target.checked);
                                                    }}
                                                    className="gm-checkbox"
                                                />
                                                <span>仅处理未登录 / 未检测账号</span>
                                            </label>
                                        )}
                                        {mode !== 'login_only' && (
                                            <label className="inline-flex items-center gap-2 text-xs cursor-pointer">
                                                <input
                                                    type="checkbox"
                                                    checked={forceRecheck}
                                                    onChange={(e) => {
                                                        markConfigEdited();
                                                        setForceRecheck(e.target.checked);
                                                    }}
                                                    className="gm-checkbox"
                                                />
                                                <span>强制重检（忽略近期检测缓存）</span>
                                            </label>
                                        )}
                                    </div>
                                )}
                            </div>

                            {/* 自动改密 / 换 2FA 专属配置卡片 */}
                            {mode === 'rotate_security' && (
                                <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-3">
                                    <div className="flex items-center justify-between gap-2 flex-wrap">
                                        <div className="flex items-center gap-1.5 text-xs font-semibold">
                                            <KeyRound size={14} style={{ color: 'var(--primary)' }} />
                                            <span>改密与 2FA 换绑策略</span>
                                        </div>
                                        <span className="text-[11px] gm-text-3">自动更换或新增 2FA 已暂停</span>
                                    </div>

                                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5">
                                        <label className="flex items-start gap-2 text-xs cursor-pointer">
                                            <input
                                                type="checkbox"
                                                checked={rotatePassword}
                                                onChange={(e) => {
                                                    markConfigEdited();
                                                    setRotatePassword(e.target.checked);
                                                }}
                                                className="gm-checkbox mt-0.5"
                                            />
                                            <span>
                                                <span className="font-medium block">修改 Google 登录密码</span>
                                                <span className="text-[10.5px] gm-text-3">结果未确认时保留本地旧密码，请手动核对</span>
                                            </span>
                                        </label>
                                        <label className="flex items-start gap-2 text-xs cursor-pointer">
                                            <input
                                                type="checkbox"
                                                checked={rotateTotp}
                                                onChange={(e) => {
                                                    markConfigEdited();
                                                    setRotateTotp(e.target.checked);
                                                }}
                                                className="gm-checkbox mt-0.5"
                                            />
                                            <span>
                                                <span className="font-medium block">更换 / 新增 Authenticator 2FA 密钥</span>
                                                <span className="text-[10.5px] gm-text-3">勾选后整项任务无法启动，密码也不会修改</span>
                                            </span>
                                        </label>
                                    </div>

                                    {(rotateTotp !== false || !rotatePassword) && (
                                        <div role="alert" className="flex items-center gap-1.5 text-[11px] text-red-500 font-medium">
                                            <AlertTriangle size={13} className="shrink-0" />
                                            <span>{rotateValidationError}</span>
                                        </div>
                                    )}

                                    {rotatePassword && (
                                        <div className="pt-2.5 border-t border-[var(--border-light)] space-y-2.5">
                                            <div className="text-[11.5px] font-semibold gm-text-2">新密码策略</div>
                                            <div className="space-y-2">
                                                <div className="flex items-center justify-between gap-2 flex-wrap">
                                                    <label className="inline-flex items-center gap-2 text-xs cursor-pointer">
                                                        <input
                                                            type="radio"
                                                            name="rotatePasswordMode"
                                                            value="random"
                                                            checked={passwordMode === 'random'}
                                                            onChange={() => {
                                                                markConfigEdited();
                                                                setPasswordMode('random');
                                                            }}
                                                        />
                                                        <span>每号生成独立随机强密码（推荐）</span>
                                                    </label>
                                                    {passwordMode === 'random' && (
                                                        <div className="inline-flex items-center gap-1" role="group" aria-label="随机密码长度">
                                                            <span className="text-[11px] gm-text-3 mr-1">长度</span>
                                                            {PASSWORD_LENGTH_OPTIONS.map((len) => (
                                                                <button
                                                                    key={len}
                                                                    type="button"
                                                                    onClick={() => {
                                                                        markConfigEdited();
                                                                        setPasswordLength(len);
                                                                    }}
                                                                    className={`gm-filter-pill text-[11px] font-mono ${passwordLength === len ? 'is-active' : ''}`}
                                                                >
                                                                    {len} 位
                                                                </button>
                                                            ))}
                                                        </div>
                                                    )}
                                                </div>

                                                <div className="space-y-2">
                                                    <label className="inline-flex items-center gap-2 text-xs cursor-pointer">
                                                        <input
                                                            type="radio"
                                                            name="rotatePasswordMode"
                                                            value="custom"
                                                            checked={passwordMode === 'custom'}
                                                            onChange={() => {
                                                                markConfigEdited();
                                                                setPasswordMode('custom');
                                                            }}
                                                        />
                                                        <span>统一修改为指定自定义密码</span>
                                                    </label>

                                                    {passwordMode === 'custom' && (
                                                        <div className="pl-5 space-y-1.5">
                                                            <div className="flex items-center gap-1.5">
                                                                <div className="relative flex-1 min-w-0">
                                                                    <input
                                                                        type={showCustomPassword ? 'text' : 'password'}
                                                                        value={customPassword}
                                                                        onChange={(e) => {
                                                                            markConfigEdited();
                                                                            setCustomPassword(e.target.value);
                                                                        }}
                                                                        placeholder="请输入至少 8 位强密码"
                                                                        autoComplete="new-password"
                                                                        className="gm-input w-full pr-9 text-xs font-mono"
                                                                        aria-label="自定义新密码"
                                                                    />
                                                                    <button
                                                                        type="button"
                                                                        onClick={() => setShowCustomPassword(prev => !prev)}
                                                                        className="gm-icon-btn absolute right-1.5 top-1/2 -translate-y-1/2"
                                                                        style={{ width: 24, height: 24 }}
                                                                        aria-label={showCustomPassword ? '隐藏自定义密码' : '显示自定义密码'}
                                                                        title={showCustomPassword ? '隐藏密码' : '显示密码'}
                                                                    >
                                                                        {showCustomPassword ? <EyeOff size={13} /> : <Eye size={13} />}
                                                                    </button>
                                                                </div>
                                                                <button
                                                                    type="button"
                                                                    onClick={() => {
                                                                        markConfigEdited();
                                                                        setCustomPassword(generateClientPreviewStrongPassword(passwordLength));
                                                                        setShowCustomPassword(true);
                                                                    }}
                                                                    className="gm-btn gm-btn-secondary text-xs shrink-0"
                                                                    title="生成一组含大小写字母、数字与符号的安全随机密码并填入"
                                                                >
                                                                    <Dice5 size={13} />
                                                                    <span>随机填充</span>
                                                                </button>
                                                            </div>
                                                            {customPasswordError ? (
                                                                <div className="text-[11px] text-red-500">
                                                                    {customPasswordError}
                                                                </div>
                                                            ) : customPasswordWarning ? (
                                                                <div className="text-[11px] text-amber-500">
                                                                    {customPasswordWarning}
                                                                </div>
                                                            ) : (
                                                                <div className="text-[10.5px] gm-text-3">
                                                                    8~100 位可打印 ASCII 字符，不能以空格开头或结尾（关闭弹窗后自动清空，不会持久化）
                                                                </div>
                                                            )}
                                                        </div>
                                                    )}
                                                </div>
                                            </div>
                                        </div>
                                    )}

                                    <div className="pt-2.5 border-t border-[var(--border-light)] flex items-start justify-between gap-3 flex-wrap">
                                        <label className="flex items-start gap-2 text-xs cursor-pointer flex-1 min-w-[220px]">
                                            <input
                                                type="checkbox"
                                                checked={circuitBreakerEnabled}
                                                onChange={(e) => {
                                                    markConfigEdited();
                                                    setCircuitBreakerEnabled(e.target.checked);
                                                }}
                                                className="gm-checkbox mt-0.5"
                                            />
                                            <span>
                                                <span className="font-medium block">连续风控自动暂停保护</span>
                                                <span className="text-[10.5px] gm-text-3">
                                                    连续 {circuitBreakerThreshold} 个账号遇「无法验证身份」或安全拦截时自动暂停队列，方便换 IP 后继续
                                                </span>
                                            </span>
                                        </label>
                                        {circuitBreakerEnabled && (
                                            <div className="flex items-center gap-1.5 shrink-0">
                                                <span className="text-[11px] gm-text-3">熔断阈值</span>
                                                <select
                                                    value={circuitBreakerThreshold}
                                                    onChange={(e) => {
                                                        markConfigEdited();
                                                        setCircuitBreakerThreshold(Number(e.target.value));
                                                    }}
                                                    aria-label="连续风控熔断阈值"
                                                    className="gm-input text-xs py-1 px-2 font-mono w-auto"
                                                >
                                                    {[2, 3, 4, 5, 6, 7, 8, 9, 10].map((n) => (
                                                        <option key={n} value={n}>
                                                            连续 {n} 次
                                                        </option>
                                                    ))}
                                                </select>
                                            </div>
                                        )}
                                    </div>

                                    <div className="flex items-start gap-2 px-3 py-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)] text-[11px] gm-text-2 leading-relaxed">
                                        <ShieldCheck size={14} style={{ color: 'var(--primary)' }} className="shrink-0 mt-0.5" />
                                        <span>
                                            包含 2FA 变更的任务不会执行。仅改密任务启动前会备份数据库，结果未确认时请手动核对。
                                        </span>
                                    </div>
                                </div>
                            )}

                            {/* 批量协议申诉专属配置卡片 */}
                            {mode === 'protocol_appeal' && (
                                <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-2.5">
                                    <div className="flex items-center justify-between gap-2 flex-wrap">
                                        <div className="flex items-center gap-1.5 text-xs font-semibold">
                                            <Scale size={14} style={{ color: 'var(--primary)' }} />
                                            <span>申诉通路策略</span>
                                        </div>
                                        <span className="text-[11px] gm-text-3">纯协议直连执行，无需启动浏览器窗口</span>
                                    </div>
                                    <div className="space-y-2">
                                        {APPEAL_MODE_OPTIONS.map((opt) => (
                                            <label
                                                key={opt.value}
                                                className="flex items-start gap-2 text-xs cursor-pointer"
                                            >
                                                <input
                                                    type="radio"
                                                    name="protocolAppealMode"
                                                    value={opt.value}
                                                    checked={appealMode === opt.value}
                                                    onChange={() => {
                                                        markConfigEdited();
                                                        setAppealMode(opt.value);
                                                    }}
                                                    className="mt-0.5"
                                                />
                                                <span>
                                                    <span className="font-medium block">{opt.label}</span>
                                                    <span className="text-[10.5px] gm-text-3">{opt.desc}</span>
                                                </span>
                                            </label>
                                        ))}
                                    </div>
                                </div>
                            )}

                            {/* 运行参数区 */}
                            <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-3">
                                <div className="flex items-center justify-between gap-3">
                                    <div>
                                        <div className="text-xs font-semibold">
                                            {isProtocolOnlyMode ? '协议并发数' : '并发窗口数'}
                                        </div>
                                        <div className="text-[11px] gm-text-3">
                                            {isProtocolOnlyMode
                                                ? '纯协议零浏览器开销，支持 1~20 高并发；默认读取协议设置（回退 6 并发）'
                                                : '建议 2~4 并发最稳定，过高可能触发风控或内存紧张'}
                                        </div>
                                    </div>
                                    <div className="flex items-center gap-2.5 shrink-0">
                                        <input
                                            type="range"
                                            min={1}
                                            max={isProtocolOnlyMode ? 20 : 8}
                                            step={1}
                                            value={concurrency}
                                            onChange={(e) => {
                                                markConfigEdited();
                                                userEditedConcurrencyRef.current = true;
                                                setConcurrency(Number(e.target.value));
                                            }}
                                            className="w-32 accent-[var(--primary)] cursor-pointer"
                                            aria-label={isProtocolOnlyMode ? '协议并发数' : '并发窗口数'}
                                        />
                                        <span className="font-mono text-xs font-semibold px-2 py-0.5 rounded bg-[var(--bg-surface)] border border-[var(--border-light)] tabular-nums min-w-[52px] text-center">
                                            {isProtocolOnlyMode ? `${concurrency} 并发` : `${concurrency} 窗口`}
                                        </span>
                                    </div>
                                </div>

                                {mode !== 'protocol_appeal' && (
                                    <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5 pt-2 border-t border-[var(--border-light)]">
                                        {!isProtocolOnlyMode && mode !== 'probe_fast_oauth' && (
                                            <>
                                                <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                    <input
                                                        type="checkbox"
                                                        checked={closeBrowserAfterLogin}
                                                        onChange={(e) => {
                                                            markConfigEdited();
                                                            setCloseBrowserAfterLogin(e.target.checked);
                                                        }}
                                                        className="gm-checkbox mt-0.5"
                                                    />
                                                    <span>
                                                        <span className="font-medium block">登录后自动关闭浏览器省内存</span>
                                                        <span className="text-[10.5px] gm-text-3">单号完成后自动退出独立浏览器进程</span>
                                                    </span>
                                                </label>
                                                {mode === 'login_only' && (
                                                    <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                        <input
                                                            type="checkbox"
                                                            checked={skipAlreadyLoggedIn}
                                                            onChange={(e) => {
                                                                markConfigEdited();
                                                                setSkipAlreadyLoggedIn(e.target.checked);
                                                            }}
                                                            className="gm-checkbox mt-0.5"
                                                        />
                                                        <span>
                                                            <span className="font-medium block">跳过已登录账号</span>
                                                            <span className="text-[10.5px] gm-text-3">
                                                                复用已有登录态，不重复输入密码与 2FA
                                                            </span>
                                                        </span>
                                                    </label>
                                                )}
                                            </>
                                        )}
                                        {(mode === 'full_probe' || mode === 'probe_fast_oauth' || mode === 'protocol_probe') && (
                                            <>
                                                <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                    <input
                                                        type="checkbox"
                                                        checked={enablePreflight}
                                                        onChange={(e) => {
                                                            markConfigEdited();
                                                            setEnablePreflight(e.target.checked);
                                                        }}
                                                        className="gm-checkbox mt-0.5"
                                                    />
                                                    <span>
                                                        <span className="font-medium block">启用 1-Token 推理验封</span>
                                                        <span className="text-[10.5px] gm-text-3">用极小探测请求精准核验反重力静默封禁</span>
                                                    </span>
                                                </label>
                                                {(mode === 'full_probe' || mode === 'protocol_probe') && (
                                                    <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                        <input
                                                            type="checkbox"
                                                            checked={enableMembershipScan}
                                                            onChange={(e) => {
                                                                markConfigEdited();
                                                                setEnableMembershipScan(e.target.checked);
                                                            }}
                                                            className="gm-checkbox mt-0.5"
                                                        />
                                                        <span>
                                                            <span className="font-medium block">
                                                                通过协议更新 Google One 订阅与家庭组
                                                            </span>
                                                            <span className="text-[10.5px] gm-text-3">
                                                                自动识别家主 / 成员角色、成员人数与订阅方案
                                                            </span>
                                                        </span>
                                                    </label>
                                                )}
                                                {(mode === 'full_probe' || mode === 'protocol_probe') && (
                                                    <label className="flex items-start gap-2 text-xs cursor-pointer">
                                                        <input
                                                            type="checkbox"
                                                            checked={enableFlowProbe}
                                                            onChange={(e) => {
                                                                markConfigEdited();
                                                                setEnableFlowProbe(e.target.checked);
                                                            }}
                                                            className="gm-checkbox mt-0.5"
                                                        />
                                                        <span>
                                                            <span className="font-medium block">采集 Google Flow 积分</span>
                                                            <span className="text-[10.5px] gm-text-3">
                                                                纯协议查询 Flow 剩余积分、订阅/充值额度与刷新时间
                                                            </span>
                                                        </span>
                                                    </label>
                                                )}
                                            </>
                                        )}
                                    </div>
                                )}

                                {mode === 'full_probe' && (
                                    <div className="flex items-start gap-2 px-3 py-2 rounded-lg bg-[var(--bg-surface)] border border-[var(--border-light)] text-[11px] gm-text-2 leading-relaxed">
                                        <Radio size={14} style={{ color: 'var(--primary)' }} className="shrink-0 mt-0.5" />
                                        <span>
                                            仅 Colab 按需回退浏览器；会员等级不启动浏览器。缺少反重力 OAuth 时，请在账号详情手动授权后重跑。
                                        </span>
                                    </div>
                                )}
                            </div>
                        </div>

                        {lockedWarning && (
                            <p role="alert" className="px-5 py-2 text-xs gm-text-1">{formatRerunAlert(lockedWarning)}</p>
                        )}
                        <div className="gm-modal-footer justify-between">
                            <div>
                                {hasFinishedJob && (
                                    <button
                                        type="button"
                                        onClick={() => setViewMode('monitor')}
                                        className="gm-btn gm-btn-secondary text-xs"
                                    >
                                        查看上次任务报告
                                    </button>
                                )}
                            </div>
                            <div className="flex items-center gap-2">
                                <button
                                    type="button"
                                    onClick={onClose}
                                    className="gm-btn gm-btn-secondary text-xs"
                                >
                                    取消
                                </button>
                                <button
                                    type="button"
                                    disabled={!canStart}
                                    onClick={handleStart}
                                    className="gm-btn gm-btn-primary text-xs"
                                    title={lockedWarning || scopeWarning || rotateValidationError || undefined}
                                >
                                    {submitting ? <Loader2 size={14} className="animate-spin" /> : <Play size={14} />}
                                    <span>开始执行（{effectiveTargetIds.length} 个账号）</span>
                                </button>
                            </div>
                        </div>
                    </>
                ) : (
                    <>
                        <div className="gm-modal-body space-y-3.5 overflow-y-auto">
                            {/* 批量风控熔断告警横幅 */}
                            {job?.status === 'paused' && job?.pauseReason === 'circuit_breaker' && (
                                <div
                                    role="alert"
                                    className="p-3.5 rounded-xl border border-amber-500/60 bg-amber-500/15 flex items-start justify-between gap-3 flex-wrap"
                                >
                                    <div className="flex items-start gap-2.5 min-w-0 flex-1">
                                        <ShieldAlert size={18} className="text-amber-500 shrink-0 mt-0.5" />
                                        <div className="min-w-0">
                                            <div className="text-xs font-semibold text-amber-700 dark:text-amber-300">
                                                已触发批量风控熔断 · 队列自动暂停
                                            </div>
                                            <p className="text-[11.5px] gm-text-2 mt-1 leading-relaxed break-words">
                                                {job.pauseMessage || '连续多个账号触发 Google 安全验证拦截，已自动暂停剩余队列。建议更换出口 IP 或等待片刻后再恢复执行。'}
                                            </p>
                                        </div>
                                    </div>
                                    <button
                                        type="button"
                                        onClick={() => resumeJob?.()}
                                        className="gm-btn gm-btn-primary text-xs shrink-0"
                                    >
                                        <Play size={13} />
                                        <span>我已更换 IP，恢复执行</span>
                                    </button>
                                </div>
                            )}

                            {/* 顶部进度总览与控制栏 */}
                            <div className="p-3.5 rounded-xl bg-[var(--bg-elevated)] border border-[var(--border-light)] space-y-3">
                                <div className="flex items-center justify-between gap-2 flex-wrap">
                                    <div className="flex items-center gap-2 flex-wrap">
                                        <span className="gm-auto-count-badge is-running">
                                            运行中 <strong className="font-mono">{job?.running || 0}</strong>
                                        </span>
                                        <span className={`gm-auto-count-badge is-human ${waitingHumanItems.length > 0 ? 'has-alert' : ''}`}>
                                            待人工 <strong className="font-mono">{waitingHumanItems.length}</strong>
                                        </span>
                                        <span className="gm-auto-count-badge is-success">
                                            已完成 <strong className="font-mono">{job?.succeeded || 0}</strong>
                                        </span>
                                        <span className="gm-auto-count-badge is-muted">
                                            已跳过 <strong className="font-mono">{skippedCount}</strong>
                                        </span>
                                        {Array.from(receiptCounts, ([label, { tone, count }]) => (
                                            <span key={label} className={`gm-auto-count-badge ${tone === 'human' ? 'is-human has-alert' : 'is-muted'}`}>
                                                {label} <strong className="font-mono">{count}</strong>
                                            </span>
                                        ))}
                                        <span className="gm-auto-count-badge is-error">
                                            失败 <strong className="font-mono">{failedCount}</strong>
                                        </span>
                                        {cancelledCount > 0 && (
                                            <span className="gm-auto-count-badge is-muted">
                                                已取消 <strong className="font-mono">{cancelledCount}</strong>
                                            </span>
                                        )}
                                    </div>

                                    <div className="flex items-center gap-1.5 flex-wrap">
                                        <button
                                            type="button"
                                            onClick={() => refreshPanel({ manual: true })}
                                            disabled={refreshing}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                            title="刷新任务与窗口状态"
                                        >
                                            <RefreshCw size={13} className={refreshing ? 'animate-spin' : ''} />
                                            <span>刷新</span>
                                        </button>
                                        {isRunning && (
                                            <>
                                                <button
                                                    type="button"
                                                    onClick={isPaused ? resumeJob : pauseJob}
                                                    className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                                >
                                                    {isPaused ? <Play size={13} /> : <Pause size={13} />}
                                                    <span>{isPaused ? '继续' : '暂停'}</span>
                                                </button>
                                                <button
                                                    type="button"
                                                    onClick={handleStopConfirm}
                                                    className="gm-btn gm-btn-danger text-xs py-1 px-2.5"
                                                >
                                                    <Square size={12} />
                                                    <span>全部停止</span>
                                                </button>
                                            </>
                                        )}
                                        <button
                                            type="button"
                                            onClick={onClose}
                                            className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                            title="收起弹窗，任务将在后台持续运行并在右下角显示进度胶囊"
                                        >
                                            <Minimize2 size={13} />
                                            <span>后台运行</span>
                                        </button>
                                    </div>
                                </div>

                                <div className="space-y-1">
                                    <div className="flex items-center justify-between text-[11px] gm-text-2 font-mono">
                                        <span>总进度 {doneCount} / {total}</span>
                                        <span>{progressPct}%</span>
                                    </div>
                                    <div className="gm-auto-progress-track">
                                        <div
                                            className={`gm-auto-progress-fill ${waitingHumanItems.length > 0 ? 'is-human' : ''}`}
                                            style={{ width: `${progressPct}%` }}
                                        />
                                    </div>
                                </div>
                            </div>

                            {/* 置顶「待人工接管」高亮区 */}
                            {waitingHumanItems.length > 0 && (
                                <div className="gm-auto-human-section space-y-2.5">
                                    <div className="flex items-start justify-between gap-2">
                                        <div className="flex items-center gap-2">
                                            <span className="gm-auto-pulse-dot" aria-hidden="true" />
                                            <div>
                                                <div className="text-xs font-semibold flex items-center gap-1.5">
                                                    <UserCheck size={14} />
                                                    <span>待人工接管（{waitingHumanItems.length} 个账号）</span>
                                                </div>
                                                <p className="text-[11px] gm-text-2 mt-0.5">
                                                    系统每 1.2 秒后台无感扫描页面，完成验证后会自动接续后续步骤；也可直接点击「已过验证 · 立即继续」。
                                                </p>
                                            </div>
                                        </div>
                                    </div>

                                    <div className="space-y-2">
                                        {waitingHumanItems.map((item) => {
                                            const acc = accountsById[item.accountId] || fetchedAccountsMap[item.accountId];
                                            const recoveryPrimary = extractPrimaryRecoveryEmail(acc?.recovery);
                                            const smsEntry = localSmsMap[item.accountId] || smsCodes[item.accountId];
                                            const smsCode = smsEntry?.code ? String(smsEntry.code) : '';
                                            const smsStale = Boolean(smsEntry?.stale);
                                            const smsError = String(smsEntry?.error || '').trim();
                                            const smsStatus = smsEntry?.status;
                                            const smsLoading = Boolean(localSmsLoadingMap[item.accountId] || smsEntry?.loading);
                                            const smsBtnLabel = (() => {
                                                if (smsCode) return smsStale ? `上次 ${smsCode}` : `短信 ${smsCode}`;
                                                if (smsLoading) return '取码中…';
                                                if (smsStatus === 'invalid_link') return '链接失效';
                                                if (smsStatus === 'error' || smsError) return '取码失败';
                                                if (smsStatus === 'unparsable') return '未识别到码';
                                                return '暂无短信';
                                            })();
                                            const smsBtnTitle = (() => {
                                                if (smsCode && smsStale) {
                                                    return `刷新失败，保留上次获取的旧验证码：${smsCode}${smsError ? `（${smsError}）` : ''}，点击复制`;
                                                }
                                                if (smsCode) return `点击复制短信验证码：${smsCode}`;
                                                if (smsLoading) return '正在获取短信验证码…';
                                                if (smsStatus === 'invalid_link') return `接码链接已失效${smsError ? `：${smsError}` : ''}`;
                                                if (smsStatus === 'error' || smsError) return `获取短信验证码失败：${smsError || '未知错误'}，点击右侧刷新重试`;
                                                return '暂无短信验证码，点击右侧刷新';
                                            })();
                                            const urlSummary = summarizeUrlHost(item.currentUrl);

                                            return (
                                                <div key={item.accountId} className="gm-auto-human-card">
                                                    <div className="flex items-start justify-between gap-2 flex-wrap">
                                                        <div className="min-w-0 flex-1">
                                                            <div className="flex items-center gap-2 flex-wrap">
                                                                <span className="font-mono text-xs font-semibold truncate">
                                                                    {item.email}
                                                                </span>
                                                                <span className="gm-auto-human-reason">
                                                                    <AlertTriangle size={11} />
                                                                    <span>{formatAutomationHumanReason(item.humanReason)}</span>
                                                                </span>
                                                            </div>
                                                            {(urlSummary || item.message) && (
                                                                <div className="text-[11px] gm-text-3 mt-1 truncate" title={item.currentUrl || item.message || ''}>
                                                                    {urlSummary ? `当前页：${urlSummary}` : item.message}
                                                                </div>
                                                            )}
                                                        </div>

                                                        <div className="flex items-center gap-1.5 shrink-0 flex-wrap">
                                                            {canFocus(item) && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => handleFocus(item)}
                                                                    className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                                                    title="将对应独立浏览器窗口置顶聚焦"
                                                                >
                                                                    <ExternalLink size={12} />
                                                                    <span>聚焦窗口</span>
                                                                </button>
                                                            )}
                                                            <button
                                                                type="button"
                                                                onClick={() => scanResumeItem?.(item.accountId)}
                                                                className="gm-btn gm-btn-secondary text-xs py-1 px-2.5"
                                                                title="通知后台立即重新扫描页面并继续后续自动化步骤"
                                                            >
                                                                <FastForward size={12} />
                                                                <span>已过验证 · 立即继续</span>
                                                            </button>
                                                            <button
                                                                type="button"
                                                                onClick={() => skipItem?.(item.accountId)}
                                                                className="gm-btn gm-btn-secondary text-xs py-1 px-2"
                                                                title="跳过该账号，继续队列中的其他账号"
                                                            >
                                                                <SkipForward size={12} />
                                                                <span>跳过</span>
                                                            </button>
                                                        </div>
                                                    </div>

                                                    {/* 一键凭据速取栏 */}
                                                    {acc && (
                                                        <div className="mt-2.5 pt-2 border-t border-[var(--border-light)] flex items-center gap-1.5 flex-wrap">
                                                            {acc.password && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => handleQuickCopy(`pwd-${acc.id}`, acc.password, '密码')}
                                                                    className="gm-btn gm-btn-secondary text-[11px] py-1 px-2"
                                                                >
                                                                    {copiedKey === `pwd-${acc.id}` ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
                                                                    <span>{copiedKey === `pwd-${acc.id}` ? '已复制密码' : '复制密码'}</span>
                                                                </button>
                                                            )}
                                                            {acc.secret && (
                                                                <LiveTotpCopyButton
                                                                    secret={acc.secret}
                                                                    copied={copiedKey === `totp-${acc.id}`}
                                                                    onCopyCode={(code) => handleQuickCopy(`totp-${acc.id}`, code, '2FA 验证码')}
                                                                />
                                                            )}
                                                            {recoveryPrimary && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => handleQuickCopy(`rec-${acc.id}`, recoveryPrimary, '辅助邮箱')}
                                                                    className="gm-btn gm-btn-secondary text-[11px] py-1 px-2"
                                                                    title={`复制辅助邮箱：${recoveryPrimary}`}
                                                                >
                                                                    {copiedKey === `rec-${acc.id}` ? <Check size={11} className="text-emerald-400" /> : <Copy size={11} />}
                                                                    <span>{copiedKey === `rec-${acc.id}` ? '已复制辅助邮箱' : '辅助邮箱'}</span>
                                                                </button>
                                                            )}
                                                            {acc.smsUrl && (
                                                                <div className="inline-flex items-center gap-1">
                                                                    <button
                                                                        type="button"
                                                                        disabled={!smsCode}
                                                                        onClick={() => smsCode && handleQuickCopy(
                                                                            `sms-${acc.id}`,
                                                                            smsCode,
                                                                            smsStale ? '短信验证码（上次获取）' : '短信验证码',
                                                                        )}
                                                                        className="gm-btn gm-btn-secondary text-[11px] py-1 px-2 font-mono"
                                                                        title={smsBtnTitle}
                                                                    >
                                                                        <MessageSquare size={11} />
                                                                        <span>{smsBtnLabel}</span>
                                                                    </button>
                                                                    <button
                                                                        type="button"
                                                                        disabled={smsLoading}
                                                                        onClick={() => handleRefreshHumanSms(acc)}
                                                                        className="gm-btn gm-btn-secondary text-[11px] py-1 px-1.5"
                                                                        title="立即获取最新短信验证码"
                                                                    >
                                                                        <RefreshCw size={11} className={smsLoading ? 'animate-spin' : ''} />
                                                                    </button>
                                                                </div>
                                                            )}
                                                        </div>
                                                    )}
                                                </div>
                                            );
                                        })}
                                    </div>
                                </div>
                            )}

                            {/* 全量队列筛选与列表 */}
                            <div className="space-y-2">
                                <div className="flex items-center justify-between gap-2 flex-wrap">
                                    <div className="flex items-center gap-1.5 flex-wrap">
                                        {QUEUE_FILTERS.map((f) => (
                                            <button
                                                key={f.id}
                                                type="button"
                                                onClick={() => setQueueFilter(f.id)}
                                                className={`gm-filter-pill text-[11px] ${queueFilter === f.id ? 'is-active' : ''}`}
                                            >
                                                {f.label}
                                            </button>
                                        ))}
                                    </div>
                                    <span className="text-[11px] font-mono gm-text-3">
                                        显示 {filteredQueueItems.length} / {total}
                                    </span>
                                </div>

                                <div className="gm-auto-queue-list">
                                    {filteredQueueItems.length === 0 ? (
                                        <div className="py-6 text-center text-xs gm-text-3">
                                            当前筛选下暂无账号记录
                                        </div>
                                    ) : (
                                        filteredQueueItems.map((item) => {
                                            const receipt = job.mode === 'protocol_appeal' && appealReceipt(item, probesById);
                                            const meta = receipt?.primary || getAutomationItemStatusMeta(item.status);
                                            const logs = !receipt && Array.isArray(item.logs) ? item.logs.slice(-30) : [];
                                            const isExpanded = expandedLogIds.has(item.accountId);
                                            const accountProbe = probesById?.[item.accountId] || null;
                                            const probe = receipt && accountProbe
                                                ? { ...accountProbe, antigravityMessage: null } : accountProbe;
                                            const hasAgyStatus = Boolean(
                                                probe?.antigravityStatus && probe.antigravityStatus !== 'unknown',
                                            );
                                            const agyMeta = hasAgyStatus
                                                ? getAntigravityStatusMeta(probe.antigravityStatus)
                                                : null;
                                            const canOpenActionUrl = Boolean(
                                                probe?.antigravityActionUrl
                                                && (probe.antigravityStatus === 'verify_required' || probe.antigravityStatus === 'banned'),
                                            );
                                            const actionAccount = accountsById[item.accountId]
                                                || fetchedAccountsMap[item.accountId]
                                                || { id: item.accountId, email: item.email };
                                            const showOauthConfigGuide = !receipt && hasGeminiOauthConfigError(item);
                                            const normalizedStep = String(item.step || '').trim().toLowerCase();
                                            const partialRotateBadgeLabel = job?.mode === 'rotate_security' && (
                                                item.status === 'failed'
                                                || item.status === 'skipped'
                                                || item.status === 'cancelled'
                                            )
                                                ? PARTIAL_ROTATE_STEP_BADGES[normalizedStep] || null
                                                : null;
                                            const deadEndBadgeLabel = !partialRotateBadgeLabel && item.status === 'failed'
                                                ? DEAD_END_STEP_BADGES[normalizedStep] || null
                                                : null;
                                            const rawStatusMessage = String(item.lastMessage || item.message || '');
                                            const showDeadEndPasswordSavedBadge = Boolean(
                                                deadEndBadgeLabel && rawStatusMessage.includes('密码已修改并保存'),
                                            );
                                            const normalizedMessage = String(item.message || '').trim().toLowerCase();
                                            const usePartialReason = hasFinishedJob && job.mode === 'rotate_security'
                                                && typeof partialRotateBadgeLabel === 'string'
                                                && (!normalizedMessage || normalizedMessage === normalizedStep);
                                            const message = receipt ? '' : usePartialReason
                                                ? formatAutomationHumanReason(normalizedStep)
                                                : cleanAutomationLogText(item.message || item.step);
                                            const cleanedMessage = receipt
                                                ? appealReportMessage(receipt)
                                                : /^(pending|preparing)$/i.test(message.trim()) ? '' : message;
                                            return (
                                                <div
                                                    key={item.accountId}
                                                    className={`gm-auto-queue-row is-${meta.tone} min-w-0`}
                                                >
                                                    <div className="flex items-center justify-between gap-2 min-w-0">
                                                        <div className="flex items-center gap-2 min-w-0 flex-1 overflow-hidden">
                                                            <button
                                                                type="button"
                                                                onClick={() => toggleExpandLogs(item.accountId)}
                                                                className="gm-icon-btn shrink-0"
                                                                style={{ width: 20, height: 20 }}
                                                                title={isExpanded ? '收起日志' : `展开全部日志（共 ${logs.length} 条）`}
                                                                disabled={logs.length === 0}
                                                            >
                                                                {isExpanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                                                            </button>
                                                            <span className="font-mono text-xs font-medium truncate min-w-0">
                                                                {item.email}
                                                            </span>
                                                            <span className={`gm-auto-item-pill is-${meta.tone}`}>
                                                                {meta.spinning && <Loader2 size={10} className="animate-spin" />}
                                                                <span>{meta.label}</span>
                                                            </span>
                                                            {partialRotateBadgeLabel && (
                                                                <span
                                                                    className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-md text-[10.5px] font-medium shrink-0 border border-amber-500/40 bg-amber-500/15 text-amber-800 dark:text-amber-200"
                                                                    title={formatAutomationHumanReason(item.step)}
                                                                >
                                                                    <AlertTriangle size={10} className="shrink-0" />
                                                                    <span>{partialRotateBadgeLabel}</span>
                                                                </span>
                                                            )}
                                                            {deadEndBadgeLabel && (
                                                                <span
                                                                    className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-md text-[10.5px] font-medium shrink-0 border border-rose-500/35 bg-rose-500/12 text-rose-700 dark:text-rose-300"
                                                                    title={formatAutomationHumanReason(item.step)}
                                                                >
                                                                    <ShieldAlert size={10} className="shrink-0" />
                                                                    <span>{deadEndBadgeLabel}</span>
                                                                </span>
                                                            )}
                                                            {showDeadEndPasswordSavedBadge && (
                                                                <span
                                                                    className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded-md text-[10.5px] font-medium shrink-0 border border-amber-500/40 bg-amber-500/15 text-amber-800 dark:text-amber-200"
                                                                    title="登录密码已保存，2FA 变更结果未确认，请手动核对"
                                                                >
                                                                    <AlertTriangle size={10} className="shrink-0" />
                                                                    <span>密码已改 · 2FA 待核对</span>
                                                                </span>
                                                            )}
                                                            {agyMeta && (
                                                                <span
                                                                    className={`${agyMeta.badgeClass} shrink-0`}
                                                                    title={
                                                                        probe?.antigravityMessage
                                                                            ? `${agyMeta.label}：${probe.antigravityMessage}`
                                                                            : agyMeta.description
                                                                    }
                                                                >
                                                                    {agyMeta.shortLabel}
                                                                </span>
                                                            )}
                                                        </div>

                                                        <div className="flex items-center gap-1.5 shrink-0">
                                                            {canOpenActionUrl && typeof onOpenProbeActionUrl === 'function' && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => onOpenProbeActionUrl(actionAccount, probe.antigravityActionUrl)}
                                                                    className="gm-btn gm-btn-secondary text-[11px] py-0.5 px-2"
                                                                    title={probe.antigravityStatus === 'banned' ? '在独立浏览器打开反重力申诉页' : '在独立浏览器打开反重力验证页'}
                                                                >
                                                                    <ExternalLink size={11} />
                                                                    <span>{probe.antigravityStatus === 'banned' ? '打开申诉页' : '打开验证页'}</span>
                                                                </button>
                                                            )}
                                                            {canFocus(item) && item.status !== 'waiting_human' && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => handleFocus(item)}
                                                                    className="gm-btn gm-btn-secondary text-[11px] py-0.5 px-2"
                                                                    title="聚焦当前保留的账号独立浏览器窗口以核对状态"
                                                                >
                                                                    聚焦窗口
                                                                </button>
                                                            )}
                                                            {item.status === 'waiting_human' && (
                                                                <>
                                                                    {canFocus(item) && (
                                                                        <button
                                                                            type="button"
                                                                            onClick={() => handleFocus(item)}
                                                                            className="gm-btn gm-btn-secondary text-[11px] py-0.5 px-2"
                                                                        >
                                                                            聚焦
                                                                        </button>
                                                                    )}
                                                                    <button
                                                                        type="button"
                                                                        onClick={() => scanResumeItem?.(item.accountId)}
                                                                        className="gm-btn gm-btn-primary text-[11px] py-0.5 px-2"
                                                                    >
                                                                        继续
                                                                    </button>
                                                                    <button
                                                                        type="button"
                                                                        onClick={() => skipItem?.(item.accountId)}
                                                                        className="gm-btn gm-btn-secondary text-[11px] py-0.5 px-2"
                                                                    >
                                                                        跳过
                                                                    </button>
                                                                </>
                                                            )}
                                                        </div>
                                                    </div>

                                                    {(cleanedMessage || showOauthConfigGuide) && (
                                                        <div className="pl-7 mt-0.5 text-[11px] gm-text-3 flex items-center gap-2 min-w-0">
                                                            <span
                                                                className={receipt ? 'min-w-0 whitespace-normal gm-text-1' : 'truncate min-w-0'}
                                                                title={cleanedMessage || '未配置 Gemini OAuth 客户端'}
                                                            >
                                                                {cleanedMessage || '未配置 Gemini OAuth 客户端'}
                                                            </span>
                                                            {showOauthConfigGuide && typeof onOpenSettings === 'function' && (
                                                                <button
                                                                    type="button"
                                                                    onClick={() => {
                                                                        onClose?.();
                                                                        onOpenSettings();
                                                                    }}
                                                                    className="underline font-medium shrink-0 text-[color:var(--primary)] hover:opacity-80"
                                                                >
                                                                    前往检测设置
                                                                </button>
                                                            )}
                                                        </div>
                                                    )}

                                                    {isExpanded && logs.length > 0 && (
                                                        <AutoScrollLogBox logs={logs} />
                                                    )}
                                                </div>
                                            );
                                        })
                                    )}
                                </div>
                            </div>
                        </div>

                        {rerunWarning && (
                            <p role="alert" className="px-5 py-2 text-xs gm-text-1">{formatRerunAlert(rerunWarning)}</p>
                        )}
                        <div className="gm-modal-footer justify-between">
                            <div className="flex items-center gap-2">
                                {hasFinishedJob && failedOrCancelledIds.length > 0 && (
                                    <button
                                        type="button"
                                        disabled={!canRerun}
                                        onClick={handleRerunFailed}
                                        title={!canRerun ? rerunWarning || undefined
                                            : job?.mode === 'full_probe' || job?.mode === 'protocol_probe'
                                            ? '重跑沿用订阅与家庭组选项；会员等级仅用已有反重力 OAuth，缺少授权请先手动授权'
                                            : undefined}
                                        className="gm-btn gm-btn-primary text-xs"
                                    >
                                        <RotateCcw size={13} />
                                        <span>重跑异常项 ({failedOrCancelledIds.length})</span>
                                    </button>
                                )}
                                {hasFinishedJob && (
                                    <button
                                        type="button"
                                        disabled={!scopeReady || !allIds.length || submitting}
                                        title={scopeWarning}
                                        onClick={() => {
                                            if (!scopeReady || !isScopeCurrent() || !allIds.length || submitting) return;
                                            markConfigEdited();
                                            setLockedSingleAccountId(null);
                                            setLockedRerun(null);
                                            resetRotateConfigToDefault();
                                            setViewMode('config');
                                        }}
                                        className="gm-btn gm-btn-secondary text-xs"
                                    >
                                        发起新任务
                                    </button>
                                )}
                            </div>
                            <button
                                type="button"
                                onClick={onClose}
                                className="gm-btn gm-btn-secondary text-xs"
                            >
                                {isRunning ? '后台运行' : '关闭'}
                            </button>
                        </div>
                    </>
                )}
            </div>
        </div>,
    );
};

export default AutomationCenterModal;
