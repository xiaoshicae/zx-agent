//! `bash` 工具：带超时、输出有上限地运行 shell 命令。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use zx_core::tools::{ExecutionMode, Tool, ToolContext, ToolOutput};

use super::parse_args;
use super::truncate::{MAX_BYTES, MAX_LINES, truncate_tail};
use crate::builtin::ai::ToolDef;
use crate::builtin::executor::{Captured, CommandEnd, Executor, LocalExecutor, ShellCommand};

/// 调用没有设置超时时使用的超时，除非宿主另行配置。
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// 调用用 `timeoutSecs` 最多能要求的时间，除非宿主配置得更多。
pub(super) const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// 在工作目录中用执行环境的 shell 运行 shell 命令：两个内置执行环境用的都是 bash。
pub struct BashTool {
    /// 调用没有设置 `timeoutSecs` 时的超时。
    pub default_timeout: Duration,
    /// `timeoutSecs` 的上限。
    pub max_timeout: Duration,
    /// 命令在哪里运行，因而命令不能看到什么：在本机上是 [`LocalExecutor::hidden_env`] 中的变量。
    /// 默认为本机，不隐藏任何东西。
    pub executor: Arc<dyn Executor>,
}

impl Default for BashTool {
    fn default() -> Self {
        Self {
            default_timeout: DEFAULT_TIMEOUT,
            max_timeout: MAX_TIMEOUT,
            executor: Arc::new(LocalExecutor::default()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Args {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

impl Args {
    /// 检查过的调用参数。
    fn parse(args: &Value) -> Result<Self, String> {
        let args: Self = parse_args(args)?;
        if args.command.trim().is_empty() {
            return Err("command is empty".to_string());
        }
        // 为零的上限会让命令还没运行就结束。
        if args.timeout_secs == Some(0) {
            return Err("timeoutSecs must be at least 1; omit it to use the default timeout".to_string());
        }
        Ok(args)
    }
}

impl BashTool {
    /// 一次调用的上限：调用要求的值，否则用默认值，但绝不超过最大值。
    fn timeout_for(&self, requested_secs: Option<u64>) -> Duration {
        requested_secs
            .map_or(self.default_timeout, Duration::from_secs)
            .min(self.max_timeout)
    }
}

/// 两个流都很长时，stderr 占输出预算除以这个数，即四分之一：答案通常在 stdout 上。
/// 一个流用不完的额度归另一个流。
const STDERR_DIVISOR: usize = 4;

/// 在 stdout 与 stderr 之间分配 `budget`，两者分别需要其中的 `stdout` 与 `stderr`。
fn split(budget: usize, stdout: usize, stderr: usize) -> (usize, usize) {
    let for_stderr = stderr.min((budget / STDERR_DIVISOR).max(budget.saturating_sub(stdout)));
    (budget - for_stderr, for_stderr)
}

/// 先是 stdout，再在 `[stderr]` 标记之后是 stderr，各自从开头截取以符合自己那份预算，
/// 截短时加以说明，这样很长的 stderr 永远不会遮住 stdout 或这个标记。
fn streams(stdout: &Captured, stderr: &Captured) -> String {
    let out = String::from_utf8_lossy(&stdout.bytes);
    let err = String::from_utf8_lossy(&stderr.bytes);
    let mut text = String::new();
    if err.trim().is_empty() {
        let kept = truncate_tail(&out, MAX_LINES, MAX_BYTES);
        if kept.truncated || stdout.dropped_bytes + stderr.dropped_bytes > 0 {
            text.push_str("[output truncated; showing the end]\n");
        }
        text.push_str(&kept.text);
        return text;
    }
    let (out_bytes, err_bytes) = split(MAX_BYTES, out.len(), err.len());
    let (out_lines, err_lines) = split(MAX_LINES, out.lines().count(), err.lines().count());
    let kept_out = truncate_tail(&out, out_lines, out_bytes);
    let kept_err = truncate_tail(&err, err_lines, err_bytes);
    if kept_out.truncated || stdout.dropped_bytes > 0 {
        text.push_str("[output truncated; showing the end]\n");
    }
    text.push_str(&kept_out.text);
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("[stderr]\n");
    if kept_err.truncated || stderr.dropped_bytes > 0 {
        text.push_str("[stderr truncated; showing the end]\n");
    }
    text.push_str(&kept_err.text);
    text
}

/// 收尾的状态行，以及调用是否失败。
fn status(end: &CommandEnd, limit: Duration) -> (String, bool) {
    match end {
        CommandEnd::Exited(0) => ("[exit code: 0]".to_string(), false),
        CommandEnd::Exited(code) => (format!("[exit code: {code}]"), true),
        CommandEnd::Signaled => ("[terminated by a signal]".to_string(), true),
        CommandEnd::WaitFailed(e) => (format!("[cannot wait for the command: {e}]"), true),
        CommandEnd::TimedOut => (format!("[timed out after {limit:?}; its processes were stopped]"), true),
        CommandEnd::Cancelled => ("[cancelled; its processes were stopped]".to_string(), true),
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        super::BASH
    }

    fn definition(&self) -> ToolDef {
        ToolDef {
            name: super::BASH.to_string(),
            description: format!(
                "Run a shell command in the working directory. Returns stdout, then stderr under a [stderr] marker, \
                 then the exit code. Output is truncated to the last {MAX_LINES} lines or {}KB. Commands time out \
                 after {}s unless timeoutSecs is set (max {}s); avoid commands that never exit, such as `tail -f`. \
                 Background processes started by the command are killed when it finishes.",
                MAX_BYTES / 1024,
                self.default_timeout.as_secs(),
                self.max_timeout.as_secs()
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run" },
                    "timeoutSecs": { "type": "integer", "minimum": 1, "description": "Timeout in seconds" }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        }
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.executor.execution_mode()
    }

    fn validate_arguments(&self, args: &Value) -> Result<(), String> {
        Args::parse(args).map(|_| ())
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput, String> {
        let args = Args::parse(&args)?;
        let limit = self.timeout_for(args.timeout_secs);
        let request = ShellCommand {
            command: &args.command,
            cwd: &ctx.cwd,
            timeout: limit,
        };
        let output = self.executor.run(&request, &ctx.cancel).await?;
        let mut content = streams(&output.stdout, &output.stderr);
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        let (status, is_error) = status(&output.end, limit);
        content.push_str(&status);
        Ok(ToolOutput {
            content,
            is_error,
            ..ToolOutput::default()
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use tokio::process::Command;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::builtin::tools::search::quote;

    fn ctx() -> ToolContext {
        ToolContext::new(std::env::temp_dir(), CancellationToken::new())
    }

    #[test]
    fn stderr_keeps_a_quarter_of_the_budget_unless_stdout_leaves_it_more() {
        // stdout 短：stderr 可以用 stdout 用不了的全部额度。
        assert_eq!(split(100, 10, 500), (10, 90));
        // 两者都长：stderr 占四分之一。
        assert_eq!(split(100, 500, 500), (75, 25));
        // stderr 短：其余都给 stdout。
        assert_eq!(split(100, 500, 5), (95, 5));
    }

    #[tokio::test]
    async fn a_large_stderr_never_hides_the_answer_on_stdout() {
        let tool = BashTool::default();
        let command = "printf 'ANSWER-ON-STDOUT\\n'; head -c 60000 /dev/zero | tr '\\0' 'e' >&2";

        let output = tool.execute(json!({ "command": command }), &ctx()).await.unwrap();

        assert!(
            output.content.starts_with("ANSWER-ON-STDOUT\n"),
            "{}",
            &output.content[..80]
        );
        assert!(output.content.contains("\n[stderr]\n"));
        assert!(output.content.contains("[stderr truncated; showing the end]"));
        assert!(output.content.len() <= MAX_BYTES + 200, "{}", output.content.len());
    }

    #[tokio::test]
    async fn captures_output_stderr_and_exit_code() {
        let tool = BashTool::default();
        let ok = tool.execute(json!({"command": "echo hello"}), &ctx()).await.unwrap();
        assert_eq!(ok.content, "hello\n[exit code: 0]");
        assert!(!ok.is_error);

        let failed = tool
            .execute(json!({"command": "echo out; echo bad >&2; exit 3"}), &ctx())
            .await
            .unwrap();
        assert_eq!(failed.content, "out\n[stderr]\nbad\n[exit code: 3]");
        assert!(failed.is_error);
    }

    #[tokio::test]
    async fn timeout_kills_the_whole_process_group() {
        let tool = BashTool::default();
        let started = Instant::now();
        let output = tool
            .execute(
                json!({"command": "echo start; sleep 30 | cat; echo never", "timeoutSecs": 1}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "took {:?}",
            started.elapsed()
        );
        assert!(output.is_error);
        assert!(output.content.starts_with("start\n"), "{}", output.content);
        assert!(output.content.contains("timed out after 1s"), "{}", output.content);
        assert!(!output.content.contains("never"), "{}", output.content);
    }

    #[tokio::test]
    async fn timed_out_pipelines_cannot_resume_the_shell() {
        let tool = BashTool {
            default_timeout: Duration::from_millis(30),
            ..BashTool::default()
        };
        let context = ctx();
        // 测试并发的管道退出：杀死子进程不能让仍存活的 shell 醒来足够久，以至执行下一条命令。
        // 限制并发数，避免耗尽文件描述符。
        for _ in 0..12 {
            let outputs = futures::future::join_all((0..8).map(|_| {
                tool.execute(
                    json!({"command": "sleep 30 | cat; echo post-timeout-command-ran"}),
                    &context,
                )
            }))
            .await;
            for output in outputs {
                let output = output.unwrap();
                assert!(output.is_error, "{}", output.content);
                assert!(output.content.contains("timed out"), "{}", output.content);
                assert!(
                    !output.content.contains("post-timeout-command-ran"),
                    "{}",
                    output.content
                );
            }
        }
    }

    #[tokio::test]
    async fn background_processes_end_with_the_command() {
        let output = BashTool::default()
            .execute(json!({"command": "sleep 30 & echo $!"}), &ctx())
            .await
            .unwrap();
        let pid = output.content.lines().next().unwrap().trim().to_string();
        let alive = || {
            std::process::Command::new("ps")
                .args(["-p", &pid])
                .output()
                .unwrap()
                .status
                .success()
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while alive() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive(), "background process {pid} outlived the command");
    }

    #[tokio::test]
    async fn cancellation_stops_the_command() {
        let tool = BashTool::default();
        let ctx = ctx();
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel.cancel();
        });
        let output = tool.execute(json!({"command": "sleep 30"}), &ctx).await.unwrap();
        assert!(output.content.contains("cancelled"), "{}", output.content);
    }

    #[tokio::test]
    async fn dropping_a_command_stops_its_background_children() {
        let dir = tempfile::tempdir().unwrap();
        let pid_path = dir.path().join("child.pid");
        let command = format!("sleep 30 & echo $! > {}; wait", quote(&pid_path.to_string_lossy()));
        let running =
            tokio::spawn(async move { BashTool::default().execute(json!({"command": command}), &ctx()).await });
        // 等待子进程公布的 PID，而不是假定 spawn 已经完成。
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = tokio::fs::read_to_string(&pid_path).await
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid.to_string();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        running.abort();
        assert!(running.await.unwrap_err().is_cancelled());
        let stopped = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let alive = Command::new("ps")
                    .args(["-p", &pid])
                    .output()
                    .await
                    .unwrap()
                    .status
                    .success();
                if !alive {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        if stopped.is_err() {
            // 在断言失败之前，清理在旧的实现下也会运行。
            Command::new("kill").arg(&pid).status().await.unwrap();
        }
        assert!(
            stopped.is_ok(),
            "background child {pid} outlived the dropped tool future"
        );
    }

    #[tokio::test]
    async fn hidden_variables_are_removed_from_the_environment() {
        // Cargo 为每个测试进程设置这个变量，所以除非隐藏，shell 会继承它。
        let probe = json!({"command": "echo \"[${CARGO_MANIFEST_DIR+visible}]\""});
        let visible = BashTool::default().execute(probe.clone(), &ctx()).await.unwrap();
        assert!(visible.content.starts_with("[visible]\n"), "{}", visible.content);

        let tool = BashTool {
            executor: Arc::new(LocalExecutor {
                hidden_env: vec!["CARGO_MANIFEST_DIR".to_string()],
            }),
            ..BashTool::default()
        };
        let hidden = tool.execute(probe, &ctx()).await.unwrap();
        assert!(hidden.content.starts_with("[]\n"), "{}", hidden.content);
    }

    #[tokio::test]
    async fn requested_timeouts_are_capped_by_max_timeout() {
        let tool = BashTool {
            max_timeout: Duration::from_secs(1),
            ..BashTool::default()
        };
        let output = tool
            .execute(json!({"command": "sleep 5", "timeoutSecs": 100}), &ctx())
            .await
            .unwrap();
        assert!(output.content.contains("timed out after 1s"), "{}", output.content);
    }

    #[tokio::test]
    async fn reports_a_shell_killed_by_a_signal() {
        let output = BashTool::default()
            .execute(json!({"command": "kill -9 $$"}), &ctx())
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(
            output.content.ends_with("[terminated by a signal]"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn rejects_bad_arguments() {
        let tool = BashTool::default();
        assert!(tool.execute(json!({"cmd": "ls"}), &ctx()).await.is_err());
        assert!(tool.execute(json!({"command": "  "}), &ctx()).await.is_err());
        // 参数用 camelCase，与 agent 交换的每种格式一样。
        let snake = json!({"command": "ls", "timeout_secs": 5});
        assert!(tool.validate_arguments(&snake).unwrap_err().contains("timeout_secs"));
    }

    #[tokio::test]
    async fn a_zero_timeout_is_rejected_before_the_command_runs() {
        let tool = BashTool::default();
        let args = json!({"command": "echo hi", "timeoutSecs": 0});
        let error = tool.validate_arguments(&args).unwrap_err();
        assert!(error.contains("timeoutSecs"), "{error}");
        assert!(tool.execute(args, &ctx()).await.is_err());
    }

    #[tokio::test]
    async fn long_output_keeps_the_tail() {
        let tool = BashTool::default();
        let output = tool.execute(json!({"command": "seq 1 5000"}), &ctx()).await.unwrap();
        assert!(output.content.starts_with("[output truncated; showing the end]\n"));
        assert!(output.content.contains("\n5000\n[exit code: 0]"));
        assert!(!output.content.contains("\n1\n"));
    }
}
