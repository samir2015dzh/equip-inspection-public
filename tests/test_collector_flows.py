# -*- coding: utf-8 -*-
"""采集端流程测试：配置包接收（含拒收旧包）、非图片照片当场提示、正常↔异常互改必须填原因；
工单 #2 的收妥确认与打包队列（照片落盘才给收据、重发不重复、存不住明确报失败、
打包失败不丢照片可重试、免检申报走队列、队列页需运维口令）；
工单 #4：操作者自选班次（可选范围、默认、下一班二次确认、跨零点归属）、服务端记录打开时刻、
班后迟交护栏内算原班次、超护栏内容保留按当前班次再交、重复提交提醒后按修改处理、改单沿用铭牌照、
「误填」标记进包、退回入口已取消；
工单 #6：已作废标签扫码明确提示「该标签已作废，请使用新标签」（410，不跳到别的设备，提交时 JSON 模式 final 不再重试）、
停用设备的标签提示已停用、提交与申报包带扫码令牌供主系统拦截。
工单 #8：记录按条数与体积切分成包、带大照片的记录单独成包、心跳带积压条数直到封包、
「本机记录」只显示当前班次与配置包下发的设备当前状态。
工单 #9：按令牌每小时条数 / 照片数限额（超限原地提示几点后可再交并留痕）、单张照片超限留痕、
分级滑块（同 IP 同设备 10 分钟第 3 次提交、反复打开；纯 IP 遍历 600 台或乱扫 30 个码才触发，300 人共用出口不触发）、
滑块出题与核对（落点、轨迹、通过凭证）、修改凭证（只有原终端能改、弱网重发补发凭证、旧记录不受影响）、
非原终端改走追加异常补充上报（进包、记录种类 supplement）、草稿配置、网页内直拍默认关闭。
工单 #10（CollectorTemplateRuleTests）：提交包带填表页所用的模板编号与版本号；数值超限按开闭区间判（开区间边界值判异常）
并在页面上给实时飘红/确认提示；文字项文字只作备注、不从文字判异常；必填的数值/文字项不填当场提示、不进包。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import base64
import io
import json
import os
import re
import shutil
import unittest
import uuid
from datetime import datetime, timedelta
from unittest import mock

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))
TEST_DIR = os.path.join(REPO_ROOT, ".test-run", "collector-" + uuid.uuid4().hex[:8])
os.environ.update({
    "COLLECTOR_DATA": os.path.join(TEST_DIR, "data"), "FERRY_OUTBOX": os.path.join(TEST_DIR, "outbox"),
    "CONFIG_INBOX": os.path.join(TEST_DIR, "config-inbox"), "FERRY_PASSPHRASE": "test-passphrase",
    "COLLECTOR_OPS_KEY": "test-ops-key",
})

from PIL import Image  # noqa: E402

from collector import local_store  # noqa: E402
from collector import worker as collector_worker  # noqa: E402
from collector.app import create_app  # noqa: E402
from common.business_calendar import FACTORY_TIMEZONE, factory_now, shift_of  # noqa: E402
from common.ferry_package import (KIND_BATCH, KIND_CONFIG, KIND_HEARTBEAT, build_package, list_ready_packages, open_package,  # noqa: E402
                                  write_package_atomically)
from common.task_queue import STATE_DONE, STATE_PENDING  # noqa: E402

TOKEN = "token-for-tests-0001"


def jpeg():
    buffer = io.BytesIO()
    Image.new("RGB", (32, 32), (10, 200, 30)).save(buffer, "JPEG")
    return buffer.getvalue()


def config(generated_at):
    return {
        "generated_at": generated_at.isoformat(),
        "templates": [{"id": 1, "name": "测试模板", "items": [
            {"id": 101, "seq": 1, "part": "液压", "name": "油压", "standard": "0.4–0.6", "method": "读表",
             "fill_kind": "numeric", "range_low": 0.4, "range_high": 0.6, "range_unit": "MPa"},
            {"id": 102, "seq": 2, "part": "主轴", "name": "异响", "standard": "无异响", "method": "听",
             "fill_kind": "check", "range_low": None, "range_high": None, "range_unit": ""}]}],
        "devices": [{"code": "T-01", "name": "测试机", "division": "测试事业部", "team": "", "template_id": 1,
                     "qr_token": TOKEN, "shift_plan_names": "早班、中班、晚班"}],
    }


def clear_local_submissions():
    """每个用例从「本机还没有提交」开始（同设备同班次再提交会触发「本班已提交过」提醒）。

    工单 #9：同时清掉补充上报与防滥用计数——各用例都从 127.0.0.1 用同一个令牌反复提交，不清会互相累计、触发滑块。
    """
    connection = local_store.connect()
    for table in ("submissions", "supplements", "guard_hits", "guard_events", "slider_challenges", "slider_passes"):
        connection.execute(f"DELETE FROM {table}")
    connection.commit()
    connection.close()


def at(text):
    """厂内时区的一个固定时刻（用来把采集端的「现在」钉住）。"""
    return datetime.fromisoformat(text).replace(tzinfo=FACTORY_TIMEZONE)


def deliver(payload):
    _, filename, data = build_package(KIND_CONFIG, payload, "test-passphrase")
    write_package_atomically(os.environ["CONFIG_INBOX"], filename, data)
    return local_store.import_config_inbox()


class CollectorFlowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.app = create_app()
        cls.client = cls.app.test_client()

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(TEST_DIR, ignore_errors=True)

    def setUp(self):
        self.now = factory_now()
        deliver(config(self.now))
        clear_local_submissions()
        collector_worker.run_until_idle()
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))

    def outbox_payloads(self):
        """outbox 里所有记录的内容（工单 #8 起几条记录合封一个 batch 包；心跳包不含记录，跳过）。"""
        collector_worker.run_until_idle()  # 打包由后台进程做：先把队列里的任务处理完
        payloads = []
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            with open(os.path.join(os.environ["FERRY_OUTBOX"], name), "rb") as handle:
                header, payload = open_package(name, handle.read(), "test-passphrase")
            if header["kind"] == KIND_BATCH:
                payloads.extend(record["content"] for record in payload["records"])
        return payloads

    def current_form(self, **extra):
        biz_date, shift_key = shift_of(factory_now())
        return {"biz_date": str(biz_date), "shift_key": shift_key, "signer": "李四",
                "status_101": "normal", "status_102": "normal", "value_101": "0.5", **extra}

    def frozen_at(self, moment):
        """把采集端的「现在」钉在 moment（服务器时间是权威，手机时间不参与）。"""
        return mock.patch("collector.app.factory_now", return_value=moment)

    def open_form(self, moment, query=""):
        with self.frozen_at(moment):
            page = self.client.get(f"/f/{TOKEN}{query}").get_data(as_text=True)
        fields = dict(re.findall(r'name="(biz_date|shift_key|open_id)" value="([^"]*)"', page))
        return page, fields

    def submit_at(self, moment, fields, **extra):
        data = {**fields, "signer": "钱七", "status_101": "normal", "status_102": "normal", "value_101": "0.5", **extra}
        with self.frozen_at(moment):
            return self.client.post(f"/f/{TOKEN}/submit", data=data, content_type="multipart/form-data",
                                    follow_redirects=True).get_data(as_text=True)

    def test_device_id_is_carried_back_and_local_records_follow_the_archive(self):
        """工单 #11 第 5 条：配置包带 device_id，提交回带给主系统；同编号换成另一份档案（报废后复用编号）后，
        本机记录按 device_id 归属，新档案看不到旧档案本班的提交（不串账）。"""
        payload = config(factory_now())
        payload["devices"][0]["device_id"] = 4242
        deliver(payload)
        _, fields = self.open_form(at("2026-12-21T10:00:00"))
        self.submit_at(at("2026-12-21T10:05:00"), fields, plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        self.assertEqual([content.get("device_id") for content in self.outbox_payloads()], [4242])
        page, _ = self.open_form(at("2026-12-21T10:10:00"))
        self.assertIn("本班已由 钱七", page)                 # 同一份档案：本班已提交过
        payload = config(factory_now())
        payload["devices"][0]["device_id"] = 4343            # 编号 T-01 复用给了另一份档案
        deliver(payload)
        page, _ = self.open_form(at("2026-12-21T10:15:00"))
        self.assertNotIn("本班已由 钱七", page)

    def test_older_config_is_ignored(self):
        applied = deliver(config(self.now - timedelta(hours=1)))
        self.assertEqual(applied, 0)
        self.assertEqual(self.client.get(f"/f/{TOKEN}").status_code, 200)

    def test_unknown_token_404(self):
        self.assertEqual(self.client.get("/f/not-a-token").status_code, 404)

    def test_return_entry_removed(self):
        """工单 #4 第 2 条：退回机制取消——配置包不再带待重提清单，填表页没有「去重提」，?return= 参数无效。"""
        page = self.client.get(f"/f/{TOKEN}?return=7").get_data(as_text=True)
        self.assertNotIn("去重提", page)
        self.assertNotIn("重提被退回", page)

    def test_shift_choices_and_default_inside_shift(self):
        """早班 10:00：只能选当前班（上一班晚班的迟交护栏 10:30 前仍可选），默认当前班，不弹确认框。"""
        page, fields = self.open_form(at("2026-12-21T10:00:00"))
        self.assertEqual((fields["biz_date"], fields["shift_key"]), ("2026-12-21", "early"))
        self.assertIn("正在填写：12 月 21 日 早班（08:30–16:30）", page)
        self.assertIn("上一班", page)          # 晚班 08:30 下班，10:30 前仍在迟交护栏内
        self.assertNotIn("下一班", page)
        self.assertNotIn("确认给下一班填写", page)
        page, _ = self.open_form(at("2026-12-21T12:00:00"))
        self.assertNotIn("上一班", page)       # 护栏过了，上一班不再出现

    def test_default_next_shift_needs_confirmation_and_manual_choice_does_not(self):
        """中班 15:45（下一班 16:30 上班前 1 小时内）：默认切到下一班，先弹二次确认；手动选不弹。"""
        page, fields = self.open_form(at("2026-12-21T15:45:00"))
        self.assertIn("确认给下一班填写", page)
        self.assertIn("是，给下一班填", page)
        self.assertIn("不是，我填当前班", page)
        self.assertNotIn('id="fill-form"', page)    # 选完才进表单
        page, fields = self.open_form(at("2026-12-21T15:45:00"), "?shift=2026-12-21.mid")
        self.assertNotIn("确认给下一班填写", page)
        self.assertEqual(fields["shift_key"], "mid")
        self.assertIn("提前填写", page)
        page, fields = self.open_form(at("2026-12-21T15:45:00"), "?shift=2026-12-21.night")   # 范围外
        self.assertIn("不在可选范围", page)
        self.assertEqual(fields["shift_key"], "early")

    def test_belonging_follows_chosen_shift_start_across_midnight(self):
        """20 日 23:15 选下一班晚班：归属 21 日晚班（计划起始 21 日 00:00），进下一点检月（Q7 补充⑥）。"""
        page, _ = self.open_form(at("2026-12-20T23:15:00"))
        self.assertIn("12 月 21 日 晚班（00:00–08:30）", page)          # 确认框里显式展示完整归属
        page, fields = self.open_form(at("2026-12-20T23:15:00"), "?shift=2026-12-21.night")
        self.assertEqual((fields["biz_date"], fields["shift_key"]), ("2026-12-21", "night"))
        self.submit_at(at("2026-12-20T23:20:00"), fields, plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        payload = [p for p in self.outbox_payloads() if p.get("signer") == "钱七"][-1]
        self.assertEqual((payload["biz_date"], payload["shift_key"]), ("2026-12-21", "night"))

    def test_after_shift_submission_within_guard_keeps_original_shift(self):
        """早班 15:00 打开表单，17:30（下班后 1 小时）提交：仍算早班，记逾期补填；打开时刻由服务端记录随包带回。"""
        _, fields = self.open_form(at("2026-12-21T15:00:00"))
        page = self.submit_at(at("2026-12-21T17:30:00"), fields, plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        self.assertIn("提交成功", page)
        self.assertIn("逾期补填（班后迟交）", page)
        payload = [p for p in self.outbox_payloads() if p.get("signer") == "钱七"][-1]
        self.assertEqual((payload["biz_date"], payload["shift_key"]), ("2026-12-21", "early"))
        self.assertEqual(payload["form_opened_at"][:19], "2026-12-21T15:00:00")

    def test_beyond_guard_keeps_input_and_switches_to_current_shift(self):
        """早班 15:00 打开，18:40 才提交（过了 18:30 迟交护栏）：不提交，内容保留，改按当前中班确认再交。"""
        _, fields = self.open_form(at("2026-12-21T15:00:00"))
        page = self.submit_at(at("2026-12-21T18:40:00"), fields, note_102="有轻微异响",
                              plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        self.assertIn("迟交护栏", page)
        self.assertIn("没有提交", page)
        self.assertIn("钱七", page)
        self.assertIn("有轻微异响", page)
        self.assertIn("正在填写：12 月 21 日 中班", page)

    def test_tampered_shift_outside_open_choices_is_refused(self):
        """提交的班次不在打开时可选的范围里（如改了隐藏字段想补前天的）：不收，内容保留。"""
        _, fields = self.open_form(at("2026-12-21T10:00:00"))
        fields["biz_date"] = "2026-12-19"
        page = self.submit_at(at("2026-12-21T10:05:00"), fields, plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        self.assertIn("不在可选范围", page)
        self.assertIn("钱七", page)

    def test_repeat_submission_warns_then_counts_as_modification(self):
        """同设备同班次：首次建记录；再提交先提醒「本班已由谁于何时提交过」，勾选确认后按修改处理（第 2 版）。"""
        _, fields = self.open_form(at("2026-12-21T09:00:00"))
        self.submit_at(at("2026-12-21T09:05:00"), fields, plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        page, fields = self.open_form(at("2026-12-21T09:40:00"))
        self.assertIn("本班已由 钱七 于 09:05 提交过", page)
        self.assertIn("沿用本班首次提交的铭牌照", page)          # 改单不要求重拍（第 9 条）
        self.assertNotIn('name="plate_camera"', page)
        page = self.submit_at(at("2026-12-21T09:45:00"), fields, signer="孙八")
        self.assertIn("本班已由 钱七 于 09:05 提交过", page)
        self.assertIn("确认按修改处理", page)
        page = self.submit_at(at("2026-12-21T09:46:00"), fields, signer="孙八", confirm_modify="1")
        self.assertIn("第 2 版", page)
        versions = [p["version"] for p in self.outbox_payloads() if p.get("biz_date") == "2026-12-21"]
        self.assertEqual(sorted(versions), [1, 2])

    def test_misfiled_mark_travels_with_flip_back_to_normal(self):
        _, fields = self.open_form(at("2026-12-21T09:00:00"))
        self.submit_at(at("2026-12-21T09:05:00"), fields, status_102="abnormal", note_102="异响",
                       plate_camera=(io.BytesIO(jpeg()), "p.jpg"))
        page, fields = self.open_form(at("2026-12-21T09:30:00"))
        self.assertIn("改回正常是因为上一版误填", page)
        self.submit_at(at("2026-12-21T09:31:00"), fields, confirm_modify="1", edit_reason="看错了", misfiled_102="1")
        payload = [p for p in self.outbox_payloads() if p.get("version") == 2][-1]
        result = next(r for r in payload["results"] if r["item_id"] == 102)
        self.assertEqual((result["status"], result["misfiled"]), ("normal", True))

    def test_non_image_plate_rejected_in_place(self):
        form = self.current_form(plate_file=(io.BytesIO(b"not an image"), "plate.jpg"))
        page = self.client.post(f"/f/{TOKEN}/submit", data=form, content_type="multipart/form-data", follow_redirects=True).get_data(as_text=True)
        self.assertIn("不是能识别的图片", page)
        self.assertIn("李四", page)

    def test_flip_requires_reason_and_numeric_auto_abnormal(self):
        form = self.current_form(value_101="0.9", plate_camera=(io.BytesIO(jpeg()), "plate.jpg"))
        page = self.client.post(f"/f/{TOKEN}/submit", data=form, content_type="multipart/form-data", follow_redirects=True).get_data(as_text=True)
        self.assertIn("自动判为异常", page)
        page = self.client.post(f"/f/{TOKEN}/submit", data=self.current_form(confirm_modify="1"),
                                follow_redirects=True).get_data(as_text=True)
        self.assertIn("「油压」由正常/异常互改，请填写修改原因", page)
        page = self.client.post(f"/f/{TOKEN}/submit", data=self.current_form(edit_reason="复测正常", confirm_modify="1"),
                                follow_redirects=True).get_data(as_text=True)
        self.assertIn("第 2 版", page)


class SubmitReceiptAndQueueTests(unittest.TestCase):
    """工单 #2 范围 1、2：采集端只收妥、入队；打包交后台进程。"""

    ASYNC = {"X-Submit-Mode": "async"}

    @classmethod
    def setUpClass(cls):
        cls.app = create_app()
        cls.client = cls.app.test_client()

    def setUp(self):
        deliver(config(factory_now()))
        clear_local_submissions()
        collector_worker.run_until_idle()           # 清掉别的用例留下的任务
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))

    def form(self, photo=None, **extra):
        biz_date, shift_key = shift_of(factory_now())
        data = {"biz_date": str(biz_date), "shift_key": shift_key, "signer": "周八", "status_101": "normal",
                "status_102": "normal", "value_101": "0.5", "edit_reason": "测试", "submit_id": uuid.uuid4().hex, **extra}
        if photo is not None:
            data["plate_camera"] = (io.BytesIO(photo), "plate.jpg")
        return data

    def post(self, data):
        return self.client.post(f"/f/{TOKEN}/submit", data=data, headers=self.ASYNC, content_type="multipart/form-data")

    def submissions_with(self, submit_id):
        connection = local_store.connect()
        try:
            return connection.execute("SELECT * FROM submissions WHERE client_submit_id=?", (submit_id,)).fetchall()
        finally:
            connection.close()

    def task_rows(self):
        connection = local_store.connect()
        try:
            return connection.execute("SELECT * FROM task_queue ORDER BY id DESC").fetchall()
        finally:
            connection.close()

    def test_receipt_only_after_photo_on_disk_and_packaging_is_async(self):
        photo = jpeg()
        data = self.form(photo)
        answer = self.post(data).get_json()
        self.assertTrue(answer["ok"])
        submission_uuid = answer["receipt_url"].rsplit("/", 1)[1]
        spooled = os.path.join(local_store.spool_path(submission_uuid), "plate.jpg")
        with open(spooled, "rb") as handle:
            self.assertEqual(handle.read(), photo)      # 照片已原样落盘，才给了收据
        self.assertEqual(list_ready_packages(os.environ["FERRY_OUTBOX"]), [])   # 请求里没有打包
        receipt = self.client.get(answer["receipt_url"]).get_data(as_text=True)
        self.assertIn("提交成功", receipt)
        self.assertIn("正在排队加密打包", receipt)
        collector_worker.run_until_idle()
        payload = [p for p in self.outbox_payloads() if p["signer"] == "周八"][-1]
        self.assertEqual(base64.b64decode(payload["plate_photo"]["data_b64"]), photo)   # 原图不压缩
        self.assertFalse(os.path.exists(local_store.spool_path(submission_uuid)))                # 打包后暂存即删
        self.assertIn("已加密打包", self.client.get(answer["receipt_url"]).get_data(as_text=True))

    def outbox_packages(self):
        packages = []
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            with open(os.path.join(os.environ["FERRY_OUTBOX"], name), "rb") as handle:
                packages.append(open_package(name, handle.read(), "test-passphrase"))
        return packages

    def outbox_payloads(self):
        """outbox 里所有记录的内容（工单 #8 起几条记录合封一个 batch 包；心跳包不含记录，跳过）。"""
        return [record["content"] for header, payload in self.outbox_packages() if header["kind"] == KIND_BATCH
                for record in payload["records"]]

    def test_resend_same_submission_does_not_duplicate(self):
        data = self.form(jpeg())
        first = self.post(data).get_json()
        data["plate_camera"] = (io.BytesIO(jpeg()), "plate.jpg")   # 页面重试：原样再发一次
        second = self.post(data).get_json()
        self.assertEqual(first["receipt_url"], second["receipt_url"])
        self.assertEqual(len(self.submissions_with(data["submit_id"])), 1)

    def test_form_problem_answers_in_place_and_stores_nothing(self):
        data = self.form(jpeg(), signer="")
        answer = self.post(data).get_json()
        self.assertFalse(answer["ok"])
        self.assertIn("签上你的姓名", answer["problem"])
        self.assertNotIn("retry", answer)
        self.assertEqual(self.submissions_with(data["submit_id"]), [])

    def test_storage_failure_is_reported_as_not_submitted(self):
        data = self.form(jpeg())
        with mock.patch.object(local_store, "write_spool", side_effect=OSError("磁盘已满")):
            response = self.post(data)
        self.assertEqual(response.status_code, 503)
        answer = response.get_json()
        self.assertTrue(answer["retry"])
        self.assertIn("没有提交成功", answer["problem"])
        self.assertEqual(self.submissions_with(data["submit_id"]), [])
        self.assertTrue(self.post(self.form(jpeg(), submit_id=data["submit_id"])).get_json()["ok"])  # 原地重试成功

    def test_packaging_failure_keeps_photo_and_retries(self):
        answer = self.post(self.form(jpeg())).get_json()
        submission_uuid = answer["receipt_url"].rsplit("/", 1)[1]
        with mock.patch.object(collector_worker, "write_package_atomically", side_effect=OSError("摆渡目录不可写")):
            collector_worker.run_until_idle()
        task = self.task_rows()[0]
        self.assertEqual(task["state"], STATE_PENDING)            # 失败后排队重试，不丢
        self.assertIn("摆渡目录不可写", task["last_error"])
        self.assertTrue(os.path.isdir(local_store.spool_path(submission_uuid)))   # 照片还在暂存区
        connection = local_store.connect()
        connection.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000+00:00' WHERE id=?", (task["id"],))
        connection.commit()
        connection.close()
        collector_worker.run_until_idle()
        self.assertEqual(self.task_rows()[0]["state"], STATE_DONE)
        self.assertFalse(os.path.isdir(local_store.spool_path(submission_uuid)))

    def test_plain_form_submit_redirects_to_receipt(self):
        response = self.client.post(f"/f/{TOKEN}/submit", data=self.form(jpeg()), content_type="multipart/form-data")
        self.assertEqual(response.status_code, 303)
        self.assertIn("/r/", response.headers["Location"])

    def test_exception_declaration_goes_through_queue(self):
        biz_date, shift_key = shift_of(factory_now())
        page = self.client.post(f"/f/{TOKEN}/exception", data={"biz_date": str(biz_date), "shift_key": shift_key,
                                                               "declarer": "吴九", "reason": "停机维修"})
        self.assertIn("免检申报已提交", page.get_data(as_text=True))
        self.assertEqual(list_ready_packages(os.environ["FERRY_OUTBOX"]), [])
        collector_worker.run_until_idle()
        self.assertTrue(any(p.get("declarer") == "吴九" for p in self.outbox_payloads()))

    # ---- 工单 #6：已作废标签

    def deliver_with_revoked(self, kind):
        from common.ferry_package import qr_token_digest
        payload = config(factory_now())                          # 比 setUp 下发的配置新，且不挡后续用例的 setUp
        payload["revoked_tokens"] = [{"token_hash": qr_token_digest("old-label-token-0001"), "device_code": "T-01",
                                      "device_name": "测试机", "kind": kind, "revoked_at": "2026-12-01T10:00:00+08:00"}]
        deliver(payload)

    def test_revoked_label_says_use_new_label(self):
        self.deliver_with_revoked("reissued")
        response = self.client.get("/f/old-label-token-0001")
        page = response.get_data(as_text=True)
        self.assertEqual(response.status_code, 410)
        self.assertIn("该标签已作废，请使用新标签", page)
        self.assertIn("T-01", page)
        self.assertNotIn('name="signer"', page)                       # 不给填表、不跳到别的设备
        self.assertEqual(self.client.get(f"/f/{TOKEN}").status_code, 200)   # 新令牌照常
        # 作废前打开、作废后才点提交（页面脚本上传）：明确告知且不再重试
        answer = self.client.post("/f/old-label-token-0001/submit", data=self.form(jpeg()), headers=self.ASYNC,
                                  content_type="multipart/form-data")
        self.assertEqual(answer.status_code, 410)
        self.assertTrue(answer.get_json()["final"])
        self.assertIn("该标签已作废", answer.get_json()["problem"])
        self.assertEqual(self.client.get("/f/never-issued-token").status_code, 404)   # 从没发过的码仍是「二维码无效」

    def test_retired_device_label_says_device_stopped(self):
        self.deliver_with_revoked("retired")
        page = self.client.get("/f/old-label-token-0001/history").get_data(as_text=True)
        self.assertIn("该设备已停用", page)

    def test_packages_carry_scanned_token(self):
        self.assertTrue(self.post(self.form(jpeg())).get_json()["ok"])
        biz_date, shift_key = shift_of(factory_now())
        self.client.post(f"/f/{TOKEN}/exception", data={"biz_date": str(biz_date), "shift_key": shift_key,
                                                         "declarer": "吴九", "reason": "停机维修"})
        collector_worker.run_until_idle()           # 打包由后台进程做
        payloads = self.outbox_payloads()
        self.assertEqual(len(payloads), 2)
        self.assertTrue(all(p["qr_token"] == TOKEN for p in payloads))

    # ---- 工单 #8：切分封包、心跳、本机记录白名单

    def test_records_are_batched_and_large_record_goes_alone(self):
        for _ in range(3):
            self.assertTrue(self.post(self.form(jpeg())).get_json()["ok"])
            clear_local_submissions()          # 免得第二次提交触发「本班已提交过」提醒；打包任务仍在队列里
        collector_worker.run_until_idle()
        batches = [payload for header, payload in self.outbox_packages() if header["kind"] == KIND_BATCH]
        self.assertEqual([len(p["records"]) for p in batches], [3])            # 3 条小记录合封一个包
        self.assertEqual(len({r["submission_uuid"] for r in batches[0]["records"]}), 3)
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))
        for _ in range(3):
            self.assertTrue(self.post(self.form(jpeg())).get_json()["ok"])
            clear_local_submissions()          # 免得第二次提交触发「本班已提交过」提醒；打包任务仍在队列里
        # 每包最多 2 条、单条超过约 1 KB 就独立成包：3 条带照片的记录各自成包
        with mock.patch.object(collector_worker, "BATCH_MAX_RECORDS", 2), \
                mock.patch.object(collector_worker, "LARGE_RECORD_BYTES", 1024):
            collector_worker.run_until_idle()
        batches = [payload for header, payload in self.outbox_packages() if header["kind"] == KIND_BATCH]
        self.assertEqual([len(p["records"]) for p in batches], [1, 1, 1])

    def test_plan_batches_respects_count_and_size(self):
        entries = [({"n": i}, size) for i, size in enumerate([10, 10, 10, 500, 10, 60, 10])]
        with mock.patch.object(collector_worker, "BATCH_MAX_RECORDS", 2), \
                mock.patch.object(collector_worker, "BATCH_MAX_BYTES", 65), \
                mock.patch.object(collector_worker, "LARGE_RECORD_BYTES", 100):
            groups = collector_worker.plan_batches(entries)
        self.assertEqual([[entry[0]["n"] for entry in group] for group in groups], [[0, 1], [3], [2, 4], [5], [6]])

    def test_heartbeat_reports_backlog_until_packaged(self):
        answer = self.post(self.form(jpeg())).get_json()
        self.assertTrue(answer["ok"])
        connection = local_store.connect()
        try:
            beat = collector_worker.heartbeat_payload(connection, factory_now())
            self.assertEqual(beat["backlog"], 1)
            self.assertIsNotNone(beat["oldest_unpackaged_received_at"])
            self.assertIsNotNone(beat["config_applied_at"])                        # 配置应用时刻回显给主系统比对时钟
            collector_worker.run_until_idle(connection)
            beat = collector_worker.heartbeat_payload(connection, factory_now())
            self.assertEqual((beat["backlog"], beat["oldest_unpackaged_received_at"]), (0, None))
            collector_worker.send_heartbeat(connection)
        finally:
            connection.close()
        self.assertIn(KIND_HEARTBEAT, [header["kind"] for header, _ in self.outbox_packages()])

    def test_device_state_from_config_shows_status_open_items_and_recent_shifts(self):
        # 工单 #11 批顺手（#10 交付记录挂账的时间口径问题）：原用例直接打开 /f/<令牌>，换班前 1 小时进入下一班提前护栏时，
        # 采集端按设计（工单 #4 Q7 补充⑤）先弹「是不是给下一班填」二次确认页，页面上没有设备状态卡片，用例必挂。
        # 这是测试没钉住班次，不是产品问题：这里取一次「现在」钉住采集端时钟，并显式选当前班打开填表页。
        now = factory_now()
        payload = config(now)
        biz_date, shift_key = shift_of(now)
        payload["devices"][0].update({
            "status": "停机维修", "status_since": "2026-12-01",
            "open_abnormal_items": [{"item_name": "油压", "opened_at": (now - timedelta(hours=5)).isoformat()}],
            "recent_shifts": [{"biz_date": str(biz_date), "shift_key": shift_key, "received_text": "主系统已收到第 1 版",
                               "hint": "后台已更正"}]})
        deliver(payload)
        with mock.patch("collector.app.factory_now", return_value=now):
            page = self.client.get(f"/f/{TOKEN}?shift={biz_date}.{shift_key}").get_data(as_text=True)
        self.assertIn("停机维修", page)
        self.assertIn("油压", page)
        self.assertIn("已持续 5 小时", page)
        self.assertIn("后台已更正", page)

    def test_ops_queue_page_needs_key(self):
        self.assertEqual(self.client.get("/ops/queue").status_code, 404)
        self.assertEqual(self.client.get("/ops/queue?key=wrong").status_code, 404)
        page = self.client.get("/ops/queue?key=test-ops-key").get_data(as_text=True)
        self.assertIn("最老一条等待", page)
        self.assertIn("waiting", self.client.get("/ops/queue.json?key=test-ops-key").get_json())


class CollectorAbuseGuardTests(unittest.TestCase):
    """工单 #9：采集端防滥用（限额、滑块、修改凭证、补充上报、草稿、网页内直拍开关）。"""

    ASYNC = {"X-Submit-Mode": "async"}
    MOMENT = "2026-12-21T09:00:00"     # 早班内的一个固定时刻（各用例把采集端的「现在」钉在这附近）

    @classmethod
    def setUpClass(cls):
        cls.app = create_app()

    def setUp(self):
        deliver(config(factory_now()))
        clear_local_submissions()
        collector_worker.run_until_idle()
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))
        self.owner = self.app.test_client()       # 首次提交的那部手机（浏览器 Cookie 里存修改凭证）
        self.other = self.app.test_client()       # 另一部手机：同一张二维码，没有修改凭证

    def frozen_at(self, moment):
        return mock.patch("collector.app.factory_now", return_value=moment)

    def open_form(self, client, moment, client_ip="127.0.0.1"):
        with self.frozen_at(moment):
            response = client.get(f"/f/{TOKEN}", environ_base={"REMOTE_ADDR": client_ip})
        page = response.get_data(as_text=True)
        return response, page, dict(re.findall(r'name="(biz_date|shift_key|open_id)" value="([^"]*)"', page))

    def submit(self, client, moment, fields, photo=True, **extra):
        data = {**fields, "signer": "钱七", "status_101": "normal", "status_102": "normal", "value_101": "0.5",
                "submit_id": uuid.uuid4().hex, **extra}
        if photo:
            data["plate_camera"] = (io.BytesIO(jpeg()), "p.jpg")
        with self.frozen_at(moment):
            return client.post(f"/f/{TOKEN}/submit", data=data, headers=self.ASYNC, content_type="multipart/form-data")

    def add_hits(self, kind, count, moment, token=TOKEN, client_ip="127.0.0.1", photos=0, distinct=False):
        """直接往计数表里放 count 次访问（模拟之前一段时间里的访问量）。"""
        from collector import abuse_guard
        connection = local_store.connect()
        for index in range(count):
            connection.execute("INSERT INTO guard_hits(at, client_ip, token_hash, kind, photos) VALUES (?,?,?,?,?)",
                               (moment.isoformat(), client_ip,
                                abuse_guard.token_key(f"{token}-{index}" if distinct else token), kind, photos))
        connection.commit()
        connection.close()

    def events(self):
        connection = local_store.connect()
        try:
            return connection.execute("SELECT * FROM guard_events ORDER BY id").fetchall()
        finally:
            connection.close()

    def batch_records(self):
        collector_worker.run_until_idle()
        records = []
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            with open(os.path.join(os.environ["FERRY_OUTBOX"], name), "rb") as handle:
                header, payload = open_package(name, handle.read(), "test-passphrase")
            if header["kind"] == KIND_BATCH:
                records.extend(payload["records"])
        return records

    # ---- 第 1 条：硬限额与留痕

    def test_hourly_record_limit_refuses_with_time_and_logs(self):
        """同一令牌一小时内已收下 12 条（哪怕来自别的出口 IP）：第 13 条不收，提示几点以后可再交，并留痕。"""
        moment = at(self.MOMENT)
        self.add_hits("accepted", 12, moment - timedelta(minutes=50), client_ip="10.9.9.9")
        _, _, fields = self.open_form(self.owner, moment)
        answer = self.submit(self.owner, moment, fields)
        self.assertEqual(answer.status_code, 429)
        self.assertIn("达到每小时 12 次的上限", answer.get_json()["problem"])
        self.assertIn("09:10 以后再交", answer.get_json()["problem"])
        self.assertEqual([e["kind"] for e in self.events()], ["超出每小时提交上限"])
        self.assertEqual(self.batch_records(), [])

    def test_hourly_photo_limit_refuses_and_logs(self):
        moment = at(self.MOMENT)
        self.add_hits("accepted", 1, moment - timedelta(minutes=30), client_ip="10.9.9.9", photos=30)
        _, _, fields = self.open_form(self.owner, moment)
        answer = self.submit(self.owner, moment, fields)
        self.assertEqual(answer.status_code, 429)
        self.assertIn("每小时 30 张的上限", answer.get_json()["problem"])
        self.assertIn("超出每小时传图上限", [e["kind"] for e in self.events()])

    def test_oversize_photo_refused_in_place_and_logged(self):
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        with mock.patch("collector.app.MAX_PHOTO_BYTES", 100):
            answer = self.submit(self.owner, moment, fields)
        self.assertFalse(answer.get_json()["ok"])
        self.assertIn("超过单张", answer.get_json()["problem"])
        self.assertIn("照片或提交超出大小上限", [e["kind"] for e in self.events()])

    # ---- 第 1 条：分级滑块

    def test_third_submission_in_ten_minutes_needs_slider_then_passes(self):
        """同 IP 同设备 10 分钟内第 3 次提交要过滑块；过了之后这次提交照常收下，凭证期内不再出题。"""
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        self.assertTrue(self.submit(self.owner, moment, fields).get_json()["ok"])
        _, _, fields = self.open_form(self.owner, moment + timedelta(minutes=2))
        self.assertTrue(self.submit(self.owner, moment + timedelta(minutes=3), fields, photo=False,
                                    confirm_modify="1").get_json()["ok"])
        third = moment + timedelta(minutes=5)
        _, _, fields = self.open_form(self.owner, third)
        answer = self.submit(self.owner, third, fields, photo=False, confirm_modify="1")
        self.assertEqual(answer.status_code, 429)
        self.assertTrue(answer.get_json()["slider"])
        self.assertIn("拖动滑块", answer.get_json()["problem"])
        self.assertIn("触发滑块验证", [e["kind"] for e in self.events()])
        with self.frozen_at(third):
            challenge = self.owner.post("/guard/slider/challenge").get_json()
            trail = [[i * 100, challenge["target"] * i / 6] for i in range(7)]
            failed = self.owner.post("/guard/slider/verify", data={
                "challenge_id": challenge["challenge_id"], "position": challenge["target"],
                "trail": json.dumps([[0, 0], [10, challenge["target"]]])}).get_json()     # 瞬移：轨迹不像人拖的
            self.assertFalse(failed["ok"])
            passed = self.owner.post("/guard/slider/verify", data={
                "challenge_id": challenge["challenge_id"], "position": challenge["target"],
                "trail": json.dumps(trail)}).get_json()
        self.assertTrue(passed["ok"])
        answer = self.submit(self.owner, third, fields, photo=False, confirm_modify="1")
        self.assertTrue(answer.get_json()["ok"])
        kinds = [e["kind"] for e in self.events()]
        self.assertIn("滑块验证未通过", kinds)
        self.assertIn("滑块验证通过", kinds)

    def test_slider_challenge_is_one_use_and_ip_bound(self):
        moment = at(self.MOMENT)
        with self.frozen_at(moment):
            challenge = self.owner.post("/guard/slider/challenge").get_json()
            trail = json.dumps([[i * 100, challenge["target"] * i / 6] for i in range(7)])
            elsewhere = self.other.post("/guard/slider/verify", environ_base={"REMOTE_ADDR": "10.1.1.1"},
                                                    data={"challenge_id": challenge["challenge_id"],
                                                          "position": challenge["target"], "trail": trail}).get_json()
            self.assertFalse(elsewhere["ok"])                       # 题目绑定出题时的 IP
            self.assertTrue(self.owner.post("/guard/slider/verify", data={
                "challenge_id": challenge["challenge_id"], "position": challenge["target"], "trail": trail}).get_json()["ok"])
            again = self.owner.post("/guard/slider/verify", data={
                "challenge_id": challenge["challenge_id"], "position": challenge["target"], "trail": trail}).get_json()
        self.assertFalse(again["ok"])                                # 答对即用掉
        self.assertTrue(again["renew"])

    def test_shift_handover_behind_one_nat_does_not_trigger_slider(self):
        """300 人共用一个出口 IP 交接班（10 分钟内 300 台不同设备）：不出滑块；遍历到 600 台才出。"""
        moment = at(self.MOMENT)
        self.add_hits("open", 299, moment - timedelta(minutes=5), token="other-device", distinct=True)
        response, page, _ = self.open_form(self.owner, moment)
        self.assertEqual(response.status_code, 200)
        self.assertIn('id="fill-form"', page)
        self.add_hits("open", 300, moment - timedelta(minutes=5), token="more-device", distinct=True)
        response, page, _ = self.open_form(self.owner, moment)
        self.assertEqual(response.status_code, 429)
        self.assertIn("拖动滑块", page)
        self.assertNotIn('id="fill-form"', page)

    def test_sweeping_unknown_codes_triggers_slider_for_the_ip(self):
        moment = at(self.MOMENT)
        with self.frozen_at(moment):
            for index in range(30):
                self.assertEqual(self.owner.get(f"/f/no-such-token-{index}").status_code, 404)
        response, _, _ = self.open_form(self.owner, moment)
        self.assertEqual(response.status_code, 429)
        response, _, _ = self.open_form(self.other, moment, client_ip="10.2.2.2")
        self.assertEqual(response.status_code, 200)                  # 别的出口不受影响

    def test_reopening_same_device_thirty_times_triggers_slider(self):
        moment = at(self.MOMENT)
        self.add_hits("open", 30, moment - timedelta(minutes=3))
        response, _, _ = self.open_form(self.owner, moment)
        self.assertEqual(response.status_code, 429)
        response, _, _ = self.open_form(self.owner, moment + timedelta(minutes=10))   # 窗口过了就不再要求
        self.assertEqual(response.status_code, 200)

    def test_ops_guard_page_needs_key_and_shows_thresholds(self):
        self.assertEqual(self.owner.get("/ops/guard").status_code, 404)
        page = self.owner.get("/ops/guard?key=test-ops-key").get_data(as_text=True)
        self.assertIn("600", page)
        self.assertIn("滑块", page)

    # ---- 第 2 条：修改凭证与补充上报

    def test_only_original_phone_can_modify(self):
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        answer = self.submit(self.owner, moment, fields, status_102="abnormal", note_102="异响")
        self.assertTrue(answer.get_json()["ok"])
        from collector.app import edit_cookie_name
        cookie_name = edit_cookie_name(fields["biz_date"], fields["shift_key"])
        self.assertIsNotNone(self.owner.get_cookie(cookie_name, path=f"/f/{TOKEN}"))
        self.assertIsNone(self.other.get_cookie(cookie_name, path=f"/f/{TOKEN}"))
        # 原手机：照常进改单表
        _, page, _ = self.open_form(self.owner, moment + timedelta(minutes=20))
        self.assertIn('id="fill-form"', page)
        # 另一部手机：看到补充上报页，不能改单
        _, page, fields = self.open_form(self.other, moment + timedelta(minutes=20))
        self.assertIn("追加异常补充上报", page)
        self.assertNotIn('id="fill-form"', page)
        answer = self.submit(self.other, moment + timedelta(minutes=21), fields, photo=False, confirm_modify="1",
                             edit_reason="其实正常")
        self.assertEqual(answer.status_code, 409)
        self.assertIn("只有那部手机能修改", answer.get_json()["problem"])
        self.assertEqual([r["content"]["version"] for r in self.batch_records()], [1])

    def test_supplement_from_other_phone_goes_into_package(self):
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        self.assertTrue(self.submit(self.owner, moment, fields).get_json()["ok"])
        _, _, fields = self.open_form(self.other, moment + timedelta(minutes=30))
        with self.frozen_at(moment + timedelta(minutes=31)):
            empty = self.other.post(f"/f/{TOKEN}/supplement", data={**fields, "signer": "赵六"},
                                    headers=self.ASYNC, content_type="multipart/form-data")
            self.assertIn("至少勾选一项", empty.get_json()["problem"])
            answer = self.other.post(f"/f/{TOKEN}/supplement", data={
                **fields, "signer": "赵六", "abnormal_102": "1", "note_102": "主轴有明显异响",
                "fault_102": (io.BytesIO(jpeg()), "f.jpg"), "submit_id": uuid.uuid4().hex},
                headers=self.ASYNC, content_type="multipart/form-data").get_json()
        self.assertTrue(answer["ok"])
        self.assertIn("/s/", answer["receipt_url"])
        with self.frozen_at(moment + timedelta(minutes=32)):
            receipt = self.other.get(answer["receipt_url"]).get_data(as_text=True)
        self.assertIn("异常补充上报已提交", receipt)
        records = self.batch_records()
        supplement = next(r for r in records if r["record_kind"] == "supplement")
        self.assertEqual(supplement["content"]["signer"], "赵六")
        self.assertEqual([(r["item_id"], r["note"]) for r in supplement["content"]["results"]], [(102, "主轴有明显异响")])
        self.assertIsNone(supplement["content"]["plate_photo"])
        self.assertEqual(supplement["content"]["qr_token"], TOKEN)

    def test_supplement_needs_existing_record(self):
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.other, moment)
        with self.frozen_at(moment):
            answer = self.other.post(f"/f/{TOKEN}/supplement", data={
                **fields, "signer": "赵六", "abnormal_102": "1", "note_102": "异响"},
                headers=self.ASYNC, content_type="multipart/form-data").get_json()
        self.assertFalse(answer["ok"])
        self.assertIn("还没有点检记录", answer["problem"])

    def test_resend_after_lost_response_reissues_edit_token(self):
        """弱网：第一次其实收下了但响应（连同凭证 Cookie）丢了，页面用同一提交编号重发——补发凭证，原终端不丢修改权。"""
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        submit_id = uuid.uuid4().hex
        self.assertTrue(self.submit(self.owner, moment, fields, submit_id=submit_id).get_json()["ok"])
        self.owner = self.app.test_client()                # 模拟响应丢失：浏览器没拿到凭证 Cookie
        _, page, _ = self.open_form(self.owner, moment + timedelta(minutes=1))
        self.assertIn("追加异常补充上报", page)
        self.assertTrue(self.submit(self.owner, moment + timedelta(minutes=1), fields, submit_id=submit_id).get_json()["ok"])
        _, page, _ = self.open_form(self.owner, moment + timedelta(minutes=2))
        self.assertIn('id="fill-form"', page)
        self.assertEqual(len([r for r in self.batch_records() if r["record_kind"] == "submission"]), 1)

    def test_records_from_before_upgrade_stay_editable(self):
        moment = at(self.MOMENT)
        _, _, fields = self.open_form(self.owner, moment)
        self.assertTrue(self.submit(self.owner, moment, fields).get_json()["ok"])
        connection = local_store.connect()
        connection.execute("UPDATE submissions SET edit_token_hash=NULL")
        connection.commit()
        connection.close()
        _, page, _ = self.open_form(self.other, moment + timedelta(minutes=20))
        self.assertIn('id="fill-form"', page)

    # ---- 第 3、4 条：草稿与网页内直拍

    def test_fill_page_carries_draft_key_and_camera_is_off_by_default(self):
        _, page, fields = self.open_form(self.owner, at(self.MOMENT))
        self.assertIn(f"draft:fill:{TOKEN}:{fields['biz_date']}.{fields['shift_key']}", page)
        self.assertIn("draftStore", page)
        self.assertNotIn("inpage-cam", page)
        self.assertNotIn("getUserMedia", page)


def versioned_config(generated_at):
    """工单 #10 的配置包：带模板版本号；油压下限不含边界（0.4 < 值 ≤ 0.6）；加一项必填的文字项。"""
    payload = config(generated_at)
    template = payload["templates"][0]
    template["version"] = 3
    template["items"][0].update({"low_inclusive": 0, "high_inclusive": 1, "required": 0})
    template["items"].append({"id": 103, "seq": 3, "part": "外观", "name": "渗漏情况", "standard": "无渗漏",
                              "method": "目视", "fill_kind": "text", "range_low": None, "range_high": None,
                              "range_unit": "", "low_inclusive": 1, "high_inclusive": 1, "required": 1})
    return payload


class CollectorTemplateRuleTests(unittest.TestCase):
    """工单 #10：模板版本号进包、开闭区间判定与实时提示、文字项只作备注、必填项。"""
    MOMENT = "2026-12-21T10:00:00"   # 早班中段：离班次边界远，不受「下一班确认框」等时间窗影响

    @classmethod
    def setUpClass(cls):
        cls.app = create_app()
        cls.client = cls.app.test_client()

    def setUp(self):
        self._reset_config(versioned_config(factory_now()))
        clear_local_submissions()
        collector_worker.run_until_idle()
        for name in list_ready_packages(os.environ["FERRY_OUTBOX"]):
            os.remove(os.path.join(os.environ["FERRY_OUTBOX"], name))

    def tearDown(self):
        self._reset_config(config(factory_now()))   # 还原成其他用例用的配置，免得必填项挡住别的用例

    @staticmethod
    def _reset_config(payload):
        connection = local_store.connect()
        connection.execute("DELETE FROM config_meta WHERE key='generated_at'")   # 配置包只收更新的：先清掉时间戳再下发
        connection.commit()
        connection.close()
        deliver(payload)

    outbox_payloads = CollectorFlowTests.outbox_payloads
    frozen_at = CollectorFlowTests.frozen_at
    open_form = CollectorFlowTests.open_form

    def submit(self, fields, **extra):
        data = {**fields, "signer": "孙八", "status_101": "normal", "status_102": "normal", "status_103": "normal",
                "plate_camera": (io.BytesIO(jpeg()), "p.jpg"), **extra}
        with self.frozen_at(at(self.MOMENT)):
            return self.client.post(f"/f/{TOKEN}/submit", data=data, content_type="multipart/form-data",
                                    follow_redirects=True).get_data(as_text=True)

    def test_fill_page_shows_open_closed_range_and_live_hint(self):
        page, _ = self.open_form(at(self.MOMENT))
        self.assertIn("正常范围：0.4 &lt; 值 ≤ 0.6 MPa", page)
        self.assertIn('data-low-inclusive="0"', page)
        self.assertIn("请核对小数点是否填错", page)          # 实时飘红/确认提示脚本
        self.assertIn("备注（必填）：仅作记录，不参与判定", page)
        self.assertIn("本项正常还是异常，请用下面的开关选", page)

    def test_open_boundary_is_abnormal_text_not_judged_and_version_in_package(self):
        _, fields = self.open_form(at(self.MOMENT))
        page = self.submit(fields, value_101="0.4", value_103="有点渗油，已擦净")
        self.assertIn("提交成功", page)
        payload = [p for p in self.outbox_payloads() if p.get("signer") == "孙八"][-1]
        self.assertEqual((payload["template_id"], payload["template_version"]), (1, 3))
        results = {result["item_id"]: result for result in payload["results"]}
        self.assertEqual((results[101]["status"], results[101]["auto_abnormal"]), ("abnormal", True))  # 开区间边界
        self.assertEqual(results[103]["status"], "normal")           # 文字里写了「渗油」也不判，按开关

    def test_required_text_item_must_be_filled(self):
        _, fields = self.open_form(at(self.MOMENT))
        page = self.submit(fields, value_101="0.5", value_103="")
        self.assertIn("「渗漏情况」是必填项，请填写记录内容", page)
        self.assertEqual([p for p in self.outbox_payloads() if p.get("signer") == "孙八"], [])


if __name__ == "__main__":
    unittest.main()
