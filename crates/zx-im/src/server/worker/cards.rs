//! 对话的审批卡片：每个审批请求发一张卡片，审批人点击后决定请求，运行报告审批如何结束时关闭卡片。

use zx_core::events::ApprovalResult;
use zx_core::policy::ApprovalDecision;
use zx_core::session::SessionError;

use super::{Phase, Worker};
use crate::{ApprovalCard, ApprovalId, Choice, MessageRef, Post, Replacement, UserId};

/// 等待结果的卡片。
pub(super) struct Card {
    id: ApprovalId,
    /// 卡片显示的内容，关闭后再次显示。
    shown: ApprovalCard,
    /// 发出的卡片。
    posted: MessageRef,
    /// 作决定的人。
    decided_by: Option<UserId>,
    /// 不是审批人却点了、已被告知的人：每人只告知一次，因为同一人可能再点，平台也可能重投点击。
    refused: Vec<UserId>,
}

impl Worker {
    pub(super) async fn decide(&mut self, user: UserId, approval: ApprovalId, choice: Choice) {
        let Some(index) = self.cards.iter().position(|card| card.id == approval) else {
            // 卡片已经关闭；迟到的点击不改变任何东西。
            return;
        };
        if !self.out.shared.is_approver(&self.out.key, &user) {
            let refused = &mut self.cards[index].refused;
            if !refused.contains(&user) {
                refused.push(user);
                self.out.post(self.out.replies().not_approver.clone()).await;
            }
            return;
        }
        let decision = match choice {
            Choice::AllowOnce => ApprovalDecision::AllowOnce,
            Choice::Deny => ApprovalDecision::Deny(format!("denied in the chat by {user}")),
        };
        // 请求只能决定一次：已经有人决定，或运行已停止等待（超时或取消）时，点击不改变任何东西。
        if self.resolve(&approval, decision).is_ok() {
            self.cards[index].decided_by = Some(user);
        }
    }

    /// 用 `decision` 决定进行中的运行的审批请求 `id`。
    fn resolve(&self, id: &ApprovalId, decision: ApprovalDecision) -> Result<(), SessionError> {
        match &self.phase {
            Phase::Running(running) => running.open.session.resolve_approval(&id.0, decision),
            // 没有运行，就没有等待的请求。
            Phase::Idle { .. } | Phase::Waiting { .. } => Err(SessionError::UnknownApproval),
        }
    }

    /// 有调用在等审批：在运行的状态消息下面发它的卡片。没有卡片就没人能决定，所以拒绝这个调用，
    /// 并告诉模型原因。
    pub(super) async fn post_card(&mut self, id: ApprovalId, shown: ApprovalCard) {
        let request = Post::ApprovalRequest {
            id: id.clone(),
            card: shown.clone(),
        };
        match self.out.post_card(&request).await {
            Ok(posted) => {
                if let Phase::Running(running) = &mut self.phase {
                    running.status.cover();
                }
                self.cards.push(Card {
                    id,
                    shown,
                    posted,
                    decided_by: None,
                    refused: Vec::new(),
                });
            }
            Err(error) => {
                // 请求可能在此期间已结束；那就没有要拒绝的了。
                drop(self.resolve(&id, ApprovalDecision::Deny(error)));
            }
        }
    }

    /// 请求 `id` 以 `result` 结束：关闭它的卡片，返回卡片的 ID 与作决定的人。卡片没能关闭时会报告出来；
    /// 无论如何，决定都有效。发卡片失败的请求没有卡片。
    pub(super) async fn close_card(
        &mut self,
        id: &ApprovalId,
        result: ApprovalResult,
    ) -> (Option<ApprovalId>, Option<UserId>) {
        let Some(index) = self.cards.iter().position(|card| card.id == *id) else {
            return (None, None);
        };
        let card = self.cards.swap_remove(index);
        let closed = Replacement::ApprovalResolved {
            id: card.id.clone(),
            card: card.shown,
            user: card.decided_by.clone(),
            result,
        };
        self.out.replace(&card.posted, &closed).await;
        (Some(card.id), card.decided_by)
    }
}
