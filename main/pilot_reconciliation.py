# -*- coding: utf-8 -*-
"""试点期纸电双轨对账（主系统，内网；工单 #11 第 8 条，对应 业务规格「推进方式」：试点与纸表并行一个月再铺开）。

在双端架构里的位置：只读主系统已有的应检判定（main/inspection_status.py）与点检记录，不改任何业务数据；
对账结果另存 pilot_reconciliations，页面在「试点对账」（main/views_governance.py）。

口径：并行试点期【考核以纸表为准】，系统只出「纸电差异」供并行验收（并行验收报告）。
  - 纸表登记：设备员把纸表的填写情况录成一张 Excel——列「设备编号 / 日期 / 班次（早/中/晚）/ 纸表已填（是/否，空=是）/
    纸表异常项（可空，多个用顿号或逗号分隔）」，一行一个「设备 × 班次」；
  - 对账范围：所选日期内、范围内设备（按试点标签或账号范围）在纸表或系统任一侧出现过的「设备 × 班次」，
    外加系统判为应检（已检/漏检）的班次；
  - 每个「设备 × 班次」归一类：
      一致·已填：纸表已填，系统已检（按时/提前/逾期补填）；
      纸有电无：纸表已填，系统没有计入完成的提交（漏扫码/漏提交，或系统判免检）；
      电有纸无：系统已检，纸表没填；
      双方都未填：纸表没填，系统判漏检；
      异常项不一致：双方都已填，但纸表异常项与系统当前版的异常项对不上；
    系统侧为「本班不检 / 设备状态免检 / 已申报免检 / 未到班次」而纸表也没填的，不进报告。
"""
import io
import json
import re
from datetime import date, datetime

from openpyxl import Workbook, load_workbook

from common.business_calendar import SHIFT_KEYS_IN_ORDER, SHIFT_NAME_TO_KEY, days_between, shift_name
from main.database import now_text, record_audit
from main.inspection_status import DONE_STATES, STATE_LABELS, STATE_MISSING, ShiftLedger

CATEGORY_MATCH = "一致·已填"
CATEGORY_PAPER_ONLY = "纸有电无"
CATEGORY_SYSTEM_ONLY = "电有纸无"
CATEGORY_BOTH_MISSING = "双方都未填"
CATEGORY_ABNORMAL_MISMATCH = "异常项不一致"
CATEGORIES = (CATEGORY_MATCH, CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_BOTH_MISSING,
              CATEGORY_ABNORMAL_MISMATCH)
DISCREPANCIES = (CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_ABNORMAL_MISMATCH)

# 对账一次最多的天数：一个点检月最长 31 天（试点并行期按一个月口径）
MAX_RECONCILE_DAYS = 31
_YES = {"是", "Y", "y", "1", "√", "✓", "已填", ""}
_NO = {"否", "N", "n", "0", "×", "未填"}
_ITEM_SEPARATORS = r"[,，、;；\s]+"


class PaperSheetProblem(Exception):
    """纸表登记 Excel 读不了（缺列、整表格式不对）；逐行的问题不抛，记进「无法识别的行」。"""


def _cell(value):
    if value is None:
        return ""
    if isinstance(value, datetime):
        return value.date().isoformat()
    if isinstance(value, date):
        return value.isoformat()
    return str(value).strip()


def parse_paper_sheet(source):
    """读纸表登记 Excel，返回 ({(设备编号, 日期串, 班次): {"filled": bool, "abnormal": set}}, [无法识别的行说明])。"""
    try:
        sheet = load_workbook(source, read_only=True, data_only=True).worksheets[0]
    except Exception as error:   # openpyxl 对坏文件抛的异常种类很多，统一转成页面提示
        raise PaperSheetProblem(f"读不了这个 Excel 文件：{error}")
    rows = list(sheet.iter_rows(values_only=True))
    header_index = next((index for index, row in enumerate(rows[:5]) if "设备编号" in [_cell(v) for v in row]), None)
    if header_index is None:
        raise PaperSheetProblem("前 5 行内找不到表头（需要「设备编号 / 日期 / 班次」列）")
    columns = {_cell(value): position for position, value in enumerate(rows[header_index]) if _cell(value)}
    for required in ("设备编号", "日期", "班次"):
        if required not in columns:
            raise PaperSheetProblem(f"缺少「{required}」列")
    records, problems = {}, []
    for line, row in enumerate(rows[header_index + 1:], start=header_index + 2):
        def get(name):
            return _cell(row[columns[name]]) if name in columns and columns[name] < len(row) else ""
        code = get("设备编号")
        if not code:
            continue
        shift_text = get("班次")   # 早/中/晚、早班/中班/晚班 都认（与设备名单的应检班次同一套写法）
        shift_key = SHIFT_NAME_TO_KEY.get(shift_text)
        try:
            day = date.fromisoformat(get("日期")[:10])
        except ValueError:
            problems.append(f"第 {line} 行（{code}）日期「{get('日期')}」认不出")
            continue
        if shift_key is None:
            problems.append(f"第 {line} 行（{code}）班次「{get('班次')}」认不出（只能写 早/中/晚）")
            continue
        filled_text = get("纸表已填")
        if filled_text not in _YES and filled_text not in _NO:
            problems.append(f"第 {line} 行（{code}）「纸表已填」写的是「{filled_text}」，只能写 是/否")
            continue
        abnormal = {name for name in re.split(_ITEM_SEPARATORS, get("纸表异常项")) if name}
        records[(code, str(day), shift_key)] = {"filled": filled_text not in _NO, "abnormal": abnormal}
    return records, problems


def _system_abnormal_items(connection, submission_id):
    if not submission_id:
        return set()
    return {row["item_name"] for row in connection.execute(
        "SELECT item_name FROM submission_items WHERE submission_id=? AND status='abnormal'", (submission_id,))}


def reconcile(connection, devices, first_day, last_day, paper, now):
    """逐「设备 × 班次」对账，返回 (汇总 {类别: 条数}, 逐条结果列表)。只读，不落库。"""
    if (last_day - first_day).days + 1 > MAX_RECONCILE_DAYS:
        raise PaperSheetProblem(f"一次最多对账 {MAX_RECONCILE_DAYS} 天")
    ledger = ShiftLedger(connection, devices, first_day, last_day)
    by_code = {}
    for device in devices:
        by_code.setdefault(device["code"], device)
    summary = {category: 0 for category in CATEGORIES}
    rows = []
    for device in devices:
        for day in days_between(first_day, last_day):
            for shift_key in SHIFT_KEYS_IN_ORDER:
                paper_row = paper.get((device["code"], str(day), shift_key))
                state = ledger.state(device, day, shift_key, now)
                system_done = state in DONE_STATES
                paper_filled = bool(paper_row and paper_row["filled"])
                if paper_filled and system_done:
                    record = ledger.record(device["id"], day, shift_key)
                    system_items = _system_abnormal_items(connection, record.current_submission_id if record else None)
                    category = (CATEGORY_MATCH if system_items == paper_row["abnormal"]
                                else CATEGORY_ABNORMAL_MISMATCH)
                elif paper_filled:
                    category, system_items = CATEGORY_PAPER_ONLY, set()
                elif system_done:
                    record = ledger.record(device["id"], day, shift_key)
                    category = CATEGORY_SYSTEM_ONLY
                    system_items = _system_abnormal_items(connection, record.current_submission_id if record else None)
                elif state == STATE_MISSING:
                    category, system_items = CATEGORY_BOTH_MISSING, set()
                else:
                    continue   # 系统不检/免检/未到班次、纸表也没填：不进报告
                summary[category] += 1
                rows.append({"device_id": device["id"], "code": device["code"], "name": device["name"] or "",
                             "biz_date": str(day), "shift_key": shift_key, "category": category,
                             "system_state": STATE_LABELS[state][0], "paper_filled": paper_filled,
                             "paper_abnormal": sorted(paper_row["abnormal"]) if paper_row else [],
                             "system_abnormal": sorted(system_items)})
    return summary, rows


def unmatched_paper_codes(paper, devices):
    """纸表里有、但不在对账范围设备里的编号（多半是编号写错或设备不在试点范围），页面提示用。"""
    codes = {device["code"] for device in devices}
    return sorted({code for code, _, _ in paper if code not in codes})


def save_run(connection, scope_text, first_day, last_day, filename, summary, rows, actor):
    cursor = connection.execute(
        "INSERT INTO pilot_reconciliations(scope_text, first_day, last_day, filename, summary_json, rows_json,"
        " created_by, created_at) VALUES (?,?,?,?,?,?,?,?)",
        (scope_text, str(first_day), str(last_day), filename, json.dumps(summary, ensure_ascii=False),
         json.dumps(rows, ensure_ascii=False), actor, now_text()))
    record_audit(connection, actor, "纸电双轨对账",
                 f"对账 {cursor.lastrowid}：{scope_text}，{first_day}~{last_day}，"
                 + "、".join(f"{name} {count}" for name, count in summary.items()))
    return cursor.lastrowid


def load_run(connection, run_id):
    run = connection.execute("SELECT * FROM pilot_reconciliations WHERE id=?", (run_id,)).fetchone()
    if run is None:
        return None, {}, []
    return run, json.loads(run["summary_json"]), json.loads(run["rows_json"])


def report_workbook(run, summary, rows):
    """并行验收报告（Excel）：首页汇总（注明考核以纸表为准），第二页逐条差异。返回字节。"""
    workbook = Workbook()
    head = workbook.active
    head.title = "汇总"
    head.append(["试点纸电双轨对账（并行验收报告）"])
    head.append(["口径", "并行试点期考核以纸表为准；本报告只列系统与纸表的差异，供并行验收核对"])
    head.append(["范围", run["scope_text"]])
    head.append(["日期", f"{run['first_day']} ~ {run['last_day']}"])
    head.append(["对账人 / 时间", f"{run['created_by']} {run['created_at']}"])
    head.append([])
    head.append(["类别", "条数"])
    for name in CATEGORIES:
        head.append([name, summary.get(name, 0)])
    detail = workbook.create_sheet("逐条结果")
    detail.append(["设备编号", "设备名称", "日期", "班次", "类别", "系统判定", "纸表已填", "纸表异常项", "系统异常项"])
    for row in rows:
        detail.append([row["code"], row["name"], row["biz_date"], shift_name(row["shift_key"]), row["category"],
                       row["system_state"], "是" if row["paper_filled"] else "否", "、".join(row["paper_abnormal"]),
                       "、".join(row["system_abnormal"])])
    buffer = io.BytesIO()
    workbook.save(buffer)
    return buffer.getvalue()
