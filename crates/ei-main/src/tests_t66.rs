//! 工单 #66 验收测试：备份停了要告警、照片盘与备份盘余量首页看得到（①）；基础备份流水进巡检（②）；
//! 旧签名的备份在清单里标「不能恢复」，一份能用的都没有时马上补一份（③）。

use crate::backup;
use crate::pg::health::{CheckOptions, Level, collect};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_visit};
use crate::watchdog::{Board, PROCESS_BACKUP, backup_watch};
use ei_core::calendar::factory_now;

/// 清单里的 (编号, 状态, 说明)，新的在前。
fn runs(fx: &PgFixture) -> Vec<(String, String, String)> {
    let ops = backup::open_ops(&fx.config).unwrap();
    backup::list_runs(&ops, 50).unwrap().into_iter().map(|run| (run.id, run.state, run.detail.unwrap_or_default())).collect()
}

fn request_backup(fx: &PgFixture) {
    backup::submit_request(&backup::open_ops(&fx.config).unwrap(), backup::ACTION_BACKUP, "管理员", None).unwrap().unwrap();
    fx.run_backup_worker();
}

/// 备份进程报到一次（与 `main_side::run_backup_worker` 同一写法）。
fn beat(fx: &PgFixture) {
    let watch = backup::watch(&fx.config, &factory_now()).unwrap();
    Board::new(PROCESS_BACKUP).beat_with(&mut fx.client(), &watch).unwrap();
}

/// 现在的备份告警；跑测试的机器自己磁盘快满时会多出余量告警，与用例无关，去掉。
fn alarms(fx: &PgFixture) -> Vec<String> {
    backup_watch(&mut fx.client()).unwrap().alarms.into_iter().filter(|text| !text.contains("请清理或扩盘")).collect()
}

#[test]
fn t66_旧签名备份标不能恢复_没有能用的马上补一份_只补一份() {
    let Some(fx) = pg_fixture() else { return };
    request_backup(&fx);
    let (old, state, _) = runs(&fx).remove(0);
    assert_eq!(state, backup::RUN_OK);
    // 升级前用旧签名（HMAC）签的备份：清单里原来记的是「成功」
    let directory = backup::snapshot_dir(&backup::default_backup_dir(&fx.config), &old);
    let signature = directory.join("manifest.sig");
    let genuine = std::fs::read_to_string(&signature).unwrap();
    std::fs::write(&signature, format!("hmac-sha256\n{}\nabcd\n", genuine.lines().nth(1).unwrap())).unwrap();
    fx.run_backup_worker();
    let after = runs(&fx);
    assert_eq!(after.len(), 2, "没有能用的备份，不等今晚，马上补一份");
    assert_eq!(after[0].1, backup::RUN_OK);
    assert_eq!((after[1].0.as_str(), after[1].1.as_str()), (old.as_str(), backup::RUN_UNUSABLE));
    assert!(after[1].2.contains("旧签名（HMAC）"), "{}", after[1].2);
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(page.contains("data-run-state=\"unusable\"") && page.contains("不能恢复") && page.contains("旧签名（HMAC）"));
    assert!(!page.contains(&format!("/backup/{old}/restore")) && page.contains(&format!("/backup/{}/restore", after[0].0)), "不能恢复的不给恢复入口");
    fx.run_backup_worker();
    assert_eq!(runs(&fx).len(), 2, "已经有能用的，不再补");

    // 补的那份也没了、又没做成：一小时内不反复试
    std::fs::write(backup::snapshot_dir(&backup::default_backup_dir(&fx.config), &after[0].0).join("manifest.sig"), "hmac-sha256\nx\ny\n").unwrap();
    fx.run_backup_worker();
    assert_eq!(runs(&fx).len(), 2);
    // 切换前旧版（SQLite）的备份：没有签名，回切时旧版要照清单恢复，状态不许动，只标校验不通过
    std::fs::remove_file(&signature).unwrap();
    let manifest = directory.join("manifest.json");
    let original = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, original.replace("\"postgresql\"", "\"sqlite\"")).unwrap();
    let ops = backup::open_ops(&fx.config).unwrap();
    ops.execute("UPDATE backup_runs SET state='ok', detail=NULL WHERE id=?", [&old]).unwrap();
    fx.run_backup_worker();
    let sqlite = backup::find_run(&ops, &old).unwrap().unwrap();
    assert_eq!((sqlite.state.as_str(), sqlite.verify_state.as_deref()), (backup::RUN_OK, Some(backup::VERIFY_FAILED)));
    assert!(backup::watch(&fx.config, &factory_now()).unwrap().lines.contains(&("最近一份能恢复的备份".into(), "还没有".into())), "现在的程序恢复不了，不算能用的");
    std::fs::write(&manifest, original).unwrap();
    // 签名对得上了（如配上原机公钥）：自动回到「成功」
    std::fs::write(&signature, genuine).unwrap();
    fx.run_backup_worker();
    let back = runs(&fx).into_iter().find(|run| run.0 == old).unwrap();
    assert_eq!((back.1.as_str(), back.2.as_str()), (backup::RUN_OK, ""));
}

/// 验签公钥一时读不出（文件坏了、没权限）：说不准能不能恢复，清单上的状态与原因一个字不动，不来回跳；目录不在了照样标出来。
#[test]
fn t66_公钥读不出时备份状态不变() {
    let Some(fx) = pg_fixture() else { return };
    request_backup(&fx);
    let (id, _, _) = runs(&fx).remove(0);
    let directory = backup::snapshot_dir(&backup::default_backup_dir(&fx.config), &id);
    let sync = || {
        let pg = fx.pg_config();
        backup::pg::PgBackup { config: &fx.config, pg: &pg, side: &crate::tests_pgweb::QuietSide }.sync_catalog(None).unwrap();
        runs(&fx).into_iter().find(|run| run.0 == id).unwrap()
    };
    std::fs::write(directory.join("manifest.sig"), "hmac-sha256\nx\ny\n").unwrap();
    let unusable = sync();
    assert_eq!(unusable.1, backup::RUN_UNUSABLE);
    let key = fx.config.data_dir.join(backup::pg::DEFAULT_KEY_FILE);
    let good_key = std::fs::read(&key).unwrap();
    std::fs::write(&key, "坏了").unwrap();
    assert_eq!(sync(), unusable, "公钥读不出，状态与原因都不变");
    let moved = directory.with_extension("moved");
    std::fs::rename(&directory, &moved).unwrap();
    assert_eq!(sync().1, backup::RUN_MISSING, "目录不在了不用公钥也看得出");
    std::fs::rename(&moved, &directory).unwrap();
    assert_eq!(sync().1, backup::RUN_MISSING, "回来了但验不了签，先不当成能恢复的");
    std::fs::write(&key, good_key).unwrap();
    assert_eq!(sync().1, backup::RUN_UNUSABLE, "公钥读得出了，照实标");
}

#[test]
fn t66_首页显示余量_备份停了与盘不见了告警_只给能处理的人() {
    let Some(fx) = pg_fixture() else { return };
    beat(&fx);
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    for text in ["磁盘与备份", "照片盘：已用", "备份盘：已用", "最近一份能恢复的备份：还没有", "还没有一份能恢复的备份", "去备份与恢复"] {
        assert!(page.contains(text), "首页要有「{text}」");
    }
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/", None, None);
    assert!(page.contains("还没有一份能恢复的备份") && !page.contains("去备份与恢复"), "设备部门看得到告警，进不了备份页就不给链接");
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/", None, None);
    assert!(!page.contains("磁盘与备份") && !page.contains("还没有一份能恢复的备份"), "设备员处理不了，不打扰");

    request_backup(&fx);
    beat(&fx);
    assert!(alarms(&fx).is_empty(), "刚备过，没有告警");
    // 三天没有新的
    let ops = backup::open_ops(&fx.config).unwrap();
    let earlier = ei_core::calendar::moment_text(&(factory_now() - chrono::Duration::days(3)));
    ops.execute("UPDATE backup_runs SET started_at=?", [&earlier]).unwrap();
    beat(&fx);
    let stopped = alarms(&fx);
    assert!(stopped.len() == 1 && stopped[0].contains("已 3 天没有新的能恢复的备份"), "{stopped:?}");
    // 备份盘没挂上：目录没了
    std::fs::remove_dir_all(backup::default_backup_dir(&fx.config)).unwrap();
    beat(&fx);
    assert!(alarms(&fx)[0].contains("备份盘没挂上"));
    // 备份进程停了：旧情况不再拿来说事（「没有报到」另有告警）
    fx.exec("UPDATE background_processes SET beat_at=ei_utc_text(now() - interval '1 hour')");
    assert!(alarms(&fx).is_empty());
}

#[test]
fn t66_基础备份没做或失败_巡检与页面顶部都报() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let mut item = |expected: Level| {
        let report = collect(&mut client, &CheckOptions::default()).report;
        let found = report.item("base_backup").expect("有基础备份一项").clone();
        assert_eq!(found.level, expected, "{}", found.value);
        found.value
    };
    let owner = || fx.test_db.migrator.connect(postgres::NoTls).unwrap();
    let record = |ok: bool, hours: i32, detail: &str| {
        owner().execute("INSERT INTO base_backup_runs(finished_at, ok, detail) VALUES (ei_utc_text(now() - make_interval(hours => $1)), $2, $3)", &[&hours, &ok, &detail]).unwrap();
    };
    assert!(item(Level::Warn).contains("还没有记录过"));
    assert!(alarms(&fx).is_empty(), "从没做过的（演示环境）只在巡检里标注意");
    record(true, 5, "20261222-033000，1.2 GB");
    assert!(item(Level::Ok).contains("5 小时前"));
    assert_eq!(backup_watch(&mut fx.client()).unwrap().lines, vec![("数据库基础备份".to_string(), "5 小时前".to_string())]);
    record(false, 1, "备份盘写满");
    assert!(item(Level::Bad).contains("备份盘写满"));
    assert!(alarms(&fx)[0].contains("最近一次没做成：备份盘写满"));
    owner().batch_execute("DELETE FROM base_backup_runs WHERE NOT ok; UPDATE base_backup_runs SET finished_at=ei_utc_text(now() - interval '50 hours')").unwrap();
    assert!(item(Level::Bad).contains("定时任务没跑"));
    assert!(alarms(&fx)[0].contains("已 2 天 没做"));
    assert!(fx.client().execute("INSERT INTO base_backup_runs(finished_at, ok, detail) VALUES ('x', true, 'x')", &[]).is_err(), "应用账号只读");
}
