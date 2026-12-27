//! 年度一二级保养统计（工单 #61；版式照模板《设备一二级保养统计版》）：每个事业部一张表，另有 Sheet1（一级保养）、
//! Sheet2（二级保养）两张「编号 → 月份」底表，月份列照模板用 VLOOKUP 从底表取，右侧「一保合计」按月 COUNTIF。
//!
//! 数据来源：系统只记计划、不记执行（项目方 2026-12-13 定执行回填「放着待做」），所以月份取**已上报计划**的月份；
//! 「需做」取一级保养年度指标，没设的留空。同一台一年排了不止一次的，月份列照模板口径只显示最早一次，其余写进备注。

use super::{at, boxed, new_sheet, plain};
use rust_xlsxwriter::{FormatAlign, Workbook, Worksheet, XlsxError};

/// 一级、二级保养底表的表名（模板如此命名，公式按它引用）。
const LEVEL1_SHEET: &str = "Sheet1";
const LEVEL2_SHEET: &str = "Sheet2";
const FONT: &str = "宋体";
/// 「一保合计」块所在列（J、K）。
const TOTAL_COLUMN: u16 = 9;

/// 一台设备。
#[derive(Debug, Clone, Default)]
pub struct StatsDevice {
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 型号规格
    pub model: String,
    /// 当年一级保养排在哪几个月（从早到晚）
    pub level1: Vec<u32>,
    /// 二级保养
    pub level2: Vec<u32>,
}

impl StatsDevice {
    /// 备注：排了不止一次的，列出月份列没显示的那几次。
    fn note(&self) -> String {
        let more = |name: &str, months: &[u32]| {
            let rest: Vec<String> = months.iter().skip(1).map(|m| format!("{m}月")).collect();
            (!rest.is_empty()).then(|| format!("{name}另有 {}", rest.join("、")))
        };
        [more("一保", &self.level1), more("二保", &self.level2)].into_iter().flatten().collect::<Vec<_>>().join("；")
    }
}

/// 一个事业部。
#[derive(Debug, Clone, Default)]
pub struct StatsDivision {
    /// 事业部
    pub division: String,
    /// 一级保养年度指标
    pub target: Option<i64>,
    /// 设备（按编号）
    pub devices: Vec<StatsDevice>,
}

/// 出表。
pub fn workbook(year: i32, divisions: &[StatsDivision]) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let mut used = vec![LEVEL1_SHEET.to_string(), LEVEL2_SHEET.to_string()];
    for division in divisions {
        let sheet = new_sheet(&mut workbook, &crate::monthly_package::unique_sheet_name(&division.division, &mut used))?;
        write_division(sheet, year, division)?;
    }
    for (name, pick) in [(LEVEL1_SHEET, true), (LEVEL2_SHEET, false)] {
        let sheet = new_sheet(&mut workbook, name)?;
        let mut row = 0;
        for device in divisions.iter().flat_map(|d| &d.devices) {
            let months = if pick { &device.level1 } else { &device.level2 };
            if let Some(first) = months.first() {
                sheet.write_string(row, 0, &device.code)?;
                sheet.write_number(row, 1, *first as f64)?;
                row += 1;
            }
        }
    }
    Ok(workbook.save_to_buffer()?)
}

fn write_division(sheet: &mut Worksheet, year: i32, division: &StatsDivision) -> Result<(), XlsxError> {
    let cell = boxed(FONT, 11.0);
    for (column, width) in [6.75, 14.25, 16.25, 22.62, 12.0, 12.0, 9.0, 9.0, 15.25, 15.25, 9.0].iter().enumerate() {
        sheet.set_column_width(column as u16, *width)?;
    }
    // 班次、设备状态两列模板里是隐藏的
    sheet.set_column_hidden(6)?.set_column_hidden(7)?;
    let headers = ["序号", "设备编号", "设备名称", "型 号 规 格", "月份（二保）", "月份（一保）", "班次", "设备状态", "备注"];
    for (column, header) in headers.iter().enumerate() {
        sheet.write_string_with_format(0, column as u16, *header, &cell)?;
    }
    for (index, device) in division.devices.iter().enumerate() {
        let row = index as u32 + 1;
        sheet.write_number_with_format(row, 0, index as f64 + 1.0, &cell)?;
        sheet.write_string_with_format(row, 1, &device.code, &cell)?;
        // 名称、型号太长的缩小放进一格，不压到旁边
        sheet.write_string_with_format(row, 2, &device.name, &cell.clone().set_shrink())?;
        sheet.write_string_with_format(row, 3, &device.model, &cell.clone().set_shrink())?;
        for (column, source) in [(4, LEVEL2_SHEET), (5, LEVEL1_SHEET)] {
            let lookup = format!("VLOOKUP({},{source}!A:F,2,FALSE)", at(row, 1));
            sheet.write_formula_with_format(row, column, format!("=IF(ISERROR({lookup}),\"\",{lookup})").as_str(), &cell)?;
        }
        sheet.write_blank(row, 6, &cell)?;
        sheet.write_blank(row, 7, &cell)?;
        sheet.write_string_with_format(row, 8, device.note(), &cell.clone().set_text_wrap())?;
    }
    let loose = plain(FONT, 11.0);
    let count = loose.clone().set_align(FormatAlign::Right);
    sheet.merge_range(0, TOTAL_COLUMN, 0, TOTAL_COLUMN + 1, "一保合计", &loose)?;
    for month in 1..=12u32 {
        sheet.write_number_with_format(month, TOTAL_COLUMN, month as f64, &loose)?;
        sheet.write_formula_with_format(month, TOTAL_COLUMN + 1, format!("=COUNTIF($F:$F,{})", at(month, TOTAL_COLUMN)).as_str(), &count)?;
    }
    sheet.write_string_with_format(13, TOTAL_COLUMN, "已做合计(台)", &loose)?;
    let total = format!("=SUM({}:{})", at(1, TOTAL_COLUMN + 1), at(12, TOTAL_COLUMN + 1));
    sheet.write_formula_with_format(13, TOTAL_COLUMN + 1, total.as_str(), &count)?;
    sheet.write_string_with_format(14, TOTAL_COLUMN, format!("{}年需做（台）", year % 100), &loose)?;
    super::number_or_blank(sheet, 14, TOTAL_COLUMN + 1, division.target.map(|t| t as f64), &count)?;
    sheet.autofilter(0, 0, division.devices.len().max(1) as u32, 5)?;
    sheet.set_freeze_panes(1, TOTAL_COLUMN)?;
    sheet.set_portrait().set_paper_size(super::PAPER_A4).set_repeat_rows(0, 0)?;
    sheet.set_print_fit_to_pages(1, 0);
    sheet.set_margins(0.75, 0.75, 1.0, 1.0, 0.5, 0.5);
    Ok(())
}
