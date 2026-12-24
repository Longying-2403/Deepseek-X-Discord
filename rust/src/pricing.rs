//! 按用量计算美元费用。高峰时段统一使用 UTC，与账本按本地时区结算的日期无关。

use crate::models::Usage;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Pricing {
    // 每百万 token 的高峰单价。
    pub cache_hit: f64,
    pub cache_miss: f64,
    pub output: f64,
    pub offpeak_factor: f64,
    pub peak_hours_utc: Vec<(u8, u8)>,
    // 工具按成功的次数计价，不受峰谷折扣影响。
    pub search_per_1000: f64,
    pub fetch_per_1000: f64,
}

impl Default for Pricing {
    fn default() -> Self {
        Self {
            cache_hit: 0.006,
            cache_miss: 0.30,
            output: 1.20,
            offpeak_factor: 0.5,
            peak_hours_utc: vec![(1, 4), (6, 10)],
            search_per_1000: 0.75,
            fetch_per_1000: 0.75,
        }
    }
}

impl Pricing {
    pub fn is_peak(&self, ts: f64) -> bool {
        // Python 的 datetime.fromtimestamp 将小数秒舍入至微秒，边界处可能进到下一秒。
        let micros = (ts.fract() * 1_000_000.0).round_ties_even() as i64;
        let seconds = (ts.trunc() as i64).saturating_add(micros.div_euclid(1_000_000));
        // 1970-01-01 是周四，以周一为 0。欧几里得除法同样适用于 1970 年前的时间。
        let weekday = (seconds.div_euclid(86_400) + 3).rem_euclid(7);
        let hour = seconds.div_euclid(3600).rem_euclid(24) as u8;
        weekday < 5
            && self
                .peak_hours_utc
                .iter()
                .any(|&(start, end)| start <= hour && hour < end)
    }

    pub fn cost(&self, usage: &Usage, ts: f64) -> f64 {
        let factor = if self.is_peak(ts) {
            1.0
        } else {
            self.offpeak_factor
        };
        let raw = usage.hit as f64 * self.cache_hit
            + usage.miss as f64 * self.cache_miss
            + usage.output as f64 * self.output;
        raw / 1_000_000.0 * factor
    }

    // 既能直接传入工具返回的 u64 计数，也兼容旧版把负数按零处理的规则。
    pub fn search_cost(&self, calls: impl Into<i128>) -> f64 {
        calls.into().max(0) as f64 * self.search_per_1000 / 1000.0
    }

    pub fn fetch_cost(&self, calls: impl Into<i128>) -> f64 {
        calls.into().max(0) as f64 * self.fetch_per_1000 / 1000.0
    }
}
