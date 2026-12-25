use serde_json::json;

use super::{CompactionStartedEntry, CompactionSummary, SummarizedBy, summary_input, summary_messages};
use crate::ai::{
    AssistantMessage, ContentBlock, Message, Request, StopReason, SystemMessage, SystemPrompt, ToolCall,
    ToolResultMessage, Usage, UserMessage,
};
use crate::time::now_ms;
use crate::transcript::test_support::{header, loaded, records_of, seeded, start, summary};
use crate::transcript::{EntryKind, RequestSource, Transcript};

/// 每条消息写成角色加内容，例如 `user:latest input`，与集成测试的 `zx_testing::summarize` 写法相同。
fn summarize(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| match message {
            Message::System(system) => {
                let names: Vec<&str> = system.sections.iter().map(|change| change.name.as_str()).collect();
                format!("system:{}", names.join(","))
            }
            Message::User(UserMessage { content, .. }) => format!("user:{content}"),
            Message::Assistant(answer) => {
                let calls: Vec<String> = answer.tool_calls().map(|call| call.id.clone()).collect();
                if calls.is_empty() {
                    format!("assistant:{}", answer.text())
                } else {
                    format!("assistant:calls[{}]", calls.join(","))
                }
            }
            Message::ToolResult(result) => format!(
                "tool:{}={}{}",
                result.tool_call_id,
                result.content,
                if result.is_error { "!" } else { "" }
            ),
        })
        .collect()
}

#[tokio::test]
async fn a_compaction_replaces_only_the_old_prefix_and_preserves_all_system_updates() {
    let mut transcript = Transcript::in_memory(header());
    let first_system = Message::System(SystemMessage {
        sections: SystemPrompt::default().diff(&SystemPrompt::default().with_section("preamble", "first")),
        timestamp: now_ms(),
    });
    transcript.append_message(first_system.clone()).await.unwrap();
    let old = transcript
        .append_message(Message::user("observed something"))
        .await
        .unwrap();
    let second_system = Message::System(SystemMessage {
        sections: SystemPrompt::default().diff(&SystemPrompt::default().with_section("environment", "updated")),
        timestamp: now_ms(),
    });
    transcript.append_message(second_system.clone()).await.unwrap();
    let kept = transcript.append_message(Message::user("latest input")).await.unwrap();
    let raw = transcript.raw_projection();
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    let done = transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    let projection = transcript.projection();
    assert_eq!(
        projection
            .iter()
            .filter(|item| matches!(item.message, Message::System(_)))
            .map(|item| item.message.clone())
            .collect::<Vec<_>>(),
        [first_system, second_system]
    );
    assert_eq!(projection[2].entry_id, done);
    assert!(
        matches!(&projection[2].message, Message::User(UserMessage { content, .. }) if content.contains(&old) && content.contains("Inferences (not independently verified)"))
    );
    assert_eq!(projection[3].entry_id, kept);
    assert_eq!(transcript.raw_projection(), raw);
}

#[tokio::test]
async fn unfinished_and_failed_compactions_do_not_change_the_context() {
    let mut transcript = Transcript::in_memory(header());
    let (_, kept) = seeded(&mut transcript).await;
    let before = transcript.messages();
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    assert_eq!(transcript.messages(), before);
    transcript
        .append_compaction_failed(&started, "cancelled".into(), Usage::default(), None)
        .await
        .unwrap();
    assert_eq!(transcript.messages(), before);
    assert!(
        transcript
            .append_compaction(&started, summary("unknown"), Usage::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("already finished")
    );
}

#[tokio::test]
async fn a_completed_compaction_accepts_neither_a_second_result_nor_a_failure() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    let recorded = transcript.entries().len();

    let again = transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap_err();
    let failed = transcript
        .append_compaction_failed(&started, "late".into(), Usage::default(), None)
        .await
        .unwrap_err();

    assert!(again.to_string().contains("already finished"), "{again:#}");
    assert!(failed.to_string().contains("already finished"), "{failed:#}");
    assert_eq!(transcript.entries().len(), recorded);
}

#[tokio::test]
async fn compactions_are_branch_local_and_references_to_other_branches_are_rejected() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    let done = transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    let compacted = transcript.messages();
    transcript.branch(Some(&old)).unwrap();
    let other = transcript
        .append_message(Message::user("different branch"))
        .await
        .unwrap();
    assert_eq!(transcript.messages().len(), 2);
    assert!(
        transcript
            .append_compaction(&started, summary(&old), Usage::default())
            .await
            .unwrap_err()
            .to_string()
            .contains("not on this branch")
    );
    let mut invalid = start(&transcript, &other);
    invalid.first_kept_entry_id = kept;
    assert!(transcript.append_compaction_started(invalid).await.is_err());
    transcript.branch(Some(&done)).unwrap();
    assert_eq!(transcript.messages(), compacted);
}

#[tokio::test]
async fn editing_summarized_evidence_falls_back_to_originals_with_the_edit_applied() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    transcript
        .append_context_edit(&old, Some("corrected observation".into()))
        .await
        .unwrap();
    assert!(transcript.latest_compaction().is_none());
    assert_eq!(
        summarize(&transcript.messages()),
        ["user:corrected observation", "user:latest input"]
    );
}

#[tokio::test]
async fn omitting_the_first_kept_message_keeps_the_summary_in_place_of_the_old_prefix() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    transcript.append_message(Message::user("after")).await.unwrap();
    transcript.append_context_edit(&kept, None).await.unwrap();
    // 保留的消息不是被摘要的依据，所以摘要仍然有效。
    assert!(transcript.latest_compaction().is_some());
    let messages = summarize(&transcript.messages());
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages[0].starts_with("user:<context_summary>"), "{messages:?}");
    assert_eq!(messages[1], "user:after");
}

#[tokio::test]
async fn a_compaction_cannot_finish_after_its_source_was_edited_during_the_summary_request() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_context_edit(&old, Some("corrected observation".into()))
        .await
        .unwrap();
    assert!(
        transcript
            .append_compaction(&started, summary(&old), Usage::default())
            .await
            .is_err(),
        "a stale summary must not hide a corrected source"
    );
}

#[tokio::test]
async fn invalid_fact_references_or_empty_summaries_never_append_a_success_record() {
    let mut transcript = Transcript::in_memory(header());
    let (_, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    let count = transcript.entries().len();
    for invalid in [
        summary("unknown"),
        CompactionSummary {
            facts: vec![],
            inferences: vec![],
            plans: vec![],
        },
    ] {
        assert!(
            transcript
                .append_compaction(&started, invalid, Usage::default())
                .await
                .is_err()
        );
        assert_eq!(transcript.entries().len(), count);
    }
}

#[tokio::test]
async fn an_invalid_start_writes_nothing() {
    let mut transcript = Transcript::in_memory(header());
    let (_, kept) = seeded(&mut transcript).await;
    let mut invalid = start(&transcript, &kept);
    invalid.source_entry_ids.push("invented".into());
    assert!(transcript.append_compaction_started(invalid).await.is_err());
    assert_eq!(transcript.entries().len(), 2);
}

#[tokio::test]
async fn serialized_compaction_records_use_camel_case_fields_and_snake_case_tags() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    let EntryKind::Compaction(entry) = &transcript.entries().last().unwrap().kind else {
        panic!("compaction");
    };
    let json = serde_json::to_value(transcript.entries().last().unwrap()).unwrap();
    assert_eq!(json["type"], "compaction");
    assert_eq!(json["compactionId"], started);
    assert_eq!(json["summary"]["facts"][0]["sourceEntryIds"][0], old);
    assert_eq!(entry.summary.facts[0].text, "The old observation");
    // 边界只记录一次，由开始记录记下。
    let fields: Vec<&str> = json.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        fields,
        [
            "id",
            "parentId",
            "timestamp",
            "type",
            "compactionId",
            "summary",
            "usage"
        ]
    );
    let start = serde_json::to_value(transcript.get(&started).unwrap()).unwrap();
    assert_eq!(start["firstKeptEntryId"], kept);
}

#[tokio::test]
async fn a_loaded_compaction_keeps_from_the_boundary_its_start_records() {
    let mut transcript = Transcript::in_memory(header());
    let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
    // 不是最新输入：只有开始记录说明摘要从这里起保留。
    let kept = transcript.append_message(Message::user("kept question")).await.unwrap();
    transcript.append_message(Message::user("latest input")).await.unwrap();
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();

    let reopened = Transcript::snapshot(loaded(transcript.header().clone(), records_of(&transcript))).unwrap();

    assert_eq!(reopened.latest_compaction_boundary(), Some(kept.as_str()));
    let messages = summarize(&reopened.messages());
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert!(messages[0].starts_with("user:<context_summary>"), "{messages:?}");
    assert_eq!(messages[1..], ["user:kept question", "user:latest input"]);
}

#[tokio::test]
async fn a_summary_request_is_rebuilt_from_its_request_configuration_and_the_instructions_of_its_start() {
    let mut transcript = Transcript::in_memory(header());
    let (_, kept) = seeded(&mut transcript).await;
    // 摘要读什么：它边界之前的记录。
    let read: Vec<_> = transcript
        .raw_projection()
        .into_iter()
        .take_while(|item| item.entry_id != kept)
        .collect();
    let started = transcript
        .append_compaction_started(start(&transcript, &kept))
        .await
        .unwrap();
    let sent = Request {
        max_tokens: Some(77),
        ..Request::new(
            "summary-model",
            summary_messages("Summarize", summary_input(&read).unwrap(), 5, 6),
        )
    };
    let checkpoint = RequestSource::Summary {
        compaction_id: started.clone(),
        system_timestamp: 5,
        user_timestamp: 6,
    };
    let id = transcript
        .record_request(&sent, "summary-provider", json!({"dialect": "x"}), checkpoint)
        .await
        .unwrap();

    let reopened = Transcript::snapshot(loaded(transcript.header().clone(), records_of(&transcript))).unwrap();
    let (config, rebuilt) = reopened.replay_request(&id).unwrap();

    assert_eq!(rebuilt, sent);
    assert_eq!(
        (config.provider.as_str(), config.model.as_str(), config.max_tokens),
        ("summary-provider", "summary-model", Some(77))
    );
    // 开始记录保存请求中唯一一项其他记录都没有的内容。
    let start = serde_json::to_value(reopened.get(&started).unwrap()).unwrap();
    assert_eq!(start["request"], json!({"instructions": "Summarize"}));
}

#[tokio::test]
async fn a_start_records_either_the_request_or_the_name_of_the_summarizer() {
    let mut transcript = Transcript::in_memory(header());
    let (old, kept) = seeded(&mut transcript).await;
    let by_model = start(&transcript, &kept);
    let asked = transcript.append_compaction_started(by_model).await.unwrap();
    transcript
        .append_compaction_failed(&asked, "invalid".into(), Usage::default(), None)
        .await
        .unwrap();
    let by_summarizer = CompactionStartedEntry {
        by: SummarizedBy::Summarizer("notes".into()),
        ..start(&transcript, &kept)
    };
    let made = transcript.append_compaction_started(by_summarizer).await.unwrap();
    transcript
        .append_compaction(&made, summary(&old), Usage::default())
        .await
        .unwrap();

    // 各条记录，与会话记录的存储收到的一样。
    let records = records_of(&transcript);
    let lines: Vec<serde_json::Value> = records
        .iter()
        .map(|record| serde_json::from_str(record).unwrap())
        .collect();
    let starts: Vec<_> = lines
        .iter()
        .filter(|line| line["type"] == "compaction_started")
        .collect();
    assert_eq!(starts[0]["request"], json!({"instructions": "Summarize"}));
    assert!(starts[0].get("summarizer").is_none());
    assert_eq!(starts[1]["summarizer"], "notes");
    assert!(starts[1].get("request").is_none());
    // 两者都能再次加载，各自与写入时相同。
    let reopened = Transcript::snapshot(loaded(transcript.header().clone(), records)).unwrap();
    let recorded: Vec<&SummarizedBy> = reopened
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::CompactionStarted(started) => Some(&started.by),
            _ => None,
        })
        .collect();
    assert!(matches!(recorded[0], SummarizedBy::Request { instructions } if instructions == "Summarize"));
    assert_eq!(recorded[1], &SummarizedBy::Summarizer("notes".into()));
    assert_eq!(reopened.messages().len(), 2, "the summary and the latest input");
}

#[tokio::test]
async fn a_summarizer_needs_a_name_and_has_no_request_in_the_transcript() {
    let mut transcript = Transcript::in_memory(header());
    let (_, kept) = seeded(&mut transcript).await;
    let nameless = CompactionStartedEntry {
        by: SummarizedBy::Summarizer(" ".into()),
        ..start(&transcript, &kept)
    };
    let error = transcript.append_compaction_started(nameless).await.unwrap_err();
    assert!(format!("{error:#}").contains("the summarizer has no name"), "{error:#}");

    let named = CompactionStartedEntry {
        by: SummarizedBy::Summarizer("notes".into()),
        ..start(&transcript, &kept)
    };
    let started = transcript.append_compaction_started(named).await.unwrap();
    let request = Request {
        max_tokens: Some(100),
        ..Request::new("m", Vec::new())
    };
    let source = RequestSource::Summary {
        compaction_id: started,
        system_timestamp: now_ms(),
        user_timestamp: now_ms(),
    };
    let error = transcript
        .record_request(&request, "faux", json!({}), source)
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("is summarized by \"notes\", not by a request"),
        "{error:#}"
    );
}

/// 以 `id` 调用 `read_file` 的回答，以及这次调用的结果。
fn exchange(id: &str) -> [Message; 2] {
    let assistant = AssistantMessage::new(
        "faux",
        "m",
        StopReason::ToolUse,
        vec![ContentBlock::ToolCall(ToolCall {
            id: id.into(),
            name: "read_file".into(),
            arguments: json!({"path": "x"}),
            arguments_error: None,
        })],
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

/// 一份会话记录：在先前的一个问题之后，最近一次运行为“the task”发出了两个调用 c1 与 c2。
/// 返回先前问题、任务与两个调用的 ID。
async fn a_run_with_two_calls() -> (Transcript, [String; 4]) {
    let mut transcript = Transcript::in_memory(header());
    let earlier = transcript
        .append_message(Message::user("an earlier question"))
        .await
        .unwrap();
    let task = transcript.append_message(Message::user("the task")).await.unwrap();
    let [call, result] = exchange("c1");
    let first_call = transcript.append_message(call).await.unwrap();
    transcript.append_message(result).await.unwrap();
    let [call, result] = exchange("c2");
    let second_call = transcript.append_message(call).await.unwrap();
    transcript.append_message(result).await.unwrap();
    (transcript, [earlier, task, first_call, second_call])
}

#[tokio::test]
async fn a_compaction_inside_a_run_keeps_the_input_of_that_run_before_its_summary() {
    let (mut transcript, [earlier, task, first_call, kept]) = a_run_with_two_calls().await;

    // 只有边界之前的最新输入可以被保留。
    let wrong = CompactionStartedEntry {
        kept_input_entry_id: Some(earlier.clone()),
        ..start(&transcript, &kept)
    };
    let error = transcript.append_compaction_started(wrong).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("is not the latest input before its boundary"),
        "{error:#}"
    );

    let inside = CompactionStartedEntry {
        kept_input_entry_id: Some(task.clone()),
        ..start(&transcript, &kept)
    };
    let started = transcript.append_compaction_started(inside).await.unwrap();
    transcript
        .append_compaction(&started, summary(&first_call), Usage::default())
        .await
        .unwrap();

    let messages = summarize(&transcript.messages());
    assert_eq!(messages.len(), 4, "{messages:?}");
    assert_eq!(messages[0], "user:the task");
    assert!(messages[1].starts_with("user:<context_summary>"), "{messages:?}");
    assert_eq!(messages[2..], ["assistant:calls[c2]", "tool:c2=value of c2"]);
    let lines: Vec<serde_json::Value> = transcript
        .entries()
        .iter()
        .map(|entry| serde_json::to_value(entry).unwrap())
        .collect();
    let recorded = lines.iter().find(|line| line["type"] == "compaction_started").unwrap();
    assert_eq!(recorded["keptInputEntryId"], task);
}

#[tokio::test]
async fn the_kept_tail_never_splits_an_assistant_tool_result_exchange() {
    let mut transcript = Transcript::in_memory(header());
    let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
    let [call, result] = exchange("c");
    let call = transcript.append_message(call).await.unwrap();
    let result = transcript.append_message(result).await.unwrap();
    assert!(
        transcript
            .append_compaction_started(start(&transcript, &result))
            .await
            .is_err()
    );
    let started = transcript
        .append_compaction_started(start(&transcript, &call))
        .await
        .unwrap();
    transcript
        .append_compaction(&started, summary(&old), Usage::default())
        .await
        .unwrap();
    let messages = transcript.messages();
    assert!(
        matches!(&messages[1], Message::Assistant(assistant) if assistant.tool_calls().next().is_some_and(|call| call.id == "c"))
    );
    assert!(matches!(&messages[2], Message::ToolResult(result) if result.tool_call_id == "c"));
}
