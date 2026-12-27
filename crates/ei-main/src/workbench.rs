//! 设备员一屏待办工作台、长期免检到期提醒、异常清单筛选与 ERP 单号行内补录、摆渡链路告警（主系统，内网）——
//! #12 第 9、10、11 条与 #8 第 4 条三期补强（#20 三期「工作台」块）。
//!
//! 在双端架构里的位置：主系统管理端首页最上面的「一屏待办」与它背后的数据，外加后台定时线程里的链路告警。
//! 本模块只放业务规则与取数（可钉住时刻单测），页面处理在 web/pages_workbench.rs。
//!
//! 一、工作台五张卡（#12 第 9 条），一律按当前账号可见的设备与事业部（与各清单页同一口径，设备员只看本事业部）：
//!   ① 待复核标红数（突出高危）——业务规格 第 2 条；
//!   ② 本班「未按时·待补填」与上一班漏检数——业务规格 第 6、7 条（窗口关闭只提醒、迟交护栏后才判漏检）；
//!   ③ 进行中未关闭的异常事件，按持续时长倒序——业务规格 第 4 条；
//!   ④ 摆渡链路与后台队列状态——#2、#8；
//!   ⑤ 即将到期的免检设备（#12 第 10 条）：设了止期的闲置/封存/停运区间，到期前 24 小时起提醒「按期恢复在用」或「一键延期」。
//!      没设止期的长期免检（闲置/封存常见）不提醒——手动改回在用才恢复考核（业务规格 第 8 条①）。
//! 二、异常清单筛选（#12 第 11 条）：按 ERP 单号未填/已填、状态、持续超过 X 天筛选；导出沿用同一筛选并写进导出审计范围。
//!     ERP 单号行内补录：回车即存、留痕「原值 → 新值」，清空回车 = 删除。
//! 三、摆渡链路告警（#8 第 4 条三期补强）：心跳逐条记账（保留 30 天）、超时记链路中断并发通知（每次中断只记一次）、
//!     收到心跳记恢复、恢复且积压导入完后补判断流期间的漏检并留痕、双端时钟偏移告警。

use crate::devices::{Device, EXEMPT_STATUSES};
use crate::ledger::{ShiftLedger, ShiftState};
use crate::reporting::{EventFilter, EventRow};
use crate::scope::Scope;
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{FactoryTime, at, moment_text, neighbor_shift, parse_date, parse_moment, shift_of};
use serde::Serialize;

// ---------------------------------------------------------------------------------------------
// 一、工作台五张卡
// ---------------------------------------------------------------------------------------------

/// 免检到期提醒提前量（#12 第 10 条：到期前 24 小时）。
pub const EXEMPTION_EXPIRY_NOTICE_HOURS: i64 = 24;
/// 「一键延期」可选的天数（#12 第 10 条）：常见的再停一天、三天、一周；更长的到设备详情页重新设定。
pub const EXTEND_DAY_CHOICES: [i64; 3] = [1, 3, 7];
/// 工作台上「进行中异常」只列持续最久的这么几条，其余点卡片进异常清单看。
pub const TOP_OPEN_EVENTS: usize = 5;

/// 免检区间的结束时刻：止期当天的班次（含当天 00:00 起的晚班）都免检，次日 00:00 起的第一个班次恢复考核。
/// 业务规格 第 6 条：点检归属按班次起始日算，晚班 00:00 起的班归当日——「止期之后的第一个应检班次」就是止期次日的晚班。
pub fn exemption_ends_at(last_day: NaiveDate) -> FactoryTime {
    at(last_day + Duration::days(1), NaiveTime::MIN)
}

/// 一条即将到期的免检。
#[derive(Debug, Clone, Serialize)]
pub struct ExpiringExemption {
    /// 区间编号（device_status_periods.id）
    pub period_id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 闲置 / 封存 / 停运
    pub status: String,
    /// 起始日
    pub first_day: String,
    /// 止期
    pub last_day: String,
    /// 恢复考核时刻（「MM-DD HH:MM」）
    pub ends_at: String,
    /// 剩余整小时数
    pub hours_left: i64,
}

/// 取出的一条生效免检区间：（区间编号, 设备主键, 编号, 名称, 状态, 起始日, 止期）。
type ExemptionRow = (i64, i64, String, String, String, String, String);

/// expiring_exemptions 的换算段（不碰库）：结束时刻在 24 小时内的才提醒。
fn expiring_of(row: ExemptionRow, now: &FactoryTime) -> Option<ExpiringExemption> {
    let (period_id, device_id, code, name, status, first_day, last_day) = row;
    let ends_at = exemption_ends_at(parse_date(&last_day)?);
    let left = ends_at - *now;
    (left > Duration::zero() && left <= Duration::hours(EXEMPTION_EXPIRY_NOTICE_HOURS)).then(|| ExpiringExemption {
        period_id,
        device_id,
        code,
        name,
        status,
        first_day,
        last_day,
        ends_at: ends_at.format("%m-%d %H:%M").to_string(),
        hours_left: left.num_hours().max(0),
    })
}

/// 到期提醒操作的对象：（状态, 起始日, 止期）。
#[derive(Debug, Clone)]
pub struct DatedExemption {
    /// 区间编号
    pub id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 闲置 / 封存 / 停运
    pub status: String,
    /// 起始日
    pub first_day: String,
    /// 止期
    pub last_day: NaiveDate,
}

/// active_dated_exemption 的换算段（不碰库）：止期解析得了、状态是免检状态才算。
fn dated_exemption_of((id, device_id, status, first_day, last_day): (i64, i64, String, String, String)) -> Option<DatedExemption> {
    let last_day = parse_date(&last_day)?;
    EXEMPT_STATUSES.contains(&status.as_str()).then_some(DatedExemption { id, device_id, status, first_day, last_day })
}

/// 「按期恢复在用」的留痕文字与给人看的结果说明。
fn confirm_texts(period: &DatedExemption, device_code: &str) -> (String, String) {
    let resume_day = period.last_day + Duration::days(1);
    (
        format!("设备 {device_code}：{}区间 {}–{} 按期结束，{resume_day} 起恢复点检", period.status, period.first_day, period.last_day),
        format!("{device_code} 的{}免检 {} 到期，次日 00:00 起恢复点检（已确认）", period.status, period.last_day),
    )
}

/// 延期后排一条配置重发任务时用的任务对象说明（同一对象有未了结任务就不重复排）。
pub const PUBLISH_AFTER_EXTEND_SUBJECT: &str = "免检一键延期后重发配置";

/// 一键延期的新止期（只许 EXTEND_DAY_CHOICES 天）。
fn extended_last_day(period: &DatedExemption, days: i64) -> anyhow::Result<NaiveDate> {
    anyhow::ensure!(EXTEND_DAY_CHOICES.contains(&days), "延期天数只能是 1、3、7 天；更长的请进设备详情页重新设定");
    Ok(period.last_day + Duration::days(days))
}

/// 一键延期的留痕文字（原止期 → 新止期）。
fn extend_detail(period: &DatedExemption, new_last: NaiveDate, days: i64, device_code: &str) -> String {
    format!("设备 {device_code}：{}区间止期 {} → {new_last}（延 {days} 天）", period.status, period.last_day)
}

/// 配置重发任务的参数：不强制（内容没变就不发）。
fn publish_payload() -> serde_json::Value {
    serde_json::json!({"force": false})
}

/// flag_counts 里设备员范围要去掉的那类项（高危已初核、待部门终核）的 SQL 片段；全厂范围为空（两种库写法相同）。
fn staff_flag_exclusion(scope: &Scope) -> &'static str {
    if scope.is_whole_factory() { "" } else { " AND NOT (f.risk='high' AND f.staff_reviewed_at IS NOT NULL)" }
}

/// 班次提醒里的一台设备。
#[derive(Debug, Clone, Serialize)]
pub struct ShiftDevice {
    /// 设备档案主键
    pub id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
}

/// ② 本班「未按时·待补填」与上一班漏检。
#[derive(Debug, Clone, Serialize)]
pub struct ShiftReminders {
    /// 本班说明（「MM-DD 早班」）
    pub current_label: String,
    /// 上一班说明
    pub previous_label: String,
    /// 本班窗口已过仍未填的设备
    pub late: Vec<ShiftDevice>,
    /// 上一班漏检的设备
    pub missing: Vec<ShiftDevice>,
}

/// 班次提醒要载入的判定账日期范围（上一班所在日 ~ 本班所在日）。
pub(crate) fn shift_reminder_span(now: &FactoryTime) -> (NaiveDate, NaiveDate) {
    let (day, shift) = shift_of(now);
    let (previous_day, _) = neighbor_shift(day, shift, -1);
    (previous_day.min(day), day)
}

/// shift_reminders 的判定段（不碰库）：ledger 须覆盖 [`shift_reminder_span`]。
fn reminders_from_ledger(ledger: &ShiftLedger, now: &FactoryTime) -> ShiftReminders {
    let (day, shift) = shift_of(now);
    let (previous_day, previous_shift) = neighbor_shift(day, shift, -1);
    let brief = |device: &Device| ShiftDevice { id: device.id, code: device.code.clone(), name: device.name.clone() };
    let mut reminders = ShiftReminders {
        current_label: format!("{} {}", day.format("%m-%d"), shift.name()),
        previous_label: format!("{} {}", previous_day.format("%m-%d"), previous_shift.name()),
        late: Vec::new(),
        missing: Vec::new(),
    };
    for device in &ledger.devices {
        if ledger.state(device, day, shift, now) == ShiftState::WindowPassed {
            reminders.late.push(brief(device));
        }
        if ledger.state(device, previous_day, previous_shift, now) == ShiftState::Missing {
            reminders.missing.push(brief(device));
        }
    }
    reminders
}

/// ③ 的取数口径：只要进行中的、不含误报作废。
fn open_event_filter() -> EventFilter {
    EventFilter { only_open: true, include_voided: false, ..Default::default() }
}

/// ③ 的整理段（不碰库）：去掉待确认作废的，按持续时长从长到短。
fn by_duration(rows: Vec<EventRow>) -> Vec<EventRow> {
    let mut rows: Vec<EventRow> = rows.into_iter().filter(|row| row.void_state.is_empty()).collect();
    rows.sort_by(|a, b| b.duration_minutes.cmp(&a.duration_minutes));
    rows
}

/// ④ 摆渡链路与后台队列。
#[derive(Debug, Clone, Serialize)]
pub struct FerryAndQueue {
    /// unknown / ok / down（与 ferry_link::status 同口径）
    pub state: String,
    /// 最近一次心跳的处理时刻（「HH:MM」），没有为空
    pub last_heartbeat: String,
    /// 需关注的事项；为空 = 正常
    pub problems: Vec<String>,
    /// 主系统待处理任务数（只给能看队列的角色；None = 不显示）
    pub waiting: Option<i64>,
}

/// ④ 的换算段（不碰库）：row = 链路行（最近心跳处理时刻, 采集端积压），stats = 队列状态（不给看队列的角色为 None）。
fn ferry_and_queue_of(row: Option<(Option<String>, i64)>, now: &FactoryTime, stats: Option<&ei_core::task_queue::QueueStats>) -> FerryAndQueue {
    let last_at = row.as_ref().and_then(|(last, _)| last.as_deref().and_then(parse_moment));
    let backlog = row.map(|(_, backlog)| backlog).unwrap_or(0);
    let mut problems = Vec::new();
    let state = match last_at {
        None => {
            problems.push("还没收到过采集端心跳".to_string());
            "unknown"
        }
        Some(last) => {
            let silent = (*now - last).num_minutes();
            if silent > crate::ferry_link::heartbeat_timeout_minutes() {
                problems.push(format!("摆渡链路中断 {silent} 分钟"));
                "down"
            } else {
                "ok"
            }
        }
    };
    if backlog > 0 {
        problems.push(format!("采集端积压 {backlog} 条"));
    }
    let mut waiting = None;
    if let Some(stats) = stats {
        if stats.failed > 0 {
            problems.push(format!("后台任务失败 {} 个", stats.failed));
        }
        waiting = Some(stats.pending + stats.running);
    }
    FerryAndQueue { state: state.into(), last_heartbeat: last_at.map(|t| t.format("%H:%M").to_string()).unwrap_or_default(), problems, waiting }
}

/// 工作台五张卡的全部数据（交给模板 workbench_cards.html）。
#[derive(Debug, Clone, Serialize)]
pub struct Workbench {
    /// ① 待复核标红总数
    pub flags_total: i64,
    /// ① 其中高危
    pub flags_high: i64,
    /// ② 本班未按时 / 上一班漏检
    pub shifts: ShiftReminders,
    /// ③ 持续最久的几条进行中异常
    pub open_events: Vec<EventRow>,
    /// ③ 进行中异常总数
    pub open_event_total: usize,
    /// ④ 摆渡与队列
    pub ferry: FerryAndQueue,
    /// ⑤ 即将到期的免检
    pub expiring: Vec<ExpiringExemption>,
}

/// 五张卡拼成一屏（不碰库）：进行中异常只留持续最久的 TOP_OPEN_EVENTS 条，另记总数。
fn workbench_of(
    (flags_total, flags_high): (i64, i64),
    shifts: ShiftReminders,
    mut open_events: Vec<EventRow>,
    ferry: FerryAndQueue,
    expiring: Vec<ExpiringExemption>,
) -> Workbench {
    let open_event_total = open_events.len();
    open_events.truncate(TOP_OPEN_EVENTS);
    Workbench { flags_total, flags_high, shifts, open_events, open_event_total, ferry, expiring }
}

// ---------------------------------------------------------------------------------------------
// 二、异常清单筛选与 ERP 单号行内补录（#12 第 11 条）
// ---------------------------------------------------------------------------------------------

/// ERP 单号筛选（查询参数值, 文字）：空 = 全部。
pub const ERP_FILTERS: [(&str, &str); 3] = [("", "全部"), ("empty", "未填 ERP 单号"), ("filled", "已填 ERP 单号")];
/// 状态筛选（查询参数值, 文字）：空 = 全部。
pub const STATE_FILTERS: [(&str, &str); 3] = [("", "全部"), ("open", "进行中"), ("closed", "已恢复")];
/// 异常清单没选日期时默认往回看的天数（约一个点检月，与漏检名单、免检清单一致，工单 #86）。
const EVENT_LOOKBACK_DAYS: i64 = 31;
/// 只填了开始日期时的结束日期（排在所有真实日期之后）。
const FAR_FUTURE: chrono::NaiveDate = chrono::NaiveDate::from_ymd_opt(9999, 12, 31).expect("固定日期");
/// ERP 单号最长字数。
pub const ERP_ORDER_MAX_CHARS: usize = 50;

/// 异常清单筛选条件（页面与导出同一份）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EventListFilter {
    /// '' / empty / filled
    pub erp: String,
    /// '' / open / closed
    pub state: String,
    /// 持续超过几天（0 = 不限）
    pub min_days: i64,
    /// 归属、设备、日期（工单 #67 ①；日期 = 与这段时间有交集的事件）
    #[serde(skip)]
    pub unit: crate::web::ListFilter,
}

impl EventListFilter {
    /// 从查询参数读（不认识的值按「全部」；min_days 取非负整数，0 = 不限）。
    pub fn from_query(get: impl Fn(&str) -> Option<String>) -> EventListFilter {
        let pick = |key: &str, table: &[(&str, &str)]| get(key).filter(|v| table.iter().any(|(k, _)| k == v)).unwrap_or_default();
        EventListFilter {
            erp: pick("erp", &ERP_FILTERS),
            state: pick("state", &STATE_FILTERS),
            min_days: get("min_days").and_then(|v| v.trim().parse::<i64>().ok()).unwrap_or(0).max(0),
            unit: Default::default(),
        }
    }

    /// 同 [`Self::from_query`]，连归属、设备、日期一起读：页面与后台导出任务用同一份解析，导出的就是页面上看到的那些。
    pub fn with_unit(get: impl Fn(&str) -> Option<String>) -> EventListFilter {
        EventListFilter { unit: crate::web::ListFilter::from_query(&get), ..EventListFilter::from_query(&get) }
    }

    /// 选了日期没有（只填一头也算）。
    fn has_period(&self) -> bool {
        self.unit.first.is_some() || self.unit.last.is_some()
    }

    /// 取数口径（页面、导出共用；全部条件交给库里筛，工单 #86）。
    /// 日期 = 与这段时间有交集的事件：没选日期时看近 [`EVENT_LOOKBACK_DAYS`] 天，还没恢复的不论多久以前开始都在内；
    /// 只填了一头的，另一头放到最远（可以查更早的）。
    pub fn base_filter(&self, include_voided: bool, today: chrono::NaiveDate) -> EventFilter {
        let first = if self.has_period() { self.unit.first.unwrap_or(chrono::NaiveDate::MIN) } else { today - chrono::Duration::days(EVENT_LOOKBACK_DAYS) };
        EventFilter {
            only_open: self.state == "open",
            only_closed: self.state == "closed",
            include_voided,
            period: Some((first, self.unit.last.unwrap_or(FAR_FUTURE))),
            erp_filled: match self.erp.as_str() {
                "filled" => Some(true),
                "empty" => Some(false),
                _ => None,
            },
            min_days: self.min_days,
            unit: self.unit.clone(),
            ..Default::default()
        }
    }

    /// 没选日期时说明默认看哪一段（页面、导出审计与任务说明里写明，免得把「近一个月」当成「全部」）；选了日期返回空。
    pub fn default_period_text(&self) -> String {
        match (self.has_period(), self.state.as_str()) {
            (true, _) | (false, "open") => String::new(),
            (false, "closed") => format!("近 {EVENT_LOOKBACK_DAYS} 天内恢复的"),
            (false, _) => format!("还没恢复的，以及近 {EVENT_LOOKBACK_DAYS} 天内恢复的"),
        }
    }

    /// 筛选条件连同默认日期范围的说明（导出审计、任务说明用）。
    pub fn text_with_period(&self) -> String {
        let period = self.default_period_text();
        if period.is_empty() { self.text() } else { format!("{}；没选日期，只含{period}", self.text()) }
    }

    /// 筛选条件的文字说明（页面与导出审计范围里写明）。
    pub fn text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (value, table) in [(&self.erp, &ERP_FILTERS), (&self.state, &STATE_FILTERS)] {
            if let Some((_, label)) = table.iter().find(|(k, _)| !k.is_empty() && k == value) {
                parts.push(label.to_string());
            }
        }
        if self.min_days > 0 {
            parts.push(format!("持续超过 {} 天", self.min_days));
        }
        parts.extend(self.unit.text());
        if parts.is_empty() { "不筛选".into() } else { parts.join("、") }
    }

    /// 带回筛选的查询串（不含「?」；导出链接与行内补录的表单地址用，保证不丢筛选）。
    pub fn query_string(&self) -> String {
        let mut pairs = Vec::new();
        if !self.erp.is_empty() {
            pairs.push(format!("erp={}", self.erp));
        }
        if !self.state.is_empty() {
            pairs.push(format!("state={}", self.state));
        }
        if self.min_days > 0 {
            pairs.push(format!("min_days={}", self.min_days));
        }
        let unit = self.unit.query_string();
        if !unit.is_empty() {
            pairs.push(unit);
        }
        pairs.join("&")
    }
}

/// 行内补录的输入整理：去首尾空白、截到 ERP_ORDER_MAX_CHARS 字。
fn erp_order_input(input: &str) -> String {
    input.trim().chars().take(ERP_ORDER_MAX_CHARS).collect()
}

/// 行内补录的留痕文字（原值 → 新值，空值写「（空）」）与给人看的说明。
fn erp_order_texts(event_id: i64, code: &str, item_name: &str, old: &str, new: &str) -> (String, String) {
    let shown = |text: &str| if text.is_empty() { "（空）".to_string() } else { text.to_string() };
    let message = if new.is_empty() { format!("已清空 {code} {item_name} 的 ERP 单号") } else { format!("已保存 {code} {item_name} 的 ERP 单号") };
    (format!("事件 {event_id}（{code} {item_name}）：{} → {}", shown(old), shown(new)), message)
}

// ---------------------------------------------------------------------------------------------
// 三、摆渡链路告警（#8 第 4 条三期补强）
// ---------------------------------------------------------------------------------------------

/// 心跳记录保留天数（排查断流用；每 5 分钟一行，30 天约 8600 行）。
pub const HEARTBEAT_RETENTION_DAYS: i64 = 30;
/// 默认的双端时钟差告警阈值（秒）：#8 第 4 条「超 60 秒」；可用环境变量 FERRY_CLOCK_SKEW_SECONDS 调整。
pub const DEFAULT_CLOCK_SKEW_LIMIT_SECONDS: f64 = 60.0;
/// 链路中断通知的种类（notifications.kind）。
pub const NOTICE_FERRY_LINK_DOWN: &str = "摆渡链路中断";
/// 系统动作的留痕操作人。
const SYSTEM_ACTOR: &str = "系统";

/// 双端时钟差告警阈值（秒）。
pub fn clock_skew_limit_seconds() -> f64 {
    std::env::var("FERRY_CLOCK_SKEW_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_CLOCK_SKEW_LIMIT_SECONDS)
}

/// 时钟差下界（秒）：采集端发出 − 主系统处理。摆渡延迟不会是负数，所以「采集端时钟 − 主系统时钟」≥ 这个值。
fn skew_low_seconds(sent_at: &FactoryTime, now: &FactoryTime) -> f64 {
    (*sent_at - *now).num_milliseconds() as f64 / 1000.0
}

/// 链路恢复留痕的文字。
fn recovery_detail(down_since: &str) -> String {
    format!("自 {} 起中断的摆渡链路重新收到心跳；积压导入完后补跑漏检判定", short_moment(down_since))
}

/// 时刻文本截到分钟（「YYYY-MM-DD HH:MM」）。
fn short_moment(text: &str) -> String {
    text.chars().take(16).collect::<String>().replace('T', " ")
}

/// 最后一次心跳（处理时刻文本）到 now 是否超过链路超时：超时返回（最后心跳时刻, 超时分钟数），否则（或时刻解析不了）None。
fn link_timed_out(last_text: &str, now: &FactoryTime) -> Option<(FactoryTime, i64)> {
    let last_at = parse_moment(last_text)?;
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    ((*now - last_at).num_minutes() > timeout).then_some((last_at, timeout))
}

/// 链路持续中断再提醒间隔（小时，#30①；可用 FERRY_OUTAGE_REMIND_HOURS 调整，默认 24 小时每日一次）。
pub const DEFAULT_OUTAGE_REMIND_HOURS: i64 = 24;

/// 读取链路持续中断再提醒间隔（小时，至少 1 小时，默认 24）。
pub fn outage_remind_hours() -> i64 {
    std::env::var("FERRY_OUTAGE_REMIND_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(DEFAULT_OUTAGE_REMIND_HOURS)
}

/// 一段未恢复的链路中断是否到了下一次持续提醒时刻（距上次提醒或首次检出 >= 间隔小时，#30①）。
pub(crate) fn outage_reminder_due(detected_at: &str, last_reminded_at: Option<&str>, now: &FactoryTime) -> bool {
    let anchor = last_reminded_at.unwrap_or(detected_at);
    parse_moment(anchor).is_some_and(|at| (*now - at) >= Duration::hours(outage_remind_hours()))
}

/// 判出链路中断时发的通知正文、通知去重键与留痕文字。
pub(crate) struct LinkDownNotice {
    body: String,
    dedupe_key: String,
    audit_detail: String,
}

fn link_down_notice(last_text: &str, last_at: &FactoryTime, timeout: i64) -> LinkDownNotice {
    LinkDownNotice {
        body: format!(
            "自 {} 起超过 {timeout} 分钟没收到采集端心跳。期间到点的班次暂不下漏检结论（显示「待摆渡确认」），链路恢复、积压数据导入后自动补判。请检查摆渡通道与采集端服务。",
            last_at.format("%m-%d %H:%M")
        ),
        dedupe_key: format!("摆渡链路中断:{last_text}"),
        audit_detail: format!("最后一次心跳 {}，超过 {timeout} 分钟未收到", short_moment(last_text)),
    }
}

/// 链路持续中断每 24 小时再提醒的通知正文、去重键与留痕文字（#30①）。
pub(crate) fn link_down_reminder_notice(down_since: &str, now: &FactoryTime, next_count: i64) -> LinkDownNotice {
    let hours = parse_moment(down_since).map(|at| (*now - at).num_hours().max(1)).unwrap_or(outage_remind_hours());
    let backlog_timeout = crate::ledger::ferry_backlog_timeout_hours();
    LinkDownNotice {
        body: format!(
            "自 {} 起摆渡链路已连续中断约 {hours} 小时（第 {next_count} 次持续提醒），仍未收到采集端心跳。超过 {backlog_timeout} 小时未收齐的班次将暂判「摆渡失败待核」（不混入漏检），数据补齐送达后自动改判。请尽快排查摆渡通道与采集端服务。",
            short_moment(down_since)
        ),
        dedupe_key: format!("摆渡链路中断:{down_since}:r{next_count}"),
        audit_detail: format!("自 {} 起连续中断约 {hours} 小时，第 {next_count} 次持续提醒", short_moment(down_since)),
    }
}

/// 一次已恢复、等补判的链路中断。
#[derive(Debug, Clone)]
pub struct Outage {
    /// 中断编号
    pub id: i64,
    /// 中断前最后一次心跳的处理时刻
    pub down_since: String,
}

/// 补判结果文字与留痕文字。
fn rejudge_texts(outage: &Outage, frozen: usize) -> (String, String) {
    let detail = format!("链路恢复、积压导入完后补跑漏检判定，冻结漏检结论 {frozen} 条");
    let audit_detail = format!("中断自 {}：{detail}", short_moment(&outage.down_since));
    (detail, audit_detail)
}

/// 补判往回看到的起始日：可补判的中断里最早的断流开始那天；没有可补判的中断为 None（冻结按默认回看天数）。
fn rejudge_first_day(ready: &[Outage]) -> Option<NaiveDate> {
    ready.iter().filter_map(|outage| parse_date(outage.down_since.get(..10).unwrap_or_default())).min()
}

/// clock_skew_alarm 的换算段（不碰库）：low 是最近一次心跳的时钟差下界。
fn skew_alarm_of(low: Option<f64>) -> Option<String> {
    low.filter(|low| *low > clock_skew_limit_seconds()).map(|low| {
        format!(
            "双端时钟偏移告警：采集端时钟比主系统快至少 {low:.0} 秒（允许 ±{:.0} 秒），按时/逾期判定可能受影响，请校准两端服务器时间。",
            clock_skew_limit_seconds()
        )
    })
}

/// 心跳保留的截止时刻：早于它的心跳可以清理。
fn heartbeat_cutoff(now: &FactoryTime) -> String {
    moment_text(&(*now - Duration::days(HEARTBEAT_RETENTION_DAYS)))
}

/// PostgreSQL 版（#42）：本模块全部函数的 PostgreSQL 写法（工作台五张卡、免检确认与延期、
/// ERP 单号补录、摆渡链路告警与补判、定时职责）。口径与上面共用（上面抽出的纯函数），只换读写库的写法。
///
pub mod pg;
