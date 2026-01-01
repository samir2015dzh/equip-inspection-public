# -*- coding: utf-8 -*-
"""铭牌损毁临时豁免期（主系统，内网；工单 #11 第 6 条，关联需求§2 到场校验）。

在双端架构里的位置：照片处理任务（main/ferry_import.py 的铭牌照事后校验）在跑铭牌编号 OCR 时查这里：
设备处在豁免期内、OCR 读不清编号时，降级为记录上的提示，不标红；其他校验（指纹查重、EXIF 时间、
读出的是别的设备编号=错拍他机）照旧。豁免由设备员（本事业部）或设备部门在设备详情页设定。

口径：
  - 单台设备设定，必须写原因；期限 1–7 天（上限 PLATE_WAIVER_MAX_DAYS），自设定时刻起算；
  - 到期自动恢复：判断「是否在豁免期」只看起止时刻，到点即失效，不依赖任何后台动作；后台进程另外定时把
    到期的豁免补记一笔「到期自动恢复」留痕（expire_due_waivers），设备详情页随时可见；
  - 可提前撤销（写说明、留痕）；同一台设备同一时刻只许有一个生效中的豁免。
  - 判断用记录的服务器收到时间（需求§2：服务器时间为权威），不用照片处理任务跑的时刻——积压晚处理不影响结论。
"""
from datetime import datetime, timedelta

from common.business_calendar import factory_now, to_factory_time
from main.database import now_text, record_audit

PLATE_WAIVER_MAX_DAYS = 7          # 工单 #11 第 6 条：豁免上限 7 天（铭牌补做/重新张贴一般一周内能办完）
WAIVER_REASON_MAX_CHARS = 200      # 原因与其他留痕说明同一上限
END_EXPIRED = "到期自动恢复"
END_REVOKED = "提前撤销"
SYSTEM_ACTOR = "系统"


def _moment(text):
    return to_factory_time(datetime.fromisoformat(text))


def waivers_of(connection, device_id):
    """某设备的全部豁免（新的在前，设备详情页展示）。"""
    return connection.execute("SELECT * FROM plate_waivers WHERE device_id=? ORDER BY id DESC", (device_id,)).fetchall()


def active_waiver(connection, device_id, moment):
    """moment 时刻生效中的豁免（起 ≤ moment < 止，且没在 moment 之前被提前撤销），没有返回 None。"""
    for waiver in waivers_of(connection, device_id):
        if not (_moment(waiver["starts_at"]) <= moment < _moment(waiver["ends_at"])):
            continue
        if waiver["end_kind"] == END_REVOKED and _moment(waiver["ended_at"]) <= moment:
            continue
        return waiver
    return None


def set_waiver(connection, device, days, reason, actor, now=None):
    """设定铭牌损毁豁免期，返回豁免行 id。不合要求抛 ValueError（提示给页面当场显示）。调用方提交。"""
    now = now or factory_now()
    reason = (reason or "").strip()[:WAIVER_REASON_MAX_CHARS]
    if device["retired_at"]:
        raise ValueError("设备已停用（报废），不需要设铭牌豁免")
    if not isinstance(days, int) or not 1 <= days <= PLATE_WAIVER_MAX_DAYS:
        raise ValueError(f"豁免天数只能是 1–{PLATE_WAIVER_MAX_DAYS} 天")
    if not reason:
        raise ValueError("请写明铭牌损毁情况（如「铭牌被油污覆盖、字迹不清，已报补做」）")
    if active_waiver(connection, device["id"], now) is not None:
        raise ValueError("这台设备已有生效中的铭牌豁免；要改期限请先撤销再重设")
    starts_at = now.replace(microsecond=0)
    ends_at = starts_at + timedelta(days=days)
    cursor = connection.execute(
        "INSERT INTO plate_waivers(device_id, starts_at, ends_at, reason, set_by, set_at) VALUES (?,?,?,?,?,?)",
        (device["id"], starts_at.isoformat(), ends_at.isoformat(), reason, actor, now_text()))
    record_audit(connection, actor, "设铭牌损毁豁免期",
                 f"{device['code']}（device_id={device['id']}）{starts_at:%m-%d %H:%M} 起 {days} 天，至 {ends_at:%m-%d %H:%M}"
                 f"：{reason}；期间铭牌编号读不清只提示不标红，其他校验照旧")
    return cursor.lastrowid


def revoke_waiver(connection, device, waiver_id, actor, note, now=None):
    """提前撤销生效中的豁免（写说明、留痕）。调用方提交。"""
    now = now or factory_now()
    note = (note or "").strip()[:WAIVER_REASON_MAX_CHARS]
    waiver = connection.execute("SELECT * FROM plate_waivers WHERE id=? AND device_id=?", (waiver_id, device["id"])).fetchone()
    if waiver is None or waiver["ended_at"] or _moment(waiver["ends_at"]) <= now:
        raise ValueError("这条豁免已结束，不需要撤销")
    if not note:
        raise ValueError("请写明撤销原因（如「铭牌已补做」）")
    connection.execute("UPDATE plate_waivers SET ended_at=?, end_kind=?, ended_by=?, end_note=? WHERE id=?",
                       (now.replace(microsecond=0).isoformat(), END_REVOKED, actor, note, waiver_id))
    record_audit(connection, actor, "撤销铭牌损毁豁免期", f"{device['code']}（device_id={device['id']}）：{note}")


def expire_due_waivers(connection, now=None):
    """把已到期、还没登记结束的豁免补记「到期自动恢复」留痕，返回条数（后台进程定时调用）。调用方提交。

    豁免是否生效只看起止时刻（见模块说明），这里只补留痕，晚补几分钟不影响任何判定。
    """
    now = now or factory_now()
    count = 0
    for waiver in connection.execute("SELECT w.*, d.code FROM plate_waivers w JOIN devices d ON d.id=w.device_id "
                                     "WHERE w.ended_at IS NULL").fetchall():
        if _moment(waiver["ends_at"]) > now:
            continue
        connection.execute("UPDATE plate_waivers SET ended_at=?, end_kind=?, ended_by=? WHERE id=? AND ended_at IS NULL",
                           (waiver["ends_at"], END_EXPIRED, SYSTEM_ACTOR, waiver["id"]))
        record_audit(connection, SYSTEM_ACTOR, "铭牌损毁豁免期到期",
                     f"{waiver['code']}（device_id={waiver['device_id']}）的豁免于 {waiver['ends_at'][:16].replace('T', ' ')}"
                     f" 到期，已自动恢复：铭牌编号读不清重新按标红处理")
        count += 1
    return count
