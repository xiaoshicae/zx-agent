//! 把对话的一次操作驱动到结束：提示词、续跑或摘要运行时，由终端接收插话、审批与信号。
//!
//! 操作是一次运行，由这个循环读取：每个事件到达时就显示，等待审批的调用也由一个事件宣告。
//! 用户的回答连同运行给请求的 ID 一起经会话传回。

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use zx_agent::compaction;
use zx_agent::events::{ApprovalResult, Event, EventKind, RunReport};
use zx_agent::input::{Input, PendingInput};
use zx_agent::policy::ApprovalDecision;
use zx_agent::session::SessionError;
use zx_agent::{Run, Session};
use zx_app::shutdown::{Interrupt, Signals};

use super::commands::{self, Command};
use super::info::help;
use super::input::{self, Line};
use super::output::Output;
use super::term::Tone;
use super::{APPROVAL_MENU, Flow, InputMode, rejected};
use crate::process::{EXIT_CANCELLED, EXIT_COMPLETED};
use crate::render::{describe_arguments, describe_call, visible};

const APPROVAL_PROMPT: &str = "[approval] choose 1, 2, 3 or 4:";

pub(super) struct TurnIo<'a> {
    pub(super) input: &'a mut input::Lines,
    /// 下一个审批请求显示时用的编号；在整个 chat 中递增。
    pub(super) next_approval: &'a mut u64,
    pub(super) signals: &'a mut Signals,
    pub(super) mode: InputMode,
    pub(super) output: &'a Output,
}

pub(super) enum Operation {
    Prompt(String),
    Continue,
    Compact,
}

/// 一次操作的运行：任务或摘要。
enum Running {
    Task(Run),
    Compaction(Run<compaction::Report>),
}

impl Running {
    /// 在 `session` 上启动 `operation`。
    fn start(session: &Session, operation: Operation) -> Result<Self, SessionError> {
        Ok(match operation {
            Operation::Prompt(text) => Self::Task(session.send(text)?),
            Operation::Continue => Self::Task(session.continue_run()?),
            Operation::Compact => Self::Compaction(session.compact()?),
        })
    }

    /// 运行的下一个事件；运行结束后为 `None`。
    async fn next(&mut self) -> Option<Event> {
        match self {
            Self::Task(run) => run.next().await,
            Self::Compaction(run) => run.next().await,
        }
    }

    /// 把运行读到结束，显示剩下的事件，返回其报告。
    async fn report(mut self, output: &Output) -> Report {
        while let Some(event) = self.next().await {
            output.emit(&event);
        }
        match self {
            Self::Task(run) => Report::Task(run.wait().await),
            Self::Compaction(run) => Report::Compaction(run.wait().await),
        }
    }
}

enum Report {
    Task(RunReport),
    Compaction(compaction::Report),
}

impl Report {
    fn print(&self, output: &Output, elapsed: Duration) {
        match self {
            Self::Task(report) => output.report(report, elapsed),
            Self::Compaction(report) => output.compaction_report(report),
        }
    }
}

/// 调用等待审批时的菜单选项。
enum Choice {
    Once,
    Session,
    Deny,
    Discuss,
}

/// 等待用户审批的调用。
struct Ticket {
    /// 请求显示时用的编号。
    number: u64,
    /// 请求在运行中的 ID，回答里会指明它。
    approval_id: String,
    tool_name: String,
    args: Value,
    reason: String,
}

/// 用户决定期间，调用所等待的审批。
enum Pending {
    None,
    /// 菜单已显示；下一行就是对它的回答。
    Choosing(Ticket),
    /// 用户选择了讨论：下一行发给模型，并拒绝这个调用。
    Discussing(Ticket),
}

impl Pending {
    fn waiting(&self) -> bool {
        !matches!(self, Self::None)
    }

    fn ticket(&self) -> Option<&Ticket> {
        match self {
            Self::None => None,
            Self::Choosing(ticket) | Self::Discussing(ticket) => Some(ticket),
        }
    }

    fn take(&mut self) -> Option<Ticket> {
        match std::mem::replace(self, Self::None) {
            Self::None => None,
            Self::Choosing(ticket) | Self::Discussing(ticket) => Some(ticket),
        }
    }
}

fn approval_choice(text: &str) -> Option<Choice> {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "y" | "yes" => Some(Choice::Once),
        "2" => Some(Choice::Session),
        "3" | "n" | "no" => Some(Choice::Deny),
        "4" => Some(Choice::Discuss),
        _ => None,
    }
}

/// 操作运行期间输入的提示词发往哪里。
enum Typed {
    /// 发给任务，作为它在下一次请求前读取的插话。
    Steering,
    /// 在摘要之后作为下一个提示词：最多一个，暂存在这里。
    AfterCompaction(Option<String>),
}

/// 一次操作运行期间保存的状态：调用所等待的审批、输入的提示词发往哪里，以及开始时间。
struct TurnState {
    started: Instant,
    pending: Pending,
    typed: Typed,
}

/// 在 `session` 上运行 `operation`，同时由终端接收插话、审批与信号。返回 REPL 接下来要做的事。
pub(super) async fn drive_turn(session: &Session, operation: Operation, io: &mut TurnIo<'_>) -> Result<Flow> {
    let mut state = TurnState {
        started: Instant::now(),
        pending: Pending::None,
        typed: match &operation {
            Operation::Compact => Typed::AfterCompaction(None),
            Operation::Prompt(_) | Operation::Continue => Typed::Steering,
        },
    };
    let mut run = Running::start(session, operation)?;
    loop {
        tokio::select! {
            biased;
            interrupt = io.signals.next() => return interrupted(session, run, io, &mut state, interrupt).await,
            event = run.next() => match event {
                Some(event) => observed(io, &mut state.pending, &event),
                None => return finished(session, &run.report(io.output).await, io, state),
            },
            line = io.input.recv(), if io.mode == InputMode::Terminal || state.pending.waiting() => {
                if let Some(next) = typed(session, io, &mut state, line).await? {
                    drop(state.pending.take());
                    settle(session, run, io.output, state.started).await;
                    return Ok(next);
                }
            }
        }
    }
}

/// 操作的一个事件：显示它，并跟进它宣告或结束的审批。
fn observed(io: &mut TurnIo<'_>, pending: &mut Pending, event: &Event) {
    io.output.emit(event);
    if let EventKind::ApprovalRequested {
        approval_id,
        tool_name,
        args,
        reason,
        ..
    } = &event.event
    {
        let number = *io.next_approval;
        *io.next_approval = number.saturating_add(1);
        let ticket = Ticket {
            number,
            approval_id: approval_id.clone(),
            tool_name: tool_name.clone(),
            args: args.clone(),
            reason: reason.clone(),
        };
        show_approval(io.output, &ticket);
        *pending = Pending::Choosing(ticket);
    } else if let EventKind::ApprovalResolved {
        approval_id: Some(ended),
        approval: ApprovalResult::TimedOut | ApprovalResult::Cancelled,
        ..
    } = &event.event
        // 用户回答之前，运行已不再等待。
        && pending.ticket().is_some_and(|ticket| &ticket.approval_id == ended)
        && let Some(ticket) = pending.take()
    {
        io.output.line(
            Tone::Warn,
            &format!(
                "[approval] request {} expired; the task goes on without the call",
                ticket.number
            ),
        );
    }
}

/// 操作期间按 Ctrl+C 或收到 SIGTERM：取消操作，报告它进行到哪里，并丢弃给它的输入。
async fn interrupted(
    session: &Session,
    run: Running,
    io: &TurnIo<'_>,
    state: &mut TurnState,
    interrupt: Interrupt,
) -> Result<Flow> {
    drop(state.pending.take());
    settle(session, run, io.output, state.started).await;
    if matches!(state.typed, Typed::AfterCompaction(Some(_))) {
        io.output.line(Tone::Dim, "[chat] queued input cleared by cancellation");
    }
    // 给被取消任务的插话不能到达下一个任务。
    let dropped = unread_input(session, io.output);
    if !dropped.is_empty() {
        let described: Vec<String> = dropped.iter().map(describe_queued).collect();
        io.output.line(
            Tone::Dim,
            &format!(
                "[chat] cancellation discarded {} steering input(s): {}",
                dropped.len(),
                visible(&described.join(" / "))
            ),
        );
    }
    Ok(match interrupt {
        Interrupt::Cancel => Flow::Continue,
        Interrupt::Terminate => Flow::Exit(EXIT_CANCELLED),
    })
}

/// 操作结束：输出它的报告，并把到得太晚、没赶上它的输入变成下一个提示词。
fn finished(session: &Session, report: &Report, io: &TurnIo<'_>, state: TurnState) -> Result<Flow> {
    report.print(io.output, state.started.elapsed());
    // 任务结束时到达的插话从未被读取：下一次发送它。
    let late = unread_input(session, io.output);
    if !late.is_empty() {
        io.output.line(
            Tone::Dim,
            "[chat] steering input arrived as the task ended; sending it as the next prompt",
        );
    }
    // 用户的文本成为下一个提示词；扩展排入的消息放回队列，由下一次运行在第一次请求前取走。
    let mut next: Vec<String> = match state.typed {
        Typed::AfterCompaction(Some(prompt)) => vec![prompt],
        Typed::AfterCompaction(None) | Typed::Steering => Vec::new(),
    };
    for message in late {
        match message {
            Input::User { text, .. } => next.push(text),
            custom @ Input::Custom(_) => session.queues().steer(custom),
        }
    }
    Ok(if next.is_empty() {
        Flow::Continue
    } else {
        Flow::Prompt(next.join("\n\n"))
    })
}

/// 操作期间输入的一行：对审批菜单的回答、插话或命令。这一行结束操作时，返回 REPL
/// 接下来要做的事，调用方随后取消操作。
async fn typed(
    session: &Session,
    io: &mut TurnIo<'_>,
    state: &mut TurnState,
    line: Option<std::io::Result<Line>>,
) -> Result<Option<Flow>> {
    if io.mode == InputMode::Terminal && line.is_some() {
        io.output.input_echoed();
    }
    let command = match line {
        Some(line) => match line.context("cannot read terminal input")? {
            Line::Text(text) => {
                if state.pending.waiting() && !commands::ends_the_operation(&text) {
                    answer_approval(session, io.output, &mut state.pending, text);
                    return Ok(None);
                }
                commands::parse(text)
            }
            Line::Rejected(reason) => {
                rejected(io.output, &reason);
                return Ok(None);
            }
        },
        None => {
            if let Some(ticket) = state.pending.take() {
                deny(session, io.output, &ticket, "terminal input closed");
            }
            return Ok(Some(Flow::Exit(EXIT_COMPLETED)));
        }
    };
    match command {
        Command::New => Ok(Some(Flow::New)),
        Command::Quit => Ok(Some(Flow::Exit(EXIT_COMPLETED))),
        command => {
            busy(session, io, state, command).await;
            Ok(None)
        }
    }
}

/// 操作运行期间输入的命令：插话与不涉及会话的命令立即执行；其他命令等操作结束后再执行。
async fn busy(session: &Session, io: &TurnIo<'_>, state: &mut TurnState, command: Command) {
    let output = io.output;
    match command {
        // 调用等待审批时输入的一行是对审批的回答：此时不会有行到达这里。
        Command::Prompt(text) => match &mut state.typed {
            Typed::AfterCompaction(queued @ None) => {
                *queued = Some(text);
                output.line(Tone::Dim, "[chat] input queued after compaction");
            }
            Typed::AfterCompaction(Some(_)) => output.line(
                Tone::Warn,
                "[chat] one input is already queued; wait for compaction or cancel it",
            ),
            Typed::Steering => {
                session.queues().steer(text);
                output.line(Tone::Dim, "[chat] steering input queued");
            }
        },
        Command::Quit | Command::New => unreachable!("quit and new end the operation above"),
        Command::Model(_) => refuse_while_busy(output, "changing models"),
        Command::Reasoning(_) => refuse_while_busy(output, "changing the reasoning level"),
        Command::Continue => refuse_while_busy(output, "/continue"),
        Command::Status => refuse_while_busy(output, "/status"),
        Command::Help => help(output),
        Command::Compact => refuse_while_busy(output, "/compact"),
        Command::Invalid(message) => output.line(Tone::Warn, &format!("[chat] {}", visible(&message))),
        Command::Empty => {}
    }
}

/// 拒绝 `what`，一个要等操作结束才能执行的命令。
fn refuse_while_busy(output: &Output, what: &str) {
    output.line(
        Tone::Warn,
        &format!("[chat] wait for the current task or cancel it before {what}"),
    );
}

/// 取消操作，把它读到结束，并报告它进行到哪里。
async fn settle(session: &Session, run: Running, output: &Output, started: Instant) {
    session.cancel();
    run.report(output).await.print(output, started.elapsed());
}

/// 调用等待审批时输入的一行：菜单选项，或不运行调用、改为讨论它的消息。
fn answer_approval(session: &Session, output: &Output, pending: &mut Pending, text: String) {
    match std::mem::replace(pending, Pending::None) {
        Pending::None => {}
        Pending::Discussing(ticket) => {
            if text.trim().is_empty() {
                output.line(Tone::Warn, "[approval] enter a message to discuss this call");
                *pending = Pending::Discussing(ticket);
            } else {
                session.queues().steer(text);
                deny(session, output, &ticket, "user wants to discuss this call");
            }
        }
        Pending::Choosing(ticket) => match approval_choice(&text) {
            Some(Choice::Once) => answer(session, output, &ticket, ApprovalDecision::AllowOnce),
            Some(Choice::Session) => answer(session, output, &ticket, ApprovalDecision::AllowSession),
            Some(Choice::Deny) => deny(session, output, &ticket, "declined by the user"),
            Some(Choice::Discuss) => {
                output.line(
                    Tone::Warn,
                    "[approval] what would you like to discuss? The call will not run.",
                );
                *pending = Pending::Discussing(ticket);
            }
            None => {
                output.line(Tone::Warn, "[approval] choose 1, 2, 3 or 4");
                *pending = Pending::Choosing(ticket);
            }
        },
    }
}

/// 把用户的决定交给运行；运行可能已不再等待它。
fn answer(session: &Session, output: &Output, ticket: &Ticket, decision: ApprovalDecision) {
    if session.resolve_approval(&ticket.approval_id, decision).is_err() {
        // 没有批准任何调用：回答到来之前请求已结束。
        output.line(Tone::Warn, &format!("[approval] request {} expired", ticket.number));
    }
}

fn deny(session: &Session, output: &Output, ticket: &Ticket, reason: &str) {
    answer(session, output, ticket, ApprovalDecision::Deny(reason.into()));
}

/// `steer` 排入、但没有运行读取的输入；任务只在步骤之间读取它。
fn unread_input(session: &Session, output: &Output) -> Vec<Input> {
    match session.take_queued() {
        Ok(queued) => queued.into_iter().map(PendingInput::into_input).collect(),
        Err(error) => {
            output.line(
                Tone::Error,
                &format!("[chat] cannot take the unread input: {}", visible(&error.to_string())),
            );
            Vec::new()
        }
    }
}

/// 排队的消息压成一行，用于提示。
fn describe_queued(message: &Input) -> String {
    match message {
        Input::User { text, .. } => text.clone(),
        Input::Custom(custom) => format!("[{}] {}", custom.custom_type.as_str(), custom.content),
    }
}

fn show_approval(output: &Output, ticket: &Ticket) {
    let style = output.style();
    // 标签着色，调用本身以默认颜色加粗：这是用户必须读的内容。
    output.line(
        Tone::Plain,
        &format!(
            "{} {}",
            style.paint(Tone::Warn, &format!("[approval {}]", ticket.number)),
            style.paint(Tone::Strong, &describe_call(&ticket.tool_name, &ticket.args))
        ),
    );
    for line in describe_arguments(&ticket.args) {
        output.line(Tone::Plain, &format!("  {line}"));
    }
    output.line(Tone::Dim, &format!("  {}", visible(&ticket.reason)));
    output.line(Tone::Dim, &format!("  {APPROVAL_MENU}"));
    output.line(Tone::Warn, APPROVAL_PROMPT);
}
