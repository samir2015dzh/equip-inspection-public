//! 照片轮换 PostgreSQL 版的用例：保护判定逐阶段与 SQLite 版对拍；整轮轮换（同一份照片目录各抄一份）逐轮对拍；
//! 分批短事务、文件在提交之后才删（用触发器让某一批的事务体报错回滚，确认那批的文件还在）；孤儿文件放够久才删；
//! 两个进程同时轮换同一分区每张只删一次；定时入口一小时只跑一轮。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::photo_rotation;
use crate::photos::{original_path, work_path};
use crate::tests::{Fixture, first_item_name, fixture, submission, submission_with_plate};
use crate::{devices::Device, store};
use chrono::{Months, NaiveDate};
use ei_core::calendar::{factory_now, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

/// 分区原图到期后的第一天（分区截止日 + 2 个月 + 1 天）。
fn first_expired_day(partition: &str) -> NaiveDate {
    let (year, month) = partition.split_once('-').expect("分区名");
    NaiveDate::from_ymd_opt(year.parse().expect("年"), month.parse().expect("月"), 20).expect("截止日").checked_add_months(Months::new(2)).expect("加月")
        + chrono::Duration::days(1)
}

/// 带一张故障照（挂在第一项上并判异常，导入时开出异常事件）的提交。
fn fault_record(fx: &Fixture, device: &Device, uuid: &str, seed: u32) -> Record {
    let item = first_item_name(fx, device);
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let mut record = submission(fx, device, uuid, day, shift, now, &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut record {
        for result in data.results.iter_mut().filter(|r| r.item_name == item) {
            result.fault_photos = vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None))];
        }
    }
    record
}

fn submission_id(fx: &Fixture, uuid: &str) -> i64 {
    fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid=?", [uuid], |r| r.get(0)).expect("记录")
}

/// 把业务数据抄进 PostgreSQL。
fn copy_all(fx: &Fixture, db: &TestDb) {
    let mut migrator = db.migrator_client();
    for table in ["templates", "template_items", "devices", "submissions", "submission_items", "flags", "abnormal_events", "record_queries", "photo_files"] {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
}

/// 同一句 SQL 在两边各执行一次（只用字面量，两边语法通用）。
fn both(fx: &Fixture, client: &mut Client, sql: &str) {
    let changed = fx.connection.execute(sql, []).unwrap_or_else(|e| panic!("SQLite 执行 {sql}：{e}"));
    let pg_changed = client.execute(sql, &[]).unwrap_or_else(|e| panic!("PostgreSQL 执行 {sql}：{e}"));
    assert_eq!(pg_changed as usize, changed, "两边改到的行数一致：{sql}");
}

/// 把文件的修改时间往前推（孤儿文件要放够久才删）。
fn age_file(path: &Path, days: u64) {
    let file = std::fs::File::options().write(true).open(path).expect("打开");
    file.set_modified(SystemTime::now() - Duration::from_secs(days * 24 * 3600)).expect("改修改时间");
}

/// 两台设备：各一张铭牌照、各一张故障照（各开一个异常事件）。返回（照片名, 种类, 设备号）。
fn hold_scene(fx: &Fixture) -> Vec<(String, String, i64, i64)> {
    let a = fx.device("101-01");
    let b = fx.device("101-02");
    fx.import(&submission_with_plate(fx, &a, "uuid-rot-pg-plate-a", 61));
    fx.import(&submission_with_plate(fx, &b, "uuid-rot-pg-plate-b", 62));
    fx.import(&fault_record(fx, &a, "uuid-rot-pg-fault-a", 63));
    fx.import(&fault_record(fx, &b, "uuid-rot-pg-fault-b", 64));
    let mut statement = fx.connection.prepare("SELECT name, kind, device_id, submission_id FROM photo_files ORDER BY name").unwrap();
    statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().collect::<Result<_, _>>().unwrap()
}

#[test]
fn 清理保护判定_逐阶段与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let photos = hold_scene(&fx);
    assert_eq!(photos.len(), 4);
    copy_all(&fx, &db);
    let mut client = db.app_client();
    let plate_b = submission_id(&fx, "uuid-rot-pg-plate-b");
    let plate_a = submission_id(&fx, "uuid-rot-pg-plate-a");
    let fault_a = submission_id(&fx, "uuid-rot-pg-fault-a");
    let today = factory_now().date_naive();
    let day = |offset: i64| (today + chrono::Duration::days(offset)).to_string();
    let stages: Vec<String> = vec![
        String::new(),
        format!(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) \
             SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM submissions WHERE id IN ({plate_a}, {fault_a})"
        ),
        "UPDATE flags SET reviewed_at='2026-01-05T09:00:00+08:00', reviewer='测试', review_note='测试'".into(),
        format!(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at) \
             SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low', '{}T09:00:00+08:00' FROM submissions WHERE id={plate_b}",
            day(3)
        ),
        format!(
            "INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at) \
             SELECT id, device_id, '有疑问', '甲', '2026-01-06T09:00:00+08:00' FROM submissions WHERE id IN ({plate_a}, {fault_a})"
        ),
        format!("UPDATE record_queries SET resolved_by='乙', resolved_at='{}T09:00:00+08:00', resolution='已核' WHERE submission_id={plate_a}", day(8)),
        format!("UPDATE record_queries SET resolved_by='乙', resolved_at='{}T09:00:00+08:00', resolution='已核' WHERE submission_id={fault_a}", day(2)),
        format!("UPDATE flags SET dispute_hold=1 WHERE submission_id={plate_b}"),
        format!("UPDATE flags SET dispute_hold=0, dispute_released_at='{}T09:00:00+08:00' WHERE submission_id={plate_b}", day(12)),
        format!(
            "UPDATE abnormal_events SET state='closed', closed_at='{}T10:00:00+08:00' WHERE device_id=(SELECT device_id FROM submissions WHERE id={fault_a})",
            day(5)
        ),
        "UPDATE abnormal_events SET dispute_hold=1 WHERE state='open'".into(),
        format!("UPDATE abnormal_events SET state='closed', closed_at='{}T10:00:00+08:00' WHERE state='open'", day(1)),
        format!("UPDATE abnormal_events SET dispute_hold=0, dispute_released_at='{}T10:00:00+08:00' WHERE dispute_hold=1", day(20)),
        // 关闭在照片所在记录之前的事件不算关联
        format!(
            "UPDATE abnormal_events SET opened_at='{0}T08:00:00+08:00', closed_at='{0}T09:00:00+08:00' WHERE dispute_hold=0 AND dispute_released_at IS NULL",
            day(-3)
        ),
    ];
    let mut seen: Vec<photo_rotation::Hold> = Vec::new();
    for (step, sql) in stages.iter().enumerate() {
        if !sql.is_empty() {
            both(&fx, &mut client, sql);
        }
        for (name, kind, device_id, _) in &photos {
            for release_days in [0, 30] {
                let sqlite = photo_rotation::photo_hold(&fx.connection, name, kind, *device_id, release_days).expect("SQLite 判定");
                let pg = photo_hold(&mut client, name, kind, *device_id, release_days).expect("PostgreSQL 判定");
                assert_eq!(pg, sqlite, "第 {step} 阶段 {kind} 照片 {name}");
                if !seen.contains(&sqlite) {
                    seen.push(sqlite);
                }
            }
        }
    }
    for reason in ["关联记录待复核", "关联记录被标争议保留", "关联记录有未跟进的疑问", "关联异常事件未关闭", "关联异常事件被标争议保留"]
    {
        assert!(seen.contains(&photo_rotation::Hold::Indefinite(reason)), "要覆盖到「{reason}」：{seen:?}");
    }
    assert!(seen.contains(&photo_rotation::Hold::Free) && seen.iter().any(|h| matches!(h, photo_rotation::Hold::Until(_))), "{seen:?}");
}

/// 一个目录下的全部文件（相对路径，排好序）。
fn files_under(root: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).expect("相对").to_path_buf());
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

fn copy_tree(from: &Path, to: &Path) {
    for relative in files_under(from) {
        let target = to.join(&relative);
        std::fs::create_dir_all(target.parent().expect("上级")).expect("建目录");
        std::fs::copy(from.join(&relative), &target).expect("抄文件");
    }
}

type FileState = Vec<(String, bool, bool, Option<String>, Option<String>)>;
const FILE_STATE_SQL: &str =
    "SELECT name, original_purged_at IS NOT NULL, work_purged_at IS NOT NULL, hold_checked_on, hold_recheck_on FROM photo_files ORDER BY name";

#[test]
fn 整轮轮换_逐轮与sqlite版一致() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let photos = hold_scene(&fx);
    let mut worker = store::open_main(&fx.config).expect("库");
    crate::worker::drain_lane(&fx.config, &mut worker, &crate::worker::PHOTO_LANE).expect("照片处理");
    // 铭牌照 a 的标红闭环（可删）；铭牌照 b 另加一条待复核；故障照跟着异常事件（未关闭）
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    let plate_b = submission_id(&fx, "uuid-rot-pg-plate-b");
    fx.connection
        .execute(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) SELECT id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM submissions WHERE id=?",
            [plate_b],
        )
        .expect("待复核");
    copy_all(&fx, &db);
    let partition: String = fx.connection.query_row("SELECT partition FROM photo_files LIMIT 1", [], |r| r.get(0)).expect("分区");
    // PostgreSQL 版用另一份照片目录（同样的文件），两边各删各的
    let pg_dir = tempfile::tempdir().expect("临时目录");
    let mut pg_config = fx.config.clone();
    pg_config.data_dir = pg_dir.path().join("main");
    copy_tree(&fx.config.data_dir.join("photos"), &pg_config.data_dir.join("photos"));
    for config in [&fx.config, &pg_config] {
        let orphan = original_path(config, &partition, "ffffffffffffffffffffffffffffffff.jpg");
        std::fs::write(&orphan, b"orphan").expect("孤儿文件");
        age_file(&orphan, 3);
    }
    let mut client = db.app_client();
    let mut connection = store::open_main(&fx.config).expect("库");
    let policy = RotationPolicy { batch_size: 1, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let expire = first_expired_day(&partition);
    let mut round = |label: &str, today: NaiveDate, client: &mut Client| -> Vec<String> {
        let sqlite = photo_rotation::rotate_expired(&fx.config, &mut connection, today, &policy).expect("SQLite 轮换");
        let pg = rotate_expired(&pg_config, client, today, &policy).expect("PostgreSQL 轮换");
        assert_eq!(pg, sqlite, "{label}：说明一致");
        let sqlite_state: FileState = {
            let mut statement = fx.connection.prepare(FILE_STATE_SQL).unwrap();
            statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).unwrap().collect::<Result<_, _>>().unwrap()
        };
        let pg_state: FileState = client.query(FILE_STATE_SQL, &[]).unwrap().iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4))).collect();
        assert_eq!(pg_state, sqlite_state, "{label}：登记表一致");
        assert_eq!(files_under(&pg_config.data_dir.join("photos")), files_under(&fx.config.data_dir.join("photos")), "{label}：留下的文件一致");
        sqlite
    };
    assert!(round("到期前一天", expire - chrono::Duration::days(1), &mut client).is_empty());
    let done = round("到期当天", expire, &mut client);
    assert!(done.len() == 1 && done[0].contains("删除 1 张") && done[0].contains("孤儿文件 1 个") && done[0].contains("跳过"), "{done:?}");
    // 复核闭环、关闭事件（两边同样改）
    let reviewed = expire + chrono::Duration::days(2);
    both(&fx, &mut client, &format!("UPDATE flags SET reviewed_at='{reviewed}T09:00:00+08:00', reviewer='测试', review_note='测试' WHERE reviewed_at IS NULL"));
    let closed = expire + chrono::Duration::days(5);
    both(&fx, &mut client, &format!("UPDATE abnormal_events SET state='closed', closed_at='{closed}T10:00:00+08:00' WHERE state='open'"));
    assert!(round("次日重判", expire + chrono::Duration::days(1), &mut client).is_empty());
    assert!(round("未到重判日", expire + chrono::Duration::days(20), &mut client).is_empty());
    let done = round("保留期满", closed + chrono::Duration::days(30), &mut client);
    assert!(done.len() == 1 && done[0].contains("删除 3 张"), "{done:?}");
    let done = round("工作副本到期", first_expired_day(&partition).checked_add_months(Months::new(34)).expect("加月"), &mut client);
    assert!(done.len() == 1 && done[0].contains("压缩副本分区") && done[0].contains("删除 4 张"), "{done:?}");
    let audit: Vec<String> =
        client.query("SELECT detail FROM audit_log WHERE action='照片到期轮换清理' ORDER BY id", &[]).unwrap().iter().map(|r| r.get(0)).collect();
    assert_eq!(audit.len(), 3, "有删除的轮次各一条留痕：{audit:?}");
    assert_eq!(photos.len(), 4);
}

/// 三台设备各一张可删的铭牌照（标红已闭环）。返回（分区, 照片名按设备号排）。
fn free_plates(fx: &Fixture, db: &TestDb, count: usize) -> (String, Vec<String>) {
    let all: Vec<Device> = crate::devices::all_devices(&fx.connection).expect("设备").into_iter().filter(|d| d.retired_at.is_none()).collect();
    for index in 0..count {
        let device = &all[index % all.len()];
        fx.import(&submission_with_plate(fx, device, &format!("uuid-rot-pg-free-{index:03}"), 200 + index as u32));
    }
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    copy_all(fx, db);
    let mut statement = fx.connection.prepare("SELECT name, partition FROM photo_files ORDER BY device_id, name").unwrap();
    let rows: Vec<(String, String)> = statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    (rows[0].1.clone(), rows.into_iter().map(|r| r.0).collect())
}

fn purged(client: &mut Client, name: &str) -> bool {
    client.query_one("SELECT original_purged_at IS NOT NULL FROM photo_files WHERE name=$1", &[&name]).unwrap().get(0)
}

#[test]
fn 分批短事务_某批事务回滚时文件还在_提交之后才删() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let (partition, names) = free_plates(&fx, &db, 3);
    assert_eq!(names.len(), 3);
    // 第二张登记清理时让事务体报错（触发器模拟提交前失败）：第一批已提交、文件已删；第二批整批回滚、文件原样；第三批没轮到
    let mut migrator = db.migrator_client();
    migrator
        .batch_execute(&format!(
            "CREATE FUNCTION test_fail_purge() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
               IF NEW.name = '{}' AND NEW.original_purged_at IS NOT NULL THEN RAISE EXCEPTION '模拟提交前失败'; END IF; RETURN NEW; END $$; \
             CREATE TRIGGER test_fail_purge BEFORE UPDATE ON photo_files FOR EACH ROW EXECUTE FUNCTION test_fail_purge();",
            names[1]
        ))
        .expect("建触发器");
    let mut client = db.app_client();
    let policy = RotationPolicy { batch_size: 1, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let expire = first_expired_day(&partition);
    let error = rotate_expired(&fx.config, &mut client, expire, &policy).expect_err("第二批失败");
    assert!(format!("{error:#}").contains("模拟提交前失败"), "{error:#}");
    let path = |name: &str| original_path(&fx.config, &partition, name);
    assert!(purged(&mut client, &names[0]) && !path(&names[0]).exists(), "第一批：已提交，文件已删");
    assert!(!purged(&mut client, &names[1]) && path(&names[1]).is_file(), "第二批：事务回滚，文件还在");
    assert!(!purged(&mut client, &names[2]) && path(&names[2]).is_file(), "第三批：没轮到");
    assert!(longest_write_tx_of_last_round() > Duration::ZERO, "记下本轮最长写事务");
    migrator.batch_execute("DROP TRIGGER test_fail_purge ON photo_files; DROP FUNCTION test_fail_purge();").expect("删触发器");
    let done = rotate_expired(&fx.config, &mut client, expire, &policy).expect("再轮换");
    assert!(done.len() == 1 && done[0].contains("删除 2 张"), "{done:?}");
    for name in &names {
        assert!(purged(&mut client, name) && !path(name).exists());
    }
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log WHERE action='照片到期轮换清理'", &[]).unwrap().get(0);
    assert_eq!(audits, 1, "失败的那轮没写留痕，成功的一轮一条");
    // 工作副本区没有文件（照片没处理），指纹不动
    assert!(!work_path(&fx.config, &partition, &names[0]).exists());
}

#[test]
fn 孤儿文件放够久才删_刚写进来的不删() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let (partition, names) = free_plates(&fx, &db, 1);
    // 名单里的一张照片被保护（待复核）；目录里另有两张不在名单的：一张刚写（可能是正在导入、还没提交）、一张放了两天
    let mut client = db.app_client();
    client
        .execute(
            "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) SELECT submission_id, device_id, '测试', '测试', '2026-01-01T08:00:00+08:00', 'low' FROM photo_files",
            &[],
        )
        .unwrap();
    let fresh = original_path(&fx.config, &partition, "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee.jpg");
    let stale = original_path(&fx.config, &partition, "dddddddddddddddddddddddddddddddd.jpg");
    std::fs::write(&fresh, b"importing").unwrap();
    std::fs::write(&stale, b"orphan").unwrap();
    age_file(&stale, 2);
    let policy = RotationPolicy { batch_pause: Duration::ZERO, ..RotationPolicy::default() };
    let done = rotate_expired(&fx.config, &mut client, first_expired_day(&partition), &policy).expect("轮换");
    assert!(done.len() == 1 && done[0].contains("删除 0 张") && done[0].contains("孤儿文件 1 个") && done[0].contains("关联记录待复核 1 张"), "{done:?}");
    assert!(!stale.exists(), "放够久的孤儿删掉");
    assert!(fresh.is_file(), "刚写进来的不删（可能是导入还没提交）");
    assert!(original_path(&fx.config, &partition, &names[0]).is_file(), "被保护的照片留着");
}

#[test]
fn 两个进程同时轮换同一分区_每张只删一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let (partition, names) = free_plates(&fx, &db, 16);
    let expire = first_expired_day(&partition);
    let threads = 3;
    let barrier = Arc::new(Barrier::new(threads));
    let config = Arc::new(fx.config.clone());
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                let policy = RotationPolicy { batch_size: 2, batch_pause: Duration::ZERO, ..RotationPolicy::default() };
                barrier.wait();
                rotate_expired(&config, &mut client, expire, &policy).expect("轮换")
            })
        })
        .collect();
    let details: Vec<String> = handles.into_iter().flat_map(|h| h.join().expect("线程")).collect();
    let removed: usize =
        details.iter().map(|d| d.split("删除 ").nth(1).and_then(|rest| rest.split(' ').next()).and_then(|n| n.parse::<usize>().ok()).expect("删除张数")).sum();
    assert_eq!(removed, names.len(), "合计每张只删一次：{details:?}");
    let mut client = db.app_client();
    for name in &names {
        assert!(purged(&mut client, name) && !original_path(&fx.config, &partition, name).exists());
    }
}

#[test]
fn 定时入口_一小时内只跑一轮() {
    let Some(db) = TestDb::create() else { return };
    let dir = tempfile::tempdir().expect("临时目录");
    let mut config = fixture().config;
    config.data_dir = dir.path().join("main");
    let partition = "2020-01";
    let orphan = original_path(&config, partition, "cccccccccccccccccccccccccccccccc.jpg");
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"orphan").unwrap();
    age_file(&orphan, 2);
    let mut client = db.app_client();
    let done = run_if_due(&config, &mut client).expect("第一轮");
    assert!(done.len() == 1 && done[0].contains("孤儿文件 1 个"), "{done:?}");
    assert!(!orphan.exists());
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, b"orphan").unwrap();
    age_file(&orphan, 2);
    assert!(run_if_due(&config, &mut client).expect("第二轮").is_empty(), "没到一小时不跑");
    assert!(orphan.is_file());
}
