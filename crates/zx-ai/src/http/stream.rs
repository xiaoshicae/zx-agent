//! 一个请求的流：在 provider 的上限内读取的响应中的每个 Server-Sent Event。provider 用
//! `crate::provider::end` 结束自己的流。

use std::collections::VecDeque;
use std::time::Duration;

use serde_json::Value;

use crate::http::failure::transport_failure;
use crate::http::sse::SseParser;
use crate::provider::Failure;
use crate::{HttpSettings, ProviderErrorKind};

/// 服务端说完之后，等响应体结尾的上限。实测晚 0 到 3 毫秒；从不收尾的服务端让每个请求多等这么久。
const TAIL_TIMEOUT: Duration = Duration::from_millis(100);

/// 流式响应中的每个事件，一个 JSON 值，按顺序，在调用方索取时读取。
pub(crate) struct SseEvents {
    response: reqwest::Response,
    parser: SseParser,
    idle_timeout: Duration,
    max_response_bytes: usize,
    received_bytes: usize,
    /// 已读出、尚未被索取的事件。
    ready: VecDeque<String>,
    /// 响应体是否已结束：剩下的都在 `ready` 中。
    ended: bool,
}

impl SseEvents {
    /// `response` 的事件，在 `settings` 的字节上限与空闲超时之内。
    pub(crate) fn new(response: reqwest::Response, settings: &HttpSettings) -> Self {
        Self {
            response,
            parser: SseParser::new(settings.max_sse_event_bytes),
            idle_timeout: settings.idle_timeout,
            max_response_bytes: settings.max_response_bytes,
            received_bytes: 0,
            ready: VecDeque::new(),
            ended: false,
        }
    }

    /// 下一个事件，流结束时为 `None`：响应体到头，或服务端以 `[DONE]` 结尾（Chat Completions
    /// 如此，提供 Messages 协议的某些服务端也如此）。事件不是 JSON、空闲超时内没有数据到达、
    /// 响应体或其中某个事件超过字节上限、读取失败时失败。
    pub(crate) async fn next(&mut self) -> Result<Option<Value>, Failure> {
        while let Some(data) = self.next_data().await? {
            match data.trim() {
                "" => {}
                "[DONE]" => return Ok(None),
                data => {
                    return serde_json::from_str(data).map(Some).map_err(|error| {
                        Failure::error(ProviderErrorKind::Protocol, format!("invalid stream event: {error}"))
                    });
                }
            }
        }
        Ok(None)
    }

    /// 不再需要其余的事件：读到响应体的结尾，连接才能留给下一个请求，不必重新握手；等不到就放弃这条连接。
    pub(crate) async fn finish(mut self) {
        let tail = async { while !self.ended && matches!(self.response.chunk().await, Ok(Some(_))) {} };
        // 超时也没有关系：回答已经完整，只是连接不能再用。
        tokio::time::timeout(TAIL_TIMEOUT, tail).await.ok();
    }

    /// 下一个事件的数据，响应体结束时为 `None`。
    async fn next_data(&mut self) -> Result<Option<String>, Failure> {
        loop {
            if let Some(data) = self.ready.pop_front() {
                return Ok(Some(data));
            }
            if self.ended {
                return Ok(None);
            }
            let idle = self.idle_timeout;
            let chunk = tokio::time::timeout(idle, self.response.chunk())
                .await
                .map_err(|_| {
                    Failure::error(
                        ProviderErrorKind::Timeout,
                        format!("stream stalled: no data for {idle:?}"),
                    )
                })?
                .map_err(|error| transport_failure("stream read failed", error))?;
            let Some(chunk) = chunk else {
                self.ended = true;
                self.ready.extend(self.parser.finish());
                continue;
            };
            if chunk.len() > self.max_response_bytes.saturating_sub(self.received_bytes) {
                return Err(Failure::error(
                    ProviderErrorKind::ResponseTooLarge,
                    format!("stream response exceeds the {} byte limit", self.max_response_bytes),
                ));
            }
            self.received_bytes += chunk.len();
            let events = self
                .parser
                .push(&chunk)
                .map_err(|error| Failure::error(ProviderErrorKind::ResponseTooLarge, error))?;
            self.ready.extend(events);
        }
    }
}
