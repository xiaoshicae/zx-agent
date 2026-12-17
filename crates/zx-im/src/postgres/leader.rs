//! 谁为主（D44）：一个部署的各副本争抢一个 advisory lock，各自用自己的连接，连接断开即释放锁。
//! 持有锁的副本为主，成为主时提高任期，存储的每次写入都检查这个任期；它监视连接，
//! 连接断开时它就不再为主。

use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_postgres::Client;
use tokio_postgres::types::{FromSqlOwned, ToSql};
use tokio_util::sync::CancellationToken;

use super::{Database, Failure, timed};

/// 服务端在持有锁的连接上维持的保活设置，使主所在的网络断开后约半分钟内锁就被释放：静默 10
/// 秒后探测一次，之后每 5 秒一次，3 次无应答即结束连接。
const KEEPALIVES: &str = "SET tcp_keepalives_idle = 10; SET tcp_keepalives_interval = 5; SET tcp_keepalives_count = 3";

/// 另一个副本为主时，本副本尝试成为主的频率；以及主确认自己仍然为主的频率与耐心。
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pace {
    pub(crate) try_every: Duration,
    pub(crate) check_every: Duration,
    pub(crate) check_timeout: Duration,
}

impl Default for Pace {
    /// 锁释放后 2 秒内由备用副本接手；主在 10 秒内发现自己失去了主的身份。
    fn default() -> Self {
        Self {
            try_every: Duration::from_secs(2),
            check_every: Duration::from_secs(5),
            check_timeout: Duration::from_secs(5),
        }
    }
}

/// 本进程主的身份，直到失去或被丢弃；丢弃时释放锁。
pub(crate) struct Lead {
    term: i64,
    /// 持有锁，并以使本进程不再为主的原因结束。
    watch: JoinHandle<String>,
}

impl Lead {
    /// 本进程为主的任期。
    pub(crate) fn term(&self) -> i64 {
        self.term
    }

    /// 不再为主后，返回使它不再为主的原因。只调用一次。
    pub(crate) async fn lost(&mut self) -> String {
        match (&mut self.watch).await {
            Ok(why) => why,
            Err(error) => format!("the watch over the lead stopped: {error}"),
        }
    }
}

impl Drop for Lead {
    fn drop(&mut self) {
        // 监视结束时，其客户端与连接随之释放，锁也随之释放。
        self.watch.abort();
    }
}

/// 等到本进程成为主，每隔 `pace.try_every` 尝试一次；起初由另一个副本为主时调用一次 `waiting`；
/// `cancel` 先到时返回 `None`。数据库连不上或无法提高任期时失败。
pub(crate) async fn lead(
    database: &Database,
    pace: Pace,
    cancel: &CancellationToken,
    waiting: impl FnOnce(),
) -> Result<Option<Lead>, String> {
    let failed = |failure: Failure| format!("cannot take the lead: {failure}");
    let (client, connection) = timed(async { Ok(database.config.connect(database.tls.clone()).await?) })
        .await
        .map_err(failed)?;
    // 它随客户端结束，或在服务端断开时结束：监视会报告是哪一种。
    let connection = tokio::spawn(connection);
    timed(async { Ok(client.batch_execute(KEEPALIVES).await?) })
        .await
        .map_err(failed)?;
    let key: i64 = scalar(&client, "SELECT lock_key FROM zx_im_leader", &[])
        .await
        .map_err(failed)?;
    let mut waiting = Some(waiting);
    loop {
        let held: bool = scalar(&client, "SELECT pg_try_advisory_lock($1)", &[&key])
            .await
            .map_err(failed)?;
        if held {
            break;
        }
        if let Some(waiting) = waiting.take() {
            waiting();
        }
        tokio::select! {
            () = cancel.cancelled() => return Ok(None),
            () = tokio::time::sleep(pace.try_every) => {}
        }
    }
    // 等待上一个任期的写入完成，这些写入在完成前一直持有任期所在的行。
    let term: i64 = scalar(&client, "UPDATE zx_im_leader SET term = term + 1 RETURNING term", &[])
        .await
        .map_err(failed)?;
    database.lead_in(term).map_err(failed)?;
    let watch = tokio::spawn(watch(client, connection, term, pace));
    Ok(Some(Lead { term, watch }))
}

/// 在语句超时内，`statement` 以 `params` 在 `client` 上返回的唯一一行的第一列。
async fn scalar<T: FromSqlOwned>(
    client: &Client,
    statement: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<T, Failure> {
    timed(async { Ok(client.query_one(statement, params).await?.try_get(0)?) }).await
}

/// 监视本进程在任期 `term` 中主的身份，这一身份由 `client` 持有，`client` 的连接以 `connection`
/// 运行：一旦有事使它不再为主，返回其原因。在此之前它一直持有 `client`，因而持有锁。
async fn watch(
    client: Client,
    mut connection: JoinHandle<Result<(), tokio_postgres::Error>>,
    term: i64,
    pace: Pace,
) -> String {
    loop {
        tokio::select! {
            ended = &mut connection => return match ended {
                Ok(Ok(())) => "the connection that holds the lead closed".into(),
                Ok(Err(error)) => format!("the connection that holds the lead failed: {}", Failure::from(error)),
                Err(error) => format!("the connection that holds the lead stopped: {error}"),
            },
            () = tokio::time::sleep(pace.check_every) => {}
        }
        let checked = tokio::time::timeout(
            pace.check_timeout,
            client.query_one("SELECT term FROM zx_im_leader", &[]),
        )
        .await;
        let now: Result<i64, Failure> = match checked {
            Ok(answer) => answer.and_then(|row| row.try_get(0)).map_err(Failure::from),
            Err(_) => Err(Failure::Other(format!(
                "no answer in {} seconds",
                pace.check_timeout.as_secs()
            ))),
        };
        match now {
            Ok(now) if now == term => {}
            Ok(now) => return format!("another replica leads now, in term {now}"),
            Err(failure) => return format!("cannot make sure this replica still leads: {failure}"),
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
        check_timeout: Duration::from_secs(5),
    };

    /// `database` 上主的身份，立即取得，或一秒内取不到。
    async fn lead_soon(database: &Database) -> Option<Lead> {
        let cancel = CancellationToken::new();
        let taking = lead(database, QUICK, &cancel, || {});
        tokio::time::timeout(Duration::from_secs(1), taking)
            .await
            .ok()
            .map(|lead| lead.unwrap().unwrap())
    }

    #[tokio::test]
    async fn one_replica_leads_and_the_next_takes_over_in_a_later_term_once_it_lets_go() {
        let Some(first) = database().await else {
            return;
        };
        let second = replica(&first).await;
        let held = lead_soon(&first).await.expect("the first replica leads at once");
        let waited = Cell::new(false);
        let cancel = CancellationToken::new();
        let taking = lead(&second, QUICK, &cancel, || waited.set(true));
        tokio::pin!(taking);
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut taking)
                .await
                .is_err(),
            "the second waits while the first leads"
        );
        let term = held.term();
        drop(held);
        let next = taking.await.unwrap().expect("the second takes over");
        assert!(waited.get());
        assert_eq!(next.term(), term + 1);
    }

    #[tokio::test]
    async fn a_replica_that_waits_for_the_lead_stops_waiting_when_cancelled() {
        let Some(first) = database().await else {
            return;
        };
        let second = replica(&first).await;
        let _lead = lead_soon(&first).await.expect("the first replica leads at once");
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(lead(&second, QUICK, &cancel, || {}).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_writes_of_a_replica_whose_term_is_over_are_refused() {
        let Some(first) = database().await else {
            return;
        };
        let second = replica(&first).await;
        let held = lead_soon(&first).await.expect("the first replica leads at once");
        let write = "INSERT INTO zx_im_usage (day, platform, chat, tokens, cost) \
                     SELECT 1, 'slack', $1::text, 1, 0 WHERE zx_im_fence($2)";
        assert_eq!(first.write(write, &[&"C1"]).await.unwrap(), 1);
        drop(held);
        let _next = lead_soon(&second).await.expect("the second takes over");
        let refused = first.write(write, &[&"C2"]).await.unwrap_err();
        assert!(matches!(refused, Failure::Fenced), "{refused}");
        assert_eq!(second.write(write, &[&"C3"]).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn the_lead_is_lost_with_its_connection() {
        let Some(first) = database().await else {
            return;
        };
        let mut held = lead_soon(&first).await.expect("the replica leads at once");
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
        let why = tokio::time::timeout(Duration::from_secs(5), held.lost())
            .await
            .expect("the lead is reported lost");
        assert!(why.contains("the connection that holds the lead"), "{why}");
    }
}
