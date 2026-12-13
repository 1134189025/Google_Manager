import { vi } from 'vitest';

export const mockApi = {
  getAccounts: vi.fn().mockResolvedValue([]),
  batchImport: vi.fn().mockResolvedValue({ success: true, data: { success_count: 1, failed_count: 0, failed_emails: [] } }),
  updateAccount: vi.fn().mockResolvedValue({ success: true, data: {} }),
  deleteAccount: vi.fn().mockResolvedValue({ success: true }),
  toggleStatus: vi.fn().mockResolvedValue({ success: true, data: {} }),
  get2FACode: vi.fn().mockResolvedValue({ success: true, data: { code: '123456', expiry: 30 } }),
  // 手机短信验证码：默认返回一个固定验证码，避免测试真的联网
  fetchSmsCode: vi.fn().mockResolvedValue({
    success: true,
    data: {
      status: 'success',
      code: '821371',
      message: null,
      error: null,
      retryAfterSeconds: null,
      fetchedAt: new Date(0).toISOString(),
    },
  }),
  // 账号独立浏览器：默认全部「未创建」，避免测试真的启动浏览器
  getBrowserStatuses: vi.fn().mockResolvedValue({ success: true, data: {} }),
  openAccountBrowser: vi.fn().mockResolvedValue({
    success: true,
    data: { action: 'launched', firstLaunch: false },
  }),
  getBrowserSettings: vi.fn().mockResolvedValue({
    success: true,
    data: {
      browserPath: null,
      detectedBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
      effectiveBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
      profilesRoot: 'E:\\GoogleManagerProfiles',
      defaultProfilesRoot: 'C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles',
      effectiveProfilesRoot: 'E:\\GoogleManagerProfiles',
      configured: true,
    },
  }),
  saveBrowserSettings: vi.fn(),
  clearBrowserCache: vi.fn().mockResolvedValue({
    success: true,
    data: { cleared: 0, skippedRunning: 0, freedBytes: 0 },
  }),
  deleteBrowserProfiles: vi.fn().mockResolvedValue({
    success: true,
    data: { deleted: 0, skipped: 0 },
  }),
  getBrowserUsage: vi.fn().mockResolvedValue({
    success: true,
    data: { profiles: 0, totalBytes: 0, orphanProfiles: 0, orphanBytes: 0 },
  }),
  openBrowserProfileDir: vi.fn().mockResolvedValue({ success: true }),
  resetBrowserProfiles: vi.fn().mockResolvedValue({
    success: true,
    data: {
      reset: 0,
      closedRunning: 0,
      skippedRunning: 0,
      notFound: 0,
      failed: 0,
      freedBytes: 0,
      errors: [],
    },
  }),
  cleanOrphanBrowserProfiles: vi.fn().mockResolvedValue({
    success: true,
    data: {
      reset: 0,
      closedRunning: 0,
      skippedRunning: 0,
      notFound: 0,
      failed: 0,
      freedBytes: 0,
      errors: [],
    },
  }),
  resetBrowserSettings: vi.fn().mockResolvedValue({
    success: true,
    data: {
      browserPath: null,
      detectedBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
      effectiveBrowserPath: 'C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe',
      profilesRoot: null,
      defaultProfilesRoot: 'C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles',
      effectiveProfilesRoot: 'C:\\Users\\me\\AppData\\Local\\googlemanager\\profiles',
      configured: false,
    },
  }),
  // 账号自动检测 / OAuth 默认 mock，避免现有单测触发真实 Tauri 调用
  openAccountBrowserUrl: vi.fn().mockResolvedValue({
    success: true,
    data: { action: 'launched', firstLaunch: false },
  }),
  getAccountProbes: vi.fn().mockResolvedValue({ success: true, data: [] }),
  getAccountProbeSettings: vi.fn().mockResolvedValue({
    success: true,
    data: {
      autoSyncStatus: true,
      respectManualStatus: false,
      openOauthInAccountBrowser: true,
      batchDelayMs: 2000,
      autoRefreshHours: 0,
    },
  }),
  saveAccountProbeSettings: vi.fn().mockResolvedValue({ success: true, data: {} }),
  getColabOauthConfig: vi.fn().mockResolvedValue({
    success: true,
    data: { configured: false, source: '未配置', clientIdHint: null, hasClientSecret: false },
  }),
  saveColabOauthConfig: vi.fn().mockResolvedValue({ success: true, data: {} }),
  startAccountOauth: vi.fn().mockResolvedValue({
    success: true,
    data: { sessionId: 'sess-1', mode: 'loopback', authorizeUrl: 'https://accounts.google.com/o/oauth2/v2/auth', redirectUri: 'http://localhost:1234/oauth2callback', manualCallback: false },
  }),
  getAccountOauthStatus: vi.fn().mockResolvedValue({
    success: true,
    data: { status: 'pending', error: '', subscriptionId: 0, accountId: 1 },
  }),
  completeAccountOauth: vi.fn().mockResolvedValue({ success: true, data: {} }),
  cancelAccountOauth: vi.fn().mockResolvedValue({ success: true }),
  disconnectAccountOauth: vi.fn().mockResolvedValue({ success: true, data: {} }),
  probeAccount: vi.fn().mockResolvedValue({ success: true, data: {} }),
  applyDetectedAccountStatus: vi.fn().mockResolvedValue({ success: true, data: {} }),
  setAccountManualStatusLock: vi.fn().mockResolvedValue({ success: true, data: {} }),
};

export default mockApi;
