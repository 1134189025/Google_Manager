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
    onBatchAutoLogin,
    onBatchAutoProbe,
    onBatchProtocolProbe,
    onBatchProtocolAppeal,
    onBatchRotateSecurity,
    onBatchProbe,
    onBatchProbeWithBrowser,
    batchProbeProgress,
    onCancelBatchProbe,
    onClearSelection,
}) => {
    const isProbingBatch = Boolean(batchProbeProgress?.running);
    if (selectedCount === 0 && !isProbingBatch) return null;

    const busy = Boolean(isBatchProcessing || isProbingBatch);
    const btnClass = `gbtn ${busy ? 'opacity-50 cursor-not-allowed' : ''}`;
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
                    <span className="count">
                        {isProbingBatch
                            ? `批量检测中 ${batchProbeProgress.current}/${batchProbeProgress.total}${batchProbeProgress.allowBrowserFallback ? '（协议+浏览器全检）' : '（纯 OAuth）'}`
                            : `已选中 ${selectedCount} 个账号`}
                    </span>

                    {!isProbingBatch && canSelectAllCurrentResult && (
                        <button
                            type="button"
                            onClick={onSelectAllCurrentResult}
                            onMouseDown={preventFocusLoss}
                            disabled={busy}
                            className={btnClass}
                            title={`一键选中当前结果全部 ${totalResultCount} 个账号`}
                        >
                            <FluentIcon name="checkCircle" size={15} />
                            <span>全选当前结果（{totalResultCount}）</span>
                        </button>
                    )}
                </div>

                <div className="floatbar-group">
                    {isProbingBatch && onCancelBatchProbe && (
                        <button
                            type="button"
                            onClick={onCancelBatchProbe}
                            onMouseDown={preventFocusLoss}
                            className="gbtn danger"
                            title="立即停止剩余账号的批量检测"
                        >
                            <FluentIcon name="dismiss" size={14} />
                            <span>停止检测</span>
                        </button>
                    )}

                    <button
                        type="button"
                        onClick={onBatchDelete}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={`gbtn danger ${busy ? 'opacity-50 cursor-not-allowed' : ''}`}
                        title="删除选中的账号"
                    >
                        <FluentIcon name="trash" size={15} />
                        <span>批量删除</span>
                    </button>

                    <button
                        type="button"
                        onClick={onClearSelection}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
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
                    disabled={busy}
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
                    disabled={busy}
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
                    disabled={busy}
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
                    disabled={busy}
                    className={btnClass}
                    title="为选中账号设置注册年份"
                >
                    <FluentIcon name="calendar" size={15} />
                    <span>批量设置年份</span>
                </button>

                {onBatchAutoLogin && (
                    <button
                        type="button"
                        onClick={onBatchAutoLogin}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="批量自动打开独立浏览器登录选中的 Google 账号"
                    >
                        <FluentIcon name="bot" size={15} />
                        <span>批量自动登录</span>
                    </button>
                )}

                {onBatchAutoProbe && (
                    <button
                        type="button"
                        onClick={onBatchAutoProbe}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="仅 Colab 按需回退浏览器；会员等级不启动浏览器，缺少反重力 OAuth 请手动授权"
                    >
                        <FluentIcon name="shield" size={15} />
                        <span>批量全自动检测</span>
                    </button>
                )}

                {onBatchProtocolProbe && (
                    <button
                        type="button"
                        onClick={onBatchProtocolProbe}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="免启动 Chrome，高并发纯协议校验 Cookie 会话、反重力、Colab、Flow 积分，可选订阅与家庭组；等级仅用已有反重力 OAuth"
                    >
                        <FluentIcon name="sparkle" size={15} />
                        <span>批量协议全检</span>
                    </button>
                )}

                {onBatchProtocolAppeal && (
                    <button
                        type="button"
                        onClick={onBatchProtocolAppeal}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="免启动 Chrome，批量执行 Antigravity 官网 Wiz RPC 与解封表单双通路申诉"
                    >
                        <FluentIcon name="mail" size={15} />
                        <span>批量协议申诉</span>
                    </button>
                )}

                {onBatchRotateSecurity && (
                    <button
                        type="button"
                        onClick={onBatchRotateSecurity}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="批量自动修改选中账号的 Google 登录密码与更换 Authenticator 2FA 密钥并写回管理器"
                    >
                        <FluentIcon name="key" size={15} />
                        <span>批量改密/换2FA</span>
                    </button>
                )}

                {onBatchProbe && (
                    <button
                        type="button"
                        onClick={onBatchProbe}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="仅走纯 OAuth 零压力通道串行检测权益、反重力与已授权 Colab（不拉起无头浏览器）"
                    >
                        <FluentIcon name="sparkle" size={15} />
                        <span>批量检测</span>
                    </button>
                )}

                {onBatchProbeWithBrowser && (
                    <button
                        type="button"
                        onClick={onBatchProbeWithBrowser}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
                        className={btnClass}
                        title="仅 Colab 按需回退浏览器；会员等级不启动浏览器，只使用已有反重力 OAuth"
                    >
                        <FluentIcon name="sync" size={15} />
                        <span>协议+浏览器全检</span>
                    </button>
                )}

                {onBatchClearBrowserCache && (
                    <button
                        type="button"
                        onClick={onBatchClearBrowserCache}
                        onMouseDown={preventFocusLoss}
                        disabled={busy}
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
                        disabled={busy}
                        className={`gbtn danger ${busy ? 'opacity-50 cursor-not-allowed' : ''}`}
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
