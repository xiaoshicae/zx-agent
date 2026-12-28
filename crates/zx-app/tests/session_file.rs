//! 会话文件（JSONL）里的运行：写下了什么、何时写下，以及重新打开后接着什么。

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{AssistantMessage, Deltas, Message, PREAMBLE, Provider, ProviderErrorKind, Request, SystemPrompt, Usage};
use zx_core::AgentConfig;
use zx_core::agent::RunLimits;
use zx_core::events::RunOutcome;
use zx_core::hooks::{ContextEdit, Hook, HookContext, HookResult};
use zx_testing::{
    EchoTool, Seed, config, create_session_file, driven_in, fast_retry, header, open_session_file, read_lines,
    read_session_file, summarize,
};

fn provider(steps: impl IntoIterator<Item = FauxStep>) -> Arc<FauxProvider> {
    Arc::new(FauxProvider::new(steps))
}

struct RewriteInput;

#[async_trait]
impl Hook for RewriteInput {
    async fn on_input(&self, text: String, _ctx: &HookContext) -> HookResult<String> {
        Ok(text.to_uppercase())
    }
}

struct Project;

#[async_trait]
impl Hook for Project {
    async fn transform_context(&self, messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
        assert_eq!(summarize(messages), ["user:old", "user:GO"]);
        Ok(vec![
            ContextEdit::Omit { index: 0 },
            ContextEdit::ReplaceText {
                index: 0,
                text: "view:GO".into(),
            },
            ContextEdit::Append {
                message: Message::user("extension note"),
            },
        ])
    }
}

struct AuditProbe {
    provider: Arc<FauxProvider>,
    path: PathBuf,
}

#[async_trait]
impl Provider for AuditProbe {
    fn name(&self) -> &str {
        "audit-probe"
    }

    async fn answer(&self, request: Request, deltas: &mut Deltas, cancel: CancellationToken) -> AssistantMessage {
        let persisted = read_session_file(&self.path).unwrap();
        assert_eq!(
            request.messages,
            persisted.messages(),
            "projection must be committed before the provider is asked"
        );
        self.provider.answer(request, deltas, cancel).await
    }
}

#[tokio::test]
async fn input_and_context_changes_are_persisted_before_the_model_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut session = create_session_file(&path, header()).await.unwrap();
    session.append_message(Message::user("old")).await.unwrap();
    let provider = provider([FauxStep::text("done")]);
    let probe = Arc::new(AuditProbe {
        provider: provider.clone(),
        path: path.clone(),
    });
    let mut config = config(probe, vec![]);
    config.hooks.push("rewrite_input", Arc::new(RewriteInput));
    config.hooks.push("project", Arc::new(Project));
    let runner = driven_in(config, session).await;
    let report = runner.run("go").await;
    assert_eq!(report.outcome, RunOutcome::Completed);
    assert_eq!(report.final_text, "done");
    assert_eq!(
        summarize(&provider.requests()[0].messages),
        ["user:view:GO", "user:extension note"]
    );
    let lines = read_lines(&path);
    assert_eq!(lines[2]["message"]["content"], "go", "original input remains intact");
    assert_eq!(lines.iter().filter(|line| line["type"] == "context_edit").count(), 3);
    assert_eq!(
        read_session_file(&path).unwrap().messages(),
        runner.transcript().messages()
    );
}

#[tokio::test]
async fn tool_result_details_are_recorded_and_survive_reopening_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");
    let details = json!({"exitCode": 0});
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi", "details": details})),
        FauxStep::text("done"),
    ]);
    let runner = driven_in(
        config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))]),
        create_session_file(&path, header()).await.unwrap(),
    )
    .await;

    runner.run("go").await;
    drop(runner);

    let recorded: Vec<Value> = read_lines(&path)
        .into_iter()
        .filter(|line| line["message"]["role"] == "toolResult")
        .map(|line| line["message"]["details"].clone())
        .collect();
    assert_eq!(recorded, std::slice::from_ref(&details));
    let reopened = open_session_file(&path).await.unwrap();
    let kept = reopened.messages().into_iter().find_map(|message| match message {
        Message::ToolResult(result) => result.details,
        _ => None,
    });
    assert_eq!(kept, Some(details));
}

#[tokio::test]
async fn tool_usage_is_reported_by_tool_recorded_in_the_file_and_left_out_of_the_token_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");
    let usage = json!({"input": 100, "output": 50, "cacheRead": 0, "totalTokens": 150});
    let provider = provider([
        FauxStep::tool_call("c1", "echo", json!({"text": "hi", "usage": usage})),
        FauxStep::text("done"),
    ]);
    let runner = driven_in(
        AgentConfig {
            // 两个 15 token 的假回答放得下；工具的 150 如果计入就放不下了。
            limits: RunLimits {
                token_budget: Some(16),
                ..RunLimits::default()
            },
            ..config(provider.clone(), vec![Arc::new(EchoTool::new("echo"))])
        },
        create_session_file(&path, header()).await.unwrap(),
    )
    .await;

    let report = runner.run("go").await;
    drop(runner);

    assert_eq!(
        (report.outcome, report.usage.input_and_output()),
        (RunOutcome::Completed, 30)
    );
    let reported: Usage = serde_json::from_value(usage.clone()).unwrap();
    assert_eq!(
        report.tool_usage,
        BTreeMap::from([("echo".to_string(), reported.clone())])
    );
    let recorded: Vec<Value> = read_lines(&path)
        .into_iter()
        .filter(|line| line["message"]["role"] == "toolResult")
        .map(|line| line["message"]["usage"].clone())
        .collect();
    assert_eq!(recorded, [usage]);
    let reopened = open_session_file(&path).await.unwrap();
    let kept = reopened.messages().into_iter().find_map(|message| match message {
        Message::ToolResult(result) => result.usage,
        _ => None,
    });
    assert_eq!(kept, Some(reported));
}

#[tokio::test]
async fn a_retried_failure_stays_in_the_file_but_leaves_the_context() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run.jsonl");
    let provider = provider([
        FauxStep::fail(ProviderErrorKind::Unavailable, "HTTP 503: service unavailable"),
        FauxStep::text("ok"),
    ]);
    let runner = driven_in(
        AgentConfig {
            retry: fast_retry(3),
            ..config(provider.clone(), vec![])
        },
        create_session_file(&path, header()).await.unwrap(),
    )
    .await;

    runner.run("diagnose").await;

    let lines = read_lines(&path);
    let types: Vec<&str> = lines.iter().map(|line| line["type"].as_str().unwrap()).collect();
    // 每次发出请求之前先写检查点；没有变化的配置只记录一次。
    assert_eq!(
        types,
        [
            "session",
            "message",
            "request_config",
            "request_started",
            "message",
            "context_edit",
            "request_started",
            "message"
        ]
    );
    assert_eq!(lines[4]["message"]["stopReason"], "error");
    assert_eq!(lines[5]["targetId"], lines[4]["id"]);
    assert_eq!(lines[5]["replacement"], Value::Null);
    assert_eq!(
        summarize(&runner.transcript().messages()),
        ["user:diagnose", "assistant:ok"]
    );
}

#[tokio::test]
async fn resumed_sessions_continue_the_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.jsonl");
    let first = provider([FauxStep::text("nginx is down")]);
    let runner = driven_in(
        config(first, vec![]),
        create_session_file(&path, header()).await.unwrap(),
    )
    .await;
    runner.run("check nginx").await;
    drop(runner);

    let second = provider([FauxStep::text("restart it")]);
    let runner = driven_in(config(second.clone(), vec![]), open_session_file(&path).await.unwrap()).await;
    let report = runner.run("what now?").await;

    assert_eq!(report.final_text, "restart it");
    assert_eq!(
        summarize(&second.requests()[0].messages),
        ["user:check nginx", "assistant:nginx is down", "user:what now?"]
    );
}

/// 在 `session` 上的一次运行，其环境段落写的是 `started`。
async fn run_with_environment(session: Seed, started: &str) {
    let mut config = config(provider([FauxStep::text("ok")]), vec![]);
    config.system_prompt = SystemPrompt::default()
        .with_section(PREAMBLE, "Do it.")
        .with_section("environment", started);
    let runner = driven_in(config, session).await;
    runner.run("go").await;
}

#[tokio::test]
async fn resumed_sessions_record_prompt_changes_in_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.jsonl");
    run_with_environment(create_session_file(&path, header()).await.unwrap(), "t1").await;
    run_with_environment(open_session_file(&path).await.unwrap(), "t2").await;

    // 请求检查点位于消息之间；只有消息行带有角色。
    let messages: Vec<Value> = read_lines(&path)
        .into_iter()
        .filter(|line| line["type"] == "message")
        .collect();
    let roles: Vec<&str> = messages
        .iter()
        .map(|line| line["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "system", "user", "assistant"]);
    assert_eq!(
        messages[3]["message"]["sections"],
        json!([{"name": "environment", "content": "t2"}])
    );
}
