//! 各聊天平台（每个都是一个 [`ImChannel`]），以及所有平台共用的部分：HTTP 客户端；设置给出的地址，
//! 在建通道时检查；在大小限制内读取下载的文件；拆分长文本；以及下面的 `socket` 与 `rate_limit`。
//! 平台使用这些共用件，不使用其他平台的任何东西。每个平台经 [`PlatformFactory`] 由 im.toml
//! 中自己的段建出通道，工厂以段名登记。
//!
//! - `slack`：Slack，经 Socket Mode 与 Web API
//! - `feishu`：飞书，经其长连接与开放 API（feature `feishu`）
//! - `socket`：平台投递事件所用的 WebSocket：打开、保活与读取，以及连不上时的等待
//! - `rate_limit`：等过限频，以及控制发往一个聊天的节奏

#[cfg(feature = "feishu")]
mod feishu;
mod rate_limit;
mod slack;
mod socket;

use std::sync::Arc;
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use zx_ai::Proxy;
use zx_ai::http_client::with_proxy;
use zx_app::config::{Credentials, Holds, expand_table};
use zx_util::registry::Registry;

#[cfg(feature = "feishu")]
pub use self::feishu::{FeishuChannel, FeishuConfig};
pub(crate) use self::rate_limit::RATE_LIMIT_BUDGET;
pub use self::slack::{SlackChannel, SlackConfig};
use crate::{CardLabels, ErrorReport, ImChannel, ImError};

/// 内置平台登记用的名字，也是它们的通道的名字。不含飞书的构建也知道飞书的名字，
/// 以便按名字拒绝它的段。
const SLACK: &str = "slack";
const FEISHU: &str = "feishu";

/// 由 im.toml 中与平台登记名同名的段建出平台的通道
/// （[`Program::register_platform`](crate::Program::register_platform)）。
pub trait PlatformFactory: Send + Sync {
    /// `input` 描述的通道。段无法使用时失败，报错按 im.toml 的写法列出键名；凭据读不出时也失败。
    fn build(&self, input: PlatformInput<'_>) -> anyhow::Result<BuiltChannel>;
}

/// 建出平台通道所用的材料。
pub struct PlatformInput<'a> {
    /// im.toml 中该平台的段。
    pub section: &'a toml::Table,
    /// 审批卡片的文案：`[cardLabels]` 覆盖英文默认值。
    pub labels: &'a CardLabels,
    /// 通道遇到问题但继续运行时报告的地方：操作日志，写成带平台名的 `failed` 行。
    pub on_error: ErrorReport,
    /// 通道连接平台（API 与 WebSocket）的方式：经 config.toml 的 `[proxy]` 中的代理；没有配置时，
    /// HTTP 请求走环境中的代理，WebSocket 直连。
    pub proxy: &'a Proxy,
}

/// 工厂建出的通道。
pub struct BuiltChannel {
    /// 它的名字就是其平台登记用的名字（[`ImChannel::platform`]）。
    pub channel: Arc<dyn ImChannel>,
    /// 平台的凭据，即其段给出的值（[`expand_table`]）：命令看不到它们的变量，
    /// 工具输出中的这些值会被脱敏。
    pub credentials: Credentials,
}

/// 每个程序都有的平台：Slack 与飞书；不含飞书的构建会拒绝飞书。
pub(crate) fn built_in() -> Registry<dyn PlatformFactory> {
    let slack: Arc<dyn PlatformFactory> = Arc::new(slack::Slack);
    #[cfg(feature = "feishu")]
    let feishu: Arc<dyn PlatformFactory> = Arc::new(feishu::Feishu);
    #[cfg(not(feature = "feishu"))]
    let feishu: Arc<dyn PlatformFactory> = Arc::new(NotBuilt);
    Registry::new(
        "IM platform",
        vec![(SLACK.to_string(), slack), (FEISHU.to_string(), feishu)],
    )
}

/// 不含飞书的构建中飞书的占位，用来按名字拒绝它的段。
#[cfg(not(feature = "feishu"))]
struct NotBuilt;

#[cfg(not(feature = "feishu"))]
impl PlatformFactory for NotBuilt {
    fn build(&self, _input: PlatformInput<'_>) -> anyhow::Result<BuiltChannel> {
        anyhow::bail!("this build of zx-im has no such platform: it was built without the cargo feature `feishu`")
    }
}

/// 每次平台调用与打开连接的时限，除非通道的设置另有规定：足以等到慢的回应，又足够短，
/// 使不再响应的平台很快被重试。
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 发送一个文件的时限，上传的请求以它代替通道的请求时限：大文件走慢速链路的情况。
pub(crate) const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// 经 `proxy` 发送、每次调用在 `timeout` 后放弃的 HTTP 客户端，不把请求体带到别的源
/// （[`keeping_bodies`]）。无法构建时失败，例如代理不是 `http://` 形式的代理 URL。
fn http_client(timeout: Duration, proxy: &Proxy) -> Result<reqwest::Client, ImError> {
    let builder = reqwest::Client::builder().timeout(timeout).redirect(keeping_bodies());
    with_proxy(builder, proxy)
        .and_then(|builder| builder.build().map_err(|error| error.to_string()))
        .map_err(|error| ImError::Config(format!("cannot build the HTTP client: {error}")))
}

/// 与 reqwest 的默认一样跟随重定向，但指向另一个源的 307 与 308 原样作为回应返回：它们会重发请求体，
/// 而里面是应用的密钥或消息。其余的重定向不带请求体，去往另一个源时也不带凭据，照常跟随：
/// 平台可能这样给出文件。
fn keeping_bodies() -> Policy {
    Policy::custom(|attempt| {
        let resends_body = matches!(
            attempt.status(),
            StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if resends_body && !same_origin {
            attempt.stop()
        } else {
            Policy::default().redirect(attempt)
        }
    })
}

/// 设置 `name` 以 `value` 给出的地址：`http://` 或 `https://` URL。其他值是配置错误，
/// 报错列出设置名，但不含地址，因为地址里可能有凭据。通道在建立时用它读取地址，
/// 这样任何调用都不会遇到无法使用的地址。
fn address(name: &str, value: &str) -> Result<Url, ImError> {
    let url = Url::parse(value).map_err(|error| ImError::Config(format!("{name} is not a URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ImError::Config(format!("{name} must be an http or https URL")));
    }
    Ok(url)
}

/// 平台 API 的位置：其每个调用的路径都接在这个地址后面。
struct ApiBase(Url);

impl ApiBase {
    /// 设置 `name` 以 `value` 给出的基址：以路径结尾的地址（[`address`]）。带 query 或 fragment
    /// 的是配置错误，报错列出设置名，因为调用的路径无法接在后面。
    fn of(name: &str, value: &str) -> Result<Self, ImError> {
        let url = address(name, value)?;
        if url.query().is_some() || url.fragment().is_some() {
            return Err(ImError::Config(format!(
                "{name} must end with its path, without a query or a fragment: the path of a call follows it"
            )));
        }
        Ok(Self(url))
    }

    /// 基址下 `path` 的地址，有 `args` 时作为其 query；`path` 以斜杠开头。
    fn at(&self, path: &str, args: &[(&str, &str)]) -> Url {
        let mut url = self.0.clone();
        url.set_path(&format!("{}{path}", self.0.path().trim_end_matches('/')));
        if !args.is_empty() {
            url.query_pairs_mut().extend_pairs(args);
        }
        url
    }

    /// 基址本身，用于看 scheme、主机与端口所决定的东西。
    fn url(&self) -> &Url {
        &self.0
    }
}

/// 零宽空格：看不见，却能隔开平台会当作标记的字符。
const ZERO_WIDTH_SPACE: char = '\u{200B}';

/// 不含连续三个反引号的 `text`（三个反引号会结束显示它的卡片中的代码块）：
/// 每两个反引号之间插入一个零宽空格。
fn without_fences(text: &str) -> String {
    text.replace("``", &format!("`{ZERO_WIDTH_SPACE}`"))
}

/// `response` 是否声明其正文类型以 `prefix` 开头，例如 `text/html`。不是文本的类型不说明任何东西。
fn content_type_is(response: &reqwest::Response, prefix: &str) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with(prefix))
}

/// `response` 的正文（一个下载的文件），最多 `max_bytes`：更长时报错，不再继续读。
async fn body_within(mut response: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let too_large = || format!("the file is larger than {max_bytes} bytes");
    // 在 Rust 支持的所有目标上 `usize` 都能放进 `u64`；即使不能，下面的读取也仍会停在 `max_bytes`。
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if response.content_length().is_some_and(|length| length > limit) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("cannot read the file: {error}"))?
    {
        if chunk.len() > max_bytes - body.len() {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 替换了占位符的平台段 `section`，以及其中的凭据，即 `credentials` 中各键的值。`defaults`
/// 中段里没写的每个键指明它的变量：`("appToken", "SLACK_APP_TOKEN")` 代表
/// `appToken = "${SLACK_APP_TOKEN}"`。占位符格式错误或变量没有值时失败；报错列出键名。
fn expanded_section(
    section: &toml::Table,
    defaults: &[(&str, &str)],
    credentials: &[&str],
) -> anyhow::Result<(toml::Table, Credentials)> {
    let mut section = section.clone();
    for (key, variable) in defaults {
        section
            .entry(*key)
            .or_insert_with(|| toml::Value::String(format!("${{{variable}}}")));
    }
    let holds = |keys: &[&str]| match keys {
        [key] if credentials.contains(key) => Holds::Credential,
        _ => Holds::Text,
    };
    let found = expand_table(&mut section, &holds)?;
    Ok((section, found))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;

    /// 一个本地端口：对收到的每个请求都回应 `answer`，并把请求的第一行送到 `seen`。
    async fn answering(answer: String, seen: mpsc::UnboundedSender<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = vec![0; 4096];
                let read = stream.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                seen.send(request.lines().next().unwrap_or_default().to_string()).ok();
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        origin
    }

    #[tokio::test]
    async fn a_redirect_takes_no_body_to_another_origin() {
        let (seen, mut elsewhere) = mpsc::unbounded_channel();
        let ok = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        let other = answering(ok.into(), seen).await;
        let client = http_client(Duration::from_secs(5), &Proxy::Direct).unwrap();
        let redirecting = |status: &str| {
            format!("HTTP/1.1 {status}\r\nlocation: {other}/there\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
        };
        for status in ["307 Temporary Redirect", "308 Permanent Redirect"] {
            let (ignored, _first) = mpsc::unbounded_channel();
            let origin = answering(redirecting(status), ignored).await;
            let answer = client.post(&origin).body("client_secret=s").send().await.unwrap();
            assert!(answer.status().is_redirection(), "{status}: {}", answer.status());
            assert!(elsewhere.try_recv().is_err(), "{status}");
        }
        // 不带请求体的照常跟随。
        let (ignored, _first) = mpsc::unbounded_channel();
        let origin = answering(redirecting("302 Found"), ignored).await;
        assert!(client.get(&origin).send().await.unwrap().status().is_success());
        assert_eq!(elsewhere.recv().await.unwrap(), "GET /there HTTP/1.1");
    }

    #[test]
    fn a_platforms_section_names_its_default_variables_and_keeps_its_credentials_apart() {
        // 每个环境都有的变量，这样测试无需设置任何变量。
        let path = std::env::var("PATH").unwrap();
        let section: toml::Table = toml::from_str("secret = 'literal'\napiBase = 'http://${PATH}'").unwrap();
        let defaults = [("id", "PATH"), ("secret", "ZX_IM_TEST_UNSET_SECRET")];
        let (expanded, credentials) = expanded_section(&section, &defaults, &["secret"]).unwrap();
        // 默认值只替代段中没写的键。
        assert_eq!(expanded["id"].as_str(), Some(path.as_str()));
        assert_eq!(expanded["secret"].as_str(), Some("literal"));
        assert_eq!(expanded["apiBase"].as_str(), Some(format!("http://{path}").as_str()));
        assert!(credentials.variables.is_empty());
        assert_eq!(credentials.values, ["literal"]);
        let error = expanded_section(&toml::Table::new(), &defaults, &["secret"])
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "secret: names ${ZX_IM_TEST_UNSET_SECRET}, which is not set");
    }

    /// `result` 的配置错误（`result` 必须是配置错误）。
    fn config_error<T>(result: Result<T, ImError>) -> String {
        match result {
            Err(ImError::Config(error)) => error,
            Err(other) => panic!("expected a configuration error, got {other:?}"),
            Ok(_) => panic!("expected a configuration error"),
        }
    }

    #[test]
    fn an_address_is_an_http_url_and_its_error_names_the_setting_without_the_address() {
        for (value, expected) in [
            ("example.com/api", "apiBase is not a URL: relative URL without a base"),
            ("user:secret@example.com", "apiBase must be an http or https URL"),
            ("ftp://example.com/api", "apiBase must be an http or https URL"),
        ] {
            assert_eq!(config_error(address("apiBase", value)), expected, "{value}");
        }
        let token_url = address("tokenUrl", "https://example.com/token?version=3").unwrap();
        assert_eq!(token_url.as_str(), "https://example.com/token?version=3");
    }

    #[test]
    fn an_api_base_with_a_query_or_a_fragment_is_refused() {
        for value in ["https://example.com/api?team=1", "https://example.com/api#part"] {
            let error = config_error(ApiBase::of("api_base", value));
            assert!(error.starts_with("api_base must end with its path"), "{value}: {error}");
        }
    }

    #[test]
    fn the_path_of_a_call_follows_the_path_of_the_base() {
        let at = |base: &str, path: &str, args: &[(&str, &str)]| {
            ApiBase::of("api_base", base).unwrap().at(path, args).to_string()
        };
        assert_eq!(
            at("https://example.com/api", "/auth.test", &[]),
            "https://example.com/api/auth.test"
        );
        assert_eq!(
            at("https://example.com/api/", "/auth.test", &[]),
            "https://example.com/api/auth.test"
        );
        assert_eq!(
            at("http://127.0.0.1:8080", "/open/v1/files", &[]),
            "http://127.0.0.1:8080/open/v1/files"
        );
        assert_eq!(
            at(
                "http://127.0.0.1:8080/",
                "/open/v1/resources/img_1",
                &[("type", "image")]
            ),
            "http://127.0.0.1:8080/open/v1/resources/img_1?type=image"
        );
    }
}
