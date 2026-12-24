//! agent 运行时发出的事件，以及把每个事件放进追踪的信封。
//! 运行为它们编号并投递（`runner/trace.rs`），运行的读取方从 [`Run`](crate::session::Run)
//! 取得它们；这个模块定义它们是什么。
//!
//! - `report`：一次运行产出了什么、怎样结束，即 `run_end` 与 `attempt_end` 携带的内容

/// 无数据枚举的 `Serialize`，序列化为它的 `name()` 给出的字符串，这样每个名字只写一次。
macro_rules! serialize_by_name {
    ($($kind:ty),* $(,)?) => {$(
        impl serde::Serialize for $kind {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.name())
            }
        }
    )*};
}

pub(crate) mod report;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;

pub use self::report::{Budget, RunOutcome, RunReport};
use crate::ai::{Delta, Message, Role, Usage};
use crate::policy::PolicyDecision;

/// 一次运行的事件发往哪里，供运行之下的内核自有对象（例如 `compactor`）使用：由运行实现，
/// 为每个事件填上信封字段，交给运行的读取方，再交给观察它的钩子。
#[async_trait]
pub(crate) trait Emit: Send + Sync {
    async fn emit(&self, event: EventKind);
}

/// 事件 JSON 的版本，信封与事件类型一起算。删除或改名一个事件或字段、或改变其含义时提高；
/// 新增事件类型或字段不改变它，所以读取方会跳过它不认识的类型与字段。
pub const EVENT_SCHEMA_VERSION: u32 = 7;

/// 一个事件，带有追踪定位它所需的信息。在 JSON 中，信封字段与事件自己的字段在同一个对象里，
/// `type` 写明事件。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    /// 事件发出时的 [`EVENT_SCHEMA_VERSION`]。
    pub schema_version: u32,
    /// 在运行中的位置，从 1 开始。运行的读取方看到的序号没有空缺；前端转发的内容有空缺，
    /// 说明它略去了一些事件，例如它不显示的流式增量（`message_update`）。
    pub seq: u64,
    /// 事件发出的时间，自 Unix 纪元起的毫秒数。
    pub at_ms: u64,
    /// 运行所属会话的 ID。
    pub session_id: String,
    /// 发出事件的运行：一次提示，或一次手动摘要。
    pub run_id: String,
    #[serde(flatten)]
    pub event: EventKind,
}

/// `request_start` 宣告的是哪一次模型请求。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    /// 任务请求：到目前为止的对话。
    Task,
    /// 一次摘要的摘要请求。
    Summary,
}

impl RequestKind {
    /// JSON 中的种类名称：`task` 或 `summary`。
    pub fn name(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Summary => "summary",
        }
    }
}

/// 等待宿主审批的调用。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalRequest {
    /// 宿主用 [`Session::resolve_approval`](crate::Session::resolve_approval) 回答的 ID。
    pub approval_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    /// 调用将要使用的参数。
    pub args: Value,
    /// 策略为什么询问。
    pub reason: String,
}

/// 一次审批怎样结束。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalResult {
    /// 允许这一次调用。
    AllowOnce,
    /// 允许这一次调用，以及会话中之后完全相同的调用。
    AllowSession,
    /// 之前的 `AllowSession` 涵盖了这个完全相同的调用，所以没有询问任何人。
    Remembered,
    Denied,
    /// 没有人及时回答；调用不运行。
    TimedOut,
    /// 等待期间运行被取消；调用不运行。
    Cancelled,
}

impl ApprovalResult {
    /// JSON 中的结果名称，例如 `allow_once` 或 `timed_out`。
    pub fn name(self) -> &'static str {
        match self {
            Self::AllowOnce => "allow_once",
            Self::AllowSession => "allow_session",
            Self::Remembered => "remembered",
            Self::Denied => "denied",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 关于中断的运行留下的、没有结果的工具调用所知道的情况。恢复时记录的结果把同样的信息告诉模型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// 调用已经开始，可能已改变状态；结果未知。
    Started,
    /// 不知道调用是否开始：这个工具已不在配置中，
    /// 所以也不知道它是否有副作用（有副作用的调用才记录开始）。按 `Started` 处理。
    StartUnknown,
    /// 从未开始、因而没有效果的调用：没有开始记录的有副作用调用，
    /// 或者失败或被取消的回答中的任何调用（这种回答的调用从不运行）。
    NotStarted,
    /// 只读调用：不论是否运行过，它都没有改变任何东西。
    ReadOnly,
}

impl Interruption {
    /// JSON 中的状态名称，例如 `start_unknown`。
    pub fn name(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::StartUnknown => "start_unknown",
            Self::NotStarted => "not_started",
            Self::ReadOnly => "read_only",
        }
    }
}

/// 钩子调用处于循环的哪个阶段：每个 [`Hook`](crate::hooks::Hook) 方法一个。
/// [`HookStage`](crate::hooks::HookStage) 是另一回事：同一阶段中钩子的先后层级。
/// 在 JSON 中是 [`HookPhase::name`] 给出的名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookPhase {
    OnInput,
    TransformContext,
    PrepareRequest,
    AfterTool,
    FinishStep,
    OnEvent,
}

impl HookPhase {
    /// JSON 中的阶段名称：钩子方法的名字，例如 `after_tool`。
    pub fn name(self) -> &'static str {
        match self {
            Self::OnInput => "on_input",
            Self::TransformContext => "transform_context",
            Self::PrepareRequest => "prepare_request",
            Self::AfterTool => "after_tool",
            Self::FinishStep => "finish_step",
            Self::OnEvent => "on_event",
        }
    }
}

impl std::fmt::Display for HookPhase {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

serialize_by_name!(RequestKind, ApprovalResult, Interruption, HookPhase);

/// agent 运行时发出的事件。
///
/// 一次提示或一次续跑的运行，先是 `run_start`，然后每次尝试一组事件（`attempt_start` 到
/// `attempt_end`；重试或从上下文溢出中恢复会开始新的一次），最后是 `run_end`；
/// 摘要的运行只有这次摘要的事件。一步是一次任务请求加上它的工具调用。
/// 自动摘要的摘要请求属于紧随其后的那一步，但本身不算步，尽管它们计入同一个请求预算；
/// 溢出恢复的摘要请求出现在两次尝试之间。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", rename_all_fields = "camelCase")]
#[expect(
    clippy::large_enum_variant,
    reason = "a message_end carries the whole message; events are built once and handed on, and boxing the message would put a Box in every match on it"
)]
pub enum EventKind {
    /// 一次运行的第一个事件。
    RunStart {
        model: String,
        provider: String,
    },
    /// 一次运行的最后一个事件，带有 [`Run::wait`](crate::Run::wait) 给出的报告。
    RunEnd {
        report: Box<RunReport>,
    },
    /// 一次尝试的开始；第一次的 `attempt` 为 1，每次重试或从上下文溢出中恢复都会增加。
    AttemptStart {
        attempt: u32,
    },
    StepStart {
        step: u32,
    },
    /// 一个模型请求即将发送。在得到任何响应之前就失败的请求（例如 HTTP 错误）也从这里开始。
    RequestStart {
        kind: RequestKind,
        /// 会话中的 `request_started` 记录。
        entry_id: String,
        model: String,
        attempt: u32,
    },
    MessageStart {
        role: Role,
    },
    /// 正在生成的助手消息的流式输出。
    MessageUpdate {
        delta: Delta,
    },
    /// 一条完成的消息，已记录在会话中。
    MessageEnd {
        message: Message,
        /// 这条消息的会话条目。
        entry_id: String,
        /// 消息来自扩展时才有：它的 `custom_message` 记录中除模型看到的内容之外的部分。
        #[serde(skip_serializing_if = "Option::is_none")]
        custom: Option<CustomMessageInfo>,
    },
    /// 扩展在会话中记录了状态（pi: `custom` 条目的 `entry_appended`）。
    CustomEntry {
        entry_id: String,
        custom_type: String,
    },
    /// 开始处理一个工具调用：校验、策略与审批都在运行之前，所以结束时的 `duration_ms` 只涵盖执行。
    ToolExecutionStart {
        tool_call_id: String,
        tool_name: String,
        args: Value,
    },
    /// 运行中的工具发出的、经过筛选的临时进度更新。
    ToolExecutionUpdate {
        tool_call_id: String,
        tool_name: String,
        content: String,
    },
    /// 工具策略对一个调用的决定，在 JSON 中是它的 `decision`，拒绝或询问时还有 `reason`。panic、
    /// 超时或被取消打断的策略会拒绝这个调用，原因中写明它。
    ToolDecision {
        tool_call_id: String,
        tool_name: String,
        #[serde(flatten)]
        decision: PolicyDecision,
    },
    /// 策略询问了一个调用，调用现在等待宿主审批。没有人回答审批时
    /// （[`ApprovalMode::Deny`](crate::policy::ApprovalMode::Deny)），请求立即被拒绝。
    ApprovalRequested(ApprovalRequest),
    /// 一次审批结束。`remembered` 不跟在请求之后，所以没有 `approval_id`：没有询问任何人。
    ApprovalResolved {
        #[serde(skip_serializing_if = "Option::is_none")]
        approval_id: Option<String>,
        tool_call_id: String,
        tool_name: String,
        approval: ApprovalResult,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        wait_ms: u64,
    },
    ToolExecutionEnd {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        /// 经过 `after_tool` 钩子之后、随结果记录的工具 `ToolOutput::details`；工具没有给出，
        /// 或超过 `MAX_DETAILS_BYTES` 时没有。
        #[serde(skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
        /// 工具为自己的工作花费的用量（`ToolOutput::usage`），随结果记录；工具没有报告时没有。
        #[serde(skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    StepEnd {
        step: u32,
    },
    /// 一次尝试的结束。运行器之后仍可能重试。时间上限会取消这次尝试，
    /// 所以它在这里以 `cancelled` 结束，在 `run_end` 中是 `timed_out`。
    AttemptEnd {
        #[serde(flatten)]
        outcome: RunOutcome,
    },
    /// 运行器在等待重试失败的响应之前发出。第一次重试时 `retry` 为 1，最多到 `max_retries`；
    /// 重试开始的尝试在 `attempt_start` 中有它自己的序号，从上下文溢出中恢复也会让这个序号增加。
    RetryScheduled {
        retry: u32,
        max_retries: u32,
        delay_ms: u64,
        error: String,
    },
    /// 模型以超出上下文为由拒绝了请求、且开启了自动摘要时，由运行器发出。失败的回答从上下文中省略，
    /// 随后进行一次摘要（带 `automatic` 的 `compaction_start`），新的尝试从摘要后的上下文继续。
    /// 每次运行一次，直到再次有回答成功。
    ContextOverflow {
        error: String,
    },
    /// 对一条已有的、模型可见的消息记录的修改。
    ContextEdited {
        /// 修改之前这条消息在上下文中的位置。
        index: usize,
        /// 消息的新文本；消息从上下文中省略时为 `None`。
        replacement: Option<String>,
        /// `context_edit` 会话条目。
        entry_id: String,
    },
    /// 钩子失败。观察者的失败只产生诊断，不停止运行。被运行的取消停下的钩子不算失败，也不报告。
    HookFailed {
        hook: String,
        /// 钩子在哪里被调用。
        phase: HookPhase,
        error: String,
    },
    /// 一次摘要的开始与它的摘要请求已经记录；接下来请求模型。
    CompactionStart {
        input_bytes: usize,
        automatic: bool,
    },
    /// 摘要在改变模型上下文之前已经校验并持久化。
    CompactionEnd {
        entry_id: String,
        input_bytes: usize,
        output_bytes: usize,
        usage: Usage,
        automatic: bool,
    },
    /// 一次摘要失败；之前的投影保持不变。
    CompactionFailed {
        error: String,
        automatic: bool,
    },
    /// 在下一次请求之前，恢复为一个工具调用记录了错误结果（由紧接在这个事件之前的 `message_end`
    /// 报告）：这个调用要么是中断的运行留下的、没有结果的调用，
    /// 要么是失败或被取消的回答中从未运行的调用。这个调用永远不会再执行。
    ToolCallRecovered {
        tool_call_id: String,
        tool_name: String,
        state: Interruption,
    },
}

impl EventKind {
    /// 序列化后的 `type` 名称，例如 `step_start`。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RunStart { .. } => "run_start",
            Self::RunEnd { .. } => "run_end",
            Self::AttemptStart { .. } => "attempt_start",
            Self::StepStart { .. } => "step_start",
            Self::RequestStart { .. } => "request_start",
            Self::MessageStart { .. } => "message_start",
            Self::MessageUpdate { .. } => "message_update",
            Self::MessageEnd { .. } => "message_end",
            Self::CustomEntry { .. } => "custom_entry",
            Self::ToolExecutionStart { .. } => "tool_execution_start",
            Self::ToolExecutionUpdate { .. } => "tool_execution_update",
            Self::ToolDecision { .. } => "tool_decision",
            Self::ApprovalRequested { .. } => "approval_requested",
            Self::ApprovalResolved { .. } => "approval_resolved",
            Self::ToolExecutionEnd { .. } => "tool_execution_end",
            Self::StepEnd { .. } => "step_end",
            Self::AttemptEnd { .. } => "attempt_end",
            Self::RetryScheduled { .. } => "retry_scheduled",
            Self::ContextOverflow { .. } => "context_overflow",
            Self::ContextEdited { .. } => "context_edited",
            Self::HookFailed { .. } => "hook_failed",
            Self::CompactionStart { .. } => "compaction_start",
            Self::CompactionEnd { .. } => "compaction_end",
            Self::CompactionFailed { .. } => "compaction_failed",
            Self::ToolCallRecovered { .. } => "tool_call_recovered",
        }
    }
}

/// `custom_message` 记录中除模型看到的内容之外的部分；见 [`crate::transcript::CustomMessage`]。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessageInfo {
    pub custom_type: String,
    pub display: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    #[expect(clippy::too_many_lines, reason = "one event of every variant")]
    fn kind_matches_the_serialized_type() {
        // 每种变体一个事件；新增变体时加在这里。
        let events = [
            EventKind::RunStart {
                model: "m".into(),
                provider: "p".into(),
            },
            EventKind::RunEnd {
                report: Box::new(RunReport {
                    outcome: RunOutcome::Completed,
                    final_text: "done".into(),
                    model_requests: 1,
                    retries: 0,
                    usage: Usage::default(),
                    tool_usage: std::collections::BTreeMap::new(),
                    denied_calls: 0,
                    error: None,
                    session_id: "session".into(),
                }),
            },
            EventKind::AttemptStart { attempt: 1 },
            EventKind::StepStart { step: 1 },
            EventKind::RequestStart {
                kind: RequestKind::Task,
                entry_id: "r".into(),
                model: "m".into(),
                attempt: 1,
            },
            EventKind::MessageStart { role: Role::User },
            EventKind::MessageUpdate {
                delta: Delta::Text { text: "x".into() },
            },
            EventKind::MessageEnd {
                message: Message::user("x"),
                entry_id: "e".into(),
                custom: None,
            },
            EventKind::CustomEntry {
                entry_id: "c".into(),
                custom_type: "state".into(),
            },
            EventKind::ToolExecutionStart {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                args: json!({}),
            },
            EventKind::ToolExecutionUpdate {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                content: "half done".into(),
            },
            EventKind::ToolDecision {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                decision: PolicyDecision::Ask("writes files".into()),
            },
            EventKind::ApprovalRequested(ApprovalRequest {
                approval_id: "a".into(),
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                args: json!({"command": "touch x"}),
                reason: "writes files".into(),
            }),
            EventKind::ApprovalResolved {
                approval_id: Some("a".into()),
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                approval: ApprovalResult::AllowOnce,
                reason: None,
                wait_ms: 5,
            },
            EventKind::ToolExecutionEnd {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                is_error: false,
                duration_ms: None,
                details: None,
                usage: None,
            },
            EventKind::StepEnd { step: 1 },
            EventKind::AttemptEnd {
                outcome: RunOutcome::Completed,
            },
            EventKind::RetryScheduled {
                retry: 1,
                max_retries: 3,
                delay_ms: 10,
                error: "e".into(),
            },
            EventKind::ContextOverflow {
                error: "too long".into(),
            },
            EventKind::ContextEdited {
                index: 0,
                replacement: None,
                entry_id: "x".into(),
            },
            EventKind::HookFailed {
                hook: "test".into(),
                phase: HookPhase::OnEvent,
                error: "failed".into(),
            },
            EventKind::CompactionStart {
                input_bytes: 1000,
                automatic: true,
            },
            EventKind::CompactionEnd {
                entry_id: "s".into(),
                input_bytes: 1000,
                output_bytes: 500,
                usage: Usage::default(),
                automatic: true,
            },
            EventKind::CompactionFailed {
                error: "failed".into(),
                automatic: false,
            },
            EventKind::ToolCallRecovered {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                state: Interruption::Started,
            },
        ];
        for event in &events {
            assert_eq!(serde_json::to_value(event).unwrap()["type"], event.kind());
        }
        let mut kinds: Vec<&str> = events.iter().map(EventKind::kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), 25, "every variant was checked: {kinds:?}");
    }

    #[test]
    fn a_message_start_names_its_role_as_the_session_file_does() {
        for (role, name) in [
            (Role::System, "system"),
            (Role::User, "user"),
            (Role::Assistant, "assistant"),
            (Role::ToolResult, "toolResult"),
        ] {
            let event = EventKind::MessageStart { role };
            assert_eq!(serde_json::to_value(&event).unwrap()["role"], name);
        }
    }

    #[test]
    fn recovered_calls_serialize_their_documented_states() {
        let states = [
            (Interruption::Started, "started"),
            (Interruption::StartUnknown, "start_unknown"),
            (Interruption::NotStarted, "not_started"),
            (Interruption::ReadOnly, "read_only"),
        ];
        for (state, name) in states {
            let event = EventKind::ToolCallRecovered {
                tool_call_id: "c".into(),
                tool_name: "bash".into(),
                state,
            };
            assert_eq!(
                serde_json::to_value(&event).unwrap(),
                json!({"type": "tool_call_recovered", "toolCallId": "c", "toolName": "bash", "state": name})
            );
        }
    }

    #[test]
    fn approval_results_and_request_kinds_serialize_their_documented_names() {
        let results = [
            (ApprovalResult::AllowOnce, "allow_once"),
            (ApprovalResult::AllowSession, "allow_session"),
            (ApprovalResult::Remembered, "remembered"),
            (ApprovalResult::Denied, "denied"),
            (ApprovalResult::TimedOut, "timed_out"),
            (ApprovalResult::Cancelled, "cancelled"),
        ];
        for (result, name) in results {
            assert_eq!(serde_json::to_value(result).unwrap(), name);
        }
        for (kind, name) in [(RequestKind::Task, "task"), (RequestKind::Summary, "summary")] {
            assert_eq!(serde_json::to_value(kind).unwrap(), name);
        }
    }

    #[test]
    fn a_hook_failure_names_the_hook_method_as_its_phase() {
        let event = EventKind::HookFailed {
            hook: "audit".into(),
            phase: HookPhase::AfterTool,
            error: "audit after_tool failed: full".into(),
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"type": "hook_failed", "hook": "audit", "phase": "after_tool", "error": "audit after_tool failed: full"})
        );
    }

    #[test]
    fn a_tool_decision_carries_the_decision_as_policies_give_it() {
        let decision = |decision| EventKind::ToolDecision {
            tool_call_id: "c".into(),
            tool_name: "bash".into(),
            decision,
        };
        assert_eq!(
            serde_json::to_value(decision(PolicyDecision::Allow)).unwrap(),
            json!({"type": "tool_decision", "toolCallId": "c", "toolName": "bash", "decision": "allow"})
        );
        assert_eq!(
            serde_json::to_value(decision(PolicyDecision::Ask("writes files".into()))).unwrap(),
            json!({"type": "tool_decision", "toolCallId": "c", "toolName": "bash", "decision": "ask", "reason": "writes files"})
        );
    }

    #[test]
    fn event_fields_are_camel_case() {
        // 以 JSON 读取事件的一方（例如转发事件的前端）读的是这些名字。
        let event = EventKind::ToolExecutionEnd {
            tool_call_id: "c".into(),
            tool_name: "bash".into(),
            is_error: true,
            duration_ms: Some(5),
            details: None,
            usage: None,
        };
        assert_eq!(
            serde_json::to_value(&event).unwrap(),
            json!({"type": "tool_execution_end", "toolCallId": "c", "toolName": "bash", "isError": true, "durationMs": 5})
        );
    }
}
