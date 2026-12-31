import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
    Terminal as TerminalIcon,
    Plus,
    X,
    ZoomIn,
    ZoomOut,
    Eraser,
    Maximize2,
    Minimize2,
    RotateCw,
    Command,
    ShieldAlert,
    Server,
} from 'lucide-react';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import '@xterm/xterm/css/xterm.css';
import { listen } from '@tauri-apps/api/event';
import api from '../services/api';
import { getAdapter } from '../services/adapters/index.ts';
import { renderInBody } from '../utils/portal';
import { parseHostKeyMismatch } from './ServersView';
import { EmptyState, FluentIcon, GlassCapsule, PageToolbar } from './glass';

const FONT_SIZE_KEY = 'gm.terminal.fontSize';

// 只插入命令文本，不自动追加回车，防止误触在生产主机直接执行
export const QUICK_SNIPPETS = [
    { label: '磁盘', command: 'df -h' },
    { label: '内存', command: 'free -h' },
    { label: '负载', command: 'uptime' },
    { label: '进程', command: 'top' },
    { label: '高占用', command: 'ps aux --sort=-%cpu | head -n 15' },
    { label: '端口', command: 'ss -tulpn' },
    { label: '网卡', command: 'ip -br addr' },
    { label: '容器', command: 'docker ps' },
    { label: '失败服务', command: 'systemctl --failed' },
    { label: '系统日志', command: 'journalctl -n 100 --no-pager' },
    { label: '大目录', command: 'du -sh * | sort -rh | head' },
];

function readInitialFontSize() {
    try {
        const raw = Number.parseInt(localStorage.getItem(FONT_SIZE_KEY) || '', 10);
        if (Number.isInteger(raw) && raw >= 11 && raw <= 22) return raw;
    } catch {
        // 忽略存储不可用环境
    }
    return 14;
}

function getTerminalTheme(darkMode) {
    return darkMode
        ? {
              background: '#1b1b1d',
              foreground: '#f5f5f7',
              cursor: '#0a84ff',
              selectionBackground: 'rgba(10, 132, 255, 0.30)',
          }
        : {
              background: '#fbfbfd',
              foreground: '#1d1d1f',
              cursor: '#007aff',
              selectionBackground: 'rgba(0, 122, 255, 0.22)',
          };
}

// 每次挂载独占监听器。只在有未返回的 open 时暂存未知 UUID 的事件。
const MAX_EARLY_SESSIONS = 64;
const MAX_EARLY_CHARS = 256 * 1024;

function createSessionRouter(controls, patchTab, removeTab) {
    const attempts = new Map();
    const opening = new Set();
    const early = new Map();
    const subscriptions = new Map();
    let disposed = false;
    let overflow = false;

    function receive({ payload }, closed) {
        const sid = payload?.session_id ?? payload?.sessionId;
        if (disposed || !sid) return;
        const reason = closed ? (payload.reason || '远程连接已关闭').slice(0, 512) : '';
        const data = payload.data || '';
        for (const attempt of attempts.values()) {
            if (attempt.sid !== sid && attempt.endedSid !== sid) continue;
            if (attempt.cancelled) {
                if (closed) remove(attempt);
                return;
            }
            if (closed) {
                attempt.release();
                attempt.endedSid = null;
                attempt.sid = null;
                attempt.busy = false;
                patchTab(attempt.tabId, { sessionId: null, status: 'closed', error: reason });
            } else {
                controls.get(attempt.tabId)?.writeOutput(data);
            }
            return;
        }
        if (!opening.size) return;
        let pending = early.get(sid);
        if (!pending) {
            if (early.size >= MAX_EARLY_SESSIONS) {
                overflow = true;
                return;
            }
            pending = { text: '', reason: '', truncated: false };
            early.set(sid, pending);
        }
        if (closed) pending.reason = reason;
        else if (!pending.truncated && !pending.reason) {
            const space = MAX_EARLY_CHARS - pending.text.length;
            pending.text += data.slice(0, space);
            pending.truncated = data.length > space;
        }
    }

    function subscribe(name) {
        if (!subscriptions.has(name)) {
            const ready = listen(name, event => receive(event, name === 'ssh-closed'))
                .catch(error => {
                    subscriptions.delete(name);
                    throw error;
                });
            subscriptions.set(name, ready);
        }
        return subscriptions.get(name);
    }

    function finishOpening(attempt) {
        opening.delete(attempt);
        if (!opening.size) {
            early.clear();
            overflow = false;
        }
    }

    function forget(attempt) {
        attempts.delete(attempt.tabId);
        finishOpening(attempt);
        attempt.release();
        attempt.resume?.();
    }

    function remove(attempt) {
        if (attempts.get(attempt.tabId) !== attempt) return;
        forget(attempt);
        removeTab(attempt.tabId, Array.from(attempts.keys()).pop() ?? null);
    }

    return {
        attempts, opening, early, forget, remove, finishOpening,
        isCurrent: attempt => attempts.get(attempt.tabId) === attempt,
        ready: () => Promise.all([subscribe('ssh-output'), subscribe('ssh-closed')]),
        lostEvents: () => overflow,
        dispose() {
            disposed = true;
            for (const attempt of attempts.values()) forget(attempt);
            for (const ready of subscriptions.values()) {
                ready.then(unlisten => unlisten(), () => {}).catch(() => {
                    console.warn('卸载 SSH 事件监听失败');
                });
            }
        },
    };
}

const TerminalPane = ({
    tab,
    isActive,
    isViewVisible,
    fontSize,
    darkMode,
    registerControls,
    getWritableSession,
    onRetry,
    onRetryClose,
    onResetFingerprint,
}) => {
    const containerRef = useRef(null);
    const termRef = useRef(null);
    const fitRef = useRef(null);
    const [fpInput, setFpInput] = useState('');

    useEffect(() => {
        const el = containerRef.current;
        if (!el) return undefined;

        const term = new Terminal({
            fontSize,
            fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
            cursorBlink: true,
            scrollback: 5000,
            theme: getTerminalTheme(darkMode),
        });
        const fitAddon = new FitAddon();
        term.loadAddon(fitAddon);
        term.open(el);
        try {
            fitAddon.fit();
        } catch {
            // 隐藏容器初始化阶段可能暂无尺寸
        }

        const dataDisposable = term.onData((data) => {
            const sid = getWritableSession(tab.tabId);
            if (sid) {
                api.sshWriteSession?.(sid, data);
            }
        });

        termRef.current = term;
        fitRef.current = fitAddon;

        registerControls(tab.tabId, {
            writeOutput: (chunk) => term.write(chunk),
            clear: () => term.clear(),
            focus: () => term.focus(),
            fitAndResize: () => {
                try {
                    fitAddon.fit();
                    const sid = getWritableSession(tab.tabId);
                    if (sid && term.cols > 0 && term.rows > 0) {
                        api.sshResizeSession?.(sid, term.cols, term.rows);
                    }
                } catch {
                    // 忽略无尺寸阶段异常
                }
            },
            getDimensions: () => ({ cols: term.cols || 100, rows: term.rows || 30 }),
        });

        let ro = null;
        if (typeof ResizeObserver !== 'undefined') {
            ro = new ResizeObserver(() => {
                if (!el.offsetParent && el.clientWidth === 0) return;
                try {
                    fitAddon.fit();
                    const sid = getWritableSession(tab.tabId);
                    if (sid && term.cols > 0 && term.rows > 0) {
                        api.sshResizeSession?.(sid, term.cols, term.rows);
                    }
                } catch {
                    // 忽略
                }
            });
            ro.observe(el);
        }

        return () => {
            ro?.disconnect();
            dataDisposable?.dispose?.();
            registerControls(tab.tabId, null);
            term.dispose();
            termRef.current = null;
            fitRef.current = null;
        };
        // 仅按 tabId 挂载一次，确保切换页签与页面不重建终端实例
        // eslint-disable-next-line react-hooks/exhaustive-deps
    }, [tab.tabId]);

    useEffect(() => {
        const term = termRef.current;
        if (!term) return;
        term.options.fontSize = fontSize;
        term.options.theme = getTerminalTheme(darkMode);
        if (isActive && isViewVisible) {
            try {
                fitRef.current?.fit();
                if (tab.sessionId && term.cols > 0 && term.rows > 0) {
                    api.sshResizeSession?.(tab.sessionId, term.cols, term.rows);
                }
            } catch {
                // 忽略
            }
        }
    }, [fontSize, darkMode, isActive, isViewVisible, tab.sessionId]);

    useEffect(() => {
        if (isActive && isViewVisible) {
            try {
                fitRef.current?.fit();
                termRef.current?.focus();
            } catch {
                // 忽略
            }
        }
    }, [isActive, isViewVisible]);

    const expectedHostPort = `${tab.host}:${tab.port}`;

    return (
        <div
            className="relative flex-1 min-h-[380px] rounded-lg overflow-hidden border border-[var(--border-subtle)]"
            style={{
                display: isActive ? 'flex' : 'none',
                flexDirection: 'column',
                background: getTerminalTheme(darkMode).background,
            }}
        >
            {tab.mismatch ? (
                <div className="p-6 max-w-lg mx-auto my-auto space-y-3 bg-[var(--bg-surface)] rounded-xl border border-[var(--border-subtle)] text-xs">
                    <div className="flex items-center gap-2 text-[var(--danger)] font-semibold text-sm">
                        <ShieldAlert size={18} />
                        SSH 主机指纹已变更，连接已拦截
                    </div>
                    <p className="text-[var(--text-secondary)]">
                        主机 <span className="font-mono text-[var(--text-primary)]">{expectedHostPort}</span> 公钥与已钉扎记录不一致。
                    </p>
                    <div className="rounded p-2.5 bg-[var(--bg-elevated)] font-mono space-y-1">
                        <div>原指纹：{tab.mismatch.expected}</div>
                        <div className="text-[var(--danger)]">新指纹：{tab.mismatch.actual}</div>
                    </div>
                    <form
                        className="space-y-2"
                        onSubmit={e => {
                            e.preventDefault();
                            if (fpInput.trim() === expectedHostPort) {
                                onResetFingerprint(tab);
                            }
                        }}
                    >
                        <input
                            className="gm-input w-full font-mono"
                            placeholder={`输入 ${expectedHostPort} 确认重置并重连`}
                            value={fpInput}
                            onChange={e => setFpInput(e.target.value)}
                        />
                        <div className="flex justify-end gap-2">
                            <button
                                type="submit"
                                className="gm-btn gm-btn-danger text-xs"
                                disabled={fpInput.trim() !== expectedHostPort}
                            >
                                重置指纹并重连
                            </button>
                        </div>
                    </form>
                </div>
            ) : (
                <>
                    {tab.status !== 'open' && (
                        <div className="px-3 py-2 text-xs flex items-center justify-between bg-[var(--bg-elevated)] border-b border-[var(--border-subtle)]">
                            <span className={tab.status === 'error' ? 'text-[var(--danger)]' : 'text-[var(--text-secondary)]'}>
                                {tab.status === 'connecting'
                                    ? `正在连接 ${tab.username || 'root'}@${tab.host}:${tab.port}...`
                                    : tab.error || '连接已断开'}
                            </span>
                            {tab.status === 'cleanup' && (
                                <button type="button" className="gm-btn gm-btn-primary text-xs py-1 px-2.5" onClick={() => onRetryClose(tab)}>
                                    重试关闭
                                </button>
                            )}
                            {(tab.status === 'closed' || tab.status === 'error') && (
                                <button
                                    type="button"
                                    className="gm-btn gm-btn-primary text-xs py-1 px-2.5"
                                    onClick={() => onRetry(tab)}
                                >
                                    <RotateCw size={12} />
                                    重新连接
                                </button>
                            )}
                        </div>
                    )}
                </>
            )}
            <div
                ref={containerRef}
                hidden={Boolean(tab.mismatch)}
                className="flex-1 w-full p-2"
                data-testid={`xterm-container-${tab.tabId}`}
            />
        </div>
    );
};

const alwaysCurrent = () => true;

const TerminalView = ({
    servers = [],
    darkMode = true,
    isActiveView = true,
    isCurrent = alwaysCurrent,
    settingsOpen = false,
    pendingOpenServer = null,
    onConsumePendingOpen,
    onNotify,
    onNavigateServers,
}) => {
    const [tabs, setTabs] = useState([]);
    const [activeTabId, setActiveTabId] = useState(null);
    const [fontSize, setFontSize] = useState(readInitialFontSize);
    const [snippetsOpen, setSnippetsOpen] = useState(true);
    const [focusMode, setFocusMode] = useState(false);
    const [pickerOpen, setPickerOpen] = useState(false);
    const pickerAnchor = useRef(null);
    const pickerPanel = useRef(null);
    const showPicker = pickerOpen && isActiveView && !settingsOpen;

    useLayoutEffect(() => {
        if (!showPicker) {
            setPickerOpen(false);
            return;
        }
        const anchor = pickerAnchor.current;
        const panel = pickerPanel.current;
        const position = () => {
            const rect = anchor.getBoundingClientRect();
            const below = window.innerHeight - rect.bottom - 12;
            const above = rect.top - 12;
            const up = below < 200 && above > below;
            Object.assign(panel.style, {
                left: `${Math.max(8, Math.min(rect.left, window.innerWidth - panel.offsetWidth - 8))}px`,
                top: up ? 'auto' : `${rect.bottom + 4}px`,
                bottom: up ? `${window.innerHeight - rect.top + 4}px` : 'auto',
                maxHeight: `${Math.max(0, up ? above : below)}px`,
            });
        };
        const dismissOutside = event => {
            if (!anchor.contains(event.target) && !panel.contains(event.target)) setPickerOpen(false);
        };
        const onKey = event => {
            if (event.key === 'Escape') {
                event.preventDefault();
                event.stopPropagation();
                setPickerOpen(false);
                anchor.focus();
            } else if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
                const buttons = Array.from(panel.querySelectorAll('button'));
                if (!buttons.length) return;
                event.preventDefault();
                const index = buttons.indexOf(document.activeElement);
                const delta = event.key === 'ArrowDown' ? 1 : -1;
                buttons[(index + delta + buttons.length) % buttons.length].focus();
            }
        };
        position();
        (panel.querySelector('button') || panel).focus({ preventScroll: true });
        window.addEventListener('resize', position);
        window.addEventListener('scroll', position, true);
        document.addEventListener('pointerdown', dismissOutside, true);
        document.addEventListener('focusin', dismissOutside, true);
        document.addEventListener('keydown', onKey, true);
        return () => {
            window.removeEventListener('resize', position);
            window.removeEventListener('scroll', position, true);
            document.removeEventListener('pointerdown', dismissOutside, true);
            document.removeEventListener('focusin', dismissOutside, true);
            document.removeEventListener('keydown', onKey, true);
        };
    }, [showPicker]);

    const controlsMapRef = useRef(new Map());
    const routerRef = useRef(null);
    const tabSeqRef = useRef(0);
    const consumedSeqRef = useRef(null);
    const notifyRef = useRef(onNotify);
    useLayoutEffect(() => { notifyRef.current = onNotify; }, [onNotify]);

    const patchTab = useCallback((tabId, patch) => {
        setTabs(prev => prev.map(t => t.tabId === tabId ? { ...t, ...patch } : t));
    }, []);

    const closeSession = useCallback(async sid => {
        try {
            const result = await api.sshCloseSession(sid);
            if (result?.success) return true;
        } catch {
            // IPC 拒绝与业务失败走同一提示，不记录会话内容。
        }
        notifyRef.current?.('SSH 会话关闭失败，连接可能仍在运行', 'error');
        return false;
    }, []);

    useLayoutEffect(() => {
        const router = createSessionRouter(controlsMapRef.current, patchTab, (tabId, fallback) => {
            setActiveTabId(current => current === tabId ? fallback : current);
            setTabs(prev => prev.filter(t => t.tabId !== tabId));
        });
        routerRef.current = router;
        return () => {
            routerRef.current = null;
            for (const attempt of router.attempts.values()) {
                if (attempt.sid && !attempt.closing) void closeSession(attempt.sid);
            }
            router.dispose();
        };
    }, [closeSession, patchTab]);

    const registerControls = useCallback((tabId, controls) => {
        if (controls) {
            controlsMapRef.current.set(tabId, controls);
            routerRef.current?.attempts.get(tabId)?.resume?.();
        } else {
            controlsMapRef.current.delete(tabId);
        }
    }, []);

    const getWritableSession = useCallback(tabId => {
        const attempt = routerRef.current?.attempts.get(tabId);
        return attempt && !attempt.cancelled && !attempt.busy ? attempt.sid : null;
    }, []);

    // 在途打开取消后保留只读标签，直到精确的 UUID 已关闭，或收到该会话自然断开的事件。
    const closeAttempt = useCallback(async (router, attempt) => {
        if (!router.isCurrent(attempt) || attempt.closing) return;
        attempt.cancelled = true;
        patchTab(attempt.tabId, { sessionId: null, mismatch: null, status: 'closing', error: '正在关闭 SSH 连接…' });
        if (router.opening.has(attempt)) return;
        if (!attempt.sid) {
            router.remove(attempt);
            return;
        }
        attempt.closing = true;
        const closed = await closeSession(attempt.sid);
        if (!router.isCurrent(attempt)) return;
        if (closed) {
            router.remove(attempt);
        } else {
            attempt.closing = false;
            patchTab(attempt.tabId, { status: 'cleanup', error: 'SSH 连接关闭失败，请重试关闭' });
        }
    }, [closeSession, patchTab]);

    const connectTab = useCallback(
        async (tabId, server, previous = null) => {
            const router = routerRef.current;
            if (!router || !isCurrent()) return;
            if (previous && (!router.isCurrent(previous) || previous.busy || previous.cancelled || previous.sid)) return;
            let release;
            try {
                release = getAdapter().beginTerminalActivity();
            } catch {
                if (!previous) {
                    setTabs(prev => prev.filter(t => t.tabId !== tabId));
                    const fallback = Array.from(router.attempts.keys()).pop() ?? null;
                    setActiveTabId(current => current === tabId ? fallback : current);
                }
                notifyRef.current?.('正在恢复备份，请刷新服务器后重试', 'error');
                return;
            }
            if (previous) router.forget(previous);
            const attempt = { tabId, token: Symbol(), sid: null, busy: true, release };
            router.attempts.set(tabId, attempt);
            patchTab(tabId, { token: attempt.token, sessionId: null, status: 'connecting', error: '', mismatch: null });

            const fail = (message) => {
                if (!router.isCurrent(attempt)) return;
                attempt.release();
                attempt.busy = false;
                const mismatch = parseHostKeyMismatch(message);
                patchTab(tabId, { status: 'error', error: message, mismatch });
                notifyRef.current?.(mismatch ? 'SSH 主机指纹已变更' : message, 'error');
            };
            try {
                await router.ready();
            } catch {
                fail('无法监听 SSH 事件，请重新连接');
                return;
            }
            if (!router.isCurrent(attempt)) return;
            // 先等 xterm 挂载，再允许后端启动；不用 React 提交的 sessionId 路由事件。
            if (!controlsMapRef.current.has(tabId)) {
                await new Promise(resolve => { attempt.resume = resolve; });
                delete attempt.resume;
                if (!router.isCurrent(attempt)) return;
            }
            const controls = controlsMapRef.current.get(tabId);
            const { cols, rows } = controls.getDimensions();
            router.opening.add(attempt);
            let res;
            try {
                res = await api.sshOpenSession(server.id, cols, rows);
            } catch {
                res = { success: false, message: '连接 SSH 失败' };
            }
            const sid = res.success && res.data?.sessionId;
            const pending = router.early.get(sid);
            const lost = !pending && router.lostEvents();
            router.early.delete(sid);
            router.finishOpening(attempt);
            if (!router.isCurrent(attempt)) {
                if (sid) await closeSession(sid);
                return;
            }
            if (attempt.cancelled) {
                if (!sid || pending?.reason) router.remove(attempt);
                else {
                    attempt.sid = sid;
                    await closeAttempt(router, attempt);
                }
                return;
            }
            if (!sid) {
                fail(res.message || '连接 SSH 失败');
                return;
            }
            if (pending?.text) controls.writeOutput(pending.text);
            if (pending?.truncated || lost) notifyRef.current?.('SSH 首屏输出超过缓存上限，内容可能不完整', 'error');
            if (pending?.reason) {
                attempt.release();
                attempt.busy = false;
                patchTab(tabId, { status: 'closed', error: pending.reason });
                return;
            }
            attempt.sid = sid;
            // 后端先移除会话，再等待 disconnect 并发送 closed。只核对一次，期间仍接收输出。
            const sessions = await api.sshListSessions?.();
            if (!router.isCurrent(attempt) || attempt.cancelled || !attempt.sid) return;
            attempt.busy = false;
            if (sessions?.success && !sessions.data.some(item => item.sessionId === sid)) {
                attempt.release();
                // 只保留尾部事件的路由，不再允许输入。重试会整体替换这条记录。
                attempt.endedSid = sid;
                attempt.sid = null;
                patchTab(tabId, { status: 'closed', error: '远程连接已关闭' });
                return;
            }
            patchTab(tabId, { sessionId: sid, status: 'open' });
            controls.focus();
        },
        [closeAttempt, closeSession, patchTab, isCurrent],
    );

    const openServerTab = useCallback(
        (server) => {
            if (!server || !isCurrent() || !routerRef.current) return;
            tabSeqRef.current += 1;
            const tabId = `ssh-tab-${tabSeqRef.current}`;
            const newTab = {
                tabId,
                sessionId: null,
                serverId: server.id,
                serverName: server.name,
                host: server.host,
                port: server.port,
                username: server.username,
                status: 'connecting',
                error: '',
                mismatch: null,
            };
            setTabs(prev => [...prev, newTab]);
            setActiveTabId(tabId);
            setPickerOpen(false);
            connectTab(tabId, server);
        },
        [connectTab, isCurrent],
    );

    // 处理从「服务器台账 -> 打开终端」跳转过来的目标服务器
    useEffect(() => {
        const seq = pendingOpenServer?.seq;
        if (!seq || consumedSeqRef.current === seq) return;
        const target = pendingOpenServer.server || servers.find(s => s.id === pendingOpenServer.serverId);
        if (!target) return;
        // StrictMode 首次模拟卸载时撤销尚未消费的指令。
        let cancelled = false;
        queueMicrotask(() => {
            if (cancelled || !routerRef.current || consumedSeqRef.current === seq) return;
            consumedSeqRef.current = seq;
            openServerTab(target);
            onConsumePendingOpen?.(seq);
        });
        return () => { cancelled = true; };
    }, [pendingOpenServer, servers, openServerTab, onConsumePendingOpen]);

    const closeTab = useCallback(tab => {
        const router = routerRef.current;
        const attempt = router?.attempts.get(tab.tabId);
        if (attempt && attempt.token === tab.token) void closeAttempt(router, attempt);
    }, [closeAttempt]);

    const activeTab = useMemo(
        () => tabs.find(t => t.tabId === activeTabId) || null,
        [tabs, activeTabId],
    );

    const updateFontSize = (delta) => {
        setFontSize(prev => {
            const next = Math.max(11, Math.min(22, prev + delta));
            try {
                localStorage.setItem(FONT_SIZE_KEY, String(next));
            } catch {
                // 忽略
            }
            return next;
        });
    };

    const handleInsertSnippet = async (snippet) => {
        if (!activeTab?.sessionId || activeTab.status !== 'open' || getWritableSession(activeTab.tabId) !== activeTab.sessionId) {
            onNotify?.('当前没有已连接的终端会话', 'error');
            return;
        }
        // 仅插入命令文本，不自动发送回车
        await api.sshWriteSession?.(activeTab.sessionId, snippet.command);
        controlsMapRef.current.get(activeTab.tabId)?.focus();
    };

    const handleRetryTab = (tab) => {
        const previous = routerRef.current?.attempts.get(tab.tabId);
        if (!previous || previous.token !== tab.token) return;
        connectTab(tab.tabId, { id: tab.serverId }, previous);
    };

    const handleResetFingerprintAndRetry = async (tab) => {
        const router = routerRef.current;
        const attempt = router?.attempts.get(tab.tabId);
        if (!isCurrent() || !attempt || attempt.token !== tab.token || attempt.busy || !tab.mismatch) return;
        attempt.busy = true;
        const res = await api.resetServerHostFingerprint(tab.serverId);
        if (!router.isCurrent(attempt)) return;
        attempt.busy = false;
        if (!res.success) {
            onNotify?.(res.message || '重置主机指纹失败', 'error');
            return;
        }
        onNotify?.('已清除旧指纹，正在重新建立连接');
        handleRetryTab(tab);
    };

    const toolbarControls = (
        <GlassCapsule>
            <button
                type="button"
                className="gbtn icon"
                onClick={() => updateFontSize(-1)}
                title="减小字号"
                aria-label="减小字号"
            >
                <ZoomOut size={14} />
            </button>
            <span className="text-[11px] font-mono muted px-1 tabular-nums">
                {fontSize}px
            </span>
            <button
                type="button"
                className="gbtn icon"
                onClick={() => updateFontSize(1)}
                title="增大字号"
                aria-label="增大字号"
            >
                <ZoomIn size={14} />
            </button>
            <button
                type="button"
                className="gbtn icon"
                onClick={() => {
                    if (activeTab) {
                        controlsMapRef.current.get(activeTab.tabId)?.clear();
                        controlsMapRef.current.get(activeTab.tabId)?.focus();
                    }
                }}
                title="清空屏幕"
                aria-label="清空屏幕"
                disabled={!activeTab}
            >
                <Eraser size={14} />
            </button>
            <button
                type="button"
                className={`gbtn ${snippetsOpen ? 'prominent glass' : ''}`}
                onClick={() => setSnippetsOpen(v => !v)}
                title="快捷命令条"
            >
                <Command size={13} />
                <span>快捷命令</span>
            </button>
            <button
                type="button"
                className="gbtn icon"
                onClick={() => setFocusMode(v => !v)}
                title={focusMode ? '退出专注模式' : '专注模式'}
                aria-label={focusMode ? '退出专注模式' : '专注模式'}
            >
                {focusMode ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
            </button>
        </GlassCapsule>
    );

    return (
        <>
            {!focusMode && (
                <PageToolbar
                    title="SSH 终端"
                    subtitle="多标签持久化会话 · 切换视图不中断"
                    right={toolbarControls}
                />
            )}

            <div
                className={`${
                    focusMode
                        ? 'fixed inset-0 z-50 p-4 bg-[var(--win)] h-screen'
                        : 'page page-full page-in'
                } flex flex-col gap-3`}
                style={focusMode ? undefined : { height: 'calc(100vh - var(--titlebar-h) - 82px)', paddingBottom: 20 }}
            >
                {/* 顶部标签栏 */}
                <div className="gm-card px-3 py-2 flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5 overflow-x-auto min-w-0 max-w-full whitespace-nowrap">
                        <span className="flex items-center gap-1.5 text-xs font-semibold text-[var(--text-primary)] pr-2">
                            <FluentIcon name="terminal" size={16} style={{ color: 'var(--accent)' }} />
                            <span>会话标签</span>
                        </span>
                        {tabs.map(tab => (
                            <div
                                key={tab.tabId}
                                className={`flex items-center gap-1.5 px-3 py-1 rounded-full text-xs border transition-colors ${
                                    tab.tabId === activeTabId
                                        ? 'bg-[var(--accent-soft)] border-[var(--accent)] text-[var(--text-primary)] font-semibold'
                                        : 'bg-[var(--bg-elevated)] border-[var(--border-subtle)] text-[var(--text-secondary)]'
                                }`}
                            >
                                <button
                                    type="button"
                                    className="flex items-center gap-1.5"
                                    onClick={() => setActiveTabId(tab.tabId)}
                                >
                                    <span
                                        className="w-2 h-2 rounded-full"
                                        style={{
                                            background:
                                                tab.status === 'open'
                                                    ? 'var(--success)'
                                                    : tab.status === 'connecting'
                                                        ? 'var(--warning)'
                                                        : 'var(--danger)',
                                        }}
                                    />
                                    <span>{tab.serverName}{tab.status === 'cleanup' ? '（待清理）' : tab.status === 'closing' ? '（关闭中）' : ''}</span>
                                </button>
                                <button
                                    type="button"
                                    className="hover:text-[var(--danger)]"
                                    onClick={() => closeTab(tab)}
                                    aria-label={`关闭标签 ${tab.serverName}`}
                                >
                                    <X size={12} />
                                </button>
                            </div>
                        ))}
                        <div className="relative">
                            <button
                                type="button"
                                className="btn"
                                style={{ height: 28, padding: '0 10px', fontSize: '12px' }}
                                ref={pickerAnchor}
                                aria-expanded={showPicker}
                                onClick={() => setPickerOpen(v => !v)}
                            >
                                <Plus size={13} />
                                <span>新建连接</span>
                            </button>
                            {showPicker && renderInBody(
                                <div
                                    ref={pickerPanel}
                                    tabIndex={-1}
                                    className="gm-panel glass w-64 p-2 space-y-1"
                                    style={{ position: 'fixed', zIndex: 55, maxWidth: 'calc(100vw - 16px)', overflowY: 'auto', overscrollBehavior: 'contain' }}
                                    data-lens="panel"
                                >
                                    {servers.length === 0 ? (
                                        <div className="p-2 text-xs text-[var(--text-secondary)] space-y-2">
                                            <div>暂无可用服务器</div>
                                            {onNavigateServers && (
                                                <button
                                                    type="button"
                                                    className="gm-btn gm-btn-primary text-xs w-full"
                                                    onClick={() => {
                                                        setPickerOpen(false);
                                                        onNavigateServers();
                                                    }}
                                                >
                                                    前往添加服务器
                                                </button>
                                            )}
                                        </div>
                                    ) : (
                                        servers.map(srv => (
                                            <button
                                                key={srv.id}
                                                type="button"
                                                title={`${srv.name} · ${srv.host}`}
                                                className="w-full text-left px-2.5 py-1.5 rounded-lg hover:bg-[var(--bg-hover)] text-xs flex items-center justify-between gap-2"
                                                onClick={() => openServerTab(srv)}
                                            >
                                                <span className="truncate font-medium text-[var(--text-primary)]">
                                                    {srv.name}
                                                </span>
                                                <span className="font-mono text-[10px] text-[var(--text-muted)] max-w-[55%] truncate shrink-0">
                                                    {srv.host}
                                                </span>
                                            </button>
                                        ))
                                    )}
                                </div>
                            )}
                        </div>
                    </div>

                    {focusMode && toolbarControls}
                </div>

                {/* 快捷运维命令条（只插入不自动回车） */}
                {snippetsOpen && (
                    <div className="gm-card px-3 py-2 flex flex-wrap items-center gap-1.5">
                        <span className="text-[11px] text-[var(--text-secondary)] mr-1">
                            快捷命令（点击插入不回车）：
                        </span>
                        {QUICK_SNIPPETS.map(item => (
                            <button
                                key={item.label}
                                type="button"
                                className="gm-btn gm-btn-ghost text-xs py-0.5 px-2"
                                onClick={() => handleInsertSnippet(item)}
                                title={item.command}
                            >
                                {item.label}
                            </button>
                        ))}
                    </div>
                )}

                {/* 主终端区域或空状态 */}
                {tabs.length === 0 ? (
                    <div className="group flex-1 flex flex-col items-center justify-center p-8 text-center">
                        <EmptyState
                            icon="terminal"
                            title="选择一个服务器开启多标签 SSH 会话"
                            description="切换左侧工作区视图时，已打开的终端标签将保持连接不中断。"
                            action={
                                servers.length > 0 ? (
                                    <div className="flex flex-wrap justify-center gap-2 max-w-xl mt-3">
                                        {servers.map(srv => (
                                            <button
                                                key={srv.id}
                                                type="button"
                                                className="btn primary"
                                                onClick={() => openServerTab(srv)}
                                            >
                                                <TerminalIcon size={13} />
                                                <span>连接 {srv.name}</span>
                                            </button>
                                        ))}
                                    </div>
                                ) : (
                                    onNavigateServers && (
                                        <button
                                            type="button"
                                            className="btn primary mt-3"
                                            onClick={onNavigateServers}
                                        >
                                            前往服务器台账添加主机
                                        </button>
                                    )
                                )
                            }
                        />
                    </div>
                ) : (
                    <div className="flex-1 flex flex-col min-h-0">
                        {tabs.map(tab => (
                            <TerminalPane
                                key={tab.tabId}
                                tab={tab}
                                isActive={tab.tabId === activeTabId}
                                isViewVisible={isActiveView}
                                fontSize={fontSize}
                                darkMode={darkMode}
                                registerControls={registerControls}
                                getWritableSession={getWritableSession}
                                onRetryClose={closeTab}
                                onRetry={handleRetryTab}
                                onResetFingerprint={handleResetFingerprintAndRetry}
                            />
                        ))}
                    </div>
                )}
            </div>
        </>
    );
};

export default TerminalView;
