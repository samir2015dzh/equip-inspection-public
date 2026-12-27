//! #43 PostgreSQL 版业务模块的用例（设备档案、模板版本、采集端设置……随交付逐批补）。
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过），见 pg::testing。
//! 口径：结果按写在用例里的期望值核对（#74④ 之前有一部分是与 SQLite 旧版同名函数对拍，期望值就是那时取下来的）；
//! 并发用例用多线程 + 连接池，不用单连接假并发。

use crate::devices::{self, NewDevice, STATUS_RETIRED};
use crate::pg::testing::TestDb;
use crate::pg::{lock_device, write_tx};
use crate::templates_store::{self, ItemDef};
use crate::tests_expect::Placeholders;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use chrono::NaiveDate;
use ei_core::item_rules::FillKind;
use std::sync::{Arc, Barrier};

fn day(text: &str) -> NaiveDate {
    text.parse().expect("日期")
}

fn new_device(code: &str) -> NewDevice {
    NewDevice {
        code: code.into(),
        name: "演示车床".into(),
        division: "精密加工事业部".into(),
        team: "一班组".into(),
        category: "车床".into(),
        template_id: None,
        shift_plan: None,
        status: None,
    }
}

fn item(name: &str) -> ItemDef {
    ItemDef {
        id: 0,
        seq: 1,
        part: "主轴".into(),
        name: name.into(),
        standard: "无异响".into(),
        method: "听".into(),
        fill_kind: FillKind::Check,
        range: None,
        required: false,
        safety_critical: false,
        range_source: String::new(),
    }
}

#[test]
fn 设备_建档_重发_停用_恢复_令牌不复用_停用关事件_全程留痕() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let id = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-001"), "测试", today)).unwrap();
    let device = devices::pg::get_device(&mut client, id).unwrap().expect("建好的设备");
    assert_eq!(device.code, "JC-001");
    assert_eq!(devices::pg::shift_plan_on(&mut client, id, today).unwrap(), ei_core::calendar::ALL_SHIFT_KEYS_TEXT);
    assert!(devices::pg::find_token_record(&mut client, &device.qr_token).unwrap().is_some_and(|r| r.revoked_at.is_none()));
    // 同编号再建档被拒
    let again = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-001"), "测试", today));
    assert!(format!("{:#}", again.unwrap_err()).contains("已存在"));

    let new_token = write_tx(&mut client, "重发", |tx| {
        lock_device(tx, id)?;
        devices::pg::reissue_token(tx, id, "标签污损", "测试")
    })
    .unwrap();
    let old = devices::pg::find_token_record(&mut client, &device.qr_token).unwrap().unwrap();
    assert_eq!(old.revoke_kind.as_deref(), Some(devices::REVOKE_KIND_REISSUED));
    assert_eq!(devices::pg::get_device(&mut client, id).unwrap().unwrap().qr_token, new_token);

    // 停用时有一条进行中事件，选随停用关闭
    client
        .execute(
            "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, state, division) VALUES ($1, 1, '主轴', '2026-12-01T08:00:00+08:00', '2026-12-01T08:00:00+08:00', 'open', '精密加工事业部')",
            &[&id],
        )
        .unwrap();
    write_tx(&mut client, "停用", |tx| {
        lock_device(tx, id)?;
        devices::pg::retire_device(tx, id, today, "报废", true, "测试")
    })
    .unwrap();
    assert_eq!(devices::pg::status_on(&mut client, id, today).unwrap(), STATUS_RETIRED);
    let open: i64 = client.query_one("SELECT COUNT(*) FROM abnormal_events WHERE device_id=$1 AND state='open'", &[&id]).unwrap().get(0);
    assert_eq!(open, 0);
    assert!(devices::pg::find_active_by_code(&mut client, "JC-001").unwrap().is_none());
    // 再停用一次被拒（条件更新）
    assert!(write_tx(&mut client, "停用", |tx| devices::pg::retire_device(tx, id, today, "报废", true, "测试")).is_err());

    let restored = write_tx(&mut client, "恢复", |tx| {
        lock_device(tx, id)?;
        devices::pg::restore_device(tx, id, "误停用", day("2026-12-03"), "测试")
    })
    .unwrap();
    assert_eq!(devices::pg::status_on(&mut client, id, day("2026-12-03")).unwrap(), devices::STATUS_IN_USE);
    assert_eq!(devices::pg::find_active_by_code(&mut client, "JC-001").unwrap().unwrap().qr_token, restored);
    let restorations: i64 = client.query_one("SELECT COUNT(*) FROM device_restorations", &[]).unwrap().get(0);
    assert_eq!(restorations, 1);
}

#[test]
fn 设备_班次状态班组模板绑定() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let id = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-002"), "测试", today)).unwrap();
    write_tx(&mut client, "班次", |tx| {
        lock_device(tx, id)?;
        devices::pg::set_shift_plan(tx, id, "day", day("2026-12-05"), "测试", "")?;
        devices::pg::set_status(tx, id, "闲置", day("2026-12-10"), Some(day("2026-12-12")), "检修", "测试")?;
        devices::pg::set_team(tx, id, " 二班组 ", "测试")?;
        devices::pg::bind_template(tx, id, None, "测试")
    })
    .unwrap();
    assert_eq!(devices::pg::shift_plan_on(&mut client, id, day("2026-12-04")).unwrap(), ei_core::calendar::ALL_SHIFT_KEYS_TEXT);
    assert_eq!(devices::pg::shift_plan_on(&mut client, id, day("2026-12-05")).unwrap(), "day");
    assert_eq!(devices::pg::status_on(&mut client, id, day("2026-12-11")).unwrap(), "闲置");
    assert_eq!(
        devices::pg::current_status_period(&mut client, id, day("2026-12-11")).unwrap(),
        Some(("闲置".into(), "2026-12-10".into(), "2026-12-12".into()))
    );
    // 改回在用：区间收口到前一天
    write_tx(&mut client, "在用", |tx| devices::pg::set_status(tx, id, devices::STATUS_IN_USE, day("2026-12-11"), None, "修好", "测试")).unwrap();
    assert_eq!(devices::pg::status_on(&mut client, id, day("2026-12-11")).unwrap(), devices::STATUS_IN_USE);
    assert_eq!(devices::pg::get_device(&mut client, id).unwrap().unwrap().team, "二班组");
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log", &[]).unwrap().get(0);
    assert!(audits >= 6);
}

#[test]
fn 设备_编号排序按字节序() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    for code in ["b-2", "B-1", "a-3", "甲-1", "_x"] {
        write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device(code), "测试", day("2026-12-01"))).unwrap();
    }
    let codes: Vec<String> = devices::pg::all_devices(&mut client).unwrap().into_iter().map(|d| d.code).collect();
    let mut expected = codes.clone();
    expected.sort(); // Rust 字符串比较 = 字节序 = SQLite 默认二进制比较
    assert_eq!(codes, expected);
}

#[test]
fn 设备_并发建同编号只成一份() {
    let Some(test_db) = TestDb::create() else { return };
    let pool = test_db.app_pool(std::time::Duration::from_secs(5), 8);
    let barrier = Arc::new(Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let (pool, barrier) = (pool.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-SAME"), "测试", day("2026-12-01"))).is_ok()
            })
        })
        .collect();
    let ok = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(ok, 1);
    let count: i64 = pool.get().unwrap().query_one("SELECT COUNT(*) FROM devices WHERE code='JC-SAME'", &[]).unwrap().get(0);
    assert_eq!(count, 1);
}

#[test]
fn 模板_改版不换编号_固化版本_并发发布版本号不重号() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let first = write_tx(&mut client, "发布", |tx| templates_store::pg::publish_version(tx, "车床日检", vec![item("主轴"), item("导轨")], "测试", "首版", true)).unwrap();
    assert_eq!(first.version, 1);
    let unchanged = write_tx(&mut client, "发布", |tx| {
        let mut items = vec![item("主轴"), item("导轨")];
        for (i, it) in items.iter_mut().enumerate() {
            it.id = templates_store::pg::current_items(tx, first.template_id)?.unwrap()[i].id;
        }
        templates_store::pg::publish_version(tx, "车床日检", items, "测试", "重跑", true)
    })
    .unwrap();
    assert!(!unchanged.created);
    let second = write_tx(&mut client, "发布", |tx| templates_store::pg::publish_version(tx, "车床日检", vec![item("主轴"), item("尾座")], "测试", "改版", false)).unwrap();
    assert_eq!(second.version, 2);
    let v1 = templates_store::pg::version_items(&mut client, first.template_id, 1).unwrap().unwrap();
    let v2 = templates_store::pg::current_items(&mut client, first.template_id).unwrap().unwrap();
    assert_eq!(v1[0].id, v2[0].id, "同名点检项改版不换编号");
    assert!(second.change_summary.contains("新增 尾座") && second.change_summary.contains("删除 导轨"));
    // 固化版本：包里的版本对得上就用它；对不上按收到时刻取当时最新
    let received = ei_core::calendar::factory_now();
    let frozen = templates_store::pg::frozen_version_for(&mut client, Some(first.template_id), first.template_id, 9, &received).unwrap().unwrap();
    assert_eq!(frozen.1, 2);

    // 八个线程同时发布同一模板：版本号 3..=10 各一次，不重号、不丢
    let pool = test_db.app_pool(std::time::Duration::from_secs(5), 8);
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|n| {
            let (pool, barrier) = (pool.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                write_tx(&mut client, "发布", |tx| {
                    templates_store::pg::publish_version(tx, "车床日检", vec![item("主轴"), item(&format!("项{n}"))], "测试", "并发", false)
                })
                .unwrap()
                .version
            })
        })
        .collect();
    let mut versions: Vec<i64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    versions.sort_unstable();
    assert_eq!(versions, (3..=10).collect::<Vec<_>>());
    assert_eq!(templates_store::pg::current_version(&mut client, first.template_id).unwrap(), Some(10));
}

#[test]
fn 采集端设置_标签与开关的读法() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    use crate::collector_settings::pg;
    assert!(!pg::abnormal_report_enabled(&mut client, "精密加工事业部").unwrap());
    assert!(pg::abnormal_report_switches(&mut client).unwrap().is_empty());
    assert!(pg::abnormal_report_states(&mut client, &["精密加工事业部".to_string()]).unwrap().is_empty());
    assert_eq!(pg::division_tags(&mut client, "精密加工事业部").unwrap(), None);
    client
        .batch_execute(
            "INSERT INTO collector_division_switches VALUES ('abnormal_report', '精密加工事业部', 1, '测试', '2026-12-01T08:00:00+08:00'),
                                                            ('abnormal_report', '重型装配事业部', 0, '测试', '2026-12-01T08:00:00+08:00');
             INSERT INTO fault_tag_lists VALUES ('重型装配事业部', '[\"漏油\"]', '测试', 't'), ('精密加工事业部', '[]', '测试', 't');",
        )
        .unwrap();
    assert!(pg::abnormal_report_enabled(&mut client, "精密加工事业部").unwrap());
    assert!(!pg::abnormal_report_enabled(&mut client, "重型装配事业部").unwrap());
    let switches: Vec<(String, bool)> = pg::abnormal_report_switches(&mut client).unwrap().into_iter().map(|s| (s.division, s.enabled)).collect();
    let mut sorted = switches.clone();
    sorted.sort();
    assert_eq!(switches, sorted, "按事业部排好序下发，两次生成逐字相同");
    assert_eq!(pg::switched_divisions(&mut client).unwrap().len(), 2);
    assert_eq!(pg::division_tags(&mut client, "精密加工事业部").unwrap(), Some(vec![]));
    let all = pg::all_fault_tags(&mut client).unwrap();
    let divisions: Vec<&str> = all.iter().map(|t| t.division.as_str()).collect();
    let mut sorted = divisions.clone();
    sorted.sort();
    assert_eq!(divisions, sorted);
    assert_eq!(all.iter().find(|t| t.division == "重型装配事业部").unwrap().tags, vec!["漏油".to_string()]);
}

#[test]
fn 调拨可见_授权的与调走的各取各的_过去的班次归当时的事业部() {
    use crate::scope::Scope;
    use crate::scope::pg::SqlArgs;
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let a = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-101"), "测试", today)).unwrap();
    let b = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-102"), "测试", today)).unwrap();
    let c = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-103"), "测试", today)).unwrap();
    // a：两次从精密调入冲压；b：调入后授权看历史；c：没调拨
    for (device, at) in [(a, "2026-11-03T10:00:00+08:00"), (a, "2026-11-25T09:00:00+08:00"), (b, "2026-11-10T09:00:00+08:00")] {
        client
            .execute(
                "INSERT INTO device_transfers(device_id, from_division, to_division, transferred_at, transferred_by, reason) VALUES ($1,'精密加工事业部','冲压事业部',$2,'测试','调拨')",
                &[&device, &at],
            )
            .unwrap();
    }
    client
        .execute("INSERT INTO device_history_grants(device_id, division, granted_by, granted_at) VALUES ($1,'冲压事业部','测试','2026-11-11T09:00:00+08:00')", &[&b])
        .unwrap();
    let all: Vec<_> = [a, b, c].iter().map(|id| devices::pg::get_device(&mut client, *id).unwrap().unwrap()).collect();
    let mine = Scope { divisions: Some(vec!["冲压事业部".into()]) };
    // 冲压：授权过的 b 调拨前后都看得到，没授权的 a 只看得到归冲压的班次
    let view = crate::pilot::pg::shift_view(&mut client, &mine).unwrap();
    let old = ("精密加工事业部", "");
    assert_eq!([a, b, c].map(|id| view.shows(id, old)), [false, true, false]);
    assert!(view.shows(a, ("冲压事业部", "一班")));
    // 精密：调走的设备过去的报表照列，调走之日在期间首日之前的不列；全厂用不着
    let former = Scope::divisions(vec!["精密加工事业部".into()]);
    let mut moved = |scope: &Scope, since: &str| {
        let mut ids: Vec<i64> = crate::pilot::pg::moved_out(&mut client, scope, day(since)).unwrap().into_keys().collect();
        ids.sort();
        ids
    };
    assert_eq!(moved(&former, "2026-11-01"), vec![a, b]);
    assert_eq!(moved(&former, "2026-11-25"), vec![a], "调走当天算在内");
    assert_eq!(moved(&former, "2026-11-26"), Vec::<i64>::new());
    assert_eq!(moved(&Scope::whole_factory(), "2026-11-01"), Vec::<i64>::new());
    // 晚到、补报的数据记在班次那天的归属名下：调拨当天起算新事业部
    let mut unit = |date: &str| crate::pilot::pg::unit_on(&mut client, &all[1], day(date)).unwrap().0;
    assert_eq!([unit("2026-11-09"), unit("2026-11-10")], ["精密加工事业部".to_string(), all[1].division.clone()]);

    assert!(crate::pilot::pg::record_visible(&mut client, &mine, "精密加工事业部", b).unwrap());
    assert!(!crate::pilot::pg::record_visible(&mut client, &mine, "精密加工事业部", a).unwrap());
    assert!(crate::pilot::pg::record_visible(&mut client, &mine, "冲压事业部", a).unwrap());

    // 过滤片段与参数：同一个数组参数用两次
    let mut args = SqlArgs::new();
    let filter = crate::pilot::pg::record_scope_sql(&mine, "d.division", "d.id", &mut args);
    let sql = format!("SELECT d.id FROM devices d WHERE TRUE{filter} ORDER BY d.id");
    let ids: Vec<i64> = client.query(&sql, &args.as_params()).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![b]);
    let mut args = SqlArgs::new();
    let filter = mine.pg_filter("division", &mut args);
    assert_eq!(client.query(&format!("SELECT id FROM devices WHERE TRUE{filter}"), &args.as_params()).unwrap().len(), 0);
    let mut args = SqlArgs::new();
    let filter = Scope { divisions: Some(vec![]) }.pg_filter("division", &mut args);
    assert_eq!(client.query(&format!("SELECT id FROM devices WHERE TRUE{filter}"), &args.as_params()).unwrap().len(), 0);
}

/// 同一组异常事件分别放进 SQLite 样例库与 PostgreSQL 库，事件清单（各种筛选）逐行比对。
/// 业务规格 第 4 条（异常事件清单）、第 9 条（按事业部分权）；#74④ 起各种范围与筛选应列出哪几条、每条一行什么样都写在用例里。
/// 守的规则：重算撤销的不列；误报作废的默认不列、要看才列；进行中的排在已关闭的前面，各自按开始时刻从晚到早；
/// 持续时长按自然时间算，进行中的算到此刻、已关闭的算到关闭时刻；只列看得见的事业部的事件（按开事件时的事业部）。
#[test]
fn 报表_事件清单各种范围与筛选应列出的事件与每条的内容逐行与期望相符() {
    use crate::reporting::{self, EventFilter};
    use crate::scope::Scope;
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    const OWN_DIVISION: &str = "精密加工事业部";
    let mut spec = new_device("101-01");
    spec.name = "数控车床 CK6140".into();
    spec.division = OWN_DIVISION.into();
    let device_id = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &spec, "测试", day("2026-11-01"))).unwrap();
    // (项, 开始, 关闭, 状态, 关闭方式, 作废, 开事件时的事业部：A = 本事业部，B = 别的事业部)
    let events: [(&str, &str, Option<&str>, &str, &str, &str, &str); 6] = [
        ("主轴", "2026-11-20T08:00:00+08:00", None, "open", "", "", "A"),
        ("导轨", "2026-11-18T09:30:00+08:00", Some("2026-11-21T10:00:00+08:00"), "closed", "点检恢复正常", "", "A"),
        ("油位", "2026-11-25T16:00:00+08:00", None, "open", "", "pending", "A"),
        ("气压", "2026-11-05T08:00:00+08:00", Some("2026-11-06T08:00:00+08:00"), "closed", "人工关闭", "voided", "A"),
        ("护罩", "2026-11-22T08:00:00+08:00", None, "retracted", "", "", "A"),
        ("冷却", "2026-11-22T08:00:00+08:00", None, "open", "", "", "B"),
    ];
    for (item, opened, closed, state, mode, void, which) in events {
        let division = if which == "A" { OWN_DIVISION } else { "冲压事业部" };
        let close_mode = if mode.is_empty() { None } else { Some(mode) };
        client
            .execute(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, closed_at, close_mode, state, division, void_state) VALUES ($1,1,$2,$3,$4,$5,$6,$7,$8,$9)",
                &[&device_id, &item, &opened, &opened, &closed, &close_mode, &state, &division, &void],
            )
            .unwrap();
    }
    let now = ei_core::calendar::parse_moment("2026-11-26T12:00:00+08:00").unwrap();
    // 清单里的一行：设备编号|项|事业部|状态|持续分钟数|持续时长|关闭时刻
    let shape = |rows: Vec<reporting::EventRow>| -> Vec<String> {
        rows.into_iter()
            .map(|r| format!("{}|{}|{}|{}|{}|{}|{}", r.code, r.item_name, r.division, r.state_text, r.duration_minutes, r.duration_text, r.closed_at.unwrap_or_default()))
            .collect()
    };
    // 每条事件列出来时的一行（此刻是 11-26 12:00）。「护罩」是重算撤销的，哪种筛选都不列
    let line_of = |item: &str| -> &'static str {
        match item {
            "油位" => "101-01|油位|精密加工事业部|进行中（待确认作废）|1200|20 小时 0 分|",
            "冷却" => "101-01|冷却|冲压事业部|进行中|6000|4 天 4 小时|",
            "主轴" => "101-01|主轴|精密加工事业部|进行中|8880|6 天 4 小时|",
            "导轨" => "101-01|导轨|精密加工事业部|已关闭（点检恢复正常）|4350|3 天 0 小时|2026-11-21T10:00:00+08:00",
            "气压" => "101-01|气压|精密加工事业部|误报作废|1440|1 天 0 小时|2026-11-06T08:00:00+08:00",
            other => panic!("期望里没有「{other}」这一条"),
        }
    };
    let whole_factory = Scope { divisions: None };
    let own_only = Scope { divisions: Some(vec![OWN_DIVISION.to_string()]) };
    let nothing = Scope { divisions: Some(vec![]) };
    let default = EventFilter::default();
    let with_voided = EventFilter { include_voided: true, ..Default::default() };
    let only_open = EventFilter { only_open: true, ..Default::default() };
    let only_closed = EventFilter { only_closed: true, include_voided: true, ..Default::default() };
    // 11-21 ~ 11-23 这三天里存续过的：之后才开始的「油位」、之前就结束的「气压」不在内
    let in_period = EventFilter { period: Some((day("2026-11-21"), day("2026-11-23"))), include_voided: true, ..Default::default() };
    // （范围, 筛选, 应列出的事件，按清单的先后）
    let cases: [(&Scope, &EventFilter, &[&str]); 15] = [
        (&whole_factory, &default, &["油位", "冷却", "主轴", "导轨"]),
        (&whole_factory, &with_voided, &["油位", "冷却", "主轴", "导轨", "气压"]),
        (&whole_factory, &only_open, &["油位", "冷却", "主轴"]),
        (&whole_factory, &only_closed, &["导轨", "气压"]),
        (&whole_factory, &in_period, &["冷却", "主轴", "导轨"]),
        (&own_only, &default, &["油位", "主轴", "导轨"]),
        (&own_only, &with_voided, &["油位", "主轴", "导轨", "气压"]),
        (&own_only, &only_open, &["油位", "主轴"]),
        (&own_only, &only_closed, &["导轨", "气压"]),
        (&own_only, &in_period, &["主轴", "导轨"]),
        (&nothing, &default, &[]),
        (&nothing, &with_voided, &[]),
        (&nothing, &only_open, &[]),
        (&nothing, &only_closed, &[]),
        (&nothing, &in_period, &[]),
    ];
    for (scope, filter, listed) in cases {
        let expected: Vec<&str> = listed.iter().map(|item| line_of(item)).collect();
        assert_eq!(shape(reporting::pg::event_rows(&mut client, scope, filter, &now, None).unwrap()), expected, "范围 {:?} 筛选 {:?}", scope.divisions, filter);
        // 再按设备筛：这些事件都在这一台上，结果不变
        let on_device = EventFilter { device_id: Some(device_id), ..filter.clone() };
        assert_eq!(shape(reporting::pg::event_rows(&mut client, scope, &on_device, &now, None).unwrap()), expected, "按设备筛：范围 {:?} 筛选 {:?}", scope.divisions, filter);
    }
    let all = reporting::pg::event_rows(&mut client, &whole_factory, &with_voided, &now, None).unwrap();
    assert_eq!(all.len(), 5, "重算撤销的不列");
    assert_eq!(all[0].state, "open");
    assert_eq!(reporting::pg::visible_divisions(&mut client, &whole_factory).unwrap(), vec![OWN_DIVISION.to_string()]);
}

#[test]
fn 更正_疑问两人同时跟进只成一份() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let id = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-201"), "测试", day("2026-11-01"))).unwrap();
    let submission: i64 = client
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             VALUES ('u-1',$1,'2026-11-20','early',1,'current','张三','2026-11-20T08:30:00+08:00','on_time','2026-11-20T08:31:00+08:00','采集端','精密加工事业部') RETURNING id",
            &[&id],
        )
        .unwrap()
        .get(0);
    let head = crate::corrections::pg::submission_head(&mut client, submission).unwrap().expect("记录");
    assert_eq!(head.shift_key, "early");
    assert!(crate::corrections::pg::submission_head(&mut client, submission + 999).unwrap().is_none());
    let query = write_tx(&mut client, "标疑问", |tx| crate::corrections::pg::raise_query(tx, &head, "数值偏大", "设备员")).unwrap();
    let pool = Arc::new(test_db.app_pool(std::time::Duration::from_secs(5), 4));
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|n| {
            let (pool, barrier) = (pool.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                write_tx(&mut client, "跟进", |tx| crate::corrections::pg::resolve_query(tx, query, &format!("已核实 {n}"), "设备员")).is_ok()
            })
        })
        .collect();
    let ok = handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count();
    assert_eq!(ok, 1, "只有一人跟进成功，其余被明确拒绝");
    let resolved: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action='疑问已跟进'", &[]).unwrap().get(0);
    assert_eq!(resolved, 1, "两人同时跟进只留一条");
}

fn sheet(code: &str, name: &str, category: &str) -> crate::device_import::SheetDevice {
    crate::device_import::SheetDevice {
        code: code.into(),
        name: Some(name.into()),
        division: "精密加工事业部".into(),
        team: None,
        category: Some(category.into()),
        shift_plan: None,
        status: None,
        template_name: String::new(),
        profile: Default::default(),
        sheet_notes: Vec::new(),
    }
}

#[test]
fn 名单导入_同一批四人同时确认只处理一次() {
    use crate::device_import::{ACTION_ADD, ACTION_UPDATE, pg};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-301"), "测试", today)).unwrap();
    let parsed = vec![
        (3, "JC-301".to_string(), Ok(sheet("JC-301", "改名车床", "车床"))),
        (4, "JC-302".to_string(), Ok(sheet("JC-302", "新铣床", "铣床"))),
        (5, "JC-303".to_string(), Ok(sheet("JC-303", "新磨床", "磨床"))),
        (6, "JC-302".to_string(), Ok(sheet("JC-302", "重复行", "铣床"))),
        (7, "JC-304".to_string(), Err("缺少事业部".to_string())),
    ];
    let rows = pg::precheck(&mut client, parsed, &|_| true, today).unwrap();
    let actions: Vec<&str> = rows.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, vec![ACTION_UPDATE, ACTION_ADD, ACTION_ADD, "错误", "错误"]);
    let batch = write_tx(&mut client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "设备员")).unwrap();

    let pool = Arc::new(test_db.app_pool(std::time::Duration::from_secs(5), 4));
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (pool, barrier) = (pool.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                pg::commit_batch(&mut client, batch, "设备员", &|_| true, day("2026-12-01")).map_err(|e| e.to_string())
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let ok: Vec<_> = outcomes.iter().filter_map(|o| o.as_ref().ok()).collect();
    assert_eq!(ok.len(), 1, "{outcomes:?}");
    assert!(ok[0].iter().all(|r| r.2), "{:?}", ok[0]);
    assert!(outcomes.iter().filter_map(|o| o.as_ref().err()).all(|e| e.contains("不能重复提交")));
    let mut count = |code: &str| -> i64 { client.query_one("SELECT count(*) FROM devices WHERE code=$1", &[&code]).unwrap().get(0) };
    assert_eq!((count("JC-302"), count("JC-303")), (1, 1));
    assert_eq!(devices::pg::find_active_by_code(&mut client, "JC-301").unwrap().unwrap().name, "改名车床");
    let (state, _, results) = pg::load_batch(&mut client, batch).unwrap().unwrap();
    assert_eq!((state.as_str(), results.unwrap().len()), (pg::STATE_COMMITTED, 3));
    let audits: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action='设备名单导入提交'", &[]).unwrap().get(0);
    assert_eq!(audits, 1);
    // 再确认一次：明确拒绝
    assert!(pg::commit_batch(&mut client, batch, "设备员", &|_| true, today).unwrap_err().to_string().contains("已提交过"));
}

#[test]
fn 名单导入_预检后别人抢先建了同编号_这行明确失败不建两份() {
    use crate::device_import::pg;
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let parsed = vec![(3, "JC-401".to_string(), Ok(sheet("JC-401", "新车床", "车床"))), (4, "JC-402".to_string(), Ok(sheet("JC-402", "新铣床", "铣床")))];
    let rows = pg::precheck(&mut client, parsed, &|_| true, today).unwrap();
    let batch = write_tx(&mut client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "设备员")).unwrap();
    write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device("JC-401"), "别人", today)).unwrap();
    let results = pg::commit_batch(&mut client, batch, "设备员", &|_| true, today).unwrap();
    assert_eq!(results.iter().map(|r| (r.1.as_str(), r.2)).collect::<Vec<_>>(), vec![("JC-401", false), ("JC-402", true)]);
    assert!(results[0].3.contains("已被他人新增"));
}

/// 测试用：直接在库里建一个班组（等于在班组页新建）。
fn add_team(client: &mut postgres::Client, division: &str, name: &str) {
    client.execute("INSERT INTO teams(name, division, leader, created_by, created_at) VALUES ($1,$2,'','测试','2026-12-01T08:00:00+08:00')", &[&name, &division]).unwrap();
}

/// 工单 #78④（项目方 2026-12-23 定）：名单导入的「新增」行，班组在本事业部还没建的，预检就拒绝这一行、请先到班组页新建，
/// 不自动建班组；别的事业部有同名班组不算。没填班组的照常新增；「更新」行的班组照旧只列「已忽略」（#11 裁定①）。
#[test]
fn t78_4_名单导入_新增行的班组本事业部没有_预检拒绝这一行_不自动建班组() {
    use crate::device_import::{ACTION_ADD, ACTION_ERROR, ACTION_UNCHANGED, pg};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    add_team(&mut client, "精密加工事业部", "甲班组");
    add_team(&mut client, "冲压事业部", "乙班组");
    let mut existing = new_device("JC-505");
    existing.team = String::new();
    write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &existing, "测试", today)).unwrap();
    let with_team = |code: &str, team: Option<&str>| {
        let mut row = sheet(code, "演示车床", "车床");
        row.team = team.map(str::to_string);
        (code.to_string(), Ok(row))
    };
    let parsed: Vec<_> = [
        with_team("JC-501", Some("甲班组")),
        with_team("JC-502", Some("乙班组")),
        with_team("JC-503", None),
        with_team("JC-504", Some("")),
        with_team("JC-505", Some("没建过的班组")),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (code, row))| (index + 3, code, row))
    .collect();
    let rows = pg::precheck(&mut client, parsed, &|_| true, today).unwrap();
    let actions: Vec<&str> = rows.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, vec![ACTION_ADD, ACTION_ERROR, ACTION_ADD, ACTION_ADD, ACTION_UNCHANGED]);
    assert_eq!(rows[1].error.as_deref(), Some("精密加工事业部 下没有班组「乙班组」，请先到班组页新建"), "别的事业部的同名班组不算");
    assert!(rows[4].error.is_none() && rows[4].ignored.iter().any(|text| text.contains("班组")), "更新行的班组照旧只列已忽略：{:?}", rows[4]);

    let batch = write_tx(&mut client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "设备员")).unwrap();
    let results = pg::commit_batch(&mut client, batch, "设备员", &|_| true, today).unwrap();
    assert_eq!(results.iter().map(|r| (r.1.as_str(), r.2)).collect::<Vec<_>>(), vec![("JC-501", true), ("JC-503", true), ("JC-504", true)], "错误行不提交：{results:?}");
    assert!(devices::pg::find_active_by_code(&mut client, "JC-502").unwrap().is_none(), "被拒的行没有建档");
    assert_eq!(devices::pg::find_active_by_code(&mut client, "JC-501").unwrap().unwrap().team, "甲班组");
    assert_eq!(devices::pg::find_active_by_code(&mut client, "JC-505").unwrap().unwrap().team, "", "更新行不改班组");
    let teams: i64 = client.query_one("SELECT count(*) FROM teams", &[]).unwrap().get(0);
    assert_eq!(teams, 2, "没有自动建班组");
}

/// 工单 #78④：确认提交时按当时的库再核一遍班组。预检之后班组没有了（被删、改了名），
/// 这一行明确失败、说明原因，不建档、不自动建班组；别的行照常。
/// 并发：确认时别人正在删这个班组（事务还没提交）——确认这一行等它有了结果再判，不会按删之前看到的建档。
#[test]
fn t78_4_名单导入_预检后班组没有了_确认时这一行明确失败_其余照常() {
    use crate::device_import::{ACTION_ADD, pg};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    for team in ["甲班组", "乙班组", "丙班组"] {
        add_team(&mut client, "精密加工事业部", team);
    }
    let with_team = |code: &str, team: &str| {
        let mut row = sheet(code, "演示车床", "车床");
        row.team = Some(team.to_string());
        row
    };
    let parsed = vec![
        (3, "JC-511".to_string(), Ok(with_team("JC-511", "甲班组"))),
        (4, "JC-512".to_string(), Ok(with_team("JC-512", "乙班组"))),
        (5, "JC-513".to_string(), Ok(with_team("JC-513", "丙班组"))),
        (6, "JC-514".to_string(), Ok(sheet("JC-514", "演示车床", "车床"))),
    ];
    let rows = pg::precheck(&mut client, parsed, &|_| true, today).unwrap();
    assert!(rows.iter().all(|r| r.action == ACTION_ADD), "预检时班组都在：{rows:?}");
    let batch = write_tx(&mut client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "设备员")).unwrap();
    // 预检之后：甲班组被删，乙班组改了名
    client.execute("DELETE FROM teams WHERE name='甲班组'", &[]).unwrap();
    client.execute("UPDATE teams SET name='乙班组（新名）' WHERE name='乙班组'", &[]).unwrap();
    // 确认的同时别人正在删丙班组：删的事务开着、还没提交，确认这一行要等它
    let pool = Arc::new(test_db.app_pool(std::time::Duration::from_secs(5), 2));
    let deleting = Arc::new(Barrier::new(2));
    let deleter = {
        let (pool, deleting) = (pool.clone(), deleting.clone());
        std::thread::spawn(move || {
            let mut client = pool.get().unwrap();
            let mut tx = client.transaction().unwrap();
            tx.execute("DELETE FROM teams WHERE name='丙班组'", &[]).unwrap();
            deleting.wait();
            // 留出时间让确认走到丙班组那一行（它该在那里等着）
            std::thread::sleep(std::time::Duration::from_millis(600));
            tx.commit().unwrap();
        })
    };
    deleting.wait();
    let results = pg::commit_batch(&mut client, batch, "设备员", &|_| true, today).unwrap();
    deleter.join().unwrap();
    assert_eq!(
        results.iter().map(|r| (r.1.as_str(), r.2)).collect::<Vec<_>>(),
        vec![("JC-511", false), ("JC-512", false), ("JC-513", false), ("JC-514", true)],
        "{results:?}"
    );
    for (index, team) in [(0, "甲班组"), (1, "乙班组"), (2, "丙班组")] {
        let text = &results[index].3;
        assert!(text.contains(&format!("精密加工事业部 下没有班组「{team}」，请先到班组页新建")) && text.contains("重新上传预检"), "{text}");
    }
    let created: i64 = client.query_one("SELECT count(*) FROM devices WHERE code IN ('JC-511','JC-512','JC-513')", &[]).unwrap().get(0);
    assert_eq!(created, 0, "班组没有了的行不建档");
    let teams: Vec<String> = client.query("SELECT name FROM teams ORDER BY name", &[]).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(teams, ["乙班组（新名）"], "没有自动把班组建回来");
}

/// #11 第 5 条（设备名单导入的预检）；#74④ 起预检每一行的结论写在用例里。
/// 守的规则：已有编号的行列出要改的字段（原值 → 新值），班组、设备状态这两样受保护、表里写了也不改，只提示；
/// 绑定的模板找不到，这一行报错；没绑模板的新增行给提示；同一张表里编号重复，后出现的那一行报错。
#[test]
fn 名单导入_预检每一行的动作_改动_不改的字段_提示与报错逐行与期望相符() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    // 库里已有的一台
    const CODE: &str = "101-01";
    let mut spec = new_device(CODE);
    spec.name = "数控车床 CK6140".into();
    spec.division = "精密加工事业部".into();
    spec.category = "数控车床".into();
    spec.team = "甲班组".into();
    write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &spec, "测试", today)).unwrap();
    let mut changed = sheet(CODE, "改名", "新类别");
    changed.team = Some("别的班组".into());
    changed.status = Some("闲置".into());
    let mut moved = sheet(CODE, "x", "y");
    moved.division = "冲压事业部".into();
    let mut templ = sheet("NEW-1", "n", "c");
    templ.template_name = "不存在的模板".into();
    let parsed = vec![
        (3, CODE.to_string(), Ok(changed)),
        (4, "NEW-1".to_string(), Ok(templ)),
        (5, "NEW-2".to_string(), Ok(sheet("NEW-2", "n", "c"))),
        (6, CODE.to_string(), Ok(moved)),
    ];
    let allowed = |d: &str| d != "冲压事业部";
    let device_id = devices::pg::find_active_by_code(&mut client, CODE).unwrap().unwrap().id;
    // 一行的样子：表里第几行|动作|要改的字段（字段, 原值, 新值）|表里写了但不改的|提示|报错
    let rows: Vec<String> = crate::device_import::pg::precheck(&mut client, parsed, &allowed, today)
        .unwrap()
        .into_iter()
        .map(|r| format!("{}|{}|{:?}|{:?}|{:?}|{}", r.line, r.action, r.changes, r.ignored, r.notes, r.error.unwrap_or_default().replace(&format!("/devices/{device_id}"), "/devices/ID")))
        .collect();
    assert_eq!(
        rows,
        [
            "3|更新|[(\"设备名称\", \"数控车床 CK6140\", \"改名\"), (\"类别\", \"数控车床\", \"新类别\")]|[\"班组（表里「别的班组」，现为「甲班组」；班组受保护，请在设备详情页由设备员改）\", \"设备状态（表里「闲置」，现为「在用」）\"]|[]|",
            "4|错误|[]|[]|[]|绑定模板「不存在的模板」找不到",
            "5|新增|[]|[]|[\"未绑定模板：建档后采集端扫码会提示「尚未配置点检模板」，请尽快在设备详情页绑定\"]|",
            "6|错误|[]|[]|[]|编号与第 3 行重复（同一张表里一个编号只能出现一次）",
        ]
    );
}

/// 建一台设备、一条记录、若干条标红，返回（设备 id, 标红 id 列表）。kinds 用 store 里的标红种类。
fn seed_flags(client: &mut postgres::Client, code: &str, kinds: &[&str]) -> Vec<i64> {
    let id = write_tx(client, "建档", |tx| devices::pg::create_device(tx, &new_device(code), "测试", day("2026-11-01"))).unwrap();
    let submission: i64 = client
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             VALUES ($2,$1,'2026-11-20','early',1,'current','张三','2026-11-20T08:30:00+08:00','on_time','2026-11-20T08:31:00+08:00','采集端','精密加工事业部') RETURNING id",
            &[&id, &format!("u-{code}")],
        )
        .unwrap()
        .get(0);
    write_tx(client, "标红", |tx| {
        for kind in kinds {
            crate::store::pg::add_flag(tx, submission, id, kind, "演示")?;
        }
        Ok(())
    })
    .unwrap();
    client.query("SELECT id FROM flags WHERE device_id=$1 ORDER BY id", &[&id]).unwrap().iter().map(|r| r.get(0)).collect()
}

/// n 个线程齐发同一个操作，返回成功个数。
fn race<F>(test_db: &TestDb, n: usize, work: F) -> usize
where
    F: Fn(&mut postgres::Client) -> bool + Send + Sync + 'static,
{
    let pool = Arc::new(test_db.app_pool(std::time::Duration::from_secs(5), n as u32));
    let barrier = Arc::new(Barrier::new(n));
    let work = Arc::new(work);
    let handles: Vec<_> = (0..n)
        .map(|_| {
            let (pool, barrier, work) = (pool.clone(), barrier.clone(), work.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                work(&mut client)
            })
        })
        .collect();
    handles.into_iter().map(|h| h.join().unwrap()).filter(|ok| *ok).count()
}

#[test]
fn 标红复核_两人同时复核同一条只成一份_留痕只多一条() {
    use crate::flag_review::pg::{self as review, ReviewError};
    use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let ids = seed_flags(&mut client, "JC-501", &[crate::store::FLAG_ABNORMAL_TO_NORMAL, "照片拍摄时间异常"]);
    let (high, medium) = (ids[0], ids[1]);
    assert_eq!(review::load_flag(&mut client, high).unwrap().unwrap().risk, "high");
    let reviews = |client: &mut postgres::Client, id: i64| -> i64 { client.query_one("SELECT count(*) FROM flag_reviews WHERE flag_id=$1", &[&id]).unwrap().get(0) };

    // 中危：四个设备员同时复核
    let ok = race(&test_db, 4, move |client| {
        let flag = review::load_flag(client, medium).unwrap().unwrap();
        write_tx(client, "复核", |tx| review::review(tx, &flag, ROLE_DIVISION_STAFF, "设备员", "现场误报", 1).map_err(anyhow::Error::from)).is_ok()
    });
    assert_eq!((ok, reviews(&mut client, medium)), (1, 1));
    // 高危：两个设备员同时初核只成一份；再两个部门同时终核只成一份
    assert_eq!(
        race(&test_db, 2, move |client| {
            let flag = review::load_flag(client, high).unwrap().unwrap();
            write_tx(client, "初核", |tx| review::review(tx, &flag, ROLE_DIVISION_STAFF, "设备员", "疑似", 1).map_err(anyhow::Error::from)).is_ok()
        }),
        1
    );
    assert_eq!(
        race(&test_db, 2, move |client| {
            let flag = review::load_flag(client, high).unwrap().unwrap();
            write_tx(client, "终核", |tx| review::review(tx, &flag, ROLE_DEPARTMENT, "部门", "确认造假", 1).map_err(anyhow::Error::from)).is_ok()
        }),
        1
    );
    assert_eq!(reviews(&mut client, high), 2);
    // 抽查：同时退回只成一份；退回后重新待复核
    assert_eq!(
        race(&test_db, 3, move |client| {
            let flag = review::load_flag(client, medium).unwrap().unwrap();
            write_tx(client, "抽查", |tx| review::spot_check(tx, &flag, "部门", ROLE_DEPARTMENT, false, "退回重核").map_err(anyhow::Error::from)).is_ok()
        }),
        1
    );
    assert!(review::load_flag(&mut client, medium).unwrap().unwrap().reviewed_at.is_none());
    // 拿着旧状态再复核：被明确拒绝
    let stale = review::load_flag(&mut client, high).unwrap().unwrap();
    let mut client2 = test_db.app_client();
    let err = write_tx(&mut client2, "复核", |tx| {
        let mut old = stale.clone();
        old.reviewed_at = None;
        review::review(tx, &old, ROLE_DEPARTMENT, "部门", "再来", 1).map_err(anyhow::Error::from)
    })
    .unwrap_err();
    assert!(matches!(err.downcast_ref::<ReviewError>(), Some(ReviewError::Refused(text)) if text.contains("已经复核闭环")));
    assert_eq!(review::review_history(&mut client, medium).unwrap().len(), 2);
}

/// 工单 #78①：抽查以「看到的那次结论」为条件（口径与并发见 `flag_review::pg` 文件头）。三种撞车各自该得的结果：
///   一、几个人同时认可同一次结论：只成一个，认可留痕一条；
///   二、一人认可、一人退回同一次结论：只成先到的那个，留痕只多一条，标红的状态与成的那个一致；
///   三、拿着结论甲来认可时，结论甲已被别人退回、设备员又重新复核成了结论乙：被拒，结论乙仍待抽查。
#[test]
fn t78_1_抽查并发_同时认可只成一个_认可与退回只成一个_撞上重新复核的被拒() {
    use crate::flag_review::pg::{self as review, ReviewError};
    use crate::flag_review::{STAGE_SPOT_OK, STAGE_SPOT_REOPEN, STAGE_STAFF_CLOSE};
    use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
    use std::sync::atomic::{AtomicUsize, Ordering};
    /// 第二、三种撞车各重复几轮（每轮一条新标红）：两个线程谁先到不由用例决定，多跑几轮两种先后都容易碰上。
    const ROUNDS: usize = 6;
    /// 设备员复核闭环，返回闭环后读到的状态（之后各线程都拿它当「看到的那次结论」）。
    fn staff_close(client: &mut postgres::Client, flag_id: i64, note: &str) -> crate::flag_review::Flag {
        let flag = review::load_flag(client, flag_id).unwrap().unwrap();
        write_tx(client, "复核", |tx| review::review(tx, &flag, ROLE_DIVISION_STAFF, "设备员", note, 1).map_err(anyhow::Error::from)).expect("闭环");
        review::load_flag(client, flag_id).unwrap().unwrap()
    }
    /// 设备部门按「看到的那次结论」抽查，返回成没成。
    fn spot(client: &mut postgres::Client, seen: &crate::flag_review::Flag, accepted: bool) -> anyhow::Result<&'static str> {
        let note = if accepted { "认可" } else { "退回" };
        write_tx(client, "抽查", |tx| review::spot_check(tx, seen, "部门", ROLE_DEPARTMENT, accepted, note).map_err(anyhow::Error::from))
    }
    /// 复核留痕的阶段（按先后）。
    fn trail(client: &mut postgres::Client, flag_id: i64) -> Vec<String> {
        client.query("SELECT stage FROM flag_reviews WHERE flag_id=$1 ORDER BY id", &[&flag_id]).unwrap().iter().map(|row| row.get(0)).collect()
    }
    /// （已闭环, 当前结论已被抽查认可或带着退回意见）。
    fn state(client: &mut postgres::Client, flag_id: i64) -> (bool, bool) {
        let flag = review::load_flag(client, flag_id).unwrap().unwrap();
        (flag.reviewed_at.is_some(), flag.spot_checked_at.is_some())
    }

    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let ids = seed_flags(&mut client, "JC-781", &["照片拍摄时间异常"; 2 + 2 * ROUNDS]);

    // 一、四个人同时认可同一次结论（都拿着「还没人抽查」时读到的状态）
    let seen = staff_close(&mut client, ids[0], "现场误报");
    let accepted = race(&test_db, 4, move |client| spot(client, &seen, true).is_ok());
    assert_eq!((accepted, trail(&mut client, ids[0])), (1, vec![STAGE_STAFF_CLOSE.to_string(), STAGE_SPOT_OK.to_string()]));

    // 二、一人认可、一人退回同一次结论
    for &flag_id in &ids[1..=ROUNDS] {
        let seen = staff_close(&mut client, flag_id, "现场误报");
        let turn = AtomicUsize::new(0);
        let done = race(&test_db, 2, move |client| spot(client, &seen, turn.fetch_add(1, Ordering::SeqCst) == 0).is_ok());
        let (stages, now) = (trail(&mut client, flag_id), state(&mut client, flag_id));
        assert_eq!((done, stages.len()), (1, 2), "只成一个、留痕只多一条：{stages:?}");
        match stages[1].as_str() {
            STAGE_SPOT_OK => assert_eq!(now, (true, true), "认可先到：结论还在、已认可"),
            STAGE_SPOT_REOPEN => assert_eq!(now, (false, true), "退回先到：结论撤回、带着退回意见"),
            other => panic!("第二条留痕应是抽查，实际 {other}"),
        }
    }

    // 三、甲拿着结论甲来认可；同时乙退回结论甲、设备员随即重新复核成结论乙
    for &flag_id in &ids[ROUNDS + 1..=2 * ROUNDS] {
        let seen_first = staff_close(&mut client, flag_id, "结论甲");
        let turn = AtomicUsize::new(0);
        race(&test_db, 2, move |client| {
            if turn.fetch_add(1, Ordering::SeqCst) == 0 {
                return spot(client, &seen_first, true).is_ok();
            }
            let reopened = spot(client, &seen_first, false).is_ok();
            if reopened {
                staff_close(client, flag_id, "结论乙");
            }
            reopened
        });
        let (stages, now) = (trail(&mut client, flag_id), state(&mut client, flag_id));
        if stages.len() == 2 {
            // 甲的认可先到，落在他看到的结论甲上；乙的退回被拒，没有结论乙
            assert_eq!((stages[1].as_str(), now), (STAGE_SPOT_OK, (true, true)));
        } else {
            // 乙的退回先到：甲的认可被拒，结论乙没被任何人认可，仍待抽查
            assert_eq!(stages, [STAGE_STAFF_CLOSE, STAGE_SPOT_REOPEN, STAGE_STAFF_CLOSE]);
            assert_eq!(now, (true, false), "结论乙仍待抽查");
        }
    }
    // 第三种里最要紧的先后（结论乙已经闭环之后，拿着结论甲的认可才到）确定地走一遍，连同给页面的拒绝原因
    let flag_id = ids[2 * ROUNDS + 1];
    let seen_first = staff_close(&mut client, flag_id, "结论甲");
    spot(&mut client, &seen_first, false).expect("乙退回结论甲");
    let seen_second = staff_close(&mut client, flag_id, "结论乙");
    for accepted in [true, false] {
        let error = spot(&mut client, &seen_first, accepted).expect_err("拿着结论甲抽查");
        assert!(matches!(error.downcast_ref::<ReviewError>(), Some(ReviewError::Refused(text)) if text.contains("结论已经换了")), "{error:#}");
    }
    assert_eq!(state(&mut client, flag_id), (true, false), "结论乙没被动过，仍待抽查");
    spot(&mut client, &seen_second, true).expect("看过结论乙再认可");
    let error = spot(&mut client, &seen_second, false).expect_err("拿着「还没人抽查」时读到的状态来退回");
    assert!(matches!(error.downcast_ref::<ReviewError>(), Some(ReviewError::Refused(text)) if text.contains("刚被别人抽查认可")), "{error:#}");
    assert_eq!(trail(&mut client, flag_id), [STAGE_STAFF_CLOSE, STAGE_SPOT_REOPEN, STAGE_STAFF_CLOSE, STAGE_SPOT_OK]);
}

#[test]
fn 标红复核_批量与争议保留() {
    use crate::flag_review::pg as review;
    use crate::identity::ROLE_DIVISION_STAFF;
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let ids = seed_flags(&mut client, "JC-601", &["照片拍摄时间异常", "照片拍摄时间异常", "照片拍摄时间异常"]);
    let flags: Vec<_> = ids.iter().map(|id| review::load_flag(&mut client, *id).unwrap().unwrap()).collect();
    // 先单独复核掉一条，批量时这条逐条跳过
    write_tx(&mut client, "复核", |tx| review::review(tx, &flags[0], ROLE_DIVISION_STAFF, "设备员", "误报", 1).map_err(anyhow::Error::from)).unwrap();
    let outcome = write_tx(&mut client, "批量", |tx| review::review_batch(tx, &flags, ROLE_DIVISION_STAFF, "设备员", "误报", ).map_err(anyhow::Error::from)).unwrap();
    assert_eq!(outcome.counts, vec![(crate::flag_review::STAGE_STAFF_CLOSE, 2)]);
    assert_eq!(outcome.skipped.len(), 1);
    write_tx(&mut client, "争议", |tx| review::set_flag_dispute(tx, &flags[1], true, "部门", "待核实").map_err(anyhow::Error::from)).unwrap();
    let held: i64 = client.query_one("SELECT dispute_hold FROM flags WHERE id=$1", &[&ids[1]]).unwrap().get(0);
    assert_eq!(held, 1);
    let device: i64 = client.query_one("SELECT device_id FROM flags WHERE id=$1", &[&ids[1]]).unwrap().get(0);
    let event: i64 = client
        .query_one(
            "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, state, division) VALUES ($1,1,'主轴','2026-11-20T08:00:00+08:00','2026-11-20T08:00:00+08:00','open','精密加工事业部') RETURNING id",
            &[&device],
        )
        .unwrap()
        .get(0);
    write_tx(&mut client, "事件争议", |tx| review::set_event_dispute(tx, event, true, "部门", "保留")).unwrap();
    assert_eq!(review::disputed_event_ids(&mut client).unwrap(), vec![event]);
    assert!(write_tx(&mut client, "事件争议", |tx| review::set_event_dispute(tx, event + 99, true, "部门", "x")).is_err());
}

#[test]
fn 身份映射_保存_认证_停用_列表里角色名与事业部去空排序去重后的样子与期望相符() {
    use crate::identity::{self, AuthOutcome, ROLE_ADMIN, ROLE_DIVISION_STAFF};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let divisions = vec!["乙事业部".to_string(), " 甲事业部 ".to_string(), String::new()];
    write_tx(&mut client, "映射", |tx| identity::pg::save_mapping(tx, "wang", ROLE_DIVISION_STAFF, &divisions, true, "王工", "备注", "管理员")).unwrap();
    write_tx(&mut client, "映射", |tx| identity::pg::save_mapping(tx, "a-admin", ROLE_ADMIN, &[], true, "管", "", "管理员")).unwrap();
    // 事业部员没选事业部被拒
    let err = write_tx(&mut client, "映射", |tx| identity::pg::save_mapping(tx, "li", ROLE_DIVISION_STAFF, &[], true, "", "", "管理员")).unwrap_err();
    assert!(format!("{err:#}").contains("至少要选一个事业部"));

    // 列表（#74④ 起期望值写在用例里）：按用户名排；每行（用户名, 角色, 事业部, 是否启用, 备注, 谁配的）。
    // 事业部去掉首尾空白、丢掉空的、排好序；管理员不挂事业部
    let listed: Vec<_> = identity::pg::list_mappings(&mut client)
        .unwrap()
        .into_iter()
        .map(|(a, active, note, by, _)| (a.username, a.role, a.divisions, active, note, by))
        .collect();
    let row = |username: &str, role: &str, divisions: &[&str], note: &str| {
        (username.to_string(), role.to_string(), divisions.iter().map(|d| d.to_string()).collect::<Vec<_>>(), true, note.to_string(), "管理员".to_string())
    };
    assert_eq!(listed, vec![row("a-admin", "管理员", &[], ""), row("wang", "事业部设备员", &["乙事业部", "甲事业部"], "备注")]);

    match identity::pg::authenticate(&mut client, "密钥", Some("wang"), Some("密钥")).unwrap() {
        AuthOutcome::Allowed(account) => assert_eq!(account.display_name, "王工"),
        _ => panic!("应认出"),
    }
    assert!(matches!(identity::pg::authenticate(&mut client, "密钥", Some("wang"), Some("错")).unwrap(), AuthOutcome::Unauthenticated));
    assert!(matches!(identity::pg::authenticate(&mut client, "密钥", Some("nobody"), Some("密钥")).unwrap(), AuthOutcome::NoMapping(_)));

    write_tx(&mut client, "停用", |tx| identity::pg::disable_mapping(tx, "wang", "管理员")).unwrap();
    assert!(matches!(identity::pg::authenticate(&mut client, "密钥", Some("wang"), Some("密钥")).unwrap(), AuthOutcome::NoMapping(_)));
    let err = write_tx(&mut client, "停用", |tx| identity::pg::disable_mapping(tx, "nobody", "管理员")).unwrap_err();
    assert!(format!("{err:#}").contains("没有 nobody 的映射"));

    // 同一用户名四人同时保存：各成一次，事业部列表是某一人的整份，不会混
    let saved = race(&test_db, 4, |client| {
        let me = format!("{:?}", std::thread::current().id());
        write_tx(client, "映射", |tx| identity::pg::save_mapping(tx, "zhao", ROLE_DIVISION_STAFF, &[format!("事业部{me}"), "公共".into()], true, "", "", "管理员")).is_ok()
    });
    assert_eq!(saved, 4);
    let (account, _) = identity::pg::find_mapping(&mut client, "zhao").unwrap().unwrap();
    assert_eq!(account.divisions.len(), 2);
}

#[test]
fn api令牌_签发_验证_两人同时吊销只成一次_调用审计照写() {
    use crate::api_tokens::{self, CallRecord};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let sets = vec![api_tokens::SET_REPORTS.to_string(), "乱写的".into()];
    let (id, plain) = write_tx(&mut client, "签发", |tx| api_tokens::pg::issue_token(tx, " 对接甲系统 ", Some(vec!["乙".into(), "甲".into(), "乙".into()]), &sets, 30, "管理员")).unwrap();
    let err = write_tx(&mut client, "签发", |tx| api_tokens::pg::issue_token(tx, "x", Some(vec![]), &sets, 30, "管理员")).unwrap_err();
    assert!(format!("{err:#}").contains("明确勾选「全厂」"));
    let token = api_tokens::pg::verify_token(&mut client, &plain).unwrap().expect("有效");
    assert_eq!((token.id, token.name.as_str(), token.divisions.clone(), token.endpoint_sets.clone()), (id, "对接甲系统", Some(vec!["乙".into(), "甲".into()]), vec!["reports".to_string()]));
    assert_eq!(api_tokens::pg::verify_token(&mut client, "eia_错").unwrap().unwrap_err().0, "token_invalid");
    assert!(api_tokens::pg::find_usable_token(&mut client, id).unwrap().is_some());

    let revoked = race(&test_db, 4, move |client| write_tx(client, "吊销", |tx| api_tokens::pg::revoke_token(tx, id, "管理员", "泄露")).unwrap());
    assert_eq!(revoked, 1);
    let logged: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action='吊销 API 令牌'", &[]).unwrap().get(0);
    assert_eq!(logged, 1);
    assert_eq!(api_tokens::pg::verify_token(&mut client, &plain).unwrap().unwrap_err().0, "token_revoked");
    assert!(api_tokens::pg::find_usable_token(&mut client, id).unwrap().is_none());
    assert_eq!(api_tokens::pg::list_tokens(&mut client).unwrap().len(), 1);

    let call = CallRecord { token: Some(&token), remote_addr: "10.0.0.1", method: "GET", path: "/api/v1/x", query: "", status: 200, result_count: Some(3), duration_ms: 5, note: "" };
    write_tx(&mut client, "调用审计", |tx| api_tokens::pg::record_call(tx, &call).map_err(Into::into)).unwrap();
    let calls = api_tokens::pg::recent_calls(&mut client, 10).unwrap();
    assert_eq!((calls[0]["status"].as_i64(), calls[0]["token_name"].as_str()), (Some(200), Some("对接甲系统")));
}

#[test]
fn 留痕查询_关键字按字面匹配_百分号与下划线不当通配符_英文不分大小写_新的在前() {
    use crate::audit_trail;
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    for (action, detail) in [("导出", "100% 完成"), ("导出", "1000 完成"), ("签发 API 令牌", "a_b"), ("签发 api 令牌", "axb")] {
        write_tx(&mut client, "留痕", |tx| crate::store::pg::audit(tx, "甲", action, detail)).unwrap();
    }
    // （关键字, 应查到的（动作, 说明），后记的在前）。#74④ 起期望值写在用例里：
    // 「100%」不把 % 当通配符，查不到「1000 完成」；「a_b」不把 _ 当任意一个字，查不到「axb」；「API」大小写两种写法都查得到
    let cases: [(&str, &[(&str, &str)]); 4] = [
        ("100%", &[("导出", "100% 完成")]),
        ("a_b", &[("签发 API 令牌", "a_b")]),
        ("API", &[("签发 api 令牌", "axb"), ("签发 API 令牌", "a_b")]),
        ("导出", &[("导出", "1000 完成"), ("导出", "100% 完成")]),
    ];
    for (keyword, expected) in cases {
        let found: Vec<_> = audit_trail::pg::audit_rows(&mut client, Some(keyword), Some("甲"), 50, 0).unwrap().into_iter().map(|r| (r.action, r.detail)).collect();
        let expected: Vec<_> = expected.iter().map(|(action, detail)| (action.to_string(), detail.to_string())).collect();
        assert_eq!(found, expected, "关键字 {keyword}");
    }
    let id = write_tx(&mut client, "导出审计", |tx| audit_trail::pg::record_export(tx, "甲", audit_trail::EXPORT_MATRIX, &"范".repeat(900), 12, "台", Some("m.xlsx")).map_err(Into::into)).unwrap();
    let rows = audit_trail::pg::export_rows(&mut client, Some(audit_trail::EXPORT_MATRIX), None, 10, 0).unwrap();
    assert_eq!((rows[0].id, rows[0].row_count, rows[0].scope.chars().count()), (id, 12, 500));
    assert!(audit_trail::pg::export_rows(&mut client, Some(audit_trail::EXPORT_LABELS), Some("甲"), 10, 0).unwrap().is_empty());
}

/// 模板草稿用例的底：发布含两项的模板，建一台绑定它的设备，以现行版本起草并删掉第二项。返回（模板编号, 设备编号, 草稿编号, 被删项编号, 保留项编号）。
fn draft_dropping_second_item(client: &mut postgres::Client, template_name: &str, code: &str) -> (i64, i64, i64, i64, i64) {
    use crate::template_drafts::pg as drafts;
    let published = write_tx(client, "发布", |tx| templates_store::pg::publish_version(tx, template_name, vec![item("主轴异响"), item("导轨润滑")], "测试", "种子", false)).unwrap();
    let mut device = new_device(code);
    device.template_id = Some(published.template_id);
    let device_id = write_tx(client, "建档", |tx| devices::pg::create_device(tx, &device, "测试", day("2026-11-01"))).unwrap();
    let draft_id = write_tx(client, "起草", |tx| drafts::draft_from_current(tx, published.template_id, "管理员")).unwrap().unwrap();
    let mut draft = drafts::load_draft(client, draft_id).unwrap().unwrap();
    let removed = draft.items.pop().unwrap().item_id.unwrap();
    let kept = draft.items[0].item_id.unwrap();
    write_tx(client, "保存", |tx| drafts::save_draft_items(tx, draft_id, &draft.items, &draft.updated_at, "管理员")).unwrap();
    (published.template_id, device_id, draft_id, removed, kept)
}

fn open_event_on(client: &mut postgres::Client, device_id: i64, item_id: i64) -> i64 {
    client
        .query_one(
            "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, state, division, erp_order) \
             VALUES ($1,$2,'导轨润滑','2026-11-20T08:30:00.000000+08:00','2026-11-20T08:30:00.000000+08:00','open','精密加工事业部','ERP-9') RETURNING id",
            &[&device_id, &item_id],
        )
        .unwrap()
        .get(0)
}

#[test]
fn 模板草稿_同一草稿四人同时发布只成一版_两份草稿同时发布后到的被拒() {
    use crate::template_drafts::{PublishOutcome, pg as drafts};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let (template_id, _, draft_id, _, _) = draft_dropping_second_item(&mut client, "车床日点检", "TD-001");
    let published = race(&test_db, 4, move |client| {
        matches!(write_tx(client, "发布草稿", |tx| drafts::publish_draft(tx, draft_id, "管理员")).unwrap(), PublishOutcome::Published { .. })
    });
    assert_eq!(published, 1);
    assert_eq!(templates_store::pg::current_version(&mut client, template_id).unwrap(), Some(2));
    assert_eq!(templates_store::pg::current_items(&mut client, template_id).unwrap().unwrap().len(), 1);
    assert!(!write_tx(&mut client, "放弃", |tx| drafts::discard_draft(tx, draft_id, "管理员")).unwrap());

    // 同一模板两份草稿同时发布：一份成 v3，另一份按「核对期间已被发布」拒绝，不重号
    let first = write_tx(&mut client, "起草", |tx| drafts::draft_from_current(tx, template_id, "甲")).unwrap().unwrap();
    let second = write_tx(&mut client, "起草", |tx| drafts::draft_from_current(tx, template_id, "乙")).unwrap().unwrap();
    for (id, name) in [(first, "甲加的项"), (second, "乙加的项")] {
        let mut draft = drafts::load_draft(&mut client, id).unwrap().unwrap();
        draft.items.push(crate::template_drafts::DraftItem::from_def(&item(name)));
        write_tx(&mut client, "保存", |tx| drafts::save_draft_items(tx, id, &draft.items, &draft.updated_at, "管理员")).unwrap();
    }
    let ids = [first, second];
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let published = race(&test_db, 2, move |client| {
        let id = ids[next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)];
        match write_tx(client, "发布草稿", |tx| drafts::publish_draft(tx, id, "管理员")).unwrap() {
            PublishOutcome::Published { .. } => true,
            PublishOutcome::Rejected(text) => {
                assert!(text.contains("已被发布成 v3"), "{text}");
                false
            }
            PublishOutcome::Blocked(_) => panic!("不该被删项护栏挡"),
        }
    });
    assert_eq!(published, 1);
    assert_eq!(templates_store::pg::current_version(&mut client, template_id).unwrap(), Some(3));

    // 两份同名新模板草稿同时发布：只建成一个模板
    let ids: Vec<i64> = (0..2)
        .map(|_| write_tx(&mut client, "起草", |tx| drafts::create_draft(tx, "新模板", &[item("油位")], "管理员", crate::template_drafts::SOURCE_EXCEL, "a.xlsx", None)).unwrap().unwrap())
        .collect();
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let published = race(&test_db, 2, move |client| {
        let id = ids[next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)];
        matches!(write_tx(client, "发布草稿", |tx| drafts::publish_draft(tx, id, "管理员")).unwrap(), PublishOutcome::Published { .. })
    });
    assert_eq!(published, 1);
    let versions: i64 = client.query_one("SELECT count(*) FROM template_versions v JOIN templates t ON t.id=v.template_id WHERE t.name='新模板'", &[]).unwrap().get(0);
    assert_eq!(versions, 1);
    assert_eq!(drafts::open_drafts(&mut client).unwrap().len(), 2, "被拒的两份仍待核对");
}

#[test]
fn 模板草稿_删项护栏_挡住发布_迁移与行政关闭都只成一次() {
    use crate::template_drafts::{PublishOutcome, pg as drafts};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let (_, device_id, draft_id, removed, kept) = draft_dropping_second_item(&mut client, "铣床日点检", "TD-002");
    let first = open_event_on(&mut client, device_id, removed);
    match write_tx(&mut client, "发布草稿", |tx| drafts::publish_draft(tx, draft_id, "管理员")).unwrap() {
        PublishOutcome::Blocked(list) => assert_eq!(list.iter().map(|e| e.id).collect::<Vec<_>>(), vec![first]),
        other => panic!("应被挡：{other:?}"),
    }
    let draft = drafts::load_draft(&mut client, draft_id).unwrap().unwrap();
    assert_eq!(drafts::draft_blocking_events(&mut client, &draft).unwrap().len(), 1);
    assert!(drafts::load_draft(&mut client, draft_id).unwrap().unwrap().is_open(), "被挡时什么都没改");

    // 迁移：四人同时迁同一条，只成一次，接续事件带走 ERP 单号
    let migrated = race(&test_db, 4, move |client| {
        write_tx(client, "迁移", |tx| drafts::migrate_event(tx, draft_id, first, kept, "管理员", "合并到主轴项")).unwrap().is_ok()
    });
    assert_eq!(migrated, 1);
    let rows = client.query("SELECT state, erp_order FROM abnormal_events WHERE device_id=$1 ORDER BY id", &[&device_id]).unwrap();
    let states: Vec<(String, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(states, vec![("retracted".to_string(), "ERP-9".to_string()), ("open".to_string(), "ERP-9".to_string())]);
    let err = write_tx(&mut client, "迁移", |tx| drafts::migrate_event(tx, draft_id, first, kept, "管理员", "再迁")).unwrap().unwrap_err();
    assert!(err.0.contains("不存在或已关闭"));

    // 行政关闭：同一条四人同时关，只成一次、通知一条
    let second = open_event_on(&mut client, device_id, removed);
    let closed = race(&test_db, 4, move |client| {
        write_tx(client, "行政关闭", |tx| drafts::close_for_item_removal(tx, draft_id, second, "管理员", "随改版删除")).unwrap().is_ok()
    });
    assert_eq!(closed, 1);
    let notices: i64 = client.query_one("SELECT count(*) FROM notifications WHERE dedupe_key=$1", &[&format!("item-removal-close:{second}")]).unwrap().get(0);
    assert_eq!(notices, 1);
    assert!(matches!(write_tx(&mut client, "发布草稿", |tx| drafts::publish_draft(tx, draft_id, "管理员")).unwrap(), PublishOutcome::Published { .. }));
}

#[test]
fn 试运行清理_按依赖顺序删不关外键_指纹同事务清_禁删留痕表只对迁移账号在清理事务里放开() {
    use crate::trial_purge::{self, pg as purge};
    use ei_core::calendar::{factory_now, shift_of};
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let a = fx.backdate(&fx.device("101-01"), 3);
    let b = fx.backdate(&fx.device("101-02"), 3);
    let control = fx.backdate(&fx.device("201-01"), 3);
    let (biz_day, shift) = shift_of(&factory_now());
    let item_b = pg_first_item_name(&fx, &b);
    fx.import(&pg_submission(&fx, &a, "uuid-pgpurge-1", biz_day, shift, factory_now(), &[]));
    fx.import(&pg_submission(&fx, &b, "uuid-pgpurge-2", biz_day, shift, factory_now(), &[&item_b]));
    fx.import(&pg_submission(&fx, &control, "uuid-pgpurge-3", biz_day, shift, factory_now(), &[]));
    let mut migrator = fx.test_db.migrator_client();
    client.execute("UPDATE devices SET pilot_tag='首批试点' WHERE id = ANY($1)", &[&vec![a.id, b.id]]).unwrap();
    // 一张照片（登记 + 原图文件 + 指纹）
    let submission_id: i64 = client.query_one("SELECT id FROM submissions WHERE device_id=$1", &[&a.id]).unwrap().get(0);
    client
        .execute(
            "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) VALUES ('p1.jpg','plate',$1,$2,'2026-12',3,'t')",
            &[&a.id, &submission_id],
        )
        .unwrap();
    client
        .execute(
            "INSERT INTO fingerprints.photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, shift_key, received_at, sha256, recorded_at) \
             VALUES ('p1.jpg','plate',$1,'101-01',$2,'uuid-pgpurge-1','2026-12-01','day','t','x','t')",
            &[&a.id, &submission_id],
        )
        .unwrap();
    let original = crate::photos::original_path(&fx.config, "2026-12", "p1.jpg");
    std::fs::create_dir_all(original.parent().unwrap()).unwrap();
    std::fs::write(&original, b"jpg").unwrap();

    let (targets, scope_text) = purge::resolve_devices(&mut client, &[], Some("首批试点")).unwrap();
    assert_eq!((targets.len(), scope_text.as_str()), (2, "试点标签「首批试点」"));
    assert!(purge::resolve_devices(&mut client, &["000-00".into()], None).is_err_and(|e| e.to_string().contains("不在设备名单里")));
    let ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
    let counts = purge::count_targets(&mut client, &ids).unwrap();
    let count_of = |counts: &[(String, i64)], name: &str| counts.iter().find(|(t, _)| t == name).map(|(_, n)| *n);
    assert_eq!(
        (count_of(&counts, "submissions"), count_of(&counts, trial_purge::FINGERPRINT_KEY), count_of(&counts, "photo_files")),
        (Some(2), Some(1), Some(1))
    );
    assert!(count_of(&counts, "flags").unwrap() >= 1);
    // 清理清单与先后（#74④ 起写在用例里）：先清挂在记录上的明细、疑问、修订、标红、事件迁移、异常事件、免检、漏检结论、
    // 补填的工时（#68）、照片登记，再清记录本身，最后清指纹
    let keys: Vec<&str> = counts.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        keys,
        [
            "submission_items",
            "record_queries",
            "post_close_revisions",
            "flags",
            "item_event_migrations",
            "abnormal_events",
            "shift_exceptions",
            "missed_shift_verdicts",
            "shift_hour_entries",
            "photo_files",
            "submissions",
            trial_purge::FINGERPRINT_KEY,
        ]
    );

    // 禁删留痕表在范围内各有一条（疑问走正常写函数，其余直接插）
    write_tx(&mut client, "疑问", |tx| {
        let head = crate::corrections::pg::submission_head(tx, submission_id)?.expect("记录");
        crate::corrections::pg::raise_query(tx, &head, "数字可疑", "设备员")
    })
    .unwrap();
    client
        .execute(
            "INSERT INTO post_close_revisions(month_label, device_id, submission_id, revised_submission_id, reason, changes, requested_by, requested_at) \
             VALUES ('m',$1,$2,$2,'r','c','设备员','t')",
            &[&a.id, &submission_id],
        )
        .unwrap();
    client
        .execute(
            "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id, opened_at, division, migrated_by, migrated_at, reason) \
             VALUES ($1,1,'甲',2,'乙',1,'t','一部','管理员','t','删项')",
            &[&a.id],
        )
        .unwrap();
    let hour_entry = |c: &mut postgres::Client, uuid: &str, device_id: i64| {
        c.execute(
            "INSERT INTO shift_hour_entries(submission_uuid, device_id, biz_date, shift_key, run_hours, signer, received_at, imported_at, division) \
             VALUES ($1,$2,'2026-12-01','early',7,'甲','t','t','一部')",
            &[&uuid, &device_id],
        )
        .unwrap();
    };
    hour_entry(&mut client, "uuid-hours-a", a.id);
    let guarded_left = |c: &mut postgres::Client| -> Vec<i64> {
        purge::GUARDED_TABLES.iter().map(|t| c.query_one(&format!("SELECT count(*) FROM {t} WHERE device_id=$1"), &[&a.id]).unwrap().get(0)).collect()
    };
    assert_eq!(guarded_left(&mut client), vec![1, 1, 1, 1]);

    // 应用账号：拒绝、什么都没删；直接删留痕表也没有权限
    let refused = purge::purge(&fx.config, &mut client, &targets, &scope_text, "运维员", "");
    assert!(refused.is_err_and(|e| e.to_string().contains("须用迁移账号")));
    let left: i64 = client.query_one("SELECT count(*) FROM submissions WHERE device_id = ANY($1)", &[&ids]).unwrap().get(0);
    assert_eq!(left, 2);
    for table in purge::GUARDED_TABLES {
        let error = client.execute(&format!("DELETE FROM {table}"), &[]).expect_err(table);
        assert_eq!(error.code(), Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE), "{table}");
    }
    // 迁移账号不在清理事务里（没开开关）：照样被护栏拦；开了开关也不许改、不许清空
    for table in purge::GUARDED_TABLES {
        let error = migrator.execute(&format!("DELETE FROM {table}"), &[]).expect_err(table);
        assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"), "{table}：{error}");
        let mut tx = migrator.transaction().unwrap();
        tx.batch_execute("SET LOCAL ei.trial_purge = 'on'").unwrap();
        let error = tx.execute(&format!("UPDATE {table} SET device_id = device_id"), &[]).expect_err(table);
        assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"), "{table}：{error}");
        drop(tx);
        let mut tx = migrator.transaction().unwrap();
        tx.batch_execute("SET LOCAL ei.trial_purge = 'on'").unwrap();
        assert!(tx.batch_execute(&format!("TRUNCATE {table}")).is_err(), "{table} 不许清空");
    }
    assert_eq!(guarded_left(&mut client), vec![1, 1, 1, 1]);

    // 迁移账号先只清 b（范围外的 a 的留痕表记录不动）
    let only_b: Vec<_> = targets.iter().filter(|t| t.id == b.id).cloned().collect();
    let (counts, removed) = purge::purge(&fx.config, &mut migrator, &only_b, "设备编号：101-02", "运维员", "试点结束").unwrap();
    assert_eq!(removed, 0);
    assert!(counts.iter().any(|(t, n)| t == "submissions" && *n == 1));
    for table in ["submissions", "flags", "abnormal_events", "photo_files", "shift_exceptions", "missed_shift_verdicts"] {
        let n: i64 = client.query_one(&format!("SELECT count(*) FROM {table} WHERE device_id=$1"), &[&b.id]).unwrap().get(0);
        assert_eq!(n, 0, "{table} 已清");
    }
    assert_eq!(guarded_left(&mut client), vec![1, 1, 1, 1], "范围外的留痕表记录不动");

    // 再用命令行清 a：三张禁删留痕表一并清掉，条数写进清理记录
    let args = |extra: &[&str]| -> Vec<String> { ["--devices", "101-01", "--operator", "运维员"].iter().chain(extra).map(|s| s.to_string()).collect() };
    purge::cli_with(&fx.config, &mut migrator, &args(&["--dry-run"])).unwrap();
    assert!(purge::cli_with(&fx.config, &mut migrator, &args(&["--confirm", "随便"])).is_err());
    assert_eq!(guarded_left(&mut client), vec![1, 1, 1, 1], "dry-run 与确认词不符都不清");
    purge::cli_with(&fx.config, &mut migrator, &args(&["--confirm", trial_purge::CONFIRM_WORD])).unwrap();
    assert_eq!(guarded_left(&mut client), vec![0, 0, 0, 0]);
    let recorded: String = client.query_one("SELECT counts_json FROM trial_purges WHERE scope_text='设备编号：101-01'", &[]).unwrap().get(0);
    let recorded: serde_json::Value = serde_json::from_str(&recorded).unwrap();
    assert_eq!(
        (recorded["record_queries"].as_i64(), recorded["post_close_revisions"].as_i64(), recorded["item_event_migrations"].as_i64()),
        (Some(1), Some(1), Some(1))
    );
    // 事务结束开关失效：迁移账号随后直接删还是被拦
    client
        .execute(
            "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id, opened_at, division, migrated_by, migrated_at, reason) \
             VALUES ($1,1,'甲',2,'乙',1,'t','一部','管理员','t','删项')",
            &[&control.id],
        )
        .unwrap();
    let error = migrator.execute("DELETE FROM item_event_migrations", &[]).expect_err("开关已失效");
    assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"), "{error}");

    let orphans: i64 = client.query_one("SELECT count(*) FROM submission_items WHERE submission_id NOT IN (SELECT id FROM submissions)", &[]).unwrap().get(0);
    assert_eq!(orphans, 0);
    let kept: i64 = client.query_one("SELECT count(*) FROM submissions WHERE device_id = $1", &[&control.id]).unwrap().get(0);
    assert_eq!(kept, 1, "范围外设备不动");
    let logged: i64 = client.query_one("SELECT count(*) FROM trial_purges WHERE executed_by='运维员'", &[]).unwrap().get(0);
    assert_eq!(logged, 2);
    assert!(client.execute("DELETE FROM trial_purges", &[]).is_err(), "清理记录只追加");
    assert!(!original.exists(), "a 清掉后照片文件删除");
}

// ---------------------------------------------------------------------------------------------
// 设备治理批量动作（exemption_batches::pg）
// ---------------------------------------------------------------------------------------------

/// 把样例库里所有设备的建档时刻定到 2026 年初（之后哪天都算「早就在用」），返回某事业部的在用设备（按编号）。
fn devgov_devices(fx: &PgFixture, division: &str) -> Vec<devices::Device> {
    let start = ei_core::calendar::parse_moment("2026-01-01T00:00:00+08:00").unwrap();
    let mut client = fx.client();
    let mut list: Vec<devices::Device> = devices::pg::all_devices(&mut client)
        .unwrap()
        .iter()
        .map(|device| fx.set_created_at(device, &start))
        .filter(|d| d.division == division && d.retired_at.is_none())
        .collect();
    list.sort_by(|a, b| a.code.cmp(&b.code));
    list
}

/// 批次概览去掉随写入时刻变化的字段后比较。
fn overview_json(list: &[crate::exemption_batches::BatchOverview]) -> serde_json::Value {
    let mut value = serde_json::to_value(list).unwrap();
    for batch in value.as_array_mut().unwrap() {
        batch.as_object_mut().unwrap().remove("created_at");
        for t in batch["terminations"].as_array_mut().unwrap() {
            t.as_object_mut().unwrap().remove("terminated_at");
        }
    }
    value
}

/// 取出规则拒绝的那句话；系统错误让用例失败。
fn pg_refusal<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    let error = result.expect_err("应被拒绝");
    crate::exemption_batches::pg::refusal(&error).unwrap_or_else(|| panic!("应是规则拒绝：{error:#}")).to_string()
}

/// 业务规格 第 8 条（免检：批量免检、提前终止、后台申报、事后补报）、#20 二期（设备治理批量动作）；
/// #74④ 起每一步的结果、拒绝的原话、概览与导出名单都写在用例里。场景：精密加工事业部四台设备（101-01 ~ 101-04），此刻 2026-12-12 10:00。
#[test]
fn 免检批次_生成_终止_后台申报_事后补报_统计_批量设置与名单导出每一步的结果与拒绝原话逐项与期望相符() {
    use crate::exemption_batches::{self as batches, SCOPE_DIVISION, pg};
    use ei_core::calendar::{Shift, parse_moment};
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let jj = devgov_devices(&fx, "精密加工事业部");
    assert_eq!(jj.iter().map(|d| d.code.as_str()).collect::<Vec<_>>(), ["101-01", "101-02", "101-03", "101-04"]);
    let now = parse_moment("2026-12-12T10:00:00+08:00").unwrap();
    let (first, last) = ((day("2026-12-13"), Shift::Night), (day("2026-12-15"), Shift::Mid));
    let expect = Placeholders::new(now.date_naive());

    // 批量免检 12-13 晚班 ~ 12-15 中班：跨 9 个班次、4 台，共生成 36 条免检，没有跳过的
    let batch = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "事业部：精密加工事业部", first, last, "全厂性停工", "部门", &now).unwrap();
    expect.assert_json("批量免检的结果", &batch, r#"{"batch_id": 1, "device_count": 4, "shift_span": 9, "created": 36, "skipped": 0}"#);
    // 时段里含已结束的班次：拒绝
    let ended = (day("2026-12-12"), Shift::Night);
    assert_eq!(
        pg_refusal(pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", ended, last, "停工", "t", &now)),
        "所选时段含已结束的班次（如 2026-12-12 晚班）：已结束的班次请用「事后补报」，补报会单独标注、分开计数"
    );
    // 按设备终止：101-01 自 12-14 中班起还剩 4 班（12-14 中，12-15 晚、早、中）；
    // 整批终止：自 12-15 早班起其余三台各剩 2 班，共 6 条；再终止一次没有可终止的
    let device = &jj[0];
    let from = (day("2026-12-14"), Shift::Mid);
    assert_eq!(pg::terminate(&mut client, batch.batch_id, Some(device.id), from, "这台先复工", "部门", &now).unwrap(), 4);
    let from = (day("2026-12-15"), Shift::Early);
    assert_eq!(pg::terminate(&mut client, batch.batch_id, None, from, "产线提前复工", "部门", &now).unwrap(), 6);
    assert_eq!(pg_refusal(pg::terminate(&mut client, batch.batch_id, None, from, "再来", "部门", &now)), "自所选班次起没有可终止的免检（可能已终止过，或时段已过）");
    assert_eq!(pg_refusal(pg::terminate(&mut client, 9999, None, from, "x", "部门", &now)), "批次不存在");

    // 后台批量申报（两台）：第一次 2 天 × 2 班 × 2 台 = 8 条；第二次 12-17 中班、晚班，中班两条已申报过跳过，新申报晚班 2 条
    let two = &jj[..2];
    // （起, 止, 班次, （新申报条数, 跳过条数））
    let declarations = [("2026-12-16", "2026-12-17", vec![Shift::Early, Shift::Mid], (8, 0)), ("2026-12-17", "2026-12-17", vec![Shift::Mid, Shift::Night], (2, 2))];
    for (d1, d2, shifts, done) in declarations {
        assert_eq!(pg::declare_many(&mut client, two, day(d1), day(d2), &shifts, "停机维修", "t", &now).unwrap(), done, "{d1} ~ {d2}");
    }

    // 事后补报（101-01）：昨天晚班、中班补报成功，本点检月累计 2 班；阈值是 3，还不通知
    let done = pg::backfill_exceptions(&mut client, device, day("2026-12-11"), &[Shift::Night, Shift::Mid], "停机维修", "设备员", &now).unwrap();
    expect.assert_json("事后补报两班", &done, r#"{"labels": ["2026-12-11 晚班", "2026-12-11 中班"], "month_count": 2, "notified": false}"#);
    // 里头有一班已经补报过：整批不生效
    let mixed = [Shift::Night, Shift::Early];
    assert_eq!(
        pg_refusal(pg::backfill_exceptions(&mut client, device, day("2026-12-11"), &mixed, "停机维修", "t", &now)),
        "101-01 2026-12-11 晚班 当前是「免检（事后补报）」，不需要也不能事后补报"
    );
    // 累计到第 3 班时通知一次，第 4 班不再通知
    let third = pg::backfill_exceptions(&mut client, device, day("2026-12-10"), &[Shift::Early], "停机维修", "t", &now).unwrap();
    expect.assert_json("第 3 班：到阈值，通知", &third, r#"{"labels": ["2026-12-10 早班"], "month_count": 3, "notified": true}"#);
    let fourth = pg::backfill_exceptions(&mut client, device, day("2026-12-09"), &[Shift::Early], "停机维修", "t", &now).unwrap();
    expect.assert_json("第 4 班：通知过了", &fourth, r#"{"labels": ["2026-12-09 早班"], "month_count": 4, "notified": false}"#);
    let notices: i64 = client.query_one("SELECT count(*) FROM notifications WHERE dedupe_key=$1", &[&batches::backfill_notice_key(device.id, day("2026-12-11"))]).unwrap().get(0);
    assert_eq!(notices, 1, "同一台同一点检月只通知一次");
    let verdicts: Vec<(String, String)> = client
        .query("SELECT biz_date, state FROM missed_shift_verdicts WHERE device_id=$1 ORDER BY biz_date, shift_key", &[&device.id])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    let overturned = |on: &str| (on.to_string(), "overturned".to_string());
    assert_eq!(verdicts, [overturned("2026-12-09"), overturned("2026-12-10"), overturned("2026-12-11"), overturned("2026-12-11")], "原漏检结论留档、改记");
    assert_eq!(pg::backfill_count(&mut client, device.id, day("2026-12-11")).unwrap(), 4);
    // 事后补报统计：（有补报的设备与次数, 按事业部、班组汇总）
    let (by_device, by_team) = pg::backfill_statistics(&mut client, &jj, day("2026-12-11")).unwrap();
    assert_eq!(by_device.iter().map(|(d, n)| (d.code.as_str(), *n)).collect::<Vec<_>>(), [("101-01", 4)]);
    assert_eq!(by_team, [("精密加工事业部".to_string(), "甲班组".to_string(), 4)]);

    // 批次概览（去掉写入时刻）：36 条里终止了 4 + 6 = 10 条，还生效 26 条；两次终止各一条记录
    let ids: Vec<i64> = jj.iter().map(|d| d.id).collect();
    let expect_overview = jj.iter().fold(Placeholders::new(now.date_naive()), |expect, d| expect.with(&d.code, d.id.to_string()));
    expect_overview.assert_json(
        "批次概览",
        &overview_json(&pg::batch_overview(&mut client, &ids, 50, 0).unwrap()),
        r#"[{
            "id": 1, "scope_name": "事业部", "scope_text": "事业部：精密加工事业部", "reason": "全厂性停工", "created_by": "部门",
            "first_date": "2026-12-13", "first_label": "2026-12-13 晚班", "last_label": "2026-12-15 中班",
            "device_count": 4, "shift_count": 36, "skipped_count": 0, "active": 26, "revoked": 10,
            "devices": [
                {"id": {101-01}, "code": "101-01", "name": "数控车床 CK6140"},
                {"id": {101-02}, "code": "101-02", "name": "数控车床 CAK5085"},
                {"id": {101-03}, "code": "101-03", "name": "立式加工中心 VMC850"},
                {"id": {101-04}, "code": "101-04", "name": "数控磨床 MK1332"}
            ],
            "terminations": [
                {"device_code": "101-01", "from_label": "2026-12-14 中班", "note": "这台先复工", "revoked_count": 4, "terminated_by": "部门"},
                {"device_code": null, "from_label": "2026-12-15 早班", "note": "产线提前复工", "revoked_count": 6, "terminated_by": "部门"}
            ]
        }]"#,
    );
    assert!(pg::batch_overview(&mut client, &[], 50, 0).unwrap().is_empty());

    // 批量设应检班次：生效日早于今天被拒；自 12-13 起四台改两班
    let today = day("2026-12-12");
    assert_eq!(
        pg_refusal(pg::batch_set_shift_plan(&mut client, &jj, "范围", "early", day("2026-12-11"), today, "", "t")),
        "生效日不能早于今天（不追溯改写已生成的漏检统计）"
    );
    assert_eq!(pg::batch_set_shift_plan(&mut client, &jj, "范围", "early,mid", day("2026-12-13"), today, "两班倒", "t").unwrap(), 4);
    // 批量归属班组：混进别的事业部的设备（那边没有这个班组）被拒，点出是哪一台；本事业部四台都归过去
    let other: Vec<devices::Device> = devices::pg::all_devices(&mut client).unwrap().into_iter().filter(|d| d.division != "精密加工事业部" && d.retired_at.is_none()).take(1).collect();
    let mixed: Vec<devices::Device> = jj.iter().take(1).cloned().chain(other).collect();
    let team = "一班";
    client.execute("INSERT INTO teams(name, division, created_by, created_at) VALUES ('一班', '精密加工事业部', 't', 't')", &[]).unwrap();
    assert_eq!(pg_refusal(pg::batch_set_team(&mut client, &mixed, "勾选", team, "t")), "班组「一班」在这些设备所属事业部下不存在，请先建班组：201-01");
    assert_eq!(pg::batch_set_team(&mut client, &jj, "事业部", team, "t").unwrap(), 4);

    // 设备名单导出再读回来：班次、状态取那一天的现行值——12-12 还是各台原来的班次，12-20 已是 12-13 起生效的两班
    let listed: Vec<devices::Device> = devices::pg::all_devices(&mut client).unwrap().into_iter().filter(|d| d.division == "精密加工事业部").collect();
    // 读回来的一行：表里第几行|编号|名称|事业部|班组|类别|应检班次|状态|绑定的模板|档案补充项|表里的提示
    let read = |bytes: Vec<u8>| -> Vec<String> {
        crate::device_import::parse_rows(&bytes)
            .unwrap()
            .into_iter()
            .map(|(line, code, row)| {
                let row = row.unwrap_or_else(|error| panic!("第 {line} 行读不回来：{error:?}"));
                assert_eq!(row.code, code);
                let text = |value: Option<String>| value.unwrap_or_else(|| "（没填）".into());
                format!(
                    "{line}|{code}|{}|{}|{}|{}|{}|{}|{}|{:?}|{:?}",
                    text(row.name),
                    row.division,
                    text(row.team),
                    text(row.category),
                    text(row.shift_plan),
                    text(row.status),
                    row.template_name,
                    row.profile,
                    row.sheet_notes
                )
            })
            .collect()
    };
    /// 样例设备都没填档案补充项：导出来是「否」和空白
    const BLANK_PROFILE: &str = r#"ProfileEdit { special_care: Some(false), model: Some(""), maker: Some(""), made_on: Some(""), cnc: Some(false) }"#;
    // （编号, 名称, 类别, 12-12 的应检班次）
    let devices_listed = [
        ("101-01", "数控车床 CK6140", "数控车床", "night,early,mid"),
        ("101-02", "数控车床 CAK5085", "数控车床", "night,early,mid"),
        ("101-03", "立式加工中心 VMC850", "加工中心", "early,mid"),
        ("101-04", "数控磨床 MK1332", "数控磨床", "early"),
    ];
    for (on, changed_plan) in [(today, None), (day("2026-12-20"), Some("early,mid"))] {
        let expected: Vec<String> = devices_listed
            .iter()
            .zip(2..)
            .map(|((code, name, category, plan), line)| {
                format!("{line}|{code}|{name}|精密加工事业部|一班|{category}|{}|在用|数控机床日常点检表（样例模板）|{BLANK_PROFILE}|[]", changed_plan.unwrap_or(plan))
            })
            .collect();
        assert_eq!(read(pg::device_list_workbook(&mut client, &listed, on).unwrap()), expected, "{on} 的名单");
    }
}

#[test]
fn 免检批次_四人同时终止同一批只成一次_终止记录一条() {
    use crate::exemption_batches::{SCOPE_DIVISION, pg};
    use ei_core::calendar::{Shift, parse_moment};
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let jj = devgov_devices(&fx, "精密加工事业部");
    let now = parse_moment("2026-12-12T10:00:00+08:00").unwrap();
    let batch = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "事业部", (day("2026-12-13"), Shift::Night), (day("2026-12-14"), Shift::Mid), "停工", "部门", &now).unwrap();
    let ok = race(&fx.test_db, 4, move |client| {
        match pg::terminate(client, batch.batch_id, None, (day("2026-12-13"), Shift::Night), "复工", "部门", &now) {
            Ok(n) => {
                assert_eq!(n, batch.created);
                true
            }
            Err(error) => {
                assert!(pg::refusal(&error).is_some_and(|t| t.contains("没有可终止")), "{error:#}");
                false
            }
        }
    });
    assert_eq!(ok, 1);
    let (terminations, active): (i64, i64) = (
        client.query_one("SELECT count(*) FROM exemption_terminations WHERE batch_id=$1", &[&batch.batch_id]).unwrap().get(0),
        client.query_one("SELECT count(*) FROM shift_exceptions WHERE batch_id=$1 AND revoked_at IS NULL", &[&batch.batch_id]).unwrap().get(0),
    );
    assert_eq!((terminations, active), (1, 0));
    let audits: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action='批量免检提前终止'", &[]).unwrap().get(0);
    assert_eq!(audits, 1);
}

/// 本库累计的死锁次数（pg_stat_database）。
fn deadlocks(client: &mut postgres::Client) -> i64 {
    client.batch_execute("SELECT pg_stat_clear_snapshot()").unwrap();
    client.query_one("SELECT COALESCE(deadlocks, 0) FROM pg_stat_database WHERE datname = current_database()", &[]).unwrap().get(0)
}

#[test]
fn 免检批次_交叉范围同时生成与后台申报不重复_与模板发布同时进行不死锁() {
    use crate::exemption_batches::{SCOPE_DEVICES, pg};
    use crate::template_drafts::{PublishOutcome, pg as drafts};
    use ei_core::calendar::{Shift, parse_moment};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    // 8 台设备绑同一模板；准备两份模板草稿（与免检批次作用于同一批设备）
    let published = write_tx(&mut client, "发布", |tx| templates_store::pg::publish_version(tx, "交叉模板", vec![item("主轴异响")], "测试", "种子", false)).unwrap();
    let mut ids = Vec::new();
    for n in 0..8 {
        let mut device = new_device(&format!("JX-{n:03}"));
        device.template_id = Some(published.template_id);
        ids.push(write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &device, "测试", day("2026-11-01"))).unwrap());
    }
    let devices: Vec<devices::Device> = ids.iter().map(|id| devices::pg::get_device(&mut client, *id).unwrap().unwrap()).collect();
    let drafts_ids: Vec<i64> = (0..2)
        .map(|n| {
            let id = write_tx(&mut client, "起草", |tx| drafts::draft_from_current(tx, published.template_id, "管理员")).unwrap().unwrap();
            let mut draft = drafts::load_draft(&mut client, id).unwrap().unwrap();
            draft.items.push(crate::template_drafts::DraftItem::from_def(&item(&format!("新增项{n}"))));
            write_tx(&mut client, "保存", |tx| drafts::save_draft_items(tx, id, &draft.items, &draft.updated_at, "管理员")).unwrap();
            id
        })
        .collect();
    let before = deadlocks(&mut client);
    let now = parse_moment("2026-12-12T10:00:00+08:00").unwrap();
    let (first, last) = ((day("2026-12-13"), Shift::Night), (day("2026-12-14"), Shift::Mid));
    // 8 个线程同时：4 个批量免检（范围两两交叉、设备顺序有正有反），2 个后台批量申报，2 个模板发布
    let next = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let devices = Arc::new(devices);
    let ok = race(&test_db, 8, move |client| {
        let n = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match n {
            0..=3 => {
                let mut chosen: Vec<devices::Device> = devices.iter().skip(n).take(5).cloned().collect();
                if n % 2 == 1 {
                    chosen.reverse();
                }
                pg::create_batch(client, &chosen, SCOPE_DEVICES, "多选", first, last, "停工", "部门", &now).is_ok()
            }
            4 | 5 => {
                let mut chosen: Vec<devices::Device> = devices.iter().cloned().collect();
                if n == 5 {
                    chosen.reverse();
                }
                pg::declare_many(client, &chosen, day("2026-12-13"), day("2026-12-13"), &[Shift::Early, Shift::Mid], "停机维修", "t", &now).is_ok()
            }
            _ => {
                let id = drafts_ids[n - 6];
                write_tx(client, "发布草稿", |tx| drafts::publish_draft(tx, id, "管理员")).map(|o| !matches!(o, PublishOutcome::Blocked(_))).unwrap()
            }
        }
    });
    assert_eq!(ok, 8, "批量动作都成功（交叉部分记为跳过），模板发布一份成版一份按已被发布拒绝");
    // 同一台同一班有效例外只有一条
    let worst: i64 = client
        .query_one("SELECT COALESCE(max(c), 0) FROM (SELECT count(*) c FROM shift_exceptions WHERE revoked_at IS NULL GROUP BY device_id, biz_date, shift_key) t", &[])
        .unwrap()
        .get(0);
    assert_eq!(worst, 1);
    // 4 批范围之并是全部 8 台；每台的班次 = 批次时段 ∪ 后台申报的 12-13 早班、中班，每台每班一条
    let span = crate::exemption_batches::shifts_between(first, last).unwrap();
    let mut keys: std::collections::HashSet<(NaiveDate, Shift)> = span.iter().copied().collect();
    keys.extend([(day("2026-12-13"), Shift::Early), (day("2026-12-13"), Shift::Mid)]);
    let total: i64 = client.query_one("SELECT count(*) FROM shift_exceptions WHERE revoked_at IS NULL", &[]).unwrap().get(0);
    assert_eq!(total, 8 * keys.len() as i64);
    let (created, skipped): (i64, i64) = {
        let row = client.query_one("SELECT COALESCE(sum(shift_count),0)::bigint, COALESCE(sum(skipped_count),0)::bigint FROM exemption_batches", &[]).unwrap();
        (row.get(0), row.get(1))
    };
    assert_eq!(created + skipped, 4 * 5 * span.len() as i64, "每批 5 台 × 时段内班次，生成与跳过合计");
    assert_eq!(templates_store::pg::current_version(&mut client, published.template_id).unwrap(), Some(2));
    // 连接都已归还并断开，统计已落盘
    std::thread::sleep(std::time::Duration::from_millis(700));
    assert_eq!(deadlocks(&mut client), before, "没有死锁");
}

// ---------------------------------------------------------------------------------------------
// 采集端设置写函数、试点标签与调拨、纸电对账（collector_settings::pg、pilot::pg）
// ---------------------------------------------------------------------------------------------

#[test]
fn 采集端设置_保存恢复与开关的结果与留痕原话_两人同时改同一项只成一次_配置重发只排一条() {
    use crate::collector_settings::{self as settings, pg};
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let last_audit = |client: &mut postgres::Client| -> String { client.query_one("SELECT detail FROM audit_log ORDER BY id DESC LIMIT 1", &[]).unwrap().get(0) };
    // 保存、再保存、超长被拒、恢复默认（#21；#74④ 起结果与留痕原话写在用例里）：
    // 标签按中英文逗号、顿号拆开；留痕写「事业部：改前 → 改后」，第一次的改前是「未维护」；一个标签最多 8 个字，超了整次不存
    let saved = write_tx(&mut client, "标签", |tx| pg::save_division_tags(tx, "精密加工事业部", "漏油，异响、松动", "设备员")).unwrap();
    assert_eq!(saved.map_err(|refused| refused.0), Ok(vec!["漏油".to_string(), "异响".to_string(), "松动".to_string()]));
    assert_eq!(last_audit(&mut client), "精密加工事业部：（未维护：采集端初始默认） → 漏油、异响、松动");
    let saved = write_tx(&mut client, "标签", |tx| pg::save_division_tags(tx, "精密加工事业部", "漏油", "设备员")).unwrap();
    assert_eq!(saved.map_err(|refused| refused.0), Ok(vec!["漏油".to_string()]));
    assert_eq!(last_audit(&mut client), "精密加工事业部：漏油、异响、松动 → 漏油");
    let refused = write_tx(&mut client, "标签", |tx| pg::save_division_tags(tx, "精密加工事业部", "主轴运转时有明显异响", "设备员")).unwrap();
    assert_eq!(refused.map_err(|refused| refused.0), Err("标签「主轴运转时有明显异响」超过 8 个字。标签是按钮上的短词，较长的情况请操作者在说明里写".to_string()));
    assert_eq!(last_audit(&mut client), "精密加工事业部：漏油、异响、松动 → 漏油", "被拒的那次不留痕");
    assert_eq!(pg::division_tags(&mut client, "精密加工事业部").unwrap(), Some(vec!["漏油".to_string()]));
    assert!(write_tx(&mut client, "恢复", |tx| pg::reset_division_tags(tx, "精密加工事业部", "设备员")).unwrap());
    assert_eq!(last_audit(&mut client), "精密加工事业部：漏油 → 恢复为采集端初始默认");
    assert!(!write_tx(&mut client, "恢复", |tx| pg::reset_division_tags(tx, "精密加工事业部", "设备员")).unwrap());
    // 开关（#35 按事业部）：没写原因、没选事业部被拒
    let refused = write_tx(&mut client, "开关", |tx| pg::set_abnormal_report(tx, "精密加工事业部", true, " ", "部门")).unwrap();
    assert!(refused.is_err_and(|r| r.0.contains("原因")));
    let refused = write_tx(&mut client, "开关", |tx| pg::set_abnormal_report(tx, " ", true, "试点", "部门")).unwrap();
    assert!(refused.is_err_and(|r| r.0.contains("事业部")));
    let open_tasks = |client: &mut postgres::Client| -> i64 {
        client
            .query_one("SELECT count(*) FROM task_queue WHERE kind=$1 AND state IN ('pending','running','failed')", &[&crate::config_publish::TASK_PUBLISH_CONFIG])
            .unwrap()
            .get(0)
    };
    assert_eq!(open_tasks(&mut client), 1, "前面几次改动只排了一条未了结的配置重发");

    // 四人同时打开同一事业部的开关：只改一次、只留一条痕；留痕写明哪个事业部、改前 → 改后与原因
    let changed = race(&test_db, 4, |client| write_tx(client, "开关", |tx| pg::set_abnormal_report(tx, "精密加工事业部", true, "试点车间升级", "部门")).unwrap().unwrap());
    assert_eq!(changed, 1);
    assert_eq!(last_audit(&mut client), "精密加工事业部：异常补充上报：关 → 开；原因：试点车间升级");
    assert!(pg::abnormal_report_enabled(&mut client, "精密加工事业部").unwrap());
    assert!(!pg::abnormal_report_enabled(&mut client, "重型装配事业部").unwrap(), "别的事业部不受影响");
    // 两个事业部同时改：各拿各的锁，互不排队，各留一条痕
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let changed = race(&test_db, 2, move |client| {
        let division = ["重型装配事业部", "精密加工事业部"][n.fetch_add(1, std::sync::atomic::Ordering::SeqCst)];
        write_tx(client, "开关", |tx| pg::set_abnormal_report(tx, division, division == "重型装配事业部", "各管各的", "部门")).unwrap().unwrap()
    });
    assert_eq!(changed, 2);
    assert!(pg::abnormal_report_enabled(&mut client, "重型装配事业部").unwrap() && !pg::abnormal_report_enabled(&mut client, "精密加工事业部").unwrap());
    let switch_audits: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action=$1", &[&settings::AUDIT_SWITCH]).unwrap().get(0);
    assert_eq!(switch_audits, 3);
    // 四人同时保存同一事业部：每人的留痕「改前」都是真实的（排队，后到的看见先到的）
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let saved = race(&test_db, 4, move |client| {
        let tag = format!("标签{}", n.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        write_tx(client, "标签", |tx| pg::save_division_tags(tx, "重型装配事业部", &tag, "设备员")).unwrap().is_ok()
    });
    assert_eq!(saved, 4);
    let details: Vec<String> = client
        .query("SELECT detail FROM audit_log WHERE action=$1 AND detail LIKE '重型装配事业部%' ORDER BY id", &[&settings::AUDIT_FAULT_TAGS])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(details.iter().filter(|d| d.contains("未维护")).count(), 1, "只有第一个人的改前是「未维护」：{details:?}");
    for pair in details.windows(2) {
        let after_previous = pair[0].rsplit(" → ").next().unwrap();
        assert!(pair[1].contains(&format!("：{after_previous} → ")), "后一条的改前 = 前一条的改后：{pair:?}");
    }
    assert_eq!(open_tasks(&mut client), 1);
}

#[test]
fn 试点_纸电对账逐班的归类与汇总_标签_调拨_历史授权_两人同时做同一件只成一次() {
    use crate::pilot::{self, PaperRow, pg};
    use ei_core::calendar::{Shift, shift_times};
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let jj = devgov_devices(&fx, "精密加工事业部");
    let (a, b) = (jj[0].clone(), jj[1].clone());
    assert_eq!((a.code.as_str(), b.code.as_str()), ("101-01", "101-02"));

    // 纸电对账（#20 三期）。系统里 12-10 这天：101-01 晚班、中班各有一条按时记录（都正常），101-02 晚班有一条（「主轴运转声音」异常）
    let on = day("2026-12-10");
    let in_shift = |shift: Shift| shift_times(on, shift).starts_at + chrono::Duration::hours(1);
    let item = pg_first_item_name(&fx, &a);
    fx.import(&pg_submission(&fx, &a, "uuid-pgpilot-1", on, Shift::Night, in_shift(Shift::Night), &[]));
    fx.import(&pg_submission(&fx, &a, "uuid-pgpilot-2", on, Shift::Mid, in_shift(Shift::Mid), &[]));
    fx.import(&pg_submission(&fx, &b, "uuid-pgpilot-3", on, Shift::Night, in_shift(Shift::Night), &[&item]));
    let text = on.to_string();
    let row = |filled: bool, abnormal: &[&str]| PaperRow { filled, abnormal: abnormal.iter().map(|s| s.to_string()).collect() };
    let paper: pilot::PaperSheet = [
        ((a.code.clone(), text.clone(), "night".to_string()), row(true, &[])),
        ((a.code.clone(), text.clone(), "early".to_string()), row(true, &[])),
        ((b.code.clone(), text.clone(), "night".to_string()), row(true, &["别的异常项"])),
        ((b.code.clone(), text.clone(), "mid".to_string()), row(false, &[])),
    ]
    .into_iter()
    .collect();
    let now = ei_core::calendar::parse_moment("2026-12-12T10:00:00+08:00").unwrap();
    let devices = vec![a.clone(), b.clone()];
    let actual = pg::reconcile(&mut client, devices.clone(), on, on, &paper, &now).unwrap();
    // #74④ 起逐班的归类写在用例里。纸表：101-01 晚班、早班填了，101-02 晚班填了（写的是别的异常项）、中班写明没填。
    // 五类：两边都有且一致 /纸上有系统里没有 / 系统里有纸上没有 / 两边都有但异常项对不上 / 两边都没有
    let expect = Placeholders::new(on).with("101-01", a.id.to_string()).with("101-02", b.id.to_string());
    expect.assert_json("对账汇总：各类几班", &actual.0, r#"{"一致·已填": 1, "纸有电无": 1, "电有纸无": 1, "异常项不一致": 1, "双方都未填": 2}"#);
    expect.assert_json(
        "对账逐班：每台按 晚、早、中",
        &actual.1,
        r#"[
            {"device_id": {101-01}, "code": "101-01", "name": "数控车床 CK6140", "biz_date": "{D}", "shift_key": "night", "category": "一致·已填",
             "system_state": "已检·按时", "paper_filled": true, "paper_abnormal": [], "system_abnormal": []},
            {"device_id": {101-01}, "code": "101-01", "name": "数控车床 CK6140", "biz_date": "{D}", "shift_key": "early", "category": "纸有电无",
             "system_state": "漏检", "paper_filled": true, "paper_abnormal": [], "system_abnormal": []},
            {"device_id": {101-01}, "code": "101-01", "name": "数控车床 CK6140", "biz_date": "{D}", "shift_key": "mid", "category": "电有纸无",
             "system_state": "已检·按时", "paper_filled": false, "paper_abnormal": [], "system_abnormal": []},
            {"device_id": {101-02}, "code": "101-02", "name": "数控车床 CAK5085", "biz_date": "{D}", "shift_key": "night", "category": "异常项不一致",
             "system_state": "已检·按时", "paper_filled": true, "paper_abnormal": ["别的异常项"], "system_abnormal": ["主轴运转声音"]},
            {"device_id": {101-02}, "code": "101-02", "name": "数控车床 CAK5085", "biz_date": "{D}", "shift_key": "early", "category": "双方都未填",
             "system_state": "漏检", "paper_filled": false, "paper_abnormal": [], "system_abnormal": []},
            {"device_id": {101-02}, "code": "101-02", "name": "数控车床 CAK5085", "biz_date": "{D}", "shift_key": "mid", "category": "双方都未填",
             "system_state": "漏检", "paper_filled": false, "paper_abnormal": [], "system_abnormal": []}
        ]"#,
    );
    assert!(pg::reconcile(&mut client, Vec::new(), on - chrono::Duration::days(31), on, &paper, &now).is_err_and(|e| e.to_string().contains("一次最多对账 31 天")));
    let run = write_tx(&mut client, "对账", |tx| pg::save_run(tx, "试点标签", on, on, "纸表.xlsx", &actual.0, &actual.1, "设备员")).unwrap();
    let (loaded, summary, rows) = pg::load_run(&mut client, run).unwrap().unwrap();
    assert_eq!((loaded.filename.as_str(), &summary, &rows), ("纸表.xlsx", &actual.0, &actual.1));
    assert!(pg::load_run(&mut client, run + 100).unwrap().is_none());

    // 试点标签：设、查、按字节序列出（英文字母开头的排在汉字前面）
    for (device, tag) in [(&a, "首批试点"), (&b, "B 批")] {
        write_tx(&mut client, "标签", |tx| pg::set_pilot_tag(tx, device, tag, "测试")).unwrap();
    }
    assert_eq!(pg::pilot_tags(&mut client).unwrap(), ["B 批", "首批试点"]);
    assert_eq!(pg::devices_with_tag(&mut client, "首批试点").unwrap(), vec![a.id]);
    assert_eq!(pg::pilot_tag_of(&mut client, b.id).unwrap().as_deref(), Some("B 批"));
    assert_eq!(write_tx(&mut client, "标签", |tx| pg::set_pilot_tag(tx, &b, "  ", "测试")).unwrap(), None);

    // 四人同时把同一台调去同一处：只成一次，调拨记录一条
    let device = a.clone();
    let ok = race(&fx.test_db, 4, move |client| write_tx(client, "调拨", |tx| pg::transfer_device(tx, &device, "重型装配事业部", "新班组", "产线调整", "部门")).is_ok());
    assert_eq!(ok, 1);
    let transfers: i64 = client.query_one("SELECT count(*) FROM device_transfers WHERE device_id=$1", &[&a.id]).unwrap().get(0);
    assert_eq!(transfers, 1);
    let moved = devices::pg::get_device(&mut client, a.id).unwrap().unwrap();
    assert_eq!((moved.division.as_str(), moved.team.as_str()), ("重型装配事业部", "新班组"));
    let teams: i64 = client.query_one("SELECT count(*) FROM teams WHERE division='重型装配事业部' AND name='新班组'", &[]).unwrap().get(0);
    assert_eq!(teams, 1);
    // 拿着调拨前的旧档案再调：锁下按现行归属检查
    let again = write_tx(&mut client, "调拨", |tx| pg::transfer_device(tx, &a, "重型装配事业部", "新班组", "再调", "部门"));
    assert!(again.is_err_and(|e| e.to_string().contains("与现在相同")));

    // 四人同时授权同一事业部看调拨前历史：只成一条；四人同时撤销：只成一次
    let device = moved.clone();
    let granted = race(&fx.test_db, 4, move |client| write_tx(client, "授权", |tx| pg::grant_history(tx, &device, "重型装配事业部", "管理员")).is_ok());
    assert_eq!(granted, 1);
    let grant_id: i64 = client.query_one("SELECT id FROM device_history_grants WHERE device_id=$1", &[&a.id]).unwrap().get(0);
    let device = moved.clone();
    let revoked = race(&fx.test_db, 4, move |client| write_tx(client, "撤销", |tx| pg::revoke_history_grant(tx, &device, grant_id, "管理员")).is_ok());
    assert_eq!(revoked, 1);
    let audits: i64 = client.query_one("SELECT count(*) FROM audit_log WHERE action IN ('设备调拨','授权调拨前历史可见','撤销调拨前历史可见权')", &[]).unwrap().get(0);
    assert_eq!(audits, 3);
}

// ---------------------------------------------------------------------------------------------
// 后台更正生成新版本（corrections::pg::apply_correction）
// ---------------------------------------------------------------------------------------------

/// 与更正有关的账面（不含写入时刻），四段依次是：
///   记录的版本链（记录编号|版本号|状态|来源|时效|签名|修改原因）、更正留痕（新记录|原记录|种类|更正人|原因|改了什么）、
///   标红（记录|种类|复核时刻，没复核是 -）、异常事件（设备|项|状态）。
fn correction_books(client: &mut postgres::Client) -> Vec<String> {
    [CORRECTION_BOOKS_SQL.0, CORRECTION_BOOKS_SQL.1, CORRECTION_BOOKS_SQL.2, CORRECTION_BOOKS_SQL.3]
        .iter()
        .flat_map(|sql| client.query(*sql, &[]).unwrap().iter().map(|r| r.get::<_, String>(0)).collect::<Vec<_>>())
        .collect()
}

const CORRECTION_BOOKS_SQL: (&str, &str, &str, &str) = (
    "SELECT id || '|' || version || '|' || record_state || '|' || source || '|' || timing || '|' || signer || '|' || edit_reason FROM submissions ORDER BY id",
    "SELECT submission_id || '|' || previous_submission_id || '|' || kind || '|' || corrector || '|' || reason || '|' || changes FROM record_corrections ORDER BY id",
    "SELECT submission_id || '|' || kind || '|' || COALESCE(reviewed_at, '-') FROM flags ORDER BY id",
    "SELECT device_id || '|' || item_name || '|' || state FROM abnormal_events ORDER BY id",
);

/// #11 第 1 条（后台更正：本班与迟交护栏内不许、原因必填、生成新版本并留痕）、#10 第 2 条（事件链按新版本重算）；
/// #74④ 起拒绝的原话与更正前后的账面逐行写在用例里。场景：101-01 在 2026-12-01 早班报「主轴运转声音」异常（库里第 1 条记录）。
#[test]
fn 后台更正_拒绝的原话_版本链_留痕_标红与事件逐行与期望相符_四人同时以同一版为底只成一份() {
    use crate::corrections::{CorrectionRefused, pg};
    use crate::tests_t74::audit::{after_guard, business_day, change, import_early};
    use ei_core::item_rules::Status;
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let jj = devgov_devices(&fx, "精密加工事业部");
    let device = jj[0].clone();
    let item = pg_first_item_name(&fx, &device);
    let day = business_day();
    let original = import_early(&fx, &device, "uuid-pgcorrect-1", day, &[&item]);
    // 账面里直接写记录编号与设备编号：新建的库里这是第 1 条记录、第 1 台设备
    assert_eq!((original, device.id), (1, 1));
    // 起点：一条当前版；没拍铭牌照所以有一条「照片无法识别」的标红；异常事件开着
    assert_eq!(correction_books(&mut client), ["1|1|current|采集端|ontime|测试签名|", "1|照片无法识别|-", "1|主轴运转声音|open"]);
    let now = after_guard(day);
    let to_normal = change(&fx, original, &item, Status::Normal, "");
    let pg_refusal = |result: anyhow::Result<i64>| result.expect_err("应被拒绝").downcast::<CorrectionRefused>().expect("业务拒绝").0;

    // 拒绝：还在本班（含班后迟交护栏）内、没写原因、没有改动
    let in_shift = ei_core::calendar::shift_times(day, ei_core::calendar::Shift::Early).ends_at;
    let refusals = [
        (&to_normal, "核实", &in_shift, "本班（含班后 2 小时迟交护栏）内由操作者扫码自改，12-01 18:30 之后才能后台更正"),
        (&to_normal, "  ", &now, "请填写更正原因（原值/新值/更正人/原因全部留痕）"),
        (&std::collections::BTreeMap::new(), "没改", &now, "没有任何改动，未生成更正版本"),
    ];
    for (values, reason, at, refused) in refusals {
        assert_eq!(pg_refusal(write_tx(&mut client, "更正", |tx| pg::correct_record(tx, original, values, reason, "设备员", at))), refused);
    }

    // 异常 → 正常，再正常 → 异常
    let first = write_tx(&mut client, "更正", |tx| pg::correct_record(tx, original, &to_normal, "经班组长核实为误填", "设备员甲", &now)).unwrap();
    assert_eq!(first, 2, "更正生成第 2 条记录");
    let to_abnormal = change(&fx, first, &item, Status::Abnormal, "");
    write_tx(&mut client, "更正", |tx| pg::correct_record(tx, first, &to_abnormal, "复查确有异常", "设备员乙", &now)).unwrap();
    assert_eq!(
        correction_books(&mut client),
        [
            // 版本链：前两版被取代，第 3 版是当前版；更正出的版本来源与时效都标明是后台更正，修改原因带更正人
            "1|1|superseded|采集端|ontime|测试签名|",
            "2|2|superseded|后台更正|correction|测试签名|后台更正（设备员甲）：经班组长核实为误填",
            "3|3|current|后台更正|correction|测试签名|后台更正（设备员乙）：复查确有异常",
            // 更正留痕：每次一条，写明以哪条为底、谁、为什么、改了什么
            "2|1|后台更正|设备员甲|经班组长核实为误填|主轴运转声音：异常 → 正常",
            "3|2|后台更正|设备员乙|复查确有异常|主轴运转声音：正常 → 异常",
            // 标红：原有的一条还在；异常改回正常另标一条等复核
            "1|照片无法识别|-",
            "2|异常改回正常|-",
            // 事件链重算：改成正常时原事件撤销，再改回异常时重新开一条
            "1|主轴运转声音|retracted",
            "1|主轴运转声音|open",
        ]
    );
    let flipped: i64 = client.query_one("SELECT count(*) FROM flags WHERE kind='异常改回正常'", &[]).unwrap().get(0);
    assert_eq!(flipped, 1, "异常改回正常重置复核");

    // 四人同时以当前版为底更正：只成一份，其余明确拒绝；版本号不重、当前版只一条
    let base: i64 = client.query_one("SELECT id FROM submissions WHERE record_state='current' AND device_id=$1", &[&device.id]).unwrap().get(0);
    let to_normal_again = change(&fx, base, &item, Status::Normal, "");
    let done = race(&fx.test_db, 4, move |client| {
        match write_tx(client, "更正", |tx| pg::correct_record(tx, base, &to_normal_again, "并发核实", "设备员丙", &now)) {
            Ok(_) => true,
            Err(error) => {
                let refused = error.downcast::<CorrectionRefused>().expect("后到的是业务拒绝而非死锁或系统错误").0;
                assert!(refused.contains("当前版为底"), "{refused}");
                false
            }
        }
    });
    assert_eq!(done, 1);
    let (current, versions, distinct, corrections): (i64, i64, i64, i64) = {
        let row = client
            .query_one(
                "SELECT count(*) FILTER (WHERE record_state='current'), count(*), count(DISTINCT version), (SELECT count(*) FROM record_corrections) FROM submissions WHERE device_id=$1",
                &[&device.id],
            )
            .unwrap();
        (row.get(0), row.get(1), row.get(2), row.get(3))
    };
    assert_eq!((current, versions, distinct, corrections), (1, 4, 4, 3));
}
