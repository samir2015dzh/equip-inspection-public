//! 调拨可见性（记录按固化归属过滤、调拨前历史）的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版并存，一次切换时并回）。
//! 口径同 SQLite 版（#4 第 8 条、#11 第 8 条）：入参检查、留痕文字、对账计算都调上一级的同一份代码。
//!
//! 写函数收 `Transaction`，在 `crate::pg::write_tx` 的事务体里调用。动设备档案（试点标签、调拨、调拨前历史授权）的，
//! 第一步锁这台设备，并在锁下重读档案再做检查（页面拿到的档案可能已被别人改过，比如两人同时调拨同一台）。

use super::{
    PaperSheet, ReconcileRow, ReconcileRun, Summary, check_reconcile_span, check_transfer, clip_pilot_tag, pilot_tag_detail, reconcile_ledger,
    run_detail, transfer_detail,
};
use crate::devices::Device;
use crate::pg::lock_device;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use ei_core::calendar::FactoryTime;
use postgres::{GenericClient, Transaction};
use std::collections::{BTreeSet, HashMap};

/// 「生成时固化了归属」的数据按记录归属过滤（口径同 SQLite 版 `record_scope_sql`）：返回 SQL 片段，参数追加进 args。
pub fn record_scope_sql(scope: &Scope, division_column: &str, device_column: &str, args: &mut SqlArgs) -> String {
    match &scope.divisions {
        None => String::new(),
        Some(list) if list.is_empty() => " AND FALSE".into(),
        Some(list) => {
            let mine = args.push(list.clone());
            format!(
                " AND ({division_column} = ANY({mine}) OR EXISTS (SELECT 1 FROM device_history_grants g \
                 WHERE g.device_id={device_column} AND g.revoked_at IS NULL AND g.division = ANY({mine})))"
            )
        }
    }
}

/// 某条固化归属为 division 的记录（设备 device_id）在 scope 下是否可见（单条访问用）。
pub fn record_visible(db: &mut impl GenericClient, scope: &Scope, division: &str, device_id: i64) -> anyhow::Result<bool> {
    let Some(list) = &scope.divisions else { return Ok(true) };
    if list.iter().any(|d| d == division) {
        return Ok(true);
    }
    if list.is_empty() {
        return Ok(false);
    }
    Ok(db
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE device_id=$1 AND division = ANY($2) AND revoked_at IS NULL)",
            &[&device_id, list],
        )?
        .try_get(0)?)
}

/// {设备 id: 最早可见日期}（口径同 SQLite 版 `visible_from_map`）。
/// SQLite 版逐台设备查两次；这里一条语句取齐（每台设备最近一次调入本人范围的调拨 + 是否已授权看调拨前历史）。
pub fn visible_from_map(db: &mut impl GenericClient, scope: &Scope, devices: &[Device]) -> anyhow::Result<HashMap<i64, NaiveDate>> {
    let mut result = HashMap::new();
    let Some(list) = &scope.divisions else { return Ok(result) };
    if list.is_empty() || devices.is_empty() {
        return Ok(result);
    }
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let rows = db.query(
        "SELECT DISTINCT ON (t.device_id) t.device_id, t.transferred_at, \
           EXISTS(SELECT 1 FROM device_history_grants g WHERE g.device_id=t.device_id AND g.revoked_at IS NULL AND g.division = ANY($2)) \
         FROM device_transfers t WHERE t.device_id = ANY($1) AND t.to_division = ANY($2) AND NOT (t.from_division = ANY($2)) \
         ORDER BY t.device_id, t.id DESC",
        &[&ids, list],
    )?;
    for row in rows {
        let (device_id, at, granted): (i64, String, bool) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let Some(since) = ei_core::calendar::parse_date(at.get(..10).unwrap_or_default()) else { continue };
        if !granted {
            result.insert(device_id, since);
        }
    }
    Ok(result)
}

/// 锁住设备并在锁下重读档案（不存在报错）。
fn lock_and_reload(tx: &mut Transaction<'_>, device_id: i64) -> anyhow::Result<Device> {
    lock_device(tx, device_id)?;
    crate::devices::pg::get_device(tx, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))
}

/// 设备现在的试点标签（没有为 None）。
pub fn pilot_tag_of(db: &mut impl GenericClient, device_id: i64) -> anyhow::Result<Option<String>> {
    Ok(db
        .query_opt("SELECT pilot_tag FROM devices WHERE id=$1", &[&device_id])?
        .and_then(|row| row.get::<_, Option<String>>(0))
        .filter(|tag| !tag.is_empty()))
}

/// 设/清试点标签（留空即移出试点），留痕。返回新标签。先锁这台设备，留痕里的「改前」是锁下读到的。
pub fn set_pilot_tag(tx: &mut Transaction<'_>, device: &Device, tag: &str, actor: &str) -> anyhow::Result<Option<String>> {
    let new_tag = clip_pilot_tag(tag);
    lock_device(tx, device.id)?;
    let previous = pilot_tag_of(tx, device.id)?;
    tx.execute("UPDATE devices SET pilot_tag=$1 WHERE id=$2", &[&new_tag, &device.id])?;
    audit(tx, actor, "设试点标签", &pilot_tag_detail(device, previous.as_deref(), new_tag.as_deref()))?;
    Ok(new_tag)
}

/// 已在用的全部试点标签（对账页下拉用，按字节序与 SQLite 版一致）。
pub fn pilot_tags(db: &mut impl GenericClient) -> anyhow::Result<Vec<String>> {
    Ok(db
        .query(
            "SELECT DISTINCT pilot_tag COLLATE \"C\" AS tag FROM devices WHERE pilot_tag IS NOT NULL AND pilot_tag<>'' ORDER BY tag",
            &[],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// 带某试点标签的在用设备（对账范围，按编号字节序）。
pub fn devices_with_tag(db: &mut impl GenericClient, tag: &str) -> anyhow::Result<Vec<i64>> {
    Ok(db
        .query("SELECT id FROM devices WHERE pilot_tag=$1 AND retired_at IS NULL ORDER BY code COLLATE \"C\"", &[&tag])?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// 调拨到另一个事业部。先锁设备并在锁下重读档案，按锁下的归属检查与留痕：两人同时把同一台调去同一处，
/// 后到的看见「与现在相同」被拒，调拨记录只有一条。不合要求返回 Err（文字当场显示）。
pub fn transfer_device(tx: &mut Transaction<'_>, device: &Device, to_division: &str, to_team: &str, reason: &str, actor: &str) -> anyhow::Result<()> {
    let device = lock_and_reload(tx, device.id)?;
    let (to_division, to_team, reason) = check_transfer(&device, to_division, to_team, reason)?;
    tx.execute(
        "INSERT INTO device_transfers(device_id, from_division, from_team, to_division, to_team, transferred_at, transferred_by, reason) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&device.id, &device.division, &device.team, &to_division, &to_team, &now_text(), &actor, &reason],
    )?;
    if !to_team.is_empty() {
        // 调入事业部还没有这个班组就一并建上（班组只是分组与统计维度，业务规格 第 9 条）
        tx.execute(
            "INSERT INTO teams(name, division, leader, created_by, created_at) VALUES ($1,$2,'',$3,$4) ON CONFLICT (division, name) DO NOTHING",
            &[&to_team, &to_division, &actor, &now_text()],
        )?;
    }
    tx.execute("UPDATE devices SET division=$1, team=$2 WHERE id=$3", &[&to_division, &to_team, &device.id])?;
    audit(tx, actor, "设备调拨", &transfer_detail(&device, to_division, to_team, &reason))?;
    Ok(())
}

/// 授权某事业部查看该设备调拨前的历史记录。先锁设备再查重：两人同时授权同一事业部只成一条。
pub fn grant_history(tx: &mut Transaction<'_>, device: &Device, division: &str, actor: &str) -> anyhow::Result<()> {
    let division = division.trim();
    anyhow::ensure!(!division.is_empty(), "请选择事业部");
    lock_device(tx, device.id)?;
    let already: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE device_id=$1 AND division=$2 AND revoked_at IS NULL)",
            &[&device.id, &division],
        )?
        .get(0);
    anyhow::ensure!(!already, "{division} 已有查看 {} 调拨前历史的授权", device.code);
    tx.execute(
        "INSERT INTO device_history_grants(device_id, division, granted_by, granted_at) VALUES ($1,$2,$3,$4)",
        &[&device.id, &division, &actor, &now_text()],
    )?;
    audit(tx, actor, "授权调拨前历史可见", &format!("{}（device_id={}）→ {division}", device.code, device.id))?;
    Ok(())
}

/// 撤销一条调拨前历史可见授权：条件更新（仍未撤销）`RETURNING`，两人同时撤只成一次、只留一条痕。
pub fn revoke_history_grant(tx: &mut Transaction<'_>, device: &Device, grant_id: i64, actor: &str) -> anyhow::Result<String> {
    let Some(row) = tx.query_opt(
        "UPDATE device_history_grants SET revoked_by=$1, revoked_at=$2 WHERE id=$3 AND device_id=$4 AND revoked_at IS NULL RETURNING division",
        &[&actor, &now_text(), &grant_id, &device.id],
    )?
    else {
        anyhow::bail!("这条授权已撤销或不存在")
    };
    let division: String = row.get(0);
    audit(tx, actor, "撤销调拨前历史可见权", &format!("{}（device_id={}）：{division}", device.code, device.id))?;
    Ok(division)
}

/// 逐「设备 × 班次」对账，返回（汇总, 逐条结果）。只读，不落库；系统一侧的异常项按设备与日期范围一条语句取齐。
pub fn reconcile(
    db: &mut impl GenericClient,
    devices: Vec<Device>,
    first_day: NaiveDate,
    last_day: NaiveDate,
    paper: &PaperSheet,
    now: &FactoryTime,
) -> anyhow::Result<(Summary, Vec<ReconcileRow>)> {
    check_reconcile_span(first_day, last_day)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let ledger = crate::ledger::pg::load(db, devices, first_day, last_day)?;
    let mut items: HashMap<i64, BTreeSet<String>> = HashMap::new();
    for row in db.query(
        "SELECT si.submission_id, si.item_name FROM submission_items si JOIN submissions s ON s.id=si.submission_id \
         WHERE s.device_id = ANY($1) AND s.biz_date BETWEEN $2 AND $3 AND si.status='abnormal'",
        &[&ids, &first_day.to_string(), &last_day.to_string()],
    )? {
        items.entry(row.get(0)).or_default().insert(row.get(1));
    }
    reconcile_ledger(&ledger, first_day, last_day, paper, now, |submission_id| {
        Ok(submission_id.and_then(|id| items.get(&id).cloned()).unwrap_or_default())
    })
}

/// 存一次对账结果并留痕，返回对账编号。
#[allow(clippy::too_many_arguments)]
pub fn save_run(
    tx: &mut Transaction<'_>,
    scope_text: &str,
    first_day: NaiveDate,
    last_day: NaiveDate,
    filename: &str,
    summary: &Summary,
    rows: &[ReconcileRow],
    actor: &str,
) -> anyhow::Result<i64> {
    let run_id: i64 = tx
        .query_one(
            "INSERT INTO pilot_reconciliations(scope_text, first_day, last_day, filename, summary_json, rows_json, created_by, created_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[
                &scope_text,
                &first_day.to_string(),
                &last_day.to_string(),
                &filename,
                &serde_json::to_string(summary)?,
                &serde_json::to_string(rows)?,
                &actor,
                &now_text(),
            ],
        )?
        .get(0);
    audit(tx, actor, "纸电双轨对账", &run_detail(run_id, scope_text, first_day, last_day, summary))?;
    Ok(run_id)
}

/// 取一次对账（不存在返回 None）。
pub fn load_run(db: &mut impl GenericClient, run_id: i64) -> anyhow::Result<Option<(ReconcileRun, Summary, Vec<ReconcileRow>)>> {
    let Some(row) = db.query_opt(
        "SELECT id, scope_text, first_day, last_day, COALESCE(filename, ''), created_by, created_at, summary_json, rows_json \
         FROM pilot_reconciliations WHERE id=$1",
        &[&run_id],
    )?
    else {
        return Ok(None);
    };
    let run = ReconcileRun {
        id: row.get(0),
        scope_text: row.get(1),
        first_day: row.get(2),
        last_day: row.get(3),
        filename: row.get(4),
        created_by: row.get(5),
        created_at: row.get(6),
    };
    Ok(Some((run, serde_json::from_str(row.get::<_, &str>(7))?, serde_json::from_str(row.get::<_, &str>(8))?)))
}
