//! 每台设备每个点检月的运行、维修、停运时间（工单 #61，主系统，内网）。
//!
//! 口径（项目方 2026-12-22 定）：
//!   - 运行时间、维修时间由每日点检填出来：取当前版记录里填法为「数值」、名称是运行时间/维修时间的点检项（见 [`hour_kind`]）；
//!   - 停运时间是算出来的：班次数 × 每班工作时间 − 运行时间 − 维修时间；
//!   - 漏检、没填工时的班次不知道设备开没开，单列，不折进停运时间（需求文档 #61 裁定第 3 条）；
//!   - 每班工作时间不写死，在「日/周/月报」页设置，按点检月生效（表 shift_work_hours）；没设过按班次实际时长（业务规格 第 6 条）。
//!
//! 「当月班次数」怎么数：点检月（上月 21 日–本月 20 日，业务规格 第 10 条）内已经下班的应检班次（第 9 条），
//! 与漏检判定同一本账（`ledger::ShiftLedger`），所以建档前、不应检的班次不算；免检的班次是申报过或设备状态确认没开的，照算停运。
//! 整月都在闲置/封存/停运状态的设备（第 8 条①）停运格写「停运」二字，同模板写法，台数统计按它数。

use crate::devices::Device;
use crate::ledger::{ShiftLedger, ShiftState};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth, SHIFTS_IN_ORDER, Shift, shift_times};
use serde::Serialize;
use std::collections::HashMap;

/// 操作留痕：设每班工作时间。
pub const AUDIT_SHIFT_HOURS: &str = "设每班工作时间";

/// 点检项记的是哪种时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HourKind {
    /// 运行时间
    Run,
    /// 维修时间
    Repair,
}

/// 按点检项名称认运行/维修时间：先去掉空白和括号里的单位（如「运行时间（h）」），再整名比对，不做模糊匹配——
/// 「主轴运行时间异响」之类的项不能误当工时。印刷版里「维修」又写作「非计划停机」。
pub fn hour_kind(item_name: &str) -> Option<HourKind> {
    let mut depth = 0;
    let name: String = item_name
        .chars()
        .filter(|c| match c {
            '（' | '(' => {
                depth += 1;
                false
            }
            '）' | ')' => {
                depth -= 1;
                false
            }
            c => depth <= 0 && !c.is_whitespace(),
        })
        .collect();
    match name.as_str() {
        "运行时间" | "正常运行时间" | "设备运行时间" => Some(HourKind::Run),
        "维修时间" | "设备维修时间" | "非计划停机时间" => Some(HourKind::Repair),
        _ => None,
    }
}

/// 填的数值文字 → 小时数；空的、不是数的、负数都当没填。
pub fn parse_hours(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// 每班工作时间（小时）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ShiftHours {
    /// 早班
    pub early: f64,
    /// 中班
    pub mid: f64,
    /// 晚班
    pub night: f64,
}

impl Default for ShiftHours {
    /// 没设过时按班次起止时刻的实际时长。
    fn default() -> Self {
        let day = NaiveDate::from_ymd_opt(2026, 1, 1).expect("合法日期");
        let length = |shift| {
            let times = shift_times(day, shift);
            (times.ends_at - times.starts_at).num_minutes() as f64 / 60.0
        };
        ShiftHours { early: length(Shift::Early), mid: length(Shift::Mid), night: length(Shift::Night) }
    }
}

impl ShiftHours {
    /// 某班的小时数。
    pub fn of(&self, shift: Shift) -> f64 {
        match shift {
            Shift::Early => self.early,
            Shift::Mid => self.mid,
            Shift::Night => self.night,
        }
    }
}

/// 校验设置表单：生效月 YYYY-MM，三班各 0–24 小时（不含 0），最多两位小数。
pub fn checked_shift_hours(month: &str, early: &str, mid: &str, night: &str) -> Result<(String, ShiftHours), String> {
    let month = InspectionMonth::from_file_label(month).ok_or("生效点检月要写成 YYYY-MM，如 2026-12")?.file_label();
    let hours = |name: &str, text: &str| -> Result<f64, String> {
        let value: f64 = text.trim().parse().map_err(|_| format!("{name}小时数要填数字"))?;
        if !(value > 0.0 && value <= 24.0) {
            return Err(format!("{name}小时数要大于 0、不超过 24"));
        }
        Ok(round2(value))
    };
    let hours = ShiftHours { early: hours("早班", early)?, mid: hours("中班", mid)?, night: hours("晚班", night)? };
    if hours.early + hours.mid + hours.night > 24.0 {
        return Err("三班加起来不能超过一天 24 小时".into());
    }
    Ok((month, hours))
}

/// 保留两位小数，消掉逐班相加的浮点尾差。
pub fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// 一条记录里填的（运行, 维修）小时数；None = 没有这一项或没填。
pub type RecordHours = (Option<f64>, Option<f64>);

/// 把一项工时记进一条记录：同一记录里有几个运行（或维修）时间项的，累加，不互相覆盖。
pub fn add_hours(entry: &mut RecordHours, kind: HourKind, hours: f64) {
    let slot = match kind {
        HourKind::Run => &mut entry.0,
        HourKind::Repair => &mut entry.1,
    };
    *slot = Some(slot.unwrap_or(0.0) + hours);
}

/// 一台设备一个点检月的工时。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MonthHours {
    /// 当月应有工时 = Σ 已下班的应检班次 × 该班工作时间
    pub planned: f64,
    /// 其中漏检、没填工时的班次的工时：单列，不进停运时间
    pub unfilled: f64,
    /// 运行时间
    pub run: f64,
    /// 维修时间
    pub repair: f64,
    /// 填了运行或维修时间的班次数
    pub filled_shifts: usize,
    /// 计入的班次数
    pub shifts: usize,
    /// 其中交了点检的班次数
    pub done_shifts: usize,
    /// 判了漏检的班次数
    pub missed_shifts: usize,
    /// 漏检以外没填工时的班次数（交了点检没填这两项，或数据还没到齐、没下结论）；免检的不算
    pub blank_shifts: usize,
    /// 整月都在闲置/封存/停运
    pub stopped: bool,
}

impl MonthHours {
    /// 停运时间 = 应有 − 漏检与没填的 − 运行 − 维修；填多了（比应有工时还多）按 0，另由 [`Self::overfilled`] 提示核对。
    pub fn stop(&self) -> f64 {
        round2((self.planned - self.unfilled - self.run - self.repair).max(0.0))
    }

    /// 填的运行 + 维修超过这些班次的应有工时（容 0.005 小时的浮点差）。
    pub fn overfilled(&self) -> bool {
        self.run + self.repair > self.planned - self.unfilled + 0.005
    }

    /// 有没有可出的数：一个班都没填过工时的月份不出数，不能把「没填」当成「全月停运」。
    pub fn has_data(&self) -> bool {
        self.filled_shifts > 0
    }
}

/// 算一台设备一个点检月的工时。ledger 须覆盖该月；records = {记录 id: 该条填的工时}；
/// visible_from 之前的日子（调拨前、未授权查看，#4 第 8 条）不计。
pub fn month_hours(
    ledger: &ShiftLedger,
    device: &Device,
    month: InspectionMonth,
    now: &FactoryTime,
    visible_from: Option<NaiveDate>,
    records: &HashMap<i64, RecordHours>,
    per_shift: &ShiftHours,
) -> MonthHours {
    let mut total = MonthHours::default();
    let mut status_exempt = 0;
    for day in month.days() {
        if visible_from.is_some_and(|since| day < since) {
            continue;
        }
        for shift in SHIFTS_IN_ORDER {
            if shift_times(day, shift).ends_at > *now {
                continue;
            }
            let state = ledger.state(device, day, shift, now);
            if state == ShiftState::NotRequired {
                continue;
            }
            total.shifts += 1;
            total.planned += per_shift.of(shift);
            total.done_shifts += state.is_done() as usize;
            status_exempt += (state == ShiftState::ExemptDeviceStatus) as usize;
            let filled = ledger
                .record(device.id, day, shift)
                .and_then(|record| record.current_submission_id)
                .and_then(|id| records.get(&id));
            match filled {
                // 两项填了一项就算填过，另一项按 0
                Some((run, repair)) if run.is_some() || repair.is_some() => {
                    total.run += run.unwrap_or(0.0);
                    total.repair += repair.unwrap_or(0.0);
                    total.filled_shifts += 1;
                }
                _ if matches!(state, ShiftState::ExemptDeclared | ShiftState::ExemptBackfilled | ShiftState::ExemptDeviceStatus) => {}
                _ => {
                    total.unfilled += per_shift.of(shift);
                    if state == ShiftState::Missing {
                        total.missed_shifts += 1;
                    } else {
                        total.blank_shifts += 1;
                    }
                }
            }
        }
    }
    total.planned = round2(total.planned);
    total.unfilled = round2(total.unfilled);
    total.run = round2(total.run);
    total.repair = round2(total.repair);
    total.stopped = total.shifts > 0 && status_exempt == total.shifts;
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 点检项名称只认整名_括号里的单位不影响() {
        assert_eq!(hour_kind("运行时间（h）"), Some(HourKind::Run));
        assert_eq!(hour_kind("维修时间(小时)"), Some(HourKind::Repair));
        assert_eq!(hour_kind("主轴运行时间异响"), None);
        assert_eq!(hour_kind("停运时间"), None, "停运时间是算出来的，不认填的");
    }

    #[test]
    fn 同一记录里同名工时项累加_没填的仍是没填() {
        let mut entry = RecordHours::default();
        add_hours(&mut entry, HourKind::Run, 3.0);
        add_hours(&mut entry, HourKind::Run, 2.5);
        assert_eq!(entry, (Some(5.5), None));
    }

    #[test]
    fn 缺省每班工时等于班次时长_三班合一天() {
        let hours = ShiftHours::default();
        assert_eq!((hours.early, hours.mid, hours.night), (8.0, 7.5, 8.5));
        assert!(checked_shift_hours("2026-12", "8", "8", "8").is_ok());
        assert!(checked_shift_hours("2026-13", "8", "8", "8").is_err());
        assert!(checked_shift_hours("2026-12", "0", "8", "8").is_err());
        assert!(checked_shift_hours("2026-12", "10", "8", "8").is_err());
    }

    #[test]
    fn 停运时间等于应有减运行减维修_填超了按零并提示() {
        let hours = MonthHours { planned: 240.0, run: 200.5, repair: 8.0, filled_shifts: 30, shifts: 30, done_shifts: 30, ..Default::default() };
        assert_eq!(hours.stop(), 31.5);
        let partly = MonthHours { unfilled: 16.0, missed_shifts: 1, blank_shifts: 1, ..hours };
        assert_eq!(partly.stop(), 15.5, "漏检、没填的班次不折进停运");
        assert!(MonthHours { unfilled: 40.0, ..hours }.overfilled(), "填超按填过的班次比");
        assert!(!hours.overfilled());
        let over = MonthHours { run: 250.0, ..hours };
        assert_eq!(over.stop(), 0.0);
        assert!(over.overfilled());
    }
}
