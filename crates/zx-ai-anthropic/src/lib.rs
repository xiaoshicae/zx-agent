//! 支持流式的 Anthropic Messages API provider（pi: packages/ai，`api/anthropic-messages.ts`）。
//!
//! 使用 Anthropic 以及提供同一协议的服务端的 Messages API。这是模型层的一个 provider crate，带 HTTP
//! 客户端：类型与 `Provider` 契约在 `zx-ai` 中。`zx-agent` crate 把本 crate 再导出为
//! `zx_agent::ai::anthropic`。
//!
//! 本模块包含 provider 与一个请求的 HTTP 流程，以及各 HTTP provider 共用的部分（`zx-ai-http`）：
//! - `config`：设置及其检查
//! - `request`：请求体、随它记录的选项，以及由这些选项重建的请求体
//! - `failure`：请求的失败，以及按 API 的状态码与错误类型判断每种失败属于哪一种
//! - `accumulate`：由流的事件构建的消息

mod accumulate;
mod config;
mod failure;
mod request;

use std::time::Instant;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zx_ai::provider::{EventSender, Failure, end, event_channel, send_event};
use zx_ai::{EventReceiver, Provider, ProviderErrorKind, Request, StreamEvent};
use zx_ai_http::client::provider_client;
use zx_ai_http::failure::answers_json;
use zx_ai_http::request::{resolve_api_key, send};
use zx_ai_http::stream::SseEvents;

use self::accumulate::Accumulator;
use self::config::VERSION_HEADER;
pub use self::config::{AnthropicConfig, ApiKeyHeader, BodyOptions, DEFAULT_API_VERSION, SystemUpdates};
use self::failure::{http_failure, json_body_failure};
pub use self::request::replay_body;

/// Anthropic Messages API 的流式 provider。
pub struct AnthropicMessages {
    config: AnthropicConfig,
    client: reqwest::Client,
}

impl AnthropicMessages {
    /// 检查设置并构建 HTTP 客户端。设置被 `AnthropicConfig::check` 拒绝、代理不是代理的 `http://`
    /// URL，或客户端无法构建时失败。
    pub fn new(config: AnthropicConfig) -> anyhow::Result<Self> {
        config.check()?;
        Ok(Self {
            client: provider_client(&config.proxy)?,
            config,
        })
    }
}

impl Provider for AnthropicMessages {
    fn name(&self) -> &str {
        &self.config.provider_name
    }

    fn provider_options(&self) -> Value {
        request::provider_options(&self.config.body)
    }

    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver {
        let (tx, rx) = event_channel();
        let client = self.client.clone();
        let config = self.config.clone();
        // 不等待：任务随响应结束，即发出最终事件时、接收端被丢弃时或 `cancel` 触发时（`Provider`
        // 的契约）。
        tokio::spawn(async move { run(client, config, request, cancel, tx).await });
        rx
    }
}

/// 一个请求：发送它，把流式回答汇入消息，不论发生了什么都以这条消息结束流。
async fn run(
    client: reqwest::Client,
    config: AnthropicConfig,
    request: Request,
    cancel: CancellationToken,
    mut tx: EventSender,
) {
    let started = Instant::now();
    let mut acc = Accumulator::new(&config.provider_name, &request.model);
    let post = Post {
        client: &client,
        config: &config,
        url: format!("{}/v1/messages", config.base_url.trim_end_matches('/')),
        body: request::build_body(&request, &config.body, &config.provider_name),
    };

    let outcome = tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Failure::Aborted),
        result = stream_response(&post, &mut acc, &mut tx) => result,
    };
    end(outcome, &acc, started, &mut tx).await;
}

/// 一个准备发送的请求：客户端、provider 的设置、发往哪里以及请求体。
struct Post<'a> {
    client: &'a reqwest::Client,
    config: &'a AnthropicConfig,
    url: String,
    body: Value,
}

/// 发送请求，检查回应，把流式回答汇入 `acc`，并把每个增量经 `tx` 转发。
async fn stream_response(post: &Post<'_>, acc: &mut Accumulator, tx: &mut EventSender) -> Result<(), Failure> {
    let config = post.config;
    let response = send_request(post).await?;
    if !response.status().is_success() {
        return Err(http_failure(response, config).await);
    }
    if answers_json(&response) {
        return Err(json_body_failure(response, config).await);
    }
    send_event(tx, StreamEvent::Start).await?;
    read_stream(response, config, acc, tx).await
}

/// 发送请求，API 版本与 API key 放在各自的头部中，并在空闲超时内等待响应头部。
async fn send_request(post: &Post<'_>) -> Result<reqwest::Response, Failure> {
    let config = post.config;
    let mut request = post.client.post(&post.url).json(&post.body);
    if !config.names_version() {
        request = request.header(VERSION_HEADER, DEFAULT_API_VERSION);
    }
    for (name, value) in &config.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some(key) = resolve_api_key(&config.api_key, config.idle_timeout).await? {
        let value = match config.api_key_header {
            ApiKeyHeader::XApiKey => key,
            ApiKeyHeader::Authorization => format!("Bearer {key}"),
        };
        let mut value =
            reqwest::header::HeaderValue::from_str(&value).expect("`resolve_api_key` gives keys a header can carry");
        // 不出现在 Debug 输出中，与 `bearer_auth` 对 OpenAI 兼容 provider 的 key 的处理一样。
        value.set_sensitive(true);
        request = request.header(config.api_key_header.name(), value);
    }
    send(request, config.idle_timeout).await
}

/// 把事件流读入 `acc` 并转发每个增量，直到 `message_stop` 或流结束。这是 zx-ai-openai 的那个循环，
/// 换成本 provider 的事件：要共用它就得引入回调。
async fn read_stream(
    response: reqwest::Response,
    config: &AnthropicConfig,
    acc: &mut Accumulator,
    tx: &mut EventSender,
) -> Result<(), Failure> {
    let mut events = SseEvents::new(
        response,
        config.idle_timeout,
        config.max_response_bytes,
        config.max_sse_event_bytes,
    );
    while let Some(data) = events.next().await? {
        if handle_data(&data, acc, tx).await? {
            return Ok(());
        }
    }
    Ok(())
}

/// 应用一个 SSE 载荷。遇到 `message_stop`（响应的结束）或某些同协议服务端用来结尾的 `[DONE]` 时返回
/// true。
async fn handle_data(data: &str, acc: &mut Accumulator, tx: &mut EventSender) -> Result<bool, Failure> {
    let data = data.trim();
    if data == "[DONE]" {
        return Ok(true);
    }
    if data.is_empty() {
        return Ok(false);
    }
    let event: Value = serde_json::from_str(data)
        .map_err(|error| Failure::error(ProviderErrorKind::Protocol, format!("invalid stream event: {error}")))?;
    for delta in acc.apply(&event)? {
        send_event(tx, StreamEvent::Delta(delta)).await?;
    }
    Ok(event["type"] == "message_stop")
}
