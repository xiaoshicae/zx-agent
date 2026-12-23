//! 一步之后怎么做：结束钩子的决定、优先于它的排队输入，以及改为结束尝试的结果。

use super::{Halt, StepLoop};
use crate::ai::{AssistantMessage, Message, StopReason, UserMessageKind};
use crate::hooks::{FinishedStep, StepDecision, StepDisposition};
use crate::input::Queue;
use crate::runner::{Ending, Exhausted};

impl StepLoop<'_, '_> {
    /// 询问结束钩子，决定下一步以什么开始。没有下一步时结束尝试。
    pub(super) async fn decide_next_step(&mut self, response: StepResponse) -> Result<NextInput, Halt> {
        let StepResponse {
            response,
            step,
            after_tools,
        } = response;
        let needs_more = after_tools == AfterTools::Ran;
        let stop = response.stop_reason;
        let disposition = self.disposition(after_tools);
        let remaining = self.scope.accounting.remaining_model_requests();
        let messages = self.scope.transcript.messages();
        let finished = FinishedStep {
            response: &response,
            messages: &messages,
            step,
            answer_continuations: self.scope.accounting.answer_continuations,
            remaining_model_requests: remaining,
            disposition,
        };
        let decision = self.finish_step(&finished).await?;
        if decision == StepDecision::Stop {
            return Err(Halt::Ended(completed(stop)));
        }
        // 再检查一次：钩子运行期间可能有输入到达。插话在每一步开头取出；
        // 后续消息只在模型无事可做时取出。
        let queues = &self.scope.config.queues;
        if queues.has(Queue::Steering) {
            return Ok(NextInput::None);
        }
        if !needs_more && queues.has(Queue::FollowUp) {
            return Ok(NextInput::FollowUps);
        }
        let requested = requested_input(decision, disposition, self.scope.accounting.exhausted())?;
        if requested
            .as_ref()
            .is_some_and(|message| message.user_kind() == Some(UserMessageKind::ContinueAnswer))
        {
            self.scope.accounting.answer_continuations = self.scope.accounting.answer_continuations.saturating_add(1);
        }
        match requested {
            Some(message) => Ok(NextInput::Requested(Box::new(message))),
            None if needs_more => Ok(NextInput::None),
            None => Err(Halt::Ended(completed(stop))),
        }
    }

    /// 询问结束钩子，`finished` 所描述的这一步之后怎么做。
    async fn finish_step(&self, finished: &FinishedStep<'_>) -> Result<StepDecision, Halt> {
        match self
            .scope
            .config
            .hooks
            .finish_step(finished, self.scope.trace.hook_context())
            .await
        {
            Ok(decision) => Ok(decision),
            Err(error) => Err(self.hook_failed(error).await),
        }
    }

    /// 在结束钩子决定之前，正常的循环在一次响应之后会做什么。
    fn disposition(&self, after_tools: AfterTools) -> StepDisposition {
        let needs_more = after_tools == AfterTools::Ran;
        // 检查队列但不取出：钩子中的停止或失败必须让已接受的用户输入留给下一次运行。
        let queues = &self.scope.config.queues;
        let queued = queues.has(Queue::Steering) || (!needs_more && queues.has(Queue::FollowUp));
        if needs_more || queued {
            StepDisposition::Continue
        } else if after_tools == AfterTools::Terminated {
            StepDisposition::Terminated
        } else {
            StepDisposition::Stop
        }
    }
}

/// 在没有排队输入优先时，结束决定要求下一步以之开始的输入。
/// 决定需要一个 `exhausted` 预算不再允许的请求时，结束尝试；此时运行的结果说明回答是否被截断。
fn requested_input(
    decision: StepDecision,
    disposition: StepDisposition,
    exhausted: Option<Exhausted>,
) -> Result<Option<Message>, Halt> {
    let message = match decision {
        StepDecision::ContinueAnswer(text) if disposition == StepDisposition::Stop => Message::continuation(text),
        StepDecision::FollowUp(text) if disposition != StepDisposition::Continue => Message::user(text),
        StepDecision::Stop | StepDecision::Default | StepDecision::ContinueAnswer(_) | StepDecision::FollowUp(_) => {
            return Ok(None);
        }
    };
    match exhausted {
        Some(exhausted) => Err(Halt::Ended(Ending::BudgetExhausted(exhausted))),
        None => Ok(Some(message)),
    }
}

fn completed(stop: StopReason) -> Ending {
    if stop == StopReason::Length {
        Ending::Truncated
    } else {
        Ending::Completed
    }
}

/// 除排队的插话之外，下一步以什么开始，在上一步结束时决定。
#[derive(Default)]
pub(super) enum NextInput {
    #[default]
    None,
    /// 后续消息队列：模型无事可做。
    FollowUps,
    /// 结束钩子请求的消息：回答的续写，或它自己的后续消息。装箱：这个变体很少见，
    /// 其他变体不携带数据。
    Requested(Box<Message>),
}

/// 一次响应的工具调用给循环留下什么。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterTools {
    /// 响应没有调用工具。
    NoCalls,
    /// 调用已经运行；模型接下来看到它们的结果。
    Ran,
    /// 某个工具要求循环结束尝试。
    Terminated,
}

/// 响应与工具结果都已记录的一步。
pub(super) struct StepResponse {
    pub(super) response: AssistantMessage,
    pub(super) step: u32,
    pub(super) after_tools: AfterTools,
}
