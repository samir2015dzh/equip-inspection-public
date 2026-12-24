//! 工单 #58：#53 回切兼容——采集端库备份与恢复。
//!
//! 验收口径（需求文档 PROJECT-NOTES.md #58）：升级前备份必须真含采集端库（含预写日志里已提交、尚未并回主库的内容）；
//! 采集端程序退回旧版时把库恢复到升级前备份，旧版的表结构（令牌明文列）原样回来；恢复时现有库的 -wal/-shm 一起换掉，
//! 新版残留的预写日志不会被重放到旧库上。备份不跑迁移、不动原库。

use ei_collector::CollectorConfig;
use ei_collector::backup;
use rusqlite::Connection;
use std::path::Path;

const TOKEN: &str = "Tk58aQ7mZp0LxR2vNw8cYb4dHs6eJu1F";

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

/// 造一个停在第 8 版（#53 之前，旧版程序的表结构）的采集端库，返回仍开着的连接（让刚写的内容留在预写日志里）。
fn legacy_library(config: &CollectorConfig) -> Connection {
    let mut connection = config.connect().expect("连库");
    ei_core::db::migrate(&mut connection, &ei_collector::store::MIGRATIONS[..8]).expect("老版本迁移");
    // 关掉自动检查点：下面写的设备行只在预写日志里，验证备份把 WAL 里已提交的内容一并收进来
    connection.pragma_update(None, "wal_autocheckpoint", 0).expect("关自动检查点");
    connection
        .execute_batch(&format!(
            "INSERT INTO templates(id, name, version) VALUES (1, '数控机床日常点检表', 1);
             INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token, shift_plan_names, status, status_since,
               status_until, recent_shifts_json, open_abnormal_json)
               VALUES (7, 'D-58', '测试机D-58', '精密加工事业部', '甲班组', 1, '{TOKEN}', '早班、中班、晚班', '在用', '2026-12-01', '', '[]', '[]');"
        ))
        .expect("造老数据");
    connection
}

#[test]
fn t58_升级前备份含采集端库与预写日志内容_不跑迁移_升级后恢复回旧表结构_残留预写日志一起换掉() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let backup_dir = dir.path().join("collector-backup");
    let legacy = legacy_library(&config);
    let wal = config.data_dir.join("collector.db-wal");
    assert!(wal.exists() && std::fs::metadata(&wal).expect("wal").len() > 0, "老数据还在预写日志里");

    // 升级前备份（旧版进程还开着库也能备：在线一致快照）
    let info = backup::run(&config.data_dir, &backup_dir).expect("升级前备份");
    assert_eq!(info.schema_version, 8, "备份是旧版表结构");
    assert_eq!(max_version(&legacy), 8, "备份不跑迁移、不动原库");
    drop(legacy);
    assert_eq!(backup::list(&backup_dir).expect("列备份"), vec![info.id.clone()]);
    // 备份是单个自足的库文件：旁边没有 -wal/-shm，单独打开就有预写日志里的那台设备
    let backup_file = backup_dir.join(format!("{}.db", info.id));
    assert!(!backup_dir.join(format!("{}.db-wal", info.id)).exists());
    {
        let copy = Connection::open(&backup_file).expect("开备份");
        let token: String = copy.query_row("SELECT qr_token FROM devices WHERE code='D-58'", [], |row| row.get(0)).expect("备份里有设备");
        assert_eq!(token, TOKEN);
    }

    // 升级：新版启动跑迁移第 9 版，令牌列不可逆换成摘要；新版运行中再写点东西，留一份预写日志
    config.initialize().expect("升级迁移");
    let upgraded = config.connect().expect("连新库");
    assert!(max_version(&upgraded) >= 9);
    assert!(!columns(&upgraded, "devices").contains(&"qr_token".to_string()), "升级后旧版要找的令牌列已经没了");
    upgraded.pragma_update(None, "wal_autocheckpoint", 0).expect("关自动检查点");
    upgraded.execute_batch("INSERT INTO templates(id, name, version) VALUES (2, '新版运行中新加的模板', 1);").expect("新版写入");
    // 模拟停机时预写日志没并回（异常退出）：留一份关库前的 -wal，关库后放回数据目录
    let stale_wal = std::fs::read(&wal).expect("读预写日志");
    drop(upgraded);
    std::fs::write(&wal, stale_wal).expect("放回残留预写日志");
    assert!(wal.exists() && std::fs::metadata(&wal).expect("wal").len() > 0, "新版残留预写日志");

    // 回切：恢复升级前备份
    let (restored, replaced) = backup::restore(&config.data_dir, &backup_dir, &info.id).expect("恢复");
    assert_eq!(restored.schema_version, 8);
    let replaced = replaced.expect("原库挪走了");
    assert!(replaced.join("collector.db").exists() && replaced.join("collector.db-wal").exists(), "原库连同预写日志一起挪走");
    assert!(!wal.exists(), "数据目录里不留新版的预写日志");
    assert!(!config.data_dir.join("collector.db-shm").exists());
    let back = Connection::open(config.data_dir.join("collector.db")).expect("开恢复后的库");
    assert_eq!(max_version(&back), 8, "回到旧版表结构");
    assert!(columns(&back, "devices").contains(&"qr_token".to_string()), "旧版的令牌列回来了");
    let token: String = back.query_row("SELECT qr_token FROM devices WHERE code='D-58'", [], |row| row.get(0)).expect("设备在");
    assert_eq!(token, TOKEN, "旧版程序按原令牌照常能认");
    let templates: i64 = back.query_row("SELECT COUNT(*) FROM templates", [], |row| row.get(0)).expect("模板数");
    assert_eq!(templates, 1, "新版写的内容没被重放进旧库");
    drop(back);

    // 再升级一次（回切后再切）照常
    config.initialize().expect("再升级");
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
    assert!(backup::restore(&config.data_dir, &backup_dir, &info.id).is_err(), "改过的备份不许恢复");
    assert!(config.data_dir.join("collector.db").exists(), "恢复被拒时原库原地不动");
    assert!(backup::run(&dir.path().join("没有这个目录"), &backup_dir).is_err(), "没有库时备份报错");
}
