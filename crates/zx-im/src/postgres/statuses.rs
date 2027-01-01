//! 进行中的运行的状态，每条状态消息在 `zx_im_statuses` 里占一行。

use async_trait::async_trait;
use tokio_postgres::Row;

use super::{Database, Failure};
use crate::{ChatId, Destination, MessageId, MessageRef, StatusStore, ThreadId};

#[async_trait]
impl StatusStore for Database {
    async fn insert(&self, platform: &str, status: &MessageRef) -> Result<(), String> {
        let thread = status.at.thread.as_ref().map(|thread| thread.0.as_str());
        self.write(
            "INSERT INTO zx_im_statuses (platform, chat, thread, message) \
             SELECT $1::text, $2::text, $3::text, $4::text WHERE zx_im_fence($5) \
             ON CONFLICT DO NOTHING",
            &[&platform, &status.at.chat.0, &thread, &status.id.0],
        )
        .await?;
        Ok(())
    }

    async fn remove(&self, platform: &str, status: &MessageRef) -> Result<(), String> {
        self.write(
            "DELETE FROM zx_im_statuses \
             WHERE platform = $1 AND chat = $2 AND message = $3 AND zx_im_fence($4)",
            &[&platform, &status.at.chat.0, &status.id.0],
        )
        .await?;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<Result<(String, MessageRef), String>>, String> {
        let rows = self
            .query(
                "SELECT platform, chat, thread, message FROM zx_im_statuses ORDER BY kept_order",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|row| Ok(kept(row)?)).collect())
    }
}

/// `row` 存的状态，连同它的平台。
fn kept(row: &Row) -> Result<(String, MessageRef), Failure> {
    let status = MessageRef {
        at: Destination {
            chat: ChatId(row.try_get(1)?),
            thread: row.try_get::<_, Option<String>>(2)?.map(ThreadId),
        },
        id: MessageId(row.try_get(3)?),
    };
    Ok((row.try_get(0)?, status))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::leading;
    use super::*;

    /// 聊天 `C1` 的 `thread` 中一次运行的状态 `id`。
    fn status(thread: Option<&str>, id: &str) -> MessageRef {
        MessageRef {
            at: Destination {
                chat: ChatId("C1".into()),
                thread: thread.map(|thread| ThreadId(thread.into())),
            },
            id: MessageId(id.into()),
        }
    }

    #[tokio::test]
    async fn statuses_are_listed_as_kept_until_they_are_removed() {
        let Some(database) = leading().await else {
            return;
        };
        let (in_thread, direct) = (status(Some("t1"), "s1"), status(None, "s2"));
        database.insert("slack", &in_thread).await.unwrap();
        database.insert("slack", &direct).await.unwrap();
        // 不管插入多少次，只存一份。
        database.insert("slack", &direct).await.unwrap();
        let listed = |status: &MessageRef| Ok(("slack".to_string(), status.clone()));
        assert_eq!(database.list().await.unwrap(), [listed(&in_thread), listed(&direct)]);

        database.remove("slack", &in_thread).await.unwrap();
        // 忘掉没有存的状态也算成功。
        database.remove("slack", &in_thread).await.unwrap();
        assert_eq!(database.list().await.unwrap(), [listed(&direct)]);
    }
}
