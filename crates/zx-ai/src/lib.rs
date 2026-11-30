//! Model layer: message types, the streaming event protocol and the provider contract (pi:
//! packages/ai).
//!
//! Every crate of the zx-agent workspace builds on this one except `zx-util`, which is below
//! it and holds the helpers every layer shares, such as the lock and text bounds. The
//! `zx-agent` crate re-exports it as `zx_agent::ai`. Providers live in crates of their own,
//! such as `zx-ai-openai`, so that a host does not compile an HTTP client it does not use.
//!
//! The types are at the crate root, from these modules:
//! - `message`: the messages of a conversation and their parts, and the clock of their
//!   timestamps
//! - `usage`: token counts of responses, and their cost
//! - `model`: what the host knows about a model: how much its context holds, its prices
//!   and whether it takes images
//! - `request`: a model request, the tools it declares and how hard the model reasons
//! - `stream`: the events of a streamed response
//! - `error`: how a provider reports a failed request ([`ProviderError`])
//! - `system_prompt`: the system prompt as named sections, recorded in the conversation
//! - `proxy`: how a provider's and the program's other connections reach the network
//!   ([`Proxy`])
//!
//! and the modules a reader names by path:
//! - [`provider`]: the provider contract ([`Provider`]) and the API key a provider
//!   authenticates with ([`ApiKey`]), both also at the root, and what implementing a provider
//!   takes: the channel of a response's events, the end of a stream, and what to send a model
//!   API in place of what a message lacks
//! - [`retry`]: whether to try a failed request again, and how long to wait
//! - `faux`: the scripted provider of tests, compiled only for this crate's tests and with
//!   the feature `testing`, which the tests of the crates built on this one turn on

mod error;
#[cfg(any(test, feature = "testing"))]
pub mod faux;
mod message;
mod model;
pub mod provider;
mod proxy;
mod request;
pub mod retry;
mod stream;
mod system_prompt;
mod usage;

pub use self::error::{ProviderError, ProviderErrorKind};
pub use self::message::{
    AssistantMessage, ContentBlock, Image, InputTransformation, Message, Role, StopReason, ToolCall, ToolResultMessage,
    UserMessage, UserMessageKind, duration_ms, now_ms,
};
pub use self::model::{ModelCost, ModelMeta};
pub use self::provider::{ApiKey, ApiKeySource, EventReceiver, Provider};
pub use self::proxy::{Proxies, Proxy};
pub use self::request::{Reasoning, Request, ToolDef};
pub use self::stream::{Delta, StreamEvent};
pub use self::system_prompt::{PREAMBLE, SectionChange, SystemMessage, SystemPrompt};
pub use self::usage::Usage;
