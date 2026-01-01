//! 主系统的库连接、路径与通用小工具：打开业务库/指纹库、操作留痕、系统内通知、标红。
//!
//! 在双端架构里的位置：主系统（内网）各模块共用的底座。网页进程、后台进程、种子命令都经这里开库，
//! 迁移在打开时执行（ei_core::db::migrate，多进程同时启动也只执行一次）。

use crate::MainConfig;
use crate::schema;
use ei_core::calendar::{factory_now, moment_text};
use rusqlite::{Connection, params};
use std::path::PathBuf;

/// 打开主业务库（必要时迁移）。
pub fn open_main(config: &MainConfig) -> anyhow::Result<Connection> {
    let mut connection = ei_core::db::open(&config.data_dir.join("main.db"))?;
    ei_core::db::migrate(&mut connection, &schema::main_migrations())?;
    Ok(connection)
}

/// 打开独立指纹库（必要时迁移）。
pub fn open_fingerprints(config: &MainConfig) -> anyhow::Result<Connection> {
    let mut connection = ei_core::db::open(&config.data_dir.join("fingerprints.db"))?;
    ei_core::db::migrate(&mut connection, &schema::fingerprint_migrations())?;
    Ok(connection)
}

/// 照片原图归档根目录（只读归档区）。
pub fn originals_root(config: &MainConfig) -> PathBuf {
    config.data_dir.join("photos").join("originals")
}

/// 压缩工作副本根目录。
pub fn work_root(config: &MainConfig) -> PathBuf {
    config.data_dir.join("photos").join("work")
}

/// 现在（厂区时区）的存库文本。
pub fn now_text() -> String {
    moment_text(&factory_now())
}

/// 写一条操作留痕。
pub fn audit(connection: &Connection, actor: &str, action: &str, detail: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO audit_log(ts, actor, action, detail) VALUES (?,?,?,?)",
        params![now_text(), actor, action, detail],
    )?;
    Ok(())
}

/// 系统内通知的种类。
pub const NOTICE_SUPPLEMENT: &str = "收到异常补充上报";
/// 临时试车点检（#12 第 8 条）。
pub const NOTICE_TRIAL_RUN: &str = "临时试车点检";
/// 作废令牌拦截（#8 第 2 条）。
pub const NOTICE_HELD: &str = "作废令牌拦截";
/// 事后补报超限（#4 第 3 条③，Q8：单台设备一个点检月内事后补报达到阈值，提醒设备管理部门复核）。
pub const NOTICE_BACKFILL_OVER_LIMIT: &str = "事后补报超限";

/// 发一条系统内通知（业务规格 第 2 条：通知设备部门（全部）与该设备所属事业部设备员）。
/// dedupe_key 相同的只发一次（改单不重复通知）。
pub fn notify(
    connection: &Connection,
    kind: &str,
    title: &str,
    body: &str,
    device_id: Option<i64>,
    division: Option<&str>,
    dedupe_key: Option<&str>,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT OR IGNORE INTO notifications(kind, title, body, device_id, division, dedupe_key, created_at) VALUES (?,?,?,?,?,?,?)",
        params![kind, title, body, device_id, division, dedupe_key, now_text()],
    )?;
    Ok(())
}

/// 标红风险等级（#11 第 3 条，规则同 Python flag_review.classify_risk）。
pub fn classify_risk(kind: &str, detail: &str) -> &'static str {
    match kind {
        // 铭牌照重复使用：文件哈希完全一致（精确撞库）=高危；感知哈希相似=中危
        FLAG_DUPLICATE_PHOTO if detail.starts_with(EXACT_HASH_DETAIL_PREFIX) => "high",
        FLAG_DUPLICATE_PHOTO => "medium",
        FLAG_ABNORMAL_TO_NORMAL | FLAG_PLATE_OTHER_DEVICE => "high",
        FLAG_PLATE_UNREADABLE => "low",
        _ => "medium",
    }
}

/// 风险等级中文名。
pub fn risk_name(risk: &str) -> &'static str {
    match risk {
        "high" => "高危",
        "low" => "低危",
        _ => "中危",
    }
}

/// 标红种类（业务规格 第 2 条及各工单）。
pub const FLAG_DUPLICATE_PHOTO: &str = "铭牌照片重复使用";
/// EXIF 拍摄时间与服务器收到时间差太多。
pub const FLAG_EXIF_TIME: &str = "照片拍摄时间异常";
/// 照片缺失或根本不是照片数据。
pub const FLAG_UNREADABLE_PHOTO: &str = "照片无法识别";
/// 图片数据在、但解码不了（#8 第 5 条）。
pub const FLAG_FORMAT_PENDING_REVIEW: &str = "格式待人工核查";
/// 本版把异常改回正常（#4 第 9 条）。
pub const FLAG_ABNORMAL_TO_NORMAL: &str = "异常改回正常";
/// 迟交护栏之后才到的提交（#4 第 4 条）。
pub const FLAG_BEYOND_GUARD: &str = "超出迟交护栏的提交";
/// 早于提前护栏的提交。
pub const FLAG_BEFORE_EARLY_GUARD: &str = "早于提前护栏的提交";
/// OCR 读出别的设备编号（OCR 未接入，休眠，#11 裁定③）。
pub const FLAG_PLATE_OTHER_DEVICE: &str = "铭牌编号与本设备不符";
/// OCR 读不清（休眠）。
pub const FLAG_PLATE_UNREADABLE: &str = "铭牌编号读不清";
/// 作废令牌提交被拦截（#8 第 2 条）。
pub const FLAG_REVOKED_TOKEN: &str = "作废标签提交被拦截";
/// 精确撞库的详情前缀。
pub const EXACT_HASH_DETAIL_PREFIX: &str = "文件哈希完全一致";

/// 标红：进设备部门（全部）与该设备所属事业部设备员的待复核清单（业务规格 第 2 条），产生时即定风险等级。
pub fn add_flag(connection: &Connection, submission_id: i64, device_id: i64, kind: &str, detail: &str) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk) VALUES (?,?,?,?,?,?)",
        params![submission_id, device_id, kind, detail, now_text(), classify_risk(kind, detail)],
    )?;
    Ok(())
}

/// 随机十六进制串（照片名、令牌、CSRF 用）。bytes 为随机字节数。
pub fn random_hex(bytes: usize) -> String {
    use rand::RngCore;
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    hex::encode(buffer)
}

/// URL 安全的随机令牌（二维码令牌用：24 字节随机数，猜不中）。
pub fn random_token() -> String {
    use rand::Rng;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut rng = rand::thread_rng();
    (0..32).map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char).collect()
}
