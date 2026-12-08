//! Where a test's session comes from and where it is kept. An agent creates or opens every
//! test session, as it does a host's ([`Start`]); a session with history is a [`Seed`],
//! which the test writes first through the store that keeps it, in memory or in a session
//! file, records that only the kernel writes during a run included. A [`TestStore`] hands a
//! session's records to a function the test chooses, such as [`refuse_every_record`].

use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use zx_agent::SessionOptions;
use zx_agent::ai::Message;
use zx_agent::builtin::jsonl::JsonlStore;
use zx_agent::transcript::{
    Entry, LoadedTranscript, MemoryStore, ToolCallStartedEntry, Transcript, TranscriptHeader, TranscriptList,
    TranscriptQuery, TranscriptStore,
};
use zx_util::time::now_ms;

/// The header of a new session that works in the current directory.
pub fn header() -> TranscriptHeader {
    header_in(Path::new("."))
}

/// The header of a new session that works in `cwd`.
pub fn header_in(cwd: &Path) -> TranscriptHeader {
    TranscriptHeader::new(cwd)
}

/// Which session the runs of a [`RunnerSetup`](crate::RunnerSetup) go to. The agent makes it
/// as it makes a host's: it creates a new one, or opens one that the test wrote first.
pub enum Start {
    /// A new session, which the agent creates in its store (the setup's `config.store`,
    /// in memory unless the test sets another) with these options.
    New(SessionOptions),
    /// The session `id`, which the test wrote into `store`; the agent opens it there. A
    /// [`Seed`] converts into it.
    Open {
        /// Where the session is kept: the agent's store.
        store: Arc<dyn TranscriptStore>,
        /// The session's ID.
        id: String,
    },
}

impl Default for Start {
    /// A new session that works in the current directory.
    fn default() -> Self {
        Start::New(SessionOptions::new("."))
    }
}

impl Start {
    /// A new session that works in the current directory, whose records go to `append`, such
    /// as [`refuse_every_record`] or a function that hands them on; a [`TestStore`] keeps it.
    pub fn with_records(append: impl Fn(u64, &str) -> anyhow::Result<()> + Send + Sync + 'static) -> Self {
        let header = header();
        let id = header.id.clone();
        let loaded = LoadedTranscript {
            header,
            records: Vec::new(),
            incomplete_tail_bytes: 0,
        };
        Start::Open {
            store: Arc::new(TestStore::holding(loaded, append)),
            id,
        }
    }
}

impl From<Seed> for Start {
    /// The session `seed` wrote, which the agent opens once the seed has let go of it.
    fn from(seed: Seed) -> Self {
        let Seed { store, transcript } = seed;
        let id = transcript.header().id.clone();
        // A session has one writer: the seed's goes before the agent's comes.
        drop(transcript);
        Start::Open { store, id }
    }
}

/// A session that a test writes before its runs, through the store that keeps it, as the
/// runs of a host would have written it. It derefs to its [`Transcript`], to append to and
/// to read. Given to [`RunnerSetup::session`](crate::RunnerSetup::session) (with `into()`),
/// it lets go of the session, which the agent then opens in that store.
pub struct Seed {
    store: Arc<dyn TranscriptStore>,
    transcript: Transcript,
}

impl Seed {
    /// A new session with `header`, kept in memory.
    pub async fn in_memory(header: TranscriptHeader) -> Self {
        Self::create(Arc::new(MemoryStore::default()), header)
            .await
            .expect("a new store in memory takes a session of the current format")
    }

    /// A new session with `header` in `store`.
    async fn create(store: Arc<dyn TranscriptStore>, header: TranscriptHeader) -> anyhow::Result<Self> {
        let transcript = Transcript::create(Arc::clone(&store), header).await?;
        Ok(Self { store, transcript })
    }

    /// Append `entry` as one record, through the store that keeps the session, as a run that
    /// stopped right after writing it leaves it: for the records that only the kernel writes,
    /// such as the start of a tool call or of a compaction. The session is then opened again
    /// from the store, which checks the record as it checks every record of a session it
    /// opens; an error says why the store or that check refused it.
    pub async fn append_record(&mut self, entry: Entry) -> anyhow::Result<()> {
        let id = self.transcript.header().id.clone();
        let json = serde_json::to_string(&entry)?;
        // The session's one writer lets go, so that the store takes a record from this one.
        let header = self.transcript.header().clone();
        drop(std::mem::replace(&mut self.transcript, Transcript::in_memory(header)));
        let loaded = self.store.open(&id).await?;
        let seq = u64::try_from(loaded.records.len())? + 1;
        let appended = self.store.append(&id, seq, &json).await;
        self.store.close(&id);
        appended?;
        self.transcript = Transcript::open(Arc::clone(&self.store), &id).await?;
        Ok(())
    }

    /// Append a message long enough to be worth summarizing, as an old turn of a long
    /// conversation; returns its entry ID, which a summary of it cites.
    pub async fn append_old_observation(&mut self) -> String {
        self.transcript
            .append_message(Message::user("observed ".repeat(600)))
            .await
            .expect("the session takes the message")
    }

    /// Record, after the session's last record, that the call `tool_call_id` to `tool_name`
    /// started, as [`append_record`](Self::append_record) does: what the kernel writes
    /// before it runs a call with side effects, and what a run that crashed while the call ran
    /// leaves behind.
    pub async fn record_tool_call_started(&mut self, tool_call_id: &str, tool_name: &str) -> anyhow::Result<()> {
        let entry = Entry::ToolCallStarted(ToolCallStartedEntry {
            id: format!("started-{tool_call_id}"),
            parent_id: self.transcript.leaf_id().map(String::from),
            timestamp: now_ms(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
        });
        self.append_record(entry).await
    }
}

impl Deref for Seed {
    type Target = Transcript;

    fn deref(&self) -> &Transcript {
        &self.transcript
    }
}

impl DerefMut for Seed {
    fn deref_mut(&mut self) -> &mut Transcript {
        &mut self.transcript
    }
}

/// A session in memory with one old message worth summarizing and a recent input; returns
/// the old message's entry ID.
pub async fn seeded_session() -> (Seed, String) {
    let mut seed = Seed::in_memory(header()).await;
    let old = seed.append_old_observation().await;
    seed.append_message(Message::user("most recent input")).await.unwrap();
    (seed, old)
}

/// A new session with `header` in the file `path`, through the store of that one file.
pub async fn create_session_file(path: &Path, header: TranscriptHeader) -> anyhow::Result<Seed> {
    Seed::create(Arc::new(JsonlStore::file(path)), header).await
}

/// The session in the file `path`, opened for appending through the store of that one file.
pub async fn open_session_file(path: &Path) -> anyhow::Result<Seed> {
    let id = read_session_file(path)?.header().id.clone();
    let store: Arc<dyn TranscriptStore> = Arc::new(JsonlStore::file(path));
    let transcript = Transcript::open(Arc::clone(&store), &id).await?;
    Ok(Seed { store, transcript })
}

/// A snapshot of the session in the file `path`: its header and complete lines, read here
/// and now, so that a callback, which cannot wait for a store, can read it too.
pub fn read_session_file(path: &Path) -> anyhow::Result<Transcript> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines();
    let header = serde_json::from_str(lines.next().unwrap_or_default())?;
    Transcript::snapshot(LoadedTranscript {
        header,
        records: lines.map(str::to_string).collect(),
        incomplete_tail_bytes: 0,
    })
}

/// Refuses every record, like a database that no longer accepts writes: given to
/// [`Start::with_records`], it makes a session that closes itself once the operation that
/// tried to write ends.
pub fn refuse_every_record(_seq: u64, _json: &str) -> anyhow::Result<()> {
    anyhow::bail!("the database is read-only")
}

/// A store of one session whose records go to a function the test gives, such as
/// [`refuse_every_record`] or one that sends them to a table the test reads back. The agent
/// opens the session once, with the records the test gave; the store keeps nothing itself,
/// so it lists no session and reads none back.
pub struct TestStore {
    loaded: LoadedTranscript,
    /// Whether the session was opened, which it is once.
    opened: AtomicBool,
    append: Append,
}

/// What a [`TestStore`] does with each record, given its `seq` and JSON.
type Append = Box<dyn Fn(u64, &str) -> anyhow::Result<()> + Send + Sync>;

impl TestStore {
    /// A store of the session `loaded`, whose records go to `append` from then on.
    pub fn holding(
        loaded: LoadedTranscript,
        append: impl Fn(u64, &str) -> anyhow::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            loaded,
            opened: AtomicBool::new(false),
            append: Box::new(append),
        }
    }

    /// An error unless `id` is the session this store holds.
    fn holds(&self, id: &str) -> anyhow::Result<()> {
        anyhow::ensure!(id == self.loaded.header.id, "no session {id} in the store");
        Ok(())
    }
}

#[async_trait]
impl TranscriptStore for TestStore {
    async fn create(&self, header: &TranscriptHeader) -> anyhow::Result<()> {
        anyhow::bail!(
            "session {} cannot be created: the store holds session {} only",
            header.id,
            self.loaded.header.id
        )
    }

    async fn open(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        self.holds(id)?;
        anyhow::ensure!(
            !self.opened.swap(true, Ordering::SeqCst),
            "session {id} was opened already: the store opens it once"
        );
        Ok(self.loaded.clone())
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> anyhow::Result<()> {
        self.holds(id)?;
        (self.append)(seq, json)
    }

    fn close(&self, _id: &str) {}

    async fn read(&self, id: &str) -> anyhow::Result<LoadedTranscript> {
        anyhow::bail!("the records of session {id} are where the test sent them, not in the store")
    }

    async fn list(&self, query: &TranscriptQuery) -> anyhow::Result<TranscriptList> {
        Ok(TranscriptList::new(query, Vec::new(), Vec::new()))
    }
}
