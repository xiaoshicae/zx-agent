//! 不带新输入继续对话（pi: `Agent.continue`）：会话以什么结尾决定模型回答什么，不会编造用户消息。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{AssistantMessage, ContentBlock, Message, ProviderErrorKind, StopReason};
use zx_core::events::RunOutcome;
use zx_core::hooks::{Hook, HookContext, HookResult};
use zx_core::input::{Input, QueueMode};
use zx_core::tools::Tool;
use zx_core::transcript::{CustomMessage, EntryKind};
use zx_testing::{
    Driven, EchoTool, Seed, Start, config, custom_type, driven, driven_in, header, replayed_requests, summarize,
    take_queued_inputs, tool_call_answer, tool_call_block,
};

async fn runner(provider: &Arc<FauxProvider>, session: Start) -> Driven {
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(EchoTool::new("echo"))];
    driven_in(config(provider.clone(), tools), session).await
}

/// 一个请求调用 `echo` 的回答，在调用执行前被崩溃打断。
fn call_answer() -> Message {
    tool_call_answer("faux", "test-model", "echo", json!({"text": "hi"}))
}

#[tokio::test]
async fn continuing_answers_the_input_the_conversation_ends_with() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("question")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let runner = runner(&provider, seed.into()).await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
    assert_eq!(summarize(&provider.requests()[0].messages), ["user:question"]);
    assert_eq!(
        summarize(&runner.transcript().messages()),
        ["user:question", "assistant:answer"]
    );
}

#[tokio::test]
async fn after_a_crash_the_recovered_results_are_answered_without_running_the_call_again() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("echo hi")).await.unwrap();
    seed.append_message(call_answer()).await.unwrap();
    seed.record_tool_call_started("c1", "echo").await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("checked")]));
    let tool = Arc::new(EchoTool::new("echo"));
    let runner = driven_in(config(provider.clone(), vec![tool.clone()]), seed).await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(tool.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let sent = summarize(&provider.requests()[0].messages);
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert!(sent[2].starts_with("tool:c1="), "{sent:?}");
    assert!(runner.kinds().contains(&"tool_call_recovered"));
}

#[tokio::test]
async fn a_message_recorded_while_idle_after_a_crash_follows_the_recovered_results() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("echo hi")).await.unwrap();
    seed.append_message(call_answer()).await.unwrap();
    seed.record_tool_call_started("c1", "echo").await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("checked")]));
    let runner = runner(&provider, seed.into()).await;
    let heard = CustomMessage {
        custom_type: custom_type("heard"),
        content: "someone spoke".into(),
        display: true,
        details: None,
    };
    runner.append_custom_message(heard).await.unwrap();

    let report = runner.run("what happened?").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    let sent = summarize(&provider.requests()[0].messages);
    assert!(sent[2].starts_with("tool:c1=Result unknown"), "{sent:?}");
}

#[tokio::test]
async fn a_failed_answer_with_calls_at_the_end_is_omitted_and_answered_again() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("echo hi")).await.unwrap();
    let mut failed = AssistantMessage::failure("faux", "test-model", StopReason::Error, "the stream broke");
    failed.content = vec![tool_call_block("c1", "echo", json!({"text": "h"}))];
    seed.append_message(Message::Assistant(failed)).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("second try")]));
    let runner = runner(&provider, seed.into()).await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(summarize(&provider.requests()[0].messages), ["user:echo hi"]);
}

#[tokio::test]
async fn every_failed_or_cancelled_answer_at_the_end_is_omitted() {
    let mut seed = Seed::in_memory(header()).await;
    seed.append_message(Message::user("question")).await.unwrap();
    for stop in [StopReason::Error, StopReason::Aborted] {
        let failed = AssistantMessage::failure("faux", "test-model", stop, "no answer");
        seed.append_message(Message::Assistant(failed)).await.unwrap();
    }
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let runner = runner(&provider, seed.into()).await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(summarize(&provider.requests()[0].messages), ["user:question"]);
}

#[tokio::test]
async fn a_failed_answer_at_the_end_is_omitted_and_answered_again() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::fail(ProviderErrorKind::Other, "HTTP 400: bad request"),
        FauxStep::text("second try"),
    ]));
    let runner = runner(&provider, Start::default()).await;
    let failed = runner.run("question").await;
    assert_eq!(failed.outcome, RunOutcome::Failed);

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "second try");
    // 提示词只发送一次，失败的回答一次也不发。
    assert_eq!(summarize(&provider.requests()[1].messages), ["user:question"]);
    assert_eq!(
        summarize(&runner.transcript().messages()),
        ["user:question", "assistant:second try"]
    );
    // 失败的回答留在会话里供审计。
    let failed_answers = runner
        .transcript()
        .entries()
        .iter()
        .filter(|entry| matches!(&entry.kind, EntryKind::Message(m) if matches!(&m.message, Message::Assistant(a) if a.stop_reason == StopReason::Error)))
        .count();
    assert_eq!(failed_answers, 1);
    assert!(runner.kinds().contains(&"context_edited"));
}

#[tokio::test]
async fn a_finished_answer_leaves_nothing_to_continue_unless_input_is_queued() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text("done"),
        FauxStep::text("follow-up answer"),
    ]));
    let runner = runner(&provider, Start::default()).await;
    runner.run("question").await;

    let nothing = runner.continue_run().await.unwrap();
    assert_eq!(nothing.outcome, RunOutcome::Failed);
    let error = nothing.error.unwrap_or_default();
    assert!(error.contains("ends with a finished answer"), "{error}");
    assert_eq!(nothing.model_requests, 0);
    assert_eq!(provider.requests().len(), 1);

    runner.queues().follow_up("and also this");
    let queued = runner.continue_run().await.unwrap();
    assert_eq!(queued.outcome, RunOutcome::Completed, "{queued:?}");
    assert_eq!(
        summarize(&provider.requests()[1].messages),
        ["user:question", "assistant:done", "user:and also this"]
    );
}

#[tokio::test]
async fn a_finished_answer_is_told_from_a_run_that_stopped_on_the_way() {
    let user = || Message::user("question");
    let ended = |stop: StopReason| {
        let text = ContentBlock::Text { text: "done".into() };
        let answer = AssistantMessage::new("faux", "test-model", stop, vec![text]);
        vec![user(), Message::Assistant(answer)]
    };
    let cases = [
        ("an empty conversation", Vec::new(), None),
        ("an unanswered question", vec![user()], None),
        ("a call without its result", vec![user(), call_answer()], None),
        ("a failed answer", ended(StopReason::Error), None),
        ("a cancelled answer", ended(StopReason::Aborted), None),
        ("an answer", ended(StopReason::Stop), Some("done")),
        ("an answer cut off", ended(StopReason::Length), Some("done")),
    ];
    for (name, messages, expected) in cases {
        let mut seed = Seed::in_memory(header()).await;
        for message in messages {
            seed.append_message(message).await.unwrap();
        }
        let provider = Arc::new(FauxProvider::new([]));
        let runner = runner(&provider, seed.into()).await;

        assert_eq!(runner.finished_answer().unwrap().as_deref(), expected, "{name}");
    }
}

/// 拒绝输入 "refused"，其余一律放行。
struct RefuseMarked;

#[async_trait]
impl Hook for RefuseMarked {
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        if text == "refused" {
            Err("not this one".into())
        } else {
            Ok(text)
        }
    }
}

#[tokio::test]
async fn a_continuation_that_stops_at_a_queued_message_leaves_the_rest_in_the_queue() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("refuse_marked", Arc::new(RefuseMarked));
    let runner = driven(config).await;
    runner.run("question").await;
    runner.queues().follow_up("refused");
    runner.queues().follow_up("kept");

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Failed, "{report:?}");
    assert_eq!(provider.requests().len(), 1, "the refused input is not sent");
    // 运行取走第一条消息后就停在那里：第二条仍归宿主所有。
    assert_eq!(take_queued_inputs(&runner).unwrap(), [Input::from("kept")]);
}

#[tokio::test]
async fn a_continuation_takes_queued_follow_ups_one_at_a_time_when_the_queue_says_so() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text("done"),
        FauxStep::text("first answered"),
        FauxStep::text("second answered"),
    ]));
    let runner = runner(&provider, Start::default()).await;
    runner.run("question").await;
    runner.queues().set_mode(QueueMode::OneAtATime);
    runner.queues().follow_up("first");
    runner.queues().follow_up("second");

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    // 每条后续消息各发一个请求，与运行的步骤之间一样。
    assert_eq!(
        summarize(&provider.requests()[1].messages),
        ["user:question", "assistant:done", "user:first"]
    );
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn an_empty_conversation_has_nothing_to_continue() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("must not be requested")]));
    let runner = runner(&provider, Start::default()).await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert!(report.error.unwrap_or_default().contains("conversation is empty"));
    assert!(provider.requests().is_empty());
    let kinds = runner.kinds();
    assert_eq!(kinds.first(), Some(&"run_start"));
    assert_eq!(kinds.last(), Some(&"run_end"));
}

#[tokio::test]
async fn continuing_requests_are_rebuilt_from_the_stored_session() {
    let mut seed = Seed::in_memory(header()).await;
    let stored = seed.stored();
    seed.append_message(Message::user("question")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let runner = runner(&provider, seed.into()).await;

    runner.continue_run().await.unwrap();

    assert_eq!(replayed_requests(&stored.snapshot().await), provider.requests());
}
