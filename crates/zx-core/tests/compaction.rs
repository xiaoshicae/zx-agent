//! 手动与自动的摘要：请求里有什么、计入哪些预算、引用的校验、失败与暂停、各种上限、超时与取消。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{
    AssistantMessage, ContentBlock, Message, Provider, ProviderErrorKind, StopReason, ToolResultMessage, Usage,
    UserMessage,
};
use zx_core::AgentConfig;
use zx_core::agent::RunLimits;
use zx_core::compaction::{Config, DEFAULT_MAX_SUMMARY_TOKENS, MAX_SOURCE_BYTES, Outcome, Report};
use zx_core::events::{Budget, Event, EventKind, RunOutcome};
use zx_core::hooks::{ContextEdit, Hook, HookContext};
use zx_core::session::SessionError;
use zx_core::transcript::{Entry, EntryKind};
use zx_testing::{
    EchoTool, EditingProvider, NotifyingProvider, Seed, config, driven, driven_in, fast_retry, header,
    replayed_requests, seeded_session, summarize, summary_json,
};

fn budget() -> Config {
    Config {
        keep_recent_bytes: 1,
        timeout: Duration::from_secs(1),
        ..Config::default()
    }
}

/// `provider` 的 agent，按 [`budget`] 摘要，只在被要求时。
fn manual(provider: Arc<dyn Provider>) -> AgentConfig {
    AgentConfig {
        compaction: budget(),
        ..config(provider, vec![])
    }
}

/// `provider` 的 agent，上下文超过 256 个 token 时按 [`budget`] 自动摘要。
fn automatic(provider: Arc<dyn Provider>) -> AgentConfig {
    let mut agent = manual(provider);
    agent.compaction.trigger_tokens = Some(256);
    agent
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
    let session = driven_in(manual(provider.clone()), seed).await;
    let compact = session.compact().await.unwrap();
    assert_eq!(compact.outcome, Outcome::Completed, "{compact:?}");
    assert_eq!(compact.requests, 1);
    assert_eq!(compact.usage.total_tokens, 15);
    assert!(compact.output_bytes < compact.input_bytes);
    assert_eq!(session.kinds(), ["compaction_start", "request_start", "compaction_end"]);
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
    let runner = driven_in(
        AgentConfig {
            limits: RunLimits {
                max_model_requests: Some(2),
                ..RunLimits::default()
            },
            ..automatic(provider.clone())
        },
        seed,
    )
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.model_requests, 2);
    assert_eq!(report.usage.total_tokens, 30);
    assert_eq!(provider.requests().len(), 2);
    let messages = runner.transcript().messages();
    assert_eq!(provider.requests()[1].messages, messages[..messages.len() - 1]);
    // 摘要请求计入预算，但只有任务请求算一个步骤。
    let steps: Vec<_> = runner
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::StepStart { step } | EventKind::StepEnd { step } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(steps, [1, 1]);
    let kinds = runner.kinds();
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
    let mut config = automatic(provider.clone());
    config.hooks.push("steer_after_summary", Arc::new(SteerAfterSummary));
    let runner = driven_in(config, seed).await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert!(
        matches!(provider.requests()[1].messages.last(), Some(Message::User(UserMessage { content, .. })) if content == "new correction")
    );
    assert_eq!(report.model_requests, 2);
}

#[tokio::test]
async fn a_summary_that_spends_the_budget_leaves_no_task_request() {
    for (limits, spent) in [
        (
            RunLimits {
                max_model_requests: Some(1),
                ..RunLimits::default()
            },
            Budget::ModelRequests,
        ),
        (
            RunLimits {
                token_budget: Some(15),
                ..RunLimits::default()
            },
            Budget::Tokens,
        ),
    ] {
        let (seed, old) = seeded_session().await;
        let provider = Arc::new(FauxProvider::new([
            FauxStep::text(summary_json(&old)),
            FauxStep::text("must not be sent"),
        ]));
        let runner = driven_in(
            AgentConfig {
                limits,
                ..automatic(provider.clone())
            },
            seed,
        )
        .await;
        let report = runner.run("continue").await;
        assert_eq!(
            report.outcome,
            RunOutcome::BudgetExhausted {
                budget: spent,
                truncated: false
            }
        );
        assert_eq!((report.model_requests, report.usage.total_tokens), (1, 15));
        assert!(report.final_text.is_empty(), "a summary is never a task answer");
        assert_eq!(provider.requests().len(), 1);
        assert!(runner.transcript().latest_compaction().is_some());
    }
}

#[tokio::test]
async fn sdk_defaults_do_not_make_summary_requests() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::text("normal task answer")]));
    let runner = driven_in(config(provider.clone(), vec![]), seed).await;
    assert_eq!(runner.run("go").await.outcome, RunOutcome::Completed);
    assert_eq!(provider.requests().len(), 1);
    // 请求检查点总会写入；不能出现摘要记录。
    assert!(runner.transcript().entries().iter().all(|entry| matches!(
        entry.kind,
        EntryKind::Message(_) | EntryKind::RequestConfig { .. } | EntryKind::RequestStarted(_)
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
    let runner = driven_in(manual(provider.clone()), seed).await;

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
    let runner = driven_in(manual(provider.clone()), seed).await;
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
    let runner = driven_in(manual(provider.clone()), seed).await;
    assert_eq!(runner.compact().await.unwrap().outcome, Outcome::Completed);
    drop(runner);
    // 钩子可以省略任何消息，包括摘要保留下来的那条。
    let mut seed = stored.open().await.unwrap();
    seed.append_context_edit(&boundary, None).await.unwrap();
    let runner = driven_in(manual(provider.clone()), seed).await;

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
        let runner = driven_in(
            AgentConfig {
                retry: fast_retry(3),
                ..automatic(provider.clone())
            },
            seed,
        )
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
    let runner = driven_in(
        AgentConfig {
            tools: vec![Arc::new(EchoTool::new("echo"))],
            ..automatic(unmetered(&provider))
        },
        seed,
    )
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
    let runner = driven_in(manual(provider), seed).await;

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
    let runner = driven_in(manual(provider), seed).await;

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
    let runner = driven_in(automatic(unmetered(&provider)), seed).await;
    let first = runner.run("continue").await;
    assert_eq!(first.final_text, "first answer", "{first:?}");

    let second = runner.run("try again").await;

    assert_eq!(second.outcome, RunOutcome::Completed, "{second:?}");
    assert_eq!(second.final_text, "answered");
    assert!(runner.transcript().latest_compaction().is_some());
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
    let mut config = automatic(unmetered(&provider));
    config
        .hooks
        .push_with_timeout("hold", Arc::new(Hold(waiting.clone())), Duration::from_secs(3600));
    let runner = driven_in(config, seed).await;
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
    let runner = driven_in(automatic(unmetered(&provider)), seed).await;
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
    let runner = driven_in(automatic(unmetered(&provider)), seed).await;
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
    let runner = driven(automatic(provider.clone())).await;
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
    let mut config = automatic(provider.clone());
    config.hooks.push("correct", Arc::new(Correct));
    let runner = driven_in(config, seed).await;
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
    let mut config = automatic(provider.clone());
    config
        .hooks
        .push("edit_input_then_summary", Arc::new(EditInputThenSummary));
    let runner = driven_in(config, seed).await;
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
    let session = driven_in(manual(provider.clone()), seed).await;
    let mut compact = Box::pin(session.compact());
    provider.wait_for_start(&mut compact).await;
    assert!(session.kinds().contains(&"compaction_start"));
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
    let session = driven_in(manual(provider.clone()), seed).await;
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
    let runner = driven_in(
        AgentConfig {
            compaction: Config {
                timeout: Duration::from_millis(10),
                ..budget()
            },
            ..config(provider, vec![])
        },
        seed,
    )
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
async fn a_provider_that_panics_fails_the_compaction_and_not_the_process() {
    let (seed, _) = seeded_session().await;
    let provider = EditingProvider {
        provider: Arc::new(FauxProvider::new([FauxStep::text("an answer")])),
        edit: |_| panic!("a bug of the provider"),
    };
    let runner = driven_in(manual(Arc::new(provider)), seed).await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Failed);
    assert_eq!(report.error.as_deref(), Some("summary panicked"));
}

#[tokio::test]
async fn a_source_over_its_byte_limit_is_not_sent() {
    let (mut seed, _) = seeded_session().await;
    seed.append_message(Message::user("x".repeat(MAX_SOURCE_BYTES)))
        .await
        .unwrap();
    seed.append_message(Message::user("latest")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("should not be sent")]));
    let runner = driven_in(manual(provider.clone()), seed).await;
    let report = runner.compact().await.unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("source exceeds"));
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn a_summary_over_its_byte_limit_is_not_kept() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::text("x".repeat(65 * 1024))]));
    let runner = driven_in(manual(provider), seed).await;
    let report = runner.compact().await.unwrap();
    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("exceeds 65536"));
    assert!(runner.transcript().latest_compaction().is_none());
}

#[tokio::test]
async fn a_summary_over_its_byte_limit_that_came_whole_is_still_paid_for() {
    let (seed, _) = seeded_session().await;
    // 不经增量给出整个回答的 provider：到手时才看得出越过了上限，用量也已知道。
    let whole = EditingProvider {
        provider: Arc::new(FauxProvider::new([FauxStep::text("short")])),
        edit: |answer| {
            answer.content = vec![ContentBlock::Text {
                text: "x".repeat(65 * 1024),
            }];
            answer.usage.output = 7;
        },
    };
    let runner = driven_in(manual(Arc::new(whole)), seed).await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Failed);
    assert!(report.error.unwrap().contains("exceeds 65536"));
    assert_eq!(report.usage.output, 7);
    // 超大的回答不写进会话，它的用量写。
    let transcript = runner.transcript();
    let failed = transcript.entries().iter().find_map(|entry| match &entry.kind {
        EntryKind::CompactionFailed(failed) => Some(failed),
        _ => None,
    });
    let failed = failed.expect("the failure is recorded");
    assert_eq!((failed.usage.output, &failed.response), (7, &None));
}

/// 对预置的会话做一次摘要。模型的回答是 `answer` 根据旧条目的 ID 生成的块；
/// 结果表示会话现在是否有摘要。
async fn compact_answering(answer: impl FnOnce(&str) -> Vec<ContentBlock>) -> (Report, bool) {
    let (seed, old) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::Respond {
        blocks: answer(&old),
        stop: StopReason::Stop,
    }]));
    let runner = driven_in(manual(provider), seed).await;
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

#[tokio::test]
async fn the_run_timeout_also_bounds_automatic_compaction() {
    let (seed, _) = seeded_session().await;
    let provider = Arc::new(FauxProvider::new([FauxStep::Hang]));
    let runner = driven_in(
        AgentConfig {
            limits: RunLimits {
                timeout: Some(Duration::from_millis(10)),
                ..RunLimits::default()
            },
            ..automatic(provider.clone())
        },
        seed,
    )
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
    let runner = driven(AgentConfig {
        compaction: Config {
            trigger_tokens: Some(450),
            ..budget()
        },
        ..config(unmetered(&provider), vec![Arc::new(EchoTool::new("echo"))])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "done");
    assert!(runner.kinds().contains(&"compaction_end"), "{:?}", runner.kinds());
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
async fn a_run_that_had_nothing_to_summarize_at_first_summarizes_once_it_has() {
    let provider = Arc::new(FauxProvider::new([
        // 单独这一个结果就超过触发值，而此时除了提示词与最近一轮交互，没有更旧的内容。
        FauxStep::tool_call("c1", "echo", json!({"text": "x".repeat(4000)})),
        FauxStep::tool_call("c2", "echo", json!({"text": "small"})),
        FauxStep::compute(|request| FauxStep::text(zx_testing::summary_of_the_source(request))),
        FauxStep::text("done"),
    ]));
    let runner = driven(AgentConfig {
        compaction: Config {
            trigger_tokens: Some(450),
            ..budget()
        },
        ..config(unmetered(&provider), vec![Arc::new(EchoTool::new("echo"))])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.final_text, "done", "{report:?}");
    let context = summarize(&provider.requests()[3].messages);
    assert_eq!(context[0], "user:go", "{context:?}");
    assert!(context[1].starts_with("user:<context_summary>"), "{}", context[1]);
    assert_eq!(context[2..], ["assistant:calls[c2]", "tool:c2=small"]);
}

#[tokio::test]
async fn a_summary_after_a_continued_answer_keeps_the_prompt_and_not_the_request_to_go_on() {
    let mut seed = Seed::in_memory(header()).await;
    let prompt = seed.append_message(Message::user("fix the bug")).await.unwrap();
    let answer = |reason, text: &str| {
        let text = ContentBlock::Text { text: text.into() };
        Message::Assistant(AssistantMessage::new("faux", "m", reason, vec![text]))
    };
    let cut = answer(StopReason::Length, &"part one ".repeat(100));
    seed.append_message(cut).await.unwrap();
    seed.append_message(Message::continuation("go on")).await.unwrap();
    seed.append_message(answer(StopReason::Stop, "part two")).await.unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text(summary_json(&prompt))]));
    let runner = driven_in(manual(provider), seed).await;

    let report = runner.compact().await.unwrap();

    assert_eq!(report.outcome, Outcome::Completed, "{report:?}");
    let context = summarize(&runner.transcript().messages());
    assert_eq!(context.len(), 3, "{context:?}");
    assert_eq!(context[0], "user:fix the bug");
    assert!(context[1].starts_with("user:<context_summary>"), "{}", context[1]);
    assert_eq!(context[2], "assistant:part two");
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
    let runner = driven_in(
        AgentConfig {
            compaction: Config {
                trigger_tokens: Some(64 * 1024),
                ..Config::default()
            },
            ..config(provider, vec![])
        },
        seed,
    )
    .await;
    let report = runner.run("continue").await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.model_requests, 2);
}
