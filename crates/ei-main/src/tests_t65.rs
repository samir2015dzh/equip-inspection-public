//! 工单 #65 验收测试：更正不再整链重算（第 11 条）。

use crate::corrections::pg::{apply_correction, submission_head};
use crate::corrections::{ItemInput, KIND_BACKEND_CORRECTION};
use crate::ferry_import::pg::import_record;
use crate::ferry_import::pg::tests::{copy_master, devices_for, pg_config};
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::templates_store;
use crate::tests::{fixture, submission};
use chrono::Duration;
use ei_core::calendar::{factory_now, moment_text, shift_times};
use ei_core::contract::Record;
use ei_core::item_rules::Status;
use postgres::GenericClient;
use std::collections::BTreeMap;

/// 固定种子的小随机数（用例可复现）。
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % limit
    }
}

type EventRow = (i64, i64, String, Option<String>, String, Option<String>, Option<i64>);

fn events(db: &mut impl GenericClient) -> Vec<EventRow> {
    db.query(
        "SELECT id, item_id, opened_at, closed_at, last_seen_at, close_mode, opened_submission_id FROM abnormal_events WHERE state<>'retracted' ORDER BY id",
        &[],
    )
    .expect("查事件")
    .iter()
    .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6)))
    .collect()
}

/// 一台设备 25 天三班的记录，逐条导入，途中随机更正旧记录（正常改异常、异常改正常）、随机人工关闭；每次更正、关闭后再把每一项
/// 整链重算一遍（在事务里算完回滚），两种算法的事件链必须一字不差。
#[test]
fn t65_更正与人工关闭按窗口重算_与整链重算结果一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let device = devices_for(&fx, 1).remove(0);
    let items: Vec<(i64, String)> = templates_store::current_items(&fx.connection, device.template_id.expect("模板"))
        .expect("项")
        .expect("有")
        .into_iter()
        .filter(|item| item.fill_kind == ei_core::item_rules::FillKind::Check)
        .take(2)
        .map(|item| (item.id, item.name))
        .collect();
    copy_master(&fx, &db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let mut client = db.app_client();
    let mut random = Lcg(20261222);
    let now = factory_now();
    let today = now.date_naive();
    let (mut corrected, mut closed) = (0, 0);
    let mut slot = 0;
    for back in (2..27).rev() {
        let day = today - Duration::days(back);
        for shift in ei_core::calendar::SHIFTS_IN_ORDER {
            slot += 1;
            let abnormal: Vec<&str> = items.iter().filter(|_| random.below(100) < 35).map(|(_, name)| name.as_str()).collect();
            let late = back >= 8 && random.below(10) == 0;
            let received = shift_times(day, shift).starts_at + if late { Duration::days(4) } else { Duration::minutes(30) };
            let mut record = submission(&fx, &device, &format!("uuid-t65-{slot:05}"), day, shift, received, &abnormal);
            if let Record::Submission { data, .. } = &mut record {
                if late {
                    data.discovered_at = moment_text(&(received - Duration::hours(1)));
                }
            }
            import_record(&config, &mut client, &record, true).expect("导入");
            let changed = if random.below(3) == 0 {
                // 更正任意一条已有的当前版记录里的一项
                let ids: Vec<i64> =
                    client.query("SELECT id FROM submissions WHERE record_state='current' ORDER BY id", &[]).unwrap().iter().map(|row| row.get(0)).collect();
                let id = ids[random.below(ids.len() as u64) as usize];
                let (item_id, _) = &items[random.below(items.len() as u64) as usize];
                let row = client.query_one("SELECT status FROM submission_items WHERE submission_id=$1 AND item_id=$2", &[&id, item_id]).unwrap();
                let to = if row.get::<_, &str>(0) == "abnormal" { Status::Normal } else { Status::Abnormal };
                let input = ItemInput { status: to, value: String::new(), note: "更正说明".into() };
                write_tx(&mut client, "更正", |tx| {
                    let head = submission_head(tx, id)?.expect("有这条");
                    apply_correction(tx, &head, &BTreeMap::from([(*item_id, input.clone())]), "填错了", "设备员甲", KIND_BACKEND_CORRECTION, &now)
                })
                .expect("更正");
                corrected += 1;
                true
            } else if random.below(6) == 0 {
                match client.query_opt("SELECT id FROM abnormal_events WHERE state='open' ORDER BY id LIMIT 1", &[]).unwrap() {
                    Some(row) => {
                        write_tx(&mut client, "关闭", |tx| crate::events::pg::close_manually(tx, row.get(0), "设备员甲", "现场确认已修复")).expect("关闭");
                        closed += 1;
                        true
                    }
                    None => false,
                }
            } else {
                false
            };
            if changed {
                let windowed = events(&mut client);
                let mut tx = client.transaction().unwrap();
                for (item_id, item_name) in &items {
                    crate::events::pg::rebuild_item_events(&mut tx, device.id, *item_id, item_name, "对照", None).expect("整链重算");
                }
                let full = events(&mut tx);
                tx.rollback().unwrap();
                assert_eq!(windowed, full, "第 {slot} 班之后，窗口重算与整链重算的事件链不一致");
            }
        }
    }
    assert!(corrected >= 15 && closed >= 2, "场景要有料：更正 {corrected} 次、关闭 {closed} 次");
}

#[test]
fn t65_心跳带的自检结果_网页打不开所有人看得到_恢复后清掉_老采集端不告警() {
    let Some(fx) = crate::tests_pgweb::pg_fixture() else { return };
    let home = |user: &str| crate::tests_pgweb::pg_visit(&fx, Some(user), "GET", "/", None, None).1;
    let beat = |minutes_ago: i64, health: serde_json::Value| {
        let sent = moment_text(&(factory_now() - Duration::minutes(minutes_ago)));
        let mut payload = serde_json::json!({ "sent_at": sent, "watermark": sent, "unpacked_records": 0 });
        if !health.is_null() {
            payload["health"] = health;
        }
        write_tx(&mut fx.client(), "心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &payload)).expect("记心跳");
    };
    // 老采集端：没有自检字段，不告警
    beat(10, serde_json::Value::Null);
    assert!(!home("staff_jj").contains("采集端网页打不开"));
    // 配置包两小时前就发出，采集端用的还是更早的
    let published = factory_now() - Duration::hours(2);
    fx.client().execute("DELETE FROM config_publications", &[]).unwrap();
    fx.client()
        .execute("INSERT INTO config_publications(content_hash, filename, published_at) VALUES ('h', 'f', $1)", &[&moment_text(&published)])
        .unwrap();
    let old_config = moment_text(&(published - Duration::days(1)));
    let bad = serde_json::json!({"web_problem": "网页服务连不上", "config_generated_at": old_config, "failed_tasks": 3, "disk_free_percent": 4});
    beat(8, bad.clone());
    beat(6, bad);
    let page = home("staff_jj");
    assert!(page.contains("采集端网页打不开") && page.contains("网页服务连不上"), "{page}");
    assert!(!page.contains("采集端磁盘只剩"), "其他毛病只给能看摆渡状态的人");
    let page = home("it_admin");
    for text in ["3 个打包任务失败", "采集端磁盘只剩 4%", "采集端还没用上"] {
        assert!(page.contains(text), "缺「{text}」");
    }
    assert_eq!(fx.count("SELECT count(*) FROM notifications WHERE kind='采集端网页打不开'"), 1, "一次故障只通知一次");
    // 乱序晚到的旧心跳不改结论
    beat(9, serde_json::json!({"web_problem": ""}));
    assert!(home("staff_jj").contains("采集端网页打不开"));
    beat(1, serde_json::json!({"web_problem": "", "config_generated_at": moment_text(&published), "failed_tasks": 0, "disk_free_percent": 60}));
    let page = home("it_admin");
    assert!(!page.contains("采集端网页打不开") && !page.contains("采集端磁盘") && !page.contains("采集端还没用上"));
    assert_eq!(fx.count("SELECT count(*) FROM audit_log WHERE action='采集端网页恢复'"), 1);
}
