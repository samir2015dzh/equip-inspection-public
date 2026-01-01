# -*- coding: utf-8 -*-
"""Excel 解析：点检表模板、设备名单。

在双端架构里的位置：只在主系统（内网）使用——模板与设备名单在内网维护，再经配置包下发到采集端。
放在 common 是因为种子脚本也要用它生成演示数据。

真实模板尚未提供（待明确清单第 5 项），当前按 seed/make_sample.py 生成的样例格式解析：
  模板：前 10 行内有标题（含「点检表」）和表头行（含「点检项目」），表头之后每行一个点检项；
  设备名单：前 5 行内有表头行（含「设备编号」），之后每行一台设备。
拿到真实模板后，这里的表头识别规则要按实物调整（需求§1：先转一份样例经项目方确认口径再批量转）。
"""
import os
import re

from openpyxl import load_workbook

from common.business_calendar import ALL_SHIFT_KEYS_TEXT, SHIFT_KEYS_IN_ORDER, SHIFT_NAME_TO_KEY

# 点检项填法与判定口径统一定义在 common/item_rules.py（工单 #10 第 5 条），这里转引给既有调用方
from common.item_rules import (FILL_KIND_CHECK, FILL_KIND_NAMES, FILL_KIND_NUMERIC, FILL_KIND_TEXT,  # noqa: F401
                               parse_normal_range)

_FILL_KIND_BY_CHINESE = {"打勾": FILL_KIND_CHECK, "数值": FILL_KIND_NUMERIC, "文字": FILL_KIND_TEXT}
# 「必填」列的取值（可选列，工单 #10 第 6 条）：没有这一列或留空时按不必填，管理员在核对编辑页里逐项改
_REQUIRED_YES = {"是", "必填", "Y", "y", "1", "√", "✓"}

# 设备状态（需求§8：在用之外的三种长期状态期间自动免检）
DEVICE_STATUS_IN_USE = "在用"
DEVICE_EXEMPT_STATUSES = ("闲置", "封存", "停运")
DEVICE_STATUSES = (DEVICE_STATUS_IN_USE,) + DEVICE_EXEMPT_STATUSES

# 表头最多在前几行里找：真实模板常有 1–3 行标题/说明，留足余量。
_TEMPLATE_HEADER_SEARCH_ROWS = 10
_DEVICE_HEADER_SEARCH_ROWS = 5


class ExcelFormatError(ValueError):
    """Excel 格式不符合约定，message 直接展示给导入人。"""


def _cell_text(row, column_index):
    if not column_index:
        return ""
    value = row[column_index - 1].value
    return "" if value is None else str(value).strip()


def _read_first_sheet_rows(source):
    """读出第一个工作表的全部行。source 可以是文件路径或已读入内存的文件对象（网页上传直接传内存，不落临时文件）。"""
    try:
        workbook = load_workbook(source, data_only=True, read_only=True)
        try:
            return list(workbook.worksheets[0].iter_rows())
        finally:
            workbook.close()  # 只读模式会一直占着文件句柄，读完立即释放
    except Exception as error:  # openpyxl 对坏文件抛的异常类型很杂，统一转成给人看的提示
        raise ExcelFormatError(f"无法读取 Excel 文件（需要 .xlsx 格式）：{error}")


def parse_template(source, fallback_title="点检表模板"):
    """解析点检表模板，返回 (模板名, 点检项列表)。解析结果先进核对编辑页，管理员确认后才发布（工单 #10 第 6 条）。

    需求§1/§10：模板里所有项都是每班要填的日检项；「周期」列即使写了周检/月检也不做到期校验，一律按日检。
    填法推断：有「填法」列按列值；否则「正常范围」能解析出范围的判为数值项，其余为打勾项。
    数值范围按 common/item_rules.py 的口径解析并显式记下开闭（默认闭区间、含边界值，工单 #10 第 5 条）；
    「正常范围」原文另存 range_source，核对编辑页上对照显示，解析错了管理员当场改。
    """
    rows = _read_first_sheet_rows(source)
    title, header_index, columns = None, None, {}
    for index, row in enumerate(rows[:_TEMPLATE_HEADER_SEARCH_ROWS]):
        texts = [str(cell.value).strip() if cell.value is not None else "" for cell in row]
        if title is None:
            title = next((text for text in texts if "点检表" in text), None)
        if "点检项目" in texts:
            header_index = index
            columns = {text: position + 1 for position, text in enumerate(texts) if text}
            break
    if header_index is None:
        raise ExcelFormatError("未找到表头行（前 10 行内需要有一行包含「点检项目」）")
    items = []
    for row in rows[header_index + 1:]:
        name = _cell_text(row, columns.get("点检项目"))
        if not name:
            continue
        range_text = _cell_text(row, columns.get("正常范围"))
        normal_range = parse_normal_range(range_text)
        declared_kind = _FILL_KIND_BY_CHINESE.get(_cell_text(row, columns.get("填法")))
        fill_kind = declared_kind or (FILL_KIND_NUMERIC if normal_range else FILL_KIND_CHECK)
        numeric_range = normal_range if normal_range and fill_kind == FILL_KIND_NUMERIC else None
        items.append({
            "part": _cell_text(row, columns.get("点检部位")),
            "name": name,
            "standard": _cell_text(row, columns.get("点检标准")),
            "method": _cell_text(row, columns.get("点检方法")),
            "fill_kind": fill_kind,
            "range_low": numeric_range["range_low"] if numeric_range else None,
            "range_high": numeric_range["range_high"] if numeric_range else None,
            "low_inclusive": numeric_range["low_inclusive"] if numeric_range else True,
            "high_inclusive": numeric_range["high_inclusive"] if numeric_range else True,
            "range_unit": numeric_range["range_unit"] if numeric_range else "",
            "required": _cell_text(row, columns.get("必填")) in _REQUIRED_YES,
            # 关键安全项（工单 #12 第 2 条）：模板里有「关键安全项」列且标是/√ 的，采集页不许一键带过；没有该列一律否
            "safety_critical": _cell_text(row, columns.get("关键安全项")) in _REQUIRED_YES,
            "range_source": range_text,
        })
    if not items:
        raise ExcelFormatError("表头下面没有读到任何点检项")
    names = [item["name"] for item in items]
    duplicated = sorted({name for name in names if names.count(name) > 1})
    if duplicated:
        # 点检项名称是模板内的唯一键（重新导入模板时靠它保留历史记录的对应关系），不能重名
        raise ExcelFormatError(f"点检项目名称重复：{'、'.join(duplicated)}")
    if not title:
        title = os.path.splitext(os.path.basename(source))[0] if isinstance(source, str) else fallback_title
    return title, items


def parse_shift_plan(text):
    """把「早,中,晚」「早班、中班」之类的应检班次文本解析成班次 key 串；空值按三班全检（需求§9 新设备默认）。"""
    tokens = re.split(r"[,，、/\s]+", text or "")
    keys = {SHIFT_NAME_TO_KEY.get(token, token) for token in tokens if token}
    unknown = keys - set(SHIFT_KEYS_IN_ORDER)
    if unknown:
        raise ExcelFormatError(f"应检班次无法识别：{text}（只能写 早/中/晚）")
    ordered = [key for key in SHIFT_KEYS_IN_ORDER if key in keys]
    return ",".join(ordered) if ordered else ALL_SHIFT_KEYS_TEXT


def parse_device_rows(source):
    """逐行解析设备名单（工单 #11 第 2 条两步预检用）：坏行不再让整张表抛错，而是逐行给出结果。

    返回 [{"line": Excel 行号, "code": 设备编号, "device": 设备 dict 或 None, "error": 错误说明或 None}]，
    设备 dict 的字段口径同 parse_devices（需求「设备主数据单独维护」：编号、名称、事业部、类别、状态、绑定模板，另加班组与应检班次）：
    表里【没有】某一列时该字段为 None，表示「不改」；有这一列但单元格留空：名称/班组/类别为空串，应检班次与状态为 None。
    找不到表头行仍整表报错（ExcelFormatError），因为那说明根本不是设备名单。编号为空的行跳过（表尾空行）。
    """
    rows = _read_first_sheet_rows(source)
    header_index, columns = None, {}
    for index, row in enumerate(rows[:_DEVICE_HEADER_SEARCH_ROWS]):
        texts = [str(cell.value).strip() if cell.value is not None else "" for cell in row]
        if "设备编号" in texts:
            header_index = index
            columns = {text: position + 1 for position, text in enumerate(texts) if text}
            break
    if header_index is None:
        raise ExcelFormatError("未找到表头行（前 5 行内需要有一行包含「设备编号」）")
    parsed = []
    for line_number, row in enumerate(rows[header_index + 1:], start=header_index + 2):
        code = _cell_text(row, columns.get("设备编号"))
        if not code:
            continue
        def optional(column_name):
            return _cell_text(row, columns[column_name]) if column_name in columns else None
        entry = {"line": line_number, "code": code, "device": None, "error": None}
        parsed.append(entry)
        status = optional("状态") or None
        if status is not None and status not in DEVICE_STATUSES:
            entry["error"] = f"状态「{status}」无法识别（只能是 {'/'.join(DEVICE_STATUSES)}）"
            continue
        division = _cell_text(row, columns.get("事业部"))
        if not division:
            entry["error"] = "缺少事业部"
            continue
        plan_text = optional("应检班次")
        try:
            shift_plan = parse_shift_plan(plan_text) if plan_text else None
        except ExcelFormatError as error:
            entry["error"] = str(error)
            continue
        entry["device"] = {
            "code": code,
            "name": optional("设备名称"),
            "division": division,
            "team": optional("班组"),
            "category": optional("类别"),
            "shift_plan": shift_plan,
            "status": status,
            "template_name": optional("绑定模板") or "",
        }
    return parsed


def parse_devices(source):
    """解析设备名单，返回设备 dict 列表（种子脚本用：样例名单必须全部合格，任何一行有问题整表报错）。
    字段口径见 parse_device_rows。"""
    devices = []
    for entry in parse_device_rows(source):
        if entry["error"]:
            raise ExcelFormatError(f"第 {entry['line']} 行（{entry['code']}）{entry['error']}")
        devices.append(entry["device"])
    return devices
