//! 由流式响应的事件构建的消息，以及随到随转发的增量（pi: anthropic-messages.ts）。

use serde_json::Value;

use crate::anthropic::request::REDACTED;
use crate::provider::Failure;
use crate::{
    AssistantMessage, ContentBlock, Delta, InputTransformation, ProviderError, ProviderErrorKind, StopReason, ToolCall,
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
    /// 内容之外已知的部分。
    answer: AssistantMessage,
    /// 响应开启的块与 API 给它们的 index，按开启的顺序。本 provider 不保留的那类块
    /// （例如服务端工具的块）不在其中。
    blocks: Vec<(u64, Block)>,
    /// 缓存之外的提示词 token，API 把它们与读自缓存的分开计数。
    fresh_input: u64,
    /// 响应的 `stop_reason` 及其 `stop_details`。
    stop: Option<(String, Value)>,
}

impl Accumulator {
    /// `model` 经 `provider` 对现在开始的请求给出的回答。
    pub(crate) fn new(provider: &str, model: &str) -> Self {
        Self {
            answer: AssistantMessage::new(provider, model, StopReason::Stop, Vec::new()),
            blocks: Vec::new(),
            fresh_input: 0,
            stop: None,
        }
    }

    /// 应用流中的一个事件，返回要转发的增量。`error` 事件由调用方识别；API 后来新增类型的事件跳过。
    pub(crate) fn apply(&mut self, event: &Value) -> Option<Delta> {
        match event["type"].as_str()? {
            "message_start" => self.start(&event["message"]),
            "content_block_start" => return self.open(event),
            "content_block_delta" => return self.extend(event),
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"]
                    .as_str()
                    .filter(|reason| !reason.is_empty())
                {
                    self.stop = Some((reason.to_string(), event["delta"]["stop_details"].clone()));
                }
                self.apply_usage(&event["usage"]);
                self.apply_transformations(&event["input_transformations"]);
            }
            // `content_block_stop`、`message_stop` 与 `ping` 在这里不改变任何东西。
            _ => {}
        }
        None
    }

    fn start(&mut self, message: &Value) {
        let named = |field: &str| message[field].as_str().filter(|text| !text.is_empty());
        self.answer.response_id = named("id").map(str::to_string);
        self.answer.response_model = named("model")
            .filter(|model| *model != self.answer.model)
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
        self.answer.input_transformations = entries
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

    fn open(&mut self, event: &Value) -> Option<Delta> {
        let index = event["index"].as_u64()?;
        let block = &event["content_block"];
        let text_of = |field: &str| block[field].as_str().unwrap_or_default().to_string();
        let opened = match block["type"].as_str()? {
            "text" => Block::Text(text_of("text")),
            "thinking" => Block::Thinking {
                text: text_of("thinking"),
                signature: text_of("signature"),
            },
            "redacted_thinking" => Block::Redacted(text_of("data")),
            "tool_use" => Block::Tool {
                id: text_of("id"),
                name: text_of("name"),
                arguments: String::new(),
            },
            _ => return None,
        };
        let delta = match &opened {
            Block::Text(text) if !text.is_empty() => Some(Delta::Text { text: text.clone() }),
            Block::Thinking { text, .. } if !text.is_empty() => Some(Delta::Thinking { text: text.clone() }),
            Block::Tool { id, name, .. } => Some(Delta::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
            }),
            Block::Text(_) | Block::Thinking { .. } | Block::Redacted(_) => None,
        };
        self.blocks.push((index, opened));
        delta
    }

    fn extend(&mut self, event: &Value) -> Option<Delta> {
        let index = event["index"].as_u64()?;
        let (_, block) = self.blocks.iter_mut().rfind(|(at, _)| *at == index)?;
        let delta = &event["delta"];
        let piece = |field: &str| delta[field].as_str().unwrap_or_default().to_string();
        match (block, delta["type"].as_str()?) {
            (Block::Text(text), "text_delta") => {
                let piece = piece("text");
                text.push_str(&piece);
                Some(Delta::Text { text: piece })
            }
            (Block::Thinking { text, .. }, "thinking_delta") => {
                let piece = piece("thinking");
                text.push_str(&piece);
                Some(Delta::Thinking { text: piece })
            }
            (Block::Thinking { signature, .. }, "signature_delta") => {
                signature.push_str(&piece("signature"));
                None
            }
            (Block::Tool { id, arguments, .. }, "input_json_delta") => {
                let piece = piece("partial_json");
                arguments.push_str(&piece);
                Some(Delta::ToolCallArgs {
                    id: id.clone(),
                    text: piece,
                })
            }
            // 引用，以及后来新增种类的增量。
            _ => None,
        }
    }

    /// 读取 usage 对象报告的计数。它省略的计数保持原值：`message_delta` 可能只报告输出。
    fn apply_usage(&mut self, reported: &Value) {
        let usage = &mut self.answer.usage;
        let read = |count: &mut u64, reported: &Value| *count = reported.as_u64().unwrap_or(*count);
        read(&mut self.fresh_input, &reported["input_tokens"]);
        read(&mut usage.cache_read, &reported["cache_read_input_tokens"]);
        read(&mut usage.cache_write, &reported["cache_creation_input_tokens"]);
        read(&mut usage.output, &reported["output_tokens"]);
        read(
            &mut usage.reasoning,
            &reported["output_tokens_details"]["thinking_tokens"],
        );
        usage.input = self
            .fresh_input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write);
        usage.total_tokens = usage.input_and_output();
    }

    /// 回答停止的原因，或它为什么算失败。上下文窗口已满是 [`ProviderErrorKind::ContextOverflow`]，
    /// 因为对话已经放不下，续写也放不下；拒绝以及本 provider 不认识的原因是
    /// [`ProviderErrorKind::Refused`]；两者都以该原因为错误码。没有停止原因就结束的流是中途断开了，
    /// 例如被网关或代理切断。
    pub(crate) fn outcome(&self) -> Result<StopReason, Failure> {
        let Some((reason, details)) = &self.stop else {
            return Err(Failure::error(
                ProviderErrorKind::Transport,
                "stream ended without a stop_reason",
            ));
        };
        let (kind, error) = match reason.as_str() {
            "tool_use" => return Ok(StopReason::ToolUse),
            // 暂停的回合只在使用服务端工具时出现，而本 provider 不声明服务端工具。
            "end_turn" | "stop_sequence" | "pause_turn" => return Ok(StopReason::Stop),
            "max_tokens" => return Ok(StopReason::Length),
            "model_context_window_exceeded" => (
                ProviderErrorKind::ContextOverflow,
                "the response filled the model's context window".to_string(),
            ),
            "refusal" => (ProviderErrorKind::Refused, refusal(details)),
            other => (
                ProviderErrorKind::Refused,
                format!("the API ended the response with stop_reason {other:?}"),
            ),
        };
        let provider_error = ProviderError {
            code: Some(reason.clone()),
            ..kind.into()
        };
        Err(Failure::error(provider_error, error))
    }

    /// 到目前为止的回答；它怎样结束由 [`outcome`](Self::outcome) 另外说明。
    pub(crate) fn answer(self) -> AssistantMessage {
        let content = self.blocks.into_iter().map(|(_, block)| match block {
            Block::Text(text) => ContentBlock::Text { text },
            Block::Thinking { text, signature } => ContentBlock::Thinking {
                thinking: text,
                signature: (!signature.is_empty()).then_some(signature),
            },
            Block::Redacted(data) => ContentBlock::Thinking {
                thinking: String::new(),
                signature: Some(format!("{REDACTED}{data}")),
            },
            Block::Tool { id, name, arguments } => ContentBlock::ToolCall(ToolCall::streamed(id, name, &arguments)),
        });
        AssistantMessage {
            content: content.collect(),
            ..self.answer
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
