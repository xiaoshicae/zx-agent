//! 接着做早先的进程没做完的工作（[`Ongoing`]）：在原来的会话里，用原来的状态卡片。

use std::sync::Arc;

use zx_core::Session;

use super::render::answered;
use super::session::Work;
use super::status::Steps;
use super::{Phase, Worker};
use crate::server::ongoing::{Ending, Kind, Ongoing};
use crate::server::{Replies, ServerEvent};

impl Worker {
    /// 接着做 `ongoing`，它是对话的第一条输入；已经结束的只接着送出结果。它本来就占着运行名额，所以只是等一个，不说在排队；
    /// 当天用量用完时也照样做完。停机打断等待时它原样留在 backlog 里，等下次启动。
    pub(super) async fn go_on(&mut self, mut ongoing: Ongoing) {
        if ongoing.ended {
            return self.out.hand_over(ongoing, &Steps::none()).await;
        }
        let slots = Arc::clone(&self.out.shared.run_slots);
        let opening = async {
            let slot = slots.acquire_owned().await;
            let slot = slot.expect("the server never closes the run slots");
            self.out.open(None).await.map(|(open, _)| (slot, open))
        };
        let opened = tokio::select! {
            () = self.out.shared.stop.cancelled() => return,
            opened = opening => opened,
        };
        let (slot, open) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                self.out.failed(format!("cannot open the session: {error}"));
                let notice = format!("{}{error}", self.out.replies().cannot_open);
                self.out.deliver(ongoing, Ending::Notice(notice), &Steps::none()).await;
                return;
            }
        };
        if !ongoing.is_in(&open.session) {
            // 做到一半的内容随原来的会话没有了；打开时已经报告。
            drop(slot);
            self.out.give_up(ongoing).await;
            self.phase = Phase::idle(Some(open));
            return;
        }
        if !ongoing.has_begun(&open.session) {
            self.out.forget(ongoing).await;
            self.phase = Phase::idle(Some(open));
            return;
        }
        let work = match ongoing.kind {
            Kind::Compaction => Work::Compact,
            Kind::Run => {
                if let Some(ending) = finished(&ongoing, &open.session, self.out.replies()) {
                    drop(slot);
                    ongoing.settle_peer(&open.session);
                    self.out.deliver(ongoing, ending, &Steps::none()).await;
                    self.phase = Phase::idle(Some(open));
                    return;
                }
                Work::Continue
            }
        };
        // 中途的回答没送出时在这里送，仍送不出就留到最后。
        if self.out.send_unsent(&mut ongoing, &Steps::none()).await && ongoing.is_seen() {
            ongoing.status = self.out.revive_status(&ongoing).await;
        }
        ongoing.resumed += 1;
        ongoing.amend(&self.out.shared).await;
        self.out.shared.sink.emit(&ServerEvent::Resumed {
            key: self.out.key.clone(),
            times: ongoing.resumed,
        });
        self.carry_out(open, slot, work, ongoing);
    }
}

/// `ongoing` 在 `session` 中的运行已经做完、只差送出的内容，也可能刚刚送出：再送一次好过丢掉。还没做完时为 `None`；
/// 会话已经关闭时也是，接着的运行会失败并说明原因。
fn finished(ongoing: &Ongoing, session: &Session, replies: &Replies) -> Option<Ending> {
    if ongoing.ends_quietly(session) {
        return Some(Ending::Quiet);
    }
    let answer = session.finished_answer().ok().flatten()?;
    Some(answered(&answer, replies))
}
