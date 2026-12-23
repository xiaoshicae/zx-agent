//! 运行已注册钩子的链：按层级顺序，每次调用受它的超时与运行的取消约束，panic 转为失败。

use std::borrow::Cow;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use super::{
    ContextEdit, DEFAULT_HOOK_TIMEOUT, FinishedStep, Hook, HookContext, HookError, HookFailure, HookPhase, HookResult,
    HookStage, RequestPlan, RequestSettings, StepDecision,
};
use crate::ai::{Message, ToolCall};
use crate::events::Event;
use crate::guard::{Priority, Stopped, bounded};
use crate::tools::ToolOutput;

#[derive(Clone)]
struct Registered {
    name: String,
    stage: HookStage,
    // 共享而非独占：agent 的钩子服务它打开的每个会话，而这些会话同时运行。
    hook: Arc<dyn Hook>,
    timeout: Duration,
}

impl Registered {
    /// 在 `phase` 中运行这个钩子的一个回调，受钩子的超时与运行的取消约束；拒绝、panic、
    /// 超时与取消各自成为一种失败。
    async fn run<T>(
        &self,
        phase: HookPhase,
        future: impl Future<Output = HookResult<T>>,
        ctx: &HookContext,
    ) -> Result<T, HookError> {
        // 已就绪的观察者在取消之后仍能看到最后一个事件。尚未完成的观察者立即停止；
        // 非观察者的钩子以取消优先。
        let priority = if phase == HookPhase::OnEvent {
            Priority::Completion
        } else {
            Priority::Cancellation
        };
        match bounded(future, self.timeout, ctx.run.cancel.token(), priority).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(reason)) => Err(self.error(phase, HookFailure::Rejected(reason))),
            Err(stopped) => Err(self.error(phase, HookFailure::Stopped(stopped))),
        }
    }

    /// 这个钩子在 `phase` 中失败的错误。
    fn error(&self, phase: HookPhase, failure: HookFailure) -> HookError {
        HookError {
            hook: self.name.clone(),
            phase,
            failure,
        }
    }
}

/// 一条钩子链，按层级顺序保存，由并发的工具 future 借用。克隆出的是同样钩子的链：
/// agent 的链为它的每个会话克隆一份，再把会话自己的钩子加到克隆上。
#[derive(Clone, Default)]
pub struct HookChain {
    hooks: Vec<Registered>,
}

impl HookChain {
    /// 没有钩子的链。
    pub fn new() -> Self {
        Self::default()
    }

    /// 以 `name` 注册 `hook`，`hook_failed` 事件与追踪中显示这个名字，
    /// 它的每次调用受 [`DEFAULT_HOOK_TIMEOUT`] 约束。它在自己声明的层级中运行，
    /// 排在该层级已注册的钩子之后。
    pub fn push(&mut self, name: impl Into<String>, hook: Arc<dyn Hook>) {
        self.push_with_timeout(name, hook, DEFAULT_HOOK_TIMEOUT);
    }

    /// 像 [`push`](Self::push) 一样注册 `hook`，每次调用受 `timeout` 约束。
    pub fn push_with_timeout(&mut self, name: impl Into<String>, hook: Arc<dyn Hook>, timeout: Duration) {
        self.insert(Registered {
            name: name.into(),
            stage: hook.stage(),
            hook,
            timeout,
        });
    }

    /// 注册 `other` 的钩子，每个排在这条链在其层级已有的钩子之后，保留它注册时的名字与超时。
    pub(crate) fn extend(&mut self, other: HookChain) {
        for entry in other.hooks {
            self.insert(entry);
        }
    }

    fn insert(&mut self, entry: Registered) {
        let position = self.hooks.partition_point(|existing| existing.stage <= entry.stage);
        self.hooks.insert(position, entry);
    }

    /// 是否没有注册任何钩子：此时没有东西观察事件。
    pub(crate) fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    /// 运行每个钩子的 `on_input`，每个看到前面的钩子返回的文本。
    pub(crate) async fn on_input(&self, mut text: String, ctx: &HookContext) -> Result<String, HookError> {
        for entry in &self.hooks {
            text = entry
                .run(HookPhase::OnInput, entry.hook.on_input(text, ctx), ctx)
                .await?;
        }
        Ok(text)
    }

    /// 每个钩子的上下文修正，每个钩子看到的投影已应用了它前面钩子的修正。
    /// 无法应用的修正让计划它的钩子失败。
    pub(crate) async fn transform_context(
        &self,
        messages: &[Message],
        ctx: &HookContext,
    ) -> Result<Vec<ContextEdit>, HookError> {
        // 在任何写入之前，用一份单独的投影校验完整的有序计划。
        let mut projected = Cow::Borrowed(messages);
        let mut edits = Vec::new();
        for entry in &self.hooks {
            let phase = HookPhase::TransformContext;
            let changes = entry
                .run(phase, entry.hook.transform_context(&projected, ctx), ctx)
                .await?;
            for change in &changes {
                change
                    .apply(projected.to_mut())
                    .map_err(|reason| entry.error(phase, HookFailure::Rejected(reason)))?;
            }
            edits.extend(changes);
        }
        Ok(edits)
    }

    /// 运行每个钩子的 `prepare_request`，每个看到前面的钩子选定的设置。
    pub(crate) async fn prepare_request(
        &self,
        messages: &[Message],
        step: u32,
        mut settings: RequestSettings,
        ctx: &HookContext,
    ) -> Result<RequestSettings, HookError> {
        for entry in &self.hooks {
            let phase = HookPhase::PrepareRequest;
            let plan = RequestPlan {
                messages,
                step,
                settings: &settings,
            };
            if let Some(next) = entry.run(phase, entry.hook.prepare_request(&plan, ctx), ctx).await? {
                if next.model.trim().is_empty() {
                    return Err(entry.error(phase, HookFailure::Rejected("chose an empty model".into())));
                }
                settings = next;
            }
        }
        Ok(settings)
    }

    /// 运行每个钩子的 `after_tool`，每个看到前面的钩子返回的输出。
    pub(crate) async fn after_tool(
        &self,
        call: &ToolCall,
        output: ToolOutput,
        ctx: &HookContext,
    ) -> Result<ToolOutput, HookError> {
        self.after_tool_in(|_| true, call, output, ctx).await
    }

    /// 让临时进度经过脱敏钩子过滤，不调用处理最终输出的钩子，也不落盘到存储。
    /// 脱敏钩子失败时扣下这条更新。
    pub(crate) async fn filter_tool_progress(
        &self,
        call: &ToolCall,
        output: ToolOutput,
        ctx: &HookContext,
    ) -> Result<ToolOutput, HookError> {
        self.after_tool_in(|stage| stage == HookStage::Redaction, call, output, ctx)
            .await
    }

    /// 按顺序运行 `selected` 接受的层级中钩子的 `after_tool`，每个看到前一个钩子的输出。
    async fn after_tool_in(
        &self,
        selected: impl Fn(HookStage) -> bool,
        call: &ToolCall,
        mut output: ToolOutput,
        ctx: &HookContext,
    ) -> Result<ToolOutput, HookError> {
        for entry in self.hooks.iter().filter(|entry| selected(entry.stage)) {
            output = entry
                .run(HookPhase::AfterTool, entry.hook.after_tool(call, output, ctx), ctx)
                .await?;
        }
        Ok(output)
    }

    /// 一步之后怎么做：第一个要求停止的钩子结束这条链；
    /// 否则由第一个要求续写回答或追加后续消息的钩子决定。
    pub(crate) async fn finish_step(
        &self,
        finished: &FinishedStep<'_>,
        ctx: &HookContext,
    ) -> Result<StepDecision, HookError> {
        let mut decision = StepDecision::Default;
        for entry in &self.hooks {
            let next = entry
                .run(HookPhase::FinishStep, entry.hook.finish_step(finished, ctx), ctx)
                .await?;
            match next {
                StepDecision::Stop => return Ok(StepDecision::Stop),
                StepDecision::Default => {}
                StepDecision::ContinueAnswer(_) | StepDecision::FollowUp(_) => {
                    if decision == StepDecision::Default {
                        decision = next;
                    }
                }
            }
        }
        Ok(decision)
    }

    /// 按层级与注册顺序，调用每个观察 `event` 的钩子的 `on_event`。
    pub(crate) async fn on_event(&self, event: &Event, ctx: &HookContext) -> Vec<HookError> {
        let mut errors = Vec::new();
        for entry in &self.hooks {
            // 同步的扩展代码：panic 是这个钩子的失败，不是运行的失败。
            match std::panic::catch_unwind(AssertUnwindSafe(|| entry.hook.observes(&event.event))) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(_) => {
                    errors.push(entry.error(HookPhase::OnEvent, HookFailure::Stopped(Stopped::Panicked)));
                    continue;
                }
            }
            if let Err(error) = entry
                .run(HookPhase::OnEvent, entry.hook.on_event(event, ctx), ctx)
                .await
                && !error.is_cancelled()
            {
                errors.push(error);
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::ai::{AssistantMessage, StopReason, UserMessage};
    use crate::guard::RunContext;
    use crate::hooks::StepDisposition;
    use crate::test_support::tool_call;

    fn context() -> HookContext {
        HookContext::new(RunContext::new(
            "session".into(),
            PathBuf::from("."),
            CancellationToken::new(),
        ))
    }

    struct Suffix(&'static str);
    #[async_trait]
    impl Hook for Suffix {
        async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
            Ok(text + self.0)
        }
        async fn after_tool(
            &self,
            _call: &ToolCall,
            mut output: ToolOutput,
            _ctx: &HookContext,
        ) -> HookResult<ToolOutput> {
            output.content.push_str(self.0);
            Ok(output)
        }
        async fn transform_context(&self, messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
            let Message::User(UserMessage { content, .. }) = &messages[0] else {
                panic!("user input")
            };
            Ok(vec![ContextEdit::ReplaceText {
                index: 0,
                text: content.clone() + self.0,
            }])
        }
    }

    /// 由 `hooks` 组成的链，按顺序注册，各以其位置命名。
    fn chain_of(hooks: Vec<Arc<dyn Hook>>) -> HookChain {
        let mut chain = HookChain::new();
        for (index, hook) in hooks.into_iter().enumerate() {
            chain.push(format!("hook{index}"), hook);
        }
        chain
    }

    #[tokio::test]
    async fn input_hooks_compose_in_registration_order_including_empty_unicode_input() {
        let chain = chain_of(vec![Arc::new(Suffix("甲")), Arc::new(Suffix("乙"))]);
        assert_eq!(chain.on_input(String::new(), &context()).await.unwrap(), "甲乙");
    }

    #[tokio::test]
    async fn output_hooks_receive_the_preceding_hooks_result() {
        let chain = chain_of(vec![Arc::new(Suffix("甲")), Arc::new(Suffix("乙"))]);
        let output = chain
            .after_tool(&tool_call("echo", json!({})), ToolOutput::ok(""), &context())
            .await
            .unwrap();
        assert_eq!(output.content, "甲乙");
    }

    #[tokio::test]
    async fn context_hooks_see_the_projection_after_preceding_edits() {
        let chain = chain_of(vec![Arc::new(Suffix("甲")), Arc::new(Suffix("乙"))]);
        let original = vec![Message::user("")];
        let edits = chain.transform_context(&original, &context()).await.unwrap();
        let mut projected = original.clone();
        for edit in edits {
            edit.apply(&mut projected).unwrap();
        }
        assert!(matches!(&projected[0], Message::User(UserMessage { content, .. }) if content == "甲乙"));
        assert!(matches!(&original[0], Message::User(UserMessage { content, .. }) if content.is_empty()));
    }

    struct Finish(StepDecision);
    #[async_trait]
    impl Hook for Finish {
        async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn finish_stop_dominates_and_otherwise_first_request_wins() {
        let response = AssistantMessage::failure("p", "m", StopReason::Stop, "unused");
        let step = FinishedStep {
            response: &response,
            messages: &[],
            step: 1,
            answer_continuations: 0,
            remaining_model_requests: None,
            disposition: StepDisposition::Stop,
        };
        let first = StepDecision::ContinueAnswer("first".into());
        let mut chain = chain_of(vec![
            Arc::new(Finish(first.clone())),
            Arc::new(Finish(StepDecision::FollowUp("second".into()))),
        ]);
        assert_eq!(chain.finish_step(&step, &context()).await.unwrap(), first);
        chain.push("stop", Arc::new(Finish(StepDecision::Stop)));
        assert_eq!(chain.finish_step(&step, &context()).await.unwrap(), StepDecision::Stop);
    }

    struct Noop;
    impl Hook for Noop {}

    /// 什么也不做的钩子，以 "test" 注册，超时为 `timeout`。
    fn registered(timeout: Duration) -> Registered {
        Registered {
            name: "test".into(),
            stage: HookStage::Default,
            hook: Arc::new(Noop),
            timeout,
        }
    }

    #[tokio::test]
    async fn callback_errors_preserve_the_hook_and_phase() {
        let error = registered(Duration::ZERO)
            .run(
                HookPhase::AfterTool,
                async { Err::<(), _>("rejected".into()) },
                &context(),
            )
            .await
            .unwrap_err();
        assert_eq!(
            error,
            HookError {
                hook: "test".into(),
                phase: HookPhase::AfterTool,
                failure: HookFailure::Rejected("rejected".into())
            }
        );
    }

    #[tokio::test]
    async fn callback_panics_are_caught() {
        let error = registered(Duration::ZERO)
            .run::<()>(HookPhase::AfterTool, async { panic!("callback bug") }, &context())
            .await
            .unwrap_err();
        assert_eq!(error.failure, HookFailure::Stopped(Stopped::Panicked));
    }

    #[tokio::test]
    async fn pending_callbacks_are_bounded_by_their_timeout() {
        let error = registered(Duration::ZERO)
            .run::<()>(HookPhase::AfterTool, std::future::pending(), &context())
            .await
            .unwrap_err();
        assert_eq!(error.failure, HookFailure::Stopped(Stopped::TimedOut(Duration::ZERO)));
    }

    #[tokio::test]
    async fn cancellation_interrupts_callbacks_before_their_timeout() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let ctx = HookContext::new(RunContext::new("session".into(), PathBuf::from("."), cancel));
        let error = registered(Duration::from_secs(60))
            .run::<()>(HookPhase::AfterTool, std::future::pending(), &ctx)
            .await
            .unwrap_err();
        assert_eq!(error.failure, HookFailure::Stopped(Stopped::Cancelled));
    }
}
