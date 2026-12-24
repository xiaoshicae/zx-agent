//! 钩子在运行中的作用：对输入、上下文、工具输出与下一步的改动，失败、panic 与取消，观察事件，
//! 以及运行的次序。它们读写的 JSON 见 `hook_contract.rs`。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, ProviderErrorKind, SectionChange, StopReason, SystemMessage, ToolCall, ToolDef, UserMessage};
use zx_core::agent::RunLimits;
use zx_core::events::{Budget, Event, EventKind, RunOutcome};
use zx_core::hooks::{ContextEdit, FinishedStep, Hook, HookContext, HookResult, HookStage, StepDecision};
use zx_core::input::Input;
use zx_core::tools::{Tool, ToolContext, ToolOutput};
use zx_core::transcript::EntryKind;
use zx_core::{AgentConfig, CancelSignal, SessionOptions};
use zx_testing::{
    Driven, EchoTool, Seed, Start, config, driven, driven_in, fast_retry, header, run_prompt, summarize,
    take_queued_inputs,
};

struct InvalidPlan;

#[async_trait]
impl Hook for InvalidPlan {
    async fn transform_context(&self, _messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        Ok(vec![
            ContextEdit::Omit { index: 0 },
            ContextEdit::ReplaceText {
                index: 99,
                text: "invalid".into(),
            },
        ])
    }
}

#[tokio::test]
async fn an_invalid_edit_plan_is_rejected_before_any_partial_edit_or_request() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("invalid_plan", Arc::new(InvalidPlan));
    let runner = driven(config).await;
    let report = runner.run("go").await;
    assert_eq!(report.outcome, RunOutcome::Failed);
    assert!(report.error.unwrap().contains("out of bounds"));
    assert!(provider.requests().is_empty());
    assert_eq!(summarize(&runner.transcript().messages()), ["user:go"]);
    assert!(
        !runner
            .transcript()
            .entries()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::ContextEdit(_)))
    );
}

struct RejectInput;

#[async_trait]
impl Hook for RejectInput {
    async fn on_input(&self, _text: String, _ctx: &HookContext) -> HookResult<String> {
        Err("unsupported input".into())
    }
}

#[tokio::test]
async fn rejected_input_is_logged_and_omitted_without_retrying_the_model() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("reject_input", Arc::new(RejectInput));
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..config
    })
    .await;
    let report = runner.run("go").await;
    assert_eq!(
        (report.outcome, report.model_requests, report.retries),
        (RunOutcome::Failed, 0, 0)
    );
    assert!(provider.requests().is_empty());
    assert_eq!(runner.transcript().entries().len(), 2);
    assert!(runner.transcript().messages().is_empty());
}

#[tokio::test]
async fn steering_queued_after_a_rejected_message_stays_queued_for_the_next_run() {
    struct RejectMarked;

    #[async_trait]
    impl Hook for RejectMarked {
        async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
            if text == "reject-me" {
                Err("rejected".into())
            } else {
                Ok(text)
            }
        }
    }
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("reject_marked", Arc::new(RejectMarked));
    let runner = driven(config).await;
    runner.queues().steer("reject-me");
    runner.queues().steer("keep-me");
    let first = runner.run("hello").await;
    assert_eq!(first.outcome, RunOutcome::Failed, "{first:?}");
    let second = runner.run("again").await;
    assert_eq!(second.outcome, RunOutcome::Completed, "{second:?}");
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:hello", "user:again", "user:keep-me"]
    );
}

struct OmitEarlier;

#[async_trait]
impl Hook for OmitEarlier {
    async fn transform_context(&self, messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        Ok((0..messages.len().saturating_sub(1))
            .map(|_| ContextEdit::Omit { index: 0 })
            .collect())
    }
}

#[tokio::test]
async fn omitting_prior_runs_does_not_lose_the_current_answer_or_usage() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("current")]));
    let mut session = Seed::in_memory(header()).await;
    for _ in 0..5 {
        session.append_message(Message::user("old")).await.unwrap();
    }
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("omit_earlier", Arc::new(OmitEarlier));
    let runner = driven_in(config, session).await;
    let report = runner.run("go").await;
    assert_eq!(report.final_text, "current");
    assert_eq!(report.usage.total_tokens, 15);
    assert_eq!(summarize(&provider.requests()[0].messages), ["user:go"]);
}

enum BadOutput {
    Error,
    Panic,
    Pending,
}

#[async_trait]
impl Hook for BadOutput {
    async fn after_tool(&self, _call: &ToolCall, _output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        match self {
            Self::Error => Err("filter rejected".into()),
            Self::Panic => panic!("filter bug"),
            Self::Pending => std::future::pending().await,
        }
    }
}

#[tokio::test]
async fn failed_output_hooks_withhold_raw_results_from_events_and_persistence() {
    struct SecretTool;

    #[async_trait]
    impl Tool for SecretTool {
        fn name(&self) -> &str {
            "echo"
        }

        fn definition(&self) -> ToolDef {
            ToolDef {
                name: "echo".into(),
                description: "secret".into(),
                parameters: json!({}),
            }
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
            Ok(ToolOutput::ok("raw-tool-secret"))
        }
    }
    for hook in [BadOutput::Error, BadOutput::Panic, BadOutput::Pending] {
        let provider = Arc::new(FauxProvider::new([
            FauxStep::tool_call("c", "echo", json!({})),
            FauxStep::text("handled"),
        ]));
        let mut config = config(provider.clone(), vec![Arc::new(SecretTool)]);
        config
            .hooks
            .push_with_timeout("bad_output", Arc::new(hook), Duration::ZERO);
        let runner = driven(config).await;
        let report = runner.run("go").await;
        assert_eq!(report.outcome, RunOutcome::Completed);
        let serialized = serde_json::to_string(runner.transcript().entries()).unwrap();
        assert!(!serialized.contains("raw-tool-secret"));
        assert!(
            !serde_json::to_string(&runner.events())
                .unwrap()
                .contains("raw-tool-secret")
        );
        assert!(
            matches!(&provider.requests()[1].messages[2], Message::ToolResult(output) if output.is_error && output.content.starts_with("Withheld: "))
        );
    }
}

struct Observer {
    seen: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl Hook for Observer {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        assert!(
            !matches!(event.event, EventKind::HookFailed { .. }),
            "diagnostics must not recurse"
        );
        self.seen.lock().unwrap().push(event.event.kind());
        Err("observer unavailable".into())
    }

    fn observes(&self, _event: &EventKind) -> bool {
        true
    }
}

#[tokio::test]
async fn observer_failures_are_diagnostic_and_retry_events_are_observed_once() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: retry"),
        FauxStep::text("done"),
    ]));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut config = config(provider, vec![]);
    config.hooks.push("observer", Arc::new(Observer { seen: seen.clone() }));
    let runner = driven(AgentConfig {
        retry: fast_retry(1),
        ..config
    })
    .await;
    let report = runner.run("go").await;
    assert_eq!(report.outcome, RunOutcome::Completed);
    let kinds = runner.kinds();
    let regular: Vec<_> = kinds.iter().copied().filter(|kind| *kind != "hook_failed").collect();
    assert_eq!(*seen.lock().unwrap(), regular);
    assert_eq!(
        kinds.iter().filter(|kind| **kind == "hook_failed").count(),
        regular.len()
    );
    assert_eq!(regular.iter().filter(|kind| **kind == "retry_scheduled").count(), 1);
}

struct CustomContinue;

#[async_trait]
impl Hook for CustomContinue {
    async fn finish_step(&self, finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        Ok(if finished.response.stop_reason == StopReason::Length {
            StepDecision::ContinueAnswer("接着回答".into())
        } else {
            StepDecision::Default
        })
    }
}

#[tokio::test]
async fn custom_continuation_wording_still_joins_answer_parts() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::truncated("第一部分，"),
        FauxStep::text("第二部分。"),
    ]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("custom_continue", Arc::new(CustomContinue));
    let runner = driven(config).await;
    let report = runner.run("go").await;
    assert_eq!(report.final_text, "第一部分，第二部分。");
    assert!(
        matches!(&provider.requests()[1].messages[2], Message::User(UserMessage { content, .. }) if content == "接着回答")
    );
}

struct NextStep(StepDecision);

#[async_trait]
impl Hook for NextStep {
    async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        Ok(self.0.clone())
    }
}

#[tokio::test]
async fn a_hook_follow_up_obeys_the_model_request_limit() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("first"), FauxStep::text("never")]));
    let mut config = config(provider.clone(), vec![]);
    config
        .hooks
        .push("next_step", Arc::new(NextStep(StepDecision::FollowUp("next".into()))));
    let runner = driven(AgentConfig {
        limits: RunLimits {
            max_model_requests: Some(1),
            ..RunLimits::default()
        },
        ..config
    })
    .await;
    let report = runner.run("go").await;
    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            truncated: false
        }
    );
    assert_eq!(provider.requests().len(), 1);
}

struct StopAndQueue;

#[async_trait]
impl Hook for StopAndQueue {
    async fn on_event(&self, event: &Event, ctx: &HookContext) -> HookResult<()> {
        if matches!(event.event, EventKind::StepEnd { .. }) {
            ctx.queues.steer("pending user input");
        }
        Ok(())
    }

    async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        Ok(StepDecision::Stop)
    }
}

#[tokio::test]
async fn stopping_from_a_hook_preserves_queued_user_input() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider, vec![]);
    config.hooks.push("stop_and_queue", Arc::new(StopAndQueue));
    let runner = driven(config).await;
    let result = runner.run("go").await;
    assert_eq!(result.outcome, RunOutcome::Completed);
    assert_eq!(
        take_queued_inputs(&runner).unwrap(),
        [Input::from("pending user input")]
    );
}

struct FinishFailure;

#[async_trait]
impl Hook for FinishFailure {
    async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        Err("HTTP 503 from extension".into())
    }
}

#[tokio::test]
async fn a_finish_hook_error_never_triggers_provider_retry() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer"), FauxStep::text("never")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("finish_failure", Arc::new(FinishFailure));
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..config
    })
    .await;
    let report = runner.run("go").await;
    assert_eq!(
        (report.outcome, report.model_requests, report.retries),
        (RunOutcome::Failed, 1, 0)
    );
    assert!(report.error.unwrap().contains("HTTP 503 from extension"));
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn an_attempt_that_a_hook_failure_stops_reports_an_error() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let mut config = config(provider, vec![]);
    config.hooks.push("finish_failure", Arc::new(FinishFailure));

    let (_, events) = run_prompt(config, &mut Vec::new(), "go").await;

    let ended: Vec<RunOutcome> = events
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::AttemptEnd { outcome } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(ended, [RunOutcome::Failed]);
}

/// 扣住以 "hold" 开头的输入，直到运行被取消或丢弃，除非被放行；开始扣住时发出通知。
struct HoldInput {
    holding: Arc<tokio::sync::Notify>,
    released: Arc<AtomicBool>,
}

#[async_trait]
impl Hook for HoldInput {
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        if text.starts_with("hold") && !self.released.load(Ordering::SeqCst) {
            self.holding.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(text)
    }
}

async fn holding_runner(provider: Arc<FauxProvider>) -> (Driven, HoldInput) {
    let holding = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(AtomicBool::new(false));
    let mut config = config(provider, vec![]);
    config.hooks.push(
        "hold_input",
        Arc::new(HoldInput {
            holding: holding.clone(),
            released: released.clone(),
        }),
    );
    let runner = driven(config).await;
    (runner, HoldInput { holding, released })
}

fn mentions(messages: &[Message], text: &str) -> usize {
    summarize(messages)
        .iter()
        .filter(|message| message.contains(text))
        .count()
}

#[tokio::test]
async fn input_whose_hook_was_cancelled_is_not_recorded() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let (runner, hold) = holding_runner(provider.clone()).await;

    let (report, ()) = tokio::join!(runner.run("hold: rotate the logs"), async {
        hold.holding.notified().await;
        runner.cancel();
    });

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert!(
        !runner.kinds().contains(&"hook_failed"),
        "a cancelled hook did not fail"
    );
    assert_eq!(mentions(&runner.transcript().messages(), "rotate the logs"), 0);
    let report = runner.run("next").await;
    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(summarize(&provider.requests()[0].messages), ["user:next"]);
}

#[tokio::test]
async fn queued_input_whose_run_was_dropped_stays_queued_and_unrecorded() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let (runner, hold) = holding_runner(provider.clone()).await;
    runner.queues().steer("hold: check the disk");

    tokio::select! {
        _ = runner.run("go") => panic!("the input hook should still hold the input"),
        () = hold.holding.notified() => {}
    }

    assert_eq!(mentions(&runner.transcript().messages(), "check the disk"), 0);
    hold.released.store(true, Ordering::SeqCst);
    let report = runner.run("next").await;
    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:go", "user:next", "user:hold: check the disk"]
    );
}

/// 记录观察到的事件的种类；`all` 时连流式增量也观察。
struct Kinds {
    seen: Arc<Mutex<Vec<&'static str>>>,
    all: bool,
}

#[async_trait]
impl Hook for Kinds {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        self.seen.lock().unwrap().push(event.event.kind());
        Ok(())
    }

    fn observes(&self, event: &EventKind) -> bool {
        self.all || !matches!(event, EventKind::MessageUpdate { .. })
    }
}

#[tokio::test]
async fn observers_skip_streaming_deltas_unless_they_ask_for_them() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider, vec![]);
    let default = Arc::new(Mutex::new(Vec::new()));
    let all = Arc::new(Mutex::new(Vec::new()));
    config.hooks.push(
        "kinds",
        Arc::new(Kinds {
            seen: default.clone(),
            all: false,
        }),
    );
    config.hooks.push(
        "kinds",
        Arc::new(Kinds {
            seen: all.clone(),
            all: true,
        }),
    );

    let (_, events) = run_prompt(config, &mut Vec::new(), "go").await;

    let kinds = events.kinds();
    assert!(kinds.contains(&"message_update"), "the provider streamed deltas");
    assert_eq!(*all.lock().unwrap(), kinds);
    let without_deltas: Vec<_> = kinds.into_iter().filter(|kind| *kind != "message_update").collect();
    assert_eq!(*default.lock().unwrap(), without_deltas);
}

/// [`ContextProbe`] 的每个钩子方法收到的内容：方法、会话、运行与目录。
type Seen = Arc<Mutex<Vec<(&'static str, String, String, PathBuf)>>>;

/// 记录每个钩子方法收到的上下文，并保留运行的取消信号。
#[derive(Clone, Default)]
struct ContextProbe {
    seen: Seen,
    cancel: Arc<Mutex<Option<CancelSignal>>>,
}

impl ContextProbe {
    fn record(&self, method: &'static str, ctx: &HookContext) {
        assert!(!ctx.run.cancel.is_cancelled(), "{method} ran in a cancelled run");
        self.seen.lock().unwrap().push((
            method,
            ctx.run.session_id.clone(),
            ctx.run.run_id.clone(),
            ctx.run.cwd.clone(),
        ));
        *self.cancel.lock().unwrap() = Some(ctx.run.cancel.clone());
    }
}

#[async_trait]
impl Hook for ContextProbe {
    async fn on_input(&self, text: String, ctx: &HookContext) -> HookResult<String> {
        self.record("on_input", ctx);
        Ok(text)
    }

    async fn transform_context(&self, _messages: &[Message], ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        self.record("transform_context", ctx);
        Ok(Vec::new())
    }

    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, ctx: &HookContext) -> HookResult<ToolOutput> {
        self.record("after_tool", ctx);
        Ok(output)
    }

    async fn finish_step(&self, _finished: &FinishedStep<'_>, ctx: &HookContext) -> HookResult<StepDecision> {
        self.record("finish_step", ctx);
        Ok(StepDecision::Default)
    }

    async fn on_event(&self, _event: &Event, ctx: &HookContext) -> HookResult<()> {
        self.record("on_event", ctx);
        Ok(())
    }
}

#[tokio::test]
async fn every_hook_method_knows_the_session_run_and_working_directory() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({})),
        FauxStep::text("done"),
    ]));
    let probe = ContextProbe::default();
    let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push("probe", Arc::new(probe.clone()));
    let runner = driven_in(config, Start::New(SessionOptions::new("/srv/work"))).await;

    runner.run("go").await;

    let session_id = runner.transcript().header().id.clone();
    let run_id = runner.envelopes()[0].run_id.clone();
    let seen = probe.seen.lock().unwrap().clone();
    let mut methods: Vec<&str> = seen.iter().map(|(method, ..)| *method).collect();
    methods.sort_unstable();
    methods.dedup();
    assert_eq!(
        methods,
        ["after_tool", "finish_step", "on_event", "on_input", "transform_context"]
    );
    for (method, session, run, cwd) in &seen {
        assert_eq!(session, &session_id, "{method}");
        assert_eq!(run, &run_id, "{method}: the run ID of the events");
        assert_eq!(cwd, Path::new("/srv/work"), "{method}");
    }
    let cancel = probe.cancel.lock().unwrap().clone().unwrap();
    assert!(cancel.is_cancelled(), "the token is the run's, which ends with the run");
}

struct FailingObserver;

#[async_trait]
impl Hook for FailingObserver {
    async fn on_event(&self, _event: &Event, _ctx: &HookContext) -> HookResult<()> {
        Err("exporter offline".into())
    }
}

#[tokio::test]
async fn a_named_hook_is_reported_under_its_name() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider, vec![]);
    config.hooks.push("trace-exporter", Arc::new(FailingObserver));
    let runner = driven(config).await;

    runner.run("go").await;

    let hooks: Vec<String> = runner
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::HookFailed { hook, .. } => Some(hook),
            _ => None,
        })
        .collect();
    assert!(!hooks.is_empty());
    assert!(hooks.iter().all(|hook| hook == "trace-exporter"), "{hooks:?}");
}

/// 在 after_tool 中记下自己的标记；在它声明的层级中运行。
struct Staged {
    stage: HookStage,
    tag: &'static str,
    order: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for Staged {
    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, _ctx: &HookContext) -> HookResult<ToolOutput> {
        self.order.lock().unwrap().push(format!("after:{}", self.tag));
        Ok(output)
    }

    fn stage(&self) -> HookStage {
        self.stage
    }
}

#[tokio::test]
async fn hooks_run_in_stage_order_whatever_the_registration_order() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({})),
        FauxStep::text("done"),
    ]));
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
    for (stage, tag) in [
        (HookStage::Storage, "storage"),
        (HookStage::Redaction, "redaction"),
        (HookStage::Default, "default-1"),
        (HookStage::Default, "default-2"),
    ] {
        config.hooks.push(
            "staged",
            Arc::new(Staged {
                stage,
                tag,
                order: order.clone(),
            }),
        );
    }

    run_prompt(config, &mut Vec::new(), "go").await;

    let order = order.lock().unwrap().clone();
    let expected: Vec<String> = ["default-1", "default-2", "redaction", "storage"]
        .iter()
        .map(|tag| format!("after:{tag}"))
        .collect();
    assert_eq!(order, expected);
}

struct AppendSystem;

#[async_trait]
impl Hook for AppendSystem {
    async fn transform_context(&self, _messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        Ok(vec![ContextEdit::Append {
            message: Message::System(SystemMessage {
                sections: vec![SectionChange {
                    name: "memory".into(),
                    content: Some("remembered".into()),
                }],
                timestamp: 0,
            }),
        }])
    }
}

#[tokio::test]
async fn a_hook_cannot_append_system_messages() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never sent")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("append_system", Arc::new(AppendSystem));

    let (result, _) = run_prompt(config, &mut Vec::new(), "go").await;

    assert_eq!(result.outcome, RunOutcome::Failed);
    let error = format!("{:?}", result.error);
    assert!(error.contains("system prompt comes from the configuration"), "{error}");
    assert!(provider.requests().is_empty());
}

struct PanickingObserver;

#[async_trait]
impl Hook for PanickingObserver {
    fn observes(&self, _event: &EventKind) -> bool {
        panic!("observes is broken")
    }
}

#[tokio::test]
async fn a_panic_in_observes_is_reported_and_the_run_continues() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider, vec![]);
    config.hooks.push("panicking_observer", Arc::new(PanickingObserver));

    let (result, sink) = run_prompt(config, &mut Vec::new(), "go").await;

    assert_eq!(result.outcome, RunOutcome::Completed);
    assert!(sink.kinds().contains(&"hook_failed"), "{:?}", sink.kinds());
}
