//! #41 验收用例：迁移建表与护栏、账号权限、写事务入口重试、迁移校验和、设备锁。
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过），见 testing 模块说明。

use super::testing::TestDb;
use super::*;
use postgres::error::SqlState;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Barrier};
use std::sync::atomic::{AtomicBool, Ordering};

fn sql_state(error: &postgres::Error) -> Option<&SqlState> {
    error.code()
}

/// 库返回的报错文字（postgres::Error 的 Display 只有「db error」）。
fn message(error: postgres::Error) -> String {
    error.as_db_error().map(|e| e.message().to_string()).unwrap_or_else(|| error.to_string())
}

/// SQLite 版主库（第 1–13 版迁移后）每张表的列名、非空与否。
fn sqlite_shape() -> BTreeMap<String, BTreeMap<String, bool>> {
    let dir = tempfile::tempdir().expect("临时目录");
    let mut main = ei_core::db::open(&dir.path().join("main.db")).expect("开 SQLite 主库");
    ei_core::db::migrate(&mut main, &crate::schema::main_migrations()).expect("迁移 SQLite 主库");
    let mut fingerprints = ei_core::db::open(&dir.path().join("fp.db")).expect("开指纹库");
    ei_core::db::migrate(&mut fingerprints, &crate::schema::fingerprint_migrations()).expect("迁移指纹库");
    let mut shape = BTreeMap::new();
    for (connection, prefix) in [(&main, ""), (&fingerprints, "fingerprints.")] {
        let tables: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT IN ('schema_migrations','sqlite_sequence')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for table in tables {
            let mut columns = BTreeMap::new();
            let mut statement = connection.prepare(&format!("PRAGMA table_info({table})")).unwrap();
            let rows = statement.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)? == 1, r.get::<_, i64>(5)? > 0))).unwrap();
            for row in rows {
                let (name, not_null, primary_key) = row.unwrap();
                columns.insert(name, not_null || primary_key);
            }
            shape.insert(format!("{prefix}{table}"), columns);
        }
    }
    shape
}

/// SQLite 版主库与指纹库显式建的索引名。
fn sqlite_indexes() -> BTreeSet<String> {
    let dir = tempfile::tempdir().expect("临时目录");
    let mut names = BTreeSet::new();
    for (file, migrations) in [("main.db", crate::schema::main_migrations()), ("fp.db", crate::schema::fingerprint_migrations())] {
        let mut connection = ei_core::db::open(&dir.path().join(file)).expect("开库");
        ei_core::db::migrate(&mut connection, &migrations).expect("迁移");
        let mut statement = connection.prepare("SELECT name FROM sqlite_master WHERE type='index' AND sql IS NOT NULL").unwrap();
        for name in statement.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            names.insert(name.unwrap());
        }
    }
    names
}

#[test]
fn 空库按迁移建出全部表且与_sqlite_版逐列对得上() {
    // 只迁到第 1 版再比：第 1 版是 SQLite 第 1–13 版的合成，之后各单追加的版本（如 #42 的任务队列租约）本来就是 SQLite 版没有的
    let Some(db) = TestDb::create_empty() else { return };
    let mut client = db.migrator_client();
    migrate(&mut client, &main_migrations()[..1]).expect("迁到第 1 版");
    let mut shape: BTreeMap<String, BTreeMap<String, bool>> = BTreeMap::new();
    for row in client
        .query(
            "SELECT table_schema, table_name, column_name, is_nullable FROM information_schema.columns
             WHERE table_schema IN ('public','fingerprints') AND table_name <> 'schema_migrations'",
            &[],
        )
        .unwrap()
    {
        let schema: String = row.get(0);
        let table: String = row.get(1);
        let key = if schema == "public" { table } else { format!("{schema}.{table}") };
        shape.entry(key).or_default().insert(row.get(2), row.get::<_, String>(3) == "NO");
    }
    let expected = sqlite_shape();
    assert_eq!(shape.keys().collect::<Vec<_>>(), expected.keys().collect::<Vec<_>>(), "表清单与 SQLite 版不一致");
    for (table, columns) in &expected {
        assert_eq!(&shape[table], columns, "表 {table} 的列或非空约束与 SQLite 版不一致");
    }
    // 索引：SQLite 版显式建的索引（含部分唯一索引）一个不少
    let indexes: BTreeSet<String> = client
        .query("SELECT indexname FROM pg_indexes WHERE schemaname IN ('public','fingerprints') AND indexname LIKE 'idx%'", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(indexes, sqlite_indexes(), "索引清单与 SQLite 版不一致");
    // 部分唯一索引照样生效：同编号两台在用设备被拒，报废后可复用
    client
        .batch_execute(
            "INSERT INTO devices(code, division, qr_token, created_at) VALUES ('M-1','一部','t1','2026-12-13T08:00:00+08:00');
             UPDATE devices SET retired_at='2026-12-13T09:00:00+08:00' WHERE code='M-1';
             INSERT INTO devices(code, division, qr_token, created_at) VALUES ('M-1','一部','t2','2026-12-13T10:00:00+08:00');",
        )
        .expect("报废后编号可复用");
    let duplicate = client.execute(
        "INSERT INTO devices(code, division, qr_token, created_at) VALUES ('M-1','一部','t3','2026-12-13T11:00:00+08:00')",
        &[],
    );
    assert_eq!(sql_state(&duplicate.unwrap_err()), Some(&SqlState::UNIQUE_VIOLATION));
}

#[test]
fn 留痕护栏_表主人也改删不了_应用账号连权限都没有() {
    let Some(db) = TestDb::create() else { return };
    let mut owner = db.migrator_client();
    owner
        .batch_execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('2026-12-13T08:00:00+08:00','甲','测试','x')")
        .unwrap();
    for sql in ["UPDATE audit_log SET detail='改'", "DELETE FROM audit_log", "TRUNCATE audit_log"] {
        let error = owner.batch_execute(sql).expect_err(sql);
        assert!(error.as_db_error().unwrap().message().contains("只追加留痕表"), "{sql}：{error}");
    }
    let mut app = db.app_client();
    app.batch_execute("INSERT INTO audit_log(ts, actor, action, detail) VALUES ('2026-12-13T08:01:00+08:00','乙','测试','y')")
        .expect("应用账号能追加留痕");
    for sql in ["UPDATE audit_log SET detail='改'", "DELETE FROM audit_log", "TRUNCATE audit_log"] {
        let error = app.batch_execute(sql).expect_err(sql);
        assert_eq!(sql_state(&error), Some(&SqlState::INSUFFICIENT_PRIVILEGE), "{sql}：{error}");
    }
    // 每张只追加表：护栏触发器在、应用账号没有 UPDATE/DELETE 权限
    for table in grants::APPEND_ONLY {
        let triggers: i64 = owner
            .query_one("SELECT count(*) FROM pg_trigger WHERE tgrelid = $1::text::regclass AND NOT tgisinternal", &[&table])
            .unwrap()
            .get(0);
        assert!(triggers >= 2, "{table} 缺护栏触发器");
        let row = app
            .query_one("SELECT has_table_privilege($1::text, 'UPDATE'), has_table_privilege($1::text, 'DELETE'), has_table_privilege($1::text, 'INSERT')", &[&table])
            .unwrap();
        assert_eq!((row.get::<_, bool>(0), row.get::<_, bool>(1), row.get::<_, bool>(2)), (false, false, true), "{table} 的应用账号权限");
    }
    // 设备档案：不许删、主键不可变（表主人也一样）
    owner
        .batch_execute("INSERT INTO devices(id, code, division, qr_token, created_at) VALUES (7,'M-7','一部','t7','2026-12-13T08:00:00+08:00')")
        .unwrap();
    assert!(message(owner.batch_execute("DELETE FROM devices WHERE id=7").unwrap_err()).contains("只许停用"));
    assert!(message(owner.batch_execute("UPDATE devices SET id=8 WHERE id=7").unwrap_err()).contains("不可变"));
    assert_eq!(sql_state(&app.batch_execute("DELETE FROM devices WHERE id=7").unwrap_err()), Some(&SqlState::INSUFFICIENT_PRIVILEGE));
    app.batch_execute("UPDATE devices SET name='车床' WHERE id=7").expect("应用账号能改设备档案普通列");
}

#[test]
fn 只许补写一次的留痕表_补写放行_改原值拦住() {
    let Some(db) = TestDb::create() else { return };
    let mut owner = db.migrator_client();
    owner
        .batch_execute(
            "INSERT INTO devices(id, code, division, qr_token, created_at) VALUES (1,'M-1','一部','t1','2026-12-13T08:00:00+08:00');
             INSERT INTO qr_token_history(device_id, token_hash, token_hint, issued_at, issued_by, issue_note)
               VALUES (1,'h1','abcdef','2026-12-13T08:00:00+08:00','甲','首发');
             INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at)
               VALUES ('2026-11-21 ~ 2026-12-20','晚到','x','甲','2026-12-13T08:00:00+08:00');",
        )
        .unwrap();
    let mut app = db.app_client();
    app.batch_execute("UPDATE qr_token_history SET revoked_at='2026-12-13T09:00:00+08:00', revoked_by='乙', revoke_kind='reissued', revoke_reason='丢失'")
        .expect("未作废的令牌能补记作废");
    let again = app.batch_execute("UPDATE qr_token_history SET revoke_reason='改口'").unwrap_err();
    assert!(message(again).contains("只追加留痕表"));
    let column = app.batch_execute("UPDATE qr_token_history SET token_hint='zzzzzz'").unwrap_err();
    assert_eq!(sql_state(&column), Some(&SqlState::INSUFFICIENT_PRIVILEGE), "没授权的列连改的资格都没有");
    app.batch_execute("UPDATE post_close_adjustments SET package_version=2").expect("版本号由空补一次");
    assert!(message(app.batch_execute("UPDATE post_close_adjustments SET package_version=3").unwrap_err()).contains("只追加留痕表"));
}

#[test]
fn 应用账号不能建表改表关护栏() {
    let Some(db) = TestDb::create() else { return };
    let mut app = db.app_client();
    for sql in [
        "CREATE TABLE x(id BIGINT)",
        "CREATE TABLE fingerprints.x(id BIGINT)",
        "ALTER TABLE audit_log ADD COLUMN y TEXT",
        "ALTER TABLE audit_log DISABLE TRIGGER audit_log_append_only",
        "DROP TRIGGER audit_log_append_only ON audit_log",
        "DROP TABLE devices",
        "DELETE FROM schema_migrations",
    ] {
        let error = app.batch_execute(sql).expect_err(sql);
        assert_eq!(sql_state(&error), Some(&SqlState::INSUFFICIENT_PRIVILEGE), "{sql}：{error}");
    }
    // 普通业务表照常读写，指纹表在同一个库里
    app.batch_execute(
        "INSERT INTO notifications(kind, title, body, created_at) VALUES ('测试','t','b','2026-12-13T08:00:00+08:00');
         UPDATE notifications SET handled_at='2026-12-13T09:00:00+08:00';
         INSERT INTO fingerprints.photo_fingerprints(photo_name, kind, device_id, device_code, submission_id, submission_uuid,
           biz_date, shift_key, received_at, sha256, recorded_at)
           VALUES ('p.jpg','plate',1,'M-1',1,'u','2026-12-13','early','2026-12-13T08:00:00+08:00','s','2026-12-13T08:00:00+08:00');
         DELETE FROM notifications;",
    )
    .expect("应用账号读写普通表与指纹表");
}

#[test]
fn 迁移只执行一次_并发启动也只迁一遍() {
    let Some(db) = TestDb::create_empty() else { return };
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let config = db.migrator.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let mut client = config.connect(postgres::NoTls).unwrap();
                barrier.wait();
                migrate(&mut client, &main_migrations()).unwrap()
            })
        })
        .collect();
    let applied: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    // 只有一个进程执行迁移（一次迁完清单里的全部版本），其余等它提交后发现已是最新
    assert_eq!(applied.iter().filter(|n| **n > 0).count(), 1, "四个进程同时启动只有一个执行迁移：{applied:?}");
    assert_eq!(applied.iter().sum::<usize>(), main_migrations().len(), "{applied:?}");
    grants::grant_app(&mut db.migrator_client(), &db.app_role).unwrap();
    verify_schema(&mut db.app_client(), &main_migrations()).expect("应用账号核对通过");
}

#[test]
fn 迁移校验和_改过已发布迁移或库比程序新都拒绝启动() {
    let Some(db) = TestDb::create() else { return };
    let mut owner = db.migrator_client();
    // 程序里的第 1 版被改写：库里校验和对不上
    let tampered = vec![PgMigration { version: 1, name: "改过的第 1 版", sql: "SELECT 1" }];
    let error = migrate(&mut owner, &tampered).unwrap_err().to_string();
    assert!(error.contains("第 1 版") && error.contains("不许改写"), "{error}");
    assert!(verify_schema(&mut db.app_client(), &tampered).is_err());
    // 库里有程序不认识的版本（程序比库旧）
    owner.execute("INSERT INTO schema_migrations(version, name, checksum) VALUES (99, '未来', 'x')", &[]).unwrap();
    let error = migrate(&mut owner, &main_migrations()).unwrap_err().to_string();
    assert!(error.contains("第 99 版"), "{error}");
    // 校验和本身稳定：与 SQL 文本一一对应
    assert_eq!(migrate::checksum("SELECT 1"), migrate::checksum("SELECT 1"));
    assert_ne!(migrate::checksum("SELECT 1"), migrate::checksum("SELECT 2"));
}

#[test]
fn t33_已发布pg迁移校验和钉死() {
    // 已发布的 PG 迁移 v1–v7 只追加、不改写（#33）：改动任何一条历史迁移 SQL 都会在单元测试阶段立刻红灯
    const PINNED: &[(i64, &str)] = &[
        (1, "9c340649e992c23ea880cb5631435b7f4a8657c64d369a325faf0be2b30beab2"),
        (2, "82a9f738eac289ce12676807bf2355504c6954d83a19e81fc7f43c6a5246837c"),
        (3, "3ef24f400b972532ea63a4c887a9f0d2c02d4bc2edab471723d238226e53b860"),
        (4, "1c1f1c4c6a2e6cc01fa1947f74d682baec1d280a7e8ae390d08668e9bb08b9fe"),
        (5, "8556524046eb577c6ba534888f0867357f81b9c8e01fdd67cc4cfeb8dda43071"),
        (6, "47e2831eaf5b0434abc7f1580d6af16bb4fe7824a3d2b19e0e8684de382de896"),
        (7, "e61ef88f5ced0d6334c7be8a733e4a40063c1d5725bcdd1958a30d87b438c53a"),
    ];
    let migrations = main_migrations();
    for &(version, expected) in PINNED {
        let m = migrations.iter().find(|m| m.version == version).expect("已发布版本仍在清单里");
        assert_eq!(migrate::checksum(m.sql), expected, "PG 迁移第 {version} 版（{}）已被修改，已发布迁移只追加不改写", m.name);
    }
}

#[test]
fn 未迁移的库应用账号启动即报错() {
    let Some(db) = TestDb::create_empty() else { return };
    let error = verify_schema(&mut db.migrator_client(), &main_migrations()).unwrap_err().to_string();
    assert!(error.contains("还没有建表"), "{error}");
}

fn seed_rows(client: &mut postgres::Client) {
    client
        .batch_execute(
            "INSERT INTO identity_mappings(username, role) VALUES ('a','管理员'), ('b','管理员');
             INSERT INTO notifications(kind, title, body, created_at, dedupe_key) VALUES
               ('测试','一','x','2026-12-13T08:00:00+08:00','k1'), ('测试','二','x','2026-12-13T08:00:00+08:00','k2');",
        )
        .unwrap();
}

#[test]
fn 写事务入口_制造一次死锁后自动重试成功() {
    let Some(db) = TestDb::create() else { return };
    seed_rows(&mut db.migrator_client());
    let barrier = Arc::new(Barrier::new(2));
    let before = tx_stats();
    let run = |first: &'static str, second: &'static str| {
        let config = db.app.clone();
        let barrier = barrier.clone();
        std::thread::spawn(move || {
            let mut client = config.connect(postgres::NoTls).unwrap();
            let first_attempt = AtomicBool::new(true);
            write_tx_counted(&mut client, "测试·交叉加锁", |tx| {
                tx.execute("UPDATE notifications SET body=body||'1' WHERE dedupe_key=$1", &[&first])?;
                // 只在第一次尝试时两边对齐，制造「各持一把、再要对方那把」的死锁环；重试时不再等待
                if first_attempt.swap(false, Ordering::SeqCst) {
                    barrier.wait();
                }
                tx.execute("UPDATE notifications SET body=body||'2' WHERE dedupe_key=$1", &[&second])?;
                Ok(())
            })
            .map(|(_, retries)| retries)
        })
    };
    let a = run("k1", "k2");
    let b = run("k2", "k1");
    let retries = [a.join().unwrap().expect("事务一最终成功"), b.join().unwrap().expect("事务二最终成功")];
    assert_eq!(retries.iter().filter(|r| **r >= 1).count(), 1, "恰好一边被判死锁并重试成功：{retries:?}");
    assert!(tx_stats().deadlock_retries > before.deadlock_retries, "死锁重试计入监控计数");
    let bodies: Vec<String> =
        db.app_client().query("SELECT body FROM notifications ORDER BY id", &[]).unwrap().iter().map(|r| r.get(0)).collect();
    assert!(bodies.iter().all(|b| b.len() == 3), "两个事务都完整生效、没有只写一半：{bodies:?}");
}

#[test]
fn 写事务入口_连续失败给出明确报错且不留半截() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let mut attempts = 0;
    let error = write_tx(&mut client, "测试·一直冲突", |tx| {
        attempts += 1;
        tx.execute("INSERT INTO identity_mappings(username, role) VALUES ($1, '管理员')", &[&format!("u{attempts}")])?;
        tx.batch_execute("DO $$ BEGIN RAISE EXCEPTION '模拟冲突' USING ERRCODE = '40001'; END $$")?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(attempts, 1 + tx::MAX_RETRIES as usize, "第一次 + 重试 3 次");
    let text = format!("{error:#}");
    assert!(text.contains("测试·一直冲突") && text.contains("重试 3 次仍失败") && text.contains("40001"), "{text}");
    let left: i64 = client.query_one("SELECT count(*) FROM identity_mappings", &[]).unwrap().get(0);
    assert_eq!(left, 0, "每次都整体回滚");
    // 不可重试的错误不重试，原样返回
    let mut once = 0;
    let error = write_tx(&mut client, "测试·约束错误", |tx| {
        once += 1;
        tx.execute("INSERT INTO identity_mappings(username) VALUES ('x')", &[])?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(once, 1);
    assert!(retryable_state(&error).is_none());
}

#[test]
fn 等锁超时按连接设置生效并可重试() {
    let Some(db) = TestDb::create() else { return };
    seed_rows(&mut db.migrator_client());
    let pool = db.app_pool(std::time::Duration::from_millis(150), 2);
    let mut holder = db.app_client();
    let mut hold = holder.transaction().unwrap();
    hold.execute("UPDATE notifications SET body='占着' WHERE dedupe_key='k1'", &[]).unwrap();
    let mut client = pool.get().unwrap();
    let shown: String = client.query_one("SHOW lock_timeout", &[]).unwrap().get(0);
    assert_eq!(shown, "150ms");
    let error = write_tx(&mut client, "测试·等锁", |tx| {
        tx.execute("UPDATE notifications SET body='抢' WHERE dedupe_key='k1'", &[])?;
        Ok(())
    })
    .unwrap_err();
    assert_eq!(retryable_state(&error), Some(SqlState::LOCK_NOT_AVAILABLE));
    hold.rollback().unwrap();
    write_tx(&mut client, "测试·等锁", |tx| {
        tx.execute("UPDATE notifications SET body='抢到' WHERE dedupe_key='k1'", &[])?;
        Ok(())
    })
    .expect("锁放开后能写");
}

#[test]
fn 条件更新_只命中一行才算抢到() {
    let Some(db) = TestDb::create() else { return };
    seed_rows(&mut db.migrator_client());
    let mut client = db.app_client();
    let claimed = write_tx(&mut client, "测试·条件更新", |tx| {
        update_one(tx, "UPDATE notifications SET handled_at='2026-12-13T09:00:00+08:00' WHERE dedupe_key=$1 AND handled_at IS NULL", &[&"k1"])
    })
    .unwrap();
    assert!(claimed);
    let again = write_tx(&mut client, "测试·条件更新", |tx| {
        update_one(tx, "UPDATE notifications SET handled_at='2026-12-13T10:00:00+08:00' WHERE dedupe_key=$1 AND handled_at IS NULL", &[&"k1"])
    })
    .unwrap();
    assert!(!again, "已被处理的不会再改一遍");
    assert!(write_tx(&mut client, "测试·条件更新", |tx| update_one(tx, "UPDATE notifications SET body='x'", &[])).is_err(), "命中多行是写法错误");
}

fn seed_devices(client: &mut postgres::Client, count: i64) {
    for id in 1..=count {
        client
            .execute(
                "INSERT INTO devices(id, code, division, qr_token, created_at) VALUES ($1, $2, '一部', $3, '2026-12-13T08:00:00+08:00')",
                &[&id, &format!("M-{id}"), &format!("t{id}")],
            )
            .unwrap();
    }
}

#[test]
fn 设备锁_按设备号升序一次锁齐_乱序并发不死锁() {
    let Some(db) = TestDb::create() else { return };
    seed_devices(&mut db.migrator_client(), 6);
    let before = tx_stats();
    let handles: Vec<_> = (0..6)
        .map(|worker| {
            let config = db.app.clone();
            std::thread::spawn(move || {
                let mut client = config.connect(postgres::NoTls).unwrap();
                for round in 0..20 {
                    // 每个线程按不同顺序传入设备号（含重复与不存在的 99）
                    let mut ids: Vec<i64> = vec![6, 1, 4, 3, 99, 2, 5, 3];
                    let shift = (worker + round) % ids.len();
                    ids.rotate_left(shift);
                    if worker % 2 == 1 {
                        ids.reverse();
                    }
                    let locked = write_tx(&mut client, "测试·多设备", |tx| {
                        let locked = lock_devices(tx, &ids)?;
                        for id in &locked {
                            tx.execute("UPDATE devices SET category = category || 'x' WHERE id=$1", &[id])?;
                        }
                        Ok(locked)
                    })
                    .unwrap();
                    assert_eq!(locked, vec![1, 2, 3, 4, 5, 6], "升序、去重、不含不存在的设备");
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(tx_stats().deadlock_retries, before.deadlock_retries, "按升序拿锁不会出现死锁");
    let lengths: Vec<i64> = db
        .app_client()
        .query("SELECT length(category)::BIGINT FROM devices ORDER BY id", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(lengths, vec![120; 6], "6 个线程 × 20 轮，每台设备都改了 120 次、一次没丢");
}

#[test]
fn 设备锁_不挡同设备的外键插入_只挡另一个设备锁() {
    let Some(db) = TestDb::create() else { return };
    seed_devices(&mut db.migrator_client(), 1);
    let mut holder = db.app_client();
    let mut hold = holder.transaction().unwrap();
    assert!(lock_device(&mut hold, 1).unwrap());
    assert!(!lock_device(&mut hold, 42).unwrap(), "不存在的设备返回 false");
    let pool = db.app_pool(std::time::Duration::from_millis(200), 2);
    let mut other = pool.get().unwrap();
    // 引用这台设备的普通插入（外键给设备行加 KEY SHARE）不被设备锁挡住
    other
        .execute(
            "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at)
             VALUES (1, '2026-12-13', 'early', '甲', '2026-12-13T08:00:00+08:00')",
            &[],
        )
        .expect("外键插入不被设备锁挡住");
    // 另一个事务要同一台设备的设备锁，等锁超时
    let error = other.transaction().and_then(|mut tx| tx.query("SELECT id FROM devices WHERE id=1 FOR NO KEY UPDATE", &[])).unwrap_err();
    assert_eq!(sql_state(&error), Some(&SqlState::LOCK_NOT_AVAILABLE));
    hold.commit().unwrap();
}
