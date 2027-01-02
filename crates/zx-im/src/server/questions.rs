//! 会话记录里的提问：运行以一个提问结束时，问题本身就是它要说的，不再另说什么。

use serde_json::{Value, json};
use zx_ai::Message;
use zx_core::Session;
use zx_core::transcript::{Entry, EntryKind};

/// 工具结果的 `details` 中说明它提了问的键。
const ASKED: &str = "asked";

/// 向人提问的工具放进其结果 [`details`](zx_core::tools::ToolOutput::details) 的内容。
pub(crate) fn question_details() -> Value {
    json!({ASKED: true})
}

/// `session` 是不是以一个提问结尾：回答会作为新消息到来。
pub(super) fn ends_with_a_question(session: &Session) -> bool {
    let asked = session.with_transcript(|transcript| transcript.entries().iter().rev().find_map(asks));
    // 读不到记录的会话已经关闭：照常说明运行怎样结束。
    asked.ok().flatten().unwrap_or(false)
}

/// `entry` 是不是一个提问；它不是对话里的消息时为 `None`。
fn asks(entry: &Entry) -> Option<bool> {
    let EntryKind::Message(entry) = &entry.kind else {
        return None;
    };
    Some(match &entry.message {
        Message::ToolResult(result) => result.details == Some(question_details()),
        Message::User(_) | Message::Assistant(_) | Message::System(_) => false,
    })
}
