//! What the unit tests of the transcript's modules share: a header, messages, the texts a
//! transcript projects, a compaction's plan and summary, a store whose records go where the
//! test says, and a sink that always fails. The rest of the crate's tests reach
//! [`FailingSink`] and [`TestStore`] as `crate::transcript::...`.

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, mpsc};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;

use super::{
    CompactionPlan, CompactionSummary, LoadedTranscript, SummarizedBy, SummaryFact, Transcript, TranscriptHeader,
    TranscriptList, TranscriptQuery, TranscriptStore,
};
use crate::ai::{AssistantMessage, ContentBlock, Message, StopReason, UserMessage};
use crate::sync::lock;

/// Where the records of a [`TestStore`] go.
enum Destination {
    /// Each record and its newline, written to a sink on a blocking thread as a file would be.
    Sink(Mutex<Option<Box<dyn Write + Send + Sync>>>),
    /// Each record's `seq` and JSON.
    Channel(mpsc::Sender<(u64, String)>),
    /// Nowhere: no append answers.
    Unresponsive,
}

/// A store of one transcript for tests, whose records go where the test says: to a sink, to a
/// channel, or nowhere. It opens the transcript it holds, if any, once, and reads and lists
/// nothing.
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

    /// A store whose records go to `sink`: a sink that fails or blocks makes the append fail
    /// or time out. An append whose future is dropped keeps the sink, so later appends fail.
    pub(crate) fn sink(sink: Box<dyn Write + Send + Sync>) -> Self {
        Self::to(Destination::Sink(Mutex::new(Some(sink))))
    }

    /// A store that sends each record's `seq` and JSON to `sender`.
    pub(crate) fn channel(sender: mpsc::Sender<(u64, String)>) -> Self {
        Self::to(Destination::Channel(sender))
    }

    /// A store whose appends never answer, like a database that stopped responding.
    pub(crate) fn unresponsive() -> Self {
        Self::to(Destination::Unresponsive)
    }

    /// This store, holding `loaded` to open once.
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

/// The transcript `header` with `records`, each a record's JSON, as a store would read it
/// back, for opening or a snapshot.
pub(super) fn loaded(header: TranscriptHeader, records: Vec<String>) -> LoadedTranscript {
    LoadedTranscript {
        header,
        records,
        incomplete_tail_bytes: 0,
    }
}

/// The records of `transcript`, each as its store was given it.
pub(super) fn records_of(transcript: &Transcript) -> Vec<String> {
    transcript
        .entries()
        .iter()
        .map(|entry| serde_json::to_string(entry).expect("an entry serializes"))
        .collect()
}

/// A sink whose every write fails, like a full disk.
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

/// An old message and the latest input, appended to `transcript`; returns their entry IDs.
pub(super) async fn seeded(transcript: &mut Transcript) -> (String, String) {
    let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
    let kept = transcript.append_message(Message::user("latest input")).await.unwrap();
    (old, kept)
}

/// A summary whose one fact cites the record `id`.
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

/// A compaction of `transcript` that the model summarizes, keeping from `first_kept` and reading
/// every record before it.
pub(super) fn plan(transcript: &Transcript, first_kept: &str) -> CompactionPlan {
    let source_entry_ids = transcript
        .raw_projection()
        .into_iter()
        .take_while(|item| item.entry_id != first_kept)
        .map(|item| item.entry_id)
        .collect();
    CompactionPlan {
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
