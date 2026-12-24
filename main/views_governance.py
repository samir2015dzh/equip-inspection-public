# -*- coding: utf-8 -*-
"""主系统页面：操作留痕与导出审计（只读）、试点纸电双轨对账（工单 #11 第 1、8 条）。

在双端架构里的位置：主系统（内网）的治理类页面，只读业务数据、不改点检记录。
  - 「操作留痕」：audit_log 与 export_audit 只读查看（设备部门、管理员）。这两张表库里只追加（触发器禁止改删，
    main/database.py），本页也只给查询，不给任何修改或删除入口——任何角色（含管理员）在应用界面都改不了留痕；
  - 「试点对账」：上传纸表登记 Excel，按试点标签或全厂范围出纸电差异（考核以纸表为准），可导出并行验收报告（记导出审计）。
试运行数据清理只有命令行（python -m main.trial_purge），不在网页上提供。
"""
import io
import json
import os

from flask import Blueprint, abort, flash, redirect, render_template, request, send_file, url_for

from common.business_calendar import factory_now, parse_date_or_none, shift_name
from main import pilot_reconciliation
from main.audit_trail import EXPORT_KINDS, EXPORT_PILOT_REPORT, audit_rows, export_rows, record_export
from main.web_support import current_username, get_connection, require_permission, visible_devices

governance_pages = Blueprint("governance", __name__)


@governance_pages.route("/audit")
@require_permission("view_audit")
def audit():
    """操作留痕（audit_log）与导出审计（export_audit），新的在前，各最多 300 条；可按关键字、操作人、导出种类筛。"""
    connection = get_connection()
    keyword = request.args.get("q", "").strip()
    actor = request.args.get("actor", "").strip()
    kind = request.args.get("kind", "")
    return render_template("audit.html", audit=audit_rows(connection, keyword or None, actor or None),
                           exports=export_rows(connection, kind if kind in EXPORT_KINDS else None, actor or None),
                           keyword=keyword, actor=actor, kind=kind, kinds=EXPORT_KINDS)


@governance_pages.route("/pilot", methods=["GET", "POST"])
@require_permission("pilot_reconcile")
def pilot():
    """试点纸电双轨对账（工单 #11 第 8 条，口径见 main/pilot_reconciliation.py）。"""
    connection = get_connection()
    tags = [row["pilot_tag"] for row in connection.execute(
        "SELECT DISTINCT pilot_tag FROM devices WHERE pilot_tag IS NOT NULL AND pilot_tag<>'' ORDER BY pilot_tag")]
    if request.method == "POST":
        tag = request.form.get("pilot_tag", "")
        first_day = parse_date_or_none(request.form.get("first_day"))
        last_day = parse_date_or_none(request.form.get("last_day"))
        upload = request.files.get("file")
        if not first_day or not last_day or last_day < first_day:
            flash("请填对日期范围", "error")
            return redirect(url_for("governance.pilot"))
        if not upload or not upload.filename:
            flash("请上传纸表登记 Excel", "error")
            return redirect(url_for("governance.pilot"))
        devices = visible_devices(connection, "pilot_tag=?", (tag,)) if tag else visible_devices(connection)
        scope_text = f"试点标签「{tag}」" if tag else "全厂（全部设备）"
        if not devices:
            flash(f"{scope_text} 下没有设备", "error")
            return redirect(url_for("governance.pilot"))
        try:
            paper, problems = pilot_reconciliation.parse_paper_sheet(io.BytesIO(upload.read()))
            summary, rows = pilot_reconciliation.reconcile(connection, devices, first_day, last_day, paper, factory_now())
        except pilot_reconciliation.PaperSheetProblem as problem:
            flash(f"未对账：{problem}", "error")
            return redirect(url_for("governance.pilot"))
        run_id = pilot_reconciliation.save_run(connection, scope_text, first_day, last_day,
                                               os.path.basename(upload.filename), summary, rows, current_username())
        connection.commit()
        unmatched = pilot_reconciliation.unmatched_paper_codes(paper, devices)
        if problems or unmatched:
            flash("纸表里有些行没有参与对账：" + "；".join(problems[:5] + ([f"不在对账范围的编号：{'、'.join(unmatched[:10])}"]
                                                                if unmatched else []))
                  + ("…" if len(problems) > 5 else ""), "warn")
        return redirect(url_for("governance.pilot_run", run_id=run_id))
    runs = connection.execute("SELECT id, scope_text, first_day, last_day, filename, created_by, created_at, summary_json "
                              "FROM pilot_reconciliations ORDER BY id DESC LIMIT 30").fetchall()
    today = factory_now().date()
    return render_template("pilot.html", tags=tags, runs=runs, today=today,
                           categories=pilot_reconciliation.CATEGORIES, loads=json.loads)


def _run_or_404(connection, run_id):
    run, summary, rows = pilot_reconciliation.load_run(connection, run_id)
    if run is None:
        abort(404)
    return run, summary, rows


@governance_pages.route("/pilot/<int:run_id>")
@require_permission("pilot_reconcile")
def pilot_run(run_id):
    connection = get_connection()
    run, summary, rows = _run_or_404(connection, run_id)
    only = request.args.get("category", "")
    shown = [row for row in rows if (row["category"] == only if only else
                                     row["category"] in pilot_reconciliation.DISCREPANCIES)]
    return render_template("pilot_run.html", run=run, summary=summary, rows=shown, only=only,
                           categories=pilot_reconciliation.CATEGORIES,
                           discrepancies=pilot_reconciliation.DISCREPANCIES, shift_name=shift_name)


@governance_pages.route("/pilot/<int:run_id>/report.xlsx")
@require_permission("pilot_reconcile")
def pilot_report(run_id):
    """并行验收报告导出（Excel），记导出审计（工单 #11 第 1 条）。"""
    connection = get_connection()
    run, summary, rows = _run_or_404(connection, run_id)
    data = pilot_reconciliation.report_workbook(run, summary, rows)
    filename = f"试点纸电对账-{run_id}-{run['first_day']}至{run['last_day']}.xlsx"
    record_export(connection, current_username(), EXPORT_PILOT_REPORT,
                  f"{run['scope_text']}；{run['first_day']}~{run['last_day']}；对账 {run_id}", len(rows), "条设备×班次", filename)
    connection.commit()
    return send_file(io.BytesIO(data), as_attachment=True, download_name=filename,
                     mimetype="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
