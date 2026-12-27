//! 「保养与精度检测计划」管理端页面 /maintenance-plans（主系统，内网；工单 #38）。
//!
//! 在双端架构里的位置：只做「取数 → 交给模板」与「校验表单 → 调 maintenance_plans 的业务函数 → 当场在本页顶部给结果」。
//!   - 看计划不设权限：所有账号都能进，事业部设备员只看本事业部（可兼管多个），设备部门与管理员看全厂；
//!   - 上报、撤回计划与导入上次精度检测时间（权限 report_maintenance_plans：设备部门、事业部设备员）：只能动范围内的设备，
//!     越权撤回一律 404；
//!   - 一级保养年度指标、精度检测间隔阈值与出表时点（权限 manage_maintenance_quotas：设备部门、管理员），没有权限的访问一律 404。
//! 合并计划表的正式出表（Excel，#61）见 `pages_sheets`。
//!
//! 路由挂点：pages::route 先依次问三期各块与本块的 `route`，返回 None 表示该请求不归本块。

use super::{ListFilter, PAGE_SIZE, Page, paging, Ctx, PageResult, Req, actor, query_json_pg, visible_divisions_pg};
use crate::audit_trail::{self, EXPORT_LAST_TESTS_SHEET};
use crate::maintenance_plans::pg::{self as plans_pg, ReportOutcome};
use crate::maintenance_plans::{
    self as plans, AUDIT_QUOTA, AUDIT_SETTINGS, KIND_PRECISION, KINDS, LAST_TEST_DATE_HEADERS,
    PlanRow, checked_new_plan, checked_settings, next_month_of, parse_month, publish_status,
    shift_month,
};
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use chrono::{Datelike, NaiveDate};
use ei_core::calendar::factory_now;
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    (
        "maintenance_plans.html",
        include_str!("../../templates/maintenance_plans.html"),
    ),
    (
        "maintenance_precision.html",
        include_str!("../../templates/maintenance_precision.html"),
    ),
    (
        "maintenance_last_tests.html",
        include_str!("../../templates/maintenance_last_tests.html"),
    ),
    (
        "maintenance_settings.html",
        include_str!("../../templates/maintenance_settings.html"),
    ),
];

/// 设置页列出的最近留痕条数。
const HISTORY_LIMIT: i64 = 30;

type Flash = Option<(&'static str, String)>;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let result = match (post, segments) {
        (false, ["maintenance-plans"]) => {
            month_page(ctx, req, req.q("month").unwrap_or_default(), None, None)
        }
        (true, ["maintenance-plans", "report"]) => report(ctx, req),
        (true, ["maintenance-plans", id, "withdraw"]) => match id.parse::<i64>() {
            Ok(id) => withdraw(ctx, req, id),
            Err(_) => Ok(ctx.not_found()),
        },
        (false, ["maintenance-plans", "precision"]) => {
            precision_page(ctx, req, req.q("year").unwrap_or_default())
        }
        (false, ["maintenance-plans", "last-tests"]) => last_tests_page(ctx, req, None, None),
        (false, ["maintenance-plans", "last-tests.xlsx"]) => last_tests_sheet(ctx),
        (true, ["maintenance-plans", "last-tests", "import"]) => import_last_tests(ctx, req),
        (false, ["maintenance-plans", "settings"]) => {
            settings_page(ctx, req.q("year").unwrap_or_default(), None)
        }
        (true, ["maintenance-plans", "settings"]) => save_settings(ctx, req),
        (true, ["maintenance-plans", "quota"]) => save_quota(ctx, req),
        _ => return None,
    };
    Some(result)
}

/// 写事务的结果分两类：业务上没办成（已撤回、范围不对等，错误链里没有库错误）取出说明当场提示；
/// 库错误照常上抛（500，页面统一说明「没有保存任何改动」）。
fn refusal<T>(outcome: anyhow::Result<T>) -> anyhow::Result<Result<T, String>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(error)
            if error
                .chain()
                .any(|cause| cause.downcast_ref::<postgres::Error>().is_some()) =>
        {
            Err(error)
        }
        Err(error) => Ok(Err(error.to_string())),
    }
}

fn today() -> NaiveDate {
    factory_now().date_naive()
}

fn scope(ctx: &Ctx<'_>) -> Scope {
    Scope::of_account(&ctx.account)
}

/// 归属下拉只列事业部（计划不分班组）。
fn division_units(divisions: &[String]) -> Value {
    paging::units_of(divisions.iter().map(|d| (d.clone(), String::new())))
}

/// 计划行是否符合筛选（事业部、设备编号或名称）。
fn plan_matches(filter: &ListFilter, plan: &PlanRow) -> bool {
    filter.matches(&plan.division, "", &plan.device_code, &plan.device_name)
}

/// 计划行给页面：标红原因一并算好。
fn plan_json(plan: &PlanRow) -> Value {
    let mut value = serde_json::to_value(plan).unwrap_or(Value::Null);
    let interval_over = plan.interval.as_ref().is_some_and(|i| i.over);
    let interval_missing = plan.interval.as_ref().is_some_and(|i| i.missing_base);
    if let Value::Object(map) = &mut value {
        map.insert("duplicate".into(), json!(plan.is_duplicate()));
        map.insert(
            "interval_over".into(),
            json!(plan.withdrawn_at.is_none() && interval_over),
        );
        map.insert(
            "interval_missing".into(),
            json!(plan.withdrawn_at.is_none() && interval_missing),
        );
        map.insert(
            "interval_text".into(),
            json!(plan.interval.as_ref().map(|i| i.text.clone())),
        );
    }
    value
}

/// 上报表单回填（查重提示后确认用）。
struct ReportForm {
    code: String,
    kind: String,
    plan_date: String,
    note: String,
}

/// 月计划页：看的月份（默认下月，即本月要报的那个月）的三类计划、标红、二级达标、一级年度进度。
fn month_page(
    ctx: &Ctx<'_>,
    req: &Req,
    month: &str,
    flash: Flash,
    pending: Option<(ReportForm, Vec<plans_pg::ExistingPlan>)>,
) -> PageResult {
    let today = today();
    let month = if parse_month(month).is_some() {
        month.to_string()
    } else {
        next_month_of(today)
    };
    let scope = scope(ctx);
    let divisions = visible_divisions_pg(ctx)?;
    let mut db = ctx.db()?;
    let settings = plans_pg::settings(&mut *db)?;
    let rows = plans_pg::plans_in_months(
        &mut *db,
        &scope,
        std::slice::from_ref(&month),
        None,
        settings.interval_days,
    )?;
    let level2 = plans::level2_status(
        &divisions,
        &plans_pg::level2_counts(&mut *db, &scope, &month)?,
    );
    let level1 = plans_pg::level1_overview(&mut *db, &scope, &divisions, &month)?;
    let devices: Vec<Value> = crate::reporting::pg::visible_devices(&mut *db, &scope)?
        .into_iter()
        .map(|d| json!({"code": d.code, "name": d.name, "division": d.division}))
        .collect();
    drop(db);
    let active: Vec<&PlanRow> = rows.iter().filter(|p| p.withdrawn_at.is_none()).collect();
    let (ready, publish_text) = publish_status(today, settings.publish_day);
    // 上面的总数按全月算；下面的表按事业部、设备筛选并分页（工单 #67 ①）
    let filter = ListFilter::from_req(req);
    let shown: Vec<&PlanRow> = rows.iter().filter(|p| plan_matches(&filter, p)).collect();
    let page = Page::new(req, "page", PAGE_SIZE, shown.len() as i64);
    let pager = page.view(req, "/maintenance-plans", "list", "条");
    // 表单提交完仍停在这个月、这一页
    let mut here = paging::current_query(req);
    if req.q("month").is_none() {
        here = [format!("month={month}"), here].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("&");
    }
    let shown: Vec<Value> = page.slice(shown).into_iter().map(plan_json).collect();
    let pending = pending.map(|(form, existing)| {
        json!({"code": form.code, "kind": form.kind, "plan_date": form.plan_date, "note": form.note, "existing": existing})
    });
    let data = json!({
        "month": month,
        "prev_month": shift_month(&month, -1),
        "next_month": shift_month(&month, 1),
        "is_next_month": month == next_month_of(today),
        "publish_ready": ready,
        "publish_text": publish_text,
        "settings": settings,
        "rows": shown,
        "pager": pager,
        "lf": filter.view(division_units(&divisions)),
        "here": here,
        "active_count": active.len(),
        "duplicate_count": active.iter().filter(|p| p.is_duplicate()).count(),
        "interval_over_count": active.iter().filter(|p| p.interval.as_ref().is_some_and(|i| i.over)).count(),
        "interval_missing_count": active.iter().filter(|p| p.interval.as_ref().is_some_and(|i| i.missing_base)).count(),
        "level2": level2,
        "level2_short": level2.iter().filter(|s| !s.met).count(),
        "level1": level1,
        "kinds": KINDS,
        "devices": devices,
        "pending": pending,
        "today": today.to_string(),
    });
    Ok(ctx.render("maintenance_plans.html", data, flash))
}

/// 上报一条计划：命中查重先提示，确认后照样上报并标红提醒设备部门。
fn report(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("report_maintenance_plans") {
        return Ok(ctx.forbidden());
    }
    let form = ReportForm {
        code: req.f("device_code"),
        kind: req.f("kind"),
        plan_date: req.f("plan_date"),
        note: req.f("note"),
    };
    let back = req.f("month");
    let plan = match checked_new_plan(&form.kind, &form.plan_date, &form.note, today()) {
        Ok(plan) => plan,
        Err(reason) => {
            return month_page(
                ctx, req,
                &back,
                Some(("error", format!("没有上报：{reason}"))),
                None,
            );
        }
    };
    let scope = scope(ctx);
    let device = crate::devices::pg::find_active_by_code(&mut *ctx.db()?, &form.code)?
        .filter(|d| scope.can_see(&d.division));
    let Some(device) = device else {
        let text = format!(
            "没有上报：设备名单里没有在用的「{}」，或不在你管的事业部",
            form.code
        );
        return month_page(ctx, req, &back, Some(("error", text)), None);
    };
    let confirmed = req.f("confirm") == "1";
    let who = actor(ctx);
    let month = plan.plan_month();
    let outcome = match refusal(ctx.write("上报保养与精度检测计划", |tx| {
        plans_pg::report_plan(tx, &scope, &device, &plan, confirmed, &who)
    }))? {
        Ok(outcome) => outcome,
        Err(reason) => {
            return month_page(
                ctx, req,
                &month,
                Some(("error", format!("没有上报：{reason}"))),
                None,
            );
        }
    };
    match outcome {
        ReportOutcome::NeedsConfirm(existing) => {
            let text = format!(
                "{} {} 的{}已有 {} 条计划（同设备、同类型、同月份）。确实要再报一条的，请在下方确认；确认后照样上报，计划表上标红并提醒设备部门核对。",
                device.code,
                month,
                plan.kind,
                existing.len()
            );
            month_page(ctx, req, &month, Some(("warn", text)), Some((form, existing)))
        }
        ReportOutcome::Saved {
            duplicate: true, ..
        } => {
            let text = format!(
                "已上报 {} {} {}。这是同月重复的计划，表上已标红，并已提醒设备部门核对。",
                device.code, plan.kind, plan.plan_date
            );
            month_page(ctx, req, &month, Some(("warn", text)), None)
        }
        ReportOutcome::Saved { .. } => {
            let mut text = format!(
                "已上报 {}（{}）{} {}。",
                device.code, device.name, plan.kind, plan.plan_date
            );
            if plan.kind == KIND_PRECISION {
                let settings = plans_pg::settings(&mut *ctx.db()?)?;
                let rows = plans_pg::plans_in_months(
                    &mut *ctx.db()?,
                    &scope,
                    std::slice::from_ref(&month),
                    Some(KIND_PRECISION),
                    settings.interval_days,
                )?;
                if let Some(check) = rows
                    .iter()
                    .filter(|p| p.device_id == device.id && p.withdrawn_at.is_none())
                    .filter_map(|p| p.interval.as_ref())
                    .find(|i| i.over || i.missing_base)
                {
                    text.push_str(&format!("提醒：{}（已照常上报，表上标红）。", check.text));
                }
            }
            month_page(ctx, req, &month, Some(("ok", text)), None)
        }
    }
}

/// 撤回一条计划。不在范围内的一律 404。
fn withdraw(ctx: &Ctx<'_>, req: &Req, plan_id: i64) -> PageResult {
    if !ctx.account.can("report_maintenance_plans") {
        return Ok(ctx.forbidden());
    }
    let scope = scope(ctx);
    match plans_pg::plan_owner(&mut *ctx.db()?, plan_id)? {
        Some((_, division)) if scope.can_see(&division) => {}
        _ => return Ok(ctx.not_found()),
    }
    let reason = req.f("reason");
    let who = actor(ctx);
    let flash = match refusal(ctx.write("撤回保养与精度检测计划", |tx| {
        plans_pg::withdraw_plan(tx, &scope, plan_id, &reason, &who)
    }))? {
        Ok(()) => (
            "ok",
            "已撤回这条计划（撤回的不计入指标、不参与查重，表上划掉显示）。".to_string(),
        ),
        Err(reason) => ("error", format!("没有撤回：{reason}")),
    };
    month_page(ctx, req, &req.f("month"), Some(flash), None)
}

/// 年度精度检测计划：按月列出全年的精度检测排期，间隔超阈值或缺上次检测时间的标红。
fn precision_page(ctx: &Ctx<'_>, req: &Req, year: &str) -> PageResult {
    let today = today();
    // 年底上报下一年度计划：12 月默认看明年
    let default_year = if today.month() == 12 {
        today.year() + 1
    } else {
        today.year()
    };
    let year = year
        .parse::<i32>()
        .ok()
        .filter(|y| (2000..=2100).contains(y))
        .unwrap_or(default_year);
    let scope = scope(ctx);
    let mut db = ctx.db()?;
    let settings = plans_pg::settings(&mut *db)?;
    let rows = plans_pg::plans_in_months(
        &mut *db,
        &scope,
        &plans::year_months(year),
        Some(KIND_PRECISION),
        settings.interval_days,
    )?;
    drop(db);
    let divisions = visible_divisions_pg(ctx)?;
    // 每月几条（全年总览），下面的表按计划月份排、可筛选、分页
    let months: Vec<Value> = plans::year_months(year)
        .into_iter()
        .map(|month| {
            let active = rows.iter().filter(|p| p.plan_month == month && p.withdrawn_at.is_none()).count();
            json!({"month": month, "active": active})
        })
        .collect();
    let filter = ListFilter::from_req(req);
    let mut shown: Vec<&PlanRow> = rows.iter().filter(|p| plan_matches(&filter, p)).collect();
    shown.sort_by(|a, b| a.plan_month.cmp(&b.plan_month));
    let page = Page::new(req, "page", PAGE_SIZE, shown.len() as i64);
    let pager = page.view(req, "/maintenance-plans/precision", "list", "条");
    let shown: Vec<Value> = page.slice(shown).into_iter().map(plan_json).collect();
    let active: Vec<&PlanRow> = rows.iter().filter(|p| p.withdrawn_at.is_none()).collect();
    let data = json!({
        "year": year,
        "prev_year": year - 1,
        "next_year": year + 1,
        "months": months,
        "rows": shown,
        "pager": pager,
        "lf": filter.view(division_units(&divisions)),
        "settings": settings,
        "active_count": active.len(),
        "interval_over_count": active.iter().filter(|p| p.interval.as_ref().is_some_and(|i| i.over)).count(),
        "interval_missing_count": active.iter().filter(|p| p.interval.as_ref().is_some_and(|i| i.missing_base)).count(),
        "duplicate_count": active.iter().filter(|p| p.is_duplicate()).count(),
    });
    Ok(ctx.render("maintenance_precision.html", data, None))
}

/// 上次精度检测时间：范围内在用设备的现有值、批量导入入口与填报表下载。
fn last_tests_page(
    ctx: &Ctx<'_>,
    req: &Req,
    flash: Flash,
    errors: Option<Vec<(usize, String, String)>>,
) -> PageResult {
    let rows = plans_pg::last_tests(&mut *ctx.db()?, &scope(ctx))?;
    let filled = rows.iter().filter(|r| r.last_date.is_some()).count();
    let errors: Option<Vec<Value>> = errors.map(|list| {
        list.into_iter()
            .map(|(line, code, reason)| json!({"line": line, "code": code, "reason": reason}))
            .collect()
    });
    let total = rows.len();
    let filter = ListFilter::from_req(req);
    let only_missing = req.q("missing") == Some("1");
    let shown: Vec<_> = rows
        .into_iter()
        .filter(|r| filter.matches(&r.division, "", &r.code, &r.name) && !(only_missing && r.last_date.is_some()))
        .collect();
    let page = Page::new(req, "page", PAGE_SIZE, shown.len() as i64);
    let pager = page.view(req, "/maintenance-plans/last-tests", "list", "台");
    let data = json!({
        "rows": page.slice(shown),
        "pager": pager,
        "lf": filter.view(division_units(&visible_divisions_pg(ctx)?)),
        "only_missing": only_missing,
        "total": total,
        "filled": filled,
        "missing": total - filled,
        "errors": errors,
        "date_header": LAST_TEST_DATE_HEADERS[0],
        "date_headers": LAST_TEST_DATE_HEADERS.join("」「"),
        "max_rows": plans::MAX_LAST_TEST_ROWS,
    });
    Ok(ctx.render("maintenance_last_tests.html", data, flash))
}

/// 下载「上次精度检测时间」填报表（范围内在用设备与现有值），记导出审计。
fn last_tests_sheet(ctx: &Ctx<'_>) -> PageResult {
    if !ctx.account.can("report_maintenance_plans") {
        return Ok(ctx.not_found());
    }
    let rows = plans_pg::last_tests(&mut *ctx.db()?, &scope(ctx))?;
    let sheet_rows: Vec<(String, String, String, Option<String>, String)> = rows
        .iter()
        .map(|r| {
            (
                r.code.clone(),
                r.name.clone(),
                r.division.clone(),
                r.last_date.clone(),
                r.note.clone(),
            )
        })
        .collect();
    let data = plans::last_test_sheet(&sheet_rows)?;
    let filename = format!("上次精度检测时间填报表-{}.xlsx", today());
    let (who, scope_text) = (actor(ctx), ctx.account.scope_text());
    ctx.write("上次精度检测时间填报表导出审计", |tx| {
        Ok(audit_trail::pg::record_export(
            tx,
            &who,
            EXPORT_LAST_TESTS_SHEET,
            &scope_text,
            rows.len() as i64,
            "台设备",
            Some(&filename),
        )?)
    })?;
    Ok(super::super::bytes(
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        data,
        Some(&filename),
    ))
}

/// 批量导入上次精度检测时间：整表校验，任何一行不对整表不写、逐行给原因。
fn import_last_tests(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("report_maintenance_plans") {
        return Ok(ctx.forbidden());
    }
    let Some((_, bytes)) = req.file("file") else {
        return last_tests_page(
            ctx, req,
            Some(("error", "请选择要导入的 Excel 文件（.xlsx）".into())),
            None,
        );
    };
    let lines = match plans::parse_last_tests(bytes, today()) {
        Ok(lines) => lines,
        Err(error) => {
            return last_tests_page(ctx, req, Some(("error", format!("没有导入：{}", error.0))), None);
        }
    };
    if lines.is_empty() {
        return last_tests_page(
            ctx, req,
            Some(("error", "没有导入：表里没有填设备编号的行".into())),
            None,
        );
    }
    let outcome = plans_pg::import_last_tests(&mut *ctx.db()?, &scope(ctx), &lines, &actor(ctx))?;
    if !outcome.errors.is_empty() {
        let text = format!(
            "没有导入：{} 行里有 {} 行不对，整表都没有写入。请按下面的原因改好后重新导入。",
            outcome.rows,
            outcome.errors.len()
        );
        return last_tests_page(ctx, req, Some(("error", text)), Some(outcome.errors));
    }
    let text = format!(
        "已导入 {} 台设备的上次精度检测时间，其中新增或改动 {} 台（与现有值相同的没有改）。",
        outcome.rows, outcome.changed
    );
    last_tests_page(ctx, req, Some(("ok", text)), None)
}

/// 设置页：一级保养年度指标、精度检测间隔阈值、出表时点。没有权限的一律 404。
fn settings_page(ctx: &Ctx<'_>, year: &str, flash: Flash) -> PageResult {
    if !ctx.account.can("manage_maintenance_quotas") {
        return Ok(ctx.not_found());
    }
    let today = today();
    let default_year = if today.month() == 12 {
        today.year() + 1
    } else {
        today.year()
    };
    let year = year
        .parse::<i32>()
        .ok()
        .filter(|y| (2000..=2100).contains(y))
        .unwrap_or(default_year);
    let mut divisions = visible_divisions_pg(ctx)?;
    let mut db = ctx.db()?;
    for row in db.query(
        "SELECT DISTINCT division FROM maintenance_quotas WHERE year=$1",
        &[&(year as i64)],
    )? {
        let division: String = row.get(0);
        if !divisions.contains(&division) {
            divisions.push(division);
        }
    }
    divisions.sort();
    let settings = plans_pg::settings(&mut *db)?;
    let quotas = plans_pg::quota_rows(&mut *db, &divisions, year)?;
    let mut args = SqlArgs::new();
    let sql = format!(
        "SELECT ts, actor, action, detail FROM audit_log WHERE action IN ({}, {}) ORDER BY id DESC LIMIT {}",
        args.push(AUDIT_QUOTA.to_string()),
        args.push(AUDIT_SETTINGS.to_string()),
        args.push(HISTORY_LIMIT)
    );
    let history = query_json_pg(&mut *db, &sql, &args)?;
    drop(db);
    let data = json!({
        "year": year,
        "prev_year": year - 1,
        "next_year": year + 1,
        "settings": settings,
        "quotas": quotas,
        "history": history,
        "interval_range": plans::INTERVAL_DAYS_RANGE,
        "publish_range": plans::PUBLISH_DAY_RANGE,
    });
    Ok(ctx.render("maintenance_settings.html", data, flash))
}

fn save_settings(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_maintenance_quotas") {
        return Ok(ctx.not_found());
    }
    let year = req.f("year");
    let (interval, day) = match checked_settings(&req.f("interval_days"), &req.f("publish_day")) {
        Ok(values) => values,
        Err(reason) => {
            return settings_page(ctx, &year, Some(("error", format!("没有保存：{reason}"))));
        }
    };
    let who = actor(ctx);
    ctx.write("改保养与精度检测计划设置", |tx| {
        plans_pg::save_settings(tx, interval, day, &who)
    })?;
    let text = format!(
        "已保存：精度检测间隔超过 {interval} 天标红提醒；每月 {day} 号之后出下个月的合并计划表。"
    );
    settings_page(ctx, &year, Some(("ok", text)))
}

fn save_quota(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("manage_maintenance_quotas") {
        return Ok(ctx.not_found());
    }
    let year_text = req.f("year");
    let division = req.f("division");
    let Ok(year) = year_text.parse::<i32>() else {
        return settings_page(
            ctx,
            &year_text,
            Some(("error", "没有保存：年份不对".into())),
        );
    };
    let Ok(target) = req.f("target").parse::<i64>() else {
        return settings_page(
            ctx,
            &year_text,
            Some(("error", format!("没有保存：{division} 的指标要填整数台次"))),
        );
    };
    let who = actor(ctx);
    let flash = match refusal(ctx.write("设一级保养年度指标", |tx| {
        plans_pg::set_quota(tx, &division, year, target, &who)
    }))? {
        Ok(()) => (
            "ok",
            format!("已保存：{division} {year} 年一级保养指标 {target} 台次。"),
        ),
        Err(reason) => ("error", format!("没有保存：{reason}")),
    };
    settings_page(ctx, &year_text, Some(flash))
}
