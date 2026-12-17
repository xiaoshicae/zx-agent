//! 表，在程序启动时创建：创建它知道的版本的表，只建一次，期间持有一个锁，
//! 同时启动的其他副本会等待这个锁。

use tokio_postgres::Client;
use zx_util::random::random_u64;

use super::Failure;

/// 本程序创建与读取的表的版本。
const VERSION: i32 = 3;
/// 启动时创建表期间持有的 advisory lock：“zx-im”与 1，其他程序不太可能用这个 key。
const MAKING: i64 = 0x7a78_2d69_6d01;
/// 被 [`fence`] 的检查拒绝的写入的 SQLSTATE：自成一类，这样不会把 Postgres 的任何错误误认为它。
pub(super) const FENCED: &str = "ZXI01";

/// 版本 3 的表。JSON 文本按程序写入的原样保存；时间为自 Unix 纪元以来的毫秒数。
const TABLES: &str = "
-- Who leads: the term of the replica that leads, raised as each takes the lead, and the key of
-- the advisory lock that the replicas of this deployment contend for. One row.
CREATE TABLE zx_im_leader (
    one BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (one),
    term BIGINT NOT NULL,
    lock_key BIGINT NOT NULL
);
CREATE TABLE zx_im_sessions (
    id TEXT PRIMARY KEY,
    -- The header, as JSON.
    header TEXT NOT NULL,
    -- The header's, for the listings that ask for them.
    cwd TEXT NOT NULL,
    labels JSONB NOT NULL
);
CREATE TABLE zx_im_records (
    session_id TEXT NOT NULL REFERENCES zx_im_sessions (id),
    seq BIGINT NOT NULL,
    -- The record, as JSON: a line of a session file.
    record TEXT NOT NULL,
    -- One record per seq: a second writer's append fails.
    PRIMARY KEY (session_id, seq)
);
CREATE TABLE zx_im_backlog (
    platform TEXT NOT NULL,
    chat TEXT NOT NULL,
    message TEXT NOT NULL,
    -- What the server keeps of the message; emptied once it is handled.
    record TEXT NOT NULL,
    -- NULL while the message is pending.
    completed_ms BIGINT,
    kept_order BIGSERIAL,
    PRIMARY KEY (platform, chat, message)
);
CREATE INDEX zx_im_backlog_completed ON zx_im_backlog (completed_ms);
CREATE TABLE zx_im_statuses (
    platform TEXT NOT NULL,
    -- The status message: the chat it was posted in, its thread there, NULL for none, and
    -- its ID.
    status_chat TEXT NOT NULL,
    status_thread TEXT,
    status_id TEXT NOT NULL,
    -- The conversation of the run: its chat, and its thread, NULL for a direct chat.
    chat TEXT NOT NULL,
    thread TEXT,
    kept_order BIGSERIAL,
    PRIMARY KEY (platform, status_chat, status_id)
);
CREATE TABLE zx_im_usage (
    -- Days since 1970-01-01, UTC.
    day BIGINT NOT NULL,
    platform TEXT NOT NULL,
    chat TEXT NOT NULL,
    tokens BIGINT NOT NULL,
    cost DOUBLE PRECISION NOT NULL,
    PRIMARY KEY (day, platform, chat)
);
";

/// 存储每次写入的检查，随表一起创建：`expected` 是当前任期时返回 true，
/// 并持有任期所在的行直到写入的事务结束，这样成为主的副本要等写入完成后才能提高任期；
/// 另一个任期开始后报错，SQLSTATE 为 [`FENCED`]。
fn fence() -> String {
    format!(
        "CREATE FUNCTION zx_im_fence(expected BIGINT) RETURNS BOOLEAN LANGUAGE plpgsql AS $fence$
BEGIN
    PERFORM 1 FROM zx_im_leader WHERE term = expected FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'another replica leads now' USING ERRCODE = '{FENCED}';
    END IF;
    RETURN TRUE;
END
$fence$;"
    )
}

/// 创建缺少的表，期间持有 [`MAKING`]；若另一个副本持有它则等待。数据库中的表是另一个版本时失败。
pub(super) async fn make(client: &Client) -> Result<(), Failure> {
    client.execute("SELECT pg_advisory_lock($1)", &[&MAKING]).await?;
    let made = make_while_locked(client).await;
    // 锁反正会随连接释放；在那之前主动释放它。
    let unlocked = client.execute("SELECT pg_advisory_unlock($1)", &[&MAKING]).await;
    made?;
    Ok(unlocked.map(drop)?)
}

/// [`VERSION`] 的表：没有时创建，已是该版本时保留。
async fn make_while_locked(client: &Client) -> Result<(), Failure> {
    client
        .batch_execute("CREATE TABLE IF NOT EXISTS zx_im_schema (version INT NOT NULL)")
        .await?;
    let rows = client.query("SELECT version FROM zx_im_schema", &[]).await?;
    let version: Option<i32> = match rows.first() {
        Some(row) => Some(row.try_get(0)?),
        None => None,
    };
    match version {
        Some(VERSION) => Ok(()),
        Some(other) => Err(Failure::Other(format!(
            "they are of version {other}, and this zx-im knows version {VERSION}: use the zx-im that made them, or another database"
        ))),
        None => {
            // 本部署自己的锁：任何 key 都行，63 个随机位放得进 i64。
            let lock_key = i64::try_from(random_u64() >> 1).expect("63 bits fit in an i64");
            // 一个事务：要么所有表连同版本号都建好，要么一张也不建。
            let tables = format!(
                "BEGIN; {TABLES} {fence} INSERT INTO zx_im_leader (term, lock_key) VALUES (0, {lock_key}); \
                 INSERT INTO zx_im_schema (version) VALUES ({VERSION}); COMMIT;",
                fence = fence()
            );
            Ok(client.batch_execute(&tables).await?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::database;

    #[tokio::test]
    async fn the_tables_are_made_once_and_another_version_is_refused() {
        let Some(database) = database().await else {
            return;
        };
        let client = database.client().await.unwrap();
        // 打开数据库时已经建好了：再建一次不改变它们。
        super::make(&client).await.unwrap();
        let version = client.query("SELECT version FROM zx_im_schema", &[]).await.unwrap();
        assert_eq!(version.len(), 1);
        client
            .execute("UPDATE zx_im_schema SET version = 99", &[])
            .await
            .unwrap();
        let error = super::make(&client).await.unwrap_err().to_string();
        let expected = format!(
            "they are of version 99, and this zx-im knows version {}",
            super::VERSION
        );
        assert!(error.starts_with(&expected), "{error}");
    }
}
