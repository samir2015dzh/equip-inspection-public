# -*- coding: utf-8 -*-
"""对外只读 API 测试（工单 #5）：令牌鉴权与吊销/过期、作用域（事业部 + 接口集）、报表与页面口径一致、
强制分页与跨度上限、独立限流、调用审计、照片只给短时效签名链接（压缩副本、不给原图）、通知流按游标增量拉取、
令牌管理页（签发只显示一次明文、只归管理员、一键吊销）。

与 tests/test_main_flows.py 共用同一个测试数据目录与种子数据（借它的夹具与辅助方法）；本文件新建自己独占的设备，
不改动那边用例依赖的数据。按文件名排序本文件在其后运行，那边收尾时会删掉数据目录，所以这里开头按需重建、结尾删除。

运行：在仓库根目录执行 python -m unittest discover -s tests -t .
"""
import os
import re
import shutil
import stat
import unittest
from datetime import timedelta, timezone
from unittest import mock

from tests import test_main_flows as base   # 先导入它：它负责在导入业务模块前设好测试用环境变量

from common.business_calendar import factory_now  # noqa: E402
from main import api_v1, database  # noqa: E402
from main.api_tokens import (ENDPOINT_SET_LISTS, ENDPOINT_SET_MASTER, ENDPOINT_SET_NOTIFICATIONS,  # noqa: E402
                             ENDPOINT_SET_PHOTO_LINKS, ENDPOINT_SET_RECORDS, ENDPOINT_SET_REPORTS, ENDPOINT_SETS,
                             calls_in_last_minute, issue_token, revoke_token, token_digest)
from main.reporting import build_period_report, report_period  # noqa: E402

DIVISION_A = "精密加工事业部"   # 样例数据里的虚构事业部
DIVISION_B = "重型装配事业部"
ALL_SETS = [key for key in ENDPOINT_SETS if key != ENDPOINT_SET_PHOTO_LINKS]


def _remove_readonly(function, path, _error):
    """原图归档文件是只读的（工单 #2），Windows 上 rmtree 删不掉只读文件：先去掉只读再删。"""
    os.chmod(path, stat.S_IWRITE)
    function(path)


def tearDownModule():
    # 本文件收尾时删掉与 test_main_flows 共用的数据目录（含只读的原图归档）；之后运行的 test_template_versions 会按需重建
    shutil.rmtree(base.TEST_DIR, onexc=_remove_readonly)


class ReadonlyApiTests(base._PipelineHelpers, unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not getattr(base.MainFlowTests, "items", None) or not os.path.exists(database.PATHS.database_file):
            base.MainFlowTests.setUpClass()
        cls.app = base.MainFlowTests.app
        cls.items = base.MainFlowTests.items
        cls.yesterday = base.MainFlowTests.yesterday

    # 借用 test_main_flows 的辅助方法（不继承，免得把那边的用例再跑一遍）
    client_as = base.MainFlowTests.client_as
    post = base.MainFlowTests.post
    submit = base.MainFlowTests.submit
    device = base.RulingsTests.device

    # ---- 辅助

    def token(self, divisions=None, sets=None, days=30, name="测试对接系统"):
        connection = database.connect()
        try:
            token_id, plain = issue_token(connection, name, divisions, sets or ALL_SETS, days, "测试")
            connection.commit()
            return token_id, plain
        finally:
            connection.close()

    def call(self, plain, path, **kwargs):
        headers = {"Authorization": f"Bearer {plain}"} if plain else {}
        response = self.app.test_client().get(f"/api/v1{path}", headers=headers, **kwargs)
        return response.status_code, response.get_json(silent=True), response

    def execute(self, sql, args=()):
        connection = database.connect()
        try:
            cursor = connection.execute(sql, args)
            connection.commit()
            return cursor.lastrowid
        finally:
            connection.close()

    def last_audit(self):
        return self.query("SELECT * FROM api_access_log ORDER BY id DESC LIMIT 1")[0]

    # ---- 鉴权

    def test_no_anonymous_path_and_every_call_is_audited(self):
        status, body, response = self.call(None, "/reports/daily")
        self.assertEqual(status, 401)
        self.assertEqual(body["error"]["code"], "token_missing")
        self.assertIn("Bearer", response.headers["WWW-Authenticate"])
        audit = self.last_audit()
        self.assertEqual((audit["status"], audit["path"], audit["token_id"]), (401, "/api/v1/reports/daily", None))
        # 已登录的页面会话（Cookie）不能当 API 凭据；未知路径也要先过令牌，不泄露接口是否存在
        admin = self.client_as("admin", "admin123")
        self.assertEqual(admin.get("/api/v1/reports/daily").status_code, 401)
        self.assertEqual(self.call(None, "/no-such-endpoint")[0], 401)
        # 地址栏里的令牌不认
        _, plain = self.token()
        self.assertEqual(self.app.test_client().get(f"/api/v1/meta?token={plain}").status_code, 401)
        self.assertEqual(self.call("eia_not-a-real-token", "/meta")[1]["error"]["code"], "token_invalid")

    def test_token_cannot_open_pages_or_write(self):
        _, plain = self.token()
        client = self.app.test_client()
        response = client.get("/devices", headers={"Authorization": f"Bearer {plain}"})
        self.assertIn(response.status_code, (302, 401))      # 页面只认登录身份，令牌无效
        response = self.app.test_client().post("/api/v1/meta", headers={"Authorization": f"Bearer {plain}"})
        self.assertEqual(response.status_code, 405)          # 只读：任何写方法都不受理
        self.assertEqual(response.get_json()["error"]["code"], "method_not_allowed")

    def test_revoked_and_expired_tokens_are_rejected_immediately(self):
        token_id, plain = self.token()
        self.assertEqual(self.call(plain, "/meta")[0], 200)
        connection = database.connect()
        revoke_token(connection, token_id, "测试", "测试吊销")
        connection.commit()
        connection.close()
        self.assertEqual(self.call(plain, "/meta")[1]["error"]["code"], "token_revoked")
        token_id, plain = self.token()
        self.execute("UPDATE api_tokens SET expires_at=? WHERE id=?",
                     ((factory_now() - timedelta(minutes=1)).isoformat(timespec="seconds"), token_id))
        self.assertEqual(self.call(plain, "/meta")[1]["error"]["code"], "token_expired")

    def test_plain_token_is_not_stored(self):
        token_id, plain = self.token()
        row = self.query("SELECT * FROM api_tokens WHERE id=?", (token_id,))[0]
        self.assertEqual(row["token_hash"], token_digest(plain))
        self.assertNotIn(plain, [str(value) for value in tuple(row)])

    # ---- 作用域

    def test_division_scope_applies_to_every_list(self):
        mine = self.device("API-A1", division=DIVISION_A)
        other = self.device("API-B1", division=DIVISION_B)
        day = self.yesterday - timedelta(days=2)
        self.submit("API-A1", day, "early", 1, self.at(day, "09:00:00"), plate=base.photo_bytes(501))
        self.submit("API-B1", day, "early", 1, self.at(day, "09:00:00"), plate=base.photo_bytes(502))
        _, plain = self.token(divisions=[DIVISION_A])
        codes = [d["code"] for d in self.call(plain, "/devices?page_size=200")[1]["data"]]
        self.assertIn("API-A1", codes)
        self.assertNotIn("API-B1", codes)
        records = self.call(plain, f"/submissions?from={day}&to={day}&page_size=200")[1]["data"]
        self.assertIn("API-A1", [r["device"]["code"] for r in records])
        self.assertNotIn("API-B1", [r["device"]["code"] for r in records])
        self.assertEqual(self.call(plain, f"/reports/daily?device_id={other['id']}")[0], 404)
        other_submission = self.query("SELECT id FROM submissions WHERE device_id=?", (other["id"],))[0]["id"]
        self.assertEqual(self.call(plain, f"/submissions/{other_submission}")[0], 404)
        divisions = {row["division"] for row in self.call(plain, "/reports/monthly")[1]["data"]["by_division"]}
        self.assertTrue(divisions <= {DIVISION_A})
        self.assertEqual(self.call(plain, "/alerts/current")[0], 403)   # 全厂运维状态只给全厂令牌
        self.assertEqual(self.call(plain, "/meta")[1]["data"]["token"]["divisions"], [DIVISION_A])

    def test_endpoint_set_scope(self):
        _, plain = self.token(sets=[ENDPOINT_SET_REPORTS])
        self.assertEqual(self.call(plain, "/reports/daily")[0], 200)
        status, body, _ = self.call(plain, "/submissions")
        self.assertEqual((status, body["error"]["code"]), (403, "scope_denied"))
        self.assertEqual(self.call(plain, "/notifications")[0], 403)
        self.assertEqual(self.call(plain, "/devices")[0], 403)
        self.assertEqual(self.call(plain, "/meta")[0], 200)   # 自查接口任何有效令牌都可调

    # ---- 报表与页面同源

    def test_reports_match_page_numbers(self):
        _, plain = self.token()
        connection = database.connect()
        try:
            now = factory_now()
            for kind, mode, anchor in (("daily", "day", self.yesterday - timedelta(days=3)),
                                       ("weekly", "week", self.yesterday - timedelta(days=7)),
                                       ("monthly", "month", self.yesterday - timedelta(days=3))):
                status, body, _ = self.call(plain, f"/reports/{kind}?date={anchor}&page_size=200")
                self.assertEqual(status, 200)
                first, last, title = report_period(mode, anchor)
                self.assertEqual((body["data"]["period"]["first_day"], body["data"]["period"]["last_day"]),
                                 (str(first), str(last)))
                devices = connection.execute("SELECT * FROM devices ORDER BY division, code").fetchall()
                expected = build_period_report(connection, devices, first, last, now)["overall"]
                overall = body["data"]["overall"]
                self.assertEqual((overall["on_time"], overall["late"], overall["missing"], overall["exempt_declared"]),
                                 (expected.on_time, expected.late, expected.missing, expected.exempt_declared))
                # 页面（设备部门看全部）合计行与 API 同一组数
                page = self.client_as("dept", "dept123").get(f"/reports?mode={mode}&date={anchor}").get_data(as_text=True)
                totals = re.search(r"<tr><th>合计</th><th>(\d+)</th><th>(\d+)</th><th>(\d+)</th><th>(\d+)</th>", page)
                self.assertEqual(tuple(int(n) for n in totals.groups()),
                                 (overall["on_time"], overall["early"], overall["late"], overall["missing"]))
                self.assertTrue(body["data"]["notes"])
        finally:
            connection.close()
        self.assertIn("sealed", self.call(plain, "/reports/monthly")[1]["data"]["period"])
        self.assertEqual(self.call(plain, "/reports/yearly")[0], 404)

    def test_completion_stats_filters_and_paging(self):
        _, plain = self.token()
        status, body, _ = self.call(plain, f"/stats/completion?from={self.yesterday - timedelta(days=6)}"
                                           f"&to={self.yesterday}&division={DIVISION_A}&page_size=1")
        self.assertEqual(status, 200)
        self.assertEqual(len(body["data"]["by_device"]), 1)
        self.assertTrue(body["page"]["has_more"])
        self.assertTrue(all(device["division"] == DIVISION_A for device in body["data"]["by_device"]))

    # ---- 分页与跨度上限

    def test_paging_and_span_limits(self):
        _, plain = self.token()
        today = factory_now().date()
        status, body, _ = self.call(plain, f"/submissions?from={today - timedelta(days=200)}&to={today}")
        self.assertEqual((status, body["error"]["code"]), (400, "span_too_large"))
        self.assertEqual(self.call(plain, f"/flags?from={today - timedelta(days=91)}&to={today}")[0], 200)  # 92 天含两端
        self.assertEqual(self.call(plain, "/devices?page_size=500")[0], 400)
        self.assertEqual(self.call(plain, "/devices?page=0")[0], 400)
        self.assertEqual(self.call(plain, "/devices?from=2026-13-01")[0], 200)   # 不用日期的接口忽略日期参数
        self.assertEqual(self.call(plain, "/flags?from=2026-13-01")[0], 400)
        body = self.call(plain, "/devices?page_size=2")[1]
        self.assertEqual(len(body["data"]), 2)
        self.assertEqual(body["page"]["page_size"], 2)
        self.assertTrue(body["page"]["has_more"])
        self.assertNotIn("qr_token", body["data"][0])       # 二维码令牌绝不外给
        with mock.patch.object(api_v1, "API_MAX_QUERY_DAYS", 3):
            self.assertEqual(self.call(plain, f"/flags?from={today - timedelta(days=3)}&to={today}")[0], 400)

    # ---- 限流

    def test_rate_limit_per_token_and_global(self):
        _, plain = self.token()
        _, other = self.token()
        with mock.patch.object(api_v1, "API_RATE_LIMIT_PER_MINUTE", 3):
            for _ in range(3):
                status, _, response = self.call(plain, "/meta")
                self.assertEqual(status, 200)
            self.assertEqual(response.headers["X-RateLimit-Remaining"], "0")
            status, body, response = self.call(plain, "/meta")
            self.assertEqual((status, body["error"]["code"]), (429, "rate_limited"))
            self.assertEqual(response.headers["Retry-After"], "60")
            self.assertEqual(self.call(other, "/meta")[0], 200)   # 别的令牌不受影响
        self.assertEqual(self.client_as("admin", "admin123").get("/").status_code, 200)  # 页面不受 API 限流影响
        connection = database.connect()
        used = calls_in_last_minute(connection)
        connection.close()
        with mock.patch.object(api_v1, "API_GLOBAL_RATE_LIMIT_PER_MINUTE", used + 1):
            self.assertEqual(self.call(other, "/meta")[0], 200)
            self.assertEqual(self.call(other, "/meta")[1]["error"]["code"], "rate_limited_global")

    # ---- 照片：默认不给，签名链接只给压缩副本

    def test_photos_only_as_short_lived_signed_work_copy(self):
        device = self.device("API-P1", division=DIVISION_A)
        day = self.yesterday - timedelta(days=1)
        self.submit("API-P1", day, "early", 1, self.at(day, "09:05:00"), plate=base.photo_bytes(611),
                    statuses={1: ("abnormal", "")}, fault_photos={1: base.photo_bytes(612)})
        self.run_tasks()
        query = f"/submissions?from={day}&to={day}&device_id={device['id']}"
        _, plain = self.token(divisions=[DIVISION_A])
        record = self.call(plain, query)[1]["data"][0]
        self.assertEqual(record["photos"], {"plate": True, "fault_count": 1})   # 默认只给统计，没有链接
        self.assertIsNone(record["items"][0]["fault_photo_link"])
        token_id, with_photos = self.token(divisions=[DIVISION_A], sets=[ENDPOINT_SET_RECORDS, ENDPOINT_SET_PHOTO_LINKS])
        record = self.call(with_photos, query)[1]["data"][0]
        link = record["photos"]["plate_link"]
        self.assertEqual(link["variant"], "压缩副本")
        path = link["path"]
        self.assertTrue(path.startswith("/api/v1/photos/"))
        client = self.app.test_client()
        response = client.get(path)                    # 签名链接自带鉴权，不需要请求头
        self.assertEqual(response.status_code, 200)
        self.assertEqual(response.mimetype, "image/jpeg")
        stored = self.query("SELECT * FROM submissions WHERE id=?", (record["id"],))[0]
        photo = self.query("SELECT * FROM photo_files WHERE name=?", (stored["plate_file"],))[0]
        self.assertEqual(len(response.data), photo["work_bytes"])     # 给的是压缩副本
        self.assertNotEqual(len(response.data), photo["original_bytes"])
        response.close()
        self.assertEqual(client.get(path.replace("s=", "s=0")).status_code, 403)      # 签名被改
        with mock.patch("main.api_tokens.time.time", return_value=10 ** 10):                # 过期
            self.assertEqual(client.get(path).status_code, 403)
        connection = database.connect()
        revoke_token(connection, token_id, "测试", "吊销后链接作废")
        connection.commit()
        connection.close()
        self.assertEqual(client.get(path).status_code, 403)

    # ---- 清单

    def test_lists_flags_exceptions_events(self):
        device = self.device("API-L1", division=DIVISION_A)
        day = self.yesterday - timedelta(days=4)
        self.submit("API-L1", day, "early", 1, self.at(day, "09:00:00"), plate=base.photo_bytes(701),
                    statuses={1: ("abnormal", "")})
        self.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at) VALUES (NULL,?,?,?,?)",
                     (device["id"], "测试标红", "虚构", database.now_text()))
        self.execute("INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source,"
                     " division, team) VALUES (?,?,?,?,?,?,?,?,?)",
                     (device["id"], str(day), "mid", "本班未开机", "测试", database.now_text(), "事后补报", DIVISION_A, ""))
        _, plain = self.token(divisions=[DIVISION_A])
        events = self.call(plain, f"/abnormal-events?device_id={device['id']}&from={day}&to={day}")[1]["data"]
        self.assertEqual(len(events), 1)
        self.assertEqual(events[0]["state"], "open")
        self.assertIn("exempt_shifts", events[0])
        flags = self.call(plain, f"/flags?device_id={device['id']}")[1]["data"]
        self.assertEqual([f["kind"] for f in flags], ["测试标红"])
        backfills = self.call(plain, f"/exceptions?source=backfill&device_id={device['id']}&from={day}&to={day}")[1]["data"]
        self.assertEqual([(e["shift_key"], e["backfilled"]) for e in backfills], [("mid", True)])
        self.assertEqual(self.call(plain, f"/exceptions?source=on_shift&device_id={device['id']}&from={day}&to={day}")[1]["data"], [])
        stats = self.call(plain, f"/exceptions/backfill-statistics?date={day}")[1]["data"]
        self.assertIn("API-L1", [row["device"]["code"] for row in stats["by_device"]])
        self.assertEqual(self.call(plain, "/device-status-periods")[0], 200)
        self.assertEqual(self.call(plain, "/teams")[0], 200)

    # ---- 通知流

    def test_notification_feed_cursor_and_scope(self):
        device_a = self.device("API-N1", division=DIVISION_A)
        device_b = self.device("API-N2", division=DIVISION_B)
        # 工单 #14：夹具时刻必须与产品各表的时间口径一致，测试才能在一天任意时刻、任意时区稳定通过——
        #   通知/标红/漏检表存厂区时间文本（now_text 同格式，带 +08:00）；任务队列表存 UTC 毫秒文本
        #   （common/task_queue.py 模块说明的时间口径），接口也按 UTC 文本比较队列的失败时刻。
        # 原夹具把队列失败时刻写成带 +08:00 的厂区文本，与库里真实数据的格式不一致：文本比较在厂区时间约 16:10
        # （UTC 跨日）之后翻转，查不到这条。下面统一取一个「现在」，队列时刻按产品口径写 UTC 文本。
        now = factory_now()
        stamp = (now - timedelta(minutes=10)).isoformat(timespec="seconds")
        # 查询日期范围从夹具时刻所在日到今天：00:00–00:10 之间跑时夹具落在昨天，只查今天会漏
        first = (now - timedelta(minutes=10)).date()
        for code, device in (("A1", device_a), ("A2", device_a), ("B1", device_b)):
            self.execute("INSERT INTO notifications(kind, device_id, division, title, detail, dedupe_key, created_at)"
                         " VALUES (?,?,?,?,?,?,?)", ("测试通知", device["id"], device["division"], f"通知{code}", "",
                                                    f"api-test:{code}", stamp))
        self.execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at) VALUES (NULL,?,?,?,?)",
                     (device_a["id"], "照片重复", "虚构", stamp))
        self.execute("INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, division, team, frozen_at, state)"
                     " VALUES (?,?,?,?,?,?,?)", (device_a["id"], str(self.yesterday), "night", DIVISION_A, "", stamp, "missing"))
        task_id = self.execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, "
            "finished_at, last_error) VALUES ('test_kind', 50, 'API-N1', '{}', 'failed', 5, ?, ?, ?, '内部错误详情-不应外泄')",
            (stamp, stamp, (now - timedelta(minutes=9)).astimezone(timezone.utc).isoformat(timespec="milliseconds")))
        today = now.date()

        _, scoped = self.token(divisions=[DIVISION_A], sets=[ENDPOINT_SET_NOTIFICATIONS])
        seen, cursor = [], None
        for _ in range(10):   # 每页 2 条翻到底
            suffix = f"&after={cursor}" if cursor else ""
            body = self.call(scoped, f"/notifications?from={first}&to={today}&page_size=2{suffix}")[1]
            seen += [item["id"] for item in body["data"]]
            cursor = body["page"]["next_cursor"]
            if not body["page"]["has_more"]:
                break
        mine = [item for item in seen if item.startswith(("notice-", "flag-", "missed-"))]
        self.assertEqual(len(seen), len(set(seen)))          # 不重
        self.assertTrue({"flag", "missed"} <= {item.split("-")[0] for item in mine})
        titles = [item["title"] for item in self.call(scoped, f"/notifications?from={first}&to={today}&page_size=200")[1]["data"]]
        self.assertIn("通知A1", titles)
        self.assertNotIn("通知B1", titles)                    # 别的事业部的不给
        self.assertNotIn(f"queue-{task_id}", seen)           # 队列告警只给全厂令牌
        # 增量：拿最后的游标，之后新来的才给
        self.execute("INSERT INTO notifications(kind, device_id, division, title, detail, dedupe_key, created_at)"
                     " VALUES (?,?,?,?,?,?,?)", ("测试通知", device_a["id"], DIVISION_A, "新通知", "", "api-test:new",
                                                (factory_now() + timedelta(seconds=1)).isoformat(timespec="seconds")))
        with mock.patch("main.api_v1.factory_now", return_value=factory_now() + timedelta(seconds=5)):
            fresh = self.call(scoped, f"/notifications?after={cursor}")[1]["data"]
        self.assertEqual([item["title"] for item in fresh], ["新通知"])

        _, whole = self.token(sets=[ENDPOINT_SET_NOTIFICATIONS])
        items = self.call(whole, f"/notifications?from={first}&to={today}&sources=queue&page_size=200")[1]["data"]
        queue_item = [item for item in items if item["id"] == f"queue-{task_id}"][0]
        self.assertNotIn("不应外泄", str(queue_item))          # 失败原因不对外
        open_only = self.call(whole, f"/notifications?from={first}&to={today}&state=open&page_size=200")[1]["data"]
        self.assertTrue(all(item["status"] == "open" for item in open_only))
        self.assertEqual(self.call(whole, "/notifications?sources=email")[0], 400)
        self.assertEqual(self.call(whole, "/notifications?after=garbage")[0], 400)
        self.assertEqual(self.call(whole, "/alerts/current")[0], 200)

    def test_incremental_cursor_skips_empty_window(self):
        _, plain = self.token(sets=[ENDPOINT_SET_NOTIFICATIONS])
        old = api_v1._encode_cursor((factory_now() - timedelta(days=30)).astimezone(api_v1.timezone.utc), 1, 0)
        with mock.patch.object(api_v1, "API_MAX_QUERY_DAYS", 1):
            body = self.call(plain, f"/notifications?after={old}&sources=queue")[1]
        self.assertEqual(body["data"], [])
        self.assertTrue(body["page"]["has_more"])             # 窗口推进，照常带新游标再拉
        self.assertNotEqual(body["page"]["next_cursor"], old)

    # ---- 令牌管理页

    def test_token_admin_page(self):
        staff = self.client_as("staff_jj", "staff123")
        self.assertEqual(staff.get("/api-tokens").status_code, 403)
        admin = self.client_as("admin", "admin123")
        page = self.post(admin, "/api-tokens", {"name": "页面签发", "divisions": [DIVISION_A],
                                                 "endpoint_sets": [ENDPOINT_SET_REPORTS, ENDPOINT_SET_MASTER],
                                                 "valid_days": "10"}).get_data(as_text=True)
        plain = re.search(r'id="new-token"[^>]*>(eia_[^<]+)<', page).group(1)
        self.assertEqual(self.call(plain, "/reports/daily")[0], 200)
        self.assertNotIn(plain, admin.get("/api-tokens").get_data(as_text=True))   # 只显示一次
        row = self.query("SELECT * FROM api_tokens WHERE token_hash=?", (token_digest(plain),))[0]
        self.assertIn("签发 API 令牌", [r["action"] for r in self.query("SELECT action FROM audit_log")])
        refused = self.post(admin, "/api-tokens", {"name": "没选范围", "endpoint_sets": [ENDPOINT_SET_LISTS]},
                            follow_redirects=True).get_data(as_text=True)
        self.assertIn("未签发", refused)
        self.post(admin, f"/api-tokens/{row['id']}/revoke", {"reason": "测试"})
        self.assertEqual(self.call(plain, "/reports/daily")[1]["error"]["code"], "token_revoked")
        _, another = self.token()
        self.post(admin, "/api-tokens/revoke-all", {"reason": "应急演练"})
        self.assertEqual(self.call(another, "/meta")[0], 401)


if __name__ == "__main__":
    unittest.main()
