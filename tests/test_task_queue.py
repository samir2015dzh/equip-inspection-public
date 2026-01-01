# -*- coding: utf-8 -*-
"""持久化任务队列测试（common/task_queue.py，工单 #2 范围 1）：优先级与先进先出、失败退避重试、
连续失败转人工重试、进程中断后续跑、队列状态统计、处理函数异常时业务写入整体回滚。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import os
import shutil
import sqlite3
import unittest
import uuid

from common import task_queue
from common.task_queue import (MAX_ATTEMPTS, PRIORITY_HIGH, PRIORITY_LOW, STATE_DONE, STATE_FAILED, STATE_PENDING,
                               claim_next, enqueue, process_available, queue_stats, recover_interrupted, retry_failed)

REPO_ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), ".."))


class TaskQueueTests(unittest.TestCase):
    def setUp(self):
        # 用真实文件库（而不是内存库）：BEGIN IMMEDIATE 与多连接行为与线上一致
        self.directory = os.path.join(REPO_ROOT, ".test-run", "queue-" + uuid.uuid4().hex[:8])
        os.makedirs(self.directory)
        self.connection = sqlite3.connect(os.path.join(self.directory, "queue.db"))
        self.connection.row_factory = sqlite3.Row
        self.connection.executescript(task_queue.QUEUE_SCHEMA + "CREATE TABLE business(value TEXT);")
        self.connection.commit()

    def tearDown(self):
        self.connection.close()
        shutil.rmtree(self.directory, ignore_errors=True)

    def state_of(self, task_id):
        return self.connection.execute("SELECT * FROM task_queue WHERE id=?", (task_id,)).fetchone()

    def make_available_now(self, task_id):
        """跳过退避等待（测试里不真等几秒）。"""
        self.connection.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000+00:00' WHERE id=?",
                                (task_id,))
        self.connection.commit()

    def test_priority_then_fifo(self):
        low = enqueue(self.connection, "photo", {}, priority=PRIORITY_LOW)
        high_first = enqueue(self.connection, "import", {}, priority=PRIORITY_HIGH)
        high_second = enqueue(self.connection, "import", {}, priority=PRIORITY_HIGH)
        self.connection.commit()
        order = [claim_next(self.connection)["id"] for _ in range(3)]
        self.assertEqual(order, [high_first, high_second, low])   # 导入优先于照片处理，同档先进先出
        self.assertIsNone(claim_next(self.connection))

    def test_failure_backs_off_then_fails_then_manual_retry(self):
        task_id = enqueue(self.connection, "flaky", {"n": 1}, subject="甲")
        self.connection.commit()

        def broken(_connection, _task):
            raise OSError("磁盘写不进")
        for attempt in range(1, MAX_ATTEMPTS + 1):
            self.make_available_now(task_id)
            process_available(self.connection, {"flaky": broken})
            row = self.state_of(task_id)
            self.assertEqual(row["attempts"], attempt)
            self.assertIn("磁盘写不进", row["last_error"])
        self.assertEqual(self.state_of(task_id)["state"], STATE_FAILED)       # 到上限停下等人工
        self.assertEqual(queue_stats(self.connection)["failed"][0]["subject"], "甲")
        self.assertTrue(retry_failed(self.connection, task_id))
        self.connection.commit()
        process_available(self.connection, {"flaky": lambda _c, _t: None})
        self.assertEqual(self.state_of(task_id)["state"], STATE_DONE)
        self.assertEqual(self.state_of(task_id)["payload_json"], '{"n": 1}')  # 任务内容始终没丢

    def test_backoff_delays_retry(self):
        task_id = enqueue(self.connection, "flaky", {})
        self.connection.commit()
        process_available(self.connection, {"flaky": lambda _c, _t: (_ for _ in ()).throw(RuntimeError("x"))})
        self.assertEqual(self.state_of(task_id)["state"], STATE_PENDING)
        self.assertIsNone(claim_next(self.connection))   # 退避期内不会被马上再取

    def test_handler_failure_rolls_back_business_writes(self):
        enqueue(self.connection, "write", {})
        self.connection.commit()

        def half_done(connection, _task):
            connection.execute("INSERT INTO business(value) VALUES ('写了一半')")
            raise RuntimeError("中途出错")
        process_available(self.connection, {"write": half_done})
        self.assertEqual(self.connection.execute("SELECT COUNT(*) FROM business").fetchone()[0], 0)

    def test_interrupted_task_resumes(self):
        task_id = enqueue(self.connection, "slow", {})
        self.connection.commit()
        claim_next(self.connection)                       # 取走后进程「中断」，任务停在处理中
        self.assertEqual(self.state_of(task_id)["state"], "running")
        self.assertEqual(recover_interrupted(self.connection), 1)
        process_available(self.connection, {"slow": lambda _c, _t: None})
        self.assertEqual(self.state_of(task_id)["state"], STATE_DONE)

    def test_stats_report_depth_and_oldest_wait(self):
        enqueue(self.connection, "a", {})
        enqueue(self.connection, "b", {})
        self.connection.execute("UPDATE task_queue SET enqueued_at='2000-01-01T00:00:00.000+00:00' WHERE kind='a'")
        self.connection.commit()
        stats = queue_stats(self.connection)
        self.assertEqual(stats["waiting"], 2)
        self.assertEqual(stats["oldest_enqueued_at"][:10], "2000-01-01")
        self.assertGreater(stats["oldest_wait_seconds"], 86400)
        self.assertEqual(stats["by_kind"], {"a": 1, "b": 1})

    def test_unknown_kind_is_failed_not_dropped(self):
        task_id = enqueue(self.connection, "nobody-handles-this", {})
        self.connection.commit()
        process_available(self.connection, {})
        row = self.state_of(task_id)
        self.assertEqual(row["state"], STATE_PENDING)
        self.assertIn("没有处理", row["last_error"])


if __name__ == "__main__":
    unittest.main()
