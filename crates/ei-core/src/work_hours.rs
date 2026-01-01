//! 运行时间、维修时间的认法与校验（工单 #61、#68）：两端共用一份，采集端的补填页与主系统的报表不会各认各的。

use serde::{Deserialize, Serialize};

/// 点检项记的是哪种时间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HourKind {
    /// 运行时间
    Run,
    /// 维修时间
    Repair,
}

/// 认作「运行时间」的点检项名称（去掉空白和括号里的单位之后整名比对）。
pub const RUN_NAMES: [&str; 3] = ["运行时间", "正常运行时间", "设备运行时间"];
/// 认作「维修时间」的点检项名称。印刷版里「维修」又写作「非计划停机」。
pub const REPAIR_NAMES: [&str; 3] = ["维修时间", "设备维修时间", "非计划停机时间"];

/// 按点检项名称认运行/维修时间：先去掉空白和括号里的单位（如「运行时间（h）」），再整名比对，不做模糊匹配——
/// 「主轴运行时间异响」之类的项不能误当工时。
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
    if RUN_NAMES.contains(&name.as_str()) {
        Some(HourKind::Run)
    } else if REPAIR_NAMES.contains(&name.as_str()) {
        Some(HourKind::Repair)
    } else {
        None
    }
}

/// 填的数值文字 → 小时数；空的、不是数的、负数都当没填。
pub fn parse_hours(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)
}

/// 单项小时数的上限：一个班再长也不会超过一天。
pub const HOURS_MAX: f64 = 24.0;

/// 校验补填的一项（工单 #68）：空的 = 没填（返回 None）；填了的必须是 0–24 的数，最多两位小数。`name` 用在提示里。
pub fn checked_hours(name: &str, text: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match parse_hours(text) {
        Some(value) if value <= HOURS_MAX => Ok(Some((value * 100.0).round() / 100.0)),
        _ => Err(format!("{name}要填 0 到 {HOURS_MAX} 之间的数字，单位是小时，如 7.5")),
    }
}

/// 一个班里某项工时的一次变动，按收妥先后排。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HourChange {
    /// 点检记录的一个版本里这一项的值（None = 空着）
    Version(Option<f64>),
    /// 下班前补填的一条里这一项的值（None = 这次没填，不动之前的）
    Entry(Option<f64>),
}

/// 点检表里填的与补填的合成一个数（工单 #68）：后填的为准。
/// 点检记录改版时整张表一起带过来，没动过的工时项不能算「又填了一次」，所以版本之间值变了的才算数——
/// 否则设备员更正别的项，会把工人下班前补的工时冲回早上填的数。
pub fn effective_hours(changes: impl IntoIterator<Item = HourChange>) -> Option<f64> {
    let (mut value, mut last_version) = (None, None);
    for change in changes {
        match change {
            HourChange::Version(filled) => {
                if last_version != Some(filled) {
                    // 第一版空着不动已有的补填值（补填的先到、点检记录晚到时）
                    if last_version.is_some() || filled.is_some() {
                        value = filled;
                    }
                    last_version = Some(filled);
                }
            }
            HourChange::Entry(filled) => value = filled.or(value),
        }
    }
    value
}

/// 三个班各自的每班工作时间（小时）。主系统「每班工作时间」设置里管，随配置包发给采集端，只用来当场提示「填多了」。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShiftWorkHours {
    /// 早班
    pub early: f64,
    /// 中班
    pub mid: f64,
    /// 晚班
    pub night: f64,
}

impl Default for ShiftWorkHours {
    /// 没设过时按班次起止时刻的实际时长。
    fn default() -> Self {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 1, 1).expect("合法日期");
        let length = |shift| {
            let times = crate::calendar::shift_times(day, shift);
            (times.ends_at - times.starts_at).num_minutes() as f64 / 60.0
        };
        use crate::calendar::Shift;
        ShiftWorkHours { early: length(Shift::Early), mid: length(Shift::Mid), night: length(Shift::Night) }
    }
}

impl ShiftWorkHours {
    /// 某班的小时数。
    pub fn of(&self, shift: crate::calendar::Shift) -> f64 {
        match shift {
            crate::calendar::Shift::Early => self.early,
            crate::calendar::Shift::Mid => self.mid,
            crate::calendar::Shift::Night => self.night,
        }
    }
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
    fn 点检表填的与补填的_后填的为准_改版没动过的不算又填一次() {
        use HourChange::{Entry, Version};
        assert_eq!(effective_hours([Version(None), Entry(Some(7.5))]), Some(7.5), "先空着交表，下班前补");
        assert_eq!(effective_hours([Version(Some(6.0)), Entry(Some(7.5)), Entry(None)]), Some(7.5), "再补时空着的项不动");
        assert_eq!(effective_hours([Version(Some(6.0)), Entry(Some(7.5)), Version(Some(6.0))]), Some(7.5), "更正别的项不冲掉补填的");
        assert_eq!(effective_hours([Version(None), Entry(Some(7.5)), Version(None)]), Some(7.5));
        assert_eq!(effective_hours([Version(None), Entry(Some(7.5)), Version(Some(8.0))]), Some(8.0), "补完又在表里改了，按改的");
        assert_eq!(effective_hours([Version(None)]), None);
    }

    #[test]
    fn 补填的小时数_空的算没填_不是数或超过一天的说清楚() {
        assert_eq!(checked_hours("运行时间", " "), Ok(None));
        assert_eq!(checked_hours("运行时间", "7.5"), Ok(Some(7.5)));
        assert_eq!(checked_hours("维修时间", "0"), Ok(Some(0.0)), "填 0 是填了");
        for bad in ["七", "-1", "24.5", "NaN"] {
            assert!(checked_hours("维修时间", bad).unwrap_err().contains("维修时间"), "{bad}");
        }
    }
}
