//! 设备治理批量动作的 PostgreSQL 版（工单 #43）：批量免检与提前终止、后台批量申报、事后补报与超限通知、
//! 批量设应检班次与批量归属班组、设备名单导出。
//!
//! 口径见上一级 `crate::exemption_batches`：入参检查、拒绝文字、留痕与通知文字都调上一级的同一份代码，
//! 这里只换读写库的写法。被规则拒绝时返回的错误里装的是 `BatchError::Refused`（用 [`refusal`] 取出提示文字），
//! 其他错误照常是库错误。
//!
//! 并发口径（写操作规矩一、二、三）：
//!   - 每个写函数都是一个 `crate::pg::write_tx` 事务体：可整段重跑，里面不做不可重做的外部动作。
//!   - 动设备点检账（shift_exceptions、missed_shift_verdicts）的事务，第一步 `lock_devices` 按设备号升序一次锁齐，
//!     「这一班是否已有有效例外」在锁下读——shift_exceptions 没有唯一约束，两批免检同时覆盖同一台同一班，
//!     后到的在设备锁上排队，拿到锁后看见先到的那条，记为跳过，不会生成两条。
//!   - 多台设备的批量写一次锁齐、一条语句批量插入（`unnest`），不逐台各开事务，也不逐条往返。
//!   - 提前终止按条件更新（`revoked_at IS NULL`）并核对行数：两人同时终止同一批，后到的什么都撤不到、被拒，终止记录只有一条。
//!   - 与模板发布不交叉：模板发布只锁草稿行与模板行、不锁设备（见 template_drafts::pg），两边没有锁顺序可言，不会互等成环。

use super::{
    BackfillOutcome, BatchDevice, BatchError, BatchOverview, REVOKE_NOTE_PREFIX, Termination, aggregate_backfill,
    backfill_alert_threshold, backfill_notice_key, backfill_overturn_detail, backfill_precheck, backfill_state_check, check_backfill_input,
    check_create, check_declare_many, check_shift_plan, check_terminate, create_detail, declare_detail, device_list_bytes, device_list_row,
    over_limit_notice, scope_name, shift_label_text, shift_plan_detail, stored_shift_label, team_detail, team_missing_text, terminate_detail,
    terminate_targets, BatchCreated,
};
use crate::devices::Device;
use crate::ledger::{EXCEPTION_SOURCE_BACKEND, EXCEPTION_SOURCE_BACKFILL, ShiftState};
use crate::pg::{lock_device, lock_devices, write_tx};
use crate::store::now_text;
use crate::store::pg::{audit, notify};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, Shift, inspection_month_of};
use postgres::{Client, GenericClient, Transaction};
use std::collections::{HashMap, HashSet};

/// 被规则拒绝时的提示文字（页面当场显示）；库错误等返回 None。
pub fn refusal(error: &anyhow::Error) -> Option<&str> {
    match error.downcast_ref::<BatchError>() {
        Some(BatchError::Refused(text)) => Some(text),
        _ => None,
    }
}

/// 一批（设备, 业务日, 班次）里已有有效（未撤销）例外的那些，一条语句取齐。调用方先锁这些设备。
fn active_exceptions(tx: &mut Transaction<'_>, device_ids: &[i64], days: &[String]) -> anyhow::Result<HashSet<(i64, String, String)>> {
    Ok(tx
        .query(
            "SELECT device_id, biz_date, shift_key FROM shift_exceptions WHERE device_id = ANY($1) AND biz_date = ANY($2) AND revoked_at IS NULL",
            &[&device_ids, &days],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2)))
        .collect())
}

/// 批量插入班次例外（固化申报当时的事业部/班组归属，#4 第 8 条），一条语句。
fn insert_exceptions(
    tx: &mut Transaction<'_>,
    plan: &[(&Device, NaiveDate, Shift)],
    reason: &str,
    actor: &str,
    source: &str,
    batch_id: Option<i64>,
) -> anyhow::Result<()> {
    if plan.is_empty() {
        return Ok(());
    }
    let ids: Vec<i64> = plan.iter().map(|(d, ..)| d.id).collect();
    let days: Vec<String> = plan.iter().map(|(_, day, _)| day.to_string()).collect();
    let keys: Vec<&str> = plan.iter().map(|(.., shift)| shift.key()).collect();
    // 归属按班次那天设备归谁：补报的班次可能在调拨之前。绝大多数设备没调拨过，不用逐班去查
    let moved: HashSet<i64> = tx.query("SELECT DISTINCT device_id FROM device_transfers WHERE device_id = ANY($1)", &[&ids])?.iter().map(|row| row.get(0)).collect();
    let mut units = Vec::with_capacity(plan.len());
    for (device, day, _) in plan {
        units.push(if moved.contains(&device.id) { crate::pilot::pg::unit_on(tx, device, *day)? } else { (device.division.clone(), device.team.clone()) });
    }
    let (divisions, teams): (Vec<String>, Vec<String>) = units.into_iter().unzip();
    tx.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team, batch_id) \
         SELECT u.device_id, u.biz_date, u.shift_key, $4, $5, $6, $7, u.division, u.team, $8 \
         FROM unnest($1::bigint[], $2::text[], $3::text[], $9::text[], $10::text[]) WITH ORDINALITY AS u(device_id, biz_date, shift_key, division, team, n) \
         ORDER BY u.n",
        &[&ids, &days, &keys, &reason, &actor, &now_text(), &source, &batch_id, &divisions, &teams],
    )?;
    Ok(())
}

/// 锁齐设备后，在锁下重读仍在用的设备号（锁之前可能刚好被停用）。
fn lock_in_use(tx: &mut Transaction<'_>, device_ids: &[i64]) -> anyhow::Result<HashSet<i64>> {
    let locked = lock_devices(tx, device_ids)?;
    Ok(tx
        .query("SELECT id FROM devices WHERE id = ANY($1) AND retired_at IS NULL", &[&locked])?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

// ---------------------------------------------------------------------------------------------
// 批量免检申报与提前终止（#11 第 4 条）
// ---------------------------------------------------------------------------------------------

/// 生成一批免检（规则见上一级模块说明）。一个写事务：先锁齐设备，被拒绝时什么都不留。
#[allow(clippy::too_many_arguments)]
pub fn create_batch(
    client: &mut Client,
    devices: &[Device],
    scope_kind: &str,
    scope_text: &str,
    first: (NaiveDate, Shift),
    last: (NaiveDate, Shift),
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<BatchCreated> {
    let (candidates, shifts) = check_create(devices, first, last, reason, now)?;
    let ids: Vec<i64> = candidates.iter().map(|d| d.id).collect();
    let mut days: Vec<String> = shifts.iter().map(|(day, _)| day.to_string()).collect();
    days.dedup();
    write_tx(client, "批量免检申报", |tx| {
        let in_use = lock_in_use(tx, &ids)?;
        let devices: Vec<&Device> = candidates.iter().copied().filter(|d| in_use.contains(&d.id)).collect();
        if devices.is_empty() {
            return Err(BatchError::Refused("所选范围内没有在用设备".into()).into());
        }
        let existing = active_exceptions(tx, &ids, &days)?;
        let mut planned = HashSet::new();
        let mut plan = Vec::new();
        let mut skipped = 0;
        for device in &devices {
            for (day, shift) in &shifts {
                let key = (device.id, day.to_string(), shift.key().to_string());
                if existing.contains(&key) || !planned.insert(key) {
                    skipped += 1;
                } else {
                    plan.push((*device, *day, *shift));
                }
            }
        }
        let created = plan.len() as i64;
        let batch_id: i64 = tx
            .query_one(
                "INSERT INTO exemption_batches(scope_kind, scope_text, first_date, first_shift, last_date, last_shift, reason, \
                 device_count, shift_count, skipped_count, created_by, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING id",
                &[
                    &scope_kind,
                    &scope_text,
                    &first.0.to_string(),
                    &first.1.key(),
                    &last.0.to_string(),
                    &last.1.key(),
                    &reason,
                    &(devices.len() as i64),
                    &created,
                    &skipped,
                    &actor,
                    &now_text(),
                ],
            )?
            .get(0);
        insert_exceptions(tx, &plan, reason, actor, EXCEPTION_SOURCE_BACKEND, Some(batch_id))?;
        audit(tx, actor, "批量免检申报", &create_detail(batch_id, scope_text, devices.len(), first, last, shifts.len(), created, skipped, reason))?;
        Ok(BatchCreated { batch_id, device_count: devices.len(), shift_span: shifts.len(), created, skipped })
    })
}

/// 批次里涉及的设备编号（去重，升序）。
pub fn batch_device_ids(db: &mut impl GenericClient, batch_id: i64) -> anyhow::Result<Vec<i64>> {
    Ok(db
        .query("SELECT DISTINCT device_id FROM shift_exceptions WHERE batch_id=$1 ORDER BY device_id", &[&batch_id])?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// 批次是否存在。
pub fn batch_exists(db: &mut impl GenericClient, batch_id: i64) -> anyhow::Result<bool> {
    Ok(db.query_one("SELECT EXISTS(SELECT 1 FROM exemption_batches WHERE id=$1)", &[&batch_id])?.get(0))
}

/// 提前终止（产线提前复工）：自 from（含）起撤销该批次（device_id 给定时只撤这一台）的免检，返回撤销条数。
/// 先锁批次涉及的设备，在锁下挑出要撤的例外，再按「仍未撤销」条件更新并核对行数。
pub fn terminate(
    client: &mut Client,
    batch_id: i64,
    device_id: Option<i64>,
    from: (NaiveDate, Shift),
    note: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<i64> {
    if !batch_exists(client, batch_id)? {
        return Err(BatchError::Refused("批次不存在".into()).into());
    }
    let note = check_terminate(note, from, now)?;
    write_tx(client, "批量免检提前终止", |tx| {
        // 批次涉及哪些设备在生成时就定了（之后只撤销、不再加），先读后锁不会漏
        let devices = match device_id {
            Some(id) => vec![id],
            None => batch_device_ids(tx, batch_id)?,
        };
        lock_devices(tx, &devices)?;
        let rows: Vec<(i64, String, String)> = tx
            .query(
                "SELECT id, biz_date, shift_key FROM shift_exceptions WHERE batch_id=$1 AND revoked_at IS NULL AND ($2::bigint IS NULL OR device_id=$2) \
                 ORDER BY id",
                &[&batch_id, &device_id],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
        let targets = terminate_targets(rows, from)?;
        let moment = now_text();
        let revoke_note = format!("{REVOKE_NOTE_PREFIX}{note}");
        let changed = tx.execute(
            "UPDATE shift_exceptions SET revoked_at=$1, revoked_by=$2, revoke_note=$3 WHERE id = ANY($4) AND revoked_at IS NULL",
            &[&moment, &actor, &revoke_note, &targets],
        )?;
        anyhow::ensure!(changed as usize == targets.len(), "提前终止：应撤销 {} 条，实际改到 {changed} 条", targets.len());
        tx.execute(
            "INSERT INTO exemption_terminations(batch_id, device_id, from_date, from_shift, revoked_count, note, terminated_by, terminated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
            &[&batch_id, &device_id, &from.0.to_string(), &from.1.key(), &(targets.len() as i64), &note, &actor, &moment],
        )?;
        audit(tx, actor, "批量免检提前终止", &terminate_detail(batch_id, device_id, from, targets.len(), note))?;
        Ok(targets.len() as i64)
    })
}

/// 与这些设备有关的批次一共几批（批次概览分页用）。
pub fn batch_total(db: &mut impl GenericClient, device_ids: &[i64]) -> anyhow::Result<i64> {
    Ok(db.query_one("SELECT COUNT(DISTINCT batch_id) FROM shift_exceptions WHERE device_id = ANY($1) AND batch_id IS NOT NULL", &[&device_ids])?.try_get(0)?)
}

/// 当前账号可见设备涉及的批次（新的在前），带每批的有效/已撤销条数、涉及设备与终止记录。
/// 不逐批往返：批次、计数、设备、终止记录各一条语句按批次号集合取齐。
pub fn batch_overview(db: &mut impl GenericClient, device_ids: &[i64], limit: i64, offset: i64) -> anyhow::Result<Vec<BatchOverview>> {
    if device_ids.is_empty() {
        return Ok(Vec::new());
    }
    let batches = db.query(
        "SELECT b.id, b.scope_kind, b.scope_text, b.first_date, b.first_shift, b.last_date, b.last_shift, b.reason, \
         b.device_count, b.shift_count, b.skipped_count, b.created_by, b.created_at FROM exemption_batches b \
         WHERE b.id IN (SELECT batch_id FROM shift_exceptions WHERE device_id = ANY($1) AND batch_id IS NOT NULL) \
         ORDER BY b.id DESC LIMIT $2 OFFSET $3",
        &[&device_ids, &limit, &offset],
    )?;
    let batch_ids: Vec<i64> = batches.iter().map(|row| row.get(0)).collect();
    let counts: HashMap<i64, (i64, i64)> = db
        .query(
            "SELECT batch_id, count(*) FILTER (WHERE revoked_at IS NULL), count(*) FILTER (WHERE revoked_at IS NOT NULL) \
             FROM shift_exceptions WHERE batch_id = ANY($1) AND device_id = ANY($2) GROUP BY batch_id",
            &[&batch_ids, &device_ids],
        )?
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2))))
        .collect();
    let mut devices: HashMap<i64, Vec<BatchDevice>> = HashMap::new();
    for row in db.query(
        "SELECT DISTINCT e.batch_id, d.id, d.code, d.name, d.code AS sort_code FROM shift_exceptions e JOIN devices d ON d.id=e.device_id \
         WHERE e.batch_id = ANY($1) AND e.device_id = ANY($2) ORDER BY e.batch_id, sort_code",
        &[&batch_ids, &device_ids],
    )? {
        devices.entry(row.get(0)).or_default().push(BatchDevice { id: row.get(1), code: row.get(2), name: row.get(3) });
    }
    let mut terminations: HashMap<i64, Vec<Termination>> = HashMap::new();
    for row in db.query(
        "SELECT t.batch_id, d.code, t.from_date, t.from_shift, t.revoked_count, t.note, t.terminated_by, t.terminated_at \
         FROM exemption_terminations t LEFT JOIN devices d ON d.id=t.device_id \
         WHERE t.batch_id = ANY($1) AND (t.device_id IS NULL OR t.device_id = ANY($2)) ORDER BY t.batch_id, t.id", // 只列看得到的设备，整批终止的都列
        &[&batch_ids, &device_ids],
    )? {
        terminations.entry(row.get(0)).or_default().push(Termination {
            device_code: row.get(1),
            from_label: stored_shift_label(row.get(2), row.get(3)),
            revoked_count: row.get(4),
            note: row.get(5),
            terminated_by: row.get(6),
            terminated_at: row.get(7),
        });
    }
    Ok(batches
        .iter()
        .map(|row| {
            let id: i64 = row.get(0);
            let (active, revoked) = counts.get(&id).copied().unwrap_or((0, 0));
            let (first_date, first_shift): (String, String) = (row.get(3), row.get(4));
            let (last_date, last_shift): (String, String) = (row.get(5), row.get(6));
            BatchOverview {
                id,
                scope_name: scope_name(row.get(1)).to_string(),
                scope_text: row.get(2),
                first_label: stored_shift_label(&first_date, &first_shift),
                last_label: stored_shift_label(&last_date, &last_shift),
                first_date,
                reason: row.get(7),
                device_count: row.get(8),
                shift_count: row.get(9),
                skipped_count: row.get(10),
                created_by: row.get(11),
                created_at: row.get(12),
                active,
                revoked,
                devices: devices.remove(&id).unwrap_or_default(),
                terminations: terminations.remove(&id).unwrap_or_default(),
            }
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// 后台「多台 × 多天 × 多班」批量申报例外（业务规格 第 10 条）
// ---------------------------------------------------------------------------------------------

/// 后台批量申报尚未结束的班次例外：返回（生成条数, 已有例外跳过条数）。一个写事务，先锁齐设备。
#[allow(clippy::too_many_arguments)]
pub fn declare_many(
    client: &mut Client,
    devices: &[Device],
    first_day: NaiveDate,
    last_day: NaiveDate,
    shifts: &[Shift],
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<(i64, i64)> {
    let days = check_declare_many(devices, first_day, last_day, shifts, now)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let day_texts: Vec<String> = days.iter().map(|d| d.to_string()).collect();
    write_tx(client, "后台申报班次例外", |tx| {
        lock_devices(tx, &ids)?;
        let existing = active_exceptions(tx, &ids, &day_texts)?;
        let mut planned = HashSet::new();
        let mut plan = Vec::new();
        let mut skipped = 0;
        for device in devices {
            for day in &days {
                for shift in shifts {
                    // 同一班已有有效例外的不重复生成（判定只认一条，重复只会让清单变脏）；同一请求里重复勾选的也只生成一条
                    let key = (device.id, day.to_string(), shift.key().to_string());
                    if existing.contains(&key) || !planned.insert(key) {
                        skipped += 1;
                    } else {
                        plan.push((device, *day, *shift));
                    }
                }
            }
        }
        let created = plan.len() as i64;
        insert_exceptions(tx, &plan, reason, actor, EXCEPTION_SOURCE_BACKEND, None)?;
        audit(tx, actor, "后台申报班次例外", &declare_detail(devices.len(), first_day, last_day, shifts, reason, created, skipped))?;
        Ok((created, skipped))
    })
}

// ---------------------------------------------------------------------------------------------
// 事后补报与补报超限通知（#4 第 3 条，Q8）
// ---------------------------------------------------------------------------------------------

/// 某设备某点检月内的事后补报次数（按班次归属日期落在点检月内计）。
pub fn backfill_count(db: &mut impl GenericClient, device_id: i64, day: NaiveDate) -> anyhow::Result<i64> {
    let month = inspection_month_of(day);
    Ok(db
        .query_one(
            "SELECT count(*) FROM shift_exceptions WHERE device_id=$1 AND source=$2 AND biz_date BETWEEN $3 AND $4",
            &[&device_id, &EXCEPTION_SOURCE_BACKFILL, &month.first_day.to_string(), &month.last_day.to_string()],
        )?
        .get(0))
}

/// 事后补报一台设备一天里选中的已结束班次（规则见上一级）。一个写事务：先锁这台设备，在锁下逐班判定；
/// 任一个班次不能补报整批回滚；全部成立后按点检月累计次数判断是否通知设备管理部门（去重键防重复）。
pub fn backfill_exceptions(
    client: &mut Client,
    device: &Device,
    day: NaiveDate,
    shifts: &[Shift],
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<BackfillOutcome> {
    let reason = check_backfill_input(shifts, reason)?;
    write_tx(client, "事后补报班次例外", |tx| {
        lock_device(tx, device.id)?;
        let mut labels = Vec::new();
        for shift in shifts {
            let label = backfill_precheck(device, day, *shift, now)?;
            // 在设备锁下读台账：同一班的导入、改判、别的补报都先锁这台设备，读到的就是此刻的结论
            let ledger = crate::ledger::pg::load(tx, vec![device.clone()], day, day)?;
            let state = ledger.state(device, day, *shift, now);
            backfill_state_check(&label, state)?;
            if state == ShiftState::Missing || state == ShiftState::FerryFailed {
                let verdict_state = if state == ShiftState::FerryFailed {
                    crate::ledger::VERDICT_STATE_FERRY_FAILED
                } else {
                    crate::ledger::VERDICT_STATE_MISSING
                };
                // 先把原结论（漏检或摆渡失败待核）冻结留下来，再改记（#4 第 3 条② / #30②：原结论不删，改记过程留痕可查）
                tx.execute(
                    "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) VALUES ($1,$2,$3,$4,$5,$6,$7) \
                     ON CONFLICT (device_id, biz_date, shift_key) DO NOTHING",
                    &[&device.id, &day.to_string(), &shift.key(), &now_text(), &device.division, &device.team, &verdict_state],
                )?;
            }
            insert_exceptions(tx, &[(device, day, *shift)], &reason, actor, EXCEPTION_SOURCE_BACKFILL, None)?;
            crate::ledger::pg::overturn_verdict(
                tx,
                device.id,
                &day.to_string(),
                *shift,
                ShiftState::ExemptBackfilled.label().0,
                &backfill_overturn_detail(actor, &reason),
                actor,
            )?;
            audit(tx, actor, "事后补报班次例外", &format!("{label}：{reason}"))?;
            labels.push(shift_label_text(day, *shift));
        }
        let month_count = backfill_count(tx, device.id, day)?;
        let mut notified = false;
        let threshold = backfill_alert_threshold();
        if month_count >= threshold {
            // 去重键是「设备 + 点检月」，这台设备已在锁下，先查后插不会被别人插队
            let key = backfill_notice_key(device.id, day);
            let already: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM notifications WHERE dedupe_key=$1)", &[&key])?.get(0);
            if !already {
                let (title, body) = over_limit_notice(device, day, month_count, threshold, &labels, &reason);
                notify(tx, crate::store::NOTICE_BACKFILL_OVER_LIMIT, &title, &body, Some(device.id), Some(&device.division), Some(&key))?;
                notified = true;
            }
        }
        Ok(BackfillOutcome { labels, month_count, notified })
    })
}

/// 点检月内事后补报次数统计：（按设备 [(设备, 次数)]，按事业部/班组（固化归属）[(事业部, 班组, 次数)]），多的在前。
#[allow(clippy::type_complexity)]
pub fn backfill_statistics(
    db: &mut impl GenericClient,
    visible: &[Device],
    day: NaiveDate,
) -> anyhow::Result<(Vec<(Device, i64)>, Vec<(String, String, i64)>)> {
    let month = inspection_month_of(day);
    let devices: HashMap<i64, &Device> = visible.iter().map(|d| (d.id, d)).collect();
    let ids: Vec<i64> = devices.keys().copied().collect();
    let rows: Vec<(i64, String, String, i64)> = db
        .query(
            "SELECT device_id, division, team, count(*) FROM shift_exceptions WHERE source=$1 AND biz_date BETWEEN $2 AND $3 AND device_id = ANY($4) \
             GROUP BY device_id, division, team",
            &[&EXCEPTION_SOURCE_BACKFILL, &month.first_day.to_string(), &month.last_day.to_string(), &ids],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    Ok(aggregate_backfill(&devices, rows))
}

// ---------------------------------------------------------------------------------------------
// 批量设应检班次与批量归属班组（业务规格 第 9 条）
// ---------------------------------------------------------------------------------------------

/// 批量设应检班次：一个写事务锁齐设备后逐台登记变更（逐台留痕），只对生效日（含）之后生效。返回台数。
#[allow(clippy::too_many_arguments)]
pub fn batch_set_shift_plan(
    client: &mut Client,
    devices: &[Device],
    scope_text: &str,
    plan: &str,
    effective: NaiveDate,
    today: NaiveDate,
    note: &str,
    actor: &str,
) -> anyhow::Result<usize> {
    let note = check_shift_plan(devices, scope_text, plan, effective, today, note)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    write_tx(client, "批量设置应检班次", |tx| {
        lock_devices(tx, &ids)?;
        for device in devices {
            crate::devices::pg::set_shift_plan(tx, device.id, plan, effective, actor, &note)?;
        }
        audit(tx, actor, "批量设置应检班次", &shift_plan_detail(scope_text, devices.len(), effective, plan))?;
        Ok(devices.len())
    })
}

/// 批量归属/改归属班组（team 为空 = 取消归属）：班组须在每台设备所属事业部下已建好，否则整批不改。返回台数。
pub fn batch_set_team(client: &mut Client, devices: &[Device], scope_text: &str, team: &str, actor: &str) -> anyhow::Result<usize> {
    if devices.is_empty() {
        return Err(BatchError::Refused("没有选中任何设备".into()).into());
    }
    let team = team.trim();
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let divisions: Vec<&str> = devices.iter().map(|d| d.division.as_str()).collect();
    write_tx(client, "批量归属班组", |tx| {
        lock_devices(tx, &ids)?;
        if !team.is_empty() {
            // 一条语句查出班组在哪些事业部下已建好（在设备锁下核对，核对到改之间班组不会被这批设备以外的动作影响判定）
            let having: HashSet<String> = tx
                .query("SELECT division FROM teams WHERE name=$1 AND division = ANY($2)", &[&team, &divisions])?
                .iter()
                .map(|row| row.get(0))
                .collect();
            let wrong: Vec<String> = devices.iter().filter(|d| !having.contains(&d.division)).map(|d| d.code.clone()).collect();
            if !wrong.is_empty() {
                return Err(BatchError::Refused(team_missing_text(team, &wrong)).into());
            }
        }
        for device in devices {
            crate::devices::pg::set_team(tx, device.id, team, actor)?;
        }
        audit(tx, actor, "批量归属班组", &team_detail(scope_text, devices.len(), team))?;
        Ok(devices.len())
    })
}

// ---------------------------------------------------------------------------------------------
// 设备名单导出与导入批次发起人
// ---------------------------------------------------------------------------------------------

/// 设备名单导出（列同导入模板）：应检班次、状态取 today 的现行值，绑定模板写模板名。
/// 只读；三条语句按设备号集合取齐（`DISTINCT ON` 取每台当天生效的那条），不逐台往返。
pub fn device_list_workbook(db: &mut impl GenericClient, devices: &[Device], today: NaiveDate) -> anyhow::Result<Vec<u8>> {
    let names: HashMap<i64, String> = db.query("SELECT id, name FROM templates", &[])?.iter().map(|row| (row.get(0), row.get(1))).collect();
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let text = today.to_string();
    // 与 `devices::pg::shift_plan_on` 同口径：生效日 ≤ 当天里生效日最晚、同日取后登记的
    let plans: HashMap<i64, String> = db
        .query(
            "SELECT DISTINCT ON (device_id) device_id, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) AND effective_date <= $2 \
             ORDER BY device_id, effective_date DESC, id DESC",
            &[&ids, &text],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    // 与 `devices::pg::status_on` 同口径：覆盖当天的区间里取最后登记的，没有即在用
    let statuses: HashMap<i64, String> = db
        .query(
            "SELECT DISTINCT ON (device_id) device_id, status FROM device_status_periods WHERE device_id = ANY($1) AND first_day <= $2 \
             AND (last_day IS NULL OR last_day >= $2) ORDER BY device_id, id DESC",
            &[&ids, &text],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let profiles = crate::device_profile::pg::load_many(db, &ids)?;
    let no_profile = Default::default();
    let rows: Vec<[String; 13]> = devices
        .iter()
        .map(|device| {
            let status = statuses.get(&device.id).cloned().unwrap_or_else(|| crate::devices::STATUS_IN_USE.to_string());
            device_list_row(device, plans.get(&device.id).map(String::as_str).unwrap_or_default(), status, &names, profiles.get(&device.id).unwrap_or(&no_profile))
        })
        .collect();
    device_list_bytes(&rows)
}

/// 导入批次的发起人与文件名（不存在返回 None）。
pub fn import_batch_creator(db: &mut impl GenericClient, batch_id: i64) -> anyhow::Result<Option<(String, String)>> {
    Ok(db
        .query_opt("SELECT created_by, filename FROM device_import_batches WHERE id=$1", &[&batch_id])?
        .map(|row| (row.get(0), row.get(1))))
}

