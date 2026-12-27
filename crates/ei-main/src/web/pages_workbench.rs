//! 设备员一屏待办工作台与相关动作的管理端页面（主系统，内网）——#12 第 9、10、11 条与 #8 第 4 条三期补强（#20 工作台块）。
//!
//! 在双端架构里的位置：管理端首页「/」由本块接管：最上面五张待办卡（数据见 workbench.rs），下面保留一二期的今日完成情况
//! 与备份告警（pages::dashboard_data，模板 dashboard.html 里 include 本块的 workbench_cards.html）。本块另有：
//!   - 到期提醒行上的「按期恢复在用」确认与「一键延期 1/3/7 天」（#12 第 10 条）；
//!   - 异常清单 ERP 单号行内补录（#12 第 11 条）：页内脚本带 `X-Requested-With: fetch` 后台提交，回 JSON、当场在该行显示结果、
//!     不刷新不丢筛选；没有脚本时整页提交，回到原筛选下的清单并在顶部提示；清单筛选的取数与导出在 pages.rs 的异常事件处理里；
//!   - 摆渡「立即导入」：只把收件箱里的包登记进导入车道，导入由后台进程做，网页请求不等；
//!   - /queue.json：队列状态的机器可读版（压测统计队列消化时长用）。
//!
//! 路由挂点：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。
//! 授权：动作按权限表；事业部设备员越权一律 404（不暴露存在与否）。
//!
//! 接 PostgreSQL（工单 #43）：首页五张卡只读，放在一个只读的可重复读事务里取（同一快照，不占写锁）；
//! 确认按期结束、一键延期、ERP 单号补录各一个 `ctx.write` 短写事务，`workbench::pg` 里第一步锁设备、条件更新看行数：
//! 两人同时延期只延一次、同时确认只记一次，后到的当场提示「已被处理，请刷新」；立即导入每个包一个短事务登记（不导入）。

use super::{Ctx, Page, PageResult, Req};
use crate::devices;
use crate::scope::Scope;
use crate::workbench::{self, ERP_FILTERS, EXTEND_DAY_CHOICES, EventListFilter, STATE_FILTERS};
use postgres::IsolationLevel;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use ei_core::calendar::factory_now;
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("workbench_cards.html", include_str!("../../templates/workbench_cards.html"))];

/// 页内脚本后台提交时带的请求头（值为 fetch）：回 JSON 而不是整页。
const FETCH_HEADER: &str = "x-requested-with";

/// 首页「即将到期的免检」每页台数。
const EXPIRING_PAGE_SIZE: i64 = 10;
/// 首页提醒里最多点名几台，其余给总数和去处。
const REMINDER_NAMES: usize = 10;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let number = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, []) => home(ctx, req, None),
        (true, ["devices", _, "status-periods", _, action @ ("confirm-end" | "extend")]) => match (number(1), number(3)) {
            (Some(device_id), Some(period_id)) => exemption_action(ctx, req, device_id, period_id, action),
            _ => Ok(ctx.not_found()),
        },
        (true, ["ferry", "import-now"]) => ferry_import_now(ctx, req),
        (false, ["queue.json"]) => queue_json(ctx),
        (true, ["events", _, "erp"]) => match number(1) {
            Some(event_id) => erp_save(ctx, req, event_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 首页：一屏待办（#12 第 9、10 条）+ 今日完成情况与备份告警（一二期首页内容保留在下方）。
fn home(ctx: &Ctx<'_>, req: &Req, flash: Option<(&str, String)>) -> PageResult {
    let now = factory_now();
    let (first, last) = workbench::shift_reminder_span(&now);
    // 先取可见设备（它自己借连接），再借连接开只读事务：判定数据只载一次，五张卡与完成情况出自同一快照（工单 #70 ③），只读事务不占写锁
    let devices = super::visible_devices_pg(ctx)?;
    let (ledger, todo) = {
        let mut db = ctx.db()?;
        let mut snapshot = db.build_transaction().isolation_level(IsolationLevel::RepeatableRead).read_only(true).start()?;
        let ledger = crate::ledger::pg::load(&mut snapshot, devices, first.min(now.date_naive()), last.max(now.date_naive()))?;
        let todo = workbench::pg::build_from_ledger(&mut snapshot, &Scope::of_account(&ctx.account), &ledger, &now, ctx.account.can("view_queue"))?;
        snapshot.commit()?;
        (ledger, todo)
    };
    let mut data = super::dashboard_data(ctx, req, &ledger, now)?;
    let mut todo = todo;
    // 几十上百台时不整段列出来（工单 #67 ②）：每个事业部几台 + 头几台，全部名单在「漏检与免检」页按条件查；即将到期的分页
    let expiring_total = todo.expiring.len();
    let page = Page::new(req, "epage", EXPIRING_PAGE_SIZE, expiring_total as i64);
    todo.expiring = page.slice(std::mem::take(&mut todo.expiring));
    super::put(&mut data, "expiring_total", json!(expiring_total));
    super::put(&mut data, "expiring_pager", page.view(req, "/", "expiring-exemptions", "台"));
    super::put(&mut data, "remind_max", json!(REMINDER_NAMES));
    super::put(&mut data, "todo", serde_json::to_value(todo)?);
    super::put(&mut data, "missing_hours", json!(super::pages_sheets::recent_missing_hours(ctx)?));
    super::put(&mut data, "extend_day_choices", json!(EXTEND_DAY_CHOICES));
    Ok(ctx.render("dashboard.html", data, flash))
}

/// 到期提醒行上的两个动作（#12 第 10 条）：confirm-end「按期恢复在用」确认 / extend「一键延期」。处理完回首页当场提示。
fn exemption_action(ctx: &Ctx<'_>, req: &Req, device_id: i64, period_id: i64, action: &str) -> PageResult {
    let Some(device) = devices::pg::get_device(&mut *ctx.db()?, device_id)?.filter(|d| ctx.account.can_see_division(&d.division)) else {
        return Ok(ctx.not_found());
    };
    if !ctx.account.can("set_device_status") {
        return Ok(ctx.forbidden());
    }
    let today = factory_now().date_naive();
    let Some(period) = workbench::pg::active_dated_exemption(&mut *ctx.db()?, device.id, period_id, today)? else {
        return Ok(ctx.not_found());
    };
    // 按页面上看到的止期办（工单 #99）：打开页面之后别人已经延过期的，再点一次不能在新止期上又加几天、也不能把新止期当成确认过
    let seen = req.f("seen_last_day");
    if seen != period.last_day.to_string() {
        let text = format!("没有办理：{} 的免检止期现在是 {}，与你打开页面时看到的（{seen}）不同，请按下面最新的重新操作", device.code, period.last_day);
        return home(ctx, req, Some(("error", text)));
    }
    let who = super::actor(ctx);
    if action == "confirm-end" {
        // 锁设备 + 条件更新（止期仍是页面上看到的、没收口、没确认过）：没改到就是已被别人处理
        let outcome = ctx.write("确认免检按期结束", |tx| workbench::pg::confirm_exemption_end(tx, &period, &device.code, &who));
        return match refusal(outcome)? {
            Ok(text) => home(ctx, req, Some(("ok", text))),
            Err(text) => home(ctx, req, Some(("error", format!("没有确认：{text}")))),
        };
    }
    let days = req.f("days").parse::<i64>().unwrap_or(0);
    if !EXTEND_DAY_CHOICES.contains(&days) {
        return home(ctx, req, Some(("error", "延期天数不对：只能延 1、3、7 天；更长的请进设备详情页重新设定".into())));
    }
    // 锁设备 + 条件更新：两人同时点延期只延一次（不叠加），配置重发任务在同一事务里登记
    let outcome = ctx.write("免检一键延期", |tx| workbench::pg::extend_exemption(tx, &period, days, &device.code, &who));
    match refusal(outcome)? {
        Ok(new_last) => home(ctx, req, Some(("ok", format!("{} 的{}免检延期 {days} 天，至 {new_last}；采集端配置随后自动重发", device.code, period.status)))),
        Err(text) => home(ctx, req, Some(("error", format!("没有延期：{text}")))),
    }
}

/// 「立即导入」：只把收件箱里的包登记进导入车道（很快），导入本身由后台进程做，请求不等（#2）。
/// 只是提前触发后台本来每几秒就会做的收件，任何登录账号都可点；结果只报条数，不泄露其他事业部内容。
fn ferry_import_now(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    // 每个包一个短事务登记导入任务（按包名去重），不在请求里导入
    let added = crate::ferry_import::pg::collect_inbox(ctx.config(), &mut *ctx.db()?)?;
    let stats = crate::worker::queue::stats(&mut *ctx.db()?)?;
    let waiting = stats.pending + stats.running;
    home(ctx, req, Some(("ok", format!("已收件 {added} 个新包，后台队列里共 {waiting} 个任务待处理，导入通常在几秒内完成，刷新本页即可看到。"))))
}

/// 队列状态的机器可读版（压测脚本统计队列消化时长用）：队列计数 + 已导入包数、已入账记录条数、未处理照片数。
fn queue_json(ctx: &Ctx<'_>) -> PageResult {
    if !ctx.account.can("view_queue") {
        return Ok(ctx.forbidden());
    }
    // 只读：一条连接借用里取齐
    let db = &mut *ctx.db()?;
    let mut stats = serde_json::to_value(crate::worker::queue::stats(db)?)?;
    let mut count = |sql: &str| -> anyhow::Result<i64> { Ok(db.query_one(sql, &[])?.try_get(0)?) };
    super::put(&mut stats, "imported_packages", json!(count("SELECT COUNT(*) FROM ferry_imports WHERE result IN ('导入','部分导入')")?));
    // #8 起一个摆渡包可装多条记录：压测按「已入账的记录条数」判断本批是否导完，包数对不上提交份数
    super::put(&mut stats, "imported_records", json!(count("SELECT COUNT(*) FROM ferry_records WHERE result='入账'")?));
    super::put(&mut stats, "unprocessed_photos", json!(count("SELECT COUNT(*) FROM photo_files WHERE processed_at IS NULL")?));
    Ok(axum::Json(stats).into_response())
}

/// 异常清单的筛选条件（查询参数 erp / state / min_days，加上各清单共用的归属、设备、日期，工单 #67 ①）。
pub(super) fn event_filter(req: &Req) -> EventListFilter {
    EventListFilter::with_unit(|key| req.q(key).map(str::to_string))
}

/// 异常清单页的筛选数据（筛选表单、筛选说明、带回筛选的查询串）。
pub(super) fn add_event_filter_data(data: &mut Value, filter: &EventListFilter) {
    let options = |table: &[(&str, &str)]| -> Value { table.iter().map(|(value, label)| json!({"value": value, "label": label})).collect() };
    super::put(data, "filter", serde_json::to_value(filter).unwrap_or(Value::Null));
    super::put(data, "filter_text", json!(filter.text()));
    super::put(data, "default_period", json!(filter.default_period_text()));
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
    let division: Option<String> =
        ctx.db()?.query_opt("SELECT division FROM abnormal_events WHERE id=$1 AND state<>'retracted'", &[&event_id])?.map(|row| row.get(0));
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(if by_script { reply(StatusCode::NOT_FOUND, false, "", "没有保存：没有这条异常事件，或不在当前账号的事业部范围内") } else { ctx.not_found() });
    }
    // 锁设备后在锁下重读原值再写（留痕「原值 → 新值」都是真实的上一个值）
    let (input, who) = (req.f("erp_order"), super::actor(ctx));
    match ctx.write("补录 ERP 单号", |tx| workbench::pg::save_erp_order(tx, event_id, &input, &who)) {
        Ok((_, erp_order, message)) if by_script => Ok(reply(StatusCode::OK, true, &erp_order, &message)),
        Ok((_, _, message)) => super::events_page(ctx, req, Some(("ok", message))),
        Err(error) if by_script => Ok(reply(StatusCode::OK, false, "", &format!("没有保存：{error}"))),
        Err(error) => super::events_page(ctx, req, Some(("error", format!("没有保存：{error}")))),
    }
}

/// 写事务的结果分两类：业务上没办成（条件更新没改到、已被别人处理等，错误链里没有库错误）取出说明当场提示；
/// 库错误照常上抛（500，页面统一说明「没有保存任何改动」）。
fn refusal<T>(outcome: anyhow::Result<T>) -> anyhow::Result<Result<T, String>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(error) if error.chain().any(|cause| cause.downcast_ref::<postgres::Error>().is_some()) => Err(error),
        Err(error) => Ok(Err(error.to_string())),
    }
}
