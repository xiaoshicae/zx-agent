//! Socket Mode 连接：打开连接、保活 ping，以及经连接到达的信封；每个信封在其消息存入后、
//! 处理之前确认。

use futures::SinkExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::{self, Bytes, Message};

use super::SlackChannel;
use super::events::{Me, decisions, message};
use crate::platform::socket::{Keepalive, Socket, next_message, open_socket};
use crate::{ImError, Inlet};

impl SlackChannel {
    /// 问清机器人是谁，再请求 Socket Mode 连接的地址并打开它：经连接到达的消息靠这个身份区分，
    /// 询问的同时也检查了 bot token。
    pub(super) async fn connect(&self) -> Result<(Socket, &Me), ImError> {
        let me = self.me().await?;
        let answer = self
            .call("apps.connections.open", &self.config.app_token, &[], None)
            .await?;
        let url = answer["url"]
            .as_str()
            .ok_or_else(|| ImError::Transport("slack apps.connections.open: no url in the answer".into()))?;
        let socket = open_socket(url, &self.config.proxy, self.config.request_timeout)
            .await
            .map_err(|error| ImError::Transport(format!("slack: cannot open the Socket Mode connection: {error}")))?;
        Ok((socket, me))
    }

    /// 在一个 Socket Mode 连接上接收，直到 Slack 关闭它或要求换一个；`Err` 说明连接为什么断了。
    pub(super) async fn receive(&self, mut socket: Socket, inlet: &Inlet, me: &Me) -> Result<(), String> {
        let mut keepalive = Keepalive::new(self.config.ping_interval);
        // WebSocket ping，Slack 会回一个 pong。
        let ping = Message::Ping(Bytes::new());
        loop {
            let text = match next_message(&mut socket, &mut keepalive, &ping).await? {
                Message::Text(text) => text,
                // tungstenite 自己回应 ping，pong 则是对我们的 ping 的回应；Slack 不发二进制帧。
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_) => continue,
                Message::Close(_) => return Ok(()),
            };
            let frame: Value = match serde_json::from_str(&text) {
                Ok(frame) => frame,
                Err(error) => {
                    let unreadable = format!("slack: a Socket Mode frame is not JSON: {error}");
                    (self.config.on_error)(&ImError::Transport(unreadable));
                    continue;
                }
            };
            let events = match frame["type"].as_str() {
                // Slack 即将关闭连接；要另开一个。
                Some("disconnect") => return Ok(()),
                Some("events_api") => message(&frame["payload"], me).into_iter().collect(),
                Some("interactive") => decisions(&frame["payload"]),
                // `hello`，以及本机器人没有订阅的信封类型。
                _ => Vec::new(),
            };
            inlet
                .deliver(events, &self.config.on_error, acknowledge(&mut socket, &frame))
                .await
                .map_err(|error| format!("cannot acknowledge a delivery: {error}"))?;
        }
    }
}

/// 确认 `frame` 的信封（如果有）。
async fn acknowledge(socket: &mut Socket, frame: &Value) -> Result<(), tungstenite::Error> {
    if let Some(id) = frame["envelope_id"].as_str() {
        let ack = json!({ "envelope_id": id }).to_string();
        socket.send(Message::text(ack)).await?;
    }
    Ok(())
}
