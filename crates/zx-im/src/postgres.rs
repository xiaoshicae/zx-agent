//! Postgres，程序在这里保存各副本共用的数据（D44）：会话、backlog、运行的状态，以及每天的工作用量，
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
//! [`TranscriptStore`]: zx_agent::transcript::TranscriptStore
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

pub(crate) use self::backlog::PostgresBacklog;
pub(crate) use self::leader::{Pace, lead};
pub(crate) use self::sessions::PostgresSessions;
pub(crate) use self::statuses::PostgresStatuses;
pub(crate) use self::usage::PostgresUsage;

/// 连接最多可用的时长。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 一条语句最多可用的时长，包括连接：回应更慢的数据库视为失败，而不是让对话一直等着。
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);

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
pub(crate) enum Failure {
    /// 已有键相同的行：这条语句本会覆盖它。
    Duplicate,
    /// 现在由另一个副本为主：本副本的任期已结束，其写入被拒绝。
    Fenced,
    /// 其他错误，以运维人员读到的形式表示。
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => formatter.write_str("a row with the same key exists"),
            Self::Fenced => formatter.write_str("another replica leads now"),
            Self::Other(error) => formatter.write_str(error),
        }
    }
}

impl From<tokio_postgres::Error> for Failure {
    fn from(error: tokio_postgres::Error) -> Self {
        if error.code() == Some(&SqlState::UNIQUE_VIOLATION) {
            return Self::Duplicate;
        }
        if error.code().map(SqlState::code) == Some(schema::FENCED) {
            return Self::Fenced;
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
    pub(crate) async fn open(mut config: Config) -> Result<Arc<Self>, String> {
        config.connect_timeout(CONNECT_TIMEOUT);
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
    /// 现在由另一个副本为主时返回 [`Failure::Fenced`]，本进程成为主之前调用则报错。
    pub(crate) async fn write(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Failure> {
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
    pub(crate) async fn execute(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64, Failure> {
        timed(async {
            let client = self.client().await?;
            Ok(client.execute(statement, params).await?)
        })
        .await
    }

    /// 以 `params` 执行 `statement`：返回它返回的行。
    pub(crate) async fn query(&self, statement: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, Failure> {
        timed(async {
            let client = self.client().await?;
            Ok(client.query(statement, params).await?)
        })
        .await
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
    match tokio::time::timeout(STATEMENT_TIMEOUT, statement).await {
        Ok(result) => result,
        Err(_) => Err(Failure::Other(format!(
            "took longer than {} seconds",
            STATEMENT_TIMEOUT.as_secs()
        ))),
    }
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
