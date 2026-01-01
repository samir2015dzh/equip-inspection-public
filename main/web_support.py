# -*- coding: utf-8 -*-
"""主系统网页层的公共支撑：登录态、权限检查、事业部范围过滤、CSRF 防护、请求内数据库连接。

在双端架构里的位置：主系统（内网）所有页面都经过这里。需求「其他已讨论要点·权限」规定
事业部设备员只看、只改本事业部设备——v0 只在少数页面过滤了事业部，记录、照片、矩阵、导出等页面
都能看到别的事业部，写操作也不查角色。本模块把「能不能做」「能看哪些设备」集中成几个函数，
视图里统一调用，避免每个页面各写一套。

当前账号从哪来（工单 #3）：优先取 Authelia 网关传来的身份并按映射表定角色/事业部（main/identity.py）；
只有开启了应急登录（默认关闭）时，才认内置账号的登录会话。事业部设备员可兼管多个事业部，
所以「范围」是一组事业部（scope_divisions），不是一个。
"""
import secrets
from datetime import date
from functools import wraps

from flask import abort, g, request, session

from main import database
from main.accounts import ROLE_DIVISION_STAFF, find_active_account, role_has
from main.identity import (SOURCE_GATEWAY, account_from_local, account_from_mapping, describe,
                           emergency_login_enabled, find_mapping, trusted_gateway_user)

CSRF_SESSION_KEY = "csrf_token"
CSRF_FORM_FIELD = "csrf_token"


def get_connection():
    """本次请求专用的数据库连接（请求结束时由 app.teardown 关闭）。"""
    if "connection" not in g:
        g.connection = database.connect()
    return g.connection


def close_connection(_error=None):
    connection = g.pop("connection", None)
    if connection is not None:
        connection.close()


def load_current_account():
    """确定本次请求的当前账号，放进 g.account（无权访问时为 None），并在 g 里记下认证情况供拦截页使用。

    1. 网关身份（Remote-User，且网关口令相符）：按映射表授权。映射不存在或已停用 → 不给账号（无权限页）。
       同一会话里第一次见到这个身份时写一条留痕「认证登录」（含映射结果），之后的请求不重复写；
       会话里原先是别的身份（换人登录）则先清空会话，防止沿用上一人的会话数据。
    2. 没有网关身份、且开启了应急登录：认内置账号的登录会话；每个请求都重新查库，账号被停用立即生效。
    """
    g.account = None
    g.gateway_user = trusted_gateway_user(request.headers)
    g.mapping_problem = ""
    connection = get_connection()
    if g.gateway_user:
        if session.get("identity") != g.gateway_user:
            session.clear()
            session["identity"] = g.gateway_user
        mapping = find_mapping(connection, g.gateway_user)
        granted = mapping is not None and mapping["active"]
        if not session.get("identity_audited"):
            database.record_audit(connection, g.gateway_user, "认证登录",
                                  f"经统一认证（Authelia）登录；映射：{describe(mapping)}；"
                                  f"{'放行' if granted else '拒绝（只给无权限页）'}")
            connection.commit()
            session["identity_audited"] = True
        if granted:
            g.account = account_from_mapping(mapping, SOURCE_GATEWAY)
        else:
            g.mapping_problem = "未开通" if mapping is None else "已停用"
        return g.account
    if emergency_login_enabled() and session.get("username"):
        row = find_active_account(connection, session["username"])
        g.account = account_from_local(row) if row else None
    return g.account


def current_username():
    """当前登录账号名（写留痕用）。"""
    return g.account["username"]


def can(permission):
    """当前账号是否拥有某项权限（模板里也用它决定显示哪些按钮）。"""
    account = g.get("account")
    return bool(account) and role_has(account["role"], permission)


def require_permission(permission):
    """视图装饰器：没有权限直接 403。"""
    def decorator(view):
        @wraps(view)
        def wrapper(*args, **kwargs):
            if not can(permission):
                abort(403)
            return view(*args, **kwargs)
        return wrapper
    return decorator


def scope_divisions():
    """当前账号的事业部范围：事业部设备员返回其负责的事业部元组（可多个）；设备部门/管理员返回 None（全部）。"""
    account = g.get("account")
    if account and account["role"] == ROLE_DIVISION_STAFF:
        return account["divisions"]
    return None


def scope_label():
    """范围的文字说明（导出文件名等用）：全厂，或「甲事业部、乙事业部」。"""
    divisions = scope_divisions()
    return "全厂" if divisions is None else "、".join(divisions)


def division_scope_sql(column):
    """按当前范围过滤事业部的 SQL 片段与参数：(" AND column IN (?,?)", (...)) ；看全部时为 ("", ())。

    设备员的事业部元组不会为空（映射规则保证至少一个）；万一为空，IN () 写成恒假条件，什么都看不到。
    """
    divisions = scope_divisions()
    if divisions is None:
        return "", ()
    if not divisions:
        return " AND 1=0", ()
    return f" AND {column} IN ({','.join('?' * len(divisions))})", tuple(divisions)


def visible_devices(connection, extra_where="", args=()):
    """当前账号可见的设备（按事业部、编号排序）。"""
    clause, params = division_scope_sql("division")
    if extra_where:
        clause += f" AND ({extra_where})"
        params += tuple(args)
    return connection.execute(f"SELECT * FROM devices WHERE 1=1{clause} ORDER BY division, code", params).fetchall()


def device_in_scope_or_404(connection, device_id):
    """取一台设备并确认在当前账号范围内；不在范围内与不存在一样返回 404，不泄露其他事业部的设备是否存在。"""
    device = connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
    divisions = scope_divisions()
    if device is None or (divisions is not None and device["division"] not in divisions):
        abort(404)
    return device


def record_scope_sql(division_column, device_column):
    """点检记录、异常事件等「生成时固化了归属」的数据按记录归属过滤（工单 #4 第 8 条）：

    设备员看得到：固化归属在本人事业部范围内的记录；或该设备已由管理员授权本事业部查看调拨前历史。
    设备调拨后，调拨前的记录仍归原事业部（原事业部设备员照样能查），新事业部默认只看调拨之后的。
    返回 (SQL 片段, 参数)；看全部时为 ("", ())。
    """
    divisions = scope_divisions()
    if divisions is None:
        return "", ()
    if not divisions:
        return " AND 1=0", ()
    marks = ",".join("?" * len(divisions))
    return (f" AND ({division_column} IN ({marks}) OR EXISTS (SELECT 1 FROM device_history_grants g "
            f"WHERE g.device_id={device_column} AND g.revoked_at IS NULL AND g.division IN ({marks})))",
            tuple(divisions) * 2)


def visible_from_map(connection, devices):
    """{设备 id: 最早可见日期}：设备员看调拨进本事业部的设备，默认只看调拨日之后（工单 #4 第 8 条）；
    管理员授权了历史可见的、或设备部门/管理员，不受限（不在返回值里）。"""
    divisions = scope_divisions()
    if divisions is None:
        return {}
    result = {}
    for device in devices:
        transfer = connection.execute(
            f"SELECT transferred_at FROM device_transfers WHERE device_id=? AND to_division IN "
            f"({','.join('?' * len(divisions))}) AND (from_division IS NULL OR from_division NOT IN "
            f"({','.join('?' * len(divisions))})) ORDER BY id DESC LIMIT 1",
            (device["id"],) + tuple(divisions) * 2).fetchone()
        if transfer is None:
            continue
        granted = connection.execute(
            f"SELECT 1 FROM device_history_grants WHERE device_id=? AND revoked_at IS NULL AND division IN "
            f"({','.join('?' * len(divisions))})", (device["id"],) + tuple(divisions)).fetchone()
        if not granted:
            result[device["id"]] = date.fromisoformat(transfer["transferred_at"][:10])
    return result


def division_allowed(division):
    """当前账号能否操作某事业部的数据（新增设备、建班组时检查）。"""
    divisions = scope_divisions()
    return divisions is None or division in divisions


def safe_back_url(target, fallback):
    """只允许站内相对路径作为跳转目标（以 / 开头且不是 //），防止被借来跳到外部网址。"""
    if target and target.startswith("/") and not target.startswith("//") and "\\" not in target:
        return target
    return fallback


# ---------------------------------------------------------------- CSRF 防护

def csrf_token():
    """每个登录会话一个随机令牌，所有 POST 表单必须带回（模板里写 {{ csrf_field() }}）。"""
    token = session.get(CSRF_SESSION_KEY)
    if not token:
        token = secrets.token_urlsafe(32)
        session[CSRF_SESSION_KEY] = token
    return token


def check_csrf():
    """POST 请求校验 CSRF 令牌，不符直接 400。防止别的网页借已登录的浏览器替设备员提交操作。"""
    if request.method != "POST":
        return
    sent = request.form.get(CSRF_FORM_FIELD, "")
    expected = session.get(CSRF_SESSION_KEY, "")
    if not expected or not secrets.compare_digest(sent, expected):
        abort(400, description="页面已过期或来源不明，请刷新页面后重试。")
