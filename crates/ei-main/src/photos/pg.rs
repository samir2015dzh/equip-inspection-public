//! 照片登记与照片处理任务的 PostgreSQL 版（工单 #42）。
//!
//! 口径见上一级 `crate::photos`：路径、证据等级、查重与 EXIF 校验的纯计算（`plate_verdict`）、标红说明全用上一级的；
//! 原图归档/删除、看图的文件读取等纯文件函数不碰库，直接用上一级的（`archive_original`、`discard_original`、`original_path`、`work_path`）。
//! 铭牌编号 OCR 结论处理用 `crate::plate_waivers::pg::check_plate_code`。
//!
//! 并发口径两处：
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
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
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
    let data = std::fs::read(original_path(config, &photo_row.partition, &name))
        // 系统错误原样留在错误链里：磁盘出错、没权限是环境故障，过一会儿自动再试，不能占这条任务的重试次数（工单 #99）
        .map_err(|e| anyhow::Error::from(e).context(format!("原图 {name} 从归档区读不出来")))?;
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
    // 工作副本按固定路径覆盖写，重跑无害；写在事务之外，事务失败时下次重做照样覆盖。
    // 工单 #75：文件与所在目录都落盘之后才开下面标「已处理」的事务——标了已处理就不会再重做，
    // 那之后宿主机断电，压缩副本若还只在系统缓存里，页面与接口就再也拿不到这张图的副本。
    let work_dir = work_file.parent().ok_or_else(|| anyhow::anyhow!("工作副本路径没有上级目录：{}", work_file.display()))?;
    crate::durable_fs::create_dir_durably(work_dir)?;
    crate::durable_fs::write_durably(&work_file, &work, false)?;
    crate::durable_fs::sync_dir(work_dir)?;
    let received_at = parse_moment(&submission.received_at).ok_or_else(|| anyhow::anyhow!("收到时间无法解析"))?;
    let work_bytes = work.len() as i64;
    run_in_write_tx(client, task, executor, "照片处理", |tx| {
        lock_device(tx, submission.device_id)?;
        let marked =
            update_one(tx, "UPDATE photo_files SET processed_at=$1, work_bytes=$2 WHERE name=$3 AND processed_at IS NULL", &[&now_text(), &work_bytes, &name])?;
        if !marked {
            return Ok(()); // 别的执行者已处理过这张
        }
        // 查重先于写入本张指纹：只比历史。锁住设备之后再查，同设备并行处理的照片也互相看得见（见模块说明）。
        // 一模一样的排在相似的前面（工单 #99）：同一台设备的铭牌照本来就彼此相似，只按时间取最近一张像的，
        // 会把更早那张一模一样的（高危：拿旧照片充数）报成普通的「相似」。
        // 一台设备三年攒下三千多张指纹，在库里比完只取这一张：锁设备期间不把全部历史搬过来
        let history: Vec<HistoryRow> = if is_plate {
            tx.query(
                "SELECT sha256, average_hash, biz_date, shift_key FROM fingerprints.photo_fingerprints WHERE device_id=$1 AND kind='plate' \
                 AND photo_name<>$2 AND NOT (biz_date=$3 AND shift_key=$4) \
                 AND (sha256=$5 OR CASE WHEN length(average_hash)=16 AND length($6)=16 \
                      THEN bit_count(('x'||average_hash)::bit(64) # ('x'||$6)::bit(64)) <= $7 ELSE FALSE END) \
                 ORDER BY (sha256=$5) DESC, received_at DESC LIMIT 1",
                &[
                    &submission.device_id,
                    &name,
                    &submission.biz_date,
                    &submission.shift_key,
                    &sha,
                    &average_hash,
                    &i64::from(super::DUPLICATE_PHOTO_MAX_HASH_DISTANCE),
                ],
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

// ---------------------------------------------------------------------------------------------
// 照片归属：看图入口核对「这张照片在不在来人的范围里」时的取数（工单 #70①）
// ---------------------------------------------------------------------------------------------
//
// 照片本身不存事业部，归属跟着点检记录走（#4 第 8 条：记录生成时固化事业部，不随调拨漂移）。两个看图入口的取数都从
// 照片登记表 photo_files 按照片名（主键）进门、落到登记它的那条记录上，不再去点检项表里按 `fault_files LIKE '%名字%'` 整表找
// （工单 #70①：三年规模下点检项表约 1.4 GB，原先只读接口每开一张照片读一遍）。
//
// 两个入口认的是同一批记录——【引用这张照片的记录】：登记它的那条，加上同班沿用了它的其他版本（项目方 2026-12-24 定：
// 网页向只读接口看齐。此前网页只认登记照片的那一条，设备在同班两版之间被调拨时，调入事业部的设备员看得到后一版记录、
// 点开它沿用的照片却是 404）。两个入口的差别只剩各自的范围判断方式，与各自看记录时一致：
//   - 网页（`web::pages::photo_visible`）：取出这批记录固化的事业部（[`referencing_record_divisions`]），任一个在账号范围内即可见，
//     范围判断含「调拨前历史授权」（`pilot::pg::record_visible`）；
//   - 只读接口（`api::pg::photo`）：任一条记录的固化事业部在令牌范围内即可（[`referenced_within_scope`]）。
//     只读接口全线按记录固化事业部过滤、没有「调拨前历史授权」这一层（`Scope::pg_filter`），照片与它一致。

/// 引用这张照片的各条记录固化的事业部（去重）：登记它的那条记录，加上与之同设备、同业务日、同班次且沿用了它的其他版本
/// （为什么只看本班，见 [`referenced_within_scope_query`]）。照片没登记、或登记它的记录已不在（试运行清理、到期清理）时为空。
/// 网页看图用（#4 第 8 条：照片跟着记录的固化归属走）。只读，从照片登记表主键进门。
pub fn referencing_record_divisions(db: &mut impl GenericClient, name: &str) -> anyhow::Result<Vec<String>> {
    db.query(
        "SELECT DISTINCT s.division FROM photo_files p \
         JOIN submissions registered ON registered.id=p.submission_id \
         JOIN submissions s ON s.device_id=registered.device_id AND s.biz_date=registered.biz_date AND s.shift_key=registered.shift_key \
         WHERE p.name=$1 \
         AND (s.id=registered.id OR s.plate_file=$1 OR (SELECT bool_or(i.fault_files LIKE $2) FROM submission_items i WHERE i.submission_id=s.id)) \
         ORDER BY s.division",
        // 故障照文件名在逐项结果里存成 JSON 数组文本，带引号匹配整个名字（同 [`referenced_within_scope_query`]）
        &[&name, &format!("%\"{name}\"%")],
    )?
    .iter()
    .map(|row| Ok(row.try_get(0)?))
    .collect()
}

/// 「引用这张照片、固化事业部在 scope 范围内的记录存在吗」的查询语句与参数（只读接口用，见 [`referenced_within_scope`]）。
///
/// 引用一张照片的记录只可能是：登记它的那条，以及与它同设备、同业务日、同班次的其他版本——铭牌照沿用本班首次提交的
/// （#4 第 9 条）、故障照沿用上一版的（#4 第 2 条①）、同班首版晚到回补（#27⑤）、后台更正与期后修订照抄底版，都不出本班。
/// 所以从照片登记表找到登记它的记录，再只看本班这几个版本（`idx_submissions_shift`）和它们的点检项
/// （`idx_items_submission_item`）就够了，结果与原先「全表找引用它的记录」相同（用例 `t70_1_照片归属新旧写法对拍` 守着）。
/// 「本版任一项的故障照里有它」写成 `(SELECT bool_or(…))`，不写 `EXISTS`：放在 OR 里的 EXISTS，规划器可以改成「先整表扫一遍
/// 点检项、凡是含这个文件名的都记下来，再去对」（hashed SubPlan），表小、统计信息旧的时候 PostgreSQL 18 真这么选过；
/// 聚合子查询没有这条改法，只能逐版按索引取本版那十来项，哪个版本的规划器都一样。
/// 照片名进门前已按 32 位十六进制 + 扩展名校验过（`api::valid_photo_name`），不含 LIKE 通配符。
pub(crate) fn referenced_within_scope_query(name: &str, scope: &Scope) -> (String, SqlArgs) {
    let mut args = SqlArgs::new();
    let plate = args.push(name.to_string());
    // 故障照文件名在逐项结果里存成 JSON 数组文本（如 ["a.jpg","b.jpg"]），带引号匹配整个名字
    let fault = args.push(format!("%\"{name}\"%"));
    let within_scope = scope.pg_filter("s.division", &mut args);
    let sql = format!(
        "SELECT EXISTS(SELECT 1 FROM photo_files p \
         JOIN submissions registered ON registered.id=p.submission_id \
         JOIN submissions s ON s.device_id=registered.device_id AND s.biz_date=registered.biz_date AND s.shift_key=registered.shift_key \
         WHERE p.name={plate} \
         AND (s.plate_file={plate} OR (SELECT bool_or(i.fault_files LIKE {fault}) FROM submission_items i WHERE i.submission_id=s.id)){within_scope})"
    );
    (sql, args)
}

/// 这张照片是否挂在 scope 范围内的记录上（铭牌照，或任一点检项的故障照；记录的事业部取生成时固化的）。只读接口开照片用。
pub fn referenced_within_scope(db: &mut impl GenericClient, name: &str, scope: &Scope) -> anyhow::Result<bool> {
    let (sql, args) = referenced_within_scope_query(name, scope);
    Ok(db.query_one(&sql, &args.as_params())?.try_get(0)?)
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
