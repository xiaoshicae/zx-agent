//! 会话记录的各条记录：头部、树的条目，以及每条对模型上下文的贡献。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{
    CompactionEntry, CompactionFailedEntry, CompactionStartedEntry, RequestConfig, RequestStartedEntry,
    TRANSCRIPT_VERSION, ToolCallStartedEntry, TranscriptName,
};
use crate::ai::{Message, UserMessage, UserMessageKind};
use crate::time::now_ms;

/// 会话记录开头的、从不改变的部分：何时何地开始，以及宿主对它的说明。存储把它保存在各条记录之前，
/// 即会话文件的第一行。
///
/// 它不写模型：模型可以在请求之间更换，每次请求用的模型在为它记录的请求配置里
/// （[`RequestConfig::model`](super::RequestConfig::model)）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptHeader {
    /// 会话记录的格式 [`TRANSCRIPT_VERSION`]；其他版本的会话记录一律拒绝。
    pub version: u32,
    pub id: String,
    pub timestamp: u64,
    pub cwd: String,
    /// 这份会话记录接续的是哪份会话记录的分支，记其 ID；不是接续来的则没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
    /// 宿主对会话记录的说明，例如它的租户或所属的聊天。内核只负责保存：
    /// 列出时可以只要带给定标签的会话记录（[`TranscriptQuery`](super::TranscriptQuery)）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

impl TranscriptHeader {
    /// 在 `cwd` 中开始的新会话记录的头部，带新的 ID，没有标签。
    pub fn new(cwd: &Path) -> Self {
        Self {
            version: TRANSCRIPT_VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            timestamp: now_ms(),
            cwd: cwd.display().to_string(),
            forked_from: None,
            labels: BTreeMap::new(),
        }
    }

    /// 会话记录的格式不是 [`TRANSCRIPT_VERSION`] 时失败，
    /// 这样的会话记录既不读也不写：[`Transcript::create`](super::Transcript::create) 拒绝创建，
    /// 打开时拒绝读取。
    pub fn check_version(&self) -> Result<()> {
        ensure!(
            self.version == TRANSCRIPT_VERSION,
            "session format version {} is not supported; only version {TRANSCRIPT_VERSION} can be read or written",
            self.version
        );
        Ok(())
    }
}

/// 存储在树中的一条对话消息。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageEntry {
    pub message: Message,
    /// 消息的发送者：消息是人的输入、
    /// 且宿主写明了这个人时才有（[`Input::User`](crate::input::Input::User)）；否则没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// 改变先前一条消息对模型上下文的贡献，只在这条分支上生效。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextEditEntry {
    pub target_id: String,
    /// `None` 从模型上下文中省略目标；`Some` 替换它的文本内容。
    pub replacement: Option<String>,
}

/// 扩展给它追加的记录起的类型名（pi: `customType`）：扩展的名字或记录种类的名字，例如
/// `jira_issue`。按原样保存，不能为空白：空白的类型名什么也指不出。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CustomType(String);

impl CustomType {
    /// 把 `text` 作为自定义类型。为空或只有空白时为 `None`。
    pub fn new(text: impl Into<String>) -> Option<Self> {
        let text = text.into();
        (!text.trim().is_empty()).then_some(Self(text))
    }

    /// 类型的文本。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CustomType {
    type Error = &'static str;

    // 存储的类型必须是 `new` 能产生的，这样加载的会话记录里不会有无法追加的自定义记录。
    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::new(text).ok_or("a custom record needs a customType that is not blank")
    }
}

impl From<CustomType> for String {
    fn from(custom_type: CustomType) -> Self {
        custom_type.0
    }
}

/// 扩展发给模型的消息（pi: `CustomMessage`）。模型把它的 `content` 当作用户消息看到；
/// `custom_type`、`display` 与 `details` 供前端和扩展自己使用。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomMessage {
    pub custom_type: CustomType,
    pub content: String,
    /// 前端是否把这条消息显示给人看；无论如何它都会到达模型。
    pub display: bool,
    /// 给扩展用的数据，从不发给模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl CustomMessage {
    /// 模型看到的这条消息，在 `timestamp` 追加。
    fn projected(&self, timestamp: u64) -> Message {
        Message::User(UserMessage {
            content: self.content.clone(),
            images: Vec::new(),
            timestamp,
            kind: UserMessageKind::Custom,
        })
    }
}

/// 扩展保存在会话记录里的状态（pi: `appendEntry`）。从不进入模型上下文。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CustomEntry {
    pub custom_type: CustomType,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

/// 会话记录中头部之后的一条记录：会话文件的一行。在 JSON 中，每条记录都有的字段与各自的字段在同一个对象里，
/// `type` 写明是哪一种。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub id: String,
    /// 父条目的 ID；根条目为 `None`。
    pub parent_id: Option<String>,
    /// 追加的时间，自 Unix 纪元起的毫秒数。
    pub timestamp: u64,
    #[serde(flatten)]
    pub kind: EntryKind,
}

/// 一条记录记下的内容。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EntryKind {
    Message(MessageEntry),
    ContextEdit(ContextEditEntry),
    CompactionStarted(CompactionStartedEntry),
    Compaction(CompactionEntry),
    CompactionFailed(CompactionFailedEntry),
    /// 从这里起请求使用的配置。只在任一字段与分支上最近的配置不同时才记录。
    RequestConfig {
        config: RequestConfig,
    },
    RequestStarted(RequestStartedEntry),
    ToolCallStarted(ToolCallStartedEntry),
    Custom(CustomEntry),
    /// 像存储的消息一样以用户消息进入模型上下文，也可以被上下文修正。
    CustomMessage(CustomMessage),
    /// 给会话记录起的名称。
    Name {
        name: TranscriptName,
    },
}

impl EntryKind {
    /// 序列化后的 `type`，例如 `context_edit`。
    pub fn name(&self) -> &'static str {
        match self {
            Self::Message(_) => "message",
            Self::ContextEdit(_) => "context_edit",
            Self::CompactionStarted(_) => "compaction_started",
            Self::Compaction(_) => "compaction",
            Self::CompactionFailed(_) => "compaction_failed",
            Self::RequestConfig { .. } => "request_config",
            Self::RequestStarted(_) => "request_started",
            Self::ToolCallStarted(_) => "tool_call_started",
            Self::Custom(_) => "custom",
            Self::CustomMessage(_) => "custom_message",
            Self::Name { .. } => "name",
        }
    }
}

impl Entry {
    /// 条目记录的消息。来自扩展的消息不算：它不按消息的样子记录，模型看到的样子由
    /// [`projected`](Self::projected) 给出。
    pub(crate) fn message(&self) -> Option<&Message> {
        if let EntryKind::Message(entry) = &self.kind {
            Some(&entry.message)
        } else {
            None
        }
    }

    /// 条目在上下文修正之前对模型上下文贡献的消息：存储的消息原样贡献，
    /// 扩展的消息作为用户消息贡献。不是消息的记录为 `None`。
    pub(crate) fn projected(&self) -> Option<Cow<'_, Message>> {
        match &self.kind {
            EntryKind::Message(entry) => Some(Cow::Borrowed(&entry.message)),
            EntryKind::CustomMessage(message) => Some(Cow::Owned(message.projected(self.timestamp))),
            EntryKind::ContextEdit(_)
            | EntryKind::CompactionStarted(_)
            | EntryKind::Compaction(_)
            | EntryKind::CompactionFailed(_)
            | EntryKind::RequestConfig { .. }
            | EntryKind::RequestStarted(_)
            | EntryKind::ToolCallStarted(_)
            | EntryKind::Custom(_)
            | EntryKind::Name { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::transcript::Transcript;
    use crate::transcript::test_support::{header, loaded};

    #[test]
    fn a_header_records_its_format_its_start_and_its_directory_and_no_model() {
        let header = TranscriptHeader {
            id: "h".into(),
            timestamp: 1,
            ..TranscriptHeader::new(Path::new("/w"))
        };

        assert_eq!(
            serde_json::to_string(&header).unwrap(),
            r#"{"version":18,"id":"h","timestamp":1,"cwd":"/w"}"#
        );
    }

    #[test]
    fn a_header_of_version_17_is_refused_as_a_transcript_of_any_other_version_is() {
        // 按版本 17 写的样子，带着它复制自的会话。
        let stored = json!({"version": 17, "id": "h", "timestamp": 1, "cwd": "/w", "parentSession": "p"});
        let header: TranscriptHeader = serde_json::from_value(stored).unwrap();

        let error = Transcript::snapshot(loaded(header, Vec::new())).err().unwrap();

        assert_eq!(
            error.to_string(),
            "session format version 17 is not supported; only version 18 can be read or written"
        );
    }

    #[test]
    fn a_custom_type_is_kept_as_written_and_is_never_blank() {
        let padded = CustomType::new(" jira issue ").unwrap();
        assert_eq!(padded.as_str(), " jira issue ");
        assert_eq!(serde_json::to_value(&padded).unwrap(), json!(" jira issue "));
        for blank in ["", " ", "\n\t", "\u{3000}"] {
            assert_eq!(CustomType::new(blank), None, "{blank:?}");
        }
    }

    #[test]
    fn opening_refuses_a_custom_record_whose_type_is_blank() {
        for record in [
            json!({"type": "custom", "id": "c1", "parentId": null, "timestamp": 2, "customType": " "}),
            json!({"type": "custom_message", "id": "c1", "parentId": null, "timestamp": 2,
                "customType": "", "content": "x", "display": true}),
        ] {
            let error = Transcript::snapshot(loaded(header(), vec![record.to_string()]))
                .err()
                .unwrap_or_else(|| panic!("{record} was accepted"));
            assert!(
                format!("{error:#}").contains("a custom record needs a customType"),
                "{record}: {error:#}"
            );
        }
    }
}
