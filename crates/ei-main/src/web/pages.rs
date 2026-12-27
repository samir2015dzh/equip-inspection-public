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
#[path = "pages_maintenance.rs"]
mod pages_maintenance;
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
#[path = "pages_dbhealth.rs"]
mod pages_dbhealth;
#[path = "pages_report_jobs.rs"]
mod pages_report_jobs;
#[path = "pages_retention.rs"]
mod pages_retention;
#[path = "pages_sheets.rs"]
mod pages_sheets;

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
    pages_dbhealth::route,
    pages_report_jobs::route,
    pages_retention::route,
    pages_maintenance::route,
    pages_sheets::route,
];

/// #20 三期各块的页面模板，交给 web::AppState::new 注册。
pub(super) fn phase3_templates() -> Vec<(&'static str, &'static str)> {
    [pages_audit::TEMPLATES, pages_review::TEMPLATES, pages_devgov::TEMPLATES, pages_template_drafts::TEMPLATES, pages_monthly::TEMPLATES, pages_workbench::TEMPLATES, pages_upload::TEMPLATES, pages_pilot::TEMPLATES, pages_collector::TEMPLATES, pages_dbhealth::TEMPLATES, pages_report_jobs::TEMPLATES, pages_retention::TEMPLATES, pages_maintenance::TEMPLATES, pages_sheets::TEMPLATES].concat()
}

use super::paging::{self, FilterColumns, ListFilter, PAGE_SIZE, Page};
use super::{Ctx, Req, bytes};
use crate::devices::{self, Device, EXEMPT_STATUSES, STATUS_IN_USE};
use crate::{config_publish, device_import, events, ferry_import, ledger, photos, reporting, templates_store};
use crate::identity::{ROLE_DIVISION_STAFF, ROLES};
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::store::pg::audit as audit_pg;
use postgres::GenericClient;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use chrono::Duration;
use ei_core::calendar::{
    InspectionMonth, SHIFTS_IN_ORDER, Shift, factory_now, inspection_month_of, parse_date, parse_shift_plan,
    shift_plan_names,
};
use ei_core::item_rules::range_text;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

/// 处理结果：页面应答；出错（库错误等意外）由 `route` 统一转成 500 提示页。
pub(super) type PageResult = anyhow::Result<Response>;

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

/// 首页「要处理」清单每页台数（设计稿 v7：一屏看得完，其余翻页）。
const BOARD_PAGE_SIZE: i64 = 5;
/// 设备方阵最多画多少格：再多就先选事业部（几千格一屏看不清，也占内存）。
const BOARD_MAX_CELLS: usize = 1200;
/// 批量免检批次清单每页批数（一批占好几行，少放些）。
const BATCH_PAGE_SIZE: i64 = 20;
/// 漏检名单与免检清单默认往回看的天数（约一个点检月）。
const MISSING_LOOKBACK_DAYS: i64 = 31;

/// 路由分派。
pub fn route(ctx: Ctx<'_>, req: &Req) -> Response {
    let segments: Vec<&str> = req.path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    let post = req.method == Method::POST;
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    let phase3 = PHASE3_ROUTES.iter().find_map(|route| route(&ctx, req, &segments, post));
    let result = if let Some(result) = phase3 { result } else { match (post, segments.as_slice()) {
        (false, []) => dashboard(&ctx, req),
        // 身份映射（#3）
        (false, ["identities"]) => identities(&ctx, req, None, None),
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
        (false, ["devices", "import", _]) => match id(2) {
            Some(batch_id) => device_import_batch(&ctx, batch_id),
            None => Ok(ctx.not_found()),
        },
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
        (true, ["backup", "replay"]) => phase2::replay_submit(&ctx, req),
        (true, ["backup", backup_id, "verify"]) => phase2::backup_request(&ctx, crate::backup::ACTION_VERIFY, Some(backup_id)),
        (false, ["backup", backup_id, "restore"]) => phase2::restore_confirm(&ctx, backup_id, None),
        (true, ["backup", backup_id, "restore"]) => phase2::restore_submit(&ctx, req, backup_id),
        (false, ["devices", _, page]) => match id(1) {
            Some(device_id) => phase2::device_subpage(&ctx, device_id, page),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, "retire"]) => match id(1) {
            Some(device_id) => with_device_pg(&ctx, device_id, |ctx, device| phase2::retire_submit(ctx, req, device)),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, "restore"]) => match id(1) {
            Some(device_id) => with_device_pg(&ctx, device_id, |ctx, device| phase2::restore_device_submit(ctx, req, device)),
            None => Ok(ctx.not_found()),
        },
        (false, ["devices", _]) => match id(1) {
            Some(device_id) => with_device_pg(&ctx, device_id, |ctx, device| device_detail(ctx, device, None)),
            None => Ok(ctx.not_found()),
        },
        (true, ["devices", _, action]) => match id(1) {
            Some(device_id) => device_action(&ctx, req, device_id, action),
            None => Ok(ctx.not_found()),
        },
        // 班组（第 9 条）
        (false, ["teams"]) => teams_page(&ctx, None),
            (true, ["backup", "restores", restore_id, "release"]) => {
                phase2::restore_release(&ctx, req, restore_id)
            }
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
        (false, ["missing"]) => missing_page(&ctx, req),
        // 报表、点检月矩阵（第 7、10 条）
        (false, ["reports"]) => reports_page(&ctx, req),
        (false, ["matrix"]) => matrix_page(&ctx, req),
        (false, ["matrix.xlsx"]) => matrix_export(&ctx, req),
        // 摆渡导入、拦截待处理区、队列、通知（#8、#2）
        (false, ["imports"]) => imports_page(&ctx, req, None),
        (true, ["config", "publish"]) => config_publish_now(&ctx, req),
        (false, ["held"]) => held_page(&ctx, req, None),
        (true, ["held", _, action]) => match id(1) {
            Some(held_id) => held_action(&ctx, req, held_id, action),
            None => Ok(ctx.not_found()),
        },
        (false, ["queue"]) => queue_page(&ctx, None),
        (true, ["queue", "retry-all"]) => queue_retry_all(&ctx),
        (true, ["queue", _, "retry"]) => match id(1) {
            Some(task_id) => queue_retry(&ctx, task_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["notifications"]) => notifications_page(&ctx, req, None),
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

/// 查询结果按列名转 JSON 对象列表（直接交给模板，省掉逐页定义结构体；工单 #43 起走 PostgreSQL）：整数、浮点、文字、布尔照类型转，空值为 null。
/// 列一律用库里的原生类型（BIGINT、TEXT、DOUBLE PRECISION、BOOLEAN）。
fn query_json_pg(db: &mut impl postgres::GenericClient, sql: &str, args: &crate::scope::pg::SqlArgs) -> anyhow::Result<Vec<Value>> {
    use postgres::types::Type;
    let rows = db.query(sql, &args.as_params())?;
    let mut found = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut object = Map::new();
        for (index, column) in row.columns().iter().enumerate() {
            let value = match *column.type_() {
                Type::INT8 => row.try_get::<_, Option<i64>>(index)?.map_or(Value::Null, |n| json!(n)),
                Type::INT4 => row.try_get::<_, Option<i32>>(index)?.map_or(Value::Null, |n| json!(n)),
                Type::INT2 => row.try_get::<_, Option<i16>>(index)?.map_or(Value::Null, |n| json!(n)),
                Type::FLOAT8 => row.try_get::<_, Option<f64>>(index)?.map_or(Value::Null, |n| json!(n)),
                Type::FLOAT4 => row.try_get::<_, Option<f32>>(index)?.map_or(Value::Null, |n| json!(n)),
                Type::BOOL => row.try_get::<_, Option<bool>>(index)?.map_or(Value::Null, |b| json!(b as i64)),
                Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR => row.try_get::<_, Option<String>>(index)?.map_or(Value::Null, Value::String),
                ref other => anyhow::bail!("query_json_pg 不认识列 {} 的类型 {other}（请在 SQL 里转成 BIGINT/TEXT）", column.name()),
            };
            object.insert(column.name().to_string(), value);
        }
        found.push(Value::Object(object));
    }
    Ok(found)
}

/// 事业部范围过滤（PostgreSQL 版）：返回「AND 列 = ANY($n)」片段，参数追加进 args。
pub(super) fn scope_pg(ctx: &Ctx<'_>, column: &str, args: &mut crate::scope::pg::SqlArgs) -> String {
    Scope::of_account(&ctx.account).pg_filter(column, args)
}

/// 当前账号可见的在用设备（PostgreSQL 版，与只读 API 同一个取数函数）。
fn visible_devices_pg(ctx: &Ctx<'_>) -> anyhow::Result<Vec<Device>> {
    reporting::pg::visible_devices(&mut *ctx.db()?, &Scope::of_account(&ctx.account))
}

/// 当前账号可见的事业部（PostgreSQL 版）。
fn visible_divisions_pg(ctx: &Ctx<'_>) -> anyhow::Result<Vec<String>> {
    reporting::pg::visible_divisions(&mut *ctx.db()?, &Scope::of_account(&ctx.account))
}

/// 归属下拉的选项（账号范围内在用设备的事业部与班组；清单筛选条用）。
fn units_pg(ctx: &Ctx<'_>) -> anyhow::Result<Value> {
    let mut args = SqlArgs::new();
    let clause = scope_pg(ctx, "division", &mut args);
    let rows = ctx.db()?.query(
        &format!("SELECT division, team FROM devices WHERE retired_at IS NULL{clause} GROUP BY division, team ORDER BY division, team"),
        &args.as_params(),
    )?;
    let pairs = rows.iter().map(|row| Ok((row.try_get(0)?, row.try_get(1)?))).collect::<anyhow::Result<Vec<(String, String)>>>()?;
    Ok(paging::units_of(pairs))
}

/// 查总行数（只读；数得全，页面上的总数不再受页大小影响）。
fn count_pg(ctx: &Ctx<'_>, sql: &str, args: &SqlArgs) -> anyhow::Result<i64> {
    Ok(ctx.db()?.query_one(sql, &args.as_params())?.try_get(0)?)
}

/// 勾选多台设备的控件数据（device_picker.html）：按事业部收起；只有一个事业部、或里面有已勾选的就先展开。
/// hint 给每台设备补一句说明（没有就空）。
fn device_picker(devices: &[Device], checked: &[i64], hint: impl Fn(&Device) -> String) -> Value {
    let mut groups: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut opened: Vec<&str> = Vec::new();
    for device in devices {
        let on = checked.contains(&device.id);
        if on {
            opened.push(&device.division);
        }
        groups.entry(&device.division).or_default().push(json!({"id": device.id, "code": device.code, "name": device.name, "hint": hint(device), "checked": on}));
    }
    let single = groups.len() == 1;
    let groups: Vec<Value> = groups
        .into_iter()
        .map(|(division, rows)| json!({"division": division, "count": rows.len(), "open": single || opened.contains(&division), "devices": rows}))
        .collect();
    json!({"groups": groups})
}

/// 单选设备输入框的候选（只带编号与名称，几百台也很小）。
fn device_options(devices: &[Device]) -> Value {
    devices.iter().map(|d| json!(format!("{} {}", d.code, d.name))).collect()
}

/// 取设备并校验范围（PostgreSQL 版）：不存在或越权都回 404。连接在调 then 之前已放回。
fn with_device_pg(ctx: &Ctx<'_>, device_id: i64, then: impl FnOnce(&Ctx<'_>, Device) -> PageResult) -> PageResult {
    let device = devices::pg::get_device(&mut *ctx.db()?, device_id)?;
    match device {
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

/// 某事业部下是否已有这个班组（PostgreSQL 版）。
fn team_exists_pg(db: &mut impl GenericClient, division: &str, team: &str) -> anyhow::Result<bool> {
    devices::pg::team_exists(db, division, team)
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

/// 今日完成情况：按「设备 × 班次」统计状态（业务规格 第 7 条：按设备×班次，不按人）。
fn dashboard(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let ledger = ledger::pg::load(&mut *ctx.db()?, visible_devices_pg(ctx)?, today, today)?;
    Ok(ctx.render("dashboard.html", dashboard_data(ctx, req, &ledger, now)?, None))
}

/// 一个班次状态归到看板的哪一类（设备方阵的颜色、事业部条的分段、清单的筛选）。
fn board_class(state: ledger::ShiftState) -> &'static str {
    use ledger::ShiftState::*;
    match state {
        OnTime | Early => "ok",
        Late => "late",
        Missing => "miss",
        WindowPassed => "pend",
        AwaitingFerry | FerryFailed => "ferry",
        InWindow | NotStarted => "due",
        ExemptDeclared | ExemptBackfilled | ExemptDeviceStatus | NotRequired => "ex",
    }
}

/// 看板的分类与名称（顺序即图例与筛选的顺序）。
const BOARD_CLASSES: [(&str, &str); 7] =
    [("ok", "按时"), ("late", "逾期补填"), ("ferry", "待摆渡"), ("pend", "未按时"), ("miss", "漏检"), ("due", "没到点"), ("ex", "不用检")];
/// 「要处理」指哪几类。
const BOARD_TODO: [&str; 3] = ["miss", "pend", "ferry"];

/// 首页完成情况的数据（#20 三期：首页由工作台块接管，在这份数据上加「一屏待办」，见 pages_workbench.rs）。
/// 判定数据由调用方载好传进来，首页的待办卡片与这里共用一份（工单 #70 ③），日期须盖住 now 当天。
/// 工单 #67 ②：几百台设备不平铺——几个总数、每个事业部一条、一台一格的方阵、只列要处理的并分页；看哪个班、哪个事业部写在网址里。
fn dashboard_data(ctx: &Ctx<'_>, req: &Req, ledger: &ledger::ShiftLedger, now: ei_core::calendar::FactoryTime) -> anyhow::Result<Value> {
    const BASE: &str = "/";
    let today = now.date_naive();
    let shift = req.q("shift").and_then(Shift::from_key).unwrap_or_else(|| ei_core::calendar::shift_of(&now).1);
    let filter = ListFilter::from_req(req);
    let state = req.q("state").filter(|s| *s == "all" || BOARD_CLASSES.iter().any(|(key, _)| key == s)).unwrap_or("todo").to_string();

    let mut counts: BTreeMap<&'static str, i64> = BTreeMap::new();
    let mut tally = ledger::CompletionTally::default();
    let mut waiting = 0;
    // 每个事业部：台数与所看班次各类台数（条形图、方阵都用它）
    let mut divisions: BTreeMap<&str, (i64, BTreeMap<&'static str, i64>)> = BTreeMap::new();
    let mut squares: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut rows = Vec::new();
    for device in &ledger.devices {
        let in_view = filter.division.is_empty() || device.division == filter.division;
        let mut cells = Vec::with_capacity(SHIFTS_IN_ORDER.len());
        let (mut class, mut class_label) = ("ex", "");
        for each in SHIFTS_IN_ORDER {
            let found = ledger.state(device, today, each, &now);
            let (label, style) = found.label();
            if in_view {
                *counts.entry(label).or_default() += 1;
                tally.add(found, today, each);
                if each == shift && matches!(found, ledger::ShiftState::InWindow | ledger::ShiftState::WindowPassed) {
                    waiting += 1;
                }
            }
            if each == shift {
                (class, class_label) = (board_class(found), label);
            }
            cells.push(json!({"label": label, "style": style}));
        }
        let entry = divisions.entry(&device.division).or_default();
        entry.0 += 1;
        *entry.1.entry(class).or_default() += 1;
        if in_view {
            squares.entry(&device.division).or_default().push(json!({"id": device.id, "t": format!("{} {} {class_label}", device.code, device.name), "c": class}));
        }
        let wanted = match state.as_str() {
            "all" => true,
            "todo" => BOARD_TODO.contains(&class),
            other => other == class,
        };
        if wanted && filter.matches_device(device) {
            rows.push((device, class, cells));
        }
    }
    // 漏检的排最前，其次未按时、待摆渡
    rows.sort_by_key(|(_, class, _)| BOARD_TODO.iter().position(|c| c == class).unwrap_or(BOARD_TODO.len()));
    let page = Page::new(req, "page", BOARD_PAGE_SIZE, rows.len() as i64);
    let rows: Vec<Value> = page.slice(rows).into_iter().map(|(device, _, cells)| json!({"device": device, "cells": cells})).collect();

    // 切换班次、事业部的链接：只带看哪个班、哪个事业部，别的筛选重新来
    let link = |division: &str, shift: Shift| {
        let mut pairs = vec![("shift".to_string(), shift.key().to_string())];
        if !division.is_empty() {
            pairs.push(("division".into(), division.to_string()));
        }
        format!("{BASE}?{}#board", paging::encode_pairs(&pairs))
    };
    let shifts: Vec<Value> = SHIFTS_IN_ORDER
        .iter()
        .map(|&s| json!({"key": s.key(), "name": s.name(), "span": s.span_text(), "on": s == shift, "href": link(&filter.division, s)}))
        .collect();
    let bars: Vec<Value> = divisions
        .iter()
        .map(|(name, (count, classes))| {
            let of = |key: &str| classes.get(key).copied().unwrap_or(0);
            // 不用检的不进条；条的长度按应检台数
            let due = (count - of("ex")).max(1) as f64;
            let parts: Vec<Value> = ["ok", "late", "ferry", "pend", "miss"]
                .iter()
                .filter(|key| of(key) > 0)
                .map(|key| json!({"c": key, "w": format!("{:.1}", of(key) as f64 / due * 100.0)}))
                .collect();
            json!({"name": name, "count": count, "on": *name == filter.division, "href": link(name, shift), "parts": parts,
                "miss": of("miss"), "pend": of("pend"), "ok": of("ok") + of("late"), "due": of("due")})
        })
        .collect();
    let shown_cells: usize = squares.values().map(Vec::len).sum();
    let squares: Vec<Value> =
        if shown_cells > BOARD_MAX_CELLS { Vec::new() } else { squares.into_iter().map(|(division, cells)| json!({"division": division, "cells": cells})).collect() };
    let counts: Vec<Value> = counts.into_iter().map(|(label, n)| json!({"label": label, "count": n})).collect();
    let states: Vec<Value> = [("todo", "要处理的"), ("all", "全部设备")]
        .into_iter()
        .chain(BOARD_CLASSES)
        .map(|(key, name)| json!({"key": key, "name": name, "on": key == state}))
        .collect();
    let legend: Vec<Value> = BOARD_CLASSES.iter().map(|(key, name)| json!({"c": key, "name": name})).collect();
    Ok(json!({
        "today": today.to_string(), "shifts": shifts, "shift_name": shift.name(), "shift_key": shift.key(), "rows": rows, "counts": counts,
        "kpi": {"waiting": waiting, "rate": tally.on_time_rate_text(), "missing": tally.missing, "late": tally.late},
        "bars": bars, "squares": squares, "square_count": shown_cells, "square_max": BOARD_MAX_CELLS, "legend": legend, "states": states,
        "division": filter.division, "whole_href": link("", shift), "keyword": filter.keyword,
        "pager": page.view(req, BASE, "board-list", "台"), "device_total": ledger.devices.len(),
        // 备份连续失败告警（#7 第 3 条：连续失败要在主系统首页告警，所有角色都看得到）
        "backup_alert": phase2::backup_alert(ctx),
    }))
}

// ---------------------------------------------------------------------------------------------
// 身份映射（#3：认证归 Authelia、授权归应用）
// ---------------------------------------------------------------------------------------------

/// 身份映射页。typed 是没保存成的那次填的内容，原样放回表单；没有时 ?edit=用户名 把那个账号的现状填进表单，不用从头敲。
fn identities(ctx: &Ctx<'_>, req: &Req, typed: Option<Value>, flash: Flash) -> PageResult {
    require!(ctx, "manage_identities");
    let mappings = crate::identity::pg::list_mappings(&mut *ctx.db()?)?;
    let form = typed
        .or_else(|| {
            let edit = req.q("edit")?;
            let (account, active, note, ..) = mappings.iter().find(|(account, ..)| account.username == edit)?;
            Some(json!({"username": account.username, "display_name": account.display_name, "role": account.role, "divisions": account.divisions, "new_division": "", "note": note, "active": active, "editing": true}))
        })
        .unwrap_or_else(|| json!({"username": "", "display_name": "", "role": "", "divisions": [], "new_division": "", "note": "", "active": true, "editing": false}));
    let divisions = crate::identity::pg::known_divisions(&mut *ctx.db()?)?;
    let rows: Vec<Value> = mappings
        .into_iter()
        .map(|(account, active, note, by, at)| json!({"edit": paging::encode_pairs(&[("edit".into(), account.username.clone())]), "account": account, "active": active, "note": note, "updated_by": by, "updated_at": at}))
        .collect();
    Ok(ctx.render("identities.html", json!({"rows": rows, "roles": ROLES, "divisions": divisions, "form": form}), flash))
}

fn identity_save(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "manage_identities");
    let username = req.f("username");
    // 事业部从名单里勾选（设备员可兼管多个）；名单里还没有的新事业部单独填一格，免得打错字悄悄变成一个谁也看不到的事业部（#87 ⑨）
    let mut divisions = req.f_all("divisions");
    let new_division = req.f("new_division");
    let (role, active, display_name, note, who) = (req.f("role"), req.f("active") == "1", req.f("display_name"), req.f("note"), actor(ctx));
    let typed = json!({"username": username, "display_name": display_name, "role": role, "divisions": divisions, "new_division": new_division, "note": note, "active": active, "editing": false});
    let known = crate::identity::pg::known_divisions(&mut *ctx.db()?)?;
    let problem = if !ROLES.contains(&role.as_str()) {
        Some("请选择角色".to_string())
    } else if username == ctx.account.username && (role != ctx.account.role || !active) {
        Some("不能把自己正在使用的账号降级或停用，请让另一个管理员来改".to_string())
    } else if let Some(unknown) = divisions.iter().find(|name| !known.contains(name)) {
        Some(format!("名单里没有事业部「{unknown}」；要新开事业部请填在「新事业部」一格"))
    } else {
        None
    };
    if let Some(problem) = problem {
        return identities(ctx, req, Some(typed), Some(("error", format!("没有保存：{problem}"))));
    }
    if !new_division.is_empty() {
        divisions.push(new_division);
    }
    // 一个短写事务：改映射 + 换事业部 + 留痕（身份映射不碰点检账，不用锁设备）
    let result = ctx.write("保存身份映射", |tx| crate::identity::pg::save_mapping(tx, &username, &role, &divisions, active, &display_name, &note, &who));
    match result {
        Ok(()) => identities(ctx, req, None, Some(("ok", format!("已保存 {username} 的映射，立即生效（每次请求实时查库）")))),
        Err(error) => identities(ctx, req, Some(typed), Some(("error", format!("没有保存：{error}")))),
    }
}

fn identity_disable(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "manage_identities");
    let username = req.f("username");
    if username == ctx.account.username {
        return identities(ctx, req, None, Some(("error", "不能停用自己正在使用的账号映射".into())));
    }
    let who = actor(ctx);
    match ctx.write("停用身份映射", |tx| crate::identity::pg::disable_mapping(tx, &username, &who)) {
        Ok(()) => identities(ctx, req, None, Some(("ok", format!("已停用 {username}：该账号再访问只会看到无权限页")))),
        Err(error) => identities(ctx, req, None, Some(("error", format!("没有停用：{error}")))),
    }
}

// ---------------------------------------------------------------------------------------------
// 点检模板（业务规格 第 1 条；#10 版本固化）
// ---------------------------------------------------------------------------------------------

fn templates_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let (rows, drafts) = {
        let mut db = ctx.db()?;
        let rows = query_json_pg(
            &mut *db,
            "SELECT t.id, t.name, t.current_version, t.created_at, \
             (SELECT COUNT(*) FROM devices d WHERE d.template_id=t.id AND d.retired_at IS NULL) AS device_count \
             FROM templates t ORDER BY t.name",
            &SqlArgs::new(),
        )?;
        // 待核对的草稿（#10 第 6 条：上传只成草稿，核对后才发布），见 pages_template_drafts
        (rows, crate::template_drafts::pg::open_drafts(&mut *db)?)
    };
    Ok(ctx.render("templates.html", json!({"rows": rows, "drafts": drafts}), flash))
}

fn template_versions(ctx: &Ctx<'_>, template_id: i64, flash: Flash) -> PageResult {
    let mut db = ctx.db()?;
    let mut args = SqlArgs::new();
    let id = args.push(template_id);
    let template = query_json_pg(&mut *db, &format!("SELECT id, name, current_version FROM templates WHERE id={id}"), &args)?;
    let Some(template) = template.into_iter().next() else {
        drop(db);
        return Ok(ctx.not_found());
    };
    let versions = query_json_pg(
        &mut *db,
        &format!("SELECT version, change_summary, source, published_by, published_at FROM template_versions WHERE template_id={id} ORDER BY version DESC"),
        &args,
    )?;
    let items: Vec<Value> = templates_store::pg::current_items(&mut *db, template_id)?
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
    drop(db); // 渲染时导航条还要借连接
    Ok(ctx.render("template_versions.html", json!({"template": template, "versions": versions, "items": items}), flash))
}

// ---------------------------------------------------------------------------------------------
// 设备名单
// ---------------------------------------------------------------------------------------------

/// 模板编号 → 名称。
fn template_names(db: &mut impl GenericClient) -> anyhow::Result<BTreeMap<i64, String>> {
    db.query("SELECT id, name FROM templates", &[])?.iter().map(|row| Ok((row.try_get(0)?, row.try_get(1)?))).collect()
}

/// 一批设备某天生效的应检班次与设备状态（一条语句各取齐，代替逐台查两次；口径同 devices::pg::shift_plan_on / status_on：
/// 没登记过应检班次为空串，没有覆盖当天的状态区间为「在用」）。只读。
fn plans_and_statuses(db: &mut impl GenericClient, ids: &[i64], day: chrono::NaiveDate) -> anyhow::Result<(BTreeMap<i64, String>, BTreeMap<i64, String>)> {
    let day = day.to_string();
    let plans = db
        .query(
            "SELECT DISTINCT ON (device_id) device_id, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) AND effective_date<=$2 \
             ORDER BY device_id, effective_date DESC, id DESC",
            &[&ids, &day],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<anyhow::Result<_>>()?;
    let statuses = db
        .query(
            "SELECT DISTINCT ON (device_id) device_id, status FROM device_status_periods WHERE device_id = ANY($1) AND first_day<=$2 \
             AND (last_day IS NULL OR last_day>=$2) ORDER BY device_id, id DESC",
            &[&ids, &day],
        )?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<anyhow::Result<_>>()?;
    Ok((plans, statuses))
}

fn devices_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    const BASE: &str = "/devices";
    let today = factory_now().date_naive();
    let filter = ListFilter::from_req(req);
    let shown: Vec<Device> = visible_devices_pg(ctx)?.into_iter().filter(|device| filter.matches_device(device)).collect();
    let page = Page::new(req, "page", PAGE_SIZE, shown.len() as i64);
    let shown = page.slice(shown);
    let ids: Vec<i64> = shown.iter().map(|d| d.id).collect();
    let (names, (plans, statuses)) = {
        let mut db = ctx.db()?;
        (template_names(&mut *db)?, plans_and_statuses(&mut *db, &ids, today)?)
    };
    let mut rows = Vec::new();
    for device in shown {
        let plan = plans.get(&device.id).cloned().unwrap_or_default();
        let status = statuses.get(&device.id).cloned().unwrap_or_else(|| STATUS_IN_USE.to_string());
        let template = device.template_id.and_then(|id| names.get(&id).cloned()).unwrap_or_else(|| "（未绑定）".into());
        rows.push(json!({"device": device, "plan": shift_plan_names(&plan), "status": status, "template": template}));
    }
    // 已停用的另分页（多年下来会越积越多），同一筛选
    let retired = phase2::retired_devices(ctx, &filter)?;
    let retired_page = Page::new(req, "rpage", PAGE_SIZE, retired.len() as i64);
    let data = json!({
        "rows": rows, "lf": filter.view(units_pg(ctx)?), "pager": page.view(req, BASE, "list", "台"),
        "retired": retired_page.slice(retired), "retired_pager": retired_page.view(req, BASE, "retired", "台"),
    });
    Ok(ctx.render("devices.html", data, flash))
}

/// 新增设备表单（form：回填已填内容，出错时不让人重填）。
fn device_new_form(ctx: &Ctx<'_>, flash: Flash, form: &Map<String, Value>) -> PageResult {
    require!(ctx, "maintain_device_list");
    let mut args = SqlArgs::new();
    let clause = scope_pg(ctx, "division", &mut args);
    let (templates, teams) = {
        let mut db = ctx.db()?;
        (
            query_json_pg(&mut *db, "SELECT id, name FROM templates ORDER BY name", &SqlArgs::new())?,
            query_json_pg(&mut *db, &format!("SELECT name, division FROM teams WHERE 1=1{clause} ORDER BY division, name"), &args)?,
        )
    };
    let plan = form.get("plan").and_then(Value::as_str).unwrap_or(ei_core::calendar::ALL_SHIFT_KEYS_TEXT).to_string();
    let data = json!({
        "templates": templates, "teams": teams, "divisions": visible_divisions_pg(ctx)?, "form": form,
        "shift_options": shift_options(&plan), "staff_only": ctx.account.role == ROLE_DIVISION_STAFF,
    });
    Ok(ctx.render("device_new.html", data, flash))
}

/// 表单里的出表用附加列（#61）：勾选框没勾就不提交，按「否」；其余是文字。
fn profile_from_form(req: &Req) -> Result<crate::device_profile::ProfileEdit, String> {
    let keys = [("专项维保", "special_care"), ("型号规格", "model"), ("制造国厂", "maker"), ("制造日期", "made_on"), ("数控", "cnc")];
    crate::device_profile::ProfileEdit::from_columns(|header| keys.iter().find(|(name, _)| *name == header).map(|(_, key)| req.f(key)))
}

/// 新增设备：编号唯一（在用设备里）；新设备默认三班全检（业务规格 第 9 条）；令牌随建档生成。
/// 并发两人同时建同编号：库里「非报废设备编号唯一」索引兜底，后到的写事务回滚，这里当场提示编号已被占用。
fn device_create(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "maintain_device_list");
    let mut form = Map::new();
    for key in ["code", "name", "division", "team", "category", "template_id", "special_care", "model", "maker", "made_on", "cnc"] {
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
    let taken = format!("编号 {code} 已有在用设备，同一编号不能重复建档");
    if devices::pg::find_active_by_code(&mut *ctx.db()?, &code)?.is_some() {
        return fail(taken, &form);
    }
    if !team.is_empty() && !team_exists_pg(&mut *ctx.db()?, &division, &team)? {
        return fail(devices::team_not_found_text(&division, &team), &form);
    }
    let profile = match profile_from_form(req) {
        Ok(edit) => edit.apply(&Default::default()),
        Err(text) => return fail(text, &form),
    };
    let template_id = req.f("template_id").parse::<i64>().ok();
    let today = factory_now().date_naive();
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
    let who = actor(ctx);
    let created = ctx.write("新增设备", |tx| {
        let id = devices::pg::create_device(tx, &new, &who, today)?;
        crate::device_profile::pg::save(tx, id, &profile)?;
        Ok(id)
    });
    let device_id = match created {
        Ok(id) => id,
        // 预检之后别人抢先建了同编号：唯一索引挡下，当场提示，不出 500
        Err(_) if devices::pg::find_active_by_code(&mut *ctx.db()?, &code)?.is_some() => return fail(taken, &form),
        Err(error) => return Err(error),
    };
    let device = devices::pg::get_device(&mut *ctx.db()?, device_id)?.ok_or_else(|| anyhow::anyhow!("新设备读不回来"))?;
    let flash = format!("已新增设备 {code}。二维码令牌已生成；配置包会在后台下一轮自动发往采集端，到达后扫码即可填表。");
    device_detail(ctx, device, Some(("ok", flash)))
}

/// 名单导入第一步：解析 + 逐行预检，结果存成待确认批次（不改设备档案）。基础字段不含班组（#11 裁定①：班组受保护）。
/// 预检只读，不开写事务；只有存批次是一个短写事务。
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
    let rows = device_import::pg::precheck(&mut *ctx.db()?, parsed, &allowed, today)?;
    let who = actor(ctx);
    let batch_id = ctx.write("名单导入预检存批次", |tx| device_import::pg::save_preview(tx, filename, &rows, &who))?;
    render_import(ctx, batch_id, filename, &rows, None, None, None)
}

/// 名单导入第二步：确认提交（只提交非错误行，逐行各自成败）。
/// 逐行提交在后台报表车道做（#43 第 5 条，`report_jobs::handlers`），这里先看批次还是不是待确认（不是就当场说明），再登记任务、跳到任务页；
/// 做完在任务页看结论，逐行结果在 `/devices/import/<批次>`。
/// 并发：同一人连点同一批只登记一件（报表任务去重）；两个人各点一次登记两件，后台 device_import::pg::commit_batch_as 先认领批次
/// （条件更新），只有一件往下走，另一件结论为「不能重复提交」；逐行短事务，不占长锁。
fn device_import_commit(ctx: &Ctx<'_>, batch_id: i64) -> PageResult {
    require!(ctx, "maintain_device_list");
    let who = actor(ctx);
    let is_admin = ctx.account.can("manage_templates");
    let scope = Scope::of_account(&ctx.account);
    // #29① + #49：允许发起人本人、管理员，或批次内全部行均在本账号事业部范围内的协同确认；跨事业部与不存在统一 404
    let Some(batch) = device_import::pg::load_batch_for(&mut *ctx.db()?, batch_id, &who, is_admin, &|d| scope.can_see(d))? else {
        return Ok(ctx.not_found());
    };
    if batch.state == device_import::pg::STATE_COMMITTED {
        return render_import(ctx, batch_id, &batch.filename, &batch.rows, batch.results, None, Some(("error", "没有提交：该批次已提交过，不能重复提交".into())));
    }
    if batch.state == device_import::pg::STATE_COMMITTING {
        // #57：提交中途被打断、超过中断判定时长没有进展的，再点确认即接续（登记任务，后台接着做剩下的行）；还在做的当场说明
        let (progress, partial) = device_import::pg::commit_progress(&mut *ctx.db()?, batch_id, &batch.rows)?;
        if !progress.stale {
            let text = format!(
                "没有提交：该批次正在提交（已处理 {}/{} 行，可能是别人刚点了确认），不能重复提交；若超过 {} 分钟没有进展，可再点确认接着提交",
                progress.done,
                progress.total,
                device_import::pg::stale_minutes()
            );
            return render_import(ctx, batch_id, &batch.filename, &batch.rows, Some(partial), Some(&progress), Some(("error", text)));
        }
    }
    // 事业部设备员只提交本事业部的行（与页面范围一致）；设备部门与管理员不限
    let divisions = (ctx.account.role == ROLE_DIVISION_STAFF).then(|| ctx.account.divisions.clone());
    let params = json!({
        "batch_id": batch_id, "actor": who, "is_admin": is_admin, "divisions": divisions,
        "back": format!("/devices/import/{batch_id}"), "back_label": "查看逐行结果",
    });
    pages_report_jobs::enqueue(ctx, crate::report_jobs::TASK_REPORT_ROSTER_CONFIRM, params, &format!("名单导入确认：{}（批次 {batch_id}）", batch.filename))
}

/// 名单导入批次页：预检逐行与（已提交的）逐行结果。只给发起人本人、管理员或同事业部范围内的设备员查看（#29① + #49）。
fn device_import_batch(ctx: &Ctx<'_>, batch_id: i64) -> PageResult {
    require!(ctx, "maintain_device_list");
    let who = actor(ctx);
    let is_admin = ctx.account.can("manage_templates");
    let scope = Scope::of_account(&ctx.account);
    let Some(batch) = device_import::pg::load_batch_for(&mut *ctx.db()?, batch_id, &who, is_admin, &|d| scope.can_see(d))? else {
        return Ok(ctx.not_found());
    };
    if batch.state == device_import::pg::STATE_COMMITTING {
        // #57：先给看已做完的行与进展；中断了（超过判定时长没有进展）给「继续提交」
        let (progress, partial) = device_import::pg::commit_progress(&mut *ctx.db()?, batch_id, &batch.rows)?;
        let flash = if progress.stale {
            (
                "warn",
                format!(
                    "上次提交中途被打断（超过 {} 分钟没有进展）：已处理 {}/{} 行，已落库的行不会重做。点「继续提交」接着提交剩下的行。",
                    device_import::pg::stale_minutes(),
                    progress.done,
                    progress.total
                ),
            )
        } else {
            ("warn", format!("该批次正在后台提交：已处理 {}/{} 行，稍后刷新本页看逐行结果", progress.done, progress.total))
        };
        return render_import(ctx, batch_id, &batch.filename, &batch.rows, Some(partial), Some(&progress), Some(flash));
    }
    render_import(ctx, batch_id, &batch.filename, &batch.rows, batch.results, None, None)
}

fn render_import(
    ctx: &Ctx<'_>,
    batch_id: i64,
    filename: &str,
    rows: &[device_import::RowCheck],
    results: Option<Vec<(usize, String, bool, String)>>,
    progress: Option<&device_import::pg::CommitProgress>,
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
        // #57：提交中（in_progress）时逐行结果只是已做完的部分；中断了（resumable）给「继续提交」
        "in_progress": progress.is_some(), "resumable": progress.is_some_and(|p| p.stale),
    });
    Ok(ctx.render("device_import.html", data, flash))
}

/// 设备详情：档案、填表链接、应检班次/状态/班组/模板与各自变更历史、令牌留痕、近期记录、免检申报。只读。
fn device_detail(ctx: &Ctx<'_>, device: Device, flash: Flash) -> PageResult {
    let now = factory_now();
    let today = now.date_naive();
    let mut args = SqlArgs::new();
    let id = args.push(device.id);
    // 近期记录按固化归属过滤（#4 第 8 条：调拨后新事业部默认看不到调拨前历史，管理员授权后可见，见 pilot::pg::record_scope_sql）
    let mut record_args = SqlArgs::new();
    let record_id = record_args.push(device.id);
    let record_clause = crate::pilot::pg::record_scope_sql(&Scope::of_account(&ctx.account), "division", "submissions.device_id", &mut record_args);
    let mut division_args = SqlArgs::new();
    let division = division_args.push(device.division.clone());
    let (plan, status, template, plan_history, status_history, tokens, submissions, teams, templates) = {
        let mut db = ctx.db()?;
        let plan = devices::pg::shift_plan_on(&mut *db, device.id, today)?;
        let status = devices::pg::status_on(&mut *db, device.id, today)?;
        let template = match device.template_id {
            Some(template_id) => {
                let mut args = SqlArgs::new();
                let template_id = args.push(template_id);
                query_json_pg(&mut *db, &format!("SELECT id, name, current_version FROM templates WHERE id={template_id}"), &args)?.into_iter().next()
            }
            None => None,
        };
        let plan_history = query_json_pg(
            &mut *db,
            &format!("SELECT effective_date, shift_plan, changed_by, changed_at, note FROM device_shift_plans WHERE device_id={id} ORDER BY id DESC LIMIT 20"),
            &args,
        )?
        .into_iter()
        .map(|mut row| {
            let names = shift_plan_names(&text_of(&row, "shift_plan"));
            put(&mut row, "plan_names", Value::String(names));
            row
        })
        .collect::<Vec<_>>();
        let status_history = query_json_pg(
            &mut *db,
            &format!(
                "SELECT status, first_day, last_day, planned_last_day, reason, set_by, set_at, closed_by, closed_at FROM device_status_periods \
                 WHERE device_id={id} ORDER BY id DESC LIMIT 20"
            ),
            &args,
        )?;
        let tokens = query_json_pg(
            &mut *db,
            &format!(
                "SELECT token_hint, issued_at, issued_by, issue_note, revoked_at, revoked_by, revoke_kind, revoke_reason FROM qr_token_history \
                 WHERE device_id={id} ORDER BY id DESC LIMIT 10"
            ),
            &args,
        )?;
        let submissions = query_json_pg(
            &mut *db,
            &format!(
                "SELECT id, biz_date, shift_key, version, record_state, signer, received_at, timing, evidence_level FROM submissions \
                 WHERE device_id={record_id}{record_clause} ORDER BY id DESC LIMIT 20"
            ),
            &record_args,
        )?
        .into_iter()
        .map(decorate_submission)
        .collect::<Vec<_>>();
        let teams = query_json_pg(&mut *db, &format!("SELECT name FROM teams WHERE division={division} ORDER BY name"), &division_args)?;
        let templates = query_json_pg(&mut *db, "SELECT id, name FROM templates ORDER BY name", &SqlArgs::new())?;
        (plan, status, template, plan_history, status_history, tokens, submissions, teams, templates)
    };
    let fill_url = phase2::fill_url(ctx, &device);
    let extras = phase2::device_detail_extras(ctx, &device)?;
    let exception_shifts: Vec<Value> = SHIFTS_IN_ORDER.iter().map(|s| json!({"key": s.key(), "name": s.name()})).collect();
    let data = json!({
        "device": device, "fill_url": fill_url, "plan": shift_plan_names(&plan), "shift_options": shift_options(&plan),
        "status": status, "statuses": [STATUS_IN_USE, EXEMPT_STATUSES[0], EXEMPT_STATUSES[1], EXEMPT_STATUSES[2]],
        "template": template, "templates": templates, "teams": teams, "plan_history": plan_history, "status_history": status_history,
        "tokens": tokens, "submissions": submissions, "today": today.to_string(), "exception_shifts": exception_shifts, "extras": extras,
        "pilot": pages_pilot::device_card(ctx, &device)?,
        "profile": crate::device_profile::pg::load(&mut *ctx.db()?, device.id)?,
    });
    Ok(ctx.render("device_detail.html", data, flash))
}

/// 设备详情页上的各项动作，处理完回到设备详情页并当场给出结果。
/// 写法：表单检查在事务外做完；每个动作一个短写事务，第一步锁这台设备（写操作规矩三：应检班次、状态、模板、令牌、
/// 免检都属这台设备的点检账，与同设备的摆渡导入、判漏检串行）；事后补报走 exemption_batches::pg 自带的写事务（同样先锁设备）。
fn device_action(ctx: &Ctx<'_>, req: &Req, device_id: i64, action: &str) -> PageResult {
    let Some(device) = devices::pg::get_device(&mut *ctx.db()?, device_id)?.filter(|d| ctx.account.can_see_division(&d.division)) else {
        return Ok(ctx.not_found());
    };
    let permission = match action {
        "basic" | "template" | "profile" => "maintain_device_list",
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
    let outcome = device_action_apply(ctx, req, &device, action);
    match outcome {
        Ok(text) => {
            let device = devices::pg::get_device(&mut *ctx.db()?, device.id)?.unwrap_or(device);
            device_detail(ctx, device, Some(("ok", text)))
        }
        // 写事务已整段回滚
        Err(error) => device_detail(ctx, device, Some(("error", format!("没有保存：{error}")))),
    }
}

/// 表单里的日期：没填返回 None；填了但认不出就报错，不能悄悄当成没填（止期当成没填就成了长期免检，工单 #99）。
fn date_or(req: &Req, field: &str, label: &str) -> anyhow::Result<Option<chrono::NaiveDate>> {
    let text = req.f(field);
    if text.trim().is_empty() {
        return Ok(None);
    }
    parse_date(text.trim()).map(Some).ok_or_else(|| anyhow::anyhow!("{label}「{text}」不是有效日期（年-月-日）"))
}

/// 执行设备详情页的一个动作，返回给人看的结果说明（出错 = 什么都没改）。
fn device_action_apply(ctx: &Ctx<'_>, req: &Req, device: &Device, action: &str) -> anyhow::Result<String> {
    let who = actor(ctx);
    let now = factory_now();
    let today = now.date_naive();
    match action {
        "basic" => {
            let (name, category) = (req.f("name").trim().to_string(), req.f("category").trim().to_string());
            anyhow::ensure!(!name.is_empty(), "设备名称不能为空");
            let changed = ctx.write("修改设备基础信息", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                // 锁下重读：留痕里的原值是这次真正改掉的那个，不是打开页面时看到的
                let old = devices::pg::get_device(tx, device.id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
                if (&old.name, &old.category) == (&name, &category) {
                    return Ok(false);
                }
                devices::pg::update_basic(tx, device.id, &name, &category)?;
                let detail = format!("{}：名称「{}」→「{name}」，类别「{}」→「{category}」", device.code, old.name, old.category);
                audit_pg(tx, &who, "修改设备基础信息", &detail)?;
                Ok(true)
            })?;
            Ok(if changed { "已保存名称与类别" } else { "没有变化" }.into())
        }
        // 出表用的附加列（#61）：专项维保、型号规格、制造国厂、制造日期、数控
        "profile" => {
            let edit = profile_from_form(req).map_err(anyhow::Error::msg)?;
            let changed = ctx.write("修改设备出表信息", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                let current = crate::device_profile::pg::load(tx, device.id)?;
                let changes = edit.changes(&current);
                if !changes.is_empty() {
                    crate::device_profile::pg::save(tx, device.id, &edit.apply(&current))?;
                    let text: Vec<String> = changes.iter().map(|(field, old, new)| format!("{field}「{old}」→「{new}」")).collect();
                    audit_pg(tx, &who, "修改设备出表信息", &format!("{}：{}", device.code, text.join("，")))?;
                }
                Ok(!changes.is_empty())
            })?;
            Ok(if changed { "已保存型号规格等出表信息".into() } else { "没有变化".into() })
        }
        "template" => {
            let template_id = req.f("template_id").parse::<i64>().ok();
            ctx.write("改模板绑定", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                devices::pg::bind_template(tx, device.id, template_id, &who)
            })?;
            Ok(match template_id {
                Some(_) => "已改绑定模板：下一次打开填表页起按新模板填写，已提交的记录不受影响".into(),
                None => "已改为不绑定模板：这台设备扫码后没有点检表可填，绑定模板后才能点检".into(),
            })
        }
        "shift_plan" => {
            // 只对生效日（含）之后的班次生效，不追溯改写已生成的统计（业务规格 第 9 条；Q1 当天生效）
            let plan = shift_plan_from_form(req).map_err(anyhow::Error::msg)?;
            let effective = date_or(req, "effective_date", "生效日")?.unwrap_or(today);
            anyhow::ensure!(effective >= today, "生效日不能早于今天（不追溯改写已生成的漏检统计）");
            let note = req.f("note");
            ctx.write("变更应检班次", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                devices::pg::set_shift_plan(tx, device.id, &plan, effective, &who, &note)
            })?;
            Ok(format!("应检班次自 {effective} 起改为 {}", shift_plan_names(&plan)))
        }
        "status" => {
            // 闲置/封存/停运期间自动免检、不进漏检名单；改回在用即恢复点检（业务规格 第 8 条①）
            let status = req.f("status");
            let first_day = date_or(req, "first_day", "起始日")?.unwrap_or(today);
            let last_day = date_or(req, "last_day", "止期")?;
            anyhow::ensure!(last_day.is_none_or(|last| last >= first_day), "止期不能早于起始日");
            let reason = req.f("reason");
            anyhow::ensure!(status == STATUS_IN_USE || !reason.is_empty(), "设为闲置/封存/停运请填写原因");
            ctx.write("设定设备状态", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                devices::pg::set_status(tx, device.id, &status, first_day, last_day, &reason, &who)
            })?;
            Ok(if status == STATUS_IN_USE {
                format!("自 {first_day} 起改回在用，恢复点检")
            } else {
                format!("自 {first_day} 起设为{status}{}，期间自动免检", last_day.map(|d| format!("（至 {d}，次日起恢复点检）")).unwrap_or_else(|| "（长期）".into()))
            })
        }
        "team" => {
            let team = req.f("team");
            ctx.write("改班组归属", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                // 事业部以锁下读到的为准：打开页面之后可能刚被调拨走
                let division: String = tx.query_one("SELECT division FROM devices WHERE id=$1", &[&device.id])?.try_get(0)?;
                anyhow::ensure!(division == device.division, "设备刚调拨到别的事业部，请刷新后再看");
                anyhow::ensure!(team.is_empty() || team_exists_pg(tx, &division, &team)?, "本事业部没有这个班组");
                devices::pg::set_team(tx, device.id, &team, &who)
            })?;
            Ok(if team.is_empty() { "已取消班组归属".into() } else { format!("已归属到班组「{team}」") })
        }
        "reissue" => {
            // #6 第 1 条：原因四选一强制（选「其他」须写明说明）；旧令牌主系统即刻作废、采集端随配置包生效
            let reason = devices::compose_reissue_reason(&req.f("reason"), &req.f("detail"))?;
            ctx.write("二维码令牌作废重发", |tx| {
                crate::pg::lock_device(tx, device.id)?;
                devices::pg::reissue_token(tx, device.id, &reason, &who)
            })?;
            Ok(format!(
                "{} 的旧二维码已作废（主系统即刻生效，作废后收妥的旧码提交会在导入时被拦截进待处理区；采集端收到新配置后旧标签扫码提示「已作废，请使用新标签」）。                 请马上在本页「打印标签」打出新标签换贴，并撕掉旧标签",
                device.code
            ))
        }
        "exception" => {
            let day = parse_date(&req.f("biz_date")).ok_or_else(|| anyhow::anyhow!("请选日期"))?;
            let shift = Shift::from_key(&req.f("shift_key")).ok_or_else(|| anyhow::anyhow!("请选班次"))?;
            let reason = req.f("reason");
            // 已结束的班次 = 事后补报：走同一套补报规则（封账截止、只补漏检/待补填、超限通知，#4 第 3 条；#20 三期）
            if now >= ei_core::calendar::shift_times(day, shift).ends_at {
                let outcome = crate::exemption_batches::pg::backfill_exceptions(&mut *ctx.db()?, device, day, &[shift], &reason, &who, &now)?;
                return Ok(format!(
                    "已登记 {day} {} 免检（{}），该班不算漏检，免检清单可查；本点检月该设备累计事后补报 {} 次",
                    shift.name(),
                    ledger::EXCEPTION_SOURCE_BACKFILL,
                    outcome.month_count
                ));
            }
            // ledger::pg::declare_exception 碰库第一步就锁这台设备
            let source = ctx.write("班次免检申报", |tx| ledger::pg::declare_exception(tx, device, day, shift, &reason, &who, &now))?;
            Ok(format!("已登记 {day} {} 免检（{source}），该班不算漏检，免检清单可查", shift.name()))
        }
        _ => unreachable!("动作已在上面校验"),
    }
}

// ---------------------------------------------------------------------------------------------
// 班组（业务规格 第 9 条：分组管理与统计维度，不维护成员、不限制填写权限）
// ---------------------------------------------------------------------------------------------

fn teams_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    let mut args = SqlArgs::new();
    let clause = scope_pg(ctx, "t.division", &mut args);
    let teams = query_json_pg(
        &mut *ctx.db()?,
        &format!(
            "SELECT t.id, t.name, t.division, t.leader, t.created_by, t.created_at, \
             (SELECT COUNT(*) FROM devices d WHERE d.division=t.division AND d.team=t.name AND d.retired_at IS NULL) AS device_count \
             FROM teams t WHERE 1=1{clause} ORDER BY t.division, t.name"
        ),
        &args,
    )?;
    let data = json!({
        "teams": teams, "divisions": visible_divisions_pg(ctx)?, "shift_options": shift_options(ei_core::calendar::ALL_SHIFT_KEYS_TEXT),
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
    let exists = format!("{division} 已有班组「{name}」");
    if team_exists_pg(&mut *ctx.db()?, &division, &name)? {
        return teams_page(ctx, Some(("error", exists)));
    }
    let (leader, who) = (req.f("leader"), actor(ctx));
    // 两人同时建同名班组：(事业部, 名称) 唯一约束兜底，ON CONFLICT 不插，后到的得到「已有」
    let created = ctx.write("新建班组", |tx| {
        let inserted = tx.execute(
            "INSERT INTO teams(name, division, leader, created_by, created_at) VALUES ($1,$2,$3,$4,$5) ON CONFLICT (division, name) DO NOTHING",
            &[&name, &division, &leader, &who, &crate::store::now_text()],
        )?;
        if inserted == 0 {
            return Ok(false);
        }
        audit_pg(tx, &who, "新建班组", &format!("{division}·{name}"))?;
        Ok(true)
    })?;
    if !created {
        return teams_page(ctx, Some(("error", exists)));
    }
    teams_page(ctx, Some(("ok", format!("已新建班组「{name}」（{division}）。设备归属在设备详情页设置"))))
}

/// 按班组整批改应检班次（第 9 条：批量设置的主维度），逐台留痕，只对生效日之后生效。
/// 一个写事务：先按设备号升序一次锁齐班组名下的设备（写操作规矩三、五），锁住后再按班组归属复核一遍名单（防止锁前被调走或停用）。
fn team_shift_plan(ctx: &Ctx<'_>, req: &Req, team_id: i64) -> PageResult {
    require!(ctx, "set_shift_plan");
    let team: Option<(String, String)> = ctx
        .db()?
        .query_opt("SELECT name, division FROM teams WHERE id=$1", &[&team_id])?
        .map(|row| anyhow::Ok((row.try_get(0)?, row.try_get(1)?)))
        .transpose()?;
    let Some((name, division)) = team.filter(|(_, division)| ctx.account.can_see_division(division)) else {
        return Ok(ctx.not_found());
    };
    let plan = match shift_plan_from_form(req) {
        Ok(plan) => plan,
        Err(text) => return teams_page(ctx, Some(("error", format!("没有保存：{text}")))),
    };
    let today = factory_now().date_naive();
    let effective = match date_or(req, "effective_date", "生效日") {
        Ok(day) => day.unwrap_or(today),
        Err(error) => return teams_page(ctx, Some(("error", format!("没有保存：{error}")))),
    };
    if effective < today {
        return teams_page(ctx, Some(("error", "没有保存：生效日不能早于今天（不追溯改写已生成的漏检统计）".into())));
    }
    let who = actor(ctx);
    let note = format!("按班组「{name}」整批设置");
    let changed = ctx.write("按班组整批改应检班次", |tx| {
        let candidates: Vec<i64> = tx
            .query("SELECT id FROM devices WHERE division=$1 AND team=$2 AND retired_at IS NULL", &[&division, &name])?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        let locked = crate::pg::lock_devices(tx, &candidates)?;
        let device_ids: Vec<i64> = tx
            .query(
                "SELECT id FROM devices WHERE id = ANY($1) AND division=$2 AND team=$3 AND retired_at IS NULL ORDER BY id",
                &[&locked, &division, &name],
            )?
            .iter()
            .map(|row| row.try_get(0))
            .collect::<Result<_, _>>()?;
        for device_id in &device_ids {
            devices::pg::set_shift_plan(tx, *device_id, &plan, effective, &who, &note)?;
        }
        Ok(device_ids.len())
    })?;
    let text = format!("班组「{name}」名下 {changed} 台设备的应检班次自 {effective} 起改为 {}（逐台留痕）", shift_plan_names(&plan));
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

/// 含有关键字的签名有哪些。签名是手填的名字，三年近百万条记录里只有几百种写法：在签名索引上一种一种往后跳着取，不逐条读记录。
const SIGNERS_LIKE: &str = "WITH RECURSIVE names(signer) AS (\
         (SELECT signer FROM submissions ORDER BY signer LIMIT 1) \
         UNION ALL SELECT (SELECT s.signer FROM submissions s WHERE s.signer > n.signer ORDER BY s.signer LIMIT 1) FROM names n WHERE n.signer IS NOT NULL\
     ) SELECT signer FROM names WHERE signer ILIKE $1";

/// 点检记录总条数能不能直接用记好的账（`list_totals`，不扫表）：只按归属筛、没有别的条件时可以。
/// 账按记录固化的事业部、班组记；账号范围有限时另要求没有「授权查看调拨前历史」的设备，那些记录不在本事业部名下，账里分不出来。
fn records_total(ctx: &Ctx<'_>, filter: &ListFilter, queried_only: bool) -> anyhow::Result<Option<i64>> {
    if queried_only || !filter.keyword.is_empty() || filter.first.is_some() || filter.last.is_some() {
        return Ok(None);
    }
    let mut db = ctx.db()?;
    let mut divisions = Scope::of_account(&ctx.account).divisions;
    if let Some(mine) = &divisions {
        let granted: bool = db
            .query_one("SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE revoked_at IS NULL AND division = ANY($1))", &[mine])?
            .try_get(0)?;
        if granted {
            return Ok(None);
        }
    }
    if !filter.division.is_empty() {
        let visible = divisions.as_ref().is_none_or(|mine| mine.contains(&filter.division));
        divisions = Some(if visible { vec![filter.division.clone()] } else { Vec::new() });
    }
    Ok(Some(crate::store::pg::list_total(&mut *db, "submissions", divisions.as_deref(), filter.team.as_deref())?))
}

fn records_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    const BASE: &str = "/records";
    let filter = ListFilter::from_req(req);
    // 按生成时固化的归属过滤，另含管理员授权可见的调拨前历史（#4 第 8 条）
    let mut args = SqlArgs::new();
    let mut clause = crate::pilot::pg::record_scope_sql(&Scope::of_account(&ctx.account), "s.division", "s.device_id", &mut args);
    // 关键字先换成「哪些设备、哪些签名」，再按设备编号和签名取记录：三年近两百万条记录里也不用逐条比对文字
    let columns = FilterColumns { division: "s.division", team: "s.team", date: "s.biz_date", keyword: &[] };
    clause.push_str(&ListFilter { keyword: String::new(), ..filter.clone() }.sql(&columns, &mut args));
    if !filter.keyword.is_empty() {
        let pattern = paging::like_pattern(&filter.keyword);
        let devices: Vec<i64> =
            ctx.db()?.query("SELECT id FROM devices WHERE code ILIKE $1 OR name ILIKE $1", &[&pattern])?.iter().map(|row| row.get(0)).collect();
        let signers: Vec<String> = ctx.db()?.query(SIGNERS_LIKE, &[&pattern])?.iter().map(|row| row.get(0)).collect();
        clause.push_str(&format!(" AND (s.device_id = ANY({}) OR s.signer = ANY({}))", args.push(devices), args.push(signers)));
    }
    // 只看有疑问（未跟进）（#4 第 2 条③）
    let queried_only = req.q("queried") == Some("1");
    if queried_only {
        clause.push_str(pages_audit::OPEN_QUERY_FILTER);
    }
    let from = format!("FROM submissions s WHERE 1=1{clause}");
    let total = match records_total(ctx, &filter, queried_only)? {
        Some(total) => total,
        None => count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &args)?,
    };
    let page = Page::new(req, "page", PAGE_SIZE, total);
    let sql = format!(
        "SELECT s.id, s.biz_date, s.shift_key, s.version, s.record_state, s.signer, s.received_at, s.timing, s.evidence_level, s.trial_run, \
         s.division, d.code, d.name, {} \
         FROM (SELECT s.id {from} ORDER BY s.id DESC{}) p JOIN submissions s ON s.id=p.id JOIN devices d ON d.id=s.device_id ORDER BY s.id DESC",
        pages_audit::OPEN_QUERY_COLUMN,
        page.sql()
    );
    let rows: Vec<Value> = query_json_pg(&mut *ctx.db()?, &sql, &args)?.into_iter().map(decorate_submission).collect();
    let retention_notice = match filter.first {
        Some(day) => crate::retention::pg::notice_for(&mut *ctx.db()?, day)?,
        None => None,
    };
    let data = json!({"rows": rows, "lf": filter.view(units_pg(ctx)?), "pager": page.view(req, BASE, "list", "条"), "queried_only": queried_only, "retention_notice": retention_notice});
    Ok(ctx.render("records.html", data, None))
}

/// 照片名列表（JSON 数组文本）。
fn photo_names(text: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(text).unwrap_or_default()
}

/// 点检记录详情：逐项结果（固化的标准与判定依据）、铭牌照与故障照、事后校验标红、本班版本链、本班补充上报。
/// flash：在本页顶部当场显示的动作结果（后台更正、有疑问等，见 pages_audit）。只读。
fn record_detail(ctx: &Ctx<'_>, submission_id: i64, flash: Flash) -> PageResult {
    let found = {
        let mut db = ctx.db()?;
        let mut args = SqlArgs::new();
        let id = args.push(submission_id);
        let row = query_json_pg(&mut *db, &format!("SELECT s.*, d.code, d.name FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.id={id}"), &args)?
            .into_iter()
            .next();
        match row {
            None => None,
            Some(submission) => {
                let device_id = submission.get("device_id").and_then(Value::as_i64).unwrap_or_default();
                if !crate::pilot::pg::record_visible(&mut *db, &Scope::of_account(&ctx.account), &text_of(&submission, "division"), device_id)? {
                    None
                } else {
                    let items = submission_items(&mut *db, submission_id)?;
                    let flags = query_json_pg(&mut *db, &format!("SELECT * FROM flags WHERE submission_id={id} ORDER BY id"), &args)?
                        .into_iter()
                        .map(|mut flag| {
                            let risk = crate::store::risk_name(&text_of(&flag, "risk"));
                            put(&mut flag, "risk_name", Value::String(risk.into()));
                            flag
                        })
                        .collect::<Vec<_>>();
                    let mut shift_args = SqlArgs::new();
                    let shift_keys = format!(
                        "device_id={} AND biz_date={} AND shift_key={}",
                        shift_args.push(device_id),
                        shift_args.push(text_of(&submission, "biz_date")),
                        shift_args.push(text_of(&submission, "shift_key"))
                    );
                    let versions: Vec<Value> = query_json_pg(
                        &mut *db,
                        &format!(
                            "SELECT id, version, record_state, signer, received_at, timing, edit_reason, discovered_at, evidence_level FROM submissions \
                             WHERE {shift_keys} AND record_state<>'supplement' ORDER BY version"
                        ),
                        &shift_args,
                    )?
                    .into_iter()
                    .map(decorate_submission)
                    .collect();
                    // 本班补充上报：另一部手机追加的异常说明，单列显示，不改动原记录（#9 第 2 条）
                    let mut supplements = Vec::new();
                    for mut supplement in query_json_pg(
                        &mut *db,
                        &format!("SELECT id, signer, received_at, discovered_at FROM submissions WHERE {shift_keys} AND record_state='supplement' ORDER BY id"),
                        &shift_args,
                    )? {
                        let id = supplement.get("id").and_then(Value::as_i64).unwrap_or_default();
                        put(&mut supplement, "items", Value::Array(submission_items(&mut *db, id)?));
                        supplements.push(supplement);
                    }
                    let hour_entries = crate::sheets::hour_entries::history(&mut *db, device_id, &text_of(&submission, "biz_date"), &text_of(&submission, "shift_key"))?;
                    Some((submission, items, flags, versions, supplements, hour_entries))
                }
            }
        }
    };
    let Some((submission, items, flags, versions, supplements, hour_entries)) = found else { return Ok(ctx.not_found()) };
    let submission = decorate_submission(submission);
    let plate = submission.get("plate_file").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    // 更正留痕、有疑问、后台更正窗口（#20 三期，业务规格 第 5 条，见 pages_audit）
    let audit = pages_audit::record_detail_extras(ctx, submission_id)?;
    let data = json!({"s": submission, "items": items, "flags": flags, "versions": versions, "supplements": supplements, "hour_entries": hour_entries, "plate": plate, "audit": audit});
    Ok(ctx.render("record_detail.html", data, flash))
}

/// 一条提交的逐项结果，补上状态中文与故障照列表。
fn submission_items(db: &mut impl GenericClient, submission_id: i64) -> anyhow::Result<Vec<Value>> {
    let mut args = SqlArgs::new();
    let id = args.push(submission_id);
    Ok(query_json_pg(db, &format!("SELECT * FROM submission_items WHERE submission_id={id} ORDER BY id"), &args)?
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

/// 看照片（工单 #55）：一律只给主系统重新编码过的工作副本；副本还没有时给一张占位图，**从不回退给原图**。
/// `?original=1` 下载原图：只给有 `download_original_photos` 权限的账号（项目方定给系统管理员与设备部门），无权一律回 404；
/// 只给按文件头认得出的 jpeg/png/webp/HEIC，以附件方式下载、文件名由主系统生成，每次下载记一条操作留痕。
/// 越权（不在记录归属范围内）回 404。读文件不在事务里；留痕是单独一条短写事务，不加长任何事务、不加锁。
fn photo(ctx: &Ctx<'_>, req: &Req, name: &str) -> PageResult {
    if req.q("original") == Some("1") {
        return photo_original(ctx, name);
    }
    let view = {
        let mut db = ctx.db()?;
        let Some((view, device_id)) = photos::pg::read_for_view(ctx.config(), &mut *db, name)? else {
            drop(db);
            return Ok(ctx.not_found());
        };
        photo_visible(ctx, &mut *db, name, device_id)?.then_some(view)
    };
    Ok(match view {
        Some(photos::PhotoView::Copy(data)) => bytes("image/jpeg", data, None),
        Some(photos::PhotoView::Pending) => photo_placeholder("副本生成中", "稍后刷新再看"),
        Some(photos::PhotoView::PendingReview) => photo_placeholder("格式待人工核查", "没有可看的副本"),
        Some(photos::PhotoView::Purged) => photo_placeholder("副本已过保留期", "已按期清理"),
        None => ctx.not_found(),
    })
}

/// 下载照片原图（工单 #55 第 2 条）。无权、越权、没登记一律 404（不暴露存在与否）；
/// 格式不在可下载之列、原图已轮换清理时给提示页说明原因（易用性：成败当场呈现）。
fn photo_original(ctx: &Ctx<'_>, name: &str) -> PageResult {
    if !ctx.account.can("download_original_photos") {
        return Ok(ctx.not_found());
    }
    let (original, about) = {
        let mut db = ctx.db()?;
        let Some((original, device_id)) = photos::pg::read_original(ctx.config(), &mut *db, name)? else {
            drop(db);
            return Ok(ctx.not_found());
        };
        if !photo_visible(ctx, &mut *db, name, device_id)? {
            drop(db);
            return Ok(ctx.not_found());
        }
        (original, photo_audit_subject(&mut *db, name)?)
    };
    let (data, mime, extension) = match original {
        photos::OriginalFile::Ready { bytes, mime, extension } => (bytes, mime, extension),
        photos::OriginalFile::FormatNotAllowed => {
            return Ok(ctx.message(
                StatusCode::NOT_FOUND,
                "原图不提供下载",
                "这张照片的原件按文件头认不出是 jpeg、png、webp 或 HEIC，不从后台给出（防止来历不明的文件流到办公电脑）。请看工作副本或标红说明。",
            ));
        }
        photos::OriginalFile::Unreadable => {
            return Ok(ctx.message(StatusCode::INTERNAL_SERVER_ERROR, "原图读不出来", "这张照片的原图还在，但服务器这会儿读不出来（磁盘或权限问题），请联系系统管理员查看主系统日志。"));
        }
        photos::OriginalFile::Purged => {
            return Ok(ctx.message(StatusCode::NOT_FOUND, "原图已清理", "这张照片的原图已过保留期按期清理（原图保留 2 个月），只剩工作副本。"));
        }
    };
    // 先留痕、后给文件：留痕写不进去就不给原图（每次下载都必须有据可查）
    let who = actor(ctx);
    let detail = format!("照片 {name}（{about}），原图 {} 字节，以附件下载", data.len());
    ctx.write("下载照片原图留痕", |tx| audit_pg(tx, &who, PHOTO_ORIGINAL_AUDIT_ACTION, &detail))?;
    Ok(bytes(mime, data, Some(&original_download_name(name, extension))))
}

/// 下载照片原图的操作留痕动作名（工单 #55 第 2 条：每次打开原图记一条）。
pub(crate) const PHOTO_ORIGINAL_AUDIT_ACTION: &str = "下载照片原图";

/// 原图下载文件名：主系统生成，不用包里的任何文件名——照片名本身就是主系统生成的随机串，扩展名按文件头认出的格式重新给。
fn original_download_name(name: &str, extension: &str) -> String {
    let stem = name.split('.').next().unwrap_or(name);
    format!("原图-{stem}{extension}")
}

/// 照片跟着引用它的记录的固化归属走（#4 第 8 条，口径同点检记录）；找不到记录时按设备现属事业部。
/// 「引用它的记录」= 登记这张照片的那条，加上同班沿用了它的其他版本；任一条在来人范围内就看得到（项目方 2026-12-24 定，
/// 与只读接口开照片同一口径：看得到记录就看得到它带的照片）。取数在 `photos::pg` 的「照片归属」一节（工单 #70①）。
fn photo_visible(ctx: &Ctx<'_>, db: &mut impl GenericClient, name: &str, device_id: i64) -> anyhow::Result<bool> {
    let divisions = photos::pg::referencing_record_divisions(db, name)?;
    if divisions.is_empty() {
        return Ok(devices::pg::get_device(db, device_id)?.is_some_and(|device| ctx.account.can_see_division(&device.division)));
    }
    let scope = Scope::of_account(&ctx.account);
    for division in &divisions {
        if crate::pilot::pg::record_visible(db, &scope, division, device_id)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 原图下载留痕里说明「是哪张照片」：设备编号、业务日、班次、铭牌照/故障照、记录号。
fn photo_audit_subject(db: &mut impl GenericClient, name: &str) -> anyhow::Result<String> {
    let row = db.query_opt(
        "SELECT p.kind, p.submission_id, d.code, s.biz_date, s.shift_key FROM photo_files p JOIN devices d ON d.id=p.device_id \
         LEFT JOIN submissions s ON s.id=p.submission_id WHERE p.name=$1",
        &[&name],
    )?;
    let Some(row) = row else { return Ok(String::new()) };
    let kind: String = row.try_get(0)?;
    let kind_name = if kind == photos::KIND_PLATE { "铭牌照" } else { "故障照" };
    let (submission_id, code): (i64, String) = (row.try_get(1)?, row.try_get(2)?);
    let (biz_date, shift_key): (Option<String>, Option<String>) = (row.try_get(3)?, row.try_get(4)?);
    Ok(format!(
        "{code} {} {} {kind_name}，记录 #{submission_id}",
        biz_date.unwrap_or_default(),
        shift_key.as_deref().map(shift_name).unwrap_or_default()
    ))
}

/// 看图占位（工单 #55 第 1 条）：副本还没有时给一张主系统自己画的灰底图，写明原因；不缓存，副本生成后刷新即见。
fn photo_placeholder(title: &str, hint: &str) -> Response {
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"320\" height=\"200\" viewBox=\"0 0 320 200\">\
         <rect width=\"320\" height=\"200\" fill=\"#eef2f7\" stroke=\"#c5d0de\"/>\
         <text x=\"160\" y=\"95\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"20\" fill=\"#3b4a5e\">{title}</text>\
         <text x=\"160\" y=\"128\" text-anchor=\"middle\" font-family=\"sans-serif\" font-size=\"14\" fill=\"#6b7a8f\">{hint}</text></svg>"
    );
    let mut response = bytes("image/svg+xml", svg.into_bytes(), None);
    response.headers_mut().insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    response
}

// ---------------------------------------------------------------------------------------------
// 异常事件（业务规格 第 4 条：不做维修闭环，只标出哪台、哪项、持续多久；ERP 单号选填）
// ---------------------------------------------------------------------------------------------

/// 事件列表（页面含误报作废、标「误报作废」；导出不含，见 events_export）。取数与只读 API、导出同一个函数 reporting::pg::event_rows；
/// 按异常清单筛选（#12 第 11 条：ERP 单号未填/已填、状态、持续超过 X 天，见 workbench::EventListFilter；state=open 即「只看进行中」）。
/// 没选日期时默认近 31 天，还没恢复的都在内，页面上写明（工单 #86：清单随使用年头只增不减）。
fn events_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    const BASE: &str = "/events";
    let filter = pages_workbench::event_filter(req);
    let now = factory_now();
    let (scope, wanted) = (Scope::of_account(&ctx.account), filter.base_filter(true, now.date_naive()));
    let page = Page::new(req, "page", PAGE_SIZE, reporting::pg::event_count(&mut *ctx.db()?, &scope, &wanted, &now)?);
    let rows = reporting::pg::event_rows(&mut *ctx.db()?, &scope, &wanted, &now, Some((page.size, page.offset())))?;
    // 争议保留状态（#20 三期·复核分级协同块，按钮动作在 pages_review.rs）
    let disputed = crate::flag_review::pg::disputed_event_ids(&mut *ctx.db()?)?;
    let mut data = json!({
        "rows": rows, "only_open": filter.state == "open", "disputed": disputed, "lf": ListFilter::from_req(req).view(units_pg(ctx)?),
        "pager": page.view(req, BASE, "list", "条"), "here": paging::current_query(req),
    });
    pages_workbench::add_event_filter_data(&mut data, &filter);
    Ok(ctx.render("events.html", data, flash))
}

/// 异常清单导出（第 4 条：异常清单可导出，供部门去 ERP 对照核查）；沿用页面上的筛选（#12 第 11 条）。
/// 取数和生成表格在后台报表车道做（#88 ⑦，`report_jobs::handlers`），这里只登记、跳到任务页；导出审计在下载那一刻记（#11 第 1 条），
/// 条数按生成时实际写进表的算，所以不在这里填 `rows`。
fn events_export(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let filter = pages_workbench::event_filter(req);
    let query: serde_json::Map<String, Value> = req.query.iter().map(|(key, value)| (key.clone(), Value::String(value.clone()))).collect();
    let back = if filter.query_string().is_empty() { "/events".to_string() } else { format!("/events?{}", filter.query_string()) };
    let params = json!({
        "query": query, "scope_divisions": Scope::of_account(&ctx.account).divisions, "divisions": visible_divisions_pg(ctx)?,
        "back": back, "back_label": "回到异常事件",
        "audit": {
            "export_kind": crate::audit_trail::EXPORT_ABNORMAL, "unit": "条事件",
            "scope": format!("{}；未作废异常事件（筛选：{}）", ctx.account.scope_text(), filter.text_with_period()),
        },
    });
    pages_report_jobs::enqueue(ctx, crate::report_jobs::TASK_REPORT_EVENTS, params, &format!("异常事件清单（筛选：{}）", filter.text_with_period()))
}

/// 确认恢复 / 确认误报作废：events::pg 的写函数自己锁设备并做条件更新（两人同时点只成一个，另一个当场提示）。
fn event_action(ctx: &Ctx<'_>, req: &Req, event_id: i64, action: &str) -> PageResult {
    require!(ctx, "maintain_abnormal_events");
    let division: Option<String> = ctx
        .db()?
        .query_opt("SELECT division FROM abnormal_events WHERE id=$1", &[&event_id])?
        .map(|row| row.try_get(0))
        .transpose()?;
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(ctx.not_found());
    }
    let who = actor(ctx);
    let note = req.f("note");
    let result = match action {
        // ERP 单号补录：#20 三期起由 web/pages_workbench.rs 接管（行内回车即存，#12 第 11 条）
        "close" => ctx
            .write("确认异常恢复", |tx| events::pg::close_manually(tx, event_id, &who, &note))
            .map(|_| "已确认恢复，事件关闭（时长算到现在）".to_string()),
        "void" => ctx
            .write("异常事件误报作废", |tx| events::pg::void_as_false_alarm(tx, event_id, &who, &note))
            .map(|_| "已确认作废为误报，不计入异常统计（留档可查）".to_string()),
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

/// 漏检名单（已冻结结论，含被迟交改判的留痕）、当前未按时待补填清单、免检申报清单（防例外被滥用成逃检通道）。只读。
/// 三份清单共用一条筛选（归属、设备、日期），各自分页（工单 #67 ①）；没选日期时看近 31 天。
fn missing_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    const BASE: &str = "/missing";
    let now = factory_now();
    let today = now.date_naive();
    let filter = ListFilter::from_req(req);
    // 没选日期：默认近一个点检月；选了就按选的（可以查更早的）
    let period = if filter.first.is_none() && filter.last.is_none() {
        ListFilter { first: Some(today - Duration::days(MISSING_LOOKBACK_DAYS)), ..filter.clone() }
    } else {
        filter.clone()
    };
    let list = |table: &str, short: &str, extra: &str, order: &str, param: &'static str| -> anyhow::Result<(Vec<Value>, Page)> {
        let mut args = SqlArgs::new();
        let (division, team, date) = (format!("{short}.division"), format!("{short}.team"), format!("{short}.biz_date"));
        let mut clause = scope_pg(ctx, &division, &mut args);
        clause.push_str(&period.sql(&FilterColumns { division: &division, team: &team, date: &date, keyword: &["d.code", "d.name"] }, &mut args));
        let from = format!("FROM {table} {short} JOIN devices d ON d.id={short}.device_id WHERE {extra}{clause}");
        let page = Page::new(req, param, PAGE_SIZE, count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &args)?);
        let rows = query_json_pg(&mut *ctx.db()?, &format!("SELECT {short}.*, d.code, d.name {from} ORDER BY {order}{}", page.sql()), &args)?
            .into_iter()
            .map(|mut row| {
                let name = shift_name(&text_of(&row, "shift_key"));
                put(&mut row, "shift_name", Value::String(name));
                // 点检月封账后补报锁死（业务规格 第 7 条），过了就不给入口
                let open = parse_date(&text_of(&row, "biz_date")).is_some_and(|day| !crate::monthly_package::is_month_sealed(day, &now));
                put(&mut row, "backfill_open", Value::Bool(open));
                row
            })
            .collect();
        Ok((rows, page))
    };
    let (verdicts, verdict_page) = list("missed_shift_verdicts", "v", "1=1", "v.biz_date DESC, v.shift_key, v.id DESC", "vpage")?;
    let (exceptions, exception_page) = list("shift_exceptions", "x", "x.revoked_at IS NULL", "x.biz_date DESC, x.id DESC", "xpage")?;
    // 窗口已关、本班未结束（或在迟交护栏内）仍未填：只提醒待补填，不判漏检（第 7 条）
    let devices: Vec<Device> = visible_devices_pg(ctx)?;
    let device_ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let wanted: Vec<Device> = devices.into_iter().filter(|d| filter.matches_device(d)).collect();
    let (ledger, batches, batch_page) = {
        let mut db = ctx.db()?;
        // 批量免检批次概览（#11 第 4 条：免检清单显示批次号与批次概览）
        let batch_page = Page::new(req, "bpage", BATCH_PAGE_SIZE, crate::exemption_batches::pg::batch_total(&mut *db, &device_ids)?);
        let batches = crate::exemption_batches::pg::batch_overview(&mut *db, &device_ids, batch_page.size, batch_page.offset())?;
        (ledger::pg::load(&mut *db, wanted, today - Duration::days(1), today)?, batches, batch_page)
    };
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
    let pending_page = Page::new(req, "ppage", PAGE_SIZE, pending.len() as i64);
    let period_text = if filter.first.is_none() && filter.last.is_none() { format!("近 {MISSING_LOOKBACK_DAYS} 天") } else { "按所选日期".to_string() };
    let data = json!({
        "verdicts": verdicts, "verdict_pager": verdict_page.view(req, BASE, "verdicts", "条"),
        "pending": pending_page.slice(pending), "pending_pager": pending_page.view(req, BASE, "pending", "条"),
        "exceptions": exceptions, "exception_pager": exception_page.view(req, BASE, "exceptions", "条"),
        "batches": batches, "batch_pager": batch_page.view(req, BASE, "batches", "批"),
        "period_text": period_text, "lf": filter.view(units_pg(ctx)?),
    });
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
    // 与只读 API 的 /reports/* 同一个计算函数（reporting::pg::period_report，#5 第 1 条同源）
    let scope = Scope::of_account(&ctx.account);
    let report = {
        let mut db = ctx.db()?;
        let devices = reporting::pg::devices_in_period(&mut *db, &scope, first)?;
        let view = crate::pilot::pg::shift_view(&mut *db, &scope)?;
        (reporting::pg::period_report(&mut *db, &view, devices, first, last, &now)?, crate::retention::pg::notice_for(&mut *db, first)?)
    };
    let (report, retention_notice) = report;
    let division_rows: Vec<Value> = report.by_division.iter().map(|(division, t)| tally_row(division, t)).collect();
    let team_rows: Vec<Value> = report.by_team.iter().map(|((division, team), t)| tally_row(&format!("{division}·{team}"), t)).collect();
    // 有逾期/漏检/事后补报的设备（周报、月报的「列出哪台、漏了几班、逾期几班」）
    let page = Page::new(req, "page", PAGE_SIZE, report.problem_devices.len() as i64);
    let problem_pager = page.view(req, "/reports", "problems", "台");
    let problem_devices: Vec<Value> = page
        .slice(report.problem_devices.iter().collect())
        .into_iter()
        .map(|(device, t)| json!({"id": device.id, "code": device.code, "name": device.name, "t": t}))
        .collect();
    let tally = report;
    let data = json!({
        "mode": mode, "date": anchor.to_string(), "title": title, "divisions": division_rows, "teams": team_rows,
        "overall": tally_row("合计", &tally.overall), "problem_devices": problem_devices, "problem_pager": problem_pager, "retention_notice": retention_notice,
        "year": inspection_month_of(now.date_naive()).file_label()[..4].to_string(),
    });
    Ok(ctx.render("reports.html", data, None))
}

/// 矩阵页参数：设备（现在归本范围，或从本范围调出去的）连同以哪个事业部的名义看，与点检月（默认今天所在点检月）。
fn matrix_params(ctx: &Ctx<'_>, req: &Req) -> anyhow::Result<(Option<(Device, String)>, InspectionMonth)> {
    let month = req.q("month").and_then(InspectionMonth::from_file_label).unwrap_or_else(|| inspection_month_of(factory_now().date_naive()));
    let device = match req.q("device_id").and_then(|v| v.parse::<i64>().ok()) {
        Some(id) => crate::pilot::pg::device_for_matrix(&mut *ctx.db()?, &Scope::of_account(&ctx.account), id)?,
        None => None,
    };
    Ok((device, month))
}

/// 一台设备一个点检月的矩阵（只读）。调拨过的设备，不在本事业部名下的日子显示「调」（#4 第 8 条，见 [`crate::pilot::ShiftView`]）。
fn matrix_of(ctx: &Ctx<'_>, device: &Device, month: InspectionMonth) -> anyhow::Result<reporting::Matrix> {
    let mut db = ctx.db()?;
    let view = crate::pilot::pg::shift_view(&mut *db, &Scope::of_account(&ctx.account))?;
    let ledger = ledger::pg::load(&mut *db, vec![device.clone()], month.first_day, month.last_day)?;
    reporting::pg::build_matrix_from_ledger(&mut *db, &ledger, device, month, &factory_now(), &view)
}

fn matrix_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let (found, month) = matrix_params(ctx, req)?;
    let mut device = found.map(|(device, _)| device);
    if req.q("device_id").is_some() && device.is_none() {
        return Ok(ctx.not_found());
    }
    // 页面上手填的「编号」或「编号 名称」（几百台设备不用下拉一个个翻）
    let choices = visible_devices_pg(ctx)?;
    let typed = req.q("device").unwrap_or_default().to_string();
    let mut problem = None;
    if device.is_none() && !typed.is_empty() {
        match paging::pick_device(&choices, &typed) {
            Ok(found) => device = Some(found.clone()),
            Err(text) => problem = Some(("error", text)),
        }
    }
    let matrix = match &device {
        Some(device) => Some(matrix_of(ctx, device, month)?),
        None => None,
    };
    let shift_names: Vec<&str> = reporting::SUB_COLUMN_SHIFT_ORDER.iter().map(|s| s.name()).collect();
    let data = json!({
        "devices": device_options(&choices), "typed": device.as_ref().map(|d| format!("{} {}", d.code, d.name)).unwrap_or(typed), "month": month.file_label(),
        "month_label": month.label(), "matrix": matrix, "shift_names": shift_names, "legend": reporting::MATRIX_LEGEND,
        "retention_notice": crate::retention::pg::notice_for(&mut *ctx.db()?, month.first_day)?,
    });
    Ok(ctx.render("matrix.html", data, problem))
}

/// 矩阵导出（#43 第 5 条）：整月读数与生成 Excel 在后台报表车道做（`report_jobs::handlers`），这里只登记任务、跳到任务页；
/// 当前账号的范围放进参数（后台不知道是谁点的），调拨过的设备按它决定哪些班次能看。导出审计在下载那一刻记（#11 第 1 条）。
fn matrix_export(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let (Some((device, division)), month) = matrix_params(ctx, req)? else { return Ok(ctx.not_found()) };
    let scope = format!("{}；点检月 {}；设备 {}", ctx.account.scope_text(), month.label(), device.code);
    let params = json!({
        "device_id": device.id, "month": month.file_label(), "scope_divisions": Scope::of_account(&ctx.account).divisions,
        "divisions": [division], "back": format!("/matrix?device_id={}&month={}", device.id, month.file_label()), "back_label": "回到点检月矩阵",
        "audit": {"export_kind": crate::audit_trail::EXPORT_MATRIX, "scope": scope, "rows": 1, "unit": "台设备"},
    });
    pages_report_jobs::enqueue(ctx, crate::report_jobs::TASK_REPORT_MATRIX, params, &format!("点检月矩阵导出：{} {}", device.code, month.label()))
}

// ---------------------------------------------------------------------------------------------
// 摆渡导入、配置下发、拦截待处理区、队列、通知
// ---------------------------------------------------------------------------------------------

fn imports_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    require!(ctx, "view_ferry_log");
    const BASE: &str = "/imports";
    let none = SqlArgs::new();
    // 包级流水里绝大多数是几分钟一次的心跳：默认不列，要看点「连心跳一起看」
    let with_beats = req.q("beats") == Some("1");
    let only = if with_beats { "" } else { " WHERE result<>'心跳'" };
    let packages_page = Page::new(req, "page", PAGE_SIZE, {
        let mut db = ctx.db()?;
        let beats = if with_beats { crate::store::pg::list_total(&mut *db, "ferry_heartbeat_packages", None, None)? } else { 0 };
        beats + crate::store::pg::list_total(&mut *db, "ferry_imports", None, None)?
    });
    let records_page = Page::new(req, "rpage", PAGE_SIZE, crate::store::pg::list_total(&mut *ctx.db()?, "ferry_records", None, None)?);
    let (packages, records, publications, link_detail) = {
        let mut db = ctx.db()?;
        (
            query_json_pg(&mut *db, &format!("SELECT * FROM ferry_imports{only} ORDER BY id DESC{}", packages_page.sql()), &none)?,
            query_json_pg(&mut *db, &format!("SELECT * FROM ferry_records ORDER BY id DESC{}", records_page.sql()), &none)?,
            query_json_pg(&mut *db, "SELECT filename, published_at FROM config_publications ORDER BY id DESC LIMIT 10", &none)?,
            query_json_pg(&mut *db, "SELECT * FROM ferry_link WHERE id=1", &none)?.into_iter().next(),
        )
    };
    let data = json!({
        "packages": packages, "records": records, "publications": publications, "link_detail": link_detail, "with_beats": with_beats,
        "pager": packages_page.view(req, BASE, "packages", "条"), "record_pager": records_page.view(req, BASE, "records", "条"),
    });
    Ok(ctx.render("imports.html", data, flash))
}

/// 手动重发采集端配置包（平时后台按内容变化自动重发，这里给管理员一个立即重发的按钮）。
/// config_publish::pg::publish_if_changed 自己管写文件与登记（先认领、写出文件），这里不再包事务；留痕另起一个短写事务。
fn config_publish_now(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    require!(ctx, "publish_config");
    config_publish::pg::publish_if_changed(ctx.config(), &mut *ctx.db()?, &factory_now(), true)?;
    let who = actor(ctx);
    ctx.write("手动重发配置包留痕", |tx| audit_pg(tx, &who, "手动重发配置包", ""))?;
    imports_page(ctx, req, Some(("ok", "已重发采集端配置包，经摆渡到达后采集端自动接收".into())))
}

fn held_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    const BASE: &str = "/held";
    let filter = ListFilter::from_req(req);
    let mut args = SqlArgs::new();
    let mut clause = scope_pg(ctx, "h.division", &mut args);
    let columns = FilterColumns { division: "h.division", team: "d.team", date: "substr(h.held_at,1,10)", keyword: &["d.code", "d.name"] };
    clause.push_str(&filter.sql(&columns, &mut args));
    let from = format!("FROM held_records h JOIN devices d ON d.id=h.device_id WHERE 1=1{clause}");
    let page = Page::new(req, "page", PAGE_SIZE, count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &args)?);
    let rows = query_json_pg(
        &mut *ctx.db()?,
        &format!(
            "SELECT h.id, h.submission_uuid, h.record_kind, h.division, h.reason, h.held_at, h.state, h.handled_by, h.handled_at, h.handle_note, \
             d.code, d.name {from} ORDER BY (h.state='pending') DESC, h.id DESC{}",
            page.sql()
        ),
        &args,
    )?;
    let data = json!({"rows": rows, "lf": filter.view(units_pg(ctx)?), "pager": page.view(req, BASE, "list", "条"), "here": paging::current_query(req)});
    Ok(ctx.render("held.html", data, flash))
}

/// 拦截记录处理（#8 第 2 条）：放行 = 按原样入账（走完整导入流程）；作废 = 不入账、留档。
/// 并发：ferry_import::pg 的放行/作废都先锁设备，再条件更新 `state='pending'`，两人同时点只成一个，另一个当场提示「已处理过」；
/// 放行的照片先在事务外暂存、提交成功后才归位（事务体可能重跑）。
fn held_action(ctx: &Ctx<'_>, req: &Req, held_id: i64, action: &str) -> PageResult {
    require!(ctx, "handle_held_records");
    let held: Option<(String, String)> = ctx
        .db()?
        .query_opt("SELECT division, state FROM held_records WHERE id=$1", &[&held_id])?
        .map(|row| anyhow::Ok((row.try_get(0)?, row.try_get(1)?)))
        .transpose()?;
    let Some((_, state)) = held.filter(|(division, _)| ctx.account.can_see_division(division)) else {
        return Ok(ctx.not_found());
    };
    if state != "pending" {
        return held_page(ctx, req, Some(("warn", "这条已经处理过了".into())));
    }
    let note = req.f("note");
    if note.is_empty() {
        return held_page(ctx, req, Some(("error", "请填写处理说明（放行/作废的依据）".into())));
    }
    let who = actor(ctx);
    let result = match action {
        "release" => ferry_import::pg::release_held(ctx.config(), &mut *ctx.db()?, held_id, &who, &note),
        "void" => ctx
            .write("拦截记录作废", |tx| ferry_import::pg::void_held(tx, held_id, &who, &note))
            .map(|_| "已作废：该记录不入账，留档可查".to_string()),
        _ => return Ok(ctx.not_found()),
    };
    match result {
        Ok(text) => held_page(ctx, req, Some(("ok", text))),
        Err(error) => held_page(ctx, req, Some(("error", format!("没有处理：{error}")))),
    }
}

fn queue_page(ctx: &Ctx<'_>, flash: Flash) -> PageResult {
    require!(ctx, "view_queue");
    let stats = crate::worker::queue::stats(&mut *ctx.db()?)?;
    let mut lanes: Vec<Value> = [crate::worker::IMPORT_LANE, crate::worker::PHOTO_LANE]
        .iter()
        .map(|lane| json!({"name": lane.name, "kinds": lane.kinds.join("、")}))
        .collect();
    lanes.push(json!({"name": "备份", "kinds": crate::worker::BACKUP_LANE_NOTE}));
    Ok(ctx.render("queue.html", json!({"stats": stats, "lanes": lanes}), flash))
}

/// 失败任务人工重试：条件更新（只有失败状态改得动，两人同时点只放回一次）与留痕在同一个短写事务里。
fn queue_retry(ctx: &Ctx<'_>, task_id: i64) -> PageResult {
    require!(ctx, "view_queue");
    let who = actor(ctx);
    let retried = ctx.write("失败任务重试", |tx| {
        let retried = crate::worker::queue::retry_failed(tx, task_id)?;
        if retried {
            audit_pg(tx, &who, "失败任务重试", &format!("任务 {task_id}"))?;
        }
        Ok(retried)
    })?;
    if retried {
        queue_page(ctx, Some(("ok", format!("任务 {task_id} 已重新排队，由所属车道的后台进程处理"))))
    } else {
        queue_page(ctx, Some(("warn", format!("任务 {task_id} 不是失败状态，无需重试"))))
    }
}

/// 全部失败任务一次放回（工单 #64）：磁盘满、摆渡断过之后不用一条条点。
fn queue_retry_all(ctx: &Ctx<'_>) -> PageResult {
    require!(ctx, "view_queue");
    let who = actor(ctx);
    let count = ctx.write("全部失败任务重试", |tx| {
        let count = crate::worker::queue::retry_all_failed(tx)?;
        if count > 0 {
            audit_pg(tx, &who, "全部失败任务重试", &format!("{count} 个任务"))?;
        }
        Ok(count)
    })?;
    if count > 0 {
        queue_page(ctx, Some(("ok", format!("{count} 个失败任务已重新排队，由后台进程依次处理"))))
    } else {
        queue_page(ctx, Some(("warn", "没有失败任务，不用重试".to_string())))
    }
}

/// 系统内通知：设备部门与管理员看全部；事业部设备员只看本事业部的（事业部为空的只给部门/管理员）。
fn notifications_page(ctx: &Ctx<'_>, req: &Req, flash: Flash) -> PageResult {
    const BASE: &str = "/notifications";
    let filter = ListFilter::from_req(req);
    let only_open = req.q("state") == Some("open");
    let mut args = SqlArgs::new();
    let mut clause = scope_pg(ctx, "n.division", &mut args);
    let columns = FilterColumns { division: "n.division", team: "d.team", date: "substr(n.created_at,1,10)", keyword: &["d.code", "d.name", "n.title"] };
    clause.push_str(&filter.sql(&columns, &mut args));
    if only_open {
        clause.push_str(" AND n.handled_at IS NULL");
    }
    let from = format!("FROM notifications n LEFT JOIN devices d ON d.id=n.device_id WHERE 1=1{clause}");
    let page = Page::new(req, "page", PAGE_SIZE, count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &args)?);
    let rows = query_json_pg(
        &mut *ctx.db()?,
        &format!("SELECT n.*, d.code, d.name AS device_name {from} ORDER BY (n.handled_at IS NULL) DESC, n.id DESC{}", page.sql()),
        &args,
    )?;
    let data = json!({"rows": rows, "only_open": only_open, "lf": filter.view(units_pg(ctx)?), "pager": page.view(req, BASE, "list", "条"), "here": paging::current_query(req)});
    Ok(ctx.render("notifications.html", data, flash))
}

/// 标记通知已处理：条件更新（`handled_at IS NULL` 才改得动，两人同时点只成一个）与留痕在同一个短写事务里。
fn notification_handle(ctx: &Ctx<'_>, req: &Req, notice_id: i64) -> PageResult {
    require!(ctx, "handle_notifications");
    let (who, note) = (actor(ctx), req.f("note"));
    let changed = ctx.write("处理通知", |tx| {
        let changed = crate::pg::update_one(
            tx,
            "UPDATE notifications SET handled_at=$1, handled_by=$2, handle_note=$3 WHERE id=$4 AND handled_at IS NULL",
            &[&crate::store::now_text(), &who, &note, &notice_id],
        )?;
        if changed {
            audit_pg(tx, &who, "处理通知", &format!("通知 {notice_id}：{note}"))?;
        }
        Ok(changed)
    })?;
    if !changed {
        return notifications_page(ctx, req, Some(("warn", "这条通知已经处理过了（或不存在）".into())));
    }
    notifications_page(ctx, req, Some(("ok", "已标记处理".into())))
}
