# -*- coding: utf-8 -*-
"""工单 #7 数据备份与恢复测试。

覆盖：定时规则（每天/每周、改设置不立即补跑、停机错过只补一次）；备份内容含主库与指纹库、照片增量复制、生成后校验、
校验和能发现损坏；成功/失败进通知、连续失败首页告警；过期清理（最新一份成功的永不删、不再被引用的照片内容随之删除）；
恢复二次确认、恢复前自动备份、恢复留痕、恢复后重放归档摆渡包并对账、重放幂等；恢复期间页面暂停；
仅管理员可见入口（设备员/设备部门 403、导航里没有）；已导入归档按天数清理。

本文件用独立数据目录（切换 database.PATHS），恢复不会动到其他测试文件共用的库。
运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import os
import shutil
import time
import unittest
import uuid
from datetime import datetime, timedelta

from tests import test_main_flows as flows  # 先设好测试环境变量，再导入业务模块

from main import backup, database, restore  # noqa: E402
from main.database import MainPaths, PATHS  # noqa: E402

photo_bytes = flows.photo_bytes

_SAVED_ENV_KEYS = ("MAIN_DATA", "FERRY_INBOX", "CONFIG_OUTBOX", "MAIN_BACKUP_DIR")


class BackupRestoreTests(unittest.TestCase):
    # 借用主流程测试的辅助方法（登录、伪造提交包并导入、查库）。只经模块属性取用：
    # 把 MainFlowTests 放进本模块命名空间，unittest 会把它的用例在这里再跑一遍
    client_as, post, submit, at, query = (flows.MainFlowTests.client_as, flows.MainFlowTests.post,
                                         flows.MainFlowTests.submit, flows.MainFlowTests.at, flows.MainFlowTests.query)

    @classmethod
    def setUpClass(cls):
        cls.root = os.path.join(flows.REPO_ROOT, ".test-run", "backup-" + uuid.uuid4().hex[:8])
        cls.saved_env = {key: os.environ.get(key) for key in _SAVED_ENV_KEYS}
        cls.saved_paths = dict(PATHS.__dict__)
        os.environ.update({"MAIN_DATA": os.path.join(cls.root, "main"), "FERRY_INBOX": os.path.join(cls.root, "inbox"),
                           "CONFIG_OUTBOX": os.path.join(cls.root, "config-outbox"),
                           "MAIN_BACKUP_DIR": os.path.join(cls.root, "backups")})
        PATHS.__dict__.update(MainPaths().__dict__)
        flows.MainFlowTests.setUpClass.__func__(cls)  # 建库、样例数据、测试用 app（落在本文件的独立目录里）

    @classmethod
    def tearDownClass(cls):
        PATHS.__dict__.update(cls.saved_paths)
        for key, value in cls.saved_env.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        shutil.rmtree(cls.root, ignore_errors=True)

    def setUp(self):
        # 每个测试从「默认设置、空备份目录、空清单」开始
        shutil.rmtree(os.environ["MAIN_BACKUP_DIR"], ignore_errors=True)
        ops = backup.connect_ops()
        for table in ("backup_settings", "backup_runs", "backup_requests", "restore_log"):
            ops.execute(f"DELETE FROM {table}")
        ops.commit()
        ops.close()
        restore.clear_maintenance_flag()

    # ---- 辅助

    def make_backup(self, trigger=backup.TRIGGER_MANUAL):
        ok, backup_id, detail = backup.create_backup(trigger, "测试")
        self.assertTrue(ok, detail)
        return backup_id

    def submit_new(self, code, days_ago, seed_value):
        day = self.yesterday - timedelta(days=days_ago)
        return self.submit(code, day, "night", 1, self.at(day, "01:10:00"), plate=photo_bytes(seed_value))

    def location(self):
        return backup.load_settings().backup_dir

    # ---- 定时规则

    def test_schedule_daily_weekly_and_catch_up_once(self):
        settings = backup.BackupSettings(dict(backup.SETTING_DEFAULTS))
        now = datetime(2026, 12, 11, 1, 0)
        self.assertEqual(backup.latest_slot(settings, now), datetime(2026, 12, 10, 2, 0))
        self.assertEqual(backup.next_slot(settings, now), datetime(2026, 12, 11, 2, 0))
        weekly = backup.BackupSettings({**backup.SETTING_DEFAULTS, "frequency": "weekly", "weekday": "2",
                                        "time": "03:30"})  # 每周三 03:30；2026-12-11 是周五
        self.assertEqual(backup.latest_slot(weekly, now), datetime(2026, 12, 9, 3, 30))
        self.assertEqual(backup.next_slot(weekly, now), datetime(2026, 12, 16, 3, 30))

        ops = backup.connect_ops()
        try:
            self.assertIsNone(backup.due_slot(ops, settings, now))  # 第一次只记下当前时刻，不立即备份
            self.assertIsNone(backup.due_slot(ops, settings, now + timedelta(minutes=30)))
            # 停机错过了 12-11、12-12 两个时刻：恢复运行后只补一次（返回最近的时刻）
            due = backup.due_slot(ops, settings, datetime(2026, 12, 13, 1, 0))
            self.assertEqual(due, datetime(2026, 12, 12, 2, 0))
            backup._set_state(ops, backup._STATE_LAST_SLOT, due.isoformat())
            self.assertIsNone(backup.due_slot(ops, settings, datetime(2026, 12, 13, 1, 30)))
            ops.commit()
        finally:
            ops.close()

    def test_settings_page_saves_and_takes_effect_without_immediate_run(self):
        admin = self.client_as("admin", "admin123")
        response = self.post(admin, "/backup/settings", {"enabled": "1", "frequency": "daily", "weekday": "0",
                                                         "time": "00:00", "retention_days": "7",
                                                         "archive_retention_days": "10", "backup_dir": ""},
                             follow_redirects=True)
        page = response.get_data(as_text=True)
        self.assertIn("备份设置已保存并生效", page)
        settings = backup.load_settings()
        self.assertEqual((settings.time_text, settings.retention_days, settings.archive_retention_days), ("00:00", 7, 10))
        # 时间改到今天已过去的钟点，不会马上补跑一次
        ops = backup.connect_ops()
        try:
            self.assertIsNone(backup.due_slot(ops, settings, backup.factory_now()))
        finally:
            ops.close()
        self.assertTrue(self.query("SELECT 1 FROM audit_log WHERE action='修改备份设置'"))
        bad = self.post(admin, "/backup/settings", {"time": "25:00", "retention_days": "0", "archive_retention_days": "30",
                                                    "backup_dir": "relative/dir"}, follow_redirects=True)
        text = bad.get_data(as_text=True)
        for message in ("备份时间请按", "备份保留天数请填", "摆渡包归档保留天数请填 7–14", "备份目录请填完整路径"):
            self.assertIn(message, text)
        self.assertEqual(backup.load_settings().time_text, "00:00")  # 有错不保存

    # ---- 备份与校验

    def test_backup_contents_incremental_and_verification(self):
        self.submit_new("101-01", 2, 201)
        first = self.make_backup()
        location = self.location()
        directory = backup.snapshot_dir(location, first)
        manifest = backup.read_manifest(directory)
        names = {entry["name"] for entry in manifest["files"]}
        self.assertTrue({"main.db", "fingerprints.db", "config/session_secret.key", "files.jsonl.gz"} <= names)
        trees = {entry["tree"] for entry in backup.read_tree_entries(directory)}
        self.assertIn("photos", trees)  # 照片原图与工作副本都在
        paths = [entry["path"] for entry in backup.read_tree_entries(directory)]
        self.assertTrue(any(path.startswith("originals/") for path in paths))
        run = backup.find_run(first)
        self.assertEqual((run["state"], run["verify_state"]), (backup.RUN_OK, backup.VERIFY_PASSED))

        second = self.make_backup()
        run2 = backup.find_run(second)
        snapshot_bytes = sum(entry["size"] for entry in backup.read_manifest(backup.snapshot_dir(location, second))["files"])
        self.assertEqual(run2["new_bytes"], snapshot_bytes)  # 照片没变：第二次一个照片都不复制（增量）
        self.assertGreater(run2["total_bytes"], run2["new_bytes"])

        # 成功进通知清单，但直接记为已处理，不挂首页
        notices = self.query("SELECT * FROM notifications WHERE kind='备份成功'")
        self.assertEqual(len(notices), 2)
        self.assertTrue(all(row["handled_at"] for row in notices))

        # 照片内容损坏：日常校验看不出（只核对大小），完整校验按 SHA-256 发现
        entry = next(backup.read_tree_entries(directory))
        target = backup.object_path(location, entry["sha256"])
        with open(target, "r+b") as handle:
            handle.write(b"X")
        self.assertEqual(backup.verify_backup(first, full=False), [])
        self.assertTrue(any("校验和不符" in problem for problem in backup.verify_backup(first, full=True)))
        self.assertEqual(backup.find_run(first)["verify_state"], backup.VERIFY_FAILED)
        # 数据库快照损坏
        with open(os.path.join(directory, "main.db"), "r+b") as handle:
            handle.seek(200)
            handle.write(b"broken")
        self.assertTrue(any("main.db" in problem for problem in backup.verify_snapshot(directory, location)))

    def test_failures_notify_and_alert_on_dashboard_after_two(self):
        blocker = os.path.join(self.root, "not-a-directory")
        with open(blocker, "w") as handle:
            handle.write("x")
        values, errors = backup.validate_settings({**backup.SETTING_DEFAULTS, "enabled": "1", "backup_dir": blocker})
        self.assertEqual(errors, [])
        backup.save_settings(values, "测试")
        ok, _backup_id, _detail = backup.create_backup(backup.TRIGGER_SCHEDULED, "测试")
        self.assertFalse(ok)
        self.assertFalse(backup.alert_status()["alert"])  # 失败一次：只进通知
        backup.create_backup(backup.TRIGGER_SCHEDULED, "测试")
        status = backup.alert_status()
        self.assertTrue(status["alert"])
        self.assertEqual(status["consecutive_failures"], 2)
        failed = self.query("SELECT * FROM notifications WHERE kind='备份失败' AND handled_at IS NULL")
        self.assertEqual(len(failed), 2)
        admin_page = self.client_as("admin", "admin123").get("/").get_data(as_text=True)
        self.assertIn("数据备份连续失败 2 次", admin_page)
        self.assertIn("/backup", admin_page)
        staff_page = self.client_as("staff_jj", "staff123").get("/").get_data(as_text=True)
        self.assertIn("数据备份连续失败", staff_page)
        self.assertIn("请通知管理员处理", staff_page)
        # 恢复正常后告警解除
        backup.save_settings({**values, "backup_dir": ""}, "测试")
        self.make_backup()
        self.assertFalse(backup.alert_status()["alert"])

    def test_prune_keeps_newest_and_removes_unreferenced_photo_content(self):
        self.submit_new("101-02", 3, 202)
        old = self.make_backup()
        location = self.location()
        old_entries = list(backup.read_tree_entries(backup.snapshot_dir(location, old)))
        # 把这张照片对应的原图挪走（模拟到期轮换），再备一份：新备份不再引用它
        ops = backup.connect_ops()
        ops.execute("UPDATE backup_runs SET started_epoch=? WHERE id=?", (time.time() - 40 * 86400, old))
        ops.commit()
        ops.close()
        removed_entry = next(entry for entry in old_entries if entry["path"].startswith("originals/"))
        backup.remove_path(os.path.join(PATHS.photo_dir, *removed_entry["path"].split("/")))
        new = self.make_backup()  # 生成后清理：旧备份超过 30 天被删
        self.assertEqual(backup.find_run(old)["state"], backup.RUN_DELETED)
        self.assertFalse(os.path.exists(backup.snapshot_dir(location, old)))
        self.assertEqual(backup.find_run(new)["state"], backup.RUN_OK)
        still_used = {entry["sha256"] for entry in backup.read_tree_entries(backup.snapshot_dir(location, new))}
        if removed_entry["sha256"] not in still_used:
            self.assertFalse(os.path.exists(backup.object_path(location, removed_entry["sha256"])))
        # 最新一份成功的备份即使过期也不删
        ops = backup.connect_ops()
        ops.execute("UPDATE backup_runs SET started_epoch=? WHERE id=?", (time.time() - 400 * 86400, new))
        ops.commit()
        ops.close()
        backup.prune_expired(backup.load_settings())
        self.assertEqual(backup.find_run(new)["state"], backup.RUN_OK)

    # ---- 恢复

    def test_restore_with_confirmation_safety_backup_audit_and_replay(self):
        self.submit_new("101-01", 6, 210)
        point = self.make_backup()
        before = self.query("SELECT COUNT(*) AS n FROM submissions")[0]["n"]
        time.sleep(0.05)
        # 备份点之后：从外网导入两个包；另在主系统上直接改一台设备的名字（不在摆渡包里）
        self.submit_new("101-02", 6, 211)
        self.submit_new("101-03", 6, 212)
        connection = database.connect()
        connection.execute("UPDATE devices SET name='备份点后改的名字' WHERE code='101-04'")
        connection.commit()
        connection.close()
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM submissions")[0]["n"], before + 2)

        admin = self.client_as("admin", "admin123")
        confirm_page = admin.get(f"/backup/{point}/restore").get_data(as_text=True)
        self.assertIn("需要人工重做的", confirm_page)
        refused = self.post(admin, f"/backup/{point}/restore", {"understood": "1", "typed_id": "wrong"},
                            follow_redirects=True)
        self.assertIn("原样再输入一遍备份编号", refused.get_data(as_text=True))
        self.assertEqual(backup.list_requests(), [])  # 没过二次确认：不登记
        accepted = self.post(admin, f"/backup/{point}/restore", {"understood": "1", "typed_id": point},
                             follow_redirects=True)
        self.assertIn("已提交「恢复」", accepted.get_data(as_text=True))
        self.assertTrue(backup.run_pending_request())

        log = backup.list_restores()[0]
        self.assertEqual(log["state"], "ok", log["detail"])
        self.assertEqual((log["backup_id"], log["requested_by"]), (point, "admin"))
        self.assertEqual(log["expected_replay"], 2)
        self.assertEqual((log["replay_imported"], log["replay_missing"]), (2, 0))
        safety = backup.find_run(log["safety_backup_id"])
        self.assertEqual((safety["trigger"], safety["state"]), (backup.TRIGGER_PRE_RESTORE, backup.RUN_OK))
        # 外网数据经重放补回；主系统上直接做的改动回到备份点
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM submissions")[0]["n"], before + 2)
        self.assertNotEqual(self.query("SELECT name FROM devices WHERE code='101-04'")[0]["name"], "备份点后改的名字")
        audit = self.query("SELECT * FROM audit_log WHERE action='恢复数据' ORDER BY id DESC")
        self.assertIn(point, audit[0]["detail"])
        self.assertIn(log["safety_backup_id"], audit[0]["detail"])
        self.assertEqual(backup.list_requests()[0]["state"], backup.REQUEST_DONE)
        self.assertIsNone(restore.maintenance_message())
        page = admin.get("/backup").get_data(as_text=True)
        self.assertIn("未补回 0", page)
        # 重放幂等：再重放一遍，全部记为重复，不重复入账
        counts = restore.replay_archived_packages(backup.find_run(point)["started_epoch"])
        self.assertEqual((counts["imported"], counts["duplicate"]), (0, 2))
        self.assertEqual(self.query("SELECT COUNT(*) AS n FROM submissions")[0]["n"], before + 2)
        # 原图恢复后仍是只读
        originals = os.path.join(PATHS.photo_dir, "originals")
        for directory, _subdirectories, names in os.walk(originals):
            for name in names:
                self.assertFalse(os.access(os.path.join(directory, name), os.W_OK) and os.name != "nt"
                                 and os.geteuid() != 0, name)

    def test_restore_reports_packages_beyond_archive(self):
        point = self.make_backup()
        time.sleep(0.05)
        self.submit_new("101-01", 8, 220)
        for name in os.listdir(PATHS.imported_dir):  # 归档已被清理（超出保留期）：补不回来，要在对账里报出来
            os.remove(os.path.join(PATHS.imported_dir, name))
        outcome = restore.restore_backup(point, "测试")
        self.assertTrue(outcome["ok"], outcome["summary"])
        self.assertEqual((outcome["expected"], len(outcome["missing"])), (1, 1))
        self.assertIn("没能补回", outcome["summary"])

    def test_restore_refused_when_snapshot_damaged(self):
        point = self.make_backup()
        with open(os.path.join(backup.snapshot_dir(self.location(), point), "main.db"), "ab") as handle:
            handle.write(b"tail")
        outcome = restore.restore_backup(point, "测试")
        self.assertFalse(outcome["ok"])
        self.assertIn("校验不通过", outcome["summary"])
        self.assertEqual(backup.list_restores()[0]["state"], "failed")
        self.assertIsNone(backup.list_restores()[0]["safety_backup_id"])  # 校验没过，连恢复前备份都不做

    def test_pages_paused_while_restoring(self):
        restore.set_maintenance_flag("正在把数据恢复到备份点 X")
        try:
            admin = self.client_as("admin", "admin123")
            self.assertEqual(admin.get("/").status_code, 503)
            self.assertEqual(admin.get("/backup").status_code, 200)
            self.assertEqual(self.app.test_client().get("/healthz").status_code, 200)
            ok, message = backup.submit_request(backup.ACTION_BACKUP, "admin")
            self.assertTrue(ok, message)
            ok, message = backup.submit_request(backup.ACTION_RESTORE, "admin", "x")
            self.assertFalse(ok)
        finally:
            restore.clear_maintenance_flag()
        self.assertEqual(self.client_as("admin", "admin123").get("/").status_code, 200)

    # ---- 权限与归档清理

    def test_only_admin_sees_backup(self):
        for username, password in (("staff_jj", "staff123"), ("dept", "dept123")):
            client = self.client_as(username, password)
            self.assertEqual(client.get("/backup").status_code, 403)
            self.assertEqual(self.post(client, "/backup/run").status_code, 403)
            self.assertNotIn("备份与恢复", client.get("/").get_data(as_text=True))
        admin = self.client_as("admin", "admin123")
        self.assertIn("备份与恢复", admin.get("/").get_data(as_text=True))
        response = self.post(admin, "/backup/run", follow_redirects=True)
        self.assertIn("已提交「立即备份」", response.get_data(as_text=True))
        again = self.post(admin, "/backup/run", follow_redirects=True)
        self.assertIn("不用重复点", again.get_data(as_text=True))
        backup.run_pending_request()
        self.assertEqual(backup.list_runs()[0]["requested_by"], "admin")

    def test_archive_purge_by_configured_days(self):
        os.makedirs(PATHS.imported_dir, exist_ok=True)
        old = os.path.join(PATHS.imported_dir, "old-test.pkg")
        recent = os.path.join(PATHS.imported_dir, "recent-test.pkg")
        for path in (old, recent):
            with open(path, "wb") as handle:
                handle.write(b"x")
        os.utime(old, (time.time() - 9 * 86400,) * 2)
        os.utime(recent, (time.time() - 6 * 86400,) * 2)
        backup.save_settings({**backup.SETTING_DEFAULTS, "archive_retention_days": "7"}, "测试")
        restore.purge_expired_archives()
        self.assertFalse(os.path.exists(old))
        self.assertTrue(os.path.exists(recent))
        os.remove(recent)


if __name__ == "__main__":
    unittest.main()
