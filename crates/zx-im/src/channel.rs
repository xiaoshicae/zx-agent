//! 聊天平台为服务做的事 [`ImChannel`]、它放置收到内容的地方 [`Inlet`]，以及它报告的失败 [`ImError`]。

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;
use zx_core::events::ApprovalResult;
use zx_util::sync::lock;

use crate::backlog::{self, Backlog, Kept, MessageKey};
use crate::{ApprovalCard, ApprovalId, Attachment, Destination, ImageRef, Inbound, MessageRef, Said, UserId};

/// 每条发出消息的字符数，超过时拆成几条。Slack 建议消息文本不超过 4,000
/// 个字符（chat.postMessage，“Truncating content”）；其他平台允许更多，但消息太长在哪里都不好读。
pub(crate) const MAX_TEXT_CHARS: usize = 4000;

/// 一个聊天平台，例如 Slack。
///
/// 实现拥有连接，并负责以下各项：
/// - 自行重连；
/// - 把平台的每次投递交给 [`Inlet::deliver`]，由它存入、确认并转交；
/// - 转交私聊消息、群里 @ 机器人的消息和群里线程中的回复，各自说明在哪种聊天里、发给谁、谁发的
///   （[`Received`](crate::Received)）；从不转交机器人自己的消息，也不转交直接发在群里、没有 @
///   机器人的消息。回答哪些由服务决定；
/// - 把消息附带的图片以 [`ImageRef`] 转交，只限 PNG、JPEG、GIF 与 WebP，
///   在服务要时才去取（[`image`](Self::image)）：只在那时取，backlog 的记录就能保持很小；
/// - 把发送排队，不超出平台的限频。
///
/// [`history`](Self::history)、[`display_name`](Self::display_name)、
/// [`acknowledge`](Self::acknowledge)、[`image`](Self::image)、[`send_file`](Self::send_file) 与
/// [`mention`](Self::mention) 的默认实现什么也不做，供做不到这些的平台或缺少权限的应用使用。
#[async_trait]
pub trait ImChannel: Send + Sync {
    /// 在配置与日志、其对话所属会话的标签（[`SessionKey::labels`](crate::SessionKey::labels)）
    /// 以及服务保存的记录名中使用的名字，例如 `"slack"`。在同一个服务的各通道中唯一。
    fn platform(&self) -> &str;

    /// 从平台接收内容放进 `inlet`，需要时重连。只因重试也无法修复的失败（例如凭据被拒）而返回，
    /// 服务随之停止；服务因别的原因停止时，直接丢弃这个 future。
    async fn run(&self, inlet: Inlet) -> ImError;

    /// `text` 中一条消息放得下的开头，以及其余：服务把长文本逐条发出。`text` 不为空时开头也不为空。
    /// 默认按字符数拆。
    fn split<'a>(&self, text: &'a str) -> (&'a str, &'a str) {
        split_text(text, MAX_TEXT_CHARS, |_| 1)
    }

    /// 把 `text`（一条消息放得下，可以含代码块）发到 `to`，设了 `to.thread` 时作为其中的回复。
    async fn send(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError>;

    /// 把消息 `posted` 的文本换成 `text`（一条消息放得下）。平台不让换时失败，不改为另发：那由服务决定。
    async fn update(&self, posted: &MessageRef, text: &str) -> Result<(), ImError>;

    /// 把审批请求 `id` 的卡片发到 `to`，与 [`send`](Self::send) 一样：显示 `card`，带“允许一次”与“拒绝”两个按钮，
    /// 点击以带这个 `id` 的 [`Inbound::Decision`] 传回。
    async fn send_card(&self, to: &Destination, id: &ApprovalId, card: &ApprovalCard) -> Result<MessageRef, ImError>;

    /// 把卡片 `posted` 的按钮换成审批的结局（文案见 [`CardLabels::outcome`](crate::CardLabels::outcome)），
    /// 仍显示 `card`；`user` 是点击的人，没有人决定时（超时、取消、失败）为 `None`。
    async fn close_card(
        &self,
        posted: &MessageRef,
        card: &ApprovalCard,
        user: Option<&UserId>,
        result: ApprovalResult,
    ) -> Result<(), ImError>;

    /// 把 `file` 作为大家能打开或下载的附件发到 `to`，设了 `to.thread` 时作为其中的回复。
    /// 默认实现什么也不发，并说明平台做不到：服务随后把长回答作为文本发出。
    async fn send_file(&self, _to: &Destination, file: &Attachment) -> Result<(), ImError> {
        Err(ImError::Transport(format!(
            "cannot post {}: {} posts no files",
            file.name,
            self.platform()
        )))
    }

    /// 通道能否与其他机器人往来：把它们 @ 本机器人的消息如实转交（[`Addressee::Bot`](crate::Addressee::Bot)），
    /// 也能 @ 它们（[`mention`](Self::mention)）。同伴（[`ServerConfig::peers`](crate::ServerConfig::peers)）
    /// 只能在这样的平台上。默认不能。
    fn talks_to_bots(&self) -> bool {
        false
    }

    /// 把 `text` 发到 `to`，并 @ `user`，使对方收到它。`text` 与 [`send`](Self::send) 的一样是文本，
    /// 其中写的 @ 不生效。默认实现什么也不发，并说明平台做不到。
    async fn mention(&self, _to: &Destination, user: &UserId, _text: &str) -> Result<(), ImError> {
        Err(ImError::Transport(format!(
            "cannot mention {user}: {} mentions nobody",
            self.platform()
        )))
    }

    /// 在 `mention` 之前、在它所在的地方说过的话，包括其他机器人的消息，从旧到新：最多是最新的 `limit` 条，
    /// 不含机器人自己的。`mention` 在线程里时是那个线程；直接发在聊天里时是聊天，不含其中的线程，
    /// 服务只保留其中最后一条发给机器人的消息之后的内容（[`Said::addressee`]）。
    /// 机器人在一个对话里第一次被 @ 时读取，可能比 `mention` 晚很多。默认实现什么也不读。
    async fn history(&self, _mention: &MessageRef, _limit: usize) -> Result<Vec<Said>, ImError> {
        Ok(Vec::new())
    }

    /// `user` 在别人眼中显示的名字，平台不提供时为 `None`。默认实现不知道任何名字；
    /// 服务随后显示用户的 ID。
    async fn display_name(&self, _user: &UserId) -> Result<Option<String>, ImError> {
        Ok(None)
    }

    /// 表示 `message` 已被接收，例如加一个表情回应：用于作为插话进入正在回答的运行的消息。
    /// 默认实现什么也不显示。
    async fn acknowledge(&self, _message: &MessageRef) -> Result<(), ImError> {
        Ok(())
    }

    /// `message` 附带的 `image` 在平台上保存的字节：服务回答这条消息时才来要。文件大于 `max_bytes`
    /// 时失败，不再继续读。默认实现什么也不取：适用于不转交图片的平台。
    async fn image(&self, _message: &MessageRef, image: &ImageRef, _max_bytes: usize) -> Result<Vec<u8>, ImError> {
        Err(ImError::Transport(format!(
            "{} cannot fetch the image {}",
            self.platform(),
            image.name
        )))
    }
}

/// `text` 中一条消息放得下的开头，以及其余：开头最多 `max` 个字符，但至少有一个，`width`
/// 是平台把一个字符写成几个。开头的后一半里有换行时，断在最后一个换行之后。
pub(crate) fn split_text(text: &str, max: usize, width: fn(char) -> usize) -> (&str, &str) {
    let (mut count, mut line) = (0, None);
    for (at, c) in text.char_indices() {
        if count > 0 && count + width(c) > max {
            return text.split_at(line.unwrap_or(at));
        }
        count += width(c);
        if c == '\n' && count > max / 2 {
            line = Some(at + 1);
        }
    }
    (text, "")
}

/// 通道放置收到内容的地方（[`ImChannel::run`]）。
pub struct Inlet {
    platform: String,
    events: mpsc::Sender<(String, Inbound)>,
    backlog: Arc<dyn Backlog>,
    /// 存入时报错、不知道存没存上的消息，等平台再次投递。平台不再投递的留到进程结束，
    /// 所以数量以 backlog 出错期间收到的消息为限。
    in_doubt: Mutex<HashSet<MessageKey>>,
}

impl Inlet {
    /// 名为 `platform`（[`ImChannel::platform`]）的通道放置收到内容的地方：消息存入 `backlog`，
    /// 事件连同平台名转交给 `events`。
    pub fn new(
        platform: impl Into<String>,
        events: mpsc::Sender<(String, Inbound)>,
        backlog: Arc<dyn Backlog>,
    ) -> Self {
        Self {
            platform: platform.into(),
            events,
            backlog,
            in_doubt: Mutex::default(),
        }
    }

    /// 把平台的一次投递 `events` 交给服务，返回 `acknowledge`（向平台确认这次投递）的结果：先把每条消息存入服务的
    /// backlog，再确认，然后才转交。平台会重发几秒内没有确认的投递，所以确认不等任何处理。
    ///
    /// - 有消息存不进时报告给 `on_error`，不确认，留给平台再次投递；其余内容照常转交；
    /// - backlog 里已有的消息是平台再次投递的，不转交，除非上次存入时报了错：那时没有转交过它；
    /// - 确认发不出去时也照样转交：平台随后会再次投递这些消息，但那时 backlog 已认得它们，就没有人会再转交了。
    ///
    /// 丢弃这个 future 等同于进程在那一刻崩溃：没确认的由平台再次投递，存入了的由下次启动处理。
    pub async fn deliver<E>(
        &self,
        events: Vec<Inbound>,
        on_error: &ErrorReport,
        acknowledge: impl Future<Output = Result<(), E>>,
    ) -> Result<(), E> {
        let mut new = Vec::with_capacity(events.len());
        let mut all_kept = true;
        for event in events {
            match self.keep(&event).await {
                Ok(Kept::New) => new.push(event),
                Ok(Kept::Again) => {}
                Err(error) => {
                    on_error(&error);
                    all_kept = false;
                }
            }
        }
        let acknowledged = if all_kept { acknowledge.await } else { Ok(()) };
        for event in new {
            // 服务不再读取时它正在停止，消息留在 backlog 里等下次启动。
            self.events.send((self.platform.clone(), event)).await.ok();
        }
        acknowledged
    }

    /// 把 `event` 存入 backlog，返回它是否要转交；点击不存，总要转交：审批随发起它的进程一起结束。
    async fn keep(&self, event: &Inbound) -> Result<Kept, ImError> {
        let Inbound::Message(message) = event else {
            return Ok(Kept::New);
        };
        let (key, record) = backlog::record(&self.platform, message);
        match self.backlog.keep(&key, &record).await {
            Ok(kept) => {
                let was_in_doubt = lock(&self.in_doubt).remove(&key);
                Ok(if was_in_doubt { Kept::New } else { kept })
            }
            Err(error) => {
                let failed = ImError::Transport(format!("cannot keep message {}: {error}", key.message));
                lock(&self.in_doubt).insert(key);
                Err(failed)
            }
        }
    }
}

/// 通道遇到问题但继续运行时调用的回调，传入发生的事，供运维人员查看：每次连接平台失败的尝试，
/// 以及它放弃了却没有让调用失败的事。
pub type ErrorReport = Arc<dyn Fn(&ImError) + Send + Sync>;

/// 通道调用或服务失败的原因。服务返回失败的通道的错误，以及它自己的错误：
/// 它拒绝的设置（例如两个通道用了同一个平台名），以及启动时读不出的存储。
#[derive(Debug, thiserror::Error)]
pub enum ImError {
    /// 平台或服务拒绝的设置或凭据；重试无济于事。
    #[error("configuration error: {0}")]
    Config(String),
    /// 平台连不上或拒绝了调用，或服务启动时读不出自己的存储；之后再试可能成功。
    #[error("{0}")]
    Transport(String),
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::{Addressee, ApprovalId, ChatId, ChatKind, Choice, MemoryBacklog, MessageId, Received, SenderKind};

    /// 某人在群里发的、@ 了机器人的消息 `id`。
    fn message(id: &str) -> Inbound {
        Inbound::Message(Received {
            id: MessageId(id.into()),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            chat_kind: ChatKind::Group,
            addressee: Addressee::Bot,
            sender: UserId("U1".into()),
            sender_kind: SenderKind::Person,
            text: "hello".into(),
            images: Vec::new(),
        })
    }

    /// 什么都存不下的 backlog。
    struct Full;

    #[async_trait]
    impl Backlog for Full {
        async fn keep(&self, _key: &MessageKey, _record: &str) -> Result<Kept, String> {
            Err("no space left on device".into())
        }

        async fn complete(&self, _key: &MessageKey) -> Result<(), String> {
            Ok(())
        }

        async fn pending(&self) -> Result<Vec<Result<(MessageKey, String), String>>, String> {
            Ok(Vec::new())
        }
    }

    /// 新消息都存入了、却报错的 backlog，像提交了但回应没有及时到达的数据库。
    #[derive(Default)]
    struct Unanswered(MemoryBacklog);

    #[async_trait]
    impl Backlog for Unanswered {
        async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String> {
            match self.0.keep(key, record).await? {
                Kept::New => Err("took longer than 30 seconds".into()),
                Kept::Again => Ok(Kept::Again),
            }
        }

        async fn complete(&self, key: &MessageKey) -> Result<(), String> {
            self.0.complete(key).await
        }

        async fn pending(&self) -> Result<Vec<Result<(MessageKey, String), String>>, String> {
            self.0.pending().await
        }
    }

    /// 每条消息最多 `max` 个字符时，`text` 拆成的各条。
    fn parts(mut text: &str, max: usize) -> Vec<&str> {
        let mut parts = Vec::new();
        while !text.is_empty() {
            let (part, rest) = split_text(text, max, |_| 1);
            parts.push(part);
            text = rest;
        }
        parts
    }

    #[test]
    fn a_split_prefers_the_last_line_break_of_the_part() {
        assert_eq!(parts("aaaa\nbbbb", 7), ["aaaa\n", "bbbb"]);
        // 在前一半里换行会让一段太短；硬切。
        assert_eq!(parts("a\nbbbbbbb", 6), ["a\nbbbb", "bbb"]);
    }

    #[test]
    fn a_split_counts_characters_not_bytes() {
        assert_eq!(parts("界界界", 2), ["界界", "界"]);
    }

    #[tokio::test]
    async fn a_kept_message_is_passed_on_when_its_acknowledgement_cannot_be_sent() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(MemoryBacklog::default()));
        let on_error: ErrorReport = Arc::new(|error: &ImError| panic!("{error}"));

        let first = inlet
            .deliver(vec![message("m1")], &on_error, async { Err("closed") })
            .await;

        assert_eq!(first, Err("closed"));
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
        // 平台会再次投递没有确认的内容：那时它已被认出，不会再转交一次，
        // 所以第一次投递是它到达服务的唯一途径。
        let again = inlet.deliver(vec![message("m1")], &on_error, async { Ok::<(), &str>(()) });
        assert_eq!(again.await, Ok(()));
        assert!(passed.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_delivery_with_a_message_that_cannot_be_kept_is_reported_and_not_acknowledged() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(Full));
        let reports = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reports);
        let on_error: ErrorReport = Arc::new(move |error: &ImError| lock(&seen).push(error.to_string()));
        let click = Inbound::Decision {
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            user: UserId("U1".into()),
            approval: ApprovalId("A1".into()),
            choice: Choice::Deny,
        };
        let acknowledged = Cell::new(false);
        let acknowledge = async {
            acknowledged.set(true);
            Ok::<(), &str>(())
        };

        let delivered = inlet.deliver(vec![message("m1"), click.clone()], &on_error, acknowledge);

        assert_eq!(delivered.await, Ok(()));
        assert!(!acknowledged.get(), "an acknowledgement was sent");
        assert_eq!(*lock(&reports), ["cannot keep message m1: no space left on device"]);
        // 同一次投递中的其余内容照常转交。
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), click)));
        assert!(passed.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_message_kept_without_an_answer_is_passed_on_when_it_is_delivered_again() {
        let (events, mut passed) = mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(Unanswered::default()));
        let on_error: ErrorReport = Arc::new(|_: &ImError| {});
        let deliver = || inlet.deliver(vec![message("m1")], &on_error, async { Ok::<(), &str>(()) });

        deliver().await.unwrap();
        assert!(passed.try_recv().is_err(), "whether it was kept is not known");
        deliver().await.unwrap();
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
        // 从此与其他消息一样：再投递时认得它。
        deliver().await.unwrap();
        assert!(passed.try_recv().is_err());
    }
}
