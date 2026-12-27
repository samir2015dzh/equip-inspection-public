//! 业务日历：班次、填写窗口、迟交/提前护栏、提交时效、点检月、自然周。
//!
//! 在双端架构里的位置：采集端（外网）与主系统（内网）共用的纯计算模块，不碰数据库、不碰网络。
//! 采集端用它判断「现在属于哪一班、可选哪些班次」，主系统用它判定按时/逾期/漏检、切分报表与矩阵。
//!
//! 时间口径：班次时刻是厂内作息制度时间，统一按显式的厂区时区（UTC+8，见 [`factory_offset`]）计算，
//! 不依赖运行机器的本地时区设置（容器、虚拟机的系统时区是什么都不影响判定）。
//! 厂区所在时区自 1991 年起不再实行夏令时，固定偏移 +08:00 与时区库的 Asia/Shanghai 完全等价。

use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use std::sync::OnceLock;

/// 厂区时刻类型：带 +08:00 偏移的时刻。
pub type FactoryTime = DateTime<FixedOffset>;

/// 厂区时区偏移（+08:00）。班次 08:30、16:30 等都是这个时区的墙上时间。
pub fn factory_offset() -> FixedOffset {
    // 8 小时 = 28800 秒，合法偏移，unwrap 不会失败
    FixedOffset::east_opt(8 * 3600).expect("+08:00 是合法偏移")
}

/// 当前时刻（厂区时区）。服务器时间是权威时间（业务规格 已定口径第 2 条第①层校验）。
/// 业务函数一律把「此刻」作参数传入，测试用显式时刻驱动，不在这里留改时钟的后门。
pub fn factory_now() -> FactoryTime {
    Utc::now().with_timezone(&factory_offset())
}

/// 任意带偏移的时刻换算到厂区时区。
pub fn to_factory<Tz: TimeZone>(moment: &DateTime<Tz>) -> FactoryTime {
    moment.with_timezone(&factory_offset())
}

/// 解析库里/包里存的时刻文本（RFC 3339 / ISO 8601，带偏移）；不带偏移的按厂区墙上时间理解。
pub fn parse_moment(text: &str) -> Option<FactoryTime> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(moment) = parse_stored_moment(text) {
        return Some(moment);
    }
    if let Ok(moment) = DateTime::parse_from_rfc3339(text) {
        return Some(to_factory(&moment));
    }
    for pattern in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, pattern) {
            return factory_offset().from_local_datetime(&naive).single();
        }
    }
    None
}

/// [`moment_text`] 写出的定长格式（`2026-12-30T08:00:00.000000+08:00`）直接按位取数。
/// 库里的时刻几乎全是这种，出一份报表要解析几万个；其余写法返回 None，交给通用解析。
fn parse_stored_moment(text: &str) -> Option<FactoryTime> {
    let bytes = text.as_bytes();
    let punctuated = bytes.len() == 32 && [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (19, b'.')].iter().all(|(at, mark)| bytes[*at] == *mark);
    if !punctuated || &bytes[26..] != b"+08:00" {
        return None;
    }
    let number = |from: usize, to: usize| {
        bytes[from..to].iter().try_fold(0u32, |sum, byte| byte.is_ascii_digit().then(|| sum * 10 + u32::from(byte - b'0')))
    };
    let day = NaiveDate::from_ymd_opt(number(0, 4)? as i32, number(5, 7)?, number(8, 10)?)?;
    let clock = NaiveTime::from_hms_micro_opt(number(11, 13)?, number(14, 16)?, number(17, 19)?, number(20, 26)?)?;
    factory_offset().from_local_datetime(&day.and_time(clock)).single()
}

/// 时刻存库/封包的统一文本格式：厂区时区 RFC 3339，精确到微秒（可按字符串比较先后）。
pub fn moment_text(moment: &FactoryTime) -> String {
    moment.format("%Y-%m-%dT%H:%M:%S%.6f%:z").to_string()
}

/// 某日某个墙上时刻（厂区时区）。
pub fn at(day: NaiveDate, clock: NaiveTime) -> FactoryTime {
    factory_offset()
        .from_local_datetime(&day.and_time(clock))
        .single()
        .expect("固定偏移下本地时刻唯一")
}

fn hours_from_env(name: &str, default_hours: f64) -> Duration {
    let hours = std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default_hours);
    Duration::milliseconds((hours * 3_600_000.0).round() as i64)
}

/// 每班上班后可填写点检表的时长：3.5 小时
/// （业务规格 已定口径第 6 条：早班 08:30–12:00、中班 16:30–20:00、晚班 00:00–03:30）。
pub fn fill_window() -> Duration {
    Duration::minutes(210)
}

/// 迟交护栏：本班结束后这么久之内到达采集端的提交仍算原班次（记「逾期补填」）；同一时点也是漏检冻结时点
/// （业务规格 第 7 条：本班结束 + 迟交护栏后才冻结判漏检；Q7 裁定护栏 2 小时、可调）。
/// 两端读同名环境变量 `LATE_SUBMISSION_GRACE_HOURS`，部署时两端必须一致。
pub fn late_submission_grace() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| hours_from_env("LATE_SUBMISSION_GRACE_HOURS", 2.0))
}

/// 提前护栏：下一班上班前这么久之内，操作者可以选「下一班」提前填写（Q7 补充②，默认 1 小时）。
pub fn early_fill_lead() -> Duration {
    static VALUE: OnceLock<Duration> = OnceLock::new();
    *VALUE.get_or_init(|| hours_from_env("EARLY_FILL_LEAD_HOURS", 1.0))
}

/// 班次（业务规格 第 6 条，三班倒）。按一天内的先后排序：晚班 00:00 起最早。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Shift {
    /// 晚班 00:00–08:30（归属按班次起始日：00:00 起的班归当日）
    Night,
    /// 早班 08:30–16:30
    Early,
    /// 中班 16:30–24:00（下班时刻在次日 00:00）
    Mid,
}

/// 一天内的班次顺序（时间先后）。
pub const SHIFTS_IN_ORDER: [Shift; 3] = [Shift::Night, Shift::Early, Shift::Mid];
/// 新设备默认三班全检（业务规格 第 9 条）。
pub const ALL_SHIFT_KEYS_TEXT: &str = "night,early,mid";

impl Shift {
    /// 库里与表单里用的英文键。
    pub fn key(self) -> &'static str {
        match self {
            Shift::Night => "night",
            Shift::Early => "early",
            Shift::Mid => "mid",
        }
    }

    /// 中文班次名。
    pub fn name(self) -> &'static str {
        match self {
            Shift::Night => "晚班",
            Shift::Early => "早班",
            Shift::Mid => "中班",
        }
    }

    /// 由英文键还原。
    pub fn from_key(key: &str) -> Option<Shift> {
        match key {
            "night" => Some(Shift::Night),
            "early" => Some(Shift::Early),
            "mid" => Some(Shift::Mid),
            _ => None,
        }
    }

    /// 由中文名（「早」「早班」等）还原，名单导入的应检班次列用。
    pub fn from_chinese(text: &str) -> Option<Shift> {
        match text {
            "晚" | "晚班" => Some(Shift::Night),
            "早" | "早班" => Some(Shift::Early),
            "中" | "中班" => Some(Shift::Mid),
            _ => None,
        }
    }

    fn start(self) -> NaiveTime {
        match self {
            Shift::Night => NaiveTime::from_hms_opt(0, 0, 0),
            Shift::Early => NaiveTime::from_hms_opt(8, 30, 0),
            Shift::Mid => NaiveTime::from_hms_opt(16, 30, 0),
        }
        .expect("合法钟点")
    }

    fn end(self) -> NaiveTime {
        match self {
            Shift::Night => NaiveTime::from_hms_opt(8, 30, 0),
            Shift::Early => NaiveTime::from_hms_opt(16, 30, 0),
            Shift::Mid => NaiveTime::from_hms_opt(0, 0, 0),
        }
        .expect("合法钟点")
    }

    /// 下班时刻是否在次日（中班 24:00 即次日 00:00）。
    fn ends_next_day(self) -> bool {
        matches!(self, Shift::Mid)
    }

    /// 班次时段文字，如「16:30–24:00」（中班下班写 24:00，与制度表述一致）。
    pub fn span_text(self) -> String {
        let end = if self.ends_next_day() { "24:00".to_string() } else { self.end().format("%H:%M").to_string() };
        format!("{}–{}", self.start().format("%H:%M"), end)
    }

    /// 一天内的第几班（0 起，按时间先后）。
    pub fn index(self) -> i64 {
        SHIFTS_IN_ORDER.iter().position(|s| *s == self).expect("班次在顺序表里") as i64
    }
}

/// 某一天某一班的关键时刻（均为厂区时刻）。
#[derive(Debug, Clone, Copy)]
pub struct ShiftTimes {
    /// 上班时刻
    pub starts_at: FactoryTime,
    /// 填写窗口截止：此刻（含）之前提交=按时；过了只出「未按时提醒」，不判漏检（业务规格 第 7 条）
    pub window_closes_at: FactoryTime,
    /// 下班时刻：此刻之前提交=逾期补填
    pub ends_at: FactoryTime,
    /// 最早可提前填写的时刻 = 上班时刻 − 提前护栏（Q7 补充②）
    pub early_opens_at: FactoryTime,
    /// 迟交护栏截止 = 下班时刻 + 迟交护栏：此刻之前到达的班后提交仍算原班次；
    /// 此刻之后仍无有效提交才冻结判定漏检（业务规格 第 7 条）
    pub late_guard_ends_at: FactoryTime,
}

impl ShiftTimes {
    /// 漏检冻结时点（= 迟交护栏截止）。
    pub fn missing_frozen_at(&self) -> FactoryTime {
        self.late_guard_ends_at
    }

    /// 某时刻提交的时效（口径见 [`Timing`]）；一段日期要判很多份提交时，先算好各班次的关键时刻再逐份比。
    pub fn timing_of(&self, submitted_at: &FactoryTime) -> Timing {
        if *submitted_at < self.starts_at {
            Timing::Early
        } else if *submitted_at <= self.window_closes_at {
            Timing::OnTime
        } else if *submitted_at < self.ends_at {
            Timing::Late
        } else if *submitted_at <= self.late_guard_ends_at {
            Timing::AfterShift
        } else {
            Timing::BeyondGuard
        }
    }
}

/// 某日某班的关键时刻。
pub fn shift_times(day: NaiveDate, shift: Shift) -> ShiftTimes {
    let starts_at = at(day, shift.start());
    let end_day = if shift.ends_next_day() { day + Duration::days(1) } else { day };
    let ends_at = at(end_day, shift.end());
    ShiftTimes {
        starts_at,
        window_closes_at: starts_at + fill_window(),
        ends_at,
        early_opens_at: starts_at - early_fill_lead(),
        late_guard_ends_at: ends_at + late_submission_grace(),
    }
}

/// 某时刻所属的（归属日期, 班次）。归属按班次起始日（业务规格 第 6 条：晚班 00:00 起的班归当日）。
pub fn shift_of(moment: &FactoryTime) -> (NaiveDate, Shift) {
    let local = to_factory(moment);
    let clock = local.time();
    let day = local.date_naive();
    if clock >= Shift::Mid.start() {
        (day, Shift::Mid)
    } else if clock >= Shift::Early.start() {
        (day, Shift::Early)
    } else {
        (day, Shift::Night)
    }
}

/// 前一班（step=-1）或后一班（step=+1）。晚班的前一班是前一天的中班。
pub fn neighbor_shift(day: NaiveDate, shift: Shift, step: i64) -> (NaiveDate, Shift) {
    let index = shift.index() + step;
    let day_shift = index.div_euclid(3);
    let position = index.rem_euclid(3) as usize;
    (day + Duration::days(day_shift), SHIFTS_IN_ORDER[position])
}

/// 提交时效（业务规格 第 6 条；Q7：班次由操作者自选，按所选班次与服务器收到时间的关系标注）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// 所选班次上班前提交（提前护栏内）=「提前填写」：只标注不标红，计入所选班次的完成
    Early,
    /// 填写窗口内提交=按时
    OnTime,
    /// 窗口过后、本班结束前提交=逾期补填（照常记录、单独标记、不算按时）
    Late,
    /// 本班结束后、迟交护栏内到达=逾期补填（班后迟交），仍算原班次
    AfterShift,
    /// 迟交护栏之后才到（采集端会拦，正常到不了主系统）：内容照收，不计原班次完成
    BeyondGuard,
}

impl Timing {
    /// 库里存的键。
    pub fn key(self) -> &'static str {
        match self {
            Timing::Early => "early",
            Timing::OnTime => "ontime",
            Timing::Late => "late",
            Timing::AfterShift => "after_shift",
            Timing::BeyondGuard => "beyond_guard",
        }
    }

    /// 中文名。
    pub fn name(self) -> &'static str {
        match self {
            Timing::Early => "提前填写",
            Timing::OnTime => "按时",
            Timing::Late => "逾期补填",
            Timing::AfterShift => "逾期补填（班后迟交）",
            Timing::BeyondGuard => "超出迟交护栏（不计完成）",
        }
    }

    /// 由库里的键还原。
    pub fn from_key(key: &str) -> Option<Timing> {
        [Timing::Early, Timing::OnTime, Timing::Late, Timing::AfterShift, Timing::BeyondGuard]
            .into_iter()
            .find(|t| t.key() == key)
    }

    /// 能否让班次算「已检」（超出迟交护栏的不算）。
    /// #27④（项目方 2026-12-14 裁定维持现状，业务规格 第 6 条）：早于提前护栏的提交仍归为 `Timing::Early`，
    /// 计入本班完成与按时，仅在主系统导入时留一条中危标红「早于提前护栏的提交」供设备员复核。
    pub fn completes_shift(self) -> bool {
        !matches!(self, Timing::BeyondGuard)
    }
}

/// 按服务器收到时间与所选班次的关系判定一次提交的时效（业务规格 第 6 条、Q7、#27④）。
pub fn classify_timing(day: NaiveDate, shift: Shift, submitted_at: &FactoryTime) -> Timing {
    shift_times(day, shift).timing_of(submitted_at)
}

/// 填表页上可选的一个班次。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShiftChoice {
    /// 归属日期
    pub day: NaiveDate,
    /// 班次
    pub shift: Shift,
    /// 与当前时刻的关系
    pub relation: Relation,
}

/// 可选班次与当前时刻的关系（Q7 补充①②）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// 上一班（仍在其班后迟交护栏内）
    Previous,
    /// 当前班
    Current,
    /// 下一班（已进入其班前提前护栏）
    Next,
}

impl ShiftChoice {
    /// 表单与链接里用的取值，如 2026-12-21.night。
    pub fn value(&self) -> String {
        format!("{}.{}", self.day, self.shift.key())
    }

    /// 完整归属标签，如「12 月 21 日 晚班（00:00–08:30）」。
    pub fn label(&self) -> String {
        shift_label(self.day, self.shift)
    }
}

/// 把 2026-12-21.night 解析回（日期, 班次）；格式不对返回 None。
pub fn parse_shift_choice_value(text: &str) -> Option<(NaiveDate, Shift)> {
    let (day_text, key) = text.split_once('.')?;
    let day = NaiveDate::parse_from_str(day_text.trim(), "%Y-%m-%d").ok()?;
    Some((day, Shift::from_key(key.trim())?))
}

/// 某时刻填表页可选的班次与默认选中项（Q7 补充①②，项目方 2026-12-11 定版）。
///
/// 只许选：当前班；上一班（仍在其班后迟交护栏内）；下一班（已进入其班前提前护栏）。范围之外的班次不出现。
/// 默认：正处某班内默认该班；已进入下一班提前护栏则默认下一班（填表页先弹窗二次确认）。
/// 返回（按时间先后的可选项, 默认项）。
pub fn selectable_shifts(moment: &FactoryTime) -> (Vec<ShiftChoice>, ShiftChoice) {
    let local = to_factory(moment);
    let (current_day, current_shift) = shift_of(&local);
    let mut choices = Vec::new();
    let (previous_day, previous_shift) = neighbor_shift(current_day, current_shift, -1);
    if local <= shift_times(previous_day, previous_shift).late_guard_ends_at {
        choices.push(ShiftChoice { day: previous_day, shift: previous_shift, relation: Relation::Previous });
    }
    let current = ShiftChoice { day: current_day, shift: current_shift, relation: Relation::Current };
    choices.push(current);
    let (next_day, next_shift) = neighbor_shift(current_day, current_shift, 1);
    let mut default = current;
    if local >= shift_times(next_day, next_shift).early_opens_at {
        default = ShiftChoice { day: next_day, shift: next_shift, relation: Relation::Next };
        choices.push(default);
    }
    (choices, default)
}

/// 完整归属标签，如「12 月 21 日 晚班（00:00–08:30）」（Q7 补充⑥：显式展示归属日期与班次）。
/// 归属日期按所选班次的计划起始时间算，不按提交日。
pub fn shift_label(day: NaiveDate, shift: Shift) -> String {
    format!("{} 月 {} 日 {}（{}）", day.month(), day.day(), shift.name(), shift.span_text())
}

/// 点检月：上月 21 日至本月 20 日（业务规格 第 10 条，对齐现行 20 号收表习惯）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectionMonth {
    /// 首日（上月 21 日）
    pub first_day: NaiveDate,
    /// 末日（本月 20 日）
    pub last_day: NaiveDate,
}

/// 点检月切分日：每月 20 日收口，21 日起算下一个点检月（业务规格 第 10 条）。
pub const INSPECTION_MONTH_CLOSING_DAY: u32 = 20;

impl InspectionMonth {
    /// 区间文字，如「2026-11-21 ~ 2026-12-20」。
    pub fn label(&self) -> String {
        format!("{} ~ {}", self.first_day, self.last_day)
    }

    /// 以截止月命名的短标签，如 2026-12 表示 2026-11-21 ~ 2026-12-20。
    pub fn file_label(&self) -> String {
        self.last_day.format("%Y-%m").to_string()
    }

    /// 由短标签（YYYY-MM，截止月）还原。
    pub fn from_file_label(text: &str) -> Option<InspectionMonth> {
        let day = NaiveDate::parse_from_str(&format!("{}-{:02}", text.trim(), INSPECTION_MONTH_CLOSING_DAY), "%Y-%m-%d").ok()?;
        Some(inspection_month_of(day))
    }

    /// 点检月内的每一天。
    pub fn days(&self) -> Vec<NaiveDate> {
        days_between(self.first_day, self.last_day)
    }
}

/// day 所在的点检月。例：12-20 属于 11-21~12-20；12-21 属于 12-21~次年 01-20。
pub fn inspection_month_of(day: NaiveDate) -> InspectionMonth {
    let (first, last_year, last_month) = if day.day() > INSPECTION_MONTH_CLOSING_DAY {
        let first = NaiveDate::from_ymd_opt(day.year(), day.month(), INSPECTION_MONTH_CLOSING_DAY + 1).expect("合法日期");
        if day.month() == 12 { (first, day.year() + 1, 1) } else { (first, day.year(), day.month() + 1) }
    } else {
        let (year, month) = if day.month() == 1 { (day.year() - 1, 12) } else { (day.year(), day.month() - 1) };
        let first = NaiveDate::from_ymd_opt(year, month, INSPECTION_MONTH_CLOSING_DAY + 1).expect("合法日期");
        (first, day.year(), day.month())
    };
    InspectionMonth {
        first_day: first,
        last_day: NaiveDate::from_ymd_opt(last_year, last_month, INSPECTION_MONTH_CLOSING_DAY).expect("合法日期"),
    }
}

/// 自然周（周一至周日，周日收口），返回（周一, 周日）（业务规格 第 10 条周报口径）。
pub fn natural_week_of(day: NaiveDate) -> (NaiveDate, NaiveDate) {
    let monday = day - Duration::days(day.weekday().num_days_from_monday() as i64);
    (monday, monday + Duration::days(6))
}

/// 闭区间 [first, last] 内的每一天。
pub fn days_between(first: NaiveDate, last: NaiveDate) -> Vec<NaiveDate> {
    let mut days = Vec::new();
    let mut day = first;
    while day <= last {
        days.push(day);
        day += Duration::days(1);
    }
    days
}

/// 解析 yyyy-mm-dd；空串或格式不对返回 None（页面参数用，避免 500）。
pub fn parse_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok()
}

/// 解析应检班次文本：「早,中,晚」「早班、中班」或英文键串；空值按三班全检（业务规格 第 9 条新设备默认）。
/// 返回按时间先后排好的英文键串；有认不出的班次名返回 Err（给导入人看的原因）。
pub fn parse_shift_plan(text: &str) -> Result<String, String> {
    let mut found = Vec::new();
    for token in text.split(|c: char| matches!(c, ',' | '，' | '、' | '/') || c.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let shift = Shift::from_chinese(token)
            .or_else(|| Shift::from_key(token))
            .ok_or_else(|| format!("应检班次无法识别：{text}（只能写 早/中/晚）"))?;
        found.push(shift);
    }
    let ordered: Vec<&str> = SHIFTS_IN_ORDER.iter().filter(|s| found.contains(s)).map(|s| s.key()).collect();
    Ok(if ordered.is_empty() { ALL_SHIFT_KEYS_TEXT.to_string() } else { ordered.join(",") })
}

/// 应检班次键串的中文写法，如「早班、中班」。
pub fn shift_plan_names(plan: &str) -> String {
    let names: Vec<&str> = SHIFTS_IN_ORDER
        .iter()
        .filter(|s| plan.split(',').any(|k| k == s.key()))
        .map(|s| s.name())
        .collect();
    if names.is_empty() { "（无）".to_string() } else { names.join("、") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moment(text: &str) -> FactoryTime {
        parse_moment(text).expect("合法时刻")
    }

    fn day(text: &str) -> NaiveDate {
        parse_date(text).expect("合法日期")
    }

    #[test]
    fn 班次归属按起始日_晚班零点起归当日() {
        assert_eq!(shift_of(&moment("2026-12-21T00:10:00+08:00")), (day("2026-12-21"), Shift::Night));
        assert_eq!(shift_of(&moment("2026-12-21T08:30:00+08:00")), (day("2026-12-21"), Shift::Early));
        assert_eq!(shift_of(&moment("2026-12-21T23:59:00+08:00")), (day("2026-12-21"), Shift::Mid));
        // UTC 时刻先换算到厂区时间再判
        assert_eq!(shift_of(&moment("2026-12-20T16:10:00Z")), (day("2026-12-21"), Shift::Night));
    }

    #[test]
    fn 时刻解析_定长格式按位取数与通用解析结果相同_别的写法照样认() {
        let now = factory_now();
        for minutes in 0..3000 {
            let text = moment_text(&(now - Duration::seconds(minutes * 7919)));
            assert_eq!(parse_moment(&text), DateTime::parse_from_rfc3339(&text).ok(), "{text}");
        }
        assert_eq!(parse_moment("2026-12-21T00:10:00Z"), DateTime::parse_from_rfc3339("2026-12-21T00:10:00Z").ok());
        assert!(parse_moment("2026-12-21 08:30:00").is_some() && parse_moment("2026-12-21T08:30").is_some());
        for bad in ["", "2026-13-21T08:30:00.000000+08:00", "2026-12-21T25:30:00.000000+08:00", "2026-12-21T08:3x:00.000000+08:00", "2026-12-21"] {
            assert_eq!(parse_moment(bad), None, "{bad}");
        }
    }

    #[test]
    fn 时效分类覆盖窗口与护栏边界() {
        let d = day("2026-12-21");
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T08:00:00+08:00")), Timing::Early);
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T12:00:00+08:00")), Timing::OnTime);
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T12:00:01+08:00")), Timing::Late);
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T16:30:00+08:00")), Timing::AfterShift);
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T18:30:00+08:00")), Timing::AfterShift);
        assert_eq!(classify_timing(d, Shift::Early, &moment("2026-12-21T18:30:01+08:00")), Timing::BeyondGuard);
        // 中班下班在次日 00:00
        assert_eq!(classify_timing(d, Shift::Mid, &moment("2026-12-22T01:00:00+08:00")), Timing::AfterShift);
    }

    #[test]
    fn 可选班次_上一班护栏内与下一班提前护栏() {
        // 早班 09:00：上一班（晚班 08:30 下班）护栏到 10:30，仍可选；下一班中班 16:30 前 1 小时才开放
        let (choices, default) = selectable_shifts(&moment("2026-12-21T09:00:00+08:00"));
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].relation, Relation::Previous);
        assert_eq!(default.shift, Shift::Early);
        // 23:15：进入次日晚班的提前护栏，默认下一班（归 22 日）
        let (choices, default) = selectable_shifts(&moment("2026-12-21T23:15:00+08:00"));
        assert_eq!(default.relation, Relation::Next);
        assert_eq!((default.day, default.shift), (day("2026-12-22"), Shift::Night));
        assert_eq!(choices.last().map(|c| c.value()), Some("2026-12-22.night".to_string()));
        // 晚班 03:00：上一班是前一天中班（24:00 下班，护栏到 02:00），已过护栏不可选
        let (choices, _) = selectable_shifts(&moment("2026-12-22T03:00:00+08:00"));
        assert!(choices.iter().all(|c| c.relation != Relation::Previous));
    }

    #[test]
    fn 点检月按二十日切分() {
        let m = inspection_month_of(day("2026-12-20"));
        assert_eq!((m.first_day, m.last_day), (day("2026-11-21"), day("2026-12-20")));
        let m = inspection_month_of(day("2026-12-21"));
        assert_eq!((m.first_day, m.last_day), (day("2026-12-21"), day("2027-01-20")));
        let m = inspection_month_of(day("2027-01-05"));
        assert_eq!((m.first_day, m.last_day), (day("2026-12-21"), day("2027-01-20")));
        assert_eq!(m.file_label(), "2027-01");
        assert_eq!(InspectionMonth::from_file_label("2027-01"), Some(m));
    }

    #[test]
    fn 应检班次文本解析() {
        assert_eq!(parse_shift_plan("早,中,晚").as_deref(), Ok("night,early,mid"));
        assert_eq!(parse_shift_plan("早班、中班").as_deref(), Ok("early,mid"));
        assert_eq!(parse_shift_plan("").as_deref(), Ok(ALL_SHIFT_KEYS_TEXT));
        assert!(parse_shift_plan("夜班").is_err());
        assert_eq!(shift_plan_names("early,mid"), "早班、中班");
    }

    #[test]
    fn 归属标签与时段() {
        assert_eq!(shift_label(day("2026-12-21"), Shift::Mid), "12 月 21 日 中班（16:30–24:00）");
        assert_eq!(neighbor_shift(day("2026-12-21"), Shift::Night, -1), (day("2026-12-20"), Shift::Mid));
        assert_eq!(neighbor_shift(day("2026-12-21"), Shift::Mid, 1), (day("2026-12-22"), Shift::Night));
    }

    #[test]
    fn t33_中班24点整点与次日晚班提前护栏精确边界() {
        let d = day("2026-12-21");
        // 中班 23:59:59 仍在本班内（Late）；次日 00:00:00 整点即落入班后迟交（AfterShift），仍归 21 日中班
        assert_eq!(classify_timing(d, Shift::Mid, &moment("2026-12-21T23:59:59+08:00")), Timing::Late);
        assert_eq!(classify_timing(d, Shift::Mid, &moment("2026-12-22T00:00:00+08:00")), Timing::AfterShift);
        assert_eq!(classify_timing(d, Shift::Mid, &moment("2026-12-22T02:00:00+08:00")), Timing::AfterShift);
        assert_eq!(classify_timing(d, Shift::Mid, &moment("2026-12-22T02:00:01+08:00")), Timing::BeyondGuard);
        assert_eq!(shift_of(&moment("2026-12-22T00:00:00+08:00")), (day("2026-12-22"), Shift::Night));

        // 次日晚班提前护栏（默认 1 小时 = 23:00:00）：22:59:59 尚未开启，23:00:00 整点开启且默认选中次日晚班
        let (before_choices, before_default) = selectable_shifts(&moment("2026-12-21T22:59:59+08:00"));
        assert!(before_choices.iter().all(|c| c.relation != Relation::Next), "22:59:59 不应开放次日晚班");
        assert_eq!((before_default.day, before_default.shift, before_default.relation), (d, Shift::Mid, Relation::Current));

        let (at_choices, at_default) = selectable_shifts(&moment("2026-12-21T23:00:00+08:00"));
        assert_eq!(at_default.relation, Relation::Next);
        assert_eq!((at_default.day, at_default.shift), (day("2026-12-22"), Shift::Night));
        assert!(at_choices.iter().any(|c| c.day == day("2026-12-22") && c.shift == Shift::Night));
    }

    #[test]
    fn t33_二月平闰年与非跨年点检月边界() {
        // 1 月 21 日 ~ 2 月 20 日（31 天）
        let feb_2026 = inspection_month_of(day("2026-02-20"));
        assert_eq!((feb_2026.first_day, feb_2026.last_day), (day("2026-01-21"), day("2026-02-20")));
        assert_eq!(feb_2026.days().len(), 31);
        assert_eq!(feb_2026.file_label(), "2026-02");

        // 平年 2026：2 月 21 日 ~ 3 月 20 日（2 月只有 28 天：21..=28 共 8 天 + 3 月 1..=20 共 20 天 = 28 天）
        let mar_2026 = inspection_month_of(day("2026-02-21"));
        assert_eq!((mar_2026.first_day, mar_2026.last_day), (day("2026-02-21"), day("2026-03-20")));
        assert_eq!(mar_2026.days().len(), 28);
        assert_eq!(mar_2026.file_label(), "2026-03");
        assert_eq!(inspection_month_of(day("2026-03-20")), mar_2026);

        // 闰年 2028：2 月 21 日 ~ 3 月 20 日（含 2 月 29 日 = 29 天）
        let mar_2028 = inspection_month_of(day("2028-02-29"));
        assert_eq!((mar_2028.first_day, mar_2028.last_day), (day("2028-02-21"), day("2028-03-20")));
        assert_eq!(mar_2028.days().len(), 29);

        // 非 12→1 月常规跨月：3 月 21 日 ~ 4 月 20 日（31 天）、4 月 21 日 ~ 5 月 20 日（30 天）
        let apr_2026 = inspection_month_of(day("2026-03-21"));
        assert_eq!((apr_2026.first_day, apr_2026.last_day), (day("2026-03-21"), day("2026-04-20")));
        assert_eq!(apr_2026.days().len(), 31);
        let may_2026 = inspection_month_of(day("2026-04-21"));
        assert_eq!((may_2026.first_day, may_2026.last_day), (day("2026-04-21"), day("2026-05-20")));
        assert_eq!(may_2026.days().len(), 30);
    }
}
