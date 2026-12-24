//! 工作区各个包的集成测试共用的辅助，以库的形式提供：包在 `[dev-dependencies]` 中列出它，测试以
//! `zx_testing::…` 使用。crate 自己的单元测试不用它：那样会看到被测 crate 的第二份副本。
//! 这里是索引；每个辅助的用法见它自己的文档。
//!
//! 以下模块的辅助在这里以测试使用的名字再导出。每个模块只使用列在它前面的模块，用到时在括号里写明：
//! - `records`：测试写入的消息（[`tool_call_block`]、[`tool_call`]、[`tool_call_answer`]、
//!   [`answer_reporting`]、[`note`]、[`custom_type`]、[`summary_json`]、[`summary_of_the_source`]），
//!   附在消息里的图片（[`ONE_PIXEL_PNG`]），以及读回的内容：[`summarize`]、[`request_ids`]、
//!   [`replayed_requests`]、[`json_lines`]、[`read_lines`]
//! - `stand_ins`：真实部件的替身：[`EchoTool`]；[`NotifyingProvider`]，请求开始时发出通知；
//!   [`EditingProvider`]，改写回答；以及 [`hook_context`] 与 [`tool_context`]，用于直接调用钩子或工具
//! - `sessions`：测试的会话从哪里来（[`Start`]、[`Seed`]、[`seeded_session`]），
//!   包括只有内核才会写的记录，例如崩溃留下的那些（[`Seed::append_record`]、
//!   [`Seed::record_tool_call_started`]），以及会话保存在哪里：[`TestStore`] 与
//!   [`refuse_every_record`]；测试读回存储中的会话（[`StoredSession`]）；以及会话文件（feature
//!   `jsonl` 下的 `create_session_file`、`open_session_file`，与 [`read_session_file`]）和头部
//!   （[`header`]、[`header_in`]）
//! - `runner`（sessions）：驱动会话：[`driven`]、[`driven_in`]、[`driven_by`] 由带默认值的角色
//!   （[`config`]、[`test_limits`]、[`fast_retry`]）给出 [`Driven`]，它把每次运行读到结束、收集事件，
//!   并由 [`Approver`] 回答运行的审批请求；简写 [`run_prompt`]、[`run_prompt_with`]、
//!   [`run_approved`]；以及 [`take_queued_inputs`]
//!
//! 等待最多 [`WAIT`]；没有事件可等时用 [`eventually`]。
//!
//! 以下模块由测试按路径引用，因为它们之间有重名：
//! - [`http`]：几个假服务器共用的骨架：每条连接回答一个请求的 HTTP 服务器、它们收到的调用与预先编排的
//!   回答、WebSocket 连接，以及一个从不应答的监听器
//! - [`mock_server`]（http）：本地的假模型服务（[`MockServer`](mock_server::MockServer)）：SSE、HTTP 错误、
//!   发出部分数据后停住或在得到通知时结束的流，以及等待一定数量的请求
//! - [`fake_mcp`]（http）：按规范编写、不用 rmcp 的 MCP 服务器；它可以重启（丢失会话），
//!   也可以停机一段时间
//! - [`fake_slack`]、[`fake_feishu`]（http）：假的聊天平台
//! - [`fake_proxy`]（http）：转发请求、打开隧道的 HTTP 代理，记录被要求的内容及凭据
//! - `docker`（只在 Unix 上）：容器测试用的假 `docker` 程序，以及对真实 Docker 的测试用的镜像、工作区与查询
//! - [`program`]：测试运行的程序，例如编译出的 `zx-agent` 或 `zx-im`：
//!   在开发者环境之外启动它的命令、测试给它的 zx-agent 主目录、它如何结束，以及它留下了什么；它的
//!   [`stdout`]、[`stderr`] 与 [`signal`] 在这里再导出
//!
//! 其他位置：编排好的模型 `FauxProvider`（`crates/zx-ai/src/faux.rs`；用它的 crate 在自己的
//! `[dev-dependencies]` 里打开 `zx-ai` 的 feature `testing`）；不用文件的会话存储 `MemoryStore`；
//! 只有程序的测试才能有的东西（`crates/zx-cli/tests/common/`：编译出的 `zx-agent`，以及 `pty.rs`
//! 中的伪终端）；运行聊天通道（`crates/zx-im/tests/common/im.rs`）；以及单元测试自己的
//! 辅助，在所属模块的 `test_support.rs` 里。

use std::time::Duration;

#[cfg(unix)]
pub mod docker;
pub mod fake_feishu;
pub mod fake_mcp;
pub mod fake_proxy;
pub mod fake_slack;
pub mod http;
pub mod mock_server;
pub mod program;
mod records;
mod runner;
mod sessions;
mod stand_ins;

/// 测试等待那些只有出了故障才不会到来的东西（请求、事件、消息、假服务器的客户端）的时长，
/// 足够慢速机器上的程序开始服务、容器被删除。等到这个时长即判测试失败。
pub const WAIT: Duration = Duration::from_secs(20);

/// `ready` 是否在 [`WAIT`] 内成立。给没有事件可等的东西用，例如文件、子进程与容器：两次检查之间停 10
/// 毫秒，不占满一个线程。
pub async fn eventually(mut ready: impl FnMut() -> bool) -> bool {
    let checking = async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, checking).await.is_ok()
}

#[cfg(unix)]
pub use self::program::signal;
pub use self::program::{stderr, stdout};
pub use self::records::{
    ONE_PIXEL_PNG, answer_reporting, custom_type, json_lines, note, read_lines, replayed_requests, request_ids,
    summarize, summary_json, summary_of_the_source, tool_call, tool_call_answer, tool_call_block,
};
pub use self::runner::{
    Approver, Driven, config, driven, driven_by, driven_in, fast_retry, run_approved, run_prompt, run_prompt_with,
    take_queued_inputs, test_limits,
};
pub use self::sessions::{
    Seed, Start, StoredSession, TestStore, header, header_in, read_session_file, refuse_every_record, seeded_session,
};
#[cfg(feature = "jsonl")]
pub use self::sessions::{create_session_file, open_session_file};
pub use self::stand_ins::{EchoTool, EditingProvider, NotifyingProvider, hook_context, tool_context};
