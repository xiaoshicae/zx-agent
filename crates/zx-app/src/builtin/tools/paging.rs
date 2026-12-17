//! 工具一次返回一页的文本。除最后一页外，每页末尾都有一个页脚，写明工具、指定文本的参数，
//! 以及接着读的 UTF-8 字节偏移量。read_output 以这种方式为输出存储保存的结果翻页；
//! 宿主自己的工具也可以用 [`read_text`] 和 [`Pager`] 为本机文件翻页，zx-app 的 read_skill
//! 就是这样做的。

use std::path::Path;

use super::truncate::{MAX_LINES, truncate_head};
pub use crate::builtin::files::Links;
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
        let whole = truncate_head(rest, MAX_LINES, self.max_bytes);
        if !whole.truncated {
            return Ok(whole.text);
        }
        // 页脚在写出它能指定的最大偏移量时最长。
        let budget = self.max_bytes.saturating_sub(self.footer(text.len()).len());
        let mut page = truncate_head(rest, MAX_LINES, budget).text;
        if page.is_empty() {
            // 无论预算多小，每一页都会前进。
            page = rest.chars().take(1).collect();
        }
        let footer = self.footer(offset + page.len());
        page.push_str(&footer);
        Ok(page)
    }

    /// 告诉模型从字节 `next` 接着读的页脚。
    fn footer(&self, next: usize) -> String {
        let (name, value) = self.argument;
        format!("\n[use {} with {name}={value:?}, offset={next} to continue]", self.tool)
    }
}

/// 本机上 `path` 处文件的文本，读出来用于翻页：必须是不超过 `max_bytes` 的 UTF-8 普通文件，
/// 打开时不等待 FIFO 的写入者，文件位置上的符号链接按 `links` 的设置跟随或拒绝。
/// 对命令可写的目录中的文件，要拒绝链接。
///
/// 错误写给模型看，其中写明路径；调用方说明自己在读什么，例如 `cannot read tool output: <error>`。
/// 必须响应取消的调用方让这个 future 与自己的令牌竞速。
pub async fn read_text(path: &Path, max_bytes: u64, links: Links) -> Result<String, String> {
    let bytes = read_regular(path, max_bytes, links)
        .await
        .map_err(|unreadable| match unreadable {
            Unreadable::Io(error) => format!("{}: {error}", path.display()),
            Unreadable::Link => format!("{} is a symbolic link, which is not followed", path.display()),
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
            let error = read_text(&path, 10, Links::Follow).await.unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_is_followed_or_refused_as_asked() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "linked").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(read_text(&link, 10, Links::Follow).await.unwrap(), "linked");
        let error = read_text(&link, 10, Links::Refuse).await.unwrap_err();
        assert_eq!(
            error,
            format!("{} is a symbolic link, which is not followed", link.display())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_refused_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        crate::builtin::test_support::make_fifo(&fifo);

        // 等待写入者的读取永远不会结束：没有人写。
        let read = tokio::time::timeout(std::time::Duration::from_secs(5), read_text(&fifo, 10, Links::Follow)).await;

        let error = read.expect("the read waited for a writer").unwrap_err();
        assert!(error.ends_with("is not a regular file"), "{error}");
    }
}
