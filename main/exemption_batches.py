# -*- coding: utf-8 -*-
"""批量免检申报与提前终止（主系统，内网；工单 #11 第 4 条，落实需求§8②、§10「全厂性停工走例外批量申报」）。

在双端架构里的位置：班次例外（shift_exceptions）的批量入口。应检判定（main/inspection_status.py）按「设备 × 班次」
读例外；批量申报只是一次生成很多条，判定口径不变。由「班次例外」页（main/views_review.py）调用。

口径：
  - 范围：全厂（当前账号范围内全部在用设备）/ 事业部 / 班组 / 多选设备；时段：起止班次（含两端，按班次时刻先后连续）；
    应对春节等全厂停工。只能申报尚未结束的班次——已结束的走「事后补报」（工单 #4 第 3 条，单独标注、分开计数）。
  - 一次最多 MAX_BATCH_DAYS 天；该设备该班次已有有效例外的不重复生成（计入「已有例外跳过」）。
  - 生成的每条例外都记批次号，来源仍是「后台申报」（统计口径同逐条后台申报）。
  - 提前终止（产线提前复工）：按整批或按批次内某台设备，自选定的班次（含）起不再免检。被终止的例外不删除，
    标撤销（revoked_*）留档，应检判定不再采用；已结束的班次不能终止（已出结论的不追溯改写，需求§9 原则）。
  - 申报与终止全程留痕：exemption_batches / exemption_terminations（只追加）+ 操作留痕。
"""
from datetime import date, timedelta

from common.business_calendar import neighbor_shift, shift_name, shift_times
from main.database import now_text, record_audit
from main.inspection_status import EXCEPTION_SOURCE_BACKEND

# 一次批量申报最多覆盖的天数：春节停工一般 1–3 周；与逐条后台申报同一上限，防手滑一次免检一整年
MAX_BATCH_DAYS = 31

SCOPE_ALL, SCOPE_DIVISION, SCOPE_TEAM, SCOPE_DEVICES = "all", "division", "team", "devices"
SCOPE_NAMES = {SCOPE_ALL: "全厂（账号范围内全部在用设备）", SCOPE_DIVISION: "事业部", SCOPE_TEAM: "班组",
               SCOPE_DEVICES: "多选设备"}


class BatchRefused(Exception):
    """申报/终止不合要求；消息给页面当场显示。"""


def shift_label_text(day, shift_key):
    return f"{day} {shift_name(shift_key)}"


def shifts_between(first, last):
    """起止班次（含两端）之间按时刻先后的全部班次 [(日期, 班次)]。first/last 为 (日期, 班次)。"""
    start = shift_times(*first).starts_at
    end = shift_times(*last).starts_at
    if end < start:
        raise BatchRefused("止班次早于起班次")
    if end - start > timedelta(days=MAX_BATCH_DAYS):
        raise BatchRefused(f"一次最多申报 {MAX_BATCH_DAYS} 天")
    shifts, current = [], first
    while shift_times(*current).starts_at <= end:
        shifts.append(current)
        current = neighbor_shift(current[0], current[1], +1)
    return shifts


def create_batch(connection, devices, scope_kind, scope_text, first, last, reason, actor, now):
    """生成一批免检。返回 (批次 id, 生成条数, 已有例外跳过条数)。调用方提交。"""
    devices = [device for device in devices if not device["retired_at"]]
    if not devices:
        raise BatchRefused("所选范围内没有在用设备")
    if not (reason or "").strip():
        raise BatchRefused("请写明免检原因")
    shifts = shifts_between(first, last)
    ended = [shift for shift in shifts if shift_times(*shift).ends_at <= now]
    if ended:
        raise BatchRefused(f"所选时段含已结束的班次（如 {shift_label_text(*ended[0])}）：已结束的班次请用「事后补报」，"
                           f"补报会单独标注、分开计数")
    moment = now_text()
    cursor = connection.execute(
        "INSERT INTO exemption_batches(scope_kind, scope_text, first_date, first_shift, last_date, last_shift, reason,"
        " device_count, shift_count, created_by, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
        (scope_kind, scope_text, str(first[0]), first[1], str(last[0]), last[1], reason, len(devices), 0, actor, moment))
    batch_id = cursor.lastrowid
    created = skipped = 0
    for device in devices:
        for day, key in shifts:
            if connection.execute("SELECT 1 FROM shift_exceptions WHERE device_id=? AND biz_date=? AND shift_key=? "
                                  "AND revoked_at IS NULL", (device["id"], str(day), key)).fetchone():
                skipped += 1
                continue
            connection.execute(
                "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source,"
                " division, team, batch_id) VALUES (?,?,?,?,?,?,?,?,?,?)",
                (device["id"], str(day), key, reason, actor, moment, EXCEPTION_SOURCE_BACKEND, device["division"],
                 device["team"] or "", batch_id))
            created += 1
    connection.execute("UPDATE exemption_batches SET shift_count=? WHERE id=?", (created, batch_id))
    record_audit(connection, actor, "批量免检申报",
                 f"批次 {batch_id}：{scope_text}，{len(devices)} 台 × {shift_label_text(*first)} ~ {shift_label_text(*last)}"
                 f"（{len(shifts)} 个班次），生成 {created} 条免检、已有例外跳过 {skipped} 条：{reason}")
    return batch_id, created, skipped


def terminate(connection, batch_id, device_id, from_shift, note, actor, now):
    """提前终止：自 from_shift（含）起撤销该批次（或其中一台设备）的免检。返回撤销条数。调用方提交。"""
    batch = connection.execute("SELECT * FROM exemption_batches WHERE id=?", (batch_id,)).fetchone()
    if batch is None:
        raise BatchRefused("批次不存在")
    if not (note or "").strip():
        raise BatchRefused("请写明提前终止的原因（如「产线提前复工」）")
    if shift_times(*from_shift).ends_at <= now:
        raise BatchRefused(f"{shift_label_text(*from_shift)} 已结束，已出结论的班次不追溯改写；请从尚未结束的班次起终止")
    from_start = shift_times(*from_shift).starts_at
    sql, args = "SELECT * FROM shift_exceptions WHERE batch_id=? AND revoked_at IS NULL", [batch_id]
    if device_id is not None:
        sql, args = sql + " AND device_id=?", args + [device_id]
    targets = [row for row in connection.execute(sql, args).fetchall()
               if shift_times(date.fromisoformat(row["biz_date"]), row["shift_key"]).starts_at >= from_start]
    if not targets:
        raise BatchRefused("自所选班次起没有可终止的免检（可能已终止过，或时段已过）")
    moment = now_text()
    for row in targets:
        connection.execute("UPDATE shift_exceptions SET revoked_at=?, revoked_by=?, revoke_note=? WHERE id=?",
                           (moment, actor, f"批量免检提前终止：{note}", row["id"]))
    connection.execute(
        "INSERT INTO exemption_terminations(batch_id, device_id, from_date, from_shift, revoked_count, note,"
        " terminated_by, terminated_at) VALUES (?,?,?,?,?,?,?,?)",
        (batch_id, device_id, str(from_shift[0]), from_shift[1], len(targets), note, actor, moment))
    who = "整批" if device_id is None else f"设备 device_id={device_id}"
    record_audit(connection, actor, "批量免检提前终止",
                 f"批次 {batch_id}（{who}）自 {shift_label_text(*from_shift)} 起恢复应检，撤销 {len(targets)} 条免检：{note}")
    return len(targets)


def batch_overview(connection, device_ids):
    """当前账号可见设备涉及的批次（新的在前），带每批的有效/已撤销条数与终止记录。"""
    if not device_ids:
        return []
    marks = ",".join("?" * len(device_ids))
    batches = connection.execute(
        f"SELECT DISTINCT b.* FROM exemption_batches b JOIN shift_exceptions e ON e.batch_id=b.id "
        f"WHERE e.device_id IN ({marks}) ORDER BY b.id DESC LIMIT 50", list(device_ids)).fetchall()
    overview = []
    for batch in batches:
        counts = connection.execute(
            f"SELECT SUM(revoked_at IS NULL) AS active, SUM(revoked_at IS NOT NULL) AS revoked FROM shift_exceptions "
            f"WHERE batch_id=? AND device_id IN ({marks})", [batch["id"]] + list(device_ids)).fetchone()
        devices = connection.execute(
            f"SELECT DISTINCT d.id, d.code, d.name FROM shift_exceptions e JOIN devices d ON d.id=e.device_id "
            f"WHERE e.batch_id=? AND e.device_id IN ({marks}) ORDER BY d.code", [batch["id"]] + list(device_ids)).fetchall()
        terminations = connection.execute(
            "SELECT t.*, d.code FROM exemption_terminations t LEFT JOIN devices d ON d.id=t.device_id "
            "WHERE t.batch_id=? ORDER BY t.id", (batch["id"],)).fetchall()
        overview.append({"batch": batch, "active": counts["active"] or 0, "revoked": counts["revoked"] or 0,
                         "devices": devices, "terminations": terminations})
    return overview
