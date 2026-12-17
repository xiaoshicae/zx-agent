//! 让重试与重连错开的随机数：标准库随机取键的哈希器就够用，依赖里不必有随机数生成器。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// 一个随机数：用新取键的哈希器对一个常量求哈希。
pub fn random_u64() -> u64 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(0x5eed);
    hasher.finish()
}

/// `[0, 1)` 中的一个随机数。
pub fn random_fraction() -> f64 {
    // 取最高的 53 位，正好构成 [0, 1) 中一个精确的 double。
    (random_u64() >> 11) as f64 / (1u64 << 53) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractions_are_below_one_and_not_negative() {
        for _ in 0..1000 {
            let fraction = random_fraction();
            assert!((0.0..1.0).contains(&fraction), "{fraction}");
        }
    }
}
