//! 工作台的用例：心跳逐条记账、恢复、时钟告警、清理；五张卡各项统计；免检延期与确认；ERP 单号补录；判链路中断；断流补判
//! （这些原先与旧 SQLite 版对拍，旧版删除前两版结果相同，已固化成写明的期望值，工单 #74④）；
//! 再测心跳同时到只记一次恢复、两人同时点只成一个、几个执行者同时判中断或补判只记一次。

use super::*;
use crate::devices::Device;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::tests_expect::{Placeholders, Rows, text_rows};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, settled_now};
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{Shift, at, factory_now, shift_times};
use std::sync::{Arc, Barrier};

/// 心跳逐条记账：[发出时刻, 处理时刻, 积压, 水位线, 时钟差下界（发出 − 处理，秒）]。
const HEARTBEATS: &str = "SELECT sent_at, received_at, CAST(backlog AS TEXT), watermark, CAST(skew_low_seconds AS TEXT) FROM ferry_heartbeats";
/// 链路中断：[中断起点, 判出时刻, 恢复时刻, 补判结果]。
const OUTAGES: &str = "SELECT down_since, detected_at, COALESCE(recovered_at,'-'), COALESCE(rejudge_detail,'-') FROM ferry_link_outages";

/// 某个动作留的痕（按先后）。
fn audits(client: &mut postgres::Client, action: &str) -> Vec<String> {
    client.query("SELECT detail FROM audit_log WHERE action=$1 ORDER BY id", &[&action]).unwrap().iter().map(|r| r.get(0)).collect()
}

/// 留痕、通知正文里的时刻写法：年-月-日 时:分。
fn minute_text(moment: &FactoryTime) -> String {
    moment.format("%Y-%m-%d %H:%M").to_string()
}

/// 心跳记账的口径（#8 第 4 条：每条心跳记一行，时钟差下界 = 发出 − 处理；有未恢复的中断时记恢复并留痕；
/// 最近的心跳显示采集端时钟比主系统快出允许范围（±60 秒）就告警；原工单 #42）。
#[test]
fn 逐条记账_中断恢复_时钟告警_每条心跳之后的记账与告警逐项与期望相符() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let now = factory_now();
    assert_eq!(clock_skew_alarm(&mut client).unwrap(), None);
    // 一次未恢复的链路中断（一小时前断的，20 分钟前判出）
    let (down_since, detected_at) = (now - Duration::hours(1), now - Duration::minutes(20));
    client.execute("INSERT INTO ferry_link_outages(down_since, detected_at) VALUES ($1,$2)", &[&moment_text(&down_since), &moment_text(&detected_at)]).unwrap();
    const ALARM: &str = "双端时钟偏移告警：采集端时钟比主系统快至少 100 秒（允许 ±60 秒），按时/逾期判定可能受影响，请校准两端服务器时间。";
    // （发出时刻, 积压, 处理时刻, 时钟差下界, 记完之后的告警）
    // 第一次心跳记恢复；第二次没有未恢复的中断，只记账；第三次采集端时钟快 100 秒，触发告警
    let beats = [
        (now - Duration::seconds(30), 5, now, "-30", None),
        (now - Duration::seconds(2), 0, now + Duration::minutes(5), "-302", None),
        (now + Duration::minutes(6) + Duration::seconds(100), 0, now + Duration::minutes(6), "100", Some(ALARM)),
    ];
    let mut logged: Rows = Vec::new();
    for (sent_at, backlog, at, skew_low, alarm) in beats {
        let mark = moment_text(&(sent_at - Duration::minutes(1)));
        write_tx(&mut client, "测试心跳记账", |tx| log_heartbeat(tx, &sent_at, backlog, &mark, &at)).unwrap();
        logged.push(vec![moment_text(&sent_at), moment_text(&at), backlog.to_string(), mark, skew_low.to_string()]);
        logged.sort();
        assert_eq!(text_rows(&mut client, HEARTBEATS), logged);
        // 中断在第一条心跳的处理时刻记为恢复，之后不再变
        assert_eq!(text_rows(&mut client, OUTAGES), vec![vec![moment_text(&down_since), moment_text(&detected_at), moment_text(&now), "-".to_string()]]);
        assert_eq!(
            audits(&mut client, "摆渡链路恢复"),
            [format!("自 {} 起中断的摆渡链路重新收到心跳；积压导入完后补跑漏检判定", minute_text(&down_since))],
            "只在第一条心跳记一次恢复"
        );
        assert_eq!(clock_skew_alarm(&mut client).unwrap().as_deref(), alarm);
    }
}

/// 心跳保留 30 天（#8 第 4 条），但总留最新一条（判链路、比时钟要用）。
#[test]
fn 清理旧心跳_早于30天的删掉但总留最新一条() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let now = factory_now();
    let beat_at = |days: i64| now - Duration::days(days);
    let row = |days: i64| -> Vec<String> {
        let text = moment_text(&beat_at(days));
        vec![text.clone(), text.clone(), "0".into(), text, "0".into()]
    };
    // 一批旧心跳（全都早于 30 天）：清理后只剩最新一条
    for days in [45, 40, 35, 31] {
        let at = beat_at(days);
        write_tx(&mut client, "造心跳", |tx| log_heartbeat(tx, &at, 0, &moment_text(&at), &at)).unwrap();
    }
    assert_eq!(write_tx(&mut client, "清理心跳", |tx| purge_old_heartbeats(tx, &now)).unwrap(), 3);
    assert_eq!(text_rows(&mut client, HEARTBEATS), vec![row(31)]);
    // 再来几条新的：30 天内的都留，旧的那条（已不是最新）删掉
    for days in [20, 1] {
        let at = beat_at(days);
        write_tx(&mut client, "造心跳", |tx| log_heartbeat(tx, &at, 0, &moment_text(&at), &at)).unwrap();
    }
    assert_eq!(write_tx(&mut client, "清理心跳", |tx| purge_old_heartbeats(tx, &now)).unwrap(), 1);
    assert_eq!(text_rows(&mut client, HEARTBEATS), vec![row(20), row(1)]);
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
        let before = audits(&mut client, "摆渡链路恢复").len();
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
        let outages = text_rows(&mut client, OUTAGES);
        assert_eq!(outages.len(), 1);
        assert_ne!(outages[0][2], "-", "中断已恢复");
        assert_eq!(audits(&mut client, "摆渡链路恢复").len() - before, 1, "只记一次恢复（经 record_heartbeat：{via_record}）");
    }
}

// ---------------------------------------------------------------------------------------------
// 工作台五张卡、免检确认与延期、ERP 单号补录、断流判定与补判（#42 其余函数）
// ---------------------------------------------------------------------------------------------

/// 经导入造一条进行中的异常事件（与真实链路同一入口），返回事件编号。事件在 `today` 的 days_ago 天前早班开始，
/// 设备的建档时刻定在判定时刻的 days_ago + 2 天前。
fn open_event(fx: &PgFixture, code: &str, uuid: &str, now: &FactoryTime, days_ago: i64) -> i64 {
    let device = fx.set_created_at(&fx.device(code), &(*now - Duration::days(days_ago + 2)));
    let item = pg_first_item_name(fx, &device);
    let day = now.date_naive() - Duration::days(days_ago);
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&pg_submission(fx, &device, uuid, day, Shift::Early, received, &[&item]));
    fx.client().query_one("SELECT id FROM abnormal_events WHERE device_id=$1 AND state='open' ORDER BY id DESC LIMIT 1", &[&device.id]).unwrap().get(0)
}

/// 给设备设一个免检区间，返回区间编号。
fn set_exemption(fx: &PgFixture, device: &Device, status: &str, first_day: NaiveDate, last_day: Option<NaiveDate>) -> i64 {
    let mut client = fx.client();
    write_tx(&mut client, "设免检区间", |tx| crate::devices::pg::set_status(tx, device.id, status, first_day, last_day, "测试", "测试")).unwrap();
    client.query_one("SELECT MAX(id) FROM device_status_periods WHERE device_id=$1", &[&device.id]).unwrap().get(0)
}

/// 链路行写成「最近一次心跳在 last、积压 backlog」。
fn set_last_heartbeat(client: &mut postgres::Client, last: &FactoryTime, backlog: i64) {
    client
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,$1,$1,$1,$2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=$1, collector_sent_at=$1, watermark=$1, unpacked_records=$2",
            &[&moment_text(last), &backlog],
        )
        .unwrap();
}

/// 工作台场景：三条进行中异常（两个事业部）、五条标红（含已复核、已初核的高危）、一个本日到期的闲置区间、
/// 一个长期封存区间、几台设备建档前推（有上一班漏检）、链路行（10 分钟前有心跳、采集端积压 2 条）。
/// `now` 是判定时刻（昨天 23:50，见 `settled_now`），日期都以它那天为基准。返回（精密加工事业部范围, 全厂范围）。
fn bench_scenario(fx: &PgFixture, now: &FactoryTime) -> (Scope, Scope) {
    open_event(fx, "101-01", "uuid-pgbench-ev-1", now, 3);
    open_event(fx, "101-02", "uuid-pgbench-ev-2", now, 1);
    open_event(fx, "201-01", "uuid-pgbench-ev-3", now, 2);
    let (jj, zp) = (fx.device("101-01"), fx.device("201-01"));
    let mut admin = fx.test_db.migrator_client();
    let submission_id: i64 = admin.query_one("SELECT MIN(id) FROM submissions", &[]).unwrap().get(0);
    let now_text = moment_text(now);
    // （设备, 风险, 已复核, 已初核）
    for (device_id, risk, reviewed, staff_reviewed) in [
        (jj.id, "high", false, false),
        (jj.id, "medium", false, false),
        (zp.id, "high", false, false),
        (jj.id, "high", true, false),
        (jj.id, "high", false, true),
    ] {
        admin
            .execute(
                "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at, staff_reviewed_at) VALUES ($1,$2,'测试标红','测试',$3,$4,$5,$6)",
                &[&submission_id, &device_id, &now_text, &risk, &reviewed.then(|| now_text.clone()), &staff_reviewed.then(|| now_text.clone())],
            )
            .unwrap();
    }
    let today = now.date_naive();
    set_exemption(fx, &fx.device("101-03"), "闲置", today - Duration::days(3), Some(today));
    set_exemption(fx, &fx.device("101-04"), "封存", today - Duration::days(3), None);
    fx.set_created_at(&fx.device("201-02"), &(*now - Duration::days(5)));
    // 免检区间的登记时刻定在判定时刻：班次出结论之后才登记的区间不追溯，按真实时钟登记的话结果会随运行的钟点变
    admin.execute("UPDATE device_status_periods SET set_at=$1", &[&now_text]).unwrap();
    admin.execute("DELETE FROM task_queue", &[]).unwrap();
    let last = moment_text(&(*now - Duration::minutes(10)));
    admin
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,$1,$1,$1,2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=$1, unpacked_records=2",
            &[&last],
        )
        .unwrap();
    (Scope::divisions(vec!["精密加工事业部".into()]), Scope::whole_factory())
}

/// 三条进行中的异常事件在工作台上的样子（开始时刻分别是判定那天的 3、2、1 天前 09:00，到判定时刻 23:50 各持续了多久）。
const EVENT_101_01: &str = r#"{
    "id": 1, "device_id": 1, "code": "101-01", "name": "数控车床 CK6140", "division": "精密加工事业部",
    "team": "甲班组", "item_name": "主轴运转声音", "opened_at": "{D-3}T09:00:00.000000+08:00", "last_seen_at": "{D-3}T09:00:00.000000+08:00", "closed_at": null,
    "duration_minutes": 5210, "duration_text": "3 天 14 小时", "state": "open", "state_text": "进行中", "close_mode": "",
    "void_state": "", "erp_order": "", "opened_submission_id": 1, "close_note": "", "void_note": ""
}"#;
const EVENT_201_01: &str = r#"{
    "id": 3, "device_id": 5, "code": "201-01", "name": "数控车床 CK6150", "division": "重型装配事业部",
    "team": "丙班组", "item_name": "主轴运转声音", "opened_at": "{D-2}T09:00:00.000000+08:00", "last_seen_at": "{D-2}T09:00:00.000000+08:00", "closed_at": null,
    "duration_minutes": 3770, "duration_text": "2 天 14 小时", "state": "open", "state_text": "进行中", "close_mode": "",
    "void_state": "", "erp_order": "", "opened_submission_id": 3, "close_note": "", "void_note": ""
}"#;
const EVENT_101_02: &str = r#"{
    "id": 2, "device_id": 2, "code": "101-02", "name": "数控车床 CAK5085", "division": "精密加工事业部",
    "team": "甲班组", "item_name": "主轴运转声音", "opened_at": "{D-1}T09:00:00.000000+08:00", "last_seen_at": "{D-1}T09:00:00.000000+08:00", "closed_at": null,
    "duration_minutes": 2330, "duration_text": "1 天 14 小时", "state": "open", "state_text": "进行中", "close_mode": "",
    "void_state": "", "erp_order": "", "opened_submission_id": 2, "close_note": "", "void_note": ""
}"#;

/// 工作台五张卡的口径（业务规格 第 10 条工作台：待复核标红数与其中高危数、本班与上一班的提醒、进行中异常按持续时长排、
/// 摆渡与后台任务状况、即将到期的免检区间；各卡只看本人可见范围；原工单 #42）。
/// 场景见 [`bench_scenario`]；判定时刻是昨天 23:50（中班进行中，上一班是早班），期望值里的日期以那天为基准。
/// 两个范围（精密加工事业部、全厂）各核对：标红数、可见设备、到期提醒、班次提醒、进行中异常、摆渡与任务，以及五张卡合在一起的结果。
#[test]
fn 工作台五张卡各项统计_两个范围逐项与期望相符() {
    let Some(fx) = pg_fixture() else { return };
    let now = settled_now();
    let (division_scope, factory_scope) = bench_scenario(&fx, &now);
    let mut client = fx.client();
    // 一条失败的后台任务
    client
        .execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at) VALUES ('import_package',50,'包','{}','failed','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')",
            &[],
        )
        .unwrap();
    let expect = Placeholders::new(now.date_naive());
    // 本日到期的闲置区间提醒；长期封存不提醒
    const EXPIRING: &str = r#"[
        {"period_id": 2, "device_id": 3, "code": "101-03", "name": "立式加工中心 VMC850", "status": "闲置", "first_day": "{D-3}", "last_day": "{D}", "ends_at": "{月日 D+1} 00:00", "hours_left": 0}
    ]"#;
    // 本班（中班）还没交的记「未按时」，上一班（早班）没交的记「漏检」；免检区间里的 101-03、101-04 不提醒
    const REMINDERS_DIVISION: &str = r#"{
        "current_label": "{月日 D} 中班",
        "previous_label": "{月日 D} 早班",
        "late": [
            {"id": 1, "code": "101-01", "name": "数控车床 CK6140"},
            {"id": 2, "code": "101-02", "name": "数控车床 CAK5085"}
        ],
        "missing": [
            {"id": 1, "code": "101-01", "name": "数控车床 CK6140"},
            {"id": 2, "code": "101-02", "name": "数控车床 CAK5085"}
        ]
    }"#;
    const REMINDERS_FACTORY: &str = r#"{
        "current_label": "{月日 D} 中班",
        "previous_label": "{月日 D} 早班",
        "late": [
            {"id": 1, "code": "101-01", "name": "数控车床 CK6140"},
            {"id": 2, "code": "101-02", "name": "数控车床 CAK5085"},
            {"id": 5, "code": "201-01", "name": "数控车床 CK6150"},
            {"id": 6, "code": "201-02", "name": "钻攻中心 T-500"}
        ],
        "missing": [
            {"id": 1, "code": "101-01", "name": "数控车床 CK6140"},
            {"id": 2, "code": "101-02", "name": "数控车床 CAK5085"},
            {"id": 5, "code": "201-01", "name": "数控车床 CK6150"},
            {"id": 6, "code": "201-02", "name": "钻攻中心 T-500"}
        ]
    }"#;
    // 摆渡与后台任务：不带任务队列的（没有权限看队列的角色）只报积压，带的再报失败任务数与排队数
    const FERRY: &str = r#"{
        "state": "ok",
        "last_heartbeat": "23:40",
        "problems": [
            "采集端积压 2 条"
        ],
        "waiting": null
    }"#;
    const FERRY_WITH_QUEUE: &str = r#"{
        "state": "ok",
        "last_heartbeat": "23:40",
        "problems": [
            "采集端积压 2 条",
            "后台任务失败 1 个"
        ],
        "waiting": 0
    }"#;
    // （范围, 待复核标红数, 其中高危, 可见设备, 班次提醒, 进行中异常按持续时长从长到短）
    let cases = [
        (&division_scope, (5, 2), vec!["101-01", "101-02", "101-03", "101-04"], REMINDERS_DIVISION, vec![EVENT_101_01, EVENT_101_02]),
        (
            &factory_scope,
            (7, 3),
            vec!["101-01", "101-02", "101-03", "101-04", "201-01", "201-02", "201-03", "201-04"],
            REMINDERS_FACTORY,
            vec![EVENT_101_01, EVENT_201_01, EVENT_101_02],
        ),
    ];
    for (scope, flags, codes, reminders, events) in cases {
        let label = codes.len();
        assert_eq!(flag_counts(&mut client, scope).unwrap(), flags, "可见 {label} 台：标红数");
        let devices = crate::reporting::pg::visible_devices(&mut client, scope).unwrap();
        assert_eq!(devices.iter().map(|device| device.code.as_str()).collect::<Vec<_>>(), codes, "可见设备");
        let events = format!("[{}]", events.join(","));
        expect.assert_json(&format!("可见 {label} 台：到期提醒"), &expiring_exemptions(&mut client, &devices, &now).unwrap(), EXPIRING);
        expect.assert_json(&format!("可见 {label} 台：班次提醒"), &shift_reminders(&mut client, devices.clone(), &now).unwrap(), reminders);
        expect.assert_json(&format!("可见 {label} 台：进行中异常"), &open_events_by_duration(&mut client, scope, &now).unwrap(), &events);
        for (with_queue, ferry) in [(false, FERRY), (true, FERRY_WITH_QUEUE)] {
            expect.assert_json(&format!("可见 {label} 台：摆渡与任务"), &ferry_and_queue(&mut client, &now, with_queue).unwrap(), ferry);
            // 五张卡合在一起，就是上面各项
            let whole = format!(
                r#"{{"flags_total": {}, "flags_high": {}, "shifts": {reminders}, "open_events": {events}, "open_event_total": {}, "ferry": {ferry}, "expiring": {EXPIRING}}}"#,
                flags.0,
                flags.1,
                events.matches("\"opened_at\"").count()
            );
            expect.assert_json(&format!("可见 {label} 台：五张卡"), &build(&mut client, scope, devices.clone(), &now, with_queue).unwrap(), &whole);
        }
    }
}

/// 一个免检区间：[起日, 止日, 原止期, 确认人]。
fn period_row(client: &mut postgres::Client, period_id: i64) -> Vec<String> {
    let sql = format!(
        "SELECT first_day, COALESCE(last_day,'-'), COALESCE(planned_last_day,'-'), COALESCE(end_confirmed_by,'-') FROM device_status_periods WHERE id={period_id}"
    );
    text_rows(client, &sql).remove(0)
}

fn publish_tasks(client: &mut postgres::Client) -> i64 {
    client.query_one("SELECT COUNT(*) FROM task_queue WHERE kind='publish_config'", &[]).unwrap().get(0)
}

/// 免检区间到期前的两个动作（业务规格 第 8 条①、#42）：一键延期（只许延 1、3、7 天之类可选的天数，改止期、清掉确认、
/// 排一条配置重发）与确认按期结束（记确认人）。只有「今天在区间内」的有止期区间才是可操作对象；拿着旧对象再点报已被处理。
#[test]
fn 免检延期与确认_各步的结果_区间与留痕逐项与期望相符_延期排一条配置重发() {
    let Some(fx) = pg_fixture() else { return };
    fx.test_db.migrator_client().execute("DELETE FROM task_queue", &[]).unwrap();
    let device = fx.device("101-01");
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).unwrap();
    let period_id = set_exemption(&fx, &device, "闲置", last_day - Duration::days(20), Some(last_day));
    let mut client = fx.client();
    let get = |client: &mut postgres::Client, today: NaiveDate| active_dated_exemption(client, device.id, period_id, today).unwrap();
    let described = |period: &DatedExemption| format!("{period:?}");
    let period_text = |last_day: &str| format!("DatedExemption {{ id: {period_id}, device_id: {}, status: \"闲置\", first_day: \"2030-05-21\", last_day: {last_day} }}", device.id);
    assert!(get(&mut client, last_day + Duration::days(1)).is_none(), "已过止期：不是可操作对象");
    assert!(get(&mut client, last_day - Duration::days(30)).is_none(), "还没生效：不是可操作对象");
    assert!(active_dated_exemption(&mut client, device.id + 1, period_id, last_day).unwrap().is_none(), "设备对不上");
    let period = get(&mut client, last_day).unwrap();
    assert_eq!(described(&period), period_text("2030-06-10"));
    // 延期天数不在可选范围：拒
    assert!(write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 5, &device.code, "测试员")).is_err());
    let extended = write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 3, &device.code, "测试员")).unwrap();
    assert_eq!(extended.to_string(), "2030-06-13");
    assert_eq!(period_row(&mut client, period_id), ["2030-05-21", "2030-06-13", "2030-06-13", "-"]);
    assert_eq!(audits(&mut client, "免检一键延期"), ["设备 101-01：闲置区间止期 2030-06-10 → 2030-06-13（延 3 天）"]);
    assert_eq!(publish_tasks(&mut client), 1);
    // 延期后重新取对象再确认
    let period = get(&mut client, last_day).unwrap();
    assert_eq!(described(&period), period_text("2030-06-13"));
    let confirmed = write_tx(&mut client, "确认", |tx| confirm_exemption_end(tx, &period, &device.code, "测试员")).unwrap();
    assert_eq!(confirmed, "101-01 的闲置免检 2030-06-13 到期，次日 00:00 起恢复点检（已确认）");
    assert_eq!(period_row(&mut client, period_id), ["2030-05-21", "2030-06-13", "2030-06-13", "测试员"]);
    assert_eq!(audits(&mut client, "确认免检按期结束"), ["设备 101-01：闲置区间 2030-05-21–2030-06-13 按期结束，2030-06-14 起恢复点检"]);
    // 再延一次：清掉确认，配置重发任务还没了结，不重复排
    let period = get(&mut client, last_day).unwrap();
    assert_eq!(described(&period), period_text("2030-06-13"));
    write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 1, &device.code, "测试员")).unwrap();
    assert_eq!(publish_tasks(&mut client), 1, "同对象有未了结的任务就不重复排");
    let confirmed: Option<String> = client.query_one("SELECT end_confirmed_at FROM device_status_periods WHERE id=$1", &[&period_id]).unwrap().get(0);
    assert!(confirmed.is_none(), "延期后清掉确认");
    // 拿着旧对象（止期已变）再延期或确认：条件更新改不到，报已被处理
    assert!(write_tx(&mut client, "延期", |tx| extend_exemption(tx, &period, 1, &device.code, "测试员")).is_err());
    assert!(write_tx(&mut client, "确认", |tx| confirm_exemption_end(tx, &period, &device.code, "测试员")).is_err());
}

#[test]
fn 两人同时点延期或确认_只成一个() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    db.migrator_client().execute("DELETE FROM task_queue", &[]).unwrap();
    let device = fx.device("101-01");
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).unwrap();
    let period_id = set_exemption(&fx, &device, "闲置", last_day - Duration::days(20), Some(last_day));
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
        assert_eq!(audits(&mut client, action).len(), 1, "只留一条痕（{action}）");
        let last: String = client.query_one("SELECT last_day FROM device_status_periods WHERE id=$1", &[&period_id]).unwrap().get(0);
        assert_eq!(last, (last_day + Duration::days(3)).to_string(), "只延了一次，没叠成多次");
    }
    assert_eq!(publish_tasks(&mut db.app_client()), 1, "配置重发只排一条");
}

/// ERP 单号补录的口径（业务规格 第 10 条、#42）：去掉首尾空白后与原值相同算没有改动；清空也算一次改动；每次改动留一条痕。
#[test]
fn erp单号补录_每次输入的结果与留痕逐项与期望相符_同时填只记一次() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let event_id = open_event(&fx, "101-01", "uuid-pgbench-erp-1", &settled_now(), 1);
    let mut client = db.app_client();
    // （输入, 有没有改动, 保存下来的单号, 提示）
    let cases = [
        ("WX-1", true, "WX-1", "已保存 101-01 主轴运转声音 的 ERP 单号"),
        (" WX-1 ", false, "WX-1", "没有改动"),
        ("  WX-2", true, "WX-2", "已保存 101-01 主轴运转声音 的 ERP 单号"),
        ("", true, "", "已清空 101-01 主轴运转声音 的 ERP 单号"),
        ("", false, "", "没有改动"),
    ];
    for (input, changed, saved, message) in cases {
        let got = write_tx(&mut client, "补录", |tx| save_erp_order(tx, event_id, input, "测试员")).unwrap();
        assert_eq!(got, (changed, saved.to_string(), message.to_string()), "输入「{input}」");
    }
    assert_eq!(
        audits(&mut client, "补录 ERP 单号"),
        [
            format!("事件 {event_id}（101-01 主轴运转声音）：（空） → WX-1"),
            format!("事件 {event_id}（101-01 主轴运转声音）：WX-1 → WX-2"),
            format!("事件 {event_id}（101-01 主轴运转声音）：WX-2 → （空）"),
        ]
    );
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
    let audits = audits(&mut client, "补录 ERP 单号");
    assert_eq!(audits.len(), 4);
    assert!(audits[3].ends_with("（空） → WX-9"), "{}", audits[3]);
}

/// 链路中断的通知：[正文, 去重键]。
const LINK_NOTICES: &str = "SELECT body, dedupe_key FROM notifications WHERE kind='摆渡链路中断'";

/// 判链路中断的口径（#8 第 4 条、#42）：从没收到过心跳不判；最后一次心跳之后超过超时时限没有新心跳判中断，
/// 记一行中断（起点是最后一次心跳）、发一条通知、留一条痕；同一次中断不重复记；恢复后再断另记一次。
#[test]
fn 判链路中断_每次中断只记一次_恢复后再断另记_中断记录_通知与留痕逐项与期望相符() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let last = at(NaiveDate::from_ymd_opt(2030, 3, 1).unwrap(), NaiveTime::from_hms_opt(8, 0, 0).unwrap());
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    // 判一次，返回（判没判出中断；预查与正式判定要一致）
    let check = |client: &mut postgres::Client, now: FactoryTime| {
        let suspected = link_down_suspected(client, &now).unwrap();
        let got = write_tx(client, "判中断", |tx| check_link(tx, &now)).unwrap();
        assert_eq!(got, suspected, "{now}：预查与正式判定一致");
        got
    };
    let notice = |since: &FactoryTime| {
        vec![
            format!(
                "自 {} 起超过 {timeout} 分钟没收到采集端心跳。期间到点的班次暂不下漏检结论（显示「待摆渡确认」），链路恢复、积压数据导入后自动补判。请检查摆渡通道与采集端服务。",
                since.format("%m-%d %H:%M")
            ),
            format!("摆渡链路中断:{}", moment_text(since)),
        ]
    };
    let audit = |since: &FactoryTime| format!("最后一次心跳 {}，超过 {timeout} 分钟未收到", minute_text(since));
    let nothing: Rows = Vec::new();
    assert!(!check(&mut client, last), "从没收到过心跳：不判");
    set_last_heartbeat(&mut client, &last, 0);
    assert!(!check(&mut client, last + Duration::minutes(timeout)), "没超时不判");
    assert_eq!((text_rows(&mut client, OUTAGES), text_rows(&mut client, LINK_NOTICES)), (nothing.clone(), nothing));
    let later = last + Duration::minutes(timeout + 5);
    assert!(check(&mut client, later), "超时判中断");
    let first_outage = |recovered: &str| vec![moment_text(&last), moment_text(&later), recovered.to_string(), "-".to_string()];
    assert!(!check(&mut client, later + Duration::minutes(30)), "同一次中断不重复记");
    assert_eq!(text_rows(&mut client, OUTAGES), vec![first_outage("-")]);
    assert_eq!(text_rows(&mut client, LINK_NOTICES), vec![notice(&last)]);
    assert_eq!(audits(&mut client, "摆渡链路中断"), [audit(&last)]);
    // 一小时后心跳回来（第一段记恢复），之后又断
    let back = later + Duration::minutes(60);
    write_tx(&mut client, "心跳", |tx| log_heartbeat(tx, &back, 0, &moment_text(&back), &back)).unwrap();
    set_last_heartbeat(&mut client, &back, 0);
    let again = back + Duration::minutes(timeout + 1);
    assert!(check(&mut client, again), "再断另记");
    assert_eq!(text_rows(&mut client, OUTAGES), vec![first_outage(&moment_text(&back)), vec![moment_text(&back), moment_text(&again), "-".to_string(), "-".to_string()]]);
    assert_eq!(text_rows(&mut client, LINK_NOTICES), vec![notice(&last), notice(&back)]);
    assert_eq!(audits(&mut client, "摆渡链路中断"), [audit(&last), audit(&back)]);
    // 定时职责：已有未恢复的中断，预查为假、不开写事务；旧心跳照样清理
    let far = back + Duration::days(crate::workbench::HEARTBEAT_RETENTION_DAYS + 2);
    link_duties(&mut client, &far).unwrap();
    assert_eq!(text_rows(&mut client, OUTAGES).len(), 2);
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
    assert_eq!(text_rows(&mut client, OUTAGES).len(), 1, "只开一段");
    assert_eq!(text_rows(&mut client, LINK_NOTICES).len(), 1);
    assert_eq!(audits(&mut client, "摆渡链路中断").len(), 1);
}

/// 断流补判场景：101-01 在判定时刻 4 天前建档；一次已恢复的中断（30 小时前断流，1 小时前恢复）；
/// 恢复后的心跳先报积压 3。返回判定时刻（昨天 23:50，见 `settled_now`）。
fn rejudge_scenario(fx: &PgFixture) -> FactoryTime {
    let now = settled_now();
    fx.set_created_at(&fx.device("101-01"), &(now - Duration::days(4)));
    let mut admin = fx.test_db.migrator_client();
    let down_since = moment_text(&(now - Duration::hours(30)));
    admin
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES ($1,$1,$2)",
            &[&down_since, &moment_text(&(now - Duration::hours(1)))],
        )
        .unwrap();
    admin
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$1,0) ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=$1, watermark=$1",
            &[&moment_text(&now)],
        )
        .unwrap();
    heartbeat_with_backlog(&mut admin, &(now - Duration::minutes(30)), 3);
    now
}

/// 直接记一条心跳（报积压 backlog 条）。
fn heartbeat_with_backlog(client: &mut postgres::Client, at: &FactoryTime, backlog: i64) {
    client
        .execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES ($1,$1,$2,$1,0)", &[&moment_text(at), &backlog])
        .unwrap();
}

/// 断流期间冻结下来的漏检结论（[`rejudge_scenario`] 的场景）：[设备编号, 日期, 班次]，日期以判定时刻那天为基准。
/// 101-01 从建档那一班（4 天前的中班）起每班都没有提交；判定那天的中班还没结束。
const REJUDGED_VERDICTS: &[&[&str]] = &[
    &["101-01", "{D-4}", "mid"],
    &["101-01", "{D-3}", "night"],
    &["101-01", "{D-3}", "early"],
    &["101-01", "{D-3}", "mid"],
    &["101-01", "{D-2}", "night"],
    &["101-01", "{D-2}", "early"],
    &["101-01", "{D-2}", "mid"],
    &["101-01", "{D-1}", "night"],
    &["101-01", "{D-1}", "early"],
    &["101-01", "{D-1}", "mid"],
    &["101-01", "{D}", "night"],
    &["101-01", "{D}", "early"],
];
const VERDICTS: &str = "SELECT d.code, v.biz_date, v.shift_key FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id";

/// 断流补判的口径（#8 第 4 条、#30②、#42）：链路恢复、采集端积压报 0、主系统没有排着的导入任务之后，
/// 把断流期间暂不下结论的班次补判一遍，冻结漏检、在中断记录上记结果、留一条痕；同一次中断只补判一次。
#[test]
fn 断流恢复且积压导完后补判_冻结的结论_中断记录与留痕逐项与期望相符_只补判一次() {
    let Some(fx) = pg_fixture() else { return };
    let now = rejudge_scenario(&fx);
    let mut client = fx.client();
    let ready_ids = |client: &mut postgres::Client| outages_ready_to_rejudge(client).unwrap().iter().map(|o| o.id).collect::<Vec<_>>();
    assert!(ready_ids(&mut client).is_empty(), "采集端还有积压：先不补判");
    heartbeat_with_backlog(&mut client, &(now - Duration::minutes(5)), 0);
    // 主系统还有排着的导入任务：不补判
    client.execute("DELETE FROM task_queue", &[]).unwrap();
    crate::worker::queue::enqueue(&mut client, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").unwrap();
    assert!(ready_ids(&mut client).is_empty(), "还有导入任务排着：先不补判");
    client.execute("DELETE FROM task_queue", &[]).unwrap();
    assert_eq!(ready_ids(&mut client).len(), 1);
    assert_eq!(freeze_with_rejudge(&mut client, &now).unwrap(), REJUDGED_VERDICTS.len(), "断流期间的漏检冻结下来");
    let expect = Placeholders::new(now.date_naive());
    expect.assert_rows(&mut client, "补判冻结的结论", VERDICTS, REJUDGED_VERDICTS);
    let down_since = now - Duration::hours(30);
    const REJUDGE_DETAIL: &str = "链路恢复、积压导入完后补跑漏检判定，冻结漏检结论 12 条";
    assert_eq!(
        text_rows(&mut client, OUTAGES),
        vec![vec![moment_text(&down_since), moment_text(&down_since), moment_text(&(now - Duration::hours(1))), REJUDGE_DETAIL.to_string()]]
    );
    assert_eq!(audits(&mut client, "断流后补跑漏检判定"), [format!("中断自 {}：{REJUDGE_DETAIL}", minute_text(&down_since))]);
    assert_eq!(freeze_with_rejudge(&mut client, &now).unwrap(), 0);
    assert_eq!(audits(&mut client, "断流后补跑漏检判定").len(), 1, "同一次中断只补判一次");
    // 直接对已补判的中断再记一次：条件更新改不到
    let outage = Outage { id: client.query_one("SELECT id FROM ferry_link_outages", &[]).unwrap().get(0), down_since: String::new() };
    assert!(!write_tx(&mut client, "补判记录", |tx| mark_rejudged(tx, &outage, 0)).unwrap());
}

#[test]
fn 几个执行者同时补判_补判只记一次_漏检结论不重复() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let now = rejudge_scenario(&fx);
    heartbeat_with_backlog(&mut db.migrator_client(), &(now - Duration::minutes(5)), 0);
    db.migrator_client().execute("DELETE FROM task_queue", &[]).unwrap();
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
    assert_eq!(frozen, REJUDGED_VERDICTS.len(), "各执行者冻结条数之和 = 单独跑一次的条数（结论不重复）");
    Placeholders::new(now.date_naive()).assert_rows(&mut client, "补判冻结的结论", VERDICTS, REJUDGED_VERDICTS);
    assert_eq!(audits(&mut client, "断流后补跑漏检判定").len(), 1, "补判只记一次");
    let rejudged: i64 = client.query_one("SELECT COUNT(*) FROM ferry_link_outages WHERE rejudged_at IS NOT NULL", &[]).unwrap().get(0);
    assert_eq!(rejudged, 1);
}
