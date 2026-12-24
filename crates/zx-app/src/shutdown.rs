//! 宿主的进程怎样结束：SIGINT 与 SIGTERM 取消正在运行的东西，它仍被读到结束以得到报告；
//! 第二个信号立即结束进程。

use std::io;

#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;
use zx_core::events::Event;
use zx_core::{Run, Session};

/// 收到的是哪个信号。
#[derive(Clone, Copy)]
pub enum Interrupt {
    /// SIGINT，即 Ctrl+C。
    Cancel,
    /// SIGTERM。
    Terminate,
}

/// SIGINT 与 SIGTERM 的监听器，在本值存活期间一直注册：
/// 收到信号时取消一个提示词的宿主会继续监听下一个信号。
pub struct Signals {
    #[cfg(unix)]
    interrupt: Signal,
    #[cfg(unix)]
    terminate: Signal,
    #[cfg(not(unix))]
    interrupt: tokio::signal::windows::CtrlC,
}

impl Signals {
    /// 监听 SIGINT 与 SIGTERM。需要 Tokio 运行时；无法注册监听器时失败。
    pub fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                interrupt: tokio::signal::windows::ctrl_c()?,
            })
        }
    }

    /// 下一个信号。只有运行时关闭时 `recv` 才返回 `None`，而那时进程反正也要结束了。
    pub async fn next(&mut self) -> Interrupt {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.interrupt.recv() => Interrupt::Cancel,
                _ = self.terminate.recv() => Interrupt::Terminate,
            }
        }
        #[cfg(not(unix))]
        {
            match self.interrupt.recv().await {
                Some(()) => Interrupt::Cancel,
                None => Interrupt::Terminate,
            }
        }
    }
}

/// SIGINT 与 SIGTERM 取消 `cancel`；被它取消的东西仍会报告自己是怎样结束的。在 Unix 上，
/// 第二个信号立即结束进程，用于停止耗时太长的情况，例如向不响应的收集器导出。
///
/// 监听器在本函数返回前注册，所以工作开始后到达的信号总是取消它，而不是杀死进程。
/// 等待的任务有意脱离：它一直存活，直到某个信号结束进程或进程退出。
///
/// 无法注册监听器时失败：此时没有信号能取消 `cancel`，由宿主决定是否在没有监听器的情况下继续。
pub fn spawn_signal_handler(cancel: CancellationToken) -> io::Result<()> {
    let mut signals = Signals::new()?;
    tokio::spawn(async move {
        signals.next().await;
        cancel.cancel();
        #[cfg(unix)]
        end_by(signals.next().await);
    });
    Ok(())
}

/// 以 `interrupt` 对应的信号立即结束进程，与没有监听器时的结束方式相同：shell
/// 与进程管理器看到的是因该信号而终止。Tokio 会继续捕获它监听过的信号，即使已经没有监听器，
/// 所以先恢复默认动作。
#[cfg(unix)]
fn end_by(interrupt: Interrupt) {
    let number = match interrupt {
        Interrupt::Cancel => libc::SIGINT,
        Interrupt::Terminate => libc::SIGTERM,
    };
    // SAFETY: `signal` 与 `raise` 只接受普通整数，不访问本程序的任何内存；恢复默认动作之后，
    // 发出的信号会结束进程。
    unsafe {
        libc::signal(number, libc::SIG_DFL);
        libc::raise(number);
    }
}

/// `run`（`session` 的一次运行）的下一个事件。`stop` 被取消后（例如被信号取消），运行也被取消，
/// 但仍被读到结束以得到报告；再次取消已取消的运行不会有任何变化。
pub async fn next_event<T>(run: &mut Run<T>, session: &Session, stop: &CancellationToken) -> Option<Event> {
    tokio::select! {
        biased;
        () = stop.cancelled() => {
            session.cancel();
            run.next().await
        }
        event = run.next() => event,
    }
}
