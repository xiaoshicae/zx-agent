//! provider 的设置及其检查：连接到哪里、如何认证、请求如何写。

use std::fmt;
use std::time::Duration;

use serde::de::value::{Error as NameError, StrDeserializer};
use serde::de::{DeserializeOwned, IntoDeserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::http::settings::{check_base_url, check_headers, check_limits, check_provider_name};
use crate::http::{DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_MAX_SSE_EVENT_BYTES};
use crate::{ApiKey, Proxy};

/// 设置的头部没有指定其他版本时请求所用的 API 版本：最新的版本，它相对上一版的改动不涉及本 provider
/// 发送的任何内容。
pub const DEFAULT_API_VERSION: &str = "2026-10-21";

/// 指定 API 版本的头部。
pub(crate) const VERSION_HEADER: &str = "anthropic-version";

/// Anthropic API 接收 API key 的头部。
pub(crate) const X_API_KEY_HEADER: &str = "x-api-key";

/// 以 bearer token 形式携带 API key 的头部。
const AUTHORIZATION_HEADER: &str = "authorization";

/// 由 provider 自己设置的请求体字段，[`BodyOptions::extra_fields`] 不能替换它们。
const RESERVED_FIELDS: [&str; 6] = ["model", "messages", "system", "tools", "max_tokens", "stream"];

/// 请求的推理级别在请求体中决定的内容，
/// 以一个对象及其中的一个键表示（[`BodyOptions::extra_fields`]）。`thinking` 与 `output_config`
/// 的其他设置随级别的设置一起发送，例如 `thinking.block_binding`。
pub(crate) const REASONING_FIELDS: [(&str, &str); 3] = [
    ("thinking", "type"),
    ("thinking", "display"),
    ("output_config", "effort"),
];

/// Anthropic Messages API 或提供同一协议的服务端的连接设置。Debug 输出隐去 API key。
#[derive(Clone)]
pub struct AnthropicConfig {
    /// 不含 `/v1/messages` 的基础 URL，例如 `https://api.anthropic.com`：以路径结尾的 http 或 https
    /// 地址，不带查询或片段。
    pub base_url: String,
    /// key，固定的或每次请求前索取的，放在 `api_key_header` 指定的头部中发送。
    pub api_key: ApiKey,
    /// 哪个头部携带 key：默认 `x-api-key`，除非提供同一协议的服务端要求以 bearer token 接收。
    pub api_key_header: ApiKeyHeader,
    /// 加到每个请求上的头部，例如 `anthropic-beta`。名为 `anthropic-version` 的头部替换
    /// [`DEFAULT_API_VERSION`]；拒绝 `api_key_header` 指定的那个头部，因为 key 经 `api_key` 给出。
    /// 头部的名字与值都不记录在会话中。
    pub headers: Vec<(String, String)>,
    /// 记录在 assistant 消息上以及随每个请求记录的名字；不能为空白。thinking 只发回给同名、
    /// 同模型的回答，所以另一种协议的 provider 需要另一个名字。
    pub provider_name: String,
    /// 请求每一步的最长等待：从来源取 key、响应头部、每个流分块，以及错误响应的响应体。
    pub idle_timeout: Duration,
    /// 请求如何访问网络：默认经环境中的代理。
    pub proxy: Proxy,
    /// 每个请求的流式响应最多的原始字节数。
    pub max_response_bytes: usize,
    /// 单个 SSE 事件最多的字节数，含分帧。
    pub max_sse_event_bytes: usize,
    /// 请求体如何写：这些设置中会话随每个请求记录的唯一部分。
    pub body: BodyOptions,
}

impl Default for AnthropicConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.anthropic.com".to_string(),
            api_key: ApiKey::None,
            api_key_header: ApiKeyHeader::default(),
            headers: Vec::new(),
            provider_name: "anthropic".to_string(),
            idle_timeout: Duration::from_secs(120),
            proxy: Proxy::default(),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
            body: BodyOptions::default(),
        }
    }
}

impl AnthropicConfig {
    /// 检查设置。出错的情形：空白的 provider 名字、请求无法发往的地址、为零的字节预算或超时、
    /// provider 自己设置的额外字段，以及客户端无法发送的头部。
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        check_provider_name(&self.provider_name)?;
        check_base_url(&self.base_url)?;
        check_limits(self.idle_timeout, self.max_response_bytes, self.max_sse_event_bytes)?;
        self.body.check()?;
        check_headers(&self.headers, self.api_key_header.name())
    }

    /// 头部是否指定了 API 版本以代替默认版本。
    pub(crate) fn names_version(&self) -> bool {
        self.headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(VERSION_HEADER))
    }
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug 输出可能进入日志与 panic 消息；key 不能。
        f.debug_struct("AnthropicConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key)
            .field("api_key_header", &self.api_key_header)
            .field(
                "headers",
                &self.headers.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(),
            )
            .field("provider_name", &self.provider_name)
            .field("idle_timeout", &self.idle_timeout)
            .field("proxy", &self.proxy)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("max_sse_event_bytes", &self.max_sse_event_bytes)
            .field("body", &self.body)
            .finish()
    }
}

/// 请求体如何写：会改变请求体的每项设置，不含任何机密。即
/// [`Provider::provider_options`](crate::Provider::provider_options) 交给会话随每个请求记录的内容。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BodyOptions {
    /// 第一次之后的系统提示词改动如何传给模型。
    pub system_updates: SystemUpdates,
    /// 原样加到每个请求体中的字段，例如 `metadata` 或 `output_config` 的设置。provider
    /// 自己设置的字段在构建 provider 时被拒绝。
    ///
    /// 为请求选定级别时，`thinking.type`、`thinking.display` 与 `output_config.effort`
    /// 只由级别决定，每个级别都是如此，包括 `off`：这里为其中某个字段固定的值不随这个请求发送。
    /// 不带级别的请求原样发送这些字段。
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra_fields: Map<String, Value>,
}

impl BodyOptions {
    /// 拒绝会替换 provider 自己所设字段的额外字段。
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        if let Some(field) = self
            .extra_fields
            .keys()
            .find(|field| RESERVED_FIELDS.contains(&field.as_str()))
        {
            anyhow::bail!("request field {field:?} cannot be added: the provider sets it itself");
        }
        Ok(())
    }

    /// 由请求的推理级别决定的第一个额外字段，以点分路径表示，例如 `thinking.type`：
    /// 这种字段只有不带级别的请求才发送（[`extra_fields`](Self::extra_fields)）。
    /// 设置了级别的宿主拒绝这种字段，使模型思考的强度只由一项设置决定。
    pub fn reasoning_overlap(&self) -> Option<String> {
        REASONING_FIELDS
            .iter()
            .find(|(object, key)| {
                self.extra_fields
                    .get(*object)
                    .and_then(|value| value.get(key))
                    .is_some()
            })
            .map(|(object, key)| format!("{object}.{key}"))
    }
}

/// 第一次之后的系统提示词改动如何发送。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemUpdates {
    /// 把每个版本合并进请求顶层的 `system`，所有模型都接受这种方式。改动会改写对话的开头：
    /// 缓存复用得更少；把 thinking 绑定到对话的模型会拒绝之前的 thinking，使请求失败，除非请求的
    /// `thinking.block_binding` 允许 API 丢弃那些 thinking。
    #[default]
    Collapse,
    /// 把每次改动作为对话中的 system 消息发送，紧挨在模型的下一个回答之前，使较早的消息保持为前缀。
    /// 只有接受对话中途 system 消息的模型才接受这种方式。
    Inline,
}

impl std::str::FromStr for SystemUpdates {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        by_name(text)
    }
}

/// 哪个头部携带 API key。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiKeyHeader {
    /// `x-api-key: <key>`，Anthropic API 接收的方式。
    #[default]
    XApiKey,
    /// `Authorization: Bearer <key>`，提供同一协议的网关（例如 OpenRouter 的）可能接收的方式。
    Authorization,
}

impl ApiKeyHeader {
    /// 头部的名字。
    pub fn name(self) -> &'static str {
        match self {
            Self::XApiKey => X_API_KEY_HEADER,
            Self::Authorization => AUTHORIZATION_HEADER,
        }
    }
}

impl std::str::FromStr for ApiKeyHeader {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        by_name(text)
    }
}

/// 按 serde 给各变体的名字解析的设置，与 OpenAI 兼容 provider 中有名字的设置一样：
/// 忽略大小写与两侧空白，错误会列出所有名字。
fn by_name<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    let name = text.trim().to_ascii_lowercase();
    let name: StrDeserializer<'_, NameError> = name.as_str().into_deserializer();
    T::deserialize(name).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn system_updates_parse_from_the_names_they_are_recorded_by() {
        assert_eq!(" Inline ".parse(), Ok(SystemUpdates::Inline));
        assert_eq!("collapse".parse(), Ok(SystemUpdates::Collapse));
        let error = "merge".parse::<SystemUpdates>().unwrap_err();
        assert!(error.contains("`collapse`") && error.contains("`inline`"), "{error}");
    }

    #[test]
    fn the_key_goes_in_the_header_the_settings_name_and_no_other_header_sets_it() {
        assert_eq!(" X-API-Key ".parse(), Ok(ApiKeyHeader::XApiKey));
        assert_eq!("authorization".parse(), Ok(ApiKeyHeader::Authorization));
        let error = "bearer".parse::<ApiKeyHeader>().unwrap_err();
        assert!(
            error.contains("`x-api-key`") && error.contains("`authorization`"),
            "{error}"
        );

        let with = |api_key_header, name: &str| AnthropicConfig {
            api_key_header,
            headers: vec![(name.into(), "v".into())],
            ..AnthropicConfig::default()
        };
        assert!(with(ApiKeyHeader::Authorization, "Authorization").check().is_err());
        assert!(with(ApiKeyHeader::Authorization, "x-api-key").check().is_ok());
        assert!(with(ApiKeyHeader::XApiKey, "Authorization").check().is_ok());
    }

    #[test]
    fn the_extra_field_a_reasoning_level_also_sets_is_named() {
        let overlap = |fields: Value| {
            BodyOptions {
                extra_fields: fields.as_object().unwrap().clone(),
                ..BodyOptions::default()
            }
            .reasoning_overlap()
        };
        assert_eq!(
            overlap(json!({"thinking": {"type": "enabled"}})),
            Some("thinking.type".into())
        );
        assert_eq!(
            overlap(json!({"output_config": {"effort": "max"}})),
            Some("output_config.effort".into())
        );
        assert_eq!(
            overlap(json!({"thinking": {"block_binding": {}}, "metadata": {}})),
            None
        );
    }

    #[test]
    fn the_check_runs_the_shared_checks_of_the_settings() {
        for config in [
            AnthropicConfig {
                base_url: "ftp://example.com".into(),
                ..AnthropicConfig::default()
            },
            AnthropicConfig {
                idle_timeout: Duration::ZERO,
                ..AnthropicConfig::default()
            },
            AnthropicConfig {
                headers: vec![("X-Api-Key".into(), "k".into())],
                ..AnthropicConfig::default()
            },
            AnthropicConfig {
                provider_name: String::new(),
                ..AnthropicConfig::default()
            },
        ] {
            assert!(config.check().is_err());
        }
        AnthropicConfig::default().check().unwrap();
    }

    #[test]
    fn fields_the_provider_sets_itself_cannot_be_added() {
        let mut extra_fields = Map::new();
        extra_fields.insert("max_tokens".into(), json!(1));
        let config = AnthropicConfig {
            body: BodyOptions {
                extra_fields,
                ..BodyOptions::default()
            },
            ..AnthropicConfig::default()
        };
        assert!(config.check().unwrap_err().to_string().contains("\"max_tokens\""));
    }

    #[test]
    fn a_header_names_the_api_version() {
        let config = AnthropicConfig {
            headers: vec![("Anthropic-Version".into(), "2023-06-01".into())],
            ..AnthropicConfig::default()
        };
        assert!(config.names_version());
        assert!(!AnthropicConfig::default().names_version());
    }

    #[test]
    fn debug_output_hides_the_key() {
        let config = AnthropicConfig {
            api_key: ApiKey::fixed("sk-ant-secret"),
            ..AnthropicConfig::default()
        };
        assert!(!format!("{config:?}").contains("sk-ant-secret"));
    }
}
