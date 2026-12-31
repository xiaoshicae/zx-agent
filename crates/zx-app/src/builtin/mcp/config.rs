//! 一个 MCP 服务器的设置：它的地址、凭据，以及取用其中哪些工具；连接之前的检查，以及工具交给模型时的名字。

use std::collections::HashMap;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use zx_ai::Proxy;
use zx_ai::provider::api_identifier;

use super::fault;

/// OpenAI 兼容 API 接受的最长工具名：“a-z, A-Z, 0-9, or contain underscores and dashes, with a
/// maximum length of 64”（openai-openapi，`FunctionObject`）。
pub const MAX_TOOL_NAME_CHARS: usize = 64;
/// 连接与列出工具的默认时限。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// 一次工具调用在没有服务器消息时的默认时限。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// 传输层（Streamable HTTP）自己设置、配置不能设置的请求头。
const TRANSPORT_HEADERS: [&str; 5] = [
    "accept",
    "content-type",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
];

/// 一个 MCP 服务器，以及要从中取用的工具。
///
/// 用 [`ServerConfig::new`] 与结构体更新语法构造。它持有凭据，所以不实现 `Debug`。
pub struct ServerConfig {
    /// ASCII 小写字母、数字与 `-`。工具以 `<name>__<tool>` 的名字交给模型。
    pub name: String,
    /// 服务器的 MCP 端点，`http://` 或 `https://`。
    pub url: String,
    /// 每次请求都以 `Authorization: Bearer <token>` 发送；`None` 时不发送。
    pub token: Option<String>,
    /// 每次请求额外发送的请求头，按名字与值给出，例如租户或 API key。
    /// 不能是传输层自己的请求头（`Accept`、`Content-Type`、`Mcp-Session-Id`、
    /// `MCP-Protocol-Version`、`Last-Event-ID`），有 `token` 时也不能再给 `Authorization`。
    /// 值可能是凭据：错误中只写出请求头的名字。
    pub headers: Vec<(String, String)>,
    /// 要提供给模型的服务器工具，按服务器给的名字列出。其他工具（包括它们的描述）不提供。不能为空。
    pub tools: Vec<String>,
    /// 是否信任服务器的 `readOnlyHint`：信任时，它注解为只读的工具声明 [`Effects::ReadOnly`](zx_core::tools::Effects::ReadOnly)，
    /// 宿主可以让它不经询问就运行。不信任时，注解只是提示，每个工具都声明有副作用。
    pub trust_read_only: bool,
    /// 连接与列出工具的时限。不能为零。
    pub connect_timeout: Duration,
    /// 一次调用在没有回答也没有进度通知时最多能持续多久：每个通知都会重新计时（pi:
    /// 收到进度时重新设定请求超时）。一直报告进度的调用受运行的超时与取消约束。不能为零。
    pub call_timeout: Duration,
    /// 请求怎样到达服务器：默认经由环境中的代理。
    pub proxy: Proxy,
}

impl ServerConfig {
    /// 位于 `url` 的服务器 `name` 上 `tools` 的设置：没有 token 或其他请求头，不信任注解，
    /// 使用默认超时（[`DEFAULT_CONNECT_TIMEOUT`]、[`DEFAULT_CALL_TIMEOUT`]），经由环境中的代理。
    pub fn new(name: impl Into<String>, url: impl Into<String>, tools: Vec<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            token: None,
            headers: Vec::new(),
            tools,
            trust_read_only: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            proxy: Proxy::default(),
        }
    }

    /// 不连接，只检查设置，并按顺序返回模型调用所配置工具时使用的名字：`<name>__<tool>`，其中 ASCII
    /// 字母、数字、`_` 与 `-` 以外的字符换成 `_`。[`Server::connect`](super::Server::connect) 做同样的检查。
    ///
    /// 错误（每个都写出服务器）：名字不是由 ASCII 小写字母、数字与 `-` 组成（这样它在工具名的第一个
    /// `__` 处结束）；URL 不是 `http://` 或 `https://`；请求头的名字或值无效、属于传输层自己、
    /// 重复给出，或者有 token 时又给了 `Authorization`；超时为零；没有工具；名字超过模型 API
    /// 接受的长度（[`MAX_TOOL_NAME_CHARS`]）；两个工具会得到相同的名字。
    pub fn validate(&self) -> Result<Vec<String>, String> {
        self.check().map(|checked| checked.names)
    }

    /// [`validate`](Self::validate) 所做的检查，附带解析出的结果。
    pub(super) fn check(&self) -> Result<Checked, String> {
        let server = self.name.as_str();
        check_server_name(server)?;
        if self.url.trim().is_empty() {
            return Err(fault(server, "url is empty"));
        }
        let url = reqwest::Url::parse(&self.url).map_err(|error| fault(server, format!("invalid url: {error}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(fault(server, "the url must be http:// or https://"));
        }
        let headers = self.header_map()?;
        // 超时为零会让每次连接和每次调用在得到回答之前就结束。
        for (field, timeout) in [
            ("connect_timeout", self.connect_timeout),
            ("call_timeout", self.call_timeout),
        ] {
            if timeout.is_zero() {
                return Err(fault(server, format_args!("{field} must be greater than zero")));
            }
        }
        if self.tools.is_empty() {
            return Err(fault(server, "tools lists no tool"));
        }
        let mut names: Vec<String> = Vec::new();
        for tool in &self.tools {
            let name = tool_name(server, tool)?;
            if names.contains(&name) {
                return Err(fault(
                    server,
                    format!("tool {tool:?} would be named {name:?}, like another of its tools"),
                ));
            }
            names.push(name);
        }
        let mut urls = [self.url.clone(), url.as_str().to_string()];
        urls.sort_by_key(|url| std::cmp::Reverse(url.len()));
        Ok(Checked {
            address: Address {
                urls,
                origin: url.origin().ascii_serialization(),
            },
            headers,
            names,
        })
    }

    /// 传输层发送的配置请求头，值标记为敏感。错误中写出请求头的名字，从不写出它的值。
    fn header_map(&self) -> Result<HashMap<HeaderName, HeaderValue>, String> {
        let server = self.name.as_str();
        let mut headers = HashMap::new();
        for (name, value) in &self.headers {
            let refused = |problem: &str| fault(server, format_args!("header {name:?} {problem}"));
            let parsed = HeaderName::from_bytes(name.as_bytes()).map_err(|_| refused("is not a valid header name"))?;
            if TRANSPORT_HEADERS.contains(&parsed.as_str()) {
                return Err(refused("is set by the transport"));
            }
            if parsed == AUTHORIZATION && self.token.is_some() {
                return Err(refused("is set by the token"));
            }
            let mut value =
                HeaderValue::from_str(value).map_err(|_| refused("has a value that is not a valid header value"))?;
            value.set_sensitive(true);
            if headers.insert(parsed, value).is_some() {
                return Err(refused("is given more than once"));
            }
        }
        Ok(headers)
    }
}

/// 服务器的设置，已检查。
pub(super) struct Checked {
    pub(super) address: Address,
    /// 配置的请求头，按小写名字索引。
    pub(super) headers: HashMap<HeaderName, HeaderValue>,
    /// 模型调用其工具时使用的名字，按配置顺序排列。
    pub(super) names: Vec<String>,
}

/// 服务器在哪里，以及其中哪些可以显示：URL 的用户、路径或查询中可能含有凭据，而 HTTP
/// 客户端的错误会写出完整的 URL。
#[derive(Clone)]
pub(super) struct Address {
    /// 配置中的 URL，以及 HTTP 客户端解析后写出的 URL：较长的排在前面，
    /// 这样隐藏另一个时不会留下它的一部分。
    pub(super) urls: [String; 2],
    /// URL 的协议、主机与端口。
    pub(super) origin: String,
}

impl Address {
    /// `text`，其中服务器的 URL 改写为它的 origin。
    pub(super) fn hide(&self, text: &str) -> String {
        self.urls
            .iter()
            .fold(text.to_string(), |text, url| text.replace(url.as_str(), &self.origin))
    }
}

/// 模型调用服务器工具时使用的名字：`<server>__<tool>`，其中 ASCII 字母、数字、`_` 与 `-`
/// 以外的字符换成 `_`。MCP 允许最长 128 个字符的工具名，可以含 `.`；模型 API
/// 允许的更短（`MAX_TOOL_NAME_CHARS`）。服务器名不含 `_`，所以第一个 `__` 就是它的结尾。
/// 名字会过长时报错。
fn tool_name(server: &str, tool: &str) -> Result<String, String> {
    let name = format!("{server}__{}", api_identifier(tool));
    if name.len() > MAX_TOOL_NAME_CHARS {
        return Err(fault(
            server,
            format_args!("tool name {name:?} is longer than {MAX_TOOL_NAME_CHARS} characters"),
        ));
    }
    Ok(name)
}

/// 服务器名由 ASCII 小写字母、数字与 `-` 组成，这样它在工具名的第一个 `__` 处结束。
fn check_server_name(name: &str) -> Result<(), String> {
    let well_formed = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if well_formed {
        Ok(())
    } else {
        Err(format!(
            "MCP server name {name:?} must be ASCII lowercase letters, digits and -"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_prefixed_and_limited_to_what_model_apis_accept() {
        assert_eq!(tool_name("prom", "query").unwrap(), "prom__query");
        assert_eq!(tool_name("prom", "range.query v2").unwrap(), "prom__range_query_v2");
        assert_eq!(tool_name("prom", "中文").unwrap(), "prom____");
        let long = "x".repeat(MAX_TOOL_NAME_CHARS);
        assert!(tool_name("prom", &long).unwrap_err().contains("longer than 64"));
        assert_eq!(
            tool_name("p", &"x".repeat(MAX_TOOL_NAME_CHARS - 3)).unwrap().len(),
            MAX_TOOL_NAME_CHARS
        );
    }

    #[test]
    fn server_names_are_lowercase_letters_digits_and_dashes() {
        assert!(check_server_name("prom-2").is_ok());
        for name in ["", "Prom", "prom_x", "prom x", "prom.x"] {
            assert!(check_server_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn settings_are_checked_without_connecting_and_name_the_tools_for_the_model() {
        let tools = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let config = ServerConfig::new("prom", "https://prom.example/mcp", tools(&["query", "range.query"]));
        assert_eq!(config.validate().unwrap(), ["prom__query", "prom__range_query"]);
        for (config, expected) in [
            (
                ServerConfig::new("Prom", "https://x", tools(&["q"])),
                "must be ASCII lowercase",
            ),
            (ServerConfig::new("prom", " ", tools(&["q"])), "url is empty"),
            (ServerConfig::new("prom", "not a url", tools(&["q"])), "invalid url"),
            (
                ServerConfig::new("prom", "ftp://x", tools(&["q"])),
                "must be http:// or https://",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&[])),
                "tools lists no tool",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&["a.b", "a_b"])),
                "tool \"a_b\" would be named \"prom__a_b\", like another of its tools",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&[&"x".repeat(MAX_TOOL_NAME_CHARS)])),
                "longer than 64",
            ),
            (
                ServerConfig {
                    connect_timeout: Duration::ZERO,
                    ..ServerConfig::new("prom", "https://x", tools(&["q"]))
                },
                "connect_timeout must be greater than zero",
            ),
            (
                ServerConfig {
                    call_timeout: Duration::ZERO,
                    ..ServerConfig::new("prom", "https://x", tools(&["q"]))
                },
                "call_timeout must be greater than zero",
            ),
        ] {
            let error = config.validate().unwrap_err();
            assert!(error.starts_with("MCP server ") && error.contains(expected), "{error}");
            assert!(error.contains(&config.name), "{error}");
        }
    }

    #[test]
    fn headers_are_checked_and_their_values_never_shown() {
        let secret = "secret-1234";
        let headers = |pairs: &[(&str, &str)]| ServerConfig {
            headers: pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
            ..ServerConfig::new("prom", "https://x", vec!["q".to_string()])
        };
        assert!(
            headers(&[("X-Scope-OrgID", "tenant-a"), ("X-Api-Key", secret)])
                .validate()
                .is_ok()
        );
        // 没有 token 时，Authorization 和其他头部一样。
        assert!(headers(&[("Authorization", "Basic abc")]).validate().is_ok());
        for (config, expected) in [
            (headers(&[("X Api", secret)]), "is not a valid header name"),
            (headers(&[("Content-Type", secret)]), "is set by the transport"),
            (headers(&[("mcp-session-id", secret)]), "is set by the transport"),
            (
                headers(&[("X-Api-Key", &format!("{secret}\nX-Other: 1"))]),
                "has a value that is not a valid header value",
            ),
            (
                ServerConfig {
                    token: Some("token".to_string()),
                    ..headers(&[("authorization", secret)])
                },
                "is set by the token",
            ),
            (
                headers(&[("X-Api-Key", secret), ("x-api-key", secret)]),
                "is given more than once",
            ),
        ] {
            let error = config.validate().unwrap_err();
            assert!(
                error.starts_with("MCP server prom: header ") && error.contains(expected),
                "{error}"
            );
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn errors_show_the_origin_of_the_url_in_its_place() {
        let url = "https://user:pw@Prom.example/mcp?key=s3cret";
        let address = ServerConfig::new("prom", url, vec!["q".to_string()])
            .check()
            .unwrap()
            .address;
        // HTTP 客户端把主机名写成小写。
        let written = "error sending request for url (https://user:pw@prom.example/mcp?key=s3cret)";
        assert_eq!(
            address.hide(written),
            "error sending request for url (https://prom.example)"
        );
        assert_eq!(address.hide(&format!("at {url}")), "at https://prom.example");
    }
}
