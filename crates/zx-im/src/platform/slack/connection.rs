//! Socket Mode 连接：打开连接、保活 ping，以及经连接到达的信封；每个信封在其消息存入后、
//! 处理之前确认。

use futures::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, Bytes, Message};
use tokio_util::sync::CancellationToken;

use super::SlackChannel;
use super::events::{Me, decisions, message};
use crate::platform::{Connection, Ended, Keepalive, Socket, keep, next_message, open_socket, report};
use crate::{ImError, Inbound, Inlet};

impl SlackChannel {
    /// 请求 Socket Mode 连接的地址并打开它；先问清机器人是谁，经连接到达的消息靠它区分，
    /// 询问的同时也检查了 bot token。返回的错误是重试也无法修复的失败。
    pub(super) async fn connect(&self) -> Result<Connection<(Socket, &Me)>, ImError> {
        let asked = async {
            let me = self.me().await?;
            let answer = self
                .call("apps.connections.open", &self.config.app_token, &[], None)
                .await?;
            Ok((me, answer))
        };
        let (me, answer) = match asked.await {
            Ok(asked) => asked,
            Err(error @ ImError::Config(_)) => return Err(error),
            Err(ImError::Transport(reason)) => return Ok(Connection::Later(reason)),
        };
        let Some(url) = answer["url"].as_str() else {
            return Ok(Connection::Later(
                "slack apps.connections.open: no url in the answer".into(),
            ));
        };
        let connected = tokio::time::timeout(self.config.request_timeout, open_socket(url, &self.config.proxy)).await;
        Ok(match connected {
            Ok(Ok((socket, _))) => Connection::Open(Box::new((socket, me))),
            Ok(Err(error)) => Connection::Later(format!("slack: cannot open the Socket Mode connection: {error}")),
            Err(_) => Connection::Later(format!(
                "slack: opening the Socket Mode connection took longer than {:?}",
                self.config.request_timeout
            )),
        })
    }

    /// 在一个 Socket Mode 连接上接收，直到它结束。
    pub(super) async fn receive(
        &self,
        mut socket: Socket,
        inlet: &Inlet,
        me: &Me,
        cancel: &CancellationToken,
    ) -> Ended {
        let mut keepalive = Keepalive::new(self.config.ping_interval);
        // WebSocket ping，Slack 会回一个 pong。
        let ping = Message::Ping(Bytes::new());
        loop {
            let text = match next_message(&mut socket, &mut keepalive, &ping, cancel).await {
                Ok(Message::Text(text)) => text,
                // tungstenite 自己回应 ping，pong 则是对我们的 ping 的回应；Slack 不发二进制帧。
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => continue,
                Ok(Message::Close(_)) => return Ended::Closed,
                Err(ended) => return ended,
            };
            let Some(frame) = self.frame_of(&text) else {
                continue;
            };
            let events = match envelope(&frame, me) {
                Envelope::Disconnect => return Ended::Closed,
                Envelope::Events(events) => events,
            };
            let delivery = keep(inlet, events, self.config.on_error.as_ref()).await;
            if let Err(ended) = delivery.finish(inlet, acknowledge(&mut socket, &frame)).await {
                return ended;
            }
        }
    }

    /// 把 `text` 解析为 JSON 帧；不是 JSON 的报告后丢弃。
    fn frame_of(&self, text: &str) -> Option<Value> {
        match serde_json::from_str(text) {
            Ok(frame) => Some(frame),
            Err(error) => {
                report(
                    self.config.on_error.as_ref(),
                    &ImError::Transport(format!("slack: a Socket Mode frame is not JSON: {error}")),
                );
                None
            }
        }
    }
}

/// 确认 `frame` 的信封（如果有）。Slack 会重新投递没有及时确认的内容，所以消息一存入就确认，
/// 在任何处理之前。
async fn acknowledge(socket: &mut Socket, frame: &Value) -> Result<(), tungstenite::Error> {
    if let Some(id) = frame["envelope_id"].as_str() {
        let ack = json!({ "envelope_id": id }).to_string();
        socket.send(Message::text(ack)).await?;
    }
    Ok(())
}

/// Socket Mode 信封要求做的事。
enum Envelope {
    /// Slack 即将关闭连接；要另开一个。
    Disconnect,
    /// 要转交的消息与点击：`hello` 以及本机器人没有订阅的信封类型没有。
    Events(Vec<Inbound>),
}

/// `frame` 要求做的事。
fn envelope(frame: &Value, me: &Me) -> Envelope {
    match frame["type"].as_str() {
        Some("disconnect") => Envelope::Disconnect,
        Some("events_api") => Envelope::Events(message(&frame["payload"], me).into_iter().collect()),
        Some("interactive") => Envelope::Events(decisions(&frame["payload"])),
        _ => Envelope::Events(Vec::new()),
    }
}
