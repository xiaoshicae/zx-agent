//! 模型层的各 HTTP provider 共用的部分：设置的检查、请求的发送、读取回应的事件流，
//! 以及每一步的失败，这些在每个这样的 provider 看来都相同。协议写什么、服务端的状态码、
//! 错误码或措辞属于哪一种失败，留在各 provider（`openai`、`anthropic`）。两个 provider 的 `answer` 与
//! `stream_response` 形状相同而各写一份：合成一份要引入回调，比重复更难懂。
//!
//! - `settings`：每个 HTTP provider 都有的设置及其检查
//! - `request`：发送一个请求，包括每次都重新索取的 API key，以及等待响应
//! - `stream`：在上限内读取响应中每个事件的数据
//! - `failure`：服务端报告的失败，以及连接的失败
//! - `sse`：`stream` 用来读取的 Server-Sent Events 解析器

pub(crate) mod failure;
pub(crate) mod request;
pub(crate) mod settings;
mod sse;
pub(crate) mod stream;
