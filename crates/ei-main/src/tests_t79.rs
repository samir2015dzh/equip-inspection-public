//! 工单 #79（顺带的小毛刺）主系统一侧：「实际发现时间」的下界与采集端对齐。
//!
//! 采集端允许操作者从「可以提前填写下一班」的时刻起填实际发现时间（ei-collector 的 `parse_discovered_at`，
//! 下界 = 上班时刻 − 提前护栏）。主系统导入原来按「本班上班时刻」截，提前给下一班填的表上填的发现时间会被截掉；
//! 重算事件链的起点按上班时刻取，早于上班时刻的发现时间连事件都开不出来。这里把两处一起守住：
//!   - 导入（`clamp_discovered`）：班前填的发现时间原样保留，越界的截到边界；
//!   - 提前填的表报了异常并填了班前的发现时间：记录上留着操作者填的时刻，事件从本班上班时刻开
//!     （`events::discovered_within_shift`：每班的观察落在本班时间窗里），上一班随后交的「正常」关不掉它；
//!     增量重算与整链重算一致。
//!
//! 需要 PostgreSQL 的用例（EI_TEST_PG_URL）没配库时跳过；SQLite 的那条照常跑。数据全是虚构的。

use crate::devices::Device;
use crate::ferry_import::Outcome;
use crate::ferry_import::pg::import_record;
use crate::ferry_import::pg::tests::{devices_for, item_names, pg_rows};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use chrono::{Duration as Span, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, factory_now, moment_text, shift_times};
use ei_core::contract::{Record, SupplementItem, SupplementRecord};

/// 用例里的班次：前天的中班（16:30 上班；默认提前护栏 1 小时，15:30 起可以提前填）。取过去的日子，免得撞上「收妥时刻在未来」。
fn sample_shift() -> (NaiveDate, Shift) {
    (factory_now().date_naive() - Span::days(2), Shift::Mid)
}

/// 一条报了一项异常的点检提交，收妥时刻与实际发现时间由参数给。
fn abnormal_submission(fx: &PgFixture, device: &Device, uuid: &str, item: &str, received_at: FactoryTime, discovered_at: FactoryTime) -> Record {
    let (day, shift) = sample_shift();
    let mut record = pg_submission(fx, device, uuid, day, shift, received_at, &[item]);
    if let Record::Submission { data, .. } = &mut record {
        data.discovered_at = moment_text(&discovered_at);
    }
    record
}

/// 一条补充上报，收妥时刻与实际发现时间由参数给。
fn supplement(device: &Device, uuid: &str, item: &str, received_at: FactoryTime, discovered_at: FactoryTime) -> Record {
    let (day, shift) = sample_shift();
    Record::Supplement {
        submission_uuid: uuid.into(),
        data: SupplementRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            signer: "补报人".into(),
            received_at: moment_text(&received_at),
            discovered_at: moment_text(&discovered_at),
            items: vec![SupplementItem { item_id: 0, item_name: item.into(), note: "现场发现漏油".into(), fault_photos: Vec::new() }],
        },
    }
}

/// 各种情形：（记录编号, 记录, 导入后库里应有的实际发现时间）。每条用一台不同的设备，互不相干。
fn discovered_cases(fx: &PgFixture, devices: &[Device], item: &str) -> Vec<(&'static str, Record, FactoryTime)> {
    let (day, shift) = sample_shift();
    let times = shift_times(day, shift);
    let (opens, starts) = (times.early_opens_at, times.starts_at);
    assert!(opens + Span::minutes(50) < starts, "用例按提前护栏至少 50 分钟来排时刻（默认 1 小时）");
    let early_received = opens + Span::minutes(40);
    let in_shift_received = starts + Span::minutes(30);
    vec![
        // 提前给下一班填的表（收妥在上班之前），发现时间在「可提前填写」之后、收妥之前：原样保留（#79 之前被截成收妥时刻）
        ("uuid-t79-early-kept", abnormal_submission(fx, &devices[0], "uuid-t79-early-kept", item, early_received, opens + Span::minutes(15)), opens + Span::minutes(15)),
        // 同上，但发现时间早于可提前填写的时刻：截到这个时刻（#79 之前截成收妥时刻）
        ("uuid-t79-early-floor", abnormal_submission(fx, &devices[1], "uuid-t79-early-floor", item, early_received, opens - Span::minutes(30)), opens),
        // 发现时间晚于收妥时刻：截到收妥时刻（口径没变）
        ("uuid-t79-after-received", abnormal_submission(fx, &devices[2], "uuid-t79-after-received", item, early_received, early_received + Span::minutes(10)), early_received),
        // 班内交的表，发现时间落在上班前的提前时段里：原样保留（#79 之前截成上班时刻）
        ("uuid-t79-inshift-before-start", abnormal_submission(fx, &devices[3], "uuid-t79-inshift-before-start", item, in_shift_received, starts - Span::minutes(20)), starts - Span::minutes(20)),
        // 班内交的表，发现时间在班内：原样保留（口径没变）
        ("uuid-t79-inshift", abnormal_submission(fx, &devices[4], "uuid-t79-inshift", item, in_shift_received, starts + Span::minutes(10)), starts + Span::minutes(10)),
        // 补充上报走同一个函数：班前收妥、班前发现的原样保留
        ("uuid-t79-supplement", supplement(&devices[5], "uuid-t79-supplement", item, early_received, opens + Span::minutes(5)), opens + Span::minutes(5)),
    ]
}

#[test]
fn t79_班前填的实际发现时间导入后原样保留_越界的截到边界_pg版() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let devices = devices_for(&fx, 6);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let item = item_names(&fx, &devices[0])[0].clone();
    for (uuid, record, expected) in discovered_cases(&fx, &devices, &item) {
        assert!(matches!(import_record(&config, &mut client, &record, true).expect("导入"), Outcome::Imported(..)), "{uuid} 应入账");
        let stored: Option<String> = client.query_one("SELECT discovered_at FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("查发现时间").get(0);
        assert_eq!(stored, Some(moment_text(&expected)), "{uuid} 的实际发现时间");
    }
}

/// 这台设备这一项的事件：（状态, 开始时刻），按开始时刻排。
const EVENTS_OF_ITEM: &str = "SELECT state, opened_at FROM abnormal_events e JOIN template_items i ON i.id=e.item_id WHERE e.device_id=";

#[test]
fn t79_提前填的表报异常并填了班前发现时间_事件从本班上班时刻开_上一班随后交的正常关不掉_增量与整链重算一致() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let devices = devices_for(&fx, 6);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let item = item_names(&fx, &devices[0])[0].clone();
    let (day, shift) = sample_shift();
    let times = shift_times(day, shift);
    let discovered = times.early_opens_at + Span::minutes(15);
    let events_sql = |device: &Device| format!("{EVENTS_OF_ITEM}{} AND i.name='{item}' AND e.state<>'retracted' ORDER BY opened_at", device.id);

    // ① 点检提交：提前给下一班填，报异常，发现时间在上班之前
    let record = abnormal_submission(&fx, &devices[0], "uuid-t79-event", &item, times.early_opens_at + Span::minutes(40), discovered);
    assert!(matches!(import_record(&config, &mut client, &record, true).expect("导入"), Outcome::Imported(..)));
    let expected = vec![vec!["open".to_string(), moment_text(&times.starts_at)]];
    assert_eq!(pg_rows(&mut client, &events_sql(&devices[0])), expected, "事件开得出来，开始时刻是本班上班时刻（不落进上一班的时间窗）");
    let stored: Option<String> = client.query_one("SELECT discovered_at FROM submissions WHERE submission_uuid='uuid-t79-event'", &[]).expect("查发现时间").get(0);
    assert_eq!(stored, Some(moment_text(&discovered)), "记录上留着操作者填的发现时间");

    // ② 补充上报：同样班前收妥、班前发现
    let record = supplement(&devices[1], "uuid-t79-event-supplement", &item, times.early_opens_at + Span::minutes(40), discovered);
    assert!(matches!(import_record(&config, &mut client, &record, true).expect("导入"), Outcome::Imported(..)));
    assert_eq!(pg_rows(&mut client, &events_sql(&devices[1])), expected, "补充上报的事件同样从本班上班时刻开");

    // ③ 上一班（早班）在这之后才交表、这一项填的是「正常」：收妥时刻晚于中班那条的发现时间。
    //    早班的观察落在早班自己的时间窗里，排在中班的异常之前，关不掉中班报的这个事件——故障还在
    let previous_shift_normal = pg_submission(&fx, &devices[0], "uuid-t79-previous-normal", day, Shift::Early, discovered + Span::minutes(10), &[]);
    assert!(matches!(import_record(&config, &mut client, &previous_shift_normal, true).expect("导入"), Outcome::Imported(..)));
    assert_eq!(pg_rows(&mut client, &events_sql(&devices[0])), expected, "上一班随后交的「正常」不会把下一班报的异常事件关掉");

    // ④ 整链重算一遍，事件链不变（增量重算与整链重算一致）
    for device in &devices[..2] {
        let item_id: i64 = client
            .query_one("SELECT DISTINCT e.item_id FROM abnormal_events e JOIN template_items i ON i.id=e.item_id WHERE e.device_id=$1 AND i.name=$2", &[&device.id, &item])
            .expect("点检项")
            .get(0);
        let changed = crate::pg::write_tx(&mut client, "整链重算", |tx| crate::events::pg::rebuild_item_events(tx, device.id, item_id, &item, "对照", None)).expect("重算");
        assert_eq!(changed, (0, 0), "整链重算没有新开也没有撤销");
        assert_eq!(pg_rows(&mut client, &events_sql(device)), expected);
    }
}
