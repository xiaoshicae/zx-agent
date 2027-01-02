//! 假的 Slack：Slack 通道调用的 Web API 方法、它保存的文件的私有 URL、文件上传的地址，
//! 以及由测试逐帧驱动的 Socket Mode 连接。

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::SinkExt;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::http::{Log, Request, Script, Sockets, closed_by_client, next_message, response, serve};

/// 假服务器保存文件的位置，与 Slack 私有 URL 中的写法一致。
const FILES: &str = "/files-pri/T1-F1/";
/// 文件上传的地址（`files.getUploadURLExternal` 给出的那个），以及它分配给文件的 ID。
const UPLOADS: &str = "/upload/v1/";
const UPLOADED_FILE_ID: &str = "F1";

/// 假服务器对其提供文件的机器人 token，即 Slack 测试使用的那个。
pub const BOT_TOKEN: &str = "xoxb-test";

/// 一次 Web API 调用、一次获取保存的文件，或一次上传。
#[derive(Clone, Debug)]
pub struct ApiCall {
    /// Web API 方法，例如 `chat.postMessage`，或获取、上传的文件路径，例如
    /// `/files-pri/T1-F1/shot.png` 或 `/upload/v1/F1`。
    pub method: String,
    /// `Authorization` 请求头；没有时为空。
    pub authorization: String,
    /// 查询中的参数，已解码，按顺序排列。
    pub args: Vec<(String, String)>,
    /// JSON 请求体；请求体为空或不是 JSON 时为 `Null`。
    pub body: Value,
    /// 发送时的原始请求体，例如上传的字节。
    pub bytes: Vec<u8>,
}

impl ApiCall {
    /// 查询参数 `name`。
    pub fn arg(&self, name: &str) -> Option<&str> {
        self.args
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 对某个方法的一次调用预先编排的回答。
#[derive(Clone, Debug)]
pub enum Answer {
    /// 状态 200 的 `{"ok": false, "error": ...}`，与 Slack 回答方法错误的方式一样。
    Error(&'static str),
    /// 状态 429，带这个 `Retry-After`。
    RateLimited {
        /// `Retry-After` 响应头，单位秒。
        retry_after_secs: u64,
    },
    /// 状态 200，带这个响应体，用于正常回答覆盖不到的情况。
    Json(Value),
}

/// 运行中的假 Slack：它的 Web API 与 Socket Mode 端点，都在本地端口上。
pub struct FakeSlack {
    /// 作为通道的 Web API 基址传入。
    pub api_base: String,
    state: Arc<State>,
    sockets: Sockets,
}

#[derive(Default)]
struct State {
    /// `apps.connections.open` 给出的 Socket Mode 端点。
    socket_url: String,
    calls: Log<ApiCall>,
    script: Script<Answer>,
    /// 已发出的消息数，时间戳由它得出。
    posted: AtomicU64,
    /// 保存的文件，按路径存放：它们的类型与字节。
    files: Mutex<HashMap<String, (String, Vec<u8>)>>,
}

impl FakeSlack {
    /// 启动 Web API，以及 `apps.connections.open` 给出的 Socket Mode 端点。
    pub async fn start() -> Self {
        let (address, sockets) = Sockets::listen().await;
        let state = Arc::new(State {
            socket_url: format!("ws://{address}/link"),
            ..State::default()
        });
        let serving = state.clone();
        let address = serve(move |request| serving.answer(&request)).await;
        Self {
            api_base: format!("http://{address}/api"),
            state,
            sockets,
        }
    }

    /// 保存一个名为 `name`、类型为 `content_type`、内容为 `bytes` 的文件，返回它的私有 URL；该 URL
    /// 只对机器人 token 作答。
    pub fn file(&self, name: &str, content_type: &str, bytes: Vec<u8>) -> String {
        let path = format!("{FILES}{name}");
        let url = format!("{}{path}", self.api_base.trim_end_matches("/api"));
        let file = (content_type.to_string(), bytes);
        self.state.files.lock().unwrap().insert(path, file);
        url
    }

    /// 对 `method` 接下来的调用依次这样回答，之后再正常回答。
    pub fn script(&self, method: &str, answers: Vec<Answer>) {
        self.state.script.add(method, answers);
    }

    /// 下一条 Socket Mode 连接。
    pub async fn socket(&mut self) -> Socket {
        Socket {
            stream: self.sockets.next().await,
        }
    }

    /// 到目前为止对 `method` 的调用，按顺序排列。
    pub fn calls(&self, method: &str) -> Vec<ApiCall> {
        self.state.calls.matching(|call| call.method == method)
    }

    /// 等到 `method` 被调用至少 `count` 次，返回这些调用。
    pub async fn wait_for(&self, method: &str, count: usize) -> Vec<ApiCall> {
        self.state
            .calls
            .wait_for(method, count, |call| call.method == method)
            .await
    }
}

/// 服务端看到的一条 Socket Mode 连接。
pub struct Socket {
    stream: WebSocketStream<TcpStream>,
}

impl Socket {
    /// 把 `frame` 作为一条文本消息发给客户端。
    pub async fn send(&mut self, frame: Value) {
        self.stream.send(Message::text(frame.to_string())).await.unwrap();
    }

    /// 客户端发来的下一个文本帧，解析为 JSON。跳过控制帧。
    pub async fn receive(&mut self) -> Value {
        match next_message(&mut self.stream).await {
            Message::Text(text) => serde_json::from_str(&text).unwrap(),
            other => panic!("expected a text frame, got {other:?}"),
        }
    }

    /// 等待并返回客户端是否关闭了连接。
    pub async fn closed_by_client(&mut self) -> bool {
        closed_by_client(&mut self.stream).await
    }
}

impl State {
    fn answer(&self, request: &Request) -> Vec<u8> {
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        let is_file = path.starts_with(FILES) || path.starts_with(UPLOADS);
        let call = ApiCall {
            method: path.trim_start_matches("/api/").to_string(),
            authorization: request.header("authorization").unwrap_or_default().to_string(),
            args: query_args(query),
            body: if is_file { Value::Null } else { request.json() },
            bytes: request.body.clone(),
        };
        let answer = match self.script.next(&call.method) {
            Some(Answer::RateLimited { retry_after_secs }) => {
                let retry_after = [("retry-after", &*retry_after_secs.to_string())];
                response("429 Too Many Requests", &retry_after, "")
            }
            Some(Answer::Error(error)) => response("200 OK", &[], json!({"ok": false, "error": error}).to_string()),
            Some(Answer::Json(body)) => response("200 OK", &[], body.to_string()),
            None if path.starts_with(FILES) => self.file(path, &call.authorization),
            // 与 Slack 对上传的回答一样："OK - <bytes>"。
            None if path.starts_with(UPLOADS) => {
                let text = format!("OK - {}", call.bytes.len());
                response("200 OK", &[("content-type", "text/plain")], text)
            }
            None => {
                let host = request.header("host").unwrap();
                let upload_url = format!("http://{host}{UPLOADS}{UPLOADED_FILE_ID}");
                response("200 OK", &[], self.normal(&call, &upload_url).to_string())
            }
        };
        self.calls.push(call);
        answer
    }

    /// 保存在 `path` 的文件，提供给 [`BOT_TOKEN`]；对其他 token，像 Slack 那样返回登录页面。
    fn file(&self, path: &str, authorization: &str) -> Vec<u8> {
        if authorization != format!("Bearer {BOT_TOKEN}") {
            let page = [("content-type", "text/html; charset=utf-8")];
            return response("200 OK", &page, "<html>sign in</html>");
        }
        match self.files.lock().unwrap().get(path) {
            Some((content_type, bytes)) => response("200 OK", &[("content-type", content_type)], bytes),
            None => response("404 Not Found", &[("content-type", "text/plain")], "not found"),
        }
    }

    /// 调用成功时 Slack 的回答：`files.getUploadURLExternal` 给出 `upload_url`。
    fn normal(&self, call: &ApiCall, upload_url: &str) -> Value {
        match call.method.as_str() {
            "files.getUploadURLExternal" => {
                json!({"ok": true, "upload_url": upload_url, "file_id": UPLOADED_FILE_ID})
            }
            "files.completeUploadExternal" => json!({"ok": true, "files": call.body["files"]}),
            "apps.connections.open" => json!({"ok": true, "url": self.socket_url}),
            "auth.test" => json!({"ok": true, "user_id": "UBOT", "bot_id": "BBOT", "user": "zx-agent"}),
            "chat.postMessage" => {
                let count = self.posted.fetch_add(1, Ordering::SeqCst) + 1;
                json!({"ok": true, "channel": call.body["channel"], "ts": format!("1700000000.{count:06}")})
            }
            "chat.update" | "chat.delete" => {
                json!({"ok": true, "channel": call.body["channel"], "ts": call.body["ts"]})
            }
            "conversations.replies" | "conversations.history" => json!({"ok": true, "messages": []}),
            "users.info" => json!({"ok": true, "user": {"id": call.arg("user"), "profile": {"display_name": ""}}}),
            "reactions.add" => json!({"ok": true}),
            other => json!({"ok": false, "error": format!("unknown_method {other}")}),
        }
    }
}

/// 把 `a=1&b=x%20y` 拆成键值对，解码 `+` 与 `%XX`。
fn query_args(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode(key), decode(value))
        })
        .collect()
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 2;
            }
            byte => out.push(byte),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap()
}
