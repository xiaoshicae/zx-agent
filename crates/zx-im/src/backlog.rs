//! backlog：通道收到的每条消息从到达起一直保存到处理完，这样崩溃、被杀或停止都不会丢消息，
//! 再次投递的消息也能认出来。包括 trait [`Backlog`]、服务的默认实现 [`MemoryBacklog`]，
//! 以及消息保存成的形式。
//!
//! - `files`：程序 `zx-im` 的 backlog，每条消息一个文件

mod files;

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zx_util::sync::lock;

pub(crate) use self::files::BacklogFiles;
use crate::{ChatId, MessageId, Received};

/// [`MemoryBacklog`] 记住的已处理消息数，用来在它们再次投递时认出来：平台只在很短的时间内重新投递，
/// 而这个数目远超这段时间里到达的消息。
const REMEMBERED: usize = 1024;
/// 比进程活得久的 backlog 记住一条已处理消息的时长，使它再次投递时不被处理两次：Slack
/// 对延迟的事件“每小时重试一次，持续 24 小时”（Events API，“Delayed events retry”），
/// 比它的其他重试和飞书的重试都长。
pub(crate) const HANDLED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// backlog 对一条消息的称呼：它到达的平台、所在的聊天，以及它在那里的 ID。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MessageKey {
    pub platform: String,
    pub chat: ChatId,
    pub message: MessageId,
}

impl MessageKey {
    pub(crate) fn of(platform: &str, message: &Received) -> Self {
        Self {
            platform: platform.to_string(),
            chat: message.at.chat.clone(),
            message: message.id.clone(),
        }
    }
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
/// 通道先存入消息，再确认投递（[`Inlet::deliver`](crate::Inlet::deliver)）。
/// 服务处理完一条消息后将它标为完成：写进它的会话、不经运行就作了回答（如命令或拒绝），
/// 或有意丢弃（如 `/cancel` 丢弃插话）。服务停止时还没处理的消息保持待处理；
/// 服务启动时先按存入顺序处理待处理的消息，再处理新消息。backlog 不读消息的 `record`，
/// 那是服务的数据。
#[async_trait]
pub trait Backlog: Send + Sync {
    /// 存入由 `record` 描述的消息 `key`。`key` 正待处理或最近已完成时返回 [`Kept::Again`]，
    /// 什么也不存：多近算“最近”由 backlog 决定，但至少要覆盖平台会再次投递消息的时长。
    ///
    /// 报错时消息可能已经存入，例如数据库提交了、回应却没有到达：平台再次投递时照常返回 [`Kept::Again`]，
    /// 服务记得那次报过错，仍会处理它。服务停止时会丢弃没有完成的调用：消息要么连同记录存入了，
    /// 要么像没有存过，否则它再次投递时没有人回答。
    async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String>;

    /// 消息 `key` 已处理完。完成一条不在待处理中的消息也算成功。
    async fn complete(&self, key: &MessageKey) -> Result<(), String>;

    /// 待处理的消息及其记录，按存入顺序排列。读不出的一条只以自己的错误代替，不影响其余的，
    /// 它仍待处理。服务在任何通道运行之前调用一次。
    async fn pending(&self) -> Result<Vec<Result<(MessageKey, String), String>>, String>;
}

/// 内存中的 [`Backlog`]，服务的默认实现：进程存活期间能认出再次投递的消息，重启后什么也不保留，
/// 所以崩溃、被杀或停止会丢失还没处理的消息。
#[derive(Default)]
pub struct MemoryBacklog {
    kept: Mutex<Memory>,
}

/// [`MemoryBacklog`] 保存的内容。
#[derive(Default)]
struct Memory {
    /// 待处理的消息，按存入顺序排列。数量以服务的上限允许排队的为限。
    pending: Vec<(MessageKey, String)>,
    /// 最近处理过的 [`REMEMBERED`] 条消息，最早的先忘掉。
    handled: VecDeque<MessageKey>,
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
        if kept.handled.len() == REMEMBERED {
            kept.handled.pop_front();
        }
        kept.handled.push_back(key.clone());
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Result<(MessageKey, String), String>>, String> {
        Ok(lock(&self.kept).pending.iter().cloned().map(Ok).collect())
    }
}

/// 从 `platform` 到达的 `message` 在 backlog 中保存的键与记录。
pub(crate) fn record(platform: &str, message: &Received) -> (MessageKey, String) {
    let record = serde_json::to_string(message).expect("strings and unit variants always encode as JSON");
    (MessageKey::of(platform, message), record)
}

/// `record` 描述的消息 `key`，还原为到达时的样子；记录不是消息时报错。
pub(crate) fn message(key: &MessageKey, record: &str) -> Result<Received, String> {
    serde_json::from_str(record)
        .map_err(|error| format!("the backlog's record of message {} is not one: {error}", key.message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::message_key as key;
    use crate::{Addressee, ChatKind, Destination, ImageRef, SenderKind, ThreadId, UserId};

    #[tokio::test]
    async fn a_message_is_kept_once_and_known_after_it_is_handled() {
        let backlog = MemoryBacklog::default();
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::New));
        assert_eq!(backlog.keep(&key("m2"), "two").await, Ok(Kept::New));
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::Again));
        assert_eq!(
            backlog.pending().await.unwrap(),
            [Ok((key("m1"), "one".to_string())), Ok((key("m2"), "two".to_string()))]
        );
        backlog.complete(&key("m1")).await.unwrap();
        assert_eq!(backlog.pending().await.unwrap(), [Ok((key("m2"), "two".to_string()))]);
        assert_eq!(backlog.keep(&key("m1"), "one").await, Ok(Kept::Again));
        // 完成不在待处理中的消息不改变任何东西。
        backlog.complete(&key("m3")).await.unwrap();
        assert_eq!(backlog.pending().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_oldest_handled_messages_are_forgotten_first() {
        let backlog = MemoryBacklog::default();
        for n in 0..=REMEMBERED {
            backlog.complete(&key(&n.to_string())).await.unwrap();
        }
        assert_eq!(
            backlog.keep(&key("0"), "").await,
            Ok(Kept::New),
            "the oldest is forgotten"
        );
        assert_eq!(backlog.keep(&key("1"), "").await, Ok(Kept::Again));
    }

    #[test]
    fn a_message_comes_back_from_its_record_as_it_arrived() {
        let received = Received {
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
        let (kept, record) = super::record("slack", &received);
        assert_eq!(kept, key("m1"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&record).unwrap(),
            serde_json::json!({
                "id": "m1",
                "at": {"chat": "C1", "thread": "t1"},
                "chatKind": "group",
                "addressee": "others",
                "sender": "U1",
                "senderKind": "bot",
                "text": "多字节 \"quoted\"",
                "images": [{"key": "https://files.slack.com/files-pri/T1-F1/shot.png", "name": "shot.png"}],
            })
        );
        assert_eq!(message(&kept, &record), Ok(received));
        assert!(
            message(&kept, "{}")
                .unwrap_err()
                .contains("record of message m1 is not one")
        );
    }

    #[test]
    fn the_record_of_a_person_s_message_without_images_names_neither() {
        let record = r#"{"id":"m1","at":{"chat":"C1","thread":null},"chatKind":"direct","addressee":"bot","sender":"U1","text":"hi"}"#;
        let message = message(&key("m1"), record).unwrap();
        assert_eq!(
            (message.text.as_str(), message.images.len(), message.sender_kind),
            ("hi", 0, SenderKind::Person)
        );
        assert_eq!(super::record("slack", &message), (key("m1"), record.to_string()));
    }
}
