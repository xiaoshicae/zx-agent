//! 经过服务端与 backlog 的消息：每条消息在处理完之前携带的回执、在 backlog
//! 中把已处理消息标为完成的任务，以及服务端启动时读取的早先进程留下的待处理内容。

use std::sync::Arc;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::Shared;
use crate::backlog;
use crate::{MessageKey, Received};

/// 消息在 backlog 中的位置，消息一直携带它直到处理完：写进会话、不经运行就回答，或有意丢弃。
/// 丢弃回执会把消息标为完成（[`Backlog::complete`](crate::Backlog::complete)），除非 `left` 已取消或持有它的任务 panic 了：
/// 那时还没处理的留作待处理，等下次启动，与崩溃留下的一样。
pub(super) struct Receipt {
    key: MessageKey,
    handled: mpsc::UnboundedSender<MessageKey>,
    /// 取消后才丢弃的，是没有处理的。先是服务端停机的令牌；worker 收下要回答或记录的消息后，
    /// 换成它自己收尾时取消的，因为它停机后还在把手里的写进会话。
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

/// 为 router 接收的消息制作回执（[`Receipt`]）。
pub(super) struct Receipts {
    handled: mpsc::UnboundedSender<MessageKey>,
    stop: CancellationToken,
}

impl Receipts {
    pub(super) fn receipt(&self, key: MessageKey) -> Receipt {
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
    let (handled, mut keys) = mpsc::unbounded_channel::<MessageKey>();
    let stop = shared.stop.clone();
    let task = tokio::spawn(async move {
        while let Some(message_key) = keys.recv().await {
            let act = format!("complete message {} in the backlog", message_key.message);
            let complete = shared.config.backlog.complete(&message_key);
            shared.bounded(None, &act, complete).await;
        }
    });
    (Receipts { handled, stop }, task)
}

/// 早先的进程留在 backlog 中的待处理内容，按保存的顺序：每条消息连同它到达的平台。
/// 不是消息的记录会报告并留作待处理；backlog 读不出时为空，并报告。
pub(super) async fn left_pending(shared: &Shared) -> Vec<(String, Received)> {
    // 失败已报告；待处理的内容留到下次启动。
    let pending = shared
        .bounded(None, "read the backlog", shared.config.backlog.pending())
        .await
        .unwrap_or_default();
    let mut left = Vec::with_capacity(pending.len());
    for (key, record) in pending {
        match backlog::message(&key, &record) {
            Ok(message) => left.push((key.platform, message)),
            Err(error) => shared.failed(None, error),
        }
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChatId, MessageId};

    fn key(message: &str) -> MessageKey {
        MessageKey {
            platform: "slack".into(),
            chat: ChatId("C1".into()),
            message: MessageId(message.into()),
        }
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
