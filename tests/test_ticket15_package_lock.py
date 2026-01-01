# -*- coding: utf-8 -*-
"""工单 #15 测试：修订版汇总包生成时不再长占主库写锁（源自 #13 普查报告 docs/concurrency-audit.md 第 1 条）。

改法：main/reporting.py generate_monthly_package 先读期后调整、生成工作簿并存盘，文件落盘之后才执行写语句，
写锁只占最后几条写语句的毫秒级，不随设备数与工作簿规模增长。这里逐条验：
  1. 存盘那一刻本连接没有开写事务，另一个连接能立即（锁等待 0 秒）拿到写锁；存盘之后才写库；
     版本号递增、期后调整记入本版、登记与审计留痕、说明页内容与改前口径一致；
  2. 生成到一半失败（存盘出错）：库里一条都没写、汇总包仍标待出修订版、不留 .part 残件；
  3. 生成期间新到的期后调整：不在本版文件里，就不记入本版，汇总包仍标待出修订版，下一版（v3）补上。

与 tests/test_main_flows.py 共用测试数据目录与夹具；按文件名排序本文件在 test_ticket12 之后运行（它收尾时已删掉
主系统数据目录），所以开头按需重建（GovernanceTestBase.setUpClass），结尾删除。
样例数据一律虚构（虚构设备「LOCK15-」起、虚构事业部）。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import os
import shutil
import sqlite3
import unittest
from unittest import mock

from tests import test_main_flows as base   # 先导入它：它负责在导入业务模块前设好测试用环境变量
from tests import test_ticket11_governance as gov

from openpyxl import Workbook, load_workbook  # noqa: E402

from common.business_calendar import factory_now, previous_inspection_month  # noqa: E402
from main import database  # noqa: E402
from main.month_closing import record_month_change  # noqa: E402
from main.reporting import generate_monthly_package  # noqa: E402


def tearDownModule():
    shutil.rmtree(base.TEST_DIR, onexc=gov._remove_readonly)


class PackageWriteLockTests(gov.GovernanceTestBase):
    """修订版汇总包：先存盘、后写库。"""

    def setUp(self):
        # 用三个点检月之前的那个月（早已封账，且不与其他测试文件用到的上一点检月冲突）
        month = previous_inspection_month(factory_now().date())
        for _ in range(2):
            month = previous_inspection_month(month.first_day)
        self.month = month
        self.new_device("LOCK15-01", days_back=150)
        self.execute("DELETE FROM monthly_packages WHERE month_label=?", (month.label,))
        self.execute("DELETE FROM monthly_package_files WHERE month_label=?", (month.label,))
        self.execute("DELETE FROM post_close_adjustments WHERE month_label=?", (month.label,))
        for name in os.listdir(database.PATHS.monthly_dir):
            if month.file_label in name:
                os.remove(os.path.join(database.PATHS.monthly_dir, name))
        connection = database.connect()
        try:
            self.v1_filename, version = generate_monthly_package(connection, month, "测试")
            connection.commit()
            self.assertEqual(version, 1)
            # 封账后发生的一件事（虚构），由它把汇总包标为待出修订版
            self.assertTrue(record_month_change(connection, month.last_day, "期后修订单", "LOCK15-01 测试用期后修订",
                                                "测试员甲"))
            connection.commit()
        finally:
            connection.close()

    def adjustments(self):
        return self.query("SELECT * FROM post_close_adjustments WHERE month_label=? ORDER BY id", (self.month.label,))

    def package_row(self):
        return self.query("SELECT * FROM monthly_packages WHERE month_label=?", (self.month.label,))[0]

    def adjustment_sheet_text(self, filename):
        workbook = load_workbook(os.path.join(database.PATHS.monthly_dir, filename))
        self.assertEqual(workbook.sheetnames[0], "期后调整说明")
        return [[cell.value for cell in row] for row in workbook["期后调整说明"].iter_rows()]

    def test_revision_saves_without_write_lock_then_writes(self):
        connection = database.connect()
        observed = {}
        real_save = Workbook.save

        def watching_save(workbook, target):
            # 存盘这一刻：本连接不在写事务里；另一个连接锁等待 0 秒也能立即拿到写锁（= 网页写请求不会被堵）
            observed["in_transaction"] = connection.in_transaction
            other = sqlite3.connect(database.PATHS.database_file, timeout=0, isolation_level=None)
            try:
                other.execute("BEGIN IMMEDIATE")
                other.execute("ROLLBACK")
                observed["other_writer_ok"] = True
            except sqlite3.OperationalError as error:
                observed["other_writer_ok"] = str(error)
            finally:
                other.close()
            return real_save(workbook, target)

        audit_sql = "SELECT COUNT(*) AS n FROM audit_log WHERE action='生成点检月汇总包' AND detail=?"
        audits_before = self.query(audit_sql, (f"{self.month.label} v2",))[0]["n"]
        try:
            with mock.patch.object(Workbook, "save", watching_save):
                filename, version = generate_monthly_package(connection, self.month, "测试员乙")
            # 写库段在存盘之后：此刻本连接已开写事务（尚未提交），由调用方提交
            self.assertTrue(connection.in_transaction)
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(observed, {"in_transaction": False, "other_writer_ok": True})
        # 行为口径不变：版本递增、另存新文件、旧版保留、期后调整记入本版、登记与审计留痕
        self.assertEqual(version, 2)
        self.assertIn("修订版v2", filename)
        self.assertTrue(os.path.exists(os.path.join(database.PATHS.monthly_dir, self.v1_filename)))
        self.assertFalse(os.path.exists(os.path.join(database.PATHS.monthly_dir, filename + ".part")))
        self.assertEqual([row["package_version"] for row in self.adjustments()], [2])
        package = self.package_row()
        self.assertEqual((package["version"], package["stale"], package["filename"]), (2, 0, filename))
        files = self.query("SELECT version, note FROM monthly_package_files WHERE month_label=? ORDER BY version",
                           (self.month.label,))
        self.assertEqual([(row["version"], row["note"]) for row in files], [(1, "封账版"), (2, "修订版（含期后调整说明）")])
        self.assertEqual(self.query(audit_sql, (f"{self.month.label} v2",))[0]["n"], audits_before + 1)
        rows = self.adjustment_sheet_text(filename)
        self.assertEqual(rows[0][0], "修订版 v2：以下为封账后发生、已计入本版的调整（封账版及此前修订版文件保留不改）")
        self.assertEqual(rows[2][1:], ["期后修订单", "LOCK15-01 测试用期后修订", "测试员甲", "v2"])

    def test_failure_while_saving_leaves_no_half_state(self):
        def broken_save(workbook, target):
            with open(target, "wb") as handle:     # 写出半截 .part 后出错（模拟磁盘满等）
                handle.write(b"half")
            raise OSError("模拟存盘失败")

        connection = database.connect()
        try:
            with mock.patch.object(Workbook, "save", broken_save):
                with self.assertRaises(OSError):
                    generate_monthly_package(connection, self.month, "测试员乙")
            self.assertFalse(connection.in_transaction)     # 一条写语句都没执行过
            connection.rollback()
        finally:
            connection.close()
        package = self.package_row()
        self.assertEqual((package["version"], package["stale"], package["filename"]), (1, 1, self.v1_filename))
        self.assertEqual([row["package_version"] for row in self.adjustments()], [None])
        self.assertEqual(len(self.query("SELECT * FROM monthly_package_files WHERE month_label=?",
                                        (self.month.label,))), 1)
        leftovers = [name for name in os.listdir(database.PATHS.monthly_dir)
                     if self.month.file_label in name and name != self.v1_filename]
        self.assertEqual(leftovers, [])

    def test_adjustment_arriving_during_generation_goes_to_next_revision(self):
        real_save = Workbook.save

        def save_while_new_adjustment_arrives(workbook, target):
            # 生成期间另一个连接（如导入或期后修订单）记了一件新的期后调整并提交——改后不持锁，它能立即提交
            other = database.connect()
            try:
                record_month_change(other, self.month.last_day, "晚到数据", "LOCK15-01 生成期间晚到的记录", "系统导入")
                other.commit()
            finally:
                other.close()
            return real_save(workbook, target)

        connection = database.connect()
        try:
            with mock.patch.object(Workbook, "save", save_while_new_adjustment_arrives):
                second, version = generate_monthly_package(connection, self.month, "测试员乙")
            connection.commit()
            self.assertEqual(version, 2)
            # v2 文件里只有生成开始前的那一件；新到的那件没进文件，就不记入 v2，汇总包仍待出修订版
            self.assertNotIn("生成期间晚到", str(self.adjustment_sheet_text(second)))
            self.assertEqual([row["package_version"] for row in self.adjustments()], [2, None])
            self.assertEqual(self.package_row()["stale"], 1)
            third, version = generate_monthly_package(connection, self.month, "测试员乙")
            connection.commit()
        finally:
            connection.close()
        self.assertEqual(version, 3)
        rows = self.adjustment_sheet_text(third)
        self.assertEqual([row[1:] for row in rows[2:]],
                         [["期后修订单", "LOCK15-01 测试用期后修订", "测试员甲", "v2"],
                          ["晚到数据", "LOCK15-01 生成期间晚到的记录", "系统导入", "v3"]])
        self.assertEqual([row["package_version"] for row in self.adjustments()], [2, 3])
        self.assertEqual(self.package_row()["stale"], 0)


if __name__ == "__main__":
    unittest.main()
