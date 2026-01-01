//! 设备员一屏待办工作台与相关动作的管理端页面（主系统，内网）——#12 第 9、10、11 条与 #8 第 4 条三期补强（#20 工作台块）。
//!
//! 在双端架构里的位置：管理端首页「/」由本块接管：最上面五张待办卡（数据见 workbench.rs），下面保留一二期的今日完成情况
//! 与备份告警（pages::dashboard_data，模板 dashboard.html 里 include 本块的 workbench_cards.html）。本块另有：
//!   - 到期提醒行上的「按期恢复在用」确认与「一键延期 1/3/7 天」（#12 第 10 条）；
//!   - 异常清单 ERP 单号行内补录（#12 第 11 条）：页内脚本带 `X-Requested-With: fetch` 后台提交，回 JSON、当场在该行显示结果、
//!     不刷新不丢筛选；没有脚本时整页提交，回到原筛选下的清单并在顶部提示；清单筛选的取数与导出在 pages.rs 的异常事件处理里；
//!   - 摆渡「立即导入」：只把收件箱里的包登记进导入车道，导入由后台进程做，网页请求不等（Python views_monitoring.py ferry_import_now）；
//!   - /queue.json：队列状态的机器可读版（压测统计队列消化时长用）。
//!
//! 路由挂点：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。
//! 授权：动作按权限表；事业部设备员越权一律 404（不暴露存在与否）。

use super::{Ctx, PageResult, Req};
use crate::devices;
use crate::scope::Scope;
use crate::workbench::{self, ERP_FILTERS, EXTEND_DAY_CHOICES, EventListFilter, STATE_FILTERS};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ei_core::calendar::factory_now;
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("workbench_cards.html", include_str!("../../templates/workbench_cards.html"))];

/// 页内脚本后台提交时带的请求头（值为 fetch）：回 JSON 而不是整页（与 Python 版同口径）。
const FETCH_HEADER: &str = "x-requested-with";

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let number = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, []) => home(ctx, None),
        (true, ["devices", _, "status-periods", _, action @ ("confirm-end" | "extend")]) => match (number(1), number(3)) {
            (Some(device_id), Some(period_id)) => exemption_action(ctx, req, device_id, period_id, action),
            _ => Ok(ctx.not_found()),
        },
        (true, ["ferry", "import-now"]) => ferry_import_now(ctx),
        (false, ["queue.json"]) => queue_json(ctx),
        (true, ["events", _, "erp"]) => match number(1) {
            Some(event_id) => erp_save(ctx, req, event_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 首页：一屏待办（#12 第 9、10 条）+ 今日完成情况与备份告警（一二期首页内容保留在下方）。
fn home(ctx: &Ctx<'_>, flash: Option<(&str, String)>) -> PageResult {
    let mut data = super::dashboard_data(ctx)?;
    let todo = workbench::build(&ctx.conn, &Scope::of_account(&ctx.account), super::visible_devices(ctx)?, &factory_now(), ctx.account.can("view_queue"))?;
    super::put(&mut data, "todo", serde_json::to_value(todo)?);
    super::put(&mut data, "extend_day_choices", json!(EXTEND_DAY_CHOICES));
    Ok(ctx.render("dashboard.html", data, flash))
}

/// 到期提醒行上的两个动作（#12 第 10 条）：confirm-end「按期恢复在用」确认 / extend「一键延期」。处理完回首页当场提示。
fn exemption_action(ctx: &Ctx<'_>, req: &Req, device_id: i64, period_id: i64, action: &str) -> PageResult {
    let Some(device) = devices::get_device(&ctx.conn, device_id)?.filter(|d| ctx.account.can_see_division(&d.division)) else {
        return Ok(ctx.not_found());
    };
    if !ctx.account.can("set_device_status") {
        return Ok(ctx.forbidden());
    }
    let today = factory_now().date_naive();
    let Some(period) = workbench::active_dated_exemption(&ctx.conn, device.id, period_id, today)? else {
        return Ok(ctx.not_found());
    };
    let who = super::actor(ctx);
    if action == "confirm-end" {
        let text = workbench::confirm_exemption_end(&ctx.conn, &period, &device.code, &who)?;
        return home(ctx, Some(("ok", text)));
    }
    let days = req.f("days").parse::<i64>().unwrap_or(0);
    if !EXTEND_DAY_CHOICES.contains(&days) {
        return home(ctx, Some(("error", "延期天数不对：只能延 1、3、7 天；更长的请进设备详情页重新设定".into())));
    }
    let transaction = ctx.conn.unchecked_transaction()?;
    let new_last = workbench::extend_exemption(&transaction, &period, days, &device.code, &who)?;
    transaction.commit()?;
    home(ctx, Some(("ok", format!("{} 的{}免检延期 {days} 天，至 {new_last}；采集端配置随后自动重发", device.code, period.status))))
}

/// 「立即导入」：只把收件箱里的包登记进导入车道（很快），导入本身由后台进程做，请求不等（#2）。
/// 只是提前触发后台本来每几秒就会做的收件，任何登录账号都可点；结果只报条数，不泄露其他事业部内容。
fn ferry_import_now(ctx: &Ctx<'_>) -> PageResult {
    let added = crate::ferry_import::collect_inbox(ctx.config(), &ctx.conn)?;
    let stats = ei_core::task_queue::stats(&ctx.conn)?;
    let waiting = stats.pending + stats.running;
    home(ctx, Some(("ok", format!("已收件 {added} 个新包，后台队列里共 {waiting} 个任务待处理，导入通常在几秒内完成，刷新本页即可看到。"))))
}

/// 队列状态的机器可读版（压测脚本统计队列消化时长用）：队列计数 + 已导入包数、已入账记录条数、未处理照片数。
fn queue_json(ctx: &Ctx<'_>) -> PageResult {
    if !ctx.account.can("view_queue") {
        return Ok(ctx.forbidden());
    }
    let count = |sql: &str| -> rusqlite::Result<i64> { ctx.conn.query_row(sql, [], |row| row.get(0)) };
    let mut stats = serde_json::to_value(ei_core::task_queue::stats(&ctx.conn)?)?;
    super::put(&mut stats, "imported_packages", json!(count("SELECT COUNT(*) FROM ferry_imports WHERE result IN ('导入','部分导入')")?));
    // #8 起一个摆渡包可装多条记录：压测按「已入账的记录条数」判断本批是否导完，包数对不上提交份数
    super::put(&mut stats, "imported_records", json!(count("SELECT COUNT(*) FROM ferry_records WHERE result='入账'")?));
    super::put(&mut stats, "unprocessed_photos", json!(count("SELECT COUNT(*) FROM photo_files WHERE processed_at IS NULL")?));
    Ok(axum::Json(stats).into_response())
}

/// 异常清单的筛选条件（查询参数 erp / state / min_days）。
pub(super) fn event_filter(req: &Req) -> EventListFilter {
    EventListFilter::from_query(|key| req.q(key).map(str::to_string))
}

/// 异常清单页的筛选数据（筛选表单、筛选说明、带回筛选的查询串）。
pub(super) fn add_event_filter_data(data: &mut Value, filter: &EventListFilter) {
    let options = |table: &[(&str, &str)]| -> Value { table.iter().map(|(value, label)| json!({"value": value, "label": label})).collect() };
    super::put(data, "filter", serde_json::to_value(filter).unwrap_or(Value::Null));
    super::put(data, "filter_text", json!(filter.text()));
    super::put(data, "filter_query", json!(filter.query_string()));
    super::put(data, "erp_filters", options(&ERP_FILTERS));
    super::put(data, "state_filters", options(&STATE_FILTERS));
}

/// 行内补录 ERP 单号（#12 第 11 条）：页内脚本后台提交回 JSON {ok, erp_order, message}，结果当场显示在该行；
/// 没有脚本时整页提交，回到原筛选下的清单（表单地址带着筛选查询串）。清空回车 = 删除，留痕原值 → 新值。
fn erp_save(ctx: &Ctx<'_>, req: &Req, event_id: i64) -> PageResult {
    let by_script = req.header(FETCH_HEADER) == Some("fetch");
    let reply = |status: StatusCode, ok: bool, erp_order: &str, message: &str| -> Response {
        (status, axum::Json(json!({"ok": ok, "erp_order": erp_order, "message": message}))).into_response()
    };
    if !ctx.account.can("maintain_abnormal_events") {
        return Ok(if by_script { reply(StatusCode::FORBIDDEN, false, "", "没有保存：当前账号没有维护异常事件的权限") } else { ctx.forbidden() });
    }
    let division: Option<String> = rusqlite::OptionalExtension::optional(ctx.conn.query_row(
        "SELECT division FROM abnormal_events WHERE id=? AND state!='retracted'",
        [event_id],
        |row| row.get(0),
    ))?;
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(if by_script { reply(StatusCode::NOT_FOUND, false, "", "没有保存：没有这条异常事件，或不在当前账号的事业部范围内") } else { ctx.not_found() });
    }
    match workbench::save_erp_order(&ctx.conn, event_id, &req.f("erp_order"), &super::actor(ctx)) {
        Ok((_, erp_order, message)) if by_script => Ok(reply(StatusCode::OK, true, &erp_order, &message)),
        Ok((_, _, message)) => super::events_page(ctx, req, Some(("ok", message))),
        Err(error) if by_script => Ok(reply(StatusCode::OK, false, "", &format!("没有保存：{error}"))),
        Err(error) => super::events_page(ctx, req, Some(("error", format!("没有保存：{error}")))),
    }
}
