# -*- coding: utf-8 -*-
"""工单 #11 测试：平台治理补强（审计防篡改 / 导入预检 / 复核协同 / 批量免检 / 编号复用 / 铭牌豁免 / 停用恢复 /
试点对账与清库），以及 #10 待裁定项第 3 条（删项核对页管理员行政关闭）。

覆盖（与工单 #11 范围逐条对应）：
  1. 导出与打印审计：月度矩阵、异常清单、标签 PDF、导入错误表导出都记 export_audit（操作人、范围、条数）；
     audit_log / record_corrections / export_audit 等只追加：库里 UPDATE/DELETE 直接被拒；留痕页只读、按角色开放；
  2. 设备名单导入两步预检：上传只预检不落库，逐行新增/更新/错误，错误行可下载；已存在编号只更新名称/类别/班组，
     应检班次、模板、状态、令牌不被覆盖；事业部不同按错误行；一行提交失败只回滚这一行、其余照常、逐行结果可查；
  3. 复核分级：风险等级定级；低/中危设备员复核即闭环、设备部门可抽查（退回即重开）；高危设备员只能初核、部门终核；
     同原因批量复核，混原因拒绝；
  4. 批量免检：按事业部 + 起止班次生成，判定为免检；含已结束班次拒绝；按设备提前终止，撤销留档、恢复应检；
  5. device_id 与编号复用：报废后同编号新建独立档案，导入按 device_id / 令牌认档案不串账，配置包带 device_id；
     device_id 不可改、设备不可删；
  6. 铭牌损毁豁免期：读不清无豁免标低危红、有豁免只提示；错拍他机照常标高危红；上限 7 天；到期补记留痕；
  7. 停用恢复：重发令牌、状态改回在用、留痕；同编号已被复用时拒绝；
  8. 试点纸电对账出差异分类与报告（报告导出记审计）；试运行清库按设备清数据、留痕表不动、无确认词/已关闭时拒绝；
  #10 裁定第 3 条：管理员行政关闭被删项的事件，标「因删项行政关闭」、通知所属事业部与设备部门；非删除项不许这样关。

与 tests/test_main_flows.py 共用测试数据目录与种子数据（借它的夹具与辅助方法），本文件只用自己新建的设备与模板。
按文件名排序本文件最后运行（之前的 test_template_versions 收尾时已删掉数据目录），所以这里开头按需重建、结尾删除。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import base64
import io
import os
import shutil
import sqlite3
import stat
import unittest
from datetime import timedelta
from unittest import mock

from tests import test_main_flows as base   # 先导入它：它负责在导入业务模块前设好测试用环境变量

from openpyxl import Workbook, load_workbook  # noqa: E402

from common.business_calendar import factory_now, neighbor_shift, shift_of, shift_times  # noqa: E402
from common.ferry_package import KIND_SUBMISSION, build_package, write_package_atomically  # noqa: E402
from main import database, ferry_import, flag_review, plate_waivers, trial_purge  # noqa: E402
from main.abnormal_events import CLOSED_ON_ITEM_REMOVAL, rebuild_item_events  # noqa: E402
from main.config_publish import build_collector_config  # noqa: E402
from main.device_registry import create_or_update_device, retire_device  # noqa: E402
from main.inspection_status import STATE_EXEMPT_DECLARED, ShiftLedger  # noqa: E402
from main.template_versions import SOURCE_DIRECT, create_draft, publish_template_version  # noqa: E402

DIVISION = "精密加工事业部"     # 样例数据里的虚构事业部（staff_jj 管这个事业部）
OTHER_DIVISION = "重型装配事业部"


def _remove_readonly(function, path, _error):
    """原图归档文件是只读的（工单 #2），Windows 上 rmtree 删不掉只读文件：先去掉只读再删。"""
    os.chmod(path, stat.S_IWRITE)
    function(path)


def tearDownModule():
    shutil.rmtree(base.TEST_DIR, onexc=_remove_readonly)


def item(name):
    return {"part": "测试部位", "name": name, "standard": f"{name}标准", "method": "目视", "fill_kind": "check",
            "range_low": None, "range_high": None, "range_unit": ""}


class GovernanceTestBase(base._PipelineHelpers, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not getattr(base.MainFlowTests, "items", None) or not os.path.exists(database.PATHS.database_file):
            base.MainFlowTests.setUpClass()
        cls.app = base.MainFlowTests.app
        cls.template_id = base.MainFlowTests.items[0]["template_id"]

    client_as = base.MainFlowTests.client_as
    post = base.MainFlowTests.post
    excel = base.MainFlowTests.excel
    import_devices = base.MainFlowTests.import_devices

    # ---- 辅助

    def execute(self, sql, args=()):
        connection = database.connect()
        try:
            cursor = connection.execute(sql, args)
            connection.commit()
            return cursor
        finally:
            connection.close()

    def new_device(self, code, division=DIVISION, team="", days_back=30):
        """新建一台建档于 days_back 天前、三班全检的设备，返回设备行。"""
        connection = database.connect()
        try:
            device_id, _ = create_or_update_device(connection, {"code": code, "name": f"{code}机", "division": division,
                                                                "team": team, "template_id": self.template_id},
                                                   "测试", factory_now().date())
            back = (factory_now() - timedelta(days=days_back)).isoformat(timespec="seconds")
            connection.execute("UPDATE devices SET created_at=? WHERE id=?", (back, device_id))
            connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=?",
                               (back[:10], back, device_id))
            connection.commit()
            return connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
        finally:
            connection.close()

    def device(self, device_id):
        return self.query("SELECT * FROM devices WHERE id=?", (device_id,))[0]

    def deliver(self, code, day, shift_key, received_at, plate=None, statuses=None, items=None, **extra):
        """伪造一个采集端提交包放进收件箱并跑完导入与照片处理任务。statuses：{点检项序号: 状态}；
        items：用哪套点检项（默认样例模板）；extra 可带 device_id / qr_token。"""
        statuses = statuses or {}
        results = [{"item_id": row["id"], "item_name": row["name"], "status": statuses.get(row["seq"], "normal"),
                    "value": "", "note": "", "fault_photo": None} for row in (items or base.MainFlowTests.items)]
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": 1, "signer": "测试",
                   "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "", "results": results,
                   "form_opened_at": received_at.isoformat(),
                   "plate_photo": {"data_b64": base64.b64encode(plate).decode(), "ext": "jpg"} if plate else None,
                   **extra}
        _, filename, data = build_package(KIND_SUBMISSION, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        self.run_tasks()

    def future_shift(self, days_ahead=2, shift_key="early"):
        return factory_now().date() + timedelta(days=days_ahead), shift_key


# ---------------------------------------------------------------- 第 1 条：导出审计与只追加

class AuditTrailTests(GovernanceTestBase):
    def test_append_only_tables_reject_update_and_delete(self):
        connection = database.connect()
        try:
            database.record_audit(connection, "测试", "只追加测试", "虚构")
            # 触发器逐行生效：每张表先保证至少有一行，再验改/删被拒
            connection.execute("INSERT INTO export_audit(ts, actor, kind, scope, row_count, unit) "
                               "VALUES ('2026-12-01T08:00:00+08:00', '测试', '月度矩阵导出', '虚构', 1, '台设备')")
            connection.execute("INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date,"
                               " shift_key, kind, corrector, reason, corrected_at) VALUES (0, 0, 0, '2026-12-01', 'early',"
                               " '后台更正', '测试', '虚构', '2026-12-01T08:00:00+08:00')")
            connection.execute("INSERT INTO flag_reviews(flag_id, stage, actor, note, created_at) "
                               "VALUES (0, '事业部复核', '测试', '虚构', '2026-12-01T08:00:00+08:00')")
            connection.commit()
            for table in ("audit_log", "export_audit", "record_corrections", "flag_reviews"):
                for sql in (f"UPDATE {table} SET id=id", f"DELETE FROM {table}"):
                    with self.assertRaises(sqlite3.DatabaseError, msg=f"{table}：{sql}"):
                        connection.execute(sql)
                    connection.rollback()
        finally:
            connection.close()
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='只追加测试'"))

    def test_batch_exports_and_label_printing_are_audited(self):
        staff = self.client_as("staff_jj", "staff123")
        self.assertEqual(staff.get("/matrix/export").status_code, 200)
        self.assertEqual(staff.get("/abnormal/export").status_code, 200)
        self.assertEqual(staff.get(f"/labels.pdf?division={DIVISION}").status_code, 200)
        rows = self.query("SELECT * FROM export_audit WHERE actor='staff_jj' ORDER BY id")
        kinds = [row["kind"] for row in rows]
        for kind in ("月度矩阵导出", "异常清单导出", "二维码标签打印"):
            self.assertIn(kind, kinds)
        matrix = [row for row in rows if row["kind"] == "月度矩阵导出"][-1]
        self.assertIn(DIVISION, matrix["scope"])          # 数据范围：账号范围 + 点检月
        self.assertGreater(matrix["row_count"], 0)
        self.assertEqual(matrix["unit"], "台设备")

    def test_audit_page_is_read_only_and_role_gated(self):
        self.assertEqual(self.client_as("staff_jj", "staff123").get("/audit").status_code, 403)
        page = self.client_as("dept", "dept123").get("/audit").get_data(as_text=True)
        self.assertIn("只追加", page)
        self.assertNotIn('method="post"', page)           # 留痕页不提供任何修改/删除入口


# ---------------------------------------------------------------- 第 2 条：导入两步预检

class DeviceImportPrecheckTests(GovernanceTestBase):
    def test_precheck_changes_nothing_and_commit_updates_only_basic_fields(self):
        device = self.new_device("IMP-01")
        token_before = device["qr_token"]
        admin = self.client_as("admin", "admin123")
        rows = [["设备编号", "设备名称", "事业部", "类别", "应检班次", "状态", "绑定模板"],
                ["IMP-01", "改名后", DIVISION, "新类别", "早", "封存", "不存在的模板"],
                ["IMP-01", "重复行", DIVISION, "", "", "", ""],
                ["IMP-NEW", "新设备", DIVISION, "车床", "早,中", "", ""],
                ["IMP-BAD", "坏状态", DIVISION, "", "", "报修", ""]]
        batch_id, page = self.import_devices(admin, rows, commit=False)
        self.assertIn("新增 1", page)
        self.assertIn("错误 3", page)                      # 模板找不到 / 同表重复 / 状态认不出
        self.assertEqual(self.device(device["id"])["name"], "IMP-01机")     # 预检不落库
        self.assertFalse(self.query("SELECT 1 FROM devices WHERE code='IMP-NEW'"))
        errors = admin.get(f"/devices/import/{batch_id}/errors.xlsx")
        sheet = load_workbook(io.BytesIO(errors.data)).active
        self.assertEqual(sheet.max_row, 4)                 # 表头 + 3 行错误，带原因
        self.assertTrue(self.query("SELECT 1 FROM export_audit WHERE kind='导入错误表下载' AND row_count=3"))

        # 去掉坏行重新导入：已存在编号的应检班次/状态写了不同值，一律忽略不覆盖
        rows = [["设备编号", "设备名称", "事业部", "类别", "应检班次", "状态"],
                ["IMP-01", "改名后", DIVISION, "新类别", "早", "封存"],
                ["IMP-NEW", "新设备", DIVISION, "车床", "早,中", ""]]
        batch_id, page = self.import_devices(admin, rows, commit=False)
        self.assertIn("已忽略", page)
        _, page = self.import_devices(admin, rows)
        after = self.device(device["id"])
        self.assertEqual((after["name"], after["category"]), ("改名后", "新类别"))
        self.assertEqual(after["qr_token"], token_before)  # 令牌不动
        self.assertEqual(after["template_id"], device["template_id"])
        plans = self.query("SELECT shift_plan FROM device_shift_plans WHERE device_id=?", (device["id"],))
        self.assertEqual([row["shift_plan"] for row in plans], ["night,early,mid"])   # 应检班次没被改
        self.assertFalse(self.query("SELECT 1 FROM device_status_periods WHERE device_id=?", (device["id"],)))
        new = self.query("SELECT * FROM devices WHERE code='IMP-NEW'")[0]
        self.assertEqual(self.query("SELECT shift_plan FROM device_shift_plans WHERE device_id=?",
                                    (new["id"],))[0]["shift_plan"], "early,mid")   # 新设备按整行建档
        self.assertIn("提交结果（逐行）", page)

    def test_division_change_is_an_error_row_not_a_silent_transfer(self):
        self.new_device("IMP-02")
        admin = self.client_as("admin", "admin123")
        _, page = self.import_devices(admin, [["设备编号", "设备名称", "事业部"], ["IMP-02", "x", OTHER_DIVISION]])
        self.assertIn("调拨", page)
        self.assertEqual(self.query("SELECT division FROM devices WHERE code='IMP-02'")[0]["division"], DIVISION)

    def test_one_failing_row_does_not_roll_back_the_others(self):
        admin = self.client_as("admin", "admin123")
        rows = [["设备编号", "设备名称", "事业部"], ["IMP-OK1", "a", DIVISION], ["IMP-BOOM", "b", DIVISION],
                ["IMP-OK2", "c", DIVISION]]
        batch_id, _ = self.import_devices(admin, rows, commit=False)
        real = create_or_update_device

        def flaky(connection, device, actor, effective_date):
            if device["code"] == "IMP-BOOM":
                raise RuntimeError("模拟写库失败")
            return real(connection, device, actor, effective_date)
        with mock.patch("main.device_import.create_or_update_device", side_effect=flaky):
            page = self.post(admin, f"/devices/import/{batch_id}", {"action": "commit"},
                             follow_redirects=True).get_data(as_text=True)
        self.assertIn("模拟写库失败", page)                 # 失败行原因逐行可查
        codes = {row["code"] for row in self.query("SELECT code FROM devices WHERE code LIKE 'IMP-OK%' OR code='IMP-BOOM'")}
        self.assertEqual(codes, {"IMP-OK1", "IMP-OK2"})
        batch = self.query("SELECT state FROM device_import_batches WHERE id=?", (batch_id,))[0]
        self.assertEqual(batch["state"], "committed")
        self.assertEqual(self.post(admin, f"/devices/import/{batch_id}", {"action": "commit"},
                                   follow_redirects=True).status_code, 200)   # 重复提交被拒（页面提示），不重复建档
        self.assertEqual(len(self.query("SELECT 1 FROM devices WHERE code='IMP-OK1'")), 1)


# ---------------------------------------------------------------- 第 3 条：复核分级

class FlagReviewTests(GovernanceTestBase):
    def add_flag(self, device, kind, detail):
        connection = database.connect()
        try:
            ferry_import._add_flag(connection, None, device["id"], kind, detail)
            connection.commit()
            return connection.execute("SELECT id FROM flags ORDER BY id DESC LIMIT 1").fetchone()["id"]
        finally:
            connection.close()

    def flag(self, flag_id):
        return self.query("SELECT * FROM flags WHERE id=?", (flag_id,))[0]

    def test_risk_levels(self):
        self.assertEqual(flag_review.classify_risk("铭牌照片重复使用", "文件哈希完全一致：与…"), "high")
        self.assertEqual(flag_review.classify_risk("铭牌照片重复使用", "感知哈希高度相似（相差 3 位）：…"), "medium")
        self.assertEqual(flag_review.classify_risk("异常改回正常", ""), "high")
        self.assertEqual(flag_review.classify_risk("铭牌编号与本设备不符", ""), "high")
        self.assertEqual(flag_review.classify_risk("照片拍摄时间异常", ""), "medium")
        self.assertEqual(flag_review.classify_risk("铭牌编号读不清", ""), "low")

    def test_low_risk_closed_by_staff_high_risk_needs_department(self):
        device = self.new_device("FR-01")
        low = self.add_flag(device, "照片拍摄时间异常", "虚构")
        high = self.add_flag(device, "铭牌照片重复使用", "文件哈希完全一致：虚构")
        staff, dept = self.client_as("staff_jj", "staff123"), self.client_as("dept", "dept123")
        self.post(staff, f"/flags/{low}/review", {"note": "现场核实无误"})
        self.assertIsNotNone(self.flag(low)["reviewed_at"])            # 中危：设备员复核即闭环
        self.post(staff, f"/flags/{high}/review", {"note": "初核：疑似旧照"})
        self.assertIsNone(self.flag(high)["reviewed_at"])              # 高危：设备员只是初核
        self.assertEqual(self.flag(high)["staff_review_note"], "初核：疑似旧照")
        self.assertIn("待设备部门终核", staff.get("/flags").get_data(as_text=True))
        self.post(dept, f"/flags/{high}/review", {"note": "终核：确认造假，已约谈"})
        self.assertEqual(self.flag(high)["review_note"], "终核：确认造假，已约谈")
        stages = [row["stage"] for row in self.query("SELECT stage FROM flag_reviews WHERE flag_id=? ORDER BY id", (high,))]
        self.assertEqual(stages, ["事业部初核", "部门终核"])
        # 设备部门抽查事业部已闭环的低危：退回即重新进待复核
        self.assertIn("FR-01", dept.get("/flags?show=spot").get_data(as_text=True))
        self.post(dept, f"/flags/{low}/spot-check", {"decision": "reopen", "note": "照片角度可疑，请重核"})
        self.assertIsNone(self.flag(low)["reviewed_at"])
        self.assertEqual(self.post(staff, f"/flags/{low}/spot-check", {"note": "x"}).status_code, 403)

    def test_batch_review_same_reason_only(self):
        device = self.new_device("FR-02")
        same = [self.add_flag(device, "照片拍摄时间异常", f"虚构{n}") for n in range(3)]
        other = self.add_flag(device, "照片无法识别", "虚构")
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, "/flags/batch-review", {"flag_ids": [str(same[0]), str(other)], "note": "批量"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("同一原因", page)
        self.assertIsNone(self.flag(same[0])["reviewed_at"])
        self.post(staff, "/flags/batch-review", {"flag_ids": [str(n) for n in same], "note": "同批新贴标签，非造假"})
        self.assertTrue(all(self.flag(n)["reviewed_at"] for n in same))
        self.assertEqual({row["batch_size"] for row in self.query(
            f"SELECT batch_size FROM flag_reviews WHERE flag_id IN ({','.join('?' * 3)})", same)}, {3})


# ---------------------------------------------------------------- 第 4 条：批量免检

class ExemptionBatchTests(GovernanceTestBase):
    def ledger_state(self, device, day, shift_key):
        connection = database.connect()
        try:
            return ShiftLedger(connection, [device], day, day).state(device, day, shift_key, factory_now())
        finally:
            connection.close()

    def test_batch_by_team_then_terminate_one_device(self):
        a = self.new_device("EB-01", team="试验班组")
        b = self.new_device("EB-02", team="试验班组")
        first, last = self.future_shift(2, "night"), self.future_shift(4, "mid")
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, "/exceptions/batch", {
            "scope_kind": "team", "scope_value": f"{DIVISION}|试验班组", "first_date": str(first[0]),
            "first_shift": first[1], "last_date": str(last[0]), "last_shift": last[1], "reason": "全厂性停工",
            "detail": "春节（虚构）"}, follow_redirects=True).get_data(as_text=True)
        self.assertIn("批量免检批次", page)
        batch = self.query("SELECT * FROM exemption_batches ORDER BY id DESC LIMIT 1")[0]
        self.assertEqual((batch["device_count"], batch["shift_count"]), (2, 18))   # 2 台 × 3 天 × 3 班
        middle = (first[0] + timedelta(days=1), "early")
        self.assertEqual(self.ledger_state(a, *middle), STATE_EXEMPT_DECLARED)
        # 提前终止（单台）：自中间那天早班起恢复应检
        self.post(staff, f"/exceptions/batch/{batch['id']}/terminate", {
            "device_id": str(a["id"]), "from_date": str(middle[0]), "from_shift": middle[1], "note": "产线提前复工"})
        self.assertNotEqual(self.ledger_state(a, *middle), STATE_EXEMPT_DECLARED)
        self.assertEqual(self.ledger_state(b, *middle), STATE_EXEMPT_DECLARED)    # 同批别的设备不受影响
        self.assertEqual(self.ledger_state(a, *first), STATE_EXEMPT_DECLARED)     # 终止点之前的照旧
        revoked = self.query("SELECT COUNT(*) AS n FROM shift_exceptions WHERE batch_id=? AND revoked_at IS NOT NULL",
                             (batch["id"],))[0]["n"]
        self.assertEqual(revoked, 5)                        # 自中间那天早班（含）起：当天早、中 + 最后一天晚、早、中
        self.assertTrue(self.query("SELECT 1 FROM exemption_terminations WHERE batch_id=? AND device_id=?",
                                   (batch["id"], a["id"])))

    def test_batch_with_ended_shift_is_refused(self):
        self.new_device("EB-03")
        yesterday = factory_now().date() - timedelta(days=1)
        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, "/exceptions/batch", {
            "scope_kind": "division", "scope_value": DIVISION, "first_date": str(yesterday), "first_shift": "early",
            "last_date": str(yesterday), "last_shift": "mid", "reason": "全厂性停工"},
            follow_redirects=True).get_data(as_text=True)
        self.assertIn("事后补报", page)
        self.assertFalse(self.query("SELECT 1 FROM shift_exceptions e JOIN devices d ON d.id=e.device_id "
                                    "WHERE d.code='EB-03'"))


# ---------------------------------------------------------------- 第 5、7 条：device_id、编号复用、停用恢复

class DeviceIdentityTests(GovernanceTestBase):
    def retire(self, device):
        connection = database.connect()
        try:
            retire_device(connection, device, factory_now().date(), "测试", "报废（虚构）")
            connection.commit()
        finally:
            connection.close()

    def test_code_reuse_keeps_old_and_new_archives_apart(self):
        old = self.new_device("REUSE-01")
        day = base.MainFlowTests.yesterday - timedelta(days=5)
        self.deliver("REUSE-01", day, "early", self.at(day, "09:00:00"), qr_token=old["qr_token"])
        self.retire(old)
        admin = self.client_as("admin", "admin123")
        self.import_devices(admin, [["设备编号", "设备名称", "事业部"], ["REUSE-01", "新机", DIVISION]])
        new = self.query("SELECT * FROM devices WHERE code='REUSE-01' AND retired_at IS NULL")[0]
        self.assertNotEqual(new["id"], old["id"])
        # 旧标签在作废前收妥的晚到包按令牌认回旧档案；新设备带 device_id 的包认新档案
        later = base.MainFlowTests.yesterday
        self.deliver("REUSE-01", later, "mid", self.at(later, "17:00:00"), device_id=new["id"])
        owners = {row["device_id"] for row in self.query("SELECT device_id FROM submissions WHERE biz_date=? AND shift_key='mid' "
                                                         "AND device_id IN (?,?)", (str(later), old["id"], new["id"]))}
        self.assertEqual(owners, {new["id"]})
        self.assertEqual(len(self.query("SELECT 1 FROM submissions WHERE device_id=?", (old["id"],))), 1)
        connection = database.connect()
        try:
            config = build_collector_config(connection)
        finally:
            connection.close()
        sent = [d for d in config["devices"] if d["code"] == "REUSE-01"]
        self.assertEqual([d["device_id"] for d in sent], [new["id"]])   # 只下发在用档案，带 device_id
        # 同编号已被复用：旧档案不能恢复
        page = self.post(admin, f"/devices/{old['id']}/restore", {"reason": "误停用"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("未恢复", page)
        # 包里 device_id 与编号对不上：整条拒收，不会记到别的设备名下
        with self.assertRaises(ferry_import.InvalidPayload):
            connection = database.connect()
            try:
                ferry_import._find_device(connection, {"device_code": "101-01", "device_id": new["id"]})
            finally:
                connection.close()

    def test_old_devices_table_is_rebuilt_keeping_ids(self):
        """旧库升级：code 全表唯一、id 无 AUTOINCREMENT 的 devices 表重建为新结构，行与 device_id 原样保留。"""
        path = os.path.join(base.TEST_DIR, "old-devices.db")
        connection = sqlite3.connect(path)
        connection.row_factory = sqlite3.Row
        try:
            connection.execute("CREATE TABLE devices(id INTEGER PRIMARY KEY, code TEXT UNIQUE NOT NULL, name TEXT,"
                               " division TEXT NOT NULL, team TEXT, category TEXT, template_id INTEGER,"
                               " qr_token TEXT UNIQUE NOT NULL, created_at TEXT NOT NULL, retired_at TEXT, retired_by TEXT,"
                               " retire_reason TEXT)")
            connection.execute("INSERT INTO devices(id, code, division, qr_token, created_at, retired_at) VALUES "
                               "(7, 'OLD-1', '虚构事业部', 'tok-a', '2026-11-01T08:00:00+08:00', '2026-12-01T08:00:00+08:00')")
            connection.commit()
            database._rebuild_devices_table_if_old(connection)
            connection.execute(database._DEVICES_ACTIVE_CODE_INDEX)
            connection.execute("INSERT INTO devices(code, division, qr_token, created_at) VALUES "
                               "('OLD-1', '虚构事业部', 'tok-b', '2026-12-02T08:00:00+08:00')")   # 报废后复用编号
            connection.commit()
            rows = connection.execute("SELECT id, code, retired_at FROM devices ORDER BY id").fetchall()
            self.assertEqual([(row["id"], row["code"]) for row in rows], [(7, "OLD-1"), (8, "OLD-1")])
            with self.assertRaises(sqlite3.IntegrityError):    # 在用设备之间编号仍唯一
                connection.execute("INSERT INTO devices(code, division, qr_token, created_at) VALUES "
                                   "('OLD-1', '虚构事业部', 'tok-c', '2026-12-02T08:00:00+08:00')")
        finally:
            connection.close()

    def test_device_id_is_immutable_and_devices_cannot_be_deleted(self):
        device = self.new_device("IMMUT-01")
        for sql in ("UPDATE devices SET id=id+100000 WHERE id=?", "DELETE FROM devices WHERE id=?"):
            with self.assertRaises(sqlite3.DatabaseError):
                self.execute(sql, (device["id"],))
        self.assertTrue(self.query("SELECT 1 FROM devices WHERE id=?", (device["id"],)))

    def test_restore_retired_device_reissues_token(self):
        device = self.new_device("REST-01")
        self.retire(device)
        retired = self.device(device["id"])
        staff = self.client_as("staff_jj", "staff123")
        self.assertEqual(self.post(staff, f"/devices/{device['id']}/restore", {"reason": "x"}).status_code, 403)
        admin = self.client_as("admin", "admin123")
        page = self.post(admin, f"/devices/{device['id']}/restore", {"reason": "误停用（虚构）"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("已恢复在用", page)
        restored = self.device(device["id"])
        self.assertIsNone(restored["retired_at"])
        self.assertNotIn(restored["qr_token"], (device["qr_token"], retired["qr_token"]))   # 新令牌，不复用
        self.assertTrue(self.query("SELECT 1 FROM qr_token_history WHERE device_id=? AND issue_note='停用恢复重发' "
                                   "AND revoked_at IS NULL", (device["id"],)))
        record = self.query("SELECT * FROM device_restorations WHERE device_id=?", (device["id"],))[0]
        self.assertEqual((record["reason"], record["previous_retire_reason"]), ("误停用（虚构）", "报废（虚构）"))
        from main.device_registry import device_status_on
        connection = database.connect()
        try:
            self.assertEqual(device_status_on(connection, device["id"], factory_now().date()), "在用")
        finally:
            connection.close()


# ---------------------------------------------------------------- 第 6 条：铭牌损毁豁免期

class PlateWaiverTests(GovernanceTestBase):
    def flags_of(self, device):
        return [row["kind"] for row in self.query("SELECT kind FROM flags WHERE device_id=? ORDER BY id", (device["id"],))]

    def test_unreadable_plate_is_a_hint_during_waiver_but_wrong_device_still_flagged(self):
        device = self.new_device("PW-01")
        day = base.MainFlowTests.yesterday - timedelta(days=2)
        with mock.patch("main.ferry_import.read_plate_code", return_value=""):       # OCR 读不清
            self.deliver("PW-01", day, "early", self.at(day, "09:00:00"), plate=base.photo_bytes(211))
        self.assertEqual(self.flags_of(device), ["铭牌编号读不清"])
        self.assertEqual(self.query("SELECT risk FROM flags WHERE device_id=?", (device["id"],))[0]["risk"], "low")

        staff = self.client_as("staff_jj", "staff123")
        page = self.post(staff, f"/devices/{device['id']}/plate-waiver", {"days": "8", "reason": "x"},
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("1–7 天", page)                       # 上限 7 天
        self.post(staff, f"/devices/{device['id']}/plate-waiver", {"days": "7", "reason": "铭牌油污（虚构）"})
        waiver = self.query("SELECT * FROM plate_waivers WHERE device_id=?", (device["id"],))[0]
        now = factory_now()
        with mock.patch("main.ferry_import.read_plate_code", return_value=""):
            self.deliver("PW-01", now.date(), shift_of(now)[1], now, plate=base.photo_bytes(212))
        self.assertEqual(self.flags_of(device), ["铭牌编号读不清"])   # 豁免期内不再标红
        hint = self.query("SELECT plate_hint FROM submissions WHERE device_id=? AND plate_hint IS NOT NULL",
                          (device["id"],))
        self.assertTrue(hint and "豁免" in hint[0]["plate_hint"])
        later = now + timedelta(minutes=1)
        with mock.patch("main.ferry_import.read_plate_code", return_value="101-99"):  # 读出别的设备：照常标红
            self.deliver("PW-01", later.date(), shift_of(later)[1], later, plate=base.photo_bytes(213),
                         device_id=device["id"])
        self.assertIn("铭牌编号与本设备不符", self.flags_of(device))
        # 到期自动恢复：到点即失效，后台补记留痕
        connection = database.connect()
        try:
            expired = now + timedelta(days=7, minutes=1)
            self.assertIsNone(plate_waivers.active_waiver(connection, device["id"], expired))
            self.assertEqual(plate_waivers.expire_due_waivers(connection, expired), 1)
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(self.query("SELECT end_kind FROM plate_waivers WHERE id=?", (waiver["id"],))[0]["end_kind"],
                         "到期自动恢复")


# ---------------------------------------------------------------- 第 8 条：纸电对账与试运行清库

class PilotTests(GovernanceTestBase):
    def paper(self, rows):
        workbook = Workbook()
        workbook.active.append(["设备编号", "日期", "班次", "纸表已填", "纸表异常项"])
        for row in rows:
            workbook.active.append(row)
        buffer = io.BytesIO()
        workbook.save(buffer)
        buffer.seek(0)
        return buffer

    def test_reconciliation_categories_and_report_audit(self):
        device = self.new_device("PILOT-01")
        self.execute("UPDATE devices SET pilot_tag='对账试点' WHERE id=?", (device["id"],))
        day = base.MainFlowTests.yesterday - timedelta(days=3)
        self.deliver("PILOT-01", day, "early", self.at(day, "09:00:00"), plate=base.photo_bytes(221))
        self.deliver("PILOT-01", day, "mid", self.at(day, "17:00:00"), plate=base.photo_bytes(222),
                     statuses={1: "abnormal"})
        abnormal_name = base.MainFlowTests.items[0]["name"]
        paper = self.paper([["PILOT-01", str(day), "早", "是", ""],              # 一致
                            ["PILOT-01", str(day), "中班", "是", ""],            # 系统有异常、纸表没写 → 异常项不一致
                            ["PILOT-01", str(day), "晚", "是", ""],              # 纸有电无
                            ["PILOT-99", str(day), "早", "是", ""]])             # 不在范围
        dept = self.client_as("dept", "dept123")
        page = self.post(dept, "/pilot", {"pilot_tag": "对账试点", "first_day": str(day), "last_day": str(day),
                                          "file": (paper, "纸表.xlsx")}, content_type="multipart/form-data",
                         follow_redirects=True).get_data(as_text=True)
        self.assertIn("PILOT-99", page)
        run = self.query("SELECT * FROM pilot_reconciliations ORDER BY id DESC LIMIT 1")[0]
        import json
        summary = json.loads(run["summary_json"])
        self.assertEqual((summary["一致·已填"], summary["异常项不一致"], summary["纸有电无"]), (1, 1, 1))
        rows = json.loads(run["rows_json"])
        mismatch = [row for row in rows if row["category"] == "异常项不一致"][0]
        self.assertEqual(mismatch["system_abnormal"], [abnormal_name])
        report = dept.get(f"/pilot/{run['id']}/report.xlsx")
        self.assertIn("考核以纸表为准", str(load_workbook(io.BytesIO(report.data)).active["B2"].value))
        self.assertTrue(self.query("SELECT 1 FROM export_audit WHERE kind='纸电对账报告导出' AND actor='dept'"))
        self.assertEqual(self.client_as("staff_jj", "staff123").get("/pilot").status_code, 403)

    def test_trial_purge_clears_records_keeps_device_and_append_only_logs(self):
        device = self.new_device("PURGE-01")
        day = base.MainFlowTests.yesterday - timedelta(days=4)
        self.deliver("PURGE-01", day, "early", self.at(day, "09:00:00"), plate=base.photo_bytes(231),
                     statuses={1: "abnormal"})
        self.assertTrue(self.query("SELECT 1 FROM abnormal_events WHERE device_id=?", (device["id"],)))
        audit_before = self.query("SELECT COUNT(*) AS n FROM audit_log")[0]["n"]
        self.assertEqual(trial_purge.main(["--devices", "PURGE-01", "--operator", "运维（虚构）"]), 2)   # 没确认词
        with mock.patch.dict(os.environ, {trial_purge.DISABLE_ENV: "1"}):
            self.assertEqual(trial_purge.main(["--devices", "PURGE-01", "--operator", "运维（虚构）",
                                               "--confirm", trial_purge.CONFIRM_WORD]), 2)
        self.assertTrue(self.query("SELECT 1 FROM submissions WHERE device_id=?", (device["id"],)))
        self.assertEqual(trial_purge.main(["--devices", "PURGE-01", "--operator", "运维（虚构）",
                                           "--confirm", trial_purge.CONFIRM_WORD]), 0)
        for table in ("submissions", "abnormal_events", "flags", "photo_files"):
            self.assertFalse(self.query(f"SELECT 1 FROM {table} WHERE device_id=?", (device["id"],)), table)
        self.assertTrue(self.query("SELECT 1 FROM devices WHERE id=?", (device["id"],)))      # 设备档案保留
        self.assertGreater(self.query("SELECT COUNT(*) AS n FROM audit_log")[0]["n"], audit_before)
        self.assertTrue(self.query("SELECT 1 FROM trial_purges WHERE executed_by='运维（虚构）'"))
        from main import fingerprint_store
        connection = fingerprint_store.connect()
        try:
            self.assertFalse(connection.execute("SELECT 1 FROM photo_fingerprints WHERE device_id=?",
                                                (device["id"],)).fetchall())
        finally:
            connection.close()


# ---------------------------------------------------------------- #10 待裁定项第 3 条：删项行政关闭

class ItemRemovalCloseTests(GovernanceTestBase):
    def test_admin_closes_event_on_removed_item_with_notification(self):
        connection = database.connect()
        try:
            template_id, _, _ = publish_template_version(connection, "虚构删项关闭模板", [item("保留项"), item("待删项")],
                                                         "测试", SOURCE_DIRECT)
            device_id, _ = create_or_update_device(connection, {"code": "RM-01", "name": "RM-01", "division": DIVISION,
                                                                "template_id": template_id}, "测试", factory_now().date())
            back = (factory_now() - timedelta(days=30)).isoformat(timespec="seconds")
            connection.execute("UPDATE devices SET created_at=? WHERE id=?", (back, device_id))
            connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=?",
                               (back[:10], back, device_id))
            template_items = connection.execute("SELECT * FROM template_items WHERE template_id=? ORDER BY seq",
                                                (template_id,)).fetchall()
            connection.commit()
        finally:
            connection.close()
        # 两项都报异常（真实导入开事件），再起草删掉「待删项」
        day = base.MainFlowTests.yesterday - timedelta(days=2)
        self.deliver("RM-01", day, "early", self.at(day, "09:00:00"), statuses={1: "abnormal", 2: "abnormal"},
                     items=template_items)
        kept, removed = template_items
        connection = database.connect()
        try:
            draft_id = create_draft(connection, "虚构删项关闭模板", [dict(item("保留项"), item_id=kept["id"])], "测试",
                                    "编辑现行版本", template_id=template_id)
            connection.commit()
            events = {row["item_name"]: row["id"] for row in connection.execute(
                "SELECT id, item_name FROM abnormal_events WHERE device_id=?", (device_id,))}
        finally:
            connection.close()
        admin = self.client_as("admin", "admin123")
        page = admin.get(f"/templates/drafts/{draft_id}").get_data(as_text=True)
        self.assertIn("因删项行政关闭", page)                # 打开核对页就列出挡发布的事件与三种处置
        refused = self.post(admin, f"/templates/drafts/{draft_id}/close-event",
                            {"event_id": str(events["保留项"]), "reason": "x"}, follow_redirects=True).get_data(as_text=True)
        self.assertIn("只能在这里关闭本草稿要删除的点检项上的事件", refused)
        self.post(admin, f"/templates/drafts/{draft_id}/close-event", {"event_id": str(events["待删项"]), "reason": ""})
        self.assertEqual(self.query("SELECT state FROM abnormal_events WHERE id=?", (events["待删项"],))[0]["state"], "open")
        self.post(admin, f"/templates/drafts/{draft_id}/close-event",
                  {"event_id": str(events["待删项"]), "reason": "该项随改版删除（虚构）"})
        event = self.query("SELECT * FROM abnormal_events WHERE id=?", (events["待删项"],))[0]
        self.assertEqual((event["state"], event["close_mode"], event["close_note"]),
                         ("closed", CLOSED_ON_ITEM_REMOVAL, "该项随改版删除（虚构）"))
        notice = self.query("SELECT * FROM notifications WHERE dedupe_key=?", (f"item-removal-close:{event['id']}",))[0]
        self.assertEqual(notice["division"], DIVISION)
        self.assertIn("不是现场恢复确认", notice["detail"])
        self.assertIn("RM-01 异常事件因删项被行政关闭", self.client_as("staff_jj", "staff123").get("/notifications")
                      .get_data(as_text=True))                  # 所属事业部设备员看得到
        self.assertNotIn("RM-01 异常事件因删项被行政关闭", self.client_as("staff_zp", "staff123").get("/notifications")
                         .get_data(as_text=True))               # 别的事业部看不到
        self.assertIn("RM-01 异常事件因删项被行政关闭", self.client_as("dept", "dept123").get("/notifications")
                      .get_data(as_text=True))                  # 设备部门看全部
        # 重算事件链：行政关闭作为人工关闭保留，不会被重放「复活」
        connection = database.connect()
        try:
            rebuild_item_events(connection, device_id, event["item_id"], event["item_name"])
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(self.query("SELECT state FROM abnormal_events WHERE id=?", (events["待删项"],))[0]["state"],
                         "closed")


if __name__ == "__main__":
    unittest.main()
