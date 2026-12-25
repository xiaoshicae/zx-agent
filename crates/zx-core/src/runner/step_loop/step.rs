//! 一步之后怎么做：结束钩子的决定、优先于它的排队输入，以及改为结束尝试的结果。

use super::{Halt, StepLoop};
use crate::ai::{AssistantMessage, Message, StopReason};
use crate::hooks::{FinishedStep, StepDecision, StepDisposition};
use crate::input::Queue;
use crate::runner::Ending;

impl StepLoop<'_, '_> {
    /// 步骤 `step` 的响应与工具结果都已记录：询问结束钩子，决定下一步以什么开始。没有下一步时结束尝试。
    /// `after_tools` 是没有排队的输入时循环接着做什么。
    pub(super) async fn decide_next_step(
        &mut self,
        step: u32,
        response: &AssistantMessage,
        after_tools: StepDisposition,
    ) -> Result<NextInput, Halt> {
        // 检查队列但不取出：钩子中的停止或失败必须让已接受的用户输入留给下一次运行。
        let disposition = match self.queued(after_tools) {
            Some(_) => StepDisposition::Continue,
            None => after_tools,
        };
        let messages = self.scope.transcript.messages();
        let finished = FinishedStep {
            response,
            messages: &messages,
            step,
            answer_continuations: self.scope.accounting.answer_continuations,
            remaining_model_requests: self.scope.accounting.remaining_model_requests(),
            disposition,
        };
        let hooks = &self.scope.config.hooks;
        let decided = hooks.finish_step(&finished, self.scope.trace.hook_context()).await;
        let decision = self.hooked(decided).await?;
        if decision == StepDecision::Stop {
            return Err(Halt::Ended(completed(response.stop_reason)));
        }
        // 再检查一次：钩子运行期间可能有输入到达，它优先于钩子请求的消息。
        if let Some(queued) = self.queued(after_tools) {
            return Ok(queued);
        }
        let message = match decision {
            StepDecision::ContinueAnswer(text) if disposition == StepDisposition::Stop => {
                let accounting = &mut self.scope.accounting;
                accounting.answer_continuations = accounting.answer_continuations.saturating_add(1);
                Message::continuation(text)
            }
            StepDecision::FollowUp(text) if disposition != StepDisposition::Continue => Message::user(text),
            StepDecision::Stop
            | StepDecision::Default
            | StepDecision::ContinueAnswer(_)
            | StepDecision::FollowUp(_) => {
                return match after_tools {
                    StepDisposition::Continue => Ok(NextInput::None),
                    StepDisposition::Stop | StepDisposition::Terminated => {
                        Err(Halt::Ended(completed(response.stop_reason)))
                    }
                };
            }
        };
        Ok(NextInput::Requested(Box::new(message)))
    }

    /// 排队的输入让下一步以什么开始；没有轮到它时为 `None`。插话在每一步开头取出，
    /// 后续消息只在模型无事可做时取出。
    fn queued(&self, after_tools: StepDisposition) -> Option<NextInput> {
        let queues = &self.scope.config.queues;
        if queues.has(Queue::Steering) {
            Some(NextInput::None)
        } else if after_tools != StepDisposition::Continue && queues.has(Queue::FollowUp) {
            Some(NextInput::FollowUps)
        } else {
            None
        }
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
