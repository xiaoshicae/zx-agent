//! 由流式响应的各个分块构建的 assistant 消息。

use std::collections::HashMap;

use serde_json::Value;
use zx_util::time::now_ms;

use crate::openai::failure::kind;
use crate::provider::Answer;
use crate::{AssistantMessage, ContentBlock, Delta, ProviderError, StopReason, ToolCall, Usage};

/// 携带推理文字的响应字段：`reasoning_content`（DeepSeek、vLLM）或 `reasoning`（OpenRouter、
/// Ollama）。以先出现的为准；发回时用同一个名字。
pub(crate) const REASONING_TEXT_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];

/// 回答中正在到达的一个块。
enum Block {
    Text(String),
    /// 推理文字及其所在的响应字段。
    Thinking {
        text: String,
        field: &'static str,
    },
    Tool {
        id: String,
        name: String,
        arguments: String,
    },
}

/// 由流式分块构建 assistant 消息。
pub(crate) struct Accumulator {
    provider: String,
    model: String,
    timestamp: u64,
    blocks: Vec<Block>,
    /// OpenAI 工具调用的 index -> 在 `blocks` 中的位置。
    tool_positions: HashMap<u64, usize>,
    usage: Usage,
    finish_reason: Option<String>,
    /// 分块带来的第一个 `id`。
    response_id: Option<String>,
    /// 分块指明的第一个 `model`，与请求的模型不同时才有。
    response_model: Option<String>,
}

impl Accumulator {
    /// `model` 经 `provider` 对现在开始的请求给出的回答。
    pub(crate) fn new(provider: &str, model: &str) -> Self {
        Self {
            provider: provider.to_string(),
            model: model.to_string(),
            timestamp: now_ms(),
            blocks: Vec::new(),
            tool_positions: HashMap::new(),
            usage: Usage::default(),
            finish_reason: None,
            response_id: None,
            response_model: None,
        }
    }

    /// 接收一个分块，取出其中的增量。错误分块由调用方识别。
    pub(crate) fn apply(&mut self, chunk: &Value) -> Vec<Delta> {
        if self.response_id.is_none()
            && let Some(id) = chunk.get("id").and_then(Value::as_str).filter(|id| !id.is_empty())
        {
            self.response_id = Some(id.to_string());
        }
        if self.response_model.is_none()
            && let Some(model) = chunk.get("model").and_then(Value::as_str)
            && !model.is_empty()
            && model != self.model
        {
            self.response_model = Some(model.to_string());
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.apply_usage(usage);
        }

        let mut deltas = Vec::new();
        let Some(choice) = chunk.get("choices").and_then(|choices| choices.get(0)) else {
            return deltas;
        };
        if let Some(delta) = choice.get("delta") {
            let reasoning = REASONING_TEXT_FIELDS.into_iter().find_map(|field| {
                delta
                    .get(field)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(|text| (field, text))
            });
            if let Some((field, text)) = reasoning {
                self.append(Block::Thinking {
                    text: text.to_string(),
                    field,
                });
                deltas.push(Delta::Thinking { text: text.to_string() });
            }
            if let Some(text) = delta
                .get("content")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            {
                self.append(Block::Text(text.to_string()));
                deltas.push(Delta::Text { text: text.to_string() });
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    self.apply_tool_call(call, &mut deltas);
                }
            }
        }
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
            self.finish_reason = Some(reason.to_string());
        }
        deltas
    }

    /// 添加文本或 thinking 块：最后一个块同类时并入它，否则作为新块。
    fn append(&mut self, block: Block) {
        match (self.blocks.last_mut(), block) {
            (Some(Block::Text(existing)), Block::Text(text))
            | (Some(Block::Thinking { text: existing, .. }), Block::Thinking { text, .. }) => existing.push_str(&text),
            (_, block) => self.blocks.push(block),
        }
    }

    /// 工具调用分块所接续的调用在 `blocks` 中的位置（如果它接续某个调用）：即其 `index`
    /// 对应的调用。有些服务端不发 index；这时是与分块 `id` 相同的调用，没有 id
    /// 的分块则是最近的调用，因为没有指明调用的分块只能接续正在进行的那个。
    /// 分块在数组中的位置说明不了什么：同一位置上的两个分块可能属于不同的调用。
    fn tool_position(&self, index: Option<u64>, id: Option<&str>) -> Option<usize> {
        match (index, id) {
            (Some(index), _) => self.tool_positions.get(&index).copied(),
            (None, Some(id)) => self
                .blocks
                .iter()
                .position(|block| matches!(block, Block::Tool { id: existing, .. } if existing == id)),
            (None, None) => self
                .blocks
                .iter()
                .rposition(|block| matches!(block, Block::Tool { .. })),
        }
    }

    fn apply_tool_call(&mut self, call: &Value, deltas: &mut Vec<Delta>) {
        let index = call.get("index").and_then(Value::as_u64);
        let id = call.get("id").and_then(Value::as_str).filter(|id| !id.is_empty());
        let function = call.get("function");
        let name = function
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let position = match self.tool_position(index, id) {
            Some(position) => {
                if let Block::Tool { name: existing, .. } = &mut self.blocks[position]
                    && existing.is_empty()
                    && !name.is_empty()
                {
                    *existing = name.to_string();
                }
                position
            }
            None => {
                // 没有 id 时用 index 指称调用。两者都没有的调用是回答的第一个调用：
                // 之后同样没有两者的分块接续它前面的调用。
                let id = id.map_or_else(|| format!("call_{}", index.unwrap_or(0)), str::to_string);
                self.blocks.push(Block::Tool {
                    id: id.clone(),
                    name: name.to_string(),
                    arguments: String::new(),
                });
                let position = self.blocks.len() - 1;
                if let Some(index) = index {
                    self.tool_positions.insert(index, position);
                }
                deltas.push(Delta::ToolCallStart {
                    id,
                    name: name.to_string(),
                });
                position
            }
        };
        if let Some(fragment) = function
            .and_then(|function| function.get("arguments"))
            .and_then(Value::as_str)
            .filter(|fragment| !fragment.is_empty())
            && let Block::Tool { arguments, id, .. } = &mut self.blocks[position]
        {
            arguments.push_str(fragment);
            deltas.push(Delta::ToolCallArgs {
                id: id.clone(),
                text: fragment.to_string(),
            });
        }
    }

    /// 读取 usage 对象报告的计数。它省略的计数保持原值：
    /// 分几个分块报告用量的服务端可能在某个分块里省略部分计数。
    fn apply_usage(&mut self, usage: &Value) {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        let detail = |details: &str, key: &str| {
            usage
                .get(details)
                .and_then(|details| details.get(key))
                .and_then(Value::as_u64)
        };
        if let Some(input) = count("prompt_tokens") {
            self.usage.input = input;
        }
        if let Some(output) = count("completion_tokens") {
            self.usage.output = output;
        }
        // OpenAI 在 `prompt_tokens_details.cached_tokens` 中报告缓存命中，DeepSeek 在
        // `prompt_cache_hit_tokens` 中报告。
        if let Some(read) =
            detail("prompt_tokens_details", "cached_tokens").or_else(|| count("prompt_cache_hit_tokens"))
        {
            self.usage.cache_read = read;
        }
        // 只有少数服务端报告（pi: `cache_write_tokens`、`reasoning_tokens`）。
        if let Some(written) = detail("prompt_tokens_details", "cache_write_tokens") {
            self.usage.cache_write = written;
        }
        if let Some(reasoning) = detail("completion_tokens_details", "reasoning_tokens") {
            self.usage.reasoning = reasoning;
        }
        self.usage.total_tokens = match count("total_tokens") {
            Some(total) if total > 0 => total,
            // 计数来自服务端，所以虚假的值不能导致溢出。
            _ => self.usage.input.saturating_add(self.usage.output),
        };
    }

    fn content(&self) -> Vec<ContentBlock> {
        self.blocks
            .iter()
            .map(|block| match block {
                Block::Text(text) => ContentBlock::Text { text: text.clone() },
                Block::Thinking { text, field } => ContentBlock::Thinking {
                    thinking: text.clone(),
                    signature: Some((*field).to_string()),
                },
                Block::Tool { id, name, arguments } => {
                    ContentBlock::ToolCall(ToolCall::streamed(id.clone(), name.clone(), arguments))
                }
            })
            .collect()
    }
}

impl Answer for Accumulator {
    /// 根据结束原因得出完整的消息：只有已知的结束方式算成功，
    /// 其他任何值都说明服务端中断或拒绝了回答，这是 [`kind::of_finish_reason`] 给出的那一种失败，
    /// 以该原因为错误码。流没有结束原因就结束时失败。
    fn finish(&self) -> Result<AssistantMessage, String> {
        let Some(reason) = self.finish_reason.as_deref() else {
            return Err("stream ended without a finish_reason".to_string());
        };
        let has_tool_calls = self.blocks.iter().any(|block| matches!(block, Block::Tool { .. }));
        let (stop_reason, error) = match reason {
            // 有些服务端在有工具调用时报告 "stop"。
            "stop" | "end" if has_tool_calls => (StopReason::ToolUse, None),
            "stop" | "end" => (StopReason::Stop, None),
            "tool_calls" | "function_call" => (StopReason::ToolUse, None),
            "length" => (StopReason::Length, None),
            "content_filter" => (
                StopReason::Error,
                Some("response blocked by the provider content filter".to_string()),
            ),
            other => (
                StopReason::Error,
                Some(format!("the provider ended the response with finish_reason {other:?}")),
            ),
        };
        let provider_error = error.is_some().then(|| ProviderError {
            code: Some(reason.to_string()),
            ..kind::of_finish_reason(reason).into()
        });
        Ok(AssistantMessage {
            error_message: error,
            provider_error,
            ..self.message(stop_reason)
        })
    }

    fn message(&self, stop_reason: StopReason) -> AssistantMessage {
        AssistantMessage {
            content: self.content(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            usage: self.usage.clone(),
            stop_reason,
            error_message: None,
            provider_error: None,
            timestamp: self.timestamp,
            duration_ms: None,
            response_id: self.response_id.clone(),
            response_model: self.response_model.clone(),
            input_transformations: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn apply_all(acc: &mut Accumulator, chunks: &[Value]) -> Vec<Delta> {
        chunks.iter().flat_map(|chunk| acc.apply(chunk)).collect()
    }

    #[test]
    fn accumulates_text_tool_calls_and_usage() {
        let mut acc = Accumulator::new("p", "m");
        let deltas = apply_all(
            &mut acc,
            &[
                json!({"choices":[{"delta":{"role":"assistant","content":"Che"}}]}),
                json!({"choices":[{"delta":{"content":"cking."}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"bash","arguments":"{\"comm"}}]}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"ls\"}"}}]}}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17,"prompt_tokens_details":{"cached_tokens":4}}}),
            ],
        );
        assert_eq!(deltas.len(), 5);
        let message = acc.finish().unwrap();
        assert_eq!(message.stop_reason, StopReason::ToolUse);
        assert_eq!(message.text(), "Checking.");
        let calls: Vec<_> = message.tool_calls().collect();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].arguments, json!({"command":"ls"}));
        assert_eq!(
            message.usage,
            Usage {
                input: 12,
                output: 5,
                cache_read: 4,
                total_tokens: 17,
                ..Usage::default()
            }
        );
    }

    #[test]
    fn a_count_left_out_of_a_later_usage_object_keeps_its_value() {
        let mut acc = Accumulator::new("p", "m");
        apply_all(
            &mut acc,
            &[
                json!({"choices":[{"delta":{"content":"ok"}}],"usage":{"prompt_tokens":12,"completion_tokens":5,"total_tokens":17}}),
                json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"prompt_tokens_details":{"cached_tokens":4}}}),
            ],
        );
        assert_eq!(
            acc.finish().unwrap().usage,
            Usage {
                input: 12,
                output: 5,
                cache_read: 4,
                total_tokens: 17,
                ..Usage::default()
            }
        );
    }

    /// 一个回答，其工具调用在参数中途断开，结束原因还没有到达。
    fn cut_off_call() -> Accumulator {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"bash","arguments":"{\"command\":"}}]}}]}));
        acc
    }

    #[test]
    fn a_stream_without_a_finish_reason_does_not_finish() {
        assert!(cut_off_call().finish().is_err());
    }

    #[test]
    fn a_call_whose_arguments_broke_off_carries_an_arguments_error() {
        let failed = cut_off_call().message(StopReason::Error);
        assert!(failed.tool_calls().next().unwrap().arguments_error.is_some());
    }

    #[test]
    fn interleaved_argument_deltas_identify_their_tool_call() {
        let mut acc = Accumulator::new("p", "m");
        let deltas = apply_all(
            &mut acc,
            &[
                json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"a","function":{"name":"bash","arguments":"{"}},
                    {"index":1,"id":"b","function":{"name":"read_file","arguments":"{"}}
                ]}}]}),
                json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"}"}},
                {"index":1,"function":{"arguments":"}"}}
            ]},"finish_reason":"tool_calls"}]}),
            ],
        );
        let args: Vec<_> = deltas
            .into_iter()
            .filter_map(|delta| {
                if matches!(delta, Delta::ToolCallArgs { .. }) {
                    Some(serde_json::to_value(delta).unwrap())
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(
            args.iter().map(|delta| delta["id"].as_str()).collect::<Vec<_>>(),
            [Some("a"), Some("b"), Some("a"), Some("b")]
        );
    }

    #[test]
    fn stop_with_tool_calls_is_tool_use() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"x","arguments":"{}"}}]},"finish_reason":"stop"}]}));
        assert_eq!(acc.finish().unwrap().stop_reason, StopReason::ToolUse);
    }

    #[test]
    fn only_known_finish_reasons_succeed() {
        let finish = |reason: &str| {
            let mut acc = Accumulator::new("p", "m");
            acc.apply(&json!({"choices":[{"delta":{"content":"x"},"finish_reason":reason}]}));
            acc.finish().unwrap()
        };
        assert_eq!(finish("stop").stop_reason, StopReason::Stop);
        assert_eq!(finish("end").stop_reason, StopReason::Stop);
        assert_eq!(finish("length").stop_reason, StopReason::Length);
        for reason in ["content_filter", "network_error", "server_interrupted"] {
            let message = finish(reason);
            assert_eq!(message.stop_reason, StopReason::Error, "{reason}");
            assert_eq!(
                message.provider_error,
                Some(ProviderError {
                    code: Some(reason.to_string()),
                    ..ProviderError::from(crate::ProviderErrorKind::Refused)
                })
            );
            assert!(message.error_message.is_some(), "{reason}");
        }
    }

    #[test]
    fn an_unknown_finish_reason_is_not_retried_whatever_its_name() {
        for reason in ["timeout", "server_error", "rate_limit_exceeded", "network_error"] {
            let mut acc = Accumulator::new("p", "m");
            acc.apply(&json!({"choices":[{"delta":{"content":"x"},"finish_reason":reason}]}));
            let message = acc.finish().unwrap();

            assert_eq!(message.stop_reason, StopReason::Error, "{reason}");
            assert!(!crate::retry::is_retryable(&message), "{reason}");
        }
    }

    #[test]
    fn content_filter_ends_with_an_error() {
        let mut acc = Accumulator::new("p", "m");
        apply_all(
            &mut acc,
            &[json!({"choices":[{"delta":{"content":"partial"},"finish_reason":"content_filter"}]})],
        );
        let message = acc.finish().unwrap();
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.text(), "partial");
        assert!(message.error_message.unwrap().contains("content filter"));
    }

    #[test]
    fn tool_calls_without_an_id_are_named_by_index() {
        let mut acc = Accumulator::new("p", "m");
        apply_all(
            &mut acc,
            &[
                json!({"choices":[{"delta":{"tool_calls":[{"index":2,"function":{"name":"bash","arguments":"{}"}}]}}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ],
        );
        assert_eq!(acc.finish().unwrap().tool_calls().next().unwrap().id, "call_2");
    }

    /// `chunks` 流式发来的回答中的调用，以 `(id, name, arguments)` 表示。
    fn streamed_calls(chunks: &[Value]) -> Vec<(String, String, Value)> {
        let mut acc = Accumulator::new("p", "m");
        apply_all(&mut acc, chunks);
        acc.apply(&json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
        let message = acc.finish().unwrap();
        let calls: Vec<_> = message.tool_calls().collect();
        assert!(calls.iter().all(|call| call.arguments_error.is_none()), "{calls:?}");
        calls
            .into_iter()
            .map(|call| (call.id.clone(), call.name.clone(), call.arguments.clone()))
            .collect()
    }

    #[test]
    fn calls_without_an_index_are_told_apart_by_their_ids() {
        let calls = streamed_calls(&[
            json!({"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"bash","arguments":"{\"command\":\"ls\"}"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"id":"b","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}]}}]}),
        ]);
        assert_eq!(
            calls,
            [
                ("a".to_string(), "bash".to_string(), json!({"command": "ls"})),
                ("b".to_string(), "read_file".to_string(), json!({"path": "x"})),
            ]
        );
    }

    #[test]
    fn a_fragment_without_an_index_joins_the_call_with_its_id() {
        let calls = streamed_calls(&[
            json!({"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"bash","arguments":"{\"command\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"id":"b","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"arguments":"\"ls\"}"}}]}}]}),
        ]);
        assert_eq!(
            calls,
            [
                ("a".to_string(), "bash".to_string(), json!({"command": "ls"})),
                ("b".to_string(), "read_file".to_string(), json!({"path": "x"})),
            ]
        );
    }

    #[test]
    fn fragments_without_an_index_or_an_id_continue_the_latest_call() {
        let calls = streamed_calls(&[
            json!({"choices":[{"delta":{"tool_calls":[{"function":{"name":"bash","arguments":"{\"comm"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"and\":\"ls\"}"}}]}}]}),
        ]);
        // 名字与给了 index 却没有 id 的调用相同。
        assert_eq!(
            calls,
            [("call_0".to_string(), "bash".to_string(), json!({"command": "ls"}))]
        );
    }

    #[test]
    fn records_reasoning_from_the_reasoning_field() {
        let mut acc = Accumulator::new("p", "m");
        apply_all(
            &mut acc,
            &[json!({"choices":[{"delta":{"reasoning":"think"},"finish_reason":"stop"}]})],
        );
        let expected = ContentBlock::Thinking {
            thinking: "think".into(),
            signature: Some("reasoning".into()),
        };
        assert_eq!(acc.finish().unwrap().content, [expected]);
    }

    #[test]
    fn reads_cache_hits_from_prompt_cache_hit_tokens() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(
            &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":6}}),
        );
        assert_eq!(acc.usage.cache_read, 6);
    }

    #[test]
    fn a_missing_total_is_computed_without_overflowing() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices":[],"usage":{"prompt_tokens":u64::MAX,"completion_tokens":1}}));
        assert_eq!(acc.usage.total_tokens, u64::MAX);
    }

    #[test]
    fn records_the_field_reasoning_arrived_in() {
        let mut acc = Accumulator::new("p", "m");
        apply_all(
            &mut acc,
            &[
                json!({"choices":[{"delta":{"reasoning_content":"Think"}}]}),
                json!({"choices":[{"delta":{"reasoning_content":"ing."}}]}),
                json!({"choices":[{"delta":{"content":"Done."},"finish_reason":"stop"}]}),
            ],
        );
        let expected = ContentBlock::Thinking {
            thinking: "Thinking.".into(),
            signature: Some("reasoning_content".into()),
        };
        assert_eq!(acc.finish().unwrap().content[0], expected);
    }

    #[test]
    fn usage_counts_cache_writes_and_reasoning_tokens() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices": [{"index": 0, "delta": {"content": "x"}, "finish_reason": "stop"}]}));
        acc.apply(&json!({"choices": [], "usage": {
            "prompt_tokens": 20, "completion_tokens": 7, "total_tokens": 27,
            "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 6},
            "completion_tokens_details": {"reasoning_tokens": 3}
        }}));
        let usage = acc.finish().unwrap().usage;
        assert_eq!((usage.cache_read, usage.cache_write, usage.reasoning), (4, 6, 3));
        assert_eq!((usage.input, usage.output, usage.total_tokens), (20, 7, 27));
    }

    #[test]
    fn the_response_id_and_a_differing_model_name_are_kept() {
        let mut acc = Accumulator::new("p", "gpt-x");
        acc.apply(&json!({"id": "chatcmpl-1", "model": "gpt-x-2026-01-01", "choices": [{"index": 0, "delta": {"content": "a"}}]}));
        acc.apply(&json!({"id": "chatcmpl-2", "model": "other", "choices": [{"index": 0, "delta": {"content": "b"}, "finish_reason": "stop"}]}));
        let message = acc.finish().unwrap();
        assert_eq!(
            message.response_id.as_deref(),
            Some("chatcmpl-1"),
            "the first id is kept"
        );
        assert_eq!(message.response_model.as_deref(), Some("gpt-x-2026-01-01"));

        let mut same = Accumulator::new("p", "gpt-x");
        same.apply(&json!({"id": "", "model": "gpt-x", "choices": [{"index": 0, "delta": {"content": "a"}, "finish_reason": "stop"}]}));
        let message = same.finish().unwrap();
        assert_eq!((message.response_id, message.response_model), (None, None));
        let failed = Accumulator::new("p", "gpt-x").message(StopReason::Error);
        assert_eq!(failed.response_id, None);
    }
}
