//! 模型请求的记录与流式接收。

use std::panic::AssertUnwindSafe;

use anyhow::Context;
use futures::{FutureExt, StreamExt};

use super::{Halt, StepLoop};
use crate::ai::provider::ask;
use crate::ai::{AssistantMessage, Request, Role, StopReason};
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
        let settings = self.hooked(prepared).await?;
        check_priced(&config.models, &settings.model, config.limits.cost_budget).map_err(Halt::failed)?;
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
        let mut message = self.answer(request).await;
        message.usage.price(&config.models, &model);
        self.scope.accounting.usage.add(&message.usage);
        Ok(message)
    }

    /// 模型对 `request` 的回答，报告它的开始与增量；调用方记录它并报告它的结束。
    async fn answer(&self, request: Request) -> AssistantMessage {
        let provider = self.scope.config.provider.as_ref();
        let model = request.model.clone();
        let (answer, mut pieces) = ask(provider, request, self.scope.cancel().clone());
        let report = async {
            // 没有增量的回答也有开始。
            let mut piece = pieces.next().await;
            self.emit(EventKind::MessageStart { role: Role::Assistant }).await;
            while let Some(delta) = piece {
                self.emit(EventKind::MessageUpdate { delta }).await;
                piece = pieces.next().await;
            }
        };
        let (answer, ()) = tokio::join!(AssertUnwindSafe(answer).catch_unwind(), report);
        answer.unwrap_or_else(|_| {
            // 与 provider 自己写的失败一样，说明运行是否已取消。
            let stop = if self.scope.is_cancelled() {
                StopReason::Aborted
            } else {
                StopReason::Error
            };
            AssistantMessage::failure(provider.name(), &model, stop, "the provider panicked")
        })
    }
}
