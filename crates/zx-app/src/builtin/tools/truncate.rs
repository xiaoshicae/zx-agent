//! 输出截断（pi: truncateHead / truncateTail）。工具必须限制返回内容的大小，
//! 否则大输出会撑爆模型的上下文。

use crate::builtin::text::prefix_within;

/// 工具输出的默认行数上限（pi: DEFAULT_MAX_LINES）。
pub const MAX_LINES: usize = 2000;
/// 工具输出的默认字节数上限（pi: DEFAULT_MAX_BYTES）。
pub const MAX_BYTES: usize = 50 * 1024;

/// 截断后的文本，以及截掉了什么。
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Truncated {
    pub text: String,
    pub truncated: bool,
    pub total_lines: usize,
    /// 包含的行数，被截短的行也计入。
    pub kept_lines: usize,
}

/// 保留开头。适合读文件与搜索结果。
pub(super) fn truncate_head(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::new();
    let mut kept = 0;
    let mut cut = false;
    for line in &lines {
        if kept >= max_lines {
            break;
        }
        if out.len() + line.len() > max_bytes {
            if kept == 0 {
                out.push_str(prefix_within(line, max_bytes));
                kept = 1;
                cut = true;
            }
            break;
        }
        out.push_str(line);
        kept += 1;
    }
    Truncated {
        text: out,
        truncated: cut || kept < lines.len(),
        total_lines: lines.len(),
        kept_lines: kept,
    }
}

/// 在工具输出的上限内保留开头；有内容被截掉时附上说明，写明截掉的是 `what`，以及显示了其中多少行。
pub(crate) fn truncate_head_noted(text: &str, what: &str) -> String {
    let kept = truncate_head(text, MAX_LINES, MAX_BYTES);
    let mut content = kept.text;
    if kept.truncated {
        content.push_str(&format!(
            "\n[{what} truncated; showing {} of {} lines]",
            kept.kept_lines, kept.total_lines
        ));
    }
    content
}

/// 保留末尾。适合命令输出与日志，最新的行最重要。
pub(super) fn truncate_tail(text: &str, max_lines: usize, max_bytes: usize) -> Truncated {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept_rev: Vec<&str> = Vec::new();
    let mut bytes = 0;
    let mut cut = false;
    for line in lines.iter().rev() {
        if kept_rev.len() >= max_lines {
            break;
        }
        if bytes + line.len() > max_bytes {
            if kept_rev.is_empty() {
                kept_rev.push(suffix_within(line, max_bytes));
                cut = true;
            }
            break;
        }
        bytes += line.len();
        kept_rev.push(line);
    }
    let kept = kept_rev.len();
    kept_rev.reverse();
    Truncated {
        text: kept_rev.concat(),
        truncated: cut || kept < lines.len(),
        total_lines: lines.len(),
        kept_lines: kept,
    }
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
        let head = truncate_head(text, 2, 100);
        assert_eq!(
            (head.text.as_str(), head.truncated, head.kept_lines),
            ("1\n2\n", true, 2)
        );
        let tail = truncate_tail(text, 2, 100);
        assert_eq!(
            (tail.text.as_str(), tail.truncated, tail.kept_lines),
            ("3\n4\n", true, 2)
        );
        assert!(!truncate_head(text, 10, 100).truncated);
    }

    #[test]
    fn byte_limits_keep_whole_lines_and_char_boundaries() {
        assert_eq!(truncate_tail("aaaa\nbb\n", 10, 4).text, "bb\n");
        let long = "中".repeat(10);
        let head = truncate_head(&long, 10, 7);
        assert_eq!(head.text, "中中");
        assert!(head.truncated);
        assert_eq!(truncate_tail(&long, 10, 7).text, "中中");
    }
}
