//! 试运行数据清理（主系统，内网；#11 第 8 条，裁定④）：命令行 `equip-inspection main trial-purge`。
//!
//! 在双端架构里的位置：一次性的运维命令行工具，只在【正式投产前】由系统运维员执行：把试点/试运行期间指定设备的
//! 点检数据清掉，让正式投产从干净的账开始。不提供网页入口（#11 第 1 条：审计与历史在应用界面里任何角色都不能删改）。
//! 与 Python main/trial_purge.py 同口径。
//!
//! 清什么（按设备，范围用设备编号清单或试点标签圈定）：
//!   点检记录（submissions / submission_items，含后台更正与补充上报的版本）、标红（flags）、异常事件（abnormal_events）
//!   及删项迁移记录、班次例外（shift_exceptions，含批量免检的条目）、漏检结论（missed_shift_verdicts）、
//!   「有疑问」标记、期后修订单、照片登记与照片文件（原图、工作副本）、独立指纹库里这些设备的指纹（photo_fingerprints）。
//! 不清什么（裁定④）：
//!   设备档案本身（device_id、编号、令牌、应检班次、状态历史）——设备照常进入正式期；
//!   只追加的留痕（audit_log、record_corrections、flag_reviews、export_audit、trial_purges、device_transfers 等，库里触发器禁止删改）——
//!   试运行期间谁改过什么照样可查，清理动作本身也记进 trial_purges 与 audit_log；
//!   摆渡导入流水、已导入包归档、点检月汇总包文件——属于运维档案，按各自的保留期处理；
//!   采集端本机的临时数据——采集端只是外网临时采集点，按其自身的清理口径处理。
//!
//! 清理之后从哪天起算应检（工单 #77③，项目方 2026-12-23 定）：从清理时刻起。清理记录 trial_purges 里记着这次清了哪些设备、
//!   什么时刻清的，判定账（`ledger.rs` 的 `ShiftLedger::state`）读它：清理之前已经结束的班次不算应检、不计入分母，
//!   清理时正在进行的班次没有新记录也不算——否则漏检冻结回看 7 天时会把试运行期间点检过的班次全判成漏检。
//!
//! 保险：
//!   - 必须给 --confirm 与提示一致的确认词，且先打印将清理的条数（--dry-run 只打印不清）；
//!   - 部署配置设 TRIAL_PURGE_DISABLED=1（正式投产时设上）后本工具一律拒绝执行（含 --dry-run）；
//!   - 全部数据库改动在一个事务里，任何一步失败整体回滚；指纹库与照片文件在主库提交后才清（删文件失败只打印、不影响库）。

use crate::MainConfig;
use crate::photos::{original_path, work_path};
use crate::store::{audit, now_text, open_fingerprints, open_main};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params_from_iter};

/// 确认词：命令行 --confirm 必须原样给出。
pub const CONFIRM_WORD: &str = "清理试运行数据";
/// 正式投产禁用开关（环境变量）：值为 1 时本工具一律拒绝执行。
pub const DISABLE_ENV: &str = "TRIAL_PURGE_DISABLED";

/// 按设备清理的表与条件（顺序：先子表后主表；{marks} 换成设备编号占位符）。
/// record_queries / post_close_revisions / item_event_migrations 由其它三期块建表（「有疑问」标记、期后修订、删项迁移），
/// 库里还没有这张表时跳过（见 table_exists），合并后自动纳入。
const DEVICE_TABLES: [(&str, &str); 10] = [
    ("submission_items", "submission_id IN (SELECT id FROM submissions WHERE device_id IN ({marks}))"),
    ("record_queries", "device_id IN ({marks})"),
    ("post_close_revisions", "device_id IN ({marks})"),
    ("flags", "device_id IN ({marks})"),
    ("item_event_migrations", "device_id IN ({marks})"),
    ("abnormal_events", "device_id IN ({marks})"),
    ("shift_exceptions", "device_id IN ({marks})"),
    ("missed_shift_verdicts", "device_id IN ({marks})"),
    ("photo_files", "device_id IN ({marks})"),
    ("submissions", "device_id IN ({marks})"),
];
/// 指纹库的计数键（counts 里与主库各表并列）。
pub const FINGERPRINT_KEY: &str = "photo_fingerprints";

/// 拒绝执行（范围不对、确认词不符、已禁用等）：文字直接给运维员看。
#[derive(Debug)]
pub struct PurgeRefused(pub String);

impl std::fmt::Display for PurgeRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PurgeRefused {}

fn refuse<T>(text: impl Into<String>) -> anyhow::Result<T> {
    Err(PurgeRefused(text.into()).into())
}

/// 是否已设正式投产禁用开关。
pub fn disabled() -> bool {
    std::env::var(DISABLE_ENV).as_deref() == Ok("1")
}

/// 清理范围内的一台设备。
#[derive(Debug, Clone)]
pub struct Target {
    /// 档案主键
    pub id: i64,
    /// 编号
    pub code: String,
}

/// 按编号清单或试点标签找设备，返回（设备, 范围说明）。按编号时同编号的报废档案也算在内（试运行期间报废的设备同样要清）。
pub fn resolve_devices(connection: &Connection, codes: &[String], pilot_tag: Option<&str>) -> anyhow::Result<(Vec<Target>, String)> {
    let read = |sql: &str, values: Vec<SqlValue>| -> rusqlite::Result<Vec<Target>> {
        let mut statement = connection.prepare(sql)?;
        statement.query_map(params_from_iter(values), |row| Ok(Target { id: row.get(0)?, code: row.get(1)? }))?.collect()
    };
    if let Some(tag) = pilot_tag.map(str::trim).filter(|t| !t.is_empty()) {
        let rows = read("SELECT id, code FROM devices WHERE pilot_tag=? ORDER BY code, id", vec![SqlValue::Text(tag.into())])?;
        return Ok((rows, format!("试点标签「{tag}」")));
    }
    let codes: Vec<String> = codes.iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
    if codes.is_empty() {
        return refuse("请用 --devices 给出设备编号，或用 --pilot-tag 给出试点标签");
    }
    let marks = vec!["?"; codes.len()].join(",");
    let rows = read(
        &format!("SELECT id, code FROM devices WHERE code IN ({marks}) ORDER BY code, id"),
        codes.iter().map(|c| SqlValue::Text(c.clone())).collect(),
    )?;
    let missing: Vec<&str> = codes.iter().filter(|c| !rows.iter().any(|r| &r.code == *c)).map(String::as_str).collect();
    if !missing.is_empty() {
        return refuse(format!("这些编号不在设备名单里：{}", missing.join("、")));
    }
    Ok((rows, format!("设备编号：{}", codes.join("、"))))
}

fn table_exists(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    connection.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)", [table], |row| row.get(0))
}

fn id_values(ids: &[i64]) -> Vec<SqlValue> {
    ids.iter().map(|id| SqlValue::Integer(*id)).collect()
}

/// 各表将清理的条数 + 指纹条数（按 DEVICE_TABLES 顺序，指纹在最后）。
pub fn count_targets(connection: &Connection, fingerprints: &Connection, ids: &[i64]) -> anyhow::Result<Vec<(String, i64)>> {
    let marks = vec!["?"; ids.len()].join(",");
    let mut counts = Vec::new();
    for (table, condition) in DEVICE_TABLES {
        if !table_exists(connection, table)? {
            continue;
        }
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {}", condition.replace("{marks}", &marks));
        counts.push((table.to_string(), connection.query_row(&sql, params_from_iter(id_values(ids)), |row| row.get(0))?));
    }
    let sql = format!("SELECT COUNT(*) FROM photo_fingerprints WHERE device_id IN ({marks})");
    counts.push((FINGERPRINT_KEY.to_string(), fingerprints.query_row(&sql, params_from_iter(id_values(ids)), |row| row.get(0))?));
    Ok(counts)
}

/// 执行清理，返回（各表条数, 删除的照片文件数）。确认词等保险由调用方（命令行入口）先查；禁用开关这里再查一遍。
pub fn purge(config: &MainConfig, connection: &mut Connection, targets: &[Target], scope_text: &str, operator: &str, note: &str) -> anyhow::Result<(Vec<(String, i64)>, usize)> {
    if disabled() {
        return refuse(format!("已设 {DISABLE_ENV}=1（正式投产后关闭），拒绝清理"));
    }
    if targets.is_empty() {
        return refuse("范围内没有设备");
    }
    let operator = operator.trim();
    if operator.is_empty() {
        return refuse("请用 --operator 写明执行人（写进清理记录与操作留痕）");
    }
    let ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
    let marks = vec!["?"; ids.len()].join(",");
    let fingerprints = open_fingerprints(config)?;
    let counts = count_targets(connection, &fingerprints, &ids)?;
    let photos: Vec<(String, String)> = {
        let mut statement = connection.prepare(&format!("SELECT name, partition FROM photo_files WHERE device_id IN ({marks})"))?;
        statement.query_map(params_from_iter(id_values(&ids)), |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?
    };
    // 只追加留痕表（record_corrections、flag_reviews 等）仍引用着要清的记录与标红（裁定④：留痕不清）。
    // 外键检查在清理期间关掉，留痕里指向已清记录的编号照样保留、可查；事务外才能切换这个设置。
    connection.pragma_update(None, "foreign_keys", "OFF")?;
    let outcome = (|| -> anyhow::Result<()> {
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for (table, condition) in DEVICE_TABLES {
            if table_exists(&transaction, table)? {
                transaction.execute(&format!("DELETE FROM {table} WHERE {}", condition.replace("{marks}", &marks)), params_from_iter(id_values(&ids)))?;
            }
        }
        let counts_json: serde_json::Map<String, serde_json::Value> = counts.iter().map(|(k, n)| (k.clone(), serde_json::json!(n))).collect();
        transaction.execute(
            "INSERT INTO trial_purges(scope_text, device_ids_json, counts_json, executed_by, executed_at, note) VALUES (?,?,?,?,?,?)",
            rusqlite::params![scope_text, serde_json::to_string(&ids)?, serde_json::to_string(&counts_json)?, operator, now_text(), note],
        )?;
        let summary: Vec<String> = counts.iter().map(|(table, n)| format!("{table} {n}")).collect();
        let note_text = if note.is_empty() { String::new() } else { format!("；{note}") };
        audit(&transaction, operator, "试运行数据清理", &format!("{scope_text}（{} 台）：{}{note_text}", ids.len(), summary.join("、")))?;
        transaction.commit()?;
        Ok(())
    })();
    connection.pragma_update(None, "foreign_keys", "ON")?;
    outcome?;
    fingerprints.execute(&format!("DELETE FROM photo_fingerprints WHERE device_id IN ({marks})"), params_from_iter(id_values(&ids)))?;
    let mut removed = 0;
    for (name, partition) in &photos {
        // 库已提交才删文件：删一半失败也不会出现「库里有记录、文件没了」
        for path in [original_path(config, partition, name), work_path(config, partition, name)] {
            if !path.exists() {
                continue;
            }
            match remove_file(&path) {
                Ok(()) => removed += 1,
                Err(error) => println!("照片文件 {name} 删除失败（库里已清，文件请人工处理）：{error}"),
            }
        }
    }
    Ok((counts, removed))
}

/// 删文件（原图归档是只读的，先去掉只读属性）。
fn remove_file(path: &std::path::Path) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.readonly() {
        #[allow(clippy::permissions_set_readonly_false)] // 只对要删的这一个文件去掉只读，随即删除
        permissions.set_readonly(false);
        std::fs::set_permissions(path, permissions)?;
    }
    std::fs::remove_file(path)
}

/// 命令行入口：`trial-purge (--devices 编号,编号 | --pilot-tag 标签) --operator 执行人 [--note 备注] [--dry-run] [--confirm 清理试运行数据]`。
pub fn cli(config: &MainConfig, args: &[String]) -> anyhow::Result<()> {
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    if disabled() {
        return refuse(format!("已设 {DISABLE_ENV}=1（正式投产后关闭），拒绝执行试运行数据清理"));
    }
    let operator = value("--operator").unwrap_or_default();
    if operator.trim().is_empty() {
        return refuse("请用 --operator 写明执行人（写进清理记录与操作留痕）");
    }
    let mut connection = open_main(config)?;
    let fingerprints = open_fingerprints(config)?;
    let codes: Vec<String> = value("--devices").unwrap_or_default().split(',').map(String::from).collect();
    let (targets, scope_text) = resolve_devices(&connection, &codes, value("--pilot-tag").as_deref())?;
    if targets.is_empty() {
        return refuse(format!("{scope_text} 下没有设备"));
    }
    let ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
    println!("范围：{scope_text}，共 {} 台设备", targets.len());
    for (table, n) in count_targets(&connection, &fingerprints, &ids)? {
        println!("  {table}: {n}");
    }
    if args.iter().any(|a| a == "--dry-run") {
        println!("（--dry-run：未清理）");
        return Ok(());
    }
    if value("--confirm").as_deref() != Some(CONFIRM_WORD) {
        return refuse(format!("未清理：请加 --confirm {CONFIRM_WORD}（确认词不符）"));
    }
    let (_, removed) = purge(config, &mut connection, &targets, &scope_text, &operator, &value("--note").unwrap_or_default())?;
    println!("已清理，删除照片文件 {removed} 个；清理记录与操作留痕已写入");
    Ok(())
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
