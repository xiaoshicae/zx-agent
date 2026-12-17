//! 程序 `zx-im`。代码都在库 `zx_im` 里。

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    zx_im::main().await
}
