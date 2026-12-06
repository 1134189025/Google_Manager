import { render, screen, fireEvent, waitFor, within } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import mockApi from './mocks/api';
import AccountTable from '../components/AccountTable';
import AccountListView from '../components/AccountListView';
import EditModal from '../components/EditModal';
import RecycleView from '../components/RecycleView';
import BrowserSettingsDialog from '../components/BrowserSettingsDialog';
import App from '../App';
import {
    formatBytes,
    describeClearCacheResult,
    describeResetProfilesResult,
} from '../utils/browserUtils';
import { open as dialogOpen, ask } from '@tauri-apps/plugin-dialog';

vi.mock('../services/api', () => ({ default: mockApi }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ save: vi.fn(), open: vi.fn(), ask: vi.fn(), message: vi.fn() }));
vi.mock('../components/HistoryDrawer', () => ({ default: () => null }));

const buildAccount = (id, overrides = {}) => ({
    id,
    email: `user${id}@gmail.com`,
    password: `pw${id}`,
    recovery: null,
    phone: null,
    secret: null,
    smsUrl: null,
    regYear: null,
    country: null,
    groupName: null,
    remark: null,
    status: 'inactive',
    createdAt: '2024-01-01 00:00:00',
    updatedAt: '2024-01-01 00:00:00',
    ...overrides,
});

const settingsData = (overrides = {}) => ({
    browserPath: null,
    detectedBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    effectiveBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
    profilesRoot: 'E:\\GoogleManagerProfiles',
    defaultProfilesRoot: 'C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles',
    effectiveProfilesRoot: 'E:\\GoogleManagerProfiles',
    configured: true,
    ...overrides,
});

const browserButtonOf = (email) => {
    const row = screen.getByText(email).closest('tr');
    return within(row).getByRole('button', { name: /打开浏览器/ });
};

const resetBrowserButtonOf = (email) => {
    const row = screen.getByText(email).closest('tr');
    return within(row).getByRole('button', { name: /重置浏览器/ });
};

beforeEach(() => {
    vi.clearAllMocks();
    mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: {} });
    mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData() });
    mockApi.openAccountBrowser.mockResolvedValue({ success: true, data: { action: 'launched', firstLaunch: false } });
    mockApi.saveBrowserSettings.mockResolvedValue({ success: true, data: settingsData() });
    mockApi.resetBrowserProfiles.mockResolvedValue({
        success: true,
        data: { reset: 1, closedRunning: 0, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 1048576, errors: [] },
    });
    mockApi.cleanOrphanBrowserProfiles.mockResolvedValue({
        success: true,
        data: { reset: 1, closedRunning: 0, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 524288, errors: [] },
    });
    mockApi.resetBrowserSettings.mockResolvedValue({
        success: true,
        data: settingsData({ browserPath: null, profilesRoot: null, configured: false }),
    });
});

afterEach(() => {
    vi.restoreAllMocks();
});

describe('AccountTable 浏览器按钮', () => {
    const renderTable = (props = {}) => render(
        <AccountTable
            paginatedData={[buildAccount(1), buildAccount(2), buildAccount(3)]}
            pagination={{ currentPage: 1, pageSize: 100 }}
            loading={false}
            sortConfig={{ key: null, direction: null }}
            onSortChange={vi.fn()}
            selectedIds={new Set()}
            onToggleSelectAll={vi.fn()}
            onToggleCheckbox={vi.fn()}
            onRowMouseDown={vi.fn()}
            onRowMouseEnter={vi.fn()}
            editingCell={null}
            onCellClick={vi.fn()}
            onCellDoubleClick={vi.fn()}
            twoFACodes={{}}
            smsCodes={{}}
            browserStatuses={{ 'user1@gmail.com': 'running', 'user2@gmail.com': 'created' }}
            openingBrowserIds={new Set([3])}
            onOpenBrowser={vi.fn()}
            {...props}
        />
    );

    it('按状态显示：运行中 / 已创建 / 未创建，打开中的按钮禁用', () => {
        renderTable();
        expect(browserButtonOf('user1@gmail.com')).toHaveAttribute('data-status', 'running');
        expect(browserButtonOf('user1@gmail.com')).toHaveAccessibleName('打开浏览器（运行中）');
        expect(browserButtonOf('user2@gmail.com')).toHaveAttribute('data-status', 'created');
        expect(browserButtonOf('user3@gmail.com')).toHaveAttribute('data-status', 'none');
        expect(browserButtonOf('user3@gmail.com')).toBeDisabled();
        expect(browserButtonOf('user1@gmail.com')).not.toBeDisabled();
    });

    it('点击把整个账号交给 onOpenBrowser', () => {
        const onOpenBrowser = vi.fn();
        renderTable({ onOpenBrowser });
        fireEvent.click(browserButtonOf('user2@gmail.com'));
        expect(onOpenBrowser).toHaveBeenCalledWith(expect.objectContaining({ id: 2, email: 'user2@gmail.com' }));
    });

    it('未提供 onOpenBrowser 时不渲染按钮', () => {
        renderTable({ onOpenBrowser: undefined });
        const row = screen.getByText('user1@gmail.com').closest('tr');
        expect(within(row).queryByRole('button', { name: /打开浏览器/ })).toBeNull();
    });

    it('行内重置按钮：未创建时禁用，已创建/运行中可点击，重置中同时禁用打开按钮', () => {
        const onResetBrowser = vi.fn();
        renderTable({ onResetBrowser, resettingBrowserIds: new Set([2]) });

        expect(resetBrowserButtonOf('user1@gmail.com')).not.toBeDisabled();
        expect(resetBrowserButtonOf('user2@gmail.com')).toBeDisabled();
        expect(browserButtonOf('user2@gmail.com')).toBeDisabled();
        expect(resetBrowserButtonOf('user3@gmail.com')).toBeDisabled();

        fireEvent.click(resetBrowserButtonOf('user1@gmail.com'));
        expect(onResetBrowser).toHaveBeenCalledWith(expect.objectContaining({ id: 1, email: 'user1@gmail.com' }));
    });
});

describe('AccountListView 打开浏览器与删除配置', () => {
    const baseProps = () => ({
        accounts: [buildAccount(1), buildAccount(2)],
        search: '',
        setSearch: vi.fn(),
        groupFilter: null,
        setGroupFilter: vi.fn(),
        allGroups: [],
        copyToClipboard: vi.fn().mockResolvedValue(undefined),
        twoFACodes: {},
        toggleStatus: vi.fn(),
        onEdit: vi.fn(),
        onDelete: vi.fn(),
        onBatchDelete: vi.fn(),
        onInlineEdit: vi.fn(),
        loading: false,
        onSearchChange: vi.fn(),
        onNotify: vi.fn(),
        openBrowserSettings: vi.fn().mockResolvedValue(true),
    });

    it('当前页状态来自批量查询并反映到按钮上', async () => {
        mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: { 'user1@gmail.com': 'running' } });
        render(<AccountListView {...baseProps()} />);

        await waitFor(() => expect(browserButtonOf('user1@gmail.com')).toHaveAttribute('data-status', 'running'));
        expect(mockApi.getBrowserStatuses).toHaveBeenCalledWith(['user1@gmail.com', 'user2@gmail.com']);
        expect(browserButtonOf('user2@gmail.com')).toHaveAttribute('data-status', 'none');
    });

    it('首次打开某账号：复制邮箱并提示', async () => {
        mockApi.openAccountBrowser.mockResolvedValue({ success: true, data: { action: 'launched', firstLaunch: true } });
        const props = baseProps();
        render(<AccountListView {...props} />);

        fireEvent.click(browserButtonOf('user1@gmail.com'));

        await waitFor(() => expect(mockApi.openAccountBrowser).toHaveBeenCalledWith(1));
        await waitFor(() => expect(props.onNotify).toHaveBeenCalledWith(expect.stringContaining('登录页')));
        expect(props.copyToClipboard).toHaveBeenCalledTimes(1);
        expect(props.copyToClipboard).toHaveBeenCalledWith('user1@gmail.com', '邮箱');
        // 浏览器窗口会抢走焦点，必须在启动之前写剪贴板
        expect(props.copyToClipboard.mock.invocationCallOrder[0])
            .toBeLessThan(mockApi.openAccountBrowser.mock.invocationCallOrder[0]);
        expect(props.openBrowserSettings).not.toHaveBeenCalled();
    });

    it('已有配置目录的账号打开时不复制邮箱', async () => {
        mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: { 'user2@gmail.com': 'created' } });
        const props = baseProps();
        render(<AccountListView {...props} />);
        await waitFor(() => expect(browserButtonOf('user2@gmail.com')).toHaveAttribute('data-status', 'created'));

        fireEvent.click(browserButtonOf('user2@gmail.com'));
        await waitFor(() => expect(mockApi.openAccountBrowser).toHaveBeenCalledWith(2));
        expect(props.copyToClipboard).not.toHaveBeenCalled();
    });

    it('状态过期（后端报告首次打开）时启动后补复制邮箱', async () => {
        mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: { 'user2@gmail.com': 'created' } });
        mockApi.openAccountBrowser.mockResolvedValue({ success: true, data: { action: 'launched', firstLaunch: true } });
        const props = baseProps();
        render(<AccountListView {...props} />);
        await waitFor(() => expect(browserButtonOf('user2@gmail.com')).toHaveAttribute('data-status', 'created'));

        fireEvent.click(browserButtonOf('user2@gmail.com'));
        await waitFor(() => expect(props.copyToClipboard).toHaveBeenCalledWith('user2@gmail.com', '邮箱'));
        expect(props.copyToClipboard).toHaveBeenCalledTimes(1);
    });

    it('未确认过配置目录：先弹设置，取消则不打开', async () => {
        mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData({ configured: false, profilesRoot: null }) });
        const props = { ...baseProps(), openBrowserSettings: vi.fn().mockResolvedValue(false) };
        render(<AccountListView {...props} />);

        fireEvent.click(browserButtonOf('user1@gmail.com'));

        await waitFor(() => expect(props.openBrowserSettings).toHaveBeenCalledWith({ firstRun: true }));
        await waitFor(() => expect(browserButtonOf('user1@gmail.com')).not.toBeDisabled());
        expect(mockApi.openAccountBrowser).not.toHaveBeenCalled();
    });

    it('未确认过配置目录：保存设置后继续打开', async () => {
        mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData({ configured: false, profilesRoot: null }) });
        const props = baseProps();
        render(<AccountListView {...props} />);

        fireEvent.click(browserButtonOf('user1@gmail.com'));

        await waitFor(() => expect(mockApi.openAccountBrowser).toHaveBeenCalledWith(1));
        expect(props.openBrowserSettings).toHaveBeenCalledWith({ firstRun: true });
    });

    it('复制邮箱失败不影响打开浏览器', async () => {
        const props = { ...baseProps(), copyToClipboard: vi.fn().mockRejectedValue(new Error('no clipboard')) };
        vi.spyOn(console, 'warn').mockImplementation(() => {});
        render(<AccountListView {...props} />);

        fireEvent.click(browserButtonOf('user1@gmail.com'));
        await waitFor(() => expect(mockApi.openAccountBrowser).toHaveBeenCalledWith(1));
    });

    it('打开失败时提示后端给出的原因', async () => {
        mockApi.openAccountBrowser.mockResolvedValue({ success: false, message: '未找到 Chrome 或 Edge' });
        const props = baseProps();
        render(<AccountListView {...props} />);

        fireEvent.click(browserButtonOf('user1@gmail.com'));
        await waitFor(() => expect(props.onNotify).toHaveBeenCalledWith('未找到 Chrome 或 Edge', 'error'));
    });

    it('单账号行内完全重置：取消不执行，确认后自动关闭并彻底重置且刷新状态', async () => {
        mockApi.getBrowserStatuses.mockResolvedValue({
            success: true,
            data: { 'user1@gmail.com': 'running', 'user2@gmail.com': 'created' },
        });
        mockApi.resetBrowserProfiles.mockResolvedValue({
            success: true,
            data: { reset: 1, closedRunning: 1, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 2097152, errors: [] },
        });
        const onBrowserStateChanged = vi.fn();
        const props = { ...baseProps(), onBrowserStateChanged };
        render(<AccountListView {...props} />);
        await waitFor(() => expect(resetBrowserButtonOf('user1@gmail.com')).not.toBeDisabled());

        vi.mocked(ask).mockResolvedValueOnce(false);
        fireEvent.click(resetBrowserButtonOf('user1@gmail.com'));
        await waitFor(() => expect(ask).toHaveBeenCalledTimes(1));
        expect(mockApi.resetBrowserProfiles).not.toHaveBeenCalled();

        vi.mocked(ask).mockResolvedValueOnce(true);
        fireEvent.click(resetBrowserButtonOf('user1@gmail.com'));
        await waitFor(() => expect(mockApi.resetBrowserProfiles).toHaveBeenCalledWith([1], true));
        await waitFor(() => expect(props.onNotify).toHaveBeenCalledWith(
            '已完全重置 1 个浏览器配置，释放 2.0 MB，已自动关闭 1 个运行中实例',
            'success',
        ));
        expect(onBrowserStateChanged).toHaveBeenCalled();
    });

    it('批量操作栏支持完全重置选中账号的浏览器', async () => {
        mockApi.getBrowserStatuses.mockResolvedValue({
            success: true,
            data: { 'user1@gmail.com': 'created', 'user2@gmail.com': 'running' },
        });
        mockApi.resetBrowserProfiles.mockResolvedValue({
            success: true,
            data: { reset: 2, closedRunning: 1, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 3145728, errors: [] },
        });
        vi.mocked(ask).mockResolvedValue(true);
        const onBrowserStateChanged = vi.fn();
        const props = { ...baseProps(), onBrowserStateChanged };
        render(<AccountListView {...props} />);
        await waitFor(() => expect(browserButtonOf('user1@gmail.com')).toHaveAttribute('data-status', 'created'));

        const checkboxes = screen.getAllByRole('checkbox');
        fireEvent.click(checkboxes[1]);
        fireEvent.click(checkboxes[2]);

        fireEvent.click(screen.getByRole('button', { name: '重置浏览器' }));
        await waitFor(() => expect(mockApi.resetBrowserProfiles).toHaveBeenCalledWith([1, 2], true));
        await waitFor(() => expect(props.onNotify).toHaveBeenCalledWith(
            '已完全重置 2 个浏览器配置，释放 3.0 MB，已自动关闭 1 个运行中实例',
            'success',
        ));
        expect(onBrowserStateChanged).toHaveBeenCalled();
    });

    describe('回收站彻底删除', () => {
        const deleted = { ...buildAccount(9, { email: 'gone@gmail.com' }), deletedAt: '2024-02-01 00:00:00' };

        beforeEach(() => {
            mockApi.getDeletedAccounts = vi.fn().mockResolvedValue({ success: true, data: [deleted] });
            mockApi.purgeAccount = vi.fn().mockResolvedValue({ success: true });
            mockApi.purgeAllDeleted = vi.fn().mockResolvedValue({ success: true, data: 1 });
        });

        const renderRecycleView = async (extraProps = {}) => {
            const onNotify = extraProps.onNotify || vi.fn();
            render(<RecycleView onRefreshAccounts={vi.fn()} onNotify={onNotify} {...extraProps} />);
            await screen.findByText('gone@gmail.com');
            return { onNotify };
        };

        it('有配置目录时追加询问，确认后在删除账号之后删除配置', async () => {
            mockApi.getBrowserStatuses.mockImplementation(async (emails) => ({
                success: true,
                data: Object.fromEntries(emails.map(email => [email, email === 'gone@gmail.com' ? 'created' : 'none'])),
            }));
            mockApi.deleteBrowserProfiles.mockResolvedValue({ success: true, data: { deleted: 1, skipped: 0 } });
            const confirmSpy = vi.mocked(ask).mockResolvedValue(true);
            const { onNotify } = await renderRecycleView();

            fireEvent.click(screen.getByRole('button', { name: '永久删除' }));

            await waitFor(() => expect(mockApi.deleteBrowserProfiles).toHaveBeenCalledWith(['gone@gmail.com']));
            expect(confirmSpy).toHaveBeenCalledTimes(2);
            expect(confirmSpy.mock.calls[1][0]).toContain('浏览器配置');
            expect(mockApi.purgeAccount).toHaveBeenCalledWith(9);
            expect(mockApi.purgeAccount.mock.invocationCallOrder[0])
                .toBeLessThan(mockApi.deleteBrowserProfiles.mock.invocationCallOrder[0]);
            expect(onNotify).toHaveBeenCalledWith('已删除 1 个浏览器配置');
        });

        it('选择保留配置时只删除账号', async () => {
            mockApi.getBrowserStatuses.mockResolvedValue({ success: true, data: { 'gone@gmail.com': 'created' } });
            vi.mocked(ask).mockResolvedValueOnce(true).mockResolvedValueOnce(false);
            await renderRecycleView();

            fireEvent.click(screen.getByRole('button', { name: '永久删除' }));

            await waitFor(() => expect(mockApi.purgeAccount).toHaveBeenCalledWith(9));
            expect(mockApi.deleteBrowserProfiles).not.toHaveBeenCalled();
        });

        it('没有配置目录时不追加询问', async () => {
            const confirmSpy = vi.mocked(ask).mockResolvedValue(true);
            await renderRecycleView();

            fireEvent.click(screen.getByRole('button', { name: '永久删除' }));

            await waitFor(() => expect(mockApi.purgeAccount).toHaveBeenCalledWith(9));
            expect(confirmSpy).toHaveBeenCalledTimes(1);
            expect(mockApi.deleteBrowserProfiles).not.toHaveBeenCalled();
        });

        it('清空回收站时一次询问，保留被跳过的配置并提示', async () => {
            mockApi.getBrowserStatuses.mockImplementation(async (emails) => ({
                success: true,
                data: Object.fromEntries(emails.map(email => [email, 'created'])),
            }));
            mockApi.deleteBrowserProfiles.mockResolvedValue({ success: true, data: { deleted: 0, skipped: 1 } });
            const confirmSpy = vi.mocked(ask).mockResolvedValue(true);
            const { onNotify } = await renderRecycleView();

            fireEvent.click(screen.getByRole('button', { name: '清空回收站' }));

            await waitFor(() => expect(mockApi.deleteBrowserProfiles).toHaveBeenCalledWith(['gone@gmail.com']));
            expect(confirmSpy).toHaveBeenCalledTimes(2);
            expect(mockApi.purgeAllDeleted).toHaveBeenCalled();
            expect(onNotify).toHaveBeenCalledWith(expect.stringContaining('1 个因正在运行或仍被其他账号使用而保留'));
        });
    });
});

describe('BrowserSettingsDialog', () => {
    it('首次使用：配置目录预填默认值，保存后回调 onClose(true)', async () => {
        mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData({ configured: false, profilesRoot: null }) });
        const onClose = vi.fn();
        const onNotify = vi.fn();
        render(<BrowserSettingsDialog isOpen firstRun onClose={onClose} onNotify={onNotify} />);

        expect(screen.getByText('首次使用：确认浏览器设置')).toBeInTheDocument();
        const rootInput = screen.getByLabelText('配置目录');
        await waitFor(() => expect(rootInput).toHaveValue('C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles'));
        expect(screen.getByText(/自动检测到：.*chrome\.exe/)).toBeInTheDocument();

        fireEvent.change(rootInput, { target: { value: '  E:\\GoogleManagerProfiles  ' } });
        fireEvent.click(screen.getByRole('button', { name: '保存并打开浏览器' }));

        await waitFor(() => expect(onClose).toHaveBeenCalledWith(true));
        expect(mockApi.saveBrowserSettings).toHaveBeenCalledWith({
            browserPath: null,
            profilesRoot: 'E:\\GoogleManagerProfiles',
        });
        expect(onNotify).toHaveBeenCalledWith('浏览器设置已保存');
    });

    it('保存失败时显示原因且不关闭', async () => {
        mockApi.saveBrowserSettings.mockResolvedValue({ success: false, message: '浏览器程序不存在或不是 .exe 文件：x' });
        const onClose = vi.fn();
        render(<BrowserSettingsDialog isOpen onClose={onClose} />);

        await waitFor(() => expect(screen.getByLabelText('配置目录')).toHaveValue('E:\\GoogleManagerProfiles'));
        fireEvent.change(screen.getByLabelText('浏览器程序'), { target: { value: 'x' } });
        fireEvent.click(screen.getByRole('button', { name: '保存' }));

        expect(await screen.findByText(/浏览器程序不存在/)).toBeInTheDocument();
        expect(onClose).not.toHaveBeenCalled();
    });

    it('取消时回调 onClose(false)', async () => {
        const onClose = vi.fn();
        render(<BrowserSettingsDialog isOpen onClose={onClose} />);
        fireEvent.click(screen.getByRole('button', { name: '取消' }));
        expect(onClose).toHaveBeenCalledWith(false);
    });

    it('计算占用与清理全部缓存', async () => {
        mockApi.getBrowserUsage.mockResolvedValue({ success: true, data: { profiles: 2, totalBytes: 1572864 } });
        mockApi.clearBrowserCache.mockResolvedValue({ success: true, data: { cleared: 2, skippedRunning: 1, freedBytes: 2048 } });
        vi.mocked(ask).mockResolvedValue(true);
        const onNotify = vi.fn();
        render(<BrowserSettingsDialog isOpen onClose={vi.fn()} onNotify={onNotify} />);

        await waitFor(() => expect(screen.getByRole('button', { name: '计算占用' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '计算占用' }));
        expect(await screen.findByText('2 个配置，共 1.5 MB')).toBeInTheDocument();

        await waitFor(() => expect(screen.getByRole('button', { name: '清理全部缓存' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '清理全部缓存' }));
        await waitFor(() => expect(mockApi.clearBrowserCache).toHaveBeenCalledWith(null));
        expect(onNotify).toHaveBeenCalledWith('已清理 2 个配置，释放 2.0 KB，跳过运行中 1 个');
    });

    it('展示孤立配置占用、清理孤立配置、完全重置全部与恢复默认设置', async () => {
        mockApi.getBrowserUsage.mockResolvedValue({
            success: true,
            data: { profiles: 3, totalBytes: 3145728, orphanProfiles: 1, orphanBytes: 524288 },
        });
        mockApi.cleanOrphanBrowserProfiles.mockResolvedValue({
            success: true,
            data: { reset: 1, closedRunning: 0, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 524288, errors: [] },
        });
        mockApi.resetBrowserProfiles.mockResolvedValue({
            success: true,
            data: { reset: 2, closedRunning: 1, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 2621440, errors: [] },
        });
        vi.mocked(ask).mockResolvedValue(true);
        const onNotify = vi.fn();
        const onBrowserStateChanged = vi.fn();

        render(
            <BrowserSettingsDialog
                isOpen
                onClose={vi.fn()}
                onNotify={onNotify}
                onBrowserStateChanged={onBrowserStateChanged}
            />,
        );

        await waitFor(() => expect(screen.getByRole('button', { name: '计算占用' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '计算占用' }));
        expect(await screen.findByText('3 个配置，共 3.0 MB（含 1 个孤立配置，512 KB）')).toBeInTheDocument();

        await waitFor(() => expect(screen.getByRole('button', { name: '清理孤立配置' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '清理孤立配置' }));
        await waitFor(() => expect(mockApi.cleanOrphanBrowserProfiles).toHaveBeenCalledWith(true));
        expect(onNotify).toHaveBeenCalledWith('已清理 1 个孤立配置，释放 512 KB', 'success');

        await waitFor(() => expect(screen.getByRole('button', { name: '完全重置全部浏览器' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '完全重置全部浏览器' }));
        await waitFor(() => expect(mockApi.resetBrowserProfiles).toHaveBeenCalledWith(null, true));
        expect(onNotify).toHaveBeenCalledWith(
            '已完全重置 2 个浏览器配置，释放 2.5 MB，已自动关闭 1 个运行中实例',
            'success',
        );

        await waitFor(() => expect(screen.getByRole('button', { name: '恢复默认设置' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '恢复默认设置' }));
        await waitFor(() => expect(mockApi.resetBrowserSettings).toHaveBeenCalled());
        await waitFor(() => expect(screen.getByLabelText('配置目录')).toHaveValue('C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles'));
        expect(onNotify).toHaveBeenCalledWith('已恢复默认浏览器设置');
        expect(onBrowserStateChanged).toHaveBeenCalled();
    });

    it('完全重置全部浏览器：无可重置配置时直接提示而不弹确认框', async () => {
        mockApi.getBrowserUsage.mockResolvedValue({
            success: true,
            data: { profiles: 0, totalBytes: 0, orphanProfiles: 0, orphanBytes: 0 },
        });
        const onNotify = vi.fn();
        render(<BrowserSettingsDialog isOpen onClose={vi.fn()} onNotify={onNotify} />);

        await waitFor(() => expect(screen.getByRole('button', { name: '完全重置全部浏览器' })).not.toBeDisabled());
        fireEvent.click(screen.getByRole('button', { name: '完全重置全部浏览器' }));
        await waitFor(() => expect(onNotify).toHaveBeenCalledWith('当前配置目录下没有可重置的浏览器配置'));
        expect(ask).not.toHaveBeenCalled();
        expect(mockApi.resetBrowserProfiles).not.toHaveBeenCalled();
    });

    it('关闭状态不渲染', () => {
        render(<BrowserSettingsDialog isOpen={false} onClose={vi.fn()} />);
        expect(screen.queryByText('账号浏览器设置')).toBeNull();
    });

    it('macOS：浏览器选择框只选 .app 应用，提示钥匙串', async () => {
        const bundle = '/Applications/Google Chrome.app';
        mockApi.getBrowserSettings.mockResolvedValue({
            success: true,
            data: settingsData({
                platform: 'macos',
                detectedBrowserPath: bundle,
                effectiveBrowserPath: bundle,
                profilesRoot: '/Users/me/Library/Application Support/googlemanager/profiles',
            }),
        });
        vi.mocked(dialogOpen).mockResolvedValue('/Applications/Microsoft Edge.app');
        render(<BrowserSettingsDialog isOpen onClose={vi.fn()} />);

        expect(await screen.findByText(`自动检测到：${bundle}`)).toBeInTheDocument();
        expect(screen.getByText(/macOS 钥匙串/)).toBeInTheDocument();

        fireEvent.click(screen.getByTitle('选择浏览器程序'));
        await waitFor(() => expect(screen.getByLabelText('浏览器程序')).toHaveValue('/Applications/Microsoft Edge.app'));
        expect(dialogOpen).toHaveBeenCalledWith(expect.objectContaining({
            defaultPath: '/Applications',
            filters: [{ name: '应用程序', extensions: ['app'] }],
        }));
    });

    it('Windows：浏览器选择框只选 .exe', async () => {
        mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData({ platform: 'windows' }) });
        vi.mocked(dialogOpen).mockResolvedValue(null);
        render(<BrowserSettingsDialog isOpen onClose={vi.fn()} />);

        await screen.findByText(/自动检测到/);
        expect(screen.getByText(/Windows DPAPI/)).toBeInTheDocument();
        fireEvent.click(screen.getByTitle('选择浏览器程序'));
        await waitFor(() => expect(dialogOpen).toHaveBeenCalledWith(expect.objectContaining({
            filters: [{ name: '浏览器程序', extensions: ['exe'] }],
        })));
    });
});

describe('App 串联：首次打开浏览器先确认设置', () => {
    it('侧栏设置按钮打开设置弹窗；首次打开时取消不启动、保存后启动', async () => {
        mockApi.getAccounts.mockResolvedValue([buildAccount(1)]);
        mockApi.getBrowserSettings.mockResolvedValue({ success: true, data: settingsData({ configured: false, profilesRoot: null }) });
        render(<App />);

        fireEvent.click(screen.getByTitle('账号浏览器设置'));
        expect(await screen.findByText('账号浏览器设置')).toBeInTheDocument();
        fireEvent.click(screen.getByRole('button', { name: '取消' }));
        await waitFor(() => expect(screen.queryByText('账号浏览器设置')).toBeNull());

        // App 默认进入首页，切到账号列表后校验行内浏览器打开流程
        fireEvent.click(screen.getByRole('button', { name: /账号列表/ }));
        await screen.findByText('user1@gmail.com');
        fireEvent.click(browserButtonOf('user1@gmail.com'));
        expect(await screen.findByText('首次使用：确认浏览器设置')).toBeInTheDocument();
        fireEvent.click(screen.getByRole('button', { name: '取消' }));
        await waitFor(() => expect(browserButtonOf('user1@gmail.com')).not.toBeDisabled());
        expect(mockApi.openAccountBrowser).not.toHaveBeenCalled();

        fireEvent.click(browserButtonOf('user1@gmail.com'));
        await screen.findByText('首次使用：确认浏览器设置');
        await waitFor(() => expect(screen.getByLabelText('配置目录')).not.toHaveValue(''));
        fireEvent.click(screen.getByRole('button', { name: '保存并打开浏览器' }));
        await waitFor(() => expect(mockApi.openAccountBrowser).toHaveBeenCalledWith(1));
    });
});

describe('EditModal 账号独立浏览器面板', () => {
    it('支持打开配置目录、清理缓存与完全重置浏览器并同步状态', async () => {
        mockApi.getBrowserStatuses
            .mockResolvedValueOnce({ success: true, data: { 'user1@gmail.com': 'created' } })
            .mockResolvedValueOnce({ success: true, data: { 'user1@gmail.com': 'created' } })
            .mockResolvedValueOnce({ success: true, data: { 'user1@gmail.com': 'none' } });
        mockApi.clearBrowserCache.mockResolvedValue({
            success: true,
            data: { cleared: 1, skippedRunning: 0, freedBytes: 4096 },
        });
        mockApi.resetBrowserProfiles.mockResolvedValue({
            success: true,
            data: { reset: 1, closedRunning: 0, skippedRunning: 0, notFound: 0, failed: 0, freedBytes: 1048576, errors: [] },
        });
        vi.mocked(ask).mockResolvedValue(true);
        const onNotify = vi.fn();
        const onBrowserStateChanged = vi.fn();

        render(
            <EditModal
                account={buildAccount(1)}
                onClose={vi.fn()}
                onSubmit={vi.fn()}
                onNotify={onNotify}
                onBrowserStateChanged={onBrowserStateChanged}
            />,
        );

        expect(await screen.findByText('已创建')).toBeInTheDocument();

        fireEvent.click(screen.getByRole('button', { name: '打开配置目录' }));
        await waitFor(() => expect(mockApi.openBrowserProfileDir).toHaveBeenCalledWith(1));

        fireEvent.click(screen.getByRole('button', { name: '清理缓存' }));
        await waitFor(() => expect(mockApi.clearBrowserCache).toHaveBeenCalledWith([1]));
        expect(onNotify).toHaveBeenCalledWith('已清理 1 个配置，释放 4.0 KB');

        fireEvent.click(screen.getByRole('button', { name: '完全重置浏览器' }));
        await waitFor(() => expect(mockApi.resetBrowserProfiles).toHaveBeenCalledWith([1], true));
        expect(await screen.findByText('未创建')).toBeInTheDocument();
        expect(onBrowserStateChanged).toHaveBeenCalled();
    });
});

describe('browserUtils', () => {
    it('formatBytes', () => {
        expect(formatBytes(0)).toBe('0 B');
        expect(formatBytes(undefined)).toBe('0 B');
        expect(formatBytes(512)).toBe('512 B');
        expect(formatBytes(1536)).toBe('1.5 KB');
        expect(formatBytes(75 * 1024 * 1024)).toBe('75.0 MB');
        expect(formatBytes(150 * 1024 * 1024)).toBe('150 MB');
        expect(formatBytes(3 * 1024 ** 3)).toBe('3.0 GB');
    });

    it('describeClearCacheResult', () => {
        expect(describeClearCacheResult({ cleared: 0, skippedRunning: 0, freedBytes: 0 })).toBe('没有可清理的浏览器配置');
        expect(describeClearCacheResult({ cleared: 3, skippedRunning: 0, freedBytes: 1024 * 1024 })).toBe('已清理 3 个配置，释放 1.0 MB');
        expect(describeClearCacheResult({ cleared: 0, skippedRunning: 2, freedBytes: 0 })).toBe('跳过运行中 2 个');
    });

    it('describeResetProfilesResult', () => {
        expect(describeResetProfilesResult({ reset: 0, closedRunning: 0, skippedRunning: 0, failed: 0, freedBytes: 0 }))
            .toBe('没有可重置的浏览器配置');
        expect(describeResetProfilesResult({ reset: 0, closedRunning: 0, skippedRunning: 0, failed: 0, freedBytes: 0 }, { mode: 'orphan' }))
            .toBe('没有可清理的孤立浏览器配置');
        expect(describeResetProfilesResult({ reset: 2, closedRunning: 1, skippedRunning: 0, failed: 0, freedBytes: 2 * 1024 * 1024 }))
            .toBe('已完全重置 2 个浏览器配置，释放 2.0 MB，已自动关闭 1 个运行中实例');
        expect(describeResetProfilesResult({ reset: 0, closedRunning: 0, skippedRunning: 1, failed: 1, freedBytes: 0, errors: ['目录被占用'] }))
            .toBe('跳过运行中 1 个，失败 1 个，原因：目录被占用');
    });
});
