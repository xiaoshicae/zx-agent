//! `[provider]` 表：由哪个 provider 访问模型（`api`），以及它的设置。zx-app 自己读取 `api`、
//! `apiKey` 与 `maxRetries`；其余的键都属于 provider。内置 provider 的键在读取文件时检查，
//! 连同会与推理强度冲突的请求字段；宿主登记的 provider 的键在构建其 agent 时检查。

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};
use zx_agent::ai::Reasoning;
use zx_agent::ai::anthropic::{AnthropicConfig, ApiKeyHeader};
use zx_agent::ai::openai::OpenAiConfig;
use zx_agent::ai::retry::RetryPolicy;

use super::env::variables;
use super::parsed;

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
    /// 按原样写出的 API key，占位符未替换，例如 `${OPENAI_API_KEY}`，或 key 本身；`None` 表示用
    /// provider 自己的变量。引用的变量没有值时表示没有 key，因为本地模型服务不需要 key。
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
        if let Some(api) = take_text(&mut table, "api")? {
            settings.api = api;
        }
        settings.api_key = take_text(&mut table, "apiKey")?;
        if let Some(retries) = table.remove("maxRetries") {
            settings.retry.max_retries = retries
                .try_into()
                .context("provider.maxRetries must be a count of retries")?;
        }
        settings.options = table;
        Ok(settings)
    }

    /// 检查 zx-app 读取的值与内置 provider 的键，同时对照 config.toml 的 `reasoning` 强度检查。
    pub(super) fn validate(&self, reasoning: Option<Reasoning>) -> Result<()> {
        ensure!(!self.api.trim().is_empty(), "provider.api must not be empty");
        if let Some(key) = &self.api_key {
            ensure!(!key.trim().is_empty(), "provider.apiKey must not be empty");
            // 它的变量在构建 provider 时读取；它引用了什么在这里检查。
            variables(key).map_err(|error| anyhow!("provider.apiKey: {error}"))?;
        }
        match self.api.as_str() {
            OPENAI => openai_config(&self.options, reasoning).map(drop),
            ANTHROPIC => anthropic_config(&self.options, reasoning).map(drop),
            // 宿主登记的 provider 自己检查自己的键。
            _ => Ok(()),
        }
    }
}

/// 从 `table` 中取出的 `key` 的文本。
fn take_text(table: &mut toml::Table, key: &str) -> Result<Option<String>> {
    match table.remove(key) {
        None => Ok(None),
        Some(toml::Value::String(text)) => Ok(Some(text)),
        Some(_) => anyhow::bail!("provider.{key} must be a string"),
    }
}

/// 内置 provider 读取的 `[provider]` 键。两者共用一个类型，因为 serde
/// 只有在类型列出了所有键时才拒绝未知的键：只属于 OpenAI 兼容 provider 的键，对另一个 provider
/// 另行拒绝（[`BuiltInKeys::refuse_openai_keys`]）。
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct BuiltInKeys {
    base_url: Option<String>,
    extra_fields: Map<String, Value>,
    headers: BTreeMap<String, String>,
    idle_timeout_secs: Option<u64>,
    system_updates: Option<String>,
    reasoning_format: Option<String>,
    max_tokens_field: Option<String>,
    fill_missing_reasoning: bool,
    prompt_cache_key: bool,
    api_key_header: Option<String>,
}

impl BuiltInKeys {
    /// 检查过的 `options` 的键：非空的地址、为正的空闲超时，以及有名字的请求字段与请求头。
    fn read(options: &toml::Table) -> Result<Self> {
        let keys: Self = toml::Value::Table(options.clone())
            .try_into()
            .context("invalid [provider] settings")?;
        ensure!(
            keys.base_url.as_deref().is_none_or(|url| !url.trim().is_empty()),
            "provider.baseUrl must not be empty"
        );
        ensure!(
            keys.idle_timeout_secs != Some(0),
            "provider.idleTimeoutSecs must be greater than zero"
        );
        ensure!(
            keys.extra_fields.keys().all(|field| !field.trim().is_empty()),
            "provider.extraFields: a field has no name"
        );
        for name in keys.headers.keys() {
            ensure!(!name.trim().is_empty(), "provider.headers: a header has no name");
        }
        Ok(keys)
    }

    /// 对 provider `api` 拒绝只有 OpenAI 兼容 provider 才读取的键。
    fn refuse_openai_keys(&self, api: &str) -> Result<()> {
        for (key, set) in [
            ("reasoningFormat", self.reasoning_format.is_some()),
            ("maxTokensField", self.max_tokens_field.is_some()),
            ("fillMissingReasoning", self.fill_missing_reasoning),
            ("promptCacheKey", self.prompt_cache_key),
        ] {
            ensure!(
                !set,
                "provider.{key} is a setting of the {OPENAI} provider, not of {api}"
            );
        }
        Ok(())
    }
}

/// 拒绝 `headers` 中名为 `key_header` 的请求头，它携带 API key。
fn refuse_key_header(headers: &BTreeMap<String, String>, key_header: &str) -> Result<()> {
    for name in headers.keys() {
        ensure!(
            !name.trim().eq_ignore_ascii_case(key_header),
            "provider.headers: {key_header} comes from the API key (provider.apiKey); it cannot be set as a header"
        );
    }
    Ok(())
}

/// `options` 给出的 OpenAI 兼容 provider 设置，叠加在其默认值之上并经过检查，也对照 `reasoning`
/// 强度检查；不含 API key，它由装配读取。
pub(crate) fn openai_config(options: &toml::Table, reasoning: Option<Reasoning>) -> Result<OpenAiConfig> {
    let BuiltInKeys {
        base_url,
        extra_fields,
        headers,
        idle_timeout_secs,
        system_updates,
        reasoning_format,
        max_tokens_field,
        fill_missing_reasoning,
        prompt_cache_key,
        api_key_header,
    } = BuiltInKeys::read(options)?;
    refuse_key_header(&headers, "Authorization")?;
    ensure!(
        api_key_header.is_none(),
        "provider.apiKeyHeader is a setting of the {ANTHROPIC} provider, not of {OPENAI}"
    );
    let mut config = OpenAiConfig::default();
    if let Some(url) = base_url {
        config.base_url = url;
    }
    if let Some(updates) = parsed("provider.systemUpdates", system_updates)? {
        config.body.system_updates = updates;
    }
    if let Some(format) = parsed("provider.reasoningFormat", reasoning_format)? {
        config.body.reasoning_format = format;
    }
    if let Some(field) = parsed("provider.maxTokensField", max_tokens_field)? {
        config.body.max_tokens_field = field;
    }
    config.body.fill_missing_reasoning = fill_missing_reasoning;
    config.body.prompt_cache_key = prompt_cache_key;
    config.body.extra_fields = extra_fields;
    config.headers = headers.into_iter().collect();
    if let Some(secs) = idle_timeout_secs {
        config.idle_timeout = Duration::from_secs(secs);
    }
    if reasoning.is_some()
        && let Some(field) = config.body.reasoning_overlap()
    {
        anyhow::bail!(
            "provider.extraFields.{field} conflicts with reasoning, which sets it with provider.reasoningFormat {}; use one of them",
            config.body.reasoning_format
        );
    }
    Ok(config)
}

/// `options` 给出的 Anthropic Messages API provider 设置，叠加在其默认值之上并经过检查，也对照
/// `reasoning` 强度检查；不含 API key，它由装配读取。
pub(crate) fn anthropic_config(options: &toml::Table, reasoning: Option<Reasoning>) -> Result<AnthropicConfig> {
    let keys = BuiltInKeys::read(options)?;
    keys.refuse_openai_keys(ANTHROPIC)?;
    let BuiltInKeys {
        base_url,
        extra_fields,
        headers,
        idle_timeout_secs,
        system_updates,
        // 上面已拒绝：只属于 OpenAI 兼容 provider 的键。
        reasoning_format: _,
        max_tokens_field: _,
        fill_missing_reasoning: _,
        prompt_cache_key: _,
        api_key_header,
    } = keys;
    let api_key_header: ApiKeyHeader = parsed("provider.apiKeyHeader", api_key_header)?.unwrap_or_default();
    refuse_key_header(&headers, api_key_header.name())?;
    let mut config = AnthropicConfig {
        api_key_header,
        ..AnthropicConfig::default()
    };
    // 地址、请求字段、请求头与空闲超时的设置方式与 OpenAI 兼容 provider 相同：
    // 两种配置没有可以共用来设置它们的类型。
    if let Some(url) = base_url {
        config.base_url = url;
    }
    if let Some(updates) = parsed("provider.systemUpdates", system_updates)? {
        config.body.system_updates = updates;
    }
    config.body.extra_fields = extra_fields;
    config.headers = headers.into_iter().collect();
    if let Some(secs) = idle_timeout_secs {
        config.idle_timeout = Duration::from_secs(secs);
    }
    if reasoning.is_some()
        && let Some(field) = config.body.reasoning_overlap()
    {
        anyhow::bail!("provider.extraFields.{field} conflicts with reasoning, which sets it; use one of them");
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use zx_agent::ai::anthropic;
    use zx_agent::ai::openai::{MaxTokensField, ReasoningFormat, SystemUpdates};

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
        assert!(
            error.contains("provider.apiKeyHeader is a setting of the anthropic provider"),
            "{error}"
        );
    }

    #[test]
    fn the_common_keys_are_read_out_and_the_rest_left_to_the_provider() {
        let settings = ProviderSettings::from_table(table(
            "api = 'anthropic'\napiKey = '${KEY}'\nmaxRetries = 0\nbaseUrl = 'http://x'",
        ))
        .unwrap();
        assert_eq!(settings.api, ANTHROPIC);
        assert_eq!(settings.api_key.as_deref(), Some("${KEY}"));
        assert_eq!(settings.retry.max_retries, 0);
        assert_eq!(settings.options, table("baseUrl = 'http://x'"));
        let defaults = ProviderSettings::default();
        assert_eq!((defaults.api.as_str(), defaults.api_key), (OPENAI, None));
    }

    #[test]
    fn an_api_key_that_names_no_variable_as_it_should_is_refused() {
        let broken = ProviderSettings::from_table(table("apiKey = '${KEY'")).unwrap();
        let error = format!("{:#}", broken.validate(None).unwrap_err());
        assert!(error.starts_with("provider.apiKey: ${KEY is no placeholder"), "{error}");
        // shell 写法的变量会被当作 key 本身发送。
        let unbraced = ProviderSettings::from_table(table("apiKey = '$OPENAI_API_KEY'")).unwrap();
        let error = format!("{:#}", unbraced.validate(None).unwrap_err());
        assert!(
            error.starts_with("provider.apiKey: $OPENAI_API_KEY is no placeholder: write ${OPENAI_API_KEY}"),
            "{error}"
        );
        // 原样写出时，key 按原样使用。
        let literal = ProviderSettings::from_table(table("apiKey = 'sk-1'")).unwrap();
        assert!(literal.validate(None).is_ok());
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
        assert_eq!(config.base_url, "http://localhost:8000/v1");
        assert_eq!(config.body.system_updates, SystemUpdates::Inline);
        assert_eq!(config.body.reasoning_format, ReasoningFormat::Thinking);
        assert_eq!(config.body.max_tokens_field, MaxTokensField::MaxCompletionTokens);
        assert!(config.body.fill_missing_reasoning && config.body.prompt_cache_key);
        assert_eq!(config.body.extra_fields.get("top_k"), Some(&serde_json::json!(5)));
        assert_eq!(config.headers, [("X-Route".to_string(), "eu".to_string())]);
        assert_eq!(config.idle_timeout, Duration::from_secs(15));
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
        assert_eq!(config.base_url, "https://gateway.example/anthropic");
        assert_eq!(config.body.system_updates, anthropic::SystemUpdates::Inline);
        assert_eq!(config.idle_timeout, Duration::from_secs(30));
        assert!(config.body.extra_fields.contains_key("metadata"));
        assert_eq!(config.headers, [("anthropic-beta".to_string(), "x".to_string())]);
    }

    #[test]
    fn a_key_the_provider_does_not_read_is_refused() {
        let error = format!(
            "{:#}",
            anthropic_config(&table("reasoningFormat = 'thinking'"), None).unwrap_err()
        );
        assert!(
            error.contains("provider.reasoningFormat is a setting of the openai provider"),
            "{error}"
        );
        let error = format!("{:#}", anthropic_config(&table("typo = 1"), None).unwrap_err());
        assert!(error.contains("unknown field `typo`"), "{error}");
        let error = format!(
            "{:#}",
            anthropic_config(&table("headers = { X-Api-Key = 'k' }"), None).unwrap_err()
        );
        assert!(error.contains("x-api-key comes from the API key"), "{error}");
        let error = format!(
            "{:#}",
            anthropic_config(&table("systemUpdates = 'merge'"), None).unwrap_err()
        );
        assert!(error.contains("provider.systemUpdates: unknown variant"), "{error}");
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
