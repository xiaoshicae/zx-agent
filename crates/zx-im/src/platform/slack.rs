//! Slack：消息与按钮点击经 Socket Mode 到达，发送走 Web API。
//!
//! Socket Mode 不需要公网 URL：通道向 Slack 打开一个 WebSocket，每个信封在其消息存入后、
//! 处理之前就确认。
//!
//! - `api`：Web API 调用
//! - `connection`：Socket Mode 连接
//! - `events`：经连接到达的内容，以及通道发出的文本与 block

mod api;
mod connection;
mod events;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Url;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use zx_ai::Proxy;

use self::api::CallError;
use self::events::{Me, button, card_request, escape, history, resolution, section, split};
use super::{
    ApiBase, Backoff, BuiltChannel, Connection, DEFAULT_REQUEST_TIMEOUT, Ended, MAX_TEXT_CHARS, Pacer, PlatformFactory,
    PlatformInput, RATE_LIMIT_RETRIES, SLACK, body_within, content_type_is, expanded_section, http_client, report,
};
use crate::{
    Attachment, CardLabels, Destination, ErrorReport, ImChannel, ImError, ImageRef, Inlet, MessageRef, Post,
    Replacement, Said, ThreadId, UserId,
};

/// Web API 的地址。
const DEFAULT_API_BASE: &str = "https://slack.com/api";
/// Slack 存放消息文件的位置，私有 URL 指向这里。
const FILE_HOST: &str = "files.slack.com";
/// 存放 token 的变量，除非 im.toml 的 `[slack]` 段指定了别的变量。
const DEFAULT_APP_TOKEN_ENV: &str = "SLACK_APP_TOKEN";
const DEFAULT_BOT_TOKEN_ENV: &str = "SLACK_BOT_TOKEN";
/// 默认情况下 Socket Mode 连接上保活 ping 的间隔：足够频繁，能在半分钟内发现已断的连接；
/// 又足够稀疏，几乎没有开销。
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(10);
/// 默认情况下向同一个聊天两次发消息的最短间隔：见 [`SlackConfig::post_interval`]。
const DEFAULT_POST_INTERVAL: Duration = Duration::from_secs(1);
/// 卡片两个按钮的 `action_id`；它们的 `value` 是审批 ID。
const ALLOW_ACTION: &str = "zx_allow_once";
const DENY_ACTION: &str = "zx_deny";
/// section block 文本的字符数（Block Kit section block）。
const MAX_SECTION_CHARS: usize = 3000;
/// 确认插话已进入运行的表情回应：“已看到”。
const ACK_REACTION: &str = "eyes";
/// 一次 `conversations.replies` 或 `conversations.history` 调用请求的消息数：Slack
/// 建议的最大值（两个方法的 “Pagination”：“We recommend no more than 200 results at a time”）。
const HISTORY_PAGE_MESSAGES: usize = 200;
/// 一个线程最多从开头读取的页数：与 Slack 不分页时返回的线程消息数相当（conversations.replies，
/// “Pagination by time”：“up to 1000 messages”）。
const MAX_HISTORY_PAGES: usize = 5;
/// 重试也无法修复的方法错误：token 或应用的设置有误。
const SETUP_ERRORS: [&str; 9] = [
    "invalid_auth",
    "missing_args",
    "not_authed",
    "account_inactive",
    "token_revoked",
    "token_expired",
    "not_allowed_token_type",
    "missing_scope",
    "no_permission",
];

/// [`SlackChannel`] 的设置。token 只发给 `api_base`，bot token 还会为获取消息中的图片发给 Slack
/// 的文件主机，且从不显示。
pub struct SlackConfig {
    /// 用于 Socket Mode 的应用级 token（`xapp-`）。
    pub app_token: String,
    /// 用于发消息的 bot token（`xoxb-`）。
    pub bot_token: String,
    /// Web API 的基址 URL：除非使用代理或测试服务器，否则为 `https://slack.com/api`。须是不带 query
    /// 或 fragment 的 `http://` 或 `https://` URL：每个方法名都接在它后面。
    pub api_base: String,
    /// 每次 Web API 调用与打开 WebSocket 的时限。
    pub request_timeout: Duration,
    /// 向同一个聊天两次发消息的最短间隔：Slack 一般允许每个频道每秒一条消息（chat.postMessage，
    /// “Rate limiting”）。
    pub post_interval: Duration,
    /// Socket Mode 连接上两次保活 ping 之间的时长；连接在两倍于此再加一点余量的时间内毫无回应，
    /// 就视为已断并重新打开。默认十秒。
    pub ping_interval: Duration,
    pub labels: CardLabels,
    /// 通道遇到问题但继续运行时调用，传入发生的事，让运维人员能看到：
    /// 每次连接失败的尝试（在通道等待并重试之前）、变得静默的连接、读不出的帧，
    /// 以及没能读到末尾的线程。
    pub on_error: Option<ErrorReport>,
    /// 连接 Web API 与 Socket Mode 的方式：默认 API 走环境中的代理，Socket Mode 连接直连。
    pub proxy: Proxy,
}

impl SlackConfig {
    /// 使用这些 token 的应用的设置，其他字段都取默认值。
    pub fn new(app_token: String, bot_token: String) -> Self {
        Self {
            app_token,
            bot_token,
            api_base: DEFAULT_API_BASE.into(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            post_interval: DEFAULT_POST_INTERVAL,
            ping_interval: DEFAULT_PING_INTERVAL,
            labels: CardLabels::default(),
            on_error: None,
            proxy: Proxy::default(),
        }
    }
}

/// im.toml 的 `[slack]` 段，占位符已替换：token，以及 Web API 的位置。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SlackSection {
    /// 应用级 token（`xapp-`），用于 Socket Mode。
    app_token: String,
    /// bot token（`xoxb-`），用于发消息。
    bot_token: String,
    /// Web API 的基址 URL，用于代理或测试服务器。
    api_base: Option<String>,
}

/// 各 token 的键，以及段里没有指定时存放它们的变量。
const TOKENS: [(&str, &str); 2] = [("appToken", DEFAULT_APP_TOKEN_ENV), ("botToken", DEFAULT_BOT_TOKEN_ENV)];

/// Slack，由 im.toml 的 `[slack]` 段配置。
pub(super) struct Slack;

impl PlatformFactory for Slack {
    /// token 就是凭据。某个 token 的变量没有值、`apiBase` 不是可以调用的地址，
    /// 或通道无法构建时失败。
    fn build(&self, input: PlatformInput<'_>) -> anyhow::Result<BuiltChannel> {
        let (section, credentials) = expanded_section(input.section, &TOKENS, &TOKENS.map(|(key, _)| key))?;
        let section: SlackSection = toml::Value::Table(section).try_into()?;
        let mut config = SlackConfig::new(section.app_token, section.bot_token);
        if let Some(base) = section.api_base {
            // 在这里按键名拒绝；通道按自己的设置名检查其设置。
            ApiBase::of("apiBase", &base)?;
            config.api_base = base;
        }
        config.labels.clone_from(input.labels);
        config.on_error = Some(input.on_error);
        config.proxy = input.proxy.clone();
        let channel = SlackChannel::new(config)?;
        Ok(BuiltChannel {
            channel: Arc::new(channel),
            credentials,
        })
    }
}

/// 经 Socket Mode 接入的 Slack。需要一个开启了 Socket Mode 与 Interactivity 的应用，订阅
/// `app_mention` 与 `message.im` 事件，并有读取它们的 scope 与 `chat:write`。
///
/// 以下各项可选，每项多覆盖对话的一部分：`message.channels` 与 `message.groups` 事件（scope 为
/// `channels:history`、`groups:history`）会送来线程中没有 @ 机器人的回复，也让它能读取第一次被 @
/// 的线程，以及频道中自上次 @ 它以来的消息；`users:read` 提供发送者的名字；`reactions:write`
/// 用于确认插话。没有这些时，机器人只回答 @ 它的消息，并显示用户 ID。
///
/// 其他机器人在线程中发的消息与任何人在那里说的话一样会被听到（例如有人问起的一条告警），
/// 并随线程一起读取；它们 @ 本机器人的消息也会转交，标明是机器人发的，由服务决定是否回答。
pub struct SlackChannel {
    config: SlackConfig,
    /// `config.api_base`，已在建通道时检查过。
    api_base: ApiBase,
    http: reqwest::Client,
    posts: Pacer,
    /// 机器人是谁，`run` 问过之后才知道：在那之前读取的线程会把所有机器人都排除在外。
    me: OnceLock<Me>,
}

impl SlackChannel {
    /// `config` 对应的通道。[`SlackConfig::api_base`] 不是可以调用的地址时是配置错误，
    /// 报错列出设置名；HTTP 客户端无法构建时（例如代理不是 `http://` 形式的代理 URL）也是配置错误。
    pub fn new(config: SlackConfig) -> Result<Self, ImError> {
        Ok(Self {
            api_base: ApiBase::of("api_base", &config.api_base)?,
            http: http_client(config.request_timeout, &config.proxy)?,
            posts: Pacer::new(config.post_interval),
            config,
            me: OnceLock::new(),
        })
    }
}

#[async_trait]
impl ImChannel for SlackChannel {
    fn platform(&self) -> &str {
        SLACK
    }

    async fn run(&self, inlet: Inlet, cancel: &CancellationToken) -> Result<(), ImError> {
        let mut backoff = Backoff::default();
        // 靠机器人自己的 ID 区分它的消息；询问的同时也检查了 bot token。
        let me = loop {
            let answer = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                answer = self.call("auth.test", &self.config.bot_token, &[], None) => answer,
            };
            match answer.map_err(ImError::from) {
                Ok(answer) => {
                    let id = |field: &str| answer[field].as_str().map(String::from);
                    break Me {
                        user: id("user_id"),
                        bot: id("bot_id"),
                    };
                }
                Err(error @ ImError::Config(_)) => return Err(error),
                Err(error @ ImError::Transport(_)) => {
                    report(self.config.on_error.as_ref(), &error);
                    if !backoff.wait(cancel).await {
                        return Ok(());
                    }
                }
            }
        };
        let me = self.me.get_or_init(|| me);
        loop {
            let connected = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                connected = self.connect() => connected?,
            };
            let socket = match connected {
                Connection::Open(socket) => socket,
                Connection::Later(reason) => {
                    report(self.config.on_error.as_ref(), &ImError::Transport(reason));
                    if !backoff.wait(cancel).await {
                        return Ok(());
                    }
                    continue;
                }
            };
            let why = match self.receive(*socket, &inlet, me, cancel).await {
                Ended::Cancelled => return Ok(()),
                // Slack 每隔几小时刷新连接；立即重连。
                Ended::Closed => None,
                Ended::Lost(why) => Some(format!("was lost ({why})")),
                Ended::Silent(silence) => Some(format!("was silent for {silence:?}")),
            };
            if let Some(why) = why {
                let reconnecting = format!("slack: the Socket Mode connection {why}; opening it again");
                report(self.config.on_error.as_ref(), &ImError::Transport(reconnecting));
            }
            backoff.reset();
        }
    }

    async fn send(&self, to: &Destination, message: &Post) -> Result<MessageRef, ImError> {
        match message {
            Post::Text(text) => {
                let (first, rest) = split(text, MAX_TEXT_CHARS);
                let posted = self.post(to, &first, None).await?;
                // 其余部分发到同一个线程；第一条直接发在聊天里时由它开启这个线程。
                let thread = posted.thread();
                for part in &rest {
                    self.post(&thread, part, None).await?;
                }
                Ok(posted)
            }
            Post::ApprovalRequest { id, card } => {
                let labels = &self.config.labels;
                let request = card_request(labels, card);
                // 线程放在按钮的 value 里传递：文档列出的 block_actions 字段不包括消息所在的线程。
                let value = match &to.thread {
                    Some(thread) => format!("{thread}/{id}"),
                    None => id.0.clone(),
                };
                let blocks = json!([
                    section(&request),
                    {
                        "type": "actions",
                        "elements": [
                            button(&labels.allow_once, ALLOW_ACTION, &value, "primary"),
                            button(&labels.deny, DENY_ACTION, &value, "danger"),
                        ],
                    },
                ]);
                let fallback = escape(&format!("{}: {}", labels.title, card.tool));
                self.post(to, &fallback, Some(blocks)).await
            }
        }
    }

    async fn update(&self, posted: &MessageRef, replacement: &Replacement) -> Result<(), ImError> {
        match replacement {
            Replacement::Text(text) => {
                let (first, rest) = split(text, MAX_TEXT_CHARS);
                let thread = posted.thread();
                match self.edit(posted, &first, None).await {
                    Ok(()) => {}
                    // Slack 拒绝了编辑（例如原消息已被删除）：改为发出文本，不让它丢失。
                    // 没有收到回应的调用可能已经编辑成功。
                    Err(CallError::Refused { .. }) => {
                        self.post(&thread, &first, None).await?;
                    }
                    Err(error) => return Err(error.into()),
                }
                for part in &rest {
                    self.post(&thread, part, None).await?;
                }
                Ok(())
            }
            Replacement::ApprovalResolved { card, user, result, .. } => {
                let labels = &self.config.labels;
                let result = resolution(labels, user.as_ref(), *result);
                let blocks = json!([section(&card_request(labels, card)), section(&result)]);
                self.edit(posted, &result, Some(blocks)).await.map_err(ImError::from)
            }
        }
    }

    fn talks_to_bots(&self) -> bool {
        true
    }

    /// `<@U…>` 是标记，保持原样；正文已转义，写不出别的 @。
    async fn mention(&self, to: &Destination, user: &UserId, text: &str) -> Result<(), ImError> {
        let mention = format!("<@{user}> ");
        // 每段都给 @ 留出位置：拆完才知道哪一段是最后一段。
        let room = MAX_TEXT_CHARS.saturating_sub(mention.chars().count());
        let (mut last, rest) = split(text, room);
        for next in rest {
            let part = std::mem::replace(&mut last, next);
            self.post(to, &part, None).await?;
        }
        self.post(to, &format!("{mention}{last}"), None).await.map(drop)
    }

    /// 外部上传（需要 `files:write`）。
    async fn send_file(&self, to: &Destination, file: &Attachment) -> Result<(), ImError> {
        self.upload(to, file).await
    }

    /// `conversations.replies`，逐页读到线程末尾（需要 `channels:history` 或 `groups:history`）：
    /// Slack 按从旧到新返回线程的根消息与回复（“The earliest messages in the time range are
    /// returned first”），所以最新的在最后一页。
    ///
    /// 只有第一页失败才让调用失败。之后某一页读不出，或线程超过 `MAX_HISTORY_PAGES` 页时，
    /// 以到那时读到的最新消息结束读取，并报告。
    async fn thread_history(&self, at: &Destination, limit: usize) -> Result<Vec<Said>, ImError> {
        let Some(thread) = &at.thread else {
            return Ok(Vec::new());
        };
        let unknown = Me::default();
        let me = self.me.get().unwrap_or(&unknown);
        let mut latest = Vec::new();
        let mut cursor = String::new();
        for page in 0..MAX_HISTORY_PAGES {
            // 之后的页立即放弃：等过它的限频可能比调用方等得还久，已读到的页也会随之丢失。
            let retries = if page == 0 { RATE_LIMIT_RETRIES } else { 0 };
            let answer = match self.replies_page(at, thread, &cursor, retries).await {
                Ok(answer) => answer,
                Err(error) if page == 0 => return Err(error),
                Err(error) => {
                    report(
                        self.config.on_error.as_ref(),
                        &read_in_part(at, thread, &error.to_string()),
                    );
                    return Ok(latest);
                }
            };
            latest.extend(history(&answer, me));
            // 调用方只要最新的：随着各页读入，较旧的丢掉。
            let older = latest.len().saturating_sub(limit);
            latest.drain(..older);
            match next_cursor(&answer) {
                Some(next) => cursor = next.to_string(),
                None => return Ok(latest),
            }
        }
        let longer = format!("it has more than {MAX_HISTORY_PAGES} pages of {HISTORY_PAGE_MESSAGES} messages");
        report(self.config.on_error.as_ref(), &read_in_part(at, thread, &longer));
        Ok(latest)
    }

    /// 读到 `mention` 为止的 `conversations.history`（需要 `channels:history` 或
    /// `groups:history`）：一页，Slack 按最新的在前返回（“The most recent messages in the time
    /// range are returned first”），除非其中大部分被剔除（例如加入频道的消息），否则包含 `limit`
    /// 条消息。这个方法把线程留给 `conversations.replies`（“To retrieve a message from a thread,
    /// check out conversations.replies”）。
    async fn chat_history(&self, mention: &MessageRef, limit: usize) -> Result<Vec<Said>, ImError> {
        let unknown = Me::default();
        let me = self.me.get().unwrap_or(&unknown);
        let answer = self.history_page(mention).await?;
        let mut latest = history(&answer, me);
        latest.truncate(limit);
        latest.reverse();
        Ok(latest)
    }

    /// `users.info`（需要 `users:read`）：显示名，没有时用真实姓名。不以用户身份发消息的集成以其
    /// bot ID 识别，名字由 `bots.info` 给出（同一个 scope）。
    async fn display_name(&self, user: &UserId) -> Result<Option<String>, ImError> {
        let token = &self.config.bot_token;
        let answer = match self.call("users.info", token, &[("user", user.0.as_str())], None).await {
            Err(CallError::Refused { code, .. }) if code == "user_not_found" => {
                let answer = self.call("bots.info", token, &[("bot", user.0.as_str())], None).await?;
                return Ok(answer["bot"]["name"].as_str().map(String::from));
            }
            answer => answer?,
        };
        let profile = &answer["user"]["profile"];
        Ok([
            &profile["display_name"],
            &profile["real_name"],
            &answer["user"]["real_name"],
        ]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|name| !name.trim().is_empty())
        .map(String::from))
    }

    /// 用 `eyes` 表情调用 `reactions.add`（需要 `reactions:write`）。
    async fn acknowledge(&self, message: &MessageRef) -> Result<(), ImError> {
        let body = json!({"channel": message.at.chat.0, "timestamp": message.id.0, "name": ACK_REACTION});
        match self
            .call("reactions.add", &self.config.bot_token, &[], Some(&body))
            .await
        {
            // 之前已确认过，例如因重新投递。
            Err(CallError::Refused { code, .. }) if code == "already_reacted" => Ok(()),
            other => other.map(drop).map_err(ImError::from),
        }
    }

    /// `image` 的私有 URL 背后的文件，用 bot token 获取（需要 `files:read`）。
    async fn image(&self, _message: &MessageRef, image: &ImageRef, max_bytes: usize) -> Result<Vec<u8>, ImError> {
        let failed = |why: String| ImError::Transport(format!("slack file {}: {why}", image.name));
        let url = self.file_url(&image.key)?;
        let response = self
            .http
            .get(url)
            .bearer_auth(&self.config.bot_token)
            .send()
            .await
            .map_err(|error| failed(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(failed(format!("HTTP {status}")));
        }
        // Slack 对不接受的 token 回应其登录页，状态为 200。
        if content_type_is(&response, "text/html") {
            return Err(failed(
                "Slack sent a page instead of the file; the bot token may lack files:read".into(),
            ));
        }
        body_within(response, max_bytes).await.map_err(failed)
    }
}

impl SlackChannel {
    /// 把文件的私有 URL `key` 转成 bot token 可以访问的 URL：在 Slack 的文件主机上，或在 `api_base`
    /// 的主机上（例如测试服务器）。其他位置的文件（例如别的应用分享的远程文件）不去获取，直接拒绝：
    /// 它的 URL 不属于 Slack。
    fn file_url(&self, key: &str) -> Result<Url, ImError> {
        let refused = || ImError::Transport(format!("slack: {key} is not a URL of a file Slack keeps"));
        let url = Url::parse(key).map_err(|_| refused())?;
        let api = self.api_base.url();
        let on_api_host = url.scheme() == api.scheme()
            && url.host_str() == api.host_str()
            && url.port_or_known_default() == api.port_or_known_default();
        let on_file_host = url.scheme() == "https" && url.host_str() == Some(FILE_HOST);
        if on_api_host || on_file_host {
            Ok(url)
        } else {
            Err(refused())
        }
    }
}

/// `conversations.replies` 的回应 `answer` 之后一页的游标；线程最后一页的游标为空或缺失，此时为
/// `None`。
fn next_cursor(answer: &Value) -> Option<&str> {
    answer["response_metadata"]["next_cursor"]
        .as_str()
        .filter(|cursor| !cursor.is_empty())
}

/// `at` 所在聊天的线程 `thread` 没有读到末尾时告诉运维人员的内容，以及原因 `why`：
/// 此时用的消息是已读到的消息中最新的，而不是整个线程中最新的。
fn read_in_part(at: &Destination, thread: &ThreadId, why: &str) -> ImError {
    ImError::Transport(format!(
        "slack conversations.replies: thread {thread} in {} was not read to its end, so its latest messages may be missing: {why}",
        at.chat
    ))
}
