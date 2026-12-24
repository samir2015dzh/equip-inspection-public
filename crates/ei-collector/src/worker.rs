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
use crate::self_check::WebHealth;
use ei_core::contract::{BatchPayload, CollectorHealth, ConfigAbnormalReport, ConfigPayload, HeartbeatPayload, PhotoBlob, Record};
use ei_core::ferry_package::{self, Kind, OUTBOUND_KINDS};
use ei_core::task_queue::{self, Lane, Task};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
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
    /// 并行封包的线程数（COLLECTOR_PACK_WORKERS，默认 2）；每个线程最多占一个包的内存
    pack_workers: usize,
}

/// 默认两个线程封包：外网机规格小，再多主要是抢磁盘。
const DEFAULT_PACK_WORKERS: usize = 2;

impl WorkerSettings {
    fn from_env() -> WorkerSettings {
        WorkerSettings {
            poll: Duration::from_secs_f64(env_number("COLLECTOR_WORKER_INTERVAL", 2.0).max(0.1)),
            heartbeat: Duration::from_secs_f64(env_number("HEARTBEAT_INTERVAL", 60.0).max(1.0)),
            batch_max_records: env_number("COLLECTOR_BATCH_MAX_RECORDS", 20.0).max(1.0) as usize,
            batch_max_bytes: (env_number("COLLECTOR_BATCH_MAX_MB", 50.0) * BYTES_PER_MB) as usize,
            pack_workers: env_number("COLLECTOR_PACK_WORKERS", DEFAULT_PACK_WORKERS as f64).clamp(1.0, 16.0) as usize,
        }
    }
}

/// 独立心跳线程句柄（#34 第 6 条）：与主循环（封包、收配置、例行清理）彻底隔离，持独立本机库连接，
/// 即使封包积压或清理耗时，心跳仍按时发出，避免主系统误判摆渡断流。离开作用域自动通知停止并回收线程。
pub struct HeartbeatGuard {
    signal: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HeartbeatGuard {
    /// 主动停止并等待心跳线程退出。
    pub fn stop(mut self) {
        self.shutdown();
    }

    /// 心跳线程还在不在（工单 #64）。
    pub fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|handle| !handle.is_finished())
    }

    fn shutdown(&mut self) {
        let (lock, condvar) = &*self.signal;
        if let Ok(mut stopped) = lock.lock() {
            *stopped = true;
            condvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HeartbeatGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动独立心跳线程（#34 第 6 条）：启动立即发一拍，之后每隔 `interval` 发一拍；出错只记日志不退出线程。
pub fn spawn_heartbeat_thread(config: CollectorConfig, interval: Duration) -> anyhow::Result<HeartbeatGuard> {
    spawn_heartbeat_with(config, interval, WebHealth::default())
}

fn spawn_heartbeat_with(config: CollectorConfig, interval: Duration, web: WebHealth) -> anyhow::Result<HeartbeatGuard> {
    let signal = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_signal = signal.clone();
    let handle = std::thread::Builder::new()
        .name("collector-heartbeat".into())
        .spawn(move || {
            let mut connection = match config.connect() {
                Ok(c) => Some(c),
                Err(error) => {
                    tracing::error!("[采集端心跳] 启动连库失败，将在下次心跳重试：{error:#}");
                    None
                }
            };
            loop {
                if connection.is_none() {
                    match config.connect() {
                        Ok(c) => connection = Some(c),
                        Err(error) => tracing::error!("[采集端心跳] 连库失败：{error:#}"),
                    }
                }
                if let Some(conn) = connection.as_mut() {
                    if let Err(error) = ei_core::fault::guard("发心跳", || send_heartbeat_with(&config, conn, web.current())) {
                        tracing::error!("[采集端心跳] 心跳包投递失败：{error:#}");
                    }
                }
                let (lock, condvar) = &*worker_signal;
                let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
                if *guard {
                    break;
                }
                let (guard, _) = condvar.wait_timeout(guard, interval).unwrap_or_else(|p| p.into_inner());
                if *guard {
                    break;
                }
            }
        })
        .context("启动独立心跳线程")?;
    Ok(HeartbeatGuard { signal, handle: Some(handle) })
}

/// 后台进程主循环。once=true 同步做一轮（例行清理、收配置、封包、发一次心跳）就返回；
/// 常驻模式（once=false）把心跳拆到独立线程 [`spawn_heartbeat_thread`]，主循环专注封包与收配置，互不阻塞（#34 第 6 条）。
pub fn run_worker(config: &CollectorConfig, once: bool) -> anyhow::Result<()> {
    config.initialize()?;
    scrub_legacy_config_archives(config);
    let settings = WorkerSettings::from_env();
    let mut connection = config.connect()?;
    let recovered = task_queue::recover_interrupted(&connection, &PACKAGE_LANE)?;
    if recovered > 0 {
        tracing::info!("[采集端后台] 上次中断的打包任务 {recovered} 个已放回待处理");
    }
    let heartbeat = if once {
        None
    } else {
        let web = crate::self_check::spawn(crate::self_check::health_url(&config.bind));
        Some(spawn_heartbeat_with(config.clone(), settings.heartbeat, web)?)
    };
    let mut last_housekeeping: Option<Instant> = None;
    let mut interrupted = false;
    loop {
        // 例行清理（#20 三期，见 ops::run_housekeeping）：启动时先清一轮，之后每 10 分钟一轮
        if last_housekeeping.is_none_or(|at| at.elapsed() >= Duration::from_secs(crate::ops::HOUSEKEEPING_INTERVAL_SECONDS)) {
            last_housekeeping = Some(Instant::now());
            match crate::ops::run_housekeeping(config, &mut connection, &factory_now()) {
                Ok(report) => tracing::debug!("[采集端后台] 例行清理：{report:?}"),
                Err(error) => tracing::error!("[采集端后台] 例行清理出错：{error:#}"),
            }
        }
        if let Err(error) = import_config_packages(config, &mut connection) {
            tracing::error!("[采集端后台] 收配置包出错：{error:#}");
        }
        let mut busy = false;
        if interrupted {
            interrupted = task_queue::recover_interrupted(&connection, &PACKAGE_LANE).is_err();
        }
        match package_pending(config, &mut connection, &settings) {
            Ok(count) if count > 0 => {
                tracing::info!("[采集端后台] 本轮封包 {count} 个");
                busy = true;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::error!("[采集端后台] 封包出错：{error:#}");
                // 工单 #64：连「记一次失败」都写不进库时（库所在的盘满了），领走的任务会停在「处理中」。打包车道只有本线程一个执行者，
                // 此刻没有真在处理的任务，放回去下轮再做；还写不进就每轮再试，不用等重启
                interrupted = true;
            }
        }
        if once {
            if let Err(error) = send_heartbeat(config, &mut connection) {
                tracing::error!("[采集端后台] 心跳包投递失败：{error:#}");
            }
            return Ok(());
        }
        let _ = task_queue::purge_finished(&connection);
        // 心跳线程没了就整个进程退出、等进程管理器拉起（工单 #64）：只剩打包在跑、心跳停了，主系统那边会一直报断流
        anyhow::ensure!(heartbeat.as_ref().is_none_or(HeartbeatGuard::is_running), "心跳线程意外退出，采集端后台进程整个退出、等进程管理器重新拉起");
        // 这一轮封出了包，多半还有积压：不睡，马上再来一轮（工单 #65）
        if !busy {
            std::thread::sleep(settings.poll);
        }
    }
}

// ------------------------------------------------------------------ 配置包（内→外）

/// 收配置收件箱里的配置包：只收 generated_at 比本地更新的，整体替换本地模板/设备/作废令牌；
/// 旧包照样从收件箱移走（不覆盖本地更新的配置）。校验不过或应用落库报约束/格式错的毒包移进隔离目录并记日志，
/// 绝不把后续正常配置包永久堵死（#28①）；仅暂时性库忙时留在原位等下一轮重试。返回生效的包数。
pub fn import_config_packages(config: &CollectorConfig, connection: &mut Connection) -> anyhow::Result<usize> {
    let mut applied = 0;
    for filename in ferry_package::list_ready_packages(&config.config_inbox) {
        let path = config.config_inbox.join(&filename);
        // 工单 #64：一个包读不出来（没权限、磁盘出错）只跳过它自己、留在原位下轮再读，不挡后面的包
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(error) => {
                tracing::warn!("[采集端后台] 配置包 {filename} 读不出来，下轮再试：{error}");
                continue;
            }
        };
        let payload = match ferry_package::open_package(&filename, &data, &config.passphrase, &OUTBOUND_KINDS) {
            Ok((_, payload)) => payload,
            Err(rejected) => {
                tracing::warn!("[采集端后台] 配置包 {filename} 拒收：{}", rejected.0);
                ferry_package::archive_package(&path, &config.data_dir.join("config-rejected"), &filename);
                continue;
            }
        };
        // #53：旧主系统发来的老包带令牌明文——照样应用（解析时当场转摘要），但处理完不留档
        let plain_tokens = ei_core::contract::config_has_plain_tokens(&payload);
        let config_payload: ConfigPayload = match serde_json::from_value(payload) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!("[采集端后台] 配置包 {filename} 内容不合约定：{error}");
                retire_config_package(config, &path, "config-rejected", &filename, plain_tokens);
                continue;
            }
        };
        match apply_config(connection, &config_payload) {
            Ok(true) => {
                applied += 1;
                tracing::info!("[采集端后台] 已应用配置包 {filename}（生成于 {}）", config_payload.generated_at);
                retire_config_package(config, &path, "config-archive", &filename, plain_tokens);
            }
            Ok(false) => {
                tracing::info!("[采集端后台] 配置包 {filename} 不比本地新，跳过");
                retire_config_package(config, &path, "config-archive", &filename, plain_tokens);
            }
            Err(error) if ei_core::fault::is_environment(&error) => {
                // 库忙、磁盘满、读写盘出错：不是包的错，留在原位下轮再试（工单 #64：原来磁盘满会把好好的配置包扔进隔离目录）
                tracing::warn!("[采集端后台] 配置包 {filename} 遇环境故障，下轮重试：{error:#}");
                return Err(error);
            }
            Err(error) => {
                // #28①：库层约束违反、时刻无法解析等毒包立即隔离，不卡住后续配置包
                tracing::error!("[采集端后台] 配置包 {filename} 应用失败，已移入隔离目录不阻断后续包：{error:#}");
                retire_config_package(config, &path, "config-rejected", &filename, plain_tokens);
            }
        }
    }
    Ok(applied)
}

/// 处理完的配置包移进归档（或拒收隔离）目录；带令牌明文的老包（#53）直接删掉，归档里不留令牌明文。
fn retire_config_package(config: &CollectorConfig, path: &std::path::Path, directory: &str, filename: &str, plain_tokens: bool) {
    if plain_tokens {
        match std::fs::remove_file(path) {
            Ok(()) => tracing::info!("[采集端后台] 配置包 {filename} 是带令牌明文的老格式，处理完已删除、不留档（#53）"),
            Err(error) => tracing::error!("[采集端后台] 删除带令牌明文的老配置包 {filename} 失败：{error}"),
        }
    } else {
        ferry_package::archive_package(path, &config.data_dir.join(directory), filename);
    }
}

/// 升级后清一遍归档与拒收隔离目录里带令牌明文的老配置包（#53）：解得开、设备上带明文令牌的删掉；
/// 解不开的（口令不对才进的隔离区）原样留着，拿不到口令也就读不出里面的令牌。返回删除个数。
/// 只在后台进程启动时跑一次，在事务外读写文件，不碰本机库。
pub fn scrub_legacy_config_archives(config: &CollectorConfig) -> usize {
    let mut removed = 0;
    for directory in ["config-archive", "config-rejected"] {
        let directory = config.data_dir.join(directory);
        for filename in ferry_package::list_ready_packages(&directory) {
            let path = directory.join(&filename);
            let Ok(data) = std::fs::read(&path) else { continue };
            let Ok((_, payload)) = ferry_package::open_package(&filename, &data, &config.passphrase, &OUTBOUND_KINDS) else { continue };
            if ei_core::contract::config_has_plain_tokens(&payload) && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        tracing::info!("[采集端后台] 已删除 {removed} 个带令牌明文的老配置包留档（#53）");
    }
    removed
}

/// 应用一份配置：比本地新才整体替换（BEGIN IMMEDIATE 写事务，#28①/#34①），返回是否应用。
pub fn apply_config(connection: &mut Connection, payload: &ConfigPayload) -> anyhow::Result<bool> {
    let incoming = parse_moment(&payload.generated_at).context("配置包生成时刻无法解析")?;
    ei_core::db::write_tx(connection, |transaction| -> anyhow::Result<bool> {
        let current: Option<String> = ei_core::db::optional_text(transaction, "SELECT generated_at FROM config_state WHERE id=1", [])?;
        if current.as_deref().and_then(parse_moment).is_some_and(|existing| existing >= incoming) {
            return Ok(false);
        }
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
                "INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token_hash, shift_plan_names, status, status_since,
                 status_until, recent_shifts_json, open_abnormal_json) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                params![
                    device.device_id,
                    device.code,
                    device.name,
                    device.division,
                    device.team,
                    device.template_id,
                    device.qr_token_hash,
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
        // ⑦ #35：新包按事业部存开关表；老包（单个布尔）存布尔、开关表留空，读的时候按全部事业部同值
        let (whole, divisions) = match &payload.abnormal_report_enabled {
            ConfigAbnormalReport::Whole(enabled) => (*enabled, None),
            ConfigAbnormalReport::ByDivision(list) => (payload.abnormal_report_enabled.any_enabled(), Some(serde_json::to_string(list)?)),
        };
        // ⑧ #68：每班工作时间；老主系统的包里没有，存空，补填入口不开
        let work_hours = payload.shift_work_hours.as_ref().map(serde_json::to_string).transpose()?;
        transaction.execute(
            "INSERT OR REPLACE INTO config_state(id, generated_at, imported_at, abnormal_report_enabled, abnormal_report_divisions, shift_work_hours) \
             VALUES (1, ?, ?, ?, ?, ?)",
            params![payload.generated_at, moment_text(&factory_now()), whole, divisions, work_hours],
        )?;
        Ok(true)
    })
}

// ------------------------------------------------------------------ 封包（外→内）

/// 尚未读入照片字节前的待封包记录元信息（#28③：先按磁盘文件元数据估算体积分组，再逐组按需读照片，避免把 20 条照片全载进内存撑爆小规格 VM）。
struct PlannedEntry {
    task: Task,
    estimated_bytes: usize,
}

/// 一条已装好照片的记录（仅在当前这一组封包期间存活，写完包立即释放）。
struct LoadedRecord {
    task: Task,
    record: Value,
    uuid: String,
    received_at: String,
}

/// 只查磁盘元数据估算本条记录装进 JSON/base64 后的体积，不把照片字节读进内存（#28③）。
fn estimate_record_bytes(config: &CollectorConfig, task: &Task) -> anyhow::Result<usize> {
    let uuid = task.payload["submission_uuid"].as_str().context("打包任务缺少记录编号")?;
    let spool = config.spool_dir().join(uuid);
    let names: Vec<String> = serde_json::from_value(task.payload["photos"].clone()).unwrap_or_default();
    let mut bytes = task.payload["record"].to_string().len();
    for name in &names {
        let len = std::fs::metadata(spool.join(name))
            .with_context(|| format!("暂存照片 {uuid}/{name} 不见了"))?
            .len() as usize;
        bytes = bytes.saturating_add((len as f64 * BASE64_GROWTH) as usize);
    }
    Ok(bytes)
}

/// 把单条打包任务里的记录与暂存照片装成完整记录（照片转 base64 装进记录）。
fn load_record(config: &CollectorConfig, task: Task) -> anyhow::Result<LoadedRecord> {
    let uuid = task.payload["submission_uuid"].as_str().context("打包任务缺少记录编号")?.to_string();
    let mut record: Record = serde_json::from_value(task.payload["record"].clone()).context("打包任务里的记录不合约定")?;
    let spool = config.spool_dir().join(&uuid);
    let names: Vec<String> = serde_json::from_value(task.payload["photos"].clone()).unwrap_or_default();
    let read = |name: &str| -> anyhow::Result<PhotoBlob> {
        let data = std::fs::read(spool.join(name)).with_context(|| format!("暂存照片 {uuid}/{name} 不见了"))?;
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
        Record::Hours { data, .. } => data.received_at.clone(),
    };
    let record = serde_json::to_value(&record)?;
    Ok(LoadedRecord { task, record, uuid, received_at })
}

/// 取本车道的打包任务，先按元数据切分分组、再逐组按需读照片封成 batch 包写进发件箱（#28③），返回写出的包数。
pub fn package_pending(config: &CollectorConfig, connection: &mut Connection, settings_override: &impl PackSettings) -> anyhow::Result<usize> {
    let tasks = task_queue::claim_batch(connection, &PACKAGE_LANE, settings_override.max_records().saturating_mul(settings_override.workers()))?;
    if tasks.is_empty() {
        return Ok(0);
    }
    // 第一步：只读元数据估算体积，缺失照片的单条当场标失败，不加载任何照片字节
    let mut planned = Vec::new();
    for task in tasks {
        match ei_core::fault::guard("估算记录体积", || estimate_record_bytes(config, &task)) {
            Ok(estimated_bytes) => planned.push(PlannedEntry { task, estimated_bytes }),
            Err(error) => {
                // 暂存照片缺失等：只影响这一条（退避重试，到上限转人工），不卡住同批其他记录
                tracing::warn!("[采集端后台] 任务 {} 装包失败：{error:#}", task.id);
                task_queue::record_failure(connection, &task, &error)?;
            }
        }
    }
    // 第二步：按估算体积与条数切分分组；累计超过上限就另起一个包，单条就超限的独占一个包
    let mut groups: VecDeque<Vec<Task>> = VecDeque::new();
    let mut current: Vec<Task> = Vec::new();
    let mut current_bytes = 0usize;
    for entry in planned {
        let full = current.len() >= settings_override.max_records() || current_bytes.saturating_add(entry.estimated_bytes) > settings_override.max_bytes();
        if !current.is_empty() && full {
            groups.push_back(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(entry.estimated_bytes);
        current.push(entry.task);
    }
    if !current.is_empty() {
        groups.push_back(current);
    }
    // 第三步（工单 #65）：几个线程各取一组，读照片、转码、加密、写盘并行做（都不碰库）；结果送回本线程，一组一个短写事务记账。
    // 每个线程手上只有一组，内存峰值 = 线程数 × 单包上限
    let threads = settings_override.workers().clamp(1, groups.len().max(1));
    let queue = Mutex::new(groups);
    let outbox_broken = AtomicBool::new(false);
    let mut written = 0;
    let mut failure = None;
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        for _ in 0..threads {
            let (sender, queue, outbox_broken) = (sender.clone(), &queue, &outbox_broken);
            scope.spawn(move || {
                loop {
                    let Some(group) = queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).pop_front() else { return };
                    // 发件箱写不进时，剩下的组不必挨个再撞一遍，原样放回等下一轮
                    let outcome = if outbox_broken.load(Ordering::Relaxed) {
                        GroupOutcome { failed: Vec::new(), rest: GroupRest::OutboxBroken(group, "写摆渡发件箱失败，等下一轮".into()) }
                    } else {
                        seal_group(config, group)
                    };
                    if matches!(outcome.rest, GroupRest::OutboxBroken(..)) {
                        outbox_broken.store(true, Ordering::Relaxed);
                    }
                    if sender.send(outcome).is_err() {
                        return;
                    }
                }
            });
        }
        drop(sender);
        for outcome in receiver {
            match settle_group(config, connection, outcome) {
                Ok(true) => written += 1,
                Ok(false) => {}
                Err(error) => failure = failure.take().or(Some(error)),
            }
        }
    });
    match failure {
        Some(error) => Err(error),
        None => Ok(written),
    }
}

/// 一组记录封包的结果。
struct GroupOutcome {
    /// 装不进包的单条（照片不见了、装包时程序崩溃……）与原因
    failed: Vec<(Task, anyhow::Error)>,
    rest: GroupRest,
}

/// 除去单条失败以外，这一组怎么样了。
enum GroupRest {
    /// 包已写进发件箱：（文件名, 装进去的（任务, 记录编号））
    Sealed(String, Vec<(Task, String)>),
    /// 发件箱写不进：整组放回，不占重试次数
    OutboxBroken(Vec<Task>, String),
    /// 没有一条装得进
    Empty,
}

/// 封一个包：读入这一组的照片、装成包、加密、写进发件箱。不碰库，可以几组并行。
fn seal_group(config: &CollectorConfig, group: Vec<Task>) -> GroupOutcome {
    let mut failed = Vec::new();
    let mut loaded = Vec::with_capacity(group.len());
    for task in group {
        let kept = task.clone();
        // 装这一条时程序崩溃也只算这一条失败（工单 #64），不带倒整个后台进程
        match ei_core::fault::guard("装这条记录", || load_record(config, task)) {
            Ok(entry) => loaded.push(entry),
            Err(error) => {
                tracing::warn!("[采集端后台] 任务 {} 装包失败：{error:#}", kept.id);
                failed.push((kept, error));
            }
        }
    }
    if loaded.is_empty() {
        return GroupOutcome { failed, rest: GroupRest::Empty };
    }
    // 包的生成时刻取组内最早收妥时刻：文件名按时间排序即按收妥先后排序，导入顺序不受排队影响
    let created_at = loaded.iter().filter_map(|r| parse_moment(&r.received_at)).min().map(|t| t.with_timezone(&Utc)).unwrap_or_else(Utc::now);
    let mut meta: Vec<(Task, String)> = Vec::with_capacity(loaded.len());
    let mut records: Vec<Value> = Vec::with_capacity(loaded.len());
    for entry in loaded {
        meta.push((entry.task, entry.uuid));
        records.push(entry.record);
    }
    let sealed = ei_core::fault::guard("封包", || {
        let payload = serde_json::to_value(BatchPayload { records })?;
        let (_, filename, data) = ferry_package::build_package(Kind::Batch, &payload, &config.passphrase, created_at);
        Ok((filename, data))
    });
    let (filename, data) = match sealed {
        Ok(sealed) => sealed,
        Err(error) => {
            let reason = format!("{error:#}");
            failed.extend(meta.into_iter().map(|(task, _)| (task, anyhow::anyhow!("{reason}"))));
            return GroupOutcome { failed, rest: GroupRest::Empty };
        }
    };
    let rest = match ferry_package::write_atomically(&config.ferry_outbox, &filename, &data) {
        Ok(_) => GroupRest::Sealed(filename, meta),
        Err(error) => GroupRest::OutboxBroken(meta.into_iter().map(|(task, _)| task).collect(), format!("写摆渡发件箱失败：{error}")),
    };
    GroupOutcome { failed, rest }
}

/// 把一组封包的结果记进库（一个短写事务），返回是不是写出了一个包。
fn settle_group(config: &CollectorConfig, connection: &mut Connection, outcome: GroupOutcome) -> anyhow::Result<bool> {
    let GroupOutcome { failed, rest } = outcome;
    let packaged_at = moment_text(&factory_now());
    ei_core::db::write_tx(connection, |transaction| -> anyhow::Result<()> {
        for (task, error) in &failed {
            task_queue::record_failure(transaction, task, error)?;
        }
        match &rest {
            GroupRest::Sealed(_, meta) => {
                for (task, uuid) in meta {
                    task_queue::complete(transaction, task.id)?;
                    // #53：封进加密包以后，任务载荷里的令牌明文不再留存（已完成任务按队列口径还要留 7 天排查）
                    transaction.execute(
                        "UPDATE task_queue SET payload_json = json_remove(payload_json, ?) WHERE id=?",
                        params![crate::store::TASK_PAYLOAD_TOKEN_PATH, task.id],
                    )?;
                    transaction.execute("UPDATE records SET packaged_at=? WHERE submission_uuid=?", params![packaged_at, uuid])?;
                }
            }
            // 写不进发件箱（磁盘满、没权限、目录没挂上）不是记录的错：不占重试次数、不转人工，一分钟后自动再试（工单 #64）
            GroupRest::OutboxBroken(tasks, reason) => {
                for task in tasks {
                    task_queue::postpone(transaction, task, reason)?;
                }
            }
            GroupRest::Empty => {}
        }
        Ok(())
    })?;
    match rest {
        GroupRest::Sealed(filename, meta) => {
            for (_, uuid) in &meta {
                let _ = std::fs::remove_dir_all(config.spool_dir().join(uuid));
            }
            tracing::info!("[采集端后台] 已封包 {filename}（{} 条记录）", meta.len());
            Ok(true)
        }
        GroupRest::OutboxBroken(tasks, reason) => {
            tracing::warn!("[采集端后台] {reason}，{} 条记录稍后自动重试", tasks.len());
            Ok(false)
        }
        GroupRest::Empty => Ok(false),
    }
}

/// 封包阈值（便于测试注入小阈值）。
pub trait PackSettings {
    /// 一包最多几条
    fn max_records(&self) -> usize;
    /// 一包体积上限（字节）
    fn max_bytes(&self) -> usize;
    /// 几个线程并行封包
    fn workers(&self) -> usize {
        DEFAULT_PACK_WORKERS
    }
}

impl PackSettings for WorkerSettings {
    fn max_records(&self) -> usize {
        self.batch_max_records
    }
    fn max_bytes(&self) -> usize {
        self.batch_max_bytes
    }
    fn workers(&self) -> usize {
        self.pack_workers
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
pub fn send_heartbeat(config: &CollectorConfig, connection: &mut Connection) -> anyhow::Result<()> {
    send_heartbeat_with(config, connection, None)
}

/// 同 [`send_heartbeat`]，带上网页自检结论（工单 #65，见 self_check.rs）。
pub fn send_heartbeat_with(config: &CollectorConfig, connection: &mut Connection, web_problem: Option<String>) -> anyhow::Result<()> {
    let now = factory_now();
    let earliest: Option<String> =
        ei_core::db::optional_text(connection, "SELECT MIN(received_at) FROM records WHERE packaged_at IS NULL", [])?;
    let unpacked: i64 = connection.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NULL", [], |row| row.get(0))?;
    let watermark = earliest.and_then(|t| parse_moment(&t)).filter(|t| *t < now).unwrap_or(now);
    let mut payload = serde_json::to_value(HeartbeatPayload {
        sent_at: moment_text(&now),
        watermark: moment_text(&watermark),
        unpacked_records: unpacked,
        health: Some(CollectorHealth {
            web_problem,
            config_generated_at: ei_core::db::optional_text(connection, "SELECT generated_at FROM config_state WHERE id=1", [])?,
            failed_tasks: connection.query_row("SELECT COUNT(*) FROM task_queue WHERE state='failed'", [], |row| row.get(0))?,
            disk_free_percent: ei_core::disk::free_percent(&config.data_dir),
        }),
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
