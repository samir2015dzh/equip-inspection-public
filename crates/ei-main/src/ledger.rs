//! 判定引擎：「设备 × 班次」的完成状态（按时 / 提前填写 / 逾期补填 / 漏检 / 免检 / 待检），
//! 以及漏检冻结、迟交改判、完成情况计数（主系统，内网）。
//!
//! 在双端架构里的位置：导入后的点检记录在这里被换算成班次状态，首页完成情况、漏检名单、日/周/月报、
//! 点检月矩阵、漏检冻结任务共用同一套判定——所有页面口径一致，不会各算各的。行为以 Python 版
//! main/inspection_status.py 为标尺逐条移植。
//!
//! 判定顺序（某设备某天某班，从上到下命中即止）：
//!   1. 设备建档之前就已结束的班次 → 本班不检；
//!   2. 有「计入完成」的提交（迟交护栏内到达的）→ 已检；时效以本班【第 1 份计入完成的版本】的服务器收到时间判定：
//!      上班前（提前护栏内）=提前填写、窗口内=按时、窗口后本班内=逾期补填、班后迟交护栏内=逾期补填（班后迟交）
//!      （业务规格 第 6 条、Q7）。有提交就算数，哪怕本班不是应检班次或设备处于免检状态（填过的内容不能消失）；
//!   3. 闲置/封存/停运 → 免检（设备状态）（业务规格 第 8 条①）；
//!   4. 应检班次不含本班 → 本班不检（第 9 条）；
//!   5. 有班次例外申报 → 免检；当班/后台申报记「免检（已申报）」，事后补报记「免检（事后补报）」，分开计数（第 8 条②、#4 第 3 条①）；
//!   6. 本班结束 + 迟交护栏之后仍无有效提交 → 漏检（第 7 条：窗口关闭只出提醒，不判漏检）。
//!      #8 第 4 条断流保护：收到过心跳后，冻结时刻晚于摆渡水位线、又还没冻结结论的班次记「待摆渡确认」，不判漏检；
//!      在此之前：未到班次 / 待检（窗口内）/ 未按时·待补填（窗口已过、仍在补填期内）。
//!
//! 第 3、4 步用「哪一版设置」（Q1：应检班次与设备状态变更当天生效）：每个班次有一个「出结论时刻」——有例外申报的取
//! 申报时刻（与冻结时刻取早者），否则取漏检冻结时刻。判定只采用出结论时刻之前已登记的设置：尚未出结论的班次用最新设置
//! （变更立即生效），已出结论的班次用当时的设置（之后的变更不追溯改写，业务规格 第 9 条）。

use crate::devices::{Device, STATUS_IN_USE, created_at};
use crate::store::now_text;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, Timing, classify_timing, days_between, parse_date, parse_moment, shift_times};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::HashMap;

/// 班次状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShiftState {
    /// 已检·按时
    OnTime,
    /// 已检·提前填写（计入按时，只标注不标红）
    Early,
    /// 已检·逾期补填
    Late,
    /// 漏检
    Missing,
    /// 免检（已申报）
    ExemptDeclared,
    /// 免检（事后补报）
    ExemptBackfilled,
    /// 免检（设备状态）
    ExemptDeviceStatus,
    /// 本班不检
    NotRequired,
    /// 待检（窗口内）
    InWindow,
    /// 未按时·待补填
    WindowPassed,
    /// 未到班次
    NotStarted,
    /// 待摆渡确认（#8 第 4 条）
    AwaitingFerry,
    /// 摆渡失败待核（#30② 项目方 2026-12-14 裁定：采集端长期积压/永久失败超时强判，单列展示不混入漏检；数据送达后自动改判）
    FerryFailed,
}

/// 冻结结论状态：漏检。
pub const VERDICT_STATE_MISSING: &str = "missing";
/// 冻结结论状态：摆渡失败待核（#30②）。
pub const VERDICT_STATE_FERRY_FAILED: &str = "ferry_failed";
/// 冻结结论状态：已改判。
pub const VERDICT_STATE_OVERTURNED: &str = "overturned";
/// 采集端积压/永久失败超时强判「摆渡失败待核」的默认阈值（小时，#30②；可用 FERRY_BACKLOG_TIMEOUT_HOURS 调整）。
pub const DEFAULT_FERRY_BACKLOG_TIMEOUT_HOURS: i64 = 24;

/// 读取摆渡积压超时强判阈值（小时，至少 1 小时，默认 24）。
pub fn ferry_backlog_timeout_hours() -> i64 {
    std::env::var("FERRY_BACKLOG_TIMEOUT_HOURS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(DEFAULT_FERRY_BACKLOG_TIMEOUT_HOURS)
}

impl ShiftState {
    /// （中文, 页面样式）。
    pub fn label(self) -> (&'static str, &'static str) {
        match self {
            ShiftState::OnTime => ("已检·按时", "green"),
            ShiftState::Early => ("已检·提前填写", "green"),
            ShiftState::Late => ("已检·逾期补填", "orange"),
            ShiftState::Missing => ("漏检", "red"),
            ShiftState::ExemptDeclared => ("免检（已申报）", "grey"),
            ShiftState::ExemptBackfilled => ("免检（事后补报）", "orange"),
            ShiftState::ExemptDeviceStatus => ("免检（设备状态）", "grey"),
            ShiftState::NotRequired => ("本班不检", "grey"),
            ShiftState::InWindow => ("待检（窗口内）", ""),
            ShiftState::WindowPassed => ("未按时·待补填", "orange"),
            ShiftState::NotStarted => ("未到班次", "grey"),
            ShiftState::AwaitingFerry => ("待摆渡确认", "orange"),
            ShiftState::FerryFailed => ("摆渡失败待核", "orange"),
        }
    }

    /// 对外（只读 API）用的状态键，与 Python 版 inspection_status 的状态键同名（#5 接口字段 state）。
    pub fn key(self) -> &'static str {
        match self {
            ShiftState::OnTime => "on_time",
            ShiftState::Early => "early",
            ShiftState::Late => "late",
            ShiftState::Missing => "missing",
            ShiftState::ExemptDeclared => "exempt_declared",
            ShiftState::ExemptBackfilled => "exempt_backfilled",
            ShiftState::ExemptDeviceStatus => "exempt_device_status",
            ShiftState::NotRequired => "not_required",
            ShiftState::InWindow => "in_window",
            ShiftState::WindowPassed => "window_passed",
            ShiftState::NotStarted => "not_started",
            ShiftState::AwaitingFerry => "awaiting_ferry",
            ShiftState::FerryFailed => "ferry_failed",
        }
    }

    /// 已检（计入完成）。
    pub fn is_done(self) -> bool {
        matches!(self, ShiftState::OnTime | ShiftState::Early | ShiftState::Late)
    }
}

/// 例外来源：采集端申报。
pub const EXCEPTION_SOURCE_COLLECTOR: &str = "采集端申报";
/// 例外来源：后台申报。
pub const EXCEPTION_SOURCE_BACKEND: &str = "后台申报";
/// 例外来源：事后补报（#4 第 3 条：已结束班次在内网后台补报，分开计数）。
pub const EXCEPTION_SOURCE_BACKFILL: &str = "事后补报";
/// 提交来源：采集端（只有它参与班次时效）。
pub const SOURCE_COLLECTOR: &str = "采集端";
/// 提交来源：追加异常补充上报（不算版本、不计完成）。
pub const SOURCE_SUPPLEMENT: &str = "补充上报";

/// 某设备某天某班的提交概况。
#[derive(Debug, Clone, Default)]
pub struct ShiftRecord {
    /// 第一份「计入完成」的版本的服务器收到时间
    pub first_received_at: Option<FactoryTime>,
    /// 它的时效
    pub first_timing: Option<Timing>,
    /// 当前版记录编号
    pub current_submission_id: Option<i64>,
    /// 版本数
    pub version_count: i64,
    /// 第一份计入完成版本固化的归属（#4 第 8 条）
    pub division: Option<String>,
    /// 班组
    pub team: Option<String>,
}

#[derive(Debug, Clone)]
struct Exception {
    source: String,
    declared_at: FactoryTime,
    division: String,
    team: String,
}

#[derive(Debug, Clone)]
struct StatusPeriod {
    status: String,
    first_day: String,
    last_day: Option<String>,
    planned_last_day: Option<String>,
    set_at: FactoryTime,
    closed_at: Option<FactoryTime>,
}

/// 冻结的结论（归属与状态用：missing 漏检 / ferry_failed 摆渡失败待核 / overturned 已改判，#30②）。
#[derive(Debug, Clone)]
pub struct Verdict {
    /// 冻结时的事业部
    pub division: String,
    /// 冻结时的班组
    pub team: String,
    /// 结论状态（missing / ferry_failed / overturned）
    pub state: String,
}

type SlotKey = (i64, String, Shift);

/// 应检班次变更行（生效日, 登记时刻, 班次键串）。
type PlanRow = (String, Option<String>, String);
/// 状态区间行（状态, 起日, 止日, 原止期, 登记时刻, 收口时刻）。
type PeriodRow = (String, String, Option<String>, Option<String>, Option<String>, Option<String>);
/// 提交行（编号, 业务日, 班次键, 收到时刻, 记录状态, 来源, 事业部, 班组）。
type SubmissionRow = (i64, String, String, String, String, String, String, String);
/// 班次例外行（业务日, 班次键, 来源, 申报时刻, 事业部, 班组）。
type ExceptionRow = (String, String, String, String, String, String);
/// 冻结结论行（业务日, 班次键, 事业部, 班组, 状态）。
type VerdictRow = (String, String, String, String, String);

/// 设定类记录（应检班次、状态区间）没有登记时刻时，当作「一直都知道」。
fn always_known() -> FactoryTime {
    parse_moment("1970-01-01T00:00:00+08:00").expect("合法时刻")
}

fn moment_or_known(text: Option<String>) -> FactoryTime {
    text.as_deref().and_then(parse_moment).unwrap_or_else(always_known)
}

/// 一次性把一批设备在某段日期内的计划、状态区间、提交、例外、漏检结论读进内存，再逐班判定
/// （报表、矩阵统计几百个「设备×班次」也只查几次库）。
pub struct ShiftLedger {
    /// 参与判定的设备
    pub devices: Vec<Device>,
    plans: HashMap<i64, Vec<(String, FactoryTime, String)>>,
    periods: HashMap<i64, Vec<StatusPeriod>>,
    shifts: HashMap<SlotKey, ShiftRecord>,
    exceptions: HashMap<SlotKey, Exception>,
    verdicts: HashMap<SlotKey, Verdict>,
    /// 各设备最近一次试运行数据清理的时刻（工单 #77③；没清过的设备不在里面）
    purged_at: HashMap<i64, FactoryTime>,
    /// 摆渡水位线（为空表示从没收到过心跳，不挂起漏检判定）
    pub ferry_watermark: Option<FactoryTime>,
    /// 已经到了主系统、还没导入成的记录包，各自可能装着哪段时间收到的记录：（最早收到时刻, 包到达时刻）（工单 #64）
    pub waiting_packages: Vec<(FactoryTime, FactoryTime)>,
}

impl ShiftLedger {
    /// 读入一批设备在 [first_day, last_day] 的判定所需数据。
    pub fn load(connection: &Connection, devices: Vec<Device>, first_day: NaiveDate, last_day: NaiveDate) -> rusqlite::Result<ShiftLedger> {
        let mut ledger = ShiftLedger::empty(devices, crate::ferry_link::watermark(connection)?);
        let (first, last) = (first_day.to_string(), last_day.to_string());
        let ids: Vec<i64> = ledger.devices.iter().map(|device| device.id).collect();
        for id in ids {
            let mut statement = connection
                .prepare_cached("SELECT effective_date, changed_at, shift_plan FROM device_shift_plans WHERE device_id=? ORDER BY effective_date, id")?;
            let plans = statement.query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            ledger.take_plans(id, plans);
            let mut statement = connection.prepare_cached(
                "SELECT status, first_day, last_day, planned_last_day, set_at, closed_at FROM device_status_periods WHERE device_id=? ORDER BY id",
            )?;
            let periods = statement
                .query_map([id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            ledger.take_periods(id, periods);
            let mut statement = connection.prepare_cached(
                "SELECT id, biz_date, shift_key, received_at, record_state, source, division, team FROM submissions \
                 WHERE device_id=? AND biz_date BETWEEN ? AND ? ORDER BY version, id",
            )?;
            let rows = statement
                .query_map(params![id, first, last], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            ledger.take_submissions(id, rows);
            // 批量免检（#11 第 4 条）生成的例外与逐条申报同表同口径照常采用；被提前终止的标了 revoked_at，不再采用
            let mut statement = connection.prepare_cached(
                "SELECT biz_date, shift_key, source, declared_at, division, team FROM shift_exceptions \
                 WHERE device_id=? AND biz_date BETWEEN ? AND ? AND revoked_at IS NULL ORDER BY declared_at",
            )?;
            let rows = statement
                .query_map(params![id, first, last], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            ledger.take_exceptions(id, rows);
            let mut statement = connection.prepare_cached(
                "SELECT biz_date, shift_key, division, team, state FROM missed_shift_verdicts WHERE device_id=? AND biz_date BETWEEN ? AND ?",
            )?;
            let rows = statement
                .query_map(params![id, first, last], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            ledger.take_verdicts(id, rows);
            // 试运行数据清理记录（只追加，条数极少）：这台设备最近一次被清的时刻
            let purged: Option<String> = connection
                .prepare_cached("SELECT MAX(p.executed_at) FROM trial_purges p, json_each(p.device_ids_json) e WHERE e.value=?")?
                .query_row([id], |row| row.get(0))?;
            ledger.take_purge(id, purged);
        }
        Ok(ledger)
    }

    // 下面几个 take_* 是「读库」与「换算」之间的接缝：SQLite 版与 PostgreSQL 版（ledger/pg.rs）各自取行，换算共用这一份。
    // 每台设备的行须按各自 SQL 的 ORDER BY 顺序传入（应检班次按生效日、状态区间按登记顺序、提交按版本、例外按申报时刻）。

    /// 记下一台设备最近一次试运行数据清理的时刻（没清过传 None）。
    pub(crate) fn take_purge(&mut self, device_id: i64, executed_at: Option<String>) {
        if let Some(moment) = executed_at.as_deref().and_then(parse_moment) {
            self.purged_at.insert(device_id, moment);
        }
    }

    /// 空台账（还没读入任何行）。
    fn empty(devices: Vec<Device>, ferry_watermark: Option<FactoryTime>) -> ShiftLedger {
        ShiftLedger {
            devices,
            plans: HashMap::new(),
            periods: HashMap::new(),
            shifts: HashMap::new(),
            exceptions: HashMap::new(),
            verdicts: HashMap::new(),
            purged_at: HashMap::new(),
            ferry_watermark,
            waiting_packages: Vec::new(),
        }
    }

    /// 这一班的记录会不会还在摆渡路上：水位线没过冻结时点；或者水位线过了，但有包已到主系统却没导入成、可能正装着这一班的记录
    /// （工单 #64：采集端一送出就推水位线，不管主系统导没导成；磁盘满、包读不出来时，原来会把已经点检的班次判成漏检）。
    fn maybe_in_ferry(&self, times: &ei_core::calendar::ShiftTimes) -> bool {
        let Some(watermark) = self.ferry_watermark else { return false };
        times.missing_frozen_at() > watermark
            || self.waiting_packages.iter().any(|(first, arrived)| times.missing_frozen_at() > *first && times.early_opens_at < *arrived)
    }

    /// 应检班次变更行：（生效日, 登记时刻, 班次键串）。
    fn take_plans(&mut self, device_id: i64, rows: Vec<PlanRow>) {
        let plans = rows.into_iter().map(|(effective, changed_at, plan)| (effective, moment_or_known(changed_at), plan)).collect();
        self.plans.insert(device_id, plans);
    }

    /// 状态区间行：（状态, 起日, 止日, 原止期, 登记时刻, 收口时刻）。
    fn take_periods(&mut self, device_id: i64, rows: Vec<PeriodRow>) {
        let periods = rows
            .into_iter()
            .map(|(status, first_day, last_day, planned_last_day, set_at, closed_at)| StatusPeriod {
                status,
                first_day,
                last_day,
                planned_last_day,
                set_at: moment_or_known(set_at),
                closed_at: closed_at.as_deref().and_then(parse_moment),
            })
            .collect();
        self.periods.insert(device_id, periods);
    }

    /// 提交行：（编号, 业务日, 班次键, 收到时刻, 记录状态, 来源, 事业部, 班组）。
    fn take_submissions(&mut self, device_id: i64, rows: Vec<SubmissionRow>) {
        let id = device_id;
        for (submission_id, biz_date, shift_key, received_at, record_state, source, division, team) in rows {
            // #9：追加异常补充上报不算版本、不计本班完成（本班有没有点检只看原记录）
            if record_state == "supplement" {
                continue;
            }
            let (Some(day), Some(shift)) = (parse_date(&biz_date), Shift::from_key(&shift_key)) else { continue };
            let record = self.shifts.entry((id, biz_date.clone(), shift)).or_default();
            record.version_count += 1;
            if record_state == "current" {
                record.current_submission_id = Some(submission_id);
            }
            if source != SOURCE_COLLECTOR {
                continue; // 后台更正/期后修订（二期）不参与班次时效
            }
            let Some(received) = parse_moment(&received_at) else { continue };
            let timing = classify_timing(day, shift, &received);
            if !timing.completes_shift() {
                continue; // 超出迟交护栏的提交：内容照收，不让本班算已检（#4 第 4 条护栏）
            }
            if record.first_received_at.is_none_or(|first| received < first) {
                record.first_received_at = Some(received);
                record.first_timing = Some(timing);
                record.division = Some(division);
                record.team = Some(team);
            }
        }
    }

    /// 班次例外行：（业务日, 班次键, 来源, 申报时刻, 事业部, 班组）；同一班多条取最早申报的。
    fn take_exceptions(&mut self, device_id: i64, rows: Vec<ExceptionRow>) {
        for (biz_date, shift_key, source, declared_at, division, team) in rows {
            let Some(shift) = Shift::from_key(&shift_key) else { continue };
            self.exceptions.entry((device_id, biz_date, shift)).or_insert(Exception {
                source,
                declared_at: moment_or_known(Some(declared_at)),
                division,
                team,
            });
        }
    }

    /// 冻结结论行：（业务日, 班次键, 事业部, 班组, 状态）。
    fn take_verdicts(&mut self, device_id: i64, rows: Vec<VerdictRow>) {
        for (biz_date, shift_key, division, team, state) in rows {
            if let Some(shift) = Shift::from_key(&shift_key) {
                self.verdicts.insert((device_id, biz_date, shift), Verdict { division, team, state });
            }
        }
    }
    fn key(device_id: i64, day: NaiveDate, shift: Shift) -> SlotKey {
        (device_id, day.to_string(), shift)
    }

    /// 班次的「出结论时刻」：有例外申报取申报时刻（与冻结时刻取早者），否则取漏检冻结时刻。
    pub fn conclusion_moment(&self, device_id: i64, day: NaiveDate, shift: Shift) -> FactoryTime {
        let frozen_at = shift_times(day, shift).missing_frozen_at();
        match self.exceptions.get(&Self::key(device_id, day, shift)) {
            Some(exception) => exception.declared_at.min(frozen_at),
            None => frozen_at,
        }
    }

    /// 某天的应检班次。as_of 给定时只看那一刻之前已登记的变更；一条都还没登记过时退回最早一条（建档时的初始计划）。
    pub fn shift_plan_on(&self, device_id: i64, day: NaiveDate, as_of: Option<FactoryTime>) -> String {
        let text = day.to_string();
        let candidates: Vec<&(String, FactoryTime, String)> =
            self.plans.get(&device_id).map(|p| p.iter().filter(|(effective, _, _)| *effective <= text).collect()).unwrap_or_default();
        if candidates.is_empty() {
            return String::new();
        }
        let known: Vec<&&(String, FactoryTime, String)> =
            candidates.iter().filter(|(_, changed, _)| as_of.is_none_or(|limit| *changed <= limit)).collect();
        match known.last() {
            Some(entry) => entry.2.clone(),
            None => candidates[0].2.clone(),
        }
    }

    /// 某天的设备状态。as_of 给定时按那一刻已知的区间判断：之后才登记的区间不算，之后才被收口的区间按收口前的原止期算。
    pub fn device_status_on(&self, device_id: i64, day: NaiveDate, as_of: Option<FactoryTime>) -> String {
        let text = day.to_string();
        let mut found = STATUS_IN_USE.to_string();
        for period in self.periods.get(&device_id).into_iter().flatten() {
            if as_of.is_some_and(|limit| period.set_at > limit) {
                continue;
            }
            let mut last_day = period.last_day.clone();
            if let (Some(limit), Some(closed)) = (as_of, period.closed_at) {
                if closed > limit {
                    last_day = period.planned_last_day.clone();
                }
            }
            if period.first_day <= text && last_day.as_ref().is_none_or(|last| *last >= text) {
                found = period.status.clone();
            }
        }
        found
    }

    /// 提交概况。
    pub fn record(&self, device_id: i64, day: NaiveDate, shift: Shift) -> Option<&ShiftRecord> {
        self.shifts.get(&Self::key(device_id, day, shift))
    }

    /// 冻结的漏检结论。
    pub fn verdict(&self, device_id: i64, day: NaiveDate, shift: Shift) -> Option<&Verdict> {
        self.verdicts.get(&Self::key(device_id, day, shift))
    }

    /// 判定（顺序见模块说明；含 #30② 摆渡积压超时强判「摆渡失败待核」）。
    pub fn state(&self, device: &Device, day: NaiveDate, shift: Shift, now: &FactoryTime) -> ShiftState {
        let times = shift_times(day, shift);
        if times.ends_at <= created_at(device) {
            return ShiftState::NotRequired;
        }
        // 工单 #77③（项目方 2026-12-23 定：试运行数据清理后从清理时刻起算应检，之前的班次不判、不计入分母）。
        // 清理把这台设备此前的点检记录和漏检结论都删了（#11 第 8 条），设备档案和建档时刻不动；不设这道闸，
        // 漏检冻结回看时会把试运行期间点检过的班次全判成漏检。
        //   - 清理时刻之前已经结束的班次：不算应检；
        //   - 清理时正在进行的班次：清理前交的已被删掉，不强求重交——之后没有记录就不算应检，交了的照常按时刻判。
        if let Some(purged_at) = self.purged_at.get(&device.id) {
            if times.ends_at <= *purged_at || (times.starts_at < *purged_at && self.record(device.id, day, shift).is_none()) {
                return ShiftState::NotRequired;
            }
        }
        if let Some(record) = self.record(device.id, day, shift) {
            if record.first_received_at.is_some() {
                return match record.first_timing {
                    Some(Timing::Early) => ShiftState::Early,
                    Some(Timing::OnTime) => ShiftState::OnTime,
                    _ => ShiftState::Late,
                };
            }
        }
        let as_of = Some(self.conclusion_moment(device.id, day, shift));
        if self.device_status_on(device.id, day, as_of) != STATUS_IN_USE {
            return ShiftState::ExemptDeviceStatus;
        }
        if !self.shift_plan_on(device.id, day, as_of).split(',').any(|k| k == shift.key()) {
            return ShiftState::NotRequired;
        }
        if let Some(exception) = self.exceptions.get(&Self::key(device.id, day, shift)) {
            return if exception.source == EXCEPTION_SOURCE_BACKFILL { ShiftState::ExemptBackfilled } else { ShiftState::ExemptDeclared };
        }
        if *now >= times.missing_frozen_at() {
            if let Some(verdict) = self.verdict(device.id, day, shift) {
                return if verdict.state == VERDICT_STATE_FERRY_FAILED {
                    ShiftState::FerryFailed
                } else {
                    ShiftState::Missing
                };
            }
            if self.maybe_in_ferry(&times) {
                // #30②（项目方 2026-12-14 裁定，2026-12-22 重申「保持待核」）：滞后超过超时阈值（默认 24 小时）强判「摆渡失败待核」，
                // 单列展示不混入「漏检」；若数据最终送达则自动改判并留痕
                if *now - times.missing_frozen_at() >= Duration::hours(ferry_backlog_timeout_hours()) {
                    return ShiftState::FerryFailed;
                }
                return ShiftState::AwaitingFerry;
            }
            return ShiftState::Missing;
        }
        if *now < times.starts_at {
            return ShiftState::NotStarted;
        }
        if *now <= times.window_closes_at { ShiftState::InWindow } else { ShiftState::WindowPassed }
    }

    /// 这个班次的结论记在哪个事业部/班组名下（#4 第 8 条：按生成时固化的归属汇总，不随调拨漂移）。
    pub fn attribution(&self, device: &Device, day: NaiveDate, shift: Shift, state: ShiftState) -> (String, String) {
        let key = Self::key(device.id, day, shift);
        if state.is_done() {
            if let Some(record) = self.shifts.get(&key) {
                if let Some(division) = &record.division {
                    return (division.clone(), record.team.clone().unwrap_or_default());
                }
            }
        } else if matches!(state, ShiftState::Missing | ShiftState::FerryFailed) {
            if let Some(verdict) = self.verdicts.get(&key) {
                return (verdict.division.clone(), verdict.team.clone());
            }
        } else if matches!(state, ShiftState::ExemptDeclared | ShiftState::ExemptBackfilled) {
            if let Some(exception) = self.exceptions.get(&key) {
                return (exception.division.clone(), exception.team.clone());
            }
        }
        (device.division.clone(), device.team.clone())
    }
}

/// 一组「设备×班次」的计数。按时率 = 按时 ÷（按时 + 逾期 + 漏检），只算已有结论的应检班次；
/// 提前填写计入按时（Q7 补充③），另单列条数；事后补报与当班申报的免检分开计数（#4 第 3 条①）；
/// 「摆渡失败待核」（#30②）单列计数，不混入「漏检」或按时率分母。
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CompletionTally {
    /// 按时（含提前）
    pub on_time: i64,
    /// 其中提前填写
    pub early: i64,
    /// 逾期补填
    pub late: i64,
    /// 漏检
    pub missing: i64,
    /// 摆渡失败待核（#30②：单列展示，不混入漏检）
    pub ferry_failed: i64,
    /// 免检（已申报）
    pub exempt_declared: i64,
    /// 免检（事后补报）
    pub exempt_backfilled: i64,
    /// 免检（设备状态）
    pub exempt_device_status: i64,
    /// 明细：记逾期、漏检、摆渡失败待核、事后补报（周报、月报「列出哪台、漏了几班、逾期几班」）
    pub details: Vec<TallyDetail>,
}

/// 统计明细的一行（页面与只读 API 共用，同源）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct TallyDetail {
    /// 班次归属日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: &'static str,
    /// 班次名
    pub shift_name: &'static str,
    /// 状态键（late / missing / ferry_failed / exempt_backfilled）
    pub state: &'static str,
    /// 状态中文
    pub state_label: &'static str,
}

impl TallyDetail {
    fn new(day: NaiveDate, shift: Shift, state: ShiftState) -> TallyDetail {
        TallyDetail { biz_date: day.to_string(), shift_key: shift.key(), shift_name: shift.name(), state: state.key(), state_label: state.label().0 }
    }
}

impl CompletionTally {
    /// 计入一个班次。
    pub fn add(&mut self, state: ShiftState, day: NaiveDate, shift: Shift) {
        match state {
            ShiftState::OnTime | ShiftState::Early => {
                self.on_time += 1;
                if state == ShiftState::Early {
                    self.early += 1;
                }
            }
            ShiftState::Late => {
                self.late += 1;
                self.details.push(TallyDetail::new(day, shift, state));
            }
            ShiftState::Missing => {
                self.missing += 1;
                self.details.push(TallyDetail::new(day, shift, state));
            }
            ShiftState::FerryFailed => {
                self.ferry_failed += 1;
                self.details.push(TallyDetail::new(day, shift, state));
            }
            ShiftState::ExemptDeclared => self.exempt_declared += 1,
            ShiftState::ExemptBackfilled => {
                self.exempt_backfilled += 1;
                self.details.push(TallyDetail::new(day, shift, state));
            }
            ShiftState::ExemptDeviceStatus => self.exempt_device_status += 1,
            _ => {}
        }
    }

    /// 已有结论的应检班次数（按时率分母）。
    pub fn concluded(&self) -> i64 {
        self.on_time + self.late + self.missing
    }

    /// 按时率（0–1，保留 4 位小数；没有已出结论的班次为 None）——只读 API 的 on_time_rate 字段。
    pub fn on_time_rate(&self) -> Option<f64> {
        (self.concluded() > 0).then(|| (self.on_time as f64 / self.concluded() as f64 * 10000.0).round() / 10000.0)
    }

    /// 按时率文字（没有已出结论的班次时为「—」）。
    pub fn on_time_rate_text(&self) -> String {
        if self.concluded() == 0 {
            "—".into()
        } else {
            format!("{:.0}%", self.on_time as f64 * 100.0 / self.concluded() as f64)
        }
    }
}

/// 一段期间的统计结果。
pub struct PeriodTally {
    /// 按设备
    pub by_device: HashMap<i64, CompletionTally>,
    /// 按事业部（按键排序）
    pub by_division: Vec<(String, CompletionTally)>,
    /// 按（事业部, 班组）
    pub by_team: Vec<((String, String), CompletionTally)>,
    /// 合计
    pub overall: CompletionTally,
}

/// 统计一段日期内的完成情况（日报、周报、月报共用，业务规格 第 7、10 条）。
/// 事业部/班组按每个班次结论的固化归属汇总（#4 第 8 条）；没有班组的不进班组统计。
pub fn tally_period(connection: &Connection, devices: Vec<Device>, first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> rusqlite::Result<PeriodTally> {
    tally_period_visible(connection, devices, first, last, now, &HashMap::new())
}

/// 同 tally_period，另按 visible_from（{设备 id: 最早可见日期}，见 pilot::visible_from_map）跳过调拨日之前的日子：
/// 调拨进来的设备在新事业部默认只算调拨日之后的班次（#4 第 8 条，同 Python inspection_status.tally_period 的 visible_from）。
pub fn tally_period_visible(
    connection: &Connection,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
    visible_from: &HashMap<i64, NaiveDate>,
) -> rusqlite::Result<PeriodTally> {
    let ledger = ShiftLedger::load(connection, devices, first, last)?;
    Ok(tally_ledger(&ledger, first, last, now, visible_from))
}

/// tally_period_visible 的换算段（不碰库）：SQLite 版与 PostgreSQL 版读好台账后共用。
fn tally_ledger(ledger: &ShiftLedger, first: NaiveDate, last: NaiveDate, now: &FactoryTime, visible_from: &HashMap<i64, NaiveDate>) -> PeriodTally {
    let mut by_device = HashMap::new();
    let mut by_division: HashMap<String, CompletionTally> = HashMap::new();
    let mut by_team: HashMap<(String, String), CompletionTally> = HashMap::new();
    let mut overall = CompletionTally::default();
    for device in &ledger.devices {
        let mut tally = CompletionTally::default();
        let since = visible_from.get(&device.id).copied();
        for day in days_between(first, last) {
            if since.is_some_and(|since| day < since) {
                continue;
            }
            for shift in SHIFTS_IN_ORDER {
                let state = ledger.state(device, day, shift, now);
                tally.add(state, day, shift);
                let (division, team) = ledger.attribution(device, day, shift, state);
                overall.add(state, day, shift);
                if !team.is_empty() {
                    by_team.entry((division.clone(), team)).or_default().add(state, day, shift);
                }
                by_division.entry(division).or_default().add(state, day, shift);
            }
        }
        by_device.insert(device.id, tally);
    }
    let mut by_division: Vec<_> = by_division.into_iter().collect();
    by_division.sort_by(|a, b| a.0.cmp(&b.0));
    let mut by_team: Vec<_> = by_team.into_iter().collect();
    by_team.sort_by(|a, b| a.0.cmp(&b.0));
    PeriodTally { by_device, by_division, by_team, overall }
}

/// 漏检冻结往回看的天数：后台每轮只扫近几天（断流恢复后补判另传断流开始那天，见 freeze_missed_shifts_since）。
pub const FREEZE_LOOKBACK_DAYS: i64 = 7;

/// 把已过冻结时点、仍判漏检、还没有冻结记录的班次冻结下来（业务规格 第 7 条），返回新冻结条数。往回看 FREEZE_LOOKBACK_DAYS 天。
pub fn freeze_missed_shifts(connection: &Connection, now: &FactoryTime) -> rusqlite::Result<usize> {
    freeze_missed_shifts_since(connection, now, None)
}

/// 同 freeze_missed_shifts，可指定往回看的起始日（同 Python missed_shifts.freeze_missed_shifts 的 first_day）：
/// 断流恢复后补判（#8 第 4 条）传断流开始那天，与默认 FREEZE_LOOKBACK_DAYS 天前取较早的；不传就只看默认天数。
///
/// #24：新冻结的漏检若落在已封账的点检月（摆渡晚到、断流补判等，冻结发生在 21 日 06:00 之后），逐班记一条期后调整并把该月
/// 汇总包标为待出修订版（monthly_package::record_month_change，业务规格 第 7 条「封账后修订走修订版、不静默改写」）。
/// 与冻结记录同一个写事务提交：冻结成功就一定有对应的期后调整，不会只冻不记。
pub fn freeze_missed_shifts_since(connection: &Connection, now: &FactoryTime, first_day: Option<NaiveDate>) -> rusqlite::Result<usize> {
    let (first, today) = freeze_window(now, first_day);
    let mut frozen = 0;
    let devices = crate::devices::all_devices(connection)?.into_iter().filter(|d| d.retired_at.is_none()).collect::<Vec<_>>();
    let ledger = ShiftLedger::load(connection, devices, first, today)?;
    for (device, day, shift, verdict_state) in unfrozen_verdicts_in_ledger(&ledger, now, first, today) {
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) VALUES (?,?,?,?,?,?,?)",
            params![device.id, day.to_string(), shift.key(), now_text(), device.division, device.team, verdict_state],
        )?;
        if inserted > 0 {
            crate::monthly_package::record_month_change(
                connection,
                day,
                crate::monthly_package::ADJUSTMENT_LATE_MISSED,
                &late_missed_detail(&device, day, shift),
                crate::monthly_package::ACTOR_FREEZE,
                now,
            )?;
        }
        frozen += inserted;
    }
    Ok(frozen)
}

/// 漏检冻结往回看的日期范围 [起始日, 今天]：默认 FREEZE_LOOKBACK_DAYS 天前，传了 first_day 取两者较早的。
fn freeze_window(now: &FactoryTime, first_day: Option<NaiveDate>) -> (NaiveDate, NaiveDate) {
    let today = now.date_naive();
    let default_first = today - Duration::days(FREEZE_LOOKBACK_DAYS);
    (first_day.map_or(default_first, |day| day.min(default_first)), today)
}

/// 封账后才冻结出漏检时，期后调整说明的文字。
fn late_missed_detail(device: &Device, day: NaiveDate, shift: Shift) -> String {
    format!("{} {} {day} {}：封账后才判出漏检（摆渡数据晚到或断流补判后冻结）", device.code, device.name, shift.name())
}

/// [first, last] 内「已过漏检冻结时点、当前判漏检或摆渡失败待核、还没有冻结记录」的班次（在用设备，已报废的不冻结）。
/// 漏检冻结（上面）与点检月汇总包「封账版出包前冻结已追上」的检查（monthly_package::month_settlement，#24）共用这一处判定，
/// 两边口径一致：后者为 0 才说明这段日期该冻的都冻了。只读，不写库。
pub fn unfrozen_missing_shifts(connection: &Connection, now: &FactoryTime, first: NaiveDate, last: NaiveDate) -> rusqlite::Result<Vec<(Device, NaiveDate, Shift)>> {
    if first > last {
        return Ok(Vec::new());
    }
    let devices = crate::devices::all_devices(connection)?.into_iter().filter(|d| d.retired_at.is_none()).collect::<Vec<_>>();
    let ledger = ShiftLedger::load(connection, devices, first, last)?;
    Ok(unfrozen_in_ledger(&ledger, now, first, last))
}

/// unfrozen_missing_shifts 的换算段（不碰库）：同时包含「漏检」与超时强判的「摆渡失败待核」（#30②）。
fn unfrozen_in_ledger(ledger: &ShiftLedger, now: &FactoryTime, first: NaiveDate, last: NaiveDate) -> Vec<(Device, NaiveDate, Shift)> {
    unfrozen_verdicts_in_ledger(ledger, now, first, last)
        .into_iter()
        .map(|(device, day, shift, _)| (device, day, shift))
        .collect()
}

/// 待冻结结论及对应 state（missing 或 ferry_failed，#30②）：SQLite 版与 PostgreSQL 版共用。
pub(crate) fn unfrozen_verdicts_in_ledger(
    ledger: &ShiftLedger,
    now: &FactoryTime,
    first: NaiveDate,
    last: NaiveDate,
) -> Vec<(Device, NaiveDate, Shift, &'static str)> {
    let mut found = Vec::new();
    for device in &ledger.devices {
        for day in days_between(first, last) {
            for shift in SHIFTS_IN_ORDER {
                if *now < shift_times(day, shift).missing_frozen_at() || ledger.verdict(device.id, day, shift).is_some() {
                    continue;
                }
                match ledger.state(device, day, shift, now) {
                    ShiftState::Missing => found.push((device.clone(), day, shift, VERDICT_STATE_MISSING)),
                    ShiftState::FerryFailed => found.push((device.clone(), day, shift, VERDICT_STATE_FERRY_FAILED)),
                    _ => {}
                }
            }
        }
    }
    found
}

/// 原班次已冻结为漏检或「摆渡失败待核」（#30②）后又收到合格迟交/免检申报：结论改记为实际时效并留痕（#4 第 4 条），不删冻结记录。
pub fn overturn_verdict(connection: &Connection, device_id: i64, biz_date: &str, shift: Shift, overturned_to: &str, detail: &str, actor: &str) -> rusqlite::Result<bool> {
    let prev_state: Option<String> = connection
        .query_row(
            "SELECT state FROM missed_shift_verdicts WHERE device_id=? AND biz_date=? AND shift_key=? AND state IN ('missing','ferry_failed')",
            params![device_id, biz_date, shift.key()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(prev_state) = prev_state else { return Ok(false) };
    let changed = connection.execute(
        "UPDATE missed_shift_verdicts SET state='overturned', overturned_at=?, overturned_to=?, overturn_detail=?, overturned_by=? \
         WHERE device_id=? AND biz_date=? AND shift_key=? AND state=?",
        params![now_text(), overturned_to, detail, actor, device_id, biz_date, shift.key(), prev_state],
    )?;
    if changed > 0 {
        let prev_label = if prev_state == VERDICT_STATE_FERRY_FAILED { "摆渡失败待核" } else { "漏检" };
        crate::store::audit(connection, actor, "漏检改判", &format!("设备 {device_id} {biz_date} {}：{prev_label} → {overturned_to}（{detail}）", shift.name()))?;
    }
    Ok(changed > 0)
}

/// 后台申报班次免检（业务规格 第 8 条②：本班未开机、停机维修、请假无人替等，按「设备 × 班次」申报，设备员事后可抽查）。
/// 来源口径（#4 第 3 条①）：班次还没结束 = 后台申报（当班申报）；班次已结束 = 事后补报——两者分开计数，事后补报在报表里单列、
/// 不混进当班申报。已冻结的漏检结论随之改判并留痕（不删冻结记录，业务规格 第 7 条「不静默改写」）。
/// 只允许申报到明天为止的班次（提前报停机维修够用；更远的长期停用走设备状态，第 8 条①）。返回来源文字。
pub fn declare_exception(
    connection: &Connection,
    device: &Device,
    day: NaiveDate,
    shift: Shift,
    reason: &str,
    declarer: &str,
    now: &FactoryTime,
) -> anyhow::Result<&'static str> {
    let reason = check_declaration(reason, day, now)?;
    let already: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM shift_exceptions WHERE device_id=? AND biz_date=? AND shift_key=? AND revoked_at IS NULL)",
        params![device.id, day.to_string(), shift.key()],
        |row| row.get(0),
    )?;
    anyhow::ensure!(!already, "这一班已经有免检申报了，不用重复申报");
    let source = declaration_source(day, shift, now);
    connection.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) VALUES (?,?,?,?,?,?,?,?,?)",
        params![device.id, day.to_string(), shift.key(), reason, declarer, now_text(), source, device.division, device.team],
    )?;
    if source == EXCEPTION_SOURCE_BACKFILL {
        overturn_verdict(connection, device.id, &day.to_string(), shift, "免检（事后补报）", reason, declarer)?;
    }
    crate::store::audit(
        connection,
        declarer,
        "班次免检申报",
        &format!("{} {day} {}：{source}（{reason}）", device.code, shift.name()),
    )?;
    Ok(source)
}

/// 免检申报的入参检查（不碰库）：原因必填、只能申报到明天为止。返回去掉首尾空白的原因。
fn check_declaration<'a>(reason: &'a str, day: NaiveDate, now: &FactoryTime) -> anyhow::Result<&'a str> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "请填写免检原因（本班未开机、停机维修、请假无人替等）");
    anyhow::ensure!(day <= now.date_naive() + Duration::days(1), "只能申报到明天为止的班次；长期不点检请设设备状态（闲置/封存/停运）");
    Ok(reason)
}

/// 后台申报的来源（#4 第 3 条①）：班次还没结束 = 后台申报，已结束 = 事后补报。
fn declaration_source(day: NaiveDate, shift: Shift, now: &FactoryTime) -> &'static str {
    if *now >= shift_times(day, shift).ends_at { EXCEPTION_SOURCE_BACKFILL } else { EXCEPTION_SOURCE_BACKEND }
}

/// PostgreSQL 版（迁移集成分支 pg-migration，#42）：判定口径与上面共用（台账换算、逐班判定、统计、冻结范围都是同一份代码），
/// 只换读写库的写法；漏检冻结改为「事务外算好 → 按设备号升序分小批、锁设备后复核再写」。一次切换（#45/#47）前与 SQLite 版并存。
pub mod pg;
