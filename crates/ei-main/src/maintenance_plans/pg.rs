//! 保养与精度检测计划的 PostgreSQL 读写（工单 #38）。口径见上一级模块说明。
//! 读函数收 `GenericClient`；写函数只收 `postgres::Transaction`，在 `crate::pg::write_tx` 的事务体里调用
//! （`import_last_tests` 自己按批开短事务）。事务体可能被整段重跑，里面只做库操作。
//!
//! 并发口径（写操作规矩三、四、五）：
//!   - 上报是「先查同设备同类型同月份有没有、再插」：进门先锁这一台设备（`lock_device`，`FOR NO KEY UPDATE`，
//!     与外键插入不互斥），同一台设备的两次上报排队，不会两边都以为「没有重复」而漏掉提示；不同设备之间不排队。
//!   - 撤回是带条件的更新（`WHERE … withdrawn_at IS NULL`）：两人同时撤回同一条，只有一个改得动，另一个得到「已撤回」；不锁设备。
//!   - 指标与设置是单行的插入或更新：先 `SELECT … FOR UPDATE` 读旧值（留痕写「旧 → 新」），再 `ON CONFLICT DO UPDATE`；
//!     只锁这一行，与上报互不相干。
//!   - 上次精度检测时间导入：事务外先校验整表（任何一行不对整表不写），再按设备号升序每 [`IMPORT_BATCH`] 条一个短事务，
//!     一条 `INSERT … SELECT FROM UNNEST … ON CONFLICT DO UPDATE` 写完一批，没变的行不改；不锁设备档案。

use super::{
    AUDIT_LAST_TESTS, AUDIT_QUOTA, AUDIT_REPORT, AUDIT_SETTINGS, AUDIT_WITHDRAW,
    DEFAULT_INTERVAL_DAYS, DEFAULT_PUBLISH_DAY, KIND_LEVEL1, KIND_LEVEL2, KIND_PRECISION,
    LastTestLine, Level1Progress, MAX_LEVEL1_TARGET, NOTICE_DUPLICATE, NewPlan, PlanRow, Settings,
    clip_note, level1_progress, parse_month, precision_interval,
};
use crate::devices::Device;
use crate::pg::{lock_device, update_one, write_tx};
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::store::now_text;
use crate::store::pg::{audit, notify};
use chrono::NaiveDate;
use postgres::{Client, GenericClient, Row, Transaction};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// 上次精度检测时间导入：每批几条（每批一个短事务）。
pub const IMPORT_BATCH: usize = 200;

/// 撤回时找不到或已撤回的回话。
pub const ALREADY_WITHDRAWN: &str = "这条计划已经撤回了（可能别人刚撤回），刷新页面看最新状态";

/// 读设置；没保存过按默认值。
pub fn settings(db: &mut impl GenericClient) -> anyhow::Result<Settings> {
    let row = db.query_opt("SELECT precision_interval_days, publish_day, updated_by, updated_at FROM maintenance_plan_settings WHERE id=1", &[])?;
    Ok(match row {
        Some(row) => Settings {
            interval_days: row.try_get(0)?,
            publish_day: row.try_get(1)?,
            updated_by: row.try_get(2)?,
            updated_at: row.try_get(3)?,
        },
        None => Settings {
            interval_days: DEFAULT_INTERVAL_DAYS,
            publish_day: DEFAULT_PUBLISH_DAY,
            updated_by: None,
            updated_at: None,
        },
    })
}

/// 改设置（精度检测间隔阈值、出表时点），留痕写旧值与新值。入参须已过 `checked_settings`。
pub fn save_settings(
    tx: &mut Transaction<'_>,
    interval_days: i64,
    publish_day: i64,
    actor: &str,
) -> anyhow::Result<()> {
    let old = tx.query_opt("SELECT precision_interval_days, publish_day FROM maintenance_plan_settings WHERE id=1 FOR UPDATE", &[])?;
    let (old_interval, old_day): (i64, i64) = match old {
        Some(row) => (row.try_get(0)?, row.try_get(1)?),
        None => (DEFAULT_INTERVAL_DAYS, DEFAULT_PUBLISH_DAY),
    };
    tx.execute(
        "INSERT INTO maintenance_plan_settings(id, precision_interval_days, publish_day, updated_by, updated_at) VALUES (1,$1,$2,$3,$4) \
         ON CONFLICT (id) DO UPDATE SET precision_interval_days=EXCLUDED.precision_interval_days, publish_day=EXCLUDED.publish_day, \
         updated_by=EXCLUDED.updated_by, updated_at=EXCLUDED.updated_at",
        &[&interval_days, &publish_day, &actor, &now_text()],
    )?;
    audit(
        tx,
        actor,
        AUDIT_SETTINGS,
        &format!(
            "精度检测间隔阈值 {old_interval} → {interval_days} 天；出表时点 每月 {old_day} → {publish_day} 号之后"
        ),
    )?;
    Ok(())
}

/// 上报的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportOutcome {
    /// 已落库（计划行 id；是否是提示后坚持上报的重复计划）
    Saved {
        /// 计划行 id
        id: i64,
        /// 重复计划（已标红、已提醒设备部门）
        duplicate: bool,
    },
    /// 命中查重、还没确认：给出已有的同设备同类型同月份计划，页面当场提示，确认后再报（项目方定「提示后还能报」）
    NeedsConfirm(Vec<ExistingPlan>),
}

/// 查重命中的已有计划（提示用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExistingPlan {
    /// 计划行 id
    pub id: i64,
    /// 计划日期
    pub plan_date: String,
    /// 上报人
    pub reported_by: String,
    /// 上报时刻
    pub reported_at: String,
}

/// 上报一条计划。设备须在范围内、在用；命中查重（同设备 + 同类型 + 同计划月份、没撤回）且 `confirmed` 为假时不写，
/// 返回 `NeedsConfirm`；确认后照样落库、记「提示后坚持上报」，并给设备部门发一条系统内通知（计划页该组标红）。
pub fn report_plan(
    tx: &mut Transaction<'_>,
    scope: &Scope,
    device: &Device,
    plan: &NewPlan,
    confirmed: bool,
    actor: &str,
) -> anyhow::Result<ReportOutcome> {
    scope.assert_division(&device.division)?;
    anyhow::ensure!(
        device.retired_at.is_none(),
        "设备 {} 已报废，不能再排计划",
        device.code
    );
    lock_device(tx, device.id)?;
    let month = plan.plan_month();
    let existing: Vec<ExistingPlan> = tx
        .query(
            "SELECT id, plan_date, reported_by, reported_at FROM maintenance_plans \
             WHERE device_id=$1 AND kind=$2 AND plan_month=$3 AND withdrawn_at IS NULL ORDER BY id",
            &[&device.id, &plan.kind, &month],
        )?
        .iter()
        .map(|row| {
            Ok(ExistingPlan {
                id: row.try_get(0)?,
                plan_date: row.try_get(1)?,
                reported_by: row.try_get(2)?,
                reported_at: row.try_get(3)?,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    let duplicate = !existing.is_empty();
    if duplicate && !confirmed {
        return Ok(ReportOutcome::NeedsConfirm(existing));
    }
    let id: i64 = tx
        .query_one(
            "INSERT INTO maintenance_plans(device_id, division, kind, plan_date, plan_month, note, reported_by, reported_at, dup_confirmed) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id",
            &[&device.id, &device.division, &plan.kind, &plan.plan_date.to_string(), &month, &plan.note, &actor, &now_text(), &(duplicate as i64)],
        )?
        .try_get(0)?;
    let mut detail = format!(
        "{}（{}，{}）{} 计划日期 {}",
        device.code, device.name, device.division, plan.kind, plan.plan_date
    );
    if duplicate {
        detail.push_str(&format!(
            "；同月已有 {} 条同类计划，提示后坚持上报",
            existing.len()
        ));
    }
    audit(tx, actor, AUDIT_REPORT, &detail)?;
    if duplicate {
        let title = format!("{} {} {} 重复上报", device.code, month, plan.kind);
        let body = format!(
            "{}（{}）{} 的{}已有 {} 条计划，{} 提示后仍上报了一条（计划日期 {}）。请在保养与精度检测计划页核对，多余的可撤回。",
            device.code,
            device.division,
            month,
            plan.kind,
            existing.len(),
            actor,
            plan.plan_date
        );
        // 事业部为空 = 只给设备部门与管理员看（项目方定「后台会标红提醒设备管理部门」）；每条重复计划一条通知
        notify(
            tx,
            NOTICE_DUPLICATE,
            &title,
            &body,
            Some(device.id),
            None,
            Some(&format!("{NOTICE_DUPLICATE}:{id}")),
        )?;
    }
    Ok(ReportOutcome::Saved { id, duplicate })
}

/// 计划行所属事业部与设备（撤回前查范围用）；没有返回 None。
pub fn plan_owner(
    db: &mut impl GenericClient,
    plan_id: i64,
) -> anyhow::Result<Option<(i64, String)>> {
    db.query_opt(
        "SELECT device_id, division FROM maintenance_plans WHERE id=$1",
        &[&plan_id],
    )?
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .transpose()
}

/// 撤回一条计划（写原因、留痕）。带条件更新：两人同时撤回只有一个改得动，另一个得到 [`ALREADY_WITHDRAWN`]。
pub fn withdraw_plan(
    tx: &mut Transaction<'_>,
    scope: &Scope,
    plan_id: i64,
    reason: &str,
    actor: &str,
) -> anyhow::Result<()> {
    let reason = clip_note(reason);
    anyhow::ensure!(
        !reason.is_empty(),
        "请写明撤回原因（如「重复上报」「设备停产」）"
    );
    let row = tx
        .query_opt(
            "SELECT p.division, p.kind, p.plan_date, d.code FROM maintenance_plans p JOIN devices d ON d.id=p.device_id WHERE p.id=$1",
            &[&plan_id],
        )?
        .ok_or_else(|| anyhow::anyhow!(ALREADY_WITHDRAWN))?;
    let (division, kind, plan_date, code): (String, String, String, String) = (
        row.try_get(0)?,
        row.try_get(1)?,
        row.try_get(2)?,
        row.try_get(3)?,
    );
    scope.assert_division(&division)?;
    let changed = update_one(
        tx,
        "UPDATE maintenance_plans SET withdrawn_at=$1, withdrawn_by=$2, withdraw_reason=$3 WHERE id=$4 AND withdrawn_at IS NULL",
        &[&now_text(), &actor, &reason, &plan_id],
    )?;
    anyhow::ensure!(changed, ALREADY_WITHDRAWN);
    audit(
        tx,
        actor,
        AUDIT_WITHDRAW,
        &format!("{code}（{division}）{kind} 计划日期 {plan_date}，原因：{reason}"),
    )?;
    Ok(())
}

const PLAN_COLUMNS: &str = "p.id, p.device_id, d.code, d.name, p.division, p.kind, p.plan_date, p.plan_month, p.note, p.reported_by, p.reported_at, \
     p.dup_confirmed, p.withdrawn_at, p.withdrawn_by, p.withdraw_reason, \
     count(*) FILTER (WHERE p.withdrawn_at IS NULL) OVER (PARTITION BY p.device_id, p.kind, p.plan_month)";

fn plan_from_row(row: &Row) -> anyhow::Result<PlanRow> {
    Ok(PlanRow {
        id: row.try_get(0)?,
        device_id: row.try_get(1)?,
        device_code: row.try_get(2)?,
        device_name: row.try_get(3)?,
        division: row.try_get(4)?,
        kind: row.try_get(5)?,
        plan_date: row.try_get(6)?,
        plan_month: row.try_get(7)?,
        note: row.try_get(8)?,
        reported_by: row.try_get(9)?,
        reported_at: row.try_get(10)?,
        dup_confirmed: row.try_get::<_, i64>(11)? != 0,
        withdrawn_at: row.try_get(12)?,
        withdrawn_by: row.try_get(13)?,
        withdraw_reason: row.try_get(14)?,
        same_group: row.try_get(15)?,
        interval: None,
    })
}

fn kind_order() -> &'static str {
    "CASE p.kind WHEN '一级保养' THEN 1 WHEN '二级保养' THEN 2 ELSE 3 END"
}

/// 范围内若干计划月份的计划（含已撤回的，页面划掉显示），按事业部、类型、计划日期、设备编号排；精度检测行带间隔判定。
/// kind 为 None = 三类都要。
pub fn plans_in_months(
    db: &mut impl GenericClient,
    scope: &Scope,
    months: &[String],
    kind: Option<&str>,
    threshold_days: i64,
) -> anyhow::Result<Vec<PlanRow>> {
    let mut args = SqlArgs::new();
    let months_arg = args.push(months.to_vec());
    let mut sql = format!(
        "SELECT {PLAN_COLUMNS} FROM maintenance_plans p JOIN devices d ON d.id=p.device_id WHERE p.plan_month = ANY({months_arg})"
    );
    if let Some(kind) = kind {
        sql.push_str(&format!(" AND p.kind = {}", args.push(kind.to_string())));
    }
    sql.push_str(&scope.pg_filter("p.division", &mut args));
    sql.push_str(&format!(
        " ORDER BY p.division COLLATE \"C\", {}, p.plan_date COLLATE \"C\", d.code COLLATE \"C\", p.id",
        kind_order()
    ));
    let mut plans: Vec<PlanRow> = db
        .query(&sql, &args.as_params())?
        .iter()
        .map(plan_from_row)
        .collect::<anyhow::Result<_>>()?;
    attach_intervals(db, &mut plans, threshold_days)?;
    Ok(plans)
}

/// 给精度检测行算间隔：起点取上次检测日期与这台设备更早一次已排（没撤回）精度检测中较晚的那个。
fn attach_intervals(
    db: &mut impl GenericClient,
    plans: &mut [PlanRow],
    threshold_days: i64,
) -> anyhow::Result<()> {
    let mut device_ids: Vec<i64> = plans
        .iter()
        .filter(|p| p.kind == KIND_PRECISION)
        .map(|p| p.device_id)
        .collect();
    device_ids.sort_unstable();
    device_ids.dedup();
    if device_ids.is_empty() {
        return Ok(());
    }
    let last: HashMap<i64, NaiveDate> = db
        .query(
            "SELECT device_id, last_date FROM precision_last_tests WHERE device_id = ANY($1)",
            &[&device_ids],
        )?
        .iter()
        .filter_map(|row| {
            Some((
                row.get::<_, i64>(0),
                NaiveDate::parse_from_str(&row.get::<_, String>(1), "%Y-%m-%d").ok()?,
            ))
        })
        .collect();
    let mut planned: HashMap<i64, Vec<NaiveDate>> = HashMap::new();
    for row in db.query(
        "SELECT device_id, plan_date FROM maintenance_plans WHERE device_id = ANY($1) AND kind=$2 AND withdrawn_at IS NULL",
        &[&device_ids, &KIND_PRECISION],
    )? {
        if let Ok(date) = NaiveDate::parse_from_str(&row.get::<_, String>(1), "%Y-%m-%d") {
            planned.entry(row.get(0)).or_default().push(date);
        }
    }
    for plan in plans.iter_mut().filter(|p| p.kind == KIND_PRECISION) {
        let Ok(date) = NaiveDate::parse_from_str(&plan.plan_date, "%Y-%m-%d") else {
            continue;
        };
        let earlier = planned
            .get(&plan.device_id)
            .and_then(|dates| dates.iter().filter(|d| **d < date).max().copied());
        plan.interval = Some(precision_interval(
            date,
            last.get(&plan.device_id).copied(),
            earlier,
            threshold_days,
        ));
    }
    Ok(())
}

/// 某月范围内各事业部二级保养排了几台（去重设备，撤回的不算）。
pub fn level2_counts(
    db: &mut impl GenericClient,
    scope: &Scope,
    month: &str,
) -> anyhow::Result<HashMap<String, i64>> {
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT division, count(DISTINCT device_id) FROM maintenance_plans WHERE plan_month={} AND kind={} AND withdrawn_at IS NULL{} GROUP BY division",
        args.push(month.to_string()),
        args.push(KIND_LEVEL2.to_string()),
        scope.pg_filter("division", &mut args)
    );
    db.query(&sql, &args.as_params())?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// 某年范围内各事业部一级保养逐月台次（同设备同月只算一台次，撤回的不算）。
pub fn level1_monthly(
    db: &mut impl GenericClient,
    scope: &Scope,
    year: i32,
) -> anyhow::Result<HashMap<String, [i64; 12]>> {
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT division, plan_month, count(DISTINCT device_id) FROM maintenance_plans \
         WHERE plan_month = ANY({}) AND kind={} AND withdrawn_at IS NULL{} GROUP BY division, plan_month",
        args.push(super::year_months(year)),
        args.push(KIND_LEVEL1.to_string()),
        scope.pg_filter("division", &mut args)
    );
    let mut map: HashMap<String, [i64; 12]> = HashMap::new();
    for row in db.query(&sql, &args.as_params())? {
        let month: String = row.try_get(1)?;
        if let Some((_, index)) = parse_month(&month) {
            map.entry(row.try_get(0)?).or_insert([0; 12])[index as usize - 1] = row.try_get(2)?;
        }
    }
    Ok(map)
}

/// 某年范围内各事业部一级保养年度指标。
pub fn quotas(
    db: &mut impl GenericClient,
    scope: &Scope,
    year: i32,
) -> anyhow::Result<HashMap<String, i64>> {
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT division, level1_target FROM maintenance_quotas WHERE year={}{}",
        args.push(year as i64),
        scope.pg_filter("division", &mut args)
    );
    db.query(&sql, &args.as_params())?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect()
}

/// 指标一行（设置页展示）。
#[derive(Debug, Clone, Serialize)]
pub struct QuotaRow {
    /// 事业部
    pub division: String,
    /// 指标（没设为空）
    pub target: Option<i64>,
    /// 最后修改人
    pub updated_by: Option<String>,
    /// 最后修改时刻
    pub updated_at: Option<String>,
}

/// 某年各事业部的指标（divisions 里每个都给一行，没设的空着）。
pub fn quota_rows(
    db: &mut impl GenericClient,
    divisions: &[String],
    year: i32,
) -> anyhow::Result<Vec<QuotaRow>> {
    let mut set: HashMap<String, (i64, String, String)> = HashMap::new();
    for row in db.query("SELECT division, level1_target, updated_by, updated_at FROM maintenance_quotas WHERE year=$1", &[&(year as i64)])? {
        set.insert(row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?, row.try_get(3)?));
    }
    Ok(divisions
        .iter()
        .map(|division| {
            let found = set.remove(division);
            QuotaRow {
                division: division.clone(),
                target: found.as_ref().map(|f| f.0),
                updated_by: found.as_ref().map(|f| f.1.clone()),
                updated_at: found.map(|f| f.2),
            }
        })
        .collect())
}

/// 设某事业部某年一级保养指标，留痕写旧值与新值。
pub fn set_quota(
    tx: &mut Transaction<'_>,
    division: &str,
    year: i32,
    target: i64,
    actor: &str,
) -> anyhow::Result<()> {
    let division = division.trim();
    anyhow::ensure!(!division.is_empty(), "缺少事业部");
    anyhow::ensure!(
        (0..=MAX_LEVEL1_TARGET).contains(&target),
        "一级保养年度指标要在 0–{MAX_LEVEL1_TARGET} 台次之间"
    );
    anyhow::ensure!((2000..=2100).contains(&year), "年份不对");
    let old: Option<i64> = tx
        .query_opt(
            "SELECT level1_target FROM maintenance_quotas WHERE division=$1 AND year=$2 FOR UPDATE",
            &[&division, &(year as i64)],
        )?
        .map(|row| row.try_get(0))
        .transpose()?;
    tx.execute(
        "INSERT INTO maintenance_quotas(division, year, level1_target, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5) \
         ON CONFLICT (division, year) DO UPDATE SET level1_target=EXCLUDED.level1_target, updated_by=EXCLUDED.updated_by, updated_at=EXCLUDED.updated_at",
        &[&division, &(year as i64), &target, &actor, &now_text()],
    )?;
    let old_text = old.map(|n| n.to_string()).unwrap_or_else(|| "未设".into());
    audit(
        tx,
        actor,
        AUDIT_QUOTA,
        &format!("{division} {year} 年一级保养指标 {old_text} → {target} 台次"),
    )?;
    Ok(())
}

/// 范围内各事业部一级保养年度进度（看到 month 所在月）。
pub fn level1_overview(
    db: &mut impl GenericClient,
    scope: &Scope,
    divisions: &[String],
    month: &str,
) -> anyhow::Result<Vec<Level1Progress>> {
    let (year, index) = parse_month(month).ok_or_else(|| anyhow::anyhow!("月份格式不对"))?;
    let monthly = level1_monthly(db, scope, year)?;
    let targets = quotas(db, scope, year)?;
    Ok(divisions
        .iter()
        .map(|division| {
            level1_progress(
                division,
                year,
                targets.get(division).copied(),
                monthly.get(division).unwrap_or(&[0; 12]),
                index,
            )
        })
        .collect())
}

/// 上次精度检测时间一行（范围内在用设备，没导入的日期为空）。
#[derive(Debug, Clone, Serialize)]
pub struct LastTestRow {
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 上次精度检测日期
    pub last_date: Option<String>,
    /// 备注
    pub note: String,
    /// 最后导入人
    pub updated_by: Option<String>,
    /// 最后导入时刻
    pub updated_at: Option<String>,
}

/// 范围内在用设备的上次精度检测日期，按事业部、编号排。
pub fn last_tests(db: &mut impl GenericClient, scope: &Scope) -> anyhow::Result<Vec<LastTestRow>> {
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT d.id, d.code, d.name, d.division, t.last_date, COALESCE(t.note, ''), t.updated_by, t.updated_at \
         FROM devices d LEFT JOIN precision_last_tests t ON t.device_id=d.id WHERE d.retired_at IS NULL{} \
         ORDER BY d.division COLLATE \"C\", d.code COLLATE \"C\", d.id",
        scope.pg_filter("d.division", &mut args)
    );
    db.query(&sql, &args.as_params())?
        .iter()
        .map(|row| {
            Ok(LastTestRow {
                device_id: row.try_get(0)?,
                code: row.try_get(1)?,
                name: row.try_get(2)?,
                division: row.try_get(3)?,
                last_date: row.try_get(4)?,
                note: row.try_get(5)?,
                updated_by: row.try_get(6)?,
                updated_at: row.try_get(7)?,
            })
        })
        .collect()
}

/// 导入结果。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ImportOutcome {
    /// 有问题的行（行号, 设备编号, 原因）；不为空时整表没写
    pub errors: Vec<(usize, String, String)>,
    /// 表里的有效行数
    pub rows: usize,
    /// 实际新增或改动的设备数（与现有值相同的不改）
    pub changed: u64,
}

/// 导入上次精度检测时间。先在事务外校验整表：日期认不出、晚于今天、编号不存在（或已报废）、不在本人范围、
/// 同一编号出现两次，任何一行不对就整表不写、逐行给原因。全部对了再按设备号升序分批写（见模块说明）。
pub fn import_last_tests(
    client: &mut Client,
    scope: &Scope,
    lines: &[LastTestLine],
    actor: &str,
) -> anyhow::Result<ImportOutcome> {
    let active: HashMap<String, (i64, String)> = client
        .query(
            "SELECT code, id, division FROM devices WHERE retired_at IS NULL",
            &[],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?))))
        .collect::<anyhow::Result<_>>()?;
    let mut outcome = ImportOutcome {
        rows: lines.len(),
        ..Default::default()
    };
    let mut seen: HashMap<&str, usize> = HashMap::new();
    let mut records: BTreeMap<i64, (String, String)> = BTreeMap::new();
    for line in lines {
        let fail = |reason: String| (line.line, line.code.clone(), reason);
        if let Some(first) = seen.insert(line.code.as_str(), line.line) {
            outcome
                .errors
                .push(fail(format!("与第 {first} 行编号重复")));
            continue;
        }
        let (date, note) = match &line.parsed {
            Ok(parsed) => parsed,
            Err(reason) => {
                outcome.errors.push(fail(reason.clone()));
                continue;
            }
        };
        match active.get(&line.code) {
            None => outcome
                .errors
                .push(fail("设备名单里没有这个编号（或已报废）".into())),
            Some((_, division)) if !scope.can_see(division) => outcome
                .errors
                .push(fail(format!("不在你管的事业部（属 {division}）"))),
            Some((id, _)) => {
                records.insert(*id, (date.to_string(), note.clone()));
            }
        }
    }
    if !outcome.errors.is_empty() || records.is_empty() {
        return Ok(outcome);
    }
    let records: Vec<(i64, String, String)> = records
        .into_iter()
        .map(|(id, (date, note))| (id, date, note))
        .collect();
    let batches = records.len().div_ceil(IMPORT_BATCH);
    for (index, batch) in records.chunks(IMPORT_BATCH).enumerate() {
        let ids: Vec<i64> = batch.iter().map(|r| r.0).collect();
        let dates: Vec<String> = batch.iter().map(|r| r.1.clone()).collect();
        let notes: Vec<String> = batch.iter().map(|r| r.2.clone()).collect();
        outcome.changed += write_tx(client, "导入上次精度检测时间", |tx| {
            let changed = tx.execute(
                "INSERT INTO precision_last_tests(device_id, last_date, note, updated_by, updated_at) \
                 SELECT u.device_id, u.last_date, u.note, $4, $5 FROM UNNEST($1::bigint[], $2::text[], $3::text[]) AS u(device_id, last_date, note) \
                 ON CONFLICT (device_id) DO UPDATE SET last_date=EXCLUDED.last_date, note=EXCLUDED.note, updated_by=EXCLUDED.updated_by, updated_at=EXCLUDED.updated_at \
                 WHERE (precision_last_tests.last_date, precision_last_tests.note) IS DISTINCT FROM (EXCLUDED.last_date, EXCLUDED.note)",
                &[&ids, &dates, &notes, &actor, &now_text()],
            )?;
            let batch_text = if batches > 1 {
                format!("第 {}/{batches} 批，", index + 1)
            } else {
                String::new()
            };
            audit(
                tx,
                actor,
                AUDIT_LAST_TESTS,
                &format!(
                    "{batch_text}{} 台设备，新增或改动 {changed} 台",
                    batch.len()
                ),
            )?;
            Ok(changed)
        })?;
    }
    Ok(outcome)
}
