const activeJobs = new Set(['running', 'paused', 'stopping']);
const finishedItems = new Set(['succeeded', 'skipped', 'failed', 'cancelled']);

// 任务结束后快照可能保留非终态条目。账号锁与表格提示必须使用同一批活跃项。
export function getAutomationLocks(status, items) {
    const ids = new Set();
    const itemsById = Object.create(null);
    if (activeJobs.has(status) && Array.isArray(items)) {
        for (const item of items) {
            if (item?.accountId == null || !item.status || finishedItems.has(item.status)) continue;
            ids.add(item.accountId);
            itemsById[item.accountId] = item;
        }
    }
    return { ids, itemsById };
}
