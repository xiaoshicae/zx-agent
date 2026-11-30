//! What the host knows about a model: how much its context holds, its prices and whether it
//! takes images (pi: `Model`, `ModelCost`).

use serde::{Deserialize, Serialize};

use crate::usage::Usage;

/// What the host knows about a model, from its configuration (pi: `Model`). There is no
/// built-in table of models: a service's models and prices are the host's to configure.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelMeta {
    /// Tokens the model's context holds, input and output together; `None` when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// Prices, for the cost of each response; `None` leaves costs unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<ModelCost>,
    /// Whether the model takes images (pi: `input` includes `image`). A request to a model
    /// that does not carries a note in place of the images
    /// ([`Request::takes_images`](crate::Request::takes_images)).
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub takes_images: bool,
}

/// Prices per million tokens (pi: `ModelCost`), in one currency of the host's choosing:
/// costs come out in that unit, and a cost budget is read in it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ModelCost {
    /// Prompt tokens neither served from nor written to the cache.
    pub input: f64,
    /// Output tokens, reasoning included.
    pub output: f64,
    /// Prompt tokens served from the cache.
    #[serde(default)]
    pub cache_read: f64,
    /// Prompt tokens written to the cache.
    #[serde(default)]
    pub cache_write: f64,
}

impl ModelCost {
    /// Whether every price is an amount: a number, zero or more. Costs are computed only from
    /// such prices: one that is negative or not finite gives totals that a cost budget
    /// cannot be measured against, so an agent refuses it.
    pub fn is_valid(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write]
            .iter()
            .all(|price| price.is_finite() && *price >= 0.0)
    }

    /// The cost of `usage` in the prices' unit: the prompt tokens outside the cache at the input price,
    /// the cached ones at theirs, the output at its price.
    pub fn of(&self, usage: &Usage) -> f64 {
        let fresh = usage
            .input
            .saturating_sub(usage.cache_read)
            .saturating_sub(usage.cache_write);
        // Token counts are far below 2^53, so the conversions are exact.
        let tokens = |count: u64, price: f64| count as f64 * price;
        (tokens(fresh, self.input)
            + tokens(usage.cache_read, self.cache_read)
            + tokens(usage.cache_write, self.cache_write)
            + tokens(usage.output, self.output))
            / 1_000_000.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_apply_per_million_tokens_with_the_cache_priced_separately() {
        let cost = ModelCost {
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
        // 700k fresh at 1 + 200k cached at 0.1 + 100k written at 2 + 500k out at 4, per million.
        assert!((cost.of(&usage) - (0.7 + 0.02 + 0.2 + 2.0)).abs() < 1e-9);
        // A cache count above the input never underflows.
        let odd = Usage {
            input: 10,
            cache_read: 20,
            ..Usage::default()
        };
        assert!((cost.of(&odd) - 20.0 * 0.1 / 1_000_000.0).abs() < 1e-12);
    }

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
