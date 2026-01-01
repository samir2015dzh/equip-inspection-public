//! 点检数据保留期与到期清理（工单 #36；项目方 2026-12-12 定「9三年」；2026-12-14 15:55 改定留痕表与操作留痕总账的保留期
//! 「改成可选择的那种，留痕表也是改成可选择的这种，默认是永久保留，但是可以选多久删一次」）。
//!
//! 口径（SPEC.md「2026-12-12 补充口径」第 3 条，需求文档 #36）：
//!   - 以点检月为单位：点检月截止日（20 日）满保留年数（默认 3 年，MAIN_RETENTION_YEARS）后的第一天到期，当天起清。
//!     例：2023-10-21 ~ 2023-11-20 这个点检月 2026-11-21 起清，2026-11-20 当天还不清。
//!   - 满保留年数就清的点检数据：点检记录与点检项、标红、班次免检申报、漏检结论、结束满期的异常事件、
//!     作废令牌拦截区里已处理的记录、照片登记与照片文件、该点检月的汇总包（登记与各版本文件）。
//!   - 留痕表（标红复核留痕、「有疑问」标记、后台更正与期后修订留痕、删项迁移留痕、批量免检批次及终止记录、期后调整说明、
//!     汇总包版本登记）与操作留痕总账 audit_log：**默认永久保留**；部署方设了 MAIN_RETENTION_TRAIL_YEARS /
//!     MAIN_RETENTION_AUDIT_YEARS 才按各自记录时间满年数清（见 `trail.rs`）。留痕表的年数不得少于点检数据的年数，
//!     而且所关联的点检数据还在（被扣下）的留痕不清，免得还在的记录查不到改动来历。
//!   - 一直不清：导出审计、试运行清理记录、设备档案及其调拨/恢复/令牌历史、照片指纹库（业务规格 第 2 条长期保存）、
//!     摆渡导入流水（运维档案）、未关闭的异常事件。
//!   - 扣下不清（以班次为单位：同一班的各版本、标红、疑问、更正一起留）：标红待复核、标红或异常事件争议保留、疑问未跟进、
//!     关联的异常事件还没关闭或还没到期。解除后下一轮再清；扣下的班次数与原因写进清理登记、管理端页面可见。
//!
//! 怎么删（8 条写操作规矩，需求文档 RESEARCH-2026-12-13-write-lock-audit.md §4）见 `pg.rs` 模块说明。

pub mod pg;
pub mod trail;

use chrono::{Datelike, Months, NaiveDate, NaiveTime};
use ei_core::calendar::{INSPECTION_MONTH_CLOSING_DAY, InspectionMonth, inspection_month_of};
use std::time::Duration;

/// 关掉自动清理（后台线程不清；命令行 --dry-run 照样能看）：MAIN_RETENTION_DISABLED=1。
pub const DISABLE_ENV: &str = "MAIN_RETENTION_DISABLED";

/// 命令行真清时要带的确认词。
pub const CONFIRM_WORD: &str = "清理过期点检数据";

/// 清理策略（环境变量，缺省见 Default）。
#[derive(Debug, Clone)]
pub struct RetentionPolicy {
    /// 保留年数（MAIN_RETENTION_YEARS，默认 3，最少 1）
    pub years: u32,
    /// 自动清理开着（MAIN_RETENTION_DISABLED=1 关）
    pub enabled: bool,
    /// 夜间执行时段（MAIN_RETENTION_WINDOW，默认 01:00-05:00，可跨零点如 23:00-04:00；写「全天」或 00:00-24:00 不限）
    pub window: Option<(NaiveTime, NaiveTime)>,
    /// 每批清几个班次（MAIN_RETENTION_BATCH_SHIFTS，默认 DEFAULT_BATCH_SHIFTS）
    pub batch_shifts: usize,
    /// 批与批之间停多久（MAIN_RETENTION_PAUSE_MS，默认 DEFAULT_PAUSE_MS）
    pub pause: Duration,
    /// 同时清几台设备（MAIN_RETENTION_THREADS，默认 2；每个线程一条迁移账号连接，各锁各的设备、互不等待）
    pub threads: usize,
    /// 最近一次备份成功距今最多多少小时才清（MAIN_RETENTION_BACKUP_MAX_HOURS，默认 192 = 8 天，周备份也够得着）
    pub backup_max_age_hours: u64,
    /// 后台线程多久看一次（MAIN_RETENTION_CHECK_SECS，默认 600）
    pub check_interval: Duration,
    /// 留痕表保留年数（MAIN_RETENTION_TRAIL_YEARS；不设、空、0 或「永久」= 永久保留，缺省永久；设了不得少于 `years`）
    pub trail_years: Option<u32>,
    /// 操作留痕总账 audit_log 保留年数（MAIN_RETENTION_AUDIT_YEARS；不设、空、0 或「永久」= 永久保留，缺省永久）
    pub audit_years: Option<u32>,
}

/// 保留年数的文字：None = 永久保留。
pub fn years_text(years: Option<u32>) -> String {
    match years {
        None => "永久保留".into(),
        Some(n) => format!("保留 {n} 年"),
    }
}

/// 解析「保留几年或永久」：空、0、「永久」= None；1 到 50 年。
pub fn parse_optional_years(name: &str, text: &str) -> anyhow::Result<Option<u32>> {
    let text = text.trim();
    if text.is_empty() || text == "永久" || text == "0" {
        return Ok(None);
    }
    let years: u32 = text.parse().map_err(|_| anyhow::anyhow!("环境变量 {name} 应为保留年数（1 到 50）或「永久」"))?;
    anyhow::ensure!((1..=50).contains(&years), "环境变量 {name} 应在 1 到 50 年之间，或写「永久」");
    Ok(Some(years))
}

/// 每批班次数缺省值：一班通常 1–2 个版本 × 二三十个点检项，50 班一批删一两千行，规模测量单批几十毫秒（见交付记录），离 200 ms 远。
pub const DEFAULT_BATCH_SHIFTS: usize = 50;

/// 两批之间停顿缺省值（毫秒）：PostgreSQL 等锁公平排队，停顿不是防饿必需，是把清理压到夜里也不抢满库的 IO。
pub const DEFAULT_PAUSE_MS: u64 = 100;

impl Default for RetentionPolicy {
    fn default() -> Self {
        RetentionPolicy {
            years: 3,
            enabled: true,
            window: Some((NaiveTime::from_hms_opt(1, 0, 0).expect("合法时刻"), NaiveTime::from_hms_opt(5, 0, 0).expect("合法时刻"))),
            batch_shifts: DEFAULT_BATCH_SHIFTS,
            pause: Duration::from_millis(DEFAULT_PAUSE_MS),
            threads: 2,
            backup_max_age_hours: 192,
            check_interval: Duration::from_secs(600),
            trail_years: None,
            audit_years: None,
        }
    }
}

/// 解析执行时段「HH:MM-HH:MM」；「全天」、空串、00:00-24:00 = 不限（None）。
pub fn parse_window(text: &str) -> anyhow::Result<Option<(NaiveTime, NaiveTime)>> {
    let text = text.trim();
    if text.is_empty() || text == "全天" || text == "00:00-24:00" {
        return Ok(None);
    }
    let (start, end) = text.split_once('-').ok_or_else(|| anyhow::anyhow!("执行时段「{text}」应写成 HH:MM-HH:MM"))?;
    let parse = |t: &str| NaiveTime::parse_from_str(t.trim(), "%H:%M").map_err(|_| anyhow::anyhow!("执行时段「{text}」里的「{t}」不是 HH:MM"));
    let (start, end) = (parse(start)?, parse(end)?);
    anyhow::ensure!(start != end, "执行时段「{text}」起止相同；不限时段请写「全天」");
    Ok(Some((start, end)))
}

impl RetentionPolicy {
    /// 从环境变量读；写错的变量报错（不悄悄用缺省值，免得以为改了年数其实没生效）。
    pub fn from_env() -> anyhow::Result<Self> {
        let defaults = RetentionPolicy::default();
        let number = |name: &str| -> anyhow::Result<Option<u64>> {
            match std::env::var(name) {
                Ok(text) if !text.trim().is_empty() => Ok(Some(text.trim().parse().map_err(|_| anyhow::anyhow!("环境变量 {name} 应为非负整数"))?)),
                _ => Ok(None),
            }
        };
        let years = number("MAIN_RETENTION_YEARS")?.map(|n| n as u32).unwrap_or(defaults.years);
        anyhow::ensure!((1..=50).contains(&years), "MAIN_RETENTION_YEARS 应在 1 到 50 之间");
        let window = match std::env::var("MAIN_RETENTION_WINDOW") {
            Ok(text) => parse_window(&text)?,
            Err(_) => defaults.window,
        };
        let optional = |name: &str| -> anyhow::Result<Option<u32>> {
            match std::env::var(name) {
                Ok(text) => parse_optional_years(name, &text),
                Err(_) => Ok(None),
            }
        };
        let trail_years = optional("MAIN_RETENTION_TRAIL_YEARS")?;
        if let Some(trail) = trail_years {
            anyhow::ensure!(
                trail >= years,
                "MAIN_RETENTION_TRAIL_YEARS（{trail} 年）不得少于点检数据的保留年数 MAIN_RETENTION_YEARS（{years} 年）：留痕先清了，还在的点检记录就查不到改动来历"
            );
        }
        Ok(RetentionPolicy {
            trail_years,
            audit_years: optional("MAIN_RETENTION_AUDIT_YEARS")?,
            years,
            enabled: std::env::var(DISABLE_ENV).as_deref() != Ok("1"),
            window,
            batch_shifts: number("MAIN_RETENTION_BATCH_SHIFTS")?.map(|n| n.max(1) as usize).unwrap_or(defaults.batch_shifts),
            pause: number("MAIN_RETENTION_PAUSE_MS")?.map(Duration::from_millis).unwrap_or(defaults.pause),
            threads: number("MAIN_RETENTION_THREADS")?.map(|n| n.clamp(1, 8) as usize).unwrap_or(defaults.threads),
            backup_max_age_hours: number("MAIN_RETENTION_BACKUP_MAX_HOURS")?.unwrap_or(defaults.backup_max_age_hours),
            check_interval: number("MAIN_RETENTION_CHECK_SECS")?.map(|n| Duration::from_secs(n.max(1))).unwrap_or(defaults.check_interval),
        })
    }

    /// 执行时段的文字（页面与日志用）。
    pub fn window_text(&self) -> String {
        match self.window {
            None => "全天".into(),
            Some((start, end)) => format!("{}-{}", start.format("%H:%M"), end.format("%H:%M")),
        }
    }

    /// 某时刻在不在执行时段里（起含止不含；起晚于止 = 跨零点）。
    pub fn in_window(&self, clock: NaiveTime) -> bool {
        match self.window {
            None => true,
            Some((start, end)) if start < end => start <= clock && clock < end,
            Some((start, end)) => clock >= start || clock < end,
        }
    }
}

/// 点检月的到期日：截止日（当月 20 日）满 `years` 年后的第一天（当月 21 日，每个月都有 21 日，不会遇到闰日问题）。
pub fn due_on(month: &InspectionMonth, years: u32) -> NaiveDate {
    let next = month.last_day.succ_opt().expect("日期在范围内");
    next.checked_add_months(Months::new(years * 12)).expect("日期在范围内")
}

/// 截至 `today` 已到期的最后一个点检月的截止日（这天及以前的点检数据都已到期）。
pub fn cutoff_day(today: NaiveDate, years: u32) -> NaiveDate {
    // 本月 21 日起，本月 20 日截止的点检月往前推 years 年的那个点检月到期；21 日以前还是上一个
    let anchor = if today.day() > INSPECTION_MONTH_CLOSING_DAY {
        today.with_day(INSPECTION_MONTH_CLOSING_DAY).expect("合法日期")
    } else {
        today.with_day(1).expect("合法日期").pred_opt().expect("日期在范围内").with_day(INSPECTION_MONTH_CLOSING_DAY).expect("合法日期")
    };
    anchor.checked_sub_months(Months::new(years * 12)).expect("日期在范围内")
}

/// 下一个点检月。
pub fn next_month(month: &InspectionMonth) -> InspectionMonth {
    inspection_month_of(month.last_day.succ_opt().expect("日期在范围内"))
}

/// 从含 `first` 的点检月到截止日为 `cutoff` 的点检月（含），按时间先后。
pub fn months_between(first: NaiveDate, cutoff: NaiveDate) -> Vec<InspectionMonth> {
    let mut months = Vec::new();
    let mut month = inspection_month_of(first);
    while month.last_day <= cutoff {
        let next = next_month(&month);
        months.push(month);
        month = next;
    }
    months
}

/// 页面提示用的统一说法：某日及以前的点检数据已过保留期清理。
pub fn notice_text(purged_through: NaiveDate) -> String {
    format!("{purged_through} 及以前的点检数据已过保留期清理（保留期按点检月计），这段时间查不到记录不是漏检")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn 到期边界_满三年前一天不清_当天起清() {
        let month = inspection_month_of(day("2023-11-01"));
        assert_eq!(month.label(), "2023-10-21 ~ 2023-11-20");
        assert_eq!(due_on(&month, 3), day("2026-11-21"));
        assert_eq!(cutoff_day(day("2026-11-20"), 3), day("2023-10-20"), "前一天：上一个点检月才到期");
        assert_eq!(cutoff_day(day("2026-11-21"), 3), day("2023-11-20"), "当天起：这个点检月到期");
        assert_eq!(cutoff_day(day("2026-12-20"), 3), day("2023-11-20"));
        // 跨年：1 月 1 日–20 日，到期的是前年 11 月 21 日 ~ 12 月 20 日那个月的上一个
        assert_eq!(cutoff_day(day("2027-01-05"), 3), day("2023-12-20"));
        assert_eq!(cutoff_day(day("2027-01-21"), 3), day("2024-01-20"));
        // 闰日：截止日都是 20 日，到期日都是 21 日，不受影响
        assert_eq!(due_on(&inspection_month_of(day("2024-02-20")), 1), day("2025-02-21"));
        assert_eq!(cutoff_day(day("2028-02-29"), 4), day("2024-02-20"));
    }

    #[test]
    fn 点检月区间与执行时段() {
        let months = months_between(day("2023-09-25"), day("2023-11-20"));
        let labels: Vec<String> = months.iter().map(|m| m.label()).collect();
        assert_eq!(labels, ["2023-09-21 ~ 2023-10-20", "2023-10-21 ~ 2023-11-20"]);
        assert!(months_between(day("2023-11-21"), day("2023-11-20")).is_empty());

        let t = |s: &str| NaiveTime::parse_from_str(s, "%H:%M").unwrap();
        let policy = RetentionPolicy { window: parse_window("23:00-04:00").unwrap(), ..RetentionPolicy::default() };
        assert!(policy.in_window(t("23:30")) && policy.in_window(t("03:59")) && !policy.in_window(t("04:00")) && !policy.in_window(t("12:00")));
        let policy = RetentionPolicy::default();
        assert_eq!(policy.window_text(), "01:00-05:00");
        assert!(policy.in_window(t("01:00")) && !policy.in_window(t("05:00")) && !policy.in_window(t("00:59")));
        assert!(parse_window("全天").unwrap().is_none());
        assert!(parse_window("1点-5点").is_err());
        assert!(parse_window("02:00-02:00").is_err());
    }
}
