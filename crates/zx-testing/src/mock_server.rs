//! 本地的假模型服务器：每条连接一个预先编排的回复，记录每个请求。它构造的回复使用 OpenAI 兼容协议；
//! [`Reply::Sse`] 流出测试给出的事件，例如 Anthropic Messages API 的事件。真实的 HTTP 与 SSE，
//! 不需要网络访问或 API key。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

/// 服务器收到的一个请求。
#[derive(Clone, Debug)]
pub struct Captured {
    /// 请求行与请求头，转为小写。
    pub head: String,
    /// JSON 请求体；请求体为空时为 `Null`。
    pub body: Value,
}

impl Captured {
    /// 请求中的消息，按顺序排列。
    fn messages(&self) -> &[Value] {
        self.body["messages"].as_array().map_or(&[], Vec::as_slice)
    }

    /// 用户消息的文本，按顺序排列。
    pub fn user_texts(&self) -> Vec<String> {
        self.messages()
            .iter()
            .filter(|message| message["role"] == "user")
            .map(|message| message["content"].as_str().unwrap().to_string())
            .collect()
    }

    /// 开头的 system 消息的文本。
    pub fn system_text(&self) -> String {
        self.messages()[0]["content"].as_str().unwrap().to_string()
    }

    /// 工具结果消息，按顺序排列。
    pub fn tool_results(&self) -> Vec<Value> {
        self.messages()
            .iter()
            .filter(|message| message["role"] == "tool")
            .cloned()
            .collect()
    }

    /// 工具结果消息的文本，按顺序排列。
    pub fn tool_result_texts(&self) -> Vec<String> {
        self.tool_results()
            .iter()
            .map(|message| message["content"].as_str().unwrap().to_string())
            .collect()
    }
}

/// 对一个请求预先编排的回答。
pub enum Reply {
    /// 流出这些分块，然后发送 `[DONE]`。
    Sse(Vec<Value>),
    /// 根据请求体构造回复，例如读取新生成的输出 ID；构造出的回复是另一种。
    Dynamic(fn(&Value) -> Reply),
    /// 流出这些分块，然后保持连接打开，不再发送任何内容。
    Stall(Vec<Value>),
    /// 先发送部分输出，等测试打开关口后才结束。
    Gate {
        /// 部分输出：立即发送的分块。
        chunks: Vec<Value>,
        /// 回答可以结束时由测试通知。
        release: Arc<Notify>,
    },
    /// 以 HTTP 错误状态与 JSON 响应体作答。
    Status(u16, &'static str),
    /// 一个完整的 HTTP 响应，用于自定义响应头以及无效或超大的载荷。
    Raw(String),
}

impl Reply {
    /// HTTP 错误 `status`，带 JSON `body`，前面是 `headers`，其中每行以 `\r\n` 结尾，例如
    /// `retry-after: 2\r\n`。
    pub fn error(status: u16, headers: &str, body: &str) -> Self {
        Reply::Raw(error_response(status, headers, body))
    }

    /// 一个正常结束的普通回答。
    pub fn text(text: &str) -> Self {
        Reply::Sse(vec![
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]}),
            usage(),
        ])
    }

    /// 请求一次运行 `command` 的 `bash` 调用。
    pub fn bash(id: &str, command: &str) -> Self {
        Self::tool_call(id, "bash", &json!({"command": command}))
    }

    /// 请求以 `arguments` 调用一次工具 `name`。
    pub fn tool_call(id: &str, name: &str, arguments: &Value) -> Self {
        let call = json!({"index": 0, "id": id, "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()}});
        Reply::Sse(vec![
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"}]}),
            usage(),
        ])
    }

    /// 停在输出 token 上限、被截断的回答。
    pub fn truncated(text: &str) -> Self {
        Reply::Sse(vec![
            json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "length"}]}),
            usage(),
        ])
    }
}

fn usage() -> Value {
    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}})
}

/// 流出的 `text`，不结束回答，用于 [`Reply::Stall`] 与 [`Reply::Gate`]。
pub fn text_chunk(text: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]})
}

/// 运行中的假服务器。编排好的回复用完后就不再应答。
pub struct MockServer {
    /// 作为 `base_url` 传入的基础 URL，以 `/v1` 结尾。
    pub base_url: String,
    requests: Arc<Mutex<Vec<Captured>>>,
    received: Arc<Notify>,
}

impl MockServer {
    /// 开始提供 `replies`，每条连接按顺序用一个。
    pub async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::new(Notify::new());
        let (log, notify) = (requests.clone(), received.clone());
        tokio::spawn(async move {
            for reply in replies {
                let (stream, _) = listener.accept().await.unwrap();
                // 每条连接一个任务，这样停住的回复不会阻塞下一个。
                tokio::spawn(answer(stream, reply, log.clone(), notify.clone()));
            }
        });
        Self {
            base_url,
            requests,
            received,
        }
    }

    /// 到目前为止收到的请求，按顺序排列。
    pub fn requests(&self) -> Vec<Captured> {
        self.requests.lock().unwrap().clone()
    }

    /// 等到至少收到 `count` 个请求；在 [`WAIT`](crate::WAIT) 内没有收到时 panic，
    /// 并列出已收到的请求。
    pub async fn wait_for_requests(&self, count: usize) {
        let arrived = async {
            loop {
                let notified = self.received.notified();
                if self.requests.lock().unwrap().len() >= count {
                    return;
                }
                notified.await;
            }
        };
        if tokio::time::timeout(crate::WAIT, arrived).await.is_err() {
            panic!(
                "the mock model service got {} of {count} requests within {:?}",
                self.requests.lock().unwrap().len(),
                crate::WAIT
            );
        }
    }
}

async fn answer(mut stream: TcpStream, reply: Reply, log: Arc<Mutex<Vec<Captured>>>, received: Arc<Notify>) {
    // 客户端没有发送任何内容就关闭了，没有什么要回答。
    let Some(request) = read_request(&mut stream).await else {
        return;
    };
    let reply = match reply {
        Reply::Dynamic(build) => build(&request.body),
        reply => reply,
    };
    log.lock().unwrap().push(request);
    received.notify_one();
    let sse_head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    match reply {
        Reply::Sse(chunks) => {
            let response = format!("{sse_head}{}data: [DONE]\n\n", sse_events(&chunks));
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        Reply::Stall(chunks) => {
            let response = format!("{sse_head}{}", sse_events(&chunks));
            stream.write_all(response.as_bytes()).await.unwrap();
            // 保持连接打开；客户端会先放弃。
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        Reply::Gate { chunks, release } => {
            let response = format!("{sse_head}{}", sse_events(&chunks));
            stream.write_all(response.as_bytes()).await.unwrap();
            release.notified().await;
            let finish = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]});
            let response = format!("{}data: [DONE]\n\n", sse_events(&[finish]));
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        Reply::Status(code, body) => {
            stream
                .write_all(error_response(code, "", body).as_bytes())
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
        Reply::Raw(response) => {
            // 上限与取消的测试会有意提前关闭连接。
            let _ = stream.write_all(response.as_bytes()).await;
        }
        Reply::Dynamic(_) => panic!("a dynamic reply built another dynamic reply"),
    }
}

fn sse_events(chunks: &[Value]) -> String {
    chunks.iter().map(|chunk| format!("data: {chunk}\n\n")).collect()
}

/// 一个 HTTP 错误响应：先是 `status`，再是 `headers`（每行以 `\r\n` 结尾），然后是 JSON `body`，
/// 发送后关闭连接。
fn error_response(status: u16, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{headers}connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// 假服务器记录下的一个请求：客户端先关闭了连接时为 `None`。
async fn read_request(stream: &mut TcpStream) -> Option<Captured> {
    let request = crate::http::read_request(stream).await?;
    let body = request.json();
    Some(Captured {
        head: request.head_text().to_lowercase(),
        body,
    })
}
