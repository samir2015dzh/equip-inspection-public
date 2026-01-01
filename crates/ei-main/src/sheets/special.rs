//! 专项维保设备明细（工单 #61；版式照模板《专项维保设备明细》）：名单里标了「专项维保」的在用设备逐台一行。
//!
//! 模板里隐藏的列（型号规格、总功率、类别、数控）照样隐藏。总功率系统里没有，留空；保养日期写当年已上报一二级保养计划的月份。

use super::{boxed, new_sheet, plain};
use crate::device_profile::DeviceProfile;
use crate::devices::Device;
use rust_xlsxwriter::{Color, ConditionalFormatDuplicate, Format, Workbook};

const FONT: &str = "宋体";

/// 一台专项维保设备。
#[derive(Debug, Clone)]
pub struct SpecialRow {
    /// 设备档案
    pub device: Device,
    /// 附加列
    pub profile: DeviceProfile,
    /// 当年排了一二级保养的月份
    pub care_months: Vec<u32>,
}

/// 出表。
pub fn workbook(rows: &[SpecialRow]) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let sheet = new_sheet(&mut workbook, "专项维保设备明细")?;
    for (column, width) in [5.0, 10.12, 10.62, 18.25, 26.88, 13.25, 21.88, 14.0, 10.12, 10.12, 10.12].iter().enumerate() {
        sheet.set_column_width(column as u16, *width)?;
    }
    for column in [4, 5, 8, 9] {
        sheet.set_column_hidden(column)?;
    }
    sheet.set_row_height(0, 33)?;
    sheet.merge_range(0, 0, 0, 9, "数控大型设备明细", &plain(FONT, 16.0))?;
    let headers = ["序号", "使用单位", "设备编号", "设备名称", "型 号   规  格", "总功率", "制 造 国 厂", "制造日期", "类别", "数控", "保养日期"];
    let head = boxed(FONT, 12.0).set_text_wrap();
    sheet.set_row_height(1, 24)?;
    for (column, header) in headers.iter().enumerate() {
        sheet.write_string_with_format(1, column as u16, *header, &head)?;
    }
    let cell = boxed(FONT, 10.0).set_text_wrap();
    // 日期两列按文本存（模板格式 @），免得「10/6」被表格软件认成日期
    let text_cell = cell.clone().set_num_format("@");
    for (index, item) in rows.iter().enumerate() {
        let line = index as u32 + 2;
        sheet.set_row_height(line, 24)?;
        sheet.write_number_with_format(line, 0, index as f64 + 1.0, &cell)?;
        let months = item.care_months.iter().map(u32::to_string).collect::<Vec<_>>().join("/");
        let values = [
            (item.device.division.as_str(), &cell),
            (item.device.code.as_str(), &cell),
            (item.device.name.as_str(), &cell),
            (item.profile.model.as_str(), &cell),
            ("", &cell),
            (item.profile.maker.as_str(), &cell),
            (item.profile.made_on.as_str(), &text_cell),
            (item.device.category.as_str(), &cell),
            (if item.profile.cnc { "数" } else { "" }, &cell),
            (months.as_str(), &text_cell),
        ];
        for (offset, (value, format)) in values.iter().enumerate() {
            sheet.write_string_with_format(line, offset as u16 + 1, *value, format)?;
        }
    }
    let last = rows.len().max(1) as u32 + 1;
    sheet.autofilter(1, 0, last, 10)?;
    // 编号重复标红（模板条件格式）
    let duplicate = Format::new().set_font_color(Color::RGB(0x9C0006)).set_background_color(Color::RGB(0xFFC7CE));
    sheet.add_conditional_format(2, 2, last, 2, &ConditionalFormatDuplicate::new().set_format(duplicate))?;
    sheet.set_portrait().set_paper_size(super::PAPER_A4).set_repeat_rows(0, 1)?;
    sheet.set_print_fit_to_pages(1, 0);
    sheet.set_margins(0.75, 0.75, 1.0, 1.0, 0.5, 0.5);
    Ok(workbook.save_to_buffer()?)
}
