# -*- coding: utf-8 -*-
"""工单 #12 测试：易用性补强批（采集页人因工程 + 设备员待办工作台）。

覆盖（与工单 #12 范围逐条对应；纯视觉/手感类——字号、热区、吸顶、遮罩样式——由易用性走查验收，这里只验页面元素在位）：
  采集端（CollectorUsabilityTests）
    1. 未关闭异常接班提醒：对应项高亮「上一班报异常：…，已持续 X 小时」、本班首次填写预选「异常」；
       改报「正常」不勾「确认已修好」不收、勾了才收；
    2. 分组一键正常：按部位分组、每组一个「本组全部正常」；数值项、关键安全项、有未关闭异常的项不在一键范围；
       正常/异常不再默认选好，没选的逐项列出不收；数值项填了值按范围自动判；
    3. 数值框旁固定显示单位、唤起小数键盘；标准与方法直显；
    4/7. 顶部设备核对条在位；动作顺序 ①确认班次 → ②拍铭牌 → ③逐项点检 → ④签名提交；
    5. 收据页「继续扫下一台」与本班计数配置；签名栏最近姓名快捷切换的挂点在位；
    6. 故障照 1–3 张进包（第 1 张 fault_photo、第 2–3 张 fault_photos_extra）；快捷标签默认值与可配置；
    8. 未绑模板只给明确提示、提交不收；封存设备展示状态与起止期、不给常规填表、提交不收；临时试车点检进包带 trial_run；
    12/13. 3 步引导卡只在填表页、微信内置浏览器引导（UA 检测、可关、本机记住、复制链接只作备用）在位。
  主系统（MainUsabilityTests）
    1/2/8. 配置包带未关闭异常的点检项编号、免检止期、关键安全项（白名单自检通过）；模板发布与变更摘要带关键安全项；
    6. 多张故障照入库与登记、照片可查看（含第 2、3 张）、受轮换保护、改单未重拍时整组沿用；补充上报同样支持；超过 3 张的包拒收；
    8. 临时试车点检标黄、通知设备员一次（同班改单不重复通知）；
    9. 首页一屏待办五张卡在位；标红待复核计数突出高危；进行中异常按持续时长倒序；
    10. 免检到期前 24 小时进待办；确认按期恢复后不再提醒；一键延期改止期、留痕、清掉确认；不在 24 小时内的不提醒；
    11. ERP 单号行内补录（后台请求回 JSON、留痕原值→新值）；按未填/已填、持续超过 X 天筛选；导出沿用筛选并写进审计范围。

与 tests/test_collector_flows.py、tests/test_main_flows.py 共用测试数据目录与夹具（借它们的辅助函数），
本文件只用自己新建的设备与配置。按文件名排序本文件在 test_ticket11 之后运行（它收尾时已删掉主系统数据目录），
所以这里开头按需重建、结尾删除；采集端数据目录同理（create_app 会重建）。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import base64
import io
import json
import os
import re
import shutil
import unittest
from datetime import datetime, timedelta
from unittest import mock

from tests import test_collector_flows as cbase    # 先导入：它们负责在导入业务模块前设好测试用环境变量
from tests import test_main_flows as base
from tests import test_ticket11_governance as gov

from openpyxl import load_workbook  # noqa: E402

from collector import local_store  # noqa: E402
from collector import worker as collector_worker  # noqa: E402
from collector.app import create_app  # noqa: E402
from common.business_calendar import FACTORY_TIMEZONE, factory_now, shift_of  # noqa: E402
from common.ferry_package import (KIND_BATCH, KIND_SUBMISSION, KIND_SUPPLEMENT, build_package,  # noqa: E402
                                  list_ready_packages, new_submission_uuid, open_package,
                                  write_package_atomically)
from main import database, photo_store, workbench  # noqa: E402
from main.config_publish import build_collector_config  # noqa: E402
from main.device_registry import set_device_status  # noqa: E402
from main.template_versions import change_summary, normalize_item  # noqa: E402

TOKEN = cbase.TOKEN
TOKEN_NO_TEMPLATE = "token-for-tests-no-template"
TOKEN_SEALED = "token-for-tests-sealed-0001"
# 采集端用例把「现在」钉在一个早班窗口内的时刻（服务器时间是权威）
MOMENT = cbase.at("2026-12-21T09:00:00")


def tearDownModule():
    shutil.rmtree(base.TEST_DIR, onexc=gov._remove_readonly)
    shutil.rmtree(cbase.TEST_DIR, ignore_errors=True)


def collector_config(sealed_until=None, open_items=None, safety=True):
    """采集端配置包（虚构样例）：T-01 正常设备（两个部位、含数值项与关键安全项）、T-02 没绑模板、T-03 封存。"""
    return {
        "generated_at": factory_now().isoformat(),
        "templates": [{"id": 1, "name": "测试模板", "version": 3, "items": [
            {"id": 101, "seq": 1, "part": "液压", "name": "油压", "standard": "0.4–0.6", "method": "读表",
             "fill_kind": "numeric", "range_low": 0.4, "range_high": 0.6, "range_unit": "MPa"},
            {"id": 102, "seq": 2, "part": "主轴", "name": "异响", "standard": "无异响", "method": "听",
             "fill_kind": "check", "range_low": None, "range_high": None, "range_unit": ""},
            {"id": 103, "seq": 3, "part": "主轴", "name": "急停按钮", "standard": "按下即停", "method": "试按",
             "fill_kind": "check", "range_low": None, "range_high": None, "range_unit": "", "safety_critical": safety},
            {"id": 104, "seq": 4, "part": "液压", "name": "油位", "standard": "在刻线内", "method": "目视",
             "fill_kind": "check", "range_low": None, "range_high": None, "range_unit": ""}]}],
        "devices": [
            {"code": "T-01", "name": "测试机", "division": "测试事业部", "team": "甲班", "template_id": 1,
             "qr_token": TOKEN, "shift_plan_names": "早班、中班、晚班", "open_abnormal_items": open_items or []},
            {"code": "T-02", "name": "新到机", "division": "测试事业部", "team": "", "template_id": None,
             "qr_token": TOKEN_NO_TEMPLATE, "shift_plan_names": "早班、中班、晚班"},
            {"code": "T-03", "name": "封存机", "division": "测试事业部", "team": "", "template_id": 1,
             "qr_token": TOKEN_SEALED, "shift_plan_names": "早班、中班、晚班", "status": "封存",
             "status_since": "2026-12-01", "status_until": sealed_until}],
    }


class CollectorUsabilityTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = create_app()
        cls.client = cls.app.test_client()

    def setUp(self):
        cbase.clear_local_submissions()
        self.deliver_config()

    def deliver_config(self, **kwargs):
        self.assertEqual(cbase.deliver(collector_config(**kwargs)), 1)
        collector_worker.run_until_idle()
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))

    def frozen(self):
        return mock.patch("collector.app.factory_now", return_value=MOMENT)

    def page(self, token=TOKEN, query=""):
        with self.frozen():
            return self.client.get(f"/f/{token}{query}").get_data(as_text=True)

    def fields_of(self, page):
        return dict(re.findall(r'name="(biz_date|shift_key|open_id)" value="([^"]*)"', page))

    def submit(self, data, token=TOKEN, files=None, query_page=""):
        page = self.page(token, query_page)
        form = {**self.fields_of(page), "signer": "钱七", "value_101": "0.5", **data}
        for name, content in (files or {}).items():
            form[name] = (io.BytesIO(content), f"{name}.jpg")
        if "plate_camera" not in form:
            form["plate_camera"] = (io.BytesIO(cbase.jpeg()), "plate.jpg")
        with self.frozen():
            return self.client.post(f"/f/{token}/submit", data=form, content_type="multipart/form-data")

    def outbox_payloads(self):
        collector_worker.run_until_idle()
        payloads = []
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            with open(os.path.join(os.environ["FERRY_OUTBOX"], name), "rb") as handle:
                header, payload = open_package(name, handle.read(), "test-passphrase")
            if header["kind"] == KIND_BATCH:
                payloads.extend(record["content"] for record in payload["records"])
        return payloads

    def local_count(self):
        connection = local_store.connect()
        try:
            return connection.execute("SELECT COUNT(*) AS n FROM submissions").fetchone()["n"]
        finally:
            connection.close()

    # ---- 第 1 条：未关闭异常接班提醒

    def test_open_abnormal_item_highlighted_preselected_and_needs_confirmation(self):
        self.deliver_config(open_items=[{"item_id": 102, "item_name": "异响", "opened_at": "2026-12-21T03:00:00+08:00"}])
        page = self.page()
        self.assertIn("上一班报异常：异响，已持续 6 小时", page)
        self.assertRegex(page, r'name="status_102" value="abnormal" checked')        # 预选「异常」
        self.assertNotRegex(page, r'name="status_104" value="(normal|abnormal)"[^>]*checked')  # 其他项不预选
        self.assertIn('name="confirm_recovered_102"', page)
        self.assertRegex(page, r'id="item-102"[^>]*data-quick="0"')                  # 不在一键正常范围
        # 主轴组只剩未关闭异常项与关键安全项：不出「本组全部正常」，写明须逐项确认
        self.assertEqual(page.count("本组全部正常</button>"), 1)
        self.assertIn("没有「本组全部正常」", page)
        base_answers = {"status_101": "normal", "status_103": "normal", "status_104": "normal"}
        refused = self.submit({**base_answers, "status_102": "normal"}).get_data(as_text=True)
        self.assertIn("上一班报的异常还没关闭", refused)
        self.assertIn("确认已修好", refused)
        self.assertEqual(self.local_count(), 0)
        accepted = self.submit({**base_answers, "status_102": "normal", "confirm_recovered_102": "1"})
        self.assertEqual(accepted.status_code, 303)
        self.assertEqual(self.local_count(), 1)

    def test_keeping_open_abnormal_needs_no_confirmation(self):
        self.deliver_config(open_items=[{"item_id": 102, "item_name": "异响", "opened_at": "2026-12-21T03:00:00+08:00"}])
        response = self.submit({"status_101": "normal", "status_102": "abnormal", "status_103": "normal",
                                "status_104": "normal", "note_102": "仍有异响"})
        self.assertEqual(response.status_code, 303)

    # ---- 第 2 条：分组一键正常、每项要有结论

    def test_items_grouped_by_part_with_quick_normal_exclusions(self):
        page = self.page()
        self.assertEqual(page.count("本组全部正常</button>"), 2)                        # 液压、主轴两组
        self.assertLess(page.index("逐项点检 · 液压"), page.index("逐项点检 · 主轴"))  # 组按部位首次出现的先后
        self.assertRegex(page, r'id="item-101"[^>]*data-quick="0"[^>]*data-why="数值项"')
        self.assertRegex(page, r'id="item-103"[^>]*data-quick="0"[^>]*data-why="关键安全项"')
        self.assertRegex(page, r'id="item-104"[^>]*data-quick="1"')
        self.assertIn("【关键安全项·须逐项确认】", page)
        self.assertNotRegex(page, r'name="status_\d+" value="normal" required checked')  # 不再默认「正常」

    def test_unanswered_items_are_listed_and_numeric_value_counts_as_answer(self):
        refused = self.submit({"status_102": "normal"}).get_data(as_text=True)
        self.assertIn("还有 2 项没选「正常/异常」", refused)
        self.assertIn("「急停按钮」", refused)
        self.assertIn("「油位」", refused)
        self.assertNotIn("「油压」", refused.split("还有 2 项")[1].split("请逐项")[0])  # 数值项填了值就算有结论
        self.assertEqual(self.local_count(), 0)
        # 数值项没点选、值超出范围：自动判异常
        accepted = self.submit({"status_102": "normal", "status_103": "normal", "status_104": "normal",
                                "value_101": "0.9"})
        self.assertEqual(accepted.status_code, 303)
        result = {r["item_id"]: r for r in self.outbox_payloads()[-1]["results"]}
        self.assertEqual((result[101]["status"], result[101]["auto_abnormal"]), ("abnormal", True))

    # ---- 第 3、4、7 条：大触控页面元素与动作顺序

    def test_fill_page_layout_unit_keypad_bar_and_step_order(self):
        page = self.page()
        self.assertIn('<span class="unit">MPa</span>', page)
        self.assertRegex(page, r'name="value_101"[^>]*inputmode="decimal"|inputmode="decimal"[^>]*name="value_101"')
        self.assertIn("标准：0.4–0.6｜方法：读表", page)
        self.assertIn('class="devbar', page)
        self.assertIn('<div class="code">T-01</div>', page)
        self.assertIn("班组：甲班", page)
        self.assertIn("min-height:3rem", page)                     # 热区 ≥48px（3rem）
        self.assertIn("html{font-size:16px", page)                 # 正文 16px
        steps = [page.index(text) for text in ("确认班次", "拍设备标识牌", "逐项点检 · 液压", "点检人签名")]
        self.assertEqual(steps, sorted(steps))
        self.assertIn('id="plate-saved"', page)                    # 拍完铭牌即提示已暂存本机
        self.assertIn('id="signer-chips"', page)                   # 最近 3 个姓名快捷切换的挂点

    # ---- 第 6 条：故障照多图与快捷标签

    def test_fault_photos_up_to_three_go_into_package(self):
        answers = {"status_101": "normal", "status_102": "abnormal", "status_103": "normal", "status_104": "normal",
                   "note_102": "异响"}
        response = self.submit(answers, files={"fault_102": cbase.jpeg(), "fault_102_2": cbase.jpeg(),
                                                "fault_102_3": cbase.jpeg()})
        self.assertEqual(response.status_code, 303)
        result = {r["item_id"]: r for r in self.outbox_payloads()[-1]["results"]}[102]
        self.assertIsNotNone(result["fault_photo"])
        self.assertEqual(len(result["fault_photos_extra"]), 2)
        self.assertTrue(all(photo["data_b64"] for photo in result["fault_photos_extra"]))

    def test_fault_photo_slots_and_quick_tags(self):
        page = self.page()
        for name in ("fault_102", "fault_102_2", "fault_102_3"):
            self.assertIn(f'name="{name}"', page)
        for tag in ("漏油", "异响", "松动", "超温", "缺件"):
            self.assertIn(f'data-tag="{tag}"', page)
        with mock.patch("collector.app.FAULT_TAGS", ["渗水"]):
            page = self.page()
        self.assertIn('data-tag="渗水"', page)
        self.assertNotIn('data-tag="漏油"', page)

    # ---- 第 8 条：设备兜底态

    def test_device_without_template_gets_clear_message_and_no_form(self):
        page = self.page(TOKEN_NO_TEMPLATE)
        self.assertIn("尚未配置点检模板", page)
        self.assertIn("请联系", page)
        self.assertNotIn("fill-form", page)
        with self.frozen():
            response = self.client.post(f"/f/{TOKEN_NO_TEMPLATE}/submit", data={"signer": "钱七"},
                                        headers={"X-Submit-Mode": "async"})
        self.assertEqual(response.status_code, 409)
        self.assertTrue(response.get_json()["final"])

    def test_sealed_device_shows_status_and_only_trial_entry(self):
        page = self.page(TOKEN_SEALED)
        self.assertIn("本设备当前「封存」，期间免检", page)
        self.assertIn("2026-12-01 起", page)
        self.assertIn("长期", page)
        self.assertIn(f'href="/f/{TOKEN_SEALED}?trial=1"', page)
        self.assertNotIn("fill-form", page)
        self.deliver_config(sealed_until="2026-12-31")
        self.assertIn("至 <b>2026-12-31</b>", self.page(TOKEN_SEALED))
        # 不是试车的提交不收
        with self.frozen():
            response = self.client.post(f"/f/{TOKEN_SEALED}/submit", data={"signer": "钱七"},
                                        headers={"X-Submit-Mode": "async"})
        self.assertEqual(response.status_code, 409)
        self.assertIn("常规点检已停用", response.get_json()["problem"])
        # 临时试车点检：照常填，顶部条变黄，提交包带 trial_run，收据页说明
        trial_page = self.page(TOKEN_SEALED, "?trial=1")
        self.assertIn('name="trial" value="1"', trial_page)
        self.assertIn('class="devbar trial"', trial_page)
        self.assertIn("&amp;trial=1", re.search(r'class="shiftbar">(.*?)</div>', trial_page).group(1))  # 换班次不丢试车
        response = self.submit({"trial": "1", "status_101": "normal", "status_102": "normal", "status_103": "normal",
                                "status_104": "normal"}, token=TOKEN_SEALED, query_page="?trial=1")
        self.assertEqual(response.status_code, 303)
        self.assertIn("trial=1", response.headers["Location"])
        self.assertTrue(self.outbox_payloads()[-1]["trial_run"])
        with self.frozen():
            receipt = self.client.get(response.headers["Location"]).get_data(as_text=True)
        self.assertIn("临时试车点检已提交", receipt)

    def test_regular_submission_is_not_trial(self):
        self.submit({"status_101": "normal", "status_102": "normal", "status_103": "normal", "status_104": "normal",
                     "trial": "1"})
        self.assertFalse(self.outbox_payloads()[-1]["trial_run"])     # 在用设备带了 trial 也不算试车

    # ---- 第 5、12、13 条：收据页连扫、引导层

    def test_receipt_offers_scan_next_and_counts_this_shift(self):
        response = self.submit({"status_101": "normal", "status_102": "normal", "status_103": "normal",
                                "status_104": "normal"})
        with self.frozen():
            receipt = self.client.get(response.headers["Location"]).get_data(as_text=True)
        self.assertIn("继续扫下一台", receipt)
        biz_date, shift_key = shift_of(MOMENT)
        config = json.loads(re.search(r'id="receipt-config">(.*?)</script>', receipt).group(1))
        self.assertEqual(config, {"shift": f"{biz_date}.{shift_key}", "code": "T-01"})
        self.assertIn("first_submit_done", receipt)                 # 提交成功后不再弹 3 步引导卡
        self.assertIn("BarcodeDetector", receipt)

    def test_guides_on_fill_page_and_wechat_only_on_status_page(self):
        page = self.page()
        self.assertIn("/MicroMessenger/i", page)
        self.assertIn("在浏览器打开", page)
        self.assertIn("浏览器里拍照和填写更稳定", page)
        self.assertIn("复制链接", page)                              # 只作备用说明
        self.assertIn("WECHAT_TIP_REPEAT_DAYS", page)                # 关掉后本机记住，间隔长了再提示
        self.assertIn('id="first-guide"', page)
        self.assertIn("第一次用？3 步填完点检", page)
        sealed = self.page(TOKEN_SEALED)
        self.assertIn('id="wechat-guide"', sealed)
        self.assertNotIn('id="first-guide"', sealed)


class MainUsabilityTests(gov.GovernanceTestBase):
    """主系统侧：配置包字段、多张故障照、临时试车、一屏待办、免检到期提醒、ERP 行内补录与筛选。"""

    def items(self):
        return base.MainFlowTests.items

    def deliver_payload(self, code, day, shift_key, received_at, version=1, faults=None, **extra):
        """伪造一个采集端提交包并导入。faults：{点检项序号: 照片张数}，这些项报异常并带对应张数的故障照。"""
        faults = faults or {}
        photo = {"data_b64": base64.b64encode(cbase.jpeg()).decode(), "ext": "jpg"}
        results = []
        for row in self.items():
            count = faults.get(row["seq"], 0)
            results.append({"item_id": row["id"], "item_name": row["name"],
                            "status": "abnormal" if row["seq"] in faults else "normal", "value": "", "note": "",
                            "fault_photo": photo if count else None, "fault_photos_extra": [photo] * max(count - 1, 0)})
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": version,
                   "signer": "测试", "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
                   "results": results, "form_opened_at": received_at.isoformat(),
                   "plate_photo": {"data_b64": base64.b64encode(cbase.jpeg()).decode(), "ext": "jpg"}, **extra}
        _, filename, data = build_package(KIND_SUBMISSION, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        self.run_tasks()

    def recent_shift(self):
        """最近一个已开始的班次（早于此刻 1 小时以上，确保不是未来班次）。"""
        return shift_of(factory_now() - timedelta(hours=1))

    # ---- 第 1、2、8 条：配置包字段

    def test_config_carries_open_item_id_status_until_and_safety_flag(self):
        device = self.new_device("U12-CFG")
        first = self.items()[0]
        self.execute("UPDATE template_items SET safety_critical=1 WHERE id=?", (first["id"],))
        self.execute("INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, state) VALUES (?,?,?,?,'open')",
                     (device["id"], first["id"], first["name"], (factory_now() - timedelta(hours=5)).isoformat()))
        connection = database.connect()
        try:
            today = factory_now().date()
            set_device_status(connection, device["id"], "停运", today, "测试", "维修", today + timedelta(days=2))
            connection.commit()
            config = build_collector_config(connection)      # 白名单自检在里面，多一个字段都会抛错
        finally:
            connection.close()
            self.execute("UPDATE template_items SET safety_critical=0 WHERE id=?", (first["id"],))
        entry = next(d for d in config["devices"] if d["code"] == "U12-CFG")
        self.assertEqual(entry["status"], "停运")
        self.assertEqual(entry["status_until"], str(factory_now().date() + timedelta(days=2)))
        self.assertEqual(entry["open_abnormal_items"][0]["item_id"], first["id"])
        template_items = next(t for t in config["templates"] if t["id"] == self.template_id)["items"]
        self.assertTrue(next(i for i in template_items if i["id"] == first["id"])["safety_critical"])

    def test_template_safety_flag_normalized_and_in_change_summary(self):
        item = normalize_item({"name": "急停按钮", "fill_kind": "check", "safety_critical": "1"})
        self.assertTrue(item["safety_critical"])
        before = [{"id": 1, "name": "急停按钮", "fill_kind": "check", "standard": "按下即停"}]
        after = [{"id": 1, "name": "急停按钮", "fill_kind": "check", "standard": "按下即停", "safety_critical": True}]
        self.assertIn("关键安全项", change_summary(before, after))

    # ---- 第 6 条：多张故障照

    def test_multiple_fault_photos_stored_viewable_and_inherited(self):
        self.new_device("U12-PH")
        day, shift_key = self.recent_shift()
        received = factory_now() - timedelta(minutes=30)
        self.deliver_payload("U12-PH", day, shift_key, received, faults={1: 3})
        item = self.query("SELECT i.* FROM submission_items i JOIN submissions s ON s.id=i.submission_id "
                          "JOIN devices d ON d.id=s.device_id WHERE d.code='U12-PH' AND i.status='abnormal'")[0]
        names = database.item_fault_files(item)
        self.assertEqual(len(names), 3)
        self.assertEqual(len(self.query(f"SELECT * FROM photo_files WHERE name IN ({','.join('?' * 3)})", names)), 3)
        admin = self.client_as("admin", "admin123")
        self.assertEqual(admin.get(f"/photos/{names[2]}").status_code, 200)    # 第 3 张同样按记录范围可查看
        detail = admin.get(f"/submissions/{item['submission_id']}").get_data(as_text=True)
        self.assertIn("第 3 张", detail)
        # 第 3 张同样受轮换保护：关联异常事件未关闭时原图不清理（工单 #4 第 7 条口径覆盖到多图）
        connection = database.connect()
        try:
            third = connection.execute("SELECT * FROM photo_files WHERE name=?", (names[2],)).fetchone()
            self.assertEqual(photo_store.photo_hold(connection, third), ("关联异常事件未关闭", None))
        finally:
            connection.close()
        # 第 2 版没重拍故障照：整组沿用
        self.deliver_payload("U12-PH", day, shift_key, received + timedelta(minutes=5), version=2, faults={1: 0})
        current = self.query("SELECT i.* FROM submission_items i JOIN submissions s ON s.id=i.submission_id "
                             "JOIN devices d ON d.id=s.device_id WHERE d.code='U12-PH' AND s.version=2 "
                             "AND i.item_id=?", (item["item_id"],))[0]
        self.assertEqual((database.item_fault_files(current), current["fault_inherited"]), (names, 1))

    def test_supplement_with_multiple_fault_photos(self):
        self.new_device("U12-SP")
        day, shift_key = self.recent_shift()
        received = factory_now() - timedelta(minutes=10)
        first = self.items()[0]
        photo = {"data_b64": base64.b64encode(cbase.jpeg()).decode(), "ext": "jpg"}
        payload = {"device_code": "U12-SP", "biz_date": str(day), "shift_key": shift_key, "signer": "测试",
                   "received_at": received.isoformat(), "form_opened_at": received.isoformat(), "discovered_at": "",
                   "plate_photo": None, "results": [{"item_id": first["id"], "item_name": first["name"], "note": "漏油",
                                                     "fault_photo": photo, "fault_photos_extra": [photo]}]}
        # 补充上报只作 batch 包里的一条记录（common/ferry_package.py）
        batch = {"records": [{"record_kind": KIND_SUPPLEMENT, "submission_uuid": new_submission_uuid(), "content": payload}]}
        _, filename, data = build_package(KIND_BATCH, batch, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        self.run_tasks()
        item = self.query("SELECT i.* FROM submission_items i JOIN submissions s ON s.id=i.submission_id "
                          "JOIN devices d ON d.id=s.device_id WHERE d.code='U12-SP'")[0]
        self.assertEqual(len(database.item_fault_files(item)), 2)

    def test_too_many_fault_photos_rejected(self):
        self.new_device("U12-MAX")
        day, shift_key = self.recent_shift()
        self.deliver_payload("U12-MAX", day, shift_key, factory_now() - timedelta(minutes=8), faults={1: 4})
        self.assertEqual(self.query("SELECT COUNT(*) FROM submissions s JOIN devices d ON d.id=s.device_id "
                                    "WHERE d.code='U12-MAX'")[0][0], 0)       # 超过 3 张的包按格式不对拒收

    # ---- 第 8 条：临时试车点检

    def test_trial_run_marked_yellow_and_notified_once(self):
        device = self.new_device("U12-TR")
        day, shift_key = self.recent_shift()
        received = factory_now() - timedelta(minutes=20)
        self.deliver_payload("U12-TR", day, shift_key, received, trial_run=True)
        self.deliver_payload("U12-TR", day, shift_key, received + timedelta(minutes=3), version=2, trial_run=True)
        rows = self.query("SELECT * FROM submissions WHERE device_id=? ORDER BY version", (device["id"],))
        self.assertEqual([row["trial_run"] for row in rows], [1, 1])
        notices = self.query("SELECT * FROM notifications WHERE kind='临时试车点检' AND device_id=?", (device["id"],))
        self.assertEqual(len(notices), 1)
        self.assertEqual(notices[0]["division"], gov.DIVISION)
        detail = self.client_as("staff_jj", "staff123").get(f"/submissions/{rows[0]['id']}").get_data(as_text=True)
        self.assertIn("临时试车点检", detail)

    # ---- 第 9、10 条：一屏待办与免检到期提醒

    def test_dashboard_shows_five_todo_cards(self):
        page = self.client_as("staff_jj", "staff123").get("/").get_data(as_text=True)
        for title in ("待复核标红", "本班未按时 / 上班次漏检", "进行中未关闭异常", "摆渡 / 队列", "即将到期的免检"):
            self.assertIn(title, page)
        self.assertIn('href="/flags"', page)
        self.assertIn('href="/abnormal?state=open"', page)

    def test_flag_counts_highlight_high_risk(self):
        device = self.new_device("U12-FL")
        now = factory_now().isoformat()
        self.execute("INSERT INTO flags(device_id, kind, detail, created_at, risk) VALUES (?,?,?,?,?)",
                     (device["id"], "铭牌编号与本设备不符", "虚构", now, "high"))
        self.execute("INSERT INTO flags(device_id, kind, detail, created_at, risk) VALUES (?,?,?,?,?)",
                     (device["id"], "铭牌编号读不清", "虚构", now, "low"))
        connection = database.connect()
        try:
            scope = (" AND f.device_id=?", (device["id"],))
            self.assertEqual(workbench.flag_counts(connection, scope[0], scope[1], False), (2, 1))
            connection.execute("UPDATE flags SET staff_reviewed_at=? WHERE device_id=? AND risk='high'", (now, device["id"]))
            self.assertEqual(workbench.flag_counts(connection, scope[0], scope[1], True), (1, 0))  # 待部门终核的不算设备员的
        finally:
            connection.close()

    def test_open_events_sorted_by_duration(self):
        short = self.new_device("U12-EV1")
        long = self.new_device("U12-EV2")
        first = self.items()[0]
        for device, hours in ((short, 3), (long, 30)):
            self.execute("INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, state) "
                         "VALUES (?,?,?,?,'open')", (device["id"], first["id"], first["name"],
                                                     (factory_now() - timedelta(hours=hours)).isoformat()))
        connection = database.connect()
        try:
            rows = workbench.open_events_by_duration(connection, [short["id"], long["id"]])
        finally:
            connection.close()
        self.assertEqual([row["code"] for row in rows], ["U12-EV2", "U12-EV1"])

    def test_exemption_expiry_reminder_confirm_and_extend(self):
        device = self.new_device("U12-EX")
        later = self.new_device("U12-EX2")
        today = factory_now().date()
        connection = database.connect()
        try:
            set_device_status(connection, device["id"], "停运", today, "测试", "维修", today)
            set_device_status(connection, later["id"], "停运", today, "测试", "维修", today + timedelta(days=1))
            connection.commit()
            morning = datetime.combine(today, datetime.min.time(), FACTORY_TIMEZONE) + timedelta(hours=10)
            expiring = workbench.expiring_exemptions(connection, [device["id"], later["id"]], morning)
        finally:
            connection.close()
        self.assertEqual([x["period"]["code"] for x in expiring], ["U12-EX"])        # 明天到期的还不在 24 小时内
        self.assertEqual(expiring[0]["hours_left"], 14)
        self.assertEqual(expiring[0]["ends_at"], datetime.combine(today + timedelta(days=1), datetime.min.time(),
                                                                  FACTORY_TIMEZONE))
        period_id = expiring[0]["period"]["id"]
        staff = self.client_as("staff_jj", "staff123")
        page = staff.get("/").get_data(as_text=True)
        self.assertIn("U12-EX", page.split('id="expiring-exemptions"')[1])
        # 一键延期 3 天：止期改、留痕、配置包跟着改
        response = self.post(staff, f"/devices/{device['id']}/status-periods/{period_id}/extend", {"days": "3"})
        self.assertEqual(response.status_code, 302)
        period = self.query("SELECT * FROM device_status_periods WHERE id=?", (period_id,))[0]
        self.assertEqual((period["last_day"], period["planned_last_day"]), (str(today + timedelta(days=3)),) * 2)
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='免检一键延期' AND detail LIKE ?",
                                   (f"设备 {device['id']}：%",)))
        self.assertEqual(self.post(staff, f"/devices/{device['id']}/status-periods/{period_id}/extend",
                                   {"days": "30"}).status_code, 302)          # 不在可选天数里：不改
        self.assertEqual(self.query("SELECT last_day FROM device_status_periods WHERE id=?", (period_id,))[0][0],
                         str(today + timedelta(days=3)))
        # 确认按期恢复：记下确认人，之后不再提醒
        self.post(staff, f"/devices/{later['id']}/status-periods/"
                         f"{self.query('SELECT id FROM device_status_periods WHERE device_id=? AND last_day IS NOT NULL AND last_day>=first_day ORDER BY id DESC', (later['id'],))[0][0]}/confirm-end")
        confirmed = self.query("SELECT * FROM device_status_periods WHERE device_id=? AND end_confirmed_at IS NOT NULL",
                               (later["id"],))
        self.assertEqual(confirmed[0]["end_confirmed_by"], "staff_jj")
        connection = database.connect()
        try:
            evening = datetime.combine(today + timedelta(days=1), datetime.min.time(), FACTORY_TIMEZONE) + timedelta(hours=8)
            self.assertEqual(workbench.expiring_exemptions(connection, [later["id"]], evening), [])
        finally:
            connection.close()
        # 别的事业部的设备员动不了
        other = self.new_device("U12-EX3", division=gov.OTHER_DIVISION)
        connection = database.connect()
        try:
            set_device_status(connection, other["id"], "停运", today, "测试", "维修", today)
            connection.commit()
        finally:
            connection.close()
        other_period = self.query("SELECT id FROM device_status_periods WHERE device_id=?", (other["id"],))[0][0]
        self.assertEqual(self.post(staff, f"/devices/{other['id']}/status-periods/{other_period}/extend",
                                   {"days": "1"}).status_code, 404)

    def test_long_term_exemption_without_end_date_never_reminds(self):
        device = self.new_device("U12-LT")
        connection = database.connect()
        try:
            set_device_status(connection, device["id"], "封存", factory_now().date(), "测试", "长期封存")
            connection.commit()
            self.assertEqual(workbench.expiring_exemptions(connection, [device["id"]], factory_now()), [])
        finally:
            connection.close()

    # ---- 第 11 条：ERP 单号行内补录与筛选

    def test_inline_erp_entry_filters_and_filtered_export(self):
        first = self.items()[0]
        filled = self.new_device("U12-ERP1")
        empty = self.new_device("U12-ERP2")
        ids = {}
        for device, hours in ((filled, 80), (empty, 2)):
            ids[device["code"]] = self.execute(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, state, division) "
                "VALUES (?,?,?,?,'open',?)", (device["id"], first["id"], first["name"],
                                              (factory_now() - timedelta(hours=hours)).isoformat(), gov.DIVISION)).lastrowid
        staff = self.client_as("staff_jj", "staff123")
        response = staff.post(f"/abnormal/{ids['U12-ERP1']}/erp", data={"erp_no": "WX-DEMO-0012", "csrf_token": "test-csrf"},
                              headers={"X-Requested-With": "fetch"})
        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.get_json()["erp_no"], "WX-DEMO-0012")
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='补录ERP单号' AND detail LIKE ?",
                                   ("U12-ERP1%（空） → WX-DEMO-0012",)))
        page_empty = staff.get("/abnormal?erp=empty").get_data(as_text=True)
        page_filled = staff.get("/abnormal?erp=filled").get_data(as_text=True)
        self.assertIn("U12-ERP2", page_empty)
        self.assertNotIn("U12-ERP1", page_empty)
        self.assertIn("U12-ERP1", page_filled)
        self.assertNotIn("U12-ERP2", page_filled)
        page_long = staff.get("/abnormal?min_days=3").get_data(as_text=True)
        self.assertIn("U12-ERP1", page_long)
        self.assertNotIn("U12-ERP2", page_long)
        # 没有脚本时整页提交：回到原筛选条件下的清单
        back = self.post(staff, f"/abnormal/{ids['U12-ERP2']}/erp", {"erp_no": "WX-DEMO-0013", "back": "/abnormal?erp=empty"})
        self.assertEqual(back.headers["Location"], "/abnormal?erp=empty")
        # 导出沿用筛选，审计范围写明筛选条件
        export = staff.get("/abnormal/export?erp=filled&min_days=3")
        self.assertEqual(export.status_code, 200)
        sheet = load_workbook(io.BytesIO(export.data)).active
        codes = {str(cell.value) for row in sheet.iter_rows() for cell in row if cell.value}
        self.assertTrue(any("U12-ERP1" in value for value in codes))
        self.assertFalse(any("U12-ERP2" in value for value in codes))
        audit = self.query("SELECT scope FROM export_audit WHERE kind='异常清单导出' ORDER BY id DESC LIMIT 1")[0]
        self.assertIn("已填 ERP 单号", audit["scope"])
        self.assertIn("持续超过 3 天", audit["scope"])


if __name__ == "__main__":
    unittest.main()
