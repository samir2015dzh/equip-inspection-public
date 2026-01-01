# -*- coding: utf-8 -*-
"""主系统页面：设备名单、设备详情（应检班次/状态历史）、班组、点检模板、二维码。

在双端架构里的位置：主系统（内网）的主数据维护入口。每次改动后调用 publish_collector_config
把新配置打包下发到采集端（外网），采集端据此更新填表页与二维码令牌。

工单 #5：对外只读 API 令牌的签发、吊销与调用审计查看（管理员，「API 令牌」页）。
工单 #6：二维码令牌作废重发（必填原因、全程留痕）与标签补打（单台/按事业部或班组批量，出 PDF）；
二维码相关操作开放给事业部设备员（只限本事业部设备）、设备部门与管理员（第 3 条）。

权限（见 accounts.PERMISSIONS）：模板与二维码归管理员；设备名单由管理员与本事业部设备员维护；
应检班次、设备状态、班组由设备员（本事业部）、设备部门、管理员维护（需求§8①、§9）。
工单 #4：应检班次与状态变更当天生效（第 1 条）；设备只许停用（报废）不许删除、停用即作废令牌，跨事业部调拨留痕，
调拨前历史由管理员显式授权（第 8 条）；转封存/报废时有未关闭异常事件须二选一处置（第 6 条③）。
工单 #10：模板版本化——Excel 导入先成草稿进核对编辑页（逐项改填法、范围开闭、必填、排序，右侧手机预览），确认后才发布成
新版本；历史版本只读可查；删项时有未关闭异常事件须先人工关闭或迁移；设备详情页显示换绑模板留痕。
"""
import io
import os

import qrcode
from flask import Blueprint, abort, flash, redirect, render_template, request, send_file, url_for

from common.business_calendar import (ALL_SHIFT_KEYS_TEXT, SHIFT_KEYS_IN_ORDER, factory_now, parse_date_or_none,
                                      shift_name)
from common.excel_import import (DEVICE_EXEMPT_STATUSES, DEVICE_STATUSES, ExcelFormatError, parse_device_rows,
                                 parse_template)
from common.item_rules import FILL_KIND_NAMES, FILL_KIND_NUMERIC, range_text
from main import device_import as import_precheck, plate_waivers
from main.audit_trail import EXPORT_IMPORT_ERRORS, EXPORT_LABELS, record_export
from main.abnormal_events import (OPEN_EVENT_ACTIONS, close_for_item_removal, handle_open_events_on_stop,
                                  open_events_of_device)
from main.config_publish import publish_collector_config
from main.database import now_text, record_audit
from main.device_registry import (SHIFT_CHANGE_SAME_DAY, change_shift_plan,
                                  create_or_update_device, current_shift_plan, device_status_on, earliest_effective_date,
                                  find_active_device_by_code, find_template_id, pending_shift_plan, reissue_qr_token,
                                  restore_device, retire_device, retired_devices_with_code, set_device_status,
                                  confirm_exemption_end, extend_exemption,
                                  shift_plan_names, transfer_device,
                                  REISSUE_DETAIL_MAX_CHARS, REISSUE_REASONS, compose_reissue_reason, token_history_of)
from main.label_sheets import DEFAULT_LAYOUT, LAYOUTS, NO_TEAM, group_devices, render_labels_pdf
from main.accounts import ROLE_ADMIN, ROLE_DIVISION_STAFF, ROLES
from main.api_tokens import (API_PHOTO_LINK_SECONDS, API_TOKEN_DEFAULT_DAYS, API_TOKEN_MAX_DAYS,
                             API_TOKEN_NAME_MAX_CHARS, ENDPOINT_SETS,
                             ENDPOINT_SET_PHOTO_LINKS, issue_token, revoke_all_tokens, revoke_token, token_scope,
                             token_status)
from main.identity import MappingProblem, find_mapping, list_mappings, save_mapping
from main.template_versions import (DRAFT_OPEN, SOURCE_BACKFILL, SOURCE_EXCEL, DraftProblem, TemplateChangeBlocked,
                                    active_items, blocking_open_events, binding_history, create_draft, discard_draft, draft_from_current,
                                    load_draft, migrate_item_events, publish_draft, save_draft_items, version_items,
                                    version_rows)
from main.web_support import (can, current_username, device_in_scope_or_404, division_allowed, get_connection,
                              division_scope_sql, require_permission, safe_back_url, scope_divisions, scope_label,
                              visible_devices)
from main.workbench import EXTEND_DAY_CHOICES

admin_pages = Blueprint("admin", __name__)

# 打印标签留痕里最多列出的设备编号个数：20 个编号约 140 字，审计页一个单元格一屏看得完（依据见 labels_pdf 里的注释）
AUDIT_LABEL_CODES_SHOWN = 20


def collector_base_url():
    """二维码里写的采集端地址。演示时手机与采集端须同网，把 COLLECTOR_PUBLIC_URL 设成采集端实际地址。"""
    return os.environ.get("COLLECTOR_PUBLIC_URL", "http://localhost:5001").rstrip("/")


def _commit_and_publish(connection):
    """提交数据库改动并重发采集端配置包（设备、模板、令牌任何变化都要让采集端知道）。"""
    connection.commit()
    publish_collector_config(connection)


def _read_upload(field_name):
    """把上传的 Excel 读进内存返回文件对象（不落临时文件）；没选文件返回 None。"""
    upload = request.files.get(field_name)
    if not upload or not upload.filename:
        return None
    return io.BytesIO(upload.read()), os.path.splitext(upload.filename)[0]


def _effective_date_from_form(field="effective_date"):
    """应检班次/状态变更的生效日。

    工单 #4 第 1 条（Q1 当天生效）：最早可选今天——对今天尚未出结论的班次立即按新设置判定，
    已出结论的班次（已提交、已判漏检、已申报例外）不追溯改写（判定口径见 main/inspection_status.py）。
    配置 SHIFT_CHANGE_SAME_DAY=0 时退回最早明天。不填默认最早可选日。
    """
    earliest = earliest_effective_date(factory_now().date())
    chosen = parse_date_or_none(request.form.get(field))
    if chosen is None:
        return earliest, None
    if chosen < earliest:
        rule = "今天" if SHIFT_CHANGE_SAME_DAY else "明天"
        return None, f"生效日最早只能是{rule}（{earliest}），已出结论的班次不追溯改写"
    return chosen, None


def _open_event_action_problem(connection, device_id):
    """设备转封存/闲置/停运/报废时：有未关闭异常事件就必须选「保持挂起」或「随停用人工关闭」（工单 #4 第 6 条③）。
    返回 (选择, 提示)；不需要选时选择为 None。"""
    events = open_events_of_device(connection, device_id)
    if not events:
        return None, None
    action = request.form.get("open_event_action", "")
    if action not in OPEN_EVENT_ACTIONS:
        names = "、".join(event["item_name"] for event in events)
        return None, (f"该设备还有 {len(events)} 个未关闭的异常事件（{names}），请在表单里选择"
                      f"「保持挂起」或「随停用人工关闭」后再提交，不能让事件无声挂死")
    return action, None


# ---------------------------------------------------------------- 设备名单

@admin_pages.route("/devices")
def devices():
    connection = get_connection()
    today = factory_now().date()
    filters = {key: request.args.get(key, "") for key in ("team", "category", "template_id")}
    rows = []
    for device in visible_devices(connection):
        if filters["team"] and device["team"] != filters["team"]:
            continue
        if filters["category"] and device["category"] != filters["category"]:
            continue
        if filters["template_id"] and str(device["template_id"]) != filters["template_id"]:
            continue
        pending = pending_shift_plan(connection, device["id"], today)
        rows.append({"device": device, "plan": shift_plan_names(current_shift_plan(connection, device["id"], today)),
                     "pending": pending, "pending_names": shift_plan_names(pending["shift_plan"]) if pending else "",
                     "status": device_status_on(connection, device["id"], today)})
    all_visible = visible_devices(connection)
    templates = connection.execute("SELECT * FROM templates ORDER BY name").fetchall()
    template_names = {t["id"]: t["name"] for t in templates}
    clause, args = division_scope_sql("division")
    teams = connection.execute(f"SELECT * FROM teams WHERE 1=1{clause} ORDER BY division, name", args).fetchall()
    return render_template(
        "devices.html", rows=rows, filters=filters, templates=templates, template_names=template_names, teams=teams,
        divisions=sorted({d["division"] for d in all_visible} | set(scope_divisions() or ())),
        categories=sorted({d["category"] for d in all_visible if d["category"]}),
        shift_keys=SHIFT_KEYS_IN_ORDER, shift_name=shift_name, statuses=DEVICE_STATUSES,
        earliest=earliest_effective_date(today), collector_url=collector_base_url())


@admin_pages.route("/devices/add", methods=["POST"])
@require_permission("maintain_device_list")
def device_add():
    connection = get_connection()
    form = request.form
    # 只管一个事业部的设备员不用选事业部；兼管多个的从自己的事业部里选（需求·权限：只能新增本事业部设备）
    own = scope_divisions()
    division = form.get("division", "").strip() or (own[0] if own and len(own) == 1 else "")
    code = form.get("code", "").strip()
    template_id = form.get("template_id", type=int)
    if not code or not division:
        flash("设备编号与事业部必填", "error")
        return redirect(url_for("admin.devices"))
    if not division_allowed(division):
        flash("只能新增本事业部的设备", "error")
        return redirect(url_for("admin.devices"))
    if template_id is None or not connection.execute("SELECT 1 FROM templates WHERE id=?", (template_id,)).fetchone():
        flash("请选择点检模板（没有模板请先由管理员导入）", "error")
        return redirect(url_for("admin.devices"))
    # 工单 #11 第 5 条：编号只在非报废设备里唯一；只剩报废档案的编号可复用，新建独立档案
    if find_active_device_by_code(connection, code):
        flash(f"设备编号 {code} 已存在，未新增（要修改请用 Excel 导入更新）", "error")
        return redirect(url_for("admin.devices"))
    reused = retired_devices_with_code(connection, code)
    shift_plan = ",".join(key for key in SHIFT_KEYS_IN_ORDER if key in form.getlist("shifts")) or ALL_SHIFT_KEYS_TEXT
    device_id, _ = create_or_update_device(connection, {
        "code": code, "name": form.get("name", "").strip(), "division": division,
        "team": form.get("team", "").strip(), "category": form.get("category", "").strip(),
        "template_id": template_id, "shift_plan": shift_plan,
        "status": form.get("status") if form.get("status") in DEVICE_STATUSES else "在用",
    }, current_username(), factory_now().date())
    _commit_and_publish(connection)
    # 工单 #6 第 2 条：新设备建档同样从标签页出首张标签——直接带到该设备的打印页
    flash(f"已新增设备 {code}，二维码已生成，配置包已下发采集端。请在本页打印首张标签贴到设备上"
          + ("。该编号原属已报废设备，已新建独立档案，旧档案与历史记录不动、不继承" if reused else ""), "ok")
    return redirect(url_for("admin.labels", device_id=device_id))


@admin_pages.route("/devices/import", methods=["POST"])
@require_permission("maintain_device_list")
def device_import():
    """Excel 导入设备名单——第一步预检（工单 #11 第 2 条，规则见 main/device_import.py）：只解析比对、不改任何数据，
    跳到预检页看「新增 X / 更新 Y / 错误 Z」与逐行改动，确认后才提交。"""
    connection = get_connection()
    upload = _read_upload("file")
    if upload is None:
        flash("请先选择 Excel 文件", "error")
        return redirect(url_for("admin.devices"))
    try:
        entries = parse_device_rows(upload[0])
    except ExcelFormatError as error:
        flash(f"读不了这张设备名单：{error}（未做任何改动）", "error")
        return redirect(url_for("admin.devices"))
    if not entries:
        flash("表里没有任何设备行（设备编号列都是空的），未做任何改动", "error")
        return redirect(url_for("admin.devices"))
    rows = import_precheck.precheck(connection, entries, division_allowed)
    batch_id = import_precheck.save_preview(connection, upload[1] + ".xlsx", rows, current_username())
    connection.commit()
    return redirect(url_for("admin.device_import_batch", batch_id=batch_id))


def _import_batch_or_404(connection, batch_id):
    """导入批次只给发起人本人与管理员看（预检结果里有发起人账号范围内的设备信息）。"""
    batch, rows, results = import_precheck.load_batch(connection, batch_id)
    if batch is None or (batch["created_by"] != current_username() and not can("manage_templates")):
        abort(404)
    return batch, rows, results


@admin_pages.route("/devices/import/<int:batch_id>", methods=["GET", "POST"])
@require_permission("maintain_device_list")
def device_import_batch(batch_id):
    """导入预检页 / 第二步确认提交（工单 #11 第 2 条）：只提交非错误行，逐行各自成败，结果逐行留在本页可查。"""
    connection = get_connection()
    batch, rows, results = _import_batch_or_404(connection, batch_id)
    if request.method == "POST":
        action = request.form.get("action")
        try:
            if action == "discard":
                import_precheck.discard_batch(connection, batch_id, current_username())
                connection.commit()
                flash("已放弃这次导入，未做任何改动", "ok")
                return redirect(url_for("admin.devices"))
            effective = earliest_effective_date(factory_now().date())   # 工单 #4 第 1 条：新设备的班次/状态当天生效
            results = import_precheck.commit_batch(connection, batch_id, current_username(), division_allowed, effective)
        except ValueError as problem:
            connection.rollback()
            flash(str(problem), "error")
            return redirect(url_for("admin.device_import_batch", batch_id=batch_id))
        _commit_and_publish(connection)
        succeeded = sum(1 for outcome in results if outcome["ok"])
        failed = len(results) - succeeded
        flash(f"已提交：共 {len(results)} 行，成功 {succeeded} 行"
              + (f"，{failed} 行未导入或失败（原因见下表逐行结果）" if failed else "") + "；配置包已下发采集端",
              "warn" if failed else "ok")
        return redirect(url_for("admin.device_import_batch", batch_id=batch_id))
    return render_template("device_import.html", batch=batch, rows=rows, results=results,
                           counts=import_precheck.summarize(rows), state_names=import_precheck.STATE_NAMES,
                           previewed=batch["state"] == import_precheck.STATE_PREVIEWED,
                           action_error=import_precheck.ACTION_ERROR)


@admin_pages.route("/devices/import/<int:batch_id>/errors.xlsx")
@require_permission("maintain_device_list")
def device_import_errors(batch_id):
    """预检错误行下载（Excel，带原因），改好后重新导入。属批量导出，记导出审计（工单 #11 第 1 条）。"""
    connection = get_connection()
    batch, rows, _ = _import_batch_or_404(connection, batch_id)
    data, count = import_precheck.error_workbook(rows)
    filename = f"设备名单导入错误行-批次{batch_id}.xlsx"
    record_export(connection, current_username(), EXPORT_IMPORT_ERRORS, f"{scope_label()}；导入批次 {batch_id}（{batch['filename']}）",
                  count, "行", filename)
    connection.commit()
    return send_file(io.BytesIO(data), as_attachment=True, download_name=filename,
                     mimetype="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")


def _selected_devices(connection):
    """批量操作的设备范围（需求§9：按事业部、设备类别、模板、班组整批套用，或多选设备）。

    只会选到当前账号可见的设备，设备员选「全部」也只是本事业部。
    """
    dimension = request.form.get("dimension", "checked")
    value = request.form.get("dimension_value", "")
    candidates = visible_devices(connection)
    if dimension == "checked":
        chosen = {int(v) for v in request.form.getlist("device_ids") if v.isdigit()}
        return [d for d in candidates if d["id"] in chosen], "勾选设备"
    if dimension == "division":
        return [d for d in candidates if d["division"] == value], f"事业部：{value}"
    if dimension == "category":
        return [d for d in candidates if d["category"] == value], f"类别：{value}"
    if dimension == "template":
        return [d for d in candidates if str(d["template_id"]) == value], "模板"
    if dimension == "team":
        division, _, team = value.partition("|")
        return [d for d in candidates if d["division"] == division and d["team"] == team], f"班组：{division}/{team}"
    return [], ""


@admin_pages.route("/devices/batch-shift-plan", methods=["POST"])
@require_permission("set_shift_plan")
def device_batch_shift_plan():
    """批量设置应检班次（需求§9）：选范围 → 选班次模式 → 选生效日。逐台精细化修改在设备详情页。"""
    connection = get_connection()
    selected, scope_text = _selected_devices(connection)
    shift_plan = ",".join(key for key in SHIFT_KEYS_IN_ORDER if key in request.form.getlist("shifts"))
    effective_date, error = _effective_date_from_form()
    if error or not selected or not shift_plan:
        flash(error or ("没有选中任何设备" if not selected else "至少选一个应检班次"), "error")
        return redirect(url_for("admin.devices"))
    note = f"批量设置（{scope_text}）" + (f"：{request.form.get('note').strip()}" if request.form.get("note", "").strip() else "")
    for device in selected:
        change_shift_plan(connection, device["id"], shift_plan, effective_date, current_username(), note)
    _commit_and_publish(connection)
    flash(f"已为 {len(selected)} 台设备登记应检班次「{shift_plan_names(shift_plan)}」，{effective_date} 起生效", "ok")
    return redirect(url_for("admin.devices"))


@admin_pages.route("/devices/batch-team", methods=["POST"])
@require_permission("manage_teams")
def device_batch_team():
    """批量归属/改归属班组（需求§9）。班组只是分组维度，不涉及人员名单。"""
    connection = get_connection()
    selected, _ = _selected_devices(connection)
    team = request.form.get("team", "").strip()
    if not selected:
        flash("没有选中任何设备", "error")
        return redirect(url_for("admin.devices"))
    wrong_division = [d["code"] for d in selected
                      if team and not connection.execute("SELECT 1 FROM teams WHERE name=? AND division=?",
                                                          (team, d["division"])).fetchone()]
    if wrong_division:
        flash(f"班组「{team}」在这些设备所属事业部下不存在，请先建班组：{'、'.join(wrong_division)}", "error")
        return redirect(url_for("admin.devices"))
    for device in selected:
        connection.execute("UPDATE devices SET team=? WHERE id=?", (team, device["id"]))
        record_audit(connection, current_username(), "改设备班组", f"{device['code']}：{device['team'] or '无'} → {team or '无'}")
    _commit_and_publish(connection)
    flash(f"已把 {len(selected)} 台设备归入班组「{team or '（无班组）'}」", "ok")
    return redirect(url_for("admin.devices"))


@admin_pages.route("/devices/<int:device_id>")
def device_detail(device_id):
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    today = factory_now().date()
    plans = connection.execute("SELECT * FROM device_shift_plans WHERE device_id=? ORDER BY effective_date DESC, id DESC",
                               (device_id,)).fetchall()
    periods = connection.execute("SELECT * FROM device_status_periods WHERE device_id=? ORDER BY first_day DESC, id DESC",
                                 (device_id,)).fetchall()
    template = connection.execute("SELECT name FROM templates WHERE id=?", (device["template_id"],)).fetchone()
    transfers = connection.execute("SELECT * FROM device_transfers WHERE device_id=? ORDER BY id DESC", (device_id,)).fetchall()
    grants = connection.execute("SELECT * FROM device_history_grants WHERE device_id=? ORDER BY id DESC",
                                (device_id,)).fetchall()
    known_divisions = sorted({row["division"] for row in connection.execute("SELECT DISTINCT division FROM devices")})
    return render_template(
        "device_detail.html", device=device, plans=plans, periods=periods, template=template,
        plan_text=shift_plan_names(current_shift_plan(connection, device_id, today)),
        status=device_status_on(connection, device_id, today), shift_plan_names=shift_plan_names,
        shift_keys=SHIFT_KEYS_IN_ORDER, shift_name=shift_name, exempt_statuses=DEVICE_EXEMPT_STATUSES,
        earliest=earliest_effective_date(today), today=today, open_events=open_events_of_device(connection, device_id),
        open_event_actions=OPEN_EVENT_ACTIONS, transfers=transfers, grants=grants, known_divisions=known_divisions,
        fill_url=(f"{collector_base_url()}/f/{device['qr_token']}"
                  if can("manage_qr_codes") and not device["retired_at"] else None),
        token_history=token_history_of(connection, device_id) if can("manage_qr_codes") else [],
        reissue_reasons=REISSUE_REASONS, reissue_detail_max=REISSUE_DETAIL_MAX_CHARS, layouts=LAYOUTS,
        bindings=binding_history(connection, device_id),
        # 工单 #11：编号复用的同编号其他档案（第 5 条）、停用恢复记录（第 7 条）、铭牌损毁豁免期（第 6 条）
        namesakes=connection.execute("SELECT id, code, name, retired_at FROM devices WHERE code=? AND id<>? ORDER BY id",
                                     (device["code"], device_id)).fetchall(),
        restorations=connection.execute("SELECT * FROM device_restorations WHERE device_id=? ORDER BY id DESC",
                                        (device_id,)).fetchall(),
        waivers=plate_waivers.waivers_of(connection, device_id),
        active_waiver=plate_waivers.active_waiver(connection, device_id, factory_now()),
        waiver_max_days=plate_waivers.PLATE_WAIVER_MAX_DAYS, code_in_use=find_active_device_by_code(connection, device["code"]))


@admin_pages.route("/devices/<int:device_id>/shift-plan", methods=["POST"])
@require_permission("set_shift_plan")
def device_shift_plan(device_id):
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    shift_plan = ",".join(key for key in SHIFT_KEYS_IN_ORDER if key in request.form.getlist("shifts"))
    effective_date, error = _effective_date_from_form()
    if error or not shift_plan:
        flash(error or "至少选一个应检班次", "error")
    else:
        change_shift_plan(connection, device_id, shift_plan, effective_date, current_username(),
                          request.form.get("note", "").strip() or "单台设置")
        _commit_and_publish(connection)
        flash(f"{device['code']} 应检班次改为「{shift_plan_names(shift_plan)}」，{effective_date} 起生效", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


@admin_pages.route("/devices/<int:device_id>/status", methods=["POST"])
@require_permission("set_device_status")
def device_status(device_id):
    """设定闲置/封存/停运（带起止期）或恢复在用（需求§8①）。

    起始日最早为今天（工单 #4 第 1 条 Q1 当天生效，已出结论的班次不追溯改写）。
    转为非在用状态时，有未关闭的异常事件须选「保持挂起」或「随停用人工关闭」（第 6 条③）。已停用（报废）的设备不能再改状态。
    """
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    status = request.form.get("status")
    first_day, error = _effective_date_from_form("first_day")
    last_day = parse_date_or_none(request.form.get("last_day"))
    note = request.form.get("note", "").strip()
    action, event_problem = (None, None)
    if status in DEVICE_EXEMPT_STATUSES:
        action, event_problem = _open_event_action_problem(connection, device_id)
    if device["retired_at"]:
        flash("设备已停用（报废），状态不能再改", "error")
    elif status not in DEVICE_STATUSES:
        flash("状态不对", "error")
    elif error:
        flash(error, "error")
    elif last_day and last_day < first_day:
        flash("止期不能早于起始日", "error")
    elif not note:
        flash("请填写变更说明（状态变更要留痕）", "error")
    elif event_problem:
        flash(event_problem, "error")
    else:
        if action:
            handle_open_events_on_stop(connection, device_id, action, current_username(), f"转{status}")
        set_device_status(connection, device_id, status, first_day, current_username(), note, last_day)
        _commit_and_publish(connection)
        flash(f"{device['code']} 自 {first_day} 起为「{status}」" + (f"，至 {last_day}" if last_day else "")
              + (f"；未关闭的异常事件已{OPEN_EVENT_ACTIONS[action]}" if action else ""), "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


def _active_exemption_or_404(connection, device_id, period_id):
    """首页到期提醒操作的对象：本设备、还没结束（止期不早于今天）、设了止期的免检区间；否则 404。"""
    period = connection.execute(
        "SELECT * FROM device_status_periods WHERE id=? AND device_id=? AND last_day IS NOT NULL AND last_day>=? "
        "AND first_day<=last_day", (period_id, device_id, str(factory_now().date()))).fetchone()
    if period is None or period["status"] not in DEVICE_EXEMPT_STATUSES:
        abort(404)
    return period


@admin_pages.route("/devices/<int:device_id>/status-periods/<int:period_id>/confirm-end", methods=["POST"])
@require_permission("set_device_status")
def exemption_confirm_end(device_id, period_id):
    """到期提醒「按期恢复在用（确认）」（工单 #12 第 10 条）：止期不变，到期后自动恢复点检，提醒消失。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    period = _active_exemption_or_404(connection, device_id, period_id)
    confirm_exemption_end(connection, period, current_username())
    connection.commit()
    flash(f"{device['code']} 的{period['status']}免检 {period['last_day']} 到期，次日 00:00 起恢复点检（已确认）", "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("monitoring.dashboard")))


@admin_pages.route("/devices/<int:device_id>/status-periods/<int:period_id>/extend", methods=["POST"])
@require_permission("set_device_status")
def exemption_extend(device_id, period_id):
    """到期提醒「一键延期」（工单 #12 第 10 条）：止期往后推 1/3/7 天，留痕并重发采集端配置（扫码页显示新止期）。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    period = _active_exemption_or_404(connection, device_id, period_id)
    try:
        days = int(request.form.get("days", ""))
    except ValueError:
        days = 0
    if days not in EXTEND_DAY_CHOICES:
        flash("延期天数不对", "error")
    else:
        new_last = extend_exemption(connection, period, days, current_username())
        _commit_and_publish(connection)
        flash(f"{device['code']} 的{period['status']}免检延期 {days} 天，至 {new_last}", "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("monitoring.dashboard")))


@admin_pages.route("/devices/<int:device_id>/retire", methods=["POST"])
@require_permission("set_device_status")
def device_retire(device_id):
    """停用（报废）设备（工单 #4 第 8 条）：只许停用不许删除，历史全部保留；二维码令牌即刻作废；
    有未关闭的异常事件须二选一处置（第 6 条③）。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    reason = request.form.get("reason", "").strip()[:200]
    action, event_problem = _open_event_action_problem(connection, device_id)
    if device["retired_at"]:
        flash("设备已经停用", "error")
    elif not reason:
        flash("请填写停用（报废）原因", "error")
    elif event_problem:
        flash(event_problem, "error")
    else:
        if action:
            handle_open_events_on_stop(connection, device_id, action, current_username(), "停用（报废）")
        retire_device(connection, device, factory_now().date(), current_username(), reason)
        _commit_and_publish(connection)
        flash(f"{device['code']} 已停用（报废）：二维码令牌已作废，采集端收到新配置后旧标签扫码即提示无效；历史记录全部保留", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


@admin_pages.route("/devices/<int:device_id>/restore", methods=["POST"])
@require_permission("restore_device")
def device_restore(device_id):
    """停用（报废）设备恢复入口（工单 #11 第 7 条，管理员）：状态当天改回在用、重新生成二维码令牌、留痕；
    同编号已被新设备复用时拒绝（规则见 main/device_registry.restore_device）。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    try:
        token = restore_device(connection, device, current_username(), request.form.get("reason", ""), factory_now().date())
    except ValueError as problem:
        flash(f"未恢复：{problem}", "error")
        return redirect(url_for("admin.device_detail", device_id=device_id))
    _commit_and_publish(connection)
    flash(f"{device['code']} 已恢复在用：重新生成了二维码（新令牌 {token[:6]}…），旧标签仍然无效。"
          f"请在本页「打印标签」打出新标签贴到设备上；今天尚未出结论的班次起恢复应检", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id) + "#labels")


@admin_pages.route("/devices/<int:device_id>/plate-waiver", methods=["POST"])
@require_permission("set_plate_waiver")
def device_plate_waiver(device_id):
    """设 / 撤销铭牌损毁临时豁免期（工单 #11 第 6 条，规则见 main/plate_waivers.py）。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    try:
        if request.form.get("revoke"):
            plate_waivers.revoke_waiver(connection, device, request.form.get("revoke", type=int), current_username(),
                                        request.form.get("note", ""))
            message = "已撤销铭牌豁免：之后提交的记录铭牌编号读不清重新按标红处理"
        else:
            days = request.form.get("days", type=int)
            plate_waivers.set_waiver(connection, device, days, request.form.get("reason", ""), current_username())
            message = (f"已设铭牌损毁豁免 {days} 天：期间铭牌编号读不清只提示、不标红；指纹查重、拍摄时间、错拍他机等校验照旧；"
                       f"到期自动恢复")
    except ValueError as problem:
        flash(f"未生效：{problem}", "error")
        return redirect(url_for("admin.device_detail", device_id=device_id) + "#plate-waiver")
    connection.commit()
    flash(message, "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id) + "#plate-waiver")


# 试点标签最长字数：够写「首批试点（精密加工）」之类，设备名单一列放得下
PILOT_TAG_MAX_CHARS = 30


@admin_pages.route("/devices/<int:device_id>/pilot-tag", methods=["POST"])
@require_permission("manage_pilot")
def device_pilot_tag(device_id):
    """设备试点标签（工单 #11 第 8 条）：纸电双轨对账与试运行清库按它圈定范围；留空即移出试点。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    tag = request.form.get("pilot_tag", "").strip()[:PILOT_TAG_MAX_CHARS]
    connection.execute("UPDATE devices SET pilot_tag=? WHERE id=?", (tag or None, device_id))
    record_audit(connection, current_username(), "设试点标签",
                 f"{device['code']}（device_id={device_id}）：{device['pilot_tag'] or '无'} → {tag or '无'}")
    connection.commit()
    flash(f"{device['code']} 试点标签已设为「{tag}」" if tag else f"{device['code']} 已移出试点", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


@admin_pages.route("/devices/<int:device_id>/transfer", methods=["POST"])
@require_permission("transfer_device")
def device_transfer(device_id):
    """跨事业部调拨（工单 #4 第 8 条）：已有记录的归属是生成时固化的，统计不随调拨回溯漂移；
    新事业部默认只看调拨之后的记录，调拨前历史由管理员在本页授权。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    to_division = request.form.get("to_division", "").strip()
    to_team = request.form.get("to_team", "").strip()
    reason = request.form.get("reason", "").strip()[:200]
    if not to_division or not reason:
        flash("调入事业部与调拨原因必填", "error")
    elif to_division == device["division"] and to_team == (device["team"] or ""):
        flash("调入事业部/班组与现在相同", "error")
    else:
        transfer_device(connection, device, to_division, to_team, current_username(), reason)
        _commit_and_publish(connection)
        flash(f"{device['code']} 已调拨到 {to_division}{('/' + to_team) if to_team else ''}；调拨前的记录仍记在原事业部名下", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


@admin_pages.route("/devices/<int:device_id>/history-grant", methods=["POST"])
@require_permission("grant_device_history")
def device_history_grant(device_id):
    """授权/撤销某事业部查看该设备调拨前的历史记录（工单 #4 第 8 条：历史可见权由管理员显式配置）。"""
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    division = request.form.get("division", "").strip()
    if request.form.get("revoke"):
        connection.execute("UPDATE device_history_grants SET revoked_by=?, revoked_at=? WHERE id=? AND device_id=?",
                           (current_username(), now_text(), request.form.get("revoke", type=int), device_id))
        record_audit(connection, current_username(), "撤销调拨前历史可见权", f"{device['code']}")
        connection.commit()
        flash("已撤销", "ok")
    elif not division:
        flash("请选择事业部", "error")
    else:
        connection.execute("INSERT INTO device_history_grants(device_id, division, granted_by, granted_at) VALUES (?,?,?,?)",
                           (device_id, division, current_username(), now_text()))
        record_audit(connection, current_username(), "授权调拨前历史可见", f"{device['code']} → {division}")
        connection.commit()
        flash(f"已授权 {division} 查看 {device['code']} 调拨前的历史记录", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id))


# ---------------------------------------------------------------- 二维码令牌与标签（工单 #6）

def _qr_png(text):
    buffer = io.BytesIO()
    qrcode.make(text).save(buffer, format="PNG")
    return buffer.getvalue()


def _fill_url(device):
    """二维码里写的采集端填表地址：只含随机令牌（需求「其他已讨论要点」）。"""
    return f"{collector_base_url()}/f/{device['qr_token']}"


@admin_pages.route("/devices/<int:device_id>/qr.png")
@require_permission("manage_qr_codes")
def device_qr(device_id):
    device = device_in_scope_or_404(get_connection(), device_id)
    if device["retired_at"]:
        abort(404)  # 停用设备的令牌是从未下发的占位值，不给出二维码
    return send_file(io.BytesIO(_qr_png(_fill_url(device))), mimetype="image/png")


@admin_pages.route("/devices/<int:device_id>/reissue-token", methods=["POST"])
@require_permission("manage_qr_codes")
def device_reissue_token(device_id):
    """令牌作废重发（工单 #6 第 1 条）：须选原因（可补充说明），旧令牌在主系统即刻作废、随配置包在采集端生效。

    越权（别的事业部的设备）由 device_in_scope_or_404 拒绝（404，不泄露设备是否存在）。
    """
    connection = get_connection()
    device = device_in_scope_or_404(connection, device_id)
    try:
        reason = compose_reissue_reason(request.form.get("reason"), request.form.get("detail"))
        reissue_qr_token(connection, device, current_username(), reason)
    except ValueError as problem:
        flash(f"没有作废：{problem}", "error")
        return redirect(url_for("admin.device_detail", device_id=device_id))
    _commit_and_publish(connection)
    flash(f"{device['code']} 的旧二维码已作废（主系统即刻生效；采集端收到新配置后旧标签扫码提示「已作废，请使用新标签」）。"
          f"请马上在本页「打印标签」打出新标签换贴，并撕掉旧标签", "ok")
    return redirect(url_for("admin.device_detail", device_id=device_id) + "#labels")


def _label_devices(connection):
    """按页面参数挑要打印的设备（只在当前账号范围内、不含已停用设备）。返回 (设备列表, 问题提示)。

    参数：device_id 单台补打；否则 division（可空=范围内全部）+ team（可空=该范围内全部班组，「（未分班组）」
    即没有班组的设备）。设备员指定别的事业部时直接拒绝（工单 #6 第 3 条：越权服务端拒绝）。
    """
    device_id = request.args.get("device_id", type=int)
    if device_id:
        device = device_in_scope_or_404(connection, device_id)
        return ([device], None) if not device["retired_at"] else ([], f"{device['code']} 已停用（报废），不再打印标签")
    division = request.args.get("division", "").strip()
    team = request.args.get("team", "").strip()
    if division and not division_allowed(division):
        abort(404)
    where, args = ["retired_at IS NULL"], []
    if division:
        where.append("division=?")
        args.append(division)
    if team == NO_TEAM:
        where.append("(team IS NULL OR team='')")
    elif team:
        where.append("team=?")
        args.append(team)
    devices = visible_devices(connection, " AND ".join(where), args)
    return devices, (None if devices else "所选范围内没有可打印标签的设备")


@admin_pages.route("/labels")
@require_permission("manage_qr_codes")
def labels():
    """标签打印页（工单 #6 第 2 条）：选范围 → 预览分组 → 按纸张版式下载 PDF 打印。

    单台补打（设备详情页、新增设备后跳来）与按事业部/班组批量打印共用本页。
    """
    connection = get_connection()
    devices, problem = _label_devices(connection)
    clause, args = division_scope_sql("division")
    teams = connection.execute(f"SELECT DISTINCT division, team FROM devices WHERE retired_at IS NULL{clause}"
                               " ORDER BY division, team", args).fetchall()
    single = request.args.get("device_id", type=int)
    return render_template(
        "labels.html", groups=group_devices(devices), problem=problem, layouts=LAYOUTS, default_layout=DEFAULT_LAYOUT,
        divisions=sorted({row["division"] for row in teams}), teams=teams, single=single, no_team=NO_TEAM,
        selected={"division": request.args.get("division", ""), "team": request.args.get("team", "")},
        query={key: value for key, value in request.args.items() if key in ("device_id", "division", "team")},
        collector_url=collector_base_url())


@admin_pages.route("/labels.pdf")
@require_permission("manage_qr_codes")
def labels_pdf():
    """标签 PDF：layout 选纸张版式（A4 网格不干胶纸 / 热敏纸），start_cell 为 A4 纸从第几格开始打（从 1 数，
    跳过已用格；热敏纸忽略），no_checklist=1 不要每组的张贴核对单。"""
    connection = get_connection()
    devices, problem = _label_devices(connection)
    layout = request.args.get("layout", DEFAULT_LAYOUT)
    if layout not in LAYOUTS:
        layout = DEFAULT_LAYOUT
    if problem:
        flash(problem, "error")
        return redirect(url_for("admin.labels", **{k: v for k, v in request.args.items() if k != "layout"}))
    start_cell = request.args.get("start_cell", 1, type=int) or 1
    pdf = render_labels_pdf(devices, layout, _fill_url, skip_cells=start_cell - 1,
                            checklist=request.args.get("no_checklist") != "1")
    scope = devices[0]["code"] if len(devices) == 1 else (request.args.get("team") or request.args.get("division")
                                                          or "全部")
    # 留痕只列前 AUDIT_LABEL_CODES_SHOWN 个设备编号：按事业部批量打印一次可能上百台，全列会把审计页的一个单元格撑到
    # 上千字；张数与打印范围（单台编号 / 班组 / 事业部 / 全部）完整记下，具体是哪些设备可按范围在设备名单里复原
    record_audit(connection, current_username(), "打印二维码标签",
                 f"{len(devices)} 张（{LAYOUTS[layout].name}，范围：{scope}）："
                 + "、".join(d["code"] for d in devices[:AUDIT_LABEL_CODES_SHOWN])
                 + ("…" if len(devices) > AUDIT_LABEL_CODES_SHOWN else ""))
    filename = f"二维码标签-{scope}-{factory_now():%Y%m%d}.pdf"
    # 工单 #11 第 1 条：二维码批量打印强制记导出审计（操作人、时间、范围、张数），提交成功才交出 PDF
    record_export(connection, current_username(), EXPORT_LABELS,
                  f"{scope_label()}；范围：{scope}；版式：{LAYOUTS[layout].name}；"
                  + "、".join(d["code"] for d in devices[:AUDIT_LABEL_CODES_SHOWN])
                  + ("…" if len(devices) > AUDIT_LABEL_CODES_SHOWN else ""), len(devices), "张标签", filename)
    connection.commit()
    return send_file(io.BytesIO(pdf), mimetype="application/pdf", as_attachment=True, download_name=filename)


@admin_pages.route("/qrprint")
@require_permission("manage_qr_codes")
def qr_print():
    """旧的二维码打印页地址（v0 起的书签）转到标签打印页。"""
    return redirect(url_for("admin.labels"))


# ---------------------------------------------------------------- 班组（需求§9）

@admin_pages.route("/teams", methods=["GET", "POST"])
def teams():
    connection = get_connection()
    own = scope_divisions()
    if request.method == "POST":
        if not can("manage_teams"):
            return render_template("message.html", title="无权操作", message="当前账号不能建班组。"), 403
        name = request.form.get("name", "").strip()
        team_division = request.form.get("division", "").strip() or (own[0] if own and len(own) == 1 else "")
        if not name or not team_division:
            flash("班组名称与事业部必填", "error")
        elif not division_allowed(team_division):
            flash("只能在本人负责的事业部下建班组", "error")
        else:
            connection.execute("INSERT OR IGNORE INTO teams(name, division, leader) VALUES (?,?,?)",
                               (name, team_division, request.form.get("leader", "").strip()))
            record_audit(connection, current_username(), "建班组", f"{team_division}/{name}")
            connection.commit()
            flash(f"已建班组 {team_division}/{name}", "ok")
        return redirect(url_for("admin.teams"))
    rows = connection.execute(
        "SELECT t.*, (SELECT COUNT(*) FROM devices d WHERE d.team=t.name AND d.division=t.division) AS device_count "
        "FROM teams t WHERE 1=1" + division_scope_sql("t.division")[0] + " ORDER BY t.division, t.name",
        division_scope_sql("t.division")[1]).fetchall()
    return render_template("teams.html", rows=rows)


# ---------------------------------------------------------------- 点检模板（需求§1；工单 #10 版本化与核对编辑页）
# 查看（模板清单、历史版本只读）对已登录的后台账号开放；导入、编辑、发布、删项前迁移异常事件归管理员。

# 核对编辑页一次最多编辑多少个点检项（防止误贴整张表把页面撑爆；真实点检表一般二三十项）
DRAFT_MAX_ITEMS = 200


@admin_pages.route("/templates", methods=["GET", "POST"])
def templates():
    """模板清单；POST 上传 Excel → 解析成草稿 → 跳到核对编辑页（工单 #10 第 6 条：确认后才发布，不再上传即生效）。"""
    connection = get_connection()
    if request.method == "POST":
        if not can("manage_templates"):
            return render_template("message.html", title="无权操作", message="只有管理员能导入模板。"), 403
        upload = _read_upload("file")
        if upload is None:
            flash("请先选择 Excel 文件", "error")
            return redirect(url_for("admin.templates"))
        try:
            name, items = parse_template(upload[0], fallback_title=upload[1])
            draft_id = create_draft(connection, name, items, current_username(), SOURCE_EXCEL)
        except (ExcelFormatError, DraftProblem) as error:
            flash(f"解析失败：{error}", "error")
            return redirect(url_for("admin.templates"))
        connection.commit()
        flash(f"已解析「{name}」共 {len(items)} 个点检项，尚未生效：请逐项核对填法、范围与开闭、是否必填和排序，"
              f"对照右侧手机预览确认无误后点「发布为新版本」", "ok")
        return redirect(url_for("admin.template_draft", draft_id=draft_id))
    cards = []
    for template in connection.execute("SELECT * FROM templates ORDER BY name"):
        cards.append({"template": template, "item_rows": active_items(connection, template["id"]),
                      "bound_devices": connection.execute("SELECT COUNT(*) FROM devices WHERE template_id=? "
                                                          "AND retired_at IS NULL", (template["id"],)).fetchone()[0]})
    drafts = connection.execute("SELECT * FROM template_drafts WHERE state=? ORDER BY id DESC", (DRAFT_OPEN,)).fetchall()
    return render_template("templates.html", cards=cards, drafts=drafts, fill_kind_names=FILL_KIND_NAMES,
                           range_text=range_text)


@admin_pages.route("/templates/<int:template_id>/edit", methods=["POST"])
@require_permission("manage_templates")
def template_edit(template_id):
    """以现行版本为底起草，进核对编辑页修改（发布后成为新版本）。"""
    connection = get_connection()
    try:
        draft_id = draft_from_current(connection, template_id, current_username())
    except DraftProblem as problem:
        flash(str(problem), "error")
        return redirect(url_for("admin.templates"))
    connection.commit()
    return redirect(url_for("admin.template_draft", draft_id=draft_id))


def _items_from_form(form):
    """把核对编辑页的表单还原成草稿逐项定义（行顺序按「排序」号，号相同按页面原顺序；勾「删除」的行去掉）。"""
    rows = []
    for index in range(min(int(form.get("row_count", "0") or 0), DRAFT_MAX_ITEMS)):
        prefix = f"r{index}_"
        if form.get(prefix + "delete") == "1" or not form.get(prefix + "name", "").strip():
            continue
        item_id = form.get(prefix + "item_id", "")
        try:
            order = float(form.get(prefix + "order") or index + 1)
        except ValueError:
            order = index + 1
        rows.append((order, index, {
            "item_id": int(item_id) if item_id.isdigit() else None,
            "part": form.get(prefix + "part", ""), "name": form.get(prefix + "name", ""),
            "standard": form.get(prefix + "standard", ""), "method": form.get(prefix + "method", ""),
            "fill_kind": form.get(prefix + "fill_kind", ""),
            "range_low": form.get(prefix + "range_low", ""), "range_high": form.get(prefix + "range_high", ""),
            "low_inclusive": form.get(prefix + "low_inclusive") == "1",
            "high_inclusive": form.get(prefix + "high_inclusive") == "1",
            "range_unit": form.get(prefix + "range_unit", ""), "required": form.get(prefix + "required") == "1",
            "safety_critical": form.get(prefix + "safety_critical") == "1",   # 关键安全项（工单 #12 第 2 条）
            "range_source": form.get(prefix + "range_source", "")}))
    return [item for _, _, item in sorted(rows, key=lambda row: (row[0], row[1]))]


def _draft_page(connection, draft, items, blocking=None, status=200):
    """核对编辑页：左边逐项可改，右边手机端填写效果实时预览；blocking=挡住发布的未关闭异常事件（工单 #10 第 4 条）。"""
    current = active_items(connection, draft["template_id"]) if draft["template_id"] else []
    kept_ids = {item.get("item_id") for item in items if item.get("item_id")}
    # 迁移目标：本草稿里保留下来的原有点检项（有编号的才能接收迁移）
    targets = [row for row in current if row["id"] in kept_ids]
    removed = [row for row in current if row["id"] not in kept_ids]
    attempted = blocking is not None   # 是点了「发布」被拦下，还是打开页面时预先列出
    if blocking is None and draft["state"] == DRAFT_OPEN:
        # 工单 #11（#10 裁定第 3 条落码时顺带）：打开核对页就列出挡发布的事件与三种处置，不必先点一次「发布」被拦才看到
        blocking = blocking_open_events(connection, draft["template_id"], kept_ids)
    return render_template("template_draft.html", draft=draft, items=items, fill_kinds=FILL_KIND_NAMES,
                           numeric=FILL_KIND_NUMERIC, removed=removed, blocking=blocking or [], targets=targets,
                           current_names={row["id"]: row["name"] for row in current}, attempted=attempted,
                           editable=draft["state"] == DRAFT_OPEN and can("manage_templates")), status


@admin_pages.route("/templates/drafts/<int:draft_id>", methods=["GET", "POST"])
def template_draft(draft_id):
    """核对编辑页（工单 #10 第 6 条）：保存修改 / 发布为新版本 / 放弃草稿。"""
    connection = get_connection()
    draft, items = load_draft(connection, draft_id)
    if draft is None:
        abort(404)
    if request.method == "GET":
        return _draft_page(connection, draft, items)
    if not can("manage_templates"):
        return render_template("message.html", title="无权操作", message="只有管理员能修改与发布模板。"), 403
    if draft["state"] != DRAFT_OPEN:
        flash("这份草稿已发布或已放弃，不能再改", "error")
        return redirect(url_for("admin.template_draft", draft_id=draft_id))
    action = request.form.get("action")
    if action == "discard":
        discard_draft(connection, draft_id, current_username())
        connection.commit()
        flash(f"已放弃草稿「{draft['template_name']}」，现行模板不受影响", "ok")
        return redirect(url_for("admin.templates"))
    items = _items_from_form(request.form)
    save_draft_items(connection, draft_id, items)
    if action != "publish":
        connection.commit()
        flash("已保存核对修改（尚未发布，采集端仍用现行版本）", "ok")
        return redirect(url_for("admin.template_draft", draft_id=draft_id))
    try:
        template_id, version_no, summary = publish_draft(connection, draft_id, current_username())
    except TemplateChangeBlocked as blocked:
        connection.commit()   # 核对修改照样保存，只是没发布
        flash(f"未发布：要删除的点检项上还有 {len(blocked.events)} 条未关闭的异常事件。请先处置："
              f"设备部门/事业部设备员在「异常事件」页确认恢复，或在下方迁移到保留的点检项，"
              f"或在下方由管理员「因删项行政关闭」（留痕并通知），再发布。", "error")
        return _draft_page(connection, load_draft(connection, draft_id)[0], items, blocking=blocked.events, status=409)
    except DraftProblem as problem:
        connection.commit()
        flash(f"未发布：{problem}", "error")
        return _draft_page(connection, load_draft(connection, draft_id)[0], items, status=400)
    _commit_and_publish(connection)
    flash(f"模板「{draft['template_name']}」已发布为 v{version_no} 并立即生效，已下发采集端。"
          f"历史记录仍按各自固化的版本解释，不会重算。变更：{summary.replace(chr(10), '；')}", "ok")
    return redirect(url_for("admin.template_versions", template_id=template_id))


@admin_pages.route("/templates/drafts/<int:draft_id>/migrate-event", methods=["POST"])
@require_permission("manage_templates")
def template_draft_migrate_event(draft_id):
    """删项护栏（工单 #10 第 4 条）：把挡住发布的异常事件迁移到本草稿保留的另一项（按设备逐条迁移、留痕）。"""
    connection = get_connection()
    draft, items = load_draft(connection, draft_id)
    if draft is None or draft["state"] != DRAFT_OPEN:
        abort(404)
    event = connection.execute("SELECT * FROM abnormal_events WHERE id=? AND state='open'",
                               (request.form.get("event_id", type=int),)).fetchone()
    kept_ids = {item.get("item_id") for item in items if item.get("item_id")}
    target_id = request.form.get("to_item_id", type=int)
    if event is None:
        flash("该异常事件不存在或已关闭", "warn")
    elif target_id not in kept_ids:
        flash("只能迁移到本草稿里保留的原有点检项", "error")
    else:
        try:
            successor = migrate_item_events(connection, event, target_id, current_username(),
                                            request.form.get("reason", ""))
        except DraftProblem as problem:
            flash(f"未迁移：{problem}", "error")
        else:
            connection.commit()
            flash(f"已把该设备「{event['item_name']}」的未关闭异常事件迁移到保留项（接续事件 #{successor}，"
                  f"开始时刻与 ERP 单号不变），原事件留档不计", "ok")
    return redirect(url_for("admin.template_draft", draft_id=draft_id))


@admin_pages.route("/templates/drafts/<int:draft_id>/close-event", methods=["POST"])
@require_permission("manage_templates")
def template_draft_close_event(draft_id):
    """删项护栏的第三种处置（#10 待裁定项第 3 条，工单 #11 批落码）：管理员在核对页行政关闭被删项上的未关闭事件。

    只许关「本草稿要删除的项」上的事件；标「因删项行政关闭」、必填原因、留痕并通知所属事业部设备员与设备部门；
    不等同于现场恢复确认（规则见 main/abnormal_events.close_for_item_removal）。
    """
    connection = get_connection()
    draft, items = load_draft(connection, draft_id)
    if draft is None or draft["state"] != DRAFT_OPEN:
        abort(404)
    event = connection.execute("SELECT * FROM abnormal_events WHERE id=? AND state='open'",
                               (request.form.get("event_id", type=int),)).fetchone()
    kept_ids = {item.get("item_id") for item in items if item.get("item_id")}
    removed_ids = {row["id"] for row in active_items(connection, draft["template_id"])} - kept_ids \
        if draft["template_id"] else set()
    if event is None:
        flash("该异常事件不存在或已关闭", "warn")
    elif event["item_id"] not in removed_ids:
        flash("只能在这里关闭本草稿要删除的点检项上的事件；其他事件请由设备部门/设备员在「异常事件」页处理", "error")
    else:
        device = connection.execute("SELECT * FROM devices WHERE id=?", (event["device_id"],)).fetchone()
        try:
            close_for_item_removal(connection, event, device, draft["template_name"], current_username(),
                                   request.form.get("reason", ""))
        except ValueError as problem:
            flash(f"未关闭：{problem}", "error")
        else:
            connection.commit()
            flash(f"已因删项行政关闭 {device['code']}「{event['item_name']}」的异常事件（不是现场恢复确认），"
                  f"已通知所属事业部设备员与设备部门", "ok")
    return redirect(url_for("admin.template_draft", draft_id=draft_id))


@admin_pages.route("/templates/<int:template_id>/versions")
def template_versions(template_id):
    """模板的全部历史版本（只读，工单 #10 第 1 条）：版本号、发布人、发布时刻、变更摘要；可展开看某一版的全部点检项。"""
    connection = get_connection()
    template = connection.execute("SELECT * FROM templates WHERE id=?", (template_id,)).fetchone()
    if template is None:
        abort(404)
    versions = version_rows(connection, template_id)
    chosen_no = request.args.get("v", type=int) or (versions[0]["version_no"] if versions else None)
    chosen = next((row for row in versions if row["version_no"] == chosen_no), None)
    usage = {row["template_version"]: row["n"] for row in connection.execute(
        "SELECT template_version, COUNT(*) AS n FROM submissions WHERE template_id=? GROUP BY template_version",
        (template_id,))}
    return render_template("template_versions.html", template=template, versions=versions, chosen=chosen,
                           chosen_items=version_items(chosen), usage=usage, fill_kind_names=FILL_KIND_NAMES,
                           range_text=range_text, epoch_source=SOURCE_BACKFILL)


# ---------------------------------------------------------------- 对外只读 API 令牌（工单 #5，管理员）

# 「API 令牌」页上显示最近多少条调用审计（完整记录在库表 api_access_log 里）
API_LOG_ROWS_ON_PAGE = 100


def _api_tokens_page(new_token=None):
    """令牌清单 + 签发表单 + 最近调用审计。new_token：刚签发的 (id, 明文)，只在签发后的这一次页面里显示。"""
    connection = get_connection()
    tokens = []
    for row in connection.execute("SELECT * FROM api_tokens ORDER BY revoked_at IS NOT NULL, id DESC"):
        divisions, endpoint_sets = token_scope(row)
        tokens.append({"row": row, "status": token_status(row), "divisions": divisions,
                       "endpoint_sets": sorted(endpoint_sets)})
    calls = connection.execute(f"SELECT * FROM api_access_log ORDER BY id DESC LIMIT {API_LOG_ROWS_ON_PAGE}").fetchall()
    known_divisions = sorted({row["division"] for row in connection.execute("SELECT DISTINCT division FROM devices")})
    return render_template("api_tokens.html", tokens=tokens, calls=calls, known_divisions=known_divisions,
                           endpoint_sets=ENDPOINT_SETS, photo_set=ENDPOINT_SET_PHOTO_LINKS, new_token=new_token,
                           default_days=API_TOKEN_DEFAULT_DAYS, max_days=API_TOKEN_MAX_DAYS, name_max=API_TOKEN_NAME_MAX_CHARS,
                           photo_link_seconds=API_PHOTO_LINK_SECONDS, log_rows=API_LOG_ROWS_ON_PAGE)


@admin_pages.route("/api-tokens", methods=["GET", "POST"])
@require_permission("manage_api_tokens")
def api_tokens():
    """签发令牌：必须写用途、选事业部范围（或明确勾选「全厂」）、选接口集、给有效期。

    明文令牌只在签发后的这一页显示一次（不经 flash、不进会话 Cookie），库里只存摘要；丢了只能吊销重发。
    """
    if request.method == "POST":
        form = request.form
        whole_factory = form.get("whole_factory") == "1"
        divisions = None if whole_factory else form.getlist("divisions")
        try:
            valid_days = int(form.get("valid_days") or API_TOKEN_DEFAULT_DAYS)
            token_id, plain = issue_token(get_connection(), form.get("name", ""), divisions,
                                          form.getlist("endpoint_sets"), valid_days, current_username())
        except ValueError as problem:
            flash(f"未签发：{problem}", "error")
            return redirect(url_for("admin.api_tokens"))
        get_connection().commit()
        flash(f"已签发令牌 #{token_id}。请立即复制下方明文令牌交给对接方——离开本页后无法再查看。", "ok")
        return _api_tokens_page(new_token=(token_id, plain))
    return _api_tokens_page()


@admin_pages.route("/api-tokens/<int:token_id>/revoke", methods=["POST"])
@require_permission("manage_api_tokens")
def api_token_revoke(token_id):
    """一键吊销（立即生效：之后的每次调用都会被拒）。"""
    connection = get_connection()
    reason = request.form.get("reason", "").strip()[:200] or "管理员吊销"
    if revoke_token(connection, token_id, current_username(), reason):
        connection.commit()
        flash(f"令牌 #{token_id} 已吊销，立即生效", "ok")
    else:
        flash(f"令牌 #{token_id} 不存在或早已吊销", "warn")
    return redirect(url_for("admin.api_tokens"))


@admin_pages.route("/api-tokens/revoke-all", methods=["POST"])
@require_permission("manage_api_tokens")
def api_token_revoke_all():
    """应急：全部吊销（怀疑令牌泄露时用）。"""
    connection = get_connection()
    count = revoke_all_tokens(connection, current_username(),
                              request.form.get("reason", "").strip()[:200] or "应急全部吊销")
    connection.commit()
    flash(f"已吊销全部 {count} 个有效令牌，立即生效", "ok")
    return redirect(url_for("admin.api_tokens"))


# ---------------------------------------------------------------- 身份映射（工单 #3，管理员）

@admin_pages.route("/identities", methods=["GET", "POST"])
@require_permission("manage_identities")
def identities():
    """Authelia 用户名 → 角色/事业部 映射维护。事业部设备员可勾选多个事业部（兼管）；停用后该用户只得到无权限页。

    每次保存都写留痕「身份映射变更」（改前 → 改后）。不能停用或降级自己，避免把唯一的管理员锁在门外。
    """
    connection = get_connection()
    if request.method == "POST":
        form = request.form
        username = form.get("username", "").strip()
        active = form.get("active") == "1"
        if username == current_username() and (not active or form.get("role") != ROLE_ADMIN):
            flash("不能停用自己或把自己改成非管理员（请让另一位管理员操作）", "error")
            return redirect(url_for("admin.identities"))
        divisions = form.getlist("divisions") + form.get("extra_divisions", "").replace("，", ",").split(",")
        try:
            _, after = save_mapping(connection, username, form.get("role", ""), divisions, active,
                                    form.get("display_name", ""), form.get("note", ""), current_username(), now_text())
        except MappingProblem as problem:
            flash(f"未保存：{problem}", "error")
            return redirect(url_for("admin.identities", edit=username))
        connection.commit()
        flash(f"已保存 {username} → {after}（对方下一次访问即生效）", "ok")
        return redirect(url_for("admin.identities"))
    editing = find_mapping(connection, request.args.get("edit", "")) if request.args.get("edit") else None
    known_divisions = sorted({row["division"] for row in connection.execute("SELECT DISTINCT division FROM devices")})
    return render_template("identities.html", mappings=list_mappings(connection), roles=ROLES, editing=editing,
                           known_divisions=known_divisions, staff_role=ROLE_DIVISION_STAFF)
