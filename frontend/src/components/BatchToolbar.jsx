import { FluentIcon } from './glass';

/**
 * 悬浮液态玻璃批量操作条 (.floatbar.glass)
 * - 采用上下双行布局（首行：选中计数/全选与删除/取消；次行：批量字段编辑与缓存清理）
 * - 完整保留全部批量操作：全选当前结果、批量设置分类/手机号/国家/年份、清理浏览器缓存、批量删除、取消选择
 */
const BatchToolbar = ({
    selectedCount,
    totalResultCount,
    canSelectAllCurrentResult,
    isBatchProcessing,
    onSelectAllCurrentResult,
    onBatchEdit,
    onBatchDelete,
    onBatchClearBrowserCache,
    onBatchResetBrowser,
    onClearSelection,
}) => {
    if (selectedCount === 0) return null;

    const btnClass = `gbtn ${isBatchProcessing ? 'opacity-50 cursor-not-allowed' : ''}`;
    const preventFocusLoss = (e) => {
        e.preventDefault();
        e.stopPropagation();
    };

    return (
        <div
            className="floatbar glass"
            data-lens="cap"
            role="toolbar"
            aria-label="批量操作"
        >
            <div className="floatbar-row floatbar-row-head">
                <div className="floatbar-group">
                    <span className="count">已选中 {selectedCount} 个账号</span>

                    {canSelectAllCurrentResult && (
                        <button
                            type="button"
                            onClick={onSelectAllCurrentResult}
                            onMouseDown={preventFocusLoss}
                            disabled={isBatchProcessing}
                            className={btnClass}
                            title={`一键选中当前结果全部 ${totalResultCount} 个账号`}
                        >
                            <FluentIcon name="checkCircle" size={15} />
                            <span>全选当前结果（{totalResultCount}）</span>
                        </button>
                    )}
                </div>

                <div className="floatbar-group">
                    <button
                        type="button"
                        onClick={onBatchDelete}
                        onMouseDown={preventFocusLoss}
                        disabled={isBatchProcessing}
                        className={`gbtn danger ${isBatchProcessing ? 'opacity-50 cursor-not-allowed' : ''}`}
                        title="删除选中的账号"
                    >
                        <FluentIcon name="trash" size={15} />
                        <span>批量删除</span>
                    </button>

                    <button
                        type="button"
                        onClick={onClearSelection}
                        onMouseDown={preventFocusLoss}
                        disabled={isBatchProcessing}
                        className={btnClass}
                        title="取消选择"
                    >
                        <FluentIcon name="dismiss" size={14} />
                        <span>取消选择</span>
                    </button>
                </div>
            </div>

            <div className="floatbar-divider" aria-hidden="true" />

            <div className="floatbar-row floatbar-row-actions">
                <button
                    type="button"
                    onClick={() => onBatchEdit('groupName', '分类 / 标签')}
                    onMouseDown={preventFocusLoss}
                    disabled={isBatchProcessing}
                    className={btnClass}
                    title="为选中账号设置标签"
                >
                    <FluentIcon name="tag" size={15} />
                    <span>批量设置分类</span>
                </button>

                <button
                    type="button"
                    onClick={() => onBatchEdit('phone', '手机号')}
                    onMouseDown={preventFocusLoss}
                    disabled={isBatchProcessing}
                    className={btnClass}
                    title="为选中账号设置手机号"
                >
                    <FluentIcon name="phone" size={15} />
                    <span>批量设置手机号</span>
                </button>

                <button
                    type="button"
                    onClick={() => onBatchEdit('country', '国家')}
                    onMouseDown={preventFocusLoss}
                    disabled={isBatchProcessing}
                    className={btnClass}
                    title="为选中账号设置国家"
                >
                    <FluentIcon name="globe" size={15} />
                    <span>批量设置国家</span>
                </button>

                <button
                    type="button"
                    onClick={() => onBatchEdit('regYear', '注册年份')}
                    onMouseDown={preventFocusLoss}
                    disabled={isBatchProcessing}
                    className={btnClass}
                    title="为选中账号设置注册年份"
                >
                    <FluentIcon name="calendar" size={15} />
                    <span>批量设置年份</span>
                </button>

                {onBatchClearBrowserCache && (
                    <button
                        type="button"
                        onClick={onBatchClearBrowserCache}
                        onMouseDown={preventFocusLoss}
                        disabled={isBatchProcessing}
                        className={btnClass}
                        title="清理选中账号的浏览器缓存（不影响登录状态，运行中的会跳过）"
                    >
                        <FluentIcon name="browser" size={15} />
                        <span>清理浏览器缓存</span>
                    </button>
                )}

                {onBatchResetBrowser && (
                    <button
                        type="button"
                        onClick={onBatchResetBrowser}
                        onMouseDown={preventFocusLoss}
                        disabled={isBatchProcessing}
                        className={`gbtn danger ${isBatchProcessing ? 'opacity-50 cursor-not-allowed' : ''}`}
                        title="完全重置选中账号的独立浏览器（清空登录态、Cookie、扩展与全部本地数据；运行中的将自动关闭）"
                    >
                        <FluentIcon name="refresh" size={15} />
                        <span>重置浏览器</span>
                    </button>
                )}
            </div>
        </div>
    );
};

export default BatchToolbar;
