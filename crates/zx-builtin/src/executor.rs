//! 内置工具在哪里运行命令、读写文件。
//!
//! 参数、结果格式与截断都留在工具里；执行环境只负责运行命令、读文件或写文件，并说明在哪里做这些事。
//! [`LocalExecutor`] 使用本机；[`ContainerExecutor`] 在隔离的 Docker 容器里运行同样的工具。两者都用
//! bash 运行命令。
//!
//! - `local`：本机上的命令与文件
//! - `container`：一个 Docker 容器里的命令与文件
//! - `capture`：两者共用的子进程输出的有界捕获
//! - `environment`：系统提示词里关于本机的说明，以及容器的说明与它共用的部分

mod capture;
mod container;
mod environment;
mod local;

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zx_core::tools::ExecutionMode;

pub(crate) use self::capture::CAPTURE_MAX_BYTES;
pub use self::container::{
    Access, ContainerConfig, ContainerExecutor, InvalidContainerConfig, Network, UnusableWorkspace,
};
use self::environment::WORKING_DIRECTORY_LABEL;
pub use self::local::LocalExecutor;

/// 一条命令行，在 `cwd` 里用执行环境的 shell 运行：bash 工具中是模型给出的命令，搜索工具中是一段
/// POSIX 脚本。
pub struct ShellCommand<'a> {
    pub command: &'a str,
    pub cwd: &'a Path,
    pub timeout: Duration,
}

/// 一个输出流保留下来的部分：最近的字节，最多到执行环境的上限。
#[derive(Debug, Default)]
pub struct Captured {
    pub bytes: Vec<u8>,
    /// 为了不超过上限而丢弃的较早字节。
    pub dropped_bytes: usize,
}

/// 命令是怎样结束的。
#[derive(Debug)]
pub enum CommandEnd {
    Exited(i32),
    /// 被信号结束，因此没有退出码。
    Signaled,
    WaitFailed(String),
    TimedOut,
    Cancelled,
}

/// 已结束的命令。它启动的进程已在执行环境能追踪的范围内停止；见 [`Executor::run`]。
#[derive(Debug)]
pub struct CommandOutput {
    pub stdout: Captured,
    pub stderr: Captured,
    pub end: CommandEnd,
}

/// 为内置工具运行命令、读写文件。
#[async_trait]
pub trait Executor: Send + Sync {
    /// 调用能否同时运行。
    ///
    /// 内置工具声明的是它们执行环境的模式。一次只能处理一个调用的执行环境是 `Sequential`，
    /// 这样循环就不会启动一个调用、记录它已开始，结果它却要等另一个调用；如果运行在此期间被取消，
    /// 就会把它报告为未执行。默认为 `Parallel`；[`ContainerExecutor`] 是 `Sequential`。与
    /// [`Tool::execution_mode`] 一样，不能 panic。
    ///
    /// [`Tool::execution_mode`]: zx_core::tools::Tool::execution_mode
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    /// 系统提示词的 `environment` 段落里，关于这个执行环境在哪里运行一个工作在 `cwd`
    /// 的会话的命令所说的话，让模型不必花调用去查。[`LocalExecutor`] 写出本机的操作系统，
    /// [`ContainerExecutor`] 写出它的容器及隔离方式，两者都附上段落生成的时间与工作目录。
    /// 默认只写工作目录。
    ///
    /// 在建立会话时调用；此时读几个本地小文件没有问题。
    fn environment_section(&self, cwd: &Path) -> String {
        format!("{WORKING_DIRECTORY_LABEL}{}", cwd.display())
    }

    /// 用执行环境的 shell 运行 `command`，直到它退出、超时或 `cancel` 触发。内置执行环境运行
    /// `bash -c <command>`，所以无论命令在哪里运行，bash 语法都可用。
    ///
    /// 结束时，以及 future 被丢弃时，停止它启动的进程，包括后台子进程。
    /// 能停到什么程度取决于执行环境：[`LocalExecutor`] 停止命令的进程组，
    /// 所以离开进程组的子进程（`setsid`、守护进程）可能继续运行；[`ContainerExecutor`]
    /// 停止命令用户的所有进程。`Err` 表示命令无法启动；其文本是给模型看的。
    async fn run(&self, command: &ShellCommand<'_>, cancel: &CancellationToken) -> Result<CommandOutput, String>;

    /// 读取最多 `max_bytes` 的普通文件。目录、特殊文件和更大的文件都是错误，
    /// 错误文本告诉模型可以改做什么。必须响应取消的调用方让这个 future 与自己的取消令牌竞速。
    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String>;

    /// 把 `path` 处文件的内容替换为 `contents`，必要时创建该文件及缺少的上级目录。
    /// 拒绝目录与特殊文件。
    ///
    /// [`LocalExecutor`] 与 [`ContainerExecutor`] 把内容写进旧文件旁边的新文件，再改名替换到原位，
    /// 这样无论读者还是崩溃都不会看到空的或被截短的文件，写入失败时文件保持原样；
    /// 新文件保留旧文件的权限与属组。替换后不再是同一个文件的情况下，它们原地写入，
    /// 读者可能看到写了一半的内容：经过符号链接写入时、文件有多个名字或属于别的所有者时、
    /// 所在目录不接受新文件时。
    ///
    /// 写入一旦开始就必须写完，future 被丢弃时也一样（循环会丢弃被取消的运行中的调用）：
    /// 写到一半停下会让文件变空或被截短。[`LocalExecutor`] 与 [`ContainerExecutor`]
    /// 在独立的线程或任务上把它写完。因此必须响应取消的调用方在调用之前检查取消令牌，
    /// 而被丢弃的调用方无法得知写入何时结束。
    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String>;
}

/// 两个内置执行环境运行命令所用的 shell：bash 工具以它命名，搜索工具的脚本是 POSIX 的，它也能运行。
const SHELL: &str = "bash";

/// 读取目录 `path` 时的错误，附上模型可以改做什么。
fn directory_read_error(path: &Path) -> String {
    format!("{} is a directory; use bash `ls` to list it", path.display())
}

/// 写入目录 `path` 时的错误，附上模型可以改做什么。
fn directory_write_error(path: &Path) -> String {
    format!("{} is a directory; write to the path of a file instead", path.display())
}

/// `path` 既不是普通文件也不是目录时的错误。
fn special_file_error(path: &Path) -> String {
    format!(
        "{} is not a regular file; special files are not supported",
        path.display()
    )
}

/// `path` 处的文件大于 `max_bytes` 时的错误，附上模型可以改做什么。
fn over_limit_error(path: &Path, max_bytes: u64) -> String {
    format!(
        "{} is over the {max_bytes} byte limit; use bash with head, tail, or grep instead",
        path.display()
    )
}
