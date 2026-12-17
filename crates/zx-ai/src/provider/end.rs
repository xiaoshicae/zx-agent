//! provider 流的结束：请求为什么没有以完整的回答结束（[`Failure`]），provider
//! 如何处理已收到的回答（[`Answer`]），以及不论发生了什么 [`end`] 都会发出的唯一一个最终事件。

use std::time::Instant;

use zx_util::time::duration_ms;

use super::{ABORTED_MESSAGE, EventSender, send_event};
use crate::error::{ProviderError, ProviderErrorKind};
use crate::message::{AssistantMessage, StopReason};
use crate::stream::StreamEvent;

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

/// provider 如何处理到目前为止流式收到的回答。
pub trait Answer {
    /// 完整的消息。流没有说明回答如何结束就结束时失败，[`end`] 把这种情况报告为中途断开。
    fn finish(&self) -> Result<AssistantMessage, String>;

    /// 到目前为止的消息，以 `stop_reason` 结束，不带错误：失败时由 [`end`] 加上错误。
    fn message(&self, stop_reason: StopReason) -> AssistantMessage;
}

/// 以 `outcome` 从 `answer` 得出的消息结束 provider 的流，耗时从 `started` 算起：要么是完整的消息，
/// 要么是到目前为止的回答加上结束它的原因，保留失败前流式收到的内容。消费方已离开时什么也不发送。
pub async fn end(outcome: Result<(), Failure>, answer: &impl Answer, started: Instant, tx: &mut EventSender) {
    let mut message = match outcome {
        // 没有说明回答如何结束就结束的流是中途断开了，例如被网关或代理切断：
        // 再请求一次可能得到完整的回答（pi: `connection.?closed`）。
        Ok(()) => answer.finish().unwrap_or_else(|error| AssistantMessage {
            error_message: Some(error),
            provider_error: Some(ProviderErrorKind::Transport.into()),
            ..answer.message(StopReason::Error)
        }),
        Err(Failure::Aborted) => AssistantMessage {
            error_message: Some(ABORTED_MESSAGE.to_string()),
            ..answer.message(StopReason::Aborted)
        },
        Err(Failure::Closed) => return,
        Err(Failure::Error {
            provider_error,
            error_message,
        }) => AssistantMessage {
            error_message: Some(error_message),
            provider_error: Some(provider_error),
            ..answer.message(StopReason::Error)
        },
    };
    message.duration_ms = Some(duration_ms(started.elapsed()));
    // 消费方关闭后，最终事件就没有人可以报告了。
    let _ = send_event(tx, StreamEvent::End(Box::new(message))).await;
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::message::ContentBlock;
    use crate::provider::event_channel;

    /// 流式发来了一些文字、却没有说明如何结束的回答。
    struct Partial;

    impl Answer for Partial {
        fn finish(&self) -> Result<AssistantMessage, String> {
            Err("the stream ended without a finish reason".into())
        }

        fn message(&self, stop_reason: StopReason) -> AssistantMessage {
            let content = vec![ContentBlock::Text { text: "so far".into() }];
            AssistantMessage::new("p", "m", stop_reason, content)
        }
    }

    /// 以 `outcome` 结束流时发出的事件。
    async fn ended(outcome: Result<(), Failure>) -> Vec<StreamEvent> {
        let (mut tx, rx) = event_channel();
        end(outcome, &Partial, Instant::now(), &mut tx).await;
        drop(tx);
        rx.collect().await
    }

    #[tokio::test]
    async fn a_stream_that_never_says_how_the_answer_ended_broke_off() {
        let events = ended(Ok(())).await;
        let [StreamEvent::End(message)] = events.as_slice() else {
            panic!("{events:?}");
        };
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.provider_error, Some(ProviderErrorKind::Transport.into()));
        assert!(message.duration_ms.is_some());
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
