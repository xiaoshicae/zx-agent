//! 容器执行环境（`ContainerExecutor`）。用假 `docker` 程序的测试总会运行，不需要 Docker。对真实 Docker 的
//! `real_*` 只在 `ZX_DOCKER_TEST_IMAGE` 指定一个带 bash 的本地镜像时运行；CI 在 Linux 上拉取一个。
//! 未设置时这些测试输出一条说明后返回。程序在容器模式下的行为在 `crates/zx-cli/tests/container.rs`。

#![cfg(unix)]

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use zx_ai::Message;
use zx_ai::faux::{FauxProvider, FauxStep};
use zx_app::builtin::executor::{
    Access, CommandEnd, CommandOutput, ContainerConfig, ContainerExecutor, Executor, ShellCommand,
};
use zx_app::builtin::tools::{BashTool, ReadFileTool, WriteFileTool};
use zx_core::events::RunOutcome;
use zx_core::tools::{ExecutionMode, Tool};
use zx_testing::docker::{self, FakeDocker, after, owner, real_image, real_workspace};
use zx_testing::{config, driven, eventually, tool_context};

/// `fake` 代替 docker 时的容器设置。
fn container(fake: &FakeDocker) -> ContainerConfig {
    ContainerConfig {
        docker: fake.dir().join("docker"),
        ..ContainerConfig::new("fake:1")
    }
}

/// 以 `config` 启动一个挂载 `fake` 的工作区的容器。
async fn start(fake: &FakeDocker, config: ContainerConfig) -> anyhow::Result<ContainerExecutor> {
    ContainerExecutor::start(config, &fake.workspace(), "zx-agent-test").await
}

/// 以 [`container`] 的设置启动的容器。
async fn started(fake: &FakeDocker) -> ContainerExecutor {
    start(fake, container(fake)).await.unwrap()
}

/// 以 [`container`] 的设置启动时的报错。
async fn refused(fake: &FakeDocker) -> String {
    start(fake, container(fake)).await.err().unwrap().to_string()
}

async fn run(executor: &dyn Executor, workspace: &Path, command: &str, timeout: Duration) -> CommandOutput {
    let request = ShellCommand {
        command,
        cwd: workspace,
        timeout,
    };
    executor.run(&request, &CancellationToken::new()).await.unwrap()
}

/// 运行 `command`，`ready` 成立时取消它。
async fn run_cancelled_when(
    executor: &dyn Executor,
    workspace: &Path,
    command: &str,
    ready: impl FnMut() -> bool,
) -> CommandOutput {
    let cancel = CancellationToken::new();
    let request = ShellCommand {
        command,
        cwd: workspace,
        timeout: Duration::from_secs(60),
    };
    let cancelling = async {
        assert!(eventually(ready).await);
        cancel.cancel();
    };
    let (output, ()) = tokio::join!(executor.run(&request, &cancel), cancelling);
    output.unwrap()
}

fn captured_stdout(output: &CommandOutput) -> String {
    String::from_utf8_lossy(&output.stdout.bytes).into_owned()
}

#[tokio::test]
async fn start_runs_a_container_open_inside_its_walls_and_reports_its_platform() {
    let fake = FakeDocker::install();
    let user = container(&fake).user;

    let executor = started(&fake).await;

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
    let fake = FakeDocker::install();
    let config = ContainerConfig {
        workspace_access: Access::ReadOnly,
        rootfs_access: Access::ReadOnly,
        network: "none".into(),
        ..container(&fake)
    };

    start(&fake, config).await.unwrap();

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
    let fake = FakeDocker::install();
    let config = ContainerConfig {
        user: "0:0".into(),
        ..container(&fake)
    };

    let error = start(&fake, config).await.err().unwrap().to_string();

    assert!(error.contains("is root"), "{error}");
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn start_refuses_an_image_whose_commands_would_run_as_root() {
    let fake = FakeDocker::install();
    fake.answer("probe.code", "90");
    fake.answer("probe.err", "commands must not run as root (uid 0)");

    let error = refused(&fake).await;

    assert_eq!(
        error,
        "container image fake:1 cannot be used: commands must not run as root (uid 0)"
    );
}

#[tokio::test]
async fn start_reports_why_docker_run_failed() {
    let fake = FakeDocker::install();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");

    let error = refused(&fake).await;

    assert!(error.contains("docker run exited"), "{error}");
    assert!(error.contains("Unable to find image 'fake:1' locally"), "{error}");
}

#[tokio::test]
async fn start_rejects_an_image_that_lacks_a_required_program() {
    let fake = FakeDocker::install();
    fake.answer("probe.code", "91");
    fake.answer("probe.err", "the image lacks: bash");

    let error = refused(&fake).await;

    assert_eq!(error, "container image fake:1 cannot be used: the image lacks: bash");
}

#[tokio::test]
async fn start_explains_a_workspace_the_container_user_cannot_read() {
    let fake = FakeDocker::install();
    fake.answer("probe.code", "93");
    fake.answer("probe.err", "");
    let user = container(&fake).user;

    let error = refused(&fake).await;

    assert_eq!(
        error,
        format!(
            "user {user} cannot read the workspace {}; make it readable by others, or set container.user",
            fake.workspace().display()
        )
    );
}

#[tokio::test]
async fn start_explains_a_writable_workspace_the_container_user_cannot_write() {
    let fake = FakeDocker::install();
    fake.answer("probe.code", "98");
    fake.answer("probe.err", "");
    let user = container(&fake).user;

    let error = refused(&fake).await;

    assert_eq!(
        error,
        format!(
            "user {user} cannot write the workspace {}; set container.user to its owner, or mount it read-only (container.workspace = \"readOnly\")",
            fake.workspace().display()
        )
    );
}

#[tokio::test]
async fn commands_run_as_their_user_in_the_workspace_and_end_with_a_sweep() {
    let fake = FakeDocker::install();
    fake.answer("cmd.out", "hi\n");
    fake.answer("cmd.err", "warn\n");
    fake.answer("cmd.code", "3");
    let executor = started(&fake).await;

    let output = run(&executor, &fake.workspace(), "echo hi", Duration::from_secs(10)).await;

    assert_eq!(captured_stdout(&output), "hi\n");
    assert_eq!(output.stderr.bytes, b"warn\n");
    assert!(matches!(output.end, CommandEnd::Exited(3)), "{:?}", output.end);
    let user = container(&fake).user;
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
    let fake = FakeDocker::install();
    fake.answer("cmd.hang", "");
    let executor = started(&fake).await;

    let output = run(&executor, &fake.workspace(), "sleep 30", Duration::from_millis(100)).await;

    assert!(matches!(output.end, CommandEnd::TimedOut), "{:?}", output.end);
    assert_eq!(fake.execs("zx-agent-sweep").len(), 1);
}

#[tokio::test]
async fn a_cancelled_command_is_stopped_inside_the_container() {
    let fake = FakeDocker::install();
    fake.answer("cmd.hang", "");
    let executor = started(&fake).await;

    let runs = || fake.execs("zx-agent-run").len() == 1;
    let output = run_cancelled_when(&executor, &fake.workspace(), "sleep 30", runs).await;

    assert!(matches!(output.end, CommandEnd::Cancelled), "{:?}", output.end);
    assert_eq!(fake.execs("zx-agent-sweep").len(), 1);
}

/// 被取消时客户端可能还没让命令启动：它若留到清扫之后，由它启动的命令就没有谁来停止。
#[tokio::test]
async fn the_client_of_a_cancelled_command_is_gone_when_the_container_is_swept() {
    let fake = FakeDocker::install();
    fake.answer("cmd.hang", "");
    let executor = started(&fake).await;

    let client = fake.dir().join("cmd.pid");
    run_cancelled_when(&executor, &fake.workspace(), "sleep 30", || client.exists()).await;

    assert_eq!(fake.execs("zx-agent-sweep").len(), 1);
    assert!(!fake.dir().join("sweep.early").exists());
}

#[tokio::test]
async fn a_run_cancelled_before_it_starts_runs_nothing() {
    let fake = FakeDocker::install();
    let executor = started(&fake).await;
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
    let fake = FakeDocker::install();
    let executor = started(&fake).await;
    let workspace = fake.workspace();
    fake.answer("cmd.hang", "");
    tokio::select! {
        _ = run(&executor, &workspace, "sleep 30", Duration::from_secs(60)) => panic!("the command hangs"),
        started = eventually(|| fake.execs("zx-agent-run").len() == 1) => assert!(started),
    }
    // 从这里起每次清扫要一秒，足够在它进行时取消。
    fake.answer("sweep.slow", "");
    let swept = fake.execs("zx-agent-sweep").len();

    let sweeping = || fake.execs("zx-agent-sweep").len() > swept;
    let output = run_cancelled_when(&executor, &workspace, "echo never", sweeping).await;

    assert!(matches!(output.end, CommandEnd::Cancelled), "{:?}", output.end);
    assert_eq!(fake.execs("zx-agent-run").len(), 1, "a cancelled command was started");
    // 启动后立即被停止的命令可能来不及留下记录，但它结束后必有一次清扫；这里只有前一条命令的。
    assert_eq!(fake.execs("zx-agent-sweep").len(), swept + 1);
}

#[tokio::test]
async fn a_dropped_run_still_stops_its_command() {
    let fake = FakeDocker::install();
    fake.answer("cmd.hang", "");
    let executor = started(&fake).await;

    let workspace = fake.workspace();
    tokio::select! {
        _ = run(&executor, &workspace, "sleep 30", Duration::from_secs(60)) => panic!("the command hangs"),
        started = eventually(|| fake.execs("zx-agent-run").len() == 1) => assert!(started),
    }

    assert!(
        eventually(|| fake.execs("zx-agent-sweep").len() == 1).await,
        "no cleanup after the run future was dropped"
    );
}

#[tokio::test]
async fn tools_in_the_container_run_one_call_at_a_time() {
    let fake = FakeDocker::install();
    let executor: Arc<dyn Executor> = Arc::new(started(&fake).await);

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
    let fake = FakeDocker::install();
    fake.answer("cmd.hang", "");
    let bash = BashTool {
        executor: Arc::new(started(&fake).await),
        ..BashTool::default()
    };
    let provider = Arc::new(FauxProvider::new([
        FauxStep::tool_calls(vec![
            ("c1", "bash", json!({"command": "sleep 30"})),
            ("c2", "bash", json!({"command": "echo next"})),
        ]),
        FauxStep::text("done"),
    ]));
    let runner = driven(config(provider, vec![Arc::new(bash)])).await;

    let cancelling = async {
        assert!(eventually(|| fake.execs("zx-agent-run").len() == 1).await);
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
    let fake = FakeDocker::install();
    let executor = started(&fake).await;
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
    let fake = FakeDocker::install();
    let user = container(&fake).user;
    let executor = started(&fake).await;

    executor
        .write_file(Path::new("/srv/new/app.conf"), b"port = 8080\n".to_vec())
        .await
        .unwrap();

    assert_eq!(std::fs::read(fake.dir().join("write.in")).unwrap(), b"port = 8080\n");
    let call = &fake.execs("zx-agent-write")[0];
    assert_eq!(call[1..5], ["--interactive", "--user", user.as_str(), executor.name()]);
    // 路径与已发送的字节数，供脚本识别被截断的传输。
    assert_eq!(after(call, "zx-agent-write"), ["/srv/new/app.conf", "12"]);
}

#[tokio::test]
async fn file_writes_map_each_refusal_to_an_actionable_error() {
    let fake = FakeDocker::install();
    let executor = started(&fake).await;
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
    let fake = FakeDocker::install();
    let tool = WriteFileTool {
        executor: Arc::new(started(&fake).await),
        ..WriteFileTool::default()
    };
    // 比管道能容纳的更多，这样脚本开始读取之前，写入不可能结束。
    let contents = "x".repeat(4 * 1024 * 1024);
    let received = fake.dir().join("write.in");
    fake.answer("write.held", "");
    let ctx = tool_context(&fake.workspace());

    // 脚本一启动就丢弃，就像循环丢弃被取消运行的调用一样。
    let write = tool.execute(json!({"path": "/srv/app.conf", "content": contents}), &ctx);
    tokio::select! {
        started = eventually(|| fake.execs("zx-agent-write").len() == 1) => assert!(started),
        _ = write => panic!("the write ended before it was dropped"),
    }
    std::fs::remove_file(fake.dir().join("write.held")).unwrap();

    let complete = eventually(|| {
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
    let fake = FakeDocker::install();
    let executor = started(&fake).await;
    let pid = std::fs::read_to_string(fake.dir().join("run.pid")).unwrap();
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
        eventually(|| !alive()).await,
        "the docker run client outlived the executor"
    );
}

async fn start_real(image: &str, workspace: &Path) -> ContainerExecutor {
    ContainerExecutor::start(ContainerConfig::new(image), workspace, "zx-agent-test")
        .await
        .unwrap()
}

/// 容器中运行 `sleep 30` 的进程数。
const COUNT_SLEEPERS: &str =
    r#"for f in /proc/[0-9]*/cmdline; do tr '\0' ' ' < "$f" 2>/dev/null; echo; done | grep -c '^sleep 30'"#;

#[tokio::test]
async fn real_commands_run_as_the_agents_user_with_a_writable_workspace_and_network() {
    let Some(image) = real_image() else { return };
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
}

#[tokio::test]
async fn real_a_container_is_described_by_what_it_reports_about_itself() {
    let Some(image) = real_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let output = run(
        &executor,
        &workspace,
        r#"grep '^PRETTY_NAME=' /etc/os-release | cut -d'"' -f2; uname -r; uname -m"#,
        Duration::from_secs(30),
    )
    .await;

    let text = captured_stdout(&output);
    let [name, kernel, machine] = text.lines().collect::<Vec<_>>()[..] else {
        panic!("{text}");
    };
    let section = executor.environment_section(&workspace);
    let expected = format!("OS: {name}, Linux kernel {kernel} ({machine}), in a container from image {image}\n");
    assert!(section.starts_with(&expected), "{section}");
}

#[tokio::test]
async fn real_a_strict_container_has_a_read_only_workspace_and_root_and_no_network() {
    let Some(image) = real_image() else { return };
    let (_dir, workspace) = real_workspace();
    let config = ContainerConfig {
        user: "65534:65534".into(),
        workspace_access: Access::ReadOnly,
        rootfs_access: Access::ReadOnly,
        network: "none".into(),
        ..ContainerConfig::new(&image)
    };
    let executor = ContainerExecutor::start(config, &workspace, "zx-agent-test")
        .await
        .unwrap();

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
    let Some(image) = real_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;

    let output = run(&executor, &workspace, "sleep 30 | cat", Duration::from_secs(1)).await;

    assert!(matches!(output.end, CommandEnd::TimedOut), "{:?}", output.end);
    let left = run(&executor, &workspace, COUNT_SLEEPERS, Duration::from_secs(30)).await;
    assert_eq!(captured_stdout(&left).trim(), "0");
}

#[tokio::test]
async fn real_background_children_end_with_their_command() {
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let workspace = dir.path().canonicalize().unwrap();

    // 它的所有者（默认用户）能读它；nobody 不能。
    let config = ContainerConfig {
        user: "65534:65534".into(),
        ..ContainerConfig::new(&image)
    };
    let error = ContainerExecutor::start(config, &workspace, "zx-agent-test")
        .await
        .err()
        .unwrap()
        .to_string();

    assert!(error.contains("cannot read the workspace"), "{error}");
}

#[tokio::test]
async fn real_files_are_read_inside_the_container() {
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
    let (_dir, workspace) = real_workspace();
    let config = ContainerConfig {
        workspace_access: Access::ReadOnly,
        ..ContainerConfig::new(&image)
    };
    let executor = ContainerExecutor::start(config, &workspace, "zx-agent-test")
        .await
        .unwrap();

    let error = executor
        .write_file(&workspace.join("new.txt"), b"x".to_vec())
        .await
        .unwrap_err();

    assert!(error.contains("Read-only file system"), "{error}");
    assert!(!workspace.join("new.txt").exists());
}

#[tokio::test]
async fn real_dropping_the_executor_removes_the_container() {
    let Some(image) = real_image() else { return };
    let (_dir, workspace) = real_workspace();
    let executor = start_real(&image, &workspace).await;
    let name = executor.name().to_string();
    let filter = format!("name=^{name}$");
    assert!(docker::lists(&filter));

    drop(executor);

    assert!(
        eventually(|| !docker::lists(&filter)).await,
        "container {name} outlived its executor"
    );
}
