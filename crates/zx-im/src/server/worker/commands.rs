//! 对话的命令 `/cancel`、`/new` 与 `/compact`：各是什么，以及 worker 为它们做什么。

use std::sync::Arc;

use super::{AfterRun, Asker, OpenFailure, Phase, Work, Worker};
use crate::WorkId;

/// 对话的命令，每条都单独发送。
#[derive(Clone, Copy)]
pub(in crate::server) enum Command {
    /// `/cancel`：取消对话的运行。
    Cancel,
    /// `/new`：为对话开一个新会话，与 chat 的 `/new` 相同。
    New,
    /// `/compact`：摘要对话较早的部分，与 chat 的 `/compact` 相同。
    Compact,
}

impl Command {
    /// `text` 是哪条命令（除前后空白外只有命令本身）；其他内容为 `None`，按普通消息回答。
    pub(in crate::server) fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "/cancel" => Some(Self::Cancel),
            "/new" => Some(Self::New),
            "/compact" => Some(Self::Compact),
            _ => None,
        }
    }
}

impl Worker {
    /// 执行人发来的命令 `command`。
    pub(super) async fn obey(&mut self, command: Command) {
        match command {
            Command::Cancel => self.cancel().await,
            Command::New => self.renew().await,
            Command::Compact => self.compact().await,
        }
    }

    /// 有人点了工作 `work` 的停止按钮：与 `/cancel` 一样。它已经结束时什么也不做，不会停掉后来的工作。
    pub(super) async fn stop(&mut self, work: &WorkId) {
        if matches!(&self.phase, Phase::Running(running) if running.ongoing.id == *work) {
            self.cancel().await;
        }
    }

    /// `/cancel`：取消进行中的运行，或正在等运行名额的输入。
    async fn cancel(&mut self) {
        let open = match self.phase.take() {
            Phase::Running(mut running) => {
                // 运行以中止结束，其状态消息随即说明这一点。插进运行的与等它结束的消息现在就丢弃，
                // 运行刚好在此之前结束时也一样；此后的提问等下一次运行。丢弃即归还它们占用的预算份额。
                running.cancel.cancel();
                let dropped = running.open.leftover().len() + std::mem::take(&mut self.asked).len();
                running.after = match running.after {
                    AfterRun::Continue => AfterRun::Cancel { dropped },
                    AfterRun::Cancel { dropped: before } => AfterRun::Cancel {
                        dropped: before + dropped,
                    },
                    // 新会话照样开始，只是没有要在其中运行的了。
                    AfterRun::Renew => AfterRun::Renew,
                };
                self.phase = Phase::Running(running);
                return;
            }
            Phase::Waiting { open, .. } | Phase::Idle { open, .. } => open,
        };
        self.phase = Phase::idle(open);
        let dropped = std::mem::take(&mut self.asked).len();
        self.out.answer_cancel(dropped).await;
        // 只为记下听到的内容而等待的，不属于要取消的东西：它会重新等待。
        self.record_heard().await;
    }

    /// `/new`：对话在新会话里继续。进行中的运行先被取消，它结束时开始新会话；
    /// 等运行名额的输入与它原本要进入的会话一起丢弃。
    async fn renew(&mut self) {
        self.answering = None;
        self.heard.clear();
        let open = match self.phase.take() {
            Phase::Running(mut running) => {
                if running.after == AfterRun::Continue {
                    // 等它结束的同伴消息说的是之前的事，与听到的话一样丢弃。
                    self.asked.clear();
                }
                running.after = AfterRun::Renew;
                running.cancel.cancel();
                self.phase = Phase::Running(running);
                return;
            }
            Phase::Waiting { open, .. } | Phase::Idle { open, .. } => open,
        };
        self.asked.clear();
        let open = self.out.start_over(open).await;
        self.phase = Phase::idle(open);
    }

    /// `/compact`：摘要对话较早的部分。它是一项独立的工作：占用运行名额、显示状态消息，
    /// 并像运行一样可被 `/cancel`、`/new` 与停机结束。只在对话空闲且有空闲名额时进行，
    /// 否则回复正忙，需要重新发送命令。没有会话的对话没有可摘要的内容，也不会为这条命令新建会话。
    /// 当天用量用完后不做摘要。
    async fn compact(&mut self) {
        if self.out.daily_limit_refuses().await {
            return;
        }
        let free = match &mut self.phase {
            Phase::Idle { open, .. } => {
                if open.is_none() && self.out.shared.session_of(&self.out.key).is_none() {
                    self.out.post(&self.out.replies().nothing_to_compact).await;
                    return;
                }
                let slot = Arc::clone(&self.out.shared.run_slots).try_acquire_owned();
                // 失败就是没有空闲名额，与正在运行一样回复。
                slot.ok().map(|slot| (open.take(), slot))
            }
            Phase::Waiting { .. } | Phase::Running(_) => None,
        };
        let Some((open, slot)) = free else {
            self.out.post(&self.out.replies().busy).await;
            return;
        };
        let open = match self.opened(open, None).await {
            Ok(open) => open,
            Err(OpenFailure::Stopped) => return,
            Err(OpenFailure::Failed(error)) => return self.out.cannot_open(&error).await,
        };
        self.start(open, slot, Work::Compact, Asker::Person).await;
    }
}
