//! chat 把对话保存在哪里，以及先打开哪个会话。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zx_app::{SessionPlace, resolve_cwd};
use zx_core::transcript::{ListedTranscript, TranscriptList};

use super::output::Output;
use super::term::Tone;
use crate::render::visible;
use crate::session_file;

/// 对话保存在哪里。
pub(super) struct Storage {
    /// 第一个对话保存在哪里：`--no-session` 时在内存中，有 `--session` 时在它指明的文件中，
    /// 否则在主目录下的会话文件中。
    pub(super) place: SessionPlace,
    /// `--session` 的文件：/new 在它旁边为下一个对话创建文件。
    original: Option<PathBuf>,
}

impl Storage {
    /// 下一个对话与第一个不在同一处保存时，/new 把它保存在哪里：`--session`
    /// 的文件旁边的一个新文件。
    pub(super) fn beside(&self) -> Option<SessionPlace> {
        self.original
            .as_deref()
            .map(|original| SessionPlace::file(&new_file(original)))
    }
}

/// 命令行决定的对话保存位置，以及先继续其中哪个会话，按 ID；没有时新建一个。`cwd` 是命令行的工作目录。
/// 解析器拒绝 `--no-session`、`--session` 与 `--resume` 中的任何两个同时出现。
///
/// - `no_session`：在内存中；
/// - `session`：在这个文件中，继续其中的会话，或新建这个文件；
/// - 否则在主目录的会话文件中：`resume` 继续在 `cwd` 中启动的会话，ID 以给出的值开头的那个，没有值时是
///   最近的那个。
pub(super) async fn opening(
    no_session: bool,
    session: Option<PathBuf>,
    resume: Option<Option<String>>,
    cwd: Option<&Path>,
    output: &mut Output,
) -> Result<(Storage, Option<String>)> {
    if no_session {
        let place = SessionPlace::memory();
        return Ok((Storage { place, original: None }, None));
    }
    if let Some(path) = session {
        let (place, held) = session_file::open(&path, cwd).await?;
        return Ok((
            Storage {
                place,
                original: Some(path),
            },
            held,
        ));
    }
    let place = SessionPlace::home()?;
    let first = match resume {
        Some(prefix) => resume_target(&place, cwd, prefix.as_deref(), output).await?,
        None => None,
    };
    Ok((Storage { place, original: None }, first))
}

/// `--resume` 在本工作目录中启动的会话里打开的那个，按 ID：ID 以 `prefix` 开头的，或最近的那个；
/// 一个会话也没有时说明会新建一个。读不出的会话不在选择之列，有这样的会话时说明：最近的那个可能正在其中。
async fn resume_target(
    place: &SessionPlace,
    cwd: Option<&Path>,
    prefix: Option<&str>,
    output: &mut Output,
) -> Result<Option<String>> {
    let cwd = resolve_cwd(cwd)?;
    let list = place.started_in(&cwd).await?;
    if !list.unreadable.is_empty() {
        output.line(
            Tone::Warn,
            &format!(
                "[chat] --resume passes over {} session(s) that cannot be read; `zx-agent sessions` says why",
                list.unreadable.len()
            ),
        );
    }
    let directory = place.location(&cwd).unwrap_or_default();
    let session = match prefix {
        Some(prefix) => Some(
            session_with_id_prefix(&list, prefix)
                .with_context(|| format!("--resume: no single session to resume in {}", directory.display()))?,
        ),
        None => list.transcripts.first(),
    };
    if session.is_none() {
        output.line(
            Tone::Dim,
            &format!(
                "[chat] no earlier session of this directory in {}; starting a new one",
                visible(&directory.display().to_string())
            ),
        );
    }
    Ok(session.map(|session| session.id.clone()))
}

/// `list` 中 ID 以 `prefix` 开头的唯一会话。没有匹配、匹配多个或 `prefix` 为空时失败。
fn session_with_id_prefix<'a>(list: &'a TranscriptList, prefix: &str) -> Result<&'a ListedTranscript> {
    if prefix.is_empty() {
        bail!("an empty session ID matches every session");
    }
    let mut matches = list.transcripts.iter().filter(|session| session.id.starts_with(prefix));
    match (matches.next(), matches.next()) {
        (Some(session), None) => Ok(session),
        (None, _) => bail!("no session ID starts with {prefix}"),
        (Some(_), Some(_)) => bail!("more than one session ID starts with {prefix}; give more of the ID"),
    }
}

/// 用于带 `--session` 时的 /new：原文件旁边的一个新文件。
fn new_file(original: &Path) -> PathBuf {
    let mut name = original
        .file_stem()
        .unwrap_or_else(|| OsStr::new("session"))
        .to_os_string();
    name.push(format!(".{}.jsonl", uuid::Uuid::new_v4()));
    original.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    fn session(id: &str, last_activity_ms: u64) -> ListedTranscript {
        ListedTranscript {
            cwd: "/w".into(),
            last_activity_ms,
            ..test_support::session(id)
        }
    }

    #[test]
    fn resuming_by_id_needs_a_prefix_that_matches_exactly_one_session() {
        let list = TranscriptList {
            transcripts: vec![session("abc1", 2), session("abd2", 1)],
            unreadable: vec![],
        };
        assert_eq!(session_with_id_prefix(&list, "abc").unwrap().id, "abc1");
        assert!(
            session_with_id_prefix(&list, "ab")
                .unwrap_err()
                .to_string()
                .contains("more than one")
        );
        assert!(
            session_with_id_prefix(&list, "x")
                .unwrap_err()
                .to_string()
                .contains("no session ID starts with x")
        );
        assert!(session_with_id_prefix(&list, "").is_err());
    }
}
