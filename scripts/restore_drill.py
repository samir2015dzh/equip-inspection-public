# -*- coding: utf-8 -*-
"""恢复演练脚本（工单 #7 第 5、7 条验收）：把备份真的恢复一遍，恢复后跑通冒烟，并给出摆渡包重放对账。

在双端架构里的位置：测试工具，与 scripts/smoke_e2e.py 一样从外部用 HTTP 驱动采集端与主系统（走真人操作的路），
只有「干净环境恢复」一步调用主系统的恢复命令行（新机器上部署方就是这样恢复的）。

用法（在仓库根目录执行）：
    python scripts/restore_drill.py [--keep]
在仓库内 .drill-run/ 下建两套临时环境，全部本地起进程（种子、摆渡、采集端网页与后台、主系统网页与后台）：
  环境 A（原环境）：
    1. 跑一遍端到端冒烟，造出数据（设备、点检记录、照片、异常事件、标红……）；
    2. 管理员在「备份与恢复」页点「立即备份」，等后台备份完成、生成后校验通过，记下备份点 T；
    3. T 之后：两台样例设备经采集端各提交一次点检，摆渡导入主系统（这就是恢复后要靠重放补回的外网数据）；
    4. 管理员在页面上二次确认、恢复到 T；等恢复完成，读恢复记录里的重放对账：应补回 2、未补回 0，
       并确认这两份点检记录回到了主系统；
    5. 恢复后在原环境上再跑一遍端到端冒烟。
  环境 B（干净环境：空数据目录、新的摆渡与采集端）：
    6. 用命令行 python -m main.backup restore <T> --backup-dir <A 的备份目录> 恢复（干净环境没有现状，无需恢复前备份，
       也没有已导入归档可重放）；
    7. 起全套进程，核对 A 在 T 时已有的点检记录都在，再跑一遍端到端冒烟。
任何一步不满足即退出码 1，并打印各进程日志末尾。最后输出一段可直接贴进 PR 的结果摘要。
"""
import argparse
import os
import re
import shutil
import subprocess
import sys
import uuid
from datetime import datetime

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from smoke_e2e import (REPO_ROOT, Browser, SmokeFailure, _remove_best_effort, check, free_port,  # noqa: E402
                       make_plate_photo, run_scenario, wait_until)

# 备份、恢复都在后台进程里跑：小数据量几秒完成，留足余量
BACKUP_WAIT_SECONDS = 120
SERVICES = (("ferry", "ferry.ferry", None), ("collector", "collector.app", "collector"),
            ("collector-worker", "collector.worker", None), ("main", "main.app", "main"),
            ("main-worker", "main.worker", None))


class Stack:
    """一套本地自起的环境：数据目录、端口、进程。"""

    def __init__(self, workdir, name):
        self.root = os.path.join(workdir, name)
        bus = os.path.join(self.root, "bus")
        self.ports = {"collector": free_port(), "main": free_port()}
        self.env = dict(os.environ,
                        PYTHONPATH=REPO_ROOT, PYTHONIOENCODING="utf-8", PYTHONDONTWRITEBYTECODE="1",
                        FERRY_PASSPHRASE="drill-" + uuid.uuid4().hex, SEED_DEMO_ACCOUNTS="1", MAIN_EMERGENCY_LOGIN="1",
                        MAIN_DATA=os.path.join(self.root, "main-data"),
                        COLLECTOR_DATA=os.path.join(self.root, "collector-data"),
                        MAIN_BACKUP_DIR=os.path.join(self.root, "main-backups"),
                        FERRY_OUTBOX=os.path.join(bus, "outbox"), FERRY_INBOX=os.path.join(bus, "inbox"),
                        CONFIG_OUTBOX=os.path.join(bus, "config-outbox"), CONFIG_INBOX=os.path.join(bus, "config-inbox"),
                        FERRY_INTERVAL="2", COLLECTOR_CONFIG_POLL_SECONDS="2", MAIN_IMPORT_POLL_SECONDS="3",
                        COLLECTOR_PUBLIC_URL=f"http://127.0.0.1:{self.ports['collector']}")
        self.processes = []
        os.makedirs(self.root)

    @property
    def main_url(self):
        return f"http://127.0.0.1:{self.ports['main']}"

    @property
    def collector_url(self):
        return f"http://127.0.0.1:{self.ports['collector']}"

    def run(self, *args):
        result = subprocess.run([sys.executable, *args], cwd=REPO_ROOT, env=self.env, capture_output=True,
                                text=True, encoding="utf-8")
        if result.returncode != 0:
            raise SmokeFailure(f"命令 {' '.join(args)} 失败：\n{result.stdout}\n{result.stderr}")
        return result.stdout

    def start(self):
        for name, module, port_key in SERVICES:
            log = open(os.path.join(self.root, f"{name}.log"), "a", encoding="utf-8")
            env = dict(self.env, PORT=str(self.ports[port_key])) if port_key else self.env
            self.processes.append((name, subprocess.Popen([sys.executable, "-m", module], cwd=REPO_ROOT, env=env,
                                                          stdout=log, stderr=subprocess.STDOUT), log))
        for url in (self.collector_url, self.main_url):
            wait_until(f"{url} 就绪", lambda url=url: Browser(url).request("/healthz")[0] == 200, seconds=30, interval=1)

    def stop(self):
        for _name, process, log in self.processes:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
            log.close()
        self.processes = []

    def dump_logs(self):
        for name, _module, _port in SERVICES:
            path = os.path.join(self.root, f"{name}.log")
            if os.path.exists(path):
                with open(path, encoding="utf-8", errors="replace") as handle:
                    print(f"---- {os.path.basename(self.root)}/{name}.log 末尾 ----\n" + "".join(handle.readlines()[-30:]))


def admin_browser(stack):
    admin = Browser(stack.main_url)
    check(admin.login("admin", "admin123"), "管理员登录")
    return admin


def device_tokens(admin, codes):
    """样例设备的填表令牌：{设备编号: 令牌}。"""
    _, page = admin.request("/devices")
    tokens = {}
    for code in codes:
        match = re.search(rf"<td>{re.escape(code)}</td>.*?/devices/(\d+)\"", page, re.S)
        check(match is not None, f"设备名单里有样例设备 {code}")
        _, detail = admin.request(f"/devices/{match.group(1)}")
        tokens[code] = re.search(r"/f/([A-Za-z0-9_\-]+)", detail).group(1)
    return tokens


def collector_submit(collector_url, token, signer):
    """在采集端给一台设备按页面默认班次提交一份全「正常」的点检（带铭牌照）。"""
    operator = Browser(collector_url)
    wait_until("采集端填表页可打开", lambda: operator.request(f"/f/{token}")[0] == 200)
    _, form = operator.request(f"/f/{token}")
    if "不是，我填当前班" in form:
        _, form = operator.request(re.search(r'href="(/f/[^"]+)">不是，我填当前班', form).group(1))
    fields = [("biz_date", re.search(r'name="biz_date" value="([^"]+)"', form).group(1)),
              ("shift_key", re.search(r'name="shift_key" value="([^"]+)"', form).group(1)),
              ("open_id", re.search(r'name="open_id" value="([^"]+)"', form).group(1)), ("signer", signer)]
    for item_id in dict.fromkeys(re.findall(r'name="status_(\d+)"', form)):
        fields.append((f"status_{item_id}", "normal"))
    for item_id in re.findall(r'type="number"[^>]*name="value_(\d+)"', form):
        fields.append((f"value_{item_id}", "0.5"))
    status, page = operator.request(f"/f/{token}/submit", fields,
                                    {"plate_camera": ("plate.jpg", make_plate_photo(datetime.now()), "image/jpeg")})
    check(status == 200 and "提交成功" in page, f"采集端提交成功（{signer}）")


def submissions_page(admin):
    return admin.request("/submissions")[1]


def wait_backup_done(admin):
    """点「立即备份」后等后台做完，返回备份编号。"""
    def done():
        _, page = admin.request("/backup")
        match = re.search(r"<td>立即备份</td><td></td><td>admin</td>\s*<td>[^<]*</td>\s*<td class=\"(\w+)\">", page)
        return page if match and match.group(1) in ("green", "red") else None
    page = wait_until("后台完成立即备份", done, seconds=BACKUP_WAIT_SECONDS)
    check('<td class="green">已完成</td>' in page, "立即备份成功")
    backup_id = re.search(r"<tr><td>(\d{8}-\d{6}-manual(?:-\d+)?)</td>", page).group(1)
    row = re.search(rf"<tr><td>{backup_id}</td>.*?</tr>", page, re.S).group(0)
    check('class="green">通过' in row, f"备份 {backup_id} 生成后自动校验通过")
    return backup_id, page


def read_restore_record(page):
    replay = re.search(r"重放 (\d+) 个包：新导入 (\d+)、重复 (\d+)、拒收 (\d+)、拦截 (\d+) 条<br>\s*对账：应补回 (\d+) 条，"
                       r"<span class=\"\w+\">未补回 (\d+)", page)
    check(replay is not None, "恢复记录里有重放对账")
    keys = ("candidates", "imported", "duplicate", "rejected", "held", "expected", "missing")
    return dict(zip(keys, (int(value) for value in replay.groups())))


def drill(workdir):
    report = []
    stack_a = Stack(workdir, "A")
    stacks = [stack_a]
    try:
        print("== 环境 A：种子、起进程、跑冒烟造数据", flush=True)
        stack_a.run("-m", "seed.seed")
        stack_a.start()
        run_scenario(stack_a.collector_url, stack_a.main_url, "admin", "admin123",
                     inbox_dir=stack_a.env["FERRY_INBOX"])
        admin = admin_browser(stack_a)

        print("== 环境 A：页面上立即备份", flush=True)
        status, page = admin.request("/backup/run", {"csrf_token": admin.csrf("/backup")})
        check(status == 200 and "已提交「立即备份」" in page, "立即备份请求已登记，当场提示")
        backup_id, _ = wait_backup_done(admin)
        before_count = len(re.findall(r"/submissions/\d+\"", submissions_page(admin)))
        report.append(f"备份点：{backup_id}（环境 A 页面「立即备份」，生成后自动校验通过）")

        print("== 环境 A：备份点之后，两台样例设备经采集端提交点检并摆渡导入", flush=True)
        tokens = device_tokens(admin, ("101-01", "201-01"))
        signers = []
        for code, token in tokens.items():
            signer = f"演练{code}-{uuid.uuid4().hex[:4]}"
            collector_submit(stack_a.collector_url, token, signer)
            signers.append(signer)

        def all_imported():
            admin.request("/ferry/import-now", {"csrf_token": admin.csrf("/ferry")})
            page = submissions_page(admin)
            return page if all(signer in page for signer in signers) else None
        wait_until("备份点之后的两份点检导入主系统", all_imported)

        print("== 环境 A：页面上二次确认、恢复到备份点", flush=True)
        status, page = admin.request(f"/backup/{backup_id}/restore")
        check(status == 200 and "需要人工重做的" in page, "恢复确认页讲清恢复的影响")
        status, page = admin.request(f"/backup/{backup_id}/restore",
                                     {"csrf_token": admin.csrf(f"/backup/{backup_id}/restore"), "understood": "1",
                                      "typed_id": backup_id})
        check(status == 200 and "已提交「恢复」" in page, "恢复请求已登记")

        def restored():
            status, page = admin.request("/backup")
            if status != 200 or "恢复记录" not in page:
                return None
            record = re.search(r"<h3>恢复记录</h3>.*?<tr><td>(.*?)</tr>", page, re.S)
            return page if record and ('class="green">成功' in record.group(1) or 'class="red">失败' in record.group(1)) \
                else None
        page = wait_until("后台完成恢复（含恢复前自动备份与重放）", restored, seconds=BACKUP_WAIT_SECONDS)
        record = re.search(r"<h3>恢复记录</h3>.*?<tr><td>(.*?)</tr>", page, re.S).group(1)
        check('class="green">成功' in record, "恢复成功")
        safety = re.search(r"\d{8}-\d{6}-pre-restore(?:-\d+)?", record)
        check(safety is not None, "恢复前已自动备份当前状态")
        numbers = read_restore_record(page)
        check(numbers["expected"] == 2 and numbers["missing"] == 0 and numbers["imported"] == 2,
              f"重放对账：应补回 {numbers['expected']}、新导入 {numbers['imported']}、未补回 {numbers['missing']}")
        page = submissions_page(admin)
        check(all(signer in page for signer in signers), "备份点之后的两份点检经重放回到主系统")
        report.append(f"恢复（环境 A 页面二次确认）：成功；恢复前自动备份 {safety.group(0)}")
        report.append(f"重放对账：归档中晚于备份点的包 {numbers['candidates']} 个 → 按条新导入 {numbers['imported']}、"
                      f"已在库重复 {numbers['duplicate']}、拒收 {numbers['rejected']}、拦截 {numbers['held']}；"
                      f"恢复前主库里备份点之后入账的 {numbers['expected']} 条记录，未补回 {numbers['missing']} 条")

        print("== 环境 A：恢复后再跑一遍冒烟", flush=True)
        run_scenario(stack_a.collector_url, stack_a.main_url, "admin", "admin123", inbox_dir=stack_a.env["FERRY_INBOX"])
        report.append("恢复后环境 A 端到端冒烟：通过")
        stack_a.stop()

        print("== 环境 B（干净环境）：命令行恢复", flush=True)
        stack_b = Stack(workdir, "B")
        stacks.append(stack_b)
        output = stack_b.run("-m", "main.backup", "restore", backup_id, "--backup-dir", stack_a.env["MAIN_BACKUP_DIR"],
                             "--actor", "恢复演练", "--yes")
        check(f"已恢复到备份点 {backup_id}" in output, "干净环境命令行恢复成功")
        print("  " + output.strip().splitlines()[-1], flush=True)
        stack_b.start()
        admin_b = admin_browser(stack_b)
        count_b = len(re.findall(r"/submissions/\d+\"", submissions_page(admin_b)))
        check(count_b == before_count, f"干净环境里的点检记录与备份点一致（{count_b} 条）")
        status, page = admin_b.request("/backup")
        check(status == 200 and backup_id in page, "干净环境的备份清单里能看到原备份目录的备份点")
        run_scenario(stack_b.collector_url, stack_b.main_url, "admin", "admin123", inbox_dir=stack_b.env["FERRY_INBOX"])
        report.append(f"干净环境 B（空数据目录、新采集端）：命令行恢复到 {backup_id} 成功，点检记录 {count_b} 条与备份点一致；"
                      f"端到端冒烟：通过")
        stack_b.stop()
    except (SmokeFailure, subprocess.CalledProcessError) as failure:
        print(f"\n恢复演练失败：{failure}", flush=True)
        for stack in stacks:
            stack.stop()
            stack.dump_logs()
        return 1, report
    finally:
        for stack in stacks:
            stack.stop()
    return 0, report


def main():
    parser = argparse.ArgumentParser(description="恢复演练（工单 #7）")
    parser.add_argument("--keep", action="store_true", help="保留临时数据目录")
    args = parser.parse_args()
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")
    workdir = os.path.join(REPO_ROOT, ".drill-run", datetime.now().strftime("%Y%m%d-%H%M%S"))
    os.makedirs(workdir)
    code, report = drill(workdir)
    print("\n恢复演练" + ("通过" if code == 0 else "未通过") + "：\n" + "\n".join(f"- {line}" for line in report), flush=True)
    if args.keep or code:
        print(f"现场保留在 {os.path.relpath(workdir, REPO_ROOT)}", flush=True)
    else:
        shutil.rmtree(workdir, onexc=_remove_best_effort)
        try:
            os.rmdir(os.path.dirname(workdir))
        except OSError:
            pass
    return code


if __name__ == "__main__":
    sys.exit(main())
