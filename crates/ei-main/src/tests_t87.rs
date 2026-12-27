//! 工单 #87 验收测试：备份公钥随备份存一份、归档包随到随抄、备份盘上坏了的照片重拷、单独重放归档包、没建表就恢复说清差哪一步；
//! 复核结论与账号角色必须自己选、管理员不能把自己弄没、事业部从名单里选。采集端恢复拦截见 `ei-collector/tests/ticket87.rs`。

use crate::MainConfig;
use crate::backup::pg::{self as backup_pg, PgBackup};
use crate::backup::{self, BackupRun};
use crate::main_side::PgMainSide;
use crate::restore::{self, ARCHIVE_DIR, ARCHIVE_MIRROR_DIR};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use ei_core::calendar::{factory_now, shift_of};
use std::path::PathBuf;
use std::sync::{Arc, Barrier};

const CSRF: &str = "abcdefabcdefabcdef";

fn get(fx: &PgFixture, user: &str, path: &str) -> String {
    let (status, body) = pg_visit(fx, Some(user), "GET", path, None, None);
    assert_eq!(status, StatusCode::OK, "{user} {path}");
    body
}

fn post(fx: &PgFixture, user: &str, path: &str, form: &str) -> String {
    pg_visit(fx, Some(user), "POST", path, Some(&format!("{form}&csrf_token={CSRF}")), Some(CSRF)).1
}

fn location(fx: &PgFixture) -> PathBuf {
    backup::default_backup_dir(&fx.config)
}

/// 用正式的后台侧实现做一件备份的事（重放、恢复要真的登记任务，测试版的假实现看不出来）。
fn with_backup<T>(fx: &PgFixture, act: impl FnOnce(&PgBackup<'_>) -> T) -> T {
    let pg = fx.pg_config();
    let side = PgMainSide { config: &fx.config, pg: &pg };
    act(&PgBackup { config: &fx.config, pg: &pg, side: &side })
}

fn back_up(fx: &PgFixture) -> BackupRun {
    let outcome = with_backup(fx, |b| b.create_backup(backup::TRIGGER_MANUAL, "管理员", true, &[])).unwrap();
    assert!(outcome.ok, "{}", outcome.summary);
    backup::find_run(&backup::open_ops(&fx.config).unwrap(), &outcome.backup_id).unwrap().unwrap()
}

/// 一条点检记录封成包：（文件名, 内容）。
fn package(fx: &PgFixture, code: &str, uuid: &str) -> (String, Vec<u8>) {
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let record = pg_submission(fx, &fx.device(code), uuid, day, shift, now, &[]);
    let payload = serde_json::json!({ "records": [serde_json::to_value(record).unwrap()] });
    let (_, name, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    (name, data)
}

/// 一个包经摆渡到达、后台导入一轮；返回包文件名。
fn arrive(fx: &PgFixture, code: &str, uuid: &str) -> String {
    let (name, data) = package(fx, code, uuid);
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &name, &data).unwrap();
    fx.run_worker();
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE submission_uuid='{uuid}'")), 1, "{uuid} 入账");
    assert!(fx.config.data_dir.join(ARCHIVE_DIR).join(&name).exists(), "导入后归档");
    name
}

/// 一台新机器的配置：数据目录是空的，其余照旧。
fn fresh_machine(fx: &PgFixture) -> MainConfig {
    MainConfig { data_dir: fx._dir.path().join("new-machine"), ..fx.config.clone() }
}

#[test]
fn t87_1_公钥随备份存一份_页面给编号_新机器说清怎么用但不自动信任() {
    let Some(fx) = pg_fixture() else { return };
    assert!(!get(&fx, "it_admin", "/backup").contains("备份公钥编号"), "还没备过没有编号");
    back_up(&fx);
    let file = location(&fx).join(backup_pg::BACKUP_PUBLIC_KEYS_FILE);
    let stored = std::fs::read_to_string(&file).unwrap();
    let own = backup_pg::load_verify_keys(&backup_pg::key_location(&fx.config)).unwrap();
    let id = own[0].id();
    assert!(stored.contains(&id) && !stored.contains("private"), "存的是公钥，写明编号");
    assert!(get(&fx, "it_admin", "/backup").contains(&format!("备份公钥编号：<b><code>{id}</code>")));
    back_up(&fx);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), stored, "同一把公钥不重复写");
    assert_eq!(backup_pg::untrusted_key_hint(&location(&fx), &own), None, "本机自己的不用提示");

    // 原主机没了：新机器只有备份目录。不自动信任，但说得出该核对哪个编号、怎么指定
    let new = fresh_machine(&fx);
    let trusted = backup_pg::load_verify_keys(&backup_pg::key_location(&new)).unwrap_or_default();
    assert!(trusted.is_empty(), "不会因为备份目录里有公钥就认");
    let hint = backup_pg::untrusted_key_hint(&location(&fx), &trusted).unwrap();
    assert!(hint.contains(&id) && hint.contains("核对") && hint.contains("MAIN_BACKUP_PUBLIC_KEY_FILE"), "{hint}");
    // 核对过、拷到本机指定之后就能验
    let copy = fx._dir.path().join("trusted.txt");
    std::fs::copy(&file, &copy).unwrap();
    let configured = backup_pg::KeyLocation { path: new.data_dir.join("none.key"), public_file: Some(copy) };
    assert_eq!(backup_pg::load_verify_keys(&configured).unwrap(), own);
}

#[test]
fn t87_2_重放入口_只补库里没有的_不停服务_留痕() {
    let Some(fx) = pg_fixture() else { return };
    let since = (factory_now() - chrono::Duration::hours(1)).format("%Y-%m-%dT%H:%M").to_string();
    arrive(&fx, "101-01", "t87-kept");
    // 数据库按时间点恢复到更早之后的样子：后一条在库里没有任何痕迹，包还在归档里
    let (name, data) = package(&fx, "101-02", "t87-lost");
    std::fs::write(fx.config.data_dir.join(ARCHIVE_DIR).join(name), data).unwrap();
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions WHERE submission_uuid LIKE 't87-%'"), 1);

    // 时刻没填、没勾选、填了将来的时刻：不受理，当场说清
    assert!(post(&fx, "it_admin", "/backup/replay", "since=&understood=1").contains("请填从哪一刻起重放"));
    assert!(post(&fx, "it_admin", "/backup/replay", &format!("since={since}")).contains("请勾选"));
    assert!(post(&fx, "it_admin", "/backup/replay", "since=2999-01-01T00:00&understood=1").contains("不能晚于现在"));
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "POST", "/backup/replay", Some(&format!("since={since}&understood=1&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::FORBIDDEN);

    let page = post(&fx, "it_admin", "/backup/replay", &format!("since={since}&understood=1"));
    assert!(page.contains("已提交「重放归档包」"));
    assert!(with_backup(&fx, |b| b.run_pending_request()).unwrap());
    let done = get(&fx, "it_admin", "/backup");
    assert!(done.contains("归档的包 2 个已排队重放") && restore::maintenance_message(&fx.config).is_none(), "只排队、不进维护态");
    fx.run_worker();
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions WHERE submission_uuid LIKE 't87-%'"), 2, "丢的那条补回来，在的不重复");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='重放归档包'"), 1);
}

#[test]
fn t87_3_目标库没建表_说清先执行哪条命令() {
    let Some(fx) = pg_fixture() else { return };
    let run = back_up(&fx);
    fx.test_db.migrator_client().batch_execute("ALTER TABLE ferry_records RENAME TO ferry_records_hidden").unwrap();
    let outcome = with_backup(&fx, |b| restore::pg::restore_backup(b, &run.id, "命令行", None)).unwrap();
    assert!(!outcome.ok && outcome.summary.contains("main pg migrate") && outcome.summary.contains("主库没有改动"), "{}", outcome.summary);
    assert!(restore::maintenance_message(&fx.config).is_none());
}

#[test]
fn t87_4_备份盘上照片坏了_完整校验当场修好_源文件没了才报坏() {
    let Some(fx) = pg_fixture() else { return };
    let photo = fx.config.data_dir.join("photos/originals/a.jpg");
    std::fs::create_dir_all(photo.parent().unwrap()).unwrap();
    std::fs::write(&photo, b"original photo bytes").unwrap();
    let run = back_up(&fx);
    let object = backup::object_path(&location(&fx), &backup::file_sha256(&photo).unwrap());
    let corrupt = || std::fs::write(&object, b"xriginal photo bytes").unwrap(); // 大小没变、内容变了

    corrupt();
    let problems = with_backup(&fx, |b| b.verify_backup(&run.id, true)).unwrap();
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(std::fs::read(&object).unwrap(), b"original photo bytes", "从主系统重新复制");
    let detail = backup::find_run(&backup::open_ops(&fx.config).unwrap(), &run.id).unwrap().unwrap().verify_detail.unwrap();
    assert!(detail.contains("1 个已从主系统重新复制"), "{detail}");

    corrupt();
    std::fs::remove_file(&photo).unwrap();
    let problems = with_backup(&fx, |b| b.verify_backup(&run.id, true)).unwrap();
    assert!(problems.iter().any(|p| p.contains("内容校验和不符 1 个")), "{problems:?}");
}

#[test]
fn t87_5_归档包随到随抄_新机器恢复时从备份目录补回最后一次备份之后的记录() {
    let Some(fx) = pg_fixture() else { return };
    let early = arrive(&fx, "101-01", "t87-before");
    assert_eq!(restore::mirror_archives(&fx.config, &location(&fx), 14).unwrap(), 0, "一份备份都没有（多半是备份盘没挂上）时不往里写");
    assert!(!location(&fx).join(ARCHIVE_MIRROR_DIR).exists());
    let run = back_up(&fx);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let late = arrive(&fx, "101-02", "t87-after");
    fx.run_backup_worker();
    let mirror = location(&fx).join(ARCHIVE_MIRROR_DIR);
    let archived = |dir: &std::path::Path, name: &str| std::fs::metadata(dir.join(name)).unwrap().modified().unwrap();
    for name in [&early, &late] {
        assert_eq!(archived(&mirror, name), archived(&fx.config.data_dir.join(ARCHIVE_DIR), name), "归档时刻原样带过去");
    }
    assert_eq!(restore::mirror_archives(&fx.config, &location(&fx), 14).unwrap(), 0, "没有新包就什么都不做");

    // 主机坏了：本机归档全没了，只剩备份目录
    std::fs::remove_dir_all(fx.config.data_dir.join(ARCHIVE_DIR)).unwrap();
    let outcome = with_backup(&fx, |b| restore::pg::restore_backup(b, &run.id, "管理员", None)).unwrap();
    assert!(outcome.ok && outcome.missing.is_empty(), "{}", outcome.summary);
    assert!(outcome.summary.contains("从备份目录取回 2 个"), "{}", outcome.summary);
    assert_eq!((outcome.replay.candidates, outcome.replay.imported), (1, 1), "只重放备份点之后的那包");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions WHERE submission_uuid IN ('t87-before','t87-after')"), 2, "最后一次备份之后的也补回来了");
}

#[test]
fn t87_5_抄到备份目录的归档包按同样天数清理() {
    let Some(fx) = pg_fixture() else { return };
    back_up(&fx);
    let old = arrive(&fx, "101-01", "t87-expired");
    restore::mirror_archives(&fx.config, &location(&fx), 14).unwrap();
    let mirrored = location(&fx).join(ARCHIVE_MIRROR_DIR).join(&old);
    let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(15 * 86400);
    for path in [&mirrored, &fx.config.data_dir.join(ARCHIVE_DIR).join(&old)] {
        std::fs::File::options().write(true).open(path).unwrap().set_modified(long_ago).unwrap();
    }
    let fresh = arrive(&fx, "101-02", "t87-fresh1");
    fx.run_backup_worker();
    assert!(!mirrored.exists(), "过期的清掉");
    assert!(location(&fx).join(ARCHIVE_MIRROR_DIR).join(&fresh).exists());
}

#[test]
fn t87_6_复核结论必须自己选() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    arrive(&fx, "101-01", "t87-flagged");
    fx.exec(&format!(
        "INSERT INTO flags(submission_id, device_id, kind, risk, detail, created_at) SELECT MAX(id), {}, '疑似旧照片', 'low', '测试', '2026-12-01T09:00:00+08:00' FROM submissions",
        device.id
    ));
    let flag = fx.count("SELECT MAX(id) FROM flags");
    let page = get(&fx, "dept_lead", "/flags");
    let picks: Vec<&str> = page.match_indices("<select name=\"conclusion\"").map(|(at, _)| &page[at..at + 80]).collect();
    assert!(!picks.is_empty() && page.contains(&format!("/flags/{flag}/review")) && page.contains("/flags/batch-review"), "单条、批量都在");
    assert!(picks.iter().all(|pick| pick.contains("required") && pick.contains("<option value=\"\">选择结论")), "{picks:?}");
    assert!(post(&fx, "dept_lead", &format!("/flags/{flag}/review"), "conclusion=&note=").contains("请选择复核结论"));
    assert!(post(&fx, "dept_lead", "/flags/batch-review", &format!("flag_ids={flag}&conclusion=&note=")).contains("请选择复核结论"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM flags WHERE reviewed_at IS NOT NULL"), 0, "没选不落库");
}

#[test]
fn t87_7_9_账号角色必须选_事业部从名单选_填错当场说且不用重填() {
    let Some(fx) = pg_fixture() else { return };
    let page = get(&fx, "it_admin", "/identities");
    assert!(page.contains("<select name=\"role\" required><option value=\"\">请选择</option>") && !page.contains("<option selected>管理员"), "角色没有默认值");
    assert!(page.contains("name=\"divisions\" value=\"精密加工事业部\""), "事业部按名单勾选");

    let page = post(&fx, "it_admin", "/identities/save", "username=zhang&role=&active=1&display_name=张工");
    assert!(page.contains("请选择角色") && page.contains("value=\"zhang\"") && page.contains("value=\"张工\""), "没保存时填的内容还在");
    let page = post(&fx, "it_admin", "/identities/save", "username=zhang&role=事业部设备员&active=1&divisions=精密加工事业步");
    assert!(page.contains("名单里没有事业部「精密加工事业步」"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM identity_mappings WHERE username='zhang'"), 0);

    // 勾选两个 + 新开一个
    let page = post(&fx, "it_admin", "/identities/save", "username=zhang&role=事业部设备员&active=1&divisions=精密加工事业部&divisions=重型装配事业部&new_division=新成立事业部");
    assert!(page.contains("已保存 zhang"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM identity_mapping_divisions WHERE username='zhang'"), 3);
    // 点「修改」把现状带进表单：角色、事业部都已选好，改别的不会把它们弄丢
    let edit = get(&fx, "it_admin", "/identities?edit=zhang");
    assert!(edit.contains("修改 zhang 的映射") && edit.contains("<option selected>事业部设备员"));
    for name in ["精密加工事业部", "重型装配事业部", "新成立事业部"] {
        assert!(edit.contains(&format!("value=\"{name}\" checked")), "{name}");
    }
}

#[test]
fn t87_8_管理员不能把自己弄没_同时互相停用也留得下一个() {
    let Some(fx) = pg_fixture() else { return };
    let admins = "SELECT COUNT(*) FROM identity_mappings WHERE role='管理员' AND active=1";
    assert_eq!(fx.count(admins), 1);
    for form in ["username=it_admin&role=设备部门&active=1", "username=it_admin&role=管理员"] {
        assert!(post(&fx, "it_admin", "/identities/save", form).contains("不能把自己正在使用的账号降级或停用"), "{form}");
    }
    assert!(post(&fx, "it_admin", "/identities/save", "username=it_admin&role=管理员&active=1&display_name=信息管理员").contains("已保存 it_admin"), "改自己的显示名可以");
    // 命令行也留得下最后一个
    let write = |body: &mut dyn FnMut(&mut postgres::Transaction<'_>) -> anyhow::Result<()>| crate::pg::write_tx(&mut fx.client(), "改映射", |tx| body(tx));
    let refused = write(&mut |tx| crate::identity::pg::disable_mapping(tx, "it_admin", "命令行")).unwrap_err().to_string();
    assert!(refused.contains("最后一个启用的管理员"), "{refused}");
    assert!(write(&mut |tx| crate::identity::pg::save_mapping(tx, "it_admin", "设备部门", &[], true, "", "", "命令行")).is_err());

    // 两个管理员同一瞬间互相停用：只成一个
    for round in 0..10 {
        write(&mut |tx| crate::identity::pg::save_mapping(tx, "it_admin", "管理员", &[], true, "", "", "命令行")).unwrap();
        write(&mut |tx| crate::identity::pg::save_mapping(tx, "second", "管理员", &[], true, "", "", "命令行")).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let outcomes: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = ["it_admin", "second"]
                .map(|target| {
                    let (mut client, barrier) = (fx.client(), barrier.clone());
                    scope.spawn(move || {
                        barrier.wait();
                        crate::pg::write_tx(&mut client, "停用", |tx| crate::identity::pg::disable_mapping(tx, target, "对方")).is_ok()
                    })
                })
                .into_iter()
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(outcomes.iter().filter(|ok| **ok).count(), 1, "第 {round} 轮");
        assert_eq!(fx.count(admins), 1, "第 {round} 轮还剩一个管理员");
    }
}
