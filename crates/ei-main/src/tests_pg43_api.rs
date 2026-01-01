//! #43 只读 API 两版对拍：同一份数据（SQLite 版业务流程造数，抄进 PostgreSQL），对每个接口发同样的请求，
//! 比较状态码与 JSON 逐字段相同；照片签名链接比较给出的字节。
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过），见 pg::testing。
//! 比较前抹平的只有随调用时刻变化的字段：服务器时刻、告警检查时刻、队列最老等待秒数、磁盘占用、照片链接的到期与签名。

use crate::api::{self, ApiRequest};
use crate::api_tokens::RateLimiter;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::pg::{Db, write_tx};
use crate::tests::{Fixture, first_item_name, fixture, issue, submission, submission_with_plate};
use crate::{devices, ledger, store};
use axum::response::Response;
use chrono::{Duration, Utc};
use ei_core::calendar::{Shift, factory_now, shift_of, shift_times};
use ei_core::contract::Record;
use serde_json::Value;

/// 只读 API 取数会读到的表（按外键依赖顺序；task_queue 另抄，见 mirror_queue）。
const API_TABLES: [&str; 20] = [
    "templates",
    "template_items",
    "template_versions",
    "teams",
    "devices",
    "device_shift_plans",
    "device_status_periods",
    "device_template_bindings",
    "submissions",
    "submission_items",
    "shift_exceptions",
    "flags",
    "abnormal_events",
    "missed_shift_verdicts",
    "ferry_link",
    "ferry_heartbeats",
    "photo_files",
    "notifications",
    "record_corrections",
    "api_tokens",
];

/// 应答：状态码 + JSON（照片给原始字节）。
#[derive(Debug, PartialEq)]
enum Body {
    Json(Value),
    Bytes(Vec<u8>),
}

fn read(response: Response) -> (u16, Body) {
    match read_raw(response) {
        (status, Body::Json(value)) => (status, Body::Json(normalized(value))),
        other => other,
    }
}

fn read_raw(response: Response) -> (u16, Body) {
    let status = response.status().as_u16();
    let is_json = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("json"));
    let runtime = tokio::runtime::Builder::new_current_thread().build().expect("读应答体用的运行时");
    let bytes = runtime
        .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
        .expect("应答体")
        .to_vec();
    if is_json {
        (status, Body::Json(serde_json::from_slice(&bytes).expect("JSON 应答")))
    } else {
        (status, Body::Bytes(bytes))
    }
}

/// 抹平随调用时刻变化的字段（见文件头）。
fn normalized(mut value: Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if map.contains_key("variant") {
                    // 照片链接：到期时刻与签名随签发时刻变，路径只比到令牌编号
                    map.insert("expires_at".into(), Value::Null);
                    if let Some(Value::String(path)) = map.get_mut("path")
                        && let Some(at) = path.find("&e=")
                    {
                        path.truncate(at);
                    }
                }
                for key in ["server_time", "checked_at", "oldest_wait_seconds", "backlog_alert", "disk"] {
                    if map.contains_key(key) {
                        map.insert(key.into(), Value::Null);
                    }
                }
                map.values_mut().for_each(walk);
            }
            Value::Array(list) => list.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

fn request(method: &str, target: &str, token: Option<&str>) -> ApiRequest {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let query = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_string(), value.to_string())
        })
        .collect();
    ApiRequest {
        method: method.into(),
        path: format!("/api/v1{path}"),
        raw_query: raw_query.into(),
        query,
        authorization: token.map(|t| format!("Bearer {t}")),
        remote_addr: "127.0.0.1".into(),
    }
}

/// 两版：同一份配置（照片目录、链接密钥共用），SQLite 主库与 PostgreSQL 测试库各一份同样的数据，限流各一个。
struct Sides {
    fx: Fixture,
    db: Db,
    sqlite_limiter: RateLimiter,
    pg_limiter: RateLimiter,
}

impl Sides {
    fn sqlite(&self, method: &str, target: &str, token: Option<&str>) -> (u16, Body) {
        read(api::handle(&self.fx.config, &self.sqlite_limiter, request(method, target, token)))
    }

    /// 取明细里的照片链接（不抹平到期与签名）。
    fn plate_link(&self, postgres: bool, submission_id: i64, token: &str) -> String {
        let request = request("GET", &format!("/submissions/{submission_id}"), Some(token));
        let response = if postgres {
            api::pg::handle(&self.fx.config, &self.pg_limiter, &self.db, request)
        } else {
            api::handle(&self.fx.config, &self.sqlite_limiter, request)
        };
        match read_raw(response) {
            (200, Body::Json(value)) => value["data"]["photos"]["plate_link"]["path"]
                .as_str()
                .expect("有链接")
                .trim_start_matches("/api/v1")
                .to_string(),
            other => panic!("取明细：{other:?}"),
        }
    }

    fn pg(&self, method: &str, target: &str, token: Option<&str>) -> (u16, Body) {
        read(api::pg::handle(&self.fx.config, &self.pg_limiter, &self.db, request(method, target, token)))
    }

    /// 同一请求两版各发一次，状态码与 JSON 逐字段相同；返回 SQLite 版的应答。
    fn same(&self, method: &str, target: &str, token: Option<&str>) -> (u16, Value) {
        let left = self.sqlite(method, target, token);
        let right = self.pg(method, target, token);
        assert_eq!(left, right, "{method} {target}：两版应答不同");
        match left {
            (status, Body::Json(value)) => (status, value),
            (status, Body::Bytes(_)) => (status, Value::Null),
        }
    }

    fn get(&self, target: &str, token: &str) -> (u16, Value) {
        self.same("GET", target, Some(token))
    }

    /// 两版各换一个新的限流器（逐接口对拍发的请求多，不让限流挡住；限流本身另有一段专测）。
    fn fresh_limits(&mut self) {
        self.sqlite_limiter = RateLimiter::default();
        self.pg_limiter = RateLimiter::default();
    }
}

/// 把 SQLite 的任务队列原样抄进 PostgreSQL（逐列直插，保留编号）。
fn mirror_queue(fx: &Fixture, pg: &mut postgres::Client) {
    type QueueRow = (
        i64,
        String,
        i64,
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let mut statement = fx
        .connection
        .prepare("SELECT id, kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, started_at, finished_at, last_error FROM task_queue ORDER BY id")
        .expect("取队列");
    let rows: Vec<QueueRow> = statement
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get(11)?,
            ))
        })
        .expect("取队列")
        .collect::<Result<_, _>>()
        .expect("取队列");
    for r in rows {
        pg.execute(
            "INSERT INTO task_queue(id, kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, started_at, finished_at, last_error) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
            &[&r.0, &r.1, &r.2, &r.3, &r.4, &r.5, &r.6, &r.7, &r.8, &r.9, &r.10, &r.11],
        )
        .expect("抄队列");
    }
    pg.execute(
        "SELECT setval(pg_get_serial_sequence('task_queue', 'id'), GREATEST((SELECT COALESCE(MAX(id), 0) FROM task_queue), 1))",
        &[],
    )
    .expect("推自增序列");
}

/// 造数：记录（含第 2 版与更正留痕）、标红（已复核与待复核）、异常事件、当班免检与事后补报、设备状态、停用设备、
/// 通知（有事业部与全厂）、漏检、队列失败任务、带铭牌照（已压缩）的记录；然后整份抄进 PostgreSQL。
fn build(test_db: &TestDb) -> Sides {
    let fx = fixture();
    let now = factory_now();
    let a = fx.backdate(&fx.device("101-01"), 5);
    let b = fx.backdate(&fx.device("101-02"), 5);
    let c = fx.backdate(&fx.device("201-01"), 5);
    let day = now.date_naive() - Duration::days(2);
    let at = |shift: Shift, minutes: i64| shift_times(day, shift).starts_at + Duration::minutes(minutes);
    let item_a = first_item_name(&fx, &a);
    fx.import(&submission(&fx, &a, "uuid-pgapi-0001", day, Shift::Early, at(Shift::Early, 10), &[]));
    fx.import(&submission(&fx, &a, "uuid-pgapi-0002", day, Shift::Mid, at(Shift::Mid, 20), &[&item_a]));
    fx.import(&submission(
        &fx,
        &b,
        "uuid-pgapi-0003",
        day,
        Shift::Early,
        at(Shift::Early, 30),
        &[&first_item_name(&fx, &b)],
    ));
    fx.import(&submission(&fx, &c, "uuid-pgapi-0004", day, Shift::Mid, at(Shift::Mid, 5), &[]));
    // 同一班次的第 2 版（版本清单）
    let mut second = submission(&fx, &a, "uuid-pgapi-0005", day, Shift::Early, at(Shift::Early, 40), &[]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "补填漏项".into();
    }
    fx.import(&second);
    // 带铭牌照的当班记录，照片车道跑完（有压缩副本）
    fx.import(&submission_with_plate(&fx, &b, "uuid-pgapi-0006", 9));
    let mut worker_connection = store::open_main(&fx.config).expect("库");
    crate::worker::drain_lane(&fx.config, &mut worker_connection, &crate::worker::PHOTO_LANE).expect("处理照片");

    let first_id: i64 = fx.count("SELECT MIN(id) FROM submissions");
    for detail in ["拍摄时刻对不上", "拍摄时刻偏早"] {
        store::add_flag(&fx.connection, first_id, a.id, store::FLAG_EXIF_TIME, detail).expect("标红");
    }
    fx.connection
        .execute(
            "UPDATE flags SET reviewed_at='2026-12-01T09:00:00.000000+08:00', reviewer='设备员', review_note='已核实' WHERE id=(SELECT MIN(id) FROM flags)",
            [],
        )
        .expect("复核一条");
    fx.connection
        .execute(
            "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
             VALUES (?, ?, ?, ?, 'early', '后台更正', '设备员', '笔误', '2026-12-01T10:00:00.000000+08:00', '主轴：正常 → 异常\n油位：正常 → 正常')",
            rusqlite::params![first_id, first_id, a.id, day.to_string()],
        )
        .expect("更正留痕");
    ledger::declare_exception(&fx.connection, &a, day - Duration::days(1), Shift::Night, "停机", "测试", &now).expect("事后补报");
    let (today, shift) = shift_of(&now);
    ledger::declare_exception(&fx.connection, &c, today, shift, "停机检修", "测试", &now).expect("当班免检");
    devices::set_status(
        &fx.connection,
        c.id,
        "封存",
        day - Duration::days(3),
        Some(day - Duration::days(3)),
        "季节性停用",
        "测试",
    )
    .expect("设备状态");
    devices::set_status(&fx.connection, b.id, "闲置", day + Duration::days(30), None, "等待订单", "测试").expect("设备状态");
    fx.connection
        .execute("UPDATE devices SET retired_at='2026-11-01T08:00:00.000000+08:00' WHERE code='101-04'", [])
        .expect("停用一台");
    store::notify(&fx.connection, "测试通知", "精密加工的通知", "正文", Some(a.id), Some("精密加工事业部"), None).expect("通知");
    store::notify(&fx.connection, "测试通知", "重型装配的通知", "正文", Some(c.id), Some("重型装配事业部"), None).expect("通知");
    store::notify(&fx.connection, "备份", "全厂运维通知", "正文", None, None, None).expect("通知");
    fx.connection
        .execute(
            "UPDATE notifications SET handled_at=created_at, handled_by='管理员', handle_note='已处理' WHERE title='全厂运维通知'",
            [],
        )
        .expect("处理一条");
    ledger::freeze_missed_shifts(&fx.connection, &now).expect("冻结漏检");
    let stamp = |minutes: i64| (Utc::now() - Duration::minutes(minutes)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    for (subject, minutes) in [("坏包-1.enc", 90), ("坏包-2.enc", 30)] {
        fx.connection
            .execute(
                "INSERT INTO task_queue(kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, started_at, finished_at, last_error) \
                 VALUES ('ferry_import', 1, ?, '{}', 'failed', 3, ?, ?, ?, ?, '解密失败')",
                rusqlite::params![subject, stamp(minutes + 5), stamp(minutes + 5), stamp(minutes + 1), stamp(minutes)],
            )
            .expect("失败任务");
    }

    let mut migrator = test_db.migrator_client();
    migrator.execute("DELETE FROM ferry_link", &[]).expect("清链路行");
    for table in API_TABLES {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    mirror_queue(&fx, &mut migrator);
    Sides {
        fx,
        db: test_db.db(),
        sqlite_limiter: RateLimiter::default(),
        pg_limiter: RateLimiter::default(),
    }
}

/// 令牌建在 SQLite，再把 api_tokens 表抄进 PostgreSQL（两边同一个令牌）。
fn shared_token(sides: &Sides, test_db: &TestDb, sets: &[&str], divisions: Option<Vec<&str>>) -> (i64, String) {
    let issued = issue(&sides.fx, sets, divisions);
    copy_rows(&sides.fx.connection, &mut test_db.migrator_client(), "api_tokens", "");
    issued
}

#[test]
fn 只读api_两版逐接口对拍_状态码与_json_逐字段相同() {
    let Some(test_db) = TestDb::create() else {
        return;
    };
    let mut sides = build(&test_db);
    let all_sets = ["reports", "records", "lists", "master", "notifications", "photo_links"];
    let (_, whole) = shared_token(&sides, &test_db, &all_sets, None);
    let (_, scoped) = shared_token(&sides, &test_db, &all_sets, Some(vec!["重型装配事业部"]));
    let (_, reports_only) = shared_token(&sides, &test_db, &["reports"], None);
    let today = factory_now().date_naive();
    let day = today - Duration::days(2);
    let (from, to) = (today - Duration::days(6), today);
    let a = sides.fx.device("101-01");
    let range = format!("from={from}&to={to}");

    let mut targets: Vec<String> = vec!["/meta".into()];
    for kind in ["daily", "weekly", "monthly"] {
        targets.push(format!("/reports/{kind}?date={day}"));
    }
    targets.extend([
        format!("/reports/daily?date={day}&page_size=1&page=2"),
        format!("/reports/weekly?date={day}&division=精密加工事业部"),
        format!("/reports/daily?date={day}&team=一班组"),
        format!("/stats/completion?{range}"),
        format!("/stats/completion?from={day}&to={day}&device_id={}", a.id),
        format!("/submissions?{range}"),
        format!("/submissions?{range}&versions=all"),
        format!("/submissions?{range}&versions=all&page_size=2&page=2"),
        format!("/submissions?{range}&abnormal_only=1"),
        format!("/submissions?{range}&device_id={}&versions=all", a.id),
        format!("/submissions?{range}&shift=early"),
        format!("/submissions?{range}&division=重型装配事业部"),
        format!("/submissions?{range}&team=一班组"),
        format!("/abnormal-events?{range}"),
        format!("/abnormal-events?{range}&state=open&page_size=1"),
        format!("/abnormal-events?{range}&state=closed"),
        format!("/abnormal-events?{range}&device_id={}&include_voided=1", a.id),
        format!("/flags?{range}"),
        format!("/flags?{range}&state=all"),
        format!("/flags?{range}&state=reviewed&device_id={}", a.id),
        format!("/exceptions?{range}"),
        format!("/exceptions?{range}&source=backfill"),
        format!("/exceptions?{range}&source=on_shift&page_size=1"),
        format!("/exceptions/backfill-statistics?date={day}"),
        "/exceptions/backfill-statistics".into(),
        format!("/device-status-periods?from={}&to={}", day - Duration::days(5), today + Duration::days(40)),
        format!("/device-status-periods?{range}&page_size=1"),
        "/devices".into(),
        "/devices?include_retired=1".into(),
        "/devices?page_size=3&page=2".into(),
        "/devices?division=重型装配事业部&team=一班组".into(),
        "/teams".into(),
        "/teams?page_size=2&page=2".into(),
        format!("/notifications?{range}"),
        format!("/notifications?{range}&state=open"),
        format!("/notifications?{range}&sources=queue,missed"),
        "/alerts/current".into(),
    ]);
    // 参数错误、记录不存在与接口不存在（两版同样的 400 / 404）
    let refused: Vec<(String, u16)> = vec![
        (format!("/submissions?{range}&shift=dawn"), 400),
        ("/submissions/999999".into(), 404),
        ("/submissions/abc".into(), 404),
        ("/notifications?after=xyz".into(), 400),
        ("/devices?page_size=999".into(), 400),
        ("/stats/completion?from=2026-01-01&to=2026-12-31".into(), 400),
        ("/nope".into(), 404),
    ];
    let ids: Vec<i64> = {
        let mut statement = sides.fx.connection.prepare("SELECT id FROM submissions ORDER BY id").unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
    };
    targets.extend(ids.iter().map(|id| format!("/submissions/{id}")));
    let mut checked = 0;
    for token in [&whole, &scoped] {
        for target in &targets {
            sides.fresh_limits();
            let (status, body) = sides.get(target, token);
            if token == &whole {
                assert_eq!(status, 200, "{target}：{body}");
            }
            checked += 1;
        }
        for (target, expected) in &refused {
            sides.fresh_limits();
            assert_eq!(sides.get(target, token).0, *expected, "{target}");
            checked += 1;
        }
    }
    sides.fresh_limits();
    // 造的数确实覆盖到了：各清单非空（全厂令牌）
    for (target, least) in [
        (format!("/submissions?{range}&versions=all"), 6),
        (format!("/abnormal-events?{range}"), 1),
        (format!("/flags?{range}&state=all"), 2),
        (format!("/exceptions?{range}"), 2),
        (
            format!("/device-status-periods?from={}&to={}", day - Duration::days(5), today + Duration::days(40)),
            2,
        ),
        (format!("/notifications?{range}"), 6),
    ] {
        let (status, body) = sides.get(&target, &whole);
        assert_eq!(status, 200, "{target}：{body}");
        assert!(body["data"].as_array().map_or(0, Vec::len) >= least, "{target} 造数不足：{body}");
    }
    let detail = sides.get(&format!("/submissions/{}", ids[0]), &whole).1;
    assert!(
        !detail["data"]["versions"].as_array().unwrap().is_empty() && !detail["data"]["corrections"].as_array().unwrap().is_empty(),
        "{detail}"
    );

    // 通知流游标翻页：两版每页逐字段相同，按两版各自的游标走到底
    let mut cursor: Option<String> = None;
    let mut seen = 0;
    for _ in 0..30 {
        let target = match &cursor {
            Some(c) => format!("/notifications?after={c}&page_size=2"),
            None => format!("/notifications?{range}&page_size=2"),
        };
        let body = sides.get(&target, &whole).1;
        seen += body["data"].as_array().map_or(0, Vec::len);
        cursor = body["page"]["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    assert!(seen >= 6, "游标翻页走到底：{seen}");

    // 鉴权与放行：401 / 403 / 404 / 405
    sides.same("GET", "/meta", None);
    sides.same("GET", "/meta", Some("eia_wrong"));
    assert_eq!(sides.get(&format!("/flags?{range}"), &reports_only).1["error"]["code"], "scope_denied");
    assert_eq!(sides.get("/alerts/current", &scoped).1["error"]["code"], "scope_denied");
    assert_eq!(sides.same("POST", "/meta", Some(&whole)).0, 405);

    // 照片签名链接：两版各自签发的链接都能取到同一份压缩副本；签名被改、令牌吊销后两版同样拒绝
    let plate_id: i64 = sides.fx.count("SELECT id FROM submissions WHERE plate_file IS NOT NULL");
    let (photo_token_id, photo_token) = shared_token(&sides, &test_db, &["records", "photo_links"], None);
    let (sqlite_link, pg_link) = (sides.plate_link(false, plate_id, &photo_token), sides.plate_link(true, plate_id, &photo_token));
    let (left, right) = (sides.sqlite("GET", &sqlite_link, None), sides.pg("GET", &pg_link, None));
    assert_eq!(left.0, 200, "{left:?}");
    assert_eq!(left, right, "两版给的照片字节相同");
    assert_eq!(
        sides.pg("GET", &sqlite_link, None),
        left,
        "SQLite 版签发的链接在 PostgreSQL 版同样有效（同一密钥）"
    );
    assert_eq!(sides.sqlite("GET", &pg_link, None), left, "反过来也一样");
    sides.same("GET", &sqlite_link.replace("&s=", "&s=0"), None);
    let unknown = sqlite_link.replacen("/photos/", "/photos/0", 1);
    sides.same("GET", &unknown, None);
    crate::api_tokens::revoke_token(&sides.fx.connection, photo_token_id, "测试", "收尾").expect("吊销");
    let mut client = test_db.app_client();
    write_tx(&mut client, "吊销", |tx| {
        crate::api_tokens::pg::revoke_token(tx, photo_token_id, "测试", "收尾")
    })
    .expect("吊销");
    let (status, body) = sides.same("GET", &sqlite_link, None);
    assert_eq!((status, body["error"]["code"].as_str()), (403, Some("link_invalid")));

    // 限流：同一令牌第 61 次起两版都 429（每分钟 60 次）
    let (_, limited) = shared_token(&sides, &test_db, &["reports"], None);
    for index in 0..=crate::api_tokens::rate_limit_per_minute() {
        let (status, _) = sides.same("GET", "/meta", Some(&limited));
        assert_eq!(
            status,
            if index < crate::api_tokens::rate_limit_per_minute() { 200 } else { 429 },
            "第 {} 次",
            index + 1
        );
    }

    // 审计（#29② 口径：已鉴权调用逐条进 api_access_log，未鉴权/无效令牌改按 IP×分钟聚合进 api_rejected_agg）
    let sqlite_log: Vec<(String, String, String, i64, Option<i64>, String)> = {
        let mut statement = sides
            .fx
            .connection
            .prepare("SELECT method, path, query, status, result_count, note FROM api_access_log WHERE token_id IS NOT NULL ORDER BY id")
            .unwrap();
        statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let sqlite_rejected: i64 = sides
        .fx
        .connection
        .query_row("SELECT COUNT(*) FROM api_access_log WHERE token_id IS NULL", [], |r| r.get(0))
        .unwrap();
    let pg_log: Vec<(String, String, String, i64, Option<i64>, String)> = client
        .query("SELECT method, path, query, status, result_count, note FROM api_access_log ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
        .collect();
    let pg_rejected_hits: i64 = client
        .query_one("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg", &[])
        .unwrap()
        .get(0);
    // 照片链接的查询串（到期与签名）随签发时刻变，只比路径
    let mask = |log: Vec<(String, String, String, i64, Option<i64>, String)>| -> Vec<_> {
        log.into_iter()
            .map(|(m, path, query, status, count, note)| {
                (
                    m,
                    path.clone(),
                    if path.contains("/photos/") { String::new() } else { query },
                    status,
                    count,
                    note,
                )
            })
            .collect()
    };
    let (sqlite_log, pg_log) = (mask(sqlite_log), mask(pg_log));
    assert!(sqlite_log.len() > checked);
    assert_eq!(sqlite_log, pg_log, "两版已鉴权调用审计逐条相同");
    assert_eq!(pg_rejected_hits, sqlite_rejected, "未鉴权/无效令牌调用聚合总次数与 SQLite 逐条数一致");
}

#[test]
fn 只读api_pg版_多线程同时调用不出错_审计条数等于请求数() {
    let Some(test_db) = TestDb::create() else {
        return;
    };
    let sides = build(&test_db);
    const THREADS: usize = 8;
    const CALLS: usize = 12;
    let tokens: Vec<String> = (0..THREADS)
        .map(|_| shared_token(&sides, &test_db, &["reports", "records", "master", "notifications"], None).1)
        .collect();
    let today = factory_now().date_naive();
    let targets = [
        format!("/reports/daily?date={}", today - Duration::days(2)),
        format!("/submissions?from={}&to={today}&versions=all", today - Duration::days(6)),
        "/devices".to_string(),
        format!("/notifications?from={}&to={today}", today - Duration::days(6)),
    ];
    let barrier = std::sync::Barrier::new(THREADS);
    let (config, limiter, db) = (&sides.fx.config, &sides.pg_limiter, &sides.db);
    let statuses: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = tokens
            .iter()
            .map(|token| {
                let (barrier, targets) = (&barrier, &targets);
                scope.spawn(move || {
                    barrier.wait();
                    (0..CALLS)
                        .map(|index| {
                            read(api::pg::handle(
                                config,
                                limiter,
                                db,
                                request("GET", &targets[index % targets.len()], Some(token)),
                            ))
                            .0
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().expect("线程")).collect()
    });
    assert!(statuses.iter().all(|s| *s == 200), "{statuses:?}");
    let logged: i64 = test_db
        .app_client()
        .query_one("SELECT COUNT(*) FROM api_access_log WHERE status=200", &[])
        .unwrap()
        .get(0);
    assert_eq!(logged as usize, THREADS * CALLS, "每次调用一条审计");
}
