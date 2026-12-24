//! 后台进程 PostgreSQL 版的用例：常驻运行时几个导入执行者把收件箱导完（每个任务只领一次、不出重叠事件、定时线程同时在跑也不出错），
//! 一次跑完的冒烟入口，恢复数据期间整轮跳过，后台连接池不够时报错说明要调的变量。

use super::*;
use crate::ferry_import::pg::tests::{Package, copy_master, many_packages, pg_config, put};
use crate::pg::testing::TestDb;
use crate::tests::fixture;
use std::time::Instant;

fn count(client: &mut Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).unwrap().get(0)
}

/// 后台池开得够大（3 个导入 + 2 个照片 + 定时与续租）。
fn roomy_db(db: &TestDb) -> Db {
    Db::from_pools(db.app_pool(Duration::from_secs(5), 4), db.app_pool(Duration::from_secs(30), 12))
}

fn queue_idle(client: &mut Client) -> bool {
    count(client, "SELECT COUNT(*) FROM task_queue WHERE state IN ('pending','running')") == 0
}

#[test]
fn 常驻运行_三个导入执行者导完收件箱_每个任务只领一次_无重叠事件_定时线程同跑不出错() {
    let Some(test_db) = TestDb::create() else { return };
    let fx = fixture();
    copy_master(&fx, &test_db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let packages: Vec<Package> = many_packages(&fx);
    for package in &packages {
        put(&config, package);
    }
    let db = roomy_db(&test_db);
    let plan = WorkerPlan { import_workers: 3, photo_workers: 2, report_workers: 1, lease: Duration::from_secs(30) };
    check_pool(12, &plan).expect("池够用");
    let stop = Arc::new(AtomicBool::new(false));
    let started = Instant::now();
    let runner = {
        let (config, db, plan, stop) = (config.clone(), db.clone(), plan.clone(), stop.clone());
        std::thread::spawn(move || run(&config, &db, &plan, stop))
    };
    let mut client = test_db.app_client();
    let deadline = Instant::now() + Duration::from_secs(240);
    loop {
        let imported = count(&mut client, "SELECT COUNT(*) FROM ferry_imports");
        if imported == packages.len() as i64 && queue_idle(&mut client) {
            break;
        }
        assert!(Instant::now() < deadline, "四分钟内没导完：已登记 {imported} 个包");
        std::thread::sleep(Duration::from_millis(300));
    }
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    runner.join().expect("后台线程").expect("后台进程正常收场");

    let records = 6 * 14 * 3;
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM submissions"), records);
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"), records, "每条只入账一次");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE state='failed'"), 0, "没有失败的任务");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE attempts<>1"), 0, "每个任务只领一次");
    let photo_tasks = count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE kind='process_photo' AND state='done'");
    assert!(photo_tasks > 0, "照片车道处理了照片任务");
    let importers = count(&mut client, "SELECT COUNT(DISTINCT claimed_by) FROM task_queue WHERE kind='import_package'");
    eprintln!("[后台进程] {} 个包 {records} 条记录、{photo_tasks} 个照片任务：{:.2} 秒，{importers} 个导入执行者参与", packages.len(), elapsed.as_secs_f64());
    assert!(importers >= 2, "不止一个导入执行者领到任务");
    assert_eq!(
        count(&mut client, "SELECT COUNT(*) FROM (SELECT device_id, item_id FROM abnormal_events WHERE state='open' GROUP BY 1,2 HAVING COUNT(*)>1) x"),
        0,
        "同设备同项最多一个进行中的事件"
    );
}

#[test]
fn 跑一轮_收件导入照片都走一遍_恢复数据期间整轮跳过() {
    let Some(test_db) = TestDb::create() else { return };
    let fx = fixture();
    copy_master(&fx, &test_db);
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let packages = many_packages(&fx);
    for package in &packages[..4] {
        put(&config, package);
    }
    let db = test_db.db();
    let mut client = test_db.app_client();

    crate::restore::set_maintenance_flag(&config, "正在恢复数据（测试）").unwrap();
    run_once(&config, &db).unwrap();
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue"), 0, "恢复期间不收件");

    crate::restore::clear_maintenance_flag(&config);
    run_once(&config, &db).unwrap();
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_imports"), 4);
    assert!(queue_idle(&mut client), "两条车道都跑到空");
    assert_eq!(count(&mut client, "SELECT COUNT(*) FROM task_queue WHERE state='failed'"), 0);
}

#[test]
fn 后台池不够_启动报错说明要调的变量() {
    let plan = WorkerPlan { import_workers: 4, photo_workers: 2, report_workers: 1, lease: Duration::from_secs(300) };
    assert_eq!(connections_needed(4, 2, 1), 12);
    let error = check_pool(11, &plan).unwrap_err().to_string();
    assert!(error.contains("MAIN_PG_BACKGROUND_POOL") && error.contains("MAIN_REPORT_WORKERS"), "{error}");
    check_pool(12, &plan).unwrap();
    // 默认：导入 2 + 照片 2 + 报表 1 + 定时、续租与报到 5 = 10，默认池 10 够
    let defaults = WorkerPlan { import_workers: 2, photo_workers: 2, report_workers: 1, lease: Duration::from_secs(300) };
    check_pool(10, &defaults).unwrap();
}

#[test]
fn t64_任一线程意外退出_不等前面的线程_立刻报错() {
    let stop = Arc::new(AtomicBool::new(false));
    let endless = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
            }
        })
    };
    let gone = std::thread::spawn(|| {});
    let started = Instant::now();
    let error = supervise(vec![("一直在跑的".into(), endless), ("定时线程".into(), gone)], &stop, || {}).unwrap_err().to_string();
    assert!(error.contains("定时线程意外退出"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(5), "不等排在前面还在跑的线程");
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn t64_常驻运行时按时报到_一轮崩溃线程不倒() {
    let Some(test_db) = TestDb::create() else { return };
    let fx = fixture();
    let dir = tempfile::tempdir().unwrap();
    let config = pg_config(&fx, &dir);
    let pulse = Pulse::new("测试线程", Duration::ZERO);
    let (stop, mut rounds) = (AtomicBool::new(false), 0);
    every(&config, &stop, Duration::ZERO, &pulse, || {
        rounds += 1;
        if rounds == 3 {
            stop.store(true, Ordering::Relaxed);
        }
        panic!("第 {rounds} 轮崩溃")
    });
    assert_eq!(rounds, 3, "崩溃只算这一轮没做成，下一轮照常");
    // 真跑起来：很快报到，页面不再告警这个进程
    let db = roomy_db(&test_db);
    let plan = WorkerPlan { import_workers: 1, photo_workers: 1, report_workers: 1, lease: Duration::from_secs(30) };
    let stop = Arc::new(AtomicBool::new(false));
    let runner = {
        let (config, stop) = (config.clone(), stop.clone());
        std::thread::spawn(move || run(&config, &db, &plan, stop))
    };
    let mut client = test_db.app_client();
    let deadline = Instant::now() + Duration::from_secs(30);
    while count(&mut client, "SELECT COUNT(*) FROM background_processes") == 0 {
        assert!(Instant::now() < deadline, "30 秒内没报到");
        std::thread::sleep(Duration::from_millis(50));
    }
    stop.store(true, Ordering::Relaxed);
    runner.join().unwrap().unwrap();
    let alarms = crate::watchdog::alarms(&mut client).unwrap();
    assert!(!alarms.iter().any(|text| text.contains("main worker")), "{alarms:?}");
}
