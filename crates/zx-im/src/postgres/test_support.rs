//! 各存储的测试共用的部分：每个测试一个数据库，放在它自己的 schema 里，以及它的更多副本。

use std::sync::Arc;

use tokio_postgres::{Config, NoTls};
use zx_util::random::random_u64;

use super::Database;

/// 指定测试所用 Postgres 的变量；没有它时测试跳过。
const URL_VAR: &str = "ZX_TEST_POSTGRES_URL";

/// `ZX_TEST_POSTGRES_URL` 处的数据库，放在它自己的新 schema 里，表已建好；
/// 它还没有在任何任期内为主。变量没有设置时为 `None`，并在 stderr 上说明。
pub(super) async fn database() -> Option<Arc<Database>> {
    let Some(url) = std::env::var(URL_VAR).ok().filter(|url| !url.is_empty()) else {
        eprintln!("{URL_VAR} is not set: this test of the Postgres stores is skipped");
        return None;
    };
    let mut config: Config = url.parse().expect("ZX_TEST_POSTGRES_URL is a connection string");
    let schema = format!("zx_test_{:016x}", random_u64());
    let (client, connection) = config.connect(NoTls).await.expect("the test database answers");
    tokio::spawn(connection);
    client
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .expect("a schema can be made");
    config.options(format!("-c search_path={schema}"));
    Some(Database::connect(config).await.expect("the tables are made"))
}

/// 同 [`database`]，但在它自己的一个任期内为主，这样它的写入能通过。它不持锁：
/// 各存储的测试只需要任期。
pub(super) async fn leading() -> Option<Arc<Database>> {
    let database = database().await?;
    let client = database.client().await.unwrap();
    let row = client
        .query_one("UPDATE zx_im_leader SET term = term + 1 RETURNING term", &[])
        .await
        .unwrap();
    database.lead_in(row.get(0)).unwrap();
    Some(database)
}

/// `database` 所服务的部署的另一个副本：同样的表，经它自己的连接访问，还没有在任何任期内为主。
pub(super) async fn replica(database: &Database) -> Arc<Database> {
    Database::connect(database.config.clone())
        .await
        .expect("the tables are there")
}
