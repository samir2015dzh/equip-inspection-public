//! #20 三期「上传耗时可测化」主系统测试（#17 余项）：心跳捎带样本的摆渡往返（幂等、白名单、老心跳兼容）、
//! 分位数与分档统计、/upload-stats 页面权限（设备员 404）与明细导出审计（记不进审计不交文件）。
//!
//! 时间口径：统计函数一律传显式 UTC 时刻；页面按服务器当前时刻取窗口，所以页面测试的样本时刻按「当前时刻往回推」构造，
//! 断言只看落在哪个窗口里，不依赖本机时区与钟点。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/upload.rs`）；本文件留下的用例照旧。

use crate::audit_trail::EXPORT_UPLOAD_TIMINGS;
use crate::tests_pgweb::{pg_fixture, pg_visit};
use crate::upload_metrics::percentile;
use axum::http::StatusCode;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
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

#[test]
fn 分位数按最近秩取真实发生过的值() {
    let hundred: Vec<i64> = (1..=100).collect();
    assert_eq!([50, 90, 99].map(|k| percentile(&hundred, k)), [Some(50), Some(90), Some(99)]);
    assert_eq!([50, 90, 99].map(|k| percentile(&[10, 20, 30], k)), [Some(20), Some(30), Some(30)]);
    assert_eq!(percentile(&[7], 50), Some(7));
    assert_eq!(percentile(&[], 50), None);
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
