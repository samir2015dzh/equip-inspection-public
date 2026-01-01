//! 采集端配置包下发 PostgreSQL 版的用例：SQLite 版造一套覆盖七类内容的数据，抄进 PostgreSQL 后两边生成的配置 JSON 逐字相同；
//! 多个执行者同时发布同一版只发一次（只写一份文件、只记一条）；内容变了再发、force 照发。
//! 工单 #77④：发布记录已提交、暂存文件还没归位进程就退出，下一轮认得出来并补发；被摆渡取走的不误判；几个执行者同时发现只补发一次。

use super::*;
use crate::pg::sqlite_copy::copy_rows;
use crate::pg::testing::TestDb;
use crate::tests::{Fixture, fixture, submission};
use crate::{collector_settings, config_publish, devices};
use chrono::Duration;
use ei_core::calendar::{factory_now, shift_times};
use ei_core::contract::Record;
use ei_core::ferry_package::{Kind, PACKAGE_SUFFIX, open_package};
use std::sync::{Arc, Barrier};

/// 配置包用到的表（按外键先后）。
const TABLES: [&str; 12] = [
    "templates",
    "template_items",
    "template_versions",
    "devices",
    "device_shift_plans",
    "device_status_periods",
    "qr_token_history",
    "submissions",
    "submission_items",
    "abnormal_events",
    "fault_tag_lists",
    "collector_switches",
];

/// 在 SQLite 版里造齐七类内容：上一班 / 本班的收件（含同班改单第 2 版）、同一时刻开的两项异常、作废重发的令牌、
/// 停用设备（不下发、令牌进作废清单）、封存区间、改过的应检班次、事业部快捷标签、补充上报开关。
fn scenario(fx: &Fixture) -> FactoryTime {
    let list: Vec<_> = devices::all_devices(&fx.connection).expect("设备").into_iter().filter(|d| d.template_id.is_some()).take(4).collect();
    assert_eq!(list.len(), 4, "样例设备至少 4 台绑了模板");
    let list: Vec<_> = list.iter().map(|d| fx.backdate(d, 5)).collect();
    let now = factory_now();
    let [(previous_day, previous_shift), (current_day, current_shift)] = config_publish::recent_shift_slots(&now);
    let items: Vec<String> = crate::templates_store::current_items(&fx.connection, list[0].template_id.expect("模板"))
        .expect("项")
        .expect("有")
        .into_iter()
        .map(|i| i.name)
        .collect();
    // 设备 0：上一班两项同时异常（同一开始时刻的两条事件），本班仍异常（事件保持进行中）
    let previous_received = shift_times(previous_day, previous_shift).starts_at + Duration::minutes(20);
    fx.import(&submission(fx, &list[0], "uuid-cfg-0001", previous_day, previous_shift, previous_received, &[&items[0], &items[1]]));
    let current_received = (shift_times(current_day, current_shift).starts_at + Duration::minutes(1)).min(now);
    fx.import(&submission(fx, &list[0], "uuid-cfg-0002", current_day, current_shift, current_received, &[&items[0], &items[1]]));
    // 设备 1：上一班先交一版、同班改单交第 2 版（一项异常）
    fx.import(&submission(fx, &list[1], "uuid-cfg-0003", previous_day, previous_shift, previous_received, &[]));
    let mut second = submission(fx, &list[1], "uuid-cfg-0004", previous_day, previous_shift, previous_received + Duration::minutes(30), &[&items[2]]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "改单".into();
    }
    fx.import(&second);
    // 设备 1 作废重发令牌；设备 2 停用（报废）；设备 3 封存一段、只检早班
    devices::reissue_token(&fx.connection, list[1].id, "标签污损", "测试设备员").expect("作废重发");
    devices::retire_device(&fx.connection, list[2].id, now.date_naive(), "报废", true, "测试设备员").expect("停用");
    devices::set_status(&fx.connection, list[3].id, "封存", now.date_naive() - Duration::days(1), Some(now.date_naive() + Duration::days(3)), "检修", "测试")
        .expect("封存");
    devices::set_shift_plan(&fx.connection, list[3].id, "early", now.date_naive() - Duration::days(1), "测试", "只检早班").expect("改班次");
    collector_settings::save_division_tags(&fx.connection, &list[0].division, "漏油\n异响\n温度高", "测试设备员").expect("存标签").expect("标签合规");
    collector_settings::set_abnormal_report(&fx.connection, true, "试点开启", "测试管理员").expect("开关").expect("原因已填");
    now
}

fn copy_all(fx: &Fixture, db: &TestDb) {
    let mut migrator = db.migrator_client();
    for table in TABLES {
        copy_rows(&fx.connection, &mut migrator, table, "");
    }
    // 搬数验证通过后把旧版全厂一个开关拆成各事业部各一个（#35，同 migrate_to_pg::run）
    let split = collector_settings::pg::split_legacy_switches(&mut migrator, "2026-12-14T08:00:00+08:00", "测试").expect("拆分");
    assert!(split >= 1, "每个已有事业部各一行");
}

fn outbox_files(directory: &std::path::Path) -> (Vec<String>, Vec<String>) {
    let names: Vec<String> = std::fs::read_dir(directory)
        .map(|entries| entries.filter_map(|e| e.ok()).filter_map(|e| e.file_name().into_string().ok()).collect())
        .unwrap_or_default();
    let packages = names.iter().filter(|n| n.ends_with(PACKAGE_SUFFIX)).cloned().collect();
    let partial = names.iter().filter(|n| n.ends_with(PARTIAL_SUFFIX)).cloned().collect();
    (packages, partial)
}

#[test]
fn 同一份数据抄进pg_两边生成的配置包一字不差() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let expected = config_publish::build_config(&fx.connection, &now).expect("SQLite 版");
    let mut client = db.app_client();
    let actual = build_config(&mut client, &now).expect("PostgreSQL 版");
    // ⑦ 补充上报开关：SQLite 旧版是全厂一个「开」，PostgreSQL 版拆成各事业部各一个、都继承「开」；其余各类内容逐字相同
    assert!(expected.abnormal_report_enabled == ConfigAbnormalReport::Whole(true));
    let ConfigAbnormalReport::ByDivision(switches) = &actual.abnormal_report_enabled else { panic!("PostgreSQL 版按事业部下发") };
    assert!(!switches.is_empty() && switches.iter().all(|s| s.enabled));
    assert!(actual.devices.iter().all(|d| actual.abnormal_report_enabled.enabled_for(&d.division)), "每台设备的事业部都继承了开");
    let mut same = actual.clone();
    same.abnormal_report_enabled = expected.abnormal_report_enabled.clone();
    // 每班工作时间（#68）只有 PostgreSQL 版发，参照实现不收补填的工时；其余一字不差
    assert!(same.shift_work_hours.is_some() && expected.shift_work_hours.is_none());
    let same = ei_core::contract::ConfigPayload { shift_work_hours: None, ..same };
    assert_eq!(serde_json::to_value(&same).expect("JSON"), serde_json::to_value(&expected).expect("JSON"));
    assert_eq!(content_hash(&same).expect("摘要"), content_hash(&expected).expect("摘要"));
    // 场景确实覆盖到了各类内容（防止两边都空着也算一致）
    assert!(!actual.templates.is_empty() && !actual.templates[0].items.is_empty());
    assert!(actual.devices.iter().any(|d| d.open_abnormal_items.len() >= 2), "同一时刻开的两项异常");
    assert!(actual.devices.iter().flat_map(|d| &d.recent_shifts).any(|s| s.received_text.contains("第 2 版")), "同班改单第 2 版");
    assert!(actual.devices.iter().any(|d| d.status == "封存" && !d.status_until.is_empty()));
    assert!(actual.devices.iter().any(|d| d.shift_plan_names != actual.devices[0].shift_plan_names), "改过的应检班次");
    assert!(actual.revoked_tokens.iter().any(|t| t.kind == "reissued") && actual.revoked_tokens.iter().any(|t| t.kind == "retired"));
    assert!(!actual.fault_tags.is_empty() && actual.abnormal_report_enabled.any_enabled());
    let all = devices::pg::all_devices(&mut client).expect("设备");
    assert_eq!(actual.devices.len(), all.iter().filter(|d| d.retired_at.is_none()).count(), "停用设备不下发");
}

#[test]
fn 多个执行者同时发布同一版_只发一次_只写一份文件_只记一条() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    const THREADS: usize = 6;
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    let published = handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count();
    assert_eq!(published, 1, "同一版只有一个执行者真的发布");
    let mut client = db.app_client();
    let records: i64 = client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get(0);
    assert_eq!(records, 1, "只记一条发布记录");
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!(packages.len(), 1, "只写一份配置包：{packages:?}");
    assert!(partial.is_empty(), "没轮到发布的暂存文件都删了：{partial:?}");
    // 记下的文件名就是发件箱里那一份；解开后就是这一版内容
    let filename: String = client.query_one("SELECT filename FROM config_publications", &[]).expect("文件名").get(0);
    assert_eq!(packages[0], filename);
    let data = std::fs::read(config.config_outbox.join(&filename)).expect("读包");
    let (_, value) = open_package(&filename, &data, &config.passphrase, &[Kind::Config]).expect("解包");
    let payload: ConfigPayload = serde_json::from_value(value).expect("配置包结构");
    assert_eq!(content_hash(&payload).expect("摘要"), last_published_hash(&mut client).expect("摘要").expect("有记录"));

    // 内容没变：不再发；force：照发
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再发"));
    assert!(publish_if_changed(&config, &mut client, &now, true).expect("强制发"));
    // 内容变了（关掉补充上报开关）：两个执行者同时发，仍只发一次
    client.execute("UPDATE collector_division_switches SET enabled=0", &[]).expect("改开关");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    assert_eq!(handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count(), 1);
    let records: i64 = client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get(0);
    assert_eq!(records, 3);
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (3, 0));
}

#[test]
fn 发布判断_升级前发过的旧版_升级后按事业部的开关是新内容照发一次_之后同一版不再发() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    // SQLite 版先按同一刻发一次，发布记录一并抄过去
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    assert!(config_publish::publish_if_changed(&config, &fx.connection, &now, false).expect("SQLite 版发布"));
    copy_all(&fx, &db);
    copy_rows(&fx.connection, &mut db.migrator_client(), "config_publications", "");
    let mut client = db.app_client();
    // #35：⑦ 由全厂一个布尔变成按事业部的清单，摘要变了，升级后第一次照发（采集端收到后各事业部效果不变）；之后同一版不再发
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("PostgreSQL 版"));
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("PostgreSQL 版再判"));
    assert_eq!(outbox_files(&config.config_outbox).0.len(), 2);
}

#[test]
fn 登记发布串行_后到的等先到的提交后看到同一摘要_写入零行() {
    let Some(db) = TestDb::create() else { return };
    let mut first = db.app_client();
    let mut holder = first.transaction().expect("事务");
    assert!(claim_publication(&mut holder, "摘要-1", "a.pkg", false).expect("先到").is_some());
    // 先到的事务还没提交：后到的在发布锁上等着
    let mut second = db.app_client();
    let waiter = std::thread::spawn(move || write_tx(&mut second, "发布采集端配置包", |tx| claim_publication(tx, "摘要-1", "b.pkg", false)).expect("后到"));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!waiter.is_finished(), "后到的应在锁上等");
    holder.commit().expect("提交");
    assert_eq!(waiter.join().expect("线程"), None, "同一摘要只记一条");
    let mut client = db.app_client();
    // 摘要不同照记；force 即使相同也记
    assert!(write_tx(&mut client, "发布", |tx| claim_publication(tx, "摘要-2", "c.pkg", false)).expect("新摘要").is_some());
    assert!(write_tx(&mut client, "发布", |tx| claim_publication(tx, "摘要-2", "d.pkg", true)).expect("强制").is_some());
    let files: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(files, ["a.pkg", "c.pkg", "d.pkg"]);
}

/// 工单 #77④ 的现场：照 [`publish_if_changed`] 的前半段走到「发布记录已提交」为止——封包写在暂存名、发布记录已登记
/// （登记时刻 = 此刻往前 registered_seconds_ago 秒），暂存文件还没改名归位，进程就没了。返回（发件箱所在配置, 文件名）。
fn interrupted_before_placing(fx: &Fixture, db: &TestDb, now: &FactoryTime, outbox: &std::path::Path, registered_seconds_ago: i64) -> (MainConfig, String) {
    let config = MainConfig { config_outbox: outbox.join("config-outbox"), ..fx.config.clone() };
    let mut client = db.app_client();
    let payload = build_config(&mut client, now).expect("拼装");
    let (filename, data) = seal(&config, &payload).expect("封包");
    stage(&config.config_outbox, &filename, &data).expect("写暂存");
    let registered_at = moment_text(&(factory_now() - Duration::seconds(registered_seconds_ago)));
    client
        .execute(
            "INSERT INTO config_publications(content_hash, filename, published_at) VALUES ($1,$2,$3)",
            &[&content_hash(&payload).expect("摘要"), &filename, &registered_at],
        )
        .expect("登记");
    (config, filename)
}

#[test]
fn t77_4_发布记录已提交_文件还没归位进程就退出_下一轮撤回登记并重发() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let (config, stranded) = interrupted_before_placing(&fx, &db, &now, outbox.path(), 600);
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), vec![format!("{stranded}{PARTIAL_SUFFIX}")]), "现场：只有暂存文件，摆渡看不到");

    // 重启后的下一轮：内容摘要与已登记的相同，但那一版其实没放进发件箱——必须发出来
    let mut client = db.app_client();
    let published = publish_if_changed(&config, &mut client, &now, false).expect("比对重发");
    let (packages, partial) = outbox_files(&config.config_outbox);
    println!("下一轮：返回 {published}，发件箱正式文件 {packages:?}，暂存文件 {partial:?}");
    assert!(published, "这一版配置没发出去，下一轮要发");
    assert_eq!(packages.len(), 1, "发件箱里要有一份正式的配置包：{packages:?}");
    assert!(partial.is_empty(), "没发出去的旧暂存文件清掉：{partial:?}");
    // 没发出去的那条登记撤回，换成真正发出的这一份；解开就是现行内容
    let records: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(records, packages, "发布记录只留真正放进发件箱的那一条");
    assert_ne!(packages[0], stranded);
    let data = std::fs::read(config.config_outbox.join(&packages[0])).expect("读包");
    let (_, value) = open_package(&packages[0], &data, &config.passphrase, &[Kind::Config]).expect("解包");
    let payload: ConfigPayload = serde_json::from_value(value).expect("配置包结构");
    assert_eq!(content_hash(&payload).expect("摘要"), last_published_hash(&mut client).expect("摘要").expect("有记录"));
    // 之后同一版不再发
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再判"));
    assert_eq!(outbox_files(&config.config_outbox).0.len(), 1);
}

#[test]
fn t77_4_配置包被摆渡取走是正常情况_不当成没发出_不重发() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let config = MainConfig { config_outbox: outbox.path().join("config-outbox"), ..fx.config.clone() };
    let mut client = db.app_client();
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("发布"));
    // 摆渡把配置包搬走并删掉源文件：发件箱空了
    for name in outbox_files(&config.config_outbox).0 {
        std::fs::remove_file(config.config_outbox.join(name)).expect("取走");
    }
    // 把登记时刻拨到很久以前，排除「刚登记不久」的宽限起作用
    client.execute("UPDATE config_publications SET published_at=$1", &[&moment_text(&(factory_now() - Duration::hours(3)))]).expect("拨时刻");
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("再判"), "文件被取走不是没发出");
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), Vec::new()));
    assert_eq!(client.query_one("SELECT COUNT(*) FROM config_publications", &[]).expect("计数").get::<_, i64>(0), 1);
}

#[test]
fn t77_4_刚登记不久的发布可能正在归位_本轮不碰_过了宽限才撤回重发() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    // 另一个执行者 5 秒前刚登记、正要把暂存文件改名归位
    let (config, in_flight) = interrupted_before_placing(&fx, &db, &now, outbox.path(), 5);
    let mut client = db.app_client();
    assert!(!publish_if_changed(&config, &mut client, &now, false).expect("比对"), "宽限内不重发");
    assert_eq!(outbox_files(&config.config_outbox), (Vec::new(), vec![format!("{in_flight}{PARTIAL_SUFFIX}")]), "别人的暂存文件原样留着");
    assert_eq!(client.query_one("SELECT filename FROM config_publications", &[]).expect("记录").get::<_, String>(0), in_flight, "登记原样留着");
    // 过了宽限还卡在暂存名：登记它的进程已经不在了，撤回重发
    let overdue = moment_text(&(factory_now() - Duration::seconds(UNPLACED_GRACE_SECONDS + 5)));
    client.execute("UPDATE config_publications SET published_at=$1", &[&overdue]).expect("拨时刻");
    assert!(publish_if_changed(&config, &mut client, &now, false).expect("比对重发"));
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (1, 0));
}

#[test]
fn t77_4_几个执行者同时发现上一版没放进发件箱_只重发一次() {
    let Some(db) = TestDb::create() else { return };
    let fx = fixture();
    let now = scenario(&fx);
    copy_all(&fx, &db);
    let outbox = tempfile::tempdir().expect("临时发件箱");
    let (config, _) = interrupted_before_placing(&fx, &db, &now, outbox.path(), 600);
    const THREADS: usize = 4;
    let barrier = Arc::new(Barrier::new(THREADS));
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let (barrier, config) = (barrier.clone(), config.clone());
            let mut client = db.app_client();
            std::thread::spawn(move || {
                barrier.wait();
                publish_if_changed(&config, &mut client, &now, false).expect("发布")
            })
        })
        .collect();
    assert_eq!(handles.into_iter().map(|h| h.join().expect("线程")).filter(|p| *p).count(), 1, "只有一个执行者重发");
    let (packages, partial) = outbox_files(&config.config_outbox);
    assert_eq!((packages.len(), partial.len()), (1, 0), "只多出一份正式配置包，暂存文件都清了：{packages:?} {partial:?}");
    let mut client = db.app_client();
    let records: Vec<String> = client.query("SELECT filename FROM config_publications ORDER BY id", &[]).expect("记录").iter().map(|r| r.get(0)).collect();
    assert_eq!(records, packages, "发布记录只留真正发出的那一条");
}
