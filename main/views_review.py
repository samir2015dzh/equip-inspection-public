# -*- coding: utf-8 -*-
"""主系统页面：点检记录与修改留痕、后台更正与期后修订、「有疑问」标记、照片、标红复核与争议保留、
异常事件（误报作废、争议保留）、班次例外（当班/后台申报与事后补报）、系统内通知。

在双端架构里的位置：主系统（内网）的「审」类页面——设备员（本事业部）与设备部门处理采集端（外网）
送来的数据：看记录与修改历史（需求§5）、后台更正（工单 #4 第 2 条，取代原「退回」）、复核标红（需求§2）、
维护异常事件（需求§4、工单 #4 第 6 条）、查与报班次例外（需求§8②、工单 #4 第 3 条）。
点检记录、异常事件、标红、例外都按【生成时固化的归属】过滤事业部范围（工单 #4 第 8 条，web_support.record_scope_sql）。
"""
import io
import re
from datetime import timedelta

from flask import Blueprint, abort, flash, g, jsonify, redirect, render_template, request, send_file, url_for
from openpyxl import Workbook

from common.business_calendar import (SHIFT_KEYS_IN_ORDER, TIMING_NAMES, days_between, factory_now,
                                      inspection_month_of, is_month_sealed, parse_date_or_none, shift_name,
                                      shift_times)
from common.ferry_package import KIND_EXCEPTION, KIND_SUPPLEMENT
from common.photo_evidence import BROWSER_VIEWABLE_EXTENSIONS, MIME_BY_EXTENSION
from main import abnormal_events, exemption_batches, flag_review, held_records, photo_store
from main.accounts import ROLE_DIVISION_STAFF
from main.backfill import BACKFILL_ALERT_THRESHOLD, BackfillRefused, backfill_exception, backfill_statistics
from main.corrections import (CorrectionRefused, apply_correction, correction_window_problem, parse_correction_form,
                              raise_query, resolve_query, submit_post_close_revision)
from main.database import FAULT_FILE_MATCH_SQL, RECORD_STATE_SUPPLEMENT, item_fault_files, now_text, record_audit
from main.ferry_import import RECORD_KIND_NAMES, STATUS_ABNORMAL
from main.inspection_status import EXCEPTION_SOURCE_BACKEND, EXCEPTION_SOURCE_BACKFILL
from main.audit_trail import EXPORT_ABNORMAL, record_export
from main.notifications import mark_handled
from main.reporting import abnormal_event_rows, write_abnormal_sheet
from main.web_support import (current_username, device_in_scope_or_404, get_connection, record_scope_sql,
                              require_permission, division_scope_sql, safe_back_url, scope_divisions, scope_label,
                              visible_devices)

review_pages = Blueprint("review", __name__)

# 照片文件名由主系统导入时生成：32 位十六进制 + 扩展名。不符合这个格式的请求直接 404（防路径穿越）。
# heic/avif 是手机照片格式，bin 是认不出格式、原样保存待人工核查的文件（工单 #8 第 5 条）。
_PHOTO_NAME_PATTERN = re.compile(r"^[0-9a-f]{32}\.(jpg|png|webp|heic|avif|bin)$")
# 后台批量申报例外一次最多覆盖的天数，防止手滑一次免检一整年。
MAX_EXCEPTION_DAYS = 31
# 班次例外原因（需求§8②，与采集端一致；后台多一个全厂性停工）
EXCEPTION_REASONS = ("本班未开机", "停机维修", "操作者请假无人替", "全厂性停工", "其他")

SUBMISSION_SELECT = ("SELECT s.*, d.code, d.name, d.division AS device_division FROM submissions s "
                     "JOIN devices d ON d.id=s.device_id")


def submission_scope(alias="s"):
    """点检记录按固化归属过滤（工单 #4 第 8 条）。"""
    return record_scope_sql(f"COALESCE({alias}.division, d.division)", f"{alias}.device_id")


def _submission_or_404(connection, submission_id):
    clause, args = submission_scope()
    submission = connection.execute(f"{SUBMISSION_SELECT} WHERE s.id=?{clause}", (submission_id,) + args).fetchone()
    if submission is None:
        abort(404)
    return submission


# ---------------------------------------------------------------- 点检记录与修改留痕（需求§5）

@review_pages.route("/submissions")
def submissions():
    connection = get_connection()
    clause, args = submission_scope()
    device_id = request.args.get("device", type=int)
    if device_id:
        clause += " AND s.device_id=?"
        args += (device_id,)
    queried_only = request.args.get("queried") == "1"
    if queried_only:
        clause += " AND EXISTS (SELECT 1 FROM record_queries q WHERE q.submission_id=s.id AND q.resolved_at IS NULL)"
    rows = connection.execute(
        f"{SUBMISSION_SELECT} WHERE 1=1{clause} ORDER BY s.received_at DESC LIMIT 200", args).fetchall()
    abnormal_counts = {row["submission_id"]: row["n"] for row in connection.execute(
        "SELECT submission_id, COUNT(*) AS n FROM submission_items WHERE status='abnormal' GROUP BY submission_id")}
    open_queries = {row["submission_id"] for row in connection.execute(
        "SELECT submission_id FROM record_queries WHERE resolved_at IS NULL")}
    return render_template("submissions.html", rows=rows, abnormal_counts=abnormal_counts, open_queries=open_queries,
                           queried_only=queried_only, timing_names=TIMING_NAMES, shift_name=shift_name)


def _describe_item(row):
    if row is None:
        return "（无）"
    text = "异常" if row["status"] == "abnormal" else "正常"
    if row["value"]:
        text += f" {row['value']}"
    if row["note"]:
        text += f"（{row['note']}）"
    return text


def _item_changes(connection, submission, previous):
    """本版与上一版逐项比较，返回 [(点检项, 原值, 新值, 是否正常↔异常翻转)]（需求§5：保存原值/新值）。"""
    if previous is None:
        return []
    old = {row["item_name"]: row for row in connection.execute(
        "SELECT * FROM submission_items WHERE submission_id=?", (previous["id"],))}
    changes = []
    for row in connection.execute("SELECT * FROM submission_items WHERE submission_id=?", (submission["id"],)):
        before = old.get(row["item_name"])
        if _describe_item(before) != _describe_item(row):
            flipped = before is not None and before["status"] != row["status"]
            changes.append((row["item_name"], _describe_item(before), _describe_item(row), flipped))
    return changes


@review_pages.route("/submissions/<int:submission_id>")
def submission_detail(submission_id):
    connection = get_connection()
    submission = _submission_or_404(connection, submission_id)
    items = connection.execute("SELECT * FROM submission_items WHERE submission_id=? ORDER BY id", (submission_id,)).fetchall()
    # 版本链只含本班原记录的各版本；追加异常补充上报（工单 #9）不进版本链，单独列出
    versions = connection.execute(
        "SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state!=? "
        "ORDER BY version, id",
        (submission["device_id"], submission["biz_date"], submission["shift_key"], RECORD_STATE_SUPPLEMENT)).fetchall()
    supplements = [{"row": row, "reported_items": connection.execute(
        "SELECT * FROM submission_items WHERE submission_id=? ORDER BY id", (row["id"],)).fetchall()}
        for row in connection.execute(
            "SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state=? "
            "ORDER BY received_at, id",
            (submission["device_id"], submission["biz_date"], submission["shift_key"], RECORD_STATE_SUPPLEMENT))]
    history = []
    previous = None
    for version in versions:
        history.append({"version": version, "changes": _item_changes(connection, version, previous)})
        previous = version
    corrections = connection.execute(
        "SELECT * FROM record_corrections WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY id",
        (submission["device_id"], submission["biz_date"], submission["shift_key"])).fetchall()
    queries = connection.execute("SELECT * FROM record_queries WHERE submission_id IN "
                                 "(SELECT id FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=?) ORDER BY id",
                                 (submission["device_id"], submission["biz_date"], submission["shift_key"])).fetchall()
    flags = connection.execute("SELECT * FROM flags WHERE submission_id=?", (submission_id,)).fetchall()
    now = factory_now()
    day = parse_date_or_none(submission["biz_date"])
    times = shift_times(day, submission["shift_key"])
    is_current = submission["record_state"] == "current"
    correction_problem = correction_window_problem(submission, now) if is_current else "只能以当前版为底更正"
    sealed = is_month_sealed(day, now)
    names = [submission["plate_file"]] + [name for item in items for name in item_fault_files(item)]
    names = [name for name in names if name]
    # 解码不了、原样保存的照片（工单 #8 第 5 条）：页面上提示下载原件人工核对
    pending_review = {row["name"] for row in connection.execute(
        f"SELECT name FROM photo_files WHERE format_pending_review=1 AND name IN ({','.join('?' * len(names))})",
        names)} if names else set()
    return render_template("submission_detail.html", submission=submission, items=items, history=history,
                           corrections=corrections, queries=queries, flags=flags, times=times,
                           pending_review=pending_review, supplements=supplements,
                           is_supplement=submission["record_state"] == RECORD_STATE_SUPPLEMENT,
                           correction_problem=correction_problem, sealed=sealed, is_current=is_current,
                           timing_names=TIMING_NAMES, shift_name=shift_name, item_fault_files=item_fault_files)


@review_pages.route("/submissions/<int:submission_id>/correct", methods=["POST"])
@require_permission("correct_records")
def submission_correct(submission_id):
    """后台更正（工单 #4 第 2 条②，取代原「退回 → 操作者重提」）：生成新版本，原值/新值/更正人/原因全留痕。"""
    connection = get_connection()
    submission = _submission_or_404(connection, submission_id)
    problem = correction_window_problem(submission) if submission["record_state"] == "current" else "只能以当前版为底更正"
    if problem:
        flash(f"未更正：{problem}", "error")
        return redirect(url_for("review.submission_detail", submission_id=submission_id))
    items = connection.execute("SELECT * FROM submission_items WHERE submission_id=?", (submission_id,)).fetchall()
    try:
        new_id = apply_correction(connection, submission, parse_correction_form(request.form, items),
                                  request.form.get("reason", ""), current_username())
    except CorrectionRefused as refused:
        connection.rollback()
        flash(f"未更正：{refused}", "error")
        return redirect(url_for("review.submission_detail", submission_id=submission_id))
    connection.commit()
    flash("已更正：生成了新版本，原值/新值/更正人/原因已留痕；涉及正常↔异常的项已重算异常事件", "ok")
    return redirect(url_for("review.submission_detail", submission_id=new_id))


@review_pages.route("/submissions/<int:submission_id>/revise", methods=["POST"])
@require_permission("post_close_revision")
def submission_revise(submission_id):
    """期后修订单（工单 #4 第 2 条⑥）：点检月封账后修改原记录的唯一通道，该月汇总包随后出修订版。"""
    connection = get_connection()
    submission = _submission_or_404(connection, submission_id)
    if submission["record_state"] != "current":
        flash("只能以当前版为底提交期后修订单", "error")
        return redirect(url_for("review.submission_detail", submission_id=submission_id))
    items = connection.execute("SELECT * FROM submission_items WHERE submission_id=?", (submission_id,)).fetchall()
    try:
        revision_id = submit_post_close_revision(connection, submission, parse_correction_form(request.form, items),
                                                 request.form.get("reason", ""), current_username())
    except CorrectionRefused as refused:
        connection.rollback()
        flash(f"未修订：{refused}", "error")
        return redirect(url_for("review.submission_detail", submission_id=submission_id))
    connection.commit()
    flash(f"期后修订单 #{revision_id} 已生效：记录生成了修订版本，该点检月汇总包将出修订版（附期后调整说明），封账版保留", "ok")
    return redirect(url_for("review.submission_detail", submission_id=submission_id))


@review_pages.route("/submissions/<int:submission_id>/query", methods=["POST"])
@require_permission("query_records")
def submission_query(submission_id):
    """「有疑问」标记 + 备注（工单 #4 第 2 条③）：不阻塞统计，供复核跟进。"""
    connection = get_connection()
    submission = _submission_or_404(connection, submission_id)
    try:
        raise_query(connection, submission, request.form.get("note", ""), current_username())
    except CorrectionRefused as refused:
        flash(str(refused), "error")
    else:
        connection.commit()
        flash("已标记「有疑问」，可在点检记录页「只看有疑问」里跟进", "ok")
    return redirect(url_for("review.submission_detail", submission_id=submission_id))


@review_pages.route("/queries/<int:query_id>/resolve", methods=["POST"])
@require_permission("query_records")
def query_resolve(query_id):
    connection = get_connection()
    query = connection.execute("SELECT * FROM record_queries WHERE id=?", (query_id,)).fetchone()
    if query is None:
        abort(404)
    _submission_or_404(connection, query["submission_id"])
    try:
        resolve_query(connection, query, request.form.get("resolution", ""), current_username())
    except CorrectionRefused as refused:
        flash(str(refused), "error")
    else:
        connection.commit()
        flash("疑问已跟进完毕", "ok")
    return redirect(url_for("review.submission_detail", submission_id=query["submission_id"]))


@review_pages.route("/photos/<filename>")
def photo(filename):
    """查看照片：文件名格式校验 + 确认照片所属记录在当前账号范围内（按记录固化归属）。

    默认给压缩工作副本（副本没生成时给原图）；带 ?original=1 给只读归档原图，原图已到期清理时当场说明（工单 #2）。
    """
    if not _PHOTO_NAME_PATTERN.match(filename):
        abort(404)
    connection = get_connection()
    clause, args = submission_scope()
    owner = connection.execute(
        f"SELECT s.id FROM submissions s JOIN devices d ON d.id=s.device_id WHERE (s.plate_file=? OR s.id IN "
        f"(SELECT submission_id FROM submission_items WHERE {FAULT_FILE_MATCH_SQL})){clause} LIMIT 1",
        (filename, filename, filename) + args).fetchone()   # 故障照含第 2、3 张（工单 #12 第 6 条）
    if owner is None:
        abort(404)
    stored = connection.execute("SELECT * FROM photo_files WHERE name=?", (filename,)).fetchone()
    path, note = photo_store.resolve_for_view(stored, filename, want_original=request.args.get("original") == "1")
    if path is None:
        return render_template("message.html", title="照片不可查看", message=note), 404
    extension = path.rsplit(".", 1)[1]
    mimetype = MIME_BY_EXTENSION.get(extension, "application/octet-stream")
    if extension not in BROWSER_VIEWABLE_EXTENSIONS:
        # 浏览器显示不了的原件（HEIC、格式待人工核查的文件）按附件下载，供人工核对（工单 #8 第 5 条）
        return send_file(path, mimetype=mimetype, as_attachment=True, download_name=filename)
    return send_file(path, mimetype=mimetype)


# ---------------------------------------------------------------- 标红复核（需求§2）

FLAG_SELECT = ("SELECT f.*, d.code, d.name, COALESCE(s.division, d.division) AS division FROM flags f "
               "JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id")


def flag_scope():
    return record_scope_sql("COALESCE(s.division, d.division)", "f.device_id")


# 风险等级在 SQL 里的排序键（高危在前）；旧数据 risk 为空按中危（与 flag_review.classify_risk 的兜底一致，启动时也会补登）
_RISK_RANK_SQL = "CASE COALESCE(f.risk, 'medium') WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END"


@review_pages.route("/flags")
def flags():
    """标红待复核清单（需求§2；工单 #11 第 3 条按风险分档展示、同原因可批量复核）。

    show=pending（默认）：当前账号要处理的——设备员看本事业部未闭环的（高危已初核的另列「待部门终核」），
    设备部门看全部未闭环的；show=spot：设备部门抽查事业部已闭环的低/中危；show=all：全部（含已闭环）。
    """
    connection = get_connection()
    clause, args = flag_scope()
    show = request.args.get("show", "pending")
    role = g.account["role"]
    awaiting_final = []
    if show == "spot":
        state_clause = (" AND f.reviewed_at IS NOT NULL AND COALESCE(f.risk, 'medium')!='high'"
                        " AND f.spot_checked_at IS NULL")
    elif show == "all":
        state_clause = ""
    else:
        show = "pending"
        state_clause = " AND f.reviewed_at IS NULL"
        if role == ROLE_DIVISION_STAFF:
            awaiting_final = connection.execute(
                f"{FLAG_SELECT} WHERE 1=1{clause} AND f.reviewed_at IS NULL AND f.risk='high' "
                f"AND f.staff_reviewed_at IS NOT NULL ORDER BY f.created_at DESC LIMIT 300", args).fetchall()
            state_clause += " AND NOT (COALESCE(f.risk, 'medium')='high' AND f.staff_reviewed_at IS NOT NULL)"
    rows = connection.execute(
        f"{FLAG_SELECT} WHERE 1=1{clause}{state_clause} ORDER BY f.reviewed_at IS NOT NULL, {_RISK_RANK_SQL}, f.kind,"
        f" f.created_at DESC LIMIT 300", args).fetchall()
    # 按「风险 × 原因」分组：每组一个批量复核表单（同原因批量，第 3 条）
    groups = []
    for row in rows:
        key = (flag_review.risk_of(row), row["kind"])
        if not groups or groups[-1]["key"] != key:
            groups.append({"key": key, "risk": key[0], "kind": key[1], "rows": []})
        groups[-1]["rows"].append(row)
    counts = {risk: sum(len(group["rows"]) for group in groups if group["risk"] == risk) for risk in flag_review.RISK_ORDER}
    history = flag_review.review_history(connection, [row["id"] for row in rows] + [row["id"] for row in awaiting_final])
    return render_template("flags.html", groups=groups, show=show, counts=counts, awaiting_final=awaiting_final,
                           risk_names=flag_review.RISK_NAMES, stage_text=flag_review.stage_text, history=history,
                           batch_max=flag_review.BATCH_REVIEW_MAX, is_staff=role == ROLE_DIVISION_STAFF)


def _flag_or_404(connection, flag_id):
    clause, args = flag_scope()
    flag = connection.execute(f"{FLAG_SELECT} WHERE f.id=?{clause}", (flag_id,) + args).fetchone()
    if flag is None:
        abort(404)
    return flag


_STAGE_MESSAGES = {
    flag_review.STAGE_STAFF_FIRST: "已初核（高危），等设备部门终核后闭环",
    flag_review.STAGE_STAFF_CLOSE: "已复核闭环",
    flag_review.STAGE_DEPT_CLOSE: "已复核闭环",
    flag_review.STAGE_DEPT_FINAL: "已终核闭环",
}


@review_pages.route("/flags/<int:flag_id>/review", methods=["POST"])
@require_permission("review_flags")
def flag_review_one(flag_id):
    """复核一条标红并写一句结论（需求§2）；按风险分级闭环（工单 #11 第 3 条，规则见 main/flag_review.py）。
    复核人、复核时间与每一次复核动作本身留痕。"""
    connection = get_connection()
    flag = _flag_or_404(connection, flag_id)
    try:
        stage = flag_review.review(connection, flag, g.account["role"], current_username(), request.form.get("note", ""))
    except flag_review.ReviewRefused as refused:
        flash(str(refused), "error")
    else:
        connection.commit()
        flash(f"{flag['code']} {flag['kind']}：{_STAGE_MESSAGES[stage]}", "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("review.flags")))


@review_pages.route("/flags/batch-review", methods=["POST"])
@require_permission("review_flags")
def flag_batch_review():
    """同原因批量复核（工单 #11 第 3 条）：勾选同一原因的多条，写一句结论一次处理；不同原因不许混批。"""
    connection = get_connection()
    ids = [int(value) for value in request.form.getlist("flag_ids") if value.isdigit()]
    clause, args = flag_scope()
    chosen = connection.execute(
        f"{FLAG_SELECT} WHERE f.id IN ({','.join('?' * len(ids)) or 'NULL'}){clause}", tuple(ids) + args).fetchall() \
        if ids else []
    try:
        counts, skipped = flag_review.review_batch(connection, chosen, g.account["role"], current_username(),
                                                   request.form.get("note", ""))
    except flag_review.ReviewRefused as refused:
        flash(f"未批量复核：{refused}", "error")
        return redirect(safe_back_url(request.form.get("back"), url_for("review.flags")))
    connection.commit()
    done = "，".join(f"{_STAGE_MESSAGES[stage]} {n} 条" for stage, n in counts.items()) or "没有可处理的"
    text = f"同原因批量复核「{chosen[0]['kind']}」：{done}"
    if skipped:
        text += f"；跳过 {len(skipped)} 条（{skipped[0][0]}：{skipped[0][1]}{' 等' if len(skipped) > 1 else ''}）"
    flash(text, "warn" if skipped else "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("review.flags")))


@review_pages.route("/flags/<int:flag_id>/spot-check", methods=["POST"])
@require_permission("spot_check_flags")
def flag_spot_check(flag_id):
    """设备部门抽查事业部已闭环的低/中危标红（工单 #11 第 3 条）：认可留痕，或退回重新进待复核。"""
    connection = get_connection()
    flag = _flag_or_404(connection, flag_id)
    accepted = request.form.get("decision") != "reopen"
    try:
        flag_review.spot_check(connection, flag, current_username(), g.account["role"], accepted,
                               request.form.get("note", ""))
    except flag_review.ReviewRefused as refused:
        flash(str(refused), "error")
    else:
        connection.commit()
        flash(f"{flag['code']} {flag['kind']}：" + ("抽查认可" if accepted else "已退回，重新进待复核清单"), "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("review.flags", show="spot")))


@review_pages.route("/flags/<int:flag_id>/dispute", methods=["POST"])
@require_permission("review_flags")
def flag_dispute(flag_id):
    """标/解除「争议保留」：关联照片原图跳过到期清理，解除满 30 天后才删（工单 #4 第 7 条）。"""
    connection = get_connection()
    flag = _flag_or_404(connection, flag_id)
    hold = request.form.get("hold") == "1"
    note = request.form.get("note", "").strip()[:200]
    if hold and not note:
        flash("标争议保留请写明原因", "error")
    else:
        connection.execute("UPDATE flags SET dispute_hold=?, dispute_note=COALESCE(?, dispute_note), dispute_set_by=?,"
                           " dispute_set_at=?, dispute_released_at=? WHERE id=?",
                           (1 if hold else 0, note or None, current_username(), now_text(),
                            None if hold else now_text(), flag_id))
        record_audit(connection, current_username(), "标红争议保留" if hold else "解除标红争议保留",
                     f"{flag['code']} {flag['kind']}{('：' + note) if note else ''}")
        connection.commit()
        flash("已标争议保留：关联照片原图到期也不清理" if hold else
              f"已解除争议保留：关联照片原图在 {photo_store.HOLD_RELEASE_DAYS} 天后按期清理", "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("review.flags")))


# ---------------------------------------------------------------- 异常事件（需求§4、工单 #4 第 6 条）

def _event_scope():
    return record_scope_sql("COALESCE(e.division, d.division)", "e.device_id")


def visible_event_rows(connection, **kwargs):
    """当前账号可见的异常事件（按开事件时固化的归属 + 调拨前历史授权过滤）。"""
    clause, args = _event_scope()
    if not clause:
        return abnormal_event_rows(connection, **kwargs)
    visible_ids = {row["id"] for row in connection.execute(
        f"SELECT e.id FROM abnormal_events e JOIN devices d ON d.id=e.device_id WHERE 1=1{clause}", args)}
    return [row for row in abnormal_event_rows(connection, **kwargs) if row["id"] in visible_ids]


# 异常清单筛选（工单 #12 第 11 条）：按 ERP 单号未填/已填、事件状态、持续超过 X 天筛，导出沿用同一筛选
ERP_FILTERS = {"": "全部", "empty": "未填 ERP 单号", "filled": "已填 ERP 单号"}
STATE_FILTERS = {"": "全部", "open": "进行中", "closed": "已恢复"}
MINUTES_PER_DAY = 24 * 60


def abnormal_filters():
    """从查询参数读异常清单筛选条件（不认识的值按「全部」）。min_days 为非负整数，0 表示不限。"""
    erp = request.args.get("erp", "")
    state = request.args.get("state", "")
    try:
        min_days = max(int(request.args.get("min_days") or 0), 0)
    except ValueError:
        min_days = 0
    return {"erp": erp if erp in ERP_FILTERS else "", "state": state if state in STATE_FILTERS else "",
            "min_days": min_days}


def apply_abnormal_filters(rows, filters):
    """按筛选条件过滤异常事件行（持续时长按自然时间连续计算，未关闭的算到此刻，需求§4）。"""
    def keep(row):
        if filters["erp"] == "empty" and (row["erp_no"] or "").strip():
            return False
        if filters["erp"] == "filled" and not (row["erp_no"] or "").strip():
            return False
        if filters["state"] and row["state"] != filters["state"]:
            return False
        return row["duration_minutes"] >= filters["min_days"] * MINUTES_PER_DAY
    return [row for row in rows if keep(row)]


def abnormal_filter_text(filters):
    """筛选条件的文字说明（页面与导出审计的数据范围里写明）。"""
    parts = [label for key, table in (("erp", ERP_FILTERS), ("state", STATE_FILTERS))
             for value, label in table.items() if value and filters[key] == value]
    if filters["min_days"]:
        parts.append(f"持续超过 {filters['min_days']} 天")
    return "、".join(parts) or "不筛选"


@review_pages.route("/abnormal")
def abnormal():
    connection = get_connection()
    all_rows = visible_event_rows(connection)
    filters = abnormal_filters()
    rows = apply_abnormal_filters(all_rows, filters)
    pending_void = [row for row in all_rows if row["void_state"] == abnormal_events.VOID_PENDING]
    return render_template("abnormal.html", rows=rows, pending_void=pending_void, filters=filters,
                           erp_filters=ERP_FILTERS, state_filters=STATE_FILTERS, total=len(all_rows),
                           filter_text=abnormal_filter_text(filters),
                           export_args={key: value for key, value in filters.items() if value})


def _event_in_scope(connection, event_id):
    clause, args = _event_scope()
    event = connection.execute(
        f"SELECT e.*, d.code FROM abnormal_events e JOIN devices d ON d.id=e.device_id WHERE e.id=?{clause}",
        (event_id,) + args).fetchone()
    if event is None or event["state"] == abnormal_events.EVENT_RETRACTED:
        abort(404)
    return event


@review_pages.route("/abnormal/<int:event_id>/erp", methods=["POST"])
@require_permission("maintain_abnormal_events")
def abnormal_erp(event_id):
    """补录 ERP 维修单号（选填），供部门去 ERP 对照核查（需求§4）。

    工单 #12 第 11 条行内补录：清单表格里直接填、回车即存——页面脚本带 X-Requested-With: fetch 提交时回 JSON，
    结果当场显示在该行（不刷新、不丢筛选）；没有脚本时照旧整页提交，回到原筛选条件下的清单。
    """
    connection = get_connection()
    event = _event_in_scope(connection, event_id)
    erp_no = request.form.get("erp_no", "").strip()[:50]
    unchanged = erp_no == (event["erp_no"] or "")
    if not unchanged:
        connection.execute("UPDATE abnormal_events SET erp_no=? WHERE id=?", (erp_no, event_id))
        record_audit(connection, current_username(), "补录ERP单号",
                     f"{event['code']} {event['item_name']}：{event['erp_no'] or '（空）'} → {erp_no or '（空）'}")
        connection.commit()
    message = ("没有改动" if unchanged else
               (f"已保存 {event['code']} {event['item_name']} 的 ERP 单号" if erp_no else
                f"已清空 {event['code']} {event['item_name']} 的 ERP 单号"))
    if request.headers.get("X-Requested-With") == "fetch":
        return jsonify(ok=True, erp_no=erp_no, message=message)
    flash(message, "ok")
    return redirect(safe_back_url(request.form.get("back"), url_for("review.abnormal")))


@review_pages.route("/abnormal/<int:event_id>/confirm-recovered", methods=["POST"])
@require_permission("maintain_abnormal_events")
def abnormal_confirm_recovered(event_id):
    """设备员确认恢复即关闭事件（需求§4），持续时长算到确认时刻。"""
    connection = get_connection()
    event = _event_in_scope(connection, event_id)
    if event["state"] != abnormal_events.EVENT_OPEN:
        flash("事件已经关闭", "error")
    else:
        abnormal_events.close_manually(connection, event, abnormal_events.CLOSED_BY_STAFF, current_username())
        connection.commit()
        flash(f"已确认恢复：{event['code']} {event['item_name']}", "ok")
    return redirect(url_for("review.abnormal"))


@review_pages.route("/abnormal/<int:event_id>/void", methods=["POST"])
@require_permission("maintain_abnormal_events")
def abnormal_void(event_id):
    """误报作废 / 驳回误填作废（工单 #4 第 6 条①）：作废的事件留痕、不计入异常统计。"""
    connection = get_connection()
    event = _event_in_scope(connection, event_id)
    note = request.form.get("note", "").strip()[:200]
    decision = request.form.get("decision", "void")
    if not note:
        flash("请写明作废（或驳回）理由", "error")
    elif event["void_state"] == abnormal_events.VOID_DONE:
        flash("该事件已经作废", "error")
    elif decision == "reject":
        if event["void_state"] != abnormal_events.VOID_PENDING:
            flash("该事件不在待确认作废列表里", "error")
        else:
            abnormal_events.reject_void_request(connection, event, current_username(), note)
            connection.commit()
            flash(f"已驳回误填作废：{event['code']} {event['item_name']} 照常计入异常", "ok")
    else:
        abnormal_events.void_as_false_alarm(connection, event, current_username(), note)
        connection.commit()
        flash(f"已标误报作废：{event['code']} {event['item_name']}（留痕，不计入异常统计）", "ok")
    return redirect(url_for("review.abnormal"))


@review_pages.route("/abnormal/<int:event_id>/dispute", methods=["POST"])
@require_permission("maintain_abnormal_events")
def abnormal_dispute(event_id):
    """异常事件争议保留：关联故障原图跳过到期轮换，解除满 30 天后再删（工单 #4 第 7 条）。"""
    connection = get_connection()
    event = _event_in_scope(connection, event_id)
    hold = request.form.get("hold") == "1"
    abnormal_events.set_dispute_hold(connection, event, hold, current_username(), request.form.get("note", "").strip()[:200])
    connection.commit()
    flash("已标争议保留：关联故障照原图到期也不清理" if hold else "已解除争议保留", "ok")
    return redirect(url_for("review.abnormal"))


@review_pages.route("/abnormal/export")
def abnormal_export():
    """异常清单导出（需求§4），只含当前账号范围内的事件；误报作废的不计入，另列期间免检班次数（第 6 条①②）。"""
    connection = get_connection()
    workbook = Workbook()
    workbook.remove(workbook.active)
    # 工单 #12 第 11 条：导出沿用页面上的筛选（ERP 单号未填/已填、状态、持续超过 X 天），审计里写明筛选条件
    filters = abnormal_filters()
    rows = apply_abnormal_filters(visible_event_rows(connection, include_voided=False, with_exempt_counts=True), filters)
    write_abnormal_sheet(workbook, rows)
    buffer = io.BytesIO()
    workbook.save(buffer)
    buffer.seek(0)
    filename = f"异常事件清单_{scope_label()}.xlsx"
    # 工单 #11 第 1 条：批量导出强制记审计，提交成功才交出文件
    record_export(connection, current_username(), EXPORT_ABNORMAL,
                  f"{scope_label()}；未作废异常事件（筛选：{abnormal_filter_text(filters)}）",
                  len(rows), "条事件", filename)
    connection.commit()
    return send_file(buffer, as_attachment=True, download_name=filename,
                     mimetype="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")


# ---------------------------------------------------------------- 班次例外（需求§8②、§10、工单 #4 第 3 条）

@review_pages.route("/exceptions")
def exceptions():
    connection = get_connection()
    clause, args = record_scope_sql("COALESCE(e.division, d.division)", "e.device_id")
    rows = connection.execute(
        "SELECT e.*, d.code, d.name, COALESCE(e.division, d.division) AS division FROM shift_exceptions e "
        f"JOIN devices d ON d.id=e.device_id WHERE 1=1{clause} ORDER BY e.biz_date DESC, e.declared_at DESC LIMIT 300",
        args).fetchall()
    on_shift = [row for row in rows if row["source"] != EXCEPTION_SOURCE_BACKFILL]
    backfilled = [row for row in rows if row["source"] == EXCEPTION_SOURCE_BACKFILL]
    devices = visible_devices(connection, "retired_at IS NULL")
    now = factory_now()
    month = inspection_month_of(now.date())
    by_device, by_group = backfill_statistics(connection, [d["id"] for d in visible_devices(connection)], month)
    device_names = {d["id"]: f"{d['code']} {d['name'] or ''}" for d in visible_devices(connection)}
    return render_template("exceptions.html", on_shift=on_shift, backfilled=backfilled, devices=devices,
                           shift_keys=SHIFT_KEYS_IN_ORDER, shift_name=shift_name, today=now.date(),
                           yesterday=now.date() - timedelta(days=1), max_days=MAX_EXCEPTION_DAYS,
                           reasons=EXCEPTION_REASONS, month=month, threshold=BACKFILL_ALERT_THRESHOLD,
                           backfill_by_device=sorted(by_device.items(), key=lambda kv: -kv[1]),
                           backfill_by_group=sorted(by_group.items(), key=lambda kv: -kv[1]),
                           device_names=device_names,
                           # 工单 #11 第 4 条：批量免检申报（按全厂/事业部/班组/多选设备 + 起止班次）与提前终止
                           batches=exemption_batches.batch_overview(connection, [d["id"] for d in devices]),
                           divisions=sorted({d["division"] for d in devices}),
                           teams=sorted({(d["division"], d["team"]) for d in devices if d["team"]}),
                           batch_max_days=exemption_batches.MAX_BATCH_DAYS, scope_names=exemption_batches.SCOPE_NAMES,
                           shift_labels={key: shift_name(key) for key in SHIFT_KEYS_IN_ORDER})


def _reason_from_form():
    reason = request.form.get("reason", "").strip()
    detail = request.form.get("detail", "").strip()
    if reason not in EXCEPTION_REASONS:
        return None, "请选择原因"
    if reason == "其他" and not detail:
        return None, "选「其他」时请写明原因"
    return reason + (f"：{detail}" if detail else ""), None


@review_pages.route("/exceptions/declare", methods=["POST"])
@require_permission("declare_exception")
def exceptions_declare():
    """后台申报班次例外，支持多台设备 × 多天 × 多个班次批量申报（需求§10：全厂性停工走例外批量申报）。

    只能申报尚未结束的班次；已结束的班次走下方「事后补报」（工单 #4 第 3 条：单独标注、分开计数、超限通知）。
    """
    connection = get_connection()
    visible = {d["id"]: d for d in visible_devices(connection, "retired_at IS NULL")}
    if request.form.get("all_devices") == "1":
        chosen = list(visible.values())
    else:
        chosen = [visible[int(v)] for v in request.form.getlist("device_ids") if v.isdigit() and int(v) in visible]
    first_day = parse_date_or_none(request.form.get("first_day"))
    last_day = parse_date_or_none(request.form.get("last_day")) or first_day
    shift_keys = [key for key in SHIFT_KEYS_IN_ORDER if key in request.form.getlist("shifts")]
    full_reason, error = _reason_from_form()
    if not chosen:
        error = "没有选中任何设备"
    elif not first_day or last_day < first_day:
        error = "日期不对"
    elif (last_day - first_day) > timedelta(days=MAX_EXCEPTION_DAYS - 1):
        error = f"一次最多申报 {MAX_EXCEPTION_DAYS} 天"
    elif not shift_keys:
        error = "至少选一个班次"
    if error:
        flash(error, "error")
        return redirect(url_for("review.exceptions"))
    now = factory_now()
    ended = [(day, key) for day in days_between(first_day, last_day) for key in shift_keys
             if shift_times(day, key).ends_at <= now]
    if ended:
        flash(f"所选范围含已结束的班次（如 {ended[0][0]} {shift_name(ended[0][1])}）：已结束的班次请用下方「事后补报」，"
              f"补报会单独标注、分开计数", "error")
        return redirect(url_for("review.exceptions"))
    count = 0
    for device in chosen:
        for day in days_between(first_day, last_day):
            for key in shift_keys:
                connection.execute(
                    "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source,"
                    " division, team) VALUES (?,?,?,?,?,?,?,?,?)",
                    (device["id"], str(day), key, full_reason, current_username(), now_text(), EXCEPTION_SOURCE_BACKEND,
                     device["division"], device["team"] or ""))
                count += 1
    record_audit(connection, current_username(), "后台申报班次例外",
                 f"{len(chosen)} 台 × {first_day}~{last_day} × {'/'.join(shift_name(k) for k in shift_keys)}：{full_reason}")
    connection.commit()
    flash(f"已申报 {count} 个「设备×班次」例外", "ok")
    return redirect(url_for("review.exceptions"))


def _shift_from_form(prefix):
    """表单里的「日期 + 班次」（如 first_date / first_shift），不合法返回 None。"""
    day = parse_date_or_none(request.form.get(f"{prefix}_date"))
    key = request.form.get(f"{prefix}_shift")
    return (day, key) if day and key in SHIFT_KEYS_IN_ORDER else None


@review_pages.route("/exceptions/batch", methods=["POST"])
@require_permission("declare_exception")
def exceptions_batch():
    """批量免检申报（工单 #11 第 4 条，规则见 main/exemption_batches.py）：范围 + 起止班次一键生成，全程留痕。"""
    connection = get_connection()
    visible = visible_devices(connection, "retired_at IS NULL")
    scope_kind = request.form.get("scope_kind", exemption_batches.SCOPE_DEVICES)
    value = request.form.get("scope_value", "")
    if scope_kind == exemption_batches.SCOPE_ALL:
        chosen, scope_text = list(visible), f"全厂（{scope_label()}）"
    elif scope_kind == exemption_batches.SCOPE_DIVISION:
        chosen, scope_text = [d for d in visible if d["division"] == value], f"事业部：{value}"
    elif scope_kind == exemption_batches.SCOPE_TEAM:
        division, _, team = value.partition("|")
        chosen, scope_text = [d for d in visible if d["division"] == division and d["team"] == team], f"班组：{division}/{team}"
    else:
        scope_kind = exemption_batches.SCOPE_DEVICES
        ids = {int(v) for v in request.form.getlist("device_ids") if v.isdigit()}
        chosen = [d for d in visible if d["id"] in ids]
        scope_text = "多选设备：" + "、".join(d["code"] for d in chosen[:20]) + ("…" if len(chosen) > 20 else "")
    first, last = _shift_from_form("first"), _shift_from_form("last")
    full_reason, error = _reason_from_form()
    if error or first is None or last is None:
        flash(error or "请选择起止班次（日期 + 班次）", "error")
        return redirect(url_for("review.exceptions") + "#batch")
    try:
        batch_id, created, skipped = exemption_batches.create_batch(
            connection, chosen, scope_kind, scope_text, first, last, full_reason, current_username(), factory_now())
    except exemption_batches.BatchRefused as refused:
        connection.rollback()
        flash(f"未申报：{refused}", "error")
        return redirect(url_for("review.exceptions") + "#batch")
    connection.commit()
    flash(f"批量免检批次 {batch_id} 已生效：{scope_text}，{len(chosen)} 台，"
          f"{exemption_batches.shift_label_text(*first)} ~ {exemption_batches.shift_label_text(*last)}，生成 {created} 条免检"
          + (f"（已有例外的 {skipped} 条不重复生成）" if skipped else "") + "。产线提前复工时在下方按批次或按设备提前终止", "ok")
    return redirect(url_for("review.exceptions") + "#batch")


@review_pages.route("/exceptions/batch/<int:batch_id>/terminate", methods=["POST"])
@require_permission("declare_exception")
def exceptions_batch_terminate(batch_id):
    """批量免检提前终止（工单 #11 第 4 条）：整批或批次内某台设备，自所选班次（含）起恢复应检；已结束的班次不追溯。"""
    connection = get_connection()
    device_id = request.form.get("device_id", type=int)
    if device_id:
        device_in_scope_or_404(connection, device_id)
    elif scope_divisions() is not None:
        # 设备员整批终止只作用于本人范围内的设备：批次可能跨事业部（设备部门发起的全厂批次）
        own = [d["id"] for d in visible_devices(connection)]
        in_batch = {row["device_id"] for row in connection.execute(
            "SELECT DISTINCT device_id FROM shift_exceptions WHERE batch_id=?", (batch_id,))}
        if not in_batch <= set(own):
            flash("这个批次含别的事业部的设备，设备员只能按设备逐台终止本事业部的", "error")
            return redirect(url_for("review.exceptions") + "#batch")
    from_shift = _shift_from_form("from")
    if from_shift is None:
        flash("请选择从哪个班次起恢复应检", "error")
        return redirect(url_for("review.exceptions") + "#batch")
    try:
        count = exemption_batches.terminate(connection, batch_id, device_id, from_shift, request.form.get("note", ""),
                                            current_username(), factory_now())
    except exemption_batches.BatchRefused as refused:
        connection.rollback()
        flash(f"未终止：{refused}", "error")
        return redirect(url_for("review.exceptions") + "#batch")
    connection.commit()
    flash(f"已提前终止批次 {batch_id}{'（单台）' if device_id else '（整批）'}：自 "
          f"{exemption_batches.shift_label_text(*from_shift)} 起恢复应检，撤销 {count} 条免检（留档可查）", "ok")
    return redirect(url_for("review.exceptions") + "#batch")


@review_pages.route("/exceptions/backfill", methods=["POST"])
@require_permission("backfill_exception")
def exceptions_backfill():
    """事后补报（工单 #4 第 3 条）：一台设备 × 一天 × 选中的已结束班次，逐个补报；任一个不能补报整批不生效。"""
    connection = get_connection()
    device_id = request.form.get("device_id", type=int)
    device = device_in_scope_or_404(connection, device_id) if device_id else None
    day = parse_date_or_none(request.form.get("biz_date"))
    shift_keys = [key for key in SHIFT_KEYS_IN_ORDER if key in request.form.getlist("shifts")]
    full_reason, error = _reason_from_form()
    if device is None or day is None or not shift_keys:
        error = "请选择设备、日期和至少一个班次"
    if error:
        flash(error, "error")
        return redirect(url_for("review.exceptions"))
    messages = []
    try:
        for key in shift_keys:
            _, count, notified = backfill_exception(connection, device, day, key, full_reason, current_username())
            messages.append(f"{day} {shift_name(key)}")
    except BackfillRefused as refused:
        connection.rollback()
        flash(f"未补报：{refused}", "error")
        return redirect(url_for("review.exceptions"))
    connection.commit()
    text = (f"已事后补报 {device['code']} {'、'.join(messages)}：结论改记「免检（事后补报）」，原漏检结论留痕可查。"
            f"本点检月该设备累计事后补报 {count} 次")
    if count >= BACKFILL_ALERT_THRESHOLD:
        text += f"，已达 {BACKFILL_ALERT_THRESHOLD} 次{'，已通知设备管理部门' if notified else '（此前已通知设备管理部门）'}"
    flash(text, "warn" if count >= BACKFILL_ALERT_THRESHOLD else "ok")
    return redirect(url_for("review.exceptions"))


# ---------------------------------------------------------------- 作废令牌拦截区（工单 #8 第 2 条）

def _held_summary(row):
    """拦截记录的内容摘要（给处置人判断用）：填写人/申报人、版本、逐项结果条数与异常条数。读不到文件时给说明。"""
    try:
        content = held_records.load_record(row["submission_uuid"])["content"]
    except (OSError, ValueError, KeyError, TypeError):
        return "记录文件读不到，请联系管理员查看拦截区数据目录"
    if not isinstance(content, dict):
        return ""
    if row["record_kind"] == KIND_EXCEPTION:
        return f"免检申报：{content.get('reason', '')}（申报人 {content.get('declarer', '')}）"
    results = content.get("results") if isinstance(content.get("results"), list) else []
    if row["record_kind"] == KIND_SUPPLEMENT:
        names = "、".join(str(r.get("item_name", "")) for r in results if isinstance(r, dict))
        return f"异常补充上报（上报人 {content.get('signer', '')}）：{names}"
    abnormal = sum(1 for result in results if isinstance(result, dict) and result.get("status") == STATUS_ABNORMAL)
    return (f"点检提交第 {content.get('version', '?')} 版，签名 {content.get('signer', '')}，"
            f"{len(results)} 项，其中异常 {abnormal} 项")


@review_pages.route("/held-records")
def held_list():
    """作废令牌拦截区：用作废二维码提交上来的记录不入账，单独放在这里，由设备部门或本事业部设备员核实后
    放行入账或作废（工单 #8 第 2 条）。待处理的排在前面。"""
    connection = get_connection()
    clause, args = division_scope_sql("h.division")
    rows = connection.execute(
        f"SELECT h.* FROM held_records h WHERE 1=1{clause} ORDER BY h.state != ?, h.held_at DESC LIMIT 300",
        args + (held_records.STATE_PENDING,)).fetchall()
    summaries = {row["submission_uuid"]: _held_summary(row) for row in rows}
    return render_template("held_records.html", rows=rows, summaries=summaries, state_names=held_records.STATE_NAMES,
                           kind_names=RECORD_KIND_NAMES, shift_name=shift_name)


@review_pages.route("/held-records/<submission_uuid>/<action>", methods=["POST"])
@require_permission("handle_held_records")
def held_handle(submission_uuid, action):
    connection = get_connection()
    note = request.form.get("note", "")
    try:
        if action == "release":
            held_records.request_release(connection, submission_uuid, current_username(), scope_divisions(), note)
            message = "已放行，后台会在几秒内把这条记录入账，刷新本页可看到结果"
        elif action == "discard":
            held_records.discard(connection, submission_uuid, current_username(), scope_divisions(), note)
            message = "已作废，这条记录不入账，原记录留档"
        else:
            abort(404)
    except held_records.HeldActionRefused as refused:
        connection.rollback()
        flash(str(refused), "error")
        return redirect(url_for("review.held_list"))
    connection.commit()
    flash(message, "ok")
    return redirect(url_for("review.held_list"))


# ---------------------------------------------------------------- 系统内通知（工单 #4 第 3 条③）

@review_pages.route("/notifications")
def notifications():
    connection = get_connection()
    clause, args = division_scope_sql("n.division")
    rows = connection.execute(f"SELECT n.* FROM notifications n WHERE 1=1{clause} ORDER BY n.handled_at IS NOT NULL, "
                              f"n.created_at DESC LIMIT 300", args).fetchall()
    return render_template("notifications.html", rows=rows)


@review_pages.route("/notifications/<int:notification_id>/handle", methods=["POST"])
@require_permission("handle_notifications")
def notification_handle(notification_id):
    connection = get_connection()
    note = request.form.get("note", "").strip()[:200]
    if not note:
        flash("请写一句处理结论", "error")
    else:
        mark_handled(connection, notification_id, current_username(), note)
        connection.commit()
        flash("已标记处理", "ok")
    return redirect(url_for("review.notifications"))
