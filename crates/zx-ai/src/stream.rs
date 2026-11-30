//! The events of a streamed response (pi: `AssistantMessageEvent`).

use serde::Serialize;

use crate::message::AssistantMessage;

/// Incremental output while a response streams. Events carry it as JSON for their readers;
/// nothing here reads one back.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Delta {
    /// More text of the answer.
    Text { text: String },
    /// More of the reasoning the model shows.
    Thinking { text: String },
    /// A tool call begins: its ID and the tool's name.
    ToolCallStart { id: String, name: String },
    /// More of a call's arguments, a piece of their JSON text.
    ToolCallArgs {
        /// The `id` of the `ToolCallStart` these arguments belong to.
        id: String,
        text: String,
    },
}

/// Event protocol of one streamed response (pi: `AssistantMessageEvent`, whose `done` and
/// `error` are one event here).
///
/// A stream ends with exactly one `End`.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    /// The server accepted the request. Missing when the request fails before that.
    Start,
    /// The next piece of the answer.
    Delta(Delta),
    /// The response, whatever ended it: its `stop_reason` says whether the answer finished,
    /// failed or was cancelled. Boxed, so that each delta, one per piece of output, does not
    /// take the size of a whole message.
    End(Box<AssistantMessage>),
}
