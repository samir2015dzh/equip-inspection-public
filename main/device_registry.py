# -*- coding: utf-8 -*-
"""设备、模板、班组、应检班次、设备状态的维护逻辑（主系统，内网）。

在双端架构里的位置：主系统是设备与模板的唯一维护点；这里改完后由 config_publish 生成配置包，
经摆渡下发到采集端（采集端不自己维护任何主数据）。

本模块只做数据层逻辑，不渲染页面；权限与事业部范围由调用方（视图层）先检查。
"""
import os
import secrets
from datetime import date, timedelta

from common.business_calendar import ALL_SHIFT_KEYS_TEXT, SHIFT_KEYS_IN_ORDER, shift_name
from common.excel_import import DEVICE_EXEMPT_STATUSES, DEVICE_STATUS_IN_USE
from common.ferry_package import qr_token_digest  # 留痕表与下发给采集端的作废清单都只用摘要，不再外发旧令牌明文
from main.database import now_text, record_audit
from main.template_versions import record_binding

# 工单 #4 第 1 条（Q1，项目方 2026-12-11 裁定）：应检班次与设备状态变更当天生效。
# 为 1（默认）时生效日最早可选今天：对今天尚未出结论的班次立即按新设置判定，已出结论的班次不追溯改写
# （「已出结论」的判定见 main/inspection_status.py 模块说明）；为 0 时退回旧口径，最早次日生效。
SHIFT_CHANGE_SAME_DAY = os.environ.get("SHIFT_CHANGE_SAME_DAY", "1") != "0"
# 停用（报废）：终态，只许停用、不许物理删除设备（工单 #4 第 8 条）；判定时按非在用状态免检
DEVICE_STATUS_RETIRED = "报废"


def earliest_effective_date(today):
    """应检班次/状态变更最早可选的生效日（今天或明天，见 SHIFT_CHANGE_SAME_DAY）。"""
    return today if SHIFT_CHANGE_SAME_DAY else today + timedelta(days=1)


# 二维码令牌取 16 字节（128 位）密码学随机数，URL 安全编码后 22 个字符。
# v0 取 uuid4 十六进制的前 20 位，其中 1 位固定是版本号，实际随机约 76 位，且不是为令牌设计的接口。
_QR_TOKEN_BYTES = 16


def new_qr_token():
    """生成二维码令牌（需求「其他已讨论要点」：二维码只含随机令牌，可单独作废重发）。"""
    return secrets.token_urlsafe(_QR_TOKEN_BYTES)


# ---------------------------------------------------------------- 二维码令牌留痕与作废重发（工单 #6 第 1 条）
#
# 生效口径分两层（工单 #6 第 1 条，安全评审 P0-1 修正）：
#   ① 主系统侧作废即刻生效：作废时刻写进 qr_token_history，摆渡导入层据此拦截（main/ferry_import.py）；
#   ② 采集端随配置包下发生效：配置包带「已作废令牌摘要」清单（main/config_publish.py），采集端收到后旧码扫码
#      明确提示「该标签已作废，请使用新标签」，不静默失败、不跳到别的设备（collector/app.py）。
# 摆渡间隙里旧码照样提交进来的数据，在主系统导入层被拦下、落待处理并通知，不入正式账；
# 拦截后的放行/作废处置与更完整的导入层防线在工单 #8。

TOKEN_HINT_LENGTH = 6  # 页面上显示令牌前 6 位，够核对新旧标签，不足以还原令牌

# 作废原因的常用选项（工单 #6 第 1 条列举的情形）；选「其他」须写明说明
REISSUE_REASONS = ("标签污损", "标签遗失", "设备转移", "其他")
# 作废重发原因的长度口径（两个数是一套，不是两个口径）：
#   REISSUE_DETAIL_MAX_CHARS：页面「说明」输入框的上限（device_detail.html 的 maxlength 取它）；
#   REISSUE_TEXT_MAX_CHARS：服务端拼成「原因：说明」后入留痕的总上限。原因最长 4 字 + 「：」= 5 字，
#   150 + 5 = 155 < 200，正常从页面提交永远不会被截断；200 只兜住绕过页面直接发请求的超长内容。
REISSUE_DETAIL_MAX_CHARS = 150
REISSUE_TEXT_MAX_CHARS = 200

REVOKE_KIND_REISSUED = "reissued"   # 作废重发：设备照常在用，换新标签
REVOKE_KIND_RETIRED = "retired"     # 设备停用（报废）：令牌随设备一起作废，不再发新标签

TOKEN_NOTE_FIRST = "建档首发"
TOKEN_NOTE_REISSUE = "作废重发"
TOKEN_NOTE_RETIRE_PLACEHOLDER = "停用占位"  # 停用设备的 qr_token 换成谁都不知道的随机值，不下发、不打印
TOKEN_NOTE_BACKFILL = "旧库补登"


def _issue_unique_token(connection):
    """生成一个从未发出过的令牌。128 位随机数撞车概率可忽略，这里仍按留痕表查一遍，兑现「旧令牌永不复用」。"""
    while True:
        token = new_qr_token()
        if not connection.execute("SELECT 1 FROM qr_token_history WHERE token_hash=?",
                                  (qr_token_digest(token),)).fetchone():
            return token


def _record_token_issue(connection, device_id, token, actor, note, issued_at=None):
    """登记一个新发出的令牌，返回留痕行 id。"""
    cursor = connection.execute(
        "INSERT INTO qr_token_history(device_id, token_hash, token_hint, issued_at, issued_by, issue_note)"
        " VALUES (?,?,?,?,?,?)",
        (device_id, qr_token_digest(token), token[:TOKEN_HINT_LENGTH], issued_at or now_text(), actor, note))
    return cursor.lastrowid


def _revoke_current_tokens(connection, device_id, actor, kind, reason, revoked_at):
    """把设备名下尚未作废的令牌全部作废（正常情况下只有一个），返回被作废的留痕行。"""
    rows = connection.execute("SELECT * FROM qr_token_history WHERE device_id=? AND revoked_at IS NULL",
                              (device_id,)).fetchall()
    connection.execute(
        "UPDATE qr_token_history SET revoked_at=?, revoked_by=?, revoke_kind=?, revoke_reason=?"
        " WHERE device_id=? AND revoked_at IS NULL", (revoked_at, actor, kind, reason, device_id))
    return rows


def backfill_token_history(connection):
    """旧库升级（工单 #6 之前没有令牌留痕）：给每台设备的现行令牌补登一行；已停用设备补登为已作废。

    幂等：已登记过的令牌（按摘要）不重复登记。调用方负责提交事务。
    """
    for device in connection.execute("SELECT * FROM devices").fetchall():
        digest = qr_token_digest(device["qr_token"])
        if connection.execute("SELECT 1 FROM qr_token_history WHERE token_hash=?", (digest,)).fetchone():
            continue
        connection.execute(
            "INSERT INTO qr_token_history(device_id, token_hash, token_hint, issued_at, issued_by, issue_note,"
            " revoked_at, revoked_by, revoke_kind, revoke_reason) VALUES (?,?,?,?,?,?,?,?,?,?)",
            (device["id"], digest, device["qr_token"][:TOKEN_HINT_LENGTH], device["created_at"], "系统",
             TOKEN_NOTE_BACKFILL, device["retired_at"], device["retired_by"],
             REVOKE_KIND_RETIRED if device["retired_at"] else None, device["retire_reason"]))


def compose_reissue_reason(reason_choice, detail):
    """把页面上选的原因与补充说明拼成留痕文字；不合要求时抛 ValueError（提示文字给页面当场显示）。"""
    reason_choice = (reason_choice or "").strip()
    detail = (detail or "").strip()
    if reason_choice not in REISSUE_REASONS:
        raise ValueError("请选择作废原因（标签污损 / 标签遗失 / 设备转移 / 其他）")
    if reason_choice == "其他" and not detail:
        raise ValueError("原因选「其他」时请写明具体情况")
    # 原因与说明合计截到 REISSUE_TEXT_MAX_CHARS（200）字：留痕页单元格能完整显示，足够写清「哪张标签、怎么坏的」
    return (f"{reason_choice}：{detail}" if detail else reason_choice)[:REISSUE_TEXT_MAX_CHARS]


def reissue_qr_token(connection, device, actor, reason):
    """令牌作废重发（工单 #6 第 1 条），返回新令牌明文。调用方负责提交事务并重发采集端配置包。

    - 旧令牌在主系统即刻作废（写作废时刻），采集端随下一份配置包生效；
    - 新令牌必不与任何发出过的令牌重复（旧令牌永不复用）；
    - 全程留痕：谁、何时、原因、新旧令牌对应关系（qr_token_history + 操作留痕）。
    已停用（报废）的设备不能重发（停用是终态，令牌已随设备作废）。
    """
    if device["retired_at"]:
        raise ValueError("设备已停用（报废），不能再发新二维码")
    if not (reason or "").strip():
        raise ValueError("请填写作废原因")
    now = now_text()
    old_rows = _revoke_current_tokens(connection, device["id"], actor, REVOKE_KIND_REISSUED, reason, now)
    token = _issue_unique_token(connection)
    new_id = _record_token_issue(connection, device["id"], token, actor, TOKEN_NOTE_REISSUE, issued_at=now)
    for row in old_rows:
        connection.execute("UPDATE qr_token_history SET replaced_by_id=? WHERE id=?", (new_id, row["id"]))
    connection.execute("UPDATE devices SET qr_token=? WHERE id=?", (token, device["id"]))
    old_hints = "、".join(row["token_hint"] for row in old_rows) or "（无记录）"
    record_audit(connection, actor, "二维码令牌作废重发",
                 f"{device['code']} {device['name'] or ''}：旧令牌 {old_hints}… 作废 → 新令牌 {token[:TOKEN_HINT_LENGTH]}…"
                 f"（原因：{reason}）")
    return token


def token_history_of(connection, device_id):
    """某台设备的令牌留痕，新的在前（设备详情页展示用）。"""
    return connection.execute("SELECT * FROM qr_token_history WHERE device_id=? ORDER BY id DESC",
                              (device_id,)).fetchall()


def find_token_record(connection, token):
    """按令牌明文查留痕行（摆渡导入层判断「这是不是已作废的令牌」用），查不到返回 None。"""
    return connection.execute("SELECT * FROM qr_token_history WHERE token_hash=?",
                              (qr_token_digest(token),)).fetchone()


def shift_plan_names(shift_plan):
    """把 early,mid 显示成「早班、中班」。"""
    keys = (shift_plan or "").split(",")
    return "、".join(shift_name(key) for key in SHIFT_KEYS_IN_ORDER if key in keys) or "（无）"


# ---------------------------------------------------------------- 模板

def import_template(connection, name, items, actor, source=None):
    """不经核对页直接把一份点检项清单发布成模板的新版本（种子脚本与测试用），返回点检项数。

    网页上的 Excel 导入不走这里：先成草稿、在核对编辑页里确认后才发布（工单 #10 第 6 条，main/template_versions.py）。
    点检项按名称对位（同名项保留原编号，历史记录、采集端表单都按编号引用），本版没有的项停用不删；
    每次发布生成新版本并留痕（工单 #10 第 1 条）；要删的项上有未关闭异常事件时抛 TemplateChangeBlocked（第 4 条）。
    """
    from main.template_versions import SOURCE_DIRECT, publish_template_version
    publish_template_version(connection, name, items, actor, source or SOURCE_DIRECT)
    return len(items)


def find_template_id(connection, template_name):
    """按名称找模板：先精确匹配，再找「以该名称开头」的唯一模板（设备名单里常省略括注）。

    找不到或匹配到多个时返回 None，由调用方提示导入人。
    """
    if not template_name:
        return None
    exact = connection.execute("SELECT id FROM templates WHERE name=?", (template_name,)).fetchone()
    if exact:
        return exact["id"]
    candidates = connection.execute("SELECT id FROM templates WHERE name LIKE ? ESCAPE '\\'",
                                    (template_name.replace("%", "\\%").replace("_", "\\_") + "%",)).fetchall()
    return candidates[0]["id"] if len(candidates) == 1 else None


# ---------------------------------------------------------------- 设备

def create_or_update_device(connection, device, actor, effective_date):
    """新增设备或按编号更新设备基本信息。返回 (设备 id, 是否新增)。

    新设备：生成二维码令牌，写入初始应检班次（自建档当天生效，未给则三班全检）与初始状态。
    已有设备：值为 None 的字段表示「表里没有这一列」，一律不改；名称/事业部/班组/类别/模板有值才更新；
    应检班次与状态有值且与现行不同时，按 effective_date 走变更流程，不追溯。
    （v0 与本批初版都把「缺列」当成「重置为默认」，只为改名导入一次就会抹掉逐台细调过的班次、状态和班组。）
    """
    # 工单 #11 第 5 条：编号只在非报废设备里唯一。按编号只对位「在用档案」；该编号只剩报废档案时视为新设备另建档
    # （新 device_id，与旧档案完全隔离，旧档案的记录、事件、令牌留痕一概不动、不继承）
    existing = find_active_device_by_code(connection, device["code"])
    if device.get("team"):
        connection.execute("INSERT OR IGNORE INTO teams(name, division) VALUES (?,?)",
                           (device["team"], device.get("division") or existing["division"]))
    if existing is None:
        created_at = now_text()
        token = _issue_unique_token(connection)
        cursor = connection.execute(
            "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at)"
            " VALUES (?,?,?,?,?,?,?,?)",
            (device["code"], device.get("name") or "", device["division"], device.get("team") or "", device.get("category") or "",
             device.get("template_id"), token, created_at))
        device_id = cursor.lastrowid
        _record_token_issue(connection, device_id, token, actor, TOKEN_NOTE_FIRST, issued_at=created_at)
        record_binding(connection, device_id, device.get("template_id"), None, actor, "建档绑定", created_at)
        connection.execute(
            "INSERT INTO device_shift_plans(device_id, shift_plan, effective_date, previous_plan, changed_by, changed_at, note)"
            " VALUES (?,?,?,?,?,?,?)",
            (device_id, device.get("shift_plan") or ALL_SHIFT_KEYS_TEXT, created_at[:10], None, actor, created_at, "建档"))
        if (device.get("status") or DEVICE_STATUS_IN_USE) != DEVICE_STATUS_IN_USE:
            set_device_status(connection, device_id, device["status"], date.fromisoformat(created_at[:10]), actor, "建档时状态")
        retired_namesakes = connection.execute("SELECT id FROM devices WHERE code=? AND id<>? AND retired_at IS NOT NULL",
                                               (device["code"], device_id)).fetchall()
        reuse_note = (f"（复用已报废设备的编号，新建独立档案 device_id={device_id}；旧档案 device_id="
                      f"{'、'.join(str(row['id']) for row in retired_namesakes)} 保留不动）" if retired_namesakes else "")
        record_audit(connection, actor, "新增设备", f"{device['code']} {device.get('name') or ''}{reuse_note}")
        return device_id, True
    new_division = device.get("division") or existing["division"]
    new_team = existing["team"] if device.get("team") is None else device.get("team")
    if new_division != existing["division"]:
        # 换事业部即调拨：留调拨记录（工单 #4 第 8 条），已有记录的归属是固化的，不随之改变
        record_transfer(connection, existing, new_division, new_team or "", actor, "设备名单导入")
    if device.get("template_id") is not None and device["template_id"] != existing["template_id"]:
        # 设备换绑模板留痕（工单 #10 第 1 条）：换绑之后的班次按新模板，之前的记录仍按各自固化的版本解释
        record_binding(connection, existing["id"], device["template_id"], existing["template_id"], actor, "设备名单导入")
    connection.execute(
        "UPDATE devices SET name=COALESCE(?, name), division=COALESCE(?, division), team=COALESCE(?, team),"
        " category=COALESCE(?, category), template_id=COALESCE(?, template_id) WHERE id=?",
        (device.get("name"), device.get("division"), device.get("team"), device.get("category"),
         device.get("template_id"), existing["id"]))
    if device.get("shift_plan") and device["shift_plan"] != current_shift_plan(connection, existing["id"], effective_date):
        change_shift_plan(connection, existing["id"], device["shift_plan"], effective_date, actor, "设备名单导入")
    if device.get("status") and device["status"] != device_status_on(connection, existing["id"], effective_date):
        set_device_status(connection, existing["id"], device["status"], effective_date, actor, "设备名单导入")
    record_audit(connection, actor, "更新设备", f"{device['code']} {device.get('name') or existing['name']}")
    return existing["id"], False


def find_active_device_by_code(connection, code):
    """按编号找【非报废】设备（工单 #11 第 5 条：编号只在非报废设备里唯一，报废档案不参与按编号对位）。没有返回 None。"""
    return connection.execute("SELECT * FROM devices WHERE code=? AND retired_at IS NULL", (code,)).fetchone()


def retired_devices_with_code(connection, code):
    """同编号的报废档案（新设备复用编号时页面上提示「新旧档案隔离」用），新的在前。"""
    return connection.execute("SELECT * FROM devices WHERE code=? AND retired_at IS NOT NULL ORDER BY id DESC",
                              (code,)).fetchall()


TOKEN_NOTE_RESTORE = "停用恢复重发"
RESTORE_REASON_MAX_CHARS = 200   # 恢复原因与停用原因同一上限（设备详情页单元格完整显示）


def restore_device(connection, device, actor, reason, today):
    """停用（报废）设备的恢复入口（工单 #11 第 7 条，#4 评审顺手项：防误停用无救），返回新令牌明文。

    - 只有已停用的设备能恢复；同编号已被另一台在用设备复用时拒绝（编号复用后两份档案各自独立，见第 5 条）；
    - 状态自 today 起改回在用（当天生效口径同工单 #4 第 1 条：今天尚未出结论的班次立即应检，已出结论的不追溯）；
    - 重新生成二维码令牌：停用时的令牌与占位令牌都已作废、永不复用，恢复必须发新令牌、打新标签；
    - 留痕：device_restorations 记下恢复前的停用信息与恢复原因，令牌留痕记「停用恢复重发」，另写操作留痕。
    调用方负责提交事务并重发采集端配置包。
    """
    reason = (reason or "").strip()[:RESTORE_REASON_MAX_CHARS]
    if not device["retired_at"]:
        raise ValueError("设备没有停用，不需要恢复")
    if not reason:
        raise ValueError("请填写恢复原因（如「误停用」）")
    holder = find_active_device_by_code(connection, device["code"])
    if holder is not None:
        raise ValueError(f"编号 {device['code']} 已由另一台在用设备（device_id={holder['id']}）使用，不能恢复成同编号；"
                         f"如确需恢复，请先处理那台设备的编号")
    set_device_status(connection, device["id"], DEVICE_STATUS_IN_USE, today, actor, f"停用恢复：{reason}")
    now = now_text()
    token = _issue_unique_token(connection)
    _record_token_issue(connection, device["id"], token, actor, TOKEN_NOTE_RESTORE, issued_at=now)
    connection.execute("UPDATE devices SET retired_at=NULL, retired_by=NULL, retire_reason=NULL, qr_token=? WHERE id=?",
                       (token, device["id"]))
    connection.execute(
        "INSERT INTO device_restorations(device_id, previous_retired_at, previous_retired_by, previous_retire_reason,"
        " reason, restored_by, restored_at, new_token_hint) VALUES (?,?,?,?,?,?,?,?)",
        (device["id"], device["retired_at"], device["retired_by"], device["retire_reason"], reason, actor, now,
         token[:TOKEN_HINT_LENGTH]))
    record_audit(connection, actor, "停用设备恢复",
                 f"{device['code']} {device['name'] or ''}（device_id={device['id']}）自 {today} 起恢复在用，"
                 f"重新生成二维码令牌 {token[:TOKEN_HINT_LENGTH]}…（原停用于 {device['retired_at'][:16]}：{device['retire_reason']}）"
                 f"；恢复原因：{reason}")
    return token


def retire_device(connection, device, first_day, actor, reason):
    """停用（报废）设备（工单 #4 第 8 条）：只许停用、不许物理删除——档案与全部历史记录保留。

    - 自 first_day 起状态为「报废」（终态，按非在用免检；当天生效口径同第 1 条）；
    - 二维码令牌立即作废：换成一个谁都不知道的新随机值，且停用设备不再下发到采集端，旧标签扫码即「二维码无效」；
    - 未关闭的异常事件须由调用方先按设备员的选择处置（main/abnormal_events.handle_open_events_on_stop，第 6 条③）。
    """
    set_device_status(connection, device["id"], DEVICE_STATUS_RETIRED, first_day, actor, f"停用（报废）：{reason}")
    now = now_text()
    # 令牌留痕（工单 #6）：现行令牌记为随停用作废；占位令牌也登记并当即作废，保证 devices.qr_token 的每个值都有留痕
    _revoke_current_tokens(connection, device["id"], actor, REVOKE_KIND_RETIRED, f"设备停用（报废）：{reason}", now)
    placeholder = _issue_unique_token(connection)
    placeholder_id = _record_token_issue(connection, device["id"], placeholder, actor, TOKEN_NOTE_RETIRE_PLACEHOLDER,
                                         issued_at=now)
    connection.execute("UPDATE qr_token_history SET revoked_at=?, revoked_by=?, revoke_kind=?, revoke_reason=? WHERE id=?",
                       (now, actor, REVOKE_KIND_RETIRED, "停用占位，从未下发", placeholder_id))
    connection.execute("UPDATE devices SET retired_at=?, retired_by=?, retire_reason=?, qr_token=? WHERE id=?",
                       (now, actor, reason, placeholder, device["id"]))
    record_audit(connection, actor, "设备停用（报废）", f"{device['code']} 自 {first_day} 起停用，二维码令牌已作废：{reason}")


def record_transfer(connection, device, to_division, to_team, actor, reason):
    """登记一次调拨（工单 #4 第 8 条）。点检记录、漏检、异常事件在生成时已固化归属，统计不会回溯漂移；
    调拨后新事业部默认只看调拨之后的记录，调拨前的历史要管理员在设备详情页显式授权。"""
    connection.execute(
        "INSERT INTO device_transfers(device_id, from_division, from_team, to_division, to_team, transferred_at,"
        " transferred_by, reason) VALUES (?,?,?,?,?,?,?,?)",
        (device["id"], device["division"], device["team"] or "", to_division, to_team, now_text(), actor, reason))
    record_audit(connection, actor, "设备调拨", f"{device['code']}：{device['division']}/{device['team'] or '无班组'} → "
                                             f"{to_division}/{to_team or '无班组'}（{reason}）")


def transfer_device(connection, device, to_division, to_team, actor, reason):
    """调拨到另一个事业部（设备部门/管理员操作）。"""
    record_transfer(connection, device, to_division, to_team, actor, reason)
    if to_team:
        connection.execute("INSERT OR IGNORE INTO teams(name, division) VALUES (?,?)", (to_team, to_division))
    connection.execute("UPDATE devices SET division=?, team=? WHERE id=?", (to_division, to_team, device["id"]))


# ---------------------------------------------------------------- 应检班次（需求§9）

def shift_plan_on(connection, device_id, day):
    """某天生效的应检班次；建档日之前没有计划，返回空串（不算应检）。"""
    row = connection.execute(
        "SELECT shift_plan FROM device_shift_plans WHERE device_id=? AND effective_date<=? "
        "ORDER BY effective_date DESC, id DESC LIMIT 1", (device_id, str(day))).fetchone()
    return row["shift_plan"] if row else ""


def current_shift_plan(connection, device_id, today):
    return shift_plan_on(connection, device_id, today)


def pending_shift_plan(connection, device_id, today):
    """已登记、尚未到生效日的班次变更（页面提示用），没有返回 None。"""
    return connection.execute(
        "SELECT * FROM device_shift_plans WHERE device_id=? AND effective_date>? ORDER BY effective_date, id DESC LIMIT 1",
        (device_id, str(today))).fetchone()


def change_shift_plan(connection, device_id, new_plan, effective_date, actor, note):
    """登记一次应检班次变更。

    需求§9：变更留痕（谁、何时、改前改后），且不追溯改写已生成的漏检统计。
    做法：不改原记录，而是追加一条带生效日与登记时刻的计划；判定某天某班是否应检时取「生效日 ≤ 该天、
    且在该班出结论之前已登记」的最新一条（工单 #4 第 1 条：当天生效只作用于当天尚未出结论的班次）。
    同一设备同一生效日重复设置时，以最后一次为准（id 更大的那条）。
    """
    previous = shift_plan_on(connection, device_id, effective_date)
    connection.execute(
        "INSERT INTO device_shift_plans(device_id, shift_plan, effective_date, previous_plan, changed_by, changed_at, note)"
        " VALUES (?,?,?,?,?,?,?)",
        (device_id, new_plan, str(effective_date), previous, actor, now_text(), note))
    record_audit(connection, actor, "改应检班次",
                 f"设备 {device_id}：{shift_plan_names(previous)} → {shift_plan_names(new_plan)}，{effective_date} 起生效（{note}）")


# ---------------------------------------------------------------- 设备状态（需求§8①）

def device_status_on(connection, device_id, day):
    """某天的设备状态：落在某个闲置/封存/停运区间内返回该状态，否则为在用。"""
    row = connection.execute(
        "SELECT status FROM device_status_periods WHERE device_id=? AND first_day<=? "
        "AND (last_day IS NULL OR last_day>=?) ORDER BY first_day DESC, id DESC LIMIT 1",
        (device_id, str(day), str(day))).fetchone()
    return row["status"] if row else DEVICE_STATUS_IN_USE


def confirm_exemption_end(connection, period, actor):
    """到期提醒里的「按期恢复在用（确认）」（工单 #12 第 10 条）：止期不变，记下谁何时确认过，工作台不再提醒。
    调用方负责提交事务。"""
    connection.execute("UPDATE device_status_periods SET end_confirmed_by=?, end_confirmed_at=? WHERE id=?",
                       (actor, now_text(), period["id"]))
    record_audit(connection, actor, "确认免检按期结束",
                 f"设备 {period['device_id']}：{period['status']}区间 {period['first_day']}–{period['last_day']} "
                 f"按期结束，{date.fromisoformat(period['last_day']) + timedelta(days=1)} 起恢复点检")


def extend_exemption(connection, period, days, actor):
    """到期提醒里的「一键延期」（工单 #12 第 10 条）：把还没结束的免检区间止期往后推 days 天。

    只动未来：止期本就不早于今天，延长部分全在今天之后，已出结论的班次不受影响（需求§8①「状态变更留痕」、
    工单 #4 第 1 条不追溯）；设定当时的止期 planned_last_day 一并更新（它是「当前这次设定」的止期）。
    延期后清掉「已确认」，到新止期前 24 小时再提醒。返回新止期。调用方负责提交事务并重发配置包（扫码页显示起止期）。
    """
    old_last = date.fromisoformat(period["last_day"])
    new_last = old_last + timedelta(days=days)
    connection.execute("UPDATE device_status_periods SET last_day=?, planned_last_day=?, end_confirmed_by=NULL, "
                       "end_confirmed_at=NULL WHERE id=?", (str(new_last), str(new_last), period["id"]))
    record_audit(connection, actor, "免检一键延期",
                 f"设备 {period['device_id']}：{period['status']}区间止期 {old_last} → {new_last}（延 {days} 天）")
    return new_last


def set_device_status(connection, device_id, status, first_day, actor, note, last_day=None):
    """设定设备长期状态。

    需求§8①：闲置/封存/停运由设备员设定并给起止期，期间自动免检、不进漏检名单；状态变更留痕；
    恢复使用时改回在用即恢复点检。做法：
      - 设为闲置/封存/停运：先把尚未结束的区间在 first_day 前一天收口，再新开区间 [first_day, last_day]（止期可空）；
      - 改回在用：把尚未结束的区间在 first_day 前一天收口。
    历史区间不删除，过去的漏检统计不会因今天改状态而变化（v0 直接改设备当前状态，会把过去的漏检一并抹掉）。
    """
    day_before = str(first_day - timedelta(days=1))
    connection.execute(
        "UPDATE device_status_periods SET last_day=?, closed_by=?, closed_at=? "
        "WHERE device_id=? AND (last_day IS NULL OR last_day>=?) AND first_day<=?",
        (day_before, actor, now_text(), device_id, str(first_day), str(first_day)))
    # 起始日晚于 first_day 的未来区间被新设定覆盖，作废（保留记录，止期设成起始前一天表示从未生效）
    connection.execute(
        "UPDATE device_status_periods SET last_day=date(first_day, '-1 day'), closed_by=?, closed_at=? "
        "WHERE device_id=? AND first_day>?",
        (actor, now_text(), device_id, str(first_day)))
    if status in DEVICE_EXEMPT_STATUSES or status == DEVICE_STATUS_RETIRED:
        # planned_last_day 记下设定当时的止期：日后被收口时，已出结论的班次仍按当时的止期判定（工单 #4 第 1 条）
        last_text = str(last_day) if last_day else None
        connection.execute(
            "INSERT INTO device_status_periods(device_id, status, first_day, last_day, planned_last_day, set_by, set_at,"
            " note) VALUES (?,?,?,?,?,?,?,?)",
            (device_id, status, str(first_day), last_text, last_text, actor, now_text(), note))
    record_audit(connection, actor, "改设备状态",
                 f"设备 {device_id}：自 {first_day} 起 {status}{('，至 ' + str(last_day)) if last_day else ''}（{note}）")
