//! 重试的判断与退避（pi: packages/ai/src/utils/retry.ts；抖动沿用 provider-retry.ts；默认值取自
//! coding-agent/src/core/settings-defaults.ts）。
//!
//! 判断依据失败消息的 [`ProviderErrorKind`]，如该类型所述。

use std::time::Duration;

use zx_util::random::random_fraction;

use crate::{AssistantMessage, ProviderErrorKind, StopReason};

/// 失败的响应重试几次、等多久。
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// 第一次尝试之后的重试次数。0 表示不重试。
    pub max_retries: u32,
    /// 第一次重试前的延迟，之后每次翻倍。
    pub base_delay: Duration,
    /// 重试前最长的等待：更长的退避被截到这个值，
    /// 服务端要求更长的等待时不重试（[`wait_beyond_limit`](Self::wait_beyond_limit)）。
    pub max_delay: Duration,
    /// 退避中随机减去的比例上限：0.25 让每次等待最多缩短四分之一，使一起失败的客户端不会一起重试。0
    /// 表示精确等待退避时长。服务端的 `Retry-After` 保持原样。
    pub jitter: f64,
}

impl Default for RetryPolicy {
    /// 重试 3 次，基础延迟 2 秒，上限 60 秒，抖动最多四分之一。
    fn default() -> Self {
        Self {
            max_retries: 3,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
            jitter: 0.25,
        }
    }
}

impl RetryPolicy {
    /// 第 `retry` 次重试（从 1 起）前的名义延迟：`base * 2^(retry-1)`，有上限。
    fn delay(&self, retry: u32) -> Duration {
        let factor = 2u32.saturating_pow(retry.saturating_sub(1));
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }

    /// 第 `retry` 次重试前的等待：名义延迟减去抖动，或服务端的 `Retry-After`（更长时）；从不超过
    /// `max_delay`。
    pub fn delay_for(&self, retry: u32, message: &AssistantMessage) -> Duration {
        let hint = asked_wait(message).unwrap_or(Duration::ZERO);
        self.jittered(self.delay(retry)).max(hint).min(self.max_delay)
    }

    /// `message` 的服务端要求再次请求前等待的时间（`Retry-After`），比 `max_delay` 长时才有：
    /// 提前重试很可能以同样方式被拒绝，所以失败成立（pi: `maxRetryDelayMs`）。
    pub fn wait_beyond_limit(&self, message: &AssistantMessage) -> Option<Duration> {
        asked_wait(message).filter(|asked| *asked > self.max_delay)
    }

    /// `delay` 减去一个不超过 `jitter` 的随机比例；`jitter` 不是数字时不减，因为 `clamp` 会保留它，
    /// 而 `mul_f64` 会因它 panic。
    fn jittered(&self, delay: Duration) -> Duration {
        let jitter = if self.jitter.is_nan() {
            0.0
        } else {
            self.jitter.clamp(0.0, 1.0)
        };
        let share = jitter * random_fraction();
        delay.mul_f64(1.0 - share)
    }
}

/// 失败的 `message` 的服务端要求再次请求前等待的时间。
fn asked_wait(message: &AssistantMessage) -> Option<Duration> {
    message
        .provider_error
        .as_ref()
        .and_then(|error| error.retry_after_ms)
        .map(Duration::from_millis)
}

/// 结束 `message` 的失败种类：没有失败、被取消或以 provider 没有归类的方式失败时为 `None`。
fn failure_kind(message: &AssistantMessage) -> Option<ProviderErrorKind> {
    if message.stop_reason != StopReason::Error {
        return None;
    }
    message.provider_error.as_ref().map(|error| error.kind)
}

/// 再请求一次能否越过失败的响应：被限频、服务不可用、连接中断或超时的响应。其他都不重试，包括
/// provider 没有归类的失败。
pub fn is_retryable(message: &AssistantMessage) -> bool {
    match failure_kind(message) {
        Some(
            ProviderErrorKind::RateLimited
            | ProviderErrorKind::Unavailable
            | ProviderErrorKind::Transport
            | ProviderErrorKind::Timeout,
        ) => true,
        Some(
            ProviderErrorKind::ContextOverflow
            | ProviderErrorKind::AccessDenied
            | ProviderErrorKind::ApiKeyUnusable
            | ProviderErrorKind::Refused
            | ProviderErrorKind::Protocol
            | ProviderErrorKind::ResponseTooLarge
            | ProviderErrorKind::Other,
        )
        | None => false,
    }
}

/// 失败的响应是否说明请求超出了模型的上下文（[`ProviderErrorKind::ContextOverflow`]）：
/// 缩小上下文可能解决，重复请求从来不能。不检测静默溢出，即服务截断输入而不报失败的情形。
pub fn is_context_overflow(message: &AssistantMessage) -> bool {
    failure_kind(message) == Some(ProviderErrorKind::ContextOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderError;

    /// provider 报告了 `error` 的失败消息。
    fn failed(error: impl Into<ProviderError>) -> AssistantMessage {
        let mut message = AssistantMessage::failure("p", "m", StopReason::Error, "failed");
        message.provider_error = Some(error.into());
        message
    }

    /// 要求在 `retry_after_ms` 后重试，与被限频的响应所说的一样。
    fn hinted(retry_after_ms: u64) -> AssistantMessage {
        failed(ProviderError {
            status: Some(429),
            retry_after_ms: Some(retry_after_ms),
            ..ProviderError::from(ProviderErrorKind::RateLimited)
        })
    }

    fn exact() -> RetryPolicy {
        RetryPolicy {
            jitter: 0.0,
            ..RetryPolicy::default()
        }
    }

    const EVERY_KIND: [ProviderErrorKind; 11] = [
        ProviderErrorKind::RateLimited,
        ProviderErrorKind::Unavailable,
        ProviderErrorKind::Transport,
        ProviderErrorKind::Timeout,
        ProviderErrorKind::ContextOverflow,
        ProviderErrorKind::AccessDenied,
        ProviderErrorKind::ApiKeyUnusable,
        ProviderErrorKind::Refused,
        ProviderErrorKind::Protocol,
        ProviderErrorKind::ResponseTooLarge,
        ProviderErrorKind::Other,
    ];

    #[test]
    fn only_a_wait_the_server_asks_for_beyond_the_limit_ends_the_retries() {
        let policy = exact();
        assert_eq!(
            policy.wait_beyond_limit(&hinted(120_000)),
            Some(Duration::from_secs(120))
        );
        // 不超过上限时，照要求的时长等待。
        assert_eq!(policy.wait_beyond_limit(&hinted(60_000)), None);
        assert_eq!(policy.delay_for(1, &hinted(60_000)), Duration::from_secs(60));
        assert_eq!(policy.wait_beyond_limit(&failed(ProviderErrorKind::RateLimited)), None);
    }

    #[test]
    fn a_jitter_that_is_not_a_number_takes_nothing_off() {
        let policy = RetryPolicy {
            jitter: f64::NAN,
            ..RetryPolicy::default()
        };
        assert_eq!(
            policy.delay_for(1, &failed(ProviderErrorKind::Unavailable)),
            policy.delay(1)
        );
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.delay(1), Duration::from_secs(2));
        assert_eq!(policy.delay(2), Duration::from_secs(4));
        assert_eq!(policy.delay(3), Duration::from_secs(8));
        assert_eq!(policy.delay(30), Duration::from_secs(60));
    }

    #[test]
    fn jitter_shortens_a_wait_by_at_most_its_share_and_never_a_server_hint() {
        let policy = RetryPolicy::default();
        let unavailable = failed(ProviderErrorKind::Unavailable);
        let nominal = policy.delay(3);
        let mut waits = Vec::new();
        for _ in 0..64 {
            let wait = policy.delay_for(3, &unavailable);
            assert!(wait <= nominal && wait >= nominal.mul_f64(0.75), "{wait:?}");
            waits.push(wait);
        }
        assert!(waits.iter().any(|wait| *wait != nominal), "the waits vary");
        assert_eq!(policy.delay_for(1, &hinted(7000)), Duration::from_secs(7));
        assert_eq!(exact().delay_for(1, &unavailable), Duration::from_secs(2));
    }

    #[test]
    fn server_retry_hints_respect_the_configured_delay_cap() {
        let policy = exact();
        assert_eq!(policy.delay_for(1, &hinted(7000)), Duration::from_secs(7));
        assert_eq!(policy.delay_for(3, &hinted(7000)), Duration::from_secs(8));
        assert_eq!(policy.delay_for(1, &hinted(120_000)), policy.max_delay);
    }

    #[test]
    fn only_rate_limits_unavailability_lost_connections_and_timeouts_are_retried() {
        let retried: Vec<ProviderErrorKind> = EVERY_KIND
            .into_iter()
            .filter(|kind| is_retryable(&failed(*kind)))
            .collect();
        assert_eq!(
            retried,
            [
                ProviderErrorKind::RateLimited,
                ProviderErrorKind::Unavailable,
                ProviderErrorKind::Transport,
                ProviderErrorKind::Timeout
            ]
        );
    }

    #[test]
    fn only_a_context_overflow_is_one() {
        let overflows: Vec<ProviderErrorKind> = EVERY_KIND
            .into_iter()
            .filter(|kind| is_context_overflow(&failed(*kind)))
            .collect();
        assert_eq!(overflows, [ProviderErrorKind::ContextOverflow]);
    }

    #[test]
    fn a_cancelled_or_unclassified_failure_is_neither_retried_nor_an_overflow() {
        for kind in [ProviderErrorKind::Unavailable, ProviderErrorKind::ContextOverflow] {
            let mut cancelled = failed(kind);
            cancelled.stop_reason = StopReason::Aborted;
            assert!(!is_retryable(&cancelled), "{kind:?}");
            assert!(!is_context_overflow(&cancelled), "{kind:?}");
        }
        let unclassified = AssistantMessage::failure("p", "m", StopReason::Error, "HTTP 503: overloaded");
        assert!(!is_retryable(&unclassified));
        assert!(!is_context_overflow(&unclassified));
    }
}
