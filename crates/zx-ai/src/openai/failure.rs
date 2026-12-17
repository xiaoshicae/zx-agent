//! 请求在 OpenAI 兼容的服务端如何失败：服务端的错误状态、响应体与分块所报告的失败。每个 HTTP
//! provider 共用的部分，例如传输层的失败与 Retry-After 提示，在 `crate::http::failure` 中。
//!
//! - `kind`：服务端的状态码、错误码或措辞报告的是哪一种失败

pub(crate) mod kind;

use std::time::SystemTime;

use serde_json::Value;

use crate::ProviderError;
use crate::http::failure::{
    diagnostic_body, error_object_message, excerpt, retry_after_ms, status_message, unstreamed_failure,
};
use crate::openai::config::OpenAiConfig;
use crate::provider::Failure;

/// 带错误状态的响应的失败，种类由状态码、响应体的错误码与措辞决定（[`kind::of_status`]），
/// 并带上服务端的 Retry-After 提示。文字是响应体中错误对象的消息，没有时为响应体本身。
/// 客户端读不懂的提示交给本地退避，无法读取的响应体只是少了摘录；种类仍由状态码决定。
pub(crate) async fn http_failure(response: reqwest::Response, config: &OpenAiConfig) -> Failure {
    let status = response.status().as_u16();
    let retry_after_ms = retry_after_ms(response.headers(), SystemTime::now());
    let bytes = diagnostic_body(response, config.idle_timeout, config.max_response_bytes).await;
    let body = serde_json::from_slice::<Value>(&bytes).ok();
    let error = body.as_ref().and_then(error_object);
    let code = error.and_then(error_code);
    let text = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map_or_else(|| String::from_utf8_lossy(&bytes).into_owned(), str::to_string);
    let text = excerpt(&text);
    let provider_error = ProviderError {
        kind: kind::of_status(status, code.as_deref(), &text),
        status: Some(status),
        code,
        retry_after_ms,
    };
    Failure::error(provider_error, status_message(status, &text))
}

/// 成功状态下的 JSON 响应体说明了什么：它的错误对象，没有时说明服务端没有以流式回应。
/// 无法读取的响应体只是少了摘录。
pub(crate) async fn json_body_failure(response: reqwest::Response, config: &OpenAiConfig) -> Failure {
    let bytes = diagnostic_body(response, config.idle_timeout, config.max_response_bytes).await;
    let body = serde_json::from_slice::<Value>(&bytes).ok();
    if let Some(error) = body.as_ref().and_then(error_object) {
        return provider_failure(error);
    }
    unstreamed_failure(&bytes)
}

/// 响应体或分块中的错误对象，如果有的话。
pub(crate) fn error_object(body: &Value) -> Option<&Value> {
    body.get("error").filter(|error| !error.is_null())
}

fn error_code(error: &Value) -> Option<String> {
    error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
        .map(str::to_string)
}

/// 错误对象（在响应体或流分块中）报告的失败，种类由它的错误码或措辞决定（[`kind::of_error`]）。
pub(crate) fn provider_failure(error: &Value) -> Failure {
    let text = error
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| error.to_string(), str::to_string);
    let text = excerpt(&text);
    let code = error_code(error);
    let kind = kind::of_error(code.as_deref(), &text);
    Failure::error(ProviderError { code, ..kind.into() }, error_object_message(&text))
}
