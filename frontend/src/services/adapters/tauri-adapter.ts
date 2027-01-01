// frontend/src/services/adapters/tauri-adapter.ts
import { invoke } from '@tauri-apps/api/core';
import type {
  ApiAdapter,
  HomeAccountSummary,
  Account,
  AccountInput,
  AccountSource,
  BatchImportResult,
  TotpResult,
  SmsCodeResult,
  ExportConfig,
  BackupInfo,
  BrowserStatus,
  BrowserStatusMap,
  OpenBrowserResult,
  BrowserSettings,
  BrowserSettingsInput,
  BrowserSkipInfo,
  ClearBrowserCacheResult,
  DeleteBrowserProfilesResult,
  ResetBrowserProfilesResult,
  BrowserUsage,
  ExportFileResult,
  WorkspaceOverview,
  ExchangeRateInfo,
  RenewalsSummary,
  Reminder,
  ReminderInput,
  PaymentCard,
  PaymentCardInput,
  DomainItem,
  DomainInput,
  CloudflareConnectionView,
  CloudflareConnectionInput,
  CloudflareZone,
  CloudflareDnsRecord,
  DnsRecordInput,
  AiSubscription,
  AiSubscriptionInput,
  AiOAuthProviderId,
  OAuthStartInfo,
  OAuthStatusInfo,
  AntigravityQuotaResult,
  GeminiOAuthConfigView,
  GeminiOAuthConfigInput,
  ServerItem,
  ServerInput,
  AppMonitorSettings,
  WindowCloseBehavior,
  WindowCloseSettings,
  AccountCategory,
  AccountCategoryInput,
  SshSessionInfo,
  SftpDirListing,
  AgentSettingsView,
  AgentSettingsInput,
  AgentModelListResult,
  AgentContextStatus,
  AgentCompactionResult,
  AgentMemorySnapshot,
  AgentConnectionTestResult,
  AgentMessageItem,
  AccountProbe,
  AccountProbeSettings,
  AccountProbeSettingsInput,
  AccountProbeOptions,
  AccountProbeRunResult,
  ApplyDetectedStatusResult,
  AccountOAuthProviderId,
  ColabOAuthConfigView,
  ColabOAuthConfigInput,
  AutomationSettings,
  AutomationSettingsInput,
  StartAutomationJobRequest,
  AutomationJobSnapshot,
  ProtocolSettings,
  ProtocolSettingsInput,
  ProtocolProxyTestResult,
  AccountCookieSummary,
  ImportAccountCookiesInput,
  SyncFirefoxCookiesResult,
  ProtocolSessionVerifyResult,
  AntigravityAppealRunResult,
} from '../types';
import { snakeToCamel, camelToSnake } from '../utils';

/**
 * 将嵌套载荷（对象/数组值）转换为 snake_case，但保持顶层参数名为 camelCase。
 *
 * Tauri 2 的 #[tauri::command] 默认按 camelCase 匹配 Rust 参数名
 * （例如 `account_ids` 必须传 `accountIds`），
 * 而命令内部的 SERDE 结构体字段（AccountInput / ExportConfig 等）
 * 仍按 Rust 侧的 snake_case 反序列化。
 */
function prepareInvokeArgs(args?: Record<string, unknown>): Record<string, unknown> | undefined {
  if (!args) {
    return undefined;
  }

  const prepared: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(args)) {
    if (value === null || typeof value !== 'object') {
      prepared[key] = value;
    } else {
      prepared[key] = camelToSnake(value as Record<string, unknown>);
    }
  }
  return prepared;
}

const accountCommands = new Set([
  'get_account_by_id', 'get_account_history', 'create_account', 'update_account',
  'delete_account', 'delete_all_accounts', 'toggle_status', 'batch_import',
  'restore_account', 'purge_account', 'purge_all_deleted',
  'export_accounts_text', 'export_accounts_to_file', 'start_automation_job',
  'create_account_category', 'update_account_category', 'delete_account_category',
  'apply_detected_account_status', 'set_account_manual_status_lock',
  'fetch_sms_code', 'open_account_browser', 'open_account_browser_url',
  'open_browser_profile_dir', 'clear_browser_cache', 'reset_browser_profiles', 'delete_browser_profiles',
  'probe_account', 'probe_account_flow', 'submit_antigravity_appeal',
  'import_account_cookies', 'sync_firefox_profile_cookies', 'verify_account_cookie_session', 'clear_account_cookies',
  'apply_agent_proposal', 'reject_agent_proposal',
]);

export class TauriAdapter implements ApiAdapter {
  private generation: number | null = null;
  private backupGeneration: number | null = null;
  // 续费页可以在账号列表首次加载前使用，不能借此授权账号命令。
  private renewalGeneration: number | null = null;
  private restoreEpoch = 0;
  private restoring = false;
  // 不依赖账号快照。标签从准备监听起登记，IPC 另行登记，覆盖卸载与命令尚未进入 Rust 的窗口。
  private readonly terminalActivity = new Set<symbol>();

  beginTerminalActivity(): () => void {
    if (this.restoring) throw new Error('正在恢复备份，请刷新服务器后重试');
    const token = Symbol();
    this.terminalActivity.add(token);
    return () => { this.terminalActivity.delete(token); };
  }

  private async terminalCommand<T>(command: string, args: Record<string, unknown>): Promise<T> {
    const release = this.beginTerminalActivity();
    try {
      return await this.invokeCommand<T>(command, args);
    } finally {
      release();
    }
  }

  private currentGeneration(): number {
    if (this.restoring || this.generation === null) {
      throw new Error('请等待账号数据刷新完毕后再操作');
    }
    return this.generation;
  }

  // 实例私有 Symbol 随行对象展开保留，但不会经过 camelToSnake、JSON 或导出字段。
  private readonly sourceKey = Symbol('accountGeneration');

  private bindSource<T extends object>(value: T, generation: number): T {
    return Object.assign(value, { [this.sourceKey]: generation });
  }

  private readonly accountLists = new WeakSet<readonly Account[]>();

  isAccountSourceCurrent(source: AccountSource): boolean {
    return !this.restoring && this.generation !== null && source != null &&
      typeof source === 'object' && Reflect.get(source, this.sourceKey) === this.generation;
  }

  private sourceGeneration(source: AccountSource, id?: number): number {
    if (!this.isAccountSourceCurrent(source) || (id === undefined
        ? !Array.isArray(source) || !this.accountLists.has(source)
        : !('id' in source) || source.id !== id)) {
      throw new Error('账号来源缺失或已失效，请刷新列表后重试');
    }
    return Reflect.get(source, this.sourceKey);
  }

  private async invokeCommand<T>(command: string, args?: Record<string, unknown>): Promise<T> {
    const guarded = accountCommands.has(command);
    const epoch = this.restoreEpoch;
    const payload = guarded ? { generation: this.currentGeneration(), ...args } : args;
    const result = await invoke<T>(command, prepareInvokeArgs(payload));
    if ((guarded || command === 'get_automation_job_state') && epoch !== this.restoreEpoch) {
      throw new Error('账号数据已恢复，旧操作结果已丢弃');
    }
    return result;
  }

  // 只从实际读取的快照取得代际，绝不在写入失败时补取新代际重发旧目标。
  private async snapshot<T>(command: string, args?: Record<string, unknown>): Promise<{ generation: number; data: T }> {
    if (this.restoring) throw new Error('正在恢复备份，请稍后刷新');
    const epoch = this.restoreEpoch;
    const { generation, data } = await invoke<{ generation: number; data: T }>(command, prepareInvokeArgs(args));
    if (epoch !== this.restoreEpoch || this.restoring || !Number.isSafeInteger(generation) || generation < 1 ||
        (this.generation !== null && generation !== this.generation)) {
      throw new Error('账号快照已失效，请重新加载页面');
    }
    if (command === 'get_home_account_summary' ? !data : !Array.isArray(data)) {
      throw new Error('账号快照格式错误');
    }
    if (command === 'list_backups') this.backupGeneration = generation;
    else this.generation = generation;
    return { generation, data };
  }

  private async accountRows(command: string, args?: Record<string, unknown>): Promise<Account[]> {
    const { generation, data } = await this.snapshot<any[]>(command, args);
    const rows = data.map(item => this.bindSource(snakeToCamel<Account>(item), generation));
    this.accountLists.add(rows);
    return this.bindSource(rows, generation);
  }

  async getAccountById(id: number): Promise<Account | null> {
    const generation = this.currentGeneration();
    const raw = await this.invokeCommand<any>('get_account_by_id', { id });
    return raw ? this.bindSource(snakeToCamel<Account>(raw), generation) : null;
  }

  async getHomeAccountSummary(): Promise<HomeAccountSummary> {
    const { data } = await this.snapshot<any>('get_home_account_summary');
    return snakeToCamel<HomeAccountSummary>(data);
  }

  async getAccounts(search?: string): Promise<Account[]> {
    return this.accountRows('get_accounts', { search: search || null });
  }

  async createAccount(account: AccountInput): Promise<Account> {
    const generation = this.currentGeneration();
    const result = await this.invokeCommand<any>('create_account', { account });
    return this.bindSource(snakeToCamel<Account>(result), generation);
  }

  async updateAccount(id: number, account: Partial<AccountInput>, source: Account): Promise<Account> {
    const generation = this.sourceGeneration(source, id);
    const result = await this.invokeCommand<any>('update_account', { id, account, generation });
    return this.bindSource(snakeToCamel<Account>(result), generation);
  }

  async deleteAccount(id: number, source: Account): Promise<void> {
    await this.invokeCommand('delete_account', { id, generation: this.sourceGeneration(source, id) });
  }

  async toggleStatus(id: number, status: Account['status'] | undefined, source: Account): Promise<Account> {
    const generation = this.sourceGeneration(source, id);
    const payload = status ? { id, status, generation } : { id, generation };
    const result = await this.invokeCommand<any>('toggle_status', payload);
    return this.bindSource(snakeToCamel<Account>(result), generation);
  }

  async batchImport(accounts: AccountInput[]): Promise<BatchImportResult> {
    const result = await this.invokeCommand<any>('batch_import', { accounts });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);

    const successCount = Number(data.successCount ?? 0);
    const failCount = Number(data.failCount ?? data.failedCount ?? 0);

    return {
      successCount: Number.isFinite(successCount) ? successCount : 0,
      failCount: Number.isFinite(failCount) ? failCount : 0,
    };
  }

  /**
   * 查询手机短信验证码
   *
   * 后端只看账号自己的 sms_url，请求期间的网络等待不会持有数据库锁。
   * 这里把 snake_case 结果转成前端契约，非法 status 回退为 error。
   */
  async fetchSmsCode(accountId: number): Promise<SmsCodeResult> {
    const result = await this.invokeCommand<any>('fetch_sms_code', { accountId });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    const allowed = ['success', 'empty', 'invalid_link', 'unparsable', 'no_config', 'error'];
    const rawStatus = String(data.status ?? 'error');
    const status = (allowed.includes(rawStatus) ? rawStatus : 'error') as SmsCodeResult['status'];
    const retryAfter = Number(data.retryAfterSeconds);
    const code = data.code === null || data.code === undefined ? null : String(data.code);

    return {
      status: status === 'success' && !code ? 'unparsable' : status,
      code,
      message: data.message === null || data.message === undefined ? null : String(data.message),
      error: data.error === null || data.error === undefined ? null : String(data.error),
      retryAfterSeconds: Number.isFinite(retryAfter) && retryAfter > 0 ? retryAfter : null,
      fetchedAt: data.fetchedAt ? String(data.fetchedAt) : new Date().toISOString(),
    };
  }
  async generateTotp(secret: string): Promise<TotpResult> {
    const result = await this.invokeCommand<any>('generate_totp', { secret });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    return {
      code: String(data.code ?? ''),
      remaining: Number(data.remaining ?? 0),
    };
  }

  async getAccountHistory(accountId: number): Promise<any[]> {
    const generation = this.currentGeneration();
    const history = await this.invokeCommand<any[]>('get_account_history', { accountId });
    const historyList = Array.isArray(history) ? history : [];
    return this.bindSource(historyList.map(item => snakeToCamel(item)), generation);
  }

  async exportAccountsText(
    accountIds: number[] | null,
    search: string | null,
    config: ExportConfig,
  ): Promise<string> {
    return await this.invokeCommand<string>('export_accounts_text', {
      accountIds: accountIds || null,
      search: search || null,
      config,
    });
  }

  async exportAccountsToFile(
    accountIds: number[] | null,
    search: string | null,
    config: ExportConfig,
    path: string,
  ): Promise<ExportFileResult> {
    const result = await this.invokeCommand<any>('export_accounts_to_file', {
      accountIds: accountIds || null,
      search: search || null,
      config,
      path,
    });
    return {
      path: String(result?.path ?? path),
      count: Number(result?.count ?? 0),
    };
  }

  async deleteAllAccounts(source: readonly Account[]): Promise<number> {
    return this.invokeCommand<number>('delete_all_accounts', { generation: this.sourceGeneration(source) });
  }

  async getDeletedAccounts(): Promise<Account[]> {
    return this.accountRows('get_deleted_accounts');
  }

  async restoreAccount(id: number, source: Account): Promise<Account> {
    const generation = this.sourceGeneration(source, id);
    const result = await this.invokeCommand<any>('restore_account', { id, generation });
    return this.bindSource(snakeToCamel<Account>(result), generation);
  }

  async purgeAccount(id: number, source: Account): Promise<void> {
    await this.invokeCommand('purge_account', { id, generation: this.sourceGeneration(source, id) });
  }

  async purgeAllDeleted(source: readonly Account[]): Promise<number> {
    return this.invokeCommand<number>('purge_all_deleted', { generation: this.sourceGeneration(source) });
  }

  async createBackup(reason?: string): Promise<string> {
    return await this.invokeCommand<string>('create_backup', {
      reason: reason || null,
    });
  }

  async listBackups(): Promise<BackupInfo[]> {
    const { data: list } = await this.snapshot<any[]>('list_backups');
    return list.map(item => snakeToCamel<BackupInfo>(item));
  }

  async restoreBackup(backupName: string): Promise<void> {
    if (this.restoring) throw new Error('正在恢复备份，请勿重复操作');
    if (this.terminalActivity.size) {
      throw new Error('请先到 SSH 终端关闭连接，等待连接和清理完成后再恢复备份');
    }
    const generation = this.backupGeneration ?? this.currentGeneration();
    this.restoring = true;
    try {
      await this.invokeCommand('restore_backup', { backupName, generation });
      this.restoreEpoch += 1;
      this.generation = null;
      this.backupGeneration = null;
      this.renewalGeneration = null;
    } finally {
      this.restoring = false;
    }
  }

  // ─── 账号独立浏览器 ───────────────────────────────────────────────

  async openAccountBrowser(accountId: number): Promise<OpenBrowserResult> {
    const result = await this.invokeCommand<any>('open_account_browser', { accountId });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    const allowed = ['launched', 'focused', 'new_window'];
    const action = String(data.action ?? 'launched');
    return {
      action: (allowed.includes(action) ? action : 'launched') as OpenBrowserResult['action'],
      firstLaunch: data.firstLaunch === true,
    };
  }

  async openAccountBrowserUrl(accountId: number, url: string): Promise<OpenBrowserResult> {
    const result = await this.invokeCommand<any>('open_account_browser_url', { accountId, url });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    const allowed = ['launched', 'focused', 'new_window'];
    const action = String(data.action ?? 'launched');
    return {
      action: (allowed.includes(action) ? action : 'launched') as OpenBrowserResult['action'],
      firstLaunch: data.firstLaunch === true,
    };
  }

  /**
   * 状态表以原始邮箱为键：邮箱里可能有下划线，
   * 因此这里不能用 snakeToCamel，只校验值。
   */
  async getBrowserStatuses(emails: string[]): Promise<BrowserStatusMap> {
    if (emails.length === 0) return {};
    const result = await this.invokeCommand<Record<string, unknown>>('get_browser_statuses', { emails });
    const allowed: BrowserStatus[] = ['none', 'created', 'background', 'running', 'unknown'];
    const statuses: BrowserStatusMap = {};
    for (const [email, value] of Object.entries(result || {})) {
      statuses[email] = allowed.find(status => status === value) ?? 'unknown';
    }
    return statuses;
  }

  private normalizeSkipInfo(data: Record<string, unknown>): BrowserSkipInfo {
    const count = (value: unknown) => (value === undefined ? undefined : Number(value));
    const list = (value: unknown) => (Array.isArray(value) ? value.map(String) : undefined);
    return {
      skippedBusy: count(data.skippedBusy),
      skipReasons: list(data.skipReasons),
      skippedUnmarked: count(data.skippedUnmarked),
      skippedForeign: count(data.skippedForeign),
      skippedUnverified: count(data.skippedUnverified),
      unownedDirs: list(data.unownedDirs),
    };
  }

  async clearBrowserCache(accountIds: number[] | null): Promise<ClearBrowserCacheResult> {
    const result = await this.invokeCommand<any>('clear_browser_cache', {
      accountIds: accountIds || null,
    });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    return {
      cleared: Number(data.cleared ?? 0),
      skippedRunning: Number(data.skippedRunning ?? 0),
      freedBytes: Number(data.freedBytes ?? 0),
      ...this.normalizeSkipInfo(data),
    };
  }

  async deleteBrowserProfiles(emails: string[], source: readonly Account[]): Promise<DeleteBrowserProfilesResult> {
    const generation = this.sourceGeneration(source);
    if (emails.length === 0) return { deleted: 0, skipped: 0 };
    const result = await this.invokeCommand<any>('delete_browser_profiles', { emails, generation });
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    return {
      deleted: Number(data.deleted ?? 0),
      skipped: Number(data.skipped ?? 0),
      ...this.normalizeSkipInfo(data),
    };
  }

  async getBrowserSettings(): Promise<BrowserSettings> {
    const result = await this.invokeCommand<any>('get_browser_settings');
    return snakeToCamel<BrowserSettings>(result || {});
  }

  async saveBrowserSettings(settings: BrowserSettingsInput): Promise<BrowserSettings> {
    const result = await this.invokeCommand<any>('save_browser_settings', {
      settings: {
        browserPath: settings.browserPath || null,
        profilesRoot: settings.profilesRoot || null,
      },
    });
    return snakeToCamel<BrowserSettings>(result || {});
  }

  async getBrowserUsage(): Promise<BrowserUsage> {
    const result = await this.invokeCommand<any>('get_browser_usage');
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    return {
      profiles: Number(data.profiles ?? 0),
      totalBytes: Number(data.totalBytes ?? 0),
      orphanProfiles: Number(data.orphanProfiles ?? 0),
      orphanBytes: Number(data.orphanBytes ?? 0),
    };
  }

  async openBrowserProfileDir(accountId: number): Promise<void> {
    await this.invokeCommand('open_browser_profile_dir', { accountId });
  }

  private normalizeResetProfilesResult(result: unknown): ResetBrowserProfilesResult {
    const data = snakeToCamel<Record<string, unknown>>((result || {}) as Record<string, unknown>);
    return {
      reset: Number(data.reset ?? 0),
      closedRunning: Number(data.closedRunning ?? 0),
      skippedRunning: Number(data.skippedRunning ?? 0),
      notFound: Number(data.notFound ?? 0),
      failed: Number(data.failed ?? 0),
      freedBytes: Number(data.freedBytes ?? 0),
      errors: Array.isArray(data.errors) ? data.errors.map(String) : [],
      ...this.normalizeSkipInfo(data),
    };
  }

  async resetBrowserProfiles(
    accountIds: number[] | null,
    closeRunning = true,
  ): Promise<ResetBrowserProfilesResult> {
    const result = await this.invokeCommand<any>('reset_browser_profiles', {
      accountIds: accountIds ?? null,
      closeRunning: Boolean(closeRunning),
    });
    return this.normalizeResetProfilesResult(result);
  }

  async cleanOrphanBrowserProfiles(closeRunning = true): Promise<ResetBrowserProfilesResult> {
    const result = await this.invokeCommand<any>('clean_orphan_browser_profiles', {
      closeRunning: Boolean(closeRunning),
    });
    return this.normalizeResetProfilesResult(result);
  }

  async resetBrowserSettings(): Promise<BrowserSettings> {
    const result = await this.invokeCommand<any>('reset_browser_settings');
    return snakeToCamel<BrowserSettings>(result || {});
  }

  // ─── 工作区概览 / 续费 / 备忘提醒 ──────────────────────────────

  async getWorkspaceOverview(): Promise<WorkspaceOverview> {
    const result = await this.invokeCommand<any>('get_workspace_overview');
    return snakeToCamel<WorkspaceOverview>(result || {});
  }

  async getUsdCnyRate(forceRefresh = false): Promise<ExchangeRateInfo> {
    const result = await this.invokeCommand<any>('get_usd_cny_rate', {
      forceRefresh: Boolean(forceRefresh),
    });
    return snakeToCamel<ExchangeRateInfo>(result || {});
  }

  async getRenewalsSummary(withinDays?: number): Promise<RenewalsSummary> {
    if (this.restoring) throw new Error('正在恢复备份，请稍后刷新');
    const epoch = this.restoreEpoch;
    const result = await this.invokeCommand<Record<string, any>>('get_renewals_summary', {
      withinDays: withinDays ?? null,
    });
    if (epoch !== this.restoreEpoch || this.restoring || !Number.isSafeInteger(result?.generation) ||
        result.generation < 1 || !Array.isArray(result.timeline) || !result.spend) {
      throw new Error('续费快照无效或已过期，请刷新后重试');
    }
    this.renewalGeneration = result.generation;
    return snakeToCamel<RenewalsSummary>(result);
  }

  async advanceRenewal(kind: string, id: number, generation: number): Promise<string> {
    if (this.restoring || !Number.isSafeInteger(generation) || generation !== this.renewalGeneration) {
      throw new Error('续费数据来源缺失或已失效，请刷新后重试');
    }
    const epoch = this.restoreEpoch;
    const next = await this.invokeCommand<string>('advance_renewal', { kind, id, generation });
    if (epoch !== this.restoreEpoch || this.restoring) {
      throw new Error('正在恢复或已恢复备份，请刷新续费数据');
    }
    return next;
  }

  async getReminders(): Promise<Reminder[]> {
    const list = await this.invokeCommand<any[]>('get_reminders');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<Reminder>(item));
  }

  async createReminder(reminder: ReminderInput): Promise<Reminder> {
    const result = await this.invokeCommand<any>('create_reminder', { reminder });
    return snakeToCamel<Reminder>(result);
  }

  async updateReminder(id: number, reminder: ReminderInput): Promise<Reminder> {
    const result = await this.invokeCommand<any>('update_reminder', { id, reminder });
    return snakeToCamel<Reminder>(result);
  }

  async deleteReminder(id: number): Promise<void> {
    await this.invokeCommand('delete_reminder', { id });
  }

  async completeReminder(id: number): Promise<Reminder> {
    const result = await this.invokeCommand<any>('complete_reminder', { id });
    return snakeToCamel<Reminder>(result);
  }

  async writeTextFile(path: string, content: string): Promise<string> {
    return await this.invokeCommand<string>('write_text_file', { path, content });
  }

  async readTextFile(path: string): Promise<string> {
    return await this.invokeCommand<string>('read_text_file', { path });
  }

  async openExternalUrl(url: string): Promise<void> {
    await this.invokeCommand('open_external_url', { url });
  }

  // ─── U 卡与支付卡 ─────────────────────────────────────────────

  async getPaymentCards(): Promise<PaymentCard[]> {
    const list = await this.invokeCommand<any[]>('get_payment_cards');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<PaymentCard>(item));
  }

  async createPaymentCard(card: PaymentCardInput): Promise<PaymentCard> {
    const result = await this.invokeCommand<any>('create_payment_card', { card });
    return snakeToCamel<PaymentCard>(result);
  }

  async updatePaymentCard(id: number, card: PaymentCardInput): Promise<PaymentCard> {
    const result = await this.invokeCommand<any>('update_payment_card', { id, card });
    return snakeToCamel<PaymentCard>(result);
  }

  async deletePaymentCard(id: number): Promise<void> {
    await this.invokeCommand('delete_payment_card', { id });
  }

  // ─── 域名管理与 Cloudflare DNS ─────────────────────────────────

  async getDomains(): Promise<DomainItem[]> {
    const list = await this.invokeCommand<any[]>('get_domains');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<DomainItem>(item));
  }

  async createDomain(domain: DomainInput): Promise<DomainItem> {
    const result = await this.invokeCommand<any>('create_domain', { domain });
    return snakeToCamel<DomainItem>(result);
  }

  async updateDomain(id: number, domain: DomainInput): Promise<DomainItem> {
    const result = await this.invokeCommand<any>('update_domain', { id, domain });
    return snakeToCamel<DomainItem>(result);
  }

  async deleteDomain(id: number): Promise<void> {
    await this.invokeCommand('delete_domain', { id });
  }

  async probeDomain(id: number): Promise<DomainItem> {
    const result = await this.invokeCommand<any>('probe_domain', { id });
    return snakeToCamel<DomainItem>(result);
  }

  async getCloudflareConnections(): Promise<CloudflareConnectionView[]> {
    const list = await this.invokeCommand<any[]>('get_cloudflare_connections');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<CloudflareConnectionView>(item));
  }

  async saveCloudflareConnection(
    id: number | null,
    connection: CloudflareConnectionInput,
  ): Promise<CloudflareConnectionView> {
    const result = await this.invokeCommand<any>('save_cloudflare_connection', {
      id: id ?? null,
      connection,
    });
    return snakeToCamel<CloudflareConnectionView>(result);
  }

  async deleteCloudflareConnection(id: number): Promise<void> {
    await this.invokeCommand('delete_cloudflare_connection', { id });
  }

  async listCloudflareZones(connectionId: number): Promise<CloudflareZone[]> {
    const list = await this.invokeCommand<any[]>('list_cloudflare_zones', { connectionId });
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<CloudflareZone>(item));
  }

  async importCloudflareZones(connectionId: number, zones: CloudflareZone[]): Promise<number> {
    return await this.invokeCommand<number>('import_cloudflare_zones', { connectionId, zones });
  }

  async listDomainDnsRecords(domainId: number): Promise<CloudflareDnsRecord[]> {
    const list = await this.invokeCommand<any[]>('list_domain_dns_records', { domainId });
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<CloudflareDnsRecord>(item));
  }

  async applyDomainDnsRecord(
    domainId: number,
    action: 'create' | 'update' | 'delete',
    recordId?: string | null,
    record?: DnsRecordInput | null,
  ): Promise<CloudflareDnsRecord | null> {
    const result = await this.invokeCommand<any>('apply_domain_dns_record', {
      domainId,
      action,
      recordId: recordId ?? null,
      record: record ?? null,
    });
    return result ? snakeToCamel<CloudflareDnsRecord>(result) : null;
  }

  // ─── AI 订阅与 OAuth / CLI 额度 ──────────────────────────────

  async getAiSubscriptions(): Promise<AiSubscription[]> {
    const list = await this.invokeCommand<any[]>('get_ai_subscriptions');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<AiSubscription>(item));
  }

  async createAiSubscription(subscription: AiSubscriptionInput): Promise<AiSubscription> {
    const result = await this.invokeCommand<any>('create_ai_subscription', { subscription });
    return snakeToCamel<AiSubscription>(result);
  }

  async updateAiSubscription(id: number, subscription: AiSubscriptionInput): Promise<AiSubscription> {
    const result = await this.invokeCommand<any>('update_ai_subscription', { id, subscription });
    return snakeToCamel<AiSubscription>(result);
  }

  async deleteAiSubscription(id: number): Promise<void> {
    await this.invokeCommand('delete_ai_subscription', { id });
  }

  async getGeminiOauthConfig(): Promise<GeminiOAuthConfigView> {
    const result = await this.invokeCommand<any>('get_gemini_oauth_config');
    return snakeToCamel<GeminiOAuthConfigView>(result || {});
  }

  async saveGeminiOauthConfig(config: GeminiOAuthConfigInput): Promise<GeminiOAuthConfigView> {
    const result = await this.invokeCommand<any>('save_gemini_oauth_config', { config });
    return snakeToCamel<GeminiOAuthConfigView>(result || {});
  }

  async startAiOauth(provider: AiOAuthProviderId, subscriptionId: number): Promise<OAuthStartInfo> {
    const result = await this.invokeCommand<any>('start_ai_oauth', { provider, subscriptionId });
    return snakeToCamel<OAuthStartInfo>(result);
  }

  async getAiOauthStatus(sessionId: string): Promise<OAuthStatusInfo> {
    const result = await this.invokeCommand<any>('get_ai_oauth_status', { sessionId });
    return snakeToCamel<OAuthStatusInfo>(result);
  }

  async completeAiOauth(sessionId: string, callbackInput: string): Promise<AiSubscription> {
    const result = await this.invokeCommand<any>('complete_ai_oauth', { sessionId, callbackInput });
    return snakeToCamel<AiSubscription>(result);
  }

  async cancelAiOauth(sessionId: string): Promise<void> {
    await this.invokeCommand('cancel_ai_oauth', { sessionId });
  }

  async disconnectAiOauth(id: number): Promise<AiSubscription> {
    const result = await this.invokeCommand<any>('disconnect_ai_oauth', { id });
    return snakeToCamel<AiSubscription>(result);
  }

  async refreshAiSubscriptionQuota(id: number): Promise<AiSubscription> {
    const result = await this.invokeCommand<any>('refresh_ai_subscription_quota', { id });
    return snakeToCamel<AiSubscription>(result);
  }

  async readAntigravityCliQuota(): Promise<AntigravityQuotaResult> {
    const result = await this.invokeCommand<any>('read_antigravity_cli_quota');
    return snakeToCamel<AntigravityQuotaResult>(result);
  }

  // ─── 服务器台账、SSH 终端与 SFTP ───────────────────────────────

  // 原数组只作本次列表读取的来源凭据，不改行字段，也不授予账号操作权限。
  private readonly serverSources = new WeakMap<ServerItem[], { generation: number; epoch: number }>();

  async getServers(search?: string): Promise<ServerItem[]> {
    const epoch = this.restoreEpoch;
    const { generation, data } = await this.invokeCommand<{ generation: number; data: Record<string, any>[] }>(
      'get_servers', { search: search || null },
    );
    if (epoch !== this.restoreEpoch || !Number.isSafeInteger(generation) || generation < 1 || !Array.isArray(data)) {
      throw new Error('服务器列表已失效，请重新加载');
    }
    const rows = data.map(item => snakeToCamel<ServerItem>(item));
    this.serverSources.set(rows, { generation, epoch });
    return rows;
  }

  async createServer(server: ServerInput): Promise<ServerItem> {
    const result = await this.invokeCommand<any>('create_server', { server });
    return snakeToCamel<ServerItem>(result);
  }

  async updateServer(id: number, server: ServerInput): Promise<ServerItem> {
    const result = await this.invokeCommand<any>('update_server', { id, server });
    return snakeToCamel<ServerItem>(result);
  }

  async deleteServer(id: number): Promise<void> {
    await this.invokeCommand('delete_server', { id });
  }

  async probeServer(id: number, source: ServerItem[], monitorMinutes: number | null): Promise<ServerItem | null> {
    const stamp = this.serverSources.get(source);
    if (!stamp || this.restoring || stamp.epoch !== this.restoreEpoch || !source.some(row => row.id === id)) {
      throw new Error('服务器来源缺失或已失效，请重新打开服务器页');
    }
    const result = await this.invokeCommand<any>('probe_server', {
      id, generation: stamp.generation, automatic: monitorMinutes !== null, monitorMinutes,
    });
    if (stamp.epoch !== this.restoreEpoch) throw new Error('已恢复备份，旧探测结果已丢弃');
    return result === null ? null : snakeToCamel<ServerItem>(result);
  }

  async resetServerHostFingerprint(id: number): Promise<ServerItem> {
    const result = await this.terminalCommand<any>('reset_server_host_fingerprint', { id });
    return snakeToCamel<ServerItem>(result);
  }

  async getAppMonitorSettings(): Promise<AppMonitorSettings> {
    const result = await this.invokeCommand<any>('get_app_monitor_settings');
    return snakeToCamel<AppMonitorSettings>(result);
  }

  async saveAppMonitorSettings(serverMonitorMinutes: number): Promise<AppMonitorSettings> {
    const result = await this.invokeCommand<any>('save_app_monitor_settings', {
      serverMonitorMinutes,
    });
    return snakeToCamel<AppMonitorSettings>(result);
  }

  async sshOpenSession(serverId: number, cols?: number, rows?: number): Promise<SshSessionInfo> {
    const result = await this.terminalCommand<any>('ssh_open_session', {
      serverId,
      cols: cols ?? 100,
      rows: rows ?? 30,
    });
    return snakeToCamel<SshSessionInfo>(result);
  }

  async sshWriteSession(sessionId: string, data: string): Promise<void> {
    await this.invokeCommand('ssh_write_session', { sessionId, data });
  }

  async sshResizeSession(sessionId: string, cols: number, rows: number): Promise<void> {
    await this.invokeCommand('ssh_resize_session', { sessionId, cols, rows });
  }

  async sshCloseSession(sessionId: string): Promise<void> {
    await this.terminalCommand('ssh_close_session', { sessionId });
  }

  async sshListSessions(): Promise<SshSessionInfo[]> {
    const list = await this.invokeCommand<any[]>('ssh_list_sessions');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<SshSessionInfo>(item));
  }

  async sftpListDir(serverId: number, path?: string): Promise<SftpDirListing> {
    const result = await this.invokeCommand<any>('sftp_list_dir', {
      serverId,
      path: path ?? '.',
    });
    return snakeToCamel<SftpDirListing>(result);
  }

  async sftpDownloadFile(serverId: number, remotePath: string, localPath: string): Promise<number> {
    return await this.invokeCommand<number>('sftp_download_file', {
      serverId,
      remotePath,
      localPath,
    });
  }

  async sftpUploadFile(
    serverId: number,
    localPath: string,
    remotePath: string,
    overwrite = false,
  ): Promise<{ bytes: number; backupPath: string | null }> {
    const result = await this.invokeCommand<number | { bytes: number; backup_path: string | null }>(
      'sftp_upload_file', { serverId, localPath, remotePath, overwrite },
    );
    if (typeof result === 'number') return { bytes: result, backupPath: null };
    return { bytes: result?.bytes, backupPath: result?.backup_path };
  }

  async sftpMkdir(serverId: number, remotePath: string): Promise<void> {
    await this.invokeCommand('sftp_mkdir', { serverId, remotePath });
  }

  async sftpRemove(serverId: number, remotePath: string, isDir: boolean): Promise<void> {
    await this.invokeCommand('sftp_remove', { serverId, remotePath, isDir });
  }

  // ─── AI 助手 ───────────────────────────────────────────────────

  async getAgentSettings(): Promise<AgentSettingsView> {
    const result = await this.invokeCommand<any>('get_agent_settings');
    return snakeToCamel<AgentSettingsView>(result);
  }

  async saveAgentSettings(settings: AgentSettingsInput): Promise<AgentSettingsView> {
    const result = await this.invokeCommand<any>('save_agent_settings', { settings });
    return snakeToCamel<AgentSettingsView>(result);
  }

  async testAgentConnection(
    baseUrl?: string | null,
    apiKey?: string | null,
    model?: string | null,
  ): Promise<AgentConnectionTestResult> {
    const result = await this.invokeCommand<any>('test_agent_connection', {
      baseUrl: baseUrl ?? null,
      apiKey: apiKey ?? null,
      model: model ?? null,
    });
    return snakeToCamel<AgentConnectionTestResult>(result);
  }

  async fetchAgentModels(
    baseUrl?: string | null,
    apiKey?: string | null,
  ): Promise<AgentModelListResult> {
    const result = await this.invokeCommand<any>('fetch_agent_models', {
      baseUrl: baseUrl ?? null,
      apiKey: apiKey ?? null,
    });
    return snakeToCamel<AgentModelListResult>(result);
  }

  async getAgentContextStatus(): Promise<AgentContextStatus> {
    const result = await this.invokeCommand<any>('get_agent_context_status');
    return snakeToCamel<AgentContextStatus>(result);
  }

  async compactAgentContext(instructions?: string | null): Promise<AgentCompactionResult> {
    const result = await this.invokeCommand<any>('compact_agent_context', {
      instructions: instructions ?? null,
    });
    return snakeToCamel<AgentCompactionResult>(result);
  }

  async getAgentMemory(): Promise<AgentMemorySnapshot> {
    const result = await this.invokeCommand<any>('get_agent_memory');
    return snakeToCamel<AgentMemorySnapshot>(result);
  }

  async addAgentMemoryEntry(target: string, content: string): Promise<AgentMemorySnapshot> {
    const result = await this.invokeCommand<any>('add_agent_memory_entry', { target, content });
    return snakeToCamel<AgentMemorySnapshot>(result);
  }

  async updateAgentMemoryEntry(id: number, content: string): Promise<AgentMemorySnapshot> {
    const result = await this.invokeCommand<any>('update_agent_memory_entry', { id, content });
    return snakeToCamel<AgentMemorySnapshot>(result);
  }

  async deleteAgentMemoryEntry(id: number): Promise<AgentMemorySnapshot> {
    const result = await this.invokeCommand<any>('delete_agent_memory_entry', { id });
    return snakeToCamel<AgentMemorySnapshot>(result);
  }

  async clearAgentMemory(target?: string | null): Promise<AgentMemorySnapshot> {
    const result = await this.invokeCommand<any>('clear_agent_memory', {
      target: target ?? null,
    });
    return snakeToCamel<AgentMemorySnapshot>(result);
  }

  async openAgentMemoryDir(): Promise<void> {
    await this.invokeCommand('open_agent_memory_dir');
  }

  async getAgentMessages(): Promise<AgentMessageItem[]> {
    const list = await this.invokeCommand<any[]>('get_agent_messages');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<AgentMessageItem>(item));
  }

  async clearAgentMessages(): Promise<void> {
    await this.invokeCommand('clear_agent_messages');
  }

  async sendAgentMessage(message: string): Promise<AgentMessageItem[]> {
    const list = await this.invokeCommand<any[]>('send_agent_message', { message });
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<AgentMessageItem>(item));
  }

  async cancelAgentStream(streamId?: string | null): Promise<boolean> {
    return await this.invokeCommand<boolean>('cancel_agent_stream', {
      streamId: streamId ?? null,
    });
  }

  async applyAgentProposal(messageId: number, proposalId: string): Promise<AgentMessageItem> {
    const result = await this.invokeCommand<any>('apply_agent_proposal', { messageId, proposalId });
    return snakeToCamel<AgentMessageItem>(result);
  }

  async rejectAgentProposal(messageId: number, proposalId: string): Promise<AgentMessageItem> {
    const result = await this.invokeCommand<any>('reject_agent_proposal', { messageId, proposalId });
    return snakeToCamel<AgentMessageItem>(result);
  }

  // ─── 系统托盘与窗口关闭行为 ──────────────────────────────────────

  async getWindowCloseSettings(): Promise<WindowCloseSettings> {
    const result = await this.invokeCommand<any>('get_window_close_settings');
    return snakeToCamel<WindowCloseSettings>(result || { close_behavior: 'ask' });
  }

  async saveWindowCloseSettings(closeBehavior: WindowCloseBehavior): Promise<WindowCloseSettings> {
    const result = await this.invokeCommand<any>('save_window_close_settings', { closeBehavior });
    return snakeToCamel<WindowCloseSettings>(result || { close_behavior: closeBehavior });
  }

  async handleWindowClose(action: 'minimize' | 'quit', remember: boolean): Promise<void> {
    await this.invokeCommand('handle_window_close', { action, remember });
  }

  // ─── 谷歌账号自定义分类 ──────────────────────────────────────────

  async getAccountCategories(): Promise<AccountCategory[]> {
    const list = await this.invokeCommand<any[]>('get_account_categories');
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<AccountCategory>(item));
  }

  async createAccountCategory(category: AccountCategoryInput): Promise<AccountCategory> {
    const result = await this.invokeCommand<any>('create_account_category', { category });
    return snakeToCamel<AccountCategory>(result);
  }

  async updateAccountCategory(id: number, category: AccountCategoryInput): Promise<AccountCategory> {
    const result = await this.invokeCommand<any>('update_account_category', { id, category });
    return snakeToCamel<AccountCategory>(result);
  }

  async deleteAccountCategory(id: number): Promise<void> {
    await this.invokeCommand('delete_account_category', { id });
  }

  // ─── 谷歌账号权益 / 反重力 / Colab 自动探测与账号级 OAuth ─────────

  async getAccountProbes(accountIds?: number[] | null): Promise<AccountProbe[]> {
    const list = await this.invokeCommand<any[]>('get_account_probes', {
      accountIds: accountIds ?? null,
    });
    return (Array.isArray(list) ? list : []).map(item => snakeToCamel<AccountProbe>(item));
  }

  async getAccountProbeSettings(): Promise<AccountProbeSettings> {
    const result = await this.invokeCommand<any>('get_account_probe_settings');
    return snakeToCamel<AccountProbeSettings>(result || {});
  }

  async saveAccountProbeSettings(
    settings: AccountProbeSettingsInput,
  ): Promise<AccountProbeSettings> {
    const result = await this.invokeCommand<any>('save_account_probe_settings', { settings });
    return snakeToCamel<AccountProbeSettings>(result || {});
  }

  async getColabOauthConfig(): Promise<ColabOAuthConfigView> {
    const result = await this.invokeCommand<any>('get_colab_oauth_config');
    return snakeToCamel<ColabOAuthConfigView>(result || {});
  }

  async saveColabOauthConfig(config: ColabOAuthConfigInput): Promise<ColabOAuthConfigView> {
    const result = await this.invokeCommand<any>('save_colab_oauth_config', { config });
    return snakeToCamel<ColabOAuthConfigView>(result || {});
  }

  async startAccountOauth(
    accountId: number,
    provider: AccountOAuthProviderId,
    useAccountBrowser?: boolean,
  ): Promise<OAuthStartInfo> {
    const result = await this.invokeCommand<any>('start_account_oauth', {
      accountId,
      provider,
      useAccountBrowser: useAccountBrowser ?? null,
    });
    return snakeToCamel<OAuthStartInfo>(result);
  }

  async getAccountOauthStatus(sessionId: string): Promise<OAuthStatusInfo> {
    const result = await this.invokeCommand<any>('get_account_oauth_status', { sessionId });
    return snakeToCamel<OAuthStatusInfo>(result);
  }

  async completeAccountOauth(sessionId: string, callbackInput: string): Promise<AccountProbe> {
    const result = await this.invokeCommand<any>('complete_account_oauth', {
      sessionId,
      callbackInput,
    });
    return snakeToCamel<AccountProbe>(result);
  }

  async cancelAccountOauth(sessionId: string): Promise<void> {
    await this.invokeCommand('cancel_account_oauth', { sessionId });
  }

  async disconnectAccountOauth(
    accountId: number,
    provider: AccountOAuthProviderId | 'all',
  ): Promise<AccountProbe> {
    const result = await this.invokeCommand<any>('disconnect_account_oauth', {
      accountId,
      provider,
    });
    return snakeToCamel<AccountProbe>(result);
  }

  async probeAccount(
    accountId: number,
    options?: AccountProbeOptions,
  ): Promise<AccountProbeRunResult> {
    const result = await this.invokeCommand<any>('probe_account', {
      accountId,
      options: options ?? null,
    });
    return snakeToCamel<AccountProbeRunResult>(result);
  }

  async applyDetectedAccountStatus(accountId: number): Promise<ApplyDetectedStatusResult> {
    const result = await this.invokeCommand<any>('apply_detected_account_status', { accountId });
    return snakeToCamel<ApplyDetectedStatusResult>(result);
  }

  async setAccountManualStatusLock(accountId: number, locked: boolean): Promise<AccountProbe> {
    const result = await this.invokeCommand<any>('set_account_manual_status_lock', {
      accountId,
      locked,
    });
    return snakeToCamel<AccountProbe>(result);
  }

  // ─── 账号独立浏览器自动化 ────────────────────────────────────────

  async getAutomationSettings(): Promise<AutomationSettings> {
    const result = await this.invokeCommand<any>('get_automation_settings');
    return snakeToCamel<AutomationSettings>(result || {});
  }

  async saveAutomationSettings(settings: AutomationSettingsInput): Promise<AutomationSettings> {
    const result = await this.invokeCommand<any>('save_automation_settings', { settings });
    return snakeToCamel<AutomationSettings>(result || {});
  }

  async startAutomationJob(request: StartAutomationJobRequest): Promise<AutomationJobSnapshot> {
    const result = await this.invokeCommand<any>('start_automation_job', { request });
    return snakeToCamel<AutomationJobSnapshot>(result || {});
  }

  async getAutomationJobState(): Promise<AutomationJobSnapshot | null> {
    const result = await this.invokeCommand<any>('get_automation_job_state');
    return result ? snakeToCamel<AutomationJobSnapshot>(result) : null;
  }

  async pauseAutomationJob(): Promise<AutomationJobSnapshot | null> {
    const result = await this.invokeCommand<any>('pause_automation_job');
    return result ? snakeToCamel<AutomationJobSnapshot>(result) : null;
  }

  async resumeAutomationJob(): Promise<AutomationJobSnapshot | null> {
    const result = await this.invokeCommand<any>('resume_automation_job');
    return result ? snakeToCamel<AutomationJobSnapshot>(result) : null;
  }

  async stopAutomationJob(): Promise<AutomationJobSnapshot | null> {
    const result = await this.invokeCommand<any>('stop_automation_job');
    return result ? snakeToCamel<AutomationJobSnapshot>(result) : null;
  }

  async focusAutomationWindow(accountId: number): Promise<boolean> {
    const result = await this.invokeCommand<boolean>('focus_automation_window', { accountId });
    return Boolean(result);
  }

  async scanResumeAutomationItem(accountId: number): Promise<boolean> {
    const result = await this.invokeCommand<boolean>('scan_resume_automation_item', { accountId });
    return Boolean(result);
  }

  async skipAutomationItem(accountId: number): Promise<boolean> {
    const result = await this.invokeCommand<boolean>('skip_automation_item', { accountId });
    return Boolean(result);
  }

  // ─── 纯协议引擎：代理设置、Cookie 会话、Flow 积分与反重力申诉 ─────

  async getProtocolSettings(): Promise<ProtocolSettings> {
    const result = await this.invokeCommand<any>('get_protocol_settings');
    return snakeToCamel<ProtocolSettings>(result || {});
  }

  async saveProtocolSettings(settings: ProtocolSettingsInput): Promise<ProtocolSettings> {
    const result = await this.invokeCommand<any>('save_protocol_settings', { settings });
    return snakeToCamel<ProtocolSettings>(result || {});
  }

  async testProtocolProxy(proxyUrl?: string | null): Promise<ProtocolProxyTestResult> {
    const result = await this.invokeCommand<any>('test_protocol_proxy', {
      proxyUrl: proxyUrl ?? null,
    });
    return snakeToCamel<ProtocolProxyTestResult>(result || {});
  }

  async getAccountCookieSummary(accountId: number): Promise<AccountCookieSummary> {
    const result = await this.invokeCommand<any>('get_account_cookie_summary', { accountId });
    return snakeToCamel<AccountCookieSummary>(result || {});
  }

  async importAccountCookies(
    accountId: number,
    input: ImportAccountCookiesInput,
  ): Promise<AccountCookieSummary> {
    const result = await this.invokeCommand<any>('import_account_cookies', { accountId, input });
    return snakeToCamel<AccountCookieSummary>(result || {});
  }

  async syncFirefoxProfileCookies(rootDir?: string | null): Promise<SyncFirefoxCookiesResult> {
    const result = await this.invokeCommand<any>('sync_firefox_profile_cookies', {
      rootDir: rootDir ?? null,
    });
    return snakeToCamel<SyncFirefoxCookiesResult>(result || {});
  }

  async verifyAccountCookieSession(accountId: number): Promise<ProtocolSessionVerifyResult> {
    const result = await this.invokeCommand<any>('verify_account_cookie_session', { accountId });
    return snakeToCamel<ProtocolSessionVerifyResult>(result || {});
  }

  async clearAccountCookies(accountId: number): Promise<AccountCookieSummary> {
    const result = await this.invokeCommand<any>('clear_account_cookies', { accountId });
    return snakeToCamel<AccountCookieSummary>(result || {});
  }

  async submitAntigravityAppeal(
    accountId: number,
    mode?: 'both' | 'appeal' | 'form',
  ): Promise<AntigravityAppealRunResult> {
    const result = await this.invokeCommand<any>('submit_antigravity_appeal', {
      accountId,
      mode: mode ?? null,
    });
    return snakeToCamel<AntigravityAppealRunResult>(result || {});
  }

  async probeAccountFlow(accountId: number): Promise<AccountProbeRunResult> {
    const result = await this.invokeCommand<any>('probe_account_flow', { accountId });
    return snakeToCamel<AccountProbeRunResult>(result || {});
  }
}

export { prepareInvokeArgs };
