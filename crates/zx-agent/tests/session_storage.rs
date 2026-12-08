//! A transcript store of the host's own, through the public SDK: what a store backed by a
//! database implements, and that an agent creates its sessions in it, lists them from it and
//! continues them from it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use zx_agent::ai::Message;
use zx_agent::ai::faux::{FauxProvider, FauxStep};
use zx_agent::events::RunOutcome;
use zx_agent::transcript::{
    LoadedTranscript, Transcript, TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore,
};
use zx_agent::{Agent, AgentConfig, SessionOptions};
use zx_testing::{config, header, summarize};

/// Two tables, as a database would hold them: the transcripts by ID, and their records under
/// the unique key of transcript ID and `seq`.
#[derive(Default)]
struct TableStore {
    transcripts: Mutex<BTreeMap<String, TranscriptHeader>>,
    records: Mutex<BTreeMap<(String, u64), String>>,
}

#[async_trait]
impl TranscriptStore for TableStore {
    async fn create(&self, header: &TranscriptHeader) -> Result<()> {
        let mut transcripts = self.transcripts.lock().unwrap();
        ensure!(
            !transcripts.contains_key(&header.id),
            "session {} exists already",
            header.id
        );
        transcripts.insert(header.id.clone(), header.clone());
        Ok(())
    }

    /// A second writer opens it too: of the two, the one that appends a `seq` second fails.
    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        self.read(id).await
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()> {
        // The foreign key: records belong to a transcript the store holds.
        ensure!(self.transcripts.lock().unwrap().contains_key(id), "no session {id}");
        let mut records = self.records.lock().unwrap();
        let key = (id.to_string(), seq);
        // The unique key: where a record is already, the second writer's is refused.
        ensure!(!records.contains_key(&key), "duplicate key ({id}, {seq})");
        records.insert(key, json.to_string());
        Ok(())
    }

    /// Nothing to let go: the unique key refuses the second append of a `seq` instead.
    fn close(&self, _id: &str) {}

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        let transcripts = self.transcripts.lock().unwrap();
        let header = transcripts.get(id).with_context(|| format!("no session {id}"))?;
        let records = self.records.lock().unwrap();
        let of_transcript = (id.to_string(), u64::MIN)..=(id.to_string(), u64::MAX);
        Ok(LoadedTranscript {
            header: header.clone(),
            records: records.range(of_transcript).map(|(_, json)| json.clone()).collect(),
            incomplete_tail_bytes: 0,
        })
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        let matching: Vec<String> = {
            let transcripts = self.transcripts.lock().unwrap();
            let asked_for = transcripts.values().filter(|header| query.matches(header));
            asked_for.map(|header| header.id.clone()).collect()
        };
        let mut loaded = Vec::new();
        for id in matching {
            loaded.push(self.read(&id).await?);
        }
        TranscriptList::replay(query, loaded, Vec::new()).await
    }
}

fn labels(tenant: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("tenant".to_string(), tenant.to_string())])
}

fn of_tenant(tenant: &str) -> TranscriptQuery {
    TranscriptQuery {
        labels: labels(tenant),
        ..TranscriptQuery::default()
    }
}

/// A new session of `tenant` in the current directory.
fn for_tenant(tenant: &str) -> SessionOptions {
    SessionOptions {
        labels: labels(tenant),
        ..SessionOptions::new(".")
    }
}

/// An agent of `provider` that keeps its sessions in `store`.
fn agent(provider: &Arc<FauxProvider>, store: &Arc<TableStore>) -> Agent {
    Agent::new(AgentConfig {
        store: store.clone(),
        ..config(provider.clone(), vec![])
    })
    .unwrap()
}

#[tokio::test]
async fn an_agent_keeps_its_sessions_in_a_custom_store_and_a_later_agent_continues_them() {
    let store = Arc::new(TableStore::default());
    let provider = Arc::new(FauxProvider::new([FauxStep::text("one"), FauxStep::text("two")]));
    let first = agent(&provider, &store);
    let session = first.create_session(for_tenant("acme")).await.unwrap();
    let report = session.send("first").unwrap().wait().await;
    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    assert_eq!(report.session_id, session.id());
    let id = session.id().to_string();
    first.create_session(for_tenant("other")).await.unwrap();
    drop((first, session));

    // Another process, as far as the kernel can tell: all it has is the store.
    let second = agent(&provider, &store);
    let listed = second.list_sessions(&of_tenant("acme")).await.unwrap();
    assert_eq!(listed.transcripts.len(), 1, "{listed:?}");
    let found = &listed.transcripts[0];
    assert_eq!(
        (found.id.as_str(), found.message_count, found.first_prompt.as_deref()),
        (id.as_str(), 2, Some("first"))
    );
    assert_eq!(found.labels, labels("acme"));
    let session = second.open_session(&found.id).await.unwrap();
    let report = session.send("second").unwrap().wait().await;

    assert_eq!(report.final_text, "two");
    assert_eq!(
        summarize(&provider.requests()[1].messages),
        ["user:first", "assistant:one", "user:second"]
    );
    let mut snapshot = Transcript::snapshot(store.read(&id).await.unwrap()).unwrap();
    assert_eq!(snapshot.messages().len(), 4);
    let error = snapshot.append_message(Message::user("more")).await.unwrap_err();
    assert!(
        error.to_string().contains("read as a snapshot, which is read-only"),
        "{error}"
    );
}

#[tokio::test]
async fn the_unique_key_stops_a_second_writer_of_the_same_session() {
    let store = Arc::new(TableStore::default());
    let header = header();
    store.create(&header).await.unwrap();
    store.close(&header.id);
    let open = async || Transcript::open(store.clone(), &header.id).await.unwrap();
    let (mut first, mut second) = (open().await, open().await);

    first.append_message(Message::user("mine")).await.unwrap();
    let error = second.append_message(Message::user("theirs")).await.unwrap_err();

    assert!(format!("{error:#}").contains("duplicate key"), "{error:#}");
    let later = second.append_message(Message::user("again")).await.unwrap_err();
    assert!(later.to_string().contains("an earlier write failed"), "{later}");
    assert!(second.messages().is_empty(), "a refused record is not in memory either");
    let stored = Transcript::snapshot(store.read(&header.id).await.unwrap()).unwrap();
    assert_eq!(summarize(&stored.messages()), ["user:mine"]);
}

#[tokio::test]
async fn a_transcript_id_is_created_once_and_an_unknown_one_cannot_be_opened_or_written() {
    let store = TableStore::default();
    let header = header();
    store.create(&header).await.unwrap();
    store.close(&header.id);

    let error = store.create(&header).await.err().unwrap();
    assert!(error.to_string().contains("exists already"), "{error}");
    let error = store.open("missing").await.err().unwrap();
    assert!(error.to_string().contains("no session missing"), "{error}");
    let error = store.append("missing", 1, "{}").await.unwrap_err();
    assert!(error.to_string().contains("no session missing"), "{error}");
    assert!(store.list(&of_tenant("acme")).await.unwrap().transcripts.is_empty());
}
