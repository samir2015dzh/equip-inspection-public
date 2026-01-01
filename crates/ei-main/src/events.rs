//! 异常事件生命周期：按业务时间重算事件链、人工关闭、误报作废（主系统，内网）。
//!
//! 在双端架构里的位置：摆渡包导入（ferry_import）改变某台设备某个点检项的「观察序列」后，统一调用
//! `rebuild_item_events` 重算该点检项的事件链；页面上的确认恢复、误报作废在这里落库。行为以 Python 版
//! main/abnormal_events.py 为标尺逐条移植。
//!
//! 异常事件口径（业务规格 已定口径第 4 条，#4 第 6 条补强）：
//!   - 事件按「设备 × 点检项」计，与哪个班次、谁填的无关；
//!   - 某项出现异常且没有进行中的事件 → 开事件，开始时刻 = 观察时刻（填了实际发现时间则用它，第 5 条）；
//!     后续点检该项仍异常 → 保持打开；恢复正常或人工关闭 → 关闭；
//!   - 持续时长按自然时间连续计算：首次异常 → 恢复正常/人工关闭；
//!   - 事件关闭后再报异常 → 开新事件，复发独立计数；
//!   - 同班修改把异常改回正常：事件照样关闭并计时长，不消失；操作者注明「误填」的，事件进设备员待确认作废列表。
//!
//! 为什么「重算」而不是逐条增量开关：导入顺序可能乱（旧班次晚到，#8 第 3 条）、同班可能改单。这里每次都把该点检项的
//! 全部观察按业务时间（所属班次的时刻，不是导入时刻）排好重放一遍，得出应有的事件链，再与库里已有事件对位：
//! 对得上的原地更新（保留 ERP 单号、作废等人工信息）；重算后不再成立的旧事件不删除，标 retracted（重算撤销）留档不计。
//!
//! 写锁口径（#23）：导入时的重算跑在导入写事务里，所以要短。取观察从设备出发（不按 item_id 扫全厂），
//! 并按重放窗口（ReplayWindow）只读窗口里的班次：窗口起点之前已经关闭的事件原样保留，起点之后的部分重放；
//! 判断不了的情形（有迁入事件、锚点时刻恰有异常、窗口起点前有跨过它还没关的事件）退回整链重算。
//! 增量重算与整链重算结果一致由 tests_scale 里的随机场景对拍守着。
//!
//! 观察序列：
//!   - 每个班次取它的全部版本（同班多次修改都是当时的真实观察）；
//!   - 该班做过后台更正 / 期后修订单的（第 5 条、#27③、工单 #76②）：「更正版取代采集端各版」细到点检项——
//!     这一项被更正过（本班任一次更正相对它当时的底版改了这一项的结论或实测值；只补说明不算）→ 只采最后一次更正版，
//!     采集端各版（含之后才晚到的高版本）都不再算数；这一项没被更正过 → 更正版里只是照抄底版，不算观察，
//!     仍按采集端各版的真实先后来算（否则只给别的项补一句说明，就会把同班「异常 → 当班修好」的事件撤销，违反第 4 条）；
//!   - 观察时刻 = 收到时刻夹到本班上下班之间；异常且填了实际发现时间的用发现时间；
//!   - 人工关闭（设备员确认恢复、误报作废）作为一次「正常」观察插进序列，重算后仍然有效；
//!   - 追加异常补充上报（#9 第 2 条）是独立的「异常」观察：它报的异常不会被同一班次原记录的「正常」关掉
//!     （原记录是另一部手机填的，不能抹掉别人现场发现的异常），要等之后班次点检恢复正常或设备员人工关闭。
//!   - 删项前迁移（#10 第 4 条，#20 三期落地，迁移动作见 template_drafts::migrate_event）：迁入本项的事件作为一次
//!     「异常」观察插回序列（时刻 = 原事件开始时刻），并钉住到迁移时刻——迁移之前本项自己的「正常」观察不关它；
//!     迁走的原项（这台设备）不再单独重算事件链；
//!   - 删项核对页上管理员「因删项行政关闭」（#10 裁定第 3 条）与设备员确认恢复一样，作为人工关闭保留；
//!   - 设备停用时选「随停用关闭」（#4 第 6 条③）同样作为人工关闭保留：停用后才摆渡到的停用前记录、后台更正、
//!     停用恢复后再点检触发的重算都不会把它重开（#22）。

use crate::ledger::SOURCE_COLLECTOR;
use crate::store::{audit, now_text};
use ei_core::calendar::{FactoryTime, Shift, moment_text, parse_date, parse_moment, shift_times};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;

/// 关闭方式：点检恢复正常。
pub const CLOSED_BY_INSPECTION: &str = "点检恢复正常";
/// 关闭方式：设备员确认恢复。
pub const CLOSED_BY_STAFF: &str = "设备员确认恢复";
/// 关闭方式：误报作废。
pub const CLOSED_AS_FALSE_ALARM: &str = "误报作废";
/// 关闭方式：管理员在删项核对页行政关闭（#10 裁定第 3 条；不是现场恢复确认）。
pub const CLOSED_ON_ITEM_REMOVAL: &str = "因删项行政关闭";
/// 关闭方式：设备停用（报废）时设备员选择随停用关闭（#4 第 6 条③，动作见 devices::retire_device）。
/// 库里已有数据就是这个写法，不要改字面（Python 参照写「随停用人工关闭」，Rust 版自 #18 起一直用本写法）。
pub const CLOSED_ON_RETIRE: &str = "设备停用关闭";
/// 人工关闭方式：重算时当作一次「正常」观察保留（业务规格 第 4 条：恢复正常或人工关闭 → 关闭）。
/// 凡是人在页面上把事件关掉的方式都必须列在这里，漏了的方式会在下一次整链重算时被改回「进行中」且不留痕（#22）。
/// 对照 Python main/abnormal_events.py 的 MANUAL_CLOSE_MODES（同样四种）。
const MANUAL_CLOSE_MODES: [&str; 4] = [CLOSED_BY_STAFF, CLOSED_ON_RETIRE, CLOSED_AS_FALSE_ALARM, CLOSED_ON_ITEM_REMOVAL];

#[derive(Debug, Clone)]
struct Observation {
    moment: FactoryTime,
    abnormal: bool,
    submission_id: Option<i64>,
    division: String,
    team: String,
    misfiled: bool,
    /// 人工关闭来源：（事件编号, 关闭方式, 关闭人）
    manual: Option<(i64, String, String)>,
    /// 排序次序：同一时刻点检观察（0）先于人工关闭（1）
    order: u8,
    shift: Option<(String, String)>,
    supplement: bool,
    /// 删项迁移迁入的异常（#10 第 4 条）：钉住到迁移时刻，此前的点检「正常」不关它
    hold_until: Option<FactoryTime>,
}

#[derive(Debug, Clone)]
struct Episode {
    opened_at: FactoryTime,
    opened_submission_id: Option<i64>,
    /// 本段异常包含的全部异常提交编号（#27②：乱序晚到把起点前移时，据此识别并原地承接原事件，保留人工字段）
    member_submission_ids: Vec<i64>,
    last_seen_at: FactoryTime,
    division: String,
    team: String,
    closed_at: Option<FactoryTime>,
    closed_submission_id: Option<i64>,
    close_mode: Option<String>,
    closed_by: Option<String>,
    closing_event_id: Option<i64>,
    void_request: Option<(FactoryTime, String)>,
    /// 补充上报报过异常的班次：同一班次原记录的「正常」观察不关闭这段异常
    pinned_shift: Option<(String, String)>,
    /// 迁入事件钉住到的时刻：此前的点检「正常」不关闭这段异常
    hold_until: Option<FactoryTime>,
}

impl Episode {
    fn open(observation: &Observation) -> Episode {
        Episode {
            opened_at: observation.moment,
            opened_submission_id: observation.submission_id,
            member_submission_ids: observation.submission_id.into_iter().collect(),
            last_seen_at: observation.moment,
            division: observation.division.clone(),
            team: observation.team.clone(),
            closed_at: None,
            closed_submission_id: None,
            close_mode: None,
            closed_by: None,
            closing_event_id: None,
            void_request: None,
            pinned_shift: if observation.supplement { observation.shift.clone() } else { None },
            hold_until: observation.hold_until,
        }
    }

    /// 判断一条旧事件是否落在本段异常覆盖的范围内（#27②）：开启记录在本段内，或开始时刻落在本段起止之间。
    fn covers(&self, event: &ExistingEvent) -> bool {
        if let Some(sub_id) = event.opened_submission_id {
            if self.member_submission_ids.contains(&sub_id) {
                return true;
            }
        }
        let end = self.closed_at.unwrap_or(self.last_seen_at);
        parse_moment(&event.opened_at).is_some_and(|opened| opened >= self.opened_at && opened <= end)
    }
}

#[derive(Debug, Clone)]
struct ExistingEvent {
    id: i64,
    opened_at: String,
    opened_submission_id: Option<i64>,
    closed_at: Option<String>,
    close_mode: Option<String>,
    closed_by: Option<String>,
    void_state: String,
    erp_order: String,
    dispute_hold: i64,
    dispute_note: Option<String>,
    dispute_set_by: Option<String>,
    dispute_set_at: Option<String>,
    dispute_released_at: Option<String>,
}

impl ExistingEvent {
    /// 是否带有人工维护字段（ERP 维修单号、争议保留、作废状态；#27② 对位与合并时优先保留）。
    fn has_manual_fields(&self) -> bool {
        !self.erp_order.trim().is_empty() || self.dispute_hold != 0 || !self.void_state.is_empty()
    }
}

fn clamp(moment: FactoryTime, low: FactoryTime, high: FactoryTime) -> FactoryTime {
    moment.max(low).min(high)
}

/// 读观察的窗口（#23）：只读「可能产生 ≥ 门槛时刻观察」的班次，不再读这台设备这一项的全部历史。
/// 门槛之前的观察在重放前本来就会被丢掉（见 `ReplayWindow`），这里只是不把它们读出来。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadWindow {
    /// 整链：读全部历史
    All,
    /// 只读可能有 ≥ 该时刻观察的班次
    From(FactoryTime),
}

/// 业务日期下限的余量：一个班次的观察时刻不晚于「下班时刻」与「各版收到时刻」中较晚者，下班时刻最晚是业务日的次日 00:00
/// （晚班 00:00–08:30、早班 08:30–16:30、中班 16:30–24:00），留 2 天余量足够；收到时刻晚的（迟交、补填）另按收到时刻取。
const WINDOW_DATE_MARGIN_DAYS: i64 = 2;
/// 收到时刻文本比较的余量：存库文本精度不一（有无微秒）时按字典序比较可能差在同一秒内，放宽 1 分钟，多读的在内存里照样被门槛滤掉。
const WINDOW_MOMENT_MARGIN_MINUTES: i64 = 1;

/// 观察查询的最后一列「这一版是否更正了这一项」（工单 #76②，SQLite 版与 PostgreSQL 版共用这一段，只有占位符写法不同）。
///
/// 「更正了这一项」的定义（项目方 2026-12-23 定）：这一版是后台更正 / 期后修订版，并且它这一项的结论或实测值与被更正版
/// （更正留痕 record_corrections.previous_submission_id，即更正时的当前版）不同。只补、只改说明不算——说明不是一次观察，
/// 不该让同班「异常 → 当班修好」的事件消失（业务规格 第 4 条）；首版确属误填要撤事件的，走误报作废（#4 第 6 条①）。
/// 更正留痕里「原值 → 新值」照旧三样都记（`corrections::plan_correction`），那是留痕范围，与这里不是一回事。
/// 找不到更正留痕或被更正版里没有这一项时按「更正了」算
/// （保守：退回 #27③ 整版以更正版为准的老口径）。采集端来源的版本一律为否，不去查留痕表（占位符传采集端来源名）。
/// 更正留痕按 idx_record_corrections_shift（设备、业务日、班次）定位，一班的更正屈指可数。
/// 宏而不是常量：要用 `concat!` 拼进两版各自的查询文本；定义在 `pub mod pg;` 之前，子模块 events::pg 直接可用。
macro_rules! item_corrected_column {
    ($collector_source:literal) => {
        concat!(
            "CASE WHEN s.source=",
            $collector_source,
            " THEN FALSE ELSE NOT EXISTS(SELECT 1 FROM record_corrections rc \
             JOIN submission_items b ON b.submission_id=rc.previous_submission_id AND b.item_id=i.item_id \
             WHERE rc.device_id=s.device_id AND rc.biz_date=s.biz_date AND rc.shift_key=s.shift_key AND rc.submission_id=s.id \
             AND b.status=i.status AND b.value=i.value) END"
        )
    };
}

/// 取某台设备某一项的观察（#23）：从设备出发（idx_submissions_shift → idx_items_submission_item），
/// 不再按 item_id 扫全厂。?1 设备、?2 项、?3 业务日下限、?4 迟到下限（接收时刻）；下限空串 = 不限；?5 采集端来源名。
/// 第一段取下限之后的班次；第二段把「业务日更早、但接收时刻在窗口内」的迟到班次整班带上（整班所有版本都要，
/// 版本链才完整）；这一段指定走 idx_submissions_device_received（主系统不跑 ANALYZE，没有统计时 SQLite 会挑
/// idx_submissions_shift 把这台设备全部历史逐行回表比接收时刻）。规模测量里贴的查询计划就是这条语句的。
pub(crate) const OBSERVATIONS_SQL: &str = concat!(
    "SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version, ",
    item_corrected_column!("?5"),
    " FROM submissions s CROSS JOIN submission_items i ON i.submission_id=s.id \
     WHERE s.device_id=?1 AND s.biz_date>=?3 AND i.item_id=?2 \
     UNION ALL \
     SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version, ",
    item_corrected_column!("?5"),
    " FROM (SELECT DISTINCT biz_date, shift_key FROM submissions INDEXED BY idx_submissions_device_received WHERE device_id=?1 AND received_at>=?4 AND biz_date<?3) late \
     CROSS JOIN submissions s ON s.device_id=?1 AND s.biz_date=late.biz_date AND s.shift_key=late.shift_key \
     CROSS JOIN submission_items i ON i.submission_id=s.id WHERE i.item_id=?2 \
     ORDER BY 2, 3, 11, 1"
);

/// 取该设备该点检项的点检观察（窗口见 ReadWindow）。
///
/// 查询按设备驱动（#23）：外层走 submissions(device_id, biz_date, …) 索引只取这台设备的记录，内层按
/// submission_items(submission_id, item_id) 点查——同模板全厂设备共用 item_id，不能让查询从 item_id 出发扫全厂这一项的历史。
/// CROSS JOIN 固定连接顺序（SQLite 不会重排 CROSS JOIN 的左右表）。迟交补填的班次（业务日期早、收到时刻晚）
/// 由 submissions(device_id, received_at) 索引单独补进来，同一班次的全部版本一并读出（版本链取舍要看整班）。
fn inspection_observations(connection: &Connection, device_id: i64, item_id: i64, window: ReadWindow) -> rusqlite::Result<Vec<Observation>> {
    let (date_floor, late_floor) = read_floors(window);
    let mut statement = connection.prepare_cached(OBSERVATIONS_SQL)?;
    let rows: Vec<ObservationRow> = statement
        .query_map(params![device_id, item_id, date_floor, late_floor, SOURCE_COLLECTOR], |row| {
            // 第 10 列是版本号，只用于排序，不取
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(11)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(observations_from_rows(rows))
}

/// 观察查询的一行：提交编号、业务日、班次、收到时刻、实际发现时刻、来源、事业部、班组、该项状态、误填标记、
/// 这一版是否更正了这一项（定义见 [`item_corrected_column`]；采集端来源的版本恒为否）。
/// SQLite 版与 PostgreSQL 版（events::pg）取出同样的行，交给 [`observations_from_rows`] 排成观察。
type ObservationRow = (i64, String, String, String, Option<String>, String, String, String, String, i64, bool);

/// 读窗口的两个下限（业务日下限、迟到下限）；空串 = 不限。
fn read_floors(window: ReadWindow) -> (String, String) {
    match window {
        ReadWindow::All => (String::new(), String::new()),
        ReadWindow::From(moment) => (
            (moment.date_naive() - chrono::Duration::days(WINDOW_DATE_MARGIN_DAYS)).to_string(),
            moment_text(&(moment - chrono::Duration::minutes(WINDOW_MOMENT_MARGIN_MINUTES))),
        ),
    }
}

/// 把观察查询的行按班次归拢、取版本链，排成观察（口径见模块说明「观察序列」）。
fn observations_from_rows(rows: Vec<ObservationRow>) -> Vec<Observation> {
    let mut by_shift: BTreeMap<(String, String), Vec<_>> = BTreeMap::new();
    for row in rows {
        by_shift.entry((row.1.clone(), row.2.clone())).or_default().push(row);
    }
    let mut observations = Vec::new();
    for ((biz_date, shift_key), versions) in by_shift {
        let (Some(day), Some(shift)) = (parse_date(&biz_date), Shift::from_key(&shift_key)) else { continue };
        let times = shift_times(day, shift);
        let shift_tag = Some((biz_date.clone(), shift_key.clone()));
        // 补充上报：独立的异常观察，不进本班版本链
        for row in versions.iter().filter(|v| v.5 == crate::ledger::SOURCE_SUPPLEMENT) {
            let Some(received) = parse_moment(&row.3) else { continue };
            let mut moment = clamp(received, times.starts_at, times.ends_at);
            if let Some(discovered) = row.4.as_deref().and_then(parse_moment) {
                moment = discovered;
            }
            observations.push(Observation {
                moment,
                abnormal: row.8 == "abnormal",
                submission_id: Some(row.0),
                division: row.6.clone(),
                team: row.7.clone(),
                misfiled: false,
                manual: None,
                order: 0,
                shift: shift_tag.clone(),
                supplement: true,
                hold_until: None,
            });
        }
        let mut versions: Vec<_> = versions.into_iter().filter(|v| v.5 != crate::ledger::SOURCE_SUPPLEMENT).collect();
        if versions.is_empty() {
            continue;
        }
        let first_collector = versions.iter().find(|v| v.5 == SOURCE_COLLECTOR).unwrap_or(&versions[0]);
        let first_moment = parse_moment(&first_collector.3).unwrap_or(times.starts_at);
        // 本班做过后台更正 / 期后修订单时，「更正版取代采集端各版」细到点检项（业务规格 第 4、5 条，#27③，工单 #76②）：
        //   - 这一项被更正过——本班任一次更正改了它（相对那次更正的底版，结论或实测值不同；只补说明不算）。多次更正累计：
        //     先更正甲项、后又只更正乙项，甲项仍算被更正过（后一版照抄的是前一次更正的结论）。此时以最后一次更正版
        //     （记录 id 最大）为准，采集端各版都不再算数；断流恢复后晚到的采集端版本即使版本号更大，也不得覆盖更正结论。
        //   - 这一项没被更正过——更正版里这一项只是照抄底版，不是一次观察；仍按采集端各版的真实先后来算
        //     （含更正之后才晚到的版本）。否则只给无关项补一句说明，同班「异常 → 当班修好」的事件就会被撤销或关闭时刻提前。
        let corrections: Vec<&ObservationRow> = versions.iter().filter(|v| v.5 != SOURCE_COLLECTOR).collect();
        let item_corrected = corrections.iter().any(|v| v.10);
        let last_correction = corrections.iter().max_by_key(|v| v.0).map(|v| (*v).clone());
        let has_collector_version = versions.iter().any(|v| v.5 == SOURCE_COLLECTOR);
        match last_correction {
            // 没被更正过但采集端各版都不在了（数据残缺，正常不会出现）：退回只采更正版，不能让这一班凭空没有观察
            Some(last_correction) if item_corrected || !has_collector_version => versions = vec![last_correction],
            Some(_) => versions.retain(|v| v.5 == SOURCE_COLLECTOR),
            None => {}
        }
        for version in versions {
            let is_correction = version.5 != SOURCE_COLLECTOR;
            let received = if is_correction { first_moment } else { parse_moment(&version.3).unwrap_or(first_moment) };
            let mut moment = clamp(received, times.starts_at, times.ends_at);
            let abnormal = version.8 == "abnormal";
            if abnormal {
                if let Some(discovered) = version.4.as_deref().and_then(parse_moment) {
                    moment = discovered;
                }
            }
            observations.push(Observation {
                moment,
                abnormal,
                submission_id: Some(version.0),
                division: version.6.clone(),
                team: version.7.clone(),
                misfiled: version.9 != 0,
                manual: None,
                order: 0,
                shift: shift_tag.clone(),
                supplement: false,
                hold_until: None,
            });
        }
    }
    observations
}

/// 库里已有的人工关闭，当作「正常」观察插回序列。
fn manual_observations(events: &[ExistingEvent]) -> Vec<Observation> {
    events
        .iter()
        .filter(|e| e.close_mode.as_deref().is_some_and(|m| MANUAL_CLOSE_MODES.contains(&m)))
        .filter_map(|e| {
            Some(Observation {
                moment: parse_moment(e.closed_at.as_deref()?)?,
                abnormal: false,
                submission_id: None,
                division: String::new(),
                team: String::new(),
                misfiled: false,
                manual: Some((e.id, e.close_mode.clone().unwrap_or_default(), e.closed_by.clone().unwrap_or_default())),
                order: 1,
                shift: None,
                supplement: false,
                hold_until: None,
            })
        })
        .collect()
}

/// 迁入本项的异常事件（删项迁移，#10 第 4 条，表在 template_drafts::SCHEMA）：各作为一次「异常」观察，
/// 时刻 = 原事件开始时刻，钉住到迁移时刻。
fn migrated_observations(connection: &Connection, device_id: i64, item_id: i64) -> rusqlite::Result<Vec<Observation>> {
    let mut statement = connection.prepare_cached(
        "SELECT opened_at, opened_submission_id, division, team, migrated_at FROM item_event_migrations WHERE device_id=? AND to_item_id=? ORDER BY id",
    )?;
    let rows: Vec<MigratedRow> = statement
        .query_map(params![device_id, item_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
        .collect::<Result<_, _>>()?;
    Ok(migrated_from_rows(rows))
}

/// 迁入事件查询的一行：原事件开始时刻、开事件的提交、事业部、班组、迁移时刻。
type MigratedRow = (String, Option<i64>, String, String, String);

fn migrated_from_rows(rows: Vec<MigratedRow>) -> Vec<Observation> {
    rows
        .into_iter()
        .filter_map(|(opened_at, submission_id, division, team, migrated_at)| {
            Some(Observation {
                moment: parse_moment(&opened_at)?,
                abnormal: true,
                submission_id,
                division,
                team,
                misfiled: false,
                manual: None,
                order: 0,
                shift: None,
                supplement: false,
                hold_until: parse_moment(&migrated_at),
            })
        })
        .collect()
}

/// 这台设备的这一项是否已把异常事件迁走（删项迁移的原项）。
fn migrated_away(connection: &Connection, device_id: i64, item_id: i64) -> rusqlite::Result<bool> {
    let mut statement = connection.prepare_cached("SELECT COUNT(*) FROM item_event_migrations WHERE device_id=? AND from_item_id=?")?;
    Ok(statement.query_row(params![device_id, item_id], |row| row.get::<_, i64>(0))? > 0)
}

/// 按观察时刻重放，得出应有的异常段列表。
fn replay(mut observations: Vec<Observation>) -> Vec<Episode> {
    observations.sort_by(|a, b| (a.moment, a.order).cmp(&(b.moment, b.order)));
    let mut episodes = Vec::new();
    let mut current: Option<Episode> = None;
    for observation in observations {
        if observation.abnormal {
            match current.as_mut() {
                None => current = Some(Episode::open(&observation)),
                Some(episode) => {
                    episode.last_seen_at = episode.last_seen_at.max(observation.moment);
                    if let Some(sub_id) = observation.submission_id {
                        episode.member_submission_ids.push(sub_id);
                    }
                    if observation.supplement {
                        episode.pinned_shift = observation.shift.clone();
                    }
                    if observation.hold_until.is_some() {
                        episode.hold_until = episode.hold_until.max(observation.hold_until);
                    }
                }
            }
            continue;
        }
        let Some(episode) = current.as_mut() else { continue };
        if observation.moment < episode.opened_at {
            continue;
        }
        if observation.manual.is_none() && episode.hold_until.is_some_and(|until| observation.moment < until) {
            continue; // #10 第 4 条：迁入的异常钉住到迁移时刻，此前本项自己的「正常」不关它（人工关闭不受此限）
        }
        if episode.pinned_shift.is_some() && observation.manual.is_none() && observation.shift == episode.pinned_shift {
            continue; // #9：补充上报报过异常的班次里，原记录的「正常」不关闭这段异常（人工关闭不受此限）
        }
        episode.closed_at = Some(observation.moment);
        match &observation.manual {
            Some((event_id, mode, by)) => {
                episode.closing_event_id = Some(*event_id);
                episode.close_mode = Some(mode.clone());
                episode.closed_by = Some(by.clone());
            }
            None => {
                episode.closed_submission_id = observation.submission_id;
                episode.close_mode = Some(CLOSED_BY_INSPECTION.into());
                if observation.misfiled {
                    episode.void_request = Some((observation.moment, "操作者本班内把异常改回正常并注明「误填」".into()));
                }
            }
        }
        episodes.push(current.take().expect("刚取过"));
    }
    if let Some(episode) = current {
        episodes.push(episode);
    }
    episodes
}

fn closed_by(event: &ExistingEvent, moment: FactoryTime) -> bool {
    event.closed_at.as_deref().and_then(parse_moment).is_some_and(|closed| closed <= moment)
}

/// 重放窗口（#8 第 3 条「自晚到时间点起重算」；#23 扩到常见情形，配合 ReadWindow 不再每次读全部历史）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayWindow {
    /// 整链重算
    Full,
    /// 丢掉不晚于该时刻的观察与此前已关闭的事件：该时刻是一条已关闭事件的关闭时刻，重放到这里时没有进行中的异常段，
    /// 之前的观察只决定了那些已关闭的事件，与新到的观察无关
    AfterClose(FactoryTime),
    /// 丢掉早于该时刻的观察：此前没有任何（未撤销的）事件，说明此前的观察全是「正常」，重放时本来就不起作用
    From(FactoryTime),
}

impl ReplayWindow {
    /// 读库的窗口：观察时刻够不着门槛的班次不必读出来。
    fn read_window(self) -> ReadWindow {
        match self {
            ReplayWindow::Full => ReadWindow::All,
            ReplayWindow::AfterClose(moment) | ReplayWindow::From(moment) => ReadWindow::From(moment),
        }
    }
}

/// 算重放窗口。since = 新到的观察最早可能落在的时刻（摆渡导入传本班上班时刻）。
///
/// 1. 切点 cut：since 时刻若有进行中的事件（开在 since 之前或当时、没在 since 之前关闭），退到该事件的开始时刻，
///    否则就是 since——新观察只可能改变 cut 之后的事件链；
/// 2. cut 之前开的事件都已在 cut 之前关闭时：取其中最晚的关闭时刻做锚点（AfterClose）；cut 之前一条事件都没有：From(cut)；
/// 3. 同一设备同一项的事件按时间先后不重叠；对不上（cut 之前开的事件没在 cut 之前关闭、时刻解析不了）时保守整链重算。
///
/// 前提：库里事件链与观察一致（每次改动观察都经本函数重算，删项迁移另有整链处理）。由测试「增量重算与整链重算结果一致」守住。
fn replay_window(existing: &[ExistingEvent], since: FactoryTime) -> ReplayWindow {
    let mut spans: Vec<(FactoryTime, Option<FactoryTime>)> = Vec::with_capacity(existing.len());
    for event in existing {
        let Some(opened) = parse_moment(&event.opened_at) else { return ReplayWindow::Full };
        let closed = match event.closed_at.as_deref() {
            None => None,
            Some(text) => match parse_moment(text) {
                Some(closed) => Some(closed),
                None => return ReplayWindow::Full,
            },
        };
        spans.push((opened, closed));
    }
    let cut = spans
        .iter()
        .filter(|(opened, closed)| *opened <= since && !closed.is_some_and(|closed| closed < since))
        .map(|(opened, _)| *opened)
        .min()
        .unwrap_or(since);
    let mut anchor: Option<FactoryTime> = None;
    for (opened, closed) in &spans {
        if *opened < cut {
            match closed {
                Some(closed) if *closed < cut => anchor = Some(anchor.map_or(*closed, |a| a.max(*closed))),
                _ => return ReplayWindow::Full,
            }
        }
    }
    match anchor {
        Some(anchor) => ReplayWindow::AfterClose(anchor),
        None => ReplayWindow::From(cut),
    }
}

/// 重算后的异常段与库里已有事件对位（业务规格 第 4 条、#8 第 3 条、#27②）：
/// 依次按①人工关闭来源、②开启记录编号、③开始时刻、④开启记录落在本段异常内（乱序晚到把起点前移时原地承接，
/// 保留 ERP 单号与争议保留等人工字段）、⑤开始时刻落在本段覆盖时段内对位；多项命中时优先承接带人工字段的旧事件。
fn match_event<'a>(episode: &Episode, unmatched: &'a BTreeMap<i64, ExistingEvent>) -> Option<&'a ExistingEvent> {
    if let Some(id) = episode.closing_event_id {
        if let Some(event) = unmatched.get(&id) {
            return Some(event);
        }
    }
    if let Some(opened_by) = episode.opened_submission_id {
        if let Some(event) = unmatched.values().find(|e| e.opened_submission_id == Some(opened_by)) {
            return Some(event);
        }
    }
    let opened_text = moment_text(&episode.opened_at);
    if let Some(event) = unmatched.values().find(|e| e.opened_at == opened_text) {
        return Some(event);
    }
    // #27②：乱序晚到把事件起点前移，原事件的 opened_submission_id 已成为本段里的后续异常记录，原地承接该事件行
    if let Some(event) = unmatched
        .values()
        .filter(|e| e.opened_submission_id.is_some_and(|id| episode.member_submission_ids.contains(&id)))
        .min_by_key(|e| (!e.has_manual_fields(), e.id))
    {
        return Some(event);
    }
    // #27② 兜底（如删项迁入事件无 opened_submission_id）：旧事件开始时刻落在本段覆盖时段内，原地承接
    unmatched.values().filter(|e| episode.covers(e)).min_by_key(|e| (!e.has_manual_fields(), e.id))
}

/// 若乱序晚到把多条旧事件桥接合并成一段，把即将被撤销的被吸收事件上的人工字段（ERP 单号、争议保留）顺带迁到承接事件上（#27②）。
struct ManualCarry {
    erp_order: Option<String>,
    dispute: Option<(Option<String>, Option<String>, Option<String>, Option<String>)>,
}

fn plan_manual_carry(kept: &ExistingEvent, episode: &Episode, unmatched: &BTreeMap<i64, ExistingEvent>) -> ManualCarry {
    let mut erp_order = None;
    let mut dispute = None;
    for other in unmatched.values().filter(|e| episode.covers(e)) {
        if erp_order.is_none() && kept.erp_order.trim().is_empty() && !other.erp_order.trim().is_empty() {
            erp_order = Some(other.erp_order.clone());
        }
        if dispute.is_none() && kept.dispute_hold == 0 && other.dispute_hold != 0 {
            dispute = Some((
                other.dispute_note.clone(),
                other.dispute_set_by.clone(),
                other.dispute_set_at.clone(),
                other.dispute_released_at.clone(),
            ));
        }
    }
    ManualCarry { erp_order, dispute }
}

/// 重算的计划（SQLite 版与 PostgreSQL 版共用）：按库里已有事件与新到观察的最早时刻定重放窗口、读观察、重放，
/// 得出应有的异常段与仍未对上的旧事件。读库由调用方给的 `read` 做（按读窗口取点检观察），本函数不碰库。
struct RebuildPlan {
    episodes: Vec<Episode>,
    existing: BTreeMap<i64, ExistingEvent>,
}

fn plan_rebuild<E>(
    mut existing: Vec<ExistingEvent>,
    migrated_in: Vec<Observation>,
    since: Option<FactoryTime>,
    mut read: impl FnMut(ReadWindow) -> Result<Vec<Observation>, E>,
) -> Result<RebuildPlan, E> {
    // 有迁入的事件时整链重算：迁入观察的时刻早于迁移动作，增量窗口会把它截掉
    let mut window = match since {
        Some(since) if migrated_in.is_empty() => replay_window(&existing, since),
        _ => ReplayWindow::Full,
    };
    let mut observations = read(window.read_window())?;
    if let ReplayWindow::AfterClose(a) = window {
        // 锚点时刻恰有异常观察（与关闭观察同刻，先后不定）：稳妥起见整链重算（少见，重读全部历史）
        if observations.iter().any(|o| o.moment == a && o.abnormal) {
            window = ReplayWindow::Full;
            observations = read(ReadWindow::All)?;
        }
    }
    observations.extend(migrated_in);
    match window {
        ReplayWindow::Full => {}
        ReplayWindow::AfterClose(a) => {
            existing.retain(|e| !closed_by(e, a));
            observations.retain(|o| o.moment > a);
        }
        ReplayWindow::From(t) => observations.retain(|o| o.moment >= t),
    }
    observations.extend(manual_observations(&existing));
    Ok(RebuildPlan { episodes: replay(observations), existing: existing.into_iter().map(|e| (e.id, e)).collect() })
}

/// 一段异常与库里事件对位后要写的内容（文本化好的列）。
struct EpisodeRow {
    state: &'static str,
    opened_at: String,
    last_seen_at: String,
    closed_at: Option<String>,
}

impl EpisodeRow {
    fn of(episode: &Episode) -> EpisodeRow {
        EpisodeRow {
            state: if episode.closed_at.is_some() { "closed" } else { "open" },
            opened_at: moment_text(&episode.opened_at),
            last_seen_at: moment_text(&episode.last_seen_at),
            closed_at: episode.closed_at.map(|t| moment_text(&t)),
        }
    }
}

/// 撤销留痕的说明文字。
fn retract_detail(device_id: i64, item_name: &str, event: &ExistingEvent) -> String {
    format!("设备 {device_id} 「{item_name}」{} 起的事件在重算后不再成立，留档不计", &event.opened_at[..16.min(event.opened_at.len())])
}

/// 重算某设备某点检项的异常事件链并与库里已有事件对位（规则见模块说明）。返回（新开, 撤销）事件数。
/// since：新到的观察最早可能落在的时刻（摆渡导入传本班上班时刻），用于「自晚到时间点起」重算；None = 整链重算。
pub fn rebuild_item_events(
    connection: &Connection,
    device_id: i64,
    item_id: i64,
    item_name: &str,
    actor: &str,
    since: Option<FactoryTime>,
) -> rusqlite::Result<(usize, usize)> {
    if migrated_away(connection, device_id, item_id)? {
        return Ok((0, 0)); // #10 第 4 条：这台设备的这一项已删项迁走，原项不再单独重算（免得把原事件又开出来）
    }
    let mut statement = connection.prepare_cached(
        "SELECT id, opened_at, opened_submission_id, closed_at, close_mode, closed_by, void_state, \
                erp_order, dispute_hold, dispute_note, dispute_set_by, dispute_set_at, dispute_released_at \
         FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted' ORDER BY opened_at, id",
    )?;
    let existing: Vec<ExistingEvent> = statement
        .query_map(params![device_id, item_id], |row| {
            Ok(ExistingEvent {
                id: row.get(0)?,
                opened_at: row.get(1)?,
                opened_submission_id: row.get(2)?,
                closed_at: row.get(3)?,
                close_mode: row.get(4)?,
                closed_by: row.get(5)?,
                void_state: row.get(6)?,
                erp_order: row.get(7)?,
                dispute_hold: row.get(8)?,
                dispute_note: row.get(9)?,
                dispute_set_by: row.get(10)?,
                dispute_set_at: row.get(11)?,
                dispute_released_at: row.get(12)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let migrated_in = migrated_observations(connection, device_id, item_id)?;
    let RebuildPlan { episodes, existing: mut unmatched } =
        plan_rebuild(existing, migrated_in, since, |window| inspection_observations(connection, device_id, item_id, window))?;
    let mut opened = 0;
    for episode in episodes {
        let row = EpisodeRow::of(&episode);
        let (event_id, void_state) = match match_event(&episode, &unmatched).cloned() {
            None => {
                connection.execute(
                    "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at, closed_at, \
                     closed_submission_id, close_mode, closed_by, state, division, team) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        device_id, item_id, item_name, row.opened_at, episode.opened_submission_id, row.last_seen_at, row.closed_at,
                        episode.closed_submission_id, episode.close_mode, episode.closed_by, row.state, episode.division, episode.team
                    ],
                )?;
                opened += 1;
                (connection.last_insert_rowid(), String::new())
            }
            Some(kept) => {
                unmatched.remove(&kept.id);
                connection.execute(
                    "UPDATE abnormal_events SET opened_at=?, opened_submission_id=?, last_seen_at=?, closed_at=?, closed_submission_id=?, \
                     close_mode=?, closed_by=?, state=? WHERE id=?",
                    params![
                        row.opened_at, episode.opened_submission_id, row.last_seen_at, row.closed_at, episode.closed_submission_id,
                        episode.close_mode, episode.closed_by, row.state, kept.id
                    ],
                )?;
                let carry = plan_manual_carry(&kept, &episode, &unmatched);
                if let Some(erp) = carry.erp_order {
                    connection.execute("UPDATE abnormal_events SET erp_order=? WHERE id=?", params![erp, kept.id])?;
                }
                if let Some((note, by, at, released)) = carry.dispute {
                    connection.execute(
                        "UPDATE abnormal_events SET dispute_hold=1, dispute_note=?, dispute_set_by=?, dispute_set_at=?, dispute_released_at=? WHERE id=?",
                        params![note, by, at, released, kept.id],
                    )?;
                }
                (kept.id, kept.void_state)
            }
        };
        if let Some((moment, note)) = &episode.void_request {
            if void_state.is_empty() {
                connection.execute(
                    "UPDATE abnormal_events SET void_state='pending', void_requested_at=?, void_note=? WHERE id=?",
                    params![moment_text(moment), note, event_id],
                )?;
            }
        }
    }
    for event in unmatched.values() {
        connection.execute("UPDATE abnormal_events SET state='retracted' WHERE id=?", [event.id])?;
        audit(connection, actor, "异常事件重算撤销", &retract_detail(device_id, item_name, event))?;
    }
    Ok((opened, unmatched.len()))
}

/// 人工关闭（设备员确认恢复，业务规格 第 4 条），随后重算（人工关闭作为一次「正常」观察保留）。
pub fn close_manually(connection: &Connection, event_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    let (device_id, item_id, item_name, state): (i64, i64, String, String) = connection.query_row(
        "SELECT device_id, item_id, item_name, state FROM abnormal_events WHERE id=?",
        [event_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    anyhow::ensure!(state == "open", "事件已不是进行中，无需关闭");
    connection.execute(
        "UPDATE abnormal_events SET closed_at=?, close_mode=?, closed_by=?, close_note=?, state='closed' WHERE id=?",
        params![now_text(), CLOSED_BY_STAFF, actor, note, event_id],
    )?;
    audit(connection, actor, "确认异常恢复", &format!("事件 {event_id}「{item_name}」：{note}"))?;
    rebuild_item_events(connection, device_id, item_id, &item_name, actor, None)?;
    Ok(())
}

/// 确认误报作废（#4 第 6 条①：操作者注明「误填」的事件进待确认作废列表，设备员/设备部门确认后作废，留痕、不计入统计）。
pub fn void_as_false_alarm(connection: &Connection, event_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    let changed = connection.execute(
        "UPDATE abnormal_events SET void_state='voided', voided_by=?, voided_at=?, void_note=COALESCE(void_note,'') || '；确认：' || ? WHERE id=? AND void_state='pending'",
        params![actor, now_text(), note, event_id],
    )?;
    anyhow::ensure!(changed > 0, "该事件不在待确认作废列表里");
    audit(connection, actor, "异常事件误报作废", &format!("事件 {event_id}：{note}"))?;
    Ok(())
}

/// 补录 ERP 维修单号（选填，业务规格 第 4 条）。
pub fn set_erp_order(connection: &Connection, event_id: i64, order: &str, actor: &str) -> anyhow::Result<()> {
    connection.execute("UPDATE abnormal_events SET erp_order=? WHERE id=?", params![order.trim(), event_id])?;
    audit(connection, actor, "补录 ERP 单号", &format!("事件 {event_id}：{}", order.trim()))?;
    Ok(())
}

/// 持续时长文字：「3 小时 20 分」「2 天 4 小时」。
pub fn format_duration(minutes: i64) -> String {
    let minutes = minutes.max(0);
    let (days, hours, rest) = (minutes / 1440, (minutes % 1440) / 60, minutes % 60);
    if days > 0 {
        format!("{days} 天 {hours} 小时")
    } else if hours > 0 {
        format!("{hours} 小时 {rest} 分")
    } else {
        format!("{rest} 分")
    }
}

/// PostgreSQL 版（迁移集成分支 pg-migration，#42）：重算口径与上面共用（重放、窗口、对位都是同一份代码），只换读写库的写法，
/// 并在设备锁下执行。一次切换（#45/#47）前与 SQLite 版并存。
pub mod pg;

#[cfg(test)]
mod tests {
    use super::*;
    use ei_core::calendar::parse_moment;

    fn ts(text: &str) -> FactoryTime {
        parse_moment(text).expect("测试时刻有效")
    }

    fn obs(moment: &str, abnormal: bool, sub_id: i64) -> Observation {
        Observation {
            moment: ts(moment),
            abnormal,
            submission_id: Some(sub_id),
            division: "总装事业部".into(),
            team: "一班".into(),
            misfiled: false,
            manual: None,
            order: 0,
            shift: None,
            supplement: false,
            hold_until: None,
        }
    }

    fn ev(id: i64, opened_at: &str, closed_at: Option<&str>, close_mode: Option<&str>) -> ExistingEvent {
        ExistingEvent {
            id,
            opened_at: opened_at.into(),
            opened_submission_id: Some(id * 10),
            closed_at: closed_at.map(str::to_string),
            close_mode: close_mode.map(str::to_string),
            closed_by: close_mode.map(|_| "staff".into()),
            void_state: String::new(),
            erp_order: String::new(),
            dispute_hold: 0,
            dispute_note: None,
            dispute_set_by: None,
            dispute_set_at: None,
            dispute_released_at: None,
        }
    }

    fn episode_signature(ep: &Episode) -> (String, Option<String>, Option<String>) {
        (moment_text(&ep.opened_at), ep.closed_at.map(|t| moment_text(&t)), ep.close_mode.clone())
    }

    /// 把重放结果与「窗口起点之前被保留的已关闭事件」拼成完整事件链签名，用于增量重算与整链重算逐条对拍。
    fn full_chain_signatures(existing: &[ExistingEvent], plan: &RebuildPlan) -> Vec<(String, Option<String>, Option<String>)> {
        let mut out: Vec<_> = existing
            .iter()
            .filter(|e| !plan.existing.contains_key(&e.id))
            .map(|e| (e.opened_at.clone(), e.closed_at.clone(), e.close_mode.clone()))
            .collect();
        out.extend(plan.episodes.iter().map(episode_signature));
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// 观察查询的一行（早班；received 是 2026-12-10 当天的钟点「HH:MM」；item_corrected 只对更正版有意义）。
    fn version_row(id: i64, source: &str, received: &str, abnormal: bool, item_corrected: bool) -> ObservationRow {
        (
            id,
            "2026-12-10".into(),
            "early".into(),
            format!("2026-12-10T{received}:00+08:00"),
            None,
            source.into(),
            "总装事业部".into(),
            "一班".into(),
            if abnormal { "abnormal" } else { "normal" }.into(),
            0,
            item_corrected,
        )
    }

    /// 观察的要紧内容：（提交编号, 时刻「HH:MM」, 是否异常）。
    fn observation_signatures(rows: Vec<ObservationRow>) -> Vec<(i64, String, bool)> {
        observations_from_rows(rows).iter().map(|o| (o.submission_id.expect("点检观察有提交编号"), o.moment.format("%H:%M").to_string(), o.abnormal)).collect()
    }

    /// 工单 #76②（业务规格 第 4、5 条，#27③）：「更正版取代采集端各版」细到点检项。
    #[test]
    fn t76_2_更正版取代采集端各版细到项() {
        const CORRECTION: &str = crate::corrections::KIND_BACKEND_CORRECTION;
        const REVISION: &str = crate::corrections::KIND_POST_CLOSE_REVISION;
        // 没有更正：采集端各版都是观察
        let collector = vec![version_row(1, SOURCE_COLLECTOR, "09:00", true, false), version_row(2, SOURCE_COLLECTOR, "11:00", false, false)];
        assert_eq!(observation_signatures(collector.clone()), [(1, "09:00".into(), true), (2, "11:00".into(), false)]);

        // 更正版没改这一项（只改了别的项）：更正版不算观察，仍按采集端各版的真实先后——同班「异常 → 修好」原样保留
        let mut untouched = collector.clone();
        untouched.push(version_row(3, CORRECTION, "20:00", false, false));
        assert_eq!(observation_signatures(untouched.clone()), [(1, "09:00".into(), true), (2, "11:00".into(), false)]);
        // 之后晚到的采集端高版本也照常算一次观察
        untouched.push(version_row(4, SOURCE_COLLECTOR, "12:00", false, false));
        assert_eq!(observation_signatures(untouched), [(1, "09:00".into(), true), (2, "11:00".into(), false), (4, "12:00".into(), false)]);

        // 更正版改了这一项：只采最后一次更正版，观察时刻取本班采集端首版时刻；采集端各版（含晚到的高版本）不再算数
        let mut touched = collector.clone();
        touched.push(version_row(3, CORRECTION, "20:00", true, true));
        touched.push(version_row(4, SOURCE_COLLECTOR, "12:00", false, false));
        assert_eq!(observation_signatures(touched), [(3, "09:00".into(), true)]);

        // 多次更正累计：先更正这一项（第 3 版），后一次更正（第 4 版，期后修订单同）只改别的项——这一项仍算被更正过，以最后一次更正版为准
        let mut twice = collector.clone();
        twice.push(version_row(3, CORRECTION, "20:00", false, true));
        twice.push(version_row(4, REVISION, "21:00", false, false));
        assert_eq!(observation_signatures(twice), [(4, "09:00".into(), false)]);
        // 反过来：先只改别的项，后一次更正才改这一项
        let mut later = collector.clone();
        later.push(version_row(3, CORRECTION, "20:00", false, false));
        later.push(version_row(4, CORRECTION, "21:00", true, true));
        assert_eq!(observation_signatures(later), [(4, "09:00".into(), true)]);

        // 数据残缺（采集端各版不在了）：没被更正过也退回只采更正版，不让这一班凭空没有观察
        assert_eq!(observation_signatures(vec![version_row(3, CORRECTION, "20:00", true, false)]), [(3, "16:30".into(), true)], "时刻夹到本班下班");
    }

    #[test]
    fn t33_重放窗口锚点计算与保守退回整链() {
        // 1. 此前无事件：从 since 起重放
        assert_eq!(replay_window(&[], ts("2026-12-10T08:30:00+08:00")), ReplayWindow::From(ts("2026-12-10T08:30:00+08:00")));

        // 2. 此前两条已关闭事件均结束在 since 之前：锚点取最晚的关闭时刻
        let closed_two = vec![
            ev(1, "2026-12-01T09:00:00+08:00", Some("2026-12-02T09:00:00+08:00"), Some(CLOSED_BY_INSPECTION)),
            ev(2, "2026-12-05T09:00:00+08:00", Some("2026-12-06T17:00:00+08:00"), Some(CLOSED_BY_INSPECTION)),
        ];
        assert_eq!(
            replay_window(&closed_two, ts("2026-12-10T08:30:00+08:00")),
            ReplayWindow::AfterClose(ts("2026-12-06T17:00:00+08:00"))
        );

        // 3. since 落在进行中事件内：cut 退回该事件开启时刻，锚点取它之前已关闭事件的最晚关闭时刻
        let spanning = vec![
            ev(1, "2026-12-01T09:00:00+08:00", Some("2026-12-02T09:00:00+08:00"), Some(CLOSED_BY_INSPECTION)),
            ev(2, "2026-12-08T10:00:00+08:00", None, None),
        ];
        assert_eq!(
            replay_window(&spanning, ts("2026-12-10T08:30:00+08:00")),
            ReplayWindow::AfterClose(ts("2026-12-02T09:00:00+08:00"))
        );

        // 4. 乱序晚到落在第一条已关闭事件中间：cut 退到第一条开始时刻，其前无事件 → From(第一条开启时刻)
        assert_eq!(
            replay_window(&closed_two, ts("2026-12-01T18:00:00+08:00")),
            ReplayWindow::From(ts("2026-12-01T09:00:00+08:00"))
        );

        // 5. 异常/无法解析的时刻 → 保守退回整链 Full
        let broken = vec![ev(1, "not-a-timestamp", None, None)];
        assert_eq!(replay_window(&broken, ts("2026-12-10T08:30:00+08:00")), ReplayWindow::Full);
    }

    #[test]
    fn t33_锚点同刻异常观察与迁入事件自动退回整链读库() {
        let existing = vec![ev(1, "2026-12-01T09:00:00+08:00", Some("2026-12-02T09:00:00+08:00"), Some(CLOSED_BY_INSPECTION))];
        let all_obs = vec![
            obs("2026-12-01T09:00:00+08:00", true, 10),
            obs("2026-12-02T09:00:00+08:00", false, 11),
            // 与上一条关闭锚点同刻的异常观察：先后不定，必须退回 ReadWindow::All 整链重放
            obs("2026-12-02T09:00:00+08:00", true, 12),
            obs("2026-12-05T09:00:00+08:00", false, 13),
        ];
        let mut windows_seen = Vec::new();
        let incremental = plan_rebuild(existing.clone(), Vec::new(), Some(ts("2026-12-05T08:30:00+08:00")), |w| -> Result<_, ()> {
            windows_seen.push(w);
            Ok(all_obs.clone())
        })
        .expect("增量计划");
        assert_eq!(
            windows_seen,
            vec![ReadWindow::From(ts("2026-12-02T09:00:00+08:00")), ReadWindow::All],
            "锚点同刻出现异常观察必须退回 ReadWindow::All 整链重算"
        );
        let full = plan_rebuild(existing.clone(), Vec::new(), None, |_| -> Result<_, ()> { Ok(all_obs.clone()) }).expect("整链计划");
        assert_eq!(full_chain_signatures(&existing, &incremental), full_chain_signatures(&existing, &full));

        // 存在删项迁入事件时也必须直接走 ReadWindow::All
        let mut migrated_windows = Vec::new();
        let migrated_in = vec![obs("2026-11-28T09:00:00+08:00", true, 1)];
        let _ = plan_rebuild(existing, migrated_in, Some(ts("2026-12-05T08:30:00+08:00")), |w| -> Result<_, ()> {
            migrated_windows.push(w);
            Ok(all_obs.clone())
        })
        .expect("迁入计划");
        assert_eq!(migrated_windows, vec![ReadWindow::All]);
    }

    #[test]
    fn t33_乱序晚到拆段桥接与增量整链重算严格一致() {
        // 先到的数据：12-01 异常 → 12-02 正常（事件 1）；12-05 异常 → 12-09 异常（事件 2 进行中）
        let base_obs = vec![
            obs("2026-12-01T09:00:00+08:00", true, 10),
            obs("2026-12-02T09:00:00+08:00", false, 11),
            obs("2026-12-05T09:00:00+08:00", true, 20),
            obs("2026-12-09T09:00:00+08:00", true, 21),
        ];
        let base_episodes = replay(base_obs.clone());
        assert_eq!(base_episodes.len(), 2);
        let existing: Vec<ExistingEvent> = base_episodes
            .iter()
            .enumerate()
            .map(|(idx, ep)| ExistingEvent {
                id: (idx + 1) as i64,
                opened_at: moment_text(&ep.opened_at),
                opened_submission_id: ep.opened_submission_id,
                closed_at: ep.closed_at.map(|t| moment_text(&t)),
                close_mode: ep.close_mode.clone(),
                closed_by: ep.closed_by.clone(),
                void_state: String::new(),
                erp_order: if idx == 1 { "ERP-2026-0099".into() } else { String::new() },
                dispute_hold: 0,
                dispute_note: None,
                dispute_set_by: None,
                dispute_set_at: None,
                dispute_released_at: None,
            })
            .collect();

        // 场景 A：乱序晚到一条 12-07 的「正常」观察 → 把原本 12-05~进行中 的事件 2 拆成「12-05~12-07 已关」+「12-09~进行中」两段
        let mut split_obs = base_obs.clone();
        split_obs.push(obs("2026-12-07T09:00:00+08:00", false, 22));
        let since_split = ts("2026-12-07T08:30:00+08:00");
        let inc_split = plan_rebuild(existing.clone(), Vec::new(), Some(since_split), |w| -> Result<_, ()> {
            // 增量窗口应跳过 12-01~12-02 的已关闭事件，不需读全库
            assert_eq!(w, ReadWindow::From(ts("2026-12-02T09:00:00+08:00")));
            Ok(split_obs.iter().filter(|o| o.moment >= ts("2026-12-02T09:00:00+08:00")).cloned().collect())
        })
        .expect("增量拆段");
        let full_split = plan_rebuild(existing.clone(), Vec::new(), None, |_| -> Result<_, ()> { Ok(split_obs.clone()) }).expect("整链拆段");
        let sig_inc = full_chain_signatures(&existing, &inc_split);
        let sig_full = full_chain_signatures(&existing, &full_split);
        assert_eq!(sig_inc, sig_full, "乱序晚到拆段：增量重算与整链重算必须完全一致");
        assert_eq!(sig_inc.len(), 3, "应拆成 3 段事件（12-01~12-02、12-05~12-07、12-09~进行中）");

        // 场景 B：乱序晚到一条 12-03 的「异常」观察 → 把事件 2 起点前移到 12-03，且通过 match_event 原地承接保留 ERP 单号
        let mut earlier_obs = base_obs.clone();
        earlier_obs.push(obs("2026-12-03T17:00:00+08:00", true, 23));
        let since_earlier = ts("2026-12-03T16:30:00+08:00");
        let inc_earlier = plan_rebuild(existing.clone(), Vec::new(), Some(since_earlier), |w| -> Result<_, ()> {
            assert_eq!(w, ReadWindow::From(ts("2026-12-02T09:00:00+08:00")));
            Ok(earlier_obs.iter().filter(|o| o.moment >= ts("2026-12-02T09:00:00+08:00")).cloned().collect())
        })
        .expect("增量前移");
        let full_earlier = plan_rebuild(existing.clone(), Vec::new(), None, |_| -> Result<_, ()> { Ok(earlier_obs.clone()) }).expect("整链前移");
        assert_eq!(
            full_chain_signatures(&existing, &inc_earlier),
            full_chain_signatures(&existing, &full_earlier),
            "乱序晚到前移：增量重算与整链重算必须完全一致"
        );
        assert_eq!(inc_earlier.episodes.len(), 1);
        let matched = match_event(&inc_earlier.episodes[0], &inc_earlier.existing).expect("应原地承接事件 2");
        assert_eq!(matched.id, 2);
        assert_eq!(matched.erp_order, "ERP-2026-0099", "乱序前移承接必须保留 ERP 维修单号");
    }
}
