//! 宿主自己的 zx-im：带内置聊天平台的程序，其中的 agent 还会收到宿主给的一段提示词。
//! 宿主自己的平台也这样添加，用 `Program::register_platform`；见 docs/LIBRARY.md。
//!
//! 运行：cargo run -p zx-im --example host -- --config im.toml

use std::process::ExitCode;

/// 每个对话的 agent 在其 agent 文件之外还会收到的内容。
const HOUSE_RULES: &str = "Answer in the language of the question.";

#[tokio::main]
async fn main() -> ExitCode {
    zx_im::Program::new()
        .customize(|app| app.add_prompt_section("house_rules", HOUSE_RULES))
        .run()
        .await
}
