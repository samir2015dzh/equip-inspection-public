//! 试运行数据清理的实现（PostgreSQL，工单 #43；旧 SQLite 版的命令行入口与清理实现已删，工单 #74③）。
//!
//! 口径（清什么、不清什么、确认词、`--dry-run`、`TRIAL_PURGE_DISABLED=1` 禁用）见上一级模块说明；写法上与原先的 SQLite 版有三处不同：
//!   - 不再「事务外临时关外键」：PostgreSQL 版表结构里留痕表对业务表的引用不建外键（裁定④留痕不清），
//!     要清的表之间只有「点检项 → 点检记录」一条外键，按先子表后主表的顺序删即可（需求文档 #43 第 5 条）；
//!   - 照片指纹并在同一个库（fingerprints 模式），与主库各表在同一个事务里删，不再有「主库提交了、指纹没删」的孤儿；
//!   - 多台设备一次清：事务第一步按设备号升序一次锁齐（`lock_devices`），与摆渡导入、更正、免检批次等按同一锁序排队，不会互相死锁；
//!     计数也在锁内做，打印的条数就是实际删掉的条数。
//!
//! 四张有禁删护栏的表（「有疑问」标记 record_queries、期后修订单 post_close_revisions、删项迁移 item_event_migrations，
//! #68 起加上补填的工时 shift_hour_entries）：
//! 用户 2026-12-13 定「迁移账号专门放行」，它们的删除护栏（`pg/schema_v1.sql` 末尾「留痕护栏」）只放行
//! 「表的主人（迁移账号）+ 本事务设了 `SET LOCAL ei.trial_purge = 'on'`」。所以本工具必须用迁移账号连接执行
//! （`MAIN_PG_MIGRATE_URL`），开头先核对当前账号是表的主人，不是就拒绝；应用账号仍然删不了（没有 DELETE 权限，护栏也拦）。
//! 清单与顺序见 [`DEVICE_TABLES`]。改与清空（TRUNCATE）照旧禁止，不关护栏。

use super::{DISABLE_ENV, FINGERPRINT_KEY, PurgeRefused, Target, disabled};
use crate::MainConfig;
use crate::photos::{original_path, work_path};
use crate::pg::{PgConfig, lock_devices, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use anyhow::Context;
use postgres::{Client, GenericClient, NoTls};

/// 按设备清理的表与条件（先子表后主表；$1 为设备号数组）。
const DEVICE_TABLES: [(&str, &str); 11] = [
    ("submission_items", "submission_id IN (SELECT id FROM submissions WHERE device_id = ANY($1))"),
    ("record_queries", "device_id = ANY($1)"),
    ("post_close_revisions", "device_id = ANY($1)"),
    ("flags", "device_id = ANY($1)"),
    ("item_event_migrations", "device_id = ANY($1)"),
    ("abnormal_events", "device_id = ANY($1)"),
    ("shift_exceptions", "device_id = ANY($1)"),
    ("missed_shift_verdicts", "device_id = ANY($1)"),
    ("shift_hour_entries", "device_id = ANY($1)"),
    ("photo_files", "device_id = ANY($1)"),
    ("submissions", "device_id = ANY($1)"),
];

/// 只对迁移账号放开删除的禁删留痕表（见模块说明）。
pub const GUARDED_TABLES: [&str; 4] = ["record_queries", "post_close_revisions", "item_event_migrations", "shift_hour_entries"];

/// 当前连接是不是表的主人（迁移账号）。禁删留痕表的删除只对它放行。
pub fn is_table_owner(db: &mut impl GenericClient) -> anyhow::Result<bool> {
    Ok(db.query_one("SELECT current_user = pg_get_userbyid(relowner) FROM pg_class WHERE oid = 'record_queries'::regclass", &[])?.try_get(0)?)
}

const OWNER_REQUIRED: &str = "试运行清理须用迁移账号（表的主人，MAIN_PG_MIGRATE_URL）执行：禁删留痕表只对它放开删除";

fn refuse<T>(text: impl Into<String>) -> anyhow::Result<T> {
    Err(PurgeRefused(text.into()).into())
}

/// 按编号清单或试点标签找设备，返回（设备, 范围说明）。按编号时同编号的报废档案也算在内（试运行期间报废的设备同样要清）；按编号字节序。
pub fn resolve_devices(db: &mut impl GenericClient, codes: &[String], pilot_tag: Option<&str>) -> anyhow::Result<(Vec<Target>, String)> {
    let to_targets = |rows: Vec<postgres::Row>| -> anyhow::Result<Vec<Target>> { rows.iter().map(|r| Ok(Target { id: r.try_get(0)?, code: r.try_get(1)? })).collect() };
    if let Some(tag) = pilot_tag.map(str::trim).filter(|t| !t.is_empty()) {
        let rows = to_targets(db.query("SELECT id, code FROM devices WHERE pilot_tag=$1 ORDER BY code, id", &[&tag])?)?;
        return Ok((rows, format!("试点标签「{tag}」")));
    }
    let codes: Vec<String> = codes.iter().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()).collect();
    if codes.is_empty() {
        return refuse("请用 --devices 给出设备编号，或用 --pilot-tag 给出试点标签");
    }
    let rows = to_targets(db.query("SELECT id, code FROM devices WHERE code = ANY($1) ORDER BY code, id", &[&codes])?)?;
    let missing: Vec<&str> = codes.iter().filter(|c| !rows.iter().any(|r| &r.code == *c)).map(String::as_str).collect();
    if !missing.is_empty() {
        return refuse(format!("这些编号不在设备名单里：{}", missing.join("、")));
    }
    Ok((rows, format!("设备编号：{}", codes.join("、"))))
}

/// 各表将清理的条数（按清理顺序）+ 指纹条数（最后一项）。
pub fn count_targets(db: &mut impl GenericClient, ids: &[i64]) -> anyhow::Result<Vec<(String, i64)>> {
    let mut counts = Vec::new();
    for (table, condition) in DEVICE_TABLES {
        counts.push((table.to_string(), db.query_one(&format!("SELECT count(*) FROM {table} WHERE {condition}"), &[&ids])?.try_get(0)?));
    }
    counts.push((FINGERPRINT_KEY.to_string(), db.query_one("SELECT count(*) FROM fingerprints.photo_fingerprints WHERE device_id = ANY($1)", &[&ids])?.try_get(0)?));
    Ok(counts)
}

/// 执行清理，返回（各表条数, 删除的照片文件数）。确认词等保险由命令行入口先查；禁用开关这里再查一遍。
/// `client` 必须是迁移账号的连接（见模块说明），不是就拒绝。
pub fn purge(config: &MainConfig, client: &mut Client, targets: &[Target], scope_text: &str, operator: &str, note: &str) -> anyhow::Result<(Vec<(String, i64)>, usize)> {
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
    let (counts, photos) = write_tx(client, "试运行数据清理", |tx| {
        if !is_table_owner(tx)? {
            return refuse(OWNER_REQUIRED);
        }
        // 只在本事务内有效：禁删留痕表的删除护栏认这个开关，提交或回滚后自动失效
        tx.batch_execute("SET LOCAL ei.trial_purge = 'on'")?;
        lock_devices(tx, &ids)?;
        let counts = count_targets(tx, &ids)?;
        let photos: Vec<(String, String)> = tx
            .query("SELECT name, partition FROM photo_files WHERE device_id = ANY($1)", &[&ids])?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect::<anyhow::Result<_>>()?;
        for (table, condition) in DEVICE_TABLES {
            tx.execute(&format!("DELETE FROM {table} WHERE {condition}"), &[&ids])?;
        }
        tx.execute("DELETE FROM fingerprints.photo_fingerprints WHERE device_id = ANY($1)", &[&ids])?;
        let counts_json: serde_json::Map<String, serde_json::Value> = counts.iter().map(|(k, n)| (k.clone(), serde_json::json!(n))).collect();
        tx.execute(
            "INSERT INTO trial_purges(scope_text, device_ids_json, counts_json, executed_by, executed_at, note) VALUES ($1,$2,$3,$4,$5,$6)",
            &[&scope_text, &serde_json::to_string(&ids)?, &serde_json::to_string(&counts_json)?, &operator, &now_text(), &note],
        )?;
        let summary: Vec<String> = counts.iter().map(|(table, n)| format!("{table} {n}")).collect();
        let note_text = if note.is_empty() { String::new() } else { format!("；{note}") };
        audit(tx, operator, "试运行数据清理", &format!("{scope_text}（{} 台）：{}{note_text}", ids.len(), summary.join("、")))?;
        Ok((counts, photos))
    })?;
    let mut removed = 0;
    for (name, partition) in &photos {
        // 库已提交才删文件：删一半失败也不会出现「库里有记录、文件没了」
        for path in [original_path(config, partition, name), work_path(config, partition, name)] {
            if !path.exists() {
                continue;
            }
            match super::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(error) => println!("照片文件 {name} 删除失败（库里已清，文件请人工处理）：{error}"),
            }
        }
    }
    Ok((counts, removed))
}

/// 命令行入口：`trial-purge (--devices 编号,编号 | --pilot-tag 标签) --operator 执行人 [--note 备注] [--dry-run] [--confirm 清理试运行数据]`。
/// 用迁移账号连接（`MAIN_PG_MIGRATE_URL`）执行，没设就拒绝。
pub fn cli(config: &MainConfig, pg: &PgConfig, args: &[String]) -> anyhow::Result<()> {
    if disabled() {
        return refuse(format!("已设 {DISABLE_ENV}=1（正式投产后关闭），拒绝执行试运行数据清理"));
    }
    let migrator = pg.migrator.as_ref().context(OWNER_REQUIRED)?;
    let mut client = migrator.connect(NoTls).context("用迁移账号连 PostgreSQL")?;
    cli_with(config, &mut client, args)
}

/// 命令行主体（测试直接传迁移账号连接）。
pub fn cli_with(config: &MainConfig, client: &mut Client, args: &[String]) -> anyhow::Result<()> {
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    if disabled() {
        return refuse(format!("已设 {DISABLE_ENV}=1（正式投产后关闭），拒绝执行试运行数据清理"));
    }
    let operator = value("--operator").unwrap_or_default();
    if operator.trim().is_empty() {
        return refuse("请用 --operator 写明执行人（写进清理记录与操作留痕）");
    }
    let codes: Vec<String> = value("--devices").unwrap_or_default().split(',').map(String::from).collect();
    let (targets, scope_text) = resolve_devices(client, &codes, value("--pilot-tag").as_deref())?;
    if targets.is_empty() {
        return refuse(format!("{scope_text} 下没有设备"));
    }
    let ids: Vec<i64> = targets.iter().map(|t| t.id).collect();
    println!("范围：{scope_text}，共 {} 台设备", targets.len());
    let counts = count_targets(client, &ids)?;
    for (table, n) in &counts {
        println!("  {table}: {n}");
    }
    if args.iter().any(|a| a == "--dry-run") {
        println!("（--dry-run：未清理）");
        return Ok(());
    }
    if value("--confirm").as_deref() != Some(super::CONFIRM_WORD) {
        return refuse(format!("未清理：请加 --confirm {}（确认词不符）", super::CONFIRM_WORD));
    }
    let (_, removed) = purge(config, client, &targets, &scope_text, &operator, &value("--note").unwrap_or_default())?;
    println!("已清理，删除照片文件 {removed} 个；清理记录与操作留痕已写入");
    Ok(())
}
