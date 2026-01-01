# -*- coding: utf-8 -*-
"""交班峰值压测脚本（工单 #2 范围 5）：模拟 N 名操作者在 T 秒内向采集端提交带照片的点检，
统计提交成功率、提交接口响应时间分布、两端队列的积压与消化时长，输出 Markdown 报告。

在双端架构里的位置：测试工具，与冒烟脚本一样从外部用 HTTP 驱动（与真人操作走同一条路），不 import 业务代码。
只用 Python 标准库 + Pillow（生成样例照片）+ openpyxl（生成压测用设备名单）。

默认口径：300 人、10 分钟（600 秒）、每人一张约 3.5 MB 的铭牌照（4000×3000 手机原图量级）。
每个操作者负责一台独立的压测设备（编号 LOAD-<批次>-001 起，挂在虚构事业部「压测事业部」下），
提交时刻在 T 秒内均匀随机分布（固定随机种子，可复现）；每人照真人操作先打开填表页、再提交。
提交走页面脚本同样的接口（带 X-Submit-Mode: async，回 JSON）；失败时像页面上的「重试提交」一样用同一提交编号
最多重试 2 次，报告里分别给出首次成功率与最终成功率。

队列消化时长：最后一份提交收妥后开始计时，
  - 采集端打包消化：采集端队列清空（需采集端运维口令，--ops-key）；
  - 主系统导入完成：本批全部提交在主系统导入完毕；
  - 照片处理完成：主系统队列清空、照片全部处理完（压缩副本、指纹、EXIF、查重）。

用法（对已运行的环境，例如 docker compose）：
  python scripts/load_test.py --collector-url http://collector:5001 --main-url http://main:5002 \\
      --ops-key <采集端运维口令> --report load-report.md
  小规模试跑：--users 30 --duration 60
管理端在 Authelia 之后时（工单 #3）加 --auth-url <门户地址> --insecure，默认用演示用户 it_admin 登录；
否则用应急登录的演示管理员 admin/admin123。账号可用环境变量 LOAD_ADMIN_USER / LOAD_ADMIN_PASSWORD 覆盖。
退出码：最终成功率低于 --min-success（默认 100%）、队列未在 --drain-timeout 秒内消化完，
或有任何一次被采集端防滥用拦下（429：要求过滑块或超出限额）时为 1。

工单 #9：全部操作者从压测机同一个出口 IP 发起，正好模拟「300 人共用一个 NAT 出口交接班」。
纯 IP 维度的滑块阈值（10 分钟 600 台不同设备）必须让这个场景一次都不触发，报告里单列被拦次数（应为 0）。
"""
import argparse
import http.cookiejar
import io
import json
import os
import random
import re
import ssl
import statistics
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
SAMPLE_DEVICES = os.path.join(REPO_ROOT, "sample", "样例设备名单.xlsx")
LOAD_DIVISION = "压测事业部"          # 虚构事业部，压测设备都挂在它下面
REQUEST_TIMEOUT_SECONDS = 300          # 单次请求超时：与采集端 gunicorn --timeout 一致
MAX_RETRIES = 2                        # 失败后像页面「重试提交」那样再发几次
MONITOR_INTERVAL_SECONDS = 2           # 压测期间采样两端队列深度的间隔
GUARD_REFUSED_STATUS = 429             # 采集端防滥用（工单 #9）：要求先过滑块或超出每小时限额时的状态码
# 管理端认证方式（工单 #3）：auth_url 为 None 用应急登录表单；否则经 Authelia 门户接口登录。insecure：接受自签证书
AUTH = {"auth_url": None, "insecure": False}


# ---------------------------------------------------------------- HTTP 小工具（标准库）

class Client:
    """带 Cookie 的极简 HTTP 客户端：返回 (状态码, 响应字节, 耗时秒)。网络错误时状态码为 0。"""

    def __init__(self, base_url):
        self.base_url = base_url.rstrip("/")
        context = ssl._create_unverified_context() if AUTH["insecure"] else ssl.create_default_context()
        self.opener = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(http.cookiejar.CookieJar()),
                                                  urllib.request.HTTPSHandler(context=context))

    def request(self, path, data=None, headers=None):
        started = time.perf_counter()
        try:
            with self.opener.open(urllib.request.Request(self.base_url + path, data=data, headers=headers or {}),
                                  timeout=REQUEST_TIMEOUT_SECONDS) as response:
                return response.status, response.read(), time.perf_counter() - started
        except urllib.error.HTTPError as error:
            return error.code, error.read(), time.perf_counter() - started
        except (urllib.error.URLError, ConnectionError, TimeoutError, OSError) as error:
            return 0, str(error).encode("utf-8"), time.perf_counter() - started

    def text(self, path, fields=None):
        data = urllib.parse.urlencode(fields, doseq=True).encode("utf-8") if fields is not None else None
        headers = {"Content-Type": "application/x-www-form-urlencoded"} if data else {}
        status, body, _ = self.request(path, data, headers)
        return status, body.decode("utf-8", "replace")

    def login(self, username, password):
        """登录管理端：经 Authelia 时调门户一步认证接口拿会话 cookie；否则走应急登录表单。"""
        if AUTH["auth_url"]:
            body = json.dumps({"username": username, "password": password, "keepMeLoggedIn": False,
                               "targetURL": self.base_url + "/"}).encode("utf-8")
            self.request_absolute(AUTH["auth_url"].rstrip("/") + "/api/firstfactor", body)
        else:
            token = self.csrf("/login")
            self.text("/login", {"csrf_token": token, "username": username, "password": password})
        _, page = self.text("/")
        return "退出" in page

    def request_absolute(self, url, body):
        request = urllib.request.Request(url, data=body, headers={"Content-Type": "application/json"})
        try:
            with self.opener.open(request, timeout=REQUEST_TIMEOUT_SECONDS) as response:
                return response.status, response.read(), 0.0
        except urllib.error.HTTPError as error:
            return error.code, error.read(), 0.0

    def csrf(self, path):
        _, page = self.text(path)
        match = re.search(r'name="csrf_token" value="([^"]+)"', page)
        if not match:
            raise SystemExit(f"{path} 页面上找不到 CSRF 令牌，是否已登录？")
        return match.group(1)


def multipart(fields, files):
    """拼 multipart/form-data 请求体，返回 (字节, Content-Type)。"""
    boundary = uuid.uuid4().hex
    parts = []
    for name, value in fields:
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"\r\n\r\n{value}\r\n'.encode("utf-8"))
    for name, (filename, content, mime) in files.items():
        parts.append(f'--{boundary}\r\nContent-Disposition: form-data; name="{name}"; filename="{filename}"\r\n'
                     f'Content-Type: {mime}\r\n\r\n'.encode("utf-8") + content + b"\r\n")
    parts.append(f"--{boundary}--\r\n".encode("utf-8"))
    return b"".join(parts), f"multipart/form-data; boundary={boundary}"


# ---------------------------------------------------------------- 准备：样例照片与压测设备

def make_sample_photo(target_bytes):
    """生成一张接近手机原图的 JPEG：4000×3000，渐变底 + 噪点（噪点让 JPEG 压不小），大小接近 target_bytes。"""
    from PIL import Image
    width, height = 4000, 3000
    generator = random.Random(20261211)
    # 先用小图生成噪点再放大，比逐像素生成快得多；放大后的块状噪点同样压不小
    noise = Image.frombytes("RGB", (width // 4, height // 4),
                            bytes(generator.getrandbits(8) for _ in range(width // 4 * height // 4 * 3)))
    image = noise.resize((width, height))
    for quality in (95, 90, 85, 80, 75, 70, 60, 50):
        buffer = io.BytesIO()
        image.save(buffer, "JPEG", quality=quality)
        if buffer.tell() <= target_bytes * 1.15:
            return buffer.getvalue()
    return buffer.getvalue()


def unique_photo(base, index):
    """每份提交的照片在 JPEG 结束标记后追加几字节：图像不变、文件哈希各不相同（避免被当成同一张照片）。"""
    return base + f"LOAD-{index:05d}".encode("ascii")


def sample_template_name():
    """读样例设备名单里第一台设备的「绑定模板」，压测设备都绑这个模板（种子脚本已导入）。"""
    from openpyxl import load_workbook
    sheet = load_workbook(SAMPLE_DEVICES, read_only=True).worksheets[0]
    rows = [[cell for cell in row] for row in sheet.iter_rows(values_only=True)]
    for index, row in enumerate(rows):
        texts = [str(cell).strip() if cell is not None else "" for cell in row]
        if "设备编号" in texts and "绑定模板" in texts:
            return str(rows[index + 1][texts.index("绑定模板")])
    raise SystemExit("样例设备名单里找不到「绑定模板」列")


def prepare_devices(admin, batch, users):
    """经主系统页面导入 users 台压测设备，返回 [(设备编号, 二维码令牌)]。"""
    from openpyxl import Workbook
    workbook = Workbook()
    sheet = workbook.active
    sheet.append(["设备编号", "设备名称", "事业部", "绑定模板"])
    template = sample_template_name()
    codes = [f"LOAD-{batch}-{index:03d}" for index in range(1, users + 1)]
    for code in codes:
        sheet.append([code, "压测设备", LOAD_DIVISION, template])
    buffer = io.BytesIO()
    workbook.save(buffer)
    body, content_type = multipart([("csrf_token", admin.csrf("/devices"))],
                                   {"file": ("devices.xlsx", buffer.getvalue(), "application/octet-stream")})
    status, page, _ = admin.request("/devices/import", body, {"Content-Type": content_type})
    # 工单 #11 第 2 条：两步导入——先出预检页，再确认提交
    commit_path = re.search(rb'action="(/devices/import/\d+)"', page)
    if status != 200 or commit_path is None:
        raise SystemExit(f"压测设备导入预检失败（状态 {status}）")
    commit_path = commit_path.group(1).decode("ascii")
    status, page = admin.text(commit_path, {"csrf_token": admin.csrf(commit_path), "action": "commit"})
    if status != 200 or "提交结果（逐行）" not in page:
        raise SystemExit(f"压测设备导入提交失败（状态 {status}）")
    _, listing = admin.text("/devices")
    ids = dict(re.findall(rf"<td>(LOAD-{batch}-\d+)</td>.*?/devices/(\d+)\"", listing, re.S))
    if len(ids) < users:
        raise SystemExit(f"设备名单里只找到 {len(ids)} 台压测设备，应为 {users}")

    def token_of(code):
        _, page = admin.text(f"/devices/{ids[code]}")
        return code, re.search(r"/f/([A-Za-z0-9_\-]+)", page).group(1)
    with ThreadPoolExecutor(max_workers=8) as pool:
        return list(pool.map(token_of, codes))


def wait_for(description, probe, timeout_seconds, interval=2.0):
    deadline = time.time() + timeout_seconds
    while time.time() < deadline:
        result = probe()
        if result:
            return result
        time.sleep(interval)
    raise TimeoutError(f"等待超时（{timeout_seconds} 秒）：{description}")


# ---------------------------------------------------------------- 一名操作者的一次提交

def operate(collector_url, token, photo, start_at, test_started):
    """到点后：打开填表页 → 填全部「正常」→ 带照片提交；失败按页面重试逻辑用同一提交编号重发。返回结果 dict。"""
    delay = test_started + start_at - time.perf_counter()
    if delay > 0:
        time.sleep(delay)
    client = Client(collector_url)
    result = {"start_offset": start_at, "attempts": 0, "first_ok": False, "ok": False, "latencies": [],
              "errors": [], "upload_bytes": 0, "guard_refused": 0}
    status, form = client.text(f"/f/{token}")
    if status == GUARD_REFUSED_STATUS:
        result["guard_refused"] += 1
    if status == 200 and "不是，我填当前班" in form:
        # 工单 #4 Q7：下一班提前护栏内打开会先弹「给下一班填？」确认；压测按「我填当前班」
        status, form = client.text(re.search(r'href="(/f/[^"]+)">不是，我填当前班', form).group(1))
    if status != 200:
        result["errors"].append(f"打开填表页 {status}")
        return result
    fields = [("biz_date", re.search(r'name="biz_date" value="([^"]+)"', form).group(1)),
              ("shift_key", re.search(r'name="shift_key" value="([^"]+)"', form).group(1)),
              ("open_id", re.search(r'name="open_id" value="([^"]+)"', form).group(1)),
              ("signer", "压测"), ("submit_id", uuid.uuid4().hex)]
    fields += [(f"status_{item_id}", "normal") for item_id in dict.fromkeys(re.findall(r'name="status_(\d+)"', form))]
    fields += [(f"value_{item_id}", "") for item_id in re.findall(r'name="value_(\d+)"', form)]
    body, content_type = multipart(fields, {"plate_camera": ("plate.jpg", photo, "image/jpeg")})
    result["upload_bytes"] = len(body)
    for attempt in range(1 + MAX_RETRIES):
        result["attempts"] = attempt + 1
        status, answer, seconds = client.request(f"/f/{token}/submit", body,
                                                 {"Content-Type": content_type, "X-Submit-Mode": "async"})
        result["latencies"].append(seconds)
        try:
            ok = status == 200 and json.loads(answer).get("ok") is True
        except ValueError:
            ok = False
        if ok:
            result["ok"] = True
            result["first_ok"] = attempt == 0
            result["finished_at"] = time.perf_counter()
            return result
        result["errors"].append(f"第 {attempt + 1} 次：状态 {status} {answer[:120].decode('utf-8', 'replace')}")
        if status == GUARD_REFUSED_STATUS:
            result["guard_refused"] += 1
            return result          # 要过滑块或超出限额：重发也一样被拦，不再重试
        time.sleep(2)
    return result


# ---------------------------------------------------------------- 队列采样

class QueueMonitor(threading.Thread):
    """压测期间定时采样两端队列：记录最大积压与最老等待。"""

    def __init__(self, collector, ops_key, admin):
        super().__init__(daemon=True)
        self.collector, self.ops_key, self.admin = collector, ops_key, admin
        self.samples = []
        self.stopping = threading.Event()

    def collector_stats(self):
        if not self.ops_key:
            return None
        status, body, _ = self.collector.request(f"/ops/queue.json?key={urllib.parse.quote(self.ops_key)}")
        return json.loads(body) if status == 200 else None

    def main_stats(self):
        status, body, _ = self.admin.request("/queue.json")
        return json.loads(body) if status == 200 else None

    def run(self):
        while not self.stopping.is_set():
            collector, main = self.collector_stats(), self.main_stats()
            self.samples.append({"t": time.perf_counter(), "collector": collector, "main": main})
            self.stopping.wait(MONITOR_INTERVAL_SECONDS)

    def peak(self, side, key):
        values = [sample[side][key] for sample in self.samples if sample[side]]
        return max(values) if values else None


# ---------------------------------------------------------------- 报告

def percentile(values, fraction):
    if not values:
        return None
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(round(fraction * (len(ordered) - 1))))]


def build_report(args, results, photo_bytes, timings, monitor, environment_note):
    first_latencies = [r["latencies"][0] for r in results if r["latencies"]]
    ok_latencies = [r["latencies"][-1] for r in results if r["ok"]]
    succeeded = sum(1 for r in results if r["ok"])
    first_ok = sum(1 for r in results if r["first_ok"])
    upload = statistics.mean(r["upload_bytes"] for r in results if r["upload_bytes"]) if results else 0
    guard_refused = sum(r.get("guard_refused", 0) for r in results)

    def seconds(value):
        return "—" if value is None else f"{value:.2f} 秒"
    lines = [
        f"### 压测结果（{datetime.now(timezone.utc):%Y-%m-%d %H:%M} UTC）",
        "",
        f"- 环境：{environment_note}",
        f"- 口径：{args.users} 人在 {args.duration} 秒内提交（提交时刻均匀随机），每份带 1 张铭牌照 "
        f"{photo_bytes / 1048576:.2f} MB（4000×3000 JPEG），整个请求平均 {upload / 1048576:.2f} MB",
        f"- 实际提交窗口：第一份到最后一份收妥 {timings['submit_window']:.0f} 秒",
        "",
        "| 指标 | 数值 |",
        "| --- | --- |",
        f"| 首次提交成功率 | {first_ok}/{len(results)}（{first_ok * 100 / max(len(results), 1):.1f}%） |",
        f"| 最终成功率（含页面式重试，最多 {MAX_RETRIES} 次） | {succeeded}/{len(results)}"
        f"（{succeeded * 100 / max(len(results), 1):.1f}%） |",
        f"| 提交接口响应时间 p50 / p90 / p95 / p99 | {seconds(percentile(first_latencies, 0.5))} / "
        f"{seconds(percentile(first_latencies, 0.9))} / {seconds(percentile(first_latencies, 0.95))} / "
        f"{seconds(percentile(first_latencies, 0.99))} |",
        f"| 提交接口响应时间 最短 / 平均 / 最长 | {seconds(min(first_latencies) if first_latencies else None)} / "
        f"{seconds(statistics.mean(first_latencies) if first_latencies else None)} / "
        f"{seconds(max(first_latencies) if first_latencies else None)} |",
        f"| 采集端队列峰值积压 / 最老等待峰值 | {monitor.peak('collector', 'waiting')} 条 / "
        f"{seconds(monitor.peak('collector', 'oldest_wait_seconds'))} |",
        f"| 主系统队列峰值积压 / 最老等待峰值 | {monitor.peak('main', 'waiting')} 条 / "
        f"{seconds(monitor.peak('main', 'oldest_wait_seconds'))} |",
        f"| 最后一份收妥 → 采集端打包消化完 | {seconds(timings.get('collector_drained'))} |",
        f"| 最后一份收妥 → 主系统全部导入 | {seconds(timings.get('main_imported'))} |",
        f"| 最后一份收妥 → 主系统照片全部处理完 | {seconds(timings.get('main_drained'))} |",
        f"| 被防滥用拦下（滑块或限额，工单 #9；同一出口交接班应为 0） | {guard_refused} 次 |",
        "",
        "说明：响应时间是「整个请求」的耗时，包含照片上传（压测客户端与服务在同一台机器/网络，上传本身很快；"
        "现场手机网络下上传时间另计，见 PR 里的断点续传评估）。摆渡间隔 FERRY_INTERVAL 计入主系统各项时长。",
    ]
    failures = [r for r in results if not r["ok"]]
    if failures:
        lines += ["", f"失败明细（前 10 条，共 {len(failures)} 条）："]
        lines += [f"- {'; '.join(r['errors'])}" for r in failures[:10]]
    return "\n".join(lines) + "\n"


# ---------------------------------------------------------------- 主流程

def main():
    parser = argparse.ArgumentParser(description="交班峰值压测（工单 #2）")
    parser.add_argument("--collector-url", default="http://localhost:5001")
    parser.add_argument("--main-url", default="http://localhost:5002")
    parser.add_argument("--users", type=int, default=300, help="操作者人数（每人一台压测设备、一份提交）")
    parser.add_argument("--duration", type=int, default=600, help="提交时刻分布的时长（秒）")
    parser.add_argument("--photo-mb", type=float, default=3.5, help="样例铭牌照大小（MB）")
    parser.add_argument("--concurrency", type=int, default=300, help="客户端最多同时进行的操作者数")
    parser.add_argument("--ops-key", default=os.environ.get("COLLECTOR_OPS_KEY", ""), help="采集端运维口令（看采集端队列）")
    parser.add_argument("--drain-timeout", type=int, default=1800, help="等待两端队列消化完的最长秒数")
    parser.add_argument("--min-success", type=float, default=100.0, help="最终成功率低于该百分比时退出码为 1")
    parser.add_argument("--report", default="", help="Markdown 报告写到这个文件（默认只打印）")
    parser.add_argument("--json", default="", help="原始结果写到这个 JSON 文件")
    parser.add_argument("--auth-url", default="", help="Authelia 门户地址；给了就经 Authelia 登录管理端")
    parser.add_argument("--insecure", action="store_true", help="接受自签证书（演示环境）")
    parser.add_argument("--environment-note", default="docker compose（GitHub Actions ubuntu-latest 运行器）",
                        help="报告里写明的运行环境")
    args = parser.parse_args()
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")

    AUTH.update(auth_url=args.auth_url or None, insecure=args.insecure)
    admin = Client(args.main_url)
    default_user, default_password = ("it_admin", "demo-only-Passw0rd") if args.auth_url else ("admin", "admin123")
    if not admin.login(os.environ.get("LOAD_ADMIN_USER", default_user),
                       os.environ.get("LOAD_ADMIN_PASSWORD", default_password)):
        raise SystemExit("主系统管理员登录失败")
    batch = datetime.now(timezone.utc).strftime("%m%d%H%M")
    print(f"① 导入 {args.users} 台压测设备（批次 {batch}）", flush=True)
    devices = prepare_devices(admin, batch, args.users)
    collector = Client(args.collector_url)
    print("② 等待配置包经摆渡下发到采集端", flush=True)
    wait_for("采集端收到压测设备", lambda: collector.request(f"/f/{devices[-1][1]}")[0] == 200, 180)
    _, baseline_body, _ = admin.request("/queue.json")
    # 按已入账记录条数计（工单 #8 起一个摆渡包可装多条记录，包数对不上提交份数）
    baseline_imported = json.loads(baseline_body)["imported_records"]
    photo = make_sample_photo(int(args.photo_mb * 1048576))
    print(f"③ 开始压测：{args.users} 人 / {args.duration} 秒，照片 {len(photo) / 1048576:.2f} MB", flush=True)

    schedule = random.Random(42)
    offsets = sorted(schedule.uniform(0, args.duration) for _ in devices)
    monitor = QueueMonitor(collector, args.ops_key, admin)
    monitor.start()
    test_started = time.perf_counter()
    with ThreadPoolExecutor(max_workers=args.concurrency) as pool:
        futures = [pool.submit(operate, args.collector_url, device_token, unique_photo(photo, index), offset, test_started)
                   for index, ((_code, device_token), offset) in enumerate(zip(devices, offsets))]
        results = []
        for done, future in enumerate(futures, start=1):
            results.append(future.result())
            if done % 50 == 0:
                print(f"   已完成 {done}/{len(futures)}", flush=True)
    finished = [r["finished_at"] for r in results if r.get("finished_at")]
    last_received = max(finished) if finished else time.perf_counter()
    timings = {"submit_window": (last_received - test_started - min(offsets)) if finished else 0.0}
    succeeded = sum(1 for r in results if r["ok"])
    print(f"④ 提交结束：成功 {succeeded}/{len(results)}；等待两端队列消化", flush=True)

    drained = True
    try:
        if args.ops_key:
            wait_for("采集端队列清空", lambda: (monitor.collector_stats() or {}).get("waiting") == 0, args.drain_timeout)
            timings["collector_drained"] = time.perf_counter() - last_received

        def main_imported():
            stats = monitor.main_stats() or {}
            return stats.get("imported_records", 0) - baseline_imported >= succeeded
        wait_for("主系统导入本批全部提交", main_imported, args.drain_timeout)
        timings["main_imported"] = time.perf_counter() - last_received

        def main_drained():
            stats = monitor.main_stats() or {}
            return stats.get("waiting") == 0 and stats.get("unprocessed_photos") == 0
        wait_for("主系统队列清空、照片处理完", main_drained, args.drain_timeout)
        timings["main_drained"] = time.perf_counter() - last_received
    except TimeoutError as error:
        print(f"   {error}", flush=True)
        drained = False
    monitor.stopping.set()
    monitor.join(timeout=10)

    report = build_report(args, results, len(photo), timings, monitor, args.environment_note)
    print("\n" + report, flush=True)
    if args.report:
        with open(args.report, "w", encoding="utf-8") as handle:
            handle.write(report)
    if args.json:
        with open(args.json, "w", encoding="utf-8") as handle:
            json.dump({"results": results, "timings": timings, "samples": monitor.samples}, handle, ensure_ascii=False)
    success_rate = succeeded * 100 / max(len(results), 1)
    guard_refused = sum(r["guard_refused"] for r in results)
    if guard_refused:
        print(f"同一出口交接班被防滥用拦下 {guard_refused} 次：滑块或限额阈值需要调整（工单 #9）", flush=True)
    return 0 if drained and success_rate >= args.min_success and not guard_refused else 1


if __name__ == "__main__":
    sys.exit(main())
