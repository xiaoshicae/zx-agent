//! 各聊天平台（每个都是一个 [`ImChannel`](crate::ImChannel)），以及所有平台共用的部分：HTTP
//! 客户端；设置给出的地址，在建通道时检查；连接与读取连接的循环（ping、表示连接已断的静默、停止）；
//! 在确认投递之前保存其中的消息；向运维人员报告；拆分长文本；控制发往一个聊天的节奏；等过限频；
//! 在大小限制内读取下载的文件；以及两次连接平台的尝试之间的等待。平台使用这些共用件，
//! 不使用其他平台的任何东西。每个平台经 [`PlatformFactory`] 由 im.toml 中自己的段建出通道，
//! 工厂以段名登记。
//!
//! - `slack`：Slack，经 Socket Mode 与 Web API
//! - `feishu`：飞书，经其长连接与开放 API（feature `feishu`）
//! - `socket`：直接或经代理的隧道打开平台的 WebSocket

#[cfg(feature = "feishu")]
mod feishu;
mod slack;
mod socket;

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use reqwest::Url;
use reqwest::header::{AsHeaderName, HeaderMap};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use tokio_util::sync::CancellationToken;
use zx_ai::Proxy;
use zx_ai::http_client::with_proxy;
use zx_app::config::{Credentials, Holds, expand_table};
use zx_util::registry::Registry;
use zx_util::sync::lock;

#[cfg(feature = "feishu")]
pub use self::feishu::{FeishuChannel, FeishuConfig};
pub use self::slack::{SlackChannel, SlackConfig};
use self::socket::open_socket;
use crate::{CardLabels, ErrorReport, ImChannel, ImError, Inbound, Inlet, Kept};

/// 内置平台登记用的名字，也是它们的通道的名字。不含飞书的构建也知道飞书的名字，
/// 以便按名字拒绝它的段。
const SLACK: &str = "slack";
const FEISHU: &str = "feishu";

/// 由 im.toml
/// 中与平台登记名同名的段建出平台的通道（[`Program::register_platform`](crate::Program::register_platform)）。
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

/// 每条发出消息的字符数，超过时通道用 [`split_text`] 拆分文本。Slack 建议消息文本不超过 4,000
/// 个字符（chat.postMessage，“Truncating content”）；其他平台允许更多，但消息太长在哪里都不好读。
const MAX_TEXT_CHARS: usize = 4000;
/// 被限频的调用按平台要求的时长等待后重试的次数。
const RATE_LIMIT_RETRIES: u32 = 3;
/// 一次调用（含重试）为限频总共最多等待的时长：短于服务等待一次通道调用的时长（30 秒，
/// 服务在编译期断言这一点），这样平台持续限频的调用会以被限频失败，并说明被要求等多久，
/// 而不是以耗时过长失败。Slack 的限额按分钟计（Rate limits，“Tiers”）：更长的等待留给之后的调用，
/// 而不是这一次。
pub(crate) const RATE_LIMIT_BUDGET: Duration = Duration::from_secs(20);
/// 限频回应没有说明要等多久时的等待时长。
const UNSAID_RATE_LIMIT_WAIT: Duration = Duration::from_secs(1);
/// 每次平台调用与打开连接的时限，除非通道的设置另有规定：足以等到慢的回应，又足够短，
/// 使不再响应的平台很快被重试。
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 发送一个文件的时限，上传的请求以它代替通道的请求时限：大文件走慢速链路的情况。
pub(crate) const UPLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// 平台投递事件所用的连接：WebSocket，`wss://` 时带 TLS。
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 经 `proxy` 发送、每次调用在 `timeout` 后放弃的 HTTP 客户端。无法构建时失败，例如代理不是
/// `http://` 形式的代理 URL。
fn http_client(timeout: Duration, proxy: &Proxy) -> Result<reqwest::Client, ImError> {
    let builder = reqwest::Client::builder().timeout(timeout);
    with_proxy(builder, proxy)
        .and_then(|builder| builder.build().map_err(|error| error.to_string()))
        .map_err(|error| ImError::Config(format!("cannot build the HTTP client: {error}")))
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

/// 把通道遇到后仍继续运行的 `error` 告诉运维人员：通道的设置里有回调 `on_error` 时经它报告。
fn report(on_error: Option<&ErrorReport>, error: &ImError) {
    if let Some(callback) = on_error {
        callback(error);
    }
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

/// 把文本拆成每段最多 `max` 个字符：第一段（可能为空）与其余各段。
///
/// 每个字符由 `push` 写出，`push` 可以把一个字符写成多个（例如一个实体），但不会拆开它写出的内容。
/// 一段在保留至少一半内容的前提下，结束于其中最后一个换行处。
/// 供必须拆分超过一条平台消息长度的文本的通道使用。
///
/// 各段由通道自己发出：第一段发往目的地，其余发到第一段的线程里。这几行代码各平台各写一份；
/// 共用它们需要一个返回 boxed future 的回调，比这几行更难读。
fn split_text(text: &str, max: usize, push: fn(&mut String, char)) -> (String, Vec<String>) {
    let mut first = None;
    let mut rest = Vec::new();
    let mut current = String::new();
    let mut count = 0;
    // `push` 为一个字符写出的内容。
    let mut piece = String::new();
    for c in text.chars() {
        piece.clear();
        push(&mut piece, c);
        let size = piece.chars().count();
        if count + size > max && count > 0 {
            let cut = current
                .rfind('\n')
                .filter(|at| current[..*at].chars().count() >= max / 2);
            let part = match cut {
                Some(at) => {
                    let after = current.split_off(at + 1);
                    count = after.chars().count();
                    std::mem::replace(&mut current, after)
                }
                None => {
                    count = 0;
                    std::mem::take(&mut current)
                }
            };
            match first {
                None => first = Some(part),
                Some(_) => rest.push(part),
            }
        }
        current.push_str(&piece);
        count += size;
    }
    match first {
        None => (current, rest),
        Some(first) => {
            rest.push(current);
            (first, rest)
        }
    }
}

/// 回应的头部要求被限频的调用等待多久。
#[derive(Debug, PartialEq, Eq)]
enum AskedWait {
    /// 头部给出的整秒数。
    Secs(Duration),
    /// 没有这个头部。
    Unsaid,
    /// 不是整秒数的头部，保留其原文。
    Unreadable(String),
}

/// 带 `headers` 的回应在头部 `name` 中要求被限频的调用等待多久。
fn asked_wait(headers: &HeaderMap, name: impl AsHeaderName) -> AskedWait {
    let Some(value) = headers.get(name) else {
        return AskedWait::Unsaid;
    };
    let text = String::from_utf8_lossy(value.as_bytes());
    match text.trim().parse() {
        Ok(secs) => AskedWait::Secs(Duration::from_secs(secs)),
        Err(_) => AskedWait::Unreadable(text.into_owned()),
    }
}

/// 一次平台调用为限频所做的等待：每次按平台要求的时长，平台没说时等一秒，最多 `retries` 次，
/// 总共不超过 [`RATE_LIMIT_BUDGET`]。
struct RateLimitWaits {
    retries: u32,
    taken: u32,
    waited: Duration,
}

impl RateLimitWaits {
    /// 最多可为限频等待 `retries` 次的调用的等待。
    fn new(retries: u32) -> Self {
        Self {
            retries,
            taken: 0,
            waited: Duration::ZERO,
        }
    }

    /// 刚被限频的调用 `what` 按平台的要求 `asked` 重试前的等待；调用不能再等时，返回它失败的原因。
    /// 读不出的等待时长经 `on_error` 报告，按一秒处理。
    fn next(&mut self, asked: AskedWait, what: &str, on_error: Option<&ErrorReport>) -> Result<Duration, String> {
        let wait = match asked {
            AskedWait::Secs(wait) => wait,
            AskedWait::Unsaid => UNSAID_RATE_LIMIT_WAIT,
            AskedWait::Unreadable(written) => {
                let unreadable = format!(
                    "{what}: rate limited, with a wait that is no whole number of seconds ({written:?}); taken as {}s",
                    UNSAID_RATE_LIMIT_WAIT.as_secs()
                );
                report(on_error, &ImError::Transport(unreadable));
                UNSAID_RATE_LIMIT_WAIT
            }
        };
        if self.taken == self.retries {
            return Err(match self.taken {
                0 => "rate limited".to_string(),
                taken => format!("rate limited again after waiting {taken} times"),
            });
        }
        if self.waited + wait > RATE_LIMIT_BUDGET {
            return Err(format!(
                "rate limited, for {}s: longer than a call waits ({}s in all)",
                wait.as_secs(),
                RATE_LIMIT_BUDGET.as_secs()
            ));
        }
        self.taken += 1;
        self.waited += wait;
        Ok(wait)
    }
}

/// 一次投递中的消息存入 backlog（[`keep`]）之后的事件。
struct Delivery {
    /// 要转交的内容：点击，以及对 backlog 来说是新的消息。
    events: Vec<Inbound>,
    /// 这次投递是否可以确认：其中有消息存不进时不确认，让平台再次投递。即使这样，
    /// 已存入的消息也照常转交：再次投递时它们会被认出来。
    acknowledge: bool,
}

impl Delivery {
    /// 结束这次投递：除非不能确认，否则用 `acknowledge` 发送确认，然后把事件转交给服务。
    /// 确认发不出去时也照样转交：平台随后会再次投递这些消息，但 backlog 那时已认得它们，
    /// 就没有人会再转交了。`Err` 说明连接是怎样结束的：确认发不出去时为断开，服务不再读取时为取消。
    async fn finish<E: Display>(
        self,
        inlet: &Inlet,
        acknowledge: impl Future<Output = Result<(), E>>,
    ) -> Result<(), Ended> {
        let acknowledged = if self.acknowledge {
            let sent = acknowledge.await;
            sent.map_err(|error| format!("cannot acknowledge a delivery: {error}"))
        } else {
            Ok(())
        };
        for event in self.events {
            if !inlet.pass(event).await {
                return Err(Ended::Cancelled);
            }
        }
        acknowledged.map_err(Ended::Lost)
    }
}

/// 把一次投递的消息 `events` 存入 `inlet` 的 backlog，就像通道在确认投递之前所做的那样；
/// 存不进的消息经 `on_error` 报告。
async fn keep(inlet: &Inlet, events: Vec<Inbound>, on_error: Option<&ErrorReport>) -> Delivery {
    let mut delivery = Delivery {
        events: Vec::with_capacity(events.len()),
        acknowledge: true,
    };
    for event in events {
        match inlet.keep(&event).await {
            Ok(Kept::New) => delivery.events.push(event),
            Ok(Kept::Again) => {}
            Err(error) => {
                report(on_error, &error);
                delivery.acknowledge = false;
            }
        }
    }
    delivery
}

/// 每个聊天下次可以发消息的时间，用于限定每个聊天每秒发多少条的平台。
/// 并发的发送在锁内预订自己的轮次，在锁外等待。
struct Pacer {
    interval: Duration,
    next: Mutex<HashMap<String, Instant>>,
}

impl Pacer {
    /// 发往同一个聊天的消息至少间隔 `interval`。
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            next: Mutex::default(),
        }
    }

    /// 等待下一个向 `chat` 发消息的轮次。轮次比一次调用为限频等待的时长（[`RATE_LIMIT_BUDGET`]）
    /// 还远时立即失败，不占轮次：否则服务会先不再等这次发送，
    /// 而为它占下的轮次会把之后发往这个聊天的每条消息都往后推，直到一条也发不出去。
    async fn turn(&self, chat: &str) -> Result<(), ImError> {
        let at = {
            let mut next = lock(&self.next);
            let now = Instant::now();
            let at = next.get(chat).copied().filter(|at| *at > now).unwrap_or(now);
            if at - now > RATE_LIMIT_BUDGET {
                return Err(ImError::Transport(format!(
                    "rate limited: chat {chat} has more posts waiting than a call waits out ({}s)",
                    RATE_LIMIT_BUDGET.as_secs()
                )));
            }
            next.insert(chat.to_string(), at + self.interval);
            at
        };
        tokio::time::sleep_until(at).await;
        Ok(())
    }
}

/// 两次连接平台的尝试之间的等待：每次失败都让下一次等待加倍，直到最长等待。
struct Backoff {
    min: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    /// [`Backoff::default`] 的最短等待。
    const DEFAULT_MIN: Duration = Duration::from_secs(1);
    /// [`Backoff::default`] 的最长等待。
    const DEFAULT_MAX: Duration = Duration::from_secs(60);

    /// 从 `min` 开始等待，逐次加倍，最多到 `max`。
    fn new(min: Duration, max: Duration) -> Self {
        Self { min, max, next: min }
    }

    /// 尝试成功后，从最短等待重新开始。
    fn reset(&mut self) {
        self.next = self.min;
    }

    /// 一次失败尝试后的等待；下一次是它的两倍，最多到最长等待。
    fn advance(&mut self) -> Duration {
        let wait = self.next;
        self.next = wait.saturating_mul(2).min(self.max);
        wait
    }

    /// 等完当前的退避时长并将它加倍；期间 `cancel` 被触发时返回 false。
    async fn wait(&mut self, cancel: &CancellationToken) -> bool {
        pause(self.advance(), cancel).await
    }
}

impl Default for Backoff {
    /// 从一秒到一分钟。
    fn default() -> Self {
        Self::new(Self::DEFAULT_MIN, Self::DEFAULT_MAX)
    }
}

/// 等待 `wait`；期间 `cancel` 被触发时返回 false。
async fn pause(wait: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! {
        () = cancel.cancelled() => false,
        () = tokio::time::sleep(wait) => true,
    }
}

/// 接受的 ping 间隔以及服务端给出的重连间隔的上限，使错误的值既不能停掉 ping、
/// 让断开的连接隐藏几小时，也不能把重连推迟好几天。
const MAX_INTERVAL: Duration = Duration::from_secs(3600);

/// 下次 ping 连接的时间，以及静默多久算连接已断：距上一帧两倍 ping
/// 间隔再加一点余量之内应收到下一帧。
struct Keepalive {
    interval: Duration,
    last_ping: Instant,
    /// 下次 ping 的时间。
    next_ping: Instant,
    /// 连接算作已断的时间，除非在此之前收到一帧。
    deadline: Instant,
}

impl Keepalive {
    /// 加在两倍 ping 间隔上的余量：回应可能晚到几秒。最多等于间隔本身，这样短间隔（如测试所用）
    /// 不会为断开的连接等上好几秒。
    const MARGIN: Duration = Duration::from_secs(5);

    /// 每隔 `interval` ping 一次，第一次立即进行；连接此刻算作存活。
    fn new(interval: Duration) -> Self {
        let interval = interval.min(MAX_INTERVAL);
        let now = Instant::now();
        Self {
            interval,
            last_ping: now,
            next_ping: now,
            deadline: now + Self::silence_for(interval),
        }
    }

    /// 静默多久算连接已断。
    fn silence(&self) -> Duration {
        Self::silence_for(self.interval)
    }

    /// 此刻发出了一次 ping。
    fn pinged(&mut self) {
        self.last_ping = Instant::now();
        self.next_ping = self.last_ping + self.interval;
    }

    /// 此刻收到了一帧。
    fn alive(&mut self) {
        self.deadline = Instant::now() + self.silence();
    }

    /// 从现在起每隔 `interval` ping 一次，从上一次 ping 算起。
    /// 只有服务端会在连接期间改变间隔的平台需要它：飞书。
    #[cfg(any(feature = "feishu", test))]
    fn set_interval(&mut self, interval: Duration) {
        self.interval = interval.min(MAX_INTERVAL);
        self.next_ping = self.last_ping + self.interval;
    }

    // 间隔最多为 MAX_INTERVAL，所以这里不会溢出。
    fn silence_for(interval: Duration) -> Duration {
        interval * 2 + Self::MARGIN.min(interval)
    }
}

/// 一次打开平台连接的尝试的结果。
enum Connection<L> {
    /// 连接，装箱存放：另一个变体只是一个简短的原因。
    Open(Box<L>),
    /// 值得重试的失败及其原因；原因从不显示密钥，例如带票据的地址。
    Later(String),
}

/// 平台连接是怎样结束的。
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// 服务正在停止：`cancel` 被触发，或服务不再读取。
    Cancelled,
    /// 平台关闭了它，或要求换一个连接：打开新连接。
    Closed,
    /// 连接因这个原因失败：打开新连接，并告诉运维人员原因。
    Lost(String),
    /// 连接上这么长时间什么也没来，连 ping 的回应也没有。
    Silent(Duration),
}

/// `socket` 上的下一条消息（由 `keepalive` 维持连接）：数据、控制帧或平台的关闭帧。每当 `keepalive`
/// 要求时就发出 `ping`，若到截止时间仍一片静默，就放弃这个连接。任何消息都算存活的迹象。`cancel`
/// 被触发时关闭 socket。
///
/// `Err` 说明连接是怎样结束的：取消；连接失败、没有关闭帧就结束或 ping 发不出去时为断开；
/// 什么也没来、连 ping 的回应也没有时为静默。每次 ping 都克隆 `ping`；其负载是共享的，不会复制。
async fn next_message(
    socket: &mut Socket,
    keepalive: &mut Keepalive,
    ping: &Message,
    cancel: &CancellationToken,
) -> Result<Message, Ended> {
    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                // 服务正在停止；关闭失败也无所谓。
                socket.close(None).await.ok();
                return Err(Ended::Cancelled);
            }
            () = tokio::time::sleep_until(keepalive.next_ping) => {
                if let Err(error) = socket.send(ping.clone()).await {
                    return Err(Ended::Lost(format!("cannot send a ping: {error}")));
                }
                keepalive.pinged();
            }
            () = tokio::time::sleep_until(keepalive.deadline) => return Err(Ended::Silent(keepalive.silence())),
            message = socket.next() => {
                keepalive.alive();
                return match message {
                    Some(Ok(message)) => Ok(message),
                    Some(Err(error)) => Err(Ended::Lost(format!("cannot read: {error}"))),
                    None => Err(Ended::Lost("it ended without a close frame".into())),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderValue, RETRY_AFTER};

    use super::*;
    use crate::{Addressee, ChatId, ChatKind, Destination, MemoryBacklog, MessageId, Received, SenderKind, UserId};

    #[tokio::test]
    async fn a_turn_further_away_than_a_call_waits_is_answered_at_once() {
        let pacer = Pacer::new(Duration::from_secs(1));
        // 服务不再等待的发送（如超时后那样），每个都已占了轮次。
        for _ in 0..=RATE_LIMIT_BUDGET.as_secs() {
            let _ = tokio::time::timeout(Duration::ZERO, pacer.turn("c")).await;
        }
        let next = tokio::time::timeout(Duration::from_millis(100), pacer.turn("c")).await;
        let error = next.expect("answered at once").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("rate limited: chat c has more posts waiting"),
            "{error}"
        );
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
        assert_eq!(
            credentials,
            Credentials {
                variables: Vec::new(),
                values: vec!["literal".into()]
            }
        );
        let error = expanded_section(&toml::Table::new(), &defaults, &["secret"])
            .unwrap_err()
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

    #[test]
    fn the_first_part_is_there_even_for_empty_text() {
        assert_eq!(split_text("", 4, String::push), (String::new(), Vec::new()));
        assert_eq!(
            split_text("abcdefghij", 4, String::push),
            ("abcd".to_string(), vec!["efgh".to_string(), "ij".to_string()])
        );
    }

    /// `Retry-After` 为 `value` 或没有该头部的回应所要求的等待。
    fn retry_after(value: Option<HeaderValue>) -> AskedWait {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(RETRY_AFTER, value);
        }
        asked_wait(&headers, RETRY_AFTER)
    }

    fn secs(secs: u64) -> AskedWait {
        AskedWait::Secs(Duration::from_secs(secs))
    }

    #[test]
    fn a_rate_limit_wait_is_the_whole_seconds_the_platform_names() {
        assert_eq!(retry_after(Some(HeaderValue::from_static("5"))), secs(5));
        assert_eq!(retry_after(Some(HeaderValue::from_static(" 5 "))), secs(5));
        assert_eq!(retry_after(None), AskedWait::Unsaid);
        assert_eq!(
            retry_after(Some(HeaderValue::from_static("1.5"))),
            AskedWait::Unreadable("1.5".into())
        );
        // 只有指定名字的头部才算数。
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(asked_wait(&headers, "x-reset"), AskedWait::Unsaid);
    }

    #[test]
    fn a_call_waits_as_asked_within_its_budget_and_its_retries() {
        let mut waits = RateLimitWaits::new(3);
        assert_eq!(waits.next(secs(5), "call", None), Ok(Duration::from_secs(5)));
        assert_eq!(waits.next(AskedWait::Unsaid, "call", None), Ok(Duration::from_secs(1)));
        // 5 + 1 + 15 会超出 20 秒的预算。
        assert_eq!(
            waits.next(secs(15), "call", None),
            Err("rate limited, for 15s: longer than a call waits (20s in all)".into())
        );
        assert_eq!(waits.next(secs(14), "call", None), Ok(Duration::from_secs(14)));
        assert_eq!(
            waits.next(secs(0), "call", None),
            Err("rate limited again after waiting 3 times".into())
        );
        assert_eq!(
            RateLimitWaits::new(0).next(secs(0), "call", None),
            Err("rate limited".into())
        );
    }

    #[test]
    fn a_wait_that_cannot_be_read_is_reported_and_taken_as_a_second() {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&reports);
        let on_error: ErrorReport = Arc::new(move |error: &ImError| lock(&seen).push(error.to_string()));
        let mut waits = RateLimitWaits::new(3);

        let wait = waits.next(
            AskedWait::Unreadable("soon".into()),
            "slack chat.update",
            Some(&on_error),
        );

        assert_eq!(wait, Ok(Duration::from_secs(1)));
        let reports = lock(&reports);
        assert_eq!(reports.len(), 1);
        assert!(
            reports[0].contains("slack chat.update") && reports[0].contains("\"soon\""),
            "{reports:?}"
        );
    }

    #[test]
    fn a_backoff_doubles_up_to_the_longest_wait() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(5));
        let waits: Vec<u64> = (0..5).map(|_| backoff.advance().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 5, 5]);
    }

    #[test]
    fn a_reset_backoff_starts_over() {
        let mut backoff = Backoff::new(Duration::from_secs(1), Duration::from_secs(5));
        backoff.advance();
        backoff.advance();
        backoff.reset();
        assert_eq!(backoff.advance(), Duration::from_secs(1));
    }

    #[test]
    fn a_keepalive_pings_at_once() {
        let before = Instant::now();
        let keepalive = Keepalive::new(Duration::from_secs(10));
        assert!(keepalive.next_ping <= Instant::now());
        assert!(keepalive.deadline >= before + Duration::from_secs(25));
    }

    #[test]
    fn a_new_ping_interval_counts_from_the_last_ping() {
        let before = Instant::now();
        let mut keepalive = Keepalive::new(Duration::from_secs(10));
        keepalive.pinged();
        let pinged = Instant::now();
        assert!(keepalive.next_ping >= before + Duration::from_secs(10));
        assert!(keepalive.next_ping <= pinged + Duration::from_secs(10));
        keepalive.set_interval(Duration::from_secs(3));
        assert!(keepalive.next_ping <= pinged + Duration::from_secs(3));
    }

    #[test]
    fn the_silence_margin_shrinks_to_a_short_interval() {
        assert_eq!(Keepalive::new(Duration::from_secs(3)).silence(), Duration::from_secs(9));
    }

    #[test]
    fn a_ping_interval_is_capped() {
        assert_eq!(
            Keepalive::new(Duration::MAX).silence(),
            MAX_INTERVAL * 2 + Keepalive::MARGIN
        );
    }

    /// 某人在群里发的、@ 了机器人的消息 `id`。
    fn message(id: &str) -> Inbound {
        Inbound::Message(Received {
            id: MessageId(id.into()),
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            chat_kind: ChatKind::Group,
            addressee: Addressee::Bot,
            sender: UserId("U1".into()),
            sender_kind: SenderKind::Person,
            text: "hello".into(),
            images: Vec::new(),
        })
    }

    #[tokio::test]
    async fn a_kept_message_is_passed_on_when_its_acknowledgement_cannot_be_sent() {
        let (events, mut passed) = tokio::sync::mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(MemoryBacklog::default()));

        let delivery = keep(&inlet, vec![message("m1")], None).await;
        let finished = delivery.finish(&inlet, async { Err::<(), _>("closed") }).await;

        assert_eq!(
            finished,
            Err(Ended::Lost("cannot acknowledge a delivery: closed".into()))
        );
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
        // 平台会再次投递没有确认的内容：那时它已被认出，不会再转交一次，
        // 所以第一次投递是它到达服务的唯一途径。
        let again = keep(&inlet, vec![message("m1")], None).await;
        assert_eq!(again.finish(&inlet, async { Ok::<(), &str>(()) }).await, Ok(()));
        assert!(passed.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_delivery_that_may_not_be_acknowledged_sends_no_acknowledgement() {
        let (events, mut passed) = tokio::sync::mpsc::channel(4);
        let inlet = Inlet::new("slack", events, Arc::new(MemoryBacklog::default()));
        let delivery = Delivery {
            events: vec![message("m1")],
            acknowledge: false,
        };

        let acknowledged = std::cell::Cell::new(false);
        let finished = delivery
            .finish(&inlet, async {
                acknowledged.set(true);
                Ok::<(), &str>(())
            })
            .await;

        assert_eq!(finished, Ok(()));
        assert!(!acknowledged.get(), "an acknowledgement was sent");
        assert_eq!(passed.try_recv().ok(), Some(("slack".into(), message("m1"))));
    }

    #[tokio::test]
    async fn a_pause_ends_early_when_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(!pause(Duration::from_secs(3600), &cancel).await);
        assert!(pause(Duration::ZERO, &CancellationToken::new()).await);
    }
}
