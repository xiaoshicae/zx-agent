//! 保存在内存里的会话记录：供什么都不存储的宿主和测试使用。

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, ensure};
use async_trait::async_trait;

use super::{LoadedTranscript, TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore, check_seq};
use crate::sync::lock;

/// 保存在内存里的会话记录，随存储一起消失：宿主什么都不存储时用它，
/// 例如对话不需要比进程活得更久时。在进程内，会话记录仍可以列出、读取，
/// 写入者放开后也可以再次打开；用 [`MemoryStore::forgetting`] 建的存储则在那时丢掉会话记录。
/// 列出需要 Tokio 运行时：记录在它的阻塞线程上回放。
#[derive(Default)]
pub struct MemoryStore {
    transcripts: Mutex<HashMap<String, Stored>>,
    /// 写入者放开后，会话记录怎样处理。
    closed: Closed,
}

/// 写入者放开后，内存存储怎样处理会话记录。
#[derive(Clone, Copy, Default)]
enum Closed {
    /// 保留，可以再列出、读取和打开。
    #[default]
    Kept,
    /// 连同各条记录一起删掉。
    Forgotten,
}

struct Stored {
    header: TranscriptHeader,
    /// 每条记录的 JSON，按 `seq` 排序。
    records: Vec<String>,
    /// 会话记录是否有写入者（它唯一的写入者）。
    writing: bool,
}

impl Stored {
    fn loaded(&self) -> LoadedTranscript {
        LoadedTranscript {
            header: self.header.clone(),
            records: self.records.clone(),
            incomplete_tail_bytes: 0,
        }
    }
}

impl MemoryStore {
    /// 只在会话记录打开期间保存它的存储：写入者一放开（例如 agent 关闭会话时），
    /// 它的各条记录就被丢掉，之后既不会被列出，也不会被再次打开。适合从不第二次打开会话记录、
    /// 又长期运行的宿主，免得保存它有过的每一次对话。
    pub fn forgetting() -> Self {
        Self {
            transcripts: Mutex::default(),
            closed: Closed::Forgotten,
        }
    }
}

#[async_trait]
impl TranscriptStore for MemoryStore {
    async fn create(&self, header: &TranscriptHeader) -> Result<()> {
        let mut transcripts = lock(&self.transcripts);
        ensure!(
            !transcripts.contains_key(&header.id),
            "session {} exists already",
            header.id
        );
        transcripts.insert(
            header.id.clone(),
            Stored {
                header: header.clone(),
                records: Vec::new(),
                writing: true,
            },
        );
        Ok(())
    }

    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        let mut transcripts = lock(&self.transcripts);
        let stored = transcripts.get_mut(id).ok_or_else(|| missing(id))?;
        ensure!(!stored.writing, "session {id} is in use: another writer has it open");
        stored.writing = true;
        Ok(stored.loaded())
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()> {
        let mut transcripts = lock(&self.transcripts);
        let stored = transcripts
            .get_mut(id)
            .ok_or_else(|| anyhow!("session {id} is no longer in memory"))?;
        ensure!(stored.writing, "session {id} has no writer");
        let next = u64::try_from(stored.records.len())? + 1;
        check_seq(seq, next).with_context(|| format!("session {id}"))?;
        stored.records.push(json.to_string());
        Ok(())
    }

    fn close(&self, id: &str) {
        let mut transcripts = lock(&self.transcripts);
        match self.closed {
            Closed::Kept => {
                if let Some(stored) = transcripts.get_mut(id) {
                    stored.writing = false;
                }
            }
            Closed::Forgotten => {
                transcripts.remove(id);
            }
        }
    }

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        let transcripts = lock(&self.transcripts);
        Ok(transcripts.get(id).ok_or_else(|| missing(id))?.loaded())
    }

    async fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let headers = lock(&self.transcripts)
            .values()
            .map(|stored| stored.header.clone())
            .collect();
        Ok(query.arrange_headers(headers))
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        // 在锁内复制出来，在锁外回放。
        let matching: Vec<LoadedTranscript> = lock(&self.transcripts)
            .values()
            .filter(|stored| query.matches(&stored.header))
            .map(Stored::loaded)
            .collect();
        TranscriptList::replay(query, matching, Vec::new()).await
    }
}

fn missing(id: &str) -> anyhow::Error {
    anyhow!("no session {id} in memory")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::ai::Message;
    use crate::transcript::Transcript;
    use crate::transcript::test_support::{header, texts};

    #[tokio::test]
    async fn a_transcript_is_written_then_opened_again_with_its_records() {
        let store = Arc::new(MemoryStore::default());
        let header = header();
        let mut transcript = Transcript::create(store.clone(), header.clone()).await.unwrap();
        transcript.append_message(Message::user("q")).await.unwrap();
        drop(transcript);

        let mut reopened = Transcript::open(store.clone(), &header.id).await.unwrap();
        reopened.append_message(Message::user("again")).await.unwrap();

        assert_eq!(texts(&reopened), ["q", "again"]);
        let snapshot = Transcript::snapshot(store.read(&header.id).await.unwrap()).unwrap();
        assert_eq!(texts(&snapshot), ["q", "again"]);
    }

    #[tokio::test]
    async fn a_forgetting_store_drops_a_transcript_when_its_writer_lets_go() {
        let store = Arc::new(MemoryStore::forgetting());
        let header = header();
        let mut transcript = Transcript::create(store.clone(), header.clone()).await.unwrap();
        transcript.append_message(Message::user("q")).await.unwrap();
        let listed = store.list(&TranscriptQuery::default()).await.unwrap();
        assert_eq!(listed.transcripts.len(), 1, "an open transcript is listed");

        drop(transcript);

        assert!(
            store
                .list(&TranscriptQuery::default())
                .await
                .unwrap()
                .transcripts
                .is_empty()
        );
        let error = store.open(&header.id).await.err().unwrap().to_string();
        assert!(error.contains("no session"), "{error}");
        // 它的 ID 又可以用了，就像从没有过这份会话记录。
        store.create(&header).await.unwrap();
    }

    #[tokio::test]
    async fn a_transcript_has_one_writer_at_a_time() {
        let store = Arc::new(MemoryStore::default());
        let header = header();
        let writer = Transcript::create(store.clone(), header.clone()).await.unwrap();

        let error = store.open(&header.id).await.err().unwrap().to_string();
        assert!(error.contains("is in use"), "{error}");
        assert!(store.read(&header.id).await.is_ok(), "a snapshot needs no writer");

        drop(writer);
        assert!(Transcript::open(store.clone(), &header.id).await.is_ok());
    }

    #[tokio::test]
    async fn an_open_that_fails_to_replay_lets_the_transcript_go() {
        let store = Arc::new(MemoryStore::default());
        let header = header();
        store.create(&header).await.unwrap();
        store.append(&header.id, 1, "not a record").await.unwrap();
        store.close(&header.id);

        let error = format!("{:#}", Transcript::open(store.clone(), &header.id).await.err().unwrap());

        assert!(error.contains("record 1"), "{error}");
        // 没有留下占用：再次打开时报的仍是同一条记录的错，而不是占用中。
        let again = format!("{:#}", Transcript::open(store.clone(), &header.id).await.err().unwrap());
        assert!(again.contains("record 1"), "{again}");
    }

    #[tokio::test]
    async fn a_transcript_id_is_used_once_and_an_unknown_one_is_an_error() {
        let store = MemoryStore::default();
        let header = header();
        store.create(&header).await.unwrap();

        let error = store.create(&header).await.err().unwrap().to_string();
        assert!(error.contains("exists already"), "{error}");
        for error in [
            store.open("missing").await.err().unwrap(),
            store.read("missing").await.err().unwrap(),
        ] {
            assert!(error.to_string().contains("no session missing"), "{error}");
        }
    }

    #[tokio::test]
    async fn a_record_out_of_order_is_refused() {
        let store = MemoryStore::default();
        let header = header();
        store.create(&header).await.unwrap();

        store.append(&header.id, 1, "{}").await.unwrap();
        let error = format!("{:#}", store.append(&header.id, 1, "{}").await.unwrap_err());

        assert!(error.contains("expects record 2"), "{error}");
    }

    #[tokio::test]
    async fn a_listing_asks_by_label_and_names_the_latest_transcript_first() {
        let store = MemoryStore::default();
        let labelled = |value: &str, timestamp| TranscriptHeader {
            labels: [("chat".to_string(), value.to_string())].into(),
            timestamp,
            ..header()
        };
        let (older, newer, other) = (labelled("a", 1), labelled("a", 2), labelled("b", 3));
        for header in [&older, &newer, &other] {
            store.create(header).await.unwrap();
        }

        let query = TranscriptQuery {
            labels: [("chat".to_string(), "a".to_string())].into(),
            ..TranscriptQuery::default()
        };
        let listed = store.list(&query).await.unwrap();

        let ids: Vec<&str> = listed.transcripts.iter().map(|listed| listed.id.as_str()).collect();
        assert_eq!(ids, [newer.id.as_str(), older.id.as_str()]);
        assert_eq!(listed.transcripts[0].labels, newer.labels);
        assert_eq!(
            store.list(&TranscriptQuery::default()).await.unwrap().transcripts.len(),
            3
        );
    }
}
