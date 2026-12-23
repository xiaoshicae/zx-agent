//! 以独立进程对本地假服务器执行 `zx-agent run`：退出码、输出模式及其转义、会话与 `--continue`、
//! provider 与推理设置、预算、被拒绝的调用、追踪导出、config.toml 的代理，以及只有 main.rs
//! 做的接线。不需要网络和 API key。

mod common;
#[cfg(unix)]
#[path = "common/pty.rs"]
mod pty;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::process::Command;
use zx_ai::Message;
use zx_core::transcript::TranscriptHeader;
use zx_testing::fake_proxy::FakeProxy;
use zx_testing::http::{Request, read_request, silent_listener};
use zx_testing::mock_server::{MockServer, Reply, text_chunk};
use zx_testing::program::{
    AgentHome, Home, agent_text, ended, ended_output, fake_model_config, write_agent_file, write_config,
};
use zx_testing::{json_lines, stderr, stdout};

use self::common::zx_agent_in;

/// 程序从中读取 API key 的变量，以及它保存的假 key。
const KEY_VAR: &str = "ZX_RUN_CLI_TEST_KEY";
const KEY: &str = "sk-run-cli-test-key";

/// 若由终端执行就会设置终端标题的回答。
const TITLE_ANSWER: &str = "before\u{1b}]0;CANARY\u{7}after";

/// 每次运行请求的模型；假服务对任何模型都作答。
const MODEL: &str = "mock-model";

/// 一次不带工具、提问 `go` 的运行的参数。
const GO: [&str; 3] = ["--tools", "", "go"];

/// `dir` 中的 zx-agent 主目录：一个用于假模型的 config.toml，`[provider]` 表之前是 `top`，测试的
/// provider 键之后是 `rest`。
fn home(dir: &Path, top: &str, rest: &str) -> PathBuf {
    let home = dir.join(".zx-agent-home");
    write_config(&home, &fake_model_config(KEY_VAR, top, rest));
    home
}

/// 以 [`MODEL`] 与 `args` 执行 `zx-agent run`：在 `dir` 中对 `server` 运行，zx-agent 主目录为
/// `home`，设置了 API key，stdin 已关闭。
fn run_with_home(server: &MockServer, dir: &Path, home: &Path, args: &[&str]) -> Command {
    let mut command = zx_agent_in(dir, Home::Agent(home));
    command
        .args(["run", "--model", MODEL])
        .args(args)
        .env("ZX_BASE_URL", &server.base_url)
        .env(KEY_VAR, KEY)
        .stdin(Stdio::null());
    command
}

/// [`run_with_home`]，使用 `dir` 中的 zx-agent 主目录，其 config.toml 只有假模型。
fn run(server: &MockServer, dir: &Path, args: &[&str]) -> Command {
    run_with_home(server, dir, &home(dir, "", ""), args)
}

/// 在一个空的临时目录中把 [`run`] 执行完。
async fn run_once(server: &MockServer, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    run(server, dir.path(), args).output().await.unwrap()
}

/// 请求 `index` 的 `messages` 数组。
fn sent_messages(server: &MockServer, index: usize) -> Vec<Value> {
    server.requests()[index].body["messages"].as_array().unwrap().clone()
}

#[tokio::test]
async fn streaming_resource_limits_reach_the_provider() {
    // 一个超过 provider 默认上限（每个 SSE 事件 1 MiB）的事件。
    let server = MockServer::start(vec![Reply::text(&"x".repeat(1024 * 1024))]).await;
    let output = run_once(&server, &["--tools", "", "--output", "jsonl", "check"]).await;

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let events: Vec<Value> = json_lines(&stdout(&output));
    assert!(
        events
            .iter()
            .any(|event| event["message"]["providerError"]["kind"] == "resource_limit")
    );
}

#[tokio::test]
async fn repaired_session_tails_are_reported_on_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let mut session = zx_testing::create_session_file(&path, TranscriptHeader::new(dir.path()))
        .await
        .unwrap();
    session.append_message(Message::user("earlier")).await.unwrap();
    drop(session);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"type\":\"mess")
        .unwrap();
    let server = MockServer::start(vec![Reply::text("ok")]).await;

    let output = run(
        &server,
        dir.path(),
        &[
            "--tools",
            "",
            "--session",
            path.to_str().unwrap(),
            "--output",
            "jsonl",
            "continue",
        ],
    )
    .output()
    .await
    .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(stderr(&output).contains("recovered incomplete final record"));
    for line in stdout(&output).lines() {
        serde_json::from_str::<Value>(line).unwrap();
    }
}

#[tokio::test]
async fn a_completed_run_prints_the_answer_and_exits_0() {
    let server = MockServer::start(vec![Reply::text("All good.")]).await;

    let output = run_once(&server, &["--tools", "", "check"]).await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "All good.\n");
}

#[tokio::test]
async fn the_model_and_the_trace_export_are_reached_through_the_proxy_of_config_toml() {
    let server = MockServer::start(vec![Reply::text("All good.")]).await;
    let proxy = FakeProxy::start().await;
    // 一个从不回应的收集器：导出在半秒后放弃。
    let (collector, _exports) = silent_listener().await;
    let dir = tempfile::tempdir().unwrap();
    let rest = format!("[proxy]\nhttp = \"{}\"\n", proxy.url(Some("user:p%40ss")));

    let output = run_with_home(&server, dir.path(), &home(dir.path(), "", &rest), &GO)
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("http://{collector}/v1/traces"),
        )
        .env("OTEL_EXPORTER_OTLP_TRACES_TIMEOUT", "500")
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(stdout(&output), "All good.\n");
    // `user:p@ss`，即代理 URL 中解码后的用户名与密码。
    let credentials = Some("Basic dXNlcjpwQHNz".to_string());
    let asked = proxy.asked();
    let model = format!("POST {}/", server.base_url);
    assert!(
        asked
            .iter()
            .any(|asked| asked.line.starts_with(&model) && asked.authorization == credentials),
        "{asked:?}"
    );
    let export = format!("POST http://{collector}/v1/traces");
    assert!(
        asked
            .iter()
            .any(|asked| asked.line == export && asked.authorization == credentials),
        "{asked:?}"
    );
}

#[tokio::test]
async fn a_provider_error_exits_1() {
    let server = MockServer::start(vec![Reply::Status(401, "{\"error\":{\"message\":\"bad key\"}}")]).await;

    let output = run_once(&server, &["--tools", "", "check"]).await;

    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
}

#[tokio::test]
async fn the_model_request_limit_exits_3() {
    let server = MockServer::start(vec![Reply::bash("c1", "echo hi")]).await;

    let output = run_once(&server, &["--tools", "bash", "--max-model-requests", "1", "check"]).await;

    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
}

#[tokio::test]
async fn the_time_limit_exits_4() {
    let server = MockServer::start(vec![Reply::Stall(vec![])]).await;

    let output = run_once(&server, &["--tools", "", "--timeout-secs", "1", "check"]).await;

    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
}

#[tokio::test]
async fn an_answer_cut_short_by_the_time_limit_is_not_printed_as_the_answer() {
    let server = MockServer::start(vec![Reply::Stall(vec![text_chunk("The beginning of")])]).await;

    let output = run_once(&server, &["--tools", "", "--timeout-secs", "1", "check"]).await;

    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    // 文本留在会话里和 jsonl 的 run_end 中；stdout 只输出回答。
    assert_eq!(stdout(&output), "");
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_exits_5() {
    let server = MockServer::start(vec![Reply::Stall(vec![])]).await;
    let dir = tempfile::tempdir().unwrap();
    let child = run(&server, dir.path(), &["--tools", "", "check"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 请求一到达，运行就在进行中，信号处理器也已安装。
    server.wait_for_requests(1).await;
    zx_testing::signal(&child, "-TERM").await;

    let output = ended_output(child).await;

    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
}

#[cfg(unix)]
#[tokio::test]
async fn a_second_signal_ends_the_process_without_waiting_for_its_shutdown() {
    use std::os::unix::process::ExitStatusExt;

    let server = MockServer::start(vec![Reply::Stall(vec![])]).await;
    // 最后剩下的追踪发往一个从不回应的收集器：导出它们要耗尽整个导出超时。
    let (collector, mut exports) = silent_listener().await;
    let dir = tempfile::tempdir().unwrap();
    let mut child = run(&server, dir.path(), &["--tools", "", "check"])
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("http://{collector}/v1/traces"),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    server.wait_for_requests(1).await;
    zx_testing::signal(&child, "-INT").await;
    // 导出已经开始：第一个信号已结束运行。
    exports.recv().await.unwrap();

    zx_testing::signal(&child, "-INT").await;

    let status = ended(&mut child).await;
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
}

#[tokio::test]
async fn a_truncated_answer_is_printed_and_exits_6() {
    let server = MockServer::start(vec![Reply::truncated("Part")]).await;

    let home = AgentHome::agent("unattended", "continueOnLength = 0");
    let dir = tempfile::tempdir().unwrap();
    let output = run_with_home(&server, dir.path(), home.path(), &["--tools", "", "check"])
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(6), "{}", stderr(&output));
    assert_eq!(stdout(&output), "Part\n");
}

#[tokio::test]
async fn jsonl_output_is_one_event_per_line_ending_with_the_report() {
    let server = MockServer::start(vec![Reply::text("All good.")]).await;

    let output = run_once(&server, &["--tools", "", "--output", "jsonl", "check"]).await;

    let events: Vec<Value> = json_lines(&stdout(&output));
    assert_eq!(events[0]["type"], "run_start");
    let report = events.last().unwrap();
    assert_eq!(report["type"], "run_end");
    assert_eq!(report["report"]["outcome"], "completed");
    assert_eq!(report["report"]["finalText"], "All good.");
}

#[tokio::test]
async fn a_dash_reads_the_prompt_from_stdin() {
    let server = MockServer::start(vec![Reply::text("ok")]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut child = run(&server, dir.path(), &["--tools", "", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"from stdin").await.unwrap();
    // 关闭 stdin 即结束提示词的输入。
    drop(stdin);

    let output = child.wait_with_output().await.unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(sent_messages(&server, 0).last().unwrap()["content"], "from stdin");
}

#[tokio::test]
async fn bash_commands_cannot_read_the_api_key() {
    let server = MockServer::start(vec![
        Reply::bash("c1", &format!("printenv {KEY_VAR}; echo status=$?")),
        Reply::text("done"),
    ])
    .await;

    let output = run_once(&server, &["--tools", "bash", "check"]).await;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let tool_result = sent_messages(&server, 1)
        .into_iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    let content = tool_result["content"].as_str().unwrap();
    assert!(content.contains("status=1") && !content.contains(KEY), "{content}");
}

#[tokio::test]
async fn bash_running_unasked_on_this_machine_is_said_before_the_run() {
    let server = MockServer::start(vec![Reply::text("done"), Reply::text("done"), Reply::text("done")]).await;
    let notice = "[bash] nobody answers approvals: bash commands run on this machine without asking";

    let with_bash = run_once(&server, &["--tools", "bash", "go"]).await;
    assert_eq!(with_bash.status.code(), Some(0), "{}", stderr(&with_bash));
    assert!(stderr(&with_bash).contains(notice), "{}", stderr(&with_bash));

    // 没有 bash 就没有东西执行命令；跳过审批时，`[danger]` 已说明一切。
    let without_bash = run_once(&server, &GO).await;
    assert!(!stderr(&without_bash).contains("[bash]"), "{}", stderr(&without_bash));
    let skipped = run_once(&server, &["--dangerously-skip-approvals", "--tools", "bash", "go"]).await;
    assert_eq!(skipped.status.code(), Some(0), "{}", stderr(&skipped));
    assert!(stderr(&skipped).contains("[danger]"), "{}", stderr(&skipped));
    assert!(!stderr(&skipped).contains("[bash]"), "{}", stderr(&skipped));
}

#[tokio::test]
async fn the_system_prompt_states_the_environment() {
    let server = MockServer::start(vec![Reply::text("ok")]).await;

    let home = AgentHome::agent("unattended", "[permissions]\nallow = [\"bash(grep)\"]");
    let dir = tempfile::tempdir().unwrap();
    run_with_home(&server, dir.path(), home.path(), &["--tools", "bash", "check"])
        .output()
        .await
        .unwrap();

    let system = sent_messages(&server, 0)[0]["content"].as_str().unwrap().to_string();
    assert!(system.contains("<environment>\nOS: "), "{system}");
    // 权限是被强制执行的，而不是写在提示词里：提示词里没有命令策略段落，也没有审批段落，因为 agent
    // 拥有的工具都不会询问。
    assert!(!system.contains("<command_policy>"), "{system}");
    assert!(!system.contains("<approvals>"), "{system}");
}

#[tokio::test]
async fn inline_updates_are_sent_where_the_prompt_changed() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("two")]).await;
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("s.jsonl");
    let args = ["--tools", "", "--session", session.to_str().unwrap(), "check"];
    // 修改 agent 的说明会改变系统提示词的 `preamble` 段落。
    for instructions in ["Answer briefly.", "Answer at length."] {
        let agent = agent_text("extends = \"unattended\"", instructions);
        write_agent_file(&dir.path().join(".zx-agent-home"), "unattended", &agent);
        let output = run_with_home(
            &server,
            dir.path(),
            &home(dir.path(), "", "systemUpdates = 'inline'"),
            &args,
        )
        .output()
        .await
        .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }

    let messages = sent_messages(&server, 1);
    let roles: Vec<&str> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "system", "user"]);
    let update = messages[3]["content"].as_str().unwrap();
    assert!(
        update.starts_with("Updated system prompt section \"preamble\":\n\nAnswer at length."),
        "{update}"
    );
}

/// `dir` 中的 `first` 与 `second`，已创建，以系统解析后的形式表示。
fn two_directories(dir: &Path) -> (PathBuf, PathBuf) {
    let made = ["first", "second"].map(|name| {
        let path = dir.join(name);
        std::fs::create_dir(&path).unwrap();
        path.canonicalize().unwrap()
    });
    made.into()
}

#[tokio::test]
async fn a_continued_session_works_in_the_directory_it_started_in() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("two")]).await;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = two_directories(dir.path());
    let session = dir.path().join("s.jsonl");
    let args = ["--tools", "", "--session", session.to_str().unwrap(), "check"];
    // 由 `first` 中的进程开始，由 `second` 中的进程继续。
    for cwd in [&first, &second] {
        let output = run(&server, cwd, &args).output().await.unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    }

    let prompts: Vec<String> = sent_messages(&server, 1)
        .iter()
        .filter(|message| message["role"] == "system")
        .map(|message| message["content"].as_str().unwrap().to_string())
        .collect();
    let stated = format!("Working directory: {}", first.display());
    assert!(prompts[0].contains(&stated), "{prompts:?}");
    assert!(prompts.iter().all(|prompt| !prompt.contains("second")), "{prompts:?}");
}

#[tokio::test]
async fn continuing_a_session_with_another_cwd_is_refused_before_any_request() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("never sent")]).await;
    let dir = tempfile::tempdir().unwrap();
    let (first, second) = two_directories(dir.path());
    let session = dir.path().join("s.jsonl");
    let run_in = |cwd: &Path| {
        let args = [
            "--tools",
            "",
            "--session",
            session.to_str().unwrap(),
            "--cwd",
            cwd.to_str().unwrap(),
            "check",
        ];
        run(&server, dir.path(), &args)
    };
    let started = run_in(&first).output().await.unwrap();
    assert_eq!(started.status.code(), Some(0), "{}", stderr(&started));

    let elsewhere = run_in(&second).output().await.unwrap();

    assert_eq!(elsewhere.status.code(), Some(2), "{}", stderr(&elsewhere));
    let error = stderr(&elsewhere);
    assert!(error.contains("is not where the session works"), "{error}");
    assert!(error.contains(&first.display().to_string()), "{error}");
    assert_eq!(server.requests().len(), 1);
    // 再次给出同一个目录，会继续该会话。
    let again = run_in(&first).output().await.unwrap();
    assert_eq!(again.status.code(), Some(0), "{}", stderr(&again));
}

#[tokio::test]
async fn a_session_whose_directory_is_gone_is_not_continued() {
    let server = MockServer::start(vec![Reply::text("one"), Reply::text("never sent")]).await;
    let dir = tempfile::tempdir().unwrap();
    let (first, _) = two_directories(dir.path());
    let session = dir.path().join("s.jsonl");
    let args = ["--tools", "", "--session", session.to_str().unwrap(), "check"];
    let started = run(&server, &first, &args).output().await.unwrap();
    assert_eq!(started.status.code(), Some(0), "{}", stderr(&started));
    std::fs::remove_dir_all(&first).unwrap();

    let continued = run(&server, dir.path(), &args).output().await.unwrap();

    assert_eq!(continued.status.code(), Some(2), "{}", stderr(&continued));
    let error = stderr(&continued);
    assert!(
        error.contains("the session's working directory no longer exists"),
        "{error}"
    );
    assert!(error.contains(&first.display().to_string()), "{error}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_answer_written_to_a_pipe_keeps_its_exact_text() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text(TITLE_ANSWER)]).await;
    let output = run(&server, dir.path(), &GO).output().await.unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), format!("{TITLE_ANSWER}\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn an_answer_written_to_a_terminal_cannot_drive_it() {
    use tokio::io::AsyncReadExt;

    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text(TITLE_ANSWER)]).await;
    let (mut terminal, slave) = pty::open();
    let mut command = run(&server, dir.path(), &GO);
    command.stdout(Stdio::from(slave)).stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    // 子进程持有终端唯一的另一份副本，所以它退出时读取就结束。
    drop(command);
    let reader = tokio::spawn(async move {
        let mut seen = Vec::new();
        let mut chunk = [0u8; 4096];
        while let Ok(read) = terminal.read(&mut chunk).await {
            if read == 0 {
                break;
            }
            seen.extend_from_slice(&chunk[..read]);
        }
        seen
    });
    let status = ended(&mut child).await;
    assert_eq!(status.code(), Some(0));
    let seen = tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&seen);
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(text.contains("before\\u{1b}]0;CANARY\\u{7}after"), "{text:?}");
}

#[tokio::test]
async fn progress_and_report_lines_escape_terminal_control_characters() {
    let dir = tempfile::tempdir().unwrap();
    // 模型调用一个不存在的工具，然后服务器以一个试图清屏的响应体失败。两段文本都到达 stderr。
    let server = MockServer::start(vec![
        Reply::tool_call("c1", "x\u{1b}[2J", &json!({})),
        Reply::Status(400, "bad\u{1b}[2J"),
    ])
    .await;
    let output = run(&server, dir.path(), &["go"]).output().await.unwrap();
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(server.requests().len(), 2, "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    assert!(stderr.contains("x\\u{1b}[2J"), "{stderr}");
    assert!(stderr.contains("bad\\u{1b}[2J"), "{stderr}");
}

#[tokio::test]
async fn a_second_run_cannot_write_a_session_that_another_run_is_writing() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let chunks = vec![text_chunk("first")];
    let server = MockServer::start(vec![
        Reply::Gate {
            chunks,
            release: release.clone(),
        },
        Reply::text("second"),
    ])
    .await;
    let mut first = run(&server, dir.path(), &GO);
    first
        .args(["--session", session.to_str().unwrap()])
        .stdout(Stdio::piped());
    let first = first.spawn().unwrap();
    // 第一次运行已写入它的输入，正在等待模型。
    server.wait_for_requests(1).await;
    let before = std::fs::read(&session).unwrap();

    let second = run(&server, dir.path(), &GO)
        .args(["--session", session.to_str().unwrap()])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&second);
    assert_eq!(second.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("is in use"), "{stderr}");
    assert_eq!(
        std::fs::read(&session).unwrap(),
        before,
        "the second run wrote to the session"
    );
    release.notify_one();
    let first = ended_output(first).await;
    assert_eq!(first.status.code(), Some(0));
    assert_eq!(server.requests().len(), 1, "the second run sent a request");
}

#[cfg(unix)]
#[tokio::test]
async fn commands_cannot_see_the_headers_for_a_trace_collector() {
    const TOKEN: &str = "Authorization=Bearer collector-secret";
    let dir = tempfile::tempdir().unwrap();
    let command = "echo \"headers=[$OTEL_EXPORTER_OTLP_HEADERS] traces=[$OTEL_EXPORTER_OTLP_TRACES_HEADERS] \
                   metrics=[$OTEL_EXPORTER_OTLP_METRICS_HEADERS]\"";
    let server = MockServer::start(vec![Reply::bash("c", command), Reply::text("done")]).await;
    let output = run(&server, dir.path(), &["--tools", "bash", "go"])
        .env("OTEL_EXPORTER_OTLP_HEADERS", TOKEN)
        .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", TOKEN)
        .env("OTEL_EXPORTER_OTLP_METRICS_HEADERS", TOKEN)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let result = server.requests()[1].body["messages"].to_string();
    assert!(result.contains("headers=[] traces=[] metrics=[]"), "{result}");
    assert!(!result.contains("collector-secret"), "{result}");
}

#[tokio::test]
async fn extra_fields_reach_the_model_and_the_audit() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("ok")]).await;
    let fields = r#"extraFields = { thinking = { type = "disabled" }, reasoning_effort = "low" }"#;
    let output = run_with_home(&server, dir.path(), &home(dir.path(), "", fields), &GO)
        .args(["--session", "audit.jsonl"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let body = &server.requests()[0].body;
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert_eq!(body["reasoning_effort"], json!("low"));
    let audit = std::fs::read_to_string(dir.path().join("audit.jsonl")).unwrap();
    let config = json_lines(&audit)
        .into_iter()
        .find(|record| record["type"] == "request_config")
        .unwrap();
    // 按映射比较：TOML 表中键的顺序由 toml crate 决定。
    assert_eq!(
        config["config"]["providerOptions"]["extraFields"],
        json!({"thinking": {"type": "disabled"}, "reasoning_effort": "low"}),
        "{audit}"
    );
}

#[tokio::test]
async fn the_reasoning_level_reaches_the_model_in_the_chosen_format_and_the_audit() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("ok"), Reply::text("ok"), Reply::text("ok")]).await;
    let cases: [(&str, &str, &str, Value); 3] = [
        (
            "reasoning = 'high'",
            "",
            "effort.jsonl",
            json!({"reasoning_effort": "high"}),
        ),
        (
            "reasoning = 'off'",
            "reasoningFormat = 'thinking'",
            "thinking.jsonl",
            json!({"thinking": {"type": "disabled"}}),
        ),
        ("", "", "unset.jsonl", json!({})),
    ];
    for (index, (top, provider, session, expected)) in cases.into_iter().enumerate() {
        let output = run_with_home(&server, dir.path(), &home(dir.path(), top, provider), &GO)
            .args(["--session", session])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let body = &server.requests()[index].body;
        let mut sent = serde_json::Map::new();
        for field in ["reasoning_effort", "thinking", "reasoning"] {
            if let Some(value) = body.get(field) {
                sent.insert(field.into(), value.clone());
            }
        }
        assert_eq!(Value::Object(sent), expected, "{top} {provider}");
    }
    let effort = std::fs::read_to_string(dir.path().join("effort.jsonl")).unwrap();
    assert!(effort.contains(r#""reasoning":"high""#), "{effort}");
    let thinking = std::fs::read_to_string(dir.path().join("thinking.jsonl")).unwrap();
    assert!(thinking.contains(r#""reasoning":"off""#), "{thinking}");
    assert!(thinking.contains(r#""reasoningFormat":"thinking""#), "{thinking}");
    let unset = std::fs::read_to_string(dir.path().join("unset.jsonl")).unwrap();
    assert!(!unset.contains("reasoning"), "{unset}");
}

#[tokio::test]
async fn the_output_limit_reaches_the_model_in_the_chosen_field_and_the_audit() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("ok"), Reply::text("ok")]).await;
    let cases = [
        ("", "default.jsonl", "max_tokens", "max_completion_tokens"),
        (
            "maxTokensField = 'max_completion_tokens'",
            "newer.jsonl",
            "max_completion_tokens",
            "max_tokens",
        ),
    ];
    for (index, (provider, session, sent, unsent)) in cases.into_iter().enumerate() {
        let output = run_with_home(&server, dir.path(), &home(dir.path(), "maxTokens = 77", provider), &GO)
            .args(["--session", session])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let body = &server.requests()[index].body;
        assert_eq!(body[sent], 77, "{provider}: {body}");
        assert!(body.get(unsent).is_none(), "{provider}: {body}");
    }
    let default = std::fs::read_to_string(dir.path().join("default.jsonl")).unwrap();
    assert!(!default.contains("maxTokensField"), "{default}");
    let newer = std::fs::read_to_string(dir.path().join("newer.jsonl")).unwrap();
    assert!(newer.contains(r#""maxTokensField":"max_completion_tokens""#), "{newer}");
}

/// 对 `server` 执行 `zx-agent run --continue`，不带提示词。
fn run_continue(server: &MockServer, dir: &Path) -> Command {
    run(server, dir, &["--continue", "--tools", ""])
}

#[tokio::test]
async fn continue_answers_again_after_a_failed_run_without_repeating_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![
        Reply::Status(400, r#"{"error":{"message":"bad request"}}"#),
        Reply::text("second try"),
        Reply::text("must not be requested"),
    ])
    .await;
    let failed = run(&server, dir.path(), &GO)
        .args(["--session", "s.jsonl"])
        .output()
        .await
        .unwrap();
    assert_eq!(failed.status.code(), Some(1));

    let continued = run_continue(&server, dir.path())
        .args(["--session", "s.jsonl"])
        .output()
        .await
        .unwrap();

    assert_eq!(continued.status.code(), Some(0), "{}", stderr(&continued));
    assert_eq!(stdout(&continued), "second try\n");
    let requests = server.requests();
    let users: Vec<&Value> = requests[1].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["content"], "go");

    // 以完成的回答结束时，没有可以继续的内容。
    let finished = run_continue(&server, dir.path())
        .args(["--session", "s.jsonl"])
        .output()
        .await
        .unwrap();
    assert_eq!(finished.status.code(), Some(1));
    assert!(stderr(&finished).contains("ends with a finished answer"));
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn continue_needs_an_existing_session_and_no_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("never sent")]).await;
    for (extra, expected) in [
        (&[][..], "--session"),
        (&["--session", "missing.jsonl"][..], "missing.jsonl does not exist"),
        (&["--session", "s.jsonl", "a prompt"][..], "cannot be used with"),
    ] {
        let output = run_continue(&server, dir.path()).args(extra).output().await.unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{extra:?}: {stderr}");
        assert!(stderr.contains(expected), "{extra:?}: {stderr}");
    }
    assert!(server.requests().is_empty());
    assert!(!dir.path().join("missing.jsonl").exists());
}

#[tokio::test]
async fn deltas_without_jsonl_output_are_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("never sent")]).await;
    for extra in [&["--deltas"][..], &["--deltas", "--output", "text"]] {
        let output = run(&server, dir.path(), &GO).args(extra).output().await.unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "{extra:?}: {stderr}");
        assert!(
            stderr.contains("error: the argument '--deltas' can only be used with '--output jsonl'"),
            "{extra:?}: {stderr}"
        );
        assert!(stderr.contains("Usage: zx-agent run"), "{extra:?}: {stderr}");
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn filling_missing_reasoning_is_off_unless_asked_and_the_audit_records_the_choice() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("ok"), Reply::text("ok")]).await;
    for (provider, session, filled) in [
        ("", "off.jsonl", false),
        ("fillMissingReasoning = true", "on.jsonl", true),
    ] {
        let output = run_with_home(&server, dir.path(), &home(dir.path(), "", provider), &GO)
            .args(["--session", session])
            .output()
            .await
            .unwrap();
        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{session}: {stderr}");
        let audit = std::fs::read_to_string(dir.path().join(session)).unwrap();
        assert!(audit.contains(r#""version":3"#), "{audit}");
        assert_eq!(audit.contains(r#""fillMissingReasoning":true"#), filled, "{audit}");
    }
}

#[tokio::test]
async fn jsonl_events_carry_the_envelope_of_their_run() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("ok")]).await;

    // 带上流式增量，让运行的每个事件都写出来。
    let output = run(&server, dir.path(), &GO)
        .args(["--output", "jsonl", "--deltas"])
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let lines: Vec<Value> = json_lines(&stdout(&output));
    for (index, line) in lines.iter().enumerate() {
        // 是 7：从这一版起，失败回答的 `providerError` 带有 provider 报告的失败种类。
        assert_eq!(line["schemaVersion"], 7, "{line}");
        assert_eq!(line["seq"], index + 1, "{line}");
        assert_eq!(line["runId"], lines[0]["runId"], "{line}");
        assert!(line["sessionId"].is_string() && line["atMs"].is_u64(), "{line}");
    }
    assert_eq!(lines[0]["type"], "run_start");
    // 紧随其后的是运行的第一次尝试。
    assert_eq!(
        (lines[1]["type"].clone(), lines[1]["attempt"].clone()),
        (json!("attempt_start"), json!(1))
    );
    let end = lines.last().unwrap();
    assert_eq!(
        (end["type"].clone(), end["report"]["finalText"].clone()),
        (json!("run_end"), json!("ok"))
    );
}

/// 一个被截断的回答（`run` 会请模型续写它，unattended agent 的 `continueOnLength` 为 1），
/// 然后是其余部分。假服务的每个回答报告 12 个 token：输入 10 个，输出 2 个。
async fn two_answers() -> MockServer {
    MockServer::start(vec![Reply::truncated("part one, "), Reply::text("part two")]).await
}

#[tokio::test]
async fn the_token_budget_ends_a_run_with_exit_code_7_before_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;

    let output = run(&server, dir.path(), &GO)
        .args(["--token-budget", "12"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(7), "{stderr}");
    // 回答被截断，续写它需要再发一个请求，而预算已不够。
    assert!(
        stderr.contains("outcome=budget_exhausted budget=token_budget truncated=true"),
        "{stderr}"
    );
    assert!(
        stderr.contains("token budget reached (12 tokens used, token_budget = 12); the answer was cut off"),
        "{stderr}"
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn the_last_request_may_take_a_run_over_its_token_budget() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;

    let output = run(&server, dir.path(), &GO)
        .args(["--token-budget", "13"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout(&output), "part one, part two\n");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn the_agent_sets_the_token_budget_and_zero_on_the_command_line_disables_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = AgentHome::agent("unattended", "[limits]\ntokenBudget = 12\n");

    let limited = two_answers().await;
    let output = run_with_home(&limited, dir.path(), home.path(), &GO)
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
    assert_eq!(limited.requests().len(), 1);

    let unlimited = two_answers().await;
    let output = run_with_home(&unlimited, dir.path(), home.path(), &GO)
        .args(["--token-budget", "0"])
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(unlimited.requests().len(), 2);
}

/// 一个 config.toml，其中模型 [`MODEL`] 对假服务的每个回答收费 0.01（10 个输入 token，每百万 1000；
/// 输出免费）。单位就是价格所用的单位，例如人民币（CNY）。
fn priced_config() -> AgentHome {
    AgentHome::new(&format!(
        "[[models]]\nid = \"{MODEL}\"\ncost = {{ input = 1000.0, output = 0.0 }}\n"
    ))
}

#[tokio::test]
async fn the_cost_budget_ends_a_run_with_exit_code_8_before_the_next_request() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;
    let home = priced_config();

    let output = run_with_home(&server, dir.path(), home.path(), &GO)
        .args(["--cost-budget", "0.01"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(8), "{stderr}");
    assert!(
        stderr.contains("outcome=budget_exhausted budget=cost_budget truncated=true"),
        "{stderr}"
    );
    assert!(stderr.contains("cost=0.0100"), "{stderr}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_cost_budget_without_prices_for_the_model_is_a_configuration_error() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;

    let output = run(&server, dir.path(), &GO)
        .args(["--cost-budget", "0.01"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("[[models]]"), "{stderr}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn an_error_shows_what_its_causes_quote_with_control_characters_escaped() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;

    let output = run(&server, dir.path(), &GO)
        .args(["--cwd", "missing-\u{1b}[31m-dir"])
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("missing-\\u{1b}[31m-dir"), "{stderr}");
    assert!(!stderr.contains('\u{1b}'), "{stderr}");
}

#[tokio::test]
async fn a_negative_cost_budget_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let server = two_answers().await;

    let output = run(&server, dir.path(), &GO)
        .args(["--cost-budget=-1"])
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(server.requests().is_empty());
}

/// `run` 带 bash，除 `ls` 外都要询问，对接的模型先执行 `echo hi` 再作答：没有人能批准这条命令，
/// 所以它被拒绝。
async fn run_with_a_denied_command(extra: &[&str]) -> std::process::Output {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::bash("c", "echo hi"), Reply::text("done")]).await;
    let home = AgentHome::agent("unattended", "[permissions]\nask = [\"bash\"]\nallow = [\"bash(ls)\"]");
    run_with_home(&server, dir.path(), home.path(), &["--tools", "bash"])
        .args(extra)
        .arg("go")
        .output()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_completed_run_with_a_denied_call_exits_0_and_reports_the_count() {
    let output = run_with_a_denied_command(&[]).await;

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("denied_calls=1"), "{stderr}");
}

#[tokio::test]
async fn fail_on_denied_exits_9_when_a_completed_run_had_a_denied_call() {
    let output = run_with_a_denied_command(&["--fail-on-denied"]).await;

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(9), "{stderr}");
    assert!(stderr.contains("outcome=completed"), "{stderr}");
}

#[tokio::test]
async fn fail_on_denied_keeps_exit_code_0_when_nothing_was_denied() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("done")]).await;

    let output = run(&server, dir.path(), &GO)
        .arg("--fail-on-denied")
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("denied_calls"), "{stderr}");
}

/// 一个追踪收集器：记录每个 OTLP/HTTP 请求，并回应为已接受。
async fn collector() -> (String, Arc<Mutex<Vec<Request>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            if let Some(request) = read_request(&mut stream).await {
                log.lock().unwrap().push(request);
            }
            let accepted = "HTTP/1.1 200 OK\r\ncontent-type: application/x-protobuf\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
            stream.write_all(accepted.as_bytes()).await.ok();
        }
    });
    (endpoint, received)
}

fn contains(body: &[u8], text: &str) -> bool {
    contains_bytes(body, text.as_bytes())
}

fn contains_bytes(body: &[u8], bytes: &[u8]) -> bool {
    body.windows(bytes.len()).any(|window| window == bytes)
}

/// 十六进制 ID 发送时的字节。
fn hex(id: &str) -> Vec<u8> {
    (0..id.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&id[at..at + 2], 16).unwrap())
        .collect()
}

#[tokio::test]
async fn a_run_exports_its_trace_only_when_an_endpoint_is_configured() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, received) = collector().await;

    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let output = run(&server, dir.path(), &GO)
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint)
        .output()
        .await
        .unwrap();
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("[otel] exporting traces over OTLP/HTTP"), "{stderr}");
    {
        let requests = received.lock().unwrap();
        // 进程在退出前导出 span，且不导出指标，即使所用的端点变量本可同时指定两者。
        let paths: Vec<&str> = requests.iter().map(|request| request.path.as_str()).collect();
        assert_eq!(paths, ["/v1/traces"]);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.header("content-type"), Some("application/x-protobuf"));
        // Protobuf 按原样保存字符串：服务名，以及运行 span 的一个属性。
        assert!(contains(&request.body, "zx-agent"));
        assert!(contains(&request.body, "zx.run.id"));
        assert!(!contains(&request.body, "the answer"), "no content leaves the process");
    }

    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let output = run(&server, dir.path(), &GO)
        .env("OTEL_SERVICE_NAME", "not-a-reason-to-export")
        .output()
        .await
        .unwrap();
    let stderr = zx_testing::stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("[otel]"), "{stderr}");
    assert_eq!(received.lock().unwrap().len(), 1, "nothing more was sent");
}

#[tokio::test]
async fn spans_that_reach_no_collector_are_counted_on_stderr_and_leave_the_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("the answer")]).await;

    let output = run(&server, dir.path(), &GO)
        // 没有程序监听的端口。
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
        .output()
        .await
        .unwrap();

    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    // 运行、尝试、步骤与请求各一个。
    assert!(
        stderr.contains("[otel] 4 of 4 spans were not exported: Operation failed: "),
        "{stderr}"
    );
}

/// 在 `dir` 中一次运行唯一的一次追踪导出的请求体：描述资源的变量设为 `resource`，
/// 追踪的其他变量不设置。
async fn exported_trace(dir: &Path, resource: &[(&str, &str)]) -> Vec<u8> {
    let (endpoint, received) = collector().await;
    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let mut command = run(&server, dir, &GO);
    command.env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", format!("{endpoint}/v1/traces"));
    for (name, value) in resource {
        command.env(name, value);
    }
    let output = command.output().await.unwrap();
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let mut requests = received.lock().unwrap();
    assert_eq!(requests.len(), 1, "one export, at the end");
    requests.remove(0).body
}

/// OTLP/protobuf 导出中属性 `key` 的字符串值；有多个属性用这个键时取第一个。属性是一个 `KeyValue`：
/// 键是字段 1，值是字段 2，值为一个 `AnyValue`，其字段 1 是字符串。每个字段依次是它的标签、
/// 长度（对这些测试里这么短的键和值只占一个字节）与字节内容。
fn attribute(body: &[u8], key: &str) -> Option<String> {
    let mut key_field = vec![0x0a, u8::try_from(key.len()).unwrap()];
    key_field.extend_from_slice(key.as_bytes());
    key_field.push(0x12);
    let at = body.windows(key_field.len()).position(|window| window == key_field)? + key_field.len();
    let [_, 0x0a, length, rest @ ..] = body.get(at..)? else {
        return None;
    };
    let value = rest.get(..usize::from(*length))?;
    Some(String::from_utf8(value.to_vec()).unwrap())
}

#[tokio::test]
async fn otel_service_name_names_the_service_over_the_resource_attributes() {
    let dir = tempfile::tempdir().unwrap();
    for resource in [
        vec![("OTEL_SERVICE_NAME", "from-the-variable")],
        vec![
            ("OTEL_SERVICE_NAME", "from-the-variable"),
            ("OTEL_RESOURCE_ATTRIBUTES", "service.name=from-the-attributes"),
        ],
    ] {
        let body = exported_trace(dir.path(), &resource).await;
        assert_eq!(
            attribute(&body, "service.name").as_deref(),
            Some("from-the-variable"),
            "{resource:?}"
        );
    }
}

#[tokio::test]
async fn a_service_name_in_the_resource_attributes_comes_before_the_programs_name() {
    let dir = tempfile::tempdir().unwrap();
    let resource = "service.name=from-the-attributes,deployment.environment.name=staging";

    let body = exported_trace(dir.path(), &[("OTEL_RESOURCE_ATTRIBUTES", resource)]).await;

    assert_eq!(attribute(&body, "service.name").as_deref(), Some("from-the-attributes"));
    // 其他属性保留：用户的，以及 SDK 自己的。
    assert_eq!(
        attribute(&body, "deployment.environment.name").as_deref(),
        Some("staging")
    );
    assert_eq!(attribute(&body, "telemetry.sdk.language").as_deref(), Some("rust"));
}

#[tokio::test]
async fn the_service_takes_the_programs_name_when_the_environment_names_none() {
    let dir = tempfile::tempdir().unwrap();

    let body = exported_trace(dir.path(), &[]).await;

    assert_eq!(attribute(&body, "service.name").as_deref(), Some("zx-agent"));
}

#[tokio::test]
async fn a_run_continues_the_trace_that_traceparent_names() {
    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT_SPAN_ID: &str = "00f067aa0ba902b7";
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, received) = collector().await;
    let traces = format!("{endpoint}/v1/traces");

    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let output = run(&server, dir.path(), &GO)
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &traces)
        .env("TRACEPARENT", format!("00-{TRACE_ID}-{PARENT_SPAN_ID}-01"))
        .output()
        .await
        .unwrap();
    let stderr = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("[otel] exporting traces over OTLP/HTTP"), "{stderr}");
    assert!(
        stderr.contains("[otel] continuing trace 4bf92f3577b34da6a3ce929d0e0e4736"),
        "{stderr}"
    );
    {
        let requests = received.lock().unwrap();
        assert_eq!(requests.len(), 1, "only traces were configured");
        assert_eq!(requests[0].path, "/v1/traces");
        // Protobuf 把 ID 存为字节：调用方的追踪，以及作为运行父级的调用方 span。
        assert!(contains_bytes(&requests[0].body, &hex(TRACE_ID)));
        assert!(contains_bytes(&requests[0].body, &hex(PARENT_SPAN_ID)));
    }

    // 不是 traceparent 的值会被报告；运行在自己的追踪里继续。
    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let output = run(&server, dir.path(), &GO)
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &traces)
        .env("TRACEPARENT", "not-a-traceparent")
        .output()
        .await
        .unwrap();
    let stderr = zx_testing::stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(
            "[otel] TRACEPARENT is not a W3C traceparent: \"not-a-traceparent\"; the run starts a trace of its own"
        ),
        "{stderr}"
    );
    let requests = received.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!contains_bytes(&requests[1].body, &hex(TRACE_ID)));
}

#[tokio::test]
async fn a_closed_stdout_leaves_the_exit_code_to_the_outcome() {
    let dir = tempfile::tempdir().unwrap();
    for mode in ["text", "jsonl"] {
        let server = MockServer::start(vec![Reply::text("the answer")]).await;
        let mut child = run(&server, dir.path(), &GO)
            .args(["--output", mode])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // 本该读取输出的一方在运行开始前就已离开。
        drop(child.stdout.take());

        let output = child.wait_with_output().await.unwrap();

        let stderr = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{mode}: {stderr}");
        assert_eq!(server.requests().len(), 1, "{mode}");
    }
}

#[tokio::test]
async fn a_closed_stderr_leaves_the_exit_code_to_the_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start(vec![Reply::text("the answer")]).await;
    let mut child = run(&server, dir.path(), &GO)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 本该读取进度与报告行的一方在运行开始前就已离开。
    drop(child.stderr.take());

    let output = child.wait_with_output().await.unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout(&output), "the answer\n");
}

/// 一个透明像素的 PNG，base64 编码。
const ONE_PIXEL_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

/// `dir/dot.png`，一个只有一个像素的 PNG。
fn write_dot(dir: &Path) {
    use base64::Engine;

    let png = base64::engine::general_purpose::STANDARD.decode(ONE_PIXEL_PNG).unwrap();
    std::fs::write(dir.join("dot.png"), png).unwrap();
}

#[tokio::test]
async fn an_at_argument_attaches_an_image_to_the_prompt_read_from_stdin() {
    let server = MockServer::start(vec![Reply::text("a dot")]).await;
    let dir = tempfile::tempdir().unwrap();
    write_dot(dir.path());
    let home = home(
        dir.path(),
        "",
        "[[models]]\nid = \"mock-model\"\ninput = [\"text\", \"image\"]",
    );
    let mut child = run_with_home(&server, dir.path(), &home, &["--tools", "", "@dot.png", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"what is this?").await.unwrap();
    drop(stdin);

    let output = child.wait_with_output().await.unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let url = format!("data:image/png;base64,{ONE_PIXEL_PNG}");
    assert_eq!(
        sent_messages(&server, 0).last().unwrap()["content"],
        json!([{"type": "image_url", "image_url": {"url": url}}, {"type": "text", "text": "what is this?"}])
    );
}

#[tokio::test]
async fn an_image_alone_is_a_prompt_and_a_model_not_said_to_take_images_gets_a_note() {
    let server = MockServer::start(vec![Reply::text("cannot see it")]).await;
    let dir = tempfile::tempdir().unwrap();
    write_dot(dir.path());

    let output = run(&server, dir.path(), &["--tools", "", "@dot.png"])
        .output()
        .await
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert_eq!(
        sent_messages(&server, 0).last().unwrap()["content"],
        "(image omitted: model does not support images)"
    );
}

#[tokio::test]
async fn what_cannot_be_attached_exits_2_before_any_request() {
    let server = MockServer::start(vec![Reply::text("unused")]).await;
    let dir = tempfile::tempdir().unwrap();
    write_dot(dir.path());
    std::fs::write(dir.path().join("notes.txt"), "not a picture").unwrap();
    std::fs::create_dir(dir.path().join("pictures")).unwrap();
    let session = dir.path().join("s.jsonl").display().to_string();

    for (args, expected) in [
        (
            vec!["@notes.txt", "go"],
            "cannot attach @notes.txt: not a PNG, JPEG, GIF or WebP image",
        ),
        (vec!["@missing.png", "go"], "cannot attach @missing.png: "),
        (
            vec!["@pictures", "go"],
            "cannot attach @pictures: it is not a regular file",
        ),
        (vec!["@", "go"], "an @ argument names no file"),
        (vec!["@dot.png", "go", "on"], "give one task description, not 2"),
        (
            vec!["--session", &session, "--continue", "@dot.png"],
            "cannot be used with",
        ),
    ] {
        let output = run(&server, dir.path(), &args).output().await.unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}: {}", stderr(&output));
        assert!(stderr(&output).contains(expected), "{args:?}: {}", stderr(&output));
    }
    assert!(server.requests().is_empty());
}
