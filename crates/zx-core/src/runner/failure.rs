//! What follows a provider failure: whether the run tries again, and how. A retry waits
//! and asks again; a context the model rejected as too long is compacted once instead.
//! Either way the failed answer stays in the session and leaves the context.

use super::run_scope::{RunScope, RunStop};
use super::{Ending, RunAccounting, Running};
use crate::ai::AssistantMessage;
use crate::ai::retry::{is_context_overflow, is_retryable};
use crate::compaction::End;
use crate::events::EventKind;
use crate::time::duration_ms;

impl Running<'_> {
    /// Recover from a context overflow by compacting once, or schedule a retry; an error
    /// says why the run ends instead. Both are requests, so both need budget. `failed` is
    /// the response that failed, in the session as `failed_id`; `attempt_steps` counts the
    /// steps of its attempt.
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
        if is_context_overflow(failed) && self.scope.compacts_automatically() {
            // A context the model rejects as too long fails again however often it is sent:
            // compact once and continue. Not a retry, so it has its own limit: once per run,
            // until an answer succeeds again (more than one step in the attempt). A pause of
            // automatic compaction does not hold it back: only a summary makes such a context
            // fit, and without one every later run would fail the same way.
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
        // Without budget, the provider error is the reason the run ends.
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
    /// Keep the failed answer `answer_id` in the session but drop it from the model context, so
    /// that the next attempt continues from the message before it without repeating the user
    /// message.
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

    /// Omit the failed answer and summarize the old prefix, so that a new attempt can continue
    /// from the compacted context. The summary's cost is added to `accounting` whether or not
    /// it succeeds.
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

    /// Omit the failed answer from the context, then count and announce the retry and wait
    /// out the backoff: as every step, a retry is recorded before it is announced. Ends the
    /// run when the session cannot record the edit or the wait is cancelled.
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
