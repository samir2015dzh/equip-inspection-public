//! 工单 #33 采集端测试空白补齐专项测试：
//!   1. 单张照片超限与整单超限完整业务流（校验 HTTP 状态、操作者提示、`guard_events` 留痕、不落库）；
//!   2. 暂存照片缺失 / 发件箱不可写 → 连续 5 次失败转 `failed` → 运维页 `/ops/login` + `/ops/queue/{id}/retry` → 修复后成功封包；
//!   3. 写盘成功但数据库提交前崩溃重跑 → 回收中断任务再封一次，产生含相同 `submission_uuid` 的重复摆渡包（供主系统强幂等去重）。

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use ei_collector::form::UploadLimits;
use ei_collector::guard::{EVENT_OVERSIZE, GuardSettings};
use ei_collector::ops::{OPS_KEY_HEADER, SiteOptions};
use ei_collector::web::{AppState, RateLimits, router};
use ei_collector::worker::{FixedPackSettings, PACKAGE_LANE, apply_config, package_pending};
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::parse_moment;
use ei_core::contract::{BatchPayload, ConfigDevice, ConfigItem, ConfigPayload, ConfigTemplate, Record};
use ei_core::ferry_package::{INBOUND_KINDS, list_ready_packages, open_package};
use ei_core::task_queue;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const OPS_KEY: &str = "ops-key-ticket33-strong-9a2f";
const TOKEN: &str = "tok-t33-01";
const CLIENT_IP: &str = "10.33.0.8:40000";

fn config_payload() -> ConfigPayload {
    ConfigPayload {
        generated_at: "2026-12-21T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "测试模板".into(),
            version: 1,
            items: vec![ConfigItem {
                id: 101,
                seq: 1,
                part: "主轴".into(),
                name: "温升".into(),
                standard: "正常".into(),
                method: "手测".into(),
                fill_kind: "check".into(),
                range_low: None,
                range_high: None,
                low_inclusive: true,
                high_inclusive: true,
                range_unit: String::new(),
                required: false,
                safety_critical: false,
            }],
        }],
        devices: vec![ConfigDevice {
            device_id: 1,
            code: "T33-01".into(),
            name: "测试空白设备".into(),
            division: "总装事业部".into(),
            team: "一班".into(),
            template_id: Some(1),
            qr_token_hash: ei_core::ferry_package::qr_token_digest(TOKEN),
            shift_plan_names: "早班".into(),
            status: "在用".into(),
            status_since: "2026-12-01".into(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        }],
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ei_core::contract::ConfigAbnormalReport::Whole(false),
    }
}

fn setup(limits: UploadLimits) -> (tempfile::TempDir, CollectorConfig, axum::Router) {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: "passphrase-ticket33-test".into(),
        bind: "127.0.0.1:0".into(),
    };
    let now = Arc::new(Mutex::new(parse_moment("2026-12-21T09:30:00+08:00").expect("时刻")));
    let clock: Clock = {
        let now = now.clone();
        Arc::new(move || *now.lock().expect("锁"))
    };
    let options = SiteOptions {
        guard: GuardSettings { trusted_proxy_hops: 0, ..GuardSettings::default() },
        ops_key: OPS_KEY.into(),
        in_page_camera: false,
        secure_cookies: false,
    };
    let state = AppState::with_options(config.clone(), clock, limits, RateLimits::from_env(), options).expect("建状态");
    let mut conn = config.connect().expect("连库");
    apply_config(&mut conn, &config_payload()).expect("应用配置");
    let app = router(state);
    (dir, config, app)
}

fn extract_input(html: &str, name: &str) -> String {
    let marker = format!(r#"name="{name}" value=""#);
    let after = html.split_once(&marker).expect("找到隐藏输入").1;
    after.split_once('"').expect("提取值").0.to_string()
}

fn build_multipart(fields: &[(&str, &str)], files: &[(&str, &str, &[u8])]) -> (String, Vec<u8>) {
    let boundary = "----ei33boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    for (field, name, bytes) in files {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\nContent-Type: image/jpeg\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

async fn open_form_id(app: &axum::Router) -> String {
    let req = Request::builder()
        .method("GET")
        .uri(format!("/f/{TOKEN}"))
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("体");
    let html = String::from_utf8(bytes.to_vec()).expect("utf8");
    extract_input(&html, "open_id")
}

#[tokio::test]
async fn t33_单张照片超限与整单超限完整业务流() {
    // 单张上限 2 KB、整单上限 100 KB（框架加 1 MB 表单余量，整单发 1.2 MB 稳定触发 413 TooLarge）
    let limits = UploadLimits { max_photo_bytes: 2 * 1024, max_form_bytes: 100 * 1024 };
    let (_dir, config, app) = setup(limits);
    let open_id = open_form_id(&app).await;

    // 1. 单张照片超限（4 KB > 2 KB，但整单远小于上限）→ 200 退回填表页、记 token_hits(refused) 与 guard_events(EVENT_OVERSIZE)、不落 records
    let big_single = vec![0xFFu8; 4 * 1024];
    let (ct, body) = build_multipart(
        &[
            ("open_id", &open_id),
            ("submit_id", "t33-single-oversize"),
            ("biz_date", "2026-12-21"),
            ("shift_key", "early"),
            ("signer", "张三"),
            ("status_101", "normal"),
        ],
        &[("plate_file", "plate.jpg", &big_single)],
    );
    let req = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, ct)
        .header(header::CONTENT_LENGTH, body.len())
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(body))
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::OK, "单张照片超限应退回填表页保留已填项");
    let text = String::from_utf8(axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("体").to_vec()).expect("utf8");
    assert!(text.contains("超过单张") && text.contains("内容没有提交"), "单张超限提示缺失：{text}");

    let conn = config.connect().expect("连库");
    let rec_count: i64 = conn.query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0)).expect("查 records");
    assert_eq!(rec_count, 0, "单张超限不得落 records");
    let refused_hits: i64 = conn
        .query_row("SELECT COUNT(*) FROM token_hits WHERE outcome='refused'", [], |r| r.get(0))
        .expect("查 token_hits");
    assert_eq!(refused_hits, 1, "单张超限应记拒收留痕");
    let oversize_times: i64 = conn
        .query_row("SELECT COALESCE(SUM(times), 0) FROM guard_events WHERE kind=?", [EVENT_OVERSIZE], |r| r.get(0))
        .expect("查 guard_events");
    assert_eq!(oversize_times, 1, "单张超限应记 guard_events(EVENT_OVERSIZE)");

    // 2. 整单超限（1.2 MB > max_form_bytes + 1 MB）→ 413 PAYLOAD_TOO_LARGE、记 guard_events(EVENT_OVERSIZE)、仍不落库
    let huge_blob = vec![0xAAu8; 1_250_000];
    let (ct2, body2) = build_multipart(
        &[
            ("open_id", &open_id),
            ("submit_id", "t33-form-oversize"),
            ("biz_date", "2026-12-21"),
            ("shift_key", "early"),
            ("signer", "张三"),
            ("status_101", "normal"),
        ],
        &[("plate_file", "plate.jpg", &huge_blob)],
    );
    let req2 = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, ct2)
        .header(header::CONTENT_LENGTH, body2.len())
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(body2))
        .expect("请求");
    let resp2 = app.clone().oneshot(req2).await.expect("应答");
    assert_eq!(resp2.status(), StatusCode::PAYLOAD_TOO_LARGE, "整单超限必须返回 413");
    let text2 = String::from_utf8(axum::body::to_bytes(resp2.into_body(), usize::MAX).await.expect("体").to_vec()).expect("utf8");
    assert!(text2.contains("总共超过了") && text2.contains("内容没有提交"), "整单超限提示缺失：{text2}");

    let rec_count2: i64 = conn.query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0)).expect("查 records");
    assert_eq!(rec_count2, 0, "整单超限不得落 records");
    let oversize_times2: i64 = conn
        .query_row("SELECT COALESCE(SUM(times), 0) FROM guard_events WHERE kind=?", [EVENT_OVERSIZE], |r| r.get(0))
        .expect("查 guard_events");
    assert_eq!(oversize_times2, 2, "整单超限也应累计进 guard_events(EVENT_OVERSIZE)");
}

#[tokio::test]
async fn t33_照片缺失与发件箱不可写五次失败后运维重试成功() {
    let (_dir, config, app) = setup(UploadLimits::from_env());
    let open_id = open_form_id(&app).await;
    let plate = ei_core::photo::sample_jpeg(11, None);
    let (ct, body) = build_multipart(
        &[
            ("open_id", &open_id),
            ("submit_id", "t33-retry-submit"),
            ("biz_date", "2026-12-21"),
            ("shift_key", "early"),
            ("signer", "李四"),
            ("status_101", "normal"),
        ],
        &[("plate_file", "plate.jpg", &plate)],
    );
    let req = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, ct)
        .header(header::CONTENT_LENGTH, body.len())
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(body))
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "正常提交应收妥并 303 跳收据页");

    let mut conn = config.connect().expect("连库");
    let uuid: String = conn.query_row("SELECT submission_uuid FROM records", [], |r| r.get(0)).expect("查记录");
    let task_id: i64 = conn.query_row("SELECT id FROM task_queue", [], |r| r.get(0)).expect("查打包任务");
    let pack = FixedPackSettings { records: 20, bytes: 50 * 1024 * 1024 };

    // 场景 A：暂存照片缺失 → 连续 5 次失败转 failed
    let plate_path = config.spool_dir().join(&uuid).join("plate");
    let backup_path = config.data_dir.join("plate.bak");
    std::fs::rename(&plate_path, &backup_path).expect("移走暂存照片制造故障");
    for _ in 0..task_queue::MAX_ATTEMPTS {
        // 跳过指数退避等待，直接让任务立即可被领取
        conn.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE id=?", [task_id])
            .expect("拨前可执行时间");
        assert_eq!(package_pending(&config, &mut conn, &pack).expect("封包尝试"), 0);
    }
    let (state, attempts, last_err): (String, i64, String) = conn
        .query_row("SELECT state, attempts, last_error FROM task_queue WHERE id=?", [task_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("查任务状态");
    assert_eq!(state, "failed");
    assert_eq!(attempts, task_queue::MAX_ATTEMPTS);
    assert!(last_err.contains("暂存照片"), "失败原因应指明暂存照片缺失：{last_err}");

    // 运维登录拿短期会话 Cookie → /ops/queue.json 看到 1 条失败 → POST /ops/queue/{id}/retry 放回待处理
    let login_req = Request::builder()
        .method("POST")
        .uri("/ops/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(format!("key={OPS_KEY}&next=%2Fops%2Fqueue")))
        .expect("登录请求");
    let login_resp = app.clone().oneshot(login_req).await.expect("登录应答");
    assert_eq!(login_resp.status(), StatusCode::SEE_OTHER);
    let ops_cookie = login_resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("ops_session="))
        .expect("签发运维会话 Cookie")
        .split(';')
        .next()
        .unwrap()
        .to_string();

    let stats_req = Request::builder()
        .method("GET")
        .uri("/ops/queue.json")
        .header(header::COOKIE, &ops_cookie)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("队列查询");
    let stats_resp = app.clone().oneshot(stats_req).await.expect("队列应答");
    assert_eq!(stats_resp.status(), StatusCode::OK);
    let stats_json: serde_json::Value =
        serde_json::from_slice(&axum::body::to_bytes(stats_resp.into_body(), usize::MAX).await.expect("体")).expect("json");
    assert_eq!(stats_json["failed"], 1);

    let retry_req = Request::builder()
        .method("POST")
        .uri(format!("/ops/queue/{task_id}/retry"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, &ops_cookie)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("重试请求");
    let retry_resp = app.clone().oneshot(retry_req).await.expect("重试应答");
    assert_eq!(retry_resp.status(), StatusCode::SEE_OTHER);

    // 恢复暂存照片
    std::fs::rename(&backup_path, &plate_path).expect("恢复暂存照片");

    // 场景 B：发件箱不可写（把发件箱路径替换成普通文件，不依赖 chmod/root 权限）→ 5 次失败转 failed
    if config.ferry_outbox.is_dir() {
        std::fs::remove_dir_all(&config.ferry_outbox).expect("移除发件箱目录");
    }
    std::fs::write(&config.ferry_outbox, b"not-a-directory").expect("用普通文件占住发件箱路径");
    for _ in 0..task_queue::MAX_ATTEMPTS {
        conn.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE id=?", [task_id])
            .expect("拨前可执行时间");
        assert_eq!(package_pending(&config, &mut conn, &pack).expect("封包尝试"), 0);
    }
    let (state2, last_err2): (String, String) = conn
        .query_row("SELECT state, last_error FROM task_queue WHERE id=?", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("查任务状态");
    assert_eq!(state2, "failed");
    assert!(last_err2.contains("写摆渡发件箱失败"), "失败原因应指明发件箱写失败：{last_err2}");

    // 修复发件箱 → 用 X-Ops-Key 触发重试 → 封包成功、落盘 1 个摆渡包、暂存照片清理
    std::fs::remove_file(&config.ferry_outbox).expect("删除占位文件");
    std::fs::create_dir_all(&config.ferry_outbox).expect("恢复发件箱目录");
    let retry_req2 = Request::builder()
        .method("POST")
        .uri(format!("/ops/queue/{task_id}/retry"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(OPS_KEY_HEADER, OPS_KEY)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("重试请求2");
    assert_eq!(app.oneshot(retry_req2).await.expect("重试应答2").status(), StatusCode::SEE_OTHER);

    assert_eq!(package_pending(&config, &mut conn, &pack).expect("修复后封包"), 1);
    let final_state: String = conn.query_row("SELECT state FROM task_queue WHERE id=?", [task_id], |r| r.get(0)).expect("终态");
    assert_eq!(final_state, "done");
    let packaged_at: Option<String> = conn
        .query_row("SELECT packaged_at FROM records WHERE submission_uuid=?", [&uuid], |r| r.get(0))
        .expect("封包时刻");
    assert!(packaged_at.is_some());
    assert!(!config.spool_dir().join(&uuid).exists(), "封包成功后暂存目录应清理");
    assert_eq!(list_ready_packages(&config.ferry_outbox).len(), 1);
}

#[tokio::test]
async fn t33_写盘后提交前崩溃重跑产生重复包且记录编号一致() {
    let (_dir, config, app) = setup(UploadLimits::from_env());
    let open_id = open_form_id(&app).await;
    let plate = ei_core::photo::sample_jpeg(19, None);
    let (ct, body) = build_multipart(
        &[
            ("open_id", &open_id),
            ("submit_id", "t33-crash-dup"),
            ("biz_date", "2026-12-21"),
            ("shift_key", "early"),
            ("signer", "王五"),
            ("status_101", "normal"),
        ],
        &[("plate_file", "plate.jpg", &plate)],
    );
    let req = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, ct)
        .header(header::CONTENT_LENGTH, body.len())
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(body))
        .expect("请求");
    assert_eq!(app.oneshot(req).await.expect("应答").status(), StatusCode::SEE_OTHER);

    let mut conn = config.connect().expect("连库");
    let uuid: String = conn.query_row("SELECT submission_uuid FROM records", [], |r| r.get(0)).expect("查记录");
    let task_id: i64 = conn.query_row("SELECT id FROM task_queue", [], |r| r.get(0)).expect("查打包任务");
    // 备份暂存照片以模拟「包已写盘但数据库事务还没提交、暂存照片还没删就崩溃」
    let spool_plate = config.spool_dir().join(&uuid).join("plate");
    let saved_plate = std::fs::read(&spool_plate).expect("读暂存照片");
    // #53 起封包成功的同一事务里会抹掉任务载荷里的令牌明文；事务没提交时这一步也一起回滚，模拟崩溃要把载荷原样放回
    let saved_payload: String = conn
        .query_row("SELECT payload_json FROM task_queue WHERE id=?", [task_id], |r| r.get(0))
        .expect("读任务载荷");

    let pack = FixedPackSettings { records: 20, bytes: 50 * 1024 * 1024 };
    assert_eq!(package_pending(&config, &mut conn, &pack).expect("第一次封包写盘"), 1);
    let first_pkgs = list_ready_packages(&config.ferry_outbox);
    assert_eq!(first_pkgs.len(), 1);

    // 模拟崩溃现场：第一个包已经在发件箱里，但 DB 事务未提交（任务仍停在 running、records.packaged_at 仍为空、暂存照片还在）
    conn.execute(
        "UPDATE task_queue SET state='running', finished_at=NULL, payload_json=?1 WHERE id=?2",
        rusqlite::params![saved_payload, task_id],
    )
    .expect("回滚到 running");
    conn.execute("UPDATE records SET packaged_at=NULL WHERE submission_uuid=?", [&uuid])
        .expect("回滚 packaged_at");
    std::fs::create_dir_all(config.spool_dir().join(&uuid)).expect("重建暂存目录");
    std::fs::write(&spool_plate, &saved_plate).expect("恢复暂存照片");

    // 进程重启：回收中断的打包任务并重新封包 → 再写出一个带相同 submission_uuid 的包（文件名随随机后缀不同）
    assert_eq!(task_queue::recover_interrupted(&conn, &PACKAGE_LANE).expect("回收中断任务"), 1);
    assert_eq!(package_pending(&config, &mut conn, &pack).expect("重启后重跑封包"), 1);

    let all_pkgs = list_ready_packages(&config.ferry_outbox);
    assert_eq!(all_pkgs.len(), 2, "崩溃重跑应产生 2 个独立摆渡包（由主系统按 submission_uuid 幂等去重）");
    let mut uuids = Vec::new();
    for name in &all_pkgs {
        let data = std::fs::read(config.ferry_outbox.join(name)).expect("读包");
        let (_, payload) = open_package(name, &data, &config.passphrase, &INBOUND_KINDS).expect("验包");
        let batch: BatchPayload = serde_json::from_value(payload).expect("解析 batch");
        assert_eq!(batch.records.len(), 1);
        let rec: Record = serde_json::from_value(batch.records[0].clone()).expect("解析 record");
        match rec {
            Record::Submission { submission_uuid, .. } => uuids.push(submission_uuid),
            other => panic!("应为点检提交，实际：{other:?}"),
        }
    }
    assert_eq!(uuids[0], uuid);
    assert_eq!(uuids[1], uuid, "重复摆渡包携带的 submission_uuid 必须完全一致");
}
