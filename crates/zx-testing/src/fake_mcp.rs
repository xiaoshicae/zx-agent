//! 基于 Streamable HTTP 的假 MCP 服务器，按规范编写而不是用 rmcp 实现，这样客户端是对照协议检查，
//! 而不是对照它自己。它讲 2026-07-28 协议（`server/discover`，没有会话）或 2025-11-25
//! 协议（`initialize` 与 `Mcp-Session-Id`）。它每页列出一个工具，所以客户端必须跟随 `nextCursor`。
//! 它可以重启（丢失会话），也可以停机一段时间。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::http::{Log, Script, read_request, response};

/// 2025-11-25 服务器最先分配的会话；每次重启后分配下一个，即 `session-2`，依此类推。
pub const SESSION: &str = "session-1";

/// 服务器讲哪个版本的协议。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Era {
    /// 2026-07-28：`server/discover`，每个请求各自独立。
    Modern,
    /// 2025-11-25：`initialize` 握手与会话。
    Legacy,
}

/// 工具的下一次调用如何回答。没有设置时，调用以文本返回它的参数。
#[derive(Clone, Debug)]
pub enum Reply {
    /// `tools/call` 结果的字段，例如 `{"content": [...], "isError": true}`。
    Result(Value),
    /// 一个 JSON-RPC 错误，以错误码与消息表示。
    Error(i64, String),
    /// 不回答：请求一直开着，直到客户端关闭它。
    Hang,
    /// 每隔 `every` 流出一条进度通知，最后给出 `tools/call` 结果，就像服务器在请求的 SSE
    /// 响应上所做的那样。每一步是通知的 `progress`、`total` 与 `message` 字段；token
    /// 是请求带来的那个。
    Progress {
        /// 各条通知的字段，按顺序排列。
        steps: Vec<Value>,
        /// 每条通知之前以及结果之前的等待时间。
        every: Duration,
        /// `tools/call` 结果的字段，与 [`Reply::Result`] 给出的一样。
        result: Value,
    },
}

/// 服务器收到的一个请求。
#[derive(Clone, Debug)]
pub struct Received {
    /// `POST`、`GET` 或 `DELETE`。
    pub http_method: String,
    /// JSON-RPC 方法；`GET` 与 `DELETE` 时为空。
    pub method: String,
    /// JSON-RPC 参数；没有时为 `Null`。
    pub params: Value,
    /// `Authorization` 请求头。
    pub authorization: Option<String>,
    /// `MCP-Protocol-Version` 请求头。
    pub protocol_version: Option<String>,
    /// `Mcp-Session-Id` 请求头。
    pub session: Option<String>,
    /// 请求头，按小写名字存放，保持收到的顺序。
    pub headers: Vec<(String, String)>,
}

/// `tools/list` 描述的一个工具，带一个字符串参数 `q`。
pub fn tool(name: &str, description: &str) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
    })
}

struct State {
    era: Era,
    tools: Vec<Value>,
    received: Log<Received>,
    replies: Script<Reply>,
    /// 没有得到回答、被客户端以关闭连接的方式放弃的调用。
    abandoned: Log<()>,
    /// 服务器重启的次数：它的会话是 `session-<restarts + 1>`。
    restarts: AtomicUsize,
    /// 是否不作回答就关闭连接。
    down: AtomicBool,
}

impl State {
    /// 2025-11-25 服务器当前分配并接受的会话。
    fn session(&self) -> String {
        format!("session-{}", self.restarts.load(Ordering::SeqCst) + 1)
    }
}

/// 运行在本地端口上的假 MCP 服务器。
pub struct FakeMcp {
    /// MCP 端点。
    pub url: String,
    state: Arc<State>,
}

impl FakeMcp {
    /// 启动一个讲 `era` 协议、列出 `tools`（每页一个）的服务器。
    pub async fn start(era: Era, tools: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let state = Arc::new(State {
            era,
            tools,
            received: Log::default(),
            replies: Script::default(),
            abandoned: Log::default(),
            restarts: AtomicUsize::new(0),
            down: AtomicBool::new(false),
        });
        let serving = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, serving.clone()));
            }
        });
        Self { url, state }
    }

    /// 对 `tool` 接下来的调用依次这样回答，之后再正常回答。
    pub fn reply(&self, tool: &str, replies: Vec<Reply>) {
        self.state.replies.add(tool, replies);
    }

    /// 丢失会话，就像把会话存在内存里的服务器重启时那样：带着旧会话的请求得到 404 Not Found，下一次
    /// `initialize` 开始新会话。
    pub fn restart(&self) {
        self.state.restarts.fetch_add(1, Ordering::SeqCst);
    }

    /// 像停机的服务器那样，不作回答就关闭每条连接，直到 [`come_back`](Self::come_back)。
    /// 期间不记录请求。
    pub fn go_down(&self) {
        self.state.down.store(true, Ordering::SeqCst);
    }

    /// 在 [`go_down`](Self::go_down) 之后恢复应答。
    pub fn come_back(&self) {
        self.state.down.store(false, Ordering::SeqCst);
    }

    /// 到目前为止收到的每个请求，按顺序排列。
    pub fn received(&self) -> Vec<Received> {
        self.state.received.matching(|_| true)
    }

    /// JSON-RPC 方法为 `method` 的请求。
    pub fn requests(&self, method: &str) -> Vec<Received> {
        self.state.received.matching(|request| request.method == method)
    }

    /// 等到 `method` 被请求至少 `count` 次。
    pub async fn wait_for(&self, method: &str, count: usize) -> Vec<Received> {
        let received = &self.state.received;
        received
            .wait_for(method, count, |request| request.method == method)
            .await
    }

    /// 等到客户端关闭了 `count` 个没有回答的调用。
    pub async fn wait_abandoned(&self, count: usize) {
        self.state.abandoned.wait_for("abandoned calls", count, |()| true).await;
    }
}

async fn serve(mut stream: TcpStream, state: Arc<State>) {
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    if state.down.load(Ordering::SeqCst) {
        // 丢弃流就会不作回答地关闭连接。
        return;
    }
    let body = request.json();
    let session = request.header("mcp-session-id").map(String::from);
    state.received.push(Received {
        http_method: request.method.clone(),
        method: body["method"].as_str().unwrap_or_default().to_string(),
        params: body["params"].clone(),
        authorization: request.header("authorization").map(String::from),
        protocol_version: request.header("mcp-protocol-version").map(String::from),
        session: session.clone(),
        headers: request
            .headers()
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
            .collect(),
    });
    // 服务器已经没有的会话："the server MUST respond to requests containing that session ID with
    // HTTP 404 Not Found"（Streamable HTTP，会话管理）。
    let lost = session.is_some_and(|session| session != state.session());
    let answer = match request.method.as_str() {
        // 不提供服务器发起的流：规范允许服务器拒绝。
        "GET" => Some(Answer::Whole(response("405 Method Not Allowed", &[], ""))),
        "DELETE" => Some(Answer::Whole(response("200 OK", &[], ""))),
        _ if lost => Some(Answer::Whole(response("404 Not Found", &[], ""))),
        _ => answer(&state, &body),
    };
    match answer {
        Some(Answer::Whole(response)) => {
            stream.write_all(&response).await.ok();
            stream.shutdown().await.ok();
        }
        Some(Answer::Events { events, every }) => {
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n";
            stream.write_all(head.as_bytes()).await.ok();
            for event in events {
                tokio::time::sleep(every).await;
                if stream.write_all(event.as_bytes()).await.is_err() {
                    // 客户端放弃了这次调用。
                    state.abandoned.push(());
                    return;
                }
                stream.flush().await.ok();
            }
            stream.shutdown().await.ok();
        }
        None => {
            // 扣住调用，直到客户端关闭连接。
            let mut buf = [0u8; 256];
            while let Ok(n) = stream.read(&mut buf).await {
                if n == 0 {
                    break;
                }
            }
            state.abandoned.push(());
        }
    }
}

/// 服务器如何处理一个请求。
enum Answer {
    /// 一个 HTTP 响应。
    Whole(Vec<u8>),
    /// `text/event-stream` 响应：每隔 `every` 发一个事件，然后关闭连接。
    Events { events: Vec<String>, every: Duration },
}

/// 承载一条 JSON-RPC 消息的 SSE 事件。
fn event(message: &Value) -> String {
    format!("event: message\ndata: {message}\n\n")
}

/// 对一条 JSON-RPC 消息的 HTTP 响应；`None` 表示不回答这个请求。
#[expect(
    clippy::too_many_lines,
    reason = "the fake server's whole protocol, one arm per method"
)]
fn answer(state: &State, body: &Value) -> Option<Answer> {
    let method = body["method"].as_str().unwrap_or_default();
    let id = &body["id"];
    if id.is_null() {
        // 通知，例如 `notifications/initialized` 与 `notifications/cancelled`。
        return Some(Answer::Whole(response("202 Accepted", &[], "")));
    }
    let modern = state.era == Era::Modern;
    let whole = |member: &str, value: Value| {
        let mut message = json!({"jsonrpc": "2.0", "id": id});
        message[member] = value;
        let session = state.session();
        let headers = [("mcp-session-id", session.as_str())];
        let headers: &[_] = if method == "initialize" { &headers } else { &[] };
        Some(Answer::Whole(response("200 OK", headers, message.to_string())))
    };
    // 现代协议的每个结果都带这个字段。
    let complete = |mut result: Value| {
        if modern {
            result["resultType"] = json!("complete");
        }
        result
    };
    match (method, modern) {
        // 2025-11-25 服务器没有这个方法，而且要求先建立会话。
        ("server/discover", false) => {
            let refused = "Bad Request: no valid session ID";
            Some(Answer::Whole(response("400 Bad Request", &[], refused)))
        }
        ("server/discover", true) => whole(
            "result",
            complete(json!({
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "1"}},
            })),
        ),
        ("initialize", false) => whole(
            "result",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "fake", "version": "1"},
            }),
        ),
        ("tools/list", _) => {
            let index: usize = body["params"]["cursor"]
                .as_str()
                .map_or(0, |cursor| cursor.parse().unwrap());
            let mut result = json!({"tools": state.tools.get(index).into_iter().collect::<Vec<_>>()});
            if index + 1 < state.tools.len() {
                result["nextCursor"] = json!((index + 1).to_string());
            }
            if modern {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("private");
            }
            whole("result", complete(result))
        }
        ("tools/call", _) => {
            let name = body["params"]["name"].as_str().unwrap_or_default();
            match state.replies.next(name) {
                Some(Reply::Hang) => None,
                Some(Reply::Error(code, message)) => whole("error", json!({"code": code, "message": message})),
                Some(Reply::Result(fields)) => whole("result", complete(fields)),
                Some(Reply::Progress { steps, every, result }) => {
                    let token = &body["params"]["_meta"]["progressToken"];
                    let notice = |mut params: Value| {
                        params["progressToken"] = token.clone();
                        event(&json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": params}))
                    };
                    let mut events: Vec<String> = steps.into_iter().map(notice).collect();
                    events.push(event(&json!({"jsonrpc": "2.0", "id": id, "result": complete(result)})));
                    Some(Answer::Events { events, every })
                }
                None => {
                    let text = format!("{name}: {}", body["params"]["arguments"]);
                    whole("result", complete(json!({"content": [{"type": "text", "text": text}]})))
                }
            }
        }
        _ => whole(
            "error",
            json!({"code": -32601, "message": format!("method not found: {method}")}),
        ),
    }
}
