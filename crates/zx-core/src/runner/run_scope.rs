//! 一次运行的范围：它从运行器借来的东西与它自己的状态，以及它跨各次尝试用这些做的事。
//! 运行器为每次运行构建一个，每次尝试的循环都经由它记录：记录写入会话，与没有运行时一样；
//! 准备上下文时可能对其做摘要（pi: AgentSession 在 `message_end` 时写入）。

use anyhow::Context;
use tokio_util::sync::CancellationToken;

use super::compactor::CompactionPause;
use super::{RunAccounting, RunTimer, RunTrace, RunnerConfig, Start};
use crate::ai::{Message, StopReason};
use crate::events::{CustomMessageInfo, EventKind};
use crate::input::{PendingInput, Queue, QueuedId};
use crate::policy::ApprovalGate;
use crate::transcript::{ProjectedMessage, Transcript};

/// 会话无法记录条目时，给错误加的上下文说明。
pub(super) const PERSIST_FAILED: &str = "cannot persist session entry";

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

/// 一条消息从哪里来。默认是运行自己产生的：没有人发送它，它也没有排过队。
#[derive(Default)]
pub(super) struct Origin {
    /// 消息是人的输入时由谁发送；宿主没有写明时为 `None`。
    pub(super) actor: Option<String>,
    /// 消息来自队列时它在那里的身份：会话一记录它，它就离开队列。
    pub(super) queued: Option<QueuedId>,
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
        // 只记录此刻已有的：观察这些事件的钩子可能又追加条目，它们等下一步。
        for _ in 0..self.config.queues.pending_entries() {
            let Some(entry) = self.config.queues.take_entry() else {
                break;
            };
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
    pub(super) async fn append(&mut self, message: Message, origin: Origin) -> anyhow::Result<String> {
        self.trace.emit(EventKind::MessageStart { role: message.role() }).await;
        self.record(message, origin).await
    }

    /// 记录来自 `origin` 的 `message`，再报告它的结束。返回它的条目 ID。
    pub(super) async fn record(&mut self, message: Message, origin: Origin) -> anyhow::Result<String> {
        let Origin { actor, queued } = origin;
        // 报告消息的事件持有它，所以会话存一份副本。
        let entry_id = self
            .transcript
            .append_message_from(message.clone(), actor)
            .await
            .context(PERSIST_FAILED)?;
        self.recorded(message, entry_id.clone(), None, queued).await;
        Ok(entry_id)
    }

    /// 会话把 `message` 记录为条目 `entry_id` 之后：让它离开它排过的队列，再报告它的结束；
    /// 来自扩展的消息带着 `custom`。先离开队列，观察者才看到它：
    /// 在观察者运行期间被丢弃的运行，不会再次取走同一条输入。
    pub(super) async fn recorded(
        &self,
        message: Message,
        entry_id: String,
        custom: Option<CustomMessageInfo>,
        queued: Option<QueuedId>,
    ) {
        if let Some(id) = queued {
            self.config.queues.remove(id);
        }
        self.trace
            .emit(EventKind::MessageEnd {
                message,
                entry_id,
                custom,
            })
            .await;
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
        if matches!(start, Start::Continue) {
            // 模型重新回答，与重试时一样。先于恢复处理：否则恢复会为它从未运行的调用补写结果。
            while let Some(failed) = self.failed_answer() {
                self.omit_answer(&failed).await?;
            }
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

    /// 续跑开始时的输入，在 [`open`](Self::open) 略去末尾的失败回答之后得出；
    /// 没有需要模型回答的内容时返回错误。排队的输入留在队列中：
    /// 循环像在步骤之间那样取它，这样一条消息只在记录之后才被取走，
    /// 被停止的运行没有取走的仍在队列中。
    fn continuation(&self) -> Result<FirstInput, String> {
        let queues = &self.config.queues;
        let nothing = match self.last_message().map(|last| last.message) {
            None | Some(Message::System(_)) => "the conversation is empty",
            Some(Message::User(_) | Message::ToolResult(_)) => return Ok(FirstInput::Conversation),
            // 每一步都先取插话。
            Some(Message::Assistant(_)) if queues.has(Queue::Steering) => return Ok(FirstInput::Conversation),
            Some(Message::Assistant(_)) if queues.has(Queue::FollowUp) => return Ok(FirstInput::QueuedFollowUps),
            Some(Message::Assistant(_)) => "the conversation ends with a finished answer",
        };
        Err(format!("nothing to continue: {nothing}; send a prompt instead"))
    }

    /// 对话末尾失败或被取消的回答（如果有），按它的条目。
    fn failed_answer(&self) -> Option<String> {
        let last = self.last_message()?;
        let failed = matches!(&last.message, Message::Assistant(answer)
            if matches!(answer.stop_reason, StopReason::Error | StopReason::Aborted));
        failed.then_some(last.entry_id)
    }

    /// 模型读到的对话中最后一条不是 system 的消息。
    fn last_message(&self) -> Option<ProjectedMessage> {
        let projection = self.transcript.projection();
        projection
            .into_iter()
            .rfind(|item| !matches!(item.message, Message::System(_)))
    }
}
