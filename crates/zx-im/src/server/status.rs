//! 进行中的运行的状态，保存下来以便下次启动替换崩溃留下的那些。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use zx_util::fs::create_private_dir;

use super::{SessionKey, Shared};
use crate::files::{RECORD, blocking, read_record, record_paths, remove_record, segment, write_record};
use crate::{ChatId, Destination, ImChannel, MessageId, MessageRef, Replacement, ThreadId};

/// [`blocking`] 在其错误中所用的名称。
const FILES: &str = "status files";

/// 在每次运行期间保存其状态消息：即内容为 [`Replies::working`](super::Replies::working) 的那条。
///
/// 服务端在状态发出后保存它，在替换之前一刻删除它：替换为回答、运行的结束方式，
/// 或在回答跟在卡片之后时替换为 [`Replies::answer_below`](super::Replies::answer_below)。
/// 在一个回答之后继续的运行会发一条新状态，同样保存。因此服务端启动时 [`list`](Self::list) 返回的，
/// 就是早先进程因崩溃或被杀掉、没来得及替换而留下的状态；服务端把它们替换为
/// [`Replies::interrupted`](super::Replies::interrupted)。
#[async_trait]
pub trait StatusStore: Send + Sync {
    /// 保存 `status`，它是在 `key` 的一次运行开始时发出的。
    async fn insert(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String>;

    /// 忘掉 `status`。忘掉没有保存的状态也算成功。
    async fn remove(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String>;

    /// 保存的状态。服务端只调用一次，在接收任何内容之前。
    async fn list(&self) -> Result<Vec<(SessionKey, MessageRef)>, String>;
}

/// 在一个目录中每个状态一个 JSON 文件的 [`StatusStore`]。
///
/// 记录先以临时名字写入再改名，这样崩溃永远不会留下半条记录。在 Unix 上只有所有者能读记录，
/// 与会话文件一样。
pub(crate) struct StatusFiles {
    dir: PathBuf,
}

impl StatusFiles {
    /// 把状态存在 `dir` 中，该目录不存放别的东西，缺少时创建，只有本用户能读。无法做到时失败。
    pub(crate) fn open(dir: &Path) -> io::Result<Self> {
        create_private_dir(dir)?;
        Ok(Self { dir: dir.to_path_buf() })
    }

    /// `<platform>.<conversation>.<message>.json`，每部分都经过编码（[`segment`]），因而永远不含
    /// `.`。
    fn path(&self, key: &SessionKey, status: &MessageRef) -> PathBuf {
        self.dir.join(format!(
            "{}.{}.{}.{RECORD}",
            segment(&key.platform),
            segment(&status.at.chat.0),
            segment(&status.id.0)
        ))
    }
}

#[async_trait]
impl StatusStore for StatusFiles {
    async fn insert(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String> {
        let path = self.path(key, status);
        let record = Record::new(key, status);
        blocking(FILES, move || write_record(&path, &record)).await
    }

    async fn remove(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String> {
        let path = self.path(key, status);
        blocking(FILES, move || remove_record(&path)).await
    }

    async fn list(&self) -> Result<Vec<(SessionKey, MessageRef)>, String> {
        let dir = self.dir.clone();
        blocking(FILES, move || read_records(&dir)).await
    }
}

/// `dir` 中的记录，按名字排序。
fn read_records(dir: &Path) -> Result<Vec<(SessionKey, MessageRef)>, String> {
    let paths = record_paths(dir)?;
    let mut kept = Vec::with_capacity(paths.len());
    for path in paths {
        let record: Record = read_record(&path, "status")?;
        kept.push(record.into_parts());
    }
    Ok(kept)
}

/// 保存的一个状态，按存储的形式。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Record {
    platform: String,
    chat: String,
    /// 私聊为 `None`。
    thread: Option<String>,
    status: StoredStatus,
}

/// 按存储形式的状态消息：发在哪里，以及它的 ID。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct StoredStatus {
    chat: String,
    thread: Option<String>,
    id: String,
}

impl Record {
    fn new(key: &SessionKey, status: &MessageRef) -> Self {
        Self {
            platform: key.platform.clone(),
            chat: key.chat.0.clone(),
            thread: key.thread.as_ref().map(|thread| thread.0.clone()),
            status: StoredStatus {
                chat: status.at.chat.0.clone(),
                thread: status.at.thread.as_ref().map(|thread| thread.0.clone()),
                id: status.id.0.clone(),
            },
        }
    }

    fn into_parts(self) -> (SessionKey, MessageRef) {
        let key = SessionKey {
            platform: self.platform,
            chat: ChatId(self.chat),
            thread: self.thread.map(ThreadId),
        };
        let status = MessageRef {
            at: Destination {
                chat: ChatId(self.status.chat),
                thread: self.status.thread.map(ThreadId),
            },
            id: MessageId(self.status.id),
        };
        (key, status)
    }
}

/// 早先进程留下的状态；没有东西保存状态或读不出时为空，后者会报告。
pub(super) async fn left_behind(shared: &Shared) -> Vec<(SessionKey, MessageRef)> {
    let Some(statuses) = shared.statuses() else {
        return Vec::new();
    };
    shared
        .bounded(None, "read the statuses an earlier process left", statuses.list())
        .await
        .unwrap_or_default()
}

/// 把 `left` 中的每个状态替换为 [`Replies::interrupted`]，然后忘掉它。
///
/// 每个只试一次，这样平台不再允许机器人编辑的消息不会在每次启动时都去试。停机时放弃剩下的，
/// 它们仍保存着。
pub(super) async fn replace_left_behind(
    left: Vec<(SessionKey, MessageRef)>,
    channels: Vec<Arc<dyn ImChannel>>,
    shared: Arc<Shared>,
    stop: CancellationToken,
) {
    let text = Replacement::Text(shared.replies.interrupted.clone());
    for (key, status) in left {
        match channels.iter().find(|channel| channel.platform() == key.platform) {
            Some(channel) => {
                let act = format!("replace status {} that an earlier process left", status.id);
                tokio::select! {
                    biased;
                    () = stop.cancelled() => return,
                    _ = shared.bounded(Some(&key), &act, channel.update(&status, &text)) => {}
                }
            }
            None => shared.failed(
                Some(&key),
                format!(
                    "cannot replace status {} that an earlier process left: no channel is named {:?}",
                    status.id, key.platform
                ),
            ),
        }
        shared.forget_status(&key, &status).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::names;

    fn key(platform: &str, chat: &str, thread: &str) -> SessionKey {
        SessionKey {
            platform: platform.into(),
            chat: ChatId(chat.into()),
            thread: Some(ThreadId(thread.into())),
        }
    }

    fn status(key: &SessionKey, id: &str) -> MessageRef {
        MessageRef {
            at: key.destination(),
            id: MessageId(id.into()),
        }
    }

    #[tokio::test]
    async fn a_kept_status_is_listed_until_it_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let key = key("slack", "C1", "1700000000.000100");
        let posted = status(&key, "1700000000.000200");
        store.insert(&key, &posted).await.unwrap();
        assert_eq!(store.list().await.unwrap(), [(key.clone(), posted.clone())]);
        store.remove(&key, &posted).await.unwrap();
        assert!(store.list().await.unwrap().is_empty());
        // 再删除一次不改变任何东西。
        store.remove(&key, &posted).await.unwrap();
        assert!(names(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn a_record_is_one_json_file_named_after_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let key = key("slack", "C1", "1700000000.000100");
        let posted = MessageRef {
            at: Destination {
                chat: ChatId("C1".into()),
                thread: None,
            },
            id: MessageId("1700000000.000200".into()),
        };
        store.insert(&key, &posted).await.unwrap();
        let name = "slack.C1.1700000000%2E000200.json";
        assert_eq!(names(dir.path()), [name]);
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(name)).unwrap()).unwrap();
        assert_eq!(
            record,
            serde_json::json!({
                "platform": "slack",
                "chat": "C1",
                "thread": "1700000000.000100",
                "status": {"chat": "C1", "thread": null, "id": "1700000000.000200"},
            })
        );
        assert_eq!(store.list().await.unwrap(), [(key, posted)]);
    }

    #[tokio::test]
    async fn ids_cannot_leave_the_directory_or_collide() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let odd = key("..", "a/b.c", "t");
        let plain = key("a", "b", "t");
        store.insert(&odd, &status(&odd, "../x")).await.unwrap();
        store.insert(&plain, &status(&plain, "c.x")).await.unwrap();
        assert_eq!(
            names(dir.path()),
            ["%2E%2E.a%2Fb%2Ec.%2E%2E%2Fx.json", "a.b.c%2Ex.json"]
        );
        assert_eq!(store.list().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_write_cut_short_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("slack.C1.m1.partial"), "{\"platform\":").unwrap();
        assert!(store.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_broken_record_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("slack.C1.m2.json"), "{\"platform\":").unwrap();
        let error = store.list().await.unwrap_err();
        assert!(error.contains("slack.C1.m2.json is not a status record"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_owner_may_read_a_record() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let key = key("slack", "C1", "t");
        store.insert(&key, &status(&key, "m")).await.unwrap();
        let mode = std::fs::metadata(dir.path().join("slack.C1.m.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[tokio::test]
    async fn a_store_whose_directory_is_gone_fails() {
        let dir = tempfile::tempdir().unwrap();
        let running = dir.path().join("running");
        let store = StatusFiles::open(&running).unwrap();
        std::fs::remove_dir(&running).unwrap();
        let key = key("slack", "C1", "t");
        assert!(
            store
                .insert(&key, &status(&key, "m"))
                .await
                .unwrap_err()
                .contains("cannot write")
        );
        assert!(store.list().await.unwrap_err().contains("cannot read"));
    }
}
