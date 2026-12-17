//! `--session`：保存一个会话的文件。run 与 chat 在该会话开始时的目录里继续文件中的会话；
//! 文件尚不存在时，在其中开始一个新会话。

use std::path::Path;

use anyhow::{Result, bail};
use zx_agent::transcript::{ListedTranscript, TranscriptQuery};
use zx_app::{SessionPlace, resolve_cwd};

/// 打开文件 `path`：返回它保存会话的位置（[`SessionPlace::file`]），以及文件里已有会话的
/// ID（随后继续该会话）；文件尚不存在时为 `None`。
///
/// 文件不能作为会话读取时失败；`cwd`（`--cwd` 给出的目录）不是该会话工作的目录时也失败。
pub(crate) async fn open(path: &Path, cwd: Option<&Path>) -> Result<(SessionPlace, Option<String>)> {
    let place = SessionPlace::file(path);
    let Some(held) = held_session(&place).await? else {
        return Ok((place, None));
    };
    check_session_cwd(cwd, &held.cwd)?;
    Ok((place, Some(held.id)))
}

/// 文件 `place` 中保存的会话；文件尚不存在时为 `None`。文件不能作为会话读取时报错。
async fn held_session(place: &SessionPlace) -> Result<Option<ListedTranscript>> {
    let list = place.store().list(&TranscriptQuery::default()).await?;
    if let Some(unreadable) = list.unreadable.first() {
        bail!("{}", unreadable.error);
    }
    Ok(list.transcripts.into_iter().next())
}

/// `--cwd` 给出的目录 `explicit` 不是 `session_cwd`（要继续的会话工作的目录）时拒绝：
/// 会话在它开始时的目录里继续，`--cwd` 是新会话工作的目录。没有 `--cwd` 时不做检查；
/// 有时在子命令启动时同步读两次元数据。
fn check_session_cwd(explicit: Option<&Path>, session_cwd: &str) -> Result<()> {
    let Some(explicit) = explicit else {
        return Ok(());
    };
    let asked = resolve_cwd(Some(explicit))?;
    // 记录的目录已不存在时，也不是所要求的目录；打开会话时会报告它已不存在。
    let same = Path::new(session_cwd)
        .canonicalize()
        .is_ok_and(|recorded| recorded == asked);
    anyhow::ensure!(
        same,
        "--cwd {} is not where the session works: it started in {session_cwd} and goes on there; leave out --cwd to continue it",
        asked.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use zx_agent::ai::Message;
    use zx_agent::transcript::{Transcript, TranscriptHeader};

    use super::*;

    #[tokio::test]
    async fn a_file_holds_its_session_once_it_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        let place = SessionPlace::file(&path);
        assert_eq!(held_session(&place).await.unwrap(), None);
        assert_eq!(open(&path, None).await.unwrap().1, None);

        let header = TranscriptHeader::new(Path::new("/w"));
        let mut transcript = Transcript::create(place.store(), header.clone()).await.unwrap();
        transcript.append_message(Message::user("q")).await.unwrap();
        drop(transcript);

        let held = held_session(&place).await.unwrap().unwrap();
        assert_eq!(
            (held.id.as_str(), held.cwd.as_str(), held.message_count),
            (header.id.as_str(), "/w", 1)
        );
        assert_eq!(open(&path, None).await.unwrap().1, Some(header.id));
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_session_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.jsonl");
        std::fs::write(&path, "not json\n").unwrap();

        let error = open(&path, None).await.err().unwrap();

        let text = format!("{error:#}");
        assert!(
            text.contains("invalid session header") && text.contains("run.jsonl"),
            "{text}"
        );
    }
}
