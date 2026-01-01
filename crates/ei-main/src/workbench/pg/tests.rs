//! 工作台 PostgreSQL 版（心跳三个函数）的用例：与 SQLite 版对拍逐条记账、恢复、告警、清理；再测心跳同时到只记一次恢复。

use super::*;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::tests::fixture;
use chrono::Duration;
use ei_core::calendar::factory_now;
use std::sync::{Arc, Barrier};

type HeartbeatRow = (String, String, i64, String, f64);
type OutageRow = (String, String, Option<String>);

fn heartbeats_sqlite(connection: &rusqlite::Connection) -> Vec<HeartbeatRow> {
    connection
        .prepare("SELECT sent_at, received_at, backlog, watermark, skew_low_seconds FROM ferry_heartbeats ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn heartbeats_pg(client: &mut postgres::Client) -> Vec<HeartbeatRow> {
    client
        .query("SELECT sent_at, received_at, backlog, watermark, skew_low_seconds FROM ferry_heartbeats ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect()
}

fn outages_sqlite(connection: &rusqlite::Connection) -> Vec<OutageRow> {
    connection
        .prepare("SELECT down_since, detected_at, recovered_at FROM ferry_link_outages ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn outages_pg(client: &mut postgres::Client) -> Vec<OutageRow> {
    client
        .query("SELECT down_since, detected_at, recovered_at FROM ferry_link_outages ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

fn recovery_audits_sqlite(connection: &rusqlite::Connection) -> Vec<String> {
    connection
        .prepare("SELECT detail FROM audit_log WHERE action='摆渡链路恢复' ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn recovery_audits_pg(client: &mut postgres::Client) -> Vec<String> {
    client.query("SELECT detail FROM audit_log WHERE action='摆渡链路恢复' ORDER BY id", &[]).unwrap().iter().map(|r| r.get(0)).collect()
}

/// 两边各记一次未恢复的链路中断（down_since 一小时前）。
fn open_outage(connection: &rusqlite::Connection, client: &mut postgres::Client, now: &FactoryTime) {
    let (down_since, detected_at) = (moment_text(&(*now - Duration::hours(1))), moment_text(&(*now - Duration::minutes(20))));
    connection.execute("INSERT INTO ferry_link_outages(down_since, detected_at) VALUES (?,?)", [&down_since, &detected_at]).unwrap();
    client.execute("INSERT INTO ferry_link_outages(down_since, detected_at) VALUES ($1,$2)", &[&down_since, &detected_at]).unwrap();
}

#[test]
fn 逐条记账_中断恢复_时钟告警_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let mut client = db.app_client();
    let now = factory_now();
    assert_eq!(clock_skew_alarm(&mut client).unwrap(), None);
    open_outage(&fx.connection, &mut client, &now);
    // 第一次心跳记恢复；第二次没有未恢复的中断，只记账；第三次采集端时钟快 100 秒，触发告警
    let beats = [
        (now - Duration::seconds(30), 5, now),
        (now - Duration::seconds(2), 0, now + Duration::minutes(5)),
        (now + Duration::minutes(6) + Duration::seconds(100), 0, now + Duration::minutes(6)),
    ];
    for (sent_at, backlog, at) in beats {
        let mark = moment_text(&(sent_at - Duration::minutes(1)));
        crate::workbench::log_heartbeat(&fx.connection, &sent_at, backlog, &mark, &at).unwrap();
        write_tx(&mut client, "测试心跳记账", |tx| log_heartbeat(tx, &sent_at, backlog, &mark, &at)).unwrap();
        assert_eq!(heartbeats_pg(&mut client), heartbeats_sqlite(&fx.connection));
        assert_eq!(outages_pg(&mut client), outages_sqlite(&fx.connection));
        assert_eq!(recovery_audits_pg(&mut client), recovery_audits_sqlite(&fx.connection));
        assert_eq!(clock_skew_alarm(&mut client).unwrap(), crate::workbench::clock_skew_alarm(&fx.connection).unwrap());
    }
    assert_eq!(recovery_audits_pg(&mut client).len(), 1);
    assert!(clock_skew_alarm(&mut client).unwrap().is_some());
}

#[test]
fn 清理旧心跳_早于30天的删掉但总留最新一条_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let mut client = db.app_client();
    let now = factory_now();
    // 一批旧心跳（全都早于 30 天）：清理后只剩最新一条
    for days in [45, 40, 35, 31] {
        let at = now - Duration::days(days);
        crate::workbench::log_heartbeat(&fx.connection, &at, 0, &moment_text(&at), &at).unwrap();
        write_tx(&mut client, "造心跳", |tx| log_heartbeat(tx, &at, 0, &moment_text(&at), &at)).unwrap();
    }
    let expected = crate::workbench::purge_old_heartbeats(&fx.connection, &now).unwrap();
    let got = write_tx(&mut client, "清理心跳", |tx| purge_old_heartbeats(tx, &now)).unwrap();
    assert_eq!((got, expected), (3, 3));
    assert_eq!(heartbeats_pg(&mut client), heartbeats_sqlite(&fx.connection));
    // 再来几条新的：30 天内的都留，旧的那条（已不是最新）删掉
    for days in [20, 1] {
        let at = now - Duration::days(days);
        crate::workbench::log_heartbeat(&fx.connection, &at, 0, &moment_text(&at), &at).unwrap();
        write_tx(&mut client, "造心跳", |tx| log_heartbeat(tx, &at, 0, &moment_text(&at), &at)).unwrap();
    }
    let expected = crate::workbench::purge_old_heartbeats(&fx.connection, &now).unwrap();
    let got = write_tx(&mut client, "清理心跳", |tx| purge_old_heartbeats(tx, &now)).unwrap();
    assert_eq!((got, expected), (1, 1));
    assert_eq!(heartbeats_pg(&mut client), heartbeats_sqlite(&fx.connection));
    assert_eq!(heartbeats_pg(&mut client).len(), 2);
}

/// 两条（多条）心跳同时到、都看见同一条未恢复的中断：恢复是条件更新，只有一条记得上，留痕也只有一条。
/// 分两种入口各测一遍：直接调 log_heartbeat（只靠条件更新），经 ferry_link::pg::record_heartbeat（另有链路行锁排队）。
#[test]
fn 心跳同时到_只记一次恢复() {
    let Some(db) = TestDb::create() else { return };
    let threads = 6;
    for via_record in [false, true] {
        let mut client = db.app_client();
        client.batch_execute("DELETE FROM ferry_link_outages").unwrap();
        let now = factory_now();
        client
            .execute(
                "INSERT INTO ferry_link_outages(down_since, detected_at) VALUES ($1,$2)",
                &[&moment_text(&(now - Duration::hours(2))), &moment_text(&(now - Duration::hours(1)))],
            )
            .unwrap();
        let before = recovery_audits_pg(&mut client).len();
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let (barrier, mut client) = (barrier.clone(), db.app_client());
                std::thread::spawn(move || {
                    let sent_at = now - Duration::seconds(i as i64);
                    barrier.wait();
                    if via_record {
                        let beat = serde_json::json!({ "sent_at": moment_text(&sent_at), "watermark": moment_text(&sent_at), "unpacked_records": 0 });
                        write_tx(&mut client, "并发心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &beat)).unwrap();
                    } else {
                        write_tx(&mut client, "并发心跳记账", |tx| log_heartbeat(tx, &sent_at, 0, &moment_text(&sent_at), &now)).unwrap();
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let outages = outages_pg(&mut client);
        assert_eq!(outages.len(), 1);
        assert!(outages[0].2.is_some(), "中断已恢复");
        assert_eq!(recovery_audits_pg(&mut client).len() - before, 1, "只记一次恢复（经 record_heartbeat：{via_record}）");
    }
}

// ---------------------------------------------------------------------------------------------
// 工作台五张卡、免检确认与延期、ERP 单号补录、断流判定与补判（#42 其余函数）
// ---------------------------------------------------------------------------------------------

use crate::pg::sqlite_copy::copy_rows;
use crate::tests::{Fixture, first_item_name, submission};
use chrono::{NaiveDate, NaiveTime};
use ei_core::calendar::{Shift, at, shift_times};

/// 工作台取数要用的表（按外键依赖顺序）。
const BENCH_TABLES: [&str; 15] = [
    "templates",
    "template_items",
    "template_versions",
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
];

fn copy_tables(fx: &Fixture, db: &TestDb, tables: &[&str]) {
    let mut migrator = db.migrator_client();
    for table in tables {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
}

/// 经导入造一条进行中的异常事件（与真实链路同一入口），返回事件编号。
fn open_event(fx: &Fixture, code: &str, uuid: &str, days_ago: i64) -> i64 {
    let device = fx.backdate(&fx.device(code), days_ago + 2);
    let item = first_item_name(fx, &device);
    let day = factory_now().date_naive() - Duration::days(days_ago);
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&submission(fx, &device, uuid, day, Shift::Early, received, &[&item]));
    fx.connection
        .query_row("SELECT id FROM abnormal_events WHERE device_id=? AND state='open' ORDER BY id DESC LIMIT 1", [device.id], |row| row.get(0))
        .unwrap()
}

/// 给设备设一个免检区间（SQLite 版 devices::set_status），返回区间编号。
fn set_exemption(fx: &Fixture, device_id: i64, status: &str, first_day: NaiveDate, last_day: Option<NaiveDate>) -> i64 {
    crate::devices::set_status(&fx.connection, device_id, status, first_day, last_day, "测试", "测试").unwrap();
    fx.connection.query_row("SELECT MAX(id) FROM device_status_periods WHERE device_id=?", [device_id], |row| row.get(0)).unwrap()
}

/// 两边的链路行都写成「最近一次心跳在 last、积压 backlog」。
fn set_last_heartbeat_both(fx: &Fixture, client: &mut postgres::Client, last: &FactoryTime, backlog: i64) {
    fx.connection
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,?1,?1,?1,?2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=?1, collector_sent_at=?1, watermark=?1, unpacked_records=?2",
            rusqlite::params![moment_text(last), backlog],
        )
        .unwrap();
    client
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,$1,$1,$1,$2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=$1, collector_sent_at=$1, watermark=$1, unpacked_records=$2",
            &[&moment_text(last), &backlog],
        )
        .unwrap();
}

fn audits_sqlite(connection: &rusqlite::Connection, action: &str) -> Vec<String> {
    connection
        .prepare("SELECT detail FROM audit_log WHERE action=? ORDER BY id")
        .unwrap()
        .query_map([action], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn audits_pg(client: &mut postgres::Client, action: &str) -> Vec<String> {
    client.query("SELECT detail FROM audit_log WHERE action=$1 ORDER BY id", &[&action]).unwrap().iter().map(|r| r.get(0)).collect()
}

fn json<T: serde::Serialize>(value: &T) -> serde_json::Value {
    serde_json::to_value(value).unwrap()
}

/// 工作台场景（SQLite 版造数据）：三条进行中异常（两个事业部）、四条标红（含已复核、已初核的高危）、一个本日到期的闲置区间、
/// 一个长期封存区间、几台设备建档前推（有上一班漏检）、链路行与失败任务。返回（精密加工事业部范围, 全厂范围）。
fn bench_scenario(fx: &Fixture, now: &FactoryTime) -> (Scope, Scope) {
    open_event(fx, "101-01", "uuid-pgbench-ev-1", 3);
    open_event(fx, "101-02", "uuid-pgbench-ev-2", 1);
    open_event(fx, "201-01", "uuid-pgbench-ev-3", 2);
    let (jj, zp) = (fx.device("101-01"), fx.device("201-01"));
    let submission_id: i64 = fx.connection.query_row("SELECT MIN(id) FROM submissions", [], |r| r.get(0)).unwrap();
    let now_text = moment_text(now);
    for (device_id, risk, reviewed, staff_reviewed) in [
        (jj.id, "high", false, false),
        (jj.id, "medium", false, false),
        (zp.id, "high", false, false),
        (jj.id, "high", true, false),
        (jj.id, "high", false, true),
    ] {
        fx.connection
            .execute(
                "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at, staff_reviewed_at) VALUES (?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    submission_id,
                    device_id,
                    "测试标红",
                    "测试",
                    now_text,
                    risk,
                    reviewed.then(|| now_text.clone()),
                    staff_reviewed.then(|| now_text.clone())
                ],
            )
            .unwrap();
    }
    let today = now.date_naive();
    set_exemption(fx, fx.device("101-03").id, "闲置", today - Duration::days(3), Some(today));
    set_exemption(fx, fx.device("101-04").id, "封存", today - Duration::days(3), None);
    fx.backdate(&fx.device("201-02"), 5);
    fx.connection.execute("DELETE FROM task_queue", []).unwrap();
    let last = *now - Duration::minutes(10);
    fx.connection
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,?1,?1,?1,2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=?1, unpacked_records=2",
            [moment_text(&last)],
        )
        .unwrap();
    (Scope::divisions(vec!["精密加工事业部".into()]), Scope::whole_factory())
}

#[test]
fn 工作台五张卡各项统计_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = crate::tests::test_now();
    let scopes = bench_scenario(&fx, &now);
    copy_tables(&fx, &db, &BENCH_TABLES);
    // 两边各放一条失败任务（队列表 PostgreSQL 多两列，不抄，照样各插一条）
    fx.connection
        .execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at) VALUES ('import_package',50,'包','{}','failed','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
    let mut client = db.app_client();
    client
        .execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at) VALUES ('import_package',50,'包','{}','failed','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            &[],
        )
        .unwrap();
    for scope in [&scopes.0, &scopes.1] {
        assert_eq!(flag_counts(&mut client, scope).unwrap(), crate::workbench::flag_counts(&fx.connection, scope).unwrap());
        let devices_sqlite = crate::reporting::visible_devices(&fx.connection, scope).unwrap();
        let devices_pg = crate::reporting::pg::visible_devices(&mut client, scope).unwrap();
        assert_eq!(json(&devices_pg), json(&devices_sqlite));
        assert_eq!(
            json(&expiring_exemptions(&mut client, &devices_pg, &now).unwrap()),
            json(&crate::workbench::expiring_exemptions(&fx.connection, &devices_sqlite, &now).unwrap())
        );
        assert_eq!(
            json(&shift_reminders(&mut client, devices_pg.clone(), &now).unwrap()),
            json(&crate::workbench::shift_reminders(&fx.connection, devices_sqlite.clone(), &now).unwrap())
        );
        assert_eq!(
            json(&open_events_by_duration(&mut client, scope, &now).unwrap()),
            json(&crate::workbench::open_events_by_duration(&fx.connection, scope, &now).unwrap())
        );
        for with_queue in [false, true] {
            assert_eq!(
                json(&ferry_and_queue(&mut client, &now, with_queue).unwrap()),
                json(&crate::workbench::ferry_and_queue(&fx.connection, &now, with_queue).unwrap())
            );
            let expected = crate::workbench::build(&fx.connection, scope, devices_sqlite.clone(), &now, with_queue).unwrap();
            assert_eq!(json(&build(&mut client, scope, devices_pg.clone(), &now, with_queue).unwrap()), json(&expected));
        }
    }
    // 场景本身要有料，免得对拍的是一堆空
    let devices = crate::reporting::pg::visible_devices(&mut client, &scopes.1).unwrap();
    let whole = build(&mut client, &scopes.1, devices, &now, true).unwrap();
    assert_eq!(whole.open_event_total, 3);
    assert_eq!(whole.expiring.len(), 1, "本日到期的闲置区间提醒，长期封存不提醒");
    // 上一班交接后护栏还没过（如 16:30–18:30 跑测试）时本来就还没有漏检，只在护栏过了以后要求有
    let (day, shift) = ei_core::calendar::neighbor_shift(ei_core::calendar::shift_of(&now).0, ei_core::calendar::shift_of(&now).1, -1);
    let settled = now >= ei_core::calendar::shift_times(day, shift).missing_frozen_at();
    assert!(whole.flags_high >= 2 && (!settled || !whole.shifts.missing.is_empty()) && whole.ferry.waiting == Some(0));
    assert!(whole.ferry.problems.iter().any(|p| p.contains("采集端积压 2 条")) && whole.ferry.problems.iter().any(|p| p.contains("后台任务失败 1 个")));
    let devices = crate::reporting::pg::visible_devices(&mut client, &scopes.0).unwrap();
    let jj = build(&mut client, &scopes.0, devices, &now, false).unwrap();
    assert!(jj.flags_total < whole.flags_total && jj.open_event_total == 2);
}

type PeriodRow = (i64, String, Option<String>, Option<String>, Option<String>);

fn periods_sqlite(connection: &rusqlite::Connection) -> Vec<PeriodRow> {
    connection
        .prepare("SELECT id, first_day, last_day, planned_last_day, end_confirmed_by FROM device_status_periods ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn periods_pg(client: &mut postgres::Client) -> Vec<PeriodRow> {
    client
        .query("SELECT id, first_day, last_day, planned_last_day, end_confirmed_by FROM device_status_periods ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect()
}

fn publish_tasks_pg(client: &mut postgres::Client) -> i64 {
    client.query_one("SELECT COUNT(*) FROM task_queue WHERE kind='publish_config'", &[]).unwrap().get(0)
}

#[test]
fn 免检延期与确认_与sqlite版一致_延期排一条配置重发() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    fx.connection.execute("DELETE FROM task_queue", []).unwrap();
    let device = fx.device("101-01");
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).unwrap();
    let period_id = set_exemption(&fx, device.id, "闲置", last_day - Duration::days(20), Some(last_day));
    copy_tables(&fx, &db, &["templates", "template_items", "devices", "device_status_periods"]);
    let mut client = db.app_client();
    let get_both = |client: &mut postgres::Client, today: NaiveDate| {
        let sqlite = crate::workbench::active_dated_exemption(&fx.connection, device.id, period_id, today).unwrap();
        let pg = active_dated_exemption(client, device.id, period_id, today).unwrap();
        assert_eq!(format!("{pg:?}"), format!("{sqlite:?}"));
        pg
    };
    assert!(get_both(&mut client, last_day + Duration::days(1)).is_none(), "已过止期：不是可操作对象");
    assert!(get_both(&mut client, last_day - Duration::days(30)).is_none(), "还没生效：不是可操作对象");
    assert!(active_dated_exemption(&mut client, device.id + 1, period_id, last_day).unwrap().is_none(), "设备对不上");
    let period = get_both(&mut client, last_day).unwrap();
    // 延期天数不在可选范围：两边都拒
    assert!(crate::workbench::extend_exemption(&fx.connection, &period, 5, &device.code, "测试员").is_err());
    assert!(write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 5, &device.code, "测试员")).is_err());
    let expected = crate::workbench::extend_exemption(&fx.connection, &period, 3, &device.code, "测试员").unwrap();
    let got = write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 3, &device.code, "测试员")).unwrap();
    assert_eq!(got, expected);
    assert_eq!(periods_pg(&mut client), periods_sqlite(&fx.connection));
    assert_eq!(audits_pg(&mut client, "免检一键延期"), audits_sqlite(&fx.connection, "免检一键延期"));
    assert_eq!(publish_tasks_pg(&mut client), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='publish_config'"), 1);
    // 延期后重新取对象再确认
    let period = get_both(&mut client, last_day).unwrap();
    let expected = crate::workbench::confirm_exemption_end(&fx.connection, &period, &device.code, "测试员").unwrap();
    let got = write_tx(&mut client, "确认", |tx| confirm_exemption_end(tx, &period, &device.code, "测试员")).unwrap();
    assert_eq!(got, expected);
    assert_eq!(periods_pg(&mut client), periods_sqlite(&fx.connection));
    assert_eq!(audits_pg(&mut client, "确认免检按期结束"), audits_sqlite(&fx.connection, "确认免检按期结束"));
    // 再延一次：清掉确认，配置重发任务还没了结，不重复排
    let period = get_both(&mut client, last_day).unwrap();
    write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 1, &device.code, "测试员")).unwrap();
    assert_eq!(publish_tasks_pg(&mut client), 1, "同对象有未了结的任务就不重复排");
    let confirmed: Option<String> = client.query_one("SELECT end_confirmed_at FROM device_status_periods WHERE id=$1", &[&period_id]).unwrap().get(0);
    assert!(confirmed.is_none(), "延期后清掉确认");
    // 拿着旧对象（止期已变）再延期或确认：条件更新改不到，报已被处理
    assert!(write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 1, &device.code, "测试员")).is_err());
    assert!(write_tx(&mut client, "确认", |tx| confirm_exemption_end(tx, &period, &device.code, "测试员")).is_err());
}

#[test]
fn 两人同时点延期或确认_只成一个() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = fx.device("101-01");
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).unwrap();
    let period_id = set_exemption(&fx, device.id, "闲置", last_day - Duration::days(20), Some(last_day));
    copy_tables(&fx, &db, &["templates", "template_items", "devices", "device_status_periods"]);
    let threads = 6;
    for confirm in [false, true] {
        let mut client = db.app_client();
        let period = active_dated_exemption(&mut client, device.id, period_id, last_day).unwrap().unwrap();
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let (barrier, mut client, period, code) = (barrier.clone(), db.app_client(), period.clone(), device.code.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    let actor = format!("员工{i}");
                    if confirm {
                        write_tx(&mut client, "并发确认", |tx| confirm_exemption_end(tx, &period, &code, &actor).map(|_| ())).is_ok()
                    } else {
                        write_tx(&mut client, "并发延期", |tx| extend_exemption(tx, &period, 3, &code, &actor).map(|_| ())).is_ok()
                    }
                })
            })
            .collect();
        let succeeded = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(succeeded, 1, "只成一个（确认：{confirm}）");
        let action = if confirm { "确认免检按期结束" } else { "免检一键延期" };
        assert_eq!(audits_pg(&mut client, action).len(), 1, "只留一条痕（{action}）");
        let last: String = client.query_one("SELECT last_day FROM device_status_periods WHERE id=$1", &[&period_id]).unwrap().get(0);
        assert_eq!(last, (last_day + Duration::days(3)).to_string(), "只延了一次，没叠成多次");
    }
    assert_eq!(publish_tasks_pg(&mut db.app_client()), 1, "配置重发只排一条");
}

type ErpResult = (bool, String, String);

#[test]
fn erp单号补录_与sqlite版一致_同时填只记一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let event_id = open_event(&fx, "101-01", "uuid-pgbench-erp-1", 1);
    copy_tables(&fx, &db, &BENCH_TABLES);
    let mut client = db.app_client();
    for input in ["WX-1", " WX-1 ", "  WX-2", "", ""] {
        let expected: ErpResult = crate::workbench::save_erp_order(&fx.connection, event_id, input, "测试员").unwrap();
        let got: ErpResult = write_tx(&mut client, "补录", |tx| save_erp_order(tx, event_id, input, "测试员")).unwrap();
        assert_eq!(got, expected, "输入「{input}」");
    }
    assert_eq!(audits_pg(&mut client, "补录 ERP 单号"), audits_sqlite(&fx.connection, "补录 ERP 单号"));
    assert_eq!(audits_pg(&mut client, "补录 ERP 单号").len(), 3);
    assert!(write_tx(&mut client, "补录", |tx| save_erp_order(tx, event_id + 999, "X", "测试员")).is_err(), "没有这条事件");
    // 几个人同时填同一个单号：锁设备后比较原值，只记一次改动
    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, mut client) = (barrier.clone(), db.app_client());
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发补录", |tx| save_erp_order(tx, event_id, "WX-9", "测试员")).unwrap().0
            })
        })
        .collect();
    assert_eq!(handles.into_iter().map(|h| h.join().unwrap()).filter(|changed| *changed).count(), 1);
    let audits = audits_pg(&mut client, "补录 ERP 单号");
    assert_eq!(audits.len(), 4);
    assert!(audits[3].ends_with("（空） → WX-9"), "{}", audits[3]);
}

fn outage_rows_pg(client: &mut postgres::Client) -> Vec<(String, String, Option<String>, Option<String>)> {
    client
        .query("SELECT down_since, detected_at, recovered_at, rejudge_detail FROM ferry_link_outages ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

fn outage_rows_sqlite(connection: &rusqlite::Connection) -> Vec<(String, String, Option<String>, Option<String>)> {
    connection
        .prepare("SELECT down_since, detected_at, recovered_at, rejudge_detail FROM ferry_link_outages ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn link_notices_pg(client: &mut postgres::Client) -> Vec<(String, String)> {
    client
        .query("SELECT body, dedupe_key FROM notifications WHERE kind='摆渡链路中断' ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect()
}

fn link_notices_sqlite(connection: &rusqlite::Connection) -> Vec<(String, String)> {
    connection
        .prepare("SELECT body, dedupe_key FROM notifications WHERE kind='摆渡链路中断' ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn 判链路中断_每次中断只记一次_恢复后再断另记_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let mut client = db.app_client();
    let last = at(NaiveDate::from_ymd_opt(2030, 3, 1).unwrap(), NaiveTime::from_hms_opt(8, 0, 0).unwrap());
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    let check_both = |client: &mut postgres::Client, now: FactoryTime| {
        let expected = crate::workbench::check_link(&fx.connection, &now).unwrap();
        let suspected = link_down_suspected(client, &now).unwrap();
        let got = write_tx(client, "判中断", |tx| check_link(tx, &now)).unwrap();
        assert_eq!((got, suspected), (expected, expected), "{now}");
        assert_eq!(outage_rows_pg(client), outage_rows_sqlite(&fx.connection));
        assert_eq!(link_notices_pg(client), link_notices_sqlite(&fx.connection));
        assert_eq!(audits_pg(client, "摆渡链路中断"), audits_sqlite(&fx.connection, "摆渡链路中断"));
        got
    };
    assert!(!check_both(&mut client, last), "从没收到过心跳：不判");
    set_last_heartbeat_both(&fx, &mut client, &last, 0);
    assert!(!check_both(&mut client, last + Duration::minutes(timeout)), "没超时不判");
    let later = last + Duration::minutes(timeout + 5);
    assert!(check_both(&mut client, later), "超时判中断");
    assert!(!check_both(&mut client, later + Duration::minutes(30)), "同一次中断不重复记");
    let back = later + Duration::minutes(60);
    crate::workbench::log_heartbeat(&fx.connection, &back, 0, &moment_text(&back), &back).unwrap();
    write_tx(&mut client, "心跳", |tx| log_heartbeat(tx, &back, 0, &moment_text(&back), &back)).unwrap();
    set_last_heartbeat_both(&fx, &mut client, &back, 0);
    assert!(check_both(&mut client, back + Duration::minutes(timeout + 1)), "再断另记");
    assert_eq!(link_notices_pg(&mut client).len(), 2);
    // 定时职责：已有未恢复的中断，预查为假、不开写事务；旧心跳照样清理
    let far = back + Duration::days(crate::workbench::HEARTBEAT_RETENTION_DAYS + 2);
    link_duties(&mut client, &far).unwrap();
    assert_eq!(outage_rows_pg(&mut client).len(), 2);
}

#[test]
fn 几个执行者同时判链路中断_只开一段_通知与留痕各一条() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let last = factory_now() - Duration::hours(3);
    client.execute("INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$1,0)", &[&moment_text(&last)]).unwrap();
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (barrier, mut client) = (barrier.clone(), db.app_client());
            std::thread::spawn(move || {
                let now = factory_now();
                barrier.wait();
                if i % 2 == 0 {
                    link_duties(&mut client, &now).unwrap();
                    false
                } else {
                    write_tx(&mut client, "并发判中断", |tx| check_link(tx, &now)).unwrap()
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(outage_rows_pg(&mut client).len(), 1, "只开一段");
    assert_eq!(link_notices_pg(&mut client).len(), 1);
    assert_eq!(audits_pg(&mut client, "摆渡链路中断").len(), 1);
}

/// 断流补判场景（SQLite 版造数据）：101-01 建档前推 4 天；一次已恢复的中断（30 小时前断流）；恢复后的心跳先报积压 3 再报 0。
fn rejudge_scenario(fx: &Fixture) -> FactoryTime {
    fx.backdate(&fx.device("101-01"), 4);
    let now = factory_now();
    let down_since = moment_text(&(now - Duration::hours(30)));
    fx.connection
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES (?,?,?)",
            rusqlite::params![down_since, down_since, moment_text(&(now - Duration::hours(1)))],
        )
        .unwrap();
    fx.connection
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,?1,?1,0) ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=?1, watermark=?1",
            [moment_text(&now)],
        )
        .unwrap();
    fx.connection
        .execute(
            "INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,3,?1,0)",
            [moment_text(&(now - Duration::minutes(30)))],
        )
        .unwrap();
    now
}

fn verdicts_pg(client: &mut postgres::Client) -> Vec<(i64, String, String)> {
    client
        .query("SELECT device_id, biz_date, shift_key FROM missed_shift_verdicts ORDER BY device_id, biz_date COLLATE \"C\", shift_key COLLATE \"C\"", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
}

fn verdicts_sqlite(connection: &rusqlite::Connection) -> Vec<(i64, String, String)> {
    connection
        .prepare("SELECT device_id, biz_date, shift_key FROM missed_shift_verdicts ORDER BY device_id, biz_date, shift_key")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn 断流恢复且积压导完后补判_与sqlite版一致_只补判一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = rejudge_scenario(&fx);
    copy_tables(&fx, &db, &[&BENCH_TABLES[..], &["ferry_link_outages"]].concat());
    let mut client = db.app_client();
    let ready_ids = |client: &mut postgres::Client| outages_ready_to_rejudge(client).unwrap().iter().map(|o| o.id).collect::<Vec<_>>();
    let ready_ids_sqlite = || crate::workbench::outages_ready_to_rejudge(&fx.connection).unwrap().iter().map(|o| o.id).collect::<Vec<_>>();
    assert!(ready_ids(&mut client).is_empty() && ready_ids_sqlite().is_empty(), "采集端还有积压：先不补判");
    let beat = moment_text(&(now - Duration::minutes(5)));
    fx.connection.execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,0,?1,0)", [&beat]).unwrap();
    client.execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES ($1,$1,0,$1,0)", &[&beat]).unwrap();
    // 主系统还有排着的导入任务：两边都不补判
    crate::worker::queue::enqueue(&mut client, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").unwrap();
    assert!(ready_ids(&mut client).is_empty(), "还有导入任务排着：先不补判");
    client.execute("DELETE FROM task_queue", &[]).unwrap();
    assert_eq!(ready_ids(&mut client), ready_ids_sqlite());
    assert_eq!(ready_ids(&mut client).len(), 1);
    let expected = crate::workbench::freeze_with_rejudge(&fx.connection, &now).unwrap();
    let got = freeze_with_rejudge(&mut client, &now).unwrap();
    assert_eq!(got, expected);
    assert!(got > 0, "断流期间的漏检冻结下来");
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx.connection));
    assert_eq!(outage_rows_pg(&mut client), outage_rows_sqlite(&fx.connection));
    assert_eq!(audits_pg(&mut client, "断流后补跑漏检判定"), audits_sqlite(&fx.connection, "断流后补跑漏检判定"));
    assert_eq!(freeze_with_rejudge(&mut client, &now).unwrap(), 0);
    assert_eq!(audits_pg(&mut client, "断流后补跑漏检判定").len(), 1, "同一次中断只补判一次");
    // 直接对已补判的中断再记一次：条件更新改不到
    let outage = Outage { id: client.query_one("SELECT id FROM ferry_link_outages", &[]).unwrap().get(0), down_since: String::new() };
    assert!(!write_tx(&mut client, "补判记录", |tx| mark_rejudged(tx, &outage, 0)).unwrap());
}

#[test]
fn 几个执行者同时补判_补判只记一次_漏检结论不重复() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = rejudge_scenario(&fx);
    fx.connection
        .execute(
            "INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,0,?1,0)",
            [moment_text(&(now - Duration::minutes(5)))],
        )
        .unwrap();
    copy_tables(&fx, &db, &[&BENCH_TABLES[..], &["ferry_link_outages"]].concat());
    let expected = crate::workbench::freeze_with_rejudge(&fx.connection, &now).unwrap();
    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, mut client) = (barrier.clone(), db.app_client());
            std::thread::spawn(move || {
                barrier.wait();
                freeze_with_rejudge(&mut client, &now).unwrap()
            })
        })
        .collect();
    let frozen: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    let mut client = db.app_client();
    assert_eq!(frozen, expected, "各执行者冻结条数之和 = 单独跑一次的条数（结论不重复）");
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx.connection));
    assert_eq!(audits_pg(&mut client, "断流后补跑漏检判定").len(), 1, "补判只记一次");
    let rejudged: i64 = client.query_one("SELECT COUNT(*) FROM ferry_link_outages WHERE rejudged_at IS NOT NULL", &[]).unwrap().get(0);
    assert_eq!(rejudged, 1);
}
