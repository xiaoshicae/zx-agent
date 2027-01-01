//! 输出截断（pi: truncateHead / truncateTail）。工具必须限制返回内容的大小，
//! 否则大输出会撑爆模型的上下文。

use zx_util::text::prefix_within;

/// 工具输出的默认行数上限（pi: DEFAULT_MAX_LINES）。
pub const MAX_LINES: usize = 2000;
/// 工具输出的默认字节数上限（pi: DEFAULT_MAX_BYTES）。
pub const MAX_BYTES: usize = 50 * 1024;

/// `text` 开头的整行，不超过 `max_lines` 行与 `max_bytes` 字节；第一行就放不下时，是它的开头。
/// 比 `text` 短即说明截掉了内容。适合读文件与搜索结果。
pub(super) fn head_within(text: &str, max_lines: usize, max_bytes: usize) -> &str {
    let mut end = 0;
    for line in text.split_inclusive('\n').take(max_lines) {
        if end + line.len() > max_bytes {
            if end == 0 {
                return prefix_within(line, max_bytes);
            }
            break;
        }
        end += line.len();
    }
    &text[..end]
}

/// 在工具输出的上限内保留开头；有内容被截掉时附上说明，写明截掉的是 `what`，以及显示了其中多少字节：
/// 可能只有很长的一行，行数说明不了什么。
pub(crate) fn truncate_head_noted(text: &str, what: &str) -> String {
    let kept = head_within(text, MAX_LINES, MAX_BYTES);
    if kept.len() == text.len() {
        return kept.to_string();
    }
    format!(
        "{kept}\n[{what} truncated; showing the first {} of {} bytes]",
        kept.len(),
        text.len()
    )
}

/// `text` 末尾的整行，上限同 [`head_within`]；最后一行就放不下时，是它的末尾。
/// 适合命令输出与日志，最新的行最重要。
pub(super) fn tail_within(text: &str, max_lines: usize, max_bytes: usize) -> &str {
    let mut start = text.len();
    for line in text.split_inclusive('\n').rev().take(max_lines) {
        if text.len() - start + line.len() > max_bytes {
            if start == text.len() {
                return suffix_within(line, max_bytes);
            }
            break;
        }
        start -= line.len();
    }
    &text[start..]
}

fn suffix_within(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_and_tail_respect_line_limits() {
        let text = "1\n2\n3\n4\n";
        assert_eq!(head_within(text, 2, 100), "1\n2\n");
        assert_eq!(tail_within(text, 2, 100), "3\n4\n");
        assert_eq!(head_within(text, 10, 100), text);
    }

    #[test]
    fn the_note_of_one_long_line_says_how_much_of_it_is_shown() {
        let shown = truncate_head_noted(&"x".repeat(MAX_BYTES + 1), "result");
        let note = format!(
            "\n[result truncated; showing the first {MAX_BYTES} of {} bytes]",
            MAX_BYTES + 1
        );
        assert!(shown.ends_with(&note), "{}", &shown[MAX_BYTES..]);
    }

    #[test]
    fn byte_limits_keep_whole_lines_and_char_boundaries() {
        assert_eq!(tail_within("aaaa\nbb\n", 10, 4), "bb\n");
        let long = "中".repeat(10);
        assert_eq!(head_within(&long, 10, 7), "中中");
        assert_eq!(tail_within(&long, 10, 7), "中中");
    }
}
