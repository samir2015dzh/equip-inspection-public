//! 报表：点检月矩阵（查看与 Excel 导出）、日/周/月报期间与问题设备清单（主系统，内网）。
//!
//! 在双端架构里的位置：只读主系统库，判定一律经 ledger（与首页、漏检名单同一套口径）。
//! #19 起这里也是「页面与对外只读 API 同源」的落点：日/周/月报、完成统计、异常事件清单的取数函数只有这一份，
//! 页面（web/pages）与 API（api）都调它们（#5 第 1 条）。
//!
//! 口径：
//!   - 纸表是月度矩阵（行=点检项、列=日期），电子版拼回矩阵版式供查看/导出；矩阵与统计的「月」一律按点检月
//!     （上月 21 日–本月 20 日，业务规格 第 1、10 条）；
//!   - 三班呈现：原型按每天 3 子列（早/中/晚，第 1 条「原型暂按每天 3 子列」，#10 第 3 条），子列按纸表习惯「早/中/晚」排；
//!   - 每格结论读记录固化的判定结果（#10 第 2 条，不按现行模板重算）；行取本月涉及过的点检项并集，
//!     某班生效的模板版本里没有的项显示灰底「无」（当时无此项）；被修改过的格子带「*」标记（第 5 条）；
//!   - 日报 = 当天；周报 = 自然周（周一至周日）；月报 = 点检月（第 10 条）；按时率口径见 ledger::CompletionTally。

use crate::devices::Device;
use crate::ledger::{CompletionTally, ShiftLedger, ShiftState};
use crate::scope::Scope;
use crate::templates_store::version_items;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, InspectionMonth, Shift, inspection_month_of, natural_week_of, parse_moment, shift_times};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, params};
use std::collections::{BTreeSet, HashMap};

/// 子列的班次顺序：按纸表习惯「早/中/晚」（#10 第 3 条原文；晚班 00:00 起、归当日，时间上是当天最早的一班）。
pub const SUB_COLUMN_SHIFT_ORDER: [Shift; 3] = [Shift::Early, Shift::Mid, Shift::Night];

/// 正常。
pub const MARK_NORMAL: &str = "✓";
/// 异常。
pub const MARK_ABNORMAL: &str = "✗";
/// 班次例外申报（第 8 条②）。
pub const MARK_EXEMPT_DECLARED: &str = "免";
/// 事后补报的例外（#4 第 3 条）。
pub const MARK_EXEMPT_BACKFILLED: &str = "补";
/// 闲置/封存/停运期间（第 8 条①）。
pub const MARK_EXEMPT_STATUS: &str = "停";
/// 漏检（第 6 条）。
pub const MARK_MISSING: &str = "漏";
/// 摆渡失败待核（#30②：采集端长期积压/永久失败超时强判，单列展示不混入漏检）。
pub const MARK_FERRY_FAILED: &str = "摆";
/// 本班不检（第 9 条）。
pub const MARK_NOT_REQUIRED: &str = "—";
/// 尚未到期。
pub const MARK_NOT_YET: &str = "·";
/// 本班有多个版本（被修改过）。
pub const MARK_MODIFIED: &str = "*";
/// 当时无此项。
pub const MARK_NOT_IN_TEMPLATE: &str = "无";
/// 调拨进本事业部之前的班次：默认不可见（#4 第 8 条，同 Python MARK_BEFORE_TRANSFER）。
pub const MARK_BEFORE_TRANSFER: &str = "调";
/// 图例。
pub const MATRIX_LEGEND: &str = "✓ 正常　✗ 异常　免 例外申报免检　补 事后补报免检　调 调拨前（未授权查看）　停 设备闲置/封存/停运　漏 漏检　摆 摆渡失败待核　— 本班不检　· 未到期　* 被修改过（有多个版本）　灰底无 当时无此项（那一班生效的模板版本里没有这一项）";

/// 一个子格（某项某天某班）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct SubCell {
    /// 记号
    pub text: String,
    /// 样式：red / yellow / grey / 空
    pub style: &'static str,
    /// 可点开的记录
    pub submission_id: Option<i64>,
    /// 悬停说明
    pub title: &'static str,
}

/// 矩阵的一行（一个点检项）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct MatrixRow {
    /// 点检项编号
    pub item_id: i64,
    /// 名称
    pub item_name: String,
    /// 部位（印刷版左侧分组用，#61）
    pub part: String,
    /// 逐日 × 子列（顺序同 SUB_COLUMN_SHIFT_ORDER）
    pub days: Vec<Vec<SubCell>>,
}

/// 一台设备一个点检月的矩阵。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Matrix {
    /// 设备
    pub device: Device,
    /// 点检月区间文字
    pub month_label: String,
    /// 截止月短标签
    pub month_file_label: String,
    /// 日期（MM-DD）
    pub day_labels: Vec<String>,
    /// 行
    pub rows: Vec<MatrixRow>,
    /// 本月被修改过的班次数
    pub modified_shift_count: usize,
    /// 本月涉及的模板版本说明
    pub versions_note: String,
}

/// 设备的「模板 × 版本」时间线：某时刻绑定的是哪个模板、生效的是哪一版（早于第一条时取第一条）。
struct Timeline {
    bindings: Vec<(FactoryTime, Option<i64>)>,
    versions: HashMap<i64, Vec<(FactoryTime, i64)>>,
}

impl Timeline {
    fn load(connection: &Connection, device: &Device) -> rusqlite::Result<Timeline> {
        let mut statement = connection.prepare("SELECT changed_at, template_id FROM device_template_bindings WHERE device_id=? ORDER BY changed_at, id")?;
        let bindings: Vec<(String, Option<i64>)> =
            statement.query_map([device.id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)))?.filter_map(|r| r.ok()).collect();
        let mut versions = HashMap::new();
        for template_id in Timeline::template_ids(&bindings, device) {
            let mut statement = connection.prepare("SELECT published_at, version FROM template_versions WHERE template_id=? ORDER BY version")?;
            let list: Vec<(String, i64)> =
                statement.query_map([template_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?.filter_map(|r| r.ok()).collect();
            versions.insert(template_id, list);
        }
        Ok(Timeline::from_parts(bindings, versions, device))
    }

    /// 绑定记录里出现过的模板（一条绑定记录都没有时取设备现绑模板）。SQLite 版与 PostgreSQL 版共用。
    fn template_ids(bindings: &[(String, Option<i64>)], device: &Device) -> BTreeSet<i64> {
        if bindings.is_empty() { device.template_id.into_iter().collect() } else { bindings.iter().filter_map(|(_, id)| *id).collect() }
    }

    /// 由库里取出的原始行组装时间线（解析不了的时刻跳过）。SQLite 版与 PostgreSQL 版共用。
    fn from_parts(bindings: Vec<(String, Option<i64>)>, versions: HashMap<i64, Vec<(String, i64)>>, device: &Device) -> Timeline {
        let mut bindings: Vec<(FactoryTime, Option<i64>)> = bindings.into_iter().filter_map(|(at, id)| parse_moment(&at).map(|t| (t, id))).collect();
        if bindings.is_empty() {
            bindings.push((parse_moment("1970-01-01T00:00:00+08:00").expect("合法"), device.template_id));
        }
        let versions = versions
            .into_iter()
            .map(|(id, list)| (id, list.into_iter().filter_map(|(at, v)| parse_moment(&at).map(|t| (t, v))).collect()))
            .collect();
        Timeline { bindings, versions }
    }

    fn pick<T: Copy>(entries: &[(FactoryTime, T)], moment: FactoryTime) -> Option<T> {
        let mut chosen = entries.first().map(|e| e.1);
        for (start, value) in entries {
            if *start <= moment {
                chosen = Some(*value);
            }
        }
        chosen
    }

    fn version_at(&self, moment: FactoryTime) -> Option<(i64, i64)> {
        let template_id = Self::pick(&self.bindings, moment)??;
        let version = Self::pick(self.versions.get(&template_id)?, moment)?;
        Some((template_id, version))
    }
}

/// 生成一台设备一个点检月的矩阵数据（不受调拨可见日期限制：全厂范围、汇总包用）。
pub fn build_matrix(connection: &Connection, device: &Device, month: InspectionMonth, now: &FactoryTime) -> anyhow::Result<Matrix> {
    build_matrix_visible(connection, device, month, now, None)
}

/// 同 build_matrix；visible_from（见 pilot::visible_from_map）：早于这一天的格子显示「调」（调拨前、未授权查看，
/// #4 第 8 条，同 Python build_device_matrix 的 visible_from）。
pub fn build_matrix_visible(connection: &Connection, device: &Device, month: InspectionMonth, now: &FactoryTime, visible_from: Option<NaiveDate>) -> anyhow::Result<Matrix> {
    let ledger = ShiftLedger::load(connection, vec![device.clone()], month.first_day, month.last_day)?;
    let timeline = Timeline::load(connection, device)?;
    let mut statement = connection.prepare(
        "SELECT s.id, s.template_id, s.template_version, i.item_id, i.item_name, i.status FROM submissions s JOIN submission_items i ON i.submission_id=s.id \
         WHERE s.device_id=? AND s.record_state='current' AND s.biz_date BETWEEN ? AND ? AND i.item_id IS NOT NULL",
    )?;
    let rows: Vec<MatrixItemRow> = statement
        .query_map(params![device.id, month.first_day.to_string(), month.last_day.to_string()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
        })?
        .collect::<Result<_, _>>()?;
    assemble_matrix(
        MatrixInputs { device, month, now, visible_from, ledger: &ledger, timeline: &timeline, rows },
        |template_id, version| Ok(version_items(connection, template_id, version)?),
        |template_id| Ok(connection.query_row("SELECT name FROM templates WHERE id=?", [template_id], |row| row.get(0)).unwrap_or_default()),
    )
}

/// 矩阵取数的一行：(记录 id, 固化模板, 固化版本, 点检项 id, 项名, 结论)。
type MatrixItemRow = (i64, Option<i64>, Option<i64>, i64, String, String);

/// 拼矩阵所需的已取数据（SQLite 版与 PostgreSQL 版各自取数，拼法共用这一份）。
struct MatrixInputs<'a> {
    device: &'a Device,
    month: InspectionMonth,
    now: &'a FactoryTime,
    visible_from: Option<NaiveDate>,
    ledger: &'a ShiftLedger,
    timeline: &'a Timeline,
    rows: Vec<MatrixItemRow>,
}

/// 由已取数据拼矩阵；版本点检项与模板名按需回调取（同一版本只取一次）。
fn assemble_matrix(
    inputs: MatrixInputs<'_>,
    mut version_items: impl FnMut(i64, i64) -> anyhow::Result<Option<Vec<crate::templates_store::ItemDef>>>,
    mut template_name: impl FnMut(i64) -> anyhow::Result<String>,
) -> anyhow::Result<Matrix> {
    let MatrixInputs { device, month, now, visible_from, ledger, timeline, rows } = inputs;
    let days = month.days();
    // 当前版记录的逐项结论（固化值）与固化版本
    let mut item_results: HashMap<(i64, i64), String> = HashMap::new();
    let mut record_items: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    let mut record_names: HashMap<i64, String> = HashMap::new();
    let mut frozen: HashMap<i64, (Option<i64>, Option<i64>)> = HashMap::new();
    for (submission_id, template_id, version, item_id, item_name, status) in rows {
        item_results.insert((submission_id, item_id), status);
        record_items.entry(submission_id).or_default().insert(item_id);
        record_names.insert(item_id, item_name);
        frozen.insert(submission_id, (template_id, version));
    }
    // 每个班次「当时有哪些项」：有记录按记录固化的版本（外加记录里实际出现的项），没记录按上班时刻生效的版本
    let mut snapshots: HashMap<(i64, i64), Vec<crate::templates_store::ItemDef>> = HashMap::new();
    let mut definitions: HashMap<i64, (i64, String, String)> = HashMap::new();
    let mut effective: HashMap<(NaiveDate, Shift), BTreeSet<i64>> = HashMap::new();
    let mut versions_used: BTreeSet<(i64, i64)> = BTreeSet::new();
    for day in &days {
        for shift in SUB_COLUMN_SHIFT_ORDER {
            let record = ledger.record(device.id, *day, shift).and_then(|r| r.current_submission_id);
            let version = record
                .and_then(|id| frozen.get(&id).copied())
                .and_then(|(t, v)| Some((t?, v?)))
                .or_else(|| timeline.version_at(shift_times(*day, shift).starts_at));
            let mut ids = BTreeSet::new();
            if let Some(key) = version {
                if !snapshots.contains_key(&key) {
                    snapshots.insert(key, version_items(key.0, key.1)?.unwrap_or_default());
                }
                versions_used.insert(key);
                for item in &snapshots[&key] {
                    ids.insert(item.id);
                    definitions.insert(item.id, (item.seq, item.name.clone(), item.part.clone()));
                }
            }
            if let Some(id) = record {
                ids.extend(record_items.get(&id).cloned().unwrap_or_default());
            }
            effective.insert((*day, shift), ids);
        }
    }
    let mut all_ids: Vec<i64> = effective.values().flatten().copied().collect::<BTreeSet<_>>().into_iter().collect();
    all_ids.sort_by_key(|id| (definitions.get(id).map(|d| d.0).unwrap_or(i64::MAX), *id));
    let states: HashMap<(NaiveDate, Shift), ShiftState> =
        days.iter().flat_map(|d| SUB_COLUMN_SHIFT_ORDER.map(|s| ((*d, s), ledger.state(device, *d, s, now)))).collect();
    let mut matrix_rows = Vec::new();
    for item_id in all_ids {
        let mut day_cells = Vec::new();
        for day in &days {
            let mut cells = Vec::new();
            for shift in SUB_COLUMN_SHIFT_ORDER {
                if visible_from.is_some_and(|since| *day < since) {
                    cells.push(SubCell { text: MARK_BEFORE_TRANSFER.into(), style: "", submission_id: None, title: "调拨前（未授权查看）" });
                    continue;
                }
                cells.push(subcell(item_id, &effective[&(*day, shift)], states[&(*day, shift)], ledger.record(device.id, *day, shift), &item_results));
            }
            day_cells.push(cells);
        }
        let name = definitions.get(&item_id).map(|d| d.1.clone()).or_else(|| record_names.get(&item_id).cloned()).unwrap_or_else(|| format!("点检项 {item_id}"));
        let part = definitions.get(&item_id).map(|d| d.2.clone()).unwrap_or_default();
        matrix_rows.push(MatrixRow { item_id, item_name: name, part, days: day_cells });
    }
    let modified_shift_count = days
        .iter()
        .flat_map(|d| SUB_COLUMN_SHIFT_ORDER.map(|s| (*d, s)))
        .filter(|(d, s)| ledger.record(device.id, *d, *s).is_some_and(|r| r.version_count > 1))
        .count();
    let mut notes = Vec::new();
    for (template_id, version) in &versions_used {
        let name = template_name(*template_id)?;
        notes.push(format!("{name} v{version}"));
    }
    Ok(Matrix {
        device: device.clone(),
        month_label: month.label(),
        month_file_label: month.file_label(),
        day_labels: days.iter().map(|d| d.format("%m-%d").to_string()).collect(),
        rows: matrix_rows,
        modified_shift_count,
        versions_note: if notes.is_empty() { "本月没有可用的模板版本（设备未绑定模板）".into() } else { format!("本月涉及模板版本：{}", notes.join("；")) },
    })
}

/// 一个子格的记号与样式（规则同 Python reporting._subcell）。
fn subcell(
    item_id: i64,
    effective: &BTreeSet<i64>,
    state: ShiftState,
    record: Option<&crate::ledger::ShiftRecord>,
    results: &HashMap<(i64, i64), String>,
) -> SubCell {
    if !effective.contains(&item_id) {
        return SubCell { text: MARK_NOT_IN_TEMPLATE.into(), style: "grey", submission_id: None, title: "当时无此项" };
    }
    if state.is_done() {
        if let Some(record) = record {
            if let Some(submission_id) = record.current_submission_id {
                let status = results.get(&(submission_id, item_id));
                let mut text = match status.map(String::as_str) {
                    Some("abnormal") => MARK_ABNORMAL.to_string(),
                    Some(_) => MARK_NORMAL.to_string(),
                    None => "?".to_string(),
                };
                let mut style = if status.map(String::as_str) == Some("abnormal") { "red" } else { "" };
                let modified = record.version_count > 1;
                if modified {
                    text.push_str(MARK_MODIFIED);
                    if style.is_empty() {
                        style = "yellow";
                    }
                }
                return SubCell { text, style, submission_id: Some(submission_id), title: if modified { "被修改过，点开看修改历史" } else { "" } };
            }
        }
    }
    if state == ShiftState::FerryFailed {
        return SubCell {
            text: MARK_FERRY_FAILED.into(),
            style: "yellow",
            submission_id: None,
            title: "摆渡失败待核（超期未收齐，数据补齐后自动改判）",
        };
    }
    let text = match state {
        ShiftState::ExemptDeclared => MARK_EXEMPT_DECLARED,
        ShiftState::ExemptBackfilled => MARK_EXEMPT_BACKFILLED,
        ShiftState::ExemptDeviceStatus => MARK_EXEMPT_STATUS,
        ShiftState::Missing => MARK_MISSING,
        ShiftState::NotRequired => MARK_NOT_REQUIRED,
        _ => MARK_NOT_YET,
    };
    SubCell { text: text.into(), style: if text == MARK_MISSING { "red" } else { "" }, submission_id: None, title: "" }
}

/// 矩阵导出为 Excel（每天 3 子列版式），返回 xlsx 字节。
pub fn matrix_xlsx(matrix: &Matrix) -> anyhow::Result<Vec<u8>> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name(&format!("点检月矩阵{}", matrix.month_file_label))?;
    write_matrix_sheet(sheet, matrix)?;
    Ok(workbook.save_to_buffer()?)
}

/// 把一台设备的矩阵写进一个工作表（矩阵导出与点检月汇总包共用同一版式，monthly_package 调用）。
pub fn write_matrix_sheet(sheet: &mut rust_xlsxwriter::Worksheet, matrix: &Matrix) -> anyhow::Result<()> {
    use rust_xlsxwriter::{Color, Format, FormatAlign};
    let bold = Format::new().set_bold();
    let center = Format::new().set_align(FormatAlign::Center);
    let red = Format::new().set_align(FormatAlign::Center).set_background_color(Color::RGB(0xFDECEA));
    let yellow = Format::new().set_align(FormatAlign::Center).set_background_color(Color::RGB(0xFFF8E1));
    let grey = Format::new().set_align(FormatAlign::Center).set_background_color(Color::RGB(0xE0E0E0));
    sheet.write_string_with_format(
        0,
        0,
        &format!("{} {} 点检月矩阵（{}）", matrix.device.code, matrix.device.name, matrix.month_label),
        &bold,
    )?;
    sheet.write_string(1, 0, MATRIX_LEGEND)?;
    sheet.write_string_with_format(2, 0, "点检项", &bold)?;
    for (index, label) in matrix.day_labels.iter().enumerate() {
        let column = 1 + (index * 3) as u16;
        sheet.merge_range(2, column, 2, column + 2, label, &center)?;
        for (offset, shift) in SUB_COLUMN_SHIFT_ORDER.iter().enumerate() {
            sheet.write_string_with_format(3, column + offset as u16, &shift.name()[..3], &center)?;
        }
    }
    for (row_index, row) in matrix.rows.iter().enumerate() {
        let excel_row = 4 + row_index as u32;
        sheet.write_string(excel_row, 0, &row.item_name)?;
        for (day_index, cells) in row.days.iter().enumerate() {
            for (offset, cell) in cells.iter().enumerate() {
                let format = match cell.style {
                    "red" => &red,
                    "yellow" => &yellow,
                    "grey" => &grey,
                    _ => &center,
                };
                sheet.write_string_with_format(excel_row, 1 + (day_index * 3 + offset) as u16, &cell.text, format)?;
            }
        }
    }
    sheet.write_string(5 + matrix.rows.len() as u32, 0, &matrix.versions_note)?;
    sheet.set_column_width(0, 22)?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 页面与只读 API 同源的取数函数（#5 第 1 条：API 没有另写的统计口径）。
// 「日/周/月报」页面、异常事件页与导出、只读 API 的报表/完成统计/异常清单都只调用下面这组函数，
// 范围过滤统一用 scope::Scope；三方比对测试（tests.rs）兜底：页面数字 = API 数字 = 直接计算。
// ---------------------------------------------------------------------------------------------

/// 范围内的在用设备（按编号排序）。
pub fn visible_devices(connection: &Connection, scope: &Scope) -> rusqlite::Result<Vec<Device>> {
    Ok(crate::devices::all_devices(connection)?.into_iter().filter(|d| d.retired_at.is_none() && scope.can_see(&d.division)).collect())
}

/// 范围内的事业部：限定范围 = 那几个事业部；全厂 = 在用设备里出现过的全部事业部。
pub fn visible_divisions(connection: &Connection, scope: &Scope) -> rusqlite::Result<Vec<String>> {
    if let Some(list) = &scope.divisions {
        return Ok(list.clone());
    }
    let mut statement = connection.prepare("SELECT DISTINCT division FROM devices WHERE retired_at IS NULL ORDER BY division")?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect()
}

/// 一段期间的报表（日报/周报/月报、任意期间完成统计共用）。
pub struct PeriodReport {
    /// 合计
    pub overall: CompletionTally,
    /// 按事业部：范围内每个事业部都列一行（没有已出结论的班次也列出，按时率为「—」）
    pub by_division: Vec<(String, CompletionTally)>,
    /// 按（事业部, 班组）：按固化归属汇总，只列范围内的事业部；没有班组的设备不进班组统计
    pub by_team: Vec<((String, String), CompletionTally)>,
    /// 逐台设备（顺序同传入的设备，即按编号）
    pub by_device: Vec<(Device, CompletionTally)>,
    /// 期内有逾期补填、漏检或事后补报的设备（按编号排序）
    pub problem_devices: Vec<(Device, CompletionTally)>,
}

/// 计算期间报表：底层是判定引擎的 ledger::tally_period（业务规格 第 7、10 条口径），本函数只做范围内的分组与排序。
/// devices 是要统计的设备（页面 = 范围内全部；API 可再按 division/team/device_id 参数筛，按设备当前归属挑设备，
/// 统计仍按每个班次结论生成时固化的归属汇总——#4 第 8 条）。
pub fn period_report(
    connection: &Connection,
    scope: &Scope,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
    now: &FactoryTime,
) -> rusqlite::Result<PeriodReport> {
    // 调拨进本范围的设备只算调拨日之后的班次（管理员授权了调拨前历史的不限；#4 第 8 条，同 Python build_period_report 的 visible_from）
    let visible_from = crate::pilot::visible_from_map(connection, scope, &devices)?;
    let tally = crate::ledger::tally_period_visible(connection, devices.clone(), first, last, now, &visible_from)?;
    Ok(group_period(scope, devices, tally, visible_divisions(connection, scope)?))
}

/// 期间报表的分组与排序（SQLite 版与 PostgreSQL 版共用）。
fn group_period(scope: &Scope, devices: Vec<Device>, tally: crate::ledger::PeriodTally, divisions: Vec<String>) -> PeriodReport {
    let mut by_division = Vec::new();
    for division in divisions {
        let found = tally.by_division.iter().find(|(name, _)| *name == division).map(|(_, t)| t.clone()).unwrap_or_default();
        by_division.push((division, found));
    }
    let by_team = tally.by_team.into_iter().filter(|((division, _), _)| scope.can_see(division)).collect();
    let by_device: Vec<(Device, CompletionTally)> =
        devices.into_iter().map(|d| { let t = tally.by_device.get(&d.id).cloned().unwrap_or_default(); (d, t) }).collect();
    let mut problem_devices: Vec<(Device, CompletionTally)> = by_device.iter().filter(|(_, t)| !t.details.is_empty()).cloned().collect();
    problem_devices.sort_by(|a, b| a.0.code.cmp(&b.0.code).then(a.0.id.cmp(&b.0.id)));
    PeriodReport { overall: tally.overall, by_division, by_team, by_device, problem_devices }
}

/// 异常事件清单的筛选条件（页面、导出、API 共用）。
#[derive(Debug, Clone, Default)]
pub struct EventFilter {
    /// 只要进行中的
    pub only_open: bool,
    /// 只要已关闭（恢复）的
    pub only_closed: bool,
    /// 只要某台设备
    pub device_id: Option<i64>,
    /// 与期间（含两端，厂区日期）有交集的事件
    pub period: Option<(NaiveDate, NaiveDate)>,
    /// 含误报作废的（页面默认含、标「误报作废」；API 与统计默认不含，#4 第 6 条①）
    pub include_voided: bool,
}

/// 异常事件清单的一行（业务规格 第 4 条：哪台、哪项、何时开始、持续多久；ERP 单号选填）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct EventRow {
    /// 事件编号
    pub id: i64,
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 开事件时固化的事业部
    pub division: String,
    /// 开事件时固化的班组
    pub team: String,
    /// 点检项
    pub item_name: String,
    /// 开始
    pub opened_at: String,
    /// 最近一次仍异常
    pub last_seen_at: String,
    /// 关闭时刻
    pub closed_at: Option<String>,
    /// 持续分钟数（按自然时间连续计算，进行中的算到现在）
    pub duration_minutes: i64,
    /// 持续时长文字
    pub duration_text: String,
    /// open / closed
    pub state: String,
    /// 状态说明（进行中 / 已关闭（方式）/ 误报作废 …）
    pub state_text: String,
    /// 关闭方式
    pub close_mode: String,
    /// '' / pending / voided
    pub void_state: String,
    /// ERP 维修单号
    pub erp_order: String,
    /// 开事件的那条记录（页面点开看）
    pub opened_submission_id: Option<i64>,
    /// 关闭说明
    pub close_note: String,
    /// 作废说明
    pub void_note: String,
}

/// 异常事件清单（重算撤销的留档不列）：进行中的排前面，再按开始时刻倒序。
pub fn event_rows(connection: &Connection, scope: &Scope, filter: &EventFilter, now: &FactoryTime) -> rusqlite::Result<Vec<EventRow>> {
    let (clause, mut parameters) = scope.sql("e.division");
    let mut sql = format!(
        "SELECT e.id, e.device_id, d.code, d.name, e.division, e.team, e.item_name, e.opened_at, e.last_seen_at, e.closed_at, \
         e.state, COALESCE(e.close_mode,''), e.void_state, e.erp_order, e.opened_submission_id, COALESCE(e.close_note,''), COALESCE(e.void_note,'') FROM abnormal_events e JOIN devices d ON d.id=e.device_id \
         WHERE e.state!='retracted'{clause}"
    );
    if filter.only_open {
        sql.push_str(" AND e.state='open'");
    }
    if filter.only_closed {
        sql.push_str(" AND e.state='closed'");
    }
    if !filter.include_voided {
        sql.push_str(" AND e.void_state!='voided'");
    }
    if let Some(device_id) = filter.device_id {
        sql.push_str(" AND e.device_id=?");
        parameters.push(SqlValue::Integer(device_id));
    }
    if let Some((first, last)) = filter.period {
        // 有交集：开始日 ≤ 期末，且（未关闭或关闭日 ≥ 期初）。时刻文本前 10 位就是厂区日期
        sql.push_str(" AND substr(e.opened_at,1,10)<=? AND (e.closed_at IS NULL OR substr(e.closed_at,1,10)>=?)");
        parameters.push(SqlValue::Text(last.to_string()));
        parameters.push(SqlValue::Text(first.to_string()));
    }
    sql.push_str(" ORDER BY (e.state='open') DESC, e.opened_at DESC, e.id DESC");
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map(rusqlite::params_from_iter(parameters.iter()), |row| {
        Ok(EventRaw {
            id: row.get(0)?,
            device_id: row.get(1)?,
            code: row.get(2)?,
            name: row.get(3)?,
            division: row.get(4)?,
            team: row.get(5)?,
            item_name: row.get(6)?,
            opened_at: row.get(7)?,
            last_seen_at: row.get(8)?,
            closed_at: row.get(9)?,
            state: row.get(10)?,
            close_mode: row.get(11)?,
            void_state: row.get(12)?,
            erp_order: row.get(13)?,
            opened_submission_id: row.get(14)?,
            close_note: row.get(15)?,
            void_note: row.get(16)?,
        })
    })?;
    rows.map(|raw| raw.map(|raw| raw.finish(now))).collect()
}

/// 事件清单的取数列（SELECT 列序同 event_rows 的语句）；SQLite 版与 PostgreSQL 版都先取成这个，再算时长与状态说明。
pub(crate) struct EventRaw {
    pub(crate) id: i64,
    pub(crate) device_id: i64,
    pub(crate) code: String,
    pub(crate) name: String,
    pub(crate) division: String,
    pub(crate) team: String,
    pub(crate) item_name: String,
    pub(crate) opened_at: String,
    pub(crate) last_seen_at: String,
    pub(crate) closed_at: Option<String>,
    pub(crate) state: String,
    pub(crate) close_mode: String,
    pub(crate) void_state: String,
    pub(crate) erp_order: String,
    pub(crate) opened_submission_id: Option<i64>,
    pub(crate) close_note: String,
    pub(crate) void_note: String,
}

impl EventRaw {
    /// 算持续时长与状态说明，成为清单的一行。
    pub(crate) fn finish(self, now: &FactoryTime) -> EventRow {
        let start = parse_moment(&self.opened_at);
        let end = self.closed_at.as_deref().and_then(parse_moment).unwrap_or(*now);
        let minutes = start.map(|s| (end - s).num_minutes()).unwrap_or(0).max(0);
        // 持续时长：开启到关闭（进行中的算到现在）；同日修好改回正常，事件不消失、时长照算（第 4 条）
        let state_text = match (self.void_state.as_str(), self.state.as_str()) {
            ("voided", _) => "误报作废".to_string(),
            ("pending", "open") => "进行中（待确认作废）".to_string(),
            (_, "open") => "进行中".to_string(),
            _ => format!("已关闭（{}）", self.close_mode),
        };
        EventRow {
            id: self.id,
            device_id: self.device_id,
            code: self.code,
            name: self.name,
            division: self.division,
            team: self.team,
            item_name: self.item_name,
            opened_at: self.opened_at,
            last_seen_at: self.last_seen_at,
            closed_at: self.closed_at,
            duration_minutes: minutes,
            duration_text: crate::events::format_duration(minutes),
            state: self.state,
            state_text,
            close_mode: self.close_mode,
            void_state: self.void_state,
            erp_order: self.erp_order,
            opened_submission_id: self.opened_submission_id,
            close_note: self.close_note,
            void_note: self.void_note,
        }
    }
}

/// 事件持续期间的免检班次数（API 字段 exempt_shifts：只单列，不从时长里扣除，第 4 条按自然时间连续计算）。
pub fn event_exempt_shift_count(connection: &Connection, event: &EventRow, now: &FactoryTime) -> rusqlite::Result<i64> {
    let Some(device) = crate::devices::get_device(connection, event.device_id)? else { return Ok(0) };
    let Some(first) = parse_moment(&event.opened_at).map(|m| m.date_naive()) else { return Ok(0) };
    let last = event.closed_at.as_deref().and_then(parse_moment).unwrap_or(*now).date_naive();
    let ledger = ShiftLedger::load(connection, vec![device.clone()], first, last)?;
    Ok(count_exempt_shifts(&ledger, &device, first, last, now))
}

/// 期间内免检班次数（SQLite 版与 PostgreSQL 版共用）。
fn count_exempt_shifts(ledger: &ShiftLedger, device: &Device, first: NaiveDate, last: NaiveDate, now: &FactoryTime) -> i64 {
    let mut count = 0;
    for day in ei_core::calendar::days_between(first, last) {
        for shift in ei_core::calendar::SHIFTS_IN_ORDER {
            if matches!(ledger.state(device, day, shift, now), ShiftState::ExemptDeclared | ShiftState::ExemptBackfilled | ShiftState::ExemptDeviceStatus) {
                count += 1;
            }
        }
    }
    count
}

/// 报表期间：（首日, 末日, 标题）。日报 = 当天；周报 = 自然周；月报 = 点检月（业务规格 第 10 条）。
pub fn report_period(mode: &str, anchor: NaiveDate) -> (NaiveDate, NaiveDate, String) {
    match mode {
        "week" => {
            let (monday, sunday) = natural_week_of(anchor);
            (monday, sunday, format!("周报（自然周 {monday} ~ {sunday}，周日收口）"))
        }
        "month" => {
            let month = inspection_month_of(anchor);
            (month.first_day, month.last_day, format!("月报（点检月 {}）", month.label()))
        }
        _ => (anchor, anchor, format!("日报（{anchor}）")),
    }
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
