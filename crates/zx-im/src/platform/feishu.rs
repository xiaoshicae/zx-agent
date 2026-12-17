//! 飞书：消息与卡片点击经官方 SDK 使用的长连接到达；发送走开放 API。
//!
//! 长连接没有公开的规范。这里参照官方 Go SDK（`larksuite/oapi-sdk-go`，分支 `v3_main` 的
//! `db9f52d0`，包 `ws`），只改了一处：事件在其消息存入后就确认，而不是处理完才确认，
//! 因为飞书会重新投递三秒内没有确认的事件。
//!
//! - `api`：开放 API 调用与租户 token
//! - `connection`：长连接
//! - `frame`：长连接的帧
//! - `events`：经长连接到达的内容，以及通道发出的文本与卡片
//! - `history`：机器人第一次回答之前说过的话，经消息 API 读取

mod api;
mod connection;
mod events;
mod frame;
mod history;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zx_agent::ai::Proxy;
use zx_util::sync::lock;

use self::api::CallError;
use self::connection::{ClientConfig, PREFIX};
use self::events::{button, card, card_request, markdown, resolution, text_content};
use super::{
    ApiBase, Backoff, BuiltChannel, Connection, DEFAULT_REQUEST_TIMEOUT, Ended, FEISHU, MAX_TEXT_CHARS, Pacer,
    PlatformFactory, PlatformInput, address, expanded_section, http_client, pause, report, split_text,
};
use crate::{
    Attachment, CardLabels, Destination, ErrorReport, ImChannel, ImError, ImageRef, Inlet, MessageId, MessageRef, Post,
    Replacement, Said,
};

/// 开放 API 的地址。
const DEFAULT_API_BASE: &str = "https://open.feishu.cn";
/// 文档推荐的租户 token 端点；较早的 `/open-apis/auth/v3/tenant_access_token/internal`
/// 被标为历史版本。
const DEFAULT_TOKEN_URL: &str = "https://accounts.feishu.cn/oauth/v3/token";
/// 存放凭据的变量，除非 im.toml 的 `[feishu]` 段指定了别的变量。
const DEFAULT_APP_ID_ENV: &str = "FEISHU_APP_ID";
const DEFAULT_APP_SECRET_ENV: &str = "FEISHU_APP_SECRET";
/// 默认情况下向同一个聊天两次发消息的最短间隔：见 [`FeishuConfig::post_interval`]。
const DEFAULT_POST_INTERVAL: Duration = Duration::from_millis(200);

/// [`FeishuChannel`] 的设置。密钥只发给 token 与端点的 URL。
pub struct FeishuConfig {
    pub app_id: String,
    pub app_secret: String,
    /// 开放 API 的基址 URL：除非使用代理或测试服务器，否则为 `https://open.feishu.cn`。须是不带
    /// query 或 fragment 的 `http://` 或 `https://` URL：每个调用的路径都接在它后面。
    pub api_base: String,
    /// 租户 token 端点：默认为文档推荐的 `https://accounts.feishu.cn/oauth/v3/token`。须是
    /// `http://` 或 `https://` URL。
    pub token_url: String,
    /// 每次 API 调用与打开 WebSocket 的时限。
    pub request_timeout: Duration,
    /// 向同一个聊天两次发消息的最短间隔：一个群里的机器人共用每秒五条消息的额度。
    pub post_interval: Duration,
    pub labels: CardLabels,
    /// 通道遇到问题但继续运行时调用，传入发生的事，让运维人员能看到：
    /// 每次连接失败的尝试（在通道等待并重试之前）、变得静默的连接、无法解码的帧，以及不是 JSON
    /// 的事件。
    pub on_error: Option<ErrorReport>,
    /// 连接 API 与长连接的方式：默认 API 走环境中的代理，长连接直连。
    pub proxy: Proxy,
}

impl FeishuConfig {
    /// 应用 `app_id` 配 `app_secret` 的设置，其他字段都取默认值。
    pub fn new(app_id: String, app_secret: String) -> Self {
        Self {
            app_id,
            app_secret,
            api_base: DEFAULT_API_BASE.into(),
            token_url: DEFAULT_TOKEN_URL.into(),
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            post_interval: DEFAULT_POST_INTERVAL,
            labels: CardLabels::default(),
            on_error: None,
            proxy: Proxy::default(),
        }
    }
}

/// im.toml 的 `[feishu]` 段，占位符已展开：应用的凭据，以及其 API 的位置。
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct FeishuSection {
    /// 自建应用的 App ID。
    app_id: String,
    /// App Secret。
    app_secret: String,
    /// 开放 API 的基址 URL，用于代理或测试服务器。
    api_base: Option<String>,
    /// 租户 token 的 URL，用于代理或测试服务器。
    token_url: Option<String>,
}

/// App ID 与 App Secret 的键，以及段里没有指定时存放它们的变量。
const APP: [(&str, &str); 2] = [("appId", DEFAULT_APP_ID_ENV), ("appSecret", DEFAULT_APP_SECRET_ENV)];

/// 飞书，由 im.toml 的 `[feishu]` 段配置。
pub(super) struct Feishu;

impl PlatformFactory for Feishu {
    /// App Secret 是凭据，App ID 不是密钥。应用的某个变量没有值、`apiBase` 或 `tokenUrl`
    /// 不是可以调用的地址，或通道无法构建时失败。
    fn build(&self, input: PlatformInput<'_>) -> anyhow::Result<BuiltChannel> {
        let (section, credentials) = expanded_section(input.section, &APP, &["appSecret"])?;
        let section: FeishuSection = toml::Value::Table(section).try_into()?;
        let mut config = FeishuConfig::new(section.app_id, section.app_secret);
        // 每个地址在这里按其键名拒绝；通道按自己的设置名检查其设置。
        if let Some(base) = section.api_base {
            ApiBase::of("apiBase", &base)?;
            config.api_base = base;
        }
        if let Some(url) = section.token_url {
            address("tokenUrl", &url)?;
            config.token_url = url;
        }
        config.labels.clone_from(input.labels);
        config.on_error = Some(input.on_error);
        config.proxy = input.proxy.clone();
        let channel = FeishuChannel::new(config)?;
        Ok(BuiltChannel {
            channel: Arc::new(channel),
            credentials,
        })
    }
}

/// 经长连接接入的飞书。需要一个自建应用：事件与回调都选长连接，订阅 `im.message.receive_v1` 事件与
/// `card.action.trigger` 回调，有发消息的权限；在群里只需要读取 @ 机器人的消息的权限。
///
/// 可选：读取群里全部消息的权限（`im:message.group_msg`）会送来话题中没有 @ 机器人的回复，
/// 也让它能读取第一次被 @ 的话题，以及群里自上次 @ 它以来的消息。没有这项权限时这些读取会失败，
/// 服务会报告，机器人在不知道之前内容的情况下回答。
pub struct FeishuChannel {
    config: FeishuConfig,
    /// `config.api_base` 与 `config.token_url`，已在建通道时检查过。
    api_base: ApiBase,
    token_url: Url,
    http: reqwest::Client,
    /// 租户 token 及其过期时间。用异步锁，续期期间一直持有，这样并发的调用会等同一次续期，
    /// 而不是各自发起续期。
    token: tokio::sync::Mutex<Option<(String, Instant)>>,
    posts: Pacer,
    /// 到目前为止见过的私聊：在私聊里回复不开话题。
    direct: Mutex<HashSet<String>>,
    /// 机器人的 open_id，问过一次后保存：@ 它时用的就是这个标识。
    me: OnceLock<String>,
}

impl FeishuChannel {
    /// `config` 对应的通道。[`FeishuConfig::api_base`] 或 [`FeishuConfig::token_url`]
    /// 不是可以调用的地址时是配置错误，报错列出设置名；HTTP 客户端无法构建时（例如代理不是
    /// `http://` 形式的代理 URL）也是配置错误。
    pub fn new(config: FeishuConfig) -> Result<Self, ImError> {
        Ok(Self {
            api_base: ApiBase::of("api_base", &config.api_base)?,
            token_url: address("token_url", &config.token_url)?,
            http: http_client(config.request_timeout, &config.proxy)?,
            posts: Pacer::new(config.post_interval),
            config,
            token: tokio::sync::Mutex::new(None),
            direct: Mutex::default(),
            me: OnceLock::new(),
        })
    }

    /// 发送类型为 `msg_type` 的 `content`：`to` 指明了线程时作为线程中的回复，
    /// 否则作为聊天中的新消息。
    async fn post(&self, to: &Destination, msg_type: &str, content: String) -> Result<MessageRef, ImError> {
        self.posts.turn(&to.chat.0).await?;
        let answer = match &to.thread {
            Some(root) => {
                let direct = lock(&self.direct).contains(&to.chat.0);
                let body = json!({"msg_type": msg_type, "content": content, "reply_in_thread": !direct});
                let path = format!("/open-apis/im/v1/messages/{}/reply", root.0);
                self.api(Method::POST, &path, &[], Some(&body)).await?
            }
            None => {
                let body = json!({"receive_id": to.chat.0, "msg_type": msg_type, "content": content});
                let path = "/open-apis/im/v1/messages";
                self.api(Method::POST, path, &[("receive_id_type", "chat_id")], Some(&body))
                    .await?
            }
        };
        let id = answer["data"]["message_id"]
            .as_str()
            .ok_or_else(|| ImError::Transport("feishu: no message_id in the answer".into()))?;
        Ok(MessageRef {
            at: to.clone(),
            id: MessageId(id.into()),
        })
    }

    async fn post_text(&self, to: &Destination, text: &str) -> Result<MessageRef, ImError> {
        self.post(to, "text", text_content(text)).await
    }
}

#[async_trait]
impl ImChannel for FeishuChannel {
    fn platform(&self) -> &str {
        FEISHU
    }

    async fn run(&self, inlet: Inlet, cancel: &CancellationToken) -> Result<(), ImError> {
        let mut config = ClientConfig::default();
        // 在服务端还没设置重连间隔时使用。
        let mut backoff = Backoff::default();
        loop {
            let connected = tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(()),
                connected = self.connect(&mut config) => connected?,
            };
            let wait = match connected {
                Connection::Open(link) => {
                    backoff.reset();
                    let why = match self.receive(*link, &mut config, &inlet, cancel).await {
                        Ended::Cancelled => return Ok(()),
                        Ended::Closed => None,
                        Ended::Lost(why) => Some(format!("lost ({why})")),
                        Ended::Silent(silence) => Some(format!("silent for {silence:?}")),
                    };
                    if let Some(why) = why {
                        let reconnecting = format!("{PREFIX}: {why}; opening it again");
                        report(self.config.on_error.as_ref(), &ImError::Transport(reconnecting));
                    }
                    // 按服务端的要求把重连错开。
                    connection::jitter(config.nonce)
                }
                Connection::Later(reason) => {
                    report(self.config.on_error.as_ref(), &ImError::Transport(reason));
                    config.reconnect.unwrap_or_else(|| backoff.advance())
                }
            };
            if !pause(wait, cancel).await {
                return Ok(());
            }
        }
    }

    async fn send(&self, to: &Destination, message: &Post) -> Result<MessageRef, ImError> {
        match message {
            Post::Text(text) => {
                let (first, rest) = split(text);
                let posted = self.post_text(to, &first).await?;
                // 其余部分发到同一个线程；第一条直接发在聊天里时由它开启这个线程。
                let thread = posted.thread();
                for part in &rest {
                    self.post_text(&thread, part).await?;
                }
                Ok(posted)
            }
            Post::ApprovalRequest { id, card: request } => {
                let labels = &self.config.labels;
                let text = card_request(labels, request);
                // 点击带有找到对话所需的全部信息。
                let value = |choice: &str| {
                    json!({
                        "zx": choice,
                        "approval": id.0,
                        "chat": to.chat.0,
                        "thread": to.thread.as_ref().map(|thread| &thread.0),
                    })
                };
                let card = card(&[
                    markdown(&text),
                    button(&labels.allow_once, "primary", &value("allow_once")),
                    button(&labels.deny, "danger", &value("deny")),
                ]);
                self.post(to, "interactive", card).await
            }
        }
    }

    async fn update(&self, posted: &MessageRef, replacement: &Replacement) -> Result<(), ImError> {
        match replacement {
            Replacement::Text(text) => {
                let (first, rest) = split(text);
                let thread = posted.thread();
                let path = format!("/open-apis/im/v1/messages/{}", posted.id.0);
                let body = json!({"msg_type": "text", "content": text_content(&first)});
                match self.api(Method::PUT, &path, &[], Some(&body)).await {
                    Ok(_) => {}
                    // 飞书拒绝了编辑（一条消息可编辑 20 次，且须在租户管理员设定的时间内）：
                    // 改为发出文本，不让它丢失。
                    Err(CallError::Refused(_)) => {
                        self.post_text(&thread, &first).await?;
                    }
                    Err(error) => return Err(error.into()),
                }
                for part in &rest {
                    self.post_text(&thread, part).await?;
                }
                Ok(())
            }
            Replacement::ApprovalResolved {
                card: request,
                user,
                result,
                ..
            } => {
                let labels = &self.config.labels;
                let elements = vec![
                    markdown(&card_request(labels, request)),
                    markdown(&resolution(labels, user.as_ref(), *result)),
                ];
                let path = format!("/open-apis/im/v1/messages/{}", posted.id.0);
                let body = json!({"content": card(&elements)});
                self.api(Method::PATCH, &path, &[], Some(&body))
                    .await
                    .map(drop)
                    .map_err(ImError::from)
            }
        }
    }

    /// 先上传文件，再作为文件消息发出：图片也这样处理，因此会显示为文件。
    async fn send_file(&self, to: &Destination, file: &Attachment) -> Result<(), ImError> {
        let key = self.upload(file).await?;
        self.post(to, "file", json!({"file_key": key}).to_string())
            .await
            .map(drop)
    }

    /// 话题的根消息与最新的消息，经消息 API 读取（`history`）。
    async fn thread_history(&self, at: &Destination, limit: usize) -> Result<Vec<Said>, ImError> {
        self.topic_history(at, limit).await
    }

    /// 群里在 `mention` 之前最新的消息，经消息 API 读取（`history`）。
    async fn chat_history(&self, mention: &MessageRef, limit: usize) -> Result<Vec<Said>, ImError> {
        self.group_history(mention, limit).await
    }

    /// `message` 的图片 `image`，经消息资源 API 获取，需要 `im:message`、`im:message:readonly`、
    /// `im:message.history:readonly` 三项权限之一。
    async fn image(&self, message: &MessageRef, image: &ImageRef, max_bytes: usize) -> Result<Vec<u8>, ImError> {
        let path = format!("/open-apis/im/v1/messages/{}/resources/{}", message.id.0, image.key);
        self.resource(&path, &[("type", "image")], max_bytes).await
    }
}

/// 把文本拆成每段最多一条消息长度：第一段与其余各段。
fn split(text: &str) -> (String, Vec<String>) {
    split_text(text, MAX_TEXT_CHARS, String::push)
}
