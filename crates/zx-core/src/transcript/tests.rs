use std::sync::{Arc, mpsc};

use futures::FutureExt;

use super::test_support::{assistant, header, loaded, records_of, texts};
use super::*;
use crate::ai::{AssistantMessage, ContentBlock, StopReason, ToolCall, Usage};

/// Give `transcript` a store that answers, so that a refusal that follows is its own and not
/// the store's.
fn answering(transcript: &mut Transcript) {
    transcript.writer = Some(Writer {
        store: Arc::new(TestStore::sink(Box::new(std::io::sink()))),
        id: transcript.header.id.clone(),
    });
}

#[tokio::test]
async fn a_text_replacement_cannot_erase_tool_calls() {
    let mut transcript = Transcript::in_memory(header());
    transcript.append_message(Message::user("q")).await.unwrap();
    let answer = AssistantMessage::new(
        "p",
        "m",
        StopReason::ToolUse,
        vec![ContentBlock::ToolCall(ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
            arguments_error: None,
        })],
    );
    let target = transcript.append_message(Message::Assistant(answer)).await.unwrap();

    let error = transcript
        .append_context_edit(&target, Some("no calls".into()))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("tool calls"), "{error}");
    transcript.append_context_edit(&target, None).await.unwrap();
}

#[tokio::test]
async fn opening_rejects_a_context_edit_of_a_system_message() {
    let mut transcript = Transcript::in_memory(header());
    let system = transcript
        .append_message(Message::System(crate::ai::SystemMessage {
            sections: vec![crate::ai::SectionChange {
                name: "preamble".into(),
                content: Some("rules".into()),
            }],
            timestamp: 0,
        }))
        .await
        .unwrap();
    transcript.append_message(Message::user("q")).await.unwrap();
    // Written by another program, or by hand: appending through the transcript refuses it.
    let edit = Entry::ContextEdit(ContextEditEntry {
        id: "edit".into(),
        parent_id: transcript.leaf.clone(),
        timestamp: 0,
        target_id: system,
        replacement: None,
    });
    let mut records = records_of(&transcript);
    records.push(serde_json::to_string(&edit).unwrap());

    let error = Transcript::snapshot(loaded(header(), records))
        .err()
        .expect("the edit must be refused");

    assert!(format!("{error:#}").contains("system message"), "{error:#}");
}

#[tokio::test]
async fn context_edits_omit_or_replace_and_latest_wins() {
    let mut transcript = Transcript::in_memory(header());
    transcript.append_message(Message::user("q")).await.unwrap();
    let failed = transcript.append_message(assistant("bad")).await.unwrap();
    let answer = transcript.append_message(assistant("good")).await.unwrap();
    transcript.append_context_edit(&failed, None).await.unwrap();
    assert_eq!(texts(&transcript), ["q", "good"]);
    transcript
        .append_context_edit(&answer, Some("first".into()))
        .await
        .unwrap();
    transcript
        .append_context_edit(&answer, Some("second".into()))
        .await
        .unwrap();
    assert_eq!(texts(&transcript), ["q", "second"]);
    assert_eq!(transcript.entries().len(), 6, "raw history keeps every entry");
}

#[tokio::test]
async fn a_failed_write_leaves_the_tree_unchanged() {
    let mut transcript = Transcript::with_sink(header(), Box::new(FailingSink));
    assert!(transcript.append_message(Message::user("q")).await.is_err());
    assert!(transcript.entries().is_empty());
    assert_eq!(transcript.leaf_id(), None);
}

#[tokio::test]
async fn a_store_receives_numbered_records_that_open_into_the_same_transcript() {
    let (sender, records) = mpsc::channel();
    let mut transcript = Transcript::writing_to(Arc::new(TestStore::channel(sender)), header());
    let question = transcript.append_message(Message::user("q")).await.unwrap();
    transcript.append_message(assistant("a")).await.unwrap();
    transcript
        .append_context_edit(&question, Some("edited".into()))
        .await
        .unwrap();

    let received: Vec<(u64, String)> = records.try_iter().collect();
    let seqs: Vec<u64> = received.iter().map(|(seq, _)| *seq).collect();
    assert_eq!(seqs, [1, 2, 3]);
    let loaded = LoadedTranscript {
        header: transcript.header().clone(),
        records: received.into_iter().map(|(_, json)| json).collect(),
        incomplete_tail_bytes: 0,
    };
    let (sender, _records) = mpsc::channel();
    let store = Arc::new(TestStore::channel(sender).holding(loaded));
    let reloaded = Transcript::open(store, &transcript.header().id).await.unwrap();
    assert_eq!(reloaded.entries(), transcript.entries());
    assert_eq!(texts(&reloaded), ["edited", "a"]);
    assert_eq!(reloaded.leaf_id(), transcript.leaf_id());
}

#[tokio::test]
async fn an_entry_that_could_not_be_read_back_is_not_written() {
    let (sender, records) = mpsc::channel();
    let mut transcript = Transcript::writing_to(Arc::new(TestStore::channel(sender)), header());
    transcript.append_message(Message::user("q")).await.unwrap();
    // As deep as arguments read on their own may be nested. Within a record they lie deeper,
    // which writing does not limit and reading does.
    let arguments = (0..127).fold(serde_json::json!(1), |inner, _| serde_json::json!({ "a": inner }));
    let answer = AssistantMessage::new(
        "p",
        "m",
        StopReason::ToolUse,
        vec![ContentBlock::ToolCall(ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments,
            arguments_error: None,
        })],
    );

    let error = transcript.append_message(Message::Assistant(answer)).await.unwrap_err();

    assert!(format!("{error:#}").contains("recursion limit"), "{error:#}");
    // Refused, not half done: the transcript goes on, and what it wrote opens.
    transcript.append_message(Message::user("next")).await.unwrap();
    let written: Vec<String> = records.try_iter().map(|(_, json)| json).collect();
    assert_eq!(written.len(), 2);
    assert_eq!(
        texts(&Transcript::snapshot(loaded(header(), written)).unwrap()),
        ["q", "next"]
    );
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one entry of every kind")]
async fn records_carry_the_serialized_type_of_every_entry_kind() {
    let (sender, records) = mpsc::channel();
    let mut transcript = Transcript::writing_to(Arc::new(TestStore::channel(sender)), header());
    let first = transcript.append_message(Message::user("old")).await.unwrap();
    transcript.append_message(assistant("a")).await.unwrap();
    let kept = transcript.append_message(Message::user("recent")).await.unwrap();
    let ids: Vec<String> = transcript.projection().into_iter().map(|item| item.entry_id).collect();
    let plan = || CompactionPlan {
        first_kept_entry_id: kept.clone(),
        kept_input_entry_id: None,
        source_entry_ids: ids[..2].to_vec(),
        by: SummarizedBy::Request {
            instructions: "summarize".into(),
        },
        input_bytes: 1,
    };
    let started = transcript.append_compaction_started(plan()).await.unwrap();
    transcript
        .append_compaction_failed(&started, "invalid".into(), Usage::default(), None)
        .await
        .unwrap();
    let started = transcript.append_compaction_started(plan()).await.unwrap();
    let summary = CompactionSummary {
        facts: vec![SummaryFact {
            text: "fact".into(),
            source_entry_ids: vec![first.clone()],
        }],
        inferences: vec![],
        plans: vec![],
    };
    transcript
        .append_compaction(&started, summary, Usage::default())
        .await
        .unwrap();
    let request = crate::ai::Request::new("m", transcript.messages());
    transcript
        .record_request(&request, "p", serde_json::json!({}), RequestSource::Task)
        .await
        .unwrap();
    let tool_call = ToolCall {
        id: "c1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({}),
        arguments_error: None,
    };
    let call = AssistantMessage::new(
        "p",
        "m",
        StopReason::ToolUse,
        vec![ContentBlock::ToolCall(tool_call.clone())],
    );
    transcript.append_message(Message::Assistant(call)).await.unwrap();
    transcript.append_context_edit(&first, None).await.unwrap();
    transcript
        .append_tool_call_started(&tool_call.id, &tool_call.name)
        .await
        .unwrap();
    transcript
        .append_custom_entry(CustomType::new("state").unwrap(), serde_json::json!(1))
        .await
        .unwrap();
    transcript
        .append_custom_message(CustomMessage {
            custom_type: CustomType::new("note").unwrap(),
            content: "remember".into(),
            display: true,
            details: None,
        })
        .await
        .unwrap();
    transcript
        .append_name(TranscriptName::new("checks").unwrap())
        .await
        .unwrap();

    let mut kinds: Vec<&str> = transcript.entries().iter().map(Entry::kind).collect();
    for ((_, json), entry) in records.try_iter().zip(transcript.entries()) {
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], entry.kind());
        assert_eq!(value["timestamp"], entry.timestamp());
    }
    kinds.sort_unstable();
    kinds.dedup();
    assert_eq!(kinds.len(), 11, "every entry kind was checked: {kinds:?}");
}

#[tokio::test]
async fn an_append_that_times_out_stops_later_writes() {
    let mut transcript = Transcript::writing_to(Arc::new(TestStore::unresponsive()), header());
    transcript.append_timeout = Duration::from_millis(10);

    let error = transcript.append_message(Message::user("q")).await.unwrap_err();

    assert!(error.to_string().contains("did not answer within 10ms"), "{error}");
    assert!(transcript.entries().is_empty());
    answering(&mut transcript);
    let later = transcript.append_message(Message::user("later")).await.unwrap_err();
    assert!(later.to_string().contains("outcome is unknown"), "{later}");
}

#[tokio::test]
async fn a_later_append_says_why_writes_stopped() {
    /// Why `transcript` refuses the next append.
    async fn refusal(transcript: &mut Transcript) -> String {
        transcript
            .append_message(Message::user("later"))
            .await
            .unwrap_err()
            .to_string()
    }
    let mut writing = Transcript::in_memory(header());
    assert!(writing.append_message(Message::user("q")).await.is_ok());

    let mut failed = Transcript::with_sink(header(), Box::new(FailingSink));
    failed.append_message(Message::user("q")).await.unwrap_err();
    let error = refusal(&mut failed).await;
    assert!(error.contains("an earlier write failed: disk full"), "{error}");

    let mut silent = Transcript::writing_to(Arc::new(TestStore::unresponsive()), header());
    silent.append_timeout = Duration::from_millis(10);
    silent.append_message(Message::user("q")).await.unwrap_err();
    let error = refusal(&mut silent).await;
    assert!(error.contains("did not finish within 10ms"), "{error}");

    let mut dropped = Transcript::writing_to(Arc::new(TestStore::unresponsive()), header());
    assert!(dropped.append_message(Message::user("q")).now_or_never().is_none());
    let error = refusal(&mut dropped).await;
    assert!(error.contains("interrupted before its store answered"), "{error}");

    let mut snapshot = Transcript::snapshot(loaded(header(), Vec::new())).unwrap();
    let error = refusal(&mut snapshot).await;
    assert!(error.contains("read as a snapshot, which is read-only"), "{error}");
}

#[tokio::test]
async fn an_append_dropped_while_waiting_stops_later_writes() {
    let mut transcript = Transcript::writing_to(Arc::new(TestStore::unresponsive()), header());

    // Poll once: the store has the record but has not answered, so its outcome is unknown.
    assert!(transcript.append_message(Message::user("q")).now_or_never().is_none());

    assert!(transcript.entries().is_empty());
    answering(&mut transcript);
    let later = transcript.append_message(Message::user("later")).await.unwrap_err();
    assert!(later.to_string().contains("outcome is unknown"), "{later}");
}

/// The message for a transcript of `version`, which is not the current one.
fn unsupported(version: u32) -> String {
    format!(
        "session format version {version} is not supported; only version {TRANSCRIPT_VERSION} can be read or written"
    )
}

#[tokio::test]
async fn transcripts_of_an_older_or_newer_version_are_refused() {
    for version in [1, TRANSCRIPT_VERSION - 1, TRANSCRIPT_VERSION + 1] {
        let other = TranscriptHeader { version, ..header() };
        let message =
            serde_json::json!({"type":"message","id":"a","parentId":null,"timestamp":2,"message":Message::user("hi")});
        let records = vec![message.to_string()];

        let store = TestStore::sink(Box::new(std::io::sink())).holding(loaded(other.clone(), records.clone()));
        let opened = Transcript::open(Arc::new(store), &other.id).await;
        let read = Transcript::snapshot(loaded(other.clone(), records));
        let store = Arc::new(MemoryStore::default());
        let created = Transcript::create(store.clone(), other.clone()).await;

        assert_eq!(opened.err().unwrap().to_string(), unsupported(version));
        assert_eq!(read.err().unwrap().to_string(), unsupported(version));
        assert_eq!(created.err().unwrap().to_string(), unsupported(version));
        assert!(
            store.read(&other.id).await.is_err(),
            "the store kept the refused header"
        );
    }
}

#[tokio::test]
async fn an_actor_is_recorded_with_a_prompt_and_with_no_other_message() {
    let store = Arc::new(MemoryStore::default());
    let header = header();
    let mut transcript = Transcript::create(store.clone(), header.clone()).await.unwrap();
    transcript
        .append_message_from(Message::user("first"), Some("alice".into()))
        .await
        .unwrap();
    transcript.append_message(Message::user("second")).await.unwrap();
    let recorded = transcript.entries().len();

    let error = transcript
        .append_message_from(assistant("answer"), Some("alice".into()))
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("only a person's input names an actor"),
        "{error:#}"
    );
    assert_eq!(transcript.entries().len(), recorded, "nothing is written");
    drop(transcript);
    let stored = store.read(&header.id).await.unwrap();
    let lines: Vec<serde_json::Value> = stored
        .records
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines[0]["actor"], "alice");
    assert!(lines[1].get("actor").is_none(), "{}", lines[1]);
    let reopened = Transcript::snapshot(stored).unwrap();
    assert_eq!(reopened.latest_actor(), None, "the last prompt names nobody");
}

#[tokio::test]
async fn the_latest_actor_is_that_of_the_last_prompt_of_the_branch() {
    let mut transcript = Transcript::in_memory(header());
    assert_eq!(transcript.latest_actor(), None);
    let first = transcript
        .append_message_from(Message::user("one"), Some("alice".into()))
        .await
        .unwrap();
    transcript.append_message(assistant("answer")).await.unwrap();
    assert_eq!(transcript.latest_actor(), Some("alice"), "an answer is not an input");

    transcript
        .append_message_from(Message::user("two"), Some("bob".into()))
        .await
        .unwrap();
    assert_eq!(transcript.latest_actor(), Some("bob"));

    transcript.branch(Some(&first)).unwrap();
    assert_eq!(transcript.latest_actor(), Some("alice"), "Bob spoke on another branch");
}

#[tokio::test]
async fn context_edits_cannot_target_system_messages() {
    let mut transcript = Transcript::in_memory(header());
    let system = Message::System(crate::ai::SystemMessage {
        sections: vec![],
        timestamp: 0,
    });
    let id = transcript.append_message(system).await.unwrap();
    assert!(transcript.append_context_edit(&id, None).await.is_err());
}

#[tokio::test]
async fn branches_select_a_path_and_edits_are_branch_local() {
    let mut transcript = Transcript::in_memory(header());
    let question = transcript.append_message(Message::user("q")).await.unwrap();
    let answer = transcript.append_message(assistant("a")).await.unwrap();
    transcript.append_context_edit(&answer, None).await.unwrap();
    transcript.append_message(Message::user("old branch")).await.unwrap();
    assert_eq!(texts(&transcript), ["q", "old branch"]);

    transcript.branch(Some(&answer)).unwrap();
    transcript.append_message(Message::user("new branch")).await.unwrap();
    // The edit lives on the old branch, so the answer is visible again here.
    assert_eq!(texts(&transcript), ["q", "a", "new branch"]);
    assert!(transcript.append_context_edit("missing", None).await.is_err());
    transcript.branch(Some(&question)).unwrap();
    assert!(
        transcript.append_context_edit(&answer, None).await.is_err(),
        "target not on the current branch"
    );
}
