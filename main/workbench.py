# -*- coding: utf-8 -*-
"""设备员待办工作台（工单 #12 第 9、10 条）：管理端首页最上面「一屏待办」的数据。

在双端架构里的位置：主系统（内网）的「看」类汇总，只读现有数据、不另存任何东西。登录即见、点卡直达，
把设备员最要紧的五类事放在一屏里：
  ① 待复核标红数（突出高危）——需求§2；分级口径见 main/flag_review.py（工单 #11 第 3 条）；
  ② 本班「未按时·待补填」提醒数与上一班漏检数——需求§6、§7（窗口关闭只提醒、迟交护栏后才判漏检）；
  ③ 进行中未关闭的异常事件，按持续时长倒序——需求§4；
  ④ 摆渡链路与后台队列状态——工单 #2、#8；
  ⑤ 即将到期的免检设备（工单 #12 第 10 条）：设了止期的闲置/封存/停运区间，到期前 EXEMPTION_EXPIRY_NOTICE（24 小时）
     起在这里提醒设备员「按期恢复在用（确认）」或「一键延期」，防忘改日期、到期后连刷假漏检；
     没设止期的长期免检（闲置/封存常见）不提醒——手动改回在用才恢复考核（需求§8①）。
范围：一律按当前账号可见的设备与事业部（与各清单页同一口径），设备员只看到本事业部。
"""
from datetime import datetime, time, timedelta

from common.business_calendar import FACTORY_TIMEZONE, neighbor_shift, shift_name, shift_of
from common.excel_import import DEVICE_EXEMPT_STATUSES
from main import ferry_link, flag_review
from main.inspection_status import STATE_MISSING, STATE_WINDOW_PASSED, ShiftLedger
from main.reporting import abnormal_event_rows

# 免检到期提醒提前量（工单 #12 第 10 条：到期前 24 小时）
EXEMPTION_EXPIRY_NOTICE = timedelta(hours=24)
# 「一键延期」可选的天数（工单 #12 第 10 条）：常见的再停一天、三天、一周；更长的到设备详情页重新设定
EXTEND_DAY_CHOICES = (1, 3, 7)
# 工作台上「进行中异常」只列持续最久的这么几条，其余点卡片进异常清单看
TOP_OPEN_EVENTS = 5


def exemption_ends_at(last_day):
    """免检区间的结束时刻：止期当天的班次（含当天 00:00 起的晚班）都免检，第二天 00:00 起的第一个班次恢复考核。

    需求§6：点检归属按班次起始日算，晚班 00:00 起的班归当日——所以「止期之后的第一个应检班次」就是止期次日的晚班，
    它在次日 00:00 开始。
    """
    return datetime.combine(last_day + timedelta(days=1), time(0, 0), tzinfo=FACTORY_TIMEZONE)


def expiring_exemptions(connection, device_ids, now):
    """⑤ 即将到期的免检：此刻生效、设了止期、结束时刻在 24 小时内、设备员还没确认按期恢复的区间。按结束时刻先后排。"""
    if not device_ids:
        return []
    today = now.date()
    marks = ",".join("?" * len(device_ids))
    statuses = ",".join("?" * len(DEVICE_EXEMPT_STATUSES))
    rows = connection.execute(
        f"SELECT p.*, d.code, d.name, d.division FROM device_status_periods p JOIN devices d ON d.id=p.device_id "
        f"WHERE p.device_id IN ({marks}) AND p.status IN ({statuses}) AND p.first_day<=? AND p.last_day IS NOT NULL "
        f"AND p.last_day>=? AND p.end_confirmed_at IS NULL AND d.retired_at IS NULL ORDER BY p.last_day, d.code",
        list(device_ids) + list(DEVICE_EXEMPT_STATUSES) + [str(today), str(today)]).fetchall()
    result = []
    for row in rows:
        ends_at = exemption_ends_at(datetime.fromisoformat(row["last_day"]).date())
        left = ends_at - now
        if timedelta(0) < left <= EXEMPTION_EXPIRY_NOTICE:
            result.append({"period": row, "ends_at": ends_at, "hours_left": max(int(left.total_seconds() // 3600), 0)})
    return result


def flag_counts(connection, scope_clause, scope_args, is_division_staff):
    """① 待复核标红：(待处理总数, 其中高危数)。设备员不计已初核、等部门终核的高危项（那一步不在他手上，见 /flags）。"""
    extra = ""
    if is_division_staff:
        extra = " AND NOT (COALESCE(f.risk, 'medium')='high' AND f.staff_reviewed_at IS NOT NULL)"
    rows = connection.execute(
        f"SELECT f.risk, f.kind, f.detail FROM flags f JOIN devices d ON d.id=f.device_id "
        f"LEFT JOIN submissions s ON s.id=f.submission_id WHERE f.reviewed_at IS NULL{scope_clause}{extra}",
        scope_args).fetchall()
    high = sum(1 for row in rows if flag_review.risk_of(row) == flag_review.RISK_HIGH)
    return len(rows), high


def shift_reminders(connection, devices, now):
    """② 本班「未按时·待补填」与上一班漏检：返回 {current_label, previous_label, late: [...], missing: [...]}，
    late / missing 的元素是 (设备, 归属日期, 班次)。"""
    current = shift_of(now)
    previous = neighbor_shift(current[0], current[1], -1)
    ledger = ShiftLedger(connection, devices, min(previous[0], current[0]), current[0])
    late, missing = [], []
    for device in devices:
        if ledger.state(device, current[0], current[1], now) == STATE_WINDOW_PASSED:
            late.append((device, current[0], current[1]))
        if ledger.state(device, previous[0], previous[1], now) == STATE_MISSING:
            missing.append((device, previous[0], previous[1]))
    return {"current_label": f"{current[0]:%m-%d} {shift_name(current[1])}",
            "previous_label": f"{previous[0]:%m-%d} {shift_name(previous[1])}", "late": late, "missing": missing}


def open_events_by_duration(connection, device_ids):
    """③ 进行中的异常事件（不含误报作废与待确认作废），按持续时长从长到短。"""
    rows = [row for row in abnormal_event_rows(connection, device_ids=list(device_ids), include_voided=False)
            if row["state"] == "open" and row["void_state"] == ""]
    return sorted(rows, key=lambda row: row["duration_minutes"], reverse=True)


def ferry_and_queue(connection, queue):
    """④ 摆渡链路与后台队列：链路状态（正常/中断/未知）、采集端积压条数、主系统队列失败与待处理数。"""
    link = ferry_link.link_status(connection)
    problems = []
    if link["state"] == ferry_link.LINK_DOWN:
        problems.append(f"摆渡链路中断 {link['silent_minutes']} 分钟")
    elif link["state"] == ferry_link.LINK_UNKNOWN:
        problems.append("还没收到过采集端心跳")
    if link.get("backlog"):
        problems.append(f"采集端积压 {link['backlog']} 条")
    if queue and queue["counts"].get("failed"):
        problems.append(f"后台任务失败 {queue['counts']['failed']} 个")
    return {"link": link, "problems": problems, "waiting": queue["waiting"] if queue else None}
