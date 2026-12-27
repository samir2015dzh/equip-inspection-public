//! 上传耗时样本的用例：一个心跳包收下后的计数文字与入库样本；同一批样本重复到达只记一次（先后到、同时到都一样）；
//! 各窗口取出的明细与分布统计（含窗口边界与按字节序排序）。
//!
//! 第一、三条原先是与旧 SQLite 版对拍，旧版删除前两版结果相同；现在期望值由用例自己的输入样本按规则推出来，
//! 计数文字写明在用例里（工单 #74④）。

use super::*;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::upload_metrics::{WINDOW_DAYS, stats};
use chrono::{Duration, SecondsFormat, TimeZone};
use ei_core::contract::HEARTBEAT_UPLOAD_TIMINGS_KEY;
use postgres::Client;
use serde_json::{Value, json};
use std::sync::{Arc, Barrier};

fn utc(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn sample(id: &str, started_at: &str, receive_ms: i64, body_bytes: i64, concurrent: i64, outcome: &str) -> Value {
    json!({"sample_id": id, "kind": "submit", "started_at": started_at, "receive_ms": receive_ms,
           "body_bytes": body_bytes, "concurrent": concurrent, "outcome": outcome})
}

fn heartbeat(samples: Vec<Value>) -> Value {
    json!({"sent_at": "2026-12-13T08:00:00.000000+08:00", "watermark": "", "unpacked_records": 0, HEARTBEAT_UPLOAD_TIMINGS_KEY: samples})
}

/// 固定的「此刻」，窗口边界按它算。
fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 13, 6, 0, 0).single().expect("时刻")
}

/// 一包样本：窗口 1/7/30 天的边界正好压线的各一条、窗口外一条、带 +08:00 偏移的一条、同一开始时刻大小写不同编号的两条
/// （按字节序 B 排在 a 前）、各种收妥结果与体积并发；另有同包重复一条、白名单外字段一条、取值不合一条。
fn samples() -> Vec<Value> {
    let now = now();
    let mut list = Vec::new();
    for (index, days) in WINDOW_DAYS.iter().enumerate() {
        list.push(sample(
            &format!("edge-{days:02}d-000{index}"),
            &utc(now - Duration::days(*days)),
            1200 + index as i64,
            2_000_000,
            1 + index as i64,
            "received",
        ));
    }
    list.push(sample("outside-31d-0000", &utc(now - Duration::days(31)), 700, 500_000, 1, "received"));
    list.push(sample("offset-plus8-0001", "2026-12-12T09:30:00.000+08:00", 800, 900_000, 2, "returned"));
    let tie = utc(now - Duration::hours(3));
    list.push(sample("sample-a-tie-0001", &tie, 300, 12_000_000, 33, "too_large"));
    list.push(sample("sample-B-tie-0002", &tie, 9000, 7_000_000, 17, "received"));
    for i in 0..40i64 {
        let outcome = ["received", "returned", "broken", "rate_limited", "failed"][i as usize % 5];
        list.push(sample(&format!("bulk-{i:04}-xxxx"), &utc(now - Duration::minutes(37 * i + 5)), 100 + i * 97 % 5000, i * 311_111, 1 + i % 20, outcome));
    }
    list.push(sample("bulk-0003-xxxx", &utc(now - Duration::minutes(1)), 1, 1, 1, "received")); // 同包重复：按编号只收第一条
    let mut extra = sample("extra-field-0001", &tie, 5, 5, 1, "received");
    extra["qr_token"] = json!("明文令牌不许出现");
    list.push(extra);
    list.push(sample("bad-outcome-0001", &tie, 5, 5, 1, "偷偷改的"));
    list
}

fn pg_absorb(client: &mut Client, payload: &Value) -> String {
    write_tx(client, "收心跳样本", |tx| absorb_heartbeat(tx, payload, "心跳".into())).expect("PostgreSQL 版收样本")
}

fn pg_count(client: &mut Client) -> i64 {
    client.query_one("SELECT COUNT(*) FROM upload_metrics", &[]).expect("计数").get(0)
}

/// [`samples`] 里该入库的条数：前 47 条。最后三条（同包重复、带白名单外字段、收妥结果取值不合）不收。
const ACCEPTED_SAMPLES: usize = 47;

/// 由输入样本推出库里该有的明细：字段照抄，开始时刻统一成 UTC 毫秒文本；按开始时刻从早到晚排，
/// 同一时刻按编号字节序（业务规格 第 12 条上传耗时取证口径；原工单 #47）。入库时刻是收下那一刻，不在这里比。
fn expected_rows() -> Vec<MetricRow> {
    let text = |value: &Value, key: &str| value[key].as_str().expect("文本字段").to_string();
    let number = |value: &Value, key: &str| value[key].as_i64().expect("数字字段");
    let mut rows: Vec<MetricRow> = samples()
        .iter()
        .take(ACCEPTED_SAMPLES)
        .map(|sample| MetricRow {
            sample_id: text(sample, "sample_id"),
            kind: text(sample, "kind"),
            // 只有这一条带 +08:00 偏移，换成 UTC 是前一天 01:30；其余输入本来就是 UTC 毫秒文本
            started_at: if sample["sample_id"] == "offset-plus8-0001" { "2026-12-12T01:30:00.000Z".into() } else { text(sample, "started_at") },
            receive_ms: number(sample, "receive_ms"),
            body_bytes: number(sample, "body_bytes"),
            concurrent: number(sample, "concurrent"),
            outcome: text(sample, "outcome"),
            imported_at: String::new(),
        })
        .collect();
    rows.sort_by(|a, b| (a.started_at.as_bytes(), a.sample_id.as_bytes()).cmp(&(b.started_at.as_bytes(), b.sample_id.as_bytes())));
    rows
}

/// 去掉入库时刻（收下那一刻，每次运行不同）后的明细。
fn without_imported_at(rows: &[MetricRow]) -> Value {
    let mut value = serde_json::to_value(rows).expect("JSON");
    for row in value.as_array_mut().expect("数组") {
        row["imported_at"] = Value::Null;
    }
    value
}

#[test]
fn 一个心跳包收下的计数文字与入库样本_老心跳与非数组不入库() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let actual = pg_absorb(&mut client, &heartbeat(samples()));
    assert_eq!(actual, "心跳；上传耗时样本新增 47 条、重复 1 条、拒收 2 条（例：上传耗时样本出现白名单外字段「qr_token」）");
    let pg_rows = rows_in_window(&mut client, 365, &now()).expect("取数");
    assert_eq!(without_imported_at(&pg_rows), without_imported_at(&expected_rows()));
    let normalized: String = client.query_one("SELECT started_at FROM upload_metrics WHERE sample_id='offset-plus8-0001'", &[]).expect("样本").get(0);
    assert_eq!(normalized, "2026-12-12T01:30:00.000Z", "带偏移的开始时刻统一成 UTC 毫秒文本");
    // 没有样本键（老版本采集端）：心跳照收，文字不提样本；样本不是数组：整组不收。都不入库
    assert_eq!(pg_absorb(&mut client, &json!({"sent_at": "x"})), "心跳");
    assert_eq!(pg_absorb(&mut client, &json!({HEARTBEAT_UPLOAD_TIMINGS_KEY: "不是数组"})), "心跳；上传耗时样本格式不合约定，整组未收");
    assert_eq!(pg_count(&mut client), ACCEPTED_SAMPLES as i64);
}

#[test]
fn 同一批样本重复到达只记一次_先后到与同时到都一样() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let list = samples();
    let first = pg_absorb(&mut client, &heartbeat(list.clone()));
    assert!(first.contains("新增 47 条"), "{first}");
    let again = pg_absorb(&mut client, &heartbeat(list.clone()));
    assert!(again.contains("新增 0 条") && again.contains("重复 48 条"), "重送整批：{again}");
    assert_eq!(pg_count(&mut client), 47);

    // 另一批新样本：多个导入同时收，各自的包里样本顺序不同、互有重叠（摆渡重送 + 两个执行者），合计只入一次、不死锁
    let fresh: Vec<Value> =
        (0..60i64).map(|i| sample(&format!("race-{i:04}-yyyy"), &utc(now() - Duration::minutes(i)), 100 + i, 1000 * i, 1 + i % 7, "received")).collect();
    const THREADS: usize = 4;
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let mut mine: Vec<Value> = fresh.iter().skip(t * 5).cloned().collect();
            if t % 2 == 1 {
                mine.reverse();
            }
            let payload = heartbeat(mine);
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "收心跳样本", |tx| {
                    let text = absorb_heartbeat(tx, &payload, String::new())?;
                    // 把这一包「新增」几条取出来（文字格式由 absorbed_text 定）
                    let added: usize = text.split("新增 ").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).expect("新增条数");
                    Ok(added)
                })
                .expect("并发收样本")
            })
        })
        .collect();
    let added: usize = handles.into_iter().map(|h| h.join().expect("线程")).sum();
    assert_eq!(added, fresh.len(), "各执行者合计新增 = 不重复的样本数");
    assert_eq!(pg_count(&mut client), 47 + fresh.len() as i64);
}

#[test]
fn 各窗口取出的明细与分布统计_压线样本算在窗口内_同一时刻按编号字节序() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    pg_absorb(&mut client, &heartbeat(samples()));
    let mut sizes = Vec::new();
    for days in WINDOW_DAYS {
        // 窗口：开始时刻不早于「此刻往前 days 天」的样本，正好压线的算在内
        let window_start = utc(now() - Duration::days(days));
        let expected: Vec<MetricRow> = expected_rows().into_iter().filter(|row| row.started_at.as_str() >= window_start.as_str()).collect();
        let actual = rows_in_window(&mut client, days, &now()).expect("取数");
        assert_eq!(without_imported_at(&actual), without_imported_at(&expected), "{days} 天窗口明细");
        // 分布统计不看入库时刻：拿取出来的明细算，与拿期望明细算的一样
        assert_eq!(serde_json::to_value(stats(&actual, days)).expect("JSON"), serde_json::to_value(stats(&expected, days)).expect("JSON"), "{days} 天分布");
        assert!(
            actual.iter().any(|r| r.sample_id == format!("edge-{days:02}d-000{}", WINDOW_DAYS.iter().position(|d| *d == days).unwrap())),
            "压线样本算在窗口内"
        );
        sizes.push(actual.len());
    }
    // 1 天窗口：40 条批量样本里最早的一条（约 24 小时 8 分前）在窗外，其余 39 条 + 压线一条 + 同一时刻两条；7 天多三条；30 天再多一条
    assert_eq!(sizes, [42, 45, 46], "各窗口的样本数");
    let day = rows_in_window(&mut client, 1, &now()).expect("取数");
    let tie: Vec<&str> = day.iter().filter(|r| r.sample_id.contains("-tie-")).map(|r| r.sample_id.as_str()).collect();
    assert_eq!(tie, ["sample-B-tie-0002", "sample-a-tie-0001"], "同一开始时刻按编号字节序");
    assert!(!rows_in_window(&mut client, 30, &now()).expect("取数").iter().any(|r| r.sample_id.starts_with("outside")));
}
