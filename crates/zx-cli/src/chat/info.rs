//! 对话的运行环境（启动时与 `/status` 显示），以及 `/help`。

use std::path::PathBuf;

use anyhow::Result;
use zx_agent::Session;
use zx_agent::builtin::tools::BASH;
use zx_agent::transcript::ListedTranscript;
use zx_app::ConfiguredAgent;

use super::output::{self, Output};
use super::term::Tone;
use super::{APPROVAL_MENU, QUIT_INTERRUPT_WINDOW};
use crate::render::{local_time, visible};

/// 对话的运行环境，启动时与 `/status` 显示。
pub(super) struct About {
    pub(super) agent: String,
    pub(super) tools: Vec<String>,
    /// [`ConfiguredAgent::auto_approve_commands`]：没有任何 bash 命令需要询问时为 `None`。
    pub(super) auto_approve_commands: Option<Vec<String>>,
    /// 命令是否在与本机隔离的环境（如容器）中运行。
    pub(super) isolated: bool,
    pub(super) cwd: PathBuf,
    pub(super) file: Option<PathBuf>,
    /// 会话文件中已有对话时，列表里显示的该对话信息。
    pub(super) resumed: Option<ListedTranscript>,
}

impl About {
    /// `agent` 的 `session` 的运行环境，在首次运行前读取；`file` 是会话的文件，内存中的会话为
    /// `None`。
    pub(super) fn of(agent: &ConfiguredAgent, session: &Session, file: Option<PathBuf>) -> Result<Self> {
        Ok(Self {
            agent: agent.name().to_string(),
            tools: session.tool_names().to_vec(),
            auto_approve_commands: agent.auto_approve_commands().map(<[String]>::to_vec),
            isolated: agent.isolates_commands(),
            cwd: session.cwd().to_path_buf(),
            file,
            resumed: session.with_transcript(|transcript| {
                (!transcript.entries().is_empty()).then(|| ListedTranscript::of(transcript))
            })?,
        })
    }
}

fn session_text(about: &About) -> String {
    about
        .file
        .as_deref()
        .map_or_else(|| "memory".to_string(), |path| path.display().to_string())
}

/// `prefix` 之后的 `model= · agent= · session= · cwd=`，用于启动横幅与 `/status`。
fn about_line(prefix: &str, model: &str, about: &About) -> String {
    format!(
        "{prefix} model={} · agent={} · session={} · cwd={}",
        visible(model),
        visible(&about.agent),
        visible(&session_text(about)),
        visible(&about.cwd.display().to_string())
    )
}

/// 会话文件中已有之前的对话时，其中有多少内容。
fn resumed_line(about: &About) -> Option<String> {
    let resumed = about.resumed.as_ref()?;
    let when = local_time(resumed.last_activity_ms)
        .map(|time| format!("; last activity {time}"))
        .unwrap_or_default();
    Some(format!(
        "[chat] resumed {} message(s) from the session file{when}",
        resumed.message_count
    ))
}

/// 对话的运行环境，启动时显示一次。
pub(super) fn banner(output: &Output, model: &str, about: &About) {
    output.line(Tone::Dim, &about_line("[chat]", model, about));
    if let Some(line) = resumed_line(about) {
        output.line(Tone::Dim, &line);
    }
    output.line(
        Tone::Dim,
        &format!(
            "[chat] tools={}{} · /help for commands",
            visible(&about.tools.join(",")),
            commands_part(about)
        ),
    );
}

/// 启动横幅中的 ` · <which bash commands ask> · <where commands run>`，在对话有 bash 时显示；
/// 否则为空。
fn commands_part(about: &About) -> String {
    if !about.tools.iter().any(|tool| tool == BASH) {
        return String::new();
    }
    let asks = match &about.auto_approve_commands {
        Some(prefixes) if prefixes.is_empty() => "every bash command asks first".to_string(),
        Some(prefixes) => format!("bash asks first, except {}", visible(&prefixes.join(", "))),
        None => "bash runs without asking".to_string(),
    };
    let place = if about.isolated {
        "commands run isolated from this machine"
    } else {
        "commands run with this process's permissions"
    };
    format!(" · {asks} · {place}")
}

pub(super) fn status(output: &Output, model: &str, about: &About) {
    output.line(Tone::Dim, &about_line("[status]", model, about));
    let totals = output.totals();
    output.line(
        Tone::Dim,
        &format!(
            "[status] this conversation: {} turn(s) · {} request(s) · {} in · {} out · {} cached{}",
            totals.turns,
            totals.requests,
            totals.input_tokens,
            totals.output_tokens,
            totals.cached_tokens,
            totals.total_cost.map(output::cost_part).unwrap_or_default()
        ),
    );
}

pub(super) fn help(output: &Output) {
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

    fn about(tools: &[&str], auto_approve_commands: Option<Vec<String>>, isolated: bool) -> About {
        About {
            agent: "assistant".into(),
            tools: tools.iter().map(ToString::to_string).collect(),
            auto_approve_commands,
            isolated,
            cwd: PathBuf::from("/work"),
            file: None,
            resumed: None,
        }
    }

    #[test]
    fn the_banner_says_which_commands_ask_and_where_they_run() {
        let asking = Some(vec!["grep".into(), "head".into()]);
        assert_eq!(
            commands_part(&about(&["bash"], asking, false)),
            " · bash asks first, except grep, head · commands run with this process's permissions"
        );
        assert_eq!(
            commands_part(&about(&["read_file", "bash"], None, true)),
            " · bash runs without asking · commands run isolated from this machine"
        );
        // 没有 bash 时不运行任何命令。
        assert_eq!(commands_part(&about(&["read_file"], Some(Vec::new()), false)), "");
    }
}
