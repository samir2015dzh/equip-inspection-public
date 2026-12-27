//! 异常事件的用例：一串随机到达逐条导入，每步的增量重算都与整链重算相同、末态事件链与写明的期望相符；再测同设备并发重算、并发关闭。

use super::*;
use crate::ferry_import::pg::tests::{copy_tables, second_system_like};
use crate::pg::write_tx;
use crate::templates_store;
use crate::tests_expect::Placeholders;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use chrono::Duration as Days;
use ei_core::calendar::{SHIFTS_IN_ORDER, Shift, factory_now, shift_times};
use postgres::Client;
use std::sync::{Arc, Barrier};

type Snapshot = Vec<(i64, i64, String, String, Option<String>, String, Option<String>, Option<i64>, Option<i64>, String)>;

const SNAPSHOT_SQL: &str = "SELECT device_id, item_id, opened_at, last_seen_at, closed_at, state, close_mode, opened_submission_id, closed_submission_id, void_state \
     FROM abnormal_events WHERE state<>'retracted' ORDER BY device_id, item_id, opened_at, id";

fn pg_snapshot(client: &mut impl postgres::GenericClient) -> Snapshot {
    client
        .query(SNAPSHOT_SQL, &[])
        .expect("快照")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6), r.get(7), r.get(8), r.get(9)))
        .collect()
}

/// 两台设备 × 两项 × `days` 天三班的到达序列（同 tests_scale 的对拍场景：随机异常、约两成乱序晚到、迟交补填、同班改单）。
fn arrivals(
    fx: &PgFixture,
    days: u64,
    seed: u64,
) -> (Vec<crate::devices::Device>, Vec<(i64, String)>, Vec<(chrono::NaiveDate, Shift, Vec<ei_core::contract::Record>)>) {
    let devices: Vec<_> = ["101-01", "101-02"].iter().map(|code| fx.backdate(&fx.device(code), 40)).collect();
    let template_id = devices[0].template_id.expect("模板");
    let items: Vec<(i64, String)> =
        templates_store::pg::current_items(&mut fx.client(), template_id).expect("项").expect("有").into_iter().take(2).map(|i| (i.id, i.name)).collect();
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
                let mut first = pg_submission(fx, device, &format!("uuid-pg-{seed}-{slot:05}-1"), day, shift, received, &abnormal);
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
                    let mut second = pg_submission(fx, device, &format!("uuid-pg-{seed}-{slot:05}-2"), day, shift, received + Days::minutes(40), &flipped);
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

/// 整链重算全部设备、全部项（不限起点）。
fn rebuild_all(tx: &mut postgres::Transaction<'_>, devices: &[crate::devices::Device], items: &[(i64, String)], actor: &str) -> anyhow::Result<()> {
    for device in devices {
        for (item_id, item_name) in items {
            rebuild_item_events(tx, device.id, *item_id, item_name, actor, None)?;
        }
    }
    Ok(())
}

/// 事件链按业务时间归并的口径（业务规格 第 4 条：同设备同项连续异常并成一个事件、恢复正常即关闭、乱序晚到与迟交补填
/// 按业务时间重排、同班改单以现行版为准、人工确认恢复作为观察保留；原工单 #42、#65）。
///
/// 两台设备两项、14 天三班的随机到达序列（种子固定）逐条走真实导入（内含自本班上班时刻起的增量重算），
/// 中途挑几个进行中的事件人工确认恢复。守两件事：
///   1. 每导入一条之后，增量重算出来的事件链都与「从头整链重算」的一样（在事务里整链重算一遍、比完回滚）；
///   2. 导完的事件链逐行等于下面写明的 33 个事件。这份期望值是旧 SQLite 版删除前取的，当时两版逐步相同（#74④）。
#[test]
fn 逐条导入增量重算_每步都与整链重算相同_末态事件链逐行与期望相符() {
    let Some(fx) = pg_fixture() else { return };
    let (devices, items, arrivals) = arrivals(&fx, 14, 20261213);
    let mut client = fx.client();
    let mut random = Lcg(7);
    let mut step = 0usize;
    let mut closed_by_hand = 0;
    for (_, _, chain) in arrivals {
        for record in chain {
            fx.import(&record);
            step += 1;
            if random.chance(5) {
                // 进行中的事件里按（设备、项、开始时刻）排最前的那个
                let open = client.query_opt("SELECT id FROM abnormal_events WHERE state='open' ORDER BY device_id, item_id, opened_at LIMIT 1", &[]).expect("查");
                if let Some(row) = open {
                    let event_id: i64 = row.get(0);
                    write_tx(&mut client, "人工确认恢复", |tx| close_manually(tx, event_id, "设备员甲", "现场确认已修复")).expect("人工确认恢复");
                    closed_by_hand += 1;
                }
            }
            let incremental = pg_snapshot(&mut client);
            let mut tx = client.transaction().expect("事务");
            rebuild_all(&mut tx, &devices, &items, "对照").expect("整链重算");
            assert_eq!(pg_snapshot(&mut tx), incremental, "第 {step} 条导入后，增量重算与整链重算不一致");
            tx.rollback().expect("回滚");
        }
    }
    assert_eq!(closed_by_hand, 3, "场景里人工确认恢复了三次");
    // 各列：设备号, 项名, 开始, 最近一次见到异常, 关闭时刻, 状态, 关闭方式, 开启它的记录, 关闭它的记录, 作废状态。
    // 人工确认恢复的关闭时刻是点的那一刻，每次运行不同，换成固定字样。三次人工确认里有两次的事件后来被晚到的记录
    // 按业务时间重排掉了（那一段不再是独立的事件），留在末态里的只有一个
    let expect = Placeholders::new(factory_now().date_naive());
    expect.assert_rows(
        &mut client,
        "末态事件链",
        "SELECT CAST(e.device_id AS TEXT), e.item_name, e.opened_at, e.last_seen_at, \
                CASE WHEN e.close_mode='设备员确认恢复' THEN '人工关闭那一刻' ELSE COALESCE(e.closed_at,'-') END, e.state, COALESCE(e.close_mode,'-'), \
                COALESCE(o.submission_uuid,'-'), COALESCE(c.submission_uuid,'-'), e.void_state \
         FROM abnormal_events e LEFT JOIN submissions o ON o.id=e.opened_submission_id LEFT JOIN submissions c ON c.id=e.closed_submission_id \
         WHERE e.state<>'retracted'",
        &[
        &["1", "主轴运转声音", "{D-10}T00:30:00.000000+08:00", "{D-10}T00:30:00.000000+08:00", "{D-10}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00031-1", "uuid-pg-20261213-00033-1", ""],
        &["1", "主轴运转声音", "{D-14}T00:30:00.000000+08:00", "{D-13}T17:00:00.000000+08:00", "{D-12}T08:30:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00007-1", "uuid-pg-20261213-00019-1", ""],
        &["1", "主轴运转声音", "{D-15}T00:30:00.000000+08:00", "{D-15}T17:00:00.000000+08:00", "{D-15}T17:40:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00001-1", "uuid-pg-20261213-00005-2", ""],
        &["1", "主轴运转声音", "{D-2}T15:30:00.000000+08:00", "{D-2}T17:00:00.000000+08:00", "人工关闭那一刻", "closed", "设备员确认恢复", "uuid-pg-20261213-00059-1", "-", ""],
        &["1", "主轴运转声音", "{D-3}T15:30:00.000000+08:00", "{D-3}T15:30:00.000000+08:00", "{D-3}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00053-1", "uuid-pg-20261213-00077-1", ""],
        &["1", "主轴运转声音", "{D-4}T09:00:00.000000+08:00", "{D-4}T09:00:00.000000+08:00", "{D-4}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00069-1", "uuid-pg-20261213-00071-1", ""],
        &["1", "主轴运转声音", "{D-5}T01:10:00.000000+08:00", "{D-5}T01:10:00.000000+08:00", "{D-5}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00061-2", "uuid-pg-20261213-00063-1", ""],
        &["1", "主轴运转声音", "{D-6}T01:10:00.000000+08:00", "{D-6}T15:30:00.000000+08:00", "{D-5}T00:30:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00055-2", "uuid-pg-20261213-00061-1", ""],
        &["1", "主轴运转声音", "{D-7}T08:30:00.000000+08:00", "{D-7}T08:30:00.000000+08:00", "{D-7}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00049-2", "uuid-pg-20261213-00051-1", ""],
        &["1", "主轴运转声音", "{D-9}T09:00:00.000000+08:00", "{D-9}T09:00:00.000000+08:00", "{D-9}T09:40:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00039-1", "uuid-pg-20261213-00039-2", ""],
        &["1", "主轴运转声音", "{D-9}T17:00:00.000000+08:00", "{D-8}T00:30:00.000000+08:00", "{D-8}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00041-1", "uuid-pg-20261213-00045-1", ""],
        &["1", "润滑油油位", "{D-13}T09:00:00.000000+08:00", "{D-13}T09:00:00.000000+08:00", "{D-13}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00015-1", "uuid-pg-20261213-00017-1", ""],
        &["1", "润滑油油位", "{D-15}T00:30:00.000000+08:00", "{D-15}T00:30:00.000000+08:00", "{D-15}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00001-1", "uuid-pg-20261213-00003-1", ""],
        &["1", "润滑油油位", "{D-2}T17:00:00.000000+08:00", "{D-2}T17:00:00.000000+08:00", "-", "open", "-", "uuid-pg-20261213-00083-1", "-", ""],
        &["1", "润滑油油位", "{D-3}T00:30:00.000000+08:00", "{D-3}T00:30:00.000000+08:00", "{D-3}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00073-1", "uuid-pg-20261213-00075-1", ""],
        &["1", "润滑油油位", "{D-3}T17:00:00.000000+08:00", "{D-2}T00:30:00.000000+08:00", "{D-2}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00077-1", "uuid-pg-20261213-00081-1", ""],
        &["1", "润滑油油位", "{D-6}T00:30:00.000000+08:00", "{D-6}T01:10:00.000000+08:00", "{D-6}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00055-1", "uuid-pg-20261213-00057-1", ""],
        &["1", "润滑油油位", "{D-6}T15:30:00.000000+08:00", "{D-6}T15:30:00.000000+08:00", "{D-5}T00:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00035-1", "uuid-pg-20261213-00059-1", ""],
        &["1", "润滑油油位", "{D-8}T09:00:00.000000+08:00", "{D-8}T09:00:00.000000+08:00", "{D-8}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00045-1", "uuid-pg-20261213-00047-1", ""],
        &["1", "润滑油油位", "{D-9}T17:00:00.000000+08:00", "{D-9}T17:00:00.000000+08:00", "{D-8}T00:30:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00041-1", "uuid-pg-20261213-00043-1", ""],
        &["2", "主轴运转声音", "{D-10}T00:30:00.000000+08:00", "{D-10}T17:00:00.000000+08:00", "{D-9}T00:30:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00032-1", "uuid-pg-20261213-00038-1", ""],
        &["2", "主轴运转声音", "{D-12}T08:30:00.000000+08:00", "{D-12}T08:30:00.000000+08:00", "{D-12}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00020-2", "uuid-pg-20261213-00022-1", ""],
        &["2", "主轴运转声音", "{D-13}T00:30:00.000000+08:00", "{D-13}T00:30:00.000000+08:00", "{D-13}T01:10:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00014-1", "uuid-pg-20261213-00014-2", ""],
        &["2", "主轴运转声音", "{D-13}T17:00:00.000000+08:00", "{D-13}T17:00:00.000000+08:00", "{D-12}T08:30:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00018-1", "uuid-pg-20261213-00020-1", ""],
        &["2", "主轴运转声音", "{D-15}T00:30:00.000000+08:00", "{D-15}T09:00:00.000000+08:00", "{D-14}T00:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00002-1", "uuid-pg-20261213-00006-1", ""],
        &["2", "主轴运转声音", "{D-2}T00:30:00.000000+08:00", "{D-2}T09:00:00.000000+08:00", "{D-2}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00080-1", "uuid-pg-20261213-00084-1", ""],
        &["2", "主轴运转声音", "{D-3}T00:30:00.000000+08:00", "{D-3}T00:30:00.000000+08:00", "{D-3}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00074-1", "uuid-pg-20261213-00076-1", ""],
        &["2", "主轴运转声音", "{D-4}T09:00:00.000000+08:00", "{D-4}T09:00:00.000000+08:00", "{D-4}T17:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00070-1", "uuid-pg-20261213-00072-1", ""],
        &["2", "主轴运转声音", "{D-7}T00:30:00.000000+08:00", "{D-7}T00:30:00.000000+08:00", "{D-7}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00050-1", "uuid-pg-20261213-00052-1", ""],
        &["2", "主轴运转声音", "{D-7}T17:00:00.000000+08:00", "{D-6}T07:30:00.000000+08:00", "{D-6}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00054-1", "uuid-pg-20261213-00058-1", ""],
        &["2", "主轴运转声音", "{D-8}T23:00:00.000000+08:00", "{D-8}T23:00:00.000000+08:00", "{D-7}T00:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00026-1", "uuid-pg-20261213-00048-1", ""],
        &["2", "润滑油油位", "{D-8}T00:30:00.000000+08:00", "{D-8}T00:30:00.000000+08:00", "{D-8}T09:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00044-1", "uuid-pg-20261213-00046-1", ""],
        &["2", "润滑油油位", "{D-8}T23:00:00.000000+08:00", "{D-8}T23:00:00.000000+08:00", "{D-7}T00:00:00.000000+08:00", "closed", "点检恢复正常", "uuid-pg-20261213-00026-1", "uuid-pg-20261213-00048-1", ""],
        ],
    );
}

/// 同一设备同一项，四个执行者同时整链重算一条还没有事件的观察序列：设备锁让它们排队，只开出一套事件，不重复。
#[test]
fn 同设备同项并发重算_只开一套事件() {
    let Some(fx) = pg_fixture() else { return };
    let (_, items, arrivals) = arrivals(&fx, 6, 99);
    for (_, _, chain) in &arrivals {
        for record in chain {
            fx.import(record);
        }
    }
    // 逐条导入（增量重算）得到的事件链作对照
    let expected = pg_snapshot(&mut fx.client());
    assert!(!expected.is_empty(), "场景要有事件");
    // 另一套库：同样的设备与点检记录，但一个事件都还没有
    let Some(other) = second_system_like(&fx) else { return };
    copy_tables(&fx.test_db, &other.test_db, &["submissions", "submission_items"]);
    let db = &other.test_db;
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
    assert_eq!(pg_snapshot(&mut client), expected, "并发重算后的事件链应与逐条导入得到的一样，不重复开");
    let retracted: i64 = client.query_one("SELECT COUNT(*) FROM abnormal_events WHERE state='retracted'", &[]).unwrap().get(0);
    assert_eq!(retracted, 0, "排队重算的后几次都应对上已有事件，不撤销也不重开");
}

/// 导入一条某项异常的点检记录（开出一个进行中的事件）；返回（客户端、事件号）。
fn one_open_event(fx: &PgFixture) -> (Client, i64) {
    let device = fx.backdate(&fx.device("101-01"), 5);
    let item = pg_first_item_name(fx, &device);
    let day = factory_now().date_naive() - Days::days(2);
    let shift = SHIFTS_IN_ORDER[0];
    fx.import(&pg_submission(fx, &device, "uuid-pg-open-1", day, shift, shift_times(day, shift).starts_at + Days::minutes(30), &[item.as_str()]));
    let mut client = fx.client();
    let id: i64 = client.query_one("SELECT id FROM abnormal_events WHERE state='open'", &[]).expect("有一个进行中的事件").get(0);
    (client, id)
}

/// 两人同时点「确认恢复」：条件更新只让一个改得动，另一个得到「已不是进行中」；事件不会被重算撤销（人工关闭作为观察保留）。
#[test]
fn 两人同时确认恢复_只有一个成功() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let (_, event_id) = one_open_event(&fx);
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
    let Some(fx) = pg_fixture() else { return };
    let (mut client, event_id) = one_open_event(&fx);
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
