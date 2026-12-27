//! 设备身份、试点标签与纸电双轨对账、设备跨事业部调拨与调拨前历史可见权（主系统，内网；#11 第 5、8 条，#4 第 8 条）。
//!
//! 在双端架构里的位置：主系统是设备档案的唯一维护点。本模块只做数据层规则，不渲染页面（页面在 web/pages_pilot.rs，
//! 权限与事业部范围由页面层先查）。同块的另两个模块：plate_waivers（铭牌损毁豁免期，#11 第 6 条）、
//! trial_purge（试运行清库命令行，#11 第 8 条）。
//! 记录按归属过滤的范围口径见 pilot/pg.rs。
//!
//! 口径：
//!   - 设备身份（#11 第 5 条）：devices.id 是系统生成、永不复用的档案主键（AUTOINCREMENT）；库里触发器禁止改 id、禁止删设备
//!     （只许停用）；编号唯一只约束非报废设备（V1 的 idx_devices_code_active）。报废后同编号新建的是独立档案，
//!     配置包与采集端提交回带 device_id，摆渡导入按 device_id → 令牌 → 在用编号认档案（ferry_import::find_device），不串账；
//!   - 调拨（#4 第 8 条）：点检记录、漏检、异常事件在生成时已固化归属（submissions.division 等），统计不随调拨回溯漂移；
//!     调拨后新事业部设备员默认只看调拨之后的记录，调拨前的历史要管理员在设备详情页显式授权（device_history_grants）；
//!   - 试点双轨对账（#11 第 8 条）：并行试点期【考核以纸表为准】，系统只出纸电差异供并行验收；只读判定与记录，不改业务数据，
//!     对账结果另存 pilot_reconciliations。

use crate::devices::Device;
use crate::ledger::{ShiftLedger, ShiftState};
use crate::scope::Scope;
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, days_between};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

// ---------------------------------------------------------------------------------------------
// 试点标签（#11 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 试点标签最长字数：够写「首批试点（精密加工）」之类，设备名单一列放得下。
pub const PILOT_TAG_MAX_CHARS: usize = 30;

/// 整理输入的试点标签：去首尾空白、截到 PILOT_TAG_MAX_CHARS 字，空即移出试点。
fn clip_pilot_tag(tag: &str) -> Option<String> {
    Some(tag.trim().chars().take(PILOT_TAG_MAX_CHARS).collect::<String>()).filter(|t| !t.is_empty())
}

/// 设试点标签的留痕文字。
fn pilot_tag_detail(device: &Device, previous: Option<&str>, new_tag: Option<&str>) -> String {
    format!("{}（device_id={}）：{} → {}", device.code, device.id, previous.unwrap_or("无"), new_tag.unwrap_or("无"))
}

// ---------------------------------------------------------------------------------------------
// 调拨与调拨前历史可见权（#4 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 报表、矩阵、年度汇总逐班问一句「这一班给不给这个人看」（#4 第 8 条；用户 2026-12-30 定：设备调走后，原事业部过去的报表照列）。
///
/// 只看这一班归哪个事业部（`ShiftLedger::attribution`：有结论的按固化的归属，没有的按那天设备在谁名下），不看设备现在在哪：
/// - 原事业部：设备在它名下那段日子的班次照旧看得到、照旧计数，调走以后的看不到；
/// - 新事业部：调入之后的看得到；调入之前的要管理员授权「查看调拨前历史」；
/// - 全厂范围：都看得到。
///
/// 每一班恰好归一个事业部，所以各事业部自己看到的数相加，正好是设备部门看到的合计。
#[derive(Debug, Clone)]
pub struct ShiftView {
    /// 哪些事业部
    pub scope: Scope,
    /// 已授权本范围查看调拨前历史的设备
    granted: HashSet<i64>,
    /// 再收窄到某个事业部、某个班组名下的班次（只读接口的 division、team 参数）
    division: Option<String>,
    team: Option<String>,
}

impl ShiftView {
    /// 不设限（全厂范围）。
    pub fn everything() -> ShiftView {
        ShiftView { scope: Scope::whole_factory(), granted: HashSet::new(), division: None, team: None }
    }

    /// 再收窄到一个事业部、一个班组；None 不收窄。
    pub fn narrowed(self, division: Option<&str>, team: Option<&str>) -> ShiftView {
        ShiftView { division: division.map(str::to_string), team: team.map(str::to_string), ..self }
    }

    /// 某台设备归 `unit`（事业部, 班组）名下的班次看不看得到。
    pub fn shows(&self, device_id: i64, unit: (&str, &str)) -> bool {
        (self.scope.can_see(unit.0) || self.granted.contains(&device_id))
            && self.division.as_deref().is_none_or(|division| division == unit.0)
            && self.team.as_deref().is_none_or(|team| team == unit.1)
    }
}

/// 调拨原因、授权说明的字数上限（与其他留痕说明同一上限）。
pub const TRANSFER_REASON_MAX_CHARS: usize = 200;

/// 调拨的入参检查：返回去掉首尾空白的（调入事业部, 调入班组, 原因）。
fn check_transfer<'a>(device: &Device, to_division: &'a str, to_team: &'a str, reason: &str) -> anyhow::Result<(&'a str, &'a str, String)> {
    let to_division = to_division.trim();
    let to_team = to_team.trim();
    let reason: String = reason.trim().chars().take(TRANSFER_REASON_MAX_CHARS).collect();
    anyhow::ensure!(!to_division.is_empty() && !reason.is_empty(), "调入事业部与调拨原因必填");
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不能调拨");
    anyhow::ensure!(!(to_division == device.division && to_team == device.team), "调入事业部/班组与现在相同");
    Ok((to_division, to_team, reason))
}

/// 调拨的留痕文字。
fn transfer_detail(device: &Device, to_division: &str, to_team: &str, reason: &str) -> String {
    format!(
        "{}：{}/{} → {}/{}（{reason}）",
        device.code,
        device.division,
        if device.team.is_empty() { "无班组" } else { &device.team },
        to_division,
        if to_team.is_empty() { "无班组" } else { to_team }
    )
}

// ---------------------------------------------------------------------------------------------
// 试点纸电双轨对账（#11 第 8 条，业务规格「推进方式」：试点与纸表并行一个月再铺开）
// ---------------------------------------------------------------------------------------------
//
// 纸表登记：设备员把纸表的填写情况录成一张 Excel——列「设备编号 / 日期 / 班次（早/中/晚）/ 纸表已填（是/否，空=是）/
// 纸表异常项（可空，多个用顿号或逗号分隔）」，一行一个「设备 × 班次」。
// 每个「设备 × 班次」归一类（五类）：
//   一致·已填：纸表已填，系统已检（按时/提前/逾期补填）；
//   纸有电无：纸表已填，系统没有计入完成的提交（漏扫码/漏提交，或系统判免检）；
//   电有纸无：系统已检，纸表没填；
//   双方都未填：纸表没填，系统判漏检；
//   异常项不一致：双方都已填，但纸表异常项与系统当前版的异常项对不上；
// 系统侧为「本班不检 / 设备状态免检 / 已申报免检 / 未到班次」而纸表也没填的，不进报告。

/// 一致·已填。
pub const CATEGORY_MATCH: &str = "一致·已填";
/// 纸有电无。
pub const CATEGORY_PAPER_ONLY: &str = "纸有电无";
/// 电有纸无。
pub const CATEGORY_SYSTEM_ONLY: &str = "电有纸无";
/// 双方都未填。
pub const CATEGORY_BOTH_MISSING: &str = "双方都未填";
/// 异常项不一致。
pub const CATEGORY_ABNORMAL_MISMATCH: &str = "异常项不一致";
/// 五类（汇总表的顺序）。
pub const CATEGORIES: [&str; 5] = [CATEGORY_MATCH, CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_BOTH_MISSING, CATEGORY_ABNORMAL_MISMATCH];
/// 算「差异」的三类（结果页默认只列这三类）。
pub const DISCREPANCIES: [&str; 3] = [CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_ABNORMAL_MISMATCH];
/// 页面与报告上写明的口径（#11 第 8 条：考核以纸表为准）。
pub const ASSESSMENT_NOTE: &str = "并行试点期考核以纸表为准；本报告只列系统与纸表的差异，供并行验收核对";

/// 对账一次最多的天数：一个点检月最长 31 天（试点并行期按一个月口径）。
pub const MAX_RECONCILE_DAYS: i64 = 31;
/// 纸表表头只在前 5 行内找。
const PAPER_HEADER_SEARCH_ROWS: usize = 5;
/// 「纸表已填」认作「是」的写法（空 = 是）。
const FILLED_YES: [&str; 8] = ["是", "Y", "y", "1", "√", "✓", "已填", ""];
/// 「纸表已填」认作「否」的写法。
const FILLED_NO: [&str; 6] = ["否", "N", "n", "0", "×", "未填"];
/// 纸表异常项的分隔符：逗号、顿号、分号（中英文）与空白。
const ITEM_SEPARATORS: [char; 6] = [',', '，', '、', ';', '；', ' '];
/// Excel 日期序列号的起点（1900 日期系统：序列号 1 = 1900-01-01，含 Excel 的 1900 闰年误差，按惯例从 1899-12-30 起算）。
const EXCEL_EPOCH: (i32, u32, u32) = (1899, 12, 30);

/// 纸表登记读不了（缺列、整表格式不对、范围超限）；逐行的问题不报错，记进「没有参与对账的行」。
#[derive(Debug)]
pub struct PaperSheetProblem(pub String);

impl std::fmt::Display for PaperSheetProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PaperSheetProblem {}

/// 纸表一行（一个「设备 × 班次」）。
#[derive(Debug, Clone, PartialEq)]
pub struct PaperRow {
    /// 纸表已填
    pub filled: bool,
    /// 纸表异常项
    pub abnormal: BTreeSet<String>,
}

/// 纸表登记：（设备编号, 日期, 班次键）→ 那一行。
pub type PaperSheet = HashMap<(String, String, String), PaperRow>;

/// 单元格文本：日期单元格转 yyyy-mm-dd，整数不带小数点，其余去空白。
fn cell_text(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::Empty => String::new(),
        Data::DateTime(serial) => {
            let (y, m, d) = EXCEL_EPOCH;
            NaiveDate::from_ymd_opt(y, m, d)
                .and_then(|epoch| epoch.checked_add_signed(chrono::Duration::days(serial.as_f64().floor() as i64)))
                .map(|day| day.to_string())
                .unwrap_or_default()
        }
        Data::DateTimeIso(text) => text.chars().take(10).collect(),
        Data::Float(value) if value.fract() == 0.0 => format!("{}", *value as i64),
        other => other.to_string().trim().to_string(),
    }
}

/// 读纸表登记 Excel，返回（纸表登记, 没有参与对账的行说明）。
pub fn parse_paper_sheet(bytes: &[u8]) -> Result<(PaperSheet, Vec<String>), PaperSheetProblem> {
    use calamine::Reader;
    let mut workbook = calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes.to_vec()))
        .map_err(|e| PaperSheetProblem(format!("读不了这个 Excel 文件：{e}")))?;
    let range = workbook
        .worksheet_range_at(0)
        .ok_or_else(|| PaperSheetProblem("Excel 文件里没有工作表".into()))?
        .map_err(|e| PaperSheetProblem(format!("读不了这个 Excel 文件：{e}")))?;
    let rows: Vec<Vec<String>> = range.rows().map(|row| row.iter().map(cell_text).collect()).collect();
    let header_index = rows
        .iter()
        .take(PAPER_HEADER_SEARCH_ROWS)
        .position(|row| row.iter().any(|t| t == "设备编号"))
        .ok_or_else(|| PaperSheetProblem("前 5 行内找不到表头（需要「设备编号 / 日期 / 班次」列）".into()))?;
    let columns: HashMap<&str, usize> = rows[header_index].iter().enumerate().filter(|(_, t)| !t.is_empty()).map(|(i, t)| (t.as_str(), i)).collect();
    for required in ["设备编号", "日期", "班次"] {
        if !columns.contains_key(required) {
            return Err(PaperSheetProblem(format!("缺少「{required}」列")));
        }
    }
    let mut records = PaperSheet::new();
    let mut problems = Vec::new();
    for (offset, row) in rows.iter().enumerate().skip(header_index + 1) {
        let line = offset + 1; // Excel 行号从 1 起
        let get = |name: &str| columns.get(name).and_then(|i| row.get(*i)).cloned().unwrap_or_default();
        let code = get("设备编号");
        if code.is_empty() {
            continue;
        }
        let date_text = get("日期");
        let Some(day) = date_text.get(..10).and_then(ei_core::calendar::parse_date) else {
            problems.push(format!("第 {line} 行（{code}）日期「{date_text}」认不出"));
            continue;
        };
        // 早/中/晚、早班/中班/晚班 都认（与设备名单的应检班次同一套写法）
        let Some(shift) = Shift::from_chinese(&get("班次")) else {
            problems.push(format!("第 {line} 行（{code}）班次「{}」认不出（只能写 早/中/晚）", get("班次")));
            continue;
        };
        let filled_text = get("纸表已填");
        if !FILLED_YES.contains(&filled_text.as_str()) && !FILLED_NO.contains(&filled_text.as_str()) {
            problems.push(format!("第 {line} 行（{code}）「纸表已填」写的是「{filled_text}」，只能写 是/否"));
            continue;
        }
        let abnormal: BTreeSet<String> =
            get("纸表异常项").split(|c: char| ITEM_SEPARATORS.contains(&c) || c.is_whitespace()).filter(|s| !s.is_empty()).map(String::from).collect();
        records.insert((code, day.to_string(), shift.key().to_string()), PaperRow { filled: !FILLED_NO.contains(&filled_text.as_str()), abnormal });
    }
    Ok((records, problems))
}

/// 逐「设备 × 班次」的对账结果（存进 rows_json、页面与报告逐条列出）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReconcileRow {
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 五类之一
    pub category: String,
    /// 系统判定（中文）
    pub system_state: String,
    /// 纸表已填
    pub paper_filled: bool,
    /// 纸表异常项
    pub paper_abnormal: Vec<String>,
    /// 系统当前版异常项
    pub system_abnormal: Vec<String>,
}

/// 汇总：类别 → 条数（五类都在，没有的为 0）。
pub type Summary = BTreeMap<String, i64>;

/// 对账天数上限检查。
fn check_reconcile_span(first_day: NaiveDate, last_day: NaiveDate) -> anyhow::Result<()> {
    if (last_day - first_day).num_days() + 1 > MAX_RECONCILE_DAYS {
        return Err(PaperSheetProblem(format!("一次最多对账 {MAX_RECONCILE_DAYS} 天")).into());
    }
    Ok(())
}

/// 逐「设备 × 班次」对账的计算：台账已读好，系统那边某条记录的异常项由 `items` 取。
fn reconcile_ledger(
    ledger: &ShiftLedger,
    first_day: NaiveDate,
    last_day: NaiveDate,
    paper: &PaperSheet,
    now: &FactoryTime,
    mut items_of: impl FnMut(Option<i64>) -> anyhow::Result<BTreeSet<String>>,
) -> anyhow::Result<(Summary, Vec<ReconcileRow>)> {
    let mut summary: Summary = CATEGORIES.iter().map(|c| (c.to_string(), 0)).collect();
    let mut rows = Vec::new();
    for device in &ledger.devices {
        for day in days_between(first_day, last_day) {
            for shift in SHIFTS_IN_ORDER {
                let paper_row = paper.get(&(device.code.clone(), day.to_string(), shift.key().to_string()));
                let state = ledger.state(device, day, shift, now);
                let system_done = state.is_done();
                let paper_filled = paper_row.is_some_and(|p| p.filled);
                let current = ledger.record(device.id, day, shift).and_then(|r| r.current_submission_id);
                let (category, system_items) = if paper_filled && system_done {
                    let items = items_of(current)?;
                    let same = paper_row.is_some_and(|p| p.abnormal == items);
                    (if same { CATEGORY_MATCH } else { CATEGORY_ABNORMAL_MISMATCH }, items)
                } else if paper_filled {
                    (CATEGORY_PAPER_ONLY, BTreeSet::new())
                } else if system_done {
                    (CATEGORY_SYSTEM_ONLY, items_of(current)?)
                } else if state == ShiftState::Missing {
                    (CATEGORY_BOTH_MISSING, BTreeSet::new())
                } else {
                    continue; // 系统不检/免检/未到班次、纸表也没填：不进报告
                };
                *summary.entry(category.to_string()).or_default() += 1;
                rows.push(ReconcileRow {
                    device_id: device.id,
                    code: device.code.clone(),
                    name: device.name.clone(),
                    biz_date: day.to_string(),
                    shift_key: shift.key().to_string(),
                    category: category.to_string(),
                    system_state: state.label().0.to_string(),
                    paper_filled,
                    paper_abnormal: paper_row.map(|p| p.abnormal.iter().cloned().collect()).unwrap_or_default(),
                    system_abnormal: system_items.into_iter().collect(),
                });
            }
        }
    }
    Ok((summary, rows))
}

/// 纸表里有、但不在对账范围设备里的编号（多半是编号写错或设备不在试点范围），页面提示用。
pub fn unmatched_paper_codes(paper: &PaperSheet, devices: &[Device]) -> Vec<String> {
    let codes: BTreeSet<&str> = devices.iter().map(|d| d.code.as_str()).collect();
    paper.keys().map(|(code, _, _)| code.as_str()).filter(|code| !codes.contains(code)).collect::<BTreeSet<_>>().into_iter().map(String::from).collect()
}

/// 对账留痕文字。
fn run_detail(run_id: i64, scope_text: &str, first_day: NaiveDate, last_day: NaiveDate, summary: &Summary) -> String {
    let counts: Vec<String> = CATEGORIES.iter().map(|c| format!("{c} {}", summary.get(*c).copied().unwrap_or_default())).collect();
    format!("对账 {run_id}：{scope_text}，{first_day}~{last_day}，{}", counts.join("、"))
}

/// 一次对账（结果页、报告用）。
#[derive(Debug, Clone, Serialize)]
pub struct ReconcileRun {
    /// 对账编号
    pub id: i64,
    /// 范围说明
    pub scope_text: String,
    /// 起止日期
    pub first_day: String,
    /// 止
    pub last_day: String,
    /// 纸表文件名
    pub filename: String,
    /// 对账人
    pub created_by: String,
    /// 对账时刻
    pub created_at: String,
}

/// 班次键 → 中文名。
fn shift_name(key: &str) -> &'static str {
    Shift::from_key(key).map(|s| s.name()).unwrap_or("")
}

/// 并行验收报告（Excel）：首页汇总（注明考核以纸表为准），第二页逐条结果。返回字节。
pub fn report_workbook(run: &ReconcileRun, summary: &Summary, rows: &[ReconcileRow]) -> anyhow::Result<Vec<u8>> {
    use rust_xlsxwriter::{Format, Workbook};
    let mut workbook = Workbook::new();
    let bold = Format::new().set_bold();
    let head = workbook.add_worksheet();
    head.set_name("汇总")?;
    head.write_string_with_format(0, 0, "试点纸电双轨对账（并行验收报告）", &bold)?;
    let facts = [
        ("口径", ASSESSMENT_NOTE.to_string()),
        ("范围", run.scope_text.clone()),
        ("日期", format!("{} ~ {}", run.first_day, run.last_day)),
        ("对账人 / 时间", format!("{} {}", run.created_by, run.created_at)),
    ];
    for (index, (label, value)) in facts.iter().enumerate() {
        head.write_string(1 + index as u32, 0, *label)?;
        head.write_string(1 + index as u32, 1, value)?;
    }
    head.write_string_with_format(6, 0, "类别", &bold)?;
    head.write_string_with_format(6, 1, "条数", &bold)?;
    for (index, name) in CATEGORIES.iter().enumerate() {
        head.write_string(7 + index as u32, 0, *name)?;
        head.write_number(7 + index as u32, 1, summary.get(*name).copied().unwrap_or_default() as f64)?;
    }
    let detail = workbook.add_worksheet();
    detail.set_name("逐条结果")?;
    let header = ["设备编号", "设备名称", "日期", "班次", "类别", "系统判定", "纸表已填", "纸表异常项", "系统异常项"];
    for (column, title) in header.iter().enumerate() {
        detail.write_string_with_format(0, column as u16, *title, &bold)?;
    }
    for (index, row) in rows.iter().enumerate() {
        let line = 1 + index as u32;
        let cells = [
            row.code.clone(),
            row.name.clone(),
            row.biz_date.clone(),
            shift_name(&row.shift_key).to_string(),
            row.category.clone(),
            row.system_state.clone(),
            if row.paper_filled { "是" } else { "否" }.to_string(),
            row.paper_abnormal.join("、"),
            row.system_abnormal.join("、"),
        ];
        for (column, value) in cells.iter().enumerate() {
            detail.write_string(line, column as u16, value)?;
        }
    }
    Ok(workbook.save_to_buffer()?)
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
