//! 保养与精度检测计划（工单 #38，主系统，内网）：一级保养、二级保养、精度检测三类计划排在一张表里，带查重、
//! 精度检测间隔标红与两项指标跟踪。本文件只放常量、表单校验与纯计算；读写库在 `pg.rs`（主系统已是 PostgreSQL，
//! 本模块没有 SQLite 版）。
//!
//! 口径来源（需求文档 PROJECT-NOTES.md #38 节）：
//!   - 上报：一二级保养由各事业部设备员每月上报下月计划；精度检测由设备员每年年底上报下一年度计划，月表里的精度检测行
//!     由年度计划落到当月（同一张表，按计划日期所在月份归月）。
//!   - 查重（项目方点名）：同设备 + 同类型 + 同计划月份。项目方 2026-12-14 定「提示后还能报，但是后台会标红提醒设备管理部门」：
//!     命中时当场提示、确认后照样落库，计划表上该组标红，并给设备部门发一条系统内通知。
//!   - 精度检测间隔：距上次检测（或本年已排检测）超过阈值（默认 365 天，可配）的排期行标红提醒，能报、不拦截。
//!     上次检测时间由设备部门/设备员批量导入（项目方 2026-12-14 定「给个批量导入的地方」）。
//!     导入与上报共用一套日期认法（`read_date`）：数字只有落在合理区间里才当 Excel 日期序列号；只写年份（2026）、
//!     只写到月（2026.3）的不猜成当月，报认不出、逐行说明怎么写（工单 #78②，项目方 2026-12-23 定：这个日期用来算
//!     检测间隔是否超限，猜成当月 1 日可能差出近一个月）。
//!   - 二级保养：每个事业部每个月至少排一台（可多排），未达标的事业部在计划页标出。
//!   - 一级保养：各事业部年度总数指标由设备部门/管理员在后台设、可改、留痕；按已上报计划数累计年度进度，按缺口与剩余月份
//!     提前提醒补齐。
//!   - 只出表 + 指标提醒：不做执行回填核销（项目方 2026-12-13 定「放着待做」），计数一律按已上报计划数。
//!   - 按厂里模板出的 Excel（#61）在 `sheets`；页面表的字段：设备编号/名称、类型、计划日期、事业部、上报人，另加备注。
//!
//! 计数口径（本单定，交付记录里写明）：撤回的计划不计；同设备同类型同月份重复上报的只算一条（重复上报不虚增指标）。

use crate::templates_store::{ExcelFormatError, read_first_sheet};
use chrono::{Datelike, Duration, NaiveDate};
use serde::Serialize;
use std::collections::HashMap;

/// 类型：一级保养。
pub const KIND_LEVEL1: &str = "一级保养";
/// 类型：二级保养。
pub const KIND_LEVEL2: &str = "二级保养";
/// 类型：精度检测。
pub const KIND_PRECISION: &str = "精度检测";
/// 三种计划类型（表上按这个顺序排）。
pub const KINDS: [&str; 3] = [KIND_LEVEL1, KIND_LEVEL2, KIND_PRECISION];

/// 精度检测间隔阈值默认值（天）。
pub const DEFAULT_INTERVAL_DAYS: i64 = 365;
/// 阈值可设范围（天）。
pub const INTERVAL_DAYS_RANGE: (i64, i64) = (30, 3650);
/// 出表时点默认值：每月 20 号之后出下个月的合并计划表（与点检月 21 日节点衔接）。
pub const DEFAULT_PUBLISH_DAY: i64 = 20;
/// 出表时点可设范围（每月几号之后；到 28 号为止，每个月都有这一天）。
pub const PUBLISH_DAY_RANGE: (i64, i64) = (1, 28);
/// 一级保养年度指标上限（防手误多打几个零）。
pub const MAX_LEVEL1_TARGET: i64 = 100_000;
/// 备注、撤回原因最多几个字。
pub const MAX_NOTE_CHARS: usize = 200;
/// 计划日期最多排到明年年底（年底上报下一年度精度检测计划用得到，再远的没有意义）。
pub const MAX_YEARS_AHEAD: i32 = 1;
/// Excel 日期序列号的起点（年, 月, 日）：1900 日期系统，按 1899-12-30 起算即可绕开 1900-02-29 这个历史错误。
const EXCEL_SERIAL_EPOCH: (i32, u32, u32) = (1899, 12, 30);
/// 纯数字当 Excel 日期序列号认时，折算出来的日期最早只认到这一天（年, 月, 日；工单 #78②）。
/// 理由：导入人把年份、「年.月」、序号填进日期列时（2026、2026.3、3），当序列号折算全落在 1927 年以前
/// （四位以内的数字最多是第 9999 天），曾被悄悄存成 1905 年；而保养计划、上次精度检测都是近些年的事，
/// 2000 年这条线把这些误填全部挡住，又给老设备很久以前的检测日期留足余地。
const SERIAL_DATE_EARLIEST: (i32, u32, u32) = (2000, 1, 1);
/// 纯数字当 Excel 日期序列号认时，折算出来的日期最晚只认到这一天（年, 月, 日；工单 #78②）。
/// 理由：把年月、年月日连写成一个数（202603、20260315）折算出来远在本世纪之后，一并挡住；本世纪内的日期足够用。
const SERIAL_DATE_LATEST: (i32, u32, u32) = (2099, 12, 31);

/// 操作留痕：上报计划。
pub const AUDIT_REPORT: &str = "上报保养与精度检测计划";
/// 操作留痕：撤回计划。
pub const AUDIT_WITHDRAW: &str = "撤回保养与精度检测计划";
/// 操作留痕：设一级保养年度指标。
pub const AUDIT_QUOTA: &str = "设一级保养年度指标";
/// 操作留痕：改计划设置（精度检测间隔阈值、出表时点）。
pub const AUDIT_SETTINGS: &str = "改保养与精度检测计划设置";
/// 操作留痕：导入上次精度检测时间。
pub const AUDIT_LAST_TESTS: &str = "导入上次精度检测时间";
/// 系统内通知种类：计划重复上报（给设备部门）。
pub const NOTICE_DUPLICATE: &str = "计划重复上报";

/// 上次精度检测时间导入：表头在前几行内找。
pub const LAST_TEST_HEADER_SEARCH_ROWS: usize = 5;
/// 上次精度检测时间导入：日期列认这几个表头（任一即可）。
pub const LAST_TEST_DATE_HEADERS: [&str; 3] =
    ["上次精度检测日期", "上次精度检测时间", "上次检测日期"];
/// 上次精度检测时间导入：一次最多几行（整厂设备几百台，留足余量）。
pub const MAX_LAST_TEST_ROWS: usize = 5000;

/// 计划月份文本（YYYY-MM）。
pub fn month_text(year: i32, month: u32) -> String {
    format!("{year:04}-{month:02}")
}

/// 解析计划月份（YYYY-MM），返回（年, 月）。
pub fn parse_month(text: &str) -> Option<(i32, u32)> {
    let (year, month) = text.trim().split_once('-')?;
    if year.len() != 4 || month.len() != 2 {
        return None;
    }
    let (year, month) = (year.parse::<i32>().ok()?, month.parse::<u32>().ok()?);
    ((2000..=2100).contains(&year) && (1..=12).contains(&month)).then_some((year, month))
}

/// 某天所在的计划月份。
pub fn month_of(day: NaiveDate) -> String {
    month_text(day.year(), day.month())
}

/// 某天的下一个月（计划页默认看下月：每月上报的就是下月计划）。
pub fn next_month_of(day: NaiveDate) -> String {
    let (year, month) = if day.month() == 12 {
        (day.year() + 1, 1)
    } else {
        (day.year(), day.month() + 1)
    };
    month_text(year, month)
}

/// 前后相邻的月份（翻页用）。
pub fn shift_month(text: &str, delta: i32) -> Option<String> {
    let (year, month) = parse_month(text)?;
    let index = year * 12 + month as i32 - 1 + delta;
    let shifted = month_text(index.div_euclid(12), index.rem_euclid(12) as u32 + 1);
    parse_month(&shifted).map(|_| shifted)
}

/// 一年的 12 个计划月份。
pub fn year_months(year: i32) -> Vec<String> {
    (1..=12).map(|month| month_text(year, month)).collect()
}

/// 计划页给的设置。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Settings {
    /// 精度检测间隔阈值（天）
    pub interval_days: i64,
    /// 出表时点：每月几号之后出下个月的合并计划表
    pub publish_day: i64,
    /// 最后修改人（没改过为空）
    pub updated_by: Option<String>,
    /// 最后修改时刻
    pub updated_at: Option<String>,
}

/// 校验设置表单，返回（间隔阈值, 出表时点）；不合要求的文字给页面当场显示。
pub fn checked_settings(interval_days: &str, publish_day: &str) -> Result<(i64, i64), String> {
    let interval = interval_days
        .trim()
        .parse::<i64>()
        .map_err(|_| "精度检测间隔阈值要填整数天数".to_string())?;
    let (low, high) = INTERVAL_DAYS_RANGE;
    if !(low..=high).contains(&interval) {
        return Err(format!("精度检测间隔阈值要在 {low}–{high} 天之间"));
    }
    let day = publish_day
        .trim()
        .parse::<i64>()
        .map_err(|_| "出表时点要填每月几号（整数）".to_string())?;
    let (low, high) = PUBLISH_DAY_RANGE;
    if !(low..=high).contains(&day) {
        return Err(format!("出表时点要在每月 {low}–{high} 号之间"));
    }
    Ok((interval, day))
}

/// 下月合并计划表的出表状态说明：过了出表时点就能出表，之前还在上报。
pub fn publish_status(today: NaiveDate, publish_day: i64) -> (bool, String) {
    let next = next_month_of(today);
    if today.day() as i64 > publish_day {
        (
            true,
            format!(
                "已过每月 {publish_day} 号的出表时点，{next} 的合并计划表可以出表（之后再报的照样进表）"
            ),
        )
    } else {
        (
            false,
            format!("{next} 的计划正在上报，每月 {publish_day} 号之后出表"),
        )
    }
}

/// 校验过的一条新计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewPlan {
    /// 类型（KINDS 之一）
    pub kind: &'static str,
    /// 计划日期
    pub plan_date: NaiveDate,
    /// 备注（已截断）
    pub note: String,
}

impl NewPlan {
    /// 计划月份（YYYY-MM）。
    pub fn plan_month(&self) -> String {
        month_of(self.plan_date)
    }
}

/// 截到 MAX_NOTE_CHARS 字、去首尾空白。
pub fn clip_note(text: &str) -> String {
    text.trim().chars().take(MAX_NOTE_CHARS).collect()
}

/// 校验上报表单：类型、计划日期（不早于本月、不晚于明年年底）、备注。不合要求的文字给页面当场显示。
pub fn checked_new_plan(
    kind: &str,
    plan_date: &str,
    note: &str,
    today: NaiveDate,
) -> Result<NewPlan, String> {
    let kind = KINDS
        .iter()
        .copied()
        .find(|k| *k == kind.trim())
        .ok_or_else(|| format!("计划类型只能是 {}", KINDS.join("、")))?;
    let date = parse_any_date(plan_date)
        .ok_or_else(|| "计划日期格式不对，请按 2027-01-15 这样填".to_string())?;
    let this_month = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).expect("合法日期");
    if date < this_month {
        return Err(format!("计划日期 {date} 已经过去：只能报本月及以后的计划"));
    }
    if date.year() > today.year() + MAX_YEARS_AHEAD {
        return Err(format!(
            "计划日期 {date} 太远：最多排到 {} 年年底",
            today.year() + MAX_YEARS_AHEAD
        ));
    }
    Ok(NewPlan {
        kind,
        plan_date: date,
        note: clip_note(note),
    })
}

/// 一段日期文字读出来的结果（[`read_date`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DateReading {
    /// 完整的年月日
    Day(NaiveDate),
    /// 只有一个数字，又不是合理区间里的 Excel 日期序列号：只写年份的 2026、只写到月的 2026.3、序号 3、
    /// 把年月日连写的 20260315。一律不猜（工单 #78②，项目方 2026-12-23 定）
    BareNumber,
    /// 其它认不出的写法（含没填）
    Unrecognized,
}

/// 认几种常见的日期写法：2027-01-15、2027/1/15、2027.1.15、2027年1月15日、带时刻的「2027-01-15 08:00:00」，
/// 以及数值格里的 Excel 日期序列号（如 46402；只认合理区间，见 [`date_from_excel_serial`]）。认不出返回 None。
/// 只写年份、只写到月的（2026、2026.3）不猜成当月，按认不出处理（工单 #78②，项目方 2026-12-23 定）；
/// 上报计划与「上次精度检测时间」导入都走这里。
pub fn parse_any_date(text: &str) -> Option<NaiveDate> {
    match read_date(text) {
        DateReading::Day(date) => Some(date),
        DateReading::BareNumber | DateReading::Unrecognized => None,
    }
}

/// 读一段日期文字：先分「只有一个数字」与「写了年月日」两类，各按各的规矩认。
fn read_date(text: &str) -> DateReading {
    let text = text.trim();
    if is_bare_number(text) {
        // 只有一个数字：是合理区间里的 Excel 日期序列号就认，别的都不是日期
        let serial_date = text.parse::<f64>().ok().and_then(date_from_excel_serial);
        return serial_date.map_or(DateReading::BareNumber, DateReading::Day);
    }
    let head = text.split([' ', 'T']).next().unwrap_or(text);
    let normalized: String = head
        .replace(['/', '.'], "-")
        .replace('年', "-")
        .replace('月', "-")
        .replace('日', "");
    let mut parts = normalized.split('-').filter(|p| !p.is_empty());
    let (Some(year), Some(month), Some(day)) = (parts.next(), parts.next(), parts.next()) else {
        return DateReading::Unrecognized;
    };
    if parts.next().is_some() || year.len() != 4 {
        return DateReading::Unrecognized;
    }
    let date = || NaiveDate::from_ymd_opt(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    date().map_or(DateReading::Unrecognized, DateReading::Day)
}

/// 是不是「只有一个数字」：全是数字，最多带一个小数点（2026、46402、2026.3）。写了分隔的年月日（2027.1.15）不算。
fn is_bare_number(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_digit())
        && text.chars().all(|c| c.is_ascii_digit() || c == '.')
        && text.matches('.').count() <= 1
}

/// Excel 日期序列号折算成日期：只认折算后落在 [`SERIAL_DATE_EARLIEST`]–[`SERIAL_DATE_LATEST`] 之间的（含两头），
/// 区间外的数字不是日期（工单 #78②，理由见两个常量）。小数部分是当天的时刻，不看。
fn date_from_excel_serial(serial: f64) -> Option<NaiveDate> {
    let ymd = |(year, month, day): (i32, u32, u32)| NaiveDate::from_ymd_opt(year, month, day);
    let epoch = ymd(EXCEL_SERIAL_EPOCH)?;
    let days_since_epoch = |date: NaiveDate| (date - epoch).num_days() as f64;
    let day_number = serial.floor();
    let reasonable = days_since_epoch(ymd(SERIAL_DATE_EARLIEST)?)..=days_since_epoch(ymd(SERIAL_DATE_LATEST)?);
    if !reasonable.contains(&day_number) {
        return None;
    }
    epoch.checked_add_signed(Duration::days(day_number as i64))
}

/// 导入时日期认不出，给导入人看的原因：填的是什么、应该怎么写（哪一行、哪台设备由页面上的行号、编号两列给出）。
fn unrecognized_date_reason(text: &str, reading: DateReading) -> String {
    match reading {
        DateReading::BareNumber => format!(
            "日期「{text}」认不出来：只有一个数字，不是完整的年月日（只写年份、只写到月、把年月日连写成一串都不认）。请写成 2026-03-15 这样的完整日期"
        ),
        DateReading::Day(_) | DateReading::Unrecognized => {
            format!("日期「{text}」认不出来，请按 2026-03-15 这样填")
        }
    }
}

/// 一行计划（页面显示用；状态标记由读库时算好填上）。
#[derive(Debug, Clone, Serialize)]
pub struct PlanRow {
    /// 计划行 id
    pub id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub device_code: String,
    /// 设备名称
    pub device_name: String,
    /// 事业部（上报时设备所属事业部）
    pub division: String,
    /// 类型
    pub kind: String,
    /// 计划日期（YYYY-MM-DD）
    pub plan_date: String,
    /// 计划月份（YYYY-MM）
    pub plan_month: String,
    /// 备注
    pub note: String,
    /// 上报人
    pub reported_by: String,
    /// 上报时刻
    pub reported_at: String,
    /// 上报时命中查重、提示后坚持上报
    pub dup_confirmed: bool,
    /// 撤回时刻（没撤回为空）
    pub withdrawn_at: Option<String>,
    /// 撤回人
    pub withdrawn_by: Option<String>,
    /// 撤回原因
    pub withdraw_reason: Option<String>,
    /// 同设备同类型同月份没撤回的计划共几条（≥2 即重复，标红）
    pub same_group: i64,
    /// 精度检测间隔判定（只有精度检测行有）
    pub interval: Option<IntervalCheck>,
}

impl PlanRow {
    /// 是否重复上报（同设备同类型同月份没撤回的不止一条）。
    pub fn is_duplicate(&self) -> bool {
        self.withdrawn_at.is_none() && self.same_group > 1
    }
}

/// 精度检测间隔判定结果。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct IntervalCheck {
    /// 间隔起点日期（上次检测或更早一次已排检测；都没有为空）
    pub base_date: Option<String>,
    /// 间隔起点是什么：「上次检测」「已排检测」
    pub base_kind: Option<&'static str>,
    /// 间隔天数
    pub days: Option<i64>,
    /// 超过阈值（标红提醒，不拦截）
    pub over: bool,
    /// 没有上次检测时间、也没有更早的已排检测：判断不了，提示去导入
    pub missing_base: bool,
    /// 给页面的一句话
    pub text: String,
}

/// 精度检测间隔判定：起点取「上次检测日期」与「这台设备在本计划之前最近一次已排精度检测」中较晚的那个
/// （都只认早于本计划日期的）；间隔超过阈值标红提醒，但能报、不拦截。
pub fn precision_interval(
    plan_date: NaiveDate,
    last_tested: Option<NaiveDate>,
    earlier_planned: Option<NaiveDate>,
    threshold_days: i64,
) -> IntervalCheck {
    let last_tested = last_tested.filter(|d| *d < plan_date);
    let earlier_planned = earlier_planned.filter(|d| *d < plan_date);
    let base = match (last_tested, earlier_planned) {
        (Some(tested), Some(planned)) if planned > tested => Some((planned, "已排检测")),
        (Some(tested), _) => Some((tested, "上次检测")),
        (None, Some(planned)) => Some((planned, "已排检测")),
        (None, None) => None,
    };
    match base {
        None => IntervalCheck {
            base_date: None,
            base_kind: None,
            days: None,
            over: false,
            missing_base: true,
            text: "没有上次精度检测时间，判断不了间隔（请在「上次精度检测时间」页导入）".into(),
        },
        Some((date, kind)) => {
            let days = (plan_date - date).num_days();
            let over = days > threshold_days;
            let text = if over {
                format!("距{kind}（{date}）{days} 天，超过 {threshold_days} 天")
            } else {
                format!("距{kind}（{date}）{days} 天")
            };
            IntervalCheck {
                base_date: Some(date.to_string()),
                base_kind: Some(kind),
                days: Some(days),
                over,
                missing_base: false,
                text,
            }
        }
    }
}

/// 某事业部某月二级保养的达标情况。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Level2Status {
    /// 事业部
    pub division: String,
    /// 本月排了几台（去重设备）
    pub devices: i64,
    /// 达标：至少一台
    pub met: bool,
}

/// 二级保养月度达标：每个事业部每个月至少排一台（可多排）。counts：事业部 → 本月排了几台（去重设备）。
pub fn level2_status(divisions: &[String], counts: &HashMap<String, i64>) -> Vec<Level2Status> {
    divisions
        .iter()
        .map(|division| {
            let devices = counts.get(division).copied().unwrap_or(0);
            Level2Status {
                division: division.clone(),
                devices,
                met: devices >= 1,
            }
        })
        .collect()
}

/// 某事业部一级保养年度进度。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Level1Progress {
    /// 事业部
    pub division: String,
    /// 年份
    pub year: i32,
    /// 年度指标（没设为空）
    pub target: Option<i64>,
    /// 看到第几个月（1–12）
    pub month_index: u32,
    /// 1 月到看的这个月已排（台次）
    pub done: i64,
    /// 全年已排（台次，含看的这个月之后已经报上来的）
    pub done_year: i64,
    /// 按进度到这个月应排（台次）：指标 × 月数 / 12，向上取整
    pub expected: i64,
    /// 落后几台次
    pub behind: i64,
    /// 这个月之后还剩几个月
    pub months_left: i64,
    /// 要补齐全年指标，之后每月至少排几台次
    pub per_month_needed: i64,
    /// 要提醒（没设指标不提醒；落后于进度就提醒）
    pub alert: bool,
    /// 给页面的一句话
    pub text: String,
}

fn ceil_div(a: i64, b: i64) -> i64 {
    if b <= 0 { a } else { (a + b - 1).div_euclid(b) }
}

/// 一级保养年度进度与补齐提醒：monthly 是 1–12 月各月已排台次，month_index 是看到第几个月（计划页看的月份）。
/// 按「指标 × 已过月数 / 12」的均匀进度判落后，落后就提醒并给出之后每月至少要排几台，不等到年底才发现。
pub fn level1_progress(
    division: &str,
    year: i32,
    target: Option<i64>,
    monthly: &[i64; 12],
    month_index: u32,
) -> Level1Progress {
    let index = month_index.clamp(1, 12);
    let done: i64 = monthly[..index as usize].iter().sum();
    let done_year: i64 = monthly.iter().sum();
    let months_left = 12 - index as i64;
    let mut progress = Level1Progress {
        division: division.to_string(),
        year,
        target,
        month_index: index,
        done,
        done_year,
        expected: 0,
        behind: 0,
        months_left,
        per_month_needed: 0,
        alert: false,
        text: String::new(),
    };
    let Some(target) = target else {
        progress.text = format!("{year} 年还没设一级保养年度指标");
        return progress;
    };
    progress.expected = ceil_div(target * index as i64, 12);
    progress.behind = (progress.expected - done).max(0);
    let remaining = (target - done).max(0);
    progress.per_month_needed = if months_left > 0 {
        ceil_div(remaining, months_left)
    } else {
        remaining
    };
    progress.alert = progress.behind > 0;
    progress.text = if done >= target {
        format!("到 {index} 月已排 {done} 台次，已排满全年指标 {target}")
    } else if progress.alert && months_left > 0 {
        format!(
            "落后 {} 台次：按进度到 {index} 月应排 {}、已排 {done}；剩下 {months_left} 个月每月至少排 {} 台次才能补齐全年 {target}",
            progress.behind, progress.expected, progress.per_month_needed
        )
    } else if progress.alert {
        format!("全年指标 {target}，到年底只排了 {done}，还差 {remaining} 台次")
    } else {
        format!(
            "进度正常：到 {index} 月已排 {done}（按进度应排 {}），全年指标 {target}",
            progress.expected
        )
    };
    progress
}

/// 上次精度检测时间导入的一行（解析结果）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastTestLine {
    /// Excel 行号（从 1 起，给导入人对照）
    pub line: usize,
    /// 设备编号
    pub code: String,
    /// 日期或错误原因
    pub parsed: Result<(NaiveDate, String), String>,
}

/// 解析「上次精度检测时间」导入表：前 5 行内找含「设备编号」的表头行，日期列认 LAST_TEST_DATE_HEADERS 之一，
/// 「备注」列可选。编号为空的行跳过；坏行逐行给原因；日期不许晚于今天（是已经做过的检测）。
/// 日期的认法见 [`read_date`]：只写年份、只写到月的不猜，逐行说明该怎么写（工单 #78②）。
pub fn parse_last_tests(
    bytes: &[u8],
    today: NaiveDate,
) -> Result<Vec<LastTestLine>, ExcelFormatError> {
    let rows = read_first_sheet(bytes)?;
    let header = rows
        .iter()
        .take(LAST_TEST_HEADER_SEARCH_ROWS)
        .position(|row| row.iter().any(|t| t == "设备编号"))
        .ok_or_else(|| {
            ExcelFormatError("未找到表头行（前 5 行内需要有一行包含「设备编号」）".into())
        })?;
    let columns: HashMap<&str, usize> = rows[header]
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.is_empty())
        .map(|(i, t)| (t.as_str(), i))
        .collect();
    let date_column = LAST_TEST_DATE_HEADERS
        .iter()
        .find_map(|name| columns.get(name).copied())
        .ok_or_else(|| {
            ExcelFormatError(format!(
                "表头里没有日期列（列名用「{}」）",
                LAST_TEST_DATE_HEADERS[0]
            ))
        })?;
    let code_column = columns["设备编号"];
    let note_column = columns.get("备注").copied();
    let cell = |row: &Vec<String>, column: usize| row.get(column).cloned().unwrap_or_default();
    let mut lines = Vec::new();
    for (offset, row) in rows[header + 1..].iter().enumerate() {
        let code = cell(row, code_column).trim().to_string();
        if code.is_empty() {
            continue;
        }
        let line = header + 2 + offset;
        let date_text = cell(row, date_column);
        let parsed = match read_date(&date_text) {
            DateReading::Day(date) if date > today => {
                Err(format!("日期 {date} 晚于今天：这里填已经做过的检测"))
            }
            DateReading::Day(date) => Ok((
                date,
                note_column
                    .map(|c| clip_note(&cell(row, c)))
                    .unwrap_or_default(),
            )),
            _ if date_text.trim().is_empty() => Err("没填上次精度检测日期".to_string()),
            // 只写了年份、只写到月或别的认不出的写法：不猜，逐行说明（工单 #78②，项目方 2026-12-23 定）
            unrecognized => Err(unrecognized_date_reason(date_text.trim(), unrecognized)),
        };
        lines.push(LastTestLine { line, code, parsed });
    }
    if lines.len() > MAX_LAST_TEST_ROWS {
        return Err(ExcelFormatError(format!(
            "一次最多导入 {MAX_LAST_TEST_ROWS} 行，这个文件有 {} 行，请分几次导入",
            lines.len()
        )));
    }
    Ok(lines)
}

/// 「上次精度检测时间」填报表（xlsx）：列出范围内在用设备与现有值，设备部门/设备员填好日期列后原样导入。
/// rows：（设备编号, 设备名称, 事业部, 现有上次检测日期, 现有备注）。
pub fn last_test_sheet(
    rows: &[(String, String, String, Option<String>, String)],
) -> anyhow::Result<Vec<u8>> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("上次精度检测时间")?;
    let headers = [
        "设备编号",
        "设备名称",
        "事业部",
        LAST_TEST_DATE_HEADERS[0],
        "备注",
    ];
    let bold = rust_xlsxwriter::Format::new().set_bold();
    for (column, header) in headers.iter().enumerate() {
        sheet.write_string_with_format(0, column as u16, *header, &bold)?;
    }
    for (index, (code, name, division, date, note)) in rows.iter().enumerate() {
        let row = index as u32 + 1;
        sheet.write_string(row, 0, code)?;
        sheet.write_string(row, 1, name)?;
        sheet.write_string(row, 2, division)?;
        sheet.write_string(row, 3, date.as_deref().unwrap_or_default())?;
        sheet.write_string(row, 4, note)?;
    }
    sheet.set_column_width(0, 14)?;
    sheet.set_column_width(1, 22)?;
    sheet.set_column_width(2, 16)?;
    sheet.set_column_width(3, 18)?;
    sheet.set_column_width(4, 30)?;
    Ok(workbook.save_to_buffer()?)
}

/// PostgreSQL 读写。
pub mod pg;

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn 月份解析与翻页() {
        assert_eq!(parse_month("2027-01"), Some((2027, 1)));
        assert_eq!(parse_month("2027-1"), None);
        assert_eq!(parse_month("2027-13"), None);
        assert_eq!(next_month_of(day("2026-12-21")), "2027-01");
        assert_eq!(next_month_of(day("2026-11-05")), "2026-12");
        assert_eq!(shift_month("2027-01", -1).as_deref(), Some("2026-12"));
        assert_eq!(shift_month("2026-12", 1).as_deref(), Some("2027-01"));
        assert_eq!(year_months(2027).len(), 12);
    }

    #[test]
    fn 日期写法都认() {
        let expected = Some(day("2027-01-15"));
        for text in [
            "2027-01-15",
            "2027/1/15",
            "2027.1.15",
            "2027年1月15日",
            "2027-01-15 08:00:00",
            "46402",
        ] {
            assert_eq!(parse_any_date(text), expected, "{text}");
        }
        assert_eq!(parse_any_date("下个月"), None);
        assert_eq!(parse_any_date(""), None);
    }

    /// 工单 #78②：纯数字只有落在合理区间里才当 Excel 日期序列号。修复前「2026」「2026.3」被当成第 2026 天，
    /// 存成 1905-07-18；「2008.5」存成 1905-06-30；「3」存成 1900-01-02。
    #[test]
    fn t78_2_纯数字只在合理区间内才当序列号_年份与年点月认不出() {
        for text in ["2026", "2026.3", "2008.5", "3", "0", "202603", "20260315"] {
            assert_eq!(parse_any_date(text), None, "「{text}」不是完整日期");
        }
        // 合理区间的两头：2000-01-01（36526）到 2099-12-31（73050），区间外一天也不认
        assert_eq!(parse_any_date("36525"), None, "1999-12-31");
        assert_eq!(parse_any_date("36526"), Some(day("2000-01-01")));
        assert_eq!(parse_any_date("73050"), Some(day("2099-12-31")));
        assert_eq!(parse_any_date("73051"), None, "2100-01-01");
        // 区间里的序列号照认（数值格里带时刻的小数部分不影响日期）
        assert_eq!(parse_any_date("46000"), Some(day("2025-12-09")));
        assert_eq!(parse_any_date("46000.75"), Some(day("2025-12-09")));
        // 写明年月日的文本日期不受序列号区间限制
        assert_eq!(parse_any_date("1998-05-01"), Some(day("1998-05-01")));
    }

    /// 工单 #78②：「上次精度检测时间」导入遇到只写了年份、年.月的行，逐行给出看得懂的原因（填的是什么、应该怎么写），
    /// 不许悄悄存成 1905 年，也不猜成当月（项目方 2026-12-23 定）。
    #[test]
    fn t78_2_上次检测导入_只写年份或年点月的行给出原因() {
        let today = day("2026-12-14");
        let bytes = sheet(&[
            &["设备编号", "上次精度检测日期"],
            &["CNC-001", "2026"],
            &["CNC-002", "2026.3"],
            &["CNC-003", "2008.5"],
            &["CNC-004", "46000"],
        ]);
        let lines = parse_last_tests(&bytes, today).unwrap();
        let reason = |index: usize| lines[index].parsed.clone().unwrap_err();
        assert!(
            reason(0).contains("「2026」") && reason(0).contains("2026-03-15"),
            "{}",
            reason(0)
        );
        assert!(
            reason(1).contains("「2026.3」") && reason(1).contains("只写到月"),
            "{}",
            reason(1)
        );
        assert!(
            reason(2).contains("「2008.5」") && reason(2).contains("完整日期"),
            "{}",
            reason(2)
        );
        assert_eq!(
            lines[3].parsed,
            Ok((day("2025-12-09"), String::new())),
            "合理区间里的序列号照认"
        );
        assert_eq!(
            (lines[0].line, lines[1].line),
            (2, 3),
            "行号对得上 Excel 里的行"
        );
    }

    /// 工单 #78②：网页上报计划用的是同一个日期解析，纯数字当场提示格式不对（修复前是折成 1905 年后报「已经过去」）。
    #[test]
    fn t78_2_网页上报计划_纯数字提示格式不对_正常写法不回归() {
        let today = day("2026-12-14");
        for text in ["2027", "2027.1", "15"] {
            assert!(
                checked_new_plan("一级保养", text, "", today)
                    .unwrap_err()
                    .contains("格式不对"),
                "{text}"
            );
        }
        for text in ["2027-01-15", "2027/1/15", "2027.1.15", "46402"] {
            assert_eq!(
                checked_new_plan("一级保养", text, "", today)
                    .unwrap()
                    .plan_date,
                day("2027-01-15"),
                "{text}"
            );
        }
    }

    #[test]
    fn 上报校验_类型日期备注() {
        let today = day("2026-12-14");
        let plan = checked_new_plan("二级保养", "2027-01-08", "  换油 ", today).unwrap();
        assert_eq!(
            (plan.kind, plan.plan_month(), plan.note.as_str()),
            (KIND_LEVEL2, "2027-01".to_string(), "换油")
        );
        assert!(checked_new_plan("三级保养", "2027-01-08", "", today).is_err());
        assert!(
            checked_new_plan("一级保养", "2026-11-30", "", today)
                .unwrap_err()
                .contains("已经过去")
        );
        assert!(
            checked_new_plan("一级保养", "2026-12-01", "", today).is_ok(),
            "本月的可以报"
        );
        assert!(
            checked_new_plan("精度检测", "2028-01-01", "", today)
                .unwrap_err()
                .contains("太远")
        );
        assert!(
            checked_new_plan("精度检测", "2027-12-31", "", today).is_ok(),
            "年底报下一年度精度检测计划"
        );
        assert_eq!(
            checked_new_plan("一级保养", "2027-01-08", &"字".repeat(300), today)
                .unwrap()
                .note
                .chars()
                .count(),
            MAX_NOTE_CHARS
        );
    }

    #[test]
    fn 设置校验() {
        assert_eq!(checked_settings("365", "20"), Ok((365, 20)));
        assert!(checked_settings("10", "20").is_err());
        assert!(checked_settings("365", "31").is_err());
        assert!(checked_settings("一年", "20").is_err());
    }

    #[test]
    fn 出表状态_过了时点才出下月表() {
        assert!(!publish_status(day("2026-12-20"), 20).0);
        let (ready, text) = publish_status(day("2026-12-21"), 20);
        assert!(ready && text.contains("2027-01"));
    }

    #[test]
    fn 精度间隔_取较晚的起点_超阈值标红() {
        let check = precision_interval(day("2027-06-01"), Some(day("2026-05-01")), None, 365);
        assert_eq!(
            (check.days, check.over, check.base_kind),
            (Some(396), true, Some("上次检测"))
        );
        let check = precision_interval(
            day("2027-06-01"),
            Some(day("2026-05-01")),
            Some(day("2027-01-10")),
            365,
        );
        assert_eq!(
            (check.days, check.over, check.base_kind),
            (Some(142), false, Some("已排检测"))
        );
        let check = precision_interval(day("2027-06-01"), Some(day("2026-06-01")), None, 365);
        assert!(!check.over, "正好一年不算超过");
        let check = precision_interval(day("2027-06-01"), None, None, 365);
        assert!(check.missing_base && !check.over);
        let check = precision_interval(day("2027-06-01"), Some(day("2027-07-01")), None, 365);
        assert!(check.missing_base, "晚于计划日期的起点不算");
    }

    #[test]
    fn 二级达标_每个事业部至少一台() {
        let divisions = vec!["甲".to_string(), "乙".to_string()];
        let counts = HashMap::from([("甲".to_string(), 2)]);
        let status = level2_status(&divisions, &counts);
        assert!(status[0].met && status[0].devices == 2);
        assert!(!status[1].met && status[1].devices == 0);
    }

    #[test]
    fn 一级进度_落后提醒与补齐台次() {
        let mut monthly = [0i64; 12];
        monthly[0] = 2;
        monthly[1] = 1;
        let progress = level1_progress("甲", 2027, Some(24), &monthly, 3);
        assert_eq!(
            (progress.expected, progress.done, progress.behind),
            (6, 3, 3)
        );
        assert_eq!(
            (progress.months_left, progress.per_month_needed),
            (9, 3),
            "还差 21 台次，9 个月每月至少 3"
        );
        assert!(progress.alert && progress.text.contains("落后 3"));
        let progress = level1_progress("甲", 2027, Some(12), &[1; 12], 6);
        assert!(!progress.alert && progress.text.contains("进度正常"));
        let progress = level1_progress("甲", 2027, None, &monthly, 3);
        assert!(!progress.alert && progress.text.contains("没设"));
        let progress = level1_progress("甲", 2027, Some(3), &monthly, 2);
        assert!(!progress.alert && progress.text.contains("已排满"));
        let progress = level1_progress("甲", 2027, Some(30), &monthly, 12);
        assert!(progress.alert && progress.text.contains("还差 27"));
    }

    fn sheet(rows: &[&[&str]]) -> Vec<u8> {
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        for (r, row) in rows.iter().enumerate() {
            for (c, text) in row.iter().enumerate() {
                sheet.write_string(r as u32, c as u16, *text).unwrap();
            }
        }
        workbook.save_to_buffer().unwrap()
    }

    #[test]
    fn 上次检测导入_逐行给原因() {
        let today = day("2026-12-14");
        let bytes = sheet(&[
            &["上次精度检测时间导入"],
            &["设备编号", "设备名称", "上次精度检测日期", "备注"],
            &["CNC-001", "车床", "2026/3/15", "外委"],
            &["CNC-002", "铣床", "", ""],
            &["", "空行", "2026-01-01", ""],
            &["CNC-003", "磨床", "去年", ""],
            &["CNC-004", "镗床", "2027-01-01", ""],
        ]);
        let lines = parse_last_tests(&bytes, today).unwrap();
        assert_eq!(lines.len(), 4, "编号为空的行跳过");
        assert_eq!(lines[0].line, 3);
        assert_eq!(lines[0].parsed, Ok((day("2026-03-15"), "外委".into())));
        assert!(lines[1].parsed.as_ref().unwrap_err().contains("没填"));
        assert!(lines[2].parsed.as_ref().unwrap_err().contains("认不出来"));
        assert!(lines[3].parsed.as_ref().unwrap_err().contains("晚于今天"));
        assert!(
            parse_last_tests(&sheet(&[&["编号", "日期"]]), today).is_err(),
            "没有表头整表报错"
        );
        assert!(
            parse_last_tests(&sheet(&[&["设备编号", "日期"]]), today)
                .unwrap_err()
                .0
                .contains("日期列")
        );
    }

    #[test]
    fn 填报表能原样导回() {
        let today = day("2026-12-14");
        let bytes = last_test_sheet(&[
            (
                "CNC-001".into(),
                "车床".into(),
                "甲".into(),
                Some("2026-03-15".into()),
                "外委".into(),
            ),
            (
                "CNC-002".into(),
                "铣床".into(),
                "甲".into(),
                None,
                String::new(),
            ),
        ])
        .unwrap();
        let lines = parse_last_tests(&bytes, today).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].parsed, Ok((day("2026-03-15"), "外委".into())));
        assert!(lines[1].parsed.is_err(), "没填日期的行要提示");
    }
}
