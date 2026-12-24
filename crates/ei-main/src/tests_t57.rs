//! 工单 #57 验收用例（PostgreSQL）：名单导入确认提交中途被打断，批次不再卡在「提交中」。
//! 覆盖：
//!   - 收尾那一步出临时故障：后台按任务重试，同一件任务接着收尾，逐行结果齐全、不重复建档；
//!   - 逐行做到一半进程死了：同一件任务重做时跳过已落库的行，只做剩下的；
//!   - 任务已失败放弃、或升级前就卡住的旧批次：超过中断判定时长没有进展，有权的人再点确认即接续提交；
//!     没到时长再点，当场说明「正在提交」，不登记任务；
//!   - 同一件任务被两个执行者同时做（租约到期误判）：每行只落一次，提交留痕只有一条。
//!
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过）。

use crate::device_import::{SheetDevice, pg};
use crate::devices;
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_send, pg_visit};
use axum::http::StatusCode;
use chrono::NaiveDate;

const COOKIE: &str = "abcdefabcdefabcdef";

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
}

fn sheet(code: &str) -> SheetDevice {
    SheetDevice {
        code: code.into(),
        name: Some(format!("{code} 新设备")),
        division: "精密加工事业部".into(),
        team: None,
        category: Some("车床".into()),
        shift_plan: None,
        status: None,
        template_name: String::new(),
        profile: Default::default(),
    }
}

/// 存一批待确认的名单：codes 逐个新增（事业部为精密加工），返回批次号。
fn batch_of(client: &mut postgres::Client, codes: &[&str], today: NaiveDate) -> i64 {
    let parsed = codes.iter().enumerate().map(|(i, code)| (i + 3, code.to_string(), Ok(sheet(code)))).collect();
    let rows = pg::precheck(client, parsed, &|_| true, today).expect("预检");
    write_tx(client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "it_admin")).expect("存批次")
}

/// 装一个「下一次把批次改成已提交时报错一次」的故障点（迁移账号装触发器，模拟收尾时断网、库重启之类的临时故障）。
fn fail_next_finish(test_db: &TestDb) {
    test_db
        .migrator_client()
        .batch_execute(
            "CREATE SEQUENCE t57_fail_once;
             CREATE OR REPLACE FUNCTION t57_fail_finish() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
             BEGIN
                 -- 序列取号不随事务回滚：只有第一次收尾报错
                 IF NEW.state = 'committed' AND nextval('t57_fail_once') = 1 THEN
                     RAISE EXCEPTION '模拟收尾时的临时故障' USING ERRCODE = '08006';
                 END IF;
                 RETURN NEW;
             END $$;
             DROP TRIGGER IF EXISTS t57_fail_finish ON device_import_batches;
             CREATE TRIGGER t57_fail_finish BEFORE UPDATE ON device_import_batches FOR EACH ROW EXECUTE FUNCTION t57_fail_finish();",
        )
        .expect("装故障点");
}

/// 让退避中的任务马上可领（不等重试间隔）。
fn retry_now(fx: &PgFixture) {
    fx.exec("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z' WHERE state='pending'");
}

fn batch_state(client: &mut postgres::Client, batch: i64) -> String {
    pg::load_batch(client, batch).unwrap().unwrap().0
}

#[test]
fn t57_收尾出临时故障_后台重试时同一件任务接着收尾_不卡在提交中() {
    let Some(fx) = pg_fixture() else { return };
    let today = ei_core::calendar::factory_now().date_naive();
    let batch = batch_of(&mut fx.client(), &["ZD-001", "ZD-002"], today);
    fail_next_finish(&fx.test_db);
    let form = format!("csrf_token={COOKIE}");
    let (status, location, _) = pg_send(&fx, Some("it_admin"), "POST", &format!("/devices/import/{batch}/commit"), Some(&form), Some(COOKIE));
    assert_eq!(status, StatusCode::SEE_OTHER);
    fx.run_worker();
    // 第一次收尾失败：两行都已落库，批次暂停在提交中，任务排队重试（不是拒做）
    assert_eq!(batch_state(&mut fx.client(), batch), pg::STATE_COMMITTING);
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='report_roster_confirm' AND state='pending'"), 1, "临时故障要重试");
    retry_now(&fx);
    fx.run_worker();
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", location.as_deref().unwrap(), None, None);
    let start = page.find("<div class=\"wrap\"").unwrap_or(0);
    assert!(page.contains("已提交：成功 2 行，失败 0 行"), "{}", page[start..].chars().take(1500).collect::<String>());
    assert_eq!(batch_state(&mut fx.client(), batch), pg::STATE_COMMITTED);
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code IN ('ZD-001','ZD-002')"), 2, "不重复建档");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='新增设备' AND detail LIKE 'ZD-%'"), 2);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设备名单导入提交'"), 1);
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert!(page.contains("提交结果（逐行）") && page.contains("ZD-002") && !page.contains("正在后台提交"));
}

#[test]
fn t57_逐行做到一半进程死了_同一件任务重做只做剩下的行() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let batch = batch_of(&mut client, &["ZD-101", "ZD-102", "ZD-103"], today);
    // 第一次：做完第 1 行后「进程死了」（故障点只在测试里生效）
    pg::fail_after_rows_for_test(Some(1));
    let first = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 7");
    pg::fail_after_rows_for_test(None);
    assert!(first.is_err());
    assert_eq!(batch_state(&mut client, batch), pg::STATE_COMMITTING);
    let done: i64 = client.query_one("SELECT count(*) FROM device_import_row_results WHERE batch_id=$1", &[&batch]).unwrap().get(0);
    assert_eq!(done, 1, "第 1 行与它的结果同一事务落库");
    // 同一件任务重做：不等中断判定时长，直接接着做，第 1 行不重做
    let results = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 7").expect("接着做");
    assert_eq!(results.iter().map(|r| (r.1.as_str(), r.2)).collect::<Vec<_>>(), vec![("ZD-101", true), ("ZD-102", true), ("ZD-103", true)]);
    assert_eq!(batch_state(&mut client, batch), pg::STATE_COMMITTED);
    let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT count(*) FROM devices WHERE code LIKE 'ZD-1%'"), 3);
    assert_eq!(count(&mut client, "SELECT count(*) FROM audit_log WHERE action='新增设备' AND detail LIKE 'ZD-1%'"), 3, "第 1 行没有重做");
    // 已提交后再来：拒绝，不再写
    let again = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 8").unwrap_err();
    assert!(pg::is_refusal(&again) && again.to_string().contains("已提交过"), "{again}");
}

#[test]
fn t57_任务已放弃或旧批次卡住_超过判定时长再点确认即接续_没到时长当场说明() {
    let Some(fx) = pg_fixture() else { return };
    let today = ei_core::calendar::factory_now().date_naive();
    let mut client = fx.client();
    let batch = batch_of(&mut client, &["ZD-201", "ZD-202"], today);
    // 一件任务做了第 1 行后就再没回来（重试用完放弃了）
    pg::fail_after_rows_for_test(Some(1));
    assert!(pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 900").is_err());
    pg::fail_after_rows_for_test(None);
    let form = format!("csrf_token={COOKIE}");
    let path = format!("/devices/import/{batch}/commit");
    // 刚中断：别的执行方不能抢，页面当场说明正在提交、已处理几行，不登记任务
    let (status, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(COOKIE));
    assert!(status == StatusCode::OK && body.contains("正在提交") && body.contains("已处理 1/2 行"), "{}", body.chars().take(600).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM report_jobs"), 0);
    let direct = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 901").unwrap_err();
    assert!(pg::is_refusal(&direct) && direct.to_string().contains("正在提交"), "{direct}");
    // 超过判定时长没有进展：批次页给「继续提交」，点了登记任务，后台接着做完
    fx.exec(&format!("UPDATE device_import_batches SET commit_heartbeat_at='2000-01-01T00:00:00.000Z' WHERE id={batch}"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert!(page.contains("继续提交") && page.contains("已处理 1/2 行"), "{}", page.chars().take(800).collect::<String>());
    let (status, location, _) = pg_send(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(COOKIE));
    assert_eq!(status, StatusCode::SEE_OTHER);
    fx.run_worker();
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", location.as_deref().unwrap(), None, None);
    assert!(page.contains("已提交：成功 2 行，失败 0 行"), "{}", page.chars().take(800).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code IN ('ZD-201','ZD-202')"), 2);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设备名单导入接续提交'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设备名单导入提交'"), 1);
}

#[test]
fn t57_升级前就卡住的旧批次_接续时已建的档案认作本批已新增_不报编号冲突() {
    let Some(test_db) = TestDb::create() else { return };
    let mut client = test_db.app_client();
    let today = day("2026-12-01");
    let batch = batch_of(&mut client, &["ZD-301", "ZD-302"], today);
    // 照升级前的写法造一个卡住的批次：认领了、第 1 行建了档，没有逐行结果，也没有认领方与进展时刻
    client
        .execute(
            "UPDATE device_import_batches SET state='committing', committed_by='it_admin', committed_at='2000-01-01 00:00:00' WHERE id=$1",
            &[&batch],
        )
        .unwrap();
    let mut first = devices::NewDevice {
        code: "ZD-301".into(),
        name: "ZD-301 新设备".into(),
        division: "精密加工事业部".into(),
        team: String::new(),
        category: "车床".into(),
        template_id: None,
        shift_plan: None,
        status: None,
    };
    write_tx(&mut client, "旧写法建的第 1 行", |tx| devices::pg::create_device(tx, &first, "it_admin", today)).unwrap();
    let results = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 1").expect("旧批次接续");
    assert_eq!(results.iter().map(|r| (r.1.as_str(), r.2)).collect::<Vec<_>>(), vec![("ZD-301", true), ("ZD-302", true)]);
    assert!(results[0].3.contains("中断前已新增"), "{:?}", results[0]);
    let count: i64 = client.query_one("SELECT count(*) FROM devices WHERE code LIKE 'ZD-3%'", &[]).unwrap().get(0);
    assert_eq!(count, 2, "不建两份");
    // 档案内容和本行对不上（像是别人建的）：照旧报失败，请人核对
    let batch = batch_of(&mut client, &["ZD-303"], today);
    client.execute("UPDATE device_import_batches SET state='committing', committed_by='it_admin', committed_at='2000-01-01 00:00:00' WHERE id=$1", &[&batch]).unwrap();
    first.code = "ZD-303".into();
    first.name = "别人起的名".into();
    write_tx(&mut client, "别人建的", |tx| devices::pg::create_device(tx, &first, "别人", today)).unwrap();
    let results = pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, today, "报表任务 2").expect("旧批次接续");
    assert!(!results[0].2 && results[0].3.contains("已被他人新增"), "{:?}", results[0]);
}

#[test]
fn t57_同一件任务两个执行者同时做_每行只落一次_提交留痕一条() {
    use std::sync::{Arc, Barrier};
    let Some(test_db) = TestDb::create() else { return };
    let today = day("2026-12-01");
    let codes: Vec<String> = (1..=30).map(|i| format!("ZD-4{i:02}")).collect();
    let refs: Vec<&str> = codes.iter().map(String::as_str).collect();
    let batch = batch_of(&mut test_db.app_client(), &refs, today);
    let pool = Arc::new(test_db.app_pool(std::time::Duration::from_secs(5), 4));
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (pool, barrier) = (pool.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut client = pool.get().unwrap();
                barrier.wait();
                pg::commit_batch_as(&mut client, batch, "it_admin", true, &|_| true, day("2026-12-01"), "报表任务 55").map_err(|e| e.to_string())
            })
        })
        .collect();
    let outcomes: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for outcome in &outcomes {
        let results = outcome.as_ref().expect("两个都以批次已提交收场");
        assert_eq!(results.len(), 30);
        assert!(results.iter().all(|r| r.2), "{results:?}");
    }
    let mut client = test_db.app_client();
    let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
    assert_eq!(count(&mut client, "SELECT count(*) FROM devices WHERE code LIKE 'ZD-4%'"), 30);
    assert_eq!(count(&mut client, "SELECT count(*) FROM audit_log WHERE action='新增设备' AND detail LIKE 'ZD-4%'"), 30);
    assert_eq!(count(&mut client, "SELECT count(*) FROM audit_log WHERE action='设备名单导入提交'"), 1);
}
