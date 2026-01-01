//! #20 三期「上传耗时可测化」主系统测试（#17 余项）：心跳捎带样本的摆渡往返（幂等、白名单、老心跳兼容）、
//! 分位数与分档统计、/upload-stats 页面权限（设备员 404）与明细导出审计（记不进审计不交文件）。
//!
//! 时间口径：统计函数一律传显式 UTC 时刻；页面按服务器当前时刻取窗口，所以页面测试的样本时刻按「当前时刻往回推」构造，
//! 断言只看落在哪个窗口里，不依赖本机时区与钟点。

use crate::audit_trail::EXPORT_UPLOAD_TIMINGS;
use crate::tests::{Fixture, fixture};
use crate::tests_pgweb::{pg_fixture, pg_visit};
use crate::upload_metrics::{self, MetricRow, percentile};
use axum::http::StatusCode;
use chrono::{DateTime, Duration, SecondsFormat, TimeZone, Utc};
use ei_core::contract::HEARTBEAT_UPLOAD_TIMINGS_KEY;
use serde_json::{Value, json};

fn utc(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn sample(id: &str, started_at: &str, receive_ms: i64, body_bytes: i64, concurrent: i64) -> Value {
    json!({"sample_id": id, "kind": "submit", "started_at": started_at, "receive_ms": receive_ms,
           "body_bytes": body_bytes, "concurrent": concurrent, "outcome": "received"})
}

/// 采集端心跳 payload（与 ei-collector worker::send_heartbeat 同结构），可捎带样本。
fn heartbeat(samples: Option<Vec<Value>>) -> Value {
    let now = ei_core::calendar::moment_text(&ei_core::calendar::factory_now());
    let mut payload = json!({"sent_at": now, "watermark": now, "unpacked_records": 0});
    if let Some(samples) = samples {
        payload[HEARTBEAT_UPLOAD_TIMINGS_KEY] = Value::Array(samples);
    }
    payload
}

/// 把心跳包放进收件箱跑一轮主系统后台：与真实摆渡同一入口。
fn ferry_heartbeat(fx: &Fixture, payload: &Value) {
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Heartbeat, payload, &fx.config.passphrase, Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    crate::run_worker(&fx.config, true).expect("后台一轮");
}

fn last_heartbeat_detail(fx: &Fixture) -> String {
    fx.connection.query_row("SELECT detail FROM ferry_imports WHERE kind='heartbeat' ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).expect("导入流水")
}

fn row(id: &str, started_at: &str, receive_ms: i64, body_bytes: i64, concurrent: i64) -> MetricRow {
    MetricRow {
        sample_id: id.into(),
        kind: "submit".into(),
        started_at: started_at.into(),
        receive_ms,
        body_bytes,
        concurrent,
        outcome: "received".into(),
        imported_at: String::new(),
    }
}

#[test]
fn 摆渡往返_心跳捎带样本按编号幂等入库_白名单外字段与不合取值只拒这一条_老心跳照常() {
    let fx = fixture();
    let started = utc(Utc::now() - Duration::minutes(5));
    let mut with_token = sample("sample-extra-field", &started, 900, 10, 1);
    with_token["qr_token"] = json!("明文令牌不许出现"); // 白名单外字段：整条拒收
    let samples = vec![
        sample("sample-0000-0001", &started, 1500, 3_800_000, 2),
        sample("sample-0000-0002", "2026-12-12T09:30:00.000+08:00", 800, 900_000, 1),
        with_token,
        json!({"sample_id": "sample-bad-outcome", "kind": "submit", "started_at": started, "receive_ms": 5, "body_bytes": 5, "concurrent": 1, "outcome": "偷偷改的"}),
    ];
    ferry_heartbeat(&fx, &heartbeat(Some(samples.clone())));
    assert_eq!(fx.count("SELECT COUNT(*) FROM upload_metrics"), 2);
    let detail = last_heartbeat_detail(&fx);
    assert!(detail.contains("新增 2 条") && detail.contains("拒收 2 条"), "{detail}");
    assert!(detail.contains("qr_token"), "拒收原因说明是哪个字段：{detail}");
    // 带偏移的开始时刻入库时统一成 UTC 毫秒文本
    let normalized: String = fx.connection.query_row("SELECT started_at FROM upload_metrics WHERE sample_id='sample-0000-0002'", [], |r| r.get(0)).expect("样本");
    assert_eq!(normalized, "2026-12-12T01:30:00.000Z");
    // 同一批样本（采集端标记已送出前崩了、下次心跳重送）再到一次：不重复入库
    ferry_heartbeat(&fx, &heartbeat(Some(samples)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM upload_metrics"), 2);
    assert!(last_heartbeat_detail(&fx).contains("重复 2 条"));
    // 老版本采集端的心跳（没有样本键）：照常记链路状态
    ferry_heartbeat(&fx, &heartbeat(None));
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports WHERE kind='heartbeat' AND result='心跳'"), 3);
    assert!(!last_heartbeat_detail(&fx).contains("上传耗时"));
    // 样本入库后不许改
    assert!(fx.connection.execute("UPDATE upload_metrics SET receive_ms=1", []).is_err());
}

#[test]
fn 分位数按最近秩取真实发生过的值() {
    let hundred: Vec<i64> = (1..=100).collect();
    assert_eq!([50, 90, 99].map(|k| percentile(&hundred, k)), [Some(50), Some(90), Some(99)]);
    assert_eq!([50, 90, 99].map(|k| percentile(&[10, 20, 30], k)), [Some(20), Some(30), Some(30)]);
    assert_eq!(percentile(&[7], 50), Some(7));
    assert_eq!(percentile(&[], 50), None);
}

#[test]
fn 分布统计_体积分档_并发分档_按厂区钟点的峰值并发与最忙十分钟() {
    const MB: i64 = 1024 * 1024;
    let rows = vec![
        // 厂区时间 12-12 07:02 / 07:05 / 07:08（UTC 前一天 23 点）：同一个 10 分钟时段 3 条，并发最高 3
        row("a", "2026-12-11T23:02:00.000Z", 2000, 4 * MB, 2),
        row("b", "2026-12-11T23:05:00.000Z", 6000, 4 * MB, 3),
        row("c", "2026-12-11T23:08:00.000Z", 1000, MB / 2, 1),
        // 厂区时间 12-13 07:15：另一天同一钟点
        row("d", "2026-12-12T23:15:00.000Z", 3000, 8 * MB, 1),
        // 厂区时间 15:40
        row("e", "2026-12-12T07:40:00.000Z", 500, 12 * MB, 40),
    ];
    let stats = upload_metrics::stats(&rows, 7);
    assert_eq!(stats.overall.samples, 5);
    assert_eq!((stats.overall.p50_ms, stats.overall.p90_ms, stats.overall.max_ms), (Some(2000), Some(6000), Some(6000)));
    assert_eq!(stats.overall.p50, "2.00");
    let size = |label: &str| stats.by_size.iter().find(|s| s.label == label).expect("分档").samples;
    assert_eq!((size("1 MB 以下"), size("3–6 MB"), size("6–10 MB"), size("10 MB 及以上")), (1, 2, 1, 1));
    // 4 MB 用 2 秒 → 16 Mbit/s 左右；用 6 秒 → 5.6 左右；中位取较小的那个（最近秩）
    assert_eq!(stats.by_size.iter().find(|s| s.label == "3–6 MB").expect("分档").uplink_mbps_p50, "5.59");
    let concurrency = |label: &str| stats.by_concurrency.iter().find(|s| s.label == label).expect("分档").samples;
    assert_eq!((concurrency("1"), concurrency("2"), concurrency("3–4"), concurrency("33 及以上")), (2, 1, 1, 1));
    assert_eq!(stats.peak_concurrent, 40);
    let hours: Vec<(&str, usize, i64, usize)> = stats.by_hour.iter().map(|h| (h.hour.as_str(), h.samples, h.peak_concurrent, h.busiest_slot_samples)).collect();
    assert_eq!(hours, vec![("07:00–08:00", 4, 3, 3), ("15:00–16:00", 1, 40, 1)]);
    assert_eq!(stats.by_hour[0].peak_rate_per_second, "0.005");
    // 窗口：只认 1/7/30，其余按默认 7 天
    assert_eq!([Some("1"), Some("30"), Some("5"), Some("x"), None].map(upload_metrics::window_days), [1, 30, 7, 7, 7]);
    // 没有样本时不报错，显示「—」
    let empty = upload_metrics::stats(&[], 7);
    assert_eq!((empty.overall.samples, empty.overall.p50.as_str()), (0, "—"));
    let now = Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).single().expect("时刻");
    assert!(upload_metrics::rows_in_window(&fixture().connection, 7, &now).expect("取数").is_empty());
}

#[test]
fn 上传耗时页_管理员与设备部门可看_设备员404_窗口可选_导出先记审计() {
    let Some(fx) = pg_fixture() else { return };
    let recent = utc(Utc::now() - Duration::hours(2));
    let older = utc(Utc::now() - Duration::days(3));
    let payload = heartbeat(Some(vec![sample("page-sample-01", &recent, 1500, 3_800_000, 2), sample("page-sample-02", &older, 4200, 3_900_000, 1)]));
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Heartbeat, &payload, &fx.config.passphrase, Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    fx.run_worker();
    for user in ["staff_jj", "staff_zp"] {
        assert_eq!(pg_visit(&fx, Some(user), "GET", "/upload-stats", None, None).0, StatusCode::NOT_FOUND, "{user} 越权一律 404");
        assert_eq!(pg_visit(&fx, Some(user), "GET", "/upload-stats.xlsx", None, None).0, StatusCode::NOT_FOUND);
    }
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", "/upload-stats", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("上传耗时分布") && page.contains("<b>近 7 天</b>") && page.contains("<td><b>2</b></td>"), "默认近 7 天 2 条");
    assert!(page.contains("P50") && page.contains("1.50") && page.contains("4.20"));
    let (_, one_day) = pg_visit(&fx, Some("dept_lead"), "GET", "/upload-stats?days=1", None, None);
    assert!(one_day.contains("<b>近 1 天</b>") && one_day.contains("<td><b>1</b></td>"), "近 1 天只剩 1 条");
    // 导出：先记导出审计（种类、范围、条数），再交文件
    let (status, file) = pg_visit(&fx, Some("dept_lead"), "GET", "/upload-stats.xlsx?days=30", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(file.starts_with("PK"), "xlsx 文件");
    let row = fx.client().query_one("SELECT kind, scope, row_count, actor FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (kind, scope, rows, actor): (String, String, i64, String) = (row.get(0), row.get(1), row.get(2), row.get(3));
    assert_eq!((kind.as_str(), rows), (EXPORT_UPLOAD_TIMINGS, 2));
    assert!(scope.contains("近 30 天") && actor.contains("dept_lead"), "{scope} / {actor}");
    // 导出审计记不进去：不交文件，回到分布页顶部提示（用迁移账号把表挪走，模拟写不进去）
    fx.test_db.migrator_client().batch_execute("ALTER TABLE export_audit RENAME TO export_audit_moved").expect("模拟审计表写不进去");
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/upload-stats.xlsx", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(!page.starts_with("PK") && page.contains("导出没有完成"), "记不进审计就不给文件");
}
