//! 采集端配置包下发的 PostgreSQL 版（工单 #42；迁移期间与 SQLite 版 `config_publish.rs` 并存，一次切换时并回）。
//!
//! 口径与 SQLite 版逐条一致：模板、设备、最近班次、未关闭异常、已作废令牌的拼装（`config_template`、`config_device`、
//! `recent_shift` 等）、内容摘要（`content_hash`）、白名单自检与封包（`seal`）都用上一级的同一份纯函数，这里只换读库写法；
//! 设备档案、模板现行项、采集端设置的读法直接用 #43 的 `devices::pg`、`templates_store::pg`、`collector_settings::pg`。
//!
//! 并发口径（写操作规矩一、二、四）：
//!   - 拼装只读、量大（每台设备几条查询），放在**事务外**的只读、可重复读快照里做：各设备读到同一时刻的数据，不拿任何写锁；
//!   - 封包文件是外部副作用，**不进写事务**：先写到发件箱的暂存名（`.part`，摆渡与导入端只认 `.pkg`），
//!     短写事务里只做「串行锁 + 按上次摘要条件写入发布记录」，提交成功才把暂存文件挪正，没轮到自己就删掉暂存；
//!   - 「上次发布的摘要」没有单独的状态行可做条件更新（`config_publications` 只追加、摘要不唯一——内容改回去还要能再发），
//!     所以用一把**事务级咨询锁**（随事务结束自动释放，同 `worker::queue::enqueue_unique` 的先例）把各执行者的「比对 + 记录」串成一行一行，
//!     锁内用一条 `INSERT … SELECT … WHERE 上次摘要 IS DISTINCT FROM 本次` 条件写入：两个执行者同时发布同一版，只有先拿到锁的写进一条，
//!     后到的看到摘要已相同、写入 0 行，删掉自己的暂存文件返回「没发」——只发一次、只写一份文件、只记一条。
//!   - 时刻文本的比较与排序一律 `COLLATE "C"`（按字节序，与 SQLite 一致）。

use super::{ConfigPayload, config_device, config_template, content_hash, recent_shift, recent_shift_slots, revoked_cutoff, seal};
use crate::MainConfig;
use crate::collector_settings::pg::{abnormal_report_switches, all_fault_tags};
use crate::devices::pg::{all_devices, current_status_period, shift_plan_on};
use crate::pg::write_tx;
use crate::store::now_text;
use crate::templates_store::pg::current_items;
use ei_core::calendar::{FactoryTime, moment_text};
use ei_core::contract::{ConfigAbnormalReport, ConfigOpenItem, ConfigRevokedToken};
use ei_core::ferry_package::PARTIAL_SUFFIX;
use postgres::{Client, GenericClient, IsolationLevel, Transaction};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

/// 发布配置包的事务级咨询锁键（单键 bigint 空间；别处不要用这个数）。「EICFGPUB」的字节。
const PUBLISH_LOCK_KEY: i64 = 0x4549_4346_4750_5542;

/// 生成配置包内容（不含封包），口径同 SQLite 版 `build_config`。
/// 最近班次、未关闭异常按全厂一次取齐再按设备分（少走几千个来回）；设备状态与应检班次逐台调 #43 的读法。
/// 想让各设备读到同一时刻的数据，就在只读可重复读事务里调（[`publish_if_changed`] 就这么做）。
pub fn build_config(db: &mut impl GenericClient, now: &FactoryTime) -> anyhow::Result<ConfigPayload> {
    let today = now.date_naive();
    let template_rows: Vec<(i64, String, i64)> = db
        .query("SELECT id, name, current_version FROM templates WHERE current_version IS NOT NULL ORDER BY id", &[])?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
        .collect::<anyhow::Result<_>>()?;
    let mut templates = Vec::with_capacity(template_rows.len());
    for (id, name, version) in template_rows {
        let items = current_items(db, id)?.unwrap_or_default();
        templates.push(config_template(id, name, version, items));
    }
    // ④ 最近 1–2 个班次的当前版：每个班次一条查询取全厂，按设备号分（同一班同设备若有多条当前版取编号最小的一条）
    let slots = recent_shift_slots(now);
    let mut received: Vec<HashMap<i64, (i64, String)>> = Vec::with_capacity(slots.len());
    for (day, shift) in slots {
        let mut by_device = HashMap::new();
        for row in db.query(
            "SELECT device_id, version, received_at FROM submissions WHERE biz_date=$1 AND shift_key=$2 AND record_state='current' ORDER BY device_id, id",
            &[&day.to_string(), &shift.key()],
        )? {
            by_device.entry(row.try_get::<_, i64>(0)?).or_insert((row.try_get(1)?, row.try_get(2)?));
        }
        received.push(by_device);
    }
    // ⑤ 未关闭异常项：一条查询取全厂，按设备分；同一开始时刻按点检项、编号排（与 SQLite 版走 idx_events_device 再按开始时刻排的结果一致）
    let mut open_items: HashMap<i64, Vec<ConfigOpenItem>> = HashMap::new();
    for row in db.query(
        "SELECT device_id, item_id, item_name, opened_at FROM abnormal_events WHERE state='open' AND void_state<>'voided' \
         ORDER BY device_id, opened_at COLLATE \"C\", item_id, id",
        &[],
    )? {
        open_items.entry(row.try_get(0)?).or_default().push(ConfigOpenItem {
            item_id: row.try_get(1)?,
            item_name: row.try_get(2)?,
            opened_at: row.try_get(3)?,
        });
    }
    let mut devices = Vec::new();
    for device in all_devices(db)?.into_iter().filter(|d| d.retired_at.is_none()) {
        let status_period = current_status_period(db, device.id, today)?;
        let shift_plan = shift_plan_on(db, device.id, today)?;
        let recent_shifts =
            slots.iter().zip(&received).map(|((day, shift), by_device)| recent_shift(*day, *shift, by_device.get(&device.id).cloned())).collect();
        let open = open_items.remove(&device.id).unwrap_or_default();
        devices.push(config_device(device, status_period, &shift_plan, recent_shifts, open));
    }
    let revoked_tokens = db
        .query(
            "SELECT h.token_hash, d.code, d.name, COALESCE(h.revoke_kind,'reissued'), h.revoked_at FROM qr_token_history h \
             JOIN devices d ON d.id=h.device_id WHERE h.revoked_at IS NOT NULL AND h.revoked_at COLLATE \"C\" >= $1 ORDER BY h.id",
            &[&revoked_cutoff(now)],
        )?
        .iter()
        .map(|row| {
            Ok(ConfigRevokedToken {
                token_hash: row.try_get(0)?,
                device_code: row.try_get(1)?,
                device_name: row.try_get(2)?,
                kind: row.try_get(3)?,
                revoked_at: row.try_get(4)?,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    // ⑥⑦ 采集端设置（#21）；⑦ #35 起按事业部各一个，下发按事业部的开关表（没有行的事业部采集端按关）
    let fault_tags = all_fault_tags(db)?;
    let abnormal_report_enabled = ConfigAbnormalReport::ByDivision(abnormal_report_switches(db)?);
    // ⑧ #68：本点检月生效的每班工作时间；带上它就是告诉采集端「补填的工时这边收得下」
    let month = ei_core::calendar::inspection_month_of(today);
    let shift_work_hours = Some(crate::sheets::pg::hours_for(&crate::sheets::pg::shift_hours_rows(db)?, &month));
    Ok(ConfigPayload { generated_at: moment_text(now), templates, devices, revoked_tokens, fault_tags, abnormal_report_enabled, shift_work_hours })
}

/// 最近一次发布的内容摘要（还没发过为 None）。
pub fn last_published_hash(db: &mut impl GenericClient) -> anyhow::Result<Option<String>> {
    Ok(db.query_opt("SELECT content_hash FROM config_publications ORDER BY id DESC LIMIT 1", &[])?.map(|row| row.try_get(0)).transpose()?)
}

/// 登记一次发布（短写事务体，只做库操作，可被整段重跑）：先拿发布咨询锁，再按「上次摘要与本次不同（或 force）」条件写入一条发布记录。
/// 写进了返回新记录编号；摘要已相同（别的执行者刚发过同一版）返回 None。
pub fn claim_publication(tx: &mut Transaction<'_>, hash: &str, filename: &str, force: bool) -> anyhow::Result<Option<i64>> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&PUBLISH_LOCK_KEY])?;
    // 拿到锁之后的这条语句是新快照（READ COMMITTED），看得见前一个执行者刚提交的记录
    let row = tx.query_opt(
        "INSERT INTO config_publications(content_hash, filename, published_at) SELECT $1, $2, $3 \
         WHERE $4 OR (SELECT content_hash FROM config_publications ORDER BY id DESC LIMIT 1) IS DISTINCT FROM $1 RETURNING id",
        &[&hash, &filename, &now_text(), &force],
    )?;
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// 封包写到发件箱的暂存名（与 `write_atomically` 同一个后缀，摆渡与导入端只认 `.pkg`，看不到它），写完落盘。返回暂存路径。
fn stage(directory: &Path, filename: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(directory)?;
    let path = directory.join(format!("{filename}{PARTIAL_SUFFIX}"));
    let written = std::fs::File::create(&path).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()
    });
    if let Err(error) = written {
        // 工单 #64：每次重发都换新文件名，磁盘满时不删半截文件会越堆越满
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

/// 删暂存文件（没轮到发布、或写事务失败时）；删不掉只记日志，`.part` 文件不会被摆渡带走。
fn discard(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        tracing::warn!("[配置下发] 删暂存配置包 {} 失败：{error}", path.display());
    }
}

/// 有变化（或 force）才生成配置包放进内→外发件箱，返回是否发了。口径同 SQLite 版；自己管事务，所以收 `&mut Client`。
/// 步骤：① 只读快照里拼装、算摘要（事务外）；摘要与上次相同且不 force 直接返回；② 封包写暂存（事务外）；
/// ③ 短写事务 [`claim_publication`]；④ 提交后把暂存挪正。挪正失败就删掉刚记的发布记录（下一轮按「有变化」重发）并报错。
pub fn publish_if_changed(config: &MainConfig, client: &mut Client, now: &FactoryTime, force: bool) -> anyhow::Result<bool> {
    let payload = {
        let mut snapshot = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let payload = build_config(&mut snapshot, now)?;
        snapshot.commit()?;
        payload
    };
    let hash = content_hash(&payload)?;
    if !force && last_published_hash(client)?.as_deref() == Some(hash.as_str()) {
        return Ok(false);
    }
    let (filename, data) = seal(config, &payload)?;
    let staged = stage(&config.config_outbox, &filename, &data)?;
    let claimed = match write_tx(client, "发布采集端配置包", |tx| claim_publication(tx, &hash, &filename, force)) {
        Ok(claimed) => claimed,
        Err(error) => {
            discard(&staged);
            return Err(error);
        }
    };
    let Some(publication_id) = claimed else {
        discard(&staged);
        return Ok(false);
    };
    if let Err(error) = std::fs::rename(&staged, config.config_outbox.join(&filename)) {
        discard(&staged);
        let undo = write_tx(client, "撤回未落盘的配置包发布记录", |tx| {
            tx.execute("DELETE FROM config_publications WHERE id=$1", &[&publication_id])?;
            Ok(())
        });
        if let Err(undo_error) = undo {
            tracing::error!("[配置下发] 配置包 {filename} 没放进发件箱，撤回发布记录 {publication_id} 也失败：{undo_error:#}");
        }
        return Err(anyhow::Error::new(error).context(format!("把配置包 {filename} 放进发件箱")));
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
