//! 一个 Docker 容器里的命令与文件，与本机隔离。
//!
//! 容器就是沙箱，agent 在里面可以做它的用户能做的事：默认情况下工作区与容器自己的文件可写，网络是
//! Docker 默认的 bridge。隔离墙始终保留：没有特权模式、没有 Docker socket、不共享宿主机的网络或 PID
//! 命名空间、没有 capability、不继承 agent 的环境变量。更严格的沙箱（只读的工作区或根文件系统、
//! 没有网络）通过设置开启。容器的 PID 1 读取执行环境持有的、附着的 `docker run` 客户端的 stdin。
//! 丢弃执行环境会杀死客户端，agent 死掉时管道也会关闭；两种情况下容器都会被删除（`--rm`）。
//!
//! 命令以非 root 用户运行，而 PID 1 及其 `cat` 以没有 capability 的 root 运行。每条命令前后，
//! 以命令用户身份运行一次清扫，杀死该用户拥有的所有进程（`kill -1`）：用 `setsid`
//! 离开进程组的子进程也会被停止，停止哪些进程不由命令能写的任何东西决定，而维持容器存活的 root
//! 进程收不到信号。由于清扫也会停止并发的调用，执行环境一次只运行一条命令、一次读文件或一次写文件。
//!
//! - `config`：容器怎样启动、怎样描述：它的设置与检查（以及启动时对工作区的发现）、它的网络，
//!   以及描述它的提示词段落
//! - `scripts`：在容器里运行的 shell 脚本，以及它们回应的退出码

mod config;
mod scripts;

use std::ffi::OsStr;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;
use zx_core::tools::ExecutionMode;

pub use self::config::{Access, ContainerConfig, InvalidContainerConfig, Network, UnusableWorkspace};
use self::config::{Platform, check_workspace, container_section, parse_platform};
use self::scripts::{
    EXIT_DENIED, EXIT_DIRECTORY, EXIT_INCOMPLETE, EXIT_MISSING, EXIT_NO_DIRECTORY, EXIT_SPECIAL, PROBE, PROBE_MISSING,
    PROBE_NO_WORKSPACE, PROBE_READ_ONLY, PROBE_READ_ONLY_WORKSPACE, PROBE_ROOT, READ, RUN, SWEEP, WRITE,
};
use super::capture::{Capture, await_end, collect};
use super::{
    Captured, CommandEnd, CommandOutput, Executor, SHELL, ShellCommand, directory_read_error, directory_write_error,
    over_limit_error, special_file_error,
};
use crate::builtin::text::clip;

/// 容器启动期间两次就绪探测之间的间隔。
const START_POLL: Duration = Duration::from_millis(100);
/// 一次就绪探测的最长等待时间。
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// 一次清扫命令用户进程的最长等待时间。
const SWEEP_TIMEOUT: Duration = Duration::from_secs(10);
/// PID 1 及其 `cat` 运行所用的用户：没有 capability 的 root，这样命令（不能以 root 运行）
/// 就无法向维持容器存活的进程发信号。
const KEEPER_USER: &str = "0:0";

/// `docker exec` 在哪里运行调用：客户端程序、容器与命令用户。
#[derive(Clone)]
struct Target {
    docker: PathBuf,
    name: String,
    user: String,
}

/// 脚本是否读取其标准输入。
#[derive(Clone, Copy)]
enum Input {
    Closed,
    /// 打开供调用方写入：`docker exec --interactive`。
    Piped,
}

impl Target {
    /// `docker exec [--interactive] --user <user> [--workdir <dir>] <container> sh -c <script> <label> <arguments...>`。
    fn exec<I, S>(&self, workdir: Option<&Path>, input: Input, script: &str, label: &str, arguments: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = docker(&self.docker);
        command.arg("exec");
        if let Input::Piped = input {
            command.arg("--interactive").stdin(Stdio::piped());
        }
        command.args(["--user", &self.user]);
        if let Some(workdir) = workdir {
            command.arg("--workdir").arg(workdir);
        }
        command
            .arg(&self.name)
            .args(["sh", "-c", script, label])
            .args(arguments);
        command
    }

    /// 杀死命令用户的所有进程（见 `SWEEP`）。失败时它们会一直运行，直到容器随 agent 一起被删除。
    async fn sweep(&self) {
        let mut command = self.exec(None, Input::Closed, SWEEP, "zx-agent-sweep", std::iter::empty::<&str>());
        command.stdout(Stdio::null()).stderr(Stdio::null());
        // 清扫失败或没有及时结束时，进程的去留如上所述。
        let _ = tokio::time::timeout(SWEEP_TIMEOUT, command.status()).await;
    }
}

/// 在一个容器里运行命令、读写文件，容器的寿命与这个值相同。命令用镜像里的 `bash` 运行，
/// 启动时会检查它是否存在。
pub struct ContainerExecutor {
    target: Target,
    /// 启动容器所用的设置，容器的提示词段落据此描述它。
    config: ContainerConfig,
    /// 挂载在相同路径。
    workspace: PathBuf,
    platform: Platform,
    /// 一次只由一条命令、一次读文件或一次写文件取得，因为清扫会停止命令用户的所有进程。
    /// 与那些比发起它们的调用活得更久、又必须像其他调用一样排队的任务共享（`Arc`）：
    /// 被丢弃的运行的清理，以及一旦开始就要写完的文件写入。
    turn: Arc<tokio::sync::Mutex<()>>,
    /// 附着的 `docker run` 客户端：它打开的 stdin 维持容器运行，丢弃时杀死它会删除容器。
    _client: Child,
    /// 排空客户端的错误输出，让它永远不会因管道写满而阻塞。
    _client_stderr: Capture,
}

impl ContainerExecutor {
    /// 等待新容器开始接受命令的最长时间。
    pub const START_TIMEOUT: Duration = Duration::from_secs(60);

    /// 用 `config` 启动一个容器，把 `workspace` 挂载在相同路径，并检查它能运行命令。
    /// 以下情况失败并删除容器：设置无效（[`ContainerConfig::validate`]，结果中带有它的错误）、
    /// 工作区不是 Docker 能挂载的绝对路径、Docker 无法运行、镜像不在本地、容器在
    /// [`Self::START_TIMEOUT`] 内不接受命令、镜像缺少必需的程序、命令会以 root 运行，
    /// 或者命令用户无法使用工作区（[`UnusableWorkspace`]，结果中同样带有它）。
    ///
    /// 工作区里的一切在容器内都可读，使用 [`Access::ReadWrite`] 时还可修改，
    /// 所以容器不能读取或修改的文件（例如会话文件）要放在别处。
    pub async fn start(config: ContainerConfig, workspace: &Path) -> Result<Self> {
        config.validate()?;
        check_workspace(workspace)?;
        let name = format!("zx-agent-{}", uuid::Uuid::new_v4().simple());
        let target = Target {
            docker: config.docker.clone(),
            name: name.clone(),
            user: config.user.clone(),
        };
        let mut command = docker(&config.docker);
        command
            .args(run_args(&config, workspace, &name))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut client = command
            .spawn()
            .with_context(|| format!("cannot run {}; is Docker installed?", config.docker.display()))?;
        let stderr = Capture::spawn(client.stderr.take());
        let started = Instant::now();
        let platform = loop {
            if let Some(status) = client.try_wait().context("cannot check the docker run client")? {
                bail!(
                    "docker run exited ({status}) before the container started: {}",
                    text(&stderr.finish().await.bytes)
                );
            }
            let reason = match probe(&target, &config, workspace).await {
                Probe::Ready(platform) => break platform,
                Probe::Unusable(reason) => bail!("container image {} cannot be used: {reason}", config.image),
                Probe::Workspace(problem) => return Err(problem.into()),
                Probe::NotReady(reason) => reason,
            };
            ensure!(
                started.elapsed() < Self::START_TIMEOUT,
                "container {name} did not accept commands within {:?}: {reason}",
                Self::START_TIMEOUT
            );
            tokio::time::sleep(START_POLL).await;
        };
        Ok(Self {
            target,
            config,
            workspace: workspace.to_path_buf(),
            platform,
            turn: Arc::new(tokio::sync::Mutex::new(())),
            _client: client,
            _client_stderr: stderr,
        })
    }

    /// 容器的名字，例如用来在 `docker ps` 里找到它。
    pub fn name(&self) -> &str {
        &self.target.name
    }
}

/// 一次读文件或写文件的最长等待时间：否则在检查之后换进来的 FIFO 会让它阻塞。
const FILE_TIMEOUT: Duration = Duration::from_secs(30);

/// 在 [`FILE_TIMEOUT`] 内运行对 `path` 执行 `verb`（`read` 或 `write`）的文件脚本 `command`。
/// `transfer` 从启动的脚本上取得所需的管道，经由它们传送文件的字节；
/// 之后收集脚本的退出状态与错误输出。返回该状态、`transfer` 的返回值与错误输出。
///
/// 在此期间调用方持有执行环境的轮次：为命令做的清扫也会停止这个脚本。
async fn file_script<T, F>(
    mut command: Command,
    verb: &str,
    path: &Path,
    transfer: impl FnOnce(&mut Child) -> F,
) -> Result<(ExitStatus, T, Vec<u8>), String>
where
    F: Future<Output = Result<T, String>>,
{
    command.stderr(Stdio::piped());
    let script = async {
        let mut child = command.spawn().map_err(|e| format!("cannot start docker exec: {e}"))?;
        let stderr = Capture::spawn(child.stderr.take());
        let moved = transfer(&mut child).await?;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("cannot {verb} {}: {e}", path.display()))?;
        Ok((status, moved, stderr.finish().await.bytes))
    };
    tokio::time::timeout(FILE_TIMEOUT, script).await.map_err(|_| {
        format!(
            "cannot {verb} {} in the container: took longer than {FILE_TIMEOUT:?}",
            path.display()
        )
    })?
}

/// 用写入脚本 `command` 把 `contents` 写到 `path`，方式如 [`Executor::write_file`]
/// 对这个执行环境的描述。在此期间调用方持有执行环境的轮次。
async fn write_script(command: Command, path: &Path, contents: &[u8]) -> Result<(), String> {
    let write = |child: &mut Child| {
        let stdin = child.stdin.take();
        async move {
            if let Some(mut stdin) = stdin {
                // 拒绝该路径的脚本不读取输入就退出；它的状态说明了原因。
                if let Err(error) = stdin.write_all(contents).await
                    && error.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(format!("cannot write {}: {error}", path.display()));
                }
                // 丢弃 stdin 即关闭它，从而结束 `cat`。
            }
            Ok(())
        }
    };
    let (status, (), stderr) = file_script(command, "write", path, write).await?;
    match status.code() {
        Some(0) => Ok(()),
        Some(EXIT_DIRECTORY) => Err(directory_write_error(path)),
        Some(EXIT_SPECIAL) => Err(special_file_error(path)),
        Some(EXIT_NO_DIRECTORY) => Err(format!(
            "cannot create the directory of {} in the container: {}",
            path.display(),
            text(&stderr)
        )),
        Some(EXIT_INCOMPLETE) => Err(format!(
            "cannot write {}: not all of its contents reached the container; the file was not changed",
            path.display()
        )),
        _ => Err(format!(
            "cannot write {} in the container: {}",
            path.display(),
            text(&stderr)
        )),
    }
}

/// 因运行先被取消而从未启动的命令的结果。
fn not_started() -> CommandOutput {
    CommandOutput {
        stdout: Captured::default(),
        stderr: Captured::default(),
        end: CommandEnd::Cancelled,
    }
}

#[async_trait]
impl Executor for ContainerExecutor {
    /// 一次一个调用：见 `turn`。
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    /// 容器：启动时报告的系统、镜像、工作目录以及命令能否修改它、命令用户、网络，
    /// 以及容器自己的哪些文件可写。
    fn environment_section(&self, cwd: &Path) -> String {
        container_section(&self.config, &self.workspace, &self.platform, cwd)
    }

    async fn run(&self, request: &ShellCommand<'_>, cancel: &CancellationToken) -> Result<CommandOutput, String> {
        // 在 `cleanup` 之前声明，这样被丢弃的运行要等清理任务排进下一个轮次之后才释放自己的轮次。
        let _turn = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(not_started()),
            turn = self.turn.lock() => turn,
        };
        // 之前被丢弃的运行可能留下了进程，对它们的清扫还在排队。
        self.target.sweep().await;
        // 命令从不继承 agent 的环境变量，所以没有什么要对它们隐藏。
        let mut command = self.target.exec(
            Some(request.cwd),
            Input::Closed,
            RUN,
            "zx-agent-run",
            [SHELL, request.command],
        );
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|e| format!("cannot start docker exec: {e}"))?;
        let cleanup = Cleanup {
            executor: self,
            armed: true,
        };
        let stdout = Capture::spawn(child.stdout.take());
        let stderr = Capture::spawn(child.stderr.take());
        let end = await_end(&mut child, request.timeout, cancel).await;
        // 正常退出后也清扫：后台子进程随命令一起结束，包括自己开了新会话的子进程。
        cleanup.finish().await;
        Ok(collect(&mut child, stdout, stderr, end).await)
    }

    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        let limit = max_bytes.saturating_add(1);
        let limit_text = limit.to_string();
        let mut command = self.target.exec(
            None,
            Input::Closed,
            READ,
            "zx-agent-read",
            [path.as_os_str(), OsStr::new(&limit_text)],
        );
        command.stdout(Stdio::piped());
        let read = |child: &mut Child| {
            let stdout = child.stdout.take();
            async move {
                let mut bytes = Vec::new();
                if let Some(stdout) = stdout {
                    stdout
                        .take(limit)
                        .read_to_end(&mut bytes)
                        .await
                        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                }
                Ok(bytes)
            }
        };
        let (status, bytes, stderr) = {
            let _turn = self.turn.lock().await;
            file_script(command, "read", path, read).await?
        };
        match status.code() {
            // 放不进 u64 的长度超过任何上限。
            Some(0) if u64::try_from(bytes.len()).is_ok_and(|read| read <= max_bytes) => Ok(bytes),
            Some(0) => Err(over_limit_error(path, max_bytes)),
            Some(EXIT_DIRECTORY) => Err(directory_read_error(path)),
            Some(EXIT_MISSING) => Err(format!("cannot read {}: no such file in the container", path.display())),
            Some(EXIT_SPECIAL) => Err(special_file_error(path)),
            Some(EXIT_DENIED) => Err(format!(
                "cannot read {}: permission denied in the container",
                path.display()
            )),
            _ => Err(format!(
                "cannot read {} in the container: {}",
                path.display(),
                text(&stderr)
            )),
        }
    }

    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String> {
        let length = contents.len().to_string();
        let mut command = self.target.exec(
            None,
            Input::Piped,
            WRITE,
            "zx-agent-write",
            [path.as_os_str(), OsStr::new(&length)],
        );
        command.stdout(Stdio::null());
        let turn = Arc::clone(&self.turn);
        let target = path.to_path_buf();
        // 在这里等待，但这个 future 被丢弃时（被取消的运行会丢弃它的调用）不中止：
        // 脚本原地写入时会先截断文件再写，在中间停下会让文件变空或被截短。所以写入独自运行到结束，
        // 像任何调用一样占用执行环境的轮次，并受写入允许的时长限制。
        let writing = tokio::spawn(async move {
            let _turn = turn.lock_owned().await;
            write_script(command, &target, &contents).await
        });
        match writing.await {
            Ok(written) => written,
            // 任务 panic 了，或者运行时在它结束前关闭了。
            Err(error) => Err(format!(
                "cannot write {} in the container: the write did not run to its end: {error}",
                path.display()
            )),
        }
    }
}

/// 在命令结束时清扫命令用户的进程，包括运行的 future 在命令结束前被丢弃的情况。
struct Cleanup<'a> {
    executor: &'a ContainerExecutor,
    armed: bool,
}

impl Cleanup<'_> {
    async fn finish(mut self) {
        self.armed = false;
        self.executor.target.sweep().await;
    }
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        // 生成 Tokio 任务需要运行时；没有运行时，就只有容器随 agent 删除这一种清理，
        // 而且下一条命令自己的清扫无论如何都会先执行。
        if !self.armed || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let target = self.executor.target.clone();
        let turn = Arc::clone(&self.executor.turn);
        // 清扫必须比被丢弃的运行活得更久，所以不等待它。它像调用一样排队取得轮次：
        // 被丢弃的运行紧接着这个 guard 释放锁，于是清扫永远不会停止之后才开始的命令。
        tokio::spawn(async move {
            let _turn = turn.lock_owned().await;
            target.sweep().await;
        });
    }
}

enum Probe {
    Ready(Platform),
    /// 镜像无法使用；重试也没用。
    Unusable(String),
    /// 命令用户无法使用工作区；重试同样没用。
    Workspace(UnusableWorkspace),
    /// 容器还没有开始接受命令。
    NotReady(String),
}

async fn probe(target: &Target, config: &ContainerConfig, workspace: &Path) -> Probe {
    let mut command = target.exec(
        None,
        Input::Closed,
        PROBE,
        "zx-agent-probe",
        [
            OsStr::new(SHELL),
            workspace.as_os_str(),
            OsStr::new(match config.workspace_access {
                Access::ReadWrite => "rw",
                Access::ReadOnly => PROBE_READ_ONLY,
            }),
        ],
    );
    let output = match tokio::time::timeout(PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return Probe::NotReady(format!("cannot start docker exec: {e}")),
        Err(_) => {
            return Probe::NotReady(format!("docker exec did not answer within {PROBE_TIMEOUT:?}"));
        }
    };
    match output.status.code() {
        Some(0) => Probe::Ready(parse_platform(&String::from_utf8_lossy(&output.stdout))),
        Some(PROBE_ROOT | PROBE_MISSING) => Probe::Unusable(text(&output.stderr)),
        Some(PROBE_NO_WORKSPACE) => Probe::Workspace(UnusableWorkspace::Unreadable {
            user: config.user.clone(),
            workspace: workspace.to_path_buf(),
        }),
        Some(PROBE_READ_ONLY_WORKSPACE) => Probe::Workspace(UnusableWorkspace::Unwritable {
            user: config.user.clone(),
            workspace: workspace.to_path_buf(),
        }),
        _ => Probe::NotReady(text(&output.stderr)),
    }
}

/// 一条 Docker 客户端命令：没有 stdin，丢弃时被杀死，并且在自己的进程组里，
/// 这样终端发给前台进程组的信号只会到达 agent，由 agent 决定停止什么。（还观察到 `docker run`
/// 客户端自己收到 SIGINT 时会继续运行。）
fn docker(program: &Path) -> Command {
    let mut command = Command::new(program);
    command.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

/// `docker run` 名为 `name`、挂载 `workspace` 的容器的参数；客户端保持附着，让它的 stdin
/// 把容器的寿命与 agent 绑在一起。
fn run_args(config: &ContainerConfig, workspace: &Path, name: &str) -> Vec<String> {
    // 每项设置都写出名字，这样容器新增的设置必须在这里安排。
    let ContainerConfig {
        image,
        // 运行这条命令的客户端，不是它的参数。
        docker: _,
        workspace_access,
        rootfs_access,
        network,
        // 命令在每次 `docker exec` 时指定用户；PID 1 以 `KEEPER_USER` 运行。
        user: _,
        memory,
        pids_limit,
        label,
    } = config;
    let workspace = workspace.display().to_string();
    let mut args: Vec<String> = [
        "run",
        "--interactive",
        "--rm",
        "--init",
        "--sig-proxy=false",
        "--pull",
        "never",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
    ]
    .map(String::from)
    .into();
    args.extend(["--network".into(), network.to_string()]);
    if *rootfs_access == Access::ReadOnly {
        args.extend(["--read-only", "--tmpfs", "/tmp"].map(String::from));
    }
    let mount_options = match workspace_access {
        Access::ReadWrite => "",
        Access::ReadOnly => ",readonly",
    };
    args.extend([
        "--name".into(),
        name.into(),
        "--label".into(),
        format!("zx-agent.session={label}"),
        "--pids-limit".into(),
        pids_limit.to_string(),
        "--memory".into(),
        memory.clone(),
        // 只针对 PID 1 及其 `cat`；每次 `docker exec` 都指定命令用户。
        "--user".into(),
        KEEPER_USER.into(),
        "--mount".into(),
        format!("type=bind,source={workspace},target={workspace}{mount_options}"),
    ]);
    // 不加 --workdir：PID 1 不需要，而且工作区不可读时，容器会以 Docker 自己的错误启动失败，
    // 而不是给出探测的说明。
    args.extend(["--entrypoint".into(), "cat".into(), image.clone()]);
    args
}

/// 错误消息最多引用的客户端输出字符数：Docker 的错误只有一行，脚本却可能打印任意多的内容，
/// 而这些内容会作为工具的错误交给模型。
const MAX_QUOTED_CHARS: usize = 2000;

/// 用于错误消息的客户端输出：按有损 UTF-8 解码，去掉首尾空白并截到 [`MAX_QUOTED_CHARS`]；
/// 没有输出时给出说明。
fn text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.is_empty() {
        "(no output)".into()
    } else {
        clip(text, MAX_QUOTED_CHARS)
    }
}

#[cfg(test)]
mod tests {
    use super::config::{ARCH_FIELD, KERNEL_FIELD, OS_RELEASE_HEADER};
    use super::*;

    /// 这些测试的容器挂载的工作区。
    const WORK: &str = "/work";

    #[test]
    fn quoted_output_is_trimmed_and_bounded() {
        let long = "x".repeat(MAX_QUOTED_CHARS + 10);
        assert_eq!(text(long.as_bytes()), format!("{}...", &long[..MAX_QUOTED_CHARS]));
        assert_eq!(text(b" refused \n"), "refused");
        assert_eq!(text(b" \n"), "(no output)");
    }

    #[test]
    fn the_probe_prints_the_lines_the_platform_is_read_from() {
        for line in [ARCH_FIELD, KERNEL_FIELD, OS_RELEASE_HEADER] {
            assert!(PROBE.contains(&format!("echo \"{line}")), "{line}");
        }
    }

    fn config() -> ContainerConfig {
        ContainerConfig {
            label: "s1".into(),
            ..ContainerConfig::new("debian:bookworm-slim")
        }
    }

    #[test]
    fn inside_the_walls_the_container_is_open_and_tied_to_its_client() {
        let args = run_args(&config(), Path::new(WORK), "zx-agent-x");
        let joined = args.join(" ");
        for flag in [
            "run --interactive --rm --init --sig-proxy=false --pull never",
            "--cap-drop ALL --security-opt no-new-privileges --network bridge",
            "--name zx-agent-x --label zx-agent.session=s1",
            // 维持存活的进程以 root 运行；命令在 docker exec 时取得自己的用户。
            "--pids-limit 256 --memory 1g --user 0:0",
            "--mount type=bind,source=/work,target=/work --entrypoint",
            "--entrypoint cat debian:bookworm-slim",
        ] {
            assert!(joined.contains(flag), "{flag:?} missing from {joined}");
        }
        // 隔离墙：没有任何东西共享宿主机的命名空间、设备或 Docker 守护进程。
        for wall in [
            "--privileged",
            "--pid",
            "--ipc",
            "--uts",
            "--userns",
            "--device",
            "--cap-add",
        ] {
            let breached = args
                .iter()
                .any(|arg| arg == wall || arg.starts_with(&format!("{wall}=")));
            assert!(!breached, "{wall:?} in {joined}");
        }
        assert!(!joined.contains("docker.sock"), "{joined}");
        assert!(
            !joined.contains("--read-only") && !joined.contains("readonly"),
            "{joined}"
        );
        assert_eq!(args.iter().filter(|arg| *arg == "--mount").count(), 1, "{joined}");
        assert_eq!(args.last().map(String::as_str), Some("debian:bookworm-slim"));
        // 不继承 agent 的环境变量，也没有可能导致启动失败的工作目录。
        assert!(
            !args
                .iter()
                .any(|arg| ["-e", "--env", "-w", "--workdir"].contains(&arg.as_str())),
            "{joined}"
        );
    }

    #[test]
    fn a_strict_container_has_a_read_only_workspace_and_root_and_no_network() {
        let strict = ContainerConfig {
            workspace_access: Access::ReadOnly,
            rootfs_access: Access::ReadOnly,
            network: Network::None,
            ..config()
        };
        let joined = run_args(&strict, Path::new(WORK), "zx-agent-x").join(" ");
        for flag in [
            "--network none --read-only --tmpfs /tmp",
            "--mount type=bind,source=/work,target=/work,readonly",
        ] {
            assert!(joined.contains(flag), "{flag:?} missing from {joined}");
        }
        // 每项设置各自生效：可写容器里的只读工作区。
        let joined = run_args(
            &ContainerConfig {
                workspace_access: Access::ReadOnly,
                ..config()
            },
            Path::new(WORK),
            "zx-agent-x",
        )
        .join(" ");
        assert!(joined.contains("target=/work,readonly"), "{joined}");
        assert!(!joined.contains("--read-only"), "{joined}");
    }
}
