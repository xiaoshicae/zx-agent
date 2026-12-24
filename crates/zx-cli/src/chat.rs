//! `zx-agent chat`：在终端里逐行对话；模型与工具的工作仍在 Session 中完成。
//!
//! - `input`：输入的一侧：stdin 的唯一读者，以及停止信号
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

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use zx_ai::Reasoning;
use zx_app::config::Builtin;
use zx_app::otel::Telemetry;
use zx_app::shutdown::Interrupt;
use zx_app::{Application, Approvals, ConfiguredAgent, SessionPlace};
use zx_core::input::Input;
use zx_core::{Run, Session};

use self::commands::{Command, SERVER_DEFAULT};
use self::info::{banner, help, status};
use self::input::{InputMode, TerminalInput};
use self::output::{Output, Totals};
use self::storage::{Storage, opening};
use self::term::Tone;
use self::turn::drive;
use crate::application::{open_or_create, with_application};
use crate::cli::ChatArgs;
use crate::process::{EXIT_CANCELLED, EXIT_COMPLETED, EXIT_ERROR};

/// 空闲时在这段时间内第二次按 Ctrl+C 则退出。
const QUIT_INTERRUPT_WINDOW: Duration = Duration::from_secs(2);
/// 审批请求的回答，按请求与 /help 中显示的写法。
const APPROVAL_MENU: &str = "1/y allow once · 2 allow identical calls in this conversation · 3/n deny";
const PROMPT: &str = "zx> ";

/// 一行输入或一次运行之后，chat 接下来要做的事。
enum Flow {
    /// 读下一行。
    Continue,
    /// 把这段文字作为提示词发送。
    Prompt(String),
    /// 换成一个新对话。
    New,
    /// 以这个退出码结束。
    Exit(u8),
}

/// 当前的对话：为它构建的 agent、agent 唯一的会话，以及会话的文件；保存在内存中时没有文件。
struct Conversation {
    agent: ConfiguredAgent,
    session: Session,
    file: Option<PathBuf>,
}

impl Conversation {
    /// 用 `model` 与 `reasoning` 的对话，保存在 `place`：为它构建 agent（重新读取 agent 文件），会话是
    /// `resume` 指明的那个，或一个新会话。
    async fn open(
        app: &Application,
        model: &str,
        reasoning: Option<Reasoning>,
        place: &SessionPlace,
        resume: Option<&str>,
    ) -> Result<Self> {
        // 由终端前的用户回答；`drive` 把回答传下去。
        let approvals = Approvals::Person;
        let agent = app.build(Builtin::Assistant.name(), model, place, approvals)?;
        let session = open_or_create(&agent, resume).await?;
        session.set_reasoning(reasoning)?;
        let file = place.path_of(session.id()).await?;
        Ok(Self { agent, session, file })
    }
}

/// 在终端里对话直到结束，返回退出码。`Err` 是对话开始前发现的配置问题，或终端输入读取失败。
pub(crate) async fn run(args: ChatArgs) -> Result<u8> {
    with_application(args.agent.overrides(), Telemetry::hook, async move |app| {
        let mut output = Output::new(args.output, args.color);
        let (storage, first) = opening(args.no_session, args.session, args.resume, app.cwd(), &mut output).await?;
        let conversation =
            Conversation::open(&app, app.model(), app.reasoning(), &storage.place, first.as_deref()).await?;
        // 从这里起由 chat 处理信号；在此之前它们直接结束进程。
        let input = TerminalInput::open()?;
        banner(&mut output, &conversation)?;
        let mut repl = Repl {
            app,
            input,
            output,
            storage,
            conversation,
            last_interrupt: None,
        };
        let code = repl.converse().await?;
        repl.output.terminal.finish();
        Ok(code)
    })
    .await
}

/// 一次 chat：它的输入与输出、对话，以及对话保存在哪里。
struct Repl {
    app: Application,
    input: TerminalInput,
    output: Output,
    storage: Storage,
    conversation: Conversation,
    /// 空闲时上次按 Ctrl+C 的时间；紧接着再按一次则退出。
    last_interrupt: Option<Instant>,
}

impl Repl {
    /// 逐行对话，直到用户退出、输入结束或会话的记录无法再写入；返回退出码。
    async fn converse(&mut self) -> Result<u8> {
        let mut flow = Flow::Continue;
        loop {
            flow = match flow {
                Flow::Exit(code) => return Ok(code),
                Flow::New => self.new_conversation().await?,
                Flow::Continue => self.next_line().await?,
                Flow::Prompt(text) => self.command(Command::Prompt(text)).await?,
            };
        }
    }

    /// 没有任务运行时，读取并执行下一行。按两次 Ctrl+C、收到 SIGTERM 或输入结束时 chat 结束。
    async fn next_line(&mut self) -> Result<Flow> {
        if self.input.mode == InputMode::Terminal {
            self.output.terminal.prompt(PROMPT);
        }
        let line = tokio::select! {
            biased;
            interrupt = self.input.signals.next() => return Ok(match interrupt {
                Interrupt::Terminate => Flow::Exit(EXIT_CANCELLED),
                Interrupt::Cancel if self.last_interrupt.is_some_and(|at| at.elapsed() <= QUIT_INTERRUPT_WINDOW) => {
                    Flow::Exit(EXIT_COMPLETED)
                }
                Interrupt::Cancel => {
                    self.last_interrupt = Some(Instant::now());
                    self.say(Tone::Dim, "[chat] no active task; press Ctrl+C again to exit, or /quit")
                }
            }),
            line = self.input.lines.recv() => line,
        };
        let Some(line) = line else {
            return Ok(Flow::Exit(EXIT_COMPLETED));
        };
        self.last_interrupt = None;
        match self.input.text(line, &mut self.output)? {
            Some(text) => self.command(commands::parse(&text)).await,
            None => Ok(Flow::Continue),
        }
    }

    /// 执行没有任务运行时输入的 `command`。
    async fn command(&mut self, command: Command) -> Result<Flow> {
        let session = &self.conversation.session;
        Ok(match command {
            Command::Prompt(text) => self.task(session.send(text)?).await?,
            Command::Continue => self.task(session.continue_run()?).await?,
            Command::Compact => {
                let (report, cancelled) = drive(session, session.compact()?, &mut self.input, &mut self.output).await?;
                self.output.compaction_report(&report);
                self.ended(cancelled)
            }
            Command::New => Flow::New,
            Command::Model(next) => {
                if let Some(next) = next {
                    session.set_model(Arc::clone(self.conversation.agent.provider()), next)?;
                }
                let model = session.model()?;
                self.say(Tone::Dim, &format!("[chat] model={model}"))
            }
            Command::ShowReasoning => self.show_reasoning()?,
            Command::SetReasoning(level) => {
                session.set_reasoning(level)?;
                self.show_reasoning()?
            }
            Command::Status => {
                status(&mut self.output, &self.conversation)?;
                Flow::Continue
            }
            Command::Quit => Flow::Exit(EXIT_COMPLETED),
            Command::Help => {
                help(&mut self.output);
                Flow::Continue
            }
            Command::Invalid(message) => self.say(Tone::Warn, &format!("[chat] {message}")),
            Command::Empty => Flow::Continue,
        })
    }

    /// 把任务 `run` 读到结束，并报告它。
    async fn task(&mut self, run: Run) -> Result<Flow> {
        let started = Instant::now();
        let session = &self.conversation.session;
        let (report, cancelled) = drive(session, run, &mut self.input, &mut self.output).await?;
        self.output.report(&report, started.elapsed());
        Ok(self.ended(cancelled))
    }

    /// 一次运行结束之后，返回接下来要做的事：被取消的运行给出 `cancelled`；会话的记录无法再写入时
    /// （运行的报告已说明原因）以 1 退出。运行没有读到的输入，在它自己结束时成为下一个提示词，
    /// 否则丢弃。
    fn ended(&mut self, cancelled: Option<Flow>) -> Flow {
        let session = &self.conversation.session;
        let next = if session.is_closed() {
            Some(Flow::Exit(EXIT_ERROR))
        } else {
            cancelled
        };
        let unread: Vec<String> = session
            .queues()
            .take_all()
            .into_iter()
            .map(|pending| match pending.into_input() {
                Input::User { text, .. } => text,
                Input::Custom(message) => message.content,
            })
            .collect();
        if unread.is_empty() {
            return next.unwrap_or(Flow::Continue);
        }
        let Some(next) = next else {
            self.output.line(
                Tone::Dim,
                "[chat] steering input was not read before the task ended; sending it as the next prompt",
            );
            return Flow::Prompt(unread.join("\n\n"));
        };
        let (count, texts) = (unread.len(), unread.join(" / "));
        self.output.line(
            Tone::Dim,
            &format!("[chat] discarded {count} steering input(s) the model had not read: {texts}"),
        );
        next
    }

    fn show_reasoning(&mut self) -> Result<Flow> {
        let level = self.conversation.session.reasoning()?;
        let level = level.map_or(SERVER_DEFAULT, Reasoning::as_str);
        Ok(self.say(Tone::Dim, &format!("[chat] reasoning={level}")))
    }

    /// 输出 `text` 并继续。
    fn say(&mut self, tone: Tone, text: &str) -> Flow {
        self.output.line(tone, text);
        Flow::Continue
    }

    /// /new：在保存对话的地方新建一个对话，仍用当前的模型与推理级别。无法新建时保留当前对话。
    async fn new_conversation(&mut self) -> Result<Flow> {
        let session = &self.conversation.session;
        let (model, reasoning) = (session.model()?, session.reasoning()?);
        let beside = self.storage.beside();
        let place = beside.as_ref().unwrap_or(&self.storage.place);
        let next = match Conversation::open(&self.app, &model, reasoning, place, None).await {
            Ok(next) => next,
            Err(error) => {
                let why = format!("[chat] cannot create a new conversation: {error:#}");
                return Ok(self.say(Tone::Error, &why));
            }
        };
        let file = next
            .file
            .as_deref()
            .map(|path| format!("; session={}", path.display()))
            .unwrap_or_default();
        self.conversation = next;
        self.output.totals = Totals::default();
        Ok(self.say(Tone::Dim, &format!("[chat] new conversation{file}")))
    }
}
