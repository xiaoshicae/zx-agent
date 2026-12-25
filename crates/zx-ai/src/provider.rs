//! provider 契约，以及请求与实现一个 provider 需要的东西（pi: packages/agent/src/types.ts）：
//! 本模块里请求它的 [`ask`] 与送出增量的有界通道，以及
//! - `api_key`：provider 用于认证的 API key（[`ApiKey`]）
//! - `end`：请求怎样结束，都写进回答（[`end`](fn@end)）
//! - `convert`：消息缺少某些内容或 API 不接受时，provider 改向模型 API 发送什么，以及这类 API
//!   在名字或 ID 中接受的字符
//! - `options`：provider 随每个请求记录的选项，以及把它们读回
//!
//! 契约、API key 与增量的通道也在 crate 根上。

mod api_key;
mod convert;
mod end;
mod options;

use async_trait::async_trait;
use futures::SinkExt;
use futures::channel::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::CancellationToken;

pub use self::api_key::{ApiKey, ApiKeySource};
pub use self::convert::{
    EMPTY_TOOL_RESULT, MISSING_TOOL_RESULT, TOOL_IMAGES_OMITTED, USER_IMAGES_OMITTED, api_identifier, with_note,
};
pub use self::end::{Failure, end};
pub use self::options::{record_options, recorded_options};
use crate::message::AssistantMessage;
use crate::request::Request;
use crate::stream::Delta;

/// 每个回答在 provider 等待读取方之前可缓冲的增量数。
pub(crate) const DELTA_BUFFER: usize = 64;

/// 请求 `provider`：得出回答的 future，以及它边到达边送出的增量，回答返回时结束。
/// 两者要同时读：增量没人取走时，provider 会等。只要回答时，丢弃增量这一端。
pub fn ask(
    provider: &dyn Provider,
    request: Request,
    cancel: CancellationToken,
) -> (impl Future<Output = AssistantMessage>, Receiver<Delta>) {
    let (sender, pieces) = channel(DELTA_BUFFER);
    let mut deltas = Deltas(sender);
    // 通道归这个 future 所有，回答返回时随它放下。
    let answer = async move { provider.answer(request, &mut deltas, cancel).await };
    (answer, pieces)
}

/// provider 送出回答增量的一端，缓冲有界并有背压。
pub struct Deltas(Sender<Delta>);

impl Deltas {
    /// 送出回答的下一片，读取方跟不上时等待。
    pub async fn send(&mut self, delta: Delta) {
        // 读取方不再听时丢弃：回答仍由 `Provider::answer` 返回。
        let _ = self.0.send(delta).await;
    }
}

/// 一个模型 provider（pi: `StreamFn`）。
#[async_trait]
pub trait Provider: Send + Sync {
    /// 记录在 assistant 消息上以及随每个请求记录的名字。不能为空白：会话不会以空白的名字记录请求，
    /// 所以内核拒绝没有名字的 provider。
    fn name(&self) -> &str;
    /// 本 provider 把请求转换为线上格式时依据的选项，随每个请求记录（`providerOptions`），
    /// 以便请求审计重建请求体。从不包含认证、头部或凭据。为 null 时自定义的线上转换无法还原；
    /// 会话仍然记录完整的、与 provider 无关的 Request。
    fn provider_options(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// 请求模型并返回它的回答，到达的每一片先经 `deltas` 送出。调用方经 [`ask`] 请求它。
    ///
    /// 没有错误可返回：失败的回答以 `Error` 停止，`cancel` 取消的以 `Aborted` 停止并保留已生成的内容
    /// （[`end`](fn@end)）。回答写明本 provider（[`name`](Self::name)）与请求的模型；
    /// 服务端报告的另一个模型写在 `response_model`。
    ///
    /// 返回的 future 被丢弃就是放弃了请求，例如摘要超时：为它另起的任务要随之停下。
    ///
    /// # 示例
    ///
    /// 一个对每个请求都回答同样文字的 provider：
    ///
    /// ```
    /// use tokio_util::sync::CancellationToken;
    /// use zx_ai::provider::Deltas;
    /// use zx_ai::{AssistantMessage, ContentBlock, Provider, Request, StopReason};
    ///
    /// struct Canned(String);
    ///
    /// #[async_trait::async_trait]
    /// impl Provider for Canned {
    ///     fn name(&self) -> &str {
    ///         "canned"
    ///     }
    ///
    ///     async fn answer(
    ///         &self,
    ///         request: Request,
    ///         _deltas: &mut Deltas,
    ///         _cancel: CancellationToken,
    ///     ) -> AssistantMessage {
    ///         let content = vec![ContentBlock::Text { text: self.0.clone() }];
    ///         AssistantMessage::new(self.name(), &request.model, StopReason::Stop, content)
    ///     }
    /// }
    ///
    /// // agent 这样使用它：`AgentConfig::new(Arc::new(Canned("hello".into())), "model-id")`。
    /// # #[tokio::main(flavor = "current_thread")]
    /// # async fn main() {
    /// #     let request = Request::new("model-id", vec![zx_ai::Message::user("hi")]);
    /// #     let canned = Canned("hello".into());
    /// #     let (answer, _) = zx_ai::provider::ask(&canned, request, CancellationToken::new());
    /// #     assert_eq!(answer.await.text(), "hello");
    /// # }
    /// ```
    async fn answer(&self, request: Request, deltas: &mut Deltas, cancel: CancellationToken) -> AssistantMessage;
}
