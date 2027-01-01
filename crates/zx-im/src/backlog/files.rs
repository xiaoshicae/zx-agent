//! 程序 `zx-im` 的 backlog（[`BacklogFiles`]）：每个待处理的事件一个文件，
//! 每个最近处理过的事件一个空文件。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use zx_util::fs::create_private_dir;
use zx_util::sync::lock;
use zx_util::time::now_ms;

use super::{Backlog, EventKey, HANDLED_FOR, Kept};
use crate::files::{RECORD, blocking, create_private_file, read_record, record_name, record_paths, write_record};

/// 除了服务启动时，每隔多久删除一次处理时间早于那个时长的标记：标记多留一会儿，
/// 只是让它的事件被多认一会儿。
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
/// 标记的扩展名：标记是一个空文件，表示它的事件已处理。
const MARK: &str = "handled";
/// [`blocking`] 在报错里的称呼。
const FILES: &str = "backlog files";

/// 存在目录里的 [`Backlog`]：`pending/` 里每个待处理的事件一个 JSON 文件，
/// 与状态文件一样先以临时名写入再改名；`handled/` 里每个在最近 24 小时内处理过的事件一个空文件。
/// 两者都命名为 `<platform>.<chat>.<event>`，每部分都经过编码，使任何 ID 都不能指向别的文件。在
/// Unix 上只有所有者能读，与会话文件一样。
///
/// 完成一个事件就是把它的记录改名成标记，再清空：改名只有一步，所以无论进程何时结束，
/// 事件要么仍待处理，要么已处理。
pub(crate) struct BacklogFiles {
    pending: PathBuf,
    handled: PathBuf,
    /// 最后存入的事件的序号：下一条的序号更大。[`pending`](Backlog::pending)
    /// 会把它提高到之前的进程存入的事件之后。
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

    fn record_path(&self, key: &EventKey) -> PathBuf {
        self.pending.join(format!("{}.{RECORD}", name(key)))
    }

    /// 现在存入的事件的序号：以毫秒计的当前时间，但若时钟没走或倒退了，仍要大于最后存入的事件。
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

fn name(key: &EventKey) -> String {
    record_name(&key.platform, &key.chat, &key.event)
}

fn mark_path(handled: &Path, key: &EventKey) -> PathBuf {
    handled.join(format!("{}.{MARK}", name(key)))
}

#[async_trait]
impl Backlog for BacklogFiles {
    async fn keep(&self, key: &EventKey, record: &str) -> Result<Kept, String> {
        let path = self.record_path(key);
        let mark = mark_path(&self.handled, key);
        let stored = Stored {
            key: key.clone(),
            order: self.next_order(),
            record: record.to_string(),
        };
        blocking(FILES, move || {
            // 标记后看：同时完成这个事件的调用把记录改名成标记，反过来看可能两头都看不到。
            if exists(&path)? || exists(&mark)? {
                return Ok(Kept::Again);
            }
            write_record(&path, &stored)?;
            Ok(Kept::New)
        })
        .await
    }

    async fn amend(&self, key: &EventKey, record: &str) -> Result<(), String> {
        let path = self.record_path(key);
        let record = record.to_string();
        blocking(FILES, move || {
            if !exists(&path)? {
                return Ok(());
            }
            let stored: Stored = read_record(&path, "backlog")?;
            write_record(&path, &Stored { record, ..stored })
        })
        .await
    }

    async fn complete(&self, key: &EventKey) -> Result<(), String> {
        let path = self.record_path(key);
        let handled = self.handled.clone();
        let mark = mark_path(&handled, key);
        let prune = self.prune_due();
        blocking(FILES, move || {
            mark_handled(&path, &mark)?;
            if prune {
                prune_marks(&handled);
            }
            Ok(())
        })
        .await
    }

    async fn pending(&self) -> Result<Vec<Result<(EventKey, String), String>>, String> {
        let (pending, handled) = (self.pending.clone(), self.handled.clone());
        let (kept, unreadable) = blocking(FILES, move || {
            prune_marks(&handled);
            read_pending(&pending)
        })
        .await?;
        *lock(&self.pruned) = Instant::now();
        if let Some(latest) = kept.iter().map(|stored| stored.order).max() {
            let mut last = lock(&self.last);
            *last = (*last).max(latest);
        }
        let kept = kept.into_iter().map(|stored| Ok((stored.key, stored.record)));
        Ok(kept.chain(unreadable.into_iter().map(Err)).collect())
    }
}

/// `path` 是否存在；无法判断时报错。
fn exists(path: &Path) -> Result<bool, String> {
    path.try_exists()
        .map_err(|error| format!("cannot look for {}: {error}", path.display()))
}

/// 把待处理事件的 `record` 变成它已处理的标记 `mark`：改名，再清空内容。没有记录的事件只留下标记。
fn mark_handled(record: &Path, mark: &Path) -> Result<(), String> {
    match std::fs::rename(record, mark) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => create_private_file(mark).map(drop),
    }
    .map_err(|error| format!("cannot write {}: {error}", mark.display()))
}

/// 按写入时间删除 `handled` 中早于 [`HANDLED_FOR`] 的标记。此刻无法读取或删除的标记先留着，
/// 以后再清理：它只是让它的事件被多认一会儿。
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

/// `pending` 中的记录，按存入顺序排列，以及读不出的各条的错误。
fn read_pending(pending: &Path) -> Result<(Vec<Stored>, Vec<String>), String> {
    let (mut kept, mut unreadable) = (Vec::<Stored>::new(), Vec::new());
    for path in record_paths(pending)? {
        match read_record(&path, "backlog") {
            Ok(stored) => kept.push(stored),
            Err(error) => unreadable.push(error),
        }
    }
    kept.sort_by_key(|stored| stored.order);
    Ok((kept, unreadable))
}

/// 一个待处理事件的存储形式。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stored {
    #[serde(flatten)]
    key: EventKey,
    /// 排在序号更小的每个事件之后。
    order: u64,
    /// 服务为这个事件保存的内容。
    record: String,
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;
    use crate::test_support::{event_key as key, names};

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
            [Ok((key("m2"), "two".to_string())), Ok((key("m3"), "three".to_string()))]
        );
        // 现在存入的排在之前的进程存入的之后。
        restarted.keep(&key("m0"), "zero").await.unwrap();
        let order: Vec<String> = restarted
            .pending()
            .await
            .unwrap()
            .into_iter()
            .map(|kept| kept.unwrap().0.event)
            .collect();
        assert_eq!(order, ["m2", "m3", "m0"]);
    }

    #[tokio::test]
    async fn an_amended_record_keeps_its_place_and_a_handled_one_stays_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        for event in ["m1", "m2"] {
            backlog.keep(&key(event), "before").await.unwrap();
        }

        backlog.amend(&key("m1"), "after").await.unwrap();
        backlog.complete(&key("m2")).await.unwrap();
        backlog.amend(&key("m2"), "after").await.unwrap();
        backlog.keep(&key("m3"), "last").await.unwrap();

        let restarted = BacklogFiles::open(dir.path()).unwrap();
        assert_eq!(
            restarted.pending().await.unwrap(),
            [
                Ok((key("m1"), "after".to_string())),
                Ok((key("m3"), "last".to_string()))
            ]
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
    async fn a_message_whose_mark_is_not_emptied_yet_is_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        // 进程在改名与清空之间结束了。
        let mark = mark_path(&dir.path().join("handled"), &key("m1"));
        std::fs::rename(backlog.record_path(&key("m1")), mark).unwrap();

        let restarted = BacklogFiles::open(dir.path()).unwrap();
        assert!(restarted.pending().await.unwrap().is_empty());
        assert_eq!(restarted.keep(&key("m1"), "one").await, Ok(Kept::Again));
    }

    #[tokio::test]
    async fn the_mark_of_a_handled_message_keeps_nothing_that_was_said() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        backlog.complete(&key("m1")).await.unwrap();

        let mark = mark_path(&dir.path().join("handled"), &key("m1"));
        assert_eq!(std::fs::read_to_string(mark).unwrap(), "");
    }

    #[tokio::test]
    async fn a_message_whose_record_cannot_be_moved_is_not_handled() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        // 一个文件占了目录的位置：改名失败，却不是因为没有这条记录。
        std::fs::remove_dir(dir.path().join("pending")).unwrap();
        std::fs::write(dir.path().join("pending"), "").unwrap();

        let error = backlog.complete(&key("m1")).await.unwrap_err();
        assert!(error.contains("slack.C1.m1.handled"), "{error}");
        assert!(names(&dir.path().join("handled")).is_empty());
    }

    #[tokio::test]
    async fn a_record_of_an_earlier_version_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        let record = r#"{"platform":"slack","chat":"C1","message":"m1","order":7,"record":"one"}"#;
        std::fs::write(backlog.record_path(&key("m1")), record).unwrap();

        assert_eq!(backlog.pending().await.unwrap(), [Ok((key("m1"), "one".to_string()))]);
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
    async fn a_broken_record_does_not_hide_the_others() {
        let dir = tempfile::tempdir().unwrap();
        let backlog = BacklogFiles::open(dir.path()).unwrap();
        backlog.keep(&key("m1"), "one").await.unwrap();
        let broken = dir.path().join("pending/slack.C1.m0.json");
        std::fs::write(&broken, "{\"platform\":").unwrap();

        let pending = backlog.pending().await.unwrap();

        let [Ok(read), Err(error)] = &pending[..] else {
            panic!("expected a message and an error, got {pending:?}")
        };
        assert_eq!(*read, (key("m1"), "one".to_string()));
        assert!(error.contains("slack.C1.m0.json is not a backlog record"), "{error}");
        // 留给运维人员查看。
        assert!(broken.is_file());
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
