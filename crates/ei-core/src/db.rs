//! SQLite 连接与 schema 迁移机制（双端共用）。
//!
//! 在双端架构里的位置：采集端（collector.db）与主系统（main.db、fingerprints.db）各自一个库，
//! 都经这里打开连接、按各自的迁移清单升级表结构。网页进程与后台进程可能同时启动，迁移用写锁串行。
//!
//! 迁移口径（#18 一期：库 schema 按口径重新落，不兼容 Python 版旧演示库）：
//!   - 每端维护一份按版本号递增的迁移清单（`Migration`），已执行的记在 schema_migrations 表；
//!   - 启动时在 `BEGIN IMMEDIATE` 写事务里逐条补执行尚未执行的迁移，两个进程同时启动也只会执行一次；
//!   - 迁移只追加、不改写已发布的条目（改表结构就加一条新迁移）。

use anyhow::Context;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::time::Duration;

/// 写锁等待上限：网页与后台进程共用一个库，偶发的写锁竞争等这么久再报错（足够覆盖一次导入事务）。
pub const LOCK_WAIT: Duration = Duration::from_secs(30);

/// 一条迁移：版本号（递增、不复用）、说明、SQL 脚本。
pub struct Migration {
    /// 版本号
    pub version: i64,
    /// 说明（给人看）
    pub name: &'static str,
    /// SQL 脚本（可含多条语句）
    pub sql: &'static str,
}

/// 打开（不存在则创建）一个库：WAL 模式（读写互不阻塞）、外键约束、写锁等待。
pub fn open(path: &Path) -> anyhow::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("建数据目录 {}", parent.display()))?;
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开数据库 {}", path.display()))?;
    connection.busy_timeout(LOCK_WAIT)?;
    // WAL：网页读与后台写互不阻塞；synchronous=NORMAL 在 WAL 下仍保证提交后断电不坏库
    set_wal_with_retry(&connection)?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    Ok(connection)
}

/// 切换到 WAL 模式，遇「库被锁」按短间隔重试，总等待不超过 LOCK_WAIT。
/// 为什么不能只靠 busy_timeout：新库第一次切 WAL 需要独占锁，两个进程（如网页进程与后台进程）同时首次打开同一个库时，
/// SQLite 为避免死锁会直接返回 SQLITE_BUSY、不进入等待，后启动的进程就会在启动阶段报「database is locked」退出。
/// WAL 设置是持久的，切过一次以后再打开只是确认，不再需要独占锁。
fn set_wal_with_retry(connection: &Connection) -> anyhow::Result<()> {
    /// 两次重试之间的间隔
    const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
    let started = std::time::Instant::now();
    loop {
        match connection.pragma_update(None, "journal_mode", "WAL") {
            Ok(()) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(error, _))
                if matches!(error.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) && started.elapsed() < LOCK_WAIT =>
            {
                std::thread::sleep(RETRY_INTERVAL);
            }
            Err(error) => return Err(anyhow::Error::from(error).context("切换 WAL 模式")),
        }
    }
}

/// 按迁移清单把库升级到最新，返回本次执行的迁移条数。
pub fn migrate(connection: &mut Connection, migrations: &[Migration]) -> anyhow::Result<usize> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations(
            version INTEGER PRIMARY KEY,   -- 迁移版本号
            name TEXT NOT NULL,            -- 说明
            applied_at TEXT NOT NULL       -- 执行时刻（UTC）
        );",
    )?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut applied = 0;
    for migration in migrations {
        let done: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM schema_migrations WHERE version=?)",
            [migration.version],
            |row| row.get(0),
        )?;
        if done {
            continue;
        }
        transaction
            .execute_batch(migration.sql)
            .with_context(|| format!("执行迁移 {}（{}）", migration.version, migration.name))?;
        transaction.execute(
            "INSERT INTO schema_migrations(version, name, applied_at) VALUES (?,?,?)",
            rusqlite::params![migration.version, migration.name, chrono::Utc::now().to_rfc3339()],
        )?;
        applied += 1;
    }
    transaction.commit()?;
    Ok(applied)
}

/// 取一列可空文本的便捷函数（查询单值，没有行返回 None）。
pub fn optional_text(connection: &Connection, sql: &str, params: impl rusqlite::Params) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension;
    connection.query_row(sql, params, |row| row.get::<_, Option<String>>(0)).optional().map(|v| v.flatten())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIGRATIONS: &[Migration] = &[
        Migration { version: 1, name: "建表", sql: "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);" },
        Migration { version: 2, name: "加列", sql: "ALTER TABLE t ADD COLUMN w TEXT;" },
    ];

    #[test]
    fn 迁移只执行一次() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("x.db");
        let mut first = open(&path).expect("打开");
        assert_eq!(migrate(&mut first, MIGRATIONS).expect("迁移"), 2);
        let mut second = open(&path).expect("打开");
        assert_eq!(migrate(&mut second, MIGRATIONS).expect("迁移"), 0);
        second.execute("INSERT INTO t(v, w) VALUES ('a','b')", []).expect("新列可用");
    }
}
