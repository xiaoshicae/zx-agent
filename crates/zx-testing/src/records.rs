//! 测试写入或读回的消息与记录：测试需要的各种形状的回答、用于简洁断言的消息短文本、
//! 会话从检查点重建出的请求，以及会话文件或程序输出中的 JSON 行。

use std::path::Path;

use serde_json::{Value, json};
use zx_ai::{AssistantMessage, ContentBlock, Message, Request, StopReason, ToolCall, Usage, UserMessage};
use zx_core::transcript::{CustomMessage, CustomType, EntryKind, Transcript};

/// 一个透明像素的 PNG，base64 编码：测试附在消息里的图片。
pub const ONE_PIXEL_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// 以 `arguments` 调用 `tool` 的调用 `id`，与回答中的写法一样。
pub fn tool_call_block(id: &str, tool: &str, arguments: Value) -> ContentBlock {
    ContentBlock::ToolCall(ToolCall {
        id: id.into(),
        name: tool.into(),
        arguments,
        arguments_error: None,
    })
}

/// 不带参数调用 `tool` 的调用 `c`，与只读取调用输出的钩子收到的一样。
pub fn tool_call(tool: &str) -> ToolCall {
    ToolCall {
        id: "c".into(),
        name: tool.into(),
        arguments: json!({}),
        arguments_error: None,
    }
}

/// 自定义类型 `name`（非空白），与扩展给自己的记录起名的方式一样。
pub fn custom_type(name: &str) -> CustomType {
    CustomType::new(name).unwrap()
}

/// 一条自定义类型为 `note`、文本为 `text` 的消息，向用户显示，详情为 `{"n": 1}`，与扩展发出的一样。
pub fn note(text: &str) -> CustomMessage {
    CustomMessage {
        custom_type: custom_type("note"),
        content: text.into(),
        display: true,
        details: Some(json!({"n": 1})),
    }
}

/// 由 `provider` 与 `model` 给出的回答，以调用 `c1` 请求用 `arguments` 调用 `tool`，
/// 在调用执行前被截断：这是崩溃在会话文件里留下的形状。
pub fn tool_call_answer(provider: &str, model: &str, tool: &str, arguments: Value) -> Message {
    Message::Assistant(AssistantMessage::new(
        provider,
        model,
        StopReason::ToolUse,
        vec![tool_call_block("c1", tool, arguments)],
    ))
}

/// 一个完成的回答，报告了 `input` 个提示词 token 与 10 个输出 token，就像长对话的最后一个回答那样。
pub fn answer_reporting(input: u64) -> Message {
    Message::Assistant(AssistantMessage {
        usage: Usage {
            input,
            output: 10,
            total_tokens: input + 10,
            ..Usage::default()
        },
        ..AssistantMessage::new(
            "p",
            "m",
            StopReason::Stop,
            vec![ContentBlock::Text { text: "noted".into() }],
        )
    })
}

/// 引用 `id` 的摘要，以模型回答摘要请求时的 JSON 表示。
pub fn summary_json(id: &str) -> String {
    json!({"facts":[{"text":"Old observation","sourceEntryIds":[id]}],"inferences":["A guess"],"plans":["Continue"]})
        .to_string()
}

/// 摘要请求 `request` 所读内容的摘要，引用它读到的第一条记录，格式同 [`summary_json`]。
pub fn summary_of_the_source(request: &Request) -> String {
    let Some(Message::User(UserMessage { content, .. })) = request.messages.last() else {
        panic!("a summary request ends with its input");
    };
    let records: Vec<Value> = serde_json::from_str(content).unwrap();
    summary_json(records[0]["entryId"].as_str().unwrap())
}

/// 会话中请求检查点的 ID，按顺序排列。
pub fn request_ids(transcript: &Transcript) -> Vec<String> {
    transcript
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::RequestStarted(_) => Some(entry.id.clone()),
            _ => None,
        })
        .collect()
}

/// 会话中的每个请求，从检查点重建，按顺序排列。
pub fn replayed_requests(transcript: &Transcript) -> Vec<Request> {
    request_ids(transcript)
        .iter()
        .map(|id| transcript.replay_request(id).unwrap().1)
        .collect()
}

/// 每条消息的短文本，用于简洁的断言。
pub fn summarize(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| match message {
            Message::System(system) => {
                let names: Vec<&str> = system.sections.iter().map(|change| change.name.as_str()).collect();
                format!("system:{}", names.join(","))
            }
            Message::User(UserMessage { content, .. }) => format!("user:{content}"),
            Message::Assistant(assistant) => {
                let calls: Vec<String> = assistant.tool_calls().map(|c| c.id.clone()).collect();
                if calls.is_empty() {
                    format!("assistant:{}", assistant.text())
                } else {
                    format!("assistant:calls[{}]", calls.join(","))
                }
            }
            Message::ToolResult(result) => {
                format!(
                    "tool:{}={}{}",
                    result.tool_call_id,
                    result.content,
                    if result.is_error { "!" } else { "" }
                )
            }
        })
        .collect()
}

/// `text` 的每一行解析为 JSON，与读取 JSON 行输出的方式一样。
pub fn json_lines(text: &str) -> Vec<Value> {
    text.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

/// 会话文件的每一行，已解析。
pub fn read_lines(path: &Path) -> Vec<Value> {
    json_lines(&std::fs::read_to_string(path).unwrap())
}
