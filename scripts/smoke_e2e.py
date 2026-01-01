# -*- coding: utf-8 -*-
"""端到端冒烟脚本：一键自验「导入 → 采集端提交 → 摆渡 → 主系统导入与事后校验」整条链路。

在双端架构里的位置：测试工具，从外部用 HTTP 驱动采集端与主系统（与真人操作走同一条路），不 import 业务代码。
只用 Python 标准库 + Pillow（生成带 EXIF 的测试照片；运行环境本来就装了）。

两种用法：
  1) 本地自起全套（开发机一键自验）：
        python scripts/smoke_e2e.py --local
     在仓库内 .smoke-run/ 下建临时数据目录，跑种子、起摆渡、采集端网页与后台、主系统网页与后台五个进程，
     跑完关进程并删临时目录（--keep 保留现场）。
  2) 对已运行的 docker compose 环境（管理端在 Authelia 之后，工单 #3），在 compose 网络里运行：
        docker compose run --rm tester python scripts/smoke_e2e.py --collector-url http://collector:5001 \
            --main-url https://admin.equip-demo.example.com:8443 --auth-url https://auth.equip-demo.example.com:8443 --insecure
     给了 --auth-url 就经 Authelia 登录（演示用户 it_admin 等，口令见 README），并额外验收：未登录被拦下跳认证门户、
     三个角色各登录一次走通各自权限、已认证但未开通映射的用户只得到无权限页、采集端全程无需登录。
     --insecure 表示接受演示自签证书。不给 --auth-url 时用内置账号应急登录（admin/admin123，需主系统开启应急登录）。
     账号可用环境变量 SMOKE_ADMIN_USER / SMOKE_ADMIN_PASSWORD 覆盖。
     可重复执行：每次新建一台编号唯一的冒烟设备，不依赖也不破坏已有数据。

断言（任何一条不满足即退出码 1）：
  - 样例模板经页面上传后先进核对编辑页（不立即生效，页面带手机预览），按页面上的解析结果原样发布为新版本、
    历史版本页可见（工单 #10）；样例设备名单经页面导入成功；新增设备经配置包下发到采集端（扫码页可打开）；
  - 采集端提交一份点检（数值超限 + 铭牌照 EXIF 时间很旧），收妥后跳到收据页显示提交成功；
    正常↔异常互改不填原因会被当场拦下并提示；
  - 另一部手机扫同一张码（工单 #9）：只看到补充上报页、直接改单被拒（409）；补充上报收妥，导入后通知设备员、
    原记录详情页单列补充上报；
  - 采集端后台打包、摆渡后主系统后台导入该记录，异常事件开启；低优先级照片处理完成后标红「照片拍摄时间异常」、
    证据等级为待复核；原图可从归档区打开；队列页可用；
  - 日报、点检月矩阵、矩阵导出、汇总包生成可用；其他事业部设备员看不到这台设备；
  - （仅 --local）篡改过的摆渡包被导入端拒收并记录原因；
  - 对外只读 API（工单 #5）：不带令牌被拒（401）；管理员在页面签发令牌（明文只显示一次）；日报合计与页面一致、
    上一点检月月报合计与页面一致；明细取得到本次记录；限定其他事业部的令牌看不到这台设备；调用写进审计；
    吊销后立即被拒；
  - 二维码令牌与标签（工单 #6）：批量打印页按事业部列出设备、A4 网格纸与热敏纸两种 PDF 都能生成；其他事业部设备员
    打不了这台设备的标签（404）；作废重发须填原因、成功后新令牌可正常打开填表页，旧令牌（配置包到达采集端后）
    明确提示「该标签已作废，请使用新标签」（410）。
"""
import argparse
import html
import http.cookiejar
import io
import os
import re
import json
import shutil
import socket
import ssl
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from datetime import datetime, timedelta, timezone

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
SAMPLE_TEMPLATE = os.path.join(REPO_ROOT, "sample", "样例点检表模板-数控机床.xlsx")
SAMPLE_DEVICES = os.path.join(REPO_ROOT, "sample", "样例设备名单.xlsx")
SMOKE_DIVISION = "精密加工事业部"      # 冒烟设备挂在样例里的虚构事业部下
OTHER_DIVISION_STAFF = ("staff_zp", "staff123")  # 演示内置账号：另一个事业部的设备员（应急登录方式）
# Authelia 演示用户（deploy/authelia/users_database.yml，口令相同）；与主系统演示身份映射对应
AUTHELIA_DEMO_PASSWORD = "demo-only-Passw0rd"
AUTHELIA_ADMIN, AUTHELIA_DEPARTMENT, AUTHELIA_MULTI_STAFF = "it_admin", "dept_lead", "staff_multi"
AUTHELIA_OTHER_STAFF, AUTHELIA_UNMAPPED = "staff_zp", "newcomer"

# 管理端认证方式：auth_url 为 None 时用应急登录表单；否则经 Authelia 门户的接口登录。insecure：接受自签证书。
AUTH = {"auth_url": None, "insecure": False}


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """不跟随跳转：用来验证「未登录访问管理端被拦下、跳到认证门户」。"""

    def redirect_request(self, *args, **kwargs):
        return None
WAIT_SECONDS = 90


class SmokeFailure(Exception):
    pass


def check(condition, message):
    if not condition:
        raise SmokeFailure(message)
    print(f"  ✔ {message}", flush=True)


# ---------------------------------------------------------------- HTTP 小工具（标准库）

def draft_form_fields(page):
    """从模板核对编辑页取出逐项输入框的现值（文本框、下拉框、勾选框），原样回填发布（工单 #10 冒烟）。"""
    fields = [("row_count", re.search(r'name="row_count"[^>]*value="(\d+)"', page).group(1))]
    for tag in re.findall(r"<input[^>]+>", page):
        name = re.search(r'name="(r\d+_\w+)"', tag)
        if not name:
            continue
        value = re.search(r'value="([^"]*)"', tag)
        value = html.unescape(value.group(1)) if value else ""
        if 'type="checkbox"' in tag:
            if "checked" in tag:
                fields.append((name.group(1), value))
        else:
            fields.append((name.group(1), value))
    for name, body in re.findall(r'<select name="(r\d+_\w+)"[^>]*>(.*?)</select>', page, re.S):
        chosen = re.search(r'<option value="([^"]+)" selected', body)
        fields.append((name, chosen.group(1) if chosen else ""))
    return fields


class Browser:
    """带 Cookie 的极简浏览器：GET/POST 表单/上传文件，返回 (状态码, 文本或字节)。"""

    def __init__(self, base_url, follow_redirects=True):
        self.base_url = base_url.rstrip("/")
        context = ssl._create_unverified_context() if AUTH["insecure"] else ssl.create_default_context()
        handlers = [urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
                    urllib.request.HTTPSHandler(context=context)]
        if not follow_redirects:
            handlers.append(_NoRedirect())
        self.opener = urllib.request.build_opener(*handlers)
        self.last_headers = {}

    def request(self, path, fields=None, files=None, raw=False):
        url = self.base_url + path
        data, headers = None, {}
        if files:
            boundary = uuid.uuid4().hex
            data, headers["Content-Type"] = self._multipart(fields or {}, files, boundary), f"multipart/form-data; boundary={boundary}"
        elif fields is not None:
            data = urllib.parse.urlencode(fields, doseq=True).encode("utf-8")
            headers["Content-Type"] = "application/x-www-form-urlencoded"
        try:
            with self.opener.open(urllib.request.Request(url, data=data, headers=headers), timeout=30) as response:
                self.last_headers = dict(response.headers)
                body = response.read()
                return response.status, body if raw else body.decode("utf-8", "replace")
        except urllib.error.HTTPError as error:
            self.last_headers = dict(error.headers or {})
            body = error.read()
            return error.code, body if raw else body.decode("utf-8", "replace")
        except (urllib.error.URLError, ConnectionError, TimeoutError):
            return 0, b"" if raw else ""  # 服务还没起来或暂时连不上：等待循环会重试

    @staticmethod
    def _multipart(fields, files, boundary):
        parts = []
        for name, value in (fields.items() if isinstance(fields, dict) else fields):
            parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode("utf-8"))
        for name, (filename, content, mime) in files.items():
            parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"; filename="{filename}"\r\n'
                         f'Content-Type: {mime}\r\n\r\n'.encode("utf-8") + content + b"\r\n")
        parts.append(f"--{boundary}--\r\n".encode("utf-8"))
        return b"".join(parts)

    def csrf(self, path):
        status, page = self.request(path)
        match = re.search(r'name="csrf_token" value="([^"]+)"', page)
        if not match:
            raise SmokeFailure(f"{path} 页面上找不到 CSRF 令牌（状态 {status}）")
        return match.group(1)

    def login(self, username, password):
        """登录管理端。经 Authelia 时调门户的一步认证接口拿会话 cookie（cookie 域覆盖管理端域名），再打开首页确认。"""
        if AUTH["auth_url"]:
            body = json.dumps({"username": username, "password": password, "keepMeLoggedIn": False,
                               "targetURL": self.base_url + "/"}).encode("utf-8")
            request = urllib.request.Request(AUTH["auth_url"].rstrip("/") + "/api/firstfactor", data=body,
                                             headers={"Content-Type": "application/json"})
            try:
                with self.opener.open(request, timeout=30) as response:
                    if response.status != 200:
                        return False
            except urllib.error.HTTPError:
                return False
            status, page = self.request("/")
            return status == 200 and "退出" in page
        token = self.csrf("/login")
        status, page = self.request("/login", {"csrf_token": token, "username": username, "password": password})
        return status == 200 and "退出" in page


def api_get(main_url, path, token=None):
    """调对外只读 API（工单 #5）：带 Bearer 令牌的 GET，返回 (状态码, JSON)。经网关时 /api/v1/ 不走 Authelia。"""
    context = ssl._create_unverified_context() if AUTH["insecure"] else ssl.create_default_context()
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    request = urllib.request.Request(main_url.rstrip("/") + "/api/v1" + path, headers=headers)
    try:
        with urllib.request.urlopen(request, timeout=30, context=context) as response:
            return response.status, json.loads(response.read().decode("utf-8"))
    except urllib.error.HTTPError as error:
        body = error.read().decode("utf-8", "replace")
        try:
            return error.code, json.loads(body)
        except ValueError:
            return error.code, {"raw": body[:200]}


def page_totals(page):
    """日/周/月报页面「合计」行的 按时、其中提前、逾期补填、漏检 四个数。"""
    match = re.search(r"<tr><th>合计</th><th>(\d+)</th><th>(\d+)</th><th>(\d+)</th><th>(\d+)</th>", page)
    return tuple(int(n) for n in match.groups()) if match else None


def api_totals(body):
    overall = body["data"]["overall"]
    return overall["on_time"], overall["early"], overall["late"], overall["missing"]


def issue_api_token(admin, name, endpoint_sets, divisions=None):
    """在「API 令牌」页签发令牌，返回明文（页面只显示这一次）。divisions 为 None 时勾「全厂」。"""
    fields = [("csrf_token", admin.csrf("/api-tokens")), ("name", name), ("valid_days", "1")]
    fields += [("endpoint_sets", key) for key in endpoint_sets]
    fields += [("whole_factory", "1")] if divisions is None else [("divisions", d) for d in divisions]
    status, page = admin.request("/api-tokens", fields)
    match = re.search(r'id="new-token"[^>]*>(eia_[^<]+)<', page)
    return match.group(1) if status == 200 and match else None


def check_readonly_api(admin, main_url, device_id, device_code, signer, submission_id):
    """⑧ 对外只读 API（工单 #5）。"""
    print("⑧ 对外只读 API：令牌鉴权、报表与页面口径一致、明细、事业部范围、审计、吊销", flush=True)
    status, body = api_get(main_url, "/reports/daily")
    check(status == 401 and body.get("error", {}).get("code") == "token_missing", "不带令牌调 API 被拒（401）")
    token = issue_api_token(admin, f"冒烟全厂令牌 {device_code}", ["reports", "records", "master", "notifications"])
    check(token is not None, "管理员在「API 令牌」页签发全厂令牌，明文当场显示")
    status, body = api_get(main_url, "/meta", token)
    check(status == 200 and body["data"]["token"]["divisions"] is None, "令牌自查接口可用（全厂范围）")
    today = body["data"]["server_time"][:10]
    # 日报：页面与 API 之间若恰好跨过某个班次的判定时点，数字会动一下——取 API 前后各一次页面，与其中之一一致即可
    before = page_totals(admin.request(f"/reports?mode=day&date={today}")[1])
    status, body = api_get(main_url, f"/reports/daily?date={today}", token)
    after = page_totals(admin.request(f"/reports?mode=day&date={today}")[1])
    check(status == 200 and api_totals(body) in (before, after),
          f"API 日报合计与页面一致（按时/提前/逾期/漏检 = {api_totals(body) if status == 200 else '?'}）")
    previous_month_day = (datetime.fromisoformat(today) - timedelta(days=40)).strftime("%Y-%m-%d")
    status, body = api_get(main_url, f"/reports/monthly?date={previous_month_day}", token)
    page = page_totals(admin.request(f"/reports?mode=month&date={previous_month_day}")[1])
    check(status == 200 and body["data"]["period"]["sealed"] and api_totals(body) == page,
          "API 上一点检月（已封账）月报合计与页面一致")
    yesterday = (datetime.fromisoformat(today) - timedelta(days=1)).strftime("%Y-%m-%d")
    status, body = api_get(main_url, f"/submissions?from={yesterday}&to={today}&device_id={device_id}&versions=all", token)
    records = body.get("data", []) if status == 200 else []
    check(any(str(r["id"]) == str(submission_id) and r["signer"] == signer for r in records),
          "API 点检记录明细取得到本次提交（含签名）")
    check(all("plate_link" not in r["photos"] for r in records), "未授权照片链接的令牌拿不到任何照片链接")
    check(api_get(main_url, "/flags", token)[0] == 403, "令牌未授权的接口集被拒（403）")
    status, body = api_get(main_url, "/devices", token)
    other_division = next((d["division"] for d in body.get("data", []) if d["division"] != SMOKE_DIVISION), None)
    if other_division:
        scoped = issue_api_token(admin, f"冒烟事业部令牌 {device_code}", ["records", "master"], [other_division])
        status, body = api_get(main_url, "/devices?page_size=200", scoped)
        check(status == 200 and device_code not in [d["code"] for d in body["data"]],
              f"限定「{other_division}」的令牌看不到冒烟设备")
        check(api_get(main_url, f"/submissions/{submission_id}", scoped)[0] == 404, "限定其他事业部的令牌取不到本次记录（404）")
    status, page = admin.request("/api-tokens")
    check("/api/v1/reports/daily" in page and "token_missing" in page, "API 调用（含被拒的）写进审计，管理员页面可查")
    token_id = re.search(r"<td>(\d+)</td><td>冒烟全厂令牌 " + re.escape(device_code), page).group(1)
    admin.request(f"/api-tokens/{token_id}/revoke", {"csrf_token": admin.csrf("/api-tokens"), "reason": "冒烟收尾"})
    status, body = api_get(main_url, "/meta", token)
    check(status == 401 and body["error"]["code"] == "token_revoked", "页面一键吊销后令牌立即被拒")


def wait_until(description, probe, seconds=WAIT_SECONDS, interval=2):
    deadline = time.time() + seconds
    while time.time() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(interval)
    raise SmokeFailure(f"等待超时（{seconds} 秒）：{description}")


def make_plate_photo(taken_at):
    """生成一张带 EXIF 拍摄时间的 JPEG（随机花纹，保证每次指纹不同）。"""
    from PIL import Image
    image = Image.frombytes("RGB", (96, 64), os.urandom(96 * 64 * 3))
    exif = Image.Exif()
    exif[0x8769] = {36867: taken_at.strftime("%Y:%m:%d %H:%M:%S")}  # Exif 子目录 → DateTimeOriginal
    buffer = io.BytesIO()
    image.save(buffer, "JPEG", exif=exif)
    return buffer.getvalue()


# ---------------------------------------------------------------- 冒烟场景

def check_authelia_gate(collector_url, main_url):
    """工单 #3 验收动线（仅经 Authelia 时）：未登录被拦、三个角色各自权限、未开通只给无权限页、采集端无需登录。"""
    print("⓪ 管理端认证（Authelia）", flush=True)
    anonymous = Browser(main_url, follow_redirects=False)
    # 网关在主系统健康后才启动，先等它能应答
    status = wait_until("管理端网关就绪", lambda: anonymous.request("/devices")[0] or None, seconds=60)
    location = anonymous.last_headers.get("Location", "")
    check(status == 302 and location.startswith(AUTH["auth_url"]), "未登录访问管理端被拦下，跳转到 Authelia 认证门户")
    check(not Browser(main_url).login(AUTHELIA_ADMIN, "wrong-password"), "口令错误时 Authelia 拒绝登录")
    status, page = Browser(collector_url).request("/")
    check(status == 200 and "扫描设备上的二维码" in page, "采集端无需任何登录即可访问")

    department = Browser(main_url)
    check(department.login(AUTHELIA_DEPARTMENT, AUTHELIA_DEMO_PASSWORD), "设备部门（dept_lead）经 Authelia 登录成功")
    check(department.request("/reports?mode=week")[0] == 200 and department.request("/queue")[0] == 200,
          "设备部门可看全厂报表与队列")
    check(department.request("/identities")[0] == 403, "设备部门不能管理身份映射（403）")

    staff = Browser(main_url)
    check(staff.login(AUTHELIA_MULTI_STAFF, AUTHELIA_DEMO_PASSWORD), "兼管两个事业部的设备员（staff_multi）登录成功")
    status, page = staff.request("/devices")
    check(status == 200 and "101-01" in page and "201-01" in page, "设备员能看到所兼管的两个事业部的设备")
    check(staff.request("/queue")[0] == 403 and staff.request("/identities")[0] == 403, "设备员不能看队列、不能管映射")

    newcomer = Browser(main_url)
    newcomer.login(AUTHELIA_UNMAPPED, AUTHELIA_DEMO_PASSWORD)
    status, page = newcomer.request("/")
    check(status == 403 and "还没有开通" in page, "已认证但未开通映射的用户（newcomer）只得到无权限页")


def run_scenario(collector_url, main_url, admin_user, admin_password, inbox_dir=None):
    if AUTH["auth_url"]:
        check_authelia_gate(collector_url, main_url)
    run_id = datetime.now().strftime("%m%d%H%M%S")
    device_code = f"SMOKE-{run_id}"
    signer = f"冒烟测试{run_id}"
    admin = Browser(main_url)

    print("① 主系统登录并导入样例模板、样例设备名单、新增冒烟设备", flush=True)
    check(admin.login(admin_user, admin_password), f"管理员 {admin_user} 登录成功")
    if AUTH["auth_url"]:
        check(admin.request("/identities")[0] == 200, "管理员可进入身份映射页")
    with open(SAMPLE_TEMPLATE, "rb") as handle:
        status, page = admin.request("/templates", {"csrf_token": admin.csrf("/templates")},
                                     {"file": ("template.xlsx", handle.read(), "application/octet-stream")})
    check(status == 200 and "尚未生效" in page and 'id="phone-preview"' in page,
          "样例点检表模板上传后进入核对编辑页（未生效、带手机预览，工单 #10）")
    status, page = admin.request("/templates")
    draft_link = re.search(r'href="(/templates/drafts/\d+)"', page)   # 待核对草稿按新到旧列，第一条即刚上传的
    check(draft_link is not None, "模板清单列出待核对的草稿")
    status, page = admin.request(draft_link.group(1))
    fields = [("csrf_token", admin.csrf(draft_link.group(1))), ("action", "publish")] + draft_form_fields(page)
    status, page = admin.request(draft_link.group(1), fields)
    check(status == 200 and "已发布为 v" in page and "历史版本" in page, "核对后发布为新版本，跳到历史版本页")
    with open(SAMPLE_DEVICES, "rb") as handle:
        status, page = admin.request("/devices/import", {"csrf_token": admin.csrf("/devices")},
                                     {"file": ("devices.xlsx", handle.read(), "application/octet-stream")})
    # 工单 #11 第 2 条：两步导入——上传只出预检（新增/更新/错误逐行），确认后才提交
    check(status == 200 and "预检结果" in page and "错误 0" in page and "确认提交" in page,
          "样例设备名单上传后先出预检结果，未落库")
    commit_path = re.search(r'action="(/devices/import/\d+)"', page).group(1)
    status, page = admin.request(commit_path, {"csrf_token": admin.csrf(commit_path), "action": "commit"})
    check(status == 200 and "已提交" in page and "提交结果（逐行）" in page, "确认提交后样例设备名单导入成功，逐行结果可查")
    status, page = admin.request("/devices")
    template_id = re.search(r'<select name="template_id"><option value="(\d+)"', page).group(1)
    status, page = admin.request("/devices/add", [("csrf_token", admin.csrf("/devices")), ("code", device_code),
                                                  ("template_id", template_id),
                                                  ("name", "冒烟测试机"), ("division", SMOKE_DIVISION),
                                                  ("shifts", "night"), ("shifts", "early"), ("shifts", "mid")])
    check(status == 200 and f"已新增设备 {device_code}" in page, f"新增冒烟设备 {device_code}")
    status, page = admin.request("/devices")
    match = re.search(rf"<td>{re.escape(device_code)}</td>.*?/devices/(\d+)\"", page, re.S)
    check(match is not None, "设备名单里能找到冒烟设备")
    device_id = int(match.group(1))
    status, page = admin.request(f"/devices/{device_id}")
    token_match = re.search(r"/f/([A-Za-z0-9_\-]+)", page)
    check(token_match is not None, "设备详情页给出填表链接（二维码令牌）")
    token = token_match.group(1)

    print("② 配置包经摆渡下发到采集端", flush=True)
    operator = Browser(collector_url)
    wait_until("采集端收到含冒烟设备的配置包", lambda: operator.request(f"/f/{token}")[0] == 200)
    status, form = operator.request(f"/f/{token}")
    check("冒烟测试机" in form, "采集端扫码页可打开（新增设备已同步）")
    if "不是，我填当前班" in form:
        # 工单 #4 Q7：正处下一班提前护栏内时，默认切到下一班并先弹二次确认；冒烟按「我填当前班」走
        check("确认给下一班填写" in form, "默认落到下一班时先弹二次确认框")
        status, form = operator.request(re.search(r'href="(/f/[^"]+)">不是，我填当前班', form).group(1))
    check("正在填写：" in form, "填表页顶部显示所选班次的完整归属标签（工单 #4 Q7）")

    print("③ 采集端提交点检（数值超限 + 铭牌照 EXIF 时间很旧）", flush=True)
    biz_date = re.search(r'name="biz_date" value="([^"]+)"', form).group(1)
    shift_key = re.search(r'name="shift_key" value="([^"]+)"', form).group(1)
    item_ids = re.findall(r'name="status_(\d+)"', form)
    numeric_ids = re.findall(r'type="number"[^>]*name="value_(\d+)"', form)
    check(len(set(item_ids)) >= 5 and numeric_ids, f"填表页列出 {len(set(item_ids))} 个点检项，含数值项")
    numeric_id = numeric_ids[0]
    open_id = re.search(r'name="open_id" value="([^"]+)"', form).group(1)   # 服务端记录的表单打开时刻
    fields = [("biz_date", biz_date), ("shift_key", shift_key), ("open_id", open_id), ("signer", signer)]
    for item_id in dict.fromkeys(item_ids):
        fields.append((f"status_{item_id}", "normal"))
    fields.append((f"value_{numeric_id}", "999"))  # 远超任何正常范围 → 自动判异常 → 开异常事件
    photo = make_plate_photo(datetime(2020, 1, 1, 8, 0, 0))  # 拍摄时间远早于提交 → 标红
    status, page = operator.request(f"/f/{token}/submit", fields, {"plate_camera": ("plate.jpg", photo, "image/jpeg")})
    check(status == 200 and "提交成功" in page and "自动判为异常" in page,
          "采集端收妥后跳到收据页显示提交成功，超限项当场提示已自动判异常")

    print("④ 同班再提交：先提醒本班已提交过；确认按修改处理后，异常改正常不填原因应被当场拦下", flush=True)
    retry = [(k, v) for k, v in fields if k != f"value_{numeric_id}"] + [(f"value_{numeric_id}", "0.5")]
    status, page = operator.request(f"/f/{token}/submit", retry)
    check(status == 200 and f"本班已由 {signer} 于" in page and "确认按修改处理" in page,
          "同设备同班次再提交：当场提醒「本班已由谁于何时提交过」，未确认不生成新版本（工单 #4 第 2 条①）")
    status, page = operator.request(f"/f/{token}/submit", retry + [("confirm_modify", "1")])
    check(status == 200 and "请填写修改原因" in page and signer in page, "未填修改原因被拦下，已填内容（签名）原样保留")

    print("④b 另一部手机扫同一张码：没有本班修改凭证，只能追加异常补充上报（工单 #9 第 2 条）", flush=True)
    other_phone = Browser(collector_url)
    status, page = other_phone.request(f"/f/{token}?shift={biz_date}.{shift_key}")
    check(status == 200 and "追加异常补充上报" in page and 'id="fill-form"' not in page,
          "另一部手机看到的是补充上报页，不是改单表")
    status, page = other_phone.request(f"/f/{token}/submit", retry + [("confirm_modify", "1"), ("edit_reason", "改回正常")])
    check(status == 409 and "只有那部手机能修改" in page, "另一部手机直接提交改单被拒（409），提示改用补充上报")
    status, page = other_phone.request(f"/f/{token}?shift={biz_date}.{shift_key}")
    supplement_item = re.findall(r'name="abnormal_(\d+)"', page)[0]
    supplement_fields = [("biz_date", biz_date), ("shift_key", shift_key),
                         ("open_id", re.search(r'name="open_id" value="([^"]+)"', page).group(1)),
                         ("signer", f"补报{run_id}"), (f"abnormal_{supplement_item}", "1"),
                         (f"note_{supplement_item}", "冒烟：另一部手机发现的异常")]
    status, page = other_phone.request(f"/f/{token}/supplement", supplement_fields,
                                       {f"fault_{supplement_item}": ("fault.jpg", make_plate_photo(datetime.now()),
                                                                     "image/jpeg")})
    check(status == 200 and "异常补充上报已提交" in page, "补充上报收妥后显示收据页")

    if inbox_dir:
        print("⑤ 篡改包测试：伪造一个坏包放进主系统收件箱", flush=True)
        bogus = f"20000101T000000000000Z_submission_{uuid.uuid4().hex}.pkg"
        with open(os.path.join(inbox_dir, bogus), "wb") as handle:
            handle.write(b"EIPKG/1\n{\"pkg_id\":\"x\",\"kind\":\"submission\",\"body_length\":3,\"body_sha256\":\"00\"}\nabc")

    print("⑥ 摆渡到主系统并断言导入结果", flush=True)
    def imported():
        admin.request("/ferry/import-now", {"csrf_token": admin.csrf("/ferry")})
        status, page = admin.request("/submissions")
        return page if signer in page else None
    page = wait_until("主系统导入冒烟提交", imported)
    check(signer in page, "主系统点检记录里出现本次提交")
    submission_id = re.search(rf"{re.escape(signer)}.*?/submissions/(\d+)", page, re.S).group(1)
    # 照片校验是低优先级后台任务：导入后稍等才出结果（此前证据等级显示「校验中」）
    def photo_checked():
        _, page = admin.request(f"/submissions/{submission_id}")
        return page if "照片拍摄时间异常" in page else None
    detail = wait_until("照片处理任务完成（证据等级出结果）", photo_checked)
    check("待复核" in detail, "记录详情：证据等级=待复核，并显示标红原因「照片拍摄时间异常」")
    photo_name = re.search(r"/photos/([0-9a-f]{32}\.jpg)", detail).group(1)
    status, _ = admin.request(f"/photos/{photo_name}?original=1", raw=True)
    check(status == 200, "原图可从只读归档区打开")
    status, page = admin.request("/queue")
    check(status == 200 and "最老一条等待" in page, "队列页可用（队列深度、最老等待、照片存储）")
    status, page = admin.request("/abnormal")
    check(re.search(rf"{re.escape(device_code)}.*?进行中", page, re.S) is not None, "异常事件已开启（进行中）")
    status, page = admin.request("/flags")
    # 工单 #11 第 3 条起清单按「风险 × 原因」分组：原因写在分组标题上，同一分组卡片里应有本设备
    groups = page.split('<div class="card">')
    check(any("照片拍摄时间异常" in group and device_code in group and "中危" in group for group in groups),
          "标红待复核清单命中「照片拍摄时间异常」（按中危分组）")
    def supplement_imported():
        admin.request("/ferry/import-now", {"csrf_token": admin.csrf("/ferry")})
        _, page = admin.request("/notifications")
        return page if f"{device_code} 收到异常补充上报" in page else None
    wait_until("主系统导入补充上报", supplement_imported)
    check(True, "补充上报导入后通知设备员「收到异常补充上报」（工单 #9）")
    _, page = admin.request(f"/submissions/{submission_id}")
    check("本班异常补充上报" in page and f"补报{run_id}" in page, "原记录详情页单列本班补充上报，原记录不被改动")
    if inbox_dir:
        status, page = admin.request("/ferry")
        check("拒收" in page and "校验和不符" in page, "篡改包被拒收，原因「校验和不符」可在摆渡导入记录页查到")
    # 工单 #8 第 4 条：采集端后台一启动就发心跳，摆渡到主系统后链路显示通畅
    def link_ok():
        admin.request("/ferry/import-now", {"csrf_token": admin.csrf("/ferry")})
        _, page = admin.request("/ferry")
        return page if "链路通畅" in page else None
    wait_until("主系统收到采集端心跳", link_ok)
    check(True, "摆渡导入页显示「链路通畅」（采集端心跳已送达）")

    print("⑦ 报表、矩阵、导出、汇总包、事业部隔离", flush=True)
    status, page = admin.request("/reports?mode=day")
    check(status == 200 and SMOKE_DIVISION in page, "日报可用")
    status, page = admin.request(f"/matrix?device={device_id}")
    check(status == 200 and "✗" in page, "点检月矩阵显示异常格")
    status, body = admin.request("/matrix/export", raw=True)
    check(status == 200 and body[:2] == b"PK", "点检月矩阵 Excel 导出可用")
    # 工单 #4 第 5 条：上一点检月已过 21 日 06:00 封账，后台自动出封账版 v1；手动按钮只补出，不覆盖已有版本
    previous_month_day = (datetime.now(timezone.utc) - timedelta(days=40)).strftime("%Y-%m-%d")   # 40 天前必在已封账的点检月
    status, page = admin.request("/monthly", {"csrf_token": admin.csrf("/monthly"), "date": previous_month_day})
    check(status == 200 and ("已生成" in page or "已是最新版" in page), "已封账点检月的汇总包可生成（或已由后台自动生成）")
    check("封账版" in page, "汇总包列表显示封账版 v1")
    other = Browser(main_url)
    other_account = (AUTHELIA_OTHER_STAFF, AUTHELIA_DEMO_PASSWORD) if AUTH["auth_url"] else OTHER_DIVISION_STAFF
    other_logged_in = other.login(*other_account)
    if other_logged_in:
        status, _ = other.request(f"/devices/{device_id}")
        check(status == 404, "其他事业部设备员看不到这台设备（404）")
        status, page = other.request("/submissions")
        check(signer not in page, "其他事业部设备员的点检记录里没有这条")
    else:
        print("  - 未找到演示账号 staff_zp，跳过事业部隔离检查", flush=True)
    check_readonly_api(admin, main_url, device_id, device_code, signer, submission_id)
    check_qr_tokens(admin, operator, other if other_logged_in else None, device_id, device_code, token)
    print(f"\n冒烟通过：设备 {device_code}，记录 {submission_id}", flush=True)


def check_qr_tokens(admin, operator, other_staff, device_id, device_code, old_token):
    """⑨ 工单 #6：标签批量打印与 PDF、越权拒绝、令牌作废重发后新旧令牌在采集端的表现。
    放在最后跑：作废后旧令牌就不能再用了。"""
    print("⑨ 二维码令牌作废重发与标签补打（工单 #6）", flush=True)
    division = urllib.parse.quote(SMOKE_DIVISION)
    status, page = admin.request(f"/labels?division={division}")
    check(status == 200 and device_code in page and "张贴核对单" in page, "标签批量打印页按事业部列出设备（含按组核对说明）")
    for layout in ("a4-21", "thermal-60x40"):
        status, body = admin.request(f"/labels.pdf?division={division}&layout={layout}", raw=True)
        check(status == 200 and body[:4] == b"%PDF", f"批量打印 PDF 可生成（版式 {layout}）")
    status, page = admin.request("/audit?kind=" + urllib.parse.quote("二维码标签打印"))
    check(status == 200 and "二维码标签打印" in page and SMOKE_DIVISION in page,
          "批量打印强制记导出审计，「操作留痕」页可查（工单 #11 第 1 条）")
    if other_staff is not None:
        check(other_staff.request(f"/labels.pdf?device_id={device_id}")[0] == 404, "其他事业部设备员打不了这台设备的标签（404）")
    status, page = admin.request(f"/devices/{device_id}/reissue-token",
                                 {"csrf_token": admin.csrf(f"/devices/{device_id}"), "reason": ""})
    check("没有作废" in page, "作废重发不填原因被当场拦下")
    status, page = admin.request(f"/devices/{device_id}/reissue-token",
                                 {"csrf_token": admin.csrf(f"/devices/{device_id}"), "reason": "标签污损",
                                  "detail": "冒烟：油污盖住"})
    check(status == 200 and "旧二维码已作废" in page and "标签污损：冒烟：油污盖住" in page,
          "作废重发成功，设备详情页留痕表显示原因")
    new_token = re.search(r"/f/([A-Za-z0-9_\-]+)", page).group(1)
    check(new_token != old_token, "生成了新令牌")
    wait_until("采集端收到含新令牌的配置包", lambda: operator.request(f"/f/{new_token}")[0] == 200)
    status, form = operator.request(f"/f/{new_token}")
    if "不是，我填当前班" in form:
        # 与第 ② 段同一处理（工单 #11 批顺手修冒烟时间口径）：换班前 1 小时内默认落到下一班，先弹二次确认，
        # 按「我填当前班」走到填表页。原来这里没处理，换班前 1 小时内跑冒烟本段必挂（产品行为按设计，不改）
        status, form = operator.request(re.search(r'href="(/f/[^"]+)">不是，我填当前班', form).group(1))
    check("冒烟测试机" in form and 'name="signer"' in form, "新令牌可正常打开填表页")
    status, page = operator.request(f"/f/{old_token}")
    check(status == 410 and "该标签已作废，请使用新标签" in page and device_code in page,
          "旧令牌扫码明确提示「该标签已作废，请使用新标签」（410，不跳到别的设备）")

# ---------------------------------------------------------------- 本地自起全套

def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def _remove_best_effort(function, path, _error):
    """清理临时目录时的出错处理：原图归档文件是只读的（工单 #2），Windows 上先去掉只读再删；
    刚退出的进程偶尔还占着数据库附属文件，删不掉就跳过（与原先 ignore_errors 的口径一致，不让清理失败拖垮冒烟结论）。"""
    try:
        os.chmod(path, 0o600)
        function(path)
    except OSError:
        pass


def run_local(keep):
    workdir = os.path.join(REPO_ROOT, ".smoke-run", datetime.now().strftime("%Y%m%d-%H%M%S"))
    bus = os.path.join(workdir, "bus")
    collector_port, main_port = free_port(), free_port()
    env = dict(os.environ,
               PYTHONPATH=REPO_ROOT, PYTHONIOENCODING="utf-8", PYTHONDONTWRITEBYTECODE="1",
               FERRY_PASSPHRASE="smoke-" + uuid.uuid4().hex, SEED_DEMO_ACCOUNTS="1",
               MAIN_EMERGENCY_LOGIN="1",  # 本地自起没有 Authelia 网关，用应急登录（仅开发口径）
               MAIN_DATA=os.path.join(workdir, "main-data"), COLLECTOR_DATA=os.path.join(workdir, "collector-data"),
               FERRY_OUTBOX=os.path.join(bus, "outbox"), FERRY_INBOX=os.path.join(bus, "inbox"),
               CONFIG_OUTBOX=os.path.join(bus, "config-outbox"), CONFIG_INBOX=os.path.join(bus, "config-inbox"),
               FERRY_INTERVAL="2", COLLECTOR_CONFIG_POLL_SECONDS="2", MAIN_IMPORT_POLL_SECONDS="3",
               COLLECTOR_PUBLIC_URL=f"http://127.0.0.1:{collector_port}")
    os.makedirs(workdir)
    processes = []
    try:
        subprocess.run([sys.executable, "-m", "seed.seed"], cwd=REPO_ROOT, env=env, check=True,
                       stdout=subprocess.DEVNULL)
        for name, module, port in (("ferry", "ferry.ferry", None), ("collector", "collector.app", collector_port),
                                   ("collector-worker", "collector.worker", None),
                                   ("main", "main.app", main_port), ("main-worker", "main.worker", None)):
            log = open(os.path.join(workdir, f"{name}.log"), "w", encoding="utf-8")
            process_env = dict(env, PORT=str(port)) if port else env
            processes.append((name, subprocess.Popen([sys.executable, "-m", module], cwd=REPO_ROOT, env=process_env,
                                                     stdout=log, stderr=subprocess.STDOUT), log))
        for url in (f"http://127.0.0.1:{collector_port}/healthz", f"http://127.0.0.1:{main_port}/healthz"):
            wait_until(f"{url} 就绪", lambda: Browser(url).request("")[0] == 200, seconds=30, interval=1)
        run_scenario(f"http://127.0.0.1:{collector_port}", f"http://127.0.0.1:{main_port}", "admin", "admin123",
                     inbox_dir=env["FERRY_INBOX"])
        return 0
    except (SmokeFailure, subprocess.CalledProcessError) as failure:
        print(f"\n冒烟失败：{failure}", flush=True)
        for name, _, log in processes:
            log.flush()
            print(f"---- {name}.log 末尾 ----")
            with open(log.name, encoding="utf-8", errors="replace") as handle:
                print("".join(handle.readlines()[-30:]))
        keep = True
        return 1
    finally:
        for _, process, log in processes:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
            log.close()
        if keep:
            print(f"现场保留在 {os.path.relpath(workdir, REPO_ROOT)}", flush=True)
        else:
            shutil.rmtree(workdir, onexc=_remove_best_effort)
            try:
                os.rmdir(os.path.dirname(workdir))
            except OSError:
                pass


def main():
    parser = argparse.ArgumentParser(description="设备点检原型端到端冒烟")
    parser.add_argument("--local", action="store_true", help="本地自起种子+摆渡+采集端+主系统再测")
    parser.add_argument("--keep", action="store_true", help="--local 时保留临时数据目录")
    parser.add_argument("--collector-url", default="http://localhost:5001")
    parser.add_argument("--main-url", default="http://localhost:5002")
    parser.add_argument("--auth-url", default="", help="Authelia 门户地址；给了就经 Authelia 登录管理端")
    parser.add_argument("--insecure", action="store_true", help="接受自签证书（演示环境）")
    args = parser.parse_args()
    AUTH.update(auth_url=args.auth_url or None, insecure=args.insecure)
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    if args.local:
        return run_local(args.keep)
    try:
        default_user, default_password = ((AUTHELIA_ADMIN, AUTHELIA_DEMO_PASSWORD) if AUTH["auth_url"]
                                          else ("admin", "admin123"))
        run_scenario(args.collector_url, args.main_url, os.environ.get("SMOKE_ADMIN_USER", default_user),
                     os.environ.get("SMOKE_ADMIN_PASSWORD", default_password))
        return 0
    except SmokeFailure as failure:
        print(f"\n冒烟失败：{failure}", flush=True)
        return 1


if __name__ == "__main__":
    sys.exit(main())
