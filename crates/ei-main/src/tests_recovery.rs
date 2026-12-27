//! 备份、恢复在「出岔子」时的用例：恢复开始时后台停手、重放不多占盘、命令行与备份进程互斥、备份盘没挂上、照片坏了、恢复失败后重做。
//! 顺利的整套流程见 `tests_t74/backup.rs`，签名与公钥见 `tests_t66.rs`、`tests_t87.rs`。
//! 都用正式的后台侧（`PgMainSide`），不用假实现：这里要查的正是几方一起动时的样子。

use crate::backup::pg::PgBackup;
use crate::backup::{self, BackupOutcome};
use crate::durable_fs::{SyncStep, probe};
use crate::main_side::PgMainSide;
use crate::restore::{self, ARCHIVE_DIR, REPLAY_DIR};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use crate::worker::queue::{Executor, Handler, LeaseKeeper, process_until};
use crate::worker::{IMPORT_LANE, pg as worker};
use ei_core::calendar::{factory_now, shift_of};
use std::path::PathBuf;

/// 用正式的后台侧做一件备份、恢复的事。
fn with_backup<T>(fx: &PgFixture, act: impl FnOnce(&PgBackup<'_>) -> T) -> T {
    let pg = fx.pg_config();
    let side = PgMainSide { config: &fx.config, pg: &pg };
    act(&PgBackup { config: &fx.config, pg: &pg, side: &side })
}

fn back_up(fx: &PgFixture) -> BackupOutcome {
    let outcome = with_backup(fx, |b| b.create_backup(backup::TRIGGER_MANUAL, "管理员", true, &[])).unwrap();
    assert!(outcome.ok, "{}", outcome.summary);
    outcome
}

/// 一条点检记录封成包放进收件箱（还没导入），返回包文件名。
fn drop_package(fx: &PgFixture, code: &str, uuid: &str) -> String {
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let record = pg_submission(fx, &fx.device(code), uuid, day, shift, now, &[]);
    let payload = serde_json::json!({ "records": [serde_json::to_value(record).unwrap()] });
    let (_, name, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &name, &data).unwrap();
    name
}

fn archived(fx: &PgFixture, name: &str) -> PathBuf {
    fx.config.data_dir.join(ARCHIVE_DIR).join(name)
}

/// 恢复在后台一轮做到一半时开始：手上这个包导完就停，后面排着的一个也不再领；维护解除后接着导，一条不丢。
#[test]
fn 恢复一开始后台做完手上这一件就停_解除后接着做() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    for (code, uuid) in [("101-01", "recovery-0001"), ("101-02", "recovery-0002")] {
        drop_package(&fx, code, uuid);
    }
    crate::ferry_import::pg::collect_inbox(&fx.config, &mut client).unwrap();
    let (executor, keeper) = (Executor::new(&IMPORT_LANE, 0), LeaseKeeper::new());
    // 导第一个包的当口，管理员点了恢复
    let handler = |client: &mut postgres::Client, task: &crate::worker::queue::Task, executor: &Executor| {
        restore::set_maintenance_flag(&fx.config, "正在恢复数据")?;
        worker::dispatch(&fx.config, client, task, executor)
    };
    let handler: Handler<'_> = &handler;
    let restoring = || restore::maintenance_message(&fx.config).is_some();
    assert_eq!(process_until(&mut client, &IMPORT_LANE, &executor, &keeper, handler, None, &restoring).unwrap(), 1, "只做完手上那一件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1);
    // 正式的一轮走的就是这个判断：标记还在，一个都不领；定时那几项也不做
    assert_eq!(worker::lane_round(&fx.config, &mut client, &IMPORT_LANE, &executor, &keeper, false, None).unwrap(), 0);
    fx.exec("INSERT INTO ferry_imports(filename, kind, result, detail, imported_at) VALUES ('old-heartbeat.pkg','heartbeat','心跳','','2020-01-01T00:00:00+08:00')");
    worker::periodic(&fx.config, &mut client).unwrap();
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports WHERE filename='old-heartbeat.pkg'"), 1, "过期心跳行没人清：定时那一轮也停了手");

    restore::clear_maintenance_flag(&fx.config);
    fx.run_worker();
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 2);
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports WHERE filename='old-heartbeat.pkg'"), 0);
}

/// 重放只给归档包多挂一个名字，不再抄一份；导完暂存区清空，归档里的包和它的归档时刻都不变（再次恢复还要按这个时刻挑包）。
#[test]
fn 重放不复制归档包_导完归档原样还在() {
    let Some(fx) = pg_fixture() else { return };
    let name = drop_package(&fx, "101-01", "recovery-0001");
    fx.run_worker();
    let modified = || std::fs::metadata(archived(&fx, &name)).unwrap().modified().unwrap();
    let archived_at = modified();
    std::thread::sleep(std::time::Duration::from_millis(20));

    with_backup(&fx, |b| b.side.enqueue_replay(0.0, "管理员")).unwrap();
    let staged = fx.config.data_dir.join(REPLAY_DIR).join(&name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let inode = |path: &PathBuf| std::fs::metadata(path).unwrap().ino();
        assert_eq!(inode(&staged), inode(&archived(&fx, &name)), "同一个文件的两个名字，不多占盘");
    }
    fx.run_worker();
    assert!(!staged.exists(), "导完暂存区清掉");
    assert_eq!(modified(), archived_at, "归档还在，归档时刻没被改成现在");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "已有的不重复入账");
}

/// 往照片原图区放一张照片，返回路径。
fn put_photo(fx: &PgFixture, name: &str, bytes: &[u8]) -> PathBuf {
    let path = fx.config.data_dir.join("photos/originals").join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

/// 备份盘上的照片坏了（大小没变，恢复前的快速校验看不出来）：坏的不装、别的照装，结果里写明哪一张；
/// 主系统上原来有的那份不删，留给人看。
#[test]
fn 备份盘上坏了的照片不装回去_如实报出来() {
    let Some(fx) = pg_fixture() else { return };
    let (good, lost, kept) = (put_photo(&fx, "good.jpg", b"good photo"), put_photo(&fx, "lost.jpg", b"lost photo"), put_photo(&fx, "kept.jpg", b"kept photo"));
    let point = back_up(&fx).backup_id;
    let location = backup::default_backup_dir(&fx.config);
    for path in [&lost, &kept] {
        let object = backup::object_path(&location, &backup::file_sha256(path).unwrap());
        std::fs::write(object, b"xxxx photo").unwrap();
    }
    std::fs::remove_file(&good).unwrap();
    std::fs::remove_file(&lost).unwrap();
    std::fs::write(&kept, b"another photo").unwrap(); // 与备份点不同，本该换回去

    let outcome = with_backup(&fx, |b| restore::pg::restore_backup(b, &point, "管理员", None)).unwrap();
    assert!(outcome.ok, "库和其余照片照常恢复：{}", outcome.summary);
    assert_eq!(std::fs::read(&good).unwrap(), b"good photo");
    assert!(!lost.exists(), "坏的没有装回来");
    assert_eq!(std::fs::read(&kept).unwrap(), b"another photo", "换不回来的，原来那份留着");
    assert_eq!(outcome.damaged_files.len(), 2, "{:?}", outcome.damaged_files);
    for text in ["photos 补回 1 个", "已损坏没有装回 2 个", "originals/lost.jpg（内容与校验和不符）", "请检查备份盘"] {
        assert!(outcome.summary.contains(text), "说明里要有「{text}」：{}", outcome.summary);
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE title LIKE '%有 2 个照片等文件没能装回' AND handled_at IS NULL"), 1, "通知清单里挂着等人看");
}

/// 落盘失败就不能报成功：备份在改名入位、记「成功」之前落盘，恢复在报完成之前落盘。
#[test]
fn 没落到盘上不报成功() {
    let Some(fx) = pg_fixture() else { return };
    put_photo(&fx, "a.jpg", b"photo");
    let point = back_up(&fx).backup_id;
    let state_of_latest = || backup::list_runs(&backup::open_ops(&fx.config).unwrap(), 1).unwrap().remove(0).state;

    // 整盘落盘那一步报错（盘掉了、写满）；此刻清单还只写着「进行中」
    let config = fx.config.clone();
    let guard = probe::observe(move |step| {
        if matches!(step, SyncStep::Filesystem(_)) {
            let latest = backup::list_runs(&backup::open_ops(&config).unwrap(), 1).unwrap().remove(0);
            assert_eq!(latest.state, backup::RUN_RUNNING, "落盘在记成功之前");
            return Err(std::io::Error::other("模拟：盘掉了"));
        }
        Ok(())
    });
    let outcome = with_backup(&fx, |b| b.create_backup(backup::TRIGGER_MANUAL, "管理员", true, &[])).unwrap();
    assert!(!outcome.ok && outcome.summary.contains("盘掉了"), "{}", outcome.summary);
    assert_eq!(state_of_latest(), backup::RUN_FAILED);
    assert!(!backup::snapshot_dir(&backup::default_backup_dir(&fx.config), &outcome.backup_id).exists(), "没落盘的不入位");
    drop(guard);

    // 恢复：照片写回之后的落盘报错，不报成功、维护态保持
    let data_dir = fx.config.data_dir.clone();
    let guard = probe::observe(move |step| if *step == SyncStep::Filesystem(data_dir.clone()) { Err(std::io::Error::other("模拟：盘掉了")) } else { Ok(()) });
    let outcome = with_backup(&fx, |b| restore::pg::restore_backup(b, &point, "管理员", None)).unwrap();
    assert!(!outcome.ok && outcome.summary.contains("需人工处置") && outcome.summary.contains("盘掉了"), "{}", outcome.summary);
    assert!(restore::maintenance_message(&fx.config).is_some());
    drop(guard);
}

/// 备份盘没挂上：备份目录是系统盘上的一个空目录。不写进去、记失败并告警；挂好后自动补上到点那一份；换了新盘由人确认后重新开始。
#[test]
fn 备份盘没挂上_不写进空挂载点_挂好自动补_换新盘要确认() {
    let Some(fx) = pg_fixture() else { return };
    let location = backup::default_backup_dir(&fx.config);
    back_up(&fx);
    assert!(location.join(backup::disk::DISK_ID_FILE).is_file(), "第一次备份就放下标识");
    let alarms = || backup::watch(&fx.config, &factory_now()).unwrap().alarms.into_iter().filter(|text| text.contains("备份盘标识")).collect::<Vec<_>>();
    assert!(alarms().is_empty());

    // 盘掉了：原来的内容都不在，挂载点还在、还写得进
    let unplugged = location.with_extension("unplugged");
    std::fs::rename(&location, &unplugged).unwrap();
    std::fs::create_dir_all(&location).unwrap();
    let ops = backup::open_ops(&fx.config).unwrap();
    // 到点的定时备份：不写，但要留下一条失败
    ops.execute("INSERT INTO backup_settings(key, value) VALUES ('_last_scheduled_slot', '2020-01-01T02:00:00+08:00') ON CONFLICT(key) DO UPDATE SET value=excluded.value", []).unwrap();
    fx.run_backup_worker();
    let latest = backup::list_runs(&ops, 1).unwrap().remove(0);
    assert_eq!(latest.state, backup::RUN_FAILED);
    assert!(latest.detail.unwrap().contains("多半是备份盘没挂上"));
    drop_package(&fx, "101-01", "recovery-0001");
    fx.run_worker();
    fx.run_backup_worker();
    assert_eq!(std::fs::read_dir(&location).unwrap().count(), 0, "空挂载点里一个字节都没写，归档包也没抄进去");
    assert!(alarms()[0].contains("--new-disk") && alarms()[0].contains("挂好后会自动补做一份"), "{:?}", alarms());
    let failed_runs = backup::list_runs(&ops, 50).unwrap().len();

    // 挂回来：不等明晚，下一轮就补上，归档包也接着抄
    std::fs::remove_dir(&location).unwrap();
    std::fs::rename(&unplugged, &location).unwrap();
    fx.run_backup_worker();
    let runs = backup::list_runs(&ops, 50).unwrap();
    assert_eq!((runs.len(), runs[0].state.as_str(), runs[0].trigger.as_str()), (failed_runs + 1, backup::RUN_OK, backup::TRIGGER_SCHEDULED));
    assert!(location.join(restore::ARCHIVE_MIRROR_DIR).is_dir() && alarms().is_empty());
    fx.run_backup_worker();
    assert_eq!(backup::list_runs(&ops, 50).unwrap().len(), failed_runs + 1, "只补一份");

    // 挂上的是另一块盘（标识不同）：同样不写；人确认换新盘后重新开始
    std::fs::write(location.join(backup::disk::DISK_ID_FILE), "别的盘\n").unwrap();
    let refused = with_backup(&fx, |b| b.create_backup(backup::TRIGGER_MANUAL, "管理员", true, &[])).unwrap();
    assert!(!refused.ok && refused.summary.contains("不是原来那块盘"), "{}", refused.summary);
    backup::disk::forget(&ops, &location).unwrap();
    back_up(&fx);
}

/// 命令行正在恢复时，备份进程不许插手：到点的备份、页面请求都等着，更不能把恢复立的维护标记当成中断留下的撤掉。
/// 命令行那边断了（被掐、断电），锁自动放开，备份进程接着把留下的「执行中」处置掉。
#[test]
fn 命令行恢复途中备份进程让开_中断了才由它处置() {
    let Some(fx) = pg_fixture() else { return };
    let ops = backup::open_ops(&fx.config).unwrap();
    let worker_round = || crate::main_side::run_backup_worker(&fx.config, &fx.pg_config(), true).unwrap();
    // 命令行这边：拿着独占，恢复做到一半（库还没写回）
    let exclusive = backup::exclusive::try_take(&fx.config.data_dir).unwrap().expect("没人占着");
    ops.execute("INSERT INTO restore_log(backup_id, requested_by, started_at, state) VALUES ('b1','命令行','t','running')", []).unwrap();
    restore::set_maintenance_flag(&fx.config, "正在恢复数据").unwrap();
    backup::submit_request(&ops, backup::ACTION_BACKUP, "管理员", None).unwrap().unwrap();

    worker_round(); // 备份进程这时重启：以前会当场撤掉维护标记、开始备份
    let restore_state = || -> String { ops.query_row("SELECT state FROM restore_log", [], |r| r.get(0)).unwrap() };
    assert!(restore::maintenance_message(&fx.config).is_some() && restore_state() == "running");
    assert!(backup::list_runs(&ops, 10).unwrap().is_empty(), "恢复途中不备份");
    assert!(backup::service_status(&ops).unwrap().0, "备份进程自己好好的，心跳照报");

    drop(exclusive); // 命令行被掐断
    worker_round();
    assert!(restore::maintenance_message(&fx.config).is_none() && restore_state() == "failed", "库没写回就断的：记失败、撤标记");
    let runs = backup::list_runs(&ops, 10).unwrap();
    assert_eq!((runs.len(), runs[0].state.as_str()), (1, backup::RUN_OK), "排着的页面请求接着做");
}

/// 备份进程每两秒一轮：归档包随到随抄不等那一分钟的例行核对；归档没变化时什么都不做。
#[test]
fn 例行核对隔一分钟_新归档包仍随到随抄() {
    let Some(fx) = pg_fixture() else { return };
    back_up(&fx);
    let mut state = backup::duties::DutyState::default();
    let mut round = || with_backup(&fx, |b| b.duty_round(&mut state)).unwrap();
    round();
    let mirror = backup::default_backup_dir(&fx.config).join(restore::ARCHIVE_MIRROR_DIR);
    assert!(!mirror.exists());
    let name = drop_package(&fx, "101-01", "recovery-0001");
    fx.run_worker();
    round();
    assert!(mirror.join(&name).is_file(), "紧接着的下一轮就抄过去了");
    std::fs::remove_file(mirror.join(&name)).unwrap();
    round();
    assert!(!mirror.join(&name).exists(), "归档没有新包，这一轮不再逐个比对");
}

/// 记下告警日志的文字（只在 `with_default` 包住的那段、本线程里生效）。
#[derive(Clone, Default)]
struct WarnLog(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl tracing::field::Visit for WarnLog {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0.lock().unwrap().push(format!("{value:?}"));
        }
    }
}

impl tracing::Subscriber for WarnLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut self.clone());
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// 备份目录里有一份别的机器签的备份：原来每一轮都打一条同样的告警，日志刷屏；现在头一次打，原因变了再打，别的时候不出声。
#[test]
fn 签名不认的备份_同一个原因只打一次日志() {
    let Some(fx) = pg_fixture() else { return };
    let id = back_up(&fx).backup_id;
    // 清单里没有它、签名又认不得：等于从别处拷来的一份
    backup::open_ops(&fx.config).unwrap().execute("DELETE FROM backup_runs", []).unwrap();
    let signature = backup::snapshot_dir(&backup::default_backup_dir(&fx.config), &id).join(backup::pg::SIGNATURE_FILE);
    std::fs::write(&signature, "ed25519\n别的机器的密钥\nabcd\n").unwrap();
    let (log, mut refused) = (WarnLog::default(), backup::pg::RefusedSnapshots::new());
    tracing::subscriber::with_default(log.clone(), || {
        let mut sync = || with_backup(&fx, |b| b.sync_catalog_noting(None, &mut refused)).unwrap();
        (0..5).for_each(|_| assert_eq!(sync(), 0));
        assert_eq!(log.0.lock().unwrap().len(), 1, "{:?}", log.0.lock().unwrap());
        std::fs::write(&signature, "hmac-sha256\nx\ny\n").unwrap();
        (0..5).for_each(|_| assert_eq!(sync(), 0));
    });
    let lines = log.0.lock().unwrap().clone();
    assert!(lines.len() == 2 && lines[0].contains("不在本机认可的公钥里") && lines[1].contains("hmac-sha256 不认识"), "{lines:?}");
}

/// 恢复做到重放那一步断了，管理员按提示重做同一个备份点：该补回几条仍要照实说。
/// 主库这时已经是备份点的样子，再去库里查只会得到「应补回 0 条」，丢了记录也看不出来。
#[test]
fn 恢复没做完再重做_应补回几条照实报() {
    let Some(fx) = pg_fixture() else { return };
    let point = back_up(&fx).backup_id;
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let packages = [drop_package(&fx, "101-01", "recovery-0001"), drop_package(&fx, "101-02", "recovery-0002")];
    fx.run_worker();
    let ops = backup::open_ops(&fx.config).unwrap();
    let kept_baseline = || -> i64 { ops.query_row("SELECT COUNT(*) FROM restore_baseline", [], |r| r.get(0)).unwrap() };

    // 头一次：库写回之后、重放之前断了（重放暂存区的位置被一个文件占着，建不了目录）
    let staging = fx.config.data_dir.join(REPLAY_DIR);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::write(&staging, b"x").unwrap();
    let restore = || with_backup(&fx, |b| restore::pg::restore_backup(b, &point, "管理员", None)).unwrap();
    let first = restore();
    assert!(!first.ok && first.summary.contains("需人工处置"), "{}", first.summary);
    assert_eq!((first.expected, kept_baseline()), (2, 2));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0, "主库已是备份点的数据");
    std::fs::remove_file(&staging).unwrap();

    // 其中一个包已经不在归档里了（过了保留期）：重做时要说清楚应补回 2 条、有 1 条没补回
    std::fs::remove_file(archived(&fx, &packages[0])).unwrap();
    let again = restore();
    assert!(again.ok, "{}", again.summary);
    assert_eq!((again.expected, again.replay.imported, again.missing.as_slice()), (2, 1, &["recovery-0001".to_string()][..]), "{}", again.summary);
    assert_eq!(kept_baseline(), 0, "做完就不留了");
}

/// 没有备份点再用的照片：平时每七天清一次，一次到期好几份（调短了保留天数）当场清；还有备份点要用的一张不删。
#[test]
fn 备份盘上没人用的照片隔几天清一次_调短保留天数当场清() {
    let Some(fx) = pg_fixture() else { return };
    let location = backup::default_backup_dir(&fx.config);
    let ops = backup::open_ops(&fx.config).unwrap();
    let object = |bytes: &[u8]| {
        let path = put_photo(&fx, "probe.jpg", bytes);
        let sha = backup::file_sha256(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        backup::object_path(&location, &sha)
    };
    let (kept, gone) = (object(b"kept"), object(b"gone"));
    put_photo(&fx, "kept.jpg", b"kept");
    let photo = put_photo(&fx, "gone.jpg", b"gone");
    let (first, second) = (back_up(&fx).backup_id, back_up(&fx).backup_id);
    std::fs::remove_file(&photo).unwrap(); // 照片到期轮换删掉，此后的备份点不再含它
    back_up(&fx);
    let age = |id: &str| ops.execute("UPDATE backup_runs SET started_epoch=started_epoch-40*86400 WHERE id=?", [id]).unwrap();
    let prune = || backup::prune_expired(&fx.config, &backup::load_settings(&ops, &fx.config).unwrap(), &[]).unwrap();

    age(&first);
    assert_eq!(prune(), vec![first]);
    assert!(gone.exists(), "第二份还要用");
    age(&second);
    assert_eq!(prune(), vec![second]);
    assert!(gone.exists(), "没人用了，但离上次清理不到七天");
    ops.execute("UPDATE backup_settings SET value='0' WHERE key='_last_sweep'", []).unwrap();
    prune();
    assert!(!gone.exists() && kept.exists());

    // 一次到期两份：不等七天
    let photo = put_photo(&fx, "gone.jpg", b"gone");
    let pair = [back_up(&fx).backup_id, back_up(&fx).backup_id];
    std::fs::remove_file(&photo).unwrap();
    back_up(&fx);
    pair.iter().for_each(|id| {
        age(id);
    });
    assert_eq!(prune().len(), 2);
    assert!(!gone.exists() && kept.exists());
}
