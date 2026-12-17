//! zx-agent 中在内核之外运行、但随内核一起发布的一切：内置工具、工具运行的地方、内置的策略与钩子、
//! 会话文件的存储，以及 MCP 客户端。`zx-agent` crate 把本 crate 再导出为 `builtin`。
//!
//! - [`tools`]：内置工具
//! - [`executor`]：内置工具在哪里运行命令、读写文件
//! - [`jsonl`]：以 JSONL 文件存放的会话，每个会话一个文件
//! - [`output_store`]：保存到文件的长工具结果，用 `read_output` 分页读取
//! - [`policy`]：内置的命令策略与规则策略
//! - [`continuation`]：续写因输出 token 上限而截断的回答的钩子
//! - [`redact`]：从工具输出中脱敏已知密钥的钩子
//! - [`images`]：在进入对话之前调整到符合模型 API 上限的图片
//! - `files`：普通文件的有界读取，从不等待 FIFO，供本机执行环境、工具分页读取的文件、脱敏与 zx-app
//!   的配置文件使用；隐藏，不属于 API，但 `tools::paging` 再导出了其中的 `Links`
//! - `calendar`：公历日期，用于文件名与提示词里显示的时间
//! - [`mcp`]：外部 MCP 服务器的工具；feature `mcp`，默认开启
//! - `test_support`，只在 Unix 上测试时编译：测试放在需要文件之处的 FIFO

// 各模块通过这些 crate 根路径称呼模型层与共用的辅助。
use zx_ai as ai;
use zx_util::{fs, sync, text, time};

mod calendar;
pub mod continuation;
pub mod executor;
#[doc(hidden)]
pub mod files;
pub mod images;
pub mod jsonl;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod output_store;
pub mod policy;
pub mod redact;
#[cfg(all(test, unix))]
mod test_support;
pub mod tools;
