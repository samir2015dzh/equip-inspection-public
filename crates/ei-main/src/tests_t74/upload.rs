//! 工单 #74①：上传耗时样本（心跳捎带入库、分布统计）与异常事件增量重算（业务规格 #23、#20 六期）。
//!
//! 现行版原先只有页面用例和「与旧版事件链一致」的对拍；这里直接断言。

use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use crate::upload_metrics::{self, MetricRow};
use crate::{events, templates_store};
use chrono::{DateTime, Duration, SecondsFormat, TimeZone, Utc};
use ei_core::calendar::{SHIFTS_IN_ORDER, factory_now, moment_text, shift_times};
use ei_core::contract::{HEARTBEAT_UPLOAD_TIMINGS_KEY, Record};
use postgres::GenericClient;
use serde_json::{Value, json};

fn utc(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 一条上传耗时样本（采集端心跳里捎带的样子）。
fn sample(id: &str, started_at: &str, receive_ms: i64, body_bytes: i64, concurrent: i64) -> Value {
    json!({"sample_id": id, "kind": "submit", "started_at": started_at, "receive_ms": receive_ms,
           "body_bytes": body_bytes, "concurrent": concurrent, "outcome": "received"})
}

/// 采集端心跳内容，可捎带样本；`None` 是没有样本键的老版本采集端。
fn heartbeat(samples: Option<Vec<Value>>) -> Value {
    let now = moment_text(&factory_now());
    let mut payload = json!({"sent_at": now, "watermark": now, "unpacked_records": 0});
    if let Some(samples) = samples {
        payload[HEARTBEAT_UPLOAD_TIMINGS_KEY] = Value::Array(samples);
    }
    payload
}

/// 把心跳包放进收件箱跑一轮主系统后台：与真实摆渡同一入口。
fn ferry_heartbeat(fx: &PgFixture, payload: &Value) {
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Heartbeat, payload, &fx.config.passphrase, Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    fx.run_worker();
}

fn last_heartbeat_detail(fx: &PgFixture) -> String {
    fx.client().query_one("SELECT detail FROM ferry_imports WHERE kind='heartbeat' ORDER BY id DESC LIMIT 1", &[]).expect("导入流水").get(0)
}

fn row(id: &str, started_at: &str, receive_ms: i64, body_bytes: i64, concurrent: i64) -> MetricRow {
    MetricRow { sample_id: id.into(), kind: "submit".into(), started_at: started_at.into(), receive_ms, body_bytes, concurrent, outcome: "received".into(), imported_at: String::new() }
}

/// #20 六期：心跳捎带的上传耗时样本按样本编号幂等入库（重送不重复）；带白名单外字段或取值不合约定的只拒这一条并说明原因；
/// 开始时刻统一存成 UTC 毫秒文本；老版本采集端的心跳（没有样本键）照常记链路；样本入库后不许改。
#[test]
fn 摆渡往返_心跳捎带样本按编号幂等入库_白名单外字段与不合取值只拒这一条_老心跳照常() {
    let Some(fx) = pg_fixture() else { return };
    let started = utc(Utc::now() - Duration::minutes(5));
    let mut with_token = sample("sample-extra-field", &started, 900, 10, 1);
    with_token["qr_token"] = json!("明文令牌不许出现"); // 白名单外字段：整条拒收
    let samples = vec![
        sample("sample-0000-0001", &started, 1500, 3_800_000, 2),
        sample("sample-0000-0002", "2026-12-12T09:30:00.000+08:00", 800, 900_000, 1),
        with_token,
        json!({"sample_id": "sample-bad-outcome", "kind": "submit", "started_at": started, "receive_ms": 5, "body_bytes": 5, "concurrent": 1, "outcome": "偷偷改的"}),
    ];
    let (accepted, refused) = (2, 2);
    ferry_heartbeat(&fx, &heartbeat(Some(samples.clone())));
    assert_eq!(fx.count("SELECT COUNT(*) FROM upload_metrics"), accepted);
    let detail = last_heartbeat_detail(&fx);
    assert!(detail.contains(&format!("新增 {accepted} 条")) && detail.contains(&format!("拒收 {refused} 条")), "{detail}");
    assert!(detail.contains("qr_token"), "拒收原因说明是哪个字段：{detail}");
    let normalized: String = fx.client().query_one("SELECT started_at FROM upload_metrics WHERE sample_id='sample-0000-0002'", &[]).expect("样本").get(0);
    assert_eq!(normalized, "2026-12-12T01:30:00.000Z", "带偏移的开始时刻入库时统一成 UTC 毫秒文本");
    // 同一批样本（采集端标记已送出前崩了、下次心跳重送）再到一次：不重复入库
    ferry_heartbeat(&fx, &heartbeat(Some(samples)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM upload_metrics"), accepted);
    assert!(last_heartbeat_detail(&fx).contains(&format!("重复 {accepted} 条")));
    // 老版本采集端的心跳（没有样本键）：照常记链路状态
    ferry_heartbeat(&fx, &heartbeat(None));
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports WHERE kind='heartbeat' AND result='心跳'"), 3);
    assert!(!last_heartbeat_detail(&fx).contains("上传耗时"));
    fx.client().execute("UPDATE upload_metrics SET receive_ms=1", &[]).expect_err("样本入库后不许改");
}

/// #20 六期上传耗时统计：分位数、按体积分档（含折算上行带宽）、按并发分档、按厂区钟点的峰值并发与最忙十分钟；
/// 统计窗口只认 1/7/30 天，其余按默认 7 天；没有样本时不报错、显示「—」。
#[test]
fn 分布统计_体积分档_并发分档_按厂区钟点的峰值并发与最忙十分钟() {
    const MB: i64 = 1024 * 1024;
    const DEFAULT_WINDOW_DAYS: i64 = 7;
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
    let stats = upload_metrics::stats(&rows, DEFAULT_WINDOW_DAYS);
    assert_eq!(stats.overall.samples, rows.len());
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
    assert_eq!(stats.by_hour[0].peak_rate_per_second, "0.005", "最忙十分钟 3 条 ÷ 600 秒");
    assert_eq!([Some("1"), Some("30"), Some("5"), Some("x"), None].map(upload_metrics::window_days), [1, 30, DEFAULT_WINDOW_DAYS, DEFAULT_WINDOW_DAYS, DEFAULT_WINDOW_DAYS]);
    let empty = upload_metrics::stats(&[], DEFAULT_WINDOW_DAYS);
    assert_eq!((empty.overall.samples, empty.overall.p50.as_str()), (0, "—"));
    // 库里没有样本时取数为空、不报错
    let Some(fx) = pg_fixture() else { return };
    let now = Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).single().expect("时刻");
    assert!(upload_metrics::pg::rows_in_window(&mut fx.client(), DEFAULT_WINDOW_DAYS, &now).expect("取数").is_empty());
}

/// 简单的确定性伪随机（线性同余），让场景可复现。
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

type EventSnapshot = Vec<(i64, i64, String, Option<String>, String, Option<String>, Option<i64>)>;

/// 库里（未撤销的）异常事件快照：设备、项、开始、关闭、状态、关闭方式、开事件的记录。
fn event_snapshot(db: &mut impl GenericClient) -> EventSnapshot {
    db.query(
        "SELECT device_id, item_id, opened_at, closed_at, state, close_mode, opened_submission_id FROM abnormal_events \
         WHERE state!='retracted' ORDER BY device_id, item_id, opened_at, id",
        &[],
    )
    .expect("快照")
    .iter()
    .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6)))
    .collect()
}

/// #23：导入时异常事件只按窗口增量重算（不每次读全部历史），结果必须等于把整条事件链从头重算一遍——
/// 场景含乱序晚到、迟交补填（带实际发现时间）、同班改单、途中人工关闭；每导入一条就对照一次。
#[test]
fn 增量窗口重算与整链重算结果一致() {
    const SCENARIO_SEED: u64 = 20261212;
    const FIRST_DAY_BACK: i64 = 21; // 场景从 21 天前开始
    const LAST_DAY_BACK: i64 = 2; // 到 2 天前为止
    const LATE_FILL_DAYS: i64 = 4; // 迟交补填比本班晚几天收到
    const MIN_EVENTS: i64 = 10;
    let Some(fx) = pg_fixture() else { return };
    let devices: Vec<_> = ["101-01", "101-02"].iter().map(|code| fx.backdate(&fx.device(code), 40)).collect();
    let template_id = devices[0].template_id.expect("模板");
    let items: Vec<(i64, String)> =
        templates_store::pg::current_items(&mut fx.client(), template_id).expect("项").expect("有").into_iter().take(2).map(|i| (i.id, i.name)).collect();
    let mut random = Lcg(SCENARIO_SEED);
    let today = factory_now().date_naive();
    // 生成全部班次的记录，再打乱到达顺序：约两成晚若干个班次才到
    let mut arrivals: Vec<(usize, Vec<Record>)> = Vec::new();
    let mut slot = 0usize;
    for back in (LAST_DAY_BACK..=FIRST_DAY_BACK).rev() {
        let day = today - Duration::days(back);
        for shift in SHIFTS_IN_ORDER {
            for device in &devices {
                slot += 1;
                let abnormal: Vec<&str> = items.iter().filter(|_| random.chance(30)).map(|(_, name)| name.as_str()).collect();
                // 约一成是迟交补填：业务日期早、收到晚，重算窗口要靠收到时刻把它补进来
                let late_fill = back >= LATE_FILL_DAYS + 2 && random.chance(10);
                let received = shift_times(day, shift).starts_at + if late_fill { Duration::days(LATE_FILL_DAYS) } else { Duration::minutes(30) };
                let mut first = pg_submission(&fx, device, &format!("uuid-t74-equiv-{slot:05}-1"), day, shift, received, &abnormal);
                if late_fill {
                    // 迟交时填了实际发现时间（收到前一小时）
                    if let Record::Submission { data, .. } = &mut first {
                        data.discovered_at = moment_text(&(received - Duration::hours(1)));
                    }
                }
                let mut chain = vec![first];
                if random.chance(15) {
                    // 同班改单：第 2 版把第一项的结论翻过来
                    let flipped: Vec<&str> = items
                        .iter()
                        .filter(|(_, name)| if name == &items[0].1 { !abnormal.contains(&name.as_str()) } else { abnormal.contains(&name.as_str()) })
                        .map(|(_, name)| name.as_str())
                        .collect();
                    let mut second = pg_submission(&fx, device, &format!("uuid-t74-equiv-{slot:05}-2"), day, shift, received + Duration::minutes(40), &flipped);
                    if let Record::Submission { data, .. } = &mut second {
                        data.version = 2;
                        data.edit_reason = "改单".into();
                    }
                    chain.push(second);
                }
                let delay = if random.chance(20) { 3 * (1 + random.next() as usize % 5) } else { 0 };
                arrivals.push((slot + delay * devices.len(), chain));
            }
        }
    }
    arrivals.sort_by_key(|(order, _)| *order);
    let mut client = fx.client();
    let mut imported = 0usize;
    for (_, chain) in arrivals {
        for record in chain {
            fx.import(&record);
            imported += 1;
            if random.chance(5) {
                let open: Option<i64> = client.query_opt("SELECT id FROM abnormal_events WHERE state='open' ORDER BY id LIMIT 1", &[]).expect("查").map(|r| r.get(0));
                if let Some(event_id) = open {
                    crate::pg::write_tx(&mut client, "人工关闭", |tx| events::pg::close_manually(tx, event_id, "设备员甲", "现场确认已修复")).expect("人工关闭");
                }
            }
            let incremental = event_snapshot(&mut client);
            // 在事务里把每台每项整链重算一遍，取快照后回滚（不提交）
            let mut transaction = client.transaction().expect("事务");
            for device in &devices {
                for (item_id, item_name) in &items {
                    events::pg::rebuild_item_events(&mut transaction, device.id, *item_id, item_name, "对照", None).expect("整链重算");
                }
            }
            let full = event_snapshot(&mut transaction);
            transaction.rollback().expect("回滚");
            assert_eq!(incremental, full, "第 {imported} 条导入后，增量重算与整链重算的事件链不一致");
        }
    }
    assert!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state!='retracted'") > MIN_EVENTS, "场景要造出足够多的事件");
}
