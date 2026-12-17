//! 程序在哪里保存比进程存续更久的东西，按 `[sessions]` 所写：会话、进行中的运行的状态、backlog，在
//! Postgres 中还有每天的用量。目录里的文件服务一个进程；Postgres 服务一个部署的各副本，
//! 其中一个为主并服务，其余等待（D44）。

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;
use zx_app::SessionPlace;
use zx_util::fs::create_private_dir;
#[cfg(feature = "postgres")]
use zx_util::stdio::eprint_line;

use super::config_file::SessionsIn;
use crate::backlog::BacklogFiles;
#[cfg(feature = "postgres")]
use crate::postgres::{self, Database, Pace, PostgresBacklog, PostgresSessions, PostgresStatuses, PostgresUsage};
use crate::server::StatusFiles;
use crate::{Backlog, StatusStore, UsageStore};

/// 让本进程失去主的身份的东西，失去时带上原因：对文件而言永不发生。
pub(super) type LeadLost = Pin<Box<dyn Future<Output = String> + Send>>;

/// 在会话目录下：进行中的运行的状态（`StatusFiles`），以及已收到、
/// 尚未处理的消息（`BacklogFiles`）。开头的点把它们与会话的目录区分开，后者的名字以 `--` 开头。
const RUNNING_DIR: &str = ".running";
const BACKLOG_DIR: &str = ".backlog";

/// 已打开的各存储。
pub(super) struct Stores {
    /// agent 存放会话的地方。
    pub(super) place: SessionPlace,
    pub(super) statuses: Arc<dyn StatusStore>,
    pub(super) backlog: Arc<dyn Backlog>,
    /// 每天的用量；用目录时为 `None`，重启后当天从零开始计。
    pub(super) usage_store: Option<Arc<dyn UsageStore>>,
    /// 它们在哪里，按启动行的写法：目录，或 Postgres（不带连接串，因为其中可能有密码）。
    pub(super) shown: String,
    pub(super) leadership: Leadership,
}

/// 本进程何时可以服务：用文件时立即可以，文件只由一个进程使用；用 Postgres 时，成为主之后。
pub(super) struct Leadership {
    #[cfg(feature = "postgres")]
    database: Option<Arc<Database>>,
}

impl Leadership {
    /// 等待轮到本进程服务，等待时和成为主时在 stderr 上说明：返回会让它失去主的身份的东西，`cancel`
    /// 先到时返回 `None`。连不上数据库时失败。
    #[cfg(feature = "postgres")]
    pub(super) async fn take(&self, cancel: &CancellationToken) -> Result<Option<LeadLost>> {
        let Some(database) = &self.database else {
            return Ok(Some(never_lost()));
        };
        let waiting = || eprint_line("[im] another replica leads; this one waits to take over");
        let Some(mut lead) = postgres::lead(database, Pace::default(), cancel, waiting)
            .await
            .map_err(anyhow::Error::msg)?
        else {
            return Ok(None);
        };
        eprint_line(&format!("[im] leading, term {}", lead.term()));
        Ok(Some(Box::pin(async move { lead.lost().await })))
    }

    /// 立即服务：文件只属于一个进程。
    #[cfg(not(feature = "postgres"))]
    pub(super) async fn take(&self, _cancel: &CancellationToken) -> Result<Option<LeadLost>> {
        Ok(Some(never_lost()))
    }
}

/// 使用文件的进程主的身份，永不丢失。
fn never_lost() -> LeadLost {
    Box::pin(std::future::pending())
}

/// 在 `sessions` 指定的地方打开各存储。无法创建或连接时失败。
pub(super) async fn open(sessions: &SessionsIn) -> Result<Stores> {
    match sessions {
        SessionsIn::Dir(dir) => in_directory(dir),
        SessionsIn::Postgres { url } => in_postgres(url).await,
    }
}

/// 会话目录 `dir` 中的各存储，创建为只有本用户能读，与会话文件一样。这是启动时的写入；
/// 此时还没有并发运行的东西。
fn in_directory(dir: &Path) -> Result<Stores> {
    create_private_dir(dir).with_context(|| format!("cannot create the session directory {}", dir.display()))?;
    let running = dir.join(RUNNING_DIR);
    let statuses = StatusFiles::open(&running).with_context(|| format!("cannot create {}", running.display()))?;
    let backlog_dir = dir.join(BACKLOG_DIR);
    let backlog = BacklogFiles::open(&backlog_dir)
        .with_context(|| format!("cannot create the backlog {}", backlog_dir.display()))?;
    Ok(Stores {
        place: SessionPlace::directory(dir),
        statuses: Arc::new(statuses),
        backlog: Arc::new(backlog),
        usage_store: None,
        shown: dir.display().to_string(),
        leadership: Leadership {
            #[cfg(feature = "postgres")]
            database: None,
        },
    })
}

/// 连接串为 `url` 的 Postgres 中的各存储，缺少的表会被建好。
#[cfg(feature = "postgres")]
async fn in_postgres(url: &str) -> Result<Stores> {
    let database = Database::open(connection(url)?).await.map_err(anyhow::Error::msg)?;
    Ok(Stores {
        place: SessionPlace::from_store(Arc::new(PostgresSessions::new(Arc::clone(&database)))),
        statuses: Arc::new(PostgresStatuses::new(Arc::clone(&database))),
        backlog: Arc::new(PostgresBacklog::new(Arc::clone(&database))),
        usage_store: Some(Arc::new(PostgresUsage::new(Arc::clone(&database)))),
        shown: "Postgres".into(),
        leadership: Leadership {
            database: Some(database),
        },
    })
}

/// `url` 描述的连接。错误只说明哪里不对，从不包含这个值，因为其中可能有密码：
/// 客户端会指出无效的选项名，或最多一个出乎意料的字符。
#[cfg(feature = "postgres")]
fn connection(url: &str) -> Result<tokio_postgres::Config> {
    url.parse()
        .context("sessions.postgresUrl holds no connection string of Postgres")
}

#[cfg(not(feature = "postgres"))]
async fn in_postgres(_url: &str) -> Result<Stores> {
    anyhow::bail!("sessions.postgresUrl: this build of zx-im has no Postgres; build it with the feature `postgres`")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn only_the_owner_may_list_the_session_directories() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        let stores = open(&SessionsIn::Dir(sessions.clone())).await.unwrap();
        assert_eq!(stores.shown, sessions.display().to_string());
        assert!(stores.usage_store.is_none());
        for path in [&sessions, &sessions.join(RUNNING_DIR), &sessions.join(BACKLOG_DIR)] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", path.display());
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_connection_string_that_is_not_one_is_refused_without_its_value() {
        let url = "postgres://zx:secret@db.internal:port/zx";
        let error = format!("{:#}", connection(url).unwrap_err());
        assert_eq!(
            error,
            "sessions.postgresUrl holds no connection string of Postgres: invalid connection string: invalid value for option `port`"
        );
        assert!(connection("postgres://zx:secret@db.internal:5432/zx").is_ok());
    }

    #[cfg(not(feature = "postgres"))]
    #[tokio::test]
    async fn a_build_without_postgres_refuses_it_by_name() {
        let error = open(&SessionsIn::Postgres {
            url: "postgres://db".into(),
        })
        .await
        .err()
        .unwrap();
        assert!(error.to_string().contains("feature `postgres`"), "{error}");
    }
}
