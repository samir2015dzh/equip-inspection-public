# -*- coding: utf-8 -*-
"""后台更正、「有疑问」标记、期后修订单（主系统，内网）。

在双端架构里的位置：退回机制取消后（项目方 2026-12-11 定，工单 #4 第 2 条；操作者无账号，退回单触达不了本人），
跨班后发现记录填错，由内网后台直接更正——本模块是唯一能改已有点检记录内容的地方，页面入口在记录详情页
（main/views_review.py）。

规则（需求§5 修订版、工单 #4 第 2 条）：
  ① 本班内（含班后迟交护栏内）操作者扫码自改，生成新版本（采集端）；后台不插手，避免两边同时改同一班次；
  ② 迟交护栏过后，事业部设备员（本事业部）/设备部门/管理员可在后台更正：生成一个新版本（来源「后台更正」），
     原值/新值/更正人/原因全部留痕（record_corrections），旧版本全部保留，月度矩阵上该格照旧带「被修改过」标记；
     班次时效仍以操作者第 1 份提交为准，更正不改变按时/逾期结论；
  ③ 设备员对存疑记录可打「有疑问」标记 + 备注，供复核跟进，不阻塞任何统计；
  ④ 更正涉及「正常↔异常」时，该点检项的异常事件链按业务时间整体重算（开/关与持续时长随之修正，main/abnormal_events.py）；
     把「异常」改回「正常」的同时重置该班次的复核状态（第 9 条）；
  ⑤ 禁止后台凭空补录：只能更正已有记录；已判漏检的班次没有记录可改，只能走事后补报例外通道（main/backfill.py）；
  ⑥ 点检月封账后原记录锁定，后台更正被拒绝，只能由设备部门/管理员提交「期后修订单」：修订照样生成新版本并留痕，
     同时记一条期后调整说明，该月汇总包出修订版（v2、v3…），不静默改写已归档的版本（第 5 条③）。
  ⑦ 工单 #10 第 2 条：更正版本沿用原记录固化的模板版本，数值超限按【原记录固化的阈值与开闭】重判——
     更正的是「当时填错了」，判定标准仍是当时那一版，不用现行模板。
"""
import uuid
from datetime import date

from common.business_calendar import TIMING_CORRECTION, factory_now, inspection_month_of, shift_name, shift_times
from common.item_rules import FILL_KIND_NUMERIC, has_range, judge_status, value_out_of_range
from main.abnormal_events import rebuild_item_events
from main.database import now_text, record_audit
from main.template_versions import FROZEN_ITEM_COLUMN_NAMES
from main.month_closing import MonthSealed, ensure_month_open, record_month_change

KIND_BACKEND_CORRECTION = "后台更正"
KIND_POST_CLOSE_REVISION = "期后修订"
STATUS_NORMAL, STATUS_ABNORMAL = "normal", "abnormal"


class CorrectionRefused(Exception):
    """不允许这次更正（本班内、已封账、没有改动等），message 直接展示给操作人。"""


def correction_window_problem(submission, now=None):
    """这条记录现在能否走后台更正：返回不能的原因，能则返回 None。"""
    now = now or factory_now()
    times = shift_times(_day(submission["biz_date"]), submission["shift_key"])
    if now < times.late_guard_ends_at:
        return (f"本班（含班后 {int((times.late_guard_ends_at - times.ends_at).total_seconds() // 3600)} 小时迟交护栏）"
                f"内由操作者扫码自改，{times.late_guard_ends_at:%m-%d %H:%M} 之后才能后台更正")
    try:
        ensure_month_open(submission["biz_date"], now, "后台更正")
    except MonthSealed as sealed:
        return str(sealed)
    return None


def _day(text):
    return date.fromisoformat(str(text))


def _describe(status, value, note):
    text = "异常" if status == STATUS_ABNORMAL else "正常"
    if value:
        text += f" {value}"
    if note:
        text += f"（{note}）"
    return text


def apply_correction(connection, submission, new_values, reason, actor, kind=KIND_BACKEND_CORRECTION):
    """以 submission（必须是该班次的当前版）为底生成一个更正版本。

    new_values：{点检项编号: {"status", "value", "note"}}，只含要改的项。返回新版本 id。
    调用方先做权限、范围与时间窗口检查；本函数负责数值超限重判、留痕、事件链重算、复核状态重置、期后调整登记。
    """
    reason = (reason or "").strip()
    if not reason:
        raise CorrectionRefused("请填写更正原因（原值/新值/更正人/原因全部留痕）")
    if submission["record_state"] != "current":
        raise CorrectionRefused("只能以该班次的当前版为底更正，请回到当前版再操作")
    old_items = connection.execute("SELECT * FROM submission_items WHERE submission_id=? ORDER BY id",
                                   (submission["id"],)).fetchall()
    changes, flipped_to_normal, rows = [], [], []
    for item in old_items:
        wanted = new_values.get(item["item_id"]) or {}
        status = wanted.get("status", item["status"])
        status = STATUS_ABNORMAL if status == STATUS_ABNORMAL else STATUS_NORMAL
        value = str(wanted.get("value", item["value"] or ""))[:50]
        note = str(wanted.get("note", item["note"] or ""))[:300]
        # 数值超出正常范围照样自动判异常（与导入同一口径），更正人不能把超限数值记成正常；
        # 阈值与开闭取原记录这一项固化的定义（工单 #10 第 2 条：不按现行模板重算）
        if item["fill_kind"] == FILL_KIND_NUMERIC and value and value_out_of_range(item, value) is None \
                and has_range(item):
            raise CorrectionRefused(f"「{item['item_name']}」的实测值请填数字")
        status, judge_basis = judge_status(item, status, value)
        judge_basis = f"{judge_basis}（{kind}，按原记录固化的模板 v{submission['template_version'] or '?'} 判定）"
        before = _describe(item["status"], item["value"], item["note"])
        after = _describe(status, value, note)
        if before != after:
            changes.append(f"{item['item_name']}：{before} → {after}")
            if item["status"] == STATUS_ABNORMAL and status == STATUS_NORMAL:
                flipped_to_normal.append(item["item_name"])
        rows.append((item, status, value, note, judge_basis))
    if not changes:
        raise CorrectionRefused("没有任何改动，未生成更正版本")

    version = connection.execute(
        "SELECT MAX(version) AS v FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=?",
        (submission["device_id"], submission["biz_date"], submission["shift_key"])).fetchone()["v"] + 1
    connection.execute("UPDATE submissions SET record_state='superseded' WHERE device_id=? AND biz_date=? "
                       "AND shift_key=? AND record_state='current'",
                       (submission["device_id"], submission["biz_date"], submission["shift_key"]))
    # 新版本沿用原版本的签名（操作者自报的电子签名不变）、铭牌照与证据等级、固化归属；更正人记在留痕表里
    cursor = connection.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at,"
        " timing, edit_reason, discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash,"
        " plate_exif_at, plate_inherited, evidence_level, imported_at, source, division, team, template_id,"
        " template_version) VALUES (?,?,?,?,?,'current',?,?,?,?,?,?,?,?,?,?,1,?,?,?,?,?,?,?)",
        (f"{'correction' if kind == KIND_BACKEND_CORRECTION else 'revision'}-{uuid.uuid4().hex}",
         submission["device_id"], submission["biz_date"], submission["shift_key"], version, submission["signer"],
         now_text(), TIMING_CORRECTION, f"{kind}（{actor}）：{reason}"[:300], submission["discovered_at"],
         submission["form_opened_at"], submission["plate_file"], submission["plate_sha256"],
         submission["plate_average_hash"], submission["plate_exif_at"], submission["evidence_level"], now_text(), kind,
         submission["division"], submission["team"], submission["template_id"], submission["template_version"]))
    new_id = cursor.lastrowid
    frozen = FROZEN_ITEM_COLUMN_NAMES[:-1]   # 除判定依据外的固化列（填法、标准、阈值与开闭）原样沿用
    for item, status, value, note, judge_basis in rows:
        keep_fault = item["fault_file"] if status == STATUS_ABNORMAL else None
        # 第 2、3 张故障照（工单 #12 第 6 条）随第 1 张一起沿用
        keep_extra = item["extra_fault_files"] if keep_fault else None
        connection.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_file,"
            " extra_fault_files, fault_inherited, misfiled, " + ", ".join(FROZEN_ITEM_COLUMN_NAMES) + ")"
            " VALUES (?,?,?,?,?,?,?,?,?,0,?,?,?,?,?,?,?,?)",
            (new_id, item["item_id"], item["item_name"], status, value, note, keep_fault, keep_extra,
             1 if keep_fault else 0)
            + tuple(item[column] for column in frozen) + (judge_basis,))
    connection.execute(
        "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind,"
        " corrector, reason, corrected_at, changes) VALUES (?,?,?,?,?,?,?,?,?,?)",
        (new_id, submission["id"], submission["device_id"], submission["biz_date"], submission["shift_key"], kind,
         actor, reason, now_text(), "\n".join(changes)))
    label = f"{submission['biz_date']} {shift_name(submission['shift_key'])}"
    record_audit(connection, actor, kind, f"设备 {submission['device_id']} {label} 第 {version} 版：{'；'.join(changes)}；原因：{reason}")
    # 第 2 条④：涉及正常↔异常的改动，重算该点检项的事件链（未翻转的项重算结果不变，一并重算省得漏）
    for item, _status, _value, _note, _basis in rows:
        rebuild_item_events(connection, submission["device_id"], item["item_id"], item["item_name"], actor)
    if flipped_to_normal:
        from main.ferry_import import reset_shift_review  # 延迟导入：ferry_import 依赖本模块所在的事件/封账模块
        reset_shift_review(connection, submission["device_id"], submission["biz_date"], submission["shift_key"],
                           new_id, f"{kind}把「{'、'.join(flipped_to_normal)}」由异常改回正常", actor)
    if kind == KIND_POST_CLOSE_REVISION:
        record_month_change(connection, submission["biz_date"], "期后修订单",
                            f"设备 {submission['device_id']} {label}：{'；'.join(changes)}；原因：{reason}", actor)
    return new_id


def submit_post_close_revision(connection, submission, new_values, reason, actor):
    """期后修订单（第 2 条⑥）：封账后修改原记录的唯一通道。生成修订版本 + 修订单 + 期后调整说明。返回修订单 id。"""
    now = factory_now()
    try:
        ensure_month_open(submission["biz_date"], now)
    except MonthSealed:
        pass
    else:
        raise CorrectionRefused("该点检月还没封账，请直接用「后台更正」")
    new_id = apply_correction(connection, submission, new_values, reason, actor, KIND_POST_CLOSE_REVISION)
    cursor = connection.execute(
        "INSERT INTO post_close_revisions(month_label, device_id, submission_id, revised_submission_id, reason,"
        " requested_by, requested_at) VALUES (?,?,?,?,?,?,?)",
        (inspection_month_of(_day(submission["biz_date"])).label, submission["device_id"], submission["id"], new_id,
         reason, actor, now_text()))
    return cursor.lastrowid


# ---------------------------------------------------------------- 「有疑问」标记（第 2 条③）

def raise_query(connection, submission, note, actor):
    note = (note or "").strip()[:300]
    if not note:
        raise CorrectionRefused("请写一句疑问内容（如：数值与上一班差异太大，请班组长核实）")
    connection.execute("INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at) VALUES (?,?,?,?,?)",
                       (submission["id"], submission["device_id"], note, actor, now_text()))
    record_audit(connection, actor, "标记有疑问", f"设备 {submission['device_id']} {submission['biz_date']} "
                                              f"{shift_name(submission['shift_key'])}：{note}")


def resolve_query(connection, query, resolution, actor):
    resolution = (resolution or "").strip()[:300]
    if not resolution:
        raise CorrectionRefused("请写一句跟进结论")
    connection.execute("UPDATE record_queries SET resolved_by=?, resolved_at=?, resolution=? WHERE id=?",
                       (actor, now_text(), resolution, query["id"]))
    record_audit(connection, actor, "疑问已跟进", f"疑问 {query['id']}：{resolution}")


def parse_correction_form(form, items):
    """把更正表单（status_<编号>、value_<编号>、note_<编号>）读成 apply_correction 要的 new_values。"""
    new_values = {}
    for item in items:
        item_id = item["item_id"]
        if item_id is None:
            continue
        new_values[item_id] = {
            "status": STATUS_ABNORMAL if form.get(f"status_{item_id}") == STATUS_ABNORMAL else STATUS_NORMAL,
            "value": form.get(f"value_{item_id}", item["value"] or "").strip(),
            "note": form.get(f"note_{item_id}", item["note"] or "").strip()}
    return new_values
