//! 被输出上限截断的回答的续写（`ContinueOnLength`）：怎么问、怎么接上，以及它占用的预算。

use std::sync::Arc;

use zx_ai::ProviderErrorKind;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::continuation::ContinueOnLength;
use zx_core::AgentConfig;
use zx_core::agent::RunLimits;
use zx_core::events::{Budget, EventKind, RunOutcome};
use zx_testing::{config, driven, fast_retry, summarize};

fn provider(steps: impl IntoIterator<Item = FauxStep>) -> Arc<FauxProvider> {
    Arc::new(FauxProvider::new(steps))
}

/// 围绕 `provider`、不带工具的 agent，它的钩子 `hook` 续写被截断的回答。
fn continuing(provider: &Arc<FauxProvider>, hook: ContinueOnLength) -> AgentConfig {
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("continue_on_length", Arc::new(hook));
    config
}

/// 续写一次的 agent，与无人值守的 agent 一样。
fn once(provider: &Arc<FauxProvider>) -> AgentConfig {
    continuing(provider, ContinueOnLength::new(1))
}

#[tokio::test]
async fn continues_a_truncated_answer_and_joins_the_parts() {
    let provider = provider([FauxStep::truncated("Part one, "), FauxStep::text("part two.")]);
    let runner = driven(once(&provider)).await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(
        (report.model_requests, report.final_text.as_str()),
        (2, "Part one, part two.")
    );
    let second = summarize(&provider.requests()[1].messages);
    assert_eq!(second[..2], ["user:go", "assistant:Part one, "]);
    assert!(
        second[2].starts_with("user:Your previous response was cut off"),
        "{second:?}"
    );
}

#[tokio::test]
async fn a_continuation_asks_with_the_prompt_the_host_gives() {
    let provider = provider([FauxStep::truncated("Part one, "), FauxStep::text("part two.")]);
    let hook = ContinueOnLength::new(1).with_prompt("Go on where you stopped.");
    let runner = driven(continuing(&provider, hook)).await;

    let report = runner.run("go").await;

    assert_eq!(report.final_text, "Part one, part two.");
    let second = summarize(&provider.requests()[1].messages);
    assert_eq!(
        second,
        ["user:go", "assistant:Part one, ", "user:Go on where you stopped."]
    );
}

#[tokio::test]
async fn a_continuation_that_repeats_the_cut_line_is_joined_once() {
    let provider = provider([
        FauxStep::truncated("Steps:\n1. Check logs\n2. Add a pre-deploy"),
        FauxStep::text("2. Add a pre-deploy check."),
    ]);
    let runner = driven(once(&provider)).await;

    let report = runner.run("go").await;

    assert_eq!(report.final_text, "Steps:\n1. Check logs\n2. Add a pre-deploy check.");
}

#[tokio::test]
async fn continuations_count_against_the_step_limit() {
    let provider = provider([FauxStep::truncated("a"), FauxStep::text("b")]);
    let runner = driven(AgentConfig {
        limits: RunLimits {
            max_model_requests: Some(1),
            ..RunLimits::default()
        },
        ..once(&provider)
    })
    .await;

    let report = runner.run("go").await;

    // 请求次数用完，回答被截断：续写还需要一次。
    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::ModelRequests,
            truncated: true
        }
    );
    assert_eq!(report.final_text, "a");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_cut_off_answer_that_the_token_budget_leaves_no_continuation_for_says_both() {
    // 每个假回答报告 15 个 token，正是预算剩下的全部。
    let provider = provider([FauxStep::truncated("part one"), FauxStep::text("never sent")]);
    let runner = driven(AgentConfig {
        limits: RunLimits {
            token_budget: Some(15),
            ..RunLimits::default()
        },
        ..once(&provider)
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!(
        report.outcome,
        RunOutcome::BudgetExhausted {
            budget: Budget::Tokens,
            truncated: true
        }
    );
    assert_eq!(report.final_text, "part one");
    assert_eq!(provider.requests().len(), 1);
    let error = report.error.unwrap_or_default();
    assert!(
        error.contains("token budget reached") && error.contains("cut off"),
        "{error}"
    );
}

#[tokio::test]
async fn the_budget_and_the_step_numbers_span_the_attempts_of_a_run() {
    // 第一个请求失败并重试；重试的回答被截断，续写它需要第三个请求，而运行的上限为两个，不够了。
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::truncated("part one"),
        FauxStep::text("never sent"),
    ]);
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        limits: RunLimits {
            max_model_requests: Some(2),
            ..RunLimits::default()
        },
        ..once(&provider)
    })
    .await;

    let report = runner.run("go").await;

    let cut_off = RunOutcome::BudgetExhausted {
        budget: Budget::ModelRequests,
        truncated: true,
    };
    assert_eq!((report.outcome, report.retries, report.model_requests), (cut_off, 1, 2));
    assert_eq!(provider.requests().len(), 2);
    let steps: Vec<u32> = runner
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::StepStart { step } => Some(step),
            _ => None,
        })
        .collect();
    assert_eq!(steps, [1, 2], "the retry's step goes on from the failed one");
}

#[tokio::test]
async fn continuation_budget_is_not_reset_after_a_provider_retry() {
    let provider = provider([
        FauxStep::truncated("甲"),
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503"),
        FauxStep::truncated("乙"),
        FauxStep::text("never"),
    ]);
    let runner = driven(AgentConfig {
        retry: fast_retry(1),
        ..once(&provider)
    })
    .await;
    let report = runner.run("go").await;
    assert_eq!(
        (report.outcome, report.model_requests, report.retries),
        (RunOutcome::Truncated, 3, 1)
    );
    assert_eq!(report.final_text, "甲乙");
    assert_eq!(report.usage.total_tokens, 30);
    assert_eq!(provider.requests().len(), 3);
}
