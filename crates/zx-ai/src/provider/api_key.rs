//! provider 用于认证的 API key：没有、每个请求都用同一个，或每次请求前索取。

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;

/// 请求的 API key 从哪里来，供需要 key 认证的 provider 使用。
#[derive(Clone, Default)]
pub enum ApiKey {
    /// 没有 key：请求不带凭据。
    #[default]
    None,
    /// 每个请求都用同一个 key。
    Fixed(String),
    /// 每次请求前索取的 key，用于会过期的凭据（pi: `getApiKey`）。索取失败时请求以
    /// [`ProviderErrorKind::ApiKeyUnusable`](crate::ProviderErrorKind::ApiKeyUnusable) 失败，
    /// 不重试。
    Dynamic(Arc<dyn ApiKeySource>),
}

/// 为下一个请求提供 key；见 [`ApiKey::Dynamic`]。
#[async_trait]
pub trait ApiKeySource: Send + Sync {
    /// 要发送的 key，每次请求前在该请求的任务上索取，所以来源可以在这里经网络刷新过期的 key。
    /// provider 限制等待时间，请求被取消时停止等待。
    async fn api_key(&self) -> Result<String, String>;
}

impl ApiKey {
    /// 一个固定的 key；空的 key 等于没有 key。
    pub fn fixed(key: impl Into<String>) -> Self {
        let key = key.into();
        if key.is_empty() { Self::None } else { Self::Fixed(key) }
    }

    /// 下一个请求的 key，或 `None` 表示不发送凭据，空 key 不论以哪种方式给出都是如此。
    /// 动态来源失败时失败，带上它的原因。
    pub async fn resolve(&self) -> Result<Option<String>, String> {
        let key = match self {
            Self::None => return Ok(None),
            Self::Fixed(key) => key.clone(),
            Self::Dynamic(source) => source.api_key().await?,
        };
        Ok((!key.is_empty()).then_some(key))
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Debug 输出可能进入日志与 panic 消息；key 不能。
        f.write_str(match self {
            Self::None => "none",
            Self::Fixed(_) => "[REDACTED]",
            Self::Dynamic(_) => "[dynamic]",
        })
    }
}

impl From<Option<String>> for ApiKey {
    fn from(key: Option<String>) -> Self {
        key.map_or(Self::None, Self::fixed)
    }
}

impl From<String> for ApiKey {
    fn from(key: String) -> Self {
        Self::fixed(key)
    }
}

impl From<&str> for ApiKey {
    fn from(key: &str) -> Self {
        Self::fixed(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_fixed_unless_it_is_empty() {
        assert!(matches!(ApiKey::fixed(""), ApiKey::None));
        assert!(matches!(ApiKey::from(Some("k".to_string())), ApiKey::Fixed(key) if key == "k"));
    }

    #[test]
    fn a_key_is_never_shown() {
        assert_eq!(format!("{:?}", ApiKey::fixed("sk-secret")), "[REDACTED]");
    }

    #[tokio::test]
    async fn an_empty_key_sends_no_credentials_however_it_is_given() {
        struct Empty;
        #[async_trait]
        impl ApiKeySource for Empty {
            async fn api_key(&self) -> Result<String, String> {
                Ok(String::new())
            }
        }
        for key in [ApiKey::Fixed(String::new()), ApiKey::Dynamic(Arc::new(Empty))] {
            assert_eq!(key.resolve().await, Ok(None), "{key:?}");
        }
    }
}
