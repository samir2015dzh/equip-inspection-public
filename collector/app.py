# -*- coding: utf-8 -*-
"""采集端（外网）网页应用：操作者扫码填点检表。

在双端架构里的位置：
    【手机 ─扫码→ 采集端（外网，本目录）】─摆渡包→ 模拟摆渡（ferry/）─→ 主系统（内网，main/）
操作者没有账号（需求§3），凭设备二维码里的随机令牌进入本机填表页，只能填、只能看这台设备（需求「操作者入口单向」）。
工单 #6：已作废的旧标签扫码时明确提示「该标签已作废，请使用新标签」（设备已停用的提示已停用），不静默失败、
不跳到别的设备；提交与免检申报包带上扫码所用令牌，供主系统导入层拦截作废后仍从旧标签提交的数据。

提交链路（工单 #2：收妥确认 + 异步队列）：
  1. 页面脚本用带进度条的上传把表单和照片发来（没有脚本时退回普通表单提交，功能不变，只是没有进度条）；
  2. 本接口检查表单 → 照片完整收下并 fsync 落盘到暂存区 → 同一个事务里写本机提交记录、登记「打包」任务 → 返回；
     只有到这一步才算「收妥」，页面才显示提交成功。任何一步没成，页面原地提示、照片留在页面上可直接重试；
  3. 加密打包、放进摆渡 outbox 是后台进程（collector/worker.py）的事，请求线程不做。
  每次提交带一个页面生成的提交编号：响应在路上丢了、操作者点重试时，服务器认出「这份已经收过」，直接给收据，
  不会生成重复版本。

填表页上的规则：
  - 时刻一律按服务器时间（需求§2 第①层、§6），手机时间不参与；
  - 班次由操作者自选（工单 #4 第 4 条 Q7 补充，项目方 2026-12-11 定版）：表单顶部必选班次，系统按当前时间给默认
    （正处某班内默认该班；已进入下一班 1 小时提前护栏则默认下一班，并先弹窗二次确认）；可选范围只有当前班、
    上一班（班后 2 小时迟交护栏内）、下一班（班前 1 小时提前护栏内）；表单顶部与确认框显式展示完整归属标签，
    归属日期按所选班次的计划起始时间算（20 日 23:15 选下一班晚班 → 21 日晚班）；
  - 扫码打开表单时由服务端记下打开时刻与当时可选的班次（form_opens），提交时据此校验——在本班内开始填写的，
    班后迟交护栏内提交也算原班次（记逾期补填）；超过护栏的不再算原班次，内容原样保留、请按当前班次确认再交；
  - 同设备同班次以首次提交建记录；再提交先明确提醒「本班已由（姓名）于（时间）提交过」，勾选确认后按修改处理
    （生成新版本留痕，不生成并列记录）；改单沿用本班首次提交的铭牌照、不要求重拍（工单 #4 第 2 条①、第 9 条）；
  - 「正常↔异常」类改动必须填原因，可注明实际发现时间（需求§5）；把异常改回正常时可注明「误填」（第 6 条①）；
  - 退回机制已取消（工单 #4 第 2 条）：跨班后的更正由内网后台做，采集端不再有「重提」入口；
  - 所有自动校验（指纹、EXIF 等）都在内网事后做，这里不拦截（需求§2）；这里只拦「表没填完整」一类输入错误，
    并且出错时原样保留已填内容、在本页当场提示（规格说明 易用性要求）。

模板版本与判定口径（工单 #10）：
  - 提交包带上填表页所用的模板编号与版本号（随配置包下发），主系统据此固化这条记录所用的版本；
  - 数值项超出正常范围（按开闭区间口径，common/item_rules.py）时页面实时飘红并弹确认提示（写明标准范围、
    提醒核对小数点），只提醒不拦截，提交后自动判异常；文字项的文字只作备注，正常/异常由独立的二选一开关决定；
  - 管理员在模板核对页设为「必填」的数值/文字项，没填值不收（属「表没填完整」类输入错误，当场提示）。

防滥用与弱网（工单 #9）：
  - 第 1 条：每次打开、提交先过 collector/abuse_guard.py（单令牌每小时条数/照片数硬限额、上传大小上限、
    分级滑块验证），超限当场明确提示并留痕；
  - 第 2 条：本班首次提交下发修改凭证 edit_token（HttpOnly Cookie，只在提交的那部手机、那个浏览器里），
    只有带凭证的原终端能修改本班记录（含把异常改回正常，主系统强制进设备员复核列表）；没有凭证的终端
    看到的是「追加异常补充上报」：另起一条关联本班的补充记录，主系统直接开异常事件并通知设备员，不能覆盖原记录、
    不能把异常改成正常；
  - 第 3 条：填写内容与照片暂存在手机浏览器里（页面脚本，见 templates/draft_store.html），误关、刷新、杀进程后
    重扫同一个码自动恢复，服务器确认收妥才清；
  - 第 4 条：网页内直拍开关（COLLECTOR_IN_PAGE_CAMERA，默认关），代价见 templates/in_page_camera.html。

易用性补强（工单 #12，采集页人因工程；页面细节见各模板文件头）：
  - 第 1 条：主系统下发的未关闭异常项在填表页高亮（「上一班报异常：…，已持续 X 小时」），本班首次填写时该项预选「异常」；
    改选「正常」须二次确认（页面弹窗 + 勾选「确认已修好」，服务端同样把关），防接班人不知情顺手关掉未修好的异常事件；
  - 第 2 条：点检项按部位分组，每组「本组全部正常」；正常/异常不再默认选好，每项都要有结论（数值项填了值按范围自动判）——
    数值项、关键安全项（模板逐项标记）与有未关闭异常的项不在一键范围内，须逐项填/确认；
  - 第 6 条：异常项故障照 1–3 张（fault_<项>、fault_<项>_2、fault_<项>_3），第 1 张照旧放 fault_photo，
    第 2、3 张放 fault_photos_extra；故障备注上方的快捷标签可用 COLLECTOR_FAULT_TAGS 配置；
  - 第 8 条：设备没绑模板时只给明确提示、不出空表；闲置/封存/停运设备扫码先看状态与起止期，不给常规填表，
    只给「临时试车点检」入口（?trial=1），提交包带 trial_run，主系统标黄并通知设备员确认是否恢复在用。

启动：开发时在仓库根目录执行 python -m collector.app（Flask 自带服务器，只供开发）；
docker-compose 里用多进程 WSGI 服务器 gunicorn 加载 collector.app:create_app()（见 docker-compose.yml）。
后台进程另起：python -m collector.worker。环境变量见 README「配置项」。
"""
import hashlib
import json
import os
import re
import secrets
import sqlite3
from datetime import date, datetime, timedelta

from flask import Flask, abort, jsonify, make_response, redirect, render_template, request, url_for
from werkzeug.middleware.proxy_fix import ProxyFix

from collector import abuse_guard, local_store
from collector.abuse_guard import GuardRefusal
from common.business_calendar import (FACTORY_TIMEZONE, LATE_SUBMISSION_GRACE, TIMING_NAMES, ShiftChoice,
                                      classify_timing, factory_now, parse_shift_choice_value, selectable_shifts,
                                      shift_label, shift_name, shift_of, shift_times)
from common.excel_import import DEVICE_STATUS_IN_USE
from common.item_rules import FILL_KIND_NUMERIC, FILL_KIND_TEXT, has_range, judge_status, range_text, value_out_of_range
from common.ferry_package import new_submission_uuid, qr_token_digest
from common.photo_evidence import detect_image_format
from common.task_queue import PRIORITY_NORMAL, STATE_NAMES, enqueue, queue_stats, retry_failed

# 单张照片上限与整个表单上限（工单 #9 第 1 条起可用环境变量配置，默认 15 MB / 60 MB，定义见 collector/abuse_guard.py）
MAX_PHOTO_BYTES = abuse_guard.MAX_PHOTO_BYTES
MAX_FORM_BYTES = abuse_guard.MAX_FORM_BYTES
# 后台进程处理的任务种类（定义在 collector/local_store.py，切分封包在 collector/worker.py）
TASK_PACKAGE_SUBMISSION = local_store.TASK_PACKAGE_SUBMISSION
TASK_PACKAGE_EXCEPTION = local_store.TASK_PACKAGE_EXCEPTION
TASK_PACKAGE_SUPPLEMENT = local_store.TASK_PACKAGE_SUPPLEMENT
# 采集端前面有几层反向代理（工单 #9 第 1 条：按 IP 计数要拿到手机的真实出口 IP）。默认 0 = 采集端直接对外
# （docker-compose 现状）；前面加了 nginx 等代理时设成代理层数，才会信任 X-Forwarded-For 的最后这么多跳。
# 没有代理时千万不要设：任何人都能在请求头里伪造 IP，绕开按 IP 的计数。
TRUSTED_PROXY_HOPS = int(os.environ.get("COLLECTOR_TRUSTED_PROXY_HOPS", "0"))
# 网页内直拍开关（工单 #9 第 4 条预留）：默认关；开不开由安全部门后续定。代价：照片没有 EXIF，证据等级最高到「中」
IN_PAGE_CAMERA = os.environ.get("COLLECTOR_IN_PAGE_CAMERA", "0") == "1"
# 修改凭证（工单 #9 第 2 条）：Cookie 名前缀与有效期——本班迟交护栏结束后本班已不能再改，凭证再留 1 小时即过期
EDIT_COOKIE_PREFIX = "edit_"
EDIT_COOKIE_EXTRA = timedelta(hours=1)
EDIT_TOKEN_BYTES = 24   # 修改凭证随机字节数（32 个字符，猜不中；库里只存摘要）
# 页面脚本上传时带这个请求头（值 async）：接口回 JSON，由页面原地显示结果；不带则按普通表单提交处理
SUBMIT_MODE_HEADER = "X-Submit-Mode"
# 页面生成的提交编号格式：只收字母数字与连字符，8–64 位（浏览器 crypto.randomUUID 生成的就是这种）
_SUBMIT_ID_PATTERN = re.compile(r"^[A-Za-z0-9-]{8,64}$")
# 运维查看采集端队列用的口令（环境变量）。不设则队列页不开放（返回 404）——采集端在外网，不能让任何人都看到。
OPS_KEY_ENV = "COLLECTOR_OPS_KEY"
# 免检申报原因（需求§8②）
EXCEPTION_REASONS = ("本班未开机", "停机维修", "操作者请假无人替", "其他")

STATUS_NORMAL, STATUS_ABNORMAL = "normal", "abnormal"
# 每个异常项最多几张故障照（工单 #12 第 6 条：1–3 张）。上传项名：第 1 张 fault_<项>，第 2、3 张 fault_<项>_2 / _3
FAULT_PHOTO_SLOTS = 3
# 故障备注上方的快捷标签（工单 #12 第 6 条，可配置）：逗号分隔，点一下填进备注。默认是现场最常见的几类
DEFAULT_FAULT_TAGS = "漏油,异响,松动,超温,缺件"
FAULT_TAGS = [tag.strip() for tag in os.environ.get("COLLECTOR_FAULT_TAGS", DEFAULT_FAULT_TAGS).split(",") if tag.strip()]
# 免检状态（需求§8①：闲置/封存/停运期间自动免检）：扫码不给常规填表，只给「临时试车点检」入口（工单 #12 第 8 条）
EXEMPT_DEVICE_STATUSES = ("闲置", "封存", "停运")
# 「临时试车点检」的开关参数名：打开页面用 ?trial=1，表单里用同名隐藏字段带回
TRIAL_PARAM = "trial"


class FormProblem(Exception):
    """填表内容有问题：带着提示文字回到填表页，已填内容原样保留。"""


class OversizePhoto(FormProblem):
    """单张照片超过大小上限（工单 #9 第 1 条：当场提示并留痕）。"""


def client_ip():
    """发请求的手机的出口 IP（工单 #9 按 IP 计数用）。前面有代理时由 ProxyFix 按 COLLECTOR_TRUSTED_PROXY_HOPS 还原。"""
    return request.remote_addr or ""


def edit_cookie_name(biz_date, shift_key):
    return f"{EDIT_COOKIE_PREFIX}{biz_date}_{shift_key}"


def edit_token_digest(value):
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def holds_edit_token(row):
    """这次请求的浏览器是否持有本班的修改凭证（工单 #9 第 2 条）。

    row：本班任一版本的本机记录。凭证摘要为空的是升级前的旧记录，不要求凭证（照旧谁都能改，避免升级当班把人锁在外面）。
    """
    if row is None or not row["edit_token_hash"]:
        return True
    given = request.cookies.get(edit_cookie_name(row["biz_date"], row["shift_key"]), "")
    return bool(given) and secrets.compare_digest(edit_token_digest(given), row["edit_token_hash"])


def set_edit_cookie(response, token, biz_date, shift_key, value):
    """把修改凭证放进手机浏览器：HttpOnly（页面脚本读不到）、只随这台设备的填表地址发送、本班迟交护栏后 1 小时过期。"""
    biz_date = date.fromisoformat(str(biz_date))
    expires = shift_times(biz_date, shift_key).late_guard_ends_at + EDIT_COOKIE_EXTRA
    response.set_cookie(edit_cookie_name(biz_date, shift_key), value, expires=expires, path=f"/f/{token}",
                        httponly=True, samesite="Lax", secure=request.is_secure)
    return response


def photo_count(payload):
    """一次提交 / 补充上报带的照片张数（铭牌照 + 故障照），每小时传图上限按它累计（工单 #9 第 1 条）。"""
    plate = 1 if payload.get("plate_photo") else 0
    return plate + sum((1 if result.get("fault_photo") else 0) + len(result.get("fault_photos_extra") or [])
                       for result in payload["results"])


def wants_json():
    return request.headers.get(SUBMIT_MODE_HEADER) == "async"


# 已作废标签的应答状态码：410 Gone（「这个地址曾经有效、现已作废」），与「从来没有这个码」的 404 区分开
REVOKED_LABEL_STATUS = 410


def revoked_label_response(revoked):
    """旧标签扫码的明确提示（工单 #6 第 1 条）：不许静默失败、不许跳到别的设备。

    作废重发的旧标签提示「该标签已作废，请使用新标签」；随设备停用（报废）作废的提示设备已停用。
    回显设备编号与名称（标签上本就印着），让操作者知道是哪台设备的旧标签、去找新标签。
    页面脚本上传（JSON 模式）时回 final=True：表单还在等主系统新配置期间打开的，提交时同样明确告知、不再重试。
    """
    device_text = f"{revoked['device_code']} {revoked['device_name']}".strip()
    revoked_day = (revoked["revoked_at"] or "")[:10]
    if revoked["kind"] == "retired":
        title = "该设备已停用"
        message = (f"设备 {device_text} 已于 {revoked_day} 停用（报废），不需要再点检，这次填写的内容没有提交。"
                   f"如设备实际仍在使用，请联系本事业部设备员。")
    else:
        title = "该标签已作废，请使用新标签"
        message = (f"这张二维码标签（设备 {device_text}）已于 {revoked_day} 作废，扫它填写的内容不会被记录。"
                   f"请扫设备上新贴的标签；设备上还没有新标签的，请联系本事业部设备员补打。")
    if wants_json():
        return make_response(jsonify(ok=False, final=True, problem=f"{title}。{message}"), REVOKED_LABEL_STATUS)
    return make_response(render_template("message.html", title=title, message=message), REVOKED_LABEL_STATUS)


def find_device_or_404(connection, token):
    """按二维码令牌找设备。找不到时：是已作废令牌的给明确提示（410），否则「二维码无效」（404）。"""
    device = connection.execute("SELECT * FROM devices WHERE qr_token=?", (token,)).fetchone()
    if device is None:
        revoked = connection.execute("SELECT * FROM revoked_tokens WHERE token_hash=?",
                                     (qr_token_digest(token),)).fetchone()
        if revoked is not None:
            abort(revoked_label_response(revoked))
        # 工单 #9 第 1 条：扫到不存在的码记一笔（同一 IP 大量扫不存在的码 = 遍历猜令牌，之后要先过滑块）。
        # 作废的旧标签上面已回 410、有明确提示，不算在内
        abuse_guard.record_hit(connection, client_ip(), token, abuse_guard.HIT_UNKNOWN, factory_now())
        connection.commit()
        abort(404)
    return device


# 本机记录属于哪台设备（工单 #11 第 5 条）：编号可被报废后的新设备复用，本机库按「编号 + device_id」认。
# device_id 为空的是升级前收下的记录（那时编号还不会复用），照旧按编号归属；主系统老版本的配置包没有 device_id，
# 设备的 device_id 也为空，「IS ?」两边都是空同样成立。
OWN_DEVICE_SQL = "device_code=? AND (device_id IS NULL OR device_id IS ?)"


def own_device_args(device):
    return device["code"], device["device_id"]


def device_identity(device):
    """回带给主系统的设备标识：编号 + device_id（主系统老版本的配置包没有 device_id 时只带编号）。"""
    identity = {"device_code": device["code"]}
    if device["device_id"] is not None:
        identity["device_id"] = device["device_id"]
    return identity


def latest_submission(connection, device, biz_date, shift_key):
    return connection.execute(
        f"SELECT * FROM submissions WHERE {OWN_DEVICE_SQL} AND biz_date=? AND shift_key=? ORDER BY version DESC LIMIT 1",
        own_device_args(device) + (str(biz_date), shift_key)).fetchone()


def first_submission(connection, device, biz_date, shift_key):
    """本班首次提交（「本班已由谁于何时提交过」的提醒用）。"""
    return connection.execute(
        f"SELECT * FROM submissions WHERE {OWN_DEVICE_SQL} AND biz_date=? AND shift_key=? "
        f"ORDER BY version, received_at LIMIT 1", own_device_args(device) + (str(biz_date), shift_key)).fetchone()


def record_form_open(connection, device, now, choices):
    """服务端记下这次打开表单的时刻与当时可选的班次（工单 #4 第 4 条 Q7 锚点），返回打开编号。"""
    open_id = secrets.token_urlsafe(16)
    connection.execute("INSERT INTO form_opens(open_id, device_code, device_id, opened_at, choices) VALUES (?,?,?,?,?)",
                       (open_id, device["code"], device["device_id"], now.isoformat(),
                        json.dumps([choice.value for choice in choices])))
    connection.commit()
    return open_id


def device_state(device, now):
    """本机当前状态（工单 #8 第 1 条白名单③④⑤，来自主系统配置包）：设备状态、未关闭异常项与持续时长、
    最近 1–2 个班次主系统收到的情况与待更正提示。持续时长按此刻现算，不依赖配置包生成时刻。

    配置包里没有这些字段（老版本主系统）时各项为空，页面不显示。
    """
    open_items = []
    for entry in json.loads(device["open_abnormal_json"] or "[]"):
        opened_at = datetime.fromisoformat(entry["opened_at"])
        hours = max((now - opened_at).total_seconds(), 0) / 3600
        # item_id：工单 #12 第 1 条起随配置包下发（老包没有，按点检项名对位）
        open_items.append({"item_id": entry.get("item_id"), "item_name": entry["item_name"], "opened_at": opened_at,
                           "duration_text": f"{hours:.0f} 小时" if hours < 48 else f"{hours / 24:.1f} 天"})
    recent = []
    for entry in json.loads(device["recent_shifts_json"] or "[]"):
        recent.append({"label": shift_label(date.fromisoformat(entry["biz_date"]), entry["shift_key"]),
                       "received_text": entry["received_text"], "hint": entry.get("hint", "")})
    status = device["status"] or ""
    status = status if status and status != DEVICE_STATUS_IN_USE else ""
    return {"status": status, "status_since": device["status_since"] or "",
            "status_until": device["status_until"] or "",          # 工单 #12 第 8 条：止期，为空=长期
            "exempt": status in EXEMPT_DEVICE_STATUSES,            # 免检状态：不给常规填表，只给临时试车点检
            "open_items": open_items, "recent_shifts": recent}


def open_abnormal_by_item(items, state):
    """把未关闭异常项对到本模板的点检项上（工单 #12 第 1 条）：{点检项编号: 未关闭异常}。先按编号对，
    老配置包没有编号的按点检项名对。对不上的（模板已改）不高亮，仍在页面顶部的「未关闭的异常项」里列出。"""
    by_id = {entry["item_id"]: entry for entry in state["open_items"] if entry.get("item_id") is not None}
    by_name = {entry["item_name"]: entry for entry in state["open_items"]}
    matched = {}
    for item in items:
        entry = by_id.get(item["id"]) or by_name.get(item["name"])
        if entry is not None:
            matched[item["id"]] = entry
    return matched


def group_items(items):
    """点检项按设备部位分组（工单 #12 第 2 条）：组的先后按该部位第一次出现的序号，组内按序号；
    没写部位的归「其他」。返回 [{"part": 部位, "members": [点检项…]}]（键不叫 items：模板里 group.items 会取到 dict 的方法）。"""
    groups = {}
    for item in items:
        groups.setdefault((item["part"] or "").strip() or "其他", []).append(item)
    return [{"part": part, "members": members} for part, members in groups.items()]


def trial_requested():
    """这次是不是「临时试车点检」（工单 #12 第 8 条）：打开页面带 ?trial=1，提交时表单里带同名隐藏字段。"""
    return request.values.get(TRIAL_PARAM) == "1"


def template_items(connection, device):
    return connection.execute("SELECT * FROM template_items WHERE template_id=? ORDER BY seq",
                              (device["template_id"],)).fetchall()


def template_stamp(connection, device):
    """提交包里的模板编号与版本号（工单 #10 第 2 条：主系统据此固化记录所用的版本；老配置包没有版本号时为空）。"""
    row = connection.execute("SELECT version FROM templates WHERE id=?", (device["template_id"],)).fetchone()
    return {"template_id": device["template_id"], "template_version": row["version"] if row else None}


def read_photo(field_names, label):
    """读取一个照片上传项（可能有「拍照」「选原图文件」两个入口，取有文件的那个）。

    返回 {"data": 原图字节, "ext": 扩展名} 或 None。原图原样保留、不压缩（工单 #2：原图只读归档，压缩只压副本）。
    """
    for field_name in field_names:
        upload = request.files.get(field_name)
        if upload and upload.filename:
            data = upload.read(MAX_PHOTO_BYTES + 1)
            if len(data) > MAX_PHOTO_BYTES:
                raise OversizePhoto(f"{label}超过单张 {MAX_PHOTO_BYTES // 1024 // 1024} MB 的上限，这次内容没有提交，"
                                    f"请换一张（或在手机相机设置里调低照片分辨率）后再提交")
            image_format = detect_image_format(data)
            if image_format is None:
                raise FormProblem(f"{label}不是能识别的图片（支持 JPG/PNG/WEBP/HEIC 等常见手机照片格式）")
            return {"data": data, "ext": image_format[0]}
    return None


def fault_slot_names(item_id):
    """一个点检项的故障照上传项名（工单 #12 第 6 条：最多 FAULT_PHOTO_SLOTS 张）。"""
    return [f"fault_{item_id}"] + [f"fault_{item_id}_{slot}" for slot in range(2, FAULT_PHOTO_SLOTS + 1)]


def read_fault_photos(item_id, item_name):
    """读一个点检项的 1–3 张故障照（工单 #12 第 6 条），按上传项顺序、跳过空位。返回照片列表（可能为空）。"""
    photos = []
    for slot, field_name in enumerate(fault_slot_names(item_id), start=1):
        label = f"「{item_name}」的故障照片" + (f"（第 {slot} 张）" if slot > 1 else "")
        photo = read_photo((field_name,), label)
        if photo is not None:
            photos.append(photo)
    return photos


def split_photos_for_spool(payload):
    """把提交内容里的照片字节拿出来准备写暂存区，内容里只留暂存文件名。返回 (照片文件 dict, 不含照片字节的内容)。

    暂存文件名由服务器定（plate.jpg、fault_<点检项编号>.jpg，第 2、3 张故障照 fault_<点检项编号>_2.jpg 等），
    不用上传时的文件名，杜绝路径穿越。
    """
    files = {}
    content = dict(payload)
    if payload["plate_photo"]:
        name = f"plate.{payload['plate_photo']['ext']}"
        files[name] = payload["plate_photo"]["data"]
        content["plate_photo"] = {"spool_file": name, "ext": payload["plate_photo"]["ext"]}
    results = []
    for result in payload["results"]:
        result = dict(result)
        if result["fault_photo"]:
            name = f"fault_{result['item_id']}.{result['fault_photo']['ext']}"
            files[name] = result["fault_photo"]["data"]
            result["fault_photo"] = {"spool_file": name, "ext": result["fault_photo"]["ext"]}
        extras = []
        for slot, photo in enumerate(result.get("fault_photos_extra") or [], start=2):
            name = f"fault_{result['item_id']}_{slot}.{photo['ext']}"
            files[name] = photo["data"]
            extras.append({"spool_file": name, "ext": photo["ext"]})
        result["fault_photos_extra"] = extras
        results.append(result)
    content["results"] = results
    return files, content


def create_app():
    """建网页应用。不启动任何后台线程：多进程 WSGI 下每个进程都起线程会重复干活，后台工作统一交给 collector/worker.py。"""
    local_store.initialize()
    app = Flask(__name__)
    app.config.update(MAX_CONTENT_LENGTH=MAX_FORM_BYTES)
    if TRUSTED_PROXY_HOPS > 0:
        app.wsgi_app = ProxyFix(app.wsgi_app, x_for=TRUSTED_PROXY_HOPS)

    def connection():
        return local_store.connect()

    @app.context_processor
    def page_switches():
        return {"in_page_camera": IN_PAGE_CAMERA, "fault_tags": FAULT_TAGS, "fault_slot_names": fault_slot_names}

    @app.errorhandler(404)
    def not_found(_error):
        return render_template("message.html", title="二维码无效",
                               message="找不到这台设备：二维码可能已作废重发，请联系设备员。"), 404

    @app.errorhandler(413)
    def too_large(_error):
        message = f"上传内容合计超过 {MAX_FORM_BYTES // 1024 // 1024} MB，没有提交成功。请减少故障照片数量后重试。"
        # 工单 #9 第 1 条：超出单次提交上限留痕
        con = connection()
        try:
            token = (request.view_args or {}).get("token")
            abuse_guard.log_event(con, client_ip(), token, "", abuse_guard.EVENT_OVERSIZE,
                                  f"单次提交超过 {MAX_FORM_BYTES // 1024 // 1024} MB", factory_now())
            con.commit()
        finally:
            con.close()
        if wants_json():
            return jsonify(ok=False, problem=message), 413
        return render_template("message.html", title="照片太大", message=message), 413

    @app.route("/")
    def index():
        return render_template("message.html", title="设备点检采集端",
                               message="请扫描设备上的二维码进入点检表。")

    @app.route("/healthz")
    def healthz():
        con = connection()
        devices = con.execute("SELECT COUNT(*) AS n FROM devices").fetchone()["n"]
        con.close()
        return {"ok": True, "devices": devices}

    # ------------------------------------------------------------ 防滥用（工单 #9 第 1 条）

    def slider_gate(con, token, for_submit, device_code=""):
        """这次访问要不要先过滑块。浏览器带着有效的通过凭证就不用；否则按 abuse_guard 的分级规则判断，
        要过的话留痕并返回触发原因，不用过返回 None。"""
        now = factory_now()
        if abuse_guard.has_valid_pass(con, client_ip(), request.cookies.get(abuse_guard.PASS_COOKIE), now):
            return None
        reason = abuse_guard.slider_reason(con, client_ip(), token, now, for_submit)
        if reason:
            abuse_guard.log_event(con, client_ip(), token, device_code, abuse_guard.EVENT_SLIDER_REQUIRED, reason, now)
            con.commit()
        return reason

    def answer_slider_required(continue_url):
        """要先过滑块：页面脚本上传时回 JSON（页面弹出滑块，通过后自动重发这次提交，照片和内容都不用重填）；
        打开页面时给一个只有滑块的页面，通过后回到原地址。"""
        message = "这台手机（或同一网络出口）短时间内操作比较频繁，请先拖动滑块完成验证，通过后会自动继续。"
        if wants_json():
            return jsonify(ok=False, slider=True, problem=message), 429
        return render_template("slider_page.html", message=message, continue_url=continue_url), 429

    def guard_before_accept(con, token, device, photos, on_problem):
        """收下一条记录前的防滥用检查：先硬限额（超了就不收，提示几点以后可再交），再看要不要过滑块。

        on_problem(提示文字, 状态码)：按各页面自己的方式原地提示（填过的内容保留）。都通过返回 None。
        """
        now = factory_now()
        try:
            abuse_guard.check_hourly_limits(con, token, photos, now)
        except GuardRefusal as refusal:
            abuse_guard.log_event(con, client_ip(), token, device["code"], refusal.event_kind, refusal.message, now)
            con.commit()
            return on_problem(refusal.message, 429)
        if slider_gate(con, token, True, device["code"]):
            return answer_slider_required(f"/f/{token}")
        return None

    def note_form_problem(con, token, device, problem):
        """照片超出单张上限留痕（工单 #9 第 1 条）；其他填写问题是操作者的输入错误，不留痕。"""
        if isinstance(problem, OversizePhoto):
            abuse_guard.log_event(con, client_ip(), token, device["code"], abuse_guard.EVENT_OVERSIZE, str(problem),
                                  factory_now())
            con.commit()

    def record_open(con, token):
        """登记一次打开填表页（工单 #9 第 1 条：同 IP 同设备反复打开、同 IP 遍历大量设备的计数）。"""
        abuse_guard.record_hit(con, client_ip(), token, abuse_guard.HIT_OPEN, factory_now())
        con.commit()

    @app.route("/guard/slider/challenge", methods=["POST"])
    def slider_challenge():
        """出一道滑块题（页面打开滑块时现取）。同一 IP 申请太多题回 429 并留痕。"""
        con = connection()
        try:
            now = factory_now()
            challenge = abuse_guard.issue_challenge(con, client_ip(), now)
            if challenge is None:
                abuse_guard.log_event(con, client_ip(), None, "", abuse_guard.EVENT_CHALLENGE_FLOOD,
                                      "同一 IP 短时间内申请滑块题目过多", now)
                con.commit()
                return jsonify(ok=False, problem="验证太频繁，请过几分钟再试"), 429
            return jsonify(ok=True, **challenge)
        finally:
            con.close()

    @app.route("/guard/slider/verify", methods=["POST"])
    def slider_verify():
        """核对作答。通过后把通过凭证放进 Cookie（HttpOnly），之后一段时间内本浏览器不再出题。"""
        con = connection()
        try:
            now = factory_now()
            passed, message, pass_value, renew = abuse_guard.verify_challenge(
                con, client_ip(), request.form.get("challenge_id"), request.form.get("position"),
                abuse_guard.parse_trail(request.form.get("trail")), now)
            abuse_guard.log_event(con, client_ip(), None, "",
                                  abuse_guard.EVENT_SLIDER_PASSED if passed else abuse_guard.EVENT_SLIDER_FAILED,
                                  message, now)
            con.commit()
            response = jsonify(ok=passed, problem="" if passed else message, renew=renew)
            if passed:
                response.set_cookie(abuse_guard.PASS_COOKIE, pass_value,
                                    max_age=int(abuse_guard.SLIDER_PASS_DURATION.total_seconds()),
                                    httponly=True, samesite="Lax", secure=request.is_secure)
            return response
        finally:
            con.close()

    # ------------------------------------------------------------ 填表页

    def render_fill(con, device, chosen, values=None, problem="", confirm_next=None):
        """渲染填表页。chosen：所选班次（ShiftChoice）。values 为 None 时用本班上一版内容预填（修改场景）；
        出错回填时用提交上来的内容。confirm_next 不为空时只显示「下一班还没到点」二次确认框，不显示表单。

        每次渲染都新记一条表单打开记录（服务端时刻），提交时据此校验所选班次（工单 #4 第 4 条）。
        工单 #12：正常/异常不再默认选好（本班首次填写时有未关闭异常的项预选「异常」，第 1 条）；点检项按部位分组（第 2 条）；
        临时试车点检（第 8 条）在班次切换等链接上保留 ?trial=1。
        """
        now = factory_now()
        choices, default = selectable_shifts(now)
        trial = trial_requested()
        trial_query = f"&{TRIAL_PARAM}=1" if trial else ""
        if confirm_next is not None:
            current = next(choice for choice in choices if choice.relation == "current")
            return render_template("fill.html", device=device, confirm_next=confirm_next, current=current,
                                   choices=choices, shift_label=shift_label, trial_query=trial_query)
        previous = latest_submission(con, device, chosen.biz_date, chosen.shift_key)
        if not holds_edit_token(previous):
            # 工单 #9 第 2 条：本班已由别的手机提交，这台没有修改凭证——不给改单表，给「追加异常补充上报」
            return render_supplement(con, device, chosen, problem=problem)
        first = first_submission(con, device, chosen.biz_date, chosen.shift_key)
        previous_results = local_store.load_results(previous)
        items = template_items(con, device)
        state = device_state(device, now)
        open_by_item = open_abnormal_by_item(items, state)
        if values is None:
            values = {"signer": previous["signer"] if previous else "", "edit_reason": "", "discovered_at": ""}
            for item in items:
                result = previous_results.get(item["id"])
                if result is not None:
                    status = result.get("status", STATUS_NORMAL)       # 改单：预填上一版的结论
                elif previous is None and item["id"] in open_by_item:
                    status = STATUS_ABNORMAL   # 第 1 条：未关闭的异常预选「异常」，改选「正常」须二次确认
                else:
                    status = ""                # 第 2 条：不默认「正常」，逐项点选或用「本组全部正常」
                result = result or {}
                values[item["id"]] = {"status": status, "value": result.get("value", ""),
                                      "note": result.get("note", ""), "misfiled": False, "confirm_recovered": False}
        times = shift_times(chosen.biz_date, chosen.shift_key)
        open_id = record_form_open(con, device, now, choices)
        return render_template(
            "fill.html", device=device, items=items, values=values, problem=problem, previous=previous, first=first,
            draft=draft_config("fill", device, chosen, choices, fresh=fresh_page(problem)),
            previous_results=previous_results, chosen=chosen, choices=choices, default=default, open_id=open_id,
            biz_date=chosen.biz_date, shift_key=chosen.shift_key, shift_label=shift_label, times=times, now=now,
            timing_preview=TIMING_NAMES[classify_timing(chosen.biz_date, chosen.shift_key, now)],
            fill_kind_numeric=FILL_KIND_NUMERIC, range_text=range_text, shift_name=shift_name, confirm_next=None,
            state=state,
            first_received_at=datetime.fromisoformat(first["received_at"]) if first else None,
            groups=group_items(items), open_by_item=open_by_item, trial=trial and state["exempt"],
            trial_query=trial_query, trial_param=TRIAL_PARAM, show_first_guide=True)

    def fresh_page(problem):
        """是不是「刚扫码打开」的页面（只有这种页面才自动恢复本机草稿；出错回填的页面内容就是刚交上来的）。"""
        return request.method == "GET" and not problem

    def draft_config(mode, device, chosen, choices, fresh):
        """页面脚本暂存草稿用的参数（工单 #9 第 3 条）：草稿键 = 模式 + 设备令牌 + 班次，到本班迟交护栏结束失效；
        others 是同一台设备其他可选班次的草稿键，页面据此提示「另一个班次还有没交的草稿」。"""
        def key_of(choice):
            return f"draft:{mode}:{device['qr_token']}:{choice.value}"
        expires = shift_times(chosen.biz_date, chosen.shift_key).late_guard_ends_at
        return {"key": key_of(chosen), "expires": int(expires.timestamp() * 1000), "fresh": fresh,
                "others": [{"key": key_of(choice), "label": shift_label(choice.biz_date, choice.shift_key),
                            "url": f"/f/{device['qr_token']}?shift={choice.value}"
                                   + (f"&{TRIAL_PARAM}=1" if trial_requested() else "")}
                           for choice in choices if choice.value != chosen.value]}

    def choice_from(value, choices):
        parsed = parse_shift_choice_value(value)
        if parsed is None:
            return None
        return next((choice for choice in choices if (choice.biz_date, choice.shift_key) == parsed), None)

    @app.route("/f/<token>")
    def fill(token):
        """打开填表页。?shift=日期.班次 为操作者主动选的班次（不弹窗）；不带时用系统默认，
        默认落到下一班时先弹二次确认（工单 #4 第 4 条 Q7 补充⑤）。"""
        con = connection()
        try:
            # 工单 #9 第 1 条：先过防滥用分级（在查设备之前：遍历猜令牌的脚本先撞上滑块，而不是先分辨出码的真假）
            if slider_gate(con, token, for_submit=False):
                return answer_slider_required(request.full_path)
            device = find_device_or_404(con, token)
            record_open(con, token)
            # 工单 #12 第 8 条：设备兜底态——没绑模板的不出空表；闲置/封存/停运的先看状态，只给临时试车点检入口
            fallback = device_fallback_page(con, device)
            if fallback is not None:
                return fallback
            choices, default = selectable_shifts(factory_now())
            requested = request.args.get("shift")
            if requested:
                chosen = choice_from(requested, choices)
                if chosen is None:
                    return render_fill(con, device, default if default.relation != "next" else
                                       next(c for c in choices if c.relation == "current"),
                                       problem="所选班次已不在可选范围（只能选当前班、迟交护栏内的上一班、提前护栏内的下一班），"
                                               "已切回当前班次，请重新确认")
                return render_fill(con, device, chosen)
            if default.relation == "next":
                return render_fill(con, device, default, confirm_next=default)
            return render_fill(con, device, default)
        finally:
            con.close()

    def device_fallback_page(con, device):
        """设备兜底态（工单 #12 第 8 条）。需要兜底时返回应答页面，否则返回 None（照常进填表页）。

        - 设备未绑模板（或模板里没有点检项）：明确提示「尚未配置点检模板，请联系事业部设备员」，不出空表；
        - 闲置/封存/停运（需求§8①，期间免检）：展示当前状态与起止期，不给常规填表；提供「临时试车点检」入口
          （?trial=1），试车提交后主系统标黄并通知设备员确认是否恢复在用。
        """
        if not template_items(con, device):
            return render_template("device_fallback.html", device=device, kind="no_template")
        state = device_state(device, factory_now())
        if state["exempt"] and not trial_requested():
            return render_template("device_fallback.html", device=device, kind="exempt", state=state,
                                   trial_param=TRIAL_PARAM)
        return None

    def collect_values(items):
        values = {"signer": request.form.get("signer", "").strip()[:50],
                  "edit_reason": request.form.get("edit_reason", "").strip()[:300],
                  "discovered_at": request.form.get("discovered_at", "").strip()}
        for item in items:
            chosen_status = request.form.get(f"status_{item['id']}")
            values[item["id"]] = {
                # 工单 #12 第 2 条：没点选就是空（不再默认正常），由 build_submission_payload 当场提示哪几项没选
                "status": chosen_status if chosen_status in (STATUS_NORMAL, STATUS_ABNORMAL) else "",
                # 第 1 条：有未关闭异常的项改选「正常」时勾的「确认已修好」
                "confirm_recovered": request.form.get(f"confirm_recovered_{item['id']}") == "1",
                "value": request.form.get(f"value_{item['id']}", "").strip()[:50],
                "note": request.form.get(f"note_{item['id']}", "").strip()[:300],
                "misfiled": request.form.get(f"misfiled_{item['id']}") == "1"}
        return values

    def answer_problem(con, device, chosen, values, problem, status=200, render=None):
        """表单有问题：JSON 模式只回提示（页面上的照片与填写内容原地保留）；普通表单模式重新渲染页面。

        JSON 模式下若班次换了（迟交护栏已过、改按当前班次），同时回新的班次与表单打开编号，页面据此更新隐藏字段。
        status：超出每小时限额回 429（工单 #9），其余 200。render：重新渲染用的函数，默认填表页（补充上报页传自己的）。
        """
        if wants_json():
            open_id = record_form_open(con, device, factory_now(), selectable_shifts(factory_now())[0])
            return jsonify(ok=False, problem=problem, biz_date=str(chosen.biz_date), shift_key=chosen.shift_key,
                           shift_label=shift_label(chosen.biz_date, chosen.shift_key), open_id=open_id), status
        return (render or render_fill)(con, device, chosen, values, problem), status

    def answer_received(token, submission_uuid, edit_cookie=None, endpoint="receipt", trial=False):
        """已收妥：给收据。edit_cookie=(归属日期, 班次, 凭证明文) 时顺带把本班修改凭证放进 Cookie（工单 #9 第 2 条）。
        trial：临时试车点检（工单 #12 第 8 条），收据页据此说明「已通知设备员确认是否恢复在用」。"""
        receipt_url = url_for(endpoint, token=token, submission_uuid=submission_uuid, **({TRIAL_PARAM: 1} if trial else {}))
        if wants_json():
            response = jsonify(ok=True, receipt_url=receipt_url)
        else:
            # 普通表单：303 跳到收据页（刷新收据页不会重复提交）
            response = redirect(receipt_url, code=303)
        if edit_cookie:
            set_edit_cookie(response, token, *edit_cookie)
        return response

    def resolve_chosen_shift(con, device, now):
        """校验提交所选的班次（工单 #4 第 4 条 Q7）。返回 (所选班次, 表单打开时刻, 问题文字)；问题不为空时所选班次
        已换成当前时间下的默认班次（内容保留、请操作者确认再交）。

        锚点是服务端记录的表单打开时刻：打开时可选的班次才算数（不由手机自报）；找不到打开记录（老页面、无脚本）
        按「此刻打开」处理。所选班次的迟交护栏已过的，不再算原班次。
        """
        opened = con.execute(f"SELECT * FROM form_opens WHERE open_id=? AND {OWN_DEVICE_SQL}",
                             (request.form.get("open_id", ""),) + own_device_args(device)).fetchone()
        if opened is not None:
            opened_at = datetime.fromisoformat(opened["opened_at"])
            allowed = set(json.loads(opened["choices"]))
        else:
            opened_at = now
            allowed = {choice.value for choice in selectable_shifts(now)[0]}
        parsed = parse_shift_choice_value(f"{request.form.get('biz_date', '')}.{request.form.get('shift_key', '')}")
        current_choices, current_default = selectable_shifts(now)
        fallback = current_default if current_default.relation != "next" else next(
            choice for choice in current_choices if choice.relation == "current")
        if parsed is None or f"{parsed[0]}.{parsed[1]}" not in allowed:
            return fallback, opened_at, "所选班次不在可选范围，内容没有提交。已按当前班次保留你填的内容，请确认班次后再提交。"
        chosen = ShiftChoice(parsed[0], parsed[1], "chosen")
        guard_end = shift_times(chosen.biz_date, chosen.shift_key).late_guard_ends_at
        if now > guard_end:
            hours = LATE_SUBMISSION_GRACE.total_seconds() / 3600
            return fallback, opened_at, (
                f"{shift_label(chosen.biz_date, chosen.shift_key)}已过班后 {hours:g} 小时迟交护栏"
                f"（{guard_end:%m-%d %H:%M}），不能再算原班次，刚才的内容没有提交。下面已按"
                f"{shift_label(fallback.biz_date, fallback.shift_key)}保留你填的内容，请确认无误、重新拍铭牌后再提交。")
        return chosen, opened_at, None

    @app.route("/f/<token>/submit", methods=["POST"])
    def submit(token):
        """收下一次提交：检查 → 防滥用 → 照片落盘 → 记录 + 登记打包任务（同一事务）→ 返回收据。重活交给后台进程。"""
        con = connection()
        try:
            device = find_device_or_404(con, token)
            submit_id = request.form.get("submit_id", "")
            submit_id = submit_id if _SUBMIT_ID_PATTERN.match(submit_id) else None
            if submit_id:
                # 同一份提交的重发（第一次其实已收妥，只是响应在路上丢了）：直接给收据，不生成重复版本
                already = con.execute(f"SELECT * FROM submissions WHERE client_submit_id=? AND {OWN_DEVICE_SQL}",
                                      (submit_id,) + own_device_args(device)).fetchone()
                if already:
                    return answer_received(token, already["submission_uuid"], reissue_edit_token(con, already))
            items = template_items(con, device)
            now = factory_now()
            state = device_state(device, now)
            # 工单 #12 第 8 条：没绑模板、或免检状态下不是「临时试车点检」的，不收（页面是在设备状态变更前打开的）
            if not items:
                return answer_final(f"设备 {device['code']} 尚未配置点检模板，这次内容没有提交。请联系事业部设备员。")
            if state["exempt"] and not trial_requested():
                return answer_final(f"设备 {device['code']} 当前为「{state['status']}」状态（期间免检），常规点检已停用，"
                                    f"这次内容没有提交。确需试车，请重新扫码后点「临时试车点检」。")
            values = collect_values(items)
            chosen, opened_at, problem = resolve_chosen_shift(con, device, now)
            if problem:
                return answer_problem(con, device, chosen, values, problem)
            previous = latest_submission(con, device, chosen.biz_date, chosen.shift_key)
            if not holds_edit_token(previous):
                # 工单 #9 第 2 条：本班已由别的手机提交（多半是填表期间别人先交了），这台没有修改凭证，不能覆盖
                first = first_submission(con, device, chosen.biz_date, chosen.shift_key)
                return answer_problem(con, device, chosen, values, (
                    f"本班已由 {first['signer']} 于 {datetime.fromisoformat(first['received_at']):%H:%M} 用另一部手机提交，"
                    f"只有那部手机能修改，这次内容没有提交。如发现了新的异常，请刷新本页改用「追加异常补充上报」"
                    f"（不改动原记录，会直接通知设备员）。"), 409)
            if previous is not None and request.form.get("confirm_modify") != "1":
                # 工单 #4 第 2 条①：再提交先明确提醒「本班已提交过」，确认后才按修改处理
                first = first_submission(con, device, chosen.biz_date, chosen.shift_key)
                return answer_problem(con, device, chosen, values, (
                    f"本班已由 {first['signer']} 于 {datetime.fromisoformat(first['received_at']):%H:%M} 提交过。"
                    f"如要修改，请勾选「确认按修改处理」后再提交（生成新版本留痕，不会另起一条记录）。"))
            try:
                payload = build_submission_payload(device, items, values, chosen.biz_date, chosen.shift_key, now,
                                                   previous, opened_at, state)
                payload.update(template_stamp(con, device))
            except FormProblem as form_problem:
                note_form_problem(con, token, device, form_problem)
                return answer_problem(con, device, chosen, values, str(form_problem))
            refused = guard_before_accept(
                con, token, device, photo_count(payload),
                lambda message, status: answer_problem(con, device, chosen, values, message, status))
            if refused is not None:
                return refused

            # 修改凭证（工单 #9 第 2 条）：首次提交新发；本班后续版本沿用首次的凭证（摘要照抄，明文已在原手机上）
            edit_value = secrets.token_urlsafe(EDIT_TOKEN_BYTES) if previous is None else None
            edit_hash = edit_token_digest(edit_value) if edit_value else previous["edit_token_hash"]
            submission_uuid = new_submission_uuid()
            photo_files, content = split_photos_for_spool(payload)
            try:
                local_store.write_spool(submission_uuid, photo_files)
            except OSError as error:
                print(f"[采集端] 照片暂存失败（{device['code']}）：{error}", flush=True)
                return answer_storage_failure(con, device, chosen, values)
            try:
                record_submission(con, token, device, submission_uuid, payload, content, submit_id, chosen.biz_date,
                                  chosen.shift_key, edit_hash)
            except sqlite3.IntegrityError:
                # 同一提交编号的两次重发同时到达：另一份已经入库，这份的暂存删掉，给同一张收据
                con.rollback()
                local_store.remove_spool(submission_uuid)
                already = con.execute("SELECT * FROM submissions WHERE client_submit_id=?", (submit_id,)).fetchone()
                if already is None:
                    raise
                return answer_received(token, already["submission_uuid"], reissue_edit_token(con, already))
            except sqlite3.Error as error:
                con.rollback()
                local_store.remove_spool(submission_uuid)
                print(f"[采集端] 提交入库失败（{device['code']}）：{error}", flush=True)
                return answer_storage_failure(con, device, chosen, values)
            edit_cookie = (chosen.biz_date, chosen.shift_key, edit_value) if edit_value else None
            return answer_received(token, submission_uuid, edit_cookie, trial=payload["trial_run"])
        finally:
            con.close()

    def reissue_edit_token(con, row):
        """重发命中已收下的提交时，补发修改凭证（工单 #9 第 2 条）。

        第一次的响应（连同里面的凭证 Cookie）可能就丢在路上了。能拿出同一个提交编号的只有当初那个页面，
        所以这里换一个新凭证给它、作废旧的（本班所有版本一起换），原终端不会因为弱网丢了修改权。
        浏览器已经持有凭证、或是升级前不带凭证的旧记录，不用换，返回 None。
        """
        if not row["edit_token_hash"] or holds_edit_token(row):
            return None
        value = secrets.token_urlsafe(EDIT_TOKEN_BYTES)
        con.execute("UPDATE submissions SET edit_token_hash=? WHERE device_code=? AND device_id IS ? AND biz_date=? "
                    "AND shift_key=? AND edit_token_hash=?", (edit_token_digest(value), row["device_code"], row["device_id"],
                                                              row["biz_date"], row["shift_key"], row["edit_token_hash"]))
        con.commit()
        return row["biz_date"], row["shift_key"], value

    def answer_final(problem, status=409):
        """这台设备眼下不能按常规提交（未绑模板 / 免检状态，工单 #12 第 8 条）：明确告知、不再重试。"""
        if wants_json():
            return jsonify(ok=False, final=True, problem=problem), status
        return render_template("message.html", title="这次内容没有提交", message=problem), status

    def answer_storage_failure(con, device, chosen, values):
        """服务器这边没存住（磁盘满、数据库忙等）：明确告诉操作者「没提交成功」，JSON 模式回 503 让页面提供重试。"""
        message = "服务器暂时没能保存这次提交，内容没有提交成功。照片和填写内容仍在本页，请稍等几秒后点「重试提交」。"
        if wants_json():
            return jsonify(ok=False, retry=True, problem=message), 503
        return render_fill(con, device, chosen, values,
                           "服务器暂时没能保存这次提交，内容没有提交成功，请重新选择照片后再提交。"), 503

    def record_submission(con, token, device, submission_uuid, payload, content, submit_id, biz_date, shift_key,
                          edit_hash):
        """同一个事务里写本机提交记录、登记打包任务、登记一次「收下」计数（工单 #9），然后提交。

        先写照片再写库：库里一旦有这条记录，照片必然已经在暂存区；反过来库没写成，暂存照片由调用方删除。
        """
        stored_results = [{k: v for k, v in result.items() if k not in ("fault_photo", "fault_photos_extra")}
                          for result in payload["results"]]
        con.execute(
            "INSERT INTO submissions(submission_uuid, device_code, device_id, biz_date, shift_key, version, signer,"
            " received_at, results_json, client_submit_id, edit_token_hash) VALUES (?,?,?,?,?,?,?,?,?,?,?)",
            (submission_uuid, device["code"], device["device_id"], str(biz_date), shift_key, payload["version"],
             payload["signer"],
             payload["received_at"], json.dumps(stored_results, ensure_ascii=False), submit_id, edit_hash))
        enqueue(con, TASK_PACKAGE_SUBMISSION,
                {"submission_uuid": submission_uuid, "received_at": payload["received_at"], "content": content},
                priority=PRIORITY_NORMAL,
                subject=f"{device['code']} {biz_date} {shift_name(shift_key)} 第 {payload['version']} 版")
        abuse_guard.record_hit(con, client_ip(), token, abuse_guard.HIT_ACCEPTED,
                               datetime.fromisoformat(payload["received_at"]), photos=photo_count(payload))
        con.commit()

    @app.route("/f/<token>/r/<submission_uuid>")
    def receipt(token, submission_uuid):
        """收据页：只有这条记录确实已在本机落库（照片已落盘）才显示「提交成功」。"""
        con = connection()
        try:
            device = find_device_or_404(con, token)
            row = con.execute(f"SELECT * FROM submissions WHERE submission_uuid=? AND {OWN_DEVICE_SQL}",
                              (submission_uuid,) + own_device_args(device)).fetchone()
            if row is None:
                abort(404)
            results = json.loads(row["results_json"])
            biz_date = date.fromisoformat(row["biz_date"])
            received_at = datetime.fromisoformat(row["received_at"])
            timing = classify_timing(biz_date, row["shift_key"], received_at)
            return render_template(
                "submitted.html", device=device, biz_date=biz_date, shift_full_label=shift_label(biz_date, row["shift_key"]),
                version=row["version"], timing_text=TIMING_NAMES[timing], timing=timing,
                abnormal_names=[r["item_name"] for r in results if r["status"] == STATUS_ABNORMAL],
                auto_abnormal=[r["item_name"] for r in results if r.get("auto_abnormal")], token=token,
                received_at=received_at, packaged=not os.path.isdir(local_store.spool_path(submission_uuid)),
                edit_until=shift_times(biz_date, row["shift_key"]).late_guard_ends_at,
                edit_bound=bool(row["edit_token_hash"]),
                # 工单 #12 第 5 条：「本班已完成 N 台」按这部手机本班收妥的设备计（页面脚本存本机）；第 8 条：试车说明
                shift_value=f"{row['biz_date']}.{row['shift_key']}", trial=request.args.get(TRIAL_PARAM) == "1")
        finally:
            con.close()

    def build_submission_payload(device, items, values, biz_date, shift_key, now, previous, opened_at, state):
        """检查表单并组装摆渡包内容；有问题抛 FormProblem（不拦截任何「事后校验」类问题）。

        state：本机当前状态（device_state），用于工单 #12 第 1 条（未关闭异常改正常须确认）与第 8 条（临时试车标记）。
        """
        if not values["signer"]:
            raise FormProblem("请在最后一栏签上你的姓名")
        # 工单 #12 第 2 条：每项都要有结论——没点选正常/异常的逐项列出来（数值项填了值的按范围自动判，不算没选）
        unanswered = [item["name"] for item in items
                      if not values[item["id"]]["status"]
                      and not (item["fill_kind"] == FILL_KIND_NUMERIC and values[item["id"]]["value"])]
        if unanswered:
            raise FormProblem(f"还有 {len(unanswered)} 项没选「正常/异常」：{'、'.join(f'「{name}」' for name in unanswered)}。"
                              f"请逐项点选（没有异常的可用每组底部的「本组全部正常」）")
        open_by_item = open_abnormal_by_item(items, state)
        # 改单沿用本班首次提交的铭牌照、不要求重拍（工单 #4 第 9 条）；页面上改单时不再出现铭牌照上传项
        plate = read_photo(("plate_camera", "plate_file"), "铭牌照片") if previous is None else None
        if plate is None and previous is None:
            raise FormProblem("本班第一次提交必须拍设备标识牌（铭牌）照片")
        previous_results = local_store.load_results(previous)
        results, flipped, unconfirmed = [], [], []
        for item in items:
            entry = values[item["id"]]
            # 管理员设为必填的数值/文字项（工单 #10 第 6 条）：没填值属于表没填完整，当场提示
            if item["required"] and item["fill_kind"] in (FILL_KIND_NUMERIC, FILL_KIND_TEXT) and not entry["value"]:
                wanted = "实测值" if item["fill_kind"] == FILL_KIND_NUMERIC else "记录内容"
                raise FormProblem(f"「{item['name']}」是必填项，请填写{wanted}")
            if item["fill_kind"] == FILL_KIND_NUMERIC and entry["value"] and has_range(item) \
                    and value_out_of_range(item, entry["value"]) is None:
                raise FormProblem(f"「{item['name']}」的实测值请填数字")
            # 数值超出正常范围（按开闭口径）自动判异常（需求「原型范围」、工单 #10 第 5 条），主系统导入时还会按
            # 记录固化的模板版本再判一次；文字项不从文字里判，只看正常/异常开关
            # 数值项没点选、但填了值：先按「正常」，超出范围的下一步自动判异常（工单 #12 第 2 条）
            status, _basis = judge_status(item, entry["status"] or STATUS_NORMAL, entry["value"])
            auto_abnormal = status == STATUS_ABNORMAL and entry["status"] != STATUS_ABNORMAL
            before = previous_results.get(item["id"])
            if before and before["status"] != status:
                flipped.append(item["name"])
            # 工单 #12 第 1 条：主系统记着这项的异常还没关闭，这次改报「正常」——必须勾「确认已修好」（页面上改选时弹窗确认）。
            # 本班上一版已经报过正常的（异常已由本机关掉，下发的清单还没更新）不再重复要求
            open_entry = open_by_item.get(item["id"])
            if open_entry and status == STATUS_NORMAL and not entry["confirm_recovered"] \
                    and not (before and before["status"] == STATUS_NORMAL):
                unconfirmed.append(f"「{item['name']}」（{open_entry['opened_at']:%m-%d %H:%M} 起，已持续 {open_entry['duration_text']}）")
            # 「误填」只对本次把异常改回正常的项有意义（工单 #4 第 6 条①：自动进设备员待确认作废列表）
            misfiled = bool(entry.get("misfiled") and before and before["status"] == STATUS_ABNORMAL
                            and status == STATUS_NORMAL)
            # 故障照 1–3 张（工单 #12 第 6 条）：第 1 张放 fault_photo（老口径），第 2、3 张放 fault_photos_extra
            faults = read_fault_photos(item["id"], item["name"]) if status == STATUS_ABNORMAL else []
            results.append({"item_id": item["id"], "item_name": item["name"], "status": status,
                            "value": entry["value"], "note": entry["note"], "fault_photo": faults[0] if faults else None,
                            "fault_photos_extra": faults[1:],
                            "auto_abnormal": auto_abnormal, "misfiled": misfiled})
        if unconfirmed:
            raise FormProblem(f"{'、'.join(unconfirmed)}上一班报的异常还没关闭，改为「正常」前请确认设备确已修好："
                              f"在该项下勾选「确认已修好」后再提交；没修好请保持「异常」")
        # 需求§5：「正常↔异常」类改动须填原因
        if flipped and not values["edit_reason"]:
            raise FormProblem(f"「{'、'.join(flipped)}」由正常/异常互改，请填写修改原因")
        discovered_at = None
        if values["discovered_at"]:
            try:
                discovered_at = datetime.fromisoformat(values["discovered_at"]).replace(tzinfo=FACTORY_TIMEZONE)
            except ValueError:
                raise FormProblem("实际发现时间格式不对")
            if discovered_at > now:
                raise FormProblem("实际发现时间不能晚于现在")
            # 需求§5：故障是开机用了一段时间才发现——发现时间只能在本班之内
            if discovered_at < shift_times(biz_date, shift_key).starts_at:
                raise FormProblem("实际发现时间不能早于本班开始")
        return {
            **device_identity(device), "biz_date": str(biz_date), "shift_key": shift_key,
            # 扫码所用令牌（工单 #6）：主系统导入层据此拦截作废后仍从旧标签提交进来的数据（摆渡间隙）
            "qr_token": device["qr_token"],
            "version": (previous["version"] if previous else 0) + 1,
            "signer": values["signer"], "received_at": now.isoformat(),
            "form_opened_at": opened_at.isoformat(),
            "edit_reason": values["edit_reason"],
            "discovered_at": discovered_at.isoformat() if discovered_at else "",
            "plate_photo": plate, "results": results,
            # 工单 #12 第 8 条：闲置/封存/停运期间的「临时试车点检」，主系统标黄并通知设备员确认是否恢复在用
            "trial_run": bool(state["exempt"] and trial_requested()),
        }

    # ------------------------------------------------------------ 追加异常补充上报（工单 #9 第 2 条）

    def render_supplement(con, device, chosen, values=None, problem=""):
        """渲染「追加异常补充上报」页：给本班已有记录、但这台手机没有修改凭证的人用。

        只能报「发现了异常」（勾选项 + 说明 + 可选故障照），不能把原记录的异常改成正常、不能改别的内容；
        提交后另起一条关联本班的补充记录，主系统直接开异常事件并通知设备员。
        """
        now = factory_now()
        choices, default = selectable_shifts(now)
        base = latest_submission(con, device, chosen.biz_date, chosen.shift_key)
        first = first_submission(con, device, chosen.biz_date, chosen.shift_key)
        items = template_items(con, device)
        if values is None:
            values = {"signer": "", "discovered_at": ""}
            for item in items:
                values[item["id"]] = {"abnormal": False, "note": ""}
        open_id = record_form_open(con, device, now, choices)
        return render_template(
            "supplement.html", device=device, items=items, values=values, problem=problem, base=base, first=first,
            base_results=local_store.load_results(base), chosen=chosen, choices=choices, open_id=open_id,
            biz_date=chosen.biz_date, shift_key=chosen.shift_key, shift_label=shift_label, shift_name=shift_name,
            first_received_at=datetime.fromisoformat(first["received_at"]) if first else None,
            state=device_state(device, now), status_abnormal=STATUS_ABNORMAL,
            draft=draft_config("supplement", device, chosen, choices, fresh=fresh_page(problem)))

    def collect_supplement_values(items):
        values = {"signer": request.form.get("signer", "").strip()[:50],
                  "discovered_at": request.form.get("discovered_at", "").strip()}
        for item in items:
            values[item["id"]] = {"abnormal": request.form.get(f"abnormal_{item['id']}") == "1",
                                  "note": request.form.get(f"note_{item['id']}", "").strip()[:300]}
        return values

    def parse_discovered_at(text, biz_date, shift_key, now):
        """「实际发现时间」：选填；填了的不能晚于现在、不能早于本班开始（需求§5）。"""
        if not text:
            return None
        try:
            discovered_at = datetime.fromisoformat(text).replace(tzinfo=FACTORY_TIMEZONE)
        except ValueError:
            raise FormProblem("实际发现时间格式不对")
        if discovered_at > now:
            raise FormProblem("实际发现时间不能晚于现在")
        if discovered_at < shift_times(biz_date, shift_key).starts_at:
            raise FormProblem("实际发现时间不能早于本班开始")
        return discovered_at

    def build_supplement_payload(device, items, values, chosen, now, opened_at):
        """检查补充上报并组装摆渡包内容：要签名、至少勾一项异常、每项写明情况；故障照片选填。"""
        if not values["signer"]:
            raise FormProblem("请签上你的姓名")
        results = []
        for item in items:
            entry = values[item["id"]]
            if not entry["abnormal"]:
                continue
            if not entry["note"]:
                raise FormProblem(f"请写明「{item['name']}」发现的异常情况")
            faults = read_fault_photos(item["id"], item["name"])   # 1–3 张（工单 #12 第 6 条）
            results.append({"item_id": item["id"], "item_name": item["name"], "note": entry["note"],
                             "fault_photo": faults[0] if faults else None, "fault_photos_extra": faults[1:]})
        if not results:
            raise FormProblem("请至少勾选一项发现异常的点检项；补充上报只用来报新发现的异常")
        discovered_at = parse_discovered_at(values["discovered_at"], chosen.biz_date, chosen.shift_key, now)
        return {**device_identity(device), "biz_date": str(chosen.biz_date), "shift_key": chosen.shift_key,
                "qr_token": device["qr_token"],  # 同点检提交：供主系统拦截已作废令牌（工单 #6）
                "signer": values["signer"], "received_at": now.isoformat(), "form_opened_at": opened_at.isoformat(),
                "discovered_at": discovered_at.isoformat() if discovered_at else "",
                "plate_photo": None, "results": results}

    @app.route("/f/<token>/supplement", methods=["POST"])
    def supplement(token):
        """收下一次追加异常补充上报。链路与点检提交相同（检查 → 防滥用 → 照片落盘 → 记录 + 打包任务同一事务）。"""
        con = connection()
        try:
            device = find_device_or_404(con, token)
            submit_id = request.form.get("submit_id", "")
            submit_id = submit_id if _SUBMIT_ID_PATTERN.match(submit_id) else None
            if submit_id:
                already = con.execute(
                    f"SELECT submission_uuid FROM supplements WHERE client_submit_id=? AND {OWN_DEVICE_SQL}",
                    (submit_id,) + own_device_args(device)).fetchone()
                if already:
                    return answer_received(token, already["submission_uuid"], endpoint="supplement_receipt")
            items = template_items(con, device)
            values = collect_supplement_values(items)
            now = factory_now()
            chosen, opened_at, problem = resolve_chosen_shift(con, device, now)

            def problem_answer(text, status=200):
                return answer_problem(con, device, chosen, values, text, status, render=render_supplement)

            if problem:
                return problem_answer(problem)
            if latest_submission(con, device, chosen.biz_date, chosen.shift_key) is None:
                return problem_answer(f"{shift_label(chosen.biz_date, chosen.shift_key)}还没有点检记录，补充上报要挂在已有记录上，"
                                      f"这次内容没有提交。请返回点检表直接填写本班点检。")
            try:
                payload = build_supplement_payload(device, items, values, chosen, now, opened_at)
                payload.update(template_stamp(con, device))
            except FormProblem as form_problem:
                note_form_problem(con, token, device, form_problem)
                return problem_answer(str(form_problem))
            refused = guard_before_accept(con, token, device, photo_count(payload), problem_answer)
            if refused is not None:
                return refused
            submission_uuid = new_submission_uuid()
            photo_files, content = split_photos_for_spool(payload)
            try:
                local_store.write_spool(submission_uuid, photo_files)
                stored = [{"item_id": r["item_id"], "item_name": r["item_name"], "note": r["note"]}
                          for r in payload["results"]]
                con.execute("INSERT INTO supplements(submission_uuid, device_code, device_id, biz_date, shift_key, signer,"
                            " received_at, results_json, client_submit_id) VALUES (?,?,?,?,?,?,?,?,?)",
                            (submission_uuid, device["code"], device["device_id"], str(chosen.biz_date),
                             chosen.shift_key, payload["signer"],
                             payload["received_at"], json.dumps(stored, ensure_ascii=False), submit_id))
                enqueue(con, TASK_PACKAGE_SUPPLEMENT,
                        {"submission_uuid": submission_uuid, "received_at": payload["received_at"], "content": content},
                        priority=PRIORITY_NORMAL,
                        subject=f"{device['code']} {chosen.biz_date} {shift_name(chosen.shift_key)} 补充上报")
                abuse_guard.record_hit(con, client_ip(), token, abuse_guard.HIT_ACCEPTED, now,
                                       photos=photo_count(payload))
                con.commit()
            except sqlite3.IntegrityError:
                con.rollback()
                local_store.remove_spool(submission_uuid)
                already = con.execute("SELECT submission_uuid FROM supplements WHERE client_submit_id=?",
                                      (submit_id,)).fetchone()
                if already is None:
                    raise
                return answer_received(token, already["submission_uuid"], endpoint="supplement_receipt")
            except (OSError, sqlite3.Error) as error:
                con.rollback()
                local_store.remove_spool(submission_uuid)
                print(f"[采集端] 补充上报保存失败（{device['code']}）：{error}", flush=True)
                message = "服务器暂时没能保存这次补充上报，内容没有提交成功。照片和填写内容仍在本页，请稍等几秒后点「重试提交」。"
                if wants_json():
                    return jsonify(ok=False, retry=True, problem=message), 503
                return render_supplement(con, device, chosen, values, message), 503
            return answer_received(token, submission_uuid, endpoint="supplement_receipt")
        finally:
            con.close()

    @app.route("/f/<token>/s/<submission_uuid>")
    def supplement_receipt(token, submission_uuid):
        """补充上报的收据页：本机已落库（照片已落盘）才显示「已提交」。"""
        con = connection()
        try:
            device = find_device_or_404(con, token)
            row = con.execute(f"SELECT * FROM supplements WHERE submission_uuid=? AND {OWN_DEVICE_SQL}",
                              (submission_uuid,) + own_device_args(device)).fetchone()
            if row is None:
                abort(404)
            biz_date = date.fromisoformat(row["biz_date"])
            return render_template("supplement_submitted.html", device=device, token=token,
                                   shift_full_label=shift_label(biz_date, row["shift_key"]),
                                   results=json.loads(row["results_json"]), signer=row["signer"],
                                   received_at=datetime.fromisoformat(row["received_at"]))
        finally:
            con.close()

    # ------------------------------------------------------------ 免检申报（需求§8②）

    @app.route("/f/<token>/exception", methods=["GET", "POST"])
    def exception(token):
        con = connection()
        try:
            device = find_device_or_404(con, token)
            now = factory_now()
            biz_date, shift_key = shift_of(now)
            problem = ""
            if request.method == "POST":
                declarer = request.form.get("declarer", "").strip()[:50]
                reason = request.form.get("reason", "")
                detail = request.form.get("detail", "").strip()[:200]
                if (request.form.get("biz_date"), request.form.get("shift_key")) != (str(biz_date), shift_key):
                    problem = f"刚才的班次已经结束，现在是 {biz_date} {shift_name(shift_key)}，请确认是否仍要为本班申报。"
                elif not declarer:
                    problem = "请填写申报人姓名"
                elif reason not in EXCEPTION_REASONS:
                    problem = "请选择免检原因"
                elif reason == "其他" and not detail:
                    problem = "选「其他」时请写明原因"
                elif (refused := guard_before_accept(
                        con, token, device, 0,
                        lambda message, status: (render_template(
                            "exception.html", device=device, biz_date=biz_date, shift_key=shift_key,
                            shift_label=shift_name(shift_key), reasons=EXCEPTION_REASONS, problem=message,
                            form=request.form), status))) is not None:
                    # 工单 #9 第 1 条：免检申报同样计入单令牌每小时条数，超限或要过滑块时原地提示
                    return refused
                else:
                    payload = {**device_identity(device), "biz_date": str(biz_date), "shift_key": shift_key,
                               "qr_token": device["qr_token"],  # 同点检提交：供主系统拦截已作废令牌（工单 #6）
                               "reason": reason + (f"：{detail}" if detail else ""), "declarer": declarer,
                               "declared_at": now.isoformat()}
                    # 与点检提交一样：本机记录与打包任务同一事务提交，打包由后台进程做
                    submission_uuid = new_submission_uuid()
                    con.execute("INSERT INTO exceptions(submission_uuid, device_code, device_id, biz_date, shift_key,"
                                " reason, declarer, declared_at) VALUES (?,?,?,?,?,?,?,?)",
                                (submission_uuid, device["code"], device["device_id"], str(biz_date), shift_key,
                                 payload["reason"], declarer,
                                 payload["declared_at"]))
                    enqueue(con, TASK_PACKAGE_EXCEPTION, {"submission_uuid": submission_uuid, "content": payload},
                            priority=PRIORITY_NORMAL, subject=f"{device['code']} {biz_date} {shift_name(shift_key)} 免检申报")
                    abuse_guard.record_hit(con, client_ip(), token, abuse_guard.HIT_ACCEPTED, now)
                    con.commit()
                    return render_template("message.html", title="免检申报已提交",
                                           message=f"{device['name']}（{device['code']}）{biz_date} {shift_name(shift_key)}："
                                                   f"{payload['reason']}。设备员会事后抽查。",
                                           back_url=f"/f/{token}")
            return render_template("exception.html", device=device, biz_date=biz_date, shift_key=shift_key,
                                   shift_label=shift_name(shift_key), reasons=EXCEPTION_REASONS, problem=problem,
                                   form=request.form)
        finally:
            con.close()

    # ------------------------------------------------------------ 本机记录

    @app.route("/f/<token>/history")
    def history(token):
        """本机记录（工单 #8 第 1 条定死边界）：只看本班已填内容（各版本逐项结果）与本机当前状态；
        历史点检记录只在内网主系统查，外网既不显示也不长期保存。"""
        con = connection()
        try:
            device = find_device_or_404(con, token)
            now = factory_now()
            biz_date, shift_key = shift_of(now)
            rows = con.execute(f"SELECT * FROM submissions WHERE {OWN_DEVICE_SQL} AND biz_date=? AND shift_key=? "
                               "ORDER BY version DESC, received_at DESC",
                               own_device_args(device) + (str(biz_date), shift_key)).fetchall()
            versions = [{"row": row, "results": json.loads(row["results_json"]),
                         "received_at": datetime.fromisoformat(row["received_at"])} for row in rows]
            exceptions = con.execute(f"SELECT * FROM exceptions WHERE {OWN_DEVICE_SQL} AND biz_date=? AND shift_key=? "
                                     "ORDER BY declared_at DESC", own_device_args(device) + (str(biz_date), shift_key)).fetchall()
            supplements = [{"row": row, "results": json.loads(row["results_json"]),
                            "received_at": datetime.fromisoformat(row["received_at"])} for row in con.execute(
                f"SELECT * FROM supplements WHERE {OWN_DEVICE_SQL} AND biz_date=? AND shift_key=? ORDER BY received_at DESC",
                own_device_args(device) + (str(biz_date), shift_key))]
            return render_template("history.html", device=device, versions=versions, exceptions=exceptions,
                                   supplements=supplements,
                                   shift_full_label=shift_label(biz_date, shift_key), state=device_state(device, now),
                                   token=token, status_abnormal=STATUS_ABNORMAL)
        finally:
            con.close()

    # ------------------------------------------------------------ 运维：采集端队列状态（工单 #2 范围 1）

    def require_ops_key():
        """队列页只对持有运维口令的人开放；未配置口令时整页不存在（404），不暴露外网采集端的内部状态。"""
        expected = os.environ.get(OPS_KEY_ENV, "")
        given = request.values.get("key", "")
        if not expected or not secrets.compare_digest(given, expected):
            abort(404)
        return given

    @app.route("/ops/queue")
    def ops_queue():
        key = require_ops_key()
        con = connection()
        try:
            return render_template("ops_queue.html", stats=queue_stats(con), state_names=STATE_NAMES, key=key,
                                   notice=request.args.get("notice", ""))
        finally:
            con.close()

    @app.route("/ops/queue.json")
    def ops_queue_json():
        require_ops_key()
        con = connection()
        try:
            return jsonify(queue_stats(con))
        finally:
            con.close()

    @app.route("/ops/guard")
    def ops_guard():
        """防滥用留痕页（工单 #9 第 1 条）：现行阈值、近 24 小时各类事件次数、最近的留痕明细。需运维口令。"""
        key = require_ops_key()
        con = connection()
        try:
            return render_template("ops_guard.html", key=key, thresholds=abuse_guard.current_thresholds(),
                                   counts=abuse_guard.event_counts(con, factory_now()),
                                   events=abuse_guard.recent_events(con), event_kinds=abuse_guard.EVENT_KINDS)
        finally:
            con.close()

    @app.route("/ops/queue/<int:task_id>/retry", methods=["POST"])
    def ops_queue_retry(task_id):
        key = require_ops_key()
        con = connection()
        try:
            done = retry_failed(con, task_id)
            con.commit()
        finally:
            con.close()
        notice = f"任务 {task_id} 已放回待处理，后台进程会马上重试" if done else f"任务 {task_id} 不是失败状态，无需重试"
        return redirect(url_for("ops_queue", key=key, notice=notice), code=303)

    return app


if __name__ == "__main__":
    # 仅供开发：Flask 自带服务器单进程、不适合并发；docker-compose 里用 gunicorn。
    # 默认只监听本机；容器里由 docker-compose 设 BIND_HOST=0.0.0.0 才对外（手机要访问也需如此）
    create_app().run(host=os.environ.get("BIND_HOST", "127.0.0.1"), port=int(os.environ.get("PORT", "5001")),
                     threaded=True)
