//! #45 搬数据与回切对账的用例。旧库用 SQLite 版的夹具与规模造数（tests_scale::build_scale_data，数据全是虚构的），
//! 新库用 pg::testing::TestDb（没配 EI_TEST_PG_URL 时 PostgreSQL 用例跳过，CI 里 EI_REQUIRE_PG=1 不许跳过）。

use super::*;
use crate::pg::testing::TestDb;
use crate::tests::{Fixture, fixture};
use rusqlite::params;

/// 旧库：种子 + 小规模历史（12 台 × 40 天）+ 一条「执行中」任务 + 一条照片指纹 + 中文与特殊字符文本。
fn source_fixture() -> Fixture {
    let fx = fixture();
    crate::tests_scale::build_scale_data(&fx, 12, 40, 20);
    fx.connection.execute_batch("DROP TABLE scale_probe").expect("删测量探针表");
    fx.connection
        .execute(
            "INSERT INTO task_queue(kind, priority, subject, payload_json, state, attempts, enqueued_at, available_at, started_at) \
             VALUES ('photo', 1, '照片“甲”\\n换行', '{}', 'running', 1, '2026-12-13T08:00:00.000Z', '2026-12-13T08:00:00.000Z', '2026-12-13T08:00:01.000Z')",
            [],
        )
        .expect("执行中任务");
    fx.connection
        .execute(
            "INSERT INTO task_queue(kind, priority, payload_json, state, enqueued_at, available_at) VALUES ('import', 0, '{}', 'pending', '2026-12-13T08:00:00.000Z', '2026-12-13T08:00:00.000Z')",
            [],
        )
        .expect("待办任务");
    let fingerprints = crate::store::open_fingerprints(&fx.config).expect("指纹库");
    fingerprints
        .execute(
            "INSERT INTO photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid, biz_date, shift_key, received_at, sha256, recorded_at) \
             VALUES ('a.jpg','plate',1,'101-01',1,'u-1','2026-12-01','day','2026-12-01T08:30:00+08:00','00ff','2026-12-01T08:31:00+08:00')",
            [],
        )
        .expect("指纹");
    drop(fingerprints);
    fx.connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)").expect("检查点");
    fx
}

fn options(fx: &Fixture) -> Options {
    Options { sqlite_dir: fx.config.data_dir.clone(), workers: 4, dry_run: false }
}

fn sqlite_count(fx: &Fixture, source: Source, table: &str) -> u64 {
    let connection = open_source(&fx.config.data_dir, source).expect("开旧库");
    connection.query_row(&format!("SELECT COUNT(*) FROM {}", quote(table)), [], |r| r.get::<_, i64>(0)).expect("计数") as u64
}

fn error_text(result: anyhow::Result<impl std::fmt::Debug>) -> String {
    format!("{:#}", result.expect_err("应当报错"))
}

#[test]
fn 旧库表结构版本与本工具认的一致() {
    assert_eq!(crate::schema::main_migrations().last().expect("有迁移").version, EXPECTED_SQLITE_MAIN_VERSION, "旧版加了迁移：本工具要跟着核对表结构再改常量");
    assert_eq!(crate::schema::fingerprint_migrations().last().expect("有迁移").version, EXPECTED_SQLITE_FINGERPRINT_VERSION);
}

#[test]
fn 分段摘要对得上才算一致_对不上报主键范围() {
    let plan = TablePlan {
        source: Source::Main,
        name: "t".into(),
        columns: vec![Column { name: "id".into(), kind: Kind::Int }, Column { name: "v".into(), kind: Kind::Text }],
        primary_key: vec!["id".into()],
        identity: vec![],
        parents: BTreeSet::new(),
    };
    let digest = |rows: &[(i64, &str)]| {
        let mut chunker = Chunker::new(&plan);
        for (id, v) in rows {
            chunker.push(&[Cell::Int(*id), Cell::Text((*v).into())]);
        }
        chunker.finish()
    };
    let a = digest(&[(1, "甲"), (2, "乙")]);
    assert!(compare(&plan, &a, &digest(&[(1, "甲"), (2, "乙")])).is_ok());
    let why = compare(&plan, &a, &digest(&[(1, "甲"), (2, "丙")])).expect_err("改了一个值");
    assert!(why.contains("第 1 段") && why.contains("主键 1 至 2"), "{why}");
    let why = compare(&plan, &a, &digest(&[(1, "甲")])).expect_err("少一行");
    assert!(why.contains("对不上"), "{why}");
    // 空值与空串、整数与文本的编码不同
    let mut x = Chunker::new(&plan);
    x.push(&[Cell::Int(1), Cell::Null]);
    let mut y = Chunker::new(&plan);
    y.push(&[Cell::Int(1), Cell::Text(String::new())]);
    assert_ne!(x.finish().chunks, y.finish().chunks);
}

#[test]
fn 旧库文件被写过指纹就变() {
    let fx = fixture();
    let before = source_stamp(&fx.config.data_dir);
    std::thread::sleep(std::time::Duration::from_millis(20));
    fx.connection.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('t','a','b','c')", []).expect("写一条");
    assert_ne!(before, source_stamp(&fx.config.data_dir));
}

#[test]
fn 搬数校验一致_新版能直接用() {
    let Some(db) = TestDb::create() else { return };
    let fx = source_fixture();
    let migrator = db.migrator.clone();

    // 只读演练：读遍旧库、不写新库
    let dry = run(&migrator, &Options { dry_run: true, ..options(&fx) }).expect("只读演练");
    assert!(dry.total_rows > 1000, "规模数据应有上千行：{}", dry.total_rows);
    let task = dry.tables.iter().find(|t| t.table == "task_queue").expect("任务队列");
    assert_eq!(task.running_tasks_fixed, Some(1));
    let mut client = db.migrator_client();
    assert!(latest_move(&mut client).expect("查登记").is_none(), "只读演练不登记");
    assert_eq!(count_rows(&mut client, "submissions").expect("计数"), 0, "只读演练不写新库");

    // 正式搬
    let report = run(&migrator, &options(&fx)).expect("搬数");
    let plan = build_plan(&mut client, &fx.config.data_dir).expect("计划");
    for table in plan.tables() {
        let reported = report.tables.iter().find(|t| t.table == table.qualified()).expect("报告里有每张表");
        let expected = sqlite_count(&fx, table.source, &table.name);
        assert_eq!(reported.source_rows, expected, "{}", table.qualified());
        assert_eq!(count_rows(&mut client, &table.qualified()).expect("计数"), expected, "{}", table.qualified());
        assert!(!reported.digest.is_empty() || expected == 0, "{} 有摘要", table.qualified());
    }
    assert!(plan.tables().any(|t| t.qualified() == "fingerprints.photo_fingerprints"), "指纹库并进来");
    assert_eq!(count_rows(&mut client, "fingerprints.photo_fingerprints").expect("计数"), 1);
    // 搬完已收集统计信息（#47：不做的话开门后头一段时间查询计划走错）
    let analyzed: i64 = client
        .query_one("SELECT COUNT(*) FROM pg_class WHERE oid IN ('public.submissions'::regclass, 'public.submission_items'::regclass) AND reltuples > 0", &[])
        .expect("统计信息")
        .get(0);
    assert_eq!(analyzed, 2, "搬完后 submissions、submission_items 都做过 ANALYZE");
    let row = latest_move(&mut client).expect("查登记").expect("有登记");
    assert!(row.copied_at.is_some() && row.verified_at == report.verified_at);
    let json: String = client.query_one("SELECT report_json FROM data_moves WHERE id=$1", &[&row.id]).expect("报告").get(0);
    assert!(json.contains("\"submissions\""));

    // 执行中任务记上已过期的租约，新版第一轮就回收
    let lease: (Option<String>, Option<String>) = client
        .query_one("SELECT claimed_by, lease_until FROM task_queue WHERE state='running'", &[])
        .map(|r| (r.get(0), r.get(1)))
        .expect("执行中任务");
    assert_eq!(lease, (Some(MIGRATION_CLAIMER.into()), Some(EXPIRED_LEASE.into())));
    let pending_lease: Option<String> = client.query_one("SELECT lease_until FROM task_queue WHERE state='pending'", &[]).expect("待办").get(0);
    assert_eq!(pending_lease, None);

    // 自增编号推过了最大值：应用账号新插一行不撞主键
    let max_audit: i64 = client.query_one("SELECT MAX(id) FROM audit_log", &[]).expect("最大编号").get(0);
    let mut app = db.app_client();
    let new_id: i64 = app
        .query_one("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('2026-12-14T00:00:00+08:00','测试','切换后','x') RETURNING id", &[])
        .expect("应用账号写留痕")
        .get(0);
    assert!(new_id > max_audit);
    let new_device: i64 = app
        .query_one(
            "INSERT INTO devices(code, name, division, team, category, qr_token, created_at) VALUES ('ZZ-0001','虚构','虚构事业部','甲班','虚构类','zz-token-1','2026-12-14T00:00:00+08:00') RETURNING id",
            &[],
        )
        .expect("新设备")
        .get(0);
    let max_device: i64 = client.query_one("SELECT MAX(id) FROM devices WHERE code <> 'ZZ-0001'", &[]).expect("最大编号").get(0);
    assert!(new_device > max_device);

    // 主系统能启动（校验通过后不再拦）；新版读路径读得出搬来的数据
    crate::pg::migrate::check_no_unfinished_move(&mut app).expect("校验过了可以启动");
    let sqlite_submissions = sqlite_count(&fx, Source::Main, "submissions") as i64;
    let pg_submissions: i64 = app.query_one("SELECT COUNT(*) FROM submissions WHERE record_state='current'", &[]).expect("应用账号读").get(0);
    let sqlite_current: i64 = fx.connection.query_row("SELECT COUNT(*) FROM submissions WHERE record_state='current'", [], |r| r.get(0)).expect("旧库");
    assert_eq!(pg_submissions, sqlite_current);
    assert!(sqlite_submissions > 0);

    // 已校验通过的不许再搬
    let why = error_text(run(&migrator, &options(&fx)));
    assert!(why.contains("已在") && why.contains("校验通过"), "{why}");
    // 再校验：切换后新库有了新数据，就对不上了（校验只在开门前有意义）
    let why = error_text(verify_only(&migrator, &options(&fx)));
    assert!(why.contains("对不上"), "{why}");
}

#[test]
fn 断点续搬_已搬一致的表跳过_被改过的表报错() {
    let Some(db) = TestDb::create() else { return };
    let fx = source_fixture();
    let migrator = db.migrator.clone();
    let mut client = db.migrator_client();
    let plan = build_plan(&mut client, &fx.config.data_dir).expect("计划");
    let source_dir = canonical_dir(&fx.config.data_dir).expect("目录");
    // 模拟上次搬到一半：登记了、第一层搬完了，之后断了
    client.execute("INSERT INTO data_moves(source_dir, started_at) VALUES ($1, 'x')", &[&source_dir]).expect("登记");
    for table in &plan.levels[0] {
        copy_table(&migrator, &fx.config.data_dir, table).expect("搬第一层");
    }
    // 半截时主系统拒绝启动，应用账号也改不了登记
    let mut app = db.app_client();
    let why = error_text(crate::pg::migrate::check_no_unfinished_move(&mut app));
    assert!(why.contains("还没做完"), "{why}");
    assert!(app.execute("UPDATE data_moves SET verified_at='x'", &[]).is_err(), "应用账号对登记只读");
    let report = run(&migrator, &options(&fx)).expect("续搬");
    for table in &plan.levels[0] {
        let entry = report.tables.iter().find(|t| t.table == table.qualified()).expect("有");
        let rows = sqlite_count(&fx, table.source, &table.name);
        assert_eq!(entry.action, if rows == 0 { "empty" } else { "skipped" }, "{}", table.qualified());
    }
    assert!(report.tables.iter().any(|t| t.action == "copied"));
    crate::pg::migrate::check_no_unfinished_move(&mut app).expect("续搬完可以启动");

    // 另一个库：上次搬进去的表被人改过 → 续搬报错，指出哪张表
    let Some(db2) = TestDb::create() else { return };
    let mut client2 = db2.migrator_client();
    client2.execute("INSERT INTO data_moves(source_dir, started_at) VALUES ($1, 'x')", &[&source_dir]).expect("登记");
    for level in &plan.levels {
        for table in level {
            copy_table(&db2.migrator, &fx.config.data_dir, table).expect("搬一层");
        }
        if level.iter().any(|t| t.name == "devices") {
            break;
        }
    }
    client2.execute("UPDATE devices SET name='被改过' WHERE id=(SELECT MIN(id) FROM devices)", &[]).expect("改一行");
    let why = error_text(run(&db2.migrator, &options(&fx)));
    assert!(why.contains("devices") && why.contains("对不上"), "{why}");
}

#[test]
fn 新库不空或旧库多出表或类型放不下_都拒绝() {
    let Some(db) = TestDb::create() else { return };
    let fx = source_fixture();
    // 新库已有数据（没有登记）
    let mut client = db.migrator_client();
    client.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('t','a','b','c')", &[]).expect("写一条");
    let why = error_text(run(&db.migrator, &options(&fx)));
    assert!(why.contains("audit_log") && why.contains("已有数据"), "{why}");
    assert!(latest_move(&mut client).expect("查").is_none(), "拒绝时不登记");

    // 旧库有新库没有的表
    let Some(db) = TestDb::create() else { return };
    fx.connection.execute_batch("CREATE TABLE stray_table(id INTEGER PRIMARY KEY); INSERT INTO stray_table VALUES (1);").expect("多一张表");
    let why = error_text(run(&db.migrator, &Options { dry_run: true, ..options(&fx) }));
    assert!(why.contains("stray_table"), "{why}");
    fx.connection.execute_batch("DROP TABLE stray_table").expect("删");

    // 整数列里存了文本（SQLite 不拦，新库放不下）：指出表、列、第几行
    fx.connection
        .execute("INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) VALUES (1, ?, 'x', 'x', 'x', 'low')", params!["不是数字"])
        .expect("塞一个文本");
    let why = error_text(run(&db.migrator, &Options { dry_run: true, ..options(&fx) }));
    assert!(why.contains("flags.device_id"), "{why}");
}

#[test]
fn 有恢复中标记或旧库版本不对_拒绝开搬() {
    let Some(db) = TestDb::create() else { return };
    let fx = source_fixture();
    std::fs::write(fx.config.data_dir.join(crate::restore::MAINTENANCE_FLAG_FILE), "x").expect("立标记");
    let why = error_text(run(&db.migrator, &options(&fx)));
    assert!(why.contains("恢复中"), "{why}");
    std::fs::remove_file(fx.config.data_dir.join(crate::restore::MAINTENANCE_FLAG_FILE)).expect("撤标记");
    fx.connection.execute("DELETE FROM schema_migrations WHERE version=?", [EXPECTED_SQLITE_MAIN_VERSION]).expect("假装旧版没升级");
    let why = error_text(run(&db.migrator, &options(&fx)));
    assert!(why.contains("第 12 版"), "{why}");
}

#[test]
fn 回切清单列出切换后入账的记录_旧版恢复后逐条核对() {
    let Some(db) = TestDb::create() else { return };
    let fx = source_fixture();
    let report = run(&db.migrator, &options(&fx)).expect("搬数");
    let switched = report.verified_at.clone().expect("切换时刻");
    // 切换后新版从摆渡收进两条、管理端做了一次操作
    let mut app = db.app_client();
    let later = "2999-01-01T00:00:00+08:00";
    for uuid in ["after-1", "after-2"] {
        app.execute(
            "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, detail, created_at) VALUES ('p','pkg-after.bin',$1,'submission','入账','',$2)",
            &[&uuid, &later],
        )
        .expect("入账记录");
    }
    app.execute(
        "INSERT INTO ferry_records(pkg_id, filename, submission_uuid, record_kind, result, detail, created_at) VALUES ('p','pkg-after.bin','dup-1','submission','重复','',$1)",
        &[&later],
    )
    .expect("重复记录");
    app.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ($1,'甲','改设备','x')", &[&later]).expect("操作");
    let mut client = db.migrator_client();
    let list = rollback::build_list(&mut client).expect("清单");
    assert_eq!(list.switched_at, switched);
    assert_eq!(list.imported.iter().cloned().collect::<Vec<_>>(), vec!["after-1".to_string(), "after-2".to_string()]);
    assert_eq!(list.audit_after, 1);
    assert_eq!(list.packages_after, 1);
    let dir = tempfile::tempdir().expect("临时目录");
    let file = dir.path().join("rollback.txt");
    list.write(&file).expect("写清单");

    // 旧版恢复重放后：一条回来了、一条没回来（过了归档保留期）→ 报缺
    let device = fx.device("101-01");
    fx.connection
        .execute(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             VALUES ('after-1', ?, '2999-01-01', 'day', 1, 'current', '虚构', ?, 'ontime', ?, 'collector', ?)",
            params![device.id, later, later, device.division],
        )
        .expect("重放回来一条");
    let outcome = rollback::verify_list(&fx.config.data_dir, &file).expect("核对");
    assert_eq!(outcome.expected, 2);
    assert_eq!(outcome.missing, vec!["after-2".to_string()]);
    assert!(outcome.to_text().contains("after-2"));
}

#[test]
fn 没搬过的库不能列回切清单() {
    let Some(db) = TestDb::create() else { return };
    let why = error_text(rollback::build_list(&mut db.migrator_client()));
    assert!(why.contains("没有搬数登记"), "{why}");
}

/// 规模实测（交付记录引用）：默认 300 台 × 1095 天（三年）× 每天三班的虚构历史，搬数与校验各要多久。
/// 测量用，默认不跑；务必 release：
///   EI_TEST_PG_URL=… cargo test --release -p ei-main 规模实测 -- --ignored --nocapture
/// 规模可用 EI_SCALE_DEVICES、EI_SCALE_DAYS 调；并发路数 EI_MOVE_WORKERS（默认 4）。
#[test]
#[ignore = "规模实测，手动运行：cargo test --release -p ei-main 规模实测 -- --ignored --nocapture"]
fn 规模实测_三年数据搬数与校验耗时() {
    let Some(db) = TestDb::create() else { return };
    let number = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default);
    let (devices, days, workers) = (number("EI_SCALE_DEVICES", 300), number("EI_SCALE_DAYS", 1095), number("EI_MOVE_WORKERS", DEFAULT_WORKERS));
    let fx = fixture();
    let started = Instant::now();
    crate::tests_scale::build_scale_data(&fx, devices, days, 2000);
    fx.connection.execute_batch("DROP TABLE scale_probe; PRAGMA wal_checkpoint(TRUNCATE);").expect("收尾");
    drop(crate::store::open_fingerprints(&fx.config).expect("指纹库"));
    println!("造数用时 {:.1} 秒", started.elapsed().as_secs_f64());
    let size = |name: &str| std::fs::metadata(fx.config.data_dir.join(name)).map(|m| m.len()).unwrap_or(0);
    println!("旧库大小：main.db {:.1} MB，fingerprints.db {:.1} MB", size("main.db") as f64 / 1e6, size("fingerprints.db") as f64 / 1e6);
    let dry_started = Instant::now();
    run(&db.migrator, &Options { sqlite_dir: fx.config.data_dir.clone(), workers, dry_run: true }).expect("只读演练");
    println!("只读演练 {:.1} 秒", dry_started.elapsed().as_secs_f64());
    let report = run(&db.migrator, &Options { sqlite_dir: fx.config.data_dir.clone(), workers, dry_run: false }).expect("搬数");
    print!("{}", report.to_text());
    let verify_started = Instant::now();
    let mut client = db.migrator_client();
    client.execute("UPDATE data_moves SET verified_at=NULL", &[]).expect("为再测一次校验清掉切换时刻");
    verify_only(&db.migrator, &Options { sqlite_dir: fx.config.data_dir.clone(), workers, dry_run: false }).expect("单独校验");
    println!("单独再校验一遍 {:.1} 秒（{workers} 路）", verify_started.elapsed().as_secs_f64());
    let pg_size: i64 = client.query_one("SELECT pg_database_size(current_database())", &[]).expect("库大小").get(0);
    println!("新库大小 {:.1} MB", pg_size as f64 / 1e6);
}
