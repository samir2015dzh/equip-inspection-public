//! 管理端页面处理函数（主系统，内网）：路由分派 + 各页面的查询与动作。
//!
//! 在双端架构里的位置：web/mod.rs 已完成身份认证与 CSRF 校验，这里拿到 `Ctx`（库连接 + 当前账号）后按路径分派。
//! 业务规则不在这里写：判定（ledger）、异常事件（events）、导入（device_import / ferry_import）、照片（photos）、
//! 报表（reporting）等都调用各自模块；本文件只做「取数 → 交给模板」与「校验表单 → 调业务函数 → 当场给结果」。
//!
//! 授权口径（业务规格「其他已讨论要点·权限」）：
//!   - 动作按权限表（identity::PERMISSIONS）校验，没有权限一律 403 页；
//!   - 事业部设备员只看/管本事业部（可兼管多个）：列表在 SQL 里按事业部过滤，单条访问越权一律 404（不暴露存在与否）。
//!
//! 易用性口径（需求文档常驻规则）：POST 处理完直接渲染动作所在页面，页面顶部当场给出成功/失败说明，不靠跳转后再找。
//!
//! #19 二期页面（二维码标签打印、设备停用与停用恢复、API 令牌、备份与恢复）在子模块 phase2（pages_phase2.rs）。
//! #20 三期各块页面在各自子模块（pages_<块>.rs：审计与后台更正、复核分级、批量免检、模板核对草稿、点检月汇总包、
//! 待办工作台、上传耗时、设备身份与试点；#21 采集端设置），由 PHASE3_ROUTES 先行分派；已被三期接管的一二期路由（标红复核、ERP 单号、
//! 模板上传、首页）已从本文件移除。

#[path = "pages_phase2.rs"]
mod phase2;
#[path = "pages_audit.rs"]
mod pages_audit;
#[path = "pages_review.rs"]
mod pages_review;
#[path = "pages_devgov.rs"]
mod pages_devgov;
#[path = "pages_template_drafts.rs"]
mod pages_template_drafts;
#[path = "pages_monthly.rs"]
mod pages_monthly;
#[path = "pages_workbench.rs"]
mod pages_workbench;
#[path = "pages_upload.rs"]
mod pages_upload;
#[path = "pages_pilot.rs"]
mod pages_pilot;
#[path = "pages_collector.rs"]
mod pages_collector;

/// #20 三期各块的路由（各自子模块，先于一二期路由匹配；返回 None 表示不归该块）。
const PHASE3_ROUTES: &[fn(&Ctx<'_>, &Req, &[&str], bool) -> Option<PageResult>] = &[
    pages_audit::route,
    pages_review::route,
    pages_devgov::route,
    pages_template_drafts::route,
    pages_monthly::route,
    pages_workbench::route,
    pages_upload::route,
    pages_pilot::route,
    pages_collector::route,
];

/// #20 三期各块的页面模板，交给 web::AppState::new 注册。
pub(super) fn phase3_templates() -> Vec<(&'static str, &'static str)> {
    [pages_audit::TEMPLATES, pages_review::TEMPLATES, pages_devgov::TEMPLATES, pages_template_drafts::TEMPLATES, pages_monthly::TEMPLATES, pages_workbench::TEMPLATES, pages_upload::TEMPLATES, pages_pilot::TEMPLATES, pages_collector::TEMPLATES].concat()
}

use super::{Ctx, Req, bytes};
use crate::devices::{self, Device, EXEMPT_STATUSES, STATUS_IN_USE};
use crate::{config_publish, device_import, events, ferry_import, ledger, photos, reporting, templates_store};
use crate::identity::{ROLE_DIVISION_STAFF, ROLES};
use crate::scope::Scope;
use crate::store::audit;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use chrono::Duration;
use ei_core::calendar::{
    InspectionMonth, SHIFTS_IN_ORDER, Shift, factory_now, inspection_month_of, parse_date, parse_shift_plan,
    shift_plan_names,
};
use ei_core::item_rules::range_text;
use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// 处理结果：页面应答；出错（库错误等意外）由 `route` 统一转成 500 提示页。
pub(super) type PageResult = anyhow::Result<Response>;

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

/// 列表页最多显示的行数（原型规模足够；更早的按条件筛选查看）。
const LIST_LIMIT: i64 = 300;
/// 漏检名单与免检清单默认往回看的天数（约一个点检月）。
const MISSING_LOOKBACK_DAYS: i64 = 31;

/// 路由分派。
pub fn route(mut ctx: Ctx<'_>, req: &Req) -> Response {
    let segments: Vec<&str> = req.path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let post = req.method == Method::POST;
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    let phase3 = PHASE3_ROUTES.iter().find_map(|route| route(&ctx, req, &segments, post));
    let result = if let Some(result) = phase3 { result } else { match (post, segments.as_slice()) {
        (false, []) => dashboard(&ctx),
        // 身份映射（#3）
        (false, ["identities"]) => identities(&ctx, None),
        (true, ["identities", "save"]) => identity_save(&ctx, req),
        (true, ["identities", "disable"]) => identity_disable(&ctx, req),
        // 模板（第 1 条、#10）
        (false, ["templates"]) => templates_page(&ctx, None),
        // 上传、草稿核对与发布（#10 第 6 条，#20 三期）在 pages_template_drafts
        (false, ["templates", _, "versions"]) => match id(1) {
            Some(template_id) => template_versions(&ctx, template_id, None),
            None => Ok(ctx.not_found()),
        },
        // 设备名单（单独维护）、名单导入两步预检（#11 第 2 条）
        (false, ["devices"]) => devices_page(&ctx, req, None),
        (false, ["devices", "new"]) => device_new_form(&ctx, None, &Map::new()),
        (true, ["devices", "new"]) => device_create(&ctx, req),
        (true, ["devices", "import"]) => device_import_preview(&ctx, req),
        (true, ["devices", "import", _, "commit"]) => match id(2) {
            Some(batch_id) => device_import_commit(&ctx, batch_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["labels"]) => phase2::labels_page(&ctx, req, None),
        (false, ["labels.pdf"]) => phase2::labels_pdf(&ctx, req),
        (false, ["api-tokens"]) => phase2::api_tokens_page(&ctx, None, None),
        (true, ["api-tokens"]) => phase2::api_token_issue(&ctx, req),
        (true, ["api-tokens", "revoke-all"]) => phase2::api_token_revoke_all(&ctx, req),
        (true, ["api-tokens", _, "revoke"]) => match id(1) {
            Some(token_id) => phase2::api_token_revoke(&ctx, req, token_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["backup"]) => phase2::backup_page(&ctx, None),
        (true, ["backup", "settings"]) => phase2::backup_settings_save(&ctx, req),
        (true, ["backup", "run"]) => phase2::backup_request(&ctx, crate::backup::ACTION_BACKUP, None),
        (true, ["backup", backup_id, "verify"]) => phase2::backup_request(&ctx, crate::backup::ACTION_VERIFY, Some(backup_id)),
        (false, ["backup", backup_id, "restore"]) => phase2::restore_confirm(&ctx, backup_id, None),
        (true, ["backup", backup_id, "restore"]) => phase2::restore_submit(&ctx, req, backup_id),
        (false, ["devices", _, page]) => match id(1) {
            Some(device_id) => phase2::device_subpage(&ctx, device_id, page),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, "retire"]) => match id(1) {
            Some(device_id) => with_device(&ctx, device_id, |ctx, device| phase2::retire_submit(ctx, req, device)),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, "restore"]) => match id(1) {
            Some(device_id) => with_device(&ctx, device_id, |ctx, device| phase2::restore_device_submit(ctx, req, device)),
            None => Ok(ctx.not_found()),
        },
        (false, ["devices", _]) => match id(1) {
            Some(device_id) => with_device(&ctx, device_id, |ctx, device| device_detail(ctx, device, None)),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, action]) => match id(1) {
            Some(device_id) => device_action(&ctx, req, device_id, action),
            None => Ok(ctx.not_found()),
        },
        // 班组（第 9 条）
        (false, ["teams"]) => teams_page(&ctx, None),
        (true, ["teams", "new"]) => team_create(&ctx, req),
        (true, ["teams", _, "shift_plan"]) => match id(1) {
            Some(team_id) => team_shift_plan(&ctx, req, team_id),
            None => Ok(ctx.not_found()),
        },
        // 点检记录、照片
        (false, ["records"]) => records_page(&ctx, req),
        (false, ["records", _]) => match id(1) {
            Some(submission_id) => record_detail(&ctx, submission_id, None),
            None => Ok(ctx.not_found()),
        },
        (false, ["photos", name]) => photo(&ctx, req, name),
        // 异常事件（第 4 条）
        (false, ["events"]) => events_page(&ctx, req, None),
        (false, ["events.xlsx"]) => events_export(&ctx, req),
        (true, ["events", _, action]) => match id(1) {
            Some(event_id) => event_action(&ctx, req, event_id, action),
            None => Ok(ctx.not_found()),
        },
        // 标红待复核（第 2 条）：#20 三期由复核分级协同块接管（web/pages_review.rs）
        // 漏检名单与免检清单（第 7、8 条）
        (false, ["missing"]) => missing_page(&ctx),
        // 报表、点检月矩阵（第 7、10 条）
        (false, ["reports"]) => reports_page(&ctx, req),
        (false, ["matrix"]) => matrix_page(&ctx, req),
        (false, ["matrix.xlsx"]) => matrix_export(&ctx, req),
        // 摆渡导入、拦截待处理区、队列、通知（#8、#2）
        (false, ["imports"]) => imports_page(&ctx, None),
        (true, ["config", "publish"]) => config_publish_now(&ctx),
        (false, ["held"]) => held_page(&ctx, None),
        (true, ["held", _, action]) => match id(1) {
            Some(held_id) => held_action(&mut ctx, req, held_id, action),
            None => Ok(ctx.not_found()),
        },
        (false, ["queue"]) => queue_page(&ctx, None),
        (true, ["queue", _, "retry"]) => match id(1) {
            Some(task_id) => queue_retry(&ctx, task_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["notifications"]) => notifications_page(&ctx, None),
        (true, ["notifications", _, "handle"]) => match id(1) {
            Some(notice_id) => notification_handle(&ctx, req, notice_id),
            None => Ok(ctx.not_found()),
        },
        _ => Ok(ctx.not_found()),
    } };
    result.unwrap_or_else(|error| {
        tracing::error!("管理端 {} {} 处理失败：{error:#}", req.method, req.path);
        ctx.message(StatusCode::INTERNAL_SERVER_ERROR, "操作失败", "服务器处理出错，没有保存任何改动。请稍后重试；反复出现请联系管理员。")
    })
}

// ---------------------------------------------------------------------------------------------
// 通用小工具
// ---------------------------------------------------------------------------------------------

/// 把查询结果按列名转成 JSON 对象列表（直接交给模板，省掉逐页定义结构体）。
fn query_json(connection: &Connection, sql: &str, parameters: &[SqlValue]) -> rusqlite::Result<Vec<Value>> {
    let mut statement = connection.prepare(sql)?;
    let names: Vec<String> = statement.column_names().iter().map(|n| n.to_string()).collect();
    let rows = statement.query_map(params_from_iter(parameters.iter()), |row| {
        let mut object = Map::new();
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null | ValueRef::Blob(_) => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(f) => json!(f),
                ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).to_string()),
            };
            object.insert(name.clone(), value);
        }
        Ok(Value::Object(object))
    })?;
    rows.collect()
}

/// 事业部范围过滤：事业部设备员追加「AND 列 IN (本人事业部…)」；设备部门、管理员看全部（空串）。口径见 scope::Scope。
fn scope(ctx: &Ctx<'_>, column: &str) -> (String, Vec<SqlValue>) {
    Scope::of_account(&ctx.account).sql(column)
}

/// 当前账号可见的在用设备（按编号排序）——与只读 API 同一个取数函数（reporting::visible_devices）。
fn visible_devices(ctx: &Ctx<'_>) -> rusqlite::Result<Vec<Device>> {
    reporting::visible_devices(&ctx.conn, &Scope::of_account(&ctx.account))
}

/// 取设备并校验范围：不存在或越权都回 404。
fn with_device(ctx: &Ctx<'_>, device_id: i64, then: impl FnOnce(&Ctx<'_>, Device) -> PageResult) -> PageResult {
    match devices::get_device(&ctx.conn, device_id)? {
        Some(device) if ctx.account.can_see_division(&device.division) => then(ctx, device),
        _ => Ok(ctx.not_found()),
    }
}

/// 操作人留痕用的名字：显示名（用户名）。
fn actor(ctx: &Ctx<'_>) -> String {
    if ctx.account.display_name.is_empty() {
        ctx.account.username.clone()
    } else {
        format!("{}（{}）", ctx.account.display_name, ctx.account.username)
    }
}

/// 班次键 → 中文名（认不出的原样）。
fn shift_name(key: &str) -> String {
    Shift::from_key(key).map(|s| s.name().to_string()).unwrap_or_else(|| key.to_string())
}

/// 给 JSON 行补一个字段。
fn put(row: &mut Value, key: &str, value: Value) {
    if let Value::Object(map) = row {
        map.insert(key.to_string(), value);
    }
}

/// 取 JSON 行里的文字字段。
fn text_of(row: &Value, key: &str) -> String {
    row.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// 当前账号可见的事业部（设备员 = 本人事业部；其他 = 设备名单里出现过的全部事业部）。
fn visible_divisions(ctx: &Ctx<'_>) -> rusqlite::Result<Vec<String>> {
    reporting::visible_divisions(&ctx.conn, &Scope::of_account(&ctx.account))
}

/// 班次复选框（name=shift_plan，可多选）→ 应检班次键串；一个都没勾 = 报错（不许把设备设成「哪班都不检」，那该走设备状态）。
fn shift_plan_from_form(req: &Req) -> Result<String, String> {
    let chosen = req.f_all("shift_plan");
    if chosen.is_empty() {
        return Err("至少勾选一个应检班次；整台设备不点检请设设备状态（闲置/封存/停运）".into());
    }
    parse_shift_plan(&chosen.join(","))
}

/// 应检班次选项（按时间先后：晚、早、中），给模板画复选框。
fn shift_options(plan: &str) -> Value {
    Value::Array(
        SHIFTS_IN_ORDER
            .iter()
            .map(|s| json!({"key": s.key(), "name": s.name(), "span": s.span_text(), "checked": plan.split(',').any(|k| k == s.key())}))
            .collect(),
    )
}

/// 无权限时直接返回 403 页。
macro_rules! require {
    ($ctx:expr, $permission:literal) => {
        if !$ctx.account.can($permission) {
            return Ok($ctx.forbidden());
        }
    };
}

// ---------------------------------------------------------------------------------------------
// 完成情况（首页）
// ---------------------------------------------------------------------------------------------

/// 今日完成情况：按「设备 × 班次」列出状态（业务规格 第 7 条：按设备×班次，不按人）。
fn dashboard(ctx: &Ctx<'_>) -> PageResult {
    Ok(ctx.render("dashboard.html", dashboard_data(ctx)?, None))
}

/// 首页完成情况的数据（#20 三期：首页由工作台块接管，在这份数据上加「一屏待办」，见 pages_workbench.rs）。
fn dashboard_data(ctx: &Ctx<'_>) -> anyhow::Result<Value> {
    let now = factory_now();
    let today = now.date_naive();
    let ledger = ledger::ShiftLedger::load(&ctx.conn, visible_devices(ctx)?, today, today)?;
    let mut counts: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut rows = Vec::new();
    for device in &ledger.devices {
        let cells: Vec<Value> = SHIFTS_IN_ORDER
            .iter()
            .map(|&shift| {
                let (label, style) = ledger.state(device, today, shift, &now).label();
                *counts.entry(label).or_default() += 1;
                json!({"label": label, "style": style})
            })
            .collect();
        rows.push(json!({"device": device, "cells": cells}));
    }
    let shifts: Vec<Value> = SHIFTS_IN_ORDER.iter().map(|s| json!({"name": s.name(), "span": s.span_text()})).collect();
    let counts: Vec<Value> = counts.into_iter().map(|(label, n)| json!({"label": label, "count": n})).collect();
    // 备份连续失败告警（#7 第 3 条：连续失败要在主系统首页告警，所有角色都看得到）
    Ok(json!({"today": today.to_string(), "shifts": shifts, "rows": rows, "counts": counts, "backup_alert": phase2::backup_alert(ctx)}))
}

// ---------------------------------------------------------------------------------------------
// 身份映射（#3：认证归 Authelia、授权归应用）
// ---------------------------------------------------------------------------------------------

fn identities(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    require!(ctx, "manage_identities");
    let rows: Vec<Value> = crate::identity::list_mappings(&ctx.conn)?
        .into_iter()
        .map(|(account, active, note, by, at)| json!({"account": account, "active": active, "note": note, "updated_by": by, "updated_at": at}))
        .collect();
    Ok(ctx.render("identities.html", json!({"rows": rows, "roles": ROLES}), flash))
}

fn identity_save(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "manage_identities");
    let username = req.f("username");
    // 事业部可写多个，用逗号或顿号分隔（设备员兼管多个事业部）
    let divisions: Vec<String> = req.f("divisions").split([',', '，', '、']).map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect();
    let result = crate::identity::save_mapping(
        &ctx.conn,
        &username,
        &req.f("role"),
        &divisions,
        req.f("active") == "1",
        &req.f("display_name"),
        &req.f("note"),
        &actor(ctx),
    );
    match result {
        Ok(()) => identities(ctx, Some(("ok", format!("已保存 {username} 的映射，立即生效（每次请求实时查库）")))),
        Err(error) => identities(ctx, Some(("error", format!("没有保存：{error}")))),
    }
}

fn identity_disable(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "manage_identities");
    let username = req.f("username");
    if username == ctx.account.username {
        return identities(ctx, Some(("error", "不能停用自己正在使用的账号映射".into())));
    }
    match crate::identity::disable_mapping(&ctx.conn, &username, &actor(ctx)) {
        Ok(()) => identities(ctx, Some(("ok", format!("已停用 {username}：该账号再访问只会看到无权限页")))),
        Err(error) => identities(ctx, Some(("error", format!("没有停用：{error}")))),
    }
}

// ---------------------------------------------------------------------------------------------
// 点检模板（业务规格 第 1 条；#10 版本固化）
// ---------------------------------------------------------------------------------------------

fn templates_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let rows = query_json(
        &ctx.conn,
        "SELECT t.id, t.name, t.current_version, t.created_at, \
         (SELECT COUNT(*) FROM devices d WHERE d.template_id=t.id AND d.retired_at IS NULL) AS device_count \
         FROM templates t ORDER BY t.name",
        &[],
    )?;
    // 待核对的草稿（#10 第 6 条：上传只成草稿，核对后才发布），见 pages_template_drafts
    let drafts = crate::template_drafts::open_drafts(&ctx.conn)?;
    Ok(ctx.render("templates.html", json!({"rows": rows, "drafts": drafts}), flash))
}

fn template_versions(ctx: &Ctx<'_>, template_id: i64, flash: Flash) -> PageResult {
    let template = query_json(&ctx.conn, "SELECT id, name, current_version FROM templates WHERE id=?", &[SqlValue::Integer(template_id)])?;
    let Some(template) = template.into_iter().next() else { return Ok(ctx.not_found()) };
    let versions = query_json(
        &ctx.conn,
        "SELECT version, change_summary, source, published_by, published_at FROM template_versions WHERE template_id=? ORDER BY version DESC",
        &[SqlValue::Integer(template_id)],
    )?;
    let items: Vec<Value> = templates_store::current_items(&ctx.conn, template_id)?
        .unwrap_or_default()
        .iter()
        .map(|item| {
            json!({
                "seq": item.seq, "part": item.part, "name": item.name, "standard": item.standard, "method": item.method,
                "fill_kind": item.fill_kind.name(), "range": range_text(item.range.as_ref()), "range_source": item.range_source,
                "required": item.required, "safety_critical": item.safety_critical,
            })
        })
        .collect();
    Ok(ctx.render("template_versions.html", json!({"template": template, "versions": versions, "items": items}), flash))
}

// ---------------------------------------------------------------------------------------------
// 设备名单
// ---------------------------------------------------------------------------------------------

/// 模板编号 → 名称。
fn template_names(connection: &Connection) -> rusqlite::Result<BTreeMap<i64, String>> {
    let mut statement = connection.prepare("SELECT id, name FROM templates")?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
    rows.collect()
}

fn devices_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    let today = factory_now().date_naive();
    let names = template_names(&ctx.conn)?;
    let division_filter = req.q("division").unwrap_or_default().to_string();
    let keyword = req.q("q").unwrap_or_default().to_string();
    let mut rows = Vec::new();
    for device in visible_devices(ctx)? {
        if !division_filter.is_empty() && device.division != division_filter {
            continue;
        }
        if !keyword.is_empty() && !device.code.contains(&keyword) && !device.name.contains(&keyword) {
            continue;
        }
        let plan = devices::shift_plan_on(&ctx.conn, device.id, today)?;
        let status = devices::status_on(&ctx.conn, device.id, today)?;
        let template = device.template_id.and_then(|id| names.get(&id).cloned()).unwrap_or_else(|| "（未绑定）".into());
        rows.push(json!({"device": device, "plan": shift_plan_names(&plan), "status": status, "template": template}));
    }
    let data = json!({
        "rows": rows, "divisions": visible_divisions(ctx)?, "division_filter": division_filter, "keyword": keyword,
        "retired": phase2::retired_devices(ctx)?,
    });
    Ok(ctx.render("devices.html", data, flash))
}

/// 新增设备表单（form：回填已填内容，出错时不让人重填）。
fn device_new_form(ctx: &Ctx<'_>, flash: Flash, form: &Map<String, Value>) -> PageResult {
    require!(ctx, "maintain_device_list");
    let templates = query_json(&ctx.conn, "SELECT id, name FROM templates ORDER BY name", &[])?;
    let (clause, parameters) = scope(ctx, "division");
    let teams = query_json(&ctx.conn, &format!("SELECT name, division FROM teams WHERE 1=1{clause} ORDER BY division, name"), &parameters)?;
    let plan = form.get("plan").and_then(Value::as_str).unwrap_or(ei_core::calendar::ALL_SHIFT_KEYS_TEXT).to_string();
    let data = json!({
        "templates": templates, "teams": teams, "divisions": visible_divisions(ctx)?, "form": form,
        "shift_options": shift_options(&plan), "staff_only": ctx.account.role == ROLE_DIVISION_STAFF,
    });
    Ok(ctx.render("device_new.html", data, flash))
}

/// 新增设备：编号唯一（在用设备里）；新设备默认三班全检（业务规格 第 9 条）；令牌随建档生成。
fn device_create(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "maintain_device_list");
    let mut form = Map::new();
    for key in ["code", "name", "division", "team", "category", "template_id"] {
        form.insert(key.into(), Value::String(req.f(key)));
    }
    let fail = |text: String, form: &Map<String, Value>| device_new_form(ctx, Some(("error", format!("没有新增：{text}"))), form);
    let code = req.f("code");
    let division = req.f("division");
    let team = req.f("team");
    let plan = match shift_plan_from_form(req) {
        Ok(plan) => plan,
        Err(text) => return fail(text, &form),
    };
    form.insert("plan".into(), Value::String(plan.clone()));
    if code.is_empty() || division.is_empty() {
        return fail("设备编号和事业部必填".into(), &form);
    }
    if !ctx.account.can_see_division(&division) {
        return fail(format!("只能在本账号管辖的事业部（{}）下新增设备", ctx.account.scope_text()), &form);
    }
    if devices::find_active_by_code(&ctx.conn, &code)?.is_some() {
        return fail(format!("编号 {code} 已有在用设备，同一编号不能重复建档"), &form);
    }
    if !team.is_empty() && !team_exists(&ctx.conn, &division, &team)? {
        return fail(format!("{division} 下没有班组「{team}」，请先到班组页新建"), &form);
    }
    let template_id = req.f("template_id").parse::<i64>().ok();
    let today = factory_now().date_naive();
    let transaction = ctx.conn.unchecked_transaction()?;
    let new = devices::NewDevice {
        code: code.clone(),
        name: req.f("name"),
        division,
        team,
        category: req.f("category"),
        template_id,
        shift_plan: Some(plan),
        status: None,
    };
    let device_id = devices::create_device(&transaction, &new, &actor(ctx), today)?;
    transaction.commit()?;
    let device = devices::get_device(&ctx.conn, device_id)?.ok_or_else(|| anyhow::anyhow!("新设备读不回来"))?;
    let flash = format!("已新增设备 {code}。二维码令牌已生成；配置包会在后台下一轮自动发往采集端，到达后扫码即可填表。");
    device_detail(ctx, device, Some(("ok", flash)))
}

fn team_exists(connection: &Connection, division: &str, team: &str) -> rusqlite::Result<bool> {
    connection.query_row("SELECT EXISTS(SELECT 1 FROM teams WHERE division=? AND name=?)", params![division, team], |row| row.get(0))
}

/// 名单导入第一步：解析 + 逐行预检，结果存成待确认批次（不落库）。基础字段不含班组（#11 裁定①：班组受保护）。
fn device_import_preview(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "maintain_device_list");
    let Some((filename, data)) = req.file("file") else {
        return devices_page(ctx, req, Some(("error", "请先选择设备名单 Excel 文件（.xlsx）".into())));
    };
    let parsed = match device_import::parse_rows(data) {
        Ok(parsed) => parsed,
        Err(error) => return devices_page(ctx, req, Some(("error", format!("名单没有导入：{}", error.0)))),
    };
    let account = ctx.account.clone();
    let allowed = move |division: &str| account.can_see_division(division);
    let today = factory_now().date_naive();
    let rows = device_import::precheck(&ctx.conn, parsed, &allowed, today)?;
    let batch_id = device_import::save_preview(&ctx.conn, filename, &rows, &actor(ctx))?;
    render_import(ctx, batch_id, filename, &rows, None, None)
}

/// 名单导入第二步：确认提交（只提交非错误行，逐行各自成败）。
fn device_import_commit(ctx: &Ctx<'_>, batch_id: i64) -> PageResult {
    require!(ctx, "maintain_device_list");
    let filename: Option<String> =
        ctx.conn.query_row("SELECT filename FROM device_import_batches WHERE id=?", [batch_id], |row| row.get(0)).optional()?;
    let Some(filename) = filename else { return Ok(ctx.not_found()) };
    let account = ctx.account.clone();
    let allowed = move |division: &str| account.can_see_division(division);
    let today = factory_now().date_naive();
    let committed = device_import::commit_batch(&ctx.conn, batch_id, &actor(ctx), &allowed, today);
    let (_, rows, _) = device_import::load_batch(&ctx.conn, batch_id)?.ok_or_else(|| anyhow::anyhow!("批次读不回来"))?;
    match committed {
        Ok(results) => {
            let failed = results.iter().filter(|(_, _, ok, _)| !ok).count();
            let text = format!("已提交：成功 {} 行，失败 {failed} 行（见下方逐行结果）。配置包会在后台下一轮自动下发。", results.len() - failed);
            render_import(ctx, batch_id, &filename, &rows, Some(results), Some(("ok", text)))
        }
        Err(error) => render_import(ctx, batch_id, &filename, &rows, None, Some(("error", format!("没有提交：{error}")))),
    }
}

fn render_import(
    ctx: &Ctx<'_>,
    batch_id: i64,
    filename: &str,
    rows: &[device_import::RowCheck],
    results: Option<Vec<(usize, String, bool, String)>>,
    flash: Flash,
) -> PageResult {
    let summary = device_import::summarize(rows);
    let count = |action: &str| summary.get(action).copied().unwrap_or(0);
    let summary_text = format!(
        "新增 {} · 更新 {} · 无变化 {} · 错误 {}",
        count(device_import::ACTION_ADD),
        count(device_import::ACTION_UPDATE),
        count(device_import::ACTION_UNCHANGED),
        count(device_import::ACTION_ERROR)
    );
    // 只要有一行不是错误就给「确认提交」：错误行不提交；全部「无变化」时提交只是确认一遍、不改任何档案
    let committable = count(device_import::ACTION_ERROR) < rows.len();
    let results: Option<Vec<Value>> =
        results.map(|r| r.into_iter().map(|(line, code, ok, text)| json!({"line": line, "code": code, "ok": ok, "text": text})).collect());
    let data = json!({
        "batch_id": batch_id, "filename": filename, "rows": rows, "summary_text": summary_text,
        "committable": committable && results.is_none(), "results": results,
        "error_count": count(device_import::ACTION_ERROR),
    });
    Ok(ctx.render("device_import.html", data, flash))
}

/// 设备详情：档案、填表链接、应检班次/状态/班组/模板与各自变更历史、令牌留痕、近期记录、免检申报。
fn device_detail(ctx: &Ctx<'_>, device: Device, flash: Flash) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let id = SqlValue::Integer(device.id);
    let plan = devices::shift_plan_on(&ctx.conn, device.id, today)?;
    let status = devices::status_on(&ctx.conn, device.id, today)?;
    let template = match device.template_id {
        Some(template_id) => query_json(&ctx.conn, "SELECT id, name, current_version FROM templates WHERE id=?", &[SqlValue::Integer(template_id)])?
            .into_iter()
            .next(),
        None => None,
    };
    let plan_history = query_json(
        &ctx.conn,
        "SELECT effective_date, shift_plan, changed_by, changed_at, note FROM device_shift_plans WHERE device_id=? ORDER BY id DESC LIMIT 20",
        std::slice::from_ref(&id),
    )?
    .into_iter()
    .map(|mut row| {
        let names = shift_plan_names(&text_of(&row, "shift_plan"));
        put(&mut row, "plan_names", Value::String(names));
        row
    })
    .collect::<Vec<_>>();
    let status_history = query_json(
        &ctx.conn,
        "SELECT status, first_day, last_day, planned_last_day, reason, set_by, set_at, closed_by, closed_at FROM device_status_periods \
         WHERE device_id=? ORDER BY id DESC LIMIT 20",
        std::slice::from_ref(&id),
    )?;
    let tokens = query_json(
        &ctx.conn,
        "SELECT token_hint, issued_at, issued_by, issue_note, revoked_at, revoked_by, revoke_kind, revoke_reason FROM qr_token_history \
         WHERE device_id=? ORDER BY id DESC LIMIT 10",
        std::slice::from_ref(&id),
    )?;
    // 近期记录按固化归属过滤（#4 第 8 条：调拨后新事业部默认看不到调拨前历史，管理员授权后可见，见 pilot::record_scope_sql）
    let (record_clause, record_parameters) = crate::pilot::record_scope_sql(&Scope::of_account(&ctx.account), "division", "submissions.device_id");
    let submissions = query_json(
        &ctx.conn,
        &format!(
            "SELECT id, biz_date, shift_key, version, record_state, signer, received_at, timing, evidence_level FROM submissions \
             WHERE device_id=?{record_clause} ORDER BY id DESC LIMIT 20"
        ),
        &[vec![id.clone()], record_parameters].concat(),
    )?
    .into_iter()
    .map(decorate_submission)
    .collect::<Vec<_>>();
    let teams = query_json(&ctx.conn, "SELECT name FROM teams WHERE division=? ORDER BY name", &[SqlValue::Text(device.division.clone())])?;
    let templates = query_json(&ctx.conn, "SELECT id, name FROM templates ORDER BY name", &[])?;
    let fill_url = phase2::fill_url(ctx, &device);
    let extras = phase2::device_detail_extras(ctx, &device)?;
    let exception_shifts: Vec<Value> = SHIFTS_IN_ORDER.iter().map(|s| json!({"key": s.key(), "name": s.name()})).collect();
    let data = json!({
        "device": device, "fill_url": fill_url, "plan": shift_plan_names(&plan), "shift_options": shift_options(&plan),
        "status": status, "statuses": [STATUS_IN_USE, EXEMPT_STATUSES[0], EXEMPT_STATUSES[1], EXEMPT_STATUSES[2]],
        "template": template, "templates": templates, "teams": teams, "plan_history": plan_history, "status_history": status_history,
        "tokens": tokens, "submissions": submissions, "today": today.to_string(), "exception_shifts": exception_shifts, "extras": extras,
        "pilot": pages_pilot::device_card(ctx, &device)?,
    });
    Ok(ctx.render("device_detail.html", data, flash))
}

/// 设备详情页上的各项动作，处理完回到设备详情页并当场给出结果。
fn device_action(ctx: &Ctx<'_>, req: &Req, device_id: i64, action: &str) -> PageResult {
    let Some(device) = devices::get_device(&ctx.conn, device_id)?.filter(|d| ctx.account.can_see_division(&d.division)) else {
        return Ok(ctx.not_found());
    };
    let permission = match action {
        "basic" | "template" => "maintain_device_list",
        "shift_plan" => "set_shift_plan",
        "status" => "set_device_status",
        "team" => "manage_teams",
        "reissue" => "manage_qr_codes",
        "exception" => "declare_shift_exceptions",
        _ => return Ok(ctx.not_found()),
    };
    if !ctx.account.can(permission) {
        return Ok(ctx.forbidden());
    }
    let who = actor(ctx);
    let now = factory_now();
    let today = now.date_naive();
    let transaction = ctx.conn.unchecked_transaction()?;
    let outcome: anyhow::Result<String> = (|| match action {
        "basic" => {
            devices::update_basic(&transaction, device.id, &req.f("name"), &req.f("category"))?;
            audit(&transaction, &who, "修改设备基础信息", &format!("{}：名称「{}」类别「{}」", device.code, req.f("name"), req.f("category")))?;
            Ok("已保存名称与类别".into())
        }
        "template" => {
            let template_id = req.f("template_id").parse::<i64>().ok();
            devices::bind_template(&transaction, device.id, template_id, &who)?;
            Ok("已改绑定模板：下一次打开填表页起按新模板填写，已提交的记录不受影响".into())
        }
        "shift_plan" => {
            // 只对生效日（含）之后的班次生效，不追溯改写已生成的统计（业务规格 第 9 条；Q1 当天生效）
            let plan = shift_plan_from_form(req).map_err(anyhow::Error::msg)?;
            let effective = parse_date(&req.f("effective_date")).unwrap_or(today);
            anyhow::ensure!(effective >= today, "生效日不能早于今天（不追溯改写已生成的漏检统计）");
            devices::set_shift_plan(&transaction, device.id, &plan, effective, &who, &req.f("note"))?;
            Ok(format!("应检班次自 {effective} 起改为 {}", shift_plan_names(&plan)))
        }
        "status" => {
            // 闲置/封存/停运期间自动免检、不进漏检名单；改回在用即恢复点检（业务规格 第 8 条①）
            let status = req.f("status");
            let first_day = parse_date(&req.f("first_day")).unwrap_or(today);
            let last_day = parse_date(&req.f("last_day"));
            anyhow::ensure!(last_day.is_none_or(|last| last >= first_day), "止期不能早于起始日");
            let reason = req.f("reason");
            anyhow::ensure!(status == STATUS_IN_USE || !reason.is_empty(), "设为闲置/封存/停运请填写原因");
            devices::set_status(&transaction, device.id, &status, first_day, last_day, &reason, &who)?;
            Ok(if status == STATUS_IN_USE {
                format!("自 {first_day} 起改回在用，恢复点检")
            } else {
                format!("自 {first_day} 起设为{status}{}，期间自动免检", last_day.map(|d| format!("（至 {d}）")).unwrap_or_else(|| "（长期）".into()))
            })
        }
        "team" => {
            let team = req.f("team");
            anyhow::ensure!(team.is_empty() || team_exists(&transaction, &device.division, &team)?, "本事业部没有这个班组");
            devices::set_team(&transaction, device.id, &team, &who)?;
            Ok(if team.is_empty() { "已取消班组归属".into() } else { format!("已归属到班组「{team}」") })
        }
        "reissue" => {
            // #6 第 1 条：原因四选一强制（选「其他」须写明说明）；旧令牌主系统即刻作废、采集端随配置包生效
            let reason = devices::compose_reissue_reason(&req.f("reason"), &req.f("detail"))?;
            devices::reissue_token(&transaction, device.id, &reason, &who)?;
            Ok(format!(
                "{} 的旧二维码已作废（主系统即刻生效，作废后收妥的旧码提交会在导入时被拦截进待处理区；采集端收到新配置后旧标签扫码提示「已作废，请使用新标签」）。                 请马上在本页「打印标签」打出新标签换贴，并撕掉旧标签",
                device.code
            ))
        }
        "exception" => {
            let day = parse_date(&req.f("biz_date")).ok_or_else(|| anyhow::anyhow!("请选日期"))?;
            let shift = Shift::from_key(&req.f("shift_key")).ok_or_else(|| anyhow::anyhow!("请选班次"))?;
            // 已结束的班次 = 事后补报：走同一套补报规则（封账截止、只补漏检/待补填、超限通知，#4 第 3 条；#20 三期）
            if now >= ei_core::calendar::shift_times(day, shift).ends_at {
                let outcome = crate::exemption_batches::backfill_exceptions(&transaction, &device, day, &[shift], &req.f("reason"), &who, &now)?;
                return Ok(format!(
                    "已登记 {day} {} 免检（{}），该班不算漏检，免检清单可查；本点检月该设备累计事后补报 {} 次",
                    shift.name(),
                    ledger::EXCEPTION_SOURCE_BACKFILL,
                    outcome.month_count
                ));
            }
            let source = ledger::declare_exception(&transaction, &device, day, shift, &req.f("reason"), &who, &now)?;
            Ok(format!("已登记 {day} {} 免检（{source}），该班不算漏检，免检清单可查", shift.name()))
        }
        _ => unreachable!("动作已在上面校验"),
    })();
    match outcome {
        Ok(text) => {
            transaction.commit()?;
            let device = devices::get_device(&ctx.conn, device.id)?.unwrap_or(device);
            device_detail(ctx, device, Some(("ok", text)))
        }
        Err(error) => {
            drop(transaction); // 回滚
            device_detail(ctx, device, Some(("error", format!("没有保存：{error}"))))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 班组（业务规格 第 9 条：分组管理与统计维度，不维护成员、不限制填写权限）
// ---------------------------------------------------------------------------------------------

fn teams_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let (clause, parameters) = scope(ctx, "t.division");
    let teams = query_json(
        &ctx.conn,
        &format!(
            "SELECT t.id, t.name, t.division, t.leader, t.created_by, t.created_at, \
             (SELECT COUNT(*) FROM devices d WHERE d.division=t.division AND d.team=t.name AND d.retired_at IS NULL) AS device_count \
             FROM teams t WHERE 1=1{clause} ORDER BY t.division, t.name"
        ),
        &parameters,
    )?;
    let data = json!({
        "teams": teams, "divisions": visible_divisions(ctx)?, "shift_options": shift_options(ei_core::calendar::ALL_SHIFT_KEYS_TEXT),
        "today": factory_now().date_naive().to_string(),
    });
    Ok(ctx.render("teams.html", data, flash))
}

fn team_create(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "manage_teams");
    let (name, division) = (req.f("name"), req.f("division"));
    if name.is_empty() || division.is_empty() {
        return teams_page(ctx, Some(("error", "班组名称和事业部必填".into())));
    }
    if !ctx.account.can_see_division(&division) {
        return teams_page(ctx, Some(("error", format!("只能在本账号管辖的事业部（{}）下建班组", ctx.account.scope_text()))));
    }
    if team_exists(&ctx.conn, &division, &name)? {
        return teams_page(ctx, Some(("error", format!("{division} 已有班组「{name}」"))));
    }
    ctx.conn.execute(
        "INSERT INTO teams(name, division, leader, created_by, created_at) VALUES (?,?,?,?,?)",
        params![name, division, req.f("leader"), actor(ctx), crate::store::now_text()],
    )?;
    audit(&ctx.conn, &actor(ctx), "新建班组", &format!("{division}·{name}"))?;
    teams_page(ctx, Some(("ok", format!("已新建班组「{name}」（{division}）。设备归属在设备详情页设置"))))
}

/// 按班组整批改应检班次（第 9 条：批量设置的主维度），逐台留痕，只对生效日之后生效。
fn team_shift_plan(ctx: &Ctx<'_>, req: &Req, team_id: i64) -> PageResult {
    require!(ctx, "set_shift_plan");
    let team: Option<(String, String)> =
        ctx.conn.query_row("SELECT name, division FROM teams WHERE id=?", [team_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((name, division)) = team.filter(|(_, division)| ctx.account.can_see_division(division)) else {
        return Ok(ctx.not_found());
    };
    let plan = match shift_plan_from_form(req) {
        Ok(plan) => plan,
        Err(text) => return teams_page(ctx, Some(("error", format!("没有保存：{text}")))),
    };
    let today = factory_now().date_naive();
    let effective = parse_date(&req.f("effective_date")).unwrap_or(today);
    if effective < today {
        return teams_page(ctx, Some(("error", "没有保存：生效日不能早于今天（不追溯改写已生成的漏检统计）".into())));
    }
    let transaction = ctx.conn.unchecked_transaction()?;
    let device_ids: Vec<i64> = {
        let mut statement = transaction.prepare("SELECT id FROM devices WHERE division=? AND team=? AND retired_at IS NULL")?;
        statement.query_map(params![division, name], |row| row.get(0))?.collect::<Result<_, _>>()?
    };
    let note = format!("按班组「{name}」整批设置");
    for device_id in &device_ids {
        devices::set_shift_plan(&transaction, *device_id, &plan, effective, &actor(ctx), &note)?;
    }
    transaction.commit()?;
    let text = format!("班组「{name}」名下 {} 台设备的应检班次自 {effective} 起改为 {}（逐台留痕）", device_ids.len(), shift_plan_names(&plan));
    teams_page(ctx, Some(("ok", text)))
}

// ---------------------------------------------------------------------------------------------
// 点检记录与照片
// ---------------------------------------------------------------------------------------------

/// 给一行提交记录补上中文显示字段（班次、时效、状态、证据等级）。
fn decorate_submission(mut row: Value) -> Value {
    let shift = shift_name(&text_of(&row, "shift_key"));
    let timing = crate::corrections::timing_name(&text_of(&row, "timing")); // 含后台更正版本的「后台更正」
    let state = match text_of(&row, "record_state").as_str() {
        "current" => "当前版",
        "superseded" => "已被修改取代",
        "supplement" => "补充上报",
        _ => "",
    };
    let evidence = row.get("evidence_level").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| "校验中".into());
    put(&mut row, "shift_name", Value::String(shift));
    put(&mut row, "timing_name", Value::String(timing));
    put(&mut row, "state_name", Value::String(state.into()));
    put(&mut row, "evidence", Value::String(evidence));
    row
}

fn records_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    // 按生成时固化的归属过滤，另含管理员授权可见的调拨前历史（#4 第 8 条）
    let (clause, mut parameters) = crate::pilot::record_scope_sql(&Scope::of_account(&ctx.account), "s.division", "s.device_id");
    let mut sql = format!(
        "SELECT s.id, s.biz_date, s.shift_key, s.version, s.record_state, s.signer, s.received_at, s.timing, s.evidence_level, s.trial_run, \
         s.division, d.code, d.name, {} FROM submissions s JOIN devices d ON d.id=s.device_id WHERE 1=1{clause}",
        pages_audit::OPEN_QUERY_COLUMN
    );
    let keyword = req.q("q").unwrap_or_default().to_string();
    if !keyword.is_empty() {
        sql.push_str(" AND (d.code LIKE ? OR d.name LIKE ? OR s.signer LIKE ?)");
        let like = format!("%{keyword}%");
        parameters.extend([SqlValue::Text(like.clone()), SqlValue::Text(like.clone()), SqlValue::Text(like)]);
    }
    let day = req.q("date").and_then(parse_date);
    if let Some(day) = day {
        sql.push_str(" AND s.biz_date=?");
        parameters.push(SqlValue::Text(day.to_string()));
    }
    // 只看有疑问（未跟进）（#4 第 2 条③）
    let queried_only = req.q("queried") == Some("1");
    if queried_only {
        sql.push_str(pages_audit::OPEN_QUERY_FILTER);
    }
    sql.push_str(&format!(" ORDER BY s.id DESC LIMIT {LIST_LIMIT}"));
    let rows: Vec<Value> = query_json(&ctx.conn, &sql, &parameters)?.into_iter().map(decorate_submission).collect();
    let data = json!({"rows": rows, "keyword": keyword, "date": day.map(|d| d.to_string()).unwrap_or_default(), "limit": LIST_LIMIT, "queried_only": queried_only});
    Ok(ctx.render("records.html", data, None))
}

/// 照片名列表（JSON 数组文本）。
fn photo_names(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

/// 点检记录详情：逐项结果（固化的标准与判定依据）、铭牌照与故障照、事后校验标红、本班版本链、本班补充上报。
/// flash：在本页顶部当场显示的动作结果（后台更正、有疑问等，见 pages_audit）。
fn record_detail(ctx: &Ctx<'_>, submission_id: i64, flash: Flash) -> PageResult {
    let row = query_json(
        &ctx.conn,
        "SELECT s.*, d.code, d.name FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.id=?",
        &[SqlValue::Integer(submission_id)],
    )?
    .into_iter()
    .next();
    let Some(submission) = row else { return Ok(ctx.not_found()) };
    let device_id = submission.get("device_id").and_then(Value::as_i64).unwrap_or_default();
    if !crate::pilot::record_visible(&ctx.conn, &Scope::of_account(&ctx.account), &text_of(&submission, "division"), device_id)? {
        return Ok(ctx.not_found());
    }
    let items = submission_items(&ctx.conn, submission_id)?;
    let flags = query_json(&ctx.conn, "SELECT * FROM flags WHERE submission_id=? ORDER BY id", &[SqlValue::Integer(submission_id)])?
        .into_iter()
        .map(|mut flag| {
            let risk = crate::store::risk_name(&text_of(&flag, "risk"));
            put(&mut flag, "risk_name", Value::String(risk.into()));
            flag
        })
        .collect::<Vec<_>>();
    let shift_keys = [
        submission.get("device_id").cloned().map(json_to_sql).unwrap_or(SqlValue::Null),
        SqlValue::Text(text_of(&submission, "biz_date")),
        SqlValue::Text(text_of(&submission, "shift_key")),
    ];
    let versions: Vec<Value> = query_json(
        &ctx.conn,
        "SELECT id, version, record_state, signer, received_at, timing, edit_reason, discovered_at, evidence_level FROM submissions \
         WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state!='supplement' ORDER BY version",
        &shift_keys,
    )?
    .into_iter()
    .map(decorate_submission)
    .collect();
    // 本班补充上报：另一部手机追加的异常说明，单列显示，不改动原记录（#9 第 2 条）
    let mut supplements = Vec::new();
    for mut supplement in query_json(
        &ctx.conn,
        "SELECT id, signer, received_at, discovered_at FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='supplement' ORDER BY id",
        &shift_keys,
    )? {
        let id = supplement.get("id").and_then(Value::as_i64).unwrap_or_default();
        put(&mut supplement, "items", Value::Array(submission_items(&ctx.conn, id)?));
        supplements.push(supplement);
    }
    let submission = decorate_submission(submission);
    let plate = submission.get("plate_file").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    // 更正留痕、有疑问、后台更正窗口（#20 三期，业务规格 第 5 条，见 pages_audit）
    let audit = pages_audit::record_detail_extras(ctx, submission_id)?;
    let data = json!({"s": submission, "items": items, "flags": flags, "versions": versions, "supplements": supplements, "plate": plate, "audit": audit});
    Ok(ctx.render("record_detail.html", data, flash))
}

fn json_to_sql(value: Value) -> SqlValue {
    match value {
        Value::Number(n) => n.as_i64().map(SqlValue::Integer).unwrap_or(SqlValue::Null),
        Value::String(s) => SqlValue::Text(s),
        _ => SqlValue::Null,
    }
}

/// 一条提交的逐项结果，补上状态中文与故障照列表。
fn submission_items(connection: &Connection, submission_id: i64) -> rusqlite::Result<Vec<Value>> {
    Ok(query_json(connection, "SELECT * FROM submission_items WHERE submission_id=? ORDER BY id", &[SqlValue::Integer(submission_id)])?
        .into_iter()
        .map(|mut item| {
            let abnormal = text_of(&item, "status") == "abnormal";
            put(&mut item, "abnormal", Value::Bool(abnormal));
            put(&mut item, "status_name", Value::String(if abnormal { "异常" } else { "正常" }.into()));
            let faults = photo_names(&text_of(&item, "fault_files"));
            put(&mut item, "fault_photos", json!(faults));
            item
        })
        .collect())
}

/// 看照片：默认工作副本，?original=1 打开只读归档区的原图。越权回 404。
fn photo(ctx: &Ctx<'_>, req: &Req, name: &str) -> PageResult {
    let want_original = req.q("original") == Some("1");
    let Some((data, mime, device_id)) = photos::read_for_view(ctx.config(), &ctx.conn, name, want_original)? else {
        return Ok(ctx.not_found());
    };
    // 照片跟着它所属记录的固化归属走（#4 第 8 条，口径同点检记录）；找不到记录时按设备现属事业部
    let division: Option<String> = ctx
        .conn
        .query_row("SELECT s.division FROM photo_files p JOIN submissions s ON s.id=p.submission_id WHERE p.name=?", [name], |r| r.get(0))
        .optional()?;
    let visible = match division {
        Some(division) => crate::pilot::record_visible(&ctx.conn, &Scope::of_account(&ctx.account), &division, device_id)?,
        None => devices::get_device(&ctx.conn, device_id)?.is_some_and(|device| ctx.account.can_see_division(&device.division)),
    };
    Ok(if visible { bytes(mime, data, None) } else { ctx.not_found() })
}

// ---------------------------------------------------------------------------------------------
// 异常事件（业务规格 第 4 条：不做维修闭环，只标出哪台、哪项、持续多久；ERP 单号选填）
// ---------------------------------------------------------------------------------------------

/// 事件列表（页面含误报作废、标「误报作废」，同 Python views_review.abnormal）。取数与只读 API、导出同一个函数
/// （导出不含误报作废，见 events_export）；按异常清单筛选
/// （#12 第 11 条：ERP 单号未填/已填、状态、持续超过 X 天，见 workbench::EventListFilter；state=open 即「只看进行中」）。
fn event_rows(ctx: &Ctx<'_>, filter: &crate::workbench::EventListFilter) -> rusqlite::Result<Vec<reporting::EventRow>> {
    filter.rows(&ctx.conn, &Scope::of_account(&ctx.account), true, &factory_now())
}

fn events_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    let filter = pages_workbench::event_filter(req);
    let mut rows = event_rows(ctx, &filter)?;
    rows.truncate(LIST_LIMIT as usize);
    // 争议保留状态（#20 三期·复核分级协同块，按钮动作在 pages_review.rs）
    let disputed = crate::flag_review::disputed_event_ids(&ctx.conn)?;
    let mut data = json!({"rows": rows, "only_open": filter.state == "open", "disputed": disputed});
    pages_workbench::add_event_filter_data(&mut data, &filter);
    Ok(ctx.render("events.html", data, flash))
}

/// 异常清单导出（第 4 条：异常清单可导出，供部门去 ERP 对照核查）；沿用页面上的筛选（#12 第 11 条）。
/// 同 Python views_review.abnormal_export：误报作废的事件不计入导出（#4 第 6 条①；页面列表照常列出并标「误报作废」），
/// 表格与点检月汇总包的异常清单同一写法（另列期间免检班次数，#4 第 6 条②）。
fn events_export(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let filter = pages_workbench::event_filter(req);
    let now = factory_now();
    let rows = filter.rows(&ctx.conn, &Scope::of_account(&ctx.account), false, &now)?;
    let mut workbook = rust_xlsxwriter::Workbook::new();
    crate::monthly_package::write_abnormal_event_sheet(&mut workbook, &ctx.conn, &rows, &now)?;
    let data = workbook.save_to_buffer()?;
    let filename = format!("异常事件清单-{}.xlsx", factory_now().format("%Y%m%d-%H%M"));
    // #11 第 1 条：批量导出强制记审计，写入成功才交出文件；#12 第 11 条：筛选条件写进审计的数据范围
    crate::audit_trail::record_export(
        &ctx.conn,
        &actor(ctx),
        crate::audit_trail::EXPORT_ABNORMAL,
        &format!("{}；未作废异常事件（筛选：{}）", ctx.account.scope_text(), filter.text()),
        rows.len() as i64,
        "条事件",
        Some(&filename),
    )?;
    Ok(bytes("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", data, Some(&filename)))
}

fn event_action(ctx: &Ctx<'_>, req: &Req, event_id: i64, action: &str) -> PageResult {
    require!(ctx, "maintain_abnormal_events");
    let division: Option<String> =
        ctx.conn.query_row("SELECT division FROM abnormal_events WHERE id=?", [event_id], |row| row.get(0)).optional()?;
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(ctx.not_found());
    }
    let who = actor(ctx);
    let note = req.f("note");
    let result = match action {
        // ERP 单号补录：#20 三期起由 web/pages_workbench.rs 接管（行内回车即存，#12 第 11 条）
        "close" => events::close_manually(&ctx.conn, event_id, &who, &note).map(|_| "已确认恢复，事件关闭（时长算到现在）".to_string()),
        "void" => events::void_as_false_alarm(&ctx.conn, event_id, &who, &note).map(|_| "已确认作废为误报，不计入异常统计（留档可查）".to_string()),
        _ => return Ok(ctx.not_found()),
    };
    match result {
        Ok(text) => events_page(ctx, req, Some(("ok", text))),
        Err(error) => events_page(ctx, req, Some(("error", format!("没有保存：{error}")))),
    }
}

// 标红待复核与复核动作：#20 三期起由 web/pages_review.rs（复核分级协同，#11 第 3 条）实现。

// ---------------------------------------------------------------------------------------------
// 漏检名单与免检清单（业务规格 第 7、8 条）
// ---------------------------------------------------------------------------------------------

/// 漏检名单（已冻结结论，含被迟交改判的留痕）、当前未按时待补填清单、免检申报清单（防例外被滥用成逃检通道）。
fn missing_page(ctx: &Ctx<'_>) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let since = (today - Duration::days(MISSING_LOOKBACK_DAYS)).to_string();
    let (clause, mut parameters) = scope(ctx, "v.division");
    parameters.insert(0, SqlValue::Text(since.clone()));
    let verdicts: Vec<Value> = query_json(
        &ctx.conn,
        &format!(
            "SELECT v.*, d.code, d.name FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id \
             WHERE v.biz_date>=?{clause} ORDER BY v.biz_date DESC, v.shift_key LIMIT {LIST_LIMIT}"
        ),
        &parameters,
    )?
    .into_iter()
    .map(|mut row| {
        let name = shift_name(&text_of(&row, "shift_key"));
        put(&mut row, "shift_name", Value::String(name));
        row
    })
    .collect();
    // 窗口已关、本班未结束（或在迟交护栏内）仍未填：只提醒待补填，不判漏检（第 7 条）
    let ledger = ledger::ShiftLedger::load(&ctx.conn, visible_devices(ctx)?, today - Duration::days(1), today)?;
    let mut pending = Vec::new();
    for device in &ledger.devices {
        for day in [today - Duration::days(1), today] {
            for shift in SHIFTS_IN_ORDER {
                if ledger.state(device, day, shift, &now) == ledger::ShiftState::WindowPassed {
                    pending.push(json!({"device": device, "day": day.to_string(), "shift_name": shift.name()}));
                }
            }
        }
    }
    let (clause, mut parameters) = scope(ctx, "x.division");
    parameters.insert(0, SqlValue::Text(since));
    let exceptions: Vec<Value> = query_json(
        &ctx.conn,
        &format!(
            "SELECT x.*, d.code, d.name FROM shift_exceptions x JOIN devices d ON d.id=x.device_id \
             WHERE x.revoked_at IS NULL AND x.biz_date>=?{clause} ORDER BY x.biz_date DESC, x.id DESC LIMIT {LIST_LIMIT}"
        ),
        &parameters,
    )?
    .into_iter()
    .map(|mut row| {
        let name = shift_name(&text_of(&row, "shift_key"));
        put(&mut row, "shift_name", Value::String(name));
        row
    })
    .collect();
    // 批量免检批次概览（#11 第 4 条：免检清单显示批次号与批次概览）
    let device_ids: Vec<i64> = ledger.devices.iter().map(|d| d.id).collect();
    let batches = crate::exemption_batches::batch_overview(&ctx.conn, &device_ids)?;
    let data = json!({"verdicts": verdicts, "pending": pending, "exceptions": exceptions, "lookback_days": MISSING_LOOKBACK_DAYS, "batches": batches});
    Ok(ctx.render("missing.html", data, None))
}

// ---------------------------------------------------------------------------------------------
// 日/周/月报与点检月矩阵（业务规格 第 7、10 条）
// ---------------------------------------------------------------------------------------------

/// 一组计数转成模板行。
fn tally_row(name: &str, tally: &ledger::CompletionTally) -> Value {
    json!({"name": name, "t": tally, "rate": tally.on_time_rate_text()})
}

fn reports_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let now = factory_now();
    let mode = match req.q("mode") {
        Some(m @ ("week" | "month")) => m,
        _ => "day",
    };
    let anchor = req.q("date").and_then(parse_date).unwrap_or(now.date_naive());
    let (first, last, title) = reporting::report_period(mode, anchor);
    // 与只读 API 的 /reports/* 同一个计算函数（reporting::period_report，#5 第 1 条同源）
    let scope = Scope::of_account(&ctx.account);
    let report = reporting::period_report(&ctx.conn, &scope, reporting::visible_devices(&ctx.conn, &scope)?, first, last, &now)?;
    let division_rows: Vec<Value> = report.by_division.iter().map(|(division, t)| tally_row(division, t)).collect();
    let team_rows: Vec<Value> = report.by_team.iter().map(|((division, team), t)| tally_row(&format!("{division}·{team}"), t)).collect();
    // 有逾期/漏检/事后补报的设备（周报、月报的「列出哪台、漏了几班、逾期几班」）
    let problem_devices: Vec<Value> =
        report.problem_devices.iter().map(|(device, t)| json!({"code": device.code, "name": device.name, "t": t})).collect();
    let tally = report;
    let data = json!({
        "mode": mode, "date": anchor.to_string(), "title": title, "divisions": division_rows, "teams": team_rows,
        "overall": tally_row("合计", &tally.overall), "problem_devices": problem_devices,
    });
    Ok(ctx.render("reports.html", data, None))
}

/// 矩阵页参数：设备（可见范围内）与点检月（默认今天所在点检月）。
fn matrix_params(ctx: &Ctx<'_>, req: &Req) -> rusqlite::Result<(Option<Device>, InspectionMonth)> {
    let month = req.q("month").and_then(InspectionMonth::from_file_label).unwrap_or_else(|| inspection_month_of(factory_now().date_naive()));
    let device = match req.q("device_id").and_then(|v| v.parse::<i64>().ok()) {
        Some(id) => devices::get_device(&ctx.conn, id)?.filter(|d| ctx.account.can_see_division(&d.division)),
        None => None,
    };
    Ok((device, month))
}

/// 调拨进本事业部的设备，矩阵里调拨日之前的格子显示「调」（#4 第 8 条；管理员授权了调拨前历史的不限，见 pilot::visible_from_map）。
fn matrix_visible_from(ctx: &Ctx<'_>, device: &Device) -> rusqlite::Result<Option<chrono::NaiveDate>> {
    Ok(crate::pilot::visible_from_map(&ctx.conn, &Scope::of_account(&ctx.account), std::slice::from_ref(device))?.get(&device.id).copied())
}

fn matrix_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let (device, month) = matrix_params(ctx, req)?;
    if req.q("device_id").is_some() && device.is_none() {
        return Ok(ctx.not_found());
    }
    let matrix = match &device {
        Some(device) => Some(reporting::build_matrix_visible(&ctx.conn, device, month, &factory_now(), matrix_visible_from(ctx, device)?)?),
        None => None,
    };
    let shift_names: Vec<&str> = reporting::SUB_COLUMN_SHIFT_ORDER.iter().map(|s| s.name()).collect();
    let data = json!({
        "devices": visible_devices(ctx)?, "device_id": device.as_ref().map(|d| d.id), "month": month.file_label(),
        "month_label": month.label(), "matrix": matrix, "shift_names": shift_names, "legend": reporting::MATRIX_LEGEND,
    });
    Ok(ctx.render("matrix.html", data, None))
}

fn matrix_export(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let (Some(device), month) = matrix_params(ctx, req)? else { return Ok(ctx.not_found()) };
    let matrix = reporting::build_matrix_visible(&ctx.conn, &device, month, &factory_now(), matrix_visible_from(ctx, &device)?)?;
    let data = reporting::matrix_xlsx(&matrix)?;
    let filename = format!("点检月矩阵-{}-{}.xlsx", device.code, matrix.month_file_label);
    // #11 第 1 条：批量导出强制记审计（操作人、时间、数据范围、条数），写入成功才交出文件
    let scope = format!("{}；点检月 {}；设备 {}", ctx.account.scope_text(), month.label(), device.code);
    crate::audit_trail::record_export(&ctx.conn, &actor(ctx), crate::audit_trail::EXPORT_MATRIX, &scope, 1, "台设备", Some(&filename))?;
    Ok(bytes("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", data, Some(&filename)))
}

// ---------------------------------------------------------------------------------------------
// 摆渡导入、配置下发、拦截待处理区、队列、通知
// ---------------------------------------------------------------------------------------------

fn imports_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    require!(ctx, "view_ferry_log");
    let packages = query_json(&ctx.conn, &format!("SELECT * FROM ferry_imports ORDER BY id DESC LIMIT {LIST_LIMIT}"), &[])?;
    let records = query_json(&ctx.conn, &format!("SELECT * FROM ferry_records ORDER BY id DESC LIMIT {LIST_LIMIT}"), &[])?;
    let publications = query_json(&ctx.conn, "SELECT filename, published_at FROM config_publications ORDER BY id DESC LIMIT 10", &[])?;
    let link_detail = query_json(&ctx.conn, "SELECT * FROM ferry_link WHERE id=1", &[])?.into_iter().next();
    let data = json!({"packages": packages, "records": records, "publications": publications, "link_detail": link_detail});
    Ok(ctx.render("imports.html", data, flash))
}

/// 手动重发采集端配置包（平时后台按内容变化自动重发，这里给管理员一个立即重发的按钮）。
fn config_publish_now(ctx: &Ctx<'_>) -> PageResult {
    require!(ctx, "publish_config");
    config_publish::publish_if_changed(ctx.config(), &ctx.conn, &factory_now(), true)?;
    audit(&ctx.conn, &actor(ctx), "手动重发配置包", "")?;
    imports_page(ctx, Some(("ok", "已重发采集端配置包，经摆渡到达后采集端自动接收".into())))
}

fn held_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let (clause, parameters) = scope(ctx, "h.division");
    let rows = query_json(
        &ctx.conn,
        &format!(
            "SELECT h.id, h.submission_uuid, h.record_kind, h.division, h.reason, h.held_at, h.state, h.handled_by, h.handled_at, h.handle_note, \
             d.code, d.name FROM held_records h JOIN devices d ON d.id=h.device_id WHERE 1=1{clause} \
             ORDER BY (h.state='pending') DESC, h.id DESC LIMIT {LIST_LIMIT}"
        ),
        &parameters,
    )?;
    Ok(ctx.render("held.html", json!({"rows": rows}), flash))
}

/// 拦截记录处理（#8 第 2 条）：放行 = 按原样入账（走完整导入流程）；作废 = 不入账、留档。
fn held_action(ctx: &mut Ctx<'_>, req: &Req, held_id: i64, action: &str) -> PageResult {
    require!(ctx, "handle_held_records");
    let held: Option<(String, String)> =
        ctx.conn.query_row("SELECT division, state FROM held_records WHERE id=?", [held_id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
    let Some((_, state)) = held.filter(|(division, _)| ctx.account.can_see_division(division)) else {
        return Ok(ctx.not_found());
    };
    if state != "pending" {
        return held_page(ctx, Some(("warn", "这条已经处理过了".into())));
    }
    let note = req.f("note");
    if note.is_empty() {
        return held_page(ctx, Some(("error", "请填写处理说明（放行/作废的依据）".into())));
    }
    let who = actor(ctx);
    let config = ctx.config().clone();
    let result = match action {
        "release" => ferry_import::release_held(&config, &mut ctx.conn, held_id, &who, &note),
        "void" => ferry_import::void_held(&ctx.conn, held_id, &who, &note).map(|_| "已作废：该记录不入账，留档可查".to_string()),
        _ => return Ok(ctx.not_found()),
    };
    match result {
        Ok(text) => held_page(ctx, Some(("ok", text))),
        Err(error) => held_page(ctx, Some(("error", format!("没有处理：{error}")))),
    }
}

fn queue_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    require!(ctx, "view_queue");
    let stats = ei_core::task_queue::stats(&ctx.conn)?;
    let mut lanes: Vec<Value> = [crate::worker::IMPORT_LANE, crate::worker::PHOTO_LANE]
        .iter()
        .map(|lane| json!({"name": lane.name, "kinds": lane.kinds.join("、")}))
        .collect();
    lanes.push(json!({"name": "备份", "kinds": crate::worker::BACKUP_LANE_NOTE}));
    Ok(ctx.render("queue.html", json!({"stats": stats, "lanes": lanes}), flash))
}

fn queue_retry(ctx: &Ctx<'_>, task_id: i64) -> PageResult {
    require!(ctx, "view_queue");
    if ei_core::task_queue::retry_failed(&ctx.conn, task_id)? {
        audit(&ctx.conn, &actor(ctx), "失败任务重试", &format!("任务 {task_id}"))?;
        queue_page(ctx, Some(("ok", format!("任务 {task_id} 已重新排队，由所属车道的后台进程处理"))))
    } else {
        queue_page(ctx, Some(("warn", format!("任务 {task_id} 不是失败状态，无需重试"))))
    }
}

/// 系统内通知：设备部门与管理员看全部；事业部设备员只看本事业部的（事业部为空的只给部门/管理员）。
fn notifications_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let (clause, parameters) = scope(ctx, "n.division");
    let rows = query_json(
        &ctx.conn,
        &format!(
            "SELECT n.*, d.code, d.name AS device_name FROM notifications n LEFT JOIN devices d ON d.id=n.device_id \
             WHERE 1=1{clause} ORDER BY (n.handled_at IS NULL) DESC, n.id DESC LIMIT {LIST_LIMIT}"
        ),
        &parameters,
    )?;
    Ok(ctx.render("notifications.html", json!({"rows": rows}), flash))
}

fn notification_handle(ctx: &Ctx<'_>, req: &Req, notice_id: i64) -> PageResult {
    require!(ctx, "handle_notifications");
    let changed = ctx.conn.execute(
        "UPDATE notifications SET handled_at=?, handled_by=?, handle_note=? WHERE id=? AND handled_at IS NULL",
        params![crate::store::now_text(), actor(ctx), req.f("note"), notice_id],
    )?;
    if changed == 0 {
        return notifications_page(ctx, Some(("warn", "这条通知已经处理过了（或不存在）".into())));
    }
    audit(&ctx.conn, &actor(ctx), "处理通知", &format!("通知 {notice_id}：{}", req.f("note")))?;
    notifications_page(ctx, Some(("ok", "已标记处理".into())))
}
