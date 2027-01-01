//! 执行环境这一接缝：内置工具只经由执行环境运行命令、读写文件，
//! 所以换一个执行环境就能在别处运行同样的工具；以及执行环境怎样为提示词描述自己，
//! 本机的执行环境对命令隐藏哪些变量。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use zx_app::builtin::executor::{Captured, CommandEnd, CommandOutput, Executor, LocalExecutor, ShellCommand};
use zx_app::builtin::tools::{BashTool, EditFileTool, GrepTool, ReadFileTool, WriteFileTool};
use zx_core::tools::{ExecutionMode, Tool};
use zx_testing::tool_context;

/// 工具要求执行环境做的事。
#[derive(Debug, PartialEq)]
enum Request {
    Run {
        command: String,
        cwd: PathBuf,
        timeout: Duration,
    },
    Read {
        path: PathBuf,
        max_bytes: u64,
    },
    Write {
        path: PathBuf,
        contents: String,
    },
}

/// 记录请求，并以预先编排的命令结束方式或文件内容作答。
struct Recorder {
    requests: Mutex<Vec<Request>>,
    end: fn() -> CommandEnd,
    file: &'static str,
}

impl Recorder {
    fn new(end: fn() -> CommandEnd) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            end,
            file: "",
        })
    }
}

#[async_trait]
impl Executor for Recorder {
    async fn run(&self, command: &ShellCommand<'_>, _cancel: &CancellationToken) -> Result<CommandOutput, String> {
        self.requests.lock().unwrap().push(Request::Run {
            command: command.command.into(),
            cwd: command.cwd.into(),
            timeout: command.timeout,
        });
        Ok(CommandOutput {
            stdout: Captured {
                bytes: b"out".to_vec(),
                dropped_bytes: 0,
            },
            stderr: Captured::default(),
            end: (self.end)(),
        })
    }

    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        self.requests.lock().unwrap().push(Request::Read {
            path: path.into(),
            max_bytes,
        });
        Ok(self.file.as_bytes().to_vec())
    }

    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String> {
        self.requests.lock().unwrap().push(Request::Write {
            path: path.into(),
            contents: String::from_utf8_lossy(&contents).into_owned(),
        });
        Ok(())
    }
}

#[tokio::test]
async fn bash_hands_the_whole_command_to_its_executor() {
    let executor = Recorder::new(|| CommandEnd::Exited(0));
    let tool = BashTool {
        executor: executor.clone(),
        ..BashTool::default()
    };

    let output = tool
        .execute(
            json!({"command": "ls -l", "timeoutSecs": 7}),
            &tool_context(Path::new("/work")),
        )
        .await
        .unwrap();

    assert_eq!(output.content, "out\n[exit code: 0]");
    assert_eq!(
        *executor.requests.lock().unwrap(),
        [Request::Run {
            command: "ls -l".into(),
            cwd: "/work".into(),
            timeout: Duration::from_secs(7),
        }]
    );
}

/// 命令如何结束、bash 为它报告的状态行，以及这是否算错误。
type EndCase = (fn() -> CommandEnd, &'static str, bool);

#[tokio::test]
async fn bash_reports_every_way_a_command_can_end() {
    let cases: [EndCase; 6] = [
        (|| CommandEnd::Exited(0), "[exit code: 0]", false),
        (|| CommandEnd::Exited(3), "[exit code: 3]", true),
        (|| CommandEnd::Signaled, "[terminated by a signal]", true),
        (
            || CommandEnd::WaitFailed("gone".into()),
            "[cannot wait for the command: gone]",
            true,
        ),
        (
            || CommandEnd::TimedOut,
            "[timed out after 120s; its processes were stopped]",
            true,
        ),
        (
            || CommandEnd::Cancelled,
            "[cancelled; its processes were stopped]",
            true,
        ),
    ];
    for (end, status, is_error) in cases {
        let tool = BashTool {
            executor: Recorder::new(end),
            ..BashTool::default()
        };
        let output = tool
            .execute(json!({"command": "x"}), &tool_context(Path::new("/work")))
            .await
            .unwrap();
        assert_eq!(output.content, format!("out\n{status}"));
        assert_eq!(output.is_error, is_error, "{status}");
    }
}

#[tokio::test]
async fn read_file_reads_the_resolved_path_through_its_executor() {
    let executor = Arc::new(Recorder {
        requests: Mutex::new(Vec::new()),
        end: || CommandEnd::Exited(0),
        file: "first\nsecond\n",
    });
    let tool = ReadFileTool {
        max_file_bytes: 64,
        executor: executor.clone(),
    };

    let output = tool
        .execute(
            json!({"path": "logs/app.log", "offset": 2}),
            &tool_context(Path::new("/work")),
        )
        .await
        .unwrap();

    assert_eq!(output.content, "second\n");
    assert_eq!(
        *executor.requests.lock().unwrap(),
        [Request::Read {
            path: "/work/logs/app.log".into(),
            max_bytes: 64,
        }]
    );
}

/// 一次只处理一个调用的执行环境。测试从不要求它做任何事。
struct OneAtATime;

#[async_trait]
impl Executor for OneAtATime {
    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Sequential
    }

    async fn run(&self, _command: &ShellCommand<'_>, _cancel: &CancellationToken) -> Result<CommandOutput, String> {
        Err("not used".into())
    }

    async fn read_file(&self, _path: &Path, _max_bytes: u64) -> Result<Vec<u8>, String> {
        Err("not used".into())
    }

    async fn write_file(&self, _path: &Path, _contents: Vec<u8>) -> Result<(), String> {
        Err("not used".into())
    }
}

#[test]
fn tools_declare_the_execution_mode_of_their_executor() {
    // 在本机，以及在任何没有另作声明的执行环境上，调用可以重叠。
    assert_eq!(BashTool::default().execution_mode(), ExecutionMode::Parallel);
    assert_eq!(ReadFileTool::default().execution_mode(), ExecutionMode::Parallel);
    assert_eq!(EditFileTool::default().execution_mode(), ExecutionMode::Parallel);
    assert_eq!(WriteFileTool::default().execution_mode(), ExecutionMode::Parallel);

    let executor: Arc<dyn Executor> = Arc::new(OneAtATime);
    let bash = BashTool {
        executor: Arc::clone(&executor),
        ..BashTool::default()
    };
    let read = ReadFileTool {
        executor: Arc::clone(&executor),
        ..ReadFileTool::default()
    };
    let edit = EditFileTool {
        executor: Arc::clone(&executor),
        ..EditFileTool::default()
    };
    let write = WriteFileTool {
        executor,
        ..WriteFileTool::default()
    };

    assert_eq!(bash.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(read.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(edit.execution_mode(), ExecutionMode::Sequential);
    assert_eq!(write.execution_mode(), ExecutionMode::Sequential);
}

#[tokio::test]
async fn grep_hands_its_script_to_its_executor() {
    let recorder = Recorder::new(|| CommandEnd::Exited(0));
    let grep = GrepTool {
        executor: recorder.clone(),
    };

    grep.execute(
        json!({"pattern": "it's", "path": "src"}),
        &tool_context(Path::new("/work")),
    )
    .await
    .unwrap();

    let requests = recorder.requests.lock().unwrap();
    let [Request::Run { command, cwd, .. }] = requests.as_slice() else {
        panic!("one command: {requests:?}");
    };
    assert_eq!(cwd, Path::new("/work"));
    // 模式与路径以单引号括起传给 shell。
    assert!(command.contains(r"-- 'it'\''s' 'src'"), "{command}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_working_directory_that_is_gone_is_named_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    let error = BashTool::default()
        .execute(json!({"command": "true"}), &tool_context(&gone))
        .await
        .unwrap_err();
    assert!(error.contains(&gone.display().to_string()), "{error}");
}

#[tokio::test]
async fn commands_on_this_machine_run_with_bash() {
    let dir = tempfile::tempdir().unwrap();
    // 只有 bash 会设置 BASH_VERSION；sh 不会，有些系统把 sh 链接到 dash。
    let command = ShellCommand {
        command: "echo \"shell[${BASH_VERSION:+bash}]\"",
        cwd: dir.path(),
        timeout: Duration::from_secs(10),
    };

    let output = LocalExecutor::default()
        .run(&command, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(String::from_utf8_lossy(&output.stdout.bytes), "shell[bash]\n");
}

#[test]
fn executors_describe_where_commands_run_for_the_prompt() {
    let cwd = Path::new("/work");
    // 不提供更多信息的执行环境只写出工作目录。
    let recorder = Recorder::new(|| CommandEnd::Exited(0));
    assert_eq!(recorder.environment_section(cwd), "Working directory: /work");
    let section = LocalExecutor::default().environment_section(cwd);
    let lines: Vec<&str> = section.lines().collect();
    assert!(lines[0].starts_with("OS: "), "{section}");
    assert!(lines[1].starts_with("Session opened: "), "{section}");
    assert_eq!(lines[2..], ["Working directory: /work"]);
}

/// Cargo 为每个测试进程设置这个变量，所以除非隐藏，命令会继承它。
#[cfg(unix)]
const INHERITED: &str = "CARGO_MANIFEST_DIR";

/// 在本机运行每条命令，然后打印命令的环境里是否有 [`INHERITED`]，形如 `probe[visible]` 或
/// `probe[]`。
#[cfg(unix)]
struct Probe(LocalExecutor);

#[cfg(unix)]
#[async_trait]
impl Executor for Probe {
    async fn run(&self, command: &ShellCommand<'_>, cancel: &CancellationToken) -> Result<CommandOutput, String> {
        let probed = format!("{}; echo \"probe[${{{INHERITED}+visible}}]\"", command.command);
        let probed = ShellCommand {
            command: &probed,
            ..*command
        };
        self.0.run(&probed, cancel).await
    }

    async fn read_file(&self, path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        self.0.read_file(path, max_bytes).await
    }

    async fn write_file(&self, path: &Path, contents: Vec<u8>) -> Result<(), String> {
        self.0.write_file(path, contents).await
    }
}

#[cfg(unix)]
#[tokio::test]
async fn commands_on_this_machine_do_not_see_the_hidden_variables_whichever_tool_runs_them() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = tool_context(dir.path());
    let executor = |hidden_env: &[&str]| -> Arc<dyn Executor> {
        Arc::new(Probe(LocalExecutor {
            hidden_env: hidden_env.iter().map(ToString::to_string).collect(),
        }))
    };
    for (hidden_env, probe) in [(&[][..], "probe[visible]"), (&[INHERITED][..], "probe[]")] {
        let bash = BashTool {
            executor: executor(hidden_env),
            ..BashTool::default()
        };
        let grep = GrepTool {
            executor: executor(hidden_env),
        };
        let ran = bash.execute(json!({"command": "true"}), &ctx).await.unwrap();
        let searched = grep.execute(json!({"pattern": "absent"}), &ctx).await.unwrap();
        for output in [ran, searched] {
            assert!(output.content.lines().any(|line| line == probe), "{}", output.content);
        }
    }
}

#[tokio::test]
async fn the_file_tools_read_and_write_through_their_executor() {
    let recorder = Arc::new(Recorder {
        requests: Mutex::new(Vec::new()),
        end: || CommandEnd::Exited(0),
        file: "a\nb\n",
    });
    let edit = EditFileTool {
        executor: recorder.clone(),
        ..EditFileTool::default()
    };

    edit.execute(
        json!({"path": "f.txt", "edits": [{"oldText": "a", "newText": "c"}]}),
        &tool_context(Path::new("/work")),
    )
    .await
    .unwrap();

    assert_eq!(
        *recorder.requests.lock().unwrap(),
        [
            Request::Read {
                path: PathBuf::from("/work/f.txt"),
                max_bytes: 10 * 1024 * 1024,
            },
            Request::Write {
                path: PathBuf::from("/work/f.txt"),
                contents: "c\nb\n".into(),
            }
        ]
    );
}
