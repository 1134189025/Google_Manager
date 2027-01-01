/**
 * 账号独立浏览器相关的展示工具
 */

const MAX_ERROR_PREVIEW_LEN = 120;
const MAX_SKIP_REASON_PREVIEW = 3;

/** 仅接受有限正数并向下取整，负数 / NaN / Infinity 一律规整为 0 */
export const toNonNegativeInt = (value) => {
    const num = Number(value);
    return Number.isFinite(num) && num > 0 ? Math.floor(num) : 0;
};

/** 截断单条错误摘要，避免超长文本撑爆 Toast */
const truncateErrorMessage = (message, maxLen = MAX_ERROR_PREVIEW_LEN) => {
    const text = String(message ?? '').trim();
    if (!text) return '';
    return text.length > maxLen ? `${text.slice(0, maxLen)}…` : text;
};

/** 字节数转为易读文本（B / KB / MB / GB） */
export const formatBytes = (bytes) => {
    const value = Number(bytes);
    if (!Number.isFinite(value) || value <= 0) return '0 B';
    const units = ['B', 'KB', 'MB', 'GB', 'TB'];
    const exponent = Math.max(0, Math.min(Math.floor(Math.log(value) / Math.log(1024)), units.length - 1));
    const scaled = value / 1024 ** exponent;
    const digits = exponent === 0 || scaled >= 100 ? 0 : 1;
    return `${scaled.toFixed(digits)} ${units[exponent]}`;
};

/** 被跳过配置的原因列表 */
export const getSkipReasons = (result) => (Array.isArray(result?.skipReasons)
    ? result.skipReasons.map(item => truncateErrorMessage(item)).filter(Boolean)
    : []);

/** 因无法确认属于本套数据而保留的数量与原因 */
export const getUnownedProfiles = (result) => {
    const unmarked = toNonNegativeInt(result?.skippedUnmarked);
    const foreign = toNonNegativeInt(result?.skippedForeign);
    const unverified = toNonNegativeInt(result?.skippedUnverified);
    const reasons = [];
    if (unmarked > 0) reasons.push(`没有归属标记 ${unmarked} 个`);
    if (foreign > 0) reasons.push(`属于另一套数据 ${foreign} 个`);
    if (unverified > 0) reasons.push(`归属标记无法读取 ${unverified} 个`);
    return {
        total: unmarked + foreign + unverified,
        reason: reasons.join('、'),
        dirs: Array.isArray(result?.unownedDirs) ? result.unownedDirs : [],
    };
};

/** 因被占用或无法确认归属而跳过的提示片段，没有时返回空数组 */
export const describeSkippedProfiles = (result) => {
    const parts = [];
    const busy = toNonNegativeInt(result?.skippedBusy);
    if (busy > 0) {
        const reasons = getSkipReasons(result);
        const detail = reasons.slice(0, MAX_SKIP_REASON_PREVIEW).join('、');
        const more = reasons.length > MAX_SKIP_REASON_PREVIEW ? '等' : '';
        parts.push(`跳过被占用 ${busy} 个${detail ? `（${detail}${more}）` : ''}`);
    }
    const unowned = getUnownedProfiles(result);
    if (unowned.total > 0) {
        parts.push(`保留 ${unowned.total} 个无法确认属于本套数据的配置（${unowned.reason}），请自行核对`);
    }
    return parts;
};

/** 清理缓存结果的提示文案 */
export const describeClearCacheResult = (result) => {
    const cleared = toNonNegativeInt(result?.cleared);
    const skipped = toNonNegativeInt(result?.skippedRunning);
    const skippedParts = describeSkippedProfiles(result);
    if (cleared === 0 && skipped === 0 && skippedParts.length === 0) return '没有可清理的浏览器配置';

    const parts = [];
    if (cleared > 0) parts.push(`已清理 ${cleared} 个配置，释放 ${formatBytes(result?.freedBytes)}`);
    if (skipped > 0) parts.push(`跳过运行中 ${skipped} 个`);
    parts.push(...skippedParts);
    return parts.join('，');
};

/** 重置结果是否包含失败、跳过或错误明细（存在时一律用错误态提示，避免绿色提示掩盖异常） */
export const hasResetProfilesIssue = (result) =>
    toNonNegativeInt(result?.failed) > 0
    || toNonNegativeInt(result?.skippedRunning) > 0
    || toNonNegativeInt(result?.skippedBusy) > 0
    || getUnownedProfiles(result).total > 0
    || (Array.isArray(result?.errors) && result.errors.some(item => String(item ?? '').trim() !== ''));

/** 完全重置配置目录（或清理孤立配置）结果的提示文案 */
export const describeResetProfilesResult = (
    result,
    { mode = 'reset', includeNotFound = mode !== 'orphan' } = {},
) => {
    const reset = toNonNegativeInt(result?.reset);
    const closedRunning = toNonNegativeInt(result?.closedRunning);
    const skippedRunning = toNonNegativeInt(result?.skippedRunning);
    const failed = toNonNegativeInt(result?.failed);
    const notFound = toNonNegativeInt(result?.notFound);
    const errors = Array.isArray(result?.errors)
        ? result.errors.map(item => truncateErrorMessage(item)).filter(Boolean)
        : [];

    const skippedParts = describeSkippedProfiles(result);
    if (reset === 0 && closedRunning === 0 && skippedRunning === 0 && failed === 0
        && errors.length === 0 && skippedParts.length === 0) {
        return mode === 'orphan' ? '没有可清理的孤立浏览器配置' : '没有可重置的浏览器配置';
    }

    const parts = [];
    if (reset > 0) {
        const verb = mode === 'orphan' ? '已清理' : '已完全重置';
        const unit = mode === 'orphan' ? '个孤立配置' : '个浏览器配置';
        parts.push(`${verb} ${reset} ${unit}，释放 ${formatBytes(result?.freedBytes)}`);
    }
    if (closedRunning > 0) {
        parts.push(`已自动关闭 ${closedRunning} 个运行中实例`);
    }
    if (skippedRunning > 0) {
        parts.push(`跳过运行中 ${skippedRunning} 个`);
    }
    parts.push(...skippedParts);
    if (failed > 0) {
        parts.push(`失败 ${failed} 个`);
    }
    if (includeNotFound && reset > 0 && notFound > 0) {
        parts.push(`另有 ${notFound} 个原本未创建`);
    }
    if (errors.length > 0) {
        parts.push(`原因：${errors[0]}`);
    }
    return parts.join('，');
};
