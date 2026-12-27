//! PostgreSQL 表结构迁移（工单 #41；含 #33 已批准的迁移防篡改校验和）。
//!
//! 口径：
//!   - 迁移清单按版本号递增，只追加、不改写已发布的条目（改表结构就加一条新迁移）；
//!   - 每条迁移记 SQL 文本的 SHA-256 校验和；启动时逐条比对，已执行条目的 SQL 被改过（或库里有清单之外的版本）即拒绝启动并写明哪条；
//!   - 迁移在一个事务里执行，开头拿一把事务级咨询锁：网页进程、后台进程、命令行同时启动也只会有一个在迁，其余等它提交后发现已是最新；
//!   - 只由迁移账号执行；应用账号启动时只做 [`verify_schema`] 核对。

use anyhow::Context;
use postgres::{Client, GenericClient};
use sha2::{Digest, Sha256};

/// 一条迁移：版本号（递增、不复用）、说明、SQL 脚本（可含多条语句）。
pub struct PgMigration {
    /// 版本号
    pub version: i64,
    /// 说明（给人看）
    pub name: &'static str,
    /// SQL 脚本
    pub sql: &'static str,
}

/// 迁移用的咨询锁键（全库唯一；迁移与整库恢复（#44）共用，两者互斥）。
pub(crate) const MIGRATION_LOCK_KEY: i64 = 0x4549_4d49_4752_0001;

/// 第 1 版：基准表结构（2026-12-30 由原第 1–19 版压成一份，见 schema_v1.sql 文件头）。
const V1: &str = include_str!("schema_v1.sql");

/// 主系统 PostgreSQL 迁移清单。以后改表结构：新建 schema_v2.sql（文件头写工单号、为什么改、对已有数据的影响），
/// 在这里追加一条 `PgMigration { version: 2, name: "……（#N）", sql: V2 }`，再到 tests.rs 的 PINNED 里钉上校验和。
pub fn main_migrations() -> Vec<PgMigration> {
    vec![PgMigration { version: 1, name: "基准表结构", sql: V1 }]
}

/// 迁移 SQL 的校验和（SHA-256 十六进制）。
pub fn checksum(sql: &str) -> String {
    hex::encode(Sha256::digest(sql.as_bytes()))
}

const MIGRATIONS_TABLE: &str = "CREATE TABLE IF NOT EXISTS schema_migrations(
    version BIGINT PRIMARY KEY,           -- 迁移版本号
    name TEXT NOT NULL,                   -- 说明
    checksum TEXT NOT NULL,               -- 迁移 SQL 文本的 SHA-256，已发布条目被改过即拒绝启动
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
)";

fn applied(client: &mut impl postgres::GenericClient) -> anyhow::Result<Vec<(i64, String)>> {
    Ok(client
        .query("SELECT version, checksum FROM schema_migrations ORDER BY version", &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}

/// 比对库里已执行的条目与清单：清单外的版本、校验和不一致都报错，返回已执行的版本号。
fn check_applied(done: &[(i64, String)], migrations: &[PgMigration]) -> anyhow::Result<Vec<i64>> {
    for (version, stored) in done {
        let Some(migration) = migrations.iter().find(|m| m.version == *version) else {
            anyhow::bail!("库里已执行的迁移第 {version} 版不在本程序的迁移清单里（程序版本比库旧？），拒绝启动");
        };
        let expected = checksum(migration.sql);
        anyhow::ensure!(
            &expected == stored,
            "迁移第 {version} 版（{}）的 SQL 与执行时不一致（库里校验和 {stored}，程序里 {expected}）：已发布的迁移不许改写，拒绝启动",
            migration.name
        );
    }
    Ok(done.iter().map(|(version, _)| *version).collect())
}

/// 建库语句的后半截：按字节序排序、按 UTF-8 认字符。建库只有四处——deploy/postgres/bootstrap.sql、run_local.sh、测试夹具、冒烟，都用这一种写法。
///
/// 为什么要定死：业务日、时刻是定长文本，按字节序比较就是按先后；编号、名称的排序也按字节序，不随机器的区域设置变。
/// 整个库统一以后，SQL 里直接写列名就能走索引做范围查询，不必每处另写排序规则（漏写一处就悄悄变成整表扫）。
pub const DATABASE_LOCALE: &str = "TEMPLATE template0 ENCODING 'UTF8' LOCALE_PROVIDER libc LC_COLLATE 'C' LC_CTYPE 'C.UTF-8'";

/// 核对这个库确实按字节序排序（见 [`DATABASE_LOCALE`]）；建错了只能删库重建，所以建表之前就拦下。
fn ensure_byte_order(client: &mut impl GenericClient) -> anyhow::Result<()> {
    // 按字节序大写在小写前、横线在数字前；按语言习惯排的区域设置至少有一条相反
    let ok: bool = client.query_one("SELECT 'B' < 'a' AND 'M-2' < 'M1'", &[])?.get(0);
    anyhow::ensure!(ok, "这个库不是按字节序排序的，日期与编号的比较会出错：请删掉重建，建库语句见 deploy/postgres/bootstrap.sql（CREATE DATABASE … LC_COLLATE 'C'）");
    Ok(())
}

/// 按迁移清单把库升级到最新，返回本次执行的迁移条数。须用迁移账号（库的主人）连接。
pub fn migrate(client: &mut Client, migrations: &[PgMigration]) -> anyhow::Result<usize> {
    ensure_byte_order(client)?;
    let mut transaction = client.transaction()?;
    let count = migrate_in(&mut transaction, migrations)?;
    transaction.commit()?;
    if count > 0 {
        tracing::info!(count, "PostgreSQL 表结构迁移完成");
    }
    Ok(count)
}

/// 在调用方的事务里按迁移清单升级（不提交）：整库恢复（#44）在同一个事务里先重建到备份时的版本、装数、再迁到最新，
/// 中途任何一步失败整体回滚。须用迁移账号。
pub(crate) fn migrate_in(
    transaction: &mut postgres::Transaction<'_>,
    migrations: &[PgMigration],
) -> anyhow::Result<usize> {
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK_KEY])?;
    transaction.batch_execute(MIGRATIONS_TABLE)?;
    let done = check_applied(&applied(transaction)?, migrations)?;
    let mut count = 0;
    let mut ordered: Vec<&PgMigration> = migrations.iter().collect();
    ordered.sort_by_key(|m| m.version);
    for migration in ordered {
        if done.contains(&migration.version) {
            continue;
        }
        transaction
            .batch_execute(migration.sql)
            .with_context(|| format!("执行迁移第 {} 版（{}）", migration.version, migration.name))?;
        transaction.execute(
            "INSERT INTO schema_migrations(version, name, checksum) VALUES ($1, $2, $3)",
            &[&migration.version, &migration.name, &checksum(migration.sql)],
        )?;
        count += 1;
    }
    Ok(count)
}

/// 应用账号启动时核对：清单里每一版都已执行、校验和一致、库里没有清单外的版本。
pub fn verify_schema(client: &mut Client, migrations: &[PgMigration]) -> anyhow::Result<()> {
    ensure_byte_order(client)?;
    let exists: bool = client.query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])?.get(0);
    anyhow::ensure!(exists, "库里还没有建表（schema_migrations 不存在）：请先用迁移账号执行迁移");
    let done = check_applied(&applied(client)?, migrations)?;
    let missing: Vec<i64> = migrations.iter().map(|m| m.version).filter(|v| !done.contains(v)).collect();
    anyhow::ensure!(missing.is_empty(), "库的表结构不是最新：第 {missing:?} 版迁移还没执行，请先用迁移账号执行迁移");
    Ok(())
}
