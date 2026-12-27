//! 工单 #74①：备份与恢复在现行版上的整套流程（业务规格 #15；#44 现行版备份、#25 备份点真实性）。
//!
//! 现行版原先的流程用例用的是不做事的后台侧替身；这里用正式的后台侧（真的重放摆渡归档、真的对账），直接断言：
//! 备份生成即校验、照片按内容增量同步、完整校验能查出损坏、过期清理保留最新；恢复回到备份点、恢复前自动备份、
//! 重放归档包补回并对账、已在库的记录再到达只记重复、换到一套全新的环境也能恢复。

use crate::backup::pg::{PG_DIR, PgBackup, SIGNATURE_FILE, key_location};
use crate::backup::{self, MANIFEST_FILE, TRIGGER_MANUAL};
use crate::ferry_import::Outcome;
use crate::main_side::PgMainSide;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use crate::{devices, restore};
use ei_core::calendar::{Shift, factory_now, shift_of};
use ei_core::contract::{PhotoBlob, Record};
use std::path::{Path, PathBuf};

/// 一天的秒数（改备份点开始时刻用）。
const SECONDS_PER_DAY: i64 = 86_400;

/// 把若干记录打成一个摆渡包放进收件箱，跑一轮主系统后台（导入 + 照片处理）——与真实摆渡同一入口。
fn ferry_in(fx: &PgFixture, records: &[Record]) {
    let records: Vec<serde_json::Value> = records.iter().map(|r| serde_json::to_value(r).expect("序列化")).collect();
    let payload = serde_json::json!({ "records": records });
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    fx.run_worker();
}

/// 一个目录下全部文件的字节数合计。
fn directory_bytes(directory: &Path) -> u64 {
    backup::walk_files(directory).iter().map(|(_, path)| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)).sum()
}

fn file_bytes(path: PathBuf) -> u64 {
    std::fs::metadata(path).expect("文件").len()
}

/// #15：备份生成即校验；数据库逐表导出、照片指纹表同在一个备份点里；照片按内容增量同步（第二次备份一张不重复复制）；
/// 普通校验只看大小、完整校验逐个重算校验和才能查出照片被改坏；过期清理删掉超过保留期的备份点，但最新一份永不删。
#[test]
fn 备份_生成即校验_增量不重复复制_完整校验查出损坏_过期清理保留最新() {
    const RETENTION_OVERDUE_DAYS: i64 = 40; // 默认保留 30 天，40 天前的算过期
    const PLATE_PHOTO_SEED: u32 = 5;
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    let mut with_plate = pg_submission(&fx, &device, "uuid-t74-backup-00001", on, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut with_plate {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(PLATE_PHOTO_SEED, None)));
    }
    ferry_in(&fx, &[with_plate]);
    let pg_config = fx.pg_config();
    let side = PgMainSide { config: &fx.config, pg: &pg_config };
    let backup = PgBackup { config: &fx.config, pg: &pg_config, side: &side };
    let first = backup.create_backup(TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(first.ok, "{}", first.summary);
    let location = backup::default_backup_dir(&fx.config);
    let directory = backup::snapshot_dir(&location, &first.backup_id);
    let table_dump = |table: &str| directory.join(PG_DIR).join(format!("{table}.copy.gz"));
    assert!(table_dump("public.submissions").is_file() && table_dump("fingerprints.photo_fingerprints").is_file(), "主库各表与照片指纹表同在一个备份点里");
    assert!(directory.join(SIGNATURE_FILE).is_file(), "备份说明带签名");
    let entries = backup::read_tree_entries(&directory).expect("文件清单");
    let photo_entries: Vec<_> = entries.iter().filter(|e| e.tree.starts_with("photos")).collect();
    assert_eq!(photo_entries.len(), 2, "原图 + 压缩副本：{entries:?}");
    // 第二次备份照片不再复制（按内容去重的增量同步）
    let second = backup.create_backup(TRIGGER_MANUAL, "测试", true, &[]).expect("再备份");
    assert!(second.ok, "{}", second.summary);
    let ops = backup::open_ops(&fx.config).expect("备份操作库");
    let new_bytes: i64 = ops.query_row("SELECT new_bytes FROM backup_runs WHERE id=?", [&second.backup_id], |r| r.get(0)).expect("增量");
    let second_directory = backup::snapshot_dir(&location, &second.backup_id);
    // 快照本身 = 备份点目录里除备份说明及其签名（说明文件不计入数据量）以外的全部文件
    let snapshot_bytes = directory_bytes(&second_directory) - file_bytes(second_directory.join(MANIFEST_FILE)) - file_bytes(second_directory.join(SIGNATURE_FILE));
    assert_eq!(new_bytes as u64, snapshot_bytes, "本次新写入只有快照本身，照片一张没复制");
    assert!(backup.verify_backup(&first.backup_id, true).expect("校验").is_empty(), "刚生成的备份完整校验通过");
    // 改坏一个照片对象（长度不变）：普通校验只看大小发现不了，完整校验逐个重算 SHA-256 能查出
    let object = backup::object_path(&location, &photo_entries[0].sha256);
    let mut bytes = std::fs::read(&object).expect("读对象");
    bytes[10] ^= 0xFF;
    // 内容区对象复制自只读的原图归档，也是只读的（防误改）；模拟存储损坏要先去掉只读。完整校验重新复制回来的又是只读，每次写坏前都要去
    let damage = || {
        let mut permissions = std::fs::metadata(&object).expect("对象").permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&object, permissions).expect("去掉只读");
        std::fs::write(&object, &bytes).expect("写坏");
    };
    damage();
    assert!(backup.verify_backup(&first.backup_id, false).expect("校验").is_empty(), "普通校验只看大小");
    assert!(backup.verify_backup(&first.backup_id, true).expect("校验").is_empty(), "主系统这边原文件还在：完整校验当场重新复制修好（#87 ④）");
    // 原文件也没了（到期轮换删掉）才修不了，如实报
    let source = photo_entries[0].path.split('/').fold(backup::file_trees(&fx.config).into_iter().find(|t| t.0 == photo_entries[0].tree).expect("照片目录").1, |path, part| path.join(part));
    std::fs::remove_file(&source).expect("删原文件");
    damage();
    assert!(!backup.verify_backup(&first.backup_id, true).expect("校验").is_empty(), "完整校验查出损坏");
    // 过期清理：把第一份的开始时刻改到 40 天前 → 删第一份；最新一份永不删
    ops.execute("UPDATE backup_runs SET started_epoch=started_epoch-? WHERE id=?", rusqlite::params![RETENTION_OVERDUE_DAYS * SECONDS_PER_DAY, &first.backup_id]).expect("改时刻");
    let settings = backup::load_settings(&ops, &fx.config).expect("设置");
    let removed = backup::prune_expired(&fx.config, &settings, &[]).expect("清理");
    assert_eq!(removed, vec![first.backup_id.clone()]);
    assert!(!directory.exists() && second_directory.exists());
    assert!(!backup::alert_status(&ops).expect("告警").alert, "没有连续失败不告警");
}

/// #15：恢复让数据回到备份点——恢复前自动把当前状态再备份一份；备份点之后经摆渡入账的记录靠重放归档包补回、逐条对账；
/// 在主系统上直接做的改动回到备份点状态；恢复留痕（主库审计 + 独立的备份操作库）；已在库的记录再到达只记重复、不重复入账；
/// 换一套全新的环境（新库、新数据目录），只带备份目录和原机的签名密钥，同一流程能恢复到同一备份点。
#[test]
fn 恢复_回到备份点_恢复前自动备份_重放归档包按条去重对账_干净环境可恢复() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let today = now.date_naive();
    ferry_in(&fx, &[pg_submission(&fx, &device, "uuid-t74-before-backup-1", today, Shift::Night, now, &[])]);
    let pg_config = fx.pg_config();
    let side = PgMainSide { config: &fx.config, pg: &pg_config };
    let backup = PgBackup { config: &fx.config, pg: &pg_config, side: &side };
    let point = backup.create_backup(TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(point.ok, "{}", point.summary);
    std::thread::sleep(std::time::Duration::from_millis(1100)); // 归档时刻确实晚于备份点开始时刻
    // 备份点之后：两条经摆渡入账（一包），一台设备在主系统上直接新建（不在摆渡包里）
    let after_backup = [
        pg_submission(&fx, &device, "uuid-t74-after-backup-01", today, Shift::Early, now, &[]),
        pg_submission(&fx, &fx.device("101-02"), "uuid-t74-after-backup-02", today, Shift::Early, now, &[]),
    ];
    ferry_in(&fx, &after_backup);
    let new_device = devices::NewDevice {
        code: "AFTER-1".into(),
        name: "备份点之后新建".into(),
        division: super::JJ.into(),
        team: String::new(),
        category: String::new(),
        template_id: None,
        shift_plan: None,
        status: None,
    };
    crate::pg::write_tx(&mut fx.client(), "建档", |tx| devices::pg::create_device(tx, &new_device, "测试", today)).expect("新建");
    let (before_backup_count, after_backup_count) = (1, after_backup.len());
    let all_count = (before_backup_count + after_backup_count) as i64;
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), all_count);
    let outcome = restore::pg::restore_backup(&backup, &point.backup_id, "测试管理员", None).expect("恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    assert!(outcome.safety_backup_id.is_some(), "恢复前自动备份了当前状态");
    assert_eq!(outcome.expected, after_backup_count, "对账基准：备份点之后入账的条数");
    assert_eq!(outcome.replay.imported, after_backup_count, "重放新导入：{}", outcome.summary);
    assert!(outcome.missing.is_empty(), "全部补回：{:?}", outcome.missing);
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), all_count, "备份点 1 条 + 重放补回 2 条");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code='AFTER-1'"), 0, "主系统上直接做的改动回到备份点状态");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='恢复数据'"), 1, "主库审计");
    assert!(restore::maintenance_message(&fx.config).is_none(), "恢复完解除维护标记");
    let ops = backup::open_ops(&fx.config).expect("备份操作库");
    let (state, missing): (String, i64) = ops.query_row("SELECT state, replay_missing FROM restore_log", [], |r| Ok((r.get(0)?, r.get(1)?))).expect("留痕");
    assert_eq!((state.as_str(), missing), ("ok", 0), "恢复留痕（独立于主库）");
    // 备份点之前、之后的记录再到一次：按记录编号逐条去重，只记重复、不重复入账
    // （这里逐条直接导入，不再走一遍「重放全部归档包」：现行版同一个包在一分钟内重跑时沿用此前登记的逐条结果、不另记一行，计数对不上旧版口径）
    let before_backup = pg_submission(&fx, &device, "uuid-t74-before-backup-1", today, Shift::Night, now, &[]);
    for record in after_backup.iter().chain([&before_backup]) {
        assert_eq!(fx.import(record), Outcome::Duplicate, "已在库的记录再到达只记重复");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), all_count);

    // 干净环境：新库、新数据目录，只带备份目录和原机的签名密钥（验签要认得出这份备份是谁签的）
    let Some(clean) = pg_fixture() else { return };
    let location = backup::default_backup_dir(&fx.config);
    std::fs::copy(key_location(&fx.config).path, key_location(&clean.config).path).expect("带上原机签名密钥");
    let clean_pg = clean.pg_config();
    let clean_side = PgMainSide { config: &clean.config, pg: &clean_pg };
    let clean_backup = PgBackup { config: &clean.config, pg: &clean_pg, side: &clean_side };
    assert_eq!(clean.count("SELECT COUNT(*) FROM submissions"), 0);
    assert!(clean_backup.sync_catalog(Some(&location)).expect("挂上已有备份") >= 1, "已有备份点验签通过、进了可恢复清单");
    let outcome = restore::pg::restore_backup(&clean_backup, &point.backup_id, "命令行", None).expect("干净环境恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    assert_eq!(clean.count("SELECT COUNT(*) FROM submissions"), before_backup_count as i64, "与备份点一致");
    assert_eq!(clean.count("SELECT COUNT(*) FROM submissions WHERE submission_uuid='uuid-t74-before-backup-1'"), 1);
}
