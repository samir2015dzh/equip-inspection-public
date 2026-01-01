# -*- coding: utf-8 -*-
"""应检判定与完成情况统计：按时 / 提前填写 / 逾期补填 / 漏检 / 免检（主系统，内网）。

在双端架构里的位置：导入后的点检记录在这里被换算成「设备 × 班次」的完成状态，供首页完成情况、
漏检名单、周报月报、点检月矩阵、汇总包、漏检冻结任务共用——所有页面都用同一套判定，口径不会各算各的。

判定顺序（一个设备某天某班，从上到下命中即止）：
  1. 设备建档之前就已结束的班次 → 不算应检；
  2. 有「计入完成」的提交（迟交护栏内到达的）→ 已检；时效以本班【第 1 份计入完成的版本】的服务器收到时间判定：
     上班前（提前护栏内）=提前填写（计入完成，只标注不标红）、窗口内=按时、窗口后本班内=逾期补填、
     班后迟交护栏内=逾期补填（班后迟交）（需求§6、工单 #4 第 4 条 Q7）。同班后续修改、后台更正都不改变本班时效。
     有提交就算数，哪怕本班不是应检班次或设备处于免检状态（实际填过的内容与异常不能在矩阵、归档里消失）；
  3. 闲置/封存/停运/报废 → 免检（设备状态）（需求§8①）；
  4. 应检班次不含本班 → 本班不检（需求§9）；
  5. 有班次例外申报（批量免检被提前终止撤销的不算，工单 #11 第 4 条）→ 免检；当班/后台申报记「免检（已申报）」，事后补报记「免检（事后补报）」，两者分开计数
     （需求§8②、工单 #4 第 3 条①）；
  6. 本班结束 + 迟交护栏（默认 2 小时）之后仍无有效提交 → 漏检；在此之前：未到班次 / 待检（窗口内）/
     未按时·待补填（窗口已过、仍在补填期内）——窗口关闭只出提醒，不判漏检（需求§7、工单 #4 第 5 条①）。
     工单 #8 第 4 条（断流保护）：收到过采集端心跳后，冻结时刻晚于摆渡水位线（main/ferry_link.py：此前收到的数据
     都已送出的时刻）、又还没冻结结论的班次，不判漏检而记「待摆渡确认」——数据可能还在路上；
     水位线前移（链路恢复、积压导入）后自动按实际数据判定。已冻结的漏检结论不受影响。

第 3、4 步用「哪一版设置」（工单 #4 第 1 条 Q1：应检班次与设备状态变更当天生效）：
  每个班次有一个「出结论时刻」——有例外申报的取申报时刻，否则取漏检冻结时刻（班次结束 + 迟交护栏）。
  判定时只采用在出结论时刻之前已经登记的设置：
    - 当天尚未出结论的班次（结论时刻还在将来）→ 用最新设置，变更立即生效；
    - 已出结论的班次（已判漏检、已申报例外；已提交的在第 2 步就定了）→ 用当时的设置，之后的变更不追溯改写。
  这就是「不追溯改写历史统计」原则（需求§9）在「当天生效」下的落法，无需再把生效日卡在明天。
"""
from collections import defaultdict
from dataclasses import dataclass, field
from datetime import date, datetime

from common.business_calendar import (COMPLETING_TIMINGS, FACTORY_TIMEZONE, SHIFT_KEYS_IN_ORDER, TIMING_EARLY,
                                      TIMING_ON_TIME, classify_timing, days_between, shift_times, to_factory_time)
from common.excel_import import DEVICE_STATUS_IN_USE
from main.database import RECORD_STATE_SUPPLEMENT

# 状态代码 → (中文, 页面样式)
STATE_ON_TIME = "done_ontime"
STATE_EARLY = "done_early"
STATE_LATE = "done_late"
STATE_MISSING = "missing"
STATE_EXEMPT_DECLARED = "exempt_declared"
STATE_EXEMPT_BACKFILLED = "exempt_backfilled"
STATE_EXEMPT_DEVICE_STATUS = "exempt_device_status"
STATE_NOT_REQUIRED = "not_required"
STATE_IN_WINDOW = "in_window"
STATE_WINDOW_PASSED = "window_passed"
STATE_NOT_STARTED = "not_started"
STATE_AWAITING_FERRY = "awaiting_ferry"   # 工单 #8 第 4 条：已过冻结时刻，但摆渡数据还没确认到齐，暂不下漏检结论
STATE_LABELS = {
    STATE_ON_TIME: ("已检·按时", "green"),
    STATE_EARLY: ("已检·提前填写", "green"),
    STATE_LATE: ("已检·逾期补填", "orange"),
    STATE_MISSING: ("漏检", "red"),
    STATE_EXEMPT_DECLARED: ("免检（已申报）", "grey"),
    STATE_EXEMPT_BACKFILLED: ("免检（事后补报）", "orange"),
    STATE_EXEMPT_DEVICE_STATUS: ("免检（设备状态）", "grey"),
    STATE_NOT_REQUIRED: ("本班不检", "grey"),
    STATE_IN_WINDOW: ("待检（窗口内）", ""),
    STATE_WINDOW_PASSED: ("未按时·待补填", "orange"),
    STATE_NOT_STARTED: ("未到班次", "grey"),
    STATE_AWAITING_FERRY: ("待摆渡确认", "orange"),
}
# 已检（计入完成）的状态
DONE_STATES = (STATE_ON_TIME, STATE_EARLY, STATE_LATE)
# 例外来源（shift_exceptions.source）
EXCEPTION_SOURCE_COLLECTOR = "采集端申报"
EXCEPTION_SOURCE_BACKEND = "后台申报"
EXCEPTION_SOURCE_BACKFILL = "事后补报"   # 工单 #4 第 3 条：已结束班次在内网后台补报，分开计数

# 设定类记录（应检班次、状态区间）没有登记时刻时，当作「一直都知道」（旧数据兜底）。
_ALWAYS_KNOWN = datetime(1970, 1, 1, tzinfo=FACTORY_TIMEZONE)


def _parse_moment(text):
    return to_factory_time(datetime.fromisoformat(text)) if text else _ALWAYS_KNOWN


@dataclass
class ShiftRecord:
    """某设备某天某班的提交概况。"""
    first_received_at: datetime = None   # 第一份「计入完成」的版本的服务器收到时间
    first_timing: str = None             # 它的时效
    current_submission_id: int = None
    version_count: int = 0
    division: str = None                 # 第一份计入完成的版本固化的归属（工单 #4 第 8 条）
    team: str = None
    corrected: bool = False              # 有后台更正/期后修订版本


@dataclass
class ShiftException:
    source: str
    declared_at: datetime
    division: str = None
    team: str = None


class ShiftLedger:
    """一次性把一批设备在某段日期内的计划、状态区间、提交、例外、漏检结论读进内存，再逐班判定。

    这样报表、矩阵统计几百个「设备×班次」也只查几次库（v0 每个格子查 3–4 次库）。
    """

    def __init__(self, connection, devices, first_day: date, last_day: date):
        self.devices = list(devices)
        device_ids = [device["id"] for device in self.devices]
        self._plans = defaultdict(list)          # device_id -> [(生效日, 登记时刻, 班次串)]，按生效日、登记先后升序
        self._status_periods = defaultdict(list)  # device_id -> [dict]
        self._shifts = {}                         # (device_id, 日期串, 班次) -> ShiftRecord
        self._exceptions = {}                     # (device_id, 日期串, 班次) -> ShiftException（最早一条）
        self._verdicts = {}                       # (device_id, 日期串, 班次) -> 冻结的漏检结论行
        # 摆渡水位线（工单 #8 第 4 条）：为空表示从没收到过心跳，不挂起漏检判定
        from main.ferry_link import watermark  # 延迟导入：避免循环依赖
        self.ferry_watermark = watermark(connection)
        if not device_ids:
            return
        marks = ",".join("?" * len(device_ids))
        for row in connection.execute(
                f"SELECT device_id, effective_date, changed_at, shift_plan FROM device_shift_plans "
                f"WHERE device_id IN ({marks}) ORDER BY effective_date, id", device_ids):
            self._plans[row["device_id"]].append((row["effective_date"], _parse_moment(row["changed_at"]),
                                                  row["shift_plan"]))
        for row in connection.execute(
                f"SELECT * FROM device_status_periods WHERE device_id IN ({marks}) ORDER BY id", device_ids):
            self._status_periods[row["device_id"]].append(dict(row))
        span = device_ids + [str(first_day), str(last_day)]
        for row in connection.execute(
                f"SELECT id, device_id, biz_date, shift_key, received_at, record_state, source, division, team "
                f"FROM submissions WHERE device_id IN ({marks}) AND biz_date BETWEEN ? AND ? ORDER BY version, id", span):
            if row["record_state"] == RECORD_STATE_SUPPLEMENT:
                continue  # 工单 #9：追加异常补充上报不算版本、不计本班完成（本班有没有点检只看原记录）
            record = self._shifts.setdefault((row["device_id"], row["biz_date"], row["shift_key"]), ShiftRecord())
            record.version_count += 1
            if row["record_state"] == "current":
                record.current_submission_id = row["id"]
            if row["source"] and row["source"] != "采集端":
                record.corrected = True
                continue  # 后台更正/期后修订不参与班次时效
            received = to_factory_time(datetime.fromisoformat(row["received_at"]))
            timing = classify_timing(date.fromisoformat(row["biz_date"]), row["shift_key"], received)
            if timing not in COMPLETING_TIMINGS:
                continue  # 超出迟交护栏的提交：内容照收，不让本班算已检（工单 #4 第 4 条护栏）
            if record.first_received_at is None or received < record.first_received_at:
                record.first_received_at, record.first_timing = received, timing
                record.division, record.team = row["division"], row["team"]
        for row in connection.execute(
                f"SELECT device_id, biz_date, shift_key, source, declared_at, division, team FROM shift_exceptions "
                f"WHERE device_id IN ({marks}) AND biz_date BETWEEN ? AND ? AND revoked_at IS NULL "   # 提前终止撤销的不算（工单 #11 第 4 条）
                f"ORDER BY declared_at", span):
            key = (row["device_id"], row["biz_date"], row["shift_key"])
            if key not in self._exceptions:
                self._exceptions[key] = ShiftException(row["source"] or EXCEPTION_SOURCE_BACKEND,
                                                       _parse_moment(row["declared_at"]), row["division"], row["team"])
        for row in connection.execute(
                f"SELECT * FROM missed_shift_verdicts WHERE device_id IN ({marks}) AND biz_date BETWEEN ? AND ?", span):
            self._verdicts[(row["device_id"], row["biz_date"], row["shift_key"])] = row

    # ---- 单项查询

    def conclusion_moment(self, device_id, day, shift_key):
        """班次的「出结论时刻」：有例外申报取申报时刻（与冻结时刻取早者），否则取漏检冻结时刻（见模块说明）。"""
        frozen_at = shift_times(day, shift_key).missing_frozen_at
        exception = self._exceptions.get((device_id, str(day), shift_key))
        return min(exception.declared_at, frozen_at) if exception else frozen_at

    def shift_plan_on(self, device_id, day, as_of=None):
        """某天的应检班次。as_of 给定时只看 as_of 之前已登记的变更（工单 #4 第 1 条）；
        一条都还没登记过时退回最早一条（建档时的初始计划）。"""
        candidates = [(effective, changed, plan) for effective, changed, plan in self._plans[device_id]
                      if effective <= str(day)]
        if not candidates:
            return ""
        known = [entry for entry in candidates if as_of is None or entry[1] <= as_of]
        return (known or candidates[:1])[-1][2]

    def device_status_on(self, device_id, day, as_of=None):
        """某天的设备状态。as_of 给定时按 as_of 那一刻已知的区间判断：之后才登记的区间不算，
        之后才被收口的区间按收口前的原止期算（工单 #4 第 1 条：已出结论的班次不追溯改写）。"""
        text = str(day)
        found = DEVICE_STATUS_IN_USE
        for period in self._status_periods[device_id]:
            if as_of is not None and _parse_moment(period["set_at"]) > as_of:
                continue
            last_day = period["last_day"]
            if as_of is not None and period["closed_at"] and _parse_moment(period["closed_at"]) > as_of:
                last_day = period["planned_last_day"]
            if period["first_day"] <= text and (last_day is None or last_day >= text):
                found = period["status"]
        return found

    def record(self, device_id, day, shift_key):
        return self._shifts.get((device_id, str(day), shift_key))

    def has_any_record(self, device_id, shift_key):
        """这段日期内该设备在某班次是否有过提交（矩阵决定显示哪些班次列时用）。"""
        return any(key[0] == device_id and key[2] == shift_key and record.current_submission_id
                   for key, record in self._shifts.items())

    def exception(self, device_id, day, shift_key):
        return self._exceptions.get((device_id, str(day), shift_key))

    def verdict(self, device_id, day, shift_key):
        return self._verdicts.get((device_id, str(day), shift_key))

    # ---- 判定（顺序见模块说明）

    def state(self, device, day, shift_key, now):
        times = shift_times(day, shift_key)
        if times.ends_at <= to_factory_time(datetime.fromisoformat(device["created_at"])):
            return STATE_NOT_REQUIRED
        record = self.record(device["id"], day, shift_key)
        if record and record.first_received_at:
            if record.first_timing == TIMING_EARLY:
                return STATE_EARLY
            return STATE_ON_TIME if record.first_timing == TIMING_ON_TIME else STATE_LATE
        as_of = self.conclusion_moment(device["id"], day, shift_key)
        if self.device_status_on(device["id"], day, as_of) != DEVICE_STATUS_IN_USE:
            return STATE_EXEMPT_DEVICE_STATUS
        if shift_key not in self.shift_plan_on(device["id"], day, as_of).split(","):
            return STATE_NOT_REQUIRED
        exception = self.exception(device["id"], day, shift_key)
        if exception:
            return STATE_EXEMPT_BACKFILLED if exception.source == EXCEPTION_SOURCE_BACKFILL else STATE_EXEMPT_DECLARED
        if now >= times.missing_frozen_at:
            if (self.ferry_watermark is not None and times.missing_frozen_at > self.ferry_watermark
                    and self.verdict(device["id"], day, shift_key) is None):
                return STATE_AWAITING_FERRY
            return STATE_MISSING
        if now < times.starts_at:
            return STATE_NOT_STARTED
        return STATE_IN_WINDOW if now <= times.window_closes_at else STATE_WINDOW_PASSED

    def attribution(self, device, day, shift_key, state):
        """这个班次的结论记在哪个事业部/班组名下（工单 #4 第 8 条：按生成时固化的归属汇总，不随调拨漂移）。"""
        if state in DONE_STATES:
            record = self.record(device["id"], day, shift_key)
            if record and record.division:
                return record.division, record.team or ""
        elif state == STATE_MISSING:
            verdict = self.verdict(device["id"], day, shift_key)
            if verdict is not None and verdict["division"]:
                return verdict["division"], verdict["team"] or ""
        elif state in (STATE_EXEMPT_DECLARED, STATE_EXEMPT_BACKFILLED):
            exception = self.exception(device["id"], day, shift_key)
            if exception and exception.division:
                return exception.division, exception.team or ""
        return device["division"], device["team"] or ""


@dataclass
class CompletionTally:
    """一组「设备×班次」的计数。按时率 = 按时 ÷（按时 + 逾期 + 漏检），即只算已有结论的应检班次；
    提前填写计入按时（工单 #4 Q7 补充③：只标注不标红，计入所选班次的完成），另单列条数。
    免检（事后补报）与当班申报的免检分开计数（工单 #4 第 3 条①）。"""
    on_time: int = 0
    early: int = 0
    late: int = 0
    missing: int = 0
    exempt_declared: int = 0
    exempt_backfilled: int = 0
    exempt_device_status: int = 0
    details: list = field(default_factory=list)  # [(日期, 班次, 状态)]，只记逾期、漏检、事后补报

    def add(self, state, day=None, shift_key=None):
        if state in (STATE_ON_TIME, STATE_EARLY):
            self.on_time += 1
            if state == STATE_EARLY:
                self.early += 1
        elif state == STATE_LATE:
            self.late += 1
            self.details.append((day, shift_key, state))
        elif state == STATE_MISSING:
            self.missing += 1
            self.details.append((day, shift_key, state))
        elif state == STATE_EXEMPT_DECLARED:
            self.exempt_declared += 1
        elif state == STATE_EXEMPT_BACKFILLED:
            self.exempt_backfilled += 1
            self.details.append((day, shift_key, state))
        elif state == STATE_EXEMPT_DEVICE_STATUS:
            self.exempt_device_status += 1

    @property
    def concluded(self):
        return self.on_time + self.late + self.missing

    @property
    def on_time_rate_text(self):
        return f"{self.on_time / self.concluded:.0%}" if self.concluded else "—"


def tally_period(connection, devices, first_day, last_day, now, visible_from=None):
    """统计一段日期内的完成情况（周报、月报、日报共用，需求§7、§10）。

    返回 (按设备, 按事业部, 按班组, 全部合计)，前三者都是 {键: CompletionTally}。
    事业部/班组按每个班次结论的固化归属汇总（工单 #4 第 8 条）：设备调拨后，调拨前的班次仍记在原事业部名下。
    班组键为 (事业部, 班组名)；班组只是分组统计维度（需求§9），没有班组的不进班组统计。
    visible_from：{设备 id: 最早可见日期}，调拨进来的设备在新事业部默认只看调拨日之后（由视图层按账号算好传入）。
    """
    ledger = ShiftLedger(connection, devices, first_day, last_day)
    by_device, by_division, by_team = {}, defaultdict(CompletionTally), defaultdict(CompletionTally)
    overall = CompletionTally()
    for device in ledger.devices:
        tally = CompletionTally()
        since = (visible_from or {}).get(device["id"])
        for day in days_between(first_day, last_day):
            if since and day < since:
                continue
            for shift_key in SHIFT_KEYS_IN_ORDER:
                state = ledger.state(device, day, shift_key, now)
                tally.add(state, day, shift_key)
                division, team = ledger.attribution(device, day, shift_key, state)
                by_division[division].add(state)
                overall.add(state)
                if team:
                    by_team[(division, team)].add(state)
        by_device[device["id"]] = tally
    return by_device, dict(by_division), dict(by_team), overall
