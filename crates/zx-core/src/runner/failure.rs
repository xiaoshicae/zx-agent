//! provider 失败之后怎么做：运行是否再试、怎样再试。重试会等待并再次请求；
//! 被模型以过长为由拒绝的上下文改为摘要一次。不论哪种，失败的回答都留在会话中，并从上下文中移出。

use super::run_scope::{RunScope, RunStop};
use super::{Ending, RunAccounting, Running};
use crate::ai::AssistantMessage;
use crate::ai::retry::{is_context_overflow, is_retryable};
use crate::compaction::End;
use crate::events::EventKind;
use crate::time::duration_ms;

impl Running<'_> {
    /// 通过摘要一次从上下文溢出中恢复，或安排一次重试；返回错误说明运行为什么改为结束。
    /// 两者都是请求，所以都需要预算。`failed` 是失败的响应，在会话中为 `failed_id`；
    /// `attempt_steps` 是它所在尝试的步数。
    pub(super) async fn after_failure(
        &mut self,
        failed: &AssistantMessage,
        failed_id: &str,
        attempt_steps: u32,
    ) -> Result<(), RunStop> {
        let config = self.scope.config;
        let retry = &config.retry;
        let error = failed.failure_reason();
        let cancelled = self.scope.is_cancelled();
        let no_further_request = self.accounting.exhausted().is_some() || cancelled;
        if is_context_overflow(failed) && config.compaction.trigger_tokens.is_some() {
            // 被模型以过长为由拒绝的上下文，不论发送多少次都会再次失败：摘要一次再继续。
            // 这不是重试，所以有自己的上限：每次运行一次，直到再次有回答成功（尝试中多于一步）。
            // 自动摘要的暂停不会阻止它：只有摘要能让这样的上下文放得下，没有摘要的话，
            // 之后的每次运行都会以同样的方式失败。
            if self.overflow_recovered && attempt_steps <= 1 {
                return Err(RunStop::Failed(format!(
                    "{error}; the context still overflowed after compacting it once"
                )));
            }
            if no_further_request {
                return Err(RunStop::Failed(error.to_string()));
            }
            self.scope
                .recover_overflow(error, failed_id, &mut self.accounting)
                .await?;
            self.overflow_recovered = true;
            return Ok(());
        }
        // 没有预算时，provider 的错误就是运行结束的原因。
        if !is_retryable(failed) || self.accounting.retries >= retry.max_retries || no_further_request {
            return Err(RunStop::Failed(error.to_string()));
        }
        if let Some(asked) = retry.wait_beyond_limit(failed) {
            return Err(RunStop::Failed(format!(
                "{error}; the service asks to wait {asked:?} before it is asked again, longer than a retry waits ({:?})",
                retry.max_delay
            )));
        }
        self.scope.schedule_retry(failed, failed_id, &mut self.accounting).await
    }
}

impl RunScope<'_> {
    /// 把失败的回答 `answer_id` 留在会话中，但从模型上下文中去掉，
    /// 这样下一次尝试从它之前的消息继续，而不重复用户消息。
    pub(super) async fn omit_answer(&mut self, answer_id: &str) -> Result<(), String> {
        let index = self
            .transcript
            .projection()
            .iter()
            .position(|item| item.entry_id == answer_id);
        let edit_id = self
            .transcript
            .append_context_edit(answer_id, None)
            .await
            .map_err(|error| format!("cannot omit the failed attempt: {error:#}"))?;
        if let Some(index) = index {
            self.target
                .emit(EventKind::ContextEdited {
                    index,
                    replacement: None,
                    entry_id: edit_id,
                })
                .await;
        }
        Ok(())
    }

    /// 省略失败的回答并摘要旧的前缀，这样新的尝试可以从摘要后的上下文继续。
    /// 摘要的费用不论成功与否都计入 `accounting`。
    pub(super) async fn recover_overflow(
        &mut self,
        error: &str,
        failed_id: &str,
        accounting: &mut RunAccounting,
    ) -> Result<(), RunStop> {
        self.target
            .emit(EventKind::ContextOverflow { error: error.into() })
            .await;
        self.omit_answer(failed_id).await.map_err(RunStop::Failed)?;
        let compacted = self.compact_for_run(accounting).await;
        let reason = match compacted.end {
            End::Completed { .. } => return Ok(()),
            End::Cancelled(_) => return Err(RunStop::Ended(Ending::Cancelled)),
            End::Unrecorded(error) => return Err(RunStop::Failed(format!("{error:#}"))),
            End::Failed(reason) => reason,
            End::Noop => "the model rejected the context as too long but cannot compact while preserving \
                          system messages and the latest input; lower keep_recent_bytes, use a model with a \
                          larger context or start a new session"
                .into(),
        };
        Err(RunStop::Failed(format!(
            "{error}; compacting the context to recover failed: {reason}"
        )))
    }

    /// 从上下文中省略失败的回答，然后计数并发布重试、等待退避结束：与每一步一样，重试先记录再发布。
    /// 会话无法记录这次修正或等待被取消时结束运行。
    pub(super) async fn schedule_retry(
        &mut self,
        failed: &AssistantMessage,
        failed_id: &str,
        accounting: &mut RunAccounting,
    ) -> Result<(), RunStop> {
        let config = self.config;
        let retry = &config.retry;
        self.omit_answer(failed_id).await.map_err(RunStop::Failed)?;
        accounting.retries = accounting.retries.saturating_add(1);
        let delay = retry.delay_for(accounting.retries, failed);
        self.target
            .emit(EventKind::RetryScheduled {
                retry: accounting.retries,
                max_retries: retry.max_retries,
                delay_ms: duration_ms(delay),
                error: failed.failure_reason().to_string(),
            })
            .await;
        tokio::select! {
            () = tokio::time::sleep(delay) => Ok(()),
            () = self.cancel().cancelled() => Err(RunStop::Ended(Ending::Cancelled)),
        }
    }
}
