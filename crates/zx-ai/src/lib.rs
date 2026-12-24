//! 模型层：消息类型、流式事件协议、provider 契约（pi: packages/ai），以及两个 provider。
//!
//! zx-agent 工作区的每个 crate 都建立在本 crate 之上，只有 `zx-util` 例外：它在本 crate 之下，
//! 放各层共用的辅助，例如锁与文本限长。provider 各在一个 feature 后，默认都开启；内核不开启它们，
//! 不编译 HTTP 客户端。
//!
//! 类型都在 crate 根上，来自这些模块：
//! - `message`：对话中的消息及其组成部分
//! - `usage`：响应的 token 数及其成本
//! - `model`：宿主对一个模型的了解：上下文能容纳多少、价格、是否接受图片
//! - `request`：模型请求、它声明的工具，以及模型推理的强度
//! - `stream`：流式响应的事件
//! - `error`：provider 如何报告失败的请求（[`ProviderError`]）
//! - `system_prompt`：分成具名段落的系统提示词，记录在对话中
//! - `proxy`：provider 与程序的其他连接如何访问网络（[`Proxy`]）
//!
//! 以及按路径引用的模块：
//! - [`provider`]：provider 契约（[`Provider`]）与 provider 用于认证的 API key（[`ApiKey`]），
//!   二者也都在根上；以及实现一个 provider 需要的东西：响应事件的通道、流的结束，
//!   以及消息缺少某些内容时改向模型 API 发送什么
//! - [`retry`]：是否重试失败的请求，以及等待多久
//! - `openai`：OpenAI 兼容的 Chat Completions provider；feature `openai`
//! - `anthropic`：Anthropic Messages API provider；feature `anthropic`
//! - `http`：两个 provider 共用的 HTTP 部分，私有
//! - `http_client`：经代理发送的 HTTP 客户端，两个 provider 与程序的其他客户端都用它；feature
//!   `http`（两个 provider 都开启它），隐藏，不属于 API
//! - `faux`：测试用的脚本化 provider，只在本 crate 的测试中以及开启 feature `testing` 时编译，
//!   建立在本 crate 之上的各 crate 的测试会开启它

#[cfg(feature = "anthropic")]
pub mod anthropic;
mod error;
#[cfg(any(test, feature = "testing"))]
pub mod faux;
#[cfg(any(feature = "openai", feature = "anthropic"))]
mod http;
#[cfg(feature = "http")]
#[doc(hidden)]
pub mod http_client;
mod message;
mod model;
#[cfg(feature = "openai")]
pub mod openai;
pub mod provider;
mod proxy;
mod request;
pub mod retry;
mod stream;
mod system_prompt;
mod usage;

pub use self::error::{ProviderError, ProviderErrorKind};
#[cfg(any(feature = "openai", feature = "anthropic"))]
pub use self::http::settings::HttpSettings;
pub use self::message::{
    AssistantMessage, ContentBlock, Image, InputTransformation, Message, Role, StopReason, ToolCall, ToolResultMessage,
    UserMessage, UserMessageKind,
};
pub use self::model::{ModelCost, ModelMeta};
pub use self::provider::{ApiKey, ApiKeySource, EventReceiver, Provider};
pub use self::proxy::{Proxies, Proxy};
pub use self::request::{Reasoning, Request, ToolDef};
pub use self::stream::{Delta, StreamEvent};
pub use self::system_prompt::{PREAMBLE, SectionChange, SystemMessage, SystemPrompt, SystemUpdates};
pub use self::usage::Usage;
