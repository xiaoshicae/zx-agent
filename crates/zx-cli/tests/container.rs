//! 容器执行环境。用假 `docker` 程序的测试总会运行，不需要 Docker。对真实 Docker 的测试只在
//! `ZX_DOCKER_TEST_IMAGE` 指定一个带 bash 的本地镜像时运行；CI 在 Linux 上拉取一个。
//! 未设置时这些测试输出一条说明后返回。文件的最后一部分以容器模式运行程序。

#![cfg(unix)]

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
use zx_ai::Message;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::executor::{
    Access, CommandEnd, CommandOutput, ContainerConfig, ContainerExecutor, Executor, ShellCommand, UnusableWorkspace,
};
use zx_app::builtin::tools::{BashTool, ReadFileTool, WriteFileTool};
use zx_core::events::RunOutcome;
use zx_core::tools::{ExecutionMode, Tool};
use zx_testing::fake_mcp::{Era, FakeMcp, tool};
use zx_testing::mock_server::{MockServer, Reply};
use zx_testing::program::{AgentHome, Home, ended, ended_output};
use zx_testing::{RunnerSetup, config, read_session_file, stderr, tool_context};

use self::common::zx_agent_in;

/// 把每次调用的参数记录到 `calls/`，并按旁边的文件作答：`run.fail`（docker run 以这条消息失败）、
/// `probe.code` 与 `probe.err`（启动探测失败）、`cmd.out`、`cmd.err`、`cmd.code` 与
/// `cmd.hang`（命令的结果，或永不结束的命令）、`read.out` 与 `read.code`（读文件）、`write.code` 与
/// `write.err`（写文件，其输入保存为 `write.in`）。
const FAKE_DOCKER: &str = r#"#!/bin/sh
# The readiness check of FakeDocker::new, not recorded as a call.
if [ "$1" = "--zx-ready" ]; then exit 0; fi
dir=$(cd "$(dirname "$0")" && pwd)
call=$(mktemp "$dir/calls/call.XXXXXX")
for arg in "$@"; do printf '%s\0' "$arg" >> "$call"; done
case "$1" in
  run)
    if [ -f "$dir/run.fail" ]; then cat "$dir/run.fail" >&2; exit 125; fi
    echo $$ > "$dir/run.pid"
    exec cat
    ;;
  exec)
    shift
    # Skip the options before the container name: --user, --workdir for commands and
    # --interactive, which takes no value, for writes.
    while [ "${1#--}" != "$1" ]; do
      if [ "$1" = --interactive ]; then shift; else shift 2; fi
    done
    shift 4
    label=$1
    case "$label" in
      zx-agent-probe)
        # Like Docker, exec fails until the container runs.
        if [ ! -f "$dir/run.pid" ]; then echo "container is not running" >&2; exit 1; fi
        if [ -f "$dir/probe.code" ]; then cat "$dir/probe.err" >&2; exit "$(cat "$dir/probe.code")"; fi
        printf 'arch=x86_64\nkernel=6.0.0-fake\n--- os-release\nPRETTY_NAME="Fake Linux 1"\n'
        exit 0 ;;
      zx-agent-run)
        if [ -f "$dir/cmd.hang" ]; then exec sleep 30; fi
        if [ -f "$dir/cmd.out" ]; then cat "$dir/cmd.out"; fi
        if [ -f "$dir/cmd.err" ]; then cat "$dir/cmd.err" >&2; fi
        exit "$(cat "$dir/cmd.code" 2>/dev/null || echo 0)" ;;
      zx-agent-read)
        if [ -f "$dir/read.out" ]; then cat "$dir/read.out"; fi
        exit "$(cat "$dir/read.code" 2>/dev/null || echo 0)" ;;
      zx-agent-write)
        cat > "$dir/write.in"
        if [ -f "$dir/write.err" ]; then cat "$dir/write.err" >&2; fi
        exit "$(cat "$dir/write.code" 2>/dev/null || echo 0)" ;;
      zx-agent-sweep)
        if [ -f "$dir/sweep.slow" ]; then sleep 1; fi
        exit 0 ;;
    esac
    echo "fake docker: unexpected exec $label" >&2
    exit 2 ;;
esac
echo "fake docker: unexpected $1" >&2
exit 2
"#;

struct FakeDocker {
    dir: tempfile::TempDir,
    workspace: tempfile::TempDir,
}

/// 运行刚写好的脚本，直到它启动。一个测试线程在另一个线程写脚本时 fork，
/// 会让子进程得到写描述符的副本；在该子进程执行自己的程序之前，运行脚本会以 ETXTBSY 失败；CI
/// 曾因此失败过一次。脚本一旦启动，就不再有任何地方以写方式打开它的描述符。没有可以等待的事件，
/// 所以短暂停顿后重试检查。
fn wait_until_runnable(program: &Path) {
    const ATTEMPTS: u32 = 200;
    for _ in 0..ATTEMPTS {
        match std::process::Command::new(program).arg("--zx-ready").status() {
            Ok(status) => {
                assert!(status.success(), "{} --zx-ready: {status}", program.display());
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("cannot run {}: {error}", program.display()),
        }
    }
    panic!("{} stayed busy for {ATTEMPTS} attempts", program.display());
}

impl FakeDocker {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("calls")).unwrap();
        let program = dir.path().join("docker");
        std::fs::write(&program, FAKE_DOCKER).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        wait_until_runnable(&program);
        Self {
            dir,
            workspace: tempfile::tempdir().unwrap(),
        }
    }

    fn workspace(&self) -> PathBuf {
        self.workspace.path().canonicalize().unwrap()
    }

    fn config(&self) -> ContainerConfig {
        ContainerConfig {
            docker: self.dir.path().join("docker"),
            ..ContainerConfig::new("fake:1")
        }
    }

    /// 以 `config` 启动一个挂载工作区的容器。
    async fn start(&self, config: ContainerConfig) -> anyhow::Result<ContainerExecutor> {
        ContainerExecutor::start(config, &self.workspace()).await
    }

    fn answer(&self, file: &str, text: &str) {
        std::fs::write(self.dir.path().join(file), text).unwrap();
    }

    /// 到目前为止的每次调用，以其参数表示。
    fn calls(&self) -> Vec<Vec<String>> {
        std::fs::read_dir(self.dir.path().join("calls"))
            .unwrap()
            .map(|entry| {
                let bytes = std::fs::read(entry.unwrap().path()).unwrap();
                String::from_utf8(bytes)
                    .unwrap()
                    .split_terminator('\0')
                    .map(String::from)
                    .collect()
            })
            .collect()
    }

    /// 对标签为 `label` 的脚本调用 `docker exec` 的各次记录。
    fn execs(&self, label: &str) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter(|call| call.first().map(String::as_str) == Some("exec") && call.iter().any(|arg| arg == label))
            .collect()
    }
}

/// exec 调用中 `label` 之后的参数。
fn after<'a>(call: &'a [String], label: &str) -> &'a [String] {
    let position = call.iter().position(|arg| arg == label).unwrap();
    &call[position + 1..]
}

async fn run(executor: &dyn Executor, workspace: &Path, command: &str, timeout: Duration) -> CommandOutput {
    let request = ShellCommand {
        command,
        cwd: workspace,
        timeout,
    };
    executor.run(&request, &CancellationToken::new()).await.unwrap()
}

fn captured_stdout(output: &CommandOutput) -> String {
    String::from_utf8_lossy(&output.stdout.bytes).into_owned()
}

/// 最多等待 `limit`，直到 `ready` 成立；两次检查之间不休眠。
async fn eventually(limit: Duration, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if ready() {
            return true;
        }
        tokio::task::yield_now().await;
    }
    ready()
}

#[tokio::test]
async fn start_runs_a_container_open_inside_its_walls_and_reports_its_platform() {
    let fake = FakeDocker::new();
    let user = fake.config().user;

    let executor = fake.start(fake.config()).await.unwrap();

    // 容器启动时报告的信息用来向模型描述它。
    let section = executor.environment_section(&fake.workspace());
    assert!(
        section.starts_with("OS: Fake Linux 1, Linux kernel 6.0.0-fake (x86_64), in a container from image fake:1\n"),
        "{section}"
    );
    let calls = fake.calls();
    let run = calls.iter().find(|call| call[0] == "run").unwrap().join(" ");
    // 保活进程以 root 运行；探测与每次调用一样，以命令用户运行。
    for flag in ["--network bridge", "--cap-drop ALL", "--user 0:0", "--pull never"] {
        assert!(run.contains(flag), "{flag:?} missing from {run}");
    }
    assert!(!run.contains("--read-only") && !run.contains("readonly"), "{run}");
    let probe = &fake.execs("zx-agent-probe")[0];
    assert_eq!(probe[1..4], ["--user", user.as_str(), executor.name()]);
    // 探测还检查该用户能否写工作区。
    assert_eq!(
        after(probe, "zx-agent-probe"),
        ["bash".to_string(), fake.workspace().display().to_string(), "rw".into()]
    );
}

#[tokio::test]
async fn a_strict_container_is_started_read_only_and_offline() {
    let fake = FakeDocker::new();
    let config = ContainerConfig {
        workspace_access: Access::ReadOnly,
        rootfs_access: Access::ReadOnly,
        network: "none".into(),
        ..fake.config()
    };

    fake.start(config).await.unwrap();

    let calls = fake.calls();
    let run = calls.iter().find(|call| call[0] == "run").unwrap().join(" ");
    for flag in ["--network none", "--read-only --tmpfs /tmp", ",readonly"] {
        assert!(run.contains(flag), "{flag:?} missing from {run}");
    }
    let probe = &fake.execs("zx-agent-probe")[0];
    assert_eq!(after(probe, "zx-agent-probe")[2], "ro");
}

#[tokio::test]
async fn start_refuses_a_root_user_before_docker_runs() {
    let fake = FakeDocker::new();
    let config = ContainerConfig {
        user: "0:0".into(),
        ..fake.config()
    };

    let error = fake.start(config).await.err().unwrap().to_string();

    assert!(error.contains("is root"), "{error}");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn start_refuses_an_image_whose_commands_would_run_as_root() {
    let fake = FakeDocker::new();
    fake.answer("probe.code", "90");
    fake.answer("probe.err", "commands must not run as root (uid 0)");

    let error = fake.start(fake.config()).await.err().unwrap().to_string();

    assert_eq!(
        error,
        "container image fake:1 cannot be used: commands must not run as root (uid 0)"
    );
}

#[tokio::test]
async fn start_reports_why_docker_run_failed() {
    let fake = FakeDocker::new();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");

    let error = fake.start(fake.config()).await.err().unwrap().to_string();

    assert!(error.contains("docker run exited"), "{error}");
    assert!(error.contains("Unable to find image 'fake:1' locally"), "{error}");
}

#[tokio::test]
async fn start_rejects_an_image_that_lacks_a_required_program() {
    let fake = FakeDocker::new();
    fake.answer("probe.code", "91");
    fake.answer("probe.err", "the image lacks: bash");

    let error = fake.start(fake.config()).await.err().unwrap().to_string();

    assert_eq!(error, "container image fake:1 cannot be used: the image lacks: bash");
}

#[tokio::test]
async fn start_explains_a_workspace_the_container_user_cannot_read() {
    let fake = FakeDocker::new();
    fake.answer("probe.code", "93");
    fake.answer("probe.err", "");
    let user = fake.config().user;

    let error = fake.start(fake.config()).await.err().unwrap();

    // 宿主按类型识别问题，以便用自己的说法表述。
    assert_eq!(
        error.downcast_ref::<UnusableWorkspace>(),
        Some(&UnusableWorkspace::Unreadable {
            user: user.clone(),
            workspace: fake.workspace()
        })
    );
    assert_eq!(
        error.to_string(),
        format!(
            "user {user} cannot read the workspace {}; make it readable by others, or set `user` to one who can read it",
            fake.workspace().display()
        )
    );
}

#[tokio::test]
async fn start_explains_a_writable_workspace_the_container_user_cannot_write() {
    let fake = FakeDocker::new();
    fake.answer("probe.code", "98");
    fake.answer("probe.err", "");
    let user = fake.config().user;

    let error = fake.start(fake.config()).await.err().unwrap();

    assert_eq!(
        error.downcast_ref::<UnusableWorkspace>(),
        Some(&UnusableWorkspace::Unwritable {
            user: user.clone(),
            workspace: fake.workspace()
        })
    );
    assert_eq!(
        error.to_string(),
        format!(
            "user {user} cannot write the workspace {}; set `user` to its owner, or mount it read-only (`workspace_access: Access::ReadOnly`)",
            fake.workspace().display()
        )
    );
}

#[tokio::test]
async fn commands_run_as_their_user_in_the_workspace_and_end_with_a_sweep() {
    let fake = FakeDocker::new();
    fake.answer("cmd.out", "hi\n");
    fake.answer("cmd.err", "warn\n");
    fake.answer("cmd.code", "3");
    let executor = fake.start(fake.config()).await.unwrap();

    let output = run(&executor, &fake.workspace(), "echo hi", Duration::from_secs(10)).await;

    assert_eq!(captured_stdout(&output), "hi\n");
    assert_eq!(output.stderr.bytes, b"warn\n");
    assert!(matches!(output.end, CommandEnd::Exited(3)), "{:?}", output.end);
    let user = fake.config().user;
    let call = &fake.execs("zx-agent-run")[0];
    assert_eq!(
        call[1..5],
        [
            "--user".to_string(),
            user.clone(),
            "--workdir".to_string(),
            fake.workspace().display().to_string()
        ]
    );
    assert_eq!(after(call, "zx-agent-run"), ["bash".to_string(), "echo hi".to_string()]);
    assert!(!call.iter().any(|arg| arg == "-e" || arg == "--env"), "{call:?}");
    // 清扫停掉命令留下的进程。
    let sweeps = fake.execs("zx-agent-sweep");
    assert_eq!(sweeps.len(), 1, "{sweeps:?}");
    assert_eq!(sweeps[0][1..3], ["--user", user.as_str()]);
}

#[tokio::test]
async fn a_timed_out_command_is_stopped_inside_the_container() {
    let fake = FakeDocker::new();
    fake.answer("cmd.hang", "");
    let executor = fake.start(fake.config()).await.unwrap();

    let output = run(&executor, &fake.workspace(), "sleep 30", Duration::from_millis(100)).await;

    assert!(matches!(output.end, CommandEnd::TimedOut), "{:?}", output.end);
    assert_eq!(fake.execs("zx-agent-sweep").len(), 1);
}

#[tokio::test]
async fn a_cancelled_command_is_stopped_inside_the_container() {
    let fake = FakeDocker::new();
    fake.answer("cmd.hang", "");
    let executor = fake.start(fake.config()).await.unwrap();
    let cancel = CancellationToken::new();
    let workspace = fake.workspace();
    let request = ShellCommand {
        command: "sleep 30",
        cwd: &workspace,
        timeout: Duration::from_secs(60),
    };

    let running = executor.run(&request, &cancel);
    let cancelling = async {
        assert!(eventually(Duration::from_secs(5), || fake.execs("zx-agent-run").len() == 1).await);
        cancel.cancel();
    };
    let (output, ()) = tokio::join!(running, cancelling);

    assert!(matches!(output.unwrap().end, CommandEnd::Cancelled));
    assert_eq!(fake.execs("zx-agent-sweep").len(), 1);
}

#[tokio::test]
async fn a_run_cancelled_before_it_starts_runs_nothing() {
    let fake = FakeDocker::new();
    let executor = fake.start(fake.config()).await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let workspace = fake.workspace();
    let request = ShellCommand {
        command: "echo never",
        cwd: &workspace,
        timeout: Duration::from_secs(60),
    };

    let output = executor.run(&request, &cancel).await.unwrap();

    assert!(matches!(output.end, CommandEnd::Cancelled), "{:?}", output.end);
    assert!(fake.execs("zx-agent-run").is_empty());
}

/// 前一条命令的清扫还在进行时取消：后一条命令还没有开始，就不再启动它。
#[tokio::test]
async fn a_run_cancelled_while_an_earlier_one_is_cleaned_up_runs_nothing() {
    const LIMIT: Duration = Duration::from_secs(10);
    let fake = FakeDocker::new();
    let executor = fake.start(fake.config()).await.unwrap();
    let workspace = fake.workspace();
    fake.answer("cmd.hang", "");
    tokio::select! {
        _ = run(&executor, &workspace, "sleep 30", Duration::from_secs(60)) => panic!("the command hangs"),
        started = eventually(LIMIT, || fake.execs("zx-agent-run").len() == 1) => assert!(started),
    }
    // 从这里起每次清扫要一秒，足够在它进行时取消。
    fake.answer("sweep.slow", "");
    let swept = fake.execs("zx-agent-sweep").len();
    let cancel = CancellationToken::new();
    let request = ShellCommand {
        command: "echo never",
        cwd: &workspace,
        timeout: Duration::from_secs(60),
    };
    let cancelling = async {
        assert!(eventually(LIMIT, || fake.execs("zx-agent-sweep").len() > swept).await);
        cancel.cancel();
    };

    let (output, ()) = tokio::join!(executor.run(&request, &cancel), cancelling);

    assert!(matches!(output.unwrap().end, CommandEnd::Cancelled));
    assert_eq!(fake.execs("zx-agent-run").len(), 1, "a cancelled command was started");
    // 启动后立即被停止的命令可能来不及留下记录，但它结束后必有一次清扫；这里只有前一条命令的。
    assert_eq!(fake.execs("zx-agent-sweep").len(), swept + 1);
}

#[tokio::test]
async fn a_dropped_run_still_stops_its_command() {
    let fake = FakeDocker::new();
    fake.answer("cmd.hang", "");
    let executor = fake.start(fake.config()).await.unwrap();

    let dropped = tokio::time::timeout(
        Duration::from_millis(200),
        run(&executor, &fake.workspace(), "sleep 30", Duration::from_secs(60)),
    )
    .await;

    assert!(dropped.is_err(), "the command should still have been running");
    assert!(
        eventually(Duration::from_secs(5), || fake.execs("zx-agent-sweep").len() == 1).await,
        "no cleanup after the run future was dropped"
    );
}

#[tokio::test]
async fn tools_in_the_container_run_one_call_at_a_time() {
    let fake = FakeDocker::new();
    let executor: Arc<dyn Executor> = Arc::new(fake.start(fake.config()).await.unwrap());

    let bash = BashTool {
        executor: Arc::clone(&executor),
        ..BashTool::default()
    };
    let read = ReadFileTool {
        executor,
        ..ReadFileTool::default()
    };

    assert_eq!(bash.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(read.execution_mode(), ExecutionMode::Sequential);
}

#[tokio::test]
async fn a_call_queued_behind_a_running_command_is_recorded_as_not_executed_when_the_run_is_cancelled() {
    let fake = FakeDocker::new();
    fake.answer("cmd.hang", "");
    let bash = BashTool {
        executor: Arc::new(fake.start(fake.config()).await.unwrap()),
        ..BashTool::default()
    };
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_calls(vec![
            ("c1", "bash", json!({"command": "sleep 30"})),
            ("c2", "bash", json!({"command": "echo next"})),
        ]),
        FauxStep::text("done"),
    ]));
    let (runner, _events) = RunnerSetup::new(config(provider, vec![Arc::new(bash)])).build().await;

    let cancelling = async {
        assert!(eventually(Duration::from_secs(5), || fake.execs("zx-agent-run").len() == 1).await);
        runner.cancel();
    };
    let (report, ()) = tokio::join!(runner.run("go"), cancelling);
    assert_eq!(report.outcome, RunOutcome::Cancelled);
    // 被取消的运行给每个调用都写了结果，所以下一次运行没有需要恢复的调用。
    runner.run("again").await;

    let results: Vec<(String, String)> = runner
        .transcript()
        .messages()
        .into_iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some((result.tool_call_id, result.content)),
            Message::System(_) | Message::User(_) | Message::Assistant(_) => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0].0, "c1");
    assert!(results[0].1.starts_with("Interrupted: "), "{results:?}");
    // 第二个调用在等待第一个，从未执行，所以没有改变任何东西。
    assert_eq!(
        results[1],
        (
            "c2".to_string(),
            "Not executed: the run was cancelled before this call started, so it had no effect.".to_string()
        )
    );
    assert_eq!(fake.execs("zx-agent-run").len(), 1);
}

#[tokio::test]
async fn file_reads_map_each_refusal_to_an_actionable_error() {
    let fake = FakeDocker::new();
    let executor = fake.start(fake.config()).await.unwrap();
    let path = Path::new("/srv/app.log");
    for (code, message) in [
        ("94", "/srv/app.log is a directory; use bash `ls` to list it"),
        ("95", "cannot read /srv/app.log: no such file in the container"),
        (
            "96",
            "/srv/app.log is not a regular file; special files are not supported",
        ),
        ("97", "cannot read /srv/app.log: permission denied in the container"),
        ("1", "cannot read /srv/app.log in the container: (no output)"),
    ] {
        fake.answer("read.code", code);
        assert_eq!(executor.read_file(path, 10).await.unwrap_err(), message);
    }
    fake.answer("read.code", "0");
    fake.answer("read.out", "0123456789");
    assert_eq!(executor.read_file(path, 10).await.unwrap(), b"0123456789");
    assert_eq!(
        executor.read_file(path, 9).await.unwrap_err(),
        "/srv/app.log is over the 9 byte limit; use bash with head, tail, or grep instead"
    );
    // 每次读取都比上限多要一个字节。调用的列出顺序不固定。
    let mut limits: Vec<String> = fake
        .execs("zx-agent-read")
        .iter()
        .map(|call| {
            let arguments = after(call, "zx-agent-read");
            assert_eq!(arguments[0], "/srv/app.log");
            arguments[1].clone()
        })
        .collect();
    limits.sort();
    assert_eq!(limits, ["10", "11", "11", "11", "11", "11", "11"]);
}

#[tokio::test]
async fn file_writes_pass_the_contents_on_standard_input_as_the_command_user() {
    let fake = FakeDocker::new();
    let user = fake.config().user;
    let executor = fake.start(fake.config()).await.unwrap();

    executor
        .write_file(Path::new("/srv/new/app.conf"), b"port = 8080\n".to_vec())
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(fake.dir.path().join("write.in")).unwrap(),
        b"port = 8080\n"
    );
    let call = &fake.execs("zx-agent-write")[0];
    assert_eq!(call[1..5], ["--interactive", "--user", user.as_str(), executor.name()]);
    // 路径与已发送的字节数，供脚本识别被截断的传输。
    assert_eq!(after(call, "zx-agent-write"), ["/srv/new/app.conf", "12"]);
}

#[tokio::test]
async fn file_writes_map_each_refusal_to_an_actionable_error() {
    let fake = FakeDocker::new();
    let executor = fake.start(fake.config()).await.unwrap();
    let path = Path::new("/srv/app.conf");
    for (code, error, message) in [
        (
            "94",
            "",
            "/srv/app.conf is a directory; write to the path of a file instead",
        ),
        (
            "96",
            "",
            "/srv/app.conf is not a regular file; special files are not supported",
        ),
        (
            "99",
            "mkdir: cannot create directory '/srv': Permission denied",
            "cannot create the directory of /srv/app.conf in the container: mkdir: cannot create directory '/srv': Permission denied",
        ),
        (
            "2",
            "sh: 1: cannot create /srv/app.conf: Read-only file system",
            "cannot write /srv/app.conf in the container: sh: 1: cannot create /srv/app.conf: Read-only file system",
        ),
        (
            "92",
            "",
            "cannot write /srv/app.conf: not all of its contents reached the container; the file was not changed",
        ),
    ] {
        fake.answer("write.code", code);
        fake.answer("write.err", error);
        assert_eq!(executor.write_file(path, b"x".to_vec()).await.unwrap_err(), message);
    }
}

#[tokio::test]
async fn a_file_write_dropped_half_way_still_writes_the_whole_file() {
    let fake = FakeDocker::new();
    let tool = WriteFileTool {
        executor: Arc::new(fake.start(fake.config()).await.unwrap()),
        ..WriteFileTool::default()
    };
    // 比管道能容纳的更多，这样脚本启动时写入不可能已经结束。
    let contents = "x".repeat(4 * 1024 * 1024);
    let received = fake.dir.path().join("write.in");
    let ctx = tool_context(&fake.workspace());

    // 脚本一启动就丢弃，就像循环丢弃被取消运行的调用一样。
    let write = tool.execute(json!({"path": "/srv/app.conf", "content": contents}), &ctx);
    tokio::select! {
        started = eventually(Duration::from_secs(5), || fake.execs("zx-agent-write").len() == 1) => assert!(started),
        _ = write => panic!("the write ended before it was dropped"),
    }

    let complete = eventually(Duration::from_secs(10), || {
        std::fs::metadata(&received).is_ok_and(|meta| usize::try_from(meta.len()).ok() == Some(contents.len()))
    })
    .await;
    assert!(
        complete,
        "the script received {:?} of {} bytes",
        std::fs::metadata(&received).map(|meta| meta.len()).ok(),
        contents.len()
    );
}

#[tokio::test]
async fn dropping_the_executor_ends_the_docker_run_client() {
    let fake = FakeDocker::new();
    let executor = fake.start(fake.config()).await.unwrap();
    let pid = std::fs::read_to_string(fake.dir.path().join("run.pid")).unwrap();
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    assert!(alive());

    drop(executor);

    assert!(
        eventually(Duration::from_secs(5), || !alive()).await,
        "the docker run client outlived the executor"
    );
}

/// 真实 Docker 测试用的镜像；为 None 时跳过这些测试。
fn docker_image() -> Option<String> {
    let image = std::env::var("ZX_DOCKER_TEST_IMAGE")
        .ok()
        .filter(|image| !image.is_empty());
    if image.is_none() {
        eprintln!("skipped: set ZX_DOCKER_TEST_IMAGE to a local image with bash to run this test against Docker");
    }
    image
}

/// 其他用户可读的临时工作区，就像通常的检出目录。在原生 Linux 上，容器的默认用户不拥有它，而
/// tempfile 以 0700 模式创建目录。
fn real_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = dir.path().canonicalize().unwrap();
    (dir, path)
}

async fn start_real(image: &str, workspace: &Path) -> ContainerExecutor {
    let config = ContainerConfig {
        label: "zx-agent-test".into(),
        ..ContainerConfig::new(image)
    };
    ContainerExecutor::start(config, workspace).await.unwrap()
}

/// 容器中运行 `sleep 30` 的进程数。
const COUNT_SLEEPERS: &str =
    r#"for f in /proc/[0-9]*/cmdline; do tr '\0' ' ' < "$f" 2>/dev/null; echo; done | grep -c '^sleep 30'"#;

/// 拥有 `workspace` 的用户（它由测试进程创建）：即 agent 自己的用户。
fn owner(workspace: &Path) -> u32 {
    std::fs::metadata(workspace).unwrap().uid()
}

#[tokio::test]
async fn real_commands_run_as_the_agents_user_with_a_writable_workspace_and_network() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let output = run(
        &executor,
        &workspace,
        "id -u; touch new && echo workspace-writable; touch /var/tmp/ok && echo root-writable; ls /sys/class/net",
        Duration::from_secs(30),
    )
    .await;

    let text = captured_stdout(&output);
    let uid = owner(&workspace);
    // root 被映射为 nobody，因为命令不得以 root 运行。
    let expected = if uid == 0 { 65534 } else { uid };
    assert!(text.starts_with(&format!("{expected}\n")), "{text}");
    assert!(text.contains("workspace-writable"), "{text}");
    assert!(text.contains("root-writable"), "{text}");
    assert!(text.contains("eth0"), "{text}");
    // 文件在宿主机上，属于 agent 的用户。
    let created = std::fs::metadata(workspace.join("new")).unwrap();
    assert_eq!(created.uid(), uid);
    // 描述里写出容器报告的机器类型：`(<arch>), in a ...`。
    let section = executor.environment_section(&workspace);
    let (_, arch) = section.split_once(" (").unwrap();
    assert!(!arch.starts_with(')'), "{section}");
}

#[tokio::test]
async fn real_a_strict_container_has_a_read_only_workspace_and_root_and_no_network() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let config = ContainerConfig {
        label: "zx-agent-test".into(),
        user: "65534:65534".into(),
        workspace_access: Access::ReadOnly,
        rootfs_access: Access::ReadOnly,
        network: "none".into(),
        ..ContainerConfig::new(&image)
    };
    let executor = ContainerExecutor::start(config, &workspace).await.unwrap();

    let output = run(
        &executor,
        &workspace,
        "id -u; touch new 2>&1; touch /var/tmp/ok 2>&1; touch /tmp/ok && echo tmp-writable; ls /sys/class/net",
        Duration::from_secs(30),
    )
    .await;

    let text = captured_stdout(&output);
    assert!(text.starts_with("65534\n"), "{text}");
    assert_eq!(text.matches("Read-only file system").count(), 2, "{text}");
    assert!(text.contains("tmp-writable"), "{text}");
    assert!(text.contains("lo"), "{text}");
    assert!(!text.contains("eth0"), "{text}");
    assert!(!workspace.join("new").exists());
}

#[tokio::test]
async fn real_a_timeout_stops_the_whole_command_tree() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let output = run(&executor, &workspace, "sleep 30 | cat", Duration::from_secs(1)).await;

    assert!(matches!(output.end, CommandEnd::TimedOut), "{:?}", output.end);
    let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
    assert_eq!(captured_stdout(&left).trim(), "0");
}

#[tokio::test]
async fn real_background_children_end_with_their_command() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let output = run(
        &executor,
        &workspace,
        "sleep 30 & echo started",
        Duration::from_secs(30),
    )
    .await;

    assert!(matches!(output.end, CommandEnd::Exited(0)), "{:?}", output.end);
    assert_eq!(captured_stdout(&output), "started\n");
    let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
    assert_eq!(captured_stdout(&left).trim(), "0");
}

#[tokio::test]
async fn real_a_child_that_left_the_process_group_ends_with_its_command() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    // setsid 给子进程一个自己的会话与进程组。
    let output = run(
        &executor,
        &workspace,
        "setsid sleep 30 & echo started",
        Duration::from_secs(30),
    )
    .await;

    assert!(matches!(output.end, CommandEnd::Exited(0)), "{:?}", output.end);
    let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
    assert_eq!(captured_stdout(&left).trim(), "0");
}

#[tokio::test]
async fn real_a_command_cannot_disable_its_own_cleanup() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    // 命令能写的任何地方（例如 /tmp）都必须与停止它无关。
    let output = run(
        &executor,
        &workspace,
        "sleep 30 & rm -rf /tmp/.zx-agent /tmp/* 2>/dev/null; echo started",
        Duration::from_secs(30),
    )
    .await;

    assert!(matches!(output.end, CommandEnd::Exited(0)), "{:?}", output.end);
    let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
    assert_eq!(captured_stdout(&left).trim(), "0");
}

#[tokio::test]
async fn real_commands_in_one_container_run_one_at_a_time() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    // 每个命令持有一个锁目录一秒钟；有重叠时其中一个会失败。
    let command = "mkdir /tmp/held || exit 9; sleep 1; rmdir /tmp/held";
    let (first, second) = tokio::join!(
        run(&executor, &workspace, command, Duration::from_secs(30)),
        run(&executor, &workspace, command, Duration::from_secs(30)),
    );

    assert!(matches!(first.end, CommandEnd::Exited(0)), "{:?}", first.end);
    assert!(matches!(second.end, CommandEnd::Exited(0)), "{:?}", second.end);
}

#[tokio::test]
async fn real_a_dropped_run_stops_its_command() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let dropped = tokio::time::timeout(
        Duration::from_secs(2),
        run(&executor, &workspace, "sleep 30", Duration::from_secs(60)),
    )
    .await;

    assert!(dropped.is_err());
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
        if captured_stdout(&left).trim() == "0" {
            break;
        }
        assert!(Instant::now() < deadline, "the dropped command kept running");
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_an_unreadable_workspace_is_refused_at_start() {
    let Some(image) = docker_image() else { return };
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = dir.path().canonicalize().unwrap();

    // 它的所有者（默认用户）能读它；nobody 不能。
    let config = ContainerConfig {
        user: "65534:65534".into(),
        ..ContainerConfig::new(&image)
    };
    let error = ContainerExecutor::start(config, &workspace)
        .await
        .err()
        .unwrap()
        .to_string();

    assert!(error.contains("cannot read the workspace"), "{error}");
}

#[tokio::test]
async fn real_files_are_read_inside_the_container() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let release = executor.read_file(Path::new("/etc/os-release"), 1 << 20).await.unwrap();
    assert!(String::from_utf8_lossy(&release).contains("NAME="));
    for (path, message) in [
        ("/tmp", "is a directory"),
        ("/no/such/file", "no such file in the container"),
        ("/dev/null", "is not a regular file"),
    ] {
        let error = executor.read_file(Path::new(path), 1 << 20).await.unwrap_err();
        assert!(error.contains(message), "{path}: {error}");
    }
    let error = executor.read_file(Path::new("/etc/os-release"), 4).await.unwrap_err();
    assert!(error.contains("over the 4 byte limit"), "{error}");
}

#[tokio::test]
async fn real_files_are_written_inside_the_container() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;
    let file = workspace.join("deep/dir/notes.txt");

    executor.write_file(&file, b"first\n".to_vec()).await.unwrap();
    executor.write_file(&file, b"second\n".to_vec()).await.unwrap();

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "second\n");
    assert_eq!(std::fs::metadata(&file).unwrap().uid(), owner(&workspace));
    let error = executor
        .write_file(&workspace.join("deep"), b"x".to_vec())
        .await
        .unwrap_err();
    assert!(error.contains("is a directory"), "{error}");
}

#[tokio::test]
async fn real_a_file_is_replaced_whole_with_its_permissions_unless_it_has_another_name() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;
    let file = workspace.join("app.conf");
    std::fs::write(&file, "old\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
    let shared = workspace.join("shared.conf");
    std::fs::write(&shared, "old\n").unwrap();
    std::fs::hard_link(&shared, workspace.join("other-name.conf")).unwrap();
    let shared_inode = std::fs::metadata(&shared).unwrap().ino();

    executor.write_file(&file, b"new\n".to_vec()).await.unwrap();
    executor.write_file(&shared, b"new\n".to_vec()).await.unwrap();

    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o7777, 0o640);
    assert_eq!(
        std::fs::read_to_string(workspace.join("other-name.conf")).unwrap(),
        "new\n"
    );
    assert_eq!(std::fs::metadata(&shared).unwrap().ino(), shared_inode);
    // 它们旁边没有留下任何东西。
    assert_eq!(std::fs::read_dir(&workspace).unwrap().count(), 3);
}

#[tokio::test]
async fn real_a_read_only_workspace_refuses_writes() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let config = ContainerConfig {
        label: "zx-agent-test".into(),
        workspace_access: Access::ReadOnly,
        ..ContainerConfig::new(&image)
    };
    let executor = ContainerExecutor::start(config, &workspace).await.unwrap();

    let error = executor
        .write_file(&workspace.join("new.txt"), b"x".to_vec())
        .await
        .unwrap_err();

    assert!(error.contains("Read-only file system"), "{error}");
    assert!(!workspace.join("new.txt").exists());
}

#[tokio::test]
async fn real_dropping_the_executor_removes_the_container() {
    let Some(image) = docker_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;
    let name = executor.name().to_string();
    let filter = format!("name=^{name}$");
    assert!(docker_lists(&filter));

    drop(executor);

    assert!(
        eventually(Duration::from_secs(15), || !docker_lists(&filter)).await,
        "container {name} outlived its executor"
    );
}

/// `docker ps` 是否列出 `filter` 选中的容器（无论是否在运行）。
fn docker_lists(filter: &str) -> bool {
    let output = std::process::Command::new("docker")
        .args(["ps", "--all", "--quiet", "--filter", filter])
        .output()
        .unwrap();
    !output.stdout.is_empty()
}

/// 选出会话文件 `session` 的会话所启动容器的 `docker ps` 过滤条件。
fn session_containers(session: &Path) -> String {
    let id = read_session_file(session).unwrap().header().id.clone();
    format!("label=zx-agent.session={id}")
}

/// 在 `dir` 中对 mock 服务器执行 `zx-agent run`。`docker_dir` 排在 PATH 最前面，让其中的 `docker`
/// 替代真实的 docker。
async fn zx_run(server: &MockServer, dir: &Path, docker_dir: Option<&Path>, home: &AgentHome, args: &[&str]) -> Output {
    let mut command = zx_agent_in(dir, Home::Agent(home.path()));
    command
        .args(["run", "--model", "mock"])
        .env("ZX_BASE_URL", &server.base_url)
        .args(args)
        .env("OPENAI_API_KEY", "sk-container-test")
        .stdin(Stdio::null());
    if let Some(docker_dir) = docker_dir {
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{path}", docker_dir.display()));
    }
    tokio::time::timeout(Duration::from_secs(120), command.output())
        .await
        .unwrap()
        .unwrap()
}

/// 模型请求 `index` 中的第一个工具结果。
fn tool_result(server: &MockServer, index: usize) -> String {
    server.requests()[index].tool_result_texts().remove(0)
}

#[tokio::test]
async fn run_in_container_mode_describes_the_container_and_runs_bash_there() {
    let home = container_home("fake:1");
    let fake = FakeDocker::new();
    fake.answer("cmd.out", "from-container\n");
    let workspace = fake.workspace();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("session.jsonl");
    let server = MockServer::start(vec![Reply::bash("c1", "echo hi"), Reply::text("done")]).await;

    let output = zx_run(
        &server,
        &workspace,
        Some(fake.dir.path()),
        &home,
        &["--tools", "bash", "--session", session.to_str().unwrap(), "go"],
    )
    .await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let prompt = server.requests()[0].system_text();
    assert!(
        prompt.contains("OS: Fake Linux 1, Linux kernel 6.0.0-fake (x86_64), in a container from image fake:1"),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!(
            "Working directory: {} (writable; changes are made to the host's files)",
            workspace.display()
        )),
        "{prompt}"
    );
    assert!(
        prompt.contains("with network access (Docker network bridge)"),
        "{prompt}"
    );
    assert!(tool_result(&server, 1).starts_with("from-container\n"));
    // 命令不经询问就执行，但在容器里：无需警告。
    assert!(!stderr(&output).contains("[bash]"), "{}", stderr(&output));
    let exec = &fake.execs("zx-agent-run")[0];
    assert_eq!(exec[3..5], ["--workdir".to_string(), workspace.display().to_string()]);
    assert_eq!(after(exec, "zx-agent-run")[1], "echo hi");
    assert!(session.exists());
}

/// 以容器模式和假 docker 执行 `zx-agent chat`，给定 `agent`（在 assistant 的 agent 之上覆盖这段
/// front matter）与 `input`。
async fn zx_chat_in_container(fake: &FakeDocker, server: &MockServer, agent: &str, input: &str) -> Output {
    let outside = tempfile::tempdir().unwrap();
    let home = container_home("fake:1").with_agent("assistant", agent);
    let session = outside.path().join("session.jsonl");
    let path = std::env::var("PATH").unwrap_or_default();
    let mut child = zx_agent_in(&fake.workspace(), Home::Agent(home.path()))
        .args(["chat", "--model", "mock"])
        .env("ZX_BASE_URL", &server.base_url)
        .args(["--tools", "bash"])
        .args(["--session", session.to_str().unwrap()])
        .env("OPENAI_API_KEY", "sk-container-test")
        .env("PATH", format!("{}:{path}", fake.dir.path().display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).await.unwrap();
    drop(stdin);
    ended_output(child).await
}

/// 在 `image` 的容器中运行命令的 config.toml，其后接 `extra`。
fn container_config(image: &str, extra: &str) -> AgentHome {
    AgentHome::new(&format!(
        "execution = \"container\"\n[container]\nimage = \"{image}\"\n{extra}"
    ))
}

/// 在 `image` 的容器中运行命令的 config.toml。
fn container_home(image: &str) -> AgentHome {
    container_config(image, "")
}

#[tokio::test]
async fn chat_in_a_container_that_approves_every_call_runs_bash_without_asking() {
    let fake = FakeDocker::new();
    fake.answer("cmd.out", "from-container\n");
    let server = MockServer::start(vec![Reply::bash("c1", "rm -r build"), Reply::text("done")]).await;
    let agent = "[permissions]\napproveAll = true\nask = []\n";

    let output = zx_chat_in_container(&fake, &server, agent, "go\n").await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(!stderr(&output).contains("[approval"), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("bash runs without asking · commands run isolated from this machine"),
        "{}",
        stderr(&output)
    );
    assert_eq!(fake.execs("zx-agent-run").len(), 1);
    assert!(tool_result(&server, 1).starts_with("from-container\n"));
}

#[tokio::test]
async fn chat_in_a_container_still_asks_unless_the_agent_approves_every_call() {
    let fake = FakeDocker::new();
    let server = MockServer::start(vec![Reply::bash("c1", "rm -r build"), Reply::text("done")]).await;

    // 输入在回答之前结束，这会拒绝该调用。
    let output = zx_chat_in_container(&fake, &server, "", "go\n").await;

    assert!(stderr(&output).contains("[approval 1]"), "{}", stderr(&output));
    assert!(fake.execs("zx-agent-run").is_empty());
}

#[tokio::test]
async fn approving_every_call_also_runs_mcp_tools_the_agent_does_not_allow() {
    let fake = FakeDocker::new();
    let mcp = FakeMcp::start(
        Era::Modern,
        vec![tool("query", "Instant query."), tool("range", "Range query.")],
    )
    .await;
    let server = MockServer::start(vec![
        Reply::tool_call("c1", "prom__range", &json!({"q": "up"})),
        Reply::text("done"),
    ])
    .await;
    let outside = tempfile::tempdir().unwrap();
    let home = container_config(
        "fake:1",
        &format!(
            "[[mcp]]\nname = \"prom\"\nurl = \"{}\"\ntools = [\"query\", \"range\"]\n",
            mcp.url
        ),
    )
    .with_agent("unattended", "tools = []\n[permissions]\napproveAll = true\nask = []\n");
    let session = outside.path().join("session.jsonl");

    let output = zx_run(
        &server,
        &fake.workspace(),
        Some(fake.dir.path()),
        &home,
        &["--session", session.to_str().unwrap(), "go"],
    )
    .await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    // `run` 没有可询问的人，所以会询问的工具会被拒绝。
    assert_eq!(mcp.requests("tools/call").len(), 1);
}

#[tokio::test]
async fn container_execution_refuses_a_session_file_the_container_could_read() {
    let home = container_home("fake:1");
    let fake = FakeDocker::new();
    let workspace = fake.workspace();
    let server = MockServer::start(vec![]).await;

    // 相对于工作目录，且位于尚不存在的目录中。
    for session in ["session.jsonl", "logs/session.jsonl"] {
        let output = zx_run(
            &server,
            &workspace,
            Some(fake.dir.path()),
            &home,
            &["--session", session, "go"],
        )
        .await;

        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(
            stderr(&output).contains("needs the session file outside the working directory"),
            "{}",
            stderr(&output)
        );
        assert!(!workspace.join(session).exists(), "{session}");
    }
    assert!(server.requests().is_empty());
    assert!(fake.calls().is_empty(), "no container was started");
}

#[tokio::test]
async fn container_execution_refuses_to_store_results_where_the_container_could_replace_them() {
    let fake = FakeDocker::new();
    let workspace = fake.workspace();
    let server = MockServer::start(vec![]).await;
    let directory = workspace.join("results");
    let home = container_config(
        "fake:1",
        &format!("[toolOutput]\ndirectory = \"{}\"\n", directory.display()),
    );

    let output = zx_run(
        &server,
        &workspace,
        Some(fake.dir.path()),
        &home,
        &["--tools", "bash,read_output", "go"],
    )
    .await;

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("needs toolOutput.directory outside the working directory"),
        "{}",
        stderr(&output)
    );
    assert!(server.requests().is_empty());
    assert!(fake.calls().is_empty(), "no container was started");
}

#[tokio::test]
async fn a_container_that_cannot_start_stops_the_run_before_any_request() {
    let home = container_home("fake:1");
    let fake = FakeDocker::new();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");
    let workspace = fake.workspace();
    let server = MockServer::start(vec![]).await;

    let output = zx_run(&server, &workspace, Some(fake.dir.path()), &home, &["go"]).await;

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains("cannot start the container"), "{stderr}");
    assert!(stderr.contains("Unable to find image 'fake:1' locally"), "{stderr}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_container_that_cannot_start_leaves_no_session_file() {
    let home = container_home("fake:1");
    let fake = FakeDocker::new();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");
    let workspace = fake.workspace();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("s.jsonl");
    let server = MockServer::start(vec![]).await;

    let output = zx_run(
        &server,
        &workspace,
        Some(fake.dir.path()),
        &home,
        &["--session", session.to_str().unwrap(), "go"],
    )
    .await;

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(!session.exists(), "a failed start left {}", session.display());
}

#[tokio::test]
async fn a_workspace_the_container_user_cannot_use_is_explained_with_the_keys_of_config_toml() {
    let home = container_home("fake:1");
    for (code, problem, advice) in [
        (
            "93",
            "cannot read the workspace",
            "make it readable by others, or set container.user",
        ),
        (
            "98",
            "cannot write the workspace",
            "set container.user to its owner, or mount it read-only (container.workspace = \"readOnly\")",
        ),
    ] {
        let fake = FakeDocker::new();
        fake.answer("probe.code", code);
        fake.answer("probe.err", "");
        let server = MockServer::start(vec![]).await;

        let output = zx_run(&server, &fake.workspace(), Some(fake.dir.path()), &home, &["go"]).await;

        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        let stderr = stderr(&output);
        let explained = format!(
            "cannot start the container: user {} {problem} {}; {advice}",
            fake.config().user,
            fake.workspace().display()
        );
        assert!(stderr.contains(&explained), "{code}: {stderr}");
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn real_run_in_container_mode_executes_bash_in_the_container() {
    let Some(image) = docker_image() else { return };
    let home = container_home(&image);
    let (_dir, workspace) = real_workspace();
    std::fs::write(workspace.join("app.log"), "public\n").unwrap();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("session.jsonl");
    let server = MockServer::start(vec![Reply::bash("c1", "id -u; cat app.log"), Reply::text("done")]).await;

    let output = zx_run(
        &server,
        &workspace,
        None,
        &home,
        &["--tools", "bash", "--session", session.to_str().unwrap(), "go"],
    )
    .await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let uid = owner(&workspace);
    let expected = if uid == 0 { 65534 } else { uid };
    assert!(
        tool_result(&server, 1).starts_with(&format!("{expected}\npublic\n")),
        "{}",
        tool_result(&server, 1)
    );
    let label = session_containers(&session);
    assert!(
        eventually(Duration::from_secs(15), || !docker_lists(&label)).await,
        "the container outlived zx-agent"
    );
}

/// 守护的是行为，而不是某一种机制：Docker 客户端在自己的进程组里运行；另外也观察到附着的
/// `docker run --sig-proxy=false` 客户端本身在 SIGINT 后会继续运行，所以即使没有单独的进程组，
/// 这个测试也能通过。
#[tokio::test]
async fn real_ctrl_c_in_chat_does_not_stop_the_container() {
    let Some(image) = docker_image() else { return };
    let home = container_home(&image);
    let (_dir, workspace) = real_workspace();
    let server = MockServer::start(vec![
        Reply::tool_call("r1", "read_file", &json!({"path": "/etc/os-release"})),
        Reply::text("done"),
    ])
    .await;
    // 用它自己的进程组代替终端的前台进程组。
    let mut chat = zx_agent_in(&workspace, Home::Agent(home.path()))
        .args(["chat", "--model", "mock"])
        .env("ZX_BASE_URL", &server.base_url)
        .args(["--tools", "read_file"])
        // 会话文件必须放在工作区之外；这个测试不需要会话文件。
        .arg("--no-session")
        .env("OPENAI_API_KEY", "sk-container-test")
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut errors = BufReader::new(chat.stderr.take().unwrap()).lines();
    let mut wait_for = async |needle: &str| {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let line = errors.next_line().await.unwrap().expect("chat ended early");
                if line.contains(needle) {
                    break;
                }
            }
        })
        .await
        .unwrap();
    };
    // 横幅在启动完成后输出，所以此时容器正在运行。
    wait_for("[chat] model=").await;
    let group = chat.id().unwrap().to_string();

    // 用 shell 内置命令，因为 procps-ng 的 kill（4.0.4）拒绝 `kill -INT -<group>`。
    let signalled = std::process::Command::new("sh")
        .args(["-c", r#"kill -INT -"$1""#, "sh", &group])
        .status()
        .unwrap();
    assert!(signalled.success(), "SIGINT was not sent to group {group}");
    wait_for("no active task").await;
    let mut stdin = chat.stdin.take().unwrap();
    stdin.write_all(b"which system is this?\n/quit\n").await.unwrap();
    drop(stdin);
    let status = ended(&mut chat).await;

    assert_eq!(status.code(), Some(0));
    let result = tool_result(&server, 1);
    assert!(result.contains("NAME="), "the container was gone: {result}");
}

#[tokio::test]
async fn real_a_killed_zx_agent_leaves_no_container_behind() {
    let Some(image) = docker_image() else { return };
    let home = container_home(&image);
    let (_dir, workspace) = real_workspace();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("session.jsonl");
    let server = MockServer::start(vec![Reply::bash("c1", "sleep 30")]).await;
    let mut agent = zx_agent_in(&workspace, Home::Agent(home.path()))
        .args(["run", "--model", "mock"])
        .env("ZX_BASE_URL", &server.base_url)
        .args(["--tools", "bash"])
        .args(["--session", session.to_str().unwrap(), "go"])
        .env("OPENAI_API_KEY", "sk-container-test")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // 模型请求在启动完成后到达，所以此时容器正在运行。
    server.wait_for_requests(1).await;
    let label = session_containers(&session);
    assert!(docker_lists(&label));

    // SIGKILL：zx-agent 不做任何清理；只剩下它的 docker 客户端的 stdin 被关闭。
    agent.kill().await.unwrap();

    assert!(
        eventually(Duration::from_secs(20), || !docker_lists(&label)).await,
        "the container outlived a killed zx-agent"
    );
}
