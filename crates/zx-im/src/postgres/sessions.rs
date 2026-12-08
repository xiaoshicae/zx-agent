//! The sessions of the conversations: a header per session in `zx_im_sessions`, a row per
//! record in `zx_im_records`, keyed by the session and its `seq`, so that of two writers the
//! one that appends a `seq` second fails rather than forks the session.

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use tokio_postgres::Row;
use zx_agent::transcript::{
    LoadedTranscript, TranscriptHeader, TranscriptList, TranscriptQuery, TranscriptStore, Unreadable,
};

use super::{Database, Failure, bigint};

/// The sessions, kept in the database.
pub(crate) struct PostgresSessions {
    database: Arc<Database>,
}

impl PostgresSessions {
    pub(crate) fn new(database: Arc<Database>) -> Self {
        Self { database }
    }

    /// The session `id` as kept: its header and its records in order.
    async fn load(&self, id: &str) -> Result<LoadedTranscript> {
        let headers = self
            .database
            .query("SELECT header FROM zx_im_sessions WHERE id = $1", &[&id])
            .await
            .map_err(|failure| anyhow!("cannot read session {id}: {failure}"))?;
        let row = headers.first().ok_or_else(|| anyhow!("no session {id}"))?;
        self.with_records(id, header_of(row, 0)?).await
    }

    /// The session `id`, whose header is `header`, with its records in order.
    async fn with_records(&self, id: &str, header: TranscriptHeader) -> Result<LoadedTranscript> {
        let rows = self
            .database
            .query(
                "SELECT record FROM zx_im_records WHERE session_id = $1 ORDER BY seq",
                &[&id],
            )
            .await
            .map_err(|failure| anyhow!("cannot read session {id}: {failure}"))?;
        let records = rows
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<Vec<String>, _>>()
            .with_context(|| format!("cannot read the records of session {id}"))?;
        Ok(LoadedTranscript {
            header,
            records,
            incomplete_tail_bytes: 0,
        })
    }

    /// The IDs and headers of the sessions `query` asks for, whatever its limit.
    async fn matching(&self, query: &TranscriptQuery) -> Result<Vec<Row>> {
        let cwd = query.cwd.as_ref().map(|cwd| cwd.display().to_string());
        let labels = serde_json::to_string(&query.labels)?;
        let rows = self
            .database
            .query(
                "SELECT id, header FROM zx_im_sessions \
                 WHERE ($1::text IS NULL OR cwd = $1) AND labels @> $2::text::jsonb",
                &[&cwd, &labels],
            )
            .await
            .map_err(|failure| anyhow!("cannot list the sessions: {failure}"))?;
        Ok(rows)
    }
}

#[async_trait]
impl TranscriptStore for PostgresSessions {
    async fn create(&self, header: &TranscriptHeader) -> Result<()> {
        let text = serde_json::to_string(header)?;
        let labels = serde_json::to_string(&header.labels)?;
        let created = self
            .database
            .write(
                "INSERT INTO zx_im_sessions (id, header, cwd, labels) \
                 SELECT $1::text, $2::text, $3::text, $4::text::jsonb WHERE zx_im_fence($5)",
                &[&header.id, &text, &header.cwd, &labels],
            )
            .await;
        match created {
            Ok(_) => Ok(()),
            Err(Failure::Duplicate) => bail!("session {} exists already", header.id),
            Err(failure) => bail!("cannot create session {}: {failure}", header.id),
        }
    }

    /// A second writer opens it too: of the two, the one that appends a `seq` second fails.
    async fn open(&self, id: &str) -> Result<LoadedTranscript> {
        self.load(id).await
    }

    async fn append(&self, id: &str, seq: u64, json: &str) -> Result<()> {
        let number = bigint(seq, "the record number").map_err(|failure| anyhow!("{failure}"))?;
        let appended = self
            .database
            .write(
                "INSERT INTO zx_im_records (session_id, seq, record) \
                 SELECT $1::text, $2::bigint, $3::text WHERE zx_im_fence($4)",
                &[&id, &number, &json],
            )
            .await;
        match appended {
            Ok(_) => Ok(()),
            Err(Failure::Duplicate) => bail!("session {id} has a record {seq} already: another writer has it open"),
            Err(failure) => bail!("cannot append to session {id}: {failure}"),
        }
    }

    /// Nothing to let go: the records' key refuses the second append of a `seq` instead.
    fn close(&self, _id: &str) {}

    async fn read(&self, id: &str) -> Result<LoadedTranscript> {
        self.load(id).await
    }

    async fn headers(&self, query: &TranscriptQuery) -> Result<Vec<TranscriptHeader>> {
        let rows = self.matching(query).await?;
        // A header that cannot be read is left out; a listing reports it.
        let headers = rows.iter().filter_map(|row| header_of(row, 1).ok()).collect();
        Ok(query.arrange_headers(headers))
    }

    async fn list(&self, query: &TranscriptQuery) -> Result<TranscriptList> {
        let rows = self.matching(query).await?;
        let mut loaded = Vec::with_capacity(rows.len());
        let mut unreadable = Vec::new();
        for row in &rows {
            let id: String = row.try_get(0).context("cannot read a session's ID")?;
            let session = match header_of(row, 1) {
                Ok(header) => self.with_records(&id, header).await,
                Err(error) => Err(error),
            };
            match session {
                Ok(session) => loaded.push(session),
                Err(error) => unreadable.push(Unreadable {
                    error: format!("session {id}: {error:#}"),
                    location: id,
                }),
            }
        }
        TranscriptList::replay(query, loaded, unreadable).await
    }
}

/// The header in the column `column` of `row`.
fn header_of(row: &Row, column: usize) -> Result<TranscriptHeader> {
    let text: String = row.try_get(column).context("cannot read a session's header")?;
    serde_json::from_str(&text).context("invalid session header")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use zx_agent::ai::Message;
    use zx_agent::transcript::{TRANSCRIPT_VERSION, Transcript};

    use super::super::test_support::leading;
    use super::*;

    /// A header of a session in `cwd` with the label `who`.
    fn header(cwd: &str, who: &str) -> TranscriptHeader {
        let mut header = TranscriptHeader::new(Path::new(cwd));
        header.labels = BTreeMap::from([("who".to_string(), who.to_string())]);
        header
    }

    #[tokio::test]
    async fn a_session_is_written_found_by_its_labels_and_opened_again() {
        let Some(database) = leading().await else {
            return;
        };
        let store = Arc::new(PostgresSessions::new(database));
        let header = header("/work", "ops");
        let id = header.id.clone();
        let mut session = Transcript::create(store.clone(), header.clone()).await.unwrap();
        session.append_message(Message::user("check the disk")).await.unwrap();
        drop(session);
        store.create(&self::header("/work", "dev")).await.unwrap();

        let mut continued = Transcript::open(store.clone(), &id).await.unwrap();
        assert_eq!(continued.messages().len(), 1);
        continued.append_message(Message::user("and the memory")).await.unwrap();
        assert_eq!(store.read(&id).await.unwrap().records.len(), 2);

        let ops = TranscriptQuery {
            labels: BTreeMap::from([("who".to_string(), "ops".to_string())]),
            ..TranscriptQuery::default()
        };
        assert_eq!(store.headers(&ops).await.unwrap(), [header]);
        let listed = store.list(&ops).await.unwrap();
        assert_eq!(listed.transcripts.len(), 1);
        assert_eq!(listed.transcripts[0].id, id);
        let elsewhere = TranscriptQuery {
            cwd: Some("/other".into()),
            ..TranscriptQuery::default()
        };
        assert!(store.headers(&elsewhere).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_session_of_another_format_is_left_out_of_the_headers_and_reported_by_a_listing() {
        let Some(database) = leading().await else {
            return;
        };
        let store = PostgresSessions::new(Arc::clone(&database));
        let current = header("/work", "ops");
        store.create(&current).await.unwrap();
        // As an earlier program wrote it.
        let older = TranscriptHeader {
            version: TRANSCRIPT_VERSION - 1,
            ..header("/work", "ops")
        };
        store.create(&older).await.unwrap();

        assert_eq!(store.headers(&TranscriptQuery::default()).await.unwrap(), [current]);
        let listed = store.list(&TranscriptQuery::default()).await.unwrap();
        assert_eq!(listed.unreadable.len(), 1, "{:?}", listed.unreadable);
        assert_eq!(listed.unreadable[0].location, older.id);
    }

    #[tokio::test]
    async fn a_session_is_created_once_and_a_second_writer_cannot_fork_it() {
        let Some(database) = leading().await else {
            return;
        };
        let store = Arc::new(PostgresSessions::new(database));
        let header = header("/work", "ops");
        let mut first = Transcript::create(store.clone(), header.clone()).await.unwrap();
        let error = store.create(&header).await.err().unwrap();
        assert!(format!("{error:#}").contains("exists already"), "{error:#}");

        let mut second = Transcript::open(store.clone(), &header.id).await.unwrap();
        first.append_message(Message::user("one")).await.unwrap();
        let error = second.append_message(Message::user("two")).await.unwrap_err();
        assert!(format!("{error:#}").contains("another writer has it open"), "{error:#}");
        assert!(store.read("missing").await.is_err());
    }
}
