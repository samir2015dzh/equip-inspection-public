//! 按厂里现行表格的版式出 Excel（工单 #61，补 #38 的出表版式；主系统，内网）。
//!
//! 在双端架构里的位置：主系统只读出表。数据全部取自系统内的计划、点检记录与设备名单，缺的留空，不编。版式照项目方给的模板
//! （脱敏副本在需求文档 `templates/`）：表头、合并单元格、列宽行高、打印设置与公式口径。各表各一个模块：
//!   - [`plan`]：月度预排设备保养与年检计划（专项维保设备编号带 `*`）——入口在「保养与精度检测计划」页；
//!   - [`stats`]：年度一二级保养统计——同上；
//!   - [`special`]：专项维保设备明细——入口在「设备名单」页；
//!   - [`form`]：点检表印刷版——入口在「点检月矩阵」页；
//!   - [`summary`]：年度点检汇总（各事业部明细 + 汇总统计 + 年度统计，专项维保设备编号带 `★`）——入口在「日/周/月报」页；
//!   - [`hours`]：运行/维修/停运时间怎么算；[`pg`]：取数。
//!
//! 公式照模板写成活公式（合计、完好率、利用率等），改了数能跟着变；分母为 0 的写空，不出 #DIV/0!。
//! 公式没有预先算好的数：打开即重算；Excel「受保护的视图」不重算，此时显示空白（不用库的缺省值 0，免得被当成真数），点「启用编辑」就有。

pub mod form;
pub mod hour_entries;
pub mod hours;
pub mod pg;
pub mod plan;
pub mod special;
pub mod stats;
pub mod summary;

use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Workbook, Worksheet, XlsxError};

/// A4 纸的编号（Excel 纸张表）。
const PAPER_A4: u8 = 9;

/// 某字体字号的格式（水平、垂直居中）。
fn plain(font: &str, size: f64) -> Format {
    Format::new().set_font_name(font).set_font_size(size).set_align(FormatAlign::Center).set_align(FormatAlign::VerticalCenter)
}

/// 同 [`plain`]，加细边框。
fn boxed(font: &str, size: f64) -> Format {
    plain(font, size).set_border(FormatBorder::Thin)
}

/// 新建一张工作表；公式的占位值用空白（见模块说明）。
fn new_sheet<'a>(workbook: &'a mut Workbook, name: &str) -> Result<&'a mut Worksheet, XlsxError> {
    let sheet = workbook.add_worksheet();
    sheet.set_name(name)?;
    sheet.set_formula_result_default("");
    Ok(sheet)
}

/// 单元格名（行列从 0 数），公式里用。
fn at(row: u32, column: u16) -> String {
    rust_xlsxwriter::utility::row_col_to_cell(row, column)
}

/// 公式里引用别的工作表：表名用单引号括起、里面的单引号写两遍。
fn sheet_ref(name: &str) -> String {
    format!("'{}'!", name.replace('\'', "''"))
}

/// 数字写数、没有写空格子（带边框）。
fn number_or_blank(sheet: &mut Worksheet, row: u32, column: u16, value: Option<f64>, format: &Format) -> Result<(), XlsxError> {
    match value {
        Some(value) => sheet.write_number_with_format(row, column, value, format)?,
        None => sheet.write_blank(row, column, format)?,
    };
    Ok(())
}
