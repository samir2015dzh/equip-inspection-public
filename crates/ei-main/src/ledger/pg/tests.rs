//! 判定引擎 PostgreSQL 版的用例：拿 SQLite 版（现行口径的标尺）造多台设备多天的按时/提前/逾期/漏检/免检/封存/改判，
//! 抄进 PostgreSQL 后逐班对拍判定与统计、对拍冻结结果；再测并发冻结只出一份结论、冻结与同班导入并发不误冻、
//! 同一班并发申报与并发改判只成功一次。

use super::*;
use crate::ferry_import::Outcome;
use crate::ledger::{self, ShiftState};
use crate::monthly_package::month_sealed_at;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::tests::{Fixture, fixture, submission};
use chrono::Duration;
use ei_core::calendar::{days_between, factory_now, inspection_month_of, moment_text, shift_times};
use std::collections::HashSet;
use std::sync::{Arc, Barrier};
use std::time::Instant;

const CODES: [&str; 5] = ["101-01", "101-02", "101-03", "101-04", "201-01"];

/// 抄进 PostgreSQL 的表（按外键先后）。
const TABLES: [&str; 10] = [
    "templates",
    "devices",
    "device_shift_plans",
    "device_status_periods",
    "submissions",
    "shift_exceptions",
    "missed_shift_verdicts",
    "ferry_link",
    "monthly_packages",
    "post_close_adjustments",
];

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 33
    }
}

/// 造场景（全用 SQLite 版的真实入口）：5 台设备（含只检早班的、另一事业部的），backdate 天建档；
/// 近 days 天每台每班随机：按时、提前填写、窗口后本班内逾期、班后迟交、超出迟交护栏（不算完成）、事后补报免检、什么都没有。
/// 另有：两台设班组、一台改应检班次、一台封存一段（事后补设，不追溯）、一台明天起封存；收到过心跳（水位线 30 小时前）。
/// freeze 为真时：先冻结一轮，再让几班合格迟交晚到（改判），最后把一台设备调拨到别的事业部（归属按固化的算）。
fn scenario(fx: &Fixture, backdate: i64, days: i64, seed: u64, freeze: bool) -> Vec<Device> {
    let now = factory_now();
    let today = now.date_naive();
    let mut devices: Vec<Device> = CODES.iter().map(|code| fx.backdate(&fx.device(code), backdate)).collect();
    crate::devices::set_team(&fx.connection, devices[0].id, "一班组", "测试").unwrap();
    crate::devices::set_team(&fx.connection, devices[1].id, "二班组", "测试").unwrap();
    crate::devices::set_shift_plan(&fx.connection, devices[1].id, "early,mid", today - Duration::days(4), "测试", "改两班").unwrap();
    crate::devices::set_status(&fx.connection, devices[2].id, "封存", today - Duration::days(6), Some(today - Duration::days(3)), "测试封存", "测试").unwrap();
    crate::devices::set_status(&fx.connection, devices[3].id, "闲置", today + Duration::days(1), None, "测试闲置", "测试").unwrap();
    devices = CODES.iter().map(|code| fx.device(code)).collect();
    fx.connection
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,?,?,?,0)",
            [moment_text(&now), moment_text(&now), moment_text(&(now - Duration::hours(30)))],
        )
        .unwrap();
    let mut random = Lcg(seed);
    let mut skipped = Vec::new();
    let mut slot = 0;
    for day in days_between(today - Duration::days(days), today - Duration::days(1)) {
        for shift in SHIFTS_IN_ORDER {
            for device in &devices {
                slot += 1;
                let times = shift_times(day, shift);
                let roll = random.next() % 100;
                let received = match roll {
                    0..35 => Some(times.starts_at + Duration::minutes(30)),
                    35..45 => Some(times.starts_at - Duration::minutes(20)),
                    45..53 => Some(times.window_closes_at + Duration::minutes(10)),
                    53..60 => Some(times.ends_at + Duration::minutes(30)),
                    60..65 => Some(times.late_guard_ends_at + Duration::hours(1)),
                    65..72 => {
                        if times.ends_at < now {
                            ledger::declare_exception(&fx.connection, device, day, shift, "停机维修", "测试设备员", &now).unwrap();
                        }
                        None
                    }
                    _ => {
                        skipped.push((device.clone(), day, shift));
                        None
                    }
                };
                if let Some(received) = received.filter(|at| *at < now - Duration::minutes(1)) {
                    let record = submission(fx, device, &format!("uuid-ledger-{seed}-{slot:05}"), day, shift, received, &[]);
                    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
                }
            }
        }
    }
    if freeze {
        ledger::freeze_missed_shifts(&fx.connection, &now).unwrap();
        // 被冻结的班有几班收到护栏内的合格迟交（摆渡晚到）：改判为逾期补填
        for (index, (device, day, shift)) in skipped.iter().enumerate().filter(|(i, _)| i % 4 == 0) {
            let received = shift_times(*day, *shift).ends_at + Duration::minutes(50);
            if received < now - Duration::minutes(1) {
                let record = submission(fx, device, &format!("uuid-ledger-late-{seed}-{index:05}"), *day, *shift, received, &[]);
                assert!(matches!(fx.import(&record), Outcome::Imported(..)));
            }
        }
    }
    fx.connection.execute("UPDATE devices SET division='调入事业部' WHERE id=?", [devices[4].id]).unwrap();
    CODES.iter().map(|code| fx.device(code)).collect()
}

/// 把场景的表抄进 PostgreSQL。
fn copy_scenario(fx: &Fixture, db: &TestDb) {
    let mut migrator = db.migrator_client();
    for table in TABLES {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
}

fn tally_json(tally: &PeriodTally) -> serde_json::Value {
    let by_device: BTreeMap<i64, _> = tally.by_device.iter().map(|(id, t)| (*id, t)).collect();
    serde_json::json!({ "by_device": by_device, "by_division": tally.by_division, "by_team": tally.by_team, "overall": tally.overall })
}

type VerdictSnapshot = Vec<(i64, String, String, String, String, String)>;
type AdjustmentSnapshot = Vec<(String, String, String, String)>;

fn verdicts_sqlite(fx: &Fixture) -> VerdictSnapshot {
    let mut statement =
        fx.connection.prepare("SELECT device_id, biz_date, shift_key, division, team, state FROM missed_shift_verdicts ORDER BY 1,2,3").unwrap();
    statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn verdicts_pg(client: &mut Client) -> VerdictSnapshot {
    client
        .query("SELECT device_id, biz_date, shift_key, division, team, state FROM missed_shift_verdicts ORDER BY device_id, biz_date COLLATE \"C\", shift_key COLLATE \"C\"", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5)))
        .collect()
}

fn adjustments_sqlite(fx: &Fixture) -> AdjustmentSnapshot {
    let mut statement = fx.connection.prepare("SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY 1,3").unwrap();
    statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

fn adjustments_pg(client: &mut Client) -> AdjustmentSnapshot {
    client
        .query("SELECT month_label, kind, detail, actor FROM post_close_adjustments ORDER BY month_label COLLATE \"C\", detail COLLATE \"C\"", &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

/// 封账月的汇总包行（两边各插一行，冻结出封账后漏检时要被标为待出修订版）。
fn sealed_month_package(fx: &Fixture, day: NaiveDate) {
    fx.connection
        .execute(
            "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES (?,'v1.xlsx','x','测试')",
            [inspection_month_of(day).label()],
        )
        .unwrap();
}

#[test]
fn 逐班判定与统计_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let devices = scenario(&fx, 14, 10, 20261213, true);
    copy_scenario(&fx, &db);
    let mut client = db.app_client();
    let now = factory_now();
    let today = now.date_naive();
    let (first, last) = (today - Duration::days(12), today + Duration::days(1));
    let lite = ledger::ShiftLedger::load(&fx.connection, devices.clone(), first, last).unwrap();
    let pg = load(&mut client, devices.clone(), first, last).unwrap();
    assert_eq!(pg.ferry_watermark, lite.ferry_watermark);
    let mut seen = HashSet::new();
    for device in &devices {
        for day in days_between(first, last) {
            for shift in SHIFTS_IN_ORDER {
                let state = lite.state(device, day, shift, &now);
                seen.insert(state);
                assert_eq!(pg.state(device, day, shift, &now), state, "{} {day} {}", device.code, shift.key());
                assert_eq!(pg.attribution(device, day, shift, state), lite.attribution(device, day, shift, state));
                assert_eq!(pg.record(device.id, day, shift).map(|r| r.version_count), lite.record(device.id, day, shift).map(|r| r.version_count));
            }
        }
    }
    // 场景确实覆盖到了各种状态
    for state in [
        ShiftState::OnTime,
        ShiftState::Early,
        ShiftState::Late,
        ShiftState::Missing,
        ShiftState::ExemptBackfilled,
        ShiftState::ExemptDeviceStatus,
        ShiftState::NotRequired,
        ShiftState::AwaitingFerry,
    ] {
        assert!(seen.contains(&state), "场景里应有 {state:?}");
    }
    let expected = ledger::tally_period(&fx.connection, devices.clone(), first, last, &now).unwrap();
    let got = tally_period(&mut client, devices.clone(), first, last, &now).unwrap();
    assert_eq!(tally_json(&got), tally_json(&expected));
    assert!(expected.overall.missing > 0 && expected.overall.late > 0 && expected.overall.early > 0 && !expected.by_team.is_empty());
    assert!(expected.by_division.iter().any(|(division, _)| division == "调入事业部"), "调拨后的新班次记新事业部");
    let visible: HashMap<i64, NaiveDate> = [(devices[0].id, today - Duration::days(3)), (devices[4].id, today - Duration::days(5))].into();
    let expected = ledger::tally_period_visible(&fx.connection, devices.clone(), first, last, &now, &visible).unwrap();
    let got = tally_period_visible(&mut client, devices, first, last, &now, &visible).unwrap();
    assert_eq!(tally_json(&got), tally_json(&expected));
}

#[test]
fn 漏检冻结_与sqlite版一致_封账后判出的记期后调整_再跑一轮不重复() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = factory_now();
    let today = now.date_naive();
    // 往回看 40 天：最早那段一定落在已封账的点检月里
    let first_day = today - Duration::days(40);
    assert!(now >= month_sealed_at(&inspection_month_of(first_day)));
    let devices = scenario(&fx, 45, 8, 7, false);
    sealed_month_package(&fx, first_day);
    copy_scenario(&fx, &db);
    let mut client = db.app_client();
    let expected_unfrozen = ledger::unfrozen_missing_shifts(&fx.connection, &now, first_day, today).unwrap();
    let got_unfrozen = unfrozen_missing_shifts(&mut client, &now, first_day, today).unwrap();
    let key = |list: &[(Device, NaiveDate, Shift)]| -> Vec<(i64, NaiveDate, &'static str)> {
        let mut keys: Vec<_> = list.iter().map(|(d, day, s)| (d.id, *day, s.key())).collect();
        keys.sort();
        keys
    };
    assert_eq!(key(&got_unfrozen), key(&expected_unfrozen));
    let expected = ledger::freeze_missed_shifts_since(&fx.connection, &now, Some(first_day)).unwrap();
    let got = freeze_missed_shifts_since(&mut client, &now, Some(first_day)).unwrap();
    assert_eq!(got, expected);
    assert!(expected > 100, "40 天往回看，漏检不少：{expected}");
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx));
    assert_eq!(adjustments_pg(&mut client), adjustments_sqlite(&fx));
    assert!(!adjustments_sqlite(&fx).is_empty());
    let stale: i64 = client.query_one("SELECT stale FROM monthly_packages", &[]).unwrap().get(0);
    assert_eq!(stale, 1, "封账月汇总包标为待出修订版");
    // 冻结之后再统计，两边仍一致；再跑一轮什么都不冻
    let expected = ledger::tally_period(&fx.connection, devices.clone(), first_day, today, &now).unwrap();
    assert_eq!(tally_json(&tally_period(&mut client, devices, first_day, today, &now).unwrap()), tally_json(&expected));
    assert_eq!(freeze_missed_shifts(&mut client, &now).unwrap(), 0);
    assert!(unfrozen_missing_shifts(&mut client, &now, first_day, today).unwrap().is_empty());
}

#[test]
fn 两个执行者同时冻结_结论与期后调整都只有一份() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = factory_now();
    let first_day = now.date_naive() - Duration::days(40);
    scenario(&fx, 45, 4, 99, false);
    sealed_month_package(&fx, first_day);
    copy_scenario(&fx, &db);
    let expected = ledger::freeze_missed_shifts_since(&fx.connection, &now, Some(first_day)).unwrap();
    let threads = 3;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, mut client) = (barrier.clone(), db.app_client());
            std::thread::spawn(move || {
                barrier.wait();
                freeze_missed_shifts_since(&mut client, &now, Some(first_day)).unwrap()
            })
        })
        .collect();
    let total: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(total, expected, "几个执行者合起来只冻结一遍");
    let mut client = db.app_client();
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx));
    assert_eq!(adjustments_pg(&mut client), adjustments_sqlite(&fx), "期后调整不重复记");
}

#[test]
fn 冻结与同一班的记录刚好导入并发_锁下复核不误冻() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 5);
    let mut migrator = db.migrator_client();
    for table in ["templates", "devices", "device_shift_plans", "device_status_periods"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    let now = crate::tests::test_now();
    let yesterday = now.date_naive() - Duration::days(1);
    let mut client = db.app_client();
    // 计算段：此刻昨天三班都没有提交，都在待冻结名单里
    let candidates = unfrozen_missing_shifts(&mut client, &now, yesterday, yesterday).unwrap();
    assert_eq!(candidates.len(), 3);
    // 导入方：锁住设备、插入昨天早班的按时提交，等冻结方开始写之后再提交
    let barrier = Arc::new(Barrier::new(2));
    let importer = {
        let (barrier, mut client) = (barrier.clone(), db.app_client());
        let device_id = device.id;
        std::thread::spawn(move || {
            let mut tx = client.transaction().unwrap();
            assert!(lock_device(&mut tx, device_id).unwrap());
            let received = moment_text(&(shift_times(yesterday, Shift::Early).starts_at + Duration::minutes(30)));
            tx.execute(
                "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
                 VALUES ('uuid-race-0001',$1,$2,'early',1,'current','甲',$3,'on_time',$3,$4,'一部')",
                &[&device_id, &yesterday.to_string(), &received, &crate::ledger::SOURCE_COLLECTOR],
            )
            .unwrap();
            barrier.wait();
            std::thread::sleep(std::time::Duration::from_millis(400));
            tx.commit().unwrap();
        })
    };
    barrier.wait();
    let started = Instant::now();
    let frozen = write_tx(&mut client, "漏检冻结", |tx| freeze_batch(tx, &candidates, &now)).unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(300), "冻结方在设备锁上等到导入提交");
    importer.join().unwrap();
    assert_eq!(frozen, 2, "早班在锁下复核时已有提交，不冻结");
    let states: Vec<String> = verdicts_pg(&mut client).into_iter().map(|v| v.2).collect();
    assert_eq!(states, vec!["mid".to_string(), "night".to_string()]);
    let ledger = load(&mut client, vec![device.clone()], yesterday, yesterday).unwrap();
    assert_eq!(ledger.state(&device, yesterday, Shift::Early, &now), ShiftState::OnTime);
}

#[test]
fn 免检申报与漏检改判_与sqlite版一致_同一班并发申报只成功一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 5);
    let now = factory_now();
    let two_days_ago = now.date_naive() - Duration::days(2);
    let tomorrow = now.date_naive() + Duration::days(1);
    ledger::freeze_missed_shifts(&fx.connection, &now).unwrap();
    copy_scenario(&fx, &db);
    let mut client = db.app_client();
    let cases: [(NaiveDate, Shift, &str); 4] = [
        (two_days_ago, Shift::Mid, "停机维修"),
        (two_days_ago, Shift::Mid, "重复"),
        (tomorrow, Shift::Early, "计划停机"),
        (tomorrow + Duration::days(5), Shift::Early, "太远"),
    ];
    for (day, shift, reason) in cases {
        let expected = ledger::declare_exception(&fx.connection, &device, day, shift, reason, "测试设备员", &now).map_err(|e| e.to_string());
        let got = write_tx(&mut client, "免检申报", |tx| declare_exception(tx, &device, day, shift, reason, "测试设备员", &now)).map_err(|e| e.to_string());
        assert_eq!(got, expected, "{day} {reason}");
    }
    assert!(write_tx(&mut client, "空原因", |tx| declare_exception(tx, &device, tomorrow, Shift::Mid, "  ", "测试", &now)).is_err());
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx), "事后补报把已冻结的漏检改判留痕");
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='漏检改判'"), 1);
    // 同一班几人同时申报：设备锁上排队，只成功一次
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let day = two_days_ago;
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (barrier, mut client, device) = (barrier.clone(), db.app_client(), device.clone());
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发免检申报", |tx| declare_exception(tx, &device, day, Shift::Night, &format!("原因{i}"), "测试", &now)).is_ok()
            })
        })
        .collect();
    let succeeded = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(succeeded, 1);
    let night = count(&mut client, &format!("SELECT COUNT(*) FROM shift_exceptions WHERE device_id={} AND shift_key='night' AND biz_date='{day}'", device.id));
    assert_eq!(night, 1);
}

#[test]
fn 同一班并发改判_条件更新只成功一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 5);
    let now = factory_now();
    ledger::freeze_missed_shifts(&fx.connection, &now).unwrap();
    copy_scenario(&fx, &db);
    let day = (now.date_naive() - Duration::days(2)).to_string();
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|i| {
            let (barrier, mut client, day) = (barrier.clone(), db.app_client(), day.clone());
            let device_id = device.id;
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发改判", |tx| {
                    lock_device(tx, device_id)?;
                    overturn_verdict(tx, device_id, &day, Shift::Early, "逾期补填", &format!("迟交{i}"), "测试")
                })
                .unwrap()
            })
        })
        .collect();
    let changed = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(changed, 1);
    let mut client = db.app_client();
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='漏检改判'", &[]).unwrap().get(0);
    assert_eq!(audits, 1);
    // 与 SQLite 版同样改判一次后，结论表一致
    assert!(ledger::overturn_verdict(&fx.connection, device.id, &day, Shift::Early, "逾期补填", "迟交", "测试").unwrap());
    assert_eq!(verdicts_pg(&mut client), verdicts_sqlite(&fx));
}
