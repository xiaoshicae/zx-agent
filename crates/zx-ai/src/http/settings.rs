//! 每个 HTTP provider 都有的设置（[`HttpSettings`]）及其检查。错误按字段的名字称呼它们。

use std::fmt;
use std::time::Duration;

use anyhow::Context as _;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::http_client::{same_origin_redirects, with_proxy};
use crate::{ApiKey, Proxy};

/// 与服务端建立连接的最长等待。是固定值，不像 provider 的空闲超时那样可配置：
/// 服务端回应的快慢随模型与请求而变，建立连接的快慢则不会。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 一个 HTTP provider 怎样连接它的服务：这些设置都不随请求记录。Debug 输出隐去 key、头部的值与地址的路径。
#[derive(Clone)]
pub struct HttpSettings {
    /// 记录在 assistant 消息上以及随每个请求记录的名字；不能为空白。thinking 只发回给同名、
    /// 同模型的回答，所以另一种协议的 provider 需要另一个名字。
    pub provider_name: String,
    /// 各 provider 把请求的路径接在后面的基础 URL：以路径结尾的 http 或 https 地址，不带查询或片段。
    pub base_url: String,
    /// 固定的或每次请求前索取的 key。本地服务端常常不需要。
    pub api_key: ApiKey,
    /// 加到每个请求上的头部，例如网关的路由头；同名的以后一个为准，`Content-Type` 总是
    /// `application/json`。拒绝携带 key 的头部：key 经 `api_key` 给出。头部的名字与值都不记录在会话中。
    pub headers: Vec<(String, String)>,
    /// 请求每一步的最长等待：从来源取 key、响应头部、每个流分块，以及错误响应的响应体。
    pub idle_timeout: Duration,
    /// 请求如何访问网络：默认经环境中的代理。
    pub proxy: Proxy,
    /// 每个请求的流式响应最多的原始字节数，含推理；默认 16 MiB。
    pub max_response_bytes: usize,
    /// 单个 SSE 事件最多的字节数，含分帧；默认 1 MiB。
    pub max_sse_event_bytes: usize,
}

impl HttpSettings {
    /// 以 `provider_name` 之名访问 `base_url`，没有 key，其余为默认值。
    pub fn new(provider_name: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            provider_name: provider_name.into(),
            base_url: base_url.into(),
            api_key: ApiKey::None,
            headers: Vec::new(),
            idle_timeout: Duration::from_secs(120),
            proxy: Proxy::default(),
            max_response_bytes: 16 * 1024 * 1024,
            max_sse_event_bytes: 1024 * 1024,
        }
    }

    /// 按这些设置发送的 HTTP 客户端：每个请求带上 provider 自己的 `own_headers` 与设置的头部，同名的以
    /// 后者为准；经它们的代理，在固定的超时内建立连接，只跟随同源的重定向（[`same_origin_redirects`]）。
    /// 头部不能按原样发送、代理的地址不能用或客户端无法构建时失败。
    pub(crate) fn client(&self, own_headers: &[(&str, &str)]) -> anyhow::Result<reqwest::Client> {
        let configured = self.headers.iter().map(|(name, value)| (name.as_str(), value.as_str()));
        let mut headers = HeaderMap::new();
        for (name, value) in own_headers.iter().copied().chain(configured) {
            let header = HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid request header name {name:?}"))?;
            let mut value =
                HeaderValue::from_str(value).with_context(|| format!("invalid value for request header {name:?}"))?;
            // 客户端的 Debug 输出列出这些头部；它们的值不能出现在里面。
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        let builder = reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(same_origin_redirects());
        Ok(with_proxy(builder, &self.proxy).map_err(anyhow::Error::msg)?.build()?)
    }

    /// 检查设置，`key_header` 是携带 key 的头部。拒绝空白的 provider 名字、请求无法发往的地址、
    /// 为零的上限（为零的 `idle_timeout` 会让每个请求立刻超时，而不是取消这项限制），
    /// 以及名为 `key_header` 的头部。地址可能含有凭据，所以错误不重复它。
    pub(crate) fn check(&self, key_header: &str) -> anyhow::Result<()> {
        anyhow::ensure!(!self.provider_name.trim().is_empty(), "provider_name must not be empty");
        let url =
            reqwest::Url::parse(&self.base_url).map_err(|error| anyhow::anyhow!("base_url is not a URL: {error}"))?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https"),
            "base_url must be an http or https URL"
        );
        anyhow::ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "base_url must end with its path, without a query or a fragment: the path of a request follows it"
        );
        anyhow::ensure!(
            self.max_response_bytes > 0,
            "max_response_bytes must be greater than zero"
        );
        anyhow::ensure!(
            self.max_sse_event_bytes > 0,
            "max_sse_event_bytes must be greater than zero"
        );
        anyhow::ensure!(!self.idle_timeout.is_zero(), "idle_timeout must be greater than zero");
        if let Some((name, _)) = self
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key_header))
        {
            anyhow::bail!("the {name} header comes from the API key; it cannot be set as a request header");
        }
        Ok(())
    }
}

impl fmt::Debug for HttpSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug 输出可能进入日志与 panic 消息；key 与头部的值不能，地址的路径也可能含有凭据，例如网关的 token。
        let origin = reqwest::Url::parse(&self.base_url).map(|url| url.origin().ascii_serialization());
        let headers: Vec<&str> = self.headers.iter().map(|(name, _)| name.as_str()).collect();
        f.debug_struct("HttpSettings")
            .field("provider_name", &self.provider_name)
            .field("base_url", &origin.as_deref().unwrap_or("not a URL"))
            .field("api_key", &self.api_key)
            .field("headers", &headers)
            .field("idle_timeout", &self.idle_timeout)
            .field("proxy", &self.proxy)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_sse_event_bytes", &self.max_sse_event_bytes)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 以 `x-api-key` 携带 key 的 provider 按 `settings` 构建时得到的客户端。
    fn built(settings: &HttpSettings) -> anyhow::Result<reqwest::Client> {
        settings.check("x-api-key")?;
        settings.client(&[])
    }

    /// 默认的设置经 `change` 改过之后，构建时得到的错误。
    fn refused(change: impl FnOnce(&mut HttpSettings)) -> String {
        let mut settings = HttpSettings::new("p", "https://api.example.com/v1");
        built(&settings).unwrap();
        change(&mut settings);
        built(&settings).unwrap_err().to_string()
    }

    #[test]
    fn an_address_is_an_http_url_that_a_path_can_follow() {
        for (base_url, expected) in [
            ("gateway.example.com/v1", "is not a URL"),
            ("localhost:8000/v1", "http or https"),
            ("ftp://gateway.example.com/v1", "http or https"),
            ("https://gateway.example.com/v1?version=1", "query"),
            ("https://gateway.example.com/v1#part", "fragment"),
        ] {
            let error = refused(|settings| settings.base_url = base_url.into());
            assert!(error.contains(expected), "{base_url}: {error}");
            // 地址可能含有凭据，所以错误不重复它。
            assert!(!error.contains("gateway"), "{error}");
        }
        for base_url in [
            "http://127.0.0.1:11434/v1",
            "http://localhost:8000",
            "https://api.openai.com/v1/",
        ] {
            assert!(built(&HttpSettings::new("p", base_url)).is_ok(), "{base_url}");
        }
    }

    #[test]
    fn a_blank_provider_name_is_refused() {
        for blank in ["", " \t"] {
            let error = refused(|settings| settings.provider_name = blank.into());
            assert_eq!(error, "provider_name must not be empty", "{blank:?}");
        }
    }

    #[test]
    fn limits_of_zero_are_refused() {
        for (error, field) in [
            (
                refused(|settings| settings.idle_timeout = Duration::ZERO),
                "idle_timeout",
            ),
            (
                refused(|settings| settings.max_response_bytes = 0),
                "max_response_bytes",
            ),
            (
                refused(|settings| settings.max_sse_event_bytes = 0),
                "max_sse_event_bytes",
            ),
        ] {
            assert!(error.contains(&format!("{field} must be greater than zero")), "{error}");
        }
    }

    #[test]
    fn headers_the_client_cannot_send_and_the_one_the_key_sets_are_refused() {
        for (name, value, expected) in [
            ("bad name", "x", "invalid request header name"),
            ("x-a", "line\nbreak", "invalid value"),
            ("X-Api-Key", "k", "comes from the API key"),
        ] {
            let error = refused(|settings| settings.headers = vec![(name.into(), value.into())]);
            assert!(error.contains(expected), "{name}: {error}");
        }
        let mut settings = HttpSettings::new("p", "https://api.example.com/v1");
        settings.headers = vec![("X-Route".into(), "a b".into())];
        assert!(built(&settings).is_ok());
    }

    #[test]
    fn debug_output_shows_neither_the_key_nor_the_values_of_headers_nor_the_path_of_the_address() {
        let mut settings = HttpSettings::new("p", "https://api.example.com/secret-route/v1");
        settings.api_key = ApiKey::fixed("sk-debug-secret");
        settings.headers = vec![("X-Route".into(), "route-secret".into())];
        let shown = format!("{settings:?}");
        assert!(!shown.contains("secret") && shown.contains("[REDACTED]"), "{shown}");
        assert!(shown.contains("\"https://api.example.com\""), "{shown}");
        let client = format!("{:?}", built(&settings).unwrap());
        assert!(!client.contains("secret") && client.contains("x-route"), "{client}");
    }
}
