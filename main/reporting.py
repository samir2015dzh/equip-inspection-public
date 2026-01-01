# -*- coding: utf-8 -*-
"""点检月矩阵、异常事件清单、点检月汇总包（主系统，内网）。

在双端架构里的位置：把导入后的逐班记录「拼回」纸表的月度矩阵版式（需求§1：行=点检项、列=日期，
月=点检月 21 日–20 日），并生成替代人工收表汇总的点检月汇总包（需求§7、§10）。
页面查看、Excel 导出、21 日自动汇总包、对外只读 API（工单 #5）都调用这里的同一套函数，保证几处内容一致。

工单 #4：
  - 汇总包在下一点检月 21 日 06:00（可配）生成即封账（第 5 条②）；封账后不静默改写：期后到达的数据、期后修订单
    都记「期后调整说明」，后台据此出修订版 v2、v3…（另存新文件，旧版保留），修订版里附「期后调整说明」页（第 5 条③）；
  - 月统计单列提前填写、免检（事后补报）与事后补报次数（按设备、按事业部/班组），与当班申报分开（第 3 条①③）；
  - 异常清单按开事件时固化的归属列事业部，不计误报作废与重算撤销的事件，另列「期间免检班次数」（第 6 条①②）。

工单 #10（模板版本化与月度矩阵版式）：
  - 矩阵的行 = 点检月内涉及过的点检项并集（各班次当时生效的模板版本 ∪ 记录固化的版本 ∪ 记录里实际出现的项）；
    某班次生效的版本里没有某项，该格灰显「当时无此项」；格内结论一律读记录固化的判定结果，不按现行模板重算；
  - 三班的呈现版式做成可切换的结构（MATRIX_LAYOUTS），定版前默认「每天 3 子列（早/中/晚）」。

工单 #15（#13 普查第一风险修复）：汇总包生成先生成工作簿并存盘、后写库，主库写锁只在最后几条写语句上占毫秒级，
不再随设备数增长（详见 generate_monthly_package 的说明）。
"""
import os
from datetime import datetime, timedelta

from openpyxl import Workbook
from openpyxl.styles import Alignment, Font, PatternFill

from common.business_calendar import (FACTORY_TIMEZONE, SHIFT_KEYS_IN_ORDER, InspectionMonth, days_between,
                                      factory_now, inspection_month_of, month_sealed_at, natural_week_of,
                                      previous_inspection_month, shift_name, shift_times, to_factory_time)
from common.ferry_package import list_ready_packages
from main.database import PATHS, now_text, record_audit
from main.inspection_status import (DONE_STATES, STATE_EXEMPT_BACKFILLED, STATE_EXEMPT_DECLARED,
                                    STATE_EXEMPT_DEVICE_STATUS, STATE_LABELS, STATE_MISSING, STATE_NOT_REQUIRED,
                                    ShiftLedger, tally_period)
from main.template_versions import SOURCE_BACKFILL, TemplateTimeline


def format_duration(span: timedelta):
    """把时长写成「X天Y小时」或「Y小时Z分」。"""
    total_minutes = int(span.total_seconds() // 60)
    days, remainder = divmod(total_minutes, 24 * 60)
    hours, minutes = divmod(remainder, 60)
    return f"{days}天{hours}小时" if days else f"{hours}小时{minutes}分"


# ---------------------------------------------------------------- 日报 / 周报 / 月报（需求§7、§10）
# 「报表」页面（main/views_monitoring.py）与对外只读 API（main/api_v1.py，工单 #5 第 1 条）都只调这两个函数，
# API 不另写统计口径：期间怎么切、按时率怎么算、哪些设备算「有问题」，全在这里一处定义。

REPORT_MODES = ("day", "week", "month")


def report_period(mode, anchor):
    """报表期间：(首日, 末日, 标题)。
    日报 = 当天；周报 = 自然周（周一至周日，周日收口）；月报 = 点检月（上月 21 日–本月 20 日）（需求§10）。"""
    if mode == "day":
        return anchor, anchor, f"日报（{anchor}）"
    if mode == "week":
        monday, sunday = natural_week_of(anchor)
        return monday, sunday, f"周报（自然周 {monday} ~ {sunday}，周日收口）"
    month = inspection_month_of(anchor)
    return month.first_day, month.last_day, f"月报（点检月 {month.label}）"


def build_period_report(connection, devices, first_day, last_day, now, visible_from=None):
    """一段期间的完成情况汇总：按事业部、按班组、合计，以及期内有逾期/漏检/事后补报的设备（需求§7、§10）。

    devices 由调用方按账号（或 API 令牌）的事业部范围选好；visible_from 见 inspection_status.tally_period。
    返回 dict：overall（合计）、by_division / by_team（按键排序的 [(键, 计数)]）、by_device（{设备 id: 计数}）、
    problem_devices（[(设备行, 计数)]，没有问题的设备不列；事后补报单列，工单 #4 第 3 条③）。
    """
    by_device, by_division, by_team, overall = tally_period(connection, devices, first_day, last_day, now,
                                                            visible_from)
    problem_devices = [(device, by_device[device["id"]]) for device in devices
                       if by_device[device["id"]].late or by_device[device["id"]].missing
                       or by_device[device["id"]].exempt_backfilled]
    return {"overall": overall, "by_division": sorted(by_division.items()), "by_team": sorted(by_team.items()),
            "by_device": by_device, "problem_devices": problem_devices}


# ---------------------------------------------------------------- 点检月矩阵

# 三班在矩阵里的呈现版式（需求§1：每天 3 子列 / 按班次分表 / 单格拼接，待真实模板确认时与项目方定版，工单 #10 第 3 条）。
# 定版前默认「每天 3 子列（早/中/晚）」。三种版式共用同一份逐班数据（build_device_matrix 的 rows[*].shifts），
# 只是排列不同（matrix_tables），定版后改默认值或增删版式只动这里，不动取数与判定。
# 环境变量 MATRIX_SHIFT_LAYOUT 可改默认版式；矩阵页还可临时切换（?layout=），便于给项目方对比三种样子。
LAYOUT_SUB_COLUMNS = "sub_columns"   # 每天 3 子列
LAYOUT_PER_SHIFT = "per_shift"       # 按班次分表：每个班次一张表（导出时一个班次一个工作表）
LAYOUT_JOINED = "joined_cell"        # 单格拼接：一天一格，格内按班次顺序用「/」隔开（工单 #10 之前的版式）
MATRIX_LAYOUTS = {LAYOUT_SUB_COLUMNS: "每天 3 子列（早/中/晚）", LAYOUT_PER_SHIFT: "按班次分表",
                  LAYOUT_JOINED: "单格拼接"}
DEFAULT_MATRIX_LAYOUT = os.environ.get("MATRIX_SHIFT_LAYOUT", LAYOUT_SUB_COLUMNS)
if DEFAULT_MATRIX_LAYOUT not in MATRIX_LAYOUTS:
    DEFAULT_MATRIX_LAYOUT = LAYOUT_SUB_COLUMNS
# 子列与分表的班次顺序：按纸表习惯写「早/中/晚」（工单 #10 第 3 条原文）。注意晚班 00:00 起、归当日（需求§6），
# 时间上是当天最早的一班；若项目方定版时要按时间顺序排，把这里改成 ("night", "early", "mid")。
SUB_COLUMN_SHIFT_ORDER = ("early", "mid", "night")

# 矩阵格子里的记号。一个「子格」= 某点检项某天某班次。
MARK_NORMAL = "✓"
MARK_ABNORMAL = "✗"
MARK_EXEMPT_DECLARED = "免"     # 班次例外申报（需求§8②）
MARK_EXEMPT_BACKFILLED = "补"   # 事后补报的例外（工单 #4 第 3 条：与当班申报分开）
MARK_BEFORE_TRANSFER = "调"     # 调拨进本事业部之前的班次：默认不可见（工单 #4 第 8 条）
MARK_EXEMPT_STATUS = "停"       # 闲置/封存/停运期间（需求§8①）
MARK_MISSING = "漏"             # 本班结束未填（需求§6）
MARK_NOT_REQUIRED = "—"        # 当天应检班次不含本班（需求§9）
MARK_NOT_YET = "·"              # 尚未到期（班次未结束且未填）
MARK_MODIFIED = "*"             # 本班有多个版本（被修改过），点开看修改历史（需求§5）
MARK_NOT_IN_TEMPLATE = "无"     # 灰底：当时无此项——那一班生效的模板版本里没有这一项（工单 #10 第 3 条）
NOT_IN_TEMPLATE_TEXT = "当时无此项"
MATRIX_LEGEND = (f"{MARK_NORMAL} 正常　{MARK_ABNORMAL} 异常　{MARK_EXEMPT_DECLARED} 例外申报免检　"
                 f"{MARK_EXEMPT_BACKFILLED} 事后补报免检　{MARK_BEFORE_TRANSFER} 调拨前（未授权查看）　"
                 f"{MARK_EXEMPT_STATUS} 设备闲置/封存/停运　{MARK_MISSING} 漏检　{MARK_NOT_REQUIRED} 本班不检　"
                 f"{MARK_NOT_YET} 未到期　{MARK_MODIFIED} 被修改过（有多个版本）　"
                 f"灰底{MARK_NOT_IN_TEMPLATE} {NOT_IN_TEMPLATE_TEXT}（那一班生效的模板版本里没有这一项）")

# 子格样式：红=异常或漏检，黄=被修改过，灰=当时无此项
STYLE_RED, STYLE_YELLOW, STYLE_GREY = "red", "yellow", "grey"

_STATE_MARKS = {STATE_EXEMPT_DECLARED: MARK_EXEMPT_DECLARED, STATE_EXEMPT_BACKFILLED: MARK_EXEMPT_BACKFILLED,
                STATE_EXEMPT_DEVICE_STATUS: MARK_EXEMPT_STATUS, STATE_MISSING: MARK_MISSING,
                STATE_NOT_REQUIRED: MARK_NOT_REQUIRED}


def build_device_matrix(connection, device, month: InspectionMonth, now, visible_from=None):
    """生成一台设备一个点检月的矩阵数据（与版式无关）。visible_from：早于这一天的格子显示「调拨前」（工单 #4 第 8 条）。

    返回 dict：
      days、rows（每个点检项一行：item_id、item_name、shifts={(第几天, 班次): 子格}、cells=单格拼接版式的逐日格）、
      shift_keys/shift_names（单格拼接版式里格内的班次顺序：本月排过计划或实际有提交的班次）、
      modified_shift_count（本月被修改过的班次数）、versions_note（本月涉及的模板版本说明）。
    子格 = {"text", "style"（red/yellow/grey/空）, "submission_id"（可点开的记录）, "title"（悬停说明）}。
    行取点检月内涉及过的点检项并集（工单 #10 第 3 条）；每格结论读记录固化的判定结果（第 2 条，不按现行模板重算）。
    """
    ledger = ShiftLedger(connection, [device], month.first_day, month.last_day)
    timeline = TemplateTimeline(connection, device)
    days = list(days_between(month.first_day, month.last_day))
    slots = [(day, key) for day in days for key in SHIFT_KEYS_IN_ORDER]
    records = {slot: record for slot in slots
               if (record := ledger.record(device["id"], *slot)) and record.current_submission_id}

    # 记录的逐项结论（固化值）与记录固化的模板版本
    item_results, record_items, record_names, frozen = {}, {}, {}, {}
    current_ids = [record.current_submission_id for record in records.values()]
    if current_ids:
        marks = ",".join("?" * len(current_ids))
        for row in connection.execute(f"SELECT submission_id, item_id, item_name, status FROM submission_items "
                                      f"WHERE submission_id IN ({marks}) AND item_id IS NOT NULL", current_ids):
            item_results[(row["submission_id"], row["item_id"])] = row["status"]
            record_items.setdefault(row["submission_id"], set()).add(row["item_id"])
            record_names[row["item_id"]] = row["item_name"]
        for row in connection.execute(f"SELECT id, template_id, template_version FROM submissions WHERE id IN ({marks})",
                                      current_ids):
            frozen[row["id"]] = (row["template_id"], row["template_version"])

    # 每个班次「当时有哪些项」：有记录的按记录固化的版本（外加记录里实际出现的项），没记录的按上班时刻生效的版本
    effective, definitions, versions_used = {}, {}, set()
    for slot in slots:
        record = records.get(slot)
        version = frozen.get(record.current_submission_id) if record else None
        if not version or version[1] is None:
            version = timeline.version_at(shift_times(*slot).starts_at)
        items = timeline.items_of(*version)
        if version[1] is not None:
            versions_used.add(version)
        effective[slot] = set(items) | (record_items.get(record.current_submission_id, set()) if record else set())
        definitions.update(items)   # 按时间先后覆盖：同一项取本月最后一次出现时的名称与排序
    all_ids = set().union(*effective.values()) if effective else set()
    ordered = sorted(all_ids, key=lambda item_id: (definitions.get(item_id, {}).get("seq") or 10 ** 6, item_id))

    # 单格拼接版式里格内显示的班次 = 本月排过计划的班次 ∪ 本月实际有提交的班次（非应检班次填过的内容也要进归档）
    planned = set()
    for day in days:
        planned.update(key for key in ledger.shift_plan_on(device["id"], day).split(",") if key)
    planned.update(key for key in SHIFT_KEYS_IN_ORDER if ledger.has_any_record(device["id"], key))
    shift_keys = [key for key in SHIFT_KEYS_IN_ORDER if key in planned] or list(SHIFT_KEYS_IN_ORDER)

    states = {slot: ledger.state(device, slot[0], slot[1], now) for slot in slots}
    rows = []
    for item_id in ordered:
        shifts = {}
        for day_index, day in enumerate(days):
            for key in SHIFT_KEYS_IN_ORDER:
                shifts[(day_index, key)] = _subcell(item_id, day, visible_from, effective[(day, key)],
                                                    states[(day, key)], records.get((day, key)), item_results)
        cells = [_joined_cell([shifts[(day_index, key)] for key in shift_keys]) for day_index in range(len(days))]
        name = definitions.get(item_id, {}).get("name") or record_names.get(item_id) or f"点检项 {item_id}"
        rows.append({"item_id": item_id, "item_name": name, "shifts": shifts, "cells": cells})
    modified_shift_count = sum(1 for record in records.values() if record.version_count > 1)
    return {"device": device, "month": month, "days": days, "shift_keys": shift_keys,
            "shift_names": "/".join(shift_name(key) for key in shift_keys), "rows": rows,
            "modified_shift_count": modified_shift_count, "versions_note": _versions_note(connection, versions_used)}


def _subcell(item_id, day, visible_from, effective_ids, state, record, item_results):
    """一个子格（某项某天某班）的记号与样式。"""
    if visible_from and day < visible_from:
        return {"text": MARK_BEFORE_TRANSFER, "style": "", "submission_id": None, "title": "调拨前（未授权查看）"}
    if item_id not in effective_ids:
        return {"text": MARK_NOT_IN_TEMPLATE, "style": STYLE_GREY, "submission_id": None, "title": NOT_IN_TEMPLATE_TEXT}
    if state in DONE_STATES and record and record.current_submission_id:
        status = item_results.get((record.current_submission_id, item_id))
        text = MARK_ABNORMAL if status == "abnormal" else (MARK_NORMAL if status else "?")
        style = STYLE_RED if status == "abnormal" else ""
        modified = record.version_count > 1
        if modified:
            text += MARK_MODIFIED
            style = style or STYLE_YELLOW
        return {"text": text, "style": style, "submission_id": record.current_submission_id,
                "title": "被修改过，点开看修改历史" if modified else ""}
    text = _STATE_MARKS.get(state, MARK_NOT_YET)
    return {"text": text, "style": STYLE_RED if text == MARK_MISSING else "", "submission_id": None, "title": ""}


def _joined_cell(subcells):
    """单格拼接：一天一格，格内按班次顺序用「/」隔开；任一班异常/漏检整格标红，否则有修改标黄，全是「当时无此项」标灰。"""
    styles = {cell["style"] for cell in subcells}
    style = (STYLE_RED if STYLE_RED in styles else STYLE_YELLOW if STYLE_YELLOW in styles
             else STYLE_GREY if styles == {STYLE_GREY} else "")
    return {"text": "/".join(cell["text"] for cell in subcells), "style": style,
            "submission_id": next((cell["submission_id"] for cell in subcells if cell["submission_id"]), None),
            "title": NOT_IN_TEMPLATE_TEXT if style == STYLE_GREY else ""}


def _versions_note(connection, versions_used):
    """「本月涉及模板版本：某模板 v1（版本化之前已在用）；某模板 v2（自 12-05 10:00 生效）」。"""
    if not versions_used:
        return "本月没有可用的模板版本（设备未绑定模板）"
    parts = []
    for template_id, version_no in sorted(versions_used):
        row = connection.execute("SELECT t.name, v.effective_at, v.source FROM template_versions v JOIN templates t "
                                 "ON t.id=v.template_id WHERE v.template_id=? AND v.version_no=?",
                                 (template_id, version_no)).fetchone()
        if row is None:
            continue
        since = "版本化之前已在用" if row["source"] == SOURCE_BACKFILL \
            else f"自 {row['effective_at'][5:16].replace('T', ' ')} 生效"
        parts.append(f"{row['name']} v{version_no}（{since}）")
    return "本月涉及模板版本：" + "；".join(parts)


def matrix_tables(matrix, layout=None):
    """按版式把矩阵数据排成若干张表（页面与 Excel 导出共用）。

    每张表 = {"title", "layout", "groups": [{"day", "keys"}]（列分组：一天一组，组内若干班次子列）,
              "rows": [{"item_name", "cells": [子格…]}]（cells 与各组子列一一对应、按顺序展开）}。
    """
    layout = layout if layout in MATRIX_LAYOUTS else DEFAULT_MATRIX_LAYOUT
    days = matrix["days"]
    if layout == LAYOUT_JOINED:
        return [{"title": f"单格拼接（格内按 {matrix['shift_names']} 顺序）", "layout": layout,
                 "groups": [{"day": day, "keys": [None]} for day in days],
                 "rows": [{"item_name": row["item_name"], "cells": row["cells"]} for row in matrix["rows"]]}]
    key_sets = [SUB_COLUMN_SHIFT_ORDER] if layout == LAYOUT_SUB_COLUMNS else [(key,) for key in SUB_COLUMN_SHIFT_ORDER]
    tables = []
    for keys in key_sets:
        title = ("每天 3 子列（" + "/".join(shift_name(key)[0] for key in keys) + "）") if layout == LAYOUT_SUB_COLUMNS \
            else f"{shift_name(keys[0])}表"
        tables.append({"title": title, "layout": layout,
                       "groups": [{"day": day, "keys": list(keys)} for day in days],
                       "rows": [{"item_name": row["item_name"],
                                 "cells": [row["shifts"][(day_index, key)] for day_index in range(len(days))
                                           for key in keys]} for row in matrix["rows"]]})
    return tables


_FILLS = {STYLE_RED: PatternFill("solid", fgColor="FDECEA"), STYLE_YELLOW: PatternFill("solid", fgColor="FFF8E1"),
          STYLE_GREY: PatternFill("solid", fgColor="E0E0E0")}


def write_matrix_sheet(workbook, matrix, layout=None):
    """把一台设备的矩阵写成工作表（导出与汇总包共用），返回写出的工作表列表。
    按班次分表的版式一个班次一个工作表，其余版式一台设备一个工作表。"""
    device, month = matrix["device"], matrix["month"]
    sheets = []
    for table in matrix_tables(matrix, layout):
        per_shift = table["layout"] == LAYOUT_PER_SHIFT
        suffix = f" {table['title'][:2]}" if per_shift else ""      # 「 早班」，Excel 工作表名最长 31 字
        name = f"{device['code']} {device['name'] or ''}"[:31 - len(suffix)].replace("/", "-") + suffix
        sheet = workbook.create_sheet(name)
        sheet.append([f"{device['code']} {device['name'] or ''} 点检表（点检月 {month.label}）"
                      + (f"　{table['title']}" if per_shift else "")])
        sheet["A1"].font = Font(bold=True, size=13)
        sheet.append([f"事业部：{device['division']}　班组：{device['team'] or '—'}　版式：{table['title']}　"
                      f"{matrix['versions_note']}"])
        sheet.append([MATRIX_LEGEND])
        header_row = sheet.max_row + 1
        width = len(table["groups"][0]["keys"]) if table["groups"] else 1
        day_header = ["点检项"]
        for group in table["groups"]:
            day_header += [f"{group['day'].month}/{group['day'].day}"] + [None] * (width - 1)
        sheet.append(day_header)
        if width > 1:
            # 每天 3 子列：日期跨 3 列合并，下一行写班次名（早/中/晚）
            sheet.append([None] + [shift_name(key)[0] for group in table["groups"] for key in group["keys"]])
            for offset in range(len(table["groups"])):
                first = 2 + offset * width
                sheet.merge_cells(start_row=header_row, start_column=first, end_row=header_row,
                                  end_column=first + width - 1)
            sheet.merge_cells(start_row=header_row, start_column=1, end_row=header_row + 1, end_column=1)
        for row in table["rows"]:
            sheet.append([row["item_name"]] + [cell["text"] for cell in row["cells"]])
            excel_row = sheet.max_row
            for offset, cell in enumerate(row["cells"], start=2):
                if cell["style"] in _FILLS:
                    sheet.cell(row=excel_row, column=offset).fill = _FILLS[cell["style"]]
        sheet.column_dimensions["A"].width = 22
        for row in sheet.iter_rows(min_row=header_row):
            for cell in row[1:]:
                cell.alignment = Alignment(horizontal="center")
        sheets.append(sheet)
    return sheets


# ---------------------------------------------------------------- 异常事件清单（需求§4）

def exempt_shift_count(connection, device, opened_at, closed_at, now):
    """异常事件持续期间的免检班次数（工单 #4 第 6 条②：持续时长按自然时间连续计算，免检班次不扣除，只单列供参考）。"""
    ledger = ShiftLedger(connection, [device], opened_at.date(), closed_at.date())
    count = 0
    for day in days_between(opened_at.date(), closed_at.date()):
        for key in SHIFT_KEYS_IN_ORDER:
            if ledger.state(device, day, key, now) in (STATE_EXEMPT_DECLARED, STATE_EXEMPT_BACKFILLED,
                                                        STATE_EXEMPT_DEVICE_STATUS):
                count += 1
    return count


def event_state_text(event):
    if event["void_state"] == "voided":
        return "误报作废"
    if event["state"] == "open":
        return "进行中（待确认作废）" if event["void_state"] == "pending" else "进行中"
    return "已恢复（待确认作废）" if event["void_state"] == "pending" else "已恢复"


def abnormal_event_rows(connection, device_ids=None, first_day=None, last_day=None, divisions=None,
                        include_voided=True, with_exempt_counts=False):
    """取异常事件清单（重算撤销的事件一律不列）。

    device_ids：只取这些设备；divisions：只取开事件时固化归属在这些事业部的（工单 #4 第 8 条），为 None 不限。
    给了日期范围时，只取与该范围有交集的事件（开始不晚于末日，且未关闭或关闭不早于首日）。
    include_voided=False 时不含误报作废的（统计与导出口径：误报作废不计入异常统计，第 6 条①）。
    """
    sql = ("SELECT e.*, d.code, d.name, d.created_at AS device_created_at, d.team AS device_team, "
           "d.division AS device_division FROM abnormal_events e JOIN devices d ON d.id=e.device_id "
           "WHERE e.state!='retracted'")
    args = []
    if device_ids is not None:
        if not device_ids:
            return []
        sql += f" AND e.device_id IN ({','.join('?' * len(device_ids))})"
        args += list(device_ids)
    if divisions is not None:
        if not divisions:
            return []
        sql += f" AND COALESCE(e.division, d.division) IN ({','.join('?' * len(divisions))})"
        args += list(divisions)
    if not include_voided:
        sql += " AND e.void_state!='voided'"
    if first_day and last_day:
        sql += " AND substr(e.opened_at, 1, 10) <= ? AND (e.closed_at IS NULL OR substr(e.closed_at, 1, 10) >= ?)"
        args += [str(last_day), str(first_day)]
    sql += " ORDER BY e.state DESC, e.opened_at DESC"
    now = factory_now()
    rows = []
    for event in connection.execute(sql, args):
        opened, end = event_span(event, now)
        row = {**dict(event), "division": event["division"] or event["device_division"],
               "duration_text": format_duration(end - opened), "duration_minutes": int((end - opened).total_seconds() // 60),
               "state_text": event_state_text(event)}
        if with_exempt_counts:
            row["exempt_shifts"] = event_exempt_shift_count(connection, row, now)
        rows.append(row)
    return rows


def event_span(event, now):
    """异常事件的 (开始, 结束)：未关闭的算到现在（持续时长按自然时间连续计算，需求§4）。"""
    opened = to_factory_time(datetime.fromisoformat(event["opened_at"]))
    end = to_factory_time(datetime.fromisoformat(event["closed_at"])) if event["closed_at"] else now
    return opened, end


def event_exempt_shift_count(connection, row, now):
    """abnormal_event_rows 取出的一行事件的「期间免检班次数」。清单导出一次算全部；
    对外只读 API 分页时只对当页的事件调用本函数（同一算法，工单 #5）。"""
    device = {"id": row["device_id"], "created_at": row["device_created_at"], "division": row["device_division"],
              "team": row["device_team"]}
    opened, end = event_span(row, now)
    return exempt_shift_count(connection, device, opened, end, now)


ABNORMAL_EXPORT_HEADERS = ["设备编号", "设备名称", "事业部（开事件时）", "异常项", "开始时间", "最近一次见到异常",
                           "恢复时间", "持续时长（自然时间）", "期间免检班次数", "状态", "关闭方式", "ERP维修单号"]


def write_abnormal_sheet(workbook, rows, title="异常事件清单"):
    """异常清单工作表。rows 须带 exempt_shifts（abnormal_event_rows(..., with_exempt_counts=True)）。"""
    sheet = workbook.create_sheet(title)
    sheet.append(ABNORMAL_EXPORT_HEADERS)
    for row in rows:
        sheet.append([row["code"], row["name"], row["division"], row["item_name"], row["opened_at"][:16],
                      (row["last_seen_at"] or "")[:16], (row["closed_at"] or "")[:16], row["duration_text"],
                      row.get("exempt_shifts", ""), row["state_text"], row["close_mode"] or "", row["erp_no"]])
    sheet.append([])
    sheet.append(["持续时长按自然时间连续计算（首次异常提交 → 恢复正常/人工关闭），期间免检班次不扣除，只单列供参考；"
                  "误报作废的事件不计入本清单。"])
    return sheet


# ---------------------------------------------------------------- 点检月汇总包（需求§7、§10）

def write_statistics_sheet(workbook, connection, devices, month, now):
    """月统计：各事业部、各班组的按时率/逾期/漏检，以及有逾期或漏检的设备明细（需求§7、§9、§10）。"""
    by_device, by_division, by_team, overall = tally_period(connection, devices, month.first_day, month.last_day, now)
    sheet = workbook.create_sheet("月统计")
    sheet.append([f"点检月 {month.label} 完成情况统计（生成于 {now:%Y-%m-%d %H:%M}）"])
    sheet.append(["按时率 = 按时 ÷（按时 + 逾期补填 + 漏检）；按时含提前填写；免检班次不计入；"
                  "事业部/班组按每个班次结论生成时固化的归属汇总"])
    sheet.append([])
    headers = ["按时", "其中提前填写", "逾期补填", "漏检", "免检（当班申报）", "免检（事后补报）", "免检（设备状态）", "按时率"]

    def numbers(tally):
        return [tally.on_time, tally.early, tally.late, tally.missing, tally.exempt_declared, tally.exempt_backfilled,
                tally.exempt_device_status, tally.on_time_rate_text]
    sheet.append(["事业部"] + headers)
    for division, tally in sorted(by_division.items()):
        sheet.append([division] + numbers(tally))
    sheet.append(["全部"] + numbers(overall))
    sheet.append([])
    sheet.append(["事业部", "班组"] + headers)
    for (division, team), tally in sorted(by_team.items()):
        sheet.append([division, team] + numbers(tally))
    sheet.append([])
    sheet.append(["有逾期/漏检/事后补报的设备", "事业部", "逾期补填次数", "漏检次数", "事后补报次数", "明细"])
    for device in devices:
        tally = by_device[device["id"]]
        if tally.late or tally.missing or tally.exempt_backfilled:
            detail = "；".join(f"{day} {shift_name(key)} {STATE_LABELS[state][0]}" for day, key, state in tally.details)
            sheet.append([f"{device['code']} {device['name'] or ''}", device["division"], tally.late, tally.missing,
                          tally.exempt_backfilled, detail])
    sheet.column_dimensions["A"].width = 26
    sheet.column_dimensions["E"].width = 60
    return sheet


def build_monthly_package_workbook(connection, month: InspectionMonth, now):
    """全厂点检月汇总包：月统计 + 异常清单 + 每台设备一页矩阵（需求§7：矩阵+统计+异常清单）。"""
    devices = connection.execute("SELECT * FROM devices ORDER BY division, code").fetchall()
    workbook = Workbook()
    workbook.remove(workbook.active)
    write_statistics_sheet(workbook, connection, devices, month, now)
    write_abnormal_sheet(workbook, abnormal_event_rows(connection, [d["id"] for d in devices], month.first_day,
                                                       month.last_day, include_voided=False, with_exempt_counts=True))
    for device in devices:
        write_matrix_sheet(workbook, build_device_matrix(connection, device, month, now))
    return workbook


def write_adjustment_sheet(workbook, adjustments, version):
    """修订版汇总包里的「期后调整说明」页：列出封账后影响本点检月的每一件事（工单 #4 第 5 条③）。"""
    sheet = workbook.create_sheet("期后调整说明", 0)
    sheet.append([f"修订版 v{version}：以下为封账后发生、已计入本版的调整（封账版及此前修订版文件保留不改）"])
    sheet["A1"].font = Font(bold=True, size=13)
    sheet.append(["时间", "类型", "说明", "操作人", "首次计入版本"])
    for row in adjustments:
        sheet.append([(row["created_at"] or "")[:16].replace("T", " "), row["kind"], row["detail"], row["actor"],
                      f"v{row['package_version'] or version}"])
    sheet.column_dimensions["C"].width = 80
    return sheet


def monthly_package_filename(month: InspectionMonth, version=1):
    suffix = "" if version == 1 else f"_修订版v{version}"
    return f"点检月汇总_{month.file_label}（{month.first_day:%m%d}-{month.last_day:%m%d}）{suffix}.xlsx"


def generate_monthly_package(connection, month: InspectionMonth, actor, now=None):
    """生成某点检月的汇总包：没有则出封账版 v1；已有则出下一个修订版（附期后调整说明），旧版文件保留不覆盖。

    返回 (文件名, 版本号)。

    写锁口径（工单 #15，源自 #13 普查报告 docs/concurrency-audit.md 第 1 条）：
      SQLite 一个库同一时刻只许一个写事务；本函数第一条写语句执行起，主库写锁就被本连接占住，直到调用方 commit。
      整本 Excel（每台设备一页矩阵）的生成与存盘要随设备数线性增长（#13 实测修订版约 36 ms/台，约 415 台起超过
      common/sqlite_support.py 的 15 秒锁等待上限，网页复核、导出审计、API 调用审计报「库忙」）。所以本函数分两段：
        ① 只读段：读期后调整、生成工作簿、写 .part 并 os.replace 成正式文件——全程不执行任何写语句，不占写锁；
        ② 写库段：文件落盘之后才执行「期后调整记入本版 + 汇总包登记 + 版本登记 + 审计」几条写语句，由调用方
           随即 commit，写锁只占毫秒级，与设备数、工作簿规模无关。
      生成到一半失败（渲染或存盘出错）时一条写语句都没执行过，库里不留半截状态；.part 残件当场删掉。
    """
    now = now or factory_now()
    existing = connection.execute("SELECT * FROM monthly_packages WHERE month_label=?", (month.label,)).fetchone()
    version = existing["version"] + 1 if existing else 1
    filename = monthly_package_filename(month, version)
    adjustments = []
    if version > 1:
        # 先读期后调整、再读业务数据生成矩阵：期后调整与引起它的数据变更同一事务提交（main/month_closing.py
        # record_month_change），先读调整就保证说明页列出的每一件事都已反映在随后读出的矩阵里。
        # 尚未计入任何版本的调整（package_version 为空）在说明页显示为本版 v{version}，与改前先 UPDATE 再读的显示一致。
        adjustments = connection.execute("SELECT * FROM post_close_adjustments WHERE month_label=? ORDER BY id",
                                          (month.label,)).fetchall()
    workbook = build_monthly_package_workbook(connection, month, now)
    if version > 1:
        write_adjustment_sheet(workbook, adjustments, version)
    partial = os.path.join(PATHS.monthly_dir, filename + ".part")
    try:
        workbook.save(partial)
        os.replace(partial, os.path.join(PATHS.monthly_dir, filename))
    except BaseException:
        if os.path.exists(partial):
            os.remove(partial)
        raise
    # ---- 以下为写库段（文件已落盘），写锁从这里开始占，到调用方 commit 为止
    still_stale = 0
    if version > 1:
        # 只把说明页里实际列出的调整记入本版；生成期间新到的调整不在本版文件里，保持未计入、汇总包仍标待出修订版，
        # 由后台下一次检查出下一版（改前整段持锁，生成期间到不了新调整；改后不持锁，须按此兜住，工单 #4 第 5 条③）
        listed_ids = [row["id"] for row in adjustments if row["package_version"] is None]
        connection.executemany("UPDATE post_close_adjustments SET package_version=? WHERE id=? AND package_version IS NULL",
                               [(version, adjustment_id) for adjustment_id in listed_ids])
        still_stale = 1 if connection.execute(
            "SELECT 1 FROM post_close_adjustments WHERE month_label=? AND package_version IS NULL LIMIT 1",
            (month.label,)).fetchone() else 0
    connection.execute(
        "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by, stale, version) "
        "VALUES (?,?,?,?,?,?) ON CONFLICT(month_label) DO UPDATE SET filename=excluded.filename,"
        " generated_at=excluded.generated_at, generated_by=excluded.generated_by, stale=excluded.stale,"
        " version=excluded.version",
        (month.label, filename, now_text(), actor, still_stale, version))
    connection.execute("INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note)"
                       " VALUES (?,?,?,?,?,?)", (month.label, version, filename, now_text(), actor,
                                                 "封账版" if version == 1 else "修订版（含期后调整说明）"))
    record_audit(connection, actor, "生成点检月汇总包", f"{month.label} v{version}")
    return filename, version


def imports_pending():
    """摆渡收件箱或导入待处理区里还有没导入完的包（原型阶段摆渡宽限以「数据导入完成」为准，工单 #4 第 5 条①）。"""
    return bool(list_ready_packages(PATHS.ferry_inbox) or list_ready_packages(PATHS.import_staging_dir))


def ensure_previous_month_package(connection, now=None):
    """封账时刻起自动生成上一点检月的汇总包（需求§7：21 日 06:00 系统自动生成上一点检月的全套汇总）。

    后台线程定时调用，规则：
      - 过了封账时刻（下一点检月 21 日 06:00，MONTHLY_PACKAGE_HOUR 可配，覆盖 20 日中班的迟交护栏与夜间摆渡延迟）、
        且没有待导入的包，才生成封账版 v1；
      - 封账后又有期后调整（晚到数据、期后修订单）时 stale=1，自动出下一个修订版，不覆盖旧版（工单 #4 第 5 条③）；
      - 服务若在 21 日停机，开机后的第一次检查会补生成。
    返回生成的文件名，没有生成返回 None。
    """
    now = now or datetime.now(FACTORY_TIMEZONE)
    if imports_pending():
        return None
    month = previous_inspection_month(now.date())
    existing = connection.execute("SELECT stale FROM monthly_packages WHERE month_label=?", (month.label,)).fetchone()
    if existing is None and now >= month_sealed_at(month):
        return generate_monthly_package(connection, month, "系统自动（21日封账）", now)[0]
    # 任何已封账点检月有了期后调整：出下一个修订版（一次检查出一个，后台每 10 分钟查一次）
    stale = connection.execute("SELECT month_label FROM monthly_packages WHERE stale=1 ORDER BY month_label").fetchone()
    if stale is None:
        return None
    first_text, _, last_text = stale["month_label"].partition(" ~ ")
    stale_month = InspectionMonth(datetime.fromisoformat(first_text).date(), datetime.fromisoformat(last_text).date())
    return generate_monthly_package(connection, stale_month, "系统自动（期后调整出修订版）", now)[0]
