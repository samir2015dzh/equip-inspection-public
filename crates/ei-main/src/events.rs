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
//!   - 每个班次取它的全部版本（同班多次修改都是当时的真实观察）；若该班有后台更正（二期），以最后一次更正为准；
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

/// 取某台设备某一项的观察（#23）：从设备出发（idx_submissions_shift → idx_items_submission_item），
/// 不再按 item_id 扫全厂。?1 设备、?2 项、?3 业务日下限、?4 迟到下限（接收时刻）；下限空串 = 不限。
/// 第一段取下限之后的班次；第二段把「业务日更早、但接收时刻在窗口内」的迟到班次整班带上（整班所有版本都要，
/// 版本链才完整）；这一段指定走 idx_submissions_device_received（主系统不跑 ANALYZE，没有统计时 SQLite 会挑
/// idx_submissions_shift 把这台设备全部历史逐行回表比接收时刻）。规模测量里贴的查询计划就是这条语句的。
pub(crate) const OBSERVATIONS_SQL: &str = "SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version \
     FROM submissions s CROSS JOIN submission_items i ON i.submission_id=s.id \
     WHERE s.device_id=?1 AND s.biz_date>=?3 AND i.item_id=?2 \
     UNION ALL \
     SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version \
     FROM (SELECT DISTINCT biz_date, shift_key FROM submissions INDEXED BY idx_submissions_device_received WHERE device_id=?1 AND received_at>=?4 AND biz_date<?3) late \
     CROSS JOIN submissions s ON s.device_id=?1 AND s.biz_date=late.biz_date AND s.shift_key=late.shift_key \
     CROSS JOIN submission_items i ON i.submission_id=s.id WHERE i.item_id=?2 \
     ORDER BY 2, 3, 11, 1";

/// 取该设备该点检项的点检观察（窗口见 ReadWindow）。
///
/// 查询按设备驱动（#23）：外层走 submissions(device_id, biz_date, …) 索引只取这台设备的记录，内层按
/// submission_items(submission_id, item_id) 点查——同模板全厂设备共用 item_id，不能让查询从 item_id 出发扫全厂这一项的历史。
/// CROSS JOIN 固定连接顺序（SQLite 不会重排 CROSS JOIN 的左右表）。迟交补填的班次（业务日期早、收到时刻晚）
/// 由 submissions(device_id, received_at) 索引单独补进来，同一班次的全部版本一并读出（版本链取舍要看整班）。
fn inspection_observations(connection: &Connection, device_id: i64, item_id: i64, window: ReadWindow) -> rusqlite::Result<Vec<Observation>> {
    let (date_floor, late_floor) = match window {
        ReadWindow::All => (String::new(), String::new()),
        ReadWindow::From(moment) => (
            (moment.date_naive() - chrono::Duration::days(WINDOW_DATE_MARGIN_DAYS)).to_string(),
            moment_text(&(moment - chrono::Duration::minutes(WINDOW_MOMENT_MARGIN_MINUTES))),
        ),
    };
    let mut statement = connection.prepare_cached(OBSERVATIONS_SQL)?;
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i64, String, String, String, Option<String>, String, String, String, String, i64)> = statement
        .query_map(params![device_id, item_id, date_floor, late_floor], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?))
        })?
        .collect::<Result<_, _>>()?;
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
        // 以最后一次更正为准，更正之前的版本不再作为观察（更正的含义就是「原来填错了」；后台更正属二期）
        if let Some(last_correction) = versions.iter().rposition(|v| v.5 != SOURCE_COLLECTOR) {
            versions.drain(..last_correction);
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
    Ok(observations)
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
    let rows: Vec<(String, Option<i64>, String, String, String)> = statement
        .query_map(params![device_id, item_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows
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
        .collect())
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
    unmatched.values().find(|e| e.opened_at == opened_text)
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
        "SELECT id, opened_at, opened_submission_id, closed_at, close_mode, closed_by, void_state FROM abnormal_events \
         WHERE device_id=? AND item_id=? AND state!='retracted' ORDER BY opened_at, id",
    )?;
    let mut existing: Vec<ExistingEvent> = statement
        .query_map(params![device_id, item_id], |row| {
            Ok(ExistingEvent {
                id: row.get(0)?,
                opened_at: row.get(1)?,
                opened_submission_id: row.get(2)?,
                closed_at: row.get(3)?,
                close_mode: row.get(4)?,
                closed_by: row.get(5)?,
                void_state: row.get(6)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    let migrated_in = migrated_observations(connection, device_id, item_id)?;
    // 有迁入的事件时整链重算：迁入观察的时刻早于迁移动作，增量窗口会把它截掉
    let mut window = match since {
        Some(since) if migrated_in.is_empty() => replay_window(&existing, since),
        _ => ReplayWindow::Full,
    };
    let mut observations = inspection_observations(connection, device_id, item_id, window.read_window())?;
    if let ReplayWindow::AfterClose(a) = window {
        // 锚点时刻恰有异常观察（与关闭观察同刻，先后不定）：稳妥起见整链重算（少见，重读全部历史）
        if observations.iter().any(|o| o.moment == a && o.abnormal) {
            window = ReplayWindow::Full;
            observations = inspection_observations(connection, device_id, item_id, ReadWindow::All)?;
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
    let episodes = replay(observations);
    let mut unmatched: BTreeMap<i64, ExistingEvent> = existing.into_iter().map(|e| (e.id, e)).collect();
    let mut opened = 0;
    for episode in episodes {
        let state = if episode.closed_at.is_some() { "closed" } else { "open" };
        let opened_text = moment_text(&episode.opened_at);
        let last_seen_text = moment_text(&episode.last_seen_at);
        let closed_text = episode.closed_at.map(|t| moment_text(&t));
        let (event_id, void_state) = match match_event(&episode, &unmatched).map(|e| (e.id, e.void_state.clone())) {
            None => {
                connection.execute(
                    "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at, closed_at, \
                     closed_submission_id, close_mode, closed_by, state, division, team) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        device_id, item_id, item_name, opened_text, episode.opened_submission_id, last_seen_text, closed_text,
                        episode.closed_submission_id, episode.close_mode, episode.closed_by, state, episode.division, episode.team
                    ],
                )?;
                opened += 1;
                (connection.last_insert_rowid(), String::new())
            }
            Some((id, void_state)) => {
                unmatched.remove(&id);
                connection.execute(
                    "UPDATE abnormal_events SET opened_at=?, opened_submission_id=?, last_seen_at=?, closed_at=?, closed_submission_id=?, \
                     close_mode=?, closed_by=?, state=? WHERE id=?",
                    params![
                        opened_text, episode.opened_submission_id, last_seen_text, closed_text, episode.closed_submission_id,
                        episode.close_mode, episode.closed_by, state, id
                    ],
                )?;
                (id, void_state)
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
        audit(
            connection,
            actor,
            "异常事件重算撤销",
            &format!("设备 {device_id} 「{item_name}」{} 起的事件在重算后不再成立，留档不计", &event.opened_at[..16.min(event.opened_at.len())]),
        )?;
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
