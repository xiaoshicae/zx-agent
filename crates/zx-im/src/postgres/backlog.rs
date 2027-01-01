//! 每条消息直到处理完，在 `zx_im_backlog` 中每条消息一行。已处理的消息保留其清空后的行
//! [`HANDLED_FOR`] 之久，使它再次投递时能被认出来。

use async_trait::async_trait;
use tokio_postgres::Row;

use super::{Database, Failure, now_ms};
use crate::backlog::HANDLED_FOR;
use crate::{Backlog, ChatId, Kept, MessageId, MessageKey};

#[async_trait]
impl Backlog for Database {
    async fn keep(&self, key: &MessageKey, record: &str) -> Result<Kept, String> {
        let kept = self
            .write(
                "INSERT INTO zx_im_backlog (platform, chat, message, record) \
                 SELECT $1::text, $2::text, $3::text, $4::text WHERE zx_im_fence($5) \
                 ON CONFLICT (platform, chat, message) DO NOTHING",
                &[&key.platform, &key.chat.0, &key.message.0, &record],
            )
            .await?;
        Ok(if kept == 1 { Kept::New } else { Kept::Again })
    }

    /// 没有存入过的消息也记为已处理，这是 [`keep`](Backlog::keep) 的要求。
    async fn complete(&self, key: &MessageKey) -> Result<(), String> {
        let now_ms = now_ms();
        self.write(
            "INSERT INTO zx_im_backlog (platform, chat, message, record, completed_ms) \
             SELECT $1::text, $2::text, $3::text, '', $4::bigint WHERE zx_im_fence($5) \
             ON CONFLICT (platform, chat, message) \
             DO UPDATE SET record = '', completed_ms = EXCLUDED.completed_ms",
            &[&key.platform, &key.chat.0, &key.message.0, &now_ms],
        )
        .await?;
        // 超出 i64 毫秒时，24 小时只是舍入误差。
        let window_ms = i64::try_from(HANDLED_FOR.as_millis()).unwrap_or(i64::MAX);
        // 无论这里结果如何，消息都已处理完：现在没清理掉的行会在下次完成时清理，
        // 它只是让它的消息被多认一会儿。
        self.write(
            "DELETE FROM zx_im_backlog WHERE completed_ms < $1 AND zx_im_fence($2)",
            &[&now_ms.saturating_sub(window_ms)],
        )
        .await
        .ok();
        Ok(())
    }

    async fn pending(&self) -> Result<Vec<Result<(MessageKey, String), String>>, String> {
        let rows = self
            .query(
                "SELECT platform, chat, message, record FROM zx_im_backlog \
                 WHERE completed_ms IS NULL ORDER BY kept_order",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|row| Ok(pending(row)?)).collect())
    }
}

/// `row` 保存的待处理消息及其记录。
fn pending(row: &Row) -> Result<(MessageKey, String), Failure> {
    let key = MessageKey {
        platform: row.try_get(0)?,
        chat: ChatId(row.try_get(1)?),
        message: MessageId(row.try_get(2)?),
    };
    Ok((key, row.try_get(3)?))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::leading;
    use super::*;
    use crate::test_support::message_key as key;

    #[tokio::test]
    async fn a_message_is_kept_once_and_known_after_it_is_handled() {
        let Some(database) = leading().await else {
            return;
        };
        assert_eq!(database.keep(&key("m1"), "one").await, Ok(Kept::New));
        assert_eq!(database.keep(&key("m2"), "two").await, Ok(Kept::New));
        assert_eq!(database.keep(&key("m1"), "one").await, Ok(Kept::Again));
        assert_eq!(
            database.pending().await.unwrap(),
            [Ok((key("m1"), "one".to_string())), Ok((key("m2"), "two".to_string()))]
        );
        database.complete(&key("m1")).await.unwrap();
        assert_eq!(database.pending().await.unwrap(), [Ok((key("m2"), "two".to_string()))]);
        assert_eq!(database.keep(&key("m1"), "one").await, Ok(Kept::Again));
        // 完成从未存入的消息也会成功，并且从此认得这条消息。
        database.complete(&key("m3")).await.unwrap();
        assert_eq!(database.keep(&key("m3"), "three").await, Ok(Kept::Again));
        assert_eq!(database.pending().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_message_handled_longer_ago_than_a_platform_redelivers_is_forgotten() {
        let Some(database) = leading().await else {
            return;
        };
        database.complete(&key("old")).await.unwrap();
        let long_ago = now_ms() - i64::try_from(HANDLED_FOR.as_millis()).unwrap() - 1;
        database
            .execute("UPDATE zx_im_backlog SET completed_ms = $1", &[&long_ago])
            .await
            .unwrap();
        database.complete(&key("new")).await.unwrap();
        assert_eq!(database.keep(&key("old"), "again").await, Ok(Kept::New));
        assert_eq!(database.keep(&key("new"), "again").await, Ok(Kept::Again));
        // 已处理的消息原本是什么不再保存。
        let records = database
            .query("SELECT record FROM zx_im_backlog WHERE message = 'new'", &[])
            .await
            .unwrap();
        assert_eq!(records[0].get::<_, String>(0), "");
    }
}
