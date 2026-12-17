//! agent 的斜杠命令：客户端知道会话后用 `available_commands_update` 提供；
//! 提示词以命令开头时运行命令而不是发送提示词：`/name` 给会话命名，`/compact`
//! 摘要对话中较早的部分，自成一个回合。

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    AvailableCommand, AvailableCommandInput, AvailableCommandsUpdate, PromptResponse, SessionId, SessionInfoUpdate,
    SessionUpdate, StopReason, UnstructuredCommandInput,
};
use anyhow::Result;
use zx_agent::Session;
use zx_agent::transcript::TranscriptName;

use super::updates;
use crate::render::preview_text;

/// 给会话命名的命令，不含斜杠。
const NAME: &str = "name";
/// 摘要对话中较早部分的命令，不含斜杠。
const COMPACT: &str = "compact";

/// 属于 agent 命令的提示词。
pub(super) enum Command {
    /// `/name <name>`：给会话命名。
    Name(TranscriptName),
    /// `/compact`：摘要对话中较早的部分。
    Compact,
    /// 缺少所需输入或带了不接受的输入的命令，以及它的用法。
    Invalid(&'static str),
}

/// `text` 以命令开头时要运行的命令：第一个词（含斜杠）是命令名，其余是命令的输入。
/// 其他文本（不论含不含斜杠）都是给模型的提示词。
pub(super) fn parse(text: &str) -> Option<Command> {
    let text = text.trim();
    let (word, input) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    match word.strip_prefix('/')? {
        NAME => Some(match TranscriptName::new(input) {
            Some(name) => Command::Name(name),
            None => Command::Invalid("give the session a name: /name <name>"),
        }),
        COMPACT if input.trim().is_empty() => Some(Command::Compact),
        COMPACT => Some(Command::Invalid("/compact takes no input")),
        _ => None,
    }
}

/// 告诉客户端会话提供哪些命令。
pub(super) fn offer(cx: &ConnectionTo<Client>, session_id: &SessionId) {
    let name = AvailableCommand::new(
        NAME,
        "Name this session; lists show the name instead of the first prompt",
    )
    .input(AvailableCommandInput::Unstructured(UnstructuredCommandInput::new(
        "a name for this session",
    )));
    let compact = AvailableCommand::new(
        COMPACT,
        "Summarize the earlier part of the conversation, which makes room in the model's context",
    );
    updates::send(
        cx,
        session_id,
        SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(vec![name, compact])),
    );
}

/// 给 `session` 命名，客户端 `cx` 称它为 `session_id`。它回答的回合立即结束，不请求模型。
pub(super) async fn name(
    cx: &ConnectionTo<Client>,
    session_id: &SessionId,
    session: &Session,
    name: TranscriptName,
) -> Result<PromptResponse> {
    // 此后 `session/list` 给出的会话标题。
    let title = preview_text(name.as_str());
    session.set_name(name).await?;
    updates::send(
        cx,
        session_id,
        SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title)),
    );
    Ok(PromptResponse::new(StopReason::EndTurn))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(text: &str) -> Option<String> {
        match parse(text)? {
            Command::Name(name) => Some(name.as_str().to_string()),
            Command::Compact => Some("compact".to_string()),
            Command::Invalid(hint) => Some(format!("usage: {hint}")),
        }
    }

    #[test]
    fn a_prompt_that_starts_with_the_name_command_names_the_session() {
        assert_eq!(named("/name 排查 nginx 502").as_deref(), Some("排查 nginx 502"));
        assert_eq!(named("  /name\tfirst\nsecond  ").as_deref(), Some("first second"));
        for without in ["/name", "/name  \n "] {
            let answer = named(without).unwrap();
            assert!(
                answer.starts_with("usage: ") && answer.ends_with("/name <name>"),
                "{answer}"
            );
        }
    }

    #[test]
    fn the_compact_command_takes_no_input() {
        assert!(matches!(parse(" /compact \n"), Some(Command::Compact)));
        assert_eq!(
            named("/compact the first half").as_deref(),
            Some("usage: /compact takes no input")
        );
    }

    #[test]
    fn other_text_is_a_prompt_even_with_a_slash() {
        for prompt in [
            "/named things",
            "/NAME x",
            "name x",
            "//name x",
            "rename with /name x",
            "/compacted",
            "",
        ] {
            assert!(parse(prompt).is_none(), "{prompt:?}");
        }
    }
}
