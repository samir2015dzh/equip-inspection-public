# -*- coding: utf-8 -*-
"""采集端配置包下发（主系统 → 采集端，内 → 外方向）。

在双端架构里的位置：采集端不维护任何主数据，它需要的模板、设备、二维码令牌全部由主系统打成配置包，
经摆渡送到采集端，采集端整体替换本地副本。

为什么需要它（v0 缺陷）：v0 只靠种子脚本同时写两端数据库，主系统页面上新增/导入的设备和模板
永远到不了采集端（扫码 404）。
工单 #4：退回机制取消，配置包不再带「待重提」清单；已停用（报废）的设备不再下发，旧二维码在采集端随即失效。
工单 #6：配置包加带「已作废令牌」清单（只给摘要，不外发旧令牌明文），采集端据此对旧标签明确提示
「该标签已作废，请使用新标签」——这是令牌作废两层生效口径里的第②层（采集端随配置下发生效）。

工单 #8 第 1 条（反向同步数据最小化白名单）：内网→外网只下发五类，封包前逐字段自检，多一个字段都不发：
  ① 有效令牌列表（含作废状态：已作废令牌只给摘要，按 REVOKED_TOKEN_KEEP_DAYS 裁剪）；
  ② 精简模板（现行版本，只含填表所需字段；工单 #10 起带版本号与各项的范围开闭、是否必填，
     采集端提交时回带版本号，主系统据此固化记录所用的版本）；
  ③ 设备当前状态（闲置/封存/停运等影响填写的）及起始日；
  ④ 最近 1–2 个班次（上一班与当前班）主系统收到的情况与待更正提示（只给「已收到第几版、几点」与一句提示，
     不给填写内容、签名、更正原因、疑问说明）；
  ⑤ 该设备当前未关闭的异常项与开始时刻（持续时长由采集端按此刻现算），供采集页提醒接班人（高亮在工单 #12）。
工单 #12 在白名单内补了三个字段（都是填表页人因提示所需，不含填写内容与人员信息）：
  - ③ 加 status_until：闲置/封存/停运区间的止期（为空=长期，手动改回在用才恢复），扫码页展示「当前状态与起止期」（第 8 条）；
  - ⑤ 加 item_id：未关闭异常对应的点检项编号，采集页据此把该项高亮、预选「异常」、改选「正常」时二次确认（第 1 条）；
  - ② 点检项加 safety_critical：关键安全项，采集页「本组全部正常」不覆盖、须逐项确认（第 2 条）。
历史点检明细、历史照片、月度矩阵、完整台账、账号一律不下发。反向通道在真实网闸下是否被允许、
走网闸还是人工摆渡，属待明确清单第 4 项（正式版网络通道），原型先按「摆渡目录」模拟。
③④⑤ 会随导入变化，主系统后台进程定时比对、有变化才重发（main/worker.py），采集端按 generated_at 只收更新的。
"""
import hashlib
import json
import os
from datetime import datetime, timedelta

from common.business_calendar import factory_now, neighbor_shift, shift_of, to_factory_time
from common.excel_import import DEVICE_STATUS_IN_USE
from common.ferry_package import KIND_CONFIG, build_package, read_passphrase_from_env, write_package_atomically
from main.database import PATHS, RECORD_STATE_SUPPLEMENT
from main.device_registry import TOKEN_NOTE_RETIRE_PLACEHOLDER, current_shift_plan, shift_plan_names

# 已作废令牌在清单里保留的天数（工单 #8 第 1 条「按保留天数裁剪」）：超过的旧标签扫码只提示「二维码无效」，
# 不再说明是哪台设备的旧标签。默认一年，覆盖旧标签长期没撕掉的情况；可配置。
REVOKED_TOKEN_KEEP_DAYS = int(os.environ.get("REVOKED_TOKEN_KEEP_DAYS", "365"))
# 白名单：配置包顶层与每类条目允许出现的字段（封包前自检，多出任何字段都拒绝发出）
WHITELIST_TOP = {"generated_at", "templates", "devices", "revoked_tokens"}
WHITELIST_TEMPLATE = {"id", "name", "version", "items"}
WHITELIST_TEMPLATE_ITEM = {"id", "seq", "part", "name", "standard", "method", "fill_kind", "range_low", "range_high",
                           "low_inclusive", "high_inclusive", "range_unit", "required", "safety_critical"}
# device_id（工单 #11 第 5 条）：设备档案的不可变主键，只是一个整数编号、不含业务信息；采集端提交时原样回带，
# 主系统据此认档案——编号可被报废后的新设备复用，单凭编号会把新旧两台的记录串到一起
WHITELIST_DEVICE = {"device_id", "code", "name", "division", "team", "template_id", "qr_token", "shift_plan_names",
                    "status", "status_since", "status_until", "recent_shifts", "open_abnormal_items"}
WHITELIST_RECENT_SHIFT = {"biz_date", "shift_key", "received_text", "hint"}
WHITELIST_OPEN_ITEM = {"item_id", "item_name", "opened_at"}
WHITELIST_REVOKED_TOKEN = {"token_hash", "device_code", "device_name", "kind", "revoked_at"}
HINT_CORRECTED = "后台已更正"
HINT_QUERIED = "设备员有疑问，可能会更正"


class WhitelistViolation(Exception):
    """配置包里出现了白名单以外的字段：拒绝发出（是程序错误，不是数据问题）。"""


def build_collector_config(connection, now=None):
    """收集采集端需要的配置快照（白名单五类，见模块说明）。"""
    now = now or factory_now()
    templates = []
    for template in connection.execute("SELECT * FROM templates ORDER BY id"):
        items = [dict(row) for row in connection.execute(
            "SELECT id, seq, part, name, standard, method, fill_kind, range_low, range_high, low_inclusive,"
            " high_inclusive, range_unit, required, safety_critical FROM template_items WHERE template_id=? AND active=1 ORDER BY seq",
            (template["id"],))]
        templates.append({"id": template["id"], "name": template["name"], "version": template["current_version"],
                          "items": items})
    today = now.date()
    devices = []
    for device in connection.execute("SELECT * FROM devices WHERE retired_at IS NULL ORDER BY code"):
        plan = current_shift_plan(connection, device["id"], today)
        status, status_since, status_until = _current_status(connection, device["id"], today)
        devices.append({
            "device_id": device["id"], "code": device["code"], "name": device["name"], "division": device["division"],
            "team": device["team"] or "", "template_id": device["template_id"], "qr_token": device["qr_token"],
            "shift_plan_names": shift_plan_names(plan), "status": status, "status_since": status_since,
            "status_until": status_until,
            "recent_shifts": _recent_shifts(connection, device["id"], now),
            "open_abnormal_items": _open_abnormal_items(connection, device["id"]),
        })
    config = {"generated_at": now.isoformat(), "templates": templates, "devices": devices,
              "revoked_tokens": revoked_tokens_for_collector(connection, now)}
    check_whitelist(config)
    return config


def _current_status(connection, device_id, today):
    """白名单③：今天所处的闲置/封存/停运区间（最后登记的为准）：(状态, 起始日, 止期)；止期为空=长期（工单 #12 第 10 条：
    闲置/封存可不设止期，手动改回在用才恢复）。在用返回 (在用, None, None)。"""
    row = connection.execute(
        "SELECT status, first_day, last_day FROM device_status_periods WHERE device_id=? AND first_day<=? "
        "AND (last_day IS NULL OR last_day>=?) ORDER BY id DESC LIMIT 1", (device_id, str(today), str(today))).fetchone()
    return (row["status"], row["first_day"], row["last_day"]) if row else (DEVICE_STATUS_IN_USE, None, None)


def _recent_shifts(connection, device_id, now):
    """白名单④：上一班与当前班主系统收到的情况（只给版本数与最早收到时刻）与待更正提示。"""
    current = shift_of(now)
    entries = []
    for biz_date, shift_key in (neighbor_shift(current[0], current[1], -1), current):
        rows = connection.execute(
            "SELECT id, version, received_at, source FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? "
            "AND record_state!=? ORDER BY version, id",   # 补充上报（工单 #9）不算主系统收到的版本
            (device_id, str(biz_date), shift_key, RECORD_STATE_SUPPLEMENT)).fetchall()
        if not rows:
            entries.append({"biz_date": str(biz_date), "shift_key": shift_key, "received_text": "主系统尚未收到",
                            "hint": ""})
            continue
        collector_rows = [row for row in rows if row["source"] == "采集端"] or rows
        first = to_factory_time(datetime.fromisoformat(collector_rows[0]["received_at"]))
        text = f"主系统已收到 {len(collector_rows)} 版（第 1 版 {first:%H:%M} 收到）"
        hint = ""
        if any(row["source"] != "采集端" for row in rows):
            hint = HINT_CORRECTED
        elif connection.execute(
                f"SELECT 1 FROM record_queries WHERE resolved_at IS NULL AND submission_id IN "
                f"({','.join('?' * len(rows))})", [row["id"] for row in rows]).fetchone():
            hint = HINT_QUERIED
        entries.append({"biz_date": str(biz_date), "shift_key": shift_key, "received_text": text, "hint": hint})
    return entries


def _open_abnormal_items(connection, device_id):
    """白名单⑤：当前未关闭（且未作废）的异常事件：点检项名与开始时刻。"""
    return [{"item_id": row["item_id"], "item_name": row["item_name"] or "", "opened_at": row["opened_at"]}
            for row in connection.execute(
        "SELECT item_id, item_name, opened_at FROM abnormal_events WHERE device_id=? AND state='open' AND void_state<>'voided' "
        "ORDER BY opened_at", (device_id,))]


def check_whitelist(config):
    """封包前白名单自检（工单 #8 第 1 条）：逐层核对字段，出现任何白名单外的字段就抛 WhitelistViolation。"""
    def check(entry, allowed, where):
        extra = set(entry) - allowed
        if extra:
            raise WhitelistViolation(f"配置包{where}出现白名单外字段：{'、'.join(sorted(extra))}")
    check(config, WHITELIST_TOP, "顶层")
    for template in config["templates"]:
        check(template, WHITELIST_TEMPLATE, "模板")
        for item in template["items"]:
            check(item, WHITELIST_TEMPLATE_ITEM, "点检项")
    for device in config["devices"]:
        check(device, WHITELIST_DEVICE, "设备")
        for entry in device["recent_shifts"]:
            check(entry, WHITELIST_RECENT_SHIFT, "最近班次")
        for entry in device["open_abnormal_items"]:
            check(entry, WHITELIST_OPEN_ITEM, "未关闭异常项")
    for entry in config["revoked_tokens"]:
        check(entry, WHITELIST_REVOKED_TOKEN, "作废令牌清单")


def config_fingerprint(config):
    """配置内容的指纹（不含生成时刻）：后台定时重发时比对，有变化才发。"""
    content = {key: value for key, value in config.items() if key != "generated_at"}
    return hashlib.sha256(json.dumps(content, ensure_ascii=False, sort_keys=True).encode("utf-8")).hexdigest()


def revoked_tokens_for_collector(connection, now=None):
    """已作废令牌清单（工单 #6 第 1 条）：令牌摘要 + 所属设备编号/名称 + 作废类别与时刻。

    编号与名称本就印在标签上，回显给扫码人只为让人知道「是这台设备的旧标签」，好去找新标签；
    停用占位令牌从未下发，不进清单。作废超过 REVOKED_TOKEN_KEEP_DAYS 天的裁掉（工单 #8 第 1 条）。
    """
    cutoff = ((now or factory_now()) - timedelta(days=REVOKED_TOKEN_KEEP_DAYS)).isoformat()
    rows = connection.execute(
        "SELECT h.token_hash, h.revoke_kind, h.revoked_at, d.code, d.name FROM qr_token_history h"
        " JOIN devices d ON d.id=h.device_id WHERE h.revoked_at IS NOT NULL AND h.issue_note<>? AND h.revoked_at>=?"
        " ORDER BY h.id", (TOKEN_NOTE_RETIRE_PLACEHOLDER, cutoff)).fetchall()
    return [{"token_hash": row["token_hash"], "device_code": row["code"], "device_name": row["name"] or "",
             "kind": row["revoke_kind"], "revoked_at": row["revoked_at"]} for row in rows]


def publish_collector_config(connection, config=None):
    """生成一份配置包写入 config-outbox，返回文件名。

    每次主数据变化都整包重发（原型数据量小，整包比增量简单可靠）；
    采集端按包内 generated_at 只接受更新的配置，旧包晚到也不会回滚。
    """
    config = config or build_collector_config(connection)
    _, filename, data = build_package(KIND_CONFIG, config, read_passphrase_from_env())
    write_package_atomically(PATHS.config_outbox, filename, data)
    return filename


_last_published = {"fingerprint": None}


def publish_if_changed(connection):
    """后台定时调用：配置内容（③④⑤ 随导入变化）与上次发出的不同才重发。返回文件名或 None。

    进程重启后第一次总会发一次（内存里没有上次的指纹），采集端按 generated_at 照收，无副作用。
    """
    config = build_collector_config(connection)
    fingerprint = config_fingerprint(config)
    if fingerprint == _last_published["fingerprint"]:
        return None
    filename = publish_collector_config(connection, config)
    _last_published["fingerprint"] = fingerprint
    return filename
