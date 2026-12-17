//! provider 如何报告失败的请求：失败的种类与服务端说了什么。

use serde::{Deserialize, Serialize};

/// 模型请求失败的原因，由它的 provider 报告：失败的种类，以及服务端说了什么，留作记录。
/// 给人看的文字是消息的 `error_message`。缺失的字段不写进 JSON。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderError {
    /// 这是哪一种失败。
    pub kind: ProviderErrorKind,
    /// 服务端以错误状态回应时，响应的 HTTP 状态码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// 服务端发来的原样错误码，或它不以回答结束响应时给出的原因，例如 `content_filter`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// 服务端要求客户端重试前等待多久，单位毫秒，不论 provider 是从哪种形式读到的，
    /// 例如以秒或日期表示的 `Retry-After` 头。重试至少等这么久，最多等到重试策略的最长延迟。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl From<ProviderErrorKind> for ProviderError {
    /// 一个 `kind` 种类的失败，服务端没有更多说明。
    fn from(kind: ProviderErrorKind) -> Self {
        Self {
            kind,
            status: None,
            code: None,
            retry_after_ms: None,
        }
    }
}

/// 结束模型请求的失败属于哪一种。种类按情形命名，不按服务命名：provider
/// 把它的服务报告的内容（状态码、错误码、措辞）对应到这些种类，
/// 内核只凭种类决定是重试请求（[`is_retryable`](crate::retry::is_retryable)）
/// 还是对上下文做摘要（[`is_context_overflow`](crate::retry::is_context_overflow)）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorKind {
    /// 服务限制请求频率：HTTP 429 或限频错误。
    RateLimited,
    /// 服务暂时过载、出错或因其他原因不可用：HTTP 5xx 或这样说明的错误。
    Unavailable,
    /// 连接失败，或在响应结束前断开；没有说明回答如何结束就结束的流也算这一种。
    Transport,
    /// 服务在允许的时间内没有回应或停止了发送，或者服务自己说超时了：HTTP 408 或这样说明的错误。
    Timeout,
    /// 请求超出了模型的上下文窗口：原样重发还会失败，缩小上下文可能成功。
    ContextOverflow,
    /// 服务拒绝了客户端的凭据、权限或配额，要有人处理后请求才能成功。
    AccessDenied,
    /// 没能发出 API key：宿主的 key 来源失败，或 key 不能作为头部的值。请求没有发出。
    #[serde(rename = "api_key")]
    ApiKeyUnusable,
    /// 服务以自己的原因而不是回答结束了响应，例如内容过滤；错误的 `code` 存放这个原因。
    Refused,
    /// 响应违反了协议：数据无法读取，或者要求流式时返回了完整的回答。
    Protocol,
    /// 响应超出了 provider 设置中的字节上限。
    #[serde(rename = "resource_limit")]
    ResponseTooLarge,
    /// 其他任何失败，例如服务以无效为由拒绝的请求。
    Other,
}
