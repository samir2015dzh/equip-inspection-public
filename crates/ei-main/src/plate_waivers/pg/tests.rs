//! 铭牌豁免 PostgreSQL 版的用例：同一串设定/撤销/到期补记操作在 SQLite 版与 PostgreSQL 版上各跑一遍逐条对拍；
//! 铭牌编号核对三种结论对拍；两人同时撤销同一条、同时给同一台设备设定、两个后台同时补记到期，都只成一个。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::tests::{Fixture, fixture, submission};
use crate::{devices, plate_waivers};
use chrono::Duration;
use ei_core::calendar::{factory_now, parse_moment, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use std::sync::{Arc, Barrier};

/// 一步操作。
#[derive(Clone)]
enum Op {
    Set { device: usize, days: i64, reason: &'static str, at: Duration },
    Revoke { device: usize, waiver: i64, note: &'static str, at: Duration },
    Expire { at: Duration },
}

type WaiverRow = (i64, i64, String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>);

const WAIVER_SNAPSHOT: &str = "SELECT id, device_id, starts_at, ends_at, reason, set_by, ended_at, end_kind, ended_by, end_note FROM plate_waivers ORDER BY id";

fn sqlite_waivers(fx: &Fixture) -> Vec<WaiverRow> {
    let mut statement = fx.connection.prepare(WAIVER_SNAPSHOT).expect("快照");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))
        .expect("快照")
        .collect::<Result<_, _>>()
        .expect("快照")
}

fn pg_waivers(client: &mut Client) -> Vec<WaiverRow> {
    client
        .query(WAIVER_SNAPSHOT, &[])
        .expect("快照")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6), r.get(7), r.get(8), r.get(9)))
        .collect()
}

fn sqlite_audit(fx: &Fixture, after: i64) -> Vec<(String, String, String)> {
    let mut statement = fx.connection.prepare("SELECT actor, action, detail FROM audit_log WHERE id>? ORDER BY id").expect("留痕");
    statement.query_map([after], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("留痕").collect::<Result<_, _>>().expect("留痕")
}

fn pg_audit(client: &mut Client) -> Vec<(String, String, String)> {
    client.query("SELECT actor, action, detail FROM audit_log ORDER BY id", &[]).expect("留痕").iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect()
}

/// 把设备档案抄进 PostgreSQL（迁移账号抄，应用账号用）。
fn copy_devices(fx: &Fixture, db: &TestDb) {
    let mut migrator = db.migrator_client();
    for table in ["templates", "template_items", "devices"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
}

/// 结果写成可比的文字：成功写返回值，失败写报错的第一层文字（页面当场显示的就是它）。
fn outcome<T: std::fmt::Debug, E: std::fmt::Display>(result: Result<T, E>) -> String {
    match result {
        Ok(value) => format!("成功 {value:?}"),
        Err(error) => format!("失败 {error}"),
    }
}

#[test]
fn 设定撤销到期补记_与sqlite版逐条一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    copy_devices(&fx, &db);
    let mut client = db.app_client();
    let audit_baseline = fx.count("SELECT COALESCE(MAX(id),0) FROM audit_log");
    let mut sqlite_devices: Vec<Device> = ["101-01", "101-02", "101-03"].iter().map(|code| fx.device(code)).collect();
    let mut retired = sqlite_devices[0].clone();
    retired.retired_at = Some("2026-01-01T00:00:00.000000+08:00".into());
    sqlite_devices.push(retired);
    // 起点带毫秒，验证「去掉秒以下」两边一致
    let t0 = parse_moment("2026-12-01T08:00:30.250+08:00").expect("时刻");
    let ops = vec![
        Op::Set { device: 0, days: 0, reason: "铭牌脱落", at: Duration::zero() },
        Op::Set { device: 0, days: 8, reason: "铭牌脱落", at: Duration::zero() },
        Op::Set { device: 0, days: 3, reason: "  ", at: Duration::zero() },
        Op::Set { device: 3, days: 1, reason: "铭牌脱落", at: Duration::zero() },
        Op::Set { device: 0, days: 3, reason: "  铭牌被油污覆盖  ", at: Duration::zero() },
        Op::Set { device: 0, days: 2, reason: "再设一次", at: Duration::hours(1) },
        Op::Set { device: 1, days: 1, reason: "铭牌字迹磨损", at: Duration::minutes(5) },
        Op::Set { device: 2, days: 7, reason: "铭牌被撞变形", at: Duration::minutes(10) },
        Op::Revoke { device: 2, waiver: 3, note: "  ", at: Duration::hours(2) },
        Op::Revoke { device: 0, waiver: 3, note: "设备对不上", at: Duration::hours(2) },
        Op::Revoke { device: 2, waiver: 3, note: "铭牌已补做", at: Duration::hours(2) },
        Op::Revoke { device: 2, waiver: 3, note: "再撤一次", at: Duration::hours(3) },
        Op::Expire { at: Duration::days(2) },
        Op::Revoke { device: 1, waiver: 2, note: "到期后撤销", at: Duration::days(2) },
        Op::Expire { at: Duration::days(4) },
        Op::Expire { at: Duration::days(5) },
        Op::Set { device: 0, days: 7, reason: "铭牌又脱落", at: Duration::days(5) },
        Op::Revoke { device: 0, waiver: 1, note: "已到期的", at: Duration::days(5) },
    ];
    let pg_devices: Vec<Device> = sqlite_devices
        .iter()
        .map(|device| {
            let mut found = crate::devices::pg::get_device(&mut client, device.id).expect("取设备").expect("抄过来了");
            found.retired_at = device.retired_at.clone();
            found
        })
        .collect();
    for (step, op) in ops.iter().enumerate() {
        let (sqlite, pg) = match op.clone() {
            Op::Set { device, days, reason, at } => (
                outcome(plate_waivers::set_waiver(&fx.connection, &sqlite_devices[device], days, reason, "测试", &(t0 + at))),
                outcome(write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &pg_devices[device], days, reason, "测试", &(t0 + at)))),
            ),
            Op::Revoke { device, waiver, note, at } => (
                outcome(plate_waivers::revoke_waiver(&fx.connection, &sqlite_devices[device], waiver, "测试", note, &(t0 + at))),
                outcome(write_tx(&mut client, "撤豁免", |tx| revoke_waiver(tx, &pg_devices[device], waiver, "测试", note, &(t0 + at)))),
            ),
            Op::Expire { at } => (outcome(plate_waivers::expire_due_waivers(&fx.connection, &(t0 + at))), outcome(expire_due_waivers(&mut client, &(t0 + at)))),
        };
        assert_eq!(pg, sqlite, "第 {step} 步结果不一致");
        assert_eq!(pg_waivers(&mut client), sqlite_waivers(&fx), "第 {step} 步后豁免表不一致");
    }
    assert_eq!(pg_audit(&mut client), sqlite_audit(&fx, audit_baseline), "留痕不一致");
    // 豁免判定：各设备在一串时刻上生效中的豁免两边一致（含起点、止点、撤销时刻前后）
    let moments: Vec<FactoryTime> = (-2..=24 * 7 + 2).map(|hours| t0 + Duration::hours(hours)).chain([t0, t0 + Duration::days(3)]).collect();
    for device in &sqlite_devices[..3] {
        let sqlite_list: Vec<i64> = plate_waivers::waivers_of(&fx.connection, device.id).expect("查").iter().map(|w| w.id).collect();
        let pg_list: Vec<i64> = waivers_of(&mut client, device.id).expect("查").iter().map(|w| w.id).collect();
        assert_eq!(pg_list, sqlite_list, "{} 豁免列表", device.code);
        for moment in &moments {
            let sqlite = plate_waivers::active_waiver(&fx.connection, device.id, moment).expect("查").map(|w| w.id);
            let pg = active_waiver(&mut client, device.id, moment).expect("查").map(|w| w.id);
            assert_eq!(pg, sqlite, "{} 在 {moment} 的豁免判定", device.code);
        }
    }
    assert!(sqlite_waivers(&fx).len() >= 4, "场景要造出足够的豁免");
}

/// 带铭牌照的提交（seed 不同照片不同）。
fn plate_submission(fx: &Fixture, device: &Device, uuid: &str, received_at: FactoryTime, seed: u32) -> Record {
    let (day, shift) = shift_of(&received_at);
    let mut record = submission(fx, device, uuid, day, shift, received_at, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
    }
    record
}

type FlagRow = (i64, i64, String, String, String);

#[test]
fn 铭牌编号核对三种结论与豁免_与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = factory_now();
    let codes = ["101-01", "101-02", "101-03", "101-04"];
    let devices_list: Vec<Device> = codes.iter().map(|code| fx.backdate(&fx.device(code), 3)).collect();
    for (index, device) in devices_list.iter().enumerate() {
        fx.import(&plate_submission(&fx, device, &format!("uuid-pw-pg-{index:04}"), now, 40 + index as u32));
    }
    // 101-02、101-04 设豁免（设定在收到之前）；101-03 的豁免已在收到之前撤销
    let set_at = now - Duration::hours(2);
    plate_waivers::set_waiver(&fx.connection, &devices_list[1], 2, "铭牌被油污覆盖", "测试", &set_at).expect("设");
    plate_waivers::set_waiver(&fx.connection, &devices_list[3], 7, "铭牌脱落", "测试", &set_at).expect("设");
    let revoked = plate_waivers::set_waiver(&fx.connection, &devices_list[2], 3, "铭牌字迹磨损", "测试", &set_at).expect("设");
    plate_waivers::revoke_waiver(&fx.connection, &devices_list[2], revoked, "测试", "铭牌已补做", &(set_at + Duration::minutes(30))).expect("撤");
    let mut migrator = db.migrator_client();
    for table in ["templates", "template_items", "devices", "submissions", "flags", "plate_waivers"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    let flag_baseline = fx.count("SELECT COALESCE(MAX(id),0) FROM flags");
    let mut client = db.app_client();
    let targets: Vec<(i64, i64, String, String)> = fx
        .connection
        .prepare(
            "SELECT s.id, s.device_id, d.code, s.plate_file FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.plate_file IS NOT NULL ORDER BY s.id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(targets.len(), 4);
    let readings: [Option<&str>; 5] = [None, Some(""), Some("   "), Some("999-99"), Some(" 101-0x ")];
    let mut cases = 0;
    for (submission_id, device_id, code, plate_file) in &targets {
        for reading in readings {
            // 「读对」用本机编号的大小写、空格变体
            let own = format!(" {} ", code.to_lowercase());
            let reading = if reading == Some(" 101-0x ") { Some(own.as_str()) } else { reading };
            for received in [now, now - Duration::hours(3), now + Duration::days(8)] {
                let target = PlateTarget { submission_id: *submission_id, device_id: *device_id, device_code: code, plate_file: plate_file };
                let sqlite = plate_waivers::check_plate_code(&fx.connection, &target, reading, &received).expect("SQLite 核对");
                let pg = write_tx(&mut client, "核对铭牌编号", |tx| {
                    lock_device(tx, *device_id)?;
                    check_plate_code(tx, &target, reading, &received)
                })
                .expect("PostgreSQL 核对");
                assert_eq!(pg, sqlite, "{code} 读成 {reading:?}、收到 {received} 的结论");
                cases += 1;
            }
        }
    }
    let sqlite_flags: Vec<FlagRow> = fx
        .connection
        .prepare("SELECT submission_id, device_id, kind, detail, risk FROM flags WHERE id>? ORDER BY id")
        .unwrap()
        .query_map([flag_baseline], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let pg_flags: Vec<FlagRow> = client
        .query("SELECT submission_id, device_id, kind, detail, risk FROM flags WHERE id>$1 ORDER BY id", &[&flag_baseline])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();
    assert_eq!(pg_flags, sqlite_flags, "标红一致");
    assert!(sqlite_flags.iter().any(|f| f.2 == FLAG_PLATE_UNREADABLE) && sqlite_flags.iter().any(|f| f.2 == FLAG_PLATE_OTHER_DEVICE), "三种结论都覆盖到");
    let sqlite_hints: Vec<(i64, Option<String>)> = fx
        .connection
        .prepare("SELECT id, plate_hint FROM submissions ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let pg_hints: Vec<(i64, Option<String>)> =
        client.query("SELECT id, plate_hint FROM submissions ORDER BY id", &[]).unwrap().iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(pg_hints, sqlite_hints, "豁免提示一致");
    assert!(sqlite_hints.iter().any(|(_, hint)| hint.as_deref().is_some_and(|h| h.contains("铭牌损毁豁免期"))), "豁免期内读不清留了提示");
    assert_eq!(cases, 60);
}

#[test]
fn 两人同时撤销同一豁免_只成一个() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    copy_devices(&fx, &db);
    let mut client = db.app_client();
    let device = devices::pg::find_active_by_code(&mut client, "101-01").expect("取").expect("有");
    let now = factory_now();
    let waiver_id = write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &device, 3, "铭牌被油污覆盖", "测试", &(now - Duration::hours(1)))).expect("设");
    for round in 0..5 {
        let threads = 6;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|index| {
                let (barrier, device) = (barrier.clone(), device.clone());
                let mut client = db.app_client();
                std::thread::spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "撤豁免", |tx| revoke_waiver(tx, &device, waiver_id, &format!("设备员{index}"), "铭牌已补做", &factory_now()))
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        let results: Vec<Result<(), String>> = handles.into_iter().map(|h| h.join().expect("线程")).collect();
        let succeeded = results.iter().filter(|r| r.is_ok()).count();
        if round == 0 {
            assert_eq!(succeeded, 1, "只有一个撤销成功：{results:?}");
        } else {
            assert_eq!(succeeded, 0, "已撤销的再撤都失败：{results:?}");
        }
        for failed in results.iter().filter_map(|r| r.as_ref().err()) {
            assert!(failed.contains(ALREADY_ENDED), "失败的得到「已结束」：{failed}");
        }
    }
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='撤销铭牌损毁豁免期'"), 1, "只留一条撤销痕");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM plate_waivers WHERE end_kind='提前撤销'"), 1);
}

#[test]
fn 同时给同一台设备设豁免_只成一个_并发补记到期不重复() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    copy_devices(&fx, &db);
    let mut client = db.app_client();
    let all: Vec<Device> = devices::pg::all_devices(&mut client).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).collect();
    assert!(all.len() >= 6);
    let target = all[0].clone();
    let now = factory_now();
    let threads = 6;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|index| {
            let (barrier, device) = (barrier.clone(), target.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "设豁免", |tx| set_waiver(tx, &device, 1 + index as i64, "铭牌脱落", "测试", &now)).map_err(|e| e.to_string())
            })
        })
        .collect();
    let results: Vec<Result<i64, String>> = handles.into_iter().map(|h| h.join().expect("线程")).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "设备锁让设定排队，只成一个：{results:?}");
    assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| e.contains(ALREADY_ACTIVE)));
    // 到期补记：许多台设备各一条早已到期的豁免，两个后台同时补记（批量上限 50，这里不止一批），合计正好每条一次
    let long_ago = now - Duration::days(30);
    let mut expected = 0;
    for device in &all[1..] {
        for back in 0..30 {
            write_tx(&mut client, "设豁免", |tx| set_waiver(tx, device, 1, "铭牌脱落", "测试", &(long_ago - Duration::days(back * 2)))).expect("设");
            expected += 1;
        }
    }
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                expire_due_waivers(&mut client, &factory_now()).expect("补记")
            })
        })
        .collect();
    let total: usize = handles.into_iter().map(|h| h.join().expect("线程")).sum();
    assert_eq!(total, expected, "两个后台合计每条只补记一次");
    let count = |client: &mut Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM audit_log WHERE action='铭牌损毁豁免期到期'"), expected as i64);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM plate_waivers WHERE ended_at IS NULL"), 1, "只剩刚设的那条生效中");
    assert_eq!(expire_due_waivers(&mut client, &factory_now()).expect("再补记"), 0);
}
