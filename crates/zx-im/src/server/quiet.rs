//! 不必再说什么的结束：运行的最后一个调用已经是它要说的，或者说明了现在没有可说的。

use serde_json::{Value, json};
use zx_ai::Message;
use zx_core::Session;
use zx_core::transcript::{Entry, EntryKind};

/// 工具结果的 `details` 中说明运行就此安静结束的键。
const QUIET: &str = "quiet";

/// 让运行就此安静结束的工具放进其结果 [`details`](zx_core::tools::ToolOutput::details) 的内容：向人提问，
/// 或约了以后再看。
pub(crate) fn quiet_details() -> Value {
    json!({QUIET: true})
}

/// `session` 是不是以这样的调用结尾。
pub(super) fn last_call_ends_quietly(session: &Session) -> bool {
    let quiet = session.with_transcript(|transcript| transcript.entries().iter().rev().find_map(is_quiet));
    // 读不到记录的会话已经关闭：照常说明运行怎样结束。
    quiet.ok().flatten().unwrap_or(false)
}

/// `entry` 是不是这样的调用的结果；它不是对话里的消息时为 `None`。
fn is_quiet(entry: &Entry) -> Option<bool> {
    let EntryKind::Message(entry) = &entry.kind else {
        return None;
    };
    Some(match &entry.message {
        Message::ToolResult(result) => result.details == Some(quiet_details()),
        Message::User(_) | Message::Assistant(_) | Message::System(_) => false,
    })
}
