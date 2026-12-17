//! 长连接：它的地址与设置、打开连接、ping 与表示连接已断的静默、确认事件，
//! 以及拼接一条消息的各个分片。帧本身在 `frame.rs`。

use std::collections::HashMap;
use std::fmt::Display;
use std::time::Duration;

use futures::SinkExt;
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;
use zx_util::random::random_u64;

use super::FeishuChannel;
use super::frame::Frame;
use crate::platform::{Connection, Ended, Keepalive, MAX_INTERVAL, Socket, keep, next_message, open_socket, report};
use crate::{ImError, Inlet};

/// 长连接所有错误的前缀。
pub(super) const PREFIX: &str = "feishu long connection";
/// 请求长连接地址的位置（Go SDK `ws/const.go`）。
const ENDPOINT_PATH: &str = "/callback/ws/endpoint";
/// 帧的方法（Go SDK `ws/const.go`）：控制帧承载 ping 与 pong。
const CONTROL: i32 = 0;
const DATA: i32 = 1;
/// Go SDK 会重试的端点错误码：1（系统繁忙）与 1000040343。
/// 其他非零错误码都会让客户端结束（`ws/client_transport.go`）。
const RETRY_CODES: [i64; 2] = [1, 1_000_040_343];
/// 连接数过多时的握手拒绝，状态为 514（`ws/const.go`）。
const EXCEED_CONN_LIMIT: &str = "1000040350";
/// 服务端发来自己的 ping 间隔之前使用的间隔（`ws/client.go`）。
const DEFAULT_PING_INTERVAL: Duration = Duration::from_secs(120);
/// 一条消息的分片等待其余分片的时长；Go SDK 在每个分片到达后保留五秒（`ws/client_message.go`）。
const FRAGMENT_TTL: Duration = Duration::from_secs(5);
/// 同时有分片在等待的消息数上限，以及一条消息的分片数上限。
const MAX_PARTIAL: usize = 64;
const MAX_FRAGMENTS: usize = 64;
/// 事件确认中携带的内容：Go SDK 对已处理事件的回应。
const ACK_PAYLOAD: &[u8] = br#"{"code":200,"headers":null,"data":null}"#;

/// 服务端随地址以及在 pong 中发来的设置。
#[derive(Clone, Copy)]
pub(super) struct ClientConfig {
    pub(super) ping_interval: Duration,
    /// 两次重连尝试之间的等待；服务端设置之前使用退避。
    pub(super) reconnect: Option<Duration>,
    /// 第一次重连前的随机延迟，最多这么长。
    pub(super) nonce: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            ping_interval: DEFAULT_PING_INTERVAL,
            reconnect: None,
            nonce: Duration::ZERO,
        }
    }
}

impl ClientConfig {
    /// 应用 `value` 中的设置。间隔缺失或为零时保持当前值：Go SDK 会把它设为零。
    fn update(&mut self, value: &Value) {
        let seconds = |key: &str| {
            value[key]
                .as_u64()
                .filter(|secs| *secs > 0)
                .map(|secs| Duration::from_secs(secs).min(MAX_INTERVAL))
        };
        if let Some(interval) = seconds("PingInterval") {
            self.ping_interval = interval;
        }
        if let Some(reconnect) = seconds("ReconnectInterval") {
            self.reconnect = Some(reconnect);
        }
        if let Some(nonce) = value["ReconnectNonce"].as_u64() {
            self.nonce = Duration::from_secs(nonce).min(MAX_INTERVAL);
        }
    }
}

/// 值得重试的失败：[`PREFIX`] 后接 `reason`。
fn later(reason: impl Display) -> Connection<Link> {
    Connection::Later(format!("{PREFIX}: {reason}"))
}

/// 一个已打开的长连接，以及收帧期间它保存的内容。
pub(super) struct Link {
    socket: Socket,
    /// 地址中的 `service_id`，ping 会携带它。
    service: i32,
    fragments: Fragments,
    /// 第一次 ping 立即发出；静默超过两倍 ping
    /// 间隔再加一点余量就算连接已断（`ws/client_session.go`）。
    keepalive: Keepalive,
}

impl Link {
    fn new(socket: Socket, service: i32, ping_interval: Duration) -> Self {
        Self {
            socket,
            service,
            fragments: Fragments::default(),
            keepalive: Keepalive::new(ping_interval),
        }
    }
}

/// 服务端的帧携带的内容。
enum Received {
    /// pong 中的设置。
    Settings(Value),
    /// 一个事件，或事件的一个分片。
    Event(Frame),
    /// 服务端的 ping、空的 pong，以及 Go SDK 丢弃的 `card` 帧：卡片点击作为事件到达。
    Other,
}

impl FeishuChannel {
    /// 请求长连接的地址并打开它。返回的错误是重试也无法修复的失败。
    pub(super) async fn connect(&self, config: &mut ClientConfig) -> Result<Connection<Link>, ImError> {
        let url = self.api_base.at(ENDPOINT_PATH, &[]);
        let body = json!({
            "AppID": self.config.app_id,
            "AppSecret": self.config.app_secret,
            "ClientAssertion": "",
        });
        // 按 Go SDK 的 `fetchEndpoint` 的方式发送 `locale`（`ws/client_transport.go`）；
        // 它决定回应中 `msg` 的语言，而 `msg` 最终会出现在报错里。
        let response = match self.http.post(url).header("locale", "zh").json(&body).send().await {
            Ok(response) if response.status() == StatusCode::OK => response,
            Ok(response) => return Ok(later(format!("HTTP {}", response.status()))),
            Err(error) => return Ok(later(error)),
        };
        let answer = match response.json::<Value>().await {
            Ok(answer) => answer,
            Err(error) => return Ok(later(format!("the answer is not JSON: {error}"))),
        };
        match answer["code"].as_i64() {
            Some(0) => {}
            Some(code) if RETRY_CODES.contains(&code) => return Ok(later(format!("code {code}, retrying"))),
            code => {
                let detail = answer["msg"].as_str().unwrap_or("no message");
                let code = code.map_or_else(|| "none".to_string(), |code| code.to_string());
                return Err(ImError::Config(format!("{PREFIX}: code {code}: {detail}")));
            }
        }
        // 地址里带有票据：只使用，从不显示。
        let Some(address) = answer["data"]["URL"].as_str() else {
            return Ok(later("no address in the answer"));
        };
        config.update(&answer["data"]["ClientConfig"]);
        self.open_socket(address, config.ping_interval).await
    }

    /// 打开 `address` 处的 WebSocket，之后每隔 `ping_interval` ping 一次。
    /// 平台表示应用不允许连接或连接数过多时，握手被拒是配置错误。
    async fn open_socket(&self, address: &str, ping_interval: Duration) -> Result<Connection<Link>, ImError> {
        let service = service_id(address);
        match tokio::time::timeout(self.config.request_timeout, open_socket(address, &self.config.proxy)).await {
            Ok(Ok((socket, _))) => Ok(Connection::Open(Box::new(Link::new(socket, service, ping_interval)))),
            Ok(Err(tungstenite::Error::Http(response))) => {
                let status = response.status();
                // 不是文本的错误码等于没有。
                let auth = response
                    .headers()
                    .get("Handshake-Autherrcode")
                    .and_then(|value| value.to_str().ok());
                if status == StatusCode::FORBIDDEN || (status.as_u16() == 514 && auth == Some(EXCEED_CONN_LIMIT)) {
                    Err(ImError::Config(format!(
                        "{PREFIX} refused: HTTP {status}, auth code {}",
                        auth.unwrap_or("none")
                    )))
                } else {
                    Ok(later(format!("handshake refused, HTTP {status}")))
                }
            }
            Ok(Err(error)) => Ok(later(format!("cannot connect: {error}"))),
            Err(_) => Ok(later(format!(
                "connecting took longer than {:?}",
                self.config.request_timeout
            ))),
        }
    }

    /// 在一个连接上接收，直到它结束。
    pub(super) async fn receive(
        &self,
        mut link: Link,
        config: &mut ClientConfig,
        inlet: &Inlet,
        cancel: &CancellationToken,
    ) -> Ended {
        let ping_frame = Message::binary(ping(link.service).encode());
        loop {
            let bytes = match next_message(&mut link.socket, &mut link.keepalive, &ping_frame, cancel).await {
                Ok(Message::Binary(bytes)) => bytes,
                // Go SDK 只读二进制消息；其他消息仍表明连接存活。
                Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Close(_)) => return Ended::Closed,
                Err(ended) => return ended,
            };
            let frame = match Frame::decode(&bytes) {
                Ok(frame) => frame,
                Err(error) => {
                    report(
                        self.config.on_error.as_ref(),
                        &ImError::Transport(format!("{PREFIX}: {error}")),
                    );
                    continue;
                }
            };
            match received(frame) {
                Received::Settings(settings) => {
                    config.update(&settings);
                    // 新的间隔从上一次 ping 算起，而不是在旧间隔结束之后。
                    link.keepalive.set_interval(config.ping_interval);
                }
                Received::Event(frame) => {
                    if let Err(ended) = self.deliver(&mut link, frame, inlet).await {
                        return ended;
                    }
                }
                Received::Other => {}
            }
        }
    }

    /// 事件帧的消息完整后，存入其中的消息、确认这一帧并转交其中的事件。`Err` 说明连接是怎样结束的。
    async fn deliver(&self, link: &mut Link, mut frame: Frame, inlet: &Inlet) -> Result<(), Ended> {
        // 取出来，这样保存分片、投递完整消息时都不用复制。
        let payload = std::mem::take(&mut frame.payload);
        let Some(payload) = link.fragments.add(&frame, payload, Instant::now()) else {
            return Ok(());
        };
        let delivery = keep(inlet, self.events(&payload), self.config.on_error.as_ref()).await;
        // 在处理任何内容之前确认：飞书会重新投递没有及时确认的内容。
        let acknowledgement = link.socket.send(Message::binary(acknowledge(frame).encode()));
        delivery.finish(inlet, acknowledgement).await
    }
}

/// `frame` 携带的内容。
fn received(frame: Frame) -> Received {
    match (frame.method, frame.header("type")) {
        (CONTROL, Some("pong")) if !frame.payload.is_empty() => match serde_json::from_slice(&frame.payload) {
            Ok(settings) => Received::Settings(settings),
            // 读不出的设置不改变当前设置，与空 pong 一样。
            Err(_) => Received::Other,
        },
        (DATA, Some("event")) => Received::Event(frame),
        _ => Received::Other,
    }
}

/// 维持长连接存活的 ping。
fn ping(service: i32) -> Frame {
    Frame {
        service,
        method: CONTROL,
        headers: vec![("type".into(), "ping".into())],
        ..Frame::default()
    }
}

/// 数据帧的确认：就是那一帧本身，附加上耗时 `biz_rt`，负载为成功码（`ws/client_message.go`）。
fn acknowledge(mut frame: Frame) -> Frame {
    // 到达即确认，在任何处理之前。
    frame.headers.push(("biz_rt".into(), "0".into()));
    frame.payload = ACK_PAYLOAD.to_vec();
    frame
}

/// 连接地址中的 query 参数 `service_id`，ping 会携带它；缺失或不是数字时为 0。
fn service_id(address: &str) -> i32 {
    address
        .split_once('?')
        .into_iter()
        .flat_map(|(_, query)| query.split('&'))
        .find_map(|pair| pair.strip_prefix("service_id="))
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}

/// 小于 `nonce` 的随机等待。
pub(super) fn jitter(nonce: Duration) -> Duration {
    let millis = u64::try_from(nonce.as_millis()).unwrap_or(u64::MAX);
    if millis == 0 {
        return Duration::ZERO;
    }
    Duration::from_millis(random_u64() % millis)
}

/// 拆分到多帧的消息的分片，按 `message_id` 存放。
#[derive(Default)]
struct Fragments {
    partial: HashMap<String, Partial>,
}

struct Partial {
    slots: Vec<Option<Vec<u8>>>,
    updated: Instant,
}

impl Fragments {
    /// 负载为 `payload` 的 `frame` 补全了它的消息时，返回完整的负载；
    /// 还缺部分或这一帧的分片头部无法使用时为 `None`。
    fn add(&mut self, frame: &Frame, payload: Vec<u8>, now: Instant) -> Option<Vec<u8>> {
        // 分片头部不是数字时这一帧无法使用，与缺少 `seq` 或 `message_id` 一样。
        let sum: usize = match frame.header("sum") {
            None => 1,
            Some(sum) => sum.parse().ok()?,
        };
        if sum <= 1 {
            return Some(payload);
        }
        let seq: usize = frame.header("seq")?.parse().ok()?;
        let id = frame.header("message_id")?;
        if seq >= sum || sum > MAX_FRAGMENTS {
            return None;
        }
        self.partial
            .retain(|_, partial| now.duration_since(partial.updated) < FRAGMENT_TTL);
        if !self.partial.contains_key(id) && self.partial.len() >= MAX_PARTIAL {
            return None;
        }
        let partial = self.partial.entry(id.to_string()).or_insert_with(|| Partial {
            slots: vec![None; sum],
            updated: now,
        });
        if partial.slots.len() != sum {
            partial.slots = vec![None; sum];
        }
        partial.slots[seq] = Some(payload);
        partial.updated = now;
        if partial.slots.iter().any(Option::is_none) {
            return None;
        }
        let complete = self.partial.remove(id)?;
        Some(complete.slots.into_iter().flatten().flatten().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fragment(id: &str, sum: usize, seq: usize, payload: &str) -> Frame {
        Frame {
            method: DATA,
            headers: vec![
                ("type".into(), "event".into()),
                ("message_id".into(), id.into()),
                ("sum".into(), sum.to_string()),
                ("seq".into(), seq.to_string()),
            ],
            payload: payload.as_bytes().to_vec(),
            ..Frame::default()
        }
    }

    /// 添加取出了负载的 `frame`，与 `deliver` 的做法一样。
    fn add(fragments: &mut Fragments, mut frame: Frame, now: Instant) -> Option<Vec<u8>> {
        let payload = std::mem::take(&mut frame.payload);
        fragments.add(&frame, payload, now)
    }

    #[test]
    fn fragments_are_joined_in_seq_order_once_all_arrived() {
        let mut fragments = Fragments::default();
        let now = Instant::now();
        assert_eq!(add(&mut fragments, fragment("m", 3, 2, "c"), now), None);
        assert_eq!(add(&mut fragments, fragment("m", 3, 0, "a"), now), None);
        assert_eq!(
            add(&mut fragments, fragment("m", 3, 1, "b"), now),
            Some(b"abc".to_vec())
        );
        assert!(fragments.partial.is_empty());
    }

    #[test]
    fn a_frame_without_fragments_is_whole() {
        let frame = Frame {
            payload: b"x".to_vec(),
            ..Frame::default()
        };
        assert_eq!(
            add(&mut Fragments::default(), frame, Instant::now()),
            Some(b"x".to_vec())
        );
    }

    #[test]
    fn a_fragment_beyond_its_sum_is_dropped() {
        let mut fragments = Fragments::default();
        assert_eq!(add(&mut fragments, fragment("m", 2, 2, "x"), Instant::now()), None);
        assert!(fragments.partial.is_empty());
    }

    #[test]
    fn a_part_older_than_the_fragments_wait_is_dropped() {
        let mut fragments = Fragments::default();
        let now = Instant::now();
        assert_eq!(add(&mut fragments, fragment("m", 2, 0, "a"), now), None);
        let later = now + FRAGMENT_TTL + Duration::from_millis(1);
        assert_eq!(
            add(&mut fragments, fragment("m", 2, 1, "b"), later),
            None,
            "the first part expired"
        );
    }

    #[test]
    fn a_frame_whose_sum_is_not_a_number_is_dropped() {
        let mut frame = fragment("m", 1, 0, "x");
        frame.headers.retain(|(key, _)| key != "sum");
        frame.headers.push(("sum".into(), "many".into()));
        assert_eq!(add(&mut Fragments::default(), frame, Instant::now()), None);
    }

    #[test]
    fn the_service_id_comes_from_the_address() {
        assert_eq!(service_id("wss://h/ws?device_id=d&service_id=33"), 33);
        assert_eq!(service_id("wss://h/ws?device_id=d"), 0);
    }

    #[test]
    fn an_acknowledgement_echoes_the_frame_with_biz_rt_and_a_success_code() {
        let frame = fragment("m", 1, 0, "{}");
        let ack = acknowledge(frame.clone());
        assert_eq!(ack.headers[..frame.headers.len()], frame.headers[..]);
        assert_eq!(ack.header("biz_rt"), Some("0"));
        assert_eq!(ack.payload, ACK_PAYLOAD);
        assert_eq!(
            (ack.method, ack.seq_id, ack.log_id),
            (frame.method, frame.seq_id, frame.log_id)
        );
    }

    #[test]
    fn missing_or_zero_settings_keep_the_current_ones() {
        let mut config = ClientConfig::default();
        config.update(&json!({"PingInterval": 0, "ReconnectInterval": 7}));
        assert_eq!(config.ping_interval, DEFAULT_PING_INTERVAL);
        assert_eq!(config.reconnect, Some(Duration::from_secs(7)));
        config.update(&json!({"PingInterval": 1_000_000}));
        assert_eq!(config.ping_interval, MAX_INTERVAL);
    }

    #[test]
    fn jitter_stays_below_the_nonce() {
        assert_eq!(jitter(Duration::ZERO), Duration::ZERO);
        for _ in 0..100 {
            assert!(jitter(Duration::from_millis(5)) < Duration::from_millis(5));
        }
    }
}
