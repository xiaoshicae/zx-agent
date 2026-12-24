//! 被测的通道（运行到测试停止它为止）、什么都存不下的 backlog、消息所在的位置，
//! 以及从线程或聊天里读到的消息。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use zx_im::{
    Addressee, Backlog, ChatId, Destination, ImChannel, ImError, Inbound, Inlet, Kept, MemoryBacklog, MessageId,
    MessageKey, Said, ThreadId, UserId,
};

/// 运行中的通道：它转交的内容，以及如何停止它。
pub(crate) struct Running {
    inbound: mpsc::Receiver<(String, Inbound)>,
    wait: Duration,
    cancel: CancellationToken,
    task: JoinHandle<Result<(), ImError>>,
}

/// 在单独的任务里运行 `channel`，把它的消息存进它自己的 backlog；`next` 等每个事件最多 `wait`。
pub(crate) fn run_channel<C: ImChannel + ?Sized + 'static>(channel: Arc<C>, wait: Duration) -> Running {
    run_channel_with(channel, Arc::new(MemoryBacklog::default()), wait)
}

/// 像 [`run_channel`] 一样运行 `channel`，把它的消息存进 `backlog`。
pub(crate) fn run_channel_with<C: ImChannel + ?Sized + 'static>(
    channel: Arc<C>,
    backlog: Arc<dyn Backlog>,
    wait: Duration,
) -> Running {
    let (sender, inbound) = mpsc::channel(16);
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let inlet = Inlet::new(channel.platform(), sender, backlog);
    let task = tokio::spawn(async move { channel.run(inlet, &stop).await });
    Running {
        inbound,
        wait,
        cancel,
        task,
    }
}

impl Running {
    /// 通道转交的下一个事件；没有按时到达时测试失败。
    pub(crate) async fn next(&mut self) -> Inbound {
        tokio::time::timeout(self.wait, self.inbound.recv())
            .await
            .expect("nothing was passed on in time")
            .expect("the channel is running")
            .1
    }

    /// 通道是否没有转交测试尚未读取的内容。
    pub(crate) fn nothing_passed(&mut self) -> bool {
        self.inbound.try_recv().is_err()
    }

    /// 取消通道，返回它的运行如何结束。
    pub(crate) async fn stop(self) -> Result<(), ImError> {
        self.cancel.cancel();
        self.ended().await
    }

    /// 对自行停止的通道，返回它的运行如何结束。
    pub(crate) async fn ended(self) -> Result<(), ImError> {
        self.task.await.unwrap()
    }
}

/// 所在卷拒绝一切写入的 backlog。
pub(crate) struct FullBacklog;

#[async_trait]
impl Backlog for FullBacklog {
    async fn keep(&self, _key: &MessageKey, _record: &str) -> Result<Kept, String> {
        Err("no space left on device".into())
    }

    async fn complete(&self, _key: &MessageKey) -> Result<(), String> {
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<(MessageKey, String)>, String> {
        Ok(Vec::new())
    }
}

/// 消息所在的位置：在 `chat` 里，有 `root` 时在其下的线程里。
pub(crate) fn at(chat: &str, root: Option<&str>) -> Destination {
    Destination {
        chat: ChatId(chat.into()),
        thread: root.map(|root| ThreadId(root.into())),
    }
}

/// `sender` 先前发的、给 `addressee` 的消息，按读取线程或聊天时的样子。
pub(crate) fn earlier(id: &str, sender: &str, text: &str, addressee: Addressee) -> Said {
    Said {
        id: MessageId(id.into()),
        sender: UserId(sender.into()),
        text: text.into(),
        addressee,
    }
}
