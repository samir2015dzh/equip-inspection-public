//! 主系统数据库健康检查（工单 #46 第 4 条）：运维页「数据库健康」与巡检命令 `equip-inspection main pg health` 共用。
//!
//! 在双端架构里的位置：只连主系统（内网）的 PostgreSQL，用**监控账号**（`equip_monitor`，只有 pg_monitor 角色：
//! 看得到连接、锁、统计、WAL 目录，读不到任何业务表）。应用账号不给 pg_monitor——它看不到别的账号的会话细节，
//! 也不该看；监控账号也不进应用的读写路径。连接串 MAIN_PG_MONITOR_URL，不设则运维页提示未配置、不影响业务。
//!
//! 检查项（与运维文档「巡检清单」逐条对应）：连接数、超过 1 秒的事务、等锁（谁等谁）、死锁计数、WAL 归档是否落后、
//! 基础备份今天做了没有（#66 ②）、库与 WAL 占用（对照运维填的数据盘容量）、表膨胀（死行）、服务器配置基线是否走样、大版本支持期。
//! 每项给 正常 / 注意 / 异常 三档和一句处置提示；查询失败的项单独标「异常」并写原因，不影响其余项。
//!
//! 死锁的「提示」口径：库里的死锁计数是累计值（自统计清零起）。监控句柄记下第一次看到的值，之后再看到增加即标「异常」
//! （本进程启动以来新出现死锁）；累计值大于 0 但没增加标「注意」（排查完可由超级账号 `SELECT pg_stat_reset()` 清零）。

use super::Pool;
use anyhow::Context;
use chrono::NaiveDate;
use postgres::Client;
use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 服务器配置基线里运维页逐项核对的设置（名称, 期望值）。与 deploy/postgres/conf/equip.conf 标了「运维页核对」的行
/// 一一对应（单元测试对两边）。`shared_preload_libraries` 按「包含」比，其余按 `current_setting()` 的显示文本全等比。
pub const BASELINE: &[(&str, &str)] = &[
    ("wal_level", "replica"),
    ("archive_mode", "on"),
    ("deadlock_timeout", "1s"),
    ("log_lock_waits", "on"),
    ("idle_in_transaction_session_timeout", "10min"),
    ("log_min_duration_statement", "500ms"),
    ("track_io_timing", "on"),
    ("shared_preload_libraries", "pg_stat_statements"),
];

/// 各大版本的官方支持截止日（postgresql.org/support/versioning，2026-12 查）。
pub const SUPPORT_ENDS: &[(u32, &str)] = &[
    (15, "2027-11-11"),
    (16, "2028-11-09"),
    (17, "2029-11-08"),
    (18, "2030-11-14"),
    (19, "2031-11-19"),
];

/// 一项的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// 正常
    Ok,
    /// 注意：不影响使用，但要有人看一眼
    Warn,
    /// 异常：要处置
    Bad,
}

impl Level {
    /// 中文显示。
    pub fn label(self) -> &'static str {
        match self {
            Level::Ok => "正常",
            Level::Warn => "注意",
            Level::Bad => "异常",
        }
    }
}

/// 一项检查结果。
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    /// 项目键（稳定，测试与脚本用）
    pub key: &'static str,
    /// 名称
    pub name: &'static str,
    /// 状态
    pub level: Level,
    /// 状态中文
    pub level_label: &'static str,
    /// 现值
    pub value: String,
    /// 处置提示（正常时为空）
    pub hint: String,
}

fn item(key: &'static str, name: &'static str, level: Level, value: impl Into<String>, hint: impl Into<String>) -> Item {
    let hint = if level == Level::Ok { String::new() } else { hint.into() };
    Item { key, name, level, level_label: level.label(), value: value.into(), hint }
}

/// 一个会话（长事务、等锁列表用）。
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    /// 服务器进程号
    pub pid: i32,
    /// 连接名（equip-main-web / equip-main-background / pg_dump …）
    pub application: String,
    /// 账号
    pub user: String,
    /// 事务已开（长事务）或已等（等锁）的秒数
    pub seconds: f64,
    /// 状态（active、idle in transaction …）
    pub state: String,
    /// 在等什么（Lock/transactionid 等）
    pub waiting_on: String,
    /// 挡住它的进程号（等锁时）
    pub blocked_by: Vec<i32>,
    /// 语句开头（最多 200 字）
    pub query: String,
}

/// 死行多的表。
#[derive(Debug, Clone, Serialize)]
pub struct BloatedTable {
    /// 模式.表名
    pub table: String,
    /// 活行数
    pub live: i64,
    /// 死行数
    pub dead: i64,
    /// 最近一次清理（手动或自动），没有为空
    pub last_vacuum: String,
}

/// 走样的配置项。
#[derive(Debug, Clone, Serialize)]
pub struct Drift {
    /// 设置名
    pub name: String,
    /// 期望
    pub expected: String,
    /// 实际
    pub actual: String,
}

/// 一次健康检查的结果。
#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    /// 总体（各项最差的一档）
    pub overall: Level,
    /// 总体中文
    pub overall_label: &'static str,
    /// 检查时刻（厂区时间）
    pub checked_at: String,
    /// 各项
    pub items: Vec<Item>,
    /// 超过门槛的事务
    pub long_transactions: Vec<Session>,
    /// 正在等锁的会话
    pub lock_waits: Vec<Session>,
    /// 死行多的表
    pub bloated_tables: Vec<BloatedTable>,
    /// 走样的配置
    pub drift: Vec<Drift>,
}

impl HealthReport {
    fn finish(items: Vec<Item>, long_transactions: Vec<Session>, lock_waits: Vec<Session>, bloated_tables: Vec<BloatedTable>, drift: Vec<Drift>) -> Self {
        let overall = items.iter().map(|i| i.level).max().unwrap_or(Level::Ok);
        HealthReport {
            overall,
            overall_label: overall.label(),
            checked_at: ei_core::calendar::factory_now().format("%Y-%m-%d %H:%M:%S").to_string(),
            items,
            long_transactions,
            lock_waits,
            bloated_tables,
            drift,
        }
    }

    /// 连不上库时的结果：只有一项「连接」异常。
    pub fn unreachable(reason: &str) -> Self {
        Self::finish(
            vec![item("connect", "连接", Level::Bad, "连不上", format!("监控账号连不上主系统 PostgreSQL：{reason}。先看库服务是否在跑、网络与 pg_hba、MAIN_PG_MONITOR_URL 口令。"))],
            vec![],
            vec![],
            vec![],
            vec![],
        )
    }

    /// 按键取一项（测试与脚本用）。
    pub fn item(&self, key: &str) -> Option<&Item> {
        self.items.iter().find(|i| i.key == key)
    }

    /// 命令行输出用的纯文本。
    pub fn to_text(&self) -> String {
        let mut out = format!("主系统数据库健康：{}（{}）\n", self.overall_label, self.checked_at);
        for i in &self.items {
            out.push_str(&format!("[{}] {}：{}", i.level_label, i.name, i.value));
            if !i.hint.is_empty() {
                out.push_str(&format!("　→ {}", i.hint));
            }
            out.push('\n');
        }
        for s in &self.long_transactions {
            out.push_str(&format!("  长事务 pid {} {} {} 已 {:.1} 秒 {} {}\n", s.pid, s.application, s.user, s.seconds, s.state, s.query));
        }
        for s in &self.lock_waits {
            out.push_str(&format!("  等锁 pid {} {} 已 {:.1} 秒，被 {:?} 挡住：{}\n", s.pid, s.application, s.seconds, s.blocked_by, s.query));
        }
        for t in &self.bloated_tables {
            out.push_str(&format!("  死行多 {} 活 {} 死 {} 上次清理 {}\n", t.table, t.live, t.dead, t.last_vacuum));
        }
        for d in &self.drift {
            out.push_str(&format!("  配置走样 {} 期望 {} 实际 {}\n", d.name, d.expected, d.actual));
        }
        out
    }
}

/// 各项门槛（默认值即运维文档里的口径；测试可调小）。
#[derive(Debug, Clone)]
pub struct Thresholds {
    /// 事务开着超过这么久算长事务（规矩二：单次写事务 200 ms，超过 1 秒必有问题）
    pub long_transaction: Duration,
    /// 长事务超过这么久标异常（应用连接 60 秒事务空闲就会被断）
    pub long_transaction_bad: Duration,
    /// 等锁超过这么久标异常（网页等锁上限 5 秒）
    pub lock_wait_bad: Duration,
    /// 连接占可用数的比例：注意 / 异常
    pub connections_warn: f64,
    /// 同上，异常
    pub connections_bad: f64,
    /// 待归档段数：注意 / 异常（每段 16 MB）
    pub archive_ready_warn: i64,
    /// 同上，异常
    pub archive_ready_bad: i64,
    /// 死行数门槛（且占比超过 bloat_ratio）
    pub bloat_dead_rows: i64,
    /// 死行占比门槛
    pub bloat_ratio: f64,
    /// 库 + WAL 占数据盘容量的比例：注意 / 异常（需运维填容量 MAIN_PG_DATA_DISK_GB）
    pub disk_warn: f64,
    /// 同上，异常
    pub disk_bad: f64,
    /// 离支持截止不足这么多天标注意
    pub support_warn_days: i64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Thresholds {
            long_transaction: Duration::from_secs(1),
            long_transaction_bad: Duration::from_secs(60),
            lock_wait_bad: Duration::from_secs(5),
            connections_warn: 0.7,
            connections_bad: 0.9,
            archive_ready_warn: 8,
            archive_ready_bad: 64,
            bloat_dead_rows: 10_000,
            bloat_ratio: 0.2,
            disk_warn: 0.7,
            disk_bad: 0.85,
            support_warn_days: 365,
        }
    }
}

/// 一次检查的输入。
#[derive(Debug, Clone, Default)]
pub struct CheckOptions {
    /// 门槛
    pub thresholds: Thresholds,
    /// 运维填的数据盘容量（GB），不填则只报占用、不算比例
    pub data_disk_gb: Option<f64>,
    /// 死锁计数的基线（上一次看到的累计值）；None 表示第一次看
    pub deadlock_baseline: Option<i64>,
}

/// 检查结果附带本次看到的死锁累计值（给监控句柄更新基线）。
pub struct Collected {
    /// 报告
    pub report: HealthReport,
    /// 本次看到的死锁累计值
    pub deadlocks: Option<i64>,
}

fn seconds_text(seconds: f64) -> String {
    if seconds < 60.0 { format!("{seconds:.1} 秒") } else { format!("{:.1} 分钟", seconds / 60.0) }
}

fn bytes_text(bytes: i64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", b / 1024.0 / 1024.0 / 1024.0)
    } else {
        format!("{:.0} MB", b / 1024.0 / 1024.0)
    }
}

/// 某大版本的支持截止日。
pub fn support_end(major: u32) -> Option<NaiveDate> {
    SUPPORT_ENDS.iter().find(|(m, _)| *m == major).and_then(|(_, d)| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
}

/// 大版本支持期一项（纯计算）。
pub fn version_item(major: u32, version_text: &str, today: NaiveDate, thresholds: &Thresholds) -> Item {
    match support_end(major) {
        Some(end) => {
            let days = (end - today).num_days();
            let value = format!("{version_text}（{major} 版官方支持到 {end}）");
            if days < 0 {
                item("version", "大版本支持期", Level::Bad, value, "已过官方支持期，不再有安全补丁：按运维文档「大版本升级」尽快升级。")
            } else if days < thresholds.support_warn_days {
                item("version", "大版本支持期", Level::Warn, value, format!("离支持截止不到 {days} 天：排期做大版本升级。"))
            } else {
                item("version", "大版本支持期", Level::Ok, value, "")
            }
        }
        None => item("version", "大版本支持期", Level::Warn, version_text.to_string(), format!("{major} 版不在本程序的支持期表里：到 postgresql.org 查支持截止日。")),
    }
}

/// 配置基线比对（纯计算）：给出 (设置名, 实际值) 列表，返回走样的项。
pub fn baseline_drift(actual: &[(String, String)]) -> Vec<Drift> {
    BASELINE
        .iter()
        .filter_map(|(name, expected)| {
            let found = actual.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone()).unwrap_or_default();
            let ok = if *name == "shared_preload_libraries" {
                found.split(',').map(|s| s.trim().trim_matches('"')).any(|s| s == *expected)
            } else {
                found == *expected
            };
            (!ok).then(|| Drift { name: name.to_string(), expected: expected.to_string(), actual: found })
        })
        .collect()
}

fn failed(key: &'static str, name: &'static str, error: &anyhow::Error) -> Item {
    let text = format!("{error:#}");
    let hint = if text.contains("permission denied") || text.contains("42501") {
        "监控账号权限不够：给它 pg_monitor（见 deploy/postgres/bootstrap.sql），不要改用超级账号或应用账号。".to_string()
    } else {
        "查询失败，看库日志。".to_string()
    };
    item(key, name, Level::Bad, format!("查询失败：{text}"), hint)
}

/// 这个会话是不是备份或恢复。它们本来就是一个开很久的事务：备份要让所有表出自同一个快照，恢复要能整体回滚。
/// 只标「注意」、不标「异常」，否则库一大，每晚备份时巡检都误报一次。
/// 认备份进程自己的连接名（`backup::pg::connect` 起的），以及运维手工跑的 pg_dump。
fn is_backup_session(application: &str) -> bool {
    application.starts_with(crate::backup::pg::CONNECTION_PREFIX) || application.starts_with("pg_dump")
}

/// 在一条监控连接上做一次全部检查。单项查询失败只影响那一项。
pub fn collect(client: &mut Client, options: &CheckOptions) -> Collected {
    let t = &options.thresholds;
    let mut items = Vec::new();
    let mut long_transactions = Vec::new();
    let mut lock_waits = Vec::new();
    let mut bloated_tables = Vec::new();
    let mut drift = Vec::new();
    let mut deadlocks = None;

    // 大版本支持期
    match (|| -> anyhow::Result<Item> {
        let row = client.query_one("SELECT current_setting('server_version_num')::int, current_setting('server_version')", &[])?;
        let num: i32 = row.get(0);
        let text: String = row.get(1);
        Ok(version_item((num / 10_000) as u32, &text, ei_core::calendar::factory_now().date_naive(), t))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("version", "大版本支持期", &e)),
    }

    // 连接数
    match (|| -> anyhow::Result<Item> {
        let row = client.query_one(
            "SELECT count(*) FILTER (WHERE backend_type = 'client backend'),
                    count(*) FILTER (WHERE backend_type = 'client backend' AND state = 'active'),
                    count(*) FILTER (WHERE backend_type = 'client backend' AND state LIKE 'idle in transaction%'),
                    current_setting('max_connections')::int - current_setting('superuser_reserved_connections')::int
               FROM pg_stat_activity",
            &[],
        )?;
        let used: i64 = row.get(0);
        let active: i64 = row.get(1);
        let idle_tx: i64 = row.get(2);
        let usable: i32 = row.get(3);
        let ratio = used as f64 / f64::from(usable.max(1));
        let level = if ratio >= t.connections_bad { Level::Bad } else if ratio >= t.connections_warn { Level::Warn } else { Level::Ok };
        Ok(item(
            "connections",
            "连接数",
            level,
            format!("已用 {used} / 可用 {usable}（{:.0}%），执行中 {active}，事务中空闲 {idle_tx}", ratio * 100.0),
            "连接快用满：看各进程连接池上限（MAIN_PG_WEB_POOL、MAIN_PG_BACKGROUND_POOL）与是否有进程连接泄漏，必要时调 max_connections（需重启）。",
        ))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("connections", "连接数", &e)),
    }

    // 长事务
    match (|| -> anyhow::Result<Item> {
        let rows = client.query(
            "SELECT pid, coalesce(application_name, ''), coalesce(usename::text, ''),
                    extract(epoch FROM clock_timestamp() - xact_start)::float8, coalesce(state, ''),
                    coalesce(wait_event_type || ':' || wait_event, ''), left(coalesce(query, ''), 200)
               FROM pg_stat_activity
              WHERE backend_type = 'client backend' AND xact_start IS NOT NULL AND pid <> pg_backend_pid()
                AND datname = current_database()
                AND clock_timestamp() - xact_start > make_interval(secs => $1)
              ORDER BY xact_start LIMIT 20",
            &[&t.long_transaction.as_secs_f64()],
        )?;
        for row in rows {
            long_transactions.push(Session {
                pid: row.get(0),
                application: row.get(1),
                user: row.get(2),
                seconds: row.get(3),
                state: row.get(4),
                waiting_on: row.get(5),
                blocked_by: vec![],
                query: row.get(6),
            });
        }
        let longest = long_transactions.iter().map(|s| s.seconds).fold(0.0, f64::max);
        let business_bad = long_transactions.iter().any(|s| s.seconds >= t.long_transaction_bad.as_secs_f64() && !is_backup_session(&s.application));
        let level = if long_transactions.is_empty() { Level::Ok } else if business_bad { Level::Bad } else { Level::Warn };
        let value = if long_transactions.is_empty() {
            format!("没有超过 {} 的事务", seconds_text(t.long_transaction.as_secs_f64()))
        } else {
            format!("{} 个，最长 {}", long_transactions.len(), seconds_text(longest))
        };
        Ok(item(
            "long_transactions",
            "超过 1 秒的事务",
            level,
            value,
            "写事务应在 200 ms 内（写操作规矩二）：按下方列表的连接名与语句找是哪个功能；equip-main-backup-dump（备份）、equip-main-backup-restore（恢复）、pg_dump 本来就要跑很久，可忽略。卡死的可由运维用超级账号 SELECT pg_cancel_backend(进程号)。",
        ))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("long_transactions", "超过 1 秒的事务", &e)),
    }

    // 等锁
    match (|| -> anyhow::Result<Item> {
        let rows = client.query(
            "SELECT pid, coalesce(application_name, ''), coalesce(usename::text, ''),
                    extract(epoch FROM clock_timestamp() - coalesce(query_start, state_change))::float8,
                    coalesce(state, ''), coalesce(wait_event_type || ':' || wait_event, ''), pg_blocking_pids(pid),
                    left(coalesce(query, ''), 200)
               FROM pg_stat_activity
              WHERE backend_type = 'client backend' AND wait_event_type = 'Lock' AND datname = current_database()
              ORDER BY query_start LIMIT 20",
            &[],
        )?;
        for row in rows {
            lock_waits.push(Session {
                pid: row.get(0),
                application: row.get(1),
                user: row.get(2),
                seconds: row.get(3),
                state: row.get(4),
                waiting_on: row.get(5),
                blocked_by: row.get(6),
                query: row.get(7),
            });
        }
        let longest = lock_waits.iter().map(|s| s.seconds).fold(0.0, f64::max);
        let level = if lock_waits.is_empty() {
            Level::Ok
        } else if longest >= t.lock_wait_bad.as_secs_f64() {
            Level::Bad
        } else {
            Level::Warn
        };
        let value = if lock_waits.is_empty() { "没有会话在等锁".to_string() } else { format!("{} 个在等，最长 {}", lock_waits.len(), seconds_text(longest)) };
        Ok(item(
            "lock_waits",
            "等锁",
            level,
            value,
            "下方列出谁被谁挡住；挡人的通常就是上面的长事务。等锁超过 1 秒库日志里有 \"still waiting for\" 一行（log_lock_waits）。",
        ))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("lock_waits", "等锁", &e)),
    }

    // 死锁计数
    match (|| -> anyhow::Result<Item> {
        let row = client.query_one(
            "SELECT deadlocks, coalesce(to_char(stats_reset, 'YYYY-MM-DD HH24:MI'), '建库') FROM pg_stat_database WHERE datname = current_database()",
            &[],
        )?;
        let count: i64 = row.get(0);
        let since: String = row.get(1);
        deadlocks = Some(count);
        let new = options.deadlock_baseline.map(|base| count - base).unwrap_or(0);
        let (level, hint) = if new > 0 {
            (Level::Bad, format!("刚才新出现 {new} 次死锁：看库日志 \"deadlock detected\" 段落里双方的语句，对照写操作规矩三（按设备号升序加锁）查是哪条路径。"))
        } else if count > 0 {
            (Level::Warn, "以前出现过死锁：查过日志、确认已处理后，运维可用超级账号在 equip 库执行 SELECT pg_stat_reset() 清零。".to_string())
        } else {
            (Level::Ok, String::new())
        };
        Ok(item("deadlocks", "死锁计数", level, format!("自 {since} 起累计 {count} 次{}", if new > 0 { format!("，新增 {new} 次") } else { String::new() }), hint))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("deadlocks", "死锁计数", &e)),
    }

    // WAL 归档
    match (|| -> anyhow::Result<Item> {
        let row = client.query_one(
            "SELECT current_setting('archive_mode'), archived_count, coalesce(to_char(last_archived_time, 'YYYY-MM-DD HH24:MI:SS'), ''),
                    failed_count, coalesce(last_failed_wal, ''),
                    (last_failed_time IS NOT NULL AND (last_archived_time IS NULL OR last_failed_time > last_archived_time))
               FROM pg_stat_archiver",
            &[],
        )?;
        let mode: String = row.get(0);
        let archived: i64 = row.get(1);
        let last_ok: String = row.get(2);
        let failed_count: i64 = row.get(3);
        let last_failed_wal: String = row.get(4);
        let failing: bool = row.get(5);
        let ready: i64 = client
            .query_one("SELECT count(*) FROM pg_ls_archive_statusdir() WHERE name LIKE '%.ready'", &[])
            .context("数待归档段（需 pg_monitor）")?
            .get(0);
        let value = format!(
            "归档模式 {mode}，已归档 {archived} 段{}，待归档 {ready} 段，失败累计 {failed_count} 次",
            if last_ok.is_empty() { String::new() } else { format!("（最近 {last_ok}）") }
        );
        let (level, hint) = if mode == "off" {
            (Level::Warn, "没开 WAL 归档：按时间点恢复做不了（#44 口径），pg_wal 也不会因归档积压。若是有意关的，在运维文档里写明。".to_string())
        } else if failing || ready >= t.archive_ready_bad {
            (
                Level::Bad,
                format!(
                    "归档{}：段文件在 pg_wal 里越积越多，盘满库会停。看库日志 archive command failed 的原因（归档目录没挂上、满了、权限）{}。",
                    if failing { "在失败" } else { "严重落后" },
                    if last_failed_wal.is_empty() { String::new() } else { format!("，最近失败的段 {last_failed_wal}") }
                ),
            )
        } else if ready >= t.archive_ready_warn {
            (Level::Warn, "归档有些落后：看归档目录所在盘是否慢或快满。".to_string())
        } else {
            (Level::Ok, String::new())
        };
        Ok(item("wal_archive", "WAL 归档", level, value, hint))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("wal_archive", "WAL 归档", &e)),
    }

    // 基础备份（流水由库服务器上的 base-backup.sh 写；监控账号只被放开读这一张表，见 grants.rs）
    match (|| -> anyhow::Result<Item> {
        let hint = "看库服务器上的定时任务：systemctl status equip-base-backup.timer、journalctl -u equip-base-backup。没有基础备份，就不能把库恢复到出事前的某一刻。";
        if client.query_one("SELECT to_regclass('public.base_backup_runs') IS NULL", &[])?.get(0) {
            return Ok(item("base_backup", "基础备份", Level::Warn, "库还没迁到第 16 版，看不到流水", "先跑 main pg migrate。"));
        }
        Ok(match crate::watchdog::base_backup_state(client)? {
            None => item("base_backup", "基础备份", Level::Warn, "还没有记录过", hint),
            Some((last_ok, failure)) => {
                let value = last_ok.map_or_else(|| "还没有成功过".to_string(), |hours| format!("最近一次成功在 {hours:.0} 小时前"));
                match failure {
                    Some(reason) => item("base_backup", "基础备份", Level::Bad, format!("{value}，最近一次失败：{reason}"), hint),
                    None if last_ok.is_none_or(|hours| hours > crate::watchdog::BASE_BACKUP_OVERDUE_HOURS) => item("base_backup", "基础备份", Level::Bad, format!("{value}，每天一次的定时任务没跑"), hint),
                    None => item("base_backup", "基础备份", Level::Ok, value, ""),
                }
            }
        })
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("base_backup", "基础备份", &e)),
    }

    // 库与 WAL 占用
    match (|| -> anyhow::Result<Item> {
        let row = client.query_one(
            "SELECT pg_database_size(current_database()), (SELECT coalesce(sum(size), 0)::bigint FROM pg_ls_waldir()),
                    pg_size_bytes(current_setting('max_wal_size'))",
            &[],
        )?;
        let db: i64 = row.get(0);
        let wal: i64 = row.get(1);
        let max_wal: i64 = row.get(2);
        let mut value = format!("库 {}，WAL 目录 {}", bytes_text(db), bytes_text(wal));
        let mut level = Level::Ok;
        let mut hints = Vec::new();
        if wal > max_wal.saturating_mul(2) {
            level = Level::Warn;
            hints.push("WAL 目录超过 max_wal_size 两倍：多半是归档落后或有没清掉的复制槽，看「WAL 归档」项。".to_string());
        }
        match options.data_disk_gb {
            Some(gb) if gb > 0.0 => {
                let ratio = (db + wal) as f64 / (gb * 1024.0 * 1024.0 * 1024.0);
                value.push_str(&format!("，占数据盘 {gb} GB 的 {:.0}%", ratio * 100.0));
                if ratio >= t.disk_bad {
                    level = Level::Bad;
                    hints.push("数据盘快满：扩盘或清理（照片不在库里），盘满库会停。".into());
                } else if ratio >= t.disk_warn {
                    level = level.max(Level::Warn);
                    hints.push("数据盘用量偏高：排期扩盘。".into());
                }
            }
            _ => value.push_str("（未填数据盘容量 MAIN_PG_DATA_DISK_GB，盘余量以巡检清单里的 df 为准）"),
        }
        Ok(item("disk", "库与 WAL 占用", level, value, hints.join(" ")))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("disk", "库与 WAL 占用", &e)),
    }

    // 表膨胀
    match (|| -> anyhow::Result<Item> {
        let rows = client.query(
            "SELECT schemaname || '.' || relname, n_live_tup, n_dead_tup,
                    coalesce(to_char(greatest(last_autovacuum, last_vacuum), 'YYYY-MM-DD HH24:MI'), '')
               FROM pg_stat_user_tables
              WHERE n_dead_tup >= $1 AND n_dead_tup > $2::float8 * (n_live_tup + n_dead_tup)
              ORDER BY n_dead_tup DESC LIMIT 10",
            &[&t.bloat_dead_rows, &t.bloat_ratio],
        )?;
        for row in rows {
            bloated_tables.push(BloatedTable { table: row.get(0), live: row.get(1), dead: row.get(2), last_vacuum: row.get(3) });
        }
        let level = if bloated_tables.is_empty() { Level::Ok } else { Level::Warn };
        let value = if bloated_tables.is_empty() {
            "没有死行明显偏多的表".to_string()
        } else {
            format!("{} 张表死行偏多", bloated_tables.len())
        };
        Ok(item(
            "bloat",
            "表膨胀（死行）",
            level,
            value,
            "自动清理跟不上：看库日志 automatic vacuum 行与是否有长事务挡着清理；热表可在迁移里单表调 autovacuum 参数。",
        ))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("bloat", "表膨胀（死行）", &e)),
    }

    // 配置基线
    match (|| -> anyhow::Result<Item> {
        let names: Vec<String> = BASELINE.iter().map(|(n, _)| n.to_string()).collect();
        let rows = client.query("SELECT n, current_setting(n) FROM unnest($1::text[]) AS n", &[&names])?;
        let actual: Vec<(String, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        drift = baseline_drift(&actual);
        let level = if drift.is_empty() { Level::Ok } else { Level::Warn };
        let value = if drift.is_empty() { format!("{} 项与基线一致", BASELINE.len()) } else { format!("{} 项与基线不一致", drift.len()) };
        Ok(item(
            "baseline",
            "配置基线",
            level,
            value,
            "服务器配置没按 deploy/postgres/conf/equip.conf：检查 include_dir（compose）或 conf.d（裸机）是否生效，改完 reload，archive_mode 与 shared_preload_libraries 要重启。",
        ))
    })() {
        Ok(i) => items.push(i),
        Err(e) => items.push(failed("baseline", "配置基线", &e)),
    }

    Collected { report: HealthReport::finish(items, long_transactions, lock_waits, bloated_tables, drift), deadlocks }
}

/// 监控句柄：一个小连接池（监控账号）+ 死锁计数基线。克隆共享同一个池与基线。
#[derive(Clone)]
pub struct Monitor {
    pool: Pool,
    data_disk_gb: Option<f64>,
    thresholds: Thresholds,
    deadlock_baseline: Arc<Mutex<Option<i64>>>,
}

/// 监控连接名（pg_stat_activity.application_name）。
pub const MONITOR_APPLICATION: &str = "equip-main-monitor";

/// 建监控连接池：只设语句与等锁上限（查询快进快出，库忙时不拖累业务），不设事务空闲上限——
/// 配置基线按本连接看到的 current_setting 比对，会话里改过的项会把服务器值盖住（基线里有 idle_in_transaction_session_timeout）。
fn monitor_pool(base: &postgres::Config) -> Pool {
    let mut config = base.clone();
    config.options("-c statement_timeout=5000 -c lock_timeout=1000");
    config.application_name(MONITOR_APPLICATION);
    r2d2::Pool::builder()
        .max_size(2)
        .min_idle(Some(0))
        .connection_timeout(Duration::from_secs(3))
        .build_unchecked(postgres::Manager(config))
}

impl Monitor {
    /// 由连接参数建（不立即连库：库没起时网页照常启动，运维页显示连不上）。
    pub fn new(config: &postgres::Config, data_disk_gb: Option<f64>) -> Monitor {
        Monitor {
            pool: monitor_pool(config),
            data_disk_gb,
            thresholds: Thresholds::default(),
            deadlock_baseline: Arc::new(Mutex::new(None)),
        }
    }

    /// 从环境变量建：MAIN_PG_MONITOR_URL（不设返回 None）、MAIN_PG_DATA_DISK_GB（可选）。
    pub fn from_env() -> anyhow::Result<Option<Monitor>> {
        let url = match std::env::var("MAIN_PG_MONITOR_URL") {
            Ok(url) if !url.trim().is_empty() => url,
            _ => return Ok(None),
        };
        let config: postgres::Config = url.parse().context("MAIN_PG_MONITOR_URL 不是有效的 PostgreSQL 连接串")?;
        let disk = match std::env::var("MAIN_PG_DATA_DISK_GB") {
            Ok(text) if !text.trim().is_empty() => Some(text.trim().parse::<f64>().context("MAIN_PG_DATA_DISK_GB 应为数字（GB）")?),
            _ => None,
        };
        Ok(Some(Monitor::new(&config, disk)))
    }

    /// 换门槛（测试用）。
    pub fn with_thresholds(mut self, thresholds: Thresholds) -> Monitor {
        self.thresholds = thresholds;
        self
    }

    /// 做一次检查。连不上返回只有「连接」一项异常的报告，不报错。
    pub fn report(&self) -> HealthReport {
        let mut client = match self.pool.get() {
            Ok(client) => client,
            Err(error) => return HealthReport::unreachable(&error.to_string()),
        };
        let baseline = *self.deadlock_baseline.lock().unwrap_or_else(|e| e.into_inner());
        let options = CheckOptions { thresholds: self.thresholds.clone(), data_disk_gb: self.data_disk_gb, deadlock_baseline: baseline };
        let collected = collect(&mut client, &options);
        // 只记第一次看到的值：之后的增加都算「本进程启动以来新出现」，一直标异常到进程重启；
        // 计数比基线小说明运维清零过统计（pg_stat_reset），基线跟着回到新值
        if let Some(count) = collected.deadlocks {
            if baseline.is_none_or(|base| count < base) {
                *self.deadlock_baseline.lock().unwrap_or_else(|e| e.into_inner()) = Some(count);
            }
        }
        collected.report
    }
}
