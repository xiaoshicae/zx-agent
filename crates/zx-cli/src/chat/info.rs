//! 对话的运行环境（启动时与 `/status` 显示），以及 `/help`。

use anyhow::Result;
use zx_app::builtin::tools::BASH;
use zx_core::transcript::{ListedTranscript, Transcript};

use super::output::{self, Output, Totals};
use super::term::Tone;
use super::{APPROVAL_MENU, Conversation, QUIT_INTERRUPT_WINDOW};
use crate::render::{local_time, visible};

/// `prefix` 之后的 `model= · agent= · session= · cwd=`，用于启动横幅与 `/status`。
fn about_line(prefix: &str, model: &str, conversation: &Conversation) -> String {
    let session = conversation
        .file
        .as_deref()
        .map_or_else(|| "memory".to_string(), |path| path.display().to_string());
    format!(
        "{prefix} model={} · agent={} · session={} · cwd={}",
        visible(model),
        visible(conversation.agent.name()),
        visible(&session),
        visible(&conversation.session.cwd().display().to_string())
    )
}

/// 会话中已有之前的对话时，其中有多少内容。
fn resumed_line(transcript: &Transcript) -> Option<String> {
    if transcript.entries().is_empty() {
        return None;
    }
    let resumed = ListedTranscript::of(transcript);
    let when = local_time(resumed.last_activity_ms)
        .map(|time| format!("; last activity {time}"))
        .unwrap_or_default();
    Some(format!(
        "[chat] resumed {} message(s) from the session file{when}",
        resumed.message_count
    ))
}

/// 对话的运行环境，在第一次运行前显示一次。
pub(super) fn banner(output: &mut Output, model: &str, conversation: &Conversation) -> Result<()> {
    let Conversation { agent, session, .. } = conversation;
    output.line(Tone::Dim, &about_line("[chat]", model, conversation));
    if let Some(line) = session.with_transcript(resumed_line)? {
        output.line(Tone::Dim, &line);
    }
    let tools = session.tool_names();
    let commands = commands_part(tools, agent.auto_approve_commands(), agent.isolates_commands());
    output.line(
        Tone::Dim,
        &format!(
            "[chat] tools={}{commands} · /help for commands",
            visible(&tools.join(","))
        ),
    );
    Ok(())
}

/// 启动横幅中的 ` · <which bash commands ask> · <where commands run>`，在对话有 bash 时显示；
/// 否则为空。`auto_approved` 与 `isolated` 是 [`ConfiguredAgent`](zx_app::ConfiguredAgent)
/// 的同名信息。
fn commands_part(tools: &[String], auto_approved: Option<&[String]>, isolated: bool) -> String {
    if !tools.iter().any(|tool| tool == BASH) {
        return String::new();
    }
    let asks = match auto_approved {
        Some([]) => "every bash command asks first".to_string(),
        Some(prefixes) => format!("bash asks first, except {}", visible(&prefixes.join(", "))),
        None => "bash runs without asking".to_string(),
    };
    let place = if isolated {
        "commands run isolated from this machine"
    } else {
        "commands run with this process's permissions"
    };
    format!(" · {asks} · {place}")
}

pub(super) fn status(output: &mut Output, model: &str, conversation: &Conversation) {
    output.line(Tone::Dim, &about_line("[status]", model, conversation));
    let Totals { turns, requests, usage } = &output.totals;
    let line = format!(
        "[status] this conversation: {turns} turn(s) · {requests} request(s) · {} in · {} out · {} cached{}",
        usage.input,
        usage.output,
        usage.cache_read,
        usage.total_cost.map(output::cost_part).unwrap_or_default()
    );
    output.line(Tone::Dim, &line);
}

pub(super) fn help(output: &mut Output) {
    let quit = format!(
        "                      twice within {} seconds while idle: exit",
        QUIT_INTERRUPT_WINDOW.as_secs()
    );
    let approvals = format!("Approvals: {APPROVAL_MENU}");
    for line in [
        "/new                  start a fresh conversation; approvals granted so far are dropped",
        "/model [id]           show or change the model while idle",
        "/reasoning [level]    show or change the reasoning level while idle: off, minimal,",
        "                      low, medium, high, xhigh, or default to leave it to the server",
        "/compact              summarize old context while retaining raw history",
        "/continue             continue without new input, such as after a failed answer",
        "/status               show the model, session file and what this conversation has used",
        "/quit                 exit chat; Ctrl+D while idle does the same",
        "Ctrl+C                cancel the current task or approval; keep the conversation",
        &quit,
        "While a task runs, a typed line is steering: the model sees it before its next request.",
        "Lines pasted together are sent as one message; a slash command is always one line.",
        &approvals,
    ] {
        output.line(Tone::Plain, line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_banner_says_which_commands_ask_and_where_they_run() {
        let tools = ["read_file".to_string(), "bash".to_string()];
        assert_eq!(
            commands_part(&tools, Some(&["grep".into(), "head".into()]), false),
            " · bash asks first, except grep, head · commands run with this process's permissions"
        );
        assert_eq!(
            commands_part(&tools, None, true),
            " · bash runs without asking · commands run isolated from this machine"
        );
        // 没有 bash 时不运行任何命令。
        assert_eq!(commands_part(&tools[..1], Some(&[]), false), "");
    }
}
