//! 每天的工作用了多少，每天每个聊天在 `zx_im_usage` 里占一行。

use async_trait::async_trait;
use tokio_postgres::Row;

use super::{Database, Failure, bigint};
use crate::{ChatId, ChatUsage, On, UsageStore};

#[async_trait]
impl UsageStore for Database {
    async fn day(&self, day: u64) -> Result<Vec<ChatUsage>, String> {
        let rows = self
            .query(
                "SELECT platform, chat, tokens, cost FROM zx_im_usage WHERE day = $1 ORDER BY platform, chat",
                &[&bigint(day, "the day")?],
            )
            .await?;
        Ok(rows.iter().map(used).collect::<Result<_, Failure>>()?)
    }

    async fn add(&self, day: u64, used: &ChatUsage) -> Result<(), String> {
        let (day, tokens) = (bigint(day, "the day")?, bigint(used.tokens, "the tokens")?);
        self.write(
            "INSERT INTO zx_im_usage (day, platform, chat, tokens, cost) \
             SELECT $1::bigint, $2::text, $3::text, $4::bigint, $5::float8 WHERE zx_im_fence($6) \
             ON CONFLICT (day, platform, chat) DO UPDATE \
             SET tokens = zx_im_usage.tokens + EXCLUDED.tokens, cost = zx_im_usage.cost + EXCLUDED.cost",
            &[&day, &used.chat.platform, &used.chat.id.0, &tokens, &used.cost],
        )
        .await?;
        Ok(())
    }
}

/// `row` 所存的某个聊天某天的用量。
fn used(row: &Row) -> Result<ChatUsage, Failure> {
    let tokens: i64 = row.try_get(2)?;
    Ok(ChatUsage {
        chat: On {
            platform: row.try_get(0)?,
            id: ChatId(row.try_get(1)?),
        },
        tokens: u64::try_from(tokens).map_err(|_| Failure::Other(format!("{tokens} tokens is no count")))?,
        cost: row.try_get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::leading;
    use super::*;

    fn used(chat: &str, tokens: u64, cost: f64) -> ChatUsage {
        ChatUsage {
            chat: On::new("slack", ChatId(chat.into())),
            tokens,
            cost,
        }
    }

    #[tokio::test]
    async fn what_each_chat_used_is_added_up_per_day() {
        let Some(database) = leading().await else {
            return;
        };
        database.add(7, &used("C2", 10, 0.5)).await.unwrap();
        database.add(7, &used("C1", 100, 1.0)).await.unwrap();
        database.add(7, &used("C1", 20, 0.25)).await.unwrap();
        database.add(8, &used("C1", 1, 0.0)).await.unwrap();
        assert_eq!(
            database.day(7).await.unwrap(),
            [used("C1", 120, 1.25), used("C2", 10, 0.5)]
        );
        assert!(database.day(6).await.unwrap().is_empty());
    }
}
