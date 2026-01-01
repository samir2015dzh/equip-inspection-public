# -*- coding: utf-8 -*-
"""摆渡包导入与事后校验（主系统，内网）。

在双端架构里的位置：采集端（外网）每次提交/申报生成一个摆渡包 → 模拟摆渡搬到 FERRY_INBOX →
主系统后台进程（main/worker.py）收件并登记导入任务 → 本模块逐包校验、导入、维护异常事件 →
再为每张照片登记低优先级的照片处理任务（压缩副本、指纹、EXIF 核对、查重标红）。
这是外网数据进入内网的唯一入口，所以：
  - 包格式与完整性检查不过的整包拒收，移入隔离区并在「摆渡导入记录」页可见（common/ferry_package.py）；
  - 包内字段一律当作不可信输入重新校验（设备是否存在、班次 key、日期、版本号、照片是否真是图片）；
  - 数值超限在这里按主系统的模板重判一次，不依赖采集端的判断。

全系统统一原则（需求§2）：所有自动校验都是事后校验，提交时一律不拦截——这里只「标红」，从不丢弃一条点检记录。

工单 #6（令牌作废两层生效的主系统侧）：包里带扫码所用的二维码令牌。令牌在主系统作废即刻生效——
作废时刻之后才在采集端收妥、却仍用旧令牌的记录（摆渡间隙里旧标签的提交），不入正式账。作废时刻之前收妥的照常入账。

工单 #8（摆渡与导入层防线）：
  - 一个摆渡包（batch）装多条记录，每条带全局唯一 submission_uuid。导入逐条进行、逐条去重（第 3 条强幂等）：
    同包重投、采集端打包重跑、备份恢复后重放归档包（工单 #7），已入账（或已在拦截区）的记录都只记「重复」，不重复入账；
    一条记录内容不合约定只拒收这一条，同包其他记录照常入账；结果逐条写进 ferry_records（「摆渡导入记录」页可展开查看）；
  - 作废令牌拦截改为逐条：被拦下的记录原样存进拦截区（main/held_records.py）、标红通知设备部门与该事业部设备员，
    由他们在「拦截待处理」页放行（入正式账）或作废（不入账、留档）（第 2 条）；
  - 乱序晚到：本设备已入账了更晚收到的记录、这条才到，记「乱序晚到」，异常事件链自这条记录所属班次的上班时刻起
    重算（第 3 条，main/abnormal_events.py 的 since）；
  - 心跳包（heartbeat）不入点检账：交给 main/ferry_link.py 记链路状态、水位线与双端时钟，处理完即删，不归档（第 4 条）；
  - 照片解不开（例如 HEIC 在没装解码库的环境、损坏或未知格式）不再判「照片无法识别」丢掉，而是原样落盘，
    照片处理任务跳过压缩/指纹，标「格式待人工核查」，队列不会卡住（第 5 条）。

工单 #9（采集端防滥用）：没有本班修改凭证的手机只能「追加异常补充上报」（记录种类 supplement）：
  另存一条关联本班的补充记录（submissions 表，record_state=supplement、版本号 0、不进版本链），
  导入即按业务时间重算涉及点检项的异常事件链（开异常事件）并通知设备员；不覆盖原记录、不能把异常改成正常。
  原终端把异常改回正常的，沿用工单 #4 第 9 条：本班复核结论重置、标红「异常改回正常」进设备员复核列表。

工单 #10（模板版本化）：每条记录固化填写时所用的模板版本（采集端在包里带着填表页的模板与版本号，
  对不上或老包没带时按收到时刻生效的版本），数值超限按【该版本】的阈值重判，各项当时的标准、阈值与判定依据
  写进 submission_items 的固化列；查询与导出只读固化值，事后改模板不重算历史（main/template_versions.py）。
工单 #4 起：
  - 退回机制取消：包里的 return_id 不再处理（旧包带着也只忽略）；同设备同班次再次提交就是新版本（第 2 条①）；
  - 班次由操作者自选（Q7）：包里带所选班次与采集端服务端记录的表单打开时刻；时效按所选班次与收到时刻的关系判定，
    班后迟交护栏内的仍算原班次；原班次已判漏检后又收到合格迟交的，漏检结论改记「逾期补填」并留痕（第 4 条）；
  - 记录生成时固化当时的所属事业部与班组（第 8 条）；
  - 本版没重拍的铭牌照沿用本班【首次提交】的照片，没重拍的故障照沿用上一版的，附件随版本保留（第 2 条①、第 9 条）；
  - 本版把「异常」改回「正常」的，重置本班铭牌照的复核结论、重新进待复核队列；只改数值或追加异常的保留原结论（第 9 条）；
  - 异常事件不再逐条增量开关，改为每次导入后按业务时间重算该点检项的事件链（main/abnormal_events.py）。

队列与优先级（工单 #2 范围 1、3）：
  导入任务（高优先级）只做「校验 → 入库 → 原图原样归档 → 维护异常事件」，漏检/按时判定所需的数据导入即可用；
  照片处理任务（低优先级）在所有待导入的包处理完后才轮到，算指纹、生成工作副本、核 EXIF、查重标红，
  在此之前记录的证据等级显示「校验中」。网页请求线程不调用这里的任何重活。
"""
import base64
import binascii
import json
import os
import re
import sqlite3
from datetime import date, datetime, timedelta

from common.business_calendar import (COMPLETING_TIMINGS, SHIFT_BY_KEY, TIMING_BEYOND_GUARD, TIMING_EARLY,
                                      TIMING_NAMES, classify_timing, shift_name, shift_times, to_factory_time)
from common.item_rules import judge_status
from common.ferry_package import (INBOUND_KINDS, KIND_BATCH, KIND_EXCEPTION, KIND_HEARTBEAT, KIND_SUBMISSION,
                                  KIND_SUPPLEMENT, MAX_PACKAGE_BYTES, RECORD_KINDS, PackageRejected, archive_package,
                                  list_ready_packages, open_package, read_passphrase_from_env)
from common.photo_evidence import (UNKNOWN_IMAGE_EXTENSION, average_hash_hex, can_decode, detect_image_format,
                                   exif_taken_at, hash_distance, sha256_hex)
from common.task_queue import PRIORITY_HIGH, PRIORITY_LOW, enqueue, has_open_task, process_available
from main import ferry_link, fingerprint_store, flag_review, held_records, photo_store, plate_waivers
from main.abnormal_events import CLOSED_BY_INSPECTION, CLOSED_BY_STAFF, rebuild_item_events  # noqa: F401 —— 关闭方式常量供视图沿用
from main.database import (PATHS, RECORD_STATE_SUPPLEMENT, SOURCE_SUPPLEMENT, connect, item_fault_files, now_text,
                           record_audit)
from main.device_registry import REVOKE_KIND_RETIRED, find_active_device_by_code, find_token_record
from main.template_versions import FROZEN_ITEM_COLUMN_NAMES, frozen_item_columns, frozen_version_for
from main.fingerprint_store import PHOTO_KIND_FAULT, PHOTO_KIND_PLATE
from main.missed_shifts import overturn_verdict
from main.month_closing import record_month_change
from main.notifications import NOTICE_SUPPLEMENT_REPORT, NOTICE_TRIAL_RUN, notify

# ---- 事后校验阈值（需求§2 只说「差太多标红」「同一张照片重复使用标红」，具体数值未定，见评审报告待裁定项）----
# EXIF 拍摄时间与服务器收到时间相差超过这个时长，判「照片拍摄时间异常」。沿用 v0 的 2 小时。
EXIF_MAX_DEVIATION = timedelta(hours=float(os.environ.get("EXIF_MAX_DEVIATION_HOURS", "2")))
# 感知哈希汉明距离不超过这个值，判「疑似同一张照片」。64 位指纹里差 ≤4 位，经验值，须用真实铭牌照标定。
DUPLICATE_PHOTO_MAX_HASH_DISTANCE = 4

# 证据等级（需求§2：EXIF 时间吻合=强、EXIF 缺失但指纹不重复=中、指纹重复或时间冲突=待复核）
EVIDENCE_STRONG, EVIDENCE_MEDIUM, EVIDENCE_NEEDS_REVIEW = "强", "中", "待复核"
# 补充上报（工单 #9）没有铭牌照，证据等级不适用
EVIDENCE_NOT_APPLICABLE = "不适用"

# 标红类型
FLAG_DUPLICATE_PHOTO = "铭牌照片重复使用"
FLAG_EXIF_TIME = "照片拍摄时间异常"
FLAG_UNREADABLE_PHOTO = "照片无法识别"           # 照片缺失、或根本不是照片数据（base64 解不开）
FLAG_FORMAT_PENDING_REVIEW = "格式待人工核查"     # 工单 #8 第 5 条：图片数据在、但解码不了，原样落盘待人工核查
FLAG_ABNORMAL_TO_NORMAL = "异常改回正常"          # 工单 #4 第 9 条：重置复核状态、重新进待复核队列
FLAG_BEYOND_GUARD = "超出迟交护栏的提交"           # 工单 #4 第 4 条护栏：采集端本应拦下，到了主系统照收但不计完成
FLAG_BEFORE_EARLY_GUARD = "早于提前护栏的提交"     # 工单 #4 第 4 条 Q7 补充②：采集端本应不给选
# 工单 #11 第 3、6 条：铭牌编号 OCR 的两种结论（OCR 引擎接入前不会产生，见 read_plate_code）
FLAG_PLATE_OTHER_DEVICE = flag_review.KIND_PLATE_OTHER_DEVICE   # 读出的是别的设备编号（疑似错拍他机），高危
FLAG_PLATE_UNREADABLE = flag_review.KIND_PLATE_UNREADABLE       # 读不清编号，低危；铭牌损毁豁免期内降级为提示不标红

STATUS_NORMAL, STATUS_ABNORMAL = "normal", "abnormal"

# 后台任务种类（由 main/worker.py 分派）与优先级：导入优先，配置重发其次，照片处理垫后（工单 #2 范围 3）
# 每个异常项最多几张故障照（工单 #12 第 6 条：1–3 张；包里第 1 张在 fault_photo，其余在 fault_photos_extra）
MAX_FAULT_PHOTOS = 3
TASK_IMPORT_PACKAGE = "import_package"
TASK_PUBLISH_CONFIG = "publish_config"
TASK_PROCESS_PHOTO = "process_photo"
CONFIG_TASK_SUBJECT = "采集端配置包"


class InvalidPayload(PackageRejected):
    """包本身完好，但内容不合约定（字段缺失、未知设备等），同样整包拒收。"""


class HeldForRevokedToken(Exception):
    """记录完好、内容也合约定，但用的是已作废（或对不上设备）的二维码令牌：不入正式账，留在拦截区待处理（工单 #6、#8）。"""

    def __init__(self, reason, device):
        super().__init__(reason)
        self.reason = reason
        self.device = device


# ---------------------------------------------------------------- 照片落盘

def store_photo(photo, received_on, written):
    """把包里的照片原样写进原图归档区（只读，见 main/photo_store.py），返回 (照片名, 原图字节数)。

    没有照片返回 (None, None)；有数据但 base64 解不开返回 (None, 0)（由调用方标红「照片无法识别」）。
    认不出格式的数据（损坏、或未知的手机新格式）工单 #8 第 5 条起也原样落盘（扩展名 .bin），
    由照片处理任务判定解不开后标「格式待人工核查」——数据不丢，人能下载原件核对。
    这里只做必要的格式识别，不算指纹、不压缩——那些是低优先级照片处理任务的事。
    照片名由主系统生成（随机十六进制 + 按实际格式定的扩展名），不使用包里的任何文件名，杜绝路径穿越。
    写出的路径追加进 written：这条记录回滚时由调用方删掉，不留无主照片。
    """
    if not photo or not photo.get("data_b64"):
        return None, None
    try:
        data = base64.b64decode(photo["data_b64"], validate=True)
    except (binascii.Error, ValueError, TypeError):
        return None, 0
    if not data:
        return None, 0
    image_format = detect_image_format(data)
    extension = image_format[0] if image_format else UNKNOWN_IMAGE_EXTENSION
    name = f"{os.urandom(16).hex()}.{extension}"
    written.append(photo_store.archive_original(data, name, photo_store.partition_of(received_on)))
    return name, len(data)


def register_photo(connection, name, kind, device_id, submission_id, received_on, original_bytes):
    """登记照片存储信息，并排一个低优先级的照片处理任务（与本包的导入同一事务提交）。"""
    connection.execute(
        "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at)"
        " VALUES (?,?,?,?,?,?,?)",
        (name, kind, device_id, submission_id, photo_store.partition_of(received_on), original_bytes, now_text()))
    enqueue(connection, TASK_PROCESS_PHOTO, {"name": name}, priority=PRIORITY_LOW, subject=name)


# ---------------------------------------------------------------- 内容校验

def _require(condition, reason):
    if not condition:
        raise InvalidPayload(reason)


def _validate_shift_fields(payload):
    _require(isinstance(payload.get("shift_key"), str) and payload.get("shift_key") in SHIFT_BY_KEY, f"班次 {payload.get('shift_key')!r} 不认识")
    try:
        date.fromisoformat(payload["biz_date"])
    except (KeyError, TypeError, ValueError):
        raise InvalidPayload(f"日期 {payload.get('biz_date')!r} 格式不对")


def _validate_submission_structure(payload):
    """逐字段检查类型。采集端在外网，包内容一律当不可信输入：类型不对的整包拒收，而不是在导入中途崩溃。"""
    def is_photo(value):
        return value is None or (isinstance(value, dict) and isinstance(value.get("data_b64", ""), str))
    _require(isinstance(payload.get("device_code"), str), "设备编号类型不对")
    _require(isinstance(payload.get("signer", ""), str), "签名类型不对")
    _require(isinstance(payload.get("edit_reason", ""), str), "修改原因类型不对")
    _require(isinstance(payload.get("discovered_at", ""), (str, type(None))), "实际发现时间类型不对")
    _require(isinstance(payload.get("form_opened_at", ""), (str, type(None))), "表单打开时刻类型不对")
    _require(isinstance(payload.get("version"), int) and not isinstance(payload.get("version"), bool)
             and payload["version"] >= 1, "版本号不合法")
    _require(is_photo(payload.get("plate_photo")), "铭牌照片字段格式不对")
    _validate_template_version_fields(payload)
    _require(isinstance(payload.get("results"), list), "缺少逐项结果")
    for result in payload["results"]:
        _require(isinstance(result, dict), "逐项结果格式不对")
        _require(result.get("item_id") is None or (isinstance(result["item_id"], int)
                                                    and not isinstance(result["item_id"], bool)), "点检项编号类型不对")
        for field in ("item_name", "status", "note"):
            _require(isinstance(result.get(field, ""), str), f"逐项结果 {field} 类型不对")
        _require(isinstance(result.get("value", ""), (str, int, float)), "实测值类型不对")
        _require(isinstance(result.get("misfiled", False), bool), "误填标记类型不对")
        _require(is_photo(result.get("fault_photo")), "故障照片字段格式不对")
        _validate_extra_fault_photos(result)
    _require(isinstance(payload.get("trial_run", False), bool), "临时试车标记类型不对")


def _validate_extra_fault_photos(result):
    """第 2、3 张故障照（工单 #12 第 6 条）：可以没有（老采集端）；有就必须是照片列表，且总数不超过 3 张。"""
    extras = result.get("fault_photos_extra", [])
    _require(isinstance(extras, list) and len(extras) <= MAX_FAULT_PHOTOS - 1, "故障照片张数或格式不对")
    for photo in extras:
        _require(isinstance(photo, dict) and isinstance(photo.get("data_b64", ""), str), "故障照片字段格式不对")


def _store_fault_photos(connection, result, device, submission_id, received_at, written):
    """把一项的 1–3 张故障照落盘并登记（工单 #12 第 6 条）。返回 (第 1 张文件名, 第 2、3 张文件名列表, 有没有解不开的)。

    包里第 1 张缺失、只有后面几张时（采集端会按顺序紧排，正常不会出现）顺次前移，第 1 张总在 fault_file。
    """
    names, broken = [], False
    for photo in [result.get("fault_photo")] + list(result.get("fault_photos_extra") or []):
        name, size = store_photo(photo, received_at.date(), written)
        if name:
            register_photo(connection, name, PHOTO_KIND_FAULT, device["id"], submission_id, received_at.date(), size)
            names.append(name)
        elif size == 0:
            broken = True
    return (names[0] if names else None), names[1:], broken


def _validate_template_version_fields(payload):
    """填表页所用的模板与版本号（工单 #10 第 2 条）：可以没有（老采集端），有就必须是正整数。"""
    for field in ("template_id", "template_version"):
        value = payload.get(field)
        _require(value is None or (isinstance(value, int) and not isinstance(value, bool) and value >= 1),
                 f"{field} 类型不对")


def _find_device(connection, payload):
    """认出记录属于哪一份设备档案（工单 #11 第 5 条：编号可被报废后的新设备复用，按编号认会串账）。

    认法从准到宽：
      ① 包里带 device_id（工单 #11 起的采集端随配置包拿到、提交时回带）：按它取档案，且编号必须对得上；
      ② 没带 device_id 但带二维码令牌（工单 #6 起）：令牌从不复用，按令牌留痕找到发给哪份档案，编号对得上就是它；
      ③ 都没有（更早的采集端）或令牌对不上：按编号取在用档案；该编号只剩报废档案时取最新的那份。
    令牌对不上的记录随后仍由 _check_qr_token 拦进待处理区，不会因为这里按编号兜底而直接入账。
    """
    code = payload.get("device_code")
    device_id = payload.get("device_id")
    if device_id is not None:
        _require(isinstance(device_id, int) and not isinstance(device_id, bool), "device_id 类型不对")
        device = connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
        _require(device is not None and device["code"] == code,
                 f"设备 {code!r}（device_id={device_id}）与主系统设备档案对不上")
        return device
    token = payload.get("qr_token")
    if isinstance(token, str) and token:
        record = find_token_record(connection, token)
        if record is not None:
            device = connection.execute("SELECT * FROM devices WHERE id=?", (record["device_id"],)).fetchone()
            if device is not None and device["code"] == code:
                return device
    device = find_active_device_by_code(connection, code) or connection.execute(
        "SELECT * FROM devices WHERE code=? ORDER BY id DESC LIMIT 1", (code,)).fetchone()
    _require(device is not None, f"设备 {code!r} 不在主系统设备名单里")
    return device


def _check_qr_token(connection, device, payload, submitted_at):
    """主系统侧即刻拦截已作废令牌（工单 #6 第 1 条，两层生效口径的第①层）。

    放行：令牌就是设备现行令牌；或是本设备的旧令牌、但采集端收妥时刻早于作废时刻（作废前的合法提交）。
    拦截：作废之后才收妥的旧令牌提交、别的设备的令牌、从没发出过的令牌——抛 HeldForRevokedToken。
    包里没有令牌字段的（工单 #6 之前的采集端打的包）照旧导入，不因升级丢数据。
    收妥时刻用采集端服务器时间（提交的 received_at / 申报的 declared_at），与作废时刻同为厂区时间口径。
    """
    token = payload.get("qr_token")
    if token is None:
        return
    _require(isinstance(token, str) and token, "二维码令牌类型不对")
    if token == device["qr_token"] and not device["retired_at"]:
        return
    record = find_token_record(connection, token)
    if record is None or record["device_id"] != device["id"]:
        raise HeldForRevokedToken(f"所用二维码令牌不属于设备 {device['code']}（未知或别的设备的令牌）", device)
    if record["revoked_at"] is None:
        return  # 本设备未作废的令牌（正常不会与现行令牌不同，防御性放行）
    revoked_at = to_factory_time(datetime.fromisoformat(record["revoked_at"]))
    if submitted_at < revoked_at:
        return
    what = "随设备停用作废" if record["revoke_kind"] == REVOKE_KIND_RETIRED else "已作废重发"
    raise HeldForRevokedToken(
        f"所用二维码标签（令牌 {record['token_hint']}…）{what}于 {revoked_at:%m-%d %H:%M}，"
        f"该包 {submitted_at:%m-%d %H:%M} 才在采集端收妥（摆渡间隙里的旧标签提交）", device)


def _parse_time(text, field):
    try:
        return to_factory_time(datetime.fromisoformat(text))
    except (TypeError, ValueError):
        raise InvalidPayload(f"{field} {text!r} 不是合法时间")


# ---------------------------------------------------------------- 免检申报

def import_exception(connection, submission_uuid, payload, check_token=True):
    """导入采集端的班次免检申报（需求§8②：本班未开机、停机维修、请假无人替等，按设备×班次申报）。

    check_token=False 只用于拦截区放行（工单 #8 第 2 条：有权限的人核实后放行，不再按令牌拦）。
    """
    _validate_shift_fields(payload)
    _require(isinstance(payload.get("device_code"), str), "设备编号类型不对")
    for field in ("reason", "declarer"):
        _require(isinstance(payload.get(field, ""), str), f"{field} 类型不对")
    device = _find_device(connection, payload)
    declared_at = _parse_time(payload.get("declared_at"), "申报时间")
    if check_token:
        _check_qr_token(connection, device, payload, declared_at)
    summary = f"{device['code']} {payload['biz_date']} {shift_name(payload['shift_key'])} 免检申报"
    record_month_change(connection, payload["biz_date"], "封账后到达的免检申报", summary)
    # 归属按申报当时固化（工单 #4 第 8 条）；采集端只能申报当班例外（第 3 条④），事后补报只在内网后台
    connection.execute(
        "INSERT OR IGNORE INTO shift_exceptions(submission_uuid, device_id, biz_date, shift_key, reason, declarer,"
        " declared_at, source, division, team) VALUES (?,?,?,?,?,?,?,?,?,?)",
        (submission_uuid, device["id"], payload["biz_date"], payload["shift_key"], str(payload.get("reason", ""))[:200],
         str(payload.get("declarer", ""))[:50], payload["declared_at"], "采集端申报", device["division"],
         device["team"] or ""))
    return summary


# ---------------------------------------------------------------- 点检提交

def import_submission(connection, submission_uuid, payload, written, check_token=True):
    """导入一次点检提交（一个版本）。返回 (说明文字, 是否乱序晚到)。written 收集本条写出的照片文件名。

    check_token=False 只用于拦截区放行（工单 #8 第 2 条）。
    """
    _validate_shift_fields(payload)
    _validate_submission_structure(payload)
    device = _find_device(connection, payload)
    received_at = _parse_time(payload.get("received_at"), "收到时间")
    if check_token:
        _check_qr_token(connection, device, payload, received_at)  # 先于照片落盘：被拦下的记录不在正式区留任何东西
    biz_date, shift_key, version = payload["biz_date"], payload["shift_key"], payload["version"]
    discovered_at = _parse_time(payload["discovered_at"], "实际发现时间") if payload.get("discovered_at") else None
    if discovered_at is not None:
        # 需求§5：实际发现时间是「开机用了一段时间才发现」，只能落在本班开始到提交之间；越界的截到边界
        shift_start = shift_times(date.fromisoformat(biz_date), shift_key).starts_at
        discovered_at = min(max(discovered_at, shift_start), received_at)
    form_opened_at = _parse_time(payload["form_opened_at"], "表单打开时刻") if payload.get("form_opened_at") else None
    timing = classify_timing(date.fromisoformat(biz_date), shift_key, received_at)
    # 乱序晚到（工单 #8 第 3 条）：本设备已经入账了比这条更晚在采集端收到的记录，这条才到
    out_of_order = any(to_factory_time(datetime.fromisoformat(row["received_at"])) > received_at
                       for row in connection.execute(
                           "SELECT received_at FROM submissions WHERE device_id=? AND source='采集端' "
                           "AND received_at >= ?", (device["id"], (received_at - timedelta(days=1)).isoformat())))

    # 需求§5：同一班次的每次修改都生成新版本、全部保留。只有版本号比已有的都大才成为「当前版」；
    # 版本号更小的包（极少见：摆渡乱序）照样入库留痕，但标为已取代，不会把新版本顶掉。
    # 两部手机同时改同一班次会撞出相同版本号：版本号相同时以服务器收到时间更晚的为当前版。
    newest = connection.execute(
        "SELECT version, received_at FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? "
        "ORDER BY version DESC, received_at DESC LIMIT 1", (device["id"], biz_date, shift_key)).fetchone()
    becomes_current = (newest is None or version > newest["version"]
                       or (version == newest["version"]
                           and received_at > to_factory_time(datetime.fromisoformat(newest["received_at"]))))

    # 上一份当前版（比较「异常改回正常」、沿用故障照用）。导入前取，乱序晚到的旧版本不会被当成「上一版」。
    previous_current = connection.execute(
        "SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
        (device["id"], biz_date, shift_key)).fetchone() if becomes_current else None
    if becomes_current:
        connection.execute("UPDATE submissions SET record_state='superseded' "
                           "WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
                           (device["id"], biz_date, shift_key))

    # 铭牌照：本版没重拍就沿用本班【首次提交】的照片与指纹，证据等级与复核结论也随之沿用
    # （工单 #4 第 9 条：改单不强制重拍，避免拿旧图重拍撞库误报；不重复查重，避免和自己比出「重复」）。
    # 新照片的指纹与证据等级由照片处理任务稍后填上（此前为空，页面显示「校验中」）；被沿用的照片若还没处理完，
    # 处理任务完成时会一并更新所有沿用它的版本（按 plate_file 更新）。
    plate_file, plate_size = store_photo(payload.get("plate_photo"), received_at.date(), written)
    inherited = None
    if plate_file is None and plate_size is None:
        inherited = connection.execute(
            "SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND plate_file IS NOT NULL "
            "ORDER BY version, id LIMIT 1", (device["id"], biz_date, shift_key)).fetchone()

    # 工单 #10 第 2 条：固化本条记录所用的模板版本，逐项按该版本的阈值判定
    template_id, template_version, version_items = frozen_version_for(connection, device, payload, received_at)
    cursor = connection.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer,"
        " received_at, timing, edit_reason, discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash,"
        " plate_exif_at, plate_inherited, evidence_level, imported_at, source, division, team, template_id,"
        " template_version) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (submission_uuid, device["id"], biz_date, shift_key, version, "current" if becomes_current else "superseded",
         str(payload.get("signer", ""))[:50], received_at.isoformat(), timing,
         str(payload.get("edit_reason", ""))[:300], discovered_at.isoformat() if discovered_at else None,
         form_opened_at.isoformat() if form_opened_at else None,
         plate_file or (inherited["plate_file"] if inherited else None),
         inherited["plate_sha256"] if inherited else None, inherited["plate_average_hash"] if inherited else None,
         inherited["plate_exif_at"] if inherited else None,
         1 if inherited else 0, None, now_text(), "采集端", device["division"], device["team"] or "", template_id,
         template_version))
    submission_id = cursor.lastrowid
    if payload.get("trial_run") is True:
        _mark_trial_run(connection, device, submission_id, biz_date, shift_key, payload, received_at)
    if plate_file:
        register_photo(connection, plate_file, PHOTO_KIND_PLATE, device["id"], submission_id, received_at.date(),
                       plate_size)

    abnormal_count, back_to_normal = _import_item_results(connection, device, submission_id, payload, received_at,
                                                          previous_current, written, version_items)
    # 按业务时间重算本版涉及的每个点检项的异常事件链（乱序晚到、同班改单都在这里一并理顺）。
    # 自本班上班时刻起重算（工单 #8 第 3 条）：本版的观察时刻都落在本班之内，更早的已关闭事件不受影响
    shift_start = shift_times(date.fromisoformat(biz_date), shift_key).starts_at
    for item_id, item_name in _item_ids_of(connection, submission_id):
        rebuild_item_events(connection, device["id"], item_id, item_name, since=shift_start)
    if back_to_normal:
        reset_shift_review(connection, device["id"], biz_date, shift_key, submission_id,
                           f"本版把「{'、'.join(back_to_normal)}」由异常改回正常")

    if inherited:
        evidence = inherited["evidence_level"]          # 被沿用的照片还没校验完时为空，处理任务完成时补上
    elif plate_file:
        evidence = None                                 # 等照片处理任务（低优先级）校验后填上
    else:
        evidence = EVIDENCE_NEEDS_REVIEW
        _add_flag(connection, submission_id, device["id"], FLAG_UNREADABLE_PHOTO,
                  "铭牌照片缺失或不是可识别的图片，请人工核对")
    connection.execute("UPDATE submissions SET evidence_level=? WHERE id=?", (evidence, submission_id))
    _check_guards(connection, device, submission_id, biz_date, shift_key, received_at, timing)

    label = f"{device['code']} {biz_date} {shift_name(shift_key)}"
    if timing in COMPLETING_TIMINGS:
        # 原班次已冻结为漏检后又收到合格迟交（摆渡延迟晚到）：结论改记逾期补填，变更过程留痕（工单 #4 第 4 条）
        overturn_verdict(connection, device["id"], biz_date, shift_key, TIMING_NAMES[timing],
                         f"收到第 {version} 版（服务器收到 {received_at:%m-%d %H:%M}，{TIMING_NAMES[timing]}）", "系统导入")
    record_month_change(connection, biz_date, "封账后到达的点检记录", f"{label} 第 {version} 版")
    summary = (f"{label} 第 {version} 版（{TIMING_NAMES[timing]}，异常 {abnormal_count} 项，"
               f"证据等级 {evidence or '校验中'}）")
    if out_of_order:
        summary += f"；乱序晚到，异常事件链已自 {shift_start:%m-%d %H:%M} 起按业务时间重算"
    return summary, out_of_order


def _mark_trial_run(connection, device, submission_id, biz_date, shift_key, payload, received_at):
    """临时试车点检（工单 #12 第 8 条）：闲置/封存/停运期间扫码选「临时试车点检」提交的记录。

    记录照常入库（期间免检，本就不算漏检，也不因此算「完成」以外的任何考核），只是：标黄（submissions.trial_run，
    记录列表、详情与首页单元格上显示「临时试车」）；通知该事业部设备员与设备部门确认这台设备是否恢复在用——
    设备状态不自动改，恢复与否由设备员在设备详情页定。同一设备同一班次只通知一次（改单不重复通知）。
    """
    connection.execute("UPDATE submissions SET trial_run=1 WHERE id=?", (submission_id,))
    label = f"{device['code']} {biz_date} {shift_name(shift_key)}"
    notify(connection, NOTICE_TRIAL_RUN, f"{device['code']} 有临时试车点检，请确认是否恢复在用",
           f"{device['code']} {device['name'] or ''} 当前登记为免检状态（闲置/封存/停运），{label} 收到"
           f" {payload.get('signer', '')} 提交的「临时试车点检」（服务器收到 {received_at:%m-%d %H:%M}）。"
           f"请确认设备是否已恢复使用：已恢复的到设备详情页改回「在用」；仍在试车或停用的，处理本通知并写明情况即可。",
           device_id=device["id"], division=device["division"], dedupe_key=f"试车点检:{device['id']}:{biz_date}:{shift_key}")


# ---------------------------------------------------------------- 追加异常补充上报（工单 #9 第 2 条）

def _validate_supplement_structure(payload):
    """补充上报逐字段检查类型（采集端在外网，包内容一律当不可信输入）。"""
    _validate_template_version_fields(payload)
    _require(isinstance(payload.get("device_code"), str), "设备编号类型不对")
    _require(isinstance(payload.get("signer", ""), str), "签名类型不对")
    _require(isinstance(payload.get("discovered_at", ""), (str, type(None))), "实际发现时间类型不对")
    _require(isinstance(payload.get("form_opened_at", ""), (str, type(None))), "表单打开时刻类型不对")
    _require(isinstance(payload.get("results"), list) and payload["results"], "补充上报缺少异常项")
    for result in payload["results"]:
        _require(isinstance(result, dict), "补充上报异常项格式不对")
        _require(result.get("item_id") is None or (isinstance(result["item_id"], int)
                                                    and not isinstance(result["item_id"], bool)), "点检项编号类型不对")
        for field in ("item_name", "note"):
            _require(isinstance(result.get(field, ""), str), f"补充上报 {field} 类型不对")
        fault = result.get("fault_photo")
        _require(fault is None or (isinstance(fault, dict) and isinstance(fault.get("data_b64", ""), str)),
                 "故障照片字段格式不对")
        _validate_extra_fault_photos(result)


def import_supplement(connection, submission_uuid, payload, written, check_token=True):
    """导入一次追加异常补充上报（非原终端，工单 #9 第 2 条）。返回 (说明文字, 是否乱序晚到=False)。

    另存一条关联本班的补充记录：版本号 0、record_state=supplement、来源「补充上报」，不进本班版本链、不改当前版、
    不计本班完成；逐项只有「异常」（补充上报不能报正常）。随后按业务时间重算涉及点检项的异常事件链——
    没有进行中的事件就开新事件；同班原记录后来的「正常」不会把它关掉（main/abnormal_events.py）——并通知设备员。
    check_token=False 只用于拦截区放行（工单 #8 第 2 条）。
    """
    _validate_shift_fields(payload)
    _validate_supplement_structure(payload)
    device = _find_device(connection, payload)
    received_at = _parse_time(payload.get("received_at"), "收到时间")
    if check_token:
        _check_qr_token(connection, device, payload, received_at)
    biz_date, shift_key = payload["biz_date"], payload["shift_key"]
    shift_start = shift_times(date.fromisoformat(biz_date), shift_key).starts_at
    discovered_at = _parse_time(payload["discovered_at"], "实际发现时间") if payload.get("discovered_at") else None
    if discovered_at is not None:
        discovered_at = min(max(discovered_at, shift_start), received_at)   # 同点检提交：截到本班开始与收到之间
    form_opened_at = _parse_time(payload["form_opened_at"], "表单打开时刻") if payload.get("form_opened_at") else None
    timing = classify_timing(date.fromisoformat(biz_date), shift_key, received_at)
    template_id, template_version, version_items = frozen_version_for(connection, device, payload, received_at)
    cursor = connection.execute(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer,"
        " received_at, timing, edit_reason, discovered_at, form_opened_at, evidence_level, imported_at, source,"
        " division, team, template_id, template_version) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        (submission_uuid, device["id"], biz_date, shift_key, 0, RECORD_STATE_SUPPLEMENT,
         str(payload.get("signer", ""))[:50], received_at.isoformat(), timing, "",
         discovered_at.isoformat() if discovered_at else None, form_opened_at.isoformat() if form_opened_at else None,
         EVIDENCE_NOT_APPLICABLE, now_text(), SOURCE_SUPPLEMENT, device["division"], device["team"] or "",
         template_id, template_version))
    submission_id = cursor.lastrowid
    items_by_id, items_by_name = _item_lookup(connection, device, version_items)
    names = []
    for result in payload["results"]:
        item = items_by_id.get(result.get("item_id")) or items_by_name.get(result.get("item_name"))
        item_name = item["name"] if item is not None else str(result.get("item_name", "（未知点检项）"))[:100]
        fault_file, extra_files, broken = _store_fault_photos(connection, result, device, submission_id, received_at,
                                                              written)
        if broken:
            _add_flag(connection, submission_id, device["id"], FLAG_UNREADABLE_PHOTO,
                      f"补充上报「{item_name}」的故障照片不是可识别的图片，请人工核对")
        connection.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_file, "
            "extra_fault_files, " + ", ".join(FROZEN_ITEM_COLUMN_NAMES) + ") VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (submission_id, item["id"] if item is not None else None, item_name, STATUS_ABNORMAL, "",
             str(result.get("note", ""))[:300], fault_file, json.dumps(extra_files) if extra_files else None)
            + frozen_item_columns(item, "补充上报：只能报异常（非原终端追加，工单 #9 第 2 条）"))
        names.append(item_name)
    for item_id, item_name in _item_ids_of(connection, submission_id):
        rebuild_item_events(connection, device["id"], item_id, item_name, since=shift_start)
    label = f"{device['code']} {biz_date} {shift_name(shift_key)}"
    notify(connection, NOTICE_SUPPLEMENT_REPORT, f"{device['code']} 收到异常补充上报",
           f"{device['code']} {device['name'] or ''} {biz_date} {shift_name(shift_key)}：{payload.get('signer', '')} "
           f"用另一部手机追加上报异常「{'、'.join(names)}」（服务器收到 {received_at:%m-%d %H:%M}）。已登记为异常事件，"
           f"请到「异常事件」页跟进；原点检记录未改动。",
           device_id=device["id"], division=device["division"], dedupe_key=f"补充上报:{submission_uuid}")
    record_month_change(connection, biz_date, "封账后到达的异常补充上报", f"{label} 补充上报")
    return f"{label} 异常补充上报（{'、'.join(names)}）", False


def _check_guards(connection, device, submission_id, biz_date, shift_key, received_at, timing):
    """班次护栏的事后核对（工单 #4 第 4 条）：采集端本应拦下的越界提交，到了主系统照收不丢，但标红请设备员核对。"""
    times = shift_times(date.fromisoformat(biz_date), shift_key)
    if timing == TIMING_BEYOND_GUARD:
        _add_flag(connection, submission_id, device["id"], FLAG_BEYOND_GUARD,
                  f"收到时间 {received_at:%m-%d %H:%M} 已过本班迟交护栏（{times.late_guard_ends_at:%m-%d %H:%M}），"
                  f"内容照收，不计本班完成")
    elif timing == TIMING_EARLY and received_at < times.early_opens_at:
        _add_flag(connection, submission_id, device["id"], FLAG_BEFORE_EARLY_GUARD,
                  f"收到时间 {received_at:%m-%d %H:%M} 早于本班可提前填写的时刻（{times.early_opens_at:%m-%d %H:%M}）")


def _item_ids_of(connection, submission_id):
    return [(row["item_id"], row["item_name"]) for row in connection.execute(
        "SELECT item_id, item_name FROM submission_items WHERE submission_id=? AND item_id IS NOT NULL", (submission_id,))]


def reset_shift_review(connection, device_id, biz_date, shift_key, submission_id, reason, actor="系统导入"):
    """把「异常」改回「正常」的版本：重置本班铭牌照的复核状态、重新进待复核队列（工单 #4 第 9 条）。

    本班已复核过的标红重新打开（原复核结论写进说明留痕），并新增一条「异常改回正常」标红挂在本版上。
    只改普通数值或追加异常的版本不调用本函数，原复核结论保留。
    """
    # 工单 #11 第 3 条：高危项的事业部初核也算「复核过」，一并重置（初核与终核意见都写进说明留痕，flag_reviews 另有逐次记录）
    reviewed = connection.execute(
        "SELECT f.* FROM flags f JOIN submissions s ON s.id=f.submission_id WHERE s.device_id=? AND s.biz_date=? "
        "AND s.shift_key=? AND (f.reviewed_at IS NOT NULL OR f.staff_reviewed_at IS NOT NULL)",
        (device_id, biz_date, shift_key)).fetchall()
    for flag in reviewed:
        earlier = "；".join(f"{who} {when[:16]}：{what}" for who, when, what in (
            (flag["reviewer"], flag["reviewed_at"], flag["review_note"]),
            (flag["staff_reviewer"], flag["staff_reviewed_at"], flag["staff_review_note"])) if when)
        connection.execute(
            "UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, staff_reviewed_at=NULL,"
            " staff_reviewer=NULL, staff_review_note=NULL, detail=? WHERE id=?",
            (f"{flag['detail']}（原复核：{earlier}；因{reason}重置，重新待复核）", flag["id"]))
    _add_flag(connection, submission_id, device_id, FLAG_ABNORMAL_TO_NORMAL, f"{reason}，复核状态已重置，请重新复核")
    if reviewed:
        record_audit(connection, actor, "重置复核状态", f"设备 {device_id} {biz_date} {shift_name(shift_key)}：{reason}")


def _item_lookup(connection, device, version_items):
    """逐项结果对点检项定义：先按固化版本的快照（编号、名称），快照里没有的再按设备现绑模板的库行找
    （例如快照缺失的旧数据）。返回 ({编号: 定义}, {名称: 定义})。"""
    by_id = {row["id"]: dict(row) for row in connection.execute(
        "SELECT * FROM template_items WHERE template_id=?", (device["template_id"],))}
    by_id.update(version_items or {})
    by_name = {item["name"]: item for item in by_id.values()}
    by_name.update({item["name"]: item for item in (version_items or {}).values()})
    return by_id, by_name


def _import_item_results(connection, device, submission_id, payload, received_at, previous_current, written,
                         version_items=None):
    """逐项入库、按记录固化的模板版本重判数值超限、沿用上一版的故障照片。
    返回 (本版异常项数, 由异常改回正常的点检项名)。"""
    items_by_id, items_by_name = _item_lookup(connection, device, version_items)
    previous_items = {}
    if previous_current is not None:
        previous_items = {row["item_id"]: row for row in connection.execute(
            "SELECT * FROM submission_items WHERE submission_id=?", (previous_current["id"],))}
    abnormal_count, back_to_normal = 0, []
    for result in payload["results"]:
        if not isinstance(result, dict):
            raise InvalidPayload("逐项结果格式不对")
        item = items_by_id.get(result.get("item_id")) or items_by_name.get(result.get("item_name"))
        value = str(result.get("value", ""))[:50]
        # 数值项超出正常范围自动判异常（需求「推进方式·原型范围」：数值超限自动判异常），按记录固化的模板版本
        # 的阈值与开闭重判（工单 #10 第 2、5 条）；填的不是数字不自动判定，以操作者自选的正常/异常为准；
        # 文字项不从文字里判异常，只看独立的正常/异常开关
        if item is not None:
            status, judge_basis = judge_status(item, result.get("status"), value)
        else:
            status = STATUS_ABNORMAL if result.get("status") == STATUS_ABNORMAL else STATUS_NORMAL
            judge_basis = "模板里找不到这一项，按操作者选的正常/异常"
        item_id = item["id"] if item is not None else None
        before = previous_items.get(item_id) if item_id is not None else None
        fault_file, extra_files, fault_inherited = None, [], 0
        if status == STATUS_ABNORMAL:
            sent_any = bool(result.get("fault_photo") or result.get("fault_photos_extra"))
            if sent_any:
                # 1–3 张故障照（工单 #12 第 6 条）；解不开的照常由照片处理任务另行标出，这里不中断导入
                fault_file, extra_files, _broken = _store_fault_photos(connection, result, device, submission_id,
                                                                       received_at, written)
            elif before is not None and before["fault_file"]:
                # 本版没重拍故障照：沿用上一版的（含第 2、3 张），附件随版本保留不丢失（工单 #4 第 2 条①）
                fault_file, extra_files, fault_inherited = before["fault_file"], item_fault_files(before)[1:], 1
        item_name = item["name"] if item is not None else str(result.get("item_name", "（未知点检项）"))[:100]
        # 「误填」只对「由异常改回正常」有意义（工单 #4 第 6 条①）
        misfiled = 1 if (result.get("misfiled") is True and status == STATUS_NORMAL and before is not None
                         and before["status"] == STATUS_ABNORMAL) else 0
        connection.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_file,"
            " extra_fault_files, fault_inherited, misfiled, " + ", ".join(FROZEN_ITEM_COLUMN_NAMES) + ")"
            " VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            (submission_id, item_id, item_name, status, value, str(result.get("note", ""))[:300], fault_file,
             json.dumps(extra_files) if extra_files else None, fault_inherited, misfiled)
            + frozen_item_columns(item, judge_basis))
        if status == STATUS_ABNORMAL:
            abnormal_count += 1
        elif before is not None and before["status"] == STATUS_ABNORMAL:
            back_to_normal.append(item_name)
    return abnormal_count, back_to_normal


def _add_flag(connection, submission_id, device_id, kind, detail):
    """标红：进设备部门（全部）与该设备所属事业部设备员（仅本事业部）的待复核清单（需求§2）。
    产生时即定风险等级（工单 #11 第 3 条，规则见 main/flag_review.py），决定谁复核即闭环。"""
    connection.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) VALUES (?,?,?,?,?,?)",
                       (submission_id, device_id, kind, detail, now_text(), flag_review.classify_risk(kind, detail)))


# ---------------------------------------------------------------- 照片处理（低优先级后台任务）

def process_photo(connection, task):
    """照片处理任务：读原图 → 算指纹（SHA-256、感知哈希）、取 EXIF → 写独立指纹库 → 生成压缩工作副本 →
    铭牌照做事后校验（查重、EXIF 时间）并定证据等级。

    可重复执行：已处理过的直接跳过；指纹库按照片名覆盖写；标红与「已处理」标记和任务完成在同一事务提交，
    中途失败整体回滚后重跑，不会出现重复标红。
    """
    name = task["payload"]["name"]
    photo = connection.execute("SELECT * FROM photo_files WHERE name=?", (name,)).fetchone()
    if photo is None or photo["processed_at"]:
        return
    path = photo_store.original_path(photo["partition"], name)
    if not os.path.isfile(path):
        if photo["original_purged_at"]:  # 排队太久原图已轮换（极端积压）：没有可处理的了，记完成
            connection.execute("UPDATE photo_files SET processed_at=? WHERE name=?", (now_text(), name))
            return
        raise FileNotFoundError(f"原图 {name} 不在归档区")
    with open(path, "rb") as handle:
        data = handle.read()
    submission = connection.execute(
        "SELECT s.*, d.code AS device_code FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.id=?",
        (photo["submission_id"],)).fetchone()
    if not can_decode(data):
        _mark_format_pending_review(connection, photo, submission)
        return
    sha, average_hash, exif = sha256_hex(data), average_hash_hex(data), exif_taken_at(data)
    work_bytes = photo_store.make_work_copy(photo["partition"], name)
    received_at = to_factory_time(datetime.fromisoformat(submission["received_at"]))
    fingerprint_store.record({
        "photo_name": name, "kind": photo["kind"], "device_id": submission["device_id"],
        "device_code": submission["device_code"], "submission_id": submission["id"],
        "submission_uuid": submission["submission_uuid"],
        "biz_date": submission["biz_date"], "shift_key": submission["shift_key"],
        "received_at": received_at.isoformat(), "exif_taken_at": exif.isoformat() if exif else None,
        "sha256": sha, "average_hash": average_hash, "recorded_at": now_text()})
    if photo["kind"] == PHOTO_KIND_PLATE:
        evidence = _run_plate_checks(connection, submission, name, sha, average_hash, exif, received_at,
                                     read_plate_code(data))
        # 首次出现这张照片的版本和后来沿用它的版本一起更新
        connection.execute(
            "UPDATE submissions SET plate_sha256=?, plate_average_hash=?, plate_exif_at=?, evidence_level=? "
            "WHERE plate_file=?", (sha, average_hash, exif.isoformat() if exif else None, evidence, name))
    connection.execute("UPDATE photo_files SET processed_at=?, work_bytes=? WHERE name=?", (now_text(), work_bytes, name))


def _mark_format_pending_review(connection, photo, submission):
    """图片解码不了（工单 #8 第 5 条降级）：原图已原样在归档区，跳过压缩副本、指纹、EXIF 核对与 OCR，
    记处理完成（不重试、不卡队列），标红「格式待人工核查」；铭牌照的证据等级定为待复核。
    页面上这张照片没有可显示的工作副本，提供原件下载供人工核对。"""
    name = photo["name"]
    connection.execute("UPDATE photo_files SET processed_at=?, format_pending_review=1 WHERE name=?",
                       (now_text(), name))
    what = "铭牌照片" if photo["kind"] == PHOTO_KIND_PLATE else "故障照片"
    _add_flag(connection, submission["id"], submission["device_id"], FLAG_FORMAT_PENDING_REVIEW,
              f"{what}的图片格式无法解码（可能是损坏的文件或暂不支持的手机图片格式），已原样保存，"
              f"未做压缩、指纹查重与拍摄时间核对，请下载原件人工核查")
    if photo["kind"] == PHOTO_KIND_PLATE:
        connection.execute("UPDATE submissions SET evidence_level=? WHERE plate_file=?", (EVIDENCE_NEEDS_REVIEW, name))


# ---- 铭牌编号 OCR（需求§2 第①层）
# 识别引擎尚未接入（README「桩」）：read_plate_code 恒返回 PLATE_OCR_NOT_RUN，不标红、不判失败，编号核对靠人工看照片。
# 接入后约定返回：识别出的编号文本；读不清返回空串 ""。结论处理（含铭牌损毁豁免期，工单 #11 第 6 条）已按此约定写好，
# 见 _check_plate_code；测试用替身识别函数验证这套结论处理。
PLATE_OCR_NOT_RUN = None


def read_plate_code(image_bytes):
    """铭牌编号 OCR 的桩（见上）。"""
    return PLATE_OCR_NOT_RUN


def _normalized_code(text):
    """编号比对前去空白、统一大写（OCR 常把空格、大小写认得不稳）。"""
    return re.sub(r"\s+", "", text or "").upper()


def _check_plate_code(connection, submission, ocr_code, received_at):
    """铭牌编号 OCR 结论（需求§2：读对=通过；读不清=照常提交、进待复核；读成别的编号=标红），返回是否需要复核。

    工单 #11 第 6 条：设备处在铭牌损毁豁免期内（按记录的服务器收到时刻判断）时，「读不清」降级为记录上的提示、不标红；
    读成别的编号（疑似错拍他机）不在豁免之列，照常标红。
    """
    if ocr_code is PLATE_OCR_NOT_RUN:
        return False
    if ocr_code == "":
        waiver = plate_waivers.active_waiver(connection, submission["device_id"], received_at)
        if waiver is not None:
            connection.execute(
                "UPDATE submissions SET plate_hint=? WHERE plate_file=?",   # 沿用这张铭牌照的后续版本一并提示
                (f"铭牌编号读不清：设备处在铭牌损毁豁免期（至 {waiver['ends_at'][:16].replace('T', ' ')}，"
                 f"{waiver['reason']}），按豁免只提示、不标红", submission["plate_file"]))
            return False
        _add_flag(connection, submission["id"], submission["device_id"], FLAG_PLATE_UNREADABLE,
                  "铭牌照片上的设备编号认不出（照片本身可用），请看照片人工核对")
        return True
    if _normalized_code(ocr_code) != _normalized_code(submission["device_code"]):
        _add_flag(connection, submission["id"], submission["device_id"], FLAG_PLATE_OTHER_DEVICE,
                  f"铭牌照片上读出的编号是「{ocr_code}」，与二维码对应的设备 {submission['device_code']} 不符（疑似错拍他机）")
        return True
    return False


def _run_plate_checks(connection, submission, photo_name, plate_sha, plate_hash, plate_exif, received_at,
                      ocr_code=PLATE_OCR_NOT_RUN):
    """铭牌照事后校验（需求§2 第②③层），返回证据等级。

    ③ 指纹查重：查独立指纹库里该设备【其他班次】的历史铭牌照（同一班次内的修改版本重传同一张照片是正常的），
       不回读原图（原图 2 个月就轮换了，指纹长期保存）。文件哈希相同=同一文件；感知哈希距离很近=同一张照片
       被缩放/转码后再用——只标红待人工复核，不自动定罪。这一层不依赖 EXIF。
    ② EXIF 时间：拍摄时间与服务器收到时间相差超过 EXIF_MAX_DEVIATION 标红；没有 EXIF 不算异常。
    ① 铭牌编号 OCR（需求§2）：引擎未接入，是桩——不标红、不判失败，编号核对靠人工看照片（见 README「桩」）；
       结论处理与铭牌损毁豁免期（工单 #11 第 6 条）见 _check_plate_code。
    """
    evidence = EVIDENCE_NEEDS_REVIEW if _check_plate_code(connection, submission, ocr_code, received_at) \
        else EVIDENCE_MEDIUM
    history = fingerprint_store.plate_history(submission["device_id"], photo_name, submission["biz_date"],
                                              submission["shift_key"])
    for earlier in history:
        if plate_sha and earlier["sha256"] == plate_sha:
            reason = "文件哈希完全一致"
        else:
            distance = hash_distance(plate_hash, earlier["average_hash"])
            if distance is None or distance > DUPLICATE_PHOTO_MAX_HASH_DISTANCE:
                continue
            reason = f"感知哈希高度相似（相差 {distance} 位）"
        _add_flag(connection, submission["id"], submission["device_id"], FLAG_DUPLICATE_PHOTO,
                  f"{reason}：与 {earlier['biz_date']} {shift_name(earlier['shift_key'])} 的铭牌照疑似同一张照片")
        evidence = EVIDENCE_NEEDS_REVIEW
        break
    if plate_exif is not None:
        deviation = abs(received_at - plate_exif)
        if deviation > EXIF_MAX_DEVIATION:
            _add_flag(connection, submission["id"], submission["device_id"], FLAG_EXIF_TIME,
                      f"EXIF 拍摄时间 {plate_exif:%Y-%m-%d %H:%M} 与服务器收到时间 {received_at:%Y-%m-%d %H:%M}"
                      f" 相差 {deviation.total_seconds() / 3600:.1f} 小时")
            evidence = EVIDENCE_NEEDS_REVIEW
        elif evidence == EVIDENCE_MEDIUM:
            evidence = EVIDENCE_STRONG
    return evidence


# ---------------------------------------------------------------- 收件与导入任务

# 包级结果（ferry_imports.result）与逐条结果（ferry_records.result）
RESULT_IMPORTED, RESULT_DUPLICATE, RESULT_HELD, RESULT_REJECTED = "imported", "duplicate", "held", "rejected"
RECORD_KIND_NAMES = {KIND_SUBMISSION: "点检提交", KIND_EXCEPTION: "免检申报", KIND_SUPPLEMENT: "异常补充上报"}
# 记录编号的合法形式：采集端生成的是 32 位十六进制；旧单条包沿用包编号，也是 32 位十六进制。放宽一点只防注入怪字符
_RECORD_UUID_PATTERN = re.compile(r"^[0-9A-Za-z_-]{8,64}$")


def _record_import(connection, filename, pkg_id, kind, result, detail):
    connection.execute(
        "INSERT INTO ferry_imports(pkg_id, filename, kind, result, detail, processed_at) VALUES (?,?,?,?,?,?)"
        " ON CONFLICT(filename) DO UPDATE SET result=excluded.result, detail=excluded.detail,"
        " processed_at=excluded.processed_at", (pkg_id, filename, kind, result, detail, now_text()))


def _record_record(connection, pkg_id, filename, record, result, detail, out_of_order=False):
    connection.execute(
        "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, out_of_order, detail,"
        " processed_at) VALUES (?,?,?,?,?,?,?,?)",
        (pkg_id, filename, record["submission_uuid"], record["record_kind"], result, 1 if out_of_order else 0, detail,
         now_text()))


def collect_inbox(connection):
    """收件（很快，网页「立即收件」按钮也可调用）：把收件箱里已到达的包移进导入待处理区，
    并给待处理区里还没有未了结导入任务的包登记导入任务。返回新登记的任务数。

    先移走再登记：收件箱里的包只会被登记一次；移到一半中断、登记前中断，下一轮扫待处理区时都会补登记。
    待处理区里已有同名包（同一个包被重复投递、前一个还没处理完）时，这个先留在收件箱，等下一轮。
    """
    for filename in list_ready_packages(PATHS.ferry_inbox):
        if not os.path.exists(os.path.join(PATHS.import_staging_dir, filename)):
            archive_package(os.path.join(PATHS.ferry_inbox, filename), PATHS.import_staging_dir, filename)
    added = 0
    for filename in list_ready_packages(PATHS.import_staging_dir):
        if not has_open_task(connection, TASK_IMPORT_PACKAGE, filename):
            enqueue(connection, TASK_IMPORT_PACKAGE, {"filename": filename}, priority=PRIORITY_HIGH, subject=filename)
            added += 1
    connection.commit()
    return added


# 导入任务中属于「暂时性故障」的异常：不拒收包，任务记失败后自动重试（包留在待处理区，不丢）
_TRANSIENT_ERRORS = (OSError, sqlite3.OperationalError)


def archive_imported_package(path, filename):
    """导入完成（含重复投递）的包移进「已导入归档目录」，并把文件修改时间记为此刻（入账之后）。

    工单 #7 第 7 条：恢复到备份点 T 后，重放归档里「修改时间晚于 T」的包，补回 T 之后从外网导入的数据。
    移动会保留包在摆渡卷上的原修改时间（那是采集端打包的时间，可能早于 T），所以这里改成归档时刻；
    又因为是先提交、后归档，归档时刻一定晚于入账时刻——晚于 T 入账的包不会因为时间早于 T 被漏掉。
    归档保留天数在备份设置页配置（7–14 天），由后台进程的轮换清理删除过期归档，见 main/restore.py。
    """
    if archive_package(path, PATHS.imported_dir, filename):
        try:
            os.utime(os.path.join(PATHS.imported_dir, filename))
        except OSError as error:
            print(f"[摆渡包] 记录归档时间 {filename} 失败：{error}", flush=True)


def records_of_package(header, payload):
    """把包里的内容展开成记录列表 [{record_kind, submission_uuid, content}]，结构不对整包拒收。

    batch 包（工单 #8 起）直接取 records；之前的单条包（submission / exception）当作一条记录，
    记录编号取 payload 里的 submission_uuid（若有）或包编号——旧采集端一条一包，包编号就是记录编号。
    """
    kind = header["kind"]
    if kind == KIND_BATCH:
        records = payload.get("records") if isinstance(payload, dict) else None
        if not isinstance(records, list) or not records:
            raise InvalidPayload("批量包里没有记录")
    else:
        records = [{"record_kind": kind, "submission_uuid": (payload.get("submission_uuid") if isinstance(payload, dict)
                                                             else None) or header["pkg_id"], "content": payload}]
    for record in records:
        _require(isinstance(record, dict), "记录格式不对")
        _require(record.get("record_kind") in RECORD_KINDS, f"记录种类 {record.get('record_kind')!r} 不认识")
        _require(isinstance(record.get("submission_uuid"), str)
                 and _RECORD_UUID_PATTERN.match(record["submission_uuid"]), "记录编号不合法")
        _require(isinstance(record.get("content"), dict), "记录内容格式不对")
    return records


def record_already_seen(connection, submission_uuid):
    """这条记录此前是否已经入账或已在拦截区（工单 #8 第 3 条强幂等）。返回说明文字，没见过返回 None。"""
    row = connection.execute("SELECT record_state FROM submissions WHERE submission_uuid=?", (submission_uuid,)).fetchone()
    if row:
        return f"该{'异常补充上报' if row['record_state'] == RECORD_STATE_SUPPLEMENT else '点检提交'}此前已入账，忽略"
    if connection.execute("SELECT 1 FROM shift_exceptions WHERE submission_uuid=?", (submission_uuid,)).fetchone():
        return "该免检申报此前已入账，忽略"
    held = connection.execute("SELECT state FROM held_records WHERE submission_uuid=?", (submission_uuid,)).fetchone()
    if held:
        return f"该记录此前已被拦截（{held_records.STATE_NAMES.get(held['state'], held['state'])}），忽略"
    return None


def import_record(connection, record, written, check_token=True):
    """导入一条记录（点检提交、补充上报或免检申报），返回 (说明文字, 是否乱序晚到)。不提交事务。"""
    if record["record_kind"] == KIND_SUBMISSION:
        return import_submission(connection, record["submission_uuid"], record["content"], written, check_token)
    if record["record_kind"] == KIND_SUPPLEMENT:
        return import_supplement(connection, record["submission_uuid"], record["content"], written, check_token)
    return import_exception(connection, record["submission_uuid"], record["content"], check_token), False


def import_package(connection, task):
    """导入任务：校验待处理区里的一个包，逐条导入记录，返回包级结果（imported / duplicate / held / rejected）。

    包本身（格式、完整性、加密、记录结构）不过的整包拒收，移到隔离区。包完好时逐条处理（工单 #8 第 3 条）：
      - 每条记录一个 SAVEPOINT：这条内容不合约定只回滚、拒收这一条；被作废令牌拦下的转进拦截区；
        已入账或已拦截过的记「重复」；其余入账。逐条结果写进 ferry_records；
      - 整包在一个事务里提交：提交后才把包移到归档区，提交前中断就整包重来，靠逐条去重不会重复入账；
      - 磁盘写不进、数据库一时被锁这类暂时性故障整包回滚、抛出异常让任务稍后重试，包留在待处理区。
    心跳包交给 main/ferry_link.py，处理完删除（不归档，免得每 5 分钟一个包堆满归档区）。
    导入过的包都留在归档区不删：工单 #7 备份恢复后靠重放归档包补回数据，逐条去重保证重放安全。
    """
    filename = task["payload"]["filename"]
    path = os.path.join(PATHS.import_staging_dir, filename)
    if not os.path.exists(path):
        return None  # 已处理并移走（任务重跑）
    passphrase = read_passphrase_from_env()
    written = []  # 本包写出的原图与拦截区文件；整包回滚时删除
    try:
        if os.path.getsize(path) > MAX_PACKAGE_BYTES:  # 先看大小再读，超大包不进内存
            raise PackageRejected(f"包大小超过上限 {MAX_PACKAGE_BYTES} 字节")
        with open(path, "rb") as handle:
            data = handle.read()
        header, payload = open_package(filename, data, passphrase, expected_kinds=INBOUND_KINDS)
        pkg_id, kind = header["pkg_id"], header["kind"]
        if kind == KIND_HEARTBEAT:
            ferry_link.record_heartbeat(connection, pkg_id, payload)
            connection.commit()
            os.remove(path)
            return None
        records = records_of_package(header, payload)
        already = connection.execute("SELECT 1 FROM ferry_imports WHERE pkg_id=? AND result IN (?,?)",
                                     (pkg_id, RESULT_IMPORTED, RESULT_HELD)).fetchone()
        if already:  # 同一个包被重复投递（重放、摆渡重试）：整包认出，不再逐条导入，逐条只记「重复」（恢复对账按条数）
            _record_import(connection, filename, pkg_id, kind, RESULT_DUPLICATE, "该包此前已处理，忽略")
            for record in records:
                _record_record(connection, pkg_id, filename, record, RESULT_DUPLICATE, "所在的包此前已处理，忽略")
            connection.commit()
            archive_imported_package(path, filename)
            return RESULT_DUPLICATE
        outcomes = _import_records(connection, pkg_id, filename, records, written)
        result, summary = _package_outcome(records, outcomes)
        _record_import(connection, filename, pkg_id, kind, result, summary)
        connection.commit()
        if result == RESULT_REJECTED:
            archive_package(path, PATHS.rejected_dir, filename)
        else:
            archive_imported_package(path, filename)
        return result
    except Exception as error:  # noqa: BLE001 —— 任何异常都只影响这一个包，不能卡住后面的包
        connection.rollback()
        for written_path in written:
            photo_store.discard_original(written_path)
        if isinstance(error, _TRANSIENT_ERRORS) and not isinstance(error, PackageRejected):
            raise
        if isinstance(error, PackageRejected):
            reason = error.reason
        else:
            reason = f"内容无法处理（{type(error).__name__}：{error}）"
        _record_import(connection, filename, None, None, RESULT_REJECTED, reason)
        connection.commit()
        print(f"[主系统] 拒收摆渡包 {filename}：{reason}", flush=True)
        archive_package(path, PATHS.rejected_dir, filename)
        return RESULT_REJECTED


def _import_records(connection, pkg_id, filename, records, written):
    """逐条导入（每条一个 SAVEPOINT）。返回与 records 对应的 [(结果, 说明)]。暂时性故障向上抛（整包重试）。"""
    if not connection.in_transaction:
        connection.execute("BEGIN")
    results = []
    for record in records:
        seen = record_already_seen(connection, record["submission_uuid"])
        if seen:
            _record_record(connection, pkg_id, filename, record, RESULT_DUPLICATE, seen)
            results.append((RESULT_DUPLICATE, seen))
            continue
        record_written = []
        connection.execute("SAVEPOINT ferry_record")
        try:
            detail, out_of_order = import_record(connection, record, record_written)
            connection.execute("RELEASE SAVEPOINT ferry_record")
            written.extend(record_written)
            _record_record(connection, pkg_id, filename, record, RESULT_IMPORTED, detail, out_of_order)
            results.append((RESULT_IMPORTED, detail))
        except HeldForRevokedToken as held:
            _undo_record(connection, record_written)
            detail = held_records.hold(connection, record, pkg_id, filename, held.device, held.reason, written)
            _record_record(connection, pkg_id, filename, record, RESULT_HELD, detail)
            results.append((RESULT_HELD, detail))
            print(f"[主系统] 拦截记录 {record['submission_uuid']}（包 {filename}）：{held.reason}", flush=True)
        except _TRANSIENT_ERRORS:
            _undo_record(connection, record_written)
            raise  # 暂时性故障：整包回滚、稍后重试
        except Exception as error:  # noqa: BLE001 —— 这一条内容有问题，只拒收这一条
            _undo_record(connection, record_written)
            if isinstance(error, PackageRejected):
                reason = error.reason
            elif isinstance(error, sqlite3.IntegrityError):
                reason = f"与已导入数据冲突：{error}"
            else:
                reason = f"内容无法处理（{type(error).__name__}：{error}）"
            _record_record(connection, pkg_id, filename, record, RESULT_REJECTED, reason)
            results.append((RESULT_REJECTED, reason))
            print(f"[主系统] 拒收记录 {record['submission_uuid']}（包 {filename}）：{reason}", flush=True)
    return results


def _undo_record(connection, record_written):
    connection.execute("ROLLBACK TO SAVEPOINT ferry_record")
    connection.execute("RELEASE SAVEPOINT ferry_record")
    for written_path in record_written:
        photo_store.discard_original(written_path)


def _package_outcome(records, outcomes):
    """包级结果与说明：全部同一结果就用它；混合时有入账的记 imported，否则按 held > duplicate > rejected。
    只有一条记录（旧单条包、或只封了一条的 batch 包）时说明就用这条的说明（拒收原因等），与工单 #8 之前的流水一致。"""
    results = [result for result, _ in outcomes]
    counts = {result: results.count(result) for result in
              (RESULT_IMPORTED, RESULT_DUPLICATE, RESULT_HELD, RESULT_REJECTED)}
    if len(records) == 1:
        return outcomes[0]
    for result in (RESULT_IMPORTED, RESULT_HELD, RESULT_DUPLICATE, RESULT_REJECTED):
        if counts[result]:
            break
    names = {RESULT_IMPORTED: "入账", RESULT_DUPLICATE: "重复", RESULT_HELD: "拦截", RESULT_REJECTED: "拒收"}
    summary = f"共 {len(records)} 条：" + "、".join(f"{names[key]} {value}" for key, value in counts.items() if value)
    return result, summary


def publish_config(connection, _task):
    """配置重发任务：主数据变化后把新的配置包发给采集端（任务种类保留，供需要异步重发的调用方使用）。"""
    from main.config_publish import publish_collector_config  # 避免循环导入
    publish_collector_config(connection)


def task_handlers(on_import_result=None):
    """主系统后台任务的处理函数表。on_import_result(结果) 给统计导入条数的调用方用。"""
    def import_and_report(connection, task):
        result = import_package(connection, task)
        if on_import_result and result:
            on_import_result(result)
    return {TASK_IMPORT_PACKAGE: import_and_report, TASK_PROCESS_PHOTO: process_photo,
            TASK_PUBLISH_CONFIG: publish_config, held_records.TASK_RELEASE_HELD: held_records.release_task}


def import_inbox():
    """收件后把队列里的任务（导入、配置重发、照片处理）全部处理完再返回，返回各结果条数。

    只给测试与命令行补跑用（相当于后台进程跑一轮）；网页请求线程不调用它（工单 #2：请求线程永不等重活）。
    """
    counts = {RESULT_IMPORTED: 0, RESULT_REJECTED: 0, RESULT_DUPLICATE: 0, RESULT_HELD: 0}

    def count(result):
        counts[result] += 1
    connection = connect()
    try:
        collect_inbox(connection)
        process_available(connection, task_handlers(count), log_prefix="[主系统]")
    finally:
        connection.close()
    return counts
