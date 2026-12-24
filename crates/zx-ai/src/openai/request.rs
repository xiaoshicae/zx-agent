//! Chat Completions 请求的 JSON 请求体、随每个请求记录的转换选项，
//! 以及为请求审计由这些选项重建的请求体（pi: transform-messages.ts）。

use std::borrow::Cow;

use serde_json::{Value, json};

use crate::openai::accumulate::REASONING_TEXT_FIELDS;
use crate::openai::config::{BodyOptions, ReasoningFormat};
use crate::provider::{
    EMPTY_TOOL_RESULT, MISSING_TOOL_RESULT, TOOL_IMAGES_OMITTED, USER_IMAGES_OMITTED, record_options, recorded_options,
    with_note,
};
use crate::{
    AssistantMessage, ContentBlock, Image, Message, Reasoning, Request, SystemPrompt, SystemUpdates, ToolResultMessage,
    UserMessage,
};

/// 本转换在记录的选项中的名字。
const FORMAT: &str = "openai-chat-completions";
/// 本转换在记录的选项中的版本，只重放这一个版本。
const VERSION: u32 = 3;

/// 返回了图片而没有文字的工具调用的结果，其图片放在各结果之后（pi: openai-completions）。
const SEE_ATTACHED: &str = "(see attached image)";

/// 携带工具结果图片的用户消息的开头文字；工具消息本身不能携带图片（pi: openai-completions）。
const ATTACHED_IMAGES: &str = "Attached image(s) from tool result:";

/// 随每个请求记录的 `options`。
pub(crate) fn provider_options(options: &BodyOptions) -> Value {
    record_options(FORMAT, VERSION, options).expect("strings, numbers, booleans and a JSON map serialize")
}

/// 为请求审计，由记录的请求与随它记录的 provider 选项重建 Chat Completions 请求的 JSON 请求体。
/// 其中没有凭据、URL 与 HTTP 头部。拒绝其他转换、本版本以外的任何版本以及它不认识的选项，
/// 而不是套用另一种转换。
pub fn replay_body(request: &Request, provider: &str, provider_options: &Value) -> anyhow::Result<Value> {
    let options: BodyOptions = recorded_options(FORMAT, VERSION, provider_options).map_err(anyhow::Error::msg)?;
    options.check()?;
    Ok(build_body(request, &options, provider))
}

/// 发给 `provider` 的流式 Chat Completions 请求的 JSON 请求体，`provider` 是记录其回答所用的名字。
pub(crate) fn build_body(request: &Request, options: &BodyOptions, provider: &str) -> Value {
    let messages = convert_messages(request, options, provider);

    let mut body = json!({
        "model": request.model,
        "messages": messages,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(
            request
                .tools
                .iter()
                .map(|tool| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": tool.name,
                            "description": tool.description,
                            "parameters": tool.parameters,
                        }
                    })
                })
                .collect(),
        );
    }
    if let Some(max_tokens) = request.max_tokens {
        body[options.max_tokens_field.name()] = json!(max_tokens);
    }
    if options.prompt_cache_key
        && let Some(key) = &request.cache_key
    {
        body["prompt_cache_key"] = json!(key);
    }
    // 构建 provider 时已检查：没有一个会替换上面设置的字段。
    for (field, value) in &options.extra_fields {
        body[field.as_str()] = value.clone();
    }
    // 放在额外字段之后；不带级别的请求原样发送额外字段。
    if let Some(reasoning) = request.reasoning {
        apply_reasoning(&mut body, reasoning, options.reasoning_format);
    }
    body
}

/// 按 `format` 把 `reasoning` 写进 `body`。格式的字段只由级别决定，
/// 所以先去掉额外字段放在那里的值（[`ReasoningFormat`]）。
fn apply_reasoning(body: &mut Value, reasoning: Reasoning, format: ReasoningFormat) {
    if let Some(sent) = body.as_object_mut() {
        for field in format.fields() {
            sent.remove(*field);
        }
    }
    let level = reasoning.as_str();
    match (format, reasoning) {
        (ReasoningFormat::Effort, Reasoning::Off) => {}
        (ReasoningFormat::Effort, _) => body["reasoning_effort"] = json!(level),
        (ReasoningFormat::Thinking, Reasoning::Off) => body["thinking"] = json!({"type": "disabled"}),
        (ReasoningFormat::Thinking, _) => {
            body["thinking"] = json!({"type": "enabled"});
            body["reasoning_effort"] = json!(level);
        }
        (ReasoningFormat::ReasoningObject, Reasoning::Off) => body["reasoning"] = json!({"effort": "none"}),
        (ReasoningFormat::ReasoningObject, _) => body["reasoning"] = json!({"effort": level}),
    }
}

/// 转换会话记录，保持工具调用与结果成对。
///
/// provider 拒绝没有结果的工具调用，也拒绝没有对应调用的结果。
/// 在两者之间被取消的运行会留下这样的缺口，所以缺少的结果补一个占位，不匹配的结果丢弃。
///
/// 推理只发回给生成它的 provider 与模型。system 消息按 `options.system_updates` 处理。
/// 工具消息只接受文字，所以工具结果的图片放在各结果之后的一条单独的用户消息中；对不接受图片的模型，
/// 用一段说明代替图片。
fn convert_messages(request: &Request, options: &BodyOptions, provider: &str) -> Vec<Value> {
    let (messages, model) = (&request.messages, request.model.as_str());
    let mut out = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut attached: Vec<Value> = Vec::new();
    let inline = options.system_updates == SystemUpdates::Inline;
    if !inline {
        let prompt = SystemPrompt::from_transcript(messages);
        if !prompt.is_empty() {
            out.push(json!({ "role": "system", "content": prompt.render() }));
        }
    }
    // 内联模式：到目前为止的提示词；第一条 system 消息完整发送。
    let mut prompt = SystemPrompt::default();
    for message in messages {
        match message {
            Message::System(_) if !inline => {}
            Message::System(system) => {
                close_tool_results(&mut out, &mut pending, &mut attached);
                let first = prompt.is_empty();
                prompt.apply(&system.sections);
                let text = if first {
                    prompt.render()
                } else {
                    SystemPrompt::render_update(&system.sections)
                };
                if !text.is_empty() {
                    out.push(json!({ "role": "system", "content": text }));
                }
            }
            Message::ToolResult(result) => {
                let Some(position) = pending.iter().position(|id| *id == result.tool_call_id) else {
                    continue;
                };
                pending.remove(position);
                let content = tool_result_text(result, request.takes_images);
                out.push(json!({ "role": "tool", "tool_call_id": result.tool_call_id, "content": content }));
                if request.takes_images {
                    attached.extend(result.images.iter().map(image_part));
                }
            }
            Message::User(UserMessage { content, images, .. }) => {
                close_tool_results(&mut out, &mut pending, &mut attached);
                let content = user_content(content, images, request.takes_images);
                out.push(json!({ "role": "user", "content": content }));
            }
            Message::Assistant(assistant) => {
                close_tool_results(&mut out, &mut pending, &mut attached);
                if let Some((entry, calls)) = assistant_entry(assistant, provider, model) {
                    pending = calls;
                    out.push(entry);
                }
            }
        }
    }
    close_tool_results(&mut out, &mut pending, &mut attached);
    if options.fill_missing_reasoning {
        fill_missing_reasoning(&mut out);
    }
    out
}

/// assistant 消息的请求体条目及其发出的工具调用的 id；空的失败或中止尝试对模型没有任何内容，
/// 返回空。
fn assistant_entry(assistant: &AssistantMessage, provider: &str, model: &str) -> Option<(Value, Vec<String>)> {
    let text = assistant.text();
    let calls: Vec<_> = assistant.tool_calls().collect();
    if text.is_empty() && calls.is_empty() {
        return None;
    }
    let mut entry = json!({
        "role": "assistant",
        "content": if text.is_empty() { Value::Null } else { Value::String(text) },
    });
    if let Some((field, reasoning)) = replayed_reasoning(assistant, provider, model) {
        entry[field] = Value::String(reasoning);
    }
    if !calls.is_empty() {
        entry["tool_calls"] = calls
            .iter()
            .map(|call| {
                json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments.to_string() },
                })
            })
            .collect();
    }
    Some((entry, calls.into_iter().map(|call| call.id.clone()).collect()))
}

/// 随 assistant 消息发回的推理：它所在的字段与文字。推理只对生成它的模型有意义。
fn replayed_reasoning(assistant: &AssistantMessage, provider: &str, model: &str) -> Option<(&'static str, String)> {
    if assistant.provider != provider || assistant.model != model {
        return None;
    }
    let mut blocks = assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Thinking { thinking, signature } if !thinking.trim().is_empty() => {
                Some((signature.as_deref(), thinking.as_str()))
            }
            _ => None,
        })
        .peekable();
    let (signature, _) = *blocks.peek()?;
    let field = REASONING_TEXT_FIELDS
        .into_iter()
        .find(|field| signature == Some(*field))?;
    let text: Vec<&str> = blocks.map(|(_, text)| text).collect();
    Some((field, text.join("\n")))
}

/// 一旦某条 assistant 消息带有 `reasoning_content` 字段，就给每条 assistant 消息都加上它，
/// 没有推理的为空：thinking 模式的服务端可能拒绝只有部分回答带推理的历史（docs/CONFIGURATION.md
/// 中的 provider 示例引用了这样的拒绝）。
fn fill_missing_reasoning(messages: &mut [Value]) {
    const FIELD: &str = "reasoning_content";
    if !messages.iter().any(|message| message.get(FIELD).is_some()) {
        return;
    }
    for message in messages.iter_mut().filter(|message| message["role"] == "assistant") {
        if message.get(FIELD).is_none() {
            message[FIELD] = json!("");
        }
    }
}

/// 结束一串工具结果：为 `pending` 中每个没有结果的调用补一个占位，然后把各结果的图片 `attached`
/// 放进一条用户消息。
fn close_tool_results(out: &mut Vec<Value>, pending: &mut Vec<String>, attached: &mut Vec<Value>) {
    for id in pending.drain(..) {
        out.push(json!({ "role": "tool", "tool_call_id": id, "content": MISSING_TOOL_RESULT }));
    }
    if !attached.is_empty() {
        let mut parts = vec![json!({ "type": "text", "text": ATTACHED_IMAGES })];
        parts.append(attached);
        out.push(json!({ "role": "user", "content": parts }));
    }
}

/// 用户消息的内容：它的文字，或先图片后文字；对不接受图片的模型，是文字加上代替图片的说明。
fn user_content(text: &str, images: &[Image], takes_images: bool) -> Value {
    if images.is_empty() {
        return json!(text);
    }
    if !takes_images {
        return json!(with_note(text, USER_IMAGES_OMITTED));
    }
    let mut parts: Vec<Value> = images.iter().map(image_part).collect();
    if !text.trim().is_empty() {
        parts.push(json!({ "type": "text", "text": text }));
    }
    Value::Array(parts)
}

/// 工具消息为 `result` 携带的文字：对不接受图片的模型，用一段说明代替其中的图片。
fn tool_result_text(result: &ToolResultMessage, takes_images: bool) -> Cow<'_, str> {
    match (result.content.is_empty(), result.images.is_empty()) {
        (_, false) if !takes_images => Cow::Owned(with_note(&result.content, TOOL_IMAGES_OMITTED)),
        (true, false) => Cow::Borrowed(SEE_ATTACHED),
        (true, true) => Cow::Borrowed(EMPTY_TOOL_RESULT),
        (false, _) => Cow::Borrowed(&result.content),
    }
}

/// 以 data URL 表示的图片内容片段。
fn image_part(image: &Image) -> Value {
    let url = format!("data:{};base64,{}", image.mime_type, image.data);
    json!({ "type": "image_url", "image_url": { "url": url } })
}

#[cfg(test)]
mod tests;
