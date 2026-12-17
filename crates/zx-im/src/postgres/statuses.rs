//! 进行中的运行的状态，每条状态消息在 `zx_im_statuses` 里占一行。

use std::sync::Arc;

use async_trait::async_trait;
use tokio_postgres::Row;

use super::{Database, Failure};
use crate::{ChatId, Destination, MessageId, MessageRef, SessionKey, StatusStore, ThreadId};

/// 存在数据库里的状态。
pub(crate) struct PostgresStatuses {
    database: Arc<Database>,
}

impl PostgresStatuses {
    pub(crate) fn new(database: Arc<Database>) -> Self {
        Self { database }
    }
}

#[async_trait]
impl StatusStore for PostgresStatuses {
    async fn insert(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String> {
        let thread = key.thread.as_ref().map(|thread| thread.0.as_str());
        let status_thread = status.at.thread.as_ref().map(|thread| thread.0.as_str());
        self.database
            .write(
                "INSERT INTO zx_im_statuses \
                 (platform, status_chat, status_thread, status_id, chat, thread) \
                 SELECT $1::text, $2::text, $3::text, $4::text, $5::text, $6::text WHERE zx_im_fence($7) \
                 ON CONFLICT DO NOTHING",
                &[
                    &key.platform,
                    &status.at.chat.0,
                    &status_thread,
                    &status.id.0,
                    &key.chat.0,
                    &thread,
                ],
            )
            .await
            .map(drop)
            .map_err(|failure| format!("cannot keep status {}: {failure}", status.id))
    }

    async fn remove(&self, key: &SessionKey, status: &MessageRef) -> Result<(), String> {
        self.database
            .write(
                "DELETE FROM zx_im_statuses \
                 WHERE platform = $1 AND status_chat = $2 AND status_id = $3 AND zx_im_fence($4)",
                &[&key.platform, &status.at.chat.0, &status.id.0],
            )
            .await
            .map(drop)
            .map_err(|failure| format!("cannot forget status {}: {failure}", status.id))
    }

    async fn list(&self) -> Result<Vec<(SessionKey, MessageRef)>, String> {
        let read = async {
            let rows = self
                .database
                .query(
                    "SELECT platform, status_chat, status_thread, status_id, chat, thread \
                     FROM zx_im_statuses ORDER BY kept_order",
                    &[],
                )
                .await?;
            rows.iter().map(kept).collect::<Result<_, Failure>>()
        };
        read.await
            .map_err(|failure| format!("cannot read the statuses: {failure}"))
    }
}

/// `row` 存的状态，连同其运行所在的对话。
fn kept(row: &Row) -> Result<(SessionKey, MessageRef), Failure> {
    let key = SessionKey {
        platform: row.try_get(0)?,
        chat: ChatId(row.try_get(4)?),
        thread: row.try_get::<_, Option<String>>(5)?.map(ThreadId),
    };
    let status = MessageRef {
        at: Destination {
            chat: ChatId(row.try_get(1)?),
            thread: row.try_get::<_, Option<String>>(2)?.map(ThreadId),
        },
        id: MessageId(row.try_get(3)?),
    };
    Ok((key, status))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::leading;
    use super::*;

    /// 聊天 `C1` 的对话 `thread` 中一次运行的状态 `id`，发在那个线程里。
    fn status(thread: Option<&str>, id: &str) -> (SessionKey, MessageRef) {
        let at = Destination {
            chat: ChatId("C1".into()),
            thread: thread.map(|thread| ThreadId(thread.into())),
        };
        let key = SessionKey {
            platform: "slack".into(),
            chat: at.chat.clone(),
            thread: at.thread.clone(),
        };
        (
            key,
            MessageRef {
                at,
                id: MessageId(id.into()),
            },
        )
    }

    #[tokio::test]
    async fn statuses_are_listed_as_kept_until_they_are_removed() {
        let Some(database) = leading().await else {
            return;
        };
        let store = PostgresStatuses::new(database);
        let (in_thread, direct) = (status(Some("t1"), "s1"), status(None, "s2"));
        store.insert(&in_thread.0, &in_thread.1).await.unwrap();
        store.insert(&direct.0, &direct.1).await.unwrap();
        // 不管插入多少次，只存一份。
        store.insert(&direct.0, &direct.1).await.unwrap();
        assert_eq!(store.list().await.unwrap(), [in_thread.clone(), direct.clone()]);

        store.remove(&in_thread.0, &in_thread.1).await.unwrap();
        // 忘掉没有存的状态也算成功。
        store.remove(&in_thread.0, &in_thread.1).await.unwrap();
        assert_eq!(store.list().await.unwrap(), [direct]);
    }
}
