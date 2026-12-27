//! 主系统 PostgreSQL 任务队列的用例（#42 验收：两个执行者不会领到同一任务；租约回收只收到期的、只收本车道的）。

use super::*;
use crate::pg::testing::TestDb;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Barrier;

const IMPORT: Lane = Lane { name: "导入", kinds: &["import_package", "publish_config"] };
const BACKUP: Lane = Lane { name: "备份", kinds: &["backup_run"] };

fn long(lane: &Lane, index: usize) -> Executor {
    Executor::with_lease(lane, index, Duration::from_secs(300))
}

fn short(lane: &Lane, index: usize) -> Executor {
    Executor::with_lease(lane, index, Duration::from_millis(200))
}

fn state_of(client: &mut Client, task_id: i64) -> (String, Option<String>) {
    let row = client.query_one("SELECT state, claimed_by FROM task_queue WHERE id=$1", &[&task_id]).unwrap();
    (row.get(0), row.get(1))
}

#[test]
fn 四个执行者同时领取_同一任务只被领一次_一个不漏() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    let total = 400;
    write_tx(&mut client, "登记", |tx| {
        for i in 0..total {
            enqueue(tx, "import_package", &json!({ "n": i }), PRIORITY_NORMAL, &format!("包{i}"))?;
        }
        Ok(())
    })
    .unwrap();
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|index| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                let executor = long(&IMPORT, index);
                barrier.wait();
                let mut mine = Vec::new();
                // 一次领 1–3 个，混着领，模拟单个领与成批领同时发生
                while let Ok(batch) = claim(&mut client, &IMPORT, &executor, 1 + index % 3) {
                    if batch.is_empty() {
                        break;
                    }
                    mine.extend(batch.iter().map(|t| t.id));
                }
                (executor.id, mine)
            })
        })
        .collect();
    let mut seen = BTreeSet::new();
    let mut per_executor = Vec::new();
    for handle in handles {
        let (executor, ids) = handle.join().unwrap();
        per_executor.push(ids.len());
        for id in &ids {
            assert!(seen.insert(*id), "任务 {id} 被领了两次");
            let (state, claimed_by) = state_of(&mut client, *id);
            assert_eq!((state.as_str(), claimed_by.as_deref()), ("running", Some(executor.as_str())));
        }
    }
    assert_eq!(seen.len(), total, "有任务没被领到");
    assert!(per_executor.iter().filter(|n| **n > 0).count() >= 2, "四个执行者应并行分到任务：{per_executor:?}");
}

#[test]
fn 车道只取本车道种类_按优先级领() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| {
        enqueue(tx, "backup_run", &json!({}), PRIORITY_HIGH, "备份")?;
        enqueue(tx, "import_package", &json!({}), PRIORITY_LOW, "包")?;
        enqueue(tx, "publish_config", &json!({}), PRIORITY_HIGH, "配置")?;
        Ok(())
    })
    .unwrap();
    let executor = long(&IMPORT, 0);
    let batch = claim(&mut client, &IMPORT, &executor, 5).unwrap();
    assert_eq!(batch.iter().map(|t| t.kind.as_str()).collect::<Vec<_>>(), ["publish_config", "import_package"]);
    assert!(claim_next(&mut client, &IMPORT, &executor).unwrap().is_none());
}

#[test]
fn 租约回收_只收到期的_只收本车道的_续着租的不收() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| {
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "死掉的")?;
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "活着的")?;
        enqueue(tx, "backup_run", &json!({}), PRIORITY_NORMAL, "备份")?;
        Ok(())
    })
    .unwrap();
    let dead = short(&IMPORT, 0);
    // 活着的租期 600 ms、每 50 ms 续一次（余量 12 倍，CI 负载下一次调度延迟不至于让它过期）；
    // 总共等 ~1 s，超过它自己的租期，所以它还在跑靠的确实是续租
    let alive = Executor::with_lease(&IMPORT, 1, Duration::from_millis(600));
    let dead_task = claim_next(&mut client, &IMPORT, &dead).unwrap().unwrap();
    let alive_task = claim_next(&mut client, &IMPORT, &alive).unwrap().unwrap();
    let backup = short(&BACKUP, 0);
    let backup_task = claim_next(&mut client, &BACKUP, &backup).unwrap().unwrap();
    // 「活着的」执行者一直在续租，「死掉的」不续；备份车道的也不续，但导入车道的回收碰不到它
    let keeper = LeaseKeeper::new();
    let _guard = keeper.hold(&alive, &alive_task);
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(50));
        keeper.renew_all(&mut client, alive.lease).unwrap();
    }
    assert_eq!(reclaim_expired(&mut client, &IMPORT).unwrap(), 1);
    assert_eq!(state_of(&mut client, dead_task.id), ("pending".into(), None));
    assert_eq!(state_of(&mut client, alive_task.id).0, "running");
    assert_eq!(state_of(&mut client, backup_task.id).0, "running", "别的车道的任务不归本车道回收");
    // 回收后立刻可领，尝试次数接着算
    let again = claim_next(&mut client, &IMPORT, &long(&IMPORT, 2)).unwrap().unwrap();
    assert_eq!((again.id, again.attempts), (dead_task.id, 2));
}

#[test]
fn 租约失效后旧执行者的完成写不回去_业务写入一起回滚() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包")).unwrap();
    let slow = short(&IMPORT, 0);
    let task = claim_next(&mut client, &IMPORT, &slow).unwrap().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(reclaim_expired(&mut client, &IMPORT).unwrap(), 1);
    let fast = long(&IMPORT, 1);
    let taken = claim_next(&mut client, &IMPORT, &fast).unwrap().unwrap();
    assert_eq!(taken.id, task.id);
    // 旧执行者这时才做完：业务写入与完成同一事务，完成写不回去 → 整笔回滚
    let late = run_in_write_tx(&mut client, &task, &slow, "测试", |tx| crate::store::pg::audit(tx, "旧执行者", "导入", "x"));
    let error = late.unwrap_err();
    assert!(error.chain().any(|cause| cause.downcast_ref::<LeaseLost>().is_some()), "{error:#}");
    assert!(!mark_failed(&mut client, &task, &slow, "迟到的失败").unwrap(), "旧执行者也记不了失败");
    let audits: i64 = client.query_one("SELECT COUNT(*) FROM audit_log", &[]).unwrap().get(0);
    assert_eq!(audits, 0, "旧执行者的业务写入随事务回滚");
    run_in_write_tx(&mut client, &taken, &fast, "测试", |tx| crate::store::pg::audit(tx, "新执行者", "导入", "x")).unwrap();
    assert_eq!(state_of(&mut client, task.id).0, "done");
}

#[test]
fn 失败退避_到上限转人工_两人同时重试只放回一次() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包")).unwrap();
    let executor = long(&IMPORT, 0);
    let keeper = LeaseKeeper::new();
    let boom: Handler<'_> = &|_, _, _| anyhow::bail!("模拟故障");
    assert_eq!(process_available(&mut client, &IMPORT, &executor, &keeper, boom, None).unwrap(), 1);
    let row = client.query_one("SELECT state, last_error, available_at > ei_utc_text(now()), claimed_by FROM task_queue", &[]).unwrap();
    assert_eq!((row.get::<_, String>(0), row.get::<_, String>(1), row.get::<_, bool>(2)), ("pending".into(), "模拟故障".into(), true));
    assert_eq!(row.get::<_, Option<String>>(3), None, "退避等待中的任务不挂在执行者名下");
    // 退避未到不领
    assert_eq!(process_available(&mut client, &IMPORT, &executor, &keeper, boom, None).unwrap(), 0);
    client.execute("UPDATE task_queue SET attempts=$1, available_at='2000-01-01T00:00:00.000Z'", &[&(MAX_ATTEMPTS - 1)]).unwrap();
    process_available(&mut client, &IMPORT, &executor, &keeper, boom, None).unwrap();
    let task_id: i64 = client.query_one("SELECT id FROM task_queue WHERE state='failed'", &[]).unwrap().get(0);
    assert_eq!(stats(&mut client).unwrap().failed_tasks.len(), 1);
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                retry_failed(&mut client, task_id).unwrap()
            })
        })
        .collect();
    let results: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| **r).count(), 1, "两人同时点重试只放回一次");
}

#[test]
fn 中断太多次的任务回收时直接转人工() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "一碰就崩的包")).unwrap();
    client.execute("UPDATE task_queue SET attempts=$1", &[&(MAX_ATTEMPTS - 1)]).unwrap();
    let task = claim_next(&mut client, &IMPORT, &short(&IMPORT, 0)).unwrap().unwrap();
    assert_eq!(task.attempts, MAX_ATTEMPTS);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(reclaim_expired(&mut client, &IMPORT).unwrap(), 1);
    assert_eq!(state_of(&mut client, task.id).0, "failed");
}

#[test]
fn 同一对象并发登记只登记一次() {
    let Some(db) = TestDb::create() else { return };
    let barrier = Arc::new(Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                write_tx(&mut client, "收件", |tx| {
                    let first = enqueue_unique(tx, "import_package", &json!({ "filename": "a.pkg" }), PRIORITY_HIGH, "a.pkg")?;
                    let other = enqueue_unique(tx, "import_package", &json!({ "filename": "b.pkg" }), PRIORITY_HIGH, "b.pkg")?;
                    Ok((first.is_some(), other.is_some()))
                })
                .unwrap()
            })
        })
        .collect();
    let results: Vec<(bool, bool)> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.0).count(), 1);
    assert_eq!(results.iter().filter(|r| r.1).count(), 1);
    let mut client = db.app_client();
    let count: i64 = client.query_one("SELECT COUNT(*) FROM task_queue", &[]).unwrap().get(0);
    assert_eq!(count, 2);
}

#[test]
fn 处理函数没写库也补记完成_统计与清理() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| {
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包1")?;
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包2")
    })
    .unwrap();
    let executor = long(&IMPORT, 0);
    let keeper = LeaseKeeper::new();
    let skip: Handler<'_> = &|_, _, _| Ok(());
    assert_eq!(process_available(&mut client, &IMPORT, &executor, &keeper, skip, Some(1)).unwrap(), 1);
    let queue = stats(&mut client).unwrap();
    assert_eq!((queue.pending, queue.running, queue.done, queue.failed), (1, 0, 1, 0));
    assert_eq!(queue.waiting_by_kind, vec![("import_package".to_string(), 1)]);
    assert!(has_open_task(&mut client, "import_package", "包2").unwrap());
    assert!(!has_open_task(&mut client, "import_package", "包1").unwrap());
    client.execute("UPDATE task_queue SET finished_at='2000-01-01T00:00:00.000Z' WHERE state='done'", &[]).unwrap();
    assert_eq!(purge_finished(&mut client).unwrap(), 1);
}

#[test]
fn t64_环境故障不占次数_程序崩溃不带倒执行者_全部重试() {
    let Some(db) = TestDb::create() else { return };
    let mut client = db.app_client();
    write_tx(&mut client, "登记", |tx| {
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包一")?;
        enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "包二")
    })
    .unwrap();
    let (executor, keeper) = (long(&IMPORT, 0), LeaseKeeper::new());
    let make_due = |client: &mut Client| {
        client.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z'", &[]).unwrap();
    };
    let disk_full: Handler<'_> = &|_, _, _| Err(anyhow::Error::from(std::io::Error::from_raw_os_error(28)).context("写照片"));
    for _ in 0..MAX_ATTEMPTS + 2 {
        make_due(&mut client);
        assert_eq!(process_available(&mut client, &IMPORT, &executor, &keeper, disk_full, None).unwrap(), 1, "碰到环境故障本轮就停");
    }
    let row = client.query_one("SELECT COUNT(*), MAX(attempts) FROM task_queue WHERE state='pending' AND claimed_by IS NULL", &[]).unwrap();
    assert_eq!((row.get::<_, i64>(0), row.get::<_, i64>(1)), (2, 0));
    assert_eq!(stats(&mut client).unwrap().retrying, 1);
    // 库那边的毛病也认：等锁超时算环境故障，主键冲突不算
    let locked = client.batch_execute("DO $$ BEGIN RAISE EXCEPTION '等锁超时' USING ERRCODE='55P03'; END $$").unwrap_err();
    let duplicate = client.batch_execute("DO $$ BEGIN RAISE EXCEPTION '重复' USING ERRCODE='23505'; END $$").unwrap_err();
    assert!(is_environment(&anyhow::Error::from(locked)) && !is_environment(&anyhow::Error::from(duplicate)));
    // 处理函数在写事务中途崩溃：事务回滚，两个任务都按失败记，执行者照常往下走
    client.execute("UPDATE task_queue SET attempts=$1", &[&(MAX_ATTEMPTS - 1)]).unwrap();
    make_due(&mut client);
    let crash: Handler<'_> = &|client, _, _| {
        write_tx(client, "写一半", |tx| {
            crate::store::pg::audit(tx, "测试", "写一半", "x")?;
            panic!("下标越界")
        })
    };
    assert_eq!(process_available(&mut client, &IMPORT, &executor, &keeper, crash, None).unwrap(), 2);
    let after = stats(&mut client).unwrap();
    assert_eq!(after.failed, 2);
    assert!(after.failed_tasks[0].4.contains("程序崩溃：下标越界"));
    assert_eq!(client.query_one("SELECT COUNT(*) FROM audit_log", &[]).unwrap().get::<_, i64>(0), 0, "写一半的回滚");
    assert_eq!(retry_all_failed(&mut client).unwrap(), 2);
    assert_eq!(retry_all_failed(&mut client).unwrap(), 0);
}

// ---- 工单 #82：要 n 个最多领 n 个 ----
//
// 缺陷只在一种统计信息状态下露头：数据库以为任务表只有一两行（新装的库头一阵、整库恢复之后都是这样），
// 而表里其实有好几条待处理。那时原先的领取语句会被排成「外层逐行扫任务表、内层每行重算一遍挑选」，
// `LIMIT` 不起作用，本车道待处理的全被标成处理中。下面三条用例都先造出这种状态再领。

/// 统计信息里任务表该有的行数：只放 1 条已完成的任务后收集统计信息。
const ROWS_KNOWN_TO_PLANNER: f32 = 1.0;

/// 造出「统计信息以为任务表只有 1 行、实际还有若干条待处理」的状态，返回待处理任务的编号（按登记顺序）。
/// `priorities` 一项一条待处理任务。收集统计信息（`ANALYZE`）要表的主人来做，用迁移账号；其余用应用账号，同正式口径。
fn seed_pending_after_small_table_analyze(db: &TestDb, priorities: &[i64]) -> Vec<i64> {
    let mut client = db.app_client();
    write_tx(&mut client, "登记已完成的", |tx| {
        let id = enqueue(tx, "import_package", &json!({}), PRIORITY_NORMAL, "早已做完的包")?;
        tx.execute(&format!("UPDATE task_queue SET state='done', finished_at={NOW} WHERE id=$1"), &[&id])?;
        Ok(())
    })
    .unwrap();
    let mut owner = db.migrator_client();
    owner.batch_execute("ANALYZE task_queue").unwrap();
    let known: f32 = owner.query_one("SELECT reltuples FROM pg_class WHERE oid='task_queue'::regclass", &[]).unwrap().get(0);
    assert_eq!(known, ROWS_KNOWN_TO_PLANNER, "前提：统计信息以为任务表只有 1 行");
    write_tx(&mut client, "登记待处理的", |tx| {
        priorities.iter().enumerate().map(|(i, priority)| enqueue(tx, "import_package", &json!({ "n": i }), *priority, &format!("包{i}"))).collect()
    })
    .unwrap()
}

/// 一条任务在库里的领取状态：（状态, 尝试次数, 领取者, 租约到期时刻有没有）。
fn claim_state(client: &mut Client, task_id: i64) -> (String, i64, Option<String>, bool) {
    let row = client.query_one("SELECT state, attempts, claimed_by, lease_until IS NOT NULL FROM task_queue WHERE id=$1", &[&task_id]).unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

/// 没被领的任务该有的样子：仍待处理、尝试次数没动、没有领取者、没有租约。
fn untouched() -> (String, i64, Option<String>, bool) {
    ("pending".to_string(), 0, None, false)
}

/// 工单 #82：要 1 个只领 1 个（后台逐个处理任务走的就是这条）。其余的仍是待处理，尝试次数没动、没被记到谁名下——
/// 多领的任务没人处理，要白等一个租期，尝试次数也白占一次。接着再领，按编号一个一个来，一个不漏。
#[test]
fn t82_统计信息以为任务表只有一行时_要一个只领一个_其余仍待处理_尝试次数不动() {
    const PENDING: usize = 3;
    let Some(db) = TestDb::create() else { return };
    let ids = seed_pending_after_small_table_analyze(&db, &[PRIORITY_NORMAL; PENDING]);
    let mut client = db.app_client();
    let executor = long(&IMPORT, 0);
    let first = claim(&mut client, &IMPORT, &executor, 1).unwrap();
    assert_eq!(first.iter().map(|t| (t.id, t.attempts)).collect::<Vec<_>>(), [(ids[0], 1)], "要 1 个只领 1 个，领的是编号最小的");
    assert_eq!(claim_state(&mut client, ids[0]), ("running".to_string(), 1, Some(executor.id.clone()), true));
    for id in &ids[1..] {
        assert_eq!(claim_state(&mut client, *id), untouched(), "没被领的任务 {id} 不该被动过");
    }
    // 接着一个一个领：按编号来，领完为止
    for id in &ids[1..] {
        let next = claim_next(&mut client, &IMPORT, &executor).unwrap().expect("还有待处理的");
        assert_eq!((next.id, next.attempts), (*id, 1));
    }
    assert!(claim_next(&mut client, &IMPORT, &executor).unwrap().is_none());
}

/// 工单 #82：成批领也一样，要 2 个最多领 2 个，挑的是优先级最高、同级里编号最小的；剩下的原样留着，下一批接着按同一顺序领。
#[test]
fn t82_统计信息以为任务表只有一行时_成批领不超过要的个数_按优先级与编号挑() {
    const BATCH: usize = 2;
    let Some(db) = TestDb::create() else { return };
    // 登记顺序：普通、普通、优先、普通、靠后 → 领取顺序应是 优先、普通×3（按编号）、靠后
    let ids = seed_pending_after_small_table_analyze(&db, &[PRIORITY_NORMAL, PRIORITY_NORMAL, PRIORITY_HIGH, PRIORITY_NORMAL, PRIORITY_LOW]);
    let expected_order = [ids[2], ids[0], ids[1], ids[3], ids[4]];
    let mut client = db.app_client();
    let executor = long(&IMPORT, 0);
    let mut claimed = 0;
    for expected in expected_order.chunks(BATCH) {
        let batch = claim(&mut client, &IMPORT, &executor, BATCH).unwrap();
        assert_eq!(batch.iter().map(|t| t.id).collect::<Vec<_>>(), expected, "要 {BATCH} 个最多领 {BATCH} 个，按优先级、编号挑");
        claimed += batch.len();
        for id in &expected_order[..claimed] {
            assert_eq!(claim_state(&mut client, *id), ("running".to_string(), 1, Some(executor.id.clone()), true));
        }
        for id in &expected_order[claimed..] {
            assert_eq!(claim_state(&mut client, *id), untouched(), "没被领的任务 {id} 不该被动过");
        }
    }
    assert!(claim(&mut client, &IMPORT, &executor, BATCH).unwrap().is_empty());
}

/// 工单 #82：几个执行者同时领（每人每次要 1–3 个不等），每次领到的都不超过要的个数，同一任务不会落到两人手里，全部任务一个不漏。
#[test]
fn t82_统计信息以为任务表只有一行时_几个执行者同时领_不重不漏_每次不超过要的个数() {
    const EXECUTORS: usize = 4;
    const PENDING: usize = 30;
    let Some(db) = TestDb::create() else { return };
    let ids = seed_pending_after_small_table_analyze(&db, &[PRIORITY_NORMAL; PENDING]);
    let barrier = Arc::new(Barrier::new(EXECUTORS));
    let handles: Vec<_> = (0..EXECUTORS)
        .map(|index| {
            let barrier = barrier.clone();
            let mut client = db.app_client();
            std::thread::spawn(move || {
                let executor = long(&IMPORT, index);
                let wanted = 1 + index % 3;
                barrier.wait();
                let mut batches = Vec::new();
                while let Ok(batch) = claim(&mut client, &IMPORT, &executor, wanted) {
                    if batch.is_empty() {
                        break;
                    }
                    batches.push(batch.iter().map(|t| t.id).collect::<Vec<_>>());
                }
                (executor.id, wanted, batches)
            })
        })
        .collect();
    let mut client = db.app_client();
    let mut seen = BTreeSet::new();
    for handle in handles {
        let (executor, wanted, batches) = handle.join().unwrap();
        for batch in batches {
            assert!(batch.len() <= wanted, "执行者 {executor} 要 {wanted} 个，一次领到了 {} 个：{batch:?}", batch.len());
            for id in batch {
                assert!(seen.insert(id), "任务 {id} 被领了两次");
                assert_eq!(claim_state(&mut client, id), ("running".to_string(), 1, Some(executor.clone()), true));
            }
        }
    }
    assert_eq!(seen, ids.iter().copied().collect::<BTreeSet<_>>(), "有任务没被领到，或领到了不该领的");
}
