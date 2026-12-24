//! 一次运行的范围：它从运行器借来的东西与它自己的状态，以及它跨各次尝试用这些做的事。
//! 运行器为每次运行构建一个，每次尝试的循环都经由它记录：记录写入会话，与没有运行时一样；
//! 准备上下文时可能对其做摘要（pi: AgentSession 在 `message_end` 时写入）。

use anyhow::Context;
use tokio_util::sync::CancellationToken;

use super::accounting::check_priced;
use super::{Ending, RunAccounting, RunTimer, RunTrace, RunnerConfig, Start};
use crate::ai::{Message, StopReason};
use crate::compaction::{self, Compacted, Compactor, End, Initiative, SummaryReply};
use crate::events::EventKind;
use crate::input::{Input, PendingInput, Queue};
use crate::policy::ApprovalGate;
use crate::transcript::Transcript;

/// 会话无法记录条目时，给错误加的上下文说明。
pub(super) const PERSIST_FAILED: &str = "cannot persist session entry";

/// 运行怎样结束：按最后一次尝试的结束方式，或因某个原因失败。
pub(super) enum RunStop {
    /// 最后一次尝试这样结束，本身就说明了原因。
    Ended(Ending),
    /// 运行因为这个原因失败。
    Failed(String),
}

/// 一次尝试以什么开始。
pub(super) enum FirstInput {
    /// 运行开始时的消息，在第一次请求之前记录；记录之后它的占位结束。
    Message(PendingInput),
    /// 没有新内容：尝试按对话现在的样子回答，与重试一样。
    Conversation,
    /// 队列中等待的后续消息，像在步骤之间那样取出：每次取队列所说的条数，
    /// 且每条只在会话记录它之后才取走。
    QueuedFollowUps,
}

/// 模型读到的对话中最后一条不是 system 的消息。
enum LastMessage {
    /// 没有：对话为空，或只有 system 消息。
    Nothing,
    /// 提示、消息或工具结果，等待模型回答。
    Unanswered,
    /// 失败或被取消的回答，按它的条目。
    Failed(String),
    /// 完成的回答。
    Answered,
}

/// 请求之前的自动摘要为什么暂停：一次付费的摘要请求失败了，每次提示都重复它，
/// 就会为同样的失败一再付费。上下文再增长一段之后（[`compaction::Config::retry_tokens_for`]），
/// 它会再试一次。一次成功的摘要（包括手动摘要）或换模型会恢复它；
/// 从被模型以过长为由拒绝的上下文中恢复时不等它（`after_failure`）。运行器持有它，
/// 所以暂停比一次提示活得久，也比 future 被丢弃的运行活得久。暂停期间，
/// 它保存自动摘要改为等待的触发点（估算的 token 数），以代替原本的触发点。
#[derive(Default)]
pub(super) struct CompactionPause(Option<u64>);

impl CompactionPause {
    /// 暂停期间自动摘要等待的触发点。
    pub(super) fn resume_above(&self) -> Option<u64> {
        self.0
    }

    pub(super) fn clear(&mut self) {
        self.0 = None;
    }

    /// 在摘要请求得到了回答的失败之后暂停（再问一次就要再付一次费），
    /// 直到上下文超过 `resume_above()`；成功之后恢复。其他结束方式不改变什么：
    /// 没得到回答的请求下次可能成功。
    fn note(&mut self, compacted: &Compacted, resume_above: impl FnOnce() -> Option<u64>) {
        let answered = compacted.reply == SummaryReply::Answered;
        match &compacted.end {
            End::Completed { .. } => self.clear(),
            End::Failed(_) | End::Unrecorded(_) if answered => self.0 = resume_above(),
            End::Failed(_) | End::Unrecorded(_) | End::Noop | End::Cancelled(_) => {}
        }
    }
}

/// 暂停的自动摘要等待的触发点，按 `transcript` 现在的上下文与 `config` 所请求的模型计算。
fn resume_above(transcript: &Transcript, config: &RunnerConfig) -> Option<u64> {
    // 度量失败不会启动摘要：它无法度量的上下文，
    // 会让下一次自动摘要的运行在检查触发点之前就停止（`prepare_context`）。
    let now = compaction::context_tokens(transcript).ok()?;
    config.compaction.retry_tokens_for(&config.models, &config.model, now)
}

/// 一次运行用到的一切：它从运行器借来的东西（会话、配置、审批的关口与暂停状态），
/// 以及它自己的追踪、花费与起点。每次尝试的循环与 `compactor` 都经由它工作。
pub(super) struct RunScope<'a> {
    pub(super) transcript: &'a mut Transcript,
    pub(super) config: &'a RunnerConfig,
    pub(super) approvals: &'a ApprovalGate,
    pub(super) pause: &'a mut CompactionPause,
    pub(super) trace: RunTrace<'a>,
    pub(super) accounting: RunAccounting,
    /// 运行的时间上限；没有上限的运行与手动摘要没有。
    pub(super) timer: Option<RunTimer>,
    /// 运行开始时会话有多少条目：之后的都属于这次运行。
    pub(super) run_start: usize,
    /// 已经从上下文溢出中恢复过一次。
    pub(super) overflow_recovered: bool,
}

impl RunScope<'_> {
    /// 运行的取消。
    pub(super) fn cancel(&self) -> &CancellationToken {
        self.trace.cancel()
    }

    /// 运行是否已被取消。
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel().is_cancelled()
    }

    /// 记录扩展自上一步以来排队的自定义条目（pi: `appendEntry`），
    /// 每条都以 `custom_entry` 事件发布。错误表示会话无法记录其中一条。
    pub(super) async fn record_pending_entries(&mut self) -> anyhow::Result<()> {
        for entry in self.config.queues.take_entries() {
            // 记录保存一份类型，发布它的事件保存另一份。
            let entry_id = self
                .transcript
                .append_custom_entry(entry.custom_type.clone(), entry.data)
                .await
                .context(PERSIST_FAILED)?;
            self.trace
                .emit(EventKind::CustomEntry {
                    entry_id,
                    custom_type: entry.custom_type.into(),
                })
                .await;
        }
        Ok(())
    }

    /// 追加一条整条到达的 `message`：报告它的开始，再像 [`record`](Self::record) 那样记录它并报告它的结束。
    pub(super) async fn append_from(
        &mut self,
        message: Message,
        actor: Option<String>,
        queued: Option<(Queue, Input)>,
    ) -> anyhow::Result<String> {
        self.trace.emit(EventKind::MessageStart { role: message.role() }).await;
        self.record(message, actor, queued).await
    }

    /// 记录 `message`，再报告它的结束：它是人的输入时由 `actor` 发送；`queued` 指明某个队列时，
    /// 它就是该队列队首的那条消息，与队列中保存的一样。
    /// 它一记录就离开队列，早于观察者看到它：在观察者运行期间被丢弃的运行，不会再次取走同一条输入。
    /// 返回它的条目 ID。
    pub(super) async fn record(
        &mut self,
        message: Message,
        actor: Option<String>,
        queued: Option<(Queue, Input)>,
    ) -> anyhow::Result<String> {
        // 报告消息的事件持有它，所以会话存一份副本。
        let entry_id = self
            .transcript
            .append_message_from(message.clone(), actor)
            .await
            .context(PERSIST_FAILED)?;
        if let Some((queue, original)) = queued {
            self.config.queues.remove_front(queue, &original);
        }
        self.trace
            .emit(EventKind::MessageEnd {
                message,
                entry_id: entry_id.clone(),
                custom: None,
            })
            .await;
        Ok(entry_id)
    }

    /// 开启运行：发布它，为中断的运行留下的、没有结果的每个调用记录结果，并找到运行开始时的输入。
    /// 错误说明运行为什么无法开始。
    pub(super) async fn open(&mut self, start: Start) -> Result<FirstInput, String> {
        let config = self.config;
        self.trace
            .emit(EventKind::RunStart {
                model: config.model.clone(),
                provider: config.provider.name().into(),
            })
            .await;
        // 续跑丢弃的失败回答先于恢复处理：否则恢复会为它从未运行的调用补写结果。
        if matches!(start, Start::Continue) {
            self.omit_failed_answer().await?;
        }
        // 在任何系统提示词变化或输入之前进行，这样结果紧跟在它们的调用之后。
        self.recover_interrupted_calls()
            .await
            .map_err(|error| format!("{error:#}"))?;
        match start {
            Start::Message(message) => Ok(FirstInput::Message(message)),
            Start::Continue => self.continuation(),
        }
    }

    /// 以 `initiative` 发起摘要，摘要旧的前缀；暂停状态随结束方式变化。以 `Completed` 结束时，
    /// 会话的投影就是新的上下文。由运行的模型来做、但缺少费用预算所需价格的摘要，
    /// 会在记录或请求任何东西之前失败。
    pub(super) async fn compact(&mut self, initiative: Initiative) -> Compacted {
        // 只有宿主没有摘要器时，内核才请求模型。
        if self.config.summarizer.is_none()
            && let Err(error) = check_priced(&self.config.models, &self.config.model, self.config.limits.cost_budget)
        {
            return Compacted::without_request(0, End::Failed(error));
        }
        let compactor = Compactor {
            transcript: &mut *self.transcript,
            provider: self.config.provider.as_ref(),
            model: &self.config.model,
            models: &self.config.models,
            summarizer: self.config.summarizer.as_deref(),
            compaction: &self.config.compaction,
            events: &self.trace,
            // 用字段，不用 `cancel()`：上面的会话记录正被可变借用。
            cancel: self.trace.cancel(),
            initiative,
            // 手动摘要不在任何尝试之内，算作第一次。
            attempt: self.accounting.attempts.max(1),
        };
        let compacted = compactor.run().await;
        let (transcript, config) = (&*self.transcript, self.config);
        self.pause.note(&compacted, || resume_above(transcript, config));
        compacted
    }

    /// 用上下文修正省略对话末尾失败或被取消的回答，与重试时一样：模型重新回答。
    async fn omit_failed_answer(&mut self) -> Result<(), String> {
        match self.last_message() {
            LastMessage::Failed(failed) => self.omit_answer(&failed).await,
            LastMessage::Nothing | LastMessage::Unanswered | LastMessage::Answered => Ok(()),
        }
    }

    /// 续跑开始时的输入，在 [`omit_failed_answer`](Self::omit_failed_answer)
    /// 略去末尾的失败回答之后得出；没有需要模型回答的内容时返回错误。排队的输入留在队列中：
    /// 循环像在步骤之间那样取它，这样一条消息只在记录之后才被取走，
    /// 被停止的运行没有取走的仍在队列中。
    fn continuation(&self) -> Result<FirstInput, String> {
        match self.last_message() {
            LastMessage::Nothing => Err("nothing to continue: the conversation is empty; send a prompt instead".into()),
            LastMessage::Unanswered => Ok(FirstInput::Conversation),
            // 末尾的失败回答已经略去：这里再有一个就是连续第二个，而没有运行会留下这种情况。
            LastMessage::Failed(_) => {
                Err("nothing to continue: the conversation ends with a failed answer; send a prompt instead".into())
            }
            LastMessage::Answered => {
                let queues = &self.config.queues;
                if queues.has(Queue::Steering) {
                    // 每一步都先取插话。
                    Ok(FirstInput::Conversation)
                } else if queues.has(Queue::FollowUp) {
                    Ok(FirstInput::QueuedFollowUps)
                } else {
                    Err(
                        "nothing to continue: the conversation ends with a finished answer; send a prompt instead"
                            .into(),
                    )
                }
            }
        }
    }

    /// 模型读到的对话以什么结尾：它最后一条不是 system 的消息。
    fn last_message(&self) -> LastMessage {
        self.transcript
            .projection()
            .iter()
            .rev()
            .find_map(|item| match &item.message {
                Message::System(_) => None,
                Message::User(_) | Message::ToolResult(_) => Some(LastMessage::Unanswered),
                Message::Assistant(answer) if matches!(answer.stop_reason, StopReason::Error | StopReason::Aborted) => {
                    Some(LastMessage::Failed(item.entry_id.clone()))
                }
                Message::Assistant(_) => Some(LastMessage::Answered),
            })
            .unwrap_or(LastMessage::Nothing)
    }

    /// 由运行发起摘要，在请求之前或为了从上下文溢出中恢复，把摘要的请求与用量计入运行的花费。
    pub(super) async fn compact_for_run(&mut self) -> Compacted {
        let compacted = self.compact(Initiative::Automatic).await;
        self.accounting
            .count_requests(compacted.reply.requests(), &compacted.usage);
        compacted
    }
}
