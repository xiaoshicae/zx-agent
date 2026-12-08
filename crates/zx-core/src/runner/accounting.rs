//! 一次运行在各次尝试中花费了什么，以及据以计算的预算。运行持有这份账目，并借给每次尝试的循环：
//! 循环在每个请求、响应与工具调用发生时计数，并在每次请求之前检查预算；运行读取总数写进报告。

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use super::RunLimits;
use crate::ai::{ModelMeta, Usage};
use crate::events::Budget;
use crate::text::amount;

/// 一次运行到目前为止在所有尝试中花费了什么，以及它的预算。
#[derive(Default)]
pub(crate) struct RunAccounting {
    /// 运行的界限。账目检查请求上限与预算；时间上限归运行的计时器管。
    limits: RunLimits,
    /// 已开始的尝试：第一次、重试，以及从上下文溢出中的恢复。进行中的尝试是最后一次。
    pub(crate) attempts: u32,
    /// 已开始的任务步骤；进行中的步骤是最后一个，所以步骤编号跨尝试延续。
    pub(crate) task_steps: u32,
    /// 发出的模型请求，包括摘要请求：请求预算计的就是它。
    pub(crate) model_requests: u32,
    pub(crate) retries: u32,
    /// 已安排的回答续写次数。
    pub(crate) answer_continuations: u32,
    /// 每个响应的用量，包括失败的与摘要的响应：token 与费用预算计的就是它。
    pub(crate) usage: Usage,
    /// 工具为自己的工作花费的用量，按工具名：它们结果中的 `usage`。
    /// 不计入 token 预算所计的 `usage`。
    pub(crate) tool_usage: BTreeMap<String, Usage>,
    /// 被策略或审批拒绝的工具调用。
    pub(crate) denied_calls: u32,
    /// 请求之前的一次自动摘要是否让上下文仍高于触发条件、是否失败或没有可摘要的内容：出现一次之后，
    /// 运行按原样继续它的上下文，之后的请求之前不再摘要。
    pub(crate) automatic_compaction_failed: bool,
}

/// 拒绝对 `model` 的、`cost_budget` 无法计费的请求：设置了预算时，运行请求的每个模型，
/// 无论用于任务还是摘要，在 `models` 中都要有价格。
pub(super) fn check_priced(
    models: &HashMap<String, ModelMeta>,
    model: &str,
    cost_budget: Option<f64>,
) -> Result<(), String> {
    if cost_budget.is_some() && !models.get(model).is_some_and(|meta| meta.cost.is_some()) {
        return Err(format!(
            "a cost budget needs prices for model {model:?}; configure its model metadata before making requests"
        ));
    }
    Ok(())
}

/// 不再给下一个请求留出余量的预算，以及运行在它上面花了多少。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Exhausted {
    /// 运行发出了 `max_model_requests` 个请求。
    ModelRequests { max_model_requests: u32 },
    /// 运行用了 `token_budget` 中的 `used` 个 token。
    Tokens { used: u64, token_budget: u64 },
    /// 运行花了 `cost_budget` 中的 `spent`。
    Cost { spent: f64, cost_budget: f64 },
}

impl Exhausted {
    /// 事件与报告中的预算名称。
    pub(crate) fn budget(self) -> Budget {
        match self {
            Self::ModelRequests { .. } => Budget::ModelRequests,
            Self::Tokens { .. } => Budget::Tokens,
            Self::Cost { .. } => Budget::Cost,
        }
    }
}

impl fmt::Display for Exhausted {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelRequests { max_model_requests } => write!(
                formatter,
                "model request limit reached (max_model_requests = {max_model_requests})"
            ),
            Self::Tokens { used, token_budget } => write!(
                formatter,
                "token budget reached ({used} tokens used, token_budget = {token_budget})"
            ),
            Self::Cost { spent, cost_budget } => write!(
                formatter,
                "cost budget reached ({} spent, cost_budget = {cost_budget})",
                amount(*spent)
            ),
        }
    }
}

impl RunAccounting {
    /// 还没有任何花费，按 `limits` 的预算。
    pub(crate) fn new(limits: &RunLimits) -> Self {
        Self {
            limits: limits.clone(),
            ..Self::default()
        }
    }

    /// 计入 `requests` 个模型请求及其响应的用量。
    pub(crate) fn count_requests(&mut self, requests: u32, usage: &Usage) {
        self.model_requests = self.model_requests.saturating_add(requests);
        self.usage.add(usage);
    }

    /// 计入名为 `tool` 的工具随结果报告的 `usage`。
    pub(crate) fn count_tool_usage(&mut self, tool: &str, usage: &Usage) {
        self.tool_usage.entry(tool.to_string()).or_default().add(usage);
    }

    /// 运行还能发出的模型请求数；`None` 表示不限。
    pub(crate) fn remaining_model_requests(&self) -> Option<u32> {
        self.limits
            .max_model_requests
            .map(|limit| limit.saturating_sub(self.model_requests))
    }

    /// 不再给下一个请求留出余量的预算（如果有）：先看请求数，再看 token，再看费用。
    /// 在每次请求之前检查，所以最后一次请求可能超出 token 或费用预算。
    pub(crate) fn exhausted(&self) -> Option<Exhausted> {
        if let Some(max_model_requests) = self.limits.max_model_requests
            && self.model_requests >= max_model_requests
        {
            return Some(Exhausted::ModelRequests { max_model_requests });
        }
        let used = self.usage.input_and_output();
        if let Some(token_budget) = self.limits.token_budget
            && used >= token_budget
        {
            return Some(Exhausted::Tokens { used, token_budget });
        }
        // 还没有计价的，就是还没有花费。
        let spent = self.usage.total_cost.unwrap_or(0.0);
        if let Some(cost_budget) = self.limits.cost_budget
            && spent >= cost_budget
        {
            return Some(Exhausted::Cost { spent, cost_budget });
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reached_cost_budget_shows_a_small_spending_to_its_first_two_digits() {
        let reached = Exhausted::Cost {
            spent: 0.000_062_1,
            cost_budget: 0.000_05,
        };

        assert_eq!(
            reached.to_string(),
            "cost budget reached (0.000062 spent, cost_budget = 0.00005)"
        );
    }
}
