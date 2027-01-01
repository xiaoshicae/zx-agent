//! 运行的审批卡片：每个审批请求发一张卡片，审批人点击后决定请求，运行报告审批如何结束时关闭卡片。

use zx_core::events::ApprovalResult;
use zx_core::policy::ApprovalDecision;

use super::{Outlet, Phase, Running, Worker};
use crate::{ApprovalCard, ApprovalId, Choice, MessageRef, UserId};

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
        // 运行已经结束，或卡片已经关闭：迟到的点击不改变任何东西。
        let Phase::Running(running) = &mut self.phase else {
            return;
        };
        let Some(card) = running.cards.iter_mut().find(|card| card.id == approval) else {
            return;
        };
        if !self.out.shared.is_approver(&self.out.key, &user) {
            if !card.refused.contains(&user) {
                card.refused.push(user);
                self.out.post(&self.out.replies().not_approver).await;
            }
            return;
        }
        let decision = match choice {
            Choice::AllowOnce => ApprovalDecision::AllowOnce,
            Choice::Deny => ApprovalDecision::Deny(format!("denied in the chat by {user}")),
        };
        // 请求只能决定一次：已经有人决定，或运行已停止等待（超时或取消）时，点击不改变任何东西。
        if running.open.session.resolve_approval(&approval.0, decision).is_ok() {
            card.decided_by = Some(user);
        }
    }
}

impl Running {
    /// 有调用在等审批：在运行的状态消息下面发它的卡片。没有卡片就没人能决定，所以拒绝这个调用，
    /// 并告诉模型与运维人员原因。
    pub(super) async fn post_card(&mut self, out: &Outlet, id: ApprovalId, shown: ApprovalCard) {
        match out.post_card(&id, &shown).await {
            Ok(posted) => {
                self.ongoing.status.cover();
                self.ongoing.amend(&out.shared).await;
                self.cards.push(Card {
                    id,
                    shown,
                    posted,
                    decided_by: None,
                    refused: Vec::new(),
                });
            }
            Err(error) => {
                out.failed(error.clone());
                // 请求可能在此期间已结束；那就没有要拒绝的了。
                drop(self.open.session.resolve_approval(&id.0, ApprovalDecision::Deny(error)));
            }
        }
    }

    /// 请求 `id` 以 `result` 结束：关闭它的卡片，返回卡片的 ID 与作决定的人。卡片没能关闭时会报告出来；
    /// 无论如何，决定都有效。发卡片失败的请求没有卡片。
    pub(super) async fn close_card(
        &mut self,
        out: &Outlet,
        id: &ApprovalId,
        result: ApprovalResult,
    ) -> (Option<ApprovalId>, Option<UserId>) {
        let Some(index) = self.cards.iter().position(|card| card.id == *id) else {
            return (None, None);
        };
        let card = self.cards.swap_remove(index);
        out.close_card(&card.posted, &card.shown, card.decided_by.as_ref(), result)
            .await;
        (Some(card.id), card.decided_by)
    }
}
