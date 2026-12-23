//! 一次运行进行期间的终端：显示它的事件，接收插话、审批与信号，直到它结束。
//!
//! 运行由这个循环读取：每个事件到达时就显示，等待审批的调用也由一个事件宣告。
//! 用户的回答连同运行给请求的 ID 一起经会话传回。

use anyhow::Result;
use zx_app::shutdown::Interrupt;
use zx_core::events::{ApprovalRequest, ApprovalResult, Event, EventKind};
use zx_core::policy::ApprovalDecision;
use zx_core::{Run, Session};

use super::commands::{self, Command};
use super::info::help;
use super::output::Output;
use super::term::Tone;
use super::{APPROVAL_MENU, Flow, InputMode, Received, TerminalInput};
use crate::process::{EXIT_CANCELLED, EXIT_COMPLETED};
use crate::render::{describe_arguments, describe_call, visible};

const APPROVAL_PROMPT: &str = "[approval] choose 1, 2, 3 or 4:";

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
    request: ApprovalRequest,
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

/// 把 `session` 的 `run` 读到结束，同时由终端接收插话、审批与信号。返回它的报告；它被信号或输入的一行
/// 取消时，还有 REPL 接下来要做的事。
pub(super) async fn drive<T>(
    session: &Session,
    mut run: Run<T>,
    terminal: &mut TerminalInput,
    output: &mut Output,
) -> Result<(T, Option<Flow>)> {
    let mut pending = Pending::None;
    let cancelled = loop {
        tokio::select! {
            biased;
            interrupt = terminal.signals.next() => break Some(match interrupt {
                Interrupt::Cancel => Flow::Continue,
                Interrupt::Terminate => Flow::Exit(EXIT_CANCELLED),
            }),
            event = run.next() => match event {
                Some(event) => observed(&mut terminal.next_approval, output, &mut pending, &event),
                None => break None,
            },
            line = terminal.input.recv(), if terminal.mode == InputMode::Terminal || pending.waiting() => {
                if let Some(next) = typed(session, terminal, output, &mut pending, line)? {
                    break Some(next);
                }
            }
        }
    };
    if cancelled.is_some() {
        session.cancel();
        while let Some(event) = run.next().await {
            output.emit(&event);
        }
    }
    Ok((run.wait().await, cancelled))
}

/// 运行的一个事件：显示它，并跟进它宣告或结束的审批。
fn observed(next_approval: &mut u64, output: &mut Output, pending: &mut Pending, event: &Event) {
    output.emit(event);
    if let EventKind::ApprovalRequested(request) = &event.event {
        let number = *next_approval;
        *next_approval = number.saturating_add(1);
        let ticket = Ticket {
            number,
            request: request.clone(),
        };
        show_approval(output, &ticket);
        *pending = Pending::Choosing(ticket);
    } else if let EventKind::ApprovalResolved {
        approval_id: Some(ended),
        approval: ApprovalResult::TimedOut | ApprovalResult::Cancelled,
        ..
    } = &event.event
        // 用户回答之前，运行已不再等待。
        && pending.ticket().is_some_and(|ticket| &ticket.request.approval_id == ended)
        && let Some(ticket) = pending.take()
    {
        output.line(
            Tone::Warn,
            &format!(
                "[approval] request {} expired; the task goes on without the call",
                ticket.number
            ),
        );
    }
}

/// 运行期间输入的一行：对审批菜单的回答、插话，或不涉及会话的命令。这一行（或输入的结束）要取消运行时，
/// 返回 REPL 接下来要做的事。
fn typed(
    session: &Session,
    terminal: &TerminalInput,
    output: &mut Output,
    pending: &mut Pending,
    line: Received,
) -> Result<Option<Flow>> {
    let Some(line) = line else {
        return Ok(Some(Flow::Exit(EXIT_COMPLETED)));
    };
    let Some(text) = terminal.text(line, output)? else {
        return Ok(None);
    };
    match commands::parse(&text) {
        Command::New => return Ok(Some(Flow::New)),
        Command::Quit => return Ok(Some(Flow::Exit(EXIT_COMPLETED))),
        _ if pending.waiting() => answer_approval(session, output, pending, text),
        Command::Prompt(text) => {
            session.queues().steer(text);
            output.line(Tone::Dim, "[chat] steering input queued");
        }
        Command::Model(_) => refuse_while_busy(output, "changing models"),
        Command::Reasoning(_) => refuse_while_busy(output, "changing the reasoning level"),
        Command::Continue => refuse_while_busy(output, "/continue"),
        Command::Status => refuse_while_busy(output, "/status"),
        Command::Compact => refuse_while_busy(output, "/compact"),
        Command::Help => help(output),
        Command::Invalid(message) => output.line(Tone::Warn, &format!("[chat] {}", visible(&message))),
        Command::Empty => {}
    }
    Ok(None)
}

/// 拒绝 `what`，一个要等运行结束才能执行的命令。
fn refuse_while_busy(output: &mut Output, what: &str) {
    output.line(
        Tone::Warn,
        &format!("[chat] wait for the current task or cancel it before {what}"),
    );
}

/// 调用等待审批时输入的一行：菜单选项，或不运行调用、改为讨论它的消息。
fn answer_approval(session: &Session, output: &mut Output, pending: &mut Pending, text: String) {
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
fn answer(session: &Session, output: &mut Output, ticket: &Ticket, decision: ApprovalDecision) {
    if session.resolve_approval(&ticket.request.approval_id, decision).is_err() {
        // 没有批准任何调用：回答到来之前请求已结束。
        output.line(Tone::Warn, &format!("[approval] request {} expired", ticket.number));
    }
}

fn deny(session: &Session, output: &mut Output, ticket: &Ticket, reason: &str) {
    answer(session, output, ticket, ApprovalDecision::Deny(reason.into()));
}

fn show_approval(output: &mut Output, Ticket { number, request }: &Ticket) {
    let style = output.terminal.style();
    // 标签着色，调用本身以默认颜色加粗：这是用户必须读的内容。
    output.line(
        Tone::Plain,
        &format!(
            "{} {}",
            style.paint(Tone::Warn, &format!("[approval {number}]")),
            style.paint(Tone::Strong, &describe_call(&request.tool_name, &request.args))
        ),
    );
    for line in describe_arguments(&request.args) {
        output.line(Tone::Plain, &format!("  {line}"));
    }
    output.line(Tone::Dim, &format!("  {}", visible(&request.reason)));
    output.line(Tone::Dim, &format!("  {APPROVAL_MENU}"));
    output.line(Tone::Warn, APPROVAL_PROMPT);
}
