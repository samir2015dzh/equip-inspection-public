//! 点检月封账、期后调整、期后修订单与点检月汇总包（主系统，内网；业务规格 第 7、10 条，#4 第 5 条，#15；#20 三期第 3 块）。
//!
//! 在双端架构里的位置：主系统后台进程（worker.rs 定时线程）在下一点检月 21 日 06:00（钟点可配 MONTHLY_PACKAGE_HOUR）
//! 自动生成上一点检月的全套汇总包并视为封账；网页「点检月汇总包」页（web/pages_monthly.rs）列出各月各版本、手动补出、下载。
//! 汇总包文件存在数据目录下的 monthly/（备份纳入 backup::file_trees，恢复时与主库一起回到备份点）。
//!
//! 封账之后（与 Python main/month_closing.py 同口径）：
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
//! 汇总包内容（业务规格 第 7 条「矩阵 + 统计 + 异常清单」，与 Python main/reporting.py build_monthly_package_workbook 同口径）：
//!   月统计（各事业部/班组的按时率、逾期、漏检、免检，及有逾期/漏检/事后补报的设备明细）+ 异常事件清单 + 每台设备一页点检月矩阵
//!   （早/中/晚三子列、按点检月点检项并集、读记录固化的判定不重算）；修订版另在最前加「期后调整说明」页。
//!   统计、异常清单、矩阵的取数一律调 ledger::tally_period、reporting::event_rows、reporting::build_matrix（与页面、只读 API 同源）。
//!
//! 写锁口径（#15，源自 #13 并发普查第 1 条）：生成分两段——
//!   ① 只读段 `prepare_package`：一个读事务里读期后调整与业务数据、生成工作簿、写 .part 文件，全程不执行任何写语句、不占写锁；
//!   ② 写库段 `commit_package`：文件写完之后才拿写锁（BEGIN IMMEDIATE），判重 → .part 原子改名为正式文件 → 期后调整计入本版、
//!      登记版本、审计 → 提交，写锁只占毫秒级，与设备数无关。
//!   只把说明页实际列出的调整计入本版；生成期间新到的调整保持未计入、stale 仍为 1，由后台下一次检查出下一版。
//!   存盘失败一条写语句都不执行，.part 残件当场删掉；同月并发生成同一版本时，后提交的一方判重后放弃并删掉自己的文件，不出重复版本。

use crate::MainConfig;
use crate::store::{audit, random_hex};
use chrono::{NaiveDate, NaiveTime};
use ei_core::calendar::{
    FactoryTime, InspectionMonth, SHIFTS_IN_ORDER, at, factory_now, inspection_month_of, moment_text, parse_date, parse_moment, shift_times,
};
use ei_core::item_rules::Status;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

/// 汇总包目录（数据目录下）。
pub const MONTHLY_DIR: &str = "monthly";
/// 后台检查「要不要生成汇总包」的间隔（与 Python main/worker.py MONTHLY_CHECK_SECONDS 同为 10 分钟）：
/// 21 日 06:00 封账后最晚 10 分钟内出封账版 v1；期后调整后最晚 10 分钟内出修订版。
pub const MONTHLY_CHECK_INTERVAL: Duration = Duration::from_secs(600);
/// 后台自动生成封账版时记的操作人（文案沿用 Python）。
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
/// 修订原因的保存长度上限（与 Python corrections.py 同；单项实测值/说明的上限在 corrections.rs）。
const EDIT_REASON_MAX_CHARS: usize = 300;
/// 异常事件清单工作表表头（与 Python ABNORMAL_EXPORT_HEADERS 一致）。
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

/// 某点检月的数据发生了变化：已封账的记一条期后调整说明并把该月汇总包标为待出修订版；未封账的什么都不做
/// （封账前汇总包还没生成，生成时自然包含）。返回是否记了期后调整。由调用方的事务一并提交（与引起它的数据变更同事务）。
pub fn record_month_change(connection: &Connection, day: NaiveDate, kind: &str, detail: &str, actor: &str, now: &FactoryTime) -> rusqlite::Result<bool> {
    if !is_month_sealed(day, now) {
        return Ok(false);
    }
    let label = inspection_month_of(day).label();
    connection.execute(
        "INSERT INTO post_close_adjustments(month_label, kind, detail, actor, created_at) VALUES (?,?,?,?,?)",
        params![label, kind, detail, actor, moment_text(now)],
    )?;
    connection.execute("UPDATE monthly_packages SET stale=1 WHERE month_label=?", [&label])?;
    Ok(true)
}

/// 本块的库迁移（第 8 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
CREATE TABLE monthly_packages(               -- 点检月汇总包：每个点检月一行，指向最新版本（业务规格 第 7 条）
    month_label TEXT PRIMARY KEY,           -- 点检月区间文字，如 2026-10-21 ~ 2026-11-20
    filename TEXT NOT NULL, generated_at TEXT NOT NULL, generated_by TEXT NOT NULL,
    stale INTEGER NOT NULL DEFAULT 0,       -- 封账后又有期后调整（晚到数据、期后修订单），待出修订版
    version INTEGER NOT NULL DEFAULT 1      -- 最新版本号：1 封账版，2、3… 修订版
);
CREATE TABLE monthly_package_files(          -- 汇总包各版本（只追加）：修订版另存新文件，旧版不覆盖；主键兜住同月同版本不重复
    month_label TEXT NOT NULL, version INTEGER NOT NULL, filename TEXT NOT NULL,
    generated_at TEXT NOT NULL, generated_by TEXT NOT NULL, note TEXT NOT NULL,
    PRIMARY KEY(month_label, version)
);
CREATE TRIGGER monthly_package_files_no_update BEFORE UPDATE ON monthly_package_files
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER monthly_package_files_no_delete BEFORE DELETE ON monthly_package_files
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE post_close_adjustments(         -- 期后调整说明（只追加）：封账后影响该点检月的每一件事，进修订版汇总包
    id INTEGER PRIMARY KEY, month_label TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL,
    actor TEXT NOT NULL, created_at TEXT NOT NULL,
    package_version INTEGER                 -- 首次计入第几版修订包；为空 = 还没计入。只许由空补成版本号一次
);
CREATE INDEX idx_post_close_adjustments_month ON post_close_adjustments(month_label, package_version);
CREATE TRIGGER post_close_adjustments_no_update BEFORE UPDATE ON post_close_adjustments
WHEN OLD.package_version IS NOT NULL OR NEW.package_version IS NULL OR NEW.id IS NOT OLD.id OR NEW.month_label IS NOT OLD.month_label
  OR NEW.kind IS NOT OLD.kind OR NEW.detail IS NOT OLD.detail OR NEW.actor IS NOT OLD.actor OR NEW.created_at IS NOT OLD.created_at
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER post_close_adjustments_no_delete BEFORE DELETE ON post_close_adjustments
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE post_close_revisions(           -- 期后修订单（只追加）：封账后改记录的唯一通道（#4 第 2 条⑥）
    id INTEGER PRIMARY KEY, month_label TEXT NOT NULL, device_id INTEGER NOT NULL,
    submission_id INTEGER NOT NULL,         -- 被修订的那一版（修订前的当前版）
    revised_submission_id INTEGER NOT NULL, -- 修订生成的新版本
    reason TEXT NOT NULL,
    changes TEXT NOT NULL,                  -- 原值 → 新值（逐项一行）
    requested_by TEXT NOT NULL, requested_at TEXT NOT NULL
);
CREATE TRIGGER post_close_revisions_no_update BEFORE UPDATE ON post_close_revisions
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER post_close_revisions_no_delete BEFORE DELETE ON post_close_revisions
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
";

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

/// 汇总包文件名（与 Python monthly_package_filename 同）：点检月汇总_2026-11（1021-1120）.xlsx，修订版加「_修订版v2」。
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

/// 某点检月的全部期后调整（按登记顺序）。
pub fn month_adjustments(connection: &Connection, label: &str) -> rusqlite::Result<Vec<Adjustment>> {
    let mut statement =
        connection.prepare("SELECT id, kind, detail, actor, created_at, package_version FROM post_close_adjustments WHERE month_label=? ORDER BY id")?;
    let rows = statement.query_map([label], |row| {
        Ok(Adjustment { id: row.get(0)?, kind: row.get(1)?, detail: row.get(2)?, actor: row.get(3)?, created_at: row.get(4)?, package_version: row.get(5)? })
    })?;
    rows.collect()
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

/// 时刻文本取前 16 位（到分钟），与 Python 版 `[:16]` 同。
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
/// tally 由调用方按全部设备、整个点检月算好（SQLite 版 `ledger::tally_period` / PostgreSQL 版 `ledger::pg::tally_period`）。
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

/// 异常事件清单工作表的写法段（不碰库，SQLite 版与 PostgreSQL 版共用）：每行（事件, 期间免检班次数）。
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

/// 汇总包里设备的顺序：设备取全部档案（含已停用的，与 Python 同：停用前的点检照样归档），按事业部、编号排序。
pub(crate) fn sort_package_devices(devices: &mut [crate::devices::Device]) {
    devices.sort_by(|a, b| (&a.division, &a.code, a.id).cmp(&(&b.division, &b.code, b.id)));
}

/// 全厂点检月汇总包工作簿：（修订版才有的）期后调整说明 + 月统计 + 异常清单 + 每台设备一页矩阵（取数见 [`PackageData`]）。
fn build_workbook(
    connection: &Connection,
    month: &InspectionMonth,
    now: &FactoryTime,
    revision: Option<(i64, &[Adjustment])>,
    ferry_note: &str,
) -> anyhow::Result<rust_xlsxwriter::Workbook> {
    let mut devices = crate::devices::all_devices(connection)?;
    sort_package_devices(&mut devices);
    let tally = crate::ledger::tally_period(connection, devices.clone(), month.first_day, month.last_day, now)?;
    let rows = crate::reporting::event_rows(connection, &crate::scope::Scope::whole_factory(), &abnormal_filter(month), now)?;
    let events = rows
        .into_iter()
        .map(|event| {
            let exempt = crate::reporting::event_exempt_shift_count(connection, &event, now)?;
            Ok((event, exempt))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    // 每格读记录固化的判定（#10 第 2 条，不按现行模板重算）；行 = 本点检月涉及过的点检项并集
    let matrices = devices.iter().map(|device| crate::reporting::build_matrix(connection, device, *month, now)).collect::<anyhow::Result<Vec<_>>>()?;
    assemble_workbook(month, now, revision, ferry_note, &PackageData { devices, tally, events, matrices })
}

/// 由取好的数写工作簿（不碰库，SQLite 版与 PostgreSQL 版共用）。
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

/// 只读段：读期后调整与业务数据（同一个读快照）→ 生成工作簿 → 写 .part。全程不执行写语句、不占写锁。
/// 失败时不留 .part 残件。
pub fn prepare_package(config: &MainConfig, connection: &Connection, month: InspectionMonth, now: &FactoryTime) -> anyhow::Result<PreparedPackage> {
    let label = month.label();
    // 读事务只为拿一致快照：说明页列出的调整与矩阵/统计读到的数据出自同一时刻（WAL 下读事务不挡写）
    let own_read_transaction = connection.is_autocommit();
    if own_read_transaction {
        connection.execute_batch("BEGIN DEFERRED")?;
    }
    let built = (|| -> anyhow::Result<(i64, Vec<Adjustment>, rust_xlsxwriter::Workbook)> {
        let latest: Option<i64> = connection.query_row("SELECT MAX(version) FROM monthly_package_files WHERE month_label=?", [&label], |r| r.get(0))?;
        let version = latest.unwrap_or(0) + 1;
        // 快照时刻已有的期后调整：封账版 v1 的数据已经包含它们（封账时刻之后、出 v1 之前到的数据，例如等摆渡到齐期间导入的，#24），
        // v1 提交时一并记为「计入 v1」，免得下一版修订版把 v1 早已含有的事当成新调整再列一遍
        let adjustments = month_adjustments(connection, &label)?;
        let listed_in_sheet = sheet_adjustments(&adjustments);
        let note = ferry_note(connection, &month)?;
        let workbook = build_workbook(connection, &month, now, (version > 1).then_some((version, listed_in_sheet.as_slice())), &note)?;
        Ok((version, adjustments, workbook))
    })();
    if own_read_transaction {
        connection.execute_batch("COMMIT")?; // 只读事务：结束快照，没有任何改动
    }
    let (version, adjustments, mut workbook) = built?;
    let (filename, part_path) = save_part(config, &month, version, &mut workbook)?;
    Ok(PreparedPackage { month, version, filename, part_path, listed_adjustment_ids: unlisted_ids(&adjustments) })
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
    Ok((filename, part_path))
}

/// 汇总包版本登记里的说明（封账版 / 修订版）。
pub(crate) fn version_note(version: i64) -> &'static str {
    if version == 1 { "封账版" } else { "修订版（含期后调整说明）" }
}

/// 写库段：拿写锁 → 判重（本版已被别处登记就放弃、删掉自己的文件，返回 None）→ .part 改名为正式文件 →
/// 期后调整计入本版、登记版本、审计 → 提交。返回（文件名, 版本号）。写库失败时删掉刚改名的文件，库里不留半截状态。
pub fn commit_package(config: &MainConfig, connection: &Connection, prepared: PreparedPackage, actor: &str) -> anyhow::Result<Option<(String, i64)>> {
    let PreparedPackage { month, version, filename, part_path, listed_adjustment_ids } = prepared;
    let label = month.label();
    let final_path = monthly_dir(config).join(&filename);
    let transaction = match rusqlite::Transaction::new_unchecked(connection, TransactionBehavior::Immediate) {
        Ok(transaction) => transaction,
        Err(error) => {
            let _ = std::fs::remove_file(&part_path);
            return Err(error.into());
        }
    };
    let latest: Option<i64> = transaction.query_row("SELECT MAX(version) FROM monthly_package_files WHERE month_label=?", [&label], |r| r.get(0))?;
    if latest.unwrap_or(0) != version - 1 {
        // 同月并发：另一处已登记了这一版（或更新的版），本次不出重复版本
        drop(transaction);
        let _ = std::fs::remove_file(&part_path);
        return Ok(None);
    }
    if let Err(error) = std::fs::rename(&part_path, &final_path) {
        drop(transaction);
        let _ = std::fs::remove_file(&part_path);
        return Err(anyhow::anyhow!("汇总包改名为正式文件失败：{error}"));
    }
    let generated_at = crate::store::now_text();
    let written = (|| -> rusqlite::Result<()> {
        // 只把本版快照里已有的调整计入本版（修订版 = 说明页实际列出的；封账版 v1 = 等出包期间已到、数据已含的，#24）；
        // 生成期间新到的不在本版文件里，保持未计入、汇总包仍待出修订版（#4 第 5 条③）——封账版也一样，v1 生成期间到的出 v2
        for id in &listed_adjustment_ids {
            transaction.execute("UPDATE post_close_adjustments SET package_version=? WHERE id=? AND package_version IS NULL", params![version, id])?;
        }
        let still_stale: bool =
            transaction
                .query_row("SELECT EXISTS(SELECT 1 FROM post_close_adjustments WHERE month_label=? AND package_version IS NULL)", [&label], |r| r.get(0))?;
        transaction.execute(
            "INSERT INTO monthly_packages(month_label, filename, generated_at, generated_by, stale, version) VALUES (?,?,?,?,?,?) \
             ON CONFLICT(month_label) DO UPDATE SET filename=excluded.filename, generated_at=excluded.generated_at, \
             generated_by=excluded.generated_by, stale=excluded.stale, version=excluded.version",
            params![label, filename, generated_at, actor, still_stale, version],
        )?;
        transaction.execute(
            "INSERT INTO monthly_package_files(month_label, version, filename, generated_at, generated_by, note) VALUES (?,?,?,?,?,?)",
            params![label, version, filename, generated_at, actor, version_note(version)],
        )?;
        audit(&transaction, actor, "生成点检月汇总包", &format!("{label} v{version}"))?;
        Ok(())
    })();
    match written.and_then(|()| transaction.commit()) {
        Ok(()) => Ok(Some((filename, version))),
        Err(error) => {
            let _ = std::fs::remove_file(&final_path);
            Err(error.into())
        }
    }
}

/// 生成某点检月的汇总包：没有则出封账版 v1，已有则出下一个修订版（附期后调整说明），旧版文件保留不覆盖。
/// 返回（文件名, 版本号）；同月被别处抢先生成了同一版本时返回 None。
pub fn generate_monthly_package(
    config: &MainConfig,
    connection: &Connection,
    month: InspectionMonth,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<Option<(String, i64)>> {
    let prepared = prepare_package(config, connection, month, now)?;
    commit_package(config, connection, prepared, actor)
}

/// 摆渡收件箱或导入队列里还有没导入完的包（摆渡宽限以「数据导入完成」为准，#4 第 5 条①；与 Python imports_pending 同）。
pub fn imports_pending(config: &MainConfig, connection: &Connection) -> rusqlite::Result<bool> {
    if !ei_core::ferry_package::list_ready_packages(&config.ferry_inbox).is_empty() {
        return Ok(true);
    }
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_queue WHERE kind=? AND state IN ('pending','running'))",
        [crate::ferry_import::TASK_IMPORT_PACKAGE],
        |r| r.get(0),
    )
}

/// 封账版 v1 能不能出（#24）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settlement {
    /// 摆渡数据已到齐（或从没收到过心跳、按原口径），可以出 v1
    Ready,
    /// 还在等：原因直接展示在汇总包页与手动补出的提示里
    Waiting(String),
}

/// 封账版 v1 出包前的四道检查（#24，规则见模块说明）。只读，不占写锁；③④只在①②过了之后才查（④要按月过一遍判定引擎）。
pub fn month_settlement(config: &MainConfig, connection: &Connection, month: &InspectionMonth, now: &FactoryTime) -> anyhow::Result<Settlement> {
    // ① 收件箱与导入队列（摆渡宽限以「数据导入完成」为准，#4 第 5 条①）
    if imports_pending(config, connection)? {
        return Ok(Settlement::Waiting(WAITING_IMPORTS.into()));
    }
    // ② 水位线
    if let Some(reason) = watermark_wait(crate::ferry_link::watermark(connection)?, month) {
        return Ok(Settlement::Waiting(reason));
    }
    // ③ 本月里中断过、恢复后还没补判的摆渡链路（补判要等积压导入完，见 workbench::outages_ready_to_rejudge）
    let mut statement = connection.prepare("SELECT down_since FROM ferry_link_outages WHERE rejudged_at IS NULL ORDER BY id")?;
    let pending_outages: Vec<String> = statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
    if let Some(reason) = outage_wait(&pending_outages, month) {
        return Ok(Settlement::Waiting(reason));
    }
    // ④ 漏检冻结已追上
    let unfrozen = crate::ledger::unfrozen_missing_shifts(connection, now, settlement_freeze_first_day(month, now), month.last_day)?.len();
    Ok(unfrozen_wait(unfrozen).map_or(Settlement::Ready, Settlement::Waiting))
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

/// 月统计页上的摆渡数据说明（#24）：出这一版时摆渡数据到齐了没有、凭什么说到齐。
fn ferry_note(connection: &Connection, month: &InspectionMonth) -> rusqlite::Result<String> {
    Ok(ferry_note_of(crate::ferry_link::watermark(connection)?, month))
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

/// 封账时刻起自动生成上一点检月的汇总包（业务规格 第 7 条：21 日 06:00 系统自动生成上一点检月的全套汇总）。
/// 规则（Python ensure_previous_month_package 为底，#24 加了摆渡到齐检查）：
///   - 过了封账时刻、上一点检月还没有汇总包，且 month_settlement 判摆渡数据已到齐，就出封账版 v1
///     （停机错过 21 日的，开机后第一次检查补出，仍是 v1）；还在等的本轮不出、记日志，下轮再查；
///   - 任何已封账点检月有了期后调整（stale=1）就出下一个修订版（一次检查出一个）；收件箱里有待导入的包时先等导入完。
/// 返回生成的文件名；没有生成返回 None。
pub fn ensure_previous_month_package(config: &MainConfig, connection: &Connection, now: &FactoryTime) -> anyhow::Result<Option<String>> {
    if imports_pending(config, connection)? {
        return Ok(None);
    }
    let month = previous_inspection_month(now.date_naive());
    let exists: bool = connection.query_row("SELECT EXISTS(SELECT 1 FROM monthly_packages WHERE month_label=?)", [month.label()], |r| r.get(0))?;
    if !exists && *now >= month_sealed_at(&month) {
        match month_settlement(config, connection, &month, now)? {
            Settlement::Ready => return Ok(generate_monthly_package(config, connection, month, ACTOR_AUTO_SEAL, now)?.map(|(name, _)| name)),
            Settlement::Waiting(reason) => tracing::info!("[定时] 点检月 {} 已封账，封账版等摆渡数据到齐：{reason}", month.label()),
        }
    }
    let stale: Option<String> =
        connection.query_row("SELECT month_label FROM monthly_packages WHERE stale=1 ORDER BY month_label LIMIT 1", [], |r| r.get(0)).optional()?;
    let Some(stale_month) = stale.as_deref().and_then(month_of_label) else { return Ok(None) };
    Ok(generate_monthly_package(config, connection, stale_month, ACTOR_AUTO_REVISION, now)?.map(|(name, _)| name))
}

/// 后台定时线程调用的一轮检查（worker.rs，每 MONTHLY_CHECK_INTERVAL 一次）。
pub fn run_monthly_check(config: &MainConfig, connection: &Connection) -> anyhow::Result<()> {
    if let Some(filename) = ensure_previous_month_package(config, connection, &factory_now())? {
        tracing::info!("[定时] 已自动生成点检月汇总包 {filename}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 期后修订单（#4 第 2 条⑥：封账后改记录的唯一通道）
// ---------------------------------------------------------------------------------------------

/// 期后修订被拒（原因直接展示给操作人）或库出错。
#[derive(Debug)]
pub enum RevisionError {
    /// 不允许这次修订（未封账、不是当前版、没写原因、没有改动等）
    Refused(String),
    /// 库错误
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for RevisionError {
    fn from(error: rusqlite::Error) -> Self {
        RevisionError::Database(error)
    }
}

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

/// 提交期后修订单：以当前版为底生成一个修订版本（来源「期后修订」，旧版本全部保留）+ 修订单 + 期后调整说明，
/// 该点检月汇总包随后出修订版。在一个写事务里完成。返回修订单编号。
/// 规则（#4 第 2 条⑥、#10 第 2 条，与 Python corrections.submit_post_close_revision 同）：只对已封账点检月；原因必填；
/// 数值超限按记录固化的阈值自动判异常；涉及正常↔异常的项重算异常事件链；把异常改回正常的同时重置本班复核状态。
pub fn submit_post_close_revision(
    connection: &Connection,
    submission_id: i64,
    wanted: &HashMap<i64, WantedItem>,
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<i64, RevisionError> {
    let transaction = rusqlite::Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
    let id = revise_in_transaction(&transaction, submission_id, wanted, reason, actor, now)?;
    transaction.commit()?;
    Ok(id)
}

/// 期后修订单在一个写事务里的全部动作。前置检查（只对已封账点检月、只以当前版为底、原因必填）在这里做；
/// 生成修订版本本身与后台更正共用 `corrections::apply_correction`（KIND_POST_CLOSE_REVISION）——超限按固化阈值重判、
/// 更正留痕（record_corrections，只追加）、事件链重算、复核状态重置、期后调整登记（record_month_change）只有这一处实现；
/// 本函数在其后登记修订单（post_close_revisions），供汇总包修订版说明与修订单列表使用。
fn revise_in_transaction(
    connection: &Connection,
    submission_id: i64,
    wanted: &HashMap<i64, WantedItem>,
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<i64, RevisionError> {
    use crate::corrections::{CorrectionRefused, ItemInput, KIND_POST_CLOSE_REVISION, apply_correction, submission_head};
    let Some(head) = submission_head(connection, submission_id)? else { return Err(RevisionError::Refused("找不到这条记录".into())) };
    if head.record_state != "current" {
        return Err(RevisionError::Refused("只能以当前版为底提交期后修订单".into()));
    }
    let Some(day) = parse_date(&head.biz_date) else {
        return Err(RevisionError::Refused("记录的班次信息不完整，不能修订".into()));
    };
    // #4 第 2 条⑥：期后修订单只用于已封账的点检月；未封账的走后台更正
    if !is_month_sealed(day, now) {
        return Err(RevisionError::Refused("该点检月还没封账，请直接用「后台更正」".into()));
    }
    let reason = clip(reason, EDIT_REASON_MAX_CHARS);
    let new_values: std::collections::BTreeMap<i64, ItemInput> =
        wanted.iter().map(|(id, w)| (*id, ItemInput { status: w.status, value: w.value.clone(), note: w.note.clone() })).collect();
    let new_id = match apply_correction(connection, &head, &new_values, &reason, actor, KIND_POST_CLOSE_REVISION, now) {
        Ok(id) => id,
        Err(error) => {
            return Err(match error.downcast::<CorrectionRefused>() {
                Ok(refused) => RevisionError::Refused(refused.0),
                Err(other) => RevisionError::Refused(format!("修订失败：{other:#}")),
            });
        }
    };
    let changes: String = connection.query_row("SELECT changes FROM record_corrections WHERE submission_id=?", [new_id], |r| r.get(0))?;
    connection.execute(
        "INSERT INTO post_close_revisions(month_label, device_id, submission_id, revised_submission_id, reason, changes, requested_by, requested_at)          VALUES (?,?,?,?,?,?,?,?)",
        params![inspection_month_of(day).label(), head.device_id, submission_id, new_id, reason, changes, actor, moment_text(now)],
    )?;
    Ok(connection.last_insert_rowid())
}

/// PostgreSQL 版（迁移集成分支 pg-migration，#42）：期后调整登记、汇总包取数与出包（只读快照 + 短写事务、版本号条件更新）、
/// 封账版 v1 的四道检查、自动出包、期后修订单（生成修订版本共用 `corrections::pg::apply_correction`）。
/// 封账判定、文件名、工作簿写法、检查结论与上面共用（上面抽出的纯函数）。一次切换（#45/#47）前与 SQLite 版并存。
pub mod pg;
