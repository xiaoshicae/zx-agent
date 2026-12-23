//! 聊天平台为服务做的事 [`ImChannel`]、它放置收到内容的地方 [`Inlet`]，以及两者共用的词汇：
//! 谁与在哪里、收到什么与发出什么、审批卡片的文案，以及调用失败的原因。

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use zx_core::events::ApprovalResult;

use crate::backlog;
use crate::backlog::{Backlog, Kept};

/// 一个聊天平台，例如 Slack。
///
/// 实现拥有连接，并负责以下各项：
/// - 自行重连；
/// - 把平台的每次投递交给 [`Inlet::deliver`]，由它存入、确认并转交；
/// - 转交私聊消息、群里 @ 机器人的消息和群里线程中的回复，各自带上 [`ChatKind`]、[`Addressee`] 与
///   [`SenderKind`]；从不转交机器人自己的消息，也不转交直接发在群里、没有 @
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

    /// 把 `message` 发到 `to`，设了 `to.thread` 时作为其中的回复。
    /// 超过一条平台消息长度的文本拆成多条；返回的引用指向第一条。
    async fn send(&self, to: &Destination, message: &Post) -> Result<MessageRef, ImError>;

    /// 用 `replacement` 替换消息 `posted`，例如用审批结果替换它的卡片。
    /// 超过一条平台消息长度的文本用第一部分替换，其余作为回复发出。
    /// 平台拒绝替换的文本（例如原消息已被删除）改为作为回复发出，不会丢失。
    async fn update(&self, posted: &MessageRef, replacement: &Replacement) -> Result<(), ImError>;

    /// 把 `file` 作为大家能打开或下载的附件发到 `to`，设了 `to.thread` 时作为其中的回复。
    /// 默认实现什么也不发，并说明平台做不到：服务随后把长回答作为文本发出。
    async fn send_file(&self, _to: &Destination, file: &Attachment) -> Result<(), ImError> {
        Err(ImError::Transport(format!(
            "cannot post {}: {} posts no files",
            file.name,
            self.platform()
        )))
    }

    /// 通道能否与其他机器人往来：把它们 @ 本机器人的消息如实转交（[`Addressee::Bot`]），也能 @
    /// 它们（[`mention`](Self::mention)）。同伴（[`ServerConfig::peers`](crate::ServerConfig::peers)）
    /// 只能在这样的平台上。默认不能。
    fn talks_to_bots(&self) -> bool {
        false
    }

    /// 把 `text` 发到 `to`，并 @ `user`，使对方收到它。`text` 与 [`send`](Self::send) 的一样是文本，
    /// 其中写的 @ 不生效。超过一条平台消息长度的文本拆成多条，@ 在最后一条里：对方被叫到时，
    /// 全文都已经在那里。默认实现什么也不发，并说明平台做不到。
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

/// 通道放置收到内容的地方（[`ImChannel::run`]）。
pub struct Inlet {
    platform: String,
    events: mpsc::Sender<(String, Inbound)>,
    backlog: Arc<dyn Backlog>,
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
        }
    }

    /// 把平台的一次投递 `events` 交给服务，返回 `acknowledge`（向平台确认这次投递）的结果：先把每条消息存入服务的
    /// backlog，再确认，然后才转交。平台会重发几秒内没有确认的投递，所以确认不等任何处理。
    ///
    /// - 有消息存不进时报告给 `on_error`，不确认，留给平台再次投递；其余内容照常转交；
    /// - backlog 里已有的消息是平台再次投递的，不转交；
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

    /// 把 `event` 存入 backlog；点击不存，总是新的。
    ///
    /// 不限时：超时后才存入的消息在再次投递时会被认出来，于是要等到下次启动才处理，而不是现在处理。
    async fn keep(&self, event: &Inbound) -> Result<Kept, ImError> {
        let Some((key, record)) = backlog::record(&self.platform, event) else {
            return Ok(Kept::New);
        };
        self.backlog
            .keep(&key, &record)
            .await
            .map_err(|error| ImError::Transport(format!("cannot keep message {}: {error}", key.message)))
    }
}

macro_rules! id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub struct $name(pub String);

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id!(
    /// 一个聊天：频道、群或私聊。
    ChatId
);
id!(
    /// 一个线程，以其根消息命名：对那条消息的回复构成线程。
    ThreadId
);
id!(
    /// 一个平台用户。
    UserId
);
id!(
    /// 一条消息。
    MessageId
);
id!(
    /// 一次审批请求；在所有对话中唯一。
    ApprovalId
);

/// 消息发往的地方，或收到的消息所在的地方。
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Destination {
    pub chat: ChatId,
    /// 线程的根消息；直接发在聊天里的消息为 `None`。
    pub thread: Option<ThreadId>,
}

/// 一条已发出的消息，供 [`ImChannel::update`] 使用。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRef {
    pub at: Destination,
    pub id: MessageId,
}

impl MessageRef {
    /// 这条消息所在的线程，或者它直接发在聊天里时由它开启的线程：长文本第一部分之后的部分发到这里。
    pub(crate) fn thread(&self) -> Destination {
        Destination {
            chat: self.at.chat.clone(),
            thread: Some(self.at.thread.clone().unwrap_or_else(|| ThreadId(self.id.0.clone()))),
        }
    }
}

/// 消息所在聊天的类型，它决定一个对话的范围。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ChatKind {
    /// 一个人和机器人：整个聊天是一个对话。
    Direct,
    /// 频道或群：每个线程是一个对话。
    Group,
}

/// 按消息中的 @ 判断它是发给谁的。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Addressee {
    /// 机器人：消息 @ 了它，或发在私聊里。
    Bot,
    /// 其他人：消息 @ 了某人，但不是机器人。
    Others,
    /// 不特指谁：消息没有 @ 任何人。
    Nobody,
}

/// 消息是人发的还是机器人发的。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SenderKind {
    /// 一个人。
    #[default]
    Person,
    /// 另一个机器人：一个集成，或另一个 agent。
    Bot,
}

/// 别人早先发的一条消息，由 [`ImChannel::history`] 读出。
#[derive(Clone, Debug, PartialEq)]
pub struct Said {
    pub id: MessageId,
    pub sender: UserId,
    pub text: String,
    /// 按其中的 @ 判断它发给谁；其他机器人的消息从不算发给机器人，不会发起对话。
    pub addressee: Addressee,
}

/// 消息附带的图片，以平台对它的称呼表示：
/// 服务只在回答这条消息时才向通道要它的字节（[`ImChannel::image`]）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ImageRef {
    /// 通道据以取图的标识，例如 Slack 中文件的私有 URL。
    pub key: String,
    /// 人们对它的称呼，例如文件名：模型看不到图片时读这个名字。
    pub name: String,
}

/// 某人（一个人或另一个机器人）在平台上发的一条消息；通道转交哪些消息见 [`ImChannel`]。backlog 原样保存它。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Received {
    pub id: MessageId,
    pub at: Destination,
    pub chat_kind: ChatKind,
    pub addressee: Addressee,
    pub sender: UserId,
    /// 只写出机器人：绝大多数消息是人发的。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub sender_kind: SenderKind,
    pub text: String,
    /// 附带的图片，按发出的顺序排列。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageRef>,
}

impl Received {
    /// 平台用来称呼这条消息的内容。
    pub(crate) fn reference(&self) -> MessageRef {
        MessageRef {
            at: self.at.clone(),
            id: self.id.clone(),
        }
    }
}

/// 来自平台的一个事件。
#[derive(Clone, Debug, PartialEq)]
pub enum Inbound {
    Message(Received),
    /// 点击审批卡片上的按钮。`at` 是卡片发出的位置。
    Decision {
        at: Destination,
        user: UserId,
        approval: ApprovalId,
        choice: Choice,
    },
}

/// 服务在对话中发出的文件（[`ImChannel::send_file`]）。
#[derive(Clone, Debug, PartialEq)]
pub struct Attachment {
    /// 人们看到的文件名，带扩展名，例如 `report.md`。
    pub name: String,
    pub bytes: Vec<u8>,
}

/// 服务发出的内容（[`ImChannel::send`]）。
#[derive(Clone, Debug, PartialEq)]
pub enum Post {
    /// 纯文本；可以含代码块。
    Text(String),
    /// 显示 `card` 的卡片，带“允许一次”与“拒绝”两个按钮，点击以带这个 `id` 的 [`Inbound::Decision`]
    /// 传回。
    ApprovalRequest { id: ApprovalId, card: ApprovalCard },
}

/// 审批卡片在打开时与关闭后显示的请求内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalCard {
    pub tool: String,
    /// 命令或调用的参数，已截短以便一眼看清。
    pub summary: String,
    /// 策略询问的原因。
    pub reason: String,
}

/// 服务用来替换它发出的某条消息的内容（[`ImChannel::update`]）。
#[derive(Clone, Debug, PartialEq)]
pub enum Replacement {
    /// 纯文本；可以含代码块。运行的回答，替换它的状态消息。
    Text(String),
    /// 审批的结局，替换它的卡片，并再次显示 `card`；`user` 是点击的人，没有人决定时（超时、取消、
    /// 失败）为 `None`。
    ApprovalResolved {
        id: ApprovalId,
        card: ApprovalCard,
        user: Option<UserId>,
        result: ApprovalResult,
    },
}

/// 审批卡片上的一个按钮。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    AllowOnce,
    Deny,
}

/// 审批卡片的文案，所有平台通用。默认是英文，与 [`Replies`](crate::Replies) 一样；
/// 部署方设成其用户的语言，例如在程序 `zx-im` 的配置 im.toml 里（`[cardLabels]`，字段用 camelCase，
/// 各项可选）。
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct CardLabels {
    /// 卡片的标题；后接工具名。
    pub title: String,
    /// 后接策略给出的原因。
    pub reason: String,
    pub allow_once: String,
    pub deny: String,
    /// 决定后替换按钮；后接括号里的决定人。
    pub allowed: String,
    pub denied: String,
    pub timed_out: String,
    pub cancelled: String,
}

impl Default for CardLabels {
    fn default() -> Self {
        Self {
            title: "Approval needed".into(),
            reason: "Reason".into(),
            allow_once: "Allow once".into(),
            deny: "Deny".into(),
            allowed: "Allowed".into(),
            denied: "Denied".into(),
            timed_out: "Nobody decided in time; not run".into(),
            cancelled: "Cancelled; not run".into(),
        }
    }
}

impl CardLabels {
    /// 已关闭卡片的标签：调用的结局。
    pub(crate) fn outcome(&self, result: ApprovalResult) -> &str {
        match result {
            ApprovalResult::AllowOnce | ApprovalResult::AllowSession | ApprovalResult::Remembered => &self.allowed,
            ApprovalResult::Denied => &self.denied,
            ApprovalResult::TimedOut => &self.timed_out,
            ApprovalResult::Cancelled => &self.cancelled,
        }
    }
}

/// 通道遇到问题但继续运行时调用的回调，传入发生的事，供运维人员查看：每次连接平台失败的尝试，
/// 以及它放弃了却没有让调用失败的事。
pub type ErrorReport = Arc<dyn Fn(&ImError) + Send + Sync>;

/// 通道调用或服务失败的原因。服务返回失败的通道的错误，以及它自己的错误：
/// 它拒绝的设置（例如两个通道用了同一个平台名），以及启动时读不出的会话。
#[derive(Debug, thiserror::Error)]
pub enum ImError {
    /// 平台或服务拒绝的设置或凭据；重试无济于事。
    #[error("configuration error: {0}")]
    Config(String),
    /// 平台连不上或拒绝了调用；之后再试可能成功。
    #[error("{0}")]
    Transport(String),
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::Mutex;

    use zx_util::sync::lock;

    use super::*;
    use crate::{MemoryBacklog, MessageKey};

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

        async fn pending(&self) -> Result<Vec<(MessageKey, String)>, String> {
            Ok(Vec::new())
        }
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
}
