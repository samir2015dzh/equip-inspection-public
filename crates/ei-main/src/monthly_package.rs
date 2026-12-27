//! 点检月封账、期后调整、期后修订单与点检月汇总包（主系统，内网；业务规格 第 7、10 条，#4 第 5 条，#15；#20 三期第 3 块）。
//!
//! 在双端架构里的位置：主系统后台进程（worker/pg.rs 的汇总包线程）在下一点检月 21 日 06:00（钟点可配 MONTHLY_PACKAGE_HOUR）
//! 自动生成上一点检月的全套汇总包并视为封账；网页「点检月汇总包」页（web/pages_monthly.rs）列出各月各版本、手动补出、下载。
//! 汇总包文件存在数据目录下的 monthly/（备份纳入 backup::file_trees，恢复时与主库一起回到备份点）。
//!
//! 封账之后：
//!   - 原记录不许再直接编辑：后台更正被拒绝，只能由设备部门/管理员提交「期后修订单」（本文件 submit_post_close_revision）；
//!   - 事后补报截止（补报截止为该点检月封账前，不许跨月补报洗掉上月漏检）；
//!   - 不许静默改写已归档汇总：封账后才到的数据（摆渡晚到）、期后修订都记一条「期后调整说明」并把该月汇总包标为待出修订版；
//!     后台据此生成修订版 v2、v3…（旧版文件保留，不覆盖），说明页列出计入本版的每一件事。
//! 「封账」的判定只看时刻（封账时刻已过即锁定），不依赖汇总包是否真的生成成功：后台停机没出包，过了 21 日 06:00 记录照样锁定，
//! 开机后补出的仍是封账版 v1。
//!
//! 封账版 v1 等摆渡数据到齐再出（#24，#4 第 5 条①「摆渡宽限以数据导入完成为准」）：只看收件箱空不够——人工摆渡（如每天一次）时，
//! 21 日 06:00 上一点检月最后一天的班次可能还处在「待摆渡确认」（统计不计），照出 v1 漏检数就偏少。所以 v1 出包前要过
//! `month_settlement` 的四道检查：①收件箱与导入队列没有待导入的包；②收到过心跳的，摆渡水位线不早于本点检月最后一班的漏检冻结时点
//! （20 日中班下班 + 迟交护栏，`month_last_freeze_at`）；③本月里没有「中断过、恢复后还没补判」的摆渡链路中断；④冻结回看窗口内
//! 没有「判漏检但还没冻结结论」的班次（漏检冻结已追上）。从没收到过心跳（没有水位线可看）的维持原口径，只要①④，并在月统计页写明。
//! 等的期间记录照样按时刻锁定，汇总包页显示在等什么。
//! 封账后才冻结出的漏检（摆渡晚到、断流补判）由 ledger::freeze_missed_shifts_since 记期后调整（`ADJUSTMENT_LATE_MISSED`），出修订版。
//!
//! 汇总包内容（业务规格 第 7 条「矩阵 + 统计 + 异常清单」）：
//!   月统计（各事业部/班组的按时率、逾期、漏检、免检，及有逾期/漏检/事后补报的设备明细）+ 异常事件清单 + 每台设备一页点检月矩阵
//!   （早/中/晚三子列、按点检月点检项并集、读记录固化的判定不重算）；修订版另在最前加「期后调整说明」页。
//!   统计、异常清单、矩阵的取数一律调 ledger::tally_period、reporting::event_rows、reporting::build_matrix（与页面、只读 API 同源）。
//!
//! 写锁口径（#15，源自 #13 并发普查第 1 条）：生成分两段——
//!   ① 只读段 `pg::prepare_package`：一个只读事务里读期后调整与业务数据，提交后生成工作簿、写 .part 文件，全程不执行任何写语句、不占写锁；
//!   ② 写库段 `pg::commit_package`：文件写完之后才开写事务，判重 → 期后调整计入本版、登记版本、审计 → 提交 → .part 改名为正式文件，
//!      写事务只占毫秒级，与设备数无关。
//!   只把说明页实际列出的调整计入本版；生成期间新到的调整保持未计入、stale 仍为 1，由后台下一次检查出下一版。
//!   只读段存盘失败一条写语句都不执行，.part 残件当场删掉；同月并发生成同一版本时，后提交的一方判重后放弃并删掉自己的文件，不出重复版本。
//!   （写库段是先提交登记、后改名：改名失败时库里已登记、.part 留着、报错写明位置。已删除的旧 SQLite 版是先改名、后提交，
//!   改名失败不写库、删 .part；两种做法哪个算数待项目方定，见工单 #74 交付说明。）

use crate::MainConfig;
use crate::store::random_hex;
use chrono::{NaiveDate, NaiveTime};
use ei_core::calendar::{
    FactoryTime, InspectionMonth, SHIFTS_IN_ORDER, at, inspection_month_of, parse_date, parse_moment, shift_times,
};
use ei_core::item_rules::Status;
use std::path::PathBuf;
use std::time::Duration;

/// 汇总包目录（数据目录下）。
pub const MONTHLY_DIR: &str = "monthly";
/// 后台检查「要不要生成汇总包」的间隔（10 分钟）：
/// 21 日 06:00 封账后最晚 10 分钟内出封账版 v1；期后调整后最晚 10 分钟内出修订版。
pub const MONTHLY_CHECK_INTERVAL: Duration = Duration::from_secs(600);
/// 后台自动生成封账版时记的操作人。
pub const ACTOR_AUTO_SEAL: &str = "系统自动（21日封账）";
/// 后台自动生成修订版时记的操作人。
pub const ACTOR_AUTO_REVISION: &str = "系统自动（期后调整出修订版）";
/// 期后修订生成的新版本的来源（submissions.source；ledger 与 events 把非「采集端」来源当更正版处理，不参与班次时效）。
pub const SOURCE_POST_CLOSE_REVISION: &str = crate::corrections::KIND_POST_CLOSE_REVISION;
/// 期后修订单记的期后调整种类。
pub const ADJUSTMENT_REVISION: &str = "期后修订单";
/// 封账后才冻结出漏检记的期后调整种类（#24：摆渡数据晚到、断流恢复后补判，冻结发生在封账时刻之后）。
pub const ADJUSTMENT_LATE_MISSED: &str = "封账后判出的漏检";
/// 漏检冻结记期后调整时的操作人。
pub const ACTOR_FREEZE: &str = "系统定时判定（漏检冻结）";
/// Excel 工作表名最长 31 个字符（Excel 自身限制）。
const SHEET_NAME_MAX_CHARS: usize = 31;
/// 修订原因的保存长度上限（单项实测值/说明的上限在 corrections.rs）。
const EDIT_REASON_MAX_CHARS: usize = 300;
/// 异常事件清单工作表表头。
pub const ABNORMAL_SHEET_HEADERS: [&str; 12] = [
    "设备编号",
    "设备名称",
    "事业部（开事件时）",
    "异常项",
    "开始时间",
    "最近一次见到异常",
    "恢复时间",
    "持续时长（自然时间）",
    "期间免检班次数",
    "状态",
    "关闭方式",
    "ERP维修单号",
];

/// 汇总包生成（即封账）的钟点：下一点检月首日（21 日）几点，默认 6（业务规格 第 7 条「21 日 06:00」）。
pub fn package_hour() -> u32 {
    std::env::var("MONTHLY_PACKAGE_HOUR").ok().and_then(|v| v.trim().parse().ok()).filter(|h: &u32| *h < 24).unwrap_or(6)
}

/// 点检月的封账时刻：该点检月末日（20 日）次日的生成钟点。
pub fn month_sealed_at(month: &InspectionMonth) -> FactoryTime {
    let next_day = month.last_day.succ_opt().expect("合法日期");
    at(next_day, NaiveTime::from_hms_opt(package_hour(), 0, 0).expect("合法钟点"))
}

/// 点检月最后一班的漏检冻结时点（#24）：末日（20 日）各班「下班 + 迟交护栏」里最晚的一个
/// （默认是 20 日中班 24:00 下班 + 2 小时 = 21 日 02:00，早于 06:00 的封账时刻）。摆渡水位线到了这个时点，
/// 本月所有班次都已过了「待摆渡确认」，漏检数才是全的。
pub fn month_last_freeze_at(month: &InspectionMonth) -> FactoryTime {
    SHIFTS_IN_ORDER.iter().map(|shift| shift_times(month.last_day, *shift).missing_frozen_at()).max().expect("一天有三个班")
}

/// day 所在点检月在 now 时是否已封账。
pub fn is_month_sealed(day: NaiveDate, now: &FactoryTime) -> bool {
    *now >= month_sealed_at(&inspection_month_of(day))
}

/// day 所在点检月已封账就返回给操作人看的说明（Err）；未封账返回 Ok。`what` 如「直接修改」「事后补报」。
pub fn ensure_month_open(day: NaiveDate, now: &FactoryTime, what: &str) -> Result<(), String> {
    if !is_month_sealed(day, now) {
        return Ok(());
    }
    let month = inspection_month_of(day);
    Err(format!(
        "点检月 {} 已于 {} 封账，原记录锁定，不能{what}；如确需修改，请由设备部门/管理员提交「期后修订单」",
        month.label(),
        month_sealed_at(&month).format("%Y-%m-%d %H:%M")
    ))
}

// ---------------------------------------------------------------------------------------------
// 点检月与文件名
// ---------------------------------------------------------------------------------------------

/// 汇总包目录。
pub fn monthly_dir(config: &MainConfig) -> PathBuf {
    config.data_dir.join(MONTHLY_DIR)
}

/// day 所在点检月的上一个点检月（21 日封账时要出包的那个月）。
pub fn previous_inspection_month(day: NaiveDate) -> InspectionMonth {
    let first = inspection_month_of(day).first_day;
    inspection_month_of(first.pred_opt().expect("合法日期"))
}

/// 由区间文字（month_label）还原点检月。
pub fn month_of_label(label: &str) -> Option<InspectionMonth> {
    let (first, _) = label.split_once(" ~ ")?;
    Some(inspection_month_of(parse_date(first)?))
}

/// 汇总包文件名：点检月汇总_2026-11（1021-1120）.xlsx，修订版加「_修订版v2」。
pub fn monthly_package_filename(month: &InspectionMonth, version: i64) -> String {
    let suffix = if version == 1 { String::new() } else { format!("_修订版v{version}") };
    format!("点检月汇总_{}（{}-{}）{suffix}.xlsx", month.file_label(), month.first_day.format("%m%d"), month.last_day.format("%m%d"))
}

// ---------------------------------------------------------------------------------------------
// 工作簿内容
// ---------------------------------------------------------------------------------------------

/// 一条期后调整说明。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Adjustment {
    /// 编号
    pub id: i64,
    /// 种类（封账后到达的点检记录 / 期后修订单 …）
    pub kind: String,
    /// 说明
    pub detail: String,
    /// 操作人
    pub actor: String,
    /// 时刻
    pub created_at: String,
    /// 首次计入的修订版本；为空 = 还没计入
    pub package_version: Option<i64>,
}

/// 工作表单元格：文字或整数（统计数字写成数字格，Excel 里可直接求和）。
enum Cell {
    Text(String),
    Number(i64),
}

fn text(value: impl Into<String>) -> Cell {
    Cell::Text(value.into())
}

fn write_row(sheet: &mut rust_xlsxwriter::Worksheet, row: u32, cells: &[Cell]) -> anyhow::Result<()> {
    for (column, cell) in cells.iter().enumerate() {
        match cell {
            Cell::Text(value) => sheet.write_string(row, column as u16, value)?,
            Cell::Number(value) => sheet.write_number(row, column as u16, *value as f64)?,
        };
    }
    Ok(())
}

/// 时刻文本取前 16 位（到分钟）。
fn minutes(text: &str) -> String {
    text.chars().take(16).collect()
}

/// 工作表名：去掉 Excel 不许的字符、截到 31 字；与已用的重名时（报废设备编号可被新设备复用）加「(2)」区分。
pub(crate) fn unique_sheet_name(wanted: &str, used: &mut Vec<String>) -> String {
    let cleaned: String = wanted.chars().map(|c| if "[]:*?/\\".contains(c) { '-' } else { c }).collect();
    let cleaned = cleaned.trim_matches('\'').trim().to_string();
    let base = if cleaned.is_empty() { "设备".to_string() } else { cleaned };
    let mut counter = 1;
    loop {
        let suffix = if counter == 1 { String::new() } else { format!("({counter})") };
        let keep = SHEET_NAME_MAX_CHARS - suffix.chars().count();
        let candidate = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
        if !used.iter().any(|u| u.to_lowercase() == candidate.to_lowercase()) {
            used.push(candidate.clone());
            return candidate;
        }
        counter += 1;
    }
}

/// 月统计页：各事业部、各班组的按时率/逾期/漏检/免检，以及有逾期、漏检或事后补报的设备明细（业务规格 第 7、9、10 条）。
/// 数字来自 ledger::tally_period（日/周/月报页面与只读 API 同一个统计函数）；事业部/班组按每个班次结论生成时固化的归属汇总。
/// tally 由调用方按全部设备、整个点检月算好（`ledger::pg::tally_period`）。
fn write_statistics_sheet(
    workbook: &mut rust_xlsxwriter::Workbook,
    tally: &crate::ledger::PeriodTally,
    devices: &[crate::devices::Device],
    month: &InspectionMonth,
    now: &FactoryTime,
    ferry_note: &str,
) -> anyhow::Result<()> {
    let sheet = workbook.add_worksheet();
    sheet.set_name("月统计")?;
    let mut row = 0u32;
    let mut line = |sheet: &mut rust_xlsxwriter::Worksheet, cells: Vec<Cell>| -> anyhow::Result<()> {
        write_row(sheet, row, &cells)?;
        row += 1;
        Ok(())
    };
    line(sheet, vec![text(format!("点检月 {} 完成情况统计（生成于 {}）", month.label(), now.format("%Y-%m-%d %H:%M")))])?;
    line(sheet, vec![text("按时率 = 按时 ÷（按时 + 逾期补填 + 漏检）；按时含提前填写；免检班次不计入；事业部/班组按每个班次结论生成时固化的归属汇总")])?;
    line(sheet, vec![text(ferry_note)])?; // 摆渡数据到齐情况（#24），见 ferry_note
    line(sheet, vec![])?;
    let headers = ["按时", "其中提前填写", "逾期补填", "漏检", "摆渡失败待核", "免检（当班申报）", "免检（事后补报）", "免检（设备状态）", "按时率"];
    let numbers = |t: &crate::ledger::CompletionTally| -> Vec<Cell> {
        vec![
            Cell::Number(t.on_time),
            Cell::Number(t.early),
            Cell::Number(t.late),
            Cell::Number(t.missing),
            Cell::Number(t.ferry_failed),
            Cell::Number(t.exempt_declared),
            Cell::Number(t.exempt_backfilled),
            Cell::Number(t.exempt_device_status),
            text(t.on_time_rate_text()),
        ]
    };
    line(sheet, std::iter::once(text("事业部")).chain(headers.iter().map(|h| text(*h))).collect())?;
    for (division, t) in &tally.by_division {
        line(sheet, std::iter::once(text(division.clone())).chain(numbers(t)).collect())?;
    }
    line(sheet, std::iter::once(text("全部")).chain(numbers(&tally.overall)).collect())?;
    line(sheet, vec![])?;
    line(sheet, [text("事业部"), text("班组")].into_iter().chain(headers.iter().map(|h| text(*h))).collect())?;
    let mut teams = tally.by_team.clone();
    teams.sort_by(|a, b| a.0.cmp(&b.0));
    for ((division, team), t) in &teams {
        line(sheet, [text(division.clone()), text(team.clone())].into_iter().chain(numbers(t)).collect())?;
    }
    line(sheet, vec![])?;
    line(sheet, ["有逾期/漏检/摆渡失败待核/事后补报的设备", "事业部", "逾期补填次数", "漏检次数", "摆渡失败待核次数", "事后补报次数", "明细"].iter().map(|h| text(*h)).collect())?;
    for device in devices {
        let Some(t) = tally.by_device.get(&device.id) else { continue };
        if t.late == 0 && t.missing == 0 && t.ferry_failed == 0 && t.exempt_backfilled == 0 {
            continue;
        }
        let detail: Vec<String> = t.details.iter().map(|d| format!("{} {} {}", d.biz_date, d.shift_name, d.state_label)).collect();
        line(
            sheet,
            vec![
                text(format!("{} {}", device.code, device.name)),
                text(device.division.clone()),
                Cell::Number(t.late),
                Cell::Number(t.missing),
                Cell::Number(t.ferry_failed),
                Cell::Number(t.exempt_backfilled),
                text(detail.join("；")),
            ],
        )?;
    }
    sheet.set_column_width(0, 26)?;
    sheet.set_column_width(4, 60)?;
    Ok(())
}

/// 异常事件清单页的取数口径：与该点检月有交集的异常事件（误报作废的不计入），全厂范围；取数调 reporting::event_rows
/// （异常事件页、只读 API 同源）。
fn abnormal_filter(month: &InspectionMonth) -> crate::reporting::EventFilter {
    crate::reporting::EventFilter { period: Some((month.first_day, month.last_day)), include_voided: false, ..Default::default() }
}

/// 异常事件清单工作表的写法段（不碰库）：每行（事件, 期间免检班次数）。
pub(crate) fn write_abnormal_rows(workbook: &mut rust_xlsxwriter::Workbook, rows: &[(crate::reporting::EventRow, i64)]) -> anyhow::Result<()> {
    let sheet = workbook.add_worksheet();
    sheet.set_name("异常事件清单")?;
    write_row(sheet, 0, &ABNORMAL_SHEET_HEADERS.iter().map(|h| text(*h)).collect::<Vec<_>>())?;
    let mut line = 1u32;
    // 期间免检班次数只单列供参考，不从持续时长里扣除（业务规格 第 4 条：按自然时间连续计算）
    for (event, exempt) in rows {
        let exempt = *exempt;
        write_row(
            sheet,
            line,
            &[
                text(event.code.clone()),
                text(event.name.clone()),
                text(event.division.clone()),
                text(event.item_name.clone()),
                text(minutes(&event.opened_at)),
                text(minutes(&event.last_seen_at)),
                text(minutes(event.closed_at.as_deref().unwrap_or_default())),
                text(event.duration_text.clone()),
                Cell::Number(exempt),
                text(event.state_text.clone()),
                text(event.close_mode.clone()),
                text(event.erp_order.clone()),
            ],
        )?;
        line += 1;
    }
    write_row(
        sheet,
        line + 1,
        &[text("持续时长按自然时间连续计算（首次异常提交 → 恢复正常/人工关闭），期间免检班次不扣除，只单列供参考；误报作废的事件不计入本清单。")],
    )?;
    Ok(())
}

/// 修订版的「期后调整说明」页：列出封账后影响本点检月、计入本版的每一件事（#4 第 5 条③）。
fn write_adjustment_sheet(workbook: &mut rust_xlsxwriter::Workbook, adjustments: &[Adjustment], version: i64) -> anyhow::Result<()> {
    let sheet = workbook.add_worksheet();
    sheet.set_name("期后调整说明")?;
    sheet.write_string_with_format(
        0,
        0,
        format!("修订版 v{version}：以下为封账后发生、已计入本版的调整（封账版及此前修订版文件保留不改）"),
        &rust_xlsxwriter::Format::new().set_bold(),
    )?;
    write_row(sheet, 1, &["时间", "类型", "说明", "操作人", "首次计入版本"].iter().map(|h| text(*h)).collect::<Vec<_>>())?;
    for (index, adjustment) in adjustments.iter().enumerate() {
        write_row(
            sheet,
            2 + index as u32,
            &[
                text(minutes(&adjustment.created_at).replace('T', " ")),
                text(adjustment.kind.clone()),
                text(adjustment.detail.clone()),
                text(adjustment.actor.clone()),
                text(format!("v{}", adjustment.package_version.unwrap_or(version))),
            ],
        )?;
    }
    sheet.set_column_width(2, 80)?;
    Ok(())
}

/// 一版汇总包的全部取数结果（两种库各自取数，写工作簿共用 [`assemble_workbook`]）。
pub(crate) struct PackageData {
    /// 全部设备档案（含已停用的），已按 [`sort_package_devices`] 排好
    pub(crate) devices: Vec<crate::devices::Device>,
    /// 全部设备、整个点检月的完成情况统计
    pub(crate) tally: crate::ledger::PeriodTally,
    /// 异常事件清单（[`abnormal_filter`] 口径）与每条的期间免检班次数
    pub(crate) events: Vec<(crate::reporting::EventRow, i64)>,
    /// 每台设备一页矩阵（与 devices 一一对应、同序）
    pub(crate) matrices: Vec<crate::reporting::Matrix>,
}

/// 汇总包里设备的顺序：设备取全部档案（含已停用的：停用前的点检照样归档），按事业部、编号排序。
pub(crate) fn sort_package_devices(devices: &mut [crate::devices::Device]) {
    devices.sort_by(|a, b| (&a.division, &a.code, a.id).cmp(&(&b.division, &b.code, b.id)));
}

/// 由取好的数写工作簿（不碰库）。
pub(crate) fn assemble_workbook(
    month: &InspectionMonth,
    now: &FactoryTime,
    revision: Option<(i64, &[Adjustment])>,
    ferry_note: &str,
    data: &PackageData,
) -> anyhow::Result<rust_xlsxwriter::Workbook> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    if let Some((version, adjustments)) = revision {
        write_adjustment_sheet(&mut workbook, adjustments, version)?;
    }
    write_statistics_sheet(&mut workbook, &data.tally, &data.devices, month, now, ferry_note)?;
    write_abnormal_rows(&mut workbook, &data.events)?;
    let mut used = vec!["期后调整说明".to_string(), "月统计".to_string(), "异常事件清单".to_string()];
    for (device, matrix) in data.devices.iter().zip(&data.matrices) {
        let sheet = workbook.add_worksheet();
        sheet.set_name(unique_sheet_name(&format!("{} {}", device.code, device.name), &mut used))?;
        crate::reporting::write_matrix_sheet(sheet, matrix)?;
    }
    Ok(workbook)
}

// ---------------------------------------------------------------------------------------------
// 生成：只读段 + 写库段（#15）
// ---------------------------------------------------------------------------------------------

/// 只读段的产物：已写好的 .part 文件与本版要登记的内容，交给 commit_package。
#[derive(Debug)]
pub struct PreparedPackage {
    /// 点检月
    pub month: InspectionMonth,
    /// 本次生成的版本号（1 封账版，≥2 修订版）
    pub version: i64,
    /// 正式文件名
    pub filename: String,
    /// 已写完的临时文件（同目录，改名即生效）
    pub part_path: PathBuf,
    /// 本版要计入的期后调整（只含此前未计入的）：修订版 = 说明页实际列出的；封账版 v1 = 快照时已到、v1 数据已含的（#24）
    pub listed_adjustment_ids: Vec<i64>,
}

/// 修订版说明页列出的调整：只列 v1 之后的（计入 v1 的那些，v1 本身就含）。
pub(crate) fn sheet_adjustments(adjustments: &[Adjustment]) -> Vec<Adjustment> {
    adjustments.iter().filter(|a| a.package_version != Some(1)).cloned().collect()
}

/// 本版要计入的期后调整：快照时已有、此前还没计入任何一版的。
pub(crate) fn unlisted_ids(adjustments: &[Adjustment]) -> Vec<i64> {
    adjustments.iter().filter(|a| a.package_version.is_none()).map(|a| a.id).collect()
}

/// 把工作簿写成汇总包目录下的临时文件（.part），返回（正式文件名, 临时文件路径）。失败时不留残件。
pub(crate) fn save_part(
    config: &MainConfig,
    month: &InspectionMonth,
    version: i64,
    workbook: &mut rust_xlsxwriter::Workbook,
) -> anyhow::Result<(String, PathBuf)> {
    let filename = monthly_package_filename(month, version);
    let directory = monthly_dir(config);
    std::fs::create_dir_all(&directory)?;
    // 临时文件名带随机段：同月两处同时生成时各写各的，不会互相覆盖半截文件
    let part_path = directory.join(format!("{filename}.{}.part", random_hex(4)));
    if let Err(error) = workbook.save(&part_path) {
        let _ = std::fs::remove_file(&part_path);
        return Err(anyhow::anyhow!("汇总包存盘失败：{error}"));
    }
    // 登记之前先落盘：登记提交后断电，库里有这一版，盘上也得有这份文件
    std::fs::File::open(&part_path).and_then(|file| file.sync_all()).and_then(|()| crate::durable_fs::sync_dir(&directory))?;
    Ok((filename, part_path))
}

/// 汇总包版本登记里的说明（封账版 / 修订版）。
pub(crate) fn version_note(version: i64) -> &'static str {
    if version == 1 { "封账版" } else { "修订版（含期后调整说明）" }
}

/// 封账版 v1 能不能出（#24）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// 摆渡数据已到齐（或从没收到过心跳、按原口径），可以出 v1
    Ready,
    /// 还在等：原因直接展示在汇总包页与手动补出的提示里
    Waiting(String),
}

/// 第①道没过时的说明。
pub(crate) const WAITING_IMPORTS: &str = "摆渡收件箱或导入队列里还有包没导入完";

/// 第②道（不碰库，两种库共用）：水位线——心跳报「最早一条还没封包的记录的收到时刻」（#8 第 4 条），它不早于最后一班的冻结时点，
/// 本月数据就都已送出并导入。没过返回等待说明；从没收到过心跳（None）不查这一道。
pub(crate) fn watermark_wait(watermark: Option<FactoryTime>, month: &InspectionMonth) -> Option<String> {
    let last_freeze = month_last_freeze_at(month);
    let watermark = watermark?;
    (watermark < last_freeze).then(|| {
        format!(
            "摆渡数据还没到齐：水位线 {}，要到本点检月最后一班的漏检冻结时点 {} 才出封账版",
            watermark.format("%m-%d %H:%M"),
            last_freeze.format("%m-%d %H:%M")
        )
    })
}

/// 第③道（不碰库，两种库共用）：pending_downs = 还没补判的中断的断流开始时刻（按编号顺序）；
/// 有在本月最后一班冻结时点之前断流的，返回等待说明。
pub(crate) fn outage_wait(pending_downs: &[String], month: &InspectionMonth) -> Option<String> {
    let last_freeze = month_last_freeze_at(month);
    let down_since = pending_downs.iter().find(|text| parse_moment(text).is_some_and(|since| since < last_freeze))?;
    Some(format!("摆渡链路自 {} 起中断过，恢复后的漏检补判还没做完（积压导入完后自动补判）", minutes(down_since).replace('T', " ")))
}

/// 第④道查的起始日：冻结回看窗口内（更早的已过窗口、后台不会再冻）——这样 v1 数到的漏检都有冻结记录，之后冻结的才是真正
/// 封账后判出的（记期后调整、出修订版，不会把 v1 已数过的再出一版）。查到点检月末日为止。
pub(crate) fn settlement_freeze_first_day(month: &InspectionMonth, now: &FactoryTime) -> NaiveDate {
    month.first_day.max(now.date_naive() - chrono::Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS))
}

/// 第④道的结论：还有判了漏检、没冻结结论的班次就返回等待说明。
pub(crate) fn unfrozen_wait(unfrozen: usize) -> Option<String> {
    (unfrozen > 0).then(|| format!("还有 {unfrozen} 个班次判了漏检、还没冻结结论（后台定时线程随后补上）"))
}

/// ferry_note 的换算段（不碰库，两种库共用）：watermark = 出这一版时的摆渡水位线（从没收到过心跳为 None）。
pub(crate) fn ferry_note_of(watermark: Option<FactoryTime>, month: &InspectionMonth) -> String {
    let last_freeze = month_last_freeze_at(month);
    let last_text = last_freeze.format("%Y-%m-%d %H:%M");
    match watermark {
        None => format!(
            "摆渡数据：系统从没收到过采集端心跳，无法凭水位线确认本点检月数据已全部到齐（最后一班冻结时点 {last_text}）；本版按出包时已导入完的数据统计"
        ),
        Some(watermark) if watermark >= last_freeze => {
            format!("摆渡数据已到齐：出本版时摆渡水位线 {}，不早于本点检月最后一班的漏检冻结时点 {last_text}", watermark.format("%Y-%m-%d %H:%M"))
        }
        Some(watermark) => format!(
            "注意：出本版时摆渡数据尚未到齐（水位线 {} 早于本点检月最后一班的漏检冻结时点 {last_text}），之后到达的数据与判出的漏检出修订版",
            watermark.format("%Y-%m-%d %H:%M")
        ),
    }
}

// ---------------------------------------------------------------------------------------------
// 期后修订单（#4 第 2 条⑥：封账后改记录的唯一通道）
// ---------------------------------------------------------------------------------------------

/// 一项要改成的结果（表单 status_/value_/note_<点检项编号>）。
#[derive(Debug, Clone)]
pub struct WantedItem {
    /// 正常/异常
    pub status: Status,
    /// 实测值/记录
    pub value: String,
    /// 说明
    pub note: String,
}

fn clip(text: &str, limit: usize) -> String {
    text.trim().chars().take(limit).collect()
}

/// PostgreSQL 版（#42）：期后调整登记、汇总包取数与出包（只读快照 + 短写事务、版本号条件更新）、
/// 封账版 v1 的四道检查、自动出包、期后修订单（生成修订版本共用 `corrections::pg::apply_correction`）。
/// 封账判定、文件名、工作簿写法、检查结论与上面共用（上面抽出的纯函数）。
pub mod pg;
