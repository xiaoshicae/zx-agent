//! 写到 stdout 与 stderr 的行，与 `println!`、`eprintln!` 不同，流关闭时不 panic。

use std::io::Write;

/// 在 stdout 上输出 `text` 和换行；与 `println!` 不同，stdout 关闭时不 panic。这是同步写入，在
/// async 代码里也一样：只有一行，写到终端、管道或文件。
pub fn print_line(text: &str) {
    let mut out = std::io::stdout().lock();
    // stdout 关闭了（例如消费方或日志收集器已退出），就没有人可以报告了；程序继续运行，
    // 退出码仍然说明它是怎样结束的。
    let _ = writeln!(out, "{text}").and_then(|()| out.flush());
}

/// 在 stderr 上输出 `text` 和换行；与 `eprintln!` 不同，stderr 关闭时不 panic。与 [`print_line`]
/// 一样是同步写入。
pub fn eprint_line(text: &str) {
    // 丢弃，理由同 `print_line`。
    let _ = writeln!(std::io::stderr().lock(), "{text}");
}
