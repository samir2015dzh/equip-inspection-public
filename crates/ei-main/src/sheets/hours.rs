//! 每台设备每个点检月的运行、维修、停运时间（工单 #61，主系统，内网）。
//!
//! 口径（项目方 2026-12-22 定）：
//!   - 运行时间、维修时间由每日点检填出来：取当前版记录里填法为「数值」、名称是运行时间/维修时间的点检项（见 [`hour_kind`]）；
//!   - 停运时间是算出来的：当月班次数 × 每班工作时间 − 工时未填 − 运行时间 − 维修时间；
//!   - 下班前单独补填的（#68）与点检表里填的合成一个数，后填的为准，见 [`super::hour_entries`]；
//!   - 交了点检、到点还没补工时的班次单列「工时未填」，不算停运（项目方 2026-12-22 答复「单列工时未填」，工单 #68）；
//!     漏检的班次仍折进停运（#61 裁定第 3 条，没有另说）。账照样平：应检总工时 = 运行 + 维修 + 停运 + 工时未填；
//!   - 每班工作时间不写死，在「日/周/月报」页设置，按点检月生效（表 shift_work_hours）；没设过按班次实际时长（业务规格 第 6 条）。
//!
//! 「当月班次数」怎么数：点检月（上月 21 日–本月 20 日，业务规格 第 10 条）内已经下班的应检班次（第 9 条），
//! 与漏检判定同一本账（`ledger::ShiftLedger`），所以建档前、不应检的班次不算；免检、漏检的班次照算（设备没转就是停运）。
//! 整月都在闲置/封存/停运状态的设备（第 8 条①）停运格写「停运」二字，同模板写法，台数统计按它数。

use crate::devices::{Device, STATUS_RETIRED};
use crate::ledger::{ShiftLedger, ShiftState};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth, SHIFTS_IN_ORDER, shift_times};
use std::collections::HashMap;

/// 操作留痕：设每班工作时间。
pub const AUDIT_SHIFT_HOURS: &str = "设每班工作时间";

/// 点检项名称的认法、每班工作时间的样子两端共用（#68）。
pub use ei_core::work_hours::{HourKind, ShiftWorkHours as ShiftHours, hour_kind, parse_hours};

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
    /// 运行时间
    pub run: f64,
    /// 维修时间
    pub repair: f64,
    /// 工时未填：交了点检、到点还没填运行也没填维修时间的班次的应有工时，单列、不算停运
    pub unfilled: f64,
    /// 工时未填的班次数
    pub unfilled_shifts: usize,
    /// 这个月的点检表里有没有要填工时的项（没有的设备谈不上「未填」）
    pub asked: bool,
    /// 填了运行或维修时间的班次数
    pub filled_shifts: usize,
    /// 计入的班次数
    pub shifts: usize,
    /// 其中交了点检的班次数
    pub done_shifts: usize,
    /// 整月都在闲置/封存/停运
    pub stopped: bool,
}

impl MonthHours {
    /// 应有工时里除掉「工时未填」的部分：填了的、免检的、漏检的班次。
    fn expected(&self) -> f64 {
        round2(self.planned - self.unfilled)
    }

    /// 停运时间 = 应有 − 工时未填 − 运行 − 维修；填多了（比应有工时还多）按 0，另由 [`Self::overfilled`] 提示核对。
    pub fn stop(&self) -> f64 {
        round2((self.expected() - self.run - self.repair).max(0.0))
    }

    /// 填的运行 + 维修超过应有工时（容 0.005 小时的浮点差）。
    pub fn overfilled(&self) -> bool {
        self.run + self.repair > self.expected() + 0.005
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
            // 已停用（报废）的日子不是停运，不计应有工时（#63②：报废前的月份仍留在年度汇总里）
            if state == ShiftState::ExemptDeviceStatus && ledger.device_status_on(device.id, day, None) == STATUS_RETIRED {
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
            total.asked |= filled.is_some();
            let (run, repair) = filled.copied().unwrap_or_default();
            if run.is_some() || repair.is_some() {
                total.run += run.unwrap_or(0.0);
                total.repair += repair.unwrap_or(0.0);
                total.filled_shifts += 1;
            } else if state.is_done() {
                // 交了点检没填工时：不知道设备转没转，不能当停运（项目方 2026-12-22「单列工时未填」）
                total.unfilled_shifts += 1;
                total.unfilled += per_shift.of(shift);
            }
        }
    }
    total.planned = round2(total.planned);
    total.run = round2(total.run);
    total.repair = round2(total.repair);
    total.unfilled = round2(total.unfilled);
    total.stopped = total.shifts > 0 && status_exempt == total.shifts;
    total
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let hours =
            MonthHours { planned: 240.0, run: 200.5, repair: 8.0, filled_shifts: 30, shifts: 30, done_shifts: 30, asked: true, ..MonthHours::default() };
        assert_eq!(hours.stop(), 31.5);
        let blank = MonthHours { unfilled: 16.0, unfilled_shifts: 2, filled_shifts: 28, ..hours };
        assert_eq!(blank.stop(), 15.5, "没填工时的两个班不算停运");
        assert!(!hours.overfilled());
        let over = MonthHours { run: 250.0, ..hours };
        assert_eq!(over.stop(), 0.0);
        assert!(over.overfilled());
    }
}
