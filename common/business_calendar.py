# -*- coding: utf-8 -*-
"""业务日历：班次、填写窗口、点检月、自然周。

在双端架构里的位置：采集端（外网）与主系统（内网）共用的纯计算模块，不碰数据库、不碰网络。
采集端用它判断「现在属于哪一班、是否已过填写窗口」，主系统用它判定按时/逾期/漏检、切分周报与月报。

时间口径：班次时刻是厂内作息制度时间，统一按显式时区 FACTORY_TIMEZONE（Asia/Shanghai）计算，
不依赖运行机器的本地时区设置（容器、虚拟机的系统时区是什么都不影响判定）。
"""
import os
from dataclasses import dataclass
from datetime import date, datetime, time, timedelta
from zoneinfo import ZoneInfo

# 厂内作息所在时区。班次 08:30、16:30 等都是这个时区的墙上时间。
FACTORY_TIMEZONE = ZoneInfo("Asia/Shanghai")

# 每班上班后可填写点检表的时长：3.5 小时（需求§6：早班 08:30–12:00、中班 16:30–20:00、晚班 00:00–03:30）。
FILL_WINDOW = timedelta(hours=3, minutes=30)

# ---- 班次护栏（工单 #4 第 4 条 Q7 与第 5 条；维护方拟定、可调，两端读同名环境变量，部署时两端必须一致）----
# 迟交护栏：本班结束后这么久之内到达采集端的提交仍算原班次（记「逾期补填」）；超过的不再算原班次。
# 同一个时点也是漏检冻结时点：本班结束 + 迟交护栏之后才判漏检（需求§7、工单 #4 第 5 条①）。默认 2 小时。
LATE_SUBMISSION_GRACE = timedelta(hours=float(os.environ.get("LATE_SUBMISSION_GRACE_HOURS", "2")))
# 提前护栏：下一班上班前这么久之内，操作者可以选「下一班」提前填写（工单 #4 第 4 条 Q7 补充②）。默认 1 小时。
EARLY_FILL_LEAD = timedelta(hours=float(os.environ.get("EARLY_FILL_LEAD_HOURS", "1")))


@dataclass(frozen=True)
class ShiftDefinition:
    """一个班次的制度定义（需求§6，三班倒）。

    start/end 是归属日当天的墙上时间；end_next_day=True 表示下班时刻在次日（中班 24:00 即次日 00:00）。
    """
    key: str
    name: str
    start: time
    end: time
    end_next_day: bool = False


# 班次按一天内的先后排序：晚班 00:00 起最早，所以排第一。
# 需求§6：点检归属按班次起始日算，晚班 00:00 起的班归当日。
SHIFTS = (
    ShiftDefinition("night", "晚班", time(0, 0), time(8, 30)),
    ShiftDefinition("early", "早班", time(8, 30), time(16, 30)),
    ShiftDefinition("mid", "中班", time(16, 30), time(0, 0), end_next_day=True),
)
SHIFT_BY_KEY = {shift.key: shift for shift in SHIFTS}
SHIFT_KEYS_IN_ORDER = tuple(shift.key for shift in SHIFTS)
ALL_SHIFT_KEYS_TEXT = ",".join(SHIFT_KEYS_IN_ORDER)  # 新设备默认三班全检（需求§9）
SHIFT_NAME_TO_KEY = {"晚": "night", "早": "early", "中": "mid",
                     "晚班": "night", "早班": "early", "中班": "mid"}


def shift_name(shift_key: str) -> str:
    return SHIFT_BY_KEY[shift_key].name


@dataclass(frozen=True)
class ShiftTimes:
    """某一天某一班的三个关键时刻（均为带时区的 datetime）。"""
    starts_at: datetime
    window_closes_at: datetime  # 填写窗口截止：此刻（含）之前提交=按时；过了只出「未按时提醒」，不判漏检
    ends_at: datetime           # 下班时刻：此刻之前提交=逾期补填
    early_opens_at: datetime    # 最早可提前填写的时刻 = 上班时刻 − 提前护栏（工单 #4 Q7 补充②）
    late_guard_ends_at: datetime  # 迟交护栏截止 = 下班时刻 + 迟交护栏：此刻之前到达的班后提交仍算原班次；
                                  # 此刻之后仍无有效提交才冻结判定漏检（需求§7、工单 #4 第 5 条①）

    @property
    def missing_frozen_at(self) -> datetime:
        """漏检冻结时点（= 迟交护栏截止），起个业务名字给判定代码用，读起来不绕。"""
        return self.late_guard_ends_at


def factory_now() -> datetime:
    """当前时刻（厂内时区）。服务器时间是权威时间（需求§2 第①层校验）。"""
    return datetime.now(FACTORY_TIMEZONE)


def to_factory_time(moment: datetime) -> datetime:
    """把任意带时区的时刻换算成厂内时区；不带时区的按厂内时区理解。"""
    if moment.tzinfo is None:
        return moment.replace(tzinfo=FACTORY_TIMEZONE)
    return moment.astimezone(FACTORY_TIMEZONE)


def shift_of(moment: datetime):
    """返回 moment 所属的 (归属日期, 班次 key)。

    需求§6：晚班 00:00–08:30、早班 08:30–16:30、中班 16:30–24:00；归属按班次起始日。
    """
    local = to_factory_time(moment)
    clock = local.time()
    for shift in SHIFTS:
        if shift.end_next_day:
            if clock >= shift.start:
                return local.date(), shift.key
        elif shift.start <= clock < shift.end:
            return local.date(), shift.key
    raise AssertionError("班次定义未覆盖全天 24 小时")  # 定义完整时不可能走到这里


def shift_times(biz_date: date, shift_key: str) -> ShiftTimes:
    shift = SHIFT_BY_KEY[shift_key]
    starts_at = datetime.combine(biz_date, shift.start, FACTORY_TIMEZONE)
    end_date = biz_date + timedelta(days=1) if shift.end_next_day else biz_date
    ends_at = datetime.combine(end_date, shift.end, FACTORY_TIMEZONE)
    return ShiftTimes(
        starts_at=starts_at,
        window_closes_at=starts_at + FILL_WINDOW,
        ends_at=ends_at,
        early_opens_at=starts_at - EARLY_FILL_LEAD,
        late_guard_ends_at=ends_at + LATE_SUBMISSION_GRACE,
    )


# 提交时效分类（需求§6；工单 #4 第 4 条 Q7：班次由操作者自选，按所选班次与提交时间的关系标注）
TIMING_EARLY = "early"              # 所选班次上班前提交（提前护栏内）=「提前填写」：只标注不标红，计入所选班次的完成
TIMING_ON_TIME = "ontime"           # 填写窗口内提交=按时
TIMING_LATE = "late"                # 窗口过后、本班结束前提交=逾期补填（照常记录、单独标记、不算按时）
TIMING_AFTER_SHIFT = "after_shift"  # 本班结束后、迟交护栏内到达=逾期补填（班后迟交），仍算原班次（Q7）
TIMING_BEYOND_GUARD = "beyond_guard"  # 迟交护栏之后才到（采集端会拦，正常到不了主系统）：内容照收，不计原班次完成
TIMING_CORRECTION = "correction"     # 后台更正 / 期后修订生成的版本（工单 #4 第 2 条②⑥）：不参与班次时效判定
TIMING_NAMES = {TIMING_EARLY: "提前填写", TIMING_ON_TIME: "按时", TIMING_LATE: "逾期补填",
                TIMING_AFTER_SHIFT: "逾期补填（班后迟交）", TIMING_BEYOND_GUARD: "超出迟交护栏（不计完成）",
                TIMING_CORRECTION: "后台更正"}
# 能让班次算「已检」的时效（超出迟交护栏的不算）
COMPLETING_TIMINGS = (TIMING_EARLY, TIMING_ON_TIME, TIMING_LATE, TIMING_AFTER_SHIFT)


def classify_timing(biz_date: date, shift_key: str, submitted_at: datetime) -> str:
    """按服务器收到时间与所选班次的关系判定一次提交的时效（需求§6、工单 #4 第 4 条 Q7）。"""
    times = shift_times(biz_date, shift_key)
    moment = to_factory_time(submitted_at)
    if moment < times.starts_at:
        return TIMING_EARLY
    if moment <= times.window_closes_at:
        return TIMING_ON_TIME
    if moment < times.ends_at:
        return TIMING_LATE
    if moment <= times.late_guard_ends_at:
        return TIMING_AFTER_SHIFT
    return TIMING_BEYOND_GUARD


# ---------------------------------------------------------------- 操作者自选班次（工单 #4 第 4 条 Q7 补充）

def neighbor_shift(biz_date: date, shift_key: str, step: int):
    """前一班（step=-1）或后一班（step=+1）的 (归属日期, 班次 key)。晚班的前一班是前一天的中班。"""
    index = SHIFT_KEYS_IN_ORDER.index(shift_key) + step
    day_shift, index = divmod(index, len(SHIFT_KEYS_IN_ORDER))
    return biz_date + timedelta(days=day_shift), SHIFT_KEYS_IN_ORDER[index]


@dataclass(frozen=True)
class ShiftChoice:
    """填表页上可选的一个班次。relation：previous 上一班（迟交护栏内）/ current 当前班 / next 下一班（提前护栏内）。"""
    biz_date: date
    shift_key: str
    relation: str

    @property
    def value(self) -> str:
        """表单与链接里用的取值，如 2026-12-21.night。"""
        return f"{self.biz_date}.{self.shift_key}"

    @property
    def label(self) -> str:
        return shift_label(self.biz_date, self.shift_key)

    @property
    def span_text(self) -> str:
        return shift_span_text(self.shift_key)


def parse_shift_choice_value(text):
    """把 2026-12-21.night 解析回 (日期, 班次 key)；格式不对返回 None。"""
    day_text, _, key = str(text or "").partition(".")
    day = parse_date_or_none(day_text)
    return (day, key) if day and key in SHIFT_BY_KEY else None


def selectable_shifts(moment: datetime):
    """某时刻填表页可选的班次与默认选中项（工单 #4 第 4 条 Q7 补充①②）。

    只许选：当前班次；上一班（仍在其班后迟交护栏内）；下一班（已进入其班前提前护栏）。范围之外的班次不出现
    （不许上午就填晚班、也不许隔天补前天的）。默认选中：正处某班内默认该班；已进入下一班提前护栏则默认下一班
    （此时填表页先弹窗二次确认，见采集端）。返回 (可选项列表（按时间先后）, 默认项)。
    """
    local = to_factory_time(moment)
    current_day, current_key = shift_of(local)
    choices = []
    previous_day, previous_key = neighbor_shift(current_day, current_key, -1)
    if local <= shift_times(previous_day, previous_key).late_guard_ends_at:
        choices.append(ShiftChoice(previous_day, previous_key, "previous"))
    current = ShiftChoice(current_day, current_key, "current")
    choices.append(current)
    next_day, next_key = neighbor_shift(current_day, current_key, +1)
    default = current
    if local >= shift_times(next_day, next_key).early_opens_at:
        default = ShiftChoice(next_day, next_key, "next")
        choices.append(default)
    return choices, default


def shift_span_text(shift_key: str) -> str:
    """班次时段文字，如「16:30–24:00」（中班下班写 24:00，与制度表述一致）。"""
    shift = SHIFT_BY_KEY[shift_key]
    end_text = "24:00" if shift.end_next_day else f"{shift.end:%H:%M}"
    return f"{shift.start:%H:%M}–{end_text}"


def shift_label(biz_date: date, shift_key: str) -> str:
    """完整归属标签，如「12 月 21 日 晚班（00:00–08:30）」（工单 #4 Q7 补充⑥：显式展示归属日期与班次）。

    归属日期按所选班次的计划起始时间算，不按提交日（20 日 23:15 选下一班晚班 → 归 21 日晚班）。
    """
    return f"{biz_date.month} 月 {biz_date.day} 日 {SHIFT_BY_KEY[shift_key].name}（{shift_span_text(shift_key)}）"


@dataclass(frozen=True)
class InspectionMonth:
    """点检月：上月 21 日至本月 20 日（需求§10，对齐现行 20 号收表习惯）。"""
    first_day: date
    last_day: date

    @property
    def label(self) -> str:
        return f"{self.first_day:%Y-%m-%d} ~ {self.last_day:%Y-%m-%d}"

    @property
    def file_label(self) -> str:
        """文件名用的短标签，以截止月命名，如 2026-12 表示 2026-11-21 ~ 2026-12-20。"""
        return f"{self.last_day:%Y-%m}"


# 点检月的切分日：每月 20 日收口，21 日起算下一个点检月（需求§10）。
INSPECTION_MONTH_CLOSING_DAY = 20


def inspection_month_of(day: date) -> InspectionMonth:
    """返回 day 所在的点检月。例：12-20 属于 11-21~12-20；12-21 属于 12-21~次年 01-20。"""
    if day.day > INSPECTION_MONTH_CLOSING_DAY:
        first = date(day.year, day.month, INSPECTION_MONTH_CLOSING_DAY + 1)
        last_year, last_month = (day.year + 1, 1) if day.month == 12 else (day.year, day.month + 1)
    else:
        first_year, first_month = (day.year - 1, 12) if day.month == 1 else (day.year, day.month - 1)
        first = date(first_year, first_month, INSPECTION_MONTH_CLOSING_DAY + 1)
        last_year, last_month = day.year, day.month
    return InspectionMonth(first, date(last_year, last_month, INSPECTION_MONTH_CLOSING_DAY))


def previous_inspection_month(day: date) -> InspectionMonth:
    """day 所在点检月的上一个点检月。21 日自动出汇总包时用它（需求§7、§10）。"""
    return inspection_month_of(inspection_month_of(day).first_day - timedelta(days=1))


# 点检月封账时刻：下一点检月首日（21 日）的这个钟点（需求§7：21 日 06:00 生成上一点检月汇总包并封账）。
# 从 00:00 推迟到 06:00，是为了覆盖 20 日中班（24:00 下班）的 2 小时迟交护栏与夜间摆渡延迟（工单 #4 第 5 条②），可配置。
MONTH_CLOSING_HOUR = float(os.environ.get("MONTHLY_PACKAGE_HOUR", "6"))


def month_sealed_at(month: InspectionMonth) -> datetime:
    """点检月的封账时刻：此刻起汇总包生成，原记录锁定，后续改动只能走期后修订（工单 #4 第 2 条⑥、第 5 条③）。"""
    next_first_day = month.last_day + timedelta(days=1)
    return datetime.combine(next_first_day, time(0, 0), FACTORY_TIMEZONE) + timedelta(hours=MONTH_CLOSING_HOUR)


def is_month_sealed(biz_date: date, now: datetime) -> bool:
    """biz_date 所在点检月在 now 时是否已封账。"""
    return to_factory_time(now) >= month_sealed_at(inspection_month_of(biz_date))


def natural_week_of(day: date):
    """自然周（周一至周日，周日收口），返回 (周一, 周日)（需求§10 周报口径）。"""
    monday = day - timedelta(days=day.weekday())
    return monday, monday + timedelta(days=6)


def days_between(first_day: date, last_day: date):
    """闭区间 [first_day, last_day] 内的每一天。"""
    day = first_day
    while day <= last_day:
        yield day
        day += timedelta(days=1)


def parse_date_or_none(text):
    """解析 yyyy-mm-dd；空串或格式不对返回 None（页面参数用，避免 500）。"""
    try:
        return date.fromisoformat(str(text).strip()) if text else None
    except ValueError:
        return None
