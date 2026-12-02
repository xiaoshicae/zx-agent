//! The provider contract, and what implementing a provider takes (pi:
//! packages/agent/src/types.ts): the bounded channel of a response's events, here, and
//! - `api_key`: the API key a provider authenticates with ([`ApiKey`])
//! - `end`: the end of a stream, with the one event that ends it whatever happened ([`end`])
//! - `convert`: what a provider sends a model API in place of what a message lacks or the
//!   API does not take, and the characters such an API takes in a name or an ID
//! - `options`: the options a provider records with each request, and reading them back
//!
//! The contract, the API key and the receiving end of a stream are also at the crate root.

mod api_key;
mod convert;
mod end;
mod options;

use futures::SinkExt;
use futures::channel::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::CancellationToken;

pub use self::api_key::{ApiKey, ApiKeySource};
pub use self::convert::{
    EMPTY_TOOL_RESULT, MISSING_TOOL_RESULT, TOOL_IMAGES_OMITTED, USER_IMAGES_OMITTED, api_identifier, with_note,
};
pub use self::end::{Answer, Failure, end};
pub use self::options::{record_options, recorded_options};
use crate::request::Request;
use crate::stream::StreamEvent;

/// The error message of a response that ended because its request was cancelled
/// (`StopReason::Aborted`), as every provider writes it; pi's words.
pub const ABORTED_MESSAGE: &str = "Request was aborted";

/// Buffered events per response before the producer waits for its consumer.
pub(crate) const STREAM_EVENT_BUFFER: usize = 64;

/// Receiving side of one streamed response, with bounded buffering and backpressure.
pub type EventReceiver = Receiver<StreamEvent>;

/// Sending side of one response. Producers await sends and stop when the receiver closes.
pub type EventSender = Sender<StreamEvent>;

/// Create the bounded event channel used by providers. A single sender can hold one
/// additional in-flight event beyond the shared buffer.
pub fn event_channel() -> (EventSender, EventReceiver) {
    channel(STREAM_EVENT_BUFFER)
}

/// A model provider.
///
/// Contract (same as pi's `StreamFn`):
/// - `stream` returns immediately; setup and I/O run in a background task, so it is called
///   within a Tokio runtime.
/// - It never panics and never returns an error. Every failure ends the stream with a
///   message whose `stop_reason` is `Error` or `Aborted`, so the agent loop needs no error
///   handling around model calls.
/// - The stream ends with exactly one `StreamEvent::End`. Its message names this provider
///   ([`name`](Self::name)) and the model of the request; a model the server reports instead
///   goes in `response_model`.
/// - Cancelling `cancel` ends the stream with `Aborted`, keeping content generated so far.
///
/// # Example
///
/// A provider that answers every request with the same text. One for a model API sends
/// each piece of the answer as a [`StreamEvent::Delta`] and ends with [`end`](fn@end),
/// which also turns a failure or a cancellation into the final event.
///
/// ```
/// use tokio_util::sync::CancellationToken;
/// use zx_ai::provider::{event_channel, send_event};
/// use zx_ai::{AssistantMessage, ContentBlock, EventReceiver, Provider, Request, StopReason, StreamEvent};
///
/// struct Canned(String);
///
/// impl Provider for Canned {
///     fn name(&self) -> &str {
///         "canned"
///     }
///
///     fn stream(&self, request: Request, _cancel: CancellationToken) -> EventReceiver {
///         let (mut tx, rx) = event_channel();
///         let content = vec![ContentBlock::Text { text: self.0.clone() }];
///         let answer = AssistantMessage::new(self.name(), &request.model, StopReason::Stop, content);
///         // Return at once; the events are sent from a task of their own.
///         tokio::spawn(async move {
///             // A consumer that went away needs no answer.
///             let _ = send_event(&mut tx, StreamEvent::End(Box::new(answer))).await;
///         });
///         rx
///     }
/// }
///
/// // An agent asks it: `AgentConfig::new(Arc::new(Canned("hello".into())), "model-id")`.
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// #     use futures::StreamExt;
/// #     let request = Request::new("model-id", vec![zx_ai::Message::user("hi")]);
/// #     let events: Vec<StreamEvent> = Canned("hello".into()).stream(request, CancellationToken::new()).collect().await;
/// #     assert!(matches!(events.as_slice(), [StreamEvent::End(answer)] if answer.text() == "hello"));
/// # }
/// ```
pub trait Provider: Send + Sync {
    /// Name recorded on assistant messages and with every request. Not blank: a session
    /// records no request under a blank name, so the kernel refuses a provider without one.
    fn name(&self) -> &str;
    /// The options this provider converts requests to its wire format by, recorded with every
    /// request (`providerOptions`) so that the request audit can rebuild the body. Never
    /// authentication, headers or credentials. Null leaves custom wire conversion opaque;
    /// the session still records the complete provider-neutral Request.
    fn provider_options(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// Start one request and return its event stream.
    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver;
}

/// Send with backpressure, for providers. Fails with [`Failure::Closed`] once the consumer
/// has closed, all that a failed send says; the producer must stop.
pub async fn send_event(tx: &mut EventSender, event: StreamEvent) -> Result<(), Failure> {
    tx.send(event).await.map_err(|_| Failure::Closed)
}
