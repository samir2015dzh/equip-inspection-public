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
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    /// 版本号
    pub version: i64,
    /// 说明（给人看）
    pub name: &'static str,
    /// SQL 脚本（可含多条语句）
    pub sql: &'static str,
}

/// 打开（不存在则创建）一个库：WAL 模式（读写互不阻塞）、外键约束、写锁等待。
/// 默认 `synchronous=NORMAL`：保证断电不坏库，但不保证刚提交的事务宿主机断电后仍在；
/// 需要「收妥即断电不丢」的库（如采集端本机库，#26 / #2 口径）请用 [`open_durable`]。
pub fn open(path: &Path) -> anyhow::Result<Connection> {
    open_with_synchronous(path, "NORMAL")
}

/// 打开（不存在则创建）一个强持久库：`WAL + synchronous=FULL`（#26 问题①，#2「收妥才许显示提交成功」口径）。
/// WAL 模式下 `NORMAL` 只在 checkpoint 时刷盘，宿主机突然断电可能丢失已返回成功的最近事务；
/// `FULL` 每次提交都把 WAL 同步落盘，确保操作者看到提交成功、草稿清空后，即使宿主机断电记录与打包任务仍在库里。
pub fn open_durable(path: &Path) -> anyhow::Result<Connection> {
    open_with_synchronous(path, "FULL")
}

fn open_with_synchronous(path: &Path, synchronous: &str) -> anyhow::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("建数据目录 {}", parent.display()))?;
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("打开数据库 {}", path.display()))?;
    connection.busy_timeout(LOCK_WAIT)?;
    set_wal_with_retry(&connection)?;
    connection.pragma_update(None, "synchronous", synchronous)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    Ok(connection)
}

/// SQLite 写事务统一入口（`BEGIN IMMEDIATE`，#28② / #34① / #37 借鉴 trier-os）：
/// 事务开头即申请写锁并按 `busy_timeout` 排队，避免 DEFERRED 事务「先读后写升级写锁」时绕过等待直接报 SQLITE_BUSY。
pub fn write_tx<T, E>(
    connection: &mut Connection,
    work: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let value = work(&transaction)?;
    transaction.commit()?;
    Ok(value)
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

/// 计算单条迁移 SQL 文本的 SHA-256 十六进制校验和（与主系统 PostgreSQL 迁移同口径，#33）。
pub fn migration_checksum(sql: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(sql.as_bytes()))
}

/// 检查 `schema_migrations` 表是否已有 `checksum` 列（兼容 #33 之前创建的存量 SQLite 库）。
fn has_checksum_column(connection: &Connection) -> rusqlite::Result<bool> {
    let mut stmt = connection.prepare("PRAGMA table_info(schema_migrations)")?;
    let names: Vec<String> = stmt.query_map([], |row| row.get::<_, String>(1))?.collect::<Result<_, _>>()?;
    Ok(names.iter().any(|n| n == "checksum"))
}

/// 按迁移清单把库升级到最新，返回本次执行的迁移条数。
///
/// 防护口径（#33，与主系统 PostgreSQL 迁移 `ei_main::pg::migrate` 对齐）：
///   1. 首次创建 `schema_migrations` 即带 `checksum` 列；#33 之前的存量库自动补列并回填当前清单校验和；
///   2. 库里已执行的版本不在当前清单里（程序比库旧）→ 拒绝启动；
///   3. 已执行版本的校验和与当前清单 SQL 不一致（已发布迁移被改写）→ 拒绝启动。
pub fn migrate(connection: &mut Connection, migrations: &[Migration]) -> anyhow::Result<usize> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations(
            version INTEGER PRIMARY KEY,          -- 迁移版本号
            name TEXT NOT NULL,                   -- 说明
            checksum TEXT NOT NULL DEFAULT '',    -- 迁移 SQL 文本的 SHA-256（#33：已发布条目被改过即拒绝启动）
            applied_at TEXT NOT NULL              -- 执行时刻（UTC）
        );",
    )?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if !has_checksum_column(&transaction)? {
        transaction.execute_batch("ALTER TABLE schema_migrations ADD COLUMN checksum TEXT NOT NULL DEFAULT '';")?;
    }
    let existing: Vec<(i64, String)> = {
        let mut stmt = transaction.prepare("SELECT version, checksum FROM schema_migrations ORDER BY version")?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?
    };
    let mut done = Vec::with_capacity(existing.len());
    for (version, stored) in existing {
        let Some(migration) = migrations.iter().find(|m| m.version == version) else {
            anyhow::bail!("库里已执行的迁移第 {version} 版不在本程序的迁移清单里（程序版本比库旧？），拒绝启动");
        };
        let expected = migration_checksum(migration.sql);
        if stored.is_empty() {
            // 兼容 #33 之前的存量库：首次升级补填校验和，此后即受防改写保护
            transaction.execute(
                "UPDATE schema_migrations SET checksum=? WHERE version=?",
                rusqlite::params![expected, version],
            )?;
        } else {
            anyhow::ensure!(
                stored == expected,
                "迁移第 {version} 版（{}）的 SQL 与执行时不一致（库里校验和 {stored}，程序里 {expected}）：已发布的迁移不许改写，拒绝启动",
                migration.name
            );
        }
        done.push(version);
    }
    let mut applied = 0;
    for migration in migrations {
        if done.contains(&migration.version) {
            continue;
        }
        transaction
            .execute_batch(migration.sql)
            .with_context(|| format!("执行迁移 {}（{}）", migration.version, migration.name))?;
        transaction.execute(
            "INSERT INTO schema_migrations(version, name, checksum, applied_at) VALUES (?,?,?,?)",
            rusqlite::params![
                migration.version,
                migration.name,
                migration_checksum(migration.sql),
                chrono::Utc::now().to_rfc3339()
            ],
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

    #[test]
    fn 强持久连接开启synchronous_full且写事务可用() {
        let dir = tempfile::tempdir().expect("临时目录");
        let path = dir.path().join("durable.db");
        let mut conn = open_durable(&path).expect("强持久打开");
        let sync_mode: i64 = conn.pragma_query_value(None, "synchronous", |row| row.get(0)).expect("查 synchronous");
        // SQLite PRAGMA synchronous: 0=OFF, 1=NORMAL, 2=FULL, 3=EXTRA
        assert_eq!(sync_mode, 2, "open_durable 必须使用 synchronous=FULL");
        migrate(&mut conn, MIGRATIONS).expect("迁移");
        write_tx(&mut conn, |tx| -> anyhow::Result<()> {
            tx.execute("INSERT INTO t(v, w) VALUES ('x','y')", [])?;
            Ok(())
        })
        .expect("IMMEDIATE 写事务");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0)).expect("计数");
        assert_eq!(count, 1);
    }

    #[test]
    fn t33_迁移校验和防改写与存量库回填与拒绝旧程序开新库() {
        let dir = tempfile::tempdir().expect("临时目录");
        // 1. 正常迁移会写入 SHA-256 校验和；改动已发布 SQL 必须被拒
        let path = dir.path().join("checked.db");
        let mut conn = open(&path).expect("打开");
        assert_eq!(migrate(&mut conn, MIGRATIONS).expect("首次迁移"), 2);
        let stored: String = conn
            .query_row("SELECT checksum FROM schema_migrations WHERE version=1", [], |r| r.get(0))
            .expect("读校验和");
        assert_eq!(stored, migration_checksum(MIGRATIONS[0].sql));

        let tampered = &[
            Migration { version: 1, name: "建表", sql: "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT NOT NULL);" },
            MIGRATIONS[1],
        ];
        let err = migrate(&mut conn, tampered).expect_err("改写已发布迁移必须报错");
        assert!(err.to_string().contains("已发布的迁移不许改写"), "错误信息：{err}");

        // 2. 旧程序（清单缺少库里已有的第 2 版）开新库必须拒绝
        let err_old_bin = migrate(&mut conn, &MIGRATIONS[..1]).expect_err("程序比库旧必须拒绝");
        assert!(err_old_bin.to_string().contains("不在本程序的迁移清单里"), "错误信息：{err_old_bin}");

        // 3. #33 之前的存量库（无 checksum 列）首次升级自动补列回填，再被改写仍能拦住
        let legacy_path = dir.path().join("legacy.db");
        let mut legacy = open(&legacy_path).expect("打开存量库");
        legacy
            .execute_batch(
                "CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL);
                 CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
                 INSERT INTO schema_migrations(version, name, applied_at) VALUES (1, '建表', '2026-01-01T00:00:00Z');",
            )
            .expect("构造存量库");
        assert_eq!(migrate(&mut legacy, MIGRATIONS).expect("存量库升级应补列并只执行第 2 版"), 1);
        let backfilled: String = legacy
            .query_row("SELECT checksum FROM schema_migrations WHERE version=1", [], |r| r.get(0))
            .expect("读回填校验和");
        assert_eq!(backfilled, migration_checksum(MIGRATIONS[0].sql));
        assert!(migrate(&mut legacy, tampered).is_err(), "回填后若被改写应立即报错");
    }
}
