//! 摆渡包导入（主系统，内网）：外网数据进入内网的唯一入口。
//!
//! 在双端架构里的位置：采集端封包 → 模拟摆渡搬到收件箱（FERRY_INBOX）→ 主系统导入车道把包登记成导入任务 →
//! 本模块逐包校验、逐条导入、维护异常事件 → 为每张照片登记低优先级的照片处理任务（photos）。
//!
//! 口径（业务规格 推进方式、第 2/4/5/6 条；#4、#6、#8、#9、#10、#12 定版口径）：
//!   - 包格式与完整性检查（ei_core::ferry_package 四道检查）不过的整包拒收，移入隔离区，「摆渡导入记录」页可见原因；
//!   - batch 包逐条导入、逐条去重（#8 第 3 条强幂等）：按 submission_uuid，已入账（或已在拦截区）的只记「重复」；
//!     一条内容不合约定只拒收这一条，同包其他记录照常入账；逐条结果写进 ferry_records；
//!   - 包内字段一律当作不可信输入重新校验（设备档案与编号对得上、班次、日期、版本号、照片是不是图片）；
//!   - 作废令牌拦截（#6 两层生效口径的第①层、#8 第 2 条）：令牌在主系统作废即刻生效——作废时刻之后才在采集端收妥、
//!     却仍用旧令牌的记录（摆渡间隙里旧标签的提交）不入正式账，原样存进拦截区，由设备部门/本事业部设备员放行或作废；
//!   - 乱序晚到（#8 第 3 条）：本设备已入账了更晚收到的记录、这条才到，记「乱序晚到」，异常事件链自本班上班时刻起重算；
//!   - 同班多版本（第 5 条）：版本号更大的成为当前版；版本号相同以收到时间更晚的为当前版；更小的入库留痕标已取代；
//!   - 改单沿用本班首次提交的铭牌照（#4 第 9 条）；没重拍的故障照沿用上一版的（#4 第 2 条①）；
//!   - 本版把「异常」改回「正常」：重置本班复核结论、标红「异常改回正常」重新进待复核（#4 第 9 条）；
//!   - 数值超限按记录固化的模板版本重判（#10），不依赖采集端的判断；
//!   - 所有自动校验都是事后校验（第 2 条）：这里只「标红」，从不丢弃一条点检记录。
//!
//! 只在 PostgreSQL 版（`pg.rs`，生产只走它）补齐、本文件的 SQLite 版流程不再同步的两处（旧版待 #74 清理）：
//!   - 工单 #77①：文本字段带 NUL 的记录进门拒收、数据类库错误只拒收这一条（SQLite 存得下 NUL，旧版本来没有这个毛病）；
//!   - 工单 #77②：同班几个版本不按版本先后到达时，给先到的版本回补故障照沿用、「误填」、「异常改回正常」标红
//!     （旧版同样只回补铭牌照，有同样的缺口）。两版共用的判定在本文件：`control_char_reject_reason`、`compare_with_previous`。

use crate::MainConfig;
use crate::devices::{Device, find_token_record, get_device};
use crate::events::rebuild_item_events;
use crate::ledger::{SOURCE_COLLECTOR, SOURCE_SUPPLEMENT, overturn_verdict};
use crate::photos::{self, EVIDENCE_NEEDS_REVIEW, EVIDENCE_NOT_APPLICABLE, KIND_FAULT, KIND_PLATE, Stored};
use crate::store::{
    FLAG_ABNORMAL_TO_NORMAL, FLAG_BEFORE_EARLY_GUARD, FLAG_BEYOND_GUARD, FLAG_LATE_AFTER_CORRECTION, FLAG_UNREADABLE_PHOTO, NOTICE_HELD,
    NOTICE_LATE_AFTER_CORRECTION, NOTICE_SUPPLEMENT, NOTICE_TRIAL_RUN, add_flag, audit, notify, now_text,
};
use crate::templates_store::{ItemDef, current_items, frozen_version_for};
use ei_core::calendar::{FactoryTime, Shift, Timing, classify_timing, moment_text, parse_date, parse_moment, shift_times};
use ei_core::contract::{BatchPayload, ExceptionRecord, HoursRecord, PhotoBlob, Record, SubmissionRecord, SupplementRecord};
use ei_core::ferry_package::{INBOUND_KINDS, Kind, archive_package, list_ready_packages, open_package};
use ei_core::item_rules::{Status, judge_status, show_number};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// 导入任务种类。
pub const TASK_IMPORT_PACKAGE: &str = "import_package";
/// 导入任务来源：恢复后重放（包在数据目录的重放暂存目录里，而不是摆渡收件箱，#7 第 7 条，见 restore.rs）。
pub const SOURCE_REPLAY: &str = "replay";

/// 已导入的包移入归档目录，并把文件修改时间记为归档时刻（#7 第 7 条：恢复到备份点 T 后重放归档时刻不早于 T 的包；
/// 跨卷移动时文件会保留原修改时间，所以这里显式改写）。
fn archive_imported(config: &MainConfig, path: &std::path::Path, filename: &str) {
    let directory = config.data_dir.join(crate::restore::ARCHIVE_DIR);
    if archive_package(path, &directory, filename) {
        let stamped = std::fs::File::options().write(true).open(directory.join(filename)).and_then(|file| file.set_modified(std::time::SystemTime::now()));
        if let Err(error) = stamped {
            tracing::warn!("[导入] 记归档时刻失败 {filename}：{error}");
        }
    }
}
/// 每个异常项最多几张故障照（#12 第 6 条：1–3 张）。
pub const MAX_FAULT_PHOTOS: usize = 3;
/// 期后调整种类：封账后才到的免检申报、点检记录、异常补充上报（业务规格 第 7 条）。
const LATE_EXCEPTION: &str = "封账后到达的免检申报";
const LATE_SUBMISSION: &str = "封账后到达的点检记录";
const LATE_SUPPLEMENT: &str = "封账后到达的异常补充上报";
/// 导入写的留痕、通知、事件重算用的操作者。
const ACTOR_IMPORT: &str = "系统导入";
/// 补充上报逐项的判定依据。
const SUPPLEMENT_BASIS: &str = "补充上报：现场发现异常（非原终端，只能报异常）";
/// 记录编号格式不合时的拒收原因。
const BAD_UUID: &str = "记录编号格式不对";
/// 记录编号格式：字母数字与 _-，8–64 位（不合的整条拒收，防止异常编号进库）。
fn valid_uuid(text: &str) -> bool {
    (8..=64).contains(&text.len()) && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// PostgreSQL 的文本列存不了的字符：NUL（U+0000，字节 0x00）。SQLite 能存、JSON 能传，到了 PostgreSQL 报 22021。
const NUL: char = '\u{0}';

/// 去掉文本里的 NUL：写逐条结果行（记录编号、种类、说明）前用，保证「拒收」这一行本身一定写得进库（工单 #77①）。
pub(crate) fn without_nul(text: &str) -> std::borrow::Cow<'_, str> {
    if text.contains(NUL) { std::borrow::Cow::Owned(text.replace(NUL, "")) } else { std::borrow::Cow::Borrowed(text) }
}

/// 进门检查（工单 #77① 第一层；业务规格 推进方式「包内字段一律当作不可信输入」）：记录里任何一个文本字段含 NUL 的，整条拒收，
/// 返回给人看的拒收原因（指明是哪个字段）；没有返回 None。
///
/// 为什么要拦：采集端取表单文字只去首尾空白，任何拿到二维码的人都能交上来一条带 NUL 的记录；这个字符 PostgreSQL 存不了，
/// 不先拦下的话要等库报错（见 `pg::data_error_reject_reason`，第二层兜底）。只拦 NUL：换行、制表符等别的控制字符库存得下，
/// 备注里的换行是正常内容，不在这里拒。照片数据（base64）不进文本列，不查。
/// 字段清单要与 `ei_core::contract` 里各种记录的文本字段保持一致：新加文本字段时这里要跟着加，
/// `tests_t77` 里有一条用例把样例记录的每个文本字段轮流塞 NUL，漏了会挂。
pub(crate) fn control_char_reject_reason(record: &Record) -> Option<String> {
    /// 逐项字段的说法：「某项」的备注。项名本身可能就带 NUL，写进原因前去掉。
    fn of_item(item_name: &str, field: &str) -> String {
        format!("「{}」的{field}", without_nul(&clip(item_name, 100)))
    }
    let hit = |text: &str| text.contains(NUL);
    let field: Option<String> = if hit(record.uuid()) {
        Some("记录编号".to_string())
    } else {
        match record {
            Record::Submission { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("签名", &data.signer),
                ("收到时间", &data.received_at),
                ("表单打开时刻", &data.form_opened_at),
                ("修改原因", &data.edit_reason),
                ("实际发现时间", &data.discovered_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string())
            .or_else(|| {
                data.results.iter().find_map(|result| {
                    [("名称", &result.item_name), ("正常/异常", &result.status), ("实测值", &result.value), ("备注", &result.note)]
                        .into_iter()
                        .find(|(_, text)| hit(text))
                        .map(|(field, _)| of_item(&result.item_name, field))
                })
            }),
            Record::Exception { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("免检原因", &data.reason),
                ("申报人", &data.declarer),
                ("申报时间", &data.declared_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string()),
            Record::Supplement { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("上报人", &data.signer),
                ("收到时间", &data.received_at),
                ("实际发现时间", &data.discovered_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string())
            .or_else(|| {
                data.items.iter().find_map(|entry| {
                    [("名称", &entry.item_name), ("异常说明", &entry.note)]
                        .into_iter()
                        .find(|(_, text)| hit(text))
                        .map(|(field, _)| of_item(&entry.item_name, field))
                })
            }),
            Record::Hours { data, .. } => [
                ("设备编号", &data.device_code),
                ("二维码令牌", &data.qr_token),
                ("归属日期", &data.biz_date),
                ("班次", &data.shift_key),
                ("填写人", &data.signer),
                ("收到时间", &data.received_at),
            ]
            .into_iter()
            .find(|(_, text)| hit(text))
            .map(|(field, _)| field.to_string()),
        }
    };
    field.map(|field| format!("{field}里含不可见控制字符（NUL，0x00），数据库存不了，这条记录整条拒收"))
}

/// 一条记录导入不成的原因。
#[derive(Debug)]
pub enum RecordError {
    /// 内容不合约定：只拒收这一条
    Invalid(String),
    /// 作废令牌：进拦截区
    Held(String, Device),
    /// 库错误等暂时性故障：整包回滚重试
    Fatal(anyhow::Error),
}

impl From<rusqlite::Error> for RecordError {
    fn from(error: rusqlite::Error) -> Self {
        RecordError::Fatal(error.into())
    }
}

impl From<anyhow::Error> for RecordError {
    fn from(error: anyhow::Error) -> Self {
        RecordError::Fatal(error)
    }
}

fn invalid<T>(reason: impl Into<String>) -> Result<T, RecordError> {
    Err(RecordError::Invalid(reason.into()))
}

/// 一条记录的导入结果。
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// 入账（说明, 是否乱序晚到）
    Imported(String, bool),
    /// 重复（已入账或已在拦截区）
    Duplicate,
    /// 进拦截区（原因）
    Held(String),
    /// 拒收（原因）
    Rejected(String),
}

/// 把收件箱里已写完整的包登记成导入任务（已有未了结任务的不重复登记），返回新登记数。
pub fn collect_inbox(config: &MainConfig, connection: &Connection) -> anyhow::Result<usize> {
    let mut count = 0;
    for filename in list_ready_packages(&config.ferry_inbox) {
        if ei_core::task_queue::has_open_task(connection, TASK_IMPORT_PACKAGE, &filename)? {
            continue;
        }
        ei_core::task_queue::enqueue(
            connection,
            TASK_IMPORT_PACKAGE,
            &serde_json::json!({ "filename": filename }),
            ei_core::task_queue::PRIORITY_HIGH,
            &filename,
        )?;
        count += 1;
    }
    Ok(count)
}

fn record_import(connection: &Connection, filename: &str, pkg_id: Option<&str>, kind: Option<&str>, result: &str, detail: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO ferry_imports(filename, pkg_id, kind, result, detail, imported_at) VALUES (?,?,?,?,?,?)",
        params![filename, pkg_id, kind, result, detail, now_text()],
    )?;
    Ok(())
}

/// 导入任务：校验 → 逐条导入（一个写事务）→ 归档包。返回包级结果说明。
pub fn import_package(config: &MainConfig, connection: &mut Connection, task: &ei_core::task_queue::Task) -> anyhow::Result<()> {
    let filename = task.payload["filename"].as_str().unwrap_or_default().to_string();
    // 平时从摆渡收件箱取包；恢复后重放的包在重放暂存目录里（同一套校验与逐条去重，见 restore.rs）
    let path = if task.payload["source"].as_str() == Some(SOURCE_REPLAY) {
        config.data_dir.join(crate::restore::REPLAY_DIR).join(&filename)
    } else {
        config.ferry_inbox.join(&filename)
    };
    let Ok(data) = std::fs::read(&path) else {
        return Ok(()); // 包已不在收件箱（上一轮已处理并归档）：没有可做的
    };
    let (header, payload) = match open_package(&filename, &data, &config.passphrase, &INBOUND_KINDS) {
        Ok(opened) => opened,
        Err(rejected) => {
            ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
                record_import(tx, &filename, None, None, "拒收", &rejected.0)?;
                Ok(())
            })?;
            archive_package(&path, &config.data_dir.join("ferry-rejected"), &filename);
            tracing::warn!("[导入] 拒收 {filename}：{}", rejected.0);
            return Ok(());
        }
    };
    if Kind::from_key(&header.kind) == Some(Kind::Heartbeat) {
        // 心跳不入点检账：记链路状态与水位线（#8 第 4 条），处理完即删、不归档
        let result = ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
            match crate::ferry_link::record_heartbeat(tx, &payload) {
                Ok(text) => {
                    // #20 上传耗时可测化：心跳里捎带的上传耗时样本按白名单收进 upload_metrics（没有这个键的老心跳照常）
                    let text = crate::upload_metrics::absorb_heartbeat(tx, &payload, text)?;
                    record_import(tx, &filename, Some(&header.pkg_id), Some("heartbeat"), "心跳", &text)?
                }
                Err(error) => record_import(tx, &filename, Some(&header.pkg_id), Some("heartbeat"), "拒收", &format!("{error}"))?,
            }
            Ok(())
        });
        result?;
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    let batch: BatchPayload = match serde_json::from_value(payload) {
        Ok(batch) => batch,
        Err(error) => {
            ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
                record_import(tx, &filename, Some(&header.pkg_id), Some(&header.kind), "拒收", &batch_rejected_detail(&error))?;
                Ok(())
            })?;
            archive_package(&path, &config.data_dir.join("ferry-rejected"), &filename);
            return Ok(());
        }
    };
    let mut written: Vec<Stored> = Vec::new();
    let result = ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
        let mut counts: HashMap<&'static str, usize> = HashMap::new();
        for raw in &batch.records {
            let (uuid, kind_name, outcome) = match serde_json::from_value::<Record>(raw.clone()) {
                Err(error) => {
                    let (uuid, kind_name) = raw_uuid_and_kind(raw);
                    (uuid, kind_name, Outcome::Rejected(format!("记录结构不合约定：{error}")))
                }
                Ok(record) => {
                    let uuid = record.uuid().to_string();
                    let kind_name = record.kind_name().to_string();
                    let outcome = import_record_savepoint(config, tx, &record, &mut written, true)?;
                    (uuid, kind_name, outcome)
                }
            };
            let (result, detail, out_of_order) = outcome_row(&outcome);
            *counts.entry(result).or_default() += 1;
            tx.execute(
                "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, detail, out_of_order, created_at) VALUES (?,?,?,?,?,?,?,?)",
                params![header.pkg_id, filename, uuid, kind_name, result, detail, out_of_order, now_text()],
            )?;
        }
        let (package_result, detail) = package_tally(&counts, batch.records.len());
        record_import(tx, &filename, Some(&header.pkg_id), Some(&header.kind), package_result, &detail)?;
        Ok(())
    });
    if let Err(error) = result {
        // 整包回滚：本次写出的照片删掉，包留在收件箱，任务退避重试（库一时被锁等暂时性故障）
        for stored in &written {
            photos::discard_original(config, stored);
        }
        return Err(error);
    }
    archive_imported(config, &path, &filename);
    Ok(())
}

/// 逐条结果行（ferry_records）的结果、说明与是否乱序晚到。
fn outcome_row(outcome: &Outcome) -> (&'static str, String, bool) {
    match outcome {
        Outcome::Imported(summary, late) => ("入账", summary.clone(), *late),
        Outcome::Duplicate => ("重复", "已入账（或已在拦截区），不重复入账".to_string(), false),
        Outcome::Held(reason) => ("拦截", reason.clone(), false),
        Outcome::Rejected(reason) => ("拒收", reason.clone(), false),
    }
}

/// 包级结果与说明：由逐条结果计数（键为 [`outcome_row`] 的结果）与包内记录总数得出。
fn package_tally(counts: &HashMap<&'static str, usize>, total: usize) -> (&'static str, String) {
    let count = |key: &str| counts.get(key).copied().unwrap_or(0);
    let package_result = if total > 0 && count("重复") == total {
        "重复"
    } else if total > 0 && count("拒收") == total {
        "拒收"
    } else if count("拒收") > 0 || count("拦截") > 0 {
        "部分导入"
    } else {
        "导入"
    };
    (package_result, format!("共 {total} 条：入账 {}、重复 {}、拦截 {}、拒收 {}", count("入账"), count("重复"), count("拦截"), count("拒收")))
}

/// 记录结构不合约定时逐条结果行用的编号与种类（尽量从原始 JSON 里取）。
fn raw_uuid_and_kind(raw: &serde_json::Value) -> (String, String) {
    (raw.get("submission_uuid").and_then(|v| v.as_str()).unwrap_or("").to_string(), raw.get("kind").and_then(|v| v.as_str()).unwrap_or("").to_string())
}

/// 在保存点里导入一条记录：一条失败只回滚这一条（删掉它写出的照片），同包其他照常。
pub fn import_record_savepoint(
    config: &MainConfig,
    connection: &Connection,
    record: &Record,
    written: &mut Vec<Stored>,
    check_token: bool,
) -> anyhow::Result<Outcome> {
    if record_already_seen(connection, record.uuid())? {
        return Ok(Outcome::Duplicate);
    }
    if !valid_uuid(record.uuid()) {
        return Ok(Outcome::Rejected(BAD_UUID.into()));
    }
    connection.execute_batch("SAVEPOINT record_import")?;
    let mut mine: Vec<Stored> = Vec::new();
    let result = import_record(config, connection, record, &mut mine, check_token);
    match result {
        Ok(outcome) => {
            connection.execute_batch("RELEASE record_import")?;
            written.extend(mine);
            Ok(outcome)
        }
        Err(error) => {
            connection.execute_batch("ROLLBACK TO record_import; RELEASE record_import")?;
            for stored in &mine {
                photos::discard_original(config, stored);
            }
            match error {
                RecordError::Invalid(reason) => Ok(Outcome::Rejected(reason)),
                RecordError::Held(reason, device) => {
                    hold_record(connection, record, &device, &reason)?;
                    Ok(Outcome::Held(reason))
                }
                RecordError::Fatal(error) => Err(error),
            }
        }
    }
}

/// 记录编号是否已见过（已入账或已在拦截区）。
pub fn record_already_seen(connection: &Connection, uuid: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM submissions WHERE submission_uuid=?1) OR EXISTS(SELECT 1 FROM shift_exceptions WHERE submission_uuid=?1) \
         OR EXISTS(SELECT 1 FROM held_records WHERE submission_uuid=?1)",
        [uuid],
        |row| row.get(0),
    )
}

fn import_record(config: &MainConfig, connection: &Connection, record: &Record, written: &mut Vec<Stored>, check_token: bool) -> Result<Outcome, RecordError> {
    match record {
        Record::Submission { submission_uuid, data } => {
            import_submission(config, connection, submission_uuid, data, written, check_token).map(|(s, late)| Outcome::Imported(s, late))
        }
        Record::Exception { submission_uuid, data } => import_exception(connection, submission_uuid, data, check_token).map(|s| Outcome::Imported(s, false)),
        // #68 只在 PostgreSQL 版做；这份参照实现不发每班工作时间，采集端不会开放补填，真收到就是包不对
        Record::Hours { .. } => invalid("本版主系统不收补填工时"),
        Record::Supplement { submission_uuid, data } => {
            import_supplement(config, connection, submission_uuid, data, written, check_token).map(|s| Outcome::Imported(s, false))
        }
    }
}

/// 拦截区：原样保存记录（含照片），通知设备部门与所属事业部设备员（#8 第 2 条）。
fn hold_record(connection: &Connection, record: &Record, device: &Device, reason: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT OR IGNORE INTO held_records(submission_uuid, record_kind, device_id, division, reason, record_json, held_at) VALUES (?,?,?,?,?,?,?)",
        params![record.uuid(), record.kind_name(), device.id, device.division, reason, serde_json::to_string(record).unwrap_or_default(), now_text()],
    )?;
    let (title, body, key) = hold_notice(record, device, reason);
    notify(connection, NOTICE_HELD, &title, &body, Some(device.id), Some(&device.division), Some(&key))?;
    Ok(())
}

/// 包内容（batch payload）不合约定时的包级说明。
fn batch_rejected_detail(error: &serde_json::Error) -> String {
    format!("包内容不合约定：{error}")
}

/// 拦截通知的标题、正文与去重键。
fn hold_notice(record: &Record, device: &Device, reason: &str) -> (String, String, String) {
    (
        format!("{} 有用作废标签提交的{}被拦截", device.code, record.kind_name()),
        format!("{reason}。记录未入正式账，已存入拦截待处理区，请核实后放行（入账）或作废（不入账、留档）。"),
        format!("拦截:{}", record.uuid()),
    )
}

/// 认出记录属于哪一份设备档案（#11 第 5 条：编号可被报废后的新设备复用，按编号认会串账）。认法从准到宽：
///   ① 带 device_id（采集端随配置包拿到、提交时回带）：按它取档案，且编号必须对得上，对不上整条拒收；
///   ② 没带 device_id（0）但带令牌：令牌从不复用，按令牌留痕找到发给哪份档案，编号对得上就是它；
///   ③ 都认不出：按编号取在用档案；该编号只剩报废档案时取最新的那份；名单里没有这个编号整条拒收。
/// 令牌对不上的记录随后仍由 check_qr_token 拦进待处理区，不会因为这里按编号兜底而直接入账（与 Python _find_device 同口径）。
fn find_device(connection: &Connection, code: &str, device_id: i64, token: &str) -> Result<Device, RecordError> {
    if device_id > 0 {
        return match get_device(connection, device_id)? {
            Some(device) if device.code == code => Ok(device),
            _ => Err(device_mismatch(code, device_id)),
        };
    }
    if !token.is_empty() {
        if let Some(record) = find_token_record(connection, token)? {
            if let Some(device) = get_device(connection, record.device_id)?.filter(|d| d.code == code) {
                return Ok(device);
            }
        }
    }
    if let Some(device) = crate::devices::find_active_by_code(connection, code)? {
        return Ok(device);
    }
    let latest: Option<i64> = connection.query_row("SELECT id FROM devices WHERE code=? ORDER BY id DESC LIMIT 1", [code], |row| row.get(0)).optional()?;
    match latest {
        Some(id) => get_device(connection, id)?.ok_or_else(|| not_listed(code)),
        None => Err(not_listed(code)),
    }
}

/// 带 device_id 但与档案编号对不上：整条拒收。
fn device_mismatch(code: &str, device_id: i64) -> RecordError {
    RecordError::Invalid(format!("设备 {code}（device_id={device_id}）与主系统设备档案对不上"))
}

/// 名单里没有这个编号：整条拒收。
fn not_listed(code: &str) -> RecordError {
    RecordError::Invalid(format!("设备 {code} 不在主系统设备名单里"))
}

/// 主系统侧即刻拦截已作废令牌（#6 第 1 条两层生效口径的第①层）。
/// 放行：令牌就是设备现行令牌；或是本设备的旧令牌、但采集端收妥时刻早于作废时刻（作废前的合法提交）。
/// 拦截：作废之后才收妥的旧令牌提交、别的设备的令牌、从没发出过的令牌。
fn check_qr_token(connection: &Connection, device: &Device, token: &str, submitted_at: &FactoryTime) -> Result<(), RecordError> {
    if token_is_current(device, token) {
        return Ok(());
    }
    token_verdict(device, find_token_record(connection, token)?, submitted_at)
}

/// 令牌就是设备现行令牌（且设备未停用）：不用查留痕直接放行。
fn token_is_current(device: &Device, token: &str) -> bool {
    token == device.qr_token && device.retired_at.is_none()
}

/// 按令牌留痕判放行还是拦截（[`check_qr_token`] 查库之后的纯判断）。
fn token_verdict(device: &Device, record: Option<crate::devices::TokenRecord>, submitted_at: &FactoryTime) -> Result<(), RecordError> {
    let Some(record) = record.filter(|r| r.device_id == device.id) else {
        return Err(RecordError::Held(format!("所用二维码令牌不属于设备 {}（未知或别的设备的令牌）", device.code), device.clone()));
    };
    let Some(revoked_at) = record.revoked_at.as_deref().and_then(parse_moment) else { return Ok(()) };
    if *submitted_at < revoked_at {
        return Ok(());
    }
    let what = if record.revoke_kind.as_deref() == Some("retired") { "随设备停用作废" } else { "已作废重发" };
    Err(RecordError::Held(
        format!(
            "所用二维码标签（令牌 {}…）{what}于 {}，该记录 {} 才在采集端收妥（摆渡间隙里的旧标签提交）",
            record.token_hint,
            revoked_at.format("%m-%d %H:%M"),
            submitted_at.format("%m-%d %H:%M")
        ),
        device.clone(),
    ))
}

fn parse_time(text: &str, field: &str) -> Result<FactoryTime, RecordError> {
    parse_moment(text).ok_or_else(|| RecordError::Invalid(format!("{field} {text:?} 不是合法时间")))
}

fn parse_shift(biz_date: &str, shift_key: &str) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let day = parse_date(biz_date).ok_or_else(|| RecordError::Invalid(format!("归属日期 {biz_date:?} 不合法")))?;
    let shift = Shift::from_key(shift_key).ok_or_else(|| RecordError::Invalid(format!("班次 {shift_key:?} 不合法")))?;
    Ok((day, shift))
}

fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// 免检申报（业务规格 第 8 条②：按设备×班次申报）。归属按申报当时固化（#4 第 8 条）。
fn import_exception(connection: &Connection, uuid: &str, data: &ExceptionRecord, check_token: bool) -> Result<String, RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    let device = find_device(connection, &data.device_code, data.device_id, &data.qr_token)?;
    let declared_at = parse_time(&data.declared_at, "申报时间")?;
    if check_token {
        check_qr_token(connection, &device, &data.qr_token, &declared_at)?;
    }
    check_exception_reason(data)?;
    let reason = clip(&data.reason, 200);
    let declarer = clip(&data.declarer, 50);
    let biz_date = day.to_string();
    connection.execute(
        "INSERT OR IGNORE INTO shift_exceptions(submission_uuid, device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) \
         VALUES (?,?,?,?,?,?,?,?,?,?)",
        params![
            uuid,
            device.id,
            biz_date,
            shift.key(),
            reason,
            declarer,
            moment_text(&declared_at),
            crate::ledger::EXCEPTION_SOURCE_COLLECTOR,
            device.division,
            device.team
        ],
    )?;
    // #27①（业务规格 第 8 条）：采集端免检申报晚于漏检冻结到达时改判已冻结的漏检结论
    overturn_verdict(
        connection,
        device.id,
        &biz_date,
        shift,
        "免检（已申报）",
        &format!("采集端免检申报晚到（{declarer}：{reason}）"),
        ACTOR_IMPORT,
    )?;
    let summary = exception_summary(&device, day, shift);
    // 封账后才到的免检申报：记期后调整、该月汇总包待出修订版（业务规格 第 7 条；与 Python ferry_import 同一调用点）
    crate::monthly_package::record_month_change(connection, day, LATE_EXCEPTION, &summary, ACTOR_IMPORT, &ei_core::calendar::factory_now())?;
    Ok(summary)
}

fn check_exception_reason(data: &ExceptionRecord) -> Result<(), RecordError> {
    if data.reason.trim().is_empty() {
        return invalid("免检申报缺少原因");
    }
    Ok(())
}

/// 补填工时的入参校验：两项至少填一项，各在 0–24 小时之间；要有填写人。
fn check_hours(data: &HoursRecord) -> Result<(), RecordError> {
    let valid = |v: Option<f64>| v.is_none_or(|v| (0.0..=ei_core::work_hours::HOURS_MAX).contains(&v));
    if data.run_hours.is_none() && data.repair_hours.is_none() {
        return invalid("补填工时两项都是空的");
    }
    if !valid(data.run_hours) || !valid(data.repair_hours) {
        return invalid("补填的工时不在 0–24 小时之间");
    }
    if data.signer.trim().is_empty() {
        return invalid("补填工时缺少填写人");
    }
    Ok(())
}

fn exception_summary(device: &Device, day: chrono::NaiveDate, shift: Shift) -> String {
    format!("{} {day} {} 免检申报", device.code, shift.name())
}

/// 还原包里的一张照片并按文件头认格式（工单 #55 第 3 条）。返回要归档的原图字节；
/// 还原不出来、或按文件头认不出任何图片格式的，**不归档原件**，返回写进「照片无法识别」标红说明的一句话（认不出格式的带文件哈希与大小，
/// 留作事后核对）。记录照常入库、不拒整条（需求§2：所有自动校验都是事后校验）。
/// HEIC/HEIF 认得出容器，照常归档、按 #8 第 5 条「格式待人工核查」处理，原件只走收紧的原图下载入口。
fn decode_photo(blob: &PhotoBlob) -> Result<Vec<u8>, String> {
    let Some(bytes) = blob.bytes().filter(|b| !b.is_empty()) else { return Err("照片数据无法还原".into()) };
    if ei_core::photo::detect_extension(&bytes).is_none() {
        return Err(unrecognized_photo_note(&bytes));
    }
    Ok(bytes)
}

/// 认不出格式的照片数据：不存原件，只把文件哈希与大小写进标红说明（工单 #55 第 3 条）。
fn unrecognized_photo_note(bytes: &[u8]) -> String {
    format!("按文件头认不出图片格式，未保存原件；文件哈希 {}，大小 {} 字节", ei_core::photo::sha256_hex(bytes), bytes.len())
}

fn store(config: &MainConfig, bytes: &[u8], received: &FactoryTime, written: &mut Vec<Stored>) -> Result<(String, usize), RecordError> {
    let stored = photos::archive_original(config, bytes, received.date_naive()).map_err(|e| RecordError::Fatal(e.into()))?;
    let name = stored.name.clone();
    written.push(stored);
    Ok((name, written.len() - 1))
}

/// 点检项定义查找：先按固化版本的快照，快照里没有的再按设备现绑模板的现行版本找。
struct ItemLookup {
    by_id: HashMap<i64, ItemDef>,
    by_name: HashMap<String, ItemDef>,
}

impl ItemLookup {
    fn new(connection: &Connection, device: &Device, version_items: &[ItemDef]) -> anyhow::Result<ItemLookup> {
        let current = match device.template_id {
            Some(template_id) => current_items(connection, template_id)?.unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(ItemLookup::from_items(current, version_items))
    }

    /// 由设备现绑模板的现行项与固化版本的项建查找表（[`ItemLookup::new`] 查库之后的纯组装）。
    fn from_items(current: Vec<ItemDef>, version_items: &[ItemDef]) -> ItemLookup {
        let mut by_id = HashMap::new();
        for item in current {
            by_id.insert(item.id, item);
        }
        for item in version_items {
            by_id.insert(item.id, item.clone());
        }
        let mut by_name: HashMap<String, ItemDef> = by_id.values().map(|i| (i.name.clone(), i.clone())).collect();
        for item in version_items {
            by_name.insert(item.name.clone(), item.clone());
        }
        ItemLookup { by_id, by_name }
    }

    fn find(&self, id: i64, name: &str) -> Option<&ItemDef> {
        self.by_id.get(&id).or_else(|| self.by_name.get(name))
    }
}

/// 固化列：填法、标准、阈值与开闭、单位、判定依据（#10 第 2 条）。
fn frozen_columns(item: Option<&ItemDef>) -> (Option<String>, Option<String>, Option<f64>, Option<f64>, Option<bool>, Option<bool>, Option<String>) {
    match item {
        None => (None, None, None, None, None, None, None),
        Some(item) => {
            let range = item.range.as_ref();
            (
                Some(item.fill_kind.key().to_string()),
                Some(item.standard.clone()),
                range.and_then(|r| r.low),
                range.and_then(|r| r.high),
                range.map(|r| r.low_inclusive),
                range.map(|r| r.high_inclusive),
                range.map(|r| r.unit.clone()),
            )
        }
    }
}

/// 导入一次点检提交（一个版本）。返回（说明, 是否乱序晚到）。
fn import_submission(
    config: &MainConfig,
    connection: &Connection,
    uuid: &str,
    data: &SubmissionRecord,
    written: &mut Vec<Stored>,
    check_token: bool,
) -> Result<(String, bool), RecordError> {
    let (day, shift) = submission_header(data)?;
    let device = find_device(connection, &data.device_code, data.device_id, &data.qr_token)?;
    let received_at = parse_time(&data.received_at, "收到时间")?;
    if check_token {
        check_qr_token(connection, &device, &data.qr_token, &received_at)?; // 先于照片落盘：被拦下的记录不在正式区留任何东西
    }
    let times = shift_times(day, shift);
    let discovered_at = clamp_discovered(&data.discovered_at, &times, &received_at)?;
    let form_opened_at = if data.form_opened_at.trim().is_empty() { None } else { Some(parse_time(&data.form_opened_at, "表单打开时刻")?) };
    let timing = classify_timing(day, shift, &received_at);
    let received_text = moment_text(&received_at);
    let biz_date = day.to_string();
    // 乱序晚到（#8 第 3 条）：本设备已经入账了比这条更晚在采集端收到的记录，这条才到
    let out_of_order: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM submissions WHERE device_id=? AND source=? AND received_at>?)",
        params![device.id, SOURCE_COLLECTOR, received_text],
        |row| row.get(0),
    )?;
    // 同班多版本（业务规格 第 5 条、#27③）：若本班已有后台更正/期后修订单，晚到采集端版本不得取代更正版
    let has_correction: Option<i64> = connection
        .query_row(
            "SELECT version FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state!='supplement' AND source!=? \
             ORDER BY id DESC LIMIT 1",
            params![device.id, biz_date, shift.key(), SOURCE_COLLECTOR],
            |row| row.get(0),
        )
        .optional()?;
    let newest: Option<(i64, String)> = connection
        .query_row(
            "SELECT version, received_at FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state!='supplement' \
             ORDER BY version DESC, received_at DESC LIMIT 1",
            params![device.id, biz_date, shift.key()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let becomes_current = has_correction.is_none() && becomes_current(newest.as_ref(), data.version, &received_text);
    let previous_current: Option<i64> = if becomes_current {
        connection
            .query_row(
                "SELECT id FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
                params![device.id, biz_date, shift.key()],
                |row| row.get(0),
            )
            .optional()?
    } else {
        None
    };
    if becomes_current {
        connection.execute(
            "UPDATE submissions SET record_state='superseded' WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
            params![device.id, biz_date, shift.key()],
        )?;
    }
    // 铭牌照：本版没重拍就沿用本班【首次提交】的照片、指纹与证据等级（#4 第 9 条：改单不强制重拍）
    let mut plate_unreadable: Option<String> = None;
    let mut plate_index = None;
    match &data.plate_photo {
        Some(blob) => match decode_photo(blob) {
            Ok(bytes) => plate_index = Some(store(config, &bytes, &received_at, written)?.1),
            Err(note) => plate_unreadable = Some(note),
        },
        None => {}
    }
    #[allow(clippy::type_complexity)]
    let inherited: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>)> = if data.plate_photo.is_none() {
        connection
            .query_row(
                "SELECT plate_file, plate_sha256, plate_average_hash, plate_exif_at, evidence_level FROM submissions \
                 WHERE device_id=? AND biz_date=? AND shift_key=? AND plate_file IS NOT NULL AND record_state!='supplement' ORDER BY version, id LIMIT 1",
                params![device.id, biz_date, shift.key()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
            )
            .optional()?
    } else {
        None
    };
    // #10 第 2 条：固化本条记录所用的模板版本，逐项按该版本的阈值判定
    let frozen = frozen_version_for(connection, device.template_id, data.template_id, data.template_version, &received_at)?;
    let (template_id, template_version, version_items) = match frozen {
        Some((t, v, items)) => (Some(t), Some(v), items),
        None => (None, None, Vec::new()),
    };
    let plate_file = plate_index.map(|i| written[i].name.clone()).or_else(|| inherited.as_ref().map(|i| i.0.clone()));
    connection.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, \
         edit_reason, discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash, plate_exif_at, plate_inherited, \
         evidence_level, imported_at, source, division, team, template_id, template_version) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            uuid,
            device.id,
            biz_date,
            shift.key(),
            data.version,
            if becomes_current { "current" } else { "superseded" },
            clip(&data.signer, 50),
            received_text,
            timing.key(),
            clip(&data.edit_reason, 300),
            discovered_at.map(|t| moment_text(&t)),
            form_opened_at.map(|t| moment_text(&t)),
            plate_file,
            inherited.as_ref().and_then(|i| i.1.clone()),
            inherited.as_ref().and_then(|i| i.2.clone()),
            inherited.as_ref().and_then(|i| i.3.clone()),
            inherited.is_some(),
            Option::<String>::None,
            now_text(),
            SOURCE_COLLECTOR,
            device.division,
            device.team,
            template_id,
            template_version
        ],
    )?;
    let submission_id = connection.last_insert_rowid();
    if data.trial_run {
        mark_trial_run(connection, &device, submission_id, &biz_date, shift, &data.signer, &received_at)?;
    }
    if let Some(index) = plate_index {
        let plate_name = written[index].name.clone();
        photos::register(connection, &written[index], KIND_PLATE, device.id, submission_id)?;
        // #27⑤：首版晚到时回补先到的同班改单版本，并撤掉误报的「铭牌照片缺失」标红
        let mut statement = connection.prepare(
            "SELECT id FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? \
             AND record_state!='supplement' AND id!=? AND plate_file IS NULL ORDER BY id",
        )?;
        let missing_siblings: Vec<i64> = statement
            .query_map(params![device.id, biz_date, shift.key(), submission_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        if !missing_siblings.is_empty() {
            let missing_detail = plate_missing_detail(None);
            for sibling_id in &missing_siblings {
                connection.execute(
                    "UPDATE submissions SET plate_file=?, plate_inherited=1, evidence_level=NULL WHERE id=?",
                    params![plate_name, sibling_id],
                )?;
                connection.execute(
                    "DELETE FROM flags WHERE submission_id=? AND kind=? AND detail=? AND reviewed_at IS NULL",
                    params![sibling_id, FLAG_UNREADABLE_PHOTO, missing_detail],
                )?;
            }
            audit(
                connection,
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
    let lookup = ItemLookup::new(connection, &device, &version_items)?;
    let previous_items: HashMap<i64, (String, String)> = match previous_current {
        None => HashMap::new(),
        Some(previous_id) => {
            let mut statement =
                connection.prepare("SELECT item_id, status, fault_files FROM submission_items WHERE submission_id=? AND item_id IS NOT NULL")?;
            statement
                .query_map([previous_id], |row| Ok((row.get::<_, i64>(0)?, (row.get::<_, String>(1)?, row.get::<_, String>(2)?))))?
                .collect::<Result<_, _>>()?
        }
    };
    let mut abnormal_count = 0;
    let mut back_to_normal = Vec::new();
    let mut touched_items = Vec::new();
    for result in &data.results {
        let (item, value, status, basis) = judge_result(&lookup, result);
        let item_id = item.as_ref().map(|i| i.id);
        let before = item_id.and_then(|id| previous_items.get(&id));
        let mut fault_files: Vec<String> = Vec::new();
        let mut fault_inherited = false;
        if status == Status::Abnormal {
            if result.fault_photos.len() > MAX_FAULT_PHOTOS {
                return Err(too_many_fault_photos(&result.item_name));
            }
            if !result.fault_photos.is_empty() {
                for blob in &result.fault_photos {
                    match decode_photo(blob) {
                        Ok(bytes) => fault_files.push(store(config, &bytes, &received_at, written)?.0),
                        Err(note) => add_flag(connection, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &fault_unreadable_detail(&result.item_name, &note))?,
                    }
                }
            } else if let Some((_, files)) = before {
                // 本版没重拍故障照：沿用上一版的，附件随版本保留不丢失（#4 第 2 条①）
                fault_files = serde_json::from_str(files).unwrap_or_default();
                fault_inherited = !fault_files.is_empty();
            }
        }
        let item_name = item.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| clip(&result.item_name, 100));
        // 「误填」只对「由异常改回正常」有意义（#4 第 6 条①）
        let misfiled = is_misfiled(result, status, before);
        let (fill_kind, standard, low, high, low_inc, high_inc, unit) = frozen_columns(item.as_ref());
        connection.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fault_inherited, misfiled, \
             fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, judge_basis) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                submission_id,
                item_id,
                item_name,
                status.key(),
                value,
                clip(&result.note, 300),
                serde_json::to_string(&fault_files).unwrap_or_default(),
                fault_inherited,
                misfiled,
                fill_kind,
                standard,
                low,
                high,
                low_inc,
                high_inc,
                unit,
                basis
            ],
        )?;
        if !fault_inherited {
            for name in &fault_files {
                if let Some(stored) = written.iter().find(|s| &s.name == name) {
                    photos::register(connection, stored, KIND_FAULT, device.id, submission_id)?;
                }
            }
        }
        if status == Status::Abnormal {
            abnormal_count += 1;
        } else if before.is_some_and(|(s, _)| s == "abnormal") {
            back_to_normal.push(item_name.clone());
        }
        if let Some(id) = item_id {
            touched_items.push((id, item_name));
        }
    }
    // 按业务时间重算本版涉及的每个点检项的异常事件链；自本班上班时刻起重算（#8 第 3 条）
    for (item_id, item_name) in &touched_items {
        rebuild_item_events(connection, device.id, *item_id, item_name, ACTOR_IMPORT, Some(times.starts_at))?;
    }
    if !back_to_normal.is_empty() {
        reset_shift_review(connection, device.id, &biz_date, shift, submission_id, &back_to_normal_reason(&back_to_normal))?;
    }
    let label = shift_label(&device, &biz_date, shift);
    if let Some(corr_ver) = has_correction {
        let detail = format!(
            "{label} 已有后台更正（第 {corr_ver} 版），采集端第 {} 版（收到时刻 {}）晚到未覆盖更正版，请核对版本历史决定是否再次更正",
            data.version,
            received_at.format("%m-%d %H:%M")
        );
        add_flag(connection, submission_id, device.id, FLAG_LATE_AFTER_CORRECTION, &detail)?;
        let title = format!("后台更正后收到采集端晚到版本：{label}");
        let dedupe_key = format!("late-after-correction:{uuid}");
        notify(connection, NOTICE_LATE_AFTER_CORRECTION, &title, &detail, Some(device.id), Some(&device.division), Some(&dedupe_key))?;
    }
    let evidence: Option<String> = if let Some(inherited) = &inherited {
        inherited.4.clone() // 被沿用的照片还没校验完时为空，处理任务完成时按 plate_file 一并补上
    } else if plate_index.is_some() {
        None // 等照片处理任务（低优先级）校验后填上
    } else {
        add_flag(connection, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &plate_missing_detail(plate_unreadable.as_deref()))?;
        Some(EVIDENCE_NEEDS_REVIEW.to_string())
    };
    connection.execute("UPDATE submissions SET evidence_level=? WHERE id=?", params![evidence, submission_id])?;
    check_guards(connection, device.id, submission_id, day, shift, &received_at, timing)?;
    if timing.completes_shift() {
        // 原班次已冻结为漏检后又收到合格迟交：结论改记实际时效并留痕（#4 第 4 条）
        overturn_verdict(connection, device.id, &biz_date, shift, timing.name(), &overturn_detail(data.version, &received_at, timing), ACTOR_IMPORT)?;
    }
    // 封账后才到的点检记录（摆渡晚到）：记期后调整、该月汇总包待出修订版（业务规格 第 7 条，不静默改写已归档汇总）
    crate::monthly_package::record_month_change(
        connection,
        day,
        LATE_SUBMISSION,
        &version_label(&label, data.version),
        ACTOR_IMPORT,
        &ei_core::calendar::factory_now(),
    )?;
    let summary = submission_summary(&label, data.version, timing, abnormal_count, evidence.as_deref(), out_of_order.then_some(&times));
    Ok((summary, out_of_order))
}

/// 点检提交的班次与入参检查（查库之前）：归属日期与班次、版本号、逐项结果非空。
fn submission_header(data: &SubmissionRecord) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    if data.version < 1 {
        return invalid("版本号不合法");
    }
    if data.results.is_empty() {
        return invalid("没有逐项结果");
    }
    Ok((day, shift))
}

/// 实际发现时间（选填）：业务规格 第 5 条，只能落在本班开始到提交之间；越界的截到边界。
fn clamp_discovered(text: &str, times: &ei_core::calendar::ShiftTimes, received_at: &FactoryTime) -> Result<Option<FactoryTime>, RecordError> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(parse_time(text, "实际发现时间")?.max(times.starts_at).min(*received_at)))
}

/// 同班多版本（第 5 条）：本班还没有版本，或版本号更大，或版本号相同而收到时间更晚，就成为当前版。
fn becomes_current(newest: Option<&(i64, String)>, version: i64, received_text: &str) -> bool {
    match newest {
        None => true,
        Some((newest_version, at)) => version > *newest_version || (version == *newest_version && received_text > at.as_str()),
    }
}

/// 逐项判定：对位到点检项定义（固化版本优先），数值项超出正常范围自动判异常，按记录固化的模板版本的阈值与开闭重判（#10 第 2、5 条）。
/// 返回（点检项定义, 截短后的值, 判定状态, 判定依据）。
fn judge_result(lookup: &ItemLookup, result: &ei_core::contract::ResultEntry) -> (Option<ItemDef>, String, Status, String) {
    let item = lookup.find(result.item_id, &result.item_name).cloned();
    let value = clip(&result.value, 50);
    let (status, basis) = match &item {
        Some(def) => judge_status(&def.rule(), Status::from_key(&result.status), &value),
        None => (Status::from_key(&result.status), "模板里找不到这一项，按操作者选的正常/异常".to_string()),
    };
    (item, value, status, basis)
}

/// 「误填」只对「由异常改回正常」有意义（#4 第 6 条①）。
fn is_misfiled(result: &ei_core::contract::ResultEntry, status: Status, before: Option<&(String, String)>) -> bool {
    misfiled_holds(result.misfiled, status, before)
}

/// 「误填」成不成立：操作者勾了「误填」，本版这一项判正常，且上一版这一项是异常（#4 第 6 条①）。`before` 是上一版同一项的（状态, 故障照文件名 JSON）。
fn misfiled_holds(claimed: bool, status: Status, before: Option<&(String, String)>) -> bool {
    claimed && status == Status::Normal && before.is_some_and(|(s, _)| s == "abnormal")
}

/// 一个版本的某一项「与上一版比较」得出的结论（业务规格 第 5 条同班多版本；#4 第 2 条①、第 6 条①、第 9 条）。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AgainstPrevious {
    /// 故障照文件名：本版自带的；没带、仍判异常时沿用上一版的
    pub(crate) fault_files: Vec<String>,
    /// 故障照是沿用上一版的
    pub(crate) fault_inherited: bool,
    /// 「误填」成立
    pub(crate) misfiled: bool,
    /// 本版把这一项由异常改回了正常（要标红「异常改回正常」、重置本班复核）
    pub(crate) back_to_normal: bool,
}

/// 「与上一版比较」的唯一一份判定（工单 #77②）：一个版本入账时算自己的结论用它，同班更早的版本晚到、要给后面的版本回补时也用它，
/// 两处不会走样。只做判断、不碰库。
///   - `status`：本版这一项的判定状态；
///   - `brought_fault_photos` / `own_fault_files`：本版这一项有没有自带故障照、其中存下来的文件名（带了但全都认不出时为空，同样不沿用）；
///   - `misfiled_claimed`：操作者有没有勾「误填」；
///   - `before`：上一版同一项的（状态, 故障照文件名 JSON）；没有上一版、或上一版没有这一项为 None。
///
/// 「上一版」指本班版本链上紧邻的上一版（按版本号，同号按收到时刻）：按版本先后到达时，它就是这一版到达那一刻的现行版。
pub(crate) fn compare_with_previous(
    status: Status,
    brought_fault_photos: bool,
    own_fault_files: Vec<String>,
    misfiled_claimed: bool,
    before: Option<&(String, String)>,
) -> AgainstPrevious {
    let (fault_files, fault_inherited) = if status == Status::Abnormal && !brought_fault_photos {
        // 本版没重拍故障照：沿用上一版的，附件随版本保留不丢失（#4 第 2 条①）
        let inherited: Vec<String> = before.map(|(_, files)| serde_json::from_str(files).unwrap_or_default()).unwrap_or_default();
        let any = !inherited.is_empty();
        (inherited, any)
    } else {
        (own_fault_files, false)
    };
    AgainstPrevious {
        fault_files,
        fault_inherited,
        misfiled: misfiled_holds(misfiled_claimed, status, before),
        back_to_normal: status != Status::Abnormal && before.is_some_and(|(s, _)| s == "abnormal"),
    }
}

fn too_many_fault_photos(item_name: &str) -> RecordError {
    RecordError::Invalid(format!("「{item_name}」故障照超过 {MAX_FAULT_PHOTOS} 张"))
}

/// 故障照无法识别的标红说明；note 是 [`decode_photo`] 给的原因（认不出格式的带文件哈希与大小）。
fn fault_unreadable_detail(item_name: &str, note: &str) -> String {
    format!("「{item_name}」的故障照片不是可识别的图片数据（{note}）")
}

/// 铭牌照缺失 / 无法识别的标红说明。unreadable 为 None 表示缺失：这句话固定不变，沿用照片补上时按它精确匹配删掉旧标红；
/// 为 Some 表示包里有照片但无法识别，带上 [`decode_photo`] 给的原因。
fn plate_missing_detail(unreadable: Option<&str>) -> String {
    match unreadable {
        Some(note) => format!("铭牌照片不是可识别的图片数据（{note}），请人工核对"),
        None => "铭牌照片缺失，请人工核对".to_string(),
    }
}

fn back_to_normal_reason(items: &[String]) -> String {
    format!("本版把「{}」由异常改回正常", items.join("、"))
}

/// 「设备编号 归属日期 班次名」。
fn shift_label(device: &Device, biz_date: &str, shift: Shift) -> String {
    format!("{} {biz_date} {}", device.code, shift.name())
}

fn version_label(label: &str, version: i64) -> String {
    format!("{label} 第 {version} 版")
}

fn overturn_detail(version: i64, received_at: &FactoryTime, timing: Timing) -> String {
    format!("收到第 {version} 版（服务器收到 {}，{}）", received_at.format("%m-%d %H:%M"), timing.name())
}

/// 入账说明；`late_from` 有值表示乱序晚到（异常事件链自本班上班时刻起重算）。
fn submission_summary(
    label: &str,
    version: i64,
    timing: Timing,
    abnormal_count: usize,
    evidence: Option<&str>,
    late_from: Option<&ei_core::calendar::ShiftTimes>,
) -> String {
    let mut summary = format!("{label} 第 {version} 版（{}，异常 {abnormal_count} 项，证据等级 {}）", timing.name(), evidence.unwrap_or("校验中"));
    if let Some(times) = late_from {
        summary.push_str(&format!("；乱序晚到，异常事件链已自 {} 起按业务时间重算", times.starts_at.format("%m-%d %H:%M")));
    }
    summary
}

/// 临时试车点检（#12 第 8 条）：照常入库，标黄并通知设备员确认是否恢复在用（设备状态不自动改）。同一班次只通知一次。
fn mark_trial_run(
    connection: &Connection,
    device: &Device,
    submission_id: i64,
    biz_date: &str,
    shift: Shift,
    signer: &str,
    received_at: &FactoryTime,
) -> rusqlite::Result<()> {
    connection.execute("UPDATE submissions SET trial_run=1 WHERE id=?", [submission_id])?;
    let (title, body, key) = trial_run_notice(device, biz_date, shift, signer, received_at);
    notify(connection, NOTICE_TRIAL_RUN, &title, &body, Some(device.id), Some(&device.division), Some(&key))
}

/// 临时试车点检通知的标题、正文与去重键（同一班次只通知一次）。
fn trial_run_notice(device: &Device, biz_date: &str, shift: Shift, signer: &str, received_at: &FactoryTime) -> (String, String, String) {
    (
        format!("{} 有临时试车点检，请确认是否恢复在用", device.code),
        format!(
            "{} {} 当前登记为免检状态（闲置/封存/停运），{biz_date} {} 收到 {signer} 提交的「临时试车点检」（服务器收到 {}）。已恢复使用的到设备详情页改回「在用」。",
            device.code,
            device.name,
            shift.name(),
            received_at.format("%m-%d %H:%M")
        ),
        format!("试车点检:{}:{biz_date}:{}", device.id, shift.key()),
    )
}

/// 班次护栏的事后核对（#4 第 4 条）：采集端本应拦下的越界提交，到了主系统照收不丢，但标红请设备员核对。
fn check_guards(
    connection: &Connection,
    device_id: i64,
    submission_id: i64,
    day: chrono::NaiveDate,
    shift: Shift,
    received_at: &FactoryTime,
    timing: Timing,
) -> rusqlite::Result<()> {
    if let Some((kind, detail)) = guard_flag(day, shift, received_at, timing) {
        add_flag(connection, submission_id, device_id, kind, &detail)?;
    }
    Ok(())
}

/// 班次护栏核对的纯判断：越过迟交护栏或早于可提前填写时刻的，返回（标红种类, 说明）。
fn guard_flag(day: chrono::NaiveDate, shift: Shift, received_at: &FactoryTime, timing: Timing) -> Option<(&'static str, String)> {
    let times = shift_times(day, shift);
    if timing == Timing::BeyondGuard {
        Some((
            FLAG_BEYOND_GUARD,
            format!(
                "收到时间 {} 已过本班迟交护栏（{}），内容照收，不计本班完成",
                received_at.format("%m-%d %H:%M"),
                times.late_guard_ends_at.format("%m-%d %H:%M")
            ),
        ))
    } else if timing == Timing::Early && *received_at < times.early_opens_at {
        Some((
            FLAG_BEFORE_EARLY_GUARD,
            format!("收到时间 {} 早于本班可提前填写的时刻（{}）", received_at.format("%m-%d %H:%M"), times.early_opens_at.format("%m-%d %H:%M")),
        ))
    } else {
        None
    }
}

/// 把「异常」改回「正常」的版本：重置本班已复核的标红、重新进待复核，并新增一条「异常改回正常」标红（#4 第 9 条）。
pub(crate) fn reset_shift_review(
    connection: &Connection,
    device_id: i64,
    biz_date: &str,
    shift: Shift,
    submission_id: i64,
    reason: &str,
) -> rusqlite::Result<()> {
    let reviewed: Vec<(i64, String, String, String, String)> = {
        let mut statement = connection.prepare(
            "SELECT f.id, f.detail, COALESCE(f.reviewer,''), COALESCE(f.reviewed_at,''), COALESCE(f.review_note,'') FROM flags f \
             JOIN submissions s ON s.id=f.submission_id WHERE s.device_id=? AND s.biz_date=? AND s.shift_key=? AND f.reviewed_at IS NOT NULL",
        )?;
        statement
            .query_map(params![device_id, biz_date, shift.key()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
            .collect::<Result<_, _>>()?
    };
    for (id, detail, reviewer, reviewed_at, note) in &reviewed {
        connection.execute(
            "UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, detail=? WHERE id=?",
            params![reset_flag_detail(detail, reviewer, reviewed_at, note, reason), id],
        )?;
    }
    add_flag(connection, submission_id, device_id, FLAG_ABNORMAL_TO_NORMAL, &reset_new_flag_detail(reason))?;
    if !reviewed.is_empty() {
        audit(connection, ACTOR_IMPORT, RESET_AUDIT_ACTION, &reset_audit_detail(device_id, biz_date, shift, reason))?;
    }
    Ok(())
}

/// 重置复核的留痕动作。
const RESET_AUDIT_ACTION: &str = "重置复核状态";

/// 已复核标红被重置后的说明：原说明后附原复核人、时刻与意见及重置原因。
fn reset_flag_detail(detail: &str, reviewer: &str, reviewed_at: &str, note: &str, reason: &str) -> String {
    format!("{detail}（原复核：{reviewer} {}：{note}；因{reason}重置，重新待复核）", &reviewed_at[..16.min(reviewed_at.len())])
}

fn reset_new_flag_detail(reason: &str) -> String {
    format!("{reason}，复核状态已重置，请重新复核")
}

fn reset_audit_detail(device_id: i64, biz_date: &str, shift: Shift, reason: &str) -> String {
    format!("设备 {device_id} {biz_date} {}：{reason}", shift.name())
}

/// 追加异常补充上报（#9 第 2 条）：另存一条关联本班的补充记录（版本号 0、不进版本链、不计本班完成），
/// 导入即按业务时间重算涉及点检项的异常事件链（开异常事件）并通知设备员；不覆盖原记录、不能把异常改成正常。
fn import_supplement(
    config: &MainConfig,
    connection: &Connection,
    uuid: &str,
    data: &SupplementRecord,
    written: &mut Vec<Stored>,
    check_token: bool,
) -> Result<String, RecordError> {
    let (day, shift) = supplement_header(data)?;
    let device = find_device(connection, &data.device_code, data.device_id, &data.qr_token)?;
    let received_at = parse_time(&data.received_at, "收到时间")?;
    if check_token {
        check_qr_token(connection, &device, &data.qr_token, &received_at)?;
    }
    let times = shift_times(day, shift);
    let discovered_at = clamp_discovered(&data.discovered_at, &times, &received_at)?;
    let biz_date = day.to_string();
    let timing = classify_timing(day, shift, &received_at);
    connection.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, \
         discovered_at, evidence_level, imported_at, source, division, team) VALUES (?,?,?,?,0,'supplement',?,?,?,?,?,?,?,?,?)",
        params![
            uuid,
            device.id,
            biz_date,
            shift.key(),
            clip(&data.signer, 50),
            moment_text(&received_at),
            timing.key(),
            discovered_at.map(|t| moment_text(&t)),
            EVIDENCE_NOT_APPLICABLE,
            now_text(),
            SOURCE_SUPPLEMENT,
            device.division,
            device.team
        ],
    )?;
    let submission_id = connection.last_insert_rowid();
    let lookup = ItemLookup::new(connection, &device, &[])?;
    let mut names = Vec::new();
    for entry in &data.items {
        if entry.fault_photos.len() > MAX_FAULT_PHOTOS {
            return Err(too_many_fault_photos(&entry.item_name));
        }
        let item = lookup.find(entry.item_id, &entry.item_name).cloned();
        let item_name = item.as_ref().map(|i| i.name.clone()).unwrap_or_else(|| clip(&entry.item_name, 100));
        let mut fault_files = Vec::new();
        for blob in &entry.fault_photos {
            match decode_photo(blob) {
                Ok(bytes) => fault_files.push(store(config, &bytes, &received_at, written)?.0),
                // 补充上报的照片认不出（#55 第 3 条）：同样不存原件，标红留下文件哈希与大小
                Err(note) => add_flag(connection, submission_id, device.id, FLAG_UNREADABLE_PHOTO, &fault_unreadable_detail(&item_name, &note))?,
            }
        }
        let (fill_kind, standard, low, high, low_inc, high_inc, unit) = frozen_columns(item.as_ref());
        connection.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fill_kind, standard, range_low, \
             range_high, low_inclusive, high_inclusive, range_unit, judge_basis) VALUES (?,?,?,'abnormal','',?,?,?,?,?,?,?,?,?,?)",
            params![
                submission_id,
                item.as_ref().map(|i| i.id),
                item_name,
                clip(&entry.note, 300),
                serde_json::to_string(&fault_files).unwrap_or_default(),
                fill_kind,
                standard,
                low,
                high,
                low_inc,
                high_inc,
                unit,
                SUPPLEMENT_BASIS
            ],
        )?;
        for name in &fault_files {
            if let Some(stored) = written.iter().find(|s| &s.name == name) {
                photos::register(connection, stored, KIND_FAULT, device.id, submission_id)?;
            }
        }
        if let Some(item) = &item {
            rebuild_item_events(connection, device.id, item.id, &item.name, ACTOR_IMPORT, Some(times.starts_at))?;
        }
        names.push(supplement_item_label(&item_name, &entry.note));
    }
    let (title, body, key) = supplement_notice(&device, &biz_date, shift, &data.signer, &names, uuid);
    notify(connection, NOTICE_SUPPLEMENT, &title, &body, Some(device.id), Some(&device.division), Some(&key))?;
    // 封账后才到的异常补充上报：同样记期后调整（与 Python ferry_import 同一调用点）
    crate::monthly_package::record_month_change(
        connection,
        day,
        LATE_SUPPLEMENT,
        &supplement_month_detail(&device, &biz_date, shift),
        ACTOR_IMPORT,
        &ei_core::calendar::factory_now(),
    )?;
    Ok(supplement_summary(&device, &biz_date, shift, data.items.len()))
}

/// 补充上报的班次与入参检查（查库之前）。
fn supplement_header(data: &SupplementRecord) -> Result<(chrono::NaiveDate, Shift), RecordError> {
    let (day, shift) = parse_shift(&data.biz_date, &data.shift_key)?;
    if data.items.is_empty() {
        return invalid("补充上报没有报任何异常项");
    }
    Ok((day, shift))
}

fn supplement_item_label(item_name: &str, note: &str) -> String {
    format!("「{item_name}」{}", if note.trim().is_empty() { String::new() } else { format!("：{}", clip(note, 60)) })
}

/// 补充上报通知的标题、正文与去重键。
fn supplement_notice(device: &Device, biz_date: &str, shift: Shift, signer: &str, names: &[String], uuid: &str) -> (String, String, String) {
    (
        format!("{} 收到异常补充上报", device.code),
        format!(
            "{} {biz_date} {}：{} 用另一部手机追加上报异常 {}。原记录未被改动，异常事件已按上报开启，请到现场核实。",
            device.code,
            shift.name(),
            clip(signer, 50),
            names.join("、")
        ),
        format!("补充上报:{uuid}"),
    )
}

fn supplement_month_detail(device: &Device, biz_date: &str, shift: Shift) -> String {
    format!("{} {biz_date} {} 补充上报", device.code, shift.name())
}

fn supplement_summary(device: &Device, biz_date: &str, shift: Shift, count: usize) -> String {
    format!("{} {biz_date} {} 异常补充上报（{count} 项）", device.code, shift.name())
}

/// 拦截区放行：有权限的人核实后入正式账（不再按令牌拦）。返回入账说明。
pub fn release_held(config: &MainConfig, connection: &mut Connection, held_id: i64, actor: &str, note: &str) -> anyhow::Result<String> {
    let (record_json, state): (String, String) =
        connection.query_row("SELECT record_json, state FROM held_records WHERE id=?", [held_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    anyhow::ensure!(state == "pending", "{ALREADY_HANDLED}");
    let record: Record = serde_json::from_str(&record_json)?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut written = Vec::new();
    let mut mine = Vec::new();
    let outcome = import_record(config, &transaction, &record, &mut mine, false);
    let summary = match outcome {
        Ok(Outcome::Imported(summary, _)) => summary,
        Ok(other) => format!("{other:?}"),
        Err(RecordError::Invalid(reason)) | Err(RecordError::Held(reason, _)) => {
            for stored in &mine {
                photos::discard_original(config, stored);
            }
            anyhow::bail!("{}", release_failed(&reason))
        }
        Err(RecordError::Fatal(error)) => {
            for stored in &mine {
                photos::discard_original(config, stored);
            }
            return Err(error);
        }
    };
    written.extend(mine);
    transaction
        .execute("UPDATE held_records SET state='released', handled_by=?, handled_at=?, handle_note=? WHERE id=?", params![actor, now_text(), note, held_id])?;
    audit(&transaction, actor, RELEASE_AUDIT_ACTION, &release_audit_detail(held_id, note, &summary))?;
    if let Err(error) = transaction.commit() {
        for stored in &written {
            photos::discard_original(config, stored);
        }
        return Err(error.into());
    }
    Ok(summary)
}

fn release_failed(reason: &str) -> String {
    format!("放行入账失败：{reason}")
}

/// 拦截区作废：不入账、留档。
pub fn void_held(connection: &Connection, held_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    check_void_note(note)?;
    let changed = connection.execute(
        "UPDATE held_records SET state='voided', handled_by=?, handled_at=?, handle_note=? WHERE id=? AND state='pending'",
        params![actor, now_text(), note, held_id],
    )?;
    anyhow::ensure!(changed > 0, "{ALREADY_HANDLED}");
    audit(connection, actor, VOID_AUDIT_ACTION, &void_audit_detail(held_id, note))?;
    Ok(())
}

/// 拦截记录已被放行或作废过。
const ALREADY_HANDLED: &str = "该记录已处理过";
pub(crate) const RELEASE_AUDIT_ACTION: &str = "拦截记录放行";
const VOID_AUDIT_ACTION: &str = "拦截记录作废";

fn release_audit_detail(held_id: i64, note: &str, summary: &str) -> String {
    format!("拦截 {held_id}：{note}；{summary}")
}

fn void_audit_detail(held_id: i64, note: &str) -> String {
    format!("拦截 {held_id}：{note}")
}

fn check_void_note(note: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!note.trim().is_empty(), "请写明作废说明");
    Ok(())
}

/// 数字显示（页面用）。
pub fn number_text(value: Option<f64>) -> String {
    value.map(show_number).unwrap_or_default()
}

/// PostgreSQL 版（工单 #42；迁移期间与本文件的 SQLite 版并存，一次切换时替换）：逐条短写事务、照片先暂存提交后归位、
/// 包级结果最后单独登记，多个执行者可并行导入不同的包。路径 `crate::ferry_import::pg::…`。
pub mod pg;
