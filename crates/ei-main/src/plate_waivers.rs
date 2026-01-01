//! 铭牌损毁临时豁免期与铭牌编号 OCR 结论处理（主系统，内网；#11 第 6 条，关联 业务规格 第 2 条到场校验）。
//!
//! 在双端架构里的位置：照片车道的铭牌照事后校验（photos::process_photo）在拿到铭牌编号 OCR 结论后调本模块的
//! `check_plate_code`：设备处在豁免期内、OCR 读不清编号时，降级为记录上的提示，不标红；其他校验（指纹查重、EXIF 时间、
//! 读出的是别的设备编号 = 错拍他机）照旧。豁免由事业部设备员（本事业部）或设备部门在设备详情页设定（权限 set_plate_waiver）。
//! 与 Python main/plate_waivers.py、main/ferry_import.py 的 _check_plate_code 同口径。
//!
//! 口径：
//!   - 单台设备设定，必须写原因；期限 1–7 天（上限 PLATE_WAIVER_MAX_DAYS），自设定时刻起算；
//!   - 到期自动恢复：判断「是否在豁免期」只看起止时刻，到点即失效，不依赖任何后台动作；后台进程另外定时把
//!     到期的豁免补记一笔「到期自动恢复」留痕（expire_due_waivers，挂在 worker::periodic），设备详情页随时可见；
//!   - 可提前撤销（写说明、留痕）；同一台设备同一时刻只许有一个生效中的豁免；
//!   - 判断用记录的服务器收到时间（业务规格 第 2 条：服务器时间为权威），不用照片处理任务跑的时刻——积压晚处理不影响结论。
//!   - OCR 引擎不接入（#11 裁定③）：photos::read_plate_code 恒返回「未运行」，本模块的结论处理因此休眠；
//!     处理逻辑按「读对 / 读不清 / 读成别的编号」三种结论写好，并用替身识别函数测过（tests_pilot.rs）。

use crate::devices::Device;
use crate::store::{FLAG_PLATE_OTHER_DEVICE, FLAG_PLATE_UNREADABLE, add_flag, audit, now_text};
use chrono::{Duration, Timelike};
use ei_core::calendar::{FactoryTime, moment_text, parse_moment};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

/// #11 第 6 条：豁免上限 7 天（铭牌补做/重新张贴一般一周内能办完）。
pub const PLATE_WAIVER_MAX_DAYS: i64 = 7;
/// 原因与撤销说明的字数上限（与其他留痕说明同一上限）。
pub const WAIVER_REASON_MAX_CHARS: usize = 200;
/// 结束方式：到期后由后台补记。
pub const END_EXPIRED: &str = "到期自动恢复";
/// 结束方式：设定人提前撤销。
pub const END_REVOKED: &str = "提前撤销";
/// 后台补记留痕的操作人。
pub const SYSTEM_ACTOR: &str = "系统";

/// 一条豁免（设备详情页展示用）。
#[derive(Debug, Clone, Serialize)]
pub struct Waiver {
    /// 豁免行号
    pub id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 起止时刻（厂区时区文本）
    pub starts_at: String,
    /// 止
    pub ends_at: String,
    /// 铭牌损毁情况
    pub reason: String,
    /// 设定人与时刻
    pub set_by: String,
    /// 设定时刻
    pub set_at: String,
    /// 结束留痕时刻（为空 = 尚未登记结束）
    pub ended_at: Option<String>,
    /// 到期自动恢复 / 提前撤销
    pub end_kind: Option<String>,
    /// 结束操作人
    pub ended_by: Option<String>,
    /// 撤销说明
    pub end_note: Option<String>,
}

fn waiver_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Waiver> {
    Ok(Waiver {
        id: row.get("id")?,
        device_id: row.get("device_id")?,
        starts_at: row.get("starts_at")?,
        ends_at: row.get("ends_at")?,
        reason: row.get("reason")?,
        set_by: row.get("set_by")?,
        set_at: row.get("set_at")?,
        ended_at: row.get("ended_at")?,
        end_kind: row.get("end_kind")?,
        ended_by: row.get("ended_by")?,
        end_note: row.get("end_note")?,
    })
}

fn moment_of(text: &str) -> Option<FactoryTime> {
    parse_moment(text)
}

/// 页面上显示的「月-日 时:分」。
fn short(text: &str) -> String {
    moment_of(text).map(|m| m.format("%m-%d %H:%M").to_string()).unwrap_or_else(|| text.to_string())
}

/// 某设备的全部豁免（新的在前，设备详情页展示）。
pub fn waivers_of(connection: &Connection, device_id: i64) -> rusqlite::Result<Vec<Waiver>> {
    let mut statement = connection.prepare("SELECT * FROM plate_waivers WHERE device_id=? ORDER BY id DESC")?;
    statement.query_map([device_id], waiver_from_row)?.collect()
}

/// moment 时刻生效中的豁免（起 ≤ moment < 止，且没在 moment 之前被提前撤销），没有返回 None。
pub fn active_waiver(connection: &Connection, device_id: i64, moment: &FactoryTime) -> rusqlite::Result<Option<Waiver>> {
    for waiver in waivers_of(connection, device_id)? {
        let (Some(starts), Some(ends)) = (moment_of(&waiver.starts_at), moment_of(&waiver.ends_at)) else { continue };
        if !(starts <= *moment && *moment < ends) {
            continue;
        }
        let revoked_before = waiver.end_kind.as_deref() == Some(END_REVOKED)
            && waiver.ended_at.as_deref().and_then(moment_of).is_some_and(|ended| ended <= *moment);
        if revoked_before {
            continue;
        }
        return Ok(Some(waiver));
    }
    Ok(None)
}

/// 设定铭牌损毁豁免期，返回豁免行 id。不合要求返回 Err（文字给页面当场显示）。调用方提交。
pub fn set_waiver(connection: &Connection, device: &Device, days: i64, reason: &str, actor: &str, now: &FactoryTime) -> anyhow::Result<i64> {
    let reason: String = reason.trim().chars().take(WAIVER_REASON_MAX_CHARS).collect();
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不需要设铭牌豁免");
    anyhow::ensure!((1..=PLATE_WAIVER_MAX_DAYS).contains(&days), "豁免天数只能是 1–{PLATE_WAIVER_MAX_DAYS} 天");
    anyhow::ensure!(!reason.is_empty(), "请写明铭牌损毁情况（如「铭牌被油污覆盖、字迹不清，已报补做」）");
    anyhow::ensure!(active_waiver(connection, device.id, now)?.is_none(), "这台设备已有生效中的铭牌豁免；要改期限请先撤销再重设");
    let starts = now.with_nanosecond(0).unwrap_or(*now);
    let ends = starts + Duration::days(days);
    connection.execute(
        "INSERT INTO plate_waivers(device_id, starts_at, ends_at, reason, set_by, set_at) VALUES (?,?,?,?,?,?)",
        params![device.id, moment_text(&starts), moment_text(&ends), reason, actor, now_text()],
    )?;
    let waiver_id = connection.last_insert_rowid();
    audit(
        connection,
        actor,
        "设铭牌损毁豁免期",
        &format!(
            "{}（device_id={}）{} 起 {days} 天，至 {}：{reason}；期间铭牌编号读不清只提示不标红，其他校验照旧",
            device.code,
            device.id,
            starts.format("%m-%d %H:%M"),
            ends.format("%m-%d %H:%M")
        ),
    )?;
    Ok(waiver_id)
}

/// 提前撤销生效中的豁免（写说明、留痕）。调用方提交。
pub fn revoke_waiver(connection: &Connection, device: &Device, waiver_id: i64, actor: &str, note: &str, now: &FactoryTime) -> anyhow::Result<()> {
    let note: String = note.trim().chars().take(WAIVER_REASON_MAX_CHARS).collect();
    let waiver = connection
        .query_row("SELECT * FROM plate_waivers WHERE id=? AND device_id=?", params![waiver_id, device.id], waiver_from_row)
        .optional()?;
    let still_running = waiver
        .as_ref()
        .is_some_and(|w| w.ended_at.is_none() && moment_of(&w.ends_at).is_some_and(|ends| ends > *now));
    anyhow::ensure!(still_running, "这条豁免已结束，不需要撤销");
    anyhow::ensure!(!note.is_empty(), "请写明撤销原因（如「铭牌已补做」）");
    let ended = now.with_nanosecond(0).unwrap_or(*now);
    connection.execute(
        "UPDATE plate_waivers SET ended_at=?, end_kind=?, ended_by=?, end_note=? WHERE id=?",
        params![moment_text(&ended), END_REVOKED, actor, note, waiver_id],
    )?;
    audit(connection, actor, "撤销铭牌损毁豁免期", &format!("{}（device_id={}）：{note}", device.code, device.id))?;
    Ok(())
}

/// 把已到期、还没登记结束的豁免补记「到期自动恢复」留痕，返回条数（后台进程定时调用，worker::periodic）。调用方提交。
///
/// 豁免是否生效只看起止时刻（见模块说明），这里只补留痕，晚补几分钟不影响任何判定。
pub fn expire_due_waivers(connection: &Connection, now: &FactoryTime) -> rusqlite::Result<usize> {
    let due: Vec<(i64, i64, String, String)> = {
        let mut statement = connection.prepare(
            "SELECT w.id, w.device_id, w.ends_at, d.code FROM plate_waivers w JOIN devices d ON d.id=w.device_id WHERE w.ended_at IS NULL",
        )?;
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?.collect::<Result<_, _>>()?
    };
    let mut count = 0;
    for (waiver_id, device_id, ends_at, code) in due {
        if moment_of(&ends_at).is_none_or(|ends| ends > *now) {
            continue;
        }
        // 结束时刻记豁免本来的止期（不是补记的这一刻），设备详情页看到的就是实际失效时刻
        let changed = connection.execute(
            "UPDATE plate_waivers SET ended_at=?, end_kind=?, ended_by=? WHERE id=? AND ended_at IS NULL",
            params![ends_at, END_EXPIRED, SYSTEM_ACTOR, waiver_id],
        )?;
        if changed == 0 {
            continue;
        }
        audit(
            connection,
            SYSTEM_ACTOR,
            "铭牌损毁豁免期到期",
            &format!("{code}（device_id={device_id}）的豁免于 {} 到期，已自动恢复：铭牌编号读不清重新按标红处理", short(&ends_at)),
        )?;
        count += 1;
    }
    Ok(count)
}

/// 铭牌编号核对要用到的那条提交。
pub struct PlateTarget<'a> {
    /// 提交行号
    pub submission_id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 二维码对应的设备编号
    pub device_code: &'a str,
    /// 铭牌照文件名（沿用同一张铭牌照的后续版本一并提示）
    pub plate_file: &'a str,
}

/// 编号比对前去空白、统一大写（OCR 常把空格、大小写认得不稳）。
pub fn normalized_code(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_uppercase()
}

/// 铭牌编号 OCR 结论处理（业务规格 第 2 条：读对 = 通过；读不清 = 照常提交、进待复核；读成别的编号 = 标红），
/// 返回是否需要复核。`ocr_code`：None = OCR 没运行（引擎未接入，#11 裁定③）；Some("") = 读不清；Some(编号) = 读出的编号。
///
/// #11 第 6 条：设备处在铭牌损毁豁免期内（按记录的服务器收到时刻判断）时，「读不清」降级为记录上的提示、不标红；
/// 读成别的编号（疑似错拍他机，高危）不在豁免之列，照常标红。
pub fn check_plate_code(connection: &Connection, target: &PlateTarget<'_>, ocr_code: Option<&str>, received_at: &FactoryTime) -> rusqlite::Result<bool> {
    let Some(ocr_code) = ocr_code else { return Ok(false) };
    if ocr_code.trim().is_empty() {
        if let Some(waiver) = active_waiver(connection, target.device_id, received_at)? {
            connection.execute(
                "UPDATE submissions SET plate_hint=? WHERE plate_file=?",
                params![
                    format!(
                        "铭牌编号读不清：设备处在铭牌损毁豁免期（至 {}，{}），按豁免只提示、不标红",
                        moment_of(&waiver.ends_at).map(|m| m.format("%Y-%m-%d %H:%M").to_string()).unwrap_or(waiver.ends_at.clone()),
                        waiver.reason
                    ),
                    target.plate_file
                ],
            )?;
            return Ok(false);
        }
        add_flag(connection, target.submission_id, target.device_id, FLAG_PLATE_UNREADABLE, "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对")?;
        return Ok(true);
    }
    if normalized_code(ocr_code) != normalized_code(target.device_code) {
        add_flag(
            connection,
            target.submission_id,
            target.device_id,
            FLAG_PLATE_OTHER_DEVICE,
            &format!("铭牌照片上读出的编号是「{ocr_code}」，与二维码对应的设备 {} 不符（疑似错拍他机）", target.device_code),
        )?;
        return Ok(true);
    }
    Ok(false)
}
