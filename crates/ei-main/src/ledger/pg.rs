//! 判定引擎的 PostgreSQL 版（工单 #42）：台账读入、完成情况统计、漏检冻结、迟交改判、班次免检申报。
//!
//! 口径见上一级 `crate::ledger`：台账换算（`ShiftLedger::take_*`）、逐班判定（`ShiftLedger::state`）、
//! 统计（`tally_ledger`）、待冻结班次（`unfrozen_in_ledger`）、冻结范围、申报检查都用上一级的同一份代码，这里只换读写库的写法。
//! 时刻、业务日都是定长文本，按字节序比较即按先后（库的排序规则见 pg::migrate）。
//!
//! 读：台账一次按设备号集合（`device_id = ANY($1)`）每张表查一次，而不是逐台设备各查五次；同一台设备内的行序与逐台查时相同。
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
use crate::pilot::ShiftView;
use crate::pg::{lock_device, lock_devices, update_one, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, parse_date, shift_times};
use postgres::types::ToSql;
use postgres::{Client, GenericClient, IsolationLevel, Transaction};
use std::collections::{BTreeMap, HashMap};

/// 漏检冻结每个写事务锁几台设备（工单 #42 第 5 条：分小批、每批一个短事务）。
pub const FREEZE_BATCH_DEVICES: usize = 10;

/// 一段日期内的全部提交（补充上报除外）。后台更正、期后修订不参与班次时效，不取它们的收到时刻。
const ALL_SUBMISSIONS: &str = "SELECT device_id, biz_date, shift_key, id, record_state='current', CASE WHEN source=$4 THEN received_at END, division, team \
     FROM submissions WHERE device_id = ANY($1) AND biz_date BETWEEN $2 AND $3 AND record_state<>'supplement'";

/// 只取「可能算免检」的班次的提交：有例外申报的，和落在非在用区间里的（区间提前收口的，收口那天为止都可能算）。
const EXEMPTION_SUBMISSIONS: &str = "SELECT s.device_id, s.biz_date, s.shift_key, s.id, s.record_state='current', CASE WHEN s.source=$4 THEN s.received_at END, s.division, s.team \
     FROM submissions s JOIN shift_exceptions x ON x.device_id=s.device_id AND x.biz_date=s.biz_date AND x.shift_key=s.shift_key AND x.revoked_at IS NULL \
     WHERE x.device_id = ANY($1) AND x.biz_date BETWEEN $2 AND $3 AND s.record_state<>'supplement' \
     UNION SELECT s.device_id, s.biz_date, s.shift_key, s.id, s.record_state='current', CASE WHEN s.source=$4 THEN s.received_at END, s.division, s.team \
     FROM device_status_periods p JOIN submissions s ON s.device_id=p.device_id AND s.biz_date>=p.first_day \
         AND (p.last_day IS NULL OR s.biz_date<=GREATEST(p.last_day, substr(p.closed_at,1,10))) \
     WHERE p.device_id = ANY($1) AND p.status<>$5 AND s.biz_date BETWEEN $2 AND $3 AND s.record_state<>'supplement'";

/// 读入一批设备在 [first_day, last_day] 的判定所需数据。事务里外都能调。
pub fn load(db: &mut impl GenericClient, devices: Vec<Device>, first_day: NaiveDate, last_day: NaiveDate) -> anyhow::Result<ShiftLedger> {
    load_with(db, devices, first_day, last_day, ALL_SUBMISSIONS, &[])
}

/// 同 [`load`]，但只读可能算免检的班次的提交，只够回答「这一班算不算免检」（其余班次有没有点检看不出来，别拿去判漏检）。
/// 数一条开了两三年的异常期间有几个免检班次，不必把这两三年的点检记录都搬进内存。
pub fn load_for_exemptions(db: &mut impl GenericClient, devices: Vec<Device>, first_day: NaiveDate, last_day: NaiveDate) -> anyhow::Result<ShiftLedger> {
    load_with(db, devices, first_day, last_day, EXEMPTION_SUBMISSIONS, &[&crate::devices::STATUS_IN_USE])
}

/// 两种读法的共同部分：submissions_sql 是取提交的那条语句，extra 是它在四个公共参数之后另要的参数。
fn load_with(
    db: &mut impl GenericClient,
    devices: Vec<Device>,
    first_day: NaiveDate,
    last_day: NaiveDate,
    submissions_sql: &str,
    extra: &[&(dyn ToSql + Sync)],
) -> anyhow::Result<ShiftLedger> {
    let mut ledger = ShiftLedger::empty(devices, first_day, last_day, crate::ferry_link::pg::watermark(db)?);
    // 先读水位线、再读没落地的包、最后读提交：包在这中间导完的话，它的记录下面一定读得到
    if ledger.ferry_watermark.is_some() {
        ledger.undelivered_packages = crate::ferry_link::pg::undelivered_packages(db)?;
    }
    if ledger.devices.is_empty() {
        return Ok(ledger);
    }
    let ids: Vec<i64> = ledger.devices.iter().map(|device| device.id).collect();
    let (first, last) = (first_day.to_string(), last_day.to_string());
    // 文字列借用取出（&str），几万行不逐个复制
    for row in db.query(
        "SELECT device_id, effective_date, changed_at, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) ORDER BY effective_date, id",
        &[&ids],
    )? {
        ledger.take_plan(row.get(0), row.get(1), row.get(2), row.get(3));
    }
    for row in db.query(
        "SELECT device_id, status, first_day, last_day, planned_last_day, set_at, closed_at FROM device_status_periods WHERE device_id = ANY($1) ORDER BY id",
        &[&ids],
    )? {
        ledger.take_period(row.get(0), row.get(1), (row.get(2), row.get(3), row.get(4)), row.get(5), row.get(6));
    }
    // 只要起始日之后的：更早的调拨影响不到这段日期归谁
    for row in db.query(
        "SELECT device_id, transferred_at, from_division, from_team FROM device_transfers WHERE device_id = ANY($1) AND substr(transferred_at,1,10) > $2 ORDER BY id",
        &[&ids, &first],
    )? {
        let unit = ledger.unit(row.get(2), row.get(3));
        ledger.take_transfer(row.get(0), row.get(1), unit);
    }
    let params: Vec<&(dyn ToSql + Sync)> = [&ids as &(dyn ToSql + Sync), &first, &last, &super::SOURCE_COLLECTOR].into_iter().chain(extra.iter().copied()).collect();
    for row in db.query(submissions_sql, &params)? {
        let unit = ledger.unit(row.get(6), row.get(7));
        ledger.take_submission(row.get(0), (row.get(1), row.get(2)), row.get(3), row.get(4), row.get(5), unit);
    }
    // 批量免检（#11 第 4 条）生成的例外与逐条申报同表同口径照常采用；被提前终止的标了 revoked_at，不再采用
    for row in db.query(
        "SELECT device_id, biz_date, shift_key, source, declared_at, division, team FROM shift_exceptions \
         WHERE device_id = ANY($1) AND biz_date BETWEEN $2 AND $3 AND revoked_at IS NULL ORDER BY declared_at, id",
        &[&ids, &first, &last],
    )? {
        let unit = ledger.unit(row.get(5), row.get(6));
        ledger.take_exception(row.get(0), (row.get(1), row.get(2)), row.get(3), row.get(4), unit);
    }
    for row in db.query(
        "SELECT device_id, biz_date, shift_key, state, division, team FROM missed_shift_verdicts WHERE device_id = ANY($1) AND biz_date BETWEEN $2 AND $3",
        &[&ids, &first, &last],
    )? {
        let unit = ledger.unit(row.get(4), row.get(5));
        ledger.take_verdict(row.get(0), (row.get(1), row.get(2)), row.get(3), unit);
    }
    // 试运行数据清理记录（工单 #77③）：各设备最近一次被清的时刻，判定时清理之前的班次不算应检。
    // trial_purges 只追加、正式投产后不再增长（通常只有几行），每行的设备清单是 JSON 数组，展开后按设备取最晚一次。
    for row in db.query(
        "SELECT e.device_id::bigint, MAX(p.executed_at) FROM trial_purges p \
         CROSS JOIN LATERAL json_array_elements_text(p.device_ids_json::json) AS e(device_id) \
         WHERE e.device_id::bigint = ANY($1) GROUP BY 1",
        &[&ids],
    )? {
        ledger.take_purge(row.get(0), row.get(1));
    }
    Ok(ledger)
}

/// 同 [`tally_period_visible`]，看得到全部班次（测试里核对总数用）。
#[cfg(test)]
pub fn tally_period(db: &mut impl GenericClient, devices: Vec<Device>, first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> anyhow::Result<PeriodTally> {
    tally_period_visible(db, devices, first, last, now, &ShiftView::everything())
}

/// 统计一段日期内的完成情况（日报、周报、月报共用，业务规格 第 7、10 条）。只读。
/// 事业部/班组按每个班次结论的固化归属汇总（#4 第 8 条）；没有班组的不进班组统计。
/// 只数 `view` 看得到的班次：调拨过的设备，原事业部、新事业部各数各的那一段。
pub fn tally_period_visible(
    db: &mut impl GenericClient,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
    view: &ShiftView,
) -> anyhow::Result<PeriodTally> {
    let ledger = load(db, devices, first, last)?;
    Ok(tally_ledger(&ledger, first, last, now, view))
}

/// [first, last] 内「已过漏检冻结时点、当前判漏检或摆渡失败待核、还没有冻结记录」的班次（在用设备，已报废的不冻结）。只读，不写库。
/// 与点检月汇总包「封账版出包前冻结已追上」的检查共用：后者为 0 才说明这段日期该冻的都冻了。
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
/// 先把数据已到齐的「摆渡失败待核」改判掉（[`settle_awaiting_verdicts`]，不计入返回值），再在只读快照里算出待冻结的班次，按设备号升序每 [`FREEZE_BATCH_DEVICES`] 台一个短写事务（[`freeze_batch`]）。
pub fn freeze_missed_shifts_since(client: &mut Client, now: &FactoryTime, first_day: Option<NaiveDate>) -> anyhow::Result<usize> {
    settle_awaiting_verdicts(client, now)?;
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
    // 锁下重读档案：计算之后才报废的不冻结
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
        // 断流几天后才补判的，记在那天的归属名下：设备这中间调走了，漏的也还是原事业部的班
        let (division, team) = ledger.owner_on(device, day);
        let inserted = tx.execute(
            "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) VALUES ($1,$2,$3,$4,$5,$6,$7) \
             ON CONFLICT (device_id, biz_date, shift_key) DO NOTHING",
            &[&device.id, &day.to_string(), &shift.key(), &now_text(), &division, &team, &verdict_state],
        )?;
        if inserted > 0 {
            frozen += 1;
            if verdict_state == super::VERDICT_STATE_FERRY_FAILED {
                audit(
                    tx,
                    "系统",
                    "摆渡积压超时强判",
                    &format!("{} {} {day} {}：数据过了 {timeout_hours} 小时还没到齐，强判「摆渡失败待核」（点检送到后自动改判；数据到齐仍没有点检的改判漏检）", device.code, device.name, shift.name()),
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

/// 「摆渡失败待核」的后续（用户 2026-12-30 定）：积压过久的班次先单列待核，不算漏检；等数据到齐了分两种情况，
/// - 送到了点检或免检申报：导入时就由 [`overturn_verdict`] 改判成实际结果，不归这里管；
/// - 数据到齐、仍没有点检：是真的漏检，在这里改判，留痕；所在点检月已封账的记期后调整、出修订版。
///
/// 「到齐」要三样都满足，差一样就照旧待核：水位线已过这一班的冻结时点；没有等着导入、可能装着这一班的包；
/// 也没有整包拒收、可能装着这一班的包（里面的点检没落地，采集端重送成功后才算到齐）。第一次下结论时用的是同一套条件
/// （[`super::maybe_in_ferry`]）：差一样就不会直接判漏检，而是先等、等过 24 小时记成待核，再由这里收尾。
/// 每轮漏检冻结之前做，返回改判条数。绝大多数时候一条待核都没有，只查一次小索引。
pub fn settle_awaiting_verdicts(client: &mut Client, now: &FactoryTime) -> anyhow::Result<usize> {
    let ids: Vec<i64> = client
        .query("SELECT DISTINCT device_id FROM missed_shift_verdicts WHERE state=$1 ORDER BY device_id", &[&super::VERDICT_STATE_FERRY_FAILED])?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut settled = 0;
    for batch in ids.chunks(FREEZE_BATCH_DEVICES) {
        settled += write_tx(client, "待核改判漏检", |tx| settle_batch(tx, batch, now))?;
    }
    Ok(settled)
}

/// 改判一批设备的事务体（可被整段重跑）。先锁设备，再读「还有什么没到」，最后按「仍是待核」条件更新：
/// 导入改判同样先锁设备，所以包在这中间导完的话，它送来的点检已经把结论改掉，这里改不到。
fn settle_batch(tx: &mut Transaction<'_>, device_ids: &[i64], now: &FactoryTime) -> anyhow::Result<usize> {
    lock_devices(tx, device_ids)?;
    // 没有水位线说不清数据到没到，不动（冻结成待核的必然有过水位线）
    let Some(watermark) = crate::ferry_link::pg::watermark(tx)? else { return Ok(0) };
    let packages = crate::ferry_link::pg::undelivered_packages(tx)?;
    let mut changed = Vec::new();
    for row in tx.query(
        "SELECT v.id, v.biz_date, v.shift_key, d.code, d.name FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id \
         WHERE v.device_id = ANY($1) AND v.state=$2 ORDER BY v.biz_date, v.id",
        &[&device_ids, &super::VERDICT_STATE_FERRY_FAILED],
    )? {
        let (Some(day), Some(shift)) = (parse_date(row.get(1)), Shift::from_key(row.get(2))) else { continue };
        if !super::maybe_in_ferry(&shift_times(day, shift), Some(watermark), &packages) {
            changed.push((row.get::<_, i64>(0), day, super::settled_missed_detail(row.get(3), row.get(4), day, shift)));
        }
    }
    for (id, _, detail) in &changed {
        tx.execute("UPDATE missed_shift_verdicts SET state=$1 WHERE id=$2", &[&super::VERDICT_STATE_MISSING, id])?;
        audit(tx, "系统", "待核改判漏检", detail)?;
    }
    // 全厂共用的月汇总包行最后碰（锁顺序见模块说明）
    for (_, day, detail) in &changed {
        crate::monthly_package::pg::record_month_change(
            tx,
            *day,
            crate::monthly_package::ADJUSTMENT_LATE_MISSED,
            detail,
            crate::monthly_package::ACTOR_FREEZE,
            now,
        )?;
    }
    Ok(changed.len())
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

/// 后台申报班次免检（业务规格 第 8 条②：本班未开机、停机维修、请假无人替等，按「设备 × 班次」申报，设备员事后可抽查）。
/// 来源口径（#4 第 3 条①）：班次还没结束 = 后台申报（当班申报）；班次已结束 = 事后补报——两者分开计数，事后补报在报表里单列、
/// 不混进当班申报。已冻结的漏检结论随之改判并留痕（不删冻结记录，业务规格 第 7 条「不静默改写」）。
/// 只允许申报到明天为止的班次（提前报停机维修够用；更远的长期停用走设备状态，第 8 条①）。
/// 入参检查不碰库；碰库的第一步是锁这台设备，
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
    let (division, team) = crate::pilot::pg::unit_on(tx, device, day)?;
    tx.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)",
        &[&device.id, &day.to_string(), &shift.key(), &reason, &declarer, &now_text(), &source, &division, &team],
    )?;
    if source == EXCEPTION_SOURCE_BACKFILL {
        overturn_verdict(tx, device.id, &day.to_string(), shift, "免检（事后补报）", reason, declarer)?;
    }
    audit(tx, declarer, "班次免检申报", &format!("{} {day} {}：{source}（{reason}）", device.code, shift.name()))?;
    Ok(source)
}

#[cfg(test)]
mod tests;
