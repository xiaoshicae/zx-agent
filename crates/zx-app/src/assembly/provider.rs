//! agent 的 provider：按 config.toml 在 `provider.api` 中所给名字登记的工厂，用 `[provider]`
//! 表构建它。`openai` 与 `anthropic` 是内置的；宿主用
//! [`Application::register_provider`](super::Application::register_provider) 登记其他 provider。

use std::sync::Arc;

use anyhow::{Context, Result};
use zx_agent::ai::anthropic::AnthropicMessages;
use zx_agent::ai::openai::OpenAiCompatible;
use zx_agent::ai::{Provider, Proxy, Reasoning};
use zx_util::registry::Registry;

use super::settings::BASE_URL_ENV;
use crate::config::{ANTHROPIC, OPENAI, anthropic_config, openai_config};

/// 构建 config.toml 在 `provider.api` 中指名的 provider。
pub trait ProviderFactory: Send + Sync {
    /// config.toml 没写 `provider.apiKey` 时存放 API key 的变量。
    fn api_key_env(&self) -> &str;

    /// `input` 所描述的 provider，agent 的会话向它发请求。设置无法使用时失败；错误中按 config.toml
    /// 的写法给出键名。
    fn build(&self, input: ProviderInput<'_>) -> Result<Arc<dyn Provider>>;
}

/// 工厂构建 provider 所用的材料。
pub struct ProviderInput<'a> {
    /// `[provider]` 表中属于 provider 自己的键，占位符已替换：除 `api`、`apiKey` 与 `maxRetries`
    /// 外的全部。
    pub options: &'a toml::Table,
    /// 变量中存放的 key（有的话）。
    pub api_key: Option<String>,
    /// config.toml 的推理强度，供设置可能与之冲突的工厂使用。
    pub reasoning: Option<Reasoning>,
    /// provider 的请求怎样到达网络：经 config.toml `[proxy]` 中的代理，否则按环境变量。
    pub proxy: &'a Proxy,
}

/// config.toml 没写 `provider.apiKey` 时，存放 OpenAI 兼容 provider 的 API key 的变量。
const DEFAULT_OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";
/// config.toml 没写 `provider.apiKey` 时，存放 Anthropic provider 的 API key 的变量。
const DEFAULT_ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// 每个应用都有的 provider，按名字。
pub(super) fn built_in() -> Registry<dyn ProviderFactory> {
    let openai: Arc<dyn ProviderFactory> = Arc::new(OpenAi);
    let anthropic: Arc<dyn ProviderFactory> = Arc::new(Anthropic);
    Registry::new(
        "provider",
        vec![(OPENAI.to_string(), openai), (ANTHROPIC.to_string(), anthropic)],
    )
}

/// provider 的某项设置（可能已被 `ZX_BASE_URL` 替换）无效时的措辞。
fn invalid_settings() -> String {
    format!("invalid [provider] settings in config.toml, or {BASE_URL_ENV} in place of its baseUrl")
}

/// OpenAI 兼容服务的 provider。
struct OpenAi;

impl ProviderFactory for OpenAi {
    fn api_key_env(&self) -> &str {
        DEFAULT_OPENAI_API_KEY_ENV
    }

    fn build(&self, input: ProviderInput<'_>) -> Result<Arc<dyn Provider>> {
        let mut config = openai_config(input.options, input.reasoning)?;
        config.api_key = input.api_key.into();
        config.proxy = input.proxy.clone();
        let provider = OpenAiCompatible::new(config).with_context(invalid_settings)?;
        Ok(Arc::new(provider))
    }
}

/// Anthropic Messages API 的 provider。
struct Anthropic;

impl ProviderFactory for Anthropic {
    fn api_key_env(&self) -> &str {
        DEFAULT_ANTHROPIC_API_KEY_ENV
    }

    fn build(&self, input: ProviderInput<'_>) -> Result<Arc<dyn Provider>> {
        let mut config = anthropic_config(input.options, input.reasoning)?;
        config.api_key = input.api_key.into();
        config.proxy = input.proxy.clone();
        let provider = AnthropicMessages::new(config).with_context(invalid_settings)?;
        Ok(Arc::new(provider))
    }
}

#[cfg(test)]
mod tests {
    use zx_agent::ai::Proxies;

    use super::*;

    fn options(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn built(api: &str, text: &str, reasoning: Option<Reasoning>) -> Result<Arc<dyn Provider>> {
        let registered = built_in();
        registered.get(api).map_err(anyhow::Error::msg)?.build(ProviderInput {
            options: &options(text),
            api_key: None,
            reasoning,
            proxy: &Proxy::Direct,
        })
    }

    #[test]
    fn the_built_in_providers_are_found_by_name() {
        let openai = built(OPENAI, "promptCacheKey = true", None).unwrap();
        assert_eq!(openai.name(), "openai-compatible");
        let anthropic = built(ANTHROPIC, "", None).unwrap();
        assert_eq!(anthropic.name(), "anthropic");
    }

    #[test]
    fn the_built_in_factories_check_the_settings_against_the_reasoning_level() {
        for (api, text) in [
            (OPENAI, "extraFields = { reasoning_effort = 'high' }"),
            (ANTHROPIC, "extraFields = { thinking = { type = 'disabled' } }"),
        ] {
            let error = format!("{:#}", built(api, text, Some(Reasoning::Low)).err().unwrap());
            assert!(error.contains("conflicts with reasoning"), "{api}: {error}");
            built(api, text, None).unwrap();
        }
    }

    #[test]
    fn the_built_in_factories_send_through_the_proxy_they_are_given() {
        // 客户端拒绝了这个代理，说明代理确实传到了 provider。
        let proxy = Proxy::Through(Proxies {
            https: Some("socks5://proxy.internal:1080".into()),
            ..Proxies::default()
        });
        let registered = built_in();
        for api in [OPENAI, ANTHROPIC] {
            let built = registered.get(api).unwrap().build(ProviderInput {
                options: &options(""),
                api_key: None,
                reasoning: None,
                proxy: &proxy,
            });
            let error = format!("{:#}", built.err().unwrap());
            assert!(error.contains("not socks5://"), "{api}: {error}");
        }
    }

    #[test]
    fn an_address_requests_cannot_go_to_names_where_it_may_come_from() {
        let error = format!("{:#}", built(ANTHROPIC, "baseUrl = 'ftp://x'", None).err().unwrap());
        assert!(
            error.contains(BASE_URL_ENV) && error.contains("http or https"),
            "{error}"
        );
    }
}
