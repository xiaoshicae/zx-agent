//! 工具一次返回一页的文本。除最后一页外，每页末尾都有一个页脚，写明工具、指定文本的参数，
//! 以及接着读的 UTF-8 字节偏移量。read_output 以这种方式为输出存储保存的结果翻页；
//! 宿主自己的工具也可以用 [`read_text`] 和 [`Pager`] 为本机文件翻页，zx-app 的 read_skill
//! 就是这样做的。

use std::path::Path;

use super::truncate::{MAX_LINES, head_within, tail_within};
use crate::builtin::files::{Unreadable, read_regular};

/// 工具怎样一次一页地返回长文本。
///
/// 放得下时一页由整行组成：最多 [`MAX_LINES`] 行，连同页脚最多 `max_bytes`。
/// 一页放不下的长行在字符边界处切开，下一页从那里接着开始。放得下的文本整体返回，不带页脚。
#[derive(Clone, Copy, Debug)]
pub struct Pager<'a> {
    /// 模型接着读时调用的工具，例如 `read_output`。
    pub tool: &'a str,
    /// 那个工具中指定文本的参数及其值，例如 `("id", "<output ID>")`。
    pub argument: (&'a str, &'a str),
    /// 一页（含页脚）的最大字节数。即使一个字符加上页脚已超出，一页也至少包含一个字符。
    pub max_bytes: usize,
}

impl Pager<'_> {
    /// `text` 从字节 `offset` 开始的一页，后面还有内容时附上告诉模型如何接着读的页脚。
    /// 错误（写给模型看）：偏移量超出 `text` 末尾或落在一个字符中间。
    pub fn page(&self, text: &str, offset: usize) -> Result<String, String> {
        let rest = text.get(offset..).ok_or_else(|| {
            format!(
                "offset {offset} is out of range or inside a UTF-8 character; use the offset from the footer of a page"
            )
        })?;
        if head_within(rest, MAX_LINES, self.max_bytes) == rest {
            return Ok(rest.to_string());
        }
        // 页脚在写出它能指定的最大偏移量时最长。
        let budget = self.max_bytes.saturating_sub(self.footer(text.len()).len());
        let mut page = head_within(rest, MAX_LINES, budget);
        if page.is_empty() {
            // 无论预算多小，每一页都会前进。
            page = &rest[..rest.chars().next().map_or(0, char::len_utf8)];
        }
        Ok(format!("{page}{}", self.footer(offset + page.len())))
    }

    /// 放得下时是整个 `text`，否则是它的开头与末尾，各约占一半，中间的说明写明略去了多少、从哪里接着读。
    /// 末尾往往最要紧：命令的报错与退出码，或结果被截短的说明。
    pub(crate) fn ends(&self, text: &str) -> String {
        if head_within(text, MAX_LINES, self.max_bytes) == text {
            return text.to_string();
        }
        // 说明在写出最大的偏移量与字节数时最长。
        let budget = self.max_bytes.saturating_sub(self.gap(text.len(), text.len()).len());
        let head = head_within(text, MAX_LINES / 2, budget / 2);
        let tail = tail_within(&text[head.len()..], MAX_LINES / 2, budget - head.len());
        let left_out = text.len() - head.len() - tail.len();
        format!("{head}{}{tail}", self.gap(head.len(), left_out))
    }

    /// 告诉模型从字节 `next` 接着读的页脚。
    fn footer(&self, next: usize) -> String {
        format!("\n[{} to continue]", self.call(next))
    }

    /// 代替从字节 `next` 起略去的 `left_out` 个字节的说明。
    fn gap(&self, next: usize, left_out: usize) -> String {
        format!("\n[{} to read the {left_out} bytes left out here]\n", self.call(next))
    }

    /// 从字节 `next` 读起的调用。
    fn call(&self, next: usize) -> String {
        let (name, value) = self.argument;
        format!("use {} with {name}={value:?}, offset={next}", self.tool)
    }
}

/// 本机上 `path` 处文件的文本，读出来用于翻页：必须是不超过 `max_bytes` 的 UTF-8 普通文件，
/// 打开时不等待 FIFO 的写入者。
///
/// 错误写给模型看，其中写明路径；调用方说明自己在读什么，例如 `cannot read tool output: <error>`。
/// 必须响应取消的调用方让这个 future 与自己的令牌竞速。
pub async fn read_text(path: &Path, max_bytes: u64) -> Result<String, String> {
    let bytes = read_regular(path, max_bytes)
        .await
        .map_err(|unreadable| match unreadable {
            Unreadable::Io(error) => format!("{}: {error}", path.display()),
            Unreadable::Directory | Unreadable::Special => format!("{} is not a regular file", path.display()),
            Unreadable::Over => format!("{} is over the {max_bytes} byte limit", path.display()),
        })?;
    String::from_utf8(bytes).map_err(|error| format!("{} is not UTF-8 text: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pager(max_bytes: usize) -> Pager<'static> {
        Pager {
            tool: "read_text",
            argument: ("name", "notes"),
            max_bytes,
        }
    }

    /// `page` 的文本，以及其页脚（如果有）指定的偏移量。
    fn split(page: &str) -> (&str, Option<usize>) {
        match page.split_once("\n[use read_text with name=\"notes\", offset=") {
            Some((text, footer)) => (text, footer.split(' ').next().and_then(|next| next.parse().ok())),
            None => (page, None),
        }
    }

    #[test]
    fn text_that_fits_is_returned_whole_without_a_footer() {
        assert_eq!(pager(100).page("one\ntwo\n", 0).unwrap(), "one\ntwo\n");
        assert_eq!(pager(100).page("one\ntwo\n", 4).unwrap(), "two\n");
        assert_eq!(pager(100).page("one", 3).unwrap(), "");
    }

    #[test]
    fn pages_are_whole_lines_that_fit_with_their_footer_and_read_on_without_loss() {
        let text: String = (0..40).map(|line| format!("line {line}\n")).collect();
        let pager = pager(120);
        let (mut joined, mut offset) = (String::new(), 0);
        loop {
            let page = pager.page(&text, offset).unwrap();
            assert!(page.len() <= 120, "{} bytes: {page}", page.len());
            let (lines, next) = split(&page);
            joined.push_str(lines);
            let Some(next) = next else { break };
            assert!(lines.ends_with('\n'), "{lines:?}");
            assert_eq!(next, offset + lines.len());
            offset = next;
        }
        assert_eq!(joined, text);
    }

    #[test]
    fn a_line_longer_than_a_page_is_cut_at_a_character_boundary() {
        let text = format!("{}\nend", "界".repeat(100));
        let page = pager(120).page(&text, 0).unwrap();
        let (cut, next) = split(&page);
        assert!(text.starts_with(cut) && !cut.is_empty(), "{cut:?}");
        assert_eq!(next, Some(cut.len()));
        assert!(page.len() <= 120, "{} bytes", page.len());
    }

    #[test]
    fn a_page_holds_at_most_the_line_limit() {
        let text = "\n".repeat(MAX_LINES + 1);
        let page = pager(usize::MAX).page(&text, 0).unwrap();
        assert_eq!(split(&page), ("\n".repeat(MAX_LINES).as_str(), Some(MAX_LINES)));
    }

    #[test]
    fn the_ends_of_a_long_text_fit_and_say_what_is_left_out_between_them() {
        let text: String = (0..40).map(|line| format!("line {line}\n")).collect();

        let ends = pager(160).ends(&text);

        assert!(ends.len() <= 160, "{} bytes: {ends}", ends.len());
        let (head, rest) = ends.split_once("\n[").unwrap();
        let (note, tail) = rest.split_once("]\n").unwrap();
        assert!(head.starts_with("line 0\n") && head.ends_with('\n'), "{head:?}");
        assert!(tail.starts_with("line ") && tail.ends_with("line 39\n"), "{tail:?}");
        let left_out = text.len() - head.len() - tail.len();
        assert_eq!(
            note,
            format!(
                "use read_text with name=\"notes\", offset={} to read the {left_out} bytes left out here",
                head.len()
            )
        );
        assert_eq!(pager(text.len()).ends(&text), text);
    }

    #[test]
    fn the_ends_of_one_long_line_are_cut_at_character_boundaries() {
        let text = "界".repeat(100);
        let ends = pager(160).ends(&text);
        assert!(ends.len() <= 160, "{} bytes", ends.len());
        assert!(ends.starts_with('界') && ends.ends_with('界'), "{ends}");
    }

    #[test]
    fn every_page_moves_on_however_small_the_budget() {
        let page = pager(1).page("界界", 0).unwrap();
        assert_eq!(split(&page), ("界", Some(3)));
    }

    #[test]
    fn an_offset_past_the_end_or_inside_a_character_is_refused() {
        for offset in [1, 7] {
            let error = pager(100).page("界\n", offset).unwrap_err();
            assert!(error.contains("UTF-8 character"), "{offset}: {error}");
        }
    }

    // 像读取方那样打开目录来检查它，是 Unix 的行为。
    #[cfg(unix)]
    #[tokio::test]
    async fn files_that_cannot_be_paged_are_refused_with_their_path() {
        let dir = tempfile::tempdir().unwrap();
        let large = dir.path().join("large.txt");
        std::fs::write(&large, "x".repeat(11)).unwrap();
        let binary = dir.path().join("binary.txt");
        std::fs::write(&binary, [0xff]).unwrap();
        for (path, expected) in [
            (dir.path().join("missing.txt"), "missing.txt: "),
            (dir.path().to_path_buf(), "is not a regular file"),
            (large, "large.txt is over the 10 byte limit"),
            (binary, "binary.txt is not UTF-8 text"),
        ] {
            let error = read_text(&path, 10).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        crate::builtin::test_support::make_fifo(&fifo);

        // 等待写入者的读取永远不会结束：没有人写。
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), read_text(&fifo, 10)).await;

        let error = read.expect("the read waited for a writer").unwrap_err();
        assert!(error.ends_with("is not a regular file"), "{error}");
    }
}
