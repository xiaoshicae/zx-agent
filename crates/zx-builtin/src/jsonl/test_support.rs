//! What the tests of session files share: a header, an answer, the texts a transcript
//! projects, and the transcript of one file, created or opened by the store of that file.

use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use zx_core::transcript::{Transcript, TranscriptHeader};

use super::JsonlStore;
use super::file::read_header;
use crate::ai::{AssistantMessage, ContentBlock, Message, StopReason, UserMessage};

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

/// A new transcript in the file `path`, made by the store of that one file.
pub(super) async fn create_file(path: &Path) -> Result<Transcript> {
    Transcript::create(Arc::new(JsonlStore::file(path)), header()).await
}

/// The transcript in the file `path`, opened for appending by a store of that one file of its
/// own, as another process would open it.
pub(super) async fn open_file(path: &Path) -> Result<Transcript> {
    let id = read_header(path)?.id;
    Transcript::open(Arc::new(JsonlStore::file(path)), &id).await
}
