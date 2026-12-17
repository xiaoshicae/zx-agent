//! 多个模块的测试共用的东西：FIFO，读取文件时会拒绝它，而不是等待写入者。

use std::path::Path;

/// 在 `path` 创建一个 FIFO。
pub(crate) fn make_fifo(path: &Path) {
    let status = std::process::Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo {}: {status}", path.display());
}
