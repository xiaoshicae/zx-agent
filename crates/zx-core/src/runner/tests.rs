use std::path::Path;
use std::sync::atomic::Ordering;

use async_trait::async_trait;

use super::*;
use crate::ai::faux::{FauxProvider, FauxStep};
use crate::ai::{Message, ProviderErrorKind, UserMessage};
use crate::hooks::{Hook, HookContext, HookResult};
use crate::tools::{Tool, Toolbox};
use crate::transcript::{CustomType, FailingSink, TranscriptHeader};

#[test]
fn default_request_limit_is_unbounded() {
    assert_eq!(RunLimits::default().max_model_requests, None);
}

#[test]
fn default_token_budget_is_unbounded() {
    assert_eq!(RunLimits::default().token_budget, None);
}

/// 向 `provider` 请求、带着 `tools`、没有系统提示词的运行。
fn config(provider: &Arc<FauxProvider>, tools: Vec<Arc<dyn Tool>>) -> RunnerConfig {
    RunnerConfig {
        tools: Toolbox::new(tools).unwrap(),
        ..RunnerConfig::new(provider.clone(), "m")
    }
}

/// 在 `runner` 上把 `prompt` 运行到结束，由 `cancel` 取消，读取方丢弃所有事件。
async fn run(runner: &mut Runner, prompt: &str, cancel: &CancellationToken) -> RunReport {
    let (sender, mut receiver) = mpsc::channel(1);
    let link = RunLink {
        id: "run".into(),
        cancel: cancel.clone(),
        sender,
    };
    let running = runner.run(Start::Message(prompt.into()), &link);
    tokio::pin!(running);
    loop {
        tokio::select! {
            report = &mut running => return report,
            Some(_) = receiver.recv() => {}
        }
    }
}

/// 写入内容包含 `needle` 时都失败，像在那条记录处写满的磁盘；错误写的是 "disk full on" `what`。
struct RejectWrites {
    needle: String,
    what: &'static str,
}

impl RejectWrites {
    /// 拒绝一种条目类型的记录，错误中写明这个类型。
    fn entry(kind: &'static str) -> Box<Self> {
        Self::containing(&format!("\"type\":\"{kind}\""), kind)
    }

    /// 拒绝每条包含 `needle` 的记录。
    fn containing(needle: &str, what: &'static str) -> Box<Self> {
        Box::new(Self {
            needle: needle.into(),
            what,
        })
    }
}

impl std::io::Write for RejectWrites {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let needle = self.needle.as_bytes();
        if bytes.windows(needle.len()).any(|part| part == needle) {
            Err(std::io::Error::other(format!("disk full on {}", self.what)))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn compaction_write_failures_fail_the_run_before_any_further_model_request() {
    for rejected in [
        "compaction_started",
        "request_config",
        "request_started",
        "compaction",
        "compaction_failed",
    ] {
        let header = TranscriptHeader::new(Path::new("."));
        let mut transcript = Transcript::with_sink(header, RejectWrites::entry(rejected));
        let old = transcript
            .append_message(Message::user("x".repeat(4096)))
            .await
            .unwrap();
        transcript.append_message(Message::user("recent")).await.unwrap();
        let summary = if rejected == "compaction_failed" {
            "invalid JSON".into()
        } else {
            serde_json::json!({"facts":[{"text":"Old observation","sourceEntryIds":[old]}],"inferences":[],"plans":[]})
                .to_string()
        };
        let provider = Arc::new(FauxProvider::new([
            FauxStep::text(summary),
            FauxStep::text("must not execute"),
        ]));
        let mut runner = Runner::new(
            RunnerConfig {
                compaction: compaction::Config {
                    trigger_tokens: Some(256),
                    keep_recent_bytes: 1,
                    ..compaction::Config::default()
                },
                ..config(&provider, vec![])
            },
            transcript,
        );
        let report = run(&mut runner, "continue", &CancellationToken::new()).await;
        assert_eq!(report.outcome, RunOutcome::Failed, "{rejected}: {report:?}");
        assert!(report.error.unwrap().contains(&format!("disk full on {rejected}")));
        assert_eq!(
            provider.requests().len(),
            usize::from(matches!(rejected, "compaction" | "compaction_failed"))
        );
        assert!(runner.transcript().latest_compaction().is_none());
        assert_eq!(report.retries, 0);
    }
}

#[tokio::test]
async fn a_cancelled_summary_whose_failure_cannot_be_recorded_ends_the_run_as_an_error() {
    let header = TranscriptHeader::new(Path::new("."));
    let mut transcript = Transcript::with_sink(header, RejectWrites::entry("compaction_failed"));
    transcript
        .append_message(Message::user("x".repeat(4096)))
        .await
        .unwrap();
    transcript.append_message(Message::user("recent")).await.unwrap();
    let cancel = CancellationToken::new();
    // 运行在它的摘要请求等待时被取消；随后会话拒绝那次失败的记录。
    let cancel_on_request = cancel.clone();
    let provider = Arc::new(FauxProvider::new([FauxStep::compute(move |_| {
        cancel_on_request.cancel();
        FauxStep::Hang
    })]));
    let mut runner = Runner::new(
        RunnerConfig {
            compaction: compaction::Config {
                trigger_tokens: Some(256),
                keep_recent_bytes: 1,
                ..compaction::Config::default()
            },
            ..config(&provider, vec![])
        },
        transcript,
    );

    let report = run(&mut runner, "continue", &cancel).await;

    assert_eq!(report.outcome, RunOutcome::Failed, "{report:?}");
    assert!(report.error.unwrap().contains("disk full on compaction_failed"));
}

#[tokio::test]
async fn a_session_write_failure_fails_the_run() {
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never sent")]));
    let transcript = Transcript::with_sink(TranscriptHeader::new(Path::new(".")), Box::new(FailingSink));
    let mut runner = Runner::new(config(&provider, vec![]), transcript);

    let report = run(&mut runner, "go", &CancellationToken::new()).await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("cannot persist session entry"), "{error}");
    assert!(
        provider.requests().is_empty(),
        "no model request without an audit trail"
    );
}

#[tokio::test]
async fn a_request_checkpoint_write_failure_prevents_the_request() {
    for rejected in ["request_config", "request_started"] {
        let provider = Arc::new(FauxProvider::new([FauxStep::text("never sent")]));
        let transcript = Transcript::with_sink(TranscriptHeader::new(Path::new(".")), RejectWrites::entry(rejected));
        let mut runner = Runner::new(config(&provider, vec![]), transcript);

        let report = run(&mut runner, "go", &CancellationToken::new()).await;

        assert_eq!(report.outcome, RunOutcome::Failed, "{rejected}");
        let error = report.error.unwrap_or_default();
        assert!(
            error.contains(&format!("disk full on {rejected}")),
            "{rejected}: {error}"
        );
        assert!(
            provider.requests().is_empty(),
            "{rejected}: dispatched without a checkpoint"
        );
        assert_eq!(report.retries, 0);
    }
}

/// 统计它的执行次数，没有审计记录时绝不能执行。
struct Counted(std::sync::atomic::AtomicUsize);
#[async_trait]
impl Tool for Counted {
    fn name(&self) -> &str {
        "counted"
    }
    fn description(&self) -> String {
        "Counts calls".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _args: serde_json::Value,
        _ctx: &crate::tools::ToolContext,
    ) -> Result<crate::tools::ToolOutput, String> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(crate::tools::ToolOutput::ok("ran"))
    }
}

#[tokio::test]
async fn a_start_record_write_failure_prevents_the_call() {
    let tool = Arc::new(Counted(std::sync::atomic::AtomicUsize::new(0)));
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_call("c1", "counted", serde_json::json!({})),
        FauxStep::text("never sent"),
    ]));
    let transcript = Transcript::with_sink(
        TranscriptHeader::new(Path::new(".")),
        RejectWrites::entry("tool_call_started"),
    );
    let mut runner = Runner::new(config(&provider, vec![tool.clone()]), transcript);

    let report = run(&mut runner, "go", &CancellationToken::new()).await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.contains("disk full on tool_call_started"), "{error}");
    assert_eq!(tool.0.load(Ordering::SeqCst), 0, "ran without a start record");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_recovery_write_failure_fails_the_run_before_any_request() {
    // 恢复会写入工具结果；拒绝它们，且只拒绝它们。
    let mut transcript = Transcript::with_sink(
        TranscriptHeader::new(Path::new(".")),
        RejectWrites::containing("\"role\":\"toolResult\"", "a tool result"),
    );
    transcript.append_message(Message::user("go")).await.unwrap();
    let answer = crate::ai::AssistantMessage::new(
        "p",
        "m",
        crate::ai::StopReason::ToolUse,
        vec![crate::ai::ContentBlock::ToolCall(crate::ai::ToolCall {
            id: "c1".into(),
            name: "counted".into(),
            arguments: serde_json::json!({}),
            arguments_error: None,
        })],
    );
    transcript.append_message(Message::Assistant(answer)).await.unwrap();
    transcript.append_tool_call_started("c1", "counted").await.unwrap();
    let tool = Arc::new(Counted(std::sync::atomic::AtomicUsize::new(0)));
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never sent")]));
    let mut runner = Runner::new(config(&provider, vec![tool.clone()]), transcript);

    let report = run(&mut runner, "continue", &CancellationToken::new()).await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.contains("disk full on a tool result"), "{error}");
    assert!(provider.requests().is_empty(), "requested without a recorded result");
    assert_eq!(tool.0.load(Ordering::SeqCst), 0, "recovery must not run calls again");
}

#[tokio::test]
async fn a_context_edit_write_failure_prevents_the_request() {
    struct Rewrite;
    #[async_trait]
    impl Hook for Rewrite {
        async fn on_input(&self, _text: String, _ctx: &HookContext) -> HookResult<String> {
            Ok("rewritten".into())
        }
    }
    let provider = Arc::new(FauxProvider::new([FauxStep::text("never")]));
    let mut config = config(&provider, vec![]);
    config.hooks.push("rewrite", Arc::new(Rewrite));
    let transcript = Transcript::with_sink(
        TranscriptHeader::new(Path::new(".")),
        RejectWrites::containing("context_edit", "edit"),
    );
    let mut runner = Runner::new(config, transcript);
    let report = run(&mut runner, "original", &CancellationToken::new()).await;
    assert_eq!(report.outcome, RunOutcome::Failed);
    assert!(report.error.unwrap().contains("disk full on edit"));
    assert!(provider.requests().is_empty());
    assert_eq!(runner.transcript().messages().len(), 1);
    assert!(
        matches!(&runner.transcript().messages()[0], Message::User(UserMessage { content, .. }) if content == "original")
    );
}

/// 在一次尝试结束、它的最后一步记录了排队内容之后，排入扩展状态。
struct NoteAtTheEnd;

#[async_trait]
impl Hook for NoteAtTheEnd {
    async fn on_event(&self, event: &Event, ctx: &HookContext) -> HookResult<()> {
        if matches!(event.event, EventKind::AttemptEnd { .. }) {
            let note = CustomType::new("note").unwrap();
            ctx.queues.append_custom_entry(note, serde_json::json!({}));
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_run_whose_last_entry_cannot_be_recorded_reports_both_failures() {
    let provider = Arc::new(FauxProvider::new([FauxStep::fail(
        ProviderErrorKind::Other,
        "bad request",
    )]));
    let mut config = config(&provider, vec![]);
    config.hooks.push("note", Arc::new(NoteAtTheEnd));
    let transcript = Transcript::with_sink(TranscriptHeader::new(Path::new(".")), RejectWrites::entry("custom"));
    let mut runner = Runner::new(config, transcript);

    let report = run(&mut runner, "go", &CancellationToken::new()).await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.contains("bad request"), "{error}");
    assert!(error.contains("disk full on custom"), "{error}");
}

/// 一次尝试结束时取消运行，那时运行还没决定是否再试。
struct CancelAtTheEnd(CancellationToken);

#[async_trait]
impl Hook for CancelAtTheEnd {
    async fn on_event(&self, event: &Event, _ctx: &HookContext) -> HookResult<()> {
        if matches!(event.event, EventKind::AttemptEnd { .. }) {
            self.0.cancel();
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_cancel_before_a_retry_is_scheduled_ends_the_run_like_one_during_its_wait() {
    for (kind, outcome) in [
        (ProviderErrorKind::Unavailable, RunOutcome::Cancelled),
        // 这种失败本来就不会再试：停下运行的是它，不是取消。
        (ProviderErrorKind::Other, RunOutcome::Failed),
    ] {
        let provider = Arc::new(FauxProvider::new([FauxStep::fail(kind, "HTTP 503: overloaded")]));
        let cancel = CancellationToken::new();
        let mut config = config(&provider, vec![]);
        config.hooks.push("cancel", Arc::new(CancelAtTheEnd(cancel.clone())));
        let mut runner = Runner::new(config, Transcript::in_memory(TranscriptHeader::new(Path::new("."))));

        let report = run(&mut runner, "go", &cancel).await;

        assert_eq!(report.outcome, outcome, "{kind:?}: {report:?}");
    }
}
