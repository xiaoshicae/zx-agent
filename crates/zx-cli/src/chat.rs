//! `zx-agent chat`：在终端里逐行对话；模型与工具的工作仍在 Session 中完成。
//!
//! - `input`：终端输入的唯一所有者
//! - `turn`：把对话的一次操作驱动到结束，以及其中调用所等待的审批
//! - `output`：对话运行时流式显示的内容
//! - `term`：绘制在终端上的行及其颜色
//! - `commands`：斜杠命令，从不发给模型
//! - `storage`：对话保存在哪里，以及先打开哪一个
//! - `info`：启动横幅、`/status` 与 `/help`

mod commands;
mod info;
mod input;
mod output;
mod storage;
mod term;
mod turn;

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use zx_agent::Session;
use zx_agent::ai::{Provider, Reasoning};
use zx_agent::session::SessionError;
use zx_app::config::Builtin;
use zx_app::otel::{Telemetry, TraceHook};
use zx_app::shutdown::{Interrupt, Signals};
use zx_app::{Application, Approvals, SessionPlace};

use self::commands::Command;
use self::info::{About, banner, help, status};
use self::input::Line;
use self::output::Output;
use self::storage::{Keeping, Storage, opening};
use self::term::Tone;
use self::turn::{Operation, TurnIo, drive_turn};
use crate::application::{connect, open_or_create};
use crate::cli::ChatArgs;
use crate::process::{EXIT_CANCELLED, EXIT_COMPLETED, EXIT_ERROR, with_telemetry};
use crate::render::visible;

/// 空闲时在这段时间内第二次按 Ctrl+C 则退出。
const QUIT_INTERRUPT_WINDOW: Duration = Duration::from_secs(2);
/// 审批请求的回答，按请求与 /help 中显示的写法。
const APPROVAL_MENU: &str = "1/y allow once · 2 allow identical calls in this conversation · 3/n deny · 4 discuss";
const PROMPT: &str = "zx> ";

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Terminal,
    Script,
}

enum Flow {
    Continue,
    Prompt(String),
    New,
    Exit(u8),
}

struct Built {
    session: Session,
    /// 会话保存在哪里，以便从那里再次打开。
    place: SessionPlace,
    provider: Arc<dyn Provider>,
    about: About,
}

/// 本次 chat 的每个对话都用它构建。
struct Chat {
    app: Application,
    output: Output,
}

impl Chat {
    /// `model` 的对话，保存在 `place`：为它构建 agent（重新读取 agent 文件），对话是 agent
    /// 唯一的会话，即 `resume` 指明的会话或一个新会话。
    async fn build(&self, model: &str, place: &SessionPlace, resume: Option<&str>) -> Result<Built> {
        // 由终端前的用户回答；`drive_turn` 把回答传下去。
        let approvals = Approvals::Person("shell commands require interactive approval");
        let agent = self.app.build(Builtin::Assistant.name(), model, place, approvals)?;
        let session = open_or_create(&agent, resume).await?;
        let about = About::of(&agent, &session, place.path_of(session.id()).await?)?;
        Ok(Built {
            session,
            place: place.clone(),
            provider: Arc::clone(agent.provider()),
            about,
        })
    }
}

pub(crate) async fn run(args: ChatArgs) -> Result<u8> {
    with_telemetry(async move |telemetry| converse(args, telemetry.map(Telemetry::hook)).await).await
}

async fn converse(args: ChatArgs, traces: Option<TraceHook>) -> Result<u8> {
    let ChatArgs {
        agent,
        output: output_mode,
        deltas,
        color,
        session,
        no_session,
        resume,
    } = args;
    let app = connect(agent.overrides()).await?.set_traces(traces);
    let mode = if std::io::stdin().is_terminal() {
        InputMode::Terminal
    } else {
        InputMode::Script
    };
    let chat = Chat {
        output: Output::new(output_mode, deltas, color),
        app,
    };
    let output = &chat.output;
    let model = chat.app.model().to_string();
    let keeping = Keeping::of(no_session, session, resume.as_ref());
    let (storage, first) = opening(keeping, chat.app.cwd()).await?;
    let built = chat.build(&model, &storage.place, first.id()).await?;
    let mut terminal = TerminalInput {
        signals: Signals::new().context("cannot register chat signal handlers")?,
        input: input::spawn(mode)?,
        next_approval: 1,
        mode,
        next_prompt: None,
        last_interrupt: None,
    };
    if let Some(notice) = first.notice() {
        output.line(Tone::Dim, &notice);
    }
    banner(output, &model, &built.about);
    let mut repl = Repl {
        chat: &chat,
        storage,
        built,
        model,
        reasoning: chat.app.reasoning(),
    };
    loop {
        let line = match terminal.read(output).await? {
            Read::Line(line) => line,
            Read::Again => continue,
            Read::Exit(code) => {
                output.finish();
                return Ok(code);
            }
        };
        let text = match line {
            Line::Text(text) => text,
            Line::Rejected(reason) => {
                rejected(output, &reason);
                continue;
            }
        };
        let command = commands::parse(text);
        let flow = match repl.command(command, &mut terminal).await {
            Ok(flow) => flow,
            Err(error) if closed(&error) => repl.reopen(&error).await,
            Err(error) => return Err(error),
        };
        if let Some(code) = repl.follow(flow, &mut terminal).await {
            output.finish();
            return Ok(code);
        }
    }
}

/// 没有任务运行时读取终端得到的结果。
enum Read {
    Line(Line),
    /// 这次无事可做，例如按了一次 Ctrl+C 之后。
    Again,
    /// chat 以这个退出码结束。
    Exit(u8),
}

/// REPL 的输入一侧：终端的行与信号、下一个审批请求的编号，以及下一次读取从哪里开始。
struct TerminalInput {
    input: input::Lines,
    /// 审批请求在整个 chat 中统一编号，这样一个编号只对应一个请求。
    next_approval: u64,
    signals: Signals,
    mode: InputMode,
    /// 下一次不读取、直接发送的提示词，例如任务结束时到达的输入。
    next_prompt: Option<String>,
    /// 空闲时上次按 Ctrl+C 的时间；紧接着再按一次则退出。
    last_interrupt: Option<Instant>,
}

impl TerminalInput {
    /// 读取下一行，或为它排队的提示词。按两次 Ctrl+C、收到 SIGTERM 或输入结束时 chat 结束。
    async fn read(&mut self, output: &Output) -> Result<Read> {
        if self.mode == InputMode::Terminal {
            output.prompt(PROMPT);
        }
        if let Some(text) = self.next_prompt.take() {
            if self.mode == InputMode::Terminal {
                output.echo(&visible(&text));
            }
            return Ok(Read::Line(Line::Text(text)));
        }
        tokio::select! {
            biased;
            interrupt = self.signals.next() => Ok(match interrupt {
                Interrupt::Cancel => {
                    if self.last_interrupt.is_some_and(|at| at.elapsed() <= QUIT_INTERRUPT_WINDOW) {
                        Read::Exit(EXIT_COMPLETED)
                    } else {
                        self.last_interrupt = Some(Instant::now());
                        output.line(Tone::Dim, "[chat] no active task; press Ctrl+C again to exit, or /quit");
                        Read::Again
                    }
                }
                Interrupt::Terminate => Read::Exit(EXIT_CANCELLED),
            }),
            line = self.input.recv() => match line {
                Some(line) => {
                    self.last_interrupt = None;
                    if self.mode == InputMode::Terminal {
                        output.input_echoed();
                    }
                    Ok(Read::Line(line.context("cannot read terminal input")?))
                }
                None => Ok(Read::Exit(EXIT_COMPLETED)),
            },
        }
    }

    /// 一次操作所使用的终端。
    fn io<'a>(&'a mut self, output: &'a Output) -> TurnIo<'a> {
        TurnIo {
            input: &mut self.input,
            next_approval: &mut self.next_approval,
            signals: &mut self.signals,
            mode: self.mode,
            output,
        }
    }
}

/// REPL 的对话一侧：对话、它运行所用的模型与推理级别，以及对话保存在哪里。
struct Repl<'a> {
    chat: &'a Chat,
    storage: Storage,
    built: Built,
    model: String,
    reasoning: Option<Reasoning>,
}

impl Repl<'_> {
    /// 执行没有任务运行时输入的 `command`。
    async fn command(&mut self, command: Command, terminal: &mut TerminalInput) -> Result<Flow> {
        let output = &self.chat.output;
        Ok(match command {
            Command::Prompt(text) => self.operate(Operation::Prompt(text), terminal).await?,
            Command::Compact => self.operate(Operation::Compact, terminal).await?,
            Command::Continue => self.operate(Operation::Continue, terminal).await?,
            Command::New => Flow::New,
            Command::Model(None) => self.say(Tone::Dim, &format!("[chat] model={}", visible(&self.model))),
            Command::Model(Some(next)) => self.set_model(next)?,
            Command::Reasoning(None) => self.say(
                Tone::Dim,
                &format!("[chat] reasoning={}", reasoning_name(self.reasoning)),
            ),
            Command::Reasoning(Some(next)) => self.set_reasoning(&next)?,
            Command::Status => {
                status(output, &self.model, &self.built.about);
                Flow::Continue
            }
            Command::Quit => Flow::Exit(EXIT_COMPLETED),
            Command::Help => {
                help(output);
                Flow::Continue
            }
            Command::Invalid(message) => self.say(Tone::Warn, &format!("[chat] {}", visible(&message))),
            Command::Empty => Flow::Continue,
        })
    }

    /// 运行 `operation`，同时由终端接收插话、审批与信号。
    async fn operate(&self, operation: Operation, terminal: &mut TerminalInput) -> Result<Flow> {
        let mut io = terminal.io(&self.chat.output);
        drive_turn(&self.built.session, operation, &mut io).await
    }

    /// 输出 `text` 并继续。
    fn say(&self, tone: Tone, text: &str) -> Flow {
        self.chat.output.line(tone, text);
        Flow::Continue
    }

    /// 带模型 ID 的 /model：之后的提示词用这个模型，provider 不变。
    fn set_model(&mut self, next: String) -> Result<Flow> {
        self.built
            .session
            .set_model(Arc::clone(&self.built.provider), next.clone())?;
        self.model = next;
        Ok(self.say(Tone::Dim, &format!("[chat] model={}", visible(&self.model))))
    }

    /// 带级别的 /reasoning；没有指明级别时给出警告。
    fn set_reasoning(&mut self, next: &str) -> Result<Flow> {
        match parse_level(next) {
            Ok(level) => {
                self.built.session.set_reasoning(level)?;
                self.reasoning = level;
                Ok(self.say(
                    Tone::Dim,
                    &format!("[chat] reasoning={}", reasoning_name(self.reasoning)),
                ))
            }
            Err(message) => Ok(self.say(Tone::Warn, &format!("[chat] {}", visible(&message)))),
        }
    }

    /// 执行 `flow` 要求 REPL 做的事。chat 结束时返回退出码。
    async fn follow(&mut self, flow: Flow, terminal: &mut TerminalInput) -> Option<u8> {
        match flow {
            Flow::Continue => {}
            Flow::Prompt(text) => terminal.next_prompt = Some(text),
            Flow::Exit(code) => return Some(code),
            Flow::New => self.new_conversation().await,
        }
        None
    }

    /// /new：在保存对话的地方新建一个对话。无法新建时保留当前对话。
    async fn new_conversation(&mut self) {
        let beside = self.storage.beside();
        let place = beside.as_ref().unwrap_or(&self.storage.place);
        let output = &self.chat.output;
        match self.chat.build(&self.model, place, None).await {
            Ok(next) => {
                self.built = next;
                output.reset_totals();
                self.keep_reasoning();
                let file = self
                    .built
                    .about
                    .file
                    .as_deref()
                    .map(|path| format!("; session={}", path.display()))
                    .unwrap_or_default();
                output.line(Tone::Dim, &format!("[chat] new conversation{file}"));
            }
            Err(error) => output.line(
                Tone::Error,
                &format!(
                    "[chat] cannot create a new conversation: {}",
                    visible(&format!("{error:#}"))
                ),
            ),
        }
    }

    /// 对话的会话自行关闭了（记录无法再写入时会这样）：说明原因，并从保存的地方再次打开它。
    /// 保存在内存中的会话关闭后就丢失了，所以此时 chat 结束；再次打开失败时也结束。
    async fn reopen(&mut self, error: &anyhow::Error) -> Flow {
        let output = &self.chat.output;
        output.line(Tone::Error, &format!("[chat] {}", visible(&format!("{error:#}"))));
        if !self.built.place.is_persistent() {
            return Flow::Exit(EXIT_ERROR);
        }
        let id = self.built.session.id().to_string();
        let place = self.built.place.clone();
        match self.chat.build(&self.model, &place, Some(&id)).await {
            Ok(next) => {
                self.built = next;
                self.keep_reasoning();
                output.line(Tone::Dim, "[chat] session opened again from where it is kept");
                Flow::Continue
            }
            Err(reopen) => {
                output.line(
                    Tone::Error,
                    &format!(
                        "[chat] cannot open the session again: {}",
                        visible(&format!("{reopen:#}"))
                    ),
                );
                Flow::Exit(EXIT_ERROR)
            }
        }
    }

    /// 给新建或重新打开的会话设置 /reasoning 选定的推理级别；会话开始时用的是配置里的级别。
    fn keep_reasoning(&self) {
        if self.reasoning == self.chat.app.reasoning() {
            return;
        }
        if let Err(error) = self.built.session.set_reasoning(self.reasoning) {
            self.chat.output.line(
                Tone::Error,
                &format!(
                    "[chat] cannot keep reasoning={}: {error}",
                    reasoning_name(self.reasoning)
                ),
            );
        }
    }
}

/// `error` 是否表示对话的会话已关闭。
fn closed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SessionError>() == Some(&SessionError::Closed)
}

/// 被丢弃的输入行既不结束对话，也不结束当前任务。
fn rejected(output: &Output, reason: &str) {
    output.line(Tone::Warn, &format!("[chat] input rejected: {}", visible(reason)));
}

/// /reasoning 的级别；`default` 时为 `None`。
fn parse_level(text: &str) -> Result<Option<Reasoning>, String> {
    if text.trim().eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    text.parse().map(Some)
}

fn reasoning_name(reasoning: Option<Reasoning>) -> &'static str {
    reasoning.map_or("default", Reasoning::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_session_is_told_from_other_errors_however_it_is_carried() {
        assert!(closed(&anyhow::Error::from(SessionError::Closed)));
        assert!(closed(
            &anyhow::Error::from(SessionError::Closed).context("cannot start the prompt")
        ));
        assert!(!closed(&anyhow::Error::from(SessionError::Busy)));
        assert!(!closed(&anyhow::anyhow!("session is closed")));
    }
}
