# -*- coding: utf-8 -*-
"""班次例外事后补报（主系统，内网；工单 #4 第 3 条，项目方 2026-12-11 裁定 Q8）。

在双端架构里的位置：只在内网后台（「班次例外」页）由事业部设备员（本事业部）/设备部门操作。
操作者扫码端只能申报当班例外——反向同步给外网的只有最近 1–2 个班次，外网也选不到更早的班次（第 3 条④）。

口径：
  ① 已结束的班次可补报例外（本班未开机 / 停机维修 / 操作者请假无人替等既有事由）；补报记录显著标注「事后补报」，
     带申报人、申报时间、事由，在例外清单与统计里与当班申报分开计数、不混同；
  ② 补报成立后该班次结论改记「免检（事后补报）」；若原来已判漏检，原漏检结论不删除，改记过程留痕可查
     （main/missed_shifts.py）——不许无痕洗掉；
  ③ 补报次数按设备与事业部（班组）统计；单台设备一个点检月内事后补报达到阈值（默认 3 次，BACKFILL_ALERT_THRESHOLD）
     即进系统内通知清单，提醒设备管理部门复核（系统外推送口径未定前只做系统内）；
  ④ 补报截止为该点检月封账前（下一点检月 21 日 06:00 前），超期锁死，不许跨月补报洗掉上月漏检。
  另：已经有提交的班次不能补报（已检就是已检）；本来就不检、设备状态免检、已有例外的班次也不需要补报。
"""
import os

from common.business_calendar import factory_now, inspection_month_of, shift_name, shift_times
from main.database import now_text, record_audit
from main.inspection_status import (EXCEPTION_SOURCE_BACKFILL, STATE_AWAITING_FERRY, STATE_LABELS, STATE_MISSING,
                                    STATE_WINDOW_PASSED, ShiftLedger)
from main.missed_shifts import freeze_one, overturn_verdict
from main.month_closing import MonthSealed, ensure_month_open
from main.notifications import NOTICE_BACKFILL_OVER_LIMIT, notify

# 单台设备一个点检月内事后补报达到这个次数就通知设备管理部门（工单 #4 第 3 条③，维护方拟定、可配）
BACKFILL_ALERT_THRESHOLD = int(os.environ.get("BACKFILL_ALERT_THRESHOLD", "3"))
# 补报事由最多保留 200 字。依据：与同一张表 shift_exceptions.reason 的采集端来源同一上限——采集端申报的例外
# 经摆渡导入时截 200 字（main/ferry_import.py 导入例外包处）；也与后台各处「一句话说明」（设备状态变更原因、
# 争议保留原因、通知处理结论等）的 200 字口径一致。事由是固定选项 +「其他」时的一句说明，200 字足够；
# 截断只防异常长文本撑大清单与导出，不是业务规则（业务规格 未规定长度）。
REASON_MAX_CHARS = 200


class BackfillRefused(Exception):
    """不能补报，message 直接展示给操作人。"""


def backfill_exception(connection, device, biz_date, shift_key, reason, actor, now=None):
    """事后补报一个「设备 × 班次」例外（规则见模块说明）。返回 (补报 id, 本点检月该设备累计补报次数, 是否触发通知)。"""
    now = now or factory_now()
    label = f"{device['code']} {biz_date} {shift_name(shift_key)}"
    if now < shift_times(biz_date, shift_key).ends_at:
        raise BackfillRefused(f"{label} 还没结束：当班例外请由操作者扫码申报或用上方「后台申报」，事后补报只针对已结束的班次")
    try:
        ensure_month_open(biz_date, now, "事后补报")
    except MonthSealed as sealed:
        raise BackfillRefused(f"{label}：{sealed}（事后补报截止于封账前，超期锁死）")
    ledger = ShiftLedger(connection, [device], biz_date, biz_date)
    state = ledger.state(device, biz_date, shift_key, now)
    if state == STATE_AWAITING_FERRY:
        raise BackfillRefused(f"{label} 的摆渡数据还没确认到齐（摆渡链路中断或积压中），暂不下漏检结论，也不能补报；"
                              f"待数据到齐后如仍是漏检再补报")
    if state not in (STATE_MISSING, STATE_WINDOW_PASSED):
        raise BackfillRefused(f"{label} 当前是「{STATE_LABELS[state][0]}」，不需要也不能事后补报")
    if state == STATE_MISSING:
        freeze_one(connection, device, biz_date, shift_key)   # 先把「原来是漏检」留下来，再改记
    reason = (reason or "").strip()[:REASON_MAX_CHARS]
    if not reason:
        raise BackfillRefused("请选择补报事由")
    cursor = connection.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division,"
        " team) VALUES (?,?,?,?,?,?,?,?,?)",
        (device["id"], str(biz_date), shift_key, reason, actor, now_text(), EXCEPTION_SOURCE_BACKFILL,
         device["division"], device["team"] or ""))
    overturn_verdict(connection, device["id"], biz_date, shift_key, STATE_LABELS["exempt_backfilled"][0],
                     f"{actor} 事后补报：{reason}", actor)
    record_audit(connection, actor, "事后补报班次例外", f"{label}：{reason}")
    month = inspection_month_of(biz_date)
    count = backfill_count(connection, device["id"], month)
    notified = False
    if count >= BACKFILL_ALERT_THRESHOLD:
        notified = notify(
            connection, NOTICE_BACKFILL_OVER_LIMIT,
            f"{device['code']} {device['name'] or ''} 点检月 {month.label} 事后补报已达 {count} 次",
            f"单台设备一个点检月内事后补报达到 {BACKFILL_ALERT_THRESHOLD} 次，请设备管理部门复核是否把例外当成了逃检通道"
            f"（事业部：{device['division']}；最近一次：{label}，{reason}）",
            device_id=device["id"], division=device["division"],
            dedupe_key=f"backfill:{device['id']}:{month.file_label}")
    return cursor.lastrowid, count, notified


def backfill_count(connection, device_id, month):
    """某设备一个点检月内的事后补报次数（按班次归属日期落在点检月内计）。"""
    return connection.execute(
        "SELECT COUNT(*) AS n FROM shift_exceptions WHERE device_id=? AND source=? AND biz_date BETWEEN ? AND ?",
        (device_id, EXCEPTION_SOURCE_BACKFILL, str(month.first_day), str(month.last_day))).fetchone()["n"]


def backfill_statistics(connection, device_ids, month):
    """点检月内事后补报次数，按设备、按事业部/班组（固化归属）汇总，供例外页与报表展示（第 3 条③）。"""
    if not device_ids:
        return {}, {}
    marks = ",".join("?" * len(device_ids))
    by_device, by_group = {}, {}
    for row in connection.execute(
            f"SELECT device_id, division, team, COUNT(*) AS n FROM shift_exceptions WHERE source=? AND device_id IN ({marks}) "
            f"AND biz_date BETWEEN ? AND ? GROUP BY device_id, division, team",
            [EXCEPTION_SOURCE_BACKFILL] + list(device_ids) + [str(month.first_day), str(month.last_day)]):
        by_device[row["device_id"]] = by_device.get(row["device_id"], 0) + row["n"]
        key = (row["division"], row["team"] or "")
        by_group[key] = by_group.get(key, 0) + row["n"]
    return by_device, by_group
