import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
    Bot,
    Send,
    Square,
    Trash2,
    SlidersHorizontal,
    ShieldCheck,
    Check,
    X,
    Sparkles,
    AlertTriangle,
    ChevronDown,
    ChevronRight,
    Copy,
    RefreshCw,
    Terminal,
    Cpu,
    Brain,
    Minimize2,
    Archive,
} from 'lucide-react';
import api from '../services/api';
import { snakeToCamel } from '../services/utils';
import { confirmDialog } from '../utils/dialogs';
import { isTauriRuntime } from '../utils/tauriRuntime';
import AgentMemoryDialog from './AgentMemoryDialog';
import { GlassButton, GlassCapsule, PageToolbar } from './glass';

const STARTER_PROMPTS = [
    '盘点当前所有谷歌账号分组、各分组人数与未分类账号，并列出未登记的自由标签。',
    '帮我新建分组「常用测试」并把未分类账号中等级为 pro 的账号批量移进去（先生成提案让我确认）。',
    '盘点未来 90 天内到期的服务器、域名和 AI 订阅，并按人民币汇总月度与年度支出。',
    '检查当前所有服务器在线状态和 CPU/内存/磁盘指标，指出需要关注的节点。',
];

const SLASH_SHORTCUTS = [
    {
        cmd: '/groups',
        label: '分组盘点',
        prompt: '盘点当前所有谷歌账号分组（含正式分组人数、未分类账号数和未登记自由标签），并以表格列出。',
    },
    {
        cmd: '/summary',
        label: '资产盘点',
        prompt: '盘点当前工作区所有资产统计，并按人民币汇总月度与年度总支出。',
    },
    {
        cmd: '/renewals',
        label: '续费账单',
        prompt: '列出未来 90 天内即将到期的所有资产续费清单（按人民币折算），按紧急程度排序。',
    },
    {
        cmd: '/servers',
        label: '服务器巡检',
        prompt: '检查全部服务器的在线状态、系统负载、CPU/内存/磁盘使用率与容器状态，输出简明巡检表。',
    },
];

const PROPOSAL_STATUS_STYLE = {
    pending: {
        label: '待确认写入',
        background: 'var(--warning-soft)',
        color: 'var(--warning)',
    },
    applied: {
        label: '已写入本地数据库',
        background: 'var(--success-soft)',
        color: 'var(--success)',
    },
    rejected: {
        label: '已忽略',
        background: 'var(--bg-elevated)',
        color: 'var(--text-secondary)',
    },
    stale: {
        label: '已失效，请重新生成',
        background: 'var(--bg-elevated)',
        color: 'var(--text-secondary)',
    },
};

function formatDiffValue(val) {
    if (val === null || val === undefined || val === '') return '（空）';
    if (typeof val === 'boolean') return val ? '是' : '否';
    if (typeof val === 'object') {
        try {
            return JSON.stringify(val);
        } catch {
            try {
                return String(val);
            } catch {
                return '[对象]';
            }
        }
    }
    return String(val);
}

function toDisplayText(val, fallback = '') {
    if (val === null || val === undefined) return fallback;
    if (typeof val === 'object') {
        try {
            const serialized = JSON.stringify(val);
            return typeof serialized === 'string' ? serialized : fallback;
        } catch {
            return fallback;
        }
    }
    try {
        return String(val);
    } catch {
        return fallback;
    }
}

const getErrorText = (err) =>
    typeof err === 'string' ? err : err?.message ? toDisplayText(err.message) : toDisplayText(err);

const isValidProposalId = (id) =>
    typeof id === 'string' ? id.trim() !== '' : typeof id === 'number' && Number.isFinite(id);

const isActionablePending = (p) =>
    Boolean(p && typeof p === 'object' && isValidProposalId(p.id) && p.status === 'pending');

/**
 * 拆分内联 <think>...</think> 标签（兼容直接把思考写在 content 中的推理网关）
 */
function splitInlineThink(rawText = '') {
    const text = toDisplayText(rawText);
    const openIdx = text.indexOf('<think>');
    if (openIdx === -1) {
        return { thinking: '', answer: text };
    }
    const closeIdx = text.indexOf('</think>', openIdx + 7);
    if (closeIdx === -1) {
        return {
            thinking: text.slice(openIdx + 7).trim(),
            answer: text.slice(0, openIdx).trim(),
        };
    }
    const thinking = text.slice(openIdx + 7, closeIdx).trim();
    const answer = `${text.slice(0, openIdx)}${text.slice(closeIdx + 8)}`.trim();
    return { thinking, answer };
}

/**
 * 轻量内联 Markdown 渲染（支持粗斜体、粗体、斜体、删除线、等宽代码，以及流式尾端残缺星号平滑清理）
 */
function renderInlineMarkdown(text, streaming = false) {
    let source = toDisplayText(text);
    // 流式输出中若行尾出现尚未闭合的孤立 **，临时隐去避免闪烁原始星号
    if (streaming) {
        const starPairs = (source.match(/\*\*/g) || []).length;
        if (starPairs % 2 === 1 && source.endsWith('**')) {
            source = source.slice(0, -2);
        }
    }
    const tokens = [];
    const pattern = /(`[^`]+`|\*\*\*[^*\n]+\*\*\*|\*\*[^*\n]+\*\*|~~[^~\n]+~~|\*[^*\n]+\*)/g;
    let last = 0;
    let match;
    let key = 0;
    while ((match = pattern.exec(source)) !== null) {
        if (match.index > last) {
            tokens.push(source.slice(last, match.index));
        }
        const raw = match[0];
        if (raw.startsWith('`') && raw.endsWith('`')) {
            tokens.push(
                <code key={`ic-${key++}`} className="gm-md-inline-code">
                    {raw.slice(1, -1)}
                </code>,
            );
        } else if (raw.startsWith('***') && raw.endsWith('***')) {
            tokens.push(
                <strong key={`bi-${key++}`} className="font-semibold italic text-[var(--text-primary)]">
                    {raw.slice(3, -3)}
                </strong>,
            );
        } else if (raw.startsWith('**') && raw.endsWith('**')) {
            tokens.push(
                <strong key={`b-${key++}`} className="font-semibold text-[var(--text-primary)]">
                    {raw.slice(2, -2)}
                </strong>,
            );
        } else if (raw.startsWith('~~') && raw.endsWith('~~')) {
            tokens.push(
                <del key={`d-${key++}`} className="opacity-65 line-through">
                    {raw.slice(2, -2)}
                </del>,
            );
        } else if (raw.startsWith('*') && raw.endsWith('*')) {
            tokens.push(
                <em key={`i-${key++}`} className="italic text-[var(--text-secondary)]">
                    {raw.slice(1, -1)}
                </em>,
            );
        }
        last = pattern.lastIndex;
    }
    if (last < source.length) {
        tokens.push(source.slice(last));
    }
    return tokens;
}

const isDividerLine = (line) => {
    const trimmed = toDisplayText(line).trim();
    return /^[-*_=~•·─━—]{3,}$/.test(trimmed);
};

const isTableSeparatorLine = (line) => {
    const trimmed = toDisplayText(line).trim();
    if (!trimmed || !trimmed.includes('|') || !trimmed.includes('-')) return false;
    let inner = trimmed;
    if (inner.startsWith('|')) inner = inner.slice(1);
    if (inner.endsWith('|')) inner = inner.slice(0, -1);
    const cells = inner.split('|');
    if (cells.length === 0) return false;
    return cells.every((cell) => /^:?-+:?$/.test(cell.trim()));
};

/**
 * 桌面客户端原生风格 Markdown 渲染器（自动清洗 ***** 分隔符、卡片化标题/引用/数据表/代码块/像素列表）
 */
const AgentMarkdown = ({ content, streaming = false, onCopyCode }) => {
    const blocks = useMemo(() => {
        const lines = toDisplayText(content).replace(/\r\n/g, '\n').split('\n');
        const out = [];
        let i = 0;
        while (i < lines.length) {
            const line = lines[i];
            if (!line.trim()) {
                i += 1;
                continue;
            }
            // 代码块
            if (line.trim().startsWith('```')) {
                const lang = line.trim().slice(3).trim();
                const codeLines = [];
                i += 1;
                while (i < lines.length && !lines[i].trim().startsWith('```')) {
                    codeLines.push(lines[i]);
                    i += 1;
                }
                if (i < lines.length) i += 1;
                out.push({ type: 'code', lang, text: codeLines.join('\n') });
                continue;
            }
            // 标题（# / ## / ### / ####）
            const heading = line.match(/^(#{1,4})\s+(\S[\s\S]*)$/);
            if (heading) {
                out.push({ type: 'heading', level: heading[1].length, text: heading[2].trim() });
                i += 1;
                continue;
            }
            // 识别并美化各种分割线（--- / *** / ***** / ===== / ───），合并连续重复分割线
            if (isDividerLine(line)) {
                if (out.length > 0 && out[out.length - 1].type !== 'hr') {
                    out.push({ type: 'hr' });
                }
                i += 1;
                continue;
            }
            // 表格
            if (
                line.includes('|') &&
                i + 1 < lines.length &&
                isTableSeparatorLine(lines[i + 1])
            ) {
                const parseRow = (row) =>
                    row
                        .trim()
                        .replace(/^\|/, '')
                        .replace(/\|$/, '')
                        .split('|')
                        .map(c => c.trim());
                const headers = parseRow(line);
                const rows = [];
                i += 2;
                while (i < lines.length && lines[i].includes('|') && lines[i].trim()) {
                    rows.push(parseRow(lines[i]));
                    i += 1;
                }
                out.push({ type: 'table', headers, rows });
                continue;
            }
            // 无序列表
            if (/^\s*[-*•]\s+/.test(line)) {
                const items = [];
                while (i < lines.length && /^\s*[-*•]\s+/.test(lines[i])) {
                    items.push(lines[i].replace(/^\s*[-*•]\s+/, ''));
                    i += 1;
                }
                out.push({ type: 'ul', items });
                continue;
            }
            // 有序列表
            if (/^\s*\d+[.)、]\s+/.test(line)) {
                const items = [];
                while (i < lines.length && /^\s*\d+[.)、]\s+/.test(lines[i])) {
                    items.push(lines[i].replace(/^\s*\d+[.)、]\s+/, ''));
                    i += 1;
                }
                out.push({ type: 'ol', items });
                continue;
            }
            // 引用总结块
            if (line.trim().startsWith('>')) {
                const quoteLines = [];
                while (i < lines.length && lines[i].trim().startsWith('>')) {
                    quoteLines.push(lines[i].replace(/^\s*>\s?/, ''));
                    i += 1;
                }
                out.push({ type: 'quote', text: quoteLines.join('\n') });
                continue;
            }
            // 普通段落
            const paraLines = [];
            while (
                i < lines.length &&
                lines[i].trim() &&
                !isDividerLine(lines[i]) &&
                !lines[i].trim().startsWith('```') &&
                !/^(#{1,4})\s+\S/.test(lines[i]) &&
                !/^\s*[-*•]\s+/.test(lines[i]) &&
                !/^\s*\d+[.)、]\s+/.test(lines[i]) &&
                !lines[i].trim().startsWith('>')
            ) {
                paraLines.push(lines[i]);
                i += 1;
            }
            if (paraLines.length === 0) {
                paraLines.push(lines[i]);
                i += 1;
            }
            if (paraLines.length > 0) {
                out.push({ type: 'p', text: paraLines.join('\n') });
            }
        }
        // 移除末尾多余分割线
        while (out.length > 0 && out[out.length - 1].type === 'hr') {
            out.pop();
        }
        return out;
    }, [content]);

    if (blocks.length === 0 && streaming) {
        return <span className="gm-stream-cursor" aria-hidden="true" />;
    }

    return (
        <div className="gm-md-body">
            {blocks.map((block, idx) => {
                const isLast = idx === blocks.length - 1;
                if (block.type === 'heading') {
                    return (
                        <div key={idx} className={`gm-md-heading is-l${block.level}`}>
                            <span className="gm-md-heading-bar" aria-hidden="true" />
                            <span className="min-w-0">{renderInlineMarkdown(block.text, streaming && isLast)}</span>
                            {streaming && isLast && <span className="gm-stream-cursor" aria-hidden="true" />}
                        </div>
                    );
                }
                if (block.type === 'hr') {
                    return <div key={idx} className="gm-md-hr" role="separator" />;
                }
                if (block.type === 'code') {
                    return (
                        <div key={idx} className="gm-md-codeblock">
                            <div className="gm-md-codehead">
                                <span>{block.lang || 'text'}</span>
                                <button
                                    type="button"
                                    onClick={() => onCopyCode?.(block.text)}
                                    className="inline-flex items-center gap-1 hover:text-[var(--text-primary)] cursor-pointer"
                                >
                                    <Copy size={11} />
                                    <span>复制</span>
                                </button>
                            </div>
                            <pre className="p-3 overflow-x-auto text-[12px] font-mono leading-relaxed text-[var(--text-primary)] m-0">
                                <code>{block.text}</code>
                            </pre>
                        </div>
                    );
                }
                if (block.type === 'table') {
                    return (
                        <div key={idx} className="gm-md-table-wrap">
                            <table className="gm-md-table">
                                <thead>
                                    <tr>
                                        {block.headers.map((h, hi) => (
                                            <th key={hi}>{renderInlineMarkdown(h)}</th>
                                        ))}
                                    </tr>
                                </thead>
                                <tbody>
                                    {block.rows.map((r, ri) => (
                                        <tr key={ri}>
                                            {r.map((cell, ci) => (
                                                <td key={ci}>{renderInlineMarkdown(cell)}</td>
                                            ))}
                                        </tr>
                                    ))}
                                </tbody>
                            </table>
                        </div>
                    );
                }
                if (block.type === 'ul') {
                    return (
                        <ul key={idx} className="gm-md-ul">
                            {block.items.map((item, ii) => (
                                <li key={ii}>
                                    <span className="gm-md-bullet" aria-hidden="true" />
                                    <span className="min-w-0 flex-1">
                                        {renderInlineMarkdown(item, streaming && isLast && ii === block.items.length - 1)}
                                        {streaming && isLast && ii === block.items.length - 1 && (
                                            <span className="gm-stream-cursor" aria-hidden="true" />
                                        )}
                                    </span>
                                </li>
                            ))}
                        </ul>
                    );
                }
                if (block.type === 'ol') {
                    return (
                        <ol key={idx} className="gm-md-ol">
                            {block.items.map((item, ii) => (
                                <li key={ii}>
                                    <span className="gm-md-num" aria-hidden="true">{ii + 1}</span>
                                    <span className="min-w-0 flex-1">
                                        {renderInlineMarkdown(item, streaming && isLast && ii === block.items.length - 1)}
                                        {streaming && isLast && ii === block.items.length - 1 && (
                                            <span className="gm-stream-cursor" aria-hidden="true" />
                                        )}
                                    </span>
                                </li>
                            ))}
                        </ol>
                    );
                }
                if (block.type === 'quote') {
                    return (
                        <blockquote key={idx} className="gm-md-callout">
                            {renderInlineMarkdown(block.text, streaming && isLast)}
                        </blockquote>
                    );
                }
                return (
                    <p key={idx} className="gm-md-p">
                        {renderInlineMarkdown(block.text, streaming && isLast)}
                        {streaming && isLast && <span className="gm-stream-cursor" aria-hidden="true" />}
                    </p>
                );
            })}
        </div>
    );
};

/**
 * Pi-Agent 风格可折叠思考块
 */
const ThinkingBlock = ({ text, isLive = false, elapsedMs = 0 }) => {
    const [open, setOpen] = useState(isLive);

    useEffect(() => {
        if (!isLive) setOpen(false);
    }, [isLive]);

    if (!text) return null;

    return (
        <div className="gm-thinking-block">
            <button
                type="button"
                onClick={() => setOpen(v => !v)}
                className="w-full flex items-center justify-between gap-2 px-2.5 py-1.5 text-[11px] font-mono text-[var(--text-secondary)] hover:text-[var(--text-primary)] cursor-pointer"
            >
                <span className="inline-flex items-center gap-1.5">
                    {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                    <Cpu size={12} style={{ color: 'var(--primary)' }} />
                    <span>{isLive ? '正在推理思考…' : '思考过程'}</span>
                    <span className="gm-text-3">({text.length} 字)</span>
                </span>
                {elapsedMs > 0 && (
                    <span className="gm-text-3 tabular-nums">{(elapsedMs / 1000).toFixed(1)}s</span>
                )}
            </button>
            {open && (
                <div className="px-3 pb-2.5 pt-1 text-[11.5px] font-mono leading-relaxed text-[var(--text-secondary)] whitespace-pre-wrap border-t border-[var(--border-light)] max-h-56 overflow-y-auto">
                    {text}
                    {isLive && <span className="gm-stream-cursor" aria-hidden="true" />}
                </div>
            )}
        </div>
    );
};

const formatTokenCount = (n) => {
    const num = Number(n);
    if (!Number.isFinite(num) || num <= 0) return '0';
    if (num >= 1000000) return `${(num / 1000000).toFixed(1)}M`;
    if (num >= 1000) return `${(num / 1000).toFixed(num >= 10000 ? 0 : 1)}K`;
    return String(num);
};

const AgentView = ({
    onNotify,
    onOpenSystemSettings,
    onOverviewChanged,
    settingsVersion = 0,
    reloadVersion = 0,
    isActiveView = true,
}) => {
    const [settings, setSettings] = useState(null);
    const [messages, setMessages] = useState([]);
    const [loading, setLoading] = useState(true);
    const [sending, setSending] = useState(false);
    const [stopping, setStopping] = useState(false);
    const [compacting, setCompacting] = useState(false);
    const [clearing, setClearing] = useState(false);
    const [openingMemory, setOpeningMemory] = useState(false);
    const [input, setInput] = useState('');
    const [actingProposalKey, setActingProposalKey] = useState(null);
    const [contextStatus, setContextStatus] = useState(null);
    const [memorySnapshot, setMemorySnapshot] = useState(null);
    const [memoryDialogOpen, setMemoryDialogOpen] = useState(false);
    const [memoryDialogEpoch, setMemoryDialogEpoch] = useState(0);
    const [showArchivedMessages, setShowArchivedMessages] = useState(false);
    const [compactionSummaryOpen, setCompactionSummaryOpen] = useState(false);

    // 实时流式状态（Pi Agent 风格：即时思考流 + 工具执行态 + Token 增量输出）
    const [liveStream, setLiveStream] = useState(null);
    const [elapsedMs, setElapsedMs] = useState(0);
    // 保留本会话每条助手消息对应的思考过程与工具调用轨迹
    const [traceByMsgId, setTraceByMsgId] = useState({});

    const liveStreamRef = useRef(null);
    const retiredStreamIdsRef = useRef(new Set());
    const sendingRef = useRef(false);
    const stoppingRef = useRef(false);
    const stopSeqRef = useRef(0);
    const compactingRef = useRef(false);
    const clearingRef = useRef(false);
    const clearSeqRef = useRef(0);
    const proposalBusyRef = useRef(false);
    const memoryLoadingRef = useRef(false);
    const loadingRef = useRef(false);
    const refreshSeqRef = useRef(0);
    const loadAllSeqRef = useRef(0);
    const unmountedRef = useRef(false);
    const sessionEpochRef = useRef(0);
    const onNotifyRef = useRef(onNotify);
    const prevSettingsVersionRef = useRef(settingsVersion);
    const scrollBottomRef = useRef(null);
    const activeViewRef = useRef(isActiveView);
    const prevActiveViewRef = useRef(isActiveView);
    const messagesRef = useRef(messages);
    messagesRef.current = messages;

    const retireStreamId = useCallback((id) => {
        const normalized = typeof id === 'string' ? id.trim() : '';
        if (!normalized) return;
        const set = retiredStreamIdsRef.current;
        if (set.has(normalized)) {
            set.delete(normalized);
        }
        set.add(normalized);
        while (set.size > 200) {
            const oldest = set.values().next().value;
            if (oldest === undefined) break;
            set.delete(oldest);
        }
    }, []);

    useEffect(() => {
        unmountedRef.current = false;
        return () => {
            unmountedRef.current = true;
            sessionEpochRef.current += 1;
            stopSeqRef.current += 1;
            clearSeqRef.current += 1;
            retireStreamId(liveStreamRef.current?.streamId);
            loadingRef.current = false;
            sendingRef.current = false;
            stoppingRef.current = false;
            compactingRef.current = false;
            memoryLoadingRef.current = false;
            clearingRef.current = false;
            proposalBusyRef.current = false;
            liveStreamRef.current = null;
        };
    }, [retireStreamId]);

    useEffect(() => {
        onNotifyRef.current = onNotify;
    }, [onNotify]);

    const refreshContextAndMemory = useCallback(async (expectedEpoch = null) => {
        const epoch = expectedEpoch ?? sessionEpochRef.current;
        const seq = ++refreshSeqRef.current;
        try {
            const [ctxRes, memRes] = await Promise.all([
                typeof api?.getAgentContextStatus === 'function'
                    ? api.getAgentContextStatus()
                    : Promise.resolve(null),
                typeof api?.getAgentMemory === 'function'
                    ? api.getAgentMemory()
                    : Promise.resolve(null),
            ]);
            if (refreshSeqRef.current !== seq) return;
            if (expectedEpoch !== null && sessionEpochRef.current !== expectedEpoch) return;
            if (sessionEpochRef.current !== epoch) return;
            if (ctxRes?.success && ctxRes.data) setContextStatus(ctxRes.data);
            if (memRes?.success && memRes.data) setMemorySnapshot(memRes.data);
        } catch {
            // 降级静默跳过
        }
    }, []);

    const loadAll = useCallback(async () => {
        const wasSending = sendingRef.current;
        const prevStreamId = wasSending ? liveStreamRef.current?.streamId || null : null;

        sessionEpochRef.current += 1;
        stopSeqRef.current += 1;
        clearSeqRef.current += 1;
        const epoch = sessionEpochRef.current;
        const loadId = ++loadAllSeqRef.current;

        retireStreamId(liveStreamRef.current?.streamId);
        liveStreamRef.current = null;
        sendingRef.current = false;
        stoppingRef.current = false;
        compactingRef.current = false;
        memoryLoadingRef.current = false;
        clearingRef.current = false;
        proposalBusyRef.current = false;

        loadingRef.current = true;
        if (!unmountedRef.current) {
            setLiveStream(null);
            setSending(false);
            setStopping(false);
            setCompacting(false);
            setOpeningMemory(false);
            setMemoryDialogOpen(false);
            setMemoryDialogEpoch(epoch);
            setClearing(false);
            setActingProposalKey(null);
            setTraceByMsgId({});
            setShowArchivedMessages(false);
            setCompactionSummaryOpen(false);
            setLoading(true);
        }
        if (wasSending && typeof api?.cancelAgentStream === 'function') {
            try {
                void Promise.resolve(api.cancelAgentStream(prevStreamId)).catch(() => {});
            } catch {
                // ignore
            }
        }
        try {
            const [sRes, mRes] = await Promise.all([
                api.getAgentSettings(),
                api.getAgentMessages(),
            ]);
            if (sessionEpochRef.current !== epoch) return;
            if (sRes?.success && sRes.data) setSettings(sRes.data);
            if (mRes?.success && Array.isArray(mRes.data)) {
                setMessages(mRes.data);
            }
            await refreshContextAndMemory(epoch);
            if (sessionEpochRef.current !== epoch) return;
        } catch (err) {
            if (sessionEpochRef.current !== epoch) return;
            onNotifyRef.current?.(`加载 AI 助手失败: ${err?.message || err}`, 'error');
        } finally {
            if (loadAllSeqRef.current === loadId) {
                loadingRef.current = false;
                if (!unmountedRef.current) {
                    setLoading(false);
                }
            }
        }
    }, [refreshContextAndMemory, retireStreamId]);

    const refreshSettingsSilently = useCallback(async () => {
        const epoch = sessionEpochRef.current;
        try {
            const sRes = await api.getAgentSettings();
            if (sessionEpochRef.current !== epoch) return;
            if (sRes?.success && sRes.data) setSettings(sRes.data);
            await refreshContextAndMemory(epoch);
        } catch {
            // 静默跳过，避免中断当前会话
        }
    }, [refreshContextAndMemory]);

    useEffect(() => {
        loadAll();
    }, [loadAll, reloadVersion]);

    // 仅 AI 配置保存（settingsVersion > 0）时静默刷新配置与上下文状态，不置 loading、不覆写消息流
    useEffect(() => {
        if (settingsVersion === prevSettingsVersionRef.current) return;
        prevSettingsVersionRef.current = settingsVersion;
        if (settingsVersion > 0) {
            refreshSettingsSilently();
        }
    }, [settingsVersion, refreshSettingsSilently]);

    const refreshMessagesSilently = useCallback(async () => {
        const epoch = sessionEpochRef.current;
        const before = messagesRef.current;
        try {
            const res = await api.getAgentMessages();
            if (sessionEpochRef.current !== epoch || !res?.success || !Array.isArray(res.data)) return;
            // 读取期间若已发送消息或处理提案，迟到的快照不能覆盖新列表。
            setMessages(prev => (prev === before ? res.data : prev));
        } catch {
            // 静默跳过，保留当前消息
        }
    }, []);

    // 持久挂载后切回不再触发首次加载，需自行补刷；生成中的列表含未落库内容，不能重读。
    useEffect(() => {
        activeViewRef.current = isActiveView;
        const entered = isActiveView && !prevActiveViewRef.current;
        prevActiveViewRef.current = isActiveView;
        if (!isActiveView) {
            setMemoryDialogOpen(false);
            return;
        }
        if (!entered || loadingRef.current) return;
        refreshSettingsSilently();
        if (!sendingRef.current) refreshMessagesSilently();
    }, [isActiveView, refreshSettingsSilently, refreshMessagesSilently]);

    // 监听 Tauri 后端发出的实时流式事件
    useEffect(() => {
        if (!isTauriRuntime()) return undefined;
        let unlisten = null;
        let active = true;

        (async () => {
            try {
                const mod = await import('@tauri-apps/api/event');
                if (!active || typeof mod?.listen !== 'function') return;
                const stop = await mod.listen('agent-stream', (event) => {
                    if (!active) return;
                    const p = event?.payload;
                    if (!p || typeof p !== 'object') return;
                    const incomingId = typeof p.stream_id === 'string' ? p.stream_id.trim() : '';
                    if (!incomingId) return;
                    const curLive = liveStreamRef.current;
                    if (!sendingRef.current || !curLive || curLive.epoch !== sessionEpochRef.current) {
                        retireStreamId(incomingId);
                        return;
                    }
                    if (retiredStreamIdsRef.current.has(incomingId)) return;
                    if (!curLive.streamId) {
                        if (p.type !== 'start' && p.type !== 'compacting') {
                            retireStreamId(incomingId);
                            return;
                        }
                    } else if (curLive.streamId !== incomingId) {
                        retireStreamId(incomingId);
                        return;
                    }

                    const streamId = curLive.streamId || incomingId;
                    let nextLive =
                        streamId !== curLive.streamId ? { ...curLive, streamId } : curLive;
                    if (p.type === 'start') {
                        nextLive = { ...curLive, streamId, phase: 'connecting' };
                    } else if (p.type === 'compacting') {
                        nextLive = { ...curLive, streamId, phase: 'compacting' };
                    } else if (p.type === 'compacted') {
                        nextLive = { ...curLive, streamId, phase: 'connecting' };
                    } else if (p.type === 'reasoning') {
                        nextLive = {
                            ...curLive,
                            streamId,
                            phase: 'thinking',
                            reasoning: curLive.reasoning + toDisplayText(p.text),
                        };
                    } else if (p.type === 'delta') {
                        nextLive = {
                            ...curLive,
                            streamId,
                            phase: 'streaming',
                            content: curLive.content + toDisplayText(p.text),
                        };
                    } else if (p.type === 'tool_start') {
                        nextLive = {
                            ...curLive,
                            streamId,
                            phase: 'tool',
                            tools: [
                                ...curLive.tools,
                                {
                                    id: `${toDisplayText(p.tool, 'tool')}-${Date.now()}-${curLive.tools.length}`,
                                    tool: p.tool,
                                    label: toDisplayText(p.label || p.tool, '工具调用') || '工具调用',
                                    status: 'running',
                                },
                            ],
                        };
                    } else if (p.type === 'tool_done') {
                        const updated = [...curLive.tools];
                        for (let idx = updated.length - 1; idx >= 0; idx -= 1) {
                            if (updated[idx].tool === p.tool && updated[idx].status === 'running') {
                                updated[idx] = {
                                    ...updated[idx],
                                    status: p.ok === false ? 'error' : 'done',
                                };
                                break;
                            }
                        }
                        nextLive = { ...curLive, streamId, tools: updated };
                    } else if (p.type === 'done' || p.type === 'error') {
                        retireStreamId(streamId);
                    }

                    if (nextLive !== curLive) {
                        liveStreamRef.current = nextLive;
                        setLiveStream(nextLive);
                    }

                    if (p.type === 'compacted' && p.status) {
                        refreshSeqRef.current += 1;
                        setContextStatus(snakeToCamel(p.status));
                    }
                    if (p.type === 'memory_updated' && typeof api?.getAgentMemory === 'function') {
                        const epoch = curLive.epoch;
                        const seq = ++refreshSeqRef.current;
                        api.getAgentMemory().then(r => {
                            if (
                                active &&
                                !unmountedRef.current &&
                                sessionEpochRef.current === epoch &&
                                refreshSeqRef.current === seq &&
                                r?.success &&
                                r.data
                            ) {
                                setMemorySnapshot(r.data);
                            }
                        }).catch(() => {});
                    }
                });
                if (active) {
                    unlisten = stop;
                } else if (typeof stop === 'function') {
                    stop();
                }
            } catch {
                // 非 Tauri 环境静默降级
            }
        })();

        return () => {
            active = false;
            if (typeof unlisten === 'function') unlisten();
        };
    }, [retireStreamId]);

    // 流式输出计时器
    useEffect(() => {
        if (!sending || !liveStream?.startedAt) {
            setElapsedMs(0);
            return undefined;
        }
        if (!isActiveView) return undefined;
        const timer = setInterval(() => {
            setElapsedMs(Date.now() - liveStream.startedAt);
        }, 120);
        return () => clearInterval(timer);
    }, [sending, liveStream?.startedAt, isActiveView]);

    // 消息增加或流式更新时自动滚到底部
    useEffect(() => {
        if (!isActiveView) return;
        scrollBottomRef.current?.scrollIntoView?.({ behavior: 'smooth' });
    }, [isActiveView, messages.length, liveStream?.content, liveStream?.reasoning, liveStream?.tools?.length]);

    const isConfigured = Boolean(settings?.baseUrl && settings?.model);
    const isAnyProposalBusy = Boolean(actingProposalKey);
    const isAnyActionBusy =
        isAnyProposalBusy || sending || compacting || clearing || openingMemory || loading;
    const isAnyRefBusy = () =>
        proposalBusyRef.current ||
        sendingRef.current ||
        compactingRef.current ||
        clearingRef.current ||
        memoryLoadingRef.current ||
        loadingRef.current;

    const copyText = async (text, label = '内容') => {
        try {
            await navigator.clipboard.writeText(text);
            onNotify?.(`已复制${label}`);
        } catch {
            onNotify?.('复制失败', 'error');
        }
    };

    const handleClear = async () => {
        if (isAnyRefBusy()) {
            if (proposalBusyRef.current) {
                onNotify?.('提案正在写入中，请稍候再清空对话', 'error');
            }
            return;
        }
        if (messages.length === 0) return;
        const startEpoch = sessionEpochRef.current;
        let activeEpoch = startEpoch;
        const clearSeq = ++clearSeqRef.current;
        clearingRef.current = true;
        setClearing(true);
        try {
            const ok = await confirmDialog('确定要清空当前 AI 助手全部对话记录吗？', {
                title: '清空对话',
                okLabel: '清空',
                cancelLabel: '取消',
                kind: 'warning',
            });
            if (
                !ok ||
                clearSeqRef.current !== clearSeq ||
                sessionEpochRef.current !== startEpoch ||
                proposalBusyRef.current ||
                sendingRef.current ||
                compactingRef.current ||
                memoryLoadingRef.current ||
                loadingRef.current
            ) {
                return;
            }
            retireStreamId(liveStreamRef.current?.streamId);
            liveStreamRef.current = null;
            sessionEpochRef.current += 1;
            activeEpoch = sessionEpochRef.current;
            const res = await api.clearAgentMessages();
            if (sessionEpochRef.current !== activeEpoch || clearSeqRef.current !== clearSeq) return;
            if (res.success) {
                setMessages([]);
                setTraceByMsgId({});
                setShowArchivedMessages(false);
                setCompactionSummaryOpen(false);
                await refreshContextAndMemory(activeEpoch);
                if (sessionEpochRef.current !== activeEpoch || clearSeqRef.current !== clearSeq) return;
                onNotify?.('对话历史已清空');
            } else {
                onNotify?.(res.message || '清空失败', 'error');
            }
        } catch (err) {
            if (sessionEpochRef.current === activeEpoch && clearSeqRef.current === clearSeq) {
                onNotify?.(getErrorText(err) || '清空失败', 'error');
            }
        } finally {
            if (clearSeqRef.current === clearSeq) {
                clearingRef.current = false;
                if (!unmountedRef.current) {
                    setClearing(false);
                }
            }
        }
    };

    const handleCompact = async (instructions = null) => {
        if (isAnyRefBusy()) {
            return;
        }
        if (!isConfigured) {
            onNotify?.('请先配置 AI 模型接口地址与模型名称', 'error');
            onOpenSystemSettings?.('ai');
            return;
        }
        if (typeof api?.compactAgentContext !== 'function') return;
        const epoch = sessionEpochRef.current;
        compactingRef.current = true;
        setCompacting(true);
        try {
            const res = await api.compactAgentContext(instructions || null);
            if (sessionEpochRef.current !== epoch) return;
            if (!res?.success || !res.data) {
                onNotify?.(res?.message || '压缩上下文失败', 'error');
                return;
            }
            if (res.data.status) {
                refreshSeqRef.current += 1;
                setContextStatus(res.data.status);
            }
            setShowArchivedMessages(false);
            const beforeTok = res.data.compaction?.tokensBefore || 0;
            const afterTok = res.data.compaction?.tokensAfter || 0;
            onNotify?.(
                beforeTok > afterTok
                    ? `上下文已压缩（${formatTokenCount(beforeTok)} → ${formatTokenCount(afterTok)} tokens）`
                    : '上下文压缩完成',
            );
        } catch (err) {
            if (sessionEpochRef.current === epoch) {
                onNotify?.(getErrorText(err) || '压缩上下文失败', 'error');
            }
        } finally {
            if (sessionEpochRef.current === epoch) {
                compactingRef.current = false;
                setCompacting(false);
            }
        }
    };

    const handleStop = async () => {
        if (!sendingRef.current || stoppingRef.current) return;
        const epoch = sessionEpochRef.current;
        const stopSeq = ++stopSeqRef.current;
        stoppingRef.current = true;
        setStopping(true);
        if (liveStreamRef.current) {
            liveStreamRef.current = { ...liveStreamRef.current, stopRequested: true };
        }
        try {
            if (typeof api?.cancelAgentStream === 'function') {
                const res = await api.cancelAgentStream(liveStreamRef.current?.streamId || null);
                if (
                    sessionEpochRef.current !== epoch ||
                    stopSeqRef.current !== stopSeq ||
                    unmountedRef.current
                ) {
                    return;
                }
                if (res && res.success === false) {
                    onNotify?.(res.message || '停止生成失败', 'error');
                }
            }
        } catch (err) {
            if (
                sessionEpochRef.current === epoch &&
                stopSeqRef.current === stopSeq &&
                !unmountedRef.current
            ) {
                onNotify?.(getErrorText(err) || '停止生成失败', 'error');
            }
        } finally {
            if (sessionEpochRef.current === epoch && stopSeqRef.current === stopSeq) {
                stoppingRef.current = false;
                if (!unmountedRef.current) {
                    setStopping(false);
                }
            }
        }
    };

    const handleOpenMemoryDialog = async () => {
        if (isAnyRefBusy()) {
            return;
        }
        const epoch = sessionEpochRef.current;
        memoryLoadingRef.current = true;
        setOpeningMemory(true);
        try {
            await refreshContextAndMemory(epoch);
            if (
                sessionEpochRef.current !== epoch ||
                unmountedRef.current ||
                !activeViewRef.current ||
                proposalBusyRef.current ||
                clearingRef.current ||
                sendingRef.current ||
                compactingRef.current ||
                loadingRef.current
            ) {
                return;
            }
            setMemoryDialogEpoch(epoch);
            setMemoryDialogOpen(true);
        } finally {
            if (sessionEpochRef.current === epoch) {
                memoryLoadingRef.current = false;
                if (!unmountedRef.current) {
                    setOpeningMemory(false);
                }
            }
        }
    };

    const handleSend = async (customText = null) => {
        let text = String(customText ?? input).trim();
        if (!text) return;
        const originalText = text;
        if (isAnyRefBusy()) {
            if (
                proposalBusyRef.current ||
                clearingRef.current ||
                memoryLoadingRef.current ||
                loadingRef.current
            ) {
                const busyMessage =
                    proposalBusyRef.current || clearingRef.current
                        ? '当前有提案或清空操作正在进行，请稍候'
                        : memoryLoadingRef.current
                            ? '正在加载本地记忆，请稍候'
                            : '正在加载历史对话，请稍候';
                onNotify?.(busyMessage, 'error');
            }
            return;
        }

        // 支持 Pi 风格 & Hermes 风格斜杠快捷指令
        if (text.toLowerCase() === '/clear') {
            if (customText === null) setInput('');
            await handleClear();
            return;
        }
        if (text.toLowerCase() === '/memory') {
            if (customText === null) setInput('');
            await handleOpenMemoryDialog();
            return;
        }
        const compactMatch = text.match(/^\/compact(?:\s+([\s\S]*))?$/i);
        if (compactMatch) {
            if (!isConfigured) {
                onNotify?.('请先配置 AI 模型接口地址与模型名称', 'error');
                onOpenSystemSettings?.('ai');
                return;
            }
            const focus = (compactMatch[1] || '').trim() || null;
            if (customText === null) setInput('');
            await handleCompact(focus);
            return;
        }

        const slashMatch = text.match(/^(\/[a-z]+)(?:\s+([\s\S]*))?$/i);
        if (slashMatch) {
            const matchedSlash = SLASH_SHORTCUTS.find(
                item => item.cmd === slashMatch[1].toLowerCase(),
            );
            if (matchedSlash) {
                const extra = (slashMatch[2] || '').trim();
                text = extra
                    ? `${matchedSlash.prompt}\n补充要求：${extra}`
                    : matchedSlash.prompt;
            }
        }

        if (!isConfigured) {
            onNotify?.('请先配置 AI 模型接口地址与模型名称', 'error');
            onOpenSystemSettings?.('ai');
            return;
        }

        if (customText === null) setInput('');

        // 乐观立即上屏用户消息 + 立即展示流式占位区（不再等回答返回才看到自己发了什么）
        const epoch = sessionEpochRef.current;
        const optimisticId = `optimistic-user-${Date.now()}`;
        const optimisticUserMsg = {
            id: optimisticId,
            sessionId: 'default',
            role: 'user',
            content: text,
            proposals: [],
            createdAt: '',
        };
        const startedAt = Date.now();
        const initialLiveStream = {
            streamId: null,
            epoch,
            phase: 'connecting',
            reasoning: '',
            content: '',
            tools: [],
            startedAt,
        };
        stopSeqRef.current += 1;
        sendingRef.current = true;
        stoppingRef.current = false;
        liveStreamRef.current = initialLiveStream;
        setMessages(prev => [...prev, optimisticUserMsg]);
        setLiveStream(initialLiveStream);
        setSending(true);
        setStopping(false);

        const finishLiveStreamIfCurrent = () => {
            if (sessionEpochRef.current !== epoch) return;
            retireStreamId(liveStreamRef.current?.streamId);
            liveStreamRef.current = null;
            stoppingRef.current = false;
            stopSeqRef.current += 1;
            if (!unmountedRef.current) {
                setLiveStream(null);
                setStopping(false);
            }
        };

        const restoreUnsentInput = () => {
            setMessages(prev => prev.filter(m => m && m.id !== optimisticId));
            setInput(prev => (prev.trim() ? prev : originalText));
        };

        try {
            const res = await api.sendAgentMessage(text);
            if (sessionEpochRef.current !== epoch) return;
            const finalTrace = liveStreamRef.current;
            const totalElapsed = Date.now() - startedAt;
            finishLiveStreamIfCurrent();
            if (res?.success && Array.isArray(res.data)) {
                setMessages(res.data);
                const lastMsg = res.data[res.data.length - 1];
                if (
                    lastMsg &&
                    lastMsg.role === 'assistant' &&
                    (finalTrace?.reasoning || (finalTrace?.tools && finalTrace.tools.length > 0))
                ) {
                    setTraceByMsgId(prev => ({
                        ...prev,
                        [lastMsg.id]: {
                            reasoning: finalTrace.reasoning || '',
                            tools: finalTrace.tools || [],
                            elapsedMs: totalElapsed,
                        },
                    }));
                }
                await refreshContextAndMemory(epoch);
            } else {
                // 提问未落库（校验失败或压缩阶段被停止）时撤回乐观气泡并恢复输入，防止消息丢失
                restoreUnsentInput();
                await refreshContextAndMemory(epoch);
                if (sessionEpochRef.current !== epoch) return;
                onNotify?.(res?.message || '发送消息失败', finalTrace?.stopRequested ? 'info' : 'error');
            }
        } catch (err) {
            if (sessionEpochRef.current !== epoch) return;
            finishLiveStreamIfCurrent();
            restoreUnsentInput();
            onNotify?.(getErrorText(err) || '发送消息失败', 'error');
        } finally {
            if (sessionEpochRef.current === epoch) {
                finishLiveStreamIfCurrent();
                sendingRef.current = false;
                if (!unmountedRef.current) {
                    setSending(false);
                }
            }
        }
    };

    const handleProposalAction = async (messageId, proposalId, action) => {
        if (isAnyRefBusy()) {
            return;
        }
        proposalBusyRef.current = true;
        const epoch = sessionEpochRef.current;
        const key = `${messageId}:${proposalId}`;
        setActingProposalKey(key);
        try {
            let res;
            try {
                res =
                    action === 'apply'
                        ? await api.applyAgentProposal(messageId, proposalId)
                        : await api.rejectAgentProposal(messageId, proposalId);
            } catch (err) {
                if (sessionEpochRef.current !== epoch) return;
                onNotify?.(getErrorText(err) || '处理提案失败', 'error');
                return;
            }
            const appliedPersisted = action === 'apply' && Boolean(res?.success && res.data);
            if (sessionEpochRef.current !== epoch) {
                if (appliedPersisted) {
                    try {
                        void Promise.resolve(onOverviewChanged?.()).catch(() => {});
                    } catch {
                        // ignore
                    }
                }
                return;
            }
            if (!res?.success || !res.data) {
                if (res?.data) {
                    setMessages(prev => prev.map(m => (m && m.id === messageId ? res.data : m)));
                }
                onNotify?.(res?.message || '处理提案失败', 'error');
                return;
            }
            setMessages(prev => prev.map(m => (m && m.id === messageId ? res.data : m)));
            if (action === 'apply') {
                let refreshFailed = false;
                try {
                    const refreshRes = await onOverviewChanged?.();
                    if (refreshRes?.refreshFailed) refreshFailed = true;
                } catch {
                    refreshFailed = true;
                }
                if (sessionEpochRef.current !== epoch) return;
                if (refreshFailed) {
                    onNotify?.('变更提案已确认写入，但部分页面数据刷新失败', 'error');
                } else {
                    onNotify?.('变更提案已确认写入本地数据库');
                }
            } else {
                onNotify?.('已忽略该提案');
            }
        } finally {
            if (sessionEpochRef.current === epoch) {
                proposalBusyRef.current = false;
                if (!unmountedRef.current) {
                    setActingProposalKey(null);
                }
            }
        }
    };

    const handleBatchProposalAction = async (messageId, action) => {
        if (isAnyRefBusy()) {
            return;
        }
        const targetMsg = messages.find(m => m && m.id === messageId);
        let latestProposals = Array.isArray(targetMsg?.proposals)
            ? targetMsg.proposals.filter(item => item && typeof item === 'object')
            : [];
        const pendingProposals = latestProposals.filter(isActionablePending);
        const initialPendingIds = Array.from(new Set(pendingProposals.map(p => p.id)));
        if (initialPendingIds.length === 0) return;

        proposalBusyRef.current = true;
        const epoch = sessionEpochRef.current;
        let successCount = 0;
        let failedCount = 0;
        let staleCount = 0;
        let firstError = '';
        try {
            for (const propId of initialPendingIds) {
                if (sessionEpochRef.current !== epoch) break;
                const currentProp = latestProposals.find(p => p.id === propId && isActionablePending(p));
                if (!currentProp) {
                    // 已被本批前面的提案连带失效，不再发送
                    if (latestProposals.some(p => p.id === propId && p.status === 'stale')) {
                        staleCount += 1;
                        firstError = firstError || '与已执行的提案矛盾或目标已不存在，请让助手重新生成';
                    }
                    continue;
                }

                setActingProposalKey(`${messageId}:${propId}`);
                let res;
                try {
                    res =
                        action === 'apply'
                            ? await api.applyAgentProposal(messageId, propId)
                            : await api.rejectAgentProposal(messageId, propId);
                } catch (err) {
                    if (sessionEpochRef.current !== epoch) break;
                    failedCount += 1;
                    const errText = getErrorText(err);
                    if (!firstError && errText) {
                        firstError = errText;
                    }
                    continue;
                }
                if (res?.success && res.data) {
                    successCount += 1;
                    if (sessionEpochRef.current !== epoch) break;
                    if (Array.isArray(res.data.proposals)) {
                        latestProposals = res.data.proposals.filter(
                            item => item && typeof item === 'object',
                        );
                    }
                    setMessages(prev => prev.map(m => (m && m.id === messageId ? res.data : m)));
                } else {
                    if (sessionEpochRef.current !== epoch) break;
                    // 失败但带回消息，表示提案已被后端判为失效
                    if (res?.data) {
                        staleCount += 1;
                    } else {
                        failedCount += 1;
                    }
                    if (!firstError && res?.message) {
                        firstError = toDisplayText(res.message);
                    }
                    if (res?.data) {
                        setMessages(prev => prev.map(m => (m && m.id === messageId ? res.data : m)));
                    }
                }
            }

            if (sessionEpochRef.current !== epoch) {
                if (action === 'apply' && successCount > 0) {
                    try {
                        void Promise.resolve(onOverviewChanged?.()).catch(() => {});
                    } catch {
                        // ignore
                    }
                }
                return;
            }

            let refreshFailed = false;
            if (action === 'apply' && successCount > 0) {
                try {
                    const refreshRes = await onOverviewChanged?.();
                    if (refreshRes?.refreshFailed) refreshFailed = true;
                } catch {
                    refreshFailed = true;
                }
                if (sessionEpochRef.current !== epoch) return;
            }

            if (failedCount > 0 || staleCount > 0) {
                const detail = firstError ? `（${firstError}）` : '';
                const refreshSuffix = refreshFailed ? '；且部分页面数据刷新失败' : '';
                const counts = [
                    `成功 ${successCount} 项`,
                    staleCount > 0 && `已失效未执行 ${staleCount} 项`,
                    failedCount > 0 && `失败 ${failedCount} 项`,
                ].filter(Boolean).join('，');
                onNotify?.(
                    `${action === 'apply' ? '应用' : '跳过'}完成：${counts}${detail}${refreshSuffix}`,
                    'error',
                );
            } else if (successCount > 0 && refreshFailed) {
                onNotify?.(
                    `已批量确认写入 ${successCount} 项提案，但部分页面数据刷新失败`,
                    'error',
                );
            } else if (successCount > 0) {
                onNotify?.(
                    action === 'apply'
                        ? `已批量确认写入 ${successCount} 项提案`
                        : `已跳过 ${successCount} 项待确认提案`,
                );
            }
        } finally {
            if (sessionEpochRef.current === epoch) {
                proposalBusyRef.current = false;
                if (!unmountedRef.current) {
                    setActingProposalKey(null);
                }
            }
        }
    };

    const maxTokensBadge = settings
        ? settings.maxTokens === 0
            ? 'AUTO'
            : settings.maxTokens >= 1000
                ? `${Math.round(settings.maxTokens / 1000)}K`
                : String(settings.maxTokens)
        : '';

    const memoryTotalCount =
        (memorySnapshot?.userEntries?.length || 0) + (memorySnapshot?.memoryEntries?.length || 0);

    const latestCompaction = contextStatus?.latestCompaction || null;
    const safeMessages = useMemo(
        () => (Array.isArray(messages) ? messages.filter(m => m && typeof m === 'object') : []),
        [messages],
    );
    const { archivedMessages, activeMessages } = useMemo(() => {
        if (!latestCompaction?.firstKeptMessageId) {
            return { archivedMessages: [], activeMessages: safeMessages };
        }
        const archived = [];
        const active = [];
        for (const m of safeMessages) {
            if (typeof m.id === 'number' && m.id < latestCompaction.firstKeptMessageId) {
                archived.push(m);
            } else {
                active.push(m);
            }
        }
        return { archivedMessages: archived, activeMessages: active };
    }, [safeMessages, latestCompaction]);

    const contextPct = Math.min(100, Math.round(Number(contextStatus?.usagePercent || 0)));

    const renderMessageItem = (msg, msgIdx) => {
        const isUser = msg.role === 'user';
        const contentText = toDisplayText(msg.content);
        const trace = traceByMsgId[msg.id];
        const inlineSplit = isUser
            ? { thinking: '', answer: contentText }
            : splitInlineThink(contentText);
        const combinedThinking = [trace?.reasoning, inlineSplit.thinking]
            .filter(Boolean)
            .join('\n\n');
        const answerText = inlineSplit.answer || contentText;

        return (
            <div
                key={msg.id ?? `msg-${msgIdx}`}
                className={`flex flex-col ${isUser ? 'items-end' : 'items-start'} gap-2`}
            >
                {isUser ? (
                    <div className="max-w-[85%] rounded-xl px-4 py-2.5 text-xs leading-relaxed whitespace-pre-wrap break-all bg-[var(--primary)] text-white shadow-sm">
                        {contentText}
                    </div>
                ) : (
                    <div className="w-full max-w-[92%] space-y-2">
                        {trace?.tools?.length > 0 && (
                            <div className="flex flex-wrap gap-1.5">
                                {trace.tools.map(t => (
                                    <span key={t.id} className="gm-tool-pill is-done">
                                        <Check size={11} />
                                        <span>{t.label}</span>
                                    </span>
                                ))}
                            </div>
                        )}

                        {combinedThinking && (
                            <ThinkingBlock
                                text={combinedThinking}
                                isLive={false}
                                elapsedMs={trace?.elapsedMs || 0}
                            />
                        )}

                        <div className="gm-agent-reply-card">
                            <AgentMarkdown
                                content={answerText}
                                onCopyCode={(code) => copyText(code, '代码')}
                            />
                            <div className="mt-3 pt-2 border-t border-[var(--border-light)] flex items-center justify-between gap-2 text-[10.5px] font-mono gm-text-3">
                                <span className="min-w-0 truncate" title={settings?.model || 'assistant'}>
                                    {settings?.model || 'assistant'}
                                    {trace?.elapsedMs ? ` · ${(trace.elapsedMs / 1000).toFixed(1)}s` : ''}
                                </span>
                                <button
                                    type="button"
                                    onClick={() => copyText(answerText, '回复内容')}
                                    className="inline-flex items-center gap-1 shrink-0 hover:text-[var(--text-primary)] cursor-pointer"
                                >
                                    <Copy size={11} />
                                    <span>复制</span>
                                </button>
                            </div>
                        </div>
                    </div>
                )}

                {(() => {
                    const list = Array.isArray(msg.proposals)
                        ? msg.proposals.filter(item => item && typeof item === 'object')
                        : [];
                    if (list.length === 0) return null;
                    const pendingCount = new Set(list.filter(isActionablePending).map(p => p.id)).size;
                    return (
                        <div className="w-full max-w-xl space-y-2">
                            {pendingCount >= 2 && (
                                <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-[var(--border)] bg-[var(--bg-elevated)] px-3 py-2 text-[11px]">
                                    <span className="text-[var(--text-secondary)]">
                                        共 {pendingCount} 项待确认提案
                                    </span>
                                    <div className="flex items-center gap-1.5">
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-ghost text-[11px] py-1 px-2"
                                            disabled={isAnyActionBusy}
                                            onClick={() => handleBatchProposalAction(msg.id, 'reject')}
                                        >
                                            <X size={12} />
                                            <span>全部跳过</span>
                                        </button>
                                        <button
                                            type="button"
                                            className="gm-btn gm-btn-primary text-[11px] py-1 px-2.5"
                                            disabled={isAnyActionBusy}
                                            onClick={() => handleBatchProposalAction(msg.id, 'apply')}
                                        >
                                            <Check size={12} />
                                            <span>一键应用全部 ({pendingCount})</span>
                                        </button>
                                    </div>
                                </div>
                            )}
                            {list.map((prop, propIdx) => {
                                const st =
                                    typeof prop.status === 'string' &&
                                    Object.prototype.hasOwnProperty.call(
                                        PROPOSAL_STATUS_STYLE,
                                        prop.status,
                                    )
                                        ? PROPOSAL_STATUS_STYLE[prop.status]
                                        : {
                                              label: toDisplayText(prop.status, '未知状态') || '未知状态',
                                              background: 'var(--bg-elevated)',
                                              color: 'var(--text-secondary)',
                                          };
                                const reasonText = toDisplayText(prop.reason);
                                const diffs = Array.isArray(prop.diffs)
                                    ? prop.diffs.filter(item => item && typeof item === 'object')
                                    : [];
                                return (
                                    <div
                                        key={
                                            isValidProposalId(prop.id)
                                                ? `${String(prop.id)}-${propIdx}`
                                                : `prop-${propIdx}`
                                        }
                                        className="w-full rounded-xl border border-[var(--border-strong)] bg-[var(--bg-panel)] p-4 space-y-3 text-xs"
                                    >
                                        <div className="flex items-center justify-between gap-2">
                                            <div className="font-semibold text-[var(--text-primary)] min-w-0 break-all whitespace-pre-wrap">
                                                {toDisplayText(prop.targetLabel, '待确认提案')}
                                            </div>
                                            <span
                                                className="gm-badge text-[11px] shrink-0"
                                                style={{
                                                    background: st.background,
                                                    color: st.color,
                                                }}
                                            >
                                                {st.label}
                                            </span>
                                        </div>
                                        {reasonText && (
                                            <p className="text-[var(--text-secondary)] break-all whitespace-pre-wrap">
                                                原因：{reasonText}
                                            </p>
                                        )}
                                        {diffs.length > 0 && (
                                            <div className="rounded-lg border border-[var(--border)] overflow-x-auto">
                                                <table className="w-full text-[11px]">
                                                    <thead>
                                                        <tr className="bg-[var(--bg-elevated)] text-left text-[var(--text-secondary)]">
                                                            <th className="px-2.5 py-1.5">字段</th>
                                                            <th className="px-2.5 py-1.5">变更前</th>
                                                            <th className="px-2.5 py-1.5">变更后</th>
                                                        </tr>
                                                    </thead>
                                                    <tbody className="divide-y divide-[var(--border-light)]">
                                                        {diffs.map((d, i) => (
                                                            <tr key={`${toDisplayText(d.field, 'diff') || 'diff'}-${i}`}>
                                                                <td className="px-2.5 py-1.5 font-medium break-all whitespace-pre-wrap">
                                                                    {toDisplayText(d.label || d.field)}
                                                                </td>
                                                                <td className="px-2.5 py-1.5 font-mono text-[var(--text-muted)] break-all whitespace-pre-wrap">
                                                                    {formatDiffValue(d.before)}
                                                                </td>
                                                                <td className="px-2.5 py-1.5 font-mono text-[var(--primary)] break-all whitespace-pre-wrap">
                                                                    {formatDiffValue(d.after)}
                                                                </td>
                                                            </tr>
                                                        ))}
                                                    </tbody>
                                                </table>
                                            </div>
                                        )}
                                        {isActionablePending(prop) && (
                                            <div className="flex justify-end gap-2">
                                                <button
                                                    type="button"
                                                    className="gm-btn gm-btn-ghost text-xs py-1 px-2.5"
                                                    disabled={isAnyActionBusy}
                                                    onClick={() =>
                                                        handleProposalAction(
                                                            msg.id,
                                                            prop.id,
                                                            'reject',
                                                        )
                                                    }
                                                >
                                                    <X size={13} />
                                                    忽略
                                                </button>
                                                <button
                                                    type="button"
                                                    className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                                    disabled={isAnyActionBusy}
                                                    onClick={() =>
                                                        handleProposalAction(
                                                            msg.id,
                                                            prop.id,
                                                            'apply',
                                                        )
                                                    }
                                                >
                                                    <Check size={13} />
                                                    确认写入
                                                </button>
                                            </div>
                                        )}
                                    </div>
                                );
                            })}
                        </div>
                    );
                })()}
            </div>
        );
    };

    return (
        <>
            <PageToolbar
                title="AI 数字资产助手"
                subtitle="脱敏元数据实时检索 · 写操作需 Diff 确认"
                right={
                    <div className="flex flex-wrap items-center gap-2">
                        {contextStatus && (
                            <div
                                className={`gm-context-pill ${
                                    contextStatus.needsCompaction
                                        ? 'is-danger'
                                        : contextPct >= 65
                                            ? 'is-warn'
                                            : ''
                                }`}
                                title={`阈值 ${formatTokenCount(contextStatus.thresholdTokens)} · 预留 ${formatTokenCount(contextStatus.reserveTokens)} · 保留近期 ${formatTokenCount(contextStatus.keepRecentTokens)}`}
                            >
                                <span>
                                    上下文 {formatTokenCount(contextStatus.estimatedTokens)} / {formatTokenCount(contextStatus.contextWindow)} ({contextStatus.usagePercent}%)
                                </span>
                                <span className="gm-context-bar" aria-hidden="true">
                                    <span
                                        className="gm-context-bar-fill"
                                        style={{ width: `${contextPct}%` }}
                                    />
                                </span>
                            </div>
                        )}
                        <GlassCapsule>
                            <GlassButton
                                onClick={handleOpenMemoryDialog}
                                disabled={isAnyActionBusy}
                            >
                                <Brain size={14} style={{ color: 'var(--accent)' }} />
                                <span>本地记忆 ({memoryTotalCount})</span>
                            </GlassButton>
                            {activeMessages.length >= 2 && (
                                <GlassButton
                                    onClick={() => handleCompact(null)}
                                    disabled={isAnyActionBusy}
                                    title="参考 Pi-Agent 规则压缩较早对话，保留末尾完整问答"
                                >
                                    <Minimize2 size={13} className={compacting ? 'animate-spin' : ''} />
                                    <span>{compacting ? '压缩中...' : '压缩上下文'}</span>
                                </GlassButton>
                            )}
                            <GlassButton
                                onClick={() => onOpenSystemSettings?.('ai')}
                                title={
                                    isConfigured
                                        ? `${settings.model}${maxTokensBadge ? ` · ${maxTokensBadge}` : ''}`
                                        : '配置 AI 模型'
                                }
                            >
                                <SlidersHorizontal size={14} className="shrink-0" />
                                <span className="max-w-[180px] truncate">
                                    {isConfigured ? `${settings.model}${maxTokensBadge ? ` · ${maxTokensBadge}` : ''}` : '配置 AI 模型'}
                                </span>
                            </GlassButton>
                            {safeMessages.length > 0 && (
                                <GlassButton
                                    onClick={handleClear}
                                    disabled={isAnyActionBusy}
                                    style={{ color: 'var(--red)' }}
                                >
                                    <Trash2 size={14} />
                                    <span>清空对话</span>
                                </GlassButton>
                            )}
                        </GlassCapsule>
                    </div>
                }
            />

            <div
                className="page page-in flex flex-col gap-3.5"
                style={{ height: 'calc(100vh - var(--titlebar-h) - 82px)', paddingBottom: 20 }}
            >

            {/* 隐私隔离声明横幅 */}
            <div
                className="rounded-lg px-3.5 py-2 text-xs flex items-center gap-2.5 border border-[var(--border)]"
                style={{ background: 'var(--primary-light)', color: 'var(--text-primary)' }}
            >
                <ShieldCheck size={15} className="text-[var(--primary)] shrink-0" />
                <span>
                    助手会排除密码、密钥等专用敏感字段。提问、备注、标签和自定义提示等内容可能发送给模型，请勿填写敏感信息。
                    写入业务数据需你确认。启用长期记忆后，助手可自动更新记忆。
                </span>
            </div>

            {!loading && !isConfigured && (
                <div className="gm-card gm-pixel-card p-5 flex flex-wrap items-center justify-between gap-4 border border-[var(--warning)]">
                    <div className="flex items-start gap-3">
                        <AlertTriangle size={20} className="text-[var(--warning)] shrink-0 mt-0.5" />
                        <div className="space-y-1">
                            <div className="text-sm font-semibold text-[var(--text-primary)]">
                                尚未配置 OpenAI 兼容模型接口
                            </div>
                            <p className="text-xs text-[var(--text-secondary)]">
                                请先前往「系统设置 → AI 模型配置」填写接口地址（支持 HTTPS 或本机 Ollama / vLLM HTTP）、API Key 与模型名称。
                            </p>
                        </div>
                    </div>
                    <button
                        type="button"
                        className="gm-btn gm-btn-primary text-xs"
                        onClick={() => onOpenSystemSettings?.('ai')}
                    >
                        前往配置 AI 模型
                    </button>
                </div>
            )}

            {/* 对话消息流 */}
            <div className="gm-card gm-pixel-card flex-1 overflow-y-auto p-4 space-y-4">
                {loading ? (
                    <div className="py-12 text-center text-xs text-[var(--text-secondary)]">
                        正在加载历史对话...
                    </div>
                ) : safeMessages.length === 0 && !liveStream ? (
                    <div className="py-8 space-y-5 text-center">
                        <Sparkles size={28} className="mx-auto text-[var(--primary)]" />
                        <div className="space-y-1">
                            <h2 className="text-sm font-semibold text-[var(--text-primary)]">
                                管理账号分组、批量迁移账号、巡检服务器或生成提醒/费用变更提案
                            </h2>
                            <p className="text-xs text-[var(--text-secondary)]">
                                支持流式推理、Pi 上下文压缩 (<span className="font-mono">/compact</span>)、Hermes 本地记忆 (<span className="font-mono">/memory</span>) 与 <span className="font-mono">/groups</span> / <span className="font-mono">/summary</span> / <span className="font-mono">/renewals</span> / <span className="font-mono">/servers</span> 快捷指令：
                            </p>
                        </div>
                        <div className="grid grid-cols-1 sm:grid-cols-2 gap-2.5 max-w-2xl mx-auto text-left">
                            {STARTER_PROMPTS.map(prompt => (
                                <button
                                    key={prompt}
                                    type="button"
                                    className="gm-card p-3 text-xs text-[var(--text-primary)] hover:border-[var(--primary)] transition-colors text-left cursor-pointer"
                                    onClick={() => handleSend(prompt)}
                                    disabled={isAnyActionBusy}
                                >
                                    {prompt}
                                </button>
                            ))}
                        </div>
                    </div>
                ) : (
                    <>
                        {/* 已归档的较早原始消息（Pi Compaction 保留原日志可展开回看） */}
                        {archivedMessages.length > 0 && (
                            <div className="space-y-3">
                                <button
                                    type="button"
                                    className="w-full flex items-center justify-between gap-2 px-3 py-2 rounded-lg border border-dashed border-[var(--border)] text-[11px] text-[var(--text-secondary)] hover:text-[var(--text-primary)] cursor-pointer"
                                    onClick={() => setShowArchivedMessages(v => !v)}
                                >
                                    <span className="inline-flex items-center gap-1.5 font-mono">
                                        {showArchivedMessages ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                                        <Archive size={12} />
                                        <span>已归档 {archivedMessages.length} 条较早原始对话（未计入当前请求上下文）</span>
                                    </span>
                                    <span>{showArchivedMessages ? '收起' : '展开查看'}</span>
                                </button>
                                {showArchivedMessages && (
                                    <div className="space-y-4 pl-2 border-l-2 border-[var(--border-subtle)] opacity-85">
                                        {archivedMessages.map(renderMessageItem)}
                                    </div>
                                )}
                            </div>
                        )}

                        {/* Pi Compaction 摘要分界卡 */}
                        {latestCompaction && (
                            <div className="gm-compaction-card">
                                <button
                                    type="button"
                                    onClick={() => setCompactionSummaryOpen(v => !v)}
                                    className="w-full flex flex-wrap items-center justify-between gap-2 px-3 py-2 text-[11.5px] cursor-pointer text-left"
                                >
                                    <span className="inline-flex items-center gap-2 font-medium text-[var(--text-primary)]">
                                        {compactionSummaryOpen ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                                        <Minimize2 size={13} className="text-[var(--primary)]" />
                                        <span>上下文已压缩摘要 (Pi Compaction)</span>
                                        <span className="font-mono text-[10.5px] gm-text-3">
                                            已归档 {latestCompaction.compactedMessageCount} 条 · {formatTokenCount(latestCompaction.tokensBefore)} → {formatTokenCount(latestCompaction.tokensAfter)} tokens
                                        </span>
                                    </span>
                                    <span className="text-[11px] font-mono text-[var(--primary)]">
                                        {compactionSummaryOpen ? '收起摘要' : '查看交接摘要'}
                                    </span>
                                </button>
                                {compactionSummaryOpen && (
                                    <div className="px-3.5 pb-3 pt-2 border-t border-[var(--border-subtle)]">
                                        <AgentMarkdown
                                            content={latestCompaction.summary}
                                            onCopyCode={(code) => copyText(code, '代码')}
                                        />
                                    </div>
                                )}
                            </div>
                        )}

                        {/* 保留的近期活跃消息 */}
                        {activeMessages.map(renderMessageItem)}

                        {/* 实时流式输出气泡（立即呈现：自动压缩态 / 连接态 / 思考过程 / 工具调用 / 逐字回复） */}
                        {liveStream && (() => {
                            const liveSplit = splitInlineThink(liveStream.content);
                            const liveThinking = [liveStream.reasoning, liveSplit.thinking]
                                .filter(Boolean)
                                .join('\n\n');
                            const liveAnswer = liveSplit.answer;
                            const statusText =
                                liveStream.phase === 'compacting'
                                    ? '上下文接近上限，正在执行 Pi 自动压缩…'
                                    : liveStream.phase === 'tool'
                                        ? '正在调用本地脱敏工具…'
                                        : liveStream.phase === 'thinking' || (liveThinking && !liveAnswer)
                                            ? '模型正在深度推理…'
                                            : liveAnswer
                                                ? '正在流式输出…'
                                                : '等待模型首字响应…';

                            return (
                                <div className="flex flex-col items-start gap-2" aria-live="polite">
                                    <div className="w-full max-w-[92%] space-y-2">
                                        {/* 状态头 */}
                                        <div className="flex items-center gap-2 text-[11px] font-mono gm-text-2">
                                            <span className="gm-pixel-led is-primary gm-pixel-status-pulse" aria-hidden="true" />
                                            <span>{statusText}</span>
                                            <span className="gm-text-3 tabular-nums">
                                                {(elapsedMs / 1000).toFixed(1)}s
                                            </span>
                                        </div>

                                        {/* 实时工具调用胶囊 */}
                                        {liveStream.tools.length > 0 && (
                                            <div className="flex flex-wrap gap-1.5">
                                                {liveStream.tools.map(t => (
                                                    <span
                                                        key={t.id}
                                                        className={`gm-tool-pill ${
                                                            t.status === 'running'
                                                                ? 'is-running'
                                                                : t.status === 'error'
                                                                    ? 'is-error'
                                                                    : 'is-done'
                                                        }`}
                                                    >
                                                        {t.status === 'running' ? (
                                                            <RefreshCw size={11} className="animate-spin" />
                                                        ) : (
                                                            <Check size={11} />
                                                        )}
                                                        <span>{t.label}</span>
                                                    </span>
                                                ))}
                                            </div>
                                        )}

                                        {/* 实时思考过程流 */}
                                        {liveThinking && (
                                            <ThinkingBlock
                                                text={liveThinking}
                                                isLive={!liveAnswer}
                                                elapsedMs={elapsedMs}
                                            />
                                        )}

                                        {/* 实时流式回复正文 */}
                                        <div className="gm-agent-reply-card is-streaming">
                                            <AgentMarkdown
                                                content={liveAnswer}
                                                streaming={true}
                                                onCopyCode={(code) => copyText(code, '代码')}
                                            />
                                        </div>
                                    </div>
                                </div>
                            );
                        })()}
                    </>
                )}
                <div ref={scrollBottomRef} />
            </div>

            {/* 底部 Pi 风格快捷指令条 + 输入框 */}
            <div className="gm-card p-3 space-y-2">
                <div className="flex flex-wrap items-center gap-1.5 text-[11px]">
                    <span className="inline-flex items-center gap-1 font-mono gm-text-3 mr-1">
                        <Terminal size={11} />
                        <span>快捷指令</span>
                    </span>
                    {SLASH_SHORTCUTS.map(item => (
                        <button
                            key={item.cmd}
                            type="button"
                            disabled={isAnyActionBusy}
                            onClick={() => handleSend(item.prompt)}
                            className="px-2 py-0.5 rounded bg-[var(--bg-elevated)] hover:bg-[var(--bg-hover)] border border-[var(--border)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] font-mono transition-colors cursor-pointer"
                            title={item.prompt}
                        >
                            {item.cmd} · {item.label}
                        </button>
                    ))}
                    <button
                        type="button"
                        disabled={isAnyActionBusy || activeMessages.length < 2}
                        onClick={() => handleCompact(null)}
                        className="px-2 py-0.5 rounded bg-[var(--bg-elevated)] hover:bg-[var(--bg-hover)] border border-[var(--border)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] font-mono transition-colors cursor-pointer"
                        title="压缩较早历史对话（支持 /compact [聚焦主题]）"
                    >
                        /compact · 压缩
                    </button>
                    <button
                        type="button"
                        disabled={isAnyActionBusy}
                        onClick={handleOpenMemoryDialog}
                        className="px-2 py-0.5 rounded bg-[var(--bg-elevated)] hover:bg-[var(--bg-hover)] border border-[var(--border)] text-[var(--text-secondary)] hover:text-[var(--text-primary)] font-mono transition-colors cursor-pointer"
                        title="查看或编辑 Hermes 本地长期记忆 (USER.md / MEMORY.md)"
                    >
                        /memory · 记忆
                    </button>
                </div>

                <form
                    className="flex items-end gap-2"
                    onSubmit={e => {
                        e.preventDefault();
                        handleSend();
                    }}
                >
                    <textarea
                        rows={2}
                        className="gm-input flex-1 text-xs resize-none"
                        placeholder="输入问题或让助手生成提醒/分组/账号变更提案（Enter 发送，Shift+Enter 换行，支持 /groups /compact /memory /summary）..."
                        value={input}
                        onChange={e => setInput(e.target.value)}
                        onKeyDown={e => {
                            if (e.key === 'Enter' && !e.shiftKey) {
                                e.preventDefault();
                                handleSend();
                            }
                        }}
                        disabled={isAnyActionBusy}
                    />
                    {sending && liveStream ? (
                        <button
                            type="button"
                            onClick={handleStop}
                            disabled={stopping}
                            className="gm-btn gm-btn-danger text-xs px-4 py-2.5 shrink-0"
                            aria-label="停止生成"
                        >
                            <Square size={13} />
                            <span>{stopping ? '停止中...' : '停止'}</span>
                        </button>
                    ) : (
                        <button
                            type="submit"
                            className="gm-btn gm-btn-primary text-xs px-4 py-2.5 shrink-0"
                            disabled={isAnyActionBusy || !input.trim()}
                        >
                            <Send size={14} />
                            <span>发送</span>
                        </button>
                    )}
                </form>
            </div>

            <AgentMemoryDialog
                key={memoryDialogEpoch}
                isOpen={memoryDialogOpen && isActiveView}
                snapshot={memorySnapshot}
                sessionEpoch={memoryDialogEpoch}
                isSessionValid={() =>
                    !unmountedRef.current &&
                    !loadingRef.current &&
                    sessionEpochRef.current === memoryDialogEpoch
                }
                onClose={() => setMemoryDialogOpen(false)}
                onSnapshotChange={(nextSnap, sourceEpoch) => {
                    if (
                        unmountedRef.current ||
                        loadingRef.current ||
                        sourceEpoch !== sessionEpochRef.current
                    ) {
                        return;
                    }
                    setMemorySnapshot(nextSnap);
                    refreshContextAndMemory(sourceEpoch);
                }}
                onNotify={onNotify}
                onOpenAiSettings={() => onOpenSystemSettings?.('ai')}
            />
        </div>
        </>
    );
};

export default AgentView;
