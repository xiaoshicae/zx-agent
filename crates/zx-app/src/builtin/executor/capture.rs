//! 子进程输出流的有界捕获，以及子进程的收尾，供各执行环境共用。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;
use tokio_util::sync::CancellationToken;
use zx_util::sync::{AbortOnDrop, lock};

use super::{Captured, CommandEnd, CommandOutput};

/// 读取时每个流保留的字节数。较早的输出被丢弃，只返回末尾部分。
pub(crate) const CAPTURE_MAX_BYTES: usize = 1024 * 1024;
/// 进程结束后等待输出管道的时长。否则继承了管道的后台子进程可能让管道永远不关闭。
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// 等待被杀死的子进程被回收的时长，超过后交给 `kill_on_drop`。
const REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// 一个输出流，由它自己的任务读进有界缓冲区。
pub(super) struct Capture {
    /// 与任务共享，这样任务被中止后已读到的内容仍在。
    shared: Arc<Mutex<Tail>>,
    task: Option<AbortOnDrop<()>>,
}

/// 任务保留的流内容：最近的字节，放在 deque 里，丢弃最旧的字节时不必移动其余部分；用 `Vec` 的话，
/// 到达上限后每次读取都要移动。
#[derive(Default)]
struct Tail {
    bytes: VecDeque<u8>,
    dropped_bytes: usize,
}

impl Capture {
    /// 开始读取 `reader`；`None` 不捕获任何内容。任务在流结束或读取出错时停止。
    pub(super) fn spawn<R>(reader: Option<R>) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        let shared = Arc::new(Mutex::new(Tail::default()));
        let Some(mut reader) = reader else {
            return Self { shared, task: None };
        };
        let buffer = shared.clone();
        let task = tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            // 读取出错会提前结束捕获；退出状态仍然报告命令是怎样结束的。
            while let Ok(n) = reader.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                let mut tail = lock(&buffer);
                tail.bytes.extend(&chunk[..n]);
                let excess = tail.bytes.len().saturating_sub(CAPTURE_MAX_BYTES);
                tail.bytes.drain(..excess);
                tail.dropped_bytes += excess;
            }
        });
        Self {
            shared,
            task: Some(AbortOnDrop(task)),
        }
    }

    /// 最多等待排空超时那么久，等流结束，然后取走已读到的内容。
    pub(super) async fn finish(mut self) -> Captured {
        if let Some(mut task) = self.task.take() {
            // 超时的读取任务在 `task` 被丢弃时中止；已读到的内容保留，
            // 命令的状态仍然报告执行为何结束。
            let _ = tokio::time::timeout(PIPE_DRAIN_TIMEOUT, &mut task.0).await;
        }
        let Tail { bytes, dropped_bytes } = std::mem::take(&mut *lock(&self.shared));
        Captured {
            bytes: bytes.into(),
            dropped_bytes,
        }
    }
}

/// 等待 `child` 结束、`timeout` 到期或 `cancel` 触发，以先到者为准。
pub(super) async fn await_end(child: &mut Child, timeout: Duration, cancel: &CancellationToken) -> CommandEnd {
    tokio::select! {
        status = child.wait() => match status {
            Ok(status) => match status.code() {
                // `docker exec` 也是这样报告被信号 N 结束的命令：128 + N。
                Some(code) => CommandEnd::Exited(code),
                None => CommandEnd::Signaled,
            },
            Err(e) => CommandEnd::WaitFailed(e.to_string()),
        },
        () = tokio::time::sleep(timeout) => CommandEnd::TimedOut,
        () = cancel.cancelled() => CommandEnd::Cancelled,
    }
}

/// 以 `end` 结束的命令的输出，两个流排空之后。两个流一起等，所以留下的进程同时占着它们时，
/// 也只多等一个排空超时。
pub(super) async fn collect(stdout: Capture, stderr: Capture, end: CommandEnd) -> CommandOutput {
    let (stdout, stderr) = tokio::join!(stdout.finish(), stderr.finish());
    CommandOutput { stdout, stderr, end }
}

/// 子进程仍在运行时杀死它，并回收它。
pub(super) async fn stop_child(child: &mut Child) {
    // 只有子进程已经退出时才会失败，而那正是目的。
    let _ = child.start_kill();
    // 回收子进程，以免它作为僵尸进程残留；超时之后，`child` 被丢弃时 `kill_on_drop` 仍会清理。
    let _ = tokio::time::timeout(REAP_TIMEOUT, child.wait()).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_last_bytes_are_kept_and_the_older_ones_counted() {
        let output: Vec<u8> = (0..CAPTURE_MAX_BYTES + 10_000)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let captured = Capture::spawn(Some(std::io::Cursor::new(output.clone())))
            .finish()
            .await;
        assert_eq!(captured.dropped_bytes, 10_000);
        assert!(captured.bytes == output[10_000..]);
    }

    #[tokio::test(start_paused = true)]
    async fn streams_that_a_process_left_behind_holds_open_are_waited_for_together() {
        // 写入端一直不关，像守护进程继承了两个管道。
        let (_out, stdout) = tokio::io::duplex(8);
        let (_err, stderr) = tokio::io::duplex(8);
        let started = tokio::time::Instant::now();

        collect(
            Capture::spawn(Some(stdout)),
            Capture::spawn(Some(stderr)),
            CommandEnd::Exited(0),
        )
        .await;

        assert_eq!(started.elapsed(), PIPE_DRAIN_TIMEOUT);
    }
}
