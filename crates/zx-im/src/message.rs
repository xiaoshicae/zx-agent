//! 通道与服务之间传递的东西：谁与在哪里，收到的消息与点击，发出的消息与文件，以及审批卡片的文案。

use std::fmt;

use serde::{Deserialize, Serialize};
use zx_core::events::ApprovalResult;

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

/// 一条已发出的消息，供 [`ImChannel::update`](crate::ImChannel::update) 使用。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessageRef {
    pub at: Destination,
    pub id: MessageId,
}

impl MessageRef {
    /// 这条消息所在的线程，或者它直接发在聊天里时由它开启的线程：长文本第一部分之后的部分发到这里。
    pub fn thread(&self) -> Destination {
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

/// 别人早先发的一条消息，由 [`ImChannel::history`](crate::ImChannel::history) 读出。
#[derive(Clone, Debug, PartialEq)]
pub struct Said {
    pub id: MessageId,
    pub sender: UserId,
    pub text: String,
    /// 按其中的 @ 判断它发给谁；其他机器人的消息从不算发给机器人，不会发起对话。
    pub addressee: Addressee,
}

/// 消息附带的图片，以平台对它的称呼表示：
/// 服务只在回答这条消息时才向通道要它的字节（[`ImChannel::image`](crate::ImChannel::image)）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ImageRef {
    /// 通道据以取图的标识，例如 Slack 中文件的私有 URL。
    pub key: String,
    /// 人们对它的称呼，例如文件名：模型看不到图片时读这个名字。
    pub name: String,
}

/// 某人（一个人或另一个机器人）在平台上发的一条消息；通道转交哪些消息见 [`ImChannel`](crate::ImChannel)。
/// backlog 原样保存它。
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

/// 服务在对话中发出的文件（[`ImChannel::send_file`](crate::ImChannel::send_file)）。
#[derive(Clone, Debug, PartialEq)]
pub struct Attachment {
    /// 人们看到的文件名，带扩展名，例如 `report.md`。
    pub name: String,
    pub bytes: Vec<u8>,
}

/// 服务发出的内容（[`ImChannel::send`](crate::ImChannel::send)）。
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

/// 服务用来替换它发出的某条消息的内容（[`ImChannel::update`](crate::ImChannel::update)）。
#[derive(Clone, Debug, PartialEq)]
pub enum Replacement {
    /// 纯文本；可以含代码块。运行的回答，替换它的状态消息。
    Text(String),
    /// 审批的结局（文案见 [`CardLabels::outcome`]），替换它的卡片，并再次显示 `card`；`user` 是点击的人，
    /// 没有人决定时（超时、取消、失败）为 `None`。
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
    pub fn outcome(&self, result: ApprovalResult) -> &str {
        match result {
            ApprovalResult::AllowOnce | ApprovalResult::AllowSession | ApprovalResult::Remembered => &self.allowed,
            ApprovalResult::Denied => &self.denied,
            ApprovalResult::TimedOut => &self.timed_out,
            ApprovalResult::Cancelled => &self.cancelled,
        }
    }
}
