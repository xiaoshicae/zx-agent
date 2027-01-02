//! 经过服务端与 backlog 的事件：每个事件在处理完之前携带的回执、在 backlog
//! 中把已处理事件标为完成的任务，以及服务端启动时读取的早先进程留下的待处理内容（[`Left`]）。

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::Shared;
use super::notes::Note;
use super::ongoing::Ongoing;
use super::routines::Routine;
use super::trigger::Trigger;
use crate::backlog;
use crate::{EventKey, Received};

/// 事件在 backlog 中的位置，事件一直携带它直到处理完：写进会话、不经运行就回答，或有意丢弃。
/// 丢弃回执会把事件标为完成（[`Backlog::complete`](crate::Backlog::complete)），除非 `left` 已取消或持有它的任务 panic 了：
/// 那时还没处理的留作待处理，等下次启动，与崩溃留下的一样。
pub(super) struct Receipt {
    key: EventKey,
    handled: mpsc::UnboundedSender<EventKey>,
    /// 取消后才丢弃的，是没有处理的。先是服务端停机的令牌；worker 收下要回答或记录的消息后，
    /// 换成它自己结束时取消的，因为它停机后还在把手里的写进会话。
    pub(super) left: CancellationToken,
}

impl Drop for Receipt {
    fn drop(&mut self) {
        // panic 的任务在栈展开时会丢弃它持有的东西。
        if self.left.is_cancelled() || std::thread::panicking() {
            return;
        }
        // 只有在标记完成的任务已经失败（会报告）之后才会失败；这条消息会在下次启动时再处理。
        self.handled.send(self.key.clone()).ok();
    }
}

/// 为 router 接收的事件制作回执（[`Receipt`]）。
pub(super) struct Receipts {
    handled: mpsc::UnboundedSender<EventKey>,
    stop: CancellationToken,
}

impl Receipts {
    pub(super) fn receipt(&self, key: EventKey) -> Receipt {
        Receipt {
            key,
            handled: self.handled.clone(),
            left: self.stop.clone(),
        }
    }
}

/// 启动在 backlog 中把回执被丢弃的每条消息标为完成的任务，并返回回执的制作者。
/// 制作者和所有回执都消失后任务结束。每次调用最多可用出站超时；失败会报告，
/// 那条消息可能在下次启动时再处理。
///
/// 回执的队列不设上限，因为丢弃回执不能等待。它最多为每条已保存而未完成的消息存一个键，
/// 而通道一次保存一条消息，不会比 backlog 的写入更快。
pub(super) fn complete_handled(shared: Arc<Shared>) -> (Receipts, JoinHandle<()>) {
    let (handled, mut keys) = mpsc::unbounded_channel::<EventKey>();
    let stop = shared.stop.clone();
    let task = tokio::spawn(async move {
        while let Some(key) = keys.recv().await {
            let act = format!("complete event {} in the backlog", key.event);
            let complete = shared.config.backlog.complete(&key);
            shared.bounded(None, &act, complete).await;
        }
    });
    (Receipts { handled, stop }, task)
}

/// 早先的进程留在 backlog 中的一个事件。
pub(super) enum Left {
    Message {
        platform: String,
        message: Received,
    },
    Trigger(Trigger),
    /// 没做完的工作。
    Unfinished(Ongoing),
}

impl Left {
    /// backlog 中事件 `key` 的 `record` 所描述的。每种记录的字段都不同，只能读成它自己。
    fn read(key: EventKey, record: &str) -> Result<Self, String> {
        if let Ok(trigger) = serde_json::from_str(record) {
            return Ok(Self::Trigger(trigger));
        }
        if let Ok(ongoing) = serde_json::from_str(record) {
            return Ok(Self::Unfinished(ongoing));
        }
        let message = backlog::message(&key, record)?;
        Ok(Self::Message {
            platform: key.platform,
            message,
        })
    }
}

/// 早先的进程留在 backlog 中的待处理内容，按保存的顺序；常驻任务与笔记不在其中，就地登记
/// （[`ServerConfig::routines`](crate::ServerConfig::routines)、[`ServerConfig::notes`](crate::ServerConfig::notes)）。
/// 读不出或认不出的记录会报告并留作待处理；整个 backlog 读不出时为空，并报告。
pub(super) async fn left_pending(shared: &Shared) -> Vec<Left> {
    // 失败已报告；待处理的内容留到下次启动。
    let pending = shared
        .bounded(None, "read the backlog", shared.config.backlog.pending())
        .await
        .unwrap_or_default();
    let mut left = Vec::new();
    for (key, record) in shared.readable(pending) {
        if let Ok(routine) = serde_json::from_str(&record) {
            load_routine(routine, shared).await;
        } else if let Ok(note) = serde_json::from_str(&record) {
            load_note(note, shared).await;
        } else {
            left.extend(shared.readable([Left::read(key, &record)]));
        }
    }
    left
}

/// 登记常驻任务 `routine`。服务端不做常驻任务时报告出来，它原样留着。
async fn load_routine(routine: Routine, shared: &Shared) {
    if let Some(routines) = &shared.config.routines {
        return routines.load(routine).await;
    }
    let error = format!(
        "routine {} stays in the backlog: this server runs no routines",
        routine.id
    );
    shared.failed(Some(&routine.conversation), error);
}

/// 登记笔记 `note`。服务端没有笔记时报告出来，它原样留着。
async fn load_note(note: Note, shared: &Shared) {
    match &shared.config.notes {
        Some(notes) => notes.load(note).await,
        None => shared.failed(
            None,
            format!("note {} stays in the backlog: this server keeps no notes", note.id),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChatId;

    fn key(message: &str) -> EventKey {
        EventKey {
            platform: "slack".into(),
            chat: ChatId("C1".into()),
            event: message.into(),
        }
    }

    #[test]
    fn unfinished_work_is_read_from_its_record_and_written_back_the_same() {
        let record = r#"{"id":"00c0ffee","conversation":{"platform":"slack","at":{"chat":"C1","thread":"t1"}},"kind":"run","status":{"at":{"chat":"C1","thread":"t1"},"id":"s1"},"session":"s-1","since":4,"asker":{"peer":"U1"},"resumed":2,"unsent":[{"answer":"all well"}],"ended":true}"#;

        let Ok(Left::Unfinished(ongoing)) = Left::read(key("work:00c0ffee"), record) else {
            panic!("the record is one of unfinished work")
        };

        assert_eq!(serde_json::to_string(&ongoing).unwrap(), record);
    }

    #[tokio::test]
    async fn the_message_of_a_task_that_panicked_stays_pending() {
        let (handled, mut keys) = mpsc::unbounded_channel();
        let receipts = Receipts {
            handled,
            stop: CancellationToken::new(),
        };
        let held = receipts.receipt(key("held by a task that panics"));
        let task = tokio::spawn(async move {
            let _held = held;
            panic!("a bug in the worker");
        });
        assert!(task.await.unwrap_err().is_panic());

        drop(receipts.receipt(key("handled")));

        assert_eq!(keys.recv().await, Some(key("handled")));
        assert!(keys.try_recv().is_err());
    }
}
