//! 只有本程序的测试才能有、且每个测试都用到的部分；其余共用的部分在 `zx-testing` crate 中，
//! 运行程序用 `zx_testing::program`。Cargo 只把编译出的 `zx-agent` 的路径交给它所在包自己的测试。
//! 伪终端需要 libc，且只有其中两个测试用到，放在 `pty.rs` 中。

use std::path::Path;

use zx_testing::program::{self, Home};

/// 编译出的 `zx-agent`，在 `cwd` 中以 zx-agent 主目录 `home` 启动，与开发者的环境隔离，与
/// [`program::command`] 启动程序的方式相同。
pub(crate) fn zx_agent_in(cwd: &Path, home: Home<'_>) -> tokio::process::Command {
    program::command(Path::new(env!("CARGO_BIN_EXE_zx-agent")), cwd, home)
}
