//! 崩溃之后接着运行 `zx-agent`：没有结果的命令不重新执行，模型与 stderr 都得知它的结果未知。
//! 内核怎样区分各种中断在 `crates/zx-core/tests/interrupted_calls.rs`。

mod common;

use std::path::Path;
use std::process::Stdio;

use serde_json::json;
use tokio::process::Command;
use zx_ai::Message;
use zx_testing::mock_server::{MockServer, Reply};
use zx_testing::program::{Home, fake_model_config, write_config};
use zx_testing::{eventually, header, stderr, tool_call_answer};

use self::common::zx_agent_in;

/// 带 bash 对 mock 服务器执行 `zx-agent run`，不重试。
fn run_command(server: &MockServer, dir: &Path, args: &[&str]) -> Command {
    const KEY_VAR: &str = "ZX_RECOVERY_TEST_KEY";
    let home = dir.join(".zx-agent-home");
    write_config(&home, &fake_model_config(KEY_VAR, "", ""));
    let mut command = zx_agent_in(dir, Home::Agent(&home));
    command
        .args(["run", "--model", "mock", "--tools", "bash"])
        .args(args)
        .env("ZX_BASE_URL", &server.base_url)
        .env(KEY_VAR, "sk-recovery-test")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

#[tokio::test]
async fn run_reports_a_recovered_call_and_does_not_run_the_command_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut seed = zx_testing::create_session_file(&dir.path().join("session.jsonl"), header())
        .await
        .unwrap();
    seed.append_message(Message::user("fix it")).await.unwrap();
    let call = tool_call_answer("mock", "mock", "bash", json!({"command": "touch ran-again"}));
    seed.append_message(call).await.unwrap();
    seed.record_tool_call_started("c1", "bash").await.unwrap();
    drop(seed);
    let server = MockServer::start(vec![Reply::text("checked")]).await;

    let output = run_command(&server, dir.path(), &["--session", "session.jsonl", "continue"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("[recover] bash c1: started, result unknown"),
        "{stderr}"
    );
    assert!(!dir.path().join("ran-again").exists(), "the command ran again");
    let tool = server.requests()[0].tool_results().remove(0);
    assert_eq!(tool["tool_call_id"], "c1");
    assert!(
        tool["content"]
            .as_str()
            .unwrap()
            .starts_with("Result unknown: this call started")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_killed_run_is_recovered_by_the_next_run_without_repeating_the_command() {
    let dir = tempfile::tempdir().unwrap();
    // 命令记录每次执行并记下自己的 PID，以便测试之后停止它。
    let server = MockServer::start(vec![
        Reply::bash("c1", "echo ran >> runs.log; echo $$ > command.pid; exec sleep 30"),
        Reply::text("checked"),
    ])
    .await;
    let mut first = run_command(&server, dir.path(), &["--session", "session.jsonl", "start"])
        .spawn()
        .unwrap();
    // 命令执行时，它的开始记录已经写好了。
    let recorded_pid = || -> Option<u32> {
        let text = std::fs::read_to_string(dir.path().join("command.pid")).ok()?;
        text.trim().parse().ok()
    };
    assert!(
        eventually(|| recorded_pid().is_some()).await,
        "the command never started"
    );
    let pid = recorded_pid().unwrap();
    // SIGKILL：agent 没有机会记录结果或做清理。
    first.kill().await.unwrap();
    // 命令随 agent 一起成了孤儿进程；停止它，以免它活得比测试还久。
    std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();

    let output = run_command(&server, dir.path(), &["--session", "session.jsonl", "continue"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("[recover] bash c1: started, result unknown"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("runs.log")).unwrap(),
        "ran\n",
        "the command ran again"
    );
    let tool = server.requests()[1].tool_results().remove(0);
    assert_eq!(tool["tool_call_id"], "c1");
    assert!(
        tool["content"]
            .as_str()
            .unwrap()
            .starts_with("Result unknown: this call started")
    );
}
