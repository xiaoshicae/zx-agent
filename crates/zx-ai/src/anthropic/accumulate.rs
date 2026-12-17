//! 由流式响应的事件构建的消息，以及随到随转发的增量（pi: anthropic-messages.ts）。

use std::collections::HashMap;

use serde_json::Value;
use zx_util::time::now_ms;

use crate::anthropic::failure::provider_failure;
use crate::anthropic::request::REDACTED;
use crate::provider::{Answer, Failure};
use crate::{
    AssistantMessage, ContentBlock, Delta, InputTransformation, ProviderError, ProviderErrorKind, StopReason, ToolCall,
    Usage,
};

/// 回答中正在流式到达的一个块。
enum Block {
    Text(String),
    Thinking {
        text: String,
        signature: String,
    },
    /// API 脱敏过的 thinking 块：它的加密数据，按收到时原样发回。
    Redacted(String),
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
}

/// 到目前为止的事件所组成的回答。
pub(crate) struct Accumulator {
    provider: String,
    model: String,
    timestamp: u64,
    blocks: Vec<Block>,
    /// 响应开启的每个块在 `blocks` 中的位置，按 API 给它的 index 索引。本 provider
    /// 不保留的那类块（例如服务端工具的块）没有位置。
    positions: HashMap<u64, usize>,
    usage: Usage,
    /// 缓存之外的提示词 token，API 把它们与读自缓存的分开计数。
    fresh_input: u64,
    /// 响应的 `stop_reason` 及其 `stop_details`。
    stop: Option<(String, Value)>,
    response_id: Option<String>,
    response_model: Option<String>,
    /// API 对请求做了哪些改动，以最后一个列出它们的事件为准。
    input_transformations: Vec<InputTransformation>,
}

impl Accumulator {
    /// `model` 经 `provider` 对现在开始的请求给出的回答。
    pub(crate) fn new(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.to_string(),
            model: model.to_string(),
            timestamp: now_ms(),
            blocks: Vec::new(),
            positions: HashMap::new(),
            usage: Usage::default(),
            fresh_input: 0,
            stop: None,
            response_id: None,
            response_model: None,
            input_transformations: Vec::new(),
        }
    }

    /// 应用流中的一个事件，返回要转发的增量。`error` 事件使响应失败；API 后来新增类型的事件跳过。
    pub(crate) fn apply(&mut self, event: &Value) -> Result<Vec<Delta>, Failure> {
        let mut deltas = Vec::new();
        match event["type"].as_str() {
            Some("message_start") => self.start(&event["message"]),
            Some("content_block_start") => self.open(event, &mut deltas),
            Some("content_block_delta") => self.extend(event, &mut deltas),
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop = Some((reason.to_string(), event["delta"]["stop_details"].clone()));
                }
                self.apply_usage(&event["usage"]);
                self.apply_transformations(&event["input_transformations"]);
            }
            Some("error") => return Err(provider_failure(&event["error"])),
            // `content_block_stop`、`message_stop` 与 `ping` 在这里不改变任何东西。
            _ => {}
        }
        Ok(deltas)
    }

    fn start(&mut self, message: &Value) {
        self.response_id = message["id"].as_str().filter(|id| !id.is_empty()).map(str::to_string);
        self.response_model = message["model"]
            .as_str()
            .filter(|model| !model.is_empty() && *model != self.model)
            .map(str::to_string);
        self.apply_usage(&message["usage"]);
        self.apply_transformations(&message["input_transformations"]);
    }

    /// 读取 `listed` 报告的对请求的改动。API 在开头列出它们；响应期间回退到另一个模型后，
    /// 会在最后一个 `message_delta` 中再列一次，这份列表替换第一份；不是列表的值不改变任何东西。
    /// 没有 `type` 的条目说明不了什么，跳过。
    fn apply_transformations(&mut self, listed: &Value) {
        let Some(entries) = listed.as_array() else {
            return;
        };
        let text = |entry: &Value, field: &str| entry[field].as_str().map(str::to_string);
        self.input_transformations = entries
            .iter()
            .filter_map(|entry| {
                Some(InputTransformation {
                    kind: text(entry, "type")?,
                    path: text(entry, "path"),
                    reason: text(entry, "reason"),
                })
            })
            .collect();
    }

    fn open(&mut self, event: &Value, deltas: &mut Vec<Delta>) {
        let Some(index) = event["index"].as_u64() else {
            return;
        };
        let block = &event["content_block"];
        let text_of = |field: &str| block[field].as_str().unwrap_or_default().to_string();
        let opened = match block["type"].as_str() {
            Some("text") => {
                let text = text_of("text");
                if !text.is_empty() {
                    deltas.push(Delta::Text { text: text.clone() });
                }
                Block::Text(text)
            }
            Some("thinking") => {
                let text = text_of("thinking");
                if !text.is_empty() {
                    deltas.push(Delta::Thinking { text: text.clone() });
                }
                Block::Thinking {
                    text,
                    signature: text_of("signature"),
                }
            }
            Some("redacted_thinking") => Block::Redacted(text_of("data")),
            Some("tool_use") => {
                let (id, name) = (text_of("id"), text_of("name"));
                deltas.push(Delta::ToolCallStart {
                    id: id.clone(),
                    name: name.clone(),
                });
                Block::Tool {
                    id,
                    name,
                    arguments: String::new(),
                }
            }
            _ => return,
        };
        self.positions.insert(index, self.blocks.len());
        self.blocks.push(opened);
    }

    fn extend(&mut self, event: &Value, deltas: &mut Vec<Delta>) {
        let Some(block) = event["index"]
            .as_u64()
            .and_then(|index| self.positions.get(&index))
            .and_then(|&position| self.blocks.get_mut(position))
        else {
            return;
        };
        let delta = &event["delta"];
        let piece = |field: &str| delta[field].as_str().unwrap_or_default().to_string();
        match (block, delta["type"].as_str()) {
            (Block::Text(text), Some("text_delta")) => {
                let piece = piece("text");
                text.push_str(&piece);
                deltas.push(Delta::Text { text: piece });
            }
            (Block::Thinking { text, .. }, Some("thinking_delta")) => {
                let piece = piece("thinking");
                text.push_str(&piece);
                deltas.push(Delta::Thinking { text: piece });
            }
            (Block::Thinking { signature, .. }, Some("signature_delta")) => signature.push_str(&piece("signature")),
            (Block::Tool { id, arguments, .. }, Some("input_json_delta")) => {
                let piece = piece("partial_json");
                arguments.push_str(&piece);
                deltas.push(Delta::ToolCallArgs {
                    id: id.clone(),
                    text: piece,
                });
            }
            // 引用，以及后来新增种类的增量。
            _ => {}
        }
    }

    /// 读取 usage 对象报告的计数。它省略的计数保持原值：`message_delta` 可能只报告输出。
    fn apply_usage(&mut self, usage: &Value) {
        let count = |key: &str| usage[key].as_u64();
        if let Some(fresh) = count("input_tokens") {
            self.fresh_input = fresh;
        }
        if let Some(read) = count("cache_read_input_tokens") {
            self.usage.cache_read = read;
        }
        if let Some(written) = count("cache_creation_input_tokens") {
            self.usage.cache_write = written;
        }
        if let Some(output) = count("output_tokens") {
            self.usage.output = output;
        }
        if let Some(thinking) = usage["output_tokens_details"]["thinking_tokens"].as_u64() {
            self.usage.reasoning = thinking;
        }
    }

    fn content(&self) -> Vec<ContentBlock> {
        self.blocks
            .iter()
            .map(|block| match block {
                Block::Text(text) => ContentBlock::Text { text: text.clone() },
                Block::Thinking { text, signature } => ContentBlock::Thinking {
                    thinking: text.clone(),
                    signature: (!signature.is_empty()).then(|| signature.clone()),
                },
                Block::Redacted(data) => ContentBlock::Thinking {
                    thinking: String::new(),
                    signature: Some(format!("{REDACTED}{data}")),
                },
                Block::Tool { id, name, arguments } => {
                    ContentBlock::ToolCall(ToolCall::streamed(id.clone(), name.clone(), arguments))
                }
            })
            .collect()
    }
}

impl Answer for Accumulator {
    /// 根据停止原因得出完整的消息。上下文窗口已满时以 [`ProviderErrorKind::ContextOverflow`]
    /// 种类的失败结束，因为对话已经放不下，续写也放不下；拒绝以及本 provider 不认识的原因，以
    /// [`ProviderErrorKind::Refused`] 种类的失败结束；两者都以该原因为错误码。
    /// 流没有停止原因就结束时失败。
    fn finish(&self) -> Result<AssistantMessage, String> {
        let Some((reason, details)) = &self.stop else {
            return Err("stream ended without a stop_reason".to_string());
        };
        let stop_reason = match reason.as_str() {
            "tool_use" => StopReason::ToolUse,
            // 暂停的回合只在使用服务端工具时出现，而本 provider 不声明服务端工具。
            "end_turn" | "stop_sequence" | "pause_turn" => StopReason::Stop,
            "max_tokens" => StopReason::Length,
            other => {
                let (kind, error) = match other {
                    "model_context_window_exceeded" => (
                        ProviderErrorKind::ContextOverflow,
                        "the response filled the model's context window".to_string(),
                    ),
                    "refusal" => (ProviderErrorKind::Refused, refusal(details)),
                    _ => (
                        ProviderErrorKind::Refused,
                        format!("the API ended the response with stop_reason {other:?}"),
                    ),
                };
                let provider_error = ProviderError {
                    code: Some(other.to_string()),
                    ..kind.into()
                };
                return Ok(AssistantMessage {
                    error_message: Some(error),
                    provider_error: Some(provider_error),
                    ..self.message(StopReason::Error)
                });
            }
        };
        Ok(self.message(stop_reason))
    }

    fn message(&self, stop_reason: StopReason) -> AssistantMessage {
        let mut usage = self.usage.clone();
        usage.input = self
            .fresh_input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write);
        usage.total_tokens = usage.input.saturating_add(usage.output);
        AssistantMessage {
            content: self.content(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            usage,
            stop_reason,
            error_message: None,
            provider_error: None,
            timestamp: self.timestamp,
            duration_ms: None,
            response_id: self.response_id.clone(),
            response_model: self.response_model.clone(),
            input_transformations: self.input_transformations.clone(),
        }
    }
}

/// 被拒绝的请求的错误说明了什么：API 给出的类别及其解释。
fn refusal(details: &Value) -> String {
    let mut text = "the model refused the request".to_string();
    if let Some(category) = details["category"].as_str() {
        text.push_str(&format!(" ({category})"));
    }
    if let Some(explanation) = details["explanation"].as_str().filter(|text| !text.is_empty()) {
        text.push_str(&format!(": {explanation}"));
    }
    text
}

#[cfg(test)]
mod tests;
