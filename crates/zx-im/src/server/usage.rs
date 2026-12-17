//! 一天的工作总共与每个聊天可以用多少，以及用了多少：每项工作结束时计入，日期变化时（00:00 UTC）
//! 从头开始，服务端有存储时保存在其中，这样重启后或另一个副本能接着统计当天。

use std::collections::HashMap;
use std::num::NonZeroU64;

use async_trait::async_trait;
use zx_agent::ai::Usage;
use zx_util::time::now_ms;

use crate::ChatId;

/// 一天的毫秒数。
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// 从 00:00 UTC 起一天的工作可以用多少：总共（[`ServerConfig::daily`]）
/// 或单个聊天（[`ChatConfig::daily`]）。[`Default`] 不设限。只有两者都没用完时才开始新工作；
/// 已开始的工作会完成，所以一天的用量可能超出上限，超出的部分是进行中工作的用量，
/// 受每次运行自己的预算约束。
///
/// [`ServerConfig::daily`]: super::ServerConfig::daily
/// [`ChatConfig::daily`]: super::ChatConfig::daily
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DailyLimit {
    tokens: Option<NonZeroU64>,
    /// 大于零的有限数值，按 [`DailyLimit::new`] 接受的形式。
    cost: Option<f64>,
}

impl DailyLimit {
    /// `tokens`（输入加输出，按 provider 报告的计）与 `cost`（工作可花的成本，
    /// 单位与配置的价格相同）的上限；为 `None` 的那项不设限。没有价格的模型的回应在这里不计成本。
    ///
    /// 成本上限起不到上限的作用时返回错误：不是数字或为无穷大的永远达不到，
    /// 零或负数在任何工作之前就已达到。
    pub fn new(tokens: Option<NonZeroU64>, cost: Option<f64>) -> Result<Self, InvalidDailyLimit> {
        match cost {
            Some(cost) if !(cost.is_finite() && cost > 0.0) => Err(InvalidDailyLimit::Cost(cost)),
            _ => Ok(Self { tokens, cost }),
        }
    }

    /// 一天可花的成本；不限成本时为 `None`。
    pub fn cost(self) -> Option<f64> {
        self.cost
    }

    /// `used` 是否已用尽这个上限。
    pub(super) fn reached_by(self, used: Used) -> bool {
        self.tokens.is_some_and(|tokens| used.tokens >= tokens.get()) || self.cost.is_some_and(|cost| used.cost >= cost)
    }
}

/// [`DailyLimit::new`] 拒绝某个上限的原因。消息按构造函数的叫法称呼参数；
/// 从自己的文件读取上限的宿主可以匹配变体，以说出自己的键名。
#[derive(Clone, Copy, Debug, PartialEq, thiserror::Error)]
pub enum InvalidDailyLimit {
    /// 这里给出的 `cost` 为零或负数，或不是有限数。
    #[error("cost is {0}; it must be a finite amount above zero")]
    Cost(f64),
}

/// 一个聊天的工作在某天或某项工作中用了多少。
#[derive(Clone, Debug, PartialEq)]
pub struct ChatUsage {
    pub platform: String,
    pub chat: ChatId,
    /// 输入加输出的 token 数，按 provider 报告的计。
    pub tokens: u64,
    /// 单位与配置的价格相同；没有价格的回应在这里不计成本。
    pub cost: f64,
}

impl ChatUsage {
    /// `usage`（`platform` 上聊天 `chat` 里的工作的用量）计入多少。
    pub(super) fn of(platform: &str, chat: &ChatId, usage: &Usage) -> Self {
        Self {
            platform: platform.to_string(),
            chat: chat.clone(),
            tokens: usage.input_and_output(),
            // 没有价格就算零花费：设了每天花费上限时，程序会要求配置价格。
            cost: usage.total_cost.unwrap_or(0.0),
        }
    }
}

/// 保存每天的工作用了多少（[`ServerConfig::usage_store`]），
/// 这样重启后或接手的副本能接着计算当天的用量。
///
/// [`ServerConfig::usage_store`]: super::ServerConfig::usage_store
#[async_trait]
pub trait UsageStore: Send + Sync {
    /// `day`（自 1970-01-01 UTC 起的天数）的工作到目前用了多少：每个聊天各一份。
    async fn day(&self, day: u64) -> Result<Vec<ChatUsage>, String>;

    /// 把 `used`（其所在聊天里的工作用量）加到 `day` 在该聊天的用量上。
    async fn add(&self, day: u64, used: &ChatUsage) -> Result<(), String>;
}

/// 一次工作的用量：token 数（输入加输出）与花费。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Used {
    tokens: u64,
    cost: f64,
}

impl Used {
    fn add(&mut self, used: &ChatUsage) {
        self.tokens = self.tokens.saturating_add(used.tokens);
        self.cost += used.cost;
    }
}

/// 某一天（由 `day` 指明）的工作用量，含总量与各聊天的用量。
#[derive(Default)]
pub(super) struct DayUsage {
    /// 自 1970-01-01 起的天数，UTC。
    day: u64,
    all: Used,
    chats: HashMap<(String, ChatId), Used>,
}

impl DayUsage {
    /// `day` 的工作到目前的用量：总量，以及 `platform` 上聊天 `chat` 里的用量。
    pub(super) fn used(&mut self, day: u64, platform: &str, chat: &ChatId) -> (Used, Used) {
        self.go_to(day);
        let in_chat = self
            .chats
            .get(&(platform.to_string(), chat.clone()))
            .copied()
            .unwrap_or_default();
        (self.all, in_chat)
    }

    /// 计入 `used`，即其所在聊天在 `day` 的工作用量。
    pub(super) fn add(&mut self, day: u64, used: &ChatUsage) {
        self.go_to(day);
        self.all.add(used);
        let key = (used.platform.clone(), used.chat.clone());
        self.chats.entry(key).or_default().add(used);
    }

    /// 按存储保存的那天的用量 `kept` 重新开始计算 `day`。
    pub(super) fn load(&mut self, day: u64, kept: &[ChatUsage]) {
        *self = Self { day, ..Self::default() };
        for used in kept {
            self.add(day, used);
        }
    }

    /// 此前计的是另一天时，从头开始计算 `day`。
    fn go_to(&mut self, day: u64) {
        if self.day != day {
            *self = Self { day, ..Self::default() };
        }
    }
}

/// 今天，以自 1970-01-01 起的天数表示，UTC。
pub(super) fn today() -> u64 {
    now_ms() / DAY_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_chat(platform: &str, chat: &str, tokens: u64, cost: f64) -> ChatUsage {
        ChatUsage {
            platform: platform.into(),
            chat: ChatId(chat.into()),
            tokens,
            cost,
        }
    }

    fn chat(id: &str) -> ChatId {
        ChatId(id.into())
    }

    #[test]
    fn work_counts_in_all_and_in_its_chat_until_the_day_changes() {
        let mut usage_of_day = DayUsage::default();
        usage_of_day.add(7, &in_chat("slack", "C1", 100, 0.5));
        usage_of_day.add(7, &in_chat("slack", "C2", 50, 0.0));
        let (all, in_c1) = usage_of_day.used(7, "slack", &chat("C1"));
        assert_eq!(all, Used { tokens: 150, cost: 0.5 });
        assert_eq!(in_c1, Used { tokens: 100, cost: 0.5 });
        // 另一个平台上的同一个 ID 是另一个聊天。
        assert_eq!(usage_of_day.used(7, "feishu", &chat("C1")).1, Used::default());
        // 新的一天从零开始。
        assert_eq!(
            usage_of_day.used(8, "slack", &chat("C1")),
            (Used::default(), Used::default())
        );
    }

    #[test]
    fn a_day_a_store_kept_counts_on_from_what_it_holds() {
        let mut usage_of_day = DayUsage::default();
        usage_of_day.add(6, &in_chat("slack", "C1", 999, 9.0));
        usage_of_day.load(7, &[in_chat("slack", "C1", 100, 0.5), in_chat("slack", "C2", 50, 0.0)]);
        usage_of_day.add(7, &in_chat("slack", "C1", 10, 0.25));
        let (all, in_c1) = usage_of_day.used(7, "slack", &chat("C1"));
        assert_eq!(
            all,
            Used {
                tokens: 160,
                cost: 0.75
            }
        );
        assert_eq!(
            in_c1,
            Used {
                tokens: 110,
                cost: 0.75
            }
        );
    }

    #[test]
    fn work_is_counted_by_its_tokens_in_and_out_and_its_price() {
        let usage = Usage {
            input: 10,
            output: 5,
            total_cost: Some(0.5),
            ..Usage::default()
        };
        assert_eq!(
            ChatUsage::of("slack", &chat("C1"), &usage),
            in_chat("slack", "C1", 15, 0.5)
        );
        let unpriced = Usage {
            total_cost: None,
            ..usage
        };
        assert_eq!(ChatUsage::of("slack", &chat("C1"), &unpriced).cost, 0.0);
    }

    #[test]
    fn a_limit_is_reached_once_used_up_and_none_never_is() {
        let used = Used { tokens: 100, cost: 0.5 };
        let tokens = |limit| DailyLimit::new(NonZeroU64::new(limit), None).unwrap();
        assert!(tokens(100).reached_by(used));
        assert!(!tokens(101).reached_by(used));
        let cost = |limit| DailyLimit::new(None, Some(limit)).unwrap();
        assert!(cost(0.5).reached_by(used));
        assert!(!cost(0.51).reached_by(used));
        assert!(!DailyLimit::default().reached_by(used));
    }

    #[test]
    fn a_cost_that_is_no_finite_amount_above_zero_is_not_a_limit() {
        for cost in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let limit = DailyLimit::new(None, Some(cost));
            assert!(matches!(limit, Err(InvalidDailyLimit::Cost(_))), "{cost}: {limit:?}");
        }
        assert_eq!(
            DailyLimit::new(None, Some(-1.0)).unwrap_err().to_string(),
            "cost is -1; it must be a finite amount above zero"
        );
    }
}
