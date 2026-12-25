//! 内置工具（pi: coding-agent/src/core/tools）。每个工具把参数读进自己的 `Args`，类型表达不了的检查写在
//! `Args::parse` 中：在策略与审批之前于 `validate_arguments` 中检查一次，在宿主可能直接调用的
//! `execute` 中再检查一次。
//!
//! - `bash`：运行 shell 命令
//! - `read`、`write` 与 `edit`：分页读取文件、写入整个文件、替换确切文本；`edit_text` 负责替换，
//!   `patch` 是改动的补丁，`mutation` 是让每个文件一次只改一处的队列
//! - `search`：`grep`、`find` 与 `ls`
//! - `truncate`：每个工具的输出都要遵守的上限
//! - `paging`：工具一次返回一页的文本，以及为此读取的本机文件

mod bash;
mod edit;
mod edit_text;
mod mutation;
pub mod paging;
mod patch;
mod read;
mod search;
pub mod truncate;
mod write;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use zx_core::tools::{Tool, ToolContext};

pub use self::bash::BashTool;
pub use self::edit::EditFileTool;
pub use self::mutation::FileMutationQueue;
pub use self::read::ReadFileTool;
pub use self::search::{FindTool, GrepTool, LsTool};
pub use self::write::WriteFileTool;
use crate::builtin::executor::Executor;

/// 内置 shell 工具的名字。
pub const BASH: &str = "bash";
/// 内置读文件工具的名字。
pub const READ_FILE: &str = "read_file";
/// 替换文件中文本的内置工具的名字。
pub const EDIT_FILE: &str = "edit_file";
/// [`EDIT_FILE`] 结果详情中（以及 [`WRITE_FILE`] 替换了文本文件时其结果详情中）
/// 存放改动的统一格式补丁的键，供前端显示改了什么。
pub const PATCH_DETAIL: &str = "patch";
/// 创建或覆盖文件的内置工具的名字。
pub const WRITE_FILE: &str = "write_file";
/// 搜索文件内容的内置工具的名字。
pub const GREP: &str = "grep";
/// 按 glob 查找文件的内置工具的名字。
pub const FIND: &str = "find";
/// 列出目录的内置工具的名字。
pub const LS: &str = "ls";
/// 在已保存的工具结果中接着读的内置工具的名字：
/// [`ReadOutputTool`](crate::builtin::output_store::ReadOutputTool)，它与保存长结果的钩子一同提供。
pub const READ_OUTPUT: &str = "read_output";

/// 通过执行环境运行命令或读写文件的工具：[`executor_tools`] 构建的那些名字。
pub const EXECUTOR_TOOL_NAMES: &[&str] = &[BASH, READ_FILE, EDIT_FILE, WRITE_FILE, GREP, FIND, LS];

/// edit_file 能编辑、read_file 默认能读取的最大文件：对任何源文件都够用，远超一次调用能显示的量。
pub const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// 按给定顺序、不重复地构建 `names` 中列出的 [`EXECUTOR_TOOL_NAMES`] 工具，它们通过 `executor`
/// 运行命令和读写文件，`executor` 也决定命令不能看到什么（见 [`LocalExecutor::hidden_env`]）。
/// edit_file 与 write_file 在 `queue` 中按文件排队等候，
/// 其他会话的工具可以共用这个队列来与它们协调。除非调用自己设置超时，bash 在 `bash_timeout`
/// 后停止命令。错误：不在 [`EXECUTOR_TOOL_NAMES`] 中的名字，以及为零的
/// `bash_timeout`（它会立刻停止每条命令）。
///
/// [`LocalExecutor::hidden_env`]: crate::builtin::executor::LocalExecutor::hidden_env
pub fn executor_tools(
    names: &[String],
    bash_timeout: Duration,
    executor: &Arc<dyn Executor>,
    queue: &Arc<FileMutationQueue>,
) -> Result<Vec<Arc<dyn Tool>>> {
    anyhow::ensure!(!bash_timeout.is_zero(), "the bash timeout must be greater than zero");
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() || tools.iter().any(|tool| tool.name() == name) {
            continue;
        }
        let tool: Arc<dyn Tool> = match name {
            BASH => Arc::new(BashTool {
                default_timeout: bash_timeout,
                max_timeout: bash_timeout.max(bash::MAX_TIMEOUT),
                executor: Arc::clone(executor),
            }),
            READ_FILE => Arc::new(ReadFileTool {
                executor: Arc::clone(executor),
                max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            }),
            EDIT_FILE => Arc::new(EditFileTool {
                executor: Arc::clone(executor),
                queue: Arc::clone(queue),
            }),
            WRITE_FILE => Arc::new(WriteFileTool {
                executor: Arc::clone(executor),
                queue: Arc::clone(queue),
            }),
            GREP => Arc::new(GrepTool {
                executor: Arc::clone(executor),
            }),
            FIND => Arc::new(FindTool {
                executor: Arc::clone(executor),
            }),
            LS => Arc::new(LsTool {
                executor: Arc::clone(executor),
            }),
            other => bail!("unknown tool {other:?}; available: {}", EXECUTOR_TOOL_NAMES.join(", ")),
        };
        tools.push(tool);
    }
    Ok(tools)
}

/// 把 `args` 解析为工具的参数类型；错误会告诉模型哪里不对。公开但不属于 API：装配的 read_skill
/// 与 zx-im 的会话工具用到它。
#[doc(hidden)]
pub fn parse_args<'de, T: Deserialize<'de>>(args: &'de Value) -> Result<T, String> {
    T::deserialize(args).map_err(|e| e.to_string())
}

/// 模型写的路径，已按 [`path_text`] 读取。
#[derive(Deserialize)]
#[serde(try_from = "String")]
struct ToolPath(String);

impl TryFrom<String> for ToolPath {
    type Error = String;

    fn try_from(raw: String) -> Result<Self, String> {
        path_text(&raw).map(|path| Self(path.to_string()))
    }
}

/// 模型写成 `raw` 的路径：去掉首尾空白，并去掉有些模型加在路径前的 `@`。什么都不剩时报错。
fn path_text(raw: &str) -> Result<&str, String> {
    let raw = raw.trim();
    let path = raw.strip_prefix('@').unwrap_or(raw);
    if path.is_empty() {
        return Err("path is empty".to_string());
    }
    Ok(path)
}

/// 文本工具在文件开头多大范围内查找 NUL 字节；NUL 字节表示二进制文件。
const BINARY_SNIFF_BYTES: usize = 8192;

/// `bytes` 的开头是否像二进制文件；文本工具拒绝二进制文件。
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_SNIFF_BYTES).any(|&b| b == 0)
}

/// 被调用的取消中止的读取所报的错误；装配的 read_skill 也用它。
pub(crate) const READ_CANCELLED: &str = "the read was cancelled";

/// 执行 `operation`，除非调用先被取消。公开但不属于 API：装配的 read_skill 与 zx-im
/// 的会话工具用到它。
#[doc(hidden)]
pub async fn unless_cancelled<T>(ctx: &ToolContext, operation: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => None,
        value = operation => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use zx_core::tools::Effects;

    use super::*;
    use crate::builtin::executor::LocalExecutor;

    fn local() -> Arc<dyn Executor> {
        Arc::new(LocalExecutor::default())
    }

    fn names(tools: &[Arc<dyn Tool>]) -> Vec<&str> {
        tools.iter().map(|tool| tool.name()).collect()
    }

    #[test]
    fn builds_tools_in_order_without_duplicates_or_blanks() {
        let requested = ["read_file", " bash ", "read_file", ""].map(String::from);
        let tools = executor_tools(&requested, Duration::from_secs(5), &local(), &Arc::default()).unwrap();
        assert_eq!(names(&tools), ["read_file", "bash"]);
    }

    #[test]
    fn every_executor_tool_name_builds_its_tool() {
        let requested: Vec<String> = EXECUTOR_TOOL_NAMES.iter().map(ToString::to_string).collect();
        let tools = executor_tools(&requested, Duration::from_secs(5), &local(), &Arc::default()).unwrap();
        assert_eq!(names(&tools), EXECUTOR_TOOL_NAMES);
        // 其余的不改状态：执行前不记录开始，崩溃后也不报告为可能已执行。
        let changing = tools.iter().filter(|tool| tool.effects() == Effects::SideEffects);
        let changing: Vec<&str> = changing.map(|tool| tool.name()).collect();
        assert_eq!(changing, [BASH, EDIT_FILE, WRITE_FILE]);
    }

    #[test]
    fn rejects_unknown_tool_names() {
        // read_output 读取钩子保存的结果，不通过执行环境。
        for name in ["curl", READ_OUTPUT] {
            let error = executor_tools(&[name.to_string()], Duration::from_secs(5), &local(), &Arc::default())
                .err()
                .unwrap()
                .to_string();
            assert!(error.starts_with(&format!("unknown tool {name:?}")), "{error}");
        }
    }

    #[test]
    fn a_bash_timeout_of_zero_is_refused() {
        let error = executor_tools(&["bash".to_string()], Duration::ZERO, &local(), &Arc::default())
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "the bash timeout must be greater than zero");
    }

    #[test]
    fn bash_gets_the_default_timeout_and_keeps_the_larger_maximum() {
        let tools = executor_tools(&["bash".to_string()], Duration::from_secs(7), &local(), &Arc::default()).unwrap();
        let description = tools[0].definition().description;
        assert!(
            description.contains("after 7s unless timeoutSecs is set (max 600s)"),
            "{description}"
        );
    }
}
