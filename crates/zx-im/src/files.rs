//! 程序在磁盘上的各存储共用的部分，用于运行的状态（`StatusFiles`）与 backlog（`BacklogFiles`）：
//! 每个文件一条记录，按记录的对象命名，写法保证崩溃不会留下写了一半的记录，读写都在运行时之外进行。

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{ChatId, MessageId};

/// 记录文件的扩展名；记录先以另一个名字写入。
pub(crate) const RECORD: &str = "json";
const PARTIAL: &str = "partial";

/// 平台上一条消息的记录的文件名，不带扩展名：`<platform>.<chat>.<message>`，每部分都经过编码
/// （[`segment`]），因此不含 `.`。
pub(crate) fn message_name(platform: &str, chat: &ChatId, message: &MessageId) -> String {
    [platform, &chat.0, &message.0].map(segment).join(".")
}

/// 把 `id` 作为文件名的一部分，经过编码，使任何 ID 都不能指向别的文件：ASCII 字母、数字、`-` 与 `_`
/// 以外的字节变成 `%XX`，空的部分变成 `%`。
pub(crate) fn segment(id: &str) -> String {
    if id.is_empty() {
        return "%".to_string();
    }
    let mut encoded = String::with_capacity(id.len());
    for byte in id.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// 在运行时之外执行 `work`（它读写 `what` 的文件）：这样卷不再响应时，既不会卡住运行时，
/// 也不会卡住调用的超时。
pub(crate) async fn blocking<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| format!("reading or writing {what} stopped: {error}"))?
}

/// 创建文件 `path` 或将其清空，在 Unix 上只有所有者能读，与会话文件一样：
/// 服务在哪些聊天和线程里回答、大家在那里说了什么，不该让其他用户读到。
pub(crate) fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// 把 `record` 以 JSON 写到 `path`：先以临时名写入再改名，这样崩溃不会留下写了一半的记录。
/// 只有所有者能读（[`create_private_file`]）。
pub(crate) fn write_record(path: &Path, record: &impl Serialize) -> Result<(), String> {
    let text = serde_json::to_string(record)
        .map_err(|error| format!("cannot encode the record of {}: {error}", path.display()))?;
    let partial = path.with_extension(PARTIAL);
    create_private_file(&partial)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|error| format!("cannot write {}: {error}", partial.display()))?;
    if let Err(error) = std::fs::rename(&partial, path) {
        // 无论如何这条记录都已失败。如果删除也失败，文件会留下，读取方会跳过它。
        std::fs::remove_file(&partial).ok();
        return Err(format!(
            "cannot rename {} to {}: {error}",
            partial.display(),
            path.display()
        ));
    }
    Ok(())
}

/// 删除 `path` 中的记录；不存在的记录视为已删除。
pub(crate) fn remove_record(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot remove {}: {error}", path.display())),
    }
}

/// `path` 中的记录，是 `what` 的记录（用于报错）。
pub(crate) fn read_record<T: DeserializeOwned>(path: &Path, what: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("{} is not a {what} record: {error}", path.display()))
}

/// `dir` 中的记录，即扩展名为 [`RECORD`] 的文件，按文件名排序：
/// 其他文件都是崩溃时还没来得及改名的写入。
pub(crate) fn record_paths(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let unreadable = |error: io::Error| format!("cannot read {}: {error}", dir.display());
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let path = entry.map_err(unreadable)?.path();
        if path.extension().is_some_and(|extension| extension == RECORD) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_part_of_a_file_name_cannot_name_another_file() {
        for (id, encoded) in [
            ("C0123", "C0123"),
            ("..", "%2E%2E"),
            ("a/b", "a%2Fb"),
            ("1700000000.000100", "1700000000%2E000100"),
            ("群", "%E7%BE%A4"),
            ("", "%"),
        ] {
            assert_eq!(segment(id), encoded, "{id:?}");
        }
    }
}
