//! Where transcripts are kept: the store interface, what a store reads back, and what a
//! listing asks for and returns (pi: `SessionManager.list`, `findMostRecentSession`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;

use super::{Entry, Transcript, TranscriptHeader, TranscriptName};
use crate::ai::{Message, UserMessage, UserMessageKind};

/// Where transcripts are kept, each by its ID: memory ([`MemoryStore`](super::MemoryStore)),
/// files (`JsonlStore` of the zx-builtin crate), or a backend of the host's, such as a
/// database.
///
/// A store keeps each transcript's header and its records in order, without interpreting
/// them: [`Transcript`] checks them, and it is the only caller of [`append`](Self::append)
/// and [`close`](Self::close). A [`create`](Self::create) or [`open`](Self::open) that
/// succeeds makes the caller the transcript's writer, which appends one record at a time and
/// calls `close` once, when it is dropped; one that fails or is dropped is never closed.
/// After an append fails, times out or is dropped, the writer appends nothing more, since
/// the store may hold part of that record. An implementation guarantees:
///
/// - `append` returns only once the record is stored.
/// - A record whose `seq` the transcript already has is refused, never overwritten
///   ([`check_seq`] checks it against the next one), so the transcript never forks.
/// - A second writer fails: `open` refuses it while the transcript has a writer, or, with a
///   unique key on the transcript's ID and `seq` instead, of two writers the one that
///   appends a `seq` second fails.
/// - `create` and `open` make the caller the writer after their last `.await`, so that one
///   dropped while it waits leaves no writer behind.
///
/// # Example
///
/// A transcript created in a store, written, and continued later from the same store:
///
/// ```
/// use std::path::Path;
/// use std::sync::Arc;
///
/// use zx_ai::Message;
/// use zx_core::transcript::{MemoryStore, Transcript, TranscriptHeader, TranscriptQuery, TranscriptStore};
///
/// # #[tokio::main]
/// # async fn main() -> anyhow::Result<()> {
/// let store = Arc::new(MemoryStore::default());
/// let header = TranscriptHeader::new(Path::new("."));
/// let mut transcript = Transcript::create(store.clone(), header).await?;
/// transcript.append_message(Message::user("check the disk")).await?;
/// let id = transcript.header().id.clone();
/// // One writer at a time: the transcript is let go before it is opened again.
/// drop(transcript);
///
/// let continued = Transcript::open(store.clone(), &id).await?;
/// assert_eq!(continued.messages().len(), 1);
/// assert_eq!(store.list(&TranscriptQuery::default()).await?.transcripts[0].id, id);
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait TranscriptStore: Send + Sync {
    /// Store `header` as a new transcript, without records, with the caller as its writer.
    /// Fails when a transcript with that ID exists already.
    async fn create(&self, header: &TranscriptHeader) -> Result<()>;

    /// Read transcript `id` back, with the caller as its writer from now on: its header and
    /// records, for [`Transcript::open`]. Fails when there is no such transcript, or it has a
    /// writer that the store knows of.
    async fn open(&self, id: &str) -> Result<LoadedTranscript>;

    /// Store record `seq`, whose JSON is `json`, after every earlier record of transcript
    /// `id`, and return only once it is stored. Must fail, rather than overwrite, when the
    /// transcript has a record with that `seq` already: two writers would otherwise fork it.
    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()>;

    /// Let go of transcript `id`: its writer is done with it. Called from a `Drop`, so it does
    /// not wait for anything slow.
    fn close(&self, id: &str);

    /// Read transcript `id` without becoming its writer, also while another writer has it
    /// open: a snapshot, for [`Transcript::snapshot`]. Fails when there is no such transcript.
    async fn read(&self, id: &str) -> Result<LoadedTranscript>;

    /// The headers of the transcripts `query` asks for, the most recently started first and
    /// no more than its limit: what a host that keeps an index of its transcripts reads,
    /// without their records. An implementation gives every header it can read to
    /// [`TranscriptQuery::arrange_headers`] and returns the result: that leaves out the
    /// transcripts of another format, which cannot be opened, and a header that cannot be read
    /// is left out by the store; [`list`](Self::list) reports both. The default reads every
    /// transcript `list` names; a store that can read headers alone does so instead.
    async fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let listed = self
            .list(&TranscriptQuery {
                limit: None,
                ..query.clone()
            })
            .await?;
        let mut headers = Vec::with_capacity(listed.transcripts.len());
        for transcript in listed.transcripts {
            // A transcript gone since the listing has no header to give.
            if let Ok(loaded) = self.read(&transcript.id).await {
                headers.push(loaded.header);
            }
        }
        Ok(query.arrange_headers(headers))
    }

    /// The transcripts `query` asks for, most recently active first and no more than its
    /// limit, as [`TranscriptList::new`] arranges them; [`TranscriptList::replay`] lists
    /// transcripts read whole. One being written is listed as of now.
    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList>;
}

/// Refuse record `seq` unless it is the one a store expects next, `expected`: a store keeps
/// the records in order and never overwrites one.
pub fn check_seq(seq: u64, expected: u64) -> Result<()> {
    ensure!(
        seq == expected,
        "record {seq} is out of order: the store expects record {expected}"
    );
    Ok(())
}

/// A stored transcript as its store reads it back, for [`Transcript::open`] and
/// [`Transcript::snapshot`].
#[derive(Clone, Debug)]
pub struct LoadedTranscript {
    pub header: TranscriptHeader,
    /// Every record's JSON, in `seq` order.
    pub records: Vec<String>,
    /// Bytes of an incomplete final record that the store left out, such as a line that a
    /// crash cut short; zero when there was none.
    pub incomplete_tail_bytes: usize,
}

/// Which transcripts a listing returns. The default asks for every transcript.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptQuery {
    /// Only transcripts started in this working directory, compared as the header records
    /// it: the absolute path that [`Agent::create_session`](crate::Agent::create_session) made
    /// of the directory it was given.
    pub cwd: Option<PathBuf>,
    /// Only transcripts that carry each of these labels with the same value.
    pub labels: BTreeMap<String, String>,
    /// At most this many transcripts: in a listing the most recently active ones, among
    /// [`TranscriptStore::headers`] the most recently started ones.
    pub limit: Option<usize>,
}

impl TranscriptQuery {
    /// Whether a transcript with `header` is one the query asks for, whatever the limit.
    pub fn matches(&self, header: &TranscriptHeader) -> bool {
        self.cwd
            .as_ref()
            .is_none_or(|cwd| header.cwd == cwd.display().to_string())
            && self
                .labels
                .iter()
                .all(|(name, value)| header.labels.get(name) == Some(value))
    }

    /// The `headers` that match and are of the current format, the most recently started
    /// first, then by ID, and no more than the limit: what [`TranscriptStore::headers`]
    /// returns. A transcript of another format ([`TranscriptHeader::check_version`]) cannot be
    /// opened, so it is left out here, whatever the store read.
    pub fn arrange_headers(&self, mut headers: Vec<TranscriptHeader>) -> Vec<TranscriptHeader> {
        headers.retain(|header| header.check_version().is_ok() && self.matches(header));
        headers.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| a.id.cmp(&b.id)));
        if let Some(limit) = self.limit {
            headers.truncate(limit);
        }
        headers
    }

    /// `transcripts`, each of which matches, in the order and number [`TranscriptList::new`]
    /// gives.
    fn arrange(&self, mut transcripts: Vec<ListedTranscript>) -> Vec<ListedTranscript> {
        // Newest first: a transcript started in the millisecond another was last written to is
        // the newer one. The ID breaks the ties left, so the order does not depend on the
        // store's.
        transcripts.sort_by(|a, b| {
            b.last_activity_ms
                .cmp(&a.last_activity_ms)
                .then_with(|| b.started_ms.cmp(&a.started_ms))
                .then_with(|| a.id.cmp(&b.id))
        });
        if let Some(limit) = self.limit {
            transcripts.truncate(limit);
        }
        transcripts
    }
}

/// One transcript in a listing (pi: `SessionInfo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedTranscript {
    /// The ID from the header.
    pub id: String,
    /// The working directory the transcript was started in.
    pub cwd: String,
    /// When the transcript was created, in milliseconds since the Unix epoch.
    pub started_ms: u64,
    /// When the last record was written; the start for a transcript without records.
    pub last_activity_ms: u64,
    /// User and assistant messages in the model's context.
    pub message_count: usize,
    /// The first prompt typed, as typed.
    pub first_prompt: Option<String>,
    /// The name the transcript was given, if any.
    pub name: Option<TranscriptName>,
    /// The labels the transcript was created with.
    pub labels: BTreeMap<String, String>,
}

impl ListedTranscript {
    /// What a listing shows of `transcript`.
    pub fn of(transcript: &Transcript) -> Self {
        let header = transcript.header();
        let first_prompt = transcript.entries().iter().find_map(|entry| {
            let message = entry.projected()?;
            match &*message {
                Message::User(UserMessage {
                    content,
                    kind: UserMessageKind::Prompt,
                    ..
                }) => Some(content.clone()),
                Message::User(_) | Message::System(_) | Message::Assistant(_) | Message::ToolResult(_) => None,
            }
        });
        Self {
            id: header.id.clone(),
            cwd: header.cwd.clone(),
            started_ms: header.timestamp,
            last_activity_ms: transcript.entries().last().map_or(header.timestamp, Entry::timestamp),
            message_count: transcript
                .messages()
                .iter()
                .filter(|message| matches!(message, Message::User(_) | Message::Assistant(_)))
                .count(),
            first_prompt,
            name: transcript.name().cloned(),
            labels: header.labels.clone(),
        }
    }

    /// What a listing shows for the transcript: its name, else its first prompt.
    pub fn title(&self) -> Option<&str> {
        self.name
            .as_ref()
            .map(TranscriptName::as_str)
            .or(self.first_prompt.as_deref())
    }
}

/// A transcript the store holds but could not read, such as a damaged file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unreadable {
    /// Where the store keeps it, in the store's own terms: a file path, for files.
    pub location: String,
    /// Why it could not be read, naming the location: the whole message to report.
    pub error: String,
}

/// What a listing returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptList {
    /// The transcripts asked for, most recently active first.
    pub transcripts: Vec<ListedTranscript>,
    /// What the store found where it looked for those transcripts and could not read; it is
    /// left as it is.
    pub unreadable: Vec<Unreadable>,
}

impl TranscriptList {
    /// The listing `query` asks for, of `transcripts` that each match it (unlike
    /// [`TranscriptQuery::arrange_headers`], it does not filter them): most recently active
    /// first, of those last active at the same moment the one started later first, and no
    /// more of them than the limit; `unreadable` in the order of their locations, so that a
    /// listing does not depend on the order in which the store found what it holds.
    pub fn new(query: &TranscriptQuery, transcripts: Vec<ListedTranscript>, mut unreadable: Vec<Unreadable>) -> Self {
        unreadable.sort_by(|a, b| a.location.cmp(&b.location));
        Self {
            transcripts: query.arrange(transcripts),
            unreadable,
        }
    }

    /// The listing `query` asks for, of the transcripts `loaded`, each of which matches it,
    /// replayed as snapshots ([`Transcript::snapshot`]) off the runtime on a blocking thread:
    /// one that does not replay joins `unreadable`, located by its ID. For a store that reads
    /// its transcripts whole to list them.
    pub async fn replay(
        query: &TranscriptQuery,
        loaded: Vec<LoadedTranscript>,
        mut unreadable: Vec<Unreadable>,
    ) -> Result<Self> {
        let query = query.clone();
        tokio::task::spawn_blocking(move || {
            let mut transcripts = Vec::with_capacity(loaded.len());
            for transcript in loaded {
                let id = transcript.header.id.clone();
                match Transcript::snapshot(transcript) {
                    Ok(snapshot) => transcripts.push(ListedTranscript::of(&snapshot)),
                    Err(error) => unreadable.push(Unreadable {
                        error: format!("session {id}: {error:#}"),
                        location: id,
                    }),
                }
            }
            Self::new(&query, transcripts, unreadable)
        })
        .await
        .context("the replay of a listing stopped")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::transcript::TRANSCRIPT_VERSION;

    fn listed(id: &str, last_activity_ms: u64) -> ListedTranscript {
        ListedTranscript {
            id: id.into(),
            cwd: "/w".into(),
            started_ms: 0,
            last_activity_ms,
            message_count: 0,
            first_prompt: None,
            name: None,
            labels: BTreeMap::new(),
        }
    }

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn a_title_is_the_name_else_the_first_prompt() {
        let mut listed = listed("abc1", 1);
        assert_eq!(listed.title(), None);
        listed.first_prompt = Some("fix the build".into());
        assert_eq!(listed.title(), Some("fix the build"));
        listed.name = TranscriptName::new("build fix");
        assert_eq!(listed.title(), Some("build fix"));
    }

    #[test]
    fn a_query_matches_the_working_directory_and_every_label_it_names() {
        let header = TranscriptHeader {
            labels: labels(&[("tenant", "acme"), ("channel", "web")]),
            ..TranscriptHeader::new(Path::new("/w"))
        };
        let matches = |query: TranscriptQuery| query.matches(&header);

        assert!(matches(TranscriptQuery::default()));
        assert!(matches(TranscriptQuery {
            cwd: Some("/w".into()),
            labels: labels(&[("tenant", "acme")]),
            limit: Some(0),
        }));
        assert!(!matches(TranscriptQuery {
            cwd: Some("/elsewhere".into()),
            ..TranscriptQuery::default()
        }));
        for other in [
            labels(&[("tenant", "other")]),
            labels(&[("tenant", "acme"), ("team", "core")]),
        ] {
            assert!(!matches(TranscriptQuery {
                labels: other,
                ..TranscriptQuery::default()
            }));
        }
    }

    #[test]
    fn arranged_headers_leave_out_the_transcripts_of_another_format() {
        let started = |timestamp, version| TranscriptHeader {
            timestamp,
            version,
            ..TranscriptHeader::new(Path::new("/w"))
        };
        let current = started(1, TRANSCRIPT_VERSION);
        let headers = vec![
            started(3, TRANSCRIPT_VERSION + 1),
            current.clone(),
            started(2, TRANSCRIPT_VERSION - 1),
        ];
        let newest = TranscriptQuery {
            limit: Some(1),
            ..TranscriptQuery::default()
        };

        // The limit counts the transcripts that can be opened.
        assert_eq!(newest.arrange_headers(headers), [current]);
    }

    #[test]
    fn a_listing_is_most_recently_active_first_and_no_longer_than_the_limit() {
        let transcripts = || vec![listed("b", 1), listed("c", 3), listed("a", 1), listed("d", 2)];
        let ids = |query: TranscriptQuery| -> Vec<String> {
            query
                .arrange(transcripts())
                .into_iter()
                .map(|listed| listed.id)
                .collect()
        };

        assert_eq!(ids(TranscriptQuery::default()), ["c", "d", "a", "b"]);
        let limited = TranscriptQuery {
            limit: Some(2),
            ..TranscriptQuery::default()
        };
        assert_eq!(ids(limited), ["c", "d"]);
    }

    #[test]
    fn of_transcripts_last_active_at_the_same_moment_the_one_started_later_comes_first() {
        // A transcript started in the millisecond another was last written to is the newer one.
        let older = ListedTranscript {
            started_ms: 1,
            ..listed("a", 5)
        };
        let newer = ListedTranscript {
            started_ms: 5,
            ..listed("z", 5)
        };

        let arranged = TranscriptQuery::default().arrange(vec![older, newer]);

        let ids: Vec<&str> = arranged.iter().map(|listed| listed.id.as_str()).collect();
        assert_eq!(ids, ["z", "a"]);
    }
}
