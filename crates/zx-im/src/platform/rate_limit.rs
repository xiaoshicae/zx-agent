//! 平台的限频：被限频的调用等多久再试（[`RateLimitWaits`]），以及控制发往一个聊天的节奏，
//! 使它不被限频（[`Pacer`]）。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::header::{AsHeaderName, HeaderMap};
use tokio::time::Instant;
use zx_util::sync::lock;

use crate::{ErrorReport, ImError};

/// 被限频的调用按平台要求的时长等待后重试的次数。
pub(super) const RATE_LIMIT_RETRIES: u32 = 3;
/// 一次调用（含重试）为限频总共最多等待的时长：短于服务等待一次通道调用的时长（30 秒，
/// 服务在编译期断言这一点），这样平台持续限频的调用会以被限频失败，并说明被要求等多久，
/// 而不是以耗时过长失败。Slack 的限额按分钟计（Rate limits，“Tiers”）：更长的等待留给之后的调用，
/// 而不是这一次。
pub(crate) const RATE_LIMIT_BUDGET: Duration = Duration::from_secs(20);
/// 限频回应没有说明要等多久时的等待时长。
const UNSAID_RATE_LIMIT_WAIT: Duration = Duration::from_secs(1);

/// 回应的头部要求被限频的调用等待多久。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AskedWait {
    /// 头部给出的整秒数。
    Secs(Duration),
    /// 没有这个头部。
    Unsaid,
    /// 不是整秒数的头部，保留其原文。
    Unreadable(String),
}

/// 带 `headers` 的回应在头部 `name` 中要求被限频的调用等待多久。
pub(super) fn asked_wait(headers: &HeaderMap, name: impl AsHeaderName) -> AskedWait {
    let Some(value) = headers.get(name) else {
        return AskedWait::Unsaid;
    };
    let text = String::from_utf8_lossy(value.as_bytes());
    match text.trim().parse() {
        Ok(secs) => AskedWait::Secs(Duration::from_secs(secs)),
        Err(_) => AskedWait::Unreadable(text.into_owned()),
    }
}

/// 一次平台调用为限频所做的等待：每次按平台要求的时长，平台没说时等一秒，最多 `retries` 次，
/// 总共不超过 [`RATE_LIMIT_BUDGET`]。
pub(super) struct RateLimitWaits {
    retries: u32,
    taken: u32,
    waited: Duration,
}

impl RateLimitWaits {
    /// 最多可为限频等待 `retries` 次的调用的等待。
    pub(super) fn new(retries: u32) -> Self {
        Self {
            retries,
            taken: 0,
            waited: Duration::ZERO,
        }
    }

    /// 刚被限频的调用 `what` 按平台的要求 `asked` 重试前的等待；调用不能再等时，返回它失败的原因。
    /// 读不出的等待时长经 `on_error` 报告，按一秒处理。
    pub(super) fn next(&mut self, asked: AskedWait, what: &str, on_error: &ErrorReport) -> Result<Duration, String> {
        let wait = match asked {
            AskedWait::Secs(wait) => wait,
            AskedWait::Unsaid => UNSAID_RATE_LIMIT_WAIT,
            AskedWait::Unreadable(written) => {
                let unreadable = format!(
                    "{what}: rate limited, with a wait that is no whole number of seconds ({written:?}); taken as {}s",
                    UNSAID_RATE_LIMIT_WAIT.as_secs()
                );
                on_error(&ImError::Transport(unreadable));
                UNSAID_RATE_LIMIT_WAIT
            }
        };
        if self.taken == self.retries {
            return Err(match self.taken {
                0 => "rate limited".to_string(),
                taken => format!("rate limited again after waiting {taken} times"),
            });
        }
        if self.waited + wait > RATE_LIMIT_BUDGET {
            return Err(format!(
                "rate limited, for {}s: longer than a call waits ({}s in all)",
                wait.as_secs(),
                RATE_LIMIT_BUDGET.as_secs()
            ));
        }
        self.taken += 1;
        self.waited += wait;
        Ok(wait)
    }
}

/// 每个聊天下次可以发消息的时间，用于限定每个聊天每秒发多少条的平台。
/// 并发的发送在锁内预订自己的轮次，在锁外等待。
pub(super) struct Pacer {
    interval: Duration,
    next: Mutex<HashMap<String, Instant>>,
}

impl Pacer {
    /// 发往同一个聊天的消息至少间隔 `interval`。
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Mutex::default(),
        }
    }

    /// 等待下一个向 `chat` 发消息的轮次。轮次比一次调用为限频等待的时长（[`RATE_LIMIT_BUDGET`]）
    /// 还远时立即失败，不占轮次：否则服务会先不再等这次发送，
    /// 而为它占下的轮次会把之后发往这个聊天的每条消息都往后推，直到一条也发不出去。
    pub(super) async fn turn(&self, chat: &str) -> Result<(), ImError> {
        let at = {
            let mut next = lock(&self.next);
            let now = Instant::now();
            let at = next.get(chat).copied().filter(|at| *at > now).unwrap_or(now);
            if at - now > RATE_LIMIT_BUDGET {
                return Err(ImError::Transport(format!(
                    "rate limited: chat {chat} has more posts waiting than a call waits out ({}s)",
                    RATE_LIMIT_BUDGET.as_secs()
                )));
            }
            next.insert(chat.to_string(), at + self.interval);
            at
        };
        tokio::time::sleep_until(at).await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use reqwest::header::{HeaderValue, RETRY_AFTER};

    use super::*;

    #[tokio::test]
    async fn a_turn_further_away_than_a_call_waits_is_answered_at_once() {
        let pacer = Pacer::new(Duration::from_secs(1));
        // 服务不再等待的发送（如超时后那样），每个都已占了轮次。
        for _ in 0..=RATE_LIMIT_BUDGET.as_secs() {
            let _ = tokio::time::timeout(Duration::ZERO, pacer.turn("c")).await;
        }
        let next = tokio::time::timeout(Duration::from_millis(100), pacer.turn("c")).await;
        let error = next.expect("answered at once").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("rate limited: chat c has more posts waiting"),
            "{error}"
        );
    }

    /// `Retry-After` 为 `value` 或没有该头部的回应所要求的等待。
    fn retry_after(value: Option<HeaderValue>) -> AskedWait {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(RETRY_AFTER, value);
        }
        asked_wait(&headers, RETRY_AFTER)
    }

    fn secs(secs: u64) -> AskedWait {
        AskedWait::Secs(Duration::from_secs(secs))
    }

    #[test]
    fn a_rate_limit_wait_is_the_whole_seconds_the_platform_names() {
        assert_eq!(retry_after(Some(HeaderValue::from_static("5"))), secs(5));
        assert_eq!(retry_after(Some(HeaderValue::from_static(" 5 "))), secs(5));
        assert_eq!(retry_after(None), AskedWait::Unsaid);
        assert_eq!(
            retry_after(Some(HeaderValue::from_static("1.5"))),
            AskedWait::Unreadable("1.5".into())
        );
        // 只有指定名字的头部才算数。
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(asked_wait(&headers, "x-reset"), AskedWait::Unsaid);
    }

    #[test]
    fn a_call_waits_as_asked_within_its_budget_and_its_retries() {
        let readable: ErrorReport = Arc::new(|error: &ImError| panic!("{error}"));
        let mut waits = RateLimitWaits::new(3);
        assert_eq!(waits.next(secs(5), "call", &readable), Ok(Duration::from_secs(5)));
        assert_eq!(
            waits.next(AskedWait::Unsaid, "call", &readable),
            Ok(Duration::from_secs(1))
        );
        // 5 + 1 + 15 会超出 20 秒的预算。
        assert_eq!(
            waits.next(secs(15), "call", &readable),
            Err("rate limited, for 15s: longer than a call waits (20s in all)".into())
        );
        assert_eq!(waits.next(secs(14), "call", &readable), Ok(Duration::from_secs(14)));
        assert_eq!(
            waits.next(secs(0), "call", &readable),
            Err("rate limited again after waiting 3 times".into())
        );
        assert_eq!(
            RateLimitWaits::new(0).next(secs(0), "call", &readable),
            Err("rate limited".into())
        );
    }

    #[test]
    fn a_wait_that_cannot_be_read_is_reported_and_taken_as_a_second() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reports);
        let on_error: ErrorReport = Arc::new(move |error: &ImError| lock(&seen).push(error.to_string()));
        let mut waits = RateLimitWaits::new(3);

        let wait = waits.next(AskedWait::Unreadable("soon".into()), "slack chat.update", &on_error);

        assert_eq!(wait, Ok(Duration::from_secs(1)));
        let reports = lock(&reports);
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0].contains("slack chat.update") && reports[0].contains("\"soon\""),
            "{reports:?}"
        );
    }
}
