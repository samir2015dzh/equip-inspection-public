//! #36 点检数据满保留期到期清理的用例（PostgreSQL；没配 EI_TEST_PG_URL 时跳过，CI 里 EI_REQUIRE_PG=1 不许跳过）。
//! 覆盖：到期边界（满三年前一天不清、当天起清）、清什么与扣下什么、护栏（应用账号删不了、迁移账号不开清理开关也删不了）、
//! 备份关、中途停止后接着清结果一致、清理与网页写操作并发（记最长等锁）、已清理月份提示。
//! 规模测量另见末尾的 #[ignore] 用例（手动 release 跑）。

use crate::devices::{self, NewDevice};
use crate::pg::testing::TestDb;
use crate::pg::write_tx;
use crate::retention::{self, RetentionPolicy, pg as purge};
use chrono::NaiveDate;
use ei_core::calendar::inspection_month_of;
use postgres::{Client, NoTls};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn day(text: &str) -> NaiveDate {
    text.parse().expect("日期")
}

/// 「今天」：2026-12-14，保留 3 年 → 2023-11-20 及以前到期（2023-10-21 ~ 2023-11-20 这个点检月是最后一个到期月）。
const TODAY: &str = "2026-12-14";

fn policy() -> RetentionPolicy {
    RetentionPolicy { window: None, pause: Duration::ZERO, batch_shifts: 2, threads: 2, ..RetentionPolicy::default() }
}

struct Env {
    test_db: TestDb,
    config: crate::MainConfig,
    _dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Option<Env> {
        let test_db = TestDb::create()?;
        let dir = tempfile::tempdir().expect("临时目录");
        let config = crate::tests_pgweb::test_config(dir.path());
        std::fs::create_dir_all(&config.data_dir).expect("数据目录");
        Some(Env { test_db, config, _dir: dir })
    }
    fn app(&self) -> Client {
        self.test_db.app_client()
    }
    fn migrator(&self) -> Client {
        self.test_db.migrator_client()
    }
    fn connect(&self) -> impl Fn() -> anyhow::Result<Client> + Sync + use<> {
        let config = self.test_db.migrator.clone();
        move || Ok(config.connect(NoTls)?)
    }
    fn count(&self, sql: &str) -> i64 {
        self.app().query_one(sql, &[]).expect(sql).get(0)
    }
    fn device(&self, code: &str) -> i64 {
        let new = NewDevice {
            code: code.into(),
            name: "演示车床".into(),
            division: "精密加工事业部".into(),
            team: "一班组".into(),
            category: "车床".into(),
            template_id: None,
            shift_plan: None,
            status: None,
        };
        write_tx(&mut self.app(), "建档", |tx| devices::pg::create_device(tx, &new, "测试", day("2023-01-01"))).expect("建档")
    }
    /// 写一条备份记录（成功/失败，距今若干小时）。
    fn backup(&self, state: &str, hours_ago: f64) {
        let ops = crate::backup::open_ops(&self.config).expect("备份操作库");
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() - hours_ago * 3600.0;
        ops.execute(
            "INSERT INTO backup_runs(id, trigger, started_at, started_epoch, state) VALUES (?1, 'scheduled', ?2, ?3, ?4)",
            rusqlite::params![format!("b{epoch}"), format!("{hours_ago} 小时前"), epoch, state],
        )
        .expect("备份记录");
    }
    fn run(&self, policy: &RetentionPolicy, today: &str, stop: &(dyn Fn() -> bool + Sync)) -> purge::RoundReport {
        purge::run_round(&self.config, &self.connect(), policy, day(today), "测试", stop).expect("清理一轮")
    }
}

/// 插一条点检记录（带两个点检项），返回编号。
fn submission(c: &mut Client, device: i64, date: &str, shift: &str, version: i64, state: &str) -> i64 {
    let id: i64 = c
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             VALUES ($1,$2,$3,$4,$5,$6,'张三',$3 || 'T08:30:00+08:00','on_time',$3 || 'T08:31:00+08:00','采集端','精密加工事业部') RETURNING id",
            &[&format!("u-{device}-{date}-{shift}-{version}"), &device, &date, &shift, &version, &state],
        )
        .expect("点检记录")
        .get(0);
    for name in ["主轴", "导轨"] {
        c.execute("INSERT INTO submission_items(submission_id, item_name, status) VALUES ($1,$2,'正常')", &[&id, &name]).expect("点检项");
    }
    id
}

fn flag(c: &mut Client, submission: i64, device: i64, reviewed: bool) -> i64 {
    let id: i64 = c
        .query_one(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at) VALUES ($1,$2,'k','d','t','low',$3) RETURNING id",
            &[&submission, &device, &if reviewed { Some("2023-11-15T00:00:00+08:00") } else { None }],
        )
        .expect("标红")
        .get(0);
    if reviewed {
        c.execute("INSERT INTO flag_reviews(flag_id, stage, actor, note, created_at) VALUES ($1,'事业部复核','李四','ok','2023-11-15T10:00:00+08:00')", &[&id]).expect("复核留痕");
    }
    id
}

fn event(c: &mut Client, device: i64, state: &str, closed_at: Option<&str>, opened_by: Option<i64>) -> i64 {
    c.query_one(
        "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at, closed_at, state, division) \
         VALUES ($1,1,'主轴','2023-11-01T08:00:00+08:00',$2,'2023-11-01T08:00:00+08:00',$3,$4,'精密加工事业部') RETURNING id",
        &[&device, &opened_by, &closed_at, &state],
    )
    .expect("事件")
    .get(0)
}

fn photo(env: &Env, c: &mut Client, name: &str, device: i64, submission: i64) -> std::path::PathBuf {
    c.execute(
        "INSERT INTO photo_files(name, kind, device_id, submission_id, partition, original_bytes, stored_at) VALUES ($1,'plate',$2,$3,'2023-11',3,'t')",
        &[&name, &device, &submission],
    )
    .expect("照片登记");
    let path = crate::photos::original_path(&env.config, "2023-11", name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"jpg").unwrap();
    path
}

/// 各表某设备的行数。
fn left(env: &Env, device: i64) -> Vec<(String, i64)> {
    let mut c = env.app();
    [
        "submissions",
        "flags",
        "record_queries",
        "record_corrections",
        "photo_files",
        "shift_exceptions",
        "missed_shift_verdicts",
        "shift_hour_entries",
        "abnormal_events",
        "held_records",
        "post_close_revisions",
        "item_event_migrations",
    ]
    .iter()
    .map(|t| (t.to_string(), c.query_one(&format!("SELECT count(*) FROM {t} WHERE device_id=$1"), &[&device]).unwrap().get(0)))
    .collect()
}

fn n(list: &[(String, i64)], table: &str) -> i64 {
    list.iter().find(|(t, _)| t == table).map(|(_, n)| *n).unwrap()
}

#[test]
fn 到期边界_截止日与点检月() {
    // 12-20 前看上一个点检月，21 日起本月 20 日截止的点检月也到期
    assert_eq!(retention::cutoff_day(day("2026-12-14"), 3), day("2023-11-20"));
    assert_eq!(retention::cutoff_day(day("2026-12-20"), 3), day("2023-11-20"));
    assert_eq!(retention::cutoff_day(day("2026-12-21"), 3), day("2023-12-20"));
    let month = inspection_month_of(day("2023-11-10"));
    assert_eq!(retention::due_on(&month, 3), day("2026-11-21"));
    assert_eq!(retention::due_on(&inspection_month_of(day("2023-11-25")), 3), day("2026-12-21"));
}

#[test]
fn 到期清理_清什么_扣下什么_护栏_续做与提示() {
    let Some(env) = Env::new() else { return };
    let mut c = env.app();
    let (a, b, other) = (env.device("101-01"), env.device("101-02"), env.device("101-03"));

    // 到期月（2023-10-21 ~ 2023-11-20）里 a 的数据
    let s1_old = submission(&mut c, a, "2023-11-10", "early", 1, "superseded");
    let s1 = submission(&mut c, a, "2023-11-10", "early", 2, "current");
    flag(&mut c, s1, a, true);
    c.execute("INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at, resolved_by, resolved_at, resolution) VALUES ($1,$2,'?','王五','2023-11-15T10:00:00+08:00','李四','2023-11-15T10:00:00+08:00','ok')", &[&s1, &a]).unwrap();
    c.execute(
        "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
         VALUES ($1,$2,$3,'2023-11-10','early','后台更正','李四','r','2023-11-15T10:00:00+08:00','c')",
        &[&s1, &s1_old, &a],
    )
    .unwrap();
    c.execute(
        "INSERT INTO post_close_revisions(month_label, device_id, submission_id, revised_submission_id, reason, changes, requested_by, requested_at) VALUES ('m',$1,$2,$2,'r','c','李四','2023-11-15T10:00:00+08:00')",
        &[&a, &s1_old],
    )
    .unwrap();
    let photo_path = photo(&env, &mut c, "p1.jpg", a, s1);
    let s2 = submission(&mut c, a, "2023-11-11", "early", 1, "current");
    let unreviewed = flag(&mut c, s2, a, false); // 待复核：扣下
    c.execute("INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division) VALUES ($1,'2023-11-12','early','停机','张三','t','采集端申报','精密加工事业部')", &[&a]).unwrap();
    c.execute("INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division) VALUES ($1,'2023-11-13','early','t','精密加工事业部')", &[&a]).unwrap();
    // 补填的工时跟着那一班走：2023-11-13 的一起清，被扣下的 2023-11-11 早班留着
    for (uuid, day) in [("hours-1", "2023-11-13"), ("hours-2", "2023-11-11")] {
        c.execute(
            "INSERT INTO shift_hour_entries(submission_uuid, device_id, biz_date, shift_key, run_hours, signer, received_at, imported_at, division) VALUES ($1,$2,$3,'early',7,'张三','t','t','精密加工事业部')",
            &[&uuid, &a, &day],
        )
        .unwrap();
    }
    let e1 = event(&mut c, a, "closed", Some("2023-11-10T09:00:00+08:00"), Some(s1));
    c.execute(
        "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id, opened_at, division, migrated_by, migrated_at, reason) VALUES ($1,1,'甲',2,'乙',$2,'t','一部','管理员','2023-11-15T10:00:00+08:00','删项')",
        &[&a, &e1],
    )
    .unwrap();
    let e2 = event(&mut c, a, "closed", Some("2023-11-11T09:00:00+08:00"), Some(s2)); // 被扣下的记录引用着：扣下
    let e3 = event(&mut c, a, "open", None, None); // 进行中：扣下
    for (uuid, state, at) in [("h1", "released", "2023-11-05T08:00:00+08:00"), ("h2", "pending", "2023-11-06T08:00:00+08:00")] {
        c.execute(
            "INSERT INTO held_records(submission_uuid, record_kind, device_id, division, reason, record_json, held_at, state) VALUES ($1,'k',$2,'d','r','{}',$3,$4)",
            &[&uuid, &a, &at, &state],
        )
        .unwrap();
    }
    // 下一个点检月（2023-11-25，还没到期）
    let s_next = submission(&mut c, a, "2023-11-25", "early", 1, "current");
    // b：到期月里一班 + 更早一个点检月一班；更早那个月有汇总包与期后调整
    submission(&mut c, b, "2023-11-01", "mid", 1, "current");
    submission(&mut c, b, "2023-10-01", "mid", 1, "current");
    let old_label = inspection_month_of(day("2023-10-01")).label();
    let due_label = inspection_month_of(day("2023-11-01")).label();
    for label in [&old_label, &due_label] {
        let file = format!("pkg-{}.xlsx", &label[..10]);
        c.execute("INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ($1,$2,'t','系统')", &[label, &file]).unwrap();
        c.execute("INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note) VALUES ($1,1,$2,'2023-11-15T10:00:00+08:00','系统','封账版')", &[label, &file]).unwrap();
        c.execute("INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES ($1,'晚到','d','系统','2023-11-15T10:00:00+08:00')", &[label]).unwrap();
        std::fs::create_dir_all(crate::monthly_package::monthly_dir(&env.config)).unwrap();
        std::fs::write(crate::monthly_package::monthly_dir(&env.config).join(&file), b"x").unwrap();
    }
    // 批量免检批次：整段在到期月里，名下一条免检
    let batch: i64 = c
        .query_one(
            "INSERT INTO exemption_batches(scope_kind, scope_text, first_date, first_shift, last_date, last_shift, reason, device_count, shift_count, skipped_count, created_by, created_at) \
             VALUES ('devices','101-02','2023-11-02','early','2023-11-03','early','检修',1,1,0,'李四','2023-11-15T10:00:00+08:00') RETURNING id",
            &[],
        )
        .unwrap()
        .get(0);
    c.execute("INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, batch_id) VALUES ($1,'2023-11-02','early','检修','李四','t','后台申报','精密加工事业部',$2)", &[&b, &batch]).unwrap();
    c.execute("INSERT INTO exemption_terminations(batch_id, from_date, from_shift, revoked_count, note, terminated_by, terminated_at) VALUES ($1,'2023-11-03','early',0,'n','李四','t')", &[&batch]).unwrap();
    // 不到期的设备数据
    submission(&mut c, other, "2026-12-01", "early", 1, "current");

    // 护栏：应用账号没有删除权限；迁移账号不开清理开关也删不了；开了开关也不许改
    for table in ["record_corrections", "flag_reviews", "record_queries", "post_close_adjustments", "monthly_package_files", "exemption_batches"] {
        let error = c.execute(&format!("DELETE FROM {table}"), &[]).expect_err(table);
        assert_eq!(error.code(), Some(&postgres::error::SqlState::INSUFFICIENT_PRIVILEGE), "{table}");
        let error = env.migrator().execute(&format!("DELETE FROM {table}"), &[]).expect_err(table);
        assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"), "{table}：{error}");
    }
    let mut m = env.migrator();
    let mut tx = m.transaction().unwrap();
    tx.batch_execute("SET LOCAL ei.retention_purge = 'on'").unwrap();
    let error = tx.execute("UPDATE record_corrections SET reason = reason", &[]).expect_err("不许改");
    assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"));
    drop(tx);
    // 应用账号连接跑清理：拒绝
    let app_config = env.test_db.app.clone();
    let refused = purge::run_round(&env.config, &move || Ok(app_config.connect(NoTls)?), &policy(), day(TODAY), "测试", &|| false);
    assert!(refused.is_err_and(|e| e.to_string().contains("迁移账号")));

    // 备份关：没备份、备份失败、备份太旧都不清
    assert!(env.run(&policy(), TODAY, &|| false).skipped.unwrap().contains("还没有任何备份"));
    env.backup("ok", 300.0);
    assert!(env.run(&policy(), TODAY, &|| false).skipped.unwrap().contains("超过 192 小时"));
    env.backup("failed", 3.0);
    env.backup("running", 0.5); // 正在跑的不算
    assert!(env.run(&policy(), TODAY, &|| false).skipped.unwrap().contains("没有成功"));
    env.backup("ok", 2.0);

    // 到期前一天（2026-11-20）：最后一个到期月是 2023-09-21 ~ 2023-10-20，到期月 2023-10-21 起的不清
    let report = env.run(&policy(), "2026-11-20", &|| false);
    assert!(report.skipped.is_none(), "{report:?}");
    assert_eq!(report.months.len(), 1);
    assert_eq!(n(&left(&env, a), "submissions"), 4, "a 的数据都在 2023-10-21 以后，不清");
    assert_eq!(env.count(&format!("SELECT count(*) FROM submissions WHERE device_id={b}")), 1, "b 更早那个月清掉");
    assert_eq!(env.count(&format!("SELECT count(*) FROM monthly_packages WHERE month_label='{old_label}'")), 0, "更早那个月没有扣下：汇总包一起清");
    assert_eq!(env.count(&format!("SELECT count(*) FROM post_close_adjustments WHERE month_label='{old_label}'")), 1, "期后调整是留痕：缺省永久保留");
    assert_eq!(env.count(&format!("SELECT count(*) FROM monthly_package_files WHERE month_label='{old_label}'")), 1, "汇总包版本登记是留痕：留着");
    assert!(!crate::monthly_package::monthly_dir(&env.config).join(format!("pkg-{}.xlsx", &old_label[..10])).exists());

    // 当天（2026-11-21）起到期月也清；中途停一次（第一次是逐月检查，第二次放一批，第三次起停），下一轮接着清
    let checks = AtomicUsize::new(0);
    let stop_after_one = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
    let mut single = policy();
    single.threads = 1;
    let report = env.run(&single, "2026-11-21", &stop_after_one);
    let last = report.months.last().expect("到期月");
    assert!(last.label == due_label && !last.done && last.batches == 1, "中途停了：{report:?}");
    let status: String = env.app().query_one("SELECT status FROM retention_purges WHERE month_label=$1", &[&due_label]).unwrap().get(0);
    assert_eq!(status, "running");
    let report = env.run(&policy(), TODAY, &|| false);
    assert!(report.months.iter().all(|m| m.done), "{report:?}");

    let after = left(&env, a);
    assert_eq!(n(&after, "submissions"), 2, "扣下待复核的一班 + 没到期的一班");
    for table in ["photo_files", "shift_exceptions", "missed_shift_verdicts", "held_records", "shift_hour_entries"] {
        assert_eq!(n(&after, table), if matches!(table, "held_records" | "shift_hour_entries") { 1 } else { 0 }, "{table}：{after:?}");
    }
    // 留痕表缺省永久保留（项目方 2026-12-14 定）：点检数据清了，留痕还在
    for table in ["record_queries", "record_corrections", "post_close_revisions", "item_event_migrations"] {
        assert_eq!(n(&after, table), 1, "{table}：{after:?}");
    }
    assert_eq!(n(&after, "flags"), 1, "只剩待复核那条");
    assert_eq!(n(&after, "abnormal_events"), 2, "被扣下的记录引用着的 + 进行中的");
    let kept: Vec<i64> = env.app().query("SELECT id FROM abnormal_events WHERE device_id=$1 ORDER BY id", &[&a]).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(kept, vec![e2, e3]);
    assert!(env.count(&format!("SELECT count(*) FROM submissions WHERE id IN ({s1},{s1_old})")) == 0 && env.count(&format!("SELECT count(*) FROM submissions WHERE id IN ({s2},{s_next})")) == 2);
    assert!(!photo_path.exists(), "照片文件随登记一起删");
    assert_eq!(env.count("SELECT count(*) FROM flag_reviews"), 1, "复核留痕留着");
    assert_eq!(env.count(&format!("SELECT count(*) FROM submissions WHERE device_id={b}")), 0);
    assert_eq!(env.count("SELECT count(*) FROM exemption_batches") + env.count("SELECT count(*) FROM exemption_terminations"), 2, "批量免检批次是留痕：留着");
    assert_eq!(env.count(&format!("SELECT count(*) FROM shift_exceptions WHERE device_id={b}")), 0, "批次名下的免检条目是点检数据：清掉");
    assert_eq!(env.count(&format!("SELECT count(*) FROM monthly_packages WHERE month_label='{due_label}'")), 1, "到期月还扣着班次：汇总包留着");
    assert_eq!(env.count(&format!("SELECT count(*) FROM submissions WHERE device_id={other}")), 1, "不到期的不动");
    assert_eq!(env.count("SELECT count(*) FROM submission_items WHERE submission_id NOT IN (SELECT id FROM submissions)"), 0);

    // 登记：条数与中途停那次加起来不重不漏；扣下说明写明原因；留痕记了执行
    let row = env.app().query_one("SELECT status, counts_json, kept_shifts, kept_detail, rounds FROM retention_purges WHERE month_label=$1", &[&due_label]).unwrap();
    let counts: serde_json::Value = serde_json::from_str(&row.get::<_, String>(1)).unwrap();
    assert_eq!(row.get::<_, String>(0), "done");
    assert_eq!(
        (counts["submissions"].as_i64(), counts["submission_items"].as_i64(), counts["abnormal_events"].as_i64(), counts["held_records"].as_i64(), counts["flag_reviews"].as_i64()),
        (Some(3), Some(6), Some(1), Some(1), None),
        "{counts}"
    );
    assert_eq!(row.get::<_, i64>(2), 1);
    let detail: String = row.get(3);
    assert!(detail.contains("标红待复核 1 班") && detail.contains("异常事件 1 条") && detail.contains("拦截区待处理 1 条"), "{detail}");
    assert!(env.count("SELECT count(*) FROM audit_log WHERE action='到期清理'") >= 3);
    // 应用账号能读登记、不能改
    assert!(c.execute("DELETE FROM retention_purges", &[]).is_err());

    // 同一天再跑：今天收过尾的月份不复查，什么都不删
    let report = env.run(&policy(), TODAY, &|| false);
    assert_eq!(report.total(), 0, "{report:?}");

    // 待复核那条复核掉之后，下一天再清：那一班、引用它的事件与到期月的汇总包一并清
    c.execute("UPDATE flags SET reviewed_at='t', reviewer='李四' WHERE id=$1", &[&unreviewed]).unwrap();
    let report = env.run(&policy(), "2026-12-15", &|| false);
    assert!(report.total() > 0, "{report:?}");
    let after = left(&env, a);
    assert_eq!((n(&after, "submissions"), n(&after, "abnormal_events"), n(&after, "flags")), (1, 1, 0));
    assert_eq!(env.count(&format!("SELECT count(*) FROM monthly_packages WHERE month_label='{due_label}'")), 0);
    assert_eq!(env.count(&format!("SELECT count(*) FROM post_close_adjustments WHERE month_label='{due_label}'")), 1);

    // 提示：查询起日落在已清理范围内才提示
    let mut c = env.app();
    let notice = purge::notice_for(&mut c, day("2023-11-01")).unwrap().expect("提示");
    assert!(notice.contains("2023-11-20 及以前"), "{notice}");
    assert!(purge::notice_for(&mut c, day("2023-11-21")).unwrap().is_none());

    // dry-run 与确认词
    let connect = env.connect();
    let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    purge::cli_with(&env.config, &connect, &policy(), day("2027-01-01"), &args(&["plan"])).unwrap();
    purge::cli_with(&env.config, &connect, &policy(), day("2027-01-01"), &args(&["status"])).unwrap();
    assert!(purge::cli_with(&env.config, &connect, &policy(), day("2027-01-01"), &args(&["run", "--operator", "运维员", "--confirm", "随便"])).is_err());
    assert_eq!(env.count(&format!("SELECT count(*) FROM submissions WHERE id={s_next}")), 1, "dry-run 与确认词不符都不清");
    purge::cli_with(&env.config, &connect, &policy(), day("2027-01-01"), &args(&["run", "--operator", "运维员", "--confirm", retention::CONFIRM_WORD])).unwrap();
    assert_eq!(env.count(&format!("SELECT count(*) FROM submissions WHERE id={s_next}")), 0, "2023-11-25 那个点检月 2026-12-21 起到期");
    assert!(env.count("SELECT count(*) FROM retention_purges WHERE executed_by LIKE '运维员%'") >= 1);
    assert_eq!(env.count("SELECT count(*) FROM retention_trail_purges"), 0, "没设留痕保留期：一行留痕都没清");

    // 留痕表与操作留痕总账设了保留年数（项目方 2026-12-14 定可选）：按记录日期满期、关联点检数据已不在的才清
    let s_live = submission(&mut c, other, "2026-12-02", "early", 1, "current");
    c.execute("INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at, resolved_by, resolved_at, resolution) VALUES ($1,$2,'?','王五','2023-01-05T08:00:00+08:00','李四','t','ok')", &[&s_live, &other]).unwrap();
    for (ts, action) in [("2023-01-05T08:00:00+08:00", "老操作"), ("2025-06-01T08:00:00+08:00", "新操作")] {
        c.execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ($1,'测试',$2,'')", &[&ts, &action]).unwrap();
    }
    let mut with_trail = policy();
    with_trail.trail_years = Some(3);
    with_trail.audit_years = Some(3);
    purge::cli_with(&env.config, &connect, &with_trail, day("2027-01-01"), &args(&["plan"])).unwrap();
    let report = env.run(&with_trail, "2027-01-01", &|| false);
    let trail = report.trails.iter().find(|t| t.kind == "trail").expect("留痕表清了一轮");
    assert!(!trail.interrupted && trail.total() > 0, "{report:?}");
    for table in ["flag_reviews", "record_corrections", "post_close_revisions", "item_event_migrations", "exemption_batches", "exemption_terminations", "post_close_adjustments", "monthly_package_files"] {
        assert_eq!(env.count(&format!("SELECT count(*) FROM {table}")), 0, "{table}：满期且关联点检数据已不在");
    }
    assert_eq!(env.count("SELECT count(*) FROM record_queries"), 1, "关联的点检记录还在的疑问不清，哪怕记录日期早");
    assert_eq!(env.count("SELECT count(*) FROM audit_log WHERE action='老操作'"), 0);
    assert_eq!(env.count("SELECT count(*) FROM audit_log WHERE action='新操作'"), 1);
    assert!(env.count("SELECT count(*) FROM audit_log WHERE action IN ('留痕到期清理','操作留痕到期清理')") == 2, "每类清理本身记一条留痕");
    assert_eq!(env.count("SELECT count(*) FROM retention_trail_purges WHERE status='done'"), 2);
    // 同一天再跑：没有可清的，不再记登记
    let report = env.run(&with_trail, "2027-01-01", &|| false);
    assert!(report.trails.iter().all(|t| t.total() == 0), "{report:?}");
    assert_eq!(env.count("SELECT count(*) FROM retention_trail_purges"), 2);
    // 护栏：试运行清理开关删不了操作留痕总账；应用账号照旧没有删除权限
    let mut m = env.migrator();
    let mut tx = m.transaction().unwrap();
    tx.batch_execute("SET LOCAL ei.trial_purge = 'on'").unwrap();
    assert!(tx.execute("DELETE FROM audit_log", &[]).expect_err("试运行开关删不了").as_db_error().unwrap().message().contains("只追加留痕表"));
    drop(tx);
    assert!(c.execute("DELETE FROM audit_log", &[]).is_err());
}

/// 停电正好落在「最后一批删完」与「点检月收尾」之间：那个月已经没有数据，下一轮照样要把尾收掉——
/// 汇总包删掉、清理登记写成清完、操作留痕补上当时删的条数。
#[test]
fn 收尾前中断_数据已删光的月份下一轮照样收尾() {
    let Some(env) = Env::new() else { return };
    let mut c = env.app();
    let device = env.device("101-01");
    let id = submission(&mut c, device, "2023-11-10", "early", 1, "current");
    photo(&env, &mut c, "p1.jpg", device, id);
    let month = inspection_month_of(day("2023-11-10"));
    let label = month.label();
    c.execute("INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by) VALUES ($1,'pkg.xlsx','t','系统')", &[&label]).unwrap();
    c.execute("INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note) VALUES ($1,1,'pkg.xlsx','t','系统','封账版')", &[&label]).unwrap();
    let package = crate::monthly_package::monthly_dir(&env.config).join("pkg.xlsx");
    std::fs::create_dir_all(package.parent().unwrap()).unwrap();
    std::fs::write(&package, b"x").unwrap();
    env.backup("ok", 2.0);

    // 设备的数据全部删完，进程就在这里断了：没有走到 purge_month 的收尾
    let cutoff = retention::cutoff_day(day(TODAY), 3);
    purge::purge_device(&env.config, &mut env.migrator(), &policy(), &month, cutoff, device, &|| false).unwrap();
    assert_eq!((env.count("SELECT count(*) FROM submissions"), env.count("SELECT count(*) FROM retention_purges")), (0, 0));

    let report = env.run(&policy(), TODAY, &|| false);
    assert!(report.months.len() == 1 && report.months[0].done, "{report:?}");
    let row = env.app().query_one("SELECT status, counts_json FROM retention_purges WHERE month_label=$1", &[&label]).unwrap();
    let counts: serde_json::Value = serde_json::from_str(&row.get::<_, String>(1)).unwrap();
    assert_eq!((row.get::<_, String>(0).as_str(), counts["submissions"].as_i64(), counts["monthly_packages"].as_i64()), ("done", Some(1), Some(1)));
    assert_eq!(env.count("SELECT count(*) FROM monthly_packages"), 0);
    assert!(!package.exists(), "汇总包文件一起删");
    let logged: String = env.app().query_one("SELECT detail FROM audit_log WHERE action='到期清理'", &[]).unwrap().get(0);
    assert!(logged.contains("submissions 1") && logged.contains("含上次中断"), "{logged}");

    // 收过尾就不再反复收；收尾事务提交之后、删汇总包文件之前断掉的，文件下一轮补删
    std::fs::write(&package, b"x").unwrap();
    let report = env.run(&policy(), "2026-12-15", &|| false);
    assert!(report.months.is_empty(), "{report:?}");
    assert!(!package.exists(), "剩下的文件补删");
    assert_eq!(env.count("SELECT count(*) FROM audit_log WHERE action='到期清理'"), 1);
}

#[test]
fn 留痕保留年数_缺省永久_可选年数() {
    assert_eq!(RetentionPolicy::default().trail_years, None);
    assert_eq!(RetentionPolicy::default().audit_years, None);
    for text in ["", "永久", "0", " 永久 "] {
        assert_eq!(retention::parse_optional_years("X", text).unwrap(), None, "{text}");
    }
    assert_eq!(retention::parse_optional_years("X", "5").unwrap(), Some(5));
    assert!(retention::parse_optional_years("X", "51").is_err());
    assert!(retention::parse_optional_years("X", "三年").is_err());
    assert_eq!(retention::years_text(None), "永久保留");
    assert_eq!(retention::years_text(Some(4)), "保留 4 年");
}

#[test]
fn 到期清理与网页写操作并发_各锁各的设备_最长等锁有记录() {
    let Some(env) = Env::new() else { return };
    env.backup("ok", 1.0);
    let mut c = env.app();
    let devices: Vec<i64> = (1..=6).map(|i| env.device(&format!("201-{i:02}"))).collect();
    // 每台设备一个到期点检月里 30 天 × 3 班
    for &device in &devices {
        c.batch_execute(&format!(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
             SELECT 'c-{device}-' || d || '-' || s, {device}, to_char(DATE '2023-10-21' + d, 'YYYY-MM-DD'), s, 1, 'current', '张三', 't', 'on_time', 't', '采集端', '精密加工事业部' \
             FROM generate_series(0, 29) d, unnest(ARRAY['early','mid','night']) s;
             INSERT INTO submission_items(submission_id, item_name, status) SELECT id, '项' || g, '正常' FROM submissions, generate_series(1, 20) g WHERE device_id = {device};"
        ))
        .unwrap();
    }
    // 网页侧：持续对同一批设备做短写事务（锁设备 → 写留痕），记最长耗时
    let stop = Arc::new(AtomicBool::new(false));
    let longest = Arc::new(Mutex::new(Duration::ZERO));
    let writes = Arc::new(AtomicUsize::new(0));
    let writer = {
        let (stop, longest, writes, devices) = (stop.clone(), longest.clone(), writes.clone(), devices.clone());
        let pool = env.test_db.app_pool(Duration::from_secs(5), 2);
        std::thread::spawn(move || {
            let mut client = pool.get().unwrap();
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let device = devices[i % devices.len()];
                let started = Instant::now();
                write_tx(&mut client, "网页写", |tx| {
                    crate::pg::lock_device(tx, device)?;
                    crate::store::pg::audit(tx, "网页", "并发探针", "x")
                })
                .unwrap();
                let took = started.elapsed();
                let mut slot = longest.lock().unwrap();
                *slot = (*slot).max(took);
                writes.fetch_add(1, Ordering::Relaxed);
                i += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };
    let mut policy = policy();
    policy.batch_shifts = 50;
    policy.threads = 3;
    let started = Instant::now();
    let report = env.run(&policy, TODAY, &|| false);
    let elapsed = started.elapsed();
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let month = &report.months[0];
    assert!(month.done);
    assert_eq!(month.counts["submissions"], 6 * 90);
    assert_eq!(month.counts["submission_items"], 6 * 90 * 20);
    let longest = *longest.lock().unwrap();
    println!(
        "并发：6 台 × 90 班 × 20 项，{} 个线程每批 {} 班，共 {} 批，耗时 {} ms，最长一批 {} ms；网页写 {} 次，最长 {} ms",
        policy.threads,
        policy.batch_shifts,
        month.batches,
        elapsed.as_millis(),
        month.longest_batch.as_millis(),
        writes.load(Ordering::Relaxed),
        longest.as_millis()
    );
    assert!(writes.load(Ordering::Relaxed) > 0);
    assert!(longest < Duration::from_secs(2), "网页写被堵 {longest:?}");
}

/// 规模测量：EI_SCALE_DEVICES 台（默认 300）× 一个到期点检月（30 天 × 3 班 × 20 项），默认参数清一遍，打出单批最长耗时与总耗时。
/// 手动运行：cargo test --release -p ei-main tests_retention::规模 -- --ignored --nocapture
#[test]
#[ignore = "规模测量，手动运行：cargo test --release -p ei-main tests_retention -- --ignored --nocapture"]
fn 规模测量_三百台一个点检月() {
    let Some(env) = Env::new() else { return };
    env.backup("ok", 1.0);
    let devices: i64 = std::env::var("EI_SCALE_DEVICES").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
    let mut m = env.migrator();
    let ids: Vec<i64> = (1..=devices).map(|i| env.device(&format!("S{i:04}"))).collect();
    let started = Instant::now();
    m.batch_execute(&format!(
        "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, imported_at, source, division) \
         SELECT 's-' || dev || '-' || d || '-' || s, dev, to_char(DATE '2023-10-21' + d, 'YYYY-MM-DD'), s, 1, 'current', '张三', 't', 'on_time', 't', '采集端', '精密加工事业部' \
         FROM unnest(ARRAY{ids:?}::BIGINT[]) dev, generate_series(0, 29) d, unnest(ARRAY['early','mid','night']) s;
         INSERT INTO submission_items(submission_id, item_name, status) SELECT id, '项' || g, '正常' FROM submissions, generate_series(1, 20) g;
         INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at) SELECT id, device_id, 'k', 'd', 't', 'low', 't' FROM submissions WHERE id % 10 = 0;
         ANALYZE;"
    ))
    .unwrap();
    println!("造数：{devices} 台 × 90 班 × 20 项，{} ms", started.elapsed().as_millis());
    let policy = RetentionPolicy { window: None, ..RetentionPolicy::default() };
    let started = Instant::now();
    let report = env.run(&policy, TODAY, &|| false);
    let month = &report.months[0];
    println!(
        "| 设备 | 班次 | 删除行数 | 批数 | 最长一批 | 总耗时（含批间停顿 {} ms × 批数 / {} 线程） |\n|---|---|---|---|---|---|\n| {devices} | {} | {} | {} | {} ms | {} ms |",
        policy.pause.as_millis(),
        policy.threads,
        devices * 90,
        month.counts.values().sum::<i64>(),
        month.batches,
        month.longest_batch.as_millis(),
        started.elapsed().as_millis()
    );
}

#[test]
fn 已清理月份_页面与只读接口给提示_运维页可看() {
    use crate::tests::pg_api_get;
    use crate::tests_pgweb::{pg_fixture, pg_visit};
    use axum::http::StatusCode;
    let Some(fx) = pg_fixture() else { return };
    // 登记一个清过的点检月（迁移账号写；应用账号只读）
    fx.test_db
        .migrator_client()
        .execute(
            "INSERT INTO retention_purges(month_label, month_start, month_end, due_on, retention_years, status, rounds, counts_json, started_at, finished_at, executed_by) \
             VALUES ('2023-10-21 ~ 2023-11-20','2023-10-21','2023-11-20','2026-11-21',3,'done',1,'{\"submissions\":3}','t','2026-11-21T01:00:00+08:00','到期清理（后台）')",
            &[],
        )
        .unwrap();
    let flagged = |path: &str| pg_visit(&fx, Some("dept_lead"), "GET", path, None, None).1.contains("已过保留期清理");
    assert!(flagged("/reports?mode=month&date=2023-11-10"));
    assert!(!flagged("/reports?mode=month&date=2023-11-25"));
    assert!(flagged("/records?date=2023-11-01"));
    assert!(!flagged("/records"));
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/retention", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("2023-10-21 ~ 2023-11-20") && page.contains("备份关"), "{page}");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/retention", None, None).0, StatusCode::NOT_FOUND, "没有 view_queue 一律 404");

    let (_, token) = crate::tests::pg_issue(&fx, &["reports", "records", "master"], None);
    let (status, body) = pg_api_get(&fx, "/submissions?from=2023-11-01&to=2023-11-30", Some(&token));
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["retention_notice"].as_str().unwrap().contains("2023-11-20 及以前"));
    let (_, body) = pg_api_get(&fx, "/reports/monthly?date=2023-11-10", Some(&token));
    assert!(body["retention_notice"].is_string(), "{body}");
    let (_, body) = pg_api_get(&fx, "/submissions?from=2023-11-21&to=2023-11-30", Some(&token));
    assert!(body.get("retention_notice").is_none());
}

#[test]
fn 恢复校验允许迁移缺号_顺序不对仍拒绝() {
    use crate::backup::pg::schema_problem;
    use crate::pg::migrate::{PgMigration, checksum, main_migrations};
    // 现行只有基准一版，后面几版是虚构的
    let mut migrations = main_migrations();
    migrations.extend((2..=4).map(|version| PgMigration { version, name: "虚构", sql: "SELECT 1" }));
    let stored: Vec<(i64, String)> = migrations.iter().map(|m| (m.version, checksum(m.sql))).collect();
    assert_eq!(schema_problem(&stored, &migrations), None, "版本齐全的备份能恢复");
    // 各工单并行登记迁移号，先合并的可能是后登记的号：库里有第 4 版、没有第 3 版的备份也要能恢复
    let gapped: Vec<(i64, String)> = stored.iter().filter(|(v, _)| *v != 3).cloned().collect();
    assert_eq!(gapped.len() + 1, stored.len());
    assert_eq!(schema_problem(&gapped, &migrations), None, "缺号的备份能恢复");
    let mut swapped = stored.clone();
    swapped.swap(0, 1);
    assert!(schema_problem(&swapped, &migrations).unwrap().contains("顺序不对"));
    assert!(schema_problem(&stored[1..], &migrations).unwrap().contains("顺序不对"), "不从第 1 版起");
}

/// 清理前的备份关：最近一份备份事后校验查出坏了，不能当「清错了还能找回」的底（工单 #99）。
#[test]
fn 备份关_最近一份校验不通过的不放行() {
    let Some(env) = Env::new() else { return };
    env.backup(crate::backup::RUN_OK, 1.0);
    assert!(purge::backup_gate(&env.config, 24).unwrap().is_ok());
    let ops = crate::backup::open_ops(&env.config).unwrap();
    ops.execute("UPDATE backup_runs SET verify_state=?1", [crate::backup::VERIFY_FAILED]).unwrap();
    let reason = purge::backup_gate(&env.config, 24).unwrap().unwrap_err();
    assert!(reason.contains("校验不通过"), "{reason}");
}

/// 照片文件一时删不掉：留在待删名单里，后面的批次与收尾都不能把它忘掉，下一轮删得掉时补删（工单 #99）。
#[test]
fn 照片删不掉的一直记着_下一轮补删() {
    let Some(env) = Env::new() else { return };
    let device = env.device("Q-1");
    let mut c = env.app();
    let stuck = photo(&env, &mut c, "stuck.jpg", device, 0);
    // 一批两班、共三班：第一批删不掉的，不能被第二批的名单盖掉
    for (index, (date, shift)) in [("2023-11-10", "early"), ("2023-11-10", "mid"), ("2023-11-11", "early")].into_iter().enumerate() {
        let id = submission(&mut c, device, date, shift, 1, "current");
        if index == 0 {
            c.execute("UPDATE photo_files SET submission_id=$1", &[&id]).unwrap();
        }
        if index == 2 {
            photo(&env, &mut c, "later.jpg", device, id);
        }
    }
    // 原图的位置换成一个非空目录，按文件删不掉
    std::fs::remove_file(&stuck).unwrap();
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("x"), b"x").unwrap();
    env.backup(crate::backup::RUN_OK, 1.0);
    let report = env.run(&policy(), "2026-12-21", &|| false);
    assert!(report.skipped.is_none() && report.months.iter().all(|m| m.done), "{report:?}");
    assert_eq!(env.count("SELECT count(*) FROM submissions"), 0);
    assert_eq!(env.count("SELECT count(*) FROM retention_purge_devices WHERE files_pending LIKE '%stuck.jpg%' AND files_pending NOT LIKE '%later.jpg%'"), 1, "只剩没删成的");
    std::fs::remove_file(stuck.join("x")).unwrap();
    std::fs::remove_dir(&stuck).unwrap();
    std::fs::write(&stuck, b"jpg").unwrap();
    env.run(&policy(), "2026-12-22", &|| false);
    assert!(!stuck.exists(), "下一轮补删");
    assert_eq!(env.count("SELECT count(*) FROM retention_purge_devices WHERE files_pending <> '[]'"), 0);
}
