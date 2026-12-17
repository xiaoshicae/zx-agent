//! Server-Sent Events：流中每个事件的 `data` 载荷，增量读取，每个事件有字节上限。
//! [`SseEvents`](crate::http::stream::SseEvents) 用它读取响应。

/// 一个 SSE 事件默认最多的字节数，含分帧。
pub const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;

/// 每个事件有字节上限的增量解析器。解析出错后丢弃它。
pub(crate) struct SseParser {
    buffer: Vec<u8>,
    data: Vec<String>,
    event_bytes: usize,
    max_event_bytes: usize,
}

impl SseParser {
    /// 限制每个事件，包括未结束的行与多行的 data 字段。
    pub(crate) fn new(max_event_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            data: Vec::new(),
            event_bytes: 0,
            max_event_bytes,
        }
    }

    /// 送入原始字节；返回由它们完成的事件的载荷。某个事件超过字节上限时失败，之后丢弃该解析器。
    ///
    /// 只解码完整的行，而换行字节从不出现在多字节 UTF-8 序列内部，所以跨分块切开的字符保持完整。
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, String> {
        let mut events = Vec::new();
        // 每个收到的字节只扫描一次；跨调用保留的只有不完整的行。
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

    /// 在流结束时冲出未结束的事件：它的完整行。没有行尾的行被丢弃：流在这一行中间断开了，
    /// 读取方于是看到一个中途断开的流（与流在两行之间结束时一样），而不是一个被截短的载荷。
    pub(crate) fn finish(&mut self) -> Option<String> {
        self.buffer.clear();
        self.event_bytes = 0;
        self.take_event()
    }

    /// 到目前为止的 data 行组成的事件，如果有的话。
    fn take_event(&mut self) -> Option<String> {
        if self.data.is_empty() {
            return None;
        }
        let event = self.data.join("\n");
        self.data.clear();
        Some(event)
    }
}

/// 保留 `data:` 行的载荷；这里不需要 event、id 与 retry 字段以及注释行。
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
        // 未结束事件的完整行保留，在中间被切断的行不保留。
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
        /// 不论流怎样切成分块，即使切在字符中间，解析器都读出其中的事件，载荷的每一行作为单独的
        /// data 行。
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
