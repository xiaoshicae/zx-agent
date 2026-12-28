//! 会话记录各模块的单元测试共用的东西：一个头部、消息、会话记录投影出的文本、
//! 一次摘要的开始记录与摘要、记录去向由测试决定的存储，以及总是失败的 sink。
//! crate 中其余的测试经 `crate::transcript::...` 使用 [`FailingSink`] 与 [`TestStore`]。

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, mpsc};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use super::{
    CompactionStartedEntry, CompactionSummary, LoadedTranscript, SummarizedBy, SummaryFact, Transcript,
    TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore,
};
use crate::ai::{AssistantMessage, ContentBlock, Message, StopReason, UserMessage};
use crate::sync::lock;

/// [`TestStore`] 的记录去往哪里。
enum Destination {
    /// 每条记录及其换行，像文件那样在阻塞线程上写入一个 sink。
    Sink(Mutex<Option<Box<dyn Write + Send + Sync>>>),
    /// 每条记录的 `seq` 与 JSON。
    Channel(mpsc::Sender<(u64, String)>),
    /// 哪里都不去：追加都得不到应答。
    Unresponsive,
}

/// 测试用的、只存一份会话记录的存储，记录去向由测试决定：去往一个 sink、一个 channel，或哪里都不去。
/// 它持有会话记录时只打开一次，不读取也不列出任何东西。
pub(crate) struct TestStore {
    destination: Destination,
    held: Mutex<Option<LoadedTranscript>>,
}

impl TestStore {
    fn to(destination: Destination) -> Self {
        Self {
            destination,
            held: Mutex::new(None),
        }
    }

    /// 记录去往 `sink` 的存储：失败或阻塞的 sink 让追加失败或超时。
    /// future 被丢弃的追加不归还 sink，所以之后的追加都失败。
    pub(crate) fn sink(sink: Box<dyn Write + Send + Sync>) -> Self {
        Self::to(Destination::Sink(Mutex::new(Some(sink))))
    }

    /// 把每条记录的 `seq` 与 JSON 发给 `sender` 的存储。
    pub(crate) fn channel(sender: mpsc::Sender<(u64, String)>) -> Self {
        Self::to(Destination::Channel(sender))
    }

    /// 追加从不应答的存储，像一个停止响应的数据库。
    pub(crate) fn unresponsive() -> Self {
        Self::to(Destination::Unresponsive)
    }

    /// 这个存储，持有 `loaded` 供打开一次。
    pub(crate) fn holding(self, loaded: LoadedTranscript) -> Self {
        Self {
            held: Mutex::new(Some(loaded)),
            ..self
        }
    }
}

#[async_trait]
impl TranscriptStore for TestStore {
    async fn create(&self, _header: &TranscriptHeader) -> Result<()> {
        Ok(())
    }

    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        lock(&self.held)
            .take()
            .with_context(|| format!("session {id} is not held, or is open already"))
    }

    async fn append(&self, _id: &str, seq: u64, json: &str) -> Result<()> {
        match &self.destination {
            Destination::Sink(sink) => {
                let mut taken = lock(sink).take().context("an earlier write did not finish")?;
                let line = format!("{json}\n");
                let (taken, written) = tokio::task::spawn_blocking(move || {
                    let written = taken.write_all(line.as_bytes()).and_then(|()| taken.flush());
                    (taken, written)
                })
                .await?;
                *lock(sink) = Some(taken);
                Ok(written?)
            }
            Destination::Channel(sender) => Ok(sender.send((seq, json.to_string()))?),
            Destination::Unresponsive => std::future::pending().await,
        }
    }

    fn close(&self, _id: &str) {}

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        bail!("the records of session {id} are where the test sent them, not in the store")
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        Ok(TranscriptList::new(query, Vec::new(), Vec::new()))
    }
}

/// 带有 `records`（每项是一条记录的 JSON）的会话记录 `header`，像存储读回的那样，供打开或快照使用。
pub(super) fn loaded(header: TranscriptHeader, records: Vec<String>) -> LoadedTranscript {
    LoadedTranscript {
        header,
        records,
        incomplete_tail_bytes: 0,
    }
}

/// `transcript` 的各条记录，每条都与它的存储收到的一样。
pub(super) fn records_of(transcript: &Transcript) -> Vec<String> {
    transcript
        .entries()
        .iter()
        .map(|entry| serde_json::to_string(entry).expect("an entry serializes"))
        .collect()
}

/// 每次写入都失败的 sink，像写满的磁盘。
pub(crate) struct FailingSink;

impl std::io::Write for FailingSink {
    fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("disk full"))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn result_with_details(details: Option<serde_json::Value>) -> Message {
    Message::ToolResult(crate::ai::ToolResultMessage {
        tool_call_id: "c1".into(),
        tool_name: "bash".into(),
        content: "visible".into(),
        images: Vec::new(),
        is_error: false,
        timestamp: 1,
        duration_ms: None,
        details,
        usage: None,
    })
}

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

/// 追加到 `transcript` 的一条旧消息与最新输入；返回它们的条目 ID。
pub(super) async fn seeded(transcript: &mut Transcript) -> (String, String) {
    let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
    let kept = transcript.append_message(Message::user("latest input")).await.unwrap();
    (old, kept)
}

/// 唯一一条事实引用记录 `id` 的摘要。
pub(super) fn summary(id: &str) -> CompactionSummary {
    CompactionSummary {
        facts: vec![SummaryFact {
            text: "The old observation".into(),
            source_entry_ids: vec![id.into()],
        }],
        inferences: vec!["An inference".into()],
        plans: vec!["Continue the task".into()],
    }
}

/// 由模型来做的 `transcript` 的一次摘要的开始记录：从 `first_kept` 起保留，读取它之前的每条记录。
pub(super) fn start(transcript: &Transcript, first_kept: &str) -> CompactionStartedEntry {
    let source_entry_ids = transcript
        .raw_projection()
        .into_iter()
        .take_while(|item| item.entry_id != first_kept)
        .map(|item| item.entry_id)
        .collect();
    CompactionStartedEntry {
        first_kept_entry_id: first_kept.into(),
        kept_input_entry_id: None,
        source_entry_ids,
        by: SummarizedBy::Request {
            instructions: "Summarize".into(),
        },
        input_bytes: 1000,
    }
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
