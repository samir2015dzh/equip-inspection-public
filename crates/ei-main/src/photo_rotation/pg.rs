//! 照片到期轮换清理的 PostgreSQL 版（工单 #42）：清理保护判定、逐张清理一个到期分区、到期轮换、定时入口。
//!
//! 口径见上一级 `crate::photo_rotation`：保留期配置、到期分区、保护判定的累积规则（`HoldScan`）、判定翻译（`judge`）、
//! 分批停顿（`give_way`）、写事务计时（`note_write_tx`）、留痕文字（`purge_detail`）全用上一级的，这里只换读写库的写法。
//!
//! 写锁与副作用口径（#23 照旧，另加 PostgreSQL 多写者下的三条）：
//!   - 判定、读登记表、列目录、删文件一律在写事务外；要删的按设备号、照片名排好分批（`batch_size`），每批一个短写事务
//!     （`crate::pg::write_tx`）登记 *_purged_at，**提交之后才删文件**：事务体可能因死锁等被整段重跑，里面只做库操作；
//!     提交失败（含事务体报错回滚）文件原样留着，下一轮再来；
//!   - 删除批的事务开头按设备号升序锁齐本批照片所属设备（`lock_devices`），再逐张复核保护状态：SQLite 单写者下「拿到写锁再复核」
//!     天然挡住并发的争议保留、新标红；PostgreSQL 多写者下靠设备锁与这些写入（规矩三：写设备名下的行先锁设备）串行；
//!     登记清理用条件更新（`*_purged_at IS NULL`），两个进程同时轮换同一分区也只算一次；
//!   - 只记重判日的批不锁设备：只动轮换自己的两个簿记列，不影响任何保护判定；
//!   - 孤儿文件：PostgreSQL 没有全库写锁，取登记名单时排除不了正在导入的照片——
//!     导入可能已把原图写进（晚到的记录会写进已到期的）分区、事务还没提交。所以名单照常读（不开写事务），
//!     另外只删修改时间早于 [`ORPHAN_MIN_AGE`] 的孤儿：导入的写事务不会开那么久，晚删一轮没有影响。

use super::{
    Area, Hold, HoldScan, ROTATION_INTERVAL, RotationPolicy, Verdict, areas, expired_partitions, fault_links, give_way, judge, longest_write_tx_of_last_round,
    note_write_tx, purge_detail, remove_file, reset_longest_write_tx, tally,
};
use crate::MainConfig;
use crate::pg::{lock_devices, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use postgres::{Client, GenericClient};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// 孤儿文件至少放了这么久才删（见模块说明）。
pub const ORPHAN_MIN_AGE: Duration = Duration::from_secs(24 * 3600);

/// 判断一张照片现在能不能清理（规则见上一级模块说明）。事务里外都能调（删除批的事务里复核用）。
pub fn photo_hold(db: &mut impl GenericClient, name: &str, kind: &str, device_id: i64, release_days: i64) -> anyhow::Result<Hold> {
    // 铭牌照按 plate_file（改单沿用的也算）；故障照经登记表的 submission_id 找到它所在班次，在这一班的版本链里找引用它的逐项结果
    let (submission_ids, fault_items): (Vec<i64>, Vec<(i64, String)>) = if kind == crate::photos::KIND_PLATE {
        (db.query("SELECT id FROM submissions WHERE plate_file=$1 ORDER BY id", &[&name])?.iter().map(|row| row.get(0)).collect(), Vec::new())
    } else {
        let rows: Vec<(i64, Option<i64>, String)> = db
            .query(
                "SELECT DISTINCT chain.id, i.item_id, chain.received_at FROM photo_files p \
                 JOIN submissions origin ON origin.id=p.submission_id \
                 JOIN submissions chain ON chain.device_id=origin.device_id AND chain.biz_date=origin.biz_date AND chain.shift_key=origin.shift_key \
                 JOIN submission_items i ON i.submission_id=chain.id \
                 WHERE p.name=$1 AND strpos(i.fault_files, '\"' || $1 || '\"') > 0",
                &[&name],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        fault_links(rows)
    };
    // 还没处理过的（处理任务排队、失败待人工）不清理：没生成过压缩副本、没留指纹，删了原图就什么都没了（工单 #99）
    let unprocessed = db.query_opt("SELECT 1 FROM photo_files WHERE name=$1 AND processed_at IS NULL", &[&name])?.is_some();
    if unprocessed {
        return Ok(Hold::Indefinite("还没处理过（没有压缩副本）"));
    }
    let mut scan = HoldScan::default();
    for submission_id in &submission_ids {
        for row in db.query("SELECT reviewed_at, dispute_hold, dispute_released_at FROM flags WHERE submission_id=$1 ORDER BY id", &[submission_id])? {
            if let Some(hold) = scan.flag(row.get(0), row.get(1), row.get(2)) {
                return Ok(hold);
            }
        }
    }
    for submission_id in &submission_ids {
        for row in db.query("SELECT resolved_at FROM record_queries WHERE submission_id=$1 ORDER BY id", &[submission_id])? {
            if let Some(hold) = scan.query(row.get(0)) {
                return Ok(hold);
            }
        }
    }
    if kind == crate::photos::KIND_FAULT {
        // 故障照关联的异常事件：同设备、同点检项，时间上覆盖这张照片所在记录的事件（日期文本按字节序比较）。
        // 排序同 SQLite 走 idx_events_device 的顺序（状态、编号），多条事件时先遇到的那条定无限期保留的原因。
        for (item_id, received_at) in fault_items {
            let rows = db.query(
                "SELECT state, dispute_hold, closed_at, dispute_released_at FROM abnormal_events WHERE device_id=$1 AND item_id=$2 AND state<>'retracted' \
                 AND substr(opened_at, 1, 10) <= substr($3, 1, 10) \
                 AND (closed_at IS NULL OR substr(closed_at, 1, 10) >= substr($3, 1, 10)) ORDER BY state, id",
                &[&device_id, &item_id, &received_at],
            )?;
            for row in rows {
                let state: String = row.get(0);
                if let Some(hold) = scan.event(&state, row.get(1), row.get(2), row.get(3)) {
                    return Ok(hold);
                }
            }
        }
    }
    Ok(scan.finish(release_days))
}

/// 文件放了多久（取不到修改时间的按刚写的算，不删）。
fn age_of(path: &std::path::Path) -> Duration {
    std::fs::metadata(path).and_then(|m| m.modified()).ok().and_then(|modified| SystemTime::now().duration_since(modified).ok()).unwrap_or(Duration::ZERO)
}

/// 恢复数据开始了就中断本轮（下次到点整轮重来）：恢复会把库和照片一起换回备份点，这时再登记、再删文件都是错的。
/// 每一批之前看一次，不在一批中间停。
fn stop_if_restoring(config: &MainConfig) -> anyhow::Result<()> {
    match crate::restore::maintenance_message(config) {
        Some(message) => anyhow::bail!("{message}，本轮照片轮换中断，下次到点再做"),
        None => Ok(()),
    }
}

/// 逐张清理一个已过保留期的分区，返回说明文字；本轮什么都没删返回 None（步骤见上一级模块说明，写锁口径见本模块说明）。
fn purge_partition(
    config: &MainConfig,
    client: &mut Client,
    area: &Area,
    partition: &str,
    today: NaiveDate,
    policy: &RotationPolicy,
) -> anyhow::Result<Option<String>> {
    let today_text = today.to_string();
    // ① 候选：本区未清理的照片；上一轮判过、还没到重判日的直接跳过（判定日晚于今天说明时钟回拨过，照判）
    let candidates: Vec<(String, String, i64, Option<String>, Option<String>)> = client
        .query(
            &format!(
                "SELECT name, kind, device_id, hold_checked_on, hold_recheck_on FROM photo_files WHERE partition=$1 AND {} IS NULL ORDER BY name",
                area.column
            ),
            &[&partition],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    let mut not_due = 0usize;
    let mut verdicts: Vec<Verdict> = Vec::new();
    // ② 事务外逐张判保护（只读）
    for (name, kind, device_id, checked_on, recheck_on) in candidates {
        let waiting = matches!((&checked_on, &recheck_on), (Some(checked), Some(recheck)) if checked.as_str() <= today_text.as_str() && today_text.as_str() < recheck.as_str());
        if waiting {
            not_due += 1;
            continue;
        }
        let verdict = judge(photo_hold(client, &name, &kind, device_id, policy.hold_release_days)?, today, policy.hold_release_days);
        verdicts.push(Verdict { name, kind, device_id, held: verdict.as_ref().map(|v| v.0.clone()), recheck_on: verdict.map(|v| v.1) });
    }
    let mut held: Vec<(String, usize)> = Vec::new();
    // ③ 不删的：按批记下判定日与重判日（到期前不再逐小时重扫）
    let keep: Vec<&Verdict> = verdicts.iter().filter(|v| v.held.is_some()).collect();
    for verdict in &keep {
        tally(&mut held, verdict.held.as_deref().unwrap_or_default());
    }
    for (index, batch) in keep.chunks(policy.batch_size.max(1)).enumerate() {
        stop_if_restoring(config)?;
        give_way(policy, index);
        let started = Instant::now();
        write_tx(client, "照片轮换记重判日", |tx| {
            const SQL: &str = "UPDATE photo_files SET hold_checked_on=$1, hold_recheck_on=$2 WHERE name=$3";
            for verdict in batch {
                tx.execute(SQL, &[&today_text, &verdict.recheck_on.map(|d| d.to_string()), &verdict.name])?;
            }
            Ok(())
        })?;
        note_write_tx(started);
    }
    // ④ 要删的：按设备号、照片名排好分批，每批一个短写事务（锁设备 → 复核 → 条件登记），提交之后删文件
    let moment = now_text();
    let (mut removed, mut size) = (0usize, 0u64);
    let mut deletable: Vec<&Verdict> = verdicts.iter().filter(|v| v.held.is_none()).collect();
    deletable.sort_by(|a, b| (a.device_id, a.name.as_str()).cmp(&(b.device_id, b.name.as_str())));
    let purge_sql = format!("UPDATE photo_files SET {0}=$1 WHERE name=$2 AND {0} IS NULL", area.column);
    for (index, batch) in deletable.chunks(policy.batch_size.max(1)).enumerate() {
        stop_if_restoring(config)?;
        give_way(policy, index);
        let device_ids: Vec<i64> = batch.iter().map(|v| v.device_id).collect();
        let started = Instant::now();
        let (committed, late_held) = write_tx(client, "照片轮换登记清理", |tx| {
            lock_devices(tx, &device_ids)?;
            let mut committed: Vec<String> = Vec::with_capacity(batch.len());
            let mut late_held: Vec<(String, NaiveDate, String)> = Vec::new();
            for verdict in batch {
                // 复核：判定之后、锁住设备之前可能有人刚加了保护（争议保留、新标红等）——这一步全是索引点查
                match judge(photo_hold(tx, &verdict.name, &verdict.kind, verdict.device_id, policy.hold_release_days)?, today, policy.hold_release_days) {
                    Some((reason, recheck_on)) => late_held.push((reason, recheck_on, verdict.name.clone())),
                    None => {
                        if tx.execute(&purge_sql, &[&moment, &verdict.name])? == 1 {
                            committed.push(verdict.name.clone());
                        }
                    }
                }
            }
            for (_, recheck_on, name) in &late_held {
                tx.execute("UPDATE photo_files SET hold_checked_on=$1, hold_recheck_on=$2 WHERE name=$3", &[&today_text, &recheck_on.to_string(), name])?;
            }
            Ok((committed, late_held))
        })?;
        note_write_tx(started);
        for (reason, _, _) in &late_held {
            tally(&mut held, reason);
        }
        // 已提交：现在才删文件（删失败的，登记已写、文件按孤儿下一轮再删）
        for name in committed {
            size += remove_file(&(area.path_of)(config, partition, &name));
            removed += 1;
        }
    }
    // ⑤ 孤儿：正在恢复时尤其不能删——恢复刚放回来的照片，换库之前读的登记名单里没有，会被当成孤儿
    stop_if_restoring(config)?;
    // 先列目录，再读本区仍在用的登记名单（只读，不开写事务）；不在名单里、且放了足够久的才删（见模块说明）
    let directory = area.root.join(partition);
    let listed: Vec<std::path::PathBuf> = match std::fs::read_dir(&directory) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect(),
        Err(_) => Vec::new(),
    };
    let mut orphans = 0usize;
    if !listed.is_empty() {
        let in_use: HashSet<std::ffi::OsString> = client
            .query(&format!("SELECT name FROM photo_files WHERE partition=$1 AND {} IS NULL", area.column), &[&partition])?
            .iter()
            .map(|row| row.get::<_, String>(0))
            .filter_map(|name| (area.path_of)(config, partition, &name).file_name().map(|f| f.to_os_string()))
            .collect();
        for path in listed {
            if path.file_name().is_some_and(|f| !in_use.contains(f)) && age_of(&path) >= ORPHAN_MIN_AGE {
                size += remove_file(&path);
                orphans += 1;
            }
        }
    }
    if std::fs::read_dir(&directory).is_ok_and(|mut entries| entries.next().is_none()) {
        let _ = std::fs::remove_dir(&directory);
    }
    if removed == 0 && orphans == 0 {
        return Ok(None);
    }
    let detail = purge_detail(area, partition, removed, orphans, size, not_due, held);
    // ⑥ 留痕单独一个短事务（进程恰在各批提交之后、这里之前退出的，这一轮的删除只留在登记表的清理时刻里）
    let started = Instant::now();
    write_tx(client, "照片轮换留痕", |tx| audit(tx, super::ROTATION_ACTOR, "照片到期轮换清理", &detail))?;
    note_write_tx(started);
    tracing::info!("[照片轮换] {detail}");
    Ok(Some(detail))
}

/// 到期轮换：清理过了保留期的原图与工作副本（逐张判断清理保护），更新 photo_files 并写审计留痕，返回说明列表。指纹不动。
pub fn rotate_expired(config: &MainConfig, client: &mut Client, today: NaiveDate, policy: &RotationPolicy) -> anyhow::Result<Vec<String>> {
    reset_longest_write_tx();
    let mut done = Vec::new();
    for area in &areas(config, policy) {
        for partition in expired_partitions(&area.root, area.keep_months, today) {
            if let Some(detail) = purge_partition(config, client, area, &partition, today, policy)? {
                done.push(detail);
            }
        }
    }
    if !done.is_empty() {
        tracing::info!("[照片轮换] 本轮最长单次写事务 {:.1} ms", longest_write_tx_of_last_round().as_secs_f64() * 1000.0);
    }
    Ok(done)
}

/// 上一轮轮换的时刻（本进程内记一份）。
static LAST_ROTATION: Mutex<Option<Instant>> = Mutex::new(None);

/// 定时线程调用：距上一轮满 `ROTATION_INTERVAL` 才做一轮（厂区日期判定到期），返回本轮说明（没到点为空）。
pub fn run_if_due(config: &MainConfig, client: &mut Client) -> anyhow::Result<Vec<String>> {
    let last_rotation = || LAST_ROTATION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if last_rotation().is_some_and(|at| at.elapsed() < ROTATION_INTERVAL) {
        return Ok(Vec::new());
    }
    let today = ei_core::calendar::factory_now().date_naive();
    let done = rotate_expired(config, client, today, &RotationPolicy::from_env())?;
    // 做成了才记时刻：没做成的下一轮接着试，一直不成由看护告警，不会等到第二天才再试、期间谁也不知道
    *last_rotation() = Some(Instant::now());
    Ok(done)
}

#[cfg(test)]
mod tests;
