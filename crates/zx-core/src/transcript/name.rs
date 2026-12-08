//! The transcript's name (pi: `SessionInfoEntry`, `appendSessionInfo`, `getSessionName`):
//! a `name` record names the transcript, and the latest one counts, whichever branch it was
//! given on. Listings show the name instead of the first prompt; the model never sees it.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::{Entry, Transcript};
use crate::time::now_ms;

/// What a transcript is called: one line, without surrounding whitespace, never empty.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TranscriptName(String);

impl TranscriptName {
    /// `text` as a name: each run of line breaks and other control characters becomes one
    /// space, and the whitespace around the result goes. `None` when nothing is left.
    pub fn new(text: &str) -> Option<Self> {
        let line = text
            .split(breaks_line)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let name = line.trim();
        (!name.is_empty()).then(|| Self(name.to_string()))
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Control characters, line breaks among them, and the Unicode line and paragraph
/// separators, which are not control characters but end a line all the same.
fn breaks_line(character: char) -> bool {
    character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
}

impl TryFrom<String> for TranscriptName {
    type Error = &'static str;

    // A stored name must be one that `new` could have made, so a loaded transcript holds no
    // name that could not have been given.
    fn try_from(text: String) -> Result<Self, Self::Error> {
        match Self::new(&text) {
            Some(name) if name.0 == text => Ok(name),
            Some(_) | None => Err("a session name is one line without surrounding whitespace, and not empty"),
        }
    }
}

impl From<TranscriptName> for String {
    fn from(name: TranscriptName) -> Self {
        name.0
    }
}

/// A `name` record: a name given to the transcript.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NameEntry {
    pub id: String,
    pub parent_id: Option<String>,
    pub timestamp: u64,
    pub name: TranscriptName,
}

impl Transcript {
    /// Name the transcript. Like every record, this one is a child of the leaf, so a copied
    /// branch takes it along; it never reaches the model. Returns the entry's ID.
    pub async fn append_name(&mut self, name: TranscriptName) -> Result<String> {
        let entry = Entry::Name(NameEntry {
            id: self.new_id(),
            parent_id: self.leaf.clone(),
            timestamp: now_ms(),
            name,
        });
        self.append(entry).await
    }

    /// The transcript's name: the latest one recorded, on any branch; `None` until one is given.
    pub fn name(&self) -> Option<&TranscriptName> {
        self.entries.iter().rev().find_map(|entry| {
            if let Entry::Name(NameEntry { name, .. }) = entry {
                Some(name)
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use crate::ai::Message;
    use crate::transcript::test_support::{assistant, header, loaded, texts};
    use crate::transcript::{MemoryStore, TranscriptStore};

    fn name(text: &str) -> TranscriptName {
        TranscriptName::new(text).unwrap()
    }

    #[test]
    fn a_name_is_one_line_without_surrounding_whitespace() {
        assert_eq!(name("  fix  the build \n").as_str(), "fix  the build");
        assert_eq!(name("one\r\ntwo\tthree").as_str(), "one two three");
        assert_eq!(name("排查\u{2028}nginx 502").as_str(), "排查 nginx 502");
        assert_eq!(name("\u{1b}[31mred").as_str(), "[31mred");
        for nothing in ["", " ", "\n\t\r", "\u{2029}"] {
            assert_eq!(TranscriptName::new(nothing), None, "{nothing:?}");
        }
    }

    #[tokio::test]
    async fn the_latest_name_counts_on_any_branch_and_the_model_never_sees_it() {
        let mut transcript = Transcript::in_memory(header());
        assert_eq!(transcript.name(), None);
        let question = transcript.append_message(Message::user("q")).await.unwrap();
        let answer = transcript.append_message(assistant("a")).await.unwrap();
        let first = transcript.append_name(name("first")).await.unwrap();
        assert_eq!(transcript.get(&first).and_then(Entry::parent_id), Some(answer.as_str()));
        // Named again on another branch, then back on the first one.
        transcript.branch(Some(&question)).unwrap();
        transcript.append_name(name("second")).await.unwrap();
        transcript.branch(Some(&first)).unwrap();

        assert_eq!(transcript.name().map(TranscriptName::as_str), Some("second"));
        assert_eq!(texts(&transcript), ["q", "a"]);
    }

    #[tokio::test]
    async fn a_name_is_written_as_a_name_record_and_reopens() {
        let store = Arc::new(MemoryStore::default());
        let header = header();
        let mut transcript = Transcript::create(store.clone(), header.clone()).await.unwrap();
        let question = transcript.append_message(Message::user("q")).await.unwrap();
        let id = transcript.append_name(name("排查 nginx 502")).await.unwrap();
        drop(transcript);

        let records = store.read(&header.id).await.unwrap().records;
        let line = records.last().unwrap().as_str();
        let timestamp = serde_json::from_str::<Value>(line).unwrap()["timestamp"].clone();
        assert!(timestamp.is_u64(), "{line}");
        assert_eq!(
            line,
            format!(
                r#"{{"type":"name","id":"{id}","parentId":"{question}","timestamp":{timestamp},"name":"排查 nginx 502"}}"#
            )
        );
        let reopened = Transcript::open(store, &header.id).await.unwrap();
        assert_eq!(reopened.name().map(TranscriptName::as_str), Some("排查 nginx 502"));
    }

    #[tokio::test]
    async fn opening_refuses_a_name_that_could_not_have_been_given() {
        for stored in [" padded", "two\nlines", ""] {
            let record = json!({"type": "name", "id": "n1", "parentId": null, "timestamp": 2,
                "name": stored});

            let error = Transcript::snapshot(loaded(header(), vec![record.to_string()]))
                .err()
                .unwrap_or_else(|| panic!("{stored:?} was accepted"));
            assert!(
                format!("{error:#}").contains("a session name is one line"),
                "{stored:?}: {error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_copied_branch_keeps_the_name_given_on_it() {
        let mut source = Transcript::in_memory(header());
        let question = source.append_message(Message::user("q")).await.unwrap();
        source.append_name(name("on this branch")).await.unwrap();
        let leaf = source.append_message(assistant("a")).await.unwrap();
        source.branch(Some(&question)).unwrap();
        let other = source.append_message(assistant("elsewhere")).await.unwrap();

        let mut copy = Transcript::in_memory(header());
        copy.copy_branch(&source, &leaf).await.unwrap();
        let mut other_copy = Transcript::in_memory(header());
        other_copy.copy_branch(&source, &other).await.unwrap();

        assert_eq!(copy.name().map(TranscriptName::as_str), Some("on this branch"));
        assert_eq!(other_copy.name(), None);
    }
}
