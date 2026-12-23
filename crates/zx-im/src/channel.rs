//! 聊天平台为服务做的事 [`ImChannel`]、它放置收到内容的地方 [`Inlet`]，以及两者共用的词汇：
//! 谁与在哪里、收到什么与发出什么、审批卡片的文案，以及调用失败的原因。

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zx_core::events::ApprovalResult;

use crate::backlog;
use crate::backlog::{Backlog, Kept};

/// 一个聊天平台，例如 Slack。
///
/// 实现拥有连接，并负责以下各项：
/// - 自行重连；
/// - 先把每条消息存入服务的 backlog（[`Inlet::keep`]），再向平台确认投递，并且立即确认，
///   因为平台会重发几秒内没有确认的投递；存不进的消息不确认投递，留给平台再次投递；
/// - 之后才把投递中的事件转交出去（[`Inlet::pass`]），确认发送失败时也照样转交，但 backlog
///   里已有的消息不转交：再次投递的消息会被认出来，所以第一次投递是它到达服务的唯一途径；
/// - 转交私聊消息、群里 @ 机器人的消息和群里线程中的回复，各自带上 [`ChatKind`]、[`Addressee`] 与
///   [`SenderKind`]；从不转交机器人自己的消息，也不转交直接发在群里、没有 @
///   机器人的消息。回答哪些由服务决定；
/// - 把消息附带的图片以 [`ImageRef`] 转交，只限 PNG、JPEG、GIF 与 WebP，
///   在服务要时才去取（[`image`](Self::image)）：只在那时取，backlog 的记录就能保持很小；
/// - 把发送排队，不超出平台的限频。
///
/// [`thread_history`](Self::thread_history)、[`chat_history`](Self::chat_history)、
/// [`display_name`](Self::display_name)、[`acknowledge`](Self::acknowledge)、[`image`](Self::image)、
/// [`send_file`](Self::send_file) 与 [`mention`](Self::mention)
/// 的默认实现什么也不做，供做不到这些的平台或缺少权限的应用使用。
#[async_trait]
pub trait ImChannel: Send + Sync {
    /// 在配置与日志、其对话所属会话的标签（[`SessionKey::labels`](crate::SessionKey::labels)）
    /// 以及服务保存的记录名中使用的名字，例如 `"slack"`。在同一个服务的各通道中唯一。
    fn platform(&self) -> &str;

    /// 从平台接收内容放进 `inlet`，直到 `cancel`，需要时重连。`cancel`
    /// 之后无论正在做什么（包括连接），都在停止转交事件后尽快返回 `Ok`：服务停止时要等它。
    /// 返回的错误是重试也无法修复的，例如凭据被拒；服务随之停止。
    async fn run(&self, inlet: Inlet, cancel: &CancellationToken) -> Result<(), ImError>;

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

    /// 线程 `at` 中到目前为止说过的话，包括其他机器人的消息，从旧到新：最多是最新的 `limit` 条，
    /// 不含机器人自己的。机器人第一次在别人发起的线程里被 @ 时读取。默认实现什么也不读。
    async fn thread_history(&self, _at: &Destination, _limit: usize) -> Result<Vec<Said>, ImError> {
        Ok(Vec::new())
    }

    /// 在 `mention` 之前直接发在其所在聊天里（不含聊天中的线程）的话，包括其他机器人的消息，
    /// 从旧到新：最多是最新的 `limit` 条，不含机器人自己的。`mention` 是直接发在聊天里 @
    /// 机器人的消息，在它发起对话时读取；
    /// 服务只保留其中最后一条发给机器人的消息之后的内容（[`Said::addressee`]）。
    /// 默认实现什么也不读。
    async fn chat_history(&self, _mention: &MessageRef, _limit: usize) -> Result<Vec<Said>, ImError> {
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

/// 通道放置收到内容的地方（[`ImChannel::run`]）：每条消息先存入服务的 backlog，然后事件再交给服务。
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

    /// 在通道确认投递之前把 `event` 存入 backlog：要转交的事件返回 [`Kept::New`]；backlog 里已有、
    /// 再次投递的消息返回 [`Kept::Again`]，不转交。点击不保存，总是新的。消息存不进时报错：
    /// 通道随后不确认这次投递，留给平台再次投递。
    ///
    /// 不限时：超时后才存入的消息在再次投递时会被认出来，于是要等到下次启动才处理，而不是现在处理。
    pub async fn keep(&self, event: &Inbound) -> Result<Kept, ImError> {
        let Some((key, record)) = backlog::record(&self.platform, event) else {
            return Ok(Kept::New);
        };
        self.backlog
            .keep(&key, &record)
            .await
            .map_err(|error| ImError::Transport(format!("cannot keep message {}: {error}", key.message)))
    }

    /// 投递确认后把 `event` 转交给服务；服务不再读取（正在停止）时返回 false。
    pub async fn pass(&self, event: Inbound) -> bool {
        self.events.send((self.platform.clone(), event)).await.is_ok()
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
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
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

/// 别人早先发的一条消息，由 [`ImChannel::thread_history`] 与 [`ImChannel::chat_history`] 读出。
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
/// 它拒绝的设置（例如两个通道用了同一个平台名）、启动时读不出的会话，以及服务期间停止的通道。
#[derive(Debug, thiserror::Error)]
pub enum ImError {
    /// 平台或服务拒绝的设置或凭据；重试无济于事。
    #[error("configuration error: {0}")]
    Config(String),
    /// 平台连不上或拒绝了调用，或者某个通道停止了；之后再试可能成功。
    #[error("{0}")]
    Transport(String),
}
