//! 一次运行产出了什么，以及一次运行或其中一次尝试怎样结束。定义在事件旁边，
//! 因为 `attempt_end` 与 `run_end` 事件携带它们；`events` 再导出它们。

use std::collections::BTreeMap;

use serde::Serialize;

use crate::ai::Usage;

/// 一次运行或其中一次尝试怎样结束。在 JSON 中是字符串 `outcome`；
/// 预算用完时在旁边加上 `budget` 与 `truncated`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RunOutcome {
    /// 模型回答时不再调用工具，且没有剩下排队的消息。
    Completed,
    /// 回答停在输出 token 上限处被截断，且没有钩子要求续写。运行的 `final_text` 保存已产出的内容。
    Truncated,
    /// provider 在重试之后仍然失败、非观察者的钩子失败，或会话无法记录一个步骤。
    Failed,
    /// `budget` 没有给模型仍想发出的请求留出余量，例如续写在输出 token 上限处被截断的回答的请求。
    /// `truncated` 说明运行的最后一个回答（在它的 `final_text` 中）是否因此被截断。
    BudgetExhausted { budget: Budget, truncated: bool },
    /// 达到了运行的墙钟时间上限。只有运行会这样结束：它的尝试报告 `Cancelled`，即计时器造成的取消。
    TimedOut,
    /// 被调用方取消。
    Cancelled,
}

/// 一次运行的预算，一旦不再给下一个请求留出余量就结束运行。
/// 在 JSON 中是 [`Budget::name`] 给出的名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
    /// 一次运行可以发出的模型请求，包括摘要请求。
    ModelRequests,
    /// 一次运行可以使用的输入与输出 token。
    Tokens,
    /// 一次运行可以花费的费用。
    Cost,
}

serialize_by_name!(Budget);

impl RunOutcome {
    /// JSON 中的结果名称，例如 `completed` 或 `budget_exhausted`。
    pub fn name(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
            Self::BudgetExhausted { .. } => "budget_exhausted",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }
}

impl Budget {
    /// JSON 中的预算名称：`model_request_limit`（由 `max_model_requests` 设置）、
    /// `token_budget` 或 `cost_budget`。
    pub fn name(self) -> &'static str {
        match self {
            Self::ModelRequests => "model_request_limit",
            Self::Tokens => "token_budget",
            Self::Cost => "cost_budget",
        }
    }
}

/// 结束的运行报告什么。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunReport {
    #[serde(flatten)]
    pub outcome: RunOutcome,
    /// 会话投影中最后一条助手消息的文本；之前的响应在输出 token 上限处被截断时，
    /// 连同它所续写的部分拼接起来。
    pub final_text: String,
    /// 发出的模型请求数，包括摘要请求；对不设上限的运行，在 `u32::MAX` 处饱和。
    pub model_requests: u32,
    pub retries: u32,
    /// 这次运行中每个响应的用量，包括失败的尝试。被取消的请求计为零：服务器只在流的末尾报告用量。
    pub usage: Usage,
    /// 工具为自己的工作花费的用量，按工具名（pi: 工具结果的 usage）；只包括报告了用量的工具。
    /// 不计入 `usage`。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub tool_usage: BTreeMap<String, Usage>,
    /// 被策略或审批拒绝、因而没有运行的工具调用。模型把每个都看作错误结果，仍可能完成任务，
    /// 所以必须知道每个预期操作是否都运行了的宿主要检查这一项。
    #[serde(skip_serializing_if = "zx_util::default::is_default")]
    pub denied_calls: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 运行所属的会话。
    pub session_id: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn names_are_the_ones_json_gives() {
        let budgets = [Budget::ModelRequests, Budget::Tokens, Budget::Cost];
        for budget in budgets {
            assert_eq!(serde_json::to_value(budget).unwrap(), json!(budget.name()));
        }
        let outcomes = [
            RunOutcome::Completed,
            RunOutcome::Truncated,
            RunOutcome::Failed,
            RunOutcome::BudgetExhausted {
                budget: Budget::Tokens,
                truncated: true,
            },
            RunOutcome::TimedOut,
            RunOutcome::Cancelled,
        ];
        for outcome in outcomes {
            assert_eq!(serde_json::to_value(outcome).unwrap()["outcome"], json!(outcome.name()));
        }
    }

    #[test]
    fn a_budget_that_ran_out_says_which_and_whether_the_answer_was_cut_off() {
        let outcome = RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            truncated: true,
        };
        assert_eq!(
            serde_json::to_value(outcome).unwrap(),
            json!({"outcome": "budget_exhausted", "budget": "model_request_limit", "truncated": true})
        );
        assert_eq!(
            serde_json::to_value(RunOutcome::Completed).unwrap(),
            json!({"outcome": "completed"})
        );
    }
}
