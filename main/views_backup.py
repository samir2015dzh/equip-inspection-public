# -*- coding: utf-8 -*-
"""主系统页面：备份与恢复（仅管理员）——工单 #7 第 2、3、4、6 条。

在双端架构里的位置：主系统（内网）管理页。页面只做三件事：改备份设置（改完即生效）、登记请求（立即备份 /
完整校验 / 恢复）、展示备份清单与执行结果。备份与恢复本身由主系统后台进程执行（main/backup.py、main/restore.py），
网页请求线程不做重活（工单 #2）。设备员与设备部门看不到入口，直接访问也是 403（第 6 条）。
所有写操作写进主库审计留痕；恢复另记进独立的恢复留痕（恢复会把主库换回备份点，见 main/backup.py 文件头）。
"""
import time
from datetime import datetime

from flask import Blueprint, abort, flash, redirect, render_template, request, url_for

from common.business_calendar import FACTORY_TIMEZONE, factory_now
from main import backup, restore
from main.database import record_audit
from main.web_support import current_username, get_connection, require_permission

backup_pages = Blueprint("backup", __name__)

PERMISSION = "manage_backup"


def _epoch_text(epoch):
    return datetime.fromtimestamp(epoch, FACTORY_TIMEZONE).strftime("%Y-%m-%d %H:%M") if epoch else ""


def _busy(requests):
    return any(row["state"] in (backup.REQUEST_PENDING, backup.REQUEST_RUNNING) for row in requests)


@backup_pages.route("/backup")
@require_permission(PERMISSION)
def overview():
    """备份与恢复首页：设置、立即备份、备份清单（时间、大小、校验状态、落点）、请求进度、恢复留痕。"""
    settings = backup.load_settings()  # 清单与备份目录的核对由后台进程做（网页进程不一定挂着备份目录）
    requests = backup.list_requests()
    coverage = restore.archive_coverage()
    return render_template(
        "backup.html", settings=settings, runs=backup.list_runs(), requests=requests, restores=backup.list_restores(),
        alert=backup.alert_status(), busy=_busy(requests), next_slot=backup.next_slot(settings, factory_now()),
        coverage_text=_epoch_text(coverage), maintenance=restore.maintenance_message(),
        default_dir=backup.default_backup_dir(), format_bytes=backup.format_bytes,
        trigger_names=backup.TRIGGER_NAMES, run_state_names=backup.RUN_STATE_NAMES,
        action_names=backup.ACTION_NAMES, request_state_names=backup.REQUEST_STATE_NAMES,
        frequency_names=backup.FREQUENCY_NAMES, weekday_names=backup.WEEKDAY_NAMES,
        limits={"retention": (backup.RETENTION_MIN_DAYS, backup.RETENTION_MAX_DAYS),
                "archive": (backup.ARCHIVE_RETENTION_MIN_DAYS, backup.ARCHIVE_RETENTION_MAX_DAYS)})


@backup_pages.route("/backup/settings", methods=["POST"])
@require_permission(PERMISSION)
def save_settings():
    """保存备份设置：改完即生效，不用改代码或配置文件、不用重启（第 2 条）。"""
    values, errors = backup.validate_settings(request.form)
    if errors:
        for error in errors:
            flash(error, "error")
        return redirect(url_for("backup.overview"))
    changes = backup.save_settings(values, current_username())
    connection = get_connection()
    record_audit(connection, current_username(), "修改备份设置", changes)
    connection.commit()
    settings = backup.load_settings()
    flash(f"备份设置已保存并生效：{settings.describe_schedule()}，备份点保留 {settings.retention_days} 天，"
          f"摆渡包归档保留 {settings.archive_retention_days} 天，备份目录 {settings.backup_dir}", "ok")
    return redirect(url_for("backup.overview"))


@backup_pages.route("/backup/run", methods=["POST"])
@require_permission(PERMISSION)
def run_now():
    ok, message = backup.submit_request(backup.ACTION_BACKUP, current_username())
    if ok:
        connection = get_connection()
        record_audit(connection, current_username(), "立即备份", "页面提交立即备份")
        connection.commit()
    flash(message, "ok" if ok else "error")
    return redirect(url_for("backup.overview"))


@backup_pages.route("/backup/<backup_id>/verify", methods=["POST"])
@require_permission(PERMISSION)
def verify(backup_id):
    if backup.find_run(backup_id) is None:
        abort(404)
    ok, message = backup.submit_request(backup.ACTION_VERIFY, current_username(), backup_id)
    flash(message, "ok" if ok else "error")
    return redirect(url_for("backup.overview"))


@backup_pages.route("/backup/<backup_id>/restore", methods=["GET", "POST"])
@require_permission(PERMISSION)
def restore_confirm(backup_id):
    """恢复的二次确认（第 4 条）：讲清会发生什么，勾选知情并再输入一遍备份编号才提交。"""
    run = backup.find_run(backup_id)
    if run is None or run["state"] != backup.RUN_OK:
        abort(404)
    coverage = restore.archive_coverage()
    if request.method == "POST":
        if request.form.get("understood") != "1" or request.form.get("typed_id", "").strip() != backup_id:
            flash("请勾选「我已了解」，并在输入框里原样再输入一遍备份编号", "error")
            return redirect(url_for("backup.restore_confirm", backup_id=backup_id))
        ok, message = backup.submit_request(backup.ACTION_RESTORE, current_username(), backup_id)
        if ok:
            connection = get_connection()
            record_audit(connection, current_username(), "提交恢复",
                         f"恢复到备份点 {backup_id}（{run['started_at'][:16]}，落点 {run['location']}）")
            connection.commit()
        flash(message, "ok" if ok else "error")
        return redirect(url_for("backup.overview"))
    archive_days = backup.load_settings().archive_retention_days
    # 备份点早于归档保留期：备份点之后、归档最早那天之前从外网导入的数据补不回来，确认页要讲清楚
    beyond_archive = run["started_epoch"] < time.time() - archive_days * 86400
    return render_template("backup_restore_confirm.html", run=run, format_bytes=backup.format_bytes,
                           trigger_names=backup.TRIGGER_NAMES, coverage_text=_epoch_text(coverage),
                           beyond_archive=beyond_archive, archive_days=archive_days)
