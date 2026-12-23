//! 一条分支投影给模型的内容：经过上下文修正的消息，其中仍然有效的最新摘要代替它所替换的记录；
//! 以及回答报告的用量还覆盖这段上下文的多少。

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use serde::Serialize;

use super::{CompactionEntry, CompactionStartedEntry, Entry, EntryKind, Transcript};
use crate::ai::{ContentBlock, Image, Message, ToolResultMessage, Usage, UserMessage};

/// 模型可见的一条消息，以及它来自的条目。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedMessage {
    pub entry_id: String,
    pub message: Message,
}

/// 承载消息的东西：消息本身，或带着条目的投影消息。
pub(crate) trait HasMessage {
    fn message(&self) -> &Message;
    fn message_mut(&mut self) -> &mut Message;
    /// 承载者的副本，用 `message` 代替它自己的消息。
    fn with_message(&self, message: Message) -> Self;
}

impl HasMessage for Message {
    fn message(&self) -> &Message {
        self
    }

    fn message_mut(&mut self) -> &mut Message {
        self
    }

    fn with_message(&self, message: Message) -> Self {
        message
    }
}

impl HasMessage for ProjectedMessage {
    fn message(&self) -> &Message {
        &self.message
    }

    fn message_mut(&mut self) -> &mut Message {
        &mut self.message
    }

    fn with_message(&self, message: Message) -> Self {
        Self {
            entry_id: self.entry_id.clone(),
            message,
        }
    }
}

/// `message` 是否带有工具结果的细节或用量，这些只给观察者看。
fn has_details(message: &Message) -> bool {
    matches!(message, Message::ToolResult(result) if result.details.is_some() || result.usage.is_some())
}

fn drop_details(message: &mut Message) {
    if let Message::ToolResult(result) = message {
        result.details = None;
        result.usage = None;
    }
}

/// 模型能看到的 `items`：不带工具结果的细节与用量。摘要请求与上下文大小用它，
/// 因为 provider 从不发送这两样。只有消息带有它们时才复制。
pub(crate) fn without_details<T: HasMessage + Clone>(items: &[T]) -> Cow<'_, [T]> {
    if !items.iter().any(|item| has_details(item.message())) {
        return Cow::Borrowed(items);
    }
    let mut copy = items.to_vec();
    copy.iter_mut().for_each(|item| drop_details(item.message_mut()));
    Cow::Owned(copy)
}

/// `message` 的图片：用户消息或工具结果的图片。
fn images_of(message: &Message) -> &[Image] {
    match message {
        Message::User(UserMessage { images, .. }) => images,
        Message::ToolResult(result) => &result.images,
        Message::System(_) | Message::Assistant(_) => &[],
    }
}

/// `items` 共有多少张图片。
pub(crate) fn image_count<T: HasMessage>(items: &[T]) -> usize {
    items.iter().map(|item| images_of(item.message()).len()).sum()
}

/// 对话文本携带的 `items`，例如摘要请求或大小估算用的：经过 [`without_details`]，并略去图片数据、
/// 保留其媒体类型。只有某项带有细节或图片时才复制，且从不复制图片数据。
pub(crate) fn as_text<T: HasMessage + Clone>(items: &[T]) -> Cow<'_, [T]> {
    let plain = |item: &T| !has_details(item.message()) && images_of(item.message()).is_empty();
    if items.iter().all(plain) {
        return Cow::Borrowed(items);
    }
    let copy = items.iter().map(|item| {
        if plain(item) {
            item.clone()
        } else {
            item.with_message(text_copy(item.message()))
        }
    });
    Cow::Owned(copy.collect())
}

/// 不带工具结果细节和用量、也不带图片数据的 `message` 副本；逐个字段构造，免得先复制数据再清掉。
fn text_copy(message: &Message) -> Message {
    let blank = |images: &[Image]| {
        images
            .iter()
            .map(|image| Image {
                mime_type: image.mime_type.clone(),
                data: String::new(),
            })
            .collect()
    };
    match message {
        Message::User(UserMessage {
            content,
            images,
            timestamp,
            kind,
        }) => Message::User(UserMessage {
            content: content.clone(),
            images: blank(images),
            timestamp: *timestamp,
            kind: *kind,
        }),
        Message::ToolResult(ToolResultMessage {
            tool_call_id,
            tool_name,
            content,
            images,
            is_error,
            timestamp,
            duration_ms,
            details: _,
            usage: _,
        }) => Message::ToolResult(ToolResultMessage {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            content: content.clone(),
            images: blank(images),
            is_error: *is_error,
            timestamp: *timestamp,
            duration_ms: *duration_ms,
            details: None,
            usage: None,
        }),
        Message::System(_) | Message::Assistant(_) => message.clone(),
    }
}

/// 像上下文修正的替换那样，把 `message` 的文本换成 `text`：用户消息或工具结果的内容（图片保留），
/// 或助手消息的各个块（变成一个文本块）。system 消息保留它的段落：提示词的变化只追加、从不修正。
/// 调用方修改的是给模型的副本，从不修改记录。
pub(crate) fn replace_text(message: &mut Message, text: &str) {
    match message {
        Message::System(_) => {}
        Message::User(UserMessage { content, .. }) => *content = text.to_string(),
        Message::Assistant(answer) => answer.content = vec![ContentBlock::Text { text: text.to_string() }],
        Message::ToolResult(result) => result.content = text.to_string(),
    }
}

/// 同一目标上，后来的修正生效，包括对摘要旁保留的消息的修正。
fn edits_on<'a>(path: &[&'a Entry]) -> HashMap<&'a str, &'a Option<String>> {
    path.iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::ContextEdit(edit) => Some((edit.target_id.as_str(), &edit.replacement)),
            _ => None,
        })
        .collect()
}

fn project(entry: &Entry, edits: &HashMap<&str, &Option<String>>) -> Option<ProjectedMessage> {
    let replacement = match edits.get(entry.id.as_str()) {
        Some(None) => return None,
        Some(Some(text)) => Some(text),
        None => None,
    };
    let mut message = entry.projected()?.into_owned();
    if let Some(text) = replacement {
        replace_text(&mut message, text);
    }
    Some(ProjectedMessage {
        entry_id: entry.id.clone(),
        message,
    })
}

impl Transcript {
    /// 当前分支上模型可见的消息。
    pub fn messages(&self) -> Vec<Message> {
        self.projection()
            .into_iter()
            .map(|projected| projected.message)
            .collect()
    }

    /// 当前分支上，条目追加在位置 `from` 或之后的投影消息，这样一次运行只报告自己的回答，
    /// 不报告更早运行的。
    pub(crate) fn messages_since(&self, from: usize) -> Vec<Message> {
        let added: HashSet<&str> = self.entries[from..]
            .iter()
            .filter(|entry| entry.projected().is_some())
            .map(|entry| entry.id.as_str())
            .collect();
        self.projection()
            .into_iter()
            .filter(|projected| added.contains(projected.entry_id.as_str()))
            .map(|projected| projected.message)
            .collect()
    }

    /// 当前分支在任何摘要之前的投影消息：应用了上下文修正，不计摘要。
    pub fn raw_projection(&self) -> Vec<ProjectedMessage> {
        Self::raw_projection_from(&self.branch_path())
    }

    /// `path` 在任何摘要之前投影出的消息：应用了上下文修正，不计摘要。
    pub(super) fn raw_projection_from(path: &[&Entry]) -> Vec<ProjectedMessage> {
        let edits = edits_on(path);
        path.iter().filter_map(|entry| project(entry, &edits)).collect()
    }

    /// 当前分支上模型可见的消息，以及它们的来源条目。
    pub fn projection(&self) -> Vec<ProjectedMessage> {
        self.projection_at(self.leaf.as_deref())
    }

    /// 到 `leaf` 为止的分支上模型可见的消息，以及它们的来源条目。
    pub(super) fn projection_at(&self, leaf: Option<&str>) -> Vec<ProjectedMessage> {
        let path = self.branch_path_from(leaf);
        let Some((compaction, done, started)) = Self::compaction_in_effect_on(&path) else {
            return Self::raw_projection_from(&path);
        };
        // 边界按记录顺序确定，即使后来的修正省略了那条消息。
        let Some(cut) = path.iter().position(|entry| entry.id == started.first_kept_entry_id) else {
            return Self::raw_projection_from(&path);
        };
        let edits = edits_on(&path);
        let kept_input_id = started.kept_input_entry_id.as_deref();
        // 投影之前先看条目类型：被摘要的工具内容从不克隆。
        let mut projected: Vec<_> = path[..cut]
            .iter()
            .filter(|entry| {
                Some(entry.id.as_str()) == kept_input_id
                    || matches!(&entry.kind, EntryKind::Message(message) if matches!(message.message, Message::System(_)))
            })
            .filter_map(|entry| project(entry, &edits))
            .collect();
        projected.push(ProjectedMessage {
            entry_id: compaction.id.clone(),
            message: done.summary.message(compaction.timestamp),
        });
        projected.extend(path[cut..].iter().filter_map(|entry| project(entry, &edits)));
        projected
    }

    /// 当前分支上最近一次成功且仍然有效的摘要。
    pub fn latest_compaction(&self) -> Option<&CompactionEntry> {
        Self::compaction_in_effect_on(&self.branch_path()).map(|(_, done, _)| done)
    }

    /// [`Self::latest_compaction`] 的边界：它保留的第一个条目的 ID，记在它的开始记录里。
    /// 没有这样的摘要时为 `None`。
    pub(crate) fn latest_compaction_boundary(&self) -> Option<&str> {
        Self::compaction_in_effect_on(&self.branch_path()).map(|(_, _, started)| started.first_kept_entry_id.as_str())
    }

    /// `path` 上最近一次成功且仍然有效的摘要：它的条目、结果与开始记录。
    /// 无效或不完整的控制记录从不遮住原始依据；更正了摘要依据的修正会让这份摘要整体失效：
    /// 投影退回到原始记录。
    fn compaction_in_effect_on<'s>(
        path: &[&'s Entry],
    ) -> Option<(&'s Entry, &'s CompactionEntry, &'s CompactionStartedEntry)> {
        let (position, done) = path
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, entry)| match &entry.kind {
                EntryKind::Compaction(done) => Some((index, done)),
                _ => None,
            })?;
        // 在同一分支上，开始记录不在它之前的结果，就是这样的无效记录。
        let (_, started) = Self::compaction_start_on(&path[..position], &done.compaction_id).ok()?;
        if Self::corrected_source(&path[position + 1..], &started.source_entry_ids).is_some() {
            return None;
        }
        Some((path[position], done, started))
    }

    /// `sources` 中第一条被 `path` 上的上下文修正指向的记录，按修正的顺序：
    /// 读过它的摘要已不再描述这条分支。
    pub(super) fn corrected_source<'p>(path: &[&'p Entry], sources: &[String]) -> Option<&'p str> {
        path.iter().find_map(|entry| match &entry.kind {
            EntryKind::ContextEdit(edit) if sources.contains(&edit.target_id) => Some(edit.target_id.as_str()),
            _ => None,
        })
    }

    /// 在最后一次测量处切开的上下文：最后一个仍能测量到它为止的上下文的回答所报告的用量，
    /// 以及这个回答之后的消息。没有这样的回答时，没有用量，返回所有消息。
    ///
    /// 一个回答测量了上下文，指它结束并报告了用量，且之后记录的内容都没有改变到它为止的消息：
    /// 没有摘要，也没有对它或它之前消息的修正。被摘要保留的回答，
    /// 或位于对更早消息的修正之前的回答，
    /// 其用量计的是一段已不再发送的上下文（pi: `estimateProjectedContextTokens`）。
    pub(crate) fn measured_context(&self) -> (Option<Usage>, Vec<Message>) {
        let projection = self.projection();
        let measured = self.measuring_answer().and_then(|(id, usage)| {
            let index = projection.iter().position(|item| item.entry_id == id)?;
            Some((index, usage.clone()))
        });
        let (usage, measured_messages) = match measured {
            Some((index, usage)) => (Some(usage), index + 1),
            None => (None, 0),
        };
        let rest = projection
            .into_iter()
            .skip(measured_messages)
            .map(|projected| projected.message)
            .collect();
        (usage, rest)
    }

    /// 分支上最后一个报告的用量仍能测量到它为止的上下文的回答，返回它的条目 ID 与这份用量。
    fn measuring_answer(&self) -> Option<(&str, &Usage)> {
        // 条目按追加顺序存储，所以在同一分支上，位置较小的是较早的条目。
        let position = |id: &str| self.index.get(id).copied();
        // 从叶子往回走：到目前为止遇到的修正所指向的最早条目。在它处或之后的回答，
        // 收到的消息此后已被修正改过。
        let mut edited_from = usize::MAX;
        for entry in self.ancestors(self.leaf.as_deref()) {
            match &entry.kind {
                // 更早的每个回答收到的都是这次摘要替换掉的内容。
                EntryKind::Compaction(_) => return None,
                // 修正的目标在它的分支上。找不到的目标算作第一个条目，这样就不信任任何回答。
                EntryKind::ContextEdit(edit) => edited_from = edited_from.min(position(&edit.target_id).unwrap_or(0)),
                EntryKind::Message(recorded) => {
                    if let Message::Assistant(answer) = &recorded.message
                        && answer.reports_usage()
                        && position(&entry.id).is_some_and(|at| at < edited_from)
                    {
                        return Some((&entry.id, &answer.usage));
                    }
                }
                EntryKind::CompactionStarted(_)
                | EntryKind::CompactionFailed(_)
                | EntryKind::RequestConfig(_)
                | EntryKind::RequestStarted(_)
                | EntryKind::ToolCallStarted(_)
                | EntryKind::Custom(_)
                | EntryKind::CustomMessage(_)
                | EntryKind::Name(_) => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;
    use crate::ai::{AssistantMessage, StopReason, UserMessageKind};
    use crate::transcript::test_support::{header, plan, result_with_details, seeded, summary};

    /// 报告了 `input` 个提示 token 与 10 个输出 token 的回答。
    fn answer_reporting(input: u64) -> Message {
        let mut answer = AssistantMessage::new(
            "p",
            "m",
            StopReason::Stop,
            vec![ContentBlock::Text { text: "noted".into() }],
        );
        answer.usage = Usage {
            input,
            output: 10,
            total_tokens: input + 10,
            ..Usage::default()
        };
        Message::Assistant(answer)
    }

    #[test]
    fn a_text_replacement_keeps_a_continuation_a_continuation() {
        let mut message = Message::continuation("继续");
        replace_text(&mut message, "接着说");
        assert!(matches!(
            message,
            Message::User(UserMessage { kind: UserMessageKind::ContinueAnswer, content, .. }) if content == "接着说"
        ));
    }

    #[tokio::test]
    async fn a_compaction_ends_the_measurement_by_the_answers_before_it() {
        let mut transcript = Transcript::in_memory(header());
        let old = transcript.append_message(Message::user("old evidence")).await.unwrap();
        let kept = transcript.append_message(answer_reporting(900)).await.unwrap();
        let latest = Message::user("latest input");
        transcript.append_message(latest.clone()).await.unwrap();
        let (usage, rest) = transcript.measured_context();
        assert_eq!(usage.map(|usage| usage.input), Some(900));
        assert_eq!(rest, [latest]);

        let started = transcript
            .append_compaction_started(plan(&transcript, &kept))
            .await
            .unwrap();
        transcript
            .append_compaction(&started, summary(&old), Usage::default())
            .await
            .unwrap();

        // 保留的回答收到的是摘要之前的上下文。
        let (usage, rest) = transcript.measured_context();
        assert_eq!(usage, None);
        assert_eq!(rest, transcript.messages());
    }

    #[tokio::test]
    async fn an_answer_recorded_after_a_compaction_measures_the_compacted_context() {
        let mut transcript = Transcript::in_memory(header());
        let (old, kept) = seeded(&mut transcript).await;
        let started = transcript
            .append_compaction_started(plan(&transcript, &kept))
            .await
            .unwrap();
        transcript
            .append_compaction(&started, summary(&old), Usage::default())
            .await
            .unwrap();
        transcript.append_message(answer_reporting(300)).await.unwrap();
        let later = Message::user("next input");
        transcript.append_message(later.clone()).await.unwrap();

        let (usage, rest) = transcript.measured_context();

        assert_eq!(usage.map(|usage| usage.input), Some(300));
        assert_eq!(rest, [later]);
    }

    /// 一条旧消息、一个报告了 900 个提示 token 的回答，以及之后的一条输入；返回这三个条目的 ID。
    async fn measured(transcript: &mut Transcript) -> [String; 3] {
        let earlier = transcript.append_message(Message::user("old evidence")).await.unwrap();
        let answer = transcript.append_message(answer_reporting(900)).await.unwrap();
        let later = transcript.append_message(Message::user("latest input")).await.unwrap();
        [earlier, answer, later]
    }

    #[tokio::test]
    async fn an_edit_of_a_later_message_keeps_the_measurement_by_an_answer() {
        let mut transcript = Transcript::in_memory(header());
        let [_, _, later] = measured(&mut transcript).await;

        // 回答收到的内容保持原样。
        transcript
            .append_context_edit(&later, Some("rewritten".into()))
            .await
            .unwrap();

        assert_eq!(transcript.measured_context().0.map(|usage| usage.input), Some(900));
    }

    #[tokio::test]
    async fn an_edit_at_or_before_an_answer_ends_its_measurement() {
        for edited in [0, 1] {
            let mut transcript = Transcript::in_memory(header());
            let ids = measured(&mut transcript).await;

            transcript
                .append_context_edit(&ids[edited], Some("shorter".into()))
                .await
                .unwrap();

            assert_eq!(transcript.measured_context().0, None, "edited entry {edited}");
        }
    }

    #[test]
    fn messages_without_details_are_not_copied() {
        let messages = vec![Message::user("go"), result_with_details(None)];
        assert!(matches!(without_details(&messages), Cow::Borrowed(_)));
    }

    #[test]
    fn the_text_of_messages_leaves_out_details_and_image_data_and_nothing_else() {
        let image = |data: &str| Image {
            mime_type: "image/png".into(),
            data: data.into(),
        };
        let mut result = result_with_details(Some(serde_json::json!({"marker": "for-observers"})));
        let mut blank = result_with_details(None);
        for (message, data) in [(&mut result, "aGVsbG8="), (&mut blank, "")] {
            if let Message::ToolResult(result) = message {
                result.images = vec![image(data)];
            }
        }
        let prompt = Message::user("go");
        let messages = vec![prompt.clone(), result];
        assert_eq!(*as_text(&messages), [prompt.clone(), blank]);
        assert!(matches!(as_text(&messages[..1]), Cow::Borrowed(_)));
    }

    #[test]
    fn details_are_dropped_from_what_a_model_may_see_and_nothing_else() {
        // 两边用同一条用户消息：每次 `Message::user` 都取当前时间，
        // 两次调用相差一毫秒就会不同（在 CI 里出现过一次）。
        let prompt = Message::user("go");
        let messages = vec![
            prompt.clone(),
            result_with_details(Some(serde_json::json!({"marker": "for-observers"}))),
        ];
        let seen = without_details(&messages);
        assert_eq!(*seen, [prompt, result_with_details(None)]);
        assert!(matches!(&messages[1], Message::ToolResult(result) if result.details.is_some()));
    }
}
