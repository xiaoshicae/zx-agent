//! 会话文件的各测试共用的设施：头部、回答、会话记录投影出的文本，以及由单个文件的存储创建或打开的、
//! 该文件中的会话记录。

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use zx_core::transcript::{Transcript, TranscriptHeader};

use super::JsonlStore;
use super::file::read_header;
use crate::builtin::ai::{AssistantMessage, ContentBlock, Message, StopReason, UserMessage};

pub(super) fn header() -> TranscriptHeader {
    TranscriptHeader::new(Path::new("/tmp"))
}

pub(super) fn assistant(text: &str) -> Message {
    let message = AssistantMessage::new(
        "p",
        "m",
        StopReason::Stop,
        vec![ContentBlock::Text { text: text.into() }],
    );
    Message::Assistant(message)
}

pub(super) fn texts(transcript: &Transcript) -> Vec<String> {
    transcript
        .messages()
        .iter()
        .map(|message| match message {
            Message::System(system) => format!("system:{}", system.sections.len()),
            Message::User(UserMessage { content, .. }) => content.clone(),
            Message::Assistant(answer) => answer.text(),
            Message::ToolResult(result) => result.content.clone(),
        })
        .collect()
}

/// 文件 `path` 中的新会话记录，由只管这一个文件的存储创建。
pub(super) async fn create_file(path: &Path) -> Result<Transcript> {
    Transcript::create(Arc::new(JsonlStore::file(path)), header()).await
}

/// 文件 `path` 中的会话记录，由另一个只管这一个文件的存储以追加方式打开，就像另一个进程打开它一样。
pub(super) async fn open_file(path: &Path) -> Result<Transcript> {
    let id = read_header(path)?.id;
    Transcript::open(Arc::new(JsonlStore::file(path)), &id).await
}
