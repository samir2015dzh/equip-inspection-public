//! 点检数据到期清理的 PostgreSQL 实现（工单 #36）。清什么、扣下什么见上一级模块说明。
//!
//! 谁来删：留痕表的删除护栏（`pg/schema_v1.sql` 末尾「留痕护栏」）只对「表的主人（迁移账号）+ 本事务 `SET LOCAL ei.retention_purge = 'on'`」放行，
//! 应用账号照旧没有这些表的 DELETE 权限。所以清理一律用迁移账号连接（`MAIN_PG_MIGRATE_URL`）：
//!   - 自动：备份进程（`main backup-worker`，本来就持有迁移账号做恢复写回）里起一个独立的清理线程（[`spawn_in_backup_worker`]），
//!     不占后台进程的定时告警线程与导入车道；在夜间执行时段里按检查间隔看一次，有到期数据就清；
//!   - 手动：命令行 `equip-inspection main retention status|plan|run`（[`cli`]），`plan` 即 dry-run。
//!
//! 8 条写操作规矩怎么落实：
//!   ① 写事务一律走 `pg::write_tx`（死锁/序列化失败/等锁超时自动重试）；
//!   ② 单个写事务只清一台设备的一小批班次（默认 50 班，MAIN_RETENTION_BATCH_SHIFTS），目标 200 ms 内；删文件在提交之后；
//!   ③ 锁序：先锁这台设备的行（`lock_devices`），再删设备下的行，最后写这台设备自己的进度行（retention_purge_devices，一设备一行）；
//!     点检月汇总行（retention_purges）只在收尾的短事务里写一次，不在每批里争；
//!   ④ 删除按精确的班次/编号条件，不扫表；
//!   ⑤ 删设备的点检链（点检记录、事件）之前先锁设备行，与摆渡导入、更正、复核等写同一台设备的操作按同一锁序排队；
//!   ⑥ 按点检月 → 按设备 → 按小批，每批之间真停（MAIN_RETENTION_PAUSE_MS）；每批删除与这台设备的计数在同一个事务里提交，
//!     中途停止或崩溃，下轮按库里实际剩下的数据接着删，不重复、不漏删，计数不重不漏；
//!   ⑦ 后台连接的等锁超时与慢事务日志沿用 `pg` 模块（单个写事务超过 200 ms 记日志）；
//!   ⑧ 要删哪些班次、扣下哪些班次先在写事务外读出（只读），写事务里锁住设备后只按这批班次复核一遍扣留条件再删。
//! 多线程：同一个点检月里的设备分给 MAIN_RETENTION_THREADS 个线程（默认 2），每个线程一条迁移账号连接，各锁各的设备，互不等待。

use super::{CONFIRM_WORD, DISABLE_ENV, RetentionPolicy, cutoff_day, due_on, months_between, next_month};
use crate::MainConfig;
use crate::monthly_package::monthly_dir;
use crate::photos::{original_path, work_path};
use crate::pg::{PgConfig, lock_devices, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use crate::watchdog;
use anyhow::Context;
use chrono::NaiveDate;
use ei_core::calendar::{InspectionMonth, factory_now, inspection_month_of};
use postgres::{Client, GenericClient, NoTls};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 自动清理在操作留痕与清理登记里的执行者名。
pub const RETENTION_ACTOR: &str = "到期清理（后台）";

const OWNER_REQUIRED: &str = "到期清理须用迁移账号（表的主人，MAIN_PG_MIGRATE_URL）执行：留痕表的删除只对它在清理事务里放行";

/// 「事件已结束且满期」：没在进行（或已作废）、没有争议保留、结束日（作废/关闭/最后一次出现）不晚于截止日。$4 = 截止日。
const EVENT_EXPIRED: &str = "((e.state <> 'open' OR e.void_state = 'voided') AND e.dispute_hold = 0 \
     AND substr(COALESCE(e.voided_at, e.closed_at, e.last_seen_at), 1, 10) <= $4)";

/// 一班里各点检记录版本的扣留原因（取最靠前的一个；前缀数字只用来排先后，给人看时去掉）。
/// 参数：$1 设备，$4 截止日；`{scope}` 换成限定 s 的条件。
const HOLD_REASONS: &str = "CASE \
     WHEN EXISTS (SELECT 1 FROM flags f WHERE f.submission_id = s.id AND f.dispute_hold <> 0) THEN '1标红争议保留' \
     WHEN EXISTS (SELECT 1 FROM abnormal_events e WHERE e.device_id = $1 AND (e.opened_submission_id = s.id OR e.closed_submission_id = s.id) AND e.dispute_hold <> 0) THEN '2异常事件争议保留' \
     WHEN EXISTS (SELECT 1 FROM flags f WHERE f.submission_id = s.id AND f.reviewed_at IS NULL) THEN '3标红待复核' \
     WHEN EXISTS (SELECT 1 FROM record_queries q WHERE q.submission_id = s.id AND q.resolved_at IS NULL) THEN '4疑问未跟进' \
     WHEN EXISTS (SELECT 1 FROM abnormal_events e WHERE e.device_id = $1 AND (e.opened_submission_id = s.id OR e.closed_submission_id = s.id) AND e.state = 'open' AND e.void_state <> 'voided') THEN '5关联异常事件未关闭' \
     WHEN EXISTS (SELECT 1 FROM abnormal_events e WHERE e.device_id = $1 AND (e.opened_submission_id = s.id OR e.closed_submission_id = s.id) AND NOT {expired}) THEN '6关联异常事件未满保留期' \
     END";

fn hold_reasons_sql() -> String {
    HOLD_REASONS.replace("{expired}", EVENT_EXPIRED)
}

/// 去掉排序前缀。
fn reason_text(reason: &str) -> String {
    reason.chars().skip(1).collect()
}

/// 某设备某段日期里的全部班次与扣留原因（只读，事务外）。$1 设备 $2 起 $3 止 $4 截止日。
fn shift_plan_sql() -> String {
    format!(
        "WITH shifts AS ( \
             SELECT biz_date, shift_key FROM submissions WHERE device_id = $1 AND biz_date BETWEEN $2 AND $3 \
             UNION SELECT biz_date, shift_key FROM shift_exceptions WHERE device_id = $1 AND biz_date BETWEEN $2 AND $3 \
             UNION SELECT biz_date, shift_key FROM missed_shift_verdicts WHERE device_id = $1 AND biz_date BETWEEN $2 AND $3 \
             UNION SELECT biz_date, shift_key FROM shift_hour_entries WHERE device_id = $1 AND biz_date BETWEEN $2 AND $3 \
         ), reasons AS ( \
             SELECT s.biz_date, s.shift_key, {reasons} AS reason FROM submissions s WHERE s.device_id = $1 AND s.biz_date BETWEEN $2 AND $3 \
         ) \
         SELECT sh.biz_date, sh.shift_key, \
                (SELECT min(r.reason) FROM reasons r WHERE r.biz_date = sh.biz_date AND r.shift_key = sh.shift_key) \
         FROM shifts sh ORDER BY 1, 2",
        reasons = hold_reasons_sql()
    )
}

/// 写事务里对一批班次复核扣留（锁住设备之后）。$1 设备 $2 日期数组 $3 班次数组 $4 截止日。
fn recheck_sql() -> String {
    format!(
        "SELECT DISTINCT s.biz_date, s.shift_key FROM submissions s \
         WHERE s.device_id = $1 AND (s.biz_date, s.shift_key) IN (SELECT * FROM unnest($2::text[], $3::text[])) AND ({reasons}) IS NOT NULL",
        reasons = hold_reasons_sql()
    )
}

/// 这台设备在这个点检月里可以清的异常事件：结束日落在本月、已满期、引用的点检记录都已不在或本轮要清（$5），
/// 扣下的班次还引用着就一起留。$1 设备 $2 起 $3 止 $4 截止日。
fn events_sql() -> String {
    format!(
        "SELECT e.id FROM abnormal_events e WHERE e.device_id = $1 AND {EVENT_EXPIRED} \
         AND substr(COALESCE(e.voided_at, e.closed_at, e.last_seen_at), 1, 10) BETWEEN $2 AND $3 \
         AND NOT EXISTS (SELECT 1 FROM submissions s WHERE (s.id = e.opened_submission_id OR s.id = e.closed_submission_id) AND s.id <> ALL($5)) \
         ORDER BY e.id"
    )
}

/// 结束日落在本月、但还被扣下的点检记录引用着的事件条数（扣下说明用）。参数同上。
fn kept_events_sql() -> String {
    format!(
        "SELECT count(*) FROM abnormal_events e WHERE e.device_id = $1 AND {EVENT_EXPIRED} \
         AND substr(COALESCE(e.voided_at, e.closed_at, e.last_seen_at), 1, 10) BETWEEN $2 AND $3 \
         AND EXISTS (SELECT 1 FROM submissions s WHERE (s.id = e.opened_submission_id OR s.id = e.closed_submission_id) AND s.id <> ALL($5))"
    )
}

/// 一批班次里的点检记录编号（只读）。$1 设备 $2 日期数组 $3 班次数组。
const SHIFT_SUBMISSIONS: &str = "SELECT id FROM submissions WHERE device_id = $1 AND (biz_date, shift_key) IN (SELECT * FROM unnest($2::text[], $3::text[]))";

/// 一台设备在一个点检月里的清理计划（事务外读出）。
#[derive(Debug, Default, Clone)]
pub struct DevicePlan {
    /// 设备号
    pub device_id: i64,
    /// 要清的班次（日期, 班次键），按时间先后
    pub shifts: Vec<(String, String)>,
    /// 扣下的班次：原因 → 班次数
    pub kept: BTreeMap<String, i64>,
    /// 要清的班次里的点检记录编号（含各版本）
    pub submissions: Vec<i64>,
    /// 要清的异常事件编号
    pub events: Vec<i64>,
    /// 被扣下的点检记录引用着、这轮不清的事件条数
    pub kept_events: i64,
    /// 要清的拦截区已处理记录条数
    pub held_records: i64,
    /// 拦截区还待处理、不清的条数
    pub kept_held_records: i64,
}

impl DevicePlan {
    fn is_empty(&self) -> bool {
        self.shifts.is_empty() && self.events.is_empty() && self.held_records == 0
    }
}

/// 日期区间右端的「次日」文本（held_at 是带时刻的文本，用左闭右开比较）。
fn day_after(day: NaiveDate) -> String {
    day.succ_opt().expect("日期在范围内").to_string()
}

/// 读出一台设备在一个点检月里的清理计划（只读）。
pub fn plan_device(db: &mut impl GenericClient, device_id: i64, month: &InspectionMonth, cutoff: NaiveDate) -> anyhow::Result<DevicePlan> {
    let (from, to, cutoff_text) = (month.first_day.to_string(), month.last_day.to_string(), cutoff.to_string());
    let mut plan = DevicePlan { device_id, ..DevicePlan::default() };
    for row in db.query(&shift_plan_sql(), &[&device_id, &from, &to, &cutoff_text])? {
        let reason: Option<String> = row.try_get(2)?;
        match reason {
            Some(reason) => *plan.kept.entry(reason_text(&reason)).or_default() += 1,
            None => plan.shifts.push((row.try_get(0)?, row.try_get(1)?)),
        }
    }
    let dates: Vec<&str> = plan.shifts.iter().map(|(d, _)| d.as_str()).collect();
    let keys: Vec<&str> = plan.shifts.iter().map(|(_, k)| k.as_str()).collect();
    plan.submissions = db.query(SHIFT_SUBMISSIONS, &[&device_id, &dates, &keys])?.iter().map(|r| r.get(0)).collect();
    let args: [&(dyn postgres::types::ToSql + Sync); 5] = [&device_id, &from, &to, &cutoff_text, &plan.submissions];
    plan.events = db.query(&events_sql(), &args)?.iter().map(|r| r.get(0)).collect();
    plan.kept_events = db.query_one(&kept_events_sql(), &args)?.try_get(0)?;
    let end = day_after(month.last_day);
    let held = "SELECT count(*) FILTER (WHERE state <> 'pending'), count(*) FILTER (WHERE state = 'pending') FROM held_records WHERE device_id = $1 AND held_at >= $2 AND held_at < $3";
    let row = db.query_one(held, &[&device_id, &from, &end])?;
    plan.held_records = row.try_get(0)?;
    plan.kept_held_records = row.try_get(1)?;
    Ok(plan)
}

/// 一批删除的结果。
#[derive(Debug, Default, Clone)]
pub struct BatchOutcome {
    /// 各表删除条数
    pub counts: BTreeMap<String, i64>,
    /// 删掉登记、提交后要删的照片文件（分区, 文件名）
    pub files: Vec<(String, String)>,
    /// 写事务里复核时新发现要扣下的班次数（读计划之后才被标争议保留等）
    pub newly_held: i64,
}

impl BatchOutcome {
    fn add(&mut self, table: &str, n: u64) {
        if n > 0 {
            *self.counts.entry(table.to_string()).or_default() += n as i64;
        }
    }
    fn total(&self) -> i64 {
        self.counts.values().sum()
    }
}

/// 设备进度行：没有就建，有就加上这一批的计数（同一事务里，设备行锁之后）。
/// 以前没删成的文件并进这一批的待删名单一起再删，不能被新名单盖掉——盖掉就再没人记得要删它（工单 #99）。
fn record_progress(tx: &mut postgres::Transaction<'_>, label: &str, device_id: i64, outcome: &mut BatchOutcome) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO retention_purge_devices(month_label, device_id, updated_at) VALUES ($1, $2, $3) ON CONFLICT (month_label, device_id) DO NOTHING",
        &[&label, &device_id, &now_text()],
    )?;
    let row = tx.query_one("SELECT counts_json, files_pending FROM retention_purge_devices WHERE month_label = $1 AND device_id = $2 FOR UPDATE", &[&label, &device_id])?;
    let (stored, pending): (String, String) = (row.try_get(0)?, row.try_get(1)?);
    for file in parse_pending(&pending) {
        if !outcome.files.contains(&file) {
            outcome.files.push(file);
        }
    }
    let mut counts: BTreeMap<String, i64> = serde_json::from_str(&stored).unwrap_or_default();
    for (table, n) in &outcome.counts {
        *counts.entry(table.clone()).or_default() += n;
    }
    tx.execute(
        "UPDATE retention_purge_devices SET counts_json = $3, batches = batches + 1, files_pending = $4, updated_at = $5 WHERE month_label = $1 AND device_id = $2",
        &[&label, &device_id, &serde_json::to_string(&counts)?, &pending_text(&outcome.files)?, &now_text()],
    )?;
    Ok(())
}

/// 待删文件名单（进度行 files_pending）的读与写：[[分区, 文件名], …]。
fn parse_pending(text: &str) -> Vec<(String, String)> {
    serde_json::from_str(text).unwrap_or_default()
}

fn pending_text(files: &[(String, String)]) -> anyhow::Result<String> {
    Ok(serde_json::to_string(files)?)
}

/// 文件删过之后把待删名单改成只剩没删成的，下轮（[`remove_leftover_files`]）接着删。
fn settle_pending(client: &mut impl GenericClient, label: &str, device_id: i64, left: &[(String, String)]) -> anyhow::Result<()> {
    client.execute("UPDATE retention_purge_devices SET files_pending = $3 WHERE month_label = $1 AND device_id = $2", &[&label, &device_id, &pending_text(left)?])?;
    Ok(())
}

/// 删一批班次（一个短写事务）：锁设备 → 复核扣留 → 先子表后主表删 → 记这台设备的进度。
pub fn delete_shift_batch(client: &mut Client, label: &str, device_id: i64, shifts: &[(String, String)], cutoff: NaiveDate) -> anyhow::Result<BatchOutcome> {
    let cutoff_text = cutoff.to_string();
    write_tx(client, "到期清理一批班次", |tx| {
        tx.batch_execute("SET LOCAL ei.retention_purge = 'on'")?;
        lock_devices(tx, &[device_id])?;
        let dates: Vec<&str> = shifts.iter().map(|(d, _)| d.as_str()).collect();
        let keys: Vec<&str> = shifts.iter().map(|(_, k)| k.as_str()).collect();
        let held: Vec<(String, String)> =
            tx.query(&recheck_sql(), &[&device_id, &dates, &keys, &cutoff_text])?.iter().map(|r| (r.get(0), r.get(1))).collect();
        let mut outcome = BatchOutcome { newly_held: held.len() as i64, ..BatchOutcome::default() };
        let (dates, keys): (Vec<&str>, Vec<&str>) =
            shifts.iter().filter(|s| !held.contains(s)).map(|(d, k)| (d.as_str(), k.as_str())).unzip();
        if dates.is_empty() {
            return Ok(outcome);
        }
        let in_shifts = "(biz_date, shift_key) IN (SELECT * FROM unnest($2::text[], $3::text[]))";
        let ids: Vec<i64> = tx.query(SHIFT_SUBMISSIONS, &[&device_id, &dates, &keys])?.iter().map(|r| r.get(0)).collect();
        // 先子表后主表；只有「点检项 → 点检记录」一条外键，其余按编号精确删。
        // 留痕表（标红复核、疑问、更正、期后修订）不在这里删：按项目方 2026-12-14 定的留痕保留期另清（trail.rs），默认永久保留
        outcome.add("flags", tx.execute("DELETE FROM flags WHERE submission_id = ANY($1)", &[&ids])?);
        let photos: Vec<(String, String)> = tx
            .query("DELETE FROM photo_files WHERE submission_id = ANY($1) RETURNING partition, name", &[&ids])?
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        outcome.add("photo_files", photos.len() as u64);
        outcome.files = photos;
        outcome.add("submission_items", tx.execute("DELETE FROM submission_items WHERE submission_id = ANY($1)", &[&ids])?);
        outcome.add("submissions", tx.execute("DELETE FROM submissions WHERE id = ANY($1)", &[&ids])?);
        for table in ["shift_exceptions", "missed_shift_verdicts", "shift_hour_entries"] {
            outcome.add(table, tx.execute(&format!("DELETE FROM {table} WHERE device_id = $1 AND {in_shifts}"), &[&device_id, &dates, &keys])?);
        }
        record_progress(tx, label, device_id, &mut outcome)?;
        Ok(outcome)
    })
}

/// 删一批异常事件与拦截区已处理记录（一个短写事务）：锁设备后按同样条件复核再删。
pub fn delete_event_batch(client: &mut Client, label: &str, device_id: i64, month: &InspectionMonth, events: &[i64], held_limit: i64, cutoff: NaiveDate) -> anyhow::Result<BatchOutcome> {
    let (from, to, cutoff_text, end) = (month.first_day.to_string(), month.last_day.to_string(), cutoff.to_string(), day_after(month.last_day));
    write_tx(client, "到期清理一批事件", |tx| {
        tx.batch_execute("SET LOCAL ei.retention_purge = 'on'")?;
        lock_devices(tx, &[device_id])?;
        let mut outcome = BatchOutcome::default();
        if !events.is_empty() {
            let deleted: Vec<i64> = tx
                .query(
                    &format!(
                        "DELETE FROM abnormal_events e WHERE e.id = ANY($5) AND e.device_id = $1 AND {EVENT_EXPIRED} \
                         AND substr(COALESCE(e.voided_at, e.closed_at, e.last_seen_at), 1, 10) BETWEEN $2 AND $3 \
                         AND NOT EXISTS (SELECT 1 FROM submissions s WHERE s.id = e.opened_submission_id OR s.id = e.closed_submission_id) RETURNING e.id"
                    ),
                    &[&device_id, &from, &to, &cutoff_text, &events],
                )?
                .iter()
                .map(|r| r.get(0))
                .collect();
            outcome.add("abnormal_events", deleted.len() as u64); // 删项迁移留痕按留痕保留期另清（trail.rs）
        }
        if held_limit > 0 {
            outcome.add(
                "held_records",
                tx.execute(
                    "DELETE FROM held_records WHERE id IN (SELECT id FROM held_records WHERE device_id = $1 AND held_at >= $2 AND held_at < $3 AND state <> 'pending' ORDER BY id LIMIT $4)",
                    &[&device_id, &from, &end, &held_limit],
                )?,
            );
        }
        if outcome.total() > 0 {
            record_progress(tx, label, device_id, &mut outcome)?;
        }
        Ok(outcome)
    })
}

/// 删一个文件（只读的先去掉只读）。不存在算删过。
fn remove_file(path: &std::path::Path) -> std::io::Result<bool> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut permissions = metadata.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)] // 只对要删的这一个文件去掉只读，随即删除
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    std::fs::remove_file(path).map(|_| true)
}

/// 删掉照片文件（原图与工作副本，库已提交之后），返回（删掉的文件数, 没删成的照片）。没删成的由调用方留在待删名单里，下轮补删。
fn remove_photos(config: &MainConfig, files: &[(String, String)]) -> (i64, Vec<(String, String)>) {
    let (mut removed, mut left) = (0, Vec::new());
    for (partition, name) in files {
        let mut stuck = false;
        for path in [original_path(config, partition, name), work_path(config, partition, name)] {
            match remove_file(&path) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => {
                    stuck = true;
                    tracing::warn!("[到期清理] 照片文件 {} 删除失败（库里已清，下轮补删）：{error}", path.display());
                }
            }
        }
        if stuck {
            left.push((partition.clone(), name.clone()));
        }
    }
    (removed, left)
}

/// 一台设备在一个点检月里的清理结果。
#[derive(Debug, Default, Clone)]
pub struct DeviceResult {
    /// 各表删除条数
    pub counts: BTreeMap<String, i64>,
    /// 删掉的文件数
    pub files_removed: i64,
    /// 扣下的班次：原因 → 班次数
    pub kept: BTreeMap<String, i64>,
    /// 扣下的事件条数
    pub kept_events: i64,
    /// 拦截区待处理、不清的条数
    pub kept_held_records: i64,
    /// 中途停了（执行时段结束、进程收场）没清完
    pub interrupted: bool,
    /// 最长的一批写事务耗时
    pub longest_batch: Duration,
    /// 批数
    pub batches: i64,
}

/// 清一台设备在一个点检月里的数据：事务外读计划，然后一小批一个短事务，批间停顿。`should_stop` 每批之前看一次。
pub fn purge_device(
    config: &MainConfig,
    client: &mut Client,
    policy: &RetentionPolicy,
    month: &InspectionMonth,
    cutoff: NaiveDate,
    device_id: i64,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<DeviceResult> {
    let label = month.label();
    let plan = plan_device(client, device_id, month, cutoff)?;
    let mut result = DeviceResult { kept: plan.kept.clone(), kept_events: plan.kept_events, kept_held_records: plan.kept_held_records, ..DeviceResult::default() };
    let mut first = true;
    let mut give_way = |result: &mut DeviceResult| -> bool {
        if should_stop() {
            result.interrupted = true;
            return false;
        }
        if !first && !policy.pause.is_zero() {
            std::thread::sleep(policy.pause);
        }
        first = false;
        true
    };
    let absorb = |client: &mut Client, result: &mut DeviceResult, outcome: BatchOutcome, started: Instant| -> anyhow::Result<()> {
        result.longest_batch = result.longest_batch.max(started.elapsed());
        result.batches += 1;
        for (table, n) in outcome.counts {
            *result.counts.entry(table).or_default() += n;
        }
        if outcome.newly_held > 0 {
            *result.kept.entry("清理时新标争议或待复核".into()).or_default() += outcome.newly_held;
        }
        if !outcome.files.is_empty() {
            let (removed, left) = remove_photos(config, &outcome.files);
            result.files_removed += removed;
            settle_pending(client, &label, device_id, &left)?;
        }
        Ok(())
    };
    for chunk in plan.shifts.chunks(policy.batch_shifts.max(1)) {
        if !give_way(&mut result) {
            return Ok(result);
        }
        let started = Instant::now();
        let outcome = delete_shift_batch(client, &label, device_id, chunk, cutoff)?;
        absorb(client, &mut result, outcome, started)?;
    }
    // 事件与拦截区放在班次之后：引用事件的点检记录这时已删，写事务里复核「没有点检记录还引用着」才成立
    let events = plan.events.clone();
    let mut chunks: Vec<&[i64]> = events.chunks(policy.batch_shifts.max(1)).collect();
    let mut held_left = plan.held_records;
    if chunks.is_empty() && held_left > 0 {
        chunks.push(&[]);
    }
    let held_per_batch = policy.batch_shifts.max(1) as i64 * 4;
    let mut index = 0;
    while index < chunks.len() || held_left > 0 {
        if !give_way(&mut result) {
            return Ok(result);
        }
        let ids = chunks.get(index).copied().unwrap_or(&[]);
        let limit = held_left.min(held_per_batch);
        let started = Instant::now();
        let outcome = delete_event_batch(client, &label, device_id, month, ids, limit, cutoff)?;
        let held_done = outcome.counts.get("held_records").copied().unwrap_or(0);
        held_left = if held_done < limit { 0 } else { held_left - held_done };
        absorb(client, &mut result, outcome, started)?;
        index += 1;
    }
    Ok(result)
}

/// 这个点检月里有待清数据的设备（只读；每台设备走各表的「设备 + 日期」索引）。含已报废的设备档案。
pub fn devices_with_data(db: &mut impl GenericClient, month: &InspectionMonth) -> anyhow::Result<Vec<i64>> {
    let (from, to, end) = (month.first_day.to_string(), month.last_day.to_string(), day_after(month.last_day));
    let rows = db.query(
        "SELECT d.id FROM devices d WHERE \
            EXISTS (SELECT 1 FROM submissions s WHERE s.device_id = d.id AND s.biz_date BETWEEN $1 AND $2) \
         OR EXISTS (SELECT 1 FROM shift_exceptions x WHERE x.device_id = d.id AND x.biz_date BETWEEN $1 AND $2) \
         OR EXISTS (SELECT 1 FROM missed_shift_verdicts v WHERE v.device_id = d.id AND v.biz_date BETWEEN $1 AND $2) \
         OR EXISTS (SELECT 1 FROM shift_hour_entries w WHERE w.device_id = d.id AND w.biz_date BETWEEN $1 AND $2) \
         OR EXISTS (SELECT 1 FROM held_records h WHERE h.device_id = d.id AND h.held_at >= $1 AND h.held_at < $3) \
         OR EXISTS (SELECT 1 FROM abnormal_events e WHERE e.device_id = d.id AND e.state <> 'open' \
                    AND substr(COALESCE(e.voided_at, e.closed_at, e.last_seen_at), 1, 10) BETWEEN $1 AND $2) \
         ORDER BY d.id",
        &[&from, &to, &end],
    )?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// 库里最早一天的点检数据（各设备各表取最小日期再取最小；走「设备 + 日期」索引，不扫全表）。没有数据返回 None。
pub fn earliest_data_day(db: &mut impl GenericClient) -> anyhow::Result<Option<NaiveDate>> {
    let text: Option<String> = db
        .query_one(
            "SELECT min(m) FROM devices d, LATERAL (VALUES \
                ((SELECT min(biz_date) FROM submissions WHERE device_id = d.id)), \
                ((SELECT min(biz_date) FROM shift_exceptions WHERE device_id = d.id)), \
                ((SELECT min(biz_date) FROM missed_shift_verdicts WHERE device_id = d.id)), \
                ((SELECT min(biz_date) FROM shift_hour_entries WHERE device_id = d.id)), \
                ((SELECT substr(min(held_at), 1, 10) FROM held_records WHERE device_id = d.id)), \
                ((SELECT min(substr(COALESCE(voided_at, closed_at, last_seen_at), 1, 10)) FROM abnormal_events WHERE device_id = d.id AND state <> 'open')) \
             ) AS t(m)",
            &[],
        )?
        .try_get(0)?;
    Ok(text.and_then(|t| NaiveDate::parse_from_str(&t, "%Y-%m-%d").ok()))
}

/// 当前连接是不是表的主人（迁移账号）。
pub fn is_table_owner(db: &mut impl GenericClient) -> anyhow::Result<bool> {
    Ok(db.query_one("SELECT current_user = pg_get_userbyid(relowner) FROM pg_class WHERE oid = 'record_corrections'::regclass", &[])?.try_get(0)?)
}

/// 清理前的备份关：最近一次结束的备份（成功、失败、被删、文件缺失都算）必须是成功的、事后校验没查出坏，且开始时刻在 `max_hours` 小时以内。
/// 过不了返回原因（本轮不清）。备份操作库在数据目录下（备份进程与命令行都在主系统机器上，读得到）。
pub fn backup_gate(config: &MainConfig, max_hours: u64) -> anyhow::Result<Result<String, String>> {
    let ops = crate::backup::open_ops(config)?;
    let latest: Option<(String, String, f64, Option<String>)> = ops
        .query_row(
            "SELECT state, started_at, started_epoch, verify_state FROM backup_runs WHERE state IN (?1, ?2, ?3, ?4) ORDER BY started_epoch DESC LIMIT 1",
            rusqlite::params![crate::backup::RUN_OK, crate::backup::RUN_FAILED, crate::backup::RUN_DELETED, crate::backup::RUN_MISSING],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map(Some)
        .or_else(|error| if error == rusqlite::Error::QueryReturnedNoRows { Ok(None) } else { Err(error) })?;
    let Some((state, started_at, epoch, verified)) = latest else {
        return Ok(Err("还没有任何备份记录：清理前须有一次成功的备份".into()));
    };
    if state != crate::backup::RUN_OK {
        return Ok(Err(format!("最近一次备份（{started_at}）没有成功（{state}）：先把备份弄好再清")));
    }
    // 已知坏了的备份恢复不出来，不能拿它当「清错了还能找回」的底（工单 #99）
    if verified.as_deref() == Some(crate::backup::VERIFY_FAILED) {
        return Ok(Err(format!("最近一次备份（{started_at}）校验不通过：先重新备份一次再清")));
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    let age_hours = (now - epoch) / 3600.0;
    if age_hours > max_hours as f64 {
        return Ok(Err(format!("最近一次成功备份在 {started_at}，已超过 {max_hours} 小时：先备份一次再清")));
    }
    Ok(Ok(format!("最近一次成功备份 {started_at}")))
}

/// 一个点检月这一轮的汇总。
#[derive(Debug, Default, Clone)]
pub struct MonthRound {
    /// 点检月
    pub label: String,
    /// 各表删除条数（本轮）
    pub counts: BTreeMap<String, i64>,
    /// 删除的文件数（本轮，照片 + 汇总包）
    pub files_removed: i64,
    /// 扣下的班次数
    pub kept_shifts: i64,
    /// 扣下说明
    pub kept_detail: String,
    /// 清完（否则下轮接着清）
    pub done: bool,
    /// 涉及设备台数
    pub devices: usize,
    /// 最长的一批写事务
    pub longest_batch: Duration,
    /// 批数
    pub batches: i64,
}

/// 一轮清理的结果。
#[derive(Debug, Default, Clone)]
pub struct RoundReport {
    /// 跳过的原因（备份关没过、不在时段等）；为空 = 执行了
    pub skipped: Option<String>,
    /// 截止日（这天及以前的点检数据已到期）
    pub cutoff: Option<NaiveDate>,
    /// 各点检月
    pub months: Vec<MonthRound>,
    /// 留痕表 / 操作留痕总账（设了保留年数才有）
    pub trails: Vec<super::trail::TrailRound>,
}

impl RoundReport {
    /// 本轮删掉的点检数据总条数（不含留痕）。
    pub fn total(&self) -> i64 {
        self.months.iter().map(|m| m.counts.values().sum::<i64>()).sum()
    }
}

pub(crate) fn counts_text(counts: &BTreeMap<String, i64>) -> String {
    if counts.is_empty() {
        return "无".into();
    }
    counts.iter().map(|(table, n)| format!("{table} {n}")).collect::<Vec<_>>().join("、")
}

/// 扣下说明文字。
fn kept_text(kept: &BTreeMap<String, i64>, kept_events: i64, kept_held: i64) -> String {
    let mut parts: Vec<String> = kept.iter().map(|(reason, n)| format!("{reason} {n} 班")).collect();
    if kept_events > 0 {
        parts.push(format!("异常事件 {kept_events} 条（关联记录扣下）"));
    }
    if kept_held > 0 {
        parts.push(format!("拦截区待处理 {kept_held} 条"));
    }
    parts.join("、")
}

/// 点检月收尾（一个短写事务，只在本月所有设备都清完后做）：本月没有扣下的班次时清汇总包，
/// 再把各设备进度汇总写进点检月行、记一条操作留痕。返回（本步删除条数, 要删的汇总包文件名）。
#[allow(clippy::too_many_arguments)]
fn finish_month(
    client: &mut Client,
    month: &InspectionMonth,
    policy: &RetentionPolicy,
    round: &MonthRound,
    kept_shifts: i64,
    started: Instant,
    actor: &str,
    done: bool,
    today: &str,
) -> anyhow::Result<(BTreeMap<String, i64>, Vec<String>)> {
    let (label, from, to) = (month.label(), month.first_day.to_string(), month.last_day.to_string());
    write_tx(client, "到期清理点检月收尾", |tx| {
        tx.batch_execute("SET LOCAL ei.retention_purge = 'on'")?;
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        let mut add = |table: &str, n: u64| {
            if n > 0 {
                *counts.entry(table.to_string()).or_default() += n as i64;
            }
        };
        let mut package_files = Vec::new();
        if done && kept_shifts == 0 {
            // 汇总包是点检数据的汇总，随本月数据一起清：当前版登记行与各版本文件。版本登记（monthly_package_files）、
            // 期后调整说明、批量免检批次是留痕，按留痕保留期另清（trail.rs），默认永久保留
            for row in tx.query("SELECT filename FROM monthly_package_files WHERE month_label = $1", &[&label])? {
                package_files.push(row.get::<_, String>(0));
            }
            for row in tx.query("DELETE FROM monthly_packages WHERE month_label = $1 RETURNING filename", &[&label])? {
                let name: String = row.get(0);
                add("monthly_packages", 1);
                if !package_files.contains(&name) {
                    package_files.push(name);
                }
            }
        }
        // 点检月行：各设备进度行汇总 + 本步（月级）条数累计
        let sum = |counts: &BTreeMap<String, i64>| counts.values().sum::<i64>();
        let mut total: BTreeMap<String, i64> = BTreeMap::new();
        for row in tx.query("SELECT counts_json FROM retention_purge_devices WHERE month_label = $1", &[&label])? {
            let device: BTreeMap<String, i64> = serde_json::from_str(&row.get::<_, String>(0)).unwrap_or_default();
            for (table, n) in device {
                *total.entry(table).or_default() += n;
            }
        }
        let stored: Option<String> = tx.query_opt("SELECT counts_json FROM retention_purges WHERE month_label = $1 FOR UPDATE", &[&label])?.map(|r| r.get(0));
        let already_logged: BTreeMap<String, i64> = stored.as_deref().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
        let previous_month_level = already_logged.iter().filter(|(table, _)| MONTH_LEVEL_TABLES.contains(&table.as_str()));
        for (table, n) in previous_month_level.chain(counts.iter()) {
            *total.entry(table.clone()).or_default() += n;
        }
        // 要写进留痕的条数 = 累计 − 上次收尾时登记过的，不直接用本轮条数：上一轮删完、没来得及收尾就断了的，那些条数还没留过痕，这里一并补上
        let unlogged: BTreeMap<String, i64> = total
            .iter()
            .map(|(table, n)| (table.clone(), n - already_logged.get(table).copied().unwrap_or(0)))
            .filter(|(_, n)| *n > 0)
            .collect();
        let made_up = sum(&unlogged) > sum(&round.counts) + sum(&counts);
        let elapsed_ms = started.elapsed().as_millis() as i64;
        let now = now_text();
        tx.execute(
            "INSERT INTO retention_purges(month_label, month_start, month_end, due_on, retention_years, status, started_at, executed_by) \
             VALUES ($1, $2, $3, $4, $5, 'running', $6, $7) ON CONFLICT (month_label) DO NOTHING",
            &[&label, &from, &to, &due_on(month, policy.years).to_string(), &i64::from(policy.years), &now, &actor],
        )?;
        tx.execute(
            "UPDATE retention_purges SET status = $2, rounds = rounds + $3, counts_json = $4, files_removed = files_removed + $5, \
             kept_shifts = $6, kept_detail = $7, finished_at = $8, duration_ms = duration_ms + $9, executed_by = $10, \
             checked_on = CASE WHEN $2 = 'done' THEN $11 ELSE checked_on END WHERE month_label = $1",
            &[
                &label,
                &if done { "done" } else { "running" },
                &i64::from(!unlogged.is_empty()),
                &serde_json::to_string(&total)?,
                &round.files_removed,
                &kept_shifts,
                &round.kept_detail,
                &if done { Some(now.clone()) } else { None },
                &elapsed_ms,
                &actor,
                &today,
            ],
        )?;
        if !unlogged.is_empty() {
            let kept = if round.kept_detail.is_empty() { String::new() } else { format!("；扣下：{}", round.kept_detail) };
            audit(
                tx,
                actor,
                "到期清理",
                &format!(
                    "点检月 {label}（保留 {} 年，{} 到期）{}：设备 {} 台，删除 {}{}；文件 {} 个；耗时 {} 毫秒，最长一批 {} 毫秒{kept}",
                    policy.years,
                    due_on(month, policy.years),
                    if done { "清完" } else { "中途停止，下轮接着清" },
                    round.devices,
                    counts_text(&unlogged),
                    if made_up { "（含上次中断、当时没来得及登记的）" } else { "" },
                    round.files_removed,
                    elapsed_ms,
                    round.longest_batch.as_millis(),
                ),
            )?;
        }
        Ok((counts, package_files.clone()))
    })
}

/// 点检月级（不按设备）清的表：收尾时直接累计在点检月行里。
const MONTH_LEVEL_TABLES: [&str; 1] = ["monthly_packages"];

/// 清一个点检月：设备分给多个线程（各自一条迁移账号连接），全部清完再收尾。
#[allow(clippy::too_many_arguments)]
pub fn purge_month(
    config: &MainConfig,
    connect: &(dyn Fn() -> anyhow::Result<Client> + Sync),
    main: &mut Client,
    policy: &RetentionPolicy,
    month: &InspectionMonth,
    cutoff: NaiveDate,
    today: NaiveDate,
    actor: &str,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<MonthRound> {
    let started = Instant::now();
    let devices = devices_with_data(main, month)?;
    let mut round = MonthRound { label: month.label(), devices: devices.len(), ..MonthRound::default() };
    let queue = Mutex::new(devices.into_iter().collect::<VecDeque<i64>>());
    let results: Mutex<Vec<DeviceResult>> = Mutex::new(Vec::new());
    let failure: Mutex<Option<anyhow::Error>> = Mutex::new(None);
    let failed = AtomicBool::new(false);
    let stop_all = || should_stop() || failed.load(Ordering::Relaxed);
    let threads = policy.threads.max(1).min(queue.lock().map(|q| q.len()).unwrap_or(1).max(1));
    let pulse = watchdog::current();
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                pulse.iter().for_each(watchdog::attach);
                let run = || -> anyhow::Result<()> {
                    let mut client = connect()?;
                    loop {
                        let Some(device_id) = queue.lock().ok().and_then(|mut q| q.pop_front()) else { return Ok(()) };
                        watchdog::touch(&format!("清理点检月 {} 设备 {device_id}", month.label()));
                        let result = purge_device(config, &mut client, policy, month, cutoff, device_id, &stop_all)?;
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
    let results = results.into_inner().unwrap_or_default();
    let leftover = queue.into_inner().map(|q| q.len()).unwrap_or(0);
    let mut kept: BTreeMap<String, i64> = BTreeMap::new();
    let (mut kept_events, mut kept_held) = (0, 0);
    let mut interrupted = leftover > 0;
    for result in &results {
        for (table, n) in &result.counts {
            *round.counts.entry(table.clone()).or_default() += n;
        }
        for (reason, n) in &result.kept {
            *kept.entry(reason.clone()).or_default() += n;
        }
        kept_events += result.kept_events;
        kept_held += result.kept_held_records;
        round.files_removed += result.files_removed;
        round.longest_batch = round.longest_batch.max(result.longest_batch);
        round.batches += result.batches;
        interrupted |= result.interrupted;
    }
    let error = failure.into_inner().ok().flatten();
    round.kept_shifts = kept.values().sum();
    round.kept_detail = kept_text(&kept, kept_events, kept_held);
    round.done = !interrupted && error.is_none();
    // 中途停了或出错也写一次点检月行与留痕（已删的条数不丢），状态留 running，下轮接着清
    let (month_counts, package_files) = finish_month(main, month, policy, &round, round.kept_shifts, started, actor, round.done, &today.to_string())?;
    for (table, n) in month_counts {
        *round.counts.entry(table).or_default() += n;
    }
    for name in package_files {
        match remove_file(&monthly_dir(config).join(&name)) {
            Ok(true) => round.files_removed += 1,
            Ok(false) => {}
            Err(error) => tracing::warn!("[到期清理] 汇总包文件 {name} 删除失败（库里已清，下轮补删）：{error}"),
        }
    }
    if let Some(error) = error {
        return Err(error.context(format!("到期清理点检月 {}", month.label())));
    }
    Ok(round)
}

/// 上轮崩溃或没删成留下的待删文件（照片与汇总包）：库里登记已删，文件补删（幂等，不存在算删过）；照片还删不掉的继续留在名单里。
fn remove_leftover_files(config: &MainConfig, db: &mut Client) -> anyhow::Result<i64> {
    let mut removed = 0;
    for row in db.query("SELECT month_label, device_id, files_pending FROM retention_purge_devices WHERE files_pending <> '[]'", &[])? {
        let (label, device_id): (String, i64) = (row.get(0), row.get(1));
        let (gone, left) = remove_photos(config, &parse_pending(&row.get::<_, String>(2)));
        removed += gone;
        settle_pending(db, &label, device_id, &left)?;
    }
    // 汇总包：点检月清完、当前版登记行已随收尾事务删掉，而文件名还在版本登记（留痕）里的，就是本该删掉的文件
    let packages = db.query(
        "SELECT f.filename FROM monthly_package_files f JOIN retention_purges p ON p.month_label = f.month_label \
         WHERE p.status = 'done' AND NOT EXISTS (SELECT 1 FROM monthly_packages m WHERE m.month_label = f.month_label)",
        &[],
    )?;
    for row in packages {
        let path = monthly_dir(config).join(row.get::<_, String>(0));
        match remove_file(&path) {
            Ok(gone) => removed += i64::from(gone),
            Err(error) => tracing::warn!("[到期清理] 汇总包文件 {} 删除失败（库里已清，下轮再试）：{error}", path.display()),
        }
    }
    Ok(removed)
}

/// 删过数据、但收尾没做成的点检月（只读）：设备进度行比点检月行新，或点检月行还停在「清理中」。
///
/// 为什么要单独找：平时从「最早还有数据的那天」往后逐月清。进程恰好在最后一批删完、收尾之前断掉（停电、被杀）时，
/// 这个月已经没有数据，按数据找就再也找不到它——汇总包永远不清、清理登记和操作留痕永远缺这一笔。
fn unfinished_months(db: &mut impl GenericClient) -> anyhow::Result<Vec<InspectionMonth>> {
    let rows = db.query(
        "SELECT month_label FROM retention_purge_devices d LEFT JOIN retention_purges p USING (month_label) \
          WHERE p.finished_at IS NULL OR p.status <> 'done' OR d.updated_at > p.finished_at \
         UNION SELECT month_label FROM retention_purges WHERE status <> 'done'",
        &[],
    )?;
    // 点检月文字以首日 YYYY-MM-DD 开头（InspectionMonth::label）
    rows.iter()
        .map(|row| {
            let label: String = row.get(0);
            let first = label.get(..10).and_then(|day| NaiveDate::parse_from_str(day, "%Y-%m-%d").ok());
            first.map(inspection_month_of).with_context(|| format!("清理登记里的点检月「{label}」认不出是哪个月"))
        })
        .collect()
}

/// 已清过的点检月行：状态与最近清完收尾的清理日（同一清理日收过尾的已清完月份本轮不再复查）。
fn month_rows(db: &mut impl GenericClient) -> anyhow::Result<BTreeMap<String, (String, Option<String>)>> {
    Ok(db
        .query("SELECT month_label, status, checked_on FROM retention_purges", &[])?
        .iter()
        .map(|r| (r.get(0), (r.get(1), r.get(2))))
        .collect())
}

/// 跑一轮：核对账号 → 备份关 → 补删上轮遗留文件 → 从最早有数据的点检月到已到期的最后一个点检月逐月清，
/// 上次没收成尾的点检月（数据可能已经删光）也一并补做收尾。
/// `connect` 给每个清理线程开一条迁移账号连接；`should_stop` 每批之前看一次（执行时段结束、进程收场、恢复数据开始）。
pub fn run_round(
    config: &MainConfig,
    connect: &(dyn Fn() -> anyhow::Result<Client> + Sync),
    policy: &RetentionPolicy,
    today: NaiveDate,
    actor: &str,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<RoundReport> {
    let mut report = RoundReport::default();
    if let Some(message) = crate::restore::maintenance_message(config) {
        report.skipped = Some(message);
        return Ok(report);
    }
    let mut main = connect()?;
    anyhow::ensure!(is_table_owner(&mut main)?, OWNER_REQUIRED);
    if let Err(reason) = backup_gate(config, policy.backup_max_age_hours)? {
        report.skipped = Some(reason);
        return Ok(report);
    }
    remove_leftover_files(config, &mut main)?;
    let cutoff = cutoff_day(today, policy.years);
    report.cutoff = Some(cutoff);
    let rows = month_rows(&mut main)?;
    let today_text = today.to_string();
    let mut months = match earliest_data_day(&mut main)? {
        Some(earliest) => months_between(earliest, cutoff),
        None => Vec::new(),
    };
    let mut unfinished = unfinished_months(&mut main)?;
    unfinished.retain(|month| month.last_day <= cutoff); // 保留年数调长后又没到期的，不接着清
    for month in &unfinished {
        if !months.iter().any(|known| known.first_day == month.first_day) {
            months.push(*month);
        }
    }
    months.sort_by_key(|month| month.first_day);
    let mut stopped = false;
    for month in months {
        if should_stop() {
            stopped = true;
            break;
        }
        let rescanned_today = matches!(rows.get(&month.label()), Some((status, Some(checked))) if status == "done" && checked == &today_text);
        if rescanned_today {
            continue; // 今天已清完、复查过
        }
        let needs_finish = unfinished.iter().any(|known| known.first_day == month.first_day);
        if !needs_finish && !rows.contains_key(&month.label()) && devices_with_data(&mut main, &month)?.is_empty() {
            continue; // 从没清过、也没有数据的月份不建登记行
        }
        let round = purge_month(config, connect, &mut main, policy, &month, cutoff, today, actor, should_stop)?;
        let stop_here = !round.done;
        report.months.push(round);
        if stop_here {
            stopped = true;
            break;
        }
    }
    // 留痕表与操作留痕总账：缺省永久保留；部署方设了保留年数才清（项目方 2026-12-14 定），放在点检数据之后
    for (kind, years) in [("trail", policy.trail_years), ("audit", policy.audit_years)] {
        let Some(years) = years else { continue };
        if stopped || should_stop() {
            break;
        }
        let round = super::trail::purge_kind(connect, &mut main, policy, kind, years, today, actor, should_stop)?;
        stopped = round.interrupted;
        report.trails.push(round);
    }
    Ok(report)
}

/// 迁移账号连接（应用会话设置用后台口径：等锁超时等），给清理线程用。
fn migrator_connector(pg: &PgConfig) -> anyhow::Result<impl Fn() -> anyhow::Result<Client> + Sync + use<>> {
    let mut base = pg.migrator.clone().context(OWNER_REQUIRED)?;
    let mut settings = pg.background.clone();
    settings.application_name = "equip-main-retention".into();
    crate::pg::apply_session(&mut base, &settings);
    Ok(move || base.connect(NoTls).context("用迁移账号连 PostgreSQL（到期清理）"))
}

/// 自动清理一轮（备份进程里的清理线程调）：关着、不在执行时段都跳过。
pub fn run_if_due(config: &MainConfig, pg: &PgConfig, policy: &RetentionPolicy, stop: &AtomicBool) -> anyhow::Result<RoundReport> {
    if !policy.enabled {
        return Ok(RoundReport { skipped: Some(format!("已设 {DISABLE_ENV}=1，自动清理关闭")), ..RoundReport::default() });
    }
    let now = factory_now();
    if !policy.in_window(now.time()) {
        return Ok(RoundReport { skipped: Some(format!("不在执行时段 {}", policy.window_text())), ..RoundReport::default() });
    }
    let connect = migrator_connector(pg)?;
    let should_stop = || stop.load(Ordering::Relaxed) || !policy.in_window(factory_now().time()) || crate::restore::maintenance_message(config).is_some();
    let report = run_round(config, &connect, policy, now.date_naive(), RETENTION_ACTOR, &should_stop)?;
    log_report(&report);
    Ok(report)
}

fn log_report(report: &RoundReport) {
    if let Some(reason) = &report.skipped {
        tracing::info!("[到期清理] 本轮跳过：{reason}");
        return;
    }
    for month in &report.months {
        tracing::info!(
            "[到期清理] 点检月 {}：{}，删除 {}，文件 {} 个，{} 批、最长一批 {} 毫秒{}",
            month.label,
            if month.done { "清完" } else { "中途停止" },
            counts_text(&month.counts),
            month.files_removed,
            month.batches,
            month.longest_batch.as_millis(),
            if month.kept_detail.is_empty() { String::new() } else { format!("；扣下：{}", month.kept_detail) }
        );
    }
    for trail in report.trails.iter().filter(|t| t.total() > 0) {
        tracing::info!(
            "[到期清理] {}（保留 {} 年）：{}，删除 {}，{} 批、最长一批 {} 毫秒",
            super::trail::kind_name(trail.kind),
            trail.years,
            if trail.interrupted { "中途停止" } else { "清完" },
            counts_text(&trail.counts),
            trail.batches,
            trail.longest_batch.as_millis()
        );
    }
}

/// 在备份进程里起清理线程；配置有误、没配迁移账号时起不来，返回原因。
/// 线程按检查间隔循环，出错只记日志、下轮重试，连着出错由看护告警（工单 #64）。
pub fn spawn_in_backup_worker(config: &MainConfig, pg: &PgConfig, board: &mut watchdog::Board) -> anyhow::Result<std::thread::JoinHandle<()>> {
    let policy = RetentionPolicy::from_env().context("到期清理的配置有误")?;
    anyhow::ensure!(pg.migrator.is_some(), "备份进程没有配迁移账号（MAIN_PG_MIGRATE_URL）");
    let (config, pg) = (config.clone(), pg.clone());
    tracing::info!(
        "[到期清理] 清理线程已启动：点检数据保留 {} 年，留痕表{}，操作留痕总账{}，执行时段 {}，{} 个线程，每批 {} 班",
        policy.years,
        super::years_text(policy.trail_years),
        super::years_text(policy.audit_years),
        policy.window_text(),
        policy.threads,
        policy.batch_shifts
    );
    let pulse = board.thread("到期清理线程", policy.check_interval);
    Ok(std::thread::spawn(move || {
        watchdog::attach(&pulse);
        let stop = AtomicBool::new(false);
        loop {
            pulse.doing("一轮到期清理");
            let outcome = ei_core::fault::guard("到期清理", || run_if_due(&config, &pg, &policy, &stop));
            match outcome {
                // 白天跳过的那些轮次不算「好了」：夜里没清成的，要一直告警到下一夜清成为止
                Ok(report) if report.skipped.is_some() => pulse.doing("等执行时段"),
                outcome => {
                    let outcome = outcome.map(|_| ());
                    if pulse.round_done(&outcome) && let Err(error) = &outcome {
                        tracing::warn!("[到期清理] 本轮失败，下轮重试：{error:#}");
                    }
                }
            }
            std::thread::sleep(policy.check_interval);
        }
    }))
}

// ---------------------------------------------------------------------------------------------
// 管理端页面、报表与只读 API 用（应用账号只读清理登记）
// ---------------------------------------------------------------------------------------------

/// 已清理到哪天：有删过数据的点检月里最晚的截止日。没清过返回 None。
pub fn purged_through(db: &mut impl GenericClient) -> anyhow::Result<Option<NaiveDate>> {
    let text: Option<String> = db.query_one("SELECT max(month_end) FROM retention_purges WHERE rounds > 0", &[])?.try_get(0)?;
    Ok(text.and_then(|t| NaiveDate::parse_from_str(&t, "%Y-%m-%d").ok()))
}

/// 查询区间（起日）碰到已清理的日子时的提示；没碰到返回 None。
pub fn notice_for(db: &mut impl GenericClient, from: NaiveDate) -> anyhow::Result<Option<String>> {
    Ok(purged_through(db)?.filter(|through| from <= *through).map(super::notice_text))
}

/// 一个点检月的待清条数（只读、按设备走索引；页面与 dry-run 用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct MonthForecast {
    /// 点检月
    pub label: String,
    /// 到期日
    pub due_on: String,
    /// 已到期
    pub due: bool,
    /// 点检记录（含各版本）条数
    pub submissions: i64,
    /// 免检申报条数
    pub exceptions: i64,
    /// 漏检结论条数
    pub verdicts: i64,
    /// 有数据的设备台数
    pub devices: i64,
}

/// 一个点检月的粗略条数（页面用，几条按设备走索引的计数）。
pub fn forecast_month(db: &mut impl GenericClient, month: &InspectionMonth, years: u32, today: NaiveDate) -> anyhow::Result<MonthForecast> {
    let (from, to) = (month.first_day.to_string(), month.last_day.to_string());
    let row = db.query_one(
        "SELECT COALESCE(sum(s), 0)::BIGINT, COALESCE(sum(x), 0)::BIGINT, COALESCE(sum(v), 0)::BIGINT, count(*) FILTER (WHERE s + x + v > 0) FROM devices d, LATERAL ( \
            SELECT (SELECT count(*) FROM submissions WHERE device_id = d.id AND biz_date BETWEEN $1 AND $2) AS s, \
                   (SELECT count(*) FROM shift_exceptions WHERE device_id = d.id AND biz_date BETWEEN $1 AND $2) AS x, \
                   (SELECT count(*) FROM missed_shift_verdicts WHERE device_id = d.id AND biz_date BETWEEN $1 AND $2) AS v) t",
        &[&from, &to],
    )?;
    let due = due_on(month, years);
    Ok(MonthForecast {
        label: month.label(),
        due_on: due.to_string(),
        due: due <= today,
        submissions: row.try_get(0)?,
        exceptions: row.try_get(1)?,
        verdicts: row.try_get(2)?,
        devices: row.try_get(3)?,
    })
}

/// 页面用：已到期还没清掉的点检月（最多 `limit` 个）+ 接下来要到期的 `upcoming` 个点检月。
pub fn forecast(db: &mut impl GenericClient, policy: &RetentionPolicy, today: NaiveDate, limit: usize, upcoming: usize) -> anyhow::Result<Vec<MonthForecast>> {
    let cutoff = cutoff_day(today, policy.years);
    let mut months = Vec::new();
    if let Some(earliest) = earliest_data_day(db)? {
        for month in months_between(earliest, cutoff) {
            let item = forecast_month(db, &month, policy.years, today)?;
            if item.submissions + item.exceptions + item.verdicts > 0 {
                months.push(item);
            }
            if months.len() >= limit {
                break;
            }
        }
    }
    let mut month = next_month(&inspection_month_of(cutoff));
    for _ in 0..upcoming {
        months.push(forecast_month(db, &month, policy.years, today)?);
        month = next_month(&month);
    }
    Ok(months)
}

/// 清理登记（页面用），最近的在前。
pub fn history(db: &mut impl GenericClient, limit: i64) -> anyhow::Result<Vec<serde_json::Value>> {
    Ok(db
        .query(
            "SELECT month_label, due_on, retention_years, status, rounds, counts_json, files_removed, kept_shifts, kept_detail, started_at, \
             COALESCE(finished_at, ''), duration_ms, executed_by FROM retention_purges ORDER BY month_start DESC LIMIT $1",
            &[&limit],
        )?
        .iter()
        .map(|r| {
            let counts: BTreeMap<String, i64> = serde_json::from_str(&r.get::<_, String>(5)).unwrap_or_default();
            let status: String = r.get(3);
            serde_json::json!({
                "month_label": r.get::<_, String>(0), "due_on": r.get::<_, String>(1), "years": r.get::<_, i64>(2),
                "status": status, "status_name": if status == "done" { "已清完" } else { "清理中（下轮接着清）" },
                "rounds": r.get::<_, i64>(4), "counts_text": counts_text(&counts), "total": counts.values().sum::<i64>(),
                "files_removed": r.get::<_, i64>(6), "kept_shifts": r.get::<_, i64>(7), "kept_detail": r.get::<_, String>(8),
                "started_at": r.get::<_, String>(9), "finished_at": r.get::<_, String>(10), "duration_ms": r.get::<_, i64>(11),
                "executed_by": r.get::<_, String>(12),
            })
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// 命令行
// ---------------------------------------------------------------------------------------------

const USAGE: &str = "用法：equip-inspection main retention status | plan | run --operator 执行人 --confirm 清理过期点检数据\n\
  status  看保留年数、执行时段、备份关、已清登记与接下来到期的点检月\n\
  plan    （dry-run）列出已到期、将清理的点检月与逐表条数，不动数据\n\
  run     立即清一轮（不受执行时段限制；备份关照样要过）";

/// 命令行入口：用迁移账号连接（`MAIN_PG_MIGRATE_URL`），没设就拒绝。
pub fn cli(config: &MainConfig, pg: &PgConfig, args: &[String]) -> anyhow::Result<()> {
    let connect = migrator_connector(pg)?;
    cli_with(config, &connect, &RetentionPolicy::from_env()?, factory_now().date_naive(), args)
}

/// 一个点检月的逐表条数（dry-run，只读；与真删同一套条件）。
pub fn count_month(db: &mut Client, month: &InspectionMonth, cutoff: NaiveDate) -> anyhow::Result<(BTreeMap<String, i64>, String, usize)> {
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut kept: BTreeMap<String, i64> = BTreeMap::new();
    let (mut kept_events, mut kept_held) = (0, 0);
    let devices = devices_with_data(db, month)?;
    for device_id in &devices {
        let plan = plan_device(db, *device_id, month, cutoff)?;
        for (reason, n) in &plan.kept {
            *kept.entry(reason.clone()).or_default() += n;
        }
        kept_events += plan.kept_events;
        kept_held += plan.kept_held_records;
        if plan.is_empty() {
            continue;
        }
        let dates: Vec<&str> = plan.shifts.iter().map(|(d, _)| d.as_str()).collect();
        let keys: Vec<&str> = plan.shifts.iter().map(|(_, k)| k.as_str()).collect();
        let in_shifts = "(biz_date, shift_key) IN (SELECT * FROM unnest($2::text[], $3::text[]))";
        let ids = plan.submissions.clone();
        let mut add = |table: &str, n: i64| {
            if n > 0 {
                *counts.entry(table.to_string()).or_default() += n;
            }
        };
        let by_ids = [
            ("flags", "SELECT count(*) FROM flags WHERE submission_id = ANY($1)"),
            ("photo_files", "SELECT count(*) FROM photo_files WHERE submission_id = ANY($1)"),
            ("submission_items", "SELECT count(*) FROM submission_items WHERE submission_id = ANY($1)"),
        ];
        for (table, sql) in by_ids {
            add(table, db.query_one(sql, &[&ids])?.try_get(0)?);
        }
        add("submissions", ids.len() as i64);
        for table in ["shift_exceptions", "missed_shift_verdicts", "shift_hour_entries"] {
            add(table, db.query_one(&format!("SELECT count(*) FROM {table} WHERE device_id = $1 AND {in_shifts}"), &[device_id, &dates, &keys])?.try_get(0)?);
        }
        add("abnormal_events", plan.events.len() as i64);
        add("held_records", plan.held_records);
    }
    Ok((counts, kept_text(&kept, kept_events, kept_held), devices.len()))
}

/// 命令行主体（测试直接传连接工厂、策略与「今天」）。
pub fn cli_with(
    config: &MainConfig,
    connect: &(dyn Fn() -> anyhow::Result<Client> + Sync),
    policy: &RetentionPolicy,
    today: NaiveDate,
    args: &[String],
) -> anyhow::Result<()> {
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let mut client = connect()?;
    anyhow::ensure!(is_table_owner(&mut client)?, OWNER_REQUIRED);
    let cutoff = cutoff_day(today, policy.years);
    match args.first().map(String::as_str) {
        Some("status") => {
            println!("保留 {} 年；自动清理{}；执行时段 {}；每批 {} 班、批间停 {} 毫秒、{} 个线程", policy.years, if policy.enabled { "开" } else { "关" },
                policy.window_text(), policy.batch_shifts, policy.pause.as_millis(), policy.threads);
            println!("留痕表{}；操作留痕总账{}（部署配置 MAIN_RETENTION_TRAIL_YEARS / MAIN_RETENTION_AUDIT_YEARS，不设即永久）",
                super::years_text(policy.trail_years), super::years_text(policy.audit_years));
            println!("今天 {today}：{cutoff} 及以前的点检数据已到期");
            match backup_gate(config, policy.backup_max_age_hours)? {
                Ok(text) => println!("备份关：通过（{text}）"),
                Err(reason) => println!("备份关：不通过（{reason}），自动清理本轮会跳过"),
            }
            for item in history(&mut client, 24)? {
                println!("  已清 {}\t{}\t删除 {}\t扣下 {}", item["month_label"].as_str().unwrap_or_default(), item["status_name"].as_str().unwrap_or_default(),
                    item["counts_text"].as_str().unwrap_or_default(), item["kept_detail"].as_str().unwrap_or_default());
            }
            for item in forecast(&mut client, policy, today, 6, 3)? {
                println!("  {} {}\t到期日 {}\t点检记录 {}、免检申报 {}、漏检结论 {}（{} 台）", if item.due { "待清" } else { "将到期" }, item.label, item.due_on,
                    item.submissions, item.exceptions, item.verdicts, item.devices);
            }
            Ok(())
        }
        Some("plan") | Some("--dry-run") => {
            println!("今天 {today}：{cutoff} 及以前的点检数据已到期（保留 {} 年）", policy.years);
            let months = match earliest_data_day(&mut client)? {
                Some(earliest) => months_between(earliest, cutoff),
                None => Vec::new(),
            };
            let mut any = false;
            for month in months {
                let (counts, kept, devices) = count_month(&mut client, &month, cutoff)?;
                if counts.is_empty() && kept.is_empty() {
                    continue;
                }
                any = true;
                println!("点检月 {}（{} 到期，{} 台设备）：将删除 {}{}", month.label(), due_on(&month, policy.years), devices, counts_text(&counts),
                    if kept.is_empty() { String::new() } else { format!("；扣下：{kept}") });
            }
            if !any {
                println!("没有已到期的点检数据");
            }
            for (kind, years) in [("trail", policy.trail_years), ("audit", policy.audit_years)] {
                let name = super::trail::kind_name(kind);
                match years {
                    None => println!("{name}：永久保留，不清"),
                    Some(years) => {
                        let counts = super::trail::count_kind(&mut client, kind, years, today)?;
                        println!("{name}（保留 {years} 年，记录日期 {} 及以前、关联点检数据已不在的）：将删除 {}", cutoff_day(today, years), counts_text(&counts));
                    }
                }
            }
            println!("（plan 即 dry-run：未清理。点检月的汇总包在该月清完时一并清）");
            Ok(())
        }
        Some("run") => {
            let operator = value("--operator").unwrap_or_default();
            anyhow::ensure!(!operator.trim().is_empty(), "请用 --operator 写明执行人（写进清理登记与操作留痕）");
            anyhow::ensure!(value("--confirm").as_deref() == Some(CONFIRM_WORD), "未清理：请加 --confirm {CONFIRM_WORD}（确认词不符）；先用 plan 看将清理的条数");
            drop(client);
            let report = run_round(config, connect, policy, today, &format!("{} （命令行）", operator.trim()), &|| crate::restore::maintenance_message(config).is_some())?;
            if let Some(reason) = &report.skipped {
                anyhow::bail!("本轮没有清：{reason}");
            }
            if report.months.is_empty() {
                println!("没有已到期的点检数据");
            }
            for month in &report.months {
                println!("点检月 {}：{}，删除 {}，文件 {} 个，最长一批 {} 毫秒{}", month.label, if month.done { "清完" } else { "没清完" }, counts_text(&month.counts),
                    month.files_removed, month.longest_batch.as_millis(), if month.kept_detail.is_empty() { String::new() } else { format!("；扣下：{}", month.kept_detail) });
            }
            for trail in &report.trails {
                println!("{}（保留 {} 年）：{}，删除 {}", super::trail::kind_name(trail.kind), trail.years, if trail.interrupted { "没清完" } else { "清完" }, counts_text(&trail.counts));
            }
            Ok(())
        }
        _ => anyhow::bail!("{USAGE}"),
    }
}
