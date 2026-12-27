//! 出岔子的时候不丢数据、不谎报：断线、中断、拒收、连续失败、几个人同时改、恢复在用。

use crate::devices::{self, STATUS_IN_USE};
use crate::pg::{commit_unknown, write_tx};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit, test_now};
use crate::tests_tpl::{pg_load_draft, pg_new_draft_from_current, pg_sample_template_id};
use crate::{events, exemption_batches, ferry_import, ledger, monthly_package, watchdog, worker};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, moment_text, shift_times};
use ei_core::contract::Record;

const CSRF: &str = "abcdefabcdefabcdef";

/// 提交点检记录的那一刻断开连接：在 submissions 上挂一个「提交时才触发」的触发器，把自己的连接杀掉。
fn drop_connection_at_commit(fx: &PgFixture, on: bool) {
    let mut owner = fx.test_db.migrator_client();
    owner
        .batch_execute(if on {
            "CREATE FUNCTION cut_me_off() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER cut_me_off AFTER INSERT ON submissions DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION cut_me_off();"
        } else {
            "DROP TRIGGER cut_me_off ON submissions"
        })
        .expect("设触发器");
}

fn staged_photos(fx: &PgFixture) -> usize {
    std::fs::read_dir(ferry_import::pg::staging_root(&fx.config)).map(|entries| entries.count()).unwrap_or(0)
}

#[test]
fn 提交时断了连接_不知道成没成_照片先留着_重来一次照常入账() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let day = factory_now().date_naive() - Duration::days(1);
    let mut record = pg_submission(&fx, &device, "uuid-cut-1", day, Shift::Early, shift_times(day, Shift::Early).starts_at + Duration::minutes(5), &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(ferry_import::pg::tests::jpeg(7));
    }
    drop_connection_at_commit(&fx, true);
    let error = ferry_import::pg::import_record(&fx.config, &mut fx.client(), &record, true).expect_err("断线要报错");
    assert!(commit_unknown(&error), "{error:#}");
    assert_eq!(staged_photos(&fx), 1, "说不准登记没登记，照片不能删");

    // 没有登记的暂存照片先不动，重来一次入账、照片归位
    drop_connection_at_commit(&fx, false);
    fx.import(&record);
    let name: String = fx.client().query_one("SELECT plate_file FROM submissions WHERE submission_uuid='uuid-cut-1'", &[]).expect("入账了").get(0);
    let partition: String = fx.client().query_one("SELECT partition FROM photo_files WHERE name=$1", &[&name]).expect("登记了").get(0);
    assert!(crate::photos::original_path(&fx.config, &partition, &name).exists(), "照片在正式位置");
    // 普通的库错误（有明确答复的）不算「不知道」：照旧删暂存
    let refused = write_tx(&mut fx.client(), "试", |tx| Ok(tx.batch_execute("SELECT 1/0")?)).expect_err("除零");
    assert!(!commit_unknown(&refused));
}

#[test]
fn 汇总包登记后没来得及改名_下一轮补上_分不清的不猜() {
    let Some(fx) = pg_fixture() else { return };
    let directory = monthly_package::monthly_dir(&fx.config);
    std::fs::create_dir_all(&directory).expect("建目录");
    let mut client = fx.client();
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    let part = |name: &str, old: bool| {
        let file = std::fs::File::create(directory.join(name)).expect("造文件");
        if old {
            file.set_modified(long_ago).expect("改时间");
        }
    };
    for (version, name) in [(1i64, "甲.xlsx"), (2, "乙.xlsx"), (3, "丙.xlsx")] {
        client
            .execute("INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note) VALUES ('2026-01',$1,$2,'x','t','')", &[&version, &name])
            .expect("登记");
    }
    part("甲.xlsx.aaaa.part", true);
    part("乙.xlsx.bbbb.part", true);
    part("乙.xlsx.cccc.part", true); // 剩了两份，分不清
    part("丙.xlsx.dddd.part", false); // 刚写的，正在出包
    part("丁.xlsx.eeee.part", true); // 没有登记
    assert_eq!(monthly_package::pg::place_registered(&fx.config, &mut client).expect("补"), 1);
    assert!(directory.join("甲.xlsx").exists() && !directory.join("甲.xlsx.aaaa.part").exists());
    assert!(["乙.xlsx", "丙.xlsx", "丁.xlsx"].iter().all(|name| !directory.join(name).exists()));
}

#[test]
fn 提前填写开出的异常_上班之前确认恢复_之后重算不再打开() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    // 明天早班的提前填写：开始时刻按上班时刻算，此刻还没到
    let day = factory_now().date_naive() + Duration::days(1);
    let starts = shift_times(day, Shift::Early).starts_at;
    let submission = |uuid: &str, version: i64, received| match pg_submission(&fx, &device, uuid, day, Shift::Early, received, &[&item]) {
        Record::Submission { submission_uuid, mut data } => {
            data.version = version;
            Record::Submission { submission_uuid, data }
        }
        other => other,
    };
    fx.import(&submission("uuid-early-1", 1, starts - Duration::minutes(20)));
    let id: i64 = fx.client().query_one("SELECT id FROM abnormal_events WHERE state='open' AND opened_at=$1", &[&moment_text(&starts)]).expect("开了事件").get(0);
    write_tx(&mut fx.client(), "确认恢复", |tx| events::pg::close_manually(tx, id, "测试", "已换皮带")).expect("关");
    let row = fx.client().query_one("SELECT state, closed_at>=opened_at FROM abnormal_events WHERE id=$1", &[&id]).expect("事件");
    assert_eq!((row.get::<_, String>(0).as_str(), row.get::<_, bool>(1)), ("closed", true), "重算之后仍是已恢复");
}

/// 摆渡包放进收件箱、跑一轮后台。
fn deliver(fx: &PgFixture, filename: &str, bytes: &[u8]) {
    std::fs::create_dir_all(&fx.config.ferry_inbox).expect("收件箱");
    std::fs::write(fx.config.ferry_inbox.join(filename), bytes).expect("投递");
    fx.run_worker();
}

#[test]
fn 整包拒收与包内拒收都发通知_同一天同样原因的整包只发一次() {
    let Some(fx) = pg_fixture() else { return };
    let notices = || fx.count("SELECT COUNT(*) FROM notifications WHERE kind='摆渡包拒收'");
    let sealed = |passphrase: &str, payload: &serde_json::Value| ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, payload, passphrase, chrono::Utc::now());
    for _ in 0..2 {
        let (_, filename, bytes) = sealed("另一个口令", &serde_json::json!({"records": []}));
        deliver(&fx, &filename, &bytes);
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports WHERE result='拒收'"), 2);
    assert_eq!(notices(), 1, "口令配错时每个包都会被拒，一天只说一次");
    // 包本身没问题，里面有一条对不上设备档案
    let device = fx.device("101-01");
    let mut stranger = device.clone();
    (stranger.code, stranger.id) = ("没有这台".into(), 987_654);
    let now = factory_now();
    let record = pg_submission(&fx, &stranger, "uuid-stranger", now.date_naive(), Shift::Night, now, &[]);
    let (_, filename, bytes) = sealed(&fx.config.passphrase, &serde_json::json!({"records": [record]}));
    deliver(&fx, &filename, &bytes);
    let body: String = fx.client().query_one("SELECT title||body FROM notifications WHERE kind='摆渡包拒收' ORDER BY id DESC LIMIT 1", &[]).expect("通知").get(0);
    assert!(body.contains("有 1 条点检记录被拒收") && body.contains(&filename), "{body}");
    assert_eq!(notices(), 2);
}

#[test]
fn 定时工作有一项一直失败_其余照做_看护报得出来() {
    let Some(fx) = pg_fixture() else { return };
    let mut config = fx.config.clone();
    config.config_outbox = config.data_dir.join("不是目录");
    std::fs::write(&config.config_outbox, b"").expect("占住");
    fx.exec("DELETE FROM config_publications"); // 让它这一轮有配置要发
    let error = worker::pg::periodic(&config, &mut fx.client()).expect_err("配置包写不出去").to_string();
    assert!(error.contains("配置比对重发：") && !error.contains("链路判定"), "{error}");
}

#[test]
fn 到期清理线程起不来_报到里一直带着原因() {
    let Some(fx) = pg_fixture() else { return };
    let mut pg = fx.pg_config();
    pg.migrator = None;
    let mut board = watchdog::Board::new(watchdog::PROCESS_BACKUP);
    let refused = crate::retention::pg::spawn_in_backup_worker(&fx.config, &pg, &mut board).expect_err("没配迁移账号");
    board.standing_problem(format!("{refused:#}"));
    board.beat(&mut fx.client()).expect("报到");
    assert!(watchdog::alarms(&mut fx.client()).expect("告警").iter().any(|text| text.contains("MAIN_PG_MIGRATE_URL")));
}

fn set_status(fx: &PgFixture, id: i64, status: &str, first: NaiveDate, last: Option<NaiveDate>) -> anyhow::Result<()> {
    write_tx(&mut fx.client(), "设状态", |tx| devices::pg::set_status(tx, id, status, first, last, "测试", "测试"))
}

#[test]
fn 改回在用_提前到更早的日子也生效_已出结论的不追溯_没得改的如实说() {
    let Some(fx) = pg_fixture() else { return };
    let id = fx.backdate(&fx.device("101-01"), 40).id;
    let today = test_now().date_naive();
    let day = |offset: i64| today + Duration::days(offset);
    let on = |offset: i64| devices::pg::status_on(&mut fx.client(), id, day(offset)).expect("状态");
    set_status(&fx, id, "封存", day(-10), None).expect("封存");
    // 先登记「第 8 天起恢复」，又改主意提前到明天
    set_status(&fx, id, STATUS_IN_USE, day(8), None).expect("登记恢复");
    assert_eq!((on(1).as_str(), on(7).as_str(), on(8).as_str()), ("封存", "封存", STATUS_IN_USE));
    set_status(&fx, id, STATUS_IN_USE, day(1), None).expect("提前恢复");
    assert_eq!((on(0).as_str(), on(1).as_str(), on(7).as_str()), ("封存", STATUS_IN_USE, STATUS_IN_USE));
    assert!(devices::pg::current_status_period(&mut fx.client(), id, day(2)).expect("区间").is_none(), "下发给采集端的也是在用");
    let refused = set_status(&fx, id, STATUS_IN_USE, day(1), None).expect_err("没有可改的").to_string();
    assert!(refused.contains("本来就是在用"), "{refused}");
    // 封存是刚登记的，登记之前已出结论的班次不追溯
    let device = fx.device("101-01");
    let book = ledger::pg::load(&mut fx.client(), vec![device.clone()], day(-3), day(-3)).expect("判定账");
    assert_eq!(book.state(&device, day(-3), Shift::Early, &test_now()), ledger::ShiftState::Missing);
}

#[test]
fn 停用的设备恢复在用_停用前没到期的封存也一并收口() {
    let Some(fx) = pg_fixture() else { return };
    let id = fx.device("101-02").id;
    let today = factory_now().date_naive();
    set_status(&fx, id, "封存", today - Duration::days(5), None).expect("封存");
    write_tx(&mut fx.client(), "停用", |tx| devices::pg::retire_device(tx, id, today, "误点", false, "测试")).expect("停用");
    write_tx(&mut fx.client(), "恢复", |tx| devices::pg::restore_device(tx, id, "误停用", today, "测试")).expect("恢复");
    assert_eq!(devices::pg::status_on(&mut fx.client(), id, today).expect("状态"), STATUS_IN_USE);
}

#[test]
fn 两个人同时改一份模板草稿_后存的被拦下_填的内容还在页面上() {
    let Some(fx) = pg_fixture() else { return };
    let draft_id = pg_new_draft_from_current(&fx, pg_sample_template_id(&fx));
    let path = format!("/templates/drafts/{draft_id}");
    let opened = pg_load_draft(&fx, draft_id).updated_at;
    let save = |seen_at: &str, name: &str| {
        let form = format!("csrf_token={CSRF}&action=save&row_count=1&seen_at={}&r0_name={name}&r0_fill_kind=check", seen_at.replace('+', "%2B"));
        pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(CSRF))
    };
    assert_eq!(save(&opened, "先存的").0, StatusCode::OK);
    let (status, page) = save(&opened, "后存的");
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(page.contains("没有保存") && page.contains("后存的"), "说清楚没存，填的内容还在");
    assert_eq!(pg_load_draft(&fx, draft_id).items[0].name, "先存的");
    // 确认以自己的为准再点一次：页面上已带着最新的保存时刻
    let latest = pg_load_draft(&fx, draft_id).updated_at;
    assert!(page.contains(&latest.replace('+', "&#x2b;")) || page.contains(&latest));
    assert_eq!(save(&latest, "后存的").0, StatusCode::OK);
    // 行数超过上限的整个不存，不能只收前 200 行
    let rows: String = (0..201).map(|n| format!("&r{n}_name=n{n}&r{n}_fill_kind=check")).collect();
    let latest = pg_load_draft(&fx, draft_id).updated_at.replace('+', "%2B");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&format!("csrf_token={CSRF}&action=save&row_count=201&seen_at={latest}{rows}")), Some(CSRF));
    assert!(page.contains("最多 200 行") && pg_load_draft(&fx, draft_id).items.len() == 1);
}

#[test]
fn 批量免检的终止记录_只列看得到的设备() {
    let Some(fx) = pg_fixture() else { return };
    let (mine, other) = (fx.device("101-01"), fx.device("201-01"));
    let now = factory_now();
    let first = (now.date_naive() + Duration::days(2), Shift::Night);
    let last = (now.date_naive() + Duration::days(4), Shift::Mid);
    let mut client = fx.client();
    let batch = exemption_batches::pg::create_batch(&mut client, &[mine.clone(), other.clone()], "all", "全厂", first, last, "放假", "测试", &now).expect("建批次");
    for device in [&mine, &other] {
        exemption_batches::pg::terminate(&mut client, batch.batch_id, Some(device.id), first, "提前开工", "测试", &now).expect("终止");
    }
    let seen = exemption_batches::pg::batch_overview(&mut client, &[mine.id], 10, 0).expect("概览");
    let codes: Vec<_> = seen[0].terminations.iter().filter_map(|t| t.device_code.clone()).collect();
    assert_eq!(codes, ["101-01"], "别的事业部的设备编号不能露出来");
}
