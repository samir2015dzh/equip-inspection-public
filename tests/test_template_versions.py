# -*- coding: utf-8 -*-
"""工单 #10 测试：模板版本化与月度矩阵版式。

覆盖：
  - 判定口径（第 5 条）：正常范围解析显式记开闭（默认闭区间含边界；方括号/圆括号、≤ ＜ ≥ ＞、不大于、± 等写法），
    超限判定按开闭，文字项不从文字判异常；Excel 解析带出开闭、必填与范围原文；
  - 版本化（第 1 条）：每次发布生成新版本（版本号、发布人、时刻、快照、变更摘要），同名项与改名项沿用编号，
    核对期间他人已发布则拒绝；历史版本页只读可查；设备换绑模板留痕；
  - 固化（第 2 条）：记录固化所用版本与逐项当时的标准/阈值/判定依据；模板放宽上限后历史记录不变色；
    采集端带来的版本号优先；后台更正按原记录固化的阈值重判；
  - 矩阵（第 3 条）：行取点检月内涉及过的点检项并集，未生效的格子灰显「当时无此项」；三种版式都能渲染与导出；
  - 删项护栏（第 4 条）：要删的项上有未关闭异常事件时拒绝发布并列出；迁移到保留项或人工关闭后才能发布；
  - 核对编辑页（第 6 条）：上传只成草稿不生效，页面带手机预览，可改填法/开闭/必填/排序后发布，配置包带版本号与开闭；
  - 旧库升级补登 v1、设备首绑与记录固化。

与 tests/test_main_flows.py 共用测试数据目录与种子数据（借它的夹具与辅助方法），本文件只用自己新建的模板与设备。
按文件名排序本文件在 test_readonly_api 之后运行（那边收尾时已删掉数据目录），所以这里开头按需重建、结尾删除。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import base64
import io
import json
import os
import shutil
import stat
import unittest
from datetime import datetime, timedelta

from tests import test_main_flows as base   # 先导入它：它负责在导入业务模块前设好测试用环境变量

from openpyxl import Workbook, load_workbook  # noqa: E402

from common.business_calendar import FACTORY_TIMEZONE, factory_now, previous_inspection_month, shift_of  # noqa: E402
from common.excel_import import parse_template  # noqa: E402
from common.ferry_package import KIND_CONFIG, KIND_SUBMISSION, build_package, list_ready_packages, open_package, \
    write_package_atomically  # noqa: E402
from common.item_rules import judge_status, parse_normal_range, range_text, value_out_of_range  # noqa: E402
from main import database  # noqa: E402
from main.abnormal_events import CLOSED_BY_STAFF, close_manually, rebuild_item_events  # noqa: E402
from main.corrections import apply_correction  # noqa: E402
from main.device_registry import create_or_update_device  # noqa: E402
from main.ferry_import import import_inbox  # noqa: E402
from main.reporting import (LAYOUT_JOINED, LAYOUT_PER_SHIFT, LAYOUT_SUB_COLUMNS, MARK_NOT_IN_TEMPLATE,  # noqa: E402
                            build_device_matrix, matrix_tables, write_matrix_sheet)
from main.template_versions import (SOURCE_DIRECT, VERSIONING_EPOCH, DraftProblem, TemplateChangeBlocked,  # noqa: E402
                                    backfill_versioning, create_draft, draft_from_current, load_draft, publish_draft,
                                    publish_template_version, save_draft_items)

DIVISION = "精密加工事业部"   # 样例数据里的虚构事业部（staff_jj 管这个事业部）


def _remove_readonly(function, path, _error):
    """原图归档文件是只读的（工单 #2），Windows 上 rmtree 删不掉只读文件：先去掉只读再删。"""
    os.chmod(path, stat.S_IWRITE)
    function(path)


def tearDownModule():
    shutil.rmtree(base.TEST_DIR, onexc=_remove_readonly)


def item(name, fill_kind="check", low=None, high=None, unit="", **extra):
    return {"part": "测试部位", "name": name, "standard": f"{name}标准", "method": "目视", "fill_kind": fill_kind,
            "range_low": low, "range_high": high, "range_unit": unit, **extra}


def excel_bytes(rows, headers=("点检部位", "点检项目", "点检标准", "点检方法", "正常范围", "填法", "必填"),
                title="虚构液压站点检表"):
    workbook = Workbook()
    sheet = workbook.active
    sheet.append([title])
    sheet.append(list(headers))
    for row in rows:
        sheet.append(list(row))
    buffer = io.BytesIO()
    workbook.save(buffer)
    buffer.seek(0)
    return buffer


class ItemRuleTests(unittest.TestCase):
    """第 5 条：范围解析与判定口径（纯函数，不碰数据库）。"""

    def test_parse_ranges_with_explicit_open_closed(self):
        closed = parse_normal_range("0.4–0.6 MPa")
        self.assertEqual((closed["range_low"], closed["range_high"], closed["low_inclusive"], closed["high_inclusive"],
                          closed["range_unit"]), (0.4, 0.6, True, True, "MPa"))     # 只写区间：默认闭区间
        half = parse_normal_range("(0.4, 0.6] MPa")
        self.assertEqual((half["low_inclusive"], half["high_inclusive"]), (False, True))
        full_width = parse_normal_range("［15，40）℃")
        self.assertEqual((full_width["range_low"], full_width["range_high"], full_width["high_inclusive"]), (15, 40, False))
        self.assertEqual((parse_normal_range("≤ 80 ℃")["range_low"], parse_normal_range("≤ 80 ℃")["range_high"]), (None, 80))
        self.assertFalse(parse_normal_range("< 80")["high_inclusive"])
        self.assertTrue(parse_normal_range("不大于 3 mm")["high_inclusive"])          # 「不大于」不能被「大于」抢先
        self.assertEqual(parse_normal_range("不大于 3 mm")["range_high"], 3)
        self.assertFalse(parse_normal_range("大于 0.2")["low_inclusive"])
        tolerance = parse_normal_range("50±2 ℃")
        self.assertEqual((tolerance["range_low"], tolerance["range_high"]), (48, 52))
        negative = parse_normal_range("-5-5")
        self.assertEqual((negative["range_low"], negative["range_high"]), (-5, 5))
        swapped = parse_normal_range("(0.6, 0.4]")                                 # 笔误颠倒：边界与开闭一起对调
        self.assertEqual((swapped["range_low"], swapped["low_inclusive"], swapped["high_inclusive"]), (0.4, True, False))
        self.assertIsNone(parse_normal_range("油位在刻度线之间"))

    def test_out_of_range_respects_boundaries(self):
        rule = {"fill_kind": "numeric", **parse_normal_range("0.4–0.6")}
        self.assertFalse(value_out_of_range(rule, "0.4"))     # 闭区间含边界值
        self.assertFalse(value_out_of_range(rule, "0.6"))
        self.assertTrue(value_out_of_range(rule, "0.61"))
        self.assertTrue(value_out_of_range(rule, "6"))        # 小数点漏了
        rule = {"fill_kind": "numeric", **parse_normal_range("(0.4,0.6)")}
        self.assertTrue(value_out_of_range(rule, "0.4"))      # 开区间不含边界
        self.assertTrue(value_out_of_range(rule, "0.6"))
        self.assertIsNone(value_out_of_range(rule, "看不清"))   # 不是数字：不自动判定
        self.assertIsNone(value_out_of_range(rule, ""))
        self.assertEqual(range_text(rule), "0.4 < 值 < 0.6")
        self.assertEqual(range_text({"fill_kind": "numeric", **parse_normal_range("≤80 ℃")}), "值 ≤ 80 ℃")

    def test_text_items_are_never_judged_from_text(self):
        text_item = {"fill_kind": "text", "range_low": None, "range_high": None}
        self.assertEqual(judge_status(text_item, "normal", "有异响、漏油、超限")[0], "normal")
        self.assertEqual(judge_status(text_item, "abnormal", "一切正常")[0], "abnormal")
        status, basis = judge_status({"fill_kind": "numeric", **parse_normal_range("0.4–0.6 MPa")}, "normal", "0.72")
        self.assertEqual(status, "abnormal")
        self.assertIn("超出正常范围", basis)

    def test_excel_parse_carries_inclusive_required_and_source(self):
        name, items = parse_template(excel_bytes([
            ("液压", "系统油压", "读表", "仪表", "(0.4,0.6] MPa", "", "是"),
            ("液压", "油温", "读表", "温度计", "≤ 55 ℃", "", ""),
            ("外观", "渗漏情况", "无渗漏", "目视", "", "文字", ""),
        ]))
        self.assertEqual(name, "虚构液压站点检表")
        pressure, temperature, leak = items
        self.assertEqual((pressure["fill_kind"], pressure["low_inclusive"], pressure["high_inclusive"], pressure["required"],
                          pressure["range_source"]), ("numeric", False, True, True, "(0.4,0.6] MPa"))
        self.assertEqual((temperature["range_low"], temperature["range_high"]), (None, 55))
        self.assertEqual((leak["fill_kind"], leak["range_low"], leak["required"]), ("text", None, False))


class TemplateVersionTests(base._PipelineHelpers, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not getattr(base.MainFlowTests, "items", None) or not os.path.exists(database.PATHS.database_file):
            base.MainFlowTests.setUpClass()
        cls.app = base.MainFlowTests.app

    client_as = base.MainFlowTests.client_as
    post = base.MainFlowTests.post

    # ---- 辅助

    def execute(self, sql, args=()):
        connection = database.connect()
        try:
            cursor = connection.execute(sql, args)
            connection.commit()
            return cursor
        finally:
            connection.close()

    def publish(self, name, items, effective_at=None):
        """直接发布一版（不经核对页）；effective_at 给了就把生效时刻挪到那时（模拟「当时」发布）。返回 (模板 id, 版本号)。"""
        connection = database.connect()
        try:
            template_id, version_no, _ = publish_template_version(connection, name, items, "测试", SOURCE_DIRECT)
            if effective_at is not None:
                connection.execute("UPDATE template_versions SET effective_at=? WHERE template_id=? AND version_no=?",
                                   (effective_at.isoformat(), template_id, version_no))
            connection.commit()
            return template_id, version_no
        finally:
            connection.close()

    def item_ids(self, template_id):
        return {row["name"]: row["id"] for row in self.query("SELECT id, name FROM template_items WHERE template_id=?",
                                                                (template_id,))}

    def make_device(self, code, template_id, days_back=70):
        connection = database.connect()
        try:
            device_id, _ = create_or_update_device(connection, {"code": code, "name": code, "division": DIVISION,
                                                                "template_id": template_id}, "测试", factory_now().date())
            back = (factory_now() - timedelta(days=days_back)).isoformat(timespec="seconds")
            connection.execute("UPDATE devices SET created_at=? WHERE id=?", (back, device_id))
            connection.execute("UPDATE device_shift_plans SET effective_date=?, changed_at=? WHERE device_id=?",
                               (back[:10], back, device_id))
            connection.execute("UPDATE device_template_bindings SET changed_at=? WHERE device_id=?", (back, device_id))
            connection.commit()
            return connection.execute("SELECT * FROM devices WHERE id=?", (device_id,)).fetchone()
        finally:
            connection.close()

    def submit(self, code, day, shift_key, received_at, results, version=1, **extra):
        """伪造一份采集端提交并导入。results：{点检项编号: (状态, 数值)}。返回新记录行。"""
        payload = {"device_code": code, "biz_date": str(day), "shift_key": shift_key, "version": version,
                   "signer": "测试员", "received_at": received_at.isoformat(), "edit_reason": "", "discovered_at": "",
                   "form_opened_at": received_at.isoformat(),
                   "plate_photo": {"data_b64": base64.b64encode(base.photo_bytes(day.toordinal() % 200)).decode(),
                                   "ext": "jpg"},
                   "results": [{"item_id": item_id, "item_name": "", "status": status, "value": value, "note": ""}
                               for item_id, (status, value) in results.items()], **extra}
        _, filename, data = build_package(KIND_SUBMISSION, payload, "test-passphrase")
        write_package_atomically(os.environ["FERRY_INBOX"], filename, data)
        import_inbox()
        return self.query("SELECT s.* FROM submissions s JOIN devices d ON d.id=s.device_id WHERE d.code=? AND "
                          "s.biz_date=? AND s.shift_key=? ORDER BY s.id DESC LIMIT 1", (code, str(day), shift_key))[0]

    def items_of(self, submission_id):
        return {row["item_id"]: row for row in self.query("SELECT * FROM submission_items WHERE submission_id=?",
                                                          (submission_id,))}

    @staticmethod
    def moment(day, clock):
        return datetime.fromisoformat(f"{day}T{clock}").replace(tzinfo=FACTORY_TIMEZONE)

    def draft_form(self, items, action):
        form = {"row_count": str(len(items)), "action": action}
        for index, entry in enumerate(items):
            prefix = f"r{index}_"
            form.update({prefix + "order": str(index + 1), prefix + "item_id": str(entry.get("item_id") or ""),
                         prefix + "part": entry.get("part", ""), prefix + "name": entry["name"],
                         prefix + "standard": entry.get("standard", ""), prefix + "method": entry.get("method", ""),
                         prefix + "fill_kind": entry["fill_kind"],
                         prefix + "range_low": "" if entry.get("range_low") is None else str(entry["range_low"]),
                         prefix + "range_high": "" if entry.get("range_high") is None else str(entry["range_high"]),
                         prefix + "range_unit": entry.get("range_unit", "")})
            for flag in ("low_inclusive", "high_inclusive", "required"):
                if entry.get(flag, flag != "required"):
                    form[prefix + flag] = "1"
        return form

    def latest_config(self):
        outbox = os.environ["CONFIG_OUTBOX"]
        name = sorted(list_ready_packages(outbox))[-1]
        with open(os.path.join(outbox, name), "rb") as handle:
            header, payload = open_package(name, handle.read(), "test-passphrase")
        self.assertEqual(header["kind"], KIND_CONFIG)
        return payload

    # ---- 第 1、2 条：版本化与固化

    def test_records_freeze_version_and_thresholds_without_recompute(self):
        today = factory_now().date()
        template_id, _ = self.publish("版本固化测试表", [item("外观清洁"), item("主油压", "numeric", 0.4, 0.6, "MPa")],
                                      effective_at=factory_now() - timedelta(days=60))
        ids = self.item_ids(template_id)
        self.make_device("TV-FRZ", template_id)
        old_day = today - timedelta(days=9)
        old = self.submit("TV-FRZ", old_day, "early", self.moment(old_day, "09:00:00"),
                          {ids["外观清洁"]: ("normal", ""), ids["主油压"]: ("normal", "0.7")})
        frozen = self.items_of(old["id"])[ids["主油压"]]
        self.assertEqual((old["template_id"], old["template_version"]), (template_id, 1))
        self.assertEqual((frozen["status"], frozen["range_high"], frozen["fill_kind"]), ("abnormal", 0.6, "numeric"))
        self.assertIn("超出正常范围", frozen["judge_basis"])

        # 5 天前把上限放宽到 0.8：之后的记录按 v2，之前的记录一个字都不变
        _, version_no = self.publish("版本固化测试表", [item("外观清洁"), item("主油压", "numeric", 0.4, 0.8, "MPa")],
                                     effective_at=factory_now() - timedelta(days=5))
        self.assertEqual(version_no, 2)
        self.assertEqual(self.item_ids(template_id)["主油压"], ids["主油压"])      # 同名项沿用编号
        new_day = today - timedelta(days=2)
        new = self.submit("TV-FRZ", new_day, "early", self.moment(new_day, "09:00:00"),
                          {ids["外观清洁"]: ("normal", ""), ids["主油压"]: ("normal", "0.7")})
        self.assertEqual(new["template_version"], 2)
        self.assertEqual(self.items_of(new["id"])[ids["主油压"]]["status"], "normal")
        again = self.items_of(old["id"])[ids["主油压"]]
        self.assertEqual((again["status"], again["range_high"]), ("abnormal", 0.6))   # 历史记录不变色

        # 采集端带来的版本号优先：同一天（v2 生效后）收到、但表单是按 v1 填的 → 按 v1 判
        stamped = self.submit("TV-FRZ", new_day, "mid", self.moment(new_day, "17:00:00"),
                              {ids["外观清洁"]: ("normal", ""), ids["主油压"]: ("normal", "0.7")},
                              template_id=template_id, template_version=1)
        self.assertEqual(stamped["template_version"], 1)
        self.assertEqual(self.items_of(stamped["id"])[ids["主油压"]]["status"], "abnormal")

        # 后台更正：只改说明、数值不动 → 仍按原记录固化的 v1 阈值判异常，新版本沿用 v1
        connection = database.connect()
        try:
            submission = connection.execute("SELECT * FROM submissions WHERE id=?", (old["id"],)).fetchone()
            new_id = apply_correction(connection, submission, {ids["主油压"]: {"note": "补记：表针抖动"}},
                                      "补记说明", "测试设备员")
            connection.commit()
        finally:
            connection.close()
        corrected = self.query("SELECT * FROM submissions WHERE id=?", (new_id,))[0]
        self.assertEqual(corrected["template_version"], 1)
        corrected_item = self.items_of(new_id)[ids["主油压"]]
        self.assertEqual((corrected_item["status"], corrected_item["range_high"]), ("abnormal", 0.6))
        self.assertIn("v1", corrected_item["judge_basis"])

        # 记录详情页显示固化的版本与当时范围；历史版本页列出两版、只读
        admin = self.client_as("admin", "admin123")
        page = admin.get(f"/submissions/{old['id']}").get_data(as_text=True)
        self.assertIn("v1", page)
        self.assertIn("0.4 ≤ 值 ≤ 0.6 MPa", page)
        page = admin.get(f"/templates/{template_id}/versions").get_data(as_text=True)
        self.assertIn("v2", page)
        self.assertIn("改动「主油压」", page)
        self.assertEqual(self.post(admin, f"/templates/{template_id}/versions").status_code, 405)   # 历史版本没有写入口

    def test_rename_keeps_item_id_and_stale_draft_is_refused(self):
        template_id, _ = self.publish("改名测试表", [item("油位"), item("压力", "numeric", 1, 2)])
        ids = self.item_ids(template_id)
        connection = database.connect()
        try:
            first = draft_from_current(connection, template_id, "测试")
            second = draft_from_current(connection, template_id, "测试")
            _, items = load_draft(connection, first)
            items[0]["name"] = "润滑油油位"                     # 带着原编号改名：不算删项
            save_draft_items(connection, first, items)
            _, version_no, summary = publish_draft(connection, first, "测试")
            self.assertEqual(version_no, 2)
            self.assertIn("改名「油位」→「润滑油油位」", summary)
            with self.assertRaises(DraftProblem) as refused:   # 第二份草稿起草于 v1，核对期间别人已发布 v2
                publish_draft(connection, second, "测试")
            self.assertIn("已被发布成 v2", str(refused.exception))
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(self.item_ids(template_id)["润滑油油位"], ids["油位"])

    def test_device_template_rebinding_is_recorded(self):
        first, _ = self.publish("换绑测试表甲", [item("甲项")])
        second, _ = self.publish("换绑测试表乙", [item("乙项")])
        device = self.make_device("TV-BIND", first)
        connection = database.connect()
        try:
            create_or_update_device(connection, {"code": "TV-BIND", "division": DIVISION, "template_id": second},
                                    "测试设备员", factory_now().date())
            connection.commit()
        finally:
            connection.close()
        rows = self.query("SELECT * FROM device_template_bindings WHERE device_id=? ORDER BY id", (device["id"],))
        self.assertEqual([(row["template_id"], row["previous_template_id"]) for row in rows],
                         [(first, None), (second, first)])
        page = self.client_as("admin", "admin123").get(f"/devices/{device['id']}").get_data(as_text=True)
        self.assertIn("由「换绑测试表甲」换绑为「换绑测试表乙」", page)

    # ---- 第 3 条：矩阵并集与版式

    def test_matrix_rows_are_union_and_missing_items_greyed(self):
        month = previous_inspection_month(factory_now().date())
        template_id, _ = self.publish("矩阵并集测试表", [item("保留项"), item("旧项")],
                                      effective_at=factory_now() - timedelta(days=90))
        ids = self.item_ids(template_id)
        device = self.make_device("TV-MTX", template_id, days_back=90)
        day_a, day_b = month.first_day + timedelta(days=2), month.last_day - timedelta(days=2)
        switch = self.moment(month.first_day + timedelta(days=10), "12:00:00")
        self.submit("TV-MTX", day_a, "early", self.moment(day_a, "09:00:00"),
                    {ids["保留项"]: ("normal", ""), ids["旧项"]: ("abnormal", "")})
        self.submit("TV-MTX", day_a + timedelta(days=1), "early", self.moment(day_a + timedelta(days=1), "09:00:00"),
                    {ids["保留项"]: ("normal", ""), ids["旧项"]: ("normal", "")})   # 旧项恢复正常，事件关闭，才可删
        self.publish("矩阵并集测试表", [item("保留项"), item("新增项")], effective_at=switch)
        ids = self.item_ids(template_id)
        self.submit("TV-MTX", day_b, "early", self.moment(day_b, "09:00:00"),
                    {ids["保留项"]: ("normal", ""), ids["新增项"]: ("abnormal", "")})
        connection = database.connect()
        try:
            device = connection.execute("SELECT * FROM devices WHERE id=?", (device["id"],)).fetchone()
            matrix = build_device_matrix(connection, device, month, factory_now())
        finally:
            connection.close()
        rows = {row["item_name"]: row for row in matrix["rows"]}
        self.assertEqual(set(rows), {"保留项", "旧项", "新增项"})              # 点检月内涉及过的项并集
        index_a, index_b = (day_a - month.first_day).days, (day_b - month.first_day).days
        self.assertEqual(rows["旧项"]["shifts"][(index_a, "early")]["text"], "✗")
        self.assertEqual(rows["旧项"]["shifts"][(index_b, "early")]["text"], MARK_NOT_IN_TEMPLATE)
        self.assertEqual(rows["旧项"]["shifts"][(index_b, "early")]["style"], "grey")
        self.assertEqual(rows["新增项"]["shifts"][(index_a, "early")]["title"], "当时无此项")
        self.assertEqual(rows["新增项"]["shifts"][(index_b, "early")]["text"], "✗")
        self.assertEqual(rows["新增项"]["shifts"][(index_a, "night")]["text"], MARK_NOT_IN_TEMPLATE)  # 没记录也按当时版本
        self.assertIn("v1", matrix["versions_note"])
        self.assertIn("v2", matrix["versions_note"])

        tables = matrix_tables(matrix, LAYOUT_SUB_COLUMNS)
        self.assertEqual(len(tables), 1)
        self.assertEqual([group["keys"] for group in tables[0]["groups"]][0], ["early", "mid", "night"])
        self.assertEqual(len(tables[0]["rows"][0]["cells"]), 3 * len(matrix["days"]))
        self.assertEqual(len(matrix_tables(matrix, LAYOUT_PER_SHIFT)), 3)
        self.assertEqual(len(matrix_tables(matrix, LAYOUT_JOINED)[0]["rows"][0]["cells"]), len(matrix["days"]))
        for layout, sheet_count in ((LAYOUT_SUB_COLUMNS, 1), (LAYOUT_PER_SHIFT, 3), (LAYOUT_JOINED, 1)):
            workbook = Workbook()
            workbook.remove(workbook.active)
            self.assertEqual(len(write_matrix_sheet(workbook, matrix, layout)), sheet_count)
        buffer = io.BytesIO()
        workbook = Workbook()
        workbook.remove(workbook.active)
        write_matrix_sheet(workbook, matrix, LAYOUT_SUB_COLUMNS)
        workbook.save(buffer)
        sheet = load_workbook(io.BytesIO(buffer.getvalue())).worksheets[0]
        self.assertEqual([sheet.cell(row=5, column=column).value for column in (2, 3, 4)], ["早", "中", "晚"])
        self.assertTrue(any("B4:D4" == str(merged) for merged in sheet.merged_cells.ranges))   # 日期跨 3 子列合并

        admin = self.client_as("admin", "admin123")
        anchor = month.first_day + timedelta(days=5)
        page = admin.get(f"/matrix?device={device['id']}&date={anchor}").get_data(as_text=True)
        self.assertIn("每天 3 子列（早/中/晚）", page)
        self.assertIn('class="cell-grey"', page)
        self.assertIn('title="当时无此项"', page)
        page = admin.get(f"/matrix?device={device['id']}&date={anchor}&layout=per_shift").get_data(as_text=True)
        self.assertIn("晚班表", page)
        export = admin.get(f"/matrix/export?date={anchor}&layout=per_shift")
        self.assertEqual(export.status_code, 200)
        self.assertTrue(any(name.endswith("早班") for name in load_workbook(io.BytesIO(export.data)).sheetnames))

    # ---- 第 4 条：删项护栏

    def test_removing_item_with_open_event_is_blocked_until_migrated(self):
        template_id, _ = self.publish("删项护栏测试表", [item("待删项"), item("接收项"), item("无关项")])
        ids = self.item_ids(template_id)
        device = self.make_device("TV-DEL", template_id)
        day = factory_now().date() - timedelta(days=3)
        self.submit("TV-DEL", day, "early", self.moment(day, "09:00:00"),
                    {ids["待删项"]: ("abnormal", ""), ids["接收项"]: ("normal", ""), ids["无关项"]: ("normal", "")})
        event = self.query("SELECT * FROM abnormal_events WHERE device_id=? AND state='open'", (device["id"],))[0]
        self.execute("UPDATE abnormal_events SET erp_no='WX-DEMO-001' WHERE id=?", (event["id"],))
        with self.assertRaises(TemplateChangeBlocked) as blocked:
            connection = database.connect()
            try:
                publish_template_version(connection, "删项护栏测试表", [item("接收项"), item("无关项")], "测试", SOURCE_DIRECT)
            finally:
                connection.rollback()
                connection.close()
        self.assertEqual([row["id"] for row in blocked.exception.events], [event["id"]])
        self.assertEqual(self.query("SELECT current_version FROM templates WHERE id=?", (template_id,))[0][0], 1)

        # 网页：核对页发布被拦下（409），列出事件；迁移到保留项后再发布成功
        admin = self.client_as("admin", "admin123")
        connection = database.connect()
        try:
            draft_id = draft_from_current(connection, template_id, "admin")
            connection.commit()
            _, items = load_draft(connection, draft_id)
        finally:
            connection.close()
        kept = [entry for entry in items if entry["name"] != "待删项"]
        response = self.post(admin, f"/templates/drafts/{draft_id}", self.draft_form(kept, "publish"))
        self.assertEqual(response.status_code, 409)
        page = response.get_data(as_text=True)
        self.assertIn("发布被拦下", page)
        self.assertIn("TV-DEL", page)
        refused = self.post(admin, f"/templates/drafts/{draft_id}/migrate-event",
                            {"event_id": event["id"], "to_item_id": ids["接收项"], "reason": ""}, follow_redirects=True)
        self.assertIn("请填写迁移原因", refused.get_data(as_text=True))
        self.post(admin, f"/templates/drafts/{draft_id}/migrate-event",
                  {"event_id": event["id"], "to_item_id": ids["接收项"], "reason": "两项合并为一项"})
        # 原事件留档不计；接收项上的接续事件：开始时刻不变（时长不断开）、ERP 单号带过去、仍打开——
        # 同一班接收项自己填的「正常」不会把它关掉（迁移前两项是分开点检的）
        self.assertEqual(self.query("SELECT state FROM abnormal_events WHERE id=?", (event["id"],))[0][0], "retracted")
        successor = self.query("SELECT * FROM abnormal_events WHERE device_id=? AND item_id=? AND state='open'",
                               (device["id"], ids["接收项"]))
        self.assertEqual(len(successor), 1)
        successor = successor[0]
        self.assertEqual((successor["opened_at"], successor["erp_no"]), (event["opened_at"], "WX-DEMO-001"))
        self.assertEqual(len(self.query("SELECT * FROM item_event_migrations WHERE device_id=?", (device["id"],))), 1)
        response = self.post(admin, f"/templates/drafts/{draft_id}", self.draft_form(kept, "publish"),
                             follow_redirects=True)
        self.assertIn("已发布为 v2", response.get_data(as_text=True))
        self.assertEqual(self.query("SELECT active FROM template_items WHERE id=?", (ids["待删项"],))[0][0], 0)
        # 迁走的原项不再单独重算（不会把事件撤销）；目标项重算后事件仍在、仍打开
        connection = database.connect()
        try:
            rebuild_item_events(connection, device["id"], ids["待删项"], "待删项")
            rebuild_item_events(connection, device["id"], ids["接收项"], "接收项")
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(self.query("SELECT state FROM abnormal_events WHERE id=?", (successor["id"],))[0][0], "open")
        self.assertEqual(self.query("SELECT state FROM abnormal_events WHERE id=?", (event["id"],))[0][0], "retracted")
        # 迁移之后接收项点检恢复正常 → 接续事件关闭，时长从原事件开始算
        later = factory_now() + timedelta(minutes=5)
        later_day, later_shift = shift_of(later)          # 落在所属班次之内：观察时刻就是收到时刻（晚于迁移）
        self.submit("TV-DEL", later_day, later_shift, later, {ids["接收项"]: ("normal", ""), ids["无关项"]: ("normal", "")})
        closed = self.query("SELECT * FROM abnormal_events WHERE id=?", (successor["id"],))[0]
        self.assertEqual((closed["state"], closed["opened_at"]), ("closed", event["opened_at"]))

    def test_removing_item_after_manual_close_is_allowed(self):
        template_id, _ = self.publish("人工关闭后删项表", [item("将删项"), item("留下项")])
        ids = self.item_ids(template_id)
        device = self.make_device("TV-CLS", template_id)
        day = factory_now().date() - timedelta(days=3)
        self.submit("TV-CLS", day, "early", self.moment(day, "09:00:00"),
                    {ids["将删项"]: ("abnormal", ""), ids["留下项"]: ("normal", "")})
        connection = database.connect()
        try:
            event = connection.execute("SELECT * FROM abnormal_events WHERE device_id=? AND state='open'",
                                       (device["id"],)).fetchone()
            close_manually(connection, event, CLOSED_BY_STAFF, "测试设备员", "删项前确认已修复")
            _, version_no, summary = publish_template_version(connection, "人工关闭后删项表", [item("留下项")], "测试",
                                                              SOURCE_DIRECT)
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(version_no, 2)
        self.assertIn("删除「将删项」", summary)

    # ---- 第 6 条：Excel 导入先进核对编辑页

    def test_excel_upload_goes_to_review_page_before_publishing(self):
        admin = self.client_as("admin", "admin123")
        upload = excel_bytes([("液压", "系统油压", "读表", "仪表", "(0.4,0.6] MPa", "", ""),
                              ("外观", "渗漏情况", "无渗漏", "目视", "", "文字", ""),
                              ("液压", "油温", "读表", "温度计", "15–55 ℃", "", "")], title="虚构核对页测试点检表")
        response = admin.post("/templates", data={"file": (upload, "check.xlsx"), "csrf_token": "test-csrf"},
                              content_type="multipart/form-data", follow_redirects=True)
        page = response.get_data(as_text=True)
        self.assertIn("尚未生效", page)
        self.assertIn('id="phone-preview"', page)
        self.assertIn("(0.4,0.6] MPa", page)                                   # 范围原文对照显示
        self.assertFalse(self.query("SELECT 1 FROM templates WHERE name='虚构核对页测试点检表'"))   # 没发布前不生效
        draft = self.query("SELECT * FROM template_drafts WHERE template_name='虚构核对页测试点检表'")[0]
        items = json.loads(draft["items_json"])
        self.assertFalse(items[0]["low_inclusive"])

        # 核对时改：油压上限也不含边界、设必填；油温改成文字项（解析错了当场改）；排序调换
        items[0].update({"high_inclusive": False, "required": True})
        items[2].update({"fill_kind": "text"})
        edited = [items[2], items[0], items[1]]
        self.post(admin, f"/templates/drafts/{draft['id']}", self.draft_form(edited, "save"))
        self.assertFalse(self.query("SELECT 1 FROM templates WHERE name='虚构核对页测试点检表'"))   # 保存仍不生效
        self.assertEqual(self.post(self.client_as("staff_jj", "staff123"), f"/templates/drafts/{draft['id']}",
                                   self.draft_form(edited, "publish")).status_code, 403)     # 发布归管理员
        response = self.post(admin, f"/templates/drafts/{draft['id']}", self.draft_form(edited, "publish"),
                             follow_redirects=True)
        self.assertIn("已发布为 v1", response.get_data(as_text=True))
        rows = self.query("SELECT t.* FROM template_items t JOIN templates p ON p.id=t.template_id "
                          "WHERE p.name='虚构核对页测试点检表' ORDER BY t.seq")
        self.assertEqual([row["name"] for row in rows], ["油温", "系统油压", "渗漏情况"])
        self.assertEqual((rows[0]["fill_kind"], rows[0]["range_low"]), ("text", None))
        self.assertEqual((rows[1]["low_inclusive"], rows[1]["high_inclusive"], rows[1]["required"]), (0, 0, 1))
        config = self.latest_config()
        template = next(t for t in config["templates"] if t["name"] == "虚构核对页测试点检表")
        self.assertEqual(template["version"], 1)
        pressure = next(entry for entry in template["items"] if entry["name"] == "系统油压")
        self.assertEqual((pressure["low_inclusive"], pressure["high_inclusive"], pressure["required"]), (0, 0, 1))

        # 同名模板再导入：挂到已有模板上，同名项显示「沿用」，发布后为 v2、编号不变
        upload = excel_bytes([("液压", "系统油压", "读表", "仪表", "0.4–0.7 MPa", "", "")], title="虚构核对页测试点检表")
        page = admin.post("/templates", data={"file": (upload, "check.xlsx"), "csrf_token": "test-csrf"},
                          content_type="multipart/form-data", follow_redirects=True).get_data(as_text=True)
        self.assertIn("沿用", page)
        self.assertIn("发布后将删除（停用）2 个现有点检项", page)
        draft = self.query("SELECT * FROM template_drafts WHERE template_name='虚构核对页测试点检表' ORDER BY id DESC")[0]
        self.assertEqual(json.loads(draft["items_json"])[0]["item_id"], rows[1]["id"])

    def test_bad_draft_is_refused_with_reason(self):
        connection = database.connect()
        try:
            draft_id = create_draft(connection, "坏草稿测试表", [item("甲", "numeric", 5, 1)], "测试", "Excel 导入")
            with self.assertRaises(DraftProblem) as refused:
                publish_draft(connection, draft_id, "测试")
            self.assertIn("下限大于上限", str(refused.exception))
            connection.rollback()
        finally:
            connection.close()

    # ---- 旧库升级

    def test_backfill_for_database_from_before_versioning(self):
        connection = database.connect()
        try:
            template_id = connection.execute("INSERT INTO templates(name, imported_at) VALUES ('旧库模板', ?)",
                                             (database.now_text(),)).lastrowid
            item_id = connection.execute(
                "INSERT INTO template_items(template_id, seq, name, fill_kind, range_low, range_high, range_unit)"
                " VALUES (?, 1, '旧库油压', 'numeric', 0.4, 0.6, 'MPa')", (template_id,)).lastrowid
            device_id = connection.execute(
                "INSERT INTO devices(code, name, division, template_id, qr_token, created_at) VALUES "
                "('TV-OLD', '旧库设备', ?, ?, 'old-db-token-for-tests', ?)",
                (DIVISION, template_id, (factory_now() - timedelta(days=40)).isoformat(timespec="seconds"))).lastrowid
            submission_id = connection.execute(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state,"
                " received_at, timing) VALUES ('old-db-record', ?, '2026-01-05', 'early', 1, 'current', ?, 'ontime')",
                (device_id, database.now_text())).lastrowid
            connection.execute("INSERT INTO submission_items(submission_id, item_id, item_name, status, value)"
                               " VALUES (?, ?, '旧库油压', 'abnormal', '0.7')", (submission_id, item_id))
            backfill_versioning(connection)
            backfill_versioning(connection)          # 重复执行不重复补登
            connection.commit()
        finally:
            connection.close()
        versions = self.query("SELECT * FROM template_versions WHERE template_id=?", (template_id,))
        self.assertEqual([(row["version_no"], row["effective_at"]) for row in versions], [(1, VERSIONING_EPOCH)])
        self.assertEqual(self.query("SELECT template_version FROM submissions WHERE id=?", (submission_id,))[0][0], 1)
        frozen = self.query("SELECT * FROM submission_items WHERE submission_id=?", (submission_id,))[0]
        self.assertEqual((frozen["status"], frozen["range_high"]), ("abnormal", 0.6))
        self.assertTrue(frozen["judge_basis"].startswith("旧库补登"))
        self.assertEqual(len(self.query("SELECT * FROM device_template_bindings WHERE device_id=?", (device_id,))), 1)


if __name__ == "__main__":
    unittest.main()
