//! The end of a provider's stream: why a request did not end with a complete answer
//! ([`Failure`]), what the provider makes of the answer so far ([`Answer`]), and the one final
//! event that [`end`] sends whatever happened.

use std::time::Instant;

use zx_util::time::duration_ms;

use super::{ABORTED_MESSAGE, EventSender, send_event};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::message::{AssistantMessage, StopReason};
use crate::stream::StreamEvent;

/// Why a request did not end with a complete answer.
#[derive(Debug)]
pub enum Failure {
    /// The caller cancelled the request.
    Aborted,
    /// The consumer of the stream went away, so nothing is left to report to.
    Closed,
    /// The request failed, with its classification and the text for the message.
    Error {
        provider_error: ProviderError,
        error_message: String,
    },
}

impl Failure {
    /// A failed request: `provider_error`, a whole [`ProviderError`] or only its kind, and the
    /// text for the message.
    pub fn error(provider_error: impl Into<ProviderError>, error_message: impl Into<String>) -> Self {
        Self::Error {
            provider_error: provider_error.into(),
            error_message: error_message.into(),
        }
    }
}

/// What a provider makes of the answer streamed so far.
pub trait Answer {
    /// The complete message. Fails on a stream that ended without saying how the answer
    /// ended, which [`end`] reports as broken off.
    fn finish(&self) -> Result<AssistantMessage, String>;

    /// The message so far, ended by `stop_reason` with `error_message` and its `provider_error`.
    fn failure(
        &self,
        stop_reason: StopReason,
        error_message: impl Into<String>,
        provider_error: Option<ProviderError>,
    ) -> AssistantMessage;
}

/// End the provider's stream with the message that `outcome` makes of `answer`, timed from
/// `started`: the complete message, or the answer so far with what ended it, which keeps the
/// content streamed before the failure. Nothing is sent to a consumer that went away.
pub async fn end(outcome: Result<(), Failure>, answer: &impl Answer, started: Instant, tx: &mut EventSender) {
    let mut message = match outcome {
        // A stream that ends before saying how the answer ended broke off, as when a gateway
        // or proxy cuts it: asking again may get the whole answer (pi: `connection.?closed`).
        Ok(()) => answer.finish().unwrap_or_else(|error| {
            answer.failure(StopReason::Error, error, Some(ProviderErrorKind::Transport.into()))
        }),
        Err(Failure::Aborted) => answer.failure(StopReason::Aborted, ABORTED_MESSAGE, None),
        Err(Failure::Closed) => return,
        Err(Failure::Error {
            provider_error,
            error_message,
        }) => answer.failure(StopReason::Error, error_message, Some(provider_error)),
    };
    message.duration_ms = Some(duration_ms(started.elapsed()));
    // Once the consumer closes, a terminal event has nobody left to report to.
    send_event(tx, StreamEvent::End(Box::new(message))).await;
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::message::ContentBlock;
    use crate::provider::event_channel;

    /// An answer that streamed some text and no word of how it ended.
    struct Partial;

    impl Answer for Partial {
        fn finish(&self) -> Result<AssistantMessage, String> {
            Err("the stream ended without a finish reason".into())
        }

        fn failure(
            &self,
            stop_reason: StopReason,
            error_message: impl Into<String>,
            provider_error: Option<ProviderError>,
        ) -> AssistantMessage {
            AssistantMessage {
                content: vec![ContentBlock::Text { text: "so far".into() }],
                provider_error,
                ..AssistantMessage::failure("p", "m", stop_reason, error_message)
            }
        }
    }

    /// The events that ending a stream with `outcome` sends.
    async fn ended(outcome: Result<(), Failure>) -> Vec<StreamEvent> {
        let (mut tx, rx) = event_channel();
        end(outcome, &Partial, Instant::now(), &mut tx).await;
        drop(tx);
        rx.collect().await
    }

    #[tokio::test]
    async fn a_stream_that_never_says_how_the_answer_ended_broke_off() {
        let events = ended(Ok(())).await;
        let [StreamEvent::End(message)] = events.as_slice() else {
            panic!("{events:?}");
        };
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.provider_error, Some(ProviderErrorKind::Transport.into()));
        assert!(message.duration_ms.is_some());
    }

    #[tokio::test]
    async fn a_cancelled_request_ends_with_the_content_streamed_so_far() {
        let events = ended(Err(Failure::Aborted)).await;
        let [StreamEvent::End(message)] = events.as_slice() else {
            panic!("{events:?}");
        };
        assert_eq!(
            (message.stop_reason, message.failure_reason(), message.text().as_str()),
            (StopReason::Aborted, ABORTED_MESSAGE, "so far")
        );
    }

    #[tokio::test]
    async fn nothing_is_sent_to_a_consumer_that_went_away() {
        assert!(ended(Err(Failure::Closed)).await.is_empty());
    }
}
