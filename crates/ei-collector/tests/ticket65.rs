//! 工单 #65 集成测试（采集端部分）：网页自检随心跳上报、封包并行不丢不重。

use ei_collector::CollectorConfig;
use ei_collector::form::UploadLimits;
use ei_collector::ops::SiteOptions;
use ei_collector::self_check;
use ei_collector::web::{AppState, RateLimits, TASK_PACKAGE_RECORDS};
use ei_collector::worker::{FixedPackSettings, package_pending, send_heartbeat, send_heartbeat_with};
use ei_core::ferry_package::{INBOUND_KINDS, list_ready_packages, open_package};
use ei_core::task_queue::{PRIORITY_NORMAL, enqueue};
use std::collections::BTreeSet;
use std::sync::Arc;

const PASS: &str = "test-ferry-pass-65";

fn setup() -> (tempfile::TempDir, CollectorConfig) {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    config.initialize().expect("建库");
    (dir, config)
}

/// 收件箱里最新一个包的内容。
fn last_payload(config: &CollectorConfig) -> serde_json::Value {
    let name = list_ready_packages(&config.ferry_outbox).pop().expect("有包");
    let data = std::fs::read(config.ferry_outbox.join(&name)).expect("读包");
    open_package(&name, &data, PASS, &INBOUND_KINDS).expect("解包").1
}

#[tokio::test]
async fn t65_健康检查看得出库和暂存目录坏了_自检说得出原因() {
    let (_dir, config) = setup();
    let state = AppState::with_options(config.clone(), Arc::new(ei_core::calendar::factory_now), UploadLimits::from_env(), RateLimits::from_env(), SiteOptions::default())
        .expect("建状态");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let url = format!("http://{}/healthz", listener.local_addr().expect("地址"));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, ei_collector::web::router(state)).await;
    });
    let check = |url: String| async move { tokio::task::spawn_blocking(move || self_check::check(&url)).await.expect("线程") };
    assert_eq!(check(url.clone()).await, Ok(()));
    let _ = std::fs::remove_dir_all(config.spool_dir());
    std::fs::write(config.spool_dir(), b"x").expect("用普通文件占住暂存目录");
    let problem = check(url.clone()).await.unwrap_err();
    assert!(problem.contains("照片暂存目录用不了"), "{problem}");
    server.abort();
    let _ = server.await;
    let problem = check(url).await.unwrap_err();
    assert!(problem.contains("网页服务"), "服务没了也要说得出：{problem}");
}

#[test]
fn t65_心跳带自检结果() {
    let (_dir, config) = setup();
    let mut connection = config.connect().expect("连库");
    connection
        .execute(
            "INSERT INTO task_queue(kind, priority, payload_json, state, enqueued_at, available_at) VALUES (?, 1, '{}', 'failed', 'x', 'x')",
            [TASK_PACKAGE_RECORDS],
        )
        .expect("造失败任务");
    send_heartbeat_with(&config, &mut connection, Some("网页服务连不上，可能没在运行".into())).expect("心跳");
    let health = last_payload(&config)["health"].clone();
    assert_eq!(health["web_problem"], "网页服务连不上，可能没在运行");
    assert_eq!(health["failed_tasks"], 1);
    assert!(health["disk_free_percent"].as_i64().is_some_and(|percent| (0..=100).contains(&percent)), "{health}");
    // 没查过网页时不说好也不说坏
    send_heartbeat(&config, &mut connection).expect("心跳");
    assert!(last_payload(&config)["health"]["web_problem"].is_null());
}

#[test]
fn t65_几组并行封包_不丢不重_单条坏了不连累同组() {
    let (_dir, config) = setup();
    let mut connection = config.connect().expect("连库");
    let total = 45;
    for n in 0..total {
        let uuid = format!("uuid-t65-{n:04}");
        let spool = config.spool_dir().join(&uuid);
        std::fs::create_dir_all(&spool).expect("暂存目录");
        std::fs::write(spool.join("plate"), vec![n as u8; 2048]).expect("照片");
        let record = serde_json::json!({"kind": "exception", "submission_uuid": uuid, "data": {
            "device_code": "EQ", "device_id": 1, "qr_token": "t", "biz_date": "2026-12-21", "shift_key": "early",
            "reason": "停机", "declarer": "张三", "declared_at": format!("2026-12-21T09:{:02}:00+08:00", n)
        }});
        // 第 7 条的照片不见了
        let photos = if n == 7 { vec!["missing"] } else { vec!["plate"] };
        enqueue(&connection, TASK_PACKAGE_RECORDS, &serde_json::json!({"submission_uuid": uuid, "record": record, "photos": photos}), PRIORITY_NORMAL, &uuid)
            .expect("登记");
    }
    let mut packages = 0;
    loop {
        // 一轮领 2 个线程的量，每包 4 条
        let written = package_pending(&config, &mut connection, &FixedPackSettings { records: 4, bytes: 50 << 20 }).expect("封包");
        if written == 0 {
            break;
        }
        assert!(written <= 2, "两个线程一轮最多两包");
        packages += written;
    }
    let names = list_ready_packages(&config.ferry_outbox);
    assert_eq!(names.len(), packages);
    let mut seen = BTreeSet::new();
    for name in &names {
        let data = std::fs::read(config.ferry_outbox.join(name)).expect("读包");
        let (_, payload) = open_package(name, &data, PASS, &INBOUND_KINDS).expect("解包");
        let records = payload["records"].as_array().expect("记录").clone();
        assert!(records.len() <= 4, "一包最多 4 条");
        for record in records {
            assert!(seen.insert(record["submission_uuid"].as_str().expect("编号").to_string()), "没有重复");
        }
    }
    assert_eq!(seen.len(), total - 1);
    let count = |state: &str| -> i64 { connection.query_row("SELECT COUNT(*) FROM task_queue WHERE state=?", [state], |r| r.get(0)).expect("计数") };
    assert_eq!((count("done"), count("pending"), count("running")), (total as i64 - 1, 1, 0), "坏的那条退避等重试，没有停在处理中的");
}
