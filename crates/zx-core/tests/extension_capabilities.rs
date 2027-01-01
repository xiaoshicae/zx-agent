//! 钩子与宿主在运行时能做的事：给模型发消息、记录状态、改变提供给模型的工具；
//! 以及排队的输入如何被取走。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use serde_json::json;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, ToolCall, UserMessage, UserMessageKind};
use zx_core::AgentConfig;
use zx_core::events::{Event, EventKind, RunOutcome};
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::input::{Input, QueueMode};
use zx_core::session::SessionError;
use zx_core::tools::ToolOutput;
use zx_core::transcript::EntryKind;
use zx_testing::{
    Driven, EchoTool, NotifyingProvider, Seed, StoredSession, config, custom_type, driven, driven_in, header, note,
    replayed_requests, summarize,
};

/// 以 `config` 运行的会话，连同它在存储中的位置。
async fn stored_session(config: AgentConfig) -> (Driven, StoredSession) {
    let seed = Seed::in_memory(header()).await;
    let stored = seed.stored();
    let session = driven_in(config, seed).await;
    (session, stored)
}

async fn kinds(stored: &StoredSession) -> Vec<&'static str> {
    stored
        .snapshot()
        .await
        .entries()
        .iter()
        .map(|entry| entry.kind.name())
        .collect()
}

fn tool_names(provider: &FauxProvider, request: usize) -> Vec<String> {
    provider.requests()[request]
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// 每个工具结果之后：给模型发一条备注并记录状态。
struct Reminder;

#[async_trait]
impl Hook for Reminder {
    async fn after_tool(&self, call: &ToolCall, output: ToolOutput, ctx: &HookContext) -> HookResult<ToolOutput> {
        ctx.queues.steer(Input::Custom(note(&format!("{} ran", call.name))));
        ctx.queues
            .append_custom_entry(custom_type("calls"), json!({"id": call.id}));
        Ok(output)
    }
}

#[tokio::test]
async fn a_hook_sends_the_model_a_message_and_records_state_during_the_run() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("done"),
    ]));
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push("reminder", Arc::new(Reminder));
    let (session, stored) = stored_session(config).await;

    let report = session.prompt("go").await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed);
    // 下一个请求在工具结果之后看到这条备注，作为用户消息。
    assert_eq!(
        summarize(&provider.requests()[1].messages),
        ["user:go", "assistant:calls[c1]", "tool:c1=hi", "user:echo ran"]
    );
    // 两者都在下一个步骤开始时记录，状态在消息之前。
    let kinds = kinds(&stored).await;
    let state = kinds.iter().position(|kind| *kind == "custom").unwrap();
    assert_eq!(kinds[state + 1], "custom_message", "{kinds:?}");
    let reopened = stored.snapshot().await;
    assert_eq!(
        summarize(&reopened.messages()),
        [
            "user:go",
            "assistant:calls[c1]",
            "tool:c1=hi",
            "user:echo ran",
            "assistant:done"
        ]
    );
    let events = session.events();
    assert!(
        events.iter().any(|event| matches!(
            event,
            EventKind::MessageEnd {
                message: Message::User(UserMessage { kind: UserMessageKind::Custom, content, .. }),
                custom: Some(info),
                ..
            } if content == "echo ran" && info.custom_type == "note" && info.display && info.details == Some(json!({"n": 1}))
        )),
        "{events:?}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        EventKind::CustomEntry { custom_type, .. } if custom_type == "calls"
    )));
}

/// 在这次尝试结束时记录状态：运行的最后几个事件。
struct AtEnd;

#[async_trait]
impl Hook for AtEnd {
    async fn on_event(&self, event: &Event, ctx: &HookContext) -> HookResult<()> {
        if matches!(event.event, EventKind::AttemptEnd { .. }) {
            ctx.queues.append_custom_entry(custom_type("final"), json!(true));
        }
        Ok(())
    }
}

#[tokio::test]
async fn state_recorded_during_the_last_events_is_kept_before_the_run_is_reported() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider, vec![]);
    config.hooks.push("at_end", Arc::new(AtEnd));
    let (session, stored) = stored_session(config).await;

    session.prompt("go").await.unwrap();

    let kinds = kinds(&stored).await;
    assert_eq!(kinds[kinds.len() - 1], "custom", "{kinds:?}");
    let kinds: Vec<&str> = session.kinds();
    let recorded = kinds.iter().position(|kind| *kind == "custom_entry").unwrap();
    assert!(kinds[recorded..].contains(&"run_end"), "{kinds:?}");
}

#[tokio::test]
async fn state_that_cannot_be_recorded_does_not_take_what_was_queued_after_it() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let (session, stored) = stored_session(config(provider, vec![])).await;
    // 嵌套太深，读不回来，所以会话拒绝记录它。
    let too_deep = (0..200).fold(json!(1), |inner, _| json!([inner]));
    session.queues().append_custom_entry(custom_type("deep"), too_deep);
    session.queues().append_custom_entry(custom_type("fine"), json!(true));

    let refused = session.prompt("one").await.unwrap();
    assert_eq!(refused.outcome, RunOutcome::Failed, "{refused:?}");
    session.prompt("two").await.unwrap();

    let reopened = stored.snapshot().await;
    let recorded: Vec<&str> = reopened
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Custom(custom) => Some(custom.custom_type.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(recorded, ["fine"]);
}

#[tokio::test]
async fn the_host_limits_the_tools_the_model_is_offered_and_the_audit_records_each_request() {
    let note_tool = Arc::new(EchoTool::new("note"));
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "note", json!({"text": "saved"})),
        FauxStep::text("done"),
        FauxStep::text("again"),
    ]));
    let config = config(
        provider.clone(),
        vec![Arc::new(EchoTool::new("echo")), note_tool.clone()],
    );
    let (session, stored) = stored_session(config).await;

    session.active_tools().set(["echo"]);
    session.prompt("go").await.unwrap();

    assert_eq!(tool_names(&provider, 0), ["echo"]);
    let context = summarize(&provider.requests()[1].messages);
    assert_eq!(
        context[2],
        "tool:c1=Not executed: the tool \"note\" is not active now. Call one of the tools offered.!"
    );
    assert_eq!(note_tool.calls.load(Ordering::SeqCst), 0, "an inactive tool never runs");
    assert_eq!(session.active_tools().names(), Some(vec!["echo".to_string()]));

    session.active_tools().reset();
    session.prompt("more").await.unwrap();

    assert_eq!(tool_names(&provider, 2), ["echo", "note"]);
    let transcript = stored.snapshot().await;
    let declared: Vec<Vec<String>> = replayed_requests(&transcript)
        .iter()
        .map(|request| request.tools.iter().map(|tool| tool.name.clone()).collect())
        .collect();
    assert_eq!(declared, [vec!["echo"], vec!["echo"], vec!["echo", "note"]]);
}

/// 一旦有工具运行过，就只保留 `echo`。
struct OnlyEcho;

#[async_trait]
impl Hook for OnlyEcho {
    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, ctx: &HookContext) -> HookResult<ToolOutput> {
        ctx.active_tools.set(["echo"]);
        Ok(output)
    }
}

#[tokio::test]
async fn a_hook_changes_the_tools_of_the_next_request() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("done"),
    ]));
    let mut config = config(
        provider.clone(),
        vec![Arc::new(EchoTool::new("echo")), Arc::new(EchoTool::new("note"))],
    );
    config.hooks.push("only_echo", Arc::new(OnlyEcho));
    let session = driven(config).await;

    session.prompt("go").await.unwrap();

    assert_eq!(tool_names(&provider, 0), ["echo", "note"]);
    assert_eq!(tool_names(&provider, 1), ["echo"]);
}

#[tokio::test]
async fn state_queued_while_idle_is_recorded_before_the_input_of_the_next_run() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("looking")]));
    let (session, stored) = stored_session(config(provider.clone(), vec![])).await;

    // 宿主为自己的命令所做的事：记录要求了什么，然后给模型发一条消息，由此开始运行。
    session
        .queues()
        .append_custom_entry(custom_type("jira"), json!({"key": "ABC-1"}));
    let report = session
        .prompt(Input::Custom(note("Issue ABC-1: broken")))
        .await
        .unwrap();

    assert_eq!(report.final_text, "looking");
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:Issue ABC-1: broken"]
    );
    // 排队的状态在运行的第一个步骤写入，早于它的输入。
    assert_eq!(&kinds(&stored).await[..2], ["custom", "custom_message"]);
}

#[tokio::test]
async fn an_idle_session_records_entries_and_messages_at_once_and_a_running_one_is_busy() {
    let provider = NotifyingProvider::new(FauxProvider::new([FauxStep::Hang, FauxStep::text("ok")]));
    let (session, stored) = stored_session(config(provider.clone(), vec![])).await;

    let state = custom_type("state");
    session
        .append_custom_entry(state.clone(), json!({"n": 1}))
        .await
        .unwrap();
    let id = session.append_custom_message(note("remember")).await.unwrap();
    assert_eq!(kinds(&stored).await, ["custom", "custom_message"]);
    // 在写入前就被拒绝的条目不会让会话关闭：这个条目的嵌套深度超过读回记录时允许的深度。
    let deep = (0..200).fold(json!(null), |inner, _| json!([inner]));
    let refused = session.append_custom_entry(state.clone(), deep).await;
    assert!(
        matches!(&refused, Err(SessionError::WriteFailed(reason)) if reason.contains("could not be read back")),
        "{refused:?}"
    );

    let mut running = Box::pin(session.prompt("go"));
    provider.wait_for_start(&mut running).await;
    assert_eq!(
        session.append_custom_entry(state, json!(2)).await,
        Err(SessionError::Busy)
    );
    assert_eq!(
        session.append_custom_message(note("later")).await,
        Err(SessionError::Busy)
    );
    assert!(session.cancel());
    assert_eq!(running.await.unwrap().outcome, RunOutcome::Cancelled);

    // 空闲时记录的消息出现在之后每个请求的上下文里。
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:remember", "user:go"]
    );
    let transcript = stored.snapshot().await;
    assert_eq!(transcript.projection()[0].entry_id, id);
}

/// 工具运行时发出两条插话。
struct TwoSteers;

#[async_trait]
impl Hook for TwoSteers {
    async fn after_tool(&self, _call: &ToolCall, output: ToolOutput, ctx: &HookContext) -> HookResult<ToolOutput> {
        ctx.queues.steer("a");
        ctx.queues.steer("b");
        Ok(output)
    }
}

async fn run_with_mode(mode: QueueMode) -> Vec<Vec<String>> {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("one"),
        FauxStep::text("two"),
    ]));
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    config.hooks.push("two_steers", Arc::new(TwoSteers));
    let session = driven(config).await;
    session.queues().set_mode(mode);
    session.prompt("go").await.unwrap();
    provider
        .requests()
        .iter()
        .map(|request| summarize(&request.messages))
        .collect()
}

#[tokio::test]
async fn one_at_a_time_gives_each_queued_message_a_step_of_its_own() {
    let all = run_with_mode(QueueMode::All).await;
    assert_eq!(all.len(), 2);
    assert_eq!(&all[1][3..], ["user:a", "user:b"]);

    let one = run_with_mode(QueueMode::OneAtATime).await;
    assert_eq!(one.len(), 3);
    assert_eq!(&one[1][3..], ["user:a"]);
    assert_eq!(&one[2][3..], ["user:a", "assistant:one", "user:b"]);
}
