//! 响应的 token 数及其成本（pi: `Usage`）。

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::model::{ModelCost, ModelMeta};

/// 一个响应的 token 数，或几个响应之和。服务端没有报告的计数为 0；`cacheWrite` 与 `reasoning` 为 0
/// 时不写进 JSON。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// 提示词 token，包括从 provider 缓存读出或写入缓存的。
    pub input: u64,
    /// 生成的 token，含推理。
    pub output: u64,
    /// 从 provider 缓存读出的提示词 token。
    pub cache_read: u64,
    /// 写入 provider 缓存的提示词 token（pi: `cacheWrite`）。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub cache_write: u64,
    /// 推理 token，计入 `output`（pi: `reasoning`）。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub reasoning: u64,
    /// 响应的全部 token：服务端报告的总数；服务端没有报告时为输入加输出。
    pub total_tokens: u64,
    /// 按配置的价格（[`ModelCost`](crate::ModelCost)）计算的响应成本，以价格的单位计；
    /// 没有价格时没有这一项。求和时累加已知的成本（pi: `cost.total`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
}

impl Usage {
    /// 输入加输出 token，饱和相加：token 预算计的就是它。
    pub fn input_and_output(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    /// 按 `models` 中 `model`（即请求的模型）的价格为这些计数计价：审计记录的就是这个名字，
    /// 而服务端可能报告另一个，例如某个别名带日期的版本。价格未知时用量保持未计价。
    pub fn price(&mut self, models: &HashMap<String, ModelMeta>, model: &str) {
        if let Some(price) = models.get(model).and_then(|meta| meta.cost) {
            self.total_cost = Some(self.cost_at(&price));
        }
    }

    /// 按 `price` 计的成本：缓存之外的提示词 token 按输入价格，读自与写入缓存的按各自的价格，
    /// 输出按输出价格。
    fn cost_at(&self, price: &ModelCost) -> f64 {
        let fresh = self
            .input
            .saturating_sub(self.cache_read)
            .saturating_sub(self.cache_write);
        // token 数远小于 2^53，所以转换是精确的。
        let cost = |count: u64, price: f64| count as f64 * price;
        (cost(fresh, price.input)
            + cost(self.cache_read, price.cache_read)
            + cost(self.cache_write, price.cache_write)
            + cost(self.output, price.output))
            / 1_000_000.0
    }

    /// 把 `other` 饱和地加到这些计数上：计数由服务端报告，所以不可信。
    pub fn add(&mut self, other: &Usage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.reasoning = self.reasoning.saturating_add(other.reasoning);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.total_cost = match (self.total_cost, other.total_cost) {
            (None, None) => None,
            (mine, theirs) => Some(mine.unwrap_or(0.0) + theirs.unwrap_or(0.0)),
        };
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn prices_apply_per_million_tokens_with_the_cache_priced_separately() {
        let price = ModelCost {
            input: 1.0,
            output: 4.0,
            cache_read: 0.1,
            cache_write: 2.0,
        };
        let usage = Usage {
            input: 1_000_000,
            output: 500_000,
            cache_read: 200_000,
            cache_write: 100_000,
            reasoning: 100_000,
            total_tokens: 1_500_000,
            total_cost: None,
        };
        // 每百万计：70 万新输入按 1 + 20 万缓存读取按 0.1 + 10 万缓存写入按 2 + 50 万输出按 4。
        assert!((usage.cost_at(&price) - (0.7 + 0.02 + 0.2 + 2.0)).abs() < 1e-9);
        // 缓存计数大于输入时也不会下溢。
        let odd = Usage {
            input: 10,
            cache_read: 20,
            ..Usage::default()
        };
        assert!((odd.cost_at(&price) - 20.0 * 0.1 / 1_000_000.0).abs() < 1e-12);
    }

    #[test]
    fn usage_add_sums_every_count() {
        let one = Usage {
            input: 3,
            output: 2,
            cache_read: 1,
            total_tokens: 5,
            ..Usage::default()
        };
        let mut total = one.clone();
        total.add(&one);
        assert_eq!(
            total,
            Usage {
                input: 6,
                output: 4,
                cache_read: 2,
                total_tokens: 10,
                ..Usage::default()
            }
        );
    }

    #[test]
    fn usage_totals_saturate_instead_of_overflowing() {
        let mut total = Usage {
            input: u64::MAX - 1,
            output: 1,
            cache_read: 0,
            total_tokens: u64::MAX,
            ..Usage::default()
        };
        total.add(&Usage {
            input: 5,
            output: u64::MAX,
            cache_read: 3,
            total_tokens: 1,
            ..Usage::default()
        });
        assert_eq!(
            total,
            Usage {
                input: u64::MAX,
                output: u64::MAX,
                cache_read: 3,
                total_tokens: u64::MAX,
                ..Usage::default()
            }
        );
    }

    #[test]
    fn usage_sums_cache_writes_reasoning_and_known_costs() {
        let mut total = Usage {
            cache_write: 1,
            reasoning: 2,
            total_cost: None,
            ..Usage::default()
        };
        total.add(&Usage {
            cache_write: 3,
            reasoning: 4,
            total_cost: Some(0.5),
            ..Usage::default()
        });
        total.add(&Usage {
            total_cost: Some(0.25),
            ..Usage::default()
        });
        assert_eq!(
            (total.cache_write, total.reasoning, total.total_cost),
            (4, 6, Some(0.75))
        );
        // 服务端没有报告的计数不写进 JSON。
        let json = serde_json::to_value(Usage {
            input: 1,
            output: 2,
            cache_read: 0,
            total_tokens: 3,
            ..Usage::default()
        })
        .unwrap();
        assert_eq!(json, json!({"input": 1, "output": 2, "cacheRead": 0, "totalTokens": 3}));
        let json = serde_json::to_value(total).unwrap();
        assert_eq!(
            (json["cacheWrite"].as_u64(), json["reasoning"].as_u64()),
            (Some(4), Some(6))
        );
        assert_eq!(json["totalCost"].as_f64(), Some(0.75));
    }
}
