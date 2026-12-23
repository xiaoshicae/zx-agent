//! 模型请求的记录与流式接收。

use anyhow::Context;
use futures::StreamExt;

use super::{Halt, StepLoop};
use crate::ai::{AssistantMessage, Request, Role, StopReason, StreamEvent};
use crate::events::{EventKind, RequestKind};
use crate::hooks::RequestSettings;
use crate::runner::accounting::check_priced;
use crate::transcript::RequestSource;

impl StepLoop<'_, '_> {
    /// 记录并发送步骤 `step` 的任务请求，然后为它的响应记账。
    pub(super) async fn request_model(&mut self, step: u32) -> Result<AssistantMessage, Halt> {
        let config = self.scope.config;
        let messages = self.scope.transcript.messages();
        let configured = RequestSettings {
            model: config.model.clone(),
            reasoning: config.reasoning,
        };
        let prepared = config
            .hooks
            .prepare_request(&messages, step, configured, self.scope.trace.hook_context())
            .await;
        let settings = match prepared {
            Ok(settings) => settings,
            Err(error) => return Err(self.hook_failed(error).await),
        };
        check_priced(&config.models, &settings.model, config.limits.cost_budget).map_err(Halt::Failed)?;
        let takes_images = config.models.get(&settings.model).is_some_and(|meta| meta.takes_images);
        let request = Request {
            model: settings.model,
            messages,
            // 自上一次请求以来，启用的工具集可能已变化；审计记录每次请求声明了什么。
            tools: config.tools.definitions(&config.active_tools),
            max_tokens: config.max_tokens,
            reasoning: settings.reasoning,
            // 请求所属的对话；是否发送它由 provider 决定。
            cache_key: Some(self.scope.transcript.header().id.clone()),
            takes_images,
        };
        let provider = config.provider.as_ref();
        let request_entry_id = self
            .scope
            .transcript
            .record_request(
                &request,
                provider.name(),
                provider.provider_options(),
                RequestSource::Task,
            )
            .await
            .context("cannot persist request checkpoint")
            .map_err(Halt::Unrecorded)?;
        self.ensure_not_cancelled()?;
        self.emit(EventKind::RequestStart {
            kind: RequestKind::Task,
            entry_id: request_entry_id,
            model: request.model.clone(),
            attempt: self.scope.accounting.attempts,
        })
        .await;
        self.scope.accounting.model_requests = self.scope.accounting.model_requests.saturating_add(1);
        let model = request.model.clone();
        let mut message = self.stream(request, &model).await;
        message.usage.price(&config.models, &model);
        self.scope.accounting.usage.add(&message.usage);
        Ok(message)
    }

    /// 流式接收对 `request`（请求 `model`）的响应，报告它的开始与增量。
    /// 调用方记录响应并报告它的结束。
    async fn stream(&self, request: Request, model: &str) -> AssistantMessage {
        let config = self.scope.config;
        let mut events = config.provider.stream(request, self.scope.cancel().clone());
        let mut started = false;
        while let Some(event) = events.next().await {
            if !started {
                started = true;
                self.emit(EventKind::MessageStart { role: Role::Assistant }).await;
            }
            match event {
                StreamEvent::Start => {}
                StreamEvent::Delta(delta) => self.emit(EventKind::MessageUpdate { delta }).await,
                StreamEvent::End(message) => return *message,
            }
        }
        let stop = if self.scope.is_cancelled() {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        if !started {
            self.emit(EventKind::MessageStart { role: Role::Assistant }).await;
        }
        AssistantMessage::failure(
            config.provider.name(),
            model,
            stop,
            "provider stream ended without a final event",
        )
    }
}
