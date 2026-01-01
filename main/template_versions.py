# -*- coding: utf-8 -*-
"""点检模板版本化（工单 #10，主系统，内网）。

在双端架构里的位置：模板只在主系统维护。这里负责「模板怎么改、改了留什么痕、历史记录按哪一版解释」：
  - 发布：Excel 导入与在线编辑都先成草稿（template_drafts），在核对编辑页里逐项核对、边看手机预览边改，
    确认后才发布成新版本（工单 #10 第 6 条）；发布即生效，再经配置包下发到采集端（main/config_publish.py）；
  - 版本：每次发布生成一行 template_versions——版本号、发布人、发布时刻、全部点检项定义快照、与上一版的差异；
    历史版本只读可查，不许改（工单 #10 第 1 条）；
  - 设备换绑模板同样留痕（device_template_bindings）；
  - 固化：每条点检记录固化填写时所用的模板版本号，各项当时的标准、阈值与判定结果落在 submission_items 里，
    查询、导出、汇总包都读固化值，不按现行模板重算（工单 #10 第 2 条，main/ferry_import.py、main/corrections.py）；
  - 删项护栏：新版本删掉某个点检项时，若有设备该项的异常事件还没关闭，拒绝发布并列出这些事件，
    须先人工关闭（「异常事件」页，设备部门/事业部设备员）或迁移到同模板另一项（管理员在核对页操作），
    不许带着打开的事件删项（工单 #10 第 4 条）；
  - 时间线：点检月矩阵按「当时生效的版本」判断某天某班有没有某一项，没有的格子灰显「当时无此项」
    （工单 #10 第 3 条，main/reporting.py）。

点检项编号的口径：同一模板内按「点检项名称」对位——同名项沿用原编号（历史记录、采集端表单都按编号引用）；
核对编辑页里改名的项带着原编号，改名不算删项；新版本里没有的项置 active=0，不物理删除。
"""
import json
from datetime import datetime

from common.business_calendar import FACTORY_TIMEZONE, to_factory_time
from common.item_rules import FILL_KIND_CHECK, FILL_KIND_NAMES, FILL_KIND_NUMERIC, FILL_KINDS, range_text
from main.database import now_text, record_audit

# 版本来源
SOURCE_EXCEL = "Excel 导入"
SOURCE_EDIT = "核对编辑"
SOURCE_DIRECT = "直接发布"        # 种子脚本、测试等不经核对页的程序化发布
SOURCE_BACKFILL = "旧库补登"
# 草稿来源：Excel 导入（SOURCE_EXCEL）或以现行版本为底在线修改
DRAFT_SOURCE_CURRENT = "编辑现行版本"

# 旧库升级补登 v1 的生效时刻：「版本化之前就在用」——比任何真实班次都早，矩阵与固化都把它当作一直生效
VERSIONING_EPOCH = datetime(2000, 1, 1, tzinfo=FACTORY_TIMEZONE).isoformat()

# 草稿状态
DRAFT_OPEN, DRAFT_PUBLISHED, DRAFT_DISCARDED = "draft", "published", "discarded"

# 版本快照里每个点检项保存的字段（采集端配置包、核对页、固化都用同一套）
# safety_critical：关键安全项（工单 #12 第 2 条）——采集页「本组全部正常」不覆盖这类项，操作者须逐项点选
ITEM_FIELDS = ("id", "seq", "part", "name", "standard", "method", "fill_kind", "range_low", "range_high",
               "low_inclusive", "high_inclusive", "range_unit", "required", "safety_critical")
# 点检项文字字段的长度上限（核对页输入框同口径；防止一次粘贴把整段说明塞进点检项）
ITEM_TEXT_LIMITS = {"part": 50, "name": 100, "standard": 300, "method": 100, "range_unit": 20}


class DraftProblem(ValueError):
    """草稿内容不合规（名称空、重名、范围上下限颠倒等），message 直接展示给管理员。"""


class TemplateChangeBlocked(Exception):
    """新版本要删的点检项上还有未关闭的异常事件（工单 #10 第 4 条）。events：挡住发布的事件行。"""

    def __init__(self, events):
        super().__init__(f"有 {len(events)} 条未关闭的异常事件挂在要删除的点检项上")
        self.events = events


# ---------------------------------------------------------------- 点检项定义的规整

def _number_or_none(value, label, item_name):
    if value is None or (isinstance(value, str) and not value.strip()):
        return None
    try:
        number = float(value)
    except (TypeError, ValueError):
        raise DraftProblem(f"「{item_name}」的{label}「{value}」不是数字")
    return int(number) if number.is_integer() else number


def normalize_item(raw):
    """把草稿里的一项规整成标准定义（校验并截断），不合规抛 DraftProblem。"""
    name = str(raw.get("name") or "").strip()[:ITEM_TEXT_LIMITS["name"]]
    if not name:
        raise DraftProblem("有点检项没填名称")
    fill_kind = raw.get("fill_kind")
    if fill_kind not in FILL_KINDS:
        raise DraftProblem(f"「{name}」的填法不对（只能是 {'/'.join(FILL_KIND_NAMES.values())}）")
    item = {"item_id": raw.get("item_id") if isinstance(raw.get("item_id"), int) else None, "name": name,
            "fill_kind": fill_kind, "required": bool(raw.get("required")),
            "safety_critical": bool(raw.get("safety_critical")),
            "range_source": str(raw.get("range_source") or "")[:100]}
    for field in ("part", "standard", "method", "range_unit"):
        item[field] = str(raw.get(field) or "").strip()[:ITEM_TEXT_LIMITS[field]]
    if fill_kind == FILL_KIND_NUMERIC:
        item["range_low"] = _number_or_none(raw.get("range_low"), "下限", name)
        item["range_high"] = _number_or_none(raw.get("range_high"), "上限", name)
        if item["range_low"] is not None and item["range_high"] is not None and item["range_low"] > item["range_high"]:
            raise DraftProblem(f"「{name}」的下限大于上限")
        item["low_inclusive"] = bool(raw.get("low_inclusive", True))
        item["high_inclusive"] = bool(raw.get("high_inclusive", True))
        if item["range_low"] is not None and item["range_low"] == item["range_high"] \
                and not (item["low_inclusive"] and item["high_inclusive"]):
            raise DraftProblem(f"「{name}」的上下限相同却不含边界，任何值都会判异常")
    else:
        # 打勾/文字项没有数值范围：文字项不从文字里判异常（工单 #10 第 5 条），清空免得误用
        item.update({"range_low": None, "range_high": None, "low_inclusive": True, "high_inclusive": True,
                     "range_unit": ""})
    if fill_kind == FILL_KIND_CHECK:
        item["required"] = False   # 打勾项的正常/异常开关本身就必选，「必填」只对数值/文字项（要填值）有意义
    return item


def normalize_items(raw_items):
    """规整一整张草稿：逐项校验、检查重名，序号按列表顺序重排为 1、2、3…"""
    if not raw_items:
        raise DraftProblem("模板里至少要有一个点检项")
    items = [normalize_item(raw) for raw in raw_items]
    names = [item["name"] for item in items]
    duplicated = sorted({name for name in names if names.count(name) > 1})
    if duplicated:
        raise DraftProblem(f"点检项目名称重复：{'、'.join(duplicated)}")
    ids = [item["item_id"] for item in items if item["item_id"] is not None]
    if len(ids) != len(set(ids)):
        raise DraftProblem("同一个原点检项出现了两次，请删掉多余的一行")
    for seq, item in enumerate(items, start=1):
        item["seq"] = seq
    return items


def item_definition(row):
    """取一个点检项的标准定义 dict（库行或 dict 都行），快照与配置包用。"""
    keys = row.keys()
    return {field: (row[field] if field in keys else None) for field in ITEM_FIELDS}


# ---------------------------------------------------------------- 发布新版本

def active_items(connection, template_id):
    return connection.execute("SELECT * FROM template_items WHERE template_id=? AND active=1 ORDER BY seq",
                              (template_id,)).fetchall()


def _plan_item_ids(connection, template_id, items):
    """给草稿里每一项定下点检项编号：带原编号的沿用（改名也保留），否则按名称对位已有项，都没有就新增。
    返回 [(编号或 None, 项)]，不写库。"""
    if template_id is None:
        return [(None, item) for item in items]
    existing = {row["id"]: row for row in connection.execute(
        "SELECT * FROM template_items WHERE template_id=?", (template_id,))}
    by_name = {row["name"]: row["id"] for row in existing.values()}
    planned, taken = [], set()
    for item in items:
        item_id = item["item_id"] if item["item_id"] in existing else None
        if item_id is None:
            item_id = by_name.get(item["name"])
        if item_id is not None and item_id in taken:
            item_id = None
        if item_id is not None:
            taken.add(item_id)
        planned.append((item_id, item))
    # 改名撞上同模板里另一个（停用的或本版没用到的）项的名称：库里名称唯一，请管理员换个名称或直接用原名恢复
    for item_id, item in planned:
        holder = by_name.get(item["name"])
        if holder is not None and holder != item_id and holder not in taken:
            raise DraftProblem(f"「{item['name']}」与该模板以前用过的点检项重名：要恢复那一项请删掉本行的原编号关联"
                               f"（重新导入时按名称自动对位），或换个名称")
    return planned


def blocking_open_events(connection, template_id, kept_ids):
    """新版本要删的项（现行在用、但新版本里没有）上还没关闭的异常事件（工单 #10 第 4 条）。"""
    if template_id is None:
        return []
    removed = [row["id"] for row in active_items(connection, template_id) if row["id"] not in kept_ids]
    if not removed:
        return []
    marks = ",".join("?" * len(removed))
    return connection.execute(
        f"SELECT e.*, d.code AS device_code, d.name AS device_name FROM abnormal_events e "
        f"JOIN devices d ON d.id=e.device_id WHERE e.state='open' AND e.item_id IN ({marks}) "
        f"ORDER BY d.code, e.opened_at", removed).fetchall()


def publish_template_version(connection, name, raw_items, actor, source, template_id=None, base_version=None):
    """发布一个新版本（新模板即 v1）。返回 (模板 id, 版本号, 变更摘要)。

    - 草稿先规整校验（DraftProblem）；
    - base_version 给了且模板现行版本已不是它（别人在你核对期间发布过）：拒绝，请重新起草核对；
    - 要删的项上有未关闭的异常事件：抛 TemplateChangeBlocked，库里什么都不改（工单 #10 第 4 条）；
    - 点检项按 _plan_item_ids 定编号写入 template_items，本版没有的项置停用；
    - 写版本快照、变更摘要、留痕。调用方负责提交事务并重发采集端配置包。
    """
    items = normalize_items(raw_items)
    if template_id is None:
        row = connection.execute("SELECT id FROM templates WHERE name=?", (name,)).fetchone()
        template_id = row["id"] if row else None
    template = connection.execute("SELECT * FROM templates WHERE id=?", (template_id,)).fetchone() \
        if template_id is not None else None
    if template is not None and base_version is not None and (template["current_version"] or 0) != base_version:
        raise DraftProblem(f"在你核对期间，模板「{template['name']}」已被发布成 v{template['current_version']}；"
                           f"请放弃本草稿，按现行版本重新起草后再核对")
    planned = _plan_item_ids(connection, template_id, items)
    events = blocking_open_events(connection, template_id, {item_id for item_id, _ in planned if item_id})
    if events:
        raise TemplateChangeBlocked(events)

    moment = now_text()
    if template is None:
        template_id = connection.execute("INSERT INTO templates(name, imported_at) VALUES (?,?)",
                                         (name, moment)).lastrowid
    previous = latest_version(connection, template_id)
    connection.execute("UPDATE template_items SET active=0 WHERE template_id=?", (template_id,))
    values = ("seq", "part", "name", "standard", "method", "fill_kind", "range_low", "range_high", "low_inclusive",
              "high_inclusive", "range_unit", "required", "safety_critical")
    for item_id, item in planned:
        row = tuple(int(item[key]) if isinstance(item[key], bool) else item[key] for key in values)
        if item_id is None:
            connection.execute(f"INSERT INTO template_items(template_id, {', '.join(values)}, active) "
                               f"VALUES (?, {', '.join('?' * len(values))}, 1)", (template_id,) + row)
        else:
            connection.execute(f"UPDATE template_items SET {', '.join(f'{key}=?' for key in values)}, active=1 "
                               f"WHERE id=?", row + (item_id,))
    snapshot = [item_definition(row) for row in active_items(connection, template_id)]
    version_no = (previous["version_no"] if previous else 0) + 1
    summary = change_summary(json.loads(previous["items_json"]) if previous else None, snapshot)
    connection.execute(
        "INSERT INTO template_versions(template_id, version_no, items_json, effective_at, created_by, created_at,"
        " source, change_summary) VALUES (?,?,?,?,?,?,?,?)",
        (template_id, version_no, json.dumps(snapshot, ensure_ascii=False), moment, actor, moment, source, summary))
    connection.execute("UPDATE templates SET current_version=?, imported_at=? WHERE id=?",
                       (version_no, moment, template_id))
    record_audit(connection, actor, "发布点检模板版本",
                 f"{name} v{version_no}（{len(snapshot)} 项，{source}）：{summary.replace(chr(10), '；')}")
    return template_id, version_no, summary


def _describe_item(item):
    text = FILL_KIND_NAMES.get(item["fill_kind"], item["fill_kind"])
    if item["fill_kind"] == FILL_KIND_NUMERIC and range_text(item):
        text += f" {range_text(item)}"
    if item.get("required"):
        text += " 必填"
    if item.get("safety_critical"):
        text += " 关键安全项"
    return f"{text}；标准：{item.get('standard') or '—'}"


def change_summary(before, after):
    """两版点检项的差异（按编号对位），一行一条。before 为 None 表示首版。"""
    if before is None:
        return f"首版，共 {len(after)} 项"
    old = {item["id"]: item for item in before}
    new = {item["id"]: item for item in after}
    lines = [f"新增「{item['name']}」（{_describe_item(item)}）" for item in after if item["id"] not in old]
    lines += [f"删除「{item['name']}」" for item in before if item["id"] not in new]
    for item in after:
        was = old.get(item["id"])
        if was is None:
            continue
        if was["name"] != item["name"]:
            lines.append(f"改名「{was['name']}」→「{item['name']}」")
        if _describe_item(was) != _describe_item(item) or was.get("part") != item.get("part") \
                or was.get("method") != item.get("method"):
            lines.append(f"改动「{item['name']}」：{_describe_item(was)} → {_describe_item(item)}")
    if [item["id"] for item in before if item["id"] in new] != [item["id"] for item in after if item["id"] in old]:
        lines.append("调整了排序")
    return "\n".join(lines) or "内容无变化（重新发布）"


# ---------------------------------------------------------------- 版本查询

def latest_version(connection, template_id):
    return connection.execute("SELECT * FROM template_versions WHERE template_id=? ORDER BY version_no DESC LIMIT 1",
                              (template_id,)).fetchone()


def version_rows(connection, template_id):
    return connection.execute("SELECT * FROM template_versions WHERE template_id=? ORDER BY version_no DESC",
                              (template_id,)).fetchall()


def version_items(version_row):
    """版本快照里的点检项列表（只读）。"""
    return json.loads(version_row["items_json"]) if version_row else []


# ---------------------------------------------------------------- 草稿（核对编辑页）

def create_draft(connection, name, items, actor, source, template_id=None):
    """新建草稿，返回草稿 id。导入同名模板时挂到已有模板上，逐项按名称对上原编号（核对页显示「沿用/新增」）。"""
    name = (name or "").strip()[:100]
    if not name:
        raise DraftProblem("模板名称不能为空")
    if template_id is None:
        row = connection.execute("SELECT id FROM templates WHERE name=?", (name,)).fetchone()
        template_id = row["id"] if row else None
    base_version = None
    by_name = {}
    if template_id is not None:
        template = connection.execute("SELECT * FROM templates WHERE id=?", (template_id,)).fetchone()
        base_version = template["current_version"]
        by_name = {row["name"]: row["id"] for row in active_items(connection, template_id)}
    drafted = []
    for item in items:
        entry = {key: item.get(key) for key in ("part", "name", "standard", "method", "fill_kind", "range_low",
                                                 "range_high", "range_unit", "range_source")}
        entry["low_inclusive"] = bool(item.get("low_inclusive", True))
        entry["high_inclusive"] = bool(item.get("high_inclusive", True))
        entry["required"] = bool(item.get("required", False))
        entry["safety_critical"] = bool(item.get("safety_critical", False))
        entry["item_id"] = item.get("item_id") if isinstance(item.get("item_id"), int) else by_name.get(item.get("name"))
        drafted.append(entry)
    moment = now_text()
    draft_id = connection.execute(
        "INSERT INTO template_drafts(template_name, template_id, base_version, items_json, source, created_by,"
        " created_at, updated_at) VALUES (?,?,?,?,?,?,?,?)",
        (name, template_id, base_version, json.dumps(drafted, ensure_ascii=False), source, actor, moment,
         moment)).lastrowid
    record_audit(connection, actor, "起草点检模板", f"{name}（{source}，{len(drafted)} 项，草稿 #{draft_id}）")
    return draft_id


def draft_from_current(connection, template_id, actor):
    """以模板现行版本为底起草（在线修改模板）。"""
    template = connection.execute("SELECT * FROM templates WHERE id=?", (template_id,)).fetchone()
    if template is None:
        raise DraftProblem("模板不存在")
    items = []
    for row in active_items(connection, template_id):
        item = item_definition(row)
        item["item_id"] = item.pop("id")
        items.append(item)
    return create_draft(connection, template["name"], items, actor, DRAFT_SOURCE_CURRENT, template_id=template_id)


def load_draft(connection, draft_id):
    row = connection.execute("SELECT * FROM template_drafts WHERE id=?", (draft_id,)).fetchone()
    return row, (json.loads(row["items_json"]) if row else [])


def save_draft_items(connection, draft_id, items):
    connection.execute("UPDATE template_drafts SET items_json=?, updated_at=? WHERE id=?",
                       (json.dumps(items, ensure_ascii=False), now_text(), draft_id))


def publish_draft(connection, draft_id, actor):
    """草稿发布成新版本（工单 #10 第 6 条：确认后才发布生效）。返回 (模板 id, 版本号, 变更摘要)。"""
    draft, items = load_draft(connection, draft_id)
    if draft is None or draft["state"] != DRAFT_OPEN:
        raise DraftProblem("草稿不存在或已发布/放弃")
    source = SOURCE_EXCEL if draft["source"] == SOURCE_EXCEL else SOURCE_EDIT
    template_id, version_no, summary = publish_template_version(
        connection, draft["template_name"], items, actor, source, template_id=draft["template_id"],
        base_version=draft["base_version"] if draft["template_id"] is not None else None)
    connection.execute("UPDATE template_drafts SET state=?, published_version=?, template_id=?, updated_at=? "
                       "WHERE id=?", (DRAFT_PUBLISHED, version_no, template_id, now_text(), draft_id))
    return template_id, version_no, summary


def discard_draft(connection, draft_id, actor):
    draft, _ = load_draft(connection, draft_id)
    if draft is None or draft["state"] != DRAFT_OPEN:
        return False
    connection.execute("UPDATE template_drafts SET state=?, updated_at=? WHERE id=?",
                       (DRAFT_DISCARDED, now_text(), draft_id))
    record_audit(connection, actor, "放弃点检模板草稿", f"{draft['template_name']}（草稿 #{draft_id}）")
    return True


# ---------------------------------------------------------------- 设备换绑模板留痕

def record_binding(connection, device_id, template_id, previous_template_id, actor, note, changed_at=None):
    """设备绑定模板变更留痕（建档首绑也记一行）。模板没变不记。"""
    if template_id == previous_template_id:
        return
    connection.execute("INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by,"
                       " changed_at, note) VALUES (?,?,?,?,?,?)",
                       (device_id, template_id, previous_template_id, actor, changed_at or now_text(), note))


def binding_history(connection, device_id):
    return connection.execute(
        "SELECT b.*, t.name AS template_name, p.name AS previous_template_name FROM device_template_bindings b "
        "LEFT JOIN templates t ON t.id=b.template_id LEFT JOIN templates p ON p.id=b.previous_template_id "
        "WHERE b.device_id=? ORDER BY b.changed_at DESC, b.id DESC", (device_id,)).fetchall()


# ---------------------------------------------------------------- 删项前迁移异常事件（工单 #10 第 4 条）

def migrate_item_events(connection, event, to_item_id, actor, reason):
    """把「要删的点检项」上一条未关闭的异常事件迁移到同模板另一项（工单 #10 第 4 条），返回接续事件的 id。

    口径：
      - 原事件标 retracted（留档不计，不进清单与统计，避免与接续事件重复计数），迁移留痕；
      - 目标项的事件链里插入一次「异常」观察：时刻 = 原事件的开始时刻，并且「钉住」到迁移时刻——
        迁移时刻之前目标项自己的「正常」观察不会关掉它（迁移前两项是分开点检的，目标项正常不代表原项恢复）；
        迁移之后目标项点检恢复正常，或设备员人工关闭，才关闭（main/abnormal_events.py 读本表）；
      - 接续事件开始时刻不变，持续时长从原事件开始算起不断开；ERP 单号、争议保留随之带过去；
      - 这台设备的原项从此不再单独重算事件链（项已删，避免重算把原事件又开出来）。
    """
    from main.abnormal_events import EVENT_OPEN, EVENT_RETRACTED, rebuild_item_events  # 延迟导入：事件模块读本表
    reason = (reason or "").strip()[:200]
    if not reason:
        raise DraftProblem("请填写迁移原因")
    if event is None or event["state"] != EVENT_OPEN:
        raise DraftProblem("只能迁移未关闭的异常事件")
    source = connection.execute("SELECT * FROM template_items WHERE id=?", (event["item_id"],)).fetchone()
    target = connection.execute("SELECT * FROM template_items WHERE id=?", (to_item_id,)).fetchone()
    if source is None or target is None or source["template_id"] != target["template_id"] or source["id"] == target["id"]:
        raise DraftProblem("只能迁移到同一模板里的另一个点检项")
    if migrated_away(connection, event["device_id"], source["id"]):
        raise DraftProblem("这台设备的这一项已经迁移过")
    moment = now_text()
    connection.execute(
        "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id,"
        " opened_at, opened_submission_id, division, team, migrated_by, migrated_at, reason)"
        " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (event["device_id"], source["id"], source["name"], target["id"], target["name"], event["id"], event["opened_at"],
         event["opened_submission_id"], event["division"], event["team"], actor, moment, reason))
    connection.execute("UPDATE abnormal_events SET state=?, close_mode=?, closed_at=?, closed_by=? WHERE id=?",
                       (EVENT_RETRACTED, f"删项迁移至「{target['name']}」", moment, actor, event["id"]))
    rebuild_item_events(connection, event["device_id"], target["id"], target["name"], actor)
    successor = connection.execute(
        "SELECT * FROM abnormal_events WHERE device_id=? AND item_id=? AND state!=? AND opened_at<=? "
        "ORDER BY opened_at DESC LIMIT 1", (event["device_id"], target["id"], EVENT_RETRACTED, event["opened_at"])).fetchone()
    if successor is not None:
        connection.execute(
            "UPDATE abnormal_events SET erp_no=CASE WHEN erp_no='' THEN ? ELSE erp_no END,"
            " dispute_hold=MAX(dispute_hold, ?) WHERE id=?", (event["erp_no"], event["dispute_hold"], successor["id"]))
    record_audit(connection, actor, "删项前迁移异常事件",
                 f"设备 {event['device_id']}「{source['name']}」{event['opened_at'][:16]} 起的异常事件迁移至"
                 f"「{target['name']}」（接续事件 #{successor['id'] if successor else '?'}）：{reason}")
    return successor["id"] if successor else None


def migrations_into(connection, device_id, item_id):
    """迁入 item_id 的异常事件（这台设备），重算目标项事件链时作为「钉住」的异常观察插回序列。"""
    return connection.execute("SELECT * FROM item_event_migrations WHERE device_id=? AND to_item_id=? ORDER BY id",
                              (device_id, item_id)).fetchall()


def migrated_away(connection, device_id, item_id):
    """这台设备的这一项是否已把异常事件迁走（迁走的原项不再单独重算事件链）。"""
    return connection.execute("SELECT 1 FROM item_event_migrations WHERE device_id=? AND from_item_id=?",
                              (device_id, item_id)).fetchone() is not None


# ---------------------------------------------------------------- 时间线：某时刻生效的是哪一版

def _parse(text):
    return to_factory_time(datetime.fromisoformat(text))


class TemplateTimeline:
    """一台设备的「模板 × 版本」时间线：某时刻绑定的是哪个模板、该模板生效的是哪一版、那一版有哪些项。

    取值口径：取 changed_at / effective_at 不晚于该时刻的最后一条；该时刻早于第一条记录时取第一条
    （设备建档、模板首版之前的班次本就不应检，退回第一版只为让旧数据有个可解释的版本）。
    """

    def __init__(self, connection, device):
        self.connection = connection
        self.bindings = [(_parse(row["changed_at"]), row["template_id"]) for row in connection.execute(
            "SELECT changed_at, template_id FROM device_template_bindings WHERE device_id=? ORDER BY changed_at, id",
            (device["id"],))]
        if not self.bindings:
            self.bindings = [(_parse(VERSIONING_EPOCH), device["template_id"])]
        self._versions = {}   # 模板 id -> [(生效时刻, 版本行)]
        self._snapshots = {}  # (模板 id, 版本号) -> {点检项编号: 定义}

    def _versions_of(self, template_id):
        if template_id not in self._versions:
            self._versions[template_id] = [(_parse(row["effective_at"]), row) for row in self.connection.execute(
                "SELECT * FROM template_versions WHERE template_id=? ORDER BY version_no", (template_id,))]
        return self._versions[template_id]

    @staticmethod
    def _pick(entries, moment):
        chosen = entries[0] if entries else None
        for start, value in entries:
            if start <= moment:
                chosen = (start, value)
        return chosen[1] if chosen else None

    def version_at(self, moment):
        """(模板 id, 版本号)；模板还没有任何版本时版本号为 None。"""
        template_id = self._pick(self.bindings, moment)
        if template_id is None:
            return None, None
        row = self._pick(self._versions_of(template_id), moment)
        return template_id, (row["version_no"] if row else None)

    def items_of(self, template_id, version_no):
        """{点检项编号: 定义}；没有该版本返回空。"""
        key = (template_id, version_no)
        if key not in self._snapshots:
            row = next((row for _, row in self._versions_of(template_id) if row["version_no"] == version_no), None) \
                if template_id is not None else None
            self._snapshots[key] = {item["id"]: item for item in version_items(row)}
        return self._snapshots[key]


def frozen_version_for(connection, device, payload, received_at):
    """导入时决定这条记录固化哪个模板版本（工单 #10 第 2 条）。返回 (模板 id, 版本号, {编号: 定义})。

    采集端在提交包里带着填表页所用的模板与版本号（操作者看到的就是那一版）——该版本在主系统里存在且属于
    这台设备绑定过的模板，就以它为准；老采集端的包没带、或带的对不上，按收到时刻生效的版本固化。
    """
    timeline = TemplateTimeline(connection, device)
    template_id, version_no = payload.get("template_id"), payload.get("template_version")
    bound = {template for _, template in timeline.bindings} | {device["template_id"]}
    if isinstance(template_id, int) and isinstance(version_no, int) and template_id in bound:
        items = timeline.items_of(template_id, version_no)
        if items:
            return template_id, version_no, items
    template_id, version_no = timeline.version_at(received_at)
    return template_id, version_no, timeline.items_of(template_id, version_no)


def frozen_item_columns(definition, judge_basis):
    """submission_items 固化列的取值（定义为 None 时只记判定依据）。"""
    definition = definition or {}
    return (definition.get("fill_kind"), definition.get("standard"), definition.get("range_low"),
            definition.get("range_high"), definition.get("low_inclusive"), definition.get("high_inclusive"),
            definition.get("range_unit"), judge_basis)


FROZEN_ITEM_COLUMN_NAMES = ("fill_kind", "standard", "range_low", "range_high", "low_inclusive", "high_inclusive",
                            "range_unit", "judge_basis")


# ---------------------------------------------------------------- 旧库升级补登

def backfill_versioning(connection):
    """旧库升级到工单 #10：补登 v1、设备首绑、记录的固化版本（只补缺的，已补过的不动；每次启动跑一遍很便宜）。

    - 没有任何版本的模板：按现有在用项补登 v1，生效时刻记「版本化之前」（VERSIONING_EPOCH）；
    - 没有绑定留痕的设备：按现绑模板补登一行，时刻记建档时刻；
    - 没固化版本的记录：记为该设备现绑模板的最早版本；逐项固化列按升级时的模板定义补记，判定依据注明「旧库补登」
      （升级前没有存当时的阈值，这是能拿到的最好依据；补登之后再改模板就不会再影响它们了）。
    """
    for template in connection.execute("SELECT * FROM templates WHERE id NOT IN "
                                       "(SELECT template_id FROM template_versions)").fetchall():
        snapshot = [item_definition(row) for row in active_items(connection, template["id"])]
        connection.execute(
            "INSERT INTO template_versions(template_id, version_no, items_json, effective_at, created_by, created_at,"
            " source, change_summary) VALUES (?,1,?,?,?,?,?,?)",
            (template["id"], json.dumps(snapshot, ensure_ascii=False), VERSIONING_EPOCH, "系统升级", now_text(),
             SOURCE_BACKFILL, f"版本化之前已在用的模板，升级时补登为 v1，共 {len(snapshot)} 项"))
        connection.execute("UPDATE templates SET current_version=1 WHERE id=?", (template["id"],))
    connection.execute(
        "INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by, changed_at, note) "
        "SELECT id, template_id, NULL, '系统升级', created_at, '旧库补登（升级前的绑定）' FROM devices "
        "WHERE template_id IS NOT NULL AND id NOT IN (SELECT device_id FROM device_template_bindings)")
    pending = connection.execute("SELECT 1 FROM submissions WHERE template_version IS NULL LIMIT 1").fetchone()
    if pending is None:
        return
    connection.execute(
        "UPDATE submissions SET template_id=(SELECT d.template_id FROM devices d WHERE d.id=submissions.device_id),"
        " template_version=(SELECT MIN(v.version_no) FROM template_versions v JOIN devices d ON d.template_id=v.template_id"
        " WHERE d.id=submissions.device_id) WHERE template_version IS NULL")
    connection.execute(
        "UPDATE submission_items SET fill_kind=(SELECT t.fill_kind FROM template_items t WHERE t.id=submission_items.item_id),"
        " standard=(SELECT t.standard FROM template_items t WHERE t.id=submission_items.item_id),"
        " range_low=(SELECT t.range_low FROM template_items t WHERE t.id=submission_items.item_id),"
        " range_high=(SELECT t.range_high FROM template_items t WHERE t.id=submission_items.item_id),"
        " low_inclusive=(SELECT t.low_inclusive FROM template_items t WHERE t.id=submission_items.item_id),"
        " high_inclusive=(SELECT t.high_inclusive FROM template_items t WHERE t.id=submission_items.item_id),"
        " range_unit=(SELECT t.range_unit FROM template_items t WHERE t.id=submission_items.item_id),"
        " judge_basis='旧库补登：升级前的记录，标准按升级时的模板定义补记；判定结果为当时导入时的结论'"
        " WHERE judge_basis IS NULL")
