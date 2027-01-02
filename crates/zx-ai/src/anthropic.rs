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

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use self::accumulate::Accumulator;
use self::config::VERSION_HEADER;
pub use self::config::{AnthropicConfig, ApiKeyHeader, BodyOptions, DEFAULT_API_VERSION};
use self::failure::failure;
pub use self::request::replay_body;
use crate::http::failure::{ErrorReport, answers_json};
use crate::http::request::post;
use crate::http::stream::SseEvents;
use crate::provider::{Failure, end};
use crate::{AssistantMessage, Deltas, Provider, Request, StopReason};

/// Anthropic Messages API 的流式 provider。
pub struct AnthropicMessages {
    config: AnthropicConfig,
    client: reqwest::Client,
}

impl AnthropicMessages {
    /// 检查设置并构建 HTTP 客户端。设置被 `AnthropicConfig::check` 拒绝、头部不能按原样发送、代理不是代理的
    /// `http://` URL，或客户端无法构建时失败。
    pub fn new(config: AnthropicConfig) -> anyhow::Result<Self> {
        config.check()?;
        Ok(Self {
            client: config.http.client(&[(VERSION_HEADER, DEFAULT_API_VERSION)])?,
            config,
        })
    }
}

#[async_trait]
impl Provider for AnthropicMessages {
    fn name(&self) -> &str {
        &self.config.http.provider_name
    }

    fn provider_options(&self) -> Value {
        request::provider_options(&self.config.body)
    }

    async fn answer(&self, request: Request, deltas: &mut Deltas, cancel: CancellationToken) -> AssistantMessage {
        let started = Instant::now();
        let mut acc = Accumulator::new(self.name(), &request.model);
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Failure::Aborted),
            outcome = self.stream_response(&request, &mut acc, deltas) => outcome,
        };
        end(outcome, acc.answer(), started)
    }
}

impl AnthropicMessages {
    /// 发送请求，检查回应，把流式回答汇入 `acc` 并送出每个增量；得出回答怎样结束。
    async fn stream_response(
        &self,
        request: &Request,
        acc: &mut Accumulator,
        deltas: &mut Deltas,
    ) -> Result<StopReason, Failure> {
        let http = &self.config.http;
        let response = self.send(request).await?;
        if !response.status().is_success() || answers_json(&response) {
            return Err(failure(ErrorReport::read(response, http).await?));
        }
        let mut events = SseEvents::new(response, http);
        while let Some(event) = events.next().await? {
            if let Some(report) = ErrorReport::in_body(&event) {
                return Err(failure(report));
            }
            if let Some(delta) = acc.apply(&event) {
                deltas.send(delta).await;
            }
            if event["type"] == "message_stop" {
                break;
            }
        }
        events.finish().await;
        acc.outcome()
    }

    /// 以设置选定的头部携带 API key，发送请求，并在空闲超时内等待响应头部。
    async fn send(&self, request: &Request) -> Result<reqwest::Response, Failure> {
        let http = &self.config.http;
        let body = request::build_body(request, &self.config.body, &http.provider_name);
        let key_header = self.config.api_key_header.key_header();
        post(&self.client, http, "/v1/messages", key_header, &body).await
    }
}
