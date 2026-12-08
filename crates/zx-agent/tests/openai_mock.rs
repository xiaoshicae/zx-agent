//! The OpenAI-compatible provider over real HTTP against a local fake server: SSE parsing,
//! tool results sent back, retries, timeouts, and cancellation. No network or API key needed.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use zx_agent::Session;
use zx_agent::ai::openai::{BodyOptions, MaxTokensField, OpenAiCompatible, OpenAiConfig};
use zx_agent::ai::retry::RetryPolicy;
use zx_agent::ai::{
    ApiKey, ApiKeySource, Message, PREAMBLE, ProviderError, ProviderErrorKind, Proxy, StopReason, SystemPrompt,
};
use zx_agent::builtin::tools::BashTool;
use zx_agent::compaction::Config;
use zx_agent::events::{Event, EventKind, RunOutcome};
use zx_agent::transcript::TranscriptHeader;
use zx_testing::mock_server::{MockServer, Reply, text_chunk};
use zx_testing::{RunnerSetup, Seed, Start, config, fast_retry, request_ids};

/// A runner whose provider talks to `server`, with a bash tool and a one-line system prompt.
fn setup(server: &MockServer, idle_timeout: Duration) -> RunnerSetup {
    setup_with_provider(
        server,
        OpenAiConfig {
            idle_timeout,
            ..OpenAiConfig::default()
        },
    )
}

fn setup_with_provider(server: &MockServer, mut settings: OpenAiConfig) -> RunnerSetup {
    settings.base_url = server.base_url.clone();
    if matches!(settings.api_key, ApiKey::None) {
        settings.api_key = "test-key".into();
    }
    settings.proxy = Proxy::Direct;
    let provider = OpenAiCompatible::new(settings).unwrap();
    let mut config = config(Arc::new(provider), vec![Arc::new(BashTool::default())]);
    config.model = "mock-model".into();
    config.system_prompt = SystemPrompt::default().with_section(PREAMBLE, "You are a test.");
    config.max_tokens = Some(256);
    RunnerSetup::new(config)
}

#[tokio::test]
async fn response_budget_failure_is_not_retried() {
    let server = MockServer::start(vec![Reply::text(&"x".repeat(256))]).await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup_with_provider(
            &server,
            OpenAiConfig {
                max_response_bytes: 64,
                ..OpenAiConfig::default()
            },
        )
    }
    .build()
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
async fn sse_event_budget_is_enforced() {
    let server = MockServer::start(vec![Reply::text("small text in an oversized event")]).await;
    let (runner, _) = setup_with_provider(
        &server,
        OpenAiConfig {
            max_sse_event_bytes: 32,
            ..OpenAiConfig::default()
        },
    )
    .build()
    .await;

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
    let location = format!("location: {}/chat/completions\r\n", elsewhere.base_url);
    let server = MockServer::start(vec![Reply::error(307, &location, "")]).await;
    let (runner, _) = setup(&server, Duration::from_secs(10)).build().await;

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
    let server = MockServer::start(vec![Reply::Status(400, r#"{"error":{"message":"connection id 503"}}"#)]).await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
    let server = MockServer::start(vec![Reply::Status(
        429,
        r#"{"error":{"message":"rate limit","code":"insufficient_quota"}}"#,
    )])
    .await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
        "retry-after: 7\r\n",
        r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
    )])
    .await;
    let (runner, observed) = RunnerSetup {
        retry: RetryPolicy::default(),
        ..setup(&server, Duration::from_secs(10))
    }
    .build_with(|event: &Event, session: &Session| {
        if matches!(event.event, EventKind::RetryScheduled { .. }) {
            session.cancel();
        }
    })
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Cancelled);
    assert!(
        observed
            .events()
            .iter()
            .any(|event| matches!(event, EventKind::RetryScheduled { delay_ms: 7000, .. }))
    );
    assert!(observed.events().iter().any(|event| matches!(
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
        "retry-after: 120\r\n",
        r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#,
    )])
    .await;
    let (runner, observed) = RunnerSetup {
        retry: RetryPolicy::default(),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap();
    assert!(
        error.ends_with("the service asks to wait 120s before it is asked again, longer than a retry waits (60s)"),
        "{error}"
    );
    assert!(
        !observed
            .events()
            .iter()
            .any(|event| matches!(event, EventKind::RetryScheduled { .. }))
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_http_error_shows_the_servers_message() {
    let body = json!({"error": {"message": "Rate limit reached, slow down", "type": "requests"}});
    let server = MockServer::start(vec![Reply::error(429, "", &body.to_string())]).await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(0),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
    .await;

    let report = runner.run("check").await;

    let error = report.error.unwrap();
    assert!(error.contains("HTTP 429: Rate limit reached, slow down"), "{error}");
    assert!(!error.contains('{'), "{error}");
}

#[tokio::test]
async fn large_http_errors_keep_bounded_diagnostics() {
    let server = MockServer::start(vec![Reply::error(400, "", &"x".repeat(128 * 1024))]).await;
    let (runner, _) = setup(&server, Duration::from_secs(10)).build().await;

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
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
    // As a gateway cuts a stream: in the middle of an event's line, not between lines.
    let cut_off = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n\
        data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"part\"}}]}\n\n\
        data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ial";
    let server = MockServer::start(vec![Reply::Raw(cut_off.into()), Reply::text("whole")]).await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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

/// A complete `200 OK` response with a JSON body, as a gateway or a non-streaming server
/// sends it.
fn json_ok(body: &serde_json::Value) -> Reply {
    let body = body.to_string();
    Reply::Raw(format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    ))
}

#[tokio::test]
async fn an_error_object_under_a_success_status_is_reported() {
    let server = MockServer::start(vec![json_ok(&json!({
        "error": {"message": "The model `m` does not exist", "code": "model_not_found"}
    }))])
    .await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0), "{report:?}");
    let error = report.error.unwrap_or_default();
    assert!(error.contains("The model `m` does not exist"), "{error}");
}

#[tokio::test]
async fn a_whole_answer_instead_of_a_stream_is_named_in_the_error() {
    // A server that ignores `stream: true`.
    let server = MockServer::start(vec![json_ok(&json!({
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}]
    }))])
    .await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
    .await;

    let report = runner.run("check").await;

    assert_eq!((report.outcome, report.retries), (RunOutcome::Failed, 0), "{report:?}");
    let error = report.error.unwrap_or_default();
    assert!(error.contains("instead of an event stream"), "{error}");
    assert!(error.contains("chat.completion"), "{error}");
}

#[tokio::test]
async fn tool_call_round_trip_over_http() {
    // The arguments arrive in two fragments, as real servers send them.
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
    let (runner, _) = setup(&server, Duration::from_secs(10)).build().await;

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
        Reply::Status(503, "{\"error\":{\"message\":\"overloaded\"}}"),
        Reply::Status(500, "{\"error\":{\"message\":\"internal\"}}"),
    ])
    .await;
    let (runner, _) = RunnerSetup {
        retry: fast_retry(1),
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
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
    let (runner, _) = setup(&server, Duration::from_secs(1)).build().await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Failed);
    let error = report.error.unwrap_or_default();
    assert!(error.starts_with("stream stalled"), "{error}");
}

#[tokio::test]
async fn cancelling_mid_stream_keeps_the_text_received_so_far() {
    let server = MockServer::start(vec![Reply::Stall(vec![text_chunk("partial")])]).await;
    // Cancelled at the first streamed delta, to cancel a response mid-stream without
    // depending on timing.
    let (runner, _) = setup(&server, Duration::from_secs(10))
        .build_with(|event: &Event, session: &Session| {
            if matches!(event.event, EventKind::MessageUpdate { .. }) {
                session.cancel();
            }
        })
        .await;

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

/// A summary that cites the first record the summary request reads.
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
    // An HTTP 400 with the code, over the real provider. Each status, code and wording the
    // provider classifies is covered by the unit tests of zx-ai-openai's `failure/kind.rs`.
    let server = MockServer::start(vec![
        Reply::Status(
            400,
            r#"{"error":{"message":"Request too large for this model","code":"context_length_exceeded"}}"#,
        ),
        Reply::Dynamic(summary_of_the_first_record),
        Reply::text("answer"),
    ])
    .await;
    let (session, _) = zx_testing::seeded_session().await;
    let compaction = Config {
        trigger_bytes: Some(100_000),
        keep_recent_bytes: 1,
        ..Config::default()
    };
    let (runner, _) = RunnerSetup {
        session: session.into(),
        compaction,
        ..setup(&server, Duration::from_secs(10))
    }
    .build()
    .await;

    let report = runner.run("check").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.final_text, "answer");
    assert_eq!(server.requests().len(), 3);
}

/// Hands out `key-1`, `key-2`, ... or fails after `until` keys.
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
    let (runner, _) = setup_with_provider(
        &server,
        OpenAiConfig {
            headers: vec![("X-Route".into(), "blue".into())],
            api_key: ApiKey::Dynamic(Arc::new(RotatingKeys {
                issued: Default::default(),
                until: 9,
            })),
            ..OpenAiConfig::default()
        },
    )
    .build()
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

/// A key source that never answers, such as a token service that stopped responding.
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
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup_with_provider(
            &server,
            OpenAiConfig {
                api_key: ApiKey::Dynamic(Arc::new(SilentKeys)),
                idle_timeout: Duration::from_millis(50),
                ..OpenAiConfig::default()
            },
        )
    }
    .build()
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
    let (runner, _) = RunnerSetup {
        retry: fast_retry(3),
        ..setup_with_provider(
            &server,
            OpenAiConfig {
                api_key: ApiKey::Dynamic(Arc::new(RotatingKeys {
                    issued: Default::default(),
                    until: 0,
                })),
                ..OpenAiConfig::default()
            },
        )
    }
    .build()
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
    let mut setup = setup_with_provider(
        &server,
        OpenAiConfig {
            body: BodyOptions {
                prompt_cache_key: true,
                ..BodyOptions::default()
            },
            ..OpenAiConfig::default()
        },
    );
    setup.session = session_42().await;
    let (runner, _) = setup.build().await;
    runner.run("go").await;
    assert_eq!(server.requests()[0].body["prompt_cache_key"], "session-42");
    // The audit replays the request with its key.
    let transcript = runner.transcript();
    let replayed = transcript.replay_request(&request_ids(&transcript)[0]).unwrap();
    assert_eq!(replayed.0.cache_key.as_deref(), Some("session-42"));
    assert_eq!(replayed.1.cache_key.as_deref(), Some("session-42"));

    let mut plain = setup_with_provider(&server, OpenAiConfig::default());
    plain.session = session_42().await;
    let (runner, _) = plain.build().await;
    runner.run("go").await;
    assert!(server.requests()[1].body.get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn the_output_limit_is_sent_in_the_field_the_provider_is_told_to_use() {
    let server = MockServer::start(vec![Reply::text("ok")]).await;
    let setup = setup_with_provider(
        &server,
        OpenAiConfig {
            body: BodyOptions {
                max_tokens_field: MaxTokensField::MaxCompletionTokens,
                ..BodyOptions::default()
            },
            ..OpenAiConfig::default()
        },
    );
    let (runner, _) = setup.build().await;

    let report = runner.run("go").await;

    assert_eq!(report.outcome, RunOutcome::Completed, "{:?}", report.error);
    let body = &server.requests()[0].body;
    assert_eq!(body["max_completion_tokens"], 256);
    assert!(body.get("max_tokens").is_none(), "{body}");
}

/// A new session in memory whose ID is `session-42`.
async fn session_42() -> Start {
    let seed = Seed::in_memory(TranscriptHeader {
        id: "session-42".into(),
        ..zx_testing::header()
    })
    .await;
    seed.into()
}
