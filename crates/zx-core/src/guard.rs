//! 守护内核对宿主代码的调用：宿主代码看到的运行取消，以及对钩子、策略与摘要器调用的约束。

use std::fmt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

use futures::FutureExt;
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

/// 宿主代码看到的运行取消：钩子或策略可以等待它、检查它，并为自己的工作派生一个取消令牌，
/// 但不能取消运行，只有运行的调用方能取消。
///
/// ```compile_fail
/// fn stop(ctx: &zx_core::hooks::HookContext) {
///     ctx.cancel.cancel();
/// }
/// ```
#[derive(Clone, Debug)]
pub struct CancelSignal(CancellationToken);

impl CancelSignal {
    pub(crate) fn new(token: CancellationToken) -> Self {
        Self(token)
    }

    /// 运行是否已被取消。
    pub fn is_cancelled(&self) -> bool {
        self.0.is_cancelled()
    }

    /// 运行被取消时完成。
    pub fn cancelled(&self) -> WaitForCancellationFuture<'_> {
        self.0.cancelled()
    }

    /// 随运行一起取消的令牌，供宿主代码自己的工作使用；取消它只停止那项工作。
    pub fn child_token(&self) -> CancellationToken {
        self.0.child_token()
    }

    /// 运行自己的取消令牌，供等待宿主代码的内核使用。
    pub(crate) fn token(&self) -> &CancellationToken {
        &self.0
    }
}

/// 受约束的调用为什么没有拿到值就结束了。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// 调用没有在这段时间内完成。
    TimedOut(Duration),
    Panicked,
    /// 调用运行期间运行被取消。
    Cancelled,
}

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut(timeout) => write!(formatter, "timed out after {timeout:?}"),
            Self::Panicked => formatter.write_str("panicked"),
            Self::Cancelled => formatter.write_str("was cancelled"),
        }
    }
}

/// 调用就绪与运行被取消同时发生时，以哪个为准。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// 以取消为准：丢弃调用的值。用于做出决定或改变状态的调用，被取消的运行不能依据它们行事。
    Cancellation,
    /// 以调用的值为准。用于观察者，它们仍能看到被取消运行的最后几个事件。
    Completion,
}

/// 等待 `future`，受 `timeout` 与 `cancel` 约束。panic、超时与取消各自以对应的 [`Stopped`]
/// 结束等待。
pub(crate) async fn bounded<T>(
    future: impl Future<Output = T>,
    timeout: Duration,
    cancel: &CancellationToken,
    priority: Priority,
) -> Result<T, Stopped> {
    let guarded = tokio::time::timeout(timeout, AssertUnwindSafe(future).catch_unwind());
    tokio::pin!(guarded);
    let result = match priority {
        Priority::Completion => tokio::select! {
            biased;
            result = &mut guarded => Some(result),
            () = cancel.cancelled() => None,
        },
        Priority::Cancellation => tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            result = &mut guarded => Some(result),
        },
    };
    match result {
        Some(Ok(Ok(value))) => Ok(value),
        Some(Ok(Err(_))) => Err(Stopped::Panicked),
        Some(Err(_)) => Err(Stopped::TimedOut(timeout)),
        None => Err(Stopped::Cancelled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_finished_call_gives_its_value() {
        let value = bounded(async { 7 }, LONG, &CancellationToken::new(), Priority::Cancellation).await;
        assert_eq!(value, Ok(7));
    }

    #[tokio::test]
    async fn a_panic_is_caught() {
        let stopped = bounded(
            async { panic!("host bug") },
            LONG,
            &CancellationToken::new(),
            Priority::Cancellation,
        )
        .await;
        assert_eq!(stopped, Err::<(), _>(Stopped::Panicked));
    }

    #[tokio::test]
    async fn a_pending_call_is_bounded_by_its_timeout() {
        let timeout = Duration::from_millis(1);
        let stopped = bounded(
            std::future::pending::<()>(),
            timeout,
            &CancellationToken::new(),
            Priority::Cancellation,
        )
        .await;
        assert_eq!(stopped, Err(Stopped::TimedOut(timeout)));
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_pending_call_before_its_timeout() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let stopped = bounded(std::future::pending::<()>(), LONG, &cancel, Priority::Cancellation).await;
        assert_eq!(stopped, Err(Stopped::Cancelled));
    }

    #[tokio::test]
    async fn a_ready_call_and_a_cancelled_run_follow_the_priority() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            bounded(async { 1 }, LONG, &cancel, Priority::Cancellation).await,
            Err(Stopped::Cancelled)
        );
        assert_eq!(bounded(async { 1 }, LONG, &cancel, Priority::Completion).await, Ok(1));
    }

    #[test]
    fn a_stop_reads_as_the_end_of_a_sentence_about_the_call() {
        assert_eq!(
            Stopped::TimedOut(Duration::from_millis(250)).to_string(),
            "timed out after 250ms"
        );
        assert_eq!(Stopped::Panicked.to_string(), "panicked");
        assert_eq!(Stopped::Cancelled.to_string(), "was cancelled");
    }
}
