# -*- coding: utf-8 -*-
"""主系统（内网）网页应用入口。

在双端架构里的位置：
    手机 ─扫码→ 采集端（外网，collector/）─摆渡包→ 模拟摆渡（ferry/）─→ 【主系统（内网，本目录）】
主系统负责：设备/模板/班组/应检班次维护、摆渡包导入与事后校验、漏检监管、异常事件、标红复核、
点检月矩阵与周/月报表、点检月汇总包，并把采集端需要的配置打包反向下发。

本文件只做装配：建应用、配会话与安全选项、注册各页面模块。业务逻辑在：
  ferry_import.py 导入与事后校验 / inspection_status.py 应检判定 / reporting.py 矩阵与汇总包 /
  device_registry.py 设备与班次维护 / config_publish.py 配置下发 / accounts.py 账号与权限 /
  photo_store.py 照片存储与轮换 / fingerprint_store.py 指纹库 /
  工单 #4：abnormal_events.py 异常事件链 / corrections.py 后台更正与期后修订 / backfill.py 事后补报 /
  missed_shifts.py 漏检冻结与改记 / month_closing.py 封账与期后调整 / notifications.py 系统内通知；
  工单 #5：api_v1.py 对外只读 API（/api/v1/，令牌鉴权，接口文档 docs/api.md）/ api_tokens.py 令牌与调用审计。
网页进程不启动任何后台线程（工单 #2）：多进程 WSGI 下每个进程都起线程会重复干活；摆渡包导入、照片处理、
漏检冻结、汇总包、照片轮换统一由后台进程 main/worker.py 做。

启动：开发时在仓库根目录执行 python -m main.app（Flask 自带服务器，只供开发）；
docker-compose 里用多进程 WSGI 服务器 gunicorn 加载 main.app:create_app()。后台进程另起：python -m main.worker。
环境变量见 README「配置项」。
"""
import os
import secrets

from flask import Flask, g, redirect, render_template, request, url_for

from common.item_rules import range_text
from main import database, ferry_link
from main.api_v1 import authenticate_api_request, error_response, finish_api_request, is_api_request
from main.identity import emergency_login_enabled
from main.held_records import STATE_PENDING as HELD_PENDING
from main.restore import maintenance_message
from main.web_support import (can, check_csrf, close_connection, csrf_token, division_scope_sql, get_connection,
                              load_current_account, scope_divisions)

# 不需要登录就能访问的页面：健康检查（容器探活）、静态文件；应急登录页自己判断是否开放
_OPEN_ENDPOINTS = ("monitoring.healthz", "static")
_LOGIN_ENDPOINTS = ("monitoring.login",)
# 恢复进行中仍可访问的页面：登录与备份页（管理员看恢复进度）。备份页自己还要过登录与「仅管理员」权限
_RESTORE_ENDPOINTS = _LOGIN_ENDPOINTS + ("backup.overview",)

# 上传大小上限：只有 Excel 模板/设备名单会上传到主系统，20 MB 足够。
MAX_UPLOAD_BYTES = 20 * 1024 * 1024


def _load_secret_key():
    """会话签名密钥：优先取环境变量 MAIN_SECRET_KEY；没有则在数据目录生成一个随机密钥并保存复用。

    v0 写死为 demo-secret-change-me，任何人都能伪造登录会话。
    """
    configured = os.environ.get("MAIN_SECRET_KEY")
    if configured:
        return configured
    key_file = os.path.join(database.PATHS.data_dir, "session_secret.key")
    if not os.path.exists(key_file):
        with open(key_file, "w", encoding="ascii") as handle:
            handle.write(secrets.token_hex(32))
    with open(key_file, encoding="ascii") as handle:
        return handle.read().strip()


def create_app():
    database.initialize()
    app = Flask(__name__)
    app.config.update(
        SECRET_KEY=_load_secret_key(),
        MAX_CONTENT_LENGTH=MAX_UPLOAD_BYTES,
        SESSION_COOKIE_HTTPONLY=True,
        SESSION_COOKIE_SAMESITE="Lax",
    )

    from main.api_v1 import api_pages
    from main.views_backup import backup_pages
    from main.views_governance import governance_pages
    from main.views_admin import admin_pages
    from main.views_monitoring import monitoring_pages
    from main.views_review import review_pages
    app.register_blueprint(admin_pages)
    app.register_blueprint(review_pages)
    app.register_blueprint(monitoring_pages)
    app.register_blueprint(api_pages)
    app.register_blueprint(backup_pages)
    app.register_blueprint(governance_pages)   # 工单 #11：操作留痕、试点对账
    app.after_request(finish_api_request)

    app.teardown_appcontext(close_connection)
    # range_text：点检项正常范围的文字表述（含开闭，工单 #10 第 5 条），记录详情等页面显示固化的范围用
    app.jinja_env.globals.update(can=can, csrf_token=csrf_token, scope_divisions=scope_divisions,
                                 emergency_login_enabled=emergency_login_enabled, range_text=range_text)

    @app.before_request
    def authenticate():
        """每个请求先定当前账号（工单 #3）：
          - 经 Authelia 认证且有映射 → 放行；
          - 经 Authelia 认证但没有映射/映射停用 → 只给无权限页（403），不默认放行；
          - 没有可信的网关身份：开了应急登录就去登录页，否则提示经统一认证入口访问（401）。
        /api/ 下的请求完全另走一套（工单 #5）：只认 API 令牌，不认登录会话与网关身份，见 main/api_v1.py。
        """
        if request.endpoint in _OPEN_ENDPOINTS:
            return None
        restoring = maintenance_message()
        if restoring and request.endpoint not in _RESTORE_ENDPOINTS:
            # 恢复进行中（工单 #7）：暂停除备份页外的一切页面与 API，防止恢复途中写入的数据被换掉或与恢复数据混在一起
            if is_api_request():
                return error_response(503, "restoring", restoring)
            return render_template("message.html", title="正在恢复数据",
                                   message=f"{restoring}。请稍后刷新。"), 503
        if is_api_request():
            return authenticate_api_request()
        if request.endpoint in _LOGIN_ENDPOINTS:
            check_csrf()
            return None
        if load_current_account() is None:
            if g.gateway_user:
                return render_template("no_access.html", username=g.gateway_user, problem=g.mapping_problem), 403
            if emergency_login_enabled():
                return redirect(url_for("monitoring.login", next=request.path))
            return render_template("message.html", title="请经统一认证入口访问",
                                   message="主系统只能经统一认证（Authelia）登录后访问。请从管理端入口地址打开。"), 401
        check_csrf()
        return None

    # 错误页：/api/ 下一律给 JSON（对方是程序，不是浏览器），其余给页面
    @app.errorhandler(403)
    def forbidden(_error):
        if is_api_request():
            return error_response(403, "forbidden", "无权访问")
        return render_template("message.html", title="无权操作",
                               message="当前账号没有这项权限。如需开通请联系管理员。"), 403

    @app.errorhandler(404)
    def not_found(_error):
        if is_api_request():
            return error_response(404, "not_found", "接口或数据不存在，或不在本令牌的事业部范围内")
        return render_template("message.html", title="找不到",
                               message="要找的内容不存在，或不在本账号的事业部范围内。"), 404

    @app.errorhandler(405)
    def method_not_allowed(error):
        if is_api_request():
            return error_response(405, "method_not_allowed", "只读 API 只接受 GET 请求")
        return error

    @app.errorhandler(413)
    def too_large(_error):
        return render_template("message.html", title="文件太大",
                               message=f"上传文件不能超过 {MAX_UPLOAD_BYTES // 1024 // 1024} MB。"), 413

    @app.errorhandler(500)
    def server_error(error):
        if is_api_request():
            return error_response(500, "server_error", "服务器内部错误，请稍后重试；持续出现请联系管理员")
        return error

    @app.context_processor
    def inject_account():
        """每个页面都带当前账号；登录后再带摆渡链路状态（顶部红条、时钟告警）与本范围内待处理拦截条数（工单 #8）。"""
        account = g.get("account")
        if not account:
            return {"account": None}
        connection = get_connection()
        clause, args = division_scope_sql("division")
        held_pending = connection.execute(f"SELECT COUNT(*) FROM held_records WHERE state=?{clause}",
                                          (HELD_PENDING,) + args).fetchone()[0]
        return {"account": account, "ferry_status": ferry_link.link_status(connection), "held_pending": held_pending}

    return app


if __name__ == "__main__":
    # 默认只监听本机；容器里由 docker-compose 设 BIND_HOST=0.0.0.0 才对外
    # 仅供开发：Flask 自带服务器不适合并发；docker-compose 里用 gunicorn
    create_app().run(host=os.environ.get("BIND_HOST", "127.0.0.1"), port=int(os.environ.get("PORT", "5002")),
                     threaded=True)
