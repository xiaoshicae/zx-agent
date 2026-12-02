//! Scripted provider for tests (pi: packages/ai/src/providers/faux.ts). No network, no keys.
//! Compiled only for this crate's tests and with the feature `testing`.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zx_util::sync::lock;
use zx_util::time::now_ms;

use crate::provider::{ABORTED_MESSAGE, EventReceiver, EventSender, Provider, event_channel, send_event};
use crate::{AssistantMessage, ContentBlock, Delta, ProviderError, Request, StopReason, StreamEvent, ToolCall, Usage};

/// One scripted response.
pub enum FauxStep {
    /// Stream these blocks, then finish with `stop`.
    Respond {
        blocks: Vec<ContentBlock>,
        stop: StopReason,
    },
    /// Fail before streaming, as a provider reports a failed request: `provider_error` says
    /// what kind of failure it was, which decides whether a run retries or compacts, and
    /// `error_message` is its text.
    Fail {
        provider_error: ProviderError,
        error_message: String,
    },
    /// Wait until cancelled, then end with `Aborted`.
    Hang,
    /// Decide the step from the request, for answers that must refer to what the request
    /// holds, such as the entry IDs a summary request offers. It may not compute another.
    Compute(Box<dyn FnOnce(&Request) -> FauxStep + Send>),
}

impl FauxStep {
    /// Answer with text and stop.
    pub fn text(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Stop,
        }
    }

    /// Answer with text cut off at the output token limit.
    pub fn truncated(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Length,
        }
    }

    /// Fail before streaming with `provider_error`, a
    /// [`ProviderErrorKind`](crate::ProviderErrorKind) or a whole [`ProviderError`], and the
    /// error text `error_message`.
    pub fn fail(provider_error: impl Into<ProviderError>, error_message: impl Into<String>) -> Self {
        FauxStep::Fail {
            provider_error: provider_error.into(),
            error_message: error_message.into(),
        }
    }

    /// Request one tool call.
    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::tool_calls(vec![(id, name, arguments)])
    }

    /// Decide the step when the request arrives, from the request.
    pub fn compute(answer: impl FnOnce(&Request) -> FauxStep + Send + 'static) -> Self {
        FauxStep::Compute(Box::new(answer))
    }

    /// Request several tool calls, given as `(id, name, arguments)`.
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

/// Provider that replays scripted steps, one per request, and records every request.
pub struct FauxProvider {
    steps: Mutex<VecDeque<FauxStep>>,
    requests: Mutex<Vec<Request>>,
}

impl FauxProvider {
    /// Create a provider that answers requests with `steps` in order. Requests beyond the
    /// script fail with an error message.
    pub fn new(steps: impl IntoIterator<Item = FauxStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Requests received so far, in order.
    pub fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }

    /// Scripted steps not used yet.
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
        // Taken first, so that the lock is released before a computed step runs.
        let next = lock(&self.steps).pop_front();
        let step = match next {
            Some(FauxStep::Compute(answer)) => Some(answer(&request)),
            step => step,
        };
        lock(&self.requests).push(request);
        let (mut tx, rx) = event_channel();
        // Not awaited: the task ends with the response, at its final event, when the
        // receiver is dropped or when `cancel` fires (the `Provider` contract); a `Hang` step
        // ends only when `cancel` fires.
        tokio::spawn(async move {
            if let Some(message) = final_message(step, &model, &cancel, &mut tx).await {
                // A failed terminal send only means its consumer has gone away.
                send_event(&mut tx, StreamEvent::End(Box::new(message))).await;
            }
        });
        rx
    }
}

/// The message that ends the response of `step` for `model`, after its deltas went through
/// `tx`; `None` once the consumer has gone away.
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
        }) => {
            let mut failed = failure(StopReason::Error, &error_message);
            failed.provider_error = Some(provider_error);
            failed
        }
        Some(FauxStep::Compute(_)) => failure(StopReason::Error, "faux provider: a computed step computed another"),
        Some(FauxStep::Hang) => {
            cancel.cancelled().await;
            failure(StopReason::Aborted, ABORTED_MESSAGE)
        }
        Some(FauxStep::Respond { blocks, stop }) => respond(blocks, stop, model, cancel, tx).await?,
    })
}

/// Stream `blocks` as deltas, then the message they make up, ended by `stop` or by `Aborted`
/// when `cancel` fired meanwhile; `None` once the consumer has gone away.
async fn respond(
    blocks: Vec<ContentBlock>,
    stop: StopReason,
    model: &str,
    cancel: &CancellationToken,
    tx: &mut EventSender,
) -> Option<AssistantMessage> {
    let timestamp = now_ms();
    if !send_event(tx, StreamEvent::Start).await {
        return None;
    }
    for block in &blocks {
        for delta in deltas_for(block) {
            if !send_event(tx, StreamEvent::Delta(delta)).await {
                return None;
            }
        }
    }
    let aborted = cancel.is_cancelled();
    let message = AssistantMessage {
        content: blocks,
        provider: "faux".to_string(),
        model: model.to_string(),
        usage: Usage {
            input: 10,
            output: 5,
            cache_read: 0,
            total_tokens: 15,
            ..Usage::default()
        },
        stop_reason: if aborted { StopReason::Aborted } else { stop },
        error_message: aborted.then(|| ABORTED_MESSAGE.to_string()),
        provider_error: None,
        timestamp,
        duration_ms: Some(0),
        response_id: None,
        response_model: None,
        input_transformations: Vec::new(),
    };
    Some(message)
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
        Request {
            model: "m".into(),
            messages: vec![],
            tools: vec![],
            max_tokens: None,
            reasoning: None,
            cache_key: None,
            takes_images: false,
        }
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
