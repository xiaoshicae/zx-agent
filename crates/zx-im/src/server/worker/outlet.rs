//! 对话往哪里发消息和报告（[`Outlet`]）。

use std::sync::Arc;

use zx_ai::Usage;
use zx_core::events::ApprovalResult;

use crate::server::{Replies, SessionKey, Shared, timed};
use crate::{ApprovalCard, ApprovalId, Destination, ImChannel, MessageRef, Received, UserId};

/// 对话往哪里发消息和报告。与 worker 分开，这样发送只借用这些字段，worker 自己的状态仍归 worker。它的会话
/// （`session`）与从平台读取的内容（`reading`）也由此得到。
#[derive(Clone)]
pub(in crate::server) struct Outlet {
    pub(super) key: SessionKey,
    pub(super) channel: Arc<dyn ImChannel>,
    pub(super) shared: Arc<Shared>,
}

impl Outlet {
    pub(in crate::server) fn new(key: SessionKey, channel: Arc<dyn ImChannel>, shared: Arc<Shared>) -> Self {
        Self { key, channel, shared }
    }

    /// 在对话中发一条消息放得下的 `text`。失败会报告给运维人员，并返回 `None`。
    pub(super) async fn post(&self, text: &str) -> Option<MessageRef> {
        self.send(&self.key.at, text).await
    }

    /// 在对话中发文本，一条消息放不下的其余部分发到它的线程里。返回没发出的部分，都发出时为空；
    /// 失败会报告给运维人员。
    pub(super) async fn post_all<'t>(&self, text: &'t str) -> &'t str {
        let (first, rest) = self.channel.split(text);
        match self.post(first).await {
            Some(posted) => self.post_rest(&posted, rest).await,
            None => text,
        }
    }

    /// 与 [`post_all`](Self::post_all) 一样，但第一条也出现在聊天本身（[`ImChannel::announce`]）。
    pub(super) async fn announce_all<'t>(&self, text: &'t str) -> &'t str {
        let (first, rest) = self.channel.split(text);
        let announce = self.channel.announce(&self.key.at, first);
        match self.shared.bounded(Some(&self.key), "post", announce).await {
            Some(posted) => self.post_rest(&posted, rest).await,
            None => text,
        }
    }

    /// 把消息 `posted` 放不下的 `rest` 逐条发到它的线程里，有一条没发出就到此为止。返回没发出的部分。
    async fn post_rest<'t>(&self, posted: &MessageRef, mut rest: &'t str) -> &'t str {
        let thread = posted.thread();
        while !rest.is_empty() {
            let (next, after) = self.channel.split(rest);
            if self.send(&thread, next).await.is_none() {
                break;
            }
            rest = after;
        }
        rest
    }

    /// 把 `text` 作为一条消息发到 `to`。失败会报告给运维人员，并返回 `None`。
    async fn send(&self, to: &Destination, text: &str) -> Option<MessageRef> {
        self.shared
            .bounded(Some(&self.key), "post", self.channel.send(to, text))
            .await
    }

    /// 当天的用量是否已没有余量在这里开始新工作。
    pub(super) fn daily_limit_reached(&self) -> bool {
        self.shared.daily_limit_reached(&self.key.chat())
    }

    /// 当天的用量（所有聊天的或本对话所在聊天的）是否已没有余量在这里开始新工作；
    /// 是的话告诉对话（[`Replies::daily_limit`]）。
    pub(super) async fn daily_limit_refuses(&self) -> bool {
        let reached = self.daily_limit_reached();
        if reached {
            self.post(&self.replies().daily_limit).await;
        }
        reached
    }

    /// 把本对话的工作所用的 `usage` 计入当天。
    pub(super) async fn spend(&self, usage: &Usage) {
        self.shared.spend(&self.key, usage).await;
    }

    /// 回答 `/cancel`，它丢弃了 `dropped` 条已提出的输入：
    /// 说明已取消它们（[`Replies::cancelled`]），
    /// 一条也没丢弃时说明没有可取消的（[`Replies::nothing_to_cancel`]）。
    pub(super) async fn answer_cancel(&self, dropped: usize) {
        let replies = self.replies();
        let text = if dropped == 0 {
            &replies.nothing_to_cancel
        } else {
            &replies.cancelled
        };
        self.post(text).await;
    }

    /// 告诉对话和运维人员，它的会话打不开。
    pub(super) async fn cannot_open(&self, error: &str) {
        self.post_all(&format!("{}{error}", self.replies().cannot_open)).await;
        self.failed(format!("cannot open the session: {error}"));
    }

    /// 发出审批请求的卡片。错误说明为什么没人能做决定。
    pub(super) async fn post_card(&self, id: &ApprovalId, card: &ApprovalCard) -> Result<MessageRef, String> {
        let post = self.channel.send_card(&self.key.at, id, card);
        timed("post the approval request", post).await
    }

    /// 关闭卡片 `posted`。失败会报告给运维人员。
    pub(super) async fn close_card(
        &self,
        posted: &MessageRef,
        card: &ApprovalCard,
        user: Option<&UserId>,
        result: ApprovalResult,
    ) {
        let act = format!("update message {}", posted.id);
        let close = self.channel.close_card(posted, card, user, result);
        self.shared.bounded(Some(&self.key), &act, close).await;
    }

    /// `user` 是不是本对话所在平台上的同伴。
    pub(super) fn is_peer(&self, user: &str) -> bool {
        self.shared.is_peer(&self.key.platform, user)
    }

    pub(super) fn failed(&self, error: String) {
        self.shared.failed(Some(&self.key), error);
    }

    /// 让 `pick` 所在的提问卡片说明谁选了什么。失败会报告给运维人员。
    pub(super) async fn settle(&self, pick: &Received) {
        let act = format!("update message {}", pick.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.settle(pick))
            .await;
    }

    /// 向发送人表示消息收到了，会有回答。失败会报告给运维人员。
    pub(super) async fn acknowledge(&self, message: &MessageRef) {
        let act = format!("acknowledge message {}", message.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.acknowledge(message))
            .await;
    }

    pub(super) fn replies(&self) -> &Replies {
        &self.shared.config.replies
    }
}
