//! 判定引擎：「设备 × 班次」的完成状态（按时 / 提前填写 / 逾期补填 / 漏检 / 免检 / 待检），
//! 以及漏检冻结、迟交改判、完成情况计数（主系统，内网）。
//!
//! 在双端架构里的位置：导入后的点检记录在这里被换算成班次状态，首页完成情况、漏检名单、日/周/月报、
//! 点检月矩阵、漏检冻结任务共用同一套判定——所有页面口径一致，不会各算各的。
//! 规则本身见各函数注释里的条目号。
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
use crate::pilot::ShiftView;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, ShiftTimes, Timing, days_between, parse_date, parse_moment, shift_times};
use std::collections::{BTreeMap, HashMap};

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
    /// 摆渡失败待核（#30② 项目方 2026-12-14 裁定：采集端长期积压/永久失败超时强判，单列展示不混入漏检；点检送到了自动改判，
    /// 数据到齐了仍没有点检的改判漏检，见 `ledger::pg::settle_awaiting_verdicts`）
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

    /// 对外（只读 API）用的状态键（#5 接口字段 state）。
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

    /// 免检（当班或后台申报、事后补报、设备状态免检）。
    pub fn is_exempt(self) -> bool {
        matches!(self, ShiftState::ExemptDeclared | ShiftState::ExemptBackfilled | ShiftState::ExemptDeviceStatus)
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
    unit: Unit,
}

/// 班次例外申报（同一班多条取最早申报的）。
#[derive(Debug, Clone)]
struct Exception {
    /// 事后补报的（与当班、后台申报分开计数，#4 第 3 条①）
    backfilled: bool,
    declared_at: FactoryTime,
    unit: Unit,
}

/// 设备状态区间。
#[derive(Debug, Clone)]
struct StatusPeriod {
    status: String,
    first_day: NaiveDate,
    last_day: Option<NaiveDate>,
    planned_last_day: Option<NaiveDate>,
    set_at: FactoryTime,
    closed_at: Option<FactoryTime>,
}

/// 应检班次的一次变更。
#[derive(Debug, Clone)]
struct PlanChange {
    effective: NaiveDate,
    changed_at: FactoryTime,
    /// 班次键串，如「night,early,mid」
    shifts: String,
}

/// 冻结的结论。
#[derive(Debug, Clone, Copy)]
struct Verdict {
    /// 摆渡失败待核（#30②）；否则是漏检或已改判
    ferry_failed: bool,
    unit: Unit,
}

/// 固化的归属（事业部 + 班组）在 [`ShiftLedger::units`] 里的序号：几十万个班次翻来覆去就那几十种归属，不逐格存两份文字。
type Unit = u32;

/// 一台设备一个班次的全部已知情况。
#[derive(Debug, Clone, Default)]
struct Slot {
    record: Option<ShiftRecord>,
    exception: Option<Exception>,
    verdict: Option<Verdict>,
}

/// 一台设备的判定依据。
#[derive(Default)]
struct DeviceBook {
    /// 按生效日先后
    plans: Vec<PlanChange>,
    /// 按登记先后
    periods: Vec<StatusPeriod>,
    /// 历次调拨，按先后：（调拨日, 调出前的归属）
    transfers: Vec<(NaiveDate, Unit)>,
    /// 最近一次试运行数据清理的时刻（工单 #77③；没清过为 None）
    purged_at: Option<FactoryTime>,
    /// 日期范围内每天三班各一格，按时间先后（下标见 [`ShiftLedger::position`]）
    slots: Vec<Slot>,
}

/// 设定类记录（应检班次、状态区间）没有登记时刻时，当作「一直都知道」。
fn always_known() -> FactoryTime {
    parse_moment("1970-01-01T00:00:00+08:00").expect("合法时刻")
}

fn moment_or_known(text: Option<&str>) -> FactoryTime {
    text.and_then(parse_moment).unwrap_or_else(always_known)
}

/// 一次性把一批设备在某段日期内的计划、状态区间、提交、例外、漏检结论读进内存，再逐班判定
/// （报表、矩阵统计几百个「设备×班次」也只查几次库）。
///
/// 存法：每台设备一本 [`DeviceBook`]，日期范围内每天每班一格，按「第几天 × 3 + 第几班」直接定位，不按文字日期查哈希表——
/// 全厂一个点检月约 2.7 万格，每格要查三四样东西，这里慢一点，报表、首页、汇总包就都慢。
/// 范围外的日期没有读入，一律按「没有记录」判（与只读了这段日期的含义一致）。
pub struct ShiftLedger {
    /// 参与判定的设备
    pub devices: Vec<Device>,
    /// 范围首日
    first: NaiveDate,
    /// 范围内各班次的关键时刻（下标同 [`DeviceBook::slots`]）：上下班、护栏时刻每格都要用，先算好
    times: Vec<ShiftTimes>,
    /// 设备号 → 判定依据
    books: HashMap<i64, DeviceBook>,
    /// 出现过的归属（事业部, 班组）
    units: Vec<(String, String)>,
    /// 摆渡水位线（为空表示从没收到过心跳，不挂起漏检判定）
    pub ferry_watermark: Option<FactoryTime>,
    /// 已经到了主系统、里面的点检却没落地的记录包（还没导入成，或整包拒收了），各自可能装着哪段时间收到的记录：（最早收到时刻, 包到达时刻）
    pub undelivered_packages: Vec<(FactoryTime, FactoryTime)>,
}

impl ShiftLedger {
    /// 空台账（还没读入任何行）。
    fn empty(devices: Vec<Device>, first: NaiveDate, last: NaiveDate, ferry_watermark: Option<FactoryTime>) -> ShiftLedger {
        let times: Vec<ShiftTimes> =
            days_between(first, last).into_iter().flat_map(|day| SHIFTS_IN_ORDER.map(|shift| shift_times(day, shift))).collect();
        let books = devices.iter().map(|d| (d.id, DeviceBook { slots: vec![Slot::default(); times.len()], ..Default::default() })).collect();
        ShiftLedger { devices, first, times, books, units: Vec::new(), ferry_watermark, undelivered_packages: Vec::new() }
    }

    /// 某天某班在各设备 `slots` 里的下标；不在范围内为 None。
    fn position(&self, day: NaiveDate, shift: Shift) -> Option<usize> {
        let index = usize::try_from((day - self.first).num_days()).ok()? * SHIFTS_IN_ORDER.len() + shift.index() as usize;
        (index < self.times.len()).then_some(index)
    }

    fn slot(&self, device_id: i64, day: NaiveDate, shift: Shift) -> Option<&Slot> {
        self.books.get(&device_id)?.slots.get(self.position(day, shift)?)
    }

    fn slot_mut(&mut self, device_id: i64, biz_date: &str, shift_key: &str) -> Option<(usize, &mut Slot)> {
        let index = self.position(parse_date(biz_date)?, Shift::from_key(shift_key)?)?;
        Some((index, self.books.get_mut(&device_id)?.slots.get_mut(index)?))
    }

    /// 归属文字换成序号，没出现过的登记进来。归属只有几十种，从最近用过的往前找。
    fn unit(&mut self, division: &str, team: &str) -> Unit {
        let index = self.units.iter().rposition(|(d, t)| d == division && t == team).unwrap_or_else(|| {
            self.units.push((division.to_string(), team.to_string()));
            self.units.len() - 1
        });
        index as Unit
    }

    // 下面几个 take_* 是「读库」与「换算」之间的接缝：读库在 ledger/pg.rs，逐行交给这里换算。
    // 应检班次须按生效日、状态区间须按登记顺序、例外须按申报时刻先后传入；提交、结论不讲先后。

    /// 记下一台设备最近一次试运行数据清理的时刻。
    pub(crate) fn take_purge(&mut self, device_id: i64, executed_at: Option<&str>) {
        if let Some(book) = self.books.get_mut(&device_id) {
            book.purged_at = executed_at.and_then(parse_moment);
        }
    }

    /// 应检班次的一次变更。
    fn take_plan(&mut self, device_id: i64, effective: &str, changed_at: Option<&str>, shifts: String) {
        if let (Some(book), Some(effective)) = (self.books.get_mut(&device_id), parse_date(effective)) {
            book.plans.push(PlanChange { effective, changed_at: moment_or_known(changed_at), shifts });
        }
    }

    /// 一段状态区间；`dates` 为（起日, 止日, 原止期）。
    fn take_period(&mut self, device_id: i64, status: String, dates: (&str, Option<&str>, Option<&str>), set_at: Option<&str>, closed_at: Option<&str>) {
        if let (Some(book), Some(first_day)) = (self.books.get_mut(&device_id), parse_date(dates.0)) {
            book.periods.push(StatusPeriod {
                status,
                first_day,
                last_day: dates.1.and_then(parse_date),
                planned_last_day: dates.2.and_then(parse_date),
                set_at: moment_or_known(set_at),
                closed_at: closed_at.and_then(parse_moment),
            });
        }
    }

    /// 一次跨事业部调拨（按先后传入）；unit 是调出前的归属。
    fn take_transfer(&mut self, device_id: i64, transferred_at: &str, unit: Unit) {
        if let (Some(book), Some(day)) = (self.books.get_mut(&device_id), transferred_at.get(..10).and_then(parse_date)) {
            book.transfers.push((day, unit));
        }
    }

    /// 一份提交。补充上报不要传进来：它不算版本、不计本班完成（#9），本班有没有点检只看原记录。
    fn take_submission(&mut self, device_id: i64, slot: (&str, &str), id: i64, is_current: bool, received_at: Option<&str>, unit: Unit) {
        let Some(index) = parse_date(slot.0).zip(Shift::from_key(slot.1)).and_then(|(day, shift)| self.position(day, shift)) else { return };
        let Some(book) = self.books.get_mut(&device_id) else { return };
        let record = book.slots[index].record.get_or_insert_with(Default::default);
        record.version_count += 1;
        if is_current {
            record.current_submission_id = Some(id);
        }
        // 后台更正、期后修订不参与班次时效，读库时不给收到时刻
        let Some(received) = received_at.and_then(parse_moment) else { return };
        let timing = self.times[index].timing_of(&received);
        if !timing.completes_shift() {
            return; // 超出迟交护栏的提交：内容照收，不让本班算已检（#4 第 4 条护栏）
        }
        if record.first_received_at.is_none_or(|first| received < first) {
            record.first_received_at = Some(received);
            record.first_timing = Some(timing);
            record.unit = unit;
        }
    }

    /// 一条班次例外；同一班多条取最早申报的（先传进来的）。
    fn take_exception(&mut self, device_id: i64, slot: (&str, &str), source: &str, declared_at: &str, unit: Unit) {
        if let Some((_, slot)) = self.slot_mut(device_id, slot.0, slot.1) {
            slot.exception.get_or_insert_with(|| Exception {
                backfilled: source == EXCEPTION_SOURCE_BACKFILL,
                declared_at: moment_or_known(Some(declared_at)),
                unit,
            });
        }
    }

    /// 一条冻结结论。
    fn take_verdict(&mut self, device_id: i64, slot: (&str, &str), state: &str, unit: Unit) {
        if let Some((_, slot)) = self.slot_mut(device_id, slot.0, slot.1) {
            slot.verdict = Some(Verdict { ferry_failed: state == VERDICT_STATE_FERRY_FAILED, unit });
        }
    }


    /// 某天的应检班次（班次键串）。as_of 给定时只看那一刻之前已登记的变更；一条都还没登记过时退回最早一条（建档时的初始计划）。
    pub fn shift_plan_on(&self, device_id: i64, day: NaiveDate, as_of: Option<FactoryTime>) -> &str {
        let plans = self.books.get(&device_id).map(|book| book.plans.as_slice()).unwrap_or_default();
        let effective = || plans.iter().filter(|plan| plan.effective <= day);
        let known = effective().filter(|plan| as_of.is_none_or(|limit| plan.changed_at <= limit)).next_back();
        known.or_else(|| effective().next()).map(|plan| plan.shifts.as_str()).unwrap_or_default()
    }

    /// 某天的设备状态。as_of 给定时按那一刻已知的区间判断：之后才登记的区间不算，之后才被收口的区间按收口前的原止期算；
    /// 有几段都盖住这天的，以最后登记的为准。
    pub fn device_status_on(&self, device_id: i64, day: NaiveDate, as_of: Option<FactoryTime>) -> &str {
        let periods = self.books.get(&device_id).map(|book| book.periods.as_slice()).unwrap_or_default();
        let covers = |period: &&StatusPeriod| {
            let closed_later = as_of.zip(period.closed_at).is_some_and(|(limit, closed)| closed > limit);
            let last_day = if closed_later { period.planned_last_day } else { period.last_day };
            as_of.is_none_or(|limit| period.set_at <= limit) && period.first_day <= day && last_day.is_none_or(|last| last >= day)
        };
        periods.iter().rfind(covers).map(|period| period.status.as_str()).unwrap_or(STATUS_IN_USE)
    }

    /// 有没有冻结结论（漏检、摆渡失败待核、已改判都算有）。
    fn has_verdict(&self, device_id: i64, day: NaiveDate, shift: Shift) -> bool {
        self.slot(device_id, day, shift).is_some_and(|slot| slot.verdict.is_some())
    }

    /// 提交概况。
    pub fn record(&self, device_id: i64, day: NaiveDate, shift: Shift) -> Option<&ShiftRecord> {
        self.slot(device_id, day, shift)?.record.as_ref()
    }

    /// 判定（顺序见模块说明；含 #30② 摆渡积压超时强判「摆渡失败待核」）。
    pub fn state(&self, device: &Device, day: NaiveDate, shift: Shift, now: &FactoryTime) -> ShiftState {
        let computed; // 不在读入范围里的班次，时刻现算
        let times = match self.position(day, shift) {
            Some(index) => &self.times[index],
            None => {
                computed = shift_times(day, shift);
                &computed
            }
        };
        if times.ends_at <= created_at(device) {
            return ShiftState::NotRequired;
        }
        let nothing = Slot::default();
        let slot = self.slot(device.id, day, shift).unwrap_or(&nothing);
        // 工单 #77③（项目方 2026-12-23 定：试运行数据清理后从清理时刻起算应检，之前的班次不判、不计入分母）。
        // 清理把这台设备此前的点检记录和漏检结论都删了（#11 第 8 条），设备档案和建档时刻不动；不设这道闸，
        // 漏检冻结回看时会把试运行期间点检过的班次全判成漏检。
        //   - 清理时刻之前已经结束的班次：不算应检；
        //   - 清理时正在进行的班次：清理前交的已被删掉，不强求重交——之后没有记录就不算应检，交了的照常按时刻判。
        if let Some(purged_at) = self.books.get(&device.id).and_then(|book| book.purged_at)
            && (times.ends_at <= purged_at || (times.starts_at < purged_at && slot.record.is_none()))
        {
            return ShiftState::NotRequired;
        }
        if let Some(timing) = slot.record.as_ref().and_then(|record| record.first_timing) {
            return match timing {
                Timing::Early => ShiftState::Early,
                Timing::OnTime => ShiftState::OnTime,
                _ => ShiftState::Late,
            };
        }
        // 出结论时刻：有例外申报取申报时刻（与冻结时刻取早者），否则取漏检冻结时刻。应检班次与设备状态只采用这之前登记的
        let frozen_at = times.missing_frozen_at();
        let as_of = Some(slot.exception.as_ref().map_or(frozen_at, |exception| exception.declared_at.min(frozen_at)));
        if self.device_status_on(device.id, day, as_of) != STATUS_IN_USE {
            return ShiftState::ExemptDeviceStatus;
        }
        if !self.shift_plan_on(device.id, day, as_of).split(',').any(|k| k == shift.key()) {
            return ShiftState::NotRequired;
        }
        if let Some(exception) = &slot.exception {
            return if exception.backfilled { ShiftState::ExemptBackfilled } else { ShiftState::ExemptDeclared };
        }
        if *now >= frozen_at {
            if let Some(verdict) = slot.verdict {
                return if verdict.ferry_failed { ShiftState::FerryFailed } else { ShiftState::Missing };
            }
            if maybe_in_ferry(times, self.ferry_watermark, &self.undelivered_packages) {
                // #30②（项目方 2026-12-14 裁定，2026-12-22 重申「保持待核」）：滞后超过超时阈值（默认 24 小时）强判「摆渡失败待核」，
                // 单列展示不混入「漏检」；若数据最终送达则自动改判并留痕
                let overdue = *now - frozen_at >= Duration::hours(ferry_backlog_timeout_hours());
                return if overdue { ShiftState::FerryFailed } else { ShiftState::AwaitingFerry };
            }
            return ShiftState::Missing;
        }
        if *now < times.starts_at {
            return ShiftState::NotStarted;
        }
        if *now <= times.window_closes_at { ShiftState::InWindow } else { ShiftState::WindowPassed }
    }

    /// 设备某一天归哪个（事业部, 班组）：那天之后还调拨过的，取随后第一次调拨的调出方；否则就是现在的归属。调拨当天算新事业部的。
    pub fn owner_on<'a>(&'a self, device: &'a Device, day: NaiveDate) -> (&'a str, &'a str) {
        let transfers = self.books.get(&device.id).map(|book| book.transfers.as_slice()).unwrap_or_default();
        match transfers.iter().find(|(moved, _)| *moved > day).and_then(|(_, unit)| self.units.get(*unit as usize)) {
            Some((division, team)) => (division, team),
            None => (&device.division, &device.team),
        }
    }

    /// 这个班次记在哪个（事业部, 班组）名下（#4 第 8 条：不随调拨漂移）：有结论的按生成时固化的归属，没有的按那天设备归谁。
    pub fn attribution<'a>(&'a self, device: &'a Device, day: NaiveDate, shift: Shift, state: ShiftState) -> (&'a str, &'a str) {
        let settled = self.slot(device.id, day, shift).and_then(|slot| match state {
            state if state.is_done() => slot.record.as_ref().map(|record| record.unit),
            ShiftState::Missing | ShiftState::FerryFailed => slot.verdict.map(|verdict| verdict.unit),
            ShiftState::ExemptDeclared | ShiftState::ExemptBackfilled => slot.exception.as_ref().map(|exception| exception.unit),
            _ => None,
        });
        match settled.and_then(|unit| self.units.get(unit as usize)) {
            Some((division, team)) => (division, team),
            None => self.owner_on(device, day),
        }
    }
}

/// 这一班的记录会不会还在摆渡路上：水位线没过冻结时点；或者水位线过了，但有包已到主系统、里面的点检却没落地，可能正装着这一班的记录。
/// 采集端一送出就推水位线，不管主系统导没导成；所以磁盘满、包读不出来（工单 #64），或签名不对被整包拒收时，光看水位线会把点检过的班次判成漏检。
/// `packages` 是没落地的包各自盖住的时间段（包内最早收到时刻, 到达时刻）。从没收到过心跳（没有水位线）的不等。
fn maybe_in_ferry(times: &ShiftTimes, watermark: Option<FactoryTime>, packages: &[(FactoryTime, FactoryTime)]) -> bool {
    let Some(watermark) = watermark else { return false };
    times.missing_frozen_at() > watermark
        || packages.iter().any(|(first, arrived)| times.missing_frozen_at() > *first && times.early_opens_at < *arrived)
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
    /// 按设备（一班都没数到的设备不在里面）
    pub by_device: HashMap<i64, CompletionTally>,
    /// 按事业部（按键排序）
    pub by_division: Vec<(String, CompletionTally)>,
    /// 按（事业部, 班组）
    pub by_team: Vec<((String, String), CompletionTally)>,
    /// 合计
    pub overall: CompletionTally,
}

/// 数 [first, last] 每台设备每一班的结论，只数 `view` 看得到的班次，记到该班归属的事业部、班组名下（不碰库）。
pub fn tally_ledger(ledger: &ShiftLedger, first: NaiveDate, last: NaiveDate, now: &FactoryTime, view: &ShiftView) -> PeriodTally {
    let mut by_device = HashMap::new();
    // 键借用台账里的文字：几万格只有几十种归属，不逐格复制
    let mut by_division: BTreeMap<&str, CompletionTally> = BTreeMap::new();
    let mut by_team: BTreeMap<(&str, &str), CompletionTally> = BTreeMap::new();
    let mut overall = CompletionTally::default();
    let days = days_between(first, last);
    for device in &ledger.devices {
        let mut tally = CompletionTally::default();
        let mut counted = false;
        for &day in &days {
            for shift in SHIFTS_IN_ORDER {
                let state = ledger.state(device, day, shift, now);
                let (division, team) = ledger.attribution(device, day, shift, state);
                if !view.shows(device.id, (division, team)) {
                    continue;
                }
                counted = true;
                tally.add(state, day, shift);
                overall.add(state, day, shift);
                if !team.is_empty() {
                    by_team.entry((division, team)).or_default().add(state, day, shift);
                }
                by_division.entry(division).or_default().add(state, day, shift);
            }
        }
        if counted {
            by_device.insert(device.id, tally);
        }
    }
    PeriodTally {
        by_device,
        by_division: by_division.into_iter().map(|(division, tally)| (division.to_string(), tally)).collect(),
        by_team: by_team.into_iter().map(|((division, team), tally)| ((division.to_string(), team.to_string()), tally)).collect(),
        overall,
    }
}

/// 漏检冻结往回看的天数：后台每轮只扫近几天（断流恢复后补判另传断流开始那天，见 freeze_missed_shifts_since）。
pub const FREEZE_LOOKBACK_DAYS: i64 = 7;

/// 漏检冻结往回看的日期范围 [起始日, 今天]：默认 FREEZE_LOOKBACK_DAYS 天前，传了 first_day 取两者较早的。
fn freeze_window(now: &FactoryTime, first_day: Option<NaiveDate>) -> (NaiveDate, NaiveDate) {
    let today = now.date_naive();
    let default_first = today - Duration::days(FREEZE_LOOKBACK_DAYS);
    (first_day.map_or(default_first, |day| day.min(default_first)), today)
}

/// 「摆渡失败待核」的班次数据到齐了、仍没有点检，改判漏检的说明（留痕与期后调整同一句）。
fn settled_missed_detail(code: &str, name: &str, day: NaiveDate, shift: Shift) -> String {
    format!("{code} {name} {day} {}：摆渡失败待核 → 漏检（这一班的摆渡数据已到齐，仍没有点检记录）", shift.name())
}

/// 封账后才冻结出漏检时，期后调整说明的文字。
fn late_missed_detail(device: &Device, day: NaiveDate, shift: Shift) -> String {
    format!("{} {} {day} {}：封账后才判出漏检（摆渡数据晚到或断流补判后冻结）", device.code, device.name, shift.name())
}

/// unfrozen_missing_shifts 的换算段（不碰库）：同时包含「漏检」与超时强判的「摆渡失败待核」（#30②）。
fn unfrozen_in_ledger(ledger: &ShiftLedger, now: &FactoryTime, first: NaiveDate, last: NaiveDate) -> Vec<(Device, NaiveDate, Shift)> {
    unfrozen_verdicts_in_ledger(ledger, now, first, last)
        .into_iter()
        .map(|(device, day, shift, _)| (device, day, shift))
        .collect()
}

/// 待冻结结论及对应 state（missing 或 ferry_failed，#30②）。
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
                if *now < shift_times(day, shift).missing_frozen_at() || ledger.has_verdict(device.id, day, shift) {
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

/// PostgreSQL 版（#42）：判定口径与上面共用（台账换算、逐班判定、统计、冻结范围都是同一份代码），
/// 只换读写库的写法；漏检冻结改为「事务外算好 → 按设备号升序分小批、锁设备后复核再写」。
pub mod pg;
