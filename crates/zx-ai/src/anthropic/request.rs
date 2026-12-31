//! Messages 请求的 JSON 请求体，以及随每个请求记录的转换选项（pi: anthropic-messages.ts）。

use serde_json::{Map, Value, json};

use crate::anthropic::config::{BodyOptions, REASONING_FIELDS};
use crate::provider::{
    EMPTY_TOOL_RESULT, MISSING_TOOL_RESULT, TOOL_IMAGES_OMITTED, USER_IMAGES_OMITTED, api_identifier, record_options,
    recorded_options, with_note,
};
use crate::{
    AssistantMessage, ContentBlock, Image, Message, Reasoning, Request, StopReason, SystemPrompt, SystemUpdates,
    ToolDef, ToolResultMessage, UserMessage,
};

/// 本转换在记录的选项中的名字。
const FORMAT: &str = "anthropic-messages";
/// 本转换在记录的选项中的版本，只重放这一个版本。
const VERSION: u32 = 3;

/// 请求没有设置输出上限时使用的上限，API 要求必须有：足以容纳当前模型的长回答，
/// 这些模型的响应以流式发送。
pub(crate) const DEFAULT_MAX_TOKENS: u32 = 64_000;

/// API 脱敏过的 thinking 块在记录中代替签名的内容：这个标记，后接块的加密数据。没有签名以它开头。
pub(crate) const REDACTED: &str = "redacted:";

/// 失败的工具结果中代替其图片的文字，API 拒绝失败结果中出现图片：图片改放在该回合的各结果之后（pi:
/// `ERROR_TOOL_IMAGE_PLACEHOLDER`）。
const IMAGES_AFTER_RESULTS: &str = "(image attached after the tool results)";

/// 随每个请求记录的 `options`。
pub(crate) fn provider_options(options: &BodyOptions) -> Value {
    record_options(FORMAT, VERSION, options).expect("strings and a JSON map serialize")
}

/// 为请求审计，由记录的请求与随它记录的 provider 选项重建 Messages 请求的 JSON 请求体；与
/// `openai` 的 `replay_body` 对其转换所做的一样。其中没有凭据、URL 与 HTTP 头部。拒绝其他转换、
/// 本版本以外的任何版本以及它不认识的选项，而不是套用另一种转换。
pub fn replay_body(request: &Request, provider: &str, provider_options: &Value) -> anyhow::Result<Value> {
    let options: BodyOptions = recorded_options(FORMAT, VERSION, provider_options).map_err(anyhow::Error::msg)?;
    options.check()?;
    Ok(build_body(request, &options, provider))
}

/// 发给 `provider` 的流式 Messages 请求的 JSON 请求体，`provider` 是记录其回答所用的名字。
/// 系统提示词、工具与对话末尾都是缓存断点，使对话的下一个请求能读到这一个写入的缓存。
pub(crate) fn build_body(request: &Request, options: &BodyOptions, provider: &str) -> Value {
    let (system, messages) = convert_messages(request, options.system_updates, provider);
    let mut body = json!({
        "model": request.model,
        "max_tokens": request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        "messages": messages,
        "stream": true,
    });
    if let Some(system) = system {
        body["system"] = json!([{ "type": "text", "text": system, "cache_control": cache_breakpoint() }]);
    }
    if !request.tools.is_empty() {
        body["tools"] = tools(&request.tools);
    }
    // 构建 provider 时已检查：没有一个会替换上面设置的字段。
    for (field, value) in &options.extra_fields {
        body[field.as_str()] = value.clone();
    }
    // 放在额外字段之后；不带级别的请求原样发送额外字段。
    if let Some(reasoning) = request.reasoning {
        apply_reasoning(&mut body, reasoning);
    }
    body
}

/// 本 provider 的缓存断点：使用 API 的默认存活时间。
fn cache_breakpoint() -> Value {
    json!({ "type": "ephemeral" })
}

/// 工具定义，最后一个是缓存断点。
fn tools(tools: &[ToolDef]) -> Value {
    let last = tools.len().saturating_sub(1);
    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let mut definition = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters,
            });
            if index == last {
                definition["cache_control"] = cache_breakpoint();
            }
            definition
        })
        .collect()
}

/// 把 `reasoning` 写进 `body`：按某个强度的自适应 thinking，thinking 以摘要形式显示；或者关闭
/// thinking，此时既不说明显示方式也不给强度。minimal 对应 API 最低的强度 `low`。
/// [`REASONING_FIELDS`] 只由级别决定，
/// 所以先去掉额外字段放在那里的值（[`BodyOptions::extra_fields`]）；额外字段中 `thinking` 或
/// `output_config` 的其他设置保留，例如 `thinking.block_binding`。
fn apply_reasoning(body: &mut Value, reasoning: Reasoning) {
    for (object, key) in REASONING_FIELDS {
        let emptied = body
            .get_mut(object)
            .and_then(Value::as_object_mut)
            .is_some_and(|settings| settings.remove(key).is_some() && settings.is_empty());
        // 原来只有级别设置的对象不以空对象发送。
        if emptied && let Some(sent) = body.as_object_mut() {
            sent.remove(object);
        }
    }
    let effort = match reasoning {
        Reasoning::Off => {
            object(body, "thinking").insert("type".into(), json!("disabled"));
            return;
        }
        Reasoning::Minimal | Reasoning::Low => "low",
        Reasoning::Medium => "medium",
        Reasoning::High => "high",
        Reasoning::Xhigh => "xhigh",
        Reasoning::Max => "max",
    };
    let thinking = object(body, "thinking");
    thinking.insert("type".into(), json!("adaptive"));
    thinking.insert("display".into(), json!("summarized"));
    object(body, "output_config").insert("effort".into(), json!(effort));
}

/// 对象 `body[field]`；那里是其他东西时换成空对象。
fn object<'a>(body: &'a mut Value, field: &str) -> &'a mut Map<String, Value> {
    if !body[field].is_object() {
        body[field] = json!({});
    }
    body[field].as_object_mut().expect("the field holds an object now")
}

/// 构建请求体的 `messages` 过程中对话的各回合：角色相同时块并入前一个回合，因为 API
/// 接受的是交替的回合。
#[derive(Default)]
struct Turns {
    turns: Vec<Value>,
    /// 失败结果的图片，每组前面有一行指明对应的调用，放在该回合的各结果之后：API
    /// 在失败结果中只接受文字。
    deferred: Vec<Value>,
}

impl Turns {
    fn push(&mut self, role: &str, block: Value) {
        if role != "system"
            && let Some(last) = self.turns.last_mut()
            && last["role"] == role
            && let Some(content) = last["content"].as_array_mut()
        {
            content.push(block);
            return;
        }
        self.turns.push(json!({ "role": role, "content": [block] }));
    }

    /// 结束一串工具结果：为 `pending` 中每个没有结果的调用补一个结果，然后是失败结果的图片，API
    /// 接受把它们放在该回合所有结果之后。
    fn close_tool_results(&mut self, pending: &mut Vec<String>) {
        for id in pending.drain(..) {
            self.push("user", tool_result(&id, MISSING_TOOL_RESULT, true));
        }
        for block in std::mem::take(&mut self.deferred) {
            self.push("user", block);
        }
    }

    /// 工具调用的结果连同其图片；失败的结果则附一段说明，表示图片放在该回合的各结果之后；
    /// 对不接受图片的模型，用一段说明代替图片。
    fn push_result(&mut self, result: &ToolResultMessage, takes_images: bool) {
        let id = result.tool_call_id.as_str();
        if result.images.is_empty() {
            let text = if result.content.is_empty() {
                EMPTY_TOOL_RESULT
            } else {
                result.content.as_str()
            };
            self.push("user", tool_result(id, text, result.is_error));
        } else if !takes_images {
            let text = with_note(&result.content, TOOL_IMAGES_OMITTED);
            self.push("user", tool_result(id, text, result.is_error));
        } else if result.is_error {
            let text = with_note(&result.content, IMAGES_AFTER_RESULTS);
            self.push("user", tool_result(id, text, true));
            let caption = format!("Images from the error result of tool call {id} ({}):", result.tool_name);
            self.deferred.push(text_block(&caption));
            self.deferred.extend(result.images.iter().map(image_block));
        } else {
            let text = (!result.content.is_empty()).then(|| text_block(&result.content));
            let content: Vec<Value> = text.into_iter().chain(result.images.iter().map(image_block)).collect();
            self.push("user", tool_result(id, content, false));
        }
    }

    /// 暂缓发送的系统提示词改动，合为一个 system 回合，API 接受它出现在用户回合之后、回答之前。
    fn release(&mut self, held: &mut Vec<String>) {
        if !held.is_empty() {
            self.push("system", text_block(&held.join("\n\n")));
            held.clear();
        }
    }

    /// 把对话末尾设为缓存断点。只有用户或 system 回合以可以设断点的块结尾。
    fn mark_end_cached(&mut self) {
        if let Some(last) = self.turns.last_mut()
            && last["role"] != "assistant"
            && let Some(block) = last["content"].as_array_mut().and_then(|content| content.last_mut())
        {
            block["cache_control"] = cache_breakpoint();
        }
    }
}

/// 顶层的系统提示词与请求体的 `messages`，工具调用与结果成对：API 拒绝没有结果的调用，
/// 也拒绝没有对应调用的结果，而在两者之间被取消的运行会留下这样的缺口，所以缺少的结果补一个占位，
/// 不匹配的结果省略。
///
/// 第一个系统提示词放在顶层。之后的改动按 `updates` 处理：合并进顶层，或者作为 system 回合发送，
/// 暂缓到模型的下一个回答之前，因为 API 只接受出现在用户回合之后的 system 回合，
/// 而工具结果必须紧跟其调用。
///
/// thinking 只发回给生成它的 provider 与模型：它的签名只对那个模型有效（pi: `transformMessages`）。
/// 用户消息的图片放在文字之前，这是 API 建议的做法；对不接受图片的模型，用一段说明代替图片。
fn convert_messages(request: &Request, updates: SystemUpdates, provider: &str) -> (Option<String>, Vec<Value>) {
    let (messages, model) = (&request.messages, request.model.as_str());
    let inline = updates == SystemUpdates::Inline;
    let mut system = None;
    if !inline {
        let prompt = SystemPrompt::from_transcript(messages);
        system = (!prompt.is_empty()).then(|| prompt.render());
    }
    let mut turns = Turns::default();
    // 内联模式：到目前为止的提示词，以及等待放入位置的改动。
    let mut prompt = SystemPrompt::default();
    let mut held = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for message in messages {
        match message {
            Message::System(_) if !inline => {}
            Message::System(change) => {
                let first = prompt.is_empty();
                prompt.apply(&change.sections);
                if first {
                    system = (!prompt.is_empty()).then(|| prompt.render());
                } else {
                    let text = SystemPrompt::render_update(&change.sections);
                    if !text.is_empty() {
                        held.push(text);
                    }
                }
            }
            Message::User(UserMessage { content, images, .. }) => {
                turns.close_tool_results(&mut pending);
                let text = if images.is_empty() || request.takes_images {
                    images.iter().for_each(|image| turns.push("user", image_block(image)));
                    content.clone()
                } else {
                    with_note(content, USER_IMAGES_OMITTED)
                };
                if !text.trim().is_empty() {
                    turns.push("user", text_block(&text));
                }
            }
            Message::ToolResult(result) => {
                let Some(position) = pending.iter().position(|id| *id == result.tool_call_id) else {
                    continue;
                };
                pending.remove(position);
                turns.push_result(result, request.takes_images);
            }
            Message::Assistant(answer) => {
                turns.close_tool_results(&mut pending);
                let (blocks, calls) = answer_blocks(answer, provider, model);
                if blocks.is_empty() {
                    continue;
                }
                turns.release(&mut held);
                for block in blocks {
                    turns.push("assistant", block);
                }
                pending = calls;
            }
        }
    }
    turns.close_tool_results(&mut pending);
    turns.release(&mut held);
    turns.mark_end_cached();
    (system, turns.turns)
}

/// 以 API 接受发回的形式表示的回答中的块，以及回答发出的工具调用的 id；
/// 空的失败或中止尝试对模型没有任何内容，返回空。thinking 连同其签名原样发回给生成它的 `provider`
/// 与 `model`；签名到达前就被截断的块不能发回，失败或中止的回答末尾的 thinking 也不发回。
fn answer_blocks(answer: &AssistantMessage, provider: &str, model: &str) -> (Vec<Value>, Vec<String>) {
    let thinking_goes_back = answer.provider == provider && answer.model == model;
    let mut blocks = Vec::new();
    let mut calls = Vec::new();
    for block in &answer.content {
        match block {
            ContentBlock::Text { text: written } => {
                if !written.trim().is_empty() {
                    blocks.push(text_block(written));
                }
            }
            ContentBlock::Thinking { thinking, signature } => {
                let Some(signature) = signature.as_deref().filter(|_| thinking_goes_back) else {
                    continue;
                };
                if let Some(data) = signature.strip_prefix(REDACTED) {
                    blocks.push(json!({ "type": "redacted_thinking", "data": data }));
                } else if !signature.is_empty() {
                    blocks.push(json!({ "type": "thinking", "thinking": thinking, "signature": signature }));
                }
            }
            ContentBlock::ToolCall(call) => {
                // API 接受的是对象；不是对象的参数之前已经被拒绝。
                let input = if call.arguments.is_object() {
                    call.arguments.clone()
                } else {
                    json!({})
                };
                blocks.push(json!({ "type": "tool_use", "id": tool_id(&call.id), "name": call.name, "input": input }));
                calls.push(call.id.clone());
            }
        }
    }
    // 断在 thinking 与后文之间的回答：有的服务端以 400 拒绝以 thinking 结尾的 assistant 消息，
    // 而它一直在对话里，此后的每个请求都会失败。
    let broke_off = matches!(answer.stop_reason, StopReason::Error | StopReason::Aborted);
    while broke_off && blocks.last().is_some_and(is_thinking) {
        blocks.pop();
    }
    (blocks, calls)
}

/// `block` 是不是 thinking，包括脱敏过的。
fn is_thinking(block: &Value) -> bool {
    matches!(block["type"].as_str(), Some("thinking" | "redacted_thinking"))
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

/// 以 API 接受的形式表示的图片，用 base64 编码。
fn image_block(image: &Image) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": image.mime_type, "data": image.data } })
}

/// 调用 `id` 的结果：它的 `content`，为文字或块的列表。
fn tool_result(id: &str, content: impl Into<Value>, is_error: bool) -> Value {
    json!({ "type": "tool_result", "tool_use_id": tool_id(id), "content": content.into(), "is_error": is_error })
}

/// API 接受的形式的工具调用 id：字母、数字、`_` 与 `-`，最多 64 个字符：其他 provider 的回答中的 id
/// 可能含有别的字符（pi: `normalizeToolCallId`）。
fn tool_id(id: &str) -> String {
    let mut id = api_identifier(id);
    // 现在只有 ASCII，所以一个字节就是一个字符。
    id.truncate(64);
    id
}

#[cfg(test)]
mod tests;
