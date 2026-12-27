//! 铭牌损毁临时豁免期的 PostgreSQL 版（工单 #42）：豁免的读、设、撤销、到期补记与铭牌编号 OCR 结论处理。
//!
//! 口径见上一级 `crate::plate_waivers`：常量、检查、挑生效中的豁免、留痕与提示文字全用上一级的，这里只换读写库的写法。
//! 读函数收 `GenericClient`；写函数只收 `postgres::Transaction`，在 `crate::pg::write_tx` 的事务体里调用（`expire_due_waivers` 自己开短事务）。
//!
//! 并发口径（写操作规矩三、四）：
//!   - 设定是「先查有没有生效中的再插」：进门先锁设备（`lock_device`），同一台设备的两次设定排队，不会各插一条；
//!   - 撤销是带条件的更新（`WHERE … ended_at IS NULL`）：两人同时撤销同一条，只有一个改得动，另一个得到「已结束」；
//!   - 到期补记：事务外先查出到期的，按设备号升序分小批，每批一个短事务（先按升序锁齐本批设备，再逐条条件更新），
//!     与同设备的撤销互不重复登记结束。

use super::{
    ALREADY_ACTIVE, ALREADY_ENDED, END_EXPIRED, END_REVOKED, PlateTarget, SYSTEM_ACTOR, UNREADABLE_DETAIL, Waiver, checked_new_waiver, clip_note,
    expired_detail, is_due, normalized_code, other_device_detail, pick_active, revoke_detail, set_detail, waiver_hint, waiver_span,
};
use crate::devices::Device;
use crate::pg::{lock_device, lock_devices, update_one, write_tx};
use crate::store::pg::{add_flag, audit};
use crate::store::{FLAG_PLATE_OTHER_DEVICE, FLAG_PLATE_UNREADABLE, now_text};
use ei_core::calendar::{FactoryTime, moment_text};
use postgres::{Client, GenericClient, Row, Transaction};

/// 到期补记每批最多几条（每批一个短事务）。
pub const EXPIRE_BATCH: usize = 50;

const COLUMNS: &str = "id, device_id, starts_at, ends_at, reason, set_by, set_at, ended_at, end_kind, ended_by, end_note";

fn waiver_from_row(row: &Row) -> Waiver {
    Waiver {
        id: row.get("id"),
        device_id: row.get("device_id"),
        starts_at: row.get("starts_at"),
        ends_at: row.get("ends_at"),
        reason: row.get("reason"),
        set_by: row.get("set_by"),
        set_at: row.get("set_at"),
        ended_at: row.get("ended_at"),
        end_kind: row.get("end_kind"),
        ended_by: row.get("ended_by"),
        end_note: row.get("end_note"),
    }
}

/// 某设备的全部豁免（新的在前，设备详情页展示）。
pub fn waivers_of(db: &mut impl GenericClient, device_id: i64) -> anyhow::Result<Vec<Waiver>> {
    Ok(db.query(&format!("SELECT {COLUMNS} FROM plate_waivers WHERE device_id=$1 ORDER BY id DESC"), &[&device_id])?.iter().map(waiver_from_row).collect())
}

/// moment 时刻生效中的豁免（起 ≤ moment < 止，且没在 moment 之前被提前撤销），没有返回 None。
pub fn active_waiver(db: &mut impl GenericClient, device_id: i64, moment: &FactoryTime) -> anyhow::Result<Option<Waiver>> {
    Ok(pick_active(waivers_of(db, device_id)?, moment))
}

/// 设定铭牌损毁豁免期，返回豁免行 id。不合要求返回 Err（文字给页面当场显示）。进门先锁设备（见模块说明）。
pub fn set_waiver(tx: &mut Transaction<'_>, device: &Device, days: i64, reason: &str, actor: &str, now: &FactoryTime) -> anyhow::Result<i64> {
    let reason = checked_new_waiver(device, days, reason)?;
    lock_device(tx, device.id)?;
    anyhow::ensure!(active_waiver(tx, device.id, now)?.is_none(), ALREADY_ACTIVE);
    let (starts, ends) = waiver_span(now, days);
    let waiver_id: i64 = tx
        .query_one(
            "INSERT INTO plate_waivers(device_id, starts_at, ends_at, reason, set_by, set_at) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
            &[&device.id, &moment_text(&starts), &moment_text(&ends), &reason, &actor, &now_text()],
        )?
        .get(0);
    audit(tx, actor, "设铭牌损毁豁免期", &set_detail(device, &starts, &ends, days, &reason))?;
    Ok(waiver_id)
}

/// 提前撤销生效中的豁免（写说明、留痕）。止期是设定时定死的，先读出来判断；「还没结束」靠条件更新（`ended_at IS NULL`）判，
/// 两人同时撤销只有一个改得动。
pub fn revoke_waiver(tx: &mut Transaction<'_>, device: &Device, waiver_id: i64, actor: &str, note: &str, now: &FactoryTime) -> anyhow::Result<()> {
    let note = clip_note(note);
    lock_device(tx, device.id)?;
    let waiver =
        tx.query_opt(&format!("SELECT {COLUMNS} FROM plate_waivers WHERE id=$1 AND device_id=$2"), &[&waiver_id, &device.id])?.map(|row| waiver_from_row(&row));
    anyhow::ensure!(super::still_running(waiver.as_ref(), now), ALREADY_ENDED);
    anyhow::ensure!(!note.is_empty(), "请写明撤销原因（如「铭牌已补做」）");
    let ended = moment_text(&waiver_span(now, 0).0);
    let revoked = update_one(
        tx,
        "UPDATE plate_waivers SET ended_at=$1, end_kind=$2, ended_by=$3, end_note=$4 WHERE id=$5 AND device_id=$6 AND ended_at IS NULL",
        &[&ended, &END_REVOKED, &actor, &note, &waiver_id, &device.id],
    )?;
    anyhow::ensure!(revoked, ALREADY_ENDED);
    audit(tx, actor, "撤销铭牌损毁豁免期", &revoke_detail(device, &note))?;
    Ok(())
}

/// 把已到期、还没登记结束的豁免补记「到期自动恢复」留痕，返回条数（后台进程定时调用）。
///
/// 事务外先查出没登记结束的、在 Rust 里按止期挑出到期的；按设备号升序分小批（每批至多 [`EXPIRE_BATCH`] 条），
/// 每批一个短写事务：先按升序锁齐本批设备，再逐条条件更新（`ended_at IS NULL`），改到了才写留痕。
pub fn expire_due_waivers(client: &mut Client, now: &FactoryTime) -> anyhow::Result<usize> {
    let mut due: Vec<(i64, i64, String, String)> = client
        .query("SELECT w.id, w.device_id, w.ends_at, d.code FROM plate_waivers w JOIN devices d ON d.id=w.device_id WHERE w.ended_at IS NULL", &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .filter(|(_, _, ends_at, _): &(i64, i64, String, String)| is_due(ends_at, now))
        .collect();
    due.sort_by_key(|(waiver_id, device_id, ..)| (*device_id, *waiver_id));
    let mut count = 0;
    for batch in due.chunks(EXPIRE_BATCH) {
        let device_ids: Vec<i64> = batch.iter().map(|(_, device_id, ..)| *device_id).collect();
        count += write_tx(client, "铭牌豁免到期补记", |tx| {
            lock_devices(tx, &device_ids)?;
            let mut done = 0;
            for (waiver_id, device_id, ends_at, code) in batch {
                // 结束时刻记豁免本来的止期（不是补记的这一刻），设备详情页看到的就是实际失效时刻
                let changed = update_one(
                    tx,
                    "UPDATE plate_waivers SET ended_at=$1, end_kind=$2, ended_by=$3 WHERE id=$4 AND ended_at IS NULL",
                    &[ends_at, &END_EXPIRED, &SYSTEM_ACTOR, waiver_id],
                )?;
                if changed {
                    audit(tx, SYSTEM_ACTOR, "铭牌损毁豁免期到期", &expired_detail(code, *device_id, ends_at))?;
                    done += 1;
                }
            }
            Ok(done)
        })?;
    }
    Ok(count)
}

/// 铭牌编号 OCR 结论处理（业务规格 第 2 条：读对 = 通过；读不清 = 照常提交、进待复核；读成别的编号 = 标红），
/// 返回是否需要复核。`ocr_code`：None = OCR 没运行（引擎未接入，#11 裁定③）；Some("") = 读不清；Some(编号) = 读出的编号。
///
/// #11 第 6 条：设备处在铭牌损毁豁免期内（按记录的服务器收到时刻判断）时，「读不清」降级为记录上的提示、不标红；
/// 读成别的编号（疑似错拍他机，高危）不在豁免之列，照常标红。
///
/// 在照片处理的写事务里调用，
/// 调用方已锁住这台设备。
pub fn check_plate_code(tx: &mut Transaction<'_>, target: &PlateTarget<'_>, ocr_code: Option<&str>, received_at: &FactoryTime) -> anyhow::Result<bool> {
    let Some(ocr_code) = ocr_code else { return Ok(false) };
    if ocr_code.trim().is_empty() {
        if let Some(waiver) = active_waiver(tx, target.device_id, received_at)? {
            tx.execute("UPDATE submissions SET plate_hint=$1 WHERE plate_file=$2", &[&waiver_hint(&waiver), &target.plate_file])?;
            return Ok(false);
        }
        add_flag(tx, target.submission_id, target.device_id, FLAG_PLATE_UNREADABLE, UNREADABLE_DETAIL)?;
        return Ok(true);
    }
    if normalized_code(ocr_code) != normalized_code(target.device_code) {
        add_flag(tx, target.submission_id, target.device_id, FLAG_PLATE_OTHER_DEVICE, &other_device_detail(ocr_code, target.device_code))?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests;
