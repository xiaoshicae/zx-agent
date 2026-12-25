//! 测试用的脚本化 provider（pi: packages/ai/src/providers/faux.ts）。不联网，不需要 key。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use zx_util::sync::lock;

use crate::provider::{Failure, end};
use crate::{
    AssistantMessage, ContentBlock, Delta, Deltas, Provider, ProviderError, ProviderErrorKind, Request, StopReason,
    ToolCall, Usage,
};

/// 一个脚本化的响应。
pub enum FauxStep {
    /// 以流发出这些块，然后以 `stop` 结束。
    Respond {
        blocks: Vec<ContentBlock>,
        stop: StopReason,
    },
    /// 在开始流式输出前失败，与 provider 报告请求失败的方式相同：`provider_error` 说明是哪种失败，
    /// 它决定运行是重试还是做摘要；`error_message` 是失败的文字。
    Fail {
        provider_error: ProviderError,
        error_message: String,
    },
    /// 等到被取消，然后以 `Aborted` 结束。
    Hang,
    /// 根据请求决定这一步，用于回答必须引用请求里的内容的情形，例如摘要请求提供的条目 ID。
    Compute(Box<dyn FnOnce(&Request) -> FauxStep + Send>),
}

impl FauxStep {
    /// 以文字回答并停止。
    pub fn text(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Stop,
        }
    }

    /// 以在输出 token 上限处被截断的文字回答。
    pub fn truncated(text: impl Into<String>) -> Self {
        FauxStep::Respond {
            blocks: vec![ContentBlock::Text { text: text.into() }],
            stop: StopReason::Length,
        }
    }

    /// 在开始流式输出前失败，`provider_error` 是一个
    /// [`ProviderErrorKind`] 或完整的 [`ProviderError`]，错误文字为
    /// `error_message`。
    pub fn fail(provider_error: impl Into<ProviderError>, error_message: impl Into<String>) -> Self {
        FauxStep::Fail {
            provider_error: provider_error.into(),
            error_message: error_message.into(),
        }
    }

    /// 请求一个工具调用。
    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::tool_calls(vec![(id, name, arguments)])
    }

    /// 请求到达时根据请求决定这一步。
    pub fn compute(answer: impl FnOnce(&Request) -> FauxStep + Send + 'static) -> Self {
        FauxStep::Compute(Box::new(answer))
    }

    /// 请求多个工具调用，每个以 `(id, name, arguments)` 给出。
    pub fn tool_calls(calls: Vec<(&str, &str, Value)>) -> Self {
        FauxStep::Respond {
            blocks: calls
                .into_iter()
                .map(|(id, name, arguments)| {
                    ContentBlock::ToolCall(ToolCall {
                        id: id.to_string(),
                        name: name.to_string(),
                        arguments,
                        arguments_error: None,
                    })
                })
                .collect(),
            stop: StopReason::ToolUse,
        }
    }
}

/// 按脚本回放步骤的 provider，每个请求一步，并记录每个请求。
pub struct FauxProvider {
    steps: Mutex<VecDeque<FauxStep>>,
    requests: Mutex<Vec<Request>>,
}

impl FauxProvider {
    /// 创建一个按顺序以 `steps` 回答请求的 provider。超出脚本的请求以错误消息失败。
    pub fn new(steps: impl IntoIterator<Item = FauxStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into_iter().collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// 到目前为止收到的请求，按顺序排列。
    pub fn requests(&self) -> Vec<Request> {
        lock(&self.requests).clone()
    }

    /// 尚未用到的脚本步骤。
    pub fn remaining(&self) -> usize {
        lock(&self.steps).len()
    }
}

#[async_trait]
impl Provider for FauxProvider {
    fn name(&self) -> &str {
        "faux"
    }

    async fn answer(&self, request: Request, mut deltas: Deltas, cancel: CancellationToken) -> AssistantMessage {
        let started = Instant::now();
        let mut answer = AssistantMessage::new("faux", &request.model, StopReason::Stop, Vec::new());
        // 先取出来，让锁在计算步骤运行前释放。
        let mut step = lock(&self.steps).pop_front();
        while let Some(FauxStep::Compute(compute)) = step {
            step = Some(compute(&request));
        }
        lock(&self.requests).push(request);
        let outcome = play(step, &mut answer, &cancel, &mut deltas).await;
        end(outcome, answer, started)
    }
}

/// 按 `step` 作答：增量经 `deltas` 送出，内容写进 `answer`；得出回答怎样结束。
async fn play(
    step: Option<FauxStep>,
    answer: &mut AssistantMessage,
    cancel: &CancellationToken,
    deltas: &mut Deltas,
) -> Result<StopReason, Failure> {
    match step {
        Some(FauxStep::Respond { blocks, stop }) => {
            for delta in blocks.iter().flat_map(deltas_for) {
                deltas.send(delta).await;
            }
            answer.content = blocks;
            answer.usage = Usage {
                input: 10,
                output: 5,
                total_tokens: 15,
                ..Usage::default()
            };
            if cancel.is_cancelled() {
                return Err(Failure::Aborted);
            }
            Ok(stop)
        }
        Some(FauxStep::Fail {
            provider_error,
            error_message,
        }) => Err(Failure::Error {
            provider_error,
            error_message,
        }),
        Some(FauxStep::Hang) => {
            cancel.cancelled().await;
            Err(Failure::Aborted)
        }
        // `answer` 已把计算步骤换成它算出的那一步。
        Some(FauxStep::Compute(_)) | None => Err(Failure::error(
            ProviderErrorKind::Other,
            "faux provider: no scripted response left",
        )),
    }
}

fn deltas_for(block: &ContentBlock) -> Vec<Delta> {
    match block {
        ContentBlock::Text { text } => vec![Delta::Text { text: text.clone() }],
        ContentBlock::Thinking { thinking, .. } => vec![Delta::Thinking { text: thinking.clone() }],
        ContentBlock::ToolCall(ToolCall {
            id, name, arguments, ..
        }) => vec![
            Delta::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
            },
            Delta::ToolCallArgs {
                id: id.clone(),
                text: arguments.to_string(),
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;

    fn request() -> Request {
        Request::new("m", vec![])
    }

    /// `provider` 对一个请求送出的增量与它的回答。
    async fn asked(provider: &FauxProvider) -> (Vec<Delta>, AssistantMessage) {
        let (deltas, pieces) = Deltas::channel();
        let answer = provider.answer(request(), deltas, CancellationToken::new());
        tokio::join!(pieces.collect(), answer)
    }

    #[tokio::test]
    async fn a_scripted_answer_is_returned_after_its_deltas() {
        let provider = FauxProvider::new([FauxStep::text("hi")]);
        let (deltas, answer) = asked(&provider).await;
        assert!(matches!(deltas.as_slice(), [Delta::Text { .. }]), "{deltas:?}");
        assert_eq!(answer.text(), "hi");
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_computed_step_answers_from_the_request() {
        let provider = FauxProvider::new([FauxStep::compute(|request| {
            FauxStep::text(format!("answer for {}", request.model))
        })]);
        let (_, answer) = asked(&provider).await;
        assert_eq!(answer.text(), "answer for m");
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_scripted_failure_ends_with_its_error_and_text() {
        let provider = FauxProvider::new([FauxStep::fail(
            crate::ProviderErrorKind::RateLimited,
            "HTTP 429: slow down",
        )]);
        let (deltas, answer) = asked(&provider).await;
        assert!(deltas.is_empty(), "{deltas:?}");
        assert_eq!(answer.stop_reason, StopReason::Error);
        assert_eq!(answer.error_message.as_deref(), Some("HTTP 429: slow down"));
        assert_eq!(
            answer.provider_error,
            Some(crate::ProviderErrorKind::RateLimited.into())
        );
    }

    #[tokio::test]
    async fn requests_beyond_the_script_fail() {
        let provider = FauxProvider::new(Vec::<FauxStep>::new());
        let (_, answer) = asked(&provider).await;
        assert_eq!(answer.stop_reason, StopReason::Error);
    }

    #[tokio::test]
    async fn a_burst_larger_than_the_buffer_keeps_every_delta_and_the_final_message() {
        let count = crate::provider::DELTA_BUFFER * 3;
        let blocks = (0..count).map(|_| ContentBlock::Text { text: "x".into() }).collect();
        let provider = FauxProvider::new([FauxStep::Respond {
            blocks,
            stop: StopReason::Stop,
        }]);
        let (deltas, answer) = asked(&provider).await;
        assert_eq!(deltas.len(), count);
        assert_eq!(
            (answer.stop_reason, answer.text()),
            (StopReason::Stop, "x".repeat(count))
        );
    }
}
