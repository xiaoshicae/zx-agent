//! provider 契约，以及实现一个 provider 需要的东西（pi: packages/agent/src/types.ts）：
//! 本模块里的响应事件的有界通道，以及
//! - `api_key`：provider 用于认证的 API key（[`ApiKey`]）
//! - `end`：流的结束，不论发生了什么都以唯一一个事件结束它（[`end`]）
//! - `convert`：消息缺少某些内容或 API 不接受时，provider 改向模型 API 发送什么，以及这类 API
//!   在名字或 ID 中接受的字符
//! - `options`：provider 随每个请求记录的选项，以及把它们读回
//!
//! 契约、API key 与流的接收端也在 crate 根上。

mod api_key;
mod convert;
mod end;
mod options;

use futures::SinkExt;
use futures::channel::mpsc::{Receiver, Sender, channel};
use tokio_util::sync::CancellationToken;

pub use self::api_key::{ApiKey, ApiKeySource};
pub use self::convert::{
    EMPTY_TOOL_RESULT, MISSING_TOOL_RESULT, TOOL_IMAGES_OMITTED, USER_IMAGES_OMITTED, api_identifier, with_note,
};
pub use self::end::{Answer, Failure, end};
pub use self::options::{record_options, recorded_options};
use crate::request::Request;
use crate::stream::StreamEvent;

/// 响应因请求被取消（`StopReason::Aborted`）而结束时的错误消息，每个 provider 都这样写；措辞取自
/// pi。
pub const ABORTED_MESSAGE: &str = "Request was aborted";

/// 每个响应在生产者等待消费者之前可缓冲的事件数。
pub(crate) const STREAM_EVENT_BUFFER: usize = 64;

/// 一个流式响应的接收端，缓冲有界并有背压。
pub type EventReceiver = Receiver<StreamEvent>;

/// 一个响应的发送端。生产者等待发送完成，接收端关闭后停止。
pub type EventSender = Sender<StreamEvent>;

/// 创建 provider 使用的有界事件通道。单个发送端在共享缓冲之外还可以多持有一个正在发送的事件。
pub fn event_channel() -> (EventSender, EventReceiver) {
    channel(STREAM_EVENT_BUFFER)
}

/// 一个模型 provider。
///
/// 契约（与 pi 的 `StreamFn` 相同）：
/// - `stream` 立即返回；准备工作与 I/O 在后台任务中进行，所以要在 Tokio 运行时内调用它。
/// - 它从不 panic，也从不返回错误。每种失败都以一条 `stop_reason` 为 `Error` 或 `Aborted`
///   的消息结束流，所以 agent 循环在模型调用周围不需要错误处理。
/// - 流恰好以一个 `StreamEvent::End` 结束。其中的消息写明本 provider（[`name`](Self::name)）
///   与请求的模型；服务端报告的另一个模型写在 `response_model`。
/// - 取消 `cancel` 会以 `Aborted` 结束流，保留已生成的内容。
///
/// # 示例
///
/// 一个对每个请求都回答同样文字的 provider。面向模型 API 的 provider 把回答的每一片作为
/// [`StreamEvent::Delta`] 发出，并以 [`end`](fn@end) 结束，它也把失败或取消转成最终事件。
///
/// ```
/// use tokio_util::sync::CancellationToken;
/// use zx_ai::provider::{event_channel, send_event};
/// use zx_ai::{AssistantMessage, ContentBlock, EventReceiver, Provider, Request, StopReason, StreamEvent};
///
/// struct Canned(String);
///
/// impl Provider for Canned {
///     fn name(&self) -> &str {
///         "canned"
///     }
///
///     fn stream(&self, request: Request, _cancel: CancellationToken) -> EventReceiver {
///         let (mut tx, rx) = event_channel();
///         let content = vec![ContentBlock::Text { text: self.0.clone() }];
///         let answer = AssistantMessage::new(self.name(), &request.model, StopReason::Stop, content);
///         // 立即返回；事件由单独的任务发出。
///         tokio::spawn(async move {
///             // 消费方已离开就不需要回答。
///             let _ = send_event(&mut tx, StreamEvent::End(Box::new(answer))).await;
///         });
///         rx
///     }
/// }
///
/// // agent 这样使用它：`AgentConfig::new(Arc::new(Canned("hello".into())), "model-id")`。
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() {
/// #     use futures::StreamExt;
/// #     let request = Request::new("model-id", vec![zx_ai::Message::user("hi")]);
/// #     let events: Vec<StreamEvent> = Canned("hello".into()).stream(request, CancellationToken::new()).collect().await;
/// #     assert!(matches!(events.as_slice(), [StreamEvent::End(answer)] if answer.text() == "hello"));
/// # }
/// ```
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
    /// 开始一个请求并返回它的事件流。
    fn stream(&self, request: Request, cancel: CancellationToken) -> EventReceiver;
}

/// 供 provider 带背压地发送。消费方关闭后以 [`Failure::Closed`] 失败，发送失败只说明这一点；
/// 生产者必须停止。
pub async fn send_event(tx: &mut EventSender, event: StreamEvent) -> Result<(), Failure> {
    tx.send(event).await.map_err(|_| Failure::Closed)
}
