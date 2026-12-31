//! agent 循环：[`StepLoop`] 在会话上逐步运行，直到模型停止、预算用完或运行被取消。
//! 运行每次尝试运行它一次：第一次，以及每次重试或从上下文溢出中恢复各一次。扩展行为通过有界、
//! 有序的钩子提供。
//!
//! 循环不保存对话的副本。它在据以行动之前，把每一步记录到运行借给它的会话中；
//! 需要上下文时就读取会话的投影，所以模型看到的始终是会话保存的内容。
//!
//! - `context`：输入、排队的消息与上下文修正，在循环使用之前记录；以及请求之前何时先做摘要
//! - `model`：记录任务请求，并流式接收它的响应
//! - `tools`：检查、审批、运行并记录一次响应的调用
//! - `step`：一步之后怎么做：结束钩子的决定与排队的输入

mod context;
mod model;
mod step;
mod tools;

use std::convert::Infallible;

use tokio_util::sync::CancellationToken;

use self::step::NextInput;
use crate::ai::{AssistantMessage, Message, StopReason, SystemMessage, SystemPrompt, ToolCall};
use crate::events::EventKind;
use crate::hooks::{HookError, StepDisposition};
use crate::input::Queue;
use crate::runner::final_answer::is_truncated;
use crate::runner::run_scope::{FirstInput, Origin, RunScope};
use crate::runner::{Ending, RunOutcome};
use crate::time::now_ms;

/// 循环为什么停止。一步的每个部分都以它为错误返回，所以无论哪里停止了这一步，`?` 都会结束尝试，
/// [`StepLoop::run`] 返回造成停止的那个。尝试的花费在运行的账目中。
pub(super) enum Halt {
    /// 尝试这样结束。运行被取消时，钩子或上下文准备的失败算取消。
    Ended(Ending),
    /// provider 的响应失败。只有这种失败可以重试。响应按到达时的样子携带：记账依据实际的响应，
    /// 所以上下文修正不能改变用量或重试。装箱，这样其他变体不必为完整的响应预留空间。
    ProviderFailed {
        message: Box<AssistantMessage>,
        /// 响应的会话条目。
        entry_id: String,
    },
    /// 会话无法记录一步，所以循环不能据此行动。
    Unrecorded(anyhow::Error),
}

impl Halt {
    /// 尝试所报告的停止方式：取消之后的失败算中止；会话无法记录的一步即便如此也算错误，
    /// 因为审计记录不完整。
    fn aborted_if_cancelled(self, cancel: &CancellationToken) -> Self {
        match self {
            Self::Ended(Ending::Failed(_)) if cancel.is_cancelled() => Self::Ended(Ending::Cancelled),
            Self::Ended(_) | Self::ProviderFailed { .. } | Self::Unrecorded(_) => self,
        }
    }

    /// 尝试的结果，与它的 `attempt_end` 事件报告的一致。
    fn outcome(&self) -> RunOutcome {
        match self {
            Self::Ended(ending) => ending.outcome(),
            Self::ProviderFailed { .. } | Self::Unrecorded(_) => RunOutcome::Failed,
        }
    }

    /// 尝试因 `reason` 失败，不重试。
    fn failed(reason: String) -> Self {
        Self::Ended(Ending::Failed(reason))
    }
}

/// 运行的一次尝试中在会话上的循环：输入提示，逐步运行，直到模型停止、预算用完或运行被取消。
/// 每一步都在循环据以行动之前记录到会话中，发给模型的是会话的投影。
///
/// 运行器为每次尝试用 [`StepLoop::new`] 构建一个，并调用 [`StepLoop::run`] 运行它；重试、
/// 时间上限与恢复留在运行中。
pub(super) struct StepLoop<'s, 'a> {
    /// 这次尝试所属的运行：循环在据以行动之前把每一步记录到它的会话中，边进行边计入它的花费，
    /// 并在每次请求之前检查它的预算。
    scope: &'s mut RunScope<'a>,
    /// 进行中步骤的编号，在它的 `step_start` 与 `step_end` 之间。
    step: Option<u32>,
}

impl<'s, 'a> StepLoop<'s, 'a> {
    /// `scope` 的运行中、正在进行的这次尝试的循环。
    pub(super) fn new(scope: &'s mut RunScope<'a>) -> Self {
        Self { scope, step: None }
    }

    /// 取出尝试开始时的内容，逐步运行，直到模型停止、预算用完或运行被取消。
    /// provider 或工具失败时从不 panic；停止方式说明尝试怎样结束。
    pub(super) async fn run(mut self, first: FirstInput) -> Halt {
        let attempt = self.scope.accounting.attempts;
        self.emit(EventKind::AttemptStart { attempt }).await;

        let Err(halt) = self.run_steps(first).await;
        let halt = halt.aborted_if_cancelled(self.scope.cancel());

        // 在请求完成之前就停止的一步仍会结束，这样步骤事件成对出现。
        self.end_step().await;
        self.emit(EventKind::AttemptEnd {
            outcome: halt.outcome(),
        })
        .await;
        halt
    }

    /// 记录尝试开始时的内容，然后逐步运行，直到某一步停止循环：只以停止的原因返回。
    async fn run_steps(&mut self, first: FirstInput) -> Result<Infallible, Halt> {
        let mut next = self.initialize(first).await?;
        loop {
            next = self.run_step(next).await?;
        }
    }

    /// 一步：用 `next` 准备它，请求模型，处理响应，并决定下一步以什么开始。
    async fn run_step(&mut self, next: NextInput) -> Result<NextInput, Halt> {
        let step = self.prepare_step(next).await?;
        let message = self.request_model(step).await?;
        let (response, after_tools) = self.handle_response(message).await?;
        self.decide_next_step(step, &response, after_tools).await
    }

    async fn emit(&self, event: EventKind) {
        self.scope.trace.emit(event).await;
    }

    /// 以 `hook_failed` 事件报告钩子失败。返回它的描述。
    async fn report_hook_failure(&self, error: HookError) -> String {
        self.scope.trace.report_failure(error).await
    }

    /// 结束尝试的钩子失败，以 `hook_failed` 事件报告。
    async fn hook_failed(&self, error: HookError) -> Halt {
        Halt::failed(self.report_hook_failure(error).await)
    }

    /// 钩子返回的内容；它失败时结束尝试（[`hook_failed`](Self::hook_failed)）。
    async fn hooked<T>(&self, returned: Result<T, HookError>) -> Result<T, Halt> {
        match returned {
            Ok(value) => Ok(value),
            Err(error) => Err(self.hook_failed(error).await),
        }
    }

    /// 除非已有进行中的任务步骤，否则开始下一个。返回进行中步骤的编号。
    async fn start_step(&mut self) -> u32 {
        if let Some(step) = self.step {
            return step;
        }
        let accounting = &mut self.scope.accounting;
        accounting.task_steps = accounting.task_steps.saturating_add(1);
        let step = accounting.task_steps;
        self.step = Some(step);
        self.emit(EventKind::StepStart { step }).await;
        step
    }

    /// 结束进行中的步骤（如果有）。
    async fn end_step(&mut self) {
        if let Some(step) = self.step.take() {
            self.emit(EventKind::StepEnd { step }).await;
        }
    }

    /// 记录系统提示词的变化，以及运行开始时的消息（如果有）；返回第一步以什么开始。
    /// 消息的占位在它记录之后、或记录失败之后结束。
    async fn initialize(&mut self, first: FirstInput) -> Result<NextInput, Halt> {
        let config = self.scope.config;
        self.start_step().await;
        let changes = SystemPrompt::from_transcript(&self.scope.transcript.messages()).diff(&config.current_prompt());
        if !changes.is_empty() {
            self.append(Message::System(SystemMessage {
                sections: changes,
                timestamp: now_ms(),
            }))
            .await?;
        }
        // 扩展在运行之前记录的状态，排在它可能提到的输入之前。
        self.scope.record_pending_entries().await.map_err(Halt::Unrecorded)?;
        match first {
            FirstInput::Message(first) => {
                let (message, _hold) = first.into_parts();
                self.record_input(message, None).await?;
                Ok(NextInput::None)
            }
            FirstInput::Conversation => Ok(NextInput::None),
            FirstInput::QueuedFollowUps => Ok(NextInput::FollowUps),
        }
    }

    /// 从 `next` 开始收集输入，并在任务请求之前准备上下文。返回已准备好发出请求的一步。
    async fn prepare_step(&mut self, mut next: NextInput) -> Result<u32, Halt> {
        loop {
            // 一步就是为了发出请求：没有预算或已被取消时不发请求，
            // 排队的输入留在队列中给下一次运行。取输入之前也要检查，
            // 因为摘要请求可能在一步之内用掉预算。
            self.ensure_can_request()?;
            let step = self.start_step().await;
            // 扩展要求记录的状态，写在它可能提到的输入之前。
            self.scope.record_pending_entries().await.map_err(Halt::Unrecorded)?;
            // 排队的输入一次取一条，这样被拒绝的消息或被停止的运行会把队列中其余的留给下一次运行。
            self.drain_queue(Queue::Steering).await?;
            match std::mem::take(&mut next) {
                NextInput::None => {}
                NextInput::FollowUps => self.drain_queue(Queue::FollowUp).await?,
                // 由钩子要求：没有人发送它。
                NextInput::Requested(message) => self.record_user_input(*message, Origin::default()).await?,
            }
            self.ensure_can_request()?;
            let (target_ids, messages): (Vec<String>, Vec<Message>) = self
                .scope
                .transcript
                .projection()
                .into_iter()
                .map(|projected| (projected.entry_id, projected.message))
                .unzip();
            let hooks = &self.scope.config.hooks;
            let planned = hooks
                .transform_context(&messages, self.scope.trace.hook_context())
                .await;
            let edits = self.hooked(planned).await?;
            self.record_plan(target_ids, edits).await?;
            self.ensure_can_request()?;
            // 摘要请求计入预算，但作为摘要报告，而不算作单独的步骤。
            let compacted = self.prepare_context().await?;
            self.ensure_can_request()?;
            if !compacted {
                return Ok(step);
            }
            // 准备也是请求的边界：在任务请求之前，取出新到的插话，并再次运行上下文钩子。
        }
    }

    /// 记录一步的响应，执行它的工具调用，并结束这一步。返回响应，以及没有排队的输入时循环接着做什么。
    async fn handle_response(
        &mut self,
        message: AssistantMessage,
    ) -> Result<(AssistantMessage, StepDisposition), Halt> {
        let stop = message.stop_reason;
        // 事件拿走响应的一份副本；这一份留给决定或失败使用。
        let entry_id = self
            .record_finished_message(Message::Assistant(message.clone()))
            .await?;
        if matches!(stop, StopReason::Error | StopReason::Aborted) {
            self.end_step().await;
            return Err(if stop == StopReason::Aborted {
                Halt::Ended(Ending::Cancelled)
            } else {
                Halt::ProviderFailed {
                    message: Box::new(message),
                    entry_id,
                }
            });
        }

        let calls: Vec<&ToolCall> = message.tool_calls().collect();
        let after_tools = if calls.is_empty() {
            StepDisposition::Stop
        } else if stop == StopReason::Length {
            self.reject_truncated_tools(&calls).await?;
            StepDisposition::Continue
        } else if self.execute_tools(&calls).await? {
            StepDisposition::Terminated
        } else {
            StepDisposition::Continue
        };
        self.end_step().await;
        self.ensure_not_cancelled()?;
        Ok((message, after_tools))
    }

    /// 除非还能发出下一个请求（运行没有被取消，且每个预算都还有余量），否则结束尝试。
    fn ensure_can_request(&self) -> Result<(), Halt> {
        self.ensure_not_cancelled()?;
        let Some((budget, reason)) = self.scope.accounting.exhausted() else {
            return Ok(());
        };
        let added = self.scope.transcript.messages_since(self.scope.run_start);
        Err(Halt::Ended(Ending::BudgetExhausted {
            budget,
            reason,
            truncated: is_truncated(&added),
        }))
    }

    /// 运行被取消时结束尝试。
    fn ensure_not_cancelled(&self) -> Result<(), Halt> {
        if self.scope.is_cancelled() {
            return Err(Halt::Ended(Ending::Cancelled));
        }
        Ok(())
    }
}
