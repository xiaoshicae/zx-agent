//! 请求在 Messages API 如何失败：错误状态、响应体与流事件所报告的失败，以及按 API 的状态码、
//! 错误类型与措辞判断每种失败属于哪一种（[`ProviderErrorKind`]）。内核只依据种类行事，所以 API
//! 的错误类型只在这里出现，别处都不知道；每个 HTTP provider 共用的部分，例如传输层的失败与
//! Retry-After 提示，在 `crate::http::failure` 中。

use std::time::SystemTime;

use serde_json::Value;

use crate::anthropic::config::AnthropicConfig;
use crate::http::failure::{
    diagnostic_body, error_object_message, excerpt, retry_after_ms, status_message, unstreamed_failure,
};
use crate::provider::Failure;
use crate::{ProviderError, ProviderErrorKind};

/// 请求超出模型上下文窗口的措辞，用于错误类型没有说明这一点的无效请求。
const OVERFLOW_TEXT: &[&str] = &[
    "prompt is too long",
    "context limit",
    "context window",
    "too many tokens",
];

/// 因组织的月度支出上限导致的 429 的 `error.details.error_code`：与限频不同，
/// 在恢复访问之前再请求也会失败。
const SPEND_CAP: &str = "enforced_spend_limit_reached";

/// 带错误状态的响应的失败，种类由状态码与错误类型决定（[`of_status`]），达到支出上限时为拒绝访问，
/// 并带上服务端的 Retry-After 提示。无法读取的响应体只是少了文字；种类仍由状态码决定。
pub(crate) async fn http_failure(response: reqwest::Response, config: &AnthropicConfig) -> Failure {
    let status = response.status().as_u16();
    let retry_after_ms = retry_after_ms(response.headers(), SystemTime::now());
    let bytes = diagnostic_body(response, config.idle_timeout, config.max_response_bytes).await;
    let body = serde_json::from_slice::<Value>(&bytes).ok();
    let error = body.as_ref().and_then(error_object);
    let code = error.and_then(error_type);
    let text = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| String::from_utf8_lossy(&bytes).into_owned(), str::to_string);
    let text = excerpt(&text);
    let kind = if reached_spend_cap(error) {
        ProviderErrorKind::AccessDenied
    } else {
        of_status(status, code.as_deref(), &text)
    };
    let provider_error = ProviderError {
        kind,
        status: Some(status),
        code,
        retry_after_ms,
    };
    Failure::error(provider_error, status_message(status, &text))
}

/// 成功状态下的 JSON 响应体说明了什么：它的错误，没有时说明服务端没有以流式回应。
pub(crate) async fn json_body_failure(response: reqwest::Response, config: &AnthropicConfig) -> Failure {
    let bytes = diagnostic_body(response, config.idle_timeout, config.max_response_bytes).await;
    let body = serde_json::from_slice::<Value>(&bytes).ok();
    if let Some(error) = body.as_ref().and_then(error_object) {
        return provider_failure(error);
    }
    unstreamed_failure(&bytes)
}

/// 响应体中的错误对象，如果有的话。
fn error_object(body: &Value) -> Option<&Value> {
    body.get("error").filter(|error| error.is_object())
}

/// 错误（来自流中的 `error` 事件或 JSON 响应体）报告的失败，种类由其类型决定（[`of_error`]）。
pub(crate) fn provider_failure(error: &Value) -> Failure {
    let code = error_type(error);
    let text = error
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| error.to_string(), str::to_string);
    let text = excerpt(&text);
    let kind = of_error(code.as_deref(), &text);
    Failure::error(ProviderError { code, ..kind.into() }, error_object_message(&text))
}

fn error_type(error: &Value) -> Option<String> {
    error.get("type").and_then(Value::as_str).map(str::to_string)
}

/// 错误对象 `error` 是否说明达到了支出上限（[`SPEND_CAP`]）。
fn reached_spend_cap(error: Option<&Value>) -> bool {
    error
        .and_then(|error| error.pointer("/details/error_code"))
        .and_then(Value::as_str)
        == Some(SPEND_CAP)
}

/// 响应的状态码所说明的失败种类，状态码本身说明不了时再看错误类型与措辞：529 即 API 过载，属于 5xx
/// 状态。
fn of_status(status: u16, code: Option<&str>, text: &str) -> ProviderErrorKind {
    match status {
        429 => ProviderErrorKind::RateLimited,
        408 => ProviderErrorKind::Timeout,
        401..=403 => ProviderErrorKind::AccessDenied,
        413 => ProviderErrorKind::ContextOverflow,
        500..=599 => ProviderErrorKind::Unavailable,
        _ => of_error(code, text),
    }
}

/// API 的错误类型所说明的种类，以及对模型过长的无效请求的措辞所说明的种类。
fn of_error(code: Option<&str>, text: &str) -> ProviderErrorKind {
    match code {
        Some("rate_limit_error") => ProviderErrorKind::RateLimited,
        Some("overloaded_error" | "api_error") => ProviderErrorKind::Unavailable,
        Some("timeout_error") => ProviderErrorKind::Timeout,
        Some("authentication_error" | "permission_error" | "billing_error") => ProviderErrorKind::AccessDenied,
        Some("request_too_large") => ProviderErrorKind::ContextOverflow,
        _ if says_overflow(text) => ProviderErrorKind::ContextOverflow,
        _ => ProviderErrorKind::Other,
    }
}

fn says_overflow(text: &str) -> bool {
    let text = text.to_lowercase();
    OVERFLOW_TEXT.iter().any(|phrase| text.contains(phrase))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn statuses_and_error_types_say_what_kind_of_failure_it_is() {
        use ProviderErrorKind::*;
        for (status, code, kind) in [
            (429, Some("rate_limit_error"), RateLimited),
            (529, Some("overloaded_error"), Unavailable),
            (500, Some("api_error"), Unavailable),
            (401, Some("authentication_error"), AccessDenied),
            (402, Some("billing_error"), AccessDenied),
            (403, Some("permission_error"), AccessDenied),
            (413, Some("request_too_large"), ContextOverflow),
            (404, Some("not_found_error"), Other),
            (400, Some("invalid_request_error"), Other),
        ] {
            assert_eq!(of_status(status, code, "x"), kind, "{status}");
        }
        assert_eq!(
            of_status(
                400,
                Some("invalid_request_error"),
                "prompt is too long: 215000 tokens > 200000 maximum"
            ),
            ContextOverflow
        );
        assert_eq!(of_error(Some("overloaded_error"), "Overloaded"), Unavailable);
        assert_eq!(of_error(None, "something else"), Other);
    }

    #[test]
    fn an_error_event_is_a_provider_failure_of_its_type() {
        let Failure::Error {
            provider_error,
            error_message,
        } = provider_failure(&json!({"type": "overloaded_error", "message": "Overloaded"}))
        else {
            panic!("expected an error");
        };
        assert_eq!(provider_error.kind, ProviderErrorKind::Unavailable);
        assert_eq!(provider_error.code.as_deref(), Some("overloaded_error"));
        assert_eq!(error_message, "provider error: Overloaded");
    }
}
