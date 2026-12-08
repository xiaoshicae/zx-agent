//! 工具调用能否运行：[`ToolPolicy`] 接口、它给出的决定，
//! 以及对策略询问的调用的审批（pi: `beforeToolCall`，接到扩展的 `tool_call` 事件上）。
//!
//! 无人值守的运行没有人可问，所以策略拿不准时应当拒绝。决定是第一道防线，不是安全边界：要真正隔离，
//! 用最小权限的用户、在容器或虚拟机中运行 agent。
//!
//! 只有策略做决定；钩子负责观察与变换。zx-agent 附带的策略在内核之外，
//! 位于 zx-builtin crate（`zx_agent::builtin::policy`）。
//!
//! - `chain`：一个循环的策略，以及它们的决定怎样合并
//! - `approval`：策略询问时谁回答、回答是什么，以及调用等待回答的关口

mod approval;
mod chain;

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use self::approval::{ApprovalDecision, ApprovalMode};
pub(crate) use self::approval::{ApprovalEnd, ApprovalGate, NO_HUMAN, new_approval_id};
pub use self::chain::{DEFAULT_POLICY_TIMEOUT, PolicyChain};
use crate::ai::ToolCall;
use crate::guard::CancelSignal;

/// 决定工具调用能否运行。注册在循环的 [`PolicyChain`] 中，所有策略中最严的决定生效。
///
/// `check` 在找到工具、校验了参数之后、运行之前调用；这里不能修改调用。
/// 拿不准时返回 [`PolicyDecision::Deny`]。panic、超过超时时间或被取消打断的检查会拒绝调用，
/// 原因中写明策略。
///
/// # 示例
///
/// 在每次调用 `deploy` 之前询问、对其他调用没有异议（链中的其他策略仍会检查它们）的策略：
///
/// ```
/// use std::sync::Arc;
///
/// use async_trait::async_trait;
/// use zx_ai::ToolCall;
/// use zx_core::AgentConfig;
/// use zx_core::policy::{PolicyContext, PolicyDecision, ToolPolicy};
///
/// struct AskBeforeDeploy;
///
/// #[async_trait]
/// impl ToolPolicy for AskBeforeDeploy {
///     async fn check(&self, call: &ToolCall, _ctx: &PolicyContext) -> PolicyDecision {
///         if call.name == "deploy" {
///             PolicyDecision::Ask("deploys change production".to_string())
///         } else {
///             PolicyDecision::Allow
///         }
///     }
/// }
///
/// fn add_to(config: &mut AgentConfig) {
///     config.policies.push("ask_before_deploy", Arc::new(AskBeforeDeploy));
/// }
/// ```
#[async_trait]
pub trait ToolPolicy: Send + Sync {
    async fn check(&self, call: &ToolCall, ctx: &PolicyContext) -> PolicyDecision;
}

/// 策略知道的、关于调用所属运行的信息。字段只会增加，所以这个结构体是 `#[non_exhaustive]`：
/// 读取它的字段，在 crate 外用 [`PolicyContext::new`] 构造。
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PolicyContext {
    /// 运行所属会话的 ID。
    pub session_id: String,
    /// 运行，与事件中的 `runId` 相同。
    pub run_id: String,
    /// 工具的工作目录。
    pub cwd: PathBuf,
    /// 会话的标签：宿主在创建会话时对它的说明，例如它的租户或所属的聊天。
    pub labels: BTreeMap<String, String>,
    /// 运行正在回应的输入由谁发送：
    /// 会话最近一条提示的发送者（[`Input::User`](crate::input::Input::User)）；宿主没有写明发送者，
    /// 以及 `finish_step` 钩子要求了后续消息（没有人发送）之后，为 `None`。
    /// 运行中可能更早有别人发过言：必须对其中每个人都成立的策略，用钩子的 `on_input` 自己记下他们。
    pub actor: Option<String>,
    /// 运行被取消时置位；此时链不再等待这个策略。
    pub cancel: CancelSignal,
}

impl PolicyContext {
    /// 会话 `session_id` 的一次新运行的上下文：带新的 ID，随 `cancel` 取消，没有标签，
    /// 也没有发送者。
    pub fn new(session_id: String, cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            session_id,
            run_id: uuid::Uuid::new_v4().to_string(),
            cwd,
            labels: BTreeMap::new(),
            actor: None,
            cancel: CancelSignal::new(cancel),
        }
    }
}

/// 对一个工具调用的决定。在 JSON 中：`{"decision":"allow"}`，或带 `reason` 的 `deny` / `ask`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", content = "reason", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    /// 原因作为工具结果展示给模型。
    Deny(String),
    /// 询问宿主；没有人回答就是明确的拒绝。
    Ask(String),
}

impl PolicyDecision {
    /// JSON 中的决定名称，不带原因：`allow`、`deny` 或 `ask`。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny(_) => "deny",
            Self::Ask(_) => "ask",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_the_ones_json_gives() {
        for decision in [
            PolicyDecision::Allow,
            PolicyDecision::Deny("no".into()),
            PolicyDecision::Ask("why".into()),
        ] {
            assert_eq!(serde_json::to_value(&decision).unwrap()["decision"], decision.name());
        }
    }
}
