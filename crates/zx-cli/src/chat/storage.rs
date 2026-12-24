//! chat 把对话保存在哪里，以及先打开哪个会话。

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use zx_app::{SessionPlace, resolve_cwd};
use zx_core::transcript::{ListedTranscript, TranscriptList};
use zx_util::stdio::eprint_line;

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

/// 对话开始时打开的会话。
pub(super) enum First {
    /// 要继续的会话，按 ID 指定：`--resume` 指明的那个、本目录最近的那个，或 `--session`
    /// 的文件中已有的那个。
    Resume(String),
    /// 新会话。
    Fresh,
    /// 新会话，因为 `--resume` 在本目录中一个会话也没找到；显示的那一行会说明这一点。
    NothingToResume(String),
}

impl First {
    /// 继续之前的会话时要打开的会话。
    pub(super) fn id(&self) -> Option<&str> {
        match self {
            Self::Resume(id) => Some(id),
            Self::Fresh | Self::NothingToResume(_) => None,
        }
    }

    /// 对话构建好后，关于这次选择要显示的一行。
    pub(super) fn notice(&self) -> Option<String> {
        match self {
            Self::NothingToResume(line) => Some(line.clone()),
            Self::Resume(_) | Self::Fresh => None,
        }
    }
}

/// 命令行指定的 chat 对话保存位置：`--no-session`、`--session` 与 `--resume` 互斥。
pub(super) enum Keeping<'a> {
    /// `--no-session`：在内存中。
    Memory,
    /// `--session`：在这个文件中，继续其中的会话。
    File(PathBuf),
    /// 在主目录的会话文件中；给出 `--resume` 时继续它指明的会话。
    Home(Option<Resume<'a>>),
}

impl<'a> Keeping<'a> {
    /// `--no-session`、`--session` 与 `--resume` 决定的对话保存位置。解析器拒绝 `--no-session`
    /// 与另外两个中的任何一个同时出现，也拒绝 `--resume` 与 `--session` 同时出现。
    pub(super) fn of(no_session: bool, session: Option<PathBuf>, resume: Option<&'a Option<String>>) -> Self {
        match (no_session, session) {
            (true, _) => Self::Memory,
            (false, Some(path)) => Self::File(path),
            (false, None) => Self::Home(resume.map(|id| id.as_deref().map_or(Resume::Latest, Resume::Prefix))),
        }
    }
}

/// `--resume` 要继续的会话，从在工作目录中启动的会话里选。
pub(super) enum Resume<'a> {
    /// 最近的那个。
    Latest,
    /// ID 以此开头的那个。
    Prefix(&'a str),
}

/// 对话保存在哪里，以及先打开的会话：按 `keeping` 的指定，在命令行的工作目录 `cwd` 中。
pub(super) async fn opening(keeping: Keeping<'_>, cwd: Option<&Path>) -> Result<(Storage, First)> {
    let (place, original, first) = match keeping {
        Keeping::Memory => (SessionPlace::memory(), None, First::Fresh),
        // `--session` 继续其文件中的会话，或新建这个文件。
        Keeping::File(path) => {
            let (place, held) = session_file::open(&path, cwd).await?;
            (place, Some(path), held.map_or(First::Fresh, First::Resume))
        }
        Keeping::Home(resume) => {
            let place = SessionPlace::home()?;
            let first = match resume {
                Some(resume) => resume_target(&place, cwd, resume).await?,
                None => First::Fresh,
            };
            (place, None, first)
        }
    };
    Ok((Storage { place, original }, first))
}

/// `--resume` 在本工作目录中启动的会话里打开的那个，或没有可恢复会话的原因。读不出的会话不在选择之列，
/// 有这样的会话时说明：最近的那个可能正在其中。
async fn resume_target(place: &SessionPlace, cwd: Option<&Path>, resume: Resume<'_>) -> Result<First> {
    let cwd = resolve_cwd(cwd)?;
    let list = place.started_in(&cwd).await?;
    if !list.unreadable.is_empty() {
        eprint_line(&format!(
            "[chat] --resume passes over {} session(s) that cannot be read; `zx-agent sessions` says why",
            list.unreadable.len()
        ));
    }
    let directory = place.location(&cwd).unwrap_or_default();
    match resume {
        Resume::Prefix(id) => {
            let session = session_with_id_prefix(&list, id)
                .with_context(|| format!("--resume: no single session to resume in {}", directory.display()))?;
            Ok(First::Resume(session.id.clone()))
        }
        Resume::Latest => Ok(match list.transcripts.first() {
            Some(session) => First::Resume(session.id.clone()),
            None => First::NothingToResume(format!(
                "[chat] no earlier session of this directory in {}; starting a new one",
                visible(&directory.display().to_string())
            )),
        }),
    }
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

    #[tokio::test]
    async fn a_conversation_kept_in_memory_continues_nothing() {
        let (storage, first) = opening(Keeping::Memory, None).await.unwrap();
        assert!(!storage.place.is_persistent());
        assert_eq!(first.id(), None);
        assert!(storage.beside().is_none());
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
