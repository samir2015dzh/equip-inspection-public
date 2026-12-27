//! 点检模板：Excel 解析、版本发布与固化、按记录取所用版本（主系统，内网）。
//!
//! 在双端架构里的位置：模板在内网维护，现行版本经配置包下发采集端；采集端提交时回带填表所用的模板编号与版本号，
//! 摆渡导入时据此固化记录所用的版本（#10 第 2 条），数值超限按【该版本】的阈值与开闭重判，事后改模板不重算历史。
//!
//! 模板口径（业务规格 已定口径第 1 条）：按现有 Excel 模板数字化；表头前 10 行内含「点检项目」；逐项推断填法
//! （有「填法」列按列值；否则「正常范围」能解析出范围的判数值项，其余打勾项）；模板里所有项都是每班要填的日检项
//! （第 10 条：「周期」列写了周检/月检也一律按日检，不做到期校验）。
//! #20 三期起管理端上传只生成草稿，核对后才发布（template_drafts，#10 第 6 条）；本文件的 publish_version 只留给种子直接发布。
//!
//! 读 Excel 的公共函数也在这里（[`read_first_sheet_cells`] / [`read_first_sheet`]），模板导入、设备名单导入、
//! 「上次精度检测时间」导入三处共用。读出来的每一格带着它在 Excel 里是哪种格子（工单 #78③）：日期格读成日期文本
//! （之前读成序列号 42156），数值格另有标记——数值格存不住键入时末尾的 0，导入方据此提示。

use calamine::{Data, ExcelDateTime, Reader};
use chrono::{Datelike, NaiveDate};
use ei_core::item_rules::{FillKind, ItemRule, NormalRange, parse_normal_range};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

/// 表头最多在前几行里找：真实模板常有 1–3 行标题/说明，留足余量。
const TEMPLATE_HEADER_SEARCH_ROWS: usize = 10;
/// 设备名单表头最多在前几行里找。
pub const DEVICE_HEADER_SEARCH_ROWS: usize = 5;
/// 「必填」「关键安全项」列认作「是」的写法。
const YES_WORDS: [&str; 7] = ["是", "必填", "Y", "y", "1", "√", "✓"];

/// 模板里一个点检项的完整定义（版本快照里存的就是它）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemDef {
    /// 稳定编号（发布时按名称对位分配；解析阶段为 0）
    pub id: i64,
    /// 序号
    pub seq: i64,
    /// 部位
    pub part: String,
    /// 名称（模板内唯一键）
    pub name: String,
    /// 点检标准
    pub standard: String,
    /// 点检方法
    pub method: String,
    /// 填法
    pub fill_kind: FillKind,
    /// 正常范围（只数值项有）
    pub range: Option<NormalRange>,
    /// 必填（数值/文字项没填值不收，#10 第 6 条）
    pub required: bool,
    /// 关键安全项（#12 第 2 条）
    pub safety_critical: bool,
    /// 「正常范围」原文
    pub range_source: String,
}

impl ItemDef {
    /// 判定规则。
    pub fn rule(&self) -> ItemRule {
        ItemRule { fill_kind: self.fill_kind, range: self.range.clone() }
    }
}

/// Excel 格式不符合约定，内容直接展示给导入人。
#[derive(Debug)]
pub struct ExcelFormatError(pub String);

impl std::fmt::Display for ExcelFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ExcelFormatError {}

/// 日期格里的数小于它就不当日期读，按数值格处理（工单 #78③）。
/// Excel 的日期格存的是「从 1900 年起的第几天」这个数，只是显示成日期。把一列设成日期格式后只键年份或「年.月」
/// （2008、2008.5），存下的就是这个小数字，Excel 会把它显示成 1905 年的某一天——那不是导入人的本意；
/// 只有时刻的格子（8:30，存 0.35…）同样不是日期。10000 对应 1927-05-18：设备台账与检测记录不会比这更早，
/// 而四位以内的数字全在它之下。
const DATE_CELL_MIN_SERIAL: f64 = 10_000.0;

/// 一个单元格在 Excel 里是哪种格子（工单 #78③）。读成文字以后日期、数字、文字看起来可能一样，导入方要分清才能把话说对。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellKind {
    /// 空格子
    Empty,
    /// 文本格（以及是/否、公式出错这类按显示文字读的格子）：读到的就是导入人键入的字
    Text,
    /// 数值格：Excel 存的是数，不是键入的字——键入 2008.10 存下的是 2008.1，末尾的 0 找不回来
    Number,
    /// 日期格（数 + 日期格式；在 Excel 里键入 2015-6-1 默认就是）：读成 [`date_cell_text`] 的写法，这里带着日期本身
    Date(NaiveDate),
}

/// 读出来的一个单元格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetCell {
    /// 去掉首尾空白的文字
    pub text: String,
    /// 在 Excel 里是哪种格子
    pub kind: CellKind,
}

/// 日期格读成什么文字：`2015-06-01`，完整的年-月-日，不丢信息（工单 #78③，项目方 2026-12-23 定）。
/// 设备名单的「制造日期」、「上次精度检测时间」导入的日期列拿到的都是它；写法只在这一处定。
pub fn date_cell_text(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

/// 数值格读成什么文字：整数不带小数点（12 而不是 12.0），其余照 Excel 存下的数写（0.5、2008.1）。
fn number_cell_text(value: f64) -> String {
    if value.fract() == 0.0 { format!("{}", value as i64) } else { value.to_string() }
}

/// 日期格里的日期；不是日期的（时长格、只有时刻、数太小，见 [`DATE_CELL_MIN_SERIAL`]）返回 None。
fn date_in_date_cell(moment: &ExcelDateTime) -> Option<NaiveDate> {
    if !moment.is_datetime() || moment.as_f64() < DATE_CELL_MIN_SERIAL {
        return None;
    }
    let (year, month, day, ..) = moment.to_ymd_hms_milli();
    NaiveDate::from_ymd_opt(year.into(), month.into(), day.into())
}

/// 把 Excel 的一格读成文字，并记下它是哪种格子。
fn sheet_cell(data: &Data) -> SheetCell {
    let (text, kind) = match data {
        Data::Empty => (String::new(), CellKind::Empty),
        Data::DateTime(moment) => match date_in_date_cell(moment) {
            Some(date) => (date_cell_text(date), CellKind::Date(date)),
            None => (number_cell_text(moment.as_f64()), CellKind::Number),
        },
        // 少数文件把日期存成 ISO 文字（2015-06-01T00:00:00）：开头十个字是日期就按日期格读，否则原样当文字
        Data::DateTimeIso(text) => match text.get(..10).and_then(|head| NaiveDate::parse_from_str(head, "%Y-%m-%d").ok()) {
            Some(date) => (date_cell_text(date), CellKind::Date(date)),
            None => (text.trim().to_string(), CellKind::Text),
        },
        Data::Float(value) => (number_cell_text(*value), CellKind::Number),
        Data::Int(value) => (value.to_string(), CellKind::Number),
        other => (other.to_string().trim().to_string(), CellKind::Text),
    };
    SheetCell { text, kind }
}

/// 读出第一个工作表的全部行，每一格带着它在 Excel 里是哪种格子（工单 #78③）。
pub fn read_first_sheet_cells(bytes: &[u8]) -> Result<Vec<Vec<SheetCell>>, ExcelFormatError> {
    let mut workbook = calamine::open_workbook_auto_from_rs(Cursor::new(bytes.to_vec()))
        .map_err(|e| ExcelFormatError(format!("无法读取 Excel 文件（需要 .xlsx 格式）：{e}")))?;
    let range = workbook
        .worksheet_range_at(0)
        .ok_or_else(|| ExcelFormatError("Excel 文件里没有工作表".into()))?
        .map_err(|e| ExcelFormatError(format!("无法读取 Excel 工作表：{e}")))?;
    Ok(range.rows().map(|row| row.iter().map(sheet_cell).collect()).collect())
}

/// 读出第一个工作表的全部行，只要文字（日期格是 [`date_cell_text`] 的写法）。用不着分格子种类的导入用这个。
pub fn read_first_sheet(bytes: &[u8]) -> Result<Vec<Vec<String>>, ExcelFormatError> {
    Ok(read_first_sheet_cells(bytes)?.into_iter().map(|row| row.into_iter().map(|cell| cell.text).collect()).collect())
}

/// 点检模板里一格的文字。模板没有哪一列该是日期：出现日期格，只可能是 Excel 把「1-3」「3/5」这类写法自动改成了日期
/// （存成当年 1 月 3 日）。这样的格子写成「2026年1月3日（Excel 日期格）」：管理员在核对页一眼看得出是 Excel 改的；
/// 更要紧的是不能用 [`date_cell_text`] 的「2026-01-03」——落在「正常范围」列会被认成「2026 到 1」的范围。
/// 现在这个写法带数字又认不出范围，核对页照「没认出范围」提示管理员手填上下限（工单 #76①、#78③）。
fn template_cell_text(cell: SheetCell) -> String {
    match cell.kind {
        CellKind::Date(date) => format!("{}年{}月{}日（Excel 日期格）", date.year(), date.month(), date.day()),
        CellKind::Empty | CellKind::Text | CellKind::Number => cell.text,
    }
}

fn column_map(header: &[String]) -> std::collections::HashMap<String, usize> {
    header.iter().enumerate().filter(|(_, t)| !t.is_empty()).map(|(i, t)| (t.clone(), i)).collect()
}

fn cell(row: &[String], columns: &std::collections::HashMap<String, usize>, name: &str) -> String {
    columns.get(name).and_then(|i| row.get(*i)).cloned().unwrap_or_default()
}

/// 解析点检表模板，返回（模板名, 点检项列表）。规则见模块说明。
pub fn parse_template(bytes: &[u8], fallback_title: &str) -> Result<(String, Vec<ItemDef>), ExcelFormatError> {
    let rows: Vec<Vec<String>> = read_first_sheet_cells(bytes)?.into_iter().map(|row| row.into_iter().map(template_cell_text).collect()).collect();
    let mut title = None;
    let mut header = None;
    for (index, row) in rows.iter().take(TEMPLATE_HEADER_SEARCH_ROWS).enumerate() {
        if title.is_none() {
            title = row.iter().find(|t| t.contains("点检表")).cloned();
        }
        if row.iter().any(|t| t == "点检项目") {
            header = Some(index);
            break;
        }
    }
    let header = header.ok_or_else(|| ExcelFormatError("未找到表头行（前 10 行内需要有一行包含「点检项目」）".into()))?;
    let columns = column_map(&rows[header]);
    let mut items = Vec::new();
    for row in &rows[header + 1..] {
        let name = cell(row, &columns, "点检项目");
        if name.is_empty() {
            continue;
        }
        let range_source = cell(row, &columns, "正常范围");
        let normal_range = parse_normal_range(&range_source);
        let fill_kind = FillKind::from_chinese(&cell(row, &columns, "填法"))
            .unwrap_or(if normal_range.is_some() { FillKind::Numeric } else { FillKind::Check });
        items.push(ItemDef {
            id: 0,
            seq: items.len() as i64 + 1,
            part: cell(row, &columns, "点检部位"),
            name,
            standard: cell(row, &columns, "点检标准"),
            method: cell(row, &columns, "点检方法"),
            fill_kind,
            range: if fill_kind == FillKind::Numeric { normal_range } else { None },
            required: YES_WORDS.contains(&cell(row, &columns, "必填").as_str()),
            safety_critical: YES_WORDS.contains(&cell(row, &columns, "关键安全项").as_str()),
            range_source,
        });
    }
    if items.is_empty() {
        return Err(ExcelFormatError("表头下面没有读到任何点检项".into()));
    }
    let mut names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    names.sort();
    let duplicated: Vec<&str> = names.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
    if !duplicated.is_empty() {
        // 点检项名称是模板内的唯一键（改版时靠它保留历史记录的对应关系），不能重名
        return Err(ExcelFormatError(format!("点检项目名称重复：{}", duplicated.join("、"))));
    }
    Ok((title.unwrap_or_else(|| fallback_title.to_string()), items))
}

/// 发布结果。
pub struct Published {
    /// 模板编号
    pub template_id: i64,
    /// 版本号
    pub version: i64,
    /// 是否真的生成了新版本（seed 遇到内容相同时不生成）
    pub created: bool,
    /// 变更说明
    pub change_summary: String,
}

/// 两个版本的差异说明（新增/删除/改动的点检项）。
pub fn change_summary(before: &[ItemDef], after: &[ItemDef]) -> String {
    let added: Vec<&str> = after.iter().filter(|a| !before.iter().any(|b| b.id == a.id)).map(|a| a.name.as_str()).collect();
    let removed: Vec<&str> = before.iter().filter(|b| !after.iter().any(|a| a.id == b.id)).map(|b| b.name.as_str()).collect();
    let changed: Vec<&str> = after
        .iter()
        .filter(|a| before.iter().any(|b| b.id == a.id && *b != **a))
        .map(|a| a.name.as_str())
        .collect();
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("新增 {}", added.join("、")));
    }
    if !removed.is_empty() {
        parts.push(format!("删除 {}", removed.join("、")));
    }
    if !changed.is_empty() {
        parts.push(format!("改动 {}", changed.join("、")));
    }
    if parts.is_empty() { "内容与上一版相同（重新发布）".into() } else { parts.join("；") }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 rust_xlsxwriter 造一份模板 Excel。
    pub fn template_xlsx(rows: &[[&str; 7]]) -> Vec<u8> {
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.write_string(0, 0, "数控车床日常点检表").expect("写");
        for (c, h) in ["序号", "点检部位", "点检项目", "点检标准", "点检方法", "周期", "正常范围"].iter().enumerate() {
            sheet.write_string(1, c as u16, *h).expect("写");
        }
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                sheet.write_string(r as u32 + 2, c as u16, *v).expect("写");
            }
        }
        workbook.save_to_buffer().expect("保存")
    }

    #[test]
    fn 模板解析推断填法与范围() {
        let bytes = template_xlsx(&[
            ["1", "主轴", "主轴运转声音", "无异响", "耳听", "日检", ""],
            ["2", "液压", "液压系统压力", "压力稳定", "看表", "周检", "0.4–0.6 MPa"],
        ]);
        let (title, items) = parse_template(&bytes, "x").expect("解析");
        assert_eq!(title, "数控车床日常点检表");
        assert_eq!(items[0].fill_kind, FillKind::Check);
        assert_eq!(items[1].fill_kind, FillKind::Numeric);
        assert_eq!(items[1].range.as_ref().and_then(|r| r.high), Some(0.6));
        assert!(parse_template(b"not excel", "x").is_err());
    }
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
