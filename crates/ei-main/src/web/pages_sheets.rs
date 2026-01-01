//! 按厂里版式出表的网页入口（工单 #61；版式与口径见 `crate::sheets`；主系统，内网）。
//!
//! 入口都放在对应业务页面原地，这里只是各链接的落点：
//!   - 「保养与精度检测计划」页：/maintenance-plans/sheet.xlsx（月度预排计划 + 一保考核评分表）、/maintenance-plans/stats.xlsx（年度一二级保养统计）；
//!   - 「设备名单」页：/devices/special-care.xlsx（专项维保设备明细）；
//!   - 「点检月矩阵」页：/matrix-form.xlsx（点检表印刷版）；
//!   - 「日/周/月报」页：/reports/year.xlsx（年度点检汇总）、/reports/shift-hours（每班工作时间设置，权限 manage_shift_hours）、
//!     /reports/missing-hours（没填工时的班次清单，#68；首页有入口）。
//!
//! 授权：能看到对应页面的账号就能导出，内容按账号的事业部范围过滤；范围外的设备一律 404。
//! 前三张读数少，当场生成；后两张要逐月算判定账，交报表车道后台做（同矩阵导出，#43 第 5 条）。
//! 导出审计（#11 第 1 条）：当场生成的先记审计、提交成功才交文件；后台做的在下载那一刻记。

use super::{Ctx, PageResult, Req, actor, bytes, pages_report_jobs, visible_divisions_pg};
use crate::audit_trail::{EXPORT_CARE_STATS, EXPORT_CHECK_FORM, EXPORT_PLAN_SHEET, EXPORT_SPECIAL_CARE, EXPORT_YEAR_SUMMARY};
use crate::maintenance_plans::parse_month;
use crate::report_jobs::handlers::XLSX;
use crate::report_jobs::{TASK_REPORT_CHECK_FORM, TASK_REPORT_YEAR_SUMMARY};
use crate::scope::Scope;
use crate::sheets::hour_entries::{self, MissingFilter};
use crate::sheets::{self, hours, pg as sheets_pg};
use chrono::{Datelike, Duration};
use ei_core::calendar::{InspectionMonth, factory_now, inspection_month_of};
use serde_json::json;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("shift_hours.html", include_str!("../../templates/shift_hours.html")),
    ("missing_hours.html", include_str!("../../templates/missing_hours.html")),
];

type Flash = Option<(&'static str, String)>;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    Some(match (post, segments) {
        (false, ["maintenance-plans", "sheet.xlsx"]) => plan_sheet(ctx, req),
        (false, ["maintenance-plans", "stats.xlsx"]) => care_stats(ctx, req),
        (false, ["devices", "special-care.xlsx"]) => special_care(ctx),
        (false, ["matrix-form.xlsx"]) => check_form(ctx, req),
        (false, ["reports", "year.xlsx"]) => year_summary(ctx, req),
        (false, ["reports", "shift-hours"]) => shift_hours_page(ctx, None),
        (true, ["reports", "shift-hours"]) => shift_hours_save(ctx, req),
        (false, ["reports", "missing-hours"]) => missing_hours_page(ctx, req),
        _ => return None,
    })
}

/// 参数里的年份；没给或认不出（2000–2100 之外）用本点检月所在的年。
fn year_of(req: &Req) -> i32 {
    req.q("year")
        .and_then(|y| parse_month(&format!("{y}-01")))
        .map(|(year, _)| year)
        .unwrap_or_else(|| inspection_month_of(factory_now().date_naive()).last_day.year())
}

/// 记导出审计，提交成功才交文件。
fn deliver(ctx: &Ctx<'_>, kind: &str, scope: &str, rows: usize, unit: &str, filename: &str, data: Vec<u8>) -> PageResult {
    let who = actor(ctx);
    ctx.write("出表导出审计", |tx| Ok(crate::audit_trail::pg::record_export(tx, &who, kind, scope, rows as i64, unit, Some(filename)).map(|_| ())?))?;
    Ok(bytes(XLSX, data, Some(filename)))
}

fn plan_sheet(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let month = req.q("month").unwrap_or_default().to_string();
    if parse_month(&month).is_none() {
        return Ok(ctx.not_found());
    }
    let divisions = visible_divisions_pg(ctx)?;
    let table = sheets_pg::plan_divisions(&mut *ctx.db()?, &Scope::of_account(&ctx.account), &divisions, &month)?;
    let count = table.iter().map(|d| d.level1.len() + d.level2.len() + d.precision.len()).sum();
    let data = sheets::plan::workbook(&month, &table)?;
    let scope = format!("{}；计划月份 {month}", ctx.account.scope_text());
    deliver(ctx, EXPORT_PLAN_SHEET, &scope, count, "条计划", &format!("预排设备保养与年检计划-{month}.xlsx"), data)
}

fn care_stats(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let year = year_of(req);
    let table = sheets_pg::stats_divisions(&mut *ctx.db()?, &Scope::of_account(&ctx.account), year)?;
    let data = sheets::stats::workbook(year, &table)?;
    let scope = format!("{}；{year} 年", ctx.account.scope_text());
    let count = table.iter().map(|d| d.devices.len()).sum();
    deliver(ctx, EXPORT_CARE_STATS, &scope, count, "台设备", &format!("设备一二级保养统计-{year}.xlsx"), data)
}

fn special_care(ctx: &Ctx<'_>) -> PageResult {
    let today = factory_now().date_naive();
    let rows = sheets_pg::special_rows(&mut *ctx.db()?, &Scope::of_account(&ctx.account), today.year())?;
    let data = sheets::special::workbook(&rows)?;
    deliver(ctx, EXPORT_SPECIAL_CARE, &ctx.account.scope_text(), rows.len(), "台设备", &format!("专项维保设备明细-{today}.xlsx"), data)
}

/// 点检表印刷版：登记报表任务。调拨可见起点按当前账号算好放进参数（同矩阵导出）。
fn check_form(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let id = req.q("device_id").and_then(|v| v.parse::<i64>().ok());
    let month = req.q("month").and_then(InspectionMonth::from_file_label);
    let (Some(id), Some(month)) = (id, month) else { return Ok(ctx.not_found()) };
    let device = crate::devices::pg::get_device(&mut *ctx.db()?, id)?.filter(|d| ctx.account.can_see_division(&d.division));
    let Some(device) = device else { return Ok(ctx.not_found()) };
    let visible_from =
        crate::pilot::pg::visible_from_map(&mut *ctx.db()?, &Scope::of_account(&ctx.account), std::slice::from_ref(&device))?.get(&device.id).copied();
    let scope = format!("{}；点检月 {}；设备 {}", ctx.account.scope_text(), month.label(), device.code);
    let label = month.file_label();
    let params = json!({
        "device_id": device.id, "month": label, "visible_from": visible_from.map(|d| d.to_string()), "divisions": [device.division],
        "back": format!("/matrix?device_id={}&month={label}", device.id), "back_label": "回到点检月矩阵",
        "audit": {"export_kind": EXPORT_CHECK_FORM, "scope": scope, "rows": 1, "unit": "台设备"},
    });
    pages_report_jobs::enqueue(ctx, TASK_REPORT_CHECK_FORM, params, &format!("点检表印刷版：{} {}", device.code, month.label()))
}

/// 年度点检汇总：登记报表任务。`scope_divisions` 是出表范围（null = 全厂）；`divisions` 列出实际涉及的事业部，下载时逐个核对。
fn year_summary(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let year = year_of(req);
    let scope = Scope::of_account(&ctx.account);
    let devices = sheets_pg::summary_devices(&mut *ctx.db()?, &scope, year)?.len();
    let params = json!({
        "year": year, "scope_divisions": scope.divisions, "divisions": visible_divisions_pg(ctx)?,
        "back": "/reports", "back_label": "回到日/周/月报",
        "audit": {"export_kind": EXPORT_YEAR_SUMMARY, "scope": format!("{}；{year} 年", ctx.account.scope_text()), "rows": devices, "unit": "台设备"},
    });
    pages_report_jobs::enqueue(ctx, TASK_REPORT_YEAR_SUMMARY, params, &format!("年度点检汇总表：{year} 年"))
}

/// 首页提醒与清单默认看最近几天。
const MISSING_DAYS: i64 = 7;
/// 清单一页多少行。
const MISSING_PAGE: i64 = 50;
/// 清单一次最多查多少天：一个点检月再宽一点，防止一次扫全库。
const MISSING_MAX_DAYS: i64 = 62;

/// 首页用：最近几天当前账号范围内有多少个班交了点检没填工时。
pub(super) fn recent_missing_hours(ctx: &Ctx<'_>) -> anyhow::Result<i64> {
    let now = factory_now();
    let today = now.date_naive();
    let scope = Scope::of_account(&ctx.account);
    let filter = MissingFilter { scope: &scope, division: None, first: today - Duration::days(MISSING_DAYS - 1), last: today };
    hour_entries::missing_count(&mut *ctx.db()?, &filter, &now)
}

/// 没填工时的班次清单（#68）：按事业部、日期筛选，分页；还来得及的写明手机上能补到几点，过了时间的走后台更正。
fn missing_hours_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let last = req.q("to").and_then(ei_core::calendar::parse_date).unwrap_or(today);
    let asked = req.q("from").and_then(ei_core::calendar::parse_date).unwrap_or(last - Duration::days(MISSING_DAYS - 1)).min(last);
    let first = asked.max(last - Duration::days(MISSING_MAX_DAYS - 1));
    let divisions = visible_divisions_pg(ctx)?;
    let division = req.q("division").filter(|d| divisions.iter().any(|v| v == d));
    let scope = Scope::of_account(&ctx.account);
    let filter = MissingFilter { scope: &scope, division, first, last };
    let mut db = ctx.db()?;
    let total = hour_entries::missing_count(&mut *db, &filter, &now)?;
    let pages = ((total + MISSING_PAGE - 1) / MISSING_PAGE).max(1);
    let page = req.q("page").and_then(|p| p.parse::<i64>().ok()).unwrap_or(1).clamp(1, pages);
    let rows = hour_entries::missing(&mut *db, &filter, &now, MISSING_PAGE, (page - 1) * MISSING_PAGE)?;
    drop(db);
    let data = json!({
        "rows": rows, "total": total, "page": page, "pages": pages, "divisions": divisions, "division": division.unwrap_or_default(),
        "from": first.to_string(), "to": last.to_string(), "clipped": first > asked, "max_days": MISSING_MAX_DAYS,
    });
    Ok(ctx.render("missing_hours.html", data, None))
}

/// 每班工作时间设置页。
fn shift_hours_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    if !ctx.account.can("manage_shift_hours") {
        return Ok(ctx.forbidden());
    }
    let month = inspection_month_of(factory_now().date_naive());
    let rows = sheets_pg::shift_hours_rows(&mut *ctx.db()?)?;
    let data = json!({
        "month": month.file_label(), "month_label": month.label(), "current": sheets_pg::hours_for(&rows, &month),
        "defaults": hours::ShiftHours::default(), "rows": rows,
    });
    Ok(ctx.render("shift_hours.html", data, flash))
}

fn shift_hours_save(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_shift_hours") {
        return Ok(ctx.forbidden());
    }
    let (month, hours) = match hours::checked_shift_hours(&req.f("month"), &req.f("early"), &req.f("mid"), &req.f("night")) {
        Ok(checked) => checked,
        Err(reason) => return shift_hours_page(ctx, Some(("error", format!("没有保存：{reason}")))),
    };
    let who = actor(ctx);
    ctx.write("设每班工作时间", |tx| sheets_pg::save_shift_hours(tx, &month, &hours, &who))?;
    let text = format!("已保存：自点检月 {month} 起，早班 {}、中班 {}、晚班 {} 小时；更早的月份不变", hours.early, hours.mid, hours.night);
    shift_hours_page(ctx, Some(("ok", text)))
}
