//! 工单 #58：采集端库备份与恢复（采集端程序升级前备份、退回上一版时配库恢复）。
//!
//! 验收口径（需求文档 PROJECT-NOTES.md #58）：升级前备份必须真含采集端库（含预写日志里已提交、尚未并回主库的内容）；
//! 采集端程序退回上一版时把库恢复到升级前备份，上一版的表结构原样回来；恢复时现有库的 -wal/-shm 一起换掉，
//! 新版残留的预写日志不会被重放到旧库上。备份不跑迁移、不动原库。
//!
//! 「上一版」就用现在这份程序的迁移清单，「新版」在它后面加一版虚构的、不可逆的改列名迁移——以后真加迁移时本用例照样成立。

use ei_collector::CollectorConfig;
use ei_collector::backup;
use ei_collector::store::MIGRATIONS;
use ei_core::db::{Migration, migrate};
use rusqlite::Connection;
use std::path::Path;

/// 设备行里的令牌摘要（内容不重要，用来认那一行原样回来了）
const TOKEN_HASH: &str = "58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa58aa";

fn config_in(dir: &Path) -> CollectorConfig {
    CollectorConfig {
        data_dir: dir.join("collector"),
        ferry_outbox: dir.join("outbox"),
        config_inbox: dir.join("config-inbox"),
        passphrase: "test-pass-58".into(),
        bind: "127.0.0.1:0".into(),
    }
}

fn max_version(connection: &Connection) -> i64 {
    connection.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| row.get(0)).expect("读版本")
}

fn columns(connection: &Connection, table: &str) -> Vec<String> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})")).expect("表结构");
    statement.query_map([], |row| row.get::<_, String>(1)).expect("列").map(|c| c.expect("列名")).collect()
}

/// 现行程序认得的最新表结构版本
fn current_version() -> i64 {
    MIGRATIONS.last().expect("迁移清单不空").version
}

/// 虚构的「下一版」程序的迁移清单：现行清单后面加一版，把令牌列改名（上一版程序读不了改过的库，只能配库恢复）。
fn next_release() -> Vec<Migration> {
    let mut list = MIGRATIONS.to_vec();
    list.push(Migration { version: current_version() + 1, name: "虚构：令牌列改名", sql: "ALTER TABLE devices RENAME COLUMN qr_token_hash TO qr_token_hash_v2;" });
    list
}

/// 建一个现行版本的采集端库并写一台设备，返回仍开着的连接（让刚写的内容留在预写日志里）。
fn library_before_upgrade(config: &CollectorConfig) -> Connection {
    config.initialize().expect("建库");
    let connection = config.connect().expect("连库");
    // 关掉自动检查点：下面写的设备行只在预写日志里，验证备份把 WAL 里已提交的内容一并收进来
    connection.pragma_update(None, "wal_autocheckpoint", 0).expect("关自动检查点");
    connection
        .execute_batch(&format!(
            "INSERT INTO templates(id, name, version) VALUES (1, '数控机床日常点检表', 1);
             INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token_hash, shift_plan_names, status, status_since,
               status_until, recent_shifts_json, open_abnormal_json)
               VALUES (7, 'D-58', '测试机D-58', '精密加工事业部', '甲班组', 1, '{TOKEN_HASH}', '早班、中班、晚班', '在用', '2026-12-01', '', '[]', '[]');"
        ))
        .expect("写设备");
    connection
}

#[test]
fn t58_升级前备份含采集端库与预写日志内容_不跑迁移_升级后恢复回旧表结构_残留预写日志一起换掉() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let backup_dir = dir.path().join("collector-backup");
    let before = current_version();
    let running = library_before_upgrade(&config);
    let wal = config.data_dir.join("collector.db-wal");
    assert!(wal.exists() && std::fs::metadata(&wal).expect("wal").len() > 0, "设备行还在预写日志里");

    // 升级前备份（上一版进程还开着库也能备：在线一致快照）
    let info = backup::run(&config.data_dir, &backup_dir).expect("升级前备份");
    assert_eq!(info.schema_version, before, "备份是上一版表结构");
    assert_eq!(max_version(&running), before, "备份不跑迁移、不动原库");
    drop(running);
    assert_eq!(backup::list(&backup_dir).expect("列备份"), vec![info.id.clone()]);
    // 备份是单个自足的库文件：旁边没有 -wal/-shm，单独打开就有预写日志里的那台设备
    let backup_file = backup_dir.join(format!("{}.db", info.id));
    assert!(!backup_dir.join(format!("{}.db-wal", info.id)).exists());
    {
        let copy = Connection::open(&backup_file).expect("开备份");
        let hash: String = copy.query_row("SELECT qr_token_hash FROM devices WHERE code='D-58'", [], |row| row.get(0)).expect("备份里有设备");
        assert_eq!(hash, TOKEN_HASH);
    }

    // 升级：新版启动跑它多出来的那一版迁移，令牌列改名；新版运行中再写点东西，留一份预写日志
    let mut upgraded = config.connect().expect("连新库");
    assert_eq!(migrate(&mut upgraded, &next_release()).expect("升级迁移"), 1, "只跑新加的一版");
    assert!(!columns(&upgraded, "devices").contains(&"qr_token_hash".to_string()), "升级后上一版要找的列已经没了");
    assert!(config.initialize().expect_err("上一版程序不认新版的库").chain().any(|e| e.to_string().contains("拒绝启动")));
    upgraded.pragma_update(None, "wal_autocheckpoint", 0).expect("关自动检查点");
    upgraded.execute_batch("INSERT INTO templates(id, name, version) VALUES (2, '新版运行中新加的模板', 1);").expect("新版写入");
    // 模拟停机时预写日志没并回（异常退出）：留一份关库前的 -wal，关库后放回数据目录
    let stale_wal = std::fs::read(&wal).expect("读预写日志");
    drop(upgraded);
    std::fs::write(&wal, stale_wal).expect("放回残留预写日志");
    assert!(wal.exists() && std::fs::metadata(&wal).expect("wal").len() > 0, "新版残留预写日志");

    // 退回上一版：恢复升级前备份
    let (restored, replaced) = backup::restore(&config.data_dir, &backup_dir, &info.id, false).expect("恢复");
    assert_eq!(restored.schema_version, before);
    let replaced = replaced.expect("原库挪走了");
    assert!(replaced.join("collector.db").exists() && replaced.join("collector.db-wal").exists(), "原库连同预写日志一起挪走");
    assert!(!wal.exists(), "数据目录里不留新版的预写日志");
    assert!(!config.data_dir.join("collector.db-shm").exists());
    let back = Connection::open(config.data_dir.join("collector.db")).expect("开恢复后的库");
    assert_eq!(max_version(&back), before, "回到上一版表结构");
    let hash: String = back.query_row("SELECT qr_token_hash FROM devices WHERE code='D-58'", [], |row| row.get(0)).expect("设备与令牌列都回来了");
    assert_eq!(hash, TOKEN_HASH);
    let templates: i64 = back.query_row("SELECT COUNT(*) FROM templates", [], |row| row.get(0)).expect("模板数");
    assert_eq!(templates, 1, "新版写的内容没被重放进旧库");
    drop(back);

    // 上一版程序照常启动；以后再升级一次也照常
    config.initialize().expect("上一版启动");
    assert_eq!(migrate(&mut config.connect().expect("连库"), &next_release()).expect("再升级"), 1);
}

#[test]
fn t58_备份被改过或没写完_校验与恢复都拒绝_原库不动() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let backup_dir = dir.path().join("collector-backup");
    config.initialize().expect("建库");
    let info = backup::run(&config.data_dir, &backup_dir).expect("备份");
    backup::verify(&backup_dir, &info.id).expect("刚备的校验通过");
    let file = backup_dir.join(format!("{}.db", info.id));
    let mut bytes = std::fs::read(&file).expect("读备份");
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&file, bytes).expect("改备份");
    assert!(backup::verify(&backup_dir, &info.id).is_err(), "改过的备份校验不过");
    assert!(backup::restore(&config.data_dir, &backup_dir, &info.id, false).is_err(), "改过的备份不许恢复");
    assert!(config.data_dir.join("collector.db").exists(), "恢复被拒时原库原地不动");
    assert!(backup::run(&dir.path().join("没有这个目录"), &backup_dir).is_err(), "没有库时备份报错");
}
