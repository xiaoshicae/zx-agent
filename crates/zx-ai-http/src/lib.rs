//! What the HTTP providers of the model layer share: the checks of their settings, the posting
//! of a request, the reading of the event stream it answers with, and the failures of each,
//! as every such provider sees them. What a protocol writes and what kind of failure a server's
//! status, error code or wording is stay with each provider (`zx-ai-openai`,
//! `zx-ai-anthropic`). The program's other HTTP clients send through proxies as these do
//! ([`client`]). Not part of the zx-agent API.
//!
//! - [`settings`]: the checks of where requests go, the headers they carry and the limits of
//!   their responses
//! - [`request`]: the API key asked for before each request, and the wait for the response
//! - [`stream`]: the data of each event of a response, read within the limits
//! - [`failure`]: what a failed response says besides its status, and the failures of a
//!   connection and of a server that does not stream
//! - `sse`: the parser of Server-Sent Events that [`stream`] reads with
//! - [`client`]: the client of a provider, and the proxies a client sends through, checked,
//!   for the providers and the program's other HTTP clients

pub mod client;
pub mod failure;
pub mod request;
pub mod settings;
mod sse;
pub mod stream;

pub use self::sse::DEFAULT_MAX_SSE_EVENT_BYTES;

/// Default maximum raw bytes of the event stream of one request, reasoning included.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
