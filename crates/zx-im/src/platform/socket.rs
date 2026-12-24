//! 平台投递事件所用的 WebSocket：打开它（[`open_socket`]）；读取它，用 ping 保活，静默太久就算断开
//! （[`next_message`]）；连不上时等多久再试（[`Backoff`]）。
//!
//! 连接直接打开；给定的代理把地址路由到某个 HTTP 代理时，经该代理用 `CONNECT`（RFC 9110，第 9.3.6 节）
//! 打开隧道，`wss://` 的 TLS 在隧道内运行，与平台端到端加密。环境中的代理是给 HTTP 客户端用的：
//! 没有自己的代理时，WebSocket 一如既往地直连。

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::{Request, Response};
use tokio_tungstenite::tungstenite::{self, Error, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use zx_ai::{Proxies, Proxy};

/// 平台投递事件所用的连接：WebSocket，`wss://` 时带 TLS。
pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 代理对 `CONNECT` 回应的最大字节数：一个状态行加几个头部。
const MAX_ANSWER_BYTES: usize = 8 * 1024;

/// 打开 `url` 处的 WebSocket，最多用 `limit`；`proxy` 把该地址路由到某个代理时经其隧道打开。
/// 错误是 tungstenite 的；隧道没打开或超时时，是说明原因的 I/O 错误。
pub(super) async fn open_socket(url: &str, proxy: &Proxy, limit: Duration) -> Result<Socket, Error> {
    match tokio::time::timeout(limit, connected(url, proxy)).await {
        Ok(opened) => opened.map(|(socket, _)| socket),
        Err(_) => Err(not_opened(format!("it took longer than {limit:?}"))),
    }
}

/// [`open_socket`]，不限时，连同平台对握手的回应。
async fn connected(url: &str, proxy: &Proxy) -> Result<(Socket, Response), Error> {
    let request = url.into_client_request()?;
    let tunnel = match proxy {
        Proxy::Through(proxies) => tunnel_of(&request, proxies),
        Proxy::FromEnvironment | Proxy::Direct => None,
    };
    let Some((proxy, destination)) = tunnel else {
        return tokio_tungstenite::connect_async(request).await;
    };
    let stream = open_tunnel(proxy, &destination).await?;
    tokio_tungstenite::client_async_tls_with_config(request, stream, None, None).await
}

/// `proxies` 为 `request` 的地址选用的代理，以及 `CONNECT` 所用的地址形式 `host:port`；直连时为
/// `None`，不是 WebSocket 的地址也是如此，留给 tungstenite 去拒绝。
fn tunnel_of<'a>(request: &Request, proxies: &'a Proxies) -> Option<(&'a str, String)> {
    let uri = request.uri();
    let scheme = uri.scheme_str()?;
    let host = uri.host()?;
    let port = match (uri.port_u16(), scheme) {
        (Some(port), _) => port,
        (None, "wss") => 443,
        (None, "ws") => 80,
        (None, _) => return None,
    };
    let proxy = proxies.route(scheme, host)?;
    Some((proxy, format!("{host}:{port}")))
}

/// 到 `proxy`（一个 `http://` URL）处代理的连接，由代理建立通往 `destination` 的隧道；URL
/// 带凭据时随请求一起发送。
async fn open_tunnel(proxy: &str, destination: &str) -> Result<TcpStream, Error> {
    // 已在检查配置时检查过；报错不引用 URL，因为其中可能有密码。
    let proxy = reqwest::Url::parse(proxy).map_err(|error| not_opened(format!("invalid proxy: {error}")))?;
    let host = proxy.host_str().ok_or_else(|| not_opened("the proxy has no host"))?;
    let port = proxy
        .port_or_known_default()
        .ok_or_else(|| not_opened("the proxy has no port"))?;
    // socket 地址里的 IPv6 地址不带 URL 中的方括号。
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let mut stream = TcpStream::connect((host, port)).await?;
    let authorization = match basic_credentials(&proxy) {
        Some(credentials) => format!("Proxy-Authorization: Basic {credentials}\r\n"),
        None => String::new(),
    };
    let ask = format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n{authorization}\r\n");
    stream.write_all(ask.as_bytes()).await?;
    let status = answer_status(&mut stream).await?;
    if !(200..300).contains(&status) {
        return Err(not_opened(format!("the proxy refused the tunnel: HTTP {status}")));
    }
    Ok(stream)
}

/// 代理对 `CONNECT` 回应的状态，读到结束回应的空行为止，不再往后读：在客户端开口之前，
/// 打开了隧道的代理不会再发送任何东西。
async fn answer_status(stream: &mut TcpStream) -> Result<u16, Error> {
    let mut answer = Vec::new();
    let mut chunk = [0; 1024];
    let end = loop {
        if let Some(end) = answer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        if answer.len() > MAX_ANSWER_BYTES {
            return Err(not_opened(format!(
                "the proxy's answer to CONNECT is longer than {MAX_ANSWER_BYTES} bytes"
            )));
        }
        let read = stream.read(&mut chunk).await?;
        let Some(read) = chunk.get(..read).filter(|read| !read.is_empty()) else {
            return Err(not_opened("the proxy closed the connection before answering CONNECT"));
        };
        answer.extend_from_slice(read);
    };
    if end + 4 != answer.len() {
        return Err(not_opened("the proxy sent more than its answer to CONNECT"));
    }
    // `HTTP/1.1 200 Connection established`；不是文本或状态不是数字的回应不是 HTTP。
    let status = std::str::from_utf8(&answer)
        .ok()
        .and_then(|text| text.strip_prefix("HTTP/1."))
        .and_then(|text| text.split(' ').nth(1))
        .and_then(|code| code.parse().ok());
    status.ok_or_else(|| not_opened("the proxy's answer to CONNECT is not HTTP"))
}

/// `proxy` 带的用户名与密码，按 `Proxy-Authorization: Basic` 发送的形式：`user:password`，
/// 解码其中的转义，再做 base64 编码（RFC 7617）；两者都没有时为 `None`。
fn basic_credentials(proxy: &reqwest::Url) -> Option<String> {
    if proxy.username().is_empty() && proxy.password().is_none() {
        return None;
    }
    let mut pair = unescaped(proxy.username());
    pair.push(b':');
    pair.extend(proxy.password().map_or_else(Vec::new, unescaped));
    Some(STANDARD.encode(pair))
}

/// 把 `text`（以 URL 写法写出的用户名或密码）中的每个 `%XX` 转义还原成它代表的字节。
fn unescaped(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let escaped = text
            .get(index + 1..index + 3)
            .filter(|hex| byte == b'%' && hex.bytes().all(|digit| digit.is_ascii_hexdigit()))
            // 两个十六进制数字总能解析。
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    decoded
}

/// 连接没打开的原因 `reason`，按 tungstenite 报告连接失败的方式报告。
fn not_opened(reason: impl Into<String>) -> Error {
    tungstenite::Error::Io(std::io::Error::other(reason.into()))
}

/// 连接平台失败后的等待：从一秒到一分钟，每次失败都让下一次加倍。
pub(super) struct Backoff(Duration);

impl Backoff {
    const MIN: Duration = Duration::from_secs(1);
    const MAX: Duration = Duration::from_secs(60);

    /// 这次失败后的等待。
    pub(super) fn next(&mut self) -> Duration {
        let next = (self.0 * 2).min(Self::MAX);
        std::mem::replace(&mut self.0, next)
    }
}

impl Default for Backoff {
    /// 连接成功之后也重新从这里开始。
    fn default() -> Self {
        Self(Self::MIN)
    }
}

/// 接受的 ping 间隔以及服务端给出的重连间隔的上限，使错误的值既不能停掉 ping、
/// 让断开的连接隐藏几小时，也不能把重连推迟好几天。
pub(super) const MAX_INTERVAL: Duration = Duration::from_secs(3600);

/// 连接的保活：隔多久 ping 一次，静默多久就放弃它。两者都由间隔推出，所以平台在连接期间改了间隔，
/// 两者一起跟着变。
pub(super) struct Keepalive {
    /// 两次 ping 之间的时长，不超过 [`MAX_INTERVAL`]，所以由它推出的时间不会溢出。
    pub(super) interval: Duration,
    /// 上一次 ping 的时间；第一次立即进行，在那之前为 `None`。
    pinged: Option<Instant>,
}

impl Keepalive {
    /// 加在两倍 ping 间隔上的余量：回应可能晚到几秒。最多等于间隔本身，这样短间隔（如测试所用）
    /// 不会为断开的连接等上好几秒。
    const MARGIN: Duration = Duration::from_secs(5);

    /// 每隔 `interval` ping 一次，第一次立即进行。
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            interval: interval.min(MAX_INTERVAL),
            pinged: None,
        }
    }

    /// 下次 ping 的时间。
    fn next_ping(&self) -> Instant {
        self.pinged.map_or_else(Instant::now, |pinged| pinged + self.interval)
    }

    /// 静默多久算连接已断。
    fn silence(&self) -> Duration {
        self.interval * 2 + Self::MARGIN.min(self.interval)
    }
}

/// `socket` 上的下一条消息（由 `keepalive` 维持连接）：数据、控制帧或平台的关闭帧。每当 `keepalive`
/// 要求时就发出 `ping`；任何消息都算存活的迹象。静默从这里开始读算起：上一条消息可能处理了很久，
/// 其间没有人读，不说明连接断了。
///
/// `Err` 说明连接为什么断了：它失败、没有关闭帧就结束、ping 发不出去，或者静默太久，连 ping 的回应也没有。
/// 每次 ping 都克隆 `ping`；其负载是共享的，不会复制。
pub(super) async fn next_message(
    socket: &mut Socket,
    keepalive: &mut Keepalive,
    ping: &Message,
) -> Result<Message, String> {
    let reading = Instant::now();
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(keepalive.next_ping()) => {
                let sent = socket.send(ping.clone()).await;
                sent.map_err(|error| format!("cannot send a ping: {error}"))?;
                keepalive.pinged = Some(Instant::now());
            }
            () = tokio::time::sleep_until(reading + keepalive.silence()) => {
                return Err(format!("silent for {:?}", keepalive.silence()));
            }
            message = socket.next() => {
                return match message {
                    Some(message) => message.map_err(|error| format!("cannot read: {error}")),
                    None => Err("it ended without a close frame".into()),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    fn proxies(no_proxy: &[&str]) -> Proxies {
        Proxies {
            http: Some("http://plain.proxy:3128".into()),
            https: Some("http://tunnel.proxy:3128".into()),
            no_proxy: no_proxy.iter().map(ToString::to_string).collect(),
        }
    }

    fn tunnel(url: &str, proxies: &Proxies) -> Option<(String, String)> {
        let request = url.into_client_request().unwrap();
        tunnel_of(&request, proxies).map(|(proxy, destination)| (proxy.to_string(), destination))
    }

    #[tokio::test]
    async fn a_connection_that_does_not_open_in_time_is_given_up() {
        // 系统替监听器接受连接，但没有人应答握手。
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/link", silent.local_addr().unwrap());

        let opened = open_socket(&url, &Proxy::Direct, Duration::from_millis(50)).await;

        let error = opened.err().unwrap().to_string();
        assert!(error.contains("it took longer than 50ms"), "{error}");
    }

    #[test]
    fn a_websocket_goes_through_the_proxy_of_its_scheme_to_its_host_and_port() {
        let proxies = proxies(&["internal.example"]);
        assert_eq!(
            tunnel("wss://wss-primary.slack.com/link?ticket=1", &proxies),
            Some(("http://tunnel.proxy:3128".into(), "wss-primary.slack.com:443".into()))
        );
        assert_eq!(
            tunnel("ws://127.0.0.1:8080/socket", &proxies),
            Some(("http://plain.proxy:3128".into(), "127.0.0.1:8080".into()))
        );
        assert_eq!(
            tunnel("wss://[::1]:9443/", &proxies),
            Some(("http://tunnel.proxy:3128".into(), "[::1]:9443".into()))
        );
        assert_eq!(tunnel("wss://events.internal.example/", &proxies), None);
    }

    #[test]
    fn the_credentials_are_the_decoded_user_and_password_in_base64() {
        let url = |text: &str| reqwest::Url::parse(text).unwrap();
        // RFC 7617 的例子，其中的空格按 URL 的写法转义。
        assert_eq!(
            basic_credentials(&url("http://Aladdin:open%20sesame@proxy:3128")).as_deref(),
            Some("QWxhZGRpbjpvcGVuIHNlc2FtZQ==")
        );
        assert_eq!(
            basic_credentials(&url("http://token@proxy:3128")).as_deref(),
            Some("dG9rZW46")
        );
        // `a@b:c`：用户名中的转义也会解码。
        assert_eq!(
            basic_credentials(&url("http://a%40b:c@proxy:3128")).as_deref(),
            Some("YUBiOmM=")
        );
        assert_eq!(basic_credentials(&url("http://proxy:3128")), None);
        // 后面没有两个十六进制数字的 `%` 代表它自己。
        assert_eq!(unescaped("100%+1%2"), b"100%+1%2");
        assert_eq!(unescaped("p%40ss%2F"), b"p@ss/");
    }

    #[test]
    fn a_backoff_doubles_up_to_the_longest_wait() {
        let mut backoff = Backoff::default();
        let waits: Vec<u64> = (0..8).map(|_| backoff.next().as_secs()).collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn a_keepalive_pings_at_once() {
        assert!(Keepalive::new(Duration::from_secs(10)).next_ping() <= Instant::now());
    }

    #[test]
    fn a_new_ping_interval_counts_from_the_last_ping_and_lengthens_the_silence() {
        let now = Instant::now();
        let mut keepalive = Keepalive {
            interval: Duration::from_secs(10),
            pinged: Some(now),
        };
        keepalive.interval = Duration::from_secs(120);
        assert_eq!(keepalive.next_ping(), now + Duration::from_secs(120));
        // 长于 ping 的间隔：否则平台还没机会回应，好连接就被当成断开。
        assert_eq!(keepalive.silence(), Duration::from_secs(245));
    }

    #[test]
    fn the_silence_margin_shrinks_to_a_short_interval() {
        assert_eq!(Keepalive::new(Duration::from_secs(3)).silence(), Duration::from_secs(9));
    }

    /// 读一条消息之后忙得比静默的时限还久，再接着读：期间没有人读，连接不算静默。
    #[tokio::test]
    async fn the_time_spent_on_a_message_does_not_count_as_silence() {
        let platform = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", platform.local_addr().unwrap());
        // 只回应 ping 的平台。
        tokio::spawn(async move {
            let (stream, _) = platform.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(_)) = socket.next().await {}
        });
        let mut socket = open_socket(&url, &Proxy::Direct, Duration::from_secs(20))
            .await
            .unwrap();
        let mut keepalive = Keepalive::new(Duration::from_secs(1));
        let ping = Message::Ping(tungstenite::Bytes::new());

        let first = next_message(&mut socket, &mut keepalive, &ping).await;
        assert!(matches!(first, Ok(Message::Pong(_))), "{first:?}");
        tokio::time::pause();
        tokio::time::advance(keepalive.silence() * 2).await;
        tokio::time::resume();

        let next = next_message(&mut socket, &mut keepalive, &ping).await;
        assert!(matches!(next, Ok(Message::Pong(_))), "{next:?}");
    }

    #[test]
    fn a_ping_interval_is_capped() {
        assert_eq!(
            Keepalive::new(Duration::MAX).silence(),
            MAX_INTERVAL * 2 + Keepalive::MARGIN
        );
    }
}
