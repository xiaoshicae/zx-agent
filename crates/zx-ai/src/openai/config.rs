//! provider 的设置及其检查：连接到哪里、如何认证、请求如何写。

use std::fmt;
use std::time::Duration;

use serde::de::IntoDeserializer;
use serde::de::value::{Error as NameError, StrDeserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::http::settings::{check_base_url, check_headers, check_limits, check_provider_name};
use crate::http::{DEFAULT_MAX_RESPONSE_BYTES, DEFAULT_MAX_SSE_EVENT_BYTES};
use crate::{ApiKey, Proxy};

/// 由 provider 自己设置的请求体字段，[`BodyOptions::extra_fields`] 不能替换它们。输出 token
/// 上限的两个名字（[`MaxTokensField`]）都归 provider 设置：一个请求只带其中一个。
pub(crate) const RESERVED_FIELDS: [&str; 7] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "max_tokens",
    "max_completion_tokens",
];

/// OpenAI 兼容服务端的连接设置。Debug 输出隐去 API key。
#[derive(Clone)]
pub struct OpenAiConfig {
    /// 不含 `/chat/completions` 的基础 URL，例如 `https://api.openai.com/v1`：以路径结尾的 http 或
    /// https 地址，不带查询或片段。
    pub base_url: String,
    /// bearer token，固定的或每次请求前索取的。本地服务端常常不需要。
    pub api_key: ApiKey,
    /// 加到每个请求上的头部，例如网关的路由头。拒绝 `Authorization`：key 经 `api_key` 给出。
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

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: ApiKey::None,
            headers: Vec::new(),
            provider_name: "openai-compatible".to_string(),
            idle_timeout: Duration::from_secs(120),
            proxy: Proxy::default(),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
            body: BodyOptions::default(),
        }
    }
}

impl OpenAiConfig {
    /// 检查设置。出错的情形：空白的 provider 名字、请求无法发往的地址、为零的字节预算或超时、
    /// provider 自己设置的额外字段，以及客户端无法发送的头部。
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        check_provider_name(&self.provider_name)?;
        check_base_url(&self.base_url)?;
        check_limits(self.idle_timeout, self.max_response_bytes, self.max_sse_event_bytes)?;
        self.body.check()?;
        check_headers(&self.headers, "Authorization")
    }
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug 输出可能进入日志与 panic 消息；key 不能。
        f.debug_struct("OpenAiConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key)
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

/// 请求体如何写：会改变请求体的每项设置，不含任何机密。
///
/// [`Provider::provider_options`](crate::Provider::provider_options) 交给会话随每个请求记录的、
/// [`replay_body`](crate::openai::replay_body) 用来重建请求体的，就是这一个值，
/// 所以在这里新增的设置会与其他设置一起被记录和重放。记录中省略取默认值的设置，`system_updates`
/// 除外。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BodyOptions {
    /// 第一次之后的系统提示词改动如何传给模型。
    pub system_updates: SystemUpdates,
    /// 原样加到每个请求体中的字段，用于某些服务端提供的设置，例如 `thinking` 或
    /// `reasoning_effort`。provider 自己设置的字段在构建 provider 时被拒绝；
    /// 由请求的推理级别决定的字段，在带级别的请求中不发送（[`ReasoningFormat`]）。
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra_fields: Map<String, Value>,
    /// 一旦请求中某条 assistant 消息带有 `reasoning_content`，就给其他 assistant
    /// 消息一个空的该字段，用于拒绝只有部分回答带推理的历史的服务端。不设置则关闭：
    /// 其他服务端用不到这个字段。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub fill_missing_reasoning: bool,
    /// 请求的 [`Reasoning`](crate::Reasoning) 级别如何写。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub reasoning_format: ReasoningFormat,
    /// 把请求的 [`Request::cache_key`](crate::Request::cache_key) 作为 `prompt_cache_key` 发送，
    /// 用于接受该字段的服务端（OpenAI 接受）。默认关闭：其他服务端拒绝未知字段。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub prompt_cache_key: bool,
    /// 携带请求输出 token 上限的字段。
    #[serde(default, skip_serializing_if = "zx_util::default::is_default")]
    pub max_tokens_field: MaxTokensField,
}

impl BodyOptions {
    /// 拒绝会替换 provider 自己所设字段的额外字段。
    pub(crate) fn check(&self) -> anyhow::Result<()> {
        let fields = &self.extra_fields;
        if let Some(field) = fields.keys().find(|field| RESERVED_FIELDS.contains(&field.as_str())) {
            anyhow::bail!("request field {field:?} cannot be added: the provider sets it itself");
        }
        if self.prompt_cache_key && fields.contains_key("prompt_cache_key") {
            anyhow::bail!(
                "request field \"prompt_cache_key\" cannot be added: the provider sets it from the cache key"
            );
        }
        Ok(())
    }

    /// 由请求的推理级别决定、按这些选项的格式写出的第一个额外字段，例如 `reasoning_effort`：
    /// 这种字段只有不带级别的请求才发送（[`ReasoningFormat`]）。设置了级别的宿主拒绝这种字段，
    /// 使模型思考的强度只由一项设置决定。
    pub fn reasoning_overlap(&self) -> Option<String> {
        self.reasoning_format
            .fields()
            .iter()
            .find(|field| self.extra_fields.contains_key(**field))
            .map(ToString::to_string)
    }
}

/// 请求的推理级别如何写进请求体。
///
/// 各服务端不同，provider 不根据服务端的名字猜测：格式以它写出的字段命名，而不以服务命名。
///
/// 为请求选定级别时，格式的字段只由级别决定，每个级别都是如此，包括 `off`：
/// [`BodyOptions::extra_fields`] 为其中某个字段固定的值不随这个请求发送。
/// 不带级别的请求原样发送额外字段，格式什么也不写。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReasoningFormat {
    /// `reasoning_effort: "<level>"`，OpenAI 的字段。`off` 不发送任何内容，因为该字段没有这个取值。
    #[default]
    Effort,
    /// `thinking: {"type": "enabled"}` 加上 `reasoning_effort`，`off` 时为 `{"type": "disabled"}`，
    /// 用于以 `thinking` 对象开关 thinking 的服务端。
    Thinking,
    /// `reasoning: {"effort": "<level>"}`，`off` 时为 `none`，用于接受名为 `reasoning`
    /// 的对象的服务端。
    ReasoningObject,
}

impl ReasoningFormat {
    /// 这种格式写出的请求体字段：即由请求的级别决定的字段。
    pub(crate) fn fields(self) -> &'static [&'static str] {
        match self {
            ReasoningFormat::Effort => &["reasoning_effort"],
            ReasoningFormat::Thinking => &["thinking", "reasoning_effort"],
            ReasoningFormat::ReasoningObject => &["reasoning"],
        }
    }
}

/// 第一次之后的系统提示词改动如何发送。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SystemUpdates {
    /// 把各版本合并为开头的一条 system 消息，用于拒绝对话中途出现 system 消息的服务端。
    /// 提示词改动可能减少对上一个请求前缀的复用。
    #[default]
    Collapse,
    /// 在改动原来的位置发送。其他请求设置不变时，较早的消息仍是前缀。服务端必须接受对话中途的
    /// system 消息。
    Inline,
}

/// 携带请求输出 token 上限的请求体字段。
///
/// provider 不根据服务端的名字猜测这个字段。OpenAI API 已弃用 `max_tokens`，改用
/// `max_completion_tokens`，其 o 系列模型不接受旧字段；其他服务端接受哪一个，见它的文档。
/// 各取值以它写出的字段命名。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    /// `max_tokens`，上限最初的名字。
    #[default]
    MaxTokens,
    /// `max_completion_tokens`，在 OpenAI API 中取代它的名字。
    MaxCompletionTokens,
}

/// 为取值有名字的设置实现 `Display` 与 `FromStr`：使用 serde 给各变体的名字，使配置、
/// 请求的记录与消息对同一个值只有一种写法。解析时不区分大小写并忽略两侧空白；错误会列出所有名字。
macro_rules! named_values {
    ($($setting:ty),+) => {$(
        impl fmt::Display for $setting {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.serialize(f)
            }
        }

        impl std::str::FromStr for $setting {
            type Err = String;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                let name = text.trim().to_ascii_lowercase();
                let name: StrDeserializer<'_, NameError> = name.as_str().into_deserializer();
                Self::deserialize(name).map_err(|error| error.to_string())
            }
        }
    )+};
}

named_values!(ReasoningFormat, SystemUpdates, MaxTokensField);

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::openai::OpenAiCompatible;

    #[test]
    fn the_extra_field_a_reasoning_level_also_sets_is_named_by_the_format() {
        let options = |reasoning_format, field: &str| {
            let mut extra_fields = Map::new();
            extra_fields.insert(field.into(), json!(1));
            BodyOptions {
                reasoning_format,
                extra_fields,
                ..BodyOptions::default()
            }
        };
        assert_eq!(
            options(ReasoningFormat::Effort, "reasoning_effort").reasoning_overlap(),
            Some("reasoning_effort".into())
        );
        assert_eq!(
            options(ReasoningFormat::Thinking, "thinking").reasoning_overlap(),
            Some("thinking".into())
        );
        assert_eq!(options(ReasoningFormat::Effort, "thinking").reasoning_overlap(), None);
    }

    #[test]
    fn debug_output_never_contains_the_api_key() {
        let config = OpenAiConfig {
            api_key: ApiKey::fixed("sk-debug-secret"),
            ..OpenAiConfig::default()
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-debug-secret"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
    }

    #[test]
    fn building_the_provider_runs_the_shared_checks_of_its_settings() {
        for config in [
            OpenAiConfig {
                base_url: "ftp://example.com".into(),
                ..OpenAiConfig::default()
            },
            OpenAiConfig {
                idle_timeout: Duration::ZERO,
                ..OpenAiConfig::default()
            },
            OpenAiConfig {
                headers: vec![("bad name".into(), "x".into())],
                ..OpenAiConfig::default()
            },
            OpenAiConfig {
                provider_name: " ".into(),
                ..OpenAiConfig::default()
            },
        ] {
            assert!(OpenAiCompatible::new(config).is_err());
        }
    }

    #[test]
    fn the_authorization_header_comes_from_the_api_key() {
        let error = OpenAiCompatible::new(OpenAiConfig {
            headers: vec![("Authorization".into(), "Bearer x".into())],
            ..OpenAiConfig::default()
        })
        .err()
        .expect("the header is refused");
        assert!(error.to_string().contains("Authorization"), "{error}");
    }

    #[test]
    fn reasoning_formats_parse_by_name() {
        assert_eq!("Thinking".parse::<ReasoningFormat>(), Ok(ReasoningFormat::Thinking));
        assert_eq!(
            "reasoning-object".parse::<ReasoningFormat>(),
            Ok(ReasoningFormat::ReasoningObject)
        );
        assert!("other".parse::<ReasoningFormat>().is_err());
    }

    /// 检查 `values` 中每个值显示为记录中的名字，并能从该名字解析回来。
    fn assert_named<T>(values: &[T])
    where
        T: Copy + PartialEq + fmt::Debug + fmt::Display + Serialize + std::str::FromStr<Err = String>,
    {
        for value in values {
            let name = value.to_string();
            assert_eq!(serde_json::to_value(value).unwrap(), json!(name));
            assert_eq!(name.parse::<T>().as_ref(), Ok(value));
        }
    }

    #[test]
    fn a_named_setting_parses_from_the_name_it_displays_and_records() {
        assert_named(&[SystemUpdates::Collapse, SystemUpdates::Inline]);
        assert_named(&[
            ReasoningFormat::Effort,
            ReasoningFormat::Thinking,
            ReasoningFormat::ReasoningObject,
        ]);
        assert_named(&[MaxTokensField::MaxTokens, MaxTokensField::MaxCompletionTokens]);
        assert_eq!(SystemUpdates::Inline.to_string(), "inline");
        assert_eq!(ReasoningFormat::ReasoningObject.to_string(), "reasoning-object");
        assert_eq!(MaxTokensField::MaxCompletionTokens.to_string(), "max_completion_tokens");
    }

    #[test]
    fn an_unknown_name_is_refused_with_the_names_there_are() {
        let error = "sideways".parse::<SystemUpdates>().unwrap_err();
        assert!(error.contains("`collapse`") && error.contains("`inline`"), "{error}");
        let error = "max_output_tokens".parse::<MaxTokensField>().unwrap_err();
        assert!(
            error.contains("`max_tokens`") && error.contains("`max_completion_tokens`"),
            "{error}"
        );
    }

    #[test]
    fn a_cache_key_field_cannot_be_added_when_the_provider_sets_the_cache_key() {
        let mut extra_fields = Map::new();
        extra_fields.insert("prompt_cache_key".into(), json!("mine"));
        let error = OpenAiCompatible::new(OpenAiConfig {
            body: BodyOptions {
                prompt_cache_key: true,
                extra_fields,
                ..BodyOptions::default()
            },
            ..OpenAiConfig::default()
        })
        .map(|_| ())
        .unwrap_err();
        assert!(error.to_string().contains("prompt_cache_key"), "{error}");
    }
}
