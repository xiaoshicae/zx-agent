//! 续写因输出 token 上限而截断的回答的钩子。

use async_trait::async_trait;
use zx_core::hooks::{FinishedStep, Hook, HookContext, HookResult, StepDecision, StepDisposition};

use crate::builtin::ai::StopReason;

/// 回答被截断时钩子默认对模型说的话；内核不依赖这段措辞。
pub const DEFAULT_PROMPT: &str = "Your previous response was cut off at the output token limit. Continue exactly \
where it stopped, without repeating earlier text, and keep the rest concise.";

/// 让模型续写因输出 token 上限而截断的回答的钩子，只要本次运行续写过的回答还少于上限。
/// 它不保存状态：每个步骤结束时，内核把本次运行的续写次数交给它。
pub struct ContinueOnLength {
    max_continuations: u32,
    prompt: String,
}

impl ContinueOnLength {
    /// 每次运行最多续写截断的回答 `max_continuations` 次的钩子，用 [`DEFAULT_PROMPT`] 提出请求。
    pub fn new(max_continuations: u32) -> Self {
        Self {
            max_continuations,
            prompt: DEFAULT_PROMPT.to_string(),
        }
    }

    /// 改用 `prompt` 而不是 [`DEFAULT_PROMPT`] 请模型继续；它作为每次续写的用户消息记录下来。
    pub fn with_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = prompt.into();
        self
    }
}

#[async_trait]
impl Hook for ContinueOnLength {
    async fn finish_step(&self, finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        // 预算是否还够续写由运行决定：不够时运行以预算耗尽结束，并说明回答被截断了。
        if finished.disposition == StepDisposition::Stop
            && finished.response.stop_reason == StopReason::Length
            && finished.answer_continuations < self.max_continuations
        {
            Ok(StepDecision::ContinueAnswer(self.prompt.clone()))
        } else {
            Ok(StepDecision::Default)
        }
    }
}
