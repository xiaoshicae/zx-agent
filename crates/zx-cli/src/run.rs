//! `zx-agent run`：无人值守地把一个任务运行到完成；退出码报告结果。

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use tokio_util::sync::CancellationToken;
use zx_ai::{Image, Message};
use zx_app::builtin::images;
use zx_app::builtin::tools::DEFAULT_MAX_FILE_BYTES;
use zx_app::config::Builtin;
use zx_app::otel::{Telemetry, TraceHook, TraceParent};
use zx_app::shutdown::next_event;
use zx_app::{Application, Approvals, SessionPlace};
use zx_core::events::{Event, EventKind, RunOutcome, RunReport};
use zx_core::input::Input;
use zx_core::{Run, Session};
use zx_util::stdio::{eprint_line, print_line};
use zx_util::text::amount;

use crate::application::{connect, open_or_create};
use crate::cli::{OutputMode, RunArgs};
use crate::process::{EXIT_DENIED, JsonlEvents, cancel_on_signals, exit_code, with_telemetry};
use crate::render::{answer_end_line, progress_line, visible};
use crate::session_file;

/// 运行一个任务并返回其退出码。`Err` 是运行开始前发现的配置问题。
pub(crate) async fn run(args: RunArgs) -> Result<u8> {
    let RunArgs {
        prompt,
        continue_session,
        fail_on_denied,
        session,
        agent,
        output,
        deltas,
    } = args;
    let task = Task::of(prompt, continue_session, session).await?;
    with_telemetry(async move |config, telemetry| {
        let app = connect(config, agent.overrides())
            .await?
            .set_traces(telemetry.map(run_traces));
        let file = task.file().map(Path::to_path_buf);
        let session = build_session(&app, file.as_deref()).await?;
        let cancel = CancellationToken::new();
        cancel_on_signals(cancel.clone());
        let run = match task {
            Task::Prompt { prompt, .. } => session.send(prompt)?,
            Task::Continue { .. } => session.continue_run()?,
        };
        let report = read_to_end(&session, run, &cancel, &Progress::of(output, deltas)).await;
        print_report(&report, output, file.as_deref());
        Ok(match report.outcome {
            RunOutcome::Completed if fail_on_denied && report.denied_calls > 0 => EXIT_DENIED,
            outcome => exit_code(outcome),
        })
    })
    .await
}

/// 一次运行要回答的内容，以及保存对话的会话文件。
enum Task {
    /// 提示词及其图片；给出 `--session` 时保存在它的文件中，否则在内存中。
    Prompt { prompt: Input, file: Option<PathBuf> },
    /// `--continue`：`--session` 的文件中对话末尾的内容。
    Continue { file: PathBuf },
}

impl Task {
    /// 由提示词的 `arguments`、`--continue` 与 `--session` 的 `file` 描述的任务：读到的提示词，
    /// 以及其 `@` 参数指明的图片（适配到模型 API 的限制）。解析器接受提示词或 `--continue`，
    /// 不能两者都有，且 `--continue` 只能与 `--session` 一起用；
    /// 最后那个错误针对的是解析器拒绝的情况。
    async fn of(arguments: Vec<String>, continue_session: bool, file: Option<PathBuf>) -> Result<Self> {
        match (arguments.is_empty(), continue_session, file) {
            (false, false, file) => {
                let (paths, text) = prompt_arguments(arguments)?;
                let text = match text {
                    Some(text) => read_prompt(&text)?,
                    None => String::new(),
                };
                let images = attached_images(&paths).await?;
                // 内核接受任何输入；空输入会作为一条消息发到模型。
                anyhow::ensure!(!text.trim().is_empty() || !images.is_empty(), "the prompt is empty");
                let prompt = Input::User {
                    text,
                    images,
                    actor: None,
                };
                Ok(Self::Prompt { prompt, file })
            }
            (true, true, Some(file)) => {
                // 在任何东西启动之前检查，是对一个路径的同步查看：继续一个新会话没有可回答的内容。
                anyhow::ensure!(
                    file.exists(),
                    "--continue needs an existing session file; {} does not exist",
                    file.display()
                );
                Ok(Self::Continue { file })
            }
            _ => anyhow::bail!("give a prompt, or --continue with --session"),
        }
    }

    /// 给出 `--session` 时它的文件。
    fn file(&self) -> Option<&Path> {
        match self {
            Self::Prompt { file, .. } => file.as_deref(),
            Self::Continue { file } => Some(file),
        }
    }
}

/// 把提示词的参数分开：以 `@` 开头的参数的路径，即要附加的图片（pi: `@files`），
/// 以及剩下的那一个参数，即描述（如果有）。
fn prompt_arguments(arguments: Vec<String>) -> Result<(Vec<PathBuf>, Option<String>)> {
    let (attached, mut descriptions): (Vec<String>, Vec<String>) =
        arguments.into_iter().partition(|argument| argument.starts_with('@'));
    let paths = attached
        .iter()
        .map(|argument| match &argument[1..] {
            "" => Err(anyhow!("an @ argument names no file: write @<path>")),
            path => Ok(PathBuf::from(path)),
        })
        .collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(
        descriptions.len() <= 1,
        "give one task description, not {}: quote a description that has spaces",
        descriptions.len()
    );
    Ok((paths, descriptions.pop()))
}

/// 参数给出的描述：参数本身；参数为 "-" 时是 stdin 的内容。
fn read_prompt(arg: &str) -> Result<String> {
    if arg != "-" {
        return Ok(arg.to_string());
    }
    // 启动时的读取：会话与运行时的其他任务都还不存在，所以把 stdin 读到结束时没有什么在等待。
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("cannot read the prompt from stdin")?;
    Ok(text)
}

/// `paths` 指明的图片，各自适配到模型 API 的限制；错误中指明无法附加的路径及原因。
async fn attached_images(paths: &[PathBuf]) -> Result<Vec<Image>> {
    let mut attached = Vec::with_capacity(paths.len());
    for path in paths {
        let cannot_attach = || format!("cannot attach @{}", path.display());
        let bytes = read_image_file(path).with_context(cannot_attach)?;
        let fitted = images::fit(bytes)
            .await
            .map_err(|reason| anyhow!("{}: {reason}", cannot_attach()))?;
        attached.push(fitted.image);
    }
    Ok(attached)
}

/// `path` 处普通文件的字节，最多与 read_file 读取的一样多：启动时的读取，与从 stdin 读提示词一样。
/// 相对路径以启动目录为基准，与 shell 相同。
fn read_image_file(path: &Path) -> Result<Vec<u8>> {
    let found = std::fs::metadata(path)?;
    anyhow::ensure!(found.is_file(), "it is not a regular file");
    anyhow::ensure!(
        found.len() <= DEFAULT_MAX_FILE_BYTES,
        "it is larger than {DEFAULT_MAX_FILE_BYTES} bytes"
    );
    Ok(std::fs::read(path)?)
}

/// 无人值守运行的追踪钩子：`TRACEPARENT` 指明了调用方的追踪时（由调度器或 `otel-cli` 设置），
/// 运行接续该追踪。值不是合法的 traceparent 时报告出来，运行自己开始一个追踪。
fn run_traces(telemetry: &Telemetry) -> TraceHook {
    match TraceParent::from_env() {
        Ok(Some(parent)) => {
            eprint_line(&format!("[otel] continuing trace {}", parent.trace_id()));
            telemetry.hook_under(&parent)
        }
        Ok(None) => telemetry.hook(),
        Err(error) => {
            eprint_line(&format!(
                "[otel] {}; the run starts a trace of its own",
                visible(&format!("{error:#}"))
            ));
            telemetry.hook()
        }
    }
}

/// `unattended` agent（或替换它的用户文件）的会话，其中没有人回答审批：有 `--session` 的 `file`
/// 时继续其中的会话或新建；没有时会话保存在内存中。
async fn build_session(app: &Application, file: Option<&Path>) -> Result<Session> {
    let (place, held) = match file {
        Some(path) => session_file::open(path, app.cwd()).await?,
        None => (SessionPlace::memory(), None),
    };
    let agent = app.build(Builtin::Unattended.name(), app.model(), &place, Approvals::Nobody)?;
    // 在运行之前输出，就像应用连接时输出它的提示一样。
    for notice in agent.notices() {
        eprint_line(&visible(notice));
    }
    open_or_create(&agent, held.as_deref()).await
}

/// 把 `run` 读到结束，按 `progress` 的方式显示其事件。信号会取消 `cancel`，进而经 `session`
/// 取消运行；运行仍会读到结束，以得到它的报告。运行开始前已收到的信号会立即取消它。
async fn read_to_end(session: &Session, mut run: Run, cancel: &CancellationToken, progress: &Progress) -> RunReport {
    while let Some(event) = next_event(&mut run, session, cancel).await {
        progress.emit(&event);
    }
    run.wait().await
}

/// stdout 上输出回答，stderr 上输出一行摘要；有会话文件 `file` 时，摘要里写出它。
fn print_report(report: &RunReport, output: OutputMode, file: Option<&Path>) {
    match output {
        OutputMode::Text => {
            if answered(report.outcome) && !report.final_text.is_empty() {
                // 终端会执行回答里的控制序列；管道则拿到原样的文本。
                if std::io::stdout().is_terminal() {
                    print_line(&visible(&report.final_text));
                } else {
                    print_line(&report.final_text);
                }
            }
            let usage = &report.usage;
            let error = report
                .error
                .as_deref()
                .map(|error| format!(" error={}", visible(error)))
                .unwrap_or_default();
            let denied = match report.denied_calls {
                0 => String::new(),
                count => format!(" denied_calls={count}"),
            };
            let cost = usage
                .total_cost
                .map(|cost| format!(" cost={}", amount(cost)))
                .unwrap_or_default();
            let session = file
                .map(|path| format!(" session={}", path.display()))
                .unwrap_or_default();
            // 与 `run_end` 事件里的名字一致。
            let outcome = match report.outcome {
                RunOutcome::BudgetExhausted { budget, truncated } => {
                    format!("budget_exhausted budget={} truncated={truncated}", budget.name())
                }
                other => other.name().to_string(),
            };
            eprint_line(&format!(
                "[zx-agent] outcome={outcome} model_requests={} retries={} tokens={} (in {} / out {}){cost}{denied}{error}{session}",
                report.model_requests, report.retries, usage.total_tokens, usage.input, usage.output,
            ));
        }
        // 已经写出的 `run_end` 事件带着报告。
        OutputMode::Jsonl => {}
    }
}

/// 运行结束时是否有可输出到 stdout 的回答：完整的回答，或因输出 token
/// 上限被截断的回答（其中是已生成的内容）。失败、超时、被取消的运行，
/// 以及在模型回答前预算就用完的运行，留下的文本都不算回答；这些文本留在会话里和 jsonl 的 `run_end`
/// 中（pi: `runPrintMode`）。
fn answered(outcome: RunOutcome) -> bool {
    match outcome {
        RunOutcome::Completed | RunOutcome::Truncated => true,
        RunOutcome::BudgetExhausted { truncated, .. } => truncated,
        RunOutcome::Failed | RunOutcome::TimedOut | RunOutcome::Cancelled => false,
    }
}

/// 运行进行中如何显示它的事件。
enum Progress {
    /// 在 stderr 上输出简短的进度行，格式与 chat 相同；回答随报告一起输出。
    Text,
    /// 每个事件作为一行 JSON 输出到 stdout。
    Jsonl(JsonlEvents),
}

impl Progress {
    fn of(output: OutputMode, deltas: bool) -> Self {
        match output {
            OutputMode::Text => Self::Text,
            OutputMode::Jsonl => Self::Jsonl(JsonlEvents { deltas }),
        }
    }

    fn emit(&self, event: &Event) {
        match self {
            Self::Text => print_progress(event),
            Self::Jsonl(events) => events.emit(event),
        }
    }
}

/// `event` 给进度增加一行时，把这一行输出到 stderr。
fn print_progress(event: &Event) {
    if let EventKind::MessageEnd {
        message: Message::Assistant(message),
        ..
    } = &event.event
    {
        if let Some((_, line)) = answer_end_line(message) {
            eprint_line(&line);
        }
    } else if let Some((_, line)) = progress_line(&event.event) {
        eprint_line(&line);
    }
}
