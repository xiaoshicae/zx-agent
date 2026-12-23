//! 发送请求：每次请求前索取 API key，以及等待响应头部，每一步都在 provider 的空闲超时之内。

use std::time::Duration;

use crate::http::failure::transport_failure;
use crate::provider::Failure;
use crate::{HttpSettings, ProviderErrorKind};

/// `settings` 为这个请求给出的 key，每次请求都索取，使上次之后过期的 key 得到更换；没有要发送的 key
/// 时为 `None`。来源在空闲超时内没有回应或给不出 key 时失败，key
/// 不能作为头部的值时（例如含换行）也失败：请求不发送，再请求也没有用。
pub(crate) async fn resolve_api_key(settings: &HttpSettings) -> Result<Option<String>, Failure> {
    let idle_timeout = settings.idle_timeout;
    let key = tokio::time::timeout(idle_timeout, settings.api_key.resolve())
        .await
        .map_err(|_| {
            Failure::error(
                ProviderErrorKind::ApiKeyUnusable,
                format!("the API key source did not answer within {idle_timeout:?}"),
            )
        })?
        .map_err(|error| {
            Failure::error(
                ProviderErrorKind::ApiKeyUnusable,
                format!("cannot get an API key: {error}"),
            )
        })?;
    if let Some(key) = &key
        && reqwest::header::HeaderValue::from_str(key).is_err()
    {
        // 错误不引用 key。
        return Err(Failure::error(
            ProviderErrorKind::ApiKeyUnusable,
            "the API key holds a character a request header cannot carry, such as a line break",
        ));
    }
    Ok(key)
}

/// 发送 `request`，并在 `idle_timeout` 内等待响应头部。
pub(crate) async fn send(
    request: reqwest::RequestBuilder,
    idle_timeout: Duration,
) -> Result<reqwest::Response, Failure> {
    tokio::time::timeout(idle_timeout, request.send())
        .await
        .map_err(|_| {
            Failure::error(
                ProviderErrorKind::Timeout,
                format!("request timed out after {idle_timeout:?} waiting for response headers"),
            )
        })?
        .map_err(|error| transport_failure("request failed", error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_key_a_header_cannot_carry_fails_before_anything_is_sent() {
        let mut settings = HttpSettings::new("p", "https://api.example.com");
        settings.api_key = crate::ApiKey::fixed("sk-line\nbreak");
        let Err(Failure::Error {
            provider_error,
            error_message,
        }) = resolve_api_key(&settings).await
        else {
            panic!("the key was accepted");
        };
        assert_eq!(provider_error.kind, ProviderErrorKind::ApiKeyUnusable);
        assert!(!error_message.contains("sk-line"), "{error_message}");
    }
}
