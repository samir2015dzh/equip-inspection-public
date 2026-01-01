//! 照片双存与照片处理任务：原图只读归档、压缩工作副本、独立指纹库、铭牌照事后校验与证据等级（主系统，内网）。
//!
//! 在双端架构里的位置：摆渡导入（导入车道）只把原图原样归档并登记 photo_files，再登记低优先级的「照片处理」任务；
//! 照片车道的执行线程稍后做重活（解码、缩图、指纹、EXIF、查重），照片再慢也不挡导入（#2 范围 3、#18 一期第 4 条）。
//!
//! 口径：
//!   - 双存（#2）：原图按「收到日所属点检月」分区归档（原图 2 个月到期轮换见 photo_rotation.rs，#20 三期），压缩工作副本随记录留存；
//!   - 指纹独立库（业务规格 第 2 条第③层）：文件哈希 + 感知哈希，轮换原图不删指纹，相册旧图复用照样能抓；
//!   - 铭牌照查重只比同设备【其他班次】的铭牌照（同一班次改单重传同一张照片是正常的）：文件哈希相同或感知哈希距离 ≤ 4 → 标红；
//!   - EXIF 拍摄时间与服务器收到时间相差超过 EXIF_MAX_DEVIATION_HOURS（默认 2 小时，Q3 待实测标定）→ 标红「照片拍摄时间异常」；
//!     没有 EXIF 不算异常，只影响证据等级（强=EXIF 吻合、中=无 EXIF 且不重复、待复核=重复或时间冲突，第 2 条）；
//!   - 解不开的图片原样落盘、跳过压缩/指纹，标「格式待人工核查」，记处理完成不卡队列（#8 第 5 条）；
//!   - 铭牌编号 OCR 维持桩（#11 裁定③：先不接入，「读不清/错拍他机」标红休眠）；结论处理与铭牌损毁豁免期已写好
//!     （plate_waivers::check_plate_code，#11 第 6 条），测试经 process_photo_with_ocr 用替身识别函数验证；
//!   - 全部是事后校验，从不拦截提交、从不丢弃记录（第 2 条统一原则）。

use crate::MainConfig;
use crate::store::{
    EXACT_HASH_DETAIL_PREFIX, FLAG_DUPLICATE_PHOTO, FLAG_EXIF_TIME, FLAG_FORMAT_PENDING_REVIEW, add_flag, now_text, open_fingerprints,
    originals_root, random_hex, work_root,
};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, inspection_month_of, moment_text, parse_moment};
use ei_core::photo;
use rusqlite::{Connection, OptionalExtension, params};
use std::path::PathBuf;

/// 证据等级（业务规格 第 2 条：按证据完整度分级显示）。
pub const EVIDENCE_STRONG: &str = "强";
/// 中：EXIF 缺失但指纹不重复。
pub const EVIDENCE_MEDIUM: &str = "中";
/// 待复核：指纹重复、时间冲突或照片有问题。
pub const EVIDENCE_NEEDS_REVIEW: &str = "待复核";
/// 不适用：补充上报没有铭牌照。
pub const EVIDENCE_NOT_APPLICABLE: &str = "不适用";
/// 铭牌照。
pub const KIND_PLATE: &str = "plate";
/// 故障照（只存指纹备查，不查重：第 2 条的查重只针对铭牌照）。
pub const KIND_FAULT: &str = "fault";
/// 感知哈希距离不超过这么多位视为同一张照片（64 位均值哈希的经验阈值，沿用 Python 版，Q3 待实测标定）。
pub const DUPLICATE_PHOTO_MAX_HASH_DISTANCE: u32 = 4;
/// 照片处理任务种类。
pub const TASK_PROCESS_PHOTO: &str = "process_photo";

/// EXIF 拍摄时间与收到时间允许的偏差（EXIF_MAX_DEVIATION_HOURS，默认 2 小时）。
pub fn exif_max_deviation() -> Duration {
    let hours: f64 = std::env::var("EXIF_MAX_DEVIATION_HOURS").ok().and_then(|v| v.parse().ok()).unwrap_or(2.0);
    Duration::milliseconds((hours * 3_600_000.0) as i64)
}

/// 存储分区：收到日所属点检月的截止月，如 2026-12。
pub fn partition_of(day: NaiveDate) -> String {
    inspection_month_of(day).file_label()
}

/// 原图路径。
pub fn original_path(config: &MainConfig, partition: &str, name: &str) -> PathBuf {
    originals_root(config).join(partition).join(name)
}

/// 工作副本路径（一律 JPEG）。
pub fn work_path(config: &MainConfig, partition: &str, name: &str) -> PathBuf {
    let stem = name.split('.').next().unwrap_or(name);
    work_root(config).join(partition).join(format!("{stem}.jpg"))
}

/// 已归档的一张照片。
pub struct Stored {
    /// 主系统生成的照片名
    pub name: String,
    /// 分区
    pub partition: String,
    /// 原图字节数
    pub size: i64,
}

/// 原图原样归档（只读），返回照片名。照片名由主系统生成（随机 + 按文件头识别的扩展名），不用包里的任何文件名。
/// 磁盘动作没法与数据库同事务：导入失败回滚时由调用方删除本次写出的文件（见 ferry_import）。
pub fn archive_original(config: &MainConfig, data: &[u8], received_day: NaiveDate) -> std::io::Result<Stored> {
    let extension = photo::detect_extension(data).unwrap_or(photo::UNKNOWN_EXTENSION);
    let name = format!("{}{extension}", random_hex(16));
    let partition = partition_of(received_day);
    let path = original_path(config, &partition, &name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, data)?;
    let mut permissions = std::fs::metadata(&path)?.permissions();
    permissions.set_readonly(true); // 原图只读归档：防止被误改
    std::fs::set_permissions(&path, permissions)?;
    Ok(Stored { name, partition, size: data.len() as i64 })
}

/// 删除一张已归档的原图（导入回滚用）。
pub fn discard_original(config: &MainConfig, stored: &Stored) {
    let path = original_path(config, &stored.partition, &stored.name);
    if let Ok(metadata) = std::fs::metadata(&path) {
        let mut permissions = metadata.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(&path, permissions);
    }
    let _ = std::fs::remove_file(path);
}

/// 登记照片并排一个低优先级处理任务（与记录同一事务）。
pub fn register(connection: &Connection, stored: &Stored, kind: &str, device_id: i64, submission_id: i64) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) VALUES (?,?,?,?,?,?,?)",
        params![stored.name, kind, device_id, submission_id, stored.partition, stored.size, now_text()],
    )?;
    ei_core::task_queue::enqueue(
        connection,
        TASK_PROCESS_PHOTO,
        &serde_json::json!({ "name": stored.name }),
        ei_core::task_queue::PRIORITY_LOW,
        &stored.name,
    )?;
    Ok(())
}

struct PhotoRow {
    kind: String,
    partition: String,
    submission_id: i64,
    processed: bool,
}

struct SubmissionInfo {
    id: i64,
    uuid: String,
    device_id: i64,
    device_code: String,
    biz_date: String,
    shift_key: String,
    received_at: String,
}

/// 照片处理任务（照片车道）：重活在写事务之外做完，写事务只包住标红、证据等级与「已处理」标记，和任务完成一起提交。
/// 可重复执行：已处理过的直接跳过；指纹库按照片名覆盖写。
pub fn process_photo(config: &MainConfig, connection: &mut Connection, task: &ei_core::task_queue::Task) -> anyhow::Result<()> {
    process_photo_with_ocr(config, connection, task, read_plate_code)
}

/// 同 process_photo，铭牌编号识别函数由调用方给（正式运行给桩 read_plate_code；测试给替身识别函数验证
/// 「读对 / 读不清 / 读成别的编号」三种结论与铭牌损毁豁免期的处理，#11 第 6 条、裁定③）。
pub fn process_photo_with_ocr(
    config: &MainConfig,
    connection: &mut Connection,
    task: &ei_core::task_queue::Task,
    read_code: fn(&[u8]) -> Option<String>,
) -> anyhow::Result<()> {
    let name = task.payload["name"].as_str().unwrap_or_default().to_string();
    let row = connection
        .query_row(
            "SELECT kind, partition, submission_id, processed_at IS NOT NULL FROM photo_files WHERE name=?",
            [&name],
            |row| Ok(PhotoRow { kind: row.get(0)?, partition: row.get(1)?, submission_id: row.get(2)?, processed: row.get(3)? }),
        )
        .optional()?;
    let Some(photo_row) = row else { return Ok(()) };
    if photo_row.processed {
        return Ok(());
    }
    let data = std::fs::read(original_path(config, &photo_row.partition, &name))
        .map_err(|e| anyhow::anyhow!("原图 {name} 不在归档区：{e}"))?;
    let submission = connection.query_row(
        "SELECT s.id, s.submission_uuid, s.device_id, d.code, s.biz_date, s.shift_key, s.received_at FROM submissions s \
         JOIN devices d ON d.id=s.device_id WHERE s.id=?",
        [photo_row.submission_id],
        |row| {
            Ok(SubmissionInfo {
                id: row.get(0)?,
                uuid: row.get(1)?,
                device_id: row.get(2)?,
                device_code: row.get(3)?,
                biz_date: row.get(4)?,
                shift_key: row.get(5)?,
                received_at: row.get(6)?,
            })
        },
    )?;
    let is_plate = photo_row.kind == KIND_PLATE;
    if !photo::can_decode(&data) {
        // #8 第 5 条降级：原图已原样在归档区，跳过压缩、指纹、EXIF 核对，记处理完成（不重试、不卡队列）
        return ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
            tx.execute("UPDATE photo_files SET processed_at=?, format_pending_review=1 WHERE name=?", params![now_text(), name])?;
            let what = if is_plate { "铭牌照片" } else { "故障照片" };
            add_flag(
                tx,
                submission.id,
                submission.device_id,
                FLAG_FORMAT_PENDING_REVIEW,
                &format!("{what}的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，未做压缩、指纹查重与拍摄时间核对，请下载原件人工核查"),
            )?;
            if is_plate {
                tx.execute("UPDATE submissions SET evidence_level=? WHERE plate_file=?", params![EVIDENCE_NEEDS_REVIEW, name])?;
            }
            Ok(())
        });
    }
    // ---- 重活：写事务之外
    let sha = photo::sha256_hex(&data);
    let average_hash = photo::average_hash_hex(&data);
    let exif = photo::exif_taken_at(&data);
    let ocr_code = if is_plate { read_code(&data) } else { None };
    let work =photo::make_work_copy(&data).ok_or_else(|| anyhow::anyhow!("生成工作副本失败"))?;
    let work_file = work_path(config, &photo_row.partition, &name);
    if let Some(parent) = work_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&work_file, &work)?;
    let received_at = parse_moment(&submission.received_at).ok_or_else(|| anyhow::anyhow!("收到时间无法解析"))?;
    let fingerprints = open_fingerprints(config)?;
    // 查重先于写入本张指纹：只比历史
    let history: Vec<(String, String, String, String)> = if is_plate {
        let mut statement = fingerprints.prepare(
            "SELECT sha256, average_hash, biz_date, shift_key FROM photo_fingerprints WHERE device_id=? AND kind='plate' \
             AND photo_name!=? AND NOT (biz_date=? AND shift_key=?) ORDER BY received_at DESC",
        )?;
        statement
            .query_map(params![submission.device_id, name, submission.biz_date, submission.shift_key], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<_, _>>()?
    } else {
        Vec::new()
    };
    fingerprints.execute(
        "INSERT OR REPLACE INTO photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, \
         shift_key, received_at, exif_taken_at, sha256, average_hash, recorded_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            name, photo_row.kind, submission.device_id, submission.device_code, submission.id, submission.uuid, submission.biz_date,
            submission.shift_key, submission.received_at, exif.map(|t| moment_text(&t)), sha, average_hash, now_text()
        ],
    )?;
    let work_bytes = work.len() as i64;
    ei_core::task_queue::run_in_write_tx(connection, task.id, |tx| {
        if is_plate {
            // ① 铭牌编号 OCR 结论（含铭牌损毁豁免期，#11 第 6 条；引擎未接入时 ocr_code 恒为 None，不标红）
            let target = crate::plate_waivers::PlateTarget {
                submission_id: submission.id,
                device_id: submission.device_id,
                device_code: &submission.device_code,
                plate_file: &name,
            };
            let needs_review = crate::plate_waivers::check_plate_code(tx, &target, ocr_code.as_deref(), &received_at)?;
            let evidence = plate_checks(tx, &submission, &sha, &average_hash, exif, received_at, &history, needs_review)?;
            tx.execute(
                "UPDATE submissions SET plate_sha256=?, plate_average_hash=?, plate_exif_at=?, evidence_level=? WHERE plate_file=?",
                params![sha, average_hash, exif.map(|t| moment_text(&t)), evidence, name],
            )?;
        }
        tx.execute("UPDATE photo_files SET processed_at=?, work_bytes=? WHERE name=?", params![now_text(), work_bytes, name])?;
        Ok(())
    })
}

/// 铭牌编号 OCR 的桩（#11 裁定③：先不接入）：恒返回「未运行」，不标红、不判失败，编号核对靠人工看照片。
pub fn read_plate_code(_image: &[u8]) -> Option<String> {
    None
}

/// 铭牌照事后校验（业务规格 第 2 条第②③层），返回证据等级。ocr_needs_review：第①层 OCR 结论已标红（待复核）。
#[allow(clippy::too_many_arguments)] // 三层校验各自的输入，拆结构体只为凑参数个数反而难读
fn plate_checks(
    connection: &Connection,
    submission: &SubmissionInfo,
    sha: &str,
    average_hash: &str,
    exif: Option<ei_core::calendar::FactoryTime>,
    received_at: ei_core::calendar::FactoryTime,
    history: &[(String, String, String, String)],
    ocr_needs_review: bool,
) -> rusqlite::Result<&'static str> {
    let mut evidence = if ocr_needs_review { EVIDENCE_NEEDS_REVIEW } else { EVIDENCE_MEDIUM };
    for (earlier_sha, earlier_hash, biz_date, shift_key) in history {
        let reason = if !sha.is_empty() && earlier_sha == sha {
            EXACT_HASH_DETAIL_PREFIX.to_string()
        } else {
            match photo::hash_distance(average_hash, earlier_hash) {
                Some(distance) if distance <= DUPLICATE_PHOTO_MAX_HASH_DISTANCE => format!("感知哈希高度相似（相差 {distance} 位）"),
                _ => continue,
            }
        };
        let shift_name = Shift::from_key(shift_key).map(|s| s.name()).unwrap_or("");
        add_flag(
            connection,
            submission.id,
            submission.device_id,
            FLAG_DUPLICATE_PHOTO,
            &format!("{reason}：与 {biz_date} {shift_name} 的铭牌照疑似同一张照片"),
        )?;
        evidence = EVIDENCE_NEEDS_REVIEW;
        break;
    }
    if let Some(taken) = exif {
        let deviation = (received_at - taken).abs();
        if deviation > exif_max_deviation() {
            add_flag(
                connection,
                submission.id,
                submission.device_id,
                FLAG_EXIF_TIME,
                &format!(
                    "EXIF 拍摄时间 {} 与服务器收到时间 {} 相差 {:.1} 小时",
                    taken.format("%Y-%m-%d %H:%M"),
                    received_at.format("%Y-%m-%d %H:%M"),
                    deviation.num_seconds() as f64 / 3600.0
                ),
            )?;
            evidence = EVIDENCE_NEEDS_REVIEW;
        } else if evidence == EVIDENCE_MEDIUM {
            evidence = EVIDENCE_STRONG;
        }
    }
    Ok(evidence)
}

/// 页面看照片：优先工作副本，要原图（?original=1）或副本还没生成时给原图。返回（字节, MIME）。
pub fn read_for_view(config: &MainConfig, connection: &Connection, name: &str, want_original: bool) -> anyhow::Result<Option<(Vec<u8>, &'static str, i64)>> {
    let row: Option<(String, i64)> = connection
        .query_row("SELECT partition, device_id FROM photo_files WHERE name=?", [name], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((partition, device_id)) = row else { return Ok(None) };
    let work = work_path(config, &partition, name);
    if !want_original {
        if let Ok(bytes) = std::fs::read(&work) {
            return Ok(Some((bytes, "image/jpeg", device_id)));
        }
    }
    // 原图已到期轮换清理（photo_rotation，业务规格 第 2 条）：按找不到处理，不报服务器错误
    let Ok(bytes) = std::fs::read(original_path(config, &partition, name)) else { return Ok(None) };
    let mime = match photo::detect_extension(&bytes) {
        Some(".jpg") => "image/jpeg",
        Some(".png") => "image/png",
        Some(".gif") => "image/gif",
        Some(".webp") => "image/webp",
        Some(".bmp") => "image/bmp",
        _ => "application/octet-stream",
    };
    Ok(Some((bytes, mime, device_id)))
}
