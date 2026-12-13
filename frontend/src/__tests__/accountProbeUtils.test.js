import { describe, expect, it } from 'vitest';
import {
    computeProbeSortScore,
    formatColabTierLabel,
    formatColabUnits,
    getAntigravityStatusMeta,
    hasPendingStatusMismatch,
    matchesProbeFilter,
} from '../utils/accountProbeUtils';

describe('accountProbeUtils', () => {
    it('反重力状态元数据覆盖 7 态与未知默认值', () => {
        expect(getAntigravityStatusMeta('normal').label).toBe('反重力 正常');
        expect(getAntigravityStatusMeta('banned').label).toBe('反重力 封禁');
        expect(getAntigravityStatusMeta('verify_required').label).toBe('需验证 ↗');
        expect(getAntigravityStatusMeta('region_blocked').label).toBe('地区受限');
        expect(getAntigravityStatusMeta('unknown').label).toBe('未检测');
        expect(getAntigravityStatusMeta('unexpected_val').value).toBe('unknown');
    });

    it('Colab 计算单元与档位格式化', () => {
        expect(formatColabUnits(87.46)).toBe('87.5 CU');
        expect(formatColabUnits(100)).toBe('100 CU');
        expect(formatColabUnits(0)).toBe('0 CU');
        expect(formatColabUnits(null)).toBeNull();
        expect(formatColabTierLabel('SUBSCRIPTION_TIER_PRO_PLUS')).toBe('Pro+');
        expect(formatColabTierLabel('PRO')).toBe('Pro');
        expect(formatColabTierLabel('SUBSCRIPTION_TIER_NONE')).toBe('Free');
    });

    it('快捷筛选与排序分值行为正确', () => {
        const banned = { antigravityStatus: 'banned', colabComputeUnits: 0 };
        const verify = { antigravityStatus: 'verify_required', colabComputeUnits: 50 };
        const unprobed = { antigravityStatus: 'unknown', colabComputeUnits: null };

        expect(matchesProbeFilter(banned, 'banned')).toBe(true);
        expect(matchesProbeFilter(verify, 'banned')).toBe(false);
        expect(matchesProbeFilter(verify, 'verify_required')).toBe(true);
        expect(matchesProbeFilter(verify, 'has_colab_cu')).toBe(true);
        expect(matchesProbeFilter(banned, 'has_colab_cu')).toBe(false);
        expect(matchesProbeFilter(unprobed, 'unprobed')).toBe(true);
        expect(matchesProbeFilter(verify, 'unprobed')).toBe(false);

        expect(computeProbeSortScore(banned)).toBeGreaterThan(computeProbeSortScore(verify));
        expect(computeProbeSortScore(verify)).toBeGreaterThan(computeProbeSortScore(unprobed));
    });

    it('检测识别档位与当前状态列不一致提示', () => {
        expect(hasPendingStatusMismatch({ status: 'pro' }, { detectedStatus: 'ultra_lite' })).toBe(true);
        expect(hasPendingStatusMismatch({ status: 'ultra' }, { detectedStatus: 'ultra' })).toBe(false);
        expect(hasPendingStatusMismatch({ status: 'pro' }, { detectedStatus: null })).toBe(false);
    });
});
