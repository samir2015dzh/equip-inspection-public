//! 工单 #27、#29、#30 验收测试（PostgreSQL 主系统）。
//! 需要 PostgreSQL（EI_TEST_PG_URL），CI 里 EI_REQUIRE_PG=1 强制运行。

use crate::corrections::ItemInput;
use crate::devices::Device;
use crate::ferry_import::pg::import_record;
use crate::ferry_import::pg::tests::{at, devices_for, item_names};
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::store::{FLAG_BEFORE_EARLY_GUARD, FLAG_LATE_AFTER_CORRECTION, FLAG_UNREADABLE_PHOTO, NOTICE_LATE_AFTER_CORRECTION};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use chrono::NaiveDate;
use ei_core::calendar::{Shift, classify_timing, moment_text, shift_times};
use ei_core::contract::{ExceptionRecord, PhotoBlob, Record};
use ei_core::photo::sample_jpeg;
use std::collections::BTreeMap;

/// 一台在 day 之前 30 天就已建档的设备。班次日期写死的用例要用它：`devices_for` 按「此刻往前 80 天」建档，
/// 日子一久建档时间就晚于写死的班次，漏检、待摆渡都不再算它的（2027 年 3 月起必挂）。
fn device_in_use_before(fx: &PgFixture, day: NaiveDate) -> Device {
    let device = devices_for(fx, 1).remove(0);
    let created = shift_times(day - chrono::Duration::days(30), Shift::Early).starts_at;
    crate::pg::write_tx(&mut fx.client(), "改建档时间", |tx| crate::devices::pg::backdate_created_at(tx, device.id, &created)).expect("改建档时间");
    fx.device(&device.code)
}

#[test]
fn t27_1_采集端免检申报晚于漏检冻结到达_自动改判为免检已申报() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = device_in_use_before(&fx, NaiveDate::from_ymd_opt(2026, 12, 21).unwrap());
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    // 超过早班迟交护栏（18:30）后冻结漏检
    let freeze_now = shift_times(day, Shift::Early).late_guard_ends_at + chrono::Duration::minutes(30);
    let frozen = crate::ledger::pg::freeze_missed_shifts_since(&mut client, &freeze_now, Some(day)).expect("冻结漏检");
    assert!(frozen >= 1, "应冻结该班漏检");
    let state_before: String = client
        .query_one(
            "SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key='early'",
            &[&device.id, &day.to_string()],
        )
        .expect("查漏检结论")
        .get(0);
    assert_eq!(state_before, "missing");

    // 采集端免检申报晚到：应自动把已冻结的漏检结论改判为「免检（已申报）」并留痕
    let exc = Record::Exception {
        submission_uuid: "27010000000000000000000000000001".into(),
        data: ExceptionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: "early".into(),
            reason: "本班未开机".into(),
            declarer: "张三".into(),
            declared_at: moment_text(&at(day, Shift::Early, 30)),
        },
    };
    import_record(&config, &mut client, &exc, true).expect("导入免检申报");
    let row = client
        .query_one(
            "SELECT state, overturned_to FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key='early'",
            &[&device.id, &day.to_string()],
        )
        .expect("查改判结果");
    assert_eq!(row.get::<_, String>(0), "overturned", "采集端晚到免检申报必须改判已冻结漏检");
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("免检（已申报）"));
}

#[test]
fn t27_2_乱序晚到把事件起点前移_原地承接并保留erp单号与争议保留() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = devices_for(&fx, 1).remove(0);
    let config = fx.config.clone();
    let item = item_names(&fx, &device)[0].clone();
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();

    // 1) 中班（较晚班次）先到并报异常 → 开出异常事件
    let mid = pg_submission(&fx, &device, "27020000000000000000000000000002", day, Shift::Mid, at(day, Shift::Mid, 20), &[item.as_str()]);
    import_record(&config, &mut client, &mid, true).expect("导中班");
    let event_id: i64 = client
        .query_one("SELECT id FROM abnormal_events WHERE device_id=$1 AND state='open'", &[&device.id])
        .expect("应开出事件")
        .get(0);
    // 设备员补录 ERP 单号并设「争议保留」
    write_tx(&mut client, "补录ERP与争议保留", |tx| {
        crate::events::pg::set_erp_order(tx, event_id, "ERP-2026-0099", "设备员甲")?;
        tx.execute(
            "UPDATE abnormal_events SET dispute_hold=1, dispute_note='现场核实中', dispute_set_by='设备员甲', dispute_set_at='2026-12-21T18:00:00+08:00' WHERE id=$1",
            &[&event_id],
        )?;
        Ok(())
    })
    .expect("写人工字段");

    // 2) 早班（更早班次）乱序晚到且同项也异常 → 事件起点前移到早班
    let early = pg_submission(&fx, &device, "27020000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 20), &[item.as_str()]);
    import_record(&config, &mut client, &early, true).expect("导早班");

    // 断言：仍是同一条事件 id，没有被撤销重建，ERP 单号与争议保留原样保留，且起点已前移至早班
    let retracted: i64 = client
        .query_one("SELECT COUNT(*) FROM abnormal_events WHERE device_id=$1 AND state='retracted'", &[&device.id])
        .unwrap()
        .get(0);
    assert_eq!(retracted, 0, "起点前移不应撤销旧事件");
    let row = client
        .query_one(
            "SELECT id, opened_at, erp_order, dispute_hold, dispute_note FROM abnormal_events WHERE device_id=$1 AND state='open'",
            &[&device.id],
        )
        .expect("查进行中事件");
    assert_eq!(row.get::<_, i64>(0), event_id, "必须原地承接原事件行");
    assert!(row.get::<_, String>(1).contains("08:50"), "起点应前移到早班 08:50，实际：{}", row.get::<_, String>(1));
    assert_eq!(row.get::<_, String>(2), "ERP-2026-0099", "ERP 单号不能丢失");
    assert_eq!(row.get::<_, i64>(3), 1, "争议保留标记不能丢失");
    assert_eq!(row.get::<_, Option<String>>(4).as_deref(), Some("现场核实中"));
}

#[test]
fn t27_3_后台更正不被晚到采集端高版本静默取代_且产生标红与通知() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = devices_for(&fx, 1).remove(0);
    let config = fx.config.clone();
    let item = item_names(&fx, &device)[0].clone();
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();

    // 1) 采集端第 1 版先到（全部正常）
    let v1 = pg_submission(&fx, &device, "27030000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 15), &[]);
    import_record(&config, &mut client, &v1, true).expect("导 v1");
    let v1_id: i64 = client
        .query_one("SELECT id FROM submissions WHERE submission_uuid='27030000000000000000000000000001'", &[])
        .unwrap()
        .get(0);
    let item_row_id: i64 = client
        .query_one("SELECT id FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&v1_id, &item])
        .unwrap()
        .get(0);

    // 2) 设备员跨班后做后台更正（第 2 版：把第一项更正为异常）
    let mut changes = BTreeMap::new();
    changes.insert(
        item_row_id,
        ItemInput { status: ei_core::item_rules::Status::Abnormal, value: String::new(), note: "现场复核确有渗油".into() },
    );
    let corr_now = shift_times(day, Shift::Early).ends_at + chrono::Duration::hours(3);
    let corr_id = write_tx(&mut client, "后台更正", |tx| {
        crate::corrections::pg::correct_record(tx, v1_id, &changes, "复核漏报异常", "设备员甲", &corr_now)
    })
    .expect("后台更正");

    // 3) 链路恢复后，采集端第 3 版（版本号 3 > 更正版 2，且仍写正常）晚到
    let mut v3 = pg_submission(&fx, &device, "27030000000000000000000000000003", day, Shift::Early, at(day, Shift::Early, 40), &[]);
    if let Record::Submission { data, .. } = &mut v3 {
        data.version = 3;
    }
    import_record(&config, &mut client, &v3, true).expect("导晚到 v3");

    // 断言：后台更正版仍是 current，晚到 v3 为 superseded；产生标红与通知；异常事件仍保持开启（更正版生效）
    let current_id: i64 = client
        .query_one(
            "SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key='early' AND record_state='current'",
            &[&device.id, &day.to_string()],
        )
        .expect("当前版")
        .get(0);
    assert_eq!(current_id, corr_id, "晚到的采集端版本绝不能取代后台更正版");
    let v3_state: String = client
        .query_one("SELECT record_state FROM submissions WHERE submission_uuid='27030000000000000000000000000003'", &[])
        .unwrap()
        .get(0);
    assert_eq!(v3_state, "superseded");
    let flag_count: i64 = client
        .query_one("SELECT COUNT(*) FROM flags WHERE device_id=$1 AND kind=$2", &[&device.id, &FLAG_LATE_AFTER_CORRECTION])
        .unwrap()
        .get(0);
    assert_eq!(flag_count, 1, "应产生「后台更正后收到采集端晚到版本」标红");
    let notice_count: i64 = client
        .query_one("SELECT COUNT(*) FROM notifications WHERE device_id=$1 AND kind=$2", &[&device.id, &NOTICE_LATE_AFTER_CORRECTION])
        .unwrap()
        .get(0);
    assert_eq!(notice_count, 1, "应产生通知提醒设备员核对");
    let open_events: i64 = client
        .query_one("SELECT COUNT(*) FROM abnormal_events WHERE device_id=$1 AND state='open'", &[&device.id])
        .unwrap()
        .get(0);
    assert_eq!(open_events, 1, "事件链应仍以最后一次后台更正为准，不被晚到采集端正常版关闭");
}

#[test]
fn t27_4_早于提前护栏维持现状_计提前填写完成并留中危标红() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = devices_for(&fx, 1).remove(0);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    // 早班 08:30 上班、提前护栏 07:30；在 06:00 提前提交（早于提前护栏）
    let too_early = shift_times(day, Shift::Early).early_opens_at - chrono::Duration::minutes(90);
    let timing = classify_timing(day, Shift::Early, &too_early);
    assert!(timing.completes_shift(), "项目方 2026-12-14 裁定维持现状：早于提前护栏仍计完成");
    let rec = pg_submission(&fx, &device, "27040000000000000000000000000001", day, Shift::Early, too_early, &[]);
    import_record(&config, &mut client, &rec, true).expect("导入");
    let flag_risk: String = client
        .query_one("SELECT risk FROM flags WHERE device_id=$1 AND kind=$2", &[&device.id, &FLAG_BEFORE_EARLY_GUARD])
        .expect("应留早于提前护栏标红")
        .get(0);
    assert_eq!(flag_risk, "medium");
}

#[test]
fn t27_5_同班改单先于首版到达_首版后到自动回补铭牌照并清除缺失误报标红() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = devices_for(&fx, 1).remove(0);
    let config = fx.config.clone();
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();

    // 1) 同班改单第 2 版先到（按口径改单不重拍铭牌照，plate_photo = None）
    let mut v2 = pg_submission(&fx, &device, "27050000000000000000000000000002", day, Shift::Early, at(day, Shift::Early, 30), &[]);
    if let Record::Submission { data, .. } = &mut v2 {
        data.version = 2;
        data.plate_photo = None;
    }
    import_record(&config, &mut client, &v2, true).expect("先导 v2");
    let v2_id: i64 = client
        .query_one("SELECT id FROM submissions WHERE submission_uuid='27050000000000000000000000000002'", &[])
        .unwrap()
        .get(0);
    let flags_before: i64 = client
        .query_one("SELECT COUNT(*) FROM flags WHERE submission_id=$1 AND kind=$2", &[&v2_id, &FLAG_UNREADABLE_PHOTO])
        .unwrap()
        .get(0);
    assert_eq!(flags_before, 1, "首版未到前 v2 暂标铭牌照片缺失");

    // 2) 首版 v1 携带合法铭牌照后到
    let mut v1 = pg_submission(&fx, &device, "27050000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 10), &[]);
    if let Record::Submission { data, .. } = &mut v1 {
        data.version = 1;
        data.plate_photo = Some(PhotoBlob::from_bytes(&sample_jpeg(77, None)));
    }
    import_record(&config, &mut client, &v1, true).expect("后导 v1");

    // 断言：v2 自动回补了 v1 的铭牌照，plate_inherited=1，且误报的「铭牌照片缺失」标红已被清除
    let v1_plate: Option<String> = client
        .query_one("SELECT plate_file FROM submissions WHERE submission_uuid='27050000000000000000000000000001'", &[])
        .unwrap()
        .get(0);
    assert!(v1_plate.is_some());
    let row = client
        .query_one("SELECT plate_file, plate_inherited, evidence_level FROM submissions WHERE id=$1", &[&v2_id])
        .unwrap();
    assert_eq!(row.get::<_, Option<String>>(0), v1_plate, "v2 应回补首版的铭牌照文件名");
    assert_eq!(row.get::<_, i64>(1), 1, "v2 应标记为沿用铭牌照");
    assert_eq!(row.get::<_, Option<String>>(2), None, "证据等级应待照片车道与首版一并更新");
    let flags_after: i64 = client
        .query_one("SELECT COUNT(*) FROM flags WHERE submission_id=$1 AND kind=$2", &[&v2_id, &FLAG_UNREADABLE_PHOTO])
        .unwrap()
        .get(0);
    assert_eq!(flags_after, 0, "首版后到后，v2 误报的铭牌照片缺失标红必须被清除");
}

#[test]
fn t29_1_跨事业部查看或提交他人名单导入批次被第二道防线拒绝() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    // 工单 #78④ 起名单导入的新增行要求班组已建：本用例考的是批次归属，先把各行用到的班组建好
    for division in ["精密加工事业部", "重型装配事业部"] {
        client
            .execute("INSERT INTO teams(name, division, leader, created_by, created_at) VALUES ('一班组', $1, '', '测试', '2026-12-21T08:00:00+08:00') ON CONFLICT DO NOTHING", &[&division])
            .expect("建班组");
    }
    let parsed = vec![(
        2usize,
        "EQ-T29-NEW".to_string(),
        Ok(crate::device_import::SheetDevice {
            code: "EQ-T29-NEW".into(),
            name: Some("新机床".into()),
            division: "精密加工事业部".into(),
            team: Some("一班组".into()),
            category: Some("机床".into()),
            template_name: String::new(),
            profile: Default::default(),
            sheet_notes: Vec::new(),
            shift_plan: Some("early,mid,night".into()),
            status: Some("在用".into()),
        }),
    )];
    let rows = crate::device_import::pg::precheck(&mut client, parsed, &|d| d == "精密加工事业部", day).expect("预检");
    let batch_id = write_tx(&mut client, "存预检批次", |tx| {
        crate::device_import::pg::save_preview(tx, "div_a.xlsx", &rows, "设备员甲")
    })
    .expect("保存批次");

    let allow_jj = |d: &str| d == "精密加工事业部";
    let allow_zp = |d: &str| d == "重型装配事业部";
    let allow_all = |_: &str| true;

    // 另一事业部设备员（重型装配）：load_batch_for 返回 None（页面统一 404），commit_batch_for 拒绝且不改状态
    assert!(
        crate::device_import::pg::load_batch_for(&mut client, batch_id, "设备员乙", false, &allow_zp).unwrap().is_none(),
        "跨事业部设备员不能读取他部导入批次"
    );
    let err = crate::device_import::pg::commit_batch_for(&mut client, batch_id, "设备员乙", false, &allow_zp, day)
        .expect_err("跨事业部设备员不能提交他部导入批次");
    assert!(err.to_string().contains("无权"), "报错应明确拒绝：{err}");

    // #49：同事业部另一名设备员可查看该批次（支持「两人各点一次确认只处理一次」口径）
    assert!(
        crate::device_import::pg::load_batch_for(&mut client, batch_id, "同部设备员丙", false, &allow_jj).unwrap().is_some(),
        "同事业部范围内的设备员应可查看/协同确认本事业部批次"
    );

    // 发起人本人可以查看并提交，且管理员也可查看；提交后状态变为 committed，再由同部他人或本人提交均被原子认领拦住
    assert!(crate::device_import::pg::load_batch_for(&mut client, batch_id, "管理员", true, &allow_all).unwrap().is_some());
    let results = crate::device_import::pg::commit_batch_for(&mut client, batch_id, "设备员甲", false, &allow_jj, day).expect("本人提交成功");
    assert_eq!(results.len(), 1);
    assert!(results[0].2, "新增设备应成功：{results:?}");
    let dup = crate::device_import::pg::commit_batch_for(&mut client, batch_id, "设备员甲", false, &allow_jj, day).expect_err("已提交批次不可重复提交");
    assert!(dup.to_string().contains("已提交过"), "{dup}");
    let dup_peer = crate::device_import::pg::commit_batch_for(&mut client, batch_id, "同部设备员丙", false, &allow_jj, day)
        .expect_err("同部他人再提交已提交批次同样被原子认领拦住");
    assert!(dup_peer.to_string().contains("已提交过"), "{dup_peer}");

    // 含多事业部的全厂批次（管理员发起）：单事业部设备员不得查看或提交，避免泄露他部明细
    let mixed_parsed = vec![
        (
            2usize,
            "EQ-T49-A".to_string(),
            Ok(crate::device_import::SheetDevice {
                code: "EQ-T49-A".into(),
                name: Some("混批A".into()),
                division: "精密加工事业部".into(),
                team: Some("一班组".into()),
                category: Some("机床".into()),
                template_name: String::new(),
                profile: Default::default(),
                sheet_notes: Vec::new(),
                shift_plan: Some("early,mid,night".into()),
                status: Some("在用".into()),
            }),
        ),
        (
            3usize,
            "EQ-T49-B".to_string(),
            Ok(crate::device_import::SheetDevice {
                code: "EQ-T49-B".into(),
                name: Some("混批B".into()),
                division: "重型装配事业部".into(),
                team: Some("一班组".into()),
                category: Some("机床".into()),
                template_name: String::new(),
                profile: Default::default(),
                sheet_notes: Vec::new(),
                shift_plan: Some("early,mid,night".into()),
                status: Some("在用".into()),
            }),
        ),
    ];
    let mixed_rows = crate::device_import::pg::precheck(&mut client, mixed_parsed, &allow_all, day).expect("预检混批");
    let mixed_id = write_tx(&mut client, "存混批", |tx| {
        crate::device_import::pg::save_preview(tx, "mixed.xlsx", &mixed_rows, "管理员")
    })
    .expect("存混批");
    assert!(
        crate::device_import::pg::load_batch_for(&mut client, mixed_id, "设备员甲", false, &allow_jj).unwrap().is_none(),
        "含他部行的混合批次不得向单事业部设备员暴露"
    );
    assert!(
        crate::device_import::pg::commit_batch_for(&mut client, mixed_id, "设备员甲", false, &allow_jj, day).is_err(),
        "单事业部设备员不得提交含他部行的混合批次"
    );

    // 含解析错误行（无明确事业部归属）的他建批次：非发起人非管理员同样拒绝，避免泄露他部编号或错误明细
    let err_mixed_parsed = vec![
        (
            2usize,
            "EQ-T49-OK".to_string(),
            Ok(crate::device_import::SheetDevice {
                code: "EQ-T49-OK".into(),
                name: Some("本部门行".into()),
                division: "精密加工事业部".into(),
                team: Some("一班组".into()),
                category: Some("机床".into()),
                template_name: String::new(),
                profile: Default::default(),
                sheet_notes: Vec::new(),
                shift_plan: Some("early,mid,night".into()),
                status: Some("在用".into()),
            }),
        ),
        (3usize, "EQ-OTHER-ERR".to_string(), Err("缺少事业部".to_string())),
    ];
    let err_mixed_rows = crate::device_import::pg::precheck(&mut client, err_mixed_parsed, &allow_all, day).expect("预检含坏行批次");
    let err_mixed_id = write_tx(&mut client, "存含坏行批次", |tx| {
        crate::device_import::pg::save_preview(tx, "err_mixed.xlsx", &err_mixed_rows, "管理员")
    })
    .expect("存含坏行批次");
    assert!(
        crate::device_import::pg::load_batch_for(&mut client, err_mixed_id, "设备员甲", false, &allow_jj).unwrap().is_none(),
        "含归属未明错误行的他建批次不得向非发起人暴露"
    );
    assert!(
        crate::device_import::pg::load_batch_for(&mut client, err_mixed_id, "管理员", true, &allow_all).unwrap().is_some(),
        "管理员仍可查看含错误行的批次并下载错误行"
    );

    // 顺带验证 Scope::assert_division 第二道防线
    let scope_a = crate::scope::Scope::divisions(vec!["精密加工事业部".into()]);
    assert!(scope_a.assert_division("精密加工事业部").is_ok());
    assert!(scope_a.assert_division("装配事业部").is_err());
}

#[test]
fn t29_2_未鉴权api调用按ip分钟聚合_已鉴权180天归档jsonl_gz并清库() {
    use flate2::read::GzDecoder;
    use std::io::Read;

    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let config = fx.config.clone();
    let mut client = db.app_client();

    // 签发一个有效令牌
    let (token_id, _plain) = write_tx(&mut client, "签发令牌", |tx| {
        crate::api_tokens::pg::issue_token(tx, "测试集成方", None, &["reports".into()], 90, "管理员")
    })
    .expect("签发");
    let token = crate::api_tokens::pg::find_usable_token(&mut client, token_id).unwrap().unwrap();

    // 1) 同 IP 同分钟连续 5 次未鉴权/无效令牌调用 → 聚合为 api_rejected_agg 的 1 行（hits=5），不进 api_access_log
    for _ in 0..5 {
        let call = crate::api_tokens::CallRecord {
            token: None,
            remote_addr: "10.0.9.9",
            method: "GET",
            path: "/api/v1/reports",
            query: "",
            status: 401,
            result_count: None,
            duration_ms: 2,
            note: "token_invalid",
        };
        write_tx(&mut client, "未鉴权拒收聚合", |tx| Ok(crate::api_tokens::pg::record_call(tx, &call)?)).expect("写聚合");
    }
    let detail_count: i64 = client.query_one("SELECT COUNT(*) FROM api_access_log", &[]).unwrap().get(0);
    assert_eq!(detail_count, 0, "未鉴权调用不得进入 api_access_log 明细表");
    let agg_row = client
        .query_one("SELECT COUNT(*), COALESCE(SUM(hits),0)::BIGINT FROM api_rejected_agg WHERE remote_addr='10.0.9.9'", &[])
        .unwrap();
    assert_eq!(agg_row.get::<_, i64>(0), 1, "同分钟同 IP 同错误码应聚合为 1 行");
    assert_eq!(agg_row.get::<_, i64>(1), 5, "hits 应累加到 5");

    // 2) 已鉴权调用进入 api_access_log，平时直接 DELETE / UPDATE 仍被触发器拦住
    let ok_call = crate::api_tokens::CallRecord {
        token: Some(&token),
        remote_addr: "10.0.1.10",
        method: "GET",
        path: "/api/v1/reports",
        query: "period=daily",
        status: 200,
        result_count: Some(12),
        duration_ms: 15,
        note: "",
    };
    write_tx(&mut client, "已鉴权明细", |tx| Ok(crate::api_tokens::pg::record_call(tx, &ok_call)?)).expect("写明细");
    let direct_del = client.execute("DELETE FROM api_access_log", &[]).expect_err("未设归档标记直接删必须被触发器拦住");
    assert!(direct_del.as_db_error().unwrap().message().contains("只追加留痕表"));

    // 3) 写入 2 条超过 180 天的旧已鉴权明细 + 1 条超过 30 天的旧拒收聚合桶，执行归档清理
    client
        .batch_execute(
            "INSERT INTO api_access_log(ts, token_id, token_name, remote_addr, method, path, query, status, result_count, duration_ms, note) \
             VALUES ('2025-01-10T08:00:00.000Z', 1, '旧方', '10.0.1.1', 'GET', '/api/v1/meta', '', 200, 1, 5, ''), \
                    ('2025-01-11T09:00:00.000Z', 1, '旧方', '10.0.1.1', 'GET', '/api/v1/meta', '', 200, 1, 6, ''); \
             INSERT INTO api_rejected_agg(bucket_minute, remote_addr, status, error_code, hits, last_path, last_seen_at) \
             VALUES ('2025-05-01T00:00Z', '10.9.9.9', 401, 'token_missing', 42, '/api/v1/meta', '2025-05-01T00:00:59.000Z');",
        )
        .expect("造旧数据");

    let now = chrono::Utc::now();
    let report = crate::api_tokens::pg::archive_and_purge_logs(&config, &mut client, &now).expect("归档清理");
    assert_eq!(report.archived_rows, 2, "早于 180 天的 2 条明细应归档并清理");
    assert_eq!(report.deleted_rejected_rows, 1, "早于 30 天的 1 条拒收聚合应被清理");
    assert_eq!(report.archive_files.len(), 1);
    let archive_path = config.data_dir.join(crate::api_tokens::pg::API_ARCHIVE_SUBDIR).join(&report.archive_files[0]);
    assert!(archive_path.is_file(), "归档文件应存在：{}", archive_path.display());

    // 解压核对 JSONL 内容完整可读
    let mut decoder = GzDecoder::new(std::fs::File::open(&archive_path).unwrap());
    let mut jsonl = String::new();
    decoder.read_to_string(&mut jsonl).unwrap();
    let lines: Vec<&str> = jsonl.lines().collect();
    assert_eq!(lines.len(), 2, "JSONL 应含 2 行归档明细");
    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["path"].as_str(), Some("/api/v1/meta"));

    // 库里只剩刚写的新明细（1 条）与新聚合桶（1 条）
    let remaining_detail: i64 = client.query_one("SELECT COUNT(*) FROM api_access_log", &[]).unwrap().get(0);
    assert_eq!(remaining_detail, 1);
    let remaining_agg: i64 = client.query_one("SELECT COUNT(*) FROM api_rejected_agg", &[]).unwrap().get(0);
    assert_eq!(remaining_agg, 1);
}

#[test]
fn t30_1_摆渡断流持续超过24小时每24小时再发持续提醒且窗内不重复() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    let last_beat = at(day, Shift::Early, 0);
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    client
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1, $1, $1, 0)",
            &[&moment_text(&last_beat)],
        )
        .expect("写心跳水位");

    // 1) 刚超时：首次判中断（1 条通知，remind_count = 0）
    let t0 = last_beat + chrono::Duration::minutes(timeout + 5);
    assert!(crate::workbench::pg::link_down_suspected(&mut client, &t0).unwrap());
    assert!(write_tx(&mut client, "首次判中断", |tx| crate::workbench::pg::check_link(tx, &t0)).unwrap());
    let n1: i64 = client.query_one("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'", &[]).unwrap().get(0);
    assert_eq!(n1, 1);

    // 2) 12 小时后（未满 24 小时）：不再提醒，预查为 false
    let t12 = t0 + chrono::Duration::hours(12);
    assert!(!crate::workbench::pg::link_down_suspected(&mut client, &t12).unwrap());
    assert!(!write_tx(&mut client, "未到24h", |tx| crate::workbench::pg::check_link(tx, &t12)).unwrap());

    // 3) 24 小时后：触发第 1 次持续提醒（remind_count=1，通知共 2 条）
    let t24 = t0 + chrono::Duration::hours(24);
    assert!(crate::workbench::pg::link_down_suspected(&mut client, &t24).unwrap());
    assert!(write_tx(&mut client, "第1次持续提醒", |tx| crate::workbench::pg::check_link(tx, &t24)).unwrap());
    let n2: i64 = client.query_one("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'", &[]).unwrap().get(0);
    assert_eq!(n2, 2, "满 24 小时应发出第 1 次持续提醒");
    let remind_count: i64 = client.query_one("SELECT remind_count FROM ferry_link_outages WHERE recovered_at IS NULL", &[]).unwrap().get(0);
    assert_eq!(remind_count, 1);

    // 4) 第 25 小时（距上次提醒仅 1 小时）：不重复提醒
    let t25 = t24 + chrono::Duration::hours(1);
    assert!(!crate::workbench::pg::link_down_suspected(&mut client, &t25).unwrap());

    // 5) 第 48 小时：触发第 2 次持续提醒（remind_count=2，通知共 3 条，中断记录仍只有 1 段）
    let t48 = t24 + chrono::Duration::hours(24);
    assert!(write_tx(&mut client, "第2次持续提醒", |tx| crate::workbench::pg::check_link(tx, &t48)).unwrap());
    let n3: i64 = client.query_one("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'", &[]).unwrap().get(0);
    assert_eq!(n3, 3);
    let outages: i64 = client.query_one("SELECT COUNT(*) FROM ferry_link_outages", &[]).unwrap().get(0);
    assert_eq!(outages, 1, "同一次断流只记 1 段中断记录");
}

#[test]
fn t30_2_采集端积压超时强判摆渡失败待核_单列不混入漏检_数据晚到自动改判留痕() {
    let Some(fx) = pg_fixture() else { return };
    let db = &fx.test_db;
    let device = device_in_use_before(&fx, NaiveDate::from_ymd_opt(2026, 12, 21).unwrap());
    let config = fx.config.clone();
    let mut client = db.app_client();

    let day = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
    let times = shift_times(day, Shift::Early);
    // 心跳正常到达，但水位线一直停在早班开始前（模拟采集端某条记录长期积压/永久失败导致水位线停滞）
    let stuck_watermark = times.starts_at - chrono::Duration::hours(1);
    let check_before_timeout = times.missing_frozen_at() + chrono::Duration::hours(6);
    client
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1, $1, $2, 1)",
            &[&moment_text(&check_before_timeout), &moment_text(&stuck_watermark)],
        )
        .expect("写滞后水位线");

    // 1) 未满 24 小时：该班仍挂「待摆渡确认」，跑一轮冻结不会把该班冻掉
    let ledger_early = crate::ledger::pg::load(&mut client, vec![device.clone()], day, day).unwrap();
    assert_eq!(ledger_early.state(&device, day, Shift::Early, &check_before_timeout), crate::ledger::ShiftState::AwaitingFerry);
    crate::ledger::pg::freeze_missed_shifts_since(&mut client, &check_before_timeout, Some(day)).unwrap();
    let early_verdicts_before: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key='early'",
            &[&device.id, &day.to_string()],
        )
        .unwrap()
        .get(0);
    assert_eq!(early_verdicts_before, 0, "未满 24 小时前该班应保持待摆渡确认，不应冻结");

    // 2) 超过 24 小时超时阈值：强判并冻结为「摆渡失败待核」（state='ferry_failed'），报表与矩阵单列展示、不混入「漏检」
    let after_timeout = times.missing_frozen_at() + chrono::Duration::hours(25);
    let frozen = crate::ledger::pg::freeze_missed_shifts_since(&mut client, &after_timeout, Some(day)).unwrap();
    assert!(frozen >= 1, "超过 24h 后应强判冻结");
    let state: String = client
        .query_one(
            "SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key='early'",
            &[&device.id, &day.to_string()],
        )
        .unwrap()
        .get(0);
    assert_eq!(state, crate::ledger::VERDICT_STATE_FERRY_FAILED, "应冻结为 ferry_failed 而非 missing");

    let tally = crate::ledger::pg::tally_period(&mut client, vec![device.clone()], day, day, &after_timeout).unwrap();
    let dev_tally = &tally.by_device[&device.id];
    assert!(dev_tally.ferry_failed >= 1, "报表应单列统计 ferry_failed");
    assert_eq!(dev_tally.missing, 0, "摆渡失败待核绝不能混入漏检计数");

    let month = ei_core::calendar::inspection_month_of(day);
    let month_ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).unwrap();
    let matrix = crate::reporting::pg::build_matrix_from_ledger(&mut client, &month_ledger, &device, month, &after_timeout, &crate::pilot::ShiftView::everything()).unwrap();
    let day_index = month.days().iter().position(|d| *d == day).unwrap();
    let early_cell = &matrix.rows[0].days[day_index][0];
    assert_eq!(early_cell.text, crate::reporting::MARK_FERRY_FAILED, "矩阵格应显示「摆」而非「漏」");

    // 3) 后续数据最终送达（早班按时提交）：自动改判为「已检·按时」并留痕（原「摆渡失败待核」→「已检·按时」）
    let late_arrived = pg_submission(&fx, &device, "30020000000000000000000000000001", day, Shift::Early, at(day, Shift::Early, 15), &[]);
    import_record(&config, &mut client, &late_arrived, true).expect("导入晚到数据");
    let row = client
        .query_one(
            "SELECT state, overturned_to FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key='early'",
            &[&device.id, &day.to_string()],
        )
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "overturned", "数据晚到后摆渡失败待核必须自动改判");
    assert_eq!(row.get::<_, Option<String>>(1).as_deref(), Some("按时"));
    let audit_detail: String = client
        .query_one("SELECT detail FROM audit_log WHERE action='漏检改判' ORDER BY id DESC LIMIT 1", &[])
        .unwrap()
        .get(0);
    assert!(audit_detail.contains("摆渡失败待核 → 按时"), "改判留痕应记录原状态为摆渡失败待核：{audit_detail}");
}



/// 「摆渡失败待核」的两种后续要分清（用户 2026-12-22「保持待核」、2026-12-30 定：数据到齐仍没点检的改判漏检）。
/// 同一天早班没点检、中班点检了但压在外网没传进来，两班都先判成待核。之后一步步放行，每一步都再跑一轮冻结：
/// 数据没到齐（水位线没过、包还在排队、包被整个拒收）的一直待核；到齐以后，中班按送到的点检改判按时，早班才改判漏检并留痕。
#[test]
fn t96_待核班次_数据没到齐的保持待核_到齐仍没点检的改判漏检并留痕_点检送到的按实际结果改判() {
    let Some(fx) = pg_fixture() else { return };
    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(); // 12 点检月，下面的时刻都在封账（12-21 06:00）之后
    let device = device_in_use_before(&fx, day);
    let mut client = fx.client();
    let (early, mid) = (shift_times(day, Shift::Early), shift_times(day, Shift::Mid));
    let now = shift_times(NaiveDate::from_ymd_opt(2026, 12, 22).unwrap(), Shift::Early).starts_at;
    let set_watermark = |moment: &ei_core::calendar::FactoryTime| {
        fx.client()
            .execute(
                "INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$2,1) ON CONFLICT (id) DO UPDATE SET watermark=$2",
                &[&moment_text(&now), &moment_text(moment)],
            )
            .expect("水位线");
    };
    // 跑一轮后台漏检冻结，读这一班的结论
    let verdict_after_round = |shift: Shift| -> String {
        let mut client = fx.client();
        crate::ledger::pg::freeze_missed_shifts_since(&mut client, &now, Some(day)).expect("冻结一轮");
        client
            .query_one("SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3", &[&device.id, &day.to_string(), &shift.key()])
            .expect("有结论")
            .get(0)
    };

    // 水位线停在早班开始前：两班都待核，再跑几轮也不变
    set_watermark(&(early.early_opens_at - chrono::Duration::hours(1)));
    assert_eq!([verdict_after_round(Shift::Early), verdict_after_round(Shift::Mid)], ["ferry_failed", "ferry_failed"]);
    assert_eq!(verdict_after_round(Shift::Early), "ferry_failed", "数据没到，保持待核");

    // 水位线过了，但装着这段时间记录的包还在排队没导成：照旧待核
    set_watermark(&(mid.missing_frozen_at() + chrono::Duration::hours(1)));
    let earliest = (early.starts_at + chrono::Duration::minutes(5)).with_timezone(&chrono::Utc).format("%Y%m%dT%H%M%S%6fZ");
    let filename = format!("{earliest}_batch_ab12{}", ei_core::ferry_package::PACKAGE_SUFFIX);
    let arrived = moment_text(&(mid.ends_at + chrono::Duration::hours(1)));
    client
        .execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at) VALUES ($1,1,$2,$3,'failed',$4,$4)",
            &[&crate::ferry_import::TASK_IMPORT_PACKAGE, &filename, &serde_json::json!({"filename": filename}).to_string(), &arrived],
        )
        .expect("排队的包");
    assert_eq!([verdict_after_round(Shift::Early), verdict_after_round(Shift::Mid)], ["ferry_failed", "ferry_failed"], "包还没导完");

    // 包被整个拒收：里面的点检没落地，还是待核
    client.execute("UPDATE task_queue SET state='done' WHERE subject=$1", &[&filename]).expect("办完");
    let log_import = |result: &str| {
        fx.client()
            .execute("INSERT INTO ferry_imports(filename, kind, result, detail, imported_at) VALUES ($1,'batch',$2,'测试',$3)", &[&filename, &result, &arrived])
            .expect("导入流水");
    };
    log_import("拒收");
    assert_eq!([verdict_after_round(Shift::Early), verdict_after_round(Shift::Mid)], ["ferry_failed", "ferry_failed"], "拒收的包不算数据到了");

    // 采集端重送、这次导进来了：中班的点检随包送到，当场改判按时；早班数据到齐仍没有点检，改判漏检
    let inspected = pg_submission(&fx, &device, "96000000000000000000000000000001", day, Shift::Mid, at(day, Shift::Mid, 15), &[]);
    import_record(&fx.config, &mut client, &inspected, true).expect("导入");
    log_import("导入");
    assert_eq!([verdict_after_round(Shift::Early), verdict_after_round(Shift::Mid)], ["missing", "overturned"]);
    let details = |client: &mut postgres::Client, sql: &str| -> Vec<String> { client.query(sql, &[]).expect("查").iter().map(|row| row.get(0)).collect() };
    let mine = format!("{} {} {day} 早班：摆渡失败待核 → 漏检（这一班的摆渡数据已到齐，仍没有点检记录）", device.code, device.name);
    let trace = "SELECT detail FROM audit_log WHERE action='待核改判漏检' ORDER BY id";
    assert_eq!(details(&mut client, trace).iter().filter(|detail| **detail == mine).count(), 1, "留痕一条");
    let adjusted = "SELECT detail FROM post_close_adjustments ORDER BY id";
    assert_eq!(details(&mut client, adjusted).iter().filter(|detail| **detail == mine).count(), 1, "已封账的月份记期后调整，出修订版");
    let tally = crate::ledger::pg::tally_period(&mut client, vec![device.clone()], day, day, &now).expect("统计");
    assert_eq!((tally.overall.ferry_failed, tally.overall.on_time), (0, 1), "待核都有了着落");

    // 再跑一轮不重复留痕；以后万一还是送来了合格的点检，照样能从漏检改判回来
    let traced = details(&mut client, trace).len();
    assert_eq!(verdict_after_round(Shift::Early), "missing");
    assert_eq!(details(&mut client, trace).len(), traced, "不重复改判");
    let late = pg_submission(&fx, &device, "96000000000000000000000000000002", day, Shift::Early, at(day, Shift::Early, 15), &[]);
    import_record(&fx.config, &mut client, &late, true).expect("导入");
    assert_eq!(verdict_after_round(Shift::Early), "overturned");
}

/// 与上一条相反的次序（PR #65 评审指出）：包先被整个拒收、水位线也早过了，这一班才第一次下结论。
/// 比如两端摆渡口令配错，每个包都被拒，而心跳照样把水位线推过去。数据没到齐，不能直接判漏检：先等，等过 24 小时记待核；
/// 原样重新投递成功后，点检了的按实际结果算，没点检的才是漏检。
#[test]
fn t96_包先被整个拒收再第一次下结论_不直接判漏检_重新投递成功后才有结论() {
    let Some(fx) = pg_fixture() else { return };
    let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let device = device_in_use_before(&fx, day);
    let mut client = fx.client();
    let (early, mid) = (shift_times(day, Shift::Early), shift_times(day, Shift::Mid));
    let hours_after = |hours: i64| mid.missing_frozen_at() + chrono::Duration::hours(hours);
    client
        .execute("INSERT INTO ferry_link(id, last_heartbeat_at, watermark, unpacked_records) VALUES (1,$1,$1,0)", &[&moment_text(&hours_after(1))])
        .expect("水位线已过两班的冻结时点");
    let earliest = (early.starts_at + chrono::Duration::minutes(5)).with_timezone(&chrono::Utc).format("%Y%m%dT%H%M%S%6fZ");
    let filename = format!("{earliest}_batch_ab13{}", ei_core::ferry_package::PACKAGE_SUFFIX);
    let log_import = |result: &str| {
        fx.client()
            .execute(
                "INSERT INTO ferry_imports(filename, kind, result, detail, imported_at) VALUES ($1,'batch',$2,'测试',$3)",
                &[&filename, &result, &moment_text(&(mid.ends_at + chrono::Duration::hours(1)))],
            )
            .expect("导入流水");
    };
    log_import("拒收");

    // 在 now 这一刻跑一轮后台冻结，返回（页面与报表看到的状态, 冻结下来的结论）
    let round = |now: ei_core::calendar::FactoryTime, shift: Shift| {
        let mut client = fx.client();
        crate::ledger::pg::freeze_missed_shifts_since(&mut client, &now, Some(day)).expect("冻结一轮");
        let ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], day, day).expect("台账");
        let verdict: Option<String> = client
            .query_opt("SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3", &[&device.id, &day.to_string(), &shift.key()])
            .expect("查结论")
            .map(|row| row.get(0));
        (ledger.state(&device, day, shift, &now), verdict)
    };
    use crate::ledger::ShiftState;
    for shift in [Shift::Early, Shift::Mid] {
        assert_eq!(round(hours_after(2), shift), (ShiftState::AwaitingFerry, None), "刚过冻结时点：接着等，不下结论");
    }
    for shift in [Shift::Early, Shift::Mid] {
        assert_eq!(round(hours_after(48), shift), (ShiftState::FerryFailed, Some("ferry_failed".to_string())), "等过 24 小时：待核，不是漏检");
    }

    // 口令改对，原样重新投递：中班的点检送到，早班确实没点检
    let inspected = pg_submission(&fx, &device, "96000000000000000000000000000003", day, Shift::Mid, at(day, Shift::Mid, 15), &[]);
    import_record(&fx.config, &mut client, &inspected, true).expect("导入");
    log_import("导入");
    assert_eq!(round(hours_after(49), Shift::Mid), (ShiftState::OnTime, Some("overturned".to_string())));
    assert_eq!(round(hours_after(49), Shift::Early), (ShiftState::Missing, Some("missing".to_string())));
}
