//! 由流式响应的各个分块构建的 assistant 消息。

use serde_json::Value;

use crate::openai::failure::of_finish_reason;
use crate::provider::Failure;
use crate::{AssistantMessage, ContentBlock, Delta, ProviderError, ProviderErrorKind, StopReason, ToolCall};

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
        /// 服务端给这个调用的 index；有些服务端不发。
        index: Option<u64>,
        id: String,
        name: String,
        arguments: String,
    },
}

/// 由流式分块构建 assistant 消息。
pub(crate) struct Accumulator {
    /// 内容之外已知的部分：`response_id` 与 `response_model` 取自第一个带来它们的分块。
    answer: AssistantMessage,
    blocks: Vec<Block>,
    finish_reason: Option<String>,
}

impl Accumulator {
    /// `model` 经 `provider` 对现在开始的请求给出的回答。
    pub(crate) fn new(provider: &str, model: &str) -> Self {
        Self {
            answer: AssistantMessage::new(provider, model, StopReason::Stop, Vec::new()),
            blocks: Vec::new(),
            finish_reason: None,
        }
    }

    /// 接收一个分块，取出其中的增量。错误分块由调用方识别。
    pub(crate) fn apply(&mut self, chunk: &Value) -> Vec<Delta> {
        let answer = &mut self.answer;
        if answer.response_id.is_none() {
            answer.response_id = text_in(chunk, "id").map(str::to_string);
        }
        if answer.response_model.is_none() {
            let model = text_in(chunk, "model").filter(|model| *model != answer.model);
            answer.response_model = model.map(str::to_string);
        }
        if chunk["usage"].is_object() {
            self.apply_usage(&chunk["usage"]);
        }

        let choice = &chunk["choices"][0];
        let delta = &choice["delta"];
        let mut deltas = Vec::new();
        let reasoning = REASONING_TEXT_FIELDS
            .into_iter()
            .find_map(|field| Some((field, text_in(delta, field)?)));
        if let Some((field, text)) = reasoning {
            self.append(Block::Thinking {
                text: text.to_string(),
                field,
            });
            deltas.push(Delta::Thinking { text: text.to_string() });
        }
        if let Some(text) = text_in(delta, "content") {
            self.append(Block::Text(text.to_string()));
            deltas.push(Delta::Text { text: text.to_string() });
        }
        for call in delta["tool_calls"].as_array().into_iter().flatten() {
            self.apply_tool_call(call, &mut deltas);
        }
        if let Some(reason) = text_in(choice, "finish_reason") {
            self.finish_reason = Some(reason.to_string());
        }
        deltas
    }

    /// 结束原因是否已到：此后只可能再来用量，回答已经完整。
    pub(crate) fn finished(&self) -> bool {
        self.finish_reason.is_some()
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
        self.blocks.iter().rposition(|block| match block {
            Block::Tool {
                index: of, id: named, ..
            } => match (index, id) {
                (Some(_), _) => *of == index,
                (None, Some(id)) => named == id,
                (None, None) => true,
            },
            Block::Text(_) | Block::Thinking { .. } => false,
        })
    }

    fn apply_tool_call(&mut self, call: &Value, deltas: &mut Vec<Delta>) {
        let index = call["index"].as_u64();
        let id = text_in(call, "id");
        let function = &call["function"];
        let name = text_in(function, "name").unwrap_or_default();
        let position = self.tool_position(index, id).unwrap_or_else(|| {
            // 没有 id 时用 index 指称调用。两者都没有的调用是回答的第一个调用：
            // 之后同样没有两者的分块接续它前面的调用。
            let id = id.map_or_else(|| format!("call_{}", index.unwrap_or(0)), str::to_string);
            deltas.push(Delta::ToolCallStart {
                id: id.clone(),
                name: name.to_string(),
            });
            self.blocks.push(Block::Tool {
                index,
                id,
                name: String::new(),
                arguments: String::new(),
            });
            self.blocks.len() - 1
        });
        let Block::Tool {
            id,
            name: known,
            arguments,
            ..
        } = &mut self.blocks[position]
        else {
            return;
        };
        if known.is_empty() {
            known.push_str(name);
        }
        if let Some(fragment) = text_in(function, "arguments") {
            arguments.push_str(fragment);
            deltas.push(Delta::ToolCallArgs {
                id: id.clone(),
                text: fragment.to_string(),
            });
        }
    }

    /// 读取 usage 对象报告的计数。它省略的计数保持原值：
    /// 分几个分块报告用量的服务端可能在某个分块里省略部分计数。
    fn apply_usage(&mut self, reported: &Value) {
        let usage = &mut self.answer.usage;
        let read = |count: &mut u64, reported: &Value| *count = reported.as_u64().unwrap_or(*count);
        read(&mut usage.input, &reported["prompt_tokens"]);
        read(&mut usage.output, &reported["completion_tokens"]);
        // OpenAI 在 `prompt_tokens_details.cached_tokens` 中报告缓存命中，DeepSeek 在
        // `prompt_cache_hit_tokens` 中报告；两者都有时以前者为准。
        read(&mut usage.cache_read, &reported["prompt_cache_hit_tokens"]);
        read(
            &mut usage.cache_read,
            &reported["prompt_tokens_details"]["cached_tokens"],
        );
        // 只有少数服务端报告（pi: `cache_write_tokens`、`reasoning_tokens`）。
        read(
            &mut usage.cache_write,
            &reported["prompt_tokens_details"]["cache_write_tokens"],
        );
        read(
            &mut usage.reasoning,
            &reported["completion_tokens_details"]["reasoning_tokens"],
        );
        usage.total_tokens = match reported["total_tokens"].as_u64() {
            Some(total) if total > 0 => total,
            _ => usage.input_and_output(),
        };
    }

    /// 回答停止的原因，或它为什么算失败：只有已知的结束方式算成功，
    /// 其他任何值都说明服务端中断或拒绝了回答，这是 [`of_finish_reason`] 给出的那一种失败，
    /// 以该原因为错误码。没有结束原因就结束的流是中途断开了，例如被网关或代理切断。
    pub(crate) fn outcome(&self) -> Result<StopReason, Failure> {
        let Some(reason) = self.finish_reason.as_deref() else {
            return Err(Failure::error(
                ProviderErrorKind::Transport,
                "stream ended without a finish_reason",
            ));
        };
        let has_tool_calls = self.blocks.iter().any(|block| matches!(block, Block::Tool { .. }));
        let error = match reason {
            // 有些服务端在有工具调用时报告 "stop"。
            "stop" | "end" if has_tool_calls => return Ok(StopReason::ToolUse),
            "stop" | "end" => return Ok(StopReason::Stop),
            "tool_calls" | "function_call" => return Ok(StopReason::ToolUse),
            "length" => return Ok(StopReason::Length),
            "content_filter" => "response blocked by the provider content filter".to_string(),
            other => format!("the provider ended the response with finish_reason {other:?}"),
        };
        let provider_error = ProviderError {
            code: Some(reason.to_string()),
            ..of_finish_reason(reason).into()
        };
        Err(Failure::error(provider_error, error))
    }

    /// 到目前为止的回答；它怎样结束由 [`outcome`](Self::outcome) 另外说明。
    pub(crate) fn answer(self) -> AssistantMessage {
        let content = self.blocks.into_iter().map(|block| match block {
            Block::Text(text) => ContentBlock::Text { text },
            Block::Thinking { text, field } => ContentBlock::Thinking {
                thinking: text,
                signature: Some(field.to_string()),
            },
            Block::Tool {
                id, name, arguments, ..
            } => ContentBlock::ToolCall(ToolCall::streamed(id, name, &arguments)),
        });
        AssistantMessage {
            content: content.collect(),
            ..self.answer
        }
    }
}

/// `value` 的字段 `field` 的文字；空的文字与没有一样，说明不了什么。
fn text_in<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value[field].as_str().filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::Usage;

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
        assert_eq!(acc.outcome().unwrap(), StopReason::ToolUse);
        let message = acc.answer();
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
            acc.answer().usage,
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
    fn a_stream_without_a_finish_reason_broke_off() {
        assert_eq!(failed(&cut_off_call()), ProviderErrorKind::Transport.into());
    }

    #[test]
    fn an_empty_finish_reason_says_that_the_answer_goes_on() {
        let mut broken_off = finished("");
        assert!(!broken_off.finished());
        assert_eq!(failed(&broken_off), ProviderErrorKind::Transport.into());

        // 之后的分块（例如只带用量的）也不会抹掉已到的原因。
        broken_off.apply(&json!({"choices":[{"delta":{},"finish_reason":"stop"}]}));
        broken_off.apply(&json!({"choices":[{"delta":{},"finish_reason":""}],"usage":{"prompt_tokens":1}}));
        assert_eq!(broken_off.outcome().unwrap(), StopReason::Stop);
    }

    #[test]
    fn a_call_whose_arguments_broke_off_carries_an_arguments_error() {
        let failed = cut_off_call().answer();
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
        assert_eq!(acc.outcome().unwrap(), StopReason::ToolUse);
    }

    /// 收到一些文字后以 `reason` 结束的回答。
    fn finished(reason: &str) -> Accumulator {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices":[{"delta":{"content":"partial"},"finish_reason":reason}]}));
        acc
    }

    /// `acc` 的回答失败的归类。
    fn failed(acc: &Accumulator) -> ProviderError {
        match acc.outcome() {
            Err(Failure::Error { provider_error, .. }) => provider_error,
            other => panic!("the answer did not fail: {other:?}"),
        }
    }

    #[test]
    fn only_known_finish_reasons_succeed() {
        assert_eq!(finished("stop").outcome().unwrap(), StopReason::Stop);
        assert_eq!(finished("end").outcome().unwrap(), StopReason::Stop);
        assert_eq!(finished("length").outcome().unwrap(), StopReason::Length);
        // 除了 "error"，不论叫什么，都不算可以重试的种类。
        for reason in [
            "content_filter",
            "network_error",
            "server_interrupted",
            "timeout",
            "server_error",
            "rate_limit_exceeded",
        ] {
            assert_eq!(
                failed(&finished(reason)),
                ProviderError {
                    code: Some(reason.to_string()),
                    ..ProviderErrorKind::Refused.into()
                }
            );
        }
    }

    #[test]
    fn a_filtered_answer_keeps_what_streamed() {
        assert_eq!(finished("content_filter").answer().text(), "partial");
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
        assert_eq!(acc.answer().tool_calls().next().unwrap().id, "call_2");
    }

    /// `chunks` 流式发来的回答中的调用，以 `(id, name, arguments)` 表示。
    fn streamed_calls(chunks: &[Value]) -> Vec<(String, String, Value)> {
        let mut acc = Accumulator::new("p", "m");
        apply_all(&mut acc, chunks);
        acc.apply(&json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}));
        let message = acc.answer();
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
        assert_eq!(acc.answer().content, [expected]);
    }

    #[test]
    fn reads_cache_hits_from_prompt_cache_hit_tokens() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(
            &json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":6}}),
        );
        assert_eq!(acc.answer.usage.cache_read, 6);
    }

    #[test]
    fn a_missing_total_is_computed_without_overflowing() {
        let mut acc = Accumulator::new("p", "m");
        acc.apply(&json!({"choices":[],"usage":{"prompt_tokens":u64::MAX,"completion_tokens":1}}));
        assert_eq!(acc.answer.usage.total_tokens, u64::MAX);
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
        assert_eq!(acc.answer().content[0], expected);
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
        let usage = acc.answer().usage;
        assert_eq!((usage.cache_read, usage.cache_write, usage.reasoning), (4, 6, 3));
        assert_eq!((usage.input, usage.output, usage.total_tokens), (20, 7, 27));
    }

    #[test]
    fn the_response_id_and_a_differing_model_name_are_kept() {
        let mut acc = Accumulator::new("p", "gpt-x");
        acc.apply(&json!({"id": "chatcmpl-1", "model": "gpt-x-2026-01-01", "choices": [{"index": 0, "delta": {"content": "a"}}]}));
        acc.apply(&json!({"id": "chatcmpl-2", "model": "other", "choices": [{"index": 0, "delta": {"content": "b"}, "finish_reason": "stop"}]}));
        let message = acc.answer();
        assert_eq!(
            message.response_id.as_deref(),
            Some("chatcmpl-1"),
            "the first id is kept"
        );
        assert_eq!(message.response_model.as_deref(), Some("gpt-x-2026-01-01"));

        let mut same = Accumulator::new("p", "gpt-x");
        same.apply(&json!({"id": "", "model": "gpt-x", "choices": [{"index": 0, "delta": {"content": "a"}, "finish_reason": "stop"}]}));
        let message = same.answer();
        assert_eq!((message.response_id, message.response_model), (None, None));
    }
}
