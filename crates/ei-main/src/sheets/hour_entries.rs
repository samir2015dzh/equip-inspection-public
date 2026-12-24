//! 下班前补填的工时（工单 #68，PostgreSQL，只读）：与点检记录里填的合成一个数、记录详情里的补填历史、「没填工时」的班次清单。
//!
//! 合并口径只此一处：同一班按收妥先后，后填的为准（见 `ei_core::work_hours::effective_hours`）。
//! 入账在 `ferry_import::pg`（只追加一行，不碰点检记录）。

use super::hours::{HourKind, RecordHours, add_hours, hour_kind, parse_hours};
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, parse_date, shift_times};
use ei_core::item_rules::{FillKind, show_number};
use ei_core::work_hours::{HourChange, REPAIR_NAMES, RUN_NAMES, effective_hours};
use postgres::GenericClient;
use serde::Serialize;
use std::collections::HashMap;

/// 一个班：设备、归属日期、班次键。
type ShiftId = (i64, String, String);

/// 一条补填或一个点检版本里的（运行, 维修）与它们在时间线上的位置。
struct Step {
    received_at: String,
    /// 同一时刻先点检、后补填
    order: (u8, i64),
    hours: RecordHours,
    is_entry: bool,
}

/// 把补填的工时并进 `records`（{现行点检记录 id: 该条填的工时}）。只处理有补填的班次，没有补填的一条都不多查。
pub fn merge(
    db: &mut impl GenericClient,
    ids: &[i64],
    first: NaiveDate,
    last: NaiveDate,
    records: &mut HashMap<i64, RecordHours>,
) -> anyhow::Result<()> {
    let mut steps: HashMap<ShiftId, Vec<Step>> = HashMap::new();
    for row in db.query(
        "SELECT device_id, biz_date, shift_key, run_hours, repair_hours, received_at, id FROM shift_hour_entries \
         WHERE device_id = ANY($1) AND biz_date BETWEEN $2 AND $3",
        &[&ids, &first.to_string(), &last.to_string()],
    )? {
        let key = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let hours = (row.try_get(3)?, row.try_get(4)?);
        steps.entry(key).or_default().push(Step { received_at: row.try_get(5)?, order: (1, row.try_get(6)?), hours, is_entry: true });
    }
    if steps.is_empty() {
        return Ok(());
    }
    // 这些班的点检记录各版本：版本之间值变了才算又填了一次
    let (mut devices, mut days, mut shifts) = (Vec::new(), Vec::new(), Vec::new());
    for (device, day, shift) in steps.keys() {
        devices.push(*device);
        days.push(day.clone());
        shifts.push(shift.clone());
    }
    let mut versions: HashMap<i64, (ShiftId, Step, bool)> = HashMap::new();
    for row in db.query(
        "SELECT s.id, s.device_id, s.biz_date, s.shift_key, s.received_at, s.record_state, i.item_name, i.value \
         FROM unnest($1::bigint[], $2::text[], $3::text[]) AS k(device_id, biz_date, shift_key) \
         JOIN submissions s ON s.device_id=k.device_id AND s.biz_date=k.biz_date AND s.shift_key=k.shift_key AND s.record_state<>'supplement' \
         LEFT JOIN submission_items i ON i.submission_id=s.id AND i.fill_kind=$4 \
           AND (i.item_name LIKE '%运行时间%' OR i.item_name LIKE '%维修时间%' OR i.item_name LIKE '%停机时间%')",
        &[&devices, &days, &shifts, &FillKind::Numeric.key()],
    )? {
        let id: i64 = row.try_get(0)?;
        let state: String = row.try_get(5)?;
        let (_, step, _) = match versions.entry(id) {
            std::collections::hash_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::hash_map::Entry::Vacant(empty) => {
                let step = Step { received_at: row.try_get(4)?, order: (0, id), hours: RecordHours::default(), is_entry: false };
                empty.insert(((row.try_get(1)?, row.try_get(2)?, row.try_get(3)?), step, state == "current"))
            }
        };
        let (name, value): (Option<String>, Option<String>) = (row.try_get(6)?, row.try_get(7)?);
        if let (Some(kind), Some(hours)) = (name.as_deref().and_then(hour_kind), value.as_deref().and_then(parse_hours)) {
            add_hours(&mut step.hours, kind, hours);
        }
    }
    let mut current: HashMap<ShiftId, i64> = HashMap::new();
    for (id, (key, step, is_current)) in versions {
        if is_current {
            current.insert(key.clone(), id);
        }
        steps.entry(key).or_default().push(step);
    }
    for (key, mut line) in steps {
        // 只补了工时、点检记录还没入账（或被拦截）的，等记录到了再算
        let Some(id) = current.get(&key) else { continue };
        line.sort_by(|a, b| a.received_at.cmp(&b.received_at).then(a.order.cmp(&b.order)));
        let of = |kind: HourKind| {
            effective_hours(line.iter().map(|step| {
                let filled = if kind == HourKind::Run { step.hours.0 } else { step.hours.1 };
                if step.is_entry { HourChange::Entry(filled) } else { HourChange::Version(filled) }
            }))
        };
        records.insert(*id, (of(HourKind::Run), of(HourKind::Repair)));
    }
    Ok(())
}

/// 记录详情里的一条补填。
#[derive(Debug, Clone, Serialize)]
pub struct EntryRow {
    /// 填写人
    pub signer: String,
    /// 收妥时刻
    pub received_at: String,
    /// 运行时间（空串 = 这次没填）
    pub run: String,
    /// 维修时间（空串 = 这次没填）
    pub repair: String,
}

/// 某班的补填历史，先填的在前；相邻两行一对照就是原值与新值。
pub fn history(db: &mut impl GenericClient, device_id: i64, biz_date: &str, shift_key: &str) -> anyhow::Result<Vec<EntryRow>> {
    let show = |v: Option<f64>| v.map(show_number).unwrap_or_default();
    db.query(
        "SELECT signer, received_at, run_hours, repair_hours FROM shift_hour_entries WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 \
         ORDER BY received_at COLLATE \"C\", id",
        &[&device_id, &biz_date, &shift_key],
    )?
    .iter()
    .map(|row| Ok(EntryRow { signer: row.try_get(0)?, received_at: row.try_get(1)?, run: show(row.try_get(2)?), repair: show(row.try_get(3)?) }))
    .collect()
}

/// 「没填工时」清单的一行：交了点检、模板里有工时项，但运行、维修时间都没填的班次。
#[derive(Debug, Clone, Serialize)]
pub struct MissingRow {
    /// 点检记录 id
    pub id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 归属
    pub division: String,
    /// 班组
    pub team: String,
    /// 归属日期
    pub biz_date: String,
    /// 班次名
    pub shift_name: &'static str,
    /// 点检签名（催补找谁）
    pub signer: String,
    /// 手机上补填的截止时刻；空串 = 已过，只能后台更正
    pub fill_until: String,
}

/// 清单的查询范围。
pub struct MissingFilter<'a> {
    /// 账号范围
    pub scope: &'a Scope,
    /// 只看某事业部
    pub division: Option<&'a str>,
    /// 起止日期（含）
    pub first: NaiveDate,
    /// 止
    pub last: NaiveDate,
}

/// 条件片段：现行记录、日期段内、已经下班的班次（没下班的还不用催）、有工时项但都没填、也没补填过。
fn missing_sql(filter: &MissingFilter<'_>, now: &FactoryTime, args: &mut SqlArgs) -> String {
    // 还没下班的班次只会落在昨天到明天（晚班跨零点、下一班可提前填）
    let today = now.date_naive();
    let (mut days, mut keys) = (Vec::new(), Vec::new());
    for day in [today.pred_opt(), Some(today), today.succ_opt()].into_iter().flatten() {
        for shift in SHIFTS_IN_ORDER.into_iter().filter(|s| shift_times(day, *s).ends_at > *now) {
            days.push(day.to_string());
            keys.push(shift.key().to_string());
        }
    }
    let names: Vec<String> = RUN_NAMES.iter().chain(&REPAIR_NAMES).map(|n| n.to_string()).collect();
    let (names, numeric) = (args.push(names), args.push(FillKind::Numeric.key().to_string()));
    // 名称的认法与 hour_kind 一致：去掉括号里的单位与空白后整名比对
    let hour_item = format!(
        "i.submission_id=s.id AND i.fill_kind={numeric} AND regexp_replace(i.item_name, '[（(][^（()）]*[）)]|\\s', '', 'g') = ANY({names})"
    );
    let mut sql = format!(
        " FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.record_state='current' AND s.biz_date BETWEEN {} AND {} \
          AND (s.biz_date, s.shift_key) NOT IN (SELECT * FROM unnest({}::text[], {}::text[])) \
          AND EXISTS (SELECT 1 FROM submission_items i WHERE {hour_item}) \
          AND NOT EXISTS (SELECT 1 FROM submission_items i WHERE {hour_item} AND i.value ~ '^\\s*[0-9]') \
          AND NOT EXISTS (SELECT 1 FROM shift_hour_entries e WHERE e.device_id=s.device_id AND e.biz_date=s.biz_date AND e.shift_key=s.shift_key)",
        args.push(filter.first.to_string()),
        args.push(filter.last.to_string()),
        args.push(days),
        args.push(keys),
    );
    sql.push_str(&filter.scope.pg_filter("s.division", args));
    if let Some(division) = filter.division {
        sql.push_str(&format!(" AND s.division={}", args.push(division.to_string())));
    }
    sql
}

/// 没填工时的班次有多少个。
pub fn missing_count(db: &mut impl GenericClient, filter: &MissingFilter<'_>, now: &FactoryTime) -> anyhow::Result<i64> {
    let mut args = SqlArgs::new();
    let sql = format!("SELECT count(*){}", missing_sql(filter, now, &mut args));
    Ok(db.query_one(&sql, &args.as_params())?.try_get(0)?)
}

/// 没填工时的班次，日期近的在前（还来得及在手机上补的先看到），一页 `limit` 条。
pub fn missing(db: &mut impl GenericClient, filter: &MissingFilter<'_>, now: &FactoryTime, limit: i64, offset: i64) -> anyhow::Result<Vec<MissingRow>> {
    let mut args = SqlArgs::new();
    let conditions = missing_sql(filter, now, &mut args);
    let sql = format!(
        "SELECT s.id, s.device_id, d.code, d.name, s.division, s.team, s.biz_date, s.shift_key, s.signer{conditions} \
         ORDER BY s.biz_date COLLATE \"C\" DESC, CASE s.shift_key WHEN 'mid' THEN 0 WHEN 'early' THEN 1 ELSE 2 END, d.code COLLATE \"C\", s.id \
         LIMIT {} OFFSET {}",
        args.push(limit),
        args.push(offset)
    );
    db.query(&sql, &args.as_params())?
        .iter()
        .map(|row| {
            let (biz_date, shift_key): (String, String) = (row.try_get(6)?, row.try_get(7)?);
            let shift = Shift::from_key(&shift_key);
            let until = parse_date(&biz_date).zip(shift).map(|(day, shift)| shift_times(day, shift).late_guard_ends_at).filter(|t| t > now);
            Ok(MissingRow {
                id: row.try_get(0)?,
                device_id: row.try_get(1)?,
                code: row.try_get(2)?,
                name: row.try_get(3)?,
                division: row.try_get(4)?,
                team: row.try_get(5)?,
                biz_date,
                shift_name: shift.map(|s| s.name()).unwrap_or_default(),
                signer: row.try_get(8)?,
                fill_until: until.map(|t| t.format("%m-%d %H:%M").to_string()).unwrap_or_default(),
            })
        })
        .collect()
}
