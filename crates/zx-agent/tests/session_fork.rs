//! 分叉会话（pi: `createBranchedSession`）：新会话以另一个会话的一条分支开始，原样复制，
//! 并记录它从哪里来。

use std::sync::Arc;

use serde_json::json;
use zx_agent::ai::faux::{FauxProvider, FauxStep};
use zx_agent::ai::{Message, ToolResultMessage};
use zx_agent::events::RunOutcome;
use zx_agent::transcript::{Entry, StartRecord, TRANSCRIPT_VERSION, Transcript, TranscriptHeader};
use zx_testing::{RunnerSetup, Seed, config, header, read_lines, replayed_requests, tool_call_answer};

fn ids(entries: &[&Entry]) -> Vec<String> {
    entries.iter().map(|entry| entry.id().to_string()).collect()
}

#[tokio::test]
async fn a_fork_copies_one_branch_unchanged_and_names_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source.jsonl");
    let mut source = zx_testing::create_session_file(&source_path, header()).await.unwrap();
    source.append_message(Message::user("question")).await.unwrap();
    let answer = source.append_message(Message::user("first answer")).await.unwrap();
    source.append_message(Message::user("abandoned")).await.unwrap();
    source.branch(Some(&answer)).unwrap();
    let kept = source.append_message(Message::user("kept")).await.unwrap();
    let fork_path = dir.path().join("fork.jsonl");

    let mut fork = zx_testing::create_session_file(&fork_path, source.fork_header(dir.path()))
        .await
        .unwrap();
    let copied = fork.copy_branch(&source, &kept).await.unwrap();

    assert_eq!(copied, 3);
    assert_eq!(ids(&fork.branch_path()), ids(&source.branch_path()));
    assert_eq!(fork.leaf_id(), Some(kept.as_str()));
    assert_eq!(fork.messages(), source.messages());
    // 条目按来源写下的样子逐字节写入。
    let source_lines = read_lines(&source_path);
    let fork_lines = read_lines(&fork_path);
    let abandoned = &source_lines[3];
    assert_eq!(
        fork_lines[1..],
        [
            source_lines[1].clone(),
            source_lines[2].clone(),
            source_lines[4].clone()
        ]
    );
    assert!(!fork_lines.contains(abandoned));
    let header = &fork_lines[0];
    assert_eq!(header["forkedFrom"], source_lines[0]["id"]);
    assert_eq!(header["cwd"], dir.path().display().to_string());
    assert_ne!(header["id"], source_lines[0]["id"]);
    // 每个头部都有的内容，加上父会话：分叉的头部同样不写模型。
    let fields: Vec<&str> = header.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(fields, ["type", "version", "id", "timestamp", "cwd", "forkedFrom"]);
    // 分叉是普通的会话：可以重新打开，也能接收新条目。
    drop(fork);
    let mut reopened = zx_testing::open_session_file(&fork_path).await.unwrap();
    reopened.append_message(Message::user("more")).await.unwrap();
    assert_eq!(reopened.messages().len(), 4);
    assert_eq!(
        read_lines(&source_path).len(),
        source_lines.len(),
        "the source is unchanged"
    );
}

#[tokio::test]
async fn requests_of_the_copied_branch_replay_from_the_fork() {
    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(FauxProvider::new([FauxStep::text("answer")]));
    let (runner, _) = RunnerSetup {
        session: zx_testing::create_session_file(&dir.path().join("source.jsonl"), header())
            .await
            .unwrap()
            .into(),
        ..RunnerSetup::new(config(provider.clone(), vec![]))
    }
    .build()
    .await;
    let report = runner.run("go").await;
    assert_eq!(report.outcome, RunOutcome::Completed);
    let source = &runner.transcript();
    let leaf = source.leaf_id().unwrap().to_string();
    let fork_path = dir.path().join("fork.jsonl");

    let mut fork = zx_testing::create_session_file(&fork_path, source.fork_header(dir.path()))
        .await
        .unwrap();
    fork.copy_branch(source, &leaf).await.unwrap();
    drop(fork);

    let fork = zx_testing::open_session_file(&fork_path).await.unwrap();
    assert_eq!(replayed_requests(&fork), provider.requests());
}

#[tokio::test]
async fn a_branch_is_copied_only_into_an_empty_transcript() {
    let mut source = Transcript::in_memory(header());
    let leaf = source.append_message(Message::user("q")).await.unwrap();

    let mut busy = Transcript::in_memory(source.fork_header(std::path::Path::new(".")));
    busy.append_message(Message::user("already here")).await.unwrap();
    let error = busy.copy_branch(&source, &leaf).await.unwrap_err();
    assert!(error.to_string().contains("empty session"), "{error}");

    let mut fresh = Transcript::in_memory(source.fork_header(std::path::Path::new(".")));
    let error = fresh.copy_branch(&source, "missing").await.unwrap_err();
    assert!(error.to_string().contains("entry missing not found"), "{error}");
    assert!(fresh.entries().is_empty());
    // 父会话以 ID 指明，所以没有被任何存储保存的来源也有父会话。
    assert_eq!(fresh.header().forked_from, Some(source.header().id.clone()));
    assert_eq!(fresh.header().version, TRANSCRIPT_VERSION);
}

/// 会话分支末尾缺少结果的调用，以及会话对这些调用的开始记录所知的情况。
fn unanswered(session: &Transcript) -> Vec<(String, StartRecord)> {
    session
        .interrupted_tool_calls()
        .into_iter()
        .map(|call| (call.tool_call_id, call.start))
        .collect()
}

#[tokio::test]
async fn a_fork_that_ends_at_an_answer_knows_which_of_its_calls_started() {
    let mut source = Seed::in_memory(header()).await;
    source.append_message(Message::user("fix it")).await.unwrap();
    let answer = source
        .append_message(tool_call_answer("p", "m", "bash", json!({})))
        .await
        .unwrap();
    source.record_tool_call_started("c1", "bash").await.unwrap();
    source
        .append_message(Message::ToolResult(ToolResultMessage {
            tool_call_id: "c1".into(),
            tool_name: "bash".into(),
            content: "done".into(),
            images: Vec::new(),
            is_error: false,
            timestamp: 0,
            duration_ms: None,
            details: None,
            usage: None,
        }))
        .await
        .unwrap();

    let mut fork = Transcript::in_memory(source.fork_header(std::path::Path::new(".")));
    let copied = fork.copy_branch(&source, &answer).await.unwrap();

    // 在来源中，开始记录与结果都在回答之后，所以两者都不复制；分叉对这次调用的判断，
    // 与来源回到这个回答后的判断相同。
    assert_eq!(copied, 2);
    source.branch(Some(&answer)).unwrap();
    assert_eq!(unanswered(&source), [("c1".to_string(), StartRecord::Present)]);
    assert_eq!(unanswered(&fork), unanswered(&source));
}

#[test]
fn a_fork_keeps_the_labels_of_its_source() {
    let labels = std::collections::BTreeMap::from([("tenant".to_string(), "acme".to_string())]);
    let source = Transcript::in_memory(TranscriptHeader {
        labels: labels.clone(),
        ..header()
    });

    let fork = source.fork_header(std::path::Path::new("/elsewhere"));

    assert_eq!(fork.labels, labels);
    assert_ne!(fork.id, source.header().id);
}

#[test]
fn headers_without_a_parent_keep_their_format() {
    let plain = header();
    let json = serde_json::to_value(&plain).unwrap();
    assert!(json.get("forkedFrom").is_none(), "{json}");
    // 没有 forkedFrom 的头部读回后没有父会话。
    let old: TranscriptHeader = serde_json::from_value(json).unwrap();
    assert_eq!(old.forked_from, None);
    let forked = TranscriptHeader {
        forked_from: Some("parent-id".into()),
        ..header()
    };
    assert_eq!(serde_json::to_value(&forked).unwrap()["forkedFrom"], "parent-id");
}
