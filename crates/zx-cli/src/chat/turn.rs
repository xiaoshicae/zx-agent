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
use super::input::{InputMode, Received, TerminalInput};
use super::output::Output;
use super::term::Tone;
use super::{APPROVAL_MENU, Flow};
use crate::process::{EXIT_CANCELLED, EXIT_COMPLETED};
use crate::render::{describe_arguments, describe_call};

const APPROVAL_PROMPT: &str = "[approval] choose 1, 2 or 3:";

/// 把 `session` 的 `run` 读到结束，同时由终端接收插话、审批与信号。返回它的报告；
/// 它被信号或输入的一行取消时，还有 REPL 接下来要做的事。
pub(super) async fn drive<T>(
    session: &Session,
    mut run: Run<T>,
    input: &mut TerminalInput,
    output: &mut Output,
) -> Result<(T, Option<Flow>)> {
    // 等待用户审批的调用；下一行就是对它的回答。
    let mut asked = None;
    let cancelled = loop {
        tokio::select! {
            biased;
            interrupt = input.signals.next() => break Some(match interrupt {
                Interrupt::Cancel => Flow::Continue,
                Interrupt::Terminate => Flow::Exit(EXIT_CANCELLED),
            }),
            event = run.next() => match event {
                Some(event) => observed(output, &mut asked, &event),
                None => break None,
            },
            line = input.lines.recv(), if input.mode == InputMode::Terminal || asked.is_some() => {
                if let Some(next) = typed(session, input, output, &mut asked, line)? {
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
fn observed(output: &mut Output, asked: &mut Option<ApprovalRequest>, event: &Event) {
    output.emit(event);
    if let EventKind::ApprovalRequested(request) = &event.event {
        show_approval(output, request);
        *asked = Some(request.clone());
    } else if let EventKind::ApprovalResolved {
        approval_id: Some(ended),
        approval: ApprovalResult::TimedOut | ApprovalResult::Cancelled,
        ..
    } = &event.event
        // 用户回答之前，运行已不再等待。
        && asked.take_if(|request| &request.approval_id == ended).is_some()
    {
        output.line(
            Tone::Warn,
            "[approval] the request expired; the task goes on without the call",
        );
    }
}

/// 运行期间输入的一行：对审批菜单的回答、插话，或不涉及会话的命令。这一行（或输入的结束）要取消运行时，
/// 返回 REPL 接下来要做的事。
fn typed(
    session: &Session,
    input: &TerminalInput,
    output: &mut Output,
    asked: &mut Option<ApprovalRequest>,
    line: Received,
) -> Result<Option<Flow>> {
    let Some(line) = line else {
        return Ok(Some(Flow::Exit(EXIT_COMPLETED)));
    };
    let Some(text) = input.text(line, output)? else {
        return Ok(None);
    };
    match commands::parse(&text) {
        Command::New => return Ok(Some(Flow::New)),
        Command::Quit => return Ok(Some(Flow::Exit(EXIT_COMPLETED))),
        _ if asked.is_some() => answer_approval(session, output, asked, &text),
        Command::Prompt(text) => {
            session.queues().steer(text);
            output.line(Tone::Dim, "[chat] steering input queued");
        }
        Command::Model(_) => refuse_while_busy(output, "changing models"),
        Command::ShowReasoning | Command::SetReasoning(_) => refuse_while_busy(output, "changing the reasoning level"),
        Command::Continue => refuse_while_busy(output, "/continue"),
        Command::Status => refuse_while_busy(output, "/status"),
        Command::Compact => refuse_while_busy(output, "/compact"),
        Command::Help => help(output),
        Command::Invalid(message) => output.line(Tone::Warn, &format!("[chat] {message}")),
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

/// 调用等待审批时输入的一行：菜单选项。
fn answer_approval(session: &Session, output: &mut Output, asked: &mut Option<ApprovalRequest>, text: &str) {
    let decision = match text.trim().to_ascii_lowercase().as_str() {
        "1" | "y" | "yes" => ApprovalDecision::AllowOnce,
        "2" => ApprovalDecision::AllowSession,
        "3" | "n" | "no" => ApprovalDecision::Deny("declined by the user".into()),
        _ => return output.line(Tone::Warn, APPROVAL_PROMPT),
    };
    if let Some(request) = asked.take()
        && session.resolve_approval(&request.approval_id, decision).is_err()
    {
        // 没有批准任何调用：回答到来之前请求已结束。
        output.line(Tone::Warn, "[approval] the request expired");
    }
}

fn show_approval(output: &mut Output, request: &ApprovalRequest) {
    // 标签着色，调用本身以默认颜色加粗：这是用户必须读的内容。
    let call = format!(" {}", describe_call(&request.tool_name, &request.args));
    output
        .terminal
        .line(&[(Tone::Warn, "[approval]"), (Tone::Strong, &call)]);
    for line in describe_arguments(&request.args) {
        output.line(Tone::Plain, &format!("  {line}"));
    }
    output.line(Tone::Dim, &format!("  {}", request.reason));
    output.line(Tone::Dim, &format!("  {APPROVAL_MENU}"));
    output.line(Tone::Warn, APPROVAL_PROMPT);
}
