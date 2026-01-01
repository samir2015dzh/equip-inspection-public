//! 照片到期轮换清理（主系统，内网；业务规格 第 2 条、#2 照片双存与分区、#4 第 7 条清理保护；#20 三期）。
//!
//! 在双端架构里的位置：摆渡导入把照片原图写进「原图归档区」、照片车道生成压缩工作副本（photos.rs），都按 photo_files.partition
//! （收到日所属点检月的截止月，如 2026-12）分区存放；本模块由后台进程的定时线程（worker.rs 的 periodic，每小时最多一轮）调用，
//! 逐张清理过了保留期的原图与工作副本，不进导入车道、不阻塞导入。逐模块移植自 Python main/photo_store.py 的 rotate_expired。
//!
//! 保留期（项目方 2026-12-11 定）：
//!   - 原图（铭牌照与故障照）保留 2 个月（PHOTO_ORIGINAL_RETENTION_MONTHS）：分区在「分区截止日 + 2 个月」之后的第一天到期，
//!     例如 2026-12 分区（截止 12-20）在 2027-02-21 起清理；
//!   - 压缩工作副本保留 PHOTO_WORK_COPY_RETENTION_YEARS 年（项目方 2026-12-12 定三年，与点检数据同期，见 retention.rs），按年数×12 个月同样计算；
//!   - 指纹不随照片删除：在独立指纹库（fingerprints.db），长期保存，相册旧图复用照样能查重。
//! 清理保护（#4 第 7 条）——到期分区逐张判断，不整区删：
//!   - 关联记录仍有待复核标红、被标争议保留、或有未跟进的「有疑问」标记的，跳过；复核闭环（或解除争议保留、疑问跟进）满
//!     PHOTO_HOLD_RELEASE_DAYS 天（默认 30）后再删；
//!   - 故障照（原图与工作副本）：关联异常事件未关闭或被标争议保留的跳过，事件关闭（或解除争议保留）满 30 天后再删；
//!   - 被跳过的照片留在原分区，记下重判日（photo_files.hold_checked_on / hold_recheck_on）：保留到某天的到那天再判，
//!     无限期保留的（待复核、争议保留、事件未关闭、疑问未跟进）次日再判，不再每小时重扫（#23）；分区清空才删目录；
//!     分区里不在登记表中、或登记为已清理却没删掉的文件（孤儿）随分区清掉。
//! 每次有删除就写一条审计留痕（操作人「系统定时任务」）并打日志；删除后在 photo_files 记 original_purged_at / work_purged_at。
//! 备份的增量照片同步遇到已被轮换删掉的文件跳过不报错（backup.rs sync_trees）。
//!
//! 写锁口径（#23，项目方 2026-12-12「不要有很多写锁」；#13/#15 普查口径：重活放写事务外、不长占写锁）：
//!   - 清理保护判定、读登记表、列目录、删文件一律在写事务外做；
//!   - 要删的照片按批（PHOTO_ROTATION_BATCH，默认 100 张）各开一个短写事务登记 *_purged_at，提交之后才删文件——
//!     提交失败文件原样留着，下一轮再来；文件删失败的，登记已写、文件按孤儿下一轮再删；两批之间停一下
//!     （PHOTO_ROTATION_PAUSE_MS，默认 100 ms），让排队等写锁的网页操作先过；
//!   - 短写事务里对本批每张照片用索引查询再确认一次保护状态（判定在事务外做完到提交之间，可能有人刚加了争议保留），
//!     这一步每张是几次索引点查，一批合计毫秒级；
//!   - 查询全走索引：标红按 flags(submission_id)，故障照经 photo_files.submission_id 定位到它所在班次的版本链，不再 instr 扫全表。

use crate::MainConfig;
use crate::photos::{original_path, work_path};
use crate::store::{audit, now_text, originals_root, work_root};
use chrono::{Months, NaiveDate};
use rusqlite::{Connection, params};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 清理留痕的操作人。
pub const ROTATION_ACTOR: &str = "系统定时任务";

/// 轮换的最短间隔：按日期判定，一小时查一次足够，当天内重复执行没有副作用（与 Python worker 的 HOUSEKEEPING_SECONDS 一致）。
pub const ROTATION_INTERVAL: Duration = Duration::from_secs(3600);

/// 保留期配置（环境变量，见模块说明）。
#[derive(Debug, Clone, Copy)]
pub struct RotationPolicy {
    /// 原图保留月数（默认 2）
    pub original_months: u32,
    /// 压缩工作副本保留年数（默认 3）
    pub work_copy_years: u32,
    /// 复核闭环 / 解除争议保留 / 事件关闭之后再保留的天数（默认 30）
    pub hold_release_days: i64,
    /// 每个短写事务登记清理的照片张数上限（默认 DEFAULT_BATCH_SIZE；#23 拆批）
    pub batch_size: usize,
    /// 两批之间让出写锁的停顿（默认 DEFAULT_BATCH_PAUSE_MS；#23）
    pub batch_pause: Duration,
}

/// 每批照片数的缺省值：规模测量（#23 交付记录）里一批 100 张的写事务在 300 台 × 一年历史下约几毫秒，离 200 ms 上限很远；
/// 批太小只是事务次数多、总耗时略增，批太大单次持锁变长。
pub const DEFAULT_BATCH_SIZE: usize = 100;

/// 两批之间停多久再拿写锁（毫秒）。SQLite 等锁的连接按 1、2、5 … 最长 100 ms 一档睡一会再试，轮换若提交完立刻
/// 再开下一批，等着的网页写操作可能一直醒不到空当（规模测量里不停顿时探针最长等了 300 多毫秒，单批只有 10 ms 左右）；
/// 停满一档最长睡眠，等着的一方必定轮得上。一个分区几百批，总耗时多几十秒，后台任务不在乎。
pub const DEFAULT_BATCH_PAUSE_MS: u64 = 100;

/// 无限期保留的照片（待复核、争议保留、事件未关闭、疑问未跟进）隔多少天再判一次：这类保护随时可能解除，但解除后
/// 照片还要再留 hold_release_days 天，晚一天发现没有影响。
const INDEFINITE_RECHECK_DAYS: i64 = 1;

impl Default for RotationPolicy {
    fn default() -> Self {
        RotationPolicy {
            original_months: 2,
            work_copy_years: 3,
            hold_release_days: 30,
            batch_size: DEFAULT_BATCH_SIZE,
            batch_pause: Duration::from_millis(DEFAULT_BATCH_PAUSE_MS),
        }
    }
}

impl RotationPolicy {
    /// 从环境变量读（PHOTO_ORIGINAL_RETENTION_MONTHS / PHOTO_WORK_COPY_RETENTION_YEARS / PHOTO_HOLD_RELEASE_DAYS），缺省见 Default。
    pub fn from_env() -> Self {
        let defaults = RotationPolicy::default();
        let read = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<u32>().ok());
        RotationPolicy {
            original_months: read("PHOTO_ORIGINAL_RETENTION_MONTHS").unwrap_or(defaults.original_months),
            work_copy_years: read("PHOTO_WORK_COPY_RETENTION_YEARS").unwrap_or(defaults.work_copy_years),
            hold_release_days: read("PHOTO_HOLD_RELEASE_DAYS").map(i64::from).unwrap_or(defaults.hold_release_days),
            batch_size: read("PHOTO_ROTATION_BATCH").map(|n| n.max(1) as usize).unwrap_or(defaults.batch_size),
            batch_pause: read("PHOTO_ROTATION_PAUSE_MS").map(|n| Duration::from_millis(u64::from(n))).unwrap_or(defaults.batch_pause),
        }
    }
}

/// 分区名 YYYY-MM → 该点检月的截止日（当月 20 日，业务规格 第 10 条）。不是这种格式的目录返回 None（不碰）。
fn partition_closing_day(partition: &str) -> Option<NaiveDate> {
    let (year, month) = partition.split_once('-')?;
    if year.len() != 4 || month.len() != 2 {
        return None;
    }
    NaiveDate::from_ymd_opt(year.parse().ok()?, month.parse().ok()?, ei_core::calendar::INSPECTION_MONTH_CLOSING_DAY)
}

/// 列出 root 下已过保留期的分区名：today 晚于「分区截止日 + keep_months 个月」的（按名字排序）。
pub fn expired_partitions(root: &Path, keep_months: u32, today: NaiveDate) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else { return Vec::new() };
    let mut expired: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| {
            partition_closing_day(name).and_then(|closing| closing.checked_add_months(Months::new(keep_months))).is_some_and(|last_kept| today > last_kept)
        })
        .collect();
    expired.sort();
    expired
}

/// 一张照片现在的清理保护状态（#4 第 7 条）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hold {
    /// 没有任何保护，照常清理
    Free,
    /// 无限期保留（待复核 / 争议保留 / 事件未关闭 / 疑问未跟进），原因
    Indefinite(&'static str),
    /// 保留到某天（不含）为止：复核闭环或事件关闭等之后再留 hold_release_days 天
    Until(NaiveDate),
}

/// 存库时刻文本（厂区时区 RFC 3339）取日期部分。
fn day_of(text: Option<String>) -> Option<NaiveDate> {
    text.and_then(|t| NaiveDate::parse_from_str(t.get(..10)?, "%Y-%m-%d").ok())
}

/// 逐条累积一张照片的清理保护判定（纯计算，SQLite 版与 PostgreSQL 版共用）：遇到无限期保留的立刻给出结论，
/// 否则记下各个解除日，最后取最晚的一天起算保留期。
#[derive(Default)]
struct HoldScan {
    release_dates: Vec<NaiveDate>,
}

impl HoldScan {
    /// 关联记录上的一条标红（复核时刻, 争议保留, 解除争议时刻）。
    fn flag(&mut self, reviewed_at: Option<String>, dispute_hold: i64, released_at: Option<String>) -> Option<Hold> {
        if reviewed_at.is_none() {
            return Some(Hold::Indefinite("关联记录待复核"));
        }
        if dispute_hold != 0 {
            return Some(Hold::Indefinite("关联记录被标争议保留"));
        }
        self.release_dates.extend(day_of(reviewed_at).into_iter().chain(day_of(released_at)));
        None
    }

    /// 关联记录上的一条「有疑问」标记（跟进时刻）。
    fn query(&mut self, resolved_at: Option<String>) -> Option<Hold> {
        match resolved_at {
            None => Some(Hold::Indefinite("关联记录有未跟进的疑问")),
            resolved => {
                self.release_dates.extend(day_of(resolved));
                None
            }
        }
    }

    /// 故障照关联的一个异常事件（状态, 争议保留, 关闭时刻, 解除争议时刻）。
    fn event(&mut self, state: &str, dispute_hold: i64, closed_at: Option<String>, released_at: Option<String>) -> Option<Hold> {
        if state == "open" {
            return Some(Hold::Indefinite("关联异常事件未关闭"));
        }
        if dispute_hold != 0 {
            return Some(Hold::Indefinite("关联异常事件被标争议保留"));
        }
        self.release_dates.extend(day_of(closed_at).into_iter().chain(day_of(released_at)));
        None
    }

    /// 没有无限期保留时的结论：没有任何解除日 = 照常清理，否则保留到最晚解除日 + release_days 天。
    fn finish(self, release_days: i64) -> Hold {
        match self.release_dates.into_iter().max() {
            None => Hold::Free,
            Some(latest) => Hold::Until(latest + chrono::Duration::days(release_days)),
        }
    }
}

/// 故障照在本班版本链里的引用行（记录号, 点检项, 收到时刻）→（去重排好的记录号, 去重排好的（点检项, 收到时刻））。
fn fault_links(rows: Vec<(i64, Option<i64>, String)>) -> (Vec<i64>, Vec<(i64, String)>) {
    let mut ids: Vec<i64> = rows.iter().map(|r| r.0).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut items: Vec<(i64, String)> = rows.into_iter().filter_map(|(_, item_id, received)| Some((item_id?, received))).collect();
    items.sort();
    items.dedup();
    (ids, items)
}

/// 库里有某张表且带这些列（「有疑问」标记表 record_queries 由平台治理块的迁移建，这里不假定它一定在）。
fn has_columns(connection: &Connection, table: &str, columns: &[&str]) -> rusqlite::Result<bool> {
    let mut found = 0usize;
    for column in columns {
        found += connection.query_row("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name=?", params![table, column], |row| row.get::<_, i64>(0))? as usize;
    }
    Ok(found == columns.len())
}

/// 判断一张照片现在能不能清理（规则见模块说明，与 Python photo_store.photo_hold 同口径）。
pub fn photo_hold(connection: &Connection, name: &str, kind: &str, device_id: i64, release_days: i64) -> rusqlite::Result<Hold> {
    // 用到这张照片的点检记录：铭牌照按 plate_file（改单沿用的也算，走 submissions(plate_file) 索引）；
    // 故障照经登记表的 submission_id 找到它所在班次，在这一班的版本链里找引用它的逐项结果（改单沿用、后台更正保留的
    // 故障照都在同一班次的后续版本里），不再 instr 扫整张 submission_items（#23）。
    let (submission_ids, fault_items): (Vec<i64>, Vec<(i64, String)>) = if kind == crate::photos::KIND_PLATE {
        let mut statement = connection.prepare_cached("SELECT id FROM submissions WHERE plate_file=?")?;
        let rows = statement.query_map([name], |row| row.get(0))?;
        (rows.collect::<Result<_, _>>()?, Vec::new())
    } else {
        let mut statement = connection.prepare_cached(
            "SELECT DISTINCT chain.id, i.item_id, chain.received_at FROM photo_files p \
             CROSS JOIN submissions origin ON origin.id=p.submission_id \
             CROSS JOIN submissions chain ON chain.device_id=origin.device_id AND chain.biz_date=origin.biz_date AND chain.shift_key=origin.shift_key \
             CROSS JOIN submission_items i ON i.submission_id=chain.id \
             WHERE p.name=?1 AND instr(i.fault_files, '\"' || ?1 || '\"') > 0",
        )?;
        let rows: Vec<(i64, Option<i64>, String)> =
            statement.query_map([name], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect::<Result<_, _>>()?;
        fault_links(rows)
    };
    let mut scan = HoldScan::default();
    for submission_id in &submission_ids {
        let mut statement = connection.prepare_cached("SELECT reviewed_at, dispute_hold, dispute_released_at FROM flags WHERE submission_id=?")?;
        let flags =
            statement.query_map([submission_id], |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?)))?;
        for flag in flags {
            let (reviewed_at, dispute_hold, released_at) = flag?;
            if let Some(hold) = scan.flag(reviewed_at, dispute_hold, released_at) {
                return Ok(hold);
            }
        }
    }
    if !submission_ids.is_empty() && has_columns(connection, "record_queries", &["submission_id", "resolved_at"])? {
        for submission_id in &submission_ids {
            let mut statement = connection.prepare_cached("SELECT resolved_at FROM record_queries WHERE submission_id=?")?;
            let queries = statement.query_map([submission_id], |row| row.get::<_, Option<String>>(0))?;
            for resolved_at in queries {
                if let Some(hold) = scan.query(resolved_at?) {
                    return Ok(hold);
                }
            }
        }
    }
    if kind == crate::photos::KIND_FAULT {
        // 故障照关联的异常事件：同设备、同点检项，时间上覆盖这张照片所在记录的事件（业务规格 第 2 条：故障原图随事件生命周期）
        for (item_id, received_at) in fault_items {
            let mut events = connection.prepare_cached(
                "SELECT state, dispute_hold, closed_at, dispute_released_at FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted' \
                 AND substr(opened_at, 1, 10)<=substr(?3, 1, 10) AND (closed_at IS NULL OR substr(closed_at, 1, 10)>=substr(?3, 1, 10))",
            )?;
            let rows = events.query_map(params![device_id, item_id, received_at], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?))
            })?;
            for event in rows {
                let (state, dispute_hold, closed_at, released_at) = event?;
                if let Some(hold) = scan.event(&state, dispute_hold, closed_at, released_at) {
                    return Ok(hold);
                }
            }
        }
    }
    Ok(scan.finish(release_days))
}

/// 删除一张照片文件，返回字节数；文件已不在返回 0。原图是只读的，先改回可写再删（Windows 上只读文件删不掉）。
fn remove_file(path: &Path) -> u64 {
    let Ok(metadata) = std::fs::metadata(path) else { return 0 };
    let mut permissions = metadata.permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    let _ = std::fs::set_permissions(path, permissions);
    match std::fs::remove_file(path) {
        Ok(()) => metadata.len(),
        Err(error) => {
            tracing::warn!("[照片轮换] 删除 {} 失败：{error}", path.display());
            0
        }
    }
}

/// 原图区与工作副本区各自的说法与路径规则。
struct Area {
    label: &'static str,
    column: &'static str,
    root: PathBuf,
    keep_months: u32,
    path_of: fn(&MainConfig, &str, &str) -> PathBuf,
}

/// 两个区：原图按月数、工作副本按年数×12 个月。
fn areas(config: &MainConfig, policy: &RotationPolicy) -> [Area; 2] {
    [
        Area { label: "原图", column: "original_purged_at", root: originals_root(config), keep_months: policy.original_months, path_of: original_path },
        Area { label: "压缩副本", column: "work_purged_at", root: work_root(config), keep_months: policy.work_copy_years * 12, path_of: work_path },
    ]
}

/// 按原因累计跳过的张数（原因按首次出现的先后排）。
fn tally(held: &mut Vec<(String, usize)>, reason: &str) {
    match held.iter_mut().find(|(r, _)| r == reason) {
        Some((_, count)) => *count += 1,
        None => held.push((reason.to_string(), 1)),
    }
}

/// 一个分区本轮清理的留痕说明。
fn purge_detail(area: &Area, partition: &str, removed: usize, orphans: usize, size: u64, not_due: usize, mut held: Vec<(String, usize)>) -> String {
    let mut detail = format!(
        "{}分区 {partition} 已过保留期（{} 个月），删除 {removed} 张{}，共 {:.1} MB",
        area.label,
        area.keep_months,
        if orphans > 0 { format!("、孤儿文件 {orphans} 个") } else { String::new() },
        size as f64 / 1024.0 / 1024.0
    );
    if not_due > 0 {
        held.push(("保护中、未到重判日".to_string(), not_due));
    }
    if !held.is_empty() {
        let parts: Vec<String> = held.iter().map(|(reason, count)| format!("{reason} {count} 张")).collect();
        detail.push_str(&format!("；跳过 {}", parts.join("、")));
    }
    detail
}

/// 新一轮开始：清零本线程记的最长写事务耗时。
fn reset_longest_write_tx() {
    LONGEST_WRITE_TX.with(|longest| longest.set(Duration::ZERO));
}

/// 一张候选照片的判定结果（写事务外算好）。
struct Verdict {
    name: String,
    kind: String,
    device_id: i64,
    /// 不删的原因；None = 可删
    held: Option<String>,
    /// 下次重判日（不删时）
    recheck_on: Option<NaiveDate>,
}

/// 按判定结果把保护状态翻成（不删原因, 下次重判日）；可删返回 None。
fn judge(hold: Hold, today: NaiveDate, release_days: i64) -> Option<(String, NaiveDate)> {
    match hold {
        Hold::Free => None,
        Hold::Until(day) if today >= day => None,
        Hold::Until(day) => Some((format!("复核/事件关闭后保留 {release_days} 天（至 {day}）"), day)),
        Hold::Indefinite(reason) => Some((reason.to_string(), today + chrono::Duration::days(INDEFINITE_RECHECK_DAYS))),
    }
}

thread_local! {
    /// 本轮单次写事务最长耗时（测量与日志用：#23 验收看「单次写事务不超过 200 ms」）。按线程记：轮换在调用它的线程里跑完。
    static LONGEST_WRITE_TX: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// 第二批起，开写事务前先停一下，让排队等写锁的网页操作、导入先过（见 DEFAULT_BATCH_PAUSE_MS）。
fn give_way(policy: &RotationPolicy, batch_index: usize) {
    if batch_index > 0 && !policy.batch_pause.is_zero() {
        std::thread::sleep(policy.batch_pause);
    }
}

/// 记一次写事务耗时。
fn note_write_tx(started: Instant) {
    let elapsed = started.elapsed();
    LONGEST_WRITE_TX.with(|longest| longest.set(longest.get().max(elapsed)));
}

/// 本线程上一轮 rotate_expired 里最长的一次写事务耗时（规模测量与日志读它）。
pub fn longest_write_tx_of_last_round() -> Duration {
    LONGEST_WRITE_TX.with(|longest| longest.get())
}

/// 逐张清理一个已过保留期的分区，返回说明文字；本轮什么都没删返回 None（只剩被保护的照片时不重复写留痕，避免每小时刷屏）。
///
/// 步骤（写锁口径见模块说明）：① 事务外读候选、跳过未到重判日的；② 事务外逐张判保护；③ 不删的按批短事务记重判日；
/// ④ 要删的按批短事务（批内索引复核一次）登记清理时刻，提交后删文件；⑤ 孤儿文件：事务外列目录，短事务里取一次登记名单，
/// 提交后删；⑥ 有删除才写一条留痕（单独一个短事务）。
fn purge_partition(
    config: &MainConfig,
    connection: &mut Connection,
    area: &Area,
    partition: &str,
    today: NaiveDate,
    policy: &RotationPolicy,
) -> anyhow::Result<Option<String>> {
    let today_text = today.to_string();
    // ① 候选：本区未清理的照片；上一轮判过、还没到重判日的直接跳过（判定日晚于今天说明时钟回拨过，照判）
    let candidates: Vec<(String, String, i64, Option<String>, Option<String>)> = {
        let mut statement = connection.prepare(&format!(
            "SELECT name, kind, device_id, hold_checked_on, hold_recheck_on FROM photo_files WHERE partition=? AND {} IS NULL ORDER BY name",
            area.column
        ))?;
        let rows = statement.query_map([partition], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut not_due = 0usize;
    let mut verdicts: Vec<Verdict> = Vec::new();
    // ② 事务外逐张判保护（只读；WAL 下读不挡写、写不挡读）
    for (name, kind, device_id, checked_on, recheck_on) in candidates {
        let waiting = matches!((&checked_on, &recheck_on), (Some(checked), Some(recheck)) if checked.as_str() <= today_text.as_str() && today_text.as_str() < recheck.as_str());
        if waiting {
            not_due += 1;
            continue;
        }
        let verdict = judge(photo_hold(connection, &name, &kind, device_id, policy.hold_release_days)?, today, policy.hold_release_days);
        verdicts.push(Verdict { name, kind, device_id, held: verdict.as_ref().map(|v| v.0.clone()), recheck_on: verdict.map(|v| v.1) });
    }
    let mut held: Vec<(String, usize)> = Vec::new();
    // ③ 不删的：按批记下判定日与重判日（到期前不再逐小时重扫）
    let keep: Vec<&Verdict> = verdicts.iter().filter(|v| v.held.is_some()).collect();
    for verdict in &keep {
        tally(&mut held, verdict.held.as_deref().unwrap_or_default());
    }
    for (index, batch) in keep.chunks(policy.batch_size.max(1)).enumerate() {
        give_way(policy, index);
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut statement = transaction.prepare_cached("UPDATE photo_files SET hold_checked_on=?, hold_recheck_on=? WHERE name=?")?;
            for verdict in batch {
                statement.execute(params![today_text, verdict.recheck_on.map(|d| d.to_string()), verdict.name])?;
            }
        }
        transaction.commit()?;
        note_write_tx(started);
    }
    // ④ 要删的：按批短事务登记，提交之后删文件
    let moment = now_text();
    let (mut removed, mut size) = (0usize, 0u64);
    let deletable: Vec<&Verdict> = verdicts.iter().filter(|v| v.held.is_none()).collect();
    for (index, batch) in deletable.chunks(policy.batch_size.max(1)).enumerate() {
        give_way(policy, index);
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut committed: Vec<&str> = Vec::with_capacity(batch.len());
        let mut late_held: Vec<(String, NaiveDate, &str)> = Vec::new();
        for verdict in batch {
            // 复核：判定之后、拿到写锁之前可能有人刚加了保护（争议保留、新标红等）——这一步全是索引点查
            match judge(photo_hold(&transaction, &verdict.name, &verdict.kind, verdict.device_id, policy.hold_release_days)?, today, policy.hold_release_days) {
                Some((reason, recheck_on)) => late_held.push((reason, recheck_on, verdict.name.as_str())),
                None => {
                    transaction.execute(&format!("UPDATE photo_files SET {}=? WHERE name=?", area.column), params![moment, verdict.name])?;
                    committed.push(verdict.name.as_str());
                }
            }
        }
        for (_, recheck_on, name) in &late_held {
            transaction
                .execute("UPDATE photo_files SET hold_checked_on=?, hold_recheck_on=? WHERE name=?", params![today_text, recheck_on.to_string(), name])?;
        }
        transaction.commit()?;
        note_write_tx(started);
        for (reason, _, _) in &late_held {
            tally(&mut held, reason);
        }
        for name in committed {
            size += remove_file(&(area.path_of)(config, partition, name));
            removed += 1;
        }
    }
    // ⑤ 孤儿：先在事务外列目录，再在一个短写事务里取本区仍在用的登记名单。持有写锁时不会有导入在半途
    //    （导入写照片文件发生在它自己的写事务里），所以列目录时看到、此刻却不在名单里的，就是真没人要的：
    //    导入回滚没删干净的、或者登记已清理但上次删文件失败的。提交之后再删。
    let directory = area.root.join(partition);
    let listed: Vec<std::path::PathBuf> = match std::fs::read_dir(&directory) {
        Ok(entries) => entries.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_file()).collect(),
        Err(_) => Vec::new(),
    };
    let mut orphans = 0usize;
    if !listed.is_empty() {
        let started = Instant::now();
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let in_use: HashSet<std::ffi::OsString> = {
            let mut statement = transaction.prepare(&format!("SELECT name FROM photo_files WHERE partition=? AND {} IS NULL", area.column))?;
            let rows = statement.query_map([partition], |row| row.get::<_, String>(0))?;
            rows.filter_map(|name| name.ok()).filter_map(|name| (area.path_of)(config, partition, &name).file_name().map(|f| f.to_os_string())).collect()
        };
        transaction.commit()?;
        note_write_tx(started);
        for path in listed {
            if path.file_name().is_some_and(|f| !in_use.contains(f)) {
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
    // ⑥ 留痕单独一个短事务。若进程恰在上面各批提交之后、这里之前退出，这一轮的删除只留在 photo_files 的清理时刻里，
    //    不补写留痕（下一轮不会重删同一批照片）。
    let started = Instant::now();
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    audit(&transaction, ROTATION_ACTOR, "照片到期轮换清理", &detail)?;
    transaction.commit()?;
    note_write_tx(started);
    tracing::info!("[照片轮换] {detail}");
    Ok(Some(detail))
}

/// 到期轮换：清理过了保留期的原图与工作副本（逐张判断清理保护），更新 photo_files 并写审计留痕，返回说明列表。
/// 指纹库不动。判定与删文件在写事务外，登记按批短事务提交，不长时间占住写锁（导入车道与网页写操作照常进行，#23）。
pub fn rotate_expired(config: &MainConfig, connection: &mut Connection, today: NaiveDate, policy: &RotationPolicy) -> anyhow::Result<Vec<String>> {
    reset_longest_write_tx();
    let mut done = Vec::new();
    for area in &areas(config, policy) {
        for partition in expired_partitions(&area.root, area.keep_months, today) {
            if let Some(detail) = purge_partition(config, connection, area, &partition, today, policy)? {
                done.push(detail);
            }
        }
    }
    if !done.is_empty() {
        tracing::info!("[照片轮换] 本轮最长单次写事务 {:.1} ms", longest_write_tx_of_last_round().as_secs_f64() * 1000.0);
    }
    Ok(done)
}

/// 上一轮轮换的时刻（本进程内；进程重启后第一轮照做，当天重复执行无副作用）。
static LAST_ROTATION: Mutex<Option<Instant>> = Mutex::new(None);

/// 定时线程调用：距上一轮满 ROTATION_INTERVAL 才做一轮（厂区日期判定到期），返回本轮说明（没到点为空）。
pub fn run_if_due(config: &MainConfig, connection: &mut Connection) -> anyhow::Result<Vec<String>> {
    {
        let mut last = LAST_ROTATION.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|at| at.elapsed() < ROTATION_INTERVAL) {
            return Ok(Vec::new());
        }
        *last = Some(Instant::now());
    }
    let today = ei_core::calendar::factory_now().date_naive();
    rotate_expired(config, connection, today, &RotationPolicy::from_env())
}

/// PostgreSQL 版（工单 #42）：清理保护判定、分区清理、到期轮换与定时入口，口径与上面一致；保护判定、留痕文字等纯计算全用这里的。
pub mod pg;
