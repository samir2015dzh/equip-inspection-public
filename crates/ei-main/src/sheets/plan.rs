//! 月度预排设备保养与年检计划（工单 #61，补 #38 的正式出表；版式照模板《预排设备保养与年检计划》的「计划」「一保考核评分表」两张表）。
//!
//! 每个事业部一行，当月计划的设备编号按一级保养/二级保养/精度检测分格列出，专项维保设备编号后带 `*`。
//! 系统里没有的留空、由设备管理部门填：主要设备考核数与完好率、事故频率、故障停机、可利用率（模板里是考核指标，不是统计数）、
//! 特种设备台数与年检计划。模板第三张表「分片责任人员」系统里没有对应数据，不出。

use super::{at, boxed, new_sheet, plain};
use crate::maintenance_plans::{KIND_LEVEL1, KIND_LEVEL2, KIND_PRECISION, parse_month};
use rust_xlsxwriter::{Format, FormatAlign, FormatBorder, Workbook, Worksheet, XlsxError};

/// 专项维保标记（计划表里写在编号后面）。
pub const STAR: char = '*';

/// 表头与汉字用的字体、编号与数字用的字体，都照模板。
const FONT_TEXT: &str = "仿宋_GB2312";
const FONT_CODE: &str = "Times New Roman";
/// 第一条数据行（从 0 数；模板第 6 行）。
const FIRST_ROW: u32 = 5;
/// 一格里一行排几个编号（一级保养列宽 22 个字符，照模板排两个）。
const CODES_PER_LINE: usize = 2;
/// 数据行最低行高与每多一行编号加的高度（磅）。
const MIN_ROW_HEIGHT: f64 = 61.5;
const LINE_HEIGHT: f64 = 19.5;

/// 一个事业部当月的计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanDivision {
    /// 事业部
    pub division: String,
    /// 一级保养的设备编号（专项维保的已带星号）
    pub level1: Vec<String>,
    /// 二级保养
    pub level2: Vec<String>,
    /// 精度检测
    pub precision: Vec<String>,
}

impl PlanDivision {
    /// 加一台；同类里同一台只列一次（重复上报不重复出，#38 计数口径）。
    pub fn add(&mut self, kind: &str, code: &str, special_care: bool) {
        let list = match kind {
            KIND_LEVEL1 => &mut self.level1,
            KIND_LEVEL2 => &mut self.level2,
            KIND_PRECISION => &mut self.precision,
            _ => return,
        };
        let text = if special_care { format!("{code}{STAR}") } else { code.to_string() };
        if !list.contains(&text) {
            list.push(text);
        }
    }
}

/// 编号排成一格：每行两个，行间换行。
fn codes_cell(codes: &[String]) -> String {
    codes.chunks(CODES_PER_LINE).map(|line| line.join("   ")).collect::<Vec<_>>().join("\n")
}

/// 出表。month = 计划月份 YYYY-MM。
pub fn workbook(month: &str, divisions: &[PlanDivision]) -> anyhow::Result<Vec<u8>> {
    let (year, number) = parse_month(month).ok_or_else(|| anyhow::anyhow!("计划月份不对：{month}"))?;
    let mut workbook = Workbook::new();
    let sheet = new_sheet(&mut workbook, &format!("{}-{number}(计划)", year % 100))?;
    write_plan(sheet, year, number, divisions)?;
    let sheet = new_sheet(&mut workbook, "一保考核评分表")?;
    write_score_form(sheet)?;
    Ok(workbook.save_to_buffer()?)
}

fn write_plan(sheet: &mut Worksheet, year: i32, month: u32, divisions: &[PlanDivision]) -> Result<(), XlsxError> {
    // 列宽（模板 A–Q；N、O「保养完成」两列模板里是隐藏的，系统也不记录执行情况，照样隐藏）
    let widths = [6.38, 19.25, 8.75, 7.25, 6.0, 6.75, 6.12, 5.75, 5.75, 6.38, 6.38, 22.25, 19.75, 13.88, 1.12, 23.62, 24.5];
    for (column, width) in widths.iter().enumerate() {
        sheet.set_column_width(column as u16, *width)?;
    }
    sheet.set_column_hidden(13)?.set_column_hidden(14)?;
    for (row, height) in [35.25, 24.75, 28.5, 20.1, 20.1].iter().enumerate() {
        sheet.set_row_height(row as u32, *height)?;
    }
    let head = boxed(FONT_TEXT, 14.0).set_text_wrap();
    // 模板表头有的字拆在上下几格写、格间不画线：上格无下边框、中格无上下边框、下格无上边框
    let top = plain(FONT_TEXT, 14.0).set_border_left(FormatBorder::Thin).set_border_right(FormatBorder::Thin).set_border_top(FormatBorder::Thin);
    let middle = plain(FONT_TEXT, 14.0).set_border_left(FormatBorder::Thin).set_border_right(FormatBorder::Thin);
    let bottom = middle.clone().set_border_bottom(FormatBorder::Thin);
    sheet.merge_range(0, 0, 0, 16, &format!(" {year}年{month}月份设备计划性维保与年检 "), &plain(FONT_TEXT, 20.0))?;
    sheet.merge_range(2, 2, 2, 3, "主 要 设 备", &head)?;
    let stacked: [(u16, [&str; 3]); 11] = [
        (0, ["序号", "", ""]),
        (1, ["单  位", "", ""]),
        (4, ["事故", "频率", "（%）"]),
        (5, ["故障", "停机", "（%）"]),
        (6, ["可利", "用率", "（%）"]),
        (7, ["一级", "保养", "（台）"]),
        (8, ["二级", "保养", "（台）"]),
        (9, ["精度", "检测", "（台）"]),
        (10, ["特种", "设备", "（台）"]),
        (13, ["保养完成", "一级保养", ""]),
        (14, ["", "二级保养", ""]),
    ];
    for (column, texts) in stacked {
        for (offset, (text, format)) in texts.iter().zip([&top, &middle, &bottom]).enumerate() {
            sheet.write_string_with_format(2 + offset as u32, column, *text, format)?;
        }
    }
    for (column, name, unit) in [(2, "考核数", "（台）"), (3, "完好率", "（%）")] {
        sheet.write_string_with_format(3, column, name, &top)?;
        sheet.write_string_with_format(4, column, unit, &bottom)?;
    }
    sheet.merge_range(2, 11, 2, 12, "保养计划", &head)?;
    sheet.merge_range(3, 11, 4, 11, "一级保养", &head)?;
    sheet.merge_range(3, 12, 4, 12, "二级保养", &head)?;
    sheet.merge_range(2, 15, 4, 15, "精度检测计划", &head)?;
    sheet.merge_range(2, 16, 4, 16, "特种设备年检计划", &head)?;

    let label = boxed(FONT_TEXT, 14.0).set_text_wrap();
    let value = boxed(FONT_CODE, 14.0).set_text_wrap();
    for (index, item) in divisions.iter().enumerate() {
        let row = FIRST_ROW + index as u32;
        sheet.write_number_with_format(row, 0, index as f64 + 1.0, &label)?;
        sheet.write_string_with_format(row, 1, &item.division, &label)?;
        for column in 2..=16 {
            sheet.write_blank(row, column, &value)?;
        }
        for (count_column, code_column, codes) in [(7, 11, &item.level1), (8, 12, &item.level2), (9, 15, &item.precision)] {
            sheet.write_number_with_format(row, count_column, codes.len() as f64, &value)?;
            sheet.write_string_with_format(row, code_column, codes_cell(codes), &value)?;
        }
        let lines = [&item.level1, &item.level2, &item.precision].iter().map(|c| c.len().div_ceil(CODES_PER_LINE)).max().unwrap_or(0);
        sheet.set_row_height(row, (lines as f64 * LINE_HEIGHT + 6.0).max(MIN_ROW_HEIGHT))?;
    }
    // 总计行：台数求和；率类与特种设备没有数，留空
    let total = FIRST_ROW + divisions.len() as u32;
    sheet.set_row_height(total, 51.0)?;
    sheet.merge_range(total, 0, total, 1, "总计（平均）", &boxed("宋体", 14.0))?;
    for column in 2..=16 {
        sheet.write_blank(total, column, &value)?;
    }
    if !divisions.is_empty() {
        for column in 7..=9 {
            let formula = format!("=SUM({}:{})", at(FIRST_ROW, column), at(total - 1, column));
            sheet.write_formula_with_format(total, column, formula.as_str(), &value)?;
        }
    }
    let note = Format::new().set_font_name(FONT_TEXT).set_font_size(14).set_align(FormatAlign::Left).set_align(FormatAlign::VerticalCenter);
    sheet.set_row_height(total + 1, 51.0)?;
    sheet.merge_range(
        total + 1,
        0,
        total + 1,
        11,
        "  注：*号为专项维保设备，需交一、二级保养检查表，还需要交专项维保设备维护保养卡片。  无*号的只交一、二级保养检查表。",
        &note.clone().set_text_wrap(),
    )?;
    sheet.write_string_with_format(total + 1, 15, "设备管理部门 ", &note)?;
    sheet.set_landscape().set_paper_size(super::PAPER_A4).set_print_fit_to_pages(1, 0);
    sheet.set_print_center_horizontally(true).set_repeat_rows(0, 4)?;
    sheet.set_margins(0.472, 0.354, 1.181, 0.197, 0.512, 0.512);
    Ok(())
}

/// 评分表的检查内容：（项目, [(内容, 满分)]），五大项前四项合计 100 分，照模板原文。
const SCORE_ITEMS: [(&str, &[(&str, f64)]); 4] = [
    (
        "清洁（40分）",
        &[
            ("（1）外观无灰尘、污垢，呈现本色。", 10.0),
            ("（2）各滑动面及啮合件无油垢及锈蚀。", 10.0),
            ("（3）所有罩盖无杂物、灰尘、油垢。", 5.0),
            ("（4）各部无“四漏”，周围地面干净。", 5.0),
            ("（5）所有电气装置内外均无灰尘、杂物。", 5.0),
            ("（6）所有制冷设施（空调、油冷机）除尘装置清洗干净。", 5.0),
        ],
    ),
    (
        "整齐（20分）",
        &[
            ("（1）应有的螺钉、螺帽、标牌、手柄、灯罩等齐全、良好。", 4.0),
            ("（2）各手柄操纵灵活，无绳索捆绑与附加物。", 4.0),
            ("（3）附件、工具摆放整齐。", 4.0),
            ("（4）电气装置及线路完整、良好。", 4.0),
            ("（5）工件、毛坯、脚踏板摆放整齐、合理。", 4.0),
        ],
    ),
    (
        "润滑（25分）",
        &[
            ("（1）油壶、油枪、油桶有固定位置。", 4.0),
            ("（2）油箱油质良好，无杂物。", 5.0),
            ("（3）油孔、油嘴、油杯齐全，完整好用，滤油器清洁，各滑动面润滑良好。", 6.0),
            ("（4）润滑油路畅通冷却液清洁。", 5.0),
            ("（5）油标醒目、明亮，油池有油，油线齐全，放置合理。", 5.0),
        ],
    ),
    (
        "安全（15分）",
        &[
            ("（1）定人定机，有操作证；多班制有交接班本，记录齐全。", 5.0),
            ("（2）各限位开关、信号及安全防护装置齐全，灵敏，牢固可靠。", 5.0),
            ("（3）各电器装置绝缘良好，接地可靠，有安全照明。", 5.0),
        ],
    ),
];

/// 一保考核评分表：空白表单，检查人员打印后手填。
fn write_score_form(sheet: &mut Worksheet) -> Result<(), XlsxError> {
    let font = "宋体";
    let center = boxed(font, 12.0).set_text_wrap();
    let left = boxed(font, 12.0).set_text_wrap().set_align(FormatAlign::Left);
    for (column, width) in [(0, 9.5), (3, 10.5), (5, 19.5), (6, 7.88), (7, 7.25)] {
        sheet.set_column_width(column, width)?;
    }
    for (row, height) in [27.0, 21.75, 23.25, 26.25, 32.0].iter().enumerate() {
        sheet.set_row_height(row as u32, *height)?;
    }
    sheet.merge_range(0, 0, 0, 7, "设备维保检查评分表", &plain(font, 16.0))?;
    let loose = plain(font, 12.0);
    sheet.write_string_with_format(1, 0, "单 位：", &loose.clone().set_align(FormatAlign::Left))?;
    sheet.merge_range(1, 6, 1, 7, "年     月    日", &loose)?;
    for (row, labels) in [(2, ["设备编号", "设备名称", "型号规格"]), (3, ["车   间", "维保时间", "维保人员"])] {
        sheet.merge_range(row, 0, row, 1, labels[0], &center)?;
        sheet.write_blank(row, 2, &center)?;
        sheet.write_string_with_format(row, 3, labels[1], &center)?;
        sheet.write_blank(row, 4, &center)?;
        sheet.write_string_with_format(row, 5, labels[2], &center)?;
        sheet.merge_range(row, 6, row, 7, "", &center)?;
    }
    sheet.write_string_with_format(4, 0, "项目", &center)?;
    sheet.merge_range(4, 1, 4, 5, "检查内容", &center)?;
    sheet.write_string_with_format(4, 6, "满分", &center)?;
    sheet.write_string_with_format(4, 7, "考核 评分", &center)?;
    let mut row = 5;
    for (project, items) in SCORE_ITEMS {
        sheet.merge_range(row, 0, row + items.len() as u32 - 1, 0, project, &center)?;
        for (text, full) in items {
            sheet.merge_range(row, 1, row, 5, text, &left)?;
            sheet.write_number_with_format(row, 6, *full, &center)?;
            sheet.write_blank(row, 7, &center)?;
            // 一行约放 24 个字，长的给两行高
            sheet.set_row_height(row, if text.chars().count() > 24 { 32.0 } else { 19.5 })?;
            row += 1;
        }
    }
    sheet.merge_range(row, 0, row + 3, 0, "总 评", &center)?;
    sheet.merge_range(row, 6, row + 3, 6, "", &center)?;
    let full = format!("=SUM({}:{})", at(5, 6), at(row - 1, 6));
    sheet.write_formula_with_format(row, 6, full.as_str(), &center)?;
    sheet.merge_range(row, 7, row + 3, 7, "", &center)?;
    let lines = [
        ("设备管理部门意见：", 18.75),
        ("存在问题：", 69.75),
        ("整改结果： □合格   □不合格    签字：         ", 17.25),
        ("               日期：   ", 15.75),
    ];
    for (offset, (text, height)) in lines.iter().enumerate() {
        sheet.merge_range(row + offset as u32, 1, row + offset as u32, 5, text, &left)?;
        sheet.set_row_height(row + offset as u32, *height)?;
    }
    let note = Format::new().set_font_name(font).set_font_size(12).set_text_wrap().set_align(FormatAlign::Left).set_align(FormatAlign::VerticalCenter);
    let notes = [
        ("注：1、车间按月度计划安排实施一保计划，一保完成通知设备管理部门进行检查，检查人员进行评分，满分100分，90分合格。", 34.5),
        (
            "2、考评合格由设备管理部门统一开具工时，不合格者在设备管理部门下通报，未按要求通知设备管理部门进行检查的，视为未按计划完成,一并纳入设备管理月度考核。",
            45.0,
        ),
    ];
    sheet.set_row_height(row + 4, 6.75)?;
    for (offset, (text, height)) in notes.iter().enumerate() {
        let line = row + 5 + offset as u32;
        sheet.merge_range(line, 0, line, 7, text, &note)?;
        sheet.set_row_height(line, *height)?;
    }
    sheet.set_portrait().set_paper_size(super::PAPER_A4).set_print_area(0, 0, row + 6, 7)?;
    sheet.set_print_fit_to_pages(1, 1);
    Ok(())
}
