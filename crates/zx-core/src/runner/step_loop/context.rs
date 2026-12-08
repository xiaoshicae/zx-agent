//! 上下文的更新，以及它们在会话中的有序记录。

use anyhow::{Context, Result, anyhow};

use super::{Halt, StepLoop};
use crate::ai::{Message, Role, UserMessage, UserMessageKind};
use crate::events::{CustomMessageInfo, EventKind};
use crate::hooks::{ContextEdit, out_of_bounds};
use crate::input::{Input, Queue, QueueMode};
use crate::runner::run_scope::PERSIST_FAILED;
use crate::transcript::{CustomMessage, Entry};

impl StepLoop<'_> {
    /// 记录一条完成的消息（它的开始已由流报告），然后报告它的结束。返回它的条目 ID。
    pub(super) async fn record_finished_message(&mut self, message: Message) -> Result<String, Halt> {
        // 报告消息的事件持有它，所以会话存一份副本。
        let id = self
            .scope
            .transcript
            .append_message(message.clone())
            .await
            .context(PERSIST_FAILED)
            .map_err(Halt::Unrecorded)?;
        self.emit(EventKind::MessageEnd {
            message,
            entry_id: id.clone(),
            custom: None,
        })
        .await;
        Ok(id)
    }

    /// 追加一条整条到达的消息：报告它的开始，记录它，再报告它的结束。
    pub(super) async fn append(&mut self, message: Message) -> Result<String, Halt> {
        self.scope
            .append_from(message, None, None)
            .await
            .map_err(Halt::Unrecorded)
    }

    /// 追加一条来自扩展的消息（pi: `custom` 消息）：记录为 `custom_message` 条目，不经过输入钩子，
    /// 模型把它看作用户消息。来自队列的消息（`queued`：队列，以及它在队列中的样子）
    /// 在记录之后离开队列。
    async fn record_custom_message(
        &mut self,
        message: CustomMessage,
        queued: Option<(Queue, Input)>,
    ) -> Result<(), Halt> {
        self.emit(EventKind::MessageStart { role: Role::User }).await;
        let transcript = &mut *self.scope.transcript;
        let id = transcript
            .append_custom_message(message.clone())
            .await
            .context(PERSIST_FAILED)
            .map_err(Halt::Unrecorded)?;
        let projected = match transcript.get(&id) {
            Some(Entry::CustomMessage(entry)) => entry.projected(),
            _ => return Err(Halt::Unrecorded(anyhow!("custom message {id} was not recorded"))),
        };
        if let Some((queue, original)) = queued {
            self.scope.config.queues.remove_front(queue, &original);
        }
        self.emit(EventKind::MessageEnd {
            message: projected,
            entry_id: id,
            custom: Some(CustomMessageInfo {
                custom_type: message.custom_type.into(),
                display: message.display,
                details: message.details,
            }),
        })
        .await;
        Ok(())
    }

    /// 记录 `edits`，即上下文钩子的计划，它基于一个消息为条目 `target_ids` 的上下文制定。
    /// 索引指的是计划中更早的修正之后那个上下文里的消息，一旦某个修正让某份摘要失效，
    /// 会话的投影可能不再显示它：所以目标跟随计划，计划追加的消息在记录之后加入目标。
    /// 链已把计划应用到同一上下文的副本上，所以每个索引都在范围内。
    pub(super) async fn record_plan(
        &mut self,
        mut target_ids: Vec<String>,
        edits: Vec<ContextEdit>,
    ) -> Result<(), Halt> {
        let missing = |index: usize| Halt::Failed(out_of_bounds(index));
        for edit in edits {
            match edit {
                ContextEdit::Append { message } => target_ids.push(self.append(message).await?),
                ContextEdit::ReplaceText { index, text } => {
                    let target_id = target_ids.get(index).ok_or_else(|| missing(index))?;
                    self.edit_entry(target_id, index, Some(text)).await?;
                }
                ContextEdit::Omit { index } => {
                    if index >= target_ids.len() {
                        return Err(missing(index));
                    }
                    let target_id = target_ids.remove(index);
                    self.edit_entry(&target_id, index, None).await?;
                }
            }
        }
        Ok(())
    }

    /// 记录对条目 `target_id` 的修正，位于修正所基于的上下文的 `index` 处：
    /// 把它的文本替换为 `replacement`，或者为 `None` 时省略这条消息。
    async fn edit_entry(&mut self, target_id: &str, index: usize, replacement: Option<String>) -> Result<(), Halt> {
        let edit_id = self
            .scope
            .transcript
            .append_context_edit(target_id, replacement.clone())
            .await
            .context("cannot persist context edit")
            .map_err(Halt::Unrecorded)?;
        self.emit(EventKind::ContextEdited {
            index,
            replacement,
            entry_id: edit_id,
        })
        .await;
        Ok(())
    }

    /// 让用户输入经过输入钩子，再记录它；宿主写明了发送者时带上 `actor`。原文保留以供审计：
    /// 改写或拒绝记录为它之后的一次修正。被取消的钩子什么也没决定，所以什么都不记录。
    /// 来自队列的输入（`queued`：队列，以及它在队列中的样子）只在记录之后才离开队列，
    /// 所以被取消或丢弃的运行会把它留给下一次运行。
    ///
    /// 从一条提示起，钩子与策略得知运行回应的是 `actor`。
    pub(super) async fn record_user_input(
        &mut self,
        message: Message,
        actor: Option<String>,
        queued: Option<(Queue, Input)>,
    ) -> Result<(), Halt> {
        let Message::User(UserMessage {
            content,
            kind: UserMessageKind::Prompt,
            ..
        }) = &message
        else {
            return self.append(message).await.map(drop);
        };
        self.scope.target.trace.set_actor(actor.as_deref());
        let text = content.clone();
        let transformed = match self
            .scope
            .config
            .hooks
            .on_input(text.clone(), &self.scope.target.trace.hook_context())
            .await
        {
            Err(error) if error.is_cancelled() => {
                return Err(self.hook_failed(error).await);
            }
            transformed => transformed,
        };
        let id = self
            .scope
            .append_from(message, actor, queued)
            .await
            .map_err(Halt::Unrecorded)?;
        // 输入现在是投影的最后一条消息。
        let index = self.scope.transcript.messages().len() - 1;
        match transformed {
            Ok(replacement) if replacement != text => self.edit_entry(&id, index, Some(replacement)).await,
            Ok(_) => Ok(()),
            Err(error) => {
                // 被拒绝的输入留在审计记录中，但在请求中省略。
                self.edit_entry(&id, index, None).await?;
                Err(self.hook_failed(error).await)
            }
        }
    }

    /// 记录任一种排队的消息：
    /// 见 [`StepLoop::record_user_input`] 与 [`StepLoop::record_custom_message`]。
    pub(super) async fn record_input(&mut self, message: Input, queue: Option<Queue>) -> Result<(), Halt> {
        let queued = queue.map(|queue| (queue, message.clone()));
        match message {
            Input::User { text, images, actor } => {
                self.record_user_input(Message::user_with_images(text, images), actor, queued)
                    .await
            }
            Input::Custom(message) => self.record_custom_message(message, queued).await,
        }
    }

    /// 按顺序清空一个队列，在一次一条模式下只取最早的一条；输入只在记录之后才移除各项。
    pub(super) async fn drain_queue(&mut self, queue: Queue) -> Result<(), Halt> {
        let mode = self.scope.config.queues.mode();
        while let Some(message) = self.scope.config.queues.front(queue) {
            self.record_input(message, Some(queue)).await?;
            if mode == QueueMode::OneAtATime {
                break;
            }
        }
        Ok(())
    }
}
