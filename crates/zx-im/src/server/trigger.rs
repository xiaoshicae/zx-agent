//! 服务端不经消息开始的对话（[`Trigger`]），宿主用来请求它们的句柄（[`Triggers`]），
//! 以及它们在 backlog 中的记录（[`TriggerRecord`]）。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::backlog::Keeper;
use crate::{Backlog, ChatId, EventKey, Kept, MessageRef, On};

/// 等待 router 的触发：宿主再发送时要等 router 取走一个。
const TRIGGER_CAPACITY: usize = 16;

/// 服务端不经消息开始的对话：在 `chat` 中发一条 `title` 开出线程，在其中以 `source` 的身份提出
/// `prompt`。该线程里的回答以及之后对机器人的 @，与其他线程一样处理；没有人在场，所以这次运行里要审批的调用
/// 立即拒绝，直到有人的消息插进来。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trigger {
    /// 来源给这次触发的 ID，例如告警的事件 ID，或定时任务到点的时刻。同一来源、同一聊天里同一个 ID
    /// 只开始一次：来源不确定服务端收到没有时，用原来的 ID 再请求是安全的。存在目录或 Postgres 中的
    /// backlog 在处理完之后再记住 24 小时。
    pub id: String,
    /// 服务端所服务的一个频道或群（[`ServerConfig::access`](crate::ServerConfig::access)）。
    pub chat: On<ChatId>,
    /// 开出线程的那条消息写什么，例如 `Hourly check`：一条消息要放得下。
    pub title: String,
    /// 在线程里向模型提的问题。
    pub prompt: String,
    /// 谁在提问，供运维人员与策略使用：输入的 actor，也是模型在提示词前读到的名字，例如
    /// `schedule:hourly`。不是平台上的用户，不会查询其名字。
    pub source: String,
}

impl Trigger {
    /// backlog 对它的称呼。
    pub(super) fn key(&self) -> EventKey {
        EventKey {
            platform: self.chat.platform.clone(),
            chat: self.chat.id.clone(),
            event: format!("trigger:{}:{}", self.source, self.id),
        }
    }
}

/// 触发在 backlog 中的记录：它自己，以及已经为它开出线程的那条消息。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TriggerRecord {
    pub(super) trigger: Trigger,
    /// 标题发出之前没有。有它时，早先的进程开好了线程，却没有来得及把提示词写进会话。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) root: Option<MessageRef>,
}

impl TriggerRecord {
    pub(super) fn json(&self) -> String {
        serde_json::to_string(self).expect("strings always encode as JSON")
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

    /// 请求服务端开始 `trigger` 的对话。返回 [`Kept::New`] 时触发已存下：即使进程此后立即结束，
    /// 下次启动也会开始它，所以来源可以就此放手。返回 [`Kept::Again`] 时它早已存下或处理过，不再开始。
    ///
    /// 服务端开始运行之前一直等着；已有 16 个触发在等待 router 时也等着。服务端对某个触发做不到的事
    /// （例如为它不服务的聊天开始对话），会报告给它的 [`ServerSink`](crate::ServerSink)，触发就此结束。
    pub async fn start(&self, trigger: Trigger) -> Result<Kept, TriggerError> {
        tokio::select! {
            biased;
            () = self.sender.closed() => return Err(TriggerError::Stopped),
            () = self.opened.cancelled() => {}
        }
        let record = TriggerRecord { trigger, root: None };
        let kept = self.keeper.keep(record.trigger.key(), &record.json()).await;
        let kept = kept.map_err(TriggerError::NotKept)?;
        if kept == Kept::New {
            // 服务端恰在此时停止：触发留在 backlog 里，等下次启动。
            self.sender.send(record.trigger).await.ok();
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
            chat: On::new("slack", ChatId("C1".into())),
            title: "Disk full on db-1".into(),
            prompt: "why?".into(),
            source: "alerts".into(),
        };

        let refused = triggers.start(trigger).await;

        assert_eq!(refused, Err(TriggerError::NotKept("no space left on device".into())));
        assert!(asked.try_recv().is_err());
    }
}
