//! 判定引擎的 PostgreSQL 版（工单 #42）：台账读入、完成情况统计、漏检冻结、迟交改判、班次免检申报。
//!
//! 口径与 SQLite 版（`crate::ledger`）逐条一致：台账换算（`ShiftLedger::take_*`）、逐班判定（`ShiftLedger::state`）、
//! 统计（`tally_ledger`）、待冻结班次（`unfrozen_in_ledger`）、冻结范围、申报检查都用上一级的同一份代码，这里只换读写库的写法。
//! 时刻、业务日都是文本，比较与排序一律 `COLLATE "C"`（按字节序，与 SQLite 一致）。
//!
//! 读：台账一次按设备号集合（`device_id = ANY($1)`）每张表查一次，而不是逐台设备各查五次；同一台设备内的行序与 SQLite 版相同。
//!
//! 漏检冻结的并发口径（工单 #42 第 5 条；写操作规矩三、五、七）：
//!   1. 事务外计算：在一个只读的可重复读事务里（一致的快照，不占任何写锁）算出要冻结的（设备, 业务日, 班次）；
//!   2. 按设备号升序分小批（每批 [`FREEZE_BATCH_DEVICES`] 台），每批一个短写事务 [`freeze_batch`]：第一步 `lock_devices`
//!      锁这批设备，在锁下重读这批设备的台账、复核这一班此刻确实仍判漏检（计算与写之间可能刚好导入了这班的记录——导入同样先锁设备，
//!      所以拿到锁之后读到的一定包含它），再插 `missed_shift_verdicts`（`ON CONFLICT (device_id, biz_date, shift_key) DO NOTHING`）；
//!      两个执行者同时冻结，后到的在设备锁上排队、复核时看见已有结论，结论只有一份；
//!   3. 新冻结落在已封账点检月的，期后调整（`monthly_package::pg::record_month_change`，改全厂共用的月汇总包行）放在本批事务的最后，
//!      锁顺序「设备行升序 → 设备名下的行 → 全厂共用行」；冻结与期后调整同事务提交，不会只冻不记。

use super::{
    EXCEPTION_SOURCE_BACKFILL, PeriodTally, ShiftLedger, check_declaration, declaration_source, freeze_window, late_missed_detail, tally_ledger,
    unfrozen_in_ledger,
};
use crate::devices::{DEVICE_COLUMNS, Device};
use crate::pg::{lock_device, lock_devices, update_one, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift};
use postgres::{Client, GenericClient, IsolationLevel, Row, Transaction};
use std::collections::{BTreeMap, HashMap};

/// 漏检冻结每个写事务锁几台设备（工单 #42 第 5 条：分小批、每批一个短事务）。
pub const FREEZE_BATCH_DEVICES: usize = 10;

/// 把查询结果按设备号分组（行序保持查询的 ORDER BY）。
fn group_by_device<T>(rows: Vec<Row>, convert: impl Fn(&Row) -> T) -> HashMap<i64, Vec<T>> {
    let mut grouped: HashMap<i64, Vec<T>> = HashMap::new();
    for row in &rows {
        grouped.entry(row.get::<_, i64>(0)).or_default().push(convert(row));
    }
    grouped
}

/// 读入一批设备在 [first_day, last_day] 的判定所需数据（SQLite 版 `ShiftLedger::load`）。事务里外都能调。
pub fn load(db: &mut impl GenericClient, devices: Vec<Device>, first_day: NaiveDate, last_day: NaiveDate) -> anyhow::Result<ShiftLedger> {
    let mut ledger = ShiftLedger::empty(devices, crate::ferry_link::pg::watermark(db)?);
    // 先读水位线、再读没导完的包、最后读提交：包在这中间导完的话，它的记录下面一定读得到
    if ledger.ferry_watermark.is_some() {
        ledger.waiting_packages = crate::ferry_link::pg::waiting_packages(db)?;
    }
    let (first, last) = (first_day.to_string(), last_day.to_string());
    let mut ids: Vec<i64> = ledger.devices.iter().map(|device| device.id).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(ledger);
    }
    let mut plans = group_by_device(
        db.query(
            "SELECT device_id, effective_date, changed_at, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) \
             ORDER BY device_id, effective_date COLLATE \"C\", id",
            &[&ids],
        )?,
        |row| (row.get(1), row.get(2), row.get(3)),
    );
    let mut periods = group_by_device(
        db.query(
            "SELECT device_id, status, first_day, last_day, planned_last_day, set_at, closed_at FROM device_status_periods WHERE device_id = ANY($1) \
             ORDER BY device_id, id",
            &[&ids],
        )?,
        |row| (row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6)),
    );
    let mut submissions = group_by_device(
        db.query(
            "SELECT device_id, id, biz_date, shift_key, received_at, record_state, source, division, team FROM submissions \
             WHERE device_id = ANY($1) AND biz_date COLLATE \"C\" BETWEEN $2 AND $3 ORDER BY device_id, version, id",
            &[&ids, &first, &last],
        )?,
        |row| (row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6), row.get(7), row.get(8)),
    );
    // 批量免检（#11 第 4 条）生成的例外与逐条申报同表同口径照常采用；被提前终止的标了 revoked_at，不再采用
    let mut exceptions = group_by_device(
        db.query(
            "SELECT device_id, biz_date, shift_key, source, declared_at, division, team FROM shift_exceptions \
             WHERE device_id = ANY($1) AND biz_date COLLATE \"C\" BETWEEN $2 AND $3 AND revoked_at IS NULL \
             ORDER BY device_id, declared_at COLLATE \"C\", id",
            &[&ids, &first, &last],
        )?,
        |row| (row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6)),
    );
    let mut verdicts = group_by_device(
        db.query(
            "SELECT device_id, biz_date, shift_key, division, team, state FROM missed_shift_verdicts \
             WHERE device_id = ANY($1) AND biz_date COLLATE \"C\" BETWEEN $2 AND $3",
            &[&ids, &first, &last],
        )?,
        |row| (row.get(1), row.get(2), row.get(3), row.get(4), row.get(5)),
    );
    // 试运行数据清理记录（工单 #77③）：各设备最近一次被清的时刻，判定时清理之前的班次不算应检。
    // trial_purges 只追加、正式投产后不再增长（通常只有几行），每行的设备清单是 JSON 数组，展开后按设备取最晚一次。
    let purges = db.query(
        "SELECT e.device_id::bigint, MAX(p.executed_at COLLATE \"C\") FROM trial_purges p \
         CROSS JOIN LATERAL json_array_elements_text(p.device_ids_json::json) AS e(device_id) \
         WHERE e.device_id::bigint = ANY($1) GROUP BY 1",
        &[&ids],
    )?;
    for row in &purges {
        ledger.take_purge(row.try_get(0)?, row.try_get(1)?);
    }
    for id in ids {
        ledger.take_plans(id, plans.remove(&id).unwrap_or_default());
        ledger.take_periods(id, periods.remove(&id).unwrap_or_default());
        ledger.take_submissions(id, submissions.remove(&id).unwrap_or_default());
        ledger.take_exceptions(id, exceptions.remove(&id).unwrap_or_default());
        ledger.take_verdicts(id, verdicts.remove(&id).unwrap_or_default());
    }
    Ok(ledger)
}

/// 统计一段日期内的完成情况（日报、周报、月报共用；口径见 SQLite 版 `tally_period`）。只读。
pub fn tally_period(db: &mut impl GenericClient, devices: Vec<Device>, first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> anyhow::Result<PeriodTally> {
    tally_period_visible(db, devices, first, last, now, &HashMap::new())
}

/// 同 [`tally_period`]，另按 visible_from（{设备 id: 最早可见日期}，见 `pilot::pg::visible_from_map`）跳过调拨日之前的日子。只读。
pub fn tally_period_visible(
    db: &mut impl GenericClient,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
    visible_from: &HashMap<i64, NaiveDate>,
) -> anyhow::Result<PeriodTally> {
    let ledger = load(db, devices, first, last)?;
    Ok(tally_ledger(&ledger, first, last, now, visible_from))
}

/// [first, last] 内「已过漏检冻结时点、当前判漏检或摆渡失败待核、还没有冻结记录」的班次（在用设备，已报废的不冻结）。只读，不写库。
/// 与点检月汇总包「封账版出包前冻结已追上」的检查共用（口径见 SQLite 版 `unfrozen_missing_shifts`）。
pub fn unfrozen_missing_shifts(
    db: &mut impl GenericClient,
    now: &FactoryTime,
    first: NaiveDate,
    last: NaiveDate,
) -> anyhow::Result<Vec<(Device, NaiveDate, Shift)>> {
    if first > last {
        return Ok(Vec::new());
    }
    let devices = crate::devices::pg::all_devices(db)?.into_iter().filter(|d| d.retired_at.is_none()).collect::<Vec<_>>();
    let ledger = load(db, devices, first, last)?;
    Ok(unfrozen_in_ledger(&ledger, now, first, last))
}

/// 把已过冻结时点、仍判漏检或超期强判「摆渡失败待核」（#30②）、还没有冻结记录的班次冻结下来，返回新冻结条数。往回看 `FREEZE_LOOKBACK_DAYS` 天。
/// 自己分批开写事务（见模块说明），所以收的是连接而不是事务；不要在别的写事务里调用。
pub fn freeze_missed_shifts(client: &mut Client, now: &FactoryTime) -> anyhow::Result<usize> {
    freeze_missed_shifts_since(client, now, None)
}

/// 同 [`freeze_missed_shifts`]，可指定往回看的起始日（断流恢复后补判传断流开始那天，与默认天数前取较早的）。
/// 先在只读快照里算出待冻结的班次，再按设备号升序每 [`FREEZE_BATCH_DEVICES`] 台一个短写事务（[`freeze_batch`]）。
pub fn freeze_missed_shifts_since(client: &mut Client, now: &FactoryTime, first_day: Option<NaiveDate>) -> anyhow::Result<usize> {
    let (first, today) = freeze_window(now, first_day);
    let candidates = {
        let mut read = client.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let found = unfrozen_missing_shifts(&mut read, now, first, today)?;
        read.commit()?;
        found
    };
    let mut by_device: BTreeMap<i64, Vec<(Device, NaiveDate, Shift)>> = BTreeMap::new();
    for candidate in candidates {
        by_device.entry(candidate.0.id).or_default().push(candidate);
    }
    let groups: Vec<Vec<(Device, NaiveDate, Shift)>> = by_device.into_values().collect();
    let mut frozen = 0;
    for batch in groups.chunks(FREEZE_BATCH_DEVICES) {
        let batch: Vec<(Device, NaiveDate, Shift)> = batch.iter().flatten().cloned().collect();
        frozen += write_tx(client, "漏检冻结", |tx| freeze_batch(tx, &batch, now))?;
    }
    Ok(frozen)
}

/// 冻结一批算好的待冻结班次（一个写事务的事务体，可被整段重跑）：先按设备号升序锁齐这批设备，在锁下重读这批设备的档案与台账，
/// 只冻结「此刻仍判漏检或摆渡失败待核（#30②）、还没有结论」的；新冻结落在已封账点检月的，最后逐班记期后调整（改月汇总包行放在事务最后）。返回新冻结条数。
pub fn freeze_batch(tx: &mut Transaction<'_>, candidates: &[(Device, NaiveDate, Shift)], now: &FactoryTime) -> anyhow::Result<usize> {
    let (Some(first), Some(last)) = (candidates.iter().map(|c| c.1).min(), candidates.iter().map(|c| c.1).max()) else {
        return Ok(0);
    };
    let ids: Vec<i64> = candidates.iter().map(|c| c.0.id).collect();
    let locked = lock_devices(tx, &ids)?;
    // 锁下重读档案：计算之后才报废的不冻结；归属取此刻的事业部/班组（与 SQLite 版在同一写事务里取档案一致）
    let devices: Vec<Device> = tx
        .query(&format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE id = ANY($1) ORDER BY id"), &[&locked])?
        .iter()
        .map(crate::devices::pg::device_from_row)
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .filter(|device| device.retired_at.is_none())
        .collect();
    let ledger = load(tx, devices, first, last)?;
    let still: HashMap<(i64, NaiveDate, Shift), &'static str> = super::unfrozen_verdicts_in_ledger(&ledger, now, first, last)
        .into_iter()
        .map(|(d, day, shift, state)| ((d.id, day, shift), state))
        .collect();
    let fresh: HashMap<i64, &Device> = ledger.devices.iter().map(|device| (device.id, device)).collect();
    let mut wanted: Vec<(i64, NaiveDate, usize)> = candidates
        .iter()
        .filter(|(device, day, shift)| still.contains_key(&(device.id, *day, *shift)))
        .map(|(device, day, shift)| (device.id, *day, SHIFTS_IN_ORDER.iter().position(|s| s == shift).unwrap_or_default()))
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let mut frozen = 0;
    let mut late = Vec::new();
    let timeout_hours = super::ferry_backlog_timeout_hours();
    for (device_id, day, shift_index) in wanted {
        let (device, shift) = (fresh[&device_id], SHIFTS_IN_ORDER[shift_index]);
        let verdict_state = still[&(device_id, day, shift)];
        let inserted = tx.execute(
            "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) VALUES ($1,$2,$3,$4,$5,$6,$7) \
             ON CONFLICT (device_id, biz_date, shift_key) DO NOTHING",
            &[&device.id, &day.to_string(), &shift.key(), &now_text(), &device.division, &device.team, &verdict_state],
        )?;
        if inserted > 0 {
            frozen += 1;
            if verdict_state == super::VERDICT_STATE_FERRY_FAILED {
                audit(
                    tx,
                    "系统",
                    "摆渡积压超时强判",
                    &format!("{} {} {day} {}：水位线滞后超过 {timeout_hours} 小时，强判「摆渡失败待核」（数据送达后自动改判）", device.code, device.name, shift.name()),
                )?;
            }
            late.push((day, late_missed_detail(device, day, shift)));
        }
    }
    // 全厂共用的月汇总包行最后碰（锁顺序见模块说明）
    for (day, detail) in late {
        crate::monthly_package::pg::record_month_change(
            tx,
            day,
            crate::monthly_package::ADJUSTMENT_LATE_MISSED,
            &detail,
            crate::monthly_package::ACTOR_FREEZE,
            now,
        )?;
    }
    Ok(frozen)
}

/// 原班次已冻结为漏检或「摆渡失败待核」（#30②）后又收到合格迟交或免检申报：结论改记为实际时效/免检并留痕（#4 第 4 条），不删冻结记录。
/// 条件更新（`WHERE … AND state IN ('missing','ferry_failed')`），看改到几行判断成败：同一班被两边同时改判只成功一次、只留一条痕。
/// **调用方负责先在本事务里锁这台设备**（`crate::pg::lock_device`）。
pub fn overturn_verdict(
    tx: &mut Transaction<'_>,
    device_id: i64,
    biz_date: &str,
    shift: Shift,
    overturned_to: &str,
    detail: &str,
    actor: &str,
) -> anyhow::Result<bool> {
    let existing: Option<String> = tx
        .query_opt(
            "SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND state IN ('missing','ferry_failed')",
            &[&device_id, &biz_date, &shift.key()],
        )?
        .map(|r| r.get(0));
    let Some(prev_state) = existing else { return Ok(false) };
    let changed = update_one(
        tx,
        "UPDATE missed_shift_verdicts SET state='overturned', overturned_at=$1, overturned_to=$2, overturn_detail=$3, overturned_by=$4 \
         WHERE device_id=$5 AND biz_date=$6 AND shift_key=$7 AND state=$8",
        &[&now_text(), &overturned_to, &detail, &actor, &device_id, &biz_date, &shift.key(), &prev_state],
    )?;
    if changed {
        let prev_label = if prev_state == super::VERDICT_STATE_FERRY_FAILED { "摆渡失败待核" } else { "漏检" };
        audit(tx, actor, "漏检改判", &format!("设备 {device_id} {biz_date} {}：{prev_label} → {overturned_to}（{detail}）", shift.name()))?;
    }
    Ok(changed)
}

/// 后台申报班次免检（口径见 SQLite 版 `declare_exception`）。入参检查不碰库；碰库的第一步是锁这台设备，
/// 同一班两人同时申报在锁上排队，后到的看见已有申报、报「不用重复申报」。返回来源文字。
pub fn declare_exception(
    tx: &mut Transaction<'_>,
    device: &Device,
    day: NaiveDate,
    shift: Shift,
    reason: &str,
    declarer: &str,
    now: &FactoryTime,
) -> anyhow::Result<&'static str> {
    let reason = check_declaration(reason, day, now)?;
    lock_device(tx, device.id)?;
    let already: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM shift_exceptions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND revoked_at IS NULL)",
            &[&device.id, &day.to_string(), &shift.key()],
        )?
        .get(0);
    anyhow::ensure!(!already, "这一班已经有免检申报了，不用重复申报");
    let source = declaration_source(day, shift, now);
    tx.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        &[&device.id, &day.to_string(), &shift.key(), &reason, &declarer, &now_text(), &source, &device.division, &device.team],
    )?;
    if source == EXCEPTION_SOURCE_BACKFILL {
        overturn_verdict(tx, device.id, &day.to_string(), shift, "免检（事后补报）", reason, declarer)?;
    }
    audit(tx, declarer, "班次免检申报", &format!("{} {day} {}：{source}（{reason}）", device.code, shift.name()))?;
    Ok(source)
}

#[cfg(test)]
mod tests;
