//! 模型层的各 HTTP provider 共用的部分：设置的检查、请求的发送、读取回应的事件流，
//! 以及每一步的失败，这些在每个这样的 provider 看来都相同。协议写什么、服务端的状态码、
//! 错误码或措辞属于哪一种失败，留在各 provider（`zx-ai-openai`、`zx-ai-anthropic`）。程序的其他
//! HTTP 客户端与它们一样经代理发送（[`client`]）。不属于 zx-agent 的 API。
//!
//! - [`settings`]：检查请求发往哪里、带哪些头部以及响应的上限
//! - [`request`]：每次请求前索取的 API key，以及等待响应
//! - [`stream`]：在上限内读取响应中每个事件的数据
//! - [`failure`]：失败的响应在状态码之外说明了什么，以及连接的失败与不以流式回应的服务端的失败
//! - `sse`：[`stream`] 用来读取的 Server-Sent Events 解析器
//! - [`client`]：provider 的客户端，以及客户端经过的、经过检查的代理，供各 provider 与程序的其他
//!   HTTP 客户端使用

pub mod client;
pub mod failure;
pub mod request;
pub mod settings;
mod sse;
pub mod stream;

pub use self::sse::DEFAULT_MAX_SSE_EVENT_BYTES;

/// 一个请求的事件流默认最多的原始字节数，含推理。
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
