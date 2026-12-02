//! Token counts of responses, and their cost (pi: `Usage`).

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::model::ModelMeta;

/// Token counts of one response, or a sum of several. The counts a server did not report
/// are 0, and `cacheWrite` and `reasoning` are left out of the JSON when they are 0.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Prompt tokens, including those served from or written to the provider cache.
    pub input: u64,
    /// Completion tokens, reasoning included.
    pub output: u64,
    /// Prompt tokens served from the provider cache.
    pub cache_read: u64,
    /// Prompt tokens written to the provider cache (pi: `cacheWrite`).
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub cache_write: u64,
    /// Reasoning tokens, counted within `output` (pi: `reasoning`).
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub reasoning: u64,
    /// All tokens of the response: the total the server reports, or input plus output where
    /// it reports none.
    pub total_tokens: u64,
    /// What the response cost by the configured prices ([`ModelCost`](crate::ModelCost)), in
    /// their unit; absent without prices. A sum adds the known costs (pi: `cost.total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_cost: Option<f64>,
}

impl Usage {
    /// Input plus output tokens, saturating: what a token budget counts.
    pub fn input_and_output(&self) -> u64 {
        self.input.saturating_add(self.output)
    }

    /// Price these counts by the cost of `model` in `models`, the model that was requested:
    /// that is the name the audit records, while a server may report another, such as a dated
    /// version of an alias. Without a known cost, the usage stays unpriced.
    pub fn price(&mut self, models: &HashMap<String, ModelMeta>, model: &str) {
        if let Some(cost) = models.get(model).and_then(|meta| meta.cost) {
            self.total_cost = Some(cost.of(self));
        }
    }

    /// Add `other` to these counts, saturating: servers report them, so they are untrusted.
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
        // Counts a server did not report stay out of the JSON.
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
