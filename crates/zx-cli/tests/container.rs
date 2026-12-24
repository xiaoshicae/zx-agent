//! 程序在容器模式下的行为：命令在容器里执行、审批、启动前的检查与失败时的说明。用假 `docker`
//! 程序的测试总会运行；`real_*` 只在设置了 `ZX_DOCKER_TEST_IMAGE` 时对真实 Docker 运行。
//! 容器执行环境自己的测试在 `crates/zx-app/tests/container.rs`。

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use zx_app::builtin::executor::ContainerConfig;
use zx_testing::docker::{self, FakeDocker, after, owner, real_image, real_workspace};
use zx_testing::fake_mcp::{Era, FakeMcp, tool};
use zx_testing::mock_server::{MockServer, Reply};
use zx_testing::program::{AgentHome, Home, ended, ended_output, output};
use zx_testing::{eventually, read_session_file, stderr};

use self::common::zx_agent_in;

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
    output(command).await
}

/// 模型请求 `index` 中的第一个工具结果。
fn tool_result(server: &MockServer, index: usize) -> String {
    server.requests()[index].tool_result_texts().remove(0)
}

#[tokio::test]
async fn run_in_container_mode_describes_the_container_and_runs_bash_there() {
    let home = container_home("fake:1");
    let fake = FakeDocker::install();
    fake.answer("cmd.out", "from-container\n");
    let workspace = fake.workspace();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("session.jsonl");
    let server = MockServer::start(vec![Reply::bash("c1", "echo hi"), Reply::text("done")]).await;

    let output = zx_run(
        &server,
        &workspace,
        Some(fake.dir()),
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
        .env("PATH", format!("{}:{path}", fake.dir().display()))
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
    let fake = FakeDocker::install();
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
    let fake = FakeDocker::install();
    let server = MockServer::start(vec![Reply::bash("c1", "rm -r build"), Reply::text("done")]).await;

    // 输入在回答之前结束，任务随之取消，调用不执行。
    let output = zx_chat_in_container(&fake, &server, "", "go\n").await;

    assert!(
        stderr(&output).contains("[approval] bash: rm -r build"),
        "{}",
        stderr(&output)
    );
    assert!(fake.execs("zx-agent-run").is_empty());
}

#[tokio::test]
async fn approving_every_call_also_runs_mcp_tools_the_agent_does_not_allow() {
    let fake = FakeDocker::install();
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
        Some(fake.dir()),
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
    let fake = FakeDocker::install();
    let workspace = fake.workspace();
    let server = MockServer::start(vec![]).await;

    // 相对于工作目录，且位于尚不存在的目录中。
    for session in ["session.jsonl", "logs/session.jsonl"] {
        let output = zx_run(
            &server,
            &workspace,
            Some(fake.dir()),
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
    let fake = FakeDocker::install();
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
        Some(fake.dir()),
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
    let fake = FakeDocker::install();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");
    let workspace = fake.workspace();
    let server = MockServer::start(vec![]).await;

    let output = zx_run(&server, &workspace, Some(fake.dir()), &home, &["go"]).await;

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let stderr = stderr(&output);
    assert!(stderr.contains("cannot start the container"), "{stderr}");
    assert!(stderr.contains("Unable to find image 'fake:1' locally"), "{stderr}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_container_that_cannot_start_leaves_no_session_file() {
    let home = container_home("fake:1");
    let fake = FakeDocker::install();
    fake.answer("run.fail", "Unable to find image 'fake:1' locally");
    let workspace = fake.workspace();
    let sessions = tempfile::tempdir().unwrap();
    let session = sessions.path().join("s.jsonl");
    let server = MockServer::start(vec![]).await;

    let output = zx_run(
        &server,
        &workspace,
        Some(fake.dir()),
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
        let fake = FakeDocker::install();
        fake.answer("probe.code", code);
        fake.answer("probe.err", "");
        let server = MockServer::start(vec![]).await;

        let output = zx_run(&server, &fake.workspace(), Some(fake.dir()), &home, &["go"]).await;

        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        let stderr = stderr(&output);
        let explained = format!(
            "cannot start the container: user {} {problem} {}; {advice}",
            ContainerConfig::new("fake:1").user,
            fake.workspace().display()
        );
        assert!(stderr.contains(&explained), "{code}: {stderr}");
        assert!(server.requests().is_empty());
    }
}

#[tokio::test]
async fn real_run_in_container_mode_executes_bash_in_the_container() {
    let Some(image) = real_image() else { return };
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
        eventually(|| !docker::lists(&label)).await,
        "the container outlived zx-agent"
    );
}

/// 守护的是行为，而不是某一种机制：Docker 客户端在自己的进程组里运行；另外也观察到附着的
/// `docker run --sig-proxy=false` 客户端本身在 SIGINT 后会继续运行，所以即使没有单独的进程组，
/// 这个测试也能通过。
#[tokio::test]
async fn real_ctrl_c_in_chat_does_not_stop_the_container() {
    let Some(image) = real_image() else { return };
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
    let Some(image) = real_image() else { return };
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
    assert!(docker::lists(&label));

    // SIGKILL：zx-agent 不做任何清理；只剩下它的 docker 客户端的 stdin 被关闭。
    agent.kill().await.unwrap();

    assert!(
        eventually(|| !docker::lists(&label)).await,
        "the container outlived a killed zx-agent"
    );
}
