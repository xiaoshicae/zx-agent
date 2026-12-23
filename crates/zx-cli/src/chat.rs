//! `zx-agent chat`：在终端里逐行对话；模型与工具的工作仍在 Session 中完成。
//!
//! - `input`：终端输入的唯一所有者
//! - `turn`：一次运行进行期间的终端，以及其中调用所等待的审批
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
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use zx_ai::Reasoning;
use zx_app::config::{Builtin, Config};
use zx_app::otel::{Telemetry, TraceHook};
use zx_app::shutdown::{Interrupt, Signals};
use zx_app::{Application, Approvals, ConfiguredAgent, SessionPlace};
use zx_core::input::Input;
use zx_core::{Run, Session};

use self::commands::Command;
use self::info::{banner, help, status};
use self::input::Line;
use self::output::{Output, Totals};
use self::storage::{Storage, opening};
use self::term::Tone;
use self::turn::drive;
use crate::application::{connect, open_or_create, open_session};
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

/// 当前的对话：为它构建的 agent、agent 唯一的会话，以及会话的文件；保存在内存中时没有文件。
struct Conversation {
    agent: ConfiguredAgent,
    session: Session,
    file: Option<PathBuf>,
}

impl Conversation {
    /// `model` 的对话，保存在 `place`：为它构建 agent（重新读取 agent 文件），会话是 `resume`
    /// 指明的那个，或一个新会话。
    async fn open(app: &Application, model: &str, place: &SessionPlace, resume: Option<&str>) -> Result<Self> {
        // 由终端前的用户回答；`drive` 把回答传下去。
        let approvals = Approvals::Person;
        let agent = app.build(Builtin::Assistant.name(), model, place, approvals)?;
        let session = open_or_create(&agent, resume).await?;
        let file = place.path_of(session.id()).await?;
        Ok(Self { agent, session, file })
    }
}

pub(crate) async fn run(args: ChatArgs) -> Result<u8> {
    with_telemetry(async move |config, telemetry| converse(args, config, telemetry.map(Telemetry::hook)).await).await
}

async fn converse(args: ChatArgs, config: Config, traces: Option<TraceHook>) -> Result<u8> {
    let ChatArgs {
        agent,
        output: output_mode,
        color,
        session,
        no_session,
        resume,
    } = args;
    let app = connect(config, agent.overrides()).await?.set_traces(traces);
    let mode = if std::io::stdin().is_terminal() {
        InputMode::Terminal
    } else {
        InputMode::Script
    };
    let mut output = Output::new(output_mode, color);
    let model = app.model().to_string();
    let (storage, first) = opening(no_session, session, resume, app.cwd(), &mut output).await?;
    let conversation = Conversation::open(&app, &model, &storage.place, first.as_deref()).await?;
    let terminal = TerminalInput {
        signals: Signals::new().context("cannot register chat signal handlers")?,
        input: input::spawn(mode)?,
        next_approval: 1,
        mode,
    };
    banner(&mut output, &model, &conversation)?;
    let mut repl = Repl {
        reasoning: app.reasoning(),
        app,
        terminal,
        output,
        storage,
        conversation,
        model,
        last_interrupt: None,
    };
    let mut flow = Flow::Continue;
    let code = loop {
        flow = match flow {
            Flow::Exit(code) => break code,
            Flow::New => repl.new_conversation().await,
            next if repl.conversation.session.is_closed() => repl.reopen(next).await,
            Flow::Continue => repl.next_line().await?,
            Flow::Prompt(text) => repl.command(Command::Prompt(text)).await?,
        };
    };
    repl.output.terminal.finish();
    Ok(code)
}

/// 输入所有者发来的一行；输入结束后为 `None`。
type Received = Option<std::io::Result<Line>>;

/// chat 的输入一侧：终端的行与信号，以及下一个审批请求的编号。
struct TerminalInput {
    input: input::Lines,
    /// 审批请求在整个 chat 中统一编号，这样一个编号只对应一个请求。
    next_approval: u64,
    signals: Signals,
    mode: InputMode,
}

impl TerminalInput {
    /// `line` 的文本；没有交付的一行在说明原因后为 `None`：它既不结束对话，也不结束当前任务。
    fn text(&self, line: std::io::Result<Line>, output: &mut Output) -> Result<Option<String>> {
        if self.mode == InputMode::Terminal {
            output.terminal.input_echoed();
        }
        match line.context("cannot read terminal input")? {
            Line::Text(text) => Ok(Some(text)),
            Line::Rejected(reason) => {
                output.line(Tone::Warn, &format!("[chat] input rejected: {}", visible(&reason)));
                Ok(None)
            }
        }
    }
}

/// 一次 chat：它的终端、对话、对话运行所用的模型与推理级别，以及对话保存在哪里。
struct Repl {
    app: Application,
    terminal: TerminalInput,
    output: Output,
    storage: Storage,
    conversation: Conversation,
    model: String,
    reasoning: Option<Reasoning>,
    /// 空闲时上次按 Ctrl+C 的时间；紧接着再按一次则退出。
    last_interrupt: Option<Instant>,
}

impl Repl {
    /// 没有任务运行时，读取并执行下一行。按两次 Ctrl+C、收到 SIGTERM 或输入结束时 chat 结束。
    async fn next_line(&mut self) -> Result<Flow> {
        if self.terminal.mode == InputMode::Terminal {
            self.output.terminal.prompt(PROMPT);
        }
        let line = tokio::select! {
            biased;
            interrupt = self.terminal.signals.next() => return Ok(match interrupt {
                Interrupt::Terminate => Flow::Exit(EXIT_CANCELLED),
                Interrupt::Cancel if self.last_interrupt.is_some_and(|at| at.elapsed() <= QUIT_INTERRUPT_WINDOW) => {
                    Flow::Exit(EXIT_COMPLETED)
                }
                Interrupt::Cancel => {
                    self.last_interrupt = Some(Instant::now());
                    self.say(Tone::Dim, "[chat] no active task; press Ctrl+C again to exit, or /quit")
                }
            }),
            line = self.terminal.input.recv() => line,
        };
        let Some(line) = line else {
            return Ok(Flow::Exit(EXIT_COMPLETED));
        };
        self.last_interrupt = None;
        match self.terminal.text(line, &mut self.output)? {
            Some(text) => self.command(commands::parse(&text)).await,
            None => Ok(Flow::Continue),
        }
    }

    /// 执行没有任务运行时输入的 `command`。
    async fn command(&mut self, command: Command) -> Result<Flow> {
        Ok(match command {
            Command::Prompt(text) => self.task(self.conversation.session.send(text)?).await?,
            Command::Continue => self.task(self.conversation.session.continue_run()?).await?,
            Command::Compact => {
                let session = &self.conversation.session;
                let (report, cancelled) =
                    drive(session, session.compact()?, &mut self.terminal, &mut self.output).await?;
                self.output.compaction_report(&report);
                self.ended(cancelled)
            }
            Command::New => Flow::New,
            Command::Model(None) => self.say(Tone::Dim, &format!("[chat] model={}", visible(&self.model))),
            Command::Model(Some(next)) => self.set_model(next)?,
            Command::Reasoning(None) => self.say(
                Tone::Dim,
                &format!("[chat] reasoning={}", reasoning_name(self.reasoning)),
            ),
            Command::Reasoning(Some(next)) => self.set_reasoning(&next)?,
            Command::Status => {
                status(&mut self.output, &self.model, &self.conversation);
                Flow::Continue
            }
            Command::Quit => Flow::Exit(EXIT_COMPLETED),
            Command::Help => {
                help(&mut self.output);
                Flow::Continue
            }
            Command::Invalid(message) => self.say(Tone::Warn, &format!("[chat] {}", visible(&message))),
            Command::Empty => Flow::Continue,
        })
    }

    /// 把任务 `run` 读到结束，并报告它。
    async fn task(&mut self, run: Run) -> Result<Flow> {
        let started = Instant::now();
        let session = &self.conversation.session;
        let (report, cancelled) = drive(session, run, &mut self.terminal, &mut self.output).await?;
        self.output.report(&report, started.elapsed());
        Ok(self.ended(cancelled))
    }

    /// 一次运行结束之后，返回接下来要做的事：被取消的运行给出 `cancelled`。运行没有读到的输入，在它自己
    /// 结束时成为下一个提示词，在它被取消时丢弃。
    fn ended(&mut self, cancelled: Option<Flow>) -> Flow {
        let unread: Vec<String> = self
            .conversation
            .session
            .queues()
            .take_all()
            .into_iter()
            .map(|pending| match pending.into_input() {
                Input::User { text, .. } => text,
                Input::Custom(message) => message.content,
            })
            .collect();
        match cancelled {
            Some(next) => {
                if !unread.is_empty() {
                    self.output.line(
                        Tone::Dim,
                        &format!(
                            "[chat] discarded {} steering input(s) the model had not read: {}",
                            unread.len(),
                            visible(&unread.join(" / "))
                        ),
                    );
                }
                next
            }
            None if unread.is_empty() => Flow::Continue,
            None => {
                self.output.line(
                    Tone::Dim,
                    "[chat] steering input was not read before the task ended; sending it as the next prompt",
                );
                Flow::Prompt(unread.join("\n\n"))
            }
        }
    }

    /// 输出 `text` 并继续。
    fn say(&mut self, tone: Tone, text: &str) -> Flow {
        self.output.line(tone, text);
        Flow::Continue
    }

    /// 带模型 ID 的 /model：之后的提示词用这个模型，provider 不变。
    fn set_model(&mut self, next: String) -> Result<Flow> {
        let Conversation { agent, session, .. } = &self.conversation;
        session.set_model(Arc::clone(agent.provider()), next.clone())?;
        self.model = next;
        Ok(self.say(Tone::Dim, &format!("[chat] model={}", visible(&self.model))))
    }

    /// 带级别的 /reasoning；没有指明级别时给出警告。
    fn set_reasoning(&mut self, next: &str) -> Result<Flow> {
        match parse_level(next) {
            Ok(level) => {
                self.conversation.session.set_reasoning(level)?;
                self.reasoning = level;
                Ok(self.say(
                    Tone::Dim,
                    &format!("[chat] reasoning={}", reasoning_name(self.reasoning)),
                ))
            }
            Err(message) => Ok(self.say(Tone::Warn, &format!("[chat] {}", visible(&message)))),
        }
    }

    /// /new：在保存对话的地方新建一个对话，仍用 /model 与 /reasoning 选定的设置。无法新建时保留当前对话。
    async fn new_conversation(&mut self) -> Flow {
        let beside = self.storage.beside();
        let place = beside.as_ref().unwrap_or(&self.storage.place);
        let opened = Conversation::open(&self.app, &self.model, place, None).await;
        match opened.and_then(|next| Ok(next.session.set_reasoning(self.reasoning).map(|()| next)?)) {
            Ok(next) => {
                let file = next
                    .file
                    .as_deref()
                    .map(|path| format!("; session={}", path.display()))
                    .unwrap_or_default();
                self.conversation = next;
                self.output.totals = Totals::default();
                self.say(Tone::Dim, &format!("[chat] new conversation{file}"))
            }
            Err(error) => {
                let error = visible(&format!("{error:#}"));
                self.say(
                    Tone::Error,
                    &format!("[chat] cannot create a new conversation: {error}"),
                )
            }
        }
    }

    /// 对话的会话自行关闭了（记录无法再写入时会这样，运行的报告已说明原因）：从保存的地方再次打开它，
    /// 然后去做 `next`。再次打开失败时 chat 结束；保存在内存中的会话关闭后就丢失了，总是这样。
    async fn reopen(&mut self, next: Flow) -> Flow {
        match self.opened_again().await {
            Ok(session) => {
                self.conversation.session = session;
                self.output
                    .line(Tone::Dim, "[chat] session opened again from where it is kept");
                next
            }
            Err(error) => {
                let error = visible(&format!("{error:#}"));
                self.output
                    .line(Tone::Error, &format!("[chat] cannot open the session again: {error}"));
                Flow::Exit(EXIT_ERROR)
            }
        }
    }

    /// 再次打开的对话的会话，仍用 /model 与 /reasoning 选定的设置。
    async fn opened_again(&self) -> Result<Session> {
        let Conversation { agent, session, .. } = &self.conversation;
        let session = open_session(agent, session.id()).await?;
        session.set_model(Arc::clone(agent.provider()), self.model.clone())?;
        session.set_reasoning(self.reasoning)?;
        Ok(session)
    }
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
