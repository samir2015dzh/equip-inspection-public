//! 点检表印刷版（工单 #61；版式照模板《设备点检表印刷版》）：一台设备一个点检月一张，横向 A4。
//!
//! 与模板的对应：
//!   - 日期列按点检月排（上月 21 日–本月 20 日，业务规格 第 10 条；模板说明第 6 条也写「每月和工时截止期相同」），不是自然月 1–31；
//!   - 点检项取这台设备绑定的点检表模板，每项白班/中班/夜班三行，部位写在最左列；
//!   - 「设备日常运行时间」：正常、维修取当班填的数，停运 = 该班工作时间 − 运行 − 维修，没填工时的班次三格都空着；月度汇总行由系统算好；
//!   - 记号照模板：正常 √、异常 △；系统不区分「需停机修理 ×」（只有正常/异常两种结论），其余免检、漏检等沿用矩阵记号；
//!   - 巡检员、周检、周末保养、签字栏系统里没有（业务规格 第 10 条：只有日检），留空打印后手填。

use super::hours::{MonthHours, RecordHours, ShiftHours, hour_kind, round2};
use super::{boxed, new_sheet, plain};
use crate::device_profile::DeviceProfile;
use crate::reporting::{MARK_ABNORMAL, MARK_MODIFIED, MARK_NORMAL, MARK_NOT_YET, Matrix, MatrixRow, SUB_COLUMN_SHIFT_ORDER};
use chrono::{Datelike, NaiveDate};
use ei_core::calendar::{InspectionMonth, Shift};
use rust_xlsxwriter::{Format, FormatAlign, Workbook, Worksheet, XlsxError};
use std::collections::HashMap;

const FONT: &str = "宋体";
/// 日期区从 D 列起，固定 31 列（模板版式；不足 31 天的月份末尾留空列）。
const FIRST_DAY_COLUMN: u16 = 3;
const DAY_COLUMNS: u16 = 31;
const LAST_COLUMN: u16 = FIRST_DAY_COLUMN + DAY_COLUMNS - 1;
/// 三班在表上的叫法（模板：白班/中班/夜班），顺序同矩阵子列（早、中、晚）。
const SHIFT_NAMES: [&str; 3] = ["白班", "中班", "夜班"];
/// 周检区留几行空格手填。
const WEEKLY_ROWS: u32 = 5;
/// 周检四周与「存在问题反馈」的列范围（模板 D–I、J–O、P–U、V–AA、AB–AH）。
const WEEK_SPANS: [(u16, u16, &str); 5] = [(3, 8, "第一周"), (9, 14, "第二周"), (15, 20, "第三周"), (21, 26, "第四周"), (27, LAST_COLUMN, "存在问题反馈")];

const EXPLANATION: &str = "说明：1.班前检查报修：用听、看、试的办法，对点检卡的内容逐项进行检查，正常打√，异常打△，需停机修理打×。对容易造成设备停机故障的现象及时报修。2.班中报修：对设备运行中突发的异常现象及时报修，并在交接班本上作下记录。3.班后统计：下班前统计填写设备运行/停运/维修（非计划停机）时间。4.利用周末设备保养时间对周检项目进行检查和填写。5.每月度结束将设备未能解决的问题填写在“存在问题反馈”栏目。6.本表每月1张，妥善保管，每月和工时截止期相同，车间主任签字后由设备管理员汇总交设备管理部门。7.设备管理部门负责对设备点检执行情况及设备状况进行巡检，收集设备点检资料并汇总分析，协调安排计划修理。";

/// 一张印刷版所需的数据。
pub struct CheckForm {
    /// 点检月矩阵（逐项逐日逐班的记号）
    pub matrix: Matrix,
    /// 点检月
    pub month: InspectionMonth,
    /// 型号规格等
    pub profile: DeviceProfile,
    /// {(日, 班次键): 签名}
    pub signers: HashMap<(NaiveDate, &'static str), String>,
    /// {(日, 班次键): 填的工时}
    pub hours: HashMap<(NaiveDate, &'static str), RecordHours>,
    /// 每班工作时间
    pub per_shift: ShiftHours,
    /// 当月合计
    pub total: MonthHours,
}

/// 矩阵记号 → 印刷版记号；没到的班次留空，「被修改过」的星号纸面上不需要。
fn mark(text: &str) -> String {
    let text = text.trim_end_matches(MARK_MODIFIED);
    match text {
        MARK_NORMAL => "√".into(),
        MARK_ABNORMAL => "△".into(),
        MARK_NOT_YET => String::new(),
        other => other.into(),
    }
}

/// 工时的写法：整数不带小数。
fn number_text(value: f64) -> String {
    ei_core::item_rules::show_number(round2(value))
}

/// 出表。
pub fn workbook(form: &CheckForm) -> anyhow::Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let sheet = new_sheet(&mut workbook, &format!("点检表{}", form.month.file_label()))?;
    write(sheet, form)?;
    Ok(workbook.save_to_buffer()?)
}

fn write(sheet: &mut Worksheet, form: &CheckForm) -> Result<(), XlsxError> {
    let center = boxed(FONT, 14.0);
    let group = boxed(FONT, 13.0).set_text_wrap();
    let small = boxed(FONT, 9.0).set_shrink();
    let left = boxed(FONT, 14.0).set_text_wrap().set_align(FormatAlign::Left);
    let loose = plain(FONT, 14.0).set_align(FormatAlign::Left);
    sheet.set_column_width(0, 4.88)?;
    sheet.set_column_width(1, 36.12)?;
    sheet.set_column_width(2, 5.62)?;
    sheet.set_column_range_width(FIRST_DAY_COLUMN, LAST_COLUMN, 6)?;
    let device = &form.matrix.device;

    // 抬头
    let kind = if device.category.is_empty() { String::new() } else { format!("——{}", device.category) };
    sheet.set_row_height(0, 26.25)?;
    sheet.merge_range(0, 0, 0, LAST_COLUMN, &format!(" 设 备 点 检 记 录 表{kind}"), &plain(FONT, 18.0).set_bold())?;
    sheet.set_row_height(1, 24.75)?;
    sheet.merge_range(1, 0, 1, 9, &format!("设备编号：{}", device.code), &loose)?;
    sheet.merge_range(1, 10, 1, 18, &format!("设备名称：{}", device.name), &loose)?;
    sheet.merge_range(1, 19, 1, 26, &format!("型号规格：{}", form.profile.model), &loose)?;
    let month_text = format!("{}年{}月（{}）", form.month.last_day.year(), form.month.last_day.month(), form.month.label());
    sheet.merge_range(1, 27, 1, LAST_COLUMN, &month_text, &loose.clone().set_align(FormatAlign::Right).set_shrink())?;

    // 日检表头
    let days = form.month.days();
    sheet.set_row_height(2, 24)?;
    sheet.merge_range(2, 0, 2, 2, "日检", &center)?;
    for offset in 0..DAY_COLUMNS {
        match days.get(offset as usize) {
            Some(day) => sheet.write_number_with_format(2, FIRST_DAY_COLUMN + offset, day.day() as f64, &center)?,
            None => sheet.write_blank(2, FIRST_DAY_COLUMN + offset, &center)?,
        };
    }

    // 点检项：每项三班三行；相邻同部位的合成一格。工时两项挪到下面「设备日常运行时间」区，不在这里重复
    let mut row = 3;
    let items: Vec<&MatrixRow> = form.matrix.rows.iter().filter(|r| hour_kind(&r.item_name).is_none()).collect();
    let mut start = 0;
    while start < items.len() {
        let part = &items[start].part;
        let end = items[start..].iter().position(|r| r.part != *part).map_or(items.len(), |n| start + n);
        sheet.merge_range(row, 0, row + (end - start) as u32 * 3 - 1, 0, part, &group)?;
        for item in &items[start..end] {
            sheet.merge_range(row, 1, row + 2, 1, &item.item_name, &left)?;
            shift_rows(sheet, row, &center, |offset, shift| {
                item.days.get(offset).and_then(|cells| cells.get(shift)).map(|cell| mark(&cell.text)).unwrap_or_default()
            })?;
            row += 3;
        }
        start = end;
    }

    // 设备日常运行时间（h）
    sheet.merge_range(row, 0, row + 8, 0, "设备日常运行时间(h)", &group)?;
    for (index, name) in ["正常", "维修", "停运"].iter().enumerate() {
        sheet.merge_range(row, 1, row + 2, 1, name, &center)?;
        shift_rows(sheet, row, &center.clone().set_shrink(), |offset, shift| {
            let shift: Shift = SUB_COLUMN_SHIFT_ORDER[shift];
            let filled = days.get(offset).and_then(|day| form.hours.get(&(*day, shift.key())));
            let Some((run, repair)) = filled.filter(|(run, repair)| run.is_some() || repair.is_some()) else { return String::new() };
            let value = match index {
                0 => *run,
                1 => *repair,
                _ => Some((form.per_shift.of(shift) - run.unwrap_or(0.0) - repair.unwrap_or(0.0)).max(0.0)),
            };
            value.map(number_text).unwrap_or_default()
        })?;
        row += 3;
    }

    // 点检人（签名）、巡检员
    sheet.merge_range(row, 0, row + 2, 1, "点检人", &center)?;
    shift_rows(sheet, row, &small, |offset, shift| {
        days.get(offset).and_then(|day| form.signers.get(&(*day, SUB_COLUMN_SHIFT_ORDER[shift].key()))).cloned().unwrap_or_default()
    })?;
    row += 3;
    sheet.set_row_height(row, 21)?;
    sheet.merge_range(row, 0, row, 2, "巡检员", &center)?;
    for column in FIRST_DAY_COLUMN..=LAST_COLUMN {
        sheet.write_blank(row, column, &center)?;
    }
    row += 1;

    // 周检与周末保养：只出格子，手填
    sheet.set_row_height(row, 21.75)?;
    sheet.merge_range(row, 0, row, 2, "周检", &group)?;
    for (first, last, name) in WEEK_SPANS {
        sheet.merge_range(row, first, row, last, name, &center)?;
    }
    for line in row + 1..=row + WEEKLY_ROWS {
        sheet.set_row_height(line, 31.5)?;
        sheet.write_blank(line, 0, &group)?;
        sheet.merge_range(line, 1, line, 2, "", &left)?;
        for (first, last, _) in &WEEK_SPANS[..4] {
            sheet.merge_range(line, *first, line, *last, "", &left)?;
        }
    }
    sheet.merge_range(row + 1, WEEK_SPANS[4].0, row + WEEKLY_ROWS, LAST_COLUMN, "", &left)?;
    row += WEEKLY_ROWS + 1;
    sheet.set_row_height(row, 21.75)?;
    sheet.merge_range(row, 0, row, 2, "周末保养", &group)?;
    for (first, last, _) in WEEK_SPANS {
        sheet.merge_range(row, first, row, last, "责任人：", &left)?;
    }
    row += 1;

    // 月度汇总：没填过工时的月份数字留空，手填
    let total = &form.total;
    let text = |value: f64| if total.has_data() { number_text(value) } else { "         ".into() };
    let base = total.run + total.repair + total.stop();
    let rate = if total.has_data() && base > 0.0 { number_text(total.run / base * 100.0) } else { "         ".into() };
    let blank = if total.asked && total.unfilled_shifts > 0 {
        format!("另有 {} 个班工时未填（折合 {} h），不算停运，也不计入利用率。", total.unfilled_shifts, number_text(total.unfilled))
    } else {
        String::new()
    };
    sheet.set_row_height(row, 27)?;
    sheet.merge_range(
        row,
        0,
        row,
        LAST_COLUMN,
        &format!(
            "月度汇总数据：（运行时间以小时记）正常排班时间： {} h;正常运行时间： {} h;停运时间： {} h;非计划停机时间： {} h，机床月度利用率 {} %。{blank}",
            text(total.planned),
            text(total.run),
            text(total.stop()),
            text(total.repair),
            rate
        ),
        &loose,
    )?;
    row += 1;
    sheet.set_row_height(row, 57.75)?;
    sheet.merge_range(row, 0, row, LAST_COLUMN, EXPLANATION, &loose.clone().set_text_wrap())?;
    row += 1;
    sheet.set_row_height(row, 23.25)?;
    for (first, last, name) in [(0, 1, "厂长："), (7, 9, "设备管理员："), (16, 20, "车间主任："), (26, 28, "班长：")] {
        sheet.merge_range(row, first, row, last, name, &loose)?;
    }

    sheet.set_landscape().set_paper_size(super::PAPER_A4).set_print_area(0, 0, row, LAST_COLUMN)?;
    // 模板按 55% 缩放正好一页；点检项多少随模板变，改成自动缩到一页
    sheet.set_print_fit_to_pages(1, 1).set_print_center_horizontally(true);
    sheet.set_margins(0.236, 0.236, 0.354, 0.354, 0.2, 0.2);
    Ok(())
}

/// 写白班/中班/夜班三行：班次名在 C 列，text(第几天, 第几班) 给每格文字；能当数的写成数。
fn shift_rows(sheet: &mut Worksheet, first_row: u32, format: &Format, text: impl Fn(usize, usize) -> String) -> Result<(), XlsxError> {
    let name_format = boxed(FONT, 14.0);
    for (shift, name) in SHIFT_NAMES.iter().enumerate() {
        let row = first_row + shift as u32;
        sheet.set_row_height(row, 21.75)?;
        sheet.write_string_with_format(row, 2, *name, &name_format)?;
        for offset in 0..DAY_COLUMNS {
            let value = text(offset as usize, shift);
            match super::hours::parse_hours(&value) {
                Some(number) => sheet.write_number_with_format(row, FIRST_DAY_COLUMN + offset, number, format)?,
                None => sheet.write_string_with_format(row, FIRST_DAY_COLUMN + offset, value, format)?,
            };
        }
    }
    Ok(())
}
