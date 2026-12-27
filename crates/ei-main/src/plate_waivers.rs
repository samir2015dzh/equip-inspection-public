//! 铭牌损毁临时豁免期与铭牌编号 OCR 结论处理（主系统，内网；#11 第 6 条，关联 业务规格 第 2 条到场校验）。
//!
//! 在双端架构里的位置：照片车道的铭牌照事后校验（photos::process_photo）在拿到铭牌编号 OCR 结论后调本模块的
//! `check_plate_code`：设备处在豁免期内、OCR 读不清编号时，降级为记录上的提示，不标红；其他校验（指纹查重、EXIF 时间、
//! 读出的是别的设备编号 = 错拍他机）照旧。豁免由事业部设备员（本事业部）或设备部门在设备详情页设定（权限 set_plate_waiver）。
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
use chrono::{Duration, Timelike};
use ei_core::calendar::{FactoryTime, parse_moment};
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

fn moment_of(text: &str) -> Option<FactoryTime> {
    parse_moment(text)
}

/// 页面上显示的「月-日 时:分」。
fn short(text: &str) -> String {
    moment_of(text).map(|m| m.format("%m-%d %H:%M").to_string()).unwrap_or_else(|| text.to_string())
}

/// 从一台设备的豁免（新的在前）里挑出 moment 时刻生效中的那条（纯计算）。
fn pick_active(waivers: Vec<Waiver>, moment: &FactoryTime) -> Option<Waiver> {
    for waiver in waivers {
        let (Some(starts), Some(ends)) = (moment_of(&waiver.starts_at), moment_of(&waiver.ends_at)) else { continue };
        if !(starts <= *moment && *moment < ends) {
            continue;
        }
        let revoked_before =
            waiver.end_kind.as_deref() == Some(END_REVOKED) && waiver.ended_at.as_deref().and_then(moment_of).is_some_and(|ended| ended <= *moment);
        if revoked_before {
            continue;
        }
        return Some(waiver);
    }
    None
}

/// 原因、撤销说明：去首尾空白、截到字数上限。
fn clip_note(text: &str) -> String {
    text.trim().chars().take(WAIVER_REASON_MAX_CHARS).collect()
}

/// 设定前的检查（不含「已有生效中的豁免」，那一条要查库），返回整理好的原因。
fn checked_new_waiver(device: &Device, days: i64, reason: &str) -> anyhow::Result<String> {
    let reason = clip_note(reason);
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不需要设铭牌豁免");
    anyhow::ensure!((1..=PLATE_WAIVER_MAX_DAYS).contains(&days), "豁免天数只能是 1–{PLATE_WAIVER_MAX_DAYS} 天");
    anyhow::ensure!(!reason.is_empty(), "请写明铭牌损毁情况（如「铭牌被油污覆盖、字迹不清，已报补做」）");
    Ok(reason)
}

/// 已有生效中的豁免时的提示。
const ALREADY_ACTIVE: &str = "这台设备已有生效中的铭牌豁免；要改期限请先撤销再重设";

/// 豁免起止：自设定时刻（去掉秒以下）起算 days 天。
fn waiver_span(now: &FactoryTime, days: i64) -> (FactoryTime, FactoryTime) {
    let starts = now.with_nanosecond(0).unwrap_or(*now);
    (starts, starts + Duration::days(days))
}

/// 设定豁免的留痕说明。
fn set_detail(device: &Device, starts: &FactoryTime, ends: &FactoryTime, days: i64, reason: &str) -> String {
    format!(
        "{}（device_id={}）{} 起 {days} 天，至 {}：{reason}；期间铭牌编号读不清只提示不标红，其他校验照旧",
        device.code,
        device.id,
        starts.format("%m-%d %H:%M"),
        ends.format("%m-%d %H:%M")
    )
}

/// 这条豁免现在还能不能撤销：存在、没登记结束、止期在 now 之后。
fn still_running(waiver: Option<&Waiver>, now: &FactoryTime) -> bool {
    waiver.is_some_and(|w| w.ended_at.is_none() && moment_of(&w.ends_at).is_some_and(|ends| ends > *now))
}

/// 已结束、不能撤销时的提示。
const ALREADY_ENDED: &str = "这条豁免已结束，不需要撤销";

/// 到期判断：止期已到（≤ now）。止期解析不了的不算到期。
fn is_due(ends_at: &str, now: &FactoryTime) -> bool {
    moment_of(ends_at).is_some_and(|ends| ends <= *now)
}

/// 到期自动恢复的留痕说明。
fn expired_detail(code: &str, device_id: i64, ends_at: &str) -> String {
    format!("{code}（device_id={device_id}）的豁免于 {} 到期，已自动恢复：铭牌编号读不清重新按标红处理", short(ends_at))
}

/// 撤销豁免的留痕说明。
fn revoke_detail(device: &Device, note: &str) -> String {
    format!("{}（device_id={}）：{note}", device.code, device.id)
}

/// 豁免期内读不清时写在记录上的提示。
fn waiver_hint(waiver: &Waiver) -> String {
    format!(
        "铭牌编号读不清：设备处在铭牌损毁豁免期（至 {}，{}），按豁免只提示、不标红",
        moment_of(&waiver.ends_at).map(|m| m.format("%Y-%m-%d %H:%M").to_string()).unwrap_or(waiver.ends_at.clone()),
        waiver.reason
    )
}

/// 读不清（不在豁免期）的标红说明。
const UNREADABLE_DETAIL: &str = "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对";

/// 读成别的编号（疑似错拍他机）的标红说明。
fn other_device_detail(ocr_code: &str, device_code: &str) -> String {
    format!("铭牌照片上读出的编号是「{ocr_code}」，与二维码对应的设备 {device_code} 不符（疑似错拍他机）")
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

/// PostgreSQL 版（工单 #42）：豁免的读、设、撤销、到期补记与铭牌编号核对，口径与上面一致，纯计算全用这里的。
pub mod pg;
