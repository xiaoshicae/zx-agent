//! 策略与审批：各策略取最严的结论，人的回答与它的有效范围，没有人回答时怎么办，以及事件与报告怎样说明。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{Message, ToolCall};
use zx_core::events::{ApprovalRequest, ApprovalResult, EventKind, RunOutcome};
use zx_core::policy::{ApprovalDecision, ApprovalMode, PolicyDecision, ToolPolicy};
use zx_core::{AgentConfig, RunContext};
use zx_testing::{Approver, Driven, EchoTool, config, driven, driven_by, run_approved, run_prompt};

struct Decides(PolicyDecision);

#[async_trait]
impl ToolPolicy for Decides {
    async fn check(&self, _call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        self.0.clone()
    }
}

#[tokio::test]
async fn a_later_allow_does_not_override_an_ask_without_a_human() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "echo", json!({"text": "no"})),
        FauxStep::text("handled"),
    ]));
    let tool = Arc::new(EchoTool::new("echo"));
    let mut config = config(provider.clone(), vec![tool.clone()]);
    config.policies.push(
        "decision",
        Arc::new(Decides(PolicyDecision::Ask("review required".into()))),
    );
    config
        .policies
        .push("decision", Arc::new(Decides(PolicyDecision::Allow)));
    let (result, _) = run_prompt(config, &mut Vec::new(), "go").await;
    assert_eq!(result.outcome, RunOutcome::Completed);
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(&provider.requests()[1].messages[2], Message::ToolResult(output) if output.is_error && output.content.contains("no human"))
    );
}

/// 模型 `provider` 与工具 `tool` 的 agent，其策略对每个调用都询问，理由是 "review"。
fn asking(provider: Arc<FauxProvider>, tool: Arc<EchoTool>) -> AgentConfig {
    let mut config = config(provider, vec![tool]);
    let ask = Decides(PolicyDecision::Ask("review".into()));
    config.policies.push("decision", Arc::new(ask));
    config
}

struct CountingApprover {
    approval: ApprovalDecision,
    calls: AtomicUsize,
}

#[async_trait]
impl Approver for CountingApprover {
    async fn confirm(&self, request: &ApprovalRequest) -> Option<ApprovalDecision> {
        assert_eq!(request.reason, "review");
        self.calls.fetch_add(1, Ordering::SeqCst);
        Some(self.approval.clone())
    }
}

struct SwitchPolicy(Arc<AtomicBool>);

#[async_trait]
impl ToolPolicy for SwitchPolicy {
    async fn check(&self, _call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        if self.0.load(Ordering::SeqCst) {
            PolicyDecision::Deny("revoked".into())
        } else {
            PolicyDecision::Ask("review".into())
        }
    }
}

#[tokio::test]
async fn session_grants_require_exact_arguments_and_never_override_deny() {
    let steps = (0..4).flat_map(|index| {
        [
            FauxStep::tool_call(
                &format!("c{index}"),
                "echo",
                json!({"text": if index == 2 { "different" } else { "same" }}),
            ),
            FauxStep::text("done"),
        ]
    });
    let provider = Arc::new(FauxProvider::new(steps));
    let tool = Arc::new(EchoTool::new("echo"));
    let denied = Arc::new(AtomicBool::new(false));
    let host = Arc::new(CountingApprover {
        approval: ApprovalDecision::AllowSession,
        calls: AtomicUsize::new(0),
    });
    let mut config = config(provider, vec![tool.clone()]);
    config.policies.push("switch", Arc::new(SwitchPolicy(denied.clone())));
    let runner = driven_by(config, host.clone()).await;
    for _ in 0..3 {
        assert_eq!(runner.run("go").await.outcome, RunOutcome::Completed);
    }
    assert_eq!(host.calls.load(Ordering::SeqCst), 2, "different args must ask again");
    denied.store(true, Ordering::SeqCst);
    runner.run("go").await;
    assert_eq!(host.calls.load(Ordering::SeqCst), 2, "deny must bypass approvals");
    assert_eq!(tool.calls.load(Ordering::SeqCst), 3);
}

/// 被询问后从不回答；被询问时发出通知。
struct WaitingHost(Arc<tokio::sync::Notify>);

#[async_trait]
impl Approver for WaitingHost {
    async fn confirm(&self, _request: &ApprovalRequest) -> Option<ApprovalDecision> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test]
async fn an_approval_nobody_answers_in_time_blocks_the_call_and_the_loop_goes_on() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "echo", json!({})),
        FauxStep::text("handled"),
    ]));
    let tool = Arc::new(EchoTool::new("echo"));
    let mut config = asking(provider.clone(), tool.clone());
    config.approval_mode = ApprovalMode::Wait(Duration::from_millis(1));
    let host = Arc::new(WaitingHost(Arc::default()));
    let (result, _) = run_approved(config, host, "go").await;
    assert_eq!(result.outcome, RunOutcome::Completed);
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(&provider.requests()[1].messages[2], Message::ToolResult(output) if output.is_error && output.content.contains("nobody answered the approval request"))
    );
}

#[test]
fn nobody_answers_approvals_unless_the_host_says_it_does() {
    let config = config(Arc::new(FauxProvider::new([])), vec![]);
    assert_eq!(config.approval_mode, ApprovalMode::Deny);
}

// 只有按 JSON Schema 校验参数的构建才在询问之前检查。
#[cfg(feature = "json-schema")]
#[tokio::test]
async fn invalid_tool_arguments_are_rejected_before_policy_and_approval() {
    struct CountBefore(Arc<AtomicUsize>);

    #[async_trait]
    impl ToolPolicy for CountBefore {
        async fn check(&self, _call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
            self.0.fetch_add(1, Ordering::SeqCst);
            PolicyDecision::Ask("review".into())
        }
    }
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c", "echo", json!(["not an object"])),
        FauxStep::text("handled"),
    ]));
    let checks = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(CountingApprover {
        approval: ApprovalDecision::AllowOnce,
        calls: AtomicUsize::new(0),
    });
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    config.policies.push("count", Arc::new(CountBefore(checks.clone())));
    run_approved(config, host.clone(), "go").await;
    assert_eq!(checks.load(Ordering::SeqCst), 0);
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert!(
        matches!(&provider.requests()[1].messages[2], Message::ToolResult(output) if output.is_error && output.content.starts_with("Not executed: the arguments of"))
    );
}

/// 一次运行中的策略决定与审批，按顺序排列，形如 `(call, what)` 对。
fn approvals(session: &Driven) -> Vec<(String, String)> {
    session
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::ToolDecision {
                tool_call_id, decision, ..
            } => Some((tool_call_id, format!("{decision:?}"))),
            EventKind::ApprovalRequested(request) => Some((request.tool_call_id, "requested".into())),
            EventKind::ApprovalResolved {
                tool_call_id, approval, ..
            } => Some((tool_call_id, format!("{approval:?}"))),
            _ => None,
        })
        .collect()
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(call, what)| ((*call).to_string(), (*what).to_string()))
        .collect()
}

#[tokio::test]
async fn the_policy_decision_of_every_call_is_reported_with_its_reason() {
    for decision in [PolicyDecision::Allow, PolicyDecision::Deny("not on the list".into())] {
        let provider = Arc::new(FauxProvider::new([
            FauxStep::tool_call("c1", "echo", json!({})),
            FauxStep::text("done"),
        ]));
        let mut config = config(provider, vec![Arc::new(EchoTool::new("echo"))]);
        config.policies.push("decision", Arc::new(Decides(decision.clone())));

        let (_, events) = run_prompt(config, &mut Vec::new(), "go").await;

        let decisions: Vec<_> = events
            .events()
            .into_iter()
            .filter_map(|event| match event {
                EventKind::ToolDecision { decision, .. } => Some(decision),
                _ => None,
            })
            .collect();
        assert_eq!(decisions, [decision]);
        assert_eq!(approvals(&events).len(), 1, "nobody is asked");
    }
}

#[tokio::test]
async fn approvals_are_reported_when_asked_and_when_remembered() {
    for (approval, executions, expected) in [
        (
            ApprovalDecision::AllowOnce,
            2,
            pairs(&[
                ("c1", r#"Ask("review")"#),
                ("c1", "requested"),
                ("c1", "AllowOnce"),
                ("c2", r#"Ask("review")"#),
                ("c2", "requested"),
                ("c2", "AllowOnce"),
            ]),
        ),
        (
            ApprovalDecision::AllowSession,
            2,
            pairs(&[
                ("c1", r#"Ask("review")"#),
                ("c1", "requested"),
                ("c1", "AllowSession"),
                ("c2", r#"Ask("review")"#),
                ("c2", "Remembered"),
            ]),
        ),
        (
            ApprovalDecision::Deny("declined".into()),
            0,
            pairs(&[
                ("c1", r#"Ask("review")"#),
                ("c1", "requested"),
                ("c1", "Denied"),
                ("c2", r#"Ask("review")"#),
                ("c2", "requested"),
                ("c2", "Denied"),
            ]),
        ),
    ] {
        let provider = Arc::new(FauxProvider::new([
            FauxStep::tool_calls(vec![
                ("c1", "echo", json!({"text": "same"})),
                ("c2", "echo", json!({"text": "same"})),
            ]),
            FauxStep::text("done"),
        ]));
        let tool = Arc::new(EchoTool::new("echo"));
        let config = asking(provider, tool.clone());
        let host = Arc::new(CountingApprover {
            approval,
            calls: AtomicUsize::new(0),
        });

        let (_, events) = run_approved(config, host, "go").await;

        assert_eq!(approvals(&events), expected);
        assert_eq!(tool.calls.load(Ordering::SeqCst), executions);
    }
}

/// 过 `delay` 之后才回答，像一个要想一下的人。
struct SlowApprover(Duration);

#[async_trait]
impl Approver for SlowApprover {
    async fn confirm(&self, _request: &ApprovalRequest) -> Option<ApprovalDecision> {
        tokio::time::sleep(self.0).await;
        Some(ApprovalDecision::AllowOnce)
    }
}

#[tokio::test]
async fn a_resolved_approval_reports_how_long_it_waited() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "echo", json!({})),
        FauxStep::text("done"),
    ]));
    let config = asking(provider, Arc::new(EchoTool::new("echo")));
    let host = Arc::new(SlowApprover(Duration::from_millis(20)));

    let (_, events) = run_approved(config, host, "go").await;

    let waited: Vec<u64> = events
        .events()
        .into_iter()
        .filter_map(|event| match event {
            EventKind::ApprovalResolved { wait_ms, .. } => Some(wait_ms),
            _ => None,
        })
        .collect();
    assert_eq!(waited.len(), 1);
    assert!(waited[0] >= 20, "{waited:?}");
}

#[tokio::test]
async fn an_approval_ends_as_denied_without_anyone_to_ask_and_as_timed_out_without_an_answer() {
    for (approval_mode, ended) in [
        (ApprovalMode::Deny, ApprovalResult::Denied),
        (ApprovalMode::Wait(Duration::from_millis(1)), ApprovalResult::TimedOut),
    ] {
        let provider = Arc::new(FauxProvider::new([
            FauxStep::tool_call("c", "echo", json!({})),
            FauxStep::text("handled"),
        ]));
        let mut config = asking(provider, Arc::new(EchoTool::new("echo")));
        config.approval_mode = approval_mode;

        let (_, events) = run_prompt(config, &mut Vec::new(), "go").await;

        let resolved: Vec<_> = events
            .events()
            .into_iter()
            .filter_map(|event| match event {
                EventKind::ApprovalResolved {
                    approval_id,
                    approval,
                    reason,
                    ..
                } => Some((approval, approval_id.is_some(), reason.is_some())),
                _ => None,
            })
            .collect();
        assert_eq!(resolved, [(ended, true, true)]);
    }
}

#[tokio::test]
async fn an_approval_interrupted_by_cancellation_is_reported_as_cancelled() {
    let provider = Arc::new(FauxProvider::new([FauxStep::tool_call("c", "echo", json!({}))]));
    let entered = Arc::new(tokio::sync::Notify::new());
    let tool = Arc::new(EchoTool::new("echo"));
    let config = asking(provider, tool.clone());
    let runner = driven_by(config, Arc::new(WaitingHost(entered.clone()))).await;

    let (report, ()) = tokio::join!(runner.run("go"), async {
        entered.notified().await;
        runner.cancel();
    });

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert_eq!(
        approvals(&runner),
        pairs(&[("c", r#"Ask("review")"#), ("c", "requested"), ("c", "Cancelled")])
    );
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
}

/// 拒绝 `c1`，对 `c2` 询问（没有宿主时没有人批准），其余放行。
struct DenyFirstAskSecond;

#[async_trait]
impl ToolPolicy for DenyFirstAskSecond {
    async fn check(&self, call: &ToolCall, _ctx: &RunContext) -> PolicyDecision {
        match call.id.as_str() {
            "c1" => PolicyDecision::Deny("not here".into()),
            "c2" => PolicyDecision::Ask("check first".into()),
            _ => PolicyDecision::Allow,
        }
    }
}

#[tokio::test]
async fn calls_a_policy_or_an_approval_denied_are_counted_in_the_report() {
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_calls(vec![
            ("c1", "echo", json!({"text": "a"})),
            ("c2", "echo", json!({"text": "b"})),
            ("c3", "echo", json!({"text": "c"})),
        ]),
        FauxStep::text("done anyway"),
    ]));
    let mut config = config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]);
    config
        .policies
        .push("deny_first_ask_second", Arc::new(DenyFirstAskSecond));
    let runner = driven(config).await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(report.denied_calls, 2);
}
