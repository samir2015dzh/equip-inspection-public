//! #46 数据库健康检查的测试：监控账号最小权限、长事务、等锁、死锁计数提示、配置基线与 equip.conf 一致、支持期。
//! 要连库的用例照 #41 夹具口径：没设 EI_TEST_PG_URL 时跳过（CI 设 EI_REQUIRE_PG=1，不许跳过）。

use super::health::{BASELINE, Level, Monitor, Thresholds, baseline_drift, support_end, version_item};
use super::testing::TestDb;
use chrono::NaiveDate;
use postgres::NoTls;
use std::time::{Duration, Instant};

/// 给测试库配一个监控账号（只有 pg_monitor 与 CONNECT，同 bootstrap.sql 口径），随结构体释放删掉。
struct MonitorRole {
    admin: postgres::Config,
    role: String,
    config: postgres::Config,
}

impl MonitorRole {
    fn create(db: &TestDb) -> MonitorRole {
        let admin: postgres::Config = std::env::var("EI_TEST_PG_URL").expect("有测试库才会走到这里").parse().expect("连接串");
        let role = format!("{}_mon", db.name());
        let mut client = admin.connect(NoTls).expect("管理连接");
        client
            .batch_execute(&format!(
                "CREATE ROLE {role} LOGIN PASSWORD 'pw_monitor';
                 GRANT pg_monitor TO {role};
                 GRANT CONNECT ON DATABASE {} TO {role};
                 ALTER ROLE {role} SET default_transaction_read_only = on;",
                db.name()
            ))
            .expect("建监控账号");
        let mut config = db.app.clone();
        config.user(&role).password("pw_monitor");
        MonitorRole { admin, role, config }
    }

    fn monitor(&self) -> Monitor {
        Monitor::new(&self.config, None)
    }
}

impl Drop for MonitorRole {
    fn drop(&mut self) {
        if let Ok(mut client) = self.admin.connect(NoTls) {
            // 库上的 CONNECT 授权是集群共享对象上的权限，DROP OWNED 一并收回，之后才能删账号
            let _ = client.batch_execute(&format!("DROP OWNED BY {0}; DROP ROLE IF EXISTS {0};", self.role));
        }
    }
}

/// 反复检查直到条件成立（统计数据是异步刷到共享内存的），最多等 10 秒。
fn wait_report(monitor: &Monitor, what: &str, done: impl Fn(&super::health::HealthReport) -> bool) -> super::health::HealthReport {
    let started = Instant::now();
    loop {
        let report = monitor.report();
        if done(&report) {
            return report;
        }
        assert!(started.elapsed() < Duration::from_secs(10), "等不到{what}：{}", report.to_text());
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn 监控账号读不到业务表_看得到应用连接在跑的语句() {
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let mut monitor_client = role.config.connect(NoTls).expect("监控账号连库");
    let error = monitor_client.query("SELECT count(*) FROM devices", &[]).expect_err("监控账号不该读到业务表");
    assert_eq!(error.code(), Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE), "{error}");
    let error = monitor_client.batch_execute("CREATE TABLE fingerprints.x(id int)").expect_err("监控账号不能建表");
    assert!(error.code().is_some(), "{error}");

    let mut app = db.app_client();
    let mut tx = app.transaction().expect("开事务");
    tx.query("SELECT 'health-probe-statement'::text", &[]).expect("查询");
    let rows = monitor_client
        .query("SELECT query FROM pg_stat_activity WHERE usename = $1 AND query LIKE '%health-probe-statement%'", &[&db.app_role])
        .expect("看会话");
    assert_eq!(rows.len(), 1, "监控账号（pg_monitor）应看得到应用账号会话的语句");
    tx.rollback().expect("回滚");

    // 一次完整检查：除了配置基线（测试库是默认配置）之外不该有查询失败
    let report = role.monitor().report();
    for item in &report.items {
        assert!(!item.value.starts_with("查询失败"), "{} 查询失败：{}", item.name, item.value);
    }
    assert_eq!(report.item("deadlocks").expect("死锁项").level, Level::Ok, "{}", report.to_text());
}

#[test]
fn 事务开着超过一秒_运维项提示并列出连接名与语句() {
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let monitor = role.monitor();
    assert_eq!(monitor.report().item("long_transactions").expect("长事务项").level, Level::Ok);

    let mut config = db.app.clone();
    config.application_name("equip-main-web");
    let mut app = config.connect(NoTls).expect("应用连接");
    let mut tx = app.transaction().expect("开事务");
    tx.query("SELECT 'long-tx-probe'::text", &[]).expect("查询");
    std::thread::sleep(Duration::from_millis(1300));
    let report = monitor.report();
    let item = report.item("long_transactions").expect("长事务项");
    assert_eq!(item.level, Level::Warn, "{}", report.to_text());
    let session = report.long_transactions.iter().find(|s| s.query.contains("long-tx-probe")).expect("列出这条长事务");
    assert_eq!(session.application, "equip-main-web");
    assert!(session.seconds >= 1.0);
    assert!(!item.hint.is_empty());

    // 门槛调小验证「异常」档
    let strict = role.monitor().with_thresholds(Thresholds { long_transaction_bad: Duration::from_secs(1), ..Thresholds::default() });
    assert_eq!(strict.report().item("long_transactions").expect("长事务项").level, Level::Bad);
    tx.rollback().expect("回滚");
    assert_eq!(monitor.report().item("long_transactions").expect("长事务项").level, Level::Ok);
}

/// 备份把整库放在一个快照事务里导出，库大了要好几分钟：巡检照样列出来，但只算「注意」，不能每晚误报「异常」。
#[test]
fn 备份自己的长事务只标注意_不报异常() {
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let strict = role.monitor().with_thresholds(Thresholds { long_transaction_bad: Duration::from_secs(1), ..Thresholds::default() });
    let session = crate::pg::SessionSettings {
        application_name: "background".into(),
        lock_timeout: Duration::from_secs(30),
        idle_in_transaction: Duration::from_secs(60),
        statement_timeout: None,
    };
    let pg = crate::pg::PgConfig {
        app: db.app.clone(),
        migrator: None,
        app_role: db.app_role.clone(),
        web_pool_size: 1,
        background_pool_size: 1,
        web: session.clone(),
        background: session,
    };
    // 用备份进程自己的连接函数：连接名改了而巡检没跟着改，这条会挂
    let mut dumping = crate::backup::pg::connect(&pg.app, &pg, "dump").expect("备份进程的连接");
    let mut tx = dumping.transaction().expect("开事务");
    tx.query("SELECT 1", &[]).expect("查询");
    std::thread::sleep(Duration::from_millis(1300));
    let report = strict.report();
    assert_eq!(report.item("long_transactions").expect("长事务项").level, Level::Warn, "{}", report.to_text());
    assert_eq!(report.long_transactions.len(), 1);
    tx.rollback().expect("回滚");
}

#[test]
fn 等锁_列出谁被谁挡住() {
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let monitor = role.monitor();

    let mut holder = db.app_client();
    let mut tx = holder.transaction().expect("开事务");
    tx.query("SELECT pg_advisory_xact_lock(46)", &[]).expect("拿锁");
    let holder_pid: i32 = tx.query_one("SELECT pg_backend_pid()", &[]).expect("进程号").get(0);

    let app = db.app.clone();
    let waiter = std::thread::spawn(move || {
        let mut client = app.connect(NoTls).expect("应用连接");
        client.query("SELECT pg_advisory_xact_lock(46)", &[]).expect("等到锁");
    });
    let report = wait_report(&monitor, "等锁会话", |r| !r.lock_waits.is_empty());
    assert_eq!(report.item("lock_waits").expect("等锁项").level, Level::Warn, "{}", report.to_text());
    assert_eq!(report.lock_waits[0].blocked_by, vec![holder_pid], "应指出挡住它的进程号");

    let strict = role.monitor().with_thresholds(Thresholds { lock_wait_bad: Duration::from_millis(1), ..Thresholds::default() });
    assert_eq!(strict.report().item("lock_waits").expect("等锁项").level, Level::Bad);
    tx.commit().expect("放锁");
    waiter.join().expect("等锁线程");
    assert!(monitor.report().lock_waits.is_empty());
}

#[test]
fn 人为制造死锁_运维项标异常并提示看日志() {
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let monitor = role.monitor();
    let first = monitor.report();
    assert_eq!(first.item("deadlocks").expect("死锁项").level, Level::Ok, "{}", first.to_text());

    // 两个连接交叉拿两把锁：库在 deadlock_timeout（默认 1 秒）后判死锁，牺牲其中一个
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let spawn = |first_key: i64, second_key: i64| {
        let app = db.app.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || -> Option<postgres::Error> {
            let mut client = app.connect(NoTls).expect("应用连接");
            let mut tx = client.transaction().expect("开事务");
            tx.query("SELECT pg_advisory_xact_lock($1)", &[&first_key]).expect("第一把锁");
            barrier.wait();
            let result = tx.query("SELECT pg_advisory_xact_lock($1)", &[&second_key]);
            match result {
                Ok(_) => {
                    tx.commit().expect("提交");
                    None
                }
                // 连接随线程结束关闭，关闭时把统计刷进共享内存
                Err(error) => Some(error),
            }
        })
    };
    let a = spawn(1, 2);
    let b = spawn(2, 1);
    let errors: Vec<_> = [a.join().expect("线程 a"), b.join().expect("线程 b")].into_iter().flatten().collect();
    assert_eq!(errors.len(), 1, "应恰好牺牲一个");
    assert_eq!(errors[0].code(), Some(&postgres::error::SqlState::T_R_DEADLOCK_DETECTED));

    let report = wait_report(&monitor, "死锁计数增加", |r| r.item("deadlocks").map(|i| i.level) == Some(Level::Bad));
    let item = report.item("deadlocks").expect("死锁项");
    assert!(item.value.contains("新增 1 次"), "{}", item.value);
    assert!(item.hint.contains("deadlock detected"), "提示看库日志：{}", item.hint);
    assert_eq!(report.overall, Level::Bad);

    // 另起的监控句柄（如命令行巡检）没有基线：累计值大于 0 只标「注意」
    let fresh = role.monitor().report();
    assert_eq!(fresh.item("deadlocks").expect("死锁项").level, Level::Warn, "{}", fresh.to_text());
}

#[test]
fn 连不上库_报告只给连接异常不报错() {
    let config: postgres::Config = "postgres://nobody:x@127.0.0.1:1/equip".parse().expect("连接串");
    let report = Monitor::new(&config, None).report();
    assert_eq!(report.overall, Level::Bad);
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].key, "connect");
}

#[test]
fn 运维页核对的基线与_equip_conf_一致() {
    let conf = include_str!("../../../../deploy/postgres/conf/equip.conf");
    let settings: Vec<(String, String)> = conf
        .lines()
        .filter_map(|line| {
            let line = line.split('#').next()?.trim();
            let (name, value) = line.split_once('=')?;
            Some((name.trim().to_string(), value.trim().trim_matches('\'').to_string()))
        })
        .collect();
    assert!(baseline_drift(&settings).is_empty(), "health.rs 的 BASELINE 与 equip.conf 对不上：{:?}", baseline_drift(&settings));
    for line in conf.lines().filter(|l| l.contains("运维页核对：") || l.ends_with("# 运维页核对")) {
        let name = line.split('=').next().expect("设置名").trim();
        assert!(BASELINE.iter().any(|(n, _)| *n == name), "equip.conf 标了运维页核对的 {name} 不在 BASELINE 里");
    }
}

#[test]
fn 配置走样能查出来() {
    let actual = vec![
        ("wal_level".to_string(), "replica".to_string()),
        ("archive_mode".to_string(), "off".to_string()),
        ("shared_preload_libraries".to_string(), "auto_explain, pg_stat_statements".to_string()),
    ];
    let drift = baseline_drift(&actual);
    let names: Vec<&str> = drift.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"archive_mode"));
    assert!(!names.contains(&"wal_level"));
    assert!(!names.contains(&"shared_preload_libraries"), "按包含比");
    assert!(names.contains(&"log_lock_waits"), "缺的项算走样");
}

#[test]
fn 大版本支持期_临近与过期分档() {
    let t = Thresholds::default();
    assert_eq!(support_end(18), NaiveDate::from_ymd_opt(2030, 11, 14));
    let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).expect("日期");
    assert_eq!(version_item(18, "18.7", day(2026, 12, 13), &t).level, Level::Ok);
    assert_eq!(version_item(16, "16.16", day(2028, 3, 1), &t).level, Level::Warn);
    assert_eq!(version_item(16, "16.16", day(2028, 12, 1), &t).level, Level::Bad);
    assert_eq!(version_item(30, "30.1", day(2026, 12, 13), &t).level, Level::Warn);
}

// ---- 运维页 /db-health ----

async fn get_page(state: crate::AppState, user: &str) -> (axum::http::StatusCode, String) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .uri("/db-health")
        .header("Remote-User", user)
        .header("X-Auth-Gateway-Secret", crate::tests::GATEWAY_SECRET)
        .body(axum::body::Body::empty())
        .expect("请求");
    let response = crate::router(state).oneshot(request).await.expect("应答");
    let status = response.status();
    (status, crate::web::body_text(response).await)
}

#[test]
fn 运维页_未配置监控连接时提示怎么配_无权限的看不到() {
    // 页面要主库（#43 起网页只走 PostgreSQL）：库句柄留在测试线程上，页面请求单独起运行时
    let Some(fx) = crate::tests_pgweb::pg_fixture() else { return };
    let state = fx.state().with_db_monitor(None);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    let (status, body) = runtime.block_on(get_page(state.clone(), "it_admin"));
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(body.contains("MAIN_PG_MONITOR_URL"), "{body}");
    let (status, _) = runtime.block_on(get_page(state.clone(), "staff_jj"));
    assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "事业部设备员没有 view_queue，一律 404");
    let (_, home) = runtime.block_on(get_page(state, "dept_lead"));
    drop(runtime);
    assert!(home.contains("href=\"/db-health\""), "设备部门导航里有入口");
}

#[test]
fn 运维页_人为制造长事务_页面显示并提示() {
    // 同步驱动不能在 tokio 线程上用：库连接在普通线程里开，页面请求单独起运行时（页面内部照常走阻塞线程池）
    let Some(db) = TestDb::create() else { return };
    let role = MonitorRole::create(&db);
    let Some(fx) = crate::tests_pgweb::pg_fixture() else { return };
    // 句柄在测试线程上留一份：池里的连接最后在这里关。同步驱动的连接在 tokio 线程上释放会 panic，
    // 正式运行时路由一直持有状态，不会在异步线程上释放最后一份（#43 把 Db 放进状态时同样注意）
    let monitor = role.monitor();
    let state = fx.state().with_db_monitor(Some(monitor.clone()));

    let mut config = db.app.clone();
    config.application_name("equip-main-background");
    let mut app = config.connect(NoTls).expect("应用连接");
    let mut tx = app.transaction().expect("开事务");
    tx.query("SELECT 'page-long-tx-probe'::text", &[]).expect("查询");
    std::thread::sleep(Duration::from_millis(1300));
    let runtime = tokio::runtime::Runtime::new().expect("运行时");
    let (status, body) = runtime.block_on(get_page(state, "it_admin"));
    drop(runtime);
    tx.rollback().expect("回滚");
    drop(monitor);
    assert_eq!(status, axum::http::StatusCode::OK);
    assert!(body.contains("数据库健康"), "{body}");
    assert!(body.contains("超过 1 秒的事务"));
    assert!(body.contains("page-long-tx-probe"), "列出长事务的语句：{body}");
    assert!(body.contains("equip-main-background"));
    assert!(body.contains("写事务应在 200 ms 内"), "给出处置提示");
}
