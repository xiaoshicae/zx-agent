//! Server-Sent Events: the `data` payload of each event of a stream, read incrementally with a
//! byte limit per event. [`SseEvents`](crate::stream::SseEvents) reads a response with it.

/// Default maximum bytes in one SSE event, including its framing.
pub const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

/// Incremental parser with a byte limit per event. Discard it after a parsing error.
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    data: Vec<String>,
    event_bytes: usize,
    max_event_bytes: usize,
}

impl SseParser {
    /// Limit each event, including unterminated lines and multi-line data fields.
    pub(crate) fn new(max_event_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            data: Vec::new(),
            event_bytes: 0,
            max_event_bytes,
        }
    }

    /// Feed raw bytes; returns the payloads of events completed by them. Fails when an event
    /// exceeds the byte limit, after which the parser is discarded.
    ///
    /// Only whole lines are decoded, and a newline byte never occurs inside a
    /// multi-byte UTF-8 sequence, so characters split across chunks stay intact.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        let mut events = Vec::new();
        // Scan each incoming byte once; only a partial line is carried across calls.
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            if part.len() > self.max_event_bytes.saturating_sub(self.event_bytes) {
                return Err(format!("SSE event exceeds the {} byte limit", self.max_event_bytes));
            }
            self.event_bytes += part.len();
            self.buffer.extend_from_slice(part);
            if !part.ends_with(b"\n") {
                continue;
            }
            let line = String::from_utf8_lossy(&self.buffer);
            if line.trim_end_matches(['\n', '\r']).is_empty() {
                events.extend(self.take_event());
                self.event_bytes = 0;
            } else {
                keep_data(&mut self.data, &line);
            }
            self.buffer.clear();
        }
        Ok(events)
    }

    /// Flush an event left unterminated at end of stream: its whole lines. A line without its
    /// end is dropped: the stream broke off inside it, and the reader then sees a stream that
    /// broke off, as it does when the stream ends between lines, not a payload cut short.
    pub(crate) fn finish(&mut self) -> Option<String> {
        self.buffer.clear();
        self.event_bytes = 0;
        self.take_event()
    }

    /// The event the data lines so far make up, if there are any.
    fn take_event(&mut self) -> Option<String> {
        if self.data.is_empty() {
            return None;
        }
        let event = self.data.join("\n");
        self.data.clear();
        Some(event)
    }
}

/// Keep the payload of a `data:` line; event, id and retry fields and comment lines are not
/// needed here.
fn keep_data(data: &mut Vec<String>, line: &str) {
    if let Some(rest) = line.trim_end_matches(['\n', '\r']).strip_prefix("data:") {
        data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_events_across_chunks() {
        let mut parser = SseParser::new(DEFAULT_MAX_SSE_EVENT_BYTES);
        assert!(parser.push(b"data: {\"a\":").unwrap().is_empty());
        assert_eq!(
            parser.push(b"1}\n\ndata: [DONE]\n\n").unwrap(),
            vec!["{\"a\":1}", "[DONE]"]
        );
    }

    #[test]
    fn keeps_multibyte_characters_split_across_chunks() {
        let bytes = "data: 中文\n\n".as_bytes();
        let mut parser = SseParser::new(DEFAULT_MAX_SSE_EVENT_BYTES);
        assert!(parser.push(&bytes[..8]).unwrap().is_empty());
        assert_eq!(parser.push(&bytes[8..]).unwrap(), vec!["中文"]);
    }

    #[test]
    fn ignores_comments_and_handles_crlf_and_unterminated_tail() {
        let mut parser = SseParser::new(DEFAULT_MAX_SSE_EVENT_BYTES);
        assert_eq!(
            parser
                .push(b": keep-alive\r\ndata: x\r\n\r\ndata: y\r\ndata: {\"cut")
                .unwrap(),
            vec!["x"]
        );
        // The whole line of the unterminated event is kept, the line cut off inside is not.
        assert_eq!(parser.finish().as_deref(), Some("y"));
    }

    #[test]
    fn bounds_unterminated_lines_across_chunks() {
        let mut parser = SseParser::new(10);
        assert!(parser.push(b"data: 123").unwrap().is_empty());
        assert!(parser.push(b"456").unwrap_err().contains("10 byte limit"));
    }

    #[test]
    fn bounds_multiline_events_and_resets_the_budget_between_events() {
        let mut parser = SseParser::new(9);
        assert_eq!(parser.push(b"data: a\n\ndata: b\n\n").unwrap(), ["a", "b"]);
        assert!(parser.push(b"data: a\n").unwrap().is_empty());
        assert!(parser.push(b"data: b\n").is_err());
    }

    proptest::proptest! {
        /// However a stream is split into chunks, even inside a character, the parser reads
        /// the events it holds, each line of a payload as a data line of its own.
        #[test]
        fn events_survive_any_split_into_chunks(
            payloads in proptest::collection::vec("[^\r]{0,12}", 0..6),
            cuts in proptest::collection::vec(proptest::num::usize::ANY, 0..8),
        ) {
            let stream: String = payloads
                .iter()
                .map(|payload| {
                    let lines: String = payload.split('\n').map(|line| format!("data: {line}\n")).collect();
                    format!("{lines}\n")
                })
                .collect();
            let bytes = stream.as_bytes();
            let mut at: Vec<usize> = cuts.iter().map(|cut| cut % (bytes.len() + 1)).collect();
            at.extend([0, bytes.len()]);
            at.sort_unstable();
            at.dedup();
            let mut parser = SseParser::new(DEFAULT_MAX_SSE_EVENT_BYTES);
            let mut events = Vec::new();
            for chunk in at.windows(2) {
                events.extend(parser.push(&bytes[chunk[0]..chunk[1]]).unwrap());
            }
            proptest::prop_assert_eq!(parser.finish(), None);
            proptest::prop_assert_eq!(events, payloads);
        }
    }
}
