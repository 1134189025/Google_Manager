import { describe, expect, it, vi, beforeEach } from 'vitest';
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';

vi.mock('../services/api', async () => {
    const mod = await import('./mocks/api');
    return { default: mod.mockApi };
});

vi.mock('../utils/dialogs', () => ({
    confirmDialog: vi.fn().mockResolvedValue(true),
    messageDialog: vi.fn().mockResolvedValue(undefined),
}));

import { mockApi } from './mocks/api';
import { confirmDialog } from '../utils/dialogs';
import AccountListView from '../components/AccountListView';
import AiSubscriptionsView from '../components/AiSubscriptionsView';

const makeAccount = (id, email, status = 'inactive') => ({
    id,
    email,
    password: 'pw',
    recovery: '',
    phone: '',
    secret: '',
    smsUrl: '',
    regYear: '2025',
    country: 'US',
    groupName: '',
    remark: '',
    status,
    createdAt: '2026-11-01 00:00:00',
    updatedAt: '2026-11-01 00:00:00',
});

describe('账号权益 / 反重力封禁 / Colab 计算单元自动检测交互', () => {
    beforeEach(() => {
        vi.clearAllMocks();
        mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: {} });
        mockApi.getAccountProbeSettings.mockResolvedValue({
            success: true,
            data: {
                autoSyncStatus: true,
                respectManualStatus: false,
                openOauthInAccountBrowser: true,
                batchDelayMs: 500,
                autoRefreshHours: 0,
            },
        });
        mockApi.getColabOauthConfig.mockResolvedValue({
            success: true,
            data: { configured: false, source: '未配置', clientIdHint: null, hasClientSecret: false },
        });
        mockApi.getGeminiOauthConfig = vi.fn().mockResolvedValue({
            success: true,
            data: { configured: true, source: '本地设置', clientIdHint: '123456…abcdef', hasClientSecret: true },
        });
        mockApi.getAiSubscriptions = vi.fn().mockResolvedValue({ success: true, data: [] });
        mockApi.refreshAiSubscriptionQuota = vi.fn();
    });

    it('表格渲染反重力状态与 Colab 剩余 CU，支持直点验证页、快捷筛选与单号弹窗应用档位', async () => {
        const user = userEvent.setup();
        const accounts = [
            makeAccount(1, 'banned@gmail.com', 'pro'),
            makeAccount(2, 'verify@gmail.com', 'inactive'),
            makeAccount(3, 'ok@gmail.com', 'ultra'),
        ];

        mockApi.getAccountProbes.mockResolvedValue({
            success: true,
            data: [
                {
                    accountId: 1,
                    hasGeminiOauth: true,
                    hasColabOauth: true,
                    detectedStatus: 'ultra_lite',
                    detectedTierId: 'g1-ultra-lite-tier',
                    antigravityStatus: 'banned',
                    antigravityReasonCode: 'TOS_VIOLATION',
                    antigravityMessage: '违反条款已禁用',
                    colabComputeUnits: 0,
                    manualStatusLocked: true,
                },
                {
                    accountId: 2,
                    hasGeminiOauth: true,
                    hasColabOauth: false,
                    detectedStatus: 'pro',
                    antigravityStatus: 'verify_required',
                    antigravityActionUrl: 'https://accounts.google.com/verify?authuser=verify%40gmail.com',
                    colabComputeUnits: 87.5,
                    colabTier: 'PRO',
                },
                {
                    accountId: 3,
                    hasGeminiOauth: true,
                    hasColabOauth: true,
                    detectedStatus: 'ultra',
                    antigravityStatus: 'normal',
                    colabComputeUnits: 120,
                    colabTier: 'PRO_PLUS',
                },
            ],
        });
        mockApi.applyDetectedAccountStatus.mockResolvedValue({
            success: true,
            data: {
                account: { ...accounts[0], status: 'ultra_lite' },
                probe: {
                    accountId: 1,
                    hasGeminiOauth: true,
                    hasColabOauth: true,
                    detectedStatus: 'ultra_lite',
                    antigravityStatus: 'banned',
                    colabComputeUnits: 0,
                    manualStatusLocked: false,
                },
            },
        });

        const onRefreshAccounts = vi.fn();
        render(
            <AccountListView
                accounts={accounts}
                allAccounts={accounts}
                search=""
                setSearch={vi.fn()}
                groupFilter={null}
                setGroupFilter={vi.fn()}
                allGroups={[]}
                copyToClipboard={vi.fn()}
                toggleStatus={vi.fn()}
                onEdit={vi.fn()}
                onDelete={vi.fn()}
                onBatchDelete={vi.fn()}
                onInlineEdit={vi.fn()}
                onInlineEditMany={vi.fn()}
                onRefreshAccounts={onRefreshAccounts}
                loading={false}
                onNotify={vi.fn()}
            />,
        );

        // 等待探针加载并校验表格显示
        await screen.findByText('反重力 封禁');
        expect(screen.getByText('需验证 ↗')).toBeInTheDocument();
        expect(screen.getByText('Colab 87.5 CU')).toBeInTheDocument();
        expect(screen.getByText('Colab 120 CU')).toBeInTheDocument();

        // 点击「需验证 ↗」直接调用独立浏览器打开验证链接
        await user.click(screen.getByText('需验证 ↗'));
        expect(mockApi.openAccountBrowserUrl).toHaveBeenCalledWith(
            2,
            'https://accounts.google.com/verify?authuser=verify%40gmail.com',
        );

        // 点击快捷筛选「反重力封禁」只留 1 行
        const filterGroup = screen.getByRole('group', { name: '检测状态快捷筛选' });
        await user.click(within(filterGroup).getByRole('button', { name: /反重力封禁/ }));
        expect(screen.getByText('banned@gmail.com')).toBeInTheDocument();
        expect(screen.queryByText('ok@gmail.com')).not.toBeInTheDocument();

        // 点击「反重力 封禁」打开单号详情弹窗，点击「应用为 Ultra Lite」
        await user.click(screen.getByText('反重力 封禁'));
        const dialog = await screen.findByRole('dialog', { name: '账号权益与状态检测' });
        await user.click(within(dialog).getByRole('button', { name: /应用为「Ultra Lite」/ }));
        await waitFor(() => {
            expect(mockApi.applyDetectedAccountStatus).toHaveBeenCalledWith(1);
            expect(onRefreshAccounts).toHaveBeenCalled();
        });
    });

    it('批量检测默认走纯 OAuth（allowBrowserFallback=false），显式勾选含无头兜底时弹窗确认并传 true', async () => {
        const user = userEvent.setup();
        const accounts = [
            makeAccount(10, 'a@gmail.com', 'inactive'),
            makeAccount(11, 'b@gmail.com', 'inactive'),
        ];

        mockApi.getAccountProbes.mockResolvedValue({
            success: true,
            data: [
                { accountId: 10, hasGeminiOauth: true, hasColabOauth: false, antigravityStatus: 'unknown' },
                { accountId: 11, hasGeminiOauth: true, hasColabOauth: false, antigravityStatus: 'unknown' },
            ],
        });
        mockApi.probeAccount.mockImplementation(async (id) => ({
            success: true,
            data: {
                probe: { accountId: id, hasGeminiOauth: true, hasColabOauth: false, antigravityStatus: 'normal', colabComputeUnits: 42 },
                account: accounts.find(a => a.id === id),
                statusSynced: false,
                warnings: [],
            },
        }));

        render(
            <AccountListView
                accounts={accounts}
                allAccounts={accounts}
                search=""
                setSearch={vi.fn()}
                groupFilter={null}
                setGroupFilter={vi.fn()}
                allGroups={[]}
                copyToClipboard={vi.fn()}
                toggleStatus={vi.fn()}
                onEdit={vi.fn()}
                onDelete={vi.fn()}
                onBatchDelete={vi.fn()}
                onInlineEdit={vi.fn()}
                onInlineEditMany={vi.fn()}
                onRefreshAccounts={vi.fn()}
                loading={false}
                onNotify={vi.fn()}
            />,
        );

        await waitFor(() => expect(mockApi.getAccountProbes).toHaveBeenCalled());

        // 勾选第一行，点击默认「批量检测」-> 必须传 allowBrowserFallback: false
        const checkboxes = screen.getAllByRole('checkbox');
        await user.click(checkboxes[1]);
        await user.click(screen.getByRole('button', { name: '批量检测' }));

        await waitFor(() => {
            expect(mockApi.probeAccount).toHaveBeenCalledWith(10, {
                scope: 'all',
                allowBrowserFallback: false,
            });
        });

        mockApi.probeAccount.mockClear();

        // 点击「含无头测 Colab」-> 先经 confirmDialog 确认，再传 allowBrowserFallback: true
        await user.click(screen.getByRole('button', { name: '含无头测 Colab' }));
        await waitFor(() => {
            expect(confirmDialog).toHaveBeenCalled();
            expect(mockApi.probeAccount).toHaveBeenCalledWith(10, {
                scope: 'all',
                allowBrowserFallback: true,
            });
        });
    });

    it('AI 订阅页刷新 Gemini 额度后自动触发 onGoogleAccountSynced 双向联动回调', async () => {
        const user = userEvent.setup();
        const sub = {
            id: 55,
            name: 'Gemini Ultra',
            provider: 'Google',
            plan: 'Google AI Ultra',
            oauthProvider: 'gemini',
            oauthConnected: true,
            googleAccountId: 1,
            googleAccountEmail: 'u@gmail.com',
            usage: null,
            usageError: null,
        };
        mockApi.getAiSubscriptions.mockResolvedValue({ success: true, data: [sub] });
        mockApi.refreshAiSubscriptionQuota.mockResolvedValue({
            success: true,
            data: { ...sub, usage: { status: 'available', windows: [] } },
        });

        const onGoogleAccountSynced = vi.fn();
        render(
            <AiSubscriptionsView
                googleAccounts={[makeAccount(1, 'u@gmail.com', 'inactive')]}
                onNotify={vi.fn()}
                onGoogleAccountSynced={onGoogleAccountSynced}
            />,
        );

        const refreshBtn = await screen.findByRole('button', { name: /刷新额度/ });
        await user.click(refreshBtn);

        await waitFor(() => {
            expect(mockApi.refreshAiSubscriptionQuota).toHaveBeenCalledWith(55);
            expect(onGoogleAccountSynced).toHaveBeenCalledTimes(1);
        });
    });

    it('单号与批量探测遇到错误（即使已有旧余额）准确提示失败并计入失败数', async () => {
        const user = userEvent.setup();
        const accounts = [makeAccount(21, 'err@gmail.com', 'pro')];
        mockApi.getAccountProbes.mockResolvedValue({
            success: true,
            data: [
                {
                    accountId: 21,
                    hasGeminiOauth: true,
                    hasColabOauth: true,
                    antigravityStatus: 'normal',
                    colabComputeUnits: 50,
                },
            ],
        });
        mockApi.probeAccount.mockResolvedValue({
            success: true,
            data: {
                probe: {
                    accountId: 21,
                    hasGeminiOauth: true,
                    hasColabOauth: true,
                    antigravityStatus: 'error',
                    antigravityMessage: '网络连接超时',
                    colabComputeUnits: 50,
                    colabError: 'Colab OAuth 凭据已失效（HTTP 401）',
                },
                account: accounts[0],
                statusSynced: false,
                warnings: ['Colab OAuth 查询失败：Colab OAuth 凭据已失效（HTTP 401）'],
            },
        });

        const onNotify = vi.fn();
        render(
            <AccountListView
                accounts={accounts}
                allAccounts={accounts}
                search=""
                setSearch={vi.fn()}
                groupFilter={null}
                setGroupFilter={vi.fn()}
                allGroups={[]}
                copyToClipboard={vi.fn()}
                toggleStatus={vi.fn()}
                onEdit={vi.fn()}
                onDelete={vi.fn()}
                onBatchDelete={vi.fn()}
                onInlineEdit={vi.fn()}
                onInlineEditMany={vi.fn()}
                onRefreshAccounts={vi.fn()}
                loading={false}
                onNotify={onNotify}
            />,
        );

        await screen.findByText('Colab 50 CU');

        // 勾选并点击批量检测：全失败应计入「成功 0 个，失败 1 个」且类型为 error
        const checkboxes = screen.getAllByRole('checkbox');
        await user.click(checkboxes[1]);
        await user.click(screen.getByRole('button', { name: '批量检测' }));

        await waitFor(() => {
            expect(onNotify).toHaveBeenCalledWith(
                expect.stringMatching(/成功 0 个.*失败 1 个/),
                'error',
            );
        });
    });

    it('AccountProbeDialog OAuth 轮询在父组件高频重渲染下不被取消并正常自动完成', async () => {
        const user = userEvent.setup();
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const { default: AccountProbeDialog } = await import('../components/AccountProbeDialog');
            const account = makeAccount(31, 'poll@gmail.com', 'inactive');
            mockApi.startAccountOauth.mockResolvedValue({
                success: true,
                data: {
                    sessionId: 'sess-poll',
                    mode: 'loopback',
                    authorizeUrl: 'https://accounts.google.com/o/oauth2/v2/auth',
                    redirectUri: 'http://localhost:1234/oauth2callback',
                    manualCallback: false,
                },
            });
            mockApi.getAccountOauthStatus.mockResolvedValue({
                success: true,
                data: { status: 'connected', error: '', subscriptionId: 0, accountId: 31 },
            });
            const onProbe = vi.fn().mockResolvedValue({ success: true });
            const onNotify = vi.fn();

            const { rerender } = render(
                <AccountProbeDialog
                    isOpen
                    account={account}
                    probe={null}
                    onProbeAccount={(...args) => onProbe(...args)}
                    onNotify={(...args) => onNotify(...args)}
                    onClose={vi.fn()}
                />,
            );

            await user.click(screen.getByRole('button', { name: '一键授权' }));
            await screen.findByText(/正在等待 Google \/ 反重力 OAuth 授权完成/);

            // 模拟父组件每 500ms 重渲染并传入新的内联回调（2FA/SMS 倒计时场景）
            await vi.advanceTimersByTimeAsync(500);
            rerender(
                <AccountProbeDialog
                    isOpen
                    account={account}
                    probe={null}
                    onProbeAccount={(...args) => onProbe(...args)}
                    onNotify={(...args) => onNotify(...args)}
                    onClose={vi.fn()}
                />,
            );
            await vi.advanceTimersByTimeAsync(800);

            await waitFor(() => {
                expect(mockApi.getAccountOauthStatus).toHaveBeenCalledWith('sess-poll');
                expect(onProbe).toHaveBeenCalledWith(31, {
                    scope: 'antigravity',
                    allowBrowserFallback: false,
                });
            });
        } finally {
            vi.useRealTimers();
        }
    });

    it('AccountProbeDialog 手动回调完成期间暂停轮询并拦截在途轮询返回，仅触发一次 onProbeAccount', async () => {
        const user = userEvent.setup();
        vi.useFakeTimers({ shouldAdvanceTime: true });
        try {
            const { default: AccountProbeDialog } = await import('../components/AccountProbeDialog');
            const account = makeAccount(32, 'manual@gmail.com', 'inactive');
            mockApi.startAccountOauth.mockResolvedValue({
                success: true,
                data: {
                    sessionId: 'sess-manual',
                    mode: 'loopback',
                    authorizeUrl: 'https://accounts.google.com/o/oauth2/v2/auth',
                    redirectUri: 'http://localhost:1234/oauth2callback',
                    manualCallback: true,
                },
            });
            let resolveInFlightPoll;
            mockApi.getAccountOauthStatus.mockImplementation(
                () => new Promise((resolve) => {
                    resolveInFlightPoll = resolve;
                }),
            );
            let resolveComplete;
            mockApi.completeAccountOauth.mockImplementation(
                () => new Promise((resolve) => {
                    resolveComplete = resolve;
                }),
            );
            const onProbe = vi.fn().mockResolvedValue({ success: true });

            render(
                <AccountProbeDialog
                    isOpen
                    account={account}
                    probe={null}
                    onProbeAccount={onProbe}
                    onProbeUpdated={vi.fn()}
                    onNotify={vi.fn()}
                    onClose={vi.fn()}
                />,
            );

            await user.click(screen.getByRole('button', { name: '一键授权' }));
            const input = await screen.findByPlaceholderText(/粘贴 http:\/\/localhost/);

            // 触发一次轮询进入在途态，再推进 1250ms 确认慢响应期间不会重叠发出第二次轮询
            await vi.advanceTimersByTimeAsync(1250);
            expect(mockApi.getAccountOauthStatus).toHaveBeenCalledTimes(1);
            await vi.advanceTimersByTimeAsync(1250);
            expect(mockApi.getAccountOauthStatus).toHaveBeenCalledTimes(1);

            fireEvent.change(input, {
                target: { value: 'http://localhost:1234/oauth2callback?code=abc&state=xyz' },
            });
            mockApi.getAccountOauthStatus.mockClear();
            await user.click(screen.getByRole('button', { name: '手动提交' }));

            // 手动提交进行中：之前在途的轮询即便此刻返回 connected 也必须被拦截，且不会再发起新轮询
            resolveInFlightPoll({
                success: true,
                data: { status: 'connected', error: '', subscriptionId: 0, accountId: 32 },
            });
            await vi.advanceTimersByTimeAsync(2500);
            expect(mockApi.getAccountOauthStatus).not.toHaveBeenCalled();
            expect(onProbe).not.toHaveBeenCalled();

            resolveComplete({
                success: true,
                data: { accountId: 32, hasGeminiOauth: true, antigravityStatus: 'unknown' },
            });

            await waitFor(() => {
                expect(onProbe).toHaveBeenCalledTimes(1);
                expect(onProbe).toHaveBeenCalledWith(32, {
                    scope: 'antigravity',
                    allowBrowserFallback: false,
                });
            });
        } finally {
            vi.useRealTimers();
        }
    });

    it('AccountProbeSettingsDialog 在内联 OAuth 凭据输入框按回车只保存凭据，绝不误提交外层设置表单', async () => {
        const user = userEvent.setup();
        const { default: AccountProbeSettingsDialog } = await import('../components/AccountProbeSettingsDialog');
        mockApi.saveGeminiOauthConfig = vi.fn().mockResolvedValue({
            success: true,
            data: { configured: true, source: '本地设置', clientIdHint: '999999…apps', hasClientSecret: false },
        });
        mockApi.saveAccountProbeSettings.mockResolvedValue({
            success: true,
            data: {
                autoSyncStatus: true,
                respectManualStatus: false,
                openOauthInAccountBrowser: true,
                batchDelayMs: 2000,
                autoRefreshHours: 0,
            },
        });
        const onClose = vi.fn();

        render(
            <AccountProbeSettingsDialog
                isOpen
                onSaved={vi.fn()}
                onNotify={vi.fn()}
                onClose={onClose}
            />,
        );

        const editBtn = await screen.findByRole('button', { name: '修改凭据' });
        await user.click(editBtn);

        const clientIdInput = await screen.findByPlaceholderText('或手动填写 Client ID');
        await user.type(clientIdInput, '999999999999-test.apps.googleusercontent.com{Enter}');

        await waitFor(() => {
            expect(mockApi.saveGeminiOauthConfig).toHaveBeenCalledWith({
                rawJson: null,
                clientId: '999999999999-test.apps.googleusercontent.com',
                clientSecret: '',
            });
        });
        expect(mockApi.saveAccountProbeSettings).not.toHaveBeenCalled();
        expect(onClose).not.toHaveBeenCalled();
    });
});
