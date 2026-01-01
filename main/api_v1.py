# -*- coding: utf-8 -*-
"""对外只读 API（/api/v1/，JSON；主系统，内网；工单 #5）。

在双端架构里的位置：只在内网主系统。项目方 2026-12-11 定：标红/漏检等通知目前只在系统内看，但要留 API 接口
方便以后接入其他系统；日报、周报、月报以及里面的数据都要能通过 API 获取。本模块就是这组接口：
  - 报表：日报/周报/月报汇总、任意期间完成情况统计（按事业部/班组/设备筛）；
  - 明细与清单：点检记录明细、异常事件、标红待复核、免检（班次例外、设备状态）与事后补报；
  - 基础数据：设备、班组；
  - 通知拉取：标红、漏检、补报超限、后台任务失败合并成一条按时间排序的通知流，外部系统按游标增量拉取；
    本单不做任何外推（微信/短信/邮件/webhook 都不做），对接说明见 docs/api.md。
完整接口清单、参数与返回字段见 docs/api.md（随代码入库，改接口必须同步改文档）。

口径同源（工单 #5 第 1 条）：报表直接调页面用的 reporting.report_period / build_period_report（底层
inspection_status.tally_period），异常清单调 reporting.abnormal_event_rows，事业部范围过滤调 web_support 里
页面用的同一组函数——本模块只做「取参数 → 调现成函数 → 转 JSON」，不另写任何统计口径。

鉴权与防护（工单 #5 第 3、6 条，令牌规则见 main/api_tokens.py）：
  - 只认请求头 Authorization: Bearer <令牌>；不认 Cookie 会话、不认网关身份头、不认地址栏里的令牌，没有匿名可读路径；
  - 令牌的事业部范围套用到所有接口（与事业部设备员看页面同一套过滤），接口集不符 403；
  - 强制分页（page_size 默认 API_DEFAULT_PAGE_SIZE、最大 API_MAX_PAGE_SIZE）；单次查询日期跨度上限
    API_MAX_QUERY_DAYS 天（默认 92 天≈3 个月，可配）；
  - 独立限流：每个令牌每分钟 API_RATE_LIMIT_PER_MINUTE 次、全部令牌合计每分钟 API_GLOBAL_RATE_LIMIT_PER_MINUTE 次，
    超了 429 并给 Retry-After；页面请求不计入也不受影响。网关（deploy/gateway）对 /api/v1/ 另有按来源地址的限速；
  - 默认不返回照片；令牌带「照片链接」接口集时明细附短时效签名链接，只给压缩副本、永不给原图；
  - 每次调用（含被拒的）写 api_access_log 审计。
"""
import base64
import json
import os
import re
import time
from datetime import datetime, timedelta, timezone

from flask import Blueprint, current_app, g, jsonify, request, send_file, url_for

from common.business_calendar import (FACTORY_TIMEZONE, factory_now, inspection_month_of, is_month_sealed,
                                      month_sealed_at, parse_date_or_none, shift_name, TIMING_NAMES)
from common.task_queue import STATE_FAILED, queue_stats
from main import photo_store
from main.database import FAULT_FILE_MATCH_SQL, item_fault_files
from main.accounts import ROLE_DEPARTMENT, ROLE_DIVISION_STAFF
from main.api_tokens import (API_PHOTO_LINK_SECONDS, ENDPOINT_SET_LISTS, ENDPOINT_SET_MASTER,
                             ENDPOINT_SET_NOTIFICATIONS, ENDPOINT_SET_PHOTO_LINKS, ENDPOINT_SET_RECORDS,
                             ENDPOINT_SET_REPORTS, ENDPOINT_SETS, TokenRejected, calls_in_last_minute,
                             check_photo_signature, find_usable_token, photo_link_query, record_call, token_scope,
                             verify_token)
from main.backfill import BACKFILL_ALERT_THRESHOLD, backfill_statistics
from main.inspection_status import STATE_LABELS, ShiftLedger
from main.reporting import abnormal_event_rows, build_period_report, event_exempt_shift_count, report_period
from main.web_support import (division_scope_sql, get_connection, record_scope_sql, scope_divisions,
                              visible_devices, visible_from_map)

API_PREFIX = "/api/v1"
# 单次查询日期跨度上限（天）：默认 92 天，覆盖任意连续 3 个月（安全评审 P2-15「默认 3 个月，做成配置项」）
API_MAX_QUERY_DAYS = int(os.environ.get("API_MAX_QUERY_DAYS", "92"))
# 不给日期范围时默认取最近 7 天（含今天），省得对方漏传参数就拉一大片
API_DEFAULT_QUERY_DAYS = 7
API_DEFAULT_PAGE_SIZE = int(os.environ.get("API_DEFAULT_PAGE_SIZE", "50"))
API_MAX_PAGE_SIZE = int(os.environ.get("API_MAX_PAGE_SIZE", "200"))
# 限流（次/分钟）：单个令牌、全部令牌合计。原型规模（几十台设备、几个对接系统）下够用且远低于页面承载能力。
API_RATE_LIMIT_PER_MINUTE = int(os.environ.get("API_RATE_LIMIT_PER_MINUTE", "60"))
API_GLOBAL_RATE_LIMIT_PER_MINUTE = int(os.environ.get("API_GLOBAL_RATE_LIMIT_PER_MINUTE", "600"))

api_pages = Blueprint("api_v1", __name__, url_prefix=API_PREFIX)

# 端点 → 所属接口集（None 表示任何有效令牌都可调，如 /meta）。由 api_get 装饰器登记，鉴权时据此判越权。
_ENDPOINT_SET_OF = {}
# 照片签名链接的端点：自带签名鉴权，不走 Bearer 令牌（链接要能直接被对方系统下载）
_PHOTO_ENDPOINT = "api_v1.photo"
# 照片文件名格式（与页面查看照片同一规则）：32 位十六进制 + 扩展名，防路径穿越
# heic/avif/bin 见工单 #8 第 5 条；接口只给压缩副本（统一 JPEG），所以原件是什么格式都按 JPEG 返回
_PHOTO_NAME_PATTERN = re.compile(r"^[0-9a-f]{32}\.(jpg|png|webp|heic|avif|bin)$")
_WORK_COPY_MIME = "image/jpeg"

REPORT_NOTES = [
    "按时率 = 按时 ÷（按时 + 逾期补填 + 漏检），按时含提前填写；免检班次与尚未出结论的班次不计入（需求§7，工单 #4 Q7）。",
    "日报 = 当天；周报 = 自然周（周一至周日，周日收口）；月报 = 点检月（上月 21 日至本月 20 日）（需求§10）。",
    "漏检在本班结束 + 迟交护栏（默认 2 小时）后才判定；窗口关闭只出提醒，不判漏检（需求§7，工单 #4 第 5 条）。",
    "事业部/班组按每个班次结论生成时固化的归属汇总，设备调拨不回溯改写（工单 #4 第 8 条）。",
    "与主系统「日/周/月报」页面、点检月汇总包是同一计算函数，数字应完全一致。",
]


class ApiError(Exception):
    """接口参数或范围问题：转成 JSON 错误应答。"""

    def __init__(self, status, code, message):
        super().__init__(message)
        self.status, self.code, self.message = status, code, message


def api_get(rule, endpoint_set):
    """登记一个只读接口（只接受 GET）及其所属接口集。"""
    def decorator(view):
        _ENDPOINT_SET_OF[f"api_v1.{view.__name__}"] = endpoint_set
        return api_pages.route(rule, methods=["GET"])(view)
    return decorator


def is_api_request():
    return request.path == "/api" or request.path.startswith("/api/")


def error_response(status, code, message, headers=None):
    response = jsonify({"ok": False, "error": {"code": code, "message": message}})
    response.status_code = status
    for key, value in (headers or {}).items():
        response.headers[key] = value
    if g.get("api_call") is not None:
        g.api_call["note"] = code
    return response


@api_pages.errorhandler(ApiError)
def _api_error(error):
    return error_response(error.status, error.code, error.message)


# ---------------------------------------------------------------- 鉴权、限流、审计（由 main/app.py 接入）

def _bearer_token():
    header = request.headers.get("Authorization", "")
    scheme, _, value = header.partition(" ")
    return value.strip() if scheme.lower() == "bearer" else ""


def _act_as_token(row):
    """把令牌变成页面层通用的「当前账号」，这样事业部范围过滤直接复用页面那套函数（web_support）。

    限定事业部的令牌按「事业部设备员」的范围规则过滤（可多个事业部）；全厂令牌按「设备部门」看全部。
    这里的角色只用于范围过滤——API 蓝图里没有任何写接口，也不调用权限检查，令牌拿不到任何写权限。
    """
    divisions, endpoint_sets = token_scope(row)
    g.api_token, g.api_endpoint_sets = row, endpoint_sets
    g.account = {"username": f"API令牌#{row['id']}", "display_name": row["name"],
                 "role": ROLE_DEPARTMENT if divisions is None else ROLE_DIVISION_STAFF,
                 "divisions": divisions or (), "source": "API令牌"}


def _rate_limit(connection, row):
    """独立限流：本令牌最近 60 秒、全部令牌合计最近 60 秒的受理次数到顶就返回 429 应答，否则返回 None。
    计数取自调用审计表（多进程部署下各进程看到的是同一个数），只数 API 调用，页面请求不计入。"""
    used = calls_in_last_minute(connection, row["id"])
    if used >= API_RATE_LIMIT_PER_MINUTE:
        return error_response(429, "rate_limited", f"本令牌每分钟最多调用 {API_RATE_LIMIT_PER_MINUTE} 次，请稍后再试",
                              {"Retry-After": "60"})
    if calls_in_last_minute(connection) >= API_GLOBAL_RATE_LIMIT_PER_MINUTE:
        return error_response(429, "rate_limited_global", "只读 API 当前调用量已达总上限，请稍后再试",
                              {"Retry-After": "60"})
    g.api_call["remaining"] = API_RATE_LIMIT_PER_MINUTE - used - 1
    return None


def authenticate_api_request():
    """/api/ 下每个请求的入口检查（main/app.py 的 before_request 调用）。返回 None 放行，否则返回拒绝应答。

    顺序：认令牌（无/无效/过期/吊销 → 401）→ 限流（→ 429）→ 接口集（越权 → 403）。未匹配到路由的地址
    也要先过令牌，免得未认证就能探出有哪些接口。
    """
    g.api_call = {"started": time.perf_counter(), "token": None, "count": None, "note": ""}
    if request.endpoint == _PHOTO_ENDPOINT:
        return None   # 签名链接在视图里自行校验签名与令牌
    connection = get_connection()
    try:
        row = verify_token(connection, _bearer_token())
    except TokenRejected as rejected:
        return error_response(401, rejected.code, rejected.message,
                              {"WWW-Authenticate": 'Bearer realm="equip-inspection-readonly-api"'})
    g.api_call["token"] = row
    limited = _rate_limit(connection, row)
    if limited is not None:
        return limited
    needed = _ENDPOINT_SET_OF.get(request.endpoint)
    _, endpoint_sets = token_scope(row)
    if needed is not None and needed not in endpoint_sets:
        return error_response(403, "scope_denied", f"本令牌未授权接口集「{needed}」（{ENDPOINT_SETS[needed]}）")
    _act_as_token(row)
    return None


def finish_api_request(response):
    """after_request：给 /api/ 下的应答加禁缓存与限流头，并写一行调用审计（成功、被拒都写）。"""
    call = g.get("api_call")
    if call is None:
        return response
    response.headers["Cache-Control"] = "no-store"
    if call.get("remaining") is not None:
        response.headers["X-RateLimit-Limit"] = str(API_RATE_LIMIT_PER_MINUTE)
        response.headers["X-RateLimit-Remaining"] = str(max(call["remaining"], 0))
    connection = get_connection()
    record_call(connection, call["token"], request.remote_addr, request.method, request.path,
                request.query_string.decode("utf-8", "replace"), response.status_code, call["count"],
                int((time.perf_counter() - call["started"]) * 1000), call["note"])
    connection.commit()
    return response


# ---------------------------------------------------------------- 参数（分页、日期范围统一规范）

def _date_param(name, default=None):
    text = request.args.get(name)
    if text is None or text == "":
        return default
    value = parse_date_or_none(text)
    if value is None:
        raise ApiError(400, "bad_param", f"参数 {name} 须为 YYYY-MM-DD 格式的日期")
    return value


def _date_range():
    """from/to（含两端，厂区日期）。都不给 = 最近 7 天；只给一端按 7 天补另一端；跨度超上限 400。"""
    today = factory_now().date()
    first, last = _date_param("from"), _date_param("to")
    if first is None and last is None:
        last = today
    if last is None:
        last = first + timedelta(days=API_DEFAULT_QUERY_DAYS - 1)
    if first is None:
        first = last - timedelta(days=API_DEFAULT_QUERY_DAYS - 1)
    if first > last:
        raise ApiError(400, "bad_param", "参数 from 不能晚于 to")
    if (last - first).days + 1 > API_MAX_QUERY_DAYS:
        raise ApiError(400, "span_too_large", f"单次查询日期跨度不能超过 {API_MAX_QUERY_DAYS} 天，请分段查询")
    return first, last


def _int_param(name, default=None, minimum=None, maximum=None):
    text = request.args.get(name)
    if text is None or text == "":
        return default
    try:
        value = int(text)
    except ValueError:
        raise ApiError(400, "bad_param", f"参数 {name} 须为整数")
    if (minimum is not None and value < minimum) or (maximum is not None and value > maximum):
        raise ApiError(400, "bad_param", f"参数 {name} 须在 {minimum} 至 {maximum} 之间")
    return value


def _choice_param(name, choices, default):
    value = request.args.get(name) or default
    if value not in choices:
        raise ApiError(400, "bad_param", f"参数 {name} 只能是 {' / '.join(choices)}")
    return value


def _paging():
    """强制分页：page 从 1 起；page_size 默认 API_DEFAULT_PAGE_SIZE，最大 API_MAX_PAGE_SIZE。返回 (页码, 每页条数)。"""
    return (_int_param("page", 1, 1, 10 ** 6),
            _int_param("page_size", API_DEFAULT_PAGE_SIZE, 1, API_MAX_PAGE_SIZE))


def _page_info(page, size, total):
    return {"page": page, "page_size": size, "total": total, "has_more": page * size < total}


def _ok(data, page=None, count=None, **extra):
    """成功应答的统一外形：{"ok": true, "data": ..., "page": {...}, "query": {...}}。"""
    body = {"ok": True, "data": data}
    if page is not None:
        body["page"] = page
    body["query"] = {key: value for key, value in request.args.items()}
    body.update(extra)
    g.api_call["count"] = count if count is not None else (len(data) if isinstance(data, list) else None)
    return jsonify(body)


# ---------------------------------------------------------------- 转 JSON 的小工具（字段白名单，不整行外泄）

def _device_brief(row, id_key="device_id"):
    return {"id": row[id_key], "code": row["code"], "name": row["name"]}


def _tally(tally):
    """一组「设备×班次」计数（inspection_status.CompletionTally）转 JSON。"""
    return {"on_time": tally.on_time, "early": tally.early, "late": tally.late, "missing": tally.missing,
            "exempt_declared": tally.exempt_declared, "exempt_backfilled": tally.exempt_backfilled,
            "exempt_device_status": tally.exempt_device_status, "concluded": tally.concluded,
            "on_time_rate": round(tally.on_time / tally.concluded, 4) if tally.concluded else None,
            "on_time_rate_text": tally.on_time_rate_text}


def _tally_details(tally):
    return [{"biz_date": str(day), "shift_key": key, "shift_name": shift_name(key), "state": state,
             "state_label": STATE_LABELS[state][0]} for day, key, state in tally.details]


def _selected_devices(connection):
    """令牌范围内的设备，再按 division / team / device_id 参数筛（按设备当前归属挑设备；统计仍按固化归属汇总）。"""
    devices = visible_devices(connection)
    division, team = request.args.get("division"), request.args.get("team")
    device_id = _int_param("device_id")
    if division:
        devices = [device for device in devices if device["division"] == division]
    if team:
        devices = [device for device in devices if (device["team"] or "") == team]
    if device_id is not None:
        devices = [device for device in devices if device["id"] == device_id]
        if not devices:
            raise ApiError(404, "not_found", "设备不存在，或不在本令牌的事业部范围内")
    return devices


def _report_body(connection, devices, first_day, last_day, now):
    """报表汇总 + 有问题设备（分页）。调的是页面同一个 build_period_report。"""
    report = build_period_report(connection, devices, first_day, last_day, now, visible_from_map(connection, devices))
    page, size = _paging()
    problems = report["problem_devices"]
    chosen = problems[(page - 1) * size: page * size]
    data = {"overall": _tally(report["overall"]),
            "by_division": [{"division": division, **_tally(tally)} for division, tally in report["by_division"]],
            "by_team": [{"division": division, "team": team, **_tally(tally)}
                        for (division, team), tally in report["by_team"]],
            "problem_devices": [{"device": _device_brief(device, "id"), "division": device["division"],
                                 "team": device["team"] or "", "late": tally.late, "missing": tally.missing,
                                 "exempt_backfilled": tally.exempt_backfilled, "details": _tally_details(tally)}
                                for device, tally in chosen],
            "notes": REPORT_NOTES}
    return report, data, _page_info(page, size, len(problems))


# ---------------------------------------------------------------- 接口：令牌自查

@api_get("/meta", None)
def meta():
    """本令牌的范围、有效期与本接口的限制参数（对接调试用）。"""
    row = g.api_token
    divisions, endpoint_sets = token_scope(row)
    return _ok({"api_version": "v1", "token": {"id": row["id"], "name": row["name"], "expires_at": row["expires_at"],
                                               "divisions": None if divisions is None else list(divisions),
                                               "endpoint_sets": sorted(endpoint_sets)},
                "limits": {"max_query_days": API_MAX_QUERY_DAYS, "default_page_size": API_DEFAULT_PAGE_SIZE,
                           "max_page_size": API_MAX_PAGE_SIZE, "rate_limit_per_minute": API_RATE_LIMIT_PER_MINUTE,
                           "photo_link_seconds": API_PHOTO_LINK_SECONDS},
                "server_time": factory_now().isoformat(timespec="seconds")})


# ---------------------------------------------------------------- 接口：报表（需求§7、§10）

_REPORT_MODES = {"daily": "day", "weekly": "week", "monthly": "month"}


@api_get("/reports/<kind>", ENDPOINT_SET_REPORTS)
def report(kind):
    """日报 / 周报 / 月报：date 为期间内任意一天（默认今天）。与「日/周/月报」页面同一计算。"""
    if kind not in _REPORT_MODES:
        raise ApiError(404, "not_found", "报表类型只有 daily / weekly / monthly")
    connection = get_connection()
    now = factory_now()
    anchor = _date_param("date", now.date())
    first_day, last_day, title = report_period(_REPORT_MODES[kind], anchor)
    _, data, page = _report_body(connection, _selected_devices(connection), first_day, last_day, now)
    data = {"period": {"kind": kind, "first_day": str(first_day), "last_day": str(last_day), "title": title}, **data}
    if kind == "monthly":
        month = inspection_month_of(anchor)
        data["period"].update(month_label=month.label, sealed=is_month_sealed(last_day, now),
                              sealed_at=month_sealed_at(month).isoformat(timespec="seconds"))
    return _ok(data, page, count=len(data["problem_devices"]))


@api_get("/stats/completion", ENDPOINT_SET_REPORTS)
def completion():
    """任意期间（受跨度上限约束）的完成情况统计：合计、按事业部、按班组，及逐台设备（分页）。"""
    connection = get_connection()
    now = factory_now()
    first_day, last_day = _date_range()
    devices = _selected_devices(connection)
    report, data, _ = _report_body(connection, devices, first_day, last_day, now)
    page, size = _paging()
    chosen = devices[(page - 1) * size: page * size]
    data.pop("problem_devices")
    data = {"period": {"first_day": str(first_day), "last_day": str(last_day)}, **data,
            "by_device": [{"device": _device_brief(device, "id"), "division": device["division"],
                           "team": device["team"] or "", **_tally(report["by_device"][device["id"]]),
                           "details": _tally_details(report["by_device"][device["id"]])} for device in chosen]}
    return _ok(data, _page_info(page, size, len(devices)), count=len(chosen))


# ---------------------------------------------------------------- 接口：点检记录明细（需求§5）

_SUBMISSION_SELECT = ("SELECT s.*, d.code, d.name, d.division AS device_division FROM submissions s "
                      "JOIN devices d ON d.id=s.device_id")


def _photo_link(name):
    """照片短时效签名链接（只在令牌带「照片链接」接口集时给）。"""
    if not name or ENDPOINT_SET_PHOTO_LINKS not in g.api_endpoint_sets:
        return None
    query, expires_at = photo_link_query(current_app.secret_key, g.api_token["id"], name)
    # 给相对路径：对方拿自己调接口用的入口地址拼上即可（经网关时主系统看不准对外的协议与端口，拼绝对地址反而会错）
    return {"path": url_for("api_v1.photo", name=name, **query), "expires_at": expires_at, "variant": "压缩副本"}


def _submission_json(row, items):
    fault_count = sum(len(item_fault_files(item)) for item in items)   # 工单 #12 第 6 条起每项最多 3 张
    data = {"id": row["id"], "device": _device_brief(row), "division": row["division"] or row["device_division"],
            "team": row["team"] or "", "biz_date": row["biz_date"], "shift_key": row["shift_key"],
            "shift_name": shift_name(row["shift_key"]), "version": row["version"], "record_state": row["record_state"],
            "source": row["source"], "timing": row["timing"], "timing_name": TIMING_NAMES.get(row["timing"], row["timing"]),
            "signer": row["signer"], "received_at": row["received_at"], "edit_reason": row["edit_reason"] or "",
            "discovered_at": row["discovered_at"] or "", "evidence_level": row["evidence_level"] or "校验中",
            "abnormal_item_count": sum(1 for item in items if item["status"] == "abnormal"),
            "photos": {"plate": bool(row["plate_file"]), "fault_count": fault_count},
            "items": [{"item_name": item["item_name"], "status": item["status"], "value": item["value"] or "",
                       "note": item["note"] or "", "has_fault_photo": bool(item["fault_file"]),
                       "fault_photo_link": _photo_link(item["fault_file"]),
                       # 工单 #12 第 6 条：第 2、3 张故障照的链接（没有则为空列表；未授权照片链接时各项为 null）
                       "extra_fault_photo_links": [_photo_link(name) for name in item_fault_files(item)[1:]]}
                      for item in items]}
    if ENDPOINT_SET_PHOTO_LINKS in g.api_endpoint_sets:
        data["photos"]["plate_link"] = _photo_link(row["plate_file"])
    return data


def _items_by_submission(connection, ids):
    result = {submission_id: [] for submission_id in ids}
    if ids:
        for item in connection.execute(f"SELECT * FROM submission_items WHERE submission_id IN "
                                       f"({','.join('?' * len(ids))}) ORDER BY id", list(ids)):
            result[item["submission_id"]].append(item)
    return result


@api_get("/submissions", ENDPOINT_SET_RECORDS)
def submissions():
    """点检记录明细（按班次归属日期 biz_date 筛）。默认只给每班当前版；versions=all 连同被取代的旧版一起给。"""
    connection = get_connection()
    first_day, last_day = _date_range()
    clause, args = record_scope_sql("COALESCE(s.division, d.division)", "s.device_id")
    sql = f" WHERE s.biz_date BETWEEN ? AND ?{clause}"
    args = (str(first_day), str(last_day)) + args
    if _choice_param("versions", ("current", "all"), "current") == "current":
        sql += " AND s.record_state='current'"
    device_id = _int_param("device_id")
    if device_id is not None:
        sql, args = sql + " AND s.device_id=?", args + (device_id,)
    if request.args.get("division"):
        sql, args = sql + " AND COALESCE(s.division, d.division)=?", args + (request.args["division"],)
    if request.args.get("team"):
        sql, args = sql + " AND COALESCE(s.team, d.team, '')=?", args + (request.args["team"],)
    shift = request.args.get("shift")
    if shift:
        sql, args = sql + " AND s.shift_key=?", args + (_choice_param("shift", ("night", "early", "mid"), shift),)
    if request.args.get("abnormal_only") == "1":
        sql += " AND EXISTS (SELECT 1 FROM submission_items i WHERE i.submission_id=s.id AND i.status='abnormal')"
    page, size = _paging()
    total = connection.execute(f"SELECT COUNT(*) AS n FROM submissions s JOIN devices d ON d.id=s.device_id{sql}",
                               args).fetchone()["n"]
    rows = connection.execute(f"{_SUBMISSION_SELECT}{sql} ORDER BY s.biz_date DESC, s.received_at DESC, s.id DESC "
                              f"LIMIT ? OFFSET ?", args + (size, (page - 1) * size)).fetchall()
    items = _items_by_submission(connection, [row["id"] for row in rows])
    return _ok([_submission_json(row, items[row["id"]]) for row in rows], _page_info(page, size, total))


@api_get("/submissions/<int:submission_id>", ENDPOINT_SET_RECORDS)
def submission_detail(submission_id):
    """一条记录的明细 + 同班各版本概况 + 后台更正/期后修订留痕（原值/新值/更正人/原因，需求§5）。"""
    connection = get_connection()
    clause, args = record_scope_sql("COALESCE(s.division, d.division)", "s.device_id")
    row = connection.execute(f"{_SUBMISSION_SELECT} WHERE s.id=?{clause}", (submission_id,) + args).fetchone()
    if row is None:
        raise ApiError(404, "not_found", "记录不存在，或不在本令牌的事业部范围内")
    items = _items_by_submission(connection, [submission_id])[submission_id]
    key = (row["device_id"], row["biz_date"], row["shift_key"])
    versions = [{"id": version["id"], "version": version["version"], "record_state": version["record_state"],
                 "source": version["source"], "signer": version["signer"], "received_at": version["received_at"]}
                for version in connection.execute("SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND "
                                                  "shift_key=? ORDER BY version, id", key)]
    corrections = [{"kind": item["kind"], "corrector": item["corrector"], "reason": item["reason"],
                    "corrected_at": item["corrected_at"], "changes": (item["changes"] or "").splitlines()}
                   for item in connection.execute("SELECT * FROM record_corrections WHERE device_id=? AND biz_date=? "
                                                  "AND shift_key=? ORDER BY id", key)]
    return _ok({**_submission_json(row, items), "versions": versions, "corrections": corrections}, count=1)


# ---------------------------------------------------------------- 接口：清单（异常事件、标红、免检与事后补报）

@api_get("/abnormal-events", ENDPOINT_SET_LISTS)
def abnormal_events():
    """异常事件清单（需求§4）：与期间有交集的事件。默认不含误报作废（与导出、统计口径一致，工单 #4 第 6 条①）。"""
    from main.views_review import visible_event_rows   # 延迟导入：页面模块较重，只在用到时加载
    connection = get_connection()
    now = factory_now()
    first_day, last_day = _date_range()
    device_id = _int_param("device_id")
    state = _choice_param("state", ("all", "open", "closed"), "all")
    rows = visible_event_rows(connection, device_ids=[device_id] if device_id is not None else None,
                              first_day=first_day, last_day=last_day,
                              include_voided=request.args.get("include_voided") == "1")
    if state != "all":
        rows = [row for row in rows if row["state"] == state]
    page, size = _paging()
    chosen = rows[(page - 1) * size: page * size]
    data = [{"id": row["id"], "device": _device_brief(row), "division": row["division"], "team": row["team"] or "",
             "item_name": row["item_name"], "opened_at": row["opened_at"], "last_seen_at": row["last_seen_at"],
             "closed_at": row["closed_at"], "duration_minutes": row["duration_minutes"],
             "duration_text": row["duration_text"], "state": row["state"], "state_text": row["state_text"],
             "close_mode": row["close_mode"] or "", "void_state": row["void_state"], "erp_no": row["erp_no"],
             "exempt_shifts": event_exempt_shift_count(connection, row, now)} for row in chosen]
    return _ok(data, _page_info(page, size, len(rows)))


@api_get("/flags", ENDPOINT_SET_LISTS)
def flags():
    """标红清单（需求§2）：默认只给待复核的（state=pending）；按标红时刻的日期筛。"""
    from main.views_review import FLAG_SELECT, flag_scope
    from main.flag_review import risk_of, stage_text
    connection = get_connection()
    first_day, last_day = _date_range()
    clause, args = flag_scope()
    sql = f" WHERE substr(f.created_at, 1, 10) BETWEEN ? AND ?{clause}"
    args = (str(first_day), str(last_day)) + args
    state = _choice_param("state", ("pending", "reviewed", "all"), "pending")
    if state != "all":
        sql += " AND f.reviewed_at IS NULL" if state == "pending" else " AND f.reviewed_at IS NOT NULL"
    device_id = _int_param("device_id")
    if device_id is not None:
        sql, args = sql + " AND f.device_id=?", args + (device_id,)
    page, size = _paging()
    total = connection.execute(f"SELECT COUNT(*) AS n FROM ({FLAG_SELECT}{sql})", args).fetchone()["n"]
    rows = connection.execute(f"{FLAG_SELECT}{sql} ORDER BY f.created_at DESC, f.id DESC LIMIT ? OFFSET ?",
                              args + (size, (page - 1) * size)).fetchall()
    data = [{"id": row["id"], "device": _device_brief(row), "division": row["division"],
             "submission_id": row["submission_id"], "kind": row["kind"], "detail": row["detail"] or "",
             "created_at": row["created_at"], "reviewed_at": row["reviewed_at"], "reviewer": row["reviewer"],
             "review_note": row["review_note"], "dispute_hold": bool(row["dispute_hold"]),
             # 工单 #11 第 3 条：风险等级与复核阶段（高危须设备部门终核才闭环，事业部初核意见单列）
             "risk": risk_of(row), "review_stage": stage_text(row), "staff_reviewed_at": row["staff_reviewed_at"],
             "staff_reviewer": row["staff_reviewer"], "staff_review_note": row["staff_review_note"]} for row in rows]
    return _ok(data, _page_info(page, size, total))


_EXCEPTION_SOURCES = {"on_shift": ("采集端申报", "后台申报"), "backfill": ("事后补报",)}


@api_get("/exceptions", ENDPOINT_SET_LISTS)
def exceptions():
    """班次例外（免检）清单（需求§8②）：当班申报与事后补报分开标注（工单 #4 第 3 条①）。按班次归属日期筛。
    批量免检被提前终止撤销的班次（工单 #11 第 4 条）已不是免检，不列出；批量申报的带批次号。"""
    connection = get_connection()
    first_day, last_day = _date_range()
    clause, args = record_scope_sql("COALESCE(e.division, d.division)", "e.device_id")
    sql = f" WHERE e.biz_date BETWEEN ? AND ? AND e.revoked_at IS NULL{clause}"
    args = (str(first_day), str(last_day)) + args
    source = _choice_param("source", ("all", "on_shift", "backfill"), "all")
    if source != "all":
        marks = _EXCEPTION_SOURCES[source]
        if source == "on_shift":   # 旧数据来源为空的按后台申报算（与 inspection_status 同一兜底）
            sql += f" AND COALESCE(e.source, '后台申报') IN ({','.join('?' * len(marks))})"
        else:
            sql += f" AND e.source IN ({','.join('?' * len(marks))})"
        args += marks
    device_id = _int_param("device_id")
    if device_id is not None:
        sql, args = sql + " AND e.device_id=?", args + (device_id,)
    base = "FROM shift_exceptions e JOIN devices d ON d.id=e.device_id"
    page, size = _paging()
    total = connection.execute(f"SELECT COUNT(*) AS n {base}{sql}", args).fetchone()["n"]
    rows = connection.execute(f"SELECT e.*, d.code, d.name, COALESCE(e.division, d.division) AS owner_division {base}"
                              f"{sql} ORDER BY e.biz_date DESC, e.declared_at DESC, e.id DESC LIMIT ? OFFSET ?",
                              args + (size, (page - 1) * size)).fetchall()
    data = [{"id": row["id"], "device": _device_brief(row), "division": row["owner_division"], "team": row["team"] or "",
             "biz_date": row["biz_date"], "shift_key": row["shift_key"], "shift_name": shift_name(row["shift_key"]),
             "reason": row["reason"] or "", "declarer": row["declarer"], "declared_at": row["declared_at"],
             "source": row["source"] or "后台申报", "backfilled": row["source"] == "事后补报",
             "batch_id": row["batch_id"]} for row in rows]
    return _ok(data, _page_info(page, size, total))


@api_get("/exceptions/backfill-statistics", ENDPOINT_SET_LISTS)
def backfill_stats():
    """某点检月的事后补报次数：按设备（分页）、按事业部/班组，及触发通知的阈值（工单 #4 第 3 条③）。"""
    connection = get_connection()
    month = inspection_month_of(_date_param("date", factory_now().date()))
    devices = {device["id"]: device for device in visible_devices(connection)}
    by_device, by_group = backfill_statistics(connection, list(devices), month)
    ranked = sorted(by_device.items(), key=lambda pair: (-pair[1], devices[pair[0]]["code"]))
    page, size = _paging()
    data = {"month_label": month.label, "threshold": BACKFILL_ALERT_THRESHOLD,
            "by_group": [{"division": division, "team": team, "count": count}
                         for (division, team), count in sorted(by_group.items())],
            "by_device": [{"device": _device_brief(devices[device_id], "id"), "count": count,
                           "over_threshold": count >= BACKFILL_ALERT_THRESHOLD}
                          for device_id, count in ranked[(page - 1) * size: page * size]]}
    return _ok(data, _page_info(page, size, len(ranked)), count=len(data["by_device"]))


@api_get("/device-status-periods", ENDPOINT_SET_LISTS)
def device_status_periods():
    """设备状态类免检（闲置/封存/停运，需求§8①）：与期间有交集的状态区间。"""
    connection = get_connection()
    first_day, last_day = _date_range()
    clause, args = division_scope_sql("d.division")
    base = (f"FROM device_status_periods p JOIN devices d ON d.id=p.device_id WHERE p.first_day <= ? "
            f"AND (p.last_day IS NULL OR p.last_day >= ?){clause}")
    args = (str(last_day), str(first_day)) + args
    page, size = _paging()
    total = connection.execute(f"SELECT COUNT(*) AS n {base}", args).fetchone()["n"]
    rows = connection.execute(f"SELECT p.*, d.code, d.name, d.division {base} ORDER BY p.first_day DESC, p.id DESC "
                              f"LIMIT ? OFFSET ?", args + (size, (page - 1) * size)).fetchall()
    data = [{"id": row["id"], "device": _device_brief(row), "division": row["division"], "status": row["status"],
             "first_day": row["first_day"], "last_day": row["last_day"], "set_by": row["set_by"],
             "set_at": row["set_at"], "note": row["note"] or ""} for row in rows]
    return _ok(data, _page_info(page, size, total))


# ---------------------------------------------------------------- 接口：基础数据

@api_get("/devices", ENDPOINT_SET_MASTER)
def devices():
    """设备名单（令牌范围内）。不含二维码令牌；status / shift_plan 为今天的状态与应检班次。"""
    connection = get_connection()
    rows = _selected_devices(connection)
    if request.args.get("include_retired") != "1":
        rows = [row for row in rows if not row["retired_at"]]
    page, size = _paging()
    chosen = rows[(page - 1) * size: page * size]
    today = factory_now().date()
    ledger = ShiftLedger(connection, chosen, today, today)
    templates = {row["id"]: row["name"] for row in connection.execute("SELECT id, name FROM templates")}
    data = [{"id": row["id"], "code": row["code"], "name": row["name"], "division": row["division"],
             "team": row["team"] or "", "category": row["category"] or "",
             "template": templates.get(row["template_id"], ""), "status": ledger.device_status_on(row["id"], today),
             "shift_plan": [{"shift_key": key, "shift_name": shift_name(key)}
                            for key in ledger.shift_plan_on(row["id"], today).split(",") if key],
             "created_at": row["created_at"], "retired_at": row["retired_at"]} for row in chosen]
    return _ok(data, _page_info(page, size, len(rows)))


@api_get("/teams", ENDPOINT_SET_MASTER)
def teams():
    """班组（令牌范围内）：只是分组统计维度，不含成员名单（需求§9）。"""
    connection = get_connection()
    clause, args = division_scope_sql("t.division")
    base = f"FROM teams t WHERE 1=1{clause}"
    page, size = _paging()
    total = connection.execute(f"SELECT COUNT(*) AS n {base}", args).fetchone()["n"]
    rows = connection.execute(
        f"SELECT t.*, (SELECT COUNT(*) FROM devices d WHERE d.team=t.name AND d.division=t.division "
        f"AND d.retired_at IS NULL) AS device_count {base} ORDER BY t.division, t.name LIMIT ? OFFSET ?",
        args + (size, (page - 1) * size)).fetchall()
    data = [{"id": row["id"], "name": row["name"], "division": row["division"], "leader": row["leader"] or "",
             "device_count": row["device_count"]} for row in rows]
    return _ok(data, _page_info(page, size, total))


# ---------------------------------------------------------------- 接口：通知拉取（工单 #5 第 2 条）
#
# 通知流 = 四个来源按发生时刻合并：
#   notice 系统内通知表（事后补报超限等）    发生=生成时刻  未处理=未标已处理
#   flag   事后校验标红（需求§2）           发生=标红时刻  未处理=未复核
#   missed 冻结的漏检结论（需求§7）          发生=冻结时刻  未处理=仍是漏检（被逾期补填/事后补报改记即算已处理）
#   queue  后台任务失败待重试（工单 #2）      发生=失败时刻  只列当前仍失败的；只有全厂范围的令牌能看到
# 排序键 = (发生时刻取整到秒, 来源序号, 行号)，严格递增、不重不漏；游标就是上一页最后一条的排序键（base64）。
# 外部系统保存 next_cursor，下次带 after=<游标> 拉增量。API 只读，不改系统内的「已处理」状态。

_FEED_SOURCES = ("notice", "flag", "missed", "queue")
_FEED_RANK = {source: rank for rank, source in enumerate(_FEED_SOURCES, start=1)}
_RANK_AFTER_ALL = len(_FEED_SOURCES) + 1   # 「这一秒的所有来源都已读完」用的哨兵序号


def _encode_cursor(moment_utc, rank, row_id):
    raw = json.dumps([moment_utc.isoformat(timespec="seconds"), rank, row_id]).encode("ascii")
    return base64.urlsafe_b64encode(raw).decode("ascii").rstrip("=")


def _decode_cursor(text):
    try:
        moment, rank, row_id = json.loads(base64.urlsafe_b64decode(text + "=" * (-len(text) % 4)))
        return datetime.fromisoformat(moment).astimezone(timezone.utc), int(rank), int(row_id)
    except (ValueError, TypeError):
        raise ApiError(400, "bad_param", "参数 after 不是本接口给出的游标")


def _factory_text(moment):
    """厂区时刻文本（与 now_text 同格式，可与库里的时刻字符串直接比较）。"""
    return moment.astimezone(FACTORY_TIMEZONE).isoformat(timespec="seconds")


def _queue_text(moment):
    """任务队列的时刻文本格式（UTC 毫秒，见 common/task_queue.py）。"""
    return moment.astimezone(timezone.utc).isoformat(timespec="milliseconds")


def _feed_window_sql(column, rank, to_text, lower, cursor, upper):
    """某个来源的时间窗口条件：发生时刻 ≥ lower、< upper，且排在游标之后（见上方排序键说明）。"""
    sql, args = f" AND {column} >= ? AND {column} < ?", [to_text(lower), to_text(upper)]
    if cursor is not None:
        moment, cursor_rank, cursor_id = cursor
        same_second_start, next_second = to_text(moment), to_text(moment + timedelta(seconds=1))
        if rank > cursor_rank:
            sql += f" AND {column} >= ?"
            args.append(same_second_start)
        elif rank == cursor_rank:
            sql += f" AND ({column} >= ? OR ({column} >= ? AND {column} < ? AND {{id}} > ?))"
            args += [next_second, same_second_start, next_second, cursor_id]
        else:
            sql += f" AND {column} >= ?"
            args.append(next_second)
    return sql, args


def _feed_item(source, row_id, moment_text, **fields):
    moment = datetime.fromisoformat(moment_text)
    key_moment = moment.astimezone(timezone.utc).replace(microsecond=0)
    item = {"id": f"{source}-{row_id}", "source": source, "occurred_at": _factory_text(moment), **fields}
    item["_key"] = (key_moment, _FEED_RANK[source], row_id)
    return item


def _feed_rows(connection, sources, open_only, lower, cursor, upper, limit):
    """各来源各取排在游标后的前 limit 条，合并排序。"""
    items = []
    if "notice" in sources:
        clause, scope_args = division_scope_sql("n.division")
        window, window_args = _feed_window_sql("n.created_at", _FEED_RANK["notice"], _factory_text, lower, cursor, upper)
        window = window.replace("{id}", "n.id")
        sql = (f"SELECT n.*, d.code, d.name FROM notifications n LEFT JOIN devices d ON d.id=n.device_id "
               f"WHERE 1=1{clause}{window}{' AND n.handled_at IS NULL' if open_only else ''} "
               f"ORDER BY n.created_at, n.id LIMIT ?")
        for row in connection.execute(sql, list(scope_args) + window_args + [limit]):
            items.append(_feed_item(
                "notice", row["id"], row["created_at"], kind=row["kind"], division=row["division"],
                device=_device_brief(row) if row["device_id"] else None, title=row["title"], detail=row["detail"] or "",
                status="handled" if row["handled_at"] else "open", handled_at=row["handled_at"],
                handled_by=row["handled_by"], handle_note=row["handle_note"]))
    if "flag" in sources:
        from main.views_review import FLAG_SELECT, flag_scope
        from main.flag_review import risk_of
        clause, scope_args = flag_scope()
        window, window_args = _feed_window_sql("f.created_at", _FEED_RANK["flag"], _factory_text, lower, cursor, upper)
        window = window.replace("{id}", "f.id")
        sql = (f"{FLAG_SELECT} WHERE f.created_at IS NOT NULL{clause}{window}"
               f"{' AND f.reviewed_at IS NULL' if open_only else ''} ORDER BY f.created_at, f.id LIMIT ?")
        for row in connection.execute(sql, list(scope_args) + window_args + [limit]):
            items.append(_feed_item(
                "flag", row["id"], row["created_at"], kind="标红", division=row["division"], device=_device_brief(row),
                title=f"{row['code']} {row['name'] or ''} 标红：{row['kind']}", detail=row["detail"] or "",
                risk=risk_of(row),   # 工单 #11 第 3 条
                status="handled" if row["reviewed_at"] else "open", handled_at=row["reviewed_at"],
                handled_by=row["reviewer"], handle_note=row["review_note"], submission_id=row["submission_id"]))
    if "missed" in sources:
        clause, scope_args = record_scope_sql("v.division", "v.device_id")
        window, window_args = _feed_window_sql("v.frozen_at", _FEED_RANK["missed"], _factory_text, lower, cursor, upper)
        window = window.replace("{id}", "v.id")
        sql = (f"SELECT v.*, d.code, d.name FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id "
               f"WHERE 1=1{clause}{window}{" AND v.state='missing'" if open_only else ''} "
               f"ORDER BY v.frozen_at, v.id LIMIT ?")
        for row in connection.execute(sql, list(scope_args) + window_args + [limit]):
            overturned = row["state"] != "missing"
            items.append(_feed_item(
                "missed", row["id"], row["frozen_at"], kind="漏检", division=row["division"], device=_device_brief(row),
                title=f"{row['code']} {row['name'] or ''} {row['biz_date']} {shift_name(row['shift_key'])} 漏检",
                detail=(f"已改记为「{row['overturned_to']}」：{row['overturn_detail'] or ''}" if overturned
                        else "本班结束 + 迟交护栏后仍无有效提交，已冻结判定漏检"),
                status="handled" if overturned else "open", handled_at=row["overturned_at"], handled_by=None,
                handle_note=row["overturned_to"], biz_date=row["biz_date"], shift_key=row["shift_key"]))
    if "queue" in sources and scope_divisions() is None:
        window, window_args = _feed_window_sql("finished_at", _FEED_RANK["queue"], _queue_text, lower, cursor, upper)
        window = window.replace("{id}", "id")
        sql = f"SELECT * FROM task_queue WHERE state=?{window} ORDER BY finished_at, id LIMIT ?"
        for row in connection.execute(sql, [STATE_FAILED] + window_args + [limit]):
            # 失败原因（last_error）可能含服务器内部路径，不对外给；到系统内「队列」页看
            items.append(_feed_item(
                "queue", row["id"], row["finished_at"], kind="队列告警", division=None, device=None,
                title=f"后台任务失败待重试：{row['kind']} {row['subject']}",
                detail=f"已连续失败 {row['attempts']} 次，自动重试已停止，请到主系统「队列」页查看原因并重试",
                status="open", handled_at=None, handled_by=None, handle_note=None))
    items.sort(key=lambda item: item["_key"])
    return items


@api_get("/notifications", ENDPOINT_SET_NOTIFICATIONS)
def notifications():
    """通知拉取。两种用法（可组合）：
      - 按时间：from/to（厂区日期，受跨度上限约束），从最早的开始给，用 next_cursor 翻页；
      - 增量：after=<上次的 next_cursor>，只给之后新发生的；一次最多往后看 API_MAX_QUERY_DAYS 天，
        这段没有了而现在还没到，就返回空页 + 推进过这段的 next_cursor（has_more=true），照常带它再拉即可。
    state=open 只给系统内尚未处理的；sources=notice,flag,missed,queue 选来源（默认全部）。
    """
    connection = get_connection()
    now = factory_now()
    after = request.args.get("after")
    cursor = _decode_cursor(after) if after else None
    if cursor is not None and not request.args.get("from"):
        lower = cursor[0]
        last = _date_param("to")
        upper = min(now + timedelta(seconds=1), cursor[0] + timedelta(days=API_MAX_QUERY_DAYS))
        if last is not None:
            upper = min(upper, datetime.combine(last + timedelta(days=1), datetime.min.time(), FACTORY_TIMEZONE))
    else:
        first_day, last_day = _date_range()
        lower = datetime.combine(first_day, datetime.min.time(), FACTORY_TIMEZONE)
        upper = datetime.combine(last_day + timedelta(days=1), datetime.min.time(), FACTORY_TIMEZONE)
    sources_text = request.args.get("sources") or ",".join(_FEED_SOURCES)
    sources = {source.strip() for source in sources_text.split(",") if source.strip()}
    if not sources or not sources <= set(_FEED_SOURCES):
        raise ApiError(400, "bad_param", f"参数 sources 只能取 {','.join(_FEED_SOURCES)} 中的若干个")
    open_only = _choice_param("state", ("all", "open"), "all") == "open"
    size = _int_param("page_size", API_DEFAULT_PAGE_SIZE, 1, API_MAX_PAGE_SIZE)
    items = _feed_rows(connection, sources, open_only, lower, cursor, upper, size + 1)
    has_more, items = len(items) > size, items[:size]
    if items:
        next_cursor = _encode_cursor(*items[-1]["_key"])
    elif cursor is not None and upper <= now:
        # 增量模式下这段窗口里没有了、但窗口没到现在：把游标推进到窗口末尾，下次从那里接着看
        next_cursor, has_more = _encode_cursor(upper.astimezone(timezone.utc) - timedelta(seconds=1),
                                               _RANK_AFTER_ALL, 0), True
    else:
        next_cursor = after
    for item in items:
        item["cursor"] = _encode_cursor(*item.pop("_key"))
    return _ok(items, {"page_size": size, "has_more": has_more, "next_cursor": next_cursor})


@api_get("/alerts/current", ENDPOINT_SET_NOTIFICATIONS)
def current_alerts():
    """当前告警状态（不是事件流）：后台队列积压/失败、照片盘水位。涉及全厂运维状态，只给全厂范围的令牌。"""
    if scope_divisions() is not None:
        raise ApiError(403, "scope_denied", "当前告警涉及全厂运维状态，只有全厂范围的令牌可取")
    from main.views_monitoring import QUEUE_BACKLOG_ALERT_SECONDS
    stats = queue_stats(get_connection(), failed_limit=0)
    disk = photo_store.disk_status()
    return _ok({"queue": {"waiting": stats["waiting"], "failed": stats["counts"][STATE_FAILED],
                          "oldest_wait_seconds": stats["oldest_wait_seconds"],
                          "backlog_alert": stats["oldest_wait_seconds"] > QUEUE_BACKLOG_ALERT_SECONDS,
                          "backlog_alert_seconds": QUEUE_BACKLOG_ALERT_SECONDS},
                "disk": {"percent": disk["percent"], "threshold": disk["threshold"], "alert": disk["alert"]},
                "checked_at": factory_now().isoformat(timespec="seconds")}, count=1)


# ---------------------------------------------------------------- 照片短时效签名链接（工单 #5 第 6 条）

@api_pages.route("/photos/<name>", methods=["GET"])
def photo(name):
    """打开签名链接：校验签名与到期 → 令牌仍有效且带「照片链接」接口集 → 照片在令牌事业部范围内 → 给压缩副本。

    永不给原图：副本还没生成（照片处理排队中）时返回 409 让对方稍后再取，不退回原图。
    """
    expires = request.args.get("e", type=int)
    token_id = request.args.get("t", type=int)
    if (not _PHOTO_NAME_PATTERN.match(name) or expires is None or token_id is None
            or not check_photo_signature(current_app.secret_key, token_id, name, expires, request.args.get("s"))):
        return error_response(403, "link_invalid", "照片链接无效或已过期，请重新调接口取新链接")
    connection = get_connection()
    row = find_usable_token(connection, token_id)
    if row is None:
        return error_response(403, "link_invalid", "签发该链接的令牌已吊销或过期")
    g.api_call["token"] = row
    limited = _rate_limit(connection, row)
    if limited is not None:
        return limited
    _, endpoint_sets = token_scope(row)
    if ENDPOINT_SET_PHOTO_LINKS not in endpoint_sets:
        return error_response(403, "scope_denied", "签发该链接的令牌已无「照片链接」接口集")
    _act_as_token(row)
    clause, args = record_scope_sql("COALESCE(s.division, d.division)", "s.device_id")
    owner = connection.execute(
        f"SELECT s.id FROM submissions s JOIN devices d ON d.id=s.device_id WHERE (s.plate_file=? OR s.id IN "
        f"(SELECT submission_id FROM submission_items WHERE {FAULT_FILE_MATCH_SQL})){clause} LIMIT 1",
        (name, name, name) + args).fetchone()   # 故障照含第 2、3 张（工单 #12 第 6 条）
    if owner is None:
        return error_response(404, "not_found", "照片不存在，或不在本令牌的事业部范围内")
    stored = connection.execute("SELECT * FROM photo_files WHERE name=?", (name,)).fetchone()
    if stored is None:
        return error_response(404, "not_found", "照片不存在")
    if stored["format_pending_review"]:
        return error_response(422, "photo_format_pending_review",
                              "照片格式无法解码，已原样保存待人工核查，没有压缩副本（API 不提供原图）")
    work = photo_store.work_path(stored["partition"], name)
    if stored["work_purged_at"] or not os.path.isfile(work):
        if stored["work_purged_at"]:
            return error_response(410, "photo_purged", "照片压缩副本已过保留期清理")
        return error_response(409, "photo_processing", "照片压缩副本还在生成，请稍后重试（API 不提供原图）")
    g.api_call["count"] = 1
    return send_file(work, mimetype=_WORK_COPY_MIME)
