//! 对话往哪里发消息和报告（[`Outlet`]）。

use std::sync::Arc;

use zx_ai::Usage;
use zx_core::events::ApprovalResult;

use crate::server::ongoing::Status;
use crate::server::{Replies, SessionKey, Shared, timed};
use crate::{ApprovalCard, ApprovalId, Destination, ImChannel, MessageRef, UserId};

/// 对话往哪里发消息和报告。与 worker 分开，这样发送只借用这些字段，worker 自己的状态仍归 worker。它的会话
/// （`session`）与从平台读取的内容（`reading`）也由此得到。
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

    /// 当天的用量（所有聊天的或本对话所在聊天的）是否已没有余量在这里开始新工作；
    /// 是的话告诉对话（[`Replies::daily_limit`]）。
    pub(super) async fn daily_limit_refuses(&self) -> bool {
        let reached = self.shared.daily_limit_reached(&self.key.chat());
        if reached {
            self.post(&self.replies().daily_limit).await;
        }
        reached
    }

    /// 把本对话的工作所用的 `usage` 计入当天。
    pub(super) async fn spend(&self, usage: &Usage) {
        self.shared.spend(&self.key, usage).await;
    }

    /// 发出工作还在进行的消息（[`Replies::working`]）。
    pub(super) async fn post_status(&self) -> Status {
        let posted = self.post(&self.replies().working).await;
        posted.map_or(Status::Missing, Status::Latest)
    }

    /// 让早先的进程留下的 `status` 重新说明工作还在进行；没有，或者换不了时另发一条。
    pub(super) async fn revive(&self, status: Status) -> Status {
        match status.posted() {
            Some(posted) if self.edit(posted, &self.replies().working).await => status,
            Some(_) | None => self.post_status().await,
        }
    }

    /// 把已发消息 `posted` 的文字换成 `text`，换不了时另发：平台已经收下却仍算失败的更新
    /// （超时的更新可能如此）会让文字出现两次，总比从不出现好。返回没发出的部分，都发出时为空。
    pub(super) async fn replace<'t>(&self, posted: &MessageRef, text: &'t str) -> &'t str {
        let (first, rest) = self.channel.split(text);
        if self.edit(posted, first).await {
            self.post_rest(posted, rest).await
        } else {
            self.post_all(text).await
        }
    }

    /// 把已发消息 `posted` 的文字换成 `text`（一条消息放得下）；没有换成时为 false。失败会报告给运维人员。
    pub(super) async fn edit(&self, posted: &MessageRef, text: &str) -> bool {
        let act = format!("update message {}", posted.id);
        self.shared
            .bounded(Some(&self.key), &act, self.channel.update(posted, text))
            .await
            .is_some()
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

    /// 向发送人表示消息已送到正在回答的运行。失败会报告给运维人员。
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
