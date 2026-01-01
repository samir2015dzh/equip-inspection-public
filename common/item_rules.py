# -*- coding: utf-8 -*-
"""点检项判定口径：数值范围的解析（含开闭区间）、超限判定、范围的文字表述（工单 #10 第 5 条）。

在双端架构里的位置：两端共用的纯函数。
  - 主系统（内网）：模板导入解析、核对编辑页、摆渡导入时按【记录固化的模板版本】重判数值超限、后台更正重判；
  - 采集端（外网）：填表页实时飘红提示与提交时的自动判异常（页面脚本里有一份同口径的 JS，见
    collector/templates/numeric_hint.html，改这里的口径必须同步改那里）。

判定口径（工单 #10 第 5 条，业务规格「已定口径」第 1 条模板逐项推断填法的补强）：
  - 数值范围显式记录开闭：下限是否含边界（low_inclusive）、上限是否含边界（high_inclusive）；
    模板里只写「0.4–0.6」「15~40」这类区间时默认闭区间（含边界值）；
  - 可以只有一侧边界（如「≤ 80 ℃」只有上限），没写的一侧不限；
  - 只有数值项（fill_kind=numeric）才自动判定：值落在范围外 → 判异常；值不是数字 → 不自动判定，
    以操作者自选的正常/异常为准（采集端会先要求改成数字）；
  - 文字项（fill_kind=text）一律不从文字里判异常：文字只作备注，正常/异常由独立的二选一开关决定；
  - 打勾项（fill_kind=check）只有正常/异常开关。
"""
import re

# 点检项填法（需求§1：逐项推断 打勾 / 数值 / 数值带范围 / 文字）
FILL_KIND_CHECK = "check"      # 打勾：只选 正常/异常
FILL_KIND_NUMERIC = "numeric"  # 数值：填实测值；带正常范围时超限自动判异常
FILL_KIND_TEXT = "text"        # 文字：文字只作备注，正常/异常靠独立开关（工单 #10 第 5 条）
FILL_KIND_NAMES = {FILL_KIND_CHECK: "打勾", FILL_KIND_NUMERIC: "数值", FILL_KIND_TEXT: "文字"}
FILL_KINDS = tuple(FILL_KIND_NAMES)

_NUMBER = r"[-+]?\d+(?:\.\d+)?"
# 显式区间写法：[0.4, 0.6]、(0.4,0.6]、［15，40）——方括号含边界、圆括号不含（全角括号、逗号同样认）
_BRACKET_PATTERN = re.compile(rf"([\[\(［（【])\s*({_NUMBER})\s*[,，、;；]\s*({_NUMBER})\s*([\]\)］）】])\s*(.*)")
# 两端区间：0.4–0.6 MPa、15~40 ℃（分隔符 -、–、—、~、～、至、到），默认闭区间
_SPAN_PATTERN = re.compile(rf"({_NUMBER})\s*(?:[-–—~～]|至|到)\s*({_NUMBER})\s*(.*)")
# 中心值 ± 偏差：50±2 ℃ → [48, 52]，闭区间
_TOLERANCE_PATTERN = re.compile(rf"({_NUMBER})\s*(?:±|\+/-|\+-)\s*(\d+(?:\.\d+)?)\s*(.*)")
# 单侧边界：≤80、<=80、不大于80、≥0.4、大于0.4……（先列长的词，「不大于」不能被「大于」抢先匹配）
_ONE_SIDE_WORDS = (
    ("<=", "high", True), ("≤", "high", True), ("不大于", "high", True), ("不超过", "high", True),
    ("不高于", "high", True), ("小于等于", "high", True), ("<", "high", False), ("小于", "high", False),
    ("低于", "high", False),
    (">=", "low", True), ("≥", "low", True), ("不小于", "low", True), ("不低于", "low", True),
    ("大于等于", "low", True), (">", "low", False), ("大于", "low", False), ("高于", "low", False),
)


def _number(text):
    value = float(text)
    return int(value) if value.is_integer() else value


def parse_normal_range(text):
    """解析「正常范围」文本，返回规则 dict：
    {"range_low", "range_high", "low_inclusive", "high_inclusive", "range_unit"}；解析不了返回 None。

    两端区间默认闭区间（含边界值，工单 #10 第 5 条）；只有写了圆括号、「<」「>」「小于」「大于」等才是开区间。
    下限大于上限时自动对调（模板笔误），开闭随边界一起对调。
    """
    if text is None:
        return None
    text = str(text).strip()
    if not text:
        return None
    match = _BRACKET_PATTERN.search(text)
    if match:
        rule = _rule(_number(match.group(2)), _number(match.group(3)), match.group(1) in "[［【",
                     match.group(4) in "]］】", match.group(5))
        return _ordered(rule)
    match = _TOLERANCE_PATTERN.search(text)
    if match:
        center, deviation = float(match.group(1)), float(match.group(2))
        return _rule(_number(str(round(center - deviation, 10))), _number(str(round(center + deviation, 10))),
                     True, True, match.group(3))
    match = _SPAN_PATTERN.search(text)
    if match:
        return _ordered(_rule(_number(match.group(1)), _number(match.group(2)), True, True, match.group(3)))
    for word, side, inclusive in _ONE_SIDE_WORDS:
        match = re.search(re.escape(word) + rf"\s*({_NUMBER})\s*(.*)", text)
        if match:
            value = _number(match.group(1))
            if side == "high":
                return _rule(None, value, True, inclusive, match.group(2))
            return _rule(value, None, inclusive, True, match.group(2))
    return None


def _rule(low, high, low_inclusive, high_inclusive, unit):
    return {"range_low": low, "range_high": high, "low_inclusive": bool(low_inclusive),
            "high_inclusive": bool(high_inclusive), "range_unit": (unit or "").strip()}


def _ordered(rule):
    if rule["range_low"] is not None and rule["range_high"] is not None and rule["range_low"] > rule["range_high"]:
        rule["range_low"], rule["range_high"] = rule["range_high"], rule["range_low"]
        rule["low_inclusive"], rule["high_inclusive"] = rule["high_inclusive"], rule["low_inclusive"]
    return rule


def _get(item, key, default=None):
    """点检项可能是 sqlite3.Row 或 dict：统一取值（旧库/旧配置包没有开闭列时按闭区间）。"""
    try:
        value = item[key]
    except (KeyError, IndexError):
        return default
    return default if value is None else value


def has_range(item):
    return _get(item, "range_low") is not None or _get(item, "range_high") is not None


def value_out_of_range(item, value_text):
    """数值项的实测值是否超出正常范围。返回 True 超限 / False 在范围内 / None 不判定
    （不是数值项、没有范围、没填值、填的不是数字——由操作者自选的正常/异常为准）。"""
    if _get(item, "fill_kind") != FILL_KIND_NUMERIC or not has_range(item):
        return None
    text = str(value_text if value_text is not None else "").strip()
    if not text:
        return None
    try:
        value = float(text)
    except ValueError:
        return None
    low, high = _get(item, "range_low"), _get(item, "range_high")
    if low is not None:
        if value < low or (value == low and not _get(item, "low_inclusive", 1)):
            return True
    if high is not None:
        if value > high or (value == high and not _get(item, "high_inclusive", 1)):
            return True
    return False


def _show(number):
    return f"{number:g}" if isinstance(number, float) else str(number)


def range_text(item):
    """正常范围的文字表述，开闭写明白：「0.4 ≤ 值 ≤ 0.6 MPa」「值 < 80 ℃」。没有范围返回空串。"""
    if not has_range(item):
        return ""
    low, high = _get(item, "range_low"), _get(item, "range_high")
    parts = []
    if low is not None:
        parts.append(f"{_show(low)} {'≤' if _get(item, 'low_inclusive', 1) else '<'} ")
    parts.append("值")
    if high is not None:
        parts.append(f" {'≤' if _get(item, 'high_inclusive', 1) else '<'} {_show(high)}")
    unit = _get(item, "range_unit", "")
    return "".join(parts) + (f" {unit}" if unit else "")


def judge_status(item, chosen_status, value_text):
    """按点检项规则得出本项判定：返回 (状态, 判定依据)。

    数值项超限一律判异常（操作者/更正人选了正常也不行）；其余情况以人工选择的正常/异常为准。
    判定依据写进记录固化下来（工单 #10 第 2 条），事后改模板不影响已有记录。
    """
    status = "abnormal" if chosen_status == "abnormal" else "normal"
    out = value_out_of_range(item, value_text)
    if out:
        return "abnormal", f"实测值 {str(value_text).strip()} 超出正常范围（{range_text(item)}），自动判异常"
    if out is False:
        return status, f"实测值在正常范围内（{range_text(item)}）" + ("，操作者选异常" if status == "abnormal" else "")
    if _get(item, "fill_kind") == FILL_KIND_TEXT:
        return status, "文字项：按操作者选的正常/异常开关，文字只作备注"
    return status, "按操作者选的正常/异常"
