//! 有副作用的工具调用的开始记录，以及中断的运行留下的没有结果的调用。

use std::collections::HashSet;

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{Entry, EntryKind, MessageEntry, Transcript};
use crate::ai::{Message, StopReason, ToolCall};

/// 一个即将运行的有副作用的工具调用。
///
/// 在检查与审批之后、调用运行之前立刻写入并刷新到存储。有开始记录而之后没有结果，
/// 说明调用已经开始、结果未知。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolCallStartedEntry {
    pub tool_call_id: String,
    pub tool_name: String,
}

/// 会话记录对一个被中断的调用是否已开始的记载。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartRecord {
    /// 有 `tool_call_started` 条目：调用已经开始，可能已经生效。
    Present,
    /// 没有条目：有副作用的调用从未开始。只读调用从不记录，所以对它们这一项说明不了什么。
    Absent,
    /// 发出调用的回答以 `Error` 或 `Aborted` 结束：循环不运行这种回答里的任何调用，
    /// 所以这个调用从未开始。
    NeverRun,
}

/// 当前分支末尾、在这条分支上没有记录结果的工具调用：发出它的运行因崩溃、退出或运行的 future 被丢
/// 弃，在记下结果之前停止；发出它的回答失败或被取消，所以它从未运行；或者对话回到了那个回答，
/// 使调用的记录留在了另一条分支上。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterruptedToolCall {
    pub tool_call_id: String,
    pub tool_name: String,
    pub start: StartRecord,
}

impl Transcript {
    /// 记录一个有副作用的调用即将运行。调用不在当前分支上、名字不同、已有结果或已经开始时，
    /// 失败且什么都不写。
    pub(crate) async fn append_tool_call_started(&mut self, tool_call_id: &str, tool_name: &str) -> Result<String> {
        self.append(EntryKind::ToolCallStarted(ToolCallStartedEntry {
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
        }))
        .await
    }

    /// 分支上最后一条助手消息中没有结果的调用，按调用顺序。
    ///
    /// 只有那条消息之后只跟着工具结果和不是消息的记录，并且它仍在模型投影中时，才不为空。
    /// 以 `Error` 或 `Aborted` 结束的消息中的调用都是 [`StartRecord::NeverRun`]：
    /// 循环从不运行这种回答里的工具，模型也不能把它们当作已运行的调用。
    /// 被 `context_edit` 对模型隐藏的结果仍算已记录。
    /// 在对话后来离开的分支上开始过的调用是 [`StartRecord::Present`]：回退不会撤销它做过的事。
    pub fn interrupted_tool_calls(&self) -> Vec<InterruptedToolCall> {
        self.interrupted_tool_calls_at(self.leaf.as_deref())
    }

    /// 以 `leaf` 结尾的分支的 [`interrupted_tool_calls`](Self::interrupted_tool_calls)。
    pub(super) fn interrupted_tool_calls_at(&self, leaf: Option<&str>) -> Vec<InterruptedToolCall> {
        let path = self.branch_path_from(leaf);
        // 最后一条不是工具结果的消息。自定义消息也是发给模型的消息：
        // 它之前的调用是已回答或已放弃，而不是被中断。
        let last_message = path.iter().rposition(|entry| {
            entry
                .projected()
                .is_some_and(|message| !matches!(*message, Message::ToolResult(_)))
        });
        let Some(position) = last_message else {
            return Vec::new();
        };
        let issuer = path[position];
        let EntryKind::Message(MessageEntry {
            message: Message::Assistant(answer),
            ..
        }) = &issuer.kind
        else {
            return Vec::new();
        };
        let never_ran = matches!(answer.stop_reason, StopReason::Error | StopReason::Aborted);
        if !self.projection_at(leaf).iter().any(|item| item.entry_id == issuer.id) {
            // 被省略或被摘要：模型已经看不到这些调用。
            return Vec::new();
        }
        let mut results = HashSet::new();
        let mut started = HashSet::new();
        for entry in &path[position + 1..] {
            if let EntryKind::Message(entry) = &entry.kind
                && let Message::ToolResult(result) = &entry.message
            {
                results.insert(result.tool_call_id.as_str());
            }
            if let EntryKind::ToolCallStarted(start) = &entry.kind {
                started.insert(start.tool_call_id.as_str());
            }
        }
        answer
            .tool_calls()
            .filter(|call| !results.contains(call.id.as_str()))
            .map(|call| {
                let start = if never_ran {
                    StartRecord::NeverRun
                } else if started.contains(call.id.as_str()) || self.started_off_branch(&issuer.id, &call.id) {
                    StartRecord::Present
                } else {
                    StartRecord::Absent
                };
                InterruptedToolCall {
                    tool_call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    start,
                }
            })
            .collect()
    }

    /// 回答 `issuer_id` 的调用 `call_id` 是否在会话记录中任何地方有开始记录，包括对话已经离开的分
    /// 支。被之后的回答再次使用的调用 ID 属于那个之后的回答，开始记录也是如此。
    fn started_off_branch(&self, issuer_id: &str, call_id: &str) -> bool {
        self.entries.iter().any(|entry| {
            matches!(&entry.kind, EntryKind::ToolCallStarted(start) if start.tool_call_id == call_id)
                && self
                    .ancestors(entry.parent_id.as_deref())
                    .find(|entry| issued_call(entry, call_id).is_some())
                    .is_some_and(|entry| entry.id == issuer_id)
        })
    }

    /// 调用必须是在这条分支上发出的，并且此后既没有结果，也没有更早的开始记录。
    /// 从开始记录沿分支向上走到发出调用的回答。
    pub(super) fn validate_tool_call_start(&self, parent: Option<&str>, start: &ToolCallStartedEntry) -> Result<()> {
        let id = &start.tool_call_id;
        for entry in self.ancestors(parent) {
            if let Some(call) = issued_call(entry, id) {
                ensure!(
                    call.name == start.tool_name,
                    "tool call {id:?} is {:?}, not {:?}",
                    call.name,
                    start.tool_name
                );
                return Ok(());
            }
            if let EntryKind::Message(entry) = &entry.kind
                && let Message::ToolResult(result) = &entry.message
                && result.tool_call_id == *id
            {
                bail!("tool call {id:?} already has a result");
            }
            if let EntryKind::ToolCallStarted(earlier) = &entry.kind
                && earlier.tool_call_id == *id
            {
                bail!("tool call {id:?} has already started");
            }
        }
        bail!("tool call {id:?} is not on this branch")
    }
}

/// `entry` 是发出调用 `id` 的助手消息时，返回这个调用。
fn issued_call<'a>(entry: &'a Entry, id: &str) -> Option<&'a ToolCall> {
    if let EntryKind::Message(entry) = &entry.kind
        && let Message::Assistant(answer) = &entry.message
    {
        answer.tool_calls().find(|call| call.id == id)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use super::*;
    use crate::ai::{AssistantMessage, ContentBlock, ToolCall, ToolResultMessage};
    use crate::transcript::{CustomMessage, CustomType, TranscriptHeader};

    fn transcript() -> Transcript {
        Transcript::in_memory(TranscriptHeader::new(Path::new(".")))
    }

    fn answer(stop_reason: StopReason, calls: &[(&str, &str)]) -> Message {
        let answer = AssistantMessage::new(
            "p",
            "m",
            stop_reason,
            calls
                .iter()
                .map(|(id, name)| {
                    ContentBlock::ToolCall(ToolCall {
                        id: (*id).into(),
                        name: (*name).into(),
                        arguments: json!({}),
                        arguments_error: None,
                    })
                })
                .collect(),
        );
        Message::Assistant(answer)
    }

    fn result(id: &str, name: &str) -> Message {
        Message::ToolResult(ToolResultMessage {
            tool_call_id: id.into(),
            tool_name: name.into(),
            content: "done".into(),
            images: Vec::new(),
            is_error: false,
            timestamp: 0,
            duration_ms: None,
            details: None,
            usage: None,
        })
    }

    fn starts(transcript: &Transcript) -> Vec<(String, StartRecord)> {
        transcript
            .interrupted_tool_calls()
            .into_iter()
            .map(|call| (call.tool_call_id, call.start))
            .collect()
    }

    #[tokio::test]
    async fn start_records_use_snake_case_tags_and_camel_case_fields() {
        let mut transcript = transcript();
        let issuer = transcript
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash")]))
            .await
            .unwrap();
        let id = transcript.append_tool_call_started("c1", "bash").await.unwrap();
        let line = serde_json::to_value(transcript.get(&id).unwrap()).unwrap();
        assert_eq!(line["type"], "tool_call_started");
        assert_eq!(line["parentId"], issuer);
        assert_eq!(line["toolCallId"], "c1");
        assert_eq!(line["toolName"], "bash");
        assert_eq!(
            &serde_json::from_value::<Entry>(line).unwrap(),
            transcript.get(&id).unwrap()
        );
    }

    #[tokio::test]
    async fn a_start_must_name_an_unfinished_call_issued_on_the_branch() {
        let mut transcript = transcript();
        transcript
            .append_message(answer(
                StopReason::ToolUse,
                &[("c1", "bash"), ("c2", "bash"), ("c3", "bash")],
            ))
            .await
            .unwrap();
        transcript.append_message(result("c1", "bash")).await.unwrap();
        transcript.append_tool_call_started("c2", "bash").await.unwrap();
        let before = transcript.entries().len();
        for (id, name, refused) in [
            ("c9", "bash", "is not on this branch"),
            ("c3", "read_file", "is \"bash\", not \"read_file\""),
            ("c1", "bash", "already has a result"),
            ("c2", "bash", "has already started"),
        ] {
            let error = transcript.append_tool_call_started(id, name).await.unwrap_err();
            assert!(error.to_string().contains(refused), "{id} {name}: {error:#}");
        }
        assert_eq!(transcript.entries().len(), before);
    }

    #[tokio::test]
    async fn a_reused_call_id_refers_to_the_latest_answer() {
        let mut transcript = transcript();
        transcript
            .append_message(answer(StopReason::ToolUse, &[("call_0", "bash")]))
            .await
            .unwrap();
        transcript.append_tool_call_started("call_0", "bash").await.unwrap();
        transcript.append_message(result("call_0", "bash")).await.unwrap();
        transcript
            .append_message(answer(StopReason::ToolUse, &[("call_0", "read_file")]))
            .await
            .unwrap();
        assert!(transcript.append_tool_call_started("call_0", "bash").await.is_err());
        transcript
            .append_tool_call_started("call_0", "read_file")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn interrupted_calls_are_the_unanswered_calls_of_the_last_answer_in_call_order() {
        let mut transcript = transcript();
        transcript.append_message(Message::user("go")).await.unwrap();
        transcript
            .append_message(answer(
                StopReason::ToolUse,
                &[("c1", "bash"), ("c2", "bash"), ("c3", "read_file")],
            ))
            .await
            .unwrap();
        transcript.append_tool_call_started("c1", "bash").await.unwrap();
        transcript.append_tool_call_started("c2", "bash").await.unwrap();
        transcript.append_message(result("c1", "bash")).await.unwrap();
        assert_eq!(
            starts(&transcript),
            [("c2".into(), StartRecord::Present), ("c3".into(), StartRecord::Absent)]
        );
    }

    #[tokio::test]
    async fn calls_followed_by_other_messages_or_off_the_branch_are_not_interrupted() {
        let mut transcript = transcript();
        let question = transcript.append_message(Message::user("go")).await.unwrap();
        transcript
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash")]))
            .await
            .unwrap();
        transcript.append_message(Message::user("later")).await.unwrap();
        assert!(transcript.interrupted_tool_calls().is_empty());
        transcript.branch(Some(&question)).unwrap();
        assert!(transcript.interrupted_tool_calls().is_empty());
    }

    #[tokio::test]
    async fn a_call_that_started_on_a_branch_left_behind_still_counts_as_started() {
        let mut transcript = transcript();
        transcript.append_message(Message::user("go")).await.unwrap();
        let issuer = transcript
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash"), ("c2", "read_file")]))
            .await
            .unwrap();
        transcript.append_tool_call_started("c1", "bash").await.unwrap();
        transcript.append_message(result("c1", "bash")).await.unwrap();
        transcript.append_message(result("c2", "read_file")).await.unwrap();

        // 回到回答：从这里开始的分支上，它的调用没有结果。
        transcript.branch(Some(&issuer)).unwrap();

        assert_eq!(
            starts(&transcript),
            [("c1".into(), StartRecord::Present), ("c2".into(), StartRecord::Absent)]
        );
    }

    #[tokio::test]
    async fn a_start_of_a_reused_call_id_belongs_to_the_answer_that_issued_it_last() {
        let mut transcript = transcript();
        let first = transcript
            .append_message(answer(StopReason::ToolUse, &[("call_0", "bash")]))
            .await
            .unwrap();
        transcript.append_message(result("call_0", "bash")).await.unwrap();
        transcript
            .append_message(answer(StopReason::ToolUse, &[("call_0", "bash")]))
            .await
            .unwrap();
        transcript.append_tool_call_started("call_0", "bash").await.unwrap();

        // 开始记录属于之后的回答：第一个回答的调用没有开始记录。
        transcript.branch(Some(&first)).unwrap();

        assert_eq!(starts(&transcript), [("call_0".into(), StartRecord::Absent)]);
    }

    #[tokio::test]
    async fn failed_and_cancelled_answers_never_ran_their_calls() {
        for stop_reason in [StopReason::Error, StopReason::Aborted] {
            let mut transcript = transcript();
            transcript
                .append_message(answer(stop_reason, &[("c1", "bash")]))
                .await
                .unwrap();
            assert_eq!(
                transcript.interrupted_tool_calls(),
                [InterruptedToolCall {
                    tool_call_id: "c1".into(),
                    tool_name: "bash".into(),
                    start: StartRecord::NeverRun,
                }],
                "{stop_reason:?}"
            );
        }
    }

    #[tokio::test]
    async fn context_edits_hide_answers_but_not_recorded_results() {
        let mut omitted = transcript();
        let issuer = omitted
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash")]))
            .await
            .unwrap();
        omitted.append_context_edit(&issuer, None).await.unwrap();
        assert!(omitted.interrupted_tool_calls().is_empty());

        let mut hidden = transcript();
        hidden
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash")]))
            .await
            .unwrap();
        let recorded = hidden.append_message(result("c1", "bash")).await.unwrap();
        hidden.append_context_edit(&recorded, None).await.unwrap();
        assert!(hidden.interrupted_tool_calls().is_empty());
    }

    #[tokio::test]
    async fn calls_before_a_message_from_an_extension_are_not_interrupted() {
        let mut transcript = transcript();
        transcript
            .append_message(answer(StopReason::ToolUse, &[("c1", "bash")]))
            .await
            .unwrap();
        assert_eq!(starts(&transcript), [("c1".to_string(), StartRecord::Absent)]);

        transcript
            .append_custom_message(CustomMessage {
                custom_type: CustomType::new("note").unwrap(),
                content: "status".into(),
                display: false,
                details: None,
            })
            .await
            .unwrap();

        assert!(transcript.interrupted_tool_calls().is_empty());
    }
}
