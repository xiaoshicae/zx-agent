//! 服务端不经消息提出的提问（[`Trigger`]），以及宿主用来请求它们的句柄（[`Triggers`]）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::SessionKey;
use crate::backlog::Keeper;
use crate::{Backlog, ChatId, EventKey, Kept, On};

/// 等待 router 的触发：宿主再发送时要等 router 取走一个。
const TRIGGER_CAPACITY: usize = 16;

/// 服务端不经消息提出的一个提问：在 `place` 中以 `source` 的身份提出 `prompt`。那里的回答以及之后对机器人的 @，
/// 与其他对话一样处理；没有人在场，所以这次运行里要审批的调用立即拒绝，直到有人的消息插进来。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Trigger {
    /// 来源给这次触发的 ID，例如告警的事件 ID，或常驻任务到点的时刻。同一来源、同一聊天里同一个 ID
    /// 只开始一次：来源不确定服务端收到没有时，用原来的 ID 再请求是安全的。存在目录或 Postgres 中的
    /// backlog 在处理完之后再记住 24 小时。
    pub id: String,
    pub place: TriggerPlace,
    /// 向模型提的问题。
    pub prompt: String,
    /// 谁在提问，供运维人员查看，也是模型在提示词前读到的名字，例如 `alerts`。
    /// 不是平台上的用户，不会查询其名字。
    pub source: String,
    #[serde(default)]
    pub kind: TriggerKind,
}

/// 触发是哪一种事，由此决定什么时候说话。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TriggerKind {
    /// 发生了一件事，例如告警：与人的提问一样有状态卡片，总要回答。
    #[default]
    Event,
    /// 一件反复做的事的一次，没有人在等：不发状态卡片；模型说没有新内容，或者上一次已经失败过、这次又失败时，
    /// 什么也不发；要说的也显示在聊天本身；同一来源的上一次还在排队时，这一次并入它。
    Standing,
    /// 说好到时候再看一眼的事，有人在等结果：不发状态卡片，有结果或者做不成时才说。
    CheckBack,
}

/// 触发在哪里提问。聊天须是服务端所服务的（[`ServerConfig::access`](crate::ServerConfig::access)）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TriggerPlace {
    /// 在频道或群 `chat` 中发一条 `title` 开出的新线程；`title` 一条消息要放得下。
    NewThread { chat: On<ChatId>, title: String },
    /// 已有的对话。
    Conversation(SessionKey),
}

impl TriggerPlace {
    pub(super) fn chat(&self) -> On<ChatId> {
        match self {
            Self::NewThread { chat, .. } => chat.clone(),
            Self::Conversation(key) => key.chat(),
        }
    }
}

/// 触发的输入在会话记录中的 actor 的开头，后面是它的来源：平台上没有用户叫这个名字。
const ACTOR: &str = "trigger:";

/// 输入的发送者 `actor` 是不是触发，而不是人或同伴。
pub(crate) fn is_trigger(actor: &str) -> bool {
    actor.starts_with(ACTOR)
}

/// 触发 `actor` 的来源；不是触发时为 `None`。
pub(super) fn actor_source(actor: &str) -> Option<&str> {
    actor.strip_prefix(ACTOR)
}

impl Trigger {
    /// backlog 对它的称呼。开出线程之后不变。
    pub(super) fn key(&self) -> EventKey {
        let On { platform, id } = self.place.chat();
        EventKey {
            platform,
            chat: id,
            event: format!("{}:{}", self.actor(), self.id),
        }
    }

    pub(super) fn actor(&self) -> String {
        format!("{ACTOR}{}", self.source)
    }

    /// 它在 backlog 中的记录。线程开出之后，`place` 换成那个对话：早先的进程没来得及提问时，接着在那里提问。
    pub(super) fn record(&self) -> String {
        serde_json::to_string(self).expect("strings and flags always encode as JSON")
    }
}

/// 服务端没有收下一个触发的原因。
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TriggerError {
    /// 服务端不再运行，触发没有存下。
    #[error("the server no longer runs")]
    Stopped,
    /// 触发存不进 backlog，原因如下。它可能还是存下了，例如数据库提交了、回应却没有到达：
    /// 用原来的 ID 再请求，不会开始两次。
    #[error("cannot keep the trigger: {0}")]
    NotKept(String),
}

/// 向服务端请求 [`Trigger`]；每个克隆都向同一个服务端请求（[`Server::triggers`](crate::Server::triggers)）。
#[derive(Clone)]
pub struct Triggers {
    sender: mpsc::Sender<Trigger>,
    keeper: Arc<Keeper>,
    /// 取消后才收下触发（[`open`](Self::open)）。
    opened: CancellationToken,
}

impl Triggers {
    /// 一个把触发存进 `backlog` 的句柄，以及它所请求内容的去处：服务端的 router。
    pub(crate) fn channel(backlog: Arc<dyn Backlog>) -> (Self, mpsc::Receiver<Trigger>) {
        let (sender, receiver) = mpsc::channel(TRIGGER_CAPACITY);
        let triggers = Self {
            sender,
            keeper: Arc::new(Keeper::new(backlog)),
            opened: CancellationToken::new(),
        };
        (triggers, receiver)
    }

    /// 从现在起收下触发。服务端读完早先的进程留在 backlog 中的内容之后才调用：再早存入的，
    /// 会既被当作留下的处理，又从这里转交一次。
    pub(crate) fn open(&self) {
        self.opened.cancel();
    }

    /// 请求服务端提出 `trigger` 的提问。返回 [`Kept::New`] 时触发已存下：即使进程此后立即结束，
    /// 下次启动也会开始它，所以来源可以就此放手。返回 [`Kept::Again`] 时它早已存下或处理过，不再开始。
    ///
    /// 服务端开始运行之前一直等着；已有 16 个触发在等待 router 时也等着。服务端对某个触发做不到的事
    /// （例如在它不服务的聊天里提问），会报告给它的 [`ServerSink`](crate::ServerSink)，触发就此结束。
    pub async fn start(&self, trigger: Trigger) -> Result<Kept, TriggerError> {
        tokio::select! {
            biased;
            () = self.sender.closed() => return Err(TriggerError::Stopped),
            () = self.opened.cancelled() => {}
        }
        let kept = self.keeper.keep(trigger.key(), &trigger.record()).await;
        let kept = kept.map_err(TriggerError::NotKept)?;
        if kept == Kept::New {
            // 服务端恰在此时停止：触发留在 backlog 里，等下次启动。
            self.sender.send(trigger).await.ok();
        }
        Ok(kept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Full;

    #[tokio::test]
    async fn a_trigger_that_cannot_be_kept_is_refused_and_not_passed_on() {
        let (triggers, mut asked) = Triggers::channel(Arc::new(Full));
        triggers.open();
        let trigger = Trigger {
            id: "e1".into(),
            place: TriggerPlace::NewThread {
                chat: On::new("slack", ChatId("C1".into())),
                title: "Disk full on db-1".into(),
            },
            prompt: "why?".into(),
            source: "alerts".into(),
            kind: TriggerKind::Event,
        };

        let refused = triggers.start(trigger).await;

        assert_eq!(refused, Err(TriggerError::NotKept("no space left on device".into())));
        assert!(asked.try_recv().is_err());
    }
}
