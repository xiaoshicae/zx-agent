//! 调用方持有的一次会话运行：它发出的事件，以及它的结果。

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures::Stream;
use tokio::sync::mpsc;

use crate::events::{Event, RunReport};

/// 一次运行最多可以领先读取方多少个事件。领先更多的运行会等待，所以慢的读取方会拖慢运行，
/// 而不是占满内存。
pub(crate) const EVENT_BUFFER: usize = 64;

/// 进行中的一次提示、续跑或摘要：它的事件流，以及它的结果 `T`。
///
/// 运行只在被读取时才推进：驱动它的是 [`Run::next`]、[`Run::wait`]，或把它当作 [`Stream`] 轮询。
/// 它的事件按 `seq` 顺序到达。没有人读时，进行中的模型请求也停着，它的时限却照走：
/// 停得比时限久，再读时请求可能已算作超时。丢弃它会取消运行并立即释放会话。
/// 不能及时读取，或想让运行在调用方离开后继续的宿主，把它移到自己的任务中。
///
/// 在记录条目时被丢弃的运行会让会话关闭，因为不知道存储是否收到了那个条目：
/// 怎样再次打开见 [`Session`](super::Session)。用 [`Session::cancel`](super::Session::cancel)
/// 取消、并把运行读到结束的宿主不会遇到这种情况。
///
/// ```no_run
/// use zx_core::session::{Session, SessionError};
///
/// # async fn example(session: Session) -> Result<(), SessionError> {
/// let mut run = session.send("Inspect the logs.")?;
/// while let Some(event) = run.next().await {
///     println!("#{} {}", event.seq, event.event.kind());
/// }
/// let report = run.wait().await;
/// println!("{:?}: {}", report.outcome, report.final_text);
/// # Ok(())
/// # }
/// ```
#[must_use = "a run makes no progress until it is read or waited for"]
pub struct Run<T = RunReport> {
    id: String,
    receiver: mpsc::Receiver<Event>,
    progress: Progress<T>,
}

/// 运行进行到哪一步。
enum Progress<T> {
    /// 运行本身，它在结束或被丢弃之前持有会话，也是它事件的唯一发送端。
    Running(Pin<Box<dyn Future<Output = T> + Send>>),
    Ended(T),
}

// 结果只会被移动，从不被固定在原处（pin）。
impl<T> Unpin for Run<T> {}

impl<T> Run<T> {
    /// `work` 运行期间，事件到达 `receiver` 的运行 `id`。`work` 持有唯一的发送端，
    /// 所以 `work` 结束时事件也就结束了。
    pub(crate) fn new(
        id: String,
        receiver: mpsc::Receiver<Event>,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Self {
        Self {
            id,
            receiver,
            progress: Progress::Running(Box::pin(work)),
        }
    }

    /// 运行的 ID，与它的事件中的 `runId` 相同。
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 下一个事件；运行已经结束、事件也都读完时为 `None`。读取就是在驱动运行。
    /// 事件只在返回时才被取出，所以丢弃这个 future（如 `select!` 那样）不会丢失任何事件。
    pub async fn next(&mut self) -> Option<Event> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }

    /// 运行到结束并返回结果。之前没有读取的事件被丢弃。
    pub async fn wait(mut self) -> T {
        while self.next().await.is_some() {}
        match self.progress {
            Progress::Ended(result) => result,
            // 到不了这里：事件只在运行结束后才结束。尽管如此，等待它仍是对的。
            Progress::Running(work) => work.await,
        }
    }
}

impl<T> Stream for Run<T> {
    type Item = Event;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        let run = self.get_mut();
        loop {
            // 运行已经发出的内容排在前面：运行会等它的读取方，而事件在运行结束、
            // 发送端消失时才结束。
            if let Poll::Ready(next) = run.receiver.poll_recv(cx) {
                return Poll::Ready(next);
            }
            let Progress::Running(work) = &mut run.progress else {
                return Poll::Pending;
            };
            match work.as_mut().poll(cx) {
                // 在这里丢弃运行的 future 会关闭事件流，下一轮会把它读到结束。
                Poll::Ready(result) => run.progress = Progress::Ended(result),
                // 运行在不得不等待之前可能已经发出了事件。
                Poll::Pending => return run.receiver.poll_recv(cx),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use futures::FutureExt;

    use super::*;
    use crate::events::{EVENT_SCHEMA_VERSION, EventKind};

    fn event(seq: u64) -> Event {
        Event {
            schema_version: EVENT_SCHEMA_VERSION,
            seq,
            at_ms: 0,
            session_id: "session".into(),
            run_id: "run".into(),
            event: EventKind::StepStart { step: 1 },
        }
    }

    /// 发出 `count` 个事件、并返回它发出了多少个的运行。
    fn emitting(count: u64, emitted: Arc<AtomicUsize>) -> Run<u64> {
        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        Run::new("run".into(), receiver, async move {
            for seq in 1..=count {
                sender.send(event(seq)).await.unwrap();
                emitted.fetch_add(1, Ordering::SeqCst);
            }
            count
        })
    }

    #[tokio::test]
    async fn events_arrive_in_order_and_the_result_after_them() {
        let mut run = emitting(3, Arc::default());
        assert_eq!(run.id(), "run");

        let mut seqs = Vec::new();
        while let Some(event) = run.next().await {
            seqs.push(event.seq);
        }

        assert_eq!(seqs, [1, 2, 3]);
        assert_eq!(run.wait().await, 3);
    }

    #[tokio::test]
    async fn a_run_makes_no_progress_until_it_is_read() {
        let emitted = Arc::new(AtomicUsize::new(0));
        let run = emitting(3, emitted.clone());
        tokio::task::yield_now().await;
        assert_eq!(emitted.load(Ordering::SeqCst), 0);

        assert_eq!(run.wait().await, 3);
        assert_eq!(emitted.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_run_ahead_of_its_reader_waits_for_it() {
        let emitted = Arc::new(AtomicUsize::new(0));
        let total = u64::try_from(EVENT_BUFFER).unwrap() * 3;
        let mut run = emitting(total, emitted.clone());

        assert_eq!(run.next().await.map(|event| event.seq), Some(1));
        // 读一次让运行再次填满缓冲区，仅此而已。
        assert!(emitted.load(Ordering::SeqCst) <= EVENT_BUFFER + 1);

        let mut read = 1;
        while run.next().await.is_some() {
            read += 1;
        }
        assert_eq!(read, total);
    }

    #[tokio::test]
    async fn dropping_a_run_drops_its_work() {
        struct Flag(Arc<AtomicBool>);
        impl Drop for Flag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Flag(dropped.clone());
        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        let mut run = Run::new("run".into(), receiver, async move {
            let _held = (flag, sender);
            std::future::pending::<()>().await;
        });
        assert!(run.next().now_or_never().is_none(), "the run is waiting");

        drop(run);

        assert!(dropped.load(Ordering::SeqCst));
    }
}
