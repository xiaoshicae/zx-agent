//! 循环周围有序、有界的扩展点。钩子负责观察与变换；只有策略决定工具调用能否运行，所以任何钩子，
//! 无论失败与否，都不会让调用得以运行。
//!
//! - `chain`：[`HookChain`]，按层级顺序运行已注册的钩子，每次调用受它的超时与运行的取消约束

mod chain;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub use self::chain::HookChain;
use crate::ai::{AssistantMessage, Message, Reasoning, ToolCall, UserMessageKind};
use crate::events::{Event, EventKind, HookPhase};
use crate::guard::{CancelSignal, Stopped};
use crate::input::InputQueues;
use crate::tools::{ActiveTools, ToolOutput};
use crate::transcript::{context_edit_refusal, replace_text};

/// 每次钩子调用的默认时间界限。
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// 回调的错误以文本给出；链会加上钩子、阶段与失败种类。
pub type HookResult<T> = Result<T, String>;

/// 每次钩子调用知道的、关于它所属运行的信息。字段只会增加，所以这个结构体是 `#[non_exhaustive]`：
/// 读取它的字段，在 crate 外用 [`HookContext::new`] 构造。在 JSON 中略去取消信号、队列与工具集。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct HookContext {
    /// 运行所属会话的 ID。
    pub session_id: String,
    /// 运行：一次提示或一次手动摘要，与事件中的 `runId` 相同。
    pub run_id: String,
    /// 工具的工作目录。
    pub cwd: PathBuf,
    /// 会话的标签：宿主在创建会话时对它的说明，例如它的租户或所属的聊天。没有标签时不写入 JSON。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    /// 运行正在回应的输入由谁发送：
    /// 会话最近一条提示的发送者（[`Input::User`](crate::input::Input::User)）；宿主没有写明发送者，
    /// 以及 `finish_step` 钩子要求了后续消息（没有人发送）之后，为 `None`。
    /// 在 `on_input` 中是那条输入的发送者。没有时不写入 JSON。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// 运行被取消时置位；此时链不再等待钩子。
    #[serde(skip)]
    pub cancel: CancelSignal,
    /// 运行的队列：钩子用 `steer` 或 `follow_up` 给模型发消息（pi: `sendMessage`），
    /// 用 `append_custom_entry` 记录状态（pi: `appendEntry`）。
    /// 在用 [`HookContext::new`] 构造的上下文中，它们不属于任何循环。
    #[serde(skip)]
    pub queues: Arc<InputQueues>,
    /// 下一次请求提供的工具（pi: `setActiveTools`），与运行共享。
    #[serde(skip)]
    pub active_tools: Arc<ActiveTools>,
}

impl HookContext {
    /// 会话 `session_id` 的一次新运行的上下文：带新的 ID，随 `cancel` 取消，有自己的队列与工具集，
    /// 没有标签，也没有发送者。
    pub fn new(session_id: String, cwd: PathBuf, cancel: CancellationToken) -> Self {
        Self {
            session_id,
            run_id: uuid::Uuid::new_v4().to_string(),
            cwd,
            labels: BTreeMap::new(),
            actor: None,
            cancel: CancelSignal::new(cancel),
            queues: Arc::default(),
            active_tools: Arc::default(),
        }
    }
}

/// 便于审计的修改，按顺序应用到当前投影上。
///
/// 索引指的是应用了前面修正之后的投影。system 消息不能追加、修改或省略：系统提示词来自配置，
/// 配置里没有的段落会在下一次尝试开始时再次被去掉。替换助手文本时不能抹掉工具调用。
/// 上下文摘要（`UserMessageKind::Summary`）由会话构建，所以既不能修改、省略，也不能追加；
/// 修改它的某个来源会让这份摘要失效。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "edit", rename_all = "snake_case", rename_all_fields = "camelCase")]
#[expect(
    clippy::large_enum_variant,
    reason = "an appended message is carried whole; a plan holds a few edits, and boxing the message would change the hook interface"
)]
pub enum ContextEdit {
    Append { message: Message },
    ReplaceText { index: usize, text: String },
    Omit { index: usize },
}

impl ContextEdit {
    /// 把修正应用到 `messages`，或说明为什么拒绝。链用这种方式把整份计划应用到上下文的副本上，
    /// 然后才记录其中的任何修正。
    pub(crate) fn apply(&self, messages: &mut Vec<Message>) -> Result<(), String> {
        match self {
            Self::Append { message } => {
                if matches!(message, Message::System(_)) {
                    return Err("the system prompt comes from the configuration, so hooks cannot add \
                                system messages; add other context instead"
                        .into());
                }
                if message.user_kind() == Some(UserMessageKind::Summary) {
                    return Err("only the session creates context summaries".into());
                }
                messages.push(message.clone());
            }
            Self::ReplaceText { index, text } => replace_text(editable(messages, *index, Some(text))?, text),
            Self::Omit { index } => {
                editable(messages, *index, None)?;
                messages.remove(*index);
            }
        }
        Ok(())
    }
}

/// 位于 `index` 的消息，前提是修正可以把它改成 `replacement`（为 `None` 时省略它）：它存在，
/// 不是摘要（摘要只由会话构建），并且会话接受对它的修正（[`context_edit_refusal`]）。
fn editable<'m>(
    messages: &'m mut [Message],
    index: usize,
    replacement: Option<&str>,
) -> Result<&'m mut Message, String> {
    let message = messages.get_mut(index).ok_or_else(|| out_of_bounds(index))?;
    if message.user_kind() == Some(UserMessageKind::Summary) {
        return Err("a context summary cannot be edited or omitted; edit its source messages instead".into());
    }
    match context_edit_refusal(message, replacement) {
        Some(reason) => Err(format!("context message {index} {reason}")),
        None => Ok(message),
    }
}

/// 为什么不能修正上下文中 `index` 处的消息：上下文中没有这条消息。
pub(crate) fn out_of_bounds(index: usize) -> String {
    format!("context index {index} is out of bounds")
}

/// [`Hook::prepare_request`] 可以修改的一次任务请求的设置：模型（provider 不变）与推理强度。
/// 上下文不在其中：模型看到的始终是会话投影。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestSettings {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

/// [`Hook::prepare_request`] 看到的、即将发送的请求。
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestPlan<'a> {
    /// 请求发送的上下文，与会话中记录的一致。
    pub messages: &'a [Message],
    pub step: u32,
    /// 到目前为止的设置：配置的设置，经前面的钩子修改。
    pub settings: &'a RequestSettings,
}

/// 没有结束钩子另作决定时，循环在一步之后做什么。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepDisposition {
    /// 接着还有一步：工具结果等待模型，或有排队的输入。
    Continue,
    /// 尝试结束：响应没有调用工具，也没有排队的输入。
    Stop,
    /// 尝试结束，因为响应的每个调用都要求结束（[`ToolOutput::terminate`]），且没有排队的输入。
    Terminated,
}

/// 一次成功的模型步骤，在处理完它的工具结果之后，按 [`Hook::finish_step`] 看到的样子。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishedStep<'a> {
    pub response: &'a AssistantMessage,
    pub messages: &'a [Message],
    pub step: u32,
    /// 这次运行中已经安排的回答续写次数。
    pub answer_continuations: u32,
    /// 运行还能发出的模型请求数；`None` 表示不限。需要一个预算已不允许的请求的决定，
    /// 会让运行以超出该预算结束。
    pub remaining_model_requests: Option<u32>,
    pub disposition: StepDisposition,
}

/// 结束钩子在一步之后要求什么；[`Hook::finish_step`] 说明了多个钩子的决定怎样合并。
/// 钩子运行期间排队的输入优先于 `ContinueAnswer` 与 `FollowUp`；
/// 预算不再给它们所需的请求留出余量时，这两者改为结束尝试。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", content = "text", rename_all = "snake_case")]
pub enum StepDecision {
    /// 交给循环，按这一步的 [`StepDisposition`] 去做。
    Default,
    /// 立即结束尝试，即使有工具结果在等待模型。排队的输入留给下一次运行。
    Stop,
    /// 续写同一个回答，以这段文本作为下一条输入；最终报告会拼接相邻的回答片段。
    /// 只在循环本会停止时（[`StepDisposition::Stop`]）生效。
    ContinueAnswer(String),
    /// 请求一个新回答，以这段文本作为下一条输入，不与之前的回答拼接。
    /// 除非本来就还有下一步（[`StepDisposition::Continue`]），否则生效。
    FollowUp(String),
}

/// 钩子在其他钩子之间的位置。每个钩子方法都按这个顺序运行各层级；同一层级内，钩子按注册顺序运行。
/// 钩子用 [`Hook::stage`] 声明自己的层级，所以无论宿主怎样注册，下面的保证都成立。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HookStage {
    /// 没有声明其他层级的所有钩子。
    Default,
    /// 在默认层级的所有钩子修改过工具输出之后，从中去掉已知的密钥。
    Redaction,
    /// 在脱敏之后，保存过长的工具输出。
    Storage,
}

/// 扩展在循环的扩展点上运行的回调。每个方法都有什么也不做的默认实现，所以实现者只需覆盖用到的。
///
/// 钩子在等待时必须让出执行权：阻塞的工作会让协作式超时失效。钩子先按层级、再按注册顺序运行。
/// 非观察者的回调受配置的超时与取消约束；观察者的失败作为诊断报告。
///
/// # 示例
///
/// 记录每个工具调用、并在模型读取之前遮掉工具输出中一个内部主机名的钩子：
///
/// ```
/// use std::sync::Arc;
///
/// use async_trait::async_trait;
/// use zx_ai::ToolCall;
/// use zx_core::AgentConfig;
/// use zx_core::events::{Event, EventKind};
/// use zx_core::hooks::{Hook, HookContext, HookResult};
/// use zx_core::tools::ToolOutput;
///
/// struct Audit;
///
/// #[async_trait]
/// impl Hook for Audit {
///     async fn on_event(&self, event: &Event, ctx: &HookContext) -> HookResult<()> {
///         if let EventKind::ToolExecutionStart { tool_name, .. } = &event.event {
///             eprintln!("session {}: {tool_name}", ctx.session_id);
///         }
///         Ok(())
///     }
///
///     async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
///         let content = output.content.replace("db.internal", "[database host]");
///         Ok(ToolOutput { content, ..output })
///     }
/// }
///
/// // 为单个会话保存状态的钩子改由 `SessionSetup` 提供。
/// fn add_to(config: &mut AgentConfig) {
///     config.hooks.push("audit", Arc::new(Audit));
/// }
/// ```
#[async_trait]
pub trait Hook: Send + Sync {
    /// 在提示文本进入模型上下文之前变换它。变换按顺序串联。原文会被记录，改写则记录为对它的修正。
    /// 失败会拒绝这条输入并停止尝试；取消时不记录输入。
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        Ok(text)
    }

    /// 在任务请求之前提出有序的修正。每个钩子看到前面的修正；完整的计划在应用之前先校验。
    /// 修正会被记录，并改变会话的投影。这一步的准备工作摘要了上下文时，会在同一次请求之前再次调用：
    /// 每次调用都追加一条消息的钩子，每次都会追加。失败会在请求之前停止尝试。
    async fn transform_context(&self, _messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        Ok(Vec::new())
    }

    /// 修改下一次任务请求的模型或推理强度（[`RequestSettings`]），例如简单的步骤用更便宜的模型。
    /// 返回 `None` 保持设置不变。修改按钩子顺序串联，只对这一次请求有效；
    /// 请求审计记录每次请求所用的设置。模型为空与失败都会在请求之前停止尝试；
    /// 摘要请求不调用这个钩子。
    async fn prepare_request(
        &self,
        _plan: &RequestPlan<'_>,
        _ctx: &HookContext,
    ) -> HookResult<Option<RequestSettings>> {
        Ok(None)
    }

    /// 在工具结果交付与记录之前变换它。结果按钩子顺序串联，包括被阻止的调用的结果。
    /// 失败会扣下原始输出，并产生一个错误结果；它无法撤销已经运行的工具的效果。
    /// 运行的取消使调用没能开始或被中断时不调用：这时结果是内核自己的说明。
    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        Ok(output)
    }

    /// 决定成功的任务响应之后怎么做，在工具结果与 `StepEnd` 之后调用。停止优先；
    /// 否则第一个非默认的决定生效。失败会停止尝试。步骤开始时没有对应的决定钩子；
    /// 在 `on_event` 中观察 `StepStart`。
    async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        Ok(StepDecision::Default)
    }

    /// 只读地观察这个钩子 [`observes`](Hook::observes) 的事件，时机是事件报告的内容已经记录、
    /// 事件已排入运行读取方的队列之后。钩子的失败本身也是一个事件 `hook_failed`，钩子同样会观察它；
    /// 观察这个事件时的失败不再报告。
    ///
    /// 每次调用都要等它完成，运行才继续，按层级与注册顺序。工具并行运行时，它们的事件同时到达，
    /// 所以同一个钩子的调用可能重叠，并且不按 `seq` 顺序完成。运行被取消后，
    /// 仍未完成的调用会被停止，所以观察者可能错过剩下的事件，包括 `run_end`。
    /// 需要按顺序拿到每个事件的导出器，从 [`Run`](crate::session::Run) 读取。
    async fn on_event(&self, _event: &Event, _ctx: &HookContext) -> HookResult<()> {
        Ok(())
    }

    /// `on_event` 是否接收 `event`。每次 `on_event` 调用都要等待完成，
    /// 所以默认跳过频繁的流式增量（`message_update`）；要看到它们就覆盖这个方法。
    /// 这里 panic 算作不观察这个事件，并报告为钩子失败。
    fn observes(&self, event: &EventKind) -> bool {
        !matches!(event, EventKind::MessageUpdate { .. })
    }

    /// 这个钩子所在的层级。只有 zx-app 的 `builtin` 中的密钥脱敏与输出存储声明了
    /// [`HookStage::Default`] 之外的层级。
    fn stage(&self) -> HookStage {
        HookStage::Default
    }
}

/// 一个回调怎样失败。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum HookFailure {
    /// 回调返回了这个错误。
    #[error("failed: {0}")]
    Rejected(String),
    /// 回调没有给出值：它超时或 panic 了，或者它运行期间运行被取消。
    #[error("{0}")]
    Stopped(Stopped),
}

/// 一个回调的失败，链在 `hook_failed` 事件中这样报告。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{hook} {phase} {failure}")]
pub(crate) struct HookError {
    pub(crate) hook: String,
    pub(crate) phase: HookPhase,
    pub(crate) failure: HookFailure,
}

impl HookError {
    /// 回调是否因为运行被取消而没有给出值。这是正常的停止：它结束了钩子被要求做的事，
    /// 没有人把它报告为钩子的失败。
    pub(crate) fn is_cancelled(&self) -> bool {
        self.failure == HookFailure::Stopped(Stopped::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ai::{ContentBlock, SectionChange, StopReason, SystemMessage, UserMessage};

    #[test]
    fn context_edits_preserve_system_history_and_tool_calls() {
        let system = Message::System(SystemMessage {
            sections: vec![SectionChange {
                name: "preamble".into(),
                content: Some("system".into()),
            }],
            timestamp: 0,
        });
        let mut messages = vec![system];
        assert!(ContextEdit::Omit { index: 0 }.apply(&mut messages).is_err());
        assert!(
            ContextEdit::ReplaceText {
                index: 0,
                text: "changed".into()
            }
            .apply(&mut messages)
            .is_err()
        );
        assert!(ContextEdit::Omit { index: 1 }.apply(&mut messages).is_err());
        let response = AssistantMessage::new(
            "p",
            "m",
            StopReason::ToolUse,
            vec![ContentBlock::ToolCall(ToolCall {
                id: "c".into(),
                name: "echo".into(),
                arguments: json!({}),
                arguments_error: None,
            })],
        );
        messages.push(Message::Assistant(response));
        assert!(
            ContextEdit::ReplaceText {
                index: 1,
                text: "changed".into()
            }
            .apply(&mut messages)
            .is_err()
        );
    }

    #[test]
    fn context_summaries_cannot_be_edited_omitted_or_appended() {
        let summary = Message::User(UserMessage {
            content: "<context_summary></context_summary>".into(),
            images: Vec::new(),
            timestamp: 0,
            kind: UserMessageKind::Summary,
        });
        let mut messages = vec![summary.clone(), Message::user("kept")];
        for edit in [
            ContextEdit::ReplaceText {
                index: 0,
                text: "changed".into(),
            },
            ContextEdit::Omit { index: 0 },
            ContextEdit::Append { message: summary },
        ] {
            let error = edit.apply(&mut messages).unwrap_err();
            assert!(error.contains("summar"), "{error}");
        }
        assert_eq!(messages.len(), 2, "rejected edits leave the projection unchanged");
        assert!(ContextEdit::Omit { index: 1 }.apply(&mut messages).is_ok());
    }
}
