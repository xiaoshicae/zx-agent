//! 没有结果的调用：有副作用的调用在执行前记下它已开始；崩溃、丢弃或取消打断的运行留下的每个调用，
//! 都得到说明它执行到哪一步的结果，且不重新执行。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{AssistantMessage, Message, Role, StopReason, ToolCall, ToolResultMessage};
use zx_core::RunContext;
use zx_core::events::{EventKind, Interruption, RunOutcome};
use zx_core::hooks::Hook;
use zx_core::policy::{ApprovalMode, PolicyDecision, ToolPolicy};
use zx_core::tools::{Effects, ExecutionMode, Tool, ToolContext, ToolOutput};
use zx_core::transcript::EntryKind;
use zx_testing::{Driven, EchoTool, Seed, Start, config, driven, driven_in, header, tool_call_block};

/// 报告它执行时会话的存储里有多少条开始记录。
struct StartProbe {
    name: &'static str,
    effects: Effects,
    mode: ExecutionMode,
    stored: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for StartProbe {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> String {
        "Test tool".to_string()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn effects(&self) -> Effects {
        self.effects
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.mode
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        Ok(ToolOutput::ok(self.stored.load(Ordering::SeqCst).to_string()))
    }
}

/// 一次运行执行 `calls` 时，每个调用看到存下了多少条开始记录，以及存下的开始记录。`write` 有副作用，
/// `read` 没有，都以 `mode` 执行。
async fn starts_seen(mode: ExecutionMode, calls: &[(&str, &str)]) -> (Vec<String>, Vec<(String, String)>) {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_calls(calls.iter().map(|(id, name)| (*id, *name, json!({}))).collect()),
        FauxStep::text("done"),
    ]));
    let stored = Arc::new(AtomicUsize::new(0));
    let probe = |name, effects| -> Arc<dyn Tool> {
        let stored = stored.clone();
        Arc::new(StartProbe {
            name,
            effects,
            mode,
            stored,
        })
    };
    let tools = vec![probe("write", Effects::SideEffects), probe("read", Effects::ReadOnly)];
    let counted = stored.clone();
    let session = Start::with_records(move |_, record| {
        if record.contains(r#""type":"tool_call_started""#) {
            counted.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    });
    let runner = driven_in(config(provider.clone(), tools), session).await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let seen = results(&provider.requests()[1].messages);
    let starts = runner
        .transcript()
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::ToolCallStarted(started) => Some((started.tool_call_id.clone(), started.tool_name.clone())),
            _ => None,
        })
        .collect();
    (seen.into_iter().map(|(_, content, _)| content).collect(), starts)
}

/// 统计执行次数；恢复绝不能重新执行调用。
struct Counted {
    name: &'static str,
    effects: Effects,
    runs: AtomicUsize,
}

impl Counted {
    fn new(name: &'static str, effects: Effects) -> Arc<Self> {
        Arc::new(Self {
            name,
            effects,
            runs: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Tool for Counted {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> String {
        "Test tool".to_string()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn effects(&self) -> Effects {
        self.effects
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok("ran"))
    }
}

/// 发出已开始的信号，然后一直等到它的 future 被丢弃。
struct Hang {
    started: Notify,
    effects: Effects,
}

impl Hang {
    fn new(effects: Effects) -> Arc<Self> {
        Arc::new(Self {
            started: Notify::new(),
            effects,
        })
    }
}

#[async_trait]
impl Tool for Hang {
    fn name(&self) -> &str {
        "hang"
    }

    fn description(&self) -> String {
        "Test tool".to_string()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn effects(&self) -> Effects {
        self.effects
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<ToolOutput, String> {
        self.started.notify_one();
        std::future::pending().await
    }
}

/// 请求了 `calls` 的回答，以 `(id, name)` 给出。
fn answer(calls: &[(&str, &str)]) -> Message {
    let calls = calls.iter().map(|(id, name)| tool_call_block(id, name, json!({})));
    Message::Assistant(AssistantMessage::new(
        "faux",
        "test-model",
        StopReason::ToolUse,
        calls.collect(),
    ))
}

fn result(id: &str, name: &str, content: &str) -> Message {
    Message::ToolResult(ToolResultMessage {
        tool_call_id: id.into(),
        tool_name: name.into(),
        content: content.into(),
        images: Vec::new(),
        is_error: false,
        timestamp: 0,
        duration_ms: None,
        details: None,
        usage: None,
    })
}

/// `messages` 中的工具结果，以 `(tool call id, content, is_error)` 表示。
fn results(messages: &[Message]) -> Vec<(String, String, bool)> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((result.tool_call_id.clone(), result.content.clone(), result.is_error)),
            Message::System(_) | Message::User(_) | Message::Assistant(_) => None,
        })
        .collect()
}

fn recovered(events: &[EventKind]) -> Vec<(String, Interruption)> {
    events
        .iter()
        .filter_map(|event| match event {
            EventKind::ToolCallRecovered {
                tool_call_id, state, ..
            } => Some((tool_call_id.clone(), *state)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn each_start_is_stored_before_its_call_runs_and_reads_are_not_recorded() {
    let calls = [("c1", "write"), ("c2", "read"), ("c3", "write")];

    let (seen, starts) = starts_seen(ExecutionMode::Sequential, &calls).await;

    // 每个调用看到的是到当时为止记录的开始记录：有副作用时包括它自己的。
    assert_eq!(seen, ["1", "1", "2"]);
    let recorded = [("c1", "write"), ("c3", "write")].map(|(id, name)| (id.to_string(), name.to_string()));
    assert_eq!(starts, recorded);
}

#[tokio::test]
async fn a_parallel_batch_records_every_start_before_any_call_runs() {
    let calls = [("c1", "write"), ("c2", "write"), ("c3", "read")];

    let (seen, _) = starts_seen(ExecutionMode::Parallel, &calls).await;

    assert_eq!(seen, ["2", "2", "2"]);
}

#[tokio::test]
async fn an_interrupted_batch_gets_results_and_no_call_runs_again() {
    // 崩溃留下的状态：c1 已完成，c2 已开始，c3 与 c4 从未执行，c5 的工具已不存在。
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("fix it")).await.unwrap();
    seed.append_message(answer(&[
        ("c1", "write"),
        ("c2", "write"),
        ("c3", "write"),
        ("c4", "read"),
        ("c5", "gone"),
    ]))
    .await
    .unwrap();
    seed.record_tool_call_started("c1", "write").await.unwrap();
    seed.record_tool_call_started("c2", "write").await.unwrap();
    seed.append_message(result("c1", "write", "written")).await.unwrap();
    let stored = seed.stored();
    let write = Counted::new("write", Effects::SideEffects);
    let read = Counted::new("read", Effects::ReadOnly);
    let tools: Vec<Arc<dyn Tool>> = vec![write.clone(), read.clone()];
    let provider = Arc::new(FauxProvider::new([FauxStep::text("checked")]));
    let runner = driven_in(config(provider.clone(), tools), seed).await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(write.runs.load(Ordering::SeqCst) + read.runs.load(Ordering::SeqCst), 0);
    assert_eq!(
        recovered(&runner.events()),
        [
            ("c2".into(), Interruption::Started),
            ("c3".into(), Interruption::NotStarted),
            ("c4".into(), Interruption::ReadOnly),
            ("c5".into(), Interruption::StartUnknown),
        ]
    );
    let sent = &provider.requests()[0].messages;
    // 结果紧跟在各自的调用之后，位于新输入之前。
    let roles: Vec<Role> = sent.iter().map(Message::role).collect();
    assert_eq!(
        roles,
        [
            Role::User,
            Role::Assistant,
            Role::ToolResult,
            Role::ToolResult,
            Role::ToolResult,
            Role::ToolResult,
            Role::ToolResult,
            Role::User
        ]
    );
    let results = results(sent);
    assert_eq!(results[0], ("c1".into(), "written".into(), false));
    let expected = [
        "Result unknown: this call started",
        "Not executed",
        "No result: the agent stopped before this read-only call finished",
        "Result unknown: the agent stopped before this call's result was recorded, and whether the call started was not recorded",
    ];
    for ((_, content, is_error), prefix) in results[1..].iter().zip(expected) {
        assert!(content.starts_with(prefix), "{content}");
        assert!(is_error, "{content}");
    }
    // 已经存下，所以下一次运行没有需要恢复的东西。
    assert!(stored.snapshot().await.interrupted_tool_calls().is_empty());
}

#[tokio::test]
async fn calls_of_a_failed_or_cancelled_answer_are_reported_as_not_executed() {
    for stop_reason in [StopReason::Error, StopReason::Aborted] {
        let mut seed = Seed::in_memory(header()).await;
        seed.append_message(Message::user("fix it")).await.unwrap();
        let Message::Assistant(mut failed) = answer(&[("c1", "write"), ("c2", "read")]) else {
            panic!("answer builds an assistant message");
        };
        failed.stop_reason = stop_reason;
        seed.append_message(Message::Assistant(failed)).await.unwrap();
        let write = Counted::new("write", Effects::SideEffects);
        let read = Counted::new("read", Effects::ReadOnly);
        let tools: Vec<Arc<dyn Tool>> = vec![write.clone(), read.clone()];
        let provider = Arc::new(FauxProvider::new([FauxStep::text("checked")]));
        let runner = driven_in(config(provider.clone(), tools), seed).await;

        let report = runner.run("continue").await;

        assert_eq!(report.outcome, RunOutcome::Completed, "{stop_reason:?}");
        assert_eq!(write.runs.load(Ordering::SeqCst) + read.runs.load(Ordering::SeqCst), 0);
        // 无论副作用如何，循环都从不执行这种回答中的调用。
        assert_eq!(
            recovered(&runner.events()),
            [
                ("c1".into(), Interruption::NotStarted),
                ("c2".into(), Interruption::NotStarted)
            ],
            "{stop_reason:?}"
        );
        let results = results(&provider.requests()[0].messages);
        assert_eq!(results.len(), 2, "{stop_reason:?}");
        for (_, content, is_error) in &results {
            assert!(content.starts_with("Not executed"), "{content}");
            assert!(is_error, "{content}");
        }
    }
}

#[tokio::test]
async fn the_recovery_event_follows_the_recorded_result() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("fix it")).await.unwrap();
    seed.append_message(answer(&[("c1", "write")])).await.unwrap();
    let tools: Vec<Arc<dyn Tool>> = vec![Counted::new("write", Effects::SideEffects)];
    let provider = Arc::new(FauxProvider::new([FauxStep::text("checked")]));
    let runner = driven_in(config(provider, tools), seed).await;

    runner.run("continue").await;

    let events = runner.events();
    let recorded = events
        .iter()
        .position(|event| {
            matches!(
                event,
                EventKind::MessageEnd {
                    message: Message::ToolResult(_),
                    ..
                }
            )
        })
        .unwrap();
    let reported = events
        .iter()
        .position(|event| matches!(event, EventKind::ToolCallRecovered { .. }))
        .unwrap();
    assert!(recorded < reported, "{events:?}");
}

#[tokio::test]
async fn a_dropped_run_is_recovered_by_the_next_prompt() {
    let hang = Hang::new(Effects::SideEffects);
    let tools: Vec<Arc<dyn Tool>> = vec![hang.clone()];
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "hang", json!({})),
        FauxStep::text("checked"),
    ]));
    let session = driven(config(provider.clone(), tools)).await;
    {
        let mut running = Box::pin(session.prompt("start"));
        tokio::select! {
            () = hang.started.notified() => {}
            _ = &mut running => panic!("the run ended before its tool started"),
        }
        // 丢弃运行的 future 会在记录结果之前停止它。
    }

    let report = session.prompt("again").await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed);
    let results = results(&provider.requests()[1].messages);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].1.starts_with("Result unknown: this call started"),
        "{results:?}"
    );
}

/// 什么都不改变：与工具并列的一个钩子，就像每个程序都会注册一些钩子一样。
struct Unchanged;

impl Hook for Unchanged {}

/// 在运行的 `hang` 调用执行时取消运行，然后返回下一个请求发送的结果。被取消的运行不等待任何钩子，
/// 所以即使注册了钩子，结果也是内核自己给出的。
async fn result_after_cancelling_a_running_call(effects: Effects) -> (String, bool) {
    let hang = Hang::new(effects);
    let tools: Vec<Arc<dyn Tool>> = vec![hang.clone()];
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "hang", json!({})),
        FauxStep::text("checked"),
    ]));
    let mut config = config(provider.clone(), tools);
    config.hooks.push("unchanged", Arc::new(Unchanged));
    let session = driven(config).await;
    {
        let mut running = Box::pin(session.prompt("start"));
        tokio::select! {
            () = hang.started.notified() => {}
            _ = &mut running => panic!("the run ended before its tool started"),
        }
        session.cancel();
        assert_eq!(running.await.unwrap().outcome, RunOutcome::Cancelled);
    }
    assert!(!hook_failed(&session.events()), "{:?}", session.events());
    let report = session.prompt("again").await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Completed);
    let results = results(&provider.requests()[1].messages);
    assert_eq!(results.len(), 1, "{results:?}");
    let (_, content, is_error) = results.into_iter().next().unwrap();
    (content, is_error)
}

#[tokio::test]
async fn a_call_with_side_effects_cancelled_while_running_is_reported_as_possibly_applied() {
    let (content, is_error) = result_after_cancelling_a_running_call(Effects::SideEffects).await;
    // 调用在被取消时正在执行，所以模型不能认为它什么都没做。
    assert!(content.contains("may have changed state"), "{content}");
    assert!(is_error);
}

#[tokio::test]
async fn a_read_only_call_cancelled_while_running_is_reported_as_harmless() {
    let (content, is_error) = result_after_cancelling_a_running_call(Effects::ReadOnly).await;
    assert!(content.contains("changed nothing"), "{content}");
    assert!(is_error);
}

fn hook_failed(events: &[EventKind]) -> bool {
    events.iter().any(|event| matches!(event, EventKind::HookFailed { .. }))
}

/// 工具 `ask` 的调用要问人，其他的放行。
struct AsksForAsk;

#[async_trait]
impl ToolPolicy for AsksForAsk {
    async fn check(&self, call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        match call.name.as_str() {
            "ask" => PolicyDecision::Ask("needs a person".into()),
            _ => PolicyDecision::Allow,
        }
    }
}

/// 带 `tools` 和一个钩子的会话：其策略对工具 `ask` 询问人，且运行一询问就被取消，没有人回答。
async fn cancelled_as_it_asks(provider: Arc<FauxProvider>, tools: Vec<Arc<dyn Tool>>) -> Driven {
    let mut config = config(provider, tools);
    config.hooks.push("unchanged", Arc::new(Unchanged));
    config.policies.push("asks", Arc::new(AsksForAsk));
    config.approval_mode = ApprovalMode::Wait(Duration::from_secs(60));
    let session = driven(config).await;
    session.cancelling_at(|event| matches!(event, EventKind::ApprovalRequested(_)))
}

/// 在运行询问三个调用中的第一个时取消运行（这批调用以 `mode` 执行），然后返回会话中保存的结果。
/// 第一个之后的调用还没有被检查。
async fn results_of_a_batch_cancelled_at_its_first_call(mode: ExecutionMode) -> Vec<(String, String, bool)> {
    let act = Counted::new("act", Effects::SideEffects);
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(EchoTool::new("ask")),
        act.clone(),
        Arc::new(StartProbe {
            name: "probe",
            effects: Effects::ReadOnly,
            mode,
            stored: Arc::default(),
        }),
    ];
    let provider = Arc::new(FauxProvider::new([FauxStep::tool_calls(vec![
        ("c1", "ask", json!({})),
        ("c2", "act", json!({})),
        ("c3", "probe", json!({})),
    ])]));
    let session = cancelled_as_it_asks(provider, tools).await;

    let report = session.run("start").await;

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert_eq!(act.runs.load(Ordering::SeqCst), 0);
    assert!(!hook_failed(&session.events()), "{:?}", session.events());
    results(&session.transcript().messages())
}

/// 回答中的每个调用都有一个结果，说明运行在该调用开始之前就被取消了。
fn assert_none_started(results: &[(String, String, bool)]) {
    let ids: Vec<&str> = results.iter().map(|(id, _, _)| id.as_str()).collect();
    assert_eq!(ids, ["c1", "c2", "c3"], "{results:?}");
    for (_, content, is_error) in results {
        assert!(content.starts_with("Not executed: the run was cancelled"), "{content}");
        assert!(is_error);
    }
}

#[tokio::test]
async fn a_cancelled_run_records_a_result_for_every_call_of_a_parallel_batch() {
    assert_none_started(&results_of_a_batch_cancelled_at_its_first_call(ExecutionMode::Parallel).await);
}

#[tokio::test]
async fn a_cancelled_run_records_a_result_for_every_call_of_a_sequential_batch() {
    assert_none_started(&results_of_a_batch_cancelled_at_its_first_call(ExecutionMode::Sequential).await);
}

#[tokio::test]
async fn a_run_cancelled_while_a_call_waits_for_approval_starts_no_call() {
    let act = Arc::new(EchoTool::new("act"));
    let tools: Vec<Arc<dyn Tool>> = vec![act.clone(), Arc::new(EchoTool::new("ask"))];
    let provider = Arc::new(FauxProvider::new([FauxStep::tool_calls(vec![
        ("c1", "act", json!({})),
        ("c2", "ask", json!({})),
    ])]));
    // 没有人回答：运行在询问第二个调用时立即被取消。
    let session = cancelled_as_it_asks(provider, tools).await;

    let report = session.run("start").await;

    // 是被取消而不是被拒绝：两个调用都没有执行，所以都没有开始记录，
    // 两个结果都用内核的措辞说明这一点，没有钩子会扣下它们。
    assert_eq!((report.outcome, report.denied_calls), (RunOutcome::Cancelled, 0));
    assert_eq!(act.calls.load(Ordering::SeqCst), 0);
    let transcript = session.transcript();
    let started = transcript
        .entries()
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::ToolCallStarted(_)))
        .count();
    assert_eq!(started, 0);
    let results = results(&transcript.messages());
    assert_eq!(results.len(), 2, "{results:?}");
    for (_, content, is_error) in &results {
        assert!(content.starts_with("Not executed: the run was cancelled"), "{content}");
        assert!(is_error);
    }
    assert!(!hook_failed(&session.events()), "{:?}", session.events());
}
