//! 报表取数的 PostgreSQL 版（工单 #43）。
//!
//! 只换取数：矩阵拼法、事件时长与状态说明、期间报表分组、免检班次计数都调上一级的同一份（`super::`），口径不分叉。
//! 全是只读查询，收 `&mut impl GenericClient`（网页池连接或只读事务都行）；不开写事务、不加锁。
//! 文本排序按字节序（库的排序规则见 pg::migrate）。

use super::{EventFilter, EventRaw, EventRow, Matrix, MatrixInputs, MatrixItemRow, Timeline};
use crate::devices::Device;
use crate::ledger::ShiftLedger;
use crate::pilot::ShiftView;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::web::{FilterColumns, ListFilter};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, InspectionMonth, SHIFTS_IN_ORDER, days_between, moment_text, parse_moment};
use postgres::GenericClient;
use std::collections::HashMap;

impl Timeline {
    /// 取设备的「模板 × 版本」时间线。
    fn load_pg(db: &mut impl GenericClient, device: &Device) -> anyhow::Result<Timeline> {
        let bindings: Vec<(String, Option<i64>)> = db
            .query("SELECT changed_at, template_id FROM device_template_bindings WHERE device_id=$1 ORDER BY changed_at, id", &[&device.id])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<anyhow::Result<_>>()?;
        let ids: Vec<i64> = Timeline::template_ids(&bindings, device).into_iter().collect();
        let mut versions: HashMap<i64, Vec<(String, i64)>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        // 多个模板一条语句取齐
        for row in db.query("SELECT template_id, published_at, version FROM template_versions WHERE template_id = ANY($1) ORDER BY template_id, version", &[&ids])? {
            versions.entry(row.try_get(0)?).or_default().push((row.try_get(1)?, row.try_get(2)?));
        }
        Ok(Timeline::from_parts(bindings, versions, device))
    }
}

/// 由已载入的判定账生成一台设备一个点检月的矩阵。
/// `view` 看不到的班次（设备那天不在本范围名下、又没授权查看，#4 第 8 条）显示「调」。
/// ledger 须覆盖该设备该点检月（#42 的 `ledger::pg` 载入）。
pub fn build_matrix_from_ledger(
    db: &mut impl GenericClient,
    ledger: &ShiftLedger,
    device: &Device,
    month: InspectionMonth,
    now: &FactoryTime,
    view: &ShiftView,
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
        MatrixInputs { device, month, now, view, ledger, timeline: &timeline, rows },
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

/// 范围内的在用设备（按编号字节序）。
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
///
/// 从本范围调走的（用户 2026-12-30 定：原事业部过去的报表照列）：`first` 当天或之后才调走的也取来，
/// 只数它在本范围名下那段日子的班次（[`ShiftView`]），一班都没有的由 `group_period` 去掉。
pub fn devices_in_period(db: &mut impl GenericClient, scope: &Scope, first: NaiveDate) -> anyhow::Result<Vec<Device>> {
    // 停用起始日取状态区间里那条没有止日的「报废」；万一没有（早期数据），退回档案上的停用时刻
    let retired_during: std::collections::HashSet<i64> = db
        .query(
            "SELECT d.id FROM devices d \
             LEFT JOIN device_status_periods p ON p.device_id=d.id AND p.status=$1 AND p.last_day IS NULL \
             WHERE d.retired_at IS NOT NULL GROUP BY d.id, d.retired_at \
             HAVING COALESCE(MAX(p.first_day), substr(d.retired_at,1,10)) > $2 \
                 OR EXISTS (SELECT 1 FROM submissions s WHERE s.device_id=d.id AND s.biz_date >= $2 AND s.record_state<>'supplement') \
                 OR EXISTS (SELECT 1 FROM missed_shift_verdicts v WHERE v.device_id=d.id AND v.biz_date >= $2 AND v.state<>'overturned')",
            &[&crate::devices::STATUS_RETIRED, &first.to_string()],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    let moved_out = crate::pilot::pg::moved_out(db, scope, first)?;
    Ok(crate::devices::pg::all_devices(db)?
        .into_iter()
        .filter(|d| (d.retired_at.is_none() || retired_during.contains(&d.id)) && (scope.can_see(&d.division) || moved_out.contains_key(&d.id)))
        .collect())
}

/// 范围内的事业部：限定范围 = 那几个事业部；全厂 = 在用设备里出现过的全部事业部（字节序）。
pub fn visible_divisions(db: &mut impl GenericClient, scope: &Scope) -> anyhow::Result<Vec<String>> {
    if let Some(list) = &scope.divisions {
        return Ok(list.clone());
    }
    db.query("SELECT DISTINCT division FROM devices WHERE retired_at IS NULL ORDER BY 1", &[])?
        .iter()
        .map(|row| Ok(row.try_get(0)?))
        .collect()
}

/// 由已算好的期间统计分组成报表（本函数只做范围内的分组与排序；tally 由 #42 的 `ledger::pg` 计算，
/// 须已只数 [`ShiftView`] 看得到的班次）。
pub fn period_report_from_tally(db: &mut impl GenericClient, view: &ShiftView, devices: Vec<Device>, tally: crate::ledger::PeriodTally) -> anyhow::Result<super::PeriodReport> {
    let mut divisions = visible_divisions(db, &view.scope)?;
    if view.scope.divisions.is_none() {
        // 期间里在用、现已全部停用的事业部也要列出来，否则各事业部相加对不上合计（#63②）
        divisions.extend(devices.iter().map(|d| d.division.clone()));
        divisions.sort();
        divisions.dedup();
    }
    Ok(super::group_period(view, devices, tally, divisions))
}

/// 期间报表（日报、周报、月报与完成统计共用；业务规格 第 7、10 条口径）。只读。
/// devices 是要统计的设备（[`devices_in_period`]；API 可再按参数筛）；每个班次记在它固化的归属名下（#4 第 8 条），
/// 只数 `view` 看得到的班次：调拨过的设备只数它在本范围名下那段日子的。
pub fn period_report(
    db: &mut impl GenericClient,
    view: &ShiftView,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
) -> anyhow::Result<super::PeriodReport> {
    let tally = crate::ledger::pg::tally_period_visible(db, devices.clone(), first, last, now, view)?;
    period_report_from_tally(db, view, devices, tally)
}

/// 数免检班次时一次读入几台设备的判定账：台数越多查库次数越少，但几年的格子都要占内存。
const EXEMPT_COUNT_DEVICES: usize = 25;

/// 一批事件各自持续期间的免检班次数（API 字段 exempt_shifts、异常清单的一列：只单列，不从时长里扣除，第 4 条按自然时间连续计算；
/// 顺序与 events 一致）。只读。
/// 一台设备名下的事件往往互相重叠、有的一开几年，所以每台只把日期判一遍、记下「到这天为止累计几个」，各事件拿两头相减。
pub fn event_exempt_shift_counts(db: &mut impl GenericClient, events: &[EventRow], now: &FactoryTime) -> anyhow::Result<Vec<i64>> {
    let spans: Vec<Option<(NaiveDate, NaiveDate)>> = events.iter().map(|event| event_span(event, now)).collect();
    // 每台设备要看的日期范围：名下事件的最早开始日到最晚结束日
    let mut wanted: HashMap<i64, (NaiveDate, NaiveDate)> = HashMap::new();
    for (event, (first, last)) in events.iter().zip(&spans).filter_map(|(event, span)| Some((event, span.as_ref()?))) {
        let range = wanted.entry(event.device_id).or_insert((*first, *last));
        *range = (range.0.min(*first), range.1.max(*last));
    }
    let mut devices: Vec<Device> = crate::devices::pg::all_devices(db)?.into_iter().filter(|device| wanted.contains_key(&device.id)).collect();
    devices.sort_by_key(|device| wanted[&device.id].0); // 起始日相近的放在一批，少读用不上的日期
    // 每台设备：（起始日，从起始日到第 n 天为止的免检班次数）
    let mut running: HashMap<i64, (NaiveDate, Vec<i64>)> = HashMap::new();
    for batch in devices.chunks(EXEMPT_COUNT_DEVICES) {
        let first = batch.iter().map(|device| wanted[&device.id].0).min().expect("每批至少一台");
        let last = batch.iter().map(|device| wanted[&device.id].1).max().expect("每批至少一台");
        let ledger = crate::ledger::pg::load_for_exemptions(db, batch.to_vec(), first, last)?;
        for device in &ledger.devices {
            let mut total = 0;
            let (first, last) = wanted[&device.id];
            let counts = days_between(first, last).into_iter().map(|day| {
                total += SHIFTS_IN_ORDER.iter().filter(|shift| ledger.state(device, day, **shift, now).is_exempt()).count() as i64;
                total
            });
            running.insert(device.id, (first, counts.collect()));
        }
    }
    let through = |device_id: i64, day: NaiveDate| -> i64 {
        running.get(&device_id).and_then(|(first, counts)| counts.get(usize::try_from((day - *first).num_days()).ok()?)).copied().unwrap_or(0)
    };
    Ok(events
        .iter()
        .zip(&spans)
        .map(|(event, span)| span.map_or(0, |(first, last)| through(event.device_id, last) - through(event.device_id, first - Duration::days(1))))
        .collect())
}

/// 事件覆盖的厂区日期范围（开始日、关闭日或今天）；开始时刻解析不了返回 None。
fn event_span(event: &EventRow, now: &FactoryTime) -> Option<(NaiveDate, NaiveDate)> {
    let first = parse_moment(&event.opened_at)?.date_naive();
    let last = event.closed_at.as_deref().and_then(parse_moment).unwrap_or(*now).date_naive();
    Some((first, last))
}

/// 异常事件清单的取数范围与筛选（「FROM … WHERE …」；取行与数总数用同一份）。重算撤销的留档不列。
fn events_from(scope: &Scope, filter: &EventFilter, now: &FactoryTime, args: &mut SqlArgs) -> String {
    let mut sql = format!(
        "FROM abnormal_events e JOIN devices d ON d.id=e.device_id WHERE e.state<>'retracted'{}",
        scope.pg_filter("e.division", args)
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
        sql.push_str(&format!(" AND e.device_id={}", args.push(device_id)));
    }
    if let Some((first, last)) = filter.period {
        // 有交集：期末当天结束前开始，且（未关闭或期初零点后才关闭）。时刻文本以厂区日期开头，按字节序比较：
        // 「日期T24」排在当天所有时刻之后。不用「次日」：没选截止日期时期末是 9999-12-31，加一天成了五位年份，反而排到最前，清单会全空
        let day_end = args.push(format!("{last}T24"));
        let first = args.push(first.to_string());
        sql.push_str(&format!(" AND e.opened_at<{day_end} AND (e.closed_at IS NULL OR e.closed_at>={first})"));
    }
    if let Some(filled) = filter.erp_filled {
        // 去掉首尾空白（含中文输入法的全角空格）还有字才算填了
        sql.push_str(&format!(" AND btrim(e.erp_order, E' \\t\\r\\n\\u3000') {} ''", if filled { "<>" } else { "=" }));
    }
    if filter.min_days > 0 {
        // 持续时长 = 关闭时刻（没关闭的算到此刻）− 开始时刻，与清单上显示的时长同一算法（EventRaw::finish）；时刻认不出来的按 0 算
        let (now, days) = (args.push(moment_text(now)), args.push(filter.min_days));
        sql.push_str(&format!(
            " AND CASE WHEN pg_input_is_valid(e.opened_at,'timestamptz') AND pg_input_is_valid(COALESCE(e.closed_at,{now}),'timestamptz') \
             THEN COALESCE(e.closed_at,{now})::timestamptz - e.opened_at::timestamptz >= {days}::bigint * interval '1 day' ELSE FALSE END"
        ));
    }
    // 归属按事件开出时固化的事业部、班组；日期已经由 period 管了，这里不再按日期筛
    let columns = FilterColumns { division: "e.division", team: "e.team", date: "", keyword: &["d.code", "d.name"] };
    sql.push_str(&ListFilter { first: None, last: None, ..filter.unit.clone() }.sql(&columns, args));
    sql
}

/// 符合筛选的异常事件条数。
pub fn event_count(db: &mut impl GenericClient, scope: &Scope, filter: &EventFilter, now: &FactoryTime) -> anyhow::Result<i64> {
    let mut args = SqlArgs::new();
    let sql = format!("SELECT COUNT(*) {}", events_from(scope, filter, now, &mut args));
    Ok(db.query_one(&sql, &args.as_params())?.try_get(0)?)
}

/// 异常事件清单：进行中的排前面，再按开始时刻倒序（顺序由索引 idx_events_list 直接给出）。`page` 为（条数, 跳过几条），None = 全部。
pub fn event_rows(
    db: &mut impl GenericClient,
    scope: &Scope,
    filter: &EventFilter,
    now: &FactoryTime,
    page: Option<(i64, i64)>,
) -> anyhow::Result<Vec<EventRow>> {
    let mut args = SqlArgs::new();
    let from = events_from(scope, filter, now, &mut args);
    let limit = page.map(|(size, offset)| format!(" LIMIT {} OFFSET {}", args.push(size), args.push(offset))).unwrap_or_default();
    let sql = format!(
        "SELECT e.id, e.device_id, d.code, d.name, e.division, e.team, e.item_name, e.opened_at, e.last_seen_at, e.closed_at, \
         e.state, COALESCE(e.close_mode,''), e.void_state, e.erp_order, e.opened_submission_id, COALESCE(e.close_note,''), COALESCE(e.void_note,'') \
         {from} ORDER BY (e.state='open') DESC, e.opened_at DESC, e.id DESC{limit}"
    );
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
