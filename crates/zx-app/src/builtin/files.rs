//! 普通文件的有界读取，以非阻塞方式打开，这样 FIFO 会被拒绝而不是一直等待：启动时读取配置、
//! 脱敏（`redact`）前读取密钥文件用阻塞读取；工具读取的文件（`LocalExecutor` 与 `tools::paging`）
//! 在阻塞线程上做同样的读取。[`read_text_blocking`] 为 zx-app 公开，zx-app 用它读取配置文件；
//! [`Links`] 为宿主的工具公开，由 `tools::paging` 再导出；本模块不属于 API。

use std::fs::{File, Metadata, OpenOptions};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow};

/// 打开文件时，对位于该处的符号链接怎样处理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Links {
    /// 跟随它到它指向的文件。
    Follow,
    /// 拒绝它：打开失败。
    Refuse,
}

/// 文件为何没有读取。工具自己为模型组织措辞；[`Self::describe`] 为人组织措辞。
#[derive(Debug)]
pub(crate) enum Unreadable {
    /// 查看、打开或读取失败。
    Io(std::io::Error),
    /// 该处是一个符号链接，而链接被拒绝。
    Link,
    /// 它是目录。
    Directory,
    /// 它既不是普通文件也不是目录，例如 FIFO 或设备。
    Special,
    /// 它超过了上限。
    Over,
}

impl Unreadable {
    /// `path` 处的文件为何没有读取，用给人看的话说，配置文件与密钥文件就这样报告。
    pub(crate) fn describe(&self, path: &Path, max_bytes: u64) -> String {
        let path = path.display();
        match self {
            Self::Io(error) => format!("cannot read {path}: {error}"),
            Self::Link | Self::Directory | Self::Special => format!("{path} is not a regular file"),
            Self::Over => format!("{path} exceeds {max_bytes} bytes"),
        }
    }
}

/// 读取最多 `max_bytes` 的 UTF-8 普通文件，如启动时读取配置：带有 `read_regular_blocking`
/// 各项检查的阻塞读取，错误用给人看的话写出路径。
pub(crate) fn read_text_blocking(path: &Path, max_bytes: u64) -> Result<String> {
    let bytes = read_regular_blocking(path, max_bytes, Links::Follow)
        .map_err(|unreadable| anyhow!(unreadable.describe(path, max_bytes)))?;
    String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))
}

/// 在阻塞线程上运行的 [`read_regular_blocking`]，用于工具读取的文件。future
/// 被丢弃时读取留在那里自行结束，而且很快就会结束：它是有界的，也不等待任何写者。
pub(crate) async fn read_regular(path: &Path, max_bytes: u64, links: Links) -> Result<Vec<u8>, Unreadable> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_regular_blocking(&path, max_bytes, links))
        .await
        .map_err(|error| Unreadable::Io(std::io::Error::other(error)))?
}

/// `path` 处普通文件的字节，最多 `max_bytes` 个；位于该处的符号链接按 `links` 跟随或拒绝：
/// 阻塞读取，量小且有界。
///
/// 打开特殊文件本身就可能产生作用：它会放行 FIFO 的写者，有些设备会开始工作。
/// 所以只打开已确认是普通文件的东西，并对打开得到的文件再检查一次，
/// 因为此期间可能有别的文件换了进来（[`open_regular`]）。元数据也可能过时，
/// 例如读取过程中还在增长的文件，所以读取也会在上限处停止。
pub(crate) fn read_regular_blocking(path: &Path, max_bytes: u64, links: Links) -> Result<Vec<u8>, Unreadable> {
    let found = match links {
        Links::Follow => std::fs::metadata(path),
        Links::Refuse => std::fs::symlink_metadata(path),
    }
    .map_err(Unreadable::Io)?;
    check_regular(&found)?;
    let (file, opened) = open_regular(path, links)?;
    if opened.len() > max_bytes {
        return Err(Unreadable::Over);
    }
    let mut reader = file.take(max_bytes.saturating_add(1));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(Unreadable::Io)?;
    // 读取可能超出上限一个字节，只有更长的文件才会这样。
    if reader.limit() == 0 {
        return Err(Unreadable::Over);
    }
    Ok(bytes)
}

/// `path` 处的文件，以读方式打开，连同其元数据，前提是它是普通文件。打开不会阻塞：放在 `path` 的
/// FIFO 会立即打开并被拒绝，而不是等待写者；等待会占住一个阻塞线程，进而拖住运行时的关闭，
/// 直到有写者出现。
fn open_regular(path: &Path, links: Links) -> Result<(File, Metadata), Unreadable> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(match links {
        Links::Follow => libc::O_NONBLOCK,
        Links::Refuse => libc::O_NOFOLLOW | libc::O_NONBLOCK,
    });
    let file = options.open(path).map_err(Unreadable::Io)?;
    let meta = file.metadata().map_err(Unreadable::Io)?;
    check_regular(&meta)?;
    Ok((file, meta))
}

/// 拒绝 `meta` 描述的东西，除非它是普通文件。
fn check_regular(meta: &Metadata) -> Result<(), Unreadable> {
    let kind = meta.file_type();
    if kind.is_file() {
        Ok(())
    } else if kind.is_symlink() {
        Err(Unreadable::Link)
    } else if kind.is_dir() {
        Err(Unreadable::Directory)
    } else {
        Err(Unreadable::Special)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::builtin::test_support::make_fifo;

    #[tokio::test]
    async fn a_fifo_in_place_of_a_checked_file_is_refused_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fifo");
        make_fifo(&path);
        let fifo = path.clone();

        // 等待写者的打开永远不会自行结束：没有东西在写。
        let opened = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || open_regular(&fifo, Links::Follow)),
        )
        .await;
        // 放行这样的打开，以免失败的测试拖住运行时。读端没有人等待时打开写端会失败：
        // 那时也没有什么要放行。
        std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .ok();

        let refused = opened.expect("the open waited for a writer").unwrap().unwrap_err();
        assert!(matches!(refused, Unreadable::Special), "{refused:?}");
    }
}
