//! How a provider reports a failed request: the kind of failure, from which the kernel
//! decides what to do next, and what the server said.

use serde::{Deserialize, Serialize};

/// Why a model request failed, as its provider reports it: the kind of failure, from which
/// alone the kernel decides what to do next, and what the server said, kept for the record.
/// The text for people is the message's `error_message`. Absent fields are left out of the
/// JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderError {
    /// What kind of failure it was: what the kernel decides from.
    pub kind: ProviderErrorKind,
    /// The HTTP status of the response, when the server answered with an error status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// The server's error code as it sent it, or the reason it gave for ending a response
    /// with something other than an answer, such as `content_filter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// How long the server asked the client to wait before trying again, in milliseconds,
    /// whatever form the provider read it in, such as a `Retry-After` header in seconds or as
    /// a date. A retry waits at least this long, up to the retry policy's longest delay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl From<ProviderErrorKind> for ProviderError {
    /// A failure of `kind` that the server said nothing more about.
    fn from(kind: ProviderErrorKind) -> Self {
        Self {
            kind,
            status: None,
            code: None,
            retry_after_ms: None,
        }
    }
}

/// What kind of failure ended a model request. The kinds name situations, not services: a
/// provider maps what its service reports (statuses, error codes, wording) to them, and the
/// kernel decides from the kind alone whether to try the request again
/// ([`is_retryable`](crate::retry::is_retryable)) or to compact the context
/// ([`is_context_overflow`](crate::retry::is_context_overflow)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// The service limits how often it is asked: an HTTP 429 or a rate limit error.
    RateLimited,
    /// The service is overloaded, failing or otherwise unavailable for now: an HTTP 5xx or an
    /// error that says so.
    Unavailable,
    /// The connection failed, or broke off before the response ended, as does a stream that
    /// ends without saying how the answer ended.
    Transport,
    /// The service did not answer, or stopped sending, within the time allowed, or says that
    /// it timed out itself: an HTTP 408 or an error that says so.
    Timeout,
    /// The request does not fit the model's context window: sending it again fails again,
    /// a smaller context may succeed.
    ContextOverflow,
    /// The service refused the client's credentials, permissions or quota, which someone has
    /// to fix before a request can succeed.
    AccessDenied,
    /// No API key could be sent: the host's key source failed, or the key cannot be a header
    /// value. No request was sent.
    #[serde(rename = "api_key")]
    ApiKeyUnusable,
    /// The service ended the response with a reason of its own instead of an answer, such as
    /// a content filter; the error's `code` holds the reason.
    Refused,
    /// The response broke the protocol: data that cannot be read, or a whole answer where a
    /// stream was asked for.
    Protocol,
    /// The response exceeded a byte limit of the provider's settings.
    #[serde(rename = "resource_limit")]
    ResponseTooLarge,
    /// Any other failure, such as a request the service rejected as invalid.
    Other,
}
