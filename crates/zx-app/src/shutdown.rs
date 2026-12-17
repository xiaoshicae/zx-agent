//! 宿主的进程怎样结束：SIGINT 与 SIGTERM 取消正在运行的东西，它仍被读到结束以得到报告；
//! 第二个信号立即结束进程；追踪导出在宿主退出前发送剩下的内容。这里不打印任何东西：
//! 宿主可以显示的内容作为返回值给出。

use std::io;

use anyhow::Result;
#[cfg(unix)]
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio_util::sync::CancellationToken;
use zx_agent::ai::Proxy;
use zx_agent::events::Event;
use zx_agent::{Run, Session};

use crate::otel::Telemetry;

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

/// 开启追踪导出时宿主在工作开始时说的话：[`with_telemetry`] 为这项工作提供了导出。
pub const EXPORT_NOTICE: &str = "[otel] exporting traces over OTLP/HTTP";

/// 追踪导出怎样结束，供宿主报告：没有导出任何东西或全部导出时为空。
#[derive(Debug, Default)]
pub struct ExportEnd {
    /// 没有导出的事件数：队列已满，或导出已停止。
    pub dropped: u64,
    /// 剩下的 span 未能全部发送时，未能发送的原因。
    pub error: Option<anyhow::Error>,
}

impl ExportEnd {
    /// 宿主关于导出怎样结束要说的话，每项一行：没有导出的事件，以及其余未能全部发送的原因，
    /// 后者可能引用收集器的话。全部导出时为空。
    pub fn notices(&self) -> Vec<String> {
        let mut notices = Vec::new();
        if self.dropped > 0 {
            notices.push(format!(
                "[otel] {} event(s) were not exported: the queue was full, or the export had stopped",
                self.dropped
            ));
        }
        if let Some(error) = &self.error {
            notices.push(format!("[otel] {error:#}"));
        }
        notices
    }
}

/// 在启动了追踪导出的情况下运行 `body`：环境变量指定了 OTLP 端点时，以服务名
/// `service_name`（宿主的名字）导出，经 config.toml 的 `proxy` 发送（[`Telemetry::from_env`]）；
/// `body` 返回后，不论返回什么，本函数都在返回前把剩下要导出的内容发送出去。`body` 得到这个导出，
/// 没有导出时为 `None`，用它的钩子观察各 agent
/// 的运行（[`Application::set_traces`](crate::Application::set_traces)）。
///
/// 导出器拒绝其配置（例如端点无效）时，在 `body` 开始之前失败。导出从不改变 `body` 的返回值：
/// 导出怎样结束与它一并给出。
pub async fn with_telemetry<B, T>(service_name: &str, proxy: &Proxy, body: B) -> Result<(T, ExportEnd)>
where
    B: AsyncFnOnce(Option<&Telemetry>) -> T,
{
    let telemetry = Telemetry::from_env(service_name, proxy)?;
    let value = body(telemetry.as_ref()).await;
    let end = match telemetry {
        Some(telemetry) => ExportEnd {
            dropped: telemetry.dropped(),
            error: telemetry.shutdown().await.err(),
        },
        None => ExportEnd::default(),
    };
    Ok((value, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_export_that_lost_nothing_has_nothing_to_say() {
        assert!(ExportEnd::default().notices().is_empty());
    }

    #[test]
    fn an_export_that_lost_events_says_how_many_and_why_the_rest_failed() {
        let end = ExportEnd {
            dropped: 2,
            error: Some(anyhow::anyhow!("refused").context("cannot export")),
        };
        assert_eq!(
            end.notices(),
            [
                "[otel] 2 event(s) were not exported: the queue was full, or the export had stopped",
                "[otel] cannot export: refused",
            ]
        );
    }
}
