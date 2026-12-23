//! provider 流的结束：请求为什么没有以完整的回答结束（[`Failure`]），以及不论发生了什么 [`end`]
//! 都会发出的唯一一个最终事件。

use std::time::Instant;

use zx_util::time::duration_ms;

use super::{EventSender, send_event};
use crate::error::ProviderError;
use crate::message::{AssistantMessage, StopReason};
use crate::stream::StreamEvent;

/// 响应因请求被取消而结束时的错误消息，措辞取自 pi。
const ABORTED_MESSAGE: &str = "Request was aborted";

/// 请求为什么没有以完整的回答结束。
#[derive(Debug)]
pub enum Failure {
    /// 调用方取消了请求。
    Aborted,
    /// 流的消费方已离开，没有人可以报告了。
    Closed,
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

/// 以 `outcome` 结束 provider 的流：回答停止的原因，或请求为什么失败。`answer` 是到目前为止收到的回答，
/// 失败时也保留；它的停止原因与错误由这里填写，耗时从 `started` 算起。消费方已离开时什么也不发送。
pub async fn end(
    outcome: Result<StopReason, Failure>,
    mut answer: AssistantMessage,
    started: Instant,
    tx: &mut EventSender,
) {
    match outcome {
        Ok(stop_reason) => answer.stop_reason = stop_reason,
        Err(Failure::Aborted) => {
            answer.stop_reason = StopReason::Aborted;
            answer.error_message = Some(ABORTED_MESSAGE.to_string());
        }
        Err(Failure::Closed) => return,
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
    // 消费方关闭后，最终事件就没有人可以报告了。
    let _ = send_event(tx, StreamEvent::End(Box::new(answer))).await;
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::message::ContentBlock;
    use crate::provider::event_channel;

    /// 收到 "so far" 之后以 `outcome` 结束流时发出的事件。
    async fn ended(outcome: Result<StopReason, Failure>) -> Vec<StreamEvent> {
        let (mut tx, rx) = event_channel();
        let content = vec![ContentBlock::Text { text: "so far".into() }];
        let answer = AssistantMessage::new("p", "m", StopReason::Stop, content);
        end(outcome, answer, Instant::now(), &mut tx).await;
        drop(tx);
        rx.collect().await
    }

    #[tokio::test]
    async fn a_cancelled_request_ends_with_the_content_streamed_so_far() {
        let events = ended(Err(Failure::Aborted)).await;
        let [StreamEvent::End(message)] = events.as_slice() else {
            panic!("{events:?}");
        };
        assert_eq!(
            (message.stop_reason, message.failure_reason(), message.text().as_str()),
            (StopReason::Aborted, ABORTED_MESSAGE, "so far")
        );
    }

    #[tokio::test]
    async fn nothing_is_sent_to_a_consumer_that_went_away() {
        assert!(ended(Err(Failure::Closed)).await.is_empty());
    }
}
