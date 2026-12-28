//! 运行层面的行为：内核的中性默认值，上限与预算，重试，取消与丢弃，以及事件的编号与信封。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::Notify;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, ModelCost, ModelMeta, ProviderErrorKind, UserMessage};
use zx_core::AgentConfig;
use zx_core::agent::RunLimits;
use zx_core::events::{Budget, EVENT_SCHEMA_VERSION, Event, EventKind, RequestKind, RunOutcome};
use zx_core::hooks::{FinishedStep, Hook, HookContext, HookResult, StepDecision};
use zx_core::input::Input;
use zx_core::transcript::EntryKind;
use zx_testing::{
    Driven, EchoTool, NotifyingProvider, Start, config, driven, driven_in, fast_retry, request_ids, summarize,
    take_queued_inputs,
};

fn provider(steps: impl IntoIterator<Item = FauxStep>) -> Arc<FauxProvider> {
    Arc::new(FauxProvider::new(steps))
}

fn request_budget(requests: u32) -> RunLimits {
    RunLimits {
        max_model_requests: Some(requests),
        ..RunLimits::default()
    }
}

fn token_budget(tokens: u64) -> RunLimits {
    RunLimits {
        token_budget: Some(tokens),
        ..RunLimits::default()
    }
}

#[test]
fn default_limits_have_no_deadline() {
    assert!(RunLimits::default().timeout.is_none());
}

#[tokio::test]
async fn default_limits_allow_more_than_thirty_requests() {
    let steps = (0..31)
        .map(|index| FauxStep::tool_call(&format!("c{index}"), "echo", json!({"text": "ok"})))
        .chain([FauxStep::text("done")]);
    let provider = provider(steps);
    let runner = driven(AgentConfig {
        limits: RunLimits::default(),
        ..config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!((report.model_requests, report.final_text.as_str()), (32, "done"));
    assert_eq!(provider.requests().len(), 32);
}

#[tokio::test]
async fn default_limits_leave_truncated_answers_for_the_caller() {
    let provider = provider([FauxStep::truncated("part one"), FauxStep::text("part two")]);
    let runner = driven(AgentConfig {
        limits: RunLimits::default(),
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Truncated);
    assert_eq!((report.model_requests, report.final_text.as_str()), (1, "part one"));
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn zero_step_limit_does_not_call_the_provider() {
    let provider = provider([FauxStep::text("must not be requested")]);
    let runner = driven(AgentConfig {
        limits: request_budget(0),
        ..config(provider.clone(), vec![])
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
    assert_eq!(report.model_requests, 0);
    assert!(report.final_text.is_empty());
    assert!(provider.requests().is_empty());
    assert_eq!(
        report.error.as_deref(),
        Some("model request limit reached (max_model_requests = 0)")
    );
}

/// 带 echo 工具的 runner；每个假回答报告 10 个输入 token 与 5 个输出 token。
async fn echo_runner(provider: &Arc<FauxProvider>, limits: RunLimits) -> Driven {
    driven(AgentConfig {
        limits,
        ..config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))])
    })
    .await
}

#[tokio::test]
async fn the_token_budget_stops_a_run_before_the_request_it_cannot_pay_for() {
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "ok"})),
        FauxStep::text("must not be requested"),
    ]);
    let runner = echo_runner(&provider, token_budget(15)).await;

    let report = runner.run("go").await;

    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::Tokens,
            truncated: false
        }
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(report.usage.input_and_output(), 15);
    assert_eq!(
        report.error.as_deref(),
        Some("token budget reached (15 tokens used, token_budget = 15)")
    );
}

#[tokio::test]
async fn the_last_request_may_take_a_run_over_its_token_budget() {
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "ok"})),
        FauxStep::text("done"),
    ]);
    let runner = echo_runner(&provider, token_budget(16)).await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(report.final_text, "done");
    assert_eq!(report.usage.input_and_output(), 30);
}

/// 带 echo 工具的 runner，其模型每个假回答花费 0.01（10 个输入 token，每百万 1000；5 个输出 token
/// 免费），币种与价格所用的相同。
async fn priced_runner(provider: &Arc<FauxProvider>, cost_budget: f64) -> Driven {
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    let price = ModelCost {
        input: 1000.0,
        output: 0.0,
        cache_read: 0.0,
        cache_write: 0.0,
    };
    config.models.insert(
        "test-model".into(),
        ModelMeta {
            context_window: None,
            cost: Some(price),
            takes_images: false,
        },
    );
    driven(AgentConfig {
        limits: RunLimits {
            cost_budget: Some(cost_budget),
            ..RunLimits::default()
        },
        ..config
    })
    .await
}

#[tokio::test]
async fn the_cost_budget_stops_a_run_before_the_request_it_cannot_pay_for() {
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "ok"})),
        FauxStep::text("must not be requested"),
    ]);
    let runner = priced_runner(&provider, 0.01).await;

    let report = runner.run("go").await;

    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::Cost,
            truncated: false
        }
    );
    assert_eq!(provider.requests().len(), 1);
    assert_eq!(
        report.error.as_deref(),
        Some("cost budget reached (0.0100 spent, cost_budget = 0.01)")
    );
}

#[tokio::test]
async fn the_last_request_may_take_a_run_over_its_cost_budget() {
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "ok"})),
        FauxStep::text("done"),
    ]);
    let runner = priced_runner(&provider, 0.015).await;

    let report = runner.run("go").await;

    assert_eq!(
        (report.outcome, report.final_text.as_str()),
        (RunOutcome::Completed, "done")
    );
    assert!(
        (report.usage.total_cost.unwrap() - 0.02).abs() < 1e-9,
        "{:?}",
        report.usage
    );
}

#[tokio::test]
async fn retries_transient_errors_without_repeating_the_prompt() {
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::text("ok"),
    ]);
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("diagnose").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(
        (report.retries, report.model_requests, report.final_text.as_str()),
        (1, 2, "ok")
    );
    // 重试请求里提示词只出现一次，也不含失败的那次尝试。
    assert_eq!(summarize(&provider.requests()[1].messages), ["user:diagnose"]);
    assert!(runner.kinds().contains(&"retry_scheduled"));
}

/// 什么都不保存并拒绝上下文修正，像一张由约束拒绝这类修改的表。
fn refuse_context_edits(_seq: u64, json: &str) -> anyhow::Result<()> {
    let record: Value = serde_json::from_str(json)?;
    anyhow::ensure!(record["type"] != "context_edit", "context edits are refused");
    Ok(())
}

#[tokio::test]
async fn a_retry_whose_edit_cannot_be_recorded_is_neither_counted_nor_announced() {
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::text("must not be requested"),
    ]);
    let runner = driven_in(
        AgentConfig {
            retry: fast_retry(3),
            ..config(provider.clone(), vec![])
        },
        Start::with_records(refuse_context_edits),
    )
    .await;

    let report = runner.run("diagnose").await;

    assert_eq!(report.outcome, RunOutcome::Failed, "{report:?}");
    assert_eq!(report.retries, 0);
    assert!(!runner.kinds().contains(&"retry_scheduled"), "{:?}", runner.kinds());
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn permanent_errors_are_not_retried() {
    let provider = provider([FauxStep::fail(
        ProviderErrorKind::AccessDenied,
        "HTTP 401: invalid api key",
    )]);
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert!(report.error.unwrap_or_default().contains("401"));
}

#[tokio::test]
async fn retrying_stops_after_max_retries() {
    let provider = provider((0..5).map(|_| FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 502: bad gateway")));
    let runner = driven(AgentConfig {
        retry: fast_retry(2),
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 2));
    assert_eq!(provider.requests().len(), 3);
}

#[tokio::test]
async fn a_retry_needs_request_budget_and_keeps_the_provider_error() {
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::text("never sent"),
    ]);
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        limits: request_budget(1),
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert!(report.error.unwrap_or_default().contains("503"));
    assert_eq!(provider.requests().len(), 1);
    assert!(!runner.kinds().contains(&"retry_scheduled"));
}

#[tokio::test]
async fn queued_input_waits_when_no_request_budget_is_left() {
    let provider = provider([FauxStep::text("never sent")]);
    let runner = driven(AgentConfig {
        limits: request_budget(0),
        ..config(provider.clone(), vec![])
    })
    .await;
    runner.queues().steer("later");

    let report = runner.run("go").await;

    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            truncated: false
        }
    );
    assert_eq!(summarize(&runner.transcript().messages()), ["user:go"]);
    assert_eq!(take_queued_inputs(&runner).unwrap(), [Input::from("later")]);
}

#[tokio::test]
async fn a_retried_failure_is_reported_as_a_context_edit() {
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::text("ok"),
    ]);
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..config(provider.clone(), vec![])
    })
    .await;

    runner.run("diagnose").await;

    let edit = runner
        .transcript()
        .entries()
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::ContextEdit(_) => Some(entry.id.clone()),
            _ => None,
        })
        .unwrap();
    let kinds = runner.kinds();
    let reported: Vec<String> = runner
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::ContextEdited { entry_id, .. } => Some(entry_id),
            _ => None,
        })
        .collect();
    assert_eq!(reported, [edit]);
    // 修正在宣布重试之前记录，所以无法记录的重试永远不会被宣布。
    let scheduled = kinds.iter().position(|kind| *kind == "retry_scheduled").unwrap();
    let edited = kinds.iter().position(|kind| *kind == "context_edited").unwrap();
    let second_attempt = kinds.iter().rposition(|kind| *kind == "attempt_start").unwrap();
    assert!(edited < scheduled && scheduled < second_attempt, "{kinds:?}");
}

/// 扣住用户输入 `text` 的第一个 `message_end`，直到运行被丢弃。
struct HoldMessageEnd {
    text: &'static str,
    held: AtomicBool,
    reached: Arc<Notify>,
}

#[async_trait]
impl Hook for HoldMessageEnd {
    fn observes(&self, event: &EventKind) -> bool {
        matches!(event, EventKind::MessageEnd { .. })
    }

    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        if let EventKind::MessageEnd {
            message: Message::User(UserMessage { content, .. }),
            ..
        } = &event.event
            && content == self.text
            && !self.held.swap(true, Ordering::SeqCst)
        {
            self.reached.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn queued_input_is_recorded_once_when_a_run_is_dropped_while_observers_run() {
    let provider = provider([FauxStep::text("answered")]);
    let mut agent = config(provider.clone(), vec![]);
    let reached = Arc::new(Notify::new());
    agent.hooks.push_with_timeout(
        "hold_message_end",
        Arc::new(HoldMessageEnd {
            text: "queued",
            held: AtomicBool::new(false),
            reached: reached.clone(),
        }),
        Duration::from_secs(3600),
    );
    let runner = driven(agent).await;
    runner.queues().steer("queued");

    // 第一次运行记录排队的输入，然后在观察者扣住它时被丢弃。
    tokio::select! {
        _ = runner.run("first") => panic!("the observer holds the first run"),
        () = reached.notified() => {}
    }
    let report = runner.run("second").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let inputs: Vec<String> = summarize(&runner.transcript().messages())
        .into_iter()
        .filter(|message| message.starts_with("user:"))
        .collect();
    assert_eq!(inputs, ["user:first", "user:queued", "user:second"]);
}

#[tokio::test]
async fn a_run_stops_at_the_time_limit() {
    let provider = provider([FauxStep::Hang]);
    let runner = driven(AgentConfig {
        limits: RunLimits {
            timeout: Some(Duration::from_millis(150)),
            ..RunLimits::default()
        },
        ..config(provider.clone(), vec![])
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::TimedOut);
    assert_eq!(report.error.as_deref(), Some("run exceeded the 150ms time limit"));
}

#[tokio::test(start_paused = true)]
async fn of_the_time_limit_and_the_caller_the_first_to_stop_a_run_is_reported() {
    const LIMIT: Duration = Duration::from_secs(60);
    for (limit_first, outcome) in [(true, RunOutcome::TimedOut), (false, RunOutcome::Cancelled)] {
        let runner = driven(AgentConfig {
            limits: RunLimits {
                timeout: Some(LIMIT),
                ..RunLimits::default()
            },
            ..config(provider([FauxStep::Hang]), vec![])
        })
        .await;
        // 读到第一个事件时计时已经开始；此后不读取，运行就不前进，两者都赶在它结束之前。
        let mut run = runner.send("go").unwrap();
        run.next().await.unwrap();
        if limit_first {
            tokio::time::sleep(LIMIT * 2).await;
            runner.cancel();
        } else {
            runner.cancel();
            tokio::time::sleep(LIMIT * 2).await;
        }

        assert_eq!(run.wait().await.outcome, outcome);
    }
}

#[tokio::test]
async fn the_caller_can_cancel_a_waiting_run() {
    let provider = NotifyingProvider::new(FauxProvider::new([FauxStep::Hang]));
    let runner = driven(config(provider.clone(), vec![])).await;
    // 请求开始后即取消。
    let (report, ()) = tokio::join!(runner.run("go"), async {
        provider.started.notified().await;
        runner.cancel();
    });

    assert_eq!(report.outcome, RunOutcome::Cancelled);
}

/// 每一步之后要求再问一次，同时用 provider 收到的取消令牌取消运行。
struct AskAgainAndCancel(Arc<NotifyingProvider>);

#[async_trait]
impl Hook for AskAgainAndCancel {
    async fn finish_step(&self, _finished: &FinishedStep<'_>, _ctx: &HookContext) -> HookResult<StepDecision> {
        self.0.token.lock().unwrap().as_ref().unwrap().cancel();
        Ok(StepDecision::FollowUp("again".into()))
    }
}

#[tokio::test]
async fn a_run_cancelled_as_its_budget_runs_out_is_reported_as_cancelled() {
    let provider = NotifyingProvider::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = AgentConfig {
        limits: request_budget(1),
        ..config(provider.clone(), vec![])
    };
    config
        .hooks
        .push("ask_again_and_cancel", Arc::new(AskAgainAndCancel(provider)));

    let report = driven(config).await.run("go").await;

    assert_eq!((report.outcome, report.model_requests), (RunOutcome::Cancelled, 1));
}

#[tokio::test]
async fn final_text_ignores_answers_from_earlier_runs() {
    let provider = provider([FauxStep::text("old answer")]);
    let runner = driven(config(provider.clone(), vec![])).await;
    runner.run("first").await;

    // 在被读取之前取消，因此在它发出任何请求之前。
    let run = runner.send("second").unwrap();
    runner.cancel();
    let report = run.wait().await;

    assert_eq!(
        (report.outcome, report.final_text.as_str()),
        (RunOutcome::Cancelled, "")
    );
}

/// 一次运行，先因可重试的错误失败一次，然后作答。
async fn retried_run() -> Driven {
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: retry"),
        FauxStep::text("done"),
    ]);
    driven(AgentConfig {
        retry: fast_retry(1),
        ..config(provider, vec![])
    })
    .await
}

#[tokio::test]
async fn every_event_of_a_run_carries_its_ids_and_the_next_sequence_number() {
    let runner = retried_run().await;

    runner.run("go").await;

    let envelopes = runner.envelopes();
    let seqs: Vec<u64> = envelopes.iter().map(|event| event.seq).collect();
    assert_eq!(seqs, (1..=u64::try_from(envelopes.len()).unwrap()).collect::<Vec<_>>());
    let session_id = runner.transcript().header().id.clone();
    for event in &envelopes {
        assert_eq!(event.schema_version, EVENT_SCHEMA_VERSION);
        assert_eq!(event.run_id, envelopes[0].run_id);
        assert_eq!(event.session_id, session_id);
    }
    assert!(matches!(&envelopes[0].event, EventKind::RunStart { model, .. } if model == "test-model"));
    let ends = runner.kinds().iter().filter(|kind| **kind == "run_end").count();
    assert_eq!(ends, 1, "one run_end, however many attempts");
    let first = envelopes.len();
    runner.run("again").await;
    let next = &runner.envelopes()[first..];
    assert_ne!(next[0].run_id, envelopes[0].run_id, "each run has its own ID");
    assert_eq!(next[0].seq, 1);
}

#[tokio::test]
async fn attempts_and_requests_are_numbered_and_name_their_request_records() {
    let runner = retried_run().await;

    runner.run("go").await;

    let all = runner.events();
    let attempts: Vec<u32> = all
        .iter()
        .filter_map(|event| match event {
            EventKind::AttemptStart { attempt } => Some(*attempt),
            _ => None,
        })
        .collect();
    assert_eq!(attempts, [1, 2]);
    let requests: Vec<(RequestKind, u32, String)> = all
        .iter()
        .filter_map(|event| match event {
            EventKind::RequestStart {
                kind,
                attempt,
                entry_id,
                ..
            } => Some((*kind, *attempt, entry_id.clone())),
            _ => None,
        })
        .collect();
    let recorded = request_ids(&runner.transcript());
    assert_eq!(
        requests,
        [
            (RequestKind::Task, 1, recorded[0].clone()),
            (RequestKind::Task, 2, recorded[1].clone())
        ]
    );
    let steps: Vec<u32> = all
        .iter()
        .filter_map(|event| match event {
            EventKind::StepStart { step } | EventKind::StepEnd { step } => Some(*step),
            _ => None,
        })
        .collect();
    assert_eq!(steps, [1, 1, 2, 2], "step numbers continue across attempts");
}

#[tokio::test]
async fn each_attempt_reports_how_it_ended() {
    let runner = retried_run().await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let ended: Vec<RunOutcome> = runner
        .events()
        .iter()
        .filter_map(|event| match event {
            EventKind::AttemptEnd { outcome } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        ended,
        [RunOutcome::Failed, RunOutcome::Completed],
        "the failed attempt, then its retry"
    );
}

struct Uppercase;

#[async_trait]
impl Hook for Uppercase {
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        Ok(text.to_uppercase())
    }
}

#[tokio::test]
async fn messages_and_context_edits_name_their_session_entries() {
    let provider = provider([FauxStep::text("done")]);
    let mut config = config(provider, vec![]);
    config.hooks.push("uppercase", Arc::new(Uppercase));
    let runner = driven(config).await;

    runner.run("go").await;

    let reported: Vec<(&'static str, String)> = runner
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::MessageEnd { entry_id, .. } => Some(("message", entry_id)),
            EventKind::ContextEdited { entry_id, .. } => Some(("context_edit", entry_id)),
            _ => None,
        })
        .collect();
    let recorded: Vec<(&'static str, String)> = runner
        .transcript()
        .entries()
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Message(_) | EntryKind::ContextEdit(_)))
        .map(|entry| (entry.kind.name(), entry.id.clone()))
        .collect();
    assert_eq!(reported, recorded);
    assert_eq!(reported.len(), 3, "the input, its rewrite and the answer");
}
