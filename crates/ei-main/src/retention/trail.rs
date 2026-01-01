//! 留痕表与操作留痕总账 audit_log 的保留期（工单 #36；项目方 2026-12-14 15:55 定：「改成可选择的那种，留痕表也是改成可选择的这种，
//! 默认是永久保留，但是可以选多久删一次」）。
//!
//! 口径：
//!   - 缺省两类都永久保留，什么都不删。部署方设了 MAIN_RETENTION_TRAIL_YEARS（留痕表）/ MAIN_RETENTION_AUDIT_YEARS（audit_log）
//!     才清，年数在部署配置里改（不放网页上，免得在管理端一键缩短留痕期就把日志删了）。
//!   - 按每行自己的记录时间算，满年数的口径与点检数据相同（按点检月截止日，见 `super::cutoff_day`）：记录日期不晚于截止日的才清。
//!   - 留痕表另有一条：所关联的点检数据还在（被扣下、或者点检数据保留期更长）的不清，免得还在的记录查不到改动来历；
//!     批量免检批次还要止日已满期、名下的免检条目都已清掉。留痕表的年数不得少于点检数据的年数（`RetentionPolicy::from_env` 拦）。
//!   - audit_log 没有关联条件，满年数就清；每轮清理本身照样往 audit_log 记一条（新记录，不会被本轮清掉）。
//!
//! 怎么删（8 条写操作规矩）：
//!   - 要删的编号先在写事务外按主键顺序分页读出（只读，走主键索引；记录时间大体与编号同序，读到一整页都没满期就停，不扫全表）；
//!   - 每批一个短写事务（默认 2000 行，MAIN_RETENTION_BATCH_SHIFTS × 40），事务里按同样条件复核再删，批间停顿；
//!   - 留痕行不属于任何设备的写链（只追加、不再改），删除不锁设备行，不与网页写操作争锁；
//!   - 各表互不相干，分给 MAIN_RETENTION_THREADS 个线程（每线程一条迁移账号连接）并行清；
//!   - 中途停了下轮从头按条件再找，已删的不会再出现，不重不漏。

use super::{RetentionPolicy, cutoff_day, years_text};
use crate::pg::write_tx;
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use postgres::{Client, GenericClient};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 一张按保留期清的表。
#[derive(Debug, Clone, Copy)]
pub struct TrailTable {
    /// 表名
    pub name: &'static str,
    /// 记录时间列（文本，前 10 位是日期）
    pub time: &'static str,
    /// 除了满期，还要满足的条件（别名 t；没有写 TRUE）
    pub extra: &'static str,
    /// 先删的子表（外键）：(子表, 指向本表编号的列)
    pub child: Option<(&'static str, &'static str)>,
}

/// 留痕表：关联的点检数据都已不在才清。
pub const TRAIL_TABLES: &[TrailTable] = &[
    TrailTable { name: "flag_reviews", time: "created_at", extra: "NOT EXISTS (SELECT 1 FROM flags f WHERE f.id = t.flag_id)", child: None },
    TrailTable { name: "record_queries", time: "raised_at", extra: "NOT EXISTS (SELECT 1 FROM submissions s WHERE s.id = t.submission_id)", child: None },
    TrailTable {
        name: "record_corrections",
        time: "corrected_at",
        extra: "NOT EXISTS (SELECT 1 FROM submissions s WHERE s.id = t.submission_id OR s.id = t.previous_submission_id)",
        child: None,
    },
    TrailTable {
        name: "post_close_revisions",
        time: "requested_at",
        extra: "NOT EXISTS (SELECT 1 FROM submissions s WHERE s.id = t.submission_id OR s.id = t.revised_submission_id)",
        child: None,
    },
    TrailTable { name: "item_event_migrations", time: "migrated_at", extra: "NOT EXISTS (SELECT 1 FROM abnormal_events e WHERE e.id = t.event_id)", child: None },
    TrailTable {
        name: "post_close_adjustments",
        time: "created_at",
        extra: "NOT EXISTS (SELECT 1 FROM monthly_packages p WHERE p.month_label = t.month_label)",
        child: None,
    },
    TrailTable {
        name: "exemption_batches",
        time: "created_at",
        extra: "t.last_date <= $1 AND NOT EXISTS (SELECT 1 FROM shift_exceptions x WHERE x.batch_id = t.id)",
        child: Some(("exemption_terminations", "batch_id")),
    },
];

/// 操作留痕总账。
pub const AUDIT_TABLE: TrailTable = TrailTable { name: "audit_log", time: "ts", extra: "TRUE", child: None };

/// 汇总包版本登记（主键是点检月 + 版本，没有编号列，单独处理；表小）。
const PACKAGE_FILES: &str = "monthly_package_files";
const PACKAGE_FILES_WHERE: &str =
    "substr(t.generated_at, 1, 10) <= $1 AND NOT EXISTS (SELECT 1 FROM monthly_packages p WHERE p.month_label = t.month_label)";

/// 每批删几行。
pub fn batch_rows(policy: &RetentionPolicy) -> i64 {
    (policy.batch_shifts.max(1) as i64) * 40
}

fn condition(table: &TrailTable) -> String {
    format!("substr(t.{time}, 1, 10) <= $1 AND ({extra})", time = table.time, extra = table.extra)
}

/// 事务外按主键顺序读下一页满期可清的编号；`done` = 这一页已经一行满期的都没有（或到了表尾），后面不用再找。
/// 记录时间大体与编号同序，偶有先后颠倒（时钟回拨、同一时刻并发写）只在相邻几行之间，所以按整页判断，不在第一条没满期的行就停。
fn next_ids(db: &mut impl GenericClient, table: &TrailTable, cutoff: &str, after: i64, limit: i64) -> anyhow::Result<(Vec<i64>, i64, bool)> {
    let rows = db.query(
        &format!(
            "SELECT t.id, substr(t.{time}, 1, 10) <= $1, ({cond}) FROM {name} t WHERE t.id > $2 ORDER BY t.id LIMIT $3",
            time = table.time,
            cond = condition(table),
            name = table.name
        ),
        &[&cutoff, &after, &limit],
    )?;
    let mut ids = Vec::new();
    let mut last = after;
    let mut any_old = false;
    for row in &rows {
        let (id, old, ok): (i64, bool, bool) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        last = id;
        any_old |= old;
        if ok {
            ids.push(id);
        }
    }
    let reached_new = rows.len() < limit as usize || !any_old;
    Ok((ids, last, reached_new))
}

/// 删一批（一个短写事务）：按同样条件复核再删，先子表。
fn delete_batch(client: &mut Client, table: &TrailTable, cutoff: &str, ids: &[i64]) -> anyhow::Result<BTreeMap<String, i64>> {
    write_tx(client, "留痕到期清理一批", |tx| {
        tx.batch_execute("SET LOCAL ei.retention_purge = 'on'")?;
        let mut counts = BTreeMap::new();
        let confirmed: Vec<i64> = tx
            .query(&format!("SELECT t.id FROM {name} t WHERE t.id = ANY($2) AND {cond}", name = table.name, cond = condition(table)), &[&cutoff, &ids])?
            .iter()
            .map(|r| r.get(0))
            .collect();
        if let Some((child, column)) = table.child {
            let n = tx.execute(&format!("DELETE FROM {child} WHERE {column} = ANY($1)"), &[&confirmed])?;
            if n > 0 {
                counts.insert(child.to_string(), n as i64);
            }
        }
        let n = tx.execute(&format!("DELETE FROM {name} WHERE id = ANY($1)", name = table.name), &[&confirmed])?;
        if n > 0 {
            counts.insert(table.name.to_string(), n as i64);
        }
        Ok(counts)
    })
}

/// 一张表这一轮的结果。
#[derive(Debug, Default, Clone)]
struct TableResult {
    counts: BTreeMap<String, i64>,
    batches: i64,
    longest: Duration,
    interrupted: bool,
}

/// 清一张表：分页找、分批删、批间停顿，`should_stop` 每批之前看一次。
fn purge_table(
    client: &mut Client,
    table: &TrailTable,
    cutoff: &str,
    policy: &RetentionPolicy,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<TableResult> {
    let mut result = TableResult::default();
    let limit = batch_rows(policy);
    let mut after = 0;
    loop {
        let (ids, last, reached_new) = next_ids(client, table, cutoff, after, limit)?;
        after = last;
        if !ids.is_empty() {
            if should_stop() {
                result.interrupted = true;
                return Ok(result);
            }
            if result.batches > 0 && !policy.pause.is_zero() {
                std::thread::sleep(policy.pause);
            }
            let started = Instant::now();
            for (name, n) in delete_batch(client, table, cutoff, &ids)? {
                *result.counts.entry(name).or_default() += n;
            }
            result.longest = result.longest.max(started.elapsed());
            result.batches += 1;
        }
        if reached_new {
            return Ok(result);
        }
    }
}

/// 汇总包版本登记：表小（每月几行），一个短事务删完。
fn purge_package_files(client: &mut Client, cutoff: &str) -> anyhow::Result<i64> {
    write_tx(client, "留痕到期清理汇总包版本登记", |tx| {
        tx.batch_execute("SET LOCAL ei.retention_purge = 'on'")?;
        Ok(tx.execute(&format!("DELETE FROM {PACKAGE_FILES} t WHERE {PACKAGE_FILES_WHERE}"), &[&cutoff])? as i64)
    })
}

/// 一类（留痕表 / audit_log）这一轮的结果。
#[derive(Debug, Default, Clone)]
pub struct TrailRound {
    /// trail 留痕表 / audit 操作留痕总账
    pub kind: &'static str,
    /// 保留年数
    pub years: u32,
    /// 记录日期不晚于这天的才清
    pub cutoff: Option<NaiveDate>,
    /// 各表删除条数
    pub counts: BTreeMap<String, i64>,
    /// 批数
    pub batches: i64,
    /// 最长一批写事务
    pub longest_batch: Duration,
    /// 中途停了
    pub interrupted: bool,
}

impl TrailRound {
    /// 删掉的总条数。
    pub fn total(&self) -> i64 {
        self.counts.values().sum()
    }
}

/// 中文名。
pub fn kind_name(kind: &str) -> &'static str {
    if kind == "audit" { "操作留痕总账" } else { "留痕表" }
}

/// 清一类：各表分给多个线程（各自一条迁移账号连接）并行清，清完记一行登记、一条操作留痕（有删除才记）。
#[allow(clippy::too_many_arguments)]
pub fn purge_kind(
    connect: &(dyn Fn() -> anyhow::Result<Client> + Sync),
    main: &mut Client,
    policy: &RetentionPolicy,
    kind: &'static str,
    years: u32,
    today: NaiveDate,
    actor: &str,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<TrailRound> {
    let started = Instant::now();
    let started_at = now_text();
    let cutoff = cutoff_day(today, years);
    let cutoff_text = cutoff.to_string();
    let tables: Vec<TrailTable> = if kind == "audit" { vec![AUDIT_TABLE] } else { TRAIL_TABLES.to_vec() };
    let mut round = TrailRound { kind, years, cutoff: Some(cutoff), ..TrailRound::default() };
    if kind == "trail" {
        let n = purge_package_files(main, &cutoff_text)?;
        if n > 0 {
            round.counts.insert(PACKAGE_FILES.into(), n);
            round.batches += 1;
        }
    }
    let queue = Mutex::new(tables.into_iter().collect::<VecDeque<_>>());
    let results: Mutex<Vec<TableResult>> = Mutex::new(Vec::new());
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let failed = AtomicBool::new(false);
    let stop_all = || should_stop() || failed.load(Ordering::Relaxed);
    let threads = policy.threads.max(1).min(queue.lock().map(|q| q.len()).unwrap_or(1).max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let run = || -> anyhow::Result<()> {
                    let mut client = connect()?;
                    loop {
                        let Some(table) = queue.lock().ok().and_then(|mut q| q.pop_front()) else { return Ok(()) };
                        let result = purge_table(&mut client, &table, &cutoff_text, policy, &stop_all)?;
                        let interrupted = result.interrupted;
                        if let Ok(mut all) = results.lock() {
                            all.push(result);
                        }
                        if interrupted {
                            return Ok(());
                        }
                    }
                };
                if let Err(error) = run() {
                    failed.store(true, Ordering::Relaxed);
                    if let Ok(mut slot) = failure.lock() {
                        slot.get_or_insert(error);
                    }
                }
            });
        }
    });
    round.interrupted = queue.into_inner().map(|q| !q.is_empty()).unwrap_or(false);
    for result in results.into_inner().unwrap_or_default() {
        for (name, n) in result.counts {
            *round.counts.entry(name).or_default() += n;
        }
        round.batches += result.batches;
        round.longest_batch = round.longest_batch.max(result.longest);
        round.interrupted |= result.interrupted;
    }
    let error = failure.into_inner().ok().flatten();
    if round.total() > 0 {
        let elapsed_ms = started.elapsed().as_millis() as i64;
        let status = if round.interrupted || error.is_some() { "partial" } else { "done" };
        let counts_json = serde_json::to_string(&round.counts)?;
        let detail = format!(
            "{}（{}，记录日期 {cutoff_text} 及以前、关联点检数据已不在的）{}：删除 {}；{} 批，最长一批 {} 毫秒，耗时 {elapsed_ms} 毫秒",
            kind_name(kind),
            years_text(Some(years)),
            if status == "done" { "清完" } else { "中途停止，下轮接着清" },
            super::pg::counts_text(&round.counts),
            round.batches,
            round.longest_batch.as_millis()
        );
        let (longest_ms, batches) = (round.longest_batch.as_millis() as i64, round.batches);
        write_tx(main, "留痕到期清理登记", |tx| {
            tx.execute(
                "INSERT INTO retention_trail_purges(kind, retention_years, cutoff, status, counts_json, batches, longest_batch_ms, started_at, finished_at, duration_ms, executed_by) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
                &[&kind, &i64::from(years), &cutoff_text, &status, &counts_json, &batches, &longest_ms, &started_at, &now_text(), &elapsed_ms, &actor],
            )?;
            audit(tx, actor, if kind == "audit" { "操作留痕到期清理" } else { "留痕到期清理" }, &detail)?;
            Ok(())
        })?;
    }
    if let Some(error) = error {
        return Err(error.context(format!("{}到期清理", kind_name(kind))));
    }
    Ok(round)
}

/// 一类的待清条数（dry-run，只读；与真删同一套条件）。
pub fn count_kind(db: &mut impl GenericClient, kind: &str, years: u32, today: NaiveDate) -> anyhow::Result<BTreeMap<String, i64>> {
    let cutoff = cutoff_day(today, years).to_string();
    let mut counts = BTreeMap::new();
    let tables: Vec<TrailTable> = if kind == "audit" { vec![AUDIT_TABLE] } else { TRAIL_TABLES.to_vec() };
    for table in &tables {
        let n: i64 = db.query_one(&format!("SELECT count(*) FROM {name} t WHERE {cond}", name = table.name, cond = condition(table)), &[&cutoff])?.try_get(0)?;
        if n > 0 {
            counts.insert(table.name.to_string(), n);
        }
        if let Some((child, column)) = table.child {
            let n: i64 = db
                .query_one(
                    &format!("SELECT count(*) FROM {child} c WHERE c.{column} IN (SELECT t.id FROM {name} t WHERE {cond})", name = table.name, cond = condition(table)),
                    &[&cutoff],
                )?
                .try_get(0)?;
            if n > 0 {
                counts.insert(child.to_string(), n);
            }
        }
    }
    if kind == "trail" {
        let n: i64 = db.query_one(&format!("SELECT count(*) FROM {PACKAGE_FILES} t WHERE {PACKAGE_FILES_WHERE}"), &[&cutoff])?.try_get(0)?;
        if n > 0 {
            counts.insert(PACKAGE_FILES.into(), n);
        }
    }
    Ok(counts)
}

/// 留痕清理登记（页面用），最近的在前。
pub fn history(db: &mut impl GenericClient, limit: i64) -> anyhow::Result<Vec<serde_json::Value>> {
    Ok(db
        .query(
            "SELECT kind, retention_years, cutoff, status, counts_json, batches, longest_batch_ms, started_at, finished_at, duration_ms, executed_by \
             FROM retention_trail_purges ORDER BY id DESC LIMIT $1",
            &[&limit],
        )?
        .iter()
        .map(|r| {
            let counts: BTreeMap<String, i64> = serde_json::from_str(&r.get::<_, String>(4)).unwrap_or_default();
            let kind: String = r.get(0);
            let status: String = r.get(3);
            serde_json::json!({
                "kind_name": kind_name(&kind), "years": r.get::<_, i64>(1), "cutoff": r.get::<_, String>(2),
                "status_name": if status == "done" { "清完" } else { "中途停止（下轮接着清）" },
                "counts_text": super::pg::counts_text(&counts), "total": counts.values().sum::<i64>(),
                "batches": r.get::<_, i64>(5), "longest_batch_ms": r.get::<_, i64>(6),
                "started_at": r.get::<_, String>(7), "finished_at": r.get::<_, String>(8), "duration_ms": r.get::<_, i64>(9),
                "executed_by": r.get::<_, String>(10),
            })
        })
        .collect())
}
