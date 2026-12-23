//! 支持流式的 Anthropic Messages API provider（pi: packages/ai，`api/anthropic-messages.ts`）。
//!
//! 使用 Anthropic 以及提供同一协议的服务端的 Messages API，在 feature `anthropic` 后：类型与
//! `Provider` 契约在 crate 根上。
//!
//! 本模块包含 provider 与一个请求的 HTTP 流程，各 HTTP provider 共用的部分在 `http`：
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

use self::accumulate::Accumulator;
use self::config::VERSION_HEADER;
pub use self::config::{AnthropicConfig, ApiKeyHeader, BodyOptions, DEFAULT_API_VERSION, SystemUpdates};
use self::failure::failure;
pub use self::request::replay_body;
use crate::http::client::provider_client;
use crate::http::failure::{ErrorReport, answers_json};
use crate::http::request::{resolve_api_key, send};
use crate::http::stream::SseEvents;
use crate::provider::{EventSender, Failure, end, event_channel, send_event};
use crate::{EventReceiver, Provider, ProviderErrorKind, Request, StopReason, StreamEvent};

/// Anthropic Messages API 的流式 provider。
#[derive(Clone)]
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
            client: provider_client(&config.http.proxy)?,
            config,
        })
    }
}

impl Provider for AnthropicMessages {
    fn name(&self) -> &str {
        &self.config.http.provider_name
    }

    fn provider_options(&self) -> Value {
        request::provider_options(&self.config.body)
    }

    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver {
        let (tx, rx) = event_channel();
        let provider = self.clone();
        // 不等待：任务随响应结束，即发出最终事件时、接收端被丢弃时或 `cancel` 触发时（`Provider`
        // 的契约）。
        tokio::spawn(async move { provider.run(request, cancel, tx).await });
        rx
    }
}

impl AnthropicMessages {
    /// 一个请求：发送它，把流式回答汇入消息，不论发生了什么都以这条消息结束流。
    async fn run(self, request: Request, cancel: CancellationToken, mut tx: EventSender) {
        let started = Instant::now();
        let mut acc = Accumulator::new(&self.config.http.provider_name, &request.model);
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Failure::Aborted),
            result = self.stream_response(&request, &mut acc, &mut tx) => result,
        };
        end(outcome, acc.answer(), started, &mut tx).await;
    }

    /// 发送请求，检查回应，把流式回答汇入 `acc` 并把每个增量经 `tx` 转发；得出回答怎样结束。
    async fn stream_response(
        &self,
        request: &Request,
        acc: &mut Accumulator,
        tx: &mut EventSender,
    ) -> Result<StopReason, Failure> {
        let http = &self.config.http;
        let response = self.send(request).await?;
        if !response.status().is_success() || answers_json(&response) {
            return Err(failure(ErrorReport::read(response, http).await?));
        }
        send_event(tx, StreamEvent::Start).await?;
        let mut events = SseEvents::new(response, http);
        while let Some(data) = events.next().await? {
            if handle_data(&data, acc, tx).await? {
                break;
            }
        }
        acc.outcome()
    }

    /// 发送请求，API 版本与 API key 放在各自的头部中，并在空闲超时内等待响应头部。
    async fn send(&self, request: &Request) -> Result<reqwest::Response, Failure> {
        let http = &self.config.http;
        let url = format!("{}/v1/messages", http.base_url.trim_end_matches('/'));
        let body = request::build_body(request, &self.config.body, &http.provider_name);
        let mut request = self.client.post(url).json(&body);
        if !self.config.names_version() {
            request = request.header(VERSION_HEADER, DEFAULT_API_VERSION);
        }
        for (name, value) in &http.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(key) = resolve_api_key(http).await? {
            let value = match self.config.api_key_header {
                ApiKeyHeader::XApiKey => key,
                ApiKeyHeader::Authorization => format!("Bearer {key}"),
            };
            let mut value = reqwest::header::HeaderValue::from_str(&value)
                .expect("`resolve_api_key` gives keys a header can carry");
            // 不出现在 Debug 输出中，与 `bearer_auth` 对 OpenAI 兼容 provider 的 key 的处理一样。
            value.set_sensitive(true);
            request = request.header(self.config.api_key_header.name(), value);
        }
        send(request, http.idle_timeout).await
    }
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
    if let Some(report) = ErrorReport::in_body(&event) {
        return Err(failure(report));
    }
    if let Some(delta) = acc.apply(&event) {
        send_event(tx, StreamEvent::Delta(delta)).await?;
    }
    Ok(event["type"] == "message_stop")
}
