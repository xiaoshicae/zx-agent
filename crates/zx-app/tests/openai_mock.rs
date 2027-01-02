//! OpenAI 兼容 provider 经真实 HTTP 对接本地假服务器：SSE 解析、回传工具结果、失败的归类与重试、
//! 上限与超时、取消、请求头、API key 的来源与缓存键。不需要网络或 API key。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::json;
use zx_ai::openai::{BodyOptions, OpenAiCompatible, OpenAiConfig};
use zx_ai::retry::RetryPolicy;
use zx_ai::{
    ApiKey, ApiKeySource, HttpSettings, Message, PREAMBLE, ProviderError, ProviderErrorKind, Proxy, StopReason,
    SystemPrompt,
};
use zx_app::builtin::tools::BashTool;
use zx_core::AgentConfig;
use zx_core::compaction::Config;
use zx_core::events::{EventKind, RunOutcome};
use zx_core::transcript::TranscriptHeader;
use zx_testing::http::{kept_alive, response};
use zx_testing::mock_server::{MockServer, Reply, sse_events, text_chunk};
use zx_testing::{Seed, Start, WAIT, config, driven, driven_in, fast_retry, request_ids};

/// 一个 runner，其 provider 与 `server` 通信，带一个 bash 工具和一行系统提示词。
fn setup(server: &MockServer) -> AgentConfig {
    setup_with_http(server, |http| http.idle_timeout = WAIT)
}

/// 连接设置经 `change` 改过的 [`setup_with_provider`]。
fn setup_with_http(server: &MockServer, change: impl FnOnce(&mut HttpSettings)) -> AgentConfig {
    let mut settings = OpenAiConfig::default();
    change(&mut settings.http);
    setup_with_provider(server, settings)
}

fn setup_with_provider(server: &MockServer, settings: OpenAiConfig) -> AgentConfig {
    setup_at(server.base_url.clone(), settings)
}

/// 一个 runner，其 provider 按 `settings` 与 `base_url` 上的服务通信。
fn setup_at(base_url: String, mut settings: OpenAiConfig) -> AgentConfig {
    settings.http.base_url = base_url;
    if matches!(settings.http.api_key, ApiKey::None) {
        settings.http.api_key = "test-key".into();
    }
    settings.http.proxy = Proxy::Direct;
    let provider = OpenAiCompatible::new(settings).unwrap();
    let mut config = config(Arc::new(provider), vec![Arc::new(BashTool::default())]);
    config.model = "mock-model".into();
    config.system_prompt = SystemPrompt::default().with_section(PREAMBLE, "You are a test.");
    config.max_tokens = Some(256);
    config
}

#[tokio::test]
async fn response_budget_failure_is_not_retried() {
    let server = MockServer::start(vec![Reply::text(&"x".repeat(256))]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup_with_http(&server, |http| http.max_response_bytes = 64)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(
        runner.provider_error(),
        ProviderError::from(ProviderErrorKind::ResponseTooLarge)
    );
    assert!(report.error.unwrap().contains("response exceeds the 64 byte limit"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn the_next_request_goes_over_the_same_connection() {
    let stop = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
    let events = format!("{}data: [DONE]\n\n", sse_events(&[text_chunk("ok"), stop]));
    let (address, connections) = kept_alive(events).await;
    let runner = driven(setup_at(format!("http://{address}/v1"), OpenAiConfig::default())).await;

    for _ in 0..3 {
        assert_eq!(runner.run("check").await.final_text, "ok");
    }

    assert_eq!(connections.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sse_event_budget_is_enforced() {
    let server = MockServer::start(vec![Reply::text("small text in an oversized event")]).await;
    let runner = driven(setup_with_http(&server, |http| http.max_sse_event_bytes = 32)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(
        runner.provider_error(),
        ProviderError::from(ProviderErrorKind::ResponseTooLarge)
    );
    assert!(report.error.unwrap().contains("SSE event exceeds the 32 byte limit"));
}

#[tokio::test]
async fn a_redirect_to_another_origin_is_not_followed() {
    let elsewhere = MockServer::start(vec![Reply::text("followed")]).await;
    let location = format!("{}/chat/completions", elsewhere.base_url);
    let server = MockServer::start(vec![Reply::error(307, &[("location", &location)], "")]).await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(runner.provider_error().status, Some(307));
    assert!(
        elsewhere.requests().is_empty(),
        "the key and the conversation stay home"
    );
}

#[tokio::test]
async fn http_status_prevents_retries_from_diagnostic_words() {
    let server = MockServer::start(vec![Reply::error(
        400,
        &[],
        r#"{"error":{"message":"connection id 503"}}"#,
    )])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            kind: ProviderErrorKind::Other,
            status: Some(400),
            code: None,
            retry_after_ms: None
        }
    );
}

#[tokio::test]
async fn quota_errors_are_not_retried() {
    let server = MockServer::start(vec![Reply::error(
        429,
        &[],
        r#"{"error":{"message":"rate limit","code":"insufficient_quota"}}"#,
    )])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            kind: ProviderErrorKind::AccessDenied,
            status: Some(429),
            code: Some("insufficient_quota".into()),
            retry_after_ms: None,
        }
    );
}

#[tokio::test]
async fn numeric_retry_after_is_used_by_the_runner() {
    let server = MockServer::start(vec![Reply::error(
        429,
        &[("retry-after", "7")],
        r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
    )])
    .await;
    let agent = AgentConfig {
        retry: RetryPolicy::default(),
        ..setup(&server)
    };
    let runner = driven(agent).await;
    let runner = runner.cancelling_at(|event| matches!(event, EventKind::RetryScheduled { .. }));

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert!(
        runner
            .events()
            .iter()
            .any(|event| matches!(event, EventKind::RetryScheduled { delay_ms: 7000, .. }))
    );
    assert!(runner.events().iter().any(|event| matches!(
        event, EventKind::MessageEnd { message: Message::Assistant(message), .. }
            if message.provider_error == Some(ProviderError {
                kind: ProviderErrorKind::RateLimited, status: Some(429),
                code: Some("rate_limit_exceeded".into()), retry_after_ms: Some(7000),
            })
    )));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_retry_after_longer_than_a_retry_waits_ends_the_run_without_retrying() {
    let server = MockServer::start(vec![Reply::error(
        429,
        &[("retry-after", "120")],
        r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
    )])
    .await;
    let runner = driven(AgentConfig {
        retry: RetryPolicy::default(),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap();
    assert!(
        error.ends_with("the service asks to wait 120s before it is asked again, longer than a retry waits (60s)"),
        "{error}"
    );
    assert!(
        !runner
            .events()
            .iter()
            .any(|event| matches!(event, EventKind::RetryScheduled { .. }))
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_http_error_shows_the_servers_message() {
    let body = json!({"error": {"message": "Rate limit reached, slow down", "type": "requests"}});
    let server = MockServer::start(vec![Reply::error(429, &[], &body.to_string())]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(0),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    let error = report.error.unwrap();
    assert!(error.contains("HTTP 429: Rate limit reached, slow down"), "{error}");
    assert!(!error.contains('{'), "{error}");
}

#[tokio::test]
async fn large_http_errors_keep_bounded_diagnostics() {
    let server = MockServer::start(vec![Reply::error(400, &[], &"x".repeat(128 * 1024))]).await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    let error = report.error.unwrap();
    assert!(error.starts_with("HTTP 400: "));
    assert!(error.len() <= 2013, "unbounded diagnostic length: {}", error.len());
}

#[tokio::test]
async fn invalid_stream_json_is_a_non_retryable_protocol_error() {
    let response = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
        data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\ndata: {broken}\n\n";
    let server = MockServer::start(vec![Reply::Raw(response.into())]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(report.final_text, "partial");
    assert_eq!(
        runner.provider_error(),
        ProviderError::from(ProviderErrorKind::Protocol)
    );
}

#[tokio::test]
async fn a_stream_that_ends_without_a_finish_reason_broke_off_and_is_tried_again() {
    let cut_off = Reply::Sse(vec![
        json!({"choices": [{"index": 0, "delta": {"content": "partial"}}]}),
    ]);
    let server = MockServer::start(vec![cut_off, Reply::text("whole")]).await;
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
async fn a_stream_cut_off_inside_a_line_broke_off_and_is_tried_again() {
    // 像网关切断流那样：切在某个事件的行中间，而不是行与行之间。
    let cut_off = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
        data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"part\"}}]}\n\n\
        data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ial";
    let server = MockServer::start(vec![Reply::Raw(cut_off.into()), Reply::text("whole")]).await;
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
}

#[tokio::test]
async fn a_stream_that_the_service_ends_as_an_error_is_tried_again() {
    let failed = Reply::Sse(vec![json!({"choices":[{
        "index": 0, "delta": {"content": "partial"}, "finish_reason": "error"
    }]})]);
    let server = MockServer::start(vec![failed, Reply::text("whole")]).await;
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
}

#[tokio::test]
async fn an_unknown_finish_reason_is_a_provider_error_not_a_completed_answer() {
    let server = MockServer::start(vec![Reply::Sse(vec![json!({"choices":[{
        "index": 0, "delta": {"content": "partial"}, "finish_reason": "server_interrupted"
    }]})])])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0), "{report:?}");
    let error = report.error.unwrap_or_default();
    assert!(error.contains("server_interrupted"), "{error}");
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            code: Some("server_interrupted".into()),
            ..ProviderError::from(ProviderErrorKind::Refused)
        }
    );
}

#[tokio::test]
async fn an_error_inside_the_stream_fails_the_request_and_keeps_the_text_received_so_far() {
    let server = MockServer::start(vec![Reply::Sse(vec![
        json!({"choices": [{"index": 0, "delta": {"content": "partial"}}]}),
        json!({"error": {"message": "overloaded", "code": "server_overloaded"}}),
    ])])
    .await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    assert_eq!(report.final_text, "partial");
    assert_eq!(report.error.as_deref(), Some("provider error: overloaded"));
    // 错误码未知，所以由措辞说明是哪一种失败。
    assert_eq!(
        runner.provider_error(),
        ProviderError {
            code: Some("server_overloaded".into()),
            ..ProviderError::from(ProviderErrorKind::Unavailable)
        }
    );
}

/// 带 JSON 正文的完整 `200 OK` 响应，像网关或不支持流式的服务器发送的那样。
fn json_ok(body: &serde_json::Value) -> Reply {
    Reply::Raw(response("200 OK", &[], body.to_string()))
}

#[tokio::test]
async fn an_error_object_under_a_success_status_is_reported() {
    let server = MockServer::start(vec![json_ok(&json!({
        "error": {"message": "The model `m` does not exist", "code": "model_not_found"}
    }))])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0), "{report:?}");
    let error = report.error.unwrap_or_default();
    assert!(error.contains("The model `m` does not exist"), "{error}");
}

#[tokio::test]
async fn a_status_relayed_as_the_error_code_is_retried_like_the_status_itself() {
    // 网关在成功状态下转述它背后服务的 502。
    let relayed = json!({"error": {"code": 502, "message": "Provider returned error"}});
    for reply in [json_ok(&relayed), Reply::Sse(vec![relayed.clone()])] {
        let server = MockServer::start(vec![reply, Reply::text("whole")]).await;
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
    }
}

#[tokio::test]
async fn a_whole_answer_instead_of_a_stream_is_named_in_the_error() {
    // 忽略 `stream: true` 的服务器。
    let server = MockServer::start(vec![json_ok(&json!({
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}]
    }))])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0), "{report:?}");
    let error = report.error.unwrap_or_default();
    assert!(error.contains("instead of an event stream"), "{error}");
    assert!(error.contains("chat.completion"), "{error}");
}

#[tokio::test]
async fn tool_call_round_trip_over_http() {
    // 参数分两段到达，与真实服务器发送的方式一样。
    let server = MockServer::start(vec![
        Reply::Sse(vec![
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Checking."}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"bash","arguments":""}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"command\":\"echo zx-mock\"}"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":20,"completion_tokens":7,"total_tokens":27}}),
        ]),
        Reply::Sse(vec![
            json!({"choices":[{"index":0,"delta":{"content":"All good."},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":40,"completion_tokens":3,"total_tokens":43}}),
        ]),
    ])
    .await;
    let runner = driven(setup(&server)).await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{:?}", report.error);
    assert_eq!(report.final_text, "All good.");
    assert_eq!(report.usage.total_tokens, 70);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].head.contains("authorization: bearer test-key"));
    let first = &requests[0].body;
    assert_eq!(first["model"], "mock-model");
    assert_eq!(first["stream"], true);
    assert_eq!(first["max_tokens"], 256);
    assert_eq!(
        first["messages"][0],
        json!({"role":"system","content":"You are a test."})
    );
    assert_eq!(first["tools"][0]["function"]["name"], "bash");

    let messages = requests[1].body["messages"].as_array().unwrap();
    let assistant = &messages[2];
    assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["arguments"],
        "{\"command\":\"echo zx-mock\"}"
    );
    assert_eq!(
        messages[3],
        json!({"role":"tool","tool_call_id":"call_1","content":"zx-mock\n[exit code: 0]"})
    );
}

#[tokio::test]
async fn http_errors_are_retried_then_reported() {
    let server = MockServer::start(vec![
        Reply::error(503, &[], "{\"error\":{\"message\":\"overloaded\"}}"),
        Reply::error(500, &[], "{\"error\":{\"message\":\"internal\"}}"),
    ])
    .await;
    let runner = driven(AgentConfig {
        retry: fast_retry(1),
        ..setup(&server)
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 1));
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("HTTP 500:"), "{error}");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_stalled_stream_fails_after_the_idle_timeout() {
    let first_chunk = json!({"choices":[{"index":0,"delta":{"content":"Start"}}]});
    let server = MockServer::start(vec![Reply::Stall(vec![first_chunk])]).await;
    let runner = driven(setup_with_http(&server, |http| {
        http.idle_timeout = Duration::from_secs(1);
    }))
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("stream stalled"), "{error}");
}

#[tokio::test]
async fn a_finished_answer_is_kept_when_the_stream_is_never_closed() {
    let whole = json!({"choices":[{"index":0,"delta":{"content":"whole"},"finish_reason":"stop"}]});
    let server = MockServer::start(vec![Reply::Stall(vec![whole])]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup_with_http(&server, |http| http.idle_timeout = Duration::from_millis(200))
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "whole");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn cancelling_mid_stream_keeps_the_text_received_so_far() {
    let server = MockServer::start(vec![Reply::Stall(vec![text_chunk("partial")])]).await;
    // 在第一个流式增量时取消，这样不依赖时序就能在流中途取消响应。
    let runner = driven(setup(&server)).await;
    let runner = runner.cancelling_at(|event| matches!(event, EventKind::MessageUpdate { .. }));

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    let messages = runner.transcript().messages();
    let Some(Message::Assistant(answer)) = messages.last() else {
        panic!("the aborted answer is kept: {messages:?}");
    };
    assert_eq!(
        (answer.stop_reason, answer.text().as_str()),
        (StopReason::Aborted, "partial")
    );
}

/// 引用摘要请求读到的第一条记录的摘要。
fn summary_of_the_first_record(body: &serde_json::Value) -> Reply {
    let source = body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    let records: Vec<serde_json::Value> = serde_json::from_str(source).unwrap();
    let summary = json!({
        "facts": [{"text": "Old observation", "sourceEntryIds": [records[0]["entryId"]]}],
        "inferences": [],
        "plans": ["Continue"]
    });
    Reply::text(&summary.to_string())
}

#[tokio::test]
async fn an_overflow_error_code_makes_the_runner_compact_and_continue() {
    // 经由真实 provider 的带错误码的 HTTP 400。provider 归类的每种状态、错误码与措辞由 zx-ai 的
    // `openai/failure.rs` 中的单元测试覆盖。
    let server = MockServer::start(vec![
        Reply::error(
            400,
            &[],
            r#"{"error":{"message":"Request too large for this model","code":"context_length_exceeded"}}"#,
        ),
        Reply::Dynamic(summary_of_the_first_record),
        Reply::text("answer"),
    ])
    .await;
    let (session, _) = zx_testing::seeded_session().await;
    let compaction = Config {
        trigger_tokens: Some(100_000),
        keep_recent_bytes: 1,
        ..Config::default()
    };
    let runner = driven_in(
        AgentConfig {
            compaction,
            ..setup(&server)
        },
        session,
    )
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
    assert_eq!(server.requests().len(), 3);
}

/// 依次给出 `key-1`、`key-2`、……，或在给出 `until` 个 key 之后失败。
struct RotatingKeys {
    issued: std::sync::atomic::AtomicUsize,
    until: usize,
}

#[async_trait::async_trait]
impl ApiKeySource for RotatingKeys {
    async fn api_key(&self) -> Result<String, String> {
        let n = self.issued.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if n > self.until {
            return Err("the token service is down".to_string());
        }
        Ok(format!("key-{n}"))
    }
}

#[tokio::test]
async fn custom_headers_and_a_dynamic_api_key_reach_every_request() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("two")]).await;
    let runner = driven(setup_with_http(&server, |http| {
        http.headers = vec![("X-Route".into(), "blue".into())];
        http.api_key = ApiKey::Dynamic(Arc::new(RotatingKeys {
            issued: Default::default(),
            until: 9,
        }));
    }))
    .await;

    runner.run("first").await;
    runner.run("second").await;

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for (request, key) in requests.iter().zip(["key-1", "key-2"]) {
        assert!(request.head.contains("x-route: blue"), "{}", request.head);
        assert!(
            request.head.contains(&format!("authorization: bearer {key}")),
            "{}",
            request.head
        );
    }
}

/// 从不应答的 key 来源，例如停止响应的 token 服务。
struct SilentKeys;

#[async_trait::async_trait]
impl ApiKeySource for SilentKeys {
    async fn api_key(&self) -> Result<String, String> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_key_source_that_does_not_answer_fails_the_request_within_the_idle_timeout() {
    let server = MockServer::start(vec![Reply::text("never")]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup_with_http(&server, |http| {
            http.api_key = ApiKey::Dynamic(Arc::new(SilentKeys));
            http.idle_timeout = Duration::from_millis(50);
        })
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(
        runner.provider_error(),
        ProviderError::from(ProviderErrorKind::ApiKeyUnusable)
    );
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("did not answer")),
        "{report:?}"
    );
    assert!(server.requests().is_empty(), "nothing is sent without a key");
}

#[tokio::test]
async fn a_failing_api_key_source_fails_the_request_without_sending_or_retrying() {
    let server = MockServer::start(vec![Reply::text("never")]).await;
    let runner = driven(AgentConfig {
        retry: fast_retry(3),
        ..setup_with_http(&server, |http| {
            http.api_key = ApiKey::Dynamic(Arc::new(RotatingKeys {
                issued: Default::default(),
                until: 0,
            }));
        })
    })
    .await;

    let report = runner.run("go").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0));
    assert_eq!(
        runner.provider_error(),
        ProviderError::from(ProviderErrorKind::ApiKeyUnusable)
    );
    assert!(
        report
            .error
            .as_deref()
            .unwrap()
            .contains("cannot get an API key: the token service is down"),
        "{:?}",
        report.error
    );
    assert!(server.requests().is_empty(), "nothing is sent without a key");
}

#[tokio::test]
async fn the_cache_key_is_sent_as_prompt_cache_key_only_when_the_provider_is_told_to() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("two")]).await;
    let keyed = setup_with_provider(
        &server,
        OpenAiConfig {
            body: BodyOptions {
                prompt_cache_key: true,
                ..BodyOptions::default()
            },
            ..OpenAiConfig::default()
        },
    );
    let runner = driven_in(keyed, session_42().await).await;
    runner.run("go").await;
    assert_eq!(server.requests()[0].body["prompt_cache_key"], "session-42");
    // 审计重放出的请求带着它的缓存键。
    let transcript = runner.transcript();
    let replayed = transcript.replay_request(&request_ids(&transcript)[0]).unwrap();
    assert_eq!(replayed.0.cache_key.as_deref(), Some("session-42"));
    assert_eq!(replayed.1.cache_key.as_deref(), Some("session-42"));

    let plain = setup_with_provider(&server, OpenAiConfig::default());
    let runner = driven_in(plain, session_42().await).await;
    runner.run("go").await;
    assert!(server.requests()[1].body.get("prompt_cache_key").is_none());
}

/// 内存中一个 ID 为 `session-42` 的新会话。
async fn session_42() -> Start {
    let seed = Seed::in_memory(TranscriptHeader {
        id: "session-42".into(),
        ..zx_testing::header()
    })
    .await;
    seed.into()
}
