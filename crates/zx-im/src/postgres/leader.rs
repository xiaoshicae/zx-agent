//! 谁为主：一个部署的各副本争抢一个 advisory lock，各自用自己的连接，连接断开即释放锁。
//! 持有锁的副本为主，成为主时提高任期，存储的每次写入都检查这个任期；它监视连接，
//! 连接断开时它就不再为主。

use std::time::Duration;

use futures::future::BoxFuture;
use tokio::task::JoinHandle;
use tokio_postgres::Client;
use tokio_postgres::types::{FromSqlOwned, ToSql};

use super::{Database, Failure, timed};

/// 服务端在持有锁的连接上维持的保活设置，使主所在的网络断开后约半分钟内锁就被释放：静默 10
/// 秒后探测一次，之后每 5 秒一次，3 次无应答即结束连接。断开时有回应还在途中的，服务端不探测而是重传，
/// 默认约 15 分钟才放弃：最后一项（毫秒）让它同样在 25 秒后结束。
const KEEPALIVES: &str = "SET tcp_keepalives_idle = 10; SET tcp_keepalives_interval = 5; \
                          SET tcp_keepalives_count = 3; SET tcp_user_timeout = 25000";
/// 主核对自己仍然为主时，等数据库回答的时长。
const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// 另一个副本为主时，本副本尝试成为主的频率；以及主核对自己仍然为主的频率。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    try_every: Duration,
    check_every: Duration,
}

impl Default for Pace {
    /// 锁释放后 2 秒内由备用副本接手；主在 10 秒内发现自己失去了主的身份。
    fn default() -> Self {
        Self {
            try_every: Duration::from_secs(2),
            check_every: Duration::from_secs(5),
        }
    }
}

/// 等到本进程成为主，每隔 `pace.try_every` 尝试一次；起初由另一个副本为主时调用一次 `waiting`。
/// 数据库连不上或无法提高任期时失败。
///
/// 返回本进程为主的任期，以及它主的身份：不再为主时以原因完成，在那之前要一直轮询它，丢弃它就让出主的身份。
pub(crate) async fn lead(
    database: &Database,
    pace: Pace,
    waiting: impl FnOnce(),
) -> Result<(i64, BoxFuture<'static, String>), String> {
    let mut waiting = Some(waiting);
    let elected = async {
        let (client, connection) = timed(async { Ok(database.config.connect(database.tls.clone()).await?) }).await?;
        // 它随客户端结束，或在服务端断开时结束：`held` 说明是哪一种。
        let connection = tokio::spawn(connection);
        timed(async { Ok(client.batch_execute(KEEPALIVES).await?) }).await?;
        let key: i64 = scalar(&client, "SELECT lock_key FROM zx_im_leader", &[]).await?;
        while !scalar::<bool>(&client, "SELECT pg_try_advisory_lock($1)", &[&key]).await? {
            if let Some(waiting) = waiting.take() {
                waiting();
            }
            tokio::time::sleep(pace.try_every).await;
        }
        // 等待上一个任期的写入完成，这些写入在完成前一直持有任期所在的行。
        let term = scalar(&client, "UPDATE zx_im_leader SET term = term + 1 RETURNING term", &[]).await?;
        database.lead_in(term)?;
        let held: BoxFuture<'static, String> = Box::pin(held(client, connection, term, pace.check_every));
        Ok((term, held))
    };
    elected
        .await
        .map_err(|failure: Failure| format!("cannot take the lead: {failure}"))
}

/// 在语句超时内，`statement` 以 `params` 在 `client` 上返回的唯一一行的第一列。
async fn scalar<T: FromSqlOwned>(
    client: &Client,
    statement: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<T, Failure> {
    timed(async { Ok(client.query_one(statement, params).await?.try_get(0)?) }).await
}

/// 本进程在任期 `term` 中主的身份：锁由 `client` 持有，它的连接以 `connection` 运行。每隔 `check_every`
/// 核对一次，一旦有事使本进程不再为主，返回其原因。
async fn held(
    client: Client,
    mut connection: JoinHandle<Result<(), tokio_postgres::Error>>,
    term: i64,
    check_every: Duration,
) -> String {
    loop {
        tokio::select! {
            ended = &mut connection => return match ended {
                Ok(Ok(())) => "the connection that holds the lead closed".into(),
                Ok(Err(error)) => format!("the connection that holds the lead failed: {}", Failure::from(error)),
                Err(error) => format!("the connection that holds the lead stopped: {error}"),
            },
            () = tokio::time::sleep(check_every) => {}
        }
        let now = scalar::<i64>(&client, "SELECT term FROM zx_im_leader", &[]);
        match tokio::time::timeout(CHECK_TIMEOUT, now).await {
            Ok(Ok(now)) if now == term => {}
            Ok(Ok(now)) => return format!("another replica leads now, in term {now}"),
            Ok(Err(failure)) => return format!("cannot make sure this replica still leads: {failure}"),
            Err(_) => return format!("cannot make sure this replica still leads: no answer in {CHECK_TIMEOUT:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::super::test_support::{database, replica};
    use super::*;

    /// 快节奏，供测试使用。
    const QUICK: Pace = Pace {
        try_every: Duration::from_millis(50),
        check_every: Duration::from_millis(50),
    };

    /// 立即成为主的 `database`：它的任期与主的身份。
    async fn lead_at_once(database: &Database) -> (i64, BoxFuture<'static, String>) {
        tokio::time::timeout(Duration::from_secs(1), lead(database, QUICK, || {}))
            .await
            .expect("the replica leads at once")
            .unwrap()
    }

    /// 使 `lead` 不再为主的原因。
    async fn lost(lead: BoxFuture<'static, String>) -> String {
        tokio::time::timeout(Duration::from_secs(5), lead)
            .await
            .expect("the lead is reported lost")
    }

    #[tokio::test]
    async fn one_replica_leads_and_the_next_takes_over_in_a_later_term_once_it_lets_go() {
        let Some(first) = database().await else {
            return;
        };
        let second = replica(&first).await;
        let (term, held) = lead_at_once(&first).await;
        let waited = Cell::new(false);
        let taking = lead(&second, QUICK, || waited.set(true));
        tokio::pin!(taking);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut taking)
                .await
                .is_err(),
            "the second waits while the first leads"
        );
        assert!(waited.get());
        drop(held);
        let (next, _lead) = taking.await.unwrap();
        assert_eq!(next, term + 1);
    }

    #[tokio::test]
    async fn the_writes_of_a_replica_whose_term_is_over_are_refused() {
        let Some(first) = database().await else {
            return;
        };
        let second = replica(&first).await;
        let (_, held) = lead_at_once(&first).await;
        let write = "INSERT INTO zx_im_usage (day, platform, chat, tokens, cost) \
                     SELECT 1, 'slack', $1::text, 1, 0 WHERE zx_im_fence($2)";
        assert_eq!(first.write(write, &[&"C1"]).await.unwrap(), 1);
        drop(held);
        let _lead = lead_at_once(&second).await;
        let refused = first.write(write, &[&"C2"]).await.unwrap_err().to_string();
        assert!(refused.contains("another replica leads now"), "{refused}");
        assert_eq!(second.write(write, &[&"C3"]).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn the_lead_is_lost_with_its_connection() {
        let Some(first) = database().await else {
            return;
        };
        let (_, lead) = lead_at_once(&first).await;
        // 服务端结束持有锁的连接，就像数据库故障切换时那样。锁的 64 位 key 显示为两半。
        let ended = first
            .execute(
                "SELECT pg_terminate_backend(pid) FROM pg_locks, zx_im_leader \
                 WHERE locktype = 'advisory' AND granted \
                 AND classid = (lock_key >> 32)::oid AND objid = (lock_key & 4294967295)::oid",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(ended, 1);
        let why = lost(lead).await;
        assert!(why.contains("the connection that holds the lead"), "{why}");
    }

    #[tokio::test]
    async fn the_lead_is_lost_once_another_term_has_begun() {
        let Some(first) = database().await else {
            return;
        };
        let (term, lead) = lead_at_once(&first).await;
        first
            .execute("UPDATE zx_im_leader SET term = term + 1", &[])
            .await
            .unwrap();
        assert_eq!(
            lost(lead).await,
            format!("another replica leads now, in term {}", term + 1)
        );
    }
}
