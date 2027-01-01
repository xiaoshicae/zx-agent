//! Postgres，程序在这里保存各副本共用的数据：会话、backlog、运行的状态，以及每天的工作用量，
//! 表在启动时创建。所有存储共用一个连接，断开后重新打开；语句在连接上以流水线方式发送。
//! 同一时间只有一个副本为主，只有它的写入能生效：每次写入都检查它为主的任期。
//!
//! - `schema`：表，按本程序知道的版本创建
//! - `leader`：谁为主，到何时为止
//! - `sessions`：各对话的会话（[`TranscriptStore`]）
//! - `backlog`：每条消息直到处理完（[`Backlog`]）
//! - `statuses`：进行中运行的状态（[`StatusStore`]）
//! - `usage`：每天的工作用量（[`UsageStore`]）
//! - `test_support`（只在测试时编译）：每个测试一个数据库，各在自己的 schema 里
//!
//! [`TranscriptStore`]: zx_core::transcript::TranscriptStore
//! [`Backlog`]: crate::Backlog
//! [`StatusStore`]: crate::StatusStore
//! [`UsageStore`]: crate::UsageStore

mod backlog;
mod leader;
mod schema;
mod sessions;
mod statuses;
#[cfg(test)]
mod test_support;
mod usage;

use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::sync::Mutex;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Config, Row};
use tokio_postgres_rustls::MakeRustlsConnect;

pub(crate) use self::leader::{Pace, lead};
use crate::server::OUTBOUND_TIMEOUT;

/// 连接最多可用的时长。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 一条语句最多可用的时长，包括连接：回应更慢的数据库视为失败，而不是让对话一直等着。短于等它的各处的时限
/// （服务端的 [`OUTBOUND_TIMEOUT`]，以及内核等一次追加的 30 秒）：它们先到时，语句随之丢弃，
/// 没有人来得及弃用那个不再应答的连接（[`Database::answered`]）。
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(25);
const _: () = assert!(STATEMENT_TIMEOUT.as_secs() < OUTBOUND_TIMEOUT.as_secs());
/// 连接空闲多久后开始探测：短于防火墙与网关悄悄丢弃空闲连接的几分钟，它们因此一直记得它。
/// 客户端默认两小时后才探测。
const KEEPALIVE_IDLE: Duration = Duration::from_secs(60);

/// 数据库，以及所有存储共用的那个连接。
pub(crate) struct Database {
    config: Config,
    tls: MakeRustlsConnect,
    /// 连接的客户端，直到连接断开：之后下一条语句会重新连接。
    client: Mutex<Option<Arc<Client>>>,
    /// 本进程当选为主后所在的任期：每次写入都检查它。
    term: OnceLock<i64>,
}

/// 语句失败的原因。
#[derive(Debug)]
enum Failure {
    /// 已有键相同的行：这条语句本会覆盖它。
    Duplicate,
    /// 在 [`STATEMENT_TIMEOUT`] 内没有完成。
    TimedOut,
    /// 其他错误，以运维人员读到的形式表示。
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => formatter.write_str("a row with the same key exists"),
            Self::TimedOut => write!(formatter, "took longer than {} seconds", STATEMENT_TIMEOUT.as_secs()),
            Self::Other(error) => formatter.write_str(error),
        }
    }
}

impl From<Failure> for String {
    fn from(failure: Failure) -> Self {
        failure.to_string()
    }
}

impl From<tokio_postgres::Error> for Failure {
    fn from(error: tokio_postgres::Error) -> Self {
        if error.code() == Some(&SqlState::UNIQUE_VIOLATION) {
            return Self::Duplicate;
        }
        match error.as_db_error() {
            // 服务端自己的原话；客户端的错误只说明它来自服务端。
            Some(db) => Self::Other(format!("{} ({})", db.message(), db.code().code())),
            // 客户端当时在做什么，以及错误来源：失败的原因。
            None => Self::Other(format!("{:#}", anyhow::Error::new(error))),
        }
    }
}

impl Database {
    /// 按 `config` 连接，并创建缺少的表。TLS 按其 `sslmode`，使用系统的信任库。
    ///
    /// 数据库连不上或拒绝凭据，以及表的版本是本程序不认识的时失败。
    pub(crate) async fn connect(mut config: Config) -> Result<Arc<Self>, String> {
        config.connect_timeout(CONNECT_TIMEOUT).keepalives_idle(KEEPALIVE_IDLE);
        let database = Arc::new(Self {
            config,
            tls: tls()?,
            client: Mutex::new(None),
            term: OnceLock::new(),
        });
        let client = timed(database.client())
            .await
            .map_err(|failure| format!("cannot connect to Postgres: {failure}"))?;
        timed(schema::make(&client))
            .await
            .map_err(|failure| format!("cannot set up the tables in Postgres: {failure}"))?;
        Ok(database)
    }

    /// 执行 `statement`（某个存储的写入），参数为 `params`，最后加上本进程为主的任期，语句用
    /// `zx_im_fence($n)` 检查它，`n` 为 `params` 的个数加一；返回它改动的行数。
    /// 本进程还没有成为主，或现在由另一个副本为主时报错。
    async fn write(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Failure> {
        let term = self
            .term
            .get()
            .ok_or_else(|| Failure::Other("this replica does not lead".into()))?;
        let mut all = params.to_vec();
        all.push(term);
        self.execute(statement, &all).await
    }

    /// 从现在起在任期 `term` 中为主：写入检查的就是它。进程已经为主过时失败。
    fn lead_in(&self, term: i64) -> Result<(), Failure> {
        self.term
            .set(term)
            .map_err(|_| Failure::Other("this replica leads already".into()))
    }

    /// 以 `params` 执行 `statement`：返回它改动的行数。
    async fn execute(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Failure> {
        self.answered(async {
            let client = self.client().await?;
            Ok(client.execute(statement, params).await?)
        })
        .await
    }

    /// 以 `params` 执行 `statement`：返回它返回的行。
    async fn query(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Failure> {
        self.answered(async {
            let client = self.client().await?;
            Ok(client.query(statement, params).await?)
        })
        .await
    }

    /// 在时限内执行 `statement`，它用共用的连接。超时后不再用这个连接，下一条语句重新连接：
    /// 它可能早已断开而没有人知道，继续用它，之后的每条语句也都等到超时。
    async fn answered<T>(&self, statement: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
        let result = timed(statement).await;
        if matches!(result, Err(Failure::TimedOut)) {
            *self.client.lock().await = None;
        }
        result
    }

    /// 已打开连接的客户端：现有的那个；上一个已断开时新建一个。
    async fn client(&self) -> Result<Arc<Client>, Failure> {
        let mut held = self.client.lock().await;
        if let Some(client) = held.as_ref().filter(|client| !client.is_closed()) {
            return Ok(Arc::clone(client));
        }
        let (client, connection) = self.config.connect(self.tls.clone()).await?;
        // 它承载客户端的语句，直到客户端被丢弃或服务端断开；之后关闭客户端，下一条语句重新连接。
        // 结束它的原因由那条语句报告。
        tokio::spawn(connection);
        let client = Arc::new(client);
        *held = Some(Arc::clone(&client));
        Ok(client)
    }
}

/// 使用系统信任库的 TLS，与程序的 HTTPS 一样，基于 aws-lc-rs：构建中唯一的加密 provider（规则
/// 07），显式指定，而不是交给进程的默认值。
fn tls() -> Result<MakeRustlsConnect, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(BuilderVerifierExt::with_platform_verifier)
        .map_err(|error| format!("cannot set up TLS for Postgres: {error}"))?
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

/// 在 [`STATEMENT_TIMEOUT`] 内执行 `statement`。
async fn timed<T>(statement: impl Future<Output = Result<T, Failure>>) -> Result<T, Failure> {
    tokio::time::timeout(STATEMENT_TIMEOUT, statement)
        .await
        .unwrap_or(Err(Failure::TimedOut))
}

/// 当前时间，以自 Unix 纪元以来的毫秒数表示，与表中保存的形式一致。
fn now_ms() -> i64 {
    // 超出 i64 毫秒（约 2.9 亿年后）时停在最大值。
    i64::try_from(zx_util::time::now_ms()).unwrap_or(i64::MAX)
}

/// 把 `value` 作为 `BIGINT` 列的值，该列最多存到 `i64`。
fn bigint(value: u64, what: &str) -> Result<i64, Failure> {
    i64::try_from(value).map_err(|_| Failure::Other(format!("{what} {value} is beyond what the database keeps")))
}

#[cfg(test)]
mod tests {
    use std::pin::pin;

    use super::test_support::database;

    #[tokio::test]
    async fn a_connection_that_no_longer_answers_is_replaced() {
        let Some(database) = database().await else {
            return;
        };
        let stuck = database.client().await.unwrap();
        // 这个连接上之后的语句都排在它后面得不到回应，像发往一个已断开、却没有人知道的连接。
        let mut sleeping = pin!(stuck.batch_execute("SELECT pg_sleep(60)"));
        assert!(futures::poll!(&mut sleeping).is_pending());

        // 暂停的时钟在没有事可做时自己推进，超时立即到来。
        tokio::time::pause();
        let unanswered = database.query("SELECT 1", &[]).await.unwrap_err();
        tokio::time::resume();

        assert_eq!(unanswered.to_string(), "took longer than 25 seconds");
        assert_eq!(database.query("SELECT 1", &[]).await.unwrap().len(), 1);
    }
}
