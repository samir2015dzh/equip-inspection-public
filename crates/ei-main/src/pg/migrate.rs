//! PostgreSQL 表结构迁移（工单 #41；含 #33 已批准的迁移防篡改校验和）。
//!
//! 口径：
//!   - 迁移清单按版本号递增，只追加、不改写已发布的条目（改表结构就加一条新迁移）；
//!   - 每条迁移记 SQL 文本的 SHA-256 校验和；启动时逐条比对，已执行条目的 SQL 被改过（或库里有清单之外的版本）即拒绝启动并写明哪条；
//!   - 迁移在一个事务里执行，开头拿一把事务级咨询锁：网页进程、后台进程、命令行同时启动也只会有一个在迁，其余等它提交后发现已是最新；
//!   - 只由迁移账号执行；应用账号启动时只做 [`verify_schema`] 核对。

use anyhow::Context;
use postgres::Client;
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

/// 第 1 版：SQLite 主库第 1–13 版的最终表结构 + 照片指纹库，一次合成（见 schema_v1.sql 文件头）。
const V1: &str = include_str!("schema_v1.sql");

/// 第 2 版（#42）：任务队列执行者租约（多个执行者同时领取、进程死了租约到期回收）。
const V2: &str = include_str!("schema_v2.sql");

/// 第 3 版（#43）：三张禁删留痕表只对迁移账号在试运行清理事务里放开删除（用户定「迁移账号专门放行」）。
const V3: &str = include_str!("schema_v3.sql");

/// 第 4 版（#42，应 #43 第 5 条）：报表车道的任务登记与结果（report_jobs）。
const V4: &str = include_str!("schema_v4.sql");

/// 第 5 版（#45）：从 SQLite 旧库一次性搬数据的登记（data_moves），搬了一半或校验没过时主系统拒绝启动。
const V5: &str = include_str!("schema_v5.sql");

/// 第 6 版（#47）：按字节序比较时刻、业务日的两条热路径补同排序规则（COLLATE "C"）的索引。
const V6: &str = include_str!("schema_v6.sql");

/// 第 7 版（#29② + #30①）：API 未鉴权拒收聚合表、调用明细归档清理护栏与索引、摆渡链路中断持续提醒列。
const V7: &str = include_str!("schema_v7.sql");

/// 第 8 版（#35）：「异常补充上报」开关按「模块 × 事业部」各一行，老的全厂开关按当前值拆给已有事业部。
const V8: &str = include_str!("schema_v8.sql");

/// 第 9 版（#36）：点检数据满三年到期清理——留痕表删除护栏对「迁移账号 + 到期清理事务」放行、清理登记表、关联索引；
/// 留痕表与 audit_log 的保留期可选、缺省永久（项目方 2026-12-14 15:55 定）。
const V9: &str = include_str!("schema_v9.sql");

/// 第 10 版（#38）：保养与精度检测计划、上次精度检测日期、一级保养年度指标与计划设置。
const V10: &str = include_str!("schema_v10.sql");

/// 第 11 版（#56）：取包时间对账查心跳表，按处理时刻（字节序）的索引。
const V11: &str = include_str!("schema_v11.sql");

/// 第 12 版（#57；第 11 版归 #56，谁先合入都能按版本号补跑）：名单导入逐行结果与本行改动同事务落库、批次记认领方与进展时刻——中途被打断可接续，不再卡在「提交中」。
const V12: &str = include_str!("schema_v12.sql");

/// 第 13 版（#61）：设备名单加专项维保、型号规格、制造国厂、制造日期、数控五列，每班工作时间设置。
const V13: &str = include_str!("schema_v13.sql");

/// 第 14 版（#64）：后台进程报到表，包内逐条结果按文件名、导入流水按包编号的索引。
const V14: &str = include_str!("schema_v14.sql");

/// 第 15 版（#65、#68）：采集端随心跳捎来的自检结果；下班前补填的工时。
const V15: &str = include_str!("schema_v15.sql");

/// 第 16 版（#77②）：逐项结果记下本版自己报的「误填」申明与自带故障照张数，同班更早版本晚到时回补比较用。
const V16: &str = include_str!("schema_v16.sql");

/// 主系统 PostgreSQL 迁移清单。
pub fn main_migrations() -> Vec<PgMigration> {
    vec![
        PgMigration { version: 1, name: "PostgreSQL 第 1 版：SQLite 第 1–13 版最终表结构合成、指纹库并入、留痕护栏", sql: V1 },
        PgMigration { version: 2, name: "任务队列执行者租约（#42）", sql: V2 },
        PgMigration { version: 3, name: "试运行清理：三张禁删留痕表只对迁移账号放开删除（#43）", sql: V3 },
        PgMigration { version: 4, name: "报表车道：重活任务的登记、进度与结果（#42）", sql: V4 },
        PgMigration { version: 5, name: "从 SQLite 旧库搬数据的登记（#45）", sql: V5 },
        PgMigration { version: 6, name: "时刻、业务日按字节序比较的两条索引（#47）", sql: V6 },
        PgMigration { version: 7, name: "API 日志归档轮换与摆渡断流持续提醒（#29②/#30①）", sql: V7 },
        PgMigration { version: 8, name: "补充上报开关按事业部各一个（#35）", sql: V8 },
        PgMigration { version: 9, name: "点检数据满三年到期清理：护栏只对迁移账号的清理事务放行、清理登记（#36）", sql: V9 },
        PgMigration { version: 10, name: "保养与精度检测计划（#38）", sql: V10 },
        PgMigration { version: 11, name: "取包时间对账：心跳表按处理时刻（字节序）的索引（#56）", sql: V11 },
        PgMigration { version: 12, name: "名单导入提交中断可接续：逐行结果同事务落库、认领方与进展时刻（#57）", sql: V12 },
        PgMigration { version: 13, name: "出表版式：设备名单加列、每班工作时间设置（#61）", sql: V13 },
        PgMigration { version: 14, name: "后台进程报到、摆渡导入重跑与去重的索引（#64）", sql: V14 },
        PgMigration { version: 15, name: "采集端心跳自检结果（#65）、下班前补填的工时（#68）", sql: V15 },
        PgMigration { version: 16, name: "逐项结果记本版的误填申明与自带故障照张数：同班早版晚到回补用（#77②）", sql: V16 },
    ]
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

/// 按迁移清单把库升级到最新，返回本次执行的迁移条数。须用迁移账号（库的主人）连接。
pub fn migrate(client: &mut Client, migrations: &[PgMigration]) -> anyhow::Result<usize> {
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
    let exists: bool = client.query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])?.get(0);
    anyhow::ensure!(exists, "库里还没有建表（schema_migrations 不存在）：请先用迁移账号执行迁移");
    let done = check_applied(&applied(client)?, migrations)?;
    let missing: Vec<i64> = migrations.iter().map(|m| m.version).filter(|v| !done.contains(v)).collect();
    anyhow::ensure!(missing.is_empty(), "库的表结构不是最新：第 {missing:?} 版迁移还没执行，请先用迁移账号执行迁移");
    Ok(())
}

/// 有搬了一半或校验没过的「从旧库搬数据」（#45，data_moves 里 verified_at 为空）就拒绝启动：半截数据上开门营业，
/// 收进来的新记录会和还没搬完的旧数据混在一起，校验再也对不上。新装的库没有登记行，不受影响。
pub fn check_no_unfinished_move(client: &mut impl postgres::GenericClient) -> anyhow::Result<()> {
    let row = client.query_opt("SELECT id, started_at FROM data_moves WHERE verified_at IS NULL ORDER BY id DESC LIMIT 1", &[])?;
    if let Some(row) = row {
        let (id, started_at): (i64, String) = (row.get(0), row.get(1));
        anyhow::bail!(
            "库里有一次从 SQLite 旧库搬数据还没做完或校验没通过（第 {id} 次，{started_at} 开始），主系统不能启动：\
             请先跑完 equip-inspection main migrate-to-pg（会接着上次搬并校验），校验通过后再启动"
        );
    }
    Ok(())
}
