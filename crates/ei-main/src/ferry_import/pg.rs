//! 摆渡包导入的 PostgreSQL 版（工单 #42 第 3 条）：外网数据进入内网的唯一入口，后台最核心的写路径。
//!
//! 业务口径见上一级 `crate::ferry_import`（模块开头的说明是标尺）：认设备、令牌拦截、去重、乱序晚到、同班多版本、
//! 铭牌照沿用、故障照沿用、异常改回正常重置复核、按固化模板版本重判、护栏标红、漏检改判、期后调整，判断与说明文字全用上一级的同一份代码。
//! 这里只改事务结构与写法；另有一处口径是本版补齐的：
//! **同班几个版本不按版本号先后到达（工单 #77②）**：每个版本「与上一版比较」的结论（故障照沿用、「误填」、「异常改回正常」标红与复核重置）
//! 一律按本班版本链上紧邻的上一版来定，更早的版本晚到时给后面已入账的版本重新比较、回补，最终结果与按版本先后到达一致
//! （见 `write_submission` 与 `realign_later_versions`）。本班已有后台更正时不比较也不回补（#27③）。
//!
//! **逐条短事务**（不再整包一个大事务、不再用保存点）：
//!   1. 读包、解密、解析、照片解码都在事务外；
//!   2. 每条记录一个写事务。事务体第一步按记录里的设备号认出档案并锁设备（认不出的不锁，按 SQLite 口径拒收）；锁住之后才做
//!      「这条编号是否已见过」的去重与「本设备有没有更晚收到的记录」（乱序晚到）判断，多个执行者并行时互相看得见；
//!   3. 一条记录里所有「整条拒收 / 进拦截区」的判断（班次、版本号、设备、令牌、时间格式、故障照张数）都在第一次写库之前做完，
//!      所以拒收与拦截不用回滚半截写入，逐条结果行与这条记录同一个事务提交；库错误才让这条记录的事务整体回滚（死锁等由
//!      `crate::pg::write_tx` 整段重跑，其余报错让任务退避重试）。一条记录失败只影响这一条；
//!      **数据类库错误不拖垮整包（工单 #77①）**：进门先查文本字段里有没有库存不了的 NUL（`control_char_reject_reason`，第一层），有就拒收这一条；
//!      漏网的、库报 22 类错误（`data_error_reject_reason`，第二层）时，这条记录的事务已经中止回滚，另开一个只写逐条结果行、核对租约的
//!      短事务把它登记成「拒收」，同包后面的记录照常处理。环境类错误（连接断、磁盘满、死锁重试用尽等）与其余库错误不变，仍整包退避重试；
//!   4. 写入顺序与锁顺序：设备行 → 提交版本链、逐项、标红、照片登记（照片处理任务随事务登记）、异常事件重算、复核重置、漏检改判
//!      → 逐条结果行 → 月汇总包期后调整（全厂共用热点行）放事务最后；
//!   5. 包级结果（ferry_imports 一行）在全部记录处理完后单独一个短事务登记，与导入任务标完成同一事务（`run_in_write_tx`）；
//!      租约丢失（`LeaseLost`）时包级登记随之回滚，不重复登记。包的归档在提交之后。
//!
//! **照片**：原图先写进暂存目录（`photos/staging/`，与正式原图同一卷，归位是一次改名），文件名在事务外一次定好，事务体重跑也只是
//! 引用同一批暂存文件，不会多写；事务提交后把这条记录登记了的照片挪到正式位置（`photos::original_path`），没用上的（判正常的项带的照片、
//! 拒收、拦截、重复）删掉；事务回滚只删这条的暂存；提交时断了连接、不知道提交成没成的，暂存留着，由下面的「收拾暂存区」按库里有没有登记来定。挪动失败：本次导入报错、任务退避重试；重试时先「收拾暂存区」——已登记进
//! photo_files 的暂存照片挪到正式位置，没登记且放了一小时以上的（进程死在提交前留下的）删掉，正在进行的事务的暂存不动；
//! 编号去重在锁下，重试只会得到「重复」、不会重复入账。照片处理任务若恰在归位之前被领走，读不到原图会报错退避重试，下一轮就读得到。
//! 落盘（工单 #75）：原图写进暂存区时文件落盘、整条记录写完后暂存目录落盘，都在开登记事务**之前**、写事务之外（`stage_record`）；
//! 提交后归位改名，再把正式分区目录与暂存目录各落一次盘（`sync_placed`）。所以登记一旦提交，照片一定已经在盘上：
//! 宿主机这时断电，文件不在正式位置就在暂存区，由「收拾暂存区」找回，不会账上有、盘上没有。
//!
//! **重跑口径**（任务中途被打断后由别的执行者或下一轮接手；或租约过期被回收、两个执行者先后处理同一个包）：
//!   - 已入账的记录在设备锁下判为「重复」，不会重复入账；
//!   - 逐条结果行不重写：重跑（任务第 2 次及以后被领取）时先读出本任务此前已登记的逐条结果行（同一文件名、登记时刻不早于任务登记前
//!     一分钟），包里第 k 次出现的某编号若此前已有第 k 行结果，就沿用那一行计入包级结果、不再处理；所以同一包同一编号不会出现两行「入账」，
//!     包级结果也按第一次处理时的真实结果计（不会因为重跑把已入账的记成「重复」）；
//!   - 每条记录的事务在提交前用 `FOR SHARE` 锁住任务行、核对租约仍在本执行者手上：回收过期租约（`reclaim_expired`）要等这条事务结束，
//!     新执行者领到任务后读到的「此前结果」一定包含旧执行者已提交的全部记录；旧执行者下一条记录核对租约失败即停（`LeaseLost`），不再写。
//!
//! 并发：导入车道可开多个执行者并行处理不同的包；同一台设备的记录靠设备锁串行，不同设备并行。

use super::{
    ACTOR_IMPORT, ALREADY_HANDLED, BAD_UUID, ItemLookup, LATE_EXCEPTION, LATE_SUBMISSION, LATE_SUPPLEMENT, MAX_FAULT_PHOTOS, NOTICE_PACKAGE_REJECTED, Outcome, RELEASE_AUDIT_ACTION,
    RESET_AUDIT_ACTION, RecordError, SOURCE_REPLAY, SUPPLEMENT_BASIS, TASK_IMPORT_PACKAGE, VOID_AUDIT_ACTION, archive_imported, back_to_normal_reason,
    batch_rejected_detail, becomes_current, check_exception_reason, check_hours, check_void_note, clamp_discovered, clip, compare_with_previous,
    control_char_reject_reason, decode_photo,
    device_mismatch, exception_summary,
    fault_unreadable_detail, frozen_columns, guard_flag, hold_notice, judge_result, not_listed, outcome_row, overturn_detail, package_rejected_notice, package_tally,
    parse_shift, parse_time, plate_missing_detail, raw_uuid_and_kind, records_rejected_notice, release_audit_detail, release_failed, reset_audit_detail, reset_flag_detail,
    reset_new_flag_detail, shift_label, submission_header, submission_summary, supplement_header, supplement_item_label, supplement_month_detail,
    supplement_notice, supplement_summary, token_is_current, token_verdict, too_many_fault_photos, trial_run_notice, valid_uuid, version_label,
    void_audit_detail, without_nul,
};
use crate::MainConfig;
use crate::devices::Device;
use crate::devices::pg::{find_active_by_code, find_token_record, get_device};
use crate::durable_fs;
use crate::events::pg::{items_with_events_since, rebuild_item_events};
use crate::ledger::pg::overturn_verdict;
use crate::ferry_pickup::PickupCheck;
use crate::ledger::{EXCEPTION_SOURCE_COLLECTOR, SOURCE_COLLECTOR, SOURCE_SUPPLEMENT};
use crate::monthly_package::pg::record_month_change;
use crate::pg::{lock_device, lock_devices, update_one, write_tx};
use crate::photos::pg::register;
use crate::pilot::pg::unit_at;
use crate::photos::{self, EVIDENCE_NEEDS_REVIEW, EVIDENCE_NOT_APPLICABLE, KIND_FAULT, KIND_PLATE, Stored};
use crate::store::pg::{add_flag, audit, notify};
use crate::store::{
    FLAG_ABNORMAL_TO_NORMAL, FLAG_LATE_AFTER_CORRECTION, FLAG_PICKUP_MISMATCH, FLAG_UNREADABLE_PHOTO, NOTICE_HELD, NOTICE_LATE_AFTER_CORRECTION,
    NOTICE_PICKUP_MISMATCH, NOTICE_SUPPLEMENT,
    NOTICE_TRIAL_RUN, now_text, random_hex,
};
use crate::templates_store::pg::{current_items, frozen_version_for};
use crate::worker::queue::{Executor, LeaseLost, PRIORITY_HIGH, Task, enqueue_unique, run_in_write_tx};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, Shift, ShiftTimes, classify_timing, factory_now, moment_text, parse_moment, shift_times};
use ei_core::contract::{BatchPayload, ExceptionRecord, HoursRecord, Record, SubmissionRecord, SupplementRecord};
use ei_core::ferry_package::{Header, INBOUND_KINDS, Kind, archive_package, list_ready_packages, open_package_owned, read_package};
use ei_core::item_rules::Status;
use ei_core::photo;
use postgres::{Client, GenericClient, Transaction};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 暂存目录名（在照片根目录 `photos/` 下，与正式原图同一卷）。
pub const STAGING_DIR: &str = "staging";
/// 暂存区里没登记、放了这么久的照片视为孤儿（进程死在提交之前留下的），收拾暂存区时删掉；比任何一条记录的事务都长得多。
pub const STAGING_ORPHAN_AGE: Duration = Duration::from_secs(3600);
/// 重跑时认「本任务此前登记的逐条结果行」：登记时刻不早于任务登记时刻减去这个余量（各机器时钟的误差）。
const PRIOR_ROWS_MARGIN_SECONDS: i64 = 60;

impl From<postgres::Error> for RecordError {
    fn from(error: postgres::Error) -> Self {
        RecordError::Fatal(error.into())
    }
}

// ---------------------------------------------------------------------------------------------
// 照片暂存
// ---------------------------------------------------------------------------------------------

/// 暂存目录。
pub fn staging_root(config: &MainConfig) -> PathBuf {
    config.data_dir.join("photos").join(STAGING_DIR)
}

fn staged_path(config: &MainConfig, name: &str) -> PathBuf {
    staging_root(config).join(name)
}

/// 一条记录预先落进暂存区的照片：只含能还原出字节的（还原不出的由事务体按 SQLite 口径标红）。
#[derive(Default)]
struct Staged {
    /// 是否已按记录内容落过暂存（预查到已见过的记录先不落，万一锁下发现要入账再补落）
    prepared: bool,
    plate: Option<Stored>,
    /// （逐项序号, 照片序号）→ 暂存照片
    faults: HashMap<(usize, usize), Stored>,
    /// 铭牌照无法识别、不落原件时的原因（工单 #55 第 3 条：认不出格式的带文件哈希与大小；哈希在事务外算好）
    plate_unreadable: Option<String>,
    /// （逐项序号, 照片序号）→ 故障照无法识别、不落原件的原因（同上）
    unreadable: HashMap<(usize, usize), String>,
}

impl Staged {
    fn all(&self) -> impl Iterator<Item = &Stored> {
        self.plate.iter().chain(self.faults.values())
    }
}

/// 照片还没落暂存（预查已见过、锁下却要入账的少见情形）：事务回滚，落好暂存后重来。
#[derive(Debug)]
struct PhotosNotStaged;

impl std::fmt::Display for PhotosNotStaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "照片尚未落暂存")
    }
}

impl std::error::Error for PhotosNotStaged {}

/// 原图写进暂存区（只读）并落盘，照片名规则同 `photos::archive_original`：随机 + 按文件头识别的扩展名，分区按收到日所属点检月。
/// 工单 #75：返回时文件内容已交到盘上（`durable_fs::write_durably`）；文件名这条目录项由 [`stage_record`] 在整条记录的照片
/// 都写完后对暂存目录落一次盘。落盘不成按写不成处理：删掉半截文件、报错，这条记录不登记。
fn stage_bytes(config: &MainConfig, data: &[u8], received_day: NaiveDate) -> std::io::Result<Stored> {
    let extension = photo::detect_extension(data).unwrap_or(photo::UNKNOWN_EXTENSION);
    let name = format!("{}{extension}", random_hex(16));
    let path = staged_path(config, &name);
    if let Some(parent) = path.parent() {
        durable_fs::create_dir_durably(parent)?;
    }
    if let Err(error) = durable_fs::write_durably(&path, data, true) {
        remove_readonly(&path);
        return Err(error);
    }
    Ok(Stored { name, partition: photos::partition_of(received_day), size: data.len() as i64 })
}

fn remove_readonly(path: &Path) {
    if let Ok(metadata) = std::fs::metadata(path) {
        let mut permissions = metadata.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(path, permissions);
    }
    let _ = std::fs::remove_file(path);
}

fn discard_staged(config: &MainConfig, stored: &Stored) {
    remove_readonly(&staged_path(config, &stored.name));
}

/// 事务没成之后删这条的暂存照片。提交时断了连接的不删：可能已经登记入账，留给「收拾暂存区」按库里有没有登记来归位或清掉。
fn discard_after_failure(config: &MainConfig, staged: &Staged, error: &anyhow::Error) {
    if !crate::pg::commit_unknown(error) {
        discard_all(config, staged);
    }
}

fn discard_all(config: &MainConfig, staged: &Staged) {
    for stored in staged.all() {
        discard_staged(config, stored);
    }
}

/// 记录里带不带照片（决定要不要落暂存）。
fn has_photos(record: &Record) -> bool {
    match record {
        Record::Submission { data, .. } => data.plate_photo.is_some() || data.results.iter().any(|r| !r.fault_photos.is_empty()),
        Record::Supplement { data, .. } => data.items.iter().any(|i| !i.fault_photos.is_empty()),
        Record::Exception { .. } | Record::Hours { .. } => false,
    }
}

/// 把一条记录里能还原的照片全部落进暂存区。收到时间不合法的记录随后整条拒收，不落。出错时已落的删掉。
///
/// 工单 #75：返回成功时，这条记录的每张原图（文件内容）与暂存目录（文件名）都已落盘。调用方都是先调本函数、再开登记的写事务
/// （[`import_once`]、[`release_held`]），所以「照片登记提交」时照片一定已经在盘上——提交之后宿主机断电，
/// 文件还在暂存区或正式位置，[`recover_staged_photos`] 认得出来；不会出现账上有、盘上没有。全程在写事务之外。
fn stage_record(config: &MainConfig, record: &Record) -> anyhow::Result<Staged> {
    let mut staged = Staged { prepared: true, ..Staged::default() };
    let outcome = (|| -> std::io::Result<()> {
        match record {
            Record::Submission { data, .. } => {
                let Some(received) = parse_moment(&data.received_at) else { return Ok(()) };
                let day = received.date_naive();
                match data.plate_photo.as_ref().map(decode_photo) {
                    Some(Ok(bytes)) => staged.plate = Some(stage_bytes(config, &bytes, day)?),
                    Some(Err(note)) => staged.plate_unreadable = Some(note),
                    None => {}
                }
                for (i, result) in data.results.iter().enumerate() {
                    if result.fault_photos.len() > MAX_FAULT_PHOTOS {
                        continue; // 判异常时整条拒收，判正常时用不上
                    }
                    for (j, blob) in result.fault_photos.iter().enumerate() {
                        match decode_photo(blob) {
                            Ok(bytes) => {
                                staged.faults.insert((i, j), stage_bytes(config, &bytes, day)?);
                            }
                            Err(note) => {
                                staged.unreadable.insert((i, j), note);
                            }
                        }
                    }
                }
            }
            Record::Supplement { data, .. } => {
                let Some(received) = parse_moment(&data.received_at) else { return Ok(()) };
                let day = received.date_naive();
                for (i, entry) in data.items.iter().enumerate() {
                    if entry.fault_photos.len() > MAX_FAULT_PHOTOS {
                        continue;
                    }
                    for (j, blob) in entry.fault_photos.iter().enumerate() {
                        match decode_photo(blob) {
                            Ok(bytes) => {
                                staged.faults.insert((i, j), stage_bytes(config, &bytes, day)?);
                            }
                            Err(note) => {
                                staged.unreadable.insert((i, j), note);
                            }
                        }
                    }
                }
            }
            Record::Exception { .. } | Record::Hours { .. } => {}
        }
        // 这条记录的照片都写完了：暂存目录落一次盘（一条记录一次，不是每张一次）
        if staged.all().next().is_some() {
            durable_fs::sync_dir(&staging_root(config))?;
        }
        Ok(())
    })();
    match outcome {
        Ok(()) => Ok(staged),
        Err(error) => {
            discard_all(config, &staged);
            Err(anyhow::Error::from(error).context("照片落暂存区失败"))
        }
    }
}

/// 把一张暂存照片挪到正式位置。别人（收拾暂存区的执行者）已挪好的算成功；跨卷改名不成时复制后删暂存（[`copy_into_place`]）。
/// 头一回用到的点检月分区目录连同它在上级目录里的目录项一起落盘（工单 #75）；改名之后的目录落盘由调用方攒一批做一次
/// （[`sync_placed`]）。
fn move_into_place(config: &MainConfig, name: &str, partition: &str) -> std::io::Result<()> {
    let from = staged_path(config, name);
    let to = photos::original_path(config, partition, name);
    if let Some(parent) = to.parent() {
        durable_fs::create_dir_durably(parent)?;
    }
    match std::fs::rename(&from, &to) {
        Ok(()) => Ok(()),
        Err(_) if !from.exists() && to.exists() => Ok(()),
        Err(error) if from.exists() => copy_into_place(&from, &to)
            .map_err(|copy_error| std::io::Error::new(copy_error.kind(), format!("改名不成（{error}），复制也不成：{copy_error}"))),
        Err(error) => Err(error),
    }
}

/// 改名挪不了（暂存区与正式目录不在一个卷上）时的退路：复制一份到正式位置（只读），副本与所在目录都落盘之后才删暂存里那份
/// （工单 #75：先删后落盘的话，这时断电两头都没有）。失败时暂存里那份原样留着，下一轮再挪。
pub(crate) fn copy_into_place(from: &Path, to: &Path) -> std::io::Result<()> {
    durable_fs::copy_durably(from, to, true)?;
    if let Some(parent) = to.parent() {
        durable_fs::sync_dir(parent)?;
    }
    remove_readonly(from);
    Ok(())
}

/// 一批照片归位（改名）之后：挪进去的各个分区目录、挪出来的暂存目录各落一次盘（工单 #75）。
/// 改名本身不用等这一步——登记提交之前照片已经在暂存区落了盘，改名没保住也只是文件还在暂存区、下一轮收拾时再挪；
/// 这一步是把「已经在正式位置」这件事也交到盘上，免得断电后要靠下一个导入任务来收拾。在写事务之外。
fn sync_placed(config: &MainConfig, partitions: &BTreeSet<String>) -> std::io::Result<()> {
    if partitions.is_empty() {
        return Ok(());
    }
    for partition in partitions {
        durable_fs::sync_dir(&crate::store::originals_root(config).join(partition))?;
    }
    durable_fs::sync_dir(&staging_root(config))
}

/// 事务提交之后：登记了的照片归位，没用上的删掉。归位失败的留在暂存区（下一轮收拾暂存区时再挪），报错让任务重试。
fn settle(config: &MainConfig, staged: &Staged, used: &HashSet<String>) -> anyhow::Result<()> {
    let mut failed = Vec::new();
    let mut placed = BTreeSet::new();
    for stored in staged.all() {
        if used.contains(&stored.name) {
            match move_into_place(config, &stored.name, &stored.partition) {
                Ok(()) => {
                    placed.insert(stored.partition.clone());
                }
                Err(error) => failed.push(format!("{}：{error}", stored.name)),
            }
        } else {
            discard_staged(config, stored);
        }
    }
    if let Err(error) = sync_placed(config, &placed) {
        failed.push(format!("归位后目录落盘：{error}"));
    }
    anyhow::ensure!(failed.is_empty(), "记录已入账，但照片归位失败（留在暂存区，重试时再挪）：{}", failed.join("；"));
    Ok(())
}

/// 收拾暂存区：已登记进 photo_files 的暂存照片挪到正式位置（提交后归位没成的、进程死在提交与归位之间的），
/// 没登记且放了 [`STAGING_ORPHAN_AGE`] 以上的删掉（进程死在提交之前留下的）；正在进行的事务的暂存（没登记、刚写的）不动。
/// 返回（归位数, 删除数）。每个导入任务开头调一次，暂存区平时是空的，开销可以忽略。
pub fn recover_staged_photos(config: &MainConfig, db: &mut impl GenericClient) -> anyhow::Result<(usize, usize)> {
    let Ok(entries) = std::fs::read_dir(staging_root(config)) else { return Ok((0, 0)) };
    let mut files: Vec<(String, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else { continue };
        let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or_else(|_| std::time::SystemTime::now());
        files.push((name, modified));
    }
    if files.is_empty() {
        return Ok((0, 0));
    }
    let names: Vec<&str> = files.iter().map(|(name, _)| name.as_str()).collect();
    let registered: HashMap<String, String> =
        db.query("SELECT name, partition FROM photo_files WHERE name = ANY($1)", &[&names])?.iter().map(|row| (row.get(0), row.get(1))).collect();
    let (mut moved, mut removed) = (0, 0);
    let mut placed = BTreeSet::new();
    for (name, modified) in &files {
        match registered.get(name) {
            Some(partition) => match move_into_place(config, name, partition) {
                Ok(()) => {
                    moved += 1;
                    placed.insert(partition.clone());
                }
                Err(error) => tracing::warn!("[导入] 暂存照片 {name} 归位失败，下一轮再试：{error}"),
            },
            None if modified.elapsed().is_ok_and(|age| age > STAGING_ORPHAN_AGE) => {
                remove_readonly(&staged_path(config, name));
                removed += 1;
            }
            None => {}
        }
    }
    if let Err(error) = sync_placed(config, &placed) {
        tracing::warn!("[导入] 收拾暂存区：归位后目录落盘失败（照片已在正式位置）：{error}");
    }
    if moved + removed > 0 {
        tracing::info!("[导入] 收拾暂存区：归位 {moved} 张、删除孤儿 {removed} 张");
    }
    Ok((moved, removed))
}

// ---------------------------------------------------------------------------------------------
// 读：认设备、令牌、去重
// ---------------------------------------------------------------------------------------------

/// 记录编号是否已见过（已入账或已在拦截区）。去重判断要在锁住记录所属设备之后调，见模块说明。
pub fn record_already_seen(db: &mut impl GenericClient, uuid: &str) -> anyhow::Result<bool> {
    Ok(db
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM submissions WHERE submission_uuid=$1) OR EXISTS(SELECT 1 FROM shift_exceptions WHERE submission_uuid=$1) \
             OR EXISTS(SELECT 1 FROM shift_hour_entries WHERE submission_uuid=$1) OR EXISTS(SELECT 1 FROM held_records WHERE submission_uuid=$1)",
            &[&uuid],
        )?
        .get(0))
}

/// 认出记录属于哪一份设备档案（#11 第 5 条：编号可被报废后的新设备复用，按编号认会串账）。认法从准到宽：
///   ① 带 device_id（采集端随配置包拿到、提交时回带）：按它取档案，且编号必须对得上，对不上整条拒收；
///   ② 没带 device_id（0）但带令牌：令牌从不复用，按令牌留痕找到发给哪份档案，编号对得上就是它；
///   ③ 都认不出：按编号取在用档案；该编号只剩报废档案时取最新的那份；名单里没有这个编号整条拒收。
/// 令牌对不上的记录随后仍由作废令牌拦截（[`check_qr_token`]）拦进待处理区，不会因为这里按编号兜底而直接入账。
fn find_device(db: &mut impl GenericClient, code: &str, device_id: i64, token: &str) -> Result<Device, RecordError> {
    if device_id > 0 {
        return match get_device(db, device_id)? {
            Some(device) if device.code == code => Ok(device),
            _ => Err(device_mismatch(code, device_id)),
        };
    }
    if !token.is_empty() {
        if let Some(record) = find_token_record(db, token)? {
            if let Some(device) = get_device(db, record.device_id)?.filter(|d| d.code == code) {
                return Ok(device);
            }
        }
    }
    if let Some(device) = find_active_by_code(db, code)? {
        return Ok(device);
    }
    let latest: Option<i64> = db.query_opt("SELECT id FROM devices WHERE code=$1 ORDER BY id DESC LIMIT 1", &[&code])?.map(|row| row.get(0));
    match latest {
        Some(id) => get_device(db, id)?.ok_or_else(|| not_listed(code)),
        None => Err(not_listed(code)),
    }
}

/// 认设备并锁住（同一事务里已锁过的不再等）。
fn find_and_lock(tx: &mut Transaction<'_>, code: &str, device_id: i64, token: &str) -> Result<Device, RecordError> {
    let device = find_device(tx, code, device_id, token)?;
    lock_device(tx, device.id)?;
    Ok(device)
}

/// 记录里认设备用的三样：编号、档案主键、令牌。
fn device_keys(record: &Record) -> (&str, i64, &str) {
    match record {
        Record::Submission { data, .. } => (&data.device_code, data.device_id, &data.qr_token),
        Record::Exception { data, .. } => (&data.device_code, data.device_id, &data.qr_token),
        Record::Supplement { data, .. } => (&data.device_code, data.device_id, &data.qr_token),
        Record::Hours { data, .. } => (&data.device_code, data.device_id, &data.qr_token),
    }
}

/// 事务第一步：按记录里的设备号认档案（认不出的返回 None，由后面按 SQLite 口径拒收）。只读。
fn locate(tx: &mut Transaction<'_>, record: &Record) -> anyhow::Result<Option<i64>> {
    let (code, device_id, token) = device_keys(record);
    match find_device(tx, code, device_id, token) {
        Ok(device) => Ok(Some(device.id)),
        Err(RecordError::Fatal(error)) => Err(error),
        Err(_) => Ok(None),
    }
}

/// 主系统侧即刻拦截已作废令牌（#6 第 1 条两层生效口径的第①层）。
/// 放行：令牌就是设备现行令牌；或是本设备的旧令牌、但采集端收妥时刻早于作废时刻（作废前的合法提交）。
/// 拦截：作废之后才收妥的旧令牌提交、别的设备的令牌、从没发出过的令牌。
fn check_qr_token(db: &mut impl GenericClient, device: &Device, token: &str, submitted_at: &FactoryTime) -> Result<(), RecordError> {
    if token_is_current(device, token) {
        return Ok(());
    }
    token_verdict(device, find_token_record(db, token)?, submitted_at)
}

fn item_lookup(db: &mut impl GenericClient, device: &Device, version_items: &[crate::templates_store::ItemDef]) -> anyhow::Result<ItemLookup> {
    let current = match device.template_id {
        Some(template_id) => current_items(db, template_id)?.unwrap_or_default(),
        None => Vec::new(),
    };
    Ok(ItemLookup::from_items(current, version_items))
}

// ---------------------------------------------------------------------------------------------
// 一条记录落库（事务体）
// ---------------------------------------------------------------------------------------------

/// 进门检查口径：收件导入要去重并按令牌拦截；拦截区放行两样都不做。
#[derive(Clone, Copy)]
struct Mode {
    dedupe: bool,
    check_token: bool,
}

/// 封账后到达要记的期后调整：放到事务最后调 `record_month_change`（锁顺序：全厂共用行最后）。
struct MonthChange {
    day: NaiveDate,
    kind: &'static str,
    detail: String,
}

/// 一条记录在事务里的结果。
struct Landed {
    outcome: Outcome,
    month: Option<MonthChange>,
    /// 登记进 photo_files 的暂存照片名（提交后要归位的）
    used: HashSet<String>,
}

impl Landed {
    fn plain(outcome: Outcome) -> Landed {
        Landed { outcome, month: None, used: HashSet::new() }
    }
}

/// 一条记录落库：锁设备 → 去重 → 按种类导入（拒收、拦截都在第一次写库之前判定）。库错误返回 Err，事务回滚。
fn land(tx: &mut Transaction<'_>, record: &Record, staged: &Staged, mode: Mode, pickup: Option<&PickupCheck>) -> anyhow::Result<Landed> {
    // 工单 #77① 第一层：文本字段带 NUL 的整条拒收。要先于一切查库——设备编号、令牌、记录编号都会当查询参数送进库，带 NUL 一样报错
    if let Some(reason) = control_char_reject_reason(record) {
        return Ok(Landed::plain(Outcome::Rejected(reason)));
    }
    if let Some(device_id) = locate(tx, record)? {
        lock_device(tx, device_id)?;
    }
    if mode.dedupe {
        if record_already_seen(tx, record.uuid())? {
            return Ok(Landed::plain(Outcome::Duplicate));
        }
        if !valid_uuid(record.uuid()) {
            return Ok(Landed::plain(Outcome::Rejected(BAD_UUID.into())));
        }
    }
    if !staged.prepared && has_photos(record) {
        return Err(PhotosNotStaged.into());
    }
    let result = match record {
        Record::Submission { submission_uuid, data } => land_submission(tx, submission_uuid, data, staged, mode.check_token, pickup),
        Record::Exception { submission_uuid, data } => land_exception(tx, submission_uuid, data, mode.check_token),
        Record::Hours { submission_uuid, data } => land_hours(tx, submission_uuid, data, mode.check_token),
        Record::Supplement { submission_uuid, data } => land_supplement(tx, submission_uuid, data, staged, mode.check_token, pickup),
    };
    match result {
        Ok(landed) => Ok(landed),
        Err(RecordError::Invalid(reason)) => Ok(Landed::plain(Outcome::Rejected(reason))),
        Err(RecordError::Held(reason, device)) => {
            hold_record(tx, record, &device, &reason)?;
            Ok(Landed::plain(Outcome::Held(reason)))
        }
        Err(RecordError::Fatal(error)) => Err(error),
    }
}

/// 拦截区：原样保存记录（含照片），通知设备部门与所属事业部设备员（#8 第 2 条）。调用方已锁设备。
fn hold_record(tx: &mut Transaction<'_>, record: &Record, device: &Device, reason: &str) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO held_records(submission_uuid, record_kind, device_id, division, reason, record_json, held_at) VALUES ($1,$2,$3,$4,$5,$6,$7) \
         ON CONFLICT DO NOTHING",
        &[&record.uuid(), &record.kind_name(), &device.id, &device.division, &reason, &serde_json::to_string(record).unwrap_or_default(), &now_text()],
    )?;
    let (title, body, key) = hold_notice(record, device, reason);
    notify(tx, NOTICE_HELD, &title, &body, Some(device.id), Some(&device.division), Some(&key))
}

/// 免检申报（业务规格 第 8 条②）。
fn land_exception(tx: &mut Transaction<'_>, uuid: &str, data: &ExceptionRecord, check_token: bool) -> Result<Landed, RecordError> {
    // ---- 判定段（只读）：拒收、拦截都在这里定
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    let device = find_and_lock(tx, &data.device_code, data.device_id, &data.qr_token)?;
    let declared_at = parse_time(&data.declared_at, "申报时间")?;
    if check_token {
        check_qr_token(tx, &device, &data.qr_token, &declared_at)?;
    }
    check_exception_reason(data)?;
    // ---- 写入段
    let reason = clip(&data.reason, 200);
    let declarer = clip(&data.declarer, 50);
    let biz_date = day.to_string();
    let (division, team) = unit_at(tx, &device, &declared_at)?; // 晚到的数据记在当时的归属名下
    tx.execute(
        "INSERT INTO shift_exceptions(submission_uuid, device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
        &[
            &uuid,
            &device.id,
            &biz_date,
            &shift.key(),
            &reason,
            &declarer,
            &moment_text(&declared_at),
            &EXCEPTION_SOURCE_COLLECTOR,
            &division,
            &team,
        ],
    )?;
    // #27①（业务规格 第 8 条）：采集端免检申报晚于漏检冻结到达时，改判已冻结的漏检结论并留痕，
    // 避免报表显示「免检（已申报）」而漏检名单页与只读 API 仍列「漏检」的口径矛盾（设备已在本事务锁住）。
    overturn_verdict(
        tx,
        device.id,
        &biz_date,
        shift,
        "免检（已申报）",
        &format!("采集端免检申报晚到（{declarer}：{reason}）"),
        ACTOR_IMPORT,
    )?;
    let summary = exception_summary(&device, day, shift);
    Ok(Landed {
        month: Some(MonthChange { day, kind: LATE_EXCEPTION, detail: summary.clone() }),
        outcome: Outcome::Imported(summary, false),
        used: HashSet::new(),
    })
}

/// 下班前补填工时（#68）：只追加一行，不动点检记录、不改判按时/逾期与漏检。补填与点检记录分开摆渡，谁先到都行。
fn land_hours(tx: &mut Transaction<'_>, uuid: &str, data: &HoursRecord, check_token: bool) -> Result<Landed, RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    let device = find_and_lock(tx, &data.device_code, data.device_id, &data.qr_token)?;
    let received_at = parse_time(&data.received_at, "收到时间")?;
    if check_token {
        check_qr_token(tx, &device, &data.qr_token, &received_at)?;
    }
    check_hours(data)?;
    let (division, team) = unit_at(tx, &device, &received_at)?; // 晚到的数据记在当时的归属名下
    tx.execute(
        "INSERT INTO shift_hour_entries(submission_uuid, device_id, biz_date, shift_key, run_hours, repair_hours, signer, received_at, imported_at, \
         division, team) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT (submission_uuid) DO NOTHING",
        &[
            &uuid,
            &device.id,
            &day.to_string(),
            &shift.key(),
            &data.run_hours,
            &data.repair_hours,
            &clip(&data.signer, 50),
            &moment_text(&received_at),
            &now_text(),
            &division,
            &team,
        ],
    )?;
    let summary = format!("{} {day} {} 补填工时", device.code, shift.name());
    // 点检月汇总包里没有工时，封账后才到的补填不改封账版、也不触发修订版；年度汇总每次现算，自然带上
    Ok(Landed::plain(Outcome::Imported(summary, false)))
}

/// 点检提交的判定段结果（只读算出，写入段照着写）。
struct SubmissionPlan {
    day: NaiveDate,
    shift: Shift,
    device: Device,
    received_at: FactoryTime,
    times: ShiftTimes,
    discovered_at: Option<FactoryTime>,
    form_opened_at: Option<FactoryTime>,
    template_id: Option<i64>,
    template_version: Option<i64>,
    /// 逐项：（点检项定义, 截短后的值, 判定状态, 判定依据）
    judged: Vec<(Option<crate::templates_store::ItemDef>, String, Status, String)>,
}

/// 点检提交的判定段：入参、设备（并锁）、令牌、时间格式、固化模板版本、逐项判定与故障照张数。只读。
fn plan_submission(tx: &mut Transaction<'_>, data: &SubmissionRecord, check_token: bool) -> Result<SubmissionPlan, RecordError> {
    let (day, shift) = submission_header(data)?;
    let device = find_and_lock(tx, &data.device_code, data.device_id, &data.qr_token)?;
    let received_at = parse_time(&data.received_at, "收到时间")?;
    if check_token {
        check_qr_token(tx, &device, &data.qr_token, &received_at)?;
    }
    let times = shift_times(day, shift);
    let discovered_at = clamp_discovered(&data.discovered_at, &times, &received_at)?;
    let form_opened_at = if data.form_opened_at.trim().is_empty() { None } else { Some(parse_time(&data.form_opened_at, "表单打开时刻")?) };
    // #10 第 2 条：固化本条记录所用的模板版本，逐项按该版本的阈值判定
    let frozen = frozen_version_for(tx, device.template_id, data.template_id, data.template_version, &received_at)?;
    let (template_id, template_version, version_items) = match frozen {
        Some((t, v, items)) => (Some(t), Some(v), items),
        None => (None, None, Vec::new()),
    };
    let lookup = item_lookup(tx, &device, &version_items)?;
    let mut judged = Vec::with_capacity(data.results.len());
    for result in &data.results {
        let entry = judge_result(&lookup, result);
        if entry.2 == Status::Abnormal && result.fault_photos.len() > MAX_FAULT_PHOTOS {
            return Err(too_many_fault_photos(&result.item_name));
        }
        judged.push(entry);
    }
    Ok(SubmissionPlan { day, shift, device, received_at, times, discovered_at, form_opened_at, template_id, template_version, judged })
}

/// 取包时间对账（#56）：收到时间对不上就标红，并给设备部门发一条按包去重的通知。只比较、不读库。
fn flag_pickup_mismatch(
    tx: &mut Transaction<'_>,
    pickup: Option<&PickupCheck>,
    submission_id: i64,
    device_id: i64,
    received_at: &FactoryTime,
) -> anyhow::Result<()> {
    let Some(check) = pickup else { return Ok(()) };
    let Some(detail) = crate::ferry_pickup::mismatch(check, received_at) else { return Ok(()) };
    add_flag(tx, submission_id, device_id, FLAG_PICKUP_MISMATCH, &detail)?;
    let (title, body, key) = crate::ferry_pickup::notice(check);
    notify(tx, NOTICE_PICKUP_MISMATCH, &title, &body, None, None, Some(&key))
}

fn flag_bool(value: bool) -> i64 {
    i64::from(value)
}

/// 导入一次点检提交（一个版本）。
fn land_submission(
    tx: &mut Transaction<'_>,
    uuid: &str,
    data: &SubmissionRecord,
    staged: &Staged,
    check_token: bool,
    pickup: Option<&PickupCheck>,
) -> Result<Landed, RecordError> {
    let plan = plan_submission(tx, data, check_token)?;
    write_submission(tx, uuid, data, plan, staged, pickup).map_err(RecordError::Fatal)
}

/// 点检提交（一次提交 = 一个版本）的写入段。
fn write_submission(
    tx: &mut Transaction<'_>,
    uuid: &str,
    data: &SubmissionRecord,
    plan: SubmissionPlan,
    staged: &Staged,
    pickup: Option<&PickupCheck>,
) -> anyhow::Result<Landed> {
    let SubmissionPlan { day, shift, device, received_at, times, discovered_at, form_opened_at, template_id, template_version, judged } = plan;
    let timing = classify_timing(day, shift, &received_at);
    let received_text = moment_text(&received_at);
    let biz_date = day.to_string();
    let mut used = HashSet::new();
    // 乱序晚到（#8 第 3 条）：本设备已经入账了比这条更晚在采集端收到的记录，这条才到（设备锁下查，并行导入互相看得见）
    let out_of_order: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM submissions WHERE device_id=$1 AND source=$2 AND received_at > $3)",
            &[&device.id, &SOURCE_COLLECTOR, &received_text],
        )?
        .get(0);
    // 同班多版本（业务规格 第 5 条、#27③）：若本班已由设备员做过后台更正/期后修订单，
    // 晚到的采集端版本不得静默取代更正版——一律记为 superseded 保留在版本历史里，同时标红并通知设备员核对。
    let has_correction: Option<i64> = tx
        .query_opt(
            "SELECT version FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state<>'supplement' AND source<>$4 \
             ORDER BY id DESC LIMIT 1",
            &[&device.id, &biz_date, &shift.key(), &SOURCE_COLLECTOR],
        )?
        .map(|row| row.get(0));
    let newest: Option<(i64, String)> = tx
        .query_opt(
            "SELECT version, received_at FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state<>'supplement' \
             ORDER BY version DESC, received_at DESC LIMIT 1",
            &[&device.id, &biz_date, &shift.key()],
        )?
        .map(|row| (row.get(0), row.get(1)));
    let becomes_current = has_correction.is_none() && becomes_current(newest.as_ref(), data.version, &received_text);
    let previous_current: Option<i64> = if becomes_current {
        tx.query_opt(
            "SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state='current' ORDER BY id LIMIT 1",
            &[&device.id, &biz_date, &shift.key()],
        )?
        .map(|row| row.get(0))
    } else {
        None
    };
    // 「上一版」与「后面的版本」（工单 #77②，业务规格 第 5 条）。比较对象一律是本班版本链上紧邻的上一版（按版本号，同号按收到时刻）：
    //   - 这一版成为现行版（按版本先后到达的常态）：上一版就是到达这一刻的现行版，后面没有版本——与修复前完全相同，不多查库；
    //   - 这一版晚到（本班已有版本号更大、或同号而收到更晚的采集端版本先入了账）：上一版取链上排在它前面的那一版（没有就是没有），
    //     排在它后面的各版当初是跟别的版本（或没得比）比出来的，要拿这一版重新比（见 `realign_later_versions`）。
    //     三版及以上、晚到的不是首版也照此办，所以不论几个版本、按什么先后到，最终结果都与按版本先后到达一致；
    //   - 本班已有后台更正（#27③）：晚到的采集端版本只留痕，不与任何版本比较，也不回补、不改写更正版和别的版本（修复前即如此）。
    let (previous_version, later_versions): (Option<i64>, Vec<i64>) = if becomes_current {
        (previous_current, Vec::new())
    } else if has_correction.is_some() {
        (None, Vec::new())
    } else {
        let chain = shift_chain(tx, device.id, &biz_date, shift)?;
        let position = chain.partition_point(|v| (v.version, v.received_at.as_str()) < (data.version, received_text.as_str()));
        (position.checked_sub(1).map(|index| chain[index].id), chain[position..].iter().map(|v| v.id).collect())
    };
    if becomes_current {
        tx.execute(
            "UPDATE submissions SET record_state='superseded' WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state='current'",
            &[&device.id, &biz_date, &shift.key()],
        )?;
    }
    // 铭牌照：本版没重拍就沿用本班【首次提交】的照片、指纹与证据等级（#4 第 9 条）
    let plate = if data.plate_photo.is_some() { staged.plate.as_ref() } else { None };
    // 包里有铭牌照却没落成暂存：还原不出或认不出格式（#55 第 3 条，原因在事务外算好）
    let plate_unreadable: Option<&str> = if data.plate_photo.is_some() && plate.is_none() {
        Some(staged.plate_unreadable.as_deref().unwrap_or("照片数据无法还原"))
    } else {
        None
    };
    #[allow(clippy::type_complexity)]
    let inherited: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>)> = if data.plate_photo.is_none() {
        tx.query_opt(
            "SELECT plate_file, plate_sha256, plate_average_hash, plate_exif_at, evidence_level FROM submissions \
             WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND plate_file IS NOT NULL AND record_state<>'supplement' ORDER BY version, id LIMIT 1",
            &[&device.id, &biz_date, &shift.key()],
        )?
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
    } else {
        None
    };
    let plate_file = plate.map(|s| s.name.clone()).or_else(|| inherited.as_ref().map(|i| i.0.clone()));
    let (division, team) = unit_at(tx, &device, &received_at)?; // 晚到的数据记在当时的归属名下
    let submission_id: i64 = tx
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, \
             edit_reason, discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash, plate_exif_at, plate_inherited, \
             evidence_level, imported_at, source, division, team, template_id, template_version) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24) RETURNING id",
            &[
                &uuid,
                &device.id,
                &biz_date,
                &shift.key(),
                &data.version,
                &(if becomes_current { "current" } else { "superseded" }),
                &clip(&data.signer, 50),
                &received_text,
                &timing.key(),
                &clip(&data.edit_reason, 300),
                &discovered_at.map(|t| moment_text(&t)),
                &form_opened_at.map(|t| moment_text(&t)),
                &plate_file,
                &inherited.as_ref().and_then(|i| i.1.clone()),
                &inherited.as_ref().and_then(|i| i.2.clone()),
                &inherited.as_ref().and_then(|i| i.3.clone()),
                &flag_bool(inherited.is_some()),
                &Option::<String>::None,
                &now_text(),
                &SOURCE_COLLECTOR,
                &division,
                &team,
                &template_id,
                &template_version,
            ],
        )?
        .get(0);
    if data.trial_run {
        mark_trial_run(tx, &device, submission_id, &biz_date, shift, &data.signer, &received_at)?;
    }
    if let Some(stored) = plate {
        register(tx, stored, KIND_PLATE, device.id, submission_id)?;
        used.insert(stored.name.clone());
        // #27⑤（业务规格 第 2 条）：同班改单版本若先于首版到达，当时没找到首版铭牌照会被误标「铭牌照片缺失」；
        // 首版后到时自动把铭牌照回补给同班缺少铭牌照的其他版本，并撤掉尚未复核的「铭牌照片缺失」误报标红；
        // 随后照片车道处理完首版铭牌照时，会按 `WHERE plate_file=$5` 一并更新这些版本的指纹与证据等级。
        let missing_siblings: Vec<i64> = tx
            .query(
                "SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 \
                 AND record_state<>'supplement' AND id<>$4 AND plate_file IS NULL ORDER BY id",
                &[&device.id, &biz_date, &shift.key(), &submission_id],
            )?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if !missing_siblings.is_empty() {
            let missing_detail = plate_missing_detail(None);
            for sibling_id in &missing_siblings {
                tx.execute(
                    "UPDATE submissions SET plate_file=$1, plate_inherited=1, evidence_level=NULL WHERE id=$2",
                    &[&stored.name, sibling_id],
                )?;
                tx.execute(
                    "DELETE FROM flags WHERE submission_id=$1 AND kind=$2 AND detail=$3 AND reviewed_at IS NULL",
                    &[sibling_id, &FLAG_UNREADABLE_PHOTO, &missing_detail],
                )?;
            }
            audit(
                tx,
                ACTOR_IMPORT,
                "同班首版晚到回补铭牌照",
                &format!(
                    "设备 {} {} {} 第 {} 版晚到，已为先到的 {} 条改单版本回补铭牌照并清除缺失标红",
                    device.code,
                    biz_date,
                    shift.name(),
                    data.version,
                    missing_siblings.len()
                ),
            )?;
        }
    }
    let previous_items: PreviousItems = match previous_version {
        None => HashMap::new(),
        Some(previous_id) => items_for_comparison(tx, previous_id)?,
    };
    let mut abnormal_count = 0;
    let mut back_to_normal = Vec::new();
    let mut normal_items = Vec::new(); // 本版判正常的项（编号, 名称）
    let mut touched_items = Vec::new(); // 一定要重算事件链的项：判异常的、误填标记变了的
    for (index, (result, (item, value, status, basis))) in data.results.iter().zip(judged).enumerate() {
        let item_id = item.as_ref().map(|i| i.id);
        let before = item_id.and_then(|id| previous_items.get(&id));
        // 本版这一项自带的故障照（判异常才收；带了却认不出的标红、不存，也算带过，不再沿用上一版的）
        let brought_fault_photos = status == Status::Abnormal && !result.fault_photos.is_empty();
        let mut own_fault_files: Vec<String> = Vec::new();
        let mut fresh: Vec<&Stored> = Vec::new();
        if brought_fault_photos {
            for photo_index in 0..result.fault_photos.len() {
                match staged.faults.get(&(index, photo_index)) {
                    Some(stored) => {
                        own_fault_files.push(stored.name.clone());
                        fresh.push(stored);
                    }
                    None => {
                        let note = staged.unreadable.get(&(index, photo_index)).map_or("照片数据无法还原", String::as_str);
                        add_flag(tx, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &fault_unreadable_detail(&result.item_name, note))?
                    }
                }
            }
        }
        // 与上一版比较：故障照沿用（#4 第 2 条①）、「误填」（#4 第 6 条①）、异常改回正常（#4 第 9 条）
        let compared = compare_with_previous(status, brought_fault_photos, own_fault_files, result.misfiled, before);
        let item_name = item.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| clip(&result.item_name, 100));
        let (fill_kind, standard, low, high, low_inc, high_inc, unit) = frozen_columns(item.as_ref());
        // misfiled_claimed、own_fault_photos 记本版自己报的原始情况：更早的版本晚到时凭它们重新比较（工单 #77②）
        let own_fault_photos = if brought_fault_photos { result.fault_photos.len() as i64 } else { 0 };
        tx.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fault_inherited, misfiled, \
             fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, judge_basis, misfiled_claimed, own_fault_photos) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19)",
            &[
                &submission_id,
                &item_id,
                &item_name,
                &status.key(),
                &value,
                &clip(&result.note, 300),
                &serde_json::to_string(&compared.fault_files).unwrap_or_default(),
                &flag_bool(compared.fault_inherited),
                &flag_bool(compared.misfiled),
                &fill_kind,
                &standard,
                &low,
                &high,
                &low_inc.map(flag_bool),
                &high_inc.map(flag_bool),
                &unit,
                &basis,
                &flag_bool(result.misfiled),
                &own_fault_photos,
            ],
        )?;
        for stored in fresh {
            register(tx, stored, KIND_FAULT, device.id, submission_id)?;
            used.insert(stored.name.clone());
        }
        if status == Status::Abnormal {
            abnormal_count += 1;
        } else if compared.back_to_normal {
            back_to_normal.push(item_name.clone());
        }
        if let Some(id) = item_id {
            if status == Status::Abnormal { &mut touched_items } else { &mut normal_items }.push((id, item_name));
        }
    }
    // 工单 #77②：这一版晚到时，排在它后面的各版拿它重新比较、回补逐项结论。要在重算事件链之前做——事件的「待确认作废」看的是逐项的误填标记
    let realigned = realign_later_versions(tx, submission_id, &previous_items, &later_versions)?;
    for changed in &realigned.misfiled_changed {
        if !touched_items.iter().any(|(item_id, _)| *item_id == changed.0) {
            touched_items.push(changed.clone());
        }
    }
    // 按业务时间重算本版涉及的点检项的异常事件链；自本班上班时刻起重算（#8 第 3 条）。判正常的项只算还牵扯着事件的
    let normal_ids: Vec<i64> = normal_items.iter().map(|(id, _)| *id).collect();
    let unsettled = items_with_events_since(tx, device.id, &normal_ids, times.starts_at)?;
    let already: HashSet<i64> = touched_items.iter().map(|(id, _)| *id).collect();
    touched_items.extend(normal_items.into_iter().filter(|(id, _)| unsettled.contains(id) && !already.contains(id)));
    for (item_id, item_name) in &touched_items {
        rebuild_item_events(tx, device.id, *item_id, item_name, ACTOR_IMPORT, Some(times.starts_at))?;
    }
    if !back_to_normal.is_empty() {
        reset_shift_review(tx, device.id, &biz_date, shift, submission_id, &back_to_normal_reason(&back_to_normal))?;
    }
    // 工单 #77②：紧邻的下一版「异常改回正常」的结论变了，标红与复核重置跟着回补（先重置这一版自己的，再轮到下一版，同按版本先后到达的次序）
    let flag_realigned = match &realigned.next_version {
        Some(next) => realign_back_to_normal_flag(tx, device.id, &biz_date, shift, next)?,
        None => false,
    };
    if realigned.items_changed > 0 || flag_realigned {
        audit(
            tx,
            ACTOR_IMPORT,
            REALIGN_AUDIT_ACTION,
            &format!(
                "设备 {} {} {} 第 {} 版晚到，已按版本先后为先到的 {} 个版本重新比较：逐项结论（故障照沿用、误填）改动 {} 处{}",
                device.code,
                biz_date,
                shift.name(),
                data.version,
                later_versions.len(),
                realigned.items_changed,
                if flag_realigned { "，「异常改回正常」标红已回补" } else { "" }
            ),
        )?;
    }
    let label = shift_label(&device, &biz_date, shift);
    if let Some(corr_ver) = has_correction {
        // #27③：后台更正后收到采集端晚到版本，保留原更正版为当前版，并标红+通知设备员与设备部门核对
        let detail = format!(
            "{label} 已有后台更正（第 {corr_ver} 版），采集端第 {} 版（收到时刻 {}）晚到未覆盖更正版，请核对版本历史决定是否再次更正",
            data.version,
            received_at.format("%m-%d %H:%M")
        );
        add_flag(tx, submission_id, device.id, FLAG_LATE_AFTER_CORRECTION, &detail)?;
        let title = format!("后台更正后收到采集端晚到版本：{label}");
        let dedupe_key = format!("late-after-correction:{uuid}");
        notify(tx, NOTICE_LATE_AFTER_CORRECTION, &title, &detail, Some(device.id), Some(&device.division), Some(&dedupe_key))?;
    }
    let evidence: Option<String> = if let Some(inherited) = &inherited {
        inherited.4.clone()
    } else if plate.is_some() {
        None
    } else {
        add_flag(tx, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &plate_missing_detail(plate_unreadable))?;
        Some(EVIDENCE_NEEDS_REVIEW.to_string())
    };
    tx.execute("UPDATE submissions SET evidence_level=$1 WHERE id=$2", &[&evidence, &submission_id])?;
    if let Some((kind, detail)) = guard_flag(day, shift, &received_at, timing) {
        add_flag(tx, submission_id, device.id, kind, &detail)?;
    }
    flag_pickup_mismatch(tx, pickup, submission_id, device.id, &received_at)?;
    if timing.completes_shift() {
        // 原班次已冻结为漏检后又收到合格迟交：结论改记实际时效并留痕（#4 第 4 条；设备已在本事务锁住）
        overturn_verdict(tx, device.id, &biz_date, shift, timing.name(), &overturn_detail(data.version, &received_at, timing), ACTOR_IMPORT)?;
    }
    let summary = submission_summary(&label, data.version, timing, abnormal_count, evidence.as_deref(), out_of_order.then_some(&times));
    Ok(Landed {
        outcome: Outcome::Imported(summary, out_of_order),
        month: Some(MonthChange { day, kind: LATE_SUBMISSION, detail: version_label(&label, data.version) }),
        used,
    })
}

/// 临时试车点检（#12 第 8 条）：照常入库，标黄并通知设备员确认是否恢复在用。同一班次只通知一次。
fn mark_trial_run(
    tx: &mut Transaction<'_>,
    device: &Device,
    submission_id: i64,
    biz_date: &str,
    shift: Shift,
    signer: &str,
    received_at: &FactoryTime,
) -> anyhow::Result<()> {
    tx.execute("UPDATE submissions SET trial_run=1 WHERE id=$1", &[&submission_id])?;
    let (title, body, key) = trial_run_notice(device, biz_date, shift, signer, received_at);
    notify(tx, NOTICE_TRIAL_RUN, &title, &body, Some(device.id), Some(&device.division), Some(&key))
}

// ---------------------------------------------------------------------------------------------
// 同班版本链：更早的版本晚到时，给后面的版本重新比较、回补（工单 #77②）
// ---------------------------------------------------------------------------------------------

/// 回补的留痕动作。
const REALIGN_AUDIT_ACTION: &str = "同班早版晚到回补比较结论";

/// 上一版逐项的（状态, 故障照文件名 JSON），按点检项编号查（[`compare_with_previous`] 的 `before`）。
type PreviousItems = HashMap<i64, (String, String)>;

/// 本班版本链上的一个版本。
struct ChainVersion {
    id: i64,
    version: i64,
    received_at: String,
}

/// 本班的版本链（不含补充上报），从早到晚：按版本号，同号按收到时刻（按字节序比，同 `becomes_current`）。
/// 版本号、收到时刻都相同的，先入账的排在后面——`becomes_current` 要「严格更晚」才取代，这种并列里先入账的那条是现行版。
/// 只在这一版晚到、本班又没有后台更正时才查，所以链上全是采集端版本。调用方已锁设备。
fn shift_chain(tx: &mut Transaction<'_>, device_id: i64, biz_date: &str, shift: Shift) -> anyhow::Result<Vec<ChainVersion>> {
    let mut chain: Vec<ChainVersion> = tx
        .query(
            "SELECT id, version, received_at FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state<>'supplement'",
            &[&device_id, &biz_date, &shift.key()],
        )?
        .iter()
        .map(|row| ChainVersion { id: row.get(0), version: row.get(1), received_at: row.get(2) })
        .collect();
    chain.sort_by(|a, b| (a.version, a.received_at.as_str(), std::cmp::Reverse(a.id)).cmp(&(b.version, b.received_at.as_str(), std::cmp::Reverse(b.id))));
    Ok(chain)
}

/// 取一个版本逐项的（状态, 故障照文件名 JSON），给下一版比较用。对不上模板的项（没有点检项编号）不参与比较。
fn items_for_comparison(tx: &mut Transaction<'_>, submission_id: i64) -> anyhow::Result<PreviousItems> {
    Ok(tx
        .query("SELECT item_id, status, fault_files FROM submission_items WHERE submission_id=$1 AND item_id IS NOT NULL ORDER BY id", &[&submission_id])?
        .iter()
        .map(|row| (row.get::<_, i64>(0), (row.get::<_, String>(1), row.get::<_, String>(2))))
        .collect())
}

/// 紧邻的下一版「异常改回正常」的项：回补前（跟原来的上一版比）与回补后（跟晚到的这一版比）各是哪些。
struct NextVersionBackToNormal {
    submission_id: i64,
    was: Vec<String>,
    now: Vec<String>,
}

/// [`realign_later_versions`] 的结果。
#[derive(Default)]
struct Realigned {
    /// 改动了多少行逐项结果
    items_changed: usize,
    /// 误填标记变了的点检项（编号, 名称）：它们的异常事件链要重算（事件的「待确认作废」看这个标记）
    misfiled_changed: Vec<(i64, String)>,
    /// 紧邻的下一版「异常改回正常」的前后变化（没有后面的版本时为空）
    next_version: Option<NextVersionBackToNormal>,
}

/// 一个版本晚到之后，给本班排在它后面、已经入账的各版重新「与上一版比较」，把逐项结论回补成按版本先后到达时的样子（工单 #77②）。
///
/// 为什么要回补：改单版先导入时没有「上一版」可比——仍判异常、没重拍的项沿用不到故障照，改回正常的项「误填」不成立、
/// 也不知道是「异常改回正常」；首版（或中间某一版）后到，这些结论就该补上。#27⑤ 当时只回补了铭牌照。
///
/// 做法：`later` 是链上排在晚到这一版后面的各版（从早到晚）。逐版拿它前面那一版的逐项来比，判定用入账时的同一份
/// [`compare_with_previous`]：
///   - 紧邻的下一版：比较对象由原来的上一版（`old_previous`，没有就是空的）换成了晚到的这一版，故障照沿用、误填、异常改回正常都可能变；
///   - 再往后的各版：比较对象没换，但它前面那一版的故障照可能刚被回补，沿用的故障照要顺着链往后传，所以也过一遍。
///
/// 每一项「本版自己报了什么」取自入账时记下的两列：`misfiled_claimed`（勾没勾误填）、`own_fault_photos`（自带几张故障照）。
///
/// 只改逐项结果的 `fault_files`、`fault_inherited`、`misfiled` 三列；标红的回补由调用方在重算事件链之后调
/// [`realign_back_to_normal_flag`]。本班有后台更正时调用方不会传 `later`（#27③：不回补、不改写）。调用方已锁设备。
///
/// 事件的「待确认作废」跟着误填标记走：标记补上了，调用方随后重算事件链，事件就进待确认作废（与按版本先后到达一致）。
/// 一处已知出入：误填标记因回补被**撤回**时（后一版勾了误填、先跟更早的异常版比成立了，真正紧邻的上一版晚到后发现它其实是正常——
/// 只有不守约定的包才会这样，正常的采集端只在上一版是异常时才让勾），事件上已提出的「待确认作废」申请不会跟着撤：
/// 事件重算的现行口径是申请一经提出就留着等人确认，从不自动撤回，这里不擅自改，留给项目方定（`tests_t77` 有用例写明现状）。
fn realign_later_versions(tx: &mut Transaction<'_>, arrived_id: i64, old_previous: &PreviousItems, later: &[i64]) -> anyhow::Result<Realigned> {
    let mut realigned = Realigned::default();
    if later.is_empty() {
        return Ok(realigned);
    }
    let mut previous = items_for_comparison(tx, arrived_id)?;
    for (position, version_id) in later.iter().enumerate() {
        let rows = tx.query(
            "SELECT id, item_id, item_name, status, fault_files, fault_inherited, misfiled, misfiled_claimed, own_fault_photos \
             FROM submission_items WHERE submission_id=$1 AND item_id IS NOT NULL ORDER BY id",
            &[version_id],
        )?;
        let mut current = PreviousItems::new();
        let mut back_to_normal = NextVersionBackToNormal { submission_id: *version_id, was: Vec::new(), now: Vec::new() };
        for row in &rows {
            let (row_id, item_id, item_name): (i64, i64, String) = (row.get(0), row.get(1), row.get(2));
            let (status_key, fault_files, fault_inherited, misfiled): (String, String, i64, i64) = (row.get(3), row.get(4), row.get(5), row.get(6));
            let (misfiled_claimed, own_fault_photos): (i64, i64) = (row.get(7), row.get(8));
            let status = Status::from_key(&status_key);
            let brought_fault_photos = status == Status::Abnormal && own_fault_photos > 0;
            let own_fault_files: Vec<String> = if brought_fault_photos { serde_json::from_str(&fault_files).unwrap_or_default() } else { Vec::new() };
            let compared = compare_with_previous(status, brought_fault_photos, own_fault_files, misfiled_claimed != 0, previous.get(&item_id));
            let new_fault_files = serde_json::to_string(&compared.fault_files).unwrap_or_default();
            if new_fault_files != fault_files || flag_bool(compared.fault_inherited) != fault_inherited || flag_bool(compared.misfiled) != misfiled {
                tx.execute(
                    "UPDATE submission_items SET fault_files=$1, fault_inherited=$2, misfiled=$3 WHERE id=$4",
                    &[&new_fault_files, &flag_bool(compared.fault_inherited), &flag_bool(compared.misfiled), &row_id],
                )?;
                realigned.items_changed += 1;
                if flag_bool(compared.misfiled) != misfiled {
                    realigned.misfiled_changed.push((item_id, item_name.clone()));
                }
            }
            if position == 0 {
                // 原来跟 old_previous 比时是不是「异常改回正常」（同 `compare_with_previous` 的判法，只看状态）
                if status != Status::Abnormal && old_previous.get(&item_id).is_some_and(|(s, _)| s == "abnormal") {
                    back_to_normal.was.push(item_name.clone());
                }
                if compared.back_to_normal {
                    back_to_normal.now.push(item_name);
                }
            }
            current.insert(item_id, (status_key, new_fault_files));
        }
        if position == 0 {
            realigned.next_version = Some(back_to_normal);
        }
        previous = current;
    }
    Ok(realigned)
}

/// 回补紧邻的下一版的「异常改回正常」标红（工单 #77②；#4 第 9 条），返回有没有改动。在晚到的这一版自己的复核重置之后调。
///   - 前后一样：不动；
///   - 原来没有、现在有（改单版先到、首版后到的常见情形）：同入账时一样，重置本班已复核的标红并新增这条标红（[`reset_shift_review`]）；
///   - 原来有、现在没有或项变了（三版及以上：这次「改回正常」其实发生在刚晚到的中间那一版）：只动上次比较时自动生成、没人碰过的那一条
///     （说明与当时自动写的一字不差，没有初核、复核、抽查、争议保留的痕迹，也没被重置过）——删掉或改成现在的说明；
///     有人工痕迹的留着不动，由人去看。
fn realign_back_to_normal_flag(tx: &mut Transaction<'_>, device_id: i64, biz_date: &str, shift: Shift, next: &NextVersionBackToNormal) -> anyhow::Result<bool> {
    if next.was == next.now {
        return Ok(false);
    }
    if next.was.is_empty() {
        reset_shift_review(tx, device_id, biz_date, shift, next.submission_id, &back_to_normal_reason(&next.now))?;
        return Ok(true);
    }
    let untouched: Option<i64> = tx
        .query_opt(
            "SELECT id FROM flags WHERE submission_id=$1 AND kind=$2 AND detail=$3 AND reviewed_at IS NULL AND staff_reviewed_at IS NULL \
             AND spot_checked_at IS NULL AND dispute_hold=0 AND dispute_set_at IS NULL ORDER BY id LIMIT 1",
            &[&next.submission_id, &FLAG_ABNORMAL_TO_NORMAL, &reset_new_flag_detail(&back_to_normal_reason(&next.was))],
        )?
        .map(|row| row.get(0));
    let Some(flag_id) = untouched else { return Ok(false) };
    if next.now.is_empty() {
        tx.execute("DELETE FROM flags WHERE id=$1", &[&flag_id])?;
    } else {
        tx.execute("UPDATE flags SET detail=$1 WHERE id=$2", &[&reset_new_flag_detail(&back_to_normal_reason(&next.now)), &flag_id])?;
    }
    Ok(true)
}

/// 把「异常」改回「正常」的版本：重置本班已复核的标红、重新进待复核，并新增一条「异常改回正常」标红（#4 第 9 条）。
/// 调用方负责先在本事务里锁这台设备（后台更正的 PostgreSQL 版也调这里）。
pub(crate) fn reset_shift_review(
    tx: &mut Transaction<'_>,
    device_id: i64,
    biz_date: &str,
    shift: Shift,
    submission_id: i64,
    reason: &str,
) -> anyhow::Result<()> {
    let reviewed: Vec<(i64, String, String, String, String)> = tx
        .query(
            "SELECT f.id, f.detail, COALESCE(f.reviewer,''), COALESCE(f.reviewed_at,''), COALESCE(f.review_note,'') FROM flags f \
             JOIN submissions s ON s.id=f.submission_id WHERE s.device_id=$1 AND s.biz_date=$2 AND s.shift_key=$3 AND f.reviewed_at IS NOT NULL ORDER BY f.id",
            &[&device_id, &biz_date, &shift.key()],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    for (id, detail, reviewer, reviewed_at, note) in &reviewed {
        tx.execute(
            "UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, detail=$1 WHERE id=$2",
            &[&reset_flag_detail(detail, reviewer, reviewed_at, note, reason), id],
        )?;
    }
    add_flag(tx, submission_id, device_id, FLAG_ABNORMAL_TO_NORMAL, &reset_new_flag_detail(reason))?;
    if !reviewed.is_empty() {
        audit(tx, ACTOR_IMPORT, RESET_AUDIT_ACTION, &reset_audit_detail(device_id, biz_date, shift, reason))?;
    }
    Ok(())
}

/// 追加异常补充上报（#9 第 2 条）：另存一条关联本班的补充记录（版本号 0、不进版本链、不计本班完成），
/// 导入即按业务时间重算涉及点检项的异常事件链（开异常事件）并通知设备员；不覆盖原记录、不能把异常改成正常。
fn land_supplement(
    tx: &mut Transaction<'_>,
    uuid: &str,
    data: &SupplementRecord,
    staged: &Staged,
    check_token: bool,
    pickup: Option<&PickupCheck>,
) -> Result<Landed, RecordError> {
    // ---- 判定段（只读）
    let (day, shift) = supplement_header(data)?;
    let device = find_and_lock(tx, &data.device_code, data.device_id, &data.qr_token)?;
    let received_at = parse_time(&data.received_at, "收到时间")?;
    if check_token {
        check_qr_token(tx, &device, &data.qr_token, &received_at)?;
    }
    let times = shift_times(day, shift);
    let discovered_at = clamp_discovered(&data.discovered_at, &times, &received_at)?;
    if let Some(entry) = data.items.iter().find(|entry| entry.fault_photos.len() > MAX_FAULT_PHOTOS) {
        return Err(too_many_fault_photos(&entry.item_name));
    }
    // 上报时用的可能是上一版模板（表打开后换了版、新配置还没摆渡到采集端）：按收到那一刻的版本补上已删掉的项，不然认不出是哪一项、开不了异常（工单 #99）
    let version_at_receipt = frozen_version_for(tx, device.template_id, 0, 0, &received_at)?.map(|(_, _, items)| items).unwrap_or_default();
    let lookup = item_lookup(tx, &device, &version_at_receipt)?;
    // ---- 写入段
    let biz_date = day.to_string();
    let timing = classify_timing(day, shift, &received_at);
    let (division, team) = unit_at(tx, &device, &received_at)?; // 晚到的数据记在当时的归属名下
    let submission_id: i64 = tx
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, \
             discovered_at, evidence_level, imported_at, source, division, team) VALUES ($1,$2,$3,$4,0,'supplement',$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING id",
            &[
                &uuid,
                &device.id,
                &biz_date,
                &shift.key(),
                &clip(&data.signer, 50),
                &moment_text(&received_at),
                &timing.key(),
                &discovered_at.map(|t| moment_text(&t)),
                &EVIDENCE_NOT_APPLICABLE,
                &now_text(),
                &SOURCE_SUPPLEMENT,
                &division,
                &team,
            ],
        )?
        .get(0);
    let mut used = HashSet::new();
    let mut names = Vec::new();
    let mut without_event = Vec::new();
    for (index, entry) in data.items.iter().enumerate() {
        let item = lookup.find(entry.item_id, &entry.item_name).cloned();
        let fresh: Vec<&Stored> = (0..entry.fault_photos.len()).filter_map(|j| staged.faults.get(&(index, j))).collect();
        // 补充上报的照片还原不出或认不出格式（#55 第 3 条）：同样不存原件，标红留下原因（认不出格式的带文件哈希与大小）
        let unreadable: Vec<&String> = (0..entry.fault_photos.len()).filter_map(|j| staged.unreadable.get(&(index, j))).collect();
        let fault_files: Vec<String> = fresh.iter().map(|s| s.name.clone()).collect();
        let item_name = item.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| clip(&entry.item_name, 100));
        let (fill_kind, standard, low, high, low_inc, high_inc, unit) = frozen_columns(item.as_ref());
        tx.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fill_kind, standard, range_low, \
             range_high, low_inclusive, high_inclusive, range_unit, judge_basis) VALUES ($1,$2,$3,'abnormal','',$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)",
            &[
                &submission_id,
                &item.as_ref().map(|i| i.id),
                &item_name,
                &clip(&entry.note, 300),
                &serde_json::to_string(&fault_files).unwrap_or_default(),
                &fill_kind,
                &standard,
                &low,
                &high,
                &low_inc.map(flag_bool),
                &high_inc.map(flag_bool),
                &unit,
                &SUPPLEMENT_BASIS,
            ],
        )?;
        for stored in fresh {
            register(tx, stored, KIND_FAULT, device.id, submission_id)?;
            used.insert(stored.name.clone());
        }
        for note in unreadable {
            add_flag(tx, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &fault_unreadable_detail(&item_name, note))?;
        }
        // 认不出是哪一项、或这一项的异常已随删项迁走的，没有事件可开：通知里如实写，不能说「已开启」
        match &item {
            Some(item) if !crate::events::pg::migrated_away(tx, device.id, item.id)? => {
                rebuild_item_events(tx, device.id, item.id, &item.name, ACTOR_IMPORT, Some(times.starts_at))?;
            }
            _ => without_event.push(item_name.clone()),
        }
        names.push(supplement_item_label(&item_name, &entry.note));
    }
    let (title, body, key) = supplement_notice(&device, &biz_date, shift, &data.signer, &names, &without_event, uuid);
    notify(tx, NOTICE_SUPPLEMENT, &title, &body, Some(device.id), Some(&device.division), Some(&key))?;
    flag_pickup_mismatch(tx, pickup, submission_id, device.id, &received_at)?;
    Ok(Landed {
        outcome: Outcome::Imported(supplement_summary(&device, &biz_date, shift, data.items.len()), false),
        month: Some(MonthChange { day, kind: LATE_SUPPLEMENT, detail: supplement_month_detail(&device, &biz_date, shift) }),
        used,
    })
}

// ---------------------------------------------------------------------------------------------
// 一条记录一个事务
// ---------------------------------------------------------------------------------------------

/// SQLSTATE 是不是「数据类」错误（工单 #77①）：22 类 data exception——文字里有库存不了的字符（22021，NUL）、数值超范围（22003）、
/// 文字超长（22001）、时间写法不对（22007）等。这类错误出在这条记录的内容上，同一条再试多少遍都一样。
///
/// 只认 22 类。23 类（约束冲突）不归这里：读过导入路径上的各张表，记录内容本身造不出约束冲突（编号去重在设备锁下先查过，
/// 其余唯一约束的写入都带 `ON CONFLICT DO NOTHING`），真遇上多半是并发或程序问题，重试能自己好或者要人来看，
/// 直接登记成「拒收」反而把问题盖住。环境类（08/53/57P/58/40、55P03，见 `worker::queue::is_environment`）更不归这里。
pub(crate) fn is_data_class_state(state: &str) -> bool {
    state.starts_with("22")
}

/// 数据类错误码给人看的说法（「摆渡导入」页的拒收原因用；库报错原文只进日志）。
fn data_class_text(state: &str) -> &'static str {
    match state {
        "22021" | "22P05" => "文字里有数据库存不了的字符（多半是不可见控制字符）",
        "22001" => "文字超过数据库允许的长度",
        "22003" => "数值超出数据库允许的范围",
        "22007" | "22008" => "日期或时间不是数据库认得的写法",
        _ => "内容不是数据库能保存的写法",
    }
}

/// 错误链里若有数据类库错误（[`is_data_class_state`]），返回按「拒收」登记用的原因（工单 #77① 第二层兜底）；不是返回 None。
/// 原因只写中文说明与错误码，够定位是哪类毛病；库报错原文由调用方写进日志，不贴给页面。
pub(crate) fn data_error_reject_reason(error: &anyhow::Error) -> Option<String> {
    let state = error.chain().find_map(|cause| cause.downcast_ref::<postgres::Error>()?.code().map(|state| state.code().to_string()))?;
    is_data_class_state(&state)
        .then(|| format!("数据库不接受这条记录的内容：{}（错误码 {state}），整条拒收；库报错原文见 main worker 日志", data_class_text(&state)))
}

/// 逐条结果行要写的包信息。
struct RowContext<'a> {
    pkg_id: &'a str,
    filename: &'a str,
}

/// 核对任务租约仍在本执行者手上，并对任务行加 `FOR SHARE` 锁到本事务结束：回收过期租约要等这条事务提交（见模块说明「重跑口径」）。
fn hold_lease(tx: &mut Transaction<'_>, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    let mine = tx.query_opt("SELECT 1 FROM task_queue WHERE id=$1 AND state='running' AND claimed_by=$2 FOR SHARE", &[&task.id, &executor.id])?;
    if mine.is_none() {
        return Err(LeaseLost { task_id: task.id, executor: executor.id.clone() }.into());
    }
    Ok(())
}

/// 写一行逐条结果。记录编号、种类、说明先去掉 NUL（工单 #77①）：被拒收的记录这三样可能原样来自包里（编号本身带 NUL、
/// 结构不合约定时解析报错里引了原文），这一行写不进库的话，拒收就登记不下来、整包又卡住。
fn insert_record_row(tx: &mut Transaction<'_>, row: &RowContext<'_>, uuid: &str, kind_name: &str, outcome: &Outcome) -> anyhow::Result<&'static str> {
    let (result, detail, out_of_order) = outcome_row(outcome);
    tx.execute(
        "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, detail, out_of_order, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[
            &row.pkg_id,
            &row.filename,
            &without_nul(uuid).as_ref(),
            &without_nul(kind_name).as_ref(),
            &result,
            &without_nul(&detail).as_ref(),
            &flag_bool(out_of_order),
            &now_text(),
        ],
    )?;
    Ok(result)
}

/// 导入一条记录，数据类库错误按「拒收」登记（工单 #77① 第二层兜底；口径见模块说明第 3 条）。
///
/// 事务边界：出错的那条所在的事务已经中止并回滚（暂存照片也已清掉），这里另开一个短事务，只写这条的逐条结果行并核对租约——
/// 不把整包包进大事务，也不拉长原来那条的写事务。登记了「拒收」的记录，任务重跑时沿用这一行（`prior_results`），不再试一遍。
/// 登记拒收的事务自己再出错（含租约已失效）照常往外报，任务按原有口径重试。不写逐条结果行的调用（`row` 为空）直接返回拒收结果。
fn import_in_tx(
    config: &MainConfig,
    client: &mut Client,
    record: &Record,
    mode: Mode,
    row: Option<&RowContext<'_>>,
    lease: Option<(&Task, &Executor)>,
    pickup: Option<&PickupCheck>,
) -> anyhow::Result<Outcome> {
    let error = match import_once(config, client, record, mode, row, lease, pickup) {
        Ok(outcome) => return Ok(outcome),
        Err(error) => error,
    };
    let Some(reason) = data_error_reject_reason(&error) else { return Err(error) };
    tracing::warn!("[导入] {} {} 因数据类库错误拒收（同包其他记录不受影响）：{error:#}", record.kind_name(), without_nul(record.uuid()));
    let outcome = Outcome::Rejected(reason);
    if let Some(row) = row {
        write_tx(client, "摆渡导入登记拒收", |tx| {
            insert_record_row(tx, row, record.uuid(), record.kind_name(), &outcome)?;
            if let Some((task, executor)) = lease {
                hold_lease(tx, task, executor)?;
            }
            Ok(())
        })?;
    }
    Ok(outcome)
}

/// 一条记录一个写事务：照片先落暂存 → 事务（锁设备、去重、落库、[逐条结果行]、[核对租约]、期后调整最后）→ 提交后照片归位。
fn import_once(
    config: &MainConfig,
    client: &mut Client,
    record: &Record,
    mode: Mode,
    row: Option<&RowContext<'_>>,
    lease: Option<(&Task, &Executor)>,
    pickup: Option<&PickupCheck>,
) -> anyhow::Result<Outcome> {
    // 无锁预查：已见过的先不落照片（锁下还会再判；万一要入账，事务体报 PhotosNotStaged，落好再来）。
    // 进门检查要拒收的（工单 #77①）同样不落照片、也不预查：它的编号可能就带 NUL，一查库就报错
    let skip_staging = control_char_reject_reason(record).is_some() || (mode.dedupe && has_photos(record) && record_already_seen(client, record.uuid())?);
    let mut staged = if skip_staging { Staged::default() } else { stage_record(config, record)? };
    loop {
        let attempt = write_tx(client, "摆渡导入一条记录", |tx| {
            let landed = land(tx, record, &staged, mode, pickup)?;
            if let Some(row) = row {
                insert_record_row(tx, row, record.uuid(), record.kind_name(), &landed.outcome)?;
            }
            if let Some((task, executor)) = lease {
                hold_lease(tx, task, executor)?;
            }
            if let Some(month) = &landed.month {
                // 封账后才到的记录：记期后调整、该月汇总包待出修订版（全厂共用行，放事务最后）
                record_month_change(tx, month.day, month.kind, &month.detail, ACTOR_IMPORT, &factory_now())?;
            }
            Ok(landed)
        });
        match attempt {
            Ok(landed) => {
                settle(config, &staged, &landed.used)?;
                return Ok(landed.outcome);
            }
            Err(error) if !staged.prepared && error.downcast_ref::<PhotosNotStaged>().is_some() => {
                staged = stage_record(config, record)?;
            }
            Err(error) => {
                discard_after_failure(config, &staged, &error);
                return Err(error);
            }
        }
    }
}

/// 导入一条记录：自成一个写事务，不写逐条结果行。`check_token` 为假时不按令牌拦截。
pub fn import_record(config: &MainConfig, client: &mut Client, record: &Record, check_token: bool) -> anyhow::Result<Outcome> {
    import_in_tx(config, client, record, Mode { dedupe: true, check_token }, None, None, None)
}

// ---------------------------------------------------------------------------------------------
// 收件与导入任务
// ---------------------------------------------------------------------------------------------

/// 把收件箱里已写完整的包登记成导入任务（已有未了结任务的不重复登记），返回新登记数。
/// 每个包一个短事务，`enqueue_unique` 按（种类, 文件名）取事务级咨询锁，几个执行者同时收件也不会登记重复。
///
/// 先一条只读查询挑出已有未了结任务的包，只为真正新到的包开写事务：积压、失败的包一直躺在收件箱里，不必每轮为它们各开一个事务。
/// 已导入完、只是删不掉的包（工单 #64，见 [`UNDELETABLE`]）不再登记，隔一会儿再试着清。
pub fn collect_inbox(config: &MainConfig, client: &mut Client) -> anyhow::Result<usize> {
    retry_undeletable(config);
    let ready = fresh_packages(&config.ferry_inbox);
    if ready.is_empty() {
        return Ok(0);
    }
    let known: HashSet<String> = client
        .query(
            "SELECT subject FROM task_queue WHERE kind=$1 AND state IN ('pending','running','failed') AND subject = ANY($2)",
            &[&TASK_IMPORT_PACKAGE, &ready],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut count = 0;
    for filename in ready.into_iter().filter(|name| !known.contains(name)) {
        let payload = serde_json::json!({ "filename": filename });
        if write_tx(client, "收件登记导入任务", |tx| enqueue_unique(tx, TASK_IMPORT_PACKAGE, &payload, PRIORITY_HIGH, &filename))?.is_some() {
            count += 1;
        }
    }
    Ok(count)
}

/// 处理完的包怎么离开收件箱。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leaving {
    /// 入账完：挪进归档目录
    Archive,
    /// 拒收：挪进隔离目录
    Reject,
    /// 心跳：删掉
    Delete,
}

/// 已处理完、却删不掉（多半是收件目录没给删除权限）的包：路径 →（怎么离开, 上次试的时刻）。
/// 不记下来的话，它一直躺在收件箱里，每 2 秒重新导入一遍：记录靠编号去重不会多，但心跳会反复刷新「刚收到心跳」，
/// 链路真断了也看不出来。进程重启后最多各重导一遍，心跳另按包编号去重。
static UNDELETABLE: Mutex<BTreeMap<PathBuf, (Leaving, Instant)>> = Mutex::new(BTreeMap::new());
/// 删不掉的包多久再试一次。
const UNDELETABLE_RETRY: Duration = Duration::from_secs(60);

fn undeletable() -> std::sync::MutexGuard<'static, BTreeMap<PathBuf, (Leaving, Instant)>> {
    UNDELETABLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 让处理完的包离开收件箱，成功（或本来就不在了）返回 true。
fn try_leave(config: &MainConfig, path: &Path, leaving: Leaving) -> bool {
    let Some(filename) = path.file_name().and_then(|name| name.to_str()) else { return false };
    match leaving {
        Leaving::Archive => archive_imported(config, path, filename),
        Leaving::Reject => {
            archive_package(path, &config.data_dir.join("ferry-rejected"), filename);
        }
        Leaving::Delete => {
            if let Err(error) = std::fs::remove_file(path) {
                tracing::warn!("[导入] 删除处理完的包 {filename} 失败：{error}");
            }
        }
    }
    !path.exists()
}

/// 包处理完、事务提交之后调：离不开收件箱的记下来。
fn leave_inbox(config: &MainConfig, path: &Path, leaving: Leaving) {
    if !try_leave(config, path, leaving) && path.starts_with(&config.ferry_inbox) {
        undeletable().insert(path.to_path_buf(), (leaving, Instant::now()));
    }
}

/// 隔一会儿再试着清一遍删不掉的包（权限改好后自己恢复，不用重启）。清的时候不占着登记锁，别的执行者照常登记。
fn retry_undeletable(config: &MainConfig) {
    let due: Vec<(PathBuf, Leaving)> = undeletable()
        .iter_mut()
        .filter(|(path, (_, tried))| path.starts_with(&config.ferry_inbox) && tried.elapsed() >= UNDELETABLE_RETRY)
        .map(|(path, entry)| {
            entry.1 = Instant::now();
            (path.clone(), entry.0)
        })
        .collect();
    for (path, leaving) in due {
        if !path.exists() || try_leave(config, &path, leaving) {
            undeletable().remove(&path);
        }
    }
}

/// 收件箱里还没处理过的包（不含处理完却删不掉的）。
fn fresh_packages(inbox: &Path) -> Vec<String> {
    let stuck = undeletable();
    list_ready_packages(inbox).into_iter().filter(|name| !stuck.contains_key(&inbox.join(name))).collect()
}

/// 收件箱里还有没处理过的包（封账版出包前的检查用）。
pub fn inbox_has_unimported(inbox: &Path) -> bool {
    !fresh_packages(inbox).is_empty()
}

/// 有处理完却删不掉的包时给人看的说明；没有返回 None。
pub fn undeletable_message(inbox: &Path) -> Option<String> {
    let count = undeletable().keys().filter(|path| path.starts_with(inbox)).count();
    (count > 0).then(|| {
        format!(
            "收件目录 {} 里有 {count} 个包已经处理完但删不掉，请给运行 main worker 的账号开这个目录的删除权限（目录写权限）",
            inbox.display()
        )
    })
}

/// 登记导入任务的时刻（同一个包第一次被看见的时刻，重试多少次都不变）。
fn enqueued_at(client: &mut Client, task: &Task) -> anyhow::Result<Option<FactoryTime>> {
    let text: Option<String> = client.query_opt("SELECT enqueued_at FROM task_queue WHERE id=$1", &[&task.id])?.map(|row| row.get(0));
    Ok(text.as_deref().and_then(parse_moment))
}

fn record_import(tx: &mut Transaction<'_>, filename: &str, pkg_id: Option<&str>, kind: Option<&str>, result: &str, detail: &str) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO ferry_imports(filename, pkg_id, kind, result, detail, imported_at) VALUES ($1,$2,$3,$4,$5,$6)",
        &[&filename, &pkg_id, &kind, &result, &detail, &now_text()],
    )?;
    Ok(())
}

/// 整包拒收：登记流水，并发一条通知。拒收的包里可能是一批已经点检了的记录，只写进流水没人会去翻。
/// 同一天同一种原因只通知一次：口令配错时每个包（连同每分钟的心跳）都会被拒，不能一包一条。
fn record_rejection(tx: &mut Transaction<'_>, filename: &str, pkg_id: Option<&str>, kind: Option<&str>, reason: &str) -> anyhow::Result<()> {
    record_import(tx, filename, pkg_id, kind, "拒收", reason)?;
    let (title, body, dedupe_key) = package_rejected_notice(filename, reason, factory_now().date_naive());
    notify(tx, NOTICE_PACKAGE_REJECTED, &title, &body, None, None, Some(&dedupe_key))
}

/// 摆渡流水里心跳行保留的天数（工单 #89 ②）。链路排查用得着的是近期的；其余流水（导入、拒收、重复）不删。
const HEARTBEAT_IMPORT_KEEP_DAYS: i64 = 90;
/// 一个事务最多删几行、一轮最多几个事务：积了几年的第一次清也不占住表，没清完下一轮接着来。
const HEARTBEAT_PURGE_BATCH: i64 = 2000;
const HEARTBEAT_PURGE_ROUNDS: usize = 20;

/// 清理摆渡流水里过期的心跳行：每分钟一条、一年约 52 万条，不清会一直涨。返回删除条数。
/// 又被投递过的心跳包留着不删——它的包多半还在收件箱里删不掉，删了流水下一次就认不出是重复的，会把「最近心跳」刷成现在。
pub fn purge_heartbeat_imports(client: &mut Client, now: &FactoryTime) -> anyhow::Result<u64> {
    let cutoff = ei_core::calendar::moment_text(&(*now - chrono::Duration::days(HEARTBEAT_IMPORT_KEEP_DAYS)));
    let mut removed = 0;
    for _ in 0..HEARTBEAT_PURGE_ROUNDS {
        let deleted = write_tx(client, "清理摆渡流水心跳行", |tx| {
            Ok(tx.execute(
                "DELETE FROM ferry_imports WHERE id IN (SELECT old.id FROM ferry_imports old \
                 WHERE old.result='心跳' AND old.imported_at < $1 \
                 AND NOT EXISTS (SELECT 1 FROM ferry_imports again WHERE again.pkg_id=old.pkg_id AND again.id<>old.id) \
                 ORDER BY old.imported_at LIMIT $2)",
                &[&cutoff, &HEARTBEAT_PURGE_BATCH],
            )?)
        })?;
        removed += deleted;
        if deleted < HEARTBEAT_PURGE_BATCH as u64 {
            break;
        }
    }
    Ok(removed)
}

/// 逐条结果（ferry_records.result）的固定取值。
fn result_key(text: &str) -> &'static str {
    match text {
        "入账" => "入账",
        "重复" => "重复",
        "拦截" => "拦截",
        _ => "拒收",
    }
}

/// 重跑时本任务此前已登记的逐条结果：编号 → 按登记顺序的结果（见模块说明「重跑口径」）。
/// 每次都查（走文件名索引）：环境故障重试与人工重试都不增加尝试次数，不能凭次数认「第一次」（工单 #64）。
fn prior_results(client: &mut Client, enqueued: Option<FactoryTime>, filename: &str) -> anyhow::Result<HashMap<String, Vec<&'static str>>> {
    let since = enqueued.map(|moment| moment - chrono::Duration::seconds(PRIOR_ROWS_MARGIN_SECONDS));
    let mut prior: HashMap<String, Vec<&'static str>> = HashMap::new();
    for row in client.query("SELECT COALESCE(submission_uuid,''), result, created_at FROM ferry_records WHERE filename=$1 ORDER BY id", &[&filename])? {
        let created: String = row.get(2);
        let in_scope = match (&since, parse_moment(&created)) {
            (Some(since), Some(created)) => created >= *since,
            _ => true,
        };
        if in_scope {
            prior.entry(row.get(0)).or_default().push(result_key(row.get(1)));
        }
    }
    Ok(prior)
}

/// 包的位置：平时在摆渡收件箱；恢复后重放的在重放暂存目录。
fn package_path(config: &MainConfig, task: &Task, filename: &str) -> PathBuf {
    if task.payload["source"].as_str() == Some(SOURCE_REPLAY) {
        config.data_dir.join(crate::restore::REPLAY_DIR).join(filename)
    } else {
        config.ferry_inbox.join(filename)
    }
}

/// 心跳处理出错时，库错误（含死锁等可重试的）照常往外报，只有内容不合约定才按拒收登记。
fn is_db_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.downcast_ref::<postgres::Error>().is_some())
}

/// 导入任务（导入车道的处理函数，签名同 `crate::worker::queue::Handler` 加配置）：读包、解密、解析在事务外；
/// 逐条一个短写事务；包级结果与任务完成最后一个短事务；归档在提交之后。口径见模块说明。
pub fn import_package(config: &MainConfig, client: &mut Client, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    if let Err(error) = recover_staged_photos(config, client) {
        tracing::warn!("[导入] 收拾暂存区失败，下一轮再试：{error:#}");
    }
    let filename = task.payload["filename"].as_str().unwrap_or_default().to_string();
    let path = package_path(config, task, &filename);
    let data = match read_package(&path) {
        Ok(data) => data,
        // 包已不在收件箱（上一轮已处理并归档）：没有可做的
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        // 包在、读不出来（没权限、磁盘出错）：按失败重试，不能当「没有这个包」悄悄了结（工单 #64）
        Err(error) => return Err(anyhow::Error::from(error).context(format!("读摆渡包 {filename}"))),
    };
    let enqueued = enqueued_at(client, task)?;
    // 包字节交给拆包函数接管、原地解密，解开后就放掉（工单 #72②）：不陪着解出来的内容一直占到整个包导完
    let (header, payload) = match data.and_then(|data| open_package_owned(&filename, data, &config.passphrase, &INBOUND_KINDS)) {
        Ok(opened) => opened,
        Err(rejected) => {
            run_in_write_tx(client, task, executor, "摆渡包拒收", |tx| record_rejection(tx, &filename, None, None, &rejected.0))?;
            leave_inbox(config, &path, Leaving::Reject);
            tracing::warn!("[导入] 拒收 {filename}：{}", rejected.0);
            return Ok(());
        }
    };
    if Kind::from_key(&header.kind) == Some(Kind::Heartbeat) {
        // 心跳不入点检账：记链路状态与水位线、收上传耗时样本、登记结果，一个短事务；处理完即删、不归档
        run_in_write_tx(client, task, executor, "摆渡心跳", |tx| {
            // 同一个心跳包只认一次（工单 #64）：删不掉、被人重投的旧心跳再记一遍，会把「最近心跳」刷成现在，断流就看不出来了
            let seen: bool = tx
                .query_one("SELECT EXISTS(SELECT 1 FROM ferry_imports WHERE pkg_id=$1 AND result='心跳')", &[&header.pkg_id])?
                .get(0);
            if seen {
                return record_import(tx, &filename, Some(&header.pkg_id), Some("heartbeat"), "重复", "这个心跳包已经处理过，不重复记账");
            }
            match crate::ferry_link::pg::record_heartbeat(tx, &payload) {
                Ok(text) => {
                    let text = crate::upload_metrics::pg::absorb_heartbeat(tx, &payload, text)?;
                    record_import(tx, &filename, Some(&header.pkg_id), Some("heartbeat"), "心跳", &text)
                }
                Err(error) if is_db_error(&error) => Err(error),
                Err(error) => record_rejection(tx, &filename, Some(&header.pkg_id), Some("heartbeat"), &format!("{error}")),
            }
        })?;
        leave_inbox(config, &path, Leaving::Delete);
        return Ok(());
    }
    let batch: BatchPayload = match serde_json::from_value(payload) {
        Ok(batch) => batch,
        Err(error) => {
            run_in_write_tx(client, task, executor, "摆渡包拒收", |tx| {
                record_rejection(tx, &filename, Some(&header.pkg_id), Some(&header.kind), &batch_rejected_detail(&error))
            })?;
            leave_inbox(config, &path, Leaving::Reject);
            return Ok(());
        }
    };
    // #56 取包时间对账的依据：每个包在事务外查一次。整库恢复后的重放包不对账（心跳流水已回到备份时刻）。
    // 取包时刻按第一次看见这个包算（工单 #64）：因磁盘满等重试了几小时的包，不能按重试时刻把里面的正常记录标成「旧时间晚到」
    let pickup = if task.payload["source"].as_str() == Some(SOURCE_REPLAY) {
        None
    } else {
        Some(crate::ferry_pickup::pg::pickup_check(client, &filename, enqueued.unwrap_or_else(factory_now))?)
    };
    let prior = prior_results(client, enqueued, &filename)?;
    let total = batch.records.len();
    let counts = import_batch(config, client, task, executor, &header, &filename, batch.records, pickup.as_ref(), &prior)?;
    let (package_result, detail) = package_tally(&counts, total);
    run_in_write_tx(client, task, executor, "摆渡包登记", |tx| {
        record_import(tx, &filename, Some(&header.pkg_id), Some(&header.kind), package_result, &detail)?;
        if let Some(rejected) = counts.get("拒收") {
            let (title, body, dedupe_key) = records_rejected_notice(&filename, *rejected, &header.pkg_id);
            notify(tx, NOTICE_PACKAGE_REJECTED, &title, &body, None, None, Some(&dedupe_key))?;
        }
        Ok(())
    })?;
    // 重放的包本来就在归档里，暂存区这份只是它的另一个名字（main_side::stage_for_replay）：删掉即可，归档那份连同原来的归档时刻都不动
    let replayed = task.payload["source"].as_str() == Some(SOURCE_REPLAY);
    leave_inbox(config, &path, if replayed { Leaving::Delete } else { Leaving::Archive });
    Ok(())
}

/// 逐条导入一个 batch 包，返回逐条结果计数（含重跑时沿用的此前结果）。`pickup` 为取包时间对账的依据（#56），包级只查一次。
///
/// 记录按值拿过来、导一条放一条（工单 #72②）：每条的原始 JSON 直接转成记录结构（里面的照片文字不再拷一份），
/// 这一条落库后连同它的照片一起放掉，内存随导入进度往下降，不是整包的 JSON 一直占到最后。
#[allow(clippy::too_many_arguments)] // 包级上下文各自独立，拆结构体只为凑参数个数反而难读
fn import_batch(
    config: &MainConfig,
    client: &mut Client,
    task: &Task,
    executor: &Executor,
    header: &Header,
    filename: &str,
    records: Vec<serde_json::Value>,
    pickup: Option<&PickupCheck>,
    prior: &HashMap<String, Vec<&'static str>>,
) -> anyhow::Result<HashMap<&'static str, usize>> {
    let row = RowContext { pkg_id: &header.pkg_id, filename };
    let mut counts: HashMap<&'static str, usize> = HashMap::new();
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for raw in records {
        // 结构不合约定时逐条结果行要用的编号与种类：原始 JSON 交给解析之后就没有了，先取出来（两个短字符串）
        let (raw_uuid, raw_kind) = raw_uuid_and_kind(&raw);
        let parsed = serde_json::from_value::<Record>(raw);
        // 编号按写进逐条结果行的样子（去掉 NUL，工单 #77①）来对「此前结果」，带 NUL 编号的记录重跑时才对得上自己那一行
        let uuid = match &parsed {
            Ok(record) => without_nul(record.uuid()).into_owned(),
            Err(_) => without_nul(&raw_uuid).into_owned(),
        };
        let occurrence = occurrences.entry(uuid.clone()).or_default();
        let earlier = prior.get(&uuid).and_then(|results| results.get(*occurrence)).copied();
        *occurrence += 1;
        let result = match (earlier, parsed) {
            (Some(result), _) => result, // 本任务上一轮已处理并登记过这一条
            (None, Ok(record)) => {
                let outcome = import_in_tx(config, client, &record, Mode { dedupe: true, check_token: true }, Some(&row), Some((task, executor)), pickup)?;
                outcome_row(&outcome).0
            }
            (None, Err(error)) => {
                let (uuid, kind_name) = (raw_uuid, raw_kind);
                let outcome = Outcome::Rejected(format!("记录结构不合约定：{error}"));
                write_tx(client, "摆渡导入一条记录", |tx| {
                    let result = insert_record_row(tx, &row, &uuid, &kind_name, &outcome)?;
                    hold_lease(tx, task, executor)?;
                    Ok(result)
                })?
            }
        };
        *counts.entry(result).or_default() += 1;
    }
    Ok(counts)
}

// ---------------------------------------------------------------------------------------------
// 拦截区放行 / 作废（网页调用）
// ---------------------------------------------------------------------------------------------

/// 拦截区放行：有权限的人核实后入正式账（不再按令牌拦）。返回入账说明。
/// 锁设备 → 条件更新拦截行（`state='pending'` 才改得动：两人同时放行只成一个，另一个得到「该记录已处理过」）→ 走同一套逐条落库写法；
/// 照片同样先暂存、提交后归位。
pub fn release_held(config: &MainConfig, client: &mut Client, held_id: i64, actor: &str, note: &str) -> anyhow::Result<String> {
    let row = client.query_one("SELECT record_json, state, device_id FROM held_records WHERE id=$1", &[&held_id])?;
    let (record_json, state, held_device): (String, String, i64) = (row.get(0), row.get(1), row.get(2));
    anyhow::ensure!(state == "pending", "{ALREADY_HANDLED}");
    let record: Record = serde_json::from_str(&record_json)?;
    let staged = stage_record(config, &record)?;
    let attempt = write_tx(client, "拦截记录放行", |tx| {
        let mut devices = vec![held_device];
        devices.extend(locate(tx, &record)?);
        lock_devices(tx, &devices)?;
        let released = update_one(
            tx,
            "UPDATE held_records SET state='released', handled_by=$1, handled_at=$2, handle_note=$3 WHERE id=$4 AND state='pending'",
            &[&actor, &now_text(), &note, &held_id],
        )?;
        anyhow::ensure!(released, "{ALREADY_HANDLED}");
        let landed = land(tx, &record, &staged, Mode { dedupe: false, check_token: false }, None)?;
        let summary = match &landed.outcome {
            Outcome::Imported(summary, _) => summary.clone(),
            Outcome::Rejected(reason) | Outcome::Held(reason) => anyhow::bail!("{}", release_failed(reason)),
            other => format!("{other:?}"),
        };
        audit(tx, actor, RELEASE_AUDIT_ACTION, &release_audit_detail(held_id, note, &summary))?;
        if let Some(month) = &landed.month {
            record_month_change(tx, month.day, month.kind, &month.detail, ACTOR_IMPORT, &factory_now())?;
        }
        Ok((summary, landed.used))
    });
    match attempt {
        Ok((summary, used)) => {
            settle(config, &staged, &used)?;
            Ok(summary)
        }
        Err(error) => {
            discard_after_failure(config, &staged, &error);
            // 工单 #77①：数据类库错误给页面一句看得懂的话，库报错原文进日志；拦截行随事务回滚，仍是待处理
            match data_error_reject_reason(&error) {
                Some(reason) => {
                    tracing::warn!("[导入] 拦截记录 {held_id} 放行时遇数据类库错误：{error:#}");
                    Err(anyhow::anyhow!("{}", release_failed(&reason)))
                }
                None => Err(error),
            }
        }
    }
}

/// 拦截区作废：不入账、留档。锁设备后条件更新（`state='pending'` 才改得动），与放行互斥、两人同时点只成一个。
pub fn void_held(tx: &mut Transaction<'_>, held_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    check_void_note(note)?;
    if let Some(row) = tx.query_opt("SELECT device_id FROM held_records WHERE id=$1", &[&held_id])? {
        lock_device(tx, row.get(0))?;
    }
    let changed = update_one(
        tx,
        "UPDATE held_records SET state='voided', handled_by=$1, handled_at=$2, handle_note=$3 WHERE id=$4 AND state='pending'",
        &[&actor, &now_text(), &note, &held_id],
    )?;
    anyhow::ensure!(changed, "{ALREADY_HANDLED}");
    audit(tx, actor, VOID_AUDIT_ACTION, &void_audit_detail(held_id, note))
}

#[cfg(test)]
pub(crate) mod tests;
