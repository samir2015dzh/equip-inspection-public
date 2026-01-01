//! 照片登记与照片处理任务的 PostgreSQL 版（工单 #42）。
//!
//! 口径与 SQLite 版（`crate::photos`）逐条一致：路径、证据等级、查重与 EXIF 校验的纯计算（`plate_verdict`）、标红说明全用上一级的；
//! 原图归档/删除、看图的文件读取等纯文件函数不碰库，直接用上一级的（`archive_original`、`discard_original`、`original_path`、`work_path`）。
//! 铭牌编号 OCR 结论处理用 `crate::plate_waivers::pg::check_plate_code`。
//!
//! 与 SQLite 版不同的两处（并发口径）：
//!   - 指纹库并进同一个库（`fingerprints.photo_fingerprints`），指纹与标红、证据等级、「已处理」标记同一个写事务提交，不再两库各写各的；
//!   - 照片车道可以开多个执行者并行处理（任务队列 `FOR UPDATE SKIP LOCKED` 领取）。同一台设备的两张铭牌照若被两个执行者同时处理，
//!     「先查历史指纹、再写本张指纹」各查各的会互相看不见、漏判重复。所以写事务进门先锁这台设备（`lock_device`），
//!     查历史指纹放到锁之后：同设备的照片处理排队（每张只是几条索引读写），不同设备照样并行。
//!   - 「已处理」用条件更新（`processed_at IS NULL`）标记并以它为准：同一张照片被重复登记了两个任务、两个执行者同时处理，
//!     只有一个落库，另一个什么也不写（不会重复标红）。
//!
//! 解码、缩图、哈希、EXIF、OCR、写工作副本都在写事务之外做完（事务体可能被整段重跑，里面只做库操作）。

use super::{
    EVIDENCE_NEEDS_REVIEW, HistoryRow, KIND_PLATE, PhotoRow, Stored, SubmissionInfo, TASK_PROCESS_PHOTO, original_path, plate_verdict, read_plate_code,
    undecodable_detail, work_path, OriginalFile, PhotoEntry, PhotoView, original_of, view_of,
};
use crate::MainConfig;
use crate::pg::{lock_device, update_one};
use crate::store::pg::add_flag;
use crate::store::{FLAG_FORMAT_PENDING_REVIEW, now_text};
use crate::worker::queue::{Executor, PRIORITY_LOW, Task, enqueue, run_in_write_tx};
use ei_core::calendar::{moment_text, parse_moment};
use ei_core::photo;
use postgres::{Client, GenericClient, Transaction};

/// 登记照片并排一个低优先级处理任务（在调用方的写事务里，与记录同一事务提交）。
pub fn register(tx: &mut Transaction<'_>, stored: &Stored, kind: &str, device_id: i64, submission_id: i64) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&stored.name, &kind, &device_id, &submission_id, &stored.partition, &stored.size, &now_text()],
    )?;
    enqueue(tx, TASK_PROCESS_PHOTO, &serde_json::json!({ "name": stored.name }), PRIORITY_LOW, &stored.name)?;
    Ok(())
}

/// 照片处理任务（照片车道）：重活在写事务之外做完，写事务只包住指纹、标红、证据等级与「已处理」标记，和任务完成一起提交。
/// 已处理过的直接返回（任务由 `crate::worker::queue::process_available` 补记完成）。
pub fn process_photo(config: &MainConfig, client: &mut Client, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    process_photo_with_ocr(config, client, task, executor, read_plate_code)
}

/// 同 [`process_photo`]，铭牌编号识别函数由调用方给（正式运行给桩 `read_plate_code`；测试给替身识别函数）。
pub fn process_photo_with_ocr(
    config: &MainConfig,
    client: &mut Client,
    task: &Task,
    executor: &Executor,
    read_code: fn(&[u8]) -> Option<String>,
) -> anyhow::Result<()> {
    let name = task.payload["name"].as_str().unwrap_or_default().to_string();
    let row = client.query_opt("SELECT kind, partition, submission_id, processed_at IS NOT NULL FROM photo_files WHERE name=$1", &[&name])?;
    let Some(photo_row) = row.map(|row| PhotoRow { kind: row.get(0), partition: row.get(1), submission_id: row.get(2), processed: row.get(3) }) else {
        return Ok(());
    };
    if photo_row.processed {
        return Ok(());
    }
    let data = std::fs::read(original_path(config, &photo_row.partition, &name)).map_err(|e| anyhow::anyhow!("原图 {name} 不在归档区：{e}"))?;
    let row = client.query_one(
        "SELECT s.id, s.submission_uuid, s.device_id, d.code, s.biz_date, s.shift_key, s.received_at FROM submissions s \
         JOIN devices d ON d.id=s.device_id WHERE s.id=$1",
        &[&photo_row.submission_id],
    )?;
    let submission = SubmissionInfo {
        id: row.get(0),
        uuid: row.get(1),
        device_id: row.get(2),
        device_code: row.get(3),
        biz_date: row.get(4),
        shift_key: row.get(5),
        received_at: row.get(6),
    };
    let is_plate = photo_row.kind == KIND_PLATE;
    // 一张照片只受限解码一次（#54）：感知哈希与工作副本从同一份像素算；超限、格式不支持、残缺都走下面的降级
    let decoded = match photo::analyze(&data) {
        Ok(decoded) => decoded,
        Err(refusal) => {
            refusal.log(&name);
            // #8 第 5 条降级：原图已原样在归档区，跳过压缩、指纹、EXIF 核对，记处理完成（不重试、不卡队列）
            return run_in_write_tx(client, task, executor, "照片处理（格式待核查）", |tx| {
                lock_device(tx, submission.device_id)?;
                let marked = update_one(
                    tx,
                    "UPDATE photo_files SET processed_at=$1, format_pending_review=1 WHERE name=$2 AND processed_at IS NULL",
                    &[&now_text(), &name],
                )?;
                if !marked {
                    return Ok(()); // 别的执行者已处理过这张
                }
                add_flag(tx, submission.id, submission.device_id, FLAG_FORMAT_PENDING_REVIEW, &undecodable_detail(is_plate))?;
                if is_plate {
                    tx.execute("UPDATE submissions SET evidence_level=$1 WHERE plate_file=$2", &[&EVIDENCE_NEEDS_REVIEW, &name])?;
                }
                Ok(())
            });
        }
    };
    // ---- 重活：写事务之外
    let sha = photo::sha256_hex(&data);
    let average_hash = decoded.average_hash;
    let exif = photo::exif_taken_at(&data);
    let exif_text = exif.map(|t| moment_text(&t));
    let ocr_code = if is_plate { read_code(&data) } else { None };
    let work = decoded.work_copy;
    let work_file = work_path(config, &photo_row.partition, &name);
    if let Some(parent) = work_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 工作副本按固定路径覆盖写，重跑无害；写在事务之外，事务失败时下次重做照样覆盖
    std::fs::write(&work_file, &work)?;
    let received_at = parse_moment(&submission.received_at).ok_or_else(|| anyhow::anyhow!("收到时间无法解析"))?;
    let work_bytes = work.len() as i64;
    run_in_write_tx(client, task, executor, "照片处理", |tx| {
        lock_device(tx, submission.device_id)?;
        let marked =
            update_one(tx, "UPDATE photo_files SET processed_at=$1, work_bytes=$2 WHERE name=$3 AND processed_at IS NULL", &[&now_text(), &work_bytes, &name])?;
        if !marked {
            return Ok(()); // 别的执行者已处理过这张
        }
        // 查重先于写入本张指纹：只比历史。锁住设备之后再查，同设备并行处理的照片也互相看得见（见模块说明）
        let history: Vec<HistoryRow> = if is_plate {
            tx.query(
                "SELECT sha256, average_hash, biz_date, shift_key FROM fingerprints.photo_fingerprints WHERE device_id=$1 AND kind='plate' \
                 AND photo_name<>$2 AND NOT (biz_date=$3 AND shift_key=$4) ORDER BY received_at COLLATE \"C\" DESC",
                &[&submission.device_id, &name, &submission.biz_date, &submission.shift_key],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect()
        } else {
            Vec::new()
        };
        tx.execute(
            "INSERT INTO fingerprints.photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, \
             shift_key, received_at, exif_taken_at, sha256, average_hash, recorded_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) \
             ON CONFLICT (photo_name) DO UPDATE SET kind=EXCLUDED.kind, device_id=EXCLUDED.device_id, device_code=EXCLUDED.device_code, \
             submission_id=EXCLUDED.submission_id, submission_uuid=EXCLUDED.submission_uuid, biz_date=EXCLUDED.biz_date, shift_key=EXCLUDED.shift_key, \
             received_at=EXCLUDED.received_at, exif_taken_at=EXCLUDED.exif_taken_at, sha256=EXCLUDED.sha256, average_hash=EXCLUDED.average_hash, \
             recorded_at=EXCLUDED.recorded_at",
            &[
                &name,
                &photo_row.kind,
                &submission.device_id,
                &submission.device_code,
                &submission.id,
                &submission.uuid,
                &submission.biz_date,
                &submission.shift_key,
                &submission.received_at,
                &exif_text,
                &sha,
                &average_hash,
                &now_text(),
            ],
        )?;
        if is_plate {
            // ① 铭牌编号 OCR 结论（含铭牌损毁豁免期，#11 第 6 条；引擎未接入时 ocr_code 恒为 None，不标红）
            let target = crate::plate_waivers::PlateTarget {
                submission_id: submission.id,
                device_id: submission.device_id,
                device_code: &submission.device_code,
                plate_file: &name,
            };
            let needs_review = crate::plate_waivers::pg::check_plate_code(tx, &target, ocr_code.as_deref(), &received_at)?;
            // ②③ 指纹查重与 EXIF 时间
            let (evidence, flags) = plate_verdict(&sha, &average_hash, exif, received_at, &history, needs_review);
            for (kind, detail) in &flags {
                add_flag(tx, submission.id, submission.device_id, kind, detail)?;
            }
            tx.execute(
                "UPDATE submissions SET plate_sha256=$1, plate_average_hash=$2, plate_exif_at=$3, evidence_level=$4 WHERE plate_file=$5",
                &[&sha, &average_hash, &exif_text, &evidence, &name],
            )?;
        }
        Ok(())
    })
}

/// 页面看照片：只给工作副本，从不回退给原图（工单 #55，见 [`PhotoView`]）。返回（看图结果, 设备号）；没登记返回 None。
pub fn read_for_view(config: &MainConfig, db: &mut impl GenericClient, name: &str) -> anyhow::Result<Option<(PhotoView, i64)>> {
    let Some(entry) = entry_of(db, name)? else { return Ok(None) };
    Ok(Some((view_of(config, &entry, name), entry.device_id)))
}

/// 下载原图（工单 #55 第 2 条，见 [`OriginalFile`]）。返回（原图结果, 设备号）；没登记返回 None。
/// 只读：权限（`download_original_photos`）、查看范围与每次下载的操作留痕由调用方（页面）负责。
pub fn read_original(config: &MainConfig, db: &mut impl GenericClient, name: &str) -> anyhow::Result<Option<(OriginalFile, i64)>> {
    let Some(entry) = entry_of(db, name)? else { return Ok(None) };
    Ok(Some((original_of(config, &entry.partition, name), entry.device_id)))
}

fn entry_of(db: &mut impl GenericClient, name: &str) -> anyhow::Result<Option<PhotoEntry>> {
    let Some(row) = db.query_opt("SELECT partition, device_id, processed_at IS NOT NULL, format_pending_review FROM photo_files WHERE name=$1", &[&name])?
    else {
        return Ok(None);
    };
    Ok(Some(PhotoEntry { partition: row.try_get(0)?, device_id: row.try_get(1)?, processed: row.try_get(2)?, pending_review: row.try_get::<_, i64>(3)? != 0 }))
}

#[cfg(test)]
mod tests;
