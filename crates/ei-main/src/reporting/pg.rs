//! 报表取数的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `reporting.rs` 并存，一次切换时并回）。
//!
//! 只换取数：矩阵拼法、事件时长与状态说明、期间报表分组、免检班次计数都调 SQLite 版的同一份（`super::`），口径不分叉。
//! 全是只读查询，收 `&mut impl GenericClient`（网页池连接或只读事务都行）；不开写事务、不加锁。
//! 文本排序一律 `COLLATE "C"`（与 SQLite 默认字节序一致）。
//!
//! 依赖 #42 的判定引擎 PostgreSQL 版（`ledger::pg`）的三处——按设备月矩阵、期间报表、事件免检班次数——
//! 先给出「已载入判定账」的拼法（`*_from_ledger`），等 `ledger::pg` 推上来后补上取数外壳。

use super::{EventFilter, EventRaw, EventRow, Matrix, MatrixInputs, MatrixItemRow, Timeline};
use crate::devices::Device;
use crate::ledger::ShiftLedger;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth};
use postgres::GenericClient;
use std::collections::HashMap;

impl Timeline {
    /// 取设备的「模板 × 版本」时间线（口径同 SQLite 版 `Timeline::load`）。
    fn load_pg(db: &mut impl GenericClient, device: &Device) -> anyhow::Result<Timeline> {
        let bindings: Vec<(String, Option<i64>)> = db
            .query("SELECT changed_at, template_id FROM device_template_bindings WHERE device_id=$1 ORDER BY changed_at COLLATE \"C\", id", &[&device.id])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<anyhow::Result<_>>()?;
        let ids: Vec<i64> = Timeline::template_ids(&bindings, device).into_iter().collect();
        let mut versions: HashMap<i64, Vec<(String, i64)>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        // 多个模板一条语句取齐（SQLite 版逐模板查）
        for row in db.query("SELECT template_id, published_at, version FROM template_versions WHERE template_id = ANY($1) ORDER BY template_id, version", &[&ids])? {
            versions.entry(row.try_get(0)?).or_default().push((row.try_get(1)?, row.try_get(2)?));
        }
        Ok(Timeline::from_parts(bindings, versions, device))
    }
}

/// 由已载入的判定账生成一台设备一个点检月的矩阵（口径同 SQLite 版 `build_matrix_visible`）。
/// ledger 须覆盖该设备该点检月（#42 的 `ledger::pg` 载入）。
pub fn build_matrix_from_ledger(
    db: &mut impl GenericClient,
    ledger: &ShiftLedger,
    device: &Device,
    month: InspectionMonth,
    now: &FactoryTime,
    visible_from: Option<NaiveDate>,
) -> anyhow::Result<Matrix> {
    let timeline = Timeline::load_pg(db, device)?;
    let rows: Vec<MatrixItemRow> = db
        .query(
            "SELECT s.id, s.template_id, s.template_version, i.item_id, i.item_name, i.status FROM submissions s JOIN submission_items i ON i.submission_id=s.id \
             WHERE s.device_id=$1 AND s.record_state='current' AND s.biz_date BETWEEN $2 AND $3 AND i.item_id IS NOT NULL",
            &[&device.id, &month.first_day.to_string(), &month.last_day.to_string()],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?, row.try_get(3)?, row.try_get(4)?, row.try_get(5)?)))
        .collect::<anyhow::Result<_>>()?;
    // 两个回调都要用连接：矩阵拼法是同步顺序调用，借用不重叠，用 RefCell 分给两个闭包
    let db = std::cell::RefCell::new(db);
    super::assemble_matrix(
        MatrixInputs { device, month, now, visible_from, ledger, timeline: &timeline, rows },
        |template_id, version| crate::templates_store::pg::version_items(&mut **db.borrow_mut(), template_id, version),
        |template_id| {
            let row = db.borrow_mut().query_opt("SELECT name FROM templates WHERE id=$1", &[&template_id])?;
            Ok(match row {
                Some(row) => row.try_get(0)?,
                None => String::new(),
            })
        },
    )
}

/// 范围内的在用设备（按编号字节序，同 SQLite 版）。
pub fn visible_devices(db: &mut impl GenericClient, scope: &Scope) -> anyhow::Result<Vec<Device>> {
    Ok(crate::devices::pg::all_devices(db)?.into_iter().filter(|d| d.retired_at.is_none() && scope.can_see(&d.division)).collect())
}

/// 范围内「期间里曾经在用」的设备（#63②，日/周/月报、只读接口报表、年度点检汇总用；按编号字节序）：在用的，加上 `first` 当天
/// 之后才停用（报废）的。报废不追溯：它在用时的按时、逾期、漏检照算，数字不会因为后来报废而变，与点检月汇总包一致；
/// 停用生效之后的班次由判定账按「报废」状态处理，不会算成漏检。
///
/// 停用起始日不晚于 `first` 的（工单 #76③，项目方 2026-12-23 定：列，与点检月汇总包一致）：办停用那一刻之前已经出了结论的班次
/// ——有点检记录，或已冻结成漏检／摆渡失败待核——判定账照算（判定账按「出结论时刻已登记的状态」判，停用日当天、
/// 停用日填早了的那几天都是这样），所以 `first` 当天及之后还有这类结论的设备也要列；没有的照旧不列
/// （否则报废多年的设备会一直占着报表）。日报、起始日为周一的周报、起始日为 21 日的月报都走这里。
pub fn devices_in_period(db: &mut impl GenericClient, scope: &Scope, first: NaiveDate) -> anyhow::Result<Vec<Device>> {
    // 停用起始日取状态区间里那条没有止日的「报废」；万一没有（早期数据），退回档案上的停用时刻
    let retired_during: std::collections::HashSet<i64> = db
        .query(
            "SELECT d.id FROM devices d \
             LEFT JOIN device_status_periods p ON p.device_id=d.id AND p.status=$1 AND p.last_day IS NULL \
             WHERE d.retired_at IS NOT NULL GROUP BY d.id, d.retired_at \
             HAVING COALESCE(MAX(p.first_day), substr(d.retired_at,1,10)) COLLATE \"C\" > $2 \
                 OR EXISTS (SELECT 1 FROM submissions s WHERE s.device_id=d.id AND s.biz_date COLLATE \"C\" >= $2 AND s.record_state<>'supplement') \
                 OR EXISTS (SELECT 1 FROM missed_shift_verdicts v WHERE v.device_id=d.id AND v.biz_date COLLATE \"C\" >= $2 AND v.state<>'overturned')",
            &[&crate::devices::STATUS_RETIRED, &first.to_string()],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    Ok(crate::devices::pg::all_devices(db)?
        .into_iter()
        .filter(|d| (d.retired_at.is_none() || retired_during.contains(&d.id)) && scope.can_see(&d.division))
        .collect())
}

/// 范围内的事业部：限定范围 = 那几个事业部；全厂 = 在用设备里出现过的全部事业部（字节序）。
pub fn visible_divisions(db: &mut impl GenericClient, scope: &Scope) -> anyhow::Result<Vec<String>> {
    if let Some(list) = &scope.divisions {
        return Ok(list.clone());
    }
    db.query("SELECT DISTINCT division COLLATE \"C\" FROM devices WHERE retired_at IS NULL ORDER BY 1", &[])?
        .iter()
        .map(|row| Ok(row.try_get(0)?))
        .collect()
}

/// 由已算好的期间统计分组成报表（口径同 SQLite 版 `period_report`；tally 由 #42 的 `ledger::pg` 计算，
/// 须已按 `pilot::pg::visible_from_map` 去掉调拨前班次）。
pub fn period_report_from_tally(db: &mut impl GenericClient, scope: &Scope, devices: Vec<Device>, tally: crate::ledger::PeriodTally) -> anyhow::Result<super::PeriodReport> {
    let mut divisions = visible_divisions(db, scope)?;
    if scope.divisions.is_none() {
        // 期间里在用、现已全部停用的事业部也要列出来，否则各事业部相加对不上合计（#63②）
        divisions.extend(devices.iter().map(|d| d.division.clone()));
        divisions.sort();
        divisions.dedup();
    }
    Ok(super::group_period(scope, devices, tally, divisions))
}

/// 期间报表（日报、周报、月报与完成统计共用；口径同 SQLite 版 `period_report`）。只读。
/// 调拨进本范围的设备只算调拨日之后的班次（`pilot::pg::visible_from_map`），统计调 #42 的 `ledger::pg::tally_period_visible`。
pub fn period_report(
    db: &mut impl GenericClient,
    scope: &Scope,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
) -> anyhow::Result<super::PeriodReport> {
    let visible_from = crate::pilot::pg::visible_from_map(db, scope, &devices)?;
    let tally = crate::ledger::pg::tally_period_visible(db, devices.clone(), first, last, now, &visible_from)?;
    period_report_from_tally(db, scope, devices, tally)
}

/// 一批事件各自持续期间的免检班次数（口径同 SQLite 版 `event_exempt_shift_count`，顺序与 events 一致）。只读。
/// SQLite 版逐条事件载一次判定账；这里按设备分组，每台设备载一次、覆盖它名下各事件的最早开始日到最晚结束日。
pub fn event_exempt_shift_counts(db: &mut impl GenericClient, events: &[EventRow], now: &FactoryTime) -> anyhow::Result<Vec<i64>> {
    let mut spans: std::collections::BTreeMap<i64, (NaiveDate, NaiveDate)> = std::collections::BTreeMap::new();
    for (first, last, device_id) in events.iter().filter_map(|e| event_span(e, now).map(|(f, l)| (f, l, e.device_id))) {
        let span = spans.entry(device_id).or_insert((first, last));
        span.0 = span.0.min(first);
        span.1 = span.1.max(last);
    }
    let mut ledgers: HashMap<i64, (Device, ShiftLedger)> = HashMap::new();
    for (device_id, (first, last)) in spans {
        let Some(device) = crate::devices::pg::get_device(db, device_id)? else { continue };
        let ledger = crate::ledger::pg::load(db, vec![device.clone()], first, last)?;
        ledgers.insert(device_id, (device, ledger));
    }
    Ok(events
        .iter()
        .map(|event| ledgers.get(&event.device_id).map(|(device, ledger)| event_exempt_shift_count_from_ledger(ledger, device, event, now)).unwrap_or(0))
        .collect())
}

/// 异常事件清单（口径同 SQLite 版 `event_rows`：重算撤销的留档不列，进行中的排前面，再按开始时刻倒序）。
pub fn event_rows(db: &mut impl GenericClient, scope: &Scope, filter: &EventFilter, now: &FactoryTime) -> anyhow::Result<Vec<EventRow>> {
    let mut args = SqlArgs::new();
    let clause = scope.pg_filter("e.division", &mut args);
    let mut sql = format!(
        "SELECT e.id, e.device_id, d.code, d.name, e.division, e.team, e.item_name, e.opened_at, e.last_seen_at, e.closed_at, \
         e.state, COALESCE(e.close_mode,''), e.void_state, e.erp_order, e.opened_submission_id, COALESCE(e.close_note,''), COALESCE(e.void_note,'') \
         FROM abnormal_events e JOIN devices d ON d.id=e.device_id WHERE e.state<>'retracted'{clause}"
    );
    if filter.only_open {
        sql.push_str(" AND e.state='open'");
    }
    if filter.only_closed {
        sql.push_str(" AND e.state='closed'");
    }
    if !filter.include_voided {
        sql.push_str(" AND e.void_state<>'voided'");
    }
    if let Some(device_id) = filter.device_id {
        let mark = args.push(device_id);
        sql.push_str(&format!(" AND e.device_id={mark}"));
    }
    if let Some((first, last)) = filter.period {
        // 有交集：开始日 ≤ 期末，且（未关闭或关闭日 ≥ 期初）。时刻文本前 10 位就是厂区日期
        let last = args.push(last.to_string());
        let first = args.push(first.to_string());
        sql.push_str(&format!(" AND substr(e.opened_at,1,10) COLLATE \"C\" <= {last} AND (e.closed_at IS NULL OR substr(e.closed_at,1,10) COLLATE \"C\" >= {first})"));
    }
    sql.push_str(" ORDER BY (e.state='open') DESC, e.opened_at COLLATE \"C\" DESC, e.id DESC");
    db.query(&sql, &args.as_params())?
        .iter()
        .map(|row| {
            Ok(EventRaw {
                id: row.try_get(0)?,
                device_id: row.try_get(1)?,
                code: row.try_get(2)?,
                name: row.try_get(3)?,
                division: row.try_get(4)?,
                team: row.try_get(5)?,
                item_name: row.try_get(6)?,
                opened_at: row.try_get(7)?,
                last_seen_at: row.try_get(8)?,
                closed_at: row.try_get(9)?,
                state: row.try_get(10)?,
                close_mode: row.try_get(11)?,
                void_state: row.try_get(12)?,
                erp_order: row.try_get(13)?,
                opened_submission_id: row.try_get(14)?,
                close_note: row.try_get(15)?,
                void_note: row.try_get(16)?,
            }
            .finish(now))
        })
        .collect()
}

/// 事件持续期间的免检班次数（口径同 SQLite 版 `event_exempt_shift_count`）。
/// ledger 须覆盖该设备从事件开始日到关闭日（进行中的到今天）。
pub fn event_exempt_shift_count_from_ledger(ledger: &ShiftLedger, device: &Device, event: &EventRow, now: &FactoryTime) -> i64 {
    let Some((first, last)) = event_span(event, now) else { return 0 };
    super::count_exempt_shifts(ledger, device, first, last, now)
}

/// 事件覆盖的厂区日期范围（开始日、关闭日或今天）；开始时刻解析不了返回 None。载入判定账时用同一范围。
pub fn event_span(event: &EventRow, now: &FactoryTime) -> Option<(NaiveDate, NaiveDate)> {
    let first = ei_core::calendar::parse_moment(&event.opened_at)?.date_naive();
    let last = event.closed_at.as_deref().and_then(ei_core::calendar::parse_moment).unwrap_or(*now).date_naive();
    Some((first, last))
}
