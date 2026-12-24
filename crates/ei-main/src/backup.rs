//! 数据备份（主系统，内网）——#19 二期，对 #7 第 1、2、3、6 条与 #16 设计口径：备份什么、什么时候备、备到哪、怎么校验、留多久。
//!
//! 在双端架构里的位置：
//!   备份车道独立进程 `main backup-worker`（worker::run_backup_worker）按页面上设定的时间与周期自动备份，或执行页面上
//!   「立即备份 / 完整校验 / 恢复」的请求 → 把主库、照片指纹独立库、照片文件与系统配置写进部署方指定的备份目录 →
//!   生成后立即校验 → 记进备份清单，成败进系统内通知。恢复与恢复后摆渡包重放见 restore.rs，管理页面在 web/pages_backup.rs。
//!   网页进程只登记请求、读清单，不做备份本身；备份也不与导入/照片处理共用进程或线程（#16：不重蹈单线程串行全部重活）。
//!
//! 备份对象（#7 第 1 条：指纹库与数据库同等优先级，不许只备业务数据漏了指纹库）：
//!   - main.db：点检数据、设备/模板/班组配置、身份映射、API 令牌与调用审计、操作留痕、通知、作废令牌拦截区（原样记录在库里）
//!     等全部业务数据（SQLite 在线备份接口取一致快照，不停服务）；
//!   - fingerprints.db：照片指纹独立库（同上）；
//!   - photos/：原图归档 + 压缩工作副本；
//!   - 系统配置：数据目录里的照片签名链接密钥、备份设置本身。环境变量、compose 与 Authelia 配置是部署方的部署文件，
//!     不在应用数据目录里，由部署方随部署文件自行保管（README「备份与恢复」写明）。
//!   - monthly/：点检月汇总包各版本（业务规格 第 7 条；恢复时与主库的版本登记一起回到备份点）。
//!
//! 备份目录（落点）由部署方在设置页指定，系统不问、不校验、不展示存储冗余形态（#7 第 3 条，项目方 2026-12-11 定版）。目录结构：
//!   <备份目录>/snapshots/<备份编号>/   每个备份点一个目录：manifest.json（说明 + 每个文件的大小与 SHA-256）、
//!                                       main.db、fingerprints.db、config/、files.jsonl.gz（照片等文件清单，每行一个文件）
//!   <备份目录>/objects/<前两位>/<SHA-256>   照片等文件的内容按 SHA-256 存放，同一内容只存一份。
//!   这就是「照片文件增量同步」：每次只复制新出现（或内容变了）的文件；每个备份点的文件清单各自记下当时有哪些文件，
//!   所以任何一个备份点都能单独完整恢复。备份编号 = 开始时刻 + 触发方式，如 20261211-020000-scheduled。
//!
//! 校验（#7 第 3 条：每份备份带校验和、生成后自动校验完整性）：生成后立即重读每个快照文件核对大小与 SHA-256，两个库再跑
//! SQLite 完整性检查；照片核对在内容区里都在且大小对（每次把全部照片重算哈希代价太大），「完整校验」再逐个重算 SHA-256。
//!
//! 保留与清理（#7 第 2 条，均为页面设置项）：备份点保留最近 N 天（默认 30）；最新一份成功的备份永不清理；
//! 过期备份点删除后，不再被任何备份点引用的照片内容随之删除。改了备份目录后旧目录里的备份不自动清理，仍可照常恢复。
//!
//! 备份操作库 backup_ops.db（在数据目录下，独立于主库）：备份设置、备份点清单、页面请求、恢复留痕、文件哈希缓存、
//! 备份进程心跳。为什么不放进主库：恢复会把主库整体换回备份点，备份清单与恢复留痕若也在主库里就会被一起换回去。
//! 也因此页面请求不走主库的任务队列（task_queue 在主库里，恢复时同样会被换回去）。

use crate::MainConfig;
use crate::store::now_text;
use anyhow::Context;
use chrono::{Duration, NaiveTime, Timelike};
use ei_core::calendar::{FactoryTime, at, factory_now, moment_text, parse_moment};
use ei_core::db::Migration;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

/// 周期：每天。
pub const FREQUENCY_DAILY: &str = "daily";
/// 周期：每周。
pub const FREQUENCY_WEEKLY: &str = "weekly";
/// 星期名（0 = 周一）。
pub const WEEKDAY_NAMES: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
/// 默认备份时刻：每日凌晨 2 点（#7 第 2 条维护方拟定默认），页面可改。
pub const DEFAULT_TIME: &str = "02:00";
/// 备份点默认保留 30 天（#7 第 2 条）。
pub const DEFAULT_RETENTION_DAYS: i64 = 30;
/// 已导入摆渡包归档的保留天数（#7 第 7 条：保留 7–14 天、可配置），默认取上限 14 天：恢复后能补回的外网数据越多越好。
pub const DEFAULT_ARCHIVE_RETENTION_DAYS: i64 = 14;
/// 归档保留天数可选范围（#7 第 7 条原文 7–14 天）。
pub const ARCHIVE_RETENTION_RANGE: (i64, i64) = (7, 14);
/// 备份点保留天数的可选范围：至少留 1 天；上限 365 天只是防误填（如多打一个 0），不是存储口径。
pub const RETENTION_RANGE: (i64, i64) = (1, 365);
/// 连续失败几次在主系统首页告警（#7 第 3 条「连续失败要在首页告警」）。取 2：偶发一次失败（如备份盘临时没挂上）
/// 先进通知清单，第二次还失败说明不是偶发，必须有人处理。
pub const CONSECUTIVE_FAILURE_ALERT: usize = 2;
/// 备份目录输入框上限（字符）：完整路径 500 字足够，防误贴大段文字。
const BACKUP_DIR_MAX_CHARS: usize = 500;
/// 备份进程心跳超过这么久没更新，页面就显示「备份服务未在运行」：后台每 2 秒一轮，备份大照片库时一轮可能很长，
/// 所以心跳在生成备份的过程中也会更新（每复制一批文件一次）；留 2 分钟余量，不因一次慢操作误报。
pub const HEARTBEAT_STALE_SECONDS: i64 = 120;

/// 触发方式：定时 / 手动 / 恢复前自动备份（目录名用英文，跨平台路径安全；页面显示中文）。
pub const TRIGGER_SCHEDULED: &str = "scheduled";
/// 手动（页面「立即备份」或命令行）。
pub const TRIGGER_MANUAL: &str = "manual";
/// 恢复前自动备份（#7 第 4 条：防误恢复把现状冲掉）。
pub const TRIGGER_PRE_RESTORE: &str = "pre-restore";

/// 备份点状态：进行中 / 成功 / 失败 / 已过期清理 / 目录已不在。
pub const RUN_RUNNING: &str = "running";
/// 成功。
pub const RUN_OK: &str = "ok";
/// 失败。
pub const RUN_FAILED: &str = "failed";
/// 已过期清理。
pub const RUN_DELETED: &str = "deleted";
/// 目录已不在。
pub const RUN_MISSING: &str = "missing";
/// 备份点状态：目录还在，但现在的程序恢复不了（签名是停用的旧算法、签名密钥不在认可的公钥里等，#66 ③）。
/// 照样按保留天数到期清理；原因消掉（如配上原机公钥）后自动回到成功。
pub const RUN_UNUSABLE: &str = "unusable";
/// 校验通过。
pub const VERIFY_PASSED: &str = "通过";
/// 校验不通过。
pub const VERIFY_FAILED: &str = "不通过";
/// 未校验（在备份目录里发现、不是本机生成的清单记录）。
pub const VERIFY_UNCHECKED: &str = "未校验";

/// 页面请求：立即备份 / 恢复 / 完整校验（网页只登记，备份进程执行）。
pub const ACTION_BACKUP: &str = "backup";
/// 恢复。
pub const ACTION_RESTORE: &str = "restore";
/// 完整校验。
pub const ACTION_VERIFY: &str = "verify";
/// 请求状态：排队中 / 执行中 / 已完成 / 失败。
pub const REQUEST_PENDING: &str = "pending";
/// 执行中。
pub const REQUEST_RUNNING: &str = "running";
/// 已完成。
pub const REQUEST_DONE: &str = "done";
/// 失败。
pub const REQUEST_FAILED: &str = "failed";

/// 文件树的恢复方式：mirror = 恢复后与备份点完全一致（多出来的文件删掉）；add_only = 只补回缺的、不删现有文件。
pub const RESTORE_MIRROR: &str = "mirror";
/// 只补不删。
pub const RESTORE_ADD_ONLY: &str = "add_only";

const SNAPSHOTS_DIR: &str = "snapshots";
const OBJECTS_DIR: &str = "objects";
/// 备份说明文件名。
pub const MANIFEST_FILE: &str = "manifest.json";
/// 照片等文件清单文件名。
pub const TREE_LIST_FILE: &str = "files.jsonl.gz";
/// 系统配置子目录。
pub const CONFIG_DIR: &str = "config";
/// 正在生成的备份点目录名后缀；生成并校验完才改名去掉后缀，半截的备份点不会被当成可用。
const PARTIAL_SUFFIX: &str = ".partial";
/// 备份说明格式版本。
const MANIFEST_FORMAT: i64 = 1;
/// 算哈希时每次读 1 MB：大照片也不一次读进内存。
const HASH_CHUNK_BYTES: usize = 1024 * 1024;
/// 系统定时任务的操作人名。
pub const SYSTEM_ACTOR: &str = "系统定时任务";
/// 系统内通知类型。
pub const NOTICE_BACKUP_OK: &str = "备份成功";
/// 备份失败通知类型。
pub const NOTICE_BACKUP_FAILED: &str = "备份失败";

/// 内部状态键（不在页面上改）：最近一个已处理的定时时刻，防止同一时刻重复备份。
const STATE_LAST_SLOT: &str = "_last_scheduled_slot";
/// 内部状态键：备份进程心跳（UTC 时刻）。
const STATE_HEARTBEAT: &str = "_worker_heartbeat";
/// 内部状态键：上一次「没有能用的备份，自动补一份」的时刻（Unix 秒），没做成时隔一小时再试。
const STATE_LAST_AUTO_FILL: &str = "_last_auto_fill";

/// 页面设置项 → 默认值（库里存文本）。backup_dir 为空表示用默认备份目录（见 default_backup_dir）。
const SETTING_DEFAULTS: [(&str, &str); 7] = [
    ("enabled", "1"),
    ("frequency", FREQUENCY_DAILY),
    ("weekday", "0"),
    ("time", DEFAULT_TIME),
    ("retention_days", "30"),
    ("archive_retention_days", "14"),
    ("backup_dir", ""),
];

/// 触发方式中文名。
pub fn trigger_name(trigger: &str) -> &'static str {
    match trigger {
        TRIGGER_SCHEDULED => "定时",
        TRIGGER_PRE_RESTORE => "恢复前自动备份",
        _ => "手动",
    }
}

/// 备份点状态中文名。
pub fn run_state_name(state: &str) -> &'static str {
    match state {
        RUN_RUNNING => "进行中",
        RUN_OK => "成功",
        RUN_FAILED => "失败",
        RUN_DELETED => "已过期清理",
        RUN_UNUSABLE => "不能恢复",
        _ => "目录已不在",
    }
}

/// 请求动作中文名。
pub fn action_name(action: &str) -> &'static str {
    match action {
        ACTION_RESTORE => "恢复",
        ACTION_VERIFY => "完整校验",
        _ => "立即备份",
    }
}

/// 请求状态中文名。
pub fn request_state_name(state: &str) -> &'static str {
    match state {
        REQUEST_PENDING => "排队中",
        REQUEST_RUNNING => "执行中",
        REQUEST_DONE => "已完成",
        _ => "失败",
    }
}

/// 备份操作库表结构（独立于主库，原因见模块说明）。
const OPS_V1: &str = "
CREATE TABLE backup_settings(   -- 页面上的备份设置（键值），改完备份进程下一轮就按新值执行；_ 开头的是内部状态
    key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_by TEXT, updated_at TEXT
);
CREATE TABLE backup_runs(       -- 备份点清单：每次备份（含失败的）一行
    id TEXT PRIMARY KEY,                  -- 备份编号 = 备份点目录名
    trigger TEXT NOT NULL,                -- scheduled / manual / pre-restore
    requested_by TEXT,
    started_at TEXT NOT NULL, finished_at TEXT,   -- 厂区时间，页面显示用
    started_epoch REAL NOT NULL,          -- 开始时刻（Unix 秒）：恢复到这个备份点后，重放归档时刻不早于它的摆渡包
    state TEXT NOT NULL,                  -- running / ok / failed / deleted / missing
    location TEXT,                        -- 落点：备份目录（备份点在其下 snapshots/<编号>）
    total_bytes INTEGER,                  -- 完整恢复这个备份点需要的数据量（两个库 + 配置 + 引用的全部照片）
    new_bytes INTEGER,                    -- 本次实际新写入备份目录的数据量（增量）
    file_count INTEGER,                   -- 照片等文件个数
    verify_state TEXT, verified_at TEXT, verify_detail TEXT,
    detail TEXT                           -- 失败原因或补充说明
);
CREATE TABLE backup_requests(   -- 页面请求：立即备份 / 恢复 / 完整校验
    id INTEGER PRIMARY KEY, action TEXT NOT NULL, backup_id TEXT,
    requested_by TEXT NOT NULL, requested_at TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'pending', started_at TEXT, finished_at TEXT, result TEXT
);
CREATE TABLE restore_log(       -- 恢复留痕（#7 第 4 条：谁、何时、恢复到哪个备份点），独立于主库
    id INTEGER PRIMARY KEY, request_id INTEGER, backup_id TEXT NOT NULL, backup_started_at TEXT,
    requested_by TEXT NOT NULL, started_at TEXT NOT NULL, finished_at TEXT,
    state TEXT NOT NULL,                  -- running / ok / failed
    safety_backup_id TEXT,                -- 恢复前自动备份的编号
    expected_replay INTEGER,              -- 恢复前主库里「备份点之后入账、备份点里还没有」的记录条数（对账基准）
    replay_candidates INTEGER, replay_imported INTEGER, replay_duplicate INTEGER,
    replay_rejected INTEGER, replay_held INTEGER, replay_missing INTEGER,   -- #7 第 7 条重放对账（按条）
    detail TEXT
);
CREATE TABLE file_hash_cache(   -- 照片等文件的 SHA-256 缓存：大小与修改时间没变就不重算
    path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, sha256 TEXT NOT NULL
);
";

/// 第 2 版（#44 并入 #25 问题①）：恢复留痕记「库是否已写回」与人工处置。库写回之后的步骤失败时恢复记为
/// attention（需人工处置）、维护标记不撤，管理员在备份页确认处置完才解除（谁、何时、处置说明记在这里）。
/// 只加列，SQLite 版恢复不用这几列，行为不变。
const OPS_V2: &str = "
ALTER TABLE restore_log ADD COLUMN db_written INTEGER NOT NULL DEFAULT 0;   -- 1 = 主库已写回成备份点的数据
ALTER TABLE restore_log ADD COLUMN released_by TEXT;                        -- 需人工处置：谁确认处置完、解除了维护
ALTER TABLE restore_log ADD COLUMN released_at TEXT;
ALTER TABLE restore_log ADD COLUMN release_note TEXT;
";

fn ops_migrations() -> Vec<Migration> {
    vec![
        Migration { version: 1, name: "备份操作库", sql: OPS_V1 },
        Migration { version: 2, name: "恢复留痕记库写回与人工处置（#25 问题①）", sql: OPS_V2 },
    ]
}

/// 打开备份操作库（数据目录下 backup_ops.db，必要时建表）。
pub fn open_ops(config: &MainConfig) -> anyhow::Result<Connection> {
    // #26：主系统业务数据已切 PostgreSQL（默认 fsync=on + synchronous_commit=on）；
    // 本备份操作日志库低频写入且记录恢复请求/结果，一并改为 synchronous=FULL 保断电不丢。
    let mut connection = ei_core::db::open_durable(&config.data_dir.join("backup_ops.db"))?;
    ei_core::db::migrate(&mut connection, &ops_migrations())?;
    Ok(connection)
}

/// 默认备份目录：环境变量 MAIN_BACKUP_DIR；不设时为数据目录旁的 main-backups/（页面上填了目录则以页面为准）。
pub fn default_backup_dir(config: &MainConfig) -> PathBuf {
    match std::env::var("MAIN_BACKUP_DIR") {
        Ok(dir) if !dir.trim().is_empty() => PathBuf::from(dir.trim()),
        _ => config.data_dir.parent().map(|p| p.join("main-backups")).unwrap_or_else(|| config.data_dir.join("main-backups")),
    }
}

/// 备份点目录。
pub fn snapshot_dir(location: &Path, backup_id: &str) -> PathBuf {
    location.join(SNAPSHOTS_DIR).join(backup_id)
}

/// 内容区里某个 SHA-256 的文件路径。
pub fn object_path(location: &Path, sha256: &str) -> PathBuf {
    location.join(OBJECTS_DIR).join(&sha256[..2.min(sha256.len())]).join(sha256)
}

/// 要备份的文件目录：(名称, 根目录, 默认恢复方式)。照片与点检月汇总包都恢复成与备份点完全一致。
pub fn file_trees(config: &MainConfig) -> Vec<(&'static str, PathBuf, &'static str)> {
    vec![
        ("photos", config.data_dir.join("photos"), RESTORE_MIRROR),
        ("monthly", crate::monthly_package::monthly_dir(config), RESTORE_MIRROR),
    ]
}

/// 要取快照的库：(快照文件名, 说明, 源路径)。
pub fn database_sources(config: &MainConfig) -> Vec<(&'static str, &'static str, PathBuf)> {
    vec![("main.db", "主业务库", config.data_dir.join("main.db")), ("fingerprints.db", "照片指纹独立库", config.data_dir.join("fingerprints.db"))]
}

/// 系统配置文件：(文件名, 说明, 源路径)。
pub fn config_sources(config: &MainConfig) -> Vec<(&'static str, &'static str, PathBuf)> {
    vec![(crate::api_tokens::LINK_SECRET_FILE, "照片签名链接密钥", config.data_dir.join(crate::api_tokens::LINK_SECRET_FILE))]
}

// ---------------------------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------------------------

/// 当前生效的备份设置（页面设置 + 默认值）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupSettings {
    /// 是否开启定时备份
    pub enabled: bool,
    /// daily / weekly
    pub frequency: String,
    /// 每周备份的星期（0 = 周一）
    pub weekday: u32,
    /// 时刻文字 HH:MM
    pub time_text: String,
    /// 时
    pub hour: u32,
    /// 分
    pub minute: u32,
    /// 备份点保留天数
    pub retention_days: i64,
    /// 已导入归档保留天数
    pub archive_retention_days: i64,
    /// 页面上填的目录（空 = 默认）
    pub configured_dir: String,
    /// 实际备份目录
    pub backup_dir: PathBuf,
    /// 最近修改人
    pub updated_by: String,
    /// 最近修改时刻
    pub updated_at: String,
}

impl BackupSettings {
    /// 周期说明（页面显示）。
    pub fn describe_schedule(&self) -> String {
        if !self.enabled {
            return "已关闭定时备份（仍可手动备份）".into();
        }
        if self.frequency == FREQUENCY_WEEKLY {
            format!("每周 {} {}", WEEKDAY_NAMES[self.weekday as usize % 7], self.time_text)
        } else {
            format!("每天 {}", self.time_text)
        }
    }
}

fn setting_default(key: &str) -> &'static str {
    SETTING_DEFAULTS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or("")
}

/// 读设置（库里没有的用默认值）。
pub fn load_settings(ops: &Connection, config: &MainConfig) -> rusqlite::Result<BackupSettings> {
    let mut values: std::collections::HashMap<String, String> = SETTING_DEFAULTS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let (mut updated_by, mut updated_at) = (String::new(), String::new());
    let mut statement = ops.prepare("SELECT key, value, COALESCE(updated_by,''), COALESCE(updated_at,'') FROM backup_settings WHERE substr(key,1,1)!='_'")?;
    let rows = statement.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?;
    for row in rows {
        let (key, value, by, at_text) = row?;
        if values.contains_key(&key) {
            values.insert(key, value);
            if at_text > updated_at {
                updated_by = by;
                updated_at = at_text;
            }
        }
    }
    let time_text = values["time"].clone();
    let (hour, minute) = time_text.split_once(':').and_then(|(h, m)| Some((h.parse().ok()?, m.parse().ok()?))).unwrap_or((2, 0));
    let configured_dir = values["backup_dir"].clone();
    Ok(BackupSettings {
        enabled: values["enabled"] == "1",
        frequency: if values["frequency"] == FREQUENCY_WEEKLY { FREQUENCY_WEEKLY.into() } else { FREQUENCY_DAILY.into() },
        weekday: values["weekday"].parse().unwrap_or(0).min(6),
        time_text,
        hour,
        minute,
        retention_days: values["retention_days"].parse().unwrap_or(DEFAULT_RETENTION_DAYS),
        archive_retention_days: values["archive_retention_days"].parse().unwrap_or(DEFAULT_ARCHIVE_RETENTION_DAYS),
        backup_dir: if configured_dir.is_empty() { default_backup_dir(config) } else { PathBuf::from(&configured_dir) },
        configured_dir,
        updated_by,
        updated_at,
    })
}

/// 校验页面提交的设置，返回（设置值, 错误列表）。只认 SETTING_DEFAULTS 里的键；get 取表单字段。
pub fn validate_settings(get: impl Fn(&str) -> String) -> (Vec<(String, String)>, Vec<String>) {
    let mut errors = Vec::new();
    let mut values = Vec::new();
    values.push(("enabled".to_string(), if get("enabled") == "1" { "1" } else { "0" }.to_string()));
    let frequency = get("frequency");
    if frequency != FREQUENCY_DAILY && frequency != FREQUENCY_WEEKLY {
        errors.push("备份周期只能选每天或每周".to_string());
    }
    values.push(("frequency".into(), if frequency == FREQUENCY_WEEKLY { FREQUENCY_WEEKLY.into() } else { FREQUENCY_DAILY.into() }));
    let weekday = get("weekday");
    let weekday = match weekday.parse::<u32>() {
        Ok(day) if day <= 6 => day.to_string(),
        _ => {
            errors.push("每周备份请选星期几".to_string());
            "0".into()
        }
    };
    values.push(("weekday".into(), weekday));
    let time = get("time");
    match NaiveTime::parse_from_str(time.trim(), "%H:%M") {
        Ok(parsed) => values.push(("time".into(), format!("{:02}:{:02}", parsed.hour(), parsed.minute()))),
        Err(_) => {
            errors.push("备份时间请按「时:分」填写，如 02:00".to_string());
            values.push(("time".into(), DEFAULT_TIME.into()));
        }
    }
    for (key, name, (low, high)) in [("retention_days", "备份保留天数", RETENTION_RANGE), ("archive_retention_days", "摆渡包归档保留天数", ARCHIVE_RETENTION_RANGE)] {
        match get(key).trim().parse::<i64>() {
            Ok(days) if (low..=high).contains(&days) => values.push((key.into(), days.to_string())),
            _ => {
                errors.push(format!("{name}请填 {low}–{high} 之间的整数"));
                values.push((key.into(), setting_default(key).into()));
            }
        }
    }
    let backup_dir: String = get("backup_dir").trim().chars().take(BACKUP_DIR_MAX_CHARS).collect();
    if !backup_dir.is_empty() && !Path::new(&backup_dir).is_absolute() {
        errors.push("备份目录请填完整路径（如 /backup/main 或 /var/backups/equip），留空用默认目录".to_string());
    }
    values.push(("backup_dir".into(), backup_dir));
    (values, errors)
}

/// 保存设置并立即生效（备份进程每一轮都重读设置）。返回「改前 → 改后」说明（写操作留痕用）。
/// 改了时间或周期后，把「最近已处理的定时时刻」设为新设置下最近的一个过去时刻——下一次备份落在将来的那个时刻，
/// 不会因为把时间改到今天已经过去的钟点而马上补跑一次。
pub fn save_settings(ops: &Connection, config: &MainConfig, values: &[(String, String)], actor: &str) -> anyhow::Result<String> {
    let before = load_settings(ops, config)?;
    let stamp = now_text();
    let mut changes = Vec::new();
    for (key, value) in values {
        let old: String = ops
            .query_row("SELECT value FROM backup_settings WHERE key=?", [key], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| setting_default(key).to_string());
        if old != *value {
            changes.push(format!("{key}: {} → {}", if old.is_empty() { "（默认）" } else { &old }, if value.is_empty() { "（默认）" } else { value }));
            ops.execute(
                "INSERT INTO backup_settings(key, value, updated_by, updated_at) VALUES (?,?,?,?) \
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                params![key, value, actor, stamp],
            )?;
        }
    }
    let after = load_settings(ops, config)?;
    if (before.frequency.as_str(), before.weekday, before.time_text.as_str(), before.enabled) != (after.frequency.as_str(), after.weekday, after.time_text.as_str(), after.enabled) {
        set_state(ops, STATE_LAST_SLOT, &moment_text(&latest_slot(&after, &factory_now())))?;
    }
    Ok(if changes.is_empty() { "（无改动）".into() } else { changes.join("；") })
}

fn get_state(ops: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    ops.query_row("SELECT value FROM backup_settings WHERE key=?", [key], |r| r.get(0)).optional()
}

fn set_state(ops: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    ops.execute(
        "INSERT INTO backup_settings(key, value, updated_at) VALUES (?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
        params![key, value, now_text()],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 定时（厂区时区，显式；不依赖本机时区）
// ---------------------------------------------------------------------------------------------

/// 按设置，不晚于 now 的最近一个定时时刻。每周模式按所选星期几。
pub fn latest_slot(settings: &BackupSettings, now: &FactoryTime) -> FactoryTime {
    let clock = NaiveTime::from_hms_opt(settings.hour.min(23), settings.minute.min(59), 0).unwrap_or_default();
    let mut slot = at(now.date_naive(), clock);
    if settings.frequency == FREQUENCY_WEEKLY {
        let today = chrono::Datelike::weekday(&now.date_naive()).num_days_from_monday() as i64;
        slot -= Duration::days((today - settings.weekday as i64).rem_euclid(7));
        if slot > *now {
            slot -= Duration::days(7);
        }
    } else if slot > *now {
        slot -= Duration::days(1);
    }
    slot
}

/// 下一次定时备份的时刻（页面显示「下次备份」用）。
pub fn next_slot(settings: &BackupSettings, now: &FactoryTime) -> FactoryTime {
    latest_slot(settings, now) + Duration::days(if settings.frequency == FREQUENCY_WEEKLY { 7 } else { 1 })
}

/// 该不该做定时备份：返回到点的定时时刻，没到点返回 None。
/// 比较「最近一个定时时刻」与「已处理过的最近时刻」：备份进程在定时时刻停着没跑（如停机维护），恢复运行后补做一次
/// （只补一次，不把错过的几天都补一遍）。第一次运行时只记下当前时刻、不立即备份。
pub fn due_slot(ops: &Connection, settings: &BackupSettings, now: &FactoryTime) -> rusqlite::Result<Option<FactoryTime>> {
    if !settings.enabled {
        return Ok(None);
    }
    let slot = latest_slot(settings, now);
    match get_state(ops, STATE_LAST_SLOT)?.as_deref().and_then(parse_moment) {
        None => {
            set_state(ops, STATE_LAST_SLOT, &moment_text(&slot))?;
            Ok(None)
        }
        Some(handled) => Ok((slot > handled).then_some(slot)),
    }
}

/// 记一次备份进程心跳（页面据此显示「备份服务运行中/未在运行」，#19 范围：备份页明示备份服务状态）。
pub fn heartbeat(ops: &Connection) -> rusqlite::Result<()> {
    set_state(ops, STATE_HEARTBEAT, &chrono::Utc::now().to_rfc3339())
}

/// 备份服务状态：(是否在运行, 说明)。
pub fn service_status(ops: &Connection) -> rusqlite::Result<(bool, String)> {
    let Some(beat) = get_state(ops, STATE_HEARTBEAT)?.and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok()) else {
        return Ok((false, "备份服务从未运行过：请确认部署里启动了备份进程（equip-inspection main backup-worker）".into()));
    };
    let seconds = (chrono::Utc::now() - beat.with_timezone(&chrono::Utc)).num_seconds();
    let when = moment_text(&ei_core::calendar::to_factory(&beat)).chars().take(19).collect::<String>().replace('T', " ");
    if seconds <= HEARTBEAT_STALE_SECONDS {
        Ok((true, format!("备份服务运行中（最近心跳 {when}，{seconds} 秒前）")))
    } else {
        Ok((false, format!("备份服务未在运行：最近心跳 {when}（{} 分钟前）。定时备份与页面请求都不会执行，请检查备份进程", seconds / 60)))
    }
}

// ---------------------------------------------------------------------------------------------
// 哈希与文件
// ---------------------------------------------------------------------------------------------

/// 文件的 SHA-256（分块读，大文件不一次读进内存）。
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_CHUNK_BYTES];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

/// 文件的 SHA-256：大小与修改时间都没变就用缓存，否则重算并更新缓存。返回 (sha256, 大小)。
pub fn cached_sha256(ops: &Connection, path: &Path) -> anyhow::Result<(String, u64)> {
    let metadata = std::fs::metadata(path)?;
    let key = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()).display().to_string();
    let (size, mtime) = (metadata.len(), mtime_ns(&metadata));
    let cached: Option<(i64, i64, String)> =
        ops.query_row("SELECT size, mtime_ns, sha256 FROM file_hash_cache WHERE path=?", [&key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    if let Some((cached_size, cached_mtime, sha)) = cached {
        if cached_size as u64 == size && cached_mtime == mtime {
            return Ok((sha, size));
        }
    }
    let sha = file_sha256(path)?;
    ops.execute(
        "INSERT INTO file_hash_cache(path, size, mtime_ns, sha256) VALUES (?,?,?,?) ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime_ns=excluded.mtime_ns, sha256=excluded.sha256",
        params![key, size as i64, mtime, sha],
    )?;
    Ok((sha, size))
}

/// 删除文件或目录树；原图归档文件是只读的（#2），Windows 上要先去掉只读才删得掉。
pub fn remove_path(path: &Path) -> std::io::Result<()> {
    fn make_writable(path: &Path) {
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            let mut permissions = metadata.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
    if path.is_dir() {
        for entry in walk_files(path) {
            make_writable(&entry.1);
        }
        std::fs::remove_dir_all(path)
    } else if std::fs::symlink_metadata(path).is_ok() {
        make_writable(path);
        std::fs::remove_file(path)
    } else {
        Ok(())
    }
}

/// 目录下全部文件：(相对路径（/ 分隔）, 完整路径)，按相对路径排序。目录不存在返回空。
pub fn walk_files(base: &Path) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let mut stack = vec![base.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(relative) = path.strip_prefix(base) {
                let relative = relative.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect::<Vec<_>>().join("/");
                found.push((relative, path));
            }
        }
    }
    found.sort();
    found
}

/// 库文件的 SQLite 完整性检查：有问题返回说明。
fn database_integrity_problem(path: &Path) -> Option<String> {
    let connection = match Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(c) => c,
        Err(error) => return Some(format!("{} 打不开：{error}", file_name(path))),
    };
    match connection.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)) {
        Ok(text) if text == "ok" => None,
        Ok(text) => Some(format!("{} 完整性检查不通过：{text}", file_name(path))),
        Err(error) => Some(format!("{} 完整性检查出错：{error}", file_name(path))),
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// 读备份说明。
pub fn read_manifest(directory: &Path) -> anyhow::Result<Value> {
    let text = std::fs::read_to_string(directory.join(MANIFEST_FILE))?;
    Ok(serde_json::from_str(&text)?)
}

/// 照片等文件清单的一行。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TreeEntry {
    /// 所属目录（photos）
    pub tree: String,
    /// 相对路径（/ 分隔）
    pub path: String,
    /// 大小
    pub size: u64,
    /// SHA-256
    pub sha256: String,
}

/// 读备份点的照片等文件清单（files.jsonl.gz）。
pub fn read_tree_entries(directory: &Path) -> anyhow::Result<Vec<TreeEntry>> {
    let file = std::fs::File::open(directory.join(TREE_LIST_FILE))?;
    let reader = std::io::BufReader::new(flate2::read::GzDecoder::new(file));
    let mut entries = Vec::new();
    for line in reader.lines() {
        let line = line?;
        if !line.trim().is_empty() {
            entries.push(serde_json::from_str(&line)?);
        }
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------------------------
// 生成备份点
// ---------------------------------------------------------------------------------------------

/// 备份编号：开始时刻 + 触发方式；同一秒内已有同名（清单里或备份目录里）就加序号。
fn new_backup_id(ops: &Connection, location: &Path, trigger: &str) -> rusqlite::Result<String> {
    let stamp = factory_now().format("%Y%m%d-%H%M%S").to_string();
    let mut backup_id = format!("{stamp}-{trigger}");
    let mut serial = 1;
    loop {
        let listed: bool = ops.query_row("SELECT EXISTS(SELECT 1 FROM backup_runs WHERE id=?)", [&backup_id], |r| r.get(0))?;
        let on_disk = snapshot_dir(location, &backup_id).exists() || location.join(SNAPSHOTS_DIR).join(format!("{backup_id}{PARTIAL_SUFFIX}")).exists();
        if !listed && !on_disk {
            return Ok(backup_id);
        }
        serial += 1;
        backup_id = format!("{stamp}-{trigger}-{serial}");
    }
}

/// 给 SQLite 库取一致单文件快照（#29③：主系统生产已迁 PostgreSQL 走 REPEATABLE READ COPY 快照不挡写，
/// 此处保留给历史 SQLite 路径：改用 `VACUUM INTO` 取单次 WAL 读快照，写入期间不会像 `sqlite3_backup` 分步拷贝那样反复重启，且产物直接是自包含单文件）。
fn snapshot_database(source: &Path, target: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(source.is_file(), "找不到数据库文件 {}", source.display());
    if target.exists() {
        let _ = std::fs::remove_file(target);
    }
    let connection = ei_core::db::open(source)?;
    connection.execute("VACUUM INTO ?1", params![target.to_string_lossy().as_ref()])?;
    Ok(())
}

/// 把一个文件的内容存进内容区（按 SHA-256 存放）。已存在返回 0，新复制返回字节数。
/// 先复制到临时名、重算 SHA-256 与源一致才改名到位——复制中途出错或源文件被改写，不会留下内容不符的对象。
fn store_object(location: &Path, source: &Path, sha256: &str, size: u64) -> anyhow::Result<u64> {
    let target = object_path(location, sha256);
    if std::fs::metadata(&target).is_ok_and(|m| m.is_file() && m.len() == size) {
        return Ok(0);
    }
    std::fs::create_dir_all(target.parent().expect("内容区路径有上级目录"))?;
    let temporary = target.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::copy(source, &temporary)?;
    if file_sha256(&temporary)? != sha256 {
        let _ = remove_path(&temporary);
        anyhow::bail!("复制 {} 后校验和与源文件不符（源文件可能正被改写），本次备份作废", source.display());
    }
    std::fs::rename(&temporary, &target)?;
    Ok(size)
}

/// 照片等文件增量同步进内容区，并写出本备份点的文件清单。返回 (文件数, 总字节, 新写入字节)。
fn sync_trees(ops: &Connection, config: &MainConfig, location: &Path, work_dir: &Path) -> anyhow::Result<(u64, u64, u64)> {
    let (mut count, mut total, mut new) = (0u64, 0u64, 0u64);
    let file = std::fs::File::create(work_dir.join(TREE_LIST_FILE))?;
    let mut listing = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    for (tree, base, _) in file_trees(config) {
        for (index, (relative, full)) in walk_files(&base).into_iter().enumerate() {
            if index % 200 == 0 {
                heartbeat(ops)?; // 大照片库备份一轮可能很久：过程中也报心跳，页面不误报「未在运行」
            }
            let (sha, size) = match cached_sha256(ops, &full) {
                Ok(found) => found,
                Err(_) if !full.exists() => continue, // 备份途中被到期轮换删掉的文件：备份点里不含它
                Err(error) => return Err(error),
            };
            new += match store_object(location, &full, &sha, size) {
                Ok(written) => written,
                Err(_) if !full.exists() => continue, // 算完校验和、复制之前恰被到期轮换删掉：同样不含它
                Err(error) => return Err(error),
            };
            let entry = TreeEntry { tree: tree.to_string(), path: relative, size, sha256: sha };
            writeln!(listing, "{}", serde_json::to_string(&entry)?)?;
            count += 1;
            total += size;
        }
    }
    listing.finish()?;
    Ok((count, total, new))
}

fn snapshot_file_entry(work_dir: &Path, relative: &str, role: &str) -> anyhow::Result<Value> {
    let path = relative.split('/').fold(work_dir.to_path_buf(), |p, part| p.join(part));
    Ok(json!({"name": relative, "role": role, "size": std::fs::metadata(&path)?.len(), "sha256": file_sha256(&path)?}))
}

/// 校验一个备份点，返回问题清单（空 = 通过）：manifest 里每个快照文件的大小与 SHA-256、两个库的 SQLite 完整性、
/// 照片等文件在内容区里都在且大小对；full=true 时照片也逐个重算 SHA-256。
pub fn verify_snapshot(directory: &Path, location: &Path, full: bool) -> Vec<String> {
    let manifest = match read_manifest(directory) {
        Ok(m) => m,
        Err(error) => return vec![format!("备份说明 {MANIFEST_FILE} 读不出：{error}")],
    };
    let mut problems = Vec::new();
    for entry in manifest["files"].as_array().cloned().unwrap_or_default() {
        let name = entry["name"].as_str().unwrap_or_default();
        let path = name.split('/').fold(directory.to_path_buf(), |p, part| p.join(part));
        let size = entry["size"].as_u64().unwrap_or(u64::MAX);
        let sha = entry["sha256"].as_str().unwrap_or_default();
        if !path.is_file() {
            problems.push(format!("缺文件 {name}"));
        } else if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) != size || file_sha256(&path).ok().as_deref() != Some(sha) {
            problems.push(format!("{name} 校验和不符"));
        } else if name.ends_with(".db") {
            if let Some(problem) = database_integrity_problem(&path) {
                problems.push(problem);
            }
        }
    }
    if !problems.is_empty() {
        return problems;
    }
    let entries = match read_tree_entries(directory) {
        Ok(entries) => entries,
        Err(error) => return vec![format!("照片等文件清单读不出：{error}")],
    };
    let (mut missing, mut damaged) = (0, 0);
    for entry in entries {
        let target = object_path(location, &entry.sha256);
        match std::fs::metadata(&target) {
            Ok(m) if m.is_file() && m.len() == entry.size => {
                if full && file_sha256(&target).ok().as_deref() != Some(entry.sha256.as_str()) {
                    damaged += 1;
                }
            }
            _ => missing += 1,
        }
    }
    if missing > 0 {
        problems.push(format!("照片等文件缺失或大小不符 {missing} 个"));
    }
    if damaged > 0 {
        problems.push(format!("照片等文件内容校验和不符 {damaged} 个"));
    }
    problems
}

/// 写一条主系统内通知（通知清单页可见）。handled_note 给了就直接记为已处理——备份成功也进通知清单（#7 第 3 条），
/// 但不该天天在首页挂一条「待处理」。主库本身坏了时通知写不进，调用方的留痕里已有，这里只记日志。
pub fn notify_main(config: &MainConfig, kind: &str, title: &str, detail: &str, dedupe_key: &str, handled_note: Option<&str>) {
    let outcome = (|| -> anyhow::Result<()> {
        let connection = crate::store::open_main(config)?;
        crate::store::notify(&connection, kind, title, detail, None, None, Some(dedupe_key))?;
        if let Some(note) = handled_note {
            connection.execute(
                "UPDATE notifications SET handled_by='系统', handled_at=?, handle_note=? WHERE dedupe_key=? AND handled_at IS NULL",
                params![now_text(), note, dedupe_key],
            )?;
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        tracing::warn!("[备份] 通知写不进主库：{error:#}");
    }
}

/// 一次备份的结果。
#[derive(Debug, Clone)]
pub struct BackupOutcome {
    /// 是否成功
    pub ok: bool,
    /// 备份编号
    pub backup_id: String,
    /// 说明（成功摘要或失败原因）
    pub summary: String,
}

/// 生成一个备份点。失败不返回错误（原因记进清单并发通知），调用方看 ok。
/// 步骤：两个库取一致快照 → 复制系统配置 → 照片等文件增量同步 → 写 manifest（含每个文件的校验和）→ 立即校验 →
/// 校验通过才把目录从「.partial」改名为正式备份点 → 清理过期备份（prune）。protect：清理时不许删的备份编号。
/// 只由备份进程（或命令行）调用；同一时刻只会有一个备份在跑（备份车道只有一个执行者）。
pub fn create_backup(config: &MainConfig, trigger: &str, actor: &str, prune: bool, protect: &[String]) -> anyhow::Result<BackupOutcome> {
    let ops = open_ops(config)?;
    let settings = load_settings(&ops, config)?;
    let location = settings.backup_dir.clone();
    let started_epoch = epoch_now();
    let started_at = now_text();
    let backup_id = new_backup_id(&ops, &location, trigger)?;
    ops.execute(
        "INSERT INTO backup_runs(id, trigger, requested_by, started_at, started_epoch, state, location) VALUES (?,?,?,?,?,?,?)",
        params![backup_id, trigger, actor, started_at, started_epoch, RUN_RUNNING, location.display().to_string()],
    )?;
    let final_dir = snapshot_dir(&location, &backup_id);
    let work_dir = location.join(SNAPSHOTS_DIR).join(format!("{backup_id}{PARTIAL_SUFFIX}"));
    let produced = (|| -> anyhow::Result<(u64, u64, u64, u64)> {
        // 备份目录不存在会一并建好并收紧为 0700（#31 第 6 条）；没权限/没挂载则在这里失败并记清单、发通知
        ei_core::security::ensure_private_dir(&location).with_context(|| format!("建备份目录 {}", location.display()))?;
        ei_core::security::ensure_private_dir(&location.join(SNAPSHOTS_DIR))?;
        ei_core::security::ensure_private_dir(&work_dir).with_context(|| format!("建备份目录 {}", work_dir.display()))?;
        let mut files = Vec::new();
        for (name, role, source) in database_sources(config) {
            snapshot_database(&source, &work_dir.join(name)).with_context(|| format!("给{role}取快照"))?;
            files.push(snapshot_file_entry(&work_dir, name, role)?);
        }
        ei_core::security::ensure_private_dir(&work_dir.join(CONFIG_DIR))?;
        for (name, role, source) in config_sources(config) {
            if source.is_file() {
                std::fs::copy(&source, work_dir.join(CONFIG_DIR).join(name))?;
                files.push(snapshot_file_entry(&work_dir, &format!("{CONFIG_DIR}/{name}"), role)?);
            }
        }
        let settings_json = json!({
            "enabled": settings.enabled, "frequency": settings.frequency, "weekday": settings.weekday, "time": settings.time_text,
            "retention_days": settings.retention_days, "archive_retention_days": settings.archive_retention_days,
            "backup_dir": settings.configured_dir,
        });
        std::fs::write(work_dir.join(CONFIG_DIR).join("backup_settings.json"), serde_json::to_string_pretty(&settings_json)?)?;
        files.push(snapshot_file_entry(&work_dir, &format!("{CONFIG_DIR}/backup_settings.json"), "备份设置")?);
        let (file_count, tree_bytes, new_bytes) = sync_trees(&ops, config, &location, &work_dir)?;
        files.push(snapshot_file_entry(&work_dir, TREE_LIST_FILE, "照片等文件清单")?);
        let snapshot_bytes: u64 = files.iter().map(|f| f["size"].as_u64().unwrap_or(0)).sum();
        let trees: serde_json::Map<String, Value> = file_trees(config).into_iter().map(|(tree, _, mode)| (tree.to_string(), json!({"restore": mode}))).collect();
        let manifest = json!({
            "format": MANIFEST_FORMAT, "backup_id": backup_id, "trigger": trigger, "trigger_name": trigger_name(trigger),
            "requested_by": actor, "started_at": started_at, "started_epoch": started_epoch, "finished_at": now_text(),
            "files": files, "trees": trees, "file_count": file_count, "total_bytes": snapshot_bytes + tree_bytes,
        });
        std::fs::write(work_dir.join(MANIFEST_FILE), serde_json::to_string_pretty(&manifest)?)?;
        let problems = verify_snapshot(&work_dir, &location, false);
        anyhow::ensure!(problems.is_empty(), "生成后校验不通过：{}", problems.join("；"));
        std::fs::rename(&work_dir, &final_dir)?;
        Ok((file_count, snapshot_bytes + tree_bytes, snapshot_bytes + new_bytes, snapshot_bytes))
    })();
    match produced {
        Err(error) => {
            let reason = format!("{error:#}");
            let _ = remove_path(&work_dir);
            ops.execute(
                "UPDATE backup_runs SET state=?, finished_at=?, detail=? WHERE id=?",
                params![RUN_FAILED, now_text(), reason.chars().take(1000).collect::<String>(), backup_id],
            )?;
            tracing::warn!("[备份] {backup_id} 失败：{reason}");
            notify_main(
                config,
                NOTICE_BACKUP_FAILED,
                &format!("{}备份失败", trigger_name(trigger)),
                &format!("备份 {backup_id}（落点 {}）失败：{reason}。请检查备份目录是否可写、磁盘空间是否足够。", location.display()),
                &format!("备份:{backup_id}"),
                None,
            );
            Ok(BackupOutcome { ok: false, backup_id, summary: reason })
        }
        Ok((file_count, total, new, _)) => {
            ops.execute(
                "UPDATE backup_runs SET state=?, finished_at=?, total_bytes=?, new_bytes=?, file_count=?, verify_state=?, verified_at=?, verify_detail=? WHERE id=?",
                params![
                    RUN_OK,
                    now_text(),
                    total as i64,
                    new as i64,
                    file_count as i64,
                    VERIFY_PASSED,
                    now_text(),
                    "生成后自动校验通过（快照文件校验和、库完整性、照片等文件齐全）",
                    backup_id
                ],
            )?;
            let summary = format!(
                "备份 {backup_id} 完成：共 {}，本次新写入 {}，照片等文件 {file_count} 个，落点 {}，生成后校验通过。",
                format_bytes(Some(total as i64)),
                format_bytes(Some(new as i64)),
                location.display()
            );
            tracing::info!("[备份] {summary}");
            notify_main(config, NOTICE_BACKUP_OK, &format!("{}备份成功", trigger_name(trigger)), &summary, &format!("备份:{backup_id}"), Some("备份成功，无需处理"));
            if prune {
                prune_expired(config, &settings, protect)?;
            }
            Ok(BackupOutcome { ok: true, backup_id, summary })
        }
    }
}

/// 现在的 Unix 秒（带小数）。
pub fn epoch_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// 清单里的一个备份点。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupRun {
    /// 备份编号
    pub id: String,
    /// 触发方式
    pub trigger: String,
    /// 触发方式中文
    pub trigger_name: &'static str,
    /// 操作人
    pub requested_by: Option<String>,
    /// 开始
    pub started_at: String,
    /// 结束
    pub finished_at: Option<String>,
    /// 开始（Unix 秒）
    pub started_epoch: f64,
    /// 状态
    pub state: String,
    /// 状态中文
    pub state_name: &'static str,
    /// 落点
    pub location: String,
    /// 完整恢复所需数据量
    pub total_text: String,
    /// 本次新写入
    pub new_text: String,
    /// 照片等文件个数
    pub file_count: Option<i64>,
    /// 校验状态
    pub verify_state: Option<String>,
    /// 校验说明
    pub verify_detail: Option<String>,
    /// 补充说明/失败原因
    pub detail: Option<String>,
}

const RUN_COLUMNS: &str = "id, trigger, requested_by, started_at, finished_at, started_epoch, state, COALESCE(location,''), total_bytes, new_bytes, file_count, verify_state, verify_detail, detail";

fn run_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BackupRun> {
    let trigger: String = row.get(1)?;
    let state: String = row.get(6)?;
    Ok(BackupRun {
        id: row.get(0)?,
        trigger_name: trigger_name(&trigger),
        trigger,
        requested_by: row.get(2)?,
        started_at: row.get(3)?,
        finished_at: row.get(4)?,
        started_epoch: row.get(5)?,
        state_name: run_state_name(&state),
        state,
        location: row.get(7)?,
        total_text: format_bytes(row.get(8)?),
        new_text: format_bytes(row.get(9)?),
        file_count: row.get(10)?,
        verify_state: row.get(11)?,
        verify_detail: row.get(12)?,
        detail: row.get(13)?,
    })
}

/// 清单里的备份点（不含已过期清理的），新的在前。
pub fn list_runs(ops: &Connection, limit: i64) -> rusqlite::Result<Vec<BackupRun>> {
    let mut statement = ops.prepare(&format!("SELECT {RUN_COLUMNS} FROM backup_runs WHERE state!=? ORDER BY started_epoch DESC LIMIT ?"))?;
    let rows = statement.query_map(params![RUN_DELETED, limit], run_from_row)?;
    rows.collect()
}

/// 按编号取备份点。
pub fn find_run(ops: &Connection, backup_id: &str) -> rusqlite::Result<Option<BackupRun>> {
    ops.query_row(&format!("SELECT {RUN_COLUMNS} FROM backup_runs WHERE id=?"), [backup_id], run_from_row).optional()
}

/// 校验清单里的一个备份点并记下结果，返回问题清单（空 = 通过）。
pub fn verify_backup(config: &MainConfig, backup_id: &str, full: bool) -> anyhow::Result<Vec<String>> {
    let ops = open_ops(config)?;
    let Some(run) = find_run(&ops, backup_id)?.filter(|r| r.state == RUN_OK || r.state == RUN_MISSING) else {
        return Ok(vec![format!("备份 {backup_id} 不在可用备份清单里")]);
    };
    let location = PathBuf::from(&run.location);
    let directory = snapshot_dir(&location, backup_id);
    let problems = if directory.is_dir() { verify_snapshot(&directory, &location, full) } else { vec![format!("备份点目录 {} 已不在", directory.display())] };
    let what = if full { "完整校验（照片逐个重算校验和）" } else { "校验" };
    let detail = if problems.is_empty() { format!("{what}通过") } else { format!("{what}不通过：{}", problems.join("；")) };
    ops.execute(
        "UPDATE backup_runs SET verify_state=?, verified_at=?, verify_detail=? WHERE id=?",
        params![if problems.is_empty() { VERIFY_PASSED } else { VERIFY_FAILED }, now_text(), detail, backup_id],
    )?;
    Ok(problems)
}

/// 让备份清单与备份目录一致：目录里有、清单里没有的备份点补进清单（如新机器挂上已有的备份存储）；
/// 清单里有、目录已不在的标「目录已不在」（目录回来了再标回成功）。返回补进清单的个数。
pub fn sync_catalog(config: &MainConfig, location: Option<&Path>) -> anyhow::Result<usize> {
    let ops = open_ops(config)?;
    let location = match location {
        Some(dir) => dir.to_path_buf(),
        None => load_settings(&ops, config)?.backup_dir,
    };
    let mut added = 0;
    if let Ok(entries) = std::fs::read_dir(location.join(SNAPSHOTS_DIR)) {
        let mut names: Vec<String> = entries.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        for name in names {
            let directory = location.join(SNAPSHOTS_DIR).join(&name);
            if name.ends_with(PARTIAL_SUFFIX) || !directory.join(MANIFEST_FILE).is_file() {
                continue;
            }
            let listed: bool = ops.query_row("SELECT EXISTS(SELECT 1 FROM backup_runs WHERE id=?)", [&name], |r| r.get(0))?;
            if listed {
                continue;
            }
            let Ok(manifest) = read_manifest(&directory) else { continue };
            ops.execute(
                "INSERT INTO backup_runs(id, trigger, requested_by, started_at, finished_at, started_epoch, state, location, total_bytes, file_count, verify_state, detail) \
                 VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    name,
                    manifest["trigger"].as_str().unwrap_or(TRIGGER_MANUAL),
                    manifest["requested_by"].as_str(),
                    manifest["started_at"].as_str().unwrap_or_default(),
                    manifest["finished_at"].as_str(),
                    manifest["started_epoch"].as_f64().unwrap_or(0.0),
                    RUN_OK,
                    location.display().to_string(),
                    manifest["total_bytes"].as_i64(),
                    manifest["file_count"].as_i64(),
                    VERIFY_UNCHECKED,
                    "在备份目录中发现（不是本机生成的清单记录）"
                ],
            )?;
            added += 1;
        }
    }
    let runs: Vec<(String, String, String)> = {
        let mut statement = ops.prepare("SELECT id, COALESCE(location,''), state FROM backup_runs WHERE state IN (?,?)")?;
        let rows = statement.query_map(params![RUN_OK, RUN_MISSING], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, run_location, state) in runs {
        let present = snapshot_dir(Path::new(&run_location), &id).is_dir();
        if state == RUN_OK && !present {
            ops.execute("UPDATE backup_runs SET state=? WHERE id=?", params![RUN_MISSING, id])?;
        } else if state == RUN_MISSING && present {
            ops.execute("UPDATE backup_runs SET state=? WHERE id=?", params![RUN_OK, id])?;
        }
    }
    Ok(added)
}

/// 删除过期备份点（保留最近 retention_days 天；最新一份成功的永不删除），再删掉不再被引用的照片等文件内容。
/// 只清理当前备份目录；被引用的判定扫描目录里现存的全部备份点（不只看清单），清单之外的备份点引用的内容也不会被误删。
pub fn prune_expired(config: &MainConfig, settings: &BackupSettings, protect: &[String]) -> anyhow::Result<Vec<String>> {
    let location = settings.backup_dir.clone();
    let cutoff = epoch_now() - settings.retention_days as f64 * 86400.0;
    let ops = open_ops(config)?;
    let runs: Vec<(String, f64, String)> = {
        let mut statement = ops.prepare("SELECT id, started_epoch, state FROM backup_runs WHERE state IN (?,?) AND location=? ORDER BY started_epoch DESC")?;
        let rows = statement.query_map(params![RUN_OK, RUN_UNUSABLE, location.display().to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    // 永远留着最新一份能恢复的；不能恢复的（旧签名）也按天数到期，不永远占着备份盘
    let newest = runs.iter().find(|r| r.2 == RUN_OK).map(|r| r.0.clone());
    let mut removed = Vec::new();
    for (id, epoch, _) in &runs {
        if *epoch < cutoff && Some(id) != newest.as_ref() && !protect.contains(id) {
            remove_path(&snapshot_dir(&location, id))?;
            ops.execute(
                "UPDATE backup_runs SET state=?, detail=? WHERE id=?",
                params![RUN_DELETED, format!("超过保留期 {} 天，{} 自动清理", settings.retention_days, now_text().chars().take(16).collect::<String>().replace('T', " ")), id],
            )?;
            removed.push(id.clone());
        }
    }
    let Ok(entries) = std::fs::read_dir(location.join(SNAPSHOTS_DIR)) else { return Ok(removed) };
    let mut referenced = HashSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(PARTIAL_SUFFIX) {
            let _ = remove_path(&entry.path()); // 中断留下的半截备份点（备份车道只有一个执行者，此刻不会有正在生成的）
            continue;
        }
        match read_tree_entries(&entry.path()) {
            Ok(list) => referenced.extend(list.into_iter().map(|e| e.sha256)),
            Err(_) => return Ok(removed), // 有备份点的清单读不出：宁可不清理内容区，也不能误删别的备份点还要用的照片
        }
    }
    for (_, full) in walk_files(&location.join(OBJECTS_DIR)) {
        if !referenced.contains(&file_name(&full)) {
            let _ = remove_path(&full);
        }
    }
    if !removed.is_empty() {
        tracing::info!("[备份] 清理过期备份点 {} 个：{}", removed.len(), removed.join("、"));
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------------------------
// 页面请求与备份进程执行
// ---------------------------------------------------------------------------------------------

/// 登记一个页面请求（立即备份 / 恢复 / 完整校验），返回说明；不受理时返回 Err(原因)。
/// 已有排队或执行中的恢复时，不再受理任何请求；恢复须等其他请求做完；同类请求在排队/执行中也不重复登记（防连点）。
pub fn submit_request(ops: &Connection, action: &str, actor: &str, backup_id: Option<&str>) -> anyhow::Result<Result<String, String>> {
    let busy: Vec<(String, Option<String>)> = {
        let mut statement = ops.prepare("SELECT action, backup_id FROM backup_requests WHERE state IN (?,?) ORDER BY id")?;
        let rows = statement.query_map(params![REQUEST_PENDING, REQUEST_RUNNING], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    if busy.iter().any(|(a, _)| a == ACTION_RESTORE) {
        return Ok(Err("正在恢复数据，请等恢复完成后再操作".into()));
    }
    if action == ACTION_RESTORE && !busy.is_empty() {
        return Ok(Err("还有备份/校验在排队或执行中，请等它完成后再恢复".into()));
    }
    if busy.iter().any(|(a, id)| a == action && id.as_deref() == backup_id) {
        return Ok(Err(format!("已有一个「{}」在排队或执行中，不用重复点", action_name(action))));
    }
    ops.execute(
        "INSERT INTO backup_requests(action, backup_id, requested_by, requested_at) VALUES (?,?,?,?)",
        params![action, backup_id, actor, now_text()],
    )?;
    Ok(Ok(format!("已提交「{}」，备份服务几秒内开始执行，本页会自动刷新显示进度与结果", action_name(action))))
}

fn finish_request(config: &MainConfig, request_id: i64, ok: bool, result: &str) -> anyhow::Result<()> {
    let ops = open_ops(config)?;
    ops.execute(
        "UPDATE backup_requests SET state=?, finished_at=?, result=? WHERE id=?",
        params![if ok { REQUEST_DONE } else { REQUEST_FAILED }, now_text(), result.chars().take(2000).collect::<String>(), request_id],
    )?;
    Ok(())
}

/// 执行最早的一个排队请求，返回是否执行了。由备份进程调用。
pub fn run_pending_request(config: &MainConfig) -> anyhow::Result<bool> {
    let ops = open_ops(config)?;
    let request: Option<(i64, String, Option<String>, String)> = ops
        .query_row(
            "SELECT id, action, backup_id, requested_by FROM backup_requests WHERE state=? ORDER BY id LIMIT 1",
            [REQUEST_PENDING],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((request_id, action, backup_id, actor)) = request else { return Ok(false) };
    ops.execute("UPDATE backup_requests SET state=?, started_at=? WHERE id=?", params![REQUEST_RUNNING, now_text(), request_id])?;
    drop(ops);
    let outcome: anyhow::Result<(bool, String)> = (|| match action.as_str() {
        ACTION_BACKUP => {
            let outcome = create_backup(config, TRIGGER_MANUAL, &actor, true, &[])?;
            Ok((outcome.ok, outcome.summary))
        }
        ACTION_VERIFY => {
            let problems = verify_backup(config, backup_id.as_deref().unwrap_or_default(), true)?;
            Ok((problems.is_empty(), if problems.is_empty() { "完整校验通过".into() } else { format!("完整校验不通过：{}", problems.join("；")) }))
        }
        _ => {
            let outcome = crate::restore::restore_backup(config, backup_id.as_deref().unwrap_or_default(), &actor, Some(request_id))?;
            Ok((outcome.ok, outcome.summary))
        }
    })();
    let (ok, detail) = outcome.unwrap_or_else(|error| (false, format!("{error:#}")));
    finish_request(config, request_id, ok, &detail)?;
    Ok(true)
}

/// 备份进程每轮调用：先执行页面请求，再核对清单与备份目录，再看定时备份是否到点，最后清理过期的已导入归档包。
pub fn run_backup_duties(config: &MainConfig) -> anyhow::Result<()> {
    heartbeat(&open_ops(config)?)?;
    if run_pending_request(config)? {
        return Ok(());
    }
    let ops = open_ops(config)?;
    let settings = load_settings(&ops, config)?;
    sync_catalog(config, Some(&settings.backup_dir))?; // 目录被挪走/新挂上已有备份时，页面上的状态随之更新
    crate::restore::purge_expired_archives(config, settings.archive_retention_days)?;
    let Some(slot) = due_slot(&ops, &settings, &factory_now())? else { return Ok(()) };
    set_state(&ops, STATE_LAST_SLOT, &moment_text(&slot))?; // 先记下：失败也不在同一时刻反复重试，等下一个时刻或手动
    drop(ops);
    create_backup(config, TRIGGER_SCHEDULED, SYSTEM_ACTOR, true, &[])?;
    Ok(())
}

/// 备份进程启动时调用：上次进程中断时停在「执行中」的请求与备份记为失败，清掉半截目录与恢复维护标记。
pub fn recover_interrupted(config: &MainConfig) -> anyhow::Result<()> {
    let ops = open_ops(config)?;
    let running: Vec<(String, String)> = {
        let mut statement = ops.prepare("SELECT id, COALESCE(location,'') FROM backup_runs WHERE state=?")?;
        let rows = statement.query_map([RUN_RUNNING], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, location) in running {
        let _ = remove_path(&Path::new(&location).join(SNAPSHOTS_DIR).join(format!("{id}{PARTIAL_SUFFIX}")));
        ops.execute("UPDATE backup_runs SET state=?, finished_at=?, detail='备份进程中断，备份未完成' WHERE id=?", params![RUN_FAILED, now_text(), id])?;
    }
    ops.execute(
        "UPDATE backup_requests SET state=?, finished_at=?, result='备份进程中断，未执行完；如需要请重新提交' WHERE state=?",
        params![REQUEST_FAILED, now_text(), REQUEST_RUNNING],
    )?;
    ops.execute(
        "UPDATE restore_log SET state='failed', finished_at=?, detail=COALESCE(detail,'')||? WHERE state='running'",
        params![now_text(), "；备份进程中断，恢复未完成。可从清单里的「恢复前自动备份」恢复回恢复前的状态，或重新恢复"],
    )?;
    crate::restore::clear_maintenance_flag(config);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 页面数据
// ---------------------------------------------------------------------------------------------

/// 字节数的人读文字。
pub fn format_bytes(size: Option<i64>) -> String {
    let Some(size) = size else { return "—".into() };
    let mut value = size as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{value:.0} {unit}") } else { format!("{value:.1} {unit}") };
        }
        value /= 1024.0;
    }
    format!("{value:.1} GB")
}

/// 首页告警用：最近连续失败了几次（所有触发方式按时间倒序数，遇到成功为止）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct BackupAlert {
    /// 连续失败次数
    pub consecutive_failures: usize,
    /// 是否该告警（连续失败 ≥ CONSECUTIVE_FAILURE_ALERT）
    pub alert: bool,
    /// 最近一次失败原因
    pub last_failure: String,
    /// 最近一次成功的时刻
    pub last_success_at: Option<String>,
}

/// 计算首页告警状态。
pub fn alert_status(ops: &Connection) -> rusqlite::Result<BackupAlert> {
    let mut statement = ops.prepare(
        "SELECT state, started_at, COALESCE(detail,'') FROM backup_runs WHERE state IN (?,?,?,?) ORDER BY started_epoch DESC LIMIT 50",
    )?;
    let rows: Vec<(String, String, String)> =
        statement.query_map(params![RUN_OK, RUN_FAILED, RUN_DELETED, RUN_MISSING], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    let failures: Vec<&(String, String, String)> = rows.iter().take_while(|r| r.0 == RUN_FAILED).collect();
    Ok(BackupAlert {
        consecutive_failures: failures.len(),
        alert: failures.len() >= CONSECUTIVE_FAILURE_ALERT,
        last_failure: failures.first().map(|r| r.2.clone()).unwrap_or_default(),
        last_success_at: rows.iter().find(|r| r.0 != RUN_FAILED).map(|r| r.1.clone()),
    })
}

/// 某个目录所在盘的余量。
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiskRoom {
    /// 已用百分比（向上取整，99.2% 显示 100% 之前先告警）
    pub used_percent: i64,
    /// 剩余（人读文字）
    pub free_text: String,
}

/// 目录所在盘的余量；目录还没建时看它最近的上级目录。
fn disk_room(path: &Path) -> Option<DiskRoom> {
    let (total, available) = path.ancestors().find_map(|dir| dir.exists().then(|| ei_core::disk::space(dir)))??;
    (total > 0).then(|| DiskRoom { used_percent: ((total - available) as f64 * 100.0 / total as f64).ceil() as i64, free_text: format_bytes(Some(available as i64)) })
}

/// 备份进程随报到捎给网页的情况（工单 #66 ①）：首页显示余量与最近一份备份，页面顶部按 `alarms` 告警。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct BackupWatch {
    /// 首页「磁盘与备份」的几行：(名称, 现值)
    pub lines: Vec<(String, String)>,
    /// 要告警的整句
    pub alarms: Vec<String>,
}

/// 离上一份能恢复的备份超过「一个周期 + 这么多小时」就告警：到点那次没做成、第二天中午还没补上就该有人管了。
const OVERDUE_GRACE_HOURS: i64 = 12;
/// 定时备份关着时，最近一份能恢复的备份超过几天就告警。
const DISABLED_OVERDUE_DAYS: i64 = 7;

/// 备份是不是停了（纯计算）：`last_ok` 是最近一份能恢复的备份的开始时刻。只看结果不看原因——进程没起、
/// 盘没挂、定时关了、一直失败，最后都表现为「太久没有新的能恢复的备份」。
fn overdue_text(settings: &BackupSettings, last_ok: Option<&FactoryTime>, now: &FactoryTime) -> Option<String> {
    let Some(last) = last_ok else {
        return Some("还没有一份能恢复的备份，请管理员到「备份与恢复」页点「立即备份」".into());
    };
    let limit = match (settings.enabled, settings.frequency.as_str()) {
        (false, _) => Duration::days(DISABLED_OVERDUE_DAYS),
        (true, FREQUENCY_WEEKLY) => Duration::hours(7 * 24 + OVERDUE_GRACE_HOURS),
        (true, _) => Duration::hours(24 + OVERDUE_GRACE_HOURS),
    };
    let silent = *now - *last;
    if silent <= limit {
        return None;
    }
    let ago = if silent.num_hours() < 48 { format!("{} 小时", silent.num_hours()) } else { format!("{} 天", silent.num_days()) };
    let why = if settings.enabled { "定时备份没有按时做成，请管理员到「备份与恢复」页看原因" } else { "定时备份关着，请管理员到「备份与恢复」页打开或手动备份" };
    Some(format!("已 {ago}没有新的能恢复的备份（最近一份 {}）：{why}", last.format("%m-%d %H:%M")))
}

/// 备份进程自己看一遍：照片盘与备份盘余量、备份是不是停了。只读操作库和两次取盘余量，不碰主库；每次报到（半分钟）调一次。
pub fn watch(config: &MainConfig, now: &FactoryTime) -> anyhow::Result<BackupWatch> {
    let ops = open_ops(config)?;
    let settings = load_settings(&ops, config)?;
    let mut watch = BackupWatch::default();
    let limit = crate::api::disk_alert_percent();
    for (name, dir, effect) in [
        ("照片盘", config.data_dir.as_path(), "满了照片存不下、点检导不进来"),
        ("备份盘", settings.backup_dir.as_path(), "满了备份做不成"),
    ] {
        match disk_room(dir) {
            Some(room) => {
                watch.lines.push((name.into(), format!("已用 {}%，剩 {}", room.used_percent, room.free_text)));
                if room.used_percent as f64 >= limit {
                    watch.alarms.push(format!("{name}已用 {}%，只剩 {}：{effect}，请清理或扩盘", room.used_percent, room.free_text));
                }
            }
            None => watch.lines.push((name.into(), "取不到余量".into())),
        }
    }
    // 备过份而目录不见了：多半是备份盘没挂上，再备就会写到系统盘上
    let here = settings.backup_dir.display().to_string();
    let used_before: bool = ops.query_row("SELECT EXISTS(SELECT 1 FROM backup_runs WHERE location=? AND state IN (?,?,?))", params![here, RUN_OK, RUN_MISSING, RUN_UNUSABLE], |r| r.get(0))?;
    if used_before && !settings.backup_dir.join(SNAPSHOTS_DIR).is_dir() {
        watch.alarms.push("备份目录不见了，多半是备份盘没挂上：以前的备份现在都恢复不了，请到服务器上看备份盘".into());
    }
    let last_ok: Option<String> =
        ops.query_row("SELECT started_at FROM backup_runs WHERE state=? AND COALESCE(verify_state,'')!=? ORDER BY started_epoch DESC LIMIT 1", [RUN_OK, VERIFY_FAILED], |r| r.get(0)).optional()?;
    let last_ok = last_ok.as_deref().and_then(parse_moment);
    watch.lines.push(("最近一份能恢复的备份".into(), last_ok.as_ref().map_or_else(|| "还没有".into(), |at| at.format("%m-%d %H:%M").to_string())));
    watch.alarms.extend(overdue_text(&settings, last_ok.as_ref(), now));
    Ok(watch)
}

/// 最近的页面请求（页面显示进度与结果）。
pub fn list_requests(ops: &Connection, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut statement = ops.prepare(
        "SELECT id, action, COALESCE(backup_id,''), requested_by, requested_at, state, COALESCE(started_at,''), COALESCE(finished_at,''), COALESCE(result,'') \
         FROM backup_requests ORDER BY id DESC LIMIT ?",
    )?;
    let rows = statement.query_map([limit], |r| {
        let action: String = r.get(1)?;
        let state: String = r.get(5)?;
        Ok(json!({
            "id": r.get::<_, i64>(0)?, "action": action, "action_name": action_name(&action), "backup_id": r.get::<_, String>(2)?,
            "requested_by": r.get::<_, String>(3)?, "requested_at": r.get::<_, String>(4)?, "state": state, "state_name": request_state_name(&state),
            "started_at": r.get::<_, String>(6)?, "finished_at": r.get::<_, String>(7)?, "result": r.get::<_, String>(8)?,
        }))
    })?;
    rows.collect()
}

/// 恢复留痕状态值：需人工处置（#25 问题①：库已写回后的步骤失败，维护态保持到管理员确认处置完）。
pub const RESTORE_ATTENTION: &str = "attention";

/// 恢复留痕状态的中文。
pub fn restore_state_name(state: &str) -> &'static str {
    match state {
        "running" => "执行中",
        "ok" => "成功",
        "failed" => "失败",
        RESTORE_ATTENTION => "需人工处置",
        _ => "未知",
    }
}

/// 最近的恢复留痕。
pub fn list_restores(ops: &Connection, limit: i64) -> rusqlite::Result<Vec<Value>> {
    let mut statement = ops.prepare(
        "SELECT id, backup_id, COALESCE(backup_started_at,''), requested_by, started_at, COALESCE(finished_at,''), state, COALESCE(safety_backup_id,''), \
         expected_replay, replay_candidates, replay_imported, replay_duplicate, replay_rejected, replay_held, replay_missing, COALESCE(detail,''), \
         db_written, COALESCE(released_by,''), COALESCE(released_at,''), COALESCE(release_note,'') \
         FROM restore_log ORDER BY id DESC LIMIT ?",
    )?;
    let rows = statement.query_map([limit], |r| {
        Ok(json!({
            "id": r.get::<_, i64>(0)?, "backup_id": r.get::<_, String>(1)?, "backup_started_at": r.get::<_, String>(2)?,
            "requested_by": r.get::<_, String>(3)?, "started_at": r.get::<_, String>(4)?, "finished_at": r.get::<_, String>(5)?,
            "state": r.get::<_, String>(6)?, "safety_backup_id": r.get::<_, String>(7)?, "expected_replay": r.get::<_, Option<i64>>(8)?,
            "replay_candidates": r.get::<_, Option<i64>>(9)?, "replay_imported": r.get::<_, Option<i64>>(10)?,
            "replay_duplicate": r.get::<_, Option<i64>>(11)?, "replay_rejected": r.get::<_, Option<i64>>(12)?,
            "replay_held": r.get::<_, Option<i64>>(13)?, "replay_missing": r.get::<_, Option<i64>>(14)?, "detail": r.get::<_, String>(15)?,
            "state_name": restore_state_name(&r.get::<_, String>(6)?), "db_written": r.get::<_, i64>(16)? == 1,
            "released_by": r.get::<_, String>(17)?, "released_at": r.get::<_, String>(18)?, "release_note": r.get::<_, String>(19)?,
        }))
    })?;
    rows.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(frequency: &str, weekday: u32, time: &str) -> BackupSettings {
        let (hour, minute) = time.split_once(':').map(|(h, m)| (h.parse().unwrap(), m.parse().unwrap())).unwrap();
        BackupSettings {
            enabled: true,
            frequency: frequency.into(),
            weekday,
            time_text: time.into(),
            hour,
            minute,
            retention_days: 30,
            archive_retention_days: 14,
            configured_dir: String::new(),
            backup_dir: PathBuf::from("/backup"),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn 定时时刻按厂区时间_每天与每周() {
        // 2026-12-12 是周六
        let now = parse_moment("2026-12-12T10:30:00+08:00").unwrap();
        assert_eq!(moment_text(&latest_slot(&settings(FREQUENCY_DAILY, 0, "02:00"), &now)), "2026-12-12T02:00:00.000000+08:00");
        assert_eq!(moment_text(&latest_slot(&settings(FREQUENCY_DAILY, 0, "23:00"), &now)), "2026-12-11T23:00:00.000000+08:00");
        // 每周一 02:00：最近一个是 12-07（周一）
        assert_eq!(moment_text(&latest_slot(&settings(FREQUENCY_WEEKLY, 0, "02:00"), &now)), "2026-12-07T02:00:00.000000+08:00");
        // 每周六 11:00：今天的还没到，取上周六
        assert_eq!(moment_text(&latest_slot(&settings(FREQUENCY_WEEKLY, 5, "11:00"), &now)), "2026-12-05T11:00:00.000000+08:00");
        assert_eq!(moment_text(&next_slot(&settings(FREQUENCY_WEEKLY, 5, "11:00"), &now)), "2026-12-12T11:00:00.000000+08:00");
    }

    #[test]
    fn 设置校验_范围与格式() {
        let form = |k: &str| -> String {
            match k {
                "frequency" => "weekly".into(),
                "weekday" => "9".into(),
                "time" => "25:00".into(),
                "retention_days" => "0".into(),
                "archive_retention_days" => "15".into(),
                "backup_dir" => "relative/dir".into(),
                _ => String::new(),
            }
        };
        let (_, errors) = validate_settings(form);
        assert_eq!(errors.len(), 5, "{errors:?}");
        let ok = |k: &str| -> String {
            match k {
                "enabled" => "1".into(),
                "frequency" => "daily".into(),
                "weekday" => "0".into(),
                "time" => "3:05".into(),
                "retention_days" => "30".into(),
                "archive_retention_days" => "7".into(),
                _ => String::new(),
            }
        };
        let (values, errors) = validate_settings(ok);
        assert!(errors.is_empty());
        assert!(values.contains(&("time".to_string(), "03:05".to_string())));
    }

    #[test]
    fn 字节数文字() {
        assert_eq!(format_bytes(Some(512)), "512 B");
        assert_eq!(format_bytes(Some(1536)), "1.5 KB");
        assert_eq!(format_bytes(None), "—");
    }
}

/// PostgreSQL 版（#44），切换前与上面的 SQLite 版并存。
pub mod pg;

#[cfg(test)]
mod watch_tests {
    use super::*;

    fn settings(enabled: bool, frequency: &str) -> BackupSettings {
        BackupSettings {
            enabled,
            frequency: frequency.into(),
            weekday: 0,
            time_text: DEFAULT_TIME.into(),
            hour: 2,
            minute: 0,
            retention_days: 30,
            archive_retention_days: 14,
            configured_dir: String::new(),
            backup_dir: PathBuf::new(),
            updated_by: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn t66_太久没有能恢复的备份才告警_每天每周关着各按各的() {
        let now = factory_now();
        let ago = |hours: i64| now - Duration::hours(hours);
        let daily = settings(true, FREQUENCY_DAILY);
        assert_eq!(overdue_text(&daily, Some(&ago(30)), &now), None, "昨晚做过、今天白天不算停");
        assert!(overdue_text(&daily, Some(&ago(37)), &now).unwrap().contains("已 37 小时没有新的能恢复的备份"));
        assert!(overdue_text(&daily, None, &now).unwrap().contains("还没有一份能恢复的备份"));
        let weekly = settings(true, FREQUENCY_WEEKLY);
        assert_eq!(overdue_text(&weekly, Some(&ago(7 * 24 + 6)), &now), None);
        assert!(overdue_text(&weekly, Some(&ago(8 * 24)), &now).unwrap().contains("已 8 天"));
        let off = settings(false, FREQUENCY_DAILY);
        assert_eq!(overdue_text(&off, Some(&ago(6 * 24)), &now), None);
        assert!(overdue_text(&off, Some(&ago(8 * 24)), &now).unwrap().contains("定时备份关着"));
    }

    #[test]
    fn t66_目录还没建也看得到所在盘余量() {
        let dir = tempfile::tempdir().unwrap();
        let room = disk_room(&dir.path().join("还没建/的目录")).expect("看上级目录");
        assert!((0..=100).contains(&room.used_percent) && !room.free_text.is_empty());
    }
}
