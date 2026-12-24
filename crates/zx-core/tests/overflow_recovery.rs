//! 请求被模型以超出上下文为由拒绝后的恢复：开启自动摘要时，runner 省略失败的回答，摘要一次后继续。

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::retry::RetryPolicy;
use zx_ai::{Message, ModelMeta, ProviderErrorKind, StopReason, UserMessage};
use zx_core::agent::RunLimits;
use zx_core::compaction::Config;
use zx_core::events::{EventKind, RunOutcome};
use zx_core::tools::Tool;
use zx_core::transcript::{Entry, EntryKind};
use zx_testing::{
    Collect, Driven, EchoTool, RunnerSetup, Seed, config, fast_retry, seeded_session, summary_json, test_limits,
};

const OVERFLOW: &str = "HTTP 400: This model's maximum context length is 65536 tokens";

/// 因请求超出模型上下文而失败的响应。
fn overflow() -> FauxStep {
    FauxStep::fail(ProviderErrorKind::ContextOverflow, OVERFLOW)
}

/// 开启了自动摘要，但上下文一直低于其阈值，所以只有溢出才会让 runner 做摘要。
fn compaction() -> Config {
    Config {
        trigger_tokens: Some(100_000),
        keep_recent_bytes: 1,
        timeout: Duration::from_secs(1),
        ..Config::default()
    }
}

/// 基于 `session`、向 `provider` 请求的 runner，开启自动摘要，不重试。
async fn runner(provider: &Arc<FauxProvider>, session: Seed, limits: RunLimits) -> (Driven, Arc<Collect>) {
    retrying_runner(provider, session, limits, fast_retry(0)).await
}

/// 按 `retry` 重试失败响应的 `runner`。
async fn retrying_runner(
    provider: &Arc<FauxProvider>,
    session: Seed,
    limits: RunLimits,
    retry: RetryPolicy,
) -> (Driven, Arc<Collect>) {
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(EchoTool::new("echo"))];
    RunnerSetup {
        session: session.into(),
        limits,
        retry,
        compaction: compaction(),
        ..RunnerSetup::new(config(provider.clone(), tools))
    }
    .build()
    .await
}

fn count(events: &Collect, kind: &str) -> usize {
    events.kinds().iter().filter(|seen| **seen == kind).count()
}

fn failed_answers(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|message| matches!(message, Message::Assistant(answer) if answer.stop_reason == StopReason::Error))
        .count()
}

#[tokio::test]
async fn a_context_the_model_rejects_as_too_long_is_compacted_once_and_the_run_continues() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let (runner, events) = runner(&provider, session, test_limits()).await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
    // 摘要算一个请求；恢复不算重试。
    assert_eq!((report.model_requests, report.retries), (3, 0));
    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].tools.is_empty(), "the second request is the summary");
    // 新的尝试发送摘要后的投影：不含失败的回答，提示词只出现一次，也不含已被摘要的消息。
    let messages = runner.transcript().messages();
    assert_eq!(requests[2].messages, messages[..messages.len() - 1]);
    assert_eq!(failed_answers(&requests[2].messages), 0);
    let prompts = requests[2]
        .messages
        .iter()
        .filter(|message| matches!(message, Message::User(UserMessage { content, .. }) if content == "continue"))
        .count();
    assert_eq!(prompts, 1);
    assert!(!format!("{:?}", requests[2].messages).contains("observed observed"));
    // 失败的回答留在会话里供审计。
    let recorded = runner
        .transcript()
        .entries()
        .iter()
        .filter(|entry| matches!(&entry.kind, EntryKind::Message(message) if matches!(&message.message, Message::Assistant(answer) if answer.stop_reason == StopReason::Error)))
        .count();
    assert_eq!(recorded, 1);

    let kinds = events.kinds();
    let overflow = kinds.iter().position(|kind| *kind == "context_overflow").unwrap();
    assert_eq!(
        kinds[overflow..overflow + 5],
        [
            "context_overflow",
            "context_edited",
            "compaction_start",
            "request_start",
            "compaction_end"
        ]
    );
    let attempts: Vec<u32> = events
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::AttemptStart { attempt } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, [1, 2]);
    assert!(
        events
            .events()
            .iter()
            .any(|event| matches!(event, EventKind::CompactionStart { automatic: true, .. }))
    );
    assert!(
        events
            .events()
            .contains(&EventKind::ContextOverflow { error: OVERFLOW.into() })
    );
}

#[tokio::test]
async fn a_recovery_starts_an_attempt_but_is_not_a_retry() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text(summary_json(&old)),
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: busy"),
        FauxStep::text("answer"),
    ]));
    let (runner, events) = retrying_runner(&provider, session, test_limits(), fast_retry(1)).await;

    let report = runner.run("continue").await;

    assert_eq!(
        (report.outcome, report.retries),
        (RunOutcome::Completed, 1),
        "{report:?}"
    );
    let numbers: Vec<(&str, u32)> = events
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::AttemptStart { attempt } => Some(("attempt", attempt)),
            EventKind::RetryScheduled { retry, .. } => Some(("retry", retry)),
            _ => None,
        })
        .collect();
    // 恢复不经重试就开始第 2 次尝试，所以第一次重试开始的是第 3 次尝试。
    assert_eq!(numbers, [("attempt", 1), ("attempt", 2), ("retry", 1), ("attempt", 3)]);
}

#[tokio::test]
async fn a_window_too_small_for_an_early_summary_still_recovers_from_an_overflow() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let mut config = config(provider.clone(), vec![]);
    // 它的 70% 落在摘要保留的近期消息之内，所以没有触发点，上下文超过窗口也照样发送。
    let window = ModelMeta {
        context_window: Some(1_000),
        cost: None,
        takes_images: false,
    };
    config.models.insert("test-model".into(), window);
    let (runner, events) = RunnerSetup {
        session: session.into(),
        compaction: Config {
            keep_recent_bytes: 4096,
            ..compaction()
        },
        ..RunnerSetup::new(config)
    }
    .build()
    .await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
    let kinds = events.kinds();
    let position = |kind: &str| kinds.iter().position(|seen| *seen == kind).unwrap();
    assert!(position("context_overflow") < position("compaction_start"), "{kinds:?}");
}

#[tokio::test]
async fn without_automatic_compaction_an_overflow_ends_the_run_as_before() {
    let (session, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([overflow()]));
    let (runner, events) = RunnerSetup {
        session: session.into(),
        retry: fast_retry(3),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(report.error.as_deref(), Some(OVERFLOW));
    assert_eq!((report.model_requests, report.retries), (1, 0));
    assert_eq!(count(&events, "context_overflow"), 0);
}

#[tokio::test]
async fn an_overflow_right_after_a_recovery_ends_the_run() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text(summary_json(&old)),
        overflow(),
        FauxStep::text("must not be requested"),
    ]));
    let (runner, events) = runner(&provider, session, test_limits()).await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with(OVERFLOW), "{error}");
    assert!(error.contains("still overflowed after compacting it once"), "{error}");
    assert_eq!(provider.requests().len(), 3);
    assert_eq!(count(&events, "context_overflow"), 1);
    assert_eq!(count(&events, "compaction_start"), 1);
}

#[tokio::test]
async fn an_answer_after_a_recovery_allows_another_recovery() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text(summary_json(&old)),
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        overflow(),
    ]));
    let (runner, events) = runner(&provider, session, test_limits()).await;

    let report = runner.run("continue").await;

    // 带工具调用的回答成功了，所以第二次溢出仍会尝试恢复；最新输入之前没有新内容可摘要，
    // 于是恢复失败。
    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(count(&events, "context_overflow"), 2);
    let error = report.error.unwrap_or_default();
    assert!(error.contains("compacting the context to recover failed"), "{error}");
    assert!(!error.contains("still overflowed"), "{error}");
}

#[tokio::test]
async fn an_overflow_is_recovered_from_while_automatic_compaction_is_paused() {
    let (session, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        overflow(),
        FauxStep::text("not JSON"),
        overflow(),
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let (runner, _) = runner(&provider, session, test_limits()).await;

    let first = runner.run("continue").await;
    assert_eq!(first.outcome, RunOutcome::Failed);
    let error = first.error.unwrap_or_default();
    assert!(error.starts_with(OVERFLOW), "{error}");
    assert!(error.contains("compacting the context to recover failed"), "{error}");
    assert_eq!(first.model_requests, 2);
    assert!(matches!(
        runner.transcript().entries().last(),
        Some(Entry {
            kind: EntryKind::CompactionFailed(_),
            ..
        })
    ));

    // 失败的摘要让自动摘要暂停到上下文增长为止，但溢出的上下文只有摘要后才能重新放得下：
    // 下一次运行仍会恢复，且只恢复一次。
    let second = runner.run("try again").await;
    assert_eq!(second.outcome, RunOutcome::Completed, "{second:?}");
    assert_eq!(second.final_text, "answer");
    assert_eq!(provider.requests().len(), 5);
}

#[tokio::test]
async fn an_overflow_without_request_budget_left_ends_the_run() {
    let (session, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([overflow(), FauxStep::text("must not be requested")]));
    let limits = RunLimits {
        max_model_requests: Some(1),
        ..test_limits()
    };
    let (runner, events) = runner(&provider, session, limits).await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(report.error.as_deref(), Some(OVERFLOW));
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(count(&events, "compaction_start"), 0);
}

#[tokio::test]
async fn the_run_timeout_also_bounds_the_recovery_summary() {
    let (session, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([overflow(), FauxStep::Hang]));
    let limits = RunLimits {
        timeout: Some(Duration::from_millis(200)),
        ..test_limits()
    };
    let (runner, _) = runner(&provider, session, limits).await;

    let report = runner.run("continue").await;

    assert_eq!(report.outcome, RunOutcome::TimedOut, "{report:?}");
    assert_eq!(report.model_requests, 2);
    assert!(matches!(
        runner.transcript().entries().last(),
        Some(Entry {
            kind: EntryKind::CompactionFailed(_),
            ..
        })
    ));
}
