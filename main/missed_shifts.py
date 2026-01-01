# -*- coding: utf-8 -*-
"""漏检结论的冻结与改记（主系统，内网）。

在双端架构里的位置：完成情况页面上的「漏检」是按数据实时算的（main/inspection_status.py）；本模块再把它落成
一条条「冻结的漏检结论」，原因有三：
  1. 判定时点（需求§7、工单 #4 第 5 条①）：窗口关闭只出未按时提醒，本班结束 + 迟交护栏（默认 2 小时）过后才冻结判定，
     冻结那一刻的结论与当时的所属事业部/班组被固化下来（第 8 条：统计按固化归属，不随调拨漂移）；
  2. 结论变更留痕（第 3 条②、第 4 条）：已判漏检的班次后来被「事后补报」改记免检、或因摆渡晚到的合格迟交改记逾期补填，
     原漏检结论不删除，改为 overturned 并写明改记成什么、何时、为什么，可查、不许无痕洗掉；
  3. 防凭空补录（第 2 条⑤）：已判漏检的班次只能走事后补报例外通道，不能在后台补一条点检记录「洗白」——
     本系统没有任何「后台新建点检记录」的入口，更正只能改已有记录（main/corrections.py）。

冻结由后台进程定时执行（main/worker.py）。摆渡宽限在原型阶段以数据导入完成为准：收件箱或导入待处理区里还有包时
先不冻结，等包导入完再判；工单 #8 起再加摆渡水位线：数据没确认到齐的班次是「待摆渡确认」，不冻结
（main/inspection_status.py）。链路中断恢复后，main/worker.py 用 first_day 往回看到断流开始那天补跑一次。
"""
from datetime import timedelta

from common.business_calendar import SHIFT_KEYS_IN_ORDER, days_between, shift_name, shift_times
from main.database import now_text, record_audit

# 每次冻结往回看几天：后台进程停机几天后重启也能补上；更早的班次不再补冻（页面实时判定不受影响）。
FREEZE_LOOKBACK_DAYS = 7
VERDICT_MISSING, VERDICT_OVERTURNED = "missing", "overturned"


def freeze_missed_shifts(connection, now, first_day=None):
    """把已过冻结时点、仍判漏检、还没有冻结记录的班次冻结下来。返回新冻结条数。调用方负责提交事务。

    first_day：往回看的起始日，默认 FREEZE_LOOKBACK_DAYS 天前；断流恢复后补判时传断流开始那天（取两者较早的）。
    """
    from main.inspection_status import STATE_MISSING, ShiftLedger  # 延迟导入：inspection_status 不依赖本模块
    devices = connection.execute("SELECT * FROM devices").fetchall()
    default_first = now.date() - timedelta(days=FREEZE_LOOKBACK_DAYS)
    first_day = min(first_day, default_first) if first_day else default_first
    ledger = ShiftLedger(connection, devices, first_day, now.date())
    frozen = 0
    for device in devices:
        for day in days_between(first_day, now.date()):
            for shift_key in SHIFT_KEYS_IN_ORDER:
                if now < shift_times(day, shift_key).missing_frozen_at or ledger.verdict(device["id"], day, shift_key):
                    continue
                if ledger.state(device, day, shift_key, now) != STATE_MISSING:
                    continue
                connection.execute(
                    "INSERT OR IGNORE INTO missed_shift_verdicts(device_id, biz_date, shift_key, division, team, frozen_at,"
                    " state) VALUES (?,?,?,?,?,?,?)",
                    (device["id"], str(day), shift_key, device["division"], device["team"] or "", now_text(),
                     VERDICT_MISSING))
                frozen += 1
    return frozen


def freeze_one(connection, device, biz_date, shift_key):
    """补冻一个班次（事后补报时用：冻结任务还没跑到，也要先把「原来是漏检」留下来再改记）。"""
    connection.execute(
        "INSERT OR IGNORE INTO missed_shift_verdicts(device_id, biz_date, shift_key, division, team, frozen_at, state)"
        " VALUES (?,?,?,?,?,?,?)", (device["id"], str(biz_date), shift_key, device["division"], device["team"] or "",
                                    now_text(), VERDICT_MISSING))


def overturn_verdict(connection, device_id, biz_date, shift_key, overturned_to, detail, actor):
    """已冻结的漏检结论改记（逾期补填 / 免检（事后补报））：结论行保留，写明改记成什么、何时、为什么，并写审计留痕。
    没有冻结记录（从未判过漏检）时什么都不做。返回是否改记。"""
    cursor = connection.execute(
        "UPDATE missed_shift_verdicts SET state=?, overturned_at=?, overturned_to=?, overturn_detail=? "
        "WHERE device_id=? AND biz_date=? AND shift_key=? AND state=?",
        (VERDICT_OVERTURNED, now_text(), overturned_to, detail, device_id, str(biz_date), shift_key, VERDICT_MISSING))
    if cursor.rowcount:
        record_audit(connection, actor, "漏检结论改记",
                     f"设备 {device_id} {biz_date} {shift_name(shift_key)}：漏检 → {overturned_to}（{detail}）")
    return cursor.rowcount > 0
