//! 进行中的运行的状态，保存下来以便下次启动替换崩溃留下的那些。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use zx_util::fs::create_private_dir;

use super::router::Channels;
use super::{SessionKey, Shared};
use crate::files::{RECORD, blocking, message_name, read_record, record_paths, remove_record, write_record};
use crate::{MessageRef, Replacement};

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
    /// 保存 `status`，它是一次运行开始时在 `platform` 上发出的。
    async fn insert(&self, platform: &str, status: &MessageRef) -> Result<(), String>;

    /// 忘掉 `status`。忘掉没有保存的状态也算成功。
    async fn remove(&self, platform: &str, status: &MessageRef) -> Result<(), String>;

    /// 保存的状态，各连同它的平台。服务端只调用一次，在接收任何内容之前。
    async fn list(&self) -> Result<Vec<(String, MessageRef)>, String>;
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

    fn path(&self, platform: &str, status: &MessageRef) -> PathBuf {
        let name = message_name(platform, &status.at.chat, &status.id);
        self.dir.join(format!("{name}.{RECORD}"))
    }
}

#[async_trait]
impl StatusStore for StatusFiles {
    async fn insert(&self, platform: &str, status: &MessageRef) -> Result<(), String> {
        let path = self.path(platform, status);
        let record = (platform.to_string(), status.clone());
        blocking(FILES, move || write_record(&path, &record)).await
    }

    async fn remove(&self, platform: &str, status: &MessageRef) -> Result<(), String> {
        let path = self.path(platform, status);
        blocking(FILES, move || remove_record(&path)).await
    }

    async fn list(&self) -> Result<Vec<(String, MessageRef)>, String> {
        let dir = self.dir.clone();
        blocking(FILES, move || {
            let paths = record_paths(&dir)?;
            paths.iter().map(|path| read_record(path, "status")).collect()
        })
        .await
    }
}

/// 早先进程留下的状态；没有东西保存状态或读不出时为空，后者会报告。
pub(super) async fn left_behind(shared: &Shared) -> Vec<(String, MessageRef)> {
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
    left: Vec<(String, MessageRef)>,
    channels: Channels,
    shared: Arc<Shared>,
    stop: CancellationToken,
) {
    let text = Replacement::Text(shared.replies.interrupted.clone());
    for (platform, status) in left {
        let key = SessionKey::at(platform, status.at.clone());
        match channels.get(&key.platform) {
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
    use crate::{ChatId, MessageId, ThreadId};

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
        store.insert(&key.platform, &posted).await.unwrap();
        assert_eq!(store.list().await.unwrap(), [(key.platform.clone(), posted.clone())]);
        store.remove(&key.platform, &posted).await.unwrap();
        assert!(store.list().await.unwrap().is_empty());
        // 再删除一次不改变任何东西。
        store.remove(&key.platform, &posted).await.unwrap();
        assert!(names(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn a_record_is_one_json_file_named_after_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let key = key("slack", "C1", "1700000000.000100");
        let posted = status(&key, "1700000000.000200");
        store.insert(&key.platform, &posted).await.unwrap();
        let name = "slack.C1.1700000000%2E000200.json";
        assert_eq!(names(dir.path()), [name]);
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.path().join(name)).unwrap()).unwrap();
        assert_eq!(
            record,
            serde_json::json!([
                "slack",
                {"at": {"chat": "C1", "thread": "1700000000.000100"}, "id": "1700000000.000200"},
            ])
        );
        assert_eq!(store.list().await.unwrap(), [(key.platform, posted)]);
    }

    #[tokio::test]
    async fn ids_cannot_leave_the_directory_or_collide() {
        let dir = tempfile::tempdir().unwrap();
        let store = StatusFiles::open(dir.path()).unwrap();
        let odd = key("..", "a/b.c", "t");
        let plain = key("a", "b", "t");
        store.insert(&odd.platform, &status(&odd, "../x")).await.unwrap();
        store.insert(&plain.platform, &status(&plain, "c.x")).await.unwrap();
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
        store.insert(&key.platform, &status(&key, "m")).await.unwrap();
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
                .insert(&key.platform, &status(&key, "m"))
                .await
                .unwrap_err()
                .contains("cannot write")
        );
        assert!(store.list().await.unwrap_err().contains("cannot read"));
    }
}
