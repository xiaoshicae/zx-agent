//! backlog：服务要处理的每个事件（通道收到的消息，以及触发）从到来起一直保存到处理完，
//! 进行中的工作一直保存到送出结果，这样崩溃、被杀或停止都不会丢，再次给出的事件也能认出来。包括 trait [`Backlog`]、服务的默认实现
//! [`MemoryBacklog`]、往里存的一方 [`Keeper`]，以及消息保存成的形式。
//!
//! - `files`：程序 `zx-im` 的 backlog，每条消息一个文件

mod files;

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zx_util::sync::lock;

pub(crate) use self::files::BacklogFiles;
use crate::{ChatId, Received};

/// [`MemoryBacklog`] 记住的已处理事件数，用来在它们再次给出时认出来：平台只在很短的时间内重新投递，
/// 而这个数目远超这段时间里到来的事件。
const REMEMBERED: usize = 1024;
/// 比进程活得久的 backlog 记住一个已处理事件的时长，使它再次给出时不被处理两次：Slack
/// 对延迟的事件“每小时重试一次，持续 24 小时”（Events API，“Delayed events retry”），
/// 比它的其他重试和飞书的重试都长。
pub(crate) const HANDLED_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// backlog 对一个事件的称呼：它要在哪个平台的哪个聊天里处理，以及它在那里的 ID。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventKey {
    pub platform: String,
    pub chat: ChatId,
    /// 消息在平台上的 ID；触发的以 `trigger:` 开头，后面是它的来源与来源给它的 ID；
    /// 进行中的工作以 `work:` 开头，后面是服务给它的随机数。
    // 这个版本之前只存消息，字段叫 `message`：升级时还没处理的消息照样读得出。
    #[serde(alias = "message")]
    pub event: String,
}

impl EventKey {
    pub(crate) fn of(platform: &str, message: &Received) -> Self {
        Self {
            platform: platform.to_string(),
            chat: message.at.chat.clone(),
            event: message.id.0.clone(),
        }
    }
}

/// 一个事件对 backlog 来说是否是新的（[`Backlog::keep`]）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// 刚存入：这个事件要处理。
    New,
    /// 已经存过，或最近处理过：来源再次给出了它，不处理两次。
    Again,
}

/// 把每个事件从到来起保存到处理完（[`ServerConfig::backlog`](crate::ServerConfig::backlog)）：
/// 通道收到的消息，以及触发（[`Triggers::start`](crate::Triggers::start)）。
///
/// 通道先存入消息，再确认投递（[`Inlet::deliver`](crate::Inlet::deliver)）。
/// 服务处理完一条消息后将它标为完成：写进它的会话、不经运行就作了回答（如命令或拒绝），
/// 或有意丢弃（如 `/cancel` 丢弃插话）。从那时起由回答它的工作接手：工作本身也是服务存入的事件，
/// 从开始到送出结果都待处理，这样重启后可以接着做。服务停止时还没处理的消息保持待处理；
/// 服务启动时先按存入顺序处理待处理的事件，再处理新的。backlog 不读事件的 `record`，
/// 那是服务的数据。
#[async_trait]
pub trait Backlog: Send + Sync {
    /// 存入由 `record` 描述的事件 `key`。`key` 正待处理或最近已完成时返回 [`Kept::Again`]，
    /// 什么也不存：多近算“最近”由 backlog 决定，但至少要覆盖平台会再次投递消息的时长。
    ///
    /// 报错时消息可能已经存入，例如数据库提交了、回应却没有到达：平台再次投递时照常返回 [`Kept::Again`]，
    /// 服务记得那次报过错，仍会处理它。服务停止时会丢弃没有完成的调用：消息要么连同记录存入了，
    /// 要么像没有存过，否则它再次投递时没有人回答。
    async fn keep(&self, key: &EventKey, record: &str) -> Result<Kept, String>;

    /// 把待处理的事件 `key` 的记录换成 `record`，它在顺序中的位置不变：处理到一半时记下进展，
    /// 这样下次启动从那里接着做。事件不在待处理中时什么也不改，也算成功。
    async fn amend(&self, key: &EventKey, record: &str) -> Result<(), String>;

    /// 事件 `key` 已处理完。完成一个不在待处理中的事件也算成功。
    async fn complete(&self, key: &EventKey) -> Result<(), String>;

    /// 待处理的事件及其记录，按存入顺序排列。读不出的一条只以自己的错误代替，不影响其余的，
    /// 它仍待处理。服务在任何通道运行之前调用一次。
    async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String>;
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
    pending: Vec<(EventKey, String)>,
    /// 最近处理过的 [`REMEMBERED`] 条消息，最早的先忘掉。
    handled: VecDeque<EventKey>,
}

#[async_trait]
impl Backlog for MemoryBacklog {
    async fn keep(&self, key: &EventKey, record: &str) -> Result<Kept, String> {
        let mut kept = lock(&self.kept);
        if kept.handled.contains(key) || kept.pending.iter().any(|(pending, _)| pending == key) {
            return Ok(Kept::Again);
        }
        kept.pending.push((key.clone(), record.to_string()));
        Ok(Kept::New)
    }

    async fn amend(&self, key: &EventKey, record: &str) -> Result<(), String> {
        let mut kept = lock(&self.kept);
        if let Some((_, kept)) = kept.pending.iter_mut().find(|(pending, _)| pending == key) {
            *kept = record.to_string();
        }
        Ok(())
    }

    async fn complete(&self, key: &EventKey) -> Result<(), String> {
        let mut kept = lock(&self.kept);
        kept.pending.retain(|(pending, _)| pending != key);
        if kept.handled.len() == REMEMBERED {
            kept.handled.pop_front();
        }
        kept.handled.push_back(key.clone());
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String> {
        Ok(lock(&self.kept).pending.iter().cloned().map(Ok).collect())
    }
}

/// 把来源给出的事件存入 backlog 的一方。
pub(crate) struct Keeper {
    backlog: Arc<dyn Backlog>,
    /// 存入时报错、不知道存没存上的事件，等来源再次给出。来源不再给出的留到进程结束，
    /// 所以数量以 backlog 出错期间到来的事件为限。
    in_doubt: Mutex<HashSet<EventKey>>,
}

impl Keeper {
    pub(crate) fn new(backlog: Arc<dyn Backlog>) -> Self {
        Self {
            backlog,
            in_doubt: Mutex::default(),
        }
    }

    /// 存入由 `record` 描述的事件 `key`，返回它是否要处理。上次存入时报了错的，即使 backlog 里已经有，
    /// 也还没有人处理，所以仍是 [`Kept::New`]。
    pub(crate) async fn keep(&self, key: EventKey, record: &str) -> Result<Kept, String> {
        match self.backlog.keep(&key, record).await {
            Ok(kept) => {
                let was_in_doubt = lock(&self.in_doubt).remove(&key);
                Ok(if was_in_doubt { Kept::New } else { kept })
            }
            Err(error) => {
                lock(&self.in_doubt).insert(key);
                Err(error)
            }
        }
    }
}

/// 从 `platform` 到达的 `message` 在 backlog 中保存的键与记录。
pub(crate) fn record(platform: &str, message: &Received) -> (EventKey, String) {
    let record = serde_json::to_string(message).expect("strings and unit variants always encode as JSON");
    (EventKey::of(platform, message), record)
}

/// `record` 描述的消息 `key`，还原为到达时的样子；记录不是消息时报错。
pub(crate) fn message(key: &EventKey, record: &str) -> Result<Received, String> {
    serde_json::from_str(record)
        .map_err(|error| format!("the backlog's record of message {} is not one: {error}", key.event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::event_key as key;
    use crate::{Addressee, ChatKind, Destination, ImageRef, MessageId, Picked, SenderKind, ThreadId, UserId};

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
        // 记录只有待处理时才能换。
        backlog.amend(&key("m2"), "amended").await.unwrap();
        backlog.amend(&key("m1"), "amended").await.unwrap();
        assert_eq!(
            backlog.pending().await.unwrap(),
            [Ok((key("m2"), "amended".to_string()))]
        );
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
            picked: Some(Picked {
                question: "Restart?".into(),
                card: serde_json::json!([{"type": "rich_text"}]),
            }),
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
                "picked": {"question": "Restart?", "card": [{"type": "rich_text"}]},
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
