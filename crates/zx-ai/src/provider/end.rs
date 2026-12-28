//! 请求怎样结束：为什么没有得到完整的回答（[`Failure`]），以及把它写进回答的 [`end`]。

use std::time::Instant;

use zx_util::time::duration_ms;

use crate::error::ProviderError;
use crate::message::{AssistantMessage, StopReason};

/// 响应因请求被取消而结束时的错误消息，措辞取自 pi。
const ABORTED_MESSAGE: &str = "Request was aborted";

/// 请求为什么没有以完整的回答结束。
#[derive(Debug)]
pub enum Failure {
    /// 调用方取消了请求。
    Aborted,
    /// 请求失败，带上失败的归类与消息的文字。
    Error {
        provider_error: ProviderError,
        error_message: String,
    },
}

impl Failure {
    /// 失败的请求：`provider_error` 是完整的 [`ProviderError`] 或只是它的种类，另有消息的文字。
    pub fn error(provider_error: impl Into<ProviderError>, error_message: impl Into<String>) -> Self {
        Self::Error {
            provider_error: provider_error.into(),
            error_message: error_message.into(),
        }
    }
}

/// 到目前为止收到的 `answer`，填上它怎样结束：停止的原因或请求为什么失败（`outcome`），以及从
/// `started` 算起的耗时。
pub fn end(outcome: Result<StopReason, Failure>, mut answer: AssistantMessage, started: Instant) -> AssistantMessage {
    match outcome {
        Ok(stop_reason) => answer.stop_reason = stop_reason,
        Err(Failure::Aborted) => {
            answer.stop_reason = StopReason::Aborted;
            answer.error_message = Some(ABORTED_MESSAGE.to_string());
        }
        Err(Failure::Error {
            provider_error,
            error_message,
        }) => {
            answer.stop_reason = StopReason::Error;
            answer.error_message = Some(error_message);
            answer.provider_error = Some(provider_error);
        }
    }
    answer.duration_ms = Some(duration_ms(started.elapsed()));
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::ContentBlock;

    #[test]
    fn a_cancelled_request_ends_with_the_content_streamed_so_far() {
        let content = vec![ContentBlock::Text { text: "so far".into() }];
        let answer = AssistantMessage::new("p", "m", StopReason::Stop, content);
        let message = end(Err(Failure::Aborted), answer, Instant::now());
        assert_eq!(
            (message.stop_reason, message.failure_reason(), message.text().as_str()),
            (StopReason::Aborted, ABORTED_MESSAGE, "so far")
        );
    }
}
