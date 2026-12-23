//! backlog：通道收到的每条消息从到达起一直保存到处理完，这样崩溃、被杀或停止都不会丢消息，
//! 再次投递的消息也能认出来。包括 trait [`Backlog`]、服务的默认实现 [`MemoryBacklog`]，
//! 以及消息保存成的形式。
//!
//! - `files`：程序 `zx-im` 的 backlog，每条消息一个文件

mod files;

use std::collections::{HashSet, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zx_util::sync::lock;

pub(crate) use self::files::BacklogFiles;
use crate::{Addressee, ChatId, ChatKind, Destination, ImageRef, Inbound, MessageId, SenderKind, ThreadId, UserId};

/// [`MemoryBacklog`] 记住的已处理消息数，用来在它们再次投递时认出来：平台只在很短的时间内重新投递，
/// 而这个数目远超这段时间里到达的消息。
const REMEMBERED: usize = 1024;
/// 比进程活得久的 backlog 记住一条已处理消息的时长，使它再次投递时不被处理两次：Slack
/// 对延迟的事件“每小时重试一次，持续 24 小时”（Events API，“Delayed events retry”），
/// 比它的其他重试和飞书的重试都长。
pub(crate) const HANDLED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// backlog 对一条消息的称呼：它到达的平台、所在的聊天，以及它在那里的 ID。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MessageKey {
    pub platform: String,
    pub chat: ChatId,
    pub message: MessageId,
}

/// 一条消息对 backlog 来说是否是新的（[`Backlog::keep`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// 刚存入：这条消息要处理。
    New,
    /// 已经存过，或最近处理过：平台再次投递了它，不处理两次。
    Again,
}

/// 把每条消息从到达起保存到处理完（[`ServerConfig::backlog`](crate::ServerConfig::backlog)）。
///
/// 通道先存入消息，再确认投递（[`Inlet::keep`](crate::Inlet::keep)）。
/// 服务处理完一条消息后将它标为完成：写进它的会话、不经运行就作了回答（如命令或拒绝），
/// 或有意丢弃（如 `/cancel` 丢弃插话）。服务停止时还没处理的消息保持待处理；
/// 服务启动时先按存入顺序处理待处理的消息，再处理新消息。backlog 不读消息的 `record`，
/// 那是服务的数据。
#[async_trait]
pub trait Backlog: Send + Sync {
    /// 存入由 `record` 描述的消息 `key`。`key` 正待处理或最近已完成时返回 [`Kept::Again`]，
    /// 什么也不存：多近算“最近”由 backlog 决定，但至少要覆盖平台会再次投递消息的时长。
    async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String>;

    /// 消息 `key` 已处理完。完成一条不在待处理中的消息也算成功。
    async fn complete(&self, key: &MessageKey) -> Result<(), String>;

    /// 待处理的消息及其记录，按存入顺序排列。服务在任何通道运行之前调用一次。
    async fn pending(&self) -> Result<Vec<(MessageKey, String)>, String>;
}

/// 内存中的 [`Backlog`]，服务的默认实现：进程存活期间能认出再次投递的消息，重启后什么也不保留，
/// 所以崩溃、被杀或停止会丢失还没处理的消息。
pub struct MemoryBacklog {
    kept: Mutex<Memory>,
}

/// [`MemoryBacklog`] 保存的内容。
struct Memory {
    /// 待处理的消息，按存入顺序排列。数量以服务的上限允许排队的为限。
    pending: Vec<(MessageKey, String)>,
    handled: Seen,
}

impl Default for MemoryBacklog {
    fn default() -> Self {
        Self {
            kept: Mutex::new(Memory {
                pending: Vec::new(),
                handled: Seen::new(REMEMBERED),
            }),
        }
    }
}

#[async_trait]
impl Backlog for MemoryBacklog {
    async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String> {
        let mut kept = lock(&self.kept);
        if kept.handled.contains(key) || kept.pending.iter().any(|(pending, _)| pending == key) {
            return Ok(Kept::Again);
        }
        kept.pending.push((key.clone(), record.to_string()));
        Ok(Kept::New)
    }

    async fn complete(&self, key: &MessageKey) -> Result<(), String> {
        let mut kept = lock(&self.kept);
        kept.pending.retain(|(pending, _)| pending != key);
        kept.handled.insert(key);
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<(MessageKey, String)>, String> {
        Ok(lock(&self.kept).pending.clone())
    }
}

/// 最近处理过的消息，最早的先忘掉。
struct Seen {
    order: VecDeque<MessageKey>,
    keys: HashSet<MessageKey>,
    capacity: usize,
}

impl Seen {
    /// 记住最近的 `capacity` 条消息。
    fn new(capacity: usize) -> Self {
        Self {
            order: VecDeque::new(),
            keys: HashSet::new(),
            capacity,
        }
    }

    fn contains(&self, key: &MessageKey) -> bool {
        self.keys.contains(key)
    }

    /// 记住 `key`，超出容量时忘掉最早的。
    fn insert(&mut self, key: &MessageKey) {
        if !self.keys.insert(key.clone()) {
            return;
        }
        self.order.push_back(key.clone());
        if self.order.len() > self.capacity
            && let Some(oldest) = self.order.pop_front()
        {
            self.keys.remove(&oldest);
        }
    }
}

/// backlog 在键之外为消息保存的内容：[`Inbound::Message`] 的其余部分。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Record {
    /// 直接发在聊天里的消息为 `None`。
    thread: Option<String>,
    chat_kind: ChatKind,
    addressee: Addressee,
    sender: String,
    /// 只写出机器人：绝大多数消息是人发的。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    sender_kind: SenderKind,
    text: String,
    /// 附带的图片，存的是平台对它们的称呼而非字节；回答这条消息时由通道去取字节。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<ImageRef>,
}

/// 从 `platform` 到达的 `event` 在 backlog 中保存的键与记录；点击返回 `None`，不保存：
/// 审批随发起它的进程一起结束。
pub(crate) fn record(platform: &str, event: &Inbound) -> Option<(MessageKey, String)> {
    match event {
        Inbound::Message {
            id,
            at,
            chat_kind,
            addressee,
            sender,
            sender_kind,
            text,
            images,
        } => {
            let key = MessageKey {
                platform: platform.to_string(),
                chat: at.chat.clone(),
                message: id.clone(),
            };
            let record = Record {
                thread: at.thread.as_ref().map(|thread| thread.0.clone()),
                chat_kind: *chat_kind,
                addressee: *addressee,
                sender: sender.0.clone(),
                sender_kind: *sender_kind,
                text: text.clone(),
                images: images.clone(),
            };
            let record = serde_json::to_string(&record).expect("strings and unit variants always encode as JSON");
            Some((key, record))
        }
        Inbound::Decision { .. } => None,
    }
}

/// `record` 描述的消息 `key`，还原为到达时的样子；记录不是消息时报错。
pub(crate) fn message(key: &MessageKey, record: &str) -> Result<Inbound, String> {
    let record: Record = serde_json::from_str(record)
        .map_err(|error| format!("the backlog's record of message {} is not one: {error}", key.message))?;
    Ok(Inbound::Message {
        id: key.message.clone(),
        at: Destination {
            chat: key.chat.clone(),
            thread: record.thread.map(ThreadId),
        },
        chat_kind: record.chat_kind,
        addressee: record.addressee,
        sender: UserId(record.sender),
        sender_kind: record.sender_kind,
        text: record.text,
        images: record.images,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::message_key as key;

    #[tokio::test]
    async fn a_message_is_kept_once_and_known_after_it_is_handled() {
        let backlog = MemoryBacklog::default();
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::New));
        assert_eq!(backlog.keep(&key("m2"), "two").await, Ok(Kept::New));
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::Again));
        assert_eq!(
            backlog.pending().await.unwrap(),
            [(key("m1"), "one".to_string()), (key("m2"), "two".to_string())]
        );
        backlog.complete(&key("m1")).await.unwrap();
        assert_eq!(backlog.pending().await.unwrap(), [(key("m2"), "two".to_string())]);
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::Again));
        // 完成不在待处理中的消息不改变任何东西。
        backlog.complete(&key("m3")).await.unwrap();
        assert_eq!(backlog.pending().await.unwrap().len(), 1);
    }

    #[test]
    fn the_oldest_handled_messages_are_forgotten_first() {
        let mut seen = Seen::new(REMEMBERED);
        seen.insert(&key("0"));
        seen.insert(&key("0"));
        for n in 1..=REMEMBERED {
            seen.insert(&key(&n.to_string()));
        }
        assert!(!seen.contains(&key("0")), "the oldest key is forgotten");
        assert!(seen.contains(&key("1")));
    }

    #[test]
    fn a_message_comes_back_from_its_record_as_it_arrived() {
        let event = Inbound::Message {
            id: MessageId("m1".into()),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: Some(ThreadId("t1".into())),
            },
            chat_kind: ChatKind::Group,
            addressee: Addressee::Others,
            sender: UserId("U1".into()),
            sender_kind: SenderKind::Bot,
            text: "多字节 \"quoted\"".into(),
            images: vec![ImageRef {
                key: "https://files.slack.com/files-pri/T1-F1/shot.png".into(),
                name: "shot.png".into(),
            }],
        };
        let (kept, record) = super::record("slack", &event).unwrap();
        assert_eq!(kept, key("m1"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&record).unwrap(),
            serde_json::json!({
                "thread": "t1",
                "chatKind": "group",
                "addressee": "others",
                "sender": "U1",
                "senderKind": "bot",
                "text": "多字节 \"quoted\"",
                "images": [{"key": "https://files.slack.com/files-pri/T1-F1/shot.png", "name": "shot.png"}],
            })
        );
        assert_eq!(message(&kept, &record), Ok(event));
        assert!(
            message(&kept, "{}")
                .unwrap_err()
                .contains("record of message m1 is not one")
        );
    }

    #[test]
    fn the_record_of_a_person_s_message_without_images_names_neither() {
        // 早先的版本写的就是这样的记录。
        let record = r#"{"thread":null,"chatKind":"direct","addressee":"bot","sender":"U1","text":"hi"}"#;
        let event = message(&key("m1"), record).unwrap();
        let Inbound::Message {
            images,
            sender_kind,
            text,
            ..
        } = &event
        else {
            panic!("the record is a message");
        };
        assert_eq!(
            (text.as_str(), images.len(), *sender_kind),
            ("hi", 0, SenderKind::Person)
        );
        assert_eq!(super::record("slack", &event), Some((key("m1"), record.to_string())));
    }
}
