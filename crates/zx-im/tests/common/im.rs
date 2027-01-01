//! 被测的通道（运行到测试停止它为止）与它报告的错误、什么都存不下的 backlog、消息所在的位置，
//! 以及从线程或聊天里读到的消息。

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zx_im::{
    Addressee, Backlog, ChatId, Destination, ErrorReport, EventKey, ImChannel, ImError, Inbound, Inlet, Kept,
    MemoryBacklog, MessageId, Said, ThreadId, UserId,
};
use zx_testing::WAIT;

/// 运行中的通道：它转交的内容，以及如何停止它。
pub(crate) struct Running {
    inbound: mpsc::Receiver<(String, Inbound)>,
    task: JoinHandle<ImError>,
}

/// 在单独的任务里运行 `channel`，把它的消息存进它自己的 backlog。
pub(crate) fn run_channel<C: ImChannel + ?Sized + 'static>(channel: Arc<C>) -> Running {
    run_channel_with(channel, Arc::new(MemoryBacklog::default()))
}

/// 像 [`run_channel`] 一样运行 `channel`，把它的消息存进 `backlog`。
pub(crate) fn run_channel_with<C: ImChannel + ?Sized + 'static>(channel: Arc<C>, backlog: Arc<dyn Backlog>) -> Running {
    let (sender, inbound) = mpsc::channel(16);
    let inlet = Inlet::new(channel.platform(), sender, backlog);
    let task = tokio::spawn(async move { channel.run(inlet).await });
    Running { inbound, task }
}

impl Running {
    /// 通道转交的下一个事件；没有按时到达时测试失败。
    pub(crate) async fn next(&mut self) -> Inbound {
        tokio::time::timeout(WAIT, self.inbound.recv())
            .await
            .expect("nothing was passed on in time")
            .expect("the channel is running")
            .1
    }

    /// 通道是否没有转交测试尚未读取的内容。
    pub(crate) fn nothing_passed(&mut self) -> bool {
        self.inbound.try_recv().is_err()
    }

    /// 像服务停止时那样丢弃通道的运行，等到它已放下手里的一切。
    pub(crate) async fn stop(self) {
        self.task.abort();
        let ended = self.task.await;
        assert!(ended.is_err_and(|error| error.is_cancelled()), "the channel had ended");
    }

    /// 对自行停止的通道，返回它停止的原因；没有按时停止时测试失败。
    pub(crate) async fn ended(self) -> ImError {
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the channel did not stop in time")
            .unwrap()
    }
}

/// 通道报告的错误，各为一段文本。
pub(crate) struct Reports(mpsc::UnboundedReceiver<String>);

impl Reports {
    /// 通道的 `on_error`，以及它收到的错误。
    pub(crate) fn new() -> (ErrorReport, Self) {
        let (reported, reports) = mpsc::unbounded_channel();
        let on_error = move |error: &ImError| {
            reported.send(error.to_string()).ok();
        };
        (Arc::new(on_error), Self(reports))
    }

    /// 下一个报告的错误；没有按时报告时测试失败。
    pub(crate) async fn next(&mut self) -> String {
        tokio::time::timeout(WAIT, self.0.recv())
            .await
            .expect("nothing was reported in time")
            .expect("the channel is alive")
    }
}

/// 供不检查报告的测试使用：把通道报告的错误写进测试的输出。
pub(crate) fn printed() -> ErrorReport {
    Arc::new(|error: &ImError| eprintln!("the channel reported: {error}"))
}

/// 所在卷拒绝一切写入的 backlog。
pub(crate) struct FullBacklog;

#[async_trait]
impl Backlog for FullBacklog {
    async fn keep(&self, _key: &EventKey, _record: &str) -> Result<Kept, String> {
        Err("no space left on device".into())
    }

    async fn amend(&self, _key: &EventKey, _record: &str) -> Result<(), String> {
        Ok(())
    }

    async fn complete(&self, _key: &EventKey) -> Result<(), String> {
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String> {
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
