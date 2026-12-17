//! `zx-agent sessions`：为一个工作目录保存的会话（chat 与 acp 的），每个一行，最近的在前。

use anyhow::Result;
use zx_agent::transcript::{ListedTranscript, TranscriptList};
use zx_app::{SessionPlace, resolve_cwd};
use zx_util::stdio::{eprint_line, print_line};

use crate::cli::SessionsArgs;
use crate::process::EXIT_COMPLETED;
use crate::render::{local_time, preview_text, visible};

/// 列表里显示的会话 ID 字符数；足以区分各个会话，也是 `--resume` 接受的前缀长度。
const SHORT_ID_CHARS: usize = 8;

/// 在 stdout 上列出在当前工作目录开始的会话，最新的在前；它们所在的目录以及其中无法读取的文件输出到
/// stderr。
pub(crate) async fn run(args: SessionsArgs) -> Result<u8> {
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let place = SessionPlace::home()?;
    let list = place.started_in(&cwd).await?;
    for line in lines(&list) {
        print_line(&line);
    }
    for unreadable in &list.unreadable {
        eprint_line(&format!("[sessions] {}", visible(&unreadable.error)));
    }
    let directory = place.location(&cwd).unwrap_or_default();
    eprint_line(&format!(
        "[sessions] {} session(s) in {}",
        list.transcripts.len(),
        visible(&directory.display().to_string())
    ));
    Ok(EXIT_COMPLETED)
}

/// 每个会话一行：短 ID、本地时间的最后活动时间、消息数，
/// 以及会话的名字（没有名字时为第一条提示词）。
fn lines(list: &TranscriptList) -> Vec<String> {
    list.transcripts
        .iter()
        .map(|session| {
            format!(
                "{}  {}  {:>3} message(s)  {}",
                short_id(&session.id),
                local_time(session.last_activity_ms).unwrap_or_else(|| "-".to_string()),
                session.message_count,
                preview(session)
            )
        })
        .collect()
}

/// 会话 ID 的前 [`SHORT_ID_CHARS`] 个字符，即列表里显示的形式。
fn short_id(id: &str) -> String {
    id.chars().take(SHORT_ID_CHARS).collect()
}

fn preview(session: &ListedTranscript) -> String {
    match session.title() {
        Some(title) => preview_text(title),
        None => "(no prompt)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use zx_agent::transcript::TranscriptName;

    use super::*;
    use crate::test_support;

    #[test]
    fn a_preview_shows_the_first_line_and_marks_what_it_leaves_out() {
        let session = |prompt: Option<&str>| ListedTranscript {
            first_prompt: prompt.map(str::to_string),
            ..test_support::session("")
        };
        assert_eq!(preview(&session(Some("fix the build"))), "fix the build");
        assert_eq!(preview(&session(Some("\nfirst\nsecond"))), "first…");
        assert_eq!(
            preview(&session(Some(&"界".repeat(61)))),
            format!("{}…", "界".repeat(60))
        );
        assert_eq!(preview(&session(None)), "(no prompt)");
        let named = ListedTranscript {
            name: TranscriptName::new(&"名".repeat(61)),
            ..session(Some("fix the build"))
        };
        assert_eq!(preview(&named), format!("{}…", "名".repeat(60)));
    }
}
