//! 年度点检汇总（工单 #61；版式照模板《设备点检表汇总计算》的事业部明细、「汇总统计」与《设备点检表汇总计算》的「年度统计」）。
//!
//! 一个工作簿里依次是：各事业部明细（每月运行/维修/停机三列 × 12 月，全年合计与三个率）、汇总统计（每月十列 + 全年）、
//! 年度统计（各事业部逐月完好率、利用率）、工时未填（逐台逐月的班次数与折合工时）、填报说明（口径与要核对的设备）。月份是点检月（上月 21 日–本月 20 日）。
//!
//! 公式口径照模板：故障停机率 = 维修 ÷（运行 + 维修）；完好率 = 1 − 故障停机率；利用率 = 运行 ÷（运行 + 维修 + 停运）；
//! 停运台数 = 停运格里写「停运」的台数，考核台数 = 当月应检台数 − 停运台数，点检完成率 = 点检台数 ÷ 考核台数。
//! 与模板不同的一处：模板的点检台数与考核台数是同一个算式，完成率恒为 100%；这里点检台数取当月真有点检记录的台数。
//! 行车等起重设备照模板另起一块，工时计入合计、不计台数（模板的台数公式只数第一块）。模板全年合计列有坏引用（#REF!），
//! 这里按「汇总统计」全年列的写法把 12 个月都加上。
//!
//! 交了点检没填工时的班次不算停运（工单 #68），另开「工时未填」一张表列出，不动模板的列；利用率的分母里也就没有这些班次。
//! 整月没填过工时的设备，该月留空，并在「填报说明」里点名。

use super::hours::MonthHours;
use super::{at, boxed, new_sheet, number_or_blank, plain, sheet_ref};
use crate::device_profile::DeviceProfile;
use crate::devices::{Device, STATUS_IN_USE};
use crate::monthly_package::unique_sheet_name;
use rust_xlsxwriter::{Color, ConditionalFormatCell, ConditionalFormatCellRule, Format, FormatAlign, Workbook, Worksheet, XlsxError};

const FONT: &str = "宋体";
/// 三个率一栏的底色（模板 92D050）。
const RATE_COLOR: u32 = 0x92D050;
/// 完好率低于它的标红（模板条件格式 0.9677）。
const INTACT_ALERT: f64 = 0.9677;
/// 专项维保标记（汇总表里写在编号后面，模板用 ★）。
pub const STAR: char = '★';
/// 停运格写的字，台数统计按它数。
pub const STOPPED: &str = "停运";
const MONTH_NAMES: [&str; 12] = ["一月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "十一月", "十二月"];
/// 明细表：月份从 H 列起，每月三列；全年合计从 AS 列起。
const MONTH_COLUMN: u16 = 7;
const YEAR_COLUMN: u16 = 44;
/// 汇总统计：每月十列，从 B 列起；全年运行时间在 DT 列。
const BLOCK: u16 = 10;
const SUMMARY_YEAR_COLUMN: u16 = 123;
const SUMMARY_SHEET: &str = "汇总统计";
const YEAR_SHEET: &str = "年度统计";
const NOTE_SHEET: &str = "填报说明";
const UNFILLED_SHEET: &str = "工时未填";

/// 一台设备全年。
pub struct SummaryDevice {
    /// 设备档案
    pub device: Device,
    /// 型号规格等
    pub profile: DeviceProfile,
    /// 今天的设备状态
    pub status: String,
    /// 逐月工时；None = 该点检月还没开始
    pub months: [Option<MonthHours>; 12],
}

impl SummaryDevice {
    /// 起重设备（行车）：照模板另起一块，不计台数。
    fn is_crane(&self) -> bool {
        self.device.category.contains("起重") || self.device.category.contains("行车")
    }
}

/// 一个事业部。
pub struct SummaryDivision {
    /// 事业部
    pub division: String,
    /// 设备（按编号）
    pub devices: Vec<SummaryDevice>,
}

/// 明细表里供汇总统计引用的两行。
struct DetailRefs {
    sheet: String,
    hours_row: u32,
    count_row: u32,
}

fn rate_format() -> Format {
    boxed("Arial", 10.0).set_text_wrap().set_num_format("0.00%").set_background_color(Color::RGB(RATE_COLOR))
}

/// 三个率的公式，分母为 0（还没有数）时写空。
fn rate_formulas(run: &str, repair: &str, stop: &str) -> [String; 3] {
    [
        format!("=IF({run}+{repair}=0,\"\",{repair}/({run}+{repair}))"),
        format!("=IF({run}+{repair}=0,\"\",1-{repair}/({run}+{repair}))"),
        format!("=IF({run}+{repair}+{stop}=0,\"\",{run}/({run}+{repair}+{stop})*100%)"),
    ]
}

/// 出表。
/// retention_notice：部分月份的点检记录已按保留期清理时的提示。
pub fn workbook(year: i32, divisions: &[SummaryDivision], retention_notice: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let mut used = vec![SUMMARY_SHEET.to_string(), YEAR_SHEET.to_string(), UNFILLED_SHEET.to_string(), NOTE_SHEET.to_string()];
    let mut refs = Vec::new();
    for division in divisions {
        let name = unique_sheet_name(&division.division, &mut used);
        let sheet = new_sheet(&mut workbook, &name)?;
        refs.push(write_detail(sheet, name, division)?);
    }
    write_summary(new_sheet(&mut workbook, SUMMARY_SHEET)?, divisions, &refs)?;
    write_year(new_sheet(&mut workbook, YEAR_SHEET)?, year, divisions)?;
    write_unfilled(new_sheet(&mut workbook, UNFILLED_SHEET)?, divisions)?;
    write_notes(new_sheet(&mut workbook, NOTE_SHEET)?, year, divisions, retention_notice)?;
    Ok(workbook.save_to_buffer()?)
}

fn write_detail(sheet: &mut Worksheet, name: String, division: &SummaryDivision) -> Result<DetailRefs, XlsxError> {
    let head = boxed(FONT, 10.0).set_text_wrap();
    let text = boxed(FONT, 10.0).set_text_wrap().set_align(FormatAlign::Left);
    let value = boxed(FONT, 12.0);
    let rate = rate_format();
    let rate_head = boxed("SimSun", 10.0).set_text_wrap().set_background_color(Color::RGB(RATE_COLOR));
    for (column, width) in [4.5, 12.0, 16.25, 14.0, 9.0, 9.0, 9.0].iter().enumerate() {
        sheet.set_column_width(column as u16, *width)?;
    }
    // 班次、设备状态、备注三列模板里是隐藏的
    for column in 4..=6 {
        sheet.set_column_hidden(column)?;
    }
    for (column, header) in ["序号", "设备编号", "设备名称", "型 号 规 格", "班次", "设备状态", "备注"].iter().enumerate() {
        sheet.write_string_with_format(0, column as u16, *header, &head)?;
        sheet.write_blank(1, column as u16, &head)?;
    }
    sheet.set_row_height(0, 24)?.set_row_height(1, 24)?;
    for (month, month_name) in MONTH_NAMES.iter().enumerate() {
        let column = MONTH_COLUMN + month as u16 * 3;
        sheet.merge_range(0, column, 0, column + 2, month_name, &head)?;
        for (offset, header) in ["运行时间", "维修时间", "停机时间"].iter().enumerate() {
            sheet.write_string_with_format(1, column + offset as u16, *header, &head)?;
        }
    }
    sheet.merge_range(0, YEAR_COLUMN, 0, YEAR_COLUMN + 5, "全年", &head)?;
    for (offset, header) in ["运行时间", "维修时间", "停机时间", "设备故障停机率 ", "完好率", "利用率"].iter().enumerate() {
        sheet.write_string_with_format(1, YEAR_COLUMN + offset as u16, *header, if offset < 3 { &head } else { &rate_head })?;
    }
    // 一行的全年合计与三个率
    let year_cells = |sheet: &mut Worksheet, row: u32| -> Result<(), XlsxError> {
        for offset in 0..3u16 {
            // 用 SUM 逐格列出：停运格可能是文字，直接相加会出 #VALUE!
            let cells: Vec<String> = (0..12u16).map(|m| at(row, MONTH_COLUMN + m * 3 + offset)).collect();
            sheet.write_formula_with_format(row, YEAR_COLUMN + offset, format!("=SUM({})", cells.join(",")).as_str(), &value)?;
        }
        let [run, repair, stop] = [0, 1, 2].map(|o| at(row, YEAR_COLUMN + o));
        for (offset, formula) in rate_formulas(&run, &repair, &stop).iter().enumerate() {
            sheet.write_formula_with_format(row, YEAR_COLUMN + 3 + offset as u16, formula.as_str(), &rate)?;
        }
        Ok(())
    };
    let (main, cranes): (Vec<&SummaryDevice>, Vec<&SummaryDevice>) = division.devices.iter().partition(|d| !d.is_crane());
    let mut row = 2;
    let mut sum_rows = Vec::new();
    let main_first = row;
    for block in [&main, &cranes] {
        // 第一块没有设备也留合计行，供汇总统计引用；没有起重设备就不出第二块
        if block.is_empty() && !sum_rows.is_empty() {
            continue;
        }
        let first = row;
        for (index, item) in block.iter().enumerate() {
            sheet.write_number_with_format(row, 0, index as f64 + 1.0, &head)?;
            let code = if item.profile.special_care { format!("{}{STAR}", item.device.code) } else { item.device.code.clone() };
            sheet.write_string_with_format(row, 1, code, &text)?;
            sheet.write_string_with_format(row, 2, &item.device.name, &text)?;
            sheet.write_string_with_format(row, 3, &item.profile.model, &text)?;
            sheet.write_blank(row, 4, &text)?;
            sheet.write_string_with_format(row, 5, if item.status == STATUS_IN_USE { "" } else { &item.status }, &text)?;
            sheet.write_blank(row, 6, &text)?;
            for (month, hours) in item.months.iter().enumerate() {
                let column = MONTH_COLUMN + month as u16 * 3;
                match hours {
                    Some(hours) if hours.stopped && !hours.has_data() => {
                        sheet.write_number_with_format(row, column, 0.0, &value)?;
                        sheet.write_number_with_format(row, column + 1, 0.0, &value)?;
                        sheet.write_string_with_format(row, column + 2, STOPPED, &value)?;
                    }
                    Some(hours) if hours.has_data() => {
                        for (offset, number) in [hours.run, hours.repair, hours.stop()].iter().enumerate() {
                            number_or_blank(sheet, row, column + offset as u16, Some(*number), &value)?;
                        }
                    }
                    _ => {
                        for offset in 0..3 {
                            number_or_blank(sheet, row, column + offset, None, &value)?;
                        }
                    }
                }
            }
            year_cells(sheet, row)?;
            row += 1;
        }
        for column in 0..MONTH_COLUMN {
            sheet.write_blank(row, column, &text)?;
        }
        sheet.write_string_with_format(row, 1, "合计", &text)?;
        for column in MONTH_COLUMN..MONTH_COLUMN + 36 {
            // 整块没有设备时写 0
            let formula = if row > first { format!("=SUM({}:{})", at(first, column), at(row - 1, column)) } else { "=0".into() };
            sheet.write_formula_with_format(row, column, formula.as_str(), &value)?;
        }
        year_cells(sheet, row)?;
        sum_rows.push(row);
        // 两块之间空一行（模板如此）
        row += 2;
    }
    // 两块合计相加
    let hours_row = row - 1;
    for column in MONTH_COLUMN..MONTH_COLUMN + 36 {
        let cells: Vec<String> = sum_rows.iter().rev().map(|r| at(*r, column)).collect();
        sheet.write_formula_with_format(hours_row, column, format!("={}", cells.join("+")).as_str(), &value)?;
    }
    year_cells(sheet, hours_row)?;
    // 台数：考核 = 当月应检 − 停运；点检 = 当月有点检记录的
    let count_row = hours_row + 3;
    let count_last = main_first + main.len().max(1) as u32 - 1;
    for month in 0..12u16 {
        let column = MONTH_COLUMN + month * 3;
        for (offset, header) in ["点检台数", "考核台数", "停运台数"].iter().enumerate() {
            sheet.write_string_with_format(count_row - 1, column + offset as u16, *header, &head)?;
        }
        let stop = at(count_row, column + 2);
        let count = |pick: fn(&MonthHours) -> bool| main.iter().filter(|d| d.months[month as usize].as_ref().is_some_and(pick)).count();
        sheet.write_number_with_format(count_row, column, count(|h| h.done_shifts > 0) as f64, &value)?;
        sheet.write_formula_with_format(count_row, column + 1, format!("={}-{stop}", count(|h| h.shifts > 0)).as_str(), &value)?;
        let range = format!("{}:{}", at(main_first, column + 2), at(count_last, column + 2));
        sheet.write_formula_with_format(count_row, column + 2, format!("=COUNTIFS({range},\"*{STOPPED}*\")").as_str(), &value)?;
    }
    sheet.set_freeze_panes(2, 4)?;
    sheet.set_portrait().set_paper_size(super::PAPER_A4).set_repeat_rows(0, 1)?;
    sheet.set_margins(0.75, 0.75, 1.0, 1.0, 0.5, 0.5);
    Ok(DetailRefs { sheet: name, hours_row, count_row })
}

/// 汇总统计里第 month 个月（从 0 数）那十列的起始列。
fn block_column(month: u16) -> u16 {
    1 + month * BLOCK
}

fn write_summary(sheet: &mut Worksheet, divisions: &[SummaryDivision], refs: &[DetailRefs]) -> Result<(), XlsxError> {
    let head = boxed("SimSun", 10.0).set_text_wrap();
    let rate_head = head.clone().set_background_color(Color::RGB(RATE_COLOR));
    let label = head.clone().set_bold();
    let value = boxed(FONT, 12.0);
    let rate = rate_format();
    sheet.set_column_range_width(0, SUMMARY_YEAR_COLUMN + 5, 8.38)?;
    sheet.write_string_with_format(0, 0, "设备点检汇总信息", &boxed(FONT, 10.0))?;
    sheet.write_string_with_format(1, 0, "单 位 ", &head)?;
    sheet.set_row_height(1, 30)?;
    const HEADERS: [&str; 10] =
        ["考核台数", "点检台数", "停运台数", "点检完成率", "运行时间（h) ", "维修时间（h) ", "停运时间(h) ", "设备故障停机率 ", "完好率", "利用率"];
    let is_rate = |offset: usize| offset == 3 || offset >= 7;
    for month in 0..12u16 {
        let column = block_column(month);
        sheet.merge_range(0, column, 0, column + BLOCK - 1, &format!("{}月", month + 1), &boxed(FONT, 10.0))?;
        for (offset, header) in HEADERS.iter().enumerate() {
            sheet.write_string_with_format(1, column + offset as u16, *header, if is_rate(offset) { &rate_head } else { &head })?;
        }
    }
    sheet.merge_range(0, SUMMARY_YEAR_COLUMN, 0, SUMMARY_YEAR_COLUMN + 5, "全年", &boxed(FONT, 10.0))?;
    for (offset, header) in HEADERS[4..].iter().enumerate() {
        sheet.write_string_with_format(1, SUMMARY_YEAR_COLUMN + offset as u16, *header, if offset >= 3 { &rate_head } else { &head })?;
    }
    let total = 2 + divisions.len() as u32;
    for row in 2..=total {
        sheet.set_row_height(row, 30)?;
        let index = (row - 2) as usize;
        let name = divisions.get(index).map(|d| d.division.as_str()).unwrap_or("合计");
        sheet.write_string_with_format(row, 0, name, &label)?;
        for month in 0..12u16 {
            let column = block_column(month);
            let detail = MONTH_COLUMN + month * 3;
            // 明细表的列次序是「点检台数、考核台数、停运台数」，这里是「考核台数、点检台数、停运台数」
            for (offset, source) in [(0, 1), (1, 0), (2, 2), (4, 0), (5, 1), (6, 2)] {
                let formula = match refs.get(index) {
                    Some(r) => {
                        let source_row = if offset < 3 { r.count_row } else { r.hours_row };
                        format!("={}{}", sheet_ref(&r.sheet), at(source_row, detail + source))
                    }
                    None if total > 2 => format!("=SUM({}:{})", at(2, column + offset), at(total - 1, column + offset)),
                    None => "=0".into(),
                };
                sheet.write_formula_with_format(row, column + offset, formula.as_str(), &value)?;
            }
            let (assessed, checked) = (at(row, column), at(row, column + 1));
            sheet.write_formula_with_format(row, column + 3, format!("=IF({assessed}=0,\"\",{checked}/{assessed}*100%)").as_str(), &rate)?;
            let [run, repair, stop] = [4, 5, 6].map(|o| at(row, column + o));
            for (offset, formula) in rate_formulas(&run, &repair, &stop).iter().enumerate() {
                sheet.write_formula_with_format(row, column + 7 + offset as u16, formula.as_str(), &rate)?;
            }
        }
        for offset in 0..3u16 {
            let cells: Vec<String> = (0..12u16).map(|m| at(row, block_column(m) + 4 + offset)).collect();
            sheet.write_formula_with_format(row, SUMMARY_YEAR_COLUMN + offset, format!("={}", cells.join("+")).as_str(), &value)?;
        }
        let [run, repair, stop] = [0, 1, 2].map(|o| at(row, SUMMARY_YEAR_COLUMN + o));
        for (offset, formula) in rate_formulas(&run, &repair, &stop).iter().enumerate() {
            sheet.write_formula_with_format(row, SUMMARY_YEAR_COLUMN + 3 + offset as u16, formula.as_str(), &rate)?;
        }
    }
    sheet.set_freeze_panes(2, 1)?;
    sheet.set_portrait().set_paper_size(super::PAPER_A4);
    sheet.set_margins(0.75, 0.75, 1.0, 1.0, 0.5, 0.5);
    Ok(())
}

fn write_year(sheet: &mut Worksheet, year: i32, divisions: &[SummaryDivision]) -> Result<(), XlsxError> {
    let cell = boxed(FONT, 12.0);
    let rate = cell.clone().set_num_format("0.00%");
    sheet.set_column_width(0, 18)?;
    sheet.set_row_height(0, 14.25)?.set_row_height(1, 14.25)?;
    sheet.merge_range(0, 0, 1, 14, &format!("{year}年"), &boxed(FONT, 20.0).set_bold())?;
    sheet.write_blank(2, 0, &cell)?;
    sheet.write_blank(2, 1, &cell)?;
    for month in 1..=12u16 {
        sheet.write_number_with_format(2, month + 1, month as f64, &cell)?;
    }
    sheet.write_string_with_format(2, 14, "汇总", &cell)?;
    let alert = Format::new().set_font_color(Color::RGB(0x9C0006)).set_background_color(Color::RGB(0xFFC7CE));
    let source = sheet_ref(SUMMARY_SHEET);
    for index in 0..=divisions.len() {
        let row = 3 + index as u32 * 2;
        let summary_row = 2 + index as u32;
        let name = divisions.get(index).map(|d| d.division.as_str()).unwrap_or("合计");
        sheet.merge_range(row, 0, row + 1, 0, name, &cell.clone().set_text_wrap())?;
        for (offset, header) in ["完好率", "利用率"].iter().enumerate() {
            let line = row + offset as u32;
            sheet.write_string_with_format(line, 1, *header, &cell)?;
            for month in 0..12u16 {
                let from = at(summary_row, block_column(month) + 8 + offset as u16);
                sheet.write_formula_with_format(line, month + 2, format!("={source}{from}").as_str(), &rate)?;
            }
            let from = at(summary_row, SUMMARY_YEAR_COLUMN + 4 + offset as u16);
            sheet.write_formula_with_format(line, 14, format!("={source}{from}").as_str(), &rate)?;
        }
        let low = ConditionalFormatCell::new().set_rule(ConditionalFormatCellRule::LessThan(INTACT_ALERT)).set_format(alert.clone());
        sheet.add_conditional_format(row, 2, row, 14, &low)?;
    }
    let total = 2 + divisions.len() as u32;
    let row = 3 + (divisions.len() as u32 + 1) * 2;
    for (offset, header) in ["公司完好率", "公司利用率"].iter().enumerate() {
        let line = row + offset as u32;
        sheet.write_string_with_format(line, 0, *header, &cell)?;
        let from = at(total, SUMMARY_YEAR_COLUMN + 4 + offset as u16);
        sheet.write_formula_with_format(line, 1, format!("={source}{from}").as_str(), &rate)?;
    }
    sheet.set_landscape().set_paper_size(super::PAPER_A4).set_print_fit_to_pages(1, 0);
    sheet.set_margins(0.7, 0.7, 0.75, 0.75, 0.3, 0.3);
    Ok(())
}

/// 工时未填：逐台逐月的班次数与折合工时，只列有这种班次的设备。
fn write_unfilled(sheet: &mut Worksheet, divisions: &[SummaryDivision]) -> Result<(), XlsxError> {
    let head = boxed(FONT, 10.0).set_text_wrap();
    let text = boxed(FONT, 10.0).set_text_wrap().set_align(FormatAlign::Left);
    let value = boxed(FONT, 11.0);
    for (column, header) in ["事业部", "设备编号", "设备名称"].iter().enumerate() {
        sheet.set_column_width(column as u16, 16)?;
        sheet.merge_range(0, column as u16, 1, column as u16, header, &head)?;
    }
    // 每月两列，从 D 列起；第 13 块是全年
    let block = |month: usize| 3 + month as u16 * 2;
    for (index, name) in MONTH_NAMES.iter().copied().chain(["全年"]).enumerate() {
        sheet.merge_range(0, block(index), 0, block(index) + 1, name, &head)?;
        for (offset, header) in ["班次数", "折合工时(h)"].iter().enumerate() {
            sheet.write_string_with_format(1, block(index) + offset as u16, *header, &head)?;
        }
    }
    sheet.set_row_height(1, 27)?;
    let mut row = 2;
    for division in divisions {
        for item in &division.devices {
            if !item.months.iter().flatten().any(|h| h.asked && h.unfilled_shifts > 0) {
                continue;
            }
            for (column, name) in [&division.division, &item.device.code, &item.device.name].iter().enumerate() {
                sheet.write_string_with_format(row, column as u16, name.as_str(), &text)?;
            }
            for (month, hours) in item.months.iter().enumerate() {
                let numbers = hours.as_ref().filter(|h| h.asked).map(|h| [h.unfilled_shifts as f64, h.unfilled]);
                for offset in 0..2 {
                    number_or_blank(sheet, row, block(month) + offset as u16, numbers.map(|n| n[offset]), &value)?;
                }
            }
            for offset in 0..2u16 {
                let cells: Vec<String> = (0..12).map(|m| at(row, block(m) + offset)).collect();
                sheet.write_formula_with_format(row, block(12) + offset, format!("=SUM({})", cells.join(",")).as_str(), &value)?;
            }
            row += 1;
        }
    }
    if row == 2 {
        sheet.write_string_with_format(row, 0, "没有", &text)?;
    }
    sheet.set_freeze_panes(2, 3)?;
    sheet.set_landscape().set_paper_size(super::PAPER_A4).set_repeat_rows(0, 1)?.set_print_fit_to_pages(1, 0);
    Ok(())
}

/// 要核对的情况按设备列一行：(事业部, 编号, 名称, 情况)。
fn problems(divisions: &[SummaryDivision]) -> Vec<(String, String, String, String)> {
    let months = |item: &SummaryDevice, pick: &dyn Fn(&MonthHours) -> bool| -> String {
        let list: Vec<String> =
            item.months.iter().enumerate().filter(|(_, h)| h.as_ref().is_some_and(pick)).map(|(m, _)| format!("{}月", m + 1)).collect();
        list.join("、")
    };
    let mut found = Vec::new();
    for division in divisions {
        for item in &division.devices {
            let missing = months(item, &|h| h.shifts > 0 && !h.has_data() && !h.stopped);
            let over = months(item, &|h| h.overfilled());
            for (list, what) in [(missing, "没有填过运行/维修时间，该月留空"), (over, "填的运行 + 维修时间超过应有工时，停运时间按 0，请核对")] {
                if !list.is_empty() {
                    found.push((division.division.clone(), item.device.code.clone(), item.device.name.clone(), format!("{list}：{what}")));
                }
            }
        }
    }
    found
}

fn write_notes(sheet: &mut Worksheet, year: i32, divisions: &[SummaryDivision], retention_notice: Option<&str>) -> Result<(), XlsxError> {
    for (column, width) in [22.0, 16.0, 22.0, 80.0].iter().enumerate() {
        sheet.set_column_width(column as u16, *width)?;
    }
    let left = plain(FONT, 11.0).set_align(FormatAlign::Left);
    let mut lines = vec![
        format!("{year} 年各月都是点检月：上月 21 日至本月 20 日。还没开始的月份留空，当前月只算到已下班的班次。"),
        "运行时间、维修时间：每日点检里填的数，取当前版记录，下班前单独补填的以后填的为准（点检表模板里名为「运行时间」「维修时间」、填法为数值的点检项）。".into(),
        "停运时间 = 当月应检班次数 × 每班工作时间 − 工时未填 − 运行时间 − 维修时间；每班工作时间在「日/周/月报」页设置。漏检的班次算进停运时间。".into(),
        "交了点检、到下班后 2 小时还没填工时的班次单列在「工时未填」表里，不算停运；利用率 = 运行 ÷（运行 + 维修 + 停运），这些班次不在里面。".into(),
        "考核台数 = 当月应检的台数 − 停运台数，点检台数 = 当月有点检记录的台数。整月闲置/封存/停运的设备写「停运」；起重设备（行车）的工时计入合计，不计台数。".into(),
        "合计与各项比率是公式：打开后显示空白的，点「启用编辑」就会算出来。".into(),
        "列当年用过的设备，归在现在所属的事业部；年中停用（报废）的照列，停用以后的月份留空，不算停运。".into(),
    ];
    lines.extend(retention_notice.map(str::to_string));
    for (row, line) in lines.iter().enumerate() {
        sheet.write_string_with_format(row as u32, 0, line, &left)?;
    }
    let first = lines.len() as u32 + 1;
    let cell = boxed(FONT, 11.0).set_align(FormatAlign::Left).set_text_wrap();
    for (column, header) in ["事业部", "设备编号", "设备名称", "要核对的情况"].iter().enumerate() {
        sheet.write_string_with_format(first, column as u16, *header, &cell.clone().set_bold())?;
    }
    let found = problems(divisions);
    for (index, (division, code, name, what)) in found.iter().enumerate() {
        for (column, value) in [division, code, name, what].iter().enumerate() {
            sheet.write_string_with_format(first + 1 + index as u32, column as u16, value.as_str(), &cell)?;
        }
    }
    if found.is_empty() {
        sheet.write_string_with_format(first + 1, 0, "没有", &cell)?;
    }
    Ok(())
}
