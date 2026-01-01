//! 采集端后台进程：收配置包、切分封摆渡包、定时心跳（#2 异步队列、#8 摆渡与导入层防线）。
//!
//! 在双端架构里的位置：
//!   主系统 ─配置包（内→外）→ CONFIG_INBOX ─本进程→ 本机库（整体替换模板/设备/作废令牌）
//!   网页收妥的记录 ─打包任务→ 本进程（「打包」车道独占）─batch 包→ FERRY_OUTBOX ─摆渡→ 主系统
//! 网页请求线程从不做这些重活；每端只运行一个后台进程（车道独占，见 ei_core::task_queue）。
//!
//! 切分封包（#8 第 5 条）：一次最多取 COLLECTOR_BATCH_MAX_RECORDS 条（默认 20），装包时累计体积超过
//! COLLECTOR_BATCH_MAX_MB（默认 50 MB，按 base64 膨胀后估算）就另起一个包；单条就超限的独占一个包。
//! 可重复执行：包写成之后才把任务标完成、删暂存照片；中途中断重跑会再封一次同样的记录，
//! 主系统按 submission_uuid 强幂等去重（#8 第 3 条），不会重复入账。

use crate::CollectorConfig;
use crate::web::TASK_PACKAGE_RECORDS;
use anyhow::Context;
use chrono::Utc;
use ei_core::calendar::{factory_now, moment_text, parse_moment};
use ei_core::contract::{BatchPayload, ConfigPayload, HeartbeatPayload, PhotoBlob, Record};
use ei_core::ferry_package::{self, Kind, OUTBOUND_KINDS};
use ei_core::task_queue::{self, Lane, Task};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::time::{Duration, Instant};

/// 打包车道：本进程独占「打包」任务；启动回收只回收本车道（#16 口径）。
pub const PACKAGE_LANE: Lane = Lane { name: "打包", kinds: &[TASK_PACKAGE_RECORDS] };

/// base64 编码后体积约为原始字节的 4/3 倍，估算包体积时按这个系数放大照片字节。
const BASE64_GROWTH: f64 = 4.0 / 3.0;
const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

fn env_number(name: &str, default: f64) -> f64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(default)
}

/// 后台进程参数（环境变量）。
#[derive(Debug, Clone, Copy)]
struct WorkerSettings {
    /// 轮询间隔（COLLECTOR_WORKER_INTERVAL 秒，默认 2）
    poll: Duration,
    /// 心跳间隔（HEARTBEAT_INTERVAL 秒，默认 60）：没有点检数据也定时发，主系统据此判断链路是否中断
    heartbeat: Duration,
    /// 一个包最多装几条记录（默认 20）
    batch_max_records: usize,
    /// 一个包的体积上限（默认 50 MB），远低于导入端单包 120 MB 上限
    batch_max_bytes: usize,
}

impl WorkerSettings {
    fn from_env() -> WorkerSettings {
        WorkerSettings {
            poll: Duration::from_secs_f64(env_number("COLLECTOR_WORKER_INTERVAL", 2.0).max(0.1)),
            heartbeat: Duration::from_secs_f64(env_number("HEARTBEAT_INTERVAL", 60.0).max(1.0)),
            batch_max_records: env_number("COLLECTOR_BATCH_MAX_RECORDS", 20.0).max(1.0) as usize,
            batch_max_bytes: (env_number("COLLECTOR_BATCH_MAX_MB", 50.0) * BYTES_PER_MB) as usize,
        }
    }
}

/// 后台进程主循环。once=true 做一轮（收配置、封包、发一次心跳）就返回。
pub fn run_worker(config: &CollectorConfig, once: bool) -> anyhow::Result<()> {
    config.initialize()?;
    let settings = WorkerSettings::from_env();
    let mut connection = config.connect()?;
    let recovered = task_queue::recover_interrupted(&connection, &PACKAGE_LANE)?;
    if recovered > 0 {
        tracing::info!("[采集端后台] 上次中断的打包任务 {recovered} 个已放回待处理");
    }
    let mut last_heartbeat: Option<Instant> = None;
    let mut last_housekeeping: Option<Instant> = None;
    loop {
        // 例行清理（#20 三期，见 ops::run_housekeeping）：启动时先清一轮，之后每 10 分钟一轮
        if last_housekeeping.is_none_or(|at| at.elapsed() >= Duration::from_secs(crate::ops::HOUSEKEEPING_INTERVAL_SECONDS)) {
            last_housekeeping = Some(Instant::now());
            match crate::ops::run_housekeeping(config, &connection, &factory_now()) {
                Ok(report) => tracing::debug!("[采集端后台] 例行清理：{report:?}"),
                Err(error) => tracing::error!("[采集端后台] 例行清理出错：{error:#}"),
            }
        }
        if let Err(error) = import_config_packages(config, &mut connection) {
            tracing::error!("[采集端后台] 收配置包出错：{error:#}");
        }
        match package_pending(config, &mut connection, &settings) {
            Ok(count) if count > 0 => tracing::info!("[采集端后台] 本轮封包 {count} 个"),
            Ok(_) => {}
            Err(error) => tracing::error!("[采集端后台] 封包出错：{error:#}"),
        }
        if once || last_heartbeat.is_none_or(|at| at.elapsed() >= settings.heartbeat) {
            match send_heartbeat(config, &connection) {
                Ok(()) => last_heartbeat = Some(Instant::now()),
                Err(error) => tracing::error!("[采集端后台] 心跳包投递失败：{error:#}"),
            }
        }
        if once {
            return Ok(());
        }
        let _ = task_queue::purge_finished(&connection);
        std::thread::sleep(settings.poll);
    }
}

// ------------------------------------------------------------------ 配置包（内→外）

/// 收配置收件箱里的配置包：只收 generated_at 比本地更新的，整体替换本地模板/设备/作废令牌；
/// 旧包照样从收件箱移走（不覆盖本地更新的配置）。校验不过的包移进隔离目录并记日志。返回生效的包数。
pub fn import_config_packages(config: &CollectorConfig, connection: &mut Connection) -> anyhow::Result<usize> {
    let mut applied = 0;
    for filename in ferry_package::list_ready_packages(&config.config_inbox) {
        let path = config.config_inbox.join(&filename);
        let data = std::fs::read(&path).with_context(|| format!("读配置包 {filename}"))?;
        let payload = match ferry_package::open_package(&filename, &data, &config.passphrase, &OUTBOUND_KINDS) {
            Ok((_, payload)) => payload,
            Err(rejected) => {
                tracing::warn!("[采集端后台] 配置包 {filename} 拒收：{}", rejected.0);
                ferry_package::archive_package(&path, &config.data_dir.join("config-rejected"), &filename);
                continue;
            }
        };
        let config_payload: ConfigPayload = match serde_json::from_value(payload) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("[采集端后台] 配置包 {filename} 内容不合约定：{error}");
                ferry_package::archive_package(&path, &config.data_dir.join("config-rejected"), &filename);
                continue;
            }
        };
        if apply_config(connection, &config_payload)? {
            applied += 1;
            tracing::info!("[采集端后台] 已应用配置包 {filename}（生成于 {}）", config_payload.generated_at);
        } else {
            tracing::info!("[采集端后台] 配置包 {filename} 不比本地新，跳过");
        }
        ferry_package::archive_package(&path, &config.data_dir.join("config-archive"), &filename);
    }
    Ok(applied)
}

/// 应用一份配置：比本地新才整体替换（同一事务），返回是否应用。
pub fn apply_config(connection: &mut Connection, payload: &ConfigPayload) -> anyhow::Result<bool> {
    let incoming = parse_moment(&payload.generated_at).context("配置包生成时刻无法解析")?;
    let current: Option<String> = ei_core::db::optional_text(connection, "SELECT generated_at FROM config_state WHERE id=1", [])?;
    if current.as_deref().and_then(parse_moment).is_some_and(|existing| existing >= incoming) {
        return Ok(false);
    }
    let transaction = connection.transaction()?;
    transaction.execute_batch("DELETE FROM template_items; DELETE FROM templates; DELETE FROM devices; DELETE FROM revoked_tokens; DELETE FROM fault_tag_lists;")?;
    for template in &payload.templates {
        transaction.execute("INSERT INTO templates(id, name, version) VALUES (?,?,?)", params![template.id, template.name, template.version])?;
        for item in &template.items {
            transaction.execute(
                "INSERT INTO template_items(template_id, id, seq, part, name, standard, method, fill_kind, range_low, range_high,
                 low_inclusive, high_inclusive, range_unit, required, safety_critical) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    template.id,
                    item.id,
                    item.seq,
                    item.part,
                    item.name,
                    item.standard,
                    item.method,
                    item.fill_kind,
                    item.range_low,
                    item.range_high,
                    item.low_inclusive,
                    item.high_inclusive,
                    item.range_unit,
                    item.required,
                    item.safety_critical
                ],
            )?;
        }
    }
    for device in &payload.devices {
        transaction.execute(
            "INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token, shift_plan_names, status, status_since,
             status_until, recent_shifts_json, open_abnormal_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                device.device_id,
                device.code,
                device.name,
                device.division,
                device.team,
                device.template_id,
                device.qr_token,
                device.shift_plan_names,
                device.status,
                device.status_since,
                device.status_until,
                serde_json::to_string(&device.recent_shifts)?,
                serde_json::to_string(&device.open_abnormal_items)?
            ],
        )?;
    }
    for revoked in &payload.revoked_tokens {
        transaction.execute(
            "INSERT OR REPLACE INTO revoked_tokens(token_hash, device_code, device_name, kind, revoked_at) VALUES (?,?,?,?,?)",
            params![revoked.token_hash, revoked.device_code, revoked.device_name, revoked.kind, revoked.revoked_at],
        )?;
    }
    // #21：故障快捷标签（白名单⑥）与「异常补充上报」模块开关（白名单⑦）随配置包整体替换
    for entry in &payload.fault_tags {
        transaction.execute(
            "INSERT OR REPLACE INTO fault_tag_lists(division, tags_json) VALUES (?,?)",
            params![entry.division, serde_json::to_string(&entry.tags)?],
        )?;
    }
    transaction.execute(
        "INSERT OR REPLACE INTO config_state(id, generated_at, imported_at, abnormal_report_enabled) VALUES (1, ?, ?, ?)",
        params![payload.generated_at, moment_text(&factory_now()), payload.abnormal_report_enabled],
    )?;
    transaction.commit()?;
    Ok(true)
}

// ------------------------------------------------------------------ 封包（外→内）

/// 一条待封包的记录：任务 + 装好照片的记录 + 估算体积。
struct Ready {
    task: Task,
    record: Value,
    uuid: String,
    received_at: String,
    bytes: usize,
}

/// 把打包任务里的记录与暂存照片装成完整记录（照片转 base64 装进记录）。
fn load_record(config: &CollectorConfig, task: &Task) -> anyhow::Result<Ready> {
    let uuid = task.payload["submission_uuid"].as_str().context("打包任务缺少记录编号")?.to_string();
    let mut record: Record = serde_json::from_value(task.payload["record"].clone()).context("打包任务里的记录不合约定")?;
    let spool = config.spool_dir().join(&uuid);
    let names: Vec<String> = serde_json::from_value(task.payload["photos"].clone()).unwrap_or_default();
    let mut bytes = 0usize;
    let mut read = |name: &str| -> anyhow::Result<PhotoBlob> {
        let data = std::fs::read(spool.join(name)).with_context(|| format!("暂存照片 {uuid}/{name} 不见了"))?;
        bytes += (data.len() as f64 * BASE64_GROWTH) as usize;
        Ok(PhotoBlob::from_bytes(&data))
    };
    let fault_slots = |item_id: i64| -> Vec<&String> { names.iter().filter(|n| n.starts_with(&format!("fault_{item_id}_"))).collect() };
    let received_at = match &mut record {
        Record::Submission { data, .. } => {
            if names.iter().any(|n| n == "plate") {
                data.plate_photo = Some(read("plate")?);
            }
            for result in &mut data.results {
                for name in fault_slots(result.item_id) {
                    result.fault_photos.push(read(name)?);
                }
            }
            data.received_at.clone()
        }
        Record::Supplement { data, .. } => {
            for item in &mut data.items {
                for name in fault_slots(item.item_id) {
                    item.fault_photos.push(read(name)?);
                }
            }
            data.received_at.clone()
        }
        Record::Exception { data, .. } => data.declared_at.clone(),
    };
    let record = serde_json::to_value(&record)?;
    bytes += record.to_string().len();
    Ok(Ready { task: task.clone(), record, uuid, received_at, bytes })
}

/// 取本车道的打包任务，切分封成 batch 包写进发件箱，返回写出的包数。
pub fn package_pending(config: &CollectorConfig, connection: &mut Connection, settings_override: &impl PackSettings) -> anyhow::Result<usize> {
    let tasks = task_queue::claim_batch(connection, &PACKAGE_LANE, settings_override.max_records())?;
    if tasks.is_empty() {
        return Ok(0);
    }
    let mut ready = Vec::new();
    for task in tasks {
        match load_record(config, &task) {
            Ok(entry) => ready.push(entry),
            Err(error) => {
                // 暂存照片缺失等：只影响这一条（退避重试，到上限转人工），不卡住同批其他记录
                tracing::warn!("[采集端后台] 任务 {} 装包失败：{error:#}", task.id);
                task_queue::mark_failed(connection, &task, &format!("{error:#}"))?;
            }
        }
    }
    // 按体积切分：累计超过上限就另起一个包；单条就超限的独占一个包
    let mut groups: Vec<Vec<Ready>> = Vec::new();
    let mut current: Vec<Ready> = Vec::new();
    let mut current_bytes = 0;
    for entry in ready {
        if !current.is_empty() && current_bytes + entry.bytes > settings_override.max_bytes() {
            groups.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes += entry.bytes;
        current.push(entry);
    }
    if !current.is_empty() {
        groups.push(current);
    }
    let mut written = 0;
    for group in groups {
        // 包的生成时刻取组内最早收妥时刻：文件名按时间排序即按收妥先后排序，导入顺序不受排队影响
        let created_at = group
            .iter()
            .filter_map(|r| parse_moment(&r.received_at))
            .min()
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let payload = serde_json::to_value(BatchPayload { records: group.iter().map(|r| r.record.clone()).collect() })?;
        let (_, filename, data) = ferry_package::build_package(Kind::Batch, &payload, &config.passphrase, created_at);
        if let Err(error) = ferry_package::write_atomically(&config.ferry_outbox, &filename, &data) {
            for entry in &group {
                task_queue::mark_failed(connection, &entry.task, &format!("写摆渡发件箱失败：{error}"))?;
            }
            continue;
        }
        let packaged_at = moment_text(&factory_now());
        let transaction = connection.transaction()?;
        for entry in &group {
            task_queue::complete(&transaction, entry.task.id)?;
            transaction.execute("UPDATE records SET packaged_at=? WHERE submission_uuid=?", params![packaged_at, entry.uuid])?;
        }
        transaction.commit()?;
        for entry in &group {
            let _ = std::fs::remove_dir_all(config.spool_dir().join(&entry.uuid));
        }
        tracing::info!("[采集端后台] 已封包 {filename}（{} 条记录）", group.len());
        written += 1;
    }
    Ok(written)
}

/// 封包阈值（便于测试注入小阈值）。
pub trait PackSettings {
    /// 一包最多几条
    fn max_records(&self) -> usize;
    /// 一包体积上限（字节）
    fn max_bytes(&self) -> usize;
}

impl PackSettings for WorkerSettings {
    fn max_records(&self) -> usize {
        self.batch_max_records
    }
    fn max_bytes(&self) -> usize {
        self.batch_max_bytes
    }
}

/// 固定阈值（测试用）。
pub struct FixedPackSettings {
    /// 一包最多几条
    pub records: usize,
    /// 一包体积上限（字节）
    pub bytes: usize,
}

impl PackSettings for FixedPackSettings {
    fn max_records(&self) -> usize {
        self.records
    }
    fn max_bytes(&self) -> usize {
        self.bytes
    }
}

/// 发一个心跳包（#8 第 4 条）：水位线 = 最早一条还没封包的记录的收妥时刻（没有积压时为此刻）——
/// 主系统据此判断「此前收妥的数据都已送出」，晚于水位线的漏检判定暂挂「待摆渡确认」。
pub fn send_heartbeat(config: &CollectorConfig, connection: &Connection) -> anyhow::Result<()> {
    let now = factory_now();
    let earliest: Option<String> =
        ei_core::db::optional_text(connection, "SELECT MIN(received_at) FROM records WHERE packaged_at IS NULL", [])?;
    let unpacked: i64 = connection.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NULL", [], |row| row.get(0))?;
    let watermark = earliest.and_then(|t| parse_moment(&t)).filter(|t| *t < now).unwrap_or(now);
    let mut payload = serde_json::to_value(HeartbeatPayload {
        sent_at: moment_text(&now),
        watermark: moment_text(&watermark),
        unpacked_records: unpacked,
    })?;
    // #20 上传耗时可测化：顺带捎上还没送出的上传耗时样本（并按保留期清理本机样本），投递成功后标为已送出
    let shipped = crate::upload_timing::attach_to_heartbeat(connection, &mut payload, &Utc::now());
    let (_, filename, data) = ferry_package::build_package(Kind::Heartbeat, &payload, &config.passphrase, Utc::now());
    ferry_package::write_atomically(&config.ferry_outbox, &filename, &data)?;
    crate::upload_timing::mark_shipped(connection, &shipped, &Utc::now());
    Ok(())
}

/// 当前环境变量下的封包阈值（ei-app 外部诊断用）。
pub fn default_pack_settings() -> impl PackSettings {
    WorkerSettings::from_env()
}
