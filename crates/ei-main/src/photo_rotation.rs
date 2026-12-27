//! 照片到期轮换清理（主系统，内网；业务规格 第 2 条、#2 照片双存与分区、#4 第 7 条清理保护；#20 三期）。
//!
//! 在双端架构里的位置：摆渡导入把照片原图写进「原图归档区」、照片车道生成压缩工作副本（photos.rs），都按 photo_files.partition
//! （收到日所属点检月的截止月，如 2026-12）分区存放；本模块由后台进程的照片轮换线程（worker/pg.rs，经 pg::run_if_due，每小时最多一轮）调用，
//! 逐张清理过了保留期的原图与工作副本，不进导入车道、不阻塞导入。
//!
//! 保留期（项目方 2026-12-11 定）：
//!   - 原图（铭牌照与故障照）保留 2 个月（PHOTO_ORIGINAL_RETENTION_MONTHS）：分区在「分区截止日 + 2 个月」之后的第一天到期，
//!     例如 2026-12 分区（截止 12-20）在 2027-02-21 起清理；
//!   - 压缩工作副本保留 PHOTO_WORK_COPY_RETENTION_YEARS 年（项目方 2026-12-12 定三年，与点检数据同期，见 retention.rs），按年数×12 个月同样计算；
//!   - 指纹不随照片删除：在单独的 fingerprints schema 里，长期保存，相册旧图复用照样能查重。
//! 清理保护（#4 第 7 条）——到期分区逐张判断，不整区删：
//!   - 关联记录仍有待复核标红、被标争议保留、或有未跟进的「有疑问」标记的，跳过；复核闭环（或解除争议保留、疑问跟进）满
//!     PHOTO_HOLD_RELEASE_DAYS 天（默认 30）后再删；
//!   - 故障照（原图与工作副本）：关联异常事件未关闭或被标争议保留的跳过，事件关闭（或解除争议保留）满 30 天后再删；
//!   - 照片处理任务还没做成的（排队、失败待人工）跳过：没有压缩副本、没留指纹，原图是唯一一份（工单 #99）；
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
use crate::store::{originals_root, work_root};
use chrono::{Months, NaiveDate};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 清理留痕的操作人。
pub const ROTATION_ACTOR: &str = "系统定时任务";

/// 轮换的最短间隔：按日期判定，一小时查一次足够，当天内重复执行没有副作用。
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

/// 逐条累积一张照片的清理保护判定（纯计算）：遇到无限期保留的立刻给出结论，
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

/// PostgreSQL 版（工单 #42）：清理保护判定、分区清理、到期轮换与定时入口，口径与上面一致；保护判定、留痕文字等纯计算全用这里的。
pub mod pg;
