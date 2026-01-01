# -*- coding: utf-8 -*-
"""主系统业务流程测试：用伪造的摆渡包驱动导入，用 Flask 测试客户端驱动页面。

覆盖评审确认的缺陷修复：版本乱序、事业部隔离与角色权限、CSRF、XSS 转义、
应检班次/设备状态不追溯、铭牌照查重（跨班标红、同班不标红）、异常事件开关与设备员确认恢复、
照片访问控制、模板重新导入保留点检项编号；
工单 #2：导入优先于照片处理、原图只读不压缩、工作副本压缩、指纹独立库、原图到期轮换后查重照常、
暂时性故障不拒收包、「立即收件」只登记不导入、队列页权限与磁盘水位告警；
工单 #3：信任网关身份头（口令不符不信）、身份→角色/事业部映射（设备员兼管多事业部）、无映射只给无权限页、
映射页只归管理员且变更留痕、应急登录默认关闭且使用留痕；
工单 #4（RulingsTests）：Q1 当天生效不追溯已出结论的班次、班后迟交护栏内算原班次并改记已冻结漏检、超护栏不计完成、
提前填写计入完成、窗口关闭只提醒、漏检冻结、事后补报（改记留痕、分开计数、超限通知、封账截止）、后台更正与事件链重算、
期后修订单与修订版汇总包、误填待确认作废与误报作废、改单沿用铭牌照/故障照与复核状态联动、停用作废令牌与
未关闭事件二选一、调拨后归属固化与历史可见授权、照片清理保护；
工单 #6（QrTokenTests）：令牌作废重发须填原因、全程留痕、新旧对应、旧令牌永不复用、按事业部隔离；配置包下发作废清单；
导入层即刻拦截作废后仍用旧令牌的提交（作废前收妥的照常入账）；标签页与 PDF（按组分页、核对单/分隔签、从第几格开始）。
工单 #8（FerryDefenseTests）：同包多条逐条导入与按记录编号去重、坏记录单独拒收、晚到记录标迟到并重算、
拦截记录由本事业部放行或作废、心跳断流红条与「待摆渡确认」及恢复后补判、双端时钟偏移告警、坏心跳拒收、
解不开的 HEIC 原样保存并标「格式待人工核查」、未知格式存为 .bin、真实 HEIC 照常处理、配置包白名单自检。
工单 #9（SupplementImportTests）：非原终端的追加异常补充上报另存不改原记录、开异常事件并通知设备员、
同班原记录改回正常不关这段异常、下一班正常才关、不计本班完成、重放去重、详情页单列、作废令牌照样拦截。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
数据目录建在仓库内 .test-run/（已被 .gitignore 忽略），测试结束删除。
"""
import base64
import io
import json
import os
import shutil
import sqlite3
import stat
import unittest
import uuid
from datetime import datetime, timedelta
from unittest import mock

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
TEST_DIR = os.path.join(REPO_ROOT, ".test-run", uuid.uuid4().hex[:8])
os.environ.update({
    "MAIN_DATA": os.path.join(TEST_DIR, "main"), "FERRY_INBOX": os.path.join(TEST_DIR, "inbox"),
    "CONFIG_OUTBOX": os.path.join(TEST_DIR, "config-outbox"), "FERRY_PASSPHRASE": "test-passphrase",
    "SEED_DEMO_ACCOUNTS": "1", "MAIN_EMERGENCY_LOGIN": "1", "AUTH_GATEWAY_SECRET": "test-gateway-secret",
})

from PIL import Image  # noqa: E402  （环境变量必须先于业务模块设置）

from common.business_calendar import FACTORY_TIMEZONE, factory_now, shift_of, shift_times  # noqa: E402
from common.ferry_package import KIND_SUBMISSION, build_package, list_ready_packages, open_package, write_package_atomically  # noqa: E402
from main import database  # noqa: E402
from main.app import create_app  # noqa: E402
from main.ferry_import import import_inbox  # noqa: E402
from main.reporting import ensure_previous_month_package  # noqa: E402
from common.business_calendar import inspection_month_of, is_month_sealed, previous_inspection_month  # noqa: E402
from openpyxl import Workbook  # noqa: E402
from seed import seed  # noqa: E402
from common.task_queue import PRIORITY_HIGH, STATE_PENDING, process_available  # noqa: E402
from main import fingerprint_store, photo_store  # noqa: E402
from main import ferry_import  # noqa: E402
from main.ferry_import import collect_inbox, task_handlers  # noqa: E402


def photo_bytes(seed_value):
    """生成一张确定内容的 JPEG（同一 seed_value 得到同一张照片）。"""
    image = Image.new("RGB", (64, 48), (seed_value * 37 % 256, seed_value * 91 % 256, 120))
    for x in range(0, 64, 8):
        image.paste((seed_value * 13 % 256, 20, x * 4 % 256), (x, 0, x + 4, 48))
    buffer = io.BytesIO()
    image.save(buffer, "JPEG")
    return buffer.getvalue()


def tearDownModule():
    # 本文件所有测试类共用一个数据目录，全部跑完再删
    shutil.rmtree(TEST_DIR, ignore_errors=True)


class MainFlowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        seed.main()
        cls.app = create_app()
        cls.app.config["TESTING"] = True
        connection = database.connect()
        # 把样例设备的建档时间与初始班次计划挪到 30 天前，过去的班次才算应检
        back = (factory_now() - timedelta(days=30)).isoformat(timespec="seconds")
        connection.execute("UPDATE devices SET created_at=?", (back,))
        # 登记时刻也一并挪回去：工单 #4 第 1 条起，班次只采用「出结论之前已登记」的设置
        connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE note='建档'",
                           (back[:10], back))
        connection.execute("UPDATE device_status_periods SET first_day=?, set_at=?", (back[:10], back))
        connection.commit()
        cls.devices = {row["code"]: row for row in connection.execute("SELECT * FROM devices")}
        cls.items = connection.execute("SELECT * FROM template_items WHERE active=1 ORDER BY seq").fetchall()
        connection.close()
        cls.yesterday = factory_now().date() - timedelta(days=1)


    # ---- 辅助

    def client_as(self, username, password):
        client = self.app.test_client()
        with client.session_transaction() as session:
            session["csrf_token"] = "test-csrf"
        response = client.post("/login", data={"username": username, "password": password, "csrf_token": "test-csrf"})
        self.assertEqual(response.status_code, 302, f"{username} 登录失败")
        with client.session_transaction() as session:  # 登录会清空会话（防会话固定），重新放入测试用 CSRF 令牌
            session["csrf_token"] = "test-csrf"
        return client

    def post(self, client, path, data=None, **kwargs):
        return client.post(path, data={**(data or {}), "csrf_token": "test-csrf"}, **kwargs)

    def submit(self, code, day, shift_key, version, received_at, statuses=None, plate=None, signer="张三",
               edit_reason="", misfiled=(), fault_photos=None):
        """伪造一个采集端提交包放进收件箱并导入。statuses: {点检项序号: (状态, 数值)}；
        misfiled：注明「误填」的点检项序号；fault_photos：{点检项序号: 照片字节}。"""
        statuses, fault_photos = statuses or {}, fault_photos or {}
        results = []
        for item in self.items:
            status, value = statuses.get(item["seq"], ("normal", ""))
            fault = fault_photos.get(item["seq"])
            results.append({"item_id": item["id"], "item_name": item["name"], "status": status, "value": value,
                            "note": "", "misfiled": item["seq"] in misfiled,
                            "fault_photo": {"data_b64": base64.b64encode(fault).decode(), "ext": "jpg"} if fault else None})
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": version,
                   "signer": signer, "received_at": received_at.isoformat(), "edit_reason": edit_reason,
                   "discovered_at": "", "results": results, "form_opened_at": received_at.isoformat(),
                   "plate_photo": {"data_b64": base64.b64encode(plate).decode(), "ext": "jpg"} if plate else None}
        _, filename, data = build_package(KIND_SUBMISSION, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        return import_inbox()

    def at(self, day, clock):
        return datetime.fromisoformat(f"{day}T{clock}").replace(tzinfo=FACTORY_TIMEZONE)

    def query(self, sql, args=()):
        connection = database.connect()
        try:
            return connection.execute(sql, args).fetchall()
        finally:
            connection.close()

    # ---- 测试

    def test_out_of_order_versions_keep_newest_current(self):
        day = self.yesterday - timedelta(days=3)
        self.submit("101-02", day, "night", 2, self.at(day, "01:10:00"), plate=photo_bytes(1))
        self.submit("101-02", day, "night", 1, self.at(day, "01:00:00"), plate=photo_bytes(1))
        rows = self.query("SELECT version, record_state FROM submissions WHERE device_id=? AND biz_date=? ORDER BY version",
                          (self.devices["101-02"]["id"], str(day)))
        self.assertEqual([(r["version"], r["record_state"]) for r in rows], [(1, "superseded"), (2, "current")])

    def test_role_permissions_and_division_scope(self):
        staff = self.client_as("staff_jj", "staff123")
        self.assertEqual(self.post(staff, "/templates").status_code, 403)          # 模板归管理员
        self.assertEqual(staff.get(f"/devices/{self.devices['201-01']['id']}").status_code, 404)  # 别的事业部
        self.assertEqual(staff.get(f"/devices/{self.devices['101-01']['id']}").status_code, 200)
        self.assertNotIn("201-01", staff.get("/devices").get_data(as_text=True))
        self.assertNotIn("201-01", staff.get("/matrix").get_data(as_text=True))
        # 工单 #6 第 3 条：设备员可管本事业部设备的二维码，别的事业部的一律 404（不泄露设备是否存在）
        self.assertEqual(staff.get(f"/devices/{self.devices['101-01']['id']}/qr.png").status_code, 200)
        self.assertEqual(staff.get(f"/devices/{self.devices['201-01']['id']}/qr.png").status_code, 404)

    def test_csrf_required(self):
        client = self.client_as("admin", "admin123")
        response = client.post("/devices/add", data={"code": "X-1", "name": "x", "division": "精密加工事业部"})
        self.assertEqual(response.status_code, 400)

    def test_operator_text_is_escaped(self):
        day = self.yesterday - timedelta(days=5)
        self.submit("101-03", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(3),
                    signer="<script>alert(1)</script>")
        page = self.client_as("dept", "dept123").get("/submissions").get_data(as_text=True)
        self.assertNotIn("<script>alert(1)</script>", page)
        self.assertIn("&lt;script&gt;", page)

    def test_shift_plan_and_status_changes_do_not_rewrite_history(self):
        device = self.devices["201-03"]
        day = self.yesterday
        admin = self.client_as("admin", "admin123")
        before = admin.get(f"/reports?mode=day&date={day}").get_data(as_text=True)
        self.assertIn("201-03", before)  # 昨天三班都没填 → 漏检
        today = factory_now().date()
        self.post(admin, f"/devices/{device['id']}/shift-plan", {"shifts": ["early"], "effective_date": str(today)})
        response = self.post(admin, f"/devices/{device['id']}/shift-plan",
                             {"shifts": ["early"], "effective_date": str(day)}, follow_redirects=True)
        self.assertIn("生效日最早只能是今天", response.get_data(as_text=True))   # 工单 #4 第 1 条：当天生效，不许回溯
        self.post(admin, f"/devices/{device['id']}/status", {"status": "封存", "first_day": str(factory_now().date()),
                                                            "note": "测试封存"})
        after = admin.get(f"/reports?mode=day&date={day}").get_data(as_text=True)
        marker = "<tr><td>201-03 "
        self.assertEqual(before.split(marker, 1)[1].split("</tr>")[0], after.split(marker, 1)[1].split("</tr>")[0])

    def test_duplicate_plate_photo_flagged_across_shifts_only(self):
        code, day = "201-02", self.yesterday - timedelta(days=2)
        photo = photo_bytes(7)
        self.submit(code, day, "early", 1, self.at(day, "09:00:00"), plate=photo)
        self.submit(code, day, "early", 2, self.at(day, "09:30:00"), plate=photo)   # 同班重传：不算重复
        self.submit(code, day, "mid", 1, self.at(day, "17:00:00"), plate=photo)     # 跨班复用：标红
        flags = self.query("SELECT s.shift_key FROM flags f JOIN submissions s ON s.id=f.submission_id "
                           "WHERE f.device_id=? AND f.kind='铭牌照片重复使用'", (self.devices[code]["id"],))
        self.assertEqual([f["shift_key"] for f in flags], ["mid"])
        evidence = self.query("SELECT evidence_level FROM submissions WHERE device_id=? AND shift_key='mid' AND biz_date=?",
                              (self.devices[code]["id"], str(day)))
        self.assertEqual(evidence[0]["evidence_level"], "待复核")

    def test_abnormal_event_lifecycle_and_manual_recovery(self):
        code, day = "101-04", self.yesterday - timedelta(days=6)
        device_id = self.devices[code]["id"]
        hydraulic = next(item for item in self.items if item["fill_kind"] == "numeric")
        self.submit(code, day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(11),
                    statuses={hydraulic["seq"]: ("normal", "9.9")})                 # 超限 → 自动判异常、开事件
        self.submit(code, day, "early", 2, self.at(day, "10:00:00"), edit_reason="复测正常",
                    statuses={hydraulic["seq"]: ("normal", "0.5")})                 # 同班改回正常 → 事件关闭但保留
        events = self.query("SELECT * FROM abnormal_events WHERE device_id=? AND item_id=?", (device_id, hydraulic["id"]))
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["state"], "closed")
        self.assertEqual(events[0]["close_mode"], "点检恢复正常")
        next_day = day + timedelta(days=1)
        self.submit(code, next_day, "early", 1, self.at(next_day, "09:00:00"), plate=photo_bytes(12),
                    statuses={1: ("abnormal", "")})
        open_event = self.query("SELECT id FROM abnormal_events WHERE device_id=? AND state='open'", (device_id,))[0]
        staff = self.client_as("staff_jj", "staff123")
        self.post(staff, f"/abnormal/{open_event['id']}/confirm-recovered")
        closed = self.query("SELECT close_mode, closed_by FROM abnormal_events WHERE id=?", (open_event["id"],))[0]
        self.assertEqual((closed["close_mode"], closed["closed_by"]), ("设备员确认恢复", "staff_jj"))

    def test_photo_access_control(self):
        day = self.yesterday - timedelta(days=8)
        self.submit("201-01", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(21))
        filename = self.query("SELECT plate_file FROM submissions WHERE device_id=? AND biz_date=?",
                              (self.devices["201-01"]["id"], str(day)))[0]["plate_file"]
        response = self.client_as("staff_zp", "staff123").get(f"/photos/{filename}")
        self.assertEqual(response.status_code, 200)
        response.close()
        self.assertEqual(self.client_as("staff_jj", "staff123").get(f"/photos/{filename}").status_code, 404)
        self.assertEqual(self.client_as("admin", "admin123").get("/photos/..%2Fmain.db").status_code, 404)

    def test_template_reimport_keeps_item_ids(self):
        before = {row["name"]: row["id"] for row in self.query("SELECT id, name FROM template_items")}
        seed.main()  # 再次导入同一模板与设备名单
        after = {row["name"]: row["id"] for row in self.query("SELECT id, name FROM template_items")}
        self.assertEqual(before, after)

    def test_tampered_package_rejected_and_logged(self):
        bogus = f"20000101T000000000000Z_submission_{uuid.uuid4().hex}.pkg"
        with open(os.path.join(os.environ["FERRY_INBOX"], bogus), "wb") as handle:
            handle.write(b"EIPKG/1\nnot-json\nxx")
        counts = import_inbox()
        self.assertEqual(counts["rejected"], 1)
        logged = self.query("SELECT result, detail FROM ferry_imports WHERE filename=?", (bogus,))
        self.assertEqual(logged[0]["result"], "rejected")
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.rejected_dir, bogus)))

    def test_missing_only_after_shift_end_plus_guard(self):
        # 工单 #4 第 5 条①：本班结束 + 迟交护栏之后仍未填的才算漏检，之前只是「未按时·待补填」
        now = factory_now()
        admin = self.client_as("admin", "admin123")
        page = admin.get("/").get_data(as_text=True)
        row = page.split("<tr><td>101-02</td>", 1)[1].split("</tr>", 1)[0]
        frozen = sum(1 for key in ("night", "early", "mid") if now >= shift_times(now.date(), key).missing_frozen_at)
        self.assertEqual(row.count("漏检"), frozen)


    # ---- 独立评审发现的问题（回归）

    def fresh_device(self, code):
        """新建一台建档于 30 天前、三班全检的设备，供需要「该设备没有其他记录」的用例独占使用。"""
        from main.device_registry import create_or_update_device
        connection = database.connect()
        try:
            device_id, _ = create_or_update_device(connection, {"code": code, "name": code, "division": "精密加工事业部",
                                                                "template_id": self.items[0]["template_id"]},
                                                   "测试", factory_now().date())
            back = (factory_now() - timedelta(days=30)).isoformat(timespec="seconds")
            connection.execute("UPDATE devices SET created_at=? WHERE id=?", (back, device_id))
            connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=?",
                               (back[:10], back, device_id))
            connection.commit()
            return device_id
        finally:
            connection.close()

    def excel(self, rows):
        workbook = Workbook()
        for row in rows:
            workbook.active.append(row)
        buffer = io.BytesIO()
        workbook.save(buffer)
        buffer.seek(0)
        return buffer

    def import_devices(self, client, rows, commit=True):
        """设备名单两步导入（工单 #11 第 2 条）：上传 → 预检页；commit=True 再确认提交。返回 (批次 id, 最后一页的文字)。"""
        response = self.post(client, "/devices/import", {"file": (self.excel(rows), "d.xlsx")},
                             content_type="multipart/form-data")
        self.assertEqual(response.status_code, 302, "上传后应跳到预检页")
        batch_path = response.headers["Location"]
        batch_id = int(batch_path.rstrip("/").rsplit("/", 1)[1])
        page = client.get(batch_path).get_data(as_text=True)
        if commit:
            page = self.post(client, f"/devices/import/{batch_id}", {"action": "commit"},
                             follow_redirects=True).get_data(as_text=True)
        return batch_id, page

    def test_staff_cannot_take_over_other_division_device_by_import(self):
        staff = self.client_as("staff_zp", "staff123")
        _, page = self.import_devices(staff, [["设备编号", "设备名称", "事业部"], ["101-01", "被接管", "重型装配事业部"]])
        self.assertIn("现属精密加工事业部", page)
        row = self.query("SELECT name, division FROM devices WHERE code='101-01'")[0]
        self.assertEqual(row["division"], "精密加工事业部")

    def test_import_with_missing_columns_keeps_existing_settings(self):
        admin = self.client_as("admin", "admin123")
        self.import_devices(admin, [["设备编号", "设备名称", "事业部"], ["201-04", "改名后的车床", "重型装配事业部"]])
        device = self.query("SELECT * FROM devices WHERE code='201-04'")[0]
        self.assertEqual(device["name"], "改名后的车床")
        self.assertEqual(device["team"], "丁班组")
        open_status = self.query("SELECT status FROM device_status_periods WHERE device_id=? AND last_day IS NULL",
                                 (device["id"],))
        self.assertEqual([r["status"] for r in open_status], ["封存"])
        plans = self.query("SELECT COUNT(*) AS n FROM device_shift_plans WHERE device_id=?", (device["id"],))
        self.assertEqual(plans[0]["n"], 1)

    def test_malformed_package_does_not_block_following_packages(self):
        day = self.yesterday - timedelta(days=12)
        bad = {"device_code": "101-02", "biz_date": str(day), "shift_key": "early", "version": 1, "signer": "x",
               "received_at": self.at(day, "09:00:00").isoformat(), "results": [], "plate_photo": "不是字典"}
        _, filename, data = build_package(KIND_SUBMISSION, bad, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        counts = self.submit("101-02", day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(31))
        self.assertEqual((counts["rejected"], counts["imported"]), (1, 1))

    def test_out_of_order_edit_of_older_shift_replays_by_business_time(self):
        """早班改单（16:00 改回正常）晚于中班异常（17:00）才导入：按业务时间重放，中班的异常仍保持事件打开。"""
        code, day = "EV-RESUBMIT", self.yesterday - timedelta(days=14)
        device_id = self.fresh_device(code)
        self.submit(code, day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(41), statuses={2: ("abnormal", "")})
        self.submit(code, day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(42), statuses={2: ("abnormal", "")})
        self.submit(code, day, "early", 2, self.at(day, "16:00:00"), statuses={2: ("normal", "")}, edit_reason="改正")
        events = self.query("SELECT state FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted' "
                            "ORDER BY opened_at", (device_id, self.items[1]["id"]))
        self.assertEqual([e["state"] for e in events], ["closed", "open"])   # 早班修好关闭；中班复发开新事件

    def test_late_arriving_older_shift_does_not_open_lingering_event(self):
        code, day = "EV-LATE", self.yesterday - timedelta(days=15)
        device_id = self.fresh_device(code)
        self.submit(code, day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(43))
        self.submit(code, day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(44), statuses={3: ("abnormal", "")})
        events = self.query("SELECT * FROM abnormal_events WHERE device_id=? AND state='open'", (device_id,))
        self.assertEqual(events, [])

    def test_same_version_later_received_becomes_current(self):
        code, day = "101-03", self.yesterday - timedelta(days=16)
        self.submit(code, day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(45), signer="甲")
        self.submit(code, day, "early", 2, self.at(day, "09:20:00"), signer="乙")
        self.submit(code, day, "early", 2, self.at(day, "09:10:00"), signer="丙")
        current = self.query("SELECT signer FROM submissions WHERE device_id=? AND biz_date=? AND record_state='current'",
                             (self.devices[code]["id"], str(day)))
        self.assertEqual([r["signer"] for r in current], ["乙"])

    def test_backend_exception_cannot_cover_ended_shifts(self):
        staff = self.client_as("staff_jj", "staff123")
        day = self.yesterday - timedelta(days=10)
        page = self.post(staff, "/exceptions/declare", {"device_ids": [str(self.devices["101-01"]["id"])],
                                                         "first_day": str(day), "shifts": ["early"],
                                                         "reason": "本班未开机"}, follow_redirects=True).get_data(as_text=True)
        self.assertIn("已结束的班次请用下方「事后补报」", page)

    def test_submission_in_non_required_shift_shows_in_matrix(self):
        code, day = "101-04", self.yesterday - timedelta(days=17)   # 101-04 只检早班
        self.submit(code, day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(46), statuses={1: ("abnormal", "")})
        admin = self.client_as("admin", "admin123")
        # 单格拼接版式（工单 #10 前的版式，仍可切换）：格内按「本月排过计划或有提交的班次」拼接
        page = admin.get(f"/matrix?device={self.devices[code]['id']}&date={day}&layout=joined_cell").get_data(as_text=True)
        self.assertIn("早班/中班", page)
        self.assertIn("✗", page)
        # 默认版式（工单 #10 第 3 条，定版前）：每天 3 子列 早/中/晚，非应检班次的提交照样进矩阵
        page = admin.get(f"/matrix?device={self.devices[code]['id']}&date={day}").get_data(as_text=True)
        self.assertIn("每天 3 子列（早/中/晚）", page)
        self.assertIn("✗", page)

    def test_ferry_log_hidden_from_staff_and_no_open_redirect(self):
        staff = self.client_as("staff_jj", "staff123")
        self.assertEqual(staff.get("/ferry").status_code, 403)
        response = self.post(staff, "/ferry/import-now", {"back": "https://example.invalid/"})
        self.assertNotIn("example.invalid", response.headers["Location"])

    def test_monthly_package_seals_at_06_and_late_data_makes_revision(self):
        """工单 #4 第 5 条：21 日 06:00 才封账出 v1；封账后晚到的数据记期后调整、出修订版 v2，v1 文件保留不覆盖。"""
        connection = database.connect()
        try:
            month = previous_inspection_month(factory_now().date())
            if not is_month_sealed(month.last_day, factory_now()):
                # 21 日 00:00–06:00 运行时上个点检月还没封账，晚到数据不算期后调整：改用再上一个、已封账的点检月
                month = previous_inspection_month(month.first_day)
            day_after = month.last_day + timedelta(days=1)
            early = datetime.fromisoformat(f"{day_after}T05:59:00").replace(tzinfo=FACTORY_TIMEZONE)
            later = datetime.fromisoformat(f"{day_after}T06:00:00").replace(tzinfo=FACTORY_TIMEZONE)
            connection.execute("DELETE FROM monthly_packages WHERE month_label=?", (month.label,))
            connection.execute("DELETE FROM monthly_package_files WHERE month_label=?", (month.label,))
            self.assertIsNone(ensure_previous_month_package(connection, early))     # 06:00 前不封账
            first = ensure_previous_month_package(connection, later)
            self.assertIsNotNone(first)
            self.assertIsNone(ensure_previous_month_package(connection, later))     # 已生成不重复
            connection.commit()
        finally:
            connection.close()
        self.submit("101-01", month.last_day, "mid", 1, self.at(month.last_day, "17:00:00"), plate=photo_bytes(47))
        connection = database.connect()
        try:
            self.assertEqual(connection.execute("SELECT stale FROM monthly_packages WHERE month_label=?",
                                                (month.label,)).fetchone()["stale"], 1)
            second = ensure_previous_month_package(connection, later)                # 期后调整：出修订版
            connection.commit()
        finally:
            connection.close()
        self.assertIn("修订版v2", second)
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.monthly_dir, first)))   # 封账版保留
        from openpyxl import load_workbook
        workbook = load_workbook(os.path.join(database.PATHS.monthly_dir, second))
        self.assertEqual(workbook.sheetnames[0], "期后调整说明")
        self.assertIn("101-01", str([cell.value for row in workbook["期后调整说明"].iter_rows() for cell in row]))


def noisy_photo(width, height, seed_value):
    """生成一张接近手机原图体量的 JPEG（随机噪点，压缩率低）。"""
    import random
    generator = random.Random(seed_value)
    image = Image.frombytes("RGB", (width, height), bytes(generator.getrandbits(8) for _ in range(width * height * 3)))
    buffer = io.BytesIO()
    image.save(buffer, "JPEG", quality=92)
    return buffer.getvalue()


class _PipelineHelpers:
    def deliver_package(self, code, day, shift_key, version, received_at, plate=None):
        """伪造一个采集端提交包放进收件箱（不导入）。"""
        items = MainFlowTests.items
        results = [{"item_id": item["id"], "item_name": item["name"], "status": "normal", "value": "",
                    "note": "", "fault_photo": None} for item in items]
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": version,
                   "signer": "测试", "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
                   "return_id": None, "results": results,
                   "plate_photo": {"data_b64": base64.b64encode(plate).decode(), "ext": "jpg"} if plate else None}
        pkg_id, filename, data = build_package(KIND_SUBMISSION, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        return pkg_id, filename

    @staticmethod
    def at(day, clock):
        return datetime.fromisoformat(f"{day}T{clock}").replace(tzinfo=FACTORY_TIMEZONE)

    @staticmethod
    def query(sql, args=()):
        connection = database.connect()
        try:
            return connection.execute(sql, args).fetchall()
        finally:
            connection.close()

    @staticmethod
    def run_tasks(max_priority=None):
        connection = database.connect()
        try:
            collect_inbox(connection)
            return process_available(connection, task_handlers(), max_priority=max_priority)
        finally:
            connection.close()


class PhotoPipelineTests(_PipelineHelpers, unittest.TestCase):
    """工单 #2 范围 1、3、4：主系统队列、照片双存与轮换、指纹独立库。"""

    @classmethod
    def setUpClass(cls):
        if not getattr(MainFlowTests, "items", None):
            MainFlowTests.setUpClass()
        cls.app = MainFlowTests.app
        cls.devices = MainFlowTests.devices
        import_inbox()  # 清空别的用例留下的任务

    def client_as(self, username, password):
        return MainFlowTests.client_as(self, username, password)

    def submission_of(self, pkg_id):
        return self.query("SELECT * FROM submissions WHERE submission_uuid=?", (pkg_id,))[0]

    def test_import_first_photo_processing_later(self):
        day = MainFlowTests.yesterday - timedelta(days=15)
        photo = noisy_photo(2400, 1800, 1)
        pkg_id, _ = self.deliver_package("201-04", day, "early", 1, self.at(day, "09:00:00"), plate=photo)
        self.run_tasks(max_priority=PRIORITY_HIGH)              # 只跑高优先级：导入
        submission = self.submission_of(pkg_id)
        self.assertIsNone(submission["evidence_level"])          # 证据等级等照片处理任务
        stored = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        self.assertIsNone(stored["processed_at"])
        original = photo_store.original_path(stored["partition"], stored["name"])
        self.assertFalse(os.stat(original).st_mode & stat.S_IWRITE)   # 原图只读
        page = self.client_as("admin", "admin123").get(f"/submissions/{submission['id']}").get_data(as_text=True)
        self.assertIn("校验中", page)
        self.run_tasks()                                          # 照片处理（低优先级）
        submission = self.submission_of(pkg_id)
        self.assertEqual(submission["evidence_level"], "中")
        stored = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        self.assertIsNotNone(stored["processed_at"])
        with open(original, "rb") as handle:
            self.assertEqual(handle.read(), photo)                # 原图一个字节都没变
        with Image.open(photo_store.work_path(stored["partition"], stored["name"])) as work:
            self.assertLessEqual(max(work.size), photo_store.WORK_LONG_EDGE)
        self.assertLess(stored["work_bytes"], stored["original_bytes"])
        connection = fingerprint_store.connect()
        row = connection.execute("SELECT * FROM photo_fingerprints WHERE photo_name=?", (stored["name"],)).fetchone()
        connection.close()
        self.assertEqual((row["device_code"], row["biz_date"], row["shift_key"]), ("201-04", str(day), "early"))

    def test_originals_rotate_but_fingerprints_still_catch_reuse(self):
        day = MainFlowTests.yesterday - timedelta(days=18)
        photo = photo_bytes(61)
        first, _ = self.deliver_package("201-03", day, "early", 1, self.at(day, "09:00:00"), plate=photo)
        self.run_tasks()
        stored = self.query("SELECT * FROM photo_files WHERE name=?", (self.submission_of(first)["plate_file"],))[0]
        closing = photo_store._partition_closing_day(stored["partition"])
        # 「今天」挪到分区截止日 + 2 个月之后：原图到期，工作副本（3 年）未到期
        connection = database.connect()
        done = photo_store.rotate_expired(connection, photo_store._add_months(closing, 2) + timedelta(days=1),
                                          database.now_text())
        connection.commit()
        connection.close()
        self.assertTrue(any(f"原图分区 {stored['partition']}" in line for line in done))
        self.assertFalse(os.path.exists(photo_store.original_path(stored["partition"], stored["name"])))
        self.assertTrue(os.path.exists(photo_store.work_path(stored["partition"], stored["name"])))
        audit = self.query("SELECT * FROM audit_log WHERE action='照片到期轮换清理'")
        self.assertTrue(audit)
        admin = self.client_as("admin", "admin123")
        response = admin.get(f"/photos/{stored['name']}?original=1")
        self.assertEqual(response.status_code, 404)
        self.assertIn("到期轮换清理", response.get_data(as_text=True))
        self.assertEqual(admin.get(f"/photos/{stored['name']}").status_code, 200)   # 工作副本照常可看
        # 原图已删，同一张照片在别的班次再用：靠指纹库照样标红
        second, _ = self.deliver_package("201-03", day, "mid", 1, self.at(day, "17:00:00"), plate=photo)
        self.run_tasks()
        reused = self.submission_of(second)
        self.assertEqual(reused["evidence_level"], "待复核")
        flags = self.query("SELECT kind FROM flags WHERE submission_id=?", (reused["id"],))
        self.assertIn("铭牌照片重复使用", [f["kind"] for f in flags])

    def test_retention_boundary(self):
        """保留期边界：2026-12 分区（截止 2026-12-20）原图保留 2 个月，2027-02-20 仍保留，2027-02-21 删除。"""
        root = os.path.join(TEST_DIR, "retention-probe")
        for name in ("2026-12", "2027-01", "不是分区"):
            os.makedirs(os.path.join(root, name), exist_ok=True)
        self.assertEqual(photo_store.expired_partitions(root, 2, datetime(2027, 2, 20).date()), [])
        self.assertEqual(photo_store.expired_partitions(root, 2, datetime(2027, 2, 21).date()), ["2026-12"])
        self.assertEqual(photo_store.expired_partitions(root, 36, datetime(2029, 12, 21).date()), ["2026-12"])
        self.assertEqual(photo_store.partition_of(datetime(2026, 12, 21).date()), "2027-01")  # 21 日起属下一个点检月

    def test_transient_import_error_keeps_package_for_retry(self):
        day = MainFlowTests.yesterday - timedelta(days=19)
        pkg_id, filename = self.deliver_package("101-04", day, "early", 1, self.at(day, "09:00:00"),
                                                plate=photo_bytes(62))
        with mock.patch.object(ferry_import, "import_submission",
                               side_effect=sqlite3.OperationalError("database is locked")):
            self.run_tasks()
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.import_staging_dir, filename)))
        self.assertEqual(self.query("SELECT * FROM ferry_imports WHERE filename=?", (filename,)), [])   # 没被拒收
        task = self.query("SELECT * FROM task_queue WHERE subject=?", (filename,))[0]
        self.assertEqual(task["state"], STATE_PENDING)
        connection = database.connect()
        connection.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000+00:00' WHERE id=?", (task["id"],))
        connection.commit()
        connection.close()
        self.run_tasks()
        self.assertEqual(self.query("SELECT result FROM ferry_imports WHERE pkg_id=?", (pkg_id,))[0]["result"], "imported")

    def test_import_now_button_only_enqueues(self):
        day = MainFlowTests.yesterday - timedelta(days=20)
        pkg_id, filename = self.deliver_package("101-03", day, "early", 1, self.at(day, "09:00:00"),
                                                plate=photo_bytes(63))
        staff = self.client_as("staff_jj", "staff123")
        page = MainFlowTests.post(self, staff, "/ferry/import-now", follow_redirects=True).get_data(as_text=True)
        self.assertIn("已收件 1 个新包", page)
        self.assertEqual(self.query("SELECT * FROM submissions WHERE submission_uuid=?", (pkg_id,)), [])   # 请求里没导入
        self.assertTrue(self.query("SELECT * FROM task_queue WHERE subject=? AND state='pending'", (filename,)))
        import_inbox()
        self.assertTrue(self.query("SELECT * FROM submissions WHERE submission_uuid=?", (pkg_id,)))

    def test_queue_page_permissions_and_disk_alert(self):
        admin = self.client_as("admin", "admin123")
        page = admin.get("/queue").get_data(as_text=True)
        self.assertIn("最老一条等待", page)
        self.assertIn("指纹单独建库长期保存", page)
        self.assertIn("waiting", admin.get("/queue.json").get_json())
        self.assertEqual(self.client_as("staff_jj", "staff123").get("/queue").status_code, 403)
        with mock.patch.object(photo_store, "DISK_ALERT_PERCENT", 0):
            page = self.client_as("staff_jj", "staff123").get("/").get_data(as_text=True)
        self.assertIn("磁盘水位告警", page)


class GatewayIdentityTests(unittest.TestCase):
    """工单 #3：管理端信任 Authelia 网关传来的身份，授权按应用内映射。"""

    SECRET = "test-gateway-secret"

    @classmethod
    def setUpClass(cls):
        if not getattr(MainFlowTests, "items", None):
            MainFlowTests.setUpClass()
        cls.app = MainFlowTests.app

    def as_user(self, username, secret=None):
        client = self.app.test_client()
        client.environ_base.update({"HTTP_REMOTE_USER": username, "HTTP_X_AUTH_GATEWAY_SECRET": secret or self.SECRET})
        return client

    def audit(self, action):
        connection = database.connect()
        try:
            return connection.execute("SELECT * FROM audit_log WHERE action=? ORDER BY id", (action,)).fetchall()
        finally:
            connection.close()

    def test_multi_division_staff_sees_both_divisions_only(self):
        page = self.as_user("staff_multi").get("/devices").get_data(as_text=True)
        self.assertIn("101-01", page)   # 精密加工事业部
        self.assertIn("201-01", page)   # 重型装配事业部
        single = self.as_user("staff_jj").get("/devices").get_data(as_text=True)
        self.assertIn("101-01", single)
        self.assertNotIn("201-01", single)

    def test_unmapped_user_gets_no_access_page_and_is_audited(self):
        client = self.as_user("newcomer")
        for path in ("/", "/devices", "/submissions", "/queue"):
            response = client.get(path)
            self.assertEqual(response.status_code, 403, path)
            self.assertIn("还没有开通", response.get_data(as_text=True))
        logins = [row for row in self.audit("认证登录") if row["actor"] == "newcomer"]
        self.assertEqual(len(logins), 1)                     # 同一会话只记一次
        self.assertIn("拒绝", logins[0]["detail"])

    def test_forged_identity_header_is_ignored(self):
        response = self.as_user("it_admin", secret="wrong-secret").get("/devices")
        self.assertEqual(response.status_code, 302)          # 不信身份头，按未登录处理（去应急登录页）
        self.assertIn("/login", response.headers["Location"])

    def test_without_emergency_login_unauthenticated_gets_401(self):
        with mock.patch.dict(os.environ, {"MAIN_EMERGENCY_LOGIN": "0"}):
            client = self.app.test_client()
            self.assertEqual(client.get("/").status_code, 401)
            self.assertEqual(client.get("/login").status_code, 404)
            self.assertEqual(self.as_user("dept_lead").get("/").status_code, 200)   # 网关身份不受影响

    def test_emergency_login_is_audited(self):
        client = self.app.test_client()
        with client.session_transaction() as session:
            session["csrf_token"] = "t"
        client.post("/login", data={"username": "admin", "password": "wrong", "csrf_token": "t"})
        page = MainFlowTests.client_as(self, "admin", "admin123").get("/").get_data(as_text=True)
        self.assertIn("应急登录（仅开发/应急，默认关闭）", page)
        details = [(row["actor"], row["detail"]) for row in self.audit("应急登录")]
        self.assertIn(("admin", "失败：账号或密码不正确"), details)
        self.assertIn(("admin", "成功"), details)

    def test_mapping_page_admin_only_and_changes_audited(self):
        self.assertEqual(self.as_user("dept_lead").get("/identities").status_code, 403)
        admin = self.as_user("it_admin")
        admin.get("/")                                        # 建会话、拿 CSRF
        with admin.session_transaction() as session:
            token = session.get("csrf_token") or "x"
            session["csrf_token"] = token
        response = admin.post("/identities", data={"csrf_token": token, "username": "newstaff", "role": "事业部设备员",
                                                   "active": "1"}, follow_redirects=True)
        self.assertIn("至少要指定一个事业部", response.get_data(as_text=True))
        admin.post("/identities", data={"csrf_token": token, "username": "newstaff", "role": "事业部设备员",
                                        "divisions": ["重型装配事业部"], "extra_divisions": "压测事业部", "active": "1"})
        page = self.as_user("newstaff").get("/devices").get_data(as_text=True)
        self.assertIn("201-01", page)
        self.assertNotIn("101-01", page)
        changes = [row["detail"] for row in self.audit("身份映射变更") if row["detail"].startswith("newstaff")]
        self.assertTrue(any("无映射 → 事业部设备员（压测事业部、重型装配事业部）" in d for d in changes))
        response = admin.post("/identities", data={"csrf_token": token, "username": "it_admin", "role": "设备部门",
                                                   "active": "1"}, follow_redirects=True)
        self.assertIn("不能停用自己", response.get_data(as_text=True))

    def test_mapping_change_takes_effect_on_next_request_in_same_session(self):
        """映射实时失效（工单 #3 补遗）：设备员调离/停用后，已登录的同一会话下一个请求就按新映射授权。"""
        admin = self.as_user("it_admin")
        admin.get("/")
        with admin.session_transaction() as session:
            token = session.get("csrf_token") or "x"
            session["csrf_token"] = token

        def save(divisions, active):
            admin.post("/identities", data={"csrf_token": token, "username": "transfer_staff", "role": "事业部设备员",
                                            "divisions": divisions, "active": active})

        save(["精密加工事业部"], "1")
        staff = self.as_user("transfer_staff")               # 同一个客户端 = 同一个已登录会话
        page = staff.get("/devices").get_data(as_text=True)
        self.assertIn("101-01", page)
        save(["重型装配事业部"], "1")                         # 调离：改到另一个事业部
        page = staff.get("/devices").get_data(as_text=True)
        self.assertNotIn("101-01", page)
        self.assertIn("201-01", page)
        save(["重型装配事业部"], "0")                         # 停用：会话还在，也立即只给无权限页
        self.assertEqual(staff.get("/devices").status_code, 403)

    def test_switching_identity_resets_session(self):
        client = self.as_user("staff_jj")
        client.get("/")
        with client.session_transaction() as session:
            session["marker"] = "上一个人的会话数据"
        client.environ_base["HTTP_REMOTE_USER"] = "dept_lead"
        client.get("/")
        with client.session_transaction() as session:
            self.assertNotIn("marker", session)
            self.assertEqual(session["identity"], "dept_lead")



class RulingsTests(_PipelineHelpers, unittest.TestCase):
    """工单 #4：项目方 2026-12-11 对 Q1–Q8 的裁定与 安全评审补强的九条落地。"""

    @classmethod
    def setUpClass(cls):
        if not getattr(MainFlowTests, "items", None):
            MainFlowTests.setUpClass()
        cls.app = MainFlowTests.app
        cls.items = MainFlowTests.items
        cls.yesterday = MainFlowTests.yesterday
        import_inbox()

    # 借用 MainFlowTests 的辅助方法（不继承，免得把那边的用例再跑一遍）
    client_as = MainFlowTests.client_as
    post = MainFlowTests.post
    submit = MainFlowTests.submit

    def device(self, code, days_back=30, division="精密加工事业部"):
        """新建一台建档于 days_back 天前、三班全检的独占设备，返回设备行。"""
        from main.device_registry import create_or_update_device
        connection = database.connect()
        try:
            device_id, _ = create_or_update_device(connection, {"code": code, "name": code, "division": division,
                                                                "template_id": self.items[0]["template_id"]},
                                                   "测试", factory_now().date())
            back = (factory_now() - timedelta(days=days_back)).isoformat(timespec="seconds")
            connection.execute("UPDATE devices SET created_at=? WHERE id=?", (back, device_id))
            connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=?",
                               (back[:10], back, device_id))
            connection.commit()
            return connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
        finally:
            connection.close()

    def keep_months_open(self):
        """本用例内把封账时刻推迟 31 天，让「昨天往前几天」的业务日始终落在未封账的点检月。

        每月 21 日换点检月、06:00 封账（需求§7、§10）；不推迟的话，换月后头十来天运行时这些业务日属于已封账的上月，
        后台更正与事后补报会按规则被拒。封账后拒绝的规则由 test_backfill_locked_after_month_sealed、
        test_sealed_month_needs_post_close_revision 覆盖。
        """
        patcher = mock.patch("common.business_calendar.MONTH_CLOSING_HOUR", 31 * 24)
        patcher.start()
        self.addCleanup(patcher.stop)

    def ledger_state(self, device_id, day, shift_key, now=None):
        from main.inspection_status import ShiftLedger
        connection = database.connect()
        try:
            device = connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
            return ShiftLedger(connection, [device], day, day).state(device, day, shift_key, now or factory_now())
        finally:
            connection.close()

    def execute(self, sql, args=()):
        connection = database.connect()
        try:
            connection.execute(sql, args)
            connection.commit()
        finally:
            connection.close()

    def submission_id(self, device_id, day, shift_key):
        return self.query("SELECT id FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? "
                          "AND record_state='current'", (device_id, str(day), shift_key))[0]["id"]

    def all_normal_form(self):
        return {f"status_{item['id']}": "normal" for item in self.items}

    # ---- 第 1 条 Q1：当天生效，已出结论的班次不追溯

    def test_q1_same_day_plan_change_only_affects_unconcluded_shifts(self):
        device = self.device("Q1-PLAN")
        day = self.yesterday - timedelta(days=1)
        # D 日 12:00 登记「自 D 日起只检早班」：晚班已在 10:30 冻结漏检（已出结论）→ 不追溯；
        # 早班（18:30 冻结）、中班（次日 02:00 冻结）登记时尚未出结论 → 按新设置判定
        self.execute("INSERT INTO device_shift_plans(device_id, shift_plan, effective_date, previous_plan, changed_by,"
                     " changed_at, note) VALUES (?,?,?,?,?,?,?)",
                     (device["id"], "early", str(day), "night,early,mid", "测试",
                      self.at(day, "12:00:00").isoformat(), "当天"))
        self.assertEqual(self.ledger_state(device["id"], day, "night"), "missing")
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "missing")
        self.assertEqual(self.ledger_state(device["id"], day, "mid"), "not_required")

    def test_q1_status_change_does_not_rewrite_concluded_shifts(self):
        device = self.device("Q1-STATUS")
        day = self.yesterday - timedelta(days=2)
        # D 日 11:00 登记「自 D 日起封存」：晚班（10:30 已冻结漏检）不改写，早班改为设备状态免检
        self.execute("INSERT INTO device_status_periods(device_id, status, first_day, set_by, set_at, note)"
                     " VALUES (?,?,?,?,?,?)",
                     (device["id"], "封存", str(day), "测试", self.at(day, "11:00:00").isoformat(), "当天"))
        self.assertEqual(self.ledger_state(device["id"], day, "night"), "missing")
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "exempt_device_status")
        # 次日 09:00 把区间收口到 D 日之前（改回在用）：D 日中班（次日 02:00 已冻结）仍按当时的封存判定
        self.execute("UPDATE device_status_periods SET last_day=?, closed_at=? WHERE device_id=?",
                     (str(day - timedelta(days=1)), self.at(day + timedelta(days=1), "09:00:00").isoformat(), device["id"]))
        self.assertEqual(self.ledger_state(device["id"], day, "mid"), "exempt_device_status")

    # ---- 第 4、5 条：Q7 迟交护栏、提前填写、判定时点

    def test_after_shift_submission_counts_and_overturns_frozen_missing(self):
        from main.missed_shifts import freeze_missed_shifts
        device = self.device("Q7-LATE")
        day = self.yesterday - timedelta(days=3)
        connection = database.connect()
        freeze_missed_shifts(connection, factory_now())        # 摆渡延迟：包还没到，早班先被冻结为漏检
        connection.commit()
        connection.close()
        verdict = self.query("SELECT * FROM missed_shift_verdicts WHERE device_id=? AND biz_date=? AND shift_key='early'",
                             (device["id"], str(day)))[0]
        self.assertEqual((verdict["state"], verdict["division"]), ("missing", "精密加工事业部"))
        self.submit("Q7-LATE", day, "early", 1, self.at(day, "17:30:00"), plate=photo_bytes(101))   # 班后 1 小时到达
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "done_late")
        verdict = self.query("SELECT * FROM missed_shift_verdicts WHERE id=?", (verdict["id"],))[0]
        self.assertEqual((verdict["state"], verdict["overturned_to"]), ("overturned", "逾期补填（班后迟交）"))
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='漏检结论改记' AND detail LIKE ?",
                                   (f"%{day}%",)))

    def test_beyond_guard_submission_kept_but_not_counted(self):
        device = self.device("Q7-BEYOND")
        day = self.yesterday - timedelta(days=3)
        self.submit("Q7-BEYOND", day, "early", 1, self.at(day, "19:00:00"), plate=photo_bytes(102))
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "missing")
        flags = self.query("SELECT kind FROM flags WHERE device_id=?", (device["id"],))
        self.assertIn("超出迟交护栏的提交", [f["kind"] for f in flags])

    def test_early_fill_counts_as_completion(self):
        from main.inspection_status import tally_period
        device = self.device("Q7-EARLY")
        day = self.yesterday - timedelta(days=3)
        self.submit("Q7-EARLY", day, "mid", 1, self.at(day, "15:50:00"), plate=photo_bytes(103))   # 中班上班前 40 分钟
        self.assertEqual(self.ledger_state(device["id"], day, "mid"), "done_early")
        connection = database.connect()
        try:
            row = connection.execute("SELECT * FROM devices WHERE id=?", (device["id"],)).fetchone()
            by_device, *_ = tally_period(connection, [row], day, day, factory_now())
        finally:
            connection.close()
        self.assertEqual((by_device[device["id"]].on_time, by_device[device["id"]].early), (1, 1))

    def test_window_closed_is_only_a_reminder_until_guard_ends(self):
        device = self.device("Q5-WINDOW")
        day = self.yesterday - timedelta(days=3)
        self.assertEqual(self.ledger_state(device["id"], day, "early", self.at(day, "13:00:00")), "window_passed")
        self.assertEqual(self.ledger_state(device["id"], day, "early", self.at(day, "18:00:00")), "window_passed")
        self.assertEqual(self.ledger_state(device["id"], day, "early", self.at(day, "18:30:00")), "missing")

    # ---- 第 3 条 Q8：事后补报

    def test_backfill_marks_overturns_counts_and_notifies(self):
        self.keep_months_open()
        device = self.device("Q8-BF")
        day = self.yesterday - timedelta(days=1)
        if inspection_month_of(day) != inspection_month_of(day - timedelta(days=1)):
            day -= timedelta(days=1)     # 补报次数按点检月累计：下面用到 day 与前一天，须落在同一点检月
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, "/exceptions/backfill", {"device_id": str(device["id"]), "biz_date": str(day),
                                                         "shifts": ["night", "early"], "reason": "停机维修"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已事后补报", page)
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "exempt_backfilled")
        verdicts = self.query("SELECT state, overturned_to FROM missed_shift_verdicts WHERE device_id=?", (device["id"],))
        self.assertEqual({(v["state"], v["overturned_to"]) for v in verdicts}, {("overturned", "免检（事后补报）")})
        self.assertIn("事后补报", staff.get("/exceptions").get_data(as_text=True))
        # 已有提交的班次不能补报；第 3 次补报达到阈值 → 系统内通知设备管理部门（只通知一次）
        self.submit("Q8-BF", day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(104))
        page = self.post(staff, "/exceptions/backfill", {"device_id": str(device["id"]), "biz_date": str(day),
                                                         "shifts": ["mid"], "reason": "停机维修"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("不需要也不能事后补报", page)
        page = self.post(staff, "/exceptions/backfill", {"device_id": str(device["id"]),
                                                         "biz_date": str(day - timedelta(days=1)),
                                                         "shifts": ["early"], "reason": "本班未开机"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已达 3 次", page)
        self.assertEqual(len(self.query("SELECT * FROM notifications WHERE device_id=?", (device["id"],))), 1)
        self.assertIn("事后补报超限", self.client_as("dept", "dept123").get("/notifications").get_data(as_text=True))
        # 其他事业部设备员补报不了别人的设备
        self.assertEqual(self.post(self.client_as("staff_zp", "staff123"), "/exceptions/backfill",
                                   {"device_id": str(device["id"]), "biz_date": str(day), "shifts": ["early"],
                                    "reason": "停机维修"}).status_code, 404)

    def test_backfill_locked_after_month_sealed(self):
        device = self.device("Q8-SEALED", days_back=75)
        day = previous_inspection_month(previous_inspection_month(factory_now().date()).first_day).last_day
        page = self.post(self.client_as("staff_jj", "staff123"), "/exceptions/backfill",
                         {"device_id": str(device["id"]), "biz_date": str(day), "shifts": ["early"], "reason": "停机维修"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("封账", page)
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "missing")

    # ---- 第 2 条：退回取消 → 后台更正、有疑问、事件链重算、封账后期后修订

    def test_backend_correction_replaces_return_and_rebuilds_events(self):
        self.keep_months_open()
        device = self.device("Q2-COR")
        day = self.yesterday - timedelta(days=4)
        self.submit("Q2-COR", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(105),
                    statuses={2: ("abnormal", "")})
        self.submit("Q2-COR", day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(106))
        events = self.query("SELECT * FROM abnormal_events WHERE device_id=? AND state!='retracted'", (device["id"],))
        self.assertEqual([e["state"] for e in events], ["closed"])
        early_id = self.submission_id(device["id"], day, "early")
        self.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at, reviewed_at, reviewer,"
                     " review_note) VALUES (?,?,?,?,?,?,?,?)",
                     (early_id, device["id"], "照片拍摄时间异常", "测试", database.now_text(), database.now_text(),
                      "staff_jj", "现场核实无误"))
        self.assertEqual(self.post(self.client_as("staff_zp", "staff123"), f"/submissions/{early_id}/correct",
                                   {"reason": "x"}).status_code, 404)       # 别的事业部看不到也改不了
        self.assertEqual(self.post(self.client_as("staff_jj", "staff123"), "/submissions/999999/correct",
                                   {"reason": "x"}).status_code, 404)       # 没有记录可改：不能凭空补录
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, f"/submissions/{early_id}/correct",
                         {**self.all_normal_form(), "reason": "班组长核实：异响是隔壁机床"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已更正", page)
        current = self.query("SELECT * FROM submissions WHERE device_id=? AND biz_date=? AND shift_key='early' "
                             "AND record_state='current'", (device["id"], str(day)))[0]
        self.assertEqual((current["source"], current["version"], current["signer"]), ("后台更正", 2, "张三"))
        correction = self.query("SELECT * FROM record_corrections WHERE submission_id=?", (current["id"],))[0]
        self.assertEqual(correction["corrector"], "staff_jj")
        self.assertIn("异常 → 正常", correction["changes"])
        # 事件链重算：早班的异常不再成立，原事件撤销留档、不进清单
        events = self.query("SELECT state FROM abnormal_events WHERE device_id=?", (device["id"],))
        self.assertEqual([e["state"] for e in events], ["retracted"])
        # 第 9 条：异常改回正常 → 已复核的标红重新待复核，并新增「异常改回正常」
        flags = self.query("SELECT kind, reviewed_at FROM flags WHERE device_id=? ORDER BY id", (device["id"],))
        self.assertEqual([(f["kind"], f["reviewed_at"]) for f in flags],
                         [("照片拍摄时间异常", None), ("异常改回正常", None)])
        # 班次时效不变（按操作者第 1 份提交），矩阵该格带「被修改过」标记
        self.assertEqual(self.ledger_state(device["id"], day, "early"), "done_ontime")
        page = self.client_as("admin", "admin123").get(f"/matrix?device={device['id']}&date={day}").get_data(as_text=True)
        self.assertIn("✓*", page)

    def test_correction_refused_inside_shift_and_query_mark(self):
        device = self.device("Q2-NOW")
        now = factory_now()
        biz_date, shift_key = shift_of(now)
        self.submit("Q2-NOW", biz_date, shift_key, 1, now, plate=photo_bytes(107))
        submission_id = self.submission_id(device["id"], biz_date, shift_key)
        staff = self.client_as("staff_jj", "staff123")
        self.assertIn("由操作者扫码自改", staff.get(f"/submissions/{submission_id}").get_data(as_text=True))
        page = self.post(staff, f"/submissions/{submission_id}/correct", {"reason": "x"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("未更正", page)
        page = self.post(staff, f"/submissions/{submission_id}/query", {"note": "签名笔迹与平时不同"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已标记「有疑问」", page)
        self.assertIn("有疑问", staff.get("/submissions?queried=1").get_data(as_text=True))
        self.assertTrue(self.ledger_state(device["id"], biz_date, shift_key).startswith("done"))   # 不阻塞统计

    def test_sealed_month_needs_post_close_revision(self):
        from main.reporting import generate_monthly_package
        device = self.device("Q2-SEAL", days_back=75)
        month = previous_inspection_month(previous_inspection_month(factory_now().date()).first_day)
        day = month.last_day - timedelta(days=2)
        self.submit("Q2-SEAL", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(108),
                    statuses={3: ("abnormal", "")})
        connection = database.connect()
        connection.execute("DELETE FROM monthly_packages WHERE month_label=?", (month.label,))
        connection.execute("DELETE FROM monthly_package_files WHERE month_label=?", (month.label,))
        first, _ = generate_monthly_package(connection, month, "测试")
        connection.commit()
        connection.close()
        submission_id = self.submission_id(device["id"], day, "early")
        form = {**self.all_normal_form(), "reason": "经核实为误填"}
        page = self.post(self.client_as("staff_jj", "staff123"), f"/submissions/{submission_id}/correct", form,
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("封账", page)
        self.assertEqual(self.post(self.client_as("staff_jj", "staff123"), f"/submissions/{submission_id}/revise",
                                   form).status_code, 403)   # 期后修订归设备部门/管理员
        page = self.post(self.client_as("dept", "dept123"), f"/submissions/{submission_id}/revise", form,
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("期后修订单", page)
        self.assertEqual(len(self.query("SELECT * FROM post_close_revisions WHERE device_id=?", (device["id"],))), 1)
        self.assertEqual(self.query("SELECT stale FROM monthly_packages WHERE month_label=?",
                                    (month.label,))[0]["stale"], 1)
        connection = database.connect()
        second = ensure_previous_month_package(connection)
        while second and month.file_label not in second:      # 别的点检月也可能有待出的修订版，逐个出
            second = ensure_previous_month_package(connection)
        connection.commit()
        connection.close()
        self.assertIn("修订版v2", second)
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.monthly_dir, first)))

    # ---- 第 6 条：误填待确认作废、误报作废、期间免检班次数

    def test_misfiled_goes_to_pending_void_and_voided_event_not_counted(self):
        from main.reporting import abnormal_event_rows
        device = self.device("Q6-VOID")
        day = self.yesterday - timedelta(days=5)
        self.submit("Q6-VOID", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(109),
                    statuses={3: ("abnormal", "")})
        self.submit("Q6-VOID", day, "early", 2, self.at(day, "09:30:00"), statuses={3: ("normal", "")},
                    edit_reason="看错了", misfiled={3})
        event = self.query("SELECT * FROM abnormal_events WHERE device_id=?", (device["id"],))[0]
        self.assertEqual((event["state"], event["void_state"]), ("closed", "pending"))
        staff = self.client_as("staff_jj", "staff123")
        self.assertIn("待确认作废", staff.get("/abnormal").get_data(as_text=True))
        self.post(staff, f"/abnormal/{event['id']}/void", {"decision": "void", "note": "确属误填"})
        event = self.query("SELECT * FROM abnormal_events WHERE id=?", (event["id"],))[0]
        self.assertEqual((event["void_state"], event["voided_by"]), ("voided", "staff_jj"))
        connection = database.connect()
        try:
            self.assertEqual(abnormal_event_rows(connection, [device["id"]], include_voided=False), [])
        finally:
            connection.close()
        # 作废后再报异常：开新事件，复发独立计数
        self.submit("Q6-VOID", day, "mid", 1, self.at(day, "17:00:00"), plate=photo_bytes(110),
                    statuses={3: ("abnormal", "")})
        states = self.query("SELECT state, void_state FROM abnormal_events WHERE device_id=? ORDER BY id", (device["id"],))
        self.assertEqual([(e["state"], e["void_state"]) for e in states], [("closed", "voided"), ("open", "")])

    def test_exempt_shift_count_in_event_export(self):
        from main.reporting import abnormal_event_rows
        device = self.device("Q6-EXEMPT")
        day = self.yesterday - timedelta(days=6)
        self.submit("Q6-EXEMPT", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(111),
                    statuses={1: ("abnormal", "")})
        self.execute("INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source)"
                     " VALUES (?,?,?,?,?,?,?)", (device["id"], str(day), "mid", "停机维修", "测试",
                                                 self.at(day, "16:40:00").isoformat(), "后台申报"))
        next_day = day + timedelta(days=1)
        self.submit("Q6-EXEMPT", next_day, "night", 1, self.at(next_day, "01:00:00"), plate=photo_bytes(112))
        connection = database.connect()
        try:
            rows = abnormal_event_rows(connection, [device["id"]], with_exempt_counts=True)
        finally:
            connection.close()
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["exempt_shifts"], 1)
        self.assertEqual(rows[0]["duration_text"], "16小时0分")   # 自然时间连续计算，免检班次不扣

    # ---- 第 9 条：改单沿用照片、复核状态联动

    def test_edit_keeps_first_plate_and_fault_photo_and_review_conclusion(self):
        device = self.device("Q9-EDIT")
        day = self.yesterday - timedelta(days=7)
        self.submit("Q9-EDIT", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(113),
                    statuses={1: ("abnormal", "")}, fault_photos={1: photo_bytes(114)})
        first = self.query("SELECT * FROM submissions WHERE device_id=? AND version=1", (device["id"],))[0]
        self.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at, reviewed_at, reviewer,"
                     " review_note) VALUES (?,?,?,?,?,?,?,?)",
                     (first["id"], device["id"], "照片拍摄时间异常", "测试", database.now_text(), database.now_text(),
                      "staff_jj", "核实无误"))
        numeric = next(item for item in self.items if item["fill_kind"] == "numeric")
        self.submit("Q9-EDIT", day, "early", 2, self.at(day, "09:20:00"),
                    statuses={1: ("abnormal", ""), numeric["seq"]: ("normal", str(numeric["range_low"]))})
        second = self.query("SELECT * FROM submissions WHERE device_id=? AND version=2", (device["id"],))[0]
        self.assertEqual((second["plate_file"], second["plate_inherited"]), (first["plate_file"], 1))
        fault = self.query("SELECT fault_file, fault_inherited FROM submission_items WHERE submission_id=? AND item_id=?",
                           (second["id"], self.items[0]["id"]))[0]
        self.assertEqual(fault["fault_inherited"], 1)
        self.assertIsNotNone(fault["fault_file"])
        self.assertIsNotNone(self.query("SELECT reviewed_at FROM flags WHERE submission_id=?",
                                        (first["id"],))[0]["reviewed_at"])   # 只改数值：复核结论保留
        self.submit("Q9-EDIT", day, "early", 3, self.at(day, "09:40:00"), statuses={1: ("normal", "")},
                    edit_reason="复查正常")
        self.assertIsNone(self.query("SELECT reviewed_at FROM flags WHERE submission_id=?", (first["id"],))[0]["reviewed_at"])
        third = self.query("SELECT * FROM submissions WHERE device_id=? AND version=3", (device["id"],))[0]
        self.assertEqual([f["kind"] for f in self.query("SELECT kind FROM flags WHERE submission_id=?", (third["id"],))],
                         ["异常改回正常"])

    # ---- 第 6 条③、第 8 条：停用（报废）、调拨

    def test_stop_with_open_events_requires_choice_and_retire_voids_token(self):
        device = self.device("Q8-RETIRE")
        day = self.yesterday - timedelta(days=8)
        self.submit("Q8-RETIRE", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(115),
                    statuses={2: ("abnormal", "")})
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, f"/devices/{device['id']}/status", {"status": "封存", "note": "订单结束"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("未关闭的异常事件", page)
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM device_status_periods WHERE device_id=?",
                                    (device["id"],))[0]["n"], 0)
        self.post(staff, f"/devices/{device['id']}/status", {"status": "封存", "note": "订单结束",
                                                              "open_event_action": "keep"})
        event = self.query("SELECT * FROM abnormal_events WHERE device_id=?", (device["id"],))[0]
        self.assertEqual((event["state"], event["hold_on_retire"]), ("open", 1))
        page = self.post(staff, f"/devices/{device['id']}/retire", {"reason": "报废处置", "open_event_action": "close"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已停用（报废）", page)
        retired = self.query("SELECT * FROM devices WHERE id=?", (device["id"],))[0]
        self.assertIsNotNone(retired["retired_at"])
        self.assertNotEqual(retired["qr_token"], device["qr_token"])
        event = self.query("SELECT * FROM abnormal_events WHERE id=?", (event["id"],))[0]
        self.assertEqual((event["state"], event["close_mode"]), ("closed", "随停用人工关闭"))
        outbox = os.environ["CONFIG_OUTBOX"]
        latest = list_ready_packages(outbox)[-1]
        with open(os.path.join(outbox, latest), "rb") as handle:
            _, config = open_package(latest, handle.read(), "test-passphrase")
        self.assertNotIn("Q8-RETIRE", [d["code"] for d in config["devices"]])
        self.assertNotIn("open_returns", config)
        self.assertEqual(len(self.query("SELECT * FROM submissions WHERE device_id=?", (device["id"],))), 1)   # 历史保留

    def test_transfer_keeps_attribution_and_history_needs_grant(self):
        from main.inspection_status import tally_period
        device = self.device("Q8-MOVE")
        day = self.yesterday - timedelta(days=9)
        self.submit("Q8-MOVE", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(116))
        submission_id = self.submission_id(device["id"], day, "early")
        self.assertEqual(self.post(self.client_as("staff_jj", "staff123"), f"/devices/{device['id']}/transfer",
                                   {"to_division": "重型装配事业部", "reason": "x"}).status_code, 403)
        self.post(self.client_as("dept", "dept123"), f"/devices/{device['id']}/transfer",
                  {"to_division": "重型装配事业部", "to_team": "丁班组", "reason": "产线调整"})
        connection = database.connect()
        try:
            row = connection.execute("SELECT * FROM devices WHERE id=?", (device["id"],)).fetchone()
            _, by_division, _, _ = tally_period(connection, [row], day, day, factory_now())
        finally:
            connection.close()
        self.assertEqual(row["division"], "重型装配事业部")
        self.assertEqual(by_division["精密加工事业部"].on_time, 1)            # 调拨前的结论仍记在原事业部
        self.assertEqual(self.client_as("staff_jj", "staff123").get(f"/submissions/{submission_id}").status_code, 200)
        staff_zp = self.client_as("staff_zp", "staff123")
        self.assertEqual(staff_zp.get(f"/submissions/{submission_id}").status_code, 404)   # 新事业部默认看不到调拨前
        self.assertIn("调拨前（未授权查看）", staff_zp.get(f"/matrix?device={device['id']}&date={day}").get_data(as_text=True))
        self.assertEqual(self.post(staff_zp, f"/devices/{device['id']}/history-grant",
                                   {"division": "重型装配事业部"}).status_code, 403)
        self.post(self.client_as("admin", "admin123"), f"/devices/{device['id']}/history-grant",
                  {"division": "重型装配事业部"})
        self.assertEqual(staff_zp.get(f"/submissions/{submission_id}").status_code, 200)

    def test_changed_pages_render_for_each_role(self):
        """改动过的页面三种角色都能正常打开（易用性：动作入口按权限出现）。"""
        self.keep_months_open()
        device = self.device("Q0-PAGES")
        day = self.yesterday - timedelta(days=11)
        self.submit("Q0-PAGES", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(119),
                    statuses={2: ("abnormal", "")})
        submission_id = self.submission_id(device["id"], day, "early")
        pages = ["/", "/reports?mode=month", "/matrix", "/flags?show=all", "/abnormal", "/submissions",
                 f"/submissions/{submission_id}", "/exceptions", "/notifications", f"/devices/{device['id']}"]
        for username, password, extra in (("admin", "admin123", ["/monthly"]), ("dept", "dept123", ["/monthly"]),
                                          ("staff_jj", "staff123", [])):
            client = self.client_as(username, password)
            for path in pages + extra:
                self.assertEqual(client.get(path).status_code, 200, f"{username} 打开 {path}")
        detail = self.client_as("staff_jj", "staff123").get(f"/submissions/{submission_id}").get_data(as_text=True)
        self.assertIn("后台更正", detail)
        self.assertIn("标记有疑问", detail)
        self.assertNotIn("退回", detail)

    # ---- 第 7 条：照片清理保护

    def test_photo_purge_skips_pending_review_and_open_fault_events(self):
        device = self.device("Q7-PHOTO")
        day = self.yesterday - timedelta(days=10)
        self.submit("Q7-PHOTO", day, "early", 1, self.at(day, "09:00:00"), plate=photo_bytes(117),
                    statuses={2: ("abnormal", "")}, fault_photos={2: photo_bytes(118)})
        self.run_tasks()
        submission = self.query("SELECT * FROM submissions WHERE device_id=?", (device["id"],))[0]
        plate = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        fault = self.query("SELECT * FROM photo_files WHERE device_id=? AND kind='fault'", (device["id"],))[0]
        self.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at) VALUES (?,?,?,?,?)",
                     (submission["id"], device["id"], "照片拍摄时间异常", "测试", database.now_text()))
        expiry = photo_store._add_months(photo_store._partition_closing_day(plate["partition"]), 2) + timedelta(days=1)

        def rotate(today):
            connection = database.connect()
            photo_store.rotate_expired(connection, today, database.now_text())
            connection.commit()
            connection.close()
        rotate(expiry)
        self.assertTrue(os.path.exists(photo_store.original_path(plate["partition"], plate["name"])))   # 待复核：跳过
        self.assertTrue(os.path.exists(photo_store.original_path(fault["partition"], fault["name"])))   # 事件未关：跳过
        # 复核关闭 10 天、事件关闭 10 天：仍在 30 天保护期内
        closed_at = datetime.combine(expiry - timedelta(days=10), datetime.min.time(), FACTORY_TIMEZONE).isoformat()
        self.execute("UPDATE flags SET reviewed_at=?, reviewer='staff_jj', review_note='核实' WHERE submission_id=?",
                     (closed_at, submission["id"]))
        self.execute("UPDATE abnormal_events SET state='closed', closed_at=?, close_mode='设备员确认恢复' WHERE device_id=?",
                     (closed_at, device["id"]))
        rotate(expiry)
        self.assertTrue(os.path.exists(photo_store.original_path(plate["partition"], plate["name"])))
        rotate(expiry + timedelta(days=21))                                    # 关闭满 30 天
        self.assertFalse(os.path.exists(photo_store.original_path(plate["partition"], plate["name"])))
        self.assertFalse(os.path.exists(photo_store.original_path(fault["partition"], fault["name"])))
        self.assertIsNotNone(self.query("SELECT original_purged_at FROM photo_files WHERE name=?",
                                        (fault["name"],))[0]["original_purged_at"])


class QrTokenTests(_PipelineHelpers, unittest.TestCase):
    """工单 #6：二维码令牌作废重发与标签补打。"""

    @classmethod
    def setUpClass(cls):
        if not getattr(MainFlowTests, "items", None):
            MainFlowTests.setUpClass()
        cls.app = MainFlowTests.app
        cls.items = MainFlowTests.items
        cls.yesterday = MainFlowTests.yesterday
        import_inbox()

    client_as = MainFlowTests.client_as
    post = MainFlowTests.post
    device = RulingsTests.device

    def fresh(self, device_id):
        return self.query("SELECT * FROM devices WHERE id=?", (device_id,))[0]

    def history(self, device_id):
        return self.query("SELECT * FROM qr_token_history WHERE device_id=? ORDER BY id", (device_id,))

    def latest_config(self):
        outbox = os.environ["CONFIG_OUTBOX"]
        latest = list_ready_packages(outbox)[-1]
        with open(os.path.join(outbox, latest), "rb") as handle:
            return open_package(latest, handle.read(), "test-passphrase")[1]

    def deliver_with_token(self, code, token, day, shift_key, received_at, exception=False):
        """伪造一个带扫码令牌的采集端包（提交或免检申报）并导入，返回导入结果计数。"""
        from common.ferry_package import KIND_EXCEPTION
        if exception:
            payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "reason": "停机维修",
                       "declarer": "测试", "declared_at": received_at.isoformat()}
            kind = KIND_EXCEPTION
        else:
            payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": 1,
                       "signer": "测试", "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
                       "form_opened_at": received_at.isoformat(), "plate_photo": None,
                       "results": [{"item_id": item["id"], "item_name": item["name"], "status": "normal", "value": "",
                                    "note": "", "fault_photo": None} for item in self.items]}
            kind = KIND_SUBMISSION
        if token is not None:
            payload["qr_token"] = token
        pkg_id, filename, data = build_package(kind, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        return pkg_id, filename, import_inbox()

    # ---- 第 1 条：作废重发

    def test_reissue_requires_reason_and_leaves_full_trail(self):
        from common.ferry_package import qr_token_digest
        device = self.device("Q6-REISSUE")
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, f"/devices/{device['id']}/reissue-token", {"reason": ""},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("没有作废", page)
        page = self.post(staff, f"/devices/{device['id']}/reissue-token", {"reason": "其他", "detail": ""},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("原因选「其他」时请写明具体情况", page)
        self.assertEqual(self.fresh(device["id"])["qr_token"], device["qr_token"])     # 没填好原因就没作废

        page = self.post(staff, f"/devices/{device['id']}/reissue-token",
                         {"reason": "标签污损", "detail": "油污盖住无法识读"}, follow_redirects=True).get_data(as_text=True)
        self.assertIn("旧二维码已作废", page)
        new_token = self.fresh(device["id"])["qr_token"]
        self.assertNotEqual(new_token, device["qr_token"])
        old_row, new_row = self.history(device["id"])
        self.assertEqual((old_row["token_hash"], old_row["revoke_kind"], old_row["revoked_by"], old_row["revoke_reason"]),
                         (qr_token_digest(device["qr_token"]), "reissued", "staff_jj", "标签污损：油污盖住无法识读"))
        self.assertEqual(old_row["replaced_by_id"], new_row["id"])                     # 新旧对应关系
        self.assertIsNone(new_row["revoked_at"])
        self.assertEqual(new_row["token_hash"], qr_token_digest(new_token))
        self.assertNotIn(device["qr_token"], str(dict(old_row)))                       # 留痕不存旧令牌明文
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='二维码令牌作废重发' AND detail LIKE ?",
                                   ("%Q6-REISSUE%标签污损%",)))
        self.assertIn("已作废", page)                                                  # 设备详情页上的留痕表
        # 第②层：配置包带新令牌与旧令牌摘要
        config = self.latest_config()
        self.assertEqual(next(d for d in config["devices"] if d["code"] == "Q6-REISSUE")["qr_token"], new_token)
        revoked = [r for r in config["revoked_tokens"] if r["device_code"] == "Q6-REISSUE"]
        self.assertEqual([(r["token_hash"], r["kind"]) for r in revoked], [(qr_token_digest(device["qr_token"]), "reissued")])
        self.assertNotIn(device["qr_token"], str(config["revoked_tokens"]))

    def test_old_tokens_are_never_reused(self):
        from main import device_registry
        device = self.device("Q6-NOREUSE")
        connection = database.connect()
        try:
            # 让随机数「恰好」先生成一个用过的令牌：必须跳过它
            with mock.patch.object(device_registry, "new_qr_token", side_effect=[device["qr_token"], "brand-new-token-0001"]):
                token = device_registry.reissue_qr_token(connection, device, "测试", "标签遗失")
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(token, "brand-new-token-0001")

    def test_reissue_is_scoped_to_own_division(self):
        other = self.device("Q6-OTHERDIV", division="演示其他事业部")
        staff = self.client_as("staff_jj", "staff123")
        response = self.post(staff, f"/devices/{other['id']}/reissue-token", {"reason": "标签遗失"})
        self.assertEqual(response.status_code, 404)                                    # 越权：服务端拒绝
        self.assertEqual(self.fresh(other["id"])["qr_token"], other["qr_token"])
        dept = self.client_as("dept", "dept123")                                       # 设备部门管全部
        self.post(dept, f"/devices/{other['id']}/reissue-token", {"reason": "设备转移"})
        self.assertNotEqual(self.fresh(other["id"])["qr_token"], other["qr_token"])

    def test_retire_records_token_revocation(self):
        device = self.device("Q6-RETIRE")
        admin = self.client_as("admin", "admin123")
        self.post(admin, f"/devices/{device['id']}/retire", {"reason": "报废处置"})
        rows = self.history(device["id"])
        self.assertTrue(all(row["revoked_at"] and row["revoke_kind"] == "retired" for row in rows))
        self.assertEqual(len(self.query("SELECT 1 FROM qr_token_history WHERE device_id=? AND revoked_at IS NULL",
                                        (device["id"],))), 0)
        config = self.latest_config()
        self.assertEqual([r["kind"] for r in config["revoked_tokens"] if r["device_code"] == "Q6-RETIRE"], ["retired"])
        page = self.post(admin, f"/devices/{device['id']}/reissue-token", {"reason": "标签遗失"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("设备已停用（报废），不能再发新二维码", page)

    def test_backfill_gives_legacy_devices_a_history_row(self):
        from main.device_registry import backfill_token_history
        device = self.device("Q6-LEGACY")
        connection = database.connect()
        try:
            connection.execute("DELETE FROM qr_token_history WHERE device_id=?", (device["id"],))   # 模拟工单 #6 之前的库
            backfill_token_history(connection)
            backfill_token_history(connection)                                         # 幂等
            connection.commit()
        finally:
            connection.close()
        rows = self.history(device["id"])
        self.assertEqual([(row["issue_note"], row["revoked_at"]) for row in rows], [("旧库补登", None)])

    # ---- 第 1 条：主系统侧即刻拦截（导入层）

    def test_import_holds_old_token_used_after_revocation(self):
        device = self.device("Q6-HOLD")
        other = self.device("Q6-HOLD-OTHER")
        old_token = device["qr_token"]
        day = self.yesterday - timedelta(days=2)
        admin = self.client_as("admin", "admin123")
        self.post(admin, f"/devices/{device['id']}/reissue-token", {"reason": "标签遗失"})
        # 把作废时刻钉在 day 10:00，便于构造「作废前 / 作废后」收妥的包
        self.execute("UPDATE qr_token_history SET revoked_at=? WHERE device_id=? AND revoked_at IS NOT NULL",
                     (self.at(day, "10:00:00").isoformat(timespec="seconds"), device["id"]))
        new_token = self.fresh(device["id"])["qr_token"]

        # 作废前在采集端收妥的：那时旧令牌还有效，照常入账
        _, _, counts = self.deliver_with_token("Q6-HOLD", old_token, day, "early", self.at(day, "09:00:00"))
        self.assertEqual(counts["imported"], 1)
        # 作废后（摆渡间隙里）仍用旧令牌：拦下，不入正式账，包留拦截区，导入记录与通知可见
        pkg_id, filename, counts = self.deliver_with_token("Q6-HOLD", old_token, day, "mid", self.at(day, "16:40:00"))
        self.assertEqual((counts["held"], counts["imported"]), (1, 0))
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM submissions WHERE device_id=? AND shift_key='mid' "
                                    "AND biz_date=?", (device["id"], str(day)))[0]["n"], 0)
        # 工单 #8 第 2 条：逐条拦截，记录原样存进拦截区（旧单条包的记录编号沿用包编号）
        from main import held_records
        self.assertTrue(os.path.exists(held_records.record_path(pkg_id)))
        self.assertEqual(self.query("SELECT state FROM held_records WHERE submission_uuid=?", (pkg_id,))[0]["state"],
                         "pending")
        record = self.query("SELECT * FROM ferry_imports WHERE filename=?", (filename,))[0]
        self.assertEqual(record["result"], "held")
        notice = self.query("SELECT * FROM notifications WHERE dedupe_key=?", (f"作废令牌拦截:{pkg_id}",))
        self.assertEqual((notice[0]["kind"], notice[0]["division"]), ("作废令牌提交被拦截", "精密加工事业部"))
        ferry_page = admin.get("/ferry").get_data(as_text=True)
        self.assertIn("作废令牌拦截待处理", ferry_page)
        # 免检申报同样拦截
        _, _, counts = self.deliver_with_token("Q6-HOLD", old_token, day, "night", self.at(day, "23:50:00"),
                                               exception=True)
        self.assertEqual(counts["held"], 1)
        # 别的设备的令牌：拦截；新令牌、没带令牌的旧版采集端包：照常入账
        _, _, counts = self.deliver_with_token("Q6-HOLD", other["qr_token"], day + timedelta(days=1), "early",
                                               self.at(day + timedelta(days=1), "09:00:00"))
        self.assertEqual(counts["held"], 1)
        _, _, counts = self.deliver_with_token("Q6-HOLD", new_token, day, "mid", self.at(day, "17:00:00"))
        self.assertEqual(counts["imported"], 1)
        _, _, counts = self.deliver_with_token("Q6-HOLD", None, day + timedelta(days=1), "mid",
                                               self.at(day + timedelta(days=1), "17:00:00"))
        self.assertEqual(counts["imported"], 1)

    execute = RulingsTests.execute

    # ---- 第 2 条：标签补打

    def test_label_plan_groups_by_division_and_team(self):
        from main.label_sheets import LAYOUTS, NO_TEAM, plan_pages
        devices = ([{"code": f"A-{i:02d}", "name": "虚构设备", "division": "演示一部", "team": "一班"} for i in range(23)]
                   + [{"code": "A-90", "name": "虚构设备", "division": "演示一部", "team": ""}]
                   + [{"code": "B-01", "name": "虚构设备", "division": "演示二部", "team": "二班"}])
        pages = plan_pages(devices, LAYOUTS["a4-21"], skip_cells=5)
        summary = [(p["kind"], p["group"], len(p["devices"]), p["skip"]) for p in pages]
        self.assertEqual(summary, [
            ("checklist", ("演示一部", "一班"), 23, 0),
            ("labels", ("演示一部", "一班"), 16, 5),          # 第一张从第 6 格开始，21-5=16 格
            ("labels", ("演示一部", "一班"), 7, 0),           # 剩下的另起一页，不再跳格
            ("checklist", ("演示一部", NO_TEAM), 1, 0),       # 每组另起一页；没班组的排在本事业部最后
            ("labels", ("演示一部", NO_TEAM), 1, 0),
            ("checklist", ("演示二部", "二班"), 1, 0),
            ("labels", ("演示二部", "二班"), 1, 0)])
        self.assertEqual([(p["page_in_group"], p["pages_in_group"]) for p in pages if p["kind"] == "labels"][:2],
                         [(1, 2), (2, 2)])
        thermal = plan_pages(devices, LAYOUTS["thermal-60x40"], skip_cells=5)
        self.assertEqual([p["kind"] for p in thermal[:3]], ["cover", "labels", "labels"])   # 热敏纸：分隔签 + 一页一张
        self.assertEqual(len(thermal), 3 + len(devices))
        self.assertEqual(plan_pages(devices, LAYOUTS["a4-21"], skip_cells=99)[1]["skip"], 20)  # 至少留一格

    def test_label_pages_and_pdf_respect_scope(self):
        staff = self.client_as("staff_jj", "staff123")
        page = staff.get("/labels").get_data(as_text=True)
        self.assertIn("101-01", page)
        self.assertNotIn("201-01", page)
        response = staff.get("/labels.pdf?division=精密加工事业部&layout=a4-21")
        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.mimetype, "application/pdf")
        self.assertTrue(response.data.startswith(b"%PDF"))
        other_division = MainFlowTests.devices["201-01"]["division"]
        self.assertEqual(staff.get(f"/labels.pdf?division={other_division}").status_code, 404)
        self.assertEqual(staff.get(f"/labels.pdf?device_id={MainFlowTests.devices['201-01']['id']}").status_code, 404)
        single = staff.get(f"/labels.pdf?device_id={MainFlowTests.devices['101-01']['id']}&layout=thermal-60x40")
        self.assertEqual(single.status_code, 200)
        page_count = single.data.count(b"/Type /Page") - single.data.count(b"/Type /Pages")
        self.assertEqual(page_count, 2)                                                # 热敏纸：分隔签 + 1 张标签
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='打印二维码标签' AND detail LIKE ?",
                                   ("%101-01%",)))
        self.assertEqual(staff.get("/qrprint").status_code, 302)                       # 旧书签转到标签页

    def test_new_device_goes_to_first_label_and_retired_device_not_printed(self):
        admin = self.client_as("admin", "admin123")
        response = self.post(admin, "/devices/add", {"code": "Q6-NEW", "name": "虚构新设备", "division": "精密加工事业部",
                                                     "template_id": self.items[0]["template_id"]})
        self.assertIn("/labels?device_id=", response.headers["Location"])             # 建档后直接去打首张标签
        device = self.query("SELECT * FROM devices WHERE code='Q6-NEW'")[0]
        self.assertEqual([row["issue_note"] for row in self.history(device["id"])], ["建档首发"])
        self.post(admin, f"/devices/{device['id']}/retire", {"reason": "录错作废"})
        page = admin.get(f"/labels?device_id={device['id']}").get_data(as_text=True)
        self.assertIn("已停用（报废），不再打印标签", page)
        self.assertNotIn("Q6-NEW", admin.get("/labels").get_data(as_text=True))
        self.assertEqual(admin.get(f"/devices/{device['id']}/qr.png").status_code, 404)


class FerryDefenseTests(_PipelineHelpers, unittest.TestCase):
    """工单 #8：摆渡导入防线——逐条导入与强幂等、作废令牌拦截区处置、心跳断流保护与时钟比对、
    异常图片降级、配置包白名单、乱序晚到包标记。"""

    @classmethod
    def setUpClass(cls):
        if not getattr(MainFlowTests, "items", None):
            MainFlowTests.setUpClass()
        cls.app = MainFlowTests.app
        cls.items = MainFlowTests.items
        cls.yesterday = MainFlowTests.yesterday
        import_inbox()

    client_as = MainFlowTests.client_as
    post = MainFlowTests.post
    device = RulingsTests.device
    execute = RulingsTests.execute

    def tearDown(self):
        # 心跳与中断记录会影响所有用例的漏检判定（水位线），每个用例结束都清掉
        self.execute("DELETE FROM ferry_heartbeats")
        self.execute("DELETE FROM ferry_link_outages")

    def content(self, code, day, shift_key, received_at, plate=None, token=None, status="normal"):
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": 1, "signer": "测试",
                   "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
                   "form_opened_at": received_at.isoformat(), "plate_photo": plate,
                   "results": [{"item_id": item["id"], "item_name": item["name"],
                                "status": status if item["seq"] == 1 else "normal", "value": "", "note": "",
                                "fault_photo": None} for item in self.items]}
        if token:
            payload["qr_token"] = token
        return payload

    def deliver_batch(self, records):
        """records：[(种类, 记录编号, 内容)]，封一个 batch 包导入，返回 (文件名, 包级计数)。"""
        from common.ferry_package import KIND_BATCH
        _, filename, data = build_package(KIND_BATCH, {"records": [
            {"record_kind": kind, "submission_uuid": record_uuid, "content": content}
            for kind, record_uuid, content in records]}, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        return filename, import_inbox()

    def deliver_heartbeat(self, sent_at, backlog=0, oldest=None, generated=None, applied=None):
        from common.ferry_package import KIND_HEARTBEAT
        payload = {"sent_at": sent_at.isoformat(), "backlog": backlog, "failed": 0,
                   "oldest_unpackaged_received_at": oldest.isoformat() if oldest else None,
                   "config_generated_at": generated.isoformat() if generated else None,
                   "config_applied_at": applied.isoformat() if applied else None}
        _, filename, data = build_package(KIND_HEARTBEAT, payload, "test-passphrase", created_at=sent_at)
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        import_inbox()
        return filename

    def record_results(self, filename):
        return {row["submission_uuid"]: row["result"]
                for row in self.query("SELECT * FROM ferry_records WHERE filename=?", (filename,))}

    # ---- 第 3 条：逐条导入、强幂等

    def test_batch_records_import_one_by_one_and_replay_is_idempotent(self):
        from common.ferry_package import KIND_EXCEPTION, new_submission_uuid
        self.device("F8-BATCH-A")
        self.device("F8-BATCH-B")
        day = self.yesterday - timedelta(days=3)
        first, second, third = new_submission_uuid(), new_submission_uuid(), new_submission_uuid()
        records = [
            ("submission", first, self.content("F8-BATCH-A", day, "early", self.at(day, "09:00:00"))),
            ("submission", second, self.content("F8-BATCH-B", day, "early", self.at(day, "09:10:00"))),
            (KIND_EXCEPTION, third, {"device_code": "F8-BATCH-A", "biz_date": str(day), "shift_key": "night",
                                     "reason": "停机维修", "declarer": "测试",
                                     "declared_at": self.at(day, "22:30:00").isoformat()})]
        filename, counts = self.deliver_batch(records)
        self.assertEqual(counts["imported"], 1)
        self.assertEqual(set(self.record_results(filename).values()), {"imported"})
        self.assertEqual(len(self.query("SELECT 1 FROM submissions WHERE submission_uuid IN (?,?)", (first, second))), 2)
        self.assertEqual(len(self.query("SELECT 1 FROM shift_exceptions WHERE submission_uuid=?", (third,))), 1)
        # 同样的记录换个包再送（摆渡重试、备份恢复后重放）：逐条认出是重复，不重复入账
        filename, counts = self.deliver_batch(records)
        self.assertEqual((counts["duplicate"], counts["imported"]), (1, 0))
        self.assertEqual(set(self.record_results(filename).values()), {"duplicate"})
        self.assertEqual(len(self.query("SELECT 1 FROM submissions WHERE submission_uuid=?", (first,))), 1)
        admin = self.client_as("admin", "admin123")
        self.assertIn("逐条记录结果", admin.get("/ferry").get_data(as_text=True))

    def test_queue_json_counts_imported_records_not_packages(self):
        """压测按已入账记录条数判断导完（一个包两条记录：包数 +1、记录数 +2）。"""
        from common.ferry_package import new_submission_uuid
        self.device("F8-COUNT-A")
        self.device("F8-COUNT-B")
        day = self.yesterday - timedelta(days=3)
        admin = self.client_as("admin", "admin123")
        before = admin.get("/queue.json").get_json()
        self.deliver_batch([("submission", new_submission_uuid(), self.content("F8-COUNT-A", day, "mid", self.at(day, "17:00:00"))),
                            ("submission", new_submission_uuid(), self.content("F8-COUNT-B", day, "mid", self.at(day, "17:05:00")))])
        after = admin.get("/queue.json").get_json()
        self.assertEqual((after["imported_packages"] - before["imported_packages"],
                          after["imported_records"] - before["imported_records"]), (1, 2))

    def test_bad_record_is_rejected_alone(self):
        from common.ferry_package import new_submission_uuid
        self.device("F8-BAD")
        day = self.yesterday - timedelta(days=3)
        bad_uuid, good_uuid = new_submission_uuid(), new_submission_uuid()
        bad = self.content("F8-BAD", day, "early", self.at(day, "09:00:00"))
        bad["shift_key"] = "不存在的班次"
        filename, counts = self.deliver_batch([("submission", bad_uuid, bad),
                                               ("submission", good_uuid,
                                                self.content("F8-BAD", day, "mid", self.at(day, "17:00:00")))])
        self.assertEqual(self.record_results(filename), {bad_uuid: "rejected", good_uuid: "imported"})
        self.assertEqual(counts["imported"], 1)                                   # 有入账的包整体记「已导入」
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.imported_dir, filename)))

    def test_late_record_is_marked_out_of_order(self):
        from common.ferry_package import new_submission_uuid
        self.device("F8-LATE")
        day = self.yesterday - timedelta(days=5)
        later, earlier = new_submission_uuid(), new_submission_uuid()
        self.deliver_batch([("submission", later, self.content("F8-LATE", day, "mid", self.at(day, "17:00:00")))])
        filename, _ = self.deliver_batch([("submission", earlier, self.content(
            "F8-LATE", day, "early", self.at(day, "09:00:00"), status="abnormal"))])
        self.assertEqual(self.query("SELECT out_of_order FROM ferry_records WHERE submission_uuid=?",
                                    (earlier,))[0]["out_of_order"], 1)
        # 早班异常、中班正常：自晚到点起重算后，早班开的事件被中班关闭
        device_id = self.query("SELECT id FROM devices WHERE code='F8-LATE'")[0]["id"]
        events = self.query("SELECT state FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted'",
                            (device_id, self.items[0]["id"]))
        self.assertEqual([e["state"] for e in events], ["closed"])

    # ---- 第 2 条：作废令牌拦截区

    def held_record(self, code, division="精密加工事业部"):
        from common.ferry_package import new_submission_uuid
        device = self.device(code, division=division)
        admin = self.client_as("admin", "admin123")
        self.post(admin, f"/devices/{device['id']}/reissue-token", {"reason": "标签遗失"})
        record_uuid = new_submission_uuid()
        day = factory_now().date()
        filename, counts = self.deliver_batch([("submission", record_uuid, self.content(
            code, day, "early", factory_now() + timedelta(seconds=1), token=device["qr_token"]))])
        self.assertEqual(counts["held"], 1)
        return record_uuid, filename

    def test_held_record_can_be_released_by_own_division_only(self):
        record_uuid, filename = self.held_record("F8-HELD-REL")
        self.assertEqual(self.record_results(filename), {record_uuid: "held"})
        held = self.query("SELECT * FROM held_records WHERE submission_uuid=?", (record_uuid,))[0]
        self.assertEqual((held["state"], held["division"]), ("pending", "精密加工事业部"))
        staff = self.client_as("staff_jj", "staff123")
        page = staff.get("/held-records").get_data(as_text=True)
        self.assertIn("F8-HELD-REL", page)
        self.assertIn("拦截待处理", page)                                              # 导航上有入口
        page = self.post(staff, f"/held-records/{record_uuid}/release", {"note": ""},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("请写明放行理由", page)
        self.post(staff, f"/held-records/{record_uuid}/release", {"note": "核实是本设备的点检，新标签当时还没贴"})
        self.assertEqual(self.query("SELECT state FROM held_records WHERE submission_uuid=?",
                                    (record_uuid,))[0]["state"], "releasing")
        import_inbox()                                                                 # 后台入账任务
        self.assertEqual(self.query("SELECT state FROM held_records WHERE submission_uuid=?",
                                    (record_uuid,))[0]["state"], "released")
        self.assertEqual(len(self.query("SELECT 1 FROM submissions WHERE submission_uuid=?", (record_uuid,))), 1)
        notice = self.query("SELECT * FROM notifications WHERE dedupe_key=?", (f"作废令牌拦截:{record_uuid}",))[0]
        self.assertIsNotNone(notice["handled_at"])
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='放行拦截记录' AND detail LIKE ?",
                                   ("%F8-HELD-REL%",)))
        # 放行入账后同一条再送到：记重复
        _, counts = self.deliver_batch([("submission", record_uuid, self.content(
            "F8-HELD-REL", factory_now().date(), "early", factory_now()))])
        self.assertEqual(counts["duplicate"], 1)

    def test_held_record_discard_and_division_scope(self):
        record_uuid, _ = self.held_record("F8-HELD-OTHER", division="演示其他事业部")
        staff = self.client_as("staff_jj", "staff123")
        self.assertNotIn("F8-HELD-OTHER", staff.get("/held-records").get_data(as_text=True))   # 看不到别的事业部
        page = self.post(staff, f"/held-records/{record_uuid}/discard", {"note": "来历不明"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("无权处置", page)
        dept = self.client_as("dept", "dept123")
        self.post(dept, f"/held-records/{record_uuid}/discard", {"note": "来历不明，作废"})
        held = self.query("SELECT * FROM held_records WHERE submission_uuid=?", (record_uuid,))[0]
        self.assertEqual((held["state"], held["handled_by"]), ("discarded", "dept"))
        self.assertEqual(self.query("SELECT 1 FROM submissions WHERE submission_uuid=?", (record_uuid,)), [])
        page = self.post(dept, f"/held-records/{record_uuid}/release", {"note": "再放行"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("不能再处置", page)

    # ---- 第 4 条：心跳、断流红条、待摆渡确认与补判、时钟比对

    def test_link_outage_suspends_missing_verdicts_and_rejudges_after_recovery(self):
        from main import ferry_link, worker as main_worker
        from main.inspection_status import STATE_AWAITING_FERRY, STATE_MISSING, ShiftLedger
        device = self.device("F8-LINK")
        admin = self.client_as("admin", "admin123")
        self.assertNotIn("摆渡链路中断", admin.get("/").get_data(as_text=True))       # 从没收到心跳：不显示
        self.assertIn("尚未收到采集端心跳", admin.get("/ferry").get_data(as_text=True))
        # 采集端报：三天前收到的一条记录还没送出 → 那之后到点的班次只能「待摆渡确认」
        now = factory_now()
        oldest = now - timedelta(days=3)
        self.deliver_heartbeat(now, backlog=1, oldest=oldest)
        connection = database.connect()
        try:
            ledger = ShiftLedger(connection, [device], self.yesterday - timedelta(days=5), now.date())
            self.assertEqual(ledger.state(device, self.yesterday - timedelta(days=5), "early", now), STATE_MISSING)
            self.assertEqual(ledger.state(device, self.yesterday, "early", now), STATE_AWAITING_FERRY)
            # 超过 30 分钟没心跳：判中断、发通知，页面顶部红条
            self.assertTrue(ferry_link.check_link(connection, now + timedelta(minutes=31)))
            self.assertFalse(ferry_link.check_link(connection, now + timedelta(minutes=40)))   # 一次中断只记一次
            connection.commit()
        finally:
            connection.close()
        self.execute("UPDATE ferry_heartbeats SET received_at=?",
                     ((now - timedelta(minutes=45)).isoformat(timespec="seconds"),))
        page = admin.get("/").get_data(as_text=True)
        self.assertIn("摆渡链路中断", page)
        self.assertIn("暂停判漏检", page)
        self.assertTrue(self.query("SELECT 1 FROM notifications WHERE kind='摆渡链路中断'"))
        frozen_before = self.query("SELECT 1 FROM missed_shift_verdicts WHERE device_id=? AND biz_date=?",
                                   (device["id"], str(self.yesterday)))
        self.assertEqual(frozen_before, [])
        # 恢复：收到心跳且积压清零 → 补判，冻结断流期间的漏检
        self.deliver_heartbeat(factory_now(), backlog=0)
        self.assertIsNotNone(self.query("SELECT recovered_at FROM ferry_link_outages")[0]["recovered_at"])
        connection = database.connect()
        try:
            main_worker.run_missed_freeze(connection)
        finally:
            connection.close()
        outage = self.query("SELECT * FROM ferry_link_outages")[0]
        self.assertIsNotNone(outage["rejudged_at"])
        self.assertTrue(self.query("SELECT 1 FROM missed_shift_verdicts WHERE device_id=? AND biz_date=?",
                                   (device["id"], str(self.yesterday))))
        self.assertNotIn("摆渡链路中断：", admin.get("/").get_data(as_text=True))

    def test_clock_skew_alarm(self):
        admin = self.client_as("admin", "admin123")
        now = factory_now()
        self.deliver_heartbeat(now, generated=now - timedelta(minutes=10), applied=now - timedelta(minutes=9, seconds=59))
        self.assertNotIn("双端时钟偏移告警", admin.get("/").get_data(as_text=True))
        # 采集端时钟快了 5 分钟：发出时刻比主系统收到时刻还晚，偏差下限就超过 60 秒
        self.deliver_heartbeat(now + timedelta(minutes=5))
        page = admin.get("/").get_data(as_text=True)
        self.assertIn("双端时钟偏移告警", page)
        self.assertIn("采集端时钟比主系统快至少", page)

    def test_heartbeat_with_bad_content_is_rejected(self):
        from common.ferry_package import KIND_HEARTBEAT
        _, filename, data = build_package(KIND_HEARTBEAT, {"sent_at": "不是时间", "backlog": 0}, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        self.assertEqual(import_inbox()["rejected"], 1)
        self.assertEqual(self.query("SELECT result FROM ferry_imports WHERE filename=?", (filename,))[0]["result"],
                         "rejected")

    # ---- 第 5 条：异常图片降级

    def test_undecodable_photo_is_kept_and_flagged_without_blocking_queue(self):
        from common.ferry_package import new_submission_uuid
        self.device("F8-PHOTO")
        day = self.yesterday - timedelta(days=4)
        broken_heic = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic" + b"\x00" * 200   # 文件头是 HEIC，内容残缺
        record_uuid = new_submission_uuid()
        self.deliver_batch([("submission", record_uuid, self.content(
            "F8-PHOTO", day, "early", self.at(day, "09:00:00"),
            plate={"data_b64": base64.b64encode(broken_heic).decode(), "ext": "heic"}))])
        submission = self.query("SELECT * FROM submissions WHERE submission_uuid=?", (record_uuid,))[0]
        self.assertTrue(submission["plate_file"].endswith(".heic"))
        photo = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        self.assertEqual(photo["format_pending_review"], 1)
        self.assertIsNotNone(photo["processed_at"])                                   # 处理完成，不反复重试
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM task_queue WHERE state!='done'")[0]["n"], 0)
        self.assertEqual(submission["evidence_level"], "待复核")
        flags = self.query("SELECT kind FROM flags WHERE submission_id=?", (submission["id"],))
        self.assertIn("格式待人工核查", [f["kind"] for f in flags])
        with open(photo_store.original_path(photo["partition"], photo["name"]), "rb") as handle:
            self.assertEqual(handle.read(), broken_heic)                               # 原样保存
        admin = self.client_as("admin", "admin123")
        self.assertIn("格式待人工核查", admin.get(f"/submissions/{submission['id']}").get_data(as_text=True))
        response = admin.get(f"/photos/{submission['plate_file']}?original=1")
        self.assertEqual(response.status_code, 200)
        self.assertIn("attachment", response.headers.get("Content-Disposition", ""))   # 浏览器显示不了，按附件下载

    def test_unknown_image_format_is_stored_as_bin(self):
        from common.ferry_package import new_submission_uuid
        self.device("F8-BIN")
        day = self.yesterday - timedelta(days=4)
        record_uuid = new_submission_uuid()
        self.deliver_batch([("submission", record_uuid, self.content(
            "F8-BIN", day, "early", self.at(day, "09:00:00"),
            plate={"data_b64": base64.b64encode(b"RIFF????not-really-an-image").decode(), "ext": "jpg"}))])
        submission = self.query("SELECT * FROM submissions WHERE submission_uuid=?", (record_uuid,))[0]
        self.assertTrue(submission["plate_file"].endswith(".bin"))
        photo = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        self.assertEqual(photo["format_pending_review"], 1)

    @unittest.skipUnless(__import__("common.photo_evidence", fromlist=["x"]).HEIF_DECODER_AVAILABLE,
                         "没装 pillow-heif")
    def test_real_heic_photo_is_decoded(self):
        from common.ferry_package import new_submission_uuid
        buffer = io.BytesIO()
        Image.new("RGB", (64, 48), (200, 30, 30)).save(buffer, "HEIF")
        self.device("F8-HEIC")
        day = self.yesterday - timedelta(days=4)
        record_uuid = new_submission_uuid()
        self.deliver_batch([("submission", record_uuid, self.content(
            "F8-HEIC", day, "early", self.at(day, "09:00:00"),
            plate={"data_b64": base64.b64encode(buffer.getvalue()).decode(), "ext": "heic"}))])
        submission = self.query("SELECT * FROM submissions WHERE submission_uuid=?", (record_uuid,))[0]
        photo = self.query("SELECT * FROM photo_files WHERE name=?", (submission["plate_file"],))[0]
        self.assertEqual(photo["format_pending_review"], 0)
        self.assertTrue(os.path.exists(photo_store.work_path(photo["partition"], photo["name"])))   # 压缩副本已生成

    # ---- 第 1 条：配置包白名单

    def test_collector_config_carries_only_whitelisted_fields(self):
        from main.config_publish import (WHITELIST_DEVICE, WHITELIST_TOP, WhitelistViolation, build_collector_config,
                                         check_whitelist)
        connection = database.connect()
        try:
            config = build_collector_config(connection)
        finally:
            connection.close()
        self.assertLessEqual(set(config), WHITELIST_TOP)
        for device in config["devices"]:
            self.assertLessEqual(set(device), WHITELIST_DEVICE)
            self.assertNotIn("signer", json.dumps(device["recent_shifts"], ensure_ascii=False))
        config["devices"][0]["phone"] = "不该外发"
        with self.assertRaises(WhitelistViolation):
            check_whitelist(config)


class SupplementImportTests(_PipelineHelpers, unittest.TestCase):
    """工单 #9 第 2 条：追加异常补充上报（非原终端）在主系统的导入与呈现。"""

    @classmethod
    def setUpClass(cls):
        FerryDefenseTests.setUpClass.__func__(cls)

    client_as = MainFlowTests.client_as
    post = MainFlowTests.post
    device = RulingsTests.device
    execute = RulingsTests.execute
    ledger_state = RulingsTests.ledger_state
    content = FerryDefenseTests.content
    deliver_batch = FerryDefenseTests.deliver_batch
    record_results = FerryDefenseTests.record_results
    tearDown = FerryDefenseTests.tearDown

    def supplement(self, code, day, shift_key, received_at, item, note="主轴异响", token=None, fault=None):
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "signer": "赵六",
                   "received_at": received_at.isoformat(), "form_opened_at": received_at.isoformat(),
                   "discovered_at": "", "plate_photo": None,
                   "results": [{"item_id": item["id"], "item_name": item["name"], "note": note,
                                "fault_photo": {"data_b64": base64.b64encode(fault).decode(), "ext": "jpg"}
                                if fault else None}]}
        if token:
            payload["qr_token"] = token
        return payload

    def events_of(self, device_id, item):
        return self.query("SELECT * FROM abnormal_events WHERE device_id=? AND item_id=? ORDER BY id",
                          (device_id, item["id"]))

    def test_supplement_opens_event_notifies_and_leaves_original_alone(self):
        from common.ferry_package import KIND_SUPPLEMENT, new_submission_uuid
        device = self.device("S9-SUP")
        item = self.items[1]
        day = self.yesterday - timedelta(days=4)
        original, extra = new_submission_uuid(), new_submission_uuid()
        self.deliver_batch([("submission", original, self.content("S9-SUP", day, "early", self.at(day, "09:00:00")))])
        state_before = self.ledger_state(device["id"], day, "early")
        _, counts = self.deliver_batch([(KIND_SUPPLEMENT, extra, self.supplement(
            "S9-SUP", day, "early", self.at(day, "11:00:00"), item, fault=photo_bytes(91)))])
        self.assertEqual(counts["imported"], 1)
        rows = {row["submission_uuid"]: row for row in self.query(
            "SELECT * FROM submissions WHERE device_id=?", (device["id"],))}
        self.assertEqual(rows[original]["record_state"], "current")                  # 原记录不动
        self.assertEqual((rows[extra]["record_state"], rows[extra]["source"], rows[extra]["version"]),
                         ("supplement", "补充上报", 0))
        items = self.query("SELECT * FROM submission_items WHERE submission_id=?", (rows[extra]["id"],))
        self.assertEqual([(i["status"], i["note"]) for i in items], [("abnormal", "主轴异响")])
        self.assertTrue(items[0]["fault_file"])
        events = self.events_of(device["id"], item)
        self.assertEqual([(e["state"], e["opened_submission_id"]) for e in events], [("open", rows[extra]["id"])])
        notices = self.query("SELECT * FROM notifications WHERE kind='异常补充上报' AND device_id=?", (device["id"],))
        self.assertEqual(len(notices), 1)
        self.assertIn(item["name"], notices[0]["detail"])
        self.assertEqual(self.ledger_state(device["id"], day, "early"), state_before)  # 不改本班完成情况
        # 原手机随后在同一班把记录改一版（仍全部正常）：不关掉别人补报的异常
        later = self.content("S9-SUP", day, "early", self.at(day, "12:00:00"))
        later["version"], later["edit_reason"] = 2, "补签"
        self.deliver_batch([("submission", new_submission_uuid(), later)])
        self.assertEqual([e["state"] for e in self.events_of(device["id"], item)], ["open"])
        # 下一班点检正常：关闭
        self.deliver_batch([("submission", new_submission_uuid(),
                             self.content("S9-SUP", day, "mid", self.at(day, "17:00:00")))])
        events = self.events_of(device["id"], item)
        self.assertEqual([e["state"] for e in events], ["closed"])
        # 重放同一条补充上报：认出重复，不重复入账、不重复通知
        filename, counts = self.deliver_batch([(KIND_SUPPLEMENT, extra, self.supplement(
            "S9-SUP", day, "early", self.at(day, "11:00:00"), item))])
        self.assertEqual(counts["duplicate"], 1)
        self.assertEqual(len(self.query("SELECT 1 FROM submissions WHERE submission_uuid=?", (extra,))), 1)
        self.assertEqual(len(self.query("SELECT 1 FROM notifications WHERE kind='异常补充上报' AND device_id=?",
                                        (device["id"],))), 1)

    def test_supplement_alone_is_not_an_inspection(self):
        from common.ferry_package import KIND_SUPPLEMENT, new_submission_uuid
        device = self.device("S9-ALONE")
        day = self.yesterday - timedelta(days=4)
        before = self.ledger_state(device["id"], day, "night")
        self.deliver_batch([(KIND_SUPPLEMENT, new_submission_uuid(), self.supplement(
            "S9-ALONE", day, "night", self.at(day, "02:00:00"), self.items[0]))])
        self.assertEqual(self.ledger_state(device["id"], day, "night"), before)
        self.assertEqual(before, "missing")

    def test_detail_page_lists_supplement_separately_and_refuses_correction(self):
        from common.ferry_package import KIND_SUPPLEMENT, new_submission_uuid
        device = self.device("S9-PAGE")
        day = self.yesterday - timedelta(days=4)
        original, extra = new_submission_uuid(), new_submission_uuid()
        self.deliver_batch([("submission", original, self.content("S9-PAGE", day, "early", self.at(day, "09:00:00"))),
                            (KIND_SUPPLEMENT, extra, self.supplement("S9-PAGE", day, "early", self.at(day, "10:00:00"),
                                                                     self.items[2], note="漏油"))])
        ids = {row["submission_uuid"]: row["id"] for row in self.query(
            "SELECT id, submission_uuid FROM submissions WHERE device_id=?", (device["id"],))}
        admin = self.client_as("admin", "admin123")
        page = admin.get(f"/submissions/{ids[original]}").get_data(as_text=True)
        self.assertIn("本班异常补充上报", page)
        self.assertIn("漏油", page)
        self.assertIn("赵六", page)
        page = admin.get(f"/submissions/{ids[extra]}").get_data(as_text=True)
        self.assertIn("另一部手机追加的异常补充上报", page)
        self.assertNotIn(f"/submissions/{ids[extra]}/correct", page)          # 补充上报不进版本链，不提供更正
        self.assertIn("异常补充上报", admin.get("/submissions").get_data(as_text=True))

    def test_supplement_with_revoked_token_is_held(self):
        from common.ferry_package import KIND_SUPPLEMENT, new_submission_uuid
        device = self.device("S9-HELD")
        old_token = device["qr_token"]
        admin = self.client_as("admin", "admin123")
        self.post(admin, f"/devices/{device['id']}/reissue-token", {"reason": "标签遗失"})
        record_uuid = new_submission_uuid()
        day = factory_now().date()
        _, counts = self.deliver_batch([(KIND_SUPPLEMENT, record_uuid, self.supplement(
            "S9-HELD", day, "early", factory_now() + timedelta(seconds=1), self.items[0], token=old_token))])
        self.assertEqual(counts["held"], 1)
        self.assertIn("异常补充上报", admin.get("/held-records").get_data(as_text=True))


if __name__ == "__main__":
    unittest.main()
