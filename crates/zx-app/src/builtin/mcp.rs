//! 外部 MCP 服务器的客户端，只列出和调用它们的工具，经由 Streamable HTTP。
//! 服务器以及模型能得到其中哪些工具，来自配置；调用能否运行由宿主的策略决定，而不是由服务器决定：
//! 它的工具注解只是提示，除非宿主信任它的只读注解（[`ServerConfig::trust_read_only`]）。
//!
//! 服务器暂时宕机，或重启后丢失了会话，在它恢复应答后可以继续调用：其间的调用会失败；
//! 服务器表示会话已不存在时（HTTP 404），rmcp 会开一个新会话并重发请求。工具只在连接时列出一次。
//!
//! [`Server`] 提供它的工具（[`Server::tools`]），供 agent 的
//! [`AgentConfig::tools`](zx_core::AgentConfig::tools) 使用。
//!
//! - `http`：服务器的传输层用来发送请求的 HTTP 客户端，经由它的代理

mod http;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam, ClientCapabilities,
    ClientConfig, ClientRequest, ContentBlock, Implementation, ProgressNotificationParam, ProgressToken,
    ProtocolVersion, RequestId, ResourceContents, ServerResult,
};
use rmcp::service::{NotificationContext, Peer, PeerRequestOptions, RunningService, ServiceError};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientHandler, ClientLifecycleMode, RoleClient, serve_client_with_lifecycle};
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use zx_core::tools::{Effects, Tool, ToolContext, ToolOutput};

use self::http::http_client;
use crate::builtin::ai::provider::api_identifier;
use crate::builtin::ai::{Proxy, ToolDef};
use crate::builtin::images;
use crate::builtin::sync::lock;
use crate::builtin::text::prefix_noted;
use crate::builtin::tools::truncate::truncate_head_noted;
use crate::builtin::tools::unless_cancelled;

/// OpenAI 兼容 API 接受的最长工具名：“a-z, A-Z, 0-9, or contain underscores and dashes, with a
/// maximum length of 64”（openai-openapi，`FunctionObject`）。
pub const MAX_TOOL_NAME_CHARS: usize = 64;
/// 工具描述随每次请求发送，且由服务器编写，所以截到这个大小。
const MAX_DESCRIPTION_BYTES: usize = 4 * 1024;
/// 连接与列出工具的默认时限。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// 一次工具调用在没有服务器消息时的默认时限。
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// 一次调用能缓存的进度更新条数，超出后丢弃服务器的通知：调用随到随读，
/// 超出这个数量的突发只会丢失一些更新。
const MAX_QUEUED_PROGRESS: usize = 16;
/// 等待服务器接收“请求已放弃”通知的最长时间。这个通知只是礼节，让传输层能关闭该请求的流；
/// 需要回答的那个调用已经不在了。
const GIVE_UP_TIMEOUT: Duration = Duration::from_secs(10);
/// 传输层（Streamable HTTP）自己设置、配置不能设置的请求头。
const TRANSPORT_HEADERS: [&str; 5] = [
    "accept",
    "content-type",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
];

/// 一个 MCP 服务器，以及要从中取用的工具。
///
/// 用 [`ServerConfig::new`] 与结构体更新语法构造。它持有凭据，所以不实现 `Debug`。
pub struct ServerConfig {
    /// ASCII 小写字母、数字与 `-`。工具以 `<name>__<tool>` 的名字交给模型。
    pub name: String,
    /// 服务器的 MCP 端点，`http://` 或 `https://`。
    pub url: String,
    /// 每次请求都以 `Authorization: Bearer <token>` 发送；`None` 时不发送。
    pub token: Option<String>,
    /// 每次请求额外发送的请求头，按名字与值给出，例如租户或 API key。
    /// 不能是传输层自己的请求头（`Accept`、`Content-Type`、`Mcp-Session-Id`、
    /// `MCP-Protocol-Version`、`Last-Event-ID`），有 `token` 时也不能再给 `Authorization`。
    /// 值可能是凭据：错误中只写出请求头的名字。
    pub headers: Vec<(String, String)>,
    /// 要提供给模型的服务器工具，按服务器给的名字列出。其他工具（包括它们的描述）不提供。不能为空。
    pub tools: Vec<String>,
    /// 是否信任服务器的 `readOnlyHint`：信任时，它注解为只读的工具声明 [`Effects::ReadOnly`]，
    /// 宿主可以让它不经询问就运行。不信任时，注解只是提示，每个工具都声明有副作用。
    pub trust_read_only: bool,
    /// 连接与列出工具的时限。不能为零。
    pub connect_timeout: Duration,
    /// 一次调用在没有回答也没有进度通知时最多能持续多久：每个通知都会重新计时（pi:
    /// 收到进度时重新设定请求超时）。一直报告进度的调用受运行的超时与取消约束。不能为零。
    pub call_timeout: Duration,
    /// 请求怎样到达服务器：默认经由环境中的代理。
    pub proxy: Proxy,
}

impl ServerConfig {
    /// 位于 `url` 的服务器 `name` 上 `tools` 的设置：没有 token 或其他请求头，不信任注解，
    /// 使用默认超时（[`DEFAULT_CONNECT_TIMEOUT`]、[`DEFAULT_CALL_TIMEOUT`]），经由环境中的代理。
    pub fn new(name: impl Into<String>, url: impl Into<String>, tools: Vec<String>) -> Self {
        Self {
            name: name.into(),
            url: url.into(),
            token: None,
            headers: Vec::new(),
            tools,
            trust_read_only: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            proxy: Proxy::default(),
        }
    }

    /// 不连接，只检查设置，并按顺序返回模型调用所配置工具时使用的名字：`<name>__<tool>`，其中 ASCII
    /// 字母、数字、`_` 与 `-` 以外的字符换成 `_`。[`Server::connect`] 做同样的检查。
    ///
    /// 错误（每个都写出服务器）：名字不是由 ASCII 小写字母、数字与 `-` 组成（这样它在工具名的第一个
    /// `__` 处结束）；URL 不是 `http://` 或 `https://`；请求头的名字或值无效、属于传输层自己、
    /// 重复给出，或者有 token 时又给了 `Authorization`；超时为零；没有工具；名字超过模型 API
    /// 接受的长度（[`MAX_TOOL_NAME_CHARS`]）；两个工具会得到相同的名字。
    pub fn validate(&self) -> Result<Vec<String>, String> {
        self.check().map(|checked| checked.names)
    }

    /// [`validate`](Self::validate) 所做的检查，附带解析出的结果。
    fn check(&self) -> Result<Checked, String> {
        let server = self.name.as_str();
        check_server_name(server)?;
        if self.url.trim().is_empty() {
            return Err(fault(server, "url is empty"));
        }
        let url = reqwest::Url::parse(&self.url).map_err(|error| fault(server, format!("invalid url: {error}")))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(fault(server, "the url must be http:// or https://"));
        }
        let headers = self.header_map()?;
        // 超时为零会让每次连接和每次调用在得到回答之前就结束。
        for (field, timeout) in [
            ("connect_timeout", self.connect_timeout),
            ("call_timeout", self.call_timeout),
        ] {
            if timeout.is_zero() {
                return Err(fault(server, format_args!("{field} must be greater than zero")));
            }
        }
        if self.tools.is_empty() {
            return Err(fault(server, "tools lists no tool"));
        }
        let mut names: Vec<String> = Vec::new();
        for tool in &self.tools {
            let name = tool_name(server, tool)?;
            if names.contains(&name) {
                return Err(fault(
                    server,
                    format!("tool {tool:?} would be named {name:?}, like another of its tools"),
                ));
            }
            names.push(name);
        }
        let mut urls = [self.url.clone(), url.as_str().to_string()];
        urls.sort_by_key(|url| std::cmp::Reverse(url.len()));
        Ok(Checked {
            address: Address {
                urls,
                origin: url.origin().ascii_serialization(),
            },
            headers,
            names,
        })
    }

    /// 传输层发送的配置请求头，值标记为敏感。错误中写出请求头的名字，从不写出它的值。
    fn header_map(&self) -> Result<HashMap<HeaderName, HeaderValue>, String> {
        let server = self.name.as_str();
        let mut headers = HashMap::new();
        for (name, value) in &self.headers {
            let refused = |problem: &str| fault(server, format_args!("header {name:?} {problem}"));
            let parsed = HeaderName::from_bytes(name.as_bytes()).map_err(|_| refused("is not a valid header name"))?;
            if TRANSPORT_HEADERS.contains(&parsed.as_str()) {
                return Err(refused("is set by the transport"));
            }
            if parsed == AUTHORIZATION && self.token.is_some() {
                return Err(refused("is set by the token"));
            }
            let mut value =
                HeaderValue::from_str(value).map_err(|_| refused("has a value that is not a valid header value"))?;
            value.set_sensitive(true);
            if headers.insert(parsed, value).is_some() {
                return Err(refused("is given more than once"));
            }
        }
        Ok(headers)
    }
}

/// 服务器的设置，已检查。
struct Checked {
    address: Address,
    /// 配置的请求头，按小写名字索引。
    headers: HashMap<HeaderName, HeaderValue>,
    /// 模型调用其工具时使用的名字，按配置顺序排列。
    names: Vec<String>,
}

/// 服务器在哪里，以及其中哪些可以显示：URL 的用户、路径或查询中可能含有凭据，而 HTTP
/// 客户端的错误会写出完整的 URL。
#[derive(Clone)]
struct Address {
    /// 配置中的 URL，以及 HTTP 客户端解析后写出的 URL：较长的排在前面，
    /// 这样隐藏另一个时不会留下它的一部分。
    urls: [String; 2],
    /// URL 的协议、主机与端口。
    origin: String,
}

impl Address {
    /// `text`，其中服务器的 URL 改写为它的 origin。
    fn hide(&self, text: &str) -> String {
        self.urls
            .iter()
            .fold(text.to_string(), |text, url| text.replace(url.as_str(), &self.origin))
    }
}

type Client = RunningService<RoleClient, Handler>;

/// 已连接的 MCP 服务器，以及从中取用的工具。
pub struct Server {
    origin: String,
    protocol_version: String,
    tools: Vec<Arc<dyn Tool>>,
}

impl Server {
    /// 连接、商定协议版本、列出服务器的工具并保留配置的那些。先向服务器请求 `server/discover`（协议
    /// 2026-07-28），如果它像旧服务器那样应答，再走 `initialize` 握手（2025-11-25）。
    ///
    /// 错误（每个都写出服务器）：[`ServerConfig::validate`] 拒绝的设置、在 `connect_timeout`
    /// 内没有应答、协议或传输层失败，以及服务器不提供某个配置的工具。token、请求头的值以及 URL
    /// 的用户、路径与查询从不出现在错误中。
    pub async fn connect(config: ServerConfig) -> Result<Self, String> {
        let checked = config.check()?;
        let (client, listed) = connect_and_list(&config, &checked).await?;
        // 完成的握手或发现会记录服务器的信息，所以预计用不到这个空的后备值；它只影响报告的内容。
        let protocol_version = client
            .peer_info()
            .map(|info| info.protocol_version.to_string())
            .unwrap_or_default();
        Self::with_tools(&config, checked, protocol_version, &listed, &Arc::new(client))
    }

    /// 在它 `listed` 的工具中挑出配置的工具，作为给模型的工具；模型用 `checked` 中的名字调用它们，
    /// 每个配置的工具一个。
    fn with_tools(
        config: &ServerConfig,
        checked: Checked,
        protocol_version: String,
        listed: &[rmcp::model::Tool],
        client: &Arc<Client>,
    ) -> Result<Self, String> {
        let server = config.name.as_str();
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        for (remote, name) in config.tools.iter().zip(&checked.names) {
            let Some(offered) = listed.iter().find(|tool| tool.name.as_ref() == remote.as_str()) else {
                let offered: Vec<&str> = listed.iter().map(|tool| tool.name.as_ref()).collect();
                return Err(fault(
                    server,
                    format!("it has no tool named {remote:?}; it offers: {}", offered.join(", ")),
                ));
            };
            let read_only = offered
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.read_only_hint);
            tools.push(Arc::new(McpTool {
                definition: ToolDef {
                    name: name.clone(),
                    description: description(offered.description.as_deref()),
                    parameters: Value::Object(offered.input_schema.as_ref().clone()),
                },
                remote: remote.clone(),
                server: server.to_string(),
                address: checked.address.clone(),
                client: Arc::clone(client),
                timeout: config.call_timeout,
                effects: if config.trust_read_only && read_only == Some(true) {
                    Effects::ReadOnly
                } else {
                    Effects::SideEffects
                },
            }));
        }
        Ok(Self {
            origin: checked.address.origin,
            protocol_version,
            tools,
        })
    }

    /// 服务器 URL 的协议、主机与端口，例如 `https://mcp.example.com`：这是它可以显示的部分，
    /// 因为用户、路径或查询中可能含有凭据。
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// 与服务器商定的协议版本，例如 `2026-07-28`。
    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// 配置的工具，按配置顺序，供 agent 提供给模型。它们共享连接，只要还保留着其中任何一个，
    /// 连接就保持打开。
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools.clone()
    }
}

/// `server` 的错误，服务器名写在最前面，这样每条消息都说明是哪个服务器失败了。
fn fault(server: &str, message: impl std::fmt::Display) -> String {
    format!("MCP server {server}: {message}")
}

/// 请求出了什么问题：传输层自己的错误去掉 rmcp 的包装（包装里会写出它的内部类型），其他错误按 rmcp
/// 的写法。
fn service_error(error: &ServiceError) -> String {
    match error {
        ServiceError::TransportSend(sent) => sent.error.to_string(),
        other => other.to_string(),
    }
}

/// 在服务器的连接超时内连接它，每次请求都发送 `checked` 中的请求头，并列出它的工具。
async fn connect_and_list(
    config: &ServerConfig,
    checked: &Checked,
) -> Result<(Client, Vec<rmcp::model::Tool>), String> {
    let server = config.name.as_str();
    // 服务器应答 404 时（丢失会话后它就会这样），rmcp
    // 会开一个新会话并重发请求（`reinit_on_expired_session`，默认开启）。
    let mut transport_config =
        StreamableHttpClientTransportConfig::with_uri(config.url.as_str()).custom_headers(checked.headers.clone());
    if let Some(token) = &config.token {
        transport_config = transport_config.auth_header(token.as_str());
    }
    let http = http_client(&config.proxy).map_err(|error| fault(server, error))?;
    let transport = StreamableHttpClientTransport::with_client(http, transport_config);
    let lifecycle = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::LATEST],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let connecting = async {
        let client = serve_client_with_lifecycle(Handler::new(), transport, lifecycle)
            .await
            .map_err(|error| error.to_string())?;
        let listed = client.list_all_tools().await.map_err(|error| service_error(&error))?;
        Ok::<_, String>((client, listed))
    };
    match tokio::time::timeout(config.connect_timeout, connecting).await {
        Ok(Ok(connected)) => Ok(connected),
        Ok(Err(error)) => Err(fault(server, checked.address.hide(&error))),
        Err(_) => Err(fault(server, format!("no answer within {:?}", config.connect_timeout))),
    }
}

/// 模型调用服务器工具时使用的名字：`<server>__<tool>`，其中 ASCII 字母、数字、`_` 与 `-`
/// 以外的字符换成 `_`。MCP 允许最长 128 个字符的工具名，可以含 `.`；模型 API
/// 允许的更短（`MAX_TOOL_NAME_CHARS`）。服务器名不含 `_`，所以第一个 `__` 就是它的结尾。
/// 名字会过长时报错。
fn tool_name(server: &str, tool: &str) -> Result<String, String> {
    let name = format!("{server}__{}", api_identifier(tool));
    if name.len() > MAX_TOOL_NAME_CHARS {
        return Err(fault(
            server,
            format_args!("tool name {name:?} is longer than {MAX_TOOL_NAME_CHARS} characters"),
        ));
    }
    Ok(name)
}

/// 服务器名由 ASCII 小写字母、数字与 `-` 组成，这样它在工具名的第一个 `__` 处结束。
fn check_server_name(name: &str) -> Result<(), String> {
    let well_formed = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if well_formed {
        Ok(())
    } else {
        Err(format!(
            "MCP server name {name:?} must be ASCII lowercase letters, digits and -"
        ))
    }
}

/// 给模型的工具描述，截到 `MAX_DESCRIPTION_BYTES`；服务器可以不提供描述。
fn description(offered: Option<&str>) -> String {
    prefix_noted(offered.unwrap_or_default(), MAX_DESCRIPTION_BYTES, |_, _| {
        " [description truncated]".to_string()
    })
}

/// 标识 zx-agent，不声明任何可选能力：只使用工具。进度通知按 rmcp 给其请求的 token 交给所属的调用。
struct Handler {
    info: ClientConfig,
    progress: Mutex<HashMap<ProgressToken, mpsc::Sender<ProgressNotificationParam>>>,
}

impl Handler {
    fn new() -> Self {
        Self {
            info: ClientConfig::new(
                ClientCapabilities::default(),
                Implementation::new("zx-agent", env!("CARGO_PKG_VERSION")),
            ),
            progress: Mutex::new(HashMap::new()),
        }
    }

    /// 携带 `token` 的进度通知，持续到这些更新被丢弃为止。
    fn subscribe(&self, token: ProgressToken) -> ProgressUpdates<'_> {
        let (sender, receiver) = mpsc::channel(MAX_QUEUED_PROGRESS);
        lock(&self.progress).insert(token.clone(), sender);
        ProgressUpdates {
            handler: self,
            token,
            receiver,
        }
    }
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        let sender = lock(&self.progress).get(&params.progress_token).cloned();
        if let Some(sender) = sender {
            // 发给已结束调用的通知，或超出调用队列容量的通知，都被丢弃。每个通知由各自的任务处理，
            // 等待空位的任务会随服务器的发送速度不断堆积。
            sender.try_send(params).ok();
        }
        std::future::ready(())
    }
}

/// 一次调用的进度；丢弃它会让处理器不再保留它的通知。
struct ProgressUpdates<'a> {
    handler: &'a Handler,
    token: ProgressToken,
    receiver: mpsc::Receiver<ProgressNotificationParam>,
}

impl Drop for ProgressUpdates<'_> {
    fn drop(&mut self) {
        lock(&self.handler.progress).remove(&self.token);
    }
}

/// 服务器的一个工具，按模型看到的样子。
struct McpTool {
    definition: ToolDef,
    /// 服务器给这个工具起的名字。
    remote: String,
    server: String,
    address: Address,
    client: Arc<Client>,
    /// 每个进度通知都会重新计时。
    timeout: Duration,
    /// 有副作用，除非宿主信任服务器关于这个工具只读的注解。
    effects: Effects,
}

impl McpTool {
    /// 失败调用的错误，按 [`service_error`] 的写法，与结果一样受长度限制。
    fn failed(&self, error: &ServiceError) -> String {
        let text = self.address.hide(&service_error(error));
        fault(
            &self.server,
            format_args!("{} failed: {}", self.remote, truncate_head_noted(&text, "error")),
        )
    }

    /// 调用在 `bound` 时间内既没有回答也没有进度时的错误。
    fn no_answer_within(&self, bound: Duration) -> String {
        fault(
            &self.server,
            format_args!("{} did not answer within {bound:?}", self.remote),
        )
    }

    /// 发送调用并等待结果，行为如 [`Tool::execute`] 对这个工具的说明。
    async fn call(&self, arguments: Map<String, Value>, ctx: &ToolContext) -> Result<CallToolResult, String> {
        let request = ClientRequest::CallToolRequest(CallToolRequest::new(
            CallToolRequestParams::new(self.remote.clone()).with_arguments(arguments),
        ));
        let options = PeerRequestOptions::with_timeout(self.timeout).reset_timeout_on_progress();
        let peer = self.client.peer();
        let handle = peer
            .send_cancellable_request(request, options)
            .await
            .map_err(|error| self.failed(&error))?;
        let unanswered = Unanswered {
            peer,
            request_id: Some(handle.id.clone()),
        };
        // rmcp 给每个请求一个进度 token；服务器的通知带着它回来，由分发器交给这个订阅。
        let mut updates = self.client.service().subscribe(handle.progress_token.clone());
        let answered = handle.await_response();
        tokio::pin!(answered);
        let answer = loop {
            tokio::select! {
                answer = &mut answered => break answer,
                Some(update) = updates.receiver.recv() => {
                    // 进度队列满了只会丢掉这一条更新。
                    ctx.report_progress(progress_text(&update));
                }
                () = ctx.cancel.cancelled() => {
                    // 丢弃 `unanswered` 就会通知服务器。
                    return Err(fault(
                        &self.server,
                        format_args!("the call to {} was cancelled", self.remote),
                    ));
                }
            }
        };
        // 已有回答，或已被 rmcp 放弃：调用超时时 rmcp 会自己通知服务器。
        unanswered.settle();
        match answer {
            Ok(ServerResult::CallToolResult(result)) => Ok(result),
            Ok(_) => Err(fault(
                &self.server,
                format_args!("{} answered with a result of another kind", self.remote),
            )),
            Err(ServiceError::Timeout { timeout }) => Err(self.no_answer_within(timeout)),
            Err(error) => Err(self.failed(&error)),
        }
    }
}

/// 已发出、还没有回答的请求。在这个状态下被丢弃时，它通知服务器放弃这个请求：
/// 调用发现自己的取消令牌被触发时如此，调用的 future 被丢弃时也如此；循环丢弃被取消运行的调用时，
/// 这些调用并不会察觉。
struct Unanswered<'a> {
    peer: &'a Peer<RoleClient>,
    /// 请求不再需要放弃时为 `None`。
    request_id: Option<RequestId>,
}

impl Unanswered<'_> {
    /// 请求已自行结束：没有什么要放弃的。
    fn settle(mut self) {
        self.request_id = None;
    }
}

impl Drop for Unanswered<'_> {
    fn drop(&mut self) {
        // 生成 Tokio 任务需要运行时；没有运行时反正也发不出任何东西。
        let (Some(request_id), Ok(_)) = (self.request_id.take(), tokio::runtime::Handle::try_current()) else {
            return;
        };
        let peer = self.peer.clone();
        // 不等待：会等它的那个调用已经没了。通知发出、发现连接已关闭或等待超时时，任务结束。
        tokio::spawn(async move { give_up(&peer, request_id).await });
    }
}

/// 通知服务器 agent 放弃了请求 `request_id`，最多等待 [`GIVE_UP_TIMEOUT`]。
/// 正是这条通知让传输层关闭该请求的流；没能及时发出的，也没有别的事可做，所以不需要它的结果。
async fn give_up(peer: &Peer<RoleClient>, request_id: RequestId) {
    let notice = peer.notify_cancelled(CancelledNotificationParam::new(
        Some(request_id),
        Some("cancelled by the agent".to_string()),
    ));
    let _ = tokio::time::timeout(GIVE_UP_TIMEOUT, notice).await;
}

/// 一个结果的工具输出：文本块原样保留，模型读不了的内容写成一行说明，没有其他内容时给出结构化结果，
/// 以上都有上限；图片按模型 API 的限制调整后放在文本旁边；以及服务器是否报告了错误。
/// 无法调整到限制内的图片在文本里写成一行，说明原因。
async fn output_of(result: &CallToolResult) -> ToolOutput {
    let mut images = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    for block in &result.content {
        parts.push(match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(image) => match images::fit_base64(&image.data).await {
                Ok(fitted) => {
                    images.push(fitted.image);
                    continue;
                }
                Err(reason) => format!("[image {} omitted: {reason}]", image.mime_type),
            },
            ContentBlock::Audio(audio) => format!("[audio {} omitted]", audio.mime_type),
            ContentBlock::ResourceLink(link) => format!("[resource {} ({})]", link.uri, link.name),
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => format!("[resource {uri}]\n{text}"),
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
                    "[resource {uri}: binary {} omitted]",
                    mime_type.as_deref().unwrap_or("data")
                ),
                // `ResourceContents` 是 non-exhaustive 的。
                _ => "[resource of an unknown kind omitted]".to_string(),
            },
            // `ContentBlock` 是 non-exhaustive 的。
            _ => "[content of an unknown kind omitted]".to_string(),
        });
    }
    if parts.is_empty()
        && let Some(structured) = &result.structured_content
    {
        parts.push(structured.to_string());
    }
    if parts.is_empty() && images.is_empty() {
        parts.push("(no content)".to_string());
    }
    ToolOutput {
        content: truncate_head_noted(&parts.join("\n"), "result"),
        images,
        // 缺省即为 false。
        is_error: result.is_error == Some(true),
        ..ToolOutput::default()
    }
}

/// 一条进度通知贡献的那一行（pi: `message`，或 `Progress <n>/<total>`）。
fn progress_text(update: &ProgressNotificationParam) -> String {
    match (&update.message, update.total) {
        (Some(message), _) if !message.is_empty() => message.clone(),
        (_, Some(total)) => format!("progress {}/{total}", update.progress),
        (_, None) => format!("progress {}", update.progress),
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.definition.name
    }

    fn definition(&self) -> ToolDef {
        self.definition.clone()
    }

    /// 有副作用，这样被打断的调用会报告为可能已改变状态；除非宿主信任服务器对这个工具只读的标注。
    fn effects(&self) -> Effects {
        self.effects
    }

    /// 调用的进度通知作为进度更新交给 `ctx`，并重新开始计算超时。遇到 `ctx.cancel`，或在 `timeout`
    /// 内既没有回答也没有进度时，停止等待。被取消的调用，
    /// 或在回答到来前被丢弃的调用（循环丢弃被取消运行的调用时就是这样），会用
    /// `notifications/cancelled` 在服务器一侧结束请求，这也会关闭该请求的流。
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let Value::Object(arguments) = args else {
            return Err("the arguments must be a JSON object".to_string());
        };
        let result = self.call(arguments, ctx).await?;
        unless_cancelled(ctx, output_of(&result)).await.ok_or_else(|| {
            format!(
                "the call to {} was cancelled while its images were prepared",
                self.remote
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_names_are_prefixed_and_limited_to_what_model_apis_accept() {
        assert_eq!(tool_name("prom", "query").unwrap(), "prom__query");
        assert_eq!(tool_name("prom", "range.query v2").unwrap(), "prom__range_query_v2");
        assert_eq!(tool_name("prom", "中文").unwrap(), "prom____");
        let long = "x".repeat(MAX_TOOL_NAME_CHARS);
        assert!(tool_name("prom", &long).unwrap_err().contains("longer than 64"));
        assert_eq!(
            tool_name("p", &"x".repeat(MAX_TOOL_NAME_CHARS - 3)).unwrap().len(),
            MAX_TOOL_NAME_CHARS
        );
    }

    #[test]
    fn server_names_are_lowercase_letters_digits_and_dashes() {
        assert!(check_server_name("prom-2").is_ok());
        for name in ["", "Prom", "prom_x", "prom x", "prom.x"] {
            assert!(check_server_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn settings_are_checked_without_connecting_and_name_the_tools_for_the_model() {
        let tools = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let config = ServerConfig::new("prom", "https://prom.example/mcp", tools(&["query", "range.query"]));
        assert_eq!(config.validate().unwrap(), ["prom__query", "prom__range_query"]);
        for (config, expected) in [
            (
                ServerConfig::new("Prom", "https://x", tools(&["q"])),
                "must be ASCII lowercase",
            ),
            (ServerConfig::new("prom", " ", tools(&["q"])), "url is empty"),
            (ServerConfig::new("prom", "not a url", tools(&["q"])), "invalid url"),
            (
                ServerConfig::new("prom", "ftp://x", tools(&["q"])),
                "must be http:// or https://",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&[])),
                "tools lists no tool",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&["a.b", "a_b"])),
                "tool \"a_b\" would be named \"prom__a_b\", like another of its tools",
            ),
            (
                ServerConfig::new("prom", "https://x", tools(&[&"x".repeat(MAX_TOOL_NAME_CHARS)])),
                "longer than 64",
            ),
            (
                ServerConfig {
                    connect_timeout: Duration::ZERO,
                    ..ServerConfig::new("prom", "https://x", tools(&["q"]))
                },
                "connect_timeout must be greater than zero",
            ),
            (
                ServerConfig {
                    call_timeout: Duration::ZERO,
                    ..ServerConfig::new("prom", "https://x", tools(&["q"]))
                },
                "call_timeout must be greater than zero",
            ),
        ] {
            let error = config.validate().unwrap_err();
            assert!(error.starts_with("MCP server ") && error.contains(expected), "{error}");
            assert!(error.contains(&config.name), "{error}");
        }
    }

    #[test]
    fn headers_are_checked_and_their_values_never_shown() {
        let secret = "secret-1234";
        let headers = |pairs: &[(&str, &str)]| ServerConfig {
            headers: pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
            ..ServerConfig::new("prom", "https://x", vec!["q".to_string()])
        };
        assert!(
            headers(&[("X-Scope-OrgID", "tenant-a"), ("X-Api-Key", secret)])
                .validate()
                .is_ok()
        );
        // 没有 token 时，Authorization 和其他头部一样。
        assert!(headers(&[("Authorization", "Basic abc")]).validate().is_ok());
        for (config, expected) in [
            (headers(&[("X Api", secret)]), "is not a valid header name"),
            (headers(&[("Content-Type", secret)]), "is set by the transport"),
            (headers(&[("mcp-session-id", secret)]), "is set by the transport"),
            (
                headers(&[("X-Api-Key", &format!("{secret}\nX-Other: 1"))]),
                "has a value that is not a valid header value",
            ),
            (
                ServerConfig {
                    token: Some("token".to_string()),
                    ..headers(&[("authorization", secret)])
                },
                "is set by the token",
            ),
            (
                headers(&[("X-Api-Key", secret), ("x-api-key", secret)]),
                "is given more than once",
            ),
        ] {
            let error = config.validate().unwrap_err();
            assert!(
                error.starts_with("MCP server prom: header ") && error.contains(expected),
                "{error}"
            );
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn errors_show_the_origin_of_the_url_in_its_place() {
        let url = "https://user:pw@Prom.example/mcp?key=s3cret";
        let address = ServerConfig::new("prom", url, vec!["q".to_string()])
            .check()
            .unwrap()
            .address;
        // HTTP 客户端把主机名写成小写。
        let written = "error sending request for url (https://user:pw@prom.example/mcp?key=s3cret)";
        assert_eq!(
            address.hide(written),
            "error sending request for url (https://prom.example)"
        );
        assert_eq!(address.hide(&format!("at {url}")), "at https://prom.example");
    }

    #[test]
    fn long_descriptions_are_cut_and_a_missing_one_is_empty() {
        assert_eq!(description(Some("short")), "short");
        assert_eq!(description(None), "");
        let cut = description(Some(&"界".repeat(MAX_DESCRIPTION_BYTES)));
        assert!(
            cut.ends_with("界 [description truncated]"),
            "{}",
            &cut[cut.len() - 40..]
        );
        assert!(cut.len() <= MAX_DESCRIPTION_BYTES + " [description truncated]".len());
    }

    #[test]
    fn progress_lines_prefer_the_servers_message() {
        let update = |message: Option<&str>, progress: f64, total: Option<f64>| {
            let token = ProgressToken(rmcp::model::NumberOrString::Number(1));
            let mut update = ProgressNotificationParam::new(token, progress);
            if let Some(total) = total {
                update = update.with_total(total);
            }
            if let Some(message) = message {
                update = update.with_message(message);
            }
            update
        };
        assert_eq!(progress_text(&update(Some("step 1"), 1.0, Some(3.0))), "step 1");
        assert_eq!(progress_text(&update(Some(""), 2.0, Some(3.0))), "progress 2/3");
        assert_eq!(progress_text(&update(None, 2.5, None)), "progress 2.5");
    }
}
