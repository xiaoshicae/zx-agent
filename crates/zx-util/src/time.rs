//! 给记录打时间戳的时钟，以及记录里的时长：整毫秒。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 自 Unix 纪元以来的毫秒数。
pub fn now_ms() -> u64 {
    // 唯一的失败是系统时钟早于 1970 年；那时时间戳为零也无妨。
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, duration_ms)
}

/// `duration` 的整毫秒数。
pub fn duration_ms(duration: Duration) -> u64 {
    // u64 毫秒可以覆盖约 5.84 亿年；超出的部分取饱和值。
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_counts_whole_milliseconds_and_saturates() {
        assert_eq!(duration_ms(Duration::from_micros(1_999)), 1);
        assert_eq!(duration_ms(Duration::MAX), u64::MAX);
    }
}
