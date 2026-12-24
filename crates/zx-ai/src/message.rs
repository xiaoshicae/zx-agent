//! 对话中的消息及其组成部分（pi: packages/ai/src/types.ts）。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zx_util::text::prefix_noted;
use zx_util::time::now_ms;

use crate::error::ProviderError;
use crate::usage::Usage;

/// 无效参数文本在其错误里最多保留多少：足以让模型看到自己发了什么，又有上限，
/// 使会话与下一次请求不随之增长。
const MAX_RECEIVED_ARGUMENT_BYTES: usize = 2048;

/// 响应结束的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    /// 模型完成了回答。
    Stop,
    /// 输出达到 token 上限；工具调用的参数可能被截断。
    Length,
    /// 模型请求了工具调用。
    ToolUse,
    /// 请求失败。原因见 `error_message`。
    Error,
    /// 请求被取消。已生成的内容保留。
    Aborted,
}

impl StopReason {
    /// 原因在 JSON 中的名字，例如 `toolUse`。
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

/// assistant 输出的一个块，按模型生成的顺序排列。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        /// provider 把这个块发回时需要的信息。对于 OpenAI 兼容的服务端，是文字所在的响应字段，例如
        /// `reasoning_content`；对于 Anthropic Messages API，是块的签名，或者对 API 脱敏过的块，是
        /// `redacted:` 加上加密的数据（pi: `ThinkingContent.thinkingSignature`）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    ToolCall(ToolCall),
}

/// 模型请求的一个工具调用：assistant 消息中的 `toolCall` 块，其 JSON 在块的 `type`
/// 旁边存放这些字段。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCall {
    /// 调用的 ID，结果用它指明所对应的调用。
    pub id: String,
    /// 工具名，与请求里声明的一致。
    pub name: String,
    /// 模型写出的参数，格式正确的调用是一个 JSON 对象；设置了 `arguments_error` 时为空对象。
    pub arguments: Value,
    /// 流式发来的参数不是有效 JSON 时设置（pi: `ToolCall.argumentsError`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_error: Option<String>,
}

impl ToolCall {
    /// 供 provider 使用：对工具 `name` 的调用 `id`，其参数以 JSON 文本 `raw` 流式发来。
    /// 没有文本时为空对象；文本无法解析时为空对象，并带上供模型阅读的 `arguments_error`，
    /// 其中引用模型发送的内容。
    pub fn streamed(id: String, name: String, raw: &str) -> Self {
        let (arguments, arguments_error) = if raw.trim().is_empty() {
            (json!({}), None)
        } else {
            match serde_json::from_str::<Value>(raw) {
                Ok(value) => (value, None),
                Err(error) => {
                    let received = prefix_noted(raw, MAX_RECEIVED_ARGUMENT_BYTES, |_, _| "...".to_string());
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

/// 一次模型响应，完整的或失败的。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantMessage {
    pub content: Vec<ContentBlock>,
    /// 作答的 provider，以它的 [`Provider::name`](crate::Provider::name) 表示。
    pub provider: String,
    /// 请求所要的模型；服务端报告的模型是 `response_model`。provider 只把回答的推理发回给原来的
    /// provider 与模型。
    pub model: String,
    pub usage: Usage,
    pub stop_reason: StopReason,
    /// 响应失败或被取消的原因，给人看；完成的回答没有这一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// 结束请求的失败属于哪一种，由它的 provider 报告。没有失败的响应、被取消的响应以及 provider
    /// 没有归类的失败都没有这一项；没有归类的失败内核不重试。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_error: Option<ProviderError>,
    /// 请求开始的时间，自 Unix 纪元以来的毫秒数，所有消息的时间戳都是如此。
    pub timestamp: u64,
    /// 请求用了多久：从开始（包括取 API key）到响应结束。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 服务端给响应的 ID（pi: `responseId`），服务端发来时才有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_id: Option<String>,
    /// 服务端报告实际使用的模型，名字与 `model` 不同时才有（pi: `responseModel`），
    /// 例如某个别名带日期的版本。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// API 在模型读到请求之前对请求做了哪些改动，由 API 报告（pi: `anthropic_input_transformations`
    /// 诊断），例如丢弃了之前的 thinking。API 什么也没报告时为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_transformations: Vec<InputTransformation>,
}

/// API 在模型读到请求之前对请求做的一处改动，用 API 自己的说法表示，例如 Anthropic Messages API
/// 返回的
/// `{"type": "thinking_dropped", "path": "messages.1.content.0", "reason": "prefix_binding_mismatch"}`。
/// 本 crate 不认识的值按原样保留：API 会新增取值。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputTransformation {
    /// API 做了什么，例如 `thinking_dropped`。
    #[serde(rename = "type")]
    pub kind: String,
    /// 改动在 API 收到的请求中的位置，例如 `messages.1.content.0`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 原因，例如 `prefix_binding_mismatch`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl AssistantMessage {
    /// `model` 经 `provider` 给出的回答，因 `stop_reason` 停止，内容为 `content`：没有错误，
    /// 也还没有用量与耗时。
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

    /// 请求在生成前或生成中失败时的消息。
    pub fn failure(provider: &str, model: &str, stop_reason: StopReason, error_message: impl Into<String>) -> Self {
        Self {
            error_message: Some(error_message.into()),
            ..Self::new(provider, model, stop_reason, Vec::new())
        }
    }

    /// 回答是否已完成并报告了请求的 token 数；报告了的话，这些 token 数就是发给它的上下文的大小。
    pub fn reports_usage(&self) -> bool {
        self.usage.total_tokens > 0 && !matches!(self.stop_reason, StopReason::Error | StopReason::Aborted)
    }

    /// 失败的响应为什么失败：它的 `error_message`；没有带的话用一段默认文字，
    /// 使每份失败报告都写明原因。
    pub fn failure_reason(&self) -> &str {
        self.error_message
            .as_deref()
            .unwrap_or("the request failed without an error message")
    }

    /// 拼接起来的文本块。
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// 按模型发出顺序排列的工具调用。
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.content.iter().filter_map(|block| match block {
            ContentBlock::ToolCall(call) => Some(call),
            _ => None,
        })
    }
}

/// 交给模型的一张图片（pi: `ImageContent`）：PNG、JPEG、GIF 或 WebP 文件的字节，以标准 base64
/// 编码，以及其媒体类型。接收图片的一方先让它符合各模型 API 的限制（`zx_app::builtin::images`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Image {
    /// 媒体类型，例如 `image/png`。
    pub mime_type: String,
    /// 字节，以带填充的标准 base64 编码。
    pub data: String,
}

/// 一个工具调用的结果，发回给模型。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolResultMessage {
    /// 所回应的调用的 ID。
    pub tool_call_id: String,
    pub tool_name: String,
    /// 模型读到的文字。
    pub content: String,
    /// 工具返回的图片（pi: 结果 `content` 中的图片块），模型在文字之后看到。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// 调用是否失败；失败时 `content` 说明原因。
    pub is_error: bool,
    /// 结果被记录的时间，自 Unix 纪元以来的毫秒数。
    pub timestamp: u64,
    /// `execute()` 用了多久；工具没有运行时没有这一项。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// 给前端与日志的结构化数据（pi: `details`）。随结果记录，但从不发给模型：provider 只发送
    /// `content`，摘要请求与上下文大小的计算也不含它。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// 工具在自身工作上的花费，例如它询问的模型（pi: 结果的 `usage`）。与 `details`
    /// 一样随结果记录，从不发给模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

/// 记录在对话中的一次系统提示词改动（pi: `SystemMessage`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMessage {
    /// 这条消息设置或删除的段落；第一条 system 消息设置全部段落。
    pub sections: Vec<SectionChange>,
    /// 改动被记录的时间，自 Unix 纪元以来的毫秒数。
    pub timestamp: u64,
}

/// 对系统提示词一个段落的改动（pi: `SystemMessage.sections` 中的一项）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SectionChange {
    /// 段落的名字，例如 [`PREAMBLE`](crate::PREAMBLE)。
    pub name: String,
    /// 新内容；`None` 表示删除该段落。
    pub content: Option<String>,
}

/// 用户文字是开始一个新回答、接续前一个回答，还是上下文摘要。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UserMessageKind {
    /// 人或宿主的请求。
    #[default]
    Prompt,
    /// 请求接着写被输出上限截断的回答。
    ContinueAnswer,
    /// 由会话根据摘要记录构建，代替被摘要的消息。它不是存储的消息，所以上下文修正不能以它为目标；
    /// 修正它的某条来源会使摘要失效。
    Summary,
    /// 由会话根据扩展追加的 `custom_message` 记录构建（pi: `custom` 消息，模型把它当作用户消息）。
    /// 上下文修正以该记录为目标。
    Custom,
}

/// 要模型回答的文字（pi: `UserMessage`），以及随之发送的图片。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserMessage {
    pub content: String,
    /// 随文字发送的图片（pi: 用户消息 `content` 中的图片块），模型在文字之前看到。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
    /// 消息被记录的时间，自 Unix 纪元以来的毫秒数。
    pub timestamp: u64,
    /// 这段文字是什么；默认的提示词写出时不带 `kind`。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub kind: UserMessageKind,
}

/// 会话记录中的一条消息。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "camelCase")]
pub enum Message {
    System(SystemMessage),
    User(UserMessage),
    Assistant(AssistantMessage),
    ToolResult(ToolResultMessage),
}

impl Message {
    /// 打上当前时间的用户消息。
    pub fn user(text: impl Into<String>) -> Self {
        Self::user_with_images(text, Vec::new())
    }

    /// 由 `text` 与 `images` 组成、打上当前时间的用户消息。
    pub fn user_with_images(text: impl Into<String>, images: Vec<Image>) -> Self {
        Self::User(UserMessage {
            content: text.into(),
            images,
            timestamp: now_ms(),
            kind: UserMessageKind::Prompt,
        })
    }

    /// 请求接着写同一个回答，与提示词的措辞无关。
    pub fn continuation(text: impl Into<String>) -> Self {
        Self::User(UserMessage {
            content: text.into(),
            images: Vec::new(),
            timestamp: now_ms(),
            kind: UserMessageKind::ContinueAnswer,
        })
    }

    /// 消息来自谁：它的 `role`，与会话文件中写的一致。
    pub fn role(&self) -> Role {
        match self {
            Self::System(_) => Role::System,
            Self::User(_) => Role::User,
            Self::Assistant(_) => Role::Assistant,
            Self::ToolResult(_) => Role::ToolResult,
        }
    }

    /// 这是哪一种用户消息；其他角色的消息为 `None`。
    pub fn user_kind(&self) -> Option<UserMessageKind> {
        match self {
            Self::User(user) => Some(user.kind),
            Self::System(_) | Self::Assistant(_) | Self::ToolResult(_) => None,
        }
    }
}

/// [`Message`] 来自谁，序列化为它的 `role`：`system`、`user`、`assistant` 或 `toolResult`。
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
