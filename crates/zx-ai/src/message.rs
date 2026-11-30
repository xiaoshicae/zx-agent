//! The messages of a conversation and their parts, and the clock of their timestamps (pi:
//! packages/ai/src/types.ts).

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zx_util::text::prefix_noted;

use crate::error::ProviderError;
use crate::system_prompt::SystemMessage;
use crate::usage::Usage;

/// The most of an invalid argument text that its error keeps: enough for the model to see
/// what it sent, bounded so the session and the next request do not grow with it.
const MAX_RECEIVED_ARGUMENTS: usize = 2048;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    // The only failure is a system clock set before 1970; a zero timestamp is harmless then.
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, duration_ms)
}

/// Whole milliseconds of `duration`.
pub fn duration_ms(duration: Duration) -> u64 {
    // u64 milliseconds cover about 584 million years; anything past them saturates.
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Why a response ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    /// The model finished its answer.
    Stop,
    /// Output hit the token limit; tool-call arguments may be truncated.
    Length,
    /// The model asked for tool calls.
    ToolUse,
    /// The request failed. `error_message` says why.
    Error,
    /// The request was cancelled. Content generated so far is kept.
    Aborted,
}

impl StopReason {
    /// The reason as JSON names it, such as `toolUse`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolUse => "toolUse",
            Self::Error => "error",
            Self::Aborted => "aborted",
        }
    }
}

/// One block of assistant output, in the order the model produced it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        /// What the provider needs to send the block back. For OpenAI-compatible servers, the
        /// response field the text arrived in, such as `reasoning_content`; for the Anthropic
        /// Messages API, the block's signature, or `redacted:` and the encrypted data of a
        /// block the API redacted (pi: `ThinkingContent.thinkingSignature`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall(ToolCall),
}

/// A tool call the model asked for: the `toolCall` block of an assistant message, whose JSON
/// holds these fields beside the block's `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// The call's ID, which its result names.
    pub id: String,
    /// The tool's name, as the request declared it.
    pub name: String,
    /// The arguments as the model wrote them, a JSON object for a well-formed call; an empty
    /// object when `arguments_error` is set.
    pub arguments: Value,
    /// Set when the streamed arguments were not valid JSON (pi: `ToolCall.argumentsError`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

impl ToolCall {
    /// The call `id` to the tool `name` whose arguments streamed as the JSON text `raw`, for
    /// providers: no text is an empty object, and text that does not parse is an empty object
    /// with an `arguments_error` the model reads, quoting what it sent.
    pub fn streamed(id: String, name: String, raw: &str) -> Self {
        let (arguments, arguments_error) = if raw.trim().is_empty() {
            (json!({}), None)
        } else {
            match serde_json::from_str::<Value>(raw) {
                Ok(value) => (value, None),
                Err(error) => {
                    let received = prefix_noted(raw, MAX_RECEIVED_ARGUMENTS, |_, _| "...".to_string());
                    let error = format!("arguments are not valid JSON: {error}\n\nReceived arguments:\n{received}");
                    (json!({}), Some(error))
                }
            }
        };
        Self {
            id,
            name,
            arguments,
            arguments_error,
        }
    }
}

/// A model response, complete or failed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<ContentBlock>,
    /// The provider that answered, by its [`Provider::name`](crate::Provider::name).
    pub provider: String,
    /// The model the request asked for; the one the server reports is `response_model`.
    /// Providers send back the reasoning of an answer only to its provider and model.
    pub model: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// Why the response failed or was cancelled, for people; absent for an answer that
    /// finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// What kind of failure ended the request, as its provider reports it. Absent for a
    /// response that did not fail, for a cancelled one, and for a failure its provider did
    /// not classify, which the kernel does not try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error: Option<ProviderError>,
    /// When the request started, in milliseconds since the Unix epoch, as are the timestamps
    /// of every message ([`now_ms`]).
    pub timestamp: u64,
    /// How long the request took, from its start, the API key included, to the end of the
    /// response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The ID the server gave the response (pi: `responseId`), when it sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// The model the server reports having used, when it names one other than `model` (pi:
    /// `responseModel`), such as a dated version of an alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// What the API changed in the request before the model read it, as the API reports it
    /// (pi: the `anthropic_input_transformations` diagnostic), such as earlier thinking it
    /// dropped. Empty when it reported nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_transformations: Vec<InputTransformation>,
}

/// One change an API made to a request before the model read it, in the API's words, such as
/// `{"type": "thinking_dropped", "path": "messages.1.content.0", "reason":
/// "prefix_binding_mismatch"}` from the Anthropic Messages API. Values this crate does not
/// know are kept as sent: an API adds new ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTransformation {
    /// What the API did, such as `thinking_dropped`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Where in the request as the API received it, such as `messages.1.content.0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Why, such as `prefix_binding_mismatch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AssistantMessage {
    /// An answer of `model`, through `provider`, that stopped for `stop_reason` with
    /// `content`: no error, and no usage or timing yet.
    pub fn new(provider: &str, model: &str, stop_reason: StopReason, content: Vec<ContentBlock>) -> Self {
        Self {
            content,
            provider: provider.to_string(),
            model: model.to_string(),
            usage: Usage::default(),
            stop_reason,
            error_message: None,
            provider_error: None,
            timestamp: now_ms(),
            duration_ms: None,
            response_id: None,
            response_model: None,
            input_transformations: Vec::new(),
        }
    }

    /// A message for a request that failed before or during generation.
    pub fn failure(provider: &str, model: &str, stop_reason: StopReason, error: impl Into<String>) -> Self {
        Self {
            error_message: Some(error.into()),
            ..Self::new(provider, model, stop_reason, Vec::new())
        }
    }

    /// Whether the answer finished and reported the tokens of its request, which then measure
    /// the context it was sent.
    pub fn reports_usage(&self) -> bool {
        self.usage.total_tokens > 0 && !matches!(self.stop_reason, StopReason::Error | StopReason::Aborted)
    }

    /// Why a failed response failed: its `error_message`, or one default text for a failed
    /// response that carries none, so that every report of a failure names a reason.
    pub fn failure_reason(&self) -> &str {
        self.error_message
            .as_deref()
            .unwrap_or("the request failed without an error message")
    }

    /// Concatenated text blocks.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Tool calls in the order the model issued them.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
    }
}

/// An image given to the model (pi: `ImageContent`): the bytes of a PNG, JPEG, GIF or WebP
/// file, in standard base64, and their media type. Whoever takes an image in fits it to the
/// limits of the model APIs first (`zx_agent::builtin::images`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    /// The media type, such as `image/png`.
    pub mime_type: String,
    /// The bytes, in standard base64 with padding.
    pub data: String,
}

/// The result of one tool call, sent back to the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    /// The ID of the call this answers.
    pub tool_call_id: String,
    pub tool_name: String,
    /// The text the model reads.
    pub content: String,
    /// Images the tool returned (pi: the image blocks of a result's `content`), which the
    /// model sees after the text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// Whether the call failed, so that `content` says why.
    pub is_error: bool,
    /// When the result was recorded, in milliseconds since the Unix epoch.
    pub timestamp: u64,
    /// How long `execute()` took; absent when the tool did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Structured data for frontends and logs (pi: `details`). Recorded with the result but
    /// never sent to the model: providers send `content` only, and summary requests and
    /// context sizes leave it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// What the tool spent on work of its own, such as a model it asked (pi: a result's
    /// `usage`). Recorded with the result and never sent to the model, like `details`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// Whether user text starts a new answer, continues the preceding answer, or is a context
/// summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserMessageKind {
    /// What the person or the host asks.
    #[default]
    Prompt,
    /// A request to continue the answer that the output limit cut off.
    ContinueAnswer,
    /// Built by the session from a compaction record in place of the summarized messages.
    /// It is not a stored message, so context edits cannot target it; editing one of its
    /// sources invalidates the summary instead.
    Summary,
    /// Built by the session from a `custom_message` record that an extension appended (pi:
    /// a `custom` message, which the model sees as a user message). Context edits target the
    /// record.
    Custom,
}

/// Text for the model to answer (pi: `UserMessage`), with the images sent with it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: String,
    /// Images sent with the text (pi: the image blocks of a user message's `content`), which
    /// the model sees before the text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// When the message was recorded, in milliseconds since the Unix epoch.
    pub timestamp: u64,
    /// What the text is; a prompt, the default, is written without its `kind`.
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub kind: UserMessageKind,
}

/// A transcript message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    System(SystemMessage),
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
}

impl Message {
    /// A user message stamped with the current time.
    pub fn user(text: impl Into<String>) -> Self {
        Self::user_with_images(text, Vec::new())
    }

    /// A user message of `text` and `images`, stamped with the current time.
    pub fn user_with_images(text: impl Into<String>, images: Vec<Image>) -> Self {
        Self::User(UserMessage {
            content: text.into(),
            images,
            timestamp: now_ms(),
            kind: UserMessageKind::Prompt,
        })
    }

    /// A request to continue the same answer, independent of the prompt's wording.
    pub fn continuation(text: impl Into<String>) -> Self {
        Self::User(UserMessage {
            content: text.into(),
            images: Vec::new(),
            timestamp: now_ms(),
            kind: UserMessageKind::ContinueAnswer,
        })
    }

    /// Who the message is from: its `role`, as the session file writes it.
    pub fn role(&self) -> Role {
        match self {
            Self::System(_) => Role::System,
            Self::User(_) => Role::User,
            Self::Assistant(_) => Role::Assistant,
            Self::ToolResult(_) => Role::ToolResult,
        }
    }

    /// Which kind of user message this is; `None` for a message of another role.
    pub fn user_kind(&self) -> Option<UserMessageKind> {
        match self {
            Self::User(user) => Some(user.kind),
            Self::System(_) | Self::Assistant(_) | Self::ToolResult(_) => None,
        }
    }
}

/// Who a [`Message`] is from, serialized as its `role`: `system`, `user`, `assistant` or
/// `toolResult`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    System,
    User,
    Assistant,
    ToolResult,
}

#[cfg(test)]
mod tests;
