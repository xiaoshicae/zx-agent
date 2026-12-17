//! zx-agent 的命令行：程序 `zx-agent` 及其子命令 `run`、`chat`、`acp` 与 `sessions`，建立在库
//! `zx-agent` 之上。程序本身（`src/main.rs`）只调用 [`main`]。
//!
//! `run`、`chat` 与 `acp` 从 `zx-app` 得到 agent；`zx-app` 读取 config.toml 与 agent 文件、
//! 负责进程收尾，既不知道命令行也不知道终端；`sessions` 只用它查找会话目录。各子命令互不引用：
//!
//! - `run`、`chat`、`acp`、`sessions`：各子命令
//! - `cli`：子命令的参数
//! - `application`：子命令所依托的应用，以及它的 agent 的会话
//! - `session_file`：`--session` 的文件，run 与 chat 继续其中的会话
//! - `process`：退出码、stdout 上的 JSON 行，以及每个子命令关于信号与追踪导出要说的话
//! - `render`：调用、结果、时间与会话如何显示
//! - `test_support`，只在测试时编译：多个模块的单元测试共用的部分

mod acp;
mod application;
mod chat;
mod cli;
mod process;
mod render;
mod run;
mod session_file;
mod sessions;
#[cfg(test)]
mod test_support;

use std::process::ExitCode;

use clap::Parser;
use zx_util::stdio::eprint_line;

use self::cli::{Cli, Command};
use self::process::EXIT_USAGE;

/// 运行进程启动时的命令行，返回其退出码。结束子命令的错误（例如启动前发现的配置问题，或失败的 ACP
/// 连接）写到 stderr，并以用法错误的退出码结束；不能同时使用的参数也一样。
pub async fn main() -> ExitCode {
    let cli = match Cli::parse().checked() {
        Ok(cli) => cli,
        Err(conflict) => {
            // 与解析器显示它自己发现的冲突的方式相同，这些冲突以这个退出码结束进程。没有 stderr
            // 可写时，只靠退出码说明。
            conflict.print().ok();
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let result = match cli.command {
        Command::Run(args) => run::run(args).await,
        Command::Chat(args) => chat::run(args).await,
        Command::Sessions(args) => sessions::run(args).await,
        Command::Acp(args) => acp::run(args).await,
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            // 原因中可能引用服务器、文件或环境的内容。
            eprint_line(&format!("zx-agent: {}", render::visible(&format!("{error:#}"))));
            ExitCode::from(EXIT_USAGE)
        }
    }
}
