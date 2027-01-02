//! 各个假服务器共用的部分：每条连接读取并回答一个 HTTP/1.1 请求（`serve`），或在同一条连接上回答每个请求
//! （`kept_alive`）；收到的调用（`Log`）
//! 与预先编排的回答（`Script`）；接受 WebSocket 连接（`Sockets`）并读它的帧；一个从不应答的监听器。
//! 所有等待都最多 `WAIT`。

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::WAIT;

/// 假服务器收到的调用，按到达顺序。
pub(crate) struct Log<T> {
    calls: Mutex<Vec<T>>,
    arrived: Notify,
}

impl<T> Default for Log<T> {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            arrived: Notify::new(),
        }
    }
}

impl<T: Clone> Log<T> {
    pub(crate) fn push(&self, call: T) {
        self.calls.lock().unwrap().push(call);
        self.arrived.notify_waiters();
    }

    /// 到目前为止符合 `wanted` 的调用。
    pub(crate) fn matching(&self, wanted: impl Fn(&T) -> bool) -> Vec<T> {
        let calls = self.calls.lock().unwrap();
        calls.iter().filter(|call| wanted(call)).cloned().collect()
    }

    /// 等到至少有 `count` 个符合 `wanted` 的调用，返回它们；`what` 是超时的消息里对它们的称呼。
    pub(crate) async fn wait_for(&self, what: &str, count: usize, wanted: impl Fn(&T) -> bool) -> Vec<T> {
        let arrived = async {
            loop {
                let next = self.arrived.notified();
                let calls = self.matching(&wanted);
                if calls.len() >= count {
                    return calls;
                }
                next.await;
            }
        };
        match tokio::time::timeout(WAIT, arrived).await {
            Ok(calls) => calls,
            Err(_) => panic!(
                "{} of {count} {what} arrived within {WAIT:?}",
                self.matching(&wanted).len()
            ),
        }
    }
}

/// 预先编排的回答：每个键（一个方法、一条路由、一个工具）一队，取完后由假服务器正常回答。
pub(crate) struct Script<A>(Mutex<HashMap<String, VecDeque<A>>>);

impl<A> Default for Script<A> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<A> Script<A> {
    pub(crate) fn add(&self, key: &str, answers: Vec<A>) {
        self.0
            .lock()
            .unwrap()
            .entry(key.to_string())
            .or_default()
            .extend(answers);
    }

    pub(crate) fn next(&self, key: &str) -> Option<A> {
        self.0.lock().unwrap().get_mut(key)?.pop_front()
    }
}

/// 在本地端口上，以 `answer` 给出的字节回答每个请求，然后关闭连接，直到测试的运行时结束；返回监听的地址。
pub async fn serve(answer: impl Fn(Request) -> Vec<u8> + Send + Sync + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let answer = answer.clone();
            tokio::spawn(async move {
                if let Some(request) = read_request(&mut stream).await {
                    // 客户端可能已经不等回答了，例如被停止的程序。
                    stream.write_all(&answer(request)).await.ok();
                    stream.shutdown().await.ok();
                }
            });
        }
    });
    address
}

/// 像真实的模型服务那样保持连接的服务器：每个请求都以流 `events` 回答，响应体的结尾晚几毫秒才到，之后在同一条连接上等
/// 下一个请求。返回监听的地址，以及到目前为止接受的连接数。
pub async fn kept_alive(events: String) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let connections = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
            let answer = format!("{head}{:x}\r\n{events}\r\n", events.len());
            tokio::spawn(async move {
                while read_request(&mut stream).await.is_some() {
                    stream.write_all(answer.as_bytes()).await.ok();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    stream.write_all(b"0\r\n\r\n").await.ok();
                }
            });
        }
    });
    (address, connections)
}

/// 本地端口上接受的 WebSocket 连接，按到达顺序。
pub(crate) struct Sockets(mpsc::UnboundedReceiver<WebSocketStream<TcpStream>>);

impl Sockets {
    /// 开始监听；返回监听的地址与各连接。
    pub(crate) async fn listen() -> (SocketAddr, Self) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (accepted, sockets) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let stream = tokio_tungstenite::accept_async(stream).await.unwrap();
                if accepted.send(stream).is_err() {
                    return;
                }
            }
        });
        (address, Self(sockets))
    }

    /// 下一条连接。
    pub(crate) async fn next(&mut self) -> WebSocketStream<TcpStream> {
        tokio::time::timeout(WAIT, self.0.recv())
            .await
            .expect("the client did not connect in time")
            .expect("the listener is alive")
    }
}

/// 客户端在 `stream` 上发来的下一条消息，跳过控制帧。
pub(crate) async fn next_message(stream: &mut WebSocketStream<TcpStream>) -> Message {
    loop {
        let message = tokio::time::timeout(WAIT, stream.next())
            .await
            .expect("the client sent nothing in time")
            .expect("the connection is open")
            .unwrap();
        if !matches!(message, Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) {
            return message;
        }
    }
}

/// 客户端是否关闭了 WebSocket `stream`，最多等待 [`WAIT`]。
pub(crate) async fn closed_by_client(stream: &mut WebSocketStream<TcpStream>) -> bool {
    loop {
        match tokio::time::timeout(WAIT, stream.next()).await {
            Ok(None | Some(Err(_) | Ok(Message::Close(_)))) => return true,
            Ok(Some(Ok(_))) => {}
            Err(_) => return false,
        }
    }
}

/// 假服务器读到的一个请求。
pub struct Request {
    /// HTTP 方法，例如 `POST`。
    pub method: String,
    /// 路径与查询参数，与请求行中的一样。
    pub path: String,
    headers: Vec<(String, String)>,
    /// 请求体，长度为 `Content-Length` 指明的字节数。
    pub body: Vec<u8>,
}

impl Request {
    /// 请求头 `name` 的值，匹配时不区分大小写。
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// 请求头，以发送时的名字与值表示，按发送顺序排列。
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// 请求行与各请求头，每行一个，保持发送时的样子。
    pub fn head_text(&self) -> String {
        let mut text = format!("{} {}\n", self.method, self.path);
        for (name, value) in &self.headers {
            text.push_str(&format!("{name}: {value}\n"));
        }
        text
    }

    /// 解析为 JSON 的请求体；为空时为 `Null`。
    pub fn json(&self) -> serde_json::Value {
        if self.body.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&self.body).unwrap()
        }
    }
}

/// 读取一个请求；客户端先关闭了连接时返回 `None`。
pub async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..header_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let method = request_line.next()?.to_string();
    let path = request_line.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            Some((key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    let length: usize = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| value.parse().unwrap());
    while data.len() < header_end + length {
        let n = stream.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
    }
    Some(Request {
        method,
        path,
        headers,
        body: data[header_end..header_end + length].to_vec(),
    })
}

/// 一个完整的响应，发送后关闭连接。`status` 是状态码与原因短语，例如 `"200 OK"`；`headers`
/// 没有给出 `content-type` 时，内容按 JSON 标明。
pub fn response(status: &str, headers: &[(&str, &str)], body: impl AsRef<[u8]>) -> Vec<u8> {
    let body = body.as_ref();
    let json = ("content-type", "application/json; charset=utf-8");
    let typed = headers.iter().any(|(name, _)| *name == json.0);
    let mut head = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in (!typed).then_some(&json).into_iter().chain(headers) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    [head.as_bytes(), b"\r\n", body].concat()
}

/// 一个接受连接却从不应答的监听器，用于不会结束的请求或握手：返回它的地址，以及一个接收端，
/// 每接受一条连接就通知它。
pub async fn silent_listener() -> (String, mpsc::UnboundedReceiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (accepted, connections) = mpsc::unbounded_channel();
    // 随测试的运行时一起结束；在那之前，连接一直开着、无人应答。
    tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
            // 测试可能已经不再等待连接了。
            accepted.send(()).ok();
        }
    });
    (address, connections)
}
