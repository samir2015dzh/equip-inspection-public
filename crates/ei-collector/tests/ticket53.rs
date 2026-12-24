//! 工单 #53：采集端只存二维码令牌摘要。
//!
//! 验收口径（需求文档 PROJECT-NOTES.md #53）：
//!   ② 跑完一轮「收配置 → 扫码 → 提交 → 封包 → 例行清理」后，采集端数据目录（库文件、WAL、暂存区、配置包归档）里搜不到现行令牌明文；
//!   ③ 旧标签扫码提示、限流计数照常；
//!   ④ 新采集端吃旧主系统发来的明文配置包（收下即转摘要、不留档）；
//!   另：存量库升级（迁移第 9 版）后，已贴的二维码照常能扫，库文件里不留旧明文。

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Utc;
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::{FixedPackSettings, import_config_packages, package_pending, scrub_legacy_config_archives};
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::parse_moment;
use ei_core::contract::*;
use ei_core::ferry_package::{self, INBOUND_KINDS, Kind, qr_token_digest};
use http_body_util::BodyExt;
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

const PASS: &str = "test-pass-53";
/// 现行令牌（与主系统 random_token 同形：32 位 URL 安全字符），搜文件时不会撞上别的内容。
const TOKEN: &str = "Tk53aQ7mZp0LxR2vNw8cYb4dHs6eJu1F";
/// 已作废的旧令牌
const OLD_TOKEN: &str = "Tk53oldoldoldoldoldoldoldoldold1";

fn config_in(dir: &Path) -> CollectorConfig {
    CollectorConfig {
        data_dir: dir.join("data"),
        ferry_outbox: dir.join("outbox"),
        config_inbox: dir.join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    }
}

fn app(config: &CollectorConfig, now: &str) -> Router {
    let fixed = parse_moment(now).expect("合法时刻");
    let clock: Clock = Arc::new(move || fixed);
    let upload = ei_collector::form::UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let state = AppState::with_limits(config.clone(), clock, upload, RateLimits { records_per_hour: 12, photos_per_hour: 30 }).expect("建状态");
    ei_collector::router(state)
}

/// 新主系统发的配置包 JSON（设备只带摘要）。
fn config_json(generated_at: &str) -> serde_json::Value {
    let payload = ConfigPayload {
        generated_at: generated_at.into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 1,
            items: vec![ConfigItem {
                id: 11,
                seq: 1,
                part: "主轴系统".into(),
                name: "主轴运转声音".into(),
                standard: "无异响".into(),
                method: "耳听".into(),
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
            device_id: 7,
            code: "D-53".into(),
            name: "测试机D-53".into(),
            division: "精密加工事业部".into(),
            team: "甲班组".into(),
            template_id: Some(1),
            qr_token_hash: qr_token_digest(TOKEN),
            shift_plan_names: "早班、中班、晚班".into(),
            status: "在用".into(),
            status_since: "2026-12-01".into(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        }],
        revoked_tokens: vec![ConfigRevokedToken {
            token_hash: qr_token_digest(OLD_TOKEN),
            device_code: "D-53".into(),
            device_name: "测试机D-53".into(),
            kind: "reissued".into(),
            revoked_at: "2026-12-10T10:00:00+08:00".into(),
        }],
        fault_tags: vec![],
        abnormal_report_enabled: ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    };
    let value = serde_json::to_value(&payload).expect("转 JSON");
    check_config_whitelist(&value).expect("新包过白名单");
    value
}

/// 旧主系统（#53 之前）发的配置包 JSON：设备上带明文 qr_token、没有 qr_token_hash。
fn legacy_config_json(generated_at: &str) -> serde_json::Value {
    let mut value = config_json(generated_at);
    let device = value["devices"][0].as_object_mut().expect("设备");
    device.remove("qr_token_hash");
    device.insert("qr_token".into(), serde_json::json!(TOKEN));
    value
}

fn drop_config(config: &CollectorConfig, value: &serde_json::Value) {
    let (_, filename, data) = ferry_package::build_package(Kind::Config, value, PASS, Utc::now());
    ferry_package::write_atomically(&config.config_inbox, &filename, &data).expect("放进配置收件箱");
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, String) {
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let location = response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    (status, body, location)
}

async fn get(app: &Router, path: &str) -> (StatusCode, String) {
    let (status, body, _) = send(app, Request::get(path).body(Body::empty()).expect("请求")).await;
    (status, body)
}

fn hidden(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面里没有 {name}")) + marker.len();
    page[start..].split('"').next().unwrap_or_default().to_string()
}

/// 扫码打开填表页并提交一份完整点检（带铭牌照），返回（状态码, 跳转地址）。
async fn submit(app: &Router) -> (StatusCode, String) {
    let (_, page) = get(app, &format!("/f/{TOKEN}")).await;
    let boundary = "----ei53Boundary";
    let mut body = Vec::new();
    for (name, value) in [
        ("open_id", hidden(&page, "open_id")),
        ("biz_date", hidden(&page, "biz_date")),
        ("shift_key", hidden(&page, "shift_key")),
        ("signer", "张三".to_string()),
        ("status_11", "normal".to_string()),
    ] {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"plate_file\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&ei_core::photo::sample_jpeg(1, parse_moment("2026-12-21T09:20:00+08:00").as_ref()));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::post(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .expect("请求");
    let (status, _, location) = send(app, request).await;
    (status, location)
}

/// 数据目录下（含子目录）哪些文件的字节里出现了 needle。
fn files_containing(dir: &Path, needle: &[u8]) -> Vec<String> {
    let mut hits = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else { return hits };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            hits.extend(files_containing(&path, needle));
        } else if let Ok(bytes) = std::fs::read(&path) {
            if bytes.windows(needle.len()).any(|w| w == needle) {
                hits.push(path.display().to_string());
            }
        }
    }
    hits
}

fn query_text(config: &CollectorConfig, sql: &str) -> String {
    config.connect().expect("连库").query_row(sql, [], |row| row.get(0)).expect("查询")
}

#[tokio::test]
async fn t53_冒烟一轮后数据目录搜不到现行令牌明文_封进包的记录照旧带令牌() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    config.initialize().expect("建库");
    let app = app(&config, "2026-12-21T09:30:00+08:00");
    // 另开一条一直不关的连接（模拟常驻的网页进程）：最后一条连接关闭时 SQLite 会自动并回并删掉 WAL，
    // 有它在，WAL 文件就一直在，才验得出「WAL 旧帧里不留令牌明文」
    let resident = config.connect().expect("常驻连接");
    // 收配置（新格式：只有摘要）
    drop_config(&config, &config_json("2026-12-21T08:00:00+08:00"));
    let mut connection = config.connect().expect("连库");
    assert_eq!(import_config_packages(&config, &mut connection).expect("收配置"), 1);
    assert_eq!(query_text(&config, "SELECT qr_token_hash FROM devices"), qr_token_digest(TOKEN));
    // 扫码 → 提交：收下即登记打包任务；排队期间载荷里有令牌（要封进包），限流计数只记摘要
    let (status, location) = submit(&app).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "提交收妥");
    assert!(location.starts_with(&format!("/f/{TOKEN}/r/")));
    let pending: String = query_text(&config, "SELECT payload_json FROM task_queue WHERE kind='package_records' AND state='pending'");
    assert!(pending.contains(TOKEN), "排队中、还没封包的任务载荷里有令牌（封包要用）");
    assert_eq!(query_text(&config, "SELECT token_hash FROM token_hits"), qr_token_digest(TOKEN), "令牌限流计数只记摘要");
    // ③ 旧标签扫码照常明确提示
    let (status, body) = get(&app, &format!("/f/{OLD_TOKEN}")).await;
    assert_eq!(status, StatusCode::GONE);
    assert!(body.contains("该标签已作废") && body.contains("D-53"));
    // 封包：令牌明文随记录封进加密包，主系统照旧按令牌认档案
    let written = package_pending(&config, &mut connection, &FixedPackSettings { records: 10, bytes: 50 * 1024 * 1024 }).expect("封包");
    assert_eq!(written, 1);
    let batch = ferry_package::list_ready_packages(&config.ferry_outbox).into_iter().find(|n| n.contains("_batch_")).expect("有批次包");
    let data = std::fs::read(config.ferry_outbox.join(&batch)).expect("读包");
    assert!(!data.windows(TOKEN.len()).any(|w| w == TOKEN.as_bytes()), "批次包是加密的，看不到令牌明文");
    let (_, payload) = ferry_package::open_package(&batch, &data, PASS, &INBOUND_KINDS).expect("解包");
    assert_eq!(payload["records"][0]["data"]["qr_token"], serde_json::json!(TOKEN), "包里的记录照旧带令牌");
    // 封包后任务载荷抹掉令牌明文
    let done: String = query_text(&config, "SELECT payload_json FROM task_queue WHERE kind='package_records' AND state='done'");
    assert!(!done.contains(TOKEN) && !done.contains("qr_token"), "已封包任务载荷不再留令牌明文：{done}");
    assert!(done.contains("submission_uuid"), "其余排查信息照留");
    // 例行清理：WAL 并回主库并截短
    let report = ei_collector::ops::run_housekeeping(&config, &mut connection, &ei_core::calendar::factory_now()).expect("例行清理");
    assert!(report.wal_truncated, "没人读写时 WAL 能截成 0 字节");
    // ② 数据目录里（库文件、WAL、暂存区、配置包归档）搜不到现行令牌明文（常驻连接还开着、WAL 文件在）
    assert!(config.data_dir.join("collector.db-wal").exists(), "WAL 文件还在");
    let leaks = files_containing(&config.data_dir, TOKEN.as_bytes());
    assert!(leaks.is_empty(), "采集端数据目录里出现了令牌明文：{leaks:?}");
    drop((connection, resident));
    assert!(!ferry_package::list_ready_packages(&config.data_dir.join("config-archive")).is_empty(), "新格式配置包照常留档");
}

#[tokio::test]
async fn t53_旧主系统发来的明文配置包_收下即转摘要_扫码照常_处理完不留档() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    config.initialize().expect("建库");
    drop_config(&config, &legacy_config_json("2026-12-21T08:00:00+08:00"));
    let mut connection = config.connect().expect("连库");
    assert_eq!(import_config_packages(&config, &mut connection).expect("收配置"), 1, "老包照样生效");
    drop(connection);
    assert_eq!(query_text(&config, "SELECT qr_token_hash FROM devices"), qr_token_digest(TOKEN), "收下即转摘要存");
    assert!(ferry_package::list_ready_packages(&config.config_inbox).is_empty(), "收件箱移空");
    assert!(ferry_package::list_ready_packages(&config.data_dir.join("config-archive")).is_empty(), "带明文的老包处理完不留档");
    let app = app(&config, "2026-12-21T09:30:00+08:00");
    let (status, body) = get(&app, &format!("/f/{TOKEN}")).await;
    assert_eq!(status, StatusCode::OK, "已贴的二维码照常能扫");
    assert!(body.contains("id=\"fill-form\""));
    assert!(files_containing(&config.data_dir, TOKEN.as_bytes()).is_empty());
}

#[test]
fn t53_升级前留档的老配置包_后台启动时清掉_新格式与解不开的照留() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let archive = config.data_dir.join("config-archive");
    let rejected = config.data_dir.join("config-rejected");
    let (_, legacy_name, legacy) = ferry_package::build_package(Kind::Config, &legacy_config_json("2026-12-20T08:00:00+08:00"), PASS, Utc::now());
    let (_, new_name, new) = ferry_package::build_package(Kind::Config, &config_json("2026-12-21T08:00:00+08:00"), PASS, Utc::now());
    let (_, foreign_name, foreign) =
        ferry_package::build_package(Kind::Config, &legacy_config_json("2026-12-19T08:00:00+08:00"), "another-pass", Utc::now());
    ferry_package::write_atomically(&archive, &legacy_name, &legacy).expect("写");
    ferry_package::write_atomically(&archive, &new_name, &new).expect("写");
    ferry_package::write_atomically(&rejected, &foreign_name, &foreign).expect("写");
    assert_eq!(scrub_legacy_config_archives(&config), 1);
    assert_eq!(ferry_package::list_ready_packages(&archive), vec![new_name], "只删带明文的老包");
    assert_eq!(ferry_package::list_ready_packages(&rejected), vec![foreign_name], "口令不对解不开的照留（拿不到口令也读不出令牌）");
    assert_eq!(scrub_legacy_config_archives(&config), 0, "再跑一遍不重复删");
}

#[tokio::test]
async fn t53_存量库升级_明文转摘要_已贴二维码照常能扫_已封包任务抹掉_排队任务保留_库文件无残留() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    const PENDING_TOKEN: &str = "Tk53pendingpendingpendingpendin1";
    // 造一个停在第 8 版（#53 之前）的老库：设备、限流计数、已封包与排队中的打包任务都带令牌明文
    {
        let mut connection = config.connect().expect("连库");
        let previous = &ei_collector::store::MIGRATIONS[..8];
        assert_eq!(previous.last().map(|m| m.version), Some(8));
        ei_core::db::migrate(&mut connection, previous).expect("老版本迁移");
        connection
            .execute_batch(&format!(
                "INSERT INTO templates(id, name, version) VALUES (1, '数控机床日常点检表', 1);
                 INSERT INTO template_items(template_id, id, seq, part, name, standard, method, fill_kind, range_low, range_high,
                   low_inclusive, high_inclusive, range_unit, required, safety_critical)
                   VALUES (1, 11, 1, '主轴系统', '主轴运转声音', '无异响', '耳听', 'check', NULL, NULL, 1, 1, '', 0, 0);
                 INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token, shift_plan_names, status, status_since,
                   status_until, recent_shifts_json, open_abnormal_json)
                   VALUES (7, 'D-53', '测试机D-53', '精密加工事业部', '甲班组', 1, '{TOKEN}', '早班、中班、晚班', '在用', '2026-12-01', '', '[]', '[]');
                 INSERT INTO config_state(id, generated_at, imported_at) VALUES (1, '2026-12-20T08:00:00+08:00', '2026-12-20T08:00:01+08:00');
                 INSERT INTO token_hits(qr_token, outcome, photos, at, note) VALUES ('{TOKEN}', 'accepted', 1, '2026-12-21T09:00:00+08:00', '');
                 INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at, finished_at)
                   VALUES ('package_records', 50, 'D-53', '{{\"submission_uuid\":\"u1\",\"record\":{{\"kind\":\"submission\",\"submission_uuid\":\"u1\",\"data\":{{\"device_id\":7,\"qr_token\":\"{TOKEN}\"}}}},\"photos\":[]}}',
                           'done', '2026-12-21T01:00:00Z', '2026-12-21T01:00:00Z', '2026-12-21T01:00:05Z');
                 INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at)
                   VALUES ('package_records', 50, 'D-53', '{{\"submission_uuid\":\"u2\",\"record\":{{\"kind\":\"submission\",\"submission_uuid\":\"u2\",\"data\":{{\"device_id\":7,\"qr_token\":\"{PENDING_TOKEN}\"}}}},\"photos\":[]}}',
                           'pending', '2026-12-21T01:00:00Z', '2026-12-21T01:00:00Z');"
            ))
            .expect("造老数据");
        // 模拟升级前删掉的旧计数留在空闲页里的明文（老版本没开 secure_delete）：写满几页再删掉
        connection
            .execute_batch(&format!(
                "PRAGMA secure_delete=OFF;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
                   INSERT INTO token_hits(qr_token, outcome, photos, at, note) SELECT '{TOKEN}', 'accepted', 1, '2026-12-20T09:00:00+08:00', printf('%0200d', i) FROM n;
                 DELETE FROM token_hits WHERE at < '2026-12-21';"
            ))
            .expect("造空闲页");
    }
    assert!(!files_containing(&config.data_dir, TOKEN.as_bytes()).is_empty(), "升级前库里有令牌明文");
    // 升级：新采集端启动即迁移
    config.initialize().expect("升级迁移");
    assert_eq!(query_text(&config, "SELECT qr_token_hash FROM devices"), qr_token_digest(TOKEN), "存量明文当场转摘要");
    assert_eq!(query_text(&config, "SELECT token_hash FROM token_hits"), qr_token_digest(TOKEN));
    let done = query_text(&config, "SELECT payload_json FROM task_queue WHERE state='done'");
    assert!(!done.contains("qr_token") && done.contains("u1"), "已封包任务载荷抹掉令牌：{done}");
    let pending = query_text(&config, "SELECT payload_json FROM task_queue WHERE state='pending'");
    assert!(pending.contains(PENDING_TOKEN), "排队中的任务照留令牌（封包还要用）");
    // 库文件（含 WAL）里不留现行令牌旧明文
    let leaks = files_containing(&config.data_dir, TOKEN.as_bytes());
    assert!(leaks.is_empty(), "升级后库文件里仍有令牌明文：{leaks:?}");
    // 再启动一次不重复迁移、不报错
    config.initialize().expect("再启动");
    // 已贴的二维码照常能扫
    let app = app(&config, "2026-12-21T09:30:00+08:00");
    let (status, body) = get(&app, &format!("/f/{TOKEN}")).await;
    assert_eq!(status, StatusCode::OK, "升级后已贴的二维码照常能扫：{body}");
    let (status, _) = get(&app, "/f/Tk53nosuchnosuchnosuchnosuchnos1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
