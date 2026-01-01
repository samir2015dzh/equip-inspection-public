# -*- coding: utf-8 -*-
"""作废令牌拦截待处理区：拦下、放行、作废（主系统，内网）。

在双端架构里的位置：摆渡包导入（main/ferry_import.py）逐条校验二维码令牌，作废时刻之后才在采集端收妥、
却仍用旧令牌的记录（摆渡间隙里旧标签的提交，工单 #6 口径）交给本模块：
  拦下 → 记录原样存进拦截区（MAIN_DATA/ferry-held/records/<submission_uuid>.json，含照片）、登记 held_records、
         发系统内通知给设备部门与该设备所属事业部（需求§2 标红口径：设备部门看全部、设备员只看本事业部）；
  处置 → 有权限的人在「拦截待处理」页核实现场后二选一（工单 #8 第 2 条）：
         放行：确认是本设备的真实点检（例如新标签还没贴上、操作者扫了旧标签），记录照常入正式账；
         作废：不入账，记录文件留档不删。两种处置都写处置人、时刻、说明，并写操作留痕。
放行的入账是后台任务（工单 #2：网页请求线程不做导入这类重活），页面上先显示「放行中」，后台导入完变「已放行」；
导入时不再按令牌拦（人已经核实过），其余校验照旧；入账失败（内容不合约定）退回待处理并写明原因。

工单 #6 时期是整包拦截（包文件原样在 ferry-held/ 下）。后台进程启动时把这些旧包逐个展开收编进本表（adopt_legacy_packages），
处置方式与新拦下的一致；旧包文件原样保留。
"""
import json
import os

from common.ferry_package import (KIND_SUBMISSION, KIND_SUPPLEMENT, PackageRejected, list_ready_packages, open_package,
                                  read_passphrase_from_env)
from common.task_queue import PRIORITY_HIGH, enqueue
from main.database import PATHS, now_text, record_audit
from main.notifications import NOTICE_REVOKED_TOKEN_HELD, notify

STATE_PENDING, STATE_RELEASING, STATE_RELEASED, STATE_DISCARDED = "pending", "releasing", "released", "discarded"
STATE_NAMES = {STATE_PENDING: "待处理", STATE_RELEASING: "放行中", STATE_RELEASED: "已放行入账",
               STATE_DISCARDED: "已作废不入账"}
# 放行入账的后台任务种类（main/worker.py 经 main/ferry_import.task_handlers 分派）
TASK_RELEASE_HELD = "release_held_record"


class HeldActionRefused(Exception):
    """处置不成立（已处置过、无权处置等），message 给页面显示。"""


def records_dir():
    return os.path.join(PATHS.held_dir, "records")


def record_path(submission_uuid):
    return os.path.join(records_dir(), f"{submission_uuid}.json")


def _write_record_file(record):
    """原样写记录文件（先写临时文件再改名）。返回路径。同一条记录重写得到同样的内容。"""
    os.makedirs(records_dir(), exist_ok=True)
    path = record_path(record["submission_uuid"])
    partial = path + ".part"
    with open(partial, "w", encoding="utf-8") as handle:
        json.dump(record, handle, ensure_ascii=False)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(partial, path)
    return path


def load_record(submission_uuid):
    with open(record_path(submission_uuid), encoding="utf-8") as handle:
        return json.load(handle)


def hold(connection, record, pkg_id, filename, device, reason, written=None):
    """拦下一条记录：存文件、登记、发通知（不提交事务）。返回给导入记录用的说明文字。

    written：调用方回滚整包时要删掉的文件清单，这里写出的记录文件追加进去。
    """
    path = _write_record_file(record)
    if written is not None:
        written.append(path)
    content = record["content"]
    what = {KIND_SUBMISSION: "点检提交", KIND_SUPPLEMENT: "异常补充上报"}.get(record["record_kind"], "免检申报")
    received_at = content.get("received_at") or content.get("declared_at")
    connection.execute(
        "INSERT OR IGNORE INTO held_records(submission_uuid, pkg_id, filename, record_kind, record_file, device_id,"
        " device_code, division, biz_date, shift_key, received_at, reason, held_at, state)"
        " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (record["submission_uuid"], pkg_id, filename, record["record_kind"], os.path.basename(path), device["id"],
         device["code"], device["division"], content.get("biz_date"), content.get("shift_key"), received_at, reason,
         now_text(), STATE_PENDING))
    detail = (f"{device['code']} {device['name'] or ''} 的{what}被拦下：{reason}。记录已留在作废令牌拦截区，"
              f"未入正式账。")
    notify(connection, NOTICE_REVOKED_TOKEN_HELD, f"{device['code']} 有用作废标签提交的{what}被拦截",
           detail + "请核实现场是否已换贴新标签，并在「拦截待处理」页放行或作废。",
           device_id=device["id"], division=device["division"], dedupe_key=f"作废令牌拦截:{record['submission_uuid']}")
    return detail


def can_handle(divisions, held):
    """设备部门处置全部（divisions 为 None）；事业部设备员只处置所负责事业部设备的（需求§2 标红复核的范围口径）。"""
    return divisions is None or held["division"] in divisions


def _load_for_action(connection, submission_uuid, divisions):
    held = connection.execute("SELECT * FROM held_records WHERE submission_uuid=?", (submission_uuid,)).fetchone()
    if held is None:
        raise HeldActionRefused("找不到这条拦截记录")
    if not can_handle(divisions, held):
        raise HeldActionRefused("这条记录不属于你所在的事业部，无权处置")
    if held["state"] != STATE_PENDING:
        raise HeldActionRefused(f"这条记录已是「{STATE_NAMES[held['state']]}」，不能再处置")
    return held


def request_release(connection, submission_uuid, actor, divisions, note):
    """放行：登记处置人与说明、排后台入账任务（不提交事务）。divisions：处置人的事业部范围，None=全部。"""
    held = _load_for_action(connection, submission_uuid, divisions)
    if not note.strip():
        raise HeldActionRefused("请写明放行理由（例如：已核实是本设备的点检，新标签当时还没贴）")
    connection.execute("UPDATE held_records SET state=?, handled_by=?, handled_at=?, handle_note=? WHERE submission_uuid=?",
                       (STATE_RELEASING, actor, now_text(), note.strip()[:300], submission_uuid))
    enqueue(connection, TASK_RELEASE_HELD, {"submission_uuid": submission_uuid}, priority=PRIORITY_HIGH,
            subject=f"放行 {held['device_code']} 被拦截记录")
    record_audit(connection, actor, "放行拦截记录",
                 f"{held['device_code']} {held['biz_date']} 记录 {submission_uuid[:8]}…：{note.strip()[:200]}")


def discard(connection, submission_uuid, actor, divisions, note):
    """作废：不入账，记录文件留档（不提交事务）。divisions 同上。"""
    held = _load_for_action(connection, submission_uuid, divisions)
    if not note.strip():
        raise HeldActionRefused("请写明作废理由")
    connection.execute("UPDATE held_records SET state=?, handled_by=?, handled_at=?, handle_note=? WHERE submission_uuid=?",
                       (STATE_DISCARDED, actor, now_text(), note.strip()[:300], submission_uuid))
    _close_notice(connection, submission_uuid, actor, f"已作废不入账：{note.strip()[:200]}")
    record_audit(connection, actor, "作废拦截记录",
                 f"{held['device_code']} {held['biz_date']} 记录 {submission_uuid[:8]}…：{note.strip()[:200]}")


def _close_notice(connection, submission_uuid, actor, note):
    connection.execute("UPDATE notifications SET handled_by=?, handled_at=?, handle_note=? "
                       "WHERE dedupe_key=? AND handled_at IS NULL",
                       (actor, now_text(), note, f"作废令牌拦截:{submission_uuid}"))


def release_task(connection, task):
    """后台入账任务：读回记录文件，不按令牌拦、其余校验照旧导入（ferry_import.import_record）。

    入账失败（内容不合约定）退回「待处理」并写明原因；文件读不出等暂时性故障抛出，任务稍后重试。
    """
    from main import ferry_import, photo_store  # 延迟导入：ferry_import 依赖本模块
    submission_uuid = task["payload"]["submission_uuid"]
    held = connection.execute("SELECT * FROM held_records WHERE submission_uuid=?", (submission_uuid,)).fetchone()
    if held is None or held["state"] != STATE_RELEASING:
        return
    record = load_record(submission_uuid)
    if not connection.in_transaction:
        connection.execute("BEGIN")  # 入账与状态更新同一事务提交（由队列的 mark_done 提交）
    for table in ("submissions", "shift_exceptions"):  # 上次已入账、状态没来得及更新（任务重跑）
        if connection.execute(f"SELECT 1 FROM {table} WHERE submission_uuid=?", (submission_uuid,)).fetchone():
            connection.execute("UPDATE held_records SET state=? WHERE submission_uuid=?", (STATE_RELEASED, submission_uuid))
            return
    written = []
    connection.execute("SAVEPOINT held_release")
    try:
        detail, _ = ferry_import.import_record(connection, record, written, check_token=False)
        connection.execute("RELEASE SAVEPOINT held_release")
    except (OSError, ferry_import.sqlite3.OperationalError):
        connection.execute("ROLLBACK TO SAVEPOINT held_release")
        connection.execute("RELEASE SAVEPOINT held_release")
        for path in written:
            photo_store.discard_original(path)
        raise
    except Exception as error:  # noqa: BLE001 —— 内容问题：退回待处理，写明原因
        connection.execute("ROLLBACK TO SAVEPOINT held_release")
        connection.execute("RELEASE SAVEPOINT held_release")
        for path in written:
            photo_store.discard_original(path)
        reason = error.reason if isinstance(error, PackageRejected) else f"{type(error).__name__}：{error}"
        connection.execute("UPDATE held_records SET state=?, import_detail=? WHERE submission_uuid=?",
                           (STATE_PENDING, f"放行入账失败，已退回待处理：{reason}", submission_uuid))
        return
    connection.execute("UPDATE held_records SET state=?, import_detail=? WHERE submission_uuid=?",
                       (STATE_RELEASED, detail, submission_uuid))
    _close_notice(connection, submission_uuid, held["handled_by"], f"已放行入账：{held['handle_note']}")


def adopt_legacy_packages(connection):
    """把工单 #6 时期整包拦下的旧包展开收编进 held_records（每包一条记录，记录编号即包编号）。返回收编条数。

    旧包文件原样留在 ferry-held/ 下不动；已收编过的（同编号已在表里）跳过。打不开的旧包跳过并打印原因，不影响其他。
    """
    from main import ferry_import  # 延迟导入
    adopted = 0
    passphrase = None
    for filename in list_ready_packages(PATHS.held_dir):
        try:
            passphrase = passphrase or read_passphrase_from_env()
            with open(os.path.join(PATHS.held_dir, filename), "rb") as handle:
                header, payload = open_package(filename, handle.read(), passphrase)
            for record in ferry_import.records_of_package(header, payload):
                if connection.execute("SELECT 1 FROM held_records WHERE submission_uuid=?",
                                      (record["submission_uuid"],)).fetchone():
                    continue
                try:   # 与导入同一套认法（工单 #11 第 5 条：编号可复用，按 device_id / 令牌 / 在用编号逐级认）
                    device = ferry_import._find_device(connection, record["content"])
                except ferry_import.InvalidPayload:
                    continue
                imported = connection.execute("SELECT detail FROM ferry_imports WHERE filename=?", (filename,)).fetchone()
                reason = "工单 #6 时期整包拦截：" + (imported["detail"] if imported else "所用二维码令牌已作废")
                hold(connection, record, header["pkg_id"], filename, device, reason[:500])
                adopted += 1
        except (OSError, PackageRejected, ValueError, KeyError) as error:
            print(f"[主系统] 旧拦截包 {filename} 收编失败：{error}", flush=True)
    connection.commit()
    return adopted
