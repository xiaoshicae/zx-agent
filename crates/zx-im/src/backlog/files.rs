//! 程序 `zx-im` 的 backlog（[`BacklogFiles`]）：每条待处理消息一个文件，
//! 每条最近处理过的消息一个空文件。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zx_util::fs::create_private_dir;
use zx_util::sync::lock;
use zx_util::time::now_ms;

use super::{Backlog, HANDLED_FOR, Kept, MessageKey};
use crate::files::{
    RECORD, blocking, create_private_file, read_record, record_paths, remove_record, segment, write_record,
};
use crate::{ChatId, MessageId};

/// 除了服务启动时，每隔多久删除一次处理时间早于那个时长的标记：标记多留一会儿，
/// 只是让它的消息被多认一会儿。
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
/// 标记的扩展名：标记是一个空文件，表示它的消息已处理。
const MARK: &str = "handled";
/// [`blocking`] 在报错里的称呼。
const FILES: &str = "backlog files";

/// 存在目录里的 [`Backlog`]：`pending/` 里每条待处理消息一个 JSON 文件，
/// 与状态文件一样先以临时名写入再改名；`handled/` 里每条在最近 24 小时内处理过的消息一个空文件。
/// 两者都命名为 `<platform>.<chat>.<message>`，每部分都经过编码，使任何 ID 都不能指向别的文件。在
/// Unix 上只有所有者能读，与会话文件一样。
///
/// 完成一条消息时先标记它已处理，再删除它的记录：进程在两步之间结束会留下两者，
/// 下次启动时视为已处理。
pub(crate) struct BacklogFiles {
    pending: PathBuf,
    handled: PathBuf,
    /// 最后存入的消息的序号：下一条的序号更大。[`pending`](Backlog::pending)
    /// 会把它提高到之前的进程存入的消息之后。
    last: Mutex<u64>,
    /// 上次清理标记的时间。
    pruned: Mutex<Instant>,
}

impl BacklogFiles {
    /// `dir` 中的 backlog，缺少两个目录时创建它们，只有本用户能读。无法创建时失败。
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        let pending = dir.join("pending");
        let handled = dir.join("handled");
        create_private_dir(&pending)?;
        create_private_dir(&handled)?;
        Ok(Self {
            pending,
            handled,
            last: Mutex::new(0),
            pruned: Mutex::new(Instant::now()),
        })
    }

    fn record_path(&self, key: &MessageKey) -> PathBuf {
        self.pending.join(format!("{}.{RECORD}", name(key)))
    }

    /// 现在存入的消息的序号：以毫秒计的当前时间，但若时钟没走或倒退了，仍要大于最后存入的消息。
    fn next_order(&self) -> u64 {
        let mut last = lock(&self.last);
        *last = now_ms().max(last.saturating_add(1));
        *last
    }

    /// 是否到了清理标记的时候；若是，就算作此刻已清理。
    fn prune_due(&self) -> bool {
        let mut pruned = lock(&self.pruned);
        if pruned.elapsed() < PRUNE_EVERY {
            return false;
        }
        *pruned = Instant::now();
        true
    }
}

/// `<platform>.<chat>.<message>`，每部分都经过编码（[`segment`]），因此不含 `.`。
fn name(key: &MessageKey) -> String {
    format!(
        "{}.{}.{}",
        segment(&key.platform),
        segment(&key.chat.0),
        segment(&key.message.0)
    )
}

fn mark_path(handled: &Path, key: &MessageKey) -> PathBuf {
    handled.join(format!("{}.{MARK}", name(key)))
}

#[async_trait]
impl Backlog for BacklogFiles {
    async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String> {
        let path = self.record_path(key);
        let mark = mark_path(&self.handled, key);
        let stored = Stored {
            platform: key.platform.clone(),
            chat: key.chat.0.clone(),
            message: key.message.0.clone(),
            order: self.next_order(),
            record: record.to_string(),
        };
        blocking(FILES, move || {
            if exists(&path)? || exists(&mark)? {
                return Ok(Kept::Again);
            }
            write_record(&path, &stored)?;
            Ok(Kept::New)
        })
        .await
    }

    async fn complete(&self, key: &MessageKey) -> Result<(), String> {
        let path = self.record_path(key);
        let handled = self.handled.clone();
        let mark = mark_path(&handled, key);
        let prune = self.prune_due();
        blocking(FILES, move || {
            write_mark(&mark)?;
            remove_record(&path)?;
            if prune {
                prune_marks(&handled);
            }
            Ok(())
        })
        .await
    }

    async fn pending(&self) -> Result<Vec<(MessageKey, String)>, String> {
        let (pending, handled) = (self.pending.clone(), self.handled.clone());
        let kept = blocking(FILES, move || {
            // 先读：进程在 `complete` 的两步之间结束时会在标记旁留下记录，无论它多旧，
            // 都凭标记认作已处理。
            let kept = read_pending(&pending, &handled)?;
            prune_marks(&handled);
            Ok(kept)
        })
        .await?;
        *lock(&self.pruned) = Instant::now();
        if let Some(latest) = kept.iter().map(|stored| stored.order).max() {
            let mut last = lock(&self.last);
            *last = (*last).max(latest);
        }
        Ok(kept.into_iter().map(Stored::into_parts).collect())
    }
}

/// `path` 是否存在；无法判断时报错。
fn exists(path: &Path) -> Result<bool, String> {
    path.try_exists()
        .map_err(|error| format!("cannot look for {}: {error}", path.display()))
}

/// 在 `path` 写一个只有所有者能读的空文件，标记消息已处理。
fn write_mark(path: &Path) -> Result<(), String> {
    create_private_file(path)
        .map(drop)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

/// 按写入时间删除 `handled` 中早于 [`HANDLED_FOR`] 的标记。此刻无法读取或删除的标记先留着，
/// 以后再清理：它只是让它的消息被多认一会儿。
fn prune_marks(handled: &Path) {
    let Ok(entries) = std::fs::read_dir(handled) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|written| now.duration_since(written).is_ok_and(|age| age > HANDLED_FOR));
        if expired {
            std::fs::remove_file(entry.path()).ok();
        }
    }
}

/// `pending` 中的记录，按存入顺序排列。若某条记录的消息在 `handled` 中已标记处理，
/// 说明有进程完成它时还没来得及删除记录：现在删除。
fn read_pending(pending: &Path, handled: &Path) -> Result<Vec<Stored>, String> {
    let mut kept = Vec::new();
    for path in record_paths(pending)? {
        let stored: Stored = read_record(&path, "backlog")?;
        if exists(&mark_path(handled, &stored.key()))? {
            remove_record(&path)?;
            continue;
        }
        kept.push(stored);
    }
    kept.sort_by_key(|stored| stored.order);
    Ok(kept)
}

/// 一条待处理消息的存储形式。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Stored {
    platform: String,
    chat: String,
    message: String,
    /// 排在序号更小的每条消息之后。
    order: u64,
    /// 服务为这条消息保存的内容。
    record: String,
}

impl Stored {
    fn key(&self) -> MessageKey {
        MessageKey {
            platform: self.platform.clone(),
            chat: ChatId(self.chat.clone()),
            message: MessageId(self.message.clone()),
        }
    }

    fn into_parts(self) -> (MessageKey, String) {
        let key = self.key();
        (key, self.record)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::test_support::{message_key as key, names};

    #[tokio::test]
    async fn what_is_pending_comes_back_after_a_restart_in_the_order_kept() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        for (message, record) in [("m2", "two"), ("m1", "one"), ("m3", "three")] {
            assert_eq!(backlog.keep(&key(message), record).await, Ok(Kept::New));
        }
        backlog.complete(&key("m1")).await.unwrap();

        let restarted = BacklogFiles::open(dir.path()).unwrap();
        let pending = restarted.pending().await.unwrap();
        assert_eq!(
            pending,
            [(key("m2"), "two".to_string()), (key("m3"), "three".to_string())]
        );
        // 现在存入的排在之前的进程存入的之后。
        restarted.keep(&key("m0"), "zero").await.unwrap();
        let order: Vec<MessageId> = restarted
            .pending()
            .await
            .unwrap()
            .into_iter()
            .map(|(key, _)| key.message)
            .collect();
        assert_eq!(
            order,
            [MessageId("m2".into()), MessageId("m3".into()), MessageId("m0".into())]
        );
    }

    #[tokio::test]
    async fn a_message_is_kept_once_and_known_for_a_day_after_it_is_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        assert_eq!(backlog.keep(&key("1.5"), "a").await, Ok(Kept::New));
        assert_eq!(backlog.keep(&key("1.5"), "a").await, Ok(Kept::Again));
        backlog.complete(&key("1.5")).await.unwrap();
        assert!(names(&dir.path().join("pending")).is_empty());
        assert_eq!(names(&dir.path().join("handled")), ["slack.C1.1%2E5.handled"]);
        assert_eq!(backlog.keep(&key("1.5"), "a").await, Ok(Kept::Again));
        // 再次完成不改变任何东西。
        backlog.complete(&key("1.5")).await.unwrap();

        // 一天之后，下次启动会忘掉它。
        let mark = File::options()
            .write(true)
            .open(dir.path().join("handled/slack.C1.1%2E5.handled"))
            .unwrap();
        mark.set_modified(SystemTime::now() - HANDLED_FOR - Duration::from_secs(60))
            .unwrap();
        let restarted = BacklogFiles::open(dir.path()).unwrap();
        assert!(restarted.pending().await.unwrap().is_empty());
        assert!(names(&dir.path().join("handled")).is_empty());
        assert_eq!(restarted.keep(&key("1.5"), "a").await, Ok(Kept::New));
    }

    #[tokio::test]
    async fn a_message_marked_handled_but_still_recorded_is_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        // 进程在标记消息与删除其记录之间结束了。
        write_mark(&mark_path(&dir.path().join("handled"), &key("m1"))).unwrap();

        let restarted = BacklogFiles::open(dir.path()).unwrap();
        assert!(restarted.pending().await.unwrap().is_empty());
        assert!(names(&dir.path().join("pending")).is_empty());
        assert_eq!(restarted.keep(&key("m1"), "one").await, Ok(Kept::Again));
    }

    #[tokio::test]
    async fn a_message_marked_handled_a_day_ago_but_still_recorded_is_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        // 进程在标记消息与删除其记录之间结束了，下次启动在一天多以后。
        let mark = mark_path(&dir.path().join("handled"), &key("m1"));
        write_mark(&mark).unwrap();
        let marked = SystemTime::now() - HANDLED_FOR - Duration::from_secs(60);
        File::options()
            .write(true)
            .open(&mark)
            .unwrap()
            .set_modified(marked)
            .unwrap();

        let restarted = BacklogFiles::open(dir.path()).unwrap();
        assert!(restarted.pending().await.unwrap().is_empty());
        assert!(names(&dir.path().join("pending")).is_empty());
    }

    #[tokio::test]
    async fn a_write_cut_short_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        let pending = dir.path().join("pending");
        std::fs::write(pending.join("slack.C1.m1.partial"), "{\"platform\":").unwrap();
        assert!(backlog.pending().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_broken_record_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        let pending = dir.path().join("pending");
        std::fs::write(pending.join("slack.C1.m2.json"), "{\"platform\":").unwrap();
        let error = backlog.pending().await.unwrap_err();
        assert!(error.contains("slack.C1.m2.json is not a backlog record"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_owner_may_read_a_record_or_a_mark() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        backlog.keep(&key("m2"), "two").await.unwrap();
        backlog.complete(&key("m2")).await.unwrap();
        for path in ["pending/slack.C1.m1.json", "handled/slack.C1.m2.handled"] {
            let mode = std::fs::metadata(dir.path().join(path)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{path}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn only_the_owner_may_list_the_backlog() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        BacklogFiles::open(&dir.path().join(".backlog")).unwrap();
        for path in [".backlog", ".backlog/pending", ".backlog/handled"] {
            let mode = std::fs::metadata(dir.path().join(path)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{path}");
        }
    }

    #[tokio::test]
    async fn a_backlog_whose_directories_are_gone_fails_to_keep() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        std::fs::remove_dir(dir.path().join("pending")).unwrap();
        assert!(
            backlog
                .keep(&key("m1"), "one")
                .await
                .unwrap_err()
                .contains("cannot write")
        );
        assert!(backlog.pending().await.unwrap_err().contains("cannot read"));
    }
}
