//! 发送请求：每次请求前索取 API key，以及等待响应头部，每一步都在 provider 的空闲超时之内。

use reqwest::header::HeaderValue;
use serde_json::Value;

use crate::http::failure::transport_failure;
use crate::provider::Failure;
use crate::{HttpSettings, ProviderErrorKind};

/// 携带 API key 的头部：它的名字，以及值里写在 key 前面的文字。
#[derive(Clone, Copy)]
pub(crate) struct KeyHeader {
    pub(crate) name: &'static str,
    pub(crate) prefix: &'static str,
}

impl KeyHeader {
    /// key 作为 bearer token。
    pub(crate) const BEARER: Self = Self {
        name: "authorization",
        prefix: "Bearer ",
    };
}

/// 把 `body` 发到 `settings` 的地址之下的 `path`，key 放进 `key_header`，并在空闲超时内等到响应头部。
/// 其余头部由 `client`（[`HttpSettings::client`]）加上。
pub(crate) async fn post(
    client: &reqwest::Client,
    settings: &HttpSettings,
    path: &str,
    key_header: KeyHeader,
    body: &Value,
) -> Result<reqwest::Response, Failure> {
    let url = format!("{}{path}", settings.base_url.trim_end_matches('/'));
    let mut request = client.post(url).json(body);
    if let Some(value) = key_value(settings, key_header.prefix).await? {
        request = request.header(key_header.name, value);
    }
    let idle_timeout = settings.idle_timeout;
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

/// 头部的值：`prefix` 接上 `settings` 为这个请求给出的 key，每次请求都索取，使上次之后过期的 key
/// 得到更换；没有要发送的 key 时为 `None`。来源在空闲超时内没有回应或给不出 key 时失败，key
/// 不能作为头部的值时（例如含换行）也失败：请求不发送，再请求也没有用。
async fn key_value(settings: &HttpSettings, prefix: &str) -> Result<Option<HeaderValue>, Failure> {
    let unusable = |message: String| Failure::error(ProviderErrorKind::ApiKeyUnusable, message);
    let idle_timeout = settings.idle_timeout;
    let key = tokio::time::timeout(idle_timeout, settings.api_key.resolve())
        .await
        .map_err(|_| unusable(format!("the API key source did not answer within {idle_timeout:?}")))?
        .map_err(|error| unusable(format!("cannot get an API key: {error}")))?;
    let Some(key) = key else { return Ok(None) };
    // 错误不引用 key。
    let mut value = HeaderValue::from_str(&format!("{prefix}{key}")).map_err(|_| {
        unusable("the API key holds a character a request header cannot carry, such as a line break".into())
    })?;
    value.set_sensitive(true);
    Ok(Some(value))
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
        }) = key_value(&settings, "").await
        else {
            panic!("the key was accepted");
        };
        assert_eq!(provider_error.kind, ProviderErrorKind::ApiKeyUnusable);
        assert!(!error_message.contains("sk-line"), "{error_message}");
    }
}
