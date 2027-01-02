//! 状态卡片：说明工作进行到哪里。工作开始时发出，每走一步更新一次；结束时回答另发一条，因为改动一条消息不会提醒任何人，
//! 卡片则收起，没有走过一步的直接删除。

use std::time::Duration;

use tokio::time::Instant;

use super::outlet::Outlet;
use crate::server::ongoing::Ongoing;
use crate::{MessageRef, WorkCard, WorkState, WorkStep};

/// 更新同一张卡片至少隔多久：Slack 建议对一条消息的更新不要比每 3 秒一次更频繁（Agent design，“Block Kit and
/// interactivity”）。
const REDRAW_EVERY: Duration = Duration::from_secs(3);

/// 一项工作走过的各步，以及卡片上显示到了哪里。
pub(super) struct Steps {
    taken: Vec<WorkStep>,
    started: Instant,
    /// 卡片上次更新的时候，以及此后有没有新的一步。
    drawn: Instant,
    stale: bool,
}

impl Steps {
    /// 刚开始的工作，卡片刚刚发出。
    pub(super) fn none() -> Self {
        let now = Instant::now();
        Self {
            taken: Vec::new(),
            started: now,
            drawn: now,
            stale: false,
        }
    }

    pub(super) fn take(&mut self, step: WorkStep) {
        self.taken.push(step);
        self.stale = true;
    }

    /// 卡片落后时，可以更新它的时候。
    pub(super) fn redraw_at(&self) -> Option<Instant> {
        self.stale.then(|| self.drawn + REDRAW_EVERY)
    }

    /// 不再为已有的各步更新卡片。
    pub(super) fn skip_redraw(&mut self) {
        self.stale = false;
    }

    /// 结束时的标题：`how` 后接用时。
    fn ended(&self, how: &str) -> String {
        format!("{how} · {}s", self.started.elapsed().as_secs())
    }
}

impl Outlet {
    /// 为刚开始的 `ongoing` 发出卡片。失败会报告给运维人员，工作照常进行。
    pub(super) async fn post_status(&self, ongoing: &Ongoing) -> Option<MessageRef> {
        let card = card(self.replies().working.clone(), &[], WorkState::Running);
        let show = self.channel.show_work(&self.key.at, &ongoing.id, &card);
        self.shared.bounded(Some(&self.key), "post the status", show).await
    }

    /// 让早先的进程留下的卡片重新说明 `ongoing` 还在进行；没有，或者换不了时另发一张。
    pub(super) async fn revive_status(&self, ongoing: &Ongoing) -> Option<MessageRef> {
        let steps = Steps::none();
        if self
            .draw(ongoing, &steps, self.replies().working.clone(), WorkState::Running)
            .await
        {
            return ongoing.status.clone();
        }
        self.post_status(ongoing).await
    }

    /// 让卡片显示 `ongoing` 到目前为止的 `steps`。
    pub(super) async fn redraw_status(&self, ongoing: &Ongoing, steps: &mut Steps) {
        // 先记下：更新失败时也等下一步再试，它显示的总是全部。
        steps.stale = false;
        let title = self.replies().working.clone();
        self.draw(ongoing, steps, title, WorkState::Running).await;
        steps.drawn = Instant::now();
    }

    /// 收起 `ongoing` 的卡片，它有了回答（`answered`），或没有给出回答就结束了；没有走过一步的直接删除。
    pub(super) async fn close_status(&self, ongoing: &mut Ongoing, steps: &Steps, answered: bool) {
        let Some(posted) = &ongoing.status else {
            return;
        };
        if !steps.taken.is_empty() || !self.delete(posted).await {
            let (how, state) = if answered {
                (&self.replies().finished, WorkState::Done)
            } else {
                (&self.replies().unfinished, WorkState::Stopped)
            };
            self.draw(ongoing, steps, steps.ended(how), state).await;
        }
        ongoing.status = None;
    }

    /// 让 `ongoing` 的卡片说明它停下了，原因是 `title`；没有卡片时为 false。
    pub(super) async fn halt_status(&self, ongoing: &Ongoing, steps: &Steps, title: &str) -> bool {
        self.draw(ongoing, steps, title.to_string(), WorkState::Stopped).await
    }

    /// 更新 `ongoing` 的卡片；没有卡片，或没有更新成时为 false。失败会报告给运维人员。
    async fn draw(&self, ongoing: &Ongoing, steps: &Steps, title: String, state: WorkState) -> bool {
        let Some(posted) = &ongoing.status else {
            return false;
        };
        let card = card(title, &steps.taken, state);
        let act = format!("update message {}", posted.id);
        let update = self.channel.update_work(posted, &ongoing.id, &card);
        self.shared.bounded(Some(&self.key), &act, update).await.is_some()
    }

    /// 删除消息 `posted`；平台做不到，或没有删成时为 false。失败会报告给运维人员。
    async fn delete(&self, posted: &MessageRef) -> bool {
        let act = format!("delete message {}", posted.id);
        let deleted = self.shared.bounded(Some(&self.key), &act, self.channel.delete(posted));
        deleted.await.unwrap_or(false)
    }
}

fn card(title: String, steps: &[WorkStep], state: WorkState) -> WorkCard {
    WorkCard {
        title,
        steps: steps.to_vec(),
        state,
    }
}
