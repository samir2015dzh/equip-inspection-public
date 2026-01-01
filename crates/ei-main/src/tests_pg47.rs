//! #47 切换前验收：同一份规模数据上的「并发混合负载 + 网页写等锁对照 + 恢复、搬数与回切演练」。
//!
//! 流程（与切换手册 docs/cutover-postgres.md 同一顺序）：
//!   1. 旧库：SQLite 版造规模数据（tests_scale::build_scale_data，全部虚构），收拾造数留下的重叠异常事件，停机备份（切换前备份）；
//!   2. 搬数：migrate_to_pg::run 搬进 PostgreSQL 并逐表校验（计时）；
//!   3. 网页写等锁对照（#34 验收第 3 项、#13 测法）：摆渡包导入、漏检冻结、汇总包生成三个场景，
//!      SQLite 版在旧库拷贝上跑、探针每 20 ms 抢一次全库写锁；PostgreSQL 版在新库上跑、探针每 20 ms 锁一台设备（网页写操作的第一步），
//!      分「同设备」（场景正在写的设备）与「其他设备」两路；
//!   4. 新版备份（#44，计时），作恢复演练的备份点；
//!   5. 并发混合负载（报告第五节口径）：后台进程（多个导入、照片执行者 + 报表执行者 + 定时、轮换、汇总包线程）照常跑，
//!      另有摆渡包投递（含重复包、带铭牌照与故障照、作废令牌被拦截）、十路网页写（复核、确认恢复、后台更正）、
//!      两人同时放行或作废同一条拦截记录、模板加项删项发布（删项有未关闭事件时先关事件）、批量免检生成与提前终止、漏检冻结、
//!      设备报废与恢复、汇总包重出，全部同时跑满设定时长；
//!   6. 收尾核对：死锁增量（pg_stat_database.deadlocks）、重试与重试用尽、单次写事务最长与超过 20 ms 的按类别清单、
//!      不变量（同设备同项进行中事件不重复、事件时段不重叠、报废设备无进行中事件、每个包只登记一次、每条记录只入账一次、
//!      拦截记录只放行一次且留痕一条、新登记照片文件都在、队列跑空）、网页写响应时间；
//!   7. 演练：列回切清单 → 新版恢复到第 4 步的备份点并重放摆渡归档（#44）→ 旧版恢复切换前备份并重放 → 逐条核对回切清单（#45）。
//! #36 到期清理还没落地，负载里没有它；#32 统一真机验收清单还没派发，不在本程序范围（交付记录里说明）。
//!
//! 两个入口：
//!   - `切换前验收_小规模`：20 台 × 30 天 × 20 秒，随 CI 跑（没配 EI_TEST_PG_URL 时跳过），保证这套程序本身一直能跑通、不变量成立；
//!   - `切换前验收_规模实测`：默认 300 台 × 365 天 × 600 秒，手动跑（务必 release），交付记录引用它的输出：
//!       EI_TEST_PG_URL=… cargo test --release -p ei-main 切换前验收_规模实测 -- --ignored --nocapture
//!     规模可用 EI_PG47_DEVICES、EI_PG47_DAYS、EI_PG47_SECONDS 调；导入、照片执行者数 EI_PG47_IMPORT_WORKERS、EI_PG47_PHOTO_WORKERS（默认各 3）。

use crate::devices::Device;
use crate::pg::{Db, PgConfig, SessionSettings, lock_device, write_tx};
use crate::template_drafts::{DraftItem, PublishOutcome};
use crate::tests::{Fixture, GATEWAY_SECRET, fixture, submission};
use crate::tests_scale::{Probe, ms, with_probe};
use crate::worker::IMPORT_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, Task, process_available};
use crate::{MainConfig, devices, events, templates_store};
use axum::body::Body;
use axum::http::Request;
use chrono::{Duration as Days, NaiveDate};
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, factory_now, moment_text, shift_times};
use ei_core::contract::{PhotoBlob, Record, ResultEntry, SubmissionRecord};
use postgres::Client;
use rand::Rng;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const CSRF: &str = "abcdefabcdefabcdef";
/// 负载里模板加删的那一项（虚构）。
const EXTRA_ITEM: &str = "压测附加项";
const ACTOR: &str = "压测";

fn env_number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// 一次验收的规模。
struct Scale {
    devices: usize,
    days: usize,
    fault_photos: usize,
    seconds: u64,
    import_workers: usize,
    photo_workers: usize,
    web_threads: usize,
    /// 两个包之间的间隔
    package_every: Duration,
    /// 规模实测才装告警计数（全局日志订阅，CI 里与别的用例同进程不装）
    count_warnings: bool,
}

#[test]
fn 切换前验收_小规模() {
    run_acceptance(Scale {
        devices: 20,
        days: 30,
        fault_photos: 20,
        seconds: 20,
        import_workers: 2,
        photo_workers: 2,
        web_threads: 4,
        package_every: Duration::from_millis(400),
        count_warnings: false,
    });
}

#[test]
#[ignore = "规模实测，手动运行（release）：cargo test --release -p ei-main 切换前验收_规模实测 -- --ignored --nocapture"]
fn 切换前验收_规模实测() {
    run_acceptance(Scale {
        devices: env_number("EI_PG47_DEVICES", 300),
        days: env_number("EI_PG47_DAYS", 365),
        fault_photos: 2000,
        seconds: env_number("EI_PG47_SECONDS", 600) as u64,
        import_workers: env_number("EI_PG47_IMPORT_WORKERS", 3),
        photo_workers: env_number("EI_PG47_PHOTO_WORKERS", 3),
        web_threads: 10,
        package_every: Duration::from_millis(env_number("EI_PG47_PACKAGE_MS", 800) as u64),
        count_warnings: true,
    });
}

// ---------------------------------------------------------------------------------------------
// 总流程
// ---------------------------------------------------------------------------------------------

fn run_acceptance(scale: Scale) {
    let Some(test_db) = crate::pg::testing::TestDb::create() else { return };
    let warnings = scale.count_warnings.then(WarnCounter::install).flatten();
    let mut timings: Vec<(String, Duration)> = Vec::new();
    let mut timed = |label: &str, started: Instant| {
        let elapsed = started.elapsed();
        println!("[计时] {label}：{:.1} 秒", elapsed.as_secs_f64());
        timings.push((label.to_string(), elapsed));
    };

    // ① 旧库：造数、收拾、停机备份
    let fx = fixture();
    let started = Instant::now();
    crate::tests_scale::build_scale_data(&fx, scale.devices, scale.days, scale.fault_photos);
    tidy_scale_events(&fx);
    fx.connection.execute_batch("DROP TABLE scale_probe; PRAGMA wal_checkpoint(TRUNCATE);").expect("收尾");
    drop(crate::store::open_fingerprints(&fx.config).expect("指纹库"));
    timed("旧库造数（虚构）", started);
    let size = std::fs::metadata(fx.config.data_dir.join("main.db")).map(|m| m.len()).unwrap_or(0);
    println!("旧库 main.db {:.1} MB", size as f64 / 1e6);

    let started = Instant::now();
    let sqlite_backup = crate::backup::create_backup(&fx.config, crate::backup::TRIGGER_MANUAL, ACTOR, false, &[]).expect("旧版备份");
    assert!(sqlite_backup.ok, "旧版切换前备份：{}", sqlite_backup.summary);
    timed("旧版停机备份（切换前备份）", started);

    // 旧库拷贝：SQLite 版的等锁对照在拷贝上跑，旧库本身留着回切
    let sqlite_copy = tempfile::tempdir().expect("旧库拷贝目录");
    let copy_config = copy_sqlite(&fx.config, sqlite_copy.path());

    // ② 搬数
    let started = Instant::now();
    let options = crate::migrate_to_pg::Options { sqlite_dir: fx.config.data_dir.clone(), workers: crate::migrate_to_pg::DEFAULT_WORKERS, dry_run: false };
    let report = crate::migrate_to_pg::run(&test_db.migrator, &options).expect("搬数");
    assert!(report.verified_at.is_some(), "搬数校验通过");
    timed("搬数并逐表校验", started);

    let pg = production_pg_config(&test_db, &scale);
    let db = Db::connect(&pg).expect("连接池");
    let config = fx.config.clone(); // 新版与旧版同一个数据目录（照片、摆渡收件箱、归档），同正式切换

    // ③ 网页写等锁对照
    let comparison = lock_wait_comparison(&fx, &copy_config, &config, &db);

    let held_devices = reissue_for_held(&db);

    // ④ 新版备份（恢复演练的备份点）
    let side = crate::main_side::PgMainSide { config: &config, pg: &pg };
    let backup = crate::backup::pg::PgBackup { config: &config, pg: &pg, side: &side };
    let started = Instant::now();
    let pg_backup = backup.create_backup(crate::backup::TRIGGER_MANUAL, ACTOR, false, &[]).expect("新版备份");
    assert!(pg_backup.ok, "新版备份：{}", pg_backup.summary);
    timed("新版备份（#44）", started);

    // ⑤ 并发混合负载
    let mut client = test_db.app_client();
    let baseline = Baseline::take(&mut client);
    let load = mixed_load(&config, &db, &pg, &scale, held_devices);

    // ⑥ 收尾核对
    let started = Instant::now();
    drain(&config, &db);
    timed("负载停止后把队列跑空", started);
    let after = Baseline::take(&mut client);
    let outcomes: Vec<(String, String, i64)> = client
        .query(
            "SELECT result, left(regexp_replace(detail, '[0-9A-Za-z-]{6,}', '…', 'g'), 50) AS d, COUNT(*) FROM ferry_records WHERE id > $1 GROUP BY 1, 2 ORDER BY 3 DESC LIMIT 12",
            &[&baseline.max_ferry_record],
        )
        .expect("逐条结果")
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    let checks = invariants(&config, &mut client, &baseline);

    // ⑦ 演练
    let list_dir = tempfile::tempdir().expect("清单目录");
    let list_file = list_dir.path().join("rollback-list.txt");
    let started = Instant::now();
    let rollback = crate::migrate_to_pg::rollback::build_list(&mut test_db.migrator_client()).expect("回切清单");
    rollback.write(&list_file).expect("写回切清单");
    timed("列回切清单", started);
    println!("{}", rollback.to_text(&list_file));

    let imported_before_restore = imported_uuids(&mut client);
    let started = Instant::now();
    let restored = crate::restore::pg::restore_backup(&backup, &pg_backup.backup_id, ACTOR, None).expect("新版恢复");
    timed("新版恢复到负载前备份点并重放摆渡归档（#44）", started);
    println!(
        "新版恢复：{}；对账应补回 {} 条，补不回 {} 条；重放 {:?}",
        restored.summary,
        restored.expected,
        restored.missing.len(),
        restored.replay
    );
    let mut client = test_db.app_client();
    let imported_after_restore = imported_uuids(&mut client);
    // 备份点之后人工放行的拦截记录，重放时按原样回到拦截区（恢复说明里写明要重新处理），不算丢
    let re_held: BTreeSet<String> =
        client.query("SELECT submission_uuid FROM held_records WHERE state='pending'", &[]).expect("拦截区").iter().map(|r| r.get(0)).collect();
    let back_to_held: Vec<&String> = imported_before_restore.difference(&imported_after_restore).filter(|u| re_held.contains(*u)).collect();
    let lost: Vec<&String> = imported_before_restore.difference(&imported_after_restore).filter(|u| !re_held.contains(*u)).collect();

    let started = Instant::now();
    let sqlite_restored = crate::restore::restore_backup(&fx.config, &sqlite_backup.backup_id, ACTOR, None).expect("旧版恢复");
    timed("旧版恢复切换前备份并重放摆渡归档（回切）", started);
    println!("旧版恢复：{}", sqlite_restored.summary);
    let started = Instant::now();
    let verified = crate::migrate_to_pg::rollback::verify_list(&fx.config.data_dir, &list_file).expect("回切核对");
    timed("回切逐条核对", started);
    let missing_why = explain_rollback_missing(&fx.config, &verified.missing);

    // ---------------- 输出 ----------------
    println!("\n## #47 切换前验收（{} 台 × {} 天，负载 {} 秒）\n", scale.devices, scale.days, scale.seconds);
    print_comparison(&comparison);
    load.print(&after, &baseline);
    println!("\n投递记录的逐条结果（重复、拦截各自的原因）：\n\n| 结果 | 说明 | 条数 |\n|---|---|---|");
    for (result, detail, n) in &outcomes {
        println!("| {result} | {detail} | {n} |");
    }
    checks.print();
    if let Some(warnings) = &warnings {
        warnings.print();
    }
    println!("\n### 演练与耗时\n\n| 步骤 | 耗时 |\n|---|---|");
    for (label, elapsed) in &timings {
        println!("| {label} | {:.1} 秒 |", elapsed.as_secs_f64());
    }
    println!(
        "\n新版恢复演练：{}；负载期间入账 {} 条，重放后回到拦截区待重新放行的 {} 条（备份点之后人工放行的），补不回的 {} 条{}",
        if restored.ok { "成功" } else { "失败" },
        imported_before_restore.len(),
        back_to_held.len(),
        lost.len(),
        if lost.is_empty() { String::new() } else { format!("（前几条：{:?}）", lost.iter().take(5).collect::<Vec<_>>()) }
    );
    println!(
        "回切演练：旧版恢复{}；回切清单 {} 条，回到旧库的 {} 条，缺 {} 条{}",
        if sqlite_restored.ok { "成功" } else { "失败" },
        verified.expected,
        verified.expected - verified.missing.len(),
        verified.missing.len(),
        if missing_why.is_empty() { String::new() } else { format!("：{}", missing_why.iter().map(|(why, n)| format!("{why} {n} 条")).collect::<Vec<_>>().join("，")) }
    );

    // ---------------- 验收口径 ----------------
    assert_eq!(load.deadlocks, 0, "死锁增量须为 0");
    // 写事务统计是进程全局的；CI 里本用例与别的用例同进程并行（有用例故意制造重试用尽），只在单独跑的规模实测里看全局增量，
    // 各路负载自己的出错（含重试用尽）两种跑法都看
    if scale.count_warnings {
        assert_eq!(load.tx_after.exhausted - load.tx_before.exhausted, 0, "不许有重试用尽的写事务");
    }
    let load_errors: u64 = load.tally.counts.lock().unwrap().values().map(|(_, _, e)| e).sum();
    assert_eq!(load_errors, 0, "各路负载不许出库错误：{:?}", load.tally.errors.lock().unwrap());
    checks.assert_all();
    assert!(restored.ok, "新版恢复演练成功：{}", restored.summary);
    assert!(lost.is_empty(), "新版恢复后负载期间的入账都应补回：{lost:?}");
    assert!(sqlite_restored.ok, "旧版恢复成功：{}", sqlite_restored.summary);
    assert!(load.web_errors == 0, "网页写不许出 5xx");
}

// ---------------------------------------------------------------------------------------------
// 准备
// ---------------------------------------------------------------------------------------------

/// 造数留下的异常事件可能重叠（同设备同项多条进行中、进行中的期间里又有已关闭的），正式数据不会这样。
/// 先在旧库里收拾干净，负载后的「不重叠」核对才有意义：同设备同项只留最后一条进行中，其余就地关成零时长；删掉与进行中事件重叠的已关闭事件。
fn tidy_scale_events(fx: &Fixture) {
    fx.connection
        .execute(
            "UPDATE abnormal_events SET state='closed', closed_at=opened_at, close_mode=? \
             WHERE state='open' AND id NOT IN (SELECT MAX(id) FROM abnormal_events WHERE state='open' GROUP BY device_id, item_id)",
            [events::CLOSED_BY_INSPECTION],
        )
        .expect("收拾重复进行中事件");
    fx.connection
        .execute(
            "DELETE FROM abnormal_events WHERE state='closed' AND EXISTS (SELECT 1 FROM abnormal_events o WHERE o.state='open' \
             AND o.device_id=abnormal_events.device_id AND o.item_id=abnormal_events.item_id AND abnormal_events.closed_at > o.opened_at)",
            [],
        )
        .expect("收拾重叠事件");
}

/// 旧库拷贝（只拷两个库文件；等锁对照的三个场景不碰照片）。
fn copy_sqlite(config: &MainConfig, dir: &Path) -> MainConfig {
    let mut copy = config.clone();
    copy.data_dir = dir.join("main");
    copy.ferry_inbox = dir.join("bus/inbox");
    copy.config_outbox = dir.join("bus/config-outbox");
    std::fs::create_dir_all(&copy.data_dir).expect("拷贝目录");
    for name in ["main.db", "fingerprints.db"] {
        std::fs::copy(config.data_dir.join(name), copy.data_dir.join(name)).expect("拷旧库");
    }
    let connection = crate::store::open_main(&copy).expect("开拷贝");
    connection.execute_batch("CREATE TABLE IF NOT EXISTS scale_probe(id INTEGER PRIMARY KEY, at TEXT)").expect("探针表");
    copy
}

/// 正式口径的连接参数（网页池 16、等锁 5 秒、语句 30 秒；后台池按执行者数配、等锁 30 秒）。
fn production_pg_config(test_db: &crate::pg::testing::TestDb, scale: &Scale) -> PgConfig {
    let session = |name: &str, lock: u64, statement: Option<u64>| SessionSettings {
        application_name: name.into(),
        lock_timeout: Duration::from_secs(lock),
        idle_in_transaction: Duration::from_secs(60),
        statement_timeout: statement.map(Duration::from_secs),
    };
    let background = crate::worker::pg::connections_needed(scale.import_workers, scale.photo_workers, 1) + 6;
    PgConfig {
        app: test_db.app.clone(),
        migrator: Some(test_db.migrator.clone()),
        app_role: test_db.app_role.clone(),
        web_pool_size: 16,
        background_pool_size: background as u32,
        web: session("equip-main-web", 5, Some(30)),
        background: session("equip-main-worker", 30, None),
    }
}

// ---------------------------------------------------------------------------------------------
// 网页写等锁对照
// ---------------------------------------------------------------------------------------------

/// 一个场景两边的测量。
struct Compared {
    label: String,
    sqlite_total: Duration,
    sqlite_probe: Probe,
    pg_total: Duration,
    pg_longest_tx: Duration,
    pg_slowest: Vec<(String, Duration, u64)>,
    pg_same: Probe,
    pg_other: Probe,
}

/// PostgreSQL 版探针：每 20 ms 用网页池的一条连接开一个写事务、锁一台设备（网页写操作的第一步，见 pg::locks），记从开事务到提交的耗时。
fn pg_probe(db: &Db, devices: Vec<i64>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<Probe> {
    let db = db.clone();
    std::thread::spawn(move || {
        let mut client = db.web().expect("探针连接");
        let mut probe = Probe { samples: Vec::new(), failures: 0 };
        let mut index = 0usize;
        while !stop.load(Ordering::Relaxed) {
            let device = devices[index % devices.len()];
            index += 1;
            let started = Instant::now();
            match write_tx(&mut client, "压测探针", |tx| lock_device(tx, device).map(|_| ())) {
                Ok(()) => probe.samples.push(started.elapsed()),
                Err(_) => probe.failures += 1,
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        probe
    })
}

fn with_pg_probes<T>(db: &Db, same: Vec<i64>, other: Vec<i64>, work: impl FnOnce() -> T) -> (T, Duration, Probe, Probe) {
    let stop = Arc::new(AtomicBool::new(false));
    let handles = [pg_probe(db, same, stop.clone()), pg_probe(db, other, stop.clone())];
    std::thread::sleep(Duration::from_millis(100));
    let started = Instant::now();
    let value = work();
    let elapsed = started.elapsed();
    std::thread::sleep(Duration::from_millis(60));
    stop.store(true, Ordering::Relaxed);
    let [same, other] = handles.map(|h| h.join().expect("探针线程"));
    (value, elapsed, same, other)
}

fn lock_wait_comparison(fx: &Fixture, copy: &MainConfig, config: &MainConfig, db: &Db) -> Vec<Compared> {
    let mut result = Vec::new();
    let all: Vec<Device> = crate::devices::all_devices(&fx.connection).expect("设备").into_iter().filter(|d| d.retired_at.is_none() && d.template_id.is_some()).collect();
    let mut connection = crate::store::open_main(copy).expect("拷贝库");
    let now = factory_now();

    // 场景一：摆渡包导入（20 条，两天前早班，各一项异常；不带照片，同 #23/#34 口径）
    let wanted = 20.min(all.len() / 2).max(1);
    let chosen: Vec<&Device> = all.iter().step_by((all.len() / wanted).max(1)).take(wanted).collect();
    let day = now.date_naive() - Days::days(2);
    let records: Vec<Record> = chosen
        .iter()
        .enumerate()
        .map(|(n, device)| {
            let name = crate::tests::first_item_name(fx, device);
            submission(fx, device, &format!("pg47-compare-{n:03}"), day, Shift::Early, shift_times(day, Shift::Early).starts_at + Days::minutes(30), &[name.as_str()])
        })
        .collect();
    let same: Vec<i64> = chosen.iter().map(|d| d.id).collect();
    let other: Vec<i64> = all.iter().map(|d| d.id).filter(|id| !same.contains(id)).collect();
    let ((), sqlite_total, sqlite_probe) = with_probe(copy, || {
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).expect("事务");
        let mut written = Vec::new();
        for record in &records {
            crate::ferry_import::import_record_savepoint(copy, &transaction, record, &mut written, true).expect("导入");
        }
        transaction.commit().expect("提交");
    });
    let package = package_of(config, &records);
    crate::pg::reset_notable_tx();
    let ((), pg_total, pg_same, pg_other) = with_pg_probes(db, same.clone(), other.clone(), || {
        let mut client = db.background().expect("连接");
        put(config, &package);
        crate::ferry_import::pg::collect_inbox(config, &mut client).expect("收件");
        let executor = Executor::new(&IMPORT_LANE, 0);
        let handler = |c: &mut Client, t: &Task, e: &Executor| crate::ferry_import::pg::import_package(config, c, t, e);
        process_available(&mut client, &IMPORT_LANE, &executor, &LeaseKeeper::new(), &handler, None).expect("导入");
    });
    result.push(Compared {
        label: format!("摆渡包导入（{} 条，无照片）", records.len()),
        sqlite_total,
        sqlite_probe,
        pg_total,
        pg_longest_tx: crate::pg::longest_tx(),
        pg_slowest: crate::pg::notable_tx(),
        pg_same,
        pg_other,
    });

    // 场景二：漏检冻结（最近三天没数据，全厂设备的已结束班次一次冻结）
    let ((), sqlite_total, sqlite_probe) = with_probe(copy, || {
        crate::workbench::freeze_with_rejudge(&connection, &now).expect("冻结");
    });
    crate::pg::reset_notable_tx();
    let sample: Vec<i64> = all.iter().map(|d| d.id).collect();
    let (frozen, pg_total, pg_same, pg_other) = with_pg_probes(db, sample.clone(), sample.iter().rev().copied().collect(), || {
        crate::workbench::pg::freeze_with_rejudge(&mut db.background().expect("连接"), &now).expect("冻结")
    });
    result.push(Compared {
        label: format!("漏检冻结（{frozen} 条）"),
        sqlite_total,
        sqlite_probe,
        pg_total,
        pg_longest_tx: crate::pg::longest_tx(),
        pg_slowest: crate::pg::notable_tx(),
        pg_same,
        pg_other,
    });

    // 场景三：上个点检月汇总包，出两次（封账版 v1 与修订版 v2）
    let month = crate::monthly_package::previous_inspection_month(now.date_naive());
    let ((), sqlite_total, sqlite_probe) = with_probe(copy, || {
        for _ in 0..2 {
            crate::monthly_package::generate_monthly_package(copy, &connection, month.clone(), ACTOR, &now).expect("汇总包");
        }
    });
    crate::pg::reset_notable_tx();
    let ((), pg_total, pg_same, pg_other) = with_pg_probes(db, sample.clone(), sample.iter().rev().copied().collect(), || {
        let mut client = db.background().expect("连接");
        for _ in 0..2 {
            crate::monthly_package::pg::generate_monthly_package(config, &mut client, month.clone(), ACTOR, &now).expect("汇总包");
        }
    });
    result.push(Compared {
        label: "上月汇总包出两版".into(),
        sqlite_total,
        sqlite_probe,
        pg_total,
        pg_longest_tx: crate::pg::longest_tx(),
        pg_slowest: crate::pg::notable_tx(),
        pg_same,
        pg_other,
    });
    drop(connection);
    crate::pg::reset_notable_tx();
    result
}

fn print_comparison(rows: &[Compared]) {
    println!("### 网页写等锁：SQLite 版（旧库拷贝）与 PostgreSQL 版（新库）对照\n");
    println!("SQLite 探针抢全库写锁（BEGIN IMMEDIATE），PostgreSQL 探针锁一台设备（网页写操作的第一步）。\n");
    println!(
        "| 场景 | SQLite 合计 | SQLite 网页写等锁 最长 / p99 | PostgreSQL 合计 | PostgreSQL 单次写事务最长 | 同设备网页写 最长 / p99 | 其他设备网页写 最长 / p99 | 探针失败 SQLite / PG |\n|---|---|---|---|---|---|---|---|"
    );
    for row in rows {
        println!(
            "| {} | {} | {} / {} | {} | {} | {} / {} | {} / {} | {} / {} |",
            row.label,
            ms(row.sqlite_total),
            ms(row.sqlite_probe.longest()),
            ms(row.sqlite_probe.p99()),
            ms(row.pg_total),
            ms(row.pg_longest_tx),
            ms(row.pg_same.longest()),
            ms(row.pg_same.p99()),
            ms(row.pg_other.longest()),
            ms(row.pg_other.p99()),
            row.sqlite_probe.failures,
            row.pg_same.failures + row.pg_other.failures
        );
    }
    for row in rows {
        let slow: Vec<String> = row.pg_slowest.iter().filter(|(label, _, _)| label != "压测探针").map(|(label, longest, n)| format!("{label} {}×{n}", ms(*longest))).collect();
        if !slow.is_empty() {
            println!("\n{}：PostgreSQL 超过 20 ms 的写事务：{}", row.label, slow.join("；"));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 摆渡包
// ---------------------------------------------------------------------------------------------

fn package_of(config: &MainConfig, records: &[Record]) -> (String, Vec<u8>) {
    let values: Vec<serde_json::Value> = records.iter().map(|r| serde_json::to_value(r).expect("序列化")).collect();
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &serde_json::json!({ "records": values }), &config.passphrase, chrono::Utc::now());
    (filename, data)
}

fn put(config: &MainConfig, package: &(String, Vec<u8>)) {
    ei_core::ferry_package::write_atomically(&config.ferry_inbox, &package.0, &package.1).expect("写收件箱");
}

/// 投递用的设备与模板现状（每个包前重读一次：报废、恢复、令牌重发、模板发布都会改它）。
struct Roster {
    devices: Vec<Device>,
    templates: HashMap<i64, (i64, Vec<(i64, String)>)>,
}

impl Roster {
    fn read(client: &mut Client, previous: Option<Roster>) -> anyhow::Result<Roster> {
        let devices: Vec<Device> = devices::pg::all_devices(client)?.into_iter().filter(|d| d.retired_at.is_none() && d.template_id.is_some()).collect();
        let mut templates = previous.map(|p| p.templates).unwrap_or_default();
        let ids: BTreeSet<i64> = devices.iter().filter_map(|d| d.template_id).collect();
        for id in ids {
            let Some(version) = templates_store::pg::current_version(client, id)? else { continue };
            if templates.get(&id).map(|(v, _)| *v) != Some(version) {
                let items = templates_store::pg::current_items(client, id)?.unwrap_or_default().into_iter().map(|i| (i.id, i.name)).collect();
                templates.insert(id, (version, items));
            }
        }
        Ok(Roster { devices, templates })
    }
}

/// 投递一条点检提交。
#[allow(clippy::too_many_arguments)]
fn build_record(
    device: &Device,
    token: &str,
    template: &(i64, Vec<(i64, String)>),
    uuid: String,
    slot: (NaiveDate, Shift),
    version: i64,
    received: FactoryTime,
    photos: &[PhotoBlob],
    random: &mut impl Rng,
) -> Record {
    let (template_version, items) = template;
    let results = items
        .iter()
        .enumerate()
        .map(|(index, (item_id, name))| {
            let abnormal = (index == 0 && random.gen_ratio(1, 5)) || (name == EXTRA_ITEM && random.gen_ratio(3, 10));
            let fault_photos = if abnormal && random.gen_ratio(1, 10) { vec![photos[random.gen_range(0..photos.len())].clone()] } else { Vec::new() };
            ResultEntry {
                item_id: *item_id,
                item_name: name.clone(),
                status: if abnormal { "abnormal".into() } else { "normal".into() },
                value: String::new(),
                note: if abnormal { "压测：异常".into() } else { String::new() },
                auto_abnormal: false,
                misfiled: false,
                fault_photos,
            }
        })
        .collect();
    Record::Submission {
        submission_uuid: uuid,
        data: SubmissionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: token.to_string(),
            biz_date: slot.0.to_string(),
            shift_key: slot.1.key().into(),
            version,
            signer: "压测签名".into(),
            received_at: moment_text(&received),
            form_opened_at: moment_text(&(received - Days::minutes(3))),
            edit_reason: if version > 1 { "压测改单".into() } else { String::new() },
            discovered_at: String::new(),
            template_id: device.template_id.expect("绑定模板"),
            template_version: *template_version,
            trial_run: false,
            plate_photo: random.gen_ratio(3, 10).then(|| photos[random.gen_range(0..photos.len())].clone()),
            results,
        },
    }
}

// ---------------------------------------------------------------------------------------------
// 并发混合负载
// ---------------------------------------------------------------------------------------------

/// 各路负载的结果计数（线程间共享）。
#[derive(Default)]
struct Tally {
    /// 类别 → （成功, 被规则拒绝或已被处理, 出错）
    counts: Mutex<BTreeMap<String, (u64, u64, u64)>>,
    /// 类别 → 前几条出错原因
    errors: Mutex<BTreeMap<String, Vec<String>>>,
    /// 网页写：动作 → 响应时间
    web: Mutex<BTreeMap<String, Vec<Duration>>>,
    web_5xx: AtomicU64,
}

impl Tally {
    fn ok(&self, kind: &str) {
        self.counts.lock().unwrap().entry(kind.into()).or_default().0 += 1;
    }
    fn refused(&self, kind: &str) {
        self.counts.lock().unwrap().entry(kind.into()).or_default().1 += 1;
    }
    fn error(&self, kind: &str, error: &anyhow::Error) {
        self.counts.lock().unwrap().entry(kind.into()).or_default().2 += 1;
        let mut errors = self.errors.lock().unwrap();
        let list = errors.entry(kind.into()).or_default();
        if list.len() < 3 {
            list.push(format!("{error:#}").chars().take(200).collect());
        }
    }
    /// 业务规则拒绝（「已被处理」「不在可选范围」等）算拒绝，库错误与重试用尽算出错。
    fn outcome<T>(&self, kind: &str, result: anyhow::Result<T>) -> Option<T> {
        match result {
            Ok(value) => {
                self.ok(kind);
                Some(value)
            }
            Err(error) if crate::pg::retryable_state(&error).is_none() && error.chain().all(|c| c.downcast_ref::<postgres::Error>().is_none()) => {
                self.refused(kind);
                let mut errors = self.errors.lock().unwrap();
                let list = errors.entry(format!("{kind}（拒绝）")).or_default();
                if list.len() < 2 {
                    list.push(format!("{error:#}").chars().take(160).collect());
                }
                None
            }
            Err(error) => {
                self.error(kind, &error);
                None
            }
        }
    }
}

/// 负载期间的结果。
struct LoadResult {
    seconds: f64,
    deadlocks: i64,
    tx_before: crate::pg::TxStats,
    tx_after: crate::pg::TxStats,
    longest_tx: Duration,
    notable: Vec<(String, Duration, u64)>,
    probe: Probe,
    tally: Arc<Tally>,
    web_errors: u64,
    packages: u64,
    records: u64,
}

impl LoadResult {
    fn print(&self, after: &Baseline, before: &Baseline) {
        println!("\n### 并发混合负载（{:.0} 秒）\n", self.seconds);
        println!(
            "投递摆渡包 {} 个、记录 {} 条；负载前后：入账 +{}、拦截 +{}、异常事件 +{}、漏检冻结 +{}、照片 +{}、留痕 +{}",
            self.packages,
            self.records,
            after.imported - before.imported,
            after.held - before.held,
            after.events - before.events,
            after.verdicts - before.verdicts,
            after.photos - before.photos,
            after.audit - before.audit
        );
        let d = |a: u64, b: u64| a - b;
        println!(
            "\n| 指标 | 结果 |\n|---|---|\n| 死锁（pg_stat_database 增量） | {} |\n| 写事务提交 | {} |\n| 死锁重试 / 序列化重试 / 等锁超时重试 | {} / {} / {} |\n| 重试用尽 | {} |\n| 超过 200 ms 的写事务 | {} |\n| 单次写事务最长 | {} |\n| 网页写探针（锁一台设备）最长 / p99 / 失败 | {} / {} / {} |\n| 网页 5xx | {} |",
            self.deadlocks,
            d(self.tx_after.committed, self.tx_before.committed),
            d(self.tx_after.deadlock_retries, self.tx_before.deadlock_retries),
            d(self.tx_after.serialization_retries, self.tx_before.serialization_retries),
            d(self.tx_after.lock_timeout_retries, self.tx_before.lock_timeout_retries),
            d(self.tx_after.exhausted, self.tx_before.exhausted),
            d(self.tx_after.slow, self.tx_before.slow),
            ms(self.longest_tx),
            ms(self.probe.longest()),
            ms(self.probe.p99()),
            self.probe.failures,
            self.web_errors
        );
        println!("\n超过 20 ms 的写事务（按类别，最长在前）：\n\n| 写事务 | 最长 | 次数 |\n|---|---|---|");
        for (label, longest, count) in self.notable.iter().filter(|(label, _, _)| label != "压测探针") {
            println!("| {label} | {} | {count} |", ms(*longest));
        }
        println!("\n网页写响应时间（含页面渲染）：\n\n| 动作 | 次数 | p50 | p99 | 最长 |\n|---|---|---|---|---|");
        for (action, samples) in self.tally.web.lock().unwrap().iter() {
            let mut sorted = samples.clone();
            sorted.sort();
            let at = |q: usize| sorted.get(sorted.len().saturating_sub(1) * q / 100).copied().unwrap_or_default();
            println!("| {action} | {} | {} | {} | {} |", sorted.len(), ms(at(50)), ms(at(99)), ms(sorted.last().copied().unwrap_or_default()));
        }
        println!("\n各路负载结果：\n\n| 负载 | 成功 | 拒绝/已被处理 | 出错 |\n|---|---|---|---|");
        for (kind, (ok, refused, errors)) in self.tally.counts.lock().unwrap().iter() {
            println!("| {kind} | {ok} | {refused} | {errors} |");
        }
        for (kind, list) in self.tally.errors.lock().unwrap().iter() {
            println!("- {kind}：{}", list.join(" ｜ "));
        }
    }
}

fn deadlock_count(client: &mut Client) -> i64 {
    client.batch_execute("SELECT pg_stat_clear_snapshot()").expect("清统计快照");
    client.query_one("SELECT deadlocks FROM pg_stat_database WHERE datname=current_database()", &[]).expect("死锁计数").get(0)
}

/// 统计信息异步落地（事务结束或约 1 秒内），读前等一会儿。
fn settle_stats() {
    std::thread::sleep(Duration::from_millis(1500));
}

/// 拦截用：几台设备作废重发令牌（在新版备份之前做，恢复演练才不会把它当成备份点之后的人工操作），投递时一半记录仍带旧令牌。
fn reissue_for_held(db: &Db) -> Vec<(i64, String)> {
    let mut client = db.web().expect("连接");
    let roster = Roster::read(&mut client, None).expect("名单");
    let held_devices: Vec<(i64, String)> =
        roster.devices.iter().filter(|d| d.code.starts_with("SC-") || roster.devices.len() < 40).take(5).map(|d| (d.id, d.qr_token.clone())).collect();
    for (id, _) in &held_devices {
        write_tx(&mut client, "压测作废重发", |tx| {
            lock_device(tx, *id)?;
            devices::pg::reissue_token(tx, *id, "其他：压测", ACTOR)
        })
        .expect("作废重发");
    }
    held_devices
}

fn mixed_load(config: &MainConfig, db: &Db, pg: &PgConfig, scale: &Scale, held_devices: Vec<(i64, String)>) -> LoadResult {
    let mut client = db.background().expect("连接");
    settle_stats();
    let deadlocks_before = deadlock_count(&mut client);
    let tx_before = crate::pg::tx_stats();
    crate::pg::reset_notable_tx();
    let tally = Arc::new(Tally::default());
    let stop = Arc::new(AtomicBool::new(false));
    let today = factory_now().date_naive();

    let roster = Roster::read(&mut client, None).expect("名单");
    let held_ids: BTreeSet<i64> = held_devices.iter().map(|(id, _)| *id).collect();
    drop(client);

    let mut handles: Vec<std::thread::JoinHandle<()>> = Vec::new();
    let packages = Arc::new(AtomicU64::new(0));
    let records = Arc::new(AtomicU64::new(0));

    // 后台进程
    let worker = {
        let (config, db, stop) = (config.clone(), db.clone(), stop.clone());
        let plan = crate::worker::pg::WorkerPlan { import_workers: scale.import_workers, photo_workers: scale.photo_workers, report_workers: 1, lease: Duration::from_secs(60) };
        crate::worker::pg::check_pool(pg.background_pool_size as usize, &plan).expect("后台池够用");
        std::thread::spawn(move || crate::worker::pg::run(&config, &db, &plan, stop))
    };

    // 摆渡包投递
    {
        let (config, db, stop, tally, packages, records, held_devices) = (config.clone(), db.clone(), stop.clone(), tally.clone(), packages.clone(), records.clone(), held_devices.clone());
        let every = scale.package_every;
        handles.push(std::thread::spawn(move || {
            let mut random = rand::thread_rng();
            let photos: Vec<PhotoBlob> = (0..200).map(|seed| PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed + 47_000, None))).collect();
            let old_tokens: HashMap<i64, String> = held_devices.into_iter().collect();
            let mut versions: HashMap<(i64, NaiveDate, Shift), i64> = HashMap::new();
            let mut roster: Option<Roster> = None;
            let mut sent: Vec<Vec<Record>> = Vec::new();
            let mut serial = 0u64;
            let mut package_serial = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let read = db.background().map_err(anyhow::Error::from).and_then(|mut c| Roster::read(&mut c, roster.take()));
                let Some(current) = tally.outcome("投递·读名单", read) else { continue };
                let now = factory_now();
                let size = random.gen_range(10..=30);
                let mut batch = Vec::with_capacity(size);
                // 每 10 个包有一个是之前某个包的原样重发（采集端重传），文件名不同
                package_serial += 1;
                if package_serial % 10 == 0 && !sent.is_empty() {
                    batch = sent[random.gen_range(0..sent.len())].clone();
                } else {
                    for _ in 0..size {
                        let device = &current.devices[random.gen_range(0..current.devices.len())];
                        let Some(template) = current.templates.get(&device.template_id.expect("模板")) else { continue };
                        // 八成是最近三天已结束的班次，两成是一个月内的旧班次改单（晚到、改判、重算历史）
                        let back = if random.gen_ratio(4, 5) { random.gen_range(0..=3) } else { random.gen_range(4..=30) };
                        let day = now.date_naive() - Days::days(back);
                        let shift = SHIFTS_IN_ORDER[random.gen_range(0..3)];
                        let times = shift_times(day, shift);
                        if times.ends_at > now {
                            continue;
                        }
                        let version = versions.entry((device.id, day, shift)).or_insert(if back >= 4 { 1 } else { 0 });
                        *version += 1;
                        let mut received = if *version == 1 { times.starts_at + Days::minutes(30) } else { now - Days::seconds(random.gen_range(1..600)) };
                        let token = match old_tokens.get(&device.id) {
                            Some(old) if random.gen_bool(0.5) => {
                                // 令牌作废之后才收到的旧令牌记录才会被拦截（作废前收妥的照常入账）
                                received = now;
                                old.clone()
                            }
                            _ => device.qr_token.clone(),
                        };
                        serial += 1;
                        let uuid = format!("pg47-{serial:08}-{}", random.r#gen::<u32>());
                        batch.push(build_record(device, &token, template, uuid, (day, shift), *version, received, &photos, &mut random));
                    }
                    if sent.len() < 50 {
                        sent.push(batch.clone());
                    }
                }
                if !batch.is_empty() {
                    put(&config, &package_of(&config, &batch));
                    packages.fetch_add(1, Ordering::Relaxed);
                    records.fetch_add(batch.len() as u64, Ordering::Relaxed);
                }
                roster = Some(current);
                std::thread::sleep(every);
            }
        }));
    }

    // 拦截记录：两个人同时放行（或一人放行一人作废）同一条
    {
        let barrier = Arc::new(Barrier::new(2));
        let next: Arc<Mutex<Option<i64>>> = Arc::new(Mutex::new(None));
        for side in 0..2 {
            let (config, db, stop, tally, barrier, next) = (config.clone(), db.clone(), stop.clone(), tally.clone(), barrier.clone(), next.clone());
            handles.push(std::thread::spawn(move || {
                let mut round = 0u64;
                loop {
                    let mut client = db.web().expect("连接");
                    if side == 0 {
                        let pending: Option<i64> = if stop.load(Ordering::Relaxed) {
                            Some(-1)
                        } else {
                            client.query_opt("SELECT id FROM held_records WHERE state='pending' ORDER BY id LIMIT 1", &[]).ok().flatten().map(|r| r.get(0))
                        };
                        *next.lock().unwrap() = pending;
                    }
                    barrier.wait();
                    let target = *next.lock().unwrap();
                    barrier.wait();
                    match target {
                        Some(-1) => break,
                        Some(id) => {
                            let void = side == 1 && round % 3 == 2;
                            if void {
                                let result = write_tx(&mut client, "拦截记录作废", |tx| crate::ferry_import::pg::void_held(tx, id, ACTOR, "压测作废"));
                                tally.outcome("拦截记录作废", result);
                            } else {
                                let result = crate::ferry_import::pg::release_held(&config, &mut client, id, ACTOR, "压测放行");
                                tally.outcome("拦截记录放行", result);
                            }
                        }
                        None => {}
                    }
                    round += 1;
                    drop(client);
                    std::thread::sleep(Duration::from_millis(1500));
                }
            }));
        }
    }

    // 网页写：候选清单定时刷新，十路各自取
    let candidates: Arc<Mutex<Candidates>> = Arc::new(Mutex::new(Candidates::default()));
    {
        let (db, stop, candidates) = (db.clone(), stop.clone(), candidates.clone());
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Ok(mut client) = db.web() {
                    if let Ok(fresh) = Candidates::read(&mut client, today) {
                        *candidates.lock().unwrap() = fresh;
                    }
                }
                std::thread::sleep(Duration::from_secs(3));
            }
        }));
    }
    for index in 0..scale.web_threads {
        let (config, db, stop, tally, candidates) = (config.clone(), db.clone(), stop.clone(), tally.clone(), candidates.clone());
        handles.push(std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
            let state = crate::AppState::new(config).with_db(db);
            let mut round = index;
            while !stop.load(Ordering::Relaxed) {
                round += 1;
                let action = match round % 3 {
                    0 => candidates.lock().unwrap().flags.pop().map(|id| ("标红复核", format!("/flags/{id}/review"), "conclusion=现场误报&note=压测".to_string())),
                    1 => candidates.lock().unwrap().events.pop().map(|id| ("确认异常恢复", format!("/events/{id}/close"), "note=压测确认恢复".to_string())),
                    _ => candidates.lock().unwrap().records.pop().map(|(id, item)| ("后台更正", format!("/records/{id}/correct"), format!("reason=压测更正&status_{item}=abnormal"))),
                };
                if let Some((label, path, form)) = action {
                    let started = Instant::now();
                    let status = runtime.block_on(async {
                        let request = Request::builder()
                            .method("POST")
                            .uri(&path)
                            .header("Remote-User", "dept_lead")
                            .header("X-Auth-Gateway-Secret", GATEWAY_SECRET)
                            .header("Cookie", format!("ei_csrf={CSRF}"))
                            .header("Content-Type", "application/x-www-form-urlencoded")
                            .body(Body::from(format!("{form}&csrf_token={CSRF}")))
                            .expect("请求");
                        let response = crate::router(state.clone()).oneshot(request).await.expect("应答");
                        let status = response.status();
                        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
                        status
                    });
                    tally.web.lock().unwrap().entry(label.into()).or_default().push(started.elapsed());
                    if status.is_server_error() {
                        tally.web_5xx.fetch_add(1, Ordering::Relaxed);
                        tally.error(label, &anyhow::anyhow!("{path} 应答 {status}"));
                    } else {
                        tally.ok(label);
                    }
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }));
    }

    // 模板：加一项、删一项轮流发布（删的项上有未关闭事件时先关掉再发布）
    {
        let (db, stop, tally) = (db.clone(), stop.clone(), tally.clone());
        let template_id = roster.devices.iter().filter_map(|d| d.template_id).fold(HashMap::<i64, usize>::new(), |mut m, t| {
            *m.entry(t).or_default() += 1;
            m
        });
        let template_id = template_id.into_iter().max_by_key(|(_, n)| *n).map(|(t, _)| t).expect("模板");
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let result = db.web().map_err(anyhow::Error::from).and_then(|mut c| toggle_extra_item(&mut c, template_id));
                tally.outcome("模板加删项发布", result);
                pause(&stop, Duration::from_secs(20));
            }
        }));
    }

    // 批量免检：生成明后两天的，下一轮提前终止
    {
        let (db, stop, tally, held_ids) = (db.clone(), stop.clone(), tally.clone(), held_ids.clone());
        handles.push(std::thread::spawn(move || {
            let mut random = rand::thread_rng();
            let mut last: Option<i64> = None;
            while !stop.load(Ordering::Relaxed) {
                let now = factory_now();
                let tomorrow = now.date_naive() + Days::days(1);
                if let Ok(mut client) = db.web() {
                    if let Some(batch) = last.take() {
                        let result = crate::exemption_batches::pg::terminate(&mut client, batch, None, (tomorrow + Days::days(1), Shift::Night), "压测提前复工", ACTOR, &now);
                        tally.outcome("批量免检提前终止", result);
                    } else if let Ok(all) = devices::pg::all_devices(&mut *client) {
                        let mut pool: Vec<Device> = all.into_iter().filter(|d| d.retired_at.is_none() && !held_ids.contains(&d.id)).collect();
                        let mut chosen = Vec::new();
                        for _ in 0..10.min(pool.len()) {
                            chosen.push(pool.swap_remove(random.gen_range(0..pool.len())));
                        }
                        let result = crate::exemption_batches::pg::create_batch(
                            &mut client,
                            &chosen,
                            crate::exemption_batches::SCOPE_DEVICES,
                            "压测所选设备",
                            (tomorrow, Shift::Night),
                            (tomorrow + Days::days(1), Shift::Mid),
                            "压测停产",
                            ACTOR,
                            &now,
                        );
                        last = tally.outcome("批量免检生成", result).map(|b| b.batch_id);
                    }
                }
                pause(&stop, Duration::from_secs(6));
            }
        }));
    }

    // 漏检冻结（另起一路，与后台定时线程同时跑）
    {
        let (db, stop, tally) = (db.clone(), stop.clone(), tally.clone());
        handles.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let result = db.background().map_err(anyhow::Error::from).and_then(|mut c| crate::workbench::pg::freeze_with_rejudge(&mut c, &factory_now()));
                tally.outcome("漏检冻结", result);
                pause(&stop, Duration::from_secs(5));
            }
        }));
    }

    // 设备报废与恢复
    {
        let (db, stop, tally, held_ids) = (db.clone(), stop.clone(), tally.clone(), held_ids.clone());
        handles.push(std::thread::spawn(move || {
            let mut random = rand::thread_rng();
            let mut retired: Option<i64> = None;
            while !stop.load(Ordering::Relaxed) {
                let today = factory_now().date_naive();
                if let Ok(mut client) = db.web() {
                    if let Some(id) = retired.take() {
                        let result = write_tx(&mut client, "设备恢复", |tx| {
                            lock_device(tx, id)?;
                            devices::pg::restore_device(tx, id, "压测恢复", today, ACTOR)
                        });
                        tally.outcome("设备恢复", result);
                    } else if let Ok(all) = devices::pg::all_devices(&mut *client) {
                        let pool: Vec<i64> = all.iter().filter(|d| d.retired_at.is_none() && d.template_id.is_some() && !held_ids.contains(&d.id)).map(|d| d.id).collect();
                        let id = pool[random.gen_range(0..pool.len())];
                        let result = write_tx(&mut client, "设备报废", |tx| {
                            lock_device(tx, id)?;
                            devices::pg::retire_device(tx, id, today, "压测报废", true, ACTOR)
                        });
                        if tally.outcome("设备报废", result).is_some() {
                            retired = Some(id);
                        }
                    }
                }
                pause(&stop, Duration::from_secs(15));
            }
        }));
    }

    // 汇总包重出
    {
        let (config, db, stop, tally) = (config.clone(), db.clone(), stop.clone(), tally.clone());
        handles.push(std::thread::spawn(move || {
            pause(&stop, Duration::from_secs(30));
            while !stop.load(Ordering::Relaxed) {
                let now = factory_now();
                let month = crate::monthly_package::previous_inspection_month(now.date_naive());
                let result = db
                    .background()
                    .map_err(anyhow::Error::from)
                    .and_then(|mut c| crate::monthly_package::pg::generate_monthly_package(&config, &mut c, month, ACTOR, &now));
                tally.outcome("汇总包重出", result);
                pause(&stop, Duration::from_secs(90));
            }
        }));
    }

    // 网页写探针：全程每 20 ms 锁一台随机设备
    let probe = {
        let ids: Vec<i64> = roster.devices.iter().map(|d| d.id).collect();
        let mut shuffled = ids.clone();
        let mut random = rand::thread_rng();
        for i in (1..shuffled.len()).rev() {
            shuffled.swap(i, random.gen_range(0..=i));
        }
        pg_probe(db, shuffled, stop.clone())
    };

    let started = Instant::now();
    let mut last_report = Instant::now();
    while started.elapsed() < Duration::from_secs(scale.seconds) {
        std::thread::sleep(Duration::from_millis(500));
        if last_report.elapsed() >= Duration::from_secs(60) {
            last_report = Instant::now();
            println!("[负载] {:.0} 秒：投递 {} 个包、{} 条记录", started.elapsed().as_secs_f64(), packages.load(Ordering::Relaxed), records.load(Ordering::Relaxed));
        }
    }
    stop.store(true, Ordering::Relaxed);
    let seconds = started.elapsed().as_secs_f64();
    for handle in handles {
        handle.join().expect("负载线程");
    }
    let probe = probe.join().expect("探针线程");
    worker.join().expect("后台进程线程").expect("后台进程正常收场");

    let mut client = db.background().expect("连接");
    settle_stats();
    let deadlocks = deadlock_count(&mut client) - deadlocks_before;
    let web_errors = tally.web_5xx.load(Ordering::Relaxed);
    LoadResult {
        seconds,
        deadlocks,
        tx_before,
        tx_after: crate::pg::tx_stats(),
        longest_tx: crate::pg::longest_tx(),
        notable: crate::pg::notable_tx(),
        probe,
        tally,
        web_errors,
        packages: packages.load(Ordering::Relaxed),
        records: records.load(Ordering::Relaxed),
    }
}

/// 分段睡，停止后很快返回。
fn pause(stop: &AtomicBool, total: Duration) {
    let started = Instant::now();
    while started.elapsed() < total && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// 网页写的候选对象。
#[derive(Default)]
struct Candidates {
    flags: Vec<i64>,
    events: Vec<i64>,
    records: Vec<(i64, i64)>,
}

impl Candidates {
    fn read(client: &mut Client, today: NaiveDate) -> anyhow::Result<Candidates> {
        let ids = |client: &mut Client, sql: &str| -> anyhow::Result<Vec<i64>> { Ok(client.query(sql, &[])?.iter().map(|r| r.get(0)).collect()) };
        let flags = ids(client, "SELECT id FROM flags WHERE reviewed_at IS NULL ORDER BY random() LIMIT 100")?;
        let events = ids(client, "SELECT id FROM abnormal_events WHERE state='open' AND void_state='' ORDER BY random() LIMIT 100")?;
        let since = (today - Days::days(30)).to_string();
        let records = client
            .query(
                "SELECT s.id, (SELECT i.item_id FROM submission_items i WHERE i.submission_id=s.id AND i.item_id IS NOT NULL ORDER BY i.id LIMIT 1) \
                 FROM submissions s WHERE s.record_state='current' AND s.biz_date >= $1 ORDER BY random() LIMIT 100",
                &[&since],
            )?
            .iter()
            .filter_map(|r| Some((r.get::<_, i64>(0), r.get::<_, Option<i64>>(1)?)))
            .collect();
        Ok(Candidates { flags, events, records })
    }
}

/// 模板加删「压测附加项」并发布（同模板页：起草 → 一个写事务里保存并发布；删的项上有未关闭事件时逐条按「删项关闭」关掉再发布）。
fn toggle_extra_item(client: &mut Client, template_id: i64) -> anyhow::Result<String> {
    use crate::template_drafts::pg as drafts;
    let draft_id = write_tx(client, "模板起草", |tx| drafts::draft_from_current(tx, template_id, ACTOR))?.map_err(|p| anyhow::anyhow!("起草被拒：{p}"))?;
    let draft = drafts::load_draft(client, draft_id)?.ok_or_else(|| anyhow::anyhow!("草稿不见了"))?;
    let mut items = draft.items.clone();
    match items.iter().position(|i| i.name == EXTRA_ITEM) {
        Some(index) => {
            items.remove(index);
        }
        None => items.push(DraftItem {
            name: EXTRA_ITEM.into(),
            part: "压测".into(),
            fill_kind: "check".into(),
            low_inclusive: true,
            high_inclusive: true,
            ..Default::default()
        }),
    }
    for _ in 0..5 {
        let outcome = write_tx(client, "模板保存并发布", |tx| {
            drafts::save_draft_items(tx, draft_id, &items, ACTOR)?;
            drafts::publish_draft(tx, draft_id, ACTOR)
        })?;
        match outcome {
            PublishOutcome::Published { version, .. } => return Ok(format!("第 {version} 版")),
            PublishOutcome::Rejected(text) => {
                let _ = write_tx(client, "模板草稿放弃", |tx| drafts::discard_draft(tx, draft_id, ACTOR));
                anyhow::bail!("发布被拒：{text}");
            }
            PublishOutcome::Blocked(blocking) => {
                for event in blocking {
                    write_tx(client, "删项关闭事件", |tx| drafts::close_for_item_removal(tx, draft_id, event.id, ACTOR, "压测删项"))?.map_err(|p| anyhow::anyhow!("删项关闭被拒：{p}"))?;
                }
            }
        }
    }
    let _ = write_tx(client, "模板草稿放弃", |tx| drafts::discard_draft(tx, draft_id, ACTOR));
    anyhow::bail!("删项一直被新开的事件挡住，五次没发布成")
}

/// 负载停止后把收件箱与队列跑空（与 `main worker --once` 同一入口，跑到没有待办）。
fn drain(config: &MainConfig, db: &Db) {
    for _ in 0..20 {
        crate::worker::pg::run_once(config, db).expect("后台一轮");
        let mut client = db.background().expect("连接");
        let waiting: i64 = client.query_one("SELECT COUNT(*) FROM task_queue WHERE state IN ('pending','running')", &[]).expect("队列").get(0);
        let inbox = std::fs::read_dir(&config.ferry_inbox).map(|d| d.count()).unwrap_or(0);
        if waiting == 0 && inbox == 0 {
            return;
        }
    }
    panic!("二十轮后队列仍没跑空");
}

// ---------------------------------------------------------------------------------------------
// 核对
// ---------------------------------------------------------------------------------------------

/// 负载前后的计数与基线。
struct Baseline {
    imported: i64,
    held: i64,
    events: i64,
    verdicts: i64,
    photos: i64,
    audit: i64,
    max_event: i64,
    photo_names: BTreeSet<String>,
    release_audits: i64,
    overlaps: i64,
    max_ferry_record: i64,
}

fn count(client: &mut Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).unwrap_or_else(|e| panic!("{sql}：{e}")).get(0)
}

/// 同设备同项、时段相交的两条事件（撤销的、误报作废的不算）。
const OVERLAP_SQL: &str = "SELECT COUNT(*) FROM abnormal_events a JOIN abnormal_events b ON a.device_id=b.device_id AND a.item_id=b.item_id AND a.id<b.id \
     WHERE a.state<>'retracted' AND b.state<>'retracted' AND a.void_state<>'voided' AND b.void_state<>'voided' \
     AND a.opened_at COLLATE \"C\" < COALESCE(b.closed_at,'9999') COLLATE \"C\" AND b.opened_at COLLATE \"C\" < COALESCE(a.closed_at,'9999') COLLATE \"C\"";

impl Baseline {
    fn take(client: &mut Client) -> Baseline {
        Baseline {
            imported: count(client, "SELECT COUNT(*) FROM ferry_records WHERE result='入账'"),
            held: count(client, "SELECT COUNT(*) FROM held_records"),
            events: count(client, "SELECT COUNT(*) FROM abnormal_events"),
            verdicts: count(client, "SELECT COUNT(*) FROM missed_shift_verdicts"),
            photos: count(client, "SELECT COUNT(*) FROM photo_files"),
            audit: count(client, "SELECT COUNT(*) FROM audit_log"),
            max_event: count(client, "SELECT COALESCE(MAX(id),0) FROM abnormal_events"),
            photo_names: client.query("SELECT name FROM photo_files", &[]).expect("照片").iter().map(|r| r.get(0)).collect(),
            release_audits: client
                .query_one("SELECT COUNT(*) FROM audit_log WHERE action=$1", &[&crate::ferry_import::RELEASE_AUDIT_ACTION])
                .expect("放行留痕")
                .get(0),
            overlaps: count(client, OVERLAP_SQL),
            max_ferry_record: count(client, "SELECT COALESCE(MAX(id),0) FROM ferry_records"),
        }
    }
}

/// 不变量核对结果：（项目, 违反条数, 说明）。
struct Checks(Vec<(&'static str, i64, String)>);

fn invariants(config: &MainConfig, client: &mut Client, before: &Baseline) -> Checks {
    let mut checks = Vec::new();
    checks.push((
        "同设备同项进行中事件不重复",
        count(client, "SELECT COUNT(*) FROM (SELECT 1 FROM abnormal_events WHERE state='open' AND void_state<>'voided' GROUP BY device_id, item_id HAVING COUNT(*)>1) x"),
        String::new(),
    ));
    let overlaps_after = count(client, OVERLAP_SQL);
    let new_overlaps = count(
        client,
        &format!("{OVERLAP_SQL} AND (a.id > {max} OR b.id > {max})", max = before.max_event),
    );
    checks.push(("负载新开的事件不与同设备同项事件时段重叠", new_overlaps, format!("全库重叠对数：负载前 {}、负载后 {overlaps_after}", before.overlaps)));
    checks.push((
        "报废设备没有进行中事件",
        count(client, "SELECT COUNT(*) FROM abnormal_events e JOIN devices d ON d.id=e.device_id WHERE e.state='open' AND d.retired_at IS NOT NULL"),
        String::new(),
    ));
    checks.push((
        "每个摆渡包只登记一次",
        count(client, "SELECT COUNT(*) FROM (SELECT filename FROM ferry_imports WHERE result<>'心跳' GROUP BY filename HAVING COUNT(*)>1) x"),
        String::new(),
    ));
    checks.push((
        "每条记录只入账一次",
        count(client, "SELECT COUNT(*) FROM (SELECT submission_uuid FROM ferry_records WHERE result='入账' GROUP BY submission_uuid HAVING COUNT(*)>1) x"),
        String::new(),
    ));
    checks.push((
        "点检记录编号不重复",
        count(client, "SELECT COUNT(*) FROM (SELECT submission_uuid FROM submissions GROUP BY submission_uuid HAVING COUNT(*)>1) x"),
        String::new(),
    ));
    let released = count(client, "SELECT COUNT(*) FROM held_records WHERE state='released'");
    let release_audits: i64 =
        client.query_one("SELECT COUNT(*) FROM audit_log WHERE action=$1", &[&crate::ferry_import::RELEASE_AUDIT_ACTION]).expect("放行留痕").get(0);
    checks.push((
        "拦截记录放行与放行留痕一一对应",
        (released - (release_audits - before.release_audits)).abs(),
        format!("已放行 {released} 条、放行留痕 {} 条", release_audits - before.release_audits),
    ));
    checks.push((
        "放行的拦截记录恰好入账一条",
        count(client, "SELECT COUNT(*) FROM held_records h WHERE h.state='released' AND (SELECT COUNT(*) FROM submissions s WHERE s.submission_uuid=h.submission_uuid)<>1"),
        String::new(),
    ));
    checks.push((
        "作废的拦截记录没有入账",
        count(client, "SELECT COUNT(*) FROM held_records h WHERE h.state='voided' AND EXISTS (SELECT 1 FROM submissions s WHERE s.submission_uuid=h.submission_uuid)"),
        String::new(),
    ));
    let queue: Vec<(String, i64)> =
        client.query("SELECT state, COUNT(*) FROM task_queue GROUP BY state ORDER BY 1", &[]).expect("队列").iter().map(|r| (r.get(0), r.get(1))).collect();
    let stuck: i64 = queue.iter().filter(|(state, _)| state == "pending" || state == "running").map(|(_, n)| n).sum();
    let failed: i64 = queue.iter().filter(|(state, _)| state == "failed").map(|(_, n)| n).sum();
    checks.push(("队列跑空、没有失败任务", stuck + failed, format!("{queue:?}")));
    let photos: Vec<(String, String)> = client
        .query("SELECT partition, name FROM photo_files WHERE original_purged_at IS NULL", &[])
        .expect("新照片")
        .iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, String>(1)))
        .filter(|(_, name)| !before.photo_names.contains(name))
        .collect();
    let missing = photos.iter().filter(|(partition, name)| !crate::photos::original_path(config, partition, name).exists()).count();
    checks.push(("负载期间登记的照片文件都在", missing as i64, format!("新登记 {} 张", photos.len())));
    Checks(checks)
}

impl Checks {
    fn print(&self) {
        println!("\n### 不变量\n\n| 核对 | 违反 | 说明 |\n|---|---|---|");
        for (label, violations, note) in &self.0 {
            println!("| {label} | {violations} | {note} |");
        }
    }

    fn assert_all(&self) {
        let failed: Vec<String> = self.0.iter().filter(|(_, n, _)| *n != 0).map(|(label, n, note)| format!("{label}：{n}（{note}）")).collect();
        assert!(failed.is_empty(), "不变量不成立：{failed:?}");
    }
}

fn imported_uuids(client: &mut Client) -> BTreeSet<String> {
    client.query("SELECT submission_uuid FROM ferry_records WHERE result='入账' AND submission_uuid LIKE 'pg47-%'", &[]).expect("入账").iter().map(|r| r.get(0)).collect()
}

/// 回切缺的记录按原因归类（看回切后的旧库：在拦截区、拒收，还是没见过）。
fn explain_rollback_missing(config: &MainConfig, missing: &[String]) -> BTreeMap<String, usize> {
    let connection = crate::store::open_main(config).expect("旧库");
    let mut reasons = BTreeMap::new();
    for uuid in missing {
        let held: Option<String> = connection.query_row("SELECT reason FROM held_records WHERE submission_uuid=?", [uuid], |r| r.get(0)).ok();
        let ferry: Option<String> =
            connection.query_row("SELECT result || '：' || detail FROM ferry_records WHERE submission_uuid=? ORDER BY id DESC LIMIT 1", [uuid], |r| r.get(0)).ok();
        let reason = match (held, ferry) {
            (Some(reason), _) if reason.contains("令牌") => "在旧库拦截区（切换后重发过令牌的设备、用新令牌提交的记录，旧库不认新令牌；回切后由设备部门逐条放行）".to_string(),
            (Some(reason), _) => format!("在旧库拦截区（{}）", reason.chars().take(40).collect::<String>()),
            (None, Some(result)) => format!("旧库{}", result.chars().take(60).collect::<String>()),
            (None, None) => "旧库没见过".to_string(),
        };
        *reasons.entry(reason).or_insert(0) += 1;
    }
    reasons
}

// ---------------------------------------------------------------------------------------------
// 告警计数（规模实测装全局日志订阅）
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct WarnInner {
    warnings: Mutex<BTreeMap<String, u64>>,
}

#[derive(Clone)]
struct WarnCounter(Arc<WarnInner>);

impl WarnCounter {
    fn install() -> Option<WarnCounter> {
        let counter = WarnCounter(Arc::new(WarnInner::default()));
        tracing::subscriber::set_global_default(counter.clone()).ok().map(|_| counter)
    }

    fn print(&self) {
        let warnings = self.0.warnings.lock().unwrap();
        println!("\n### 负载期间的告警与错误日志（按位置与内容开头归类）\n");
        if warnings.is_empty() {
            println!("没有。");
        }
        for (key, n) in warnings.iter() {
            println!("- {n} 次：{key}");
        }
    }
}

struct MessageVisitor(String);

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        } else if self.0.len() < 200 {
            self.0.push_str(&format!(" {}={value:?}", field.name()));
        }
    }
}

impl tracing::Subscriber for WarnCounter {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        let location = format!("{}:{}", event.metadata().file().unwrap_or("?"), event.metadata().line().unwrap_or(0));
        let key = format!("{} {location} {}", event.metadata().level(), visitor.0.chars().take(90).collect::<String>());
        *self.0.warnings.lock().unwrap().entry(key).or_insert(0) += 1;
    }
    fn enter(&self, _span: &tracing::span::Id) {}
    fn exit(&self, _span: &tracing::span::Id) {}
}

#[allow(dead_code)]
fn unused(_: PathBuf) {}
