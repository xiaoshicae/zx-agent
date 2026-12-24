//! 宿主对一个模型的了解：上下文能容纳多少、价格、是否接受图片（pi: `Model`、`ModelCost`）。

use serde::{Deserialize, Serialize};

/// 宿主从配置中得知的模型信息（pi: `Model`）。没有内置的模型表：一个服务有哪些模型、价格多少，
/// 由宿主配置。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMeta {
    /// 模型上下文能容纳的 token 数，输入与输出合计；未知时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 价格，用来计算每次响应的成本；`None` 表示成本未知。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    /// 模型是否接受图片（pi: `input` 包含 `image`）。发给不接受图片的模型的请求，
    /// 用一段说明代替图片（[`Request::takes_images`](crate::Request::takes_images)）。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub takes_images: bool,
}

/// 每百万 token 的价格（pi: `ModelCost`），币种由宿主选定一种：成本以这个单位得出，
/// 成本预算也按它读取。
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ModelCost {
    /// 既不是从缓存读出、也没有写入缓存的提示词 token。
    pub input: f64,
    /// 输出 token，含推理。
    pub output: f64,
    /// 从缓存读出的提示词 token。
    #[serde(default)]
    pub cache_read: f64,
    /// 写入缓存的提示词 token。
    #[serde(default)]
    pub cache_write: f64,
}

impl ModelCost {
    /// 是否每个价格都是一个金额：零或正数。只用这样的价格计算成本：
    /// 负数或非有限值算出的总额无法与成本预算比较，所以 agent 拒绝这样的价格。
    pub fn is_valid(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .iter()
            .all(|price| price.is_finite() && *price >= 0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_are_valid_when_each_is_a_number_that_is_zero_or_more() {
        let free = ModelCost::default();
        assert!(free.is_valid());
        assert!(
            ModelCost {
                input: 1.5,
                output: 6.0,
                ..free
            }
            .is_valid()
        );
        for price in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.01] {
            for cost in [
                ModelCost { input: price, ..free },
                ModelCost { output: price, ..free },
                ModelCost {
                    cache_read: price,
                    ..free
                },
                ModelCost {
                    cache_write: price,
                    ..free
                },
            ] {
                assert!(!cost.is_valid(), "{cost:?}");
            }
        }
    }
}
