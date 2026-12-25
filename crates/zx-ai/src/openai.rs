//! 支持流式的 OpenAI 兼容 Chat Completions provider（pi: packages/ai，`openai-completions.ts` 与
//! `transform-messages.ts`）。
//!
//! 适用于 OpenAI 以及说同一协议的众多服务端（vLLM、Ollama、llama.cpp server、LiteLLM、
//! 大多数托管网关），在 feature `openai` 后：类型与 `Provider` 契约在 crate 根上。
//!
//! 本模块包含 provider 与一个请求的 HTTP 流程，各 HTTP provider 共用的部分在 `http`：
//! - `config`：设置及其检查
//! - `request`：请求体、随它记录的选项，以及由这些选项重建的请求体
//! - `failure`：请求的失败，以及按 OpenAI 兼容服务的错误码与措辞判断每种失败属于哪一种
//! - `accumulate`：由流的分块构建的消息

mod accumulate;
mod config;
mod failure;
mod request;

use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use self::accumulate::Accumulator;
pub use self::config::{BodyOptions, MaxTokensField, OpenAiConfig, ReasoningFormat};
use self::failure::failure;
pub use self::request::replay_body;
use crate::http::failure::{ErrorReport, answers_json};
use crate::http::request::{resolve_api_key, send};
use crate::http::stream::SseEvents;
use crate::provider::{Failure, end};
use crate::{AssistantMessage, Deltas, Provider, Request, StopReason};

/// OpenAI Chat Completions 协议的流式 provider。
pub struct OpenAiCompatible {
    config: OpenAiConfig,
    client: reqwest::Client,
}

impl OpenAiCompatible {
    /// 检查设置并构建 HTTP 客户端。设置被 `OpenAiConfig::check` 拒绝、代理不是代理的 `http://`
    /// URL，或客户端无法构建时失败。
    pub fn new(config: OpenAiConfig) -> anyhow::Result<Self> {
        config.check()?;
        Ok(Self {
            client: config.http.client()?,
            config,
        })
    }
}

#[async_trait]
impl Provider for OpenAiCompatible {
    fn name(&self) -> &str {
        &self.config.http.provider_name
    }

    fn provider_options(&self) -> Value {
        request::provider_options(&self.config.body)
    }

    async fn answer(&self, request: Request, mut deltas: Deltas, cancel: CancellationToken) -> AssistantMessage {
        let started = Instant::now();
        let mut acc = Accumulator::new(self.name(), &request.model);
        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Failure::Aborted),
            outcome = self.stream_response(&request, &mut acc, &mut deltas) => outcome,
        };
        end(outcome, acc.answer(), started)
    }
}

impl OpenAiCompatible {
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
        let mut chunks = SseEvents::new(response, http);
        while let Some(chunk) = chunks.next().await? {
            if let Some(report) = ErrorReport::in_body(&chunk) {
                return Err(failure(report));
            }
            for delta in acc.apply(&chunk) {
                deltas.send(delta).await;
            }
        }
        acc.outcome()
    }

    /// 以 API key 为 bearer token 发送请求，并在空闲超时内等待响应头部。
    async fn send(&self, request: &Request) -> Result<reqwest::Response, Failure> {
        let http = &self.config.http;
        let url = format!("{}/chat/completions", http.base_url.trim_end_matches('/'));
        let body = request::build_body(request, &self.config.body, &http.provider_name);
        let mut request = self.client.post(url).json(&body);
        for (name, value) in &http.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(key) = resolve_api_key(http).await? {
            request = request.bearer_auth(key);
        }
        send(request, http.idle_timeout).await
    }
}
