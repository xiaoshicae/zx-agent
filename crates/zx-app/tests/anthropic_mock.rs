//! Anthropic Messages API provider 经真实 HTTP 对接本地假服务器：请求头与认证、带签名回传的思考、
//! 工具结果、含缓存的用量，以及失败如何归类。不需要网络或 API key。

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use zx_ai::anthropic::{AnthropicConfig, AnthropicMessages, ApiKeyHeader, DEFAULT_API_VERSION};
use zx_ai::{PREAMBLE, ProviderError, ProviderErrorKind, Proxy, SystemPrompt};
use zx_app::builtin::tools::BashTool;
use zx_core::AgentConfig;
use zx_core::events::RunOutcome;
use zx_testing::http::kept_alive;
use zx_testing::mock_server::{MockServer, Reply, sse_events};
use zx_testing::{WAIT, config, driven, fast_retry};

/// 用 key `test-key` 与 `server` 通信的 provider 的设置。
fn settings(server: &MockServer) -> AnthropicConfig {
    let mut settings = AnthropicConfig::default();
    // 假服务器响应任何路径；provider 会在地址后加上 `/v1/messages`。
    settings.http.base_url = server.base_url.trim_end_matches("/v1").to_string();
    settings.http.api_key = "test-key".into();
    settings.http.proxy = Proxy::Direct;
    settings.http.idle_timeout = WAIT;
    settings
}

/// 一个 runner，其 Anthropic provider 与 `server` 通信，带一个 bash 工具和一行系统提示词。
fn setup(server: &MockServer) -> AgentConfig {
    setup_with(settings(server))
}

/// 使用 provider 设置 `settings` 的 [`setup`]。
fn setup_with(settings: AnthropicConfig) -> AgentConfig {
    let provider = AnthropicMessages::new(settings).unwrap();
    let mut config = config(Arc::new(provider), vec![Arc::new(BashTool::default())]);
    config.model = "claude-test".into();
    config.system_prompt = SystemPrompt::default().with_section(PREAMBLE, "You are a test.");
    config.max_tokens = Some(256);
    config
}

fn started() -> Vec<Value> {
    vec![
        json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-test",
        "usage": {"input_tokens": 20, "cache_read_input_tokens": 300, "cache_creation_input_tokens": 10, "output_tokens": 1}}}),
    ]
}

fn text(index: u64, text: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn thinking(index: u64, thinking: &str, signature: &str) -> Vec<Value> {
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "thinking_delta", "thinking": thinking}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "signature_delta", "signature": signature}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn bash(index: u64, id: &str, command: &str) -> Vec<Value> {
    let input = json!({ "command": command }).to_string();
    vec![
        json!({"type": "content_block_start", "index": index, "content_block": {"type": "tool_use", "id": id, "name": "bash", "input": {}}}),
        json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": input}}),
        json!({"type": "content_block_stop", "index": index}),
    ]
}

fn ended(reason: &str) -> Vec<Value> {
    vec![
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ]
}

/// 由 `parts` 依次组成的流式回答。
fn answer(parts: Vec<Vec<Value>>) -> Reply {
    Reply::Sse(parts.into_iter().flatten().collect())
}

fn error_reply(status: u16, headers: &[(&str, &str)], kind: &str, message: &str) -> Reply {
    let body = json!({"type": "error", "error": {"type": kind, "message": message}}).to_string();
    Reply::error(status, headers, &body)
}

#[tokio::test]
async fn the_next_request_goes_over_the_same_connection() {
    let events = [started(), text(0, "ok"), ended("end_turn")].concat();
    let (address, connections) = kept_alive(sse_events(&events)).await;
    let mut settings = AnthropicConfig::default();
    settings.http.base_url = format!("http://{address}");
    settings.http.api_key = "test-key".into();
    settings.http.proxy = Proxy::Direct;
    let runner = driven(setup_with(settings)).await;

    for _ in 0..3 {
        assert_eq!(runner.run("check").await.final_text, "ok");
    }

    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_key_goes_as_a_bearer_token_when_the_settings_say_so() {
    let server = MockServer::start(vec![answer(vec![started(), text(0, "ok"), ended("end_turn")])]).await;
    let runner = driven(setup_with(AnthropicConfig {
        api_key_header: ApiKeyHeader::Authorization,
        ..settings(&server)
    }))
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    // 假服务器以小写记录请求头。
    let headers = &server.requests()[0].head;
    assert!(headers.contains("authorization: bearer test-key"), "{headers}");
    assert!(!headers.contains("x-api-key"), "{headers}");
}

#[tokio::test]
async fn a_configured_header_names_the_api_version_instead_of_the_default() {
    let server = MockServer::start(vec![answer(vec![started(), text(0, "ok"), ended("end_turn")])]).await;
    let mut settings = settings(&server);
    settings.http.headers = vec![("Anthropic-Version".into(), "2023-06-01".into())];
    let runner = driven(setup_with(settings)).await;

    runner.run("check").await;

    let requests = server.requests();
    let versions = requests[0]
        .head
        .lines()
        .filter(|line| line.starts_with("anthropic-version"));
    assert_eq!(versions.collect::<Vec<_>>(), ["anthropic-version: 2023-06-01"]);
}

#[tokio::test]
async fn a_tool_round_trip_sends_thinking_back_with_its_signature() {
    let server = MockServer::start(vec![
        answer(vec![
            started(),
            thinking(0, "I should look.", "sig-1"),
            bash(1, "toolu_1", "echo hi"),
            ended("tool_use"),
        ]),
        answer(vec![started(), text(0, "done"), ended("end_turn")]),
    ])
    .await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let headers = &requests[0].head;
    assert_eq!(headers.lines().next(), Some("post /v1/messages"), "{headers}");
    assert!(headers.contains("x-api-key: test-key"), "{headers}");
    assert!(
        headers.contains(&format!("anthropic-version: {DEFAULT_API_VERSION}")),
        "{headers}"
    );
    let first = &requests[0].body;
    assert_eq!(first["model"], json!("claude-test"));
    assert_eq!(first["max_tokens"], json!(256));
    assert_eq!(first["system"][0]["text"], json!("You are a test."));
    assert_eq!(first["tools"][0]["name"], json!("bash"));
    assert_eq!(first["messages"][0]["content"][0]["text"], json!("check"));

    let second = &requests[1].body;
    assert_eq!(
        second["messages"][1]["content"][0],
        json!({"type": "thinking", "thinking": "I should look.", "signature": "sig-1"})
    );
    assert_eq!(second["messages"][1]["content"][1]["id"], json!("toolu_1"));
    let result = &second["messages"][2]["content"][0];
    assert_eq!(
        (&result["type"], &result["tool_use_id"]),
        (&json!("tool_result"), &json!("toolu_1"))
    );
    assert!(result["content"].as_str().unwrap().contains("hi"), "{result}");

    // 缓存的提示词 token 计入输入，与每个 provider 的报告方式一致。
    let usage = &report.usage;
    assert_eq!((usage.input, usage.cache_read, usage.cache_write), (660, 600, 20));
}

#[tokio::test]
async fn thinking_bound_to_another_conversation_fails_the_request_as_the_api_answered() {
    let refused = error_reply(
        400,
        &[],
        "invalid_request_error",
        "messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation.",
    );
    let server = MockServer::start(vec![
        answer(vec![
            started(),
            thinking(0, "pondering", "sig-1"),
            text(1, "first"),
            ended("end_turn"),
        ]),
        refused,
    ])
    .await;
    let runner = driven(setup(&server)).await;
    runner.run("one").await;

    let report = runner.run("two").await;

    // 没有什么会在不记录的情况下去掉 thinking：只有请求的 `thinking.block_binding` 要求时，API
    // 才丢弃它。
    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    let error = report.error.unwrap_or_default();
    assert!(error.contains("bound to a different conversation"), "{error}");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].body["messages"][1]["content"][0]["type"], json!("thinking"));
}

#[tokio::test]
async fn a_spend_cap_denies_access_and_is_not_retried() {
    let body = json!({"type": "error", "error": {
        "type": "rate_limit_error",
        "message": "You have reached your monthly spend limit.",
        "details": {"error_code": "enforced_spend_limit_reached"},
    }});
    let server = MockServer::start(vec![Reply::error(429, &[], &body.to_string())]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(2),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(runner.provider_error().kind, ProviderErrorKind::AccessDenied);
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_overloaded_api_is_unavailable_with_its_wait() {
    let server = MockServer::start(vec![error_reply(
        529,
        &[("retry-after", "2")],
        "overloaded_error",
        "Overloaded",
    )])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(0),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            kind: ProviderErrorKind::Unavailable,
            status: Some(529),
            code: Some("overloaded_error".into()),
            retry_after_ms: Some(2000),
        }
    );
    assert!(report.error.unwrap().contains("HTTP 529: Overloaded"));
}

#[tokio::test]
async fn a_stream_that_ends_without_a_stop_reason_broke_off_and_is_tried_again() {
    let server = MockServer::start(vec![
        answer(vec![started(), text(0, "partial")]),
        answer(vec![started(), text(0, "whole"), ended("end_turn")]),
    ])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(
        (report.outcome, report.retries),
        (RunOutcome::Completed, 1),
        "{report:?}"
    );
    assert_eq!(report.final_text, "whole");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn an_error_event_fails_the_request_as_its_type() {
    let error = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}});
    let server = MockServer::start(vec![answer(vec![started(), text(0, "partial"), vec![error]])]).await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(report.final_text, "partial");
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            code: Some("overloaded_error".into()),
            ..ProviderError::from(ProviderErrorKind::Unavailable)
        }
    );
}

#[tokio::test]
async fn a_refusal_fails_the_run_as_refused() {
    let server = MockServer::start(vec![Reply::Sse(vec![
        started()[0].clone(),
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal", "stop_details": {"type": "refusal", "category": "cyber"}}}),
        json!({"type": "message_stop"}),
    ])])
    .await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(runner.provider_error().kind, ProviderErrorKind::Refused);
    assert!(report.error.unwrap().contains("the model refused the request (cyber)"));
}
