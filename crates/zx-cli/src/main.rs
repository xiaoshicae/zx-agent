//! `zx-agent` 命令。代码全在库 `zx_cli` 中。

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    zx_cli::main().await
}
