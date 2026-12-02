//! Context updates and their ordered session records.

use anyhow::{Context, Result, anyhow};

use super::{Halt, StepLoop};
use crate::ai::{Message, Role, UserMessage, UserMessageKind};
use crate::events::{CustomMessageInfo, EventKind};
use crate::guard::Stopped;
use crate::hooks::{ContextEdit, HookFailure, out_of_bounds};
use crate::input::{Input, Queue, QueueMode};
use crate::runner::run_scope::PERSIST_FAILED;
use crate::transcript::{CustomMessage, Entry};

impl StepLoop<'_> {
    /// Record a finished message, whose start the stream reported, then report its end.
    /// Returns its entry ID.
    pub(super) async fn record_finished_message(&mut self, message: Message) -> Result<String, Halt> {
        // The event that reports the message owns it, so the session stores a copy.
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

    /// Append a message that arrives whole: report its start, record it, then report its end.
    pub(super) async fn append(&mut self, message: Message) -> Result<String, Halt> {
        self.scope
            .append_from(message, None, None)
            .await
            .map_err(Halt::Unrecorded)
    }

    /// Append a message from an extension (pi: a `custom` message): recorded as a
    /// `custom_message` entry, without input hooks, and seen by the model as a user message.
    async fn record_custom_message(&mut self, message: CustomMessage, queue: Option<Queue>) -> Result<(), Halt> {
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
        if let Some(queue) = queue {
            self.scope
                .config
                .queues
                .remove_front(queue, &Input::Custom(message.clone()));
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

    /// Record `edits`, the plan of the context hooks, made over a context whose messages are
    /// the entries `target_ids`. An index names a message of that context as the plan's earlier
    /// edits left it, which the session's projection may no longer show once an edit ends a
    /// summary: so the targets follow the plan, and a message it appends joins them once
    /// recorded. The chain applied the plan to a copy of the same context, so every index is
    /// in bounds.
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

    /// Record an edit of the entry `target_id`, at `index` of the context the edit was planned
    /// over: its text replaced by `replacement`, or, with `None`, the message omitted.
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

    /// Pass user input through the input hooks, then record it, with `actor` when a person
    /// the host names sent it. The original text is kept for auditing: a rewrite or a
    /// rejection is recorded as an edit after it. A cancelled hook decided nothing, so
    /// nothing is recorded. Input from `queue` leaves the queue only once recorded, so a
    /// cancelled or dropped run leaves it for the next run.
    ///
    /// From a prompt on, the hooks and the policies are told that the run answers `actor`.
    pub(super) async fn record_user_input(
        &mut self,
        message: Message,
        actor: Option<String>,
        queue: Option<Queue>,
    ) -> Result<(), Halt> {
        let Message::User(UserMessage {
            content,
            images,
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
            Err(error) if error.failure == HookFailure::Stopped(Stopped::Cancelled) => {
                return Err(self.hook_failed(error).await);
            }
            transformed => transformed,
        };
        let queued = queue.map(|queue| {
            let original = Input::User {
                text: text.clone(),
                images: images.clone(),
                actor: actor.clone(),
            };
            (queue, original)
        });
        let id = self
            .scope
            .append_from(message, actor, queued)
            .await
            .map_err(Halt::Unrecorded)?;
        // The input is the last message of the projection now.
        let index = self.scope.transcript.messages().len() - 1;
        match transformed {
            Ok(replacement) if replacement != text => self.edit_entry(&id, index, Some(replacement)).await,
            Ok(_) => Ok(()),
            Err(error) => {
                // A rejected input remains in the audit log but is omitted from requests.
                self.edit_entry(&id, index, None).await?;
                Err(self.hook_failed(error).await)
            }
        }
    }

    /// Record a queued message of either kind: see [`StepLoop::record_user_input`] and
    /// [`StepLoop::record_custom_message`].
    pub(super) async fn record_input(&mut self, message: Input, queue: Option<Queue>) -> Result<(), Halt> {
        match message {
            Input::User { text, images, actor } => {
                self.record_user_input(Message::user_with_images(text, images), actor, queue)
                    .await
            }
            Input::Custom(message) => self.record_custom_message(message, queue).await,
        }
    }

    /// Drain one queue in order, or only its oldest message in one-at-a-time mode; input
    /// removes each item only after it is recorded.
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
