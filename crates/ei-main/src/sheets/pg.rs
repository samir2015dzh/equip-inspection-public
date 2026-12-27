//! 出表取数（工单 #61，PostgreSQL）：全部只读，除 `save_shift_hours`。页面与报表车道都调这里，表格怎么排在同级各模块。

use super::form::CheckForm;
use super::hours::{AUDIT_SHIFT_HOURS, MonthHours, RecordHours, ShiftHours, add_hours, hour_kind, month_hours, parse_hours};
use super::plan::PlanDivision;
use super::special::SpecialRow;
use super::stats::{StatsDevice, StatsDivision};
use super::summary::{SummaryDevice, SummaryDivision};
use crate::device_profile::{self, DeviceProfile};
use crate::devices::Device;
use crate::maintenance_plans::{KIND_LEVEL1, KIND_LEVEL2, PlanRow, pg as plans_pg, year_months};
use crate::pilot::ShiftView;
use crate::scope::Scope;
use crate::store::now_text;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth, Shift};
use postgres::{GenericClient, Transaction};
use std::collections::{BTreeMap, HashMap, HashSet};

// ---------------------------------------------------------------------------------------------
// 每班工作时间设置
// ---------------------------------------------------------------------------------------------

/// 设置的一行（设置页列出）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ShiftHoursRow {
    /// 生效点检月
    pub effective_month: String,
    /// 三班小时数
    pub hours: ShiftHours,
    /// 修改人
    pub updated_by: String,
    /// 修改时刻
    pub updated_at: String,
}

/// 全部设置，生效月晚的在前。
pub fn shift_hours_rows(db: &mut impl GenericClient) -> anyhow::Result<Vec<ShiftHoursRow>> {
    db.query(
        "SELECT effective_month, early_hours, mid_hours, night_hours, updated_by, updated_at FROM shift_work_hours \
         ORDER BY effective_month DESC",
        &[],
    )?
    .iter()
    .map(|row| {
        Ok(ShiftHoursRow {
            effective_month: row.try_get(0)?,
            hours: ShiftHours { early: row.try_get(1)?, mid: row.try_get(2)?, night: row.try_get(3)? },
            updated_by: row.try_get(4)?,
            updated_at: row.try_get(5)?,
        })
    })
    .collect()
}

/// 某点检月用哪一档：生效月不晚于它的最近一档，没有按班次实际时长。rows 按生效月从晚到早。
pub fn hours_for(rows: &[ShiftHoursRow], month: &InspectionMonth) -> ShiftHours {
    let label = month.file_label();
    rows.iter().find(|row| row.effective_month <= label).map(|row| row.hours).unwrap_or_default()
}

/// 存一档设置（同一生效月再存即改），留痕写明原值与新值。
pub fn save_shift_hours(tx: &mut Transaction<'_>, month: &str, hours: &ShiftHours, actor: &str) -> anyhow::Result<()> {
    let text = |h: &ShiftHours| format!("早 {}、中 {}、晚 {} 小时", h.early, h.mid, h.night);
    let before = shift_hours_rows(tx)?.into_iter().find(|row| row.effective_month == month);
    tx.execute(
        "INSERT INTO shift_work_hours(effective_month, early_hours, mid_hours, night_hours, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5,$6) \
         ON CONFLICT (effective_month) DO UPDATE SET early_hours=EXCLUDED.early_hours, mid_hours=EXCLUDED.mid_hours, \
         night_hours=EXCLUDED.night_hours, updated_by=EXCLUDED.updated_by, updated_at=EXCLUDED.updated_at",
        &[&month, &hours.early, &hours.mid, &hours.night, &actor, &now_text()],
    )?;
    let old = before.map(|row| text(&row.hours)).unwrap_or_else(|| "未单独设".into());
    crate::store::pg::audit(tx, actor, AUDIT_SHIFT_HOURS, &format!("自点检月 {month} 起：{old} → {}", text(hours)))
}

// ---------------------------------------------------------------------------------------------
// 工时
// ---------------------------------------------------------------------------------------------

/// 若干台设备一段日子里每条当前版记录的工时，含下班前补填的（{记录 id: (运行, 维修)}）。只取数值项；名称先在库里粗筛、再按整名认。
pub(crate) fn record_hours(db: &mut impl GenericClient, ids: &[i64], first: NaiveDate, last: NaiveDate) -> anyhow::Result<HashMap<i64, RecordHours>> {
    let mut found: HashMap<i64, RecordHours> = HashMap::new();
    let rows = db.query(
        "SELECT s.id, i.item_name, i.value FROM submissions s JOIN submission_items i ON i.submission_id=s.id \
         WHERE s.device_id = ANY($1) AND s.record_state='current' AND s.biz_date BETWEEN $2 AND $3 \
           AND i.fill_kind='numeric' AND ei_is_hour_item(i.item_name)", // 条件照抄索引 idx_items_hours 的，才用得上它
        &[&ids, &first.to_string(), &last.to_string()],
    )?;
    for row in &rows {
        let (id, name, value): (i64, String, String) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let Some(kind) = hour_kind(&name) else { continue };
        // 有这一项但空着的也记一行（两格都空），才分得清「没填」和「表里没有这一项」
        let entry = found.entry(id).or_default();
        if let Some(hours) = parse_hours(&value) {
            add_hours(entry, kind, hours);
        }
    }
    // #68：下班前单独补填的，与表里填的按先后合成一个数
    super::hour_entries::merge(db, ids, first, last, &mut found)?;
    Ok(found)
}

// ---------------------------------------------------------------------------------------------
// 各张表
// ---------------------------------------------------------------------------------------------

/// 月度预排计划表：每个事业部一行，撤回的不出，同类重复上报的同一台只列一次。
pub fn plan_divisions(db: &mut impl GenericClient, scope: &Scope, divisions: &[String], month: &str) -> anyhow::Result<Vec<PlanDivision>> {
    let rows = active_plans(db, scope, &[month.to_string()])?;
    let ids: Vec<i64> = rows.iter().map(|p| p.device_id).collect();
    let profiles = device_profile::pg::load_many(db, &ids)?;
    // 事业部按上报时的归属（#38 口径）；当月有计划但名单里已没有在用设备的事业部也要出
    let mut table: BTreeMap<String, PlanDivision> =
        divisions.iter().map(|d| (d.clone(), PlanDivision { division: d.clone(), ..Default::default() })).collect();
    for plan in rows {
        let entry = table
            .entry(plan.division.clone())
            .or_insert_with(|| PlanDivision { division: plan.division.clone(), ..Default::default() });
        let star = profiles.get(&plan.device_id).is_some_and(|p| p.special_care);
        entry.add(&plan.kind, &plan.device_code, star);
    }
    Ok(table.into_values().collect())
}

/// 没撤回的计划（不需要间隔判定，阈值随便给）。
fn active_plans(db: &mut impl GenericClient, scope: &Scope, months: &[String]) -> anyhow::Result<Vec<PlanRow>> {
    let rows = plans_pg::plans_in_months(db, scope, months, None, crate::maintenance_plans::DEFAULT_INTERVAL_DAYS)?;
    Ok(rows.into_iter().filter(|p| p.withdrawn_at.is_none()).collect())
}

/// {设备 id: 某类保养一年里排在哪几个月}（从早到晚、去重）。
fn planned_months(rows: &[PlanRow], kind: &str) -> HashMap<i64, Vec<u32>> {
    let mut found: HashMap<i64, Vec<u32>> = HashMap::new();
    for plan in rows.iter().filter(|p| p.kind == kind) {
        if let Some((_, month)) = crate::maintenance_plans::parse_month(&plan.plan_month) {
            found.entry(plan.device_id).or_default().push(month);
        }
    }
    for months in found.values_mut() {
        months.sort_unstable();
        months.dedup();
    }
    found
}

fn by_division(devices: Vec<Device>) -> BTreeMap<String, Vec<Device>> {
    let mut found: BTreeMap<String, Vec<Device>> = BTreeMap::new();
    for device in devices {
        found.entry(device.division.clone()).or_default().push(device);
    }
    found
}

/// 年度一二级保养统计：范围内在用设备逐台，按事业部分表。
pub fn stats_divisions(db: &mut impl GenericClient, scope: &Scope, year: i32) -> anyhow::Result<Vec<StatsDivision>> {
    let devices = crate::reporting::pg::visible_devices(db, scope)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let profiles = device_profile::pg::load_many(db, &ids)?;
    let rows = active_plans(db, scope, &year_months(year))?;
    let (level1, level2) = (planned_months(&rows, KIND_LEVEL1), planned_months(&rows, KIND_LEVEL2));
    let quotas = plans_pg::quotas(db, scope, year)?;
    Ok(by_division(devices)
        .into_iter()
        .map(|(division, list)| StatsDivision {
            target: quotas.get(&division).copied(),
            devices: list
                .into_iter()
                .map(|d| StatsDevice {
                    model: profiles.get(&d.id).map(|p| p.model.clone()).unwrap_or_default(),
                    level1: level1.get(&d.id).cloned().unwrap_or_default(),
                    level2: level2.get(&d.id).cloned().unwrap_or_default(),
                    code: d.code,
                    name: d.name,
                })
                .collect(),
            division,
        })
        .collect())
}

/// 专项维保设备明细：范围内标了专项维保的在用设备；保养日期列出当年排了一二级保养的月份。
pub fn special_rows(db: &mut impl GenericClient, scope: &Scope, year: i32) -> anyhow::Result<Vec<SpecialRow>> {
    let mut devices = crate::reporting::pg::visible_devices(db, scope)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let mut profiles = device_profile::pg::load_many(db, &ids)?;
    profiles.retain(|_, p| p.special_care);
    devices.retain(|d| profiles.contains_key(&d.id));
    devices.sort_by(|a, b| (&a.division, &a.code).cmp(&(&b.division, &b.code)));
    let rows = active_plans(db, scope, &year_months(year))?;
    let (level1, level2) = (planned_months(&rows, KIND_LEVEL1), planned_months(&rows, KIND_LEVEL2));
    Ok(devices
        .into_iter()
        .map(|device| {
            let mut months: Vec<u32> = [&level1, &level2].iter().filter_map(|m| m.get(&device.id)).flatten().copied().collect();
            months.sort_unstable();
            months.dedup();
            SpecialRow { profile: profiles.remove(&device.id).unwrap_or_default(), device, care_months: months }
        })
        .collect())
}

/// 年度点检汇总从哪天算起：该年第一个点检月的首日。
fn year_first_day(year: i32) -> anyhow::Result<NaiveDate> {
    let month = year_months(year).first().and_then(|label| InspectionMonth::from_file_label(label));
    Ok(month.ok_or_else(|| anyhow::anyhow!("年份不对：{year}"))?.first_day)
}

/// 年度点检汇总列哪些设备：该年点检月里曾经在用的（#63②，与日/周/月报同口径，年中报废的仍列、报废后的月份留空）。
pub fn summary_devices(db: &mut impl GenericClient, scope: &Scope, year: i32) -> anyhow::Result<Vec<Device>> {
    crate::reporting::pg::devices_in_period(db, scope, year_first_day(year)?)
}

/// 年度点检汇总：该年曾在用的设备，逐月载入判定账算工时，按事业部分表。
/// 年中调拨过的设备在待过的每个事业部名下各列一行，各算各的那几个月（#4 第 8 条；用户 2026-12-30 定：原事业部过去的报表照列），
/// 所以各事业部导出的数和全厂导出的对得上；范围外、又没授权查看的那几行不出（[`ShiftView`]）。
pub fn summary_divisions(
    db: &mut impl GenericClient,
    scope: &Scope,
    year: i32,
    now: &FactoryTime,
) -> anyhow::Result<Vec<SummaryDivision>> {
    let devices = summary_devices(db, scope, year)?;
    let view = crate::pilot::pg::shift_view(db, scope)?;
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let profiles = device_profile::pg::load_many(db, &ids)?;
    let settings = shift_hours_rows(db)?;
    let mut former = crate::pilot::pg::former_units(db, &ids, year_first_day(year)?)?;
    // 要出的行：设备 × 待过的事业部；档案里的事业部、班组换成当时的
    let mut rows: Vec<(Device, [Option<MonthHours>; 12])> = Vec::with_capacity(devices.len());
    for device in &devices {
        let mut units = former.remove(&device.id).unwrap_or_default();
        units.push((device.division.clone(), device.team.clone()));
        let mut listed = HashSet::new();
        // 倒着看：同一事业部待过两回的只列一行，用最近那回的班组
        for (division, team) in units.into_iter().rev() {
            if view.shows(device.id, (&division, &team)) && listed.insert(division.clone()) {
                rows.push((Device { division, team, ..device.clone() }, Default::default()));
            }
        }
    }
    let current: HashMap<i64, &Device> = devices.iter().map(|device| (device.id, device)).collect();
    for (index, label) in year_months(year).iter().enumerate() {
        let month = InspectionMonth::from_file_label(label).ok_or_else(|| anyhow::anyhow!("年份不对：{year}"))?;
        // 还没开始的点检月整列留空
        if month.first_day > now.date_naive() {
            break;
        }
        let ledger = crate::ledger::pg::load(db, devices.clone(), month.first_day, month.last_day)?;
        let records = record_hours(db, &ids, month.first_day, month.last_day)?;
        let per_shift = hours_for(&settings, &month);
        for (row, months) in &mut rows {
            months[index] = Some(month_hours(&ledger, current[&row.id], month, now, |(division, _)| division == row.division, &records, &per_shift));
        }
    }
    // 在原事业部名下一班都没有的（年初第一天就调走的）不占一行；现在的归属总是列
    rows.retain(|(row, months)| row.division == current[&row.id].division || months.iter().flatten().any(|month| month.shifts > 0));
    let today = now.date_naive();
    let mut divisions: BTreeMap<String, Vec<SummaryDevice>> = BTreeMap::new();
    for (device, months) in rows {
        let status = crate::devices::pg::status_on(db, device.id, today)?;
        let profile = profiles.get(&device.id).cloned().unwrap_or_default();
        divisions.entry(device.division.clone()).or_default().push(SummaryDevice { device, profile, status, months });
    }
    Ok(divisions.into_iter().map(|(division, devices)| SummaryDivision { division, devices }).collect())
}

/// 点检表印刷版：矩阵之外还要每班的签名、工时与当月工时合计。
pub fn check_form(
    db: &mut impl GenericClient,
    device: &Device,
    month: InspectionMonth,
    now: &FactoryTime,
    view: &ShiftView,
) -> anyhow::Result<CheckForm> {
    let ledger = crate::ledger::pg::load(db, vec![device.clone()], month.first_day, month.last_day)?;
    let matrix = crate::reporting::pg::build_matrix_from_ledger(db, &ledger, device, month, now, view)?;
    let records = record_hours(db, &[device.id], month.first_day, month.last_day)?;
    let per_shift = hours_for(&shift_hours_rows(db)?, &month);
    let total = month_hours(&ledger, device, month, now, |unit| view.shows(device.id, unit), &records, &per_shift);
    let profile: DeviceProfile = device_profile::pg::load(db, device.id)?;
    let mut signers: HashMap<(NaiveDate, &'static str), String> = HashMap::new();
    let mut hours: HashMap<(NaiveDate, &'static str), RecordHours> = HashMap::new();
    for row in db.query(
        "SELECT id, biz_date, shift_key, signer FROM submissions WHERE device_id=$1 AND record_state='current' AND biz_date BETWEEN $2 AND $3",
        &[&device.id, &month.first_day.to_string(), &month.last_day.to_string()],
    )? {
        let (id, day, shift, signer): (i64, String, String, String) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?, row.try_get(3)?);
        let (Some(day), Some(shift)) = (ei_core::calendar::parse_date(&day), Shift::from_key(&shift)) else { continue };
        // 不在本范围名下、未授权查看的班次，签名与工时同矩阵一样不给（#4 第 8 条）
        if !view.shows(device.id, ledger.attribution(device, day, shift, ledger.state(device, day, shift, now))) {
            continue;
        }
        signers.insert((day, shift.key()), signer);
        if let Some(filled) = records.get(&id) {
            hours.insert((day, shift.key()), *filled);
        }
    }
    Ok(CheckForm { matrix, month, profile, signers, hours, per_shift, total })
}
