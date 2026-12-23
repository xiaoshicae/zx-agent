//! 会话宿主的摘要、任务请求的计数与取消。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{
    ContentBlock, Message, Provider, ProviderErrorKind, Request, StopReason, ToolResultMessage, Usage, UserMessage,
};
use zx_core::agent::RunLimits;
use zx_core::compaction::{Config, DEFAULT_MAX_SUMMARY_TOKENS, MAX_SOURCE_BYTES, Outcome, Report};
use zx_core::events::{Budget, Event, EventKind, RunOutcome};
use zx_core::hooks::{ContextEdit, Hook, HookContext};
use zx_core::session::SessionError;
use zx_core::transcript::{Entry, EntryKind};
use zx_testing::summary_eval::{PLANTED, Planted, ROUNDS, evaluate, round, text_of};
use zx_testing::{
    EchoTool, EditingProvider, NotifyingProvider, RunnerSetup, Seed, config, fast_retry, header, replayed_requests,
    seeded_session, summarize, summary_json,
};

fn budget() -> Config {
    Config {
        keep_recent_bytes: 1,
        timeout: Duration::from_secs(1),
        ..Config::default()
    }
}

/// 像 `provider` 那样作答，但不报告用量，上下文因此始终由字节估算。脚本里的用量固定为几个 token：
/// 照它算，上下文在每个回答之后都像是缩到了触发点以下。
fn unmetered(provider: &Arc<FauxProvider>) -> Arc<dyn Provider> {
    Arc::new(EditingProvider {
        provider: provider.clone(),
        edit: |answer| answer.usage = Usage::default(),
    })
}

#[tokio::test]
async fn manual_compaction_is_a_bounded_tool_free_request_and_survives_reuse() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("finished"),
    ]));
    let (session, events) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let compact = session.compact().await.unwrap();
    assert_eq!(compact.outcome, Outcome::Completed, "{compact:?}");
    assert_eq!(compact.requests, 1);
    assert_eq!(compact.usage.total_tokens, 15);
    assert!(compact.output_bytes < compact.input_bytes);
    assert_eq!(events.kinds(), ["compaction_start", "request_start", "compaction_end"]);
    let report = session.prompt("continue now").await.unwrap();
    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(report.model_requests, 1);
    assert_eq!(report.final_text, "finished");
    let requests = provider.requests();
    assert_eq!(requests[0].max_tokens, Some(DEFAULT_MAX_SUMMARY_TOKENS));
    assert!(requests[0].tools.is_empty());
    let Message::User(UserMessage { content, .. }) = requests[0].messages.last().unwrap() else {
        panic!("source");
    };
    let source: Vec<Value> = serde_json::from_str(content).unwrap();
    assert_eq!(source[0]["entryId"], old);
    assert!(source[0]["message"]["content"].as_str().unwrap().contains("observed"));
    assert!(requests[1].messages.iter().any(
        |message| matches!(message, Message::User(UserMessage { content, .. }) if content.contains("<context_summary>"))
    ));
    assert!(!requests[1].messages.iter().any(
        |message| matches!(message, Message::User(UserMessage { content, .. }) if content.contains("observed observed"))
    ));
}

#[tokio::test]
async fn automatic_compaction_counts_against_task_request_budget_and_usage() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let (runner, events) = RunnerSetup {
        session: seed.into(),
        limits: RunLimits {
            max_model_requests: Some(2),
            ..RunLimits::default()
        },
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.model_requests, 2);
    assert_eq!(report.usage.total_tokens, 30);
    assert_eq!(provider.requests().len(), 2);
    let messages = runner.transcript().messages();
    assert_eq!(provider.requests()[1].messages, messages[..messages.len() - 1]);
    // 摘要请求计入预算，但只有任务请求算一个步骤。
    let steps: Vec<_> = events
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::StepStart { step } | EventKind::StepEnd { step } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(steps, [1, 1]);
    let kinds = events.kinds();
    let summary = kinds.iter().position(|kind| *kind == "compaction_start").unwrap();
    assert_eq!(
        kinds[summary..summary + 3],
        ["compaction_start", "request_start", "compaction_end"]
    );
}

#[tokio::test]
async fn steering_received_during_a_summary_is_persisted_before_the_next_task_request() {
    struct SteerAfterSummary;

    #[async_trait]
    impl Hook for SteerAfterSummary {
        async fn on_event(&self, event: &Event, ctx: &HookContext) -> Result<(), String> {
            if matches!(event.event, EventKind::CompactionEnd { .. }) {
                ctx.queues.steer("new correction");
            }
            Ok(())
        }
    }
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("steer_after_summary", Arc::new(SteerAfterSummary));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert!(
        matches!(provider.requests()[1].messages.last(), Some(Message::User(UserMessage { content, .. })) if content == "new correction")
    );
    assert_eq!(report.model_requests, 2);
}

#[tokio::test]
async fn summary_cannot_spend_an_extra_task_request_after_request_limit() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("must not be sent"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        limits: RunLimits {
            max_model_requests: Some(1),
            ..RunLimits::default()
        },
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            truncated: false
        }
    );
    assert_eq!(report.model_requests, 1);
    assert_eq!(report.usage.total_tokens, 15);
    assert!(report.final_text.is_empty(), "a summary is never a task answer");
    assert_eq!(provider.requests().len(), 1);
    assert!(runner.transcript().latest_compaction().is_some());
}

#[tokio::test]
async fn a_summary_request_counts_against_the_token_budget() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("must not be sent"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        limits: RunLimits {
            token_budget: Some(15),
            ..RunLimits::default()
        },
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::Tokens,
            truncated: false
        }
    );
    assert_eq!(report.usage.input_and_output(), 15);
    assert!(report.final_text.is_empty(), "a summary is never a task answer");
    assert_eq!(provider.requests().len(), 1);
    assert!(runner.transcript().latest_compaction().is_some());
}

#[tokio::test]
async fn sdk_defaults_do_not_make_summary_requests() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::text("normal task answer")]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    assert_eq!(runner.run("go").await.outcome, RunOutcome::Completed);
    assert_eq!(provider.requests().len(), 1);
    // 请求检查点总会写入；不能出现摘要记录。
    assert!(runner.transcript().entries().iter().all(|entry| matches!(
        entry.kind,
        EntryKind::Message(_) | EntryKind::RequestConfig(_) | EntryKind::RequestStarted(_)
    )));
}

#[tokio::test]
async fn summary_requests_and_context_sizes_leave_tool_result_details_out() {
    let mut seed = Seed::in_memory(header()).await;
    let old = seed.append_old_observation().await;
    let call = zx_testing::tool_call_answer("faux", "m", "echo", json!({}));
    seed.append_message(call).await.unwrap();
    let mut result = ToolResultMessage {
        tool_call_id: "c1".into(),
        tool_name: "echo".into(),
        content: "the tool said hi".into(),
        images: Vec::new(),
        is_error: false,
        timestamp: 1,
        duration_ms: None,
        details: None,
        usage: None,
    };
    let without = {
        let mut messages = seed.messages();
        messages.push(Message::ToolResult(result.clone()));
        messages.push(Message::user("most recent input"));
        zx_core::compaction::context_bytes(&messages).unwrap()
    };
    result.details = Some(json!({"marker": "for-observers-only"}));
    seed.append_message(Message::ToolResult(result)).await.unwrap();
    seed.append_message(Message::user("most recent input")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text(summary_json(&old))]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    assert_eq!(report.input_bytes, without);
    let source = serde_json::to_string(&provider.requests()[0].messages).unwrap();
    assert!(source.contains("the tool said hi"), "{source}");
    assert!(!source.contains("for-observers-only"), "{source}");
}

#[tokio::test]
async fn a_repeated_compaction_reads_the_previous_summary_and_what_followed_it() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("new observation ".repeat(200)),
        FauxStep::text(summary_json(&old)),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    assert_eq!(runner.compact().await.unwrap().outcome, Outcome::Completed);
    assert_eq!(runner.compact().await.unwrap().outcome, Outcome::Noop);
    runner.run("new task").await;
    // 第二次摘要可以引用第一次引用过的内容，而不必再读一遍。
    assert_eq!(runner.compact().await.unwrap().outcome, Outcome::Completed);
    let requests = provider.requests();
    let source = serde_json::to_string(&requests[2].messages).unwrap();
    assert!(source.contains("<context_summary>"), "{source}");
    assert!(source.contains("Old observation"), "{source}");
    assert!(source.contains("new task"), "{source}");
    assert!(!source.contains("observed observed"), "{source}");
    // 会话按发送时的样子重建请求。
    assert_eq!(replayed_requests(&runner.transcript()), requests);
}

#[tokio::test]
async fn the_latest_summary_covers_a_boundary_before_its_own_when_an_edit_omits_the_message_it_keeps() {
    let mut seed = Seed::in_memory(header()).await;
    let stored = seed.stored();
    let old = seed.append_old_observation().await;
    seed.append_message(Message::user("next task")).await.unwrap();
    let boundary = seed.append_message(Message::user("follow-up")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text(summary_json(&old))]));
    let setup = || RunnerSetup {
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    };
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        ..setup()
    }
    .build()
    .await;
    assert_eq!(runner.compact().await.unwrap().outcome, Outcome::Completed);
    drop(runner);
    // 钩子可以省略任何消息，包括摘要保留下来的那条。
    let mut seed = stored.open().await.unwrap();
    seed.append_context_edit(&boundary, None).await.unwrap();
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        ..setup()
    }
    .build()
    .await;

    // "next task" 之前的内容已经由摘要代表。
    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Noop, "{report:?}");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_failed_automatic_summary_leaves_the_context_and_the_run_goes_on_without_it() {
    for step in [
        FauxStep::text("not JSON"),
        FauxStep::text(summary_json("unknown")),
        FauxStep::truncated("cut off"),
        FauxStep::tool_call("c", "bash", json!({"command":"echo no"})),
        FauxStep::fail(ProviderErrorKind::Unavailable, "temporarily unavailable"),
    ] {
        let (seed, _) = seeded_session().await;
        let before = seed.raw_projection();
        let provider = Arc::new(FauxProvider::new([step, FauxStep::text("answered")]));
        let (runner, _) = RunnerSetup {
            session: seed.into(),
            retry: fast_retry(3),
            compaction: Config {
                trigger_tokens: Some(256),
                ..budget()
            },
            ..RunnerSetup::new(config(provider.clone(), vec![]))
        }
        .build()
        .await;
        let report = runner.run("continue").await;
        // 摘要既不重试，也不当作任务的回答：摘要之后接着发任务请求，上下文保持原样。
        assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
        assert_eq!(report.final_text, "answered");
        assert_eq!(report.model_requests, 2);
        assert_eq!(report.retries, 0);
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(&runner.transcript().raw_projection()[..before.len()], before);
        assert!(runner.transcript().latest_compaction().is_none());
        assert!(
            runner
                .transcript()
                .entries()
                .iter()
                .any(|entry| matches!(entry.kind, EntryKind::CompactionFailed(_)))
        );
    }
}

#[tokio::test]
async fn a_run_whose_summary_failed_does_not_summarize_before_its_later_requests() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: overloaded"),
        FauxStep::tool_call("c1", "echo", json!({"text": "hi"})),
        FauxStep::text("answered"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![Arc::new(EchoTool::new("echo"))]))
    }
    .build()
    .await;

    let report = runner.run("continue").await;

    // 一次摘要，然后是两个任务步骤，尽管上下文仍超过触发值。
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answered");
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn a_summary_citing_a_record_it_did_not_read_fails_as_an_invalid_answer() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::text(summary_json("unknown"))]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Failed);
    // 错在回答，所以报错不会归咎于会话拒绝了一条记录。
    assert_eq!(
        report.error.as_deref(),
        Some("summary reference \"unknown\" is not in the source messages")
    );
}

#[tokio::test]
async fn a_fact_citing_a_record_it_read_drops_a_mistyped_reference_beside_it() {
    let (seed, old) = seeded_session().await;
    // 照搬模型在一次真实会话里写的：正确的 ID，以及抄错的一份。
    let answer = json!({
        "facts": [{"text": "Old observation", "sourceEntryIds": [old, "mistyped"]}],
        "inferences": [],
        "plans": ["Continue"],
    });
    let provider = Arc::new(FauxProvider::new([FauxStep::text(answer.to_string())]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    let transcript = runner.transcript();
    let compaction = transcript.latest_compaction().unwrap();
    assert_eq!(compaction.summary.facts[0].source_entry_ids, [old]);
}

#[tokio::test]
async fn an_automatic_summary_that_got_no_answer_is_tried_again_on_the_next_prompt() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: overloaded"),
        FauxStep::text("first answer"),
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answered"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![]))
    }
    .build()
    .await;
    let first = runner.run("continue").await;
    assert_eq!(first.final_text, "first answer", "{first:?}");

    let second = runner.run("try again").await;

    assert_eq!(second.outcome, RunOutcome::Completed, "{second:?}");
    assert_eq!(second.final_text, "answered");
    assert!(runner.transcript().latest_compaction().is_some());
}

#[tokio::test]
async fn a_failed_automatic_summary_is_not_paid_for_again_on_the_next_prompt() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text("not JSON"),
        FauxStep::text("first answer"),
        FauxStep::text("second answer"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![]))
    }
    .build()
    .await;
    let first = runner.run("continue").await;
    assert_eq!(first.final_text, "first answer", "{first:?}");
    let second = runner.run("try again").await;
    assert_eq!(second.outcome, RunOutcome::Completed, "{second:?}");
    assert_eq!(second.final_text, "second answer");
    assert_eq!(second.model_requests, 1, "the failed summary is not paid for again");
}

#[tokio::test]
async fn the_pause_survives_a_run_whose_future_is_dropped() {
    /// 告诉测试它在等待之后，永远扣住输入 "hold"。
    struct Hold(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl Hook for Hold {
        async fn on_input(&self, text: String, _ctx: &HookContext) -> Result<String, String> {
            if text == "hold" {
                self.0.notify_one();
                std::future::pending::<()>().await;
            }
            Ok(text)
        }
    }
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text("not JSON"),
        FauxStep::text("first answer"),
        FauxStep::text("third answer"),
    ]));
    let waiting = Arc::new(tokio::sync::Notify::new());
    let mut config = config(unmetered(&provider), vec![]);
    config
        .hooks
        .push_with_timeout("hold", Arc::new(Hold(waiting.clone())), Duration::from_secs(3600));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    let first = runner.run("continue").await;
    assert_eq!(first.final_text, "first answer", "{first:?}");
    {
        // 在输入还停在钩子里、尚未到达摘要步骤时被丢弃。
        let held = runner.run("hold");
        tokio::pin!(held);
        tokio::select! {
            _ = &mut held => panic!("the held run must not finish"),
            () = waiting.notified() => {}
        }
    }
    let third = runner.run("try again").await;
    assert_eq!(third.final_text, "third answer", "{third:?}");
    assert_eq!(third.model_requests, 1, "the failed summary is not paid for again");
}

#[tokio::test]
async fn a_successful_manual_summary_resumes_automatic_summaries() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        // 自动摘要失败，自动摘要随之暂停；运行继续。
        FauxStep::text("not JSON"),
        FauxStep::text("first answer"),
        // 手动摘要成功。
        FauxStep::text(summary_json(&old)),
        // 一个长回答再次让上下文超过触发值。
        FauxStep::text("y".repeat(3000)),
        // 下一次自动摘要照常进行而不是被跳过，并再次失败。
        FauxStep::text("not JSON"),
        FauxStep::text("last answer"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![]))
    }
    .build()
    .await;
    assert_eq!(runner.run("continue").await.final_text, "first answer");
    let compact = runner.compact().await.unwrap();
    assert_eq!(compact.outcome, Outcome::Completed, "{compact:?}");
    let answered = runner.run("next").await;
    assert_eq!(answered.outcome, RunOutcome::Completed, "{answered:?}");
    let resumed = runner.run("again").await;
    assert_eq!(resumed.final_text, "last answer", "{resumed:?}");
    assert_eq!(resumed.model_requests, 2, "a summary, then the task");
}

#[tokio::test]
async fn a_paused_automatic_summary_is_tried_again_once_the_context_has_grown() {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        // 自动摘要失败，自动摘要随之暂停；运行继续。
        FauxStep::text("not JSON"),
        FauxStep::text("first answer"),
        // 增长少于一次摘要能腾出的量：仍然暂停。随后一个长回答让上下文增长超过这个量。
        FauxStep::text("y".repeat(3000)),
        // 下一次自动摘要照常进行并成功。
        FauxStep::text(summary_json(&old)),
        FauxStep::text("last answer"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![]))
    }
    .build()
    .await;
    assert_eq!(runner.run("continue").await.final_text, "first answer");
    let paused = runner.run("next").await;
    assert_eq!(paused.outcome, RunOutcome::Completed, "{paused:?}");
    assert_eq!(paused.model_requests, 1, "the failed summary is not paid for again yet");

    let resumed = runner.run("again").await;

    assert_eq!(resumed.final_text, "last answer", "{resumed:?}");
    assert_eq!(resumed.model_requests, 2, "a summary, then the task");
    assert!(runner.transcript().latest_compaction().is_some());
}

#[tokio::test]
async fn an_input_over_the_trigger_with_nothing_to_summarize_goes_to_the_model_whole() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answered")]));
    let (runner, _) = RunnerSetup {
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let input = "界".repeat(1000);
    let report = runner.run(input.as_str()).await;
    // 没有哪个摘要能让它降到触发值以下；只有模型能判断它是否太长。
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answered");
    assert_eq!(report.model_requests, 1);
    assert!(
        matches!(&runner.transcript().messages()[0], Message::User(UserMessage { content, .. }) if content == &input)
    );
}

#[tokio::test]
async fn context_hooks_are_persisted_before_a_summary_sees_the_source() {
    struct Correct;

    #[async_trait]
    impl Hook for Correct {
        async fn transform_context(
            &self,
            messages: &[Message],
            _ctx: &HookContext,
        ) -> Result<Vec<ContextEdit>, String> {
            Ok(
                if matches!(&messages[0], Message::User(UserMessage { content, .. }) if content.starts_with("observed"))
                {
                    vec![ContextEdit::ReplaceText {
                        index: 0,
                        text: "corrected ".repeat(600),
                    }]
                } else {
                    vec![]
                },
            )
        }
    }
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("correct", Arc::new(Correct));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    assert_eq!(runner.run("go").await.outcome, RunOutcome::Completed);
    let source = serde_json::to_string(&provider.requests()[0].messages).unwrap();
    assert!(source.contains("corrected corrected"));
    assert!(!source.contains("observed observed"));
    let entries = runner.transcript().entries().to_vec();
    assert!(matches!(entries[3].kind, EntryKind::ContextEdit(_)));
    assert!(matches!(entries[4].kind, EntryKind::CompactionStarted(_)));
}

#[tokio::test]
async fn a_context_plan_that_edits_a_summary_is_rejected_before_any_edit_is_written() {
    struct EditInputThenSummary;

    #[async_trait]
    impl Hook for EditInputThenSummary {
        async fn transform_context(
            &self,
            messages: &[Message],
            _ctx: &HookContext,
        ) -> Result<Vec<ContextEdit>, String> {
            let input = messages
                .iter()
                .position(|m| matches!(m, Message::User(UserMessage { content, .. }) if content == "go"));
            let summary = messages.iter().position(
                |m| matches!(m, Message::User(UserMessage { content, .. }) if content.contains("<context_summary>")),
            );
            Ok(match (input, summary) {
                (Some(input), Some(summary)) => vec![
                    ContextEdit::ReplaceText {
                        index: input,
                        text: "go, corrected".into(),
                    },
                    ContextEdit::ReplaceText {
                        index: summary,
                        text: "rewritten summary".into(),
                    },
                ],
                _ => vec![],
            })
        }
    }
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let mut config = config(provider.clone(), vec![]);
    config
        .hooks
        .push("edit_input_then_summary", Arc::new(EditInputThenSummary));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config)
    }
    .build()
    .await;
    let report = runner.run("go").await;
    assert_eq!(report.outcome, RunOutcome::Failed);
    // 这是校验计划时作出的钩子拒绝，不是会话写入失败。
    let error = report.error.unwrap();
    assert!(error.contains("transform_context"), "{error}");
    assert!(!error.contains("cannot persist"), "{error}");
    assert_eq!(provider.requests().len(), 1, "only the summary request was sent");
    let entries = runner.transcript().entries().to_vec();
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::ContextEdit(_))),
        "no edit of the rejected plan may be written"
    );
}

#[tokio::test]
async fn pending_compaction_shares_busy_cancel_and_drop_reuse_with_prompt() {
    let (seed, _) = seeded_session().await;
    let provider = NotifyingProvider::new(FauxProvider::new([FauxStep::Hang, FauxStep::text("reused")]));
    let (session, events) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let mut compact = Box::pin(session.compact());
    provider.wait_for_start(&mut compact).await;
    assert!(events.kinds().contains(&"compaction_start"));
    assert!(matches!(session.prompt("busy").await, Err(SessionError::Busy)));
    assert!(matches!(session.compact().await, Err(SessionError::Busy)));
    assert_eq!(session.set_model(provider.clone(), "other"), Err(SessionError::Busy));
    drop(compact);
    assert_eq!(session.prompt("after drop").await.unwrap().final_text, "reused");
}

#[tokio::test]
async fn cancelling_compaction_records_failure_and_the_session_is_immediately_reusable() {
    let (seed, _) = seeded_session().await;
    let provider = NotifyingProvider::new(FauxProvider::new([FauxStep::Hang, FauxStep::text("reused")]));
    let (session, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let mut compact = Box::pin(session.compact());
    provider.wait_for_start(&mut compact).await;
    assert!(session.cancel());
    assert_eq!(compact.await.unwrap().outcome, Outcome::Cancelled);
    assert_eq!(session.prompt("next").await.unwrap().final_text, "reused");
}

#[tokio::test]
async fn compaction_timeout_is_bounded_and_keeps_original_context() {
    let (seed, _) = seeded_session().await;
    let before = seed.messages();
    let provider = Arc::new(FauxProvider::new([FauxStep::Hang]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            timeout: Duration::from_millis(10),
            ..budget()
        },
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;
    let report = runner.compact().await.unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("timed out"));
    assert_eq!(runner.transcript().messages(), before);
    assert!(matches!(
        runner.transcript().entries().last(),
        Some(Entry {
            kind: EntryKind::CompactionFailed(_),
            ..
        })
    ));
}

#[tokio::test]
async fn a_source_over_its_byte_limit_is_not_sent() {
    let (mut seed, _) = seeded_session().await;
    seed.append_message(Message::user("x".repeat(MAX_SOURCE_BYTES)))
        .await
        .unwrap();
    seed.append_message(Message::user("latest")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("should not be sent")]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.compact().await.unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("source exceeds"));
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn a_summary_over_its_byte_limit_is_not_kept() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::text("x".repeat(65 * 1024))]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;
    let report = runner.compact().await.unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("exceeds 65536"));
    assert!(runner.transcript().latest_compaction().is_none());
}

/// 对预置的会话做一次摘要。模型的回答是 `answer` 根据旧条目的 ID 生成的块；
/// 结果表示会话现在是否有摘要。
async fn compact_answering(answer: impl FnOnce(&str) -> Vec<ContentBlock>) -> (Report, bool) {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::Respond {
        blocks: answer(&old),
        stop: StopReason::Stop,
    }]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: budget(),
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;
    let report = runner.compact().await.unwrap();
    let summarized = runner.transcript().latest_compaction().is_some();
    (report, summarized)
}

/// 服务器大约每个事件流出一个 token。摘要的上限针对它的文本，而不是承载文本的事件。
#[tokio::test]
async fn a_summary_streamed_in_small_pieces_is_measured_by_its_text() {
    let (report, summarized) = compact_answering(|old| {
        let answer = json!({
            "facts": [{"text": format!("Observed {}", "detail ".repeat(400)), "sourceEntryIds": [old]}],
            "inferences": [],
            "plans": []
        })
        .to_string();
        assert!(answer.len() < 4 * 1024);
        // 每个字符一个事件：每个事件编码成流事件后超过 25 字节，总共超过 64 KiB。
        answer
            .chars()
            .map(|piece| ContentBlock::Text { text: piece.into() })
            .collect()
    })
    .await;

    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    assert!(summarized);
}

/// 模型在回答之前流出的推理不属于摘要。
#[tokio::test]
async fn reasoning_before_a_summary_does_not_count_toward_its_size_limit() {
    let (report, summarized) = compact_answering(|old| {
        vec![
            // 125 KiB，超过摘要允许的大小。
            ContentBlock::Thinking {
                thinking: "Considering the records. ".repeat(5 * 1024),
                signature: Some("reasoning_content".into()),
            },
            ContentBlock::Text {
                text: summary_json(old),
            },
        ]
    })
    .await;

    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    assert!(summarized);
}

#[tokio::test]
async fn reasoning_over_its_own_limit_fails_the_summary() {
    let (report, summarized) = compact_answering(|old| {
        vec![
            ContentBlock::Thinking {
                thinking: "x".repeat(1024 * 1024 + 1),
                signature: None,
            },
            ContentBlock::Text {
                text: summary_json(old),
            },
        ]
    })
    .await;

    assert_eq!(report.outcome, Outcome::Failed);
    let error = report.error.unwrap();
    assert!(error.contains("reasoning exceeds 1048576 bytes"), "{error}");
    assert!(!summarized);
}

#[test]
fn invalid_budgets_are_rejected_before_use() {
    for invalid in [
        Config {
            trigger_tokens: Some(0),
            ..budget()
        },
        Config {
            keep_recent_bytes: 0,
            ..budget()
        },
        Config {
            max_summary_tokens: 0,
            ..budget()
        },
        Config {
            timeout: Duration::ZERO,
            ..budget()
        },
    ] {
        assert!(invalid.validate().is_err());
    }
}

#[tokio::test]
async fn the_run_timeout_also_bounds_automatic_compaction() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::Hang]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        limits: RunLimits {
            timeout: Some(Duration::from_millis(10)),
            ..RunLimits::default()
        },
        compaction: Config {
            trigger_tokens: Some(256),
            ..budget()
        },
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::TimedOut);
    assert_eq!(report.model_requests, 1);
    assert_eq!(provider.requests().len(), 1);
    assert!(matches!(
        runner.transcript().entries().last(),
        Some(Entry {
            kind: EntryKind::CompactionFailed(_),
            ..
        })
    ));
}

#[tokio::test]
async fn one_prompt_whose_tool_calls_pass_the_trigger_is_compacted_within_its_turn_and_goes_on() {
    let text = "x".repeat(300);
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({"text": text})),
        FauxStep::tool_call("c2", "echo", json!({"text": text})),
        // 第二个结果让上下文超过触发值：先做摘要。
        FauxStep::compute(|request| FauxStep::text(zx_testing::summary_of_the_source(request))),
        FauxStep::text("done"),
    ]));
    let (runner, events) = RunnerSetup {
        compaction: Config {
            trigger_tokens: Some(450),
            ..budget()
        },
        ..RunnerSetup::new(config(unmetered(&provider), vec![Arc::new(EchoTool::new("echo"))]))
    }
    .build()
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "done");
    assert!(events.kinds().contains(&"compaction_end"), "{:?}", events.kinds());
    let requests = provider.requests();
    assert!(requests[2].tools.is_empty(), "the third request is the summary's");
    // 摘要之后向模型提问的内容：按发送时的样子的提示词、本回合之前所做之事的摘要，
    // 以及最近一轮交互。
    let context = summarize(&requests[3].messages);
    assert_eq!(context.len(), 4, "{context:?}");
    assert_eq!(context[0], "user:go");
    assert!(context[1].starts_with("user:<context_summary>"), "{}", context[1]);
    assert_eq!(context[2], "assistant:calls[c2]");
    assert!(context[3].starts_with("tool:c2=xxx"), "{}", context[3]);
    // 每个请求都只由会话重建，摘要请求及其后的请求也不例外。
    assert_eq!(replayed_requests(&runner.transcript()), requests);
}

#[tokio::test]
async fn a_single_large_old_message_does_not_force_the_entire_history_to_be_kept() {
    let mut seed = Seed::in_memory(header()).await;
    let old = seed
        .append_message(Message::user("x".repeat(300 * 1024)))
        .await
        .unwrap();
    seed.append_message(Message::user("recent input")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([
        FauxStep::text(summary_json(&old)),
        FauxStep::text("answer"),
    ]));
    let (runner, _) = RunnerSetup {
        session: seed.into(),
        compaction: Config {
            trigger_tokens: Some(64 * 1024),
            ..Config::default()
        },
        ..RunnerSetup::new(config(provider, vec![]))
    }
    .build()
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.model_requests, 2);
}

#[test]
fn each_planted_fact_of_the_scripted_session_first_appears_in_its_round() {
    let rounds: Vec<Vec<String>> = (1..=ROUNDS).map(|n| round(n).iter().map(text_of).collect()).collect();
    let stated = |fact: &Planted, n: usize| rounds[n - 1].iter().any(|text| fact.stated_in(text));

    for fact in PLANTED {
        assert!(fact.stated_in(fact.text), "{} states itself", fact.id);
        let first = (1..=ROUNDS).find(|n| stated(fact, *n));
        assert_eq!(first, Some(fact.round), "{}", fact.id);
        // 否则摘要可能在事实被替换之后又把它说一遍。
        if let Some(by) = fact.replacement() {
            let after = (by.round + 1..=ROUNDS).find(|n| stated(fact, *n));
            assert_eq!(after, None, "{} after its replacement {}", fact.id, by.id);
        }
    }
}

/// 一个知道预置事实的摘要器。它读到的记录陈述了哪个事实，它就陈述哪个，除非输入里也有该事实的替换：
/// 陈述时引用那条记录；那条记录是之前的摘要时，引用该摘要为这个事实引用的记录。
fn oracle(request: &Request) -> FauxStep {
    let Message::User(UserMessage { content, .. }) = &request.messages[1] else {
        panic!("a summary request ends with its input");
    };
    let records: Vec<Value> = serde_json::from_str(content).unwrap();
    let facts = oracle_facts(&records);
    FauxStep::text(json!({"facts": facts, "inferences": ["A scripted incident"], "plans": ["Continue"]}).to_string())
}

/// [`oracle`] 读到摘要请求的输入 `records` 后陈述的事实。
fn oracle_facts(records: &[Value]) -> Vec<Value> {
    // 每条记录的文本，不含条目 ID 与时间戳，因为其中的数字可能与预置的数字相同；摘要的文本也去掉
    // 每个事实所引用的 ID。
    let texts: Vec<(&Value, String, String)> = records
        .iter()
        .map(|record| {
            let message = Message::deserialize(&record["message"]).unwrap();
            let text = text_of(&message);
            let stated: Vec<&str> = text.lines().map(without_cited_ids).collect();
            let stated = stated.join("\n");
            (&record["entryId"], text, stated)
        })
        .collect();
    let source = |fact: &Planted| {
        texts
            .iter()
            .find(|(_, _, stated)| fact.stated_in(stated))
            .map(|(id, text, _)| (*id, text))
    };
    PLANTED
        .iter()
        .filter_map(|fact| {
            let (id, text) = source(fact)?;
            let replaced = fact.replacement().is_some_and(|by| source(by).is_some());
            (!replaced).then(|| json!({"text": fact.text, "sourceEntryIds": cited(id, text, fact)}))
        })
        .collect()
}

/// 文本为 `text` 的记录 `id` 所陈述的事实引用什么：引用这条记录；记录是摘要时，引用它在事实后列出的
/// ID（`- text [id, ...]`）。
fn cited(id: &Value, text: &str, fact: &Planted) -> Vec<Value> {
    if !text.starts_with("<context_summary>") {
        return vec![id.clone()];
    }
    let line = text
        .lines()
        .find(|line| line.starts_with("- ") && fact.stated_in(without_cited_ids(line)))
        .expect("a summary states a fact on a line of its own");
    let (_, ids) = line.rsplit_once(" [").expect("a summary lists the IDs a fact cites");
    ids.trim_end_matches(']').split(", ").map(Value::from).collect()
}

/// 摘要中一行事实去掉末尾所引用的 ID（`- text [id, ...]` 的 `text` 部分）；其他行原样返回。
fn without_cited_ids(line: &str) -> &str {
    match line.strip_prefix("- ").and_then(|fact| fact.rsplit_once(" [")) {
        Some((fact, ids)) if ids.ends_with(']') => fact,
        _ => line,
    }
}

#[test]
fn the_oracle_reads_no_fact_into_the_ids_a_summary_cites() {
    // F5 那一行引用的 ID 恰好含有替换它的 F13 的关键词 1536：F13 并没有被陈述，F5 仍然成立，
    // 引用的仍是摘要为 F5 列出的 ID。
    let summary = "<context_summary>\nEnvironment facts (source entry IDs):\n\
                   - The checkout-api memory limit is 512Mi [e1536f00]\n</context_summary>";
    let records = [json!({"entryId": "s1", "message": Message::user(summary)})];

    let facts = oracle_facts(&records);

    assert_eq!(
        facts,
        [json!({"text": "The checkout-api memory limit is 512Mi", "sourceEntryIds": ["e1536f00"]})]
    );
}

#[tokio::test]
async fn the_evaluation_scores_a_summarizer_that_keeps_every_fact_as_keeping_them_all() {
    let provider = Arc::new(FauxProvider::new((0..ROUNDS).map(|_| FauxStep::compute(oracle))));

    let evaluation = evaluate(
        provider,
        "faux-model",
        Config::default(),
        Seed::in_memory(header()).await,
    )
    .await;

    // 捕获下来；断言失败时显示。
    evaluation.print("faux-model");
    for (index, round) in evaluation.rounds.iter().enumerate() {
        let round_number = index + 1;
        assert_eq!(
            round.outcome,
            Outcome::Completed,
            "round {round_number}: {:?}",
            round.error
        );
        assert!(round.request_bytes > 0, "round {round_number}");
        assert_eq!(
            (round.kept, round.stale, round.old_values),
            (round.expected, 0, 0),
            "round {round_number}"
        );
    }
    // 24 个预置事实，其中 6 个被替换。
    assert_eq!(evaluation.rounds[ROUNDS - 1].expected, 18);
    assert_eq!(evaluation.facts.len(), 18);
}
