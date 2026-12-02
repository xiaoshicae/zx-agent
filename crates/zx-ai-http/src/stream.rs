//! The stream of one request: the data of each Server-Sent Event of the response, read within
//! the provider's limits. A provider ends its own stream with `zx_ai::provider::end`.

use std::collections::VecDeque;
use std::time::Duration;

use zx_ai::ProviderErrorKind;
use zx_ai::provider::Failure;

use crate::failure::transport_failure;
use crate::sse::SseParser;

/// The data of each event of a streaming response, in order, read as the caller asks for it.
pub struct SseEvents {
    response: reqwest::Response,
    parser: SseParser,
    idle_timeout: Duration,
    max_response_bytes: usize,
    received_bytes: usize,
    /// Events read and not yet asked for.
    ready: VecDeque<String>,
    /// Whether the body has ended: what is left is in `ready`.
    ended: bool,
}

impl SseEvents {
    /// The events of `response`, whose body may take `max_response_bytes` in all and each of
    /// its events `max_sse_event_bytes`, with no more than `idle_timeout` without data.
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

    /// The data of the next event, or `None` at the end of the body. Fails when no data comes
    /// within the idle timeout, when the body or one of its events is over its byte limit, and
    /// when the read fails.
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
