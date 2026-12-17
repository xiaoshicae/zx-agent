//! 假的飞书开放平台：token、长连接端点、消息与机器人 API、消息里的图片，
//! 以及由测试逐帧驱动的长连接。这里的帧编码独立于通道自己的编解码器，
//! 这样两边犯同样的错误也不会被漏掉。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::WAIT;
use crate::http::{read_request, response, response_bytes};

/// 一次 API 调用。
#[derive(Clone, Debug)]
pub struct Call {
    /// 哪个 API：token、endpoint、create、reply、edit、patch、resource、get（一条消息）、
    /// list（一个聊天或话题的消息）、bot（机器人的信息）或 upload（文件消息用的文件）。
    pub route: &'static str,
    /// 路径与查询参数。
    pub path: String,
    /// `Authorization` 请求头；没有时为空。
    pub authorization: String,
    /// `Locale` 请求头。
    pub locale: Option<String>,
    /// `Content-Type` 请求头。
    pub content_type: Option<String>,
    /// JSON 请求体；请求体为空或不是 JSON 时为 `Null`。
    pub body: Value,
    /// 发送时的原始请求体，例如上传的表单。
    pub bytes: Vec<u8>,
}

/// 对某条路由的一次调用预先编排的回答。
#[derive(Clone, Debug)]
pub enum Answer {
    /// 状态 200，带这个响应体。
    Json(Value),
    /// 状态 200，带这个非零的 code。
    Code(i64),
    /// 这个 HTTP 状态，响应体里带这个 code。
    Status(u16, i64),
    /// 状态 429，带网关的 code 与这个重置时间。
    RateLimited {
        /// `x-ogw-ratelimit-reset` 响应头：距离限额重置的秒数。
        reset_secs: u64,
    },
}

/// 运行中的假飞书：它的 API 与长连接，都在本地端口上。
pub struct FakeFeishu {
    /// 作为通道的 API 基址传入。
    pub api_base: String,
    /// 作为通道的 token URL 传入。
    pub token_url: String,
    calls: Arc<Mutex<Vec<Call>>>,
    called: Arc<Notify>,
    scripted: Arc<Mutex<HashMap<&'static str, VecDeque<Answer>>>>,
    /// 消息里的图片，按 key 存放。
    images: Images,
    sockets: mpsc::UnboundedReceiver<Socket>,
}

/// 按 key 存放的图片。
type Images = Arc<Mutex<HashMap<String, Vec<u8>>>>;

impl FakeFeishu {
    /// 启动，下发的连接设置里使用这个 ping 间隔。
    pub async fn start(ping_secs: u64) -> Self {
        let api = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!(
            "ws://{}/ws?device_id=d1&service_id=33",
            socket_listener.local_addr().unwrap()
        );
        let api_base = format!("http://{}", api.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let called = Arc::new(Notify::new());
        let scripted: Arc<Mutex<HashMap<&'static str, VecDeque<Answer>>>> = Arc::default();
        let images = Images::default();
        let (log, notify, script, kept) = (calls.clone(), called.clone(), scripted.clone(), images.clone());
        tokio::spawn(async move {
            let posted = Arc::new(Mutex::new(0u64));
            loop {
                let (stream, _) = api.accept().await.unwrap();
                let fake = Answering {
                    settings: Settings {
                        address: address.clone(),
                        ping_secs,
                    },
                    log: log.clone(),
                    called: notify.clone(),
                    scripted: script.clone(),
                    posted: posted.clone(),
                    images: kept.clone(),
                };
                tokio::spawn(fake.answer(stream));
            }
        });
        let (sockets_to, sockets) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let (stream, _) = socket_listener.accept().await.unwrap();
                let stream = tokio_tungstenite::accept_async(stream).await.unwrap();
                if sockets_to.send(Socket { stream }).is_err() {
                    return;
                }
            }
        });
        Self {
            token_url: format!("{api_base}/oauth/v3/token"),
            api_base,
            calls,
            called,
            scripted,
            images,
            sockets,
        }
    }

    /// 以 `bytes` 保存图片 `key`，消息资源 API 对任何消息都返回它。
    pub fn image(&self, key: &str, bytes: Vec<u8>) {
        self.images.lock().unwrap().insert(key.to_string(), bytes);
    }

    /// 对 `route` 接下来的调用依次这样回答，之后再正常回答。
    pub fn script(&self, route: &'static str, answers: Vec<Answer>) {
        self.scripted.lock().unwrap().entry(route).or_default().extend(answers);
    }

    /// 下一条长连接。
    pub async fn socket(&mut self) -> Socket {
        tokio::time::timeout(WAIT, self.sockets.recv())
            .await
            .expect("the channel did not connect in time")
            .expect("the listener is alive")
    }

    /// 到目前为止对 `route` 的调用，按顺序排列。
    pub fn calls(&self, route: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.route == route)
            .cloned()
            .collect()
    }

    /// 等到 `route` 被调用至少 `count` 次，返回这些调用。
    pub async fn wait_for(&self, route: &str, count: usize) -> Vec<Call> {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.called.notified();
                let calls = self.calls(route);
                if calls.len() >= count {
                    return calls;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{route} was not called {count} times in time"))
    }
}

struct Settings {
    address: String,
    ping_secs: u64,
}

/// 服务端看到的一条长连接。
pub struct Socket {
    stream: WebSocketStream<TcpStream>,
}

impl Socket {
    /// 把 `frame` 编码后发给客户端。
    pub async fn send(&mut self, frame: &TestFrame) {
        self.send_bytes(frame.encode()).await;
    }

    /// 把 `bytes` 原样作为一条二进制消息发送：用于发送不是帧的内容。
    pub async fn send_bytes(&mut self, bytes: Vec<u8>) {
        self.stream.send(Message::binary(bytes)).await.unwrap();
    }

    /// 客户端发来的下一帧。
    pub async fn receive(&mut self) -> TestFrame {
        loop {
            let message = tokio::time::timeout(WAIT, self.stream.next())
                .await
                .expect("the client sent nothing in time")
                .expect("the connection is open")
                .unwrap();
            match message {
                Message::Binary(bytes) => return TestFrame::decode(&bytes),
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
                other => panic!("expected a binary frame, got {other:?}"),
            }
        }
    }

    /// 客户端发来的下一个数据帧，跳过其中的 ping。
    pub async fn receive_data(&mut self) -> TestFrame {
        loop {
            let frame = self.receive().await;
            if frame.method == 1 {
                return frame;
            }
        }
    }

    /// 从服务端关闭连接。
    pub async fn close(mut self) {
        self.stream.close(None).await.ok();
    }

    /// 等待并返回客户端是否关闭了连接。
    pub async fn closed_by_client(&mut self) -> bool {
        crate::http::closed_by_client(&mut self.stream).await
    }
}

/// 测试看到的帧：飞书 Go SDK 中 protobuf 消息 `pbbp2.Frame` 的字段，按其顺序排列。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TestFrame {
    /// `SeqID`。
    pub seq_id: u64,
    /// `LogID`。
    pub log_id: u64,
    /// 帧所属的服务。
    pub service: i32,
    /// 控制帧（ping 或 pong）为 0，数据帧为 1。
    pub method: i32,
    /// 头部，例如 `type` 与 `message_id`，以键值对表示。
    pub headers: Vec<(String, String)>,
    /// 载荷的编码方式。
    pub payload_encoding: String,
    /// 载荷的类型。
    pub payload_type: String,
    /// 载荷，例如事件的 JSON。
    pub payload: Vec<u8>,
    /// `LogIDNew`。
    pub log_id_new: String,
}

impl TestFrame {
    /// 类型为 `event`、承载 `payload` 的数据帧，作为 `sum` 个分片中的第 `seq` 个。
    pub fn event(message_id: &str, sum: usize, seq: usize, payload: &[u8]) -> Self {
        TestFrame {
            seq_id: 7,
            log_id: 8,
            service: 33,
            method: 1,
            headers: vec![
                ("type".into(), "event".into()),
                ("message_id".into(), message_id.into()),
                ("sum".into(), sum.to_string()),
                ("seq".into(), seq.to_string()),
                ("trace_id".into(), "t1".into()),
            ],
            log_id_new: "n1".into(),
            payload: payload.to_vec(),
            ..TestFrame::default()
        }
    }

    /// 第一个名为 `key` 的头部的值。
    pub fn header(&self, key: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    fn encode(&self) -> Vec<u8> {
        fn varint(out: &mut Vec<u8>, mut value: u64) {
            loop {
                let byte = (value & 0x7f) as u8;
                value >>= 7;
                if value == 0 {
                    out.push(byte);
                    return;
                }
                out.push(byte | 0x80);
            }
        }

        fn field(out: &mut Vec<u8>, number: u64, bytes: &[u8]) {
            varint(out, number << 3 | 2);
            varint(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
        }
        let mut out = Vec::new();
        for (number, value) in [
            (1, self.seq_id),
            (2, self.log_id),
            (3, i64::from(self.service).cast_unsigned()),
            (4, i64::from(self.method).cast_unsigned()),
        ] {
            varint(&mut out, number << 3);
            varint(&mut out, value);
        }
        for (key, value) in &self.headers {
            let mut header = Vec::new();
            field(&mut header, 1, key.as_bytes());
            field(&mut header, 2, value.as_bytes());
            field(&mut out, 5, &header);
        }
        field(&mut out, 6, self.payload_encoding.as_bytes());
        field(&mut out, 7, self.payload_type.as_bytes());
        field(&mut out, 8, &self.payload);
        field(&mut out, 9, self.log_id_new.as_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Self {
        fn varint(bytes: &mut &[u8]) -> u64 {
            let mut value = 0;
            let mut shift = 0;
            loop {
                let byte = bytes[0];
                *bytes = &bytes[1..];
                value |= u64::from(byte & 0x7f) << shift;
                if byte & 0x80 == 0 {
                    return value;
                }
                shift += 7;
            }
        }

        fn chunk<'a>(bytes: &mut &'a [u8]) -> &'a [u8] {
            let length = usize::try_from(varint(bytes)).unwrap();
            let (field, rest) = bytes.split_at(length);
            *bytes = rest;
            field
        }
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
        let mut frame = TestFrame::default();
        let mut bytes = bytes;
        while !bytes.is_empty() {
            match varint(&mut bytes) {
                0x08 => frame.seq_id = varint(&mut bytes),
                0x10 => frame.log_id = varint(&mut bytes),
                0x18 => frame.service = i32::try_from(varint(&mut bytes)).unwrap(),
                0x20 => frame.method = i32::try_from(varint(&mut bytes)).unwrap(),
                0x2a => {
                    let mut header = chunk(&mut bytes);
                    let (mut key, mut value) = (String::new(), String::new());
                    while !header.is_empty() {
                        match varint(&mut header) {
                            0x0a => key = text(chunk(&mut header)),
                            0x12 => value = text(chunk(&mut header)),
                            other => panic!("unexpected header field {other:#x}"),
                        }
                    }
                    frame.headers.push((key, value));
                }
                0x32 => frame.payload_encoding = text(chunk(&mut bytes)),
                0x3a => frame.payload_type = text(chunk(&mut bytes)),
                0x42 => frame.payload = chunk(&mut bytes).to_vec(),
                0x4a => frame.log_id_new = text(chunk(&mut bytes)),
                other => panic!("unexpected frame field {other:#x}"),
            }
        }
        frame
    }
}

fn route(method: &str, path: &str) -> &'static str {
    match (method, path) {
        ("POST", "/oauth/v3/token") => "token",
        ("POST", "/callback/ws/endpoint") => "endpoint",
        ("POST", "/open-apis/im/v1/files") => "upload",
        ("POST", path) if path.starts_with("/open-apis/im/v1/messages?") => "create",
        ("POST", path) if path.ends_with("/reply") => "reply",
        ("PUT", _) => "edit",
        ("PATCH", _) => "patch",
        ("GET", path) if path.contains("/resources/") => "resource",
        ("GET", path) if path.starts_with("/open-apis/im/v1/messages?") => "list",
        ("GET", path) if path.starts_with("/open-apis/im/v1/messages/") => "get",
        ("GET", "/open-apis/bot/v3/info") => "bot",
        _ => "unknown",
    }
}

/// 应答一条 API 连接的部分。
struct Answering {
    settings: Settings,
    log: Arc<Mutex<Vec<Call>>>,
    called: Arc<Notify>,
    scripted: Arc<Mutex<HashMap<&'static str, VecDeque<Answer>>>>,
    posted: Arc<Mutex<u64>>,
    images: Images,
}

impl Answering {
    async fn answer(self, mut stream: TcpStream) {
        let Some(request) = read_request(&mut stream).await else {
            return;
        };
        let route = route(&request.method, &request.path);
        let call = Call {
            route,
            path: request.path.clone(),
            authorization: request.header("authorization").unwrap_or_default().to_string(),
            locale: request.header("locale").map(String::from),
            content_type: request.header("content-type").map(String::from),
            body: if route == "upload" { Value::Null } else { request.json() },
            bytes: request.body.clone(),
        };
        let scripted = self
            .scripted
            .lock()
            .unwrap()
            .get_mut(route)
            .and_then(VecDeque::pop_front);
        let reply = match scripted {
            Some(Answer::Json(body)) => response("200 OK", &[], &body.to_string()).into_bytes(),
            Some(Answer::Code(code)) => {
                response("200 OK", &[], &json!({"code": code, "msg": "refused"}).to_string()).into_bytes()
            }
            Some(Answer::Status(status, code)) => response(
                &format!("{status} Refused"),
                &[],
                &json!({"code": code, "msg": "refused", "error_description": "refused"}).to_string(),
            )
            .into_bytes(),
            Some(Answer::RateLimited { reset_secs }) => response(
                "429 Too Many Requests",
                &[("x-ogw-ratelimit-reset", reset_secs.to_string())],
                &json!({"code": 99_991_400, "msg": "request trigger frequency limit"}).to_string(),
            )
            .into_bytes(),
            None if route == "resource" => self.image(&request.path),
            None => response("200 OK", &[], &normal(route, &self.settings, &self.posted).to_string()).into_bytes(),
        };
        self.log.lock().unwrap().push(call);
        self.called.notify_waiters();
        stream.write_all(&reply).await.unwrap();
        stream.shutdown().await.ok();
    }

    /// 资源路径 `…/resources/<key>?type=image` 所指的图片；没有保存这张图片时，像飞书那样返回 JSON
    /// 格式的拒绝。
    fn image(&self, path: &str) -> Vec<u8> {
        let key = path
            .rsplit_once("/resources/")
            .map_or("", |(_, rest)| rest.split('?').next().unwrap_or_default());
        match self.images.lock().unwrap().get(key) {
            Some(bytes) => response_bytes("200 OK", "image/png", bytes),
            None => response(
                "400 Bad Request",
                &[],
                &json!({"code": 234_003, "msg": "File not in msg."}).to_string(),
            )
            .into_bytes(),
        }
    }
}

/// 调用成功时飞书的回答。
fn normal(route: &str, settings: &Settings, posted: &Mutex<u64>) -> Value {
    match route {
        "token" => json!({"code": 0, "access_token": "t-1", "expires_in": 7200, "token_type": "Bearer"}),
        "endpoint" => json!({"code": 0, "msg": "ok", "data": {
            "URL": settings.address,
            "ClientConfig": {"ReconnectCount": -1, "ReconnectInterval": 1, "ReconnectNonce": 0, "PingInterval": settings.ping_secs},
        }}),
        "create" | "reply" => {
            let mut count = posted.lock().unwrap();
            *count += 1;
            json!({"code": 0, "msg": "success", "data": {"message_id": format!("om_out{count}")}})
        }
        "edit" | "patch" => json!({"code": 0, "msg": "success", "data": {}}),
        "upload" => json!({"code": 0, "msg": "success", "data": {"file_key": "file_v2_1"}}),
        // 一条不属于任何人、没有内容的消息，发送于时间的起点。
        "get" => json!({"code": 0, "msg": "success", "data": {"items": [{
            "message_id": "om_0", "create_time": "0", "msg_type": "text",
            "body": {"content": json!({"text": ""}).to_string()},
            "sender": {"id": "ou_0", "id_type": "open_id", "sender_type": "user"},
        }]}}),
        "list" => json!({"code": 0, "msg": "success", "data": {"has_more": false, "items": []}}),
        "bot" => json!({"code": 0, "msg": "ok", "bot": {"activate_status": 2, "app_name": "zx", "open_id": "ou_bot"}}),
        other => json!({"code": 404, "msg": format!("unknown route {other}")}),
    }
}
