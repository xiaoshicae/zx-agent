//! 一个请求的流：在 provider 的上限内读取的响应中每个 Server-Sent Event 的数据。provider 用
//! `crate::provider::end` 结束自己的流。

use std::collections::VecDeque;
use std::time::Duration;

use crate::ProviderErrorKind;
use crate::http::failure::transport_failure;
use crate::http::sse::SseParser;
use crate::provider::Failure;

/// 流式响应中每个事件的数据，按顺序，在调用方索取时读取。
pub struct SseEvents {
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
    /// `response` 的事件：响应体总共最多 `max_response_bytes`，每个事件最多 `max_sse_event_bytes`，
    /// 无数据的间隔不超过 `idle_timeout`。
    pub fn new(
        response: reqwest::Response,
        idle_timeout: Duration,
        max_response_bytes: usize,
        max_sse_event_bytes: usize,
    ) -> Self {
        Self {
            response,
            parser: SseParser::new(max_sse_event_bytes),
            idle_timeout,
            max_response_bytes,
            received_bytes: 0,
            ready: VecDeque::new(),
            ended: false,
        }
    }

    /// 下一个事件的数据，响应体结束时为 `None`。空闲超时内没有数据到达、
    /// 响应体或其中某个事件超过字节上限、读取失败时失败。
    pub async fn next(&mut self) -> Result<Option<String>, Failure> {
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
