//! 异常事件 PostgreSQL 版的用例：拿 SQLite 版（现行口径的标尺）造同一串导入，逐条对拍事件链；再测同设备并发重算、并发关闭。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::tests::{Fixture, fixture, submission};
use crate::{events, templates_store};
use chrono::Duration as Days;
use ei_core::calendar::{SHIFTS_IN_ORDER, Shift, factory_now, shift_times};
use postgres::Client;
use std::sync::{Arc, Barrier};

type Snapshot = Vec<(i64, i64, String, String, Option<String>, String, Option<String>, Option<i64>, Option<i64>, String)>;

const SNAPSHOT_SQL: &str = "SELECT device_id, item_id, opened_at, last_seen_at, closed_at, state, close_mode, opened_submission_id, closed_submission_id, void_state \
     FROM abnormal_events WHERE state<>'retracted' ORDER BY device_id, item_id, opened_at, id";

fn sqlite_snapshot(fx: &Fixture) -> Snapshot {
    let mut statement = fx.connection.prepare(SNAPSHOT_SQL).expect("快照");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))
        .expect("快照")
        .collect::<Result<_, _>>()
        .expect("快照")
}

fn pg_snapshot(client: &mut Client) -> Snapshot {
    // 时刻是定长文本，这里排序只为两边顺序一致，按字节序排
    let sql = SNAPSHOT_SQL.replace("opened_at, id", "opened_at COLLATE \"C\", id");
    client
        .query(&sql, &[])
        .expect("快照")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6), r.get(7), r.get(8), r.get(9)))
        .collect()
}

/// 把模板与设备档案抄过去（点检记录按到达逐条抄）。
fn copy_master_data(fx: &Fixture, client: &mut Client) {
    for table in ["templates", "template_items", "devices"] {
        copy_rows(&fx.connection, client, table, "");
    }
}

/// 两台设备 × 两项 × `days` 天三班的到达序列（同 tests_scale 的对拍场景：随机异常、约两成乱序晚到、迟交补填、同班改单）。
fn arrivals(
    fx: &Fixture,
    days: u64,
    seed: u64,
) -> (Vec<crate::devices::Device>, Vec<(i64, String)>, Vec<(chrono::NaiveDate, Shift, Vec<ei_core::contract::Record>)>) {
    let devices: Vec<_> = ["101-01", "101-02"].iter().map(|code| fx.backdate(&fx.device(code), 40)).collect();
    let template_id = devices[0].template_id.expect("模板");
    let items: Vec<(i64, String)> =
        templates_store::current_items(&fx.connection, template_id).expect("项").expect("有").into_iter().take(2).map(|i| (i.id, i.name)).collect();
    let mut random = Lcg(seed);
    let today = factory_now().date_naive();
    let mut list = Vec::new();
    let mut slot = 0usize;
    for back in (2..2 + days as i64).rev() {
        let day = today - Days::days(back);
        for shift in SHIFTS_IN_ORDER {
            for device in &devices {
                slot += 1;
                let abnormal: Vec<&str> = items.iter().filter(|_| random.chance(30)).map(|(_, name)| name.as_str()).collect();
                let late_fill = back >= 6 && random.chance(10);
                let received = shift_times(day, shift).starts_at + if late_fill { Days::days(4) } else { Days::minutes(30) };
                let mut first = submission(fx, device, &format!("uuid-pg-{seed}-{slot:05}-1"), day, shift, received, &abnormal);
                if late_fill {
                    if let ei_core::contract::Record::Submission { data, .. } = &mut first {
                        data.discovered_at = moment_text(&(received - Days::hours(1)));
                    }
                }
                let mut chain = vec![first];
                if random.chance(15) {
                    let flipped: Vec<&str> = items
                        .iter()
                        .filter(|(_, name)| if name == &items[0].1 { !abnormal.contains(&name.as_str()) } else { abnormal.contains(&name.as_str()) })
                        .map(|(_, name)| name.as_str())
                        .collect();
                    let mut second = submission(fx, device, &format!("uuid-pg-{seed}-{slot:05}-2"), day, shift, received + Days::minutes(40), &flipped);
                    if let ei_core::contract::Record::Submission { data, .. } = &mut second {
                        data.version = 2;
                        data.edit_reason = "改单".into();
                    }
                    chain.push(second);
                }
                let delay = if random.chance(20) { 3 * (1 + random.next() as usize % 5) } else { 0 };
                list.push((slot + delay * devices.len(), day, shift, chain));
            }
        }
    }
    list.sort_by_key(|(order, ..)| *order);
    (devices, items, list.into_iter().map(|(_, day, shift, chain)| (day, shift, chain)).collect())
}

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

/// 逐条导入：SQLite 版走真实导入（内含自本班上班时刻起的增量重算），PostgreSQL 版抄同一条记录后用同样的 since 重算；
/// 中途随机人工关闭（SQLite 侧真关，PostgreSQL 侧照抄关闭字段后整链重算，和 close_manually 的做法一样）。
/// 每一步两边的事件链必须一字不差；最后再把 PostgreSQL 版整链重算一遍，也必须不变。
#[test]
fn 逐条导入重算_与sqlite版事件链一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let (devices, items, arrivals) = arrivals(&fx, 14, 20261213);
    let mut migrator = db.migrator_client();
    copy_master_data(&fx, &mut migrator);
    let mut client = db.app_client();
    let mut random = Lcg(7);
    let mut last_submission = 0i64;
    let mut step = 0usize;
    for (day, shift, chain) in arrivals {
        for record in chain {
            fx.import(&record);
            step += 1;
            copy_rows(&fx.connection, &mut migrator, "submissions", &format!("id>{last_submission}"));
            copy_rows(&fx.connection, &mut migrator, "submission_items", &format!("submission_id>{last_submission}"));
            let touched: Vec<(i64, i64, String)> = fx
                .connection
                .prepare("SELECT s.device_id, i.item_id, i.item_name FROM submissions s JOIN submission_items i ON i.submission_id=s.id WHERE s.id>? AND i.item_id IS NOT NULL")
                .unwrap()
                .query_map([last_submission], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            last_submission = fx.count("SELECT COALESCE(MAX(id),0) FROM submissions");
            let since = shift_times(day, shift).starts_at;
            write_tx(&mut client, "对拍导入重算", |tx| {
                for (device_id, item_id, item_name) in &touched {
                    rebuild_item_events(tx, *device_id, *item_id, item_name, "系统导入", Some(since))?;
                }
                Ok(())
            })
            .expect("PostgreSQL 重算");
            if random.chance(5) {
                let open: Option<(i64, i64, i64, String, String)> = fx
                    .connection
                    .query_row("SELECT id, device_id, item_id, item_name, opened_at FROM abnormal_events WHERE state='open' ORDER BY id LIMIT 1", [], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .ok();
                if let Some((event_id, device_id, item_id, item_name, opened_at)) = open {
                    events::close_manually(&fx.connection, event_id, "设备员甲", "现场确认已修复").expect("人工关闭");
                    let (closed_at, close_mode): (String, String) = fx
                        .connection
                        .query_row("SELECT closed_at, close_mode FROM abnormal_events WHERE id=?", [event_id], |r| Ok((r.get(0)?, r.get(1)?)))
                        .unwrap();
                    write_tx(&mut client, "对拍人工关闭", |tx| {
                        lock_device(tx, device_id)?;
                        let closed = update_one(
                            tx,
                            "UPDATE abnormal_events SET closed_at=$1, close_mode=$2, closed_by='设备员甲', close_note='现场确认已修复', state='closed' \
                             WHERE device_id=$3 AND item_id=$4 AND opened_at=$5 AND state='open'",
                            &[&closed_at, &close_mode, &device_id, &item_id, &opened_at],
                        )?;
                        anyhow::ensure!(closed, "PostgreSQL 侧没有对应的进行中事件");
                        rebuild_item_events(tx, device_id, item_id, &item_name, "设备员甲", None)?;
                        Ok(())
                    })
                    .expect("PostgreSQL 人工关闭");
                }
            }
            assert_eq!(pg_snapshot(&mut client), sqlite_snapshot(&fx), "第 {step} 条导入后两边事件链不一致");
        }
    }
    let incremental = pg_snapshot(&mut client);
    write_tx(&mut client, "整链重算", |tx| {
        for device in &devices {
            for (item_id, item_name) in &items {
                rebuild_item_events(tx, device.id, *item_id, item_name, "对照", None)?;
            }
        }
        Ok(())
    })
    .expect("整链重算");
    assert_eq!(pg_snapshot(&mut client), incremental, "PostgreSQL 版增量重算与整链重算不一致");
    assert!(incremental.len() > 10, "场景要造出足够多的事件，实际 {}", incremental.len());
}

/// 同一设备同一项，四个执行者同时整链重算一条还没有事件的观察序列：设备锁让它们排队，只开出一套事件，不重复。
#[test]
fn 同设备同项并发重算_只开一套事件() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let (_, items, arrivals) = arrivals(&fx, 6, 99);
    for (_, _, chain) in &arrivals {
        for record in chain {
            fx.import(record);
        }
    }
    let expected = sqlite_snapshot(&fx);
    assert!(!expected.is_empty(), "场景要有事件");
    let mut migrator = db.migrator_client();
    copy_master_data(&fx, &mut migrator);
    for table in ["submissions", "submission_items"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    let device_ids: Vec<i64> = expected.iter().map(|row| row.0).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (barrier, items, device_ids) = (barrier.clone(), items.clone(), device_ids.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "并发重算", |tx| {
                    for device_id in &device_ids {
                        for (item_id, item_name) in &items {
                            rebuild_item_events(tx, *device_id, *item_id, item_name, "并发", None)?;
                        }
                    }
                    Ok(())
                })
                .expect("重算");
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("线程");
    }
    let mut client = db.app_client();
    assert_eq!(pg_snapshot(&mut client), expected, "并发重算后的事件链应与 SQLite 版一致，不重复开");
    let retracted: i64 = client.query_one("SELECT COUNT(*) FROM abnormal_events WHERE state='retracted'", &[]).unwrap().get(0);
    assert_eq!(retracted, 0, "排队重算的后几次都应对上已有事件，不撤销也不重开");
}

/// 用 SQLite 版导入一条某项异常的点检记录（开出一个进行中的事件），整套抄进 PostgreSQL；返回（客户端、事件号）。
fn one_open_event(db: &TestDb) -> (Client, i64) {
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 5);
    let item = crate::tests::first_item_name(&fx, &device);
    let day = factory_now().date_naive() - Days::days(2);
    let shift = SHIFTS_IN_ORDER[0];
    fx.import(&submission(&fx, &device, "uuid-pg-open-1", day, shift, shift_times(day, shift).starts_at + Days::minutes(30), &[item.as_str()]));
    let mut migrator = db.migrator_client();
    copy_master_data(&fx, &mut migrator);
    for table in ["submissions", "submission_items", "abnormal_events"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    let id: i64 = migrator.query_one("SELECT id FROM abnormal_events WHERE state='open'", &[]).expect("有一个进行中的事件").get(0);
    (db.app_client(), id)
}

/// 两人同时点「确认恢复」：条件更新只让一个改得动，另一个得到「已不是进行中」；事件不会被重算撤销（人工关闭作为观察保留）。
#[test]
fn 两人同时确认恢复_只有一个成功() {
    let Some(db) = TestDb::create() else { return };
    let (_, event_id) = one_open_event(&db);
    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<anyhow::Result<()>> = (0..2)
        .map(|n| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "确认恢复", |tx| close_manually(tx, event_id, &format!("设备员{n}"), "已修复"))
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|handle| handle.join().expect("线程"))
        .collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "只能有一个人关成功：{results:?}");
    let failed = results.iter().find_map(|r| r.as_ref().err()).expect("另一个失败");
    assert!(failed.to_string().contains("已不是进行中"), "{failed}");
    let mut client = db.app_client();
    let row = client.query_one("SELECT state, close_mode FROM abnormal_events WHERE id=$1", &[&event_id]).unwrap();
    assert_eq!((row.get::<_, String>(0), row.get::<_, Option<String>>(1)), ("closed".to_string(), Some(CLOSED_BY_STAFF.to_string())));
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='确认异常恢复'", &[]).unwrap().get(0);
    assert_eq!(audits, 1, "失败的那次连留痕一起回滚");
}

#[test]
fn 误报作废只认待确认的_补录单号留痕() {
    let Some(db) = TestDb::create() else { return };
    let (mut client, event_id) = one_open_event(&db);
    let not_pending = write_tx(&mut client, "作废", |tx| void_as_false_alarm(tx, event_id, "设备员", "误填"));
    assert!(not_pending.is_err(), "不在待确认作废列表里的不能作废");
    client.execute("UPDATE abnormal_events SET void_state='pending', void_note='操作者注明误填' WHERE id=$1", &[&event_id]).expect("置待确认");
    write_tx(&mut client, "作废", |tx| void_as_false_alarm(tx, event_id, "设备员", "确认误填")).expect("作废");
    assert!(write_tx(&mut client, "作废", |tx| void_as_false_alarm(tx, event_id, "设备员", "再来")).is_err(), "已作废的不能再作废");
    write_tx(&mut client, "单号", |tx| set_erp_order(tx, event_id, " WX-001 ", "设备员")).expect("补录单号");
    let row = client.query_one("SELECT void_state, void_note, erp_order FROM abnormal_events WHERE id=$1", &[&event_id]).unwrap();
    assert_eq!(row.get::<_, String>(0), "voided");
    assert_eq!(row.get::<_, String>(1), "操作者注明误填；确认：确认误填");
    assert_eq!(row.get::<_, String>(2), "WX-001");
}
