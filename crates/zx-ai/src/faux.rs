//! 测试用的脚本化 provider（pi: packages/ai/src/providers/faux.ts）。不联网，不需要 key。

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zx_util::sync::lock;
use zx_util::time::now_ms;

use crate::provider::{ABORTED_MESSAGE, EventReceiver, EventSender, Provider, event_channel, send_event};
use crate::{AssistantMessage, ContentBlock, Delta, ProviderError, Request, StopReason, StreamEvent, ToolCall, Usage};

/// 一个脚本化的响应。
pub enum FauxStep {
    /// 以流发出这些块，然后以 `stop` 结束。
    Respond {
        blocks: Vec<ContentBlock>,
        stop: StopReason,
    },
    /// 在开始流式输出前失败，与 provider 报告请求失败的方式相同：`provider_error` 说明是哪种失败，
    /// 它决定运行是重试还是做摘要；`error_message` 是失败的文字。
    Fail {
        provider_error: ProviderError,
        error_message: String,
    },
    /// 等到被取消，然后以 `Aborted` 结束。
    Hang,
    /// 根据请求决定这一步，用于回答必须引用请求里的内容的情形，例如摘要请求提供的条目 ID。
    /// 它不能再算出另一个计算步骤。
    Compute(Box<dyn FnOnce(&Request) -> FauxStep + Send>),
}

impl FauxStep {
    /// 以文字回答并停止。
    pub fn text(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Stop,
        }
    }

    /// 以在输出 token 上限处被截断的文字回答。
    pub fn truncated(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Length,
        }
    }

    /// 在开始流式输出前失败，`provider_error` 是一个
    /// [`ProviderErrorKind`](crate::ProviderErrorKind) 或完整的 [`ProviderError`]，错误文字为
    /// `error_message`。
    pub fn fail(provider_error: impl Into<ProviderError>, error_message: impl Into<String>) -> Self {
        FauxStep::Fail {
            provider_error: provider_error.into(),
            error_message: error_message.into(),
        }
    }

    /// 请求一个工具调用。
    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::tool_calls(vec![(id, name, arguments)])
    }

    /// 请求到达时根据请求决定这一步。
    pub fn compute(answer: impl FnOnce(&Request) -> FauxStep + Send + 'static) -> Self {
        FauxStep::Compute(Box::new(answer))
    }

    /// 请求多个工具调用，每个以 `(id, name, arguments)` 给出。
    pub fn tool_calls(calls: Vec<(&str, &str, Value)>) -> Self {
        FauxStep::Respond {
            blocks: calls
                .into_iter()
                .map(|(id, name, arguments)| {
                    ContentBlock::ToolCall(ToolCall {
                        id: id.to_string(),
                        name: name.to_string(),
                        arguments,
                        arguments_error: None,
                    })
                })
                .collect(),
            stop: StopReason::ToolUse,
        }
    }
}

/// 按脚本回放步骤的 provider，每个请求一步，并记录每个请求。
pub struct FauxProvider {
    steps: Mutex<VecDeque<FauxStep>>,
    requests: Mutex<Vec<Request>>,
}

impl FauxProvider {
    /// 创建一个按顺序以 `steps` 回答请求的 provider。超出脚本的请求以错误消息失败。
    pub fn new(steps: impl IntoIterator<Item = FauxStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// 到目前为止收到的请求，按顺序排列。
    pub fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }

    /// 尚未用到的脚本步骤。
    pub fn remaining(&self) -> usize {
        lock(&self.steps).len()
    }
}

impl Provider for FauxProvider {
    fn name(&self) -> &str {
        "faux"
    }

    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver {
        let model = request.model.clone();
        // 先取出来，让锁在计算步骤运行前释放。
        let next = lock(&self.steps).pop_front();
        let step = match next {
            Some(FauxStep::Compute(answer)) => Some(answer(&request)),
            step => step,
        };
        lock(&self.requests).push(request);
        let (mut tx, rx) = event_channel();
        // 不等待：任务随响应结束，即发出最终事件时、接收端被丢弃时或 `cancel` 触发时（`Provider`
        // 的契约）；`Hang` 步骤只在 `cancel` 触发时结束。
        tokio::spawn(async move {
            if let Some(message) = final_message(step, &model, &cancel, &mut tx).await {
                // 最后一次发送失败只说明消费方已经离开。
                let _ = send_event(&mut tx, StreamEvent::End(Box::new(message))).await;
            }
        });
        rx
    }
}

/// `model` 对 `step` 的响应在增量经 `tx` 发出后的结束消息；消费方已离开时为 `None`。
async fn final_message(
    step: Option<FauxStep>,
    model: &str,
    cancel: &CancellationToken,
    tx: &mut EventSender,
) -> Option<AssistantMessage> {
    let failure = |stop, error: &str| AssistantMessage::failure("faux", model, stop, error);
    Some(match step {
        None => failure(StopReason::Error, "faux provider: no scripted response left"),
        Some(FauxStep::Fail {
            provider_error,
            error_message,
        }) => AssistantMessage {
            provider_error: Some(provider_error),
            ..failure(StopReason::Error, &error_message)
        },
        Some(FauxStep::Compute(_)) => failure(StopReason::Error, "faux provider: a computed step computed another"),
        Some(FauxStep::Hang) => {
            cancel.cancelled().await;
            failure(StopReason::Aborted, ABORTED_MESSAGE)
        }
        Some(FauxStep::Respond { blocks, stop }) => respond(blocks, stop, model, cancel, tx).await?,
    })
}

/// 以增量发出 `blocks`，然后发出它们组成的消息，以 `stop` 结束，期间 `cancel` 触发时以 `Aborted`
/// 结束；消费方已离开时为 `None`。
async fn respond(
    blocks: Vec<ContentBlock>,
    stop: StopReason,
    model: &str,
    cancel: &CancellationToken,
    tx: &mut EventSender,
) -> Option<AssistantMessage> {
    let timestamp = now_ms();
    send_event(tx, StreamEvent::Start).await.ok()?;
    for block in &blocks {
        for delta in deltas_for(block) {
            send_event(tx, StreamEvent::Delta(delta)).await.ok()?;
        }
    }
    let aborted = cancel.is_cancelled();
    let stop = if aborted { StopReason::Aborted } else { stop };
    Some(AssistantMessage {
        usage: Usage {
            input: 10,
            output: 5,
            cache_read: 0,
            total_tokens: 15,
            ..Usage::default()
        },
        error_message: aborted.then(|| ABORTED_MESSAGE.to_string()),
        timestamp,
        duration_ms: Some(0),
        ..AssistantMessage::new("faux", model, stop, blocks)
    })
}

fn deltas_for(block: &ContentBlock) -> Vec<Delta> {
    match block {
        ContentBlock::Text { text } => vec![Delta::Text { text: text.clone() }],
        ContentBlock::Thinking { thinking, .. } => vec![Delta::Thinking { text: thinking.clone() }],
        ContentBlock::ToolCall(ToolCall {
            id, name, arguments, ..
        }) => vec![
            Delta::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
            },
            Delta::ToolCallArgs {
                id: id.clone(),
                text: arguments.to_string(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    fn request() -> Request {
        Request::new("m", vec![])
    }

    async fn events(provider: &FauxProvider) -> Vec<StreamEvent> {
        provider.stream(request(), CancellationToken::new()).collect().await
    }

    #[tokio::test]
    async fn a_scripted_answer_streams_start_deltas_and_done() {
        let provider = FauxProvider::new([FauxStep::text("hi")]);
        let events = events(&provider).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::Start, StreamEvent::Delta(Delta::Text { .. }), StreamEvent::End(message)]
                if message.text() == "hi"
        ));
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_computed_step_answers_from_the_request() {
        let provider = FauxProvider::new([FauxStep::compute(|request| {
            FauxStep::text(format!("answer for {}", request.model))
        })]);
        let events = events(&provider).await;
        assert!(matches!(
            events.last(),
            Some(StreamEvent::End(message)) if message.text() == "answer for m"
        ));
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_computed_step_cannot_compute_another() {
        let provider = FauxProvider::new([FauxStep::compute(|_| FauxStep::compute(|_| FauxStep::text("never")))]);
        let events = events(&provider).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::End(message)] if message.stop_reason == StopReason::Error
        ));
    }

    #[tokio::test]
    async fn a_scripted_failure_ends_with_its_error_and_text() {
        let provider = FauxProvider::new([FauxStep::fail(
            crate::ProviderErrorKind::RateLimited,
            "HTTP 429: slow down",
        )]);
        let events = events(&provider).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::End(message)] if message.stop_reason == StopReason::Error
                && message.error_message.as_deref() == Some("HTTP 429: slow down")
                && message.provider_error == Some(crate::ProviderErrorKind::RateLimited.into())
        ));
    }

    #[tokio::test]
    async fn requests_beyond_the_script_fail() {
        let provider = FauxProvider::new(Vec::<FauxStep>::new());
        let events = events(&provider).await;
        assert!(matches!(
            events.as_slice(),
            [StreamEvent::End(message)] if message.stop_reason == StopReason::Error
        ));
    }

    #[tokio::test]
    async fn a_burst_larger_than_the_buffer_keeps_every_delta_and_the_final_message() {
        let count = crate::provider::STREAM_EVENT_BUFFER * 3;
        let blocks = (0..count).map(|_| ContentBlock::Text { text: "x".into() }).collect();
        let provider = FauxProvider::new([FauxStep::Respond {
            blocks,
            stop: StopReason::Stop,
        }]);
        let mut receiver = provider.stream(request(), CancellationToken::new());
        let mut deltas = 0;
        let mut final_text = None;
        while let Some(event) = receiver.next().await {
            match event {
                StreamEvent::Delta(_) => deltas += 1,
                StreamEvent::End(message) => {
                    assert_eq!(message.stop_reason, StopReason::Stop, "{message:?}");
                    final_text = Some(message.text());
                }
                StreamEvent::Start => {}
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(deltas, count);
        assert_eq!(final_text, Some("x".repeat(count)));
    }
}
