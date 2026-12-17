//! 各个假服务器共用的部分：每条连接读取并回答一个 HTTP/1.1 请求；一个从不应答的监听器；
//! 以及客户端是否关闭了它的 WebSocket，最多等待 [`WAIT`]。

use futures::StreamExt;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::WAIT;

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
/// 按给出的样子写入。
pub fn response(status: &str, headers: &[(&str, String)], body: &str) -> String {
    let extra: String = headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}\r\n"))
        .collect();
    format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n{body}",
        body.len()
    )
}

/// 一个完整的响应，内容为 `body`（类型为 `content_type` 的字节），发送后关闭连接。
pub fn response_bytes(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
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
