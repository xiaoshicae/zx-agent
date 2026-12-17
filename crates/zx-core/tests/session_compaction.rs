//! 存储的会话中的摘要记录：打开会话时拒绝它无法加载的记录，运行能接着摘要后的会话继续，包括钩子在内。
//! 记录与投影本身在 `zx-core` 中测试（`transcript/compaction/tests.rs`）。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_ai::{AssistantMessage, Message, StopReason, ToolResultMessage, Usage, UserMessage};
use zx_core::events::RunOutcome;
use zx_core::hooks::{ContextEdit, Hook, HookContext, HookResult};
use zx_core::transcript::{
    CompactionEntry, CompactionStartedEntry, CompactionSummary, Entry, MemoryStore, SummarizedBy, SummaryFact,
    TRANSCRIPT_VERSION, Transcript, TranscriptStore,
};
use zx_testing::{RunnerSetup, Seed, config, header, summarize};
use zx_util::time::now_ms;

fn summary(id: &str) -> CompactionSummary {
    CompactionSummary {
        facts: vec![SummaryFact {
            text: "The old observation".into(),
            source_entry_ids: vec![id.into()],
        }],
        inferences: vec!["An inference".into()],
        plans: vec!["Continue the task".into()],
    }
}

async fn seeded(transcript: &mut Transcript) -> (String, String) {
    let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
    let kept = transcript.append_message(Message::user("latest input")).await.unwrap();
    (old, kept)
}

#[tokio::test]
async fn duplicate_ids_and_unknown_records_are_rejected_without_modifying_the_session() {
    // 每条坏记录都跟在一个新会话的两条消息之后，引用其中较早那条的 ID。
    let bad_records: [fn(&str) -> Value; 2] = [
        |id| json!({"type":"context_edit","id":id,"parentId":id,"timestamp":0,"targetId":id,"replacement":null}),
        // 早于当前格式的那些格式的升级记录。
        |id| json!({"type":"format_upgrade","id":"upgrade","parentId":id,"timestamp":0,"version":TRANSCRIPT_VERSION}),
    ];
    for bad in bad_records {
        let store = Arc::new(MemoryStore::default());
        let mut transcript = Transcript::create(store.clone(), header()).await.unwrap();
        let (old, _) = seeded(&mut transcript).await;
        let session = transcript.header().id.clone();
        drop(transcript);
        // 记录绕过会话、直接写进存储，就像别的程序写下的那样。
        let loaded = store.open(&session).await.unwrap();
        let seq = u64::try_from(loaded.records.len()).unwrap() + 1;
        store.append(&session, seq, &bad(&old).to_string()).await.unwrap();
        store.close(&session);
        let stored = store.read(&session).await.unwrap().records;

        assert!(Transcript::open(store.clone(), &session).await.is_err());
        assert_eq!(store.read(&session).await.unwrap().records, stored);
    }
}

/// 一个以 `id` 调用 `read_file` 的回答，以及这次调用的结果。
fn exchange(id: &str) -> [Message; 2] {
    let assistant = AssistantMessage::new(
        "faux",
        "m",
        StopReason::ToolUse,
        vec![zx_testing::tool_call_block(id, "read_file", json!({"path": "x"}))],
    );
    let result = ToolResultMessage {
        tool_call_id: id.into(),
        tool_name: "read_file".into(),
        content: format!("value of {id}"),
        images: Vec::new(),
        is_error: false,
        timestamp: 0,
        duration_ms: None,
        details: None,
        usage: None,
    };
    [Message::Assistant(assistant), Message::ToolResult(result)]
}

/// 一个会话，在较早的一个问题之后，最新的提示词 "the task" 执行了两次调用 c1 与 c2：返回较早问题、
/// 任务与两次调用的 ID。
async fn a_prompt_with_two_calls() -> (Seed, [String; 4]) {
    let mut seed = Seed::in_memory(header()).await;
    let earlier = seed.append_message(Message::user("an earlier question")).await.unwrap();
    let task = seed.append_message(Message::user("the task")).await.unwrap();
    let [call, result] = exchange("c1");
    let first_call = seed.append_message(call).await.unwrap();
    seed.append_message(result).await.unwrap();
    let [call, result] = exchange("c2");
    let second_call = seed.append_message(call).await.unwrap();
    seed.append_message(result).await.unwrap();
    (seed, [earlier, task, first_call, second_call])
}

/// 按运行留下的样子，记录对 `seed` 的一次摘要：从 `first_kept` 起保留，摘要之前有 `kept_input`，
/// 摘要引用 `cited`。
async fn record_compaction(seed: &mut Seed, first_kept: &str, kept_input: &str, cited: &str) {
    let source_entry_ids = seed
        .raw_projection()
        .into_iter()
        .take_while(|item| item.entry_id != first_kept)
        .map(|item| item.entry_id)
        .collect();
    let started = Entry::CompactionStarted(CompactionStartedEntry {
        id: "compaction-started".into(),
        parent_id: seed.leaf_id().map(String::from),
        timestamp: now_ms(),
        first_kept_entry_id: first_kept.into(),
        kept_input_entry_id: Some(kept_input.into()),
        source_entry_ids,
        by: SummarizedBy::Request {
            instructions: "Summarize".into(),
        },
        input_bytes: 1000,
    });
    seed.append_record(started).await.unwrap();
    let done = Entry::Compaction(CompactionEntry {
        id: "compaction".into(),
        parent_id: Some("compaction-started".into()),
        timestamp: now_ms(),
        compaction_id: "compaction-started".into(),
        summary: summary(cited),
        usage: Usage::default(),
    });
    seed.append_record(done).await.unwrap();
}

#[tokio::test]
async fn a_context_plan_that_ends_a_summary_still_edits_the_messages_it_named() {
    /// 修改保留的输入（这会终结读过它的摘要），并裁剪 c2 的结果。
    struct ReviseTheTaskAndTrimC2;

    #[async_trait]
    impl Hook for ReviseTheTaskAndTrimC2 {
        async fn transform_context(&self, messages: &[Message], _ctx: &HookContext) -> HookResult<Vec<ContextEdit>> {
            let task = messages.iter().position(
                |message| matches!(message, Message::User(UserMessage { content, .. }) if content == "the task"),
            );
            let c2 = messages
                .iter()
                .position(|message| matches!(message, Message::ToolResult(result) if result.content == "value of c2"));
            Ok(match (task, c2) {
                (Some(task), Some(c2)) => vec![
                    ContextEdit::ReplaceText {
                        index: task,
                        text: "the task, revised".into(),
                    },
                    ContextEdit::ReplaceText {
                        index: c2,
                        text: "trimmed".into(),
                    },
                ],
                _ => Vec::new(),
            })
        }
    }
    let (mut transcript, [_, task, first_call, second_call]) = a_prompt_with_two_calls().await;
    record_compaction(&mut transcript, &second_call, &task, &first_call).await;
    assert!(transcript.latest_compaction().is_some(), "the summary stands in for c1");
    let provider = Arc::new(FauxProvider::new([FauxStep::text("done")]));
    let mut config = config(provider.clone(), vec![]);
    config.hooks.push("revise", Arc::new(ReviseTheTaskAndTrimC2));
    let (runner, _) = RunnerSetup {
        session: transcript.into(),
        ..RunnerSetup::new(config)
    }
    .build()
    .await;

    let report = runner.continue_run().await.unwrap();

    assert_eq!(report.outcome, RunOutcome::Completed, "{report:?}");
    let sent = summarize(&provider.requests()[0].messages);
    assert!(sent.iter().any(|message| message == "tool:c2=trimmed"), "{sent:?}");
    assert!(sent.iter().any(|message| message == "tool:c1=value of c1"), "{sent:?}");
}
