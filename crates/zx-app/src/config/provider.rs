//! `[provider]` 表：由哪个 provider 访问模型（`api`），以及它的设置。zx-app 自己读取 `api`、
//! `apiKey` 与 `maxRetries`；其余的键都属于 provider。内置 provider 的键在读取文件时检查，
//! 连同会与推理强度冲突的请求字段；宿主登记的 provider 的键在构建其 agent 时检查。

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use zx_ai::anthropic::AnthropicConfig;
use zx_ai::openai::OpenAiConfig;
use zx_ai::retry::RetryPolicy;
use zx_ai::{HttpSettings, Reasoning};

/// 访问 OpenAI 兼容服务的内置 provider；`provider.api` 没有指名其他 provider 时，config.toml
/// 指的就是它。
pub const OPENAI: &str = "openai";

/// 访问 Anthropic Messages API 的内置 provider。
pub const ANTHROPIC: &str = "anthropic";

/// `[provider]` 表：怎样访问模型。
#[derive(Clone, Debug)]
pub struct ProviderSettings {
    /// provider，按其登记的名字：[`OPENAI`]、[`ANTHROPIC`]，
    /// 或宿主登记的名字（[`Application::register_provider`](crate::Application::register_provider)）。
    pub api: String,
    /// provider 自己的键，按 config.toml 的写法：表中除 `api`、`apiKey` 与 `maxRetries` 外的全部。
    pub options: toml::Table,
    /// API key，空的表示没有 key，因为本地模型服务不需要它；`None` 表示用 provider 自己的变量
    /// （[`ProviderFactory::api_key_env`](crate::ProviderFactory::api_key_env)）。
    pub api_key: Option<String>,
    /// provider 的临时性错误怎样重试；文件只设置次数。
    pub retry: RetryPolicy,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            api: OPENAI.to_string(),
            options: toml::Table::new(),
            api_key: None,
            retry: RetryPolicy::default(),
        }
    }
}

impl ProviderSettings {
    /// `[provider]` 表给出的设置，叠加在默认值之上。
    pub(super) fn from_table(mut table: toml::Table) -> Result<Self> {
        let mut settings = Self::default();
        if let Some(api) = take(&mut table, "api")? {
            settings.api = api;
        }
        settings.api_key = take(&mut table, "apiKey")?;
        if let Some(retries) = take(&mut table, "maxRetries")? {
            settings.retry.max_retries = retries;
        }
        settings.options = table;
        Ok(settings)
    }

    /// 检查 zx-app 读取的值与内置 provider 的键，同时对照 config.toml 的 `reasoning` 强度检查。
    pub(super) fn validate(&self, reasoning: Option<Reasoning>) -> Result<()> {
        ensure!(!self.api.trim().is_empty(), "provider.api must not be empty");
        match self.api.as_str() {
            OPENAI => openai_config(&self.options, reasoning).map(drop),
            ANTHROPIC => anthropic_config(&self.options, reasoning).map(drop),
            // 宿主登记的 provider 自己检查自己的键。
            _ => Ok(()),
        }
    }
}

/// 从 `table` 中取出的 `key` 的值。
fn take<T: DeserializeOwned>(table: &mut toml::Table, key: &str) -> Result<Option<T>> {
    let value = table.remove(key).map(toml::Value::try_into);
    value.transpose().with_context(|| format!("provider.{key}"))
}

/// 从 `keys` 中取出怎样连接服务的设置，写进 `http`；`key_header` 携带 API key，不能再作为请求头给出。
fn connect(http: &mut HttpSettings, keys: &mut toml::Table, key_header: &str) -> Result<()> {
    if let Some(url) = take::<String>(keys, "baseUrl")? {
        ensure!(!url.trim().is_empty(), "provider.baseUrl must not be empty");
        http.base_url = url;
    }
    if let Some(secs) = take(keys, "idleTimeoutSecs")? {
        ensure!(secs > 0, "provider.idleTimeoutSecs must be greater than zero");
        http.idle_timeout = Duration::from_secs(secs);
    }
    let headers: BTreeMap<String, String> = take(keys, "headers")?.unwrap_or_default();
    for name in headers.keys().map(|name| name.trim()) {
        ensure!(!name.is_empty(), "provider.headers: a header has no name");
        ensure!(
            !name.eq_ignore_ascii_case(key_header),
            "provider.headers: {key_header} comes from the API key (provider.apiKey); it cannot be set as a header"
        );
    }
    http.headers = headers.into_iter().collect();
    Ok(())
}

/// 取走连接设置之后剩下的 `keys`：provider 自己的请求体设置，它的类型拒绝不认识的键。
fn body<T: DeserializeOwned>(keys: toml::Table) -> Result<T> {
    toml::Value::Table(keys)
        .try_into()
        // 错误只列出请求体的键，所以说明还有别的。
        .context("invalid [provider] settings (besides connection keys such as baseUrl)")
}

/// 检查加进请求体的字段 `fields`：都有名字；推理强度已给出时，没有一个（`overlap`）也由它设置。
fn check_extra_fields(
    fields: &Map<String, Value>,
    overlap: Option<String>,
    reasoning: Option<Reasoning>,
) -> Result<()> {
    ensure!(
        fields.keys().all(|field| !field.trim().is_empty()),
        "provider.extraFields: a field has no name"
    );
    if let (Some(_), Some(field)) = (reasoning, overlap) {
        anyhow::bail!("provider.extraFields.{field} conflicts with reasoning, which sets it; use one of them");
    }
    Ok(())
}

/// `options` 给出的 OpenAI 兼容 provider 设置，叠加在其默认值之上并经过检查，也对照 `reasoning`
/// 强度检查；不含 API key，它由装配读取。
pub(crate) fn openai_config(options: &toml::Table, reasoning: Option<Reasoning>) -> Result<OpenAiConfig> {
    let mut keys = options.clone();
    let mut config = OpenAiConfig::default();
    connect(&mut config.http, &mut keys, "Authorization")?;
    config.body = body(keys)?;
    check_extra_fields(&config.body.extra_fields, config.body.reasoning_overlap(), reasoning)?;
    Ok(config)
}

/// `options` 给出的 Anthropic Messages API provider 设置，叠加在其默认值之上并经过检查，也对照
/// `reasoning` 强度检查；不含 API key，它由装配读取。
pub(crate) fn anthropic_config(options: &toml::Table, reasoning: Option<Reasoning>) -> Result<AnthropicConfig> {
    let mut keys = options.clone();
    let mut config = AnthropicConfig {
        api_key_header: take(&mut keys, "apiKeyHeader")?.unwrap_or_default(),
        ..AnthropicConfig::default()
    };
    connect(&mut config.http, &mut keys, config.api_key_header.name())?;
    config.body = body(keys)?;
    check_extra_fields(&config.body.extra_fields, config.body.reasoning_overlap(), reasoning)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use zx_ai::SystemUpdates;
    use zx_ai::anthropic::ApiKeyHeader;
    use zx_ai::openai::{MaxTokensField, ReasoningFormat};

    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn the_anthropic_key_may_go_as_a_bearer_token_and_no_header_may_carry_it_too() {
        let bearer = anthropic_config(&table("apiKeyHeader = 'authorization'"), None).unwrap();
        assert_eq!(bearer.api_key_header, ApiKeyHeader::Authorization);
        let error = format!(
            "{:#}",
            anthropic_config(
                &table("apiKeyHeader = 'authorization'\nheaders = { Authorization = 'Bearer x' }"),
                None
            )
            .unwrap_err()
        );
        assert!(
            error.contains("provider.headers: authorization comes from the API key"),
            "{error}"
        );
        // 默认情况下 key 以 x-api-key 发送，此时可以设置网关自己的 Authorization。
        assert!(anthropic_config(&table("headers = { Authorization = 'Bearer x' }"), None).is_ok());
        let error = format!(
            "{:#}",
            openai_config(&table("apiKeyHeader = 'authorization'"), None).unwrap_err()
        );
        assert!(error.contains("unknown field `apiKeyHeader`"), "{error}");
    }

    #[test]
    fn the_common_keys_are_read_out_and_the_rest_left_to_the_provider() {
        let settings = ProviderSettings::from_table(table(
            "api = 'anthropic'\napiKey = 'sk-1'\nmaxRetries = 0\nbaseUrl = 'http://x'",
        ))
        .unwrap();
        assert_eq!(settings.api, ANTHROPIC);
        assert_eq!(settings.api_key.as_deref(), Some("sk-1"));
        assert_eq!(settings.retry.max_retries, 0);
        assert_eq!(settings.options, table("baseUrl = 'http://x'"));
        let defaults = ProviderSettings::default();
        assert_eq!((defaults.api.as_str(), defaults.api_key), (OPENAI, None));
    }

    #[test]
    fn the_openai_keys_set_the_settings_of_its_provider() {
        let config = openai_config(
            &table(
                "baseUrl = 'http://localhost:8000/v1'\nsystemUpdates = 'inline'\nreasoningFormat = 'thinking'\n\
             maxTokensField = 'max_completion_tokens'\nfillMissingReasoning = true\npromptCacheKey = true\n\
             idleTimeoutSecs = 15\nextraFields = { top_k = 5 }\nheaders = { X-Route = 'eu' }",
            ),
            None,
        )
        .unwrap();
        assert_eq!(config.http.base_url, "http://localhost:8000/v1");
        assert_eq!(config.body.system_updates, SystemUpdates::Inline);
        assert_eq!(config.body.reasoning_format, ReasoningFormat::Thinking);
        assert_eq!(config.body.max_tokens_field, MaxTokensField::MaxCompletionTokens);
        assert!(config.body.fill_missing_reasoning && config.body.prompt_cache_key);
        assert_eq!(config.body.extra_fields.get("top_k"), Some(&serde_json::json!(5)));
        assert_eq!(config.http.headers, [("X-Route".to_string(), "eu".to_string())]);
        assert_eq!(config.http.idle_timeout, Duration::from_secs(15));
    }

    #[test]
    fn the_anthropic_keys_set_the_settings_of_its_provider() {
        let config = anthropic_config(
            &table(
                "baseUrl = 'https://gateway.example/anthropic'\nsystemUpdates = 'inline'\nidleTimeoutSecs = 30\n\
             extraFields = { metadata = { user_id = 'u' } }\nheaders = { anthropic-beta = 'x' }",
            ),
            None,
        )
        .unwrap();
        assert_eq!(config.http.base_url, "https://gateway.example/anthropic");
        assert_eq!(config.body.system_updates, SystemUpdates::Inline);
        assert_eq!(config.http.idle_timeout, Duration::from_secs(30));
        assert!(config.body.extra_fields.contains_key("metadata"));
        assert_eq!(config.http.headers, [("anthropic-beta".to_string(), "x".to_string())]);
    }

    #[test]
    fn a_key_the_provider_does_not_read_is_refused() {
        let error = format!(
            "{:#}",
            anthropic_config(&table("reasoningFormat = 'thinking'"), None).unwrap_err()
        );
        assert!(error.contains("unknown field `reasoningFormat`"), "{error}");
        let error = format!("{:#}", anthropic_config(&table("typo = 1"), None).unwrap_err());
        assert!(error.contains("unknown field `typo`"), "{error}");
        // 列出的键里没有连接的键，错误另外提到它们。
        let error = format!(
            "{:#}",
            openai_config(&table("base_url = 'http://x'"), None).unwrap_err()
        );
        assert!(
            error.contains("unknown field `base_url`") && error.contains("baseUrl"),
            "{error}"
        );
        let error = format!(
            "{:#}",
            anthropic_config(&table("headers = { X-Api-Key = 'k' }"), None).unwrap_err()
        );
        assert!(error.contains("x-api-key comes from the API key"), "{error}");
        let error = format!(
            "{:#}",
            anthropic_config(&table("systemUpdates = 'merge'"), None).unwrap_err()
        );
        assert!(
            error.contains("unknown variant `merge`") && error.contains("in `systemUpdates`"),
            "{error}"
        );
        let error = format!(
            "{:#}",
            anthropic_config(&table("apiKeyHeader = 'bearer'"), None).unwrap_err()
        );
        assert!(error.contains("provider.apiKeyHeader: unknown variant"), "{error}");
        // 宿主登记的 provider 自己检查自己的键。
        let custom = ProviderSettings {
            api: "mine".into(),
            options: table("anything = 1"),
            ..ProviderSettings::default()
        };
        custom.validate(Some(Reasoning::Low)).unwrap();
    }

    /// `text` 给出的 `api` 的设置，对照推理强度 `Low` 检查。
    fn with_reasoning(api: &str, text: &str) -> Result<()> {
        let options = table(text);
        match api {
            OPENAI => openai_config(&options, Some(Reasoning::Low)).map(drop),
            _ => anthropic_config(&options, Some(Reasoning::Low)).map(drop),
        }
    }

    #[test]
    fn extra_fields_that_the_reasoning_level_sets_are_refused() {
        for (api, text, expected) in [
            (
                OPENAI,
                "extraFields = { reasoning_effort = 'high' }",
                "provider.extraFields.reasoning_effort conflicts with reasoning",
            ),
            (
                OPENAI,
                "reasoningFormat = 'thinking'\nextraFields = { thinking = { type = 'enabled' } }",
                "provider.extraFields.thinking conflicts with reasoning",
            ),
            (
                ANTHROPIC,
                "extraFields = { thinking = { type = 'disabled' } }",
                "provider.extraFields.thinking.type conflicts with reasoning",
            ),
            (
                ANTHROPIC,
                "extraFields = { thinking = { display = 'omitted' } }",
                "provider.extraFields.thinking.display conflicts with reasoning",
            ),
            (
                ANTHROPIC,
                "extraFields = { output_config = { effort = 'max' } }",
                "provider.extraFields.output_config.effort conflicts with reasoning",
            ),
        ] {
            let error = format!("{:#}", with_reasoning(api, text).unwrap_err());
            assert!(error.contains(expected), "{api}, {text}: {error}");
        }
        // 没有推理强度时，这个字段是唯一设置强度的地方；`output_config` 的其他设置与推理强度无关。
        openai_config(&table("extraFields = { reasoning_effort = 'high' }"), None).unwrap();
        anthropic_config(&table("extraFields = { thinking = { type = 'disabled' } }"), None).unwrap();
        with_reasoning(
            ANTHROPIC,
            "extraFields = { output_config = { format = { type = 'json_schema', schema = {} } } }",
        )
        .unwrap();
        // `thinking` 的其他设置也与之无关，例如 API 如何处理绑定到另一个对话的 thinking。
        with_reasoning(
            ANTHROPIC,
            "extraFields = { thinking = { block_binding = { prefix_mismatch_behavior = 'drop_block' } } }",
        )
        .unwrap();
    }
}
