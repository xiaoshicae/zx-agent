//! 服务端不经消息开始的对话（[`Trigger`]），以及宿主用来请求它们的句柄（[`Triggers`]）。

use tokio::sync::mpsc;

use crate::ChatId;

/// 等待 router 的触发：宿主再发送时要等 router 取走一个。
const TRIGGER_CAPACITY: usize = 16;

/// 服务端不经消息开始的对话：在 `chat` 中发一条 `title` 开出线程，在其中以 `source` 的身份提出
/// `prompt`。该线程里的回答、审批卡片以及之后对机器人的 @，与其他线程一样处理。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    /// `chat` 所在的平台，
    /// 按其通道给自己起的名字（[`ImChannel::platform`](crate::ImChannel::platform)）。
    pub platform: String,
    /// 服务端所服务的一个频道或群（[`ServerConfig::served_chats`](crate::ServerConfig::served_chats)）。
    pub chat: ChatId,
    /// 开出线程的那条消息写什么，例如 `Hourly check`。
    pub title: String,
    /// 在线程里向模型提的问题。
    pub prompt: String,
    /// 谁在提问，供运维人员与策略使用：输入的 actor，也是模型在提示词前读到的名字，例如
    /// `schedule:hourly`。不是平台上的用户，不会查询其名字。
    pub source: String,
}

/// 向服务端请求 [`Trigger`]；
/// 每个克隆都向同一个服务端请求（[`Server::triggers`](crate::Server::triggers)）。
#[derive(Clone)]
pub struct Triggers(mpsc::Sender<Trigger>);

impl Triggers {
    /// 一个句柄，以及它所请求内容的去处：服务端的 router。
    pub(crate) fn channel() -> (Self, mpsc::Receiver<Trigger>) {
        let (sender, receiver) = mpsc::channel(TRIGGER_CAPACITY);
        (Self(sender), receiver)
    }

    /// 请求服务端开始 `trigger` 的对话，已有 16 个触发在等待时就等着；服务端不再运行时返回 false。
    /// 服务端对某个触发做不到的事（例如为它不服务的聊天开始对话），会报告给它的
    /// [`ServerSink`](crate::ServerSink)。
    pub async fn start(&self, trigger: Trigger) -> bool {
        self.0.send(trigger).await.is_ok()
    }
}
