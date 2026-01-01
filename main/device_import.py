# -*- coding: utf-8 -*-
"""设备名单 Excel 导入的两步预检（主系统，内网；工单 #11 第 2 条）。

在双端架构里的位置：主系统维护设备主数据（需求「设备主数据单独维护」），导入改完后由视图层重发采集端配置包。

两步：
  ① 预检：上传后只解析、比对、不落库，逐行给出「新增 / 更新 / 无变化 / 错误」与具体改动，页面上汇总
     新增 X / 更新 Y / 错误 Z，错误行可下载错误表（Excel，带原因）；
  ② 确认提交：只提交非错误行，逐行各自成败（每行一个保存点：一行失败只回滚这一行），结果逐行可查——
     不许整批静默回滚、也不许静默成功。提交时按当时的库重新核一遍（预检到提交之间别人可能改过）。

已存在编号只增量更新【基础字段】：名称、类别、班组（表里有这一列且值不同才改）。
严禁覆盖：应检班次、绑定模板、设备状态、二维码令牌——这些列即使与现档不同也一律忽略，预检里逐行注明「已忽略」，
改它们请走设备详情页或批量设置（各有留痕与生效日口径，需求§8①、§9、工单 #10 第 1 条）。
事业部与现档不同按错误行处理：换事业部是调拨（工单 #4 第 8 条），要在设备详情页按调拨办理，不许借导入改。
编号的对位只看非报废设备（工单 #11 第 5 条）：该编号只剩报废档案时按新增处理，新建独立档案，旧档案不动。
"""
import io
import json

from openpyxl import Workbook

from common.business_calendar import factory_now
from main.database import now_text, record_audit
from main.device_registry import (create_or_update_device, current_shift_plan, device_status_on,
                                  find_active_device_by_code, find_template_id, retired_devices_with_code,
                                  shift_plan_names)

ACTION_ADD = "新增"
ACTION_UPDATE = "更新"
ACTION_UNCHANGED = "无变化"
ACTION_ERROR = "错误"

STATE_PREVIEWED = "previewed"
STATE_COMMITTED = "committed"
STATE_DISCARDED = "discarded"
STATE_NAMES = {STATE_PREVIEWED: "待确认提交", STATE_COMMITTED: "已提交", STATE_DISCARDED: "已放弃"}

# 已存在设备允许导入更新的基础字段：(字段, 中文名)。其余列（应检班次、绑定模板、状态）对已存在设备一律忽略。
BASIC_FIELDS = (("name", "设备名称"), ("category", "类别"), ("team", "班组"))


def _text(value):
    return value if value is not None else ""


def _check_row(connection, entry, allowed, seen_codes):
    """预检一行，返回逐行结果 dict（可 JSON 存储）。allowed(division) 判断账号能否操作该事业部。"""
    result = {"line": entry["line"], "code": entry["code"], "action": ACTION_ERROR, "changes": [], "ignored": [],
              "notes": [], "error": entry["error"], "device": entry["device"]}
    if result["error"]:
        return result
    device = entry["device"]
    if device["code"] in seen_codes:
        result["error"] = f"编号与第 {seen_codes[device['code']]} 行重复（同一张表里一个编号只能出现一次）"
        return result
    seen_codes[device["code"]] = entry["line"]
    if not allowed(device["division"]):
        result["error"] = f"属于{device['division']}，不在本账号范围"
        return result
    template_id = find_template_id(connection, device["template_name"])
    if device["template_name"] and template_id is None:
        result["error"] = f"绑定模板「{device['template_name']}」找不到或不唯一"
        return result
    existing = find_active_device_by_code(connection, device["code"])
    if existing is None:
        result["action"] = ACTION_ADD
        result["template_id"] = template_id
        if retired_devices_with_code(connection, device["code"]):
            result["notes"].append("该编号原属已报废设备：将新建独立档案（新 device_id），旧档案与历史记录不动、不继承")
        if template_id is None:
            result["notes"].append("未绑定模板：建档后采集端扫码会提示「未绑定模板」，请尽快在设备详情页绑定")
        return result
    if not allowed(existing["division"]):
        # 设备员不能借导入把别的事业部的同编号设备改到自己名下
        result["error"] = f"现属{existing['division']}，不在本账号范围"
        return result
    if device["division"] != existing["division"]:
        result["error"] = (f"事业部与现档不同（现属{existing['division']}，表里写{device['division']}）："
                           f"换事业部是调拨，请在设备详情页按调拨办理，本行不导入")
        return result
    result["device_id"] = existing["id"]
    for field, label in BASIC_FIELDS:
        if device[field] is not None and device[field] != _text(existing[field]):
            result["changes"].append({"field": field, "label": label, "old": _text(existing[field]),
                                      "new": device[field]})
    # 受保护字段：与现档不同也不改，逐项注明已忽略（第 2 条：严禁覆盖应检班次、绑定模板、设备状态与令牌）
    today = factory_now().date()
    if device["shift_plan"] and device["shift_plan"] != current_shift_plan(connection, existing["id"], today):
        result["ignored"].append(f"应检班次（表里「{shift_plan_names(device['shift_plan'])}」，现行「"
                                 f"{shift_plan_names(current_shift_plan(connection, existing['id'], today))}」）")
    if template_id is not None and template_id != existing["template_id"]:
        result["ignored"].append(f"绑定模板（表里「{device['template_name']}」）")
    if device["status"] and device["status"] != device_status_on(connection, existing["id"], today):
        result["ignored"].append(f"设备状态（表里「{device['status']}」，现为「{device_status_on(connection, existing['id'], today)}」）")
    result["action"] = ACTION_UPDATE if result["changes"] else ACTION_UNCHANGED
    return result


def precheck(connection, entries, allowed):
    """对解析出的逐行结果做预检（不落库），返回逐行结果列表。"""
    seen_codes = {}
    return [_check_row(connection, entry, allowed, seen_codes) for entry in entries]


def summarize(rows):
    """{动作: 行数}，四种动作都有键。"""
    counts = {ACTION_ADD: 0, ACTION_UPDATE: 0, ACTION_UNCHANGED: 0, ACTION_ERROR: 0}
    for row in rows:
        counts[row["action"]] += 1
    return counts


def save_preview(connection, filename, rows, actor):
    """把预检结果存成待确认批次，返回批次 id（调用方提交）。"""
    cursor = connection.execute(
        "INSERT INTO device_import_batches(filename, created_by, created_at, rows_json, state) VALUES (?,?,?,?,?)",
        (filename, actor, now_text(), json.dumps(rows, ensure_ascii=False), STATE_PREVIEWED))
    counts = summarize(rows)
    record_audit(connection, actor, "设备名单导入预检",
                 f"批次 {cursor.lastrowid}（{filename}）：新增 {counts[ACTION_ADD]}、更新 {counts[ACTION_UPDATE]}、"
                 f"无变化 {counts[ACTION_UNCHANGED]}、错误 {counts[ACTION_ERROR]}，尚未提交")
    return cursor.lastrowid


def load_batch(connection, batch_id):
    """(批次行, 预检逐行结果, 提交逐行结果或 None)；没有返回 (None, [], None)。"""
    batch = connection.execute("SELECT * FROM device_import_batches WHERE id=?", (batch_id,)).fetchone()
    if batch is None:
        return None, [], None
    results = json.loads(batch["results_json"]) if batch["results_json"] else None
    return batch, json.loads(batch["rows_json"]), results


def _apply_update(connection, existing, changes, actor):
    """只改基础字段（名称、类别、班组），逐字段留痕。"""
    for change in changes:
        if change["field"] == "team" and change["new"]:
            connection.execute("INSERT OR IGNORE INTO teams(name, division) VALUES (?,?)",
                               (change["new"], existing["division"]))
        # 字段名来自固定白名单 BASIC_FIELDS，不是用户输入
        connection.execute(f"UPDATE devices SET {change['field']}=? WHERE id=?", (change["new"], existing["id"]))
    record_audit(connection, actor, "设备名单导入更新",
                 f"{existing['code']}（device_id={existing['id']}）："
                 + "；".join(f"{c['label']} 「{c['old']}」→「{c['new']}」" for c in changes))


def commit_batch(connection, batch_id, actor, allowed, effective_date):
    """确认提交：按当时的库重新预检，非错误行逐行各自提交（保存点隔离），返回逐行结果列表。

    逐行结果：{"line", "code", "action", "ok", "detail"}；action 为提交时重新预检的动作。
    调用方负责最终提交事务并重发采集端配置包。批次已提交/已放弃时抛 ValueError。
    """
    batch, rows, _ = load_batch(connection, batch_id)
    if batch is None or batch["state"] != STATE_PREVIEWED:
        raise ValueError("这个导入批次已提交或已放弃，不能再提交")
    entries = [{"line": row["line"], "code": row["code"], "device": row["device"], "error": row["error"]} for row in rows]
    fresh = precheck(connection, entries, allowed)
    results = []
    for row in fresh:
        outcome = {"line": row["line"], "code": row["code"], "action": row["action"], "ok": False, "detail": ""}
        results.append(outcome)
        if row["action"] == ACTION_ERROR:
            outcome["detail"] = f"未导入：{row['error']}"
            continue
        if row["action"] == ACTION_UNCHANGED:
            outcome["ok"], outcome["detail"] = True, "无变化，未改动" + _ignored_text(row)
            continue
        connection.execute("SAVEPOINT import_row")
        try:
            if row["action"] == ACTION_ADD:
                device = dict(row["device"], template_id=row.get("template_id"))
                device_id, _ = create_or_update_device(connection, device, actor, effective_date)
                outcome["detail"] = f"已新增（device_id={device_id}）" + ("；" + "；".join(row["notes"]) if row["notes"] else "")
            else:
                existing = connection.execute("SELECT * FROM devices WHERE id=?", (row["device_id"],)).fetchone()
                _apply_update(connection, existing, row["changes"], actor)
                outcome["detail"] = ("已更新：" + "；".join(f"{c['label']} 「{c['old']}」→「{c['new']}」"
                                                          for c in row["changes"]) + _ignored_text(row))
            connection.execute("RELEASE SAVEPOINT import_row")
            outcome["ok"] = True
        except Exception as error:   # 一行出错只回滚这一行，记下原因，其余照常（第 2 条：不许整批静默回滚）
            connection.execute("ROLLBACK TO SAVEPOINT import_row")
            connection.execute("RELEASE SAVEPOINT import_row")
            outcome["detail"] = f"提交失败（本行未改动）：{error}"
    connection.execute("UPDATE device_import_batches SET state=?, committed_by=?, committed_at=?, results_json=? WHERE id=?",
                       (STATE_COMMITTED, actor, now_text(), json.dumps(results, ensure_ascii=False), batch_id))
    succeeded = sum(1 for outcome in results if outcome["ok"])
    record_audit(connection, actor, "设备名单导入提交",
                 f"批次 {batch_id}（{batch['filename']}）：共 {len(results)} 行，成功 {succeeded} 行、"
                 f"未导入/失败 {len(results) - succeeded} 行（逐行结果见导入批次页）")
    return results


def _ignored_text(row):
    return ("；已忽略（不覆盖）：" + "、".join(row["ignored"])) if row["ignored"] else ""


def discard_batch(connection, batch_id, actor):
    batch = connection.execute("SELECT * FROM device_import_batches WHERE id=?", (batch_id,)).fetchone()
    if batch is None or batch["state"] != STATE_PREVIEWED:
        raise ValueError("这个导入批次已提交或已放弃")
    connection.execute("UPDATE device_import_batches SET state=? WHERE id=?", (STATE_DISCARDED, batch_id))
    record_audit(connection, actor, "设备名单导入放弃", f"批次 {batch_id}（{batch['filename']}）预检后放弃，未做任何改动")


def error_workbook(rows):
    """错误行下载表（Excel）：原行号、设备编号、错误原因，便于改好后重新导入。返回 (字节, 错误行数)。"""
    workbook = Workbook()
    sheet = workbook.active
    sheet.title = "错误行"
    sheet.append(["Excel 行号", "设备编号", "错误原因"])
    errors = [row for row in rows if row["action"] == ACTION_ERROR]
    for row in errors:
        sheet.append([row["line"], row["code"], row["error"]])
    sheet.column_dimensions["C"].width = 80
    buffer = io.BytesIO()
    workbook.save(buffer)
    return buffer.getvalue(), len(errors)
