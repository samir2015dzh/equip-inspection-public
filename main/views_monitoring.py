# -*- coding: utf-8 -*-
"""主系统页面：登录、本班完成情况（漏检监管）、日/周/月汇总、点检月矩阵、点检月汇总包、摆渡导入记录、
后台队列与照片存储状态（工单 #2）。

在双端架构里的位置：主系统（内网）的「看」类页面——把 inspection_status / reporting 的计算结果呈现给
设备员（本事业部）与设备部门（全部）（需求§7 漏检监管、§10 周/月统计口径）。
"""
import io
import os
from datetime import timedelta

from flask import (Blueprint, abort, flash, g, jsonify, redirect, render_template, request, send_file, session,
                   url_for)
from openpyxl import Workbook

from common.business_calendar import (LATE_SUBMISSION_GRACE, SHIFT_BY_KEY, SHIFT_KEYS_IN_ORDER, factory_now,
                                      inspection_month_of, is_month_sealed, month_sealed_at, parse_date_or_none,
                                      shift_name, shift_times)
from common.task_queue import STATE_NAMES, queue_stats, retry_failed
from main import backup, database, ferry_link, fingerprint_store, photo_store, workbench
from main.accounts import ROLE_DIVISION_STAFF
from main.accounts import verify_login
from main.identity import SOURCE_GATEWAY, emergency_login_enabled
from main.config_publish import publish_collector_config
from main.audit_trail import EXPORT_MATRIX, EXPORT_MONTHLY_PACKAGE, record_export
from main.database import record_audit
from main.ferry_import import RECORD_KIND_NAMES, collect_inbox
from main.inspection_status import STATE_LABELS, STATE_MISSING, STATE_WINDOW_PASSED, ShiftLedger
from main.reporting import (DEFAULT_MATRIX_LAYOUT, MATRIX_LAYOUTS, MATRIX_LEGEND, REPORT_MODES, build_device_matrix,
                            build_period_report, generate_monthly_package, matrix_tables, report_period,
                            write_matrix_sheet)
from main.web_support import (can, current_username, division_scope_sql, safe_back_url, device_in_scope_or_404,
                              get_connection, record_scope_sql, require_permission, scope_label, visible_devices,
                              visible_from_map)

# 首页提示「导入积压」的阈值（秒）：最老一条待处理任务等待超过 5 分钟，说明后台处理跟不上或后台进程没在跑
QUEUE_BACKLOG_ALERT_SECONDS = 300

monitoring_pages = Blueprint("monitoring", __name__)


@monitoring_pages.route("/healthz")
def healthz():
    return {"ok": True}


@monitoring_pages.route("/login", methods=["GET", "POST"])
def login():
    """内置账号登录：仅开发/应急口径，默认关闭（工单 #3）。开启后每次登录成败都写留痕。"""
    if not emergency_login_enabled():
        return render_template("message.html", title="应急登录未开启",
                               message="主系统经统一认证（Authelia）登录。内置账号登录仅供开发/应急，默认关闭。"), 404
    error = ""
    if request.method == "POST":
        connection = get_connection()
        username = request.form.get("username", "").strip()[:50]
        account = verify_login(connection, username, request.form.get("password", ""))
        database.record_audit(connection, username or "（空）", "应急登录", "成功" if account else "失败：账号或密码不正确")
        connection.commit()
        if account:
            session.clear()
            session["username"] = account["username"]
            target = request.args.get("next", "")
            # 只允许站内跳转，防止登录后被带到外部网址
            return redirect(safe_back_url(target, url_for("monitoring.dashboard")))
        error = "账号或密码不正确"
    return render_template("login.html", error=error, show_demo_hint=os.environ.get("MAIN_SHOW_DEMO_HINT") == "1")


@monitoring_pages.route("/logout")
def logout():
    """退出：统一认证的身份要到 Authelia 退出（AUTHELIA_LOGOUT_URL），应急登录清本系统会话即可。"""
    account = g.get("account")
    session.clear()
    if account and account["source"] == SOURCE_GATEWAY:
        logout_url = os.environ.get("AUTHELIA_LOGOUT_URL", "")
        if logout_url:
            return redirect(logout_url)
        return render_template("message.html", title="已退出本系统会话",
                               message="统一认证的登录状态由 Authelia 管理，请关闭浏览器或到认证门户退出。")
    return redirect(url_for("monitoring.login"))


# ---------------------------------------------------------------- 本班完成情况（需求§7）

@monitoring_pages.route("/")
def dashboard():
    """某日各设备三个班次的完成状态。窗口关闭只出「未按时·待补填」提醒；本班结束 + 迟交护栏后才判漏检
    （需求§7、工单 #4 第 5 条①）。调拨进来的设备，调拨日之前的班次不显示（第 8 条）。"""
    connection = get_connection()
    now = factory_now()
    day = parse_date_or_none(request.args.get("date")) or now.date()
    devices = visible_devices(connection)
    hidden_before = visible_from_map(connection, devices)
    devices = [device for device in devices if not (hidden_before.get(device["id"]) and day < hidden_before[device["id"]])]
    ledger = ShiftLedger(connection, devices, day, day)
    rows, counts, reminders, missing = [], {}, [], []
    for device in devices:
        states = []
        for key in SHIFT_KEYS_IN_ORDER:
            state = ledger.state(device, day, key, now)
            counts[state] = counts.get(state, 0) + 1
            record = ledger.record(device["id"], day, key)
            states.append({"state": state, "label": STATE_LABELS[state][0], "css": STATE_LABELS[state][1],
                           "submission_id": record.current_submission_id if record else None,
                           "corrected": bool(record and record.corrected)})
            if state == STATE_WINDOW_PASSED:
                reminders.append((device, key, shift_times(day, key).missing_frozen_at))
            elif state == STATE_MISSING:
                missing.append((device, key))
        rows.append({"device": device, "device_status": ledger.device_status_on(device["id"], day), "states": states})
    shift_headers = [f"{SHIFT_BY_KEY[key].name} {SHIFT_BY_KEY[key].start:%H:%M}–"
                     f"{shift_times(day, key).ends_at:%H:%M}（窗口至 {shift_times(day, key).window_closes_at:%H:%M}）"
                     for key in SHIFT_KEYS_IN_ORDER]
    # 首页提示（工单 #2）：磁盘水位超限对所有人显示；队列积压/失败只对能看队列的角色显示
    queue = queue_stats(connection, failed_limit=0) if can("view_queue") else None
    clause, args = division_scope_sql("division")
    open_notices = connection.execute(f"SELECT COUNT(*) AS n FROM notifications WHERE handled_at IS NULL{clause}",
                                      args).fetchone()["n"]
    backup_alert = backup.alert_status()  # 备份连续失败告警（工单 #7 第 3 条）：对所有人显示，入口链接只给管理员
    return render_template("dashboard.html", day=day, rows=rows, counts=counts, labels=STATE_LABELS,
                           backup_alert=backup_alert, todo=_workbench(connection, now, queue),
                           extend_day_choices=workbench.EXTEND_DAY_CHOICES,
                           reminders=reminders, missing=missing, shift_headers=shift_headers, shift_name=shift_name,
                           grace_hours=LATE_SUBMISSION_GRACE.total_seconds() / 3600, open_notices=open_notices,
                           disk=photo_store.disk_status(), queue=queue, backlog_seconds=QUEUE_BACKLOG_ALERT_SECONDS)


def _workbench(connection, now, queue):
    """首页一屏待办（工单 #12 第 9、10 条，数据口径见 main/workbench.py）：始终按「此刻」算，不随上面查看的日期变。
    调拨进来的设备，调拨日之前的班次不算（与上面的完成情况表同口径）。"""
    devices = visible_devices(connection)
    hidden_before = visible_from_map(connection, devices)
    today = now.date()
    current_devices = [device for device in devices if not (hidden_before.get(device["id"]) and today < hidden_before[device["id"]])]
    device_ids = [device["id"] for device in devices]
    clause, args = record_scope_sql("COALESCE(s.division, d.division)", "f.device_id")
    flags_total, flags_high = workbench.flag_counts(connection, clause, args, g.account["role"] == ROLE_DIVISION_STAFF)
    events = workbench.open_events_by_duration(connection, device_ids)
    return {"flags_total": flags_total, "flags_high": flags_high,
            "shifts": workbench.shift_reminders(connection, current_devices, now),
            "open_events": events[:workbench.TOP_OPEN_EVENTS], "open_event_total": len(events),
            "ferry": workbench.ferry_and_queue(connection, queue),
            "expiring": workbench.expiring_exemptions(connection, device_ids, now)}


# ---------------------------------------------------------------- 日 / 周 / 月汇总（需求§7、§10）

@monitoring_pages.route("/reports")
def reports():
    """日/周/月报页面。期间切法与统计都在 reporting.report_period / build_period_report，
    对外只读 API 调的是同一对函数（工单 #5：API 不另写一套口径）。"""
    connection = get_connection()
    now = factory_now()
    mode = request.args.get("mode", "week")
    if mode not in REPORT_MODES:
        mode = "week"
    anchor = parse_date_or_none(request.args.get("date")) or now.date()
    first_day, last_day, title = report_period(mode, anchor)
    devices = visible_devices(connection)
    report = build_period_report(connection, devices, first_day, last_day, now, visible_from_map(connection, devices))
    return render_template("reports.html", mode=mode, anchor=anchor, title=title, overall=report["overall"],
                           by_division=report["by_division"], by_team=report["by_team"],
                           problem_devices=report["problem_devices"], labels=STATE_LABELS, shift_name=shift_name)


# ---------------------------------------------------------------- 点检月矩阵（需求§1、§5、§10）

@monitoring_pages.route("/matrix")
def matrix():
    connection = get_connection()
    now = factory_now()
    devices = visible_devices(connection)
    if not devices:
        return render_template("message.html", title="点检月矩阵", message="暂无设备。")
    anchor = parse_date_or_none(request.args.get("date")) or now.date()
    month = inspection_month_of(anchor)
    chosen = request.args.get("device", type=int)
    device = device_in_scope_or_404(connection, chosen) if chosen else devices[0]
    data = build_device_matrix(connection, device, month, now, visible_from_map(connection, [device]).get(device["id"]))
    previous_anchor = month.first_day - timedelta(days=1)
    next_anchor = month.last_day + timedelta(days=1)
    # 三班呈现版式（工单 #10 第 3 条）：默认按配置；页面上可临时切换，便于与项目方对比定版
    layout = request.args.get("layout") if request.args.get("layout") in MATRIX_LAYOUTS else DEFAULT_MATRIX_LAYOUT
    return render_template("matrix.html", devices=devices, device=device, matrix=data, anchor=anchor,
                           legend=MATRIX_LEGEND, previous_anchor=previous_anchor, next_anchor=next_anchor,
                           tables=matrix_tables(data, layout), layout=layout, layouts=MATRIX_LAYOUTS,
                           shift_name=shift_name)


@monitoring_pages.route("/matrix/export")
def matrix_export():
    """导出点检月矩阵 Excel：当前账号范围内每台设备一页（按班次分表的版式每台设备每个班次一页）。"""
    connection = get_connection()
    now = factory_now()
    month = inspection_month_of(parse_date_or_none(request.args.get("date")) or now.date())
    layout = request.args.get("layout") if request.args.get("layout") in MATRIX_LAYOUTS else DEFAULT_MATRIX_LAYOUT
    workbook = Workbook()
    workbook.remove(workbook.active)
    devices = visible_devices(connection)
    hidden_before = visible_from_map(connection, devices)
    for device in devices:
        write_matrix_sheet(workbook, build_device_matrix(connection, device, month, now, hidden_before.get(device["id"])),
                           layout)
    if not workbook.worksheets:
        workbook.create_sheet("无设备")
    buffer = io.BytesIO()
    workbook.save(buffer)
    buffer.seek(0)
    scope = scope_label()
    filename = f"点检月矩阵_{scope}_{month.file_label}.xlsx"
    # 工单 #11 第 1 条：批量导出强制记审计（操作人、时间、数据范围、条数），提交成功才交出文件
    record_export(connection, current_username(), EXPORT_MATRIX,
                  f"{scope}；点检月 {month.label}；版式 {layout}", len(devices), "台设备", filename)
    connection.commit()
    return send_file(buffer, as_attachment=True, download_name=filename,
                     mimetype="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")


# ---------------------------------------------------------------- 点检月汇总包（需求§7）

@monitoring_pages.route("/monthly", methods=["GET", "POST"])
@require_permission("monthly_package")
def monthly():
    """点检月汇总包：21 日 06:00 封账版 v1 自动生成；封账后的期后调整自动出修订版 v2、v3…（工单 #4 第 5 条）。

    手动按钮只用于补出：已封账但还没出封账版的、或有期后调整待出修订版的；未封账的点检月请看矩阵/报表页，
    不出汇总包（汇总包=封账归档件，不许在封账前生成后又被静默覆盖）。
    """
    connection = get_connection()
    now = factory_now()
    if request.method == "POST":
        anchor = parse_date_or_none(request.form.get("date")) or now.date()
        month = inspection_month_of(anchor)
        existing = connection.execute("SELECT * FROM monthly_packages WHERE month_label=?", (month.label,)).fetchone()
        if not is_month_sealed(month.last_day, now):
            flash(f"点检月 {month.label} 还没封账（{month_sealed_at(month):%m-%d %H:%M} 封账），暂不生成汇总包；"
                  f"进行中的数据请看点检月矩阵与月报", "error")
        elif existing and not existing["stale"]:
            flash(f"点检月 {month.label} 已是最新版 v{existing['version']}，没有新的期后调整", "warn")
        else:
            filename, version = generate_monthly_package(connection, month, current_username(), now)
            connection.commit()
            flash(f"已生成 {filename}（v{version}）", "ok")
        return redirect(url_for("monitoring.monthly"))
    packages = connection.execute("SELECT * FROM monthly_packages ORDER BY month_label DESC").fetchall()
    files = {}
    for row in connection.execute("SELECT * FROM monthly_package_files ORDER BY version"):
        files.setdefault(row["month_label"], []).append(row)
    adjustments = {}
    for row in connection.execute("SELECT * FROM post_close_adjustments ORDER BY id"):
        adjustments.setdefault(row["month_label"], []).append(row)
    return render_template("monthly.html", packages=packages, files=files, adjustments=adjustments, today=now.date())


@monitoring_pages.route("/monthly/download/<path:month_label>")
@require_permission("monthly_package")
def monthly_download(month_label):
    """下载汇总包；带 ?version=N 下载指定版本（封账版与各修订版都保留）。"""
    version = request.args.get("version", type=int)
    if version:
        row = get_connection().execute("SELECT * FROM monthly_package_files WHERE month_label=? AND version=?",
                                       (month_label, version)).fetchone()
    else:
        row = get_connection().execute("SELECT * FROM monthly_packages WHERE month_label=?", (month_label,)).fetchone()
    if row is None:
        abort(404)
    path = os.path.join(database.PATHS.monthly_dir, row["filename"])
    if not os.path.exists(path):
        abort(404)
    # 工单 #11 第 1 条：汇总包是全厂批量数据，下载同样强制记审计
    connection = get_connection()
    record_export(connection, current_username(), EXPORT_MONTHLY_PACKAGE,
                  f"全厂；点检月 {month_label}；v{row['version']}", 1, "个汇总包", row["filename"])
    connection.commit()
    return send_file(path, as_attachment=True, download_name=row["filename"])


# ---------------------------------------------------------------- 摆渡导入记录与手动操作

@monitoring_pages.route("/ferry")
@require_permission("view_ferry_log")
def ferry_log():
    """摆渡导入流水：链路状态（心跳、积压、时钟比对、最近中断）、包级流水与逐条记录结果（工单 #8）。
    拒收包保存在数据目录的 ferry-rejected 隔离区。"""
    connection = get_connection()
    rows = connection.execute("SELECT * FROM ferry_imports ORDER BY processed_at DESC LIMIT 200").fetchall()
    records = connection.execute("SELECT * FROM ferry_records ORDER BY id DESC LIMIT 200").fetchall()
    outages = connection.execute("SELECT * FROM ferry_link_outages ORDER BY id DESC LIMIT 10").fetchall()
    return render_template("ferry.html", rows=rows, records=records, outages=outages,
                           link=ferry_link.link_status(connection), record_kind_names=RECORD_KIND_NAMES,
                           heartbeat_minutes=int(ferry_link.HEARTBEAT_TIMEOUT.total_seconds() // 60))


@monitoring_pages.route("/ferry/import-now", methods=["POST"])
def ferry_import_now():
    """「立即收件」：只把收件箱里的包登记进导入队列（很快），导入本身由后台进程做，请求不等（工单 #2）。

    只是提前触发后台本来每几秒就会做的收件，任何登录账号都可点；结果只报条数，不泄露其他事业部内容。
    """
    connection = get_connection()
    added = collect_inbox(connection)
    waiting = queue_stats(connection, failed_limit=0)["waiting"]
    flash(f"已收件 {added} 个新包，后台队列里共 {waiting} 个任务待处理，导入通常在几秒内完成，刷新本页即可看到。",
          "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("monitoring.dashboard")))


# ---------------------------------------------------------------- 后台队列与照片存储（工单 #2 范围 1、3、4）

@monitoring_pages.route("/queue")
@require_permission("view_queue")
def queue():
    """后台队列状态：待处理条数、最老一条等待时长、失败列表（可重试）；照片存储分区、磁盘水位、最近轮换记录。"""
    connection = get_connection()
    rotations = connection.execute(
        "SELECT ts, detail FROM audit_log WHERE action='照片到期轮换清理' ORDER BY id DESC LIMIT 10").fetchall()
    return render_template("queue.html", stats=queue_stats(connection), state_names=STATE_NAMES,
                           disk=photo_store.disk_status(), partitions=photo_store.storage_summary(connection),
                           fingerprints=fingerprint_store.count(), rotations=rotations,
                           original_months=photo_store.ORIGINAL_RETENTION_MONTHS,
                           work_years=photo_store.WORK_COPY_RETENTION_YEARS, backlog_seconds=QUEUE_BACKLOG_ALERT_SECONDS)


@monitoring_pages.route("/queue.json")
@require_permission("view_queue")
def queue_json():
    """队列状态的机器可读版（压测脚本统计队列消化时长用）。"""
    connection = get_connection()
    stats = queue_stats(connection, failed_limit=20)
    stats["imported_packages"] = connection.execute(
        "SELECT COUNT(*) AS n FROM ferry_imports WHERE result='imported'").fetchone()["n"]
    # 工单 #8 起一个摆渡包可装多条记录：压测按「已入账的记录条数」判断本批是否导完，包数对不上提交份数
    stats["imported_records"] = connection.execute(
        "SELECT COUNT(*) AS n FROM ferry_records WHERE result='imported'").fetchone()["n"]
    stats["unprocessed_photos"] = connection.execute(
        "SELECT COUNT(*) AS n FROM photo_files WHERE processed_at IS NULL").fetchone()["n"]
    stats["disk"] = photo_store.disk_status()
    return jsonify(stats)


@monitoring_pages.route("/queue/<int:task_id>/retry", methods=["POST"])
@require_permission("retry_tasks")
def queue_retry(task_id):
    connection = get_connection()
    if retry_failed(connection, task_id):
        record_audit(connection, current_username(), "重试后台任务", f"任务 {task_id}")
        connection.commit()
        flash(f"任务 {task_id} 已放回队列，后台进程会马上重试。", "ok")
    else:
        flash(f"任务 {task_id} 不是失败状态，无需重试。", "warn")
    return redirect(url_for("monitoring.queue"))


@monitoring_pages.route("/ferry/publish-config", methods=["POST"])
@require_permission("publish_config")
def ferry_publish_config():
    filename = publish_collector_config(get_connection())
    flash(f"已生成采集端配置包 {filename}，摆渡送达后采集端自动更新。", "ok")
    return redirect(url_for("monitoring.ferry_log"))

