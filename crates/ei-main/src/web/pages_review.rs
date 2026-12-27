//! 标红待复核页与复核动作、争议保留（主系统管理端，内网；业务规格 第 2 条，#11 第 3 条与裁定②，#4 第 7 条；#20 三期）。
//!
//! 在双端架构里的位置：采集端（外网）送来的记录经摆渡导入与照片事后校验产生标红（产生时即定风险等级），这里给设备部门与
//! 本事业部设备员看清单并复核；复核规则（谁能闭环、高危两级、抽查退回、同原因批量）全在 crate::flag_review，本文件只做
//! 「取数 → 交给模板」与「校验表单 → 调业务函数 → 当场在本页顶部给结果」。本文件只管标红与争议保留。
//!
//! 路由（接管一二期的 /flags，pages::route 先问本块）：
//!   GET  /flags[?show=pending|spot|all]   按「风险 × 原因」分档的清单（默认 pending = 当前账号要处理的）
//!   POST /flags/{id}/review               复核一条（结构化结论：确认造假 / 现场误报 快捷项 + 自由文本）
//!   POST /flags/batch-review              同原因批量复核（≤200 条，混原因拒绝）
//!   POST /flags/{id}/spot-check           设备部门抽查事业部已闭环的低/中危（认可 / 退回重核；退回后重新闭环的回到抽查清单，工单 #78①）
//!   POST /flags/{id}/dispute              标红标/解除争议保留
//!   POST /events/{id}/dispute             异常事件标/解除争议保留（异常事件页上的按钮）
//! 授权：动作按权限表；单条越权（别的事业部）一律 404。
//!
//! 接 PostgreSQL（工单 #43）：清单与复核留痕只读，用 `ctx.db()` 不开事务；每个动作一个 `ctx.write` 短写事务。
//! 并发口径在 `flag_review::pg`：复核、初核、终核、抽查都是「条件更新 + 看行数」，两人同时复核同一条只成一份、留痕一条，
//! 后到的拿到「已经有人处理过了」之类的明确提示。标红复核只改标红表，不碰点检账与事件链，不锁设备（少占写锁）；
//! 异常事件的争议保留会碰事件行，`set_event_dispute` 第一步锁该设备。被拒在事务体里作为错误返回，整体回滚后当场提示。
//! 抽查针对的是设备部门在页面上看到的那一次复核结论（工单 #78①）：抽查表单随带那次结论的闭环时刻与抽查时刻，
//! 提交时先与库里现状核对（`check_conclusion_seen_on_page`），对不上就当场说明、不抽查；口径与并发见 `flag_review::pg` 文件头。

use super::{Ctx, FilterColumns, Flash, ListFilter, Page, PageResult, Req, actor, count_pg, paging, put, query_json_pg, scope_pg, shift_name, text_of, units_pg};
use crate::flag_review::pg::ReviewError;
use crate::flag_review::{self, BATCH_REVIEW_MAX, REVIEW_CONCLUSIONS, RISK_HIGH, RISK_ORDER};
use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::scope::pg::SqlArgs;
use serde_json::{Map, Value, json};
use std::collections::HashMap;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("flags_review.html", include_str!("../../templates/flags_review.html"))];

/// 每页条数（工单 #67 ①：不再只取前 300 条）。比普通清单多放些，便于同原因一次勾一批，仍不超过一次批量的上限。
const FLAG_PAGE_SIZE: i64 = 100;
/// 地址。
const BASE: &str = "/flags";

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["flags"]) => flags_page(ctx, req, req.q("show").unwrap_or("pending"), None),
        (true, ["flags", "batch-review"]) => flag_batch_review(ctx, req),
        (true, ["flags", _, action @ ("review" | "spot-check" | "dispute")]) => match id(1) {
            Some(flag_id) => flag_action(ctx, req, flag_id, action),
            None => Ok(ctx.not_found()),
        },
        (true, ["events", _, "dispute"]) => match id(1) {
            Some(event_id) => event_dispute(ctx, req, event_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 复核被拒（给页面当场显示的说明）：在写事务体里作为错误返回，让事务整体回滚，事务外再取出说明。
#[derive(Debug)]
struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// 事务体里的复核错误 → anyhow：被拒包成 [`Refused`]；库错误原样上抛（保留 postgres 错误，`write_tx` 才认得出死锁等可重试的错）。
fn tx_error(error: ReviewError) -> anyhow::Error {
    match error {
        ReviewError::Refused(text) => Refused(text).into(),
        ReviewError::Db(error) => error,
    }
}

/// 写事务的结果：被拒取出说明（Ok(Err(说明))），其它错误照常上抛（500）。
fn refusal<T>(outcome: anyhow::Result<T>) -> anyhow::Result<Result<T, String>> {
    match outcome {
        Ok(value) => Ok(Ok(value)),
        Err(error) => match error.downcast::<Refused>() {
            Ok(refused) => Ok(Err(refused.0)),
            Err(other) => Err(other),
        },
    }
}

/// 复核动作完成后的当场提示。
fn stage_message(stage: &str) -> &'static str {
    match stage {
        flag_review::STAGE_STAFF_FIRST => "已初核（高危），等设备部门终核后闭环",
        flag_review::STAGE_DEPT_FINAL => "已终核闭环",
        _ => "已复核闭环",
    }
}

/// 风险等级在 SQL 里的排序键（高危在前）。
const RISK_RANK_SQL: &str = "CASE f.risk WHEN 'high' THEN 0 WHEN 'medium' THEN 1 ELSE 2 END";

/// 清单取数的公共部分：标红 + 设备 + 记录（事业部按记录生成时固化的归属，没有记录的按设备当前事业部，#4 第 8 条）。
const FLAG_SELECT: &str = "SELECT f.*, d.code, d.name, COALESCE(s.division, d.division) AS division, s.biz_date, s.shift_key, s.signer";
/// 同上，表与连接（数总数、按档统计也用它，口径一致）。
const FLAG_FROM: &str = "FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id";

/// 给一行补上页面要的派生字段：班次名、风险名、复核阶段、复核留痕，以及当前账号对它能做什么。
fn decorate(ctx: &Ctx<'_>, row: &mut Value, histories: &mut HashMap<i64, Vec<flag_review::ReviewStep>>) {
    let risk = text_of(row, "risk");
    let reviewed = row.get("reviewed_at").and_then(Value::as_str).map(str::to_string);
    let staff_reviewed = row.get("staff_reviewed_at").and_then(Value::as_str).map(str::to_string);
    let role = ctx.account.role.as_str();
    // 当前账号还能不能复核这条：已闭环的不能；高危已初核的事业部设备员不能（等部门终核）
    let can_review = ctx.account.can("review_flags")
        && reviewed.is_none()
        && !(role == ROLE_DIVISION_STAFF && risk == RISK_HIGH && staff_reviewed.is_some());
    let can_spot = ctx.account.can("spot_check_flags") && reviewed.is_some() && risk != RISK_HIGH;
    let review_label = match (role, risk == RISK_HIGH) {
        (ROLE_DIVISION_STAFF, true) => "初核",
        (ROLE_DEPARTMENT, true) => "终核",
        _ => "复核",
    };
    let history = row.get("id").and_then(Value::as_i64).and_then(|id| histories.remove(&id)).unwrap_or_default();
    let shift = shift_name(&text_of(row, "shift_key"));
    put(row, "shift_name", Value::String(shift));
    put(row, "risk_name", Value::String(crate::store::risk_name(&risk).into()));
    put(row, "stage", Value::String(flag_review::stage_text(&risk, reviewed.as_deref(), staff_reviewed.as_deref()).into()));
    put(row, "can_review", Value::Bool(can_review));
    put(row, "can_spot", Value::Bool(can_spot));
    put(row, "review_label", Value::String(review_label.into()));
    put(row, "history", serde_json::to_value(history).unwrap_or(Value::Null));
}

/// 整页补派生字段：复核留痕一条语句取齐，不逐条查库。
fn decorate_all(ctx: &Ctx<'_>, rows: &mut [Value]) -> anyhow::Result<()> {
    let ids: Vec<i64> = rows.iter().filter_map(|row| row.get("id").and_then(Value::as_i64)).collect();
    let mut histories = flag_review::pg::review_histories(&mut *ctx.db()?, &ids)?;
    rows.iter_mut().for_each(|row| decorate(ctx, row, &mut histories));
    Ok(())
}

/// 标红待复核清单（业务规格 第 2 条；#11 第 3 条按风险分档、同原因可批量复核）。
/// show=pending（默认）：当前账号要处理的——设备员看本事业部未闭环的（高危已初核的另列「待部门终核」），设备部门看全部未闭环的；
/// show=spot：设备部门抽查事业部已闭环的低/中危——当前这次结论还没被抽查认可的（抽查时刻为空；重新闭环时清空，
/// 所以退回后重新闭环的会回到这里，工单 #78①）；show=all：全部（含已闭环）。
/// 各档、各原因的条数由数据库按同一条件数（工单 #67 ①：以前只在取到的前 300 条里数，多了就数少了）；行按归属、设备、日期筛选并分页。
fn flags_page(ctx: &Ctx<'_>, req: &Req, show: &str, flash: Flash) -> PageResult {
    let filter = ListFilter::from_req(req);
    let mut parameters = SqlArgs::new();
    let mut clause = scope_pg(ctx, "COALESCE(s.division, d.division)", &mut parameters);
    // 没有对应记录的标红按标出当天算日期
    let columns = FilterColumns {
        division: "COALESCE(s.division, d.division)",
        team: "COALESCE(s.team, d.team)",
        date: "COALESCE(s.biz_date, substr(f.created_at,1,10))",
        keyword: &["d.code", "d.name", "s.signer"],
    };
    clause.push_str(&filter.sql(&columns, &mut parameters));
    let is_staff = ctx.account.role == ROLE_DIVISION_STAFF;
    let mut awaiting_final = Vec::new();
    let mut awaiting_pager = Value::Null;
    let (show, state_clause) = match show {
        "spot" => ("spot", " AND f.reviewed_at IS NOT NULL AND f.risk!='high' AND f.spot_checked_at IS NULL".to_string()),
        "all" => ("all", String::new()),
        _ => {
            let mut state = " AND f.reviewed_at IS NULL".to_string();
            if is_staff {
                let from = format!("{FLAG_FROM} WHERE f.reviewed_at IS NULL AND f.risk='high' AND f.staff_reviewed_at IS NOT NULL{clause}");
                let page = Page::new(req, "fpage", super::PAGE_SIZE, count_pg(ctx, &format!("SELECT COUNT(*) {from}"), &parameters)?);
                awaiting_final =
                    query_json_pg(&mut *ctx.db()?, &format!("{FLAG_SELECT} {from} ORDER BY f.created_at DESC, f.id DESC{}", page.sql()), &parameters)?;
                awaiting_pager = page.view(req, BASE, "awaiting-final", "条");
                state.push_str(" AND NOT (f.risk='high' AND f.staff_reviewed_at IS NOT NULL)");
            }
            ("pending", state)
        }
    };
    let from = format!("{FLAG_FROM} WHERE 1=1{state_clause}{clause}");
    // 每档每原因一共多少条（与下面的行同一条件）
    let mut group_totals: HashMap<(String, String, bool), i64> = HashMap::new();
    let mut counts: Map<String, Value> = RISK_ORDER.iter().map(|risk| (risk.to_string(), json!(0))).collect();
    let mut total = 0;
    for row in ctx.db()?.query(
        &format!("SELECT f.risk, f.kind, f.reviewed_at IS NOT NULL, COUNT(*) {from} GROUP BY f.risk, f.kind, f.reviewed_at IS NOT NULL"),
        &parameters.as_params(),
    )? {
        let (risk, kind, closed, count): (String, String, bool, i64) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?, row.try_get(3)?);
        total += count;
        if let Some(sum) = counts.get_mut(&risk) {
            *sum = json!(sum.as_i64().unwrap_or(0) + count);
        }
        group_totals.insert((risk, kind, closed), count);
    }
    let page = Page::new(req, "page", FLAG_PAGE_SIZE, total);
    // 排序：原因、时刻按字节序
    let mut rows = query_json_pg(
        &mut *ctx.db()?,
        &format!(
            "{FLAG_SELECT} {from} ORDER BY f.reviewed_at IS NOT NULL, {RISK_RANK_SQL}, f.kind, f.created_at DESC, f.id DESC{}",
            page.sql()
        ),
        &parameters,
    )?;
    decorate_all(ctx, &mut rows)?;
    decorate_all(ctx, &mut awaiting_final)?;
    // 按「风险 × 原因」分组（行已按是否闭环、风险、原因排好）：每组一个同原因批量复核表单（#11 第 3 条）
    let mut groups: Vec<Value> = Vec::new();
    for row in rows {
        let (risk, kind, closed) = (text_of(&row, "risk"), text_of(&row, "kind"), !text_of(&row, "reviewed_at").is_empty());
        let same_group = groups.last().is_some_and(|g| text_of(g, "risk") == risk && text_of(g, "kind") == kind && g["closed"] == json!(closed));
        if !same_group {
            let index = groups.len() + 1;
            let total = group_totals.get(&(risk.clone(), kind.clone(), closed)).copied().unwrap_or_default();
            groups.push(json!({"index": index, "risk": risk, "risk_name": crate::store::risk_name(&risk), "kind": kind, "closed": closed, "total": total, "rows": [], "reviewable": 0}));
        }
        let group = groups.last_mut().expect("刚放进去");
        if row["can_review"] == Value::Bool(true) {
            group["reviewable"] = json!(group["reviewable"].as_i64().unwrap_or(0) + 1);
        }
        group["rows"].as_array_mut().expect("数组").push(row);
    }
    // 处理完回到同一页、同一筛选：表单地址带着当前查询串；从表单来的没带 show 时补上
    let mut here = paging::current_query(req);
    if show != "pending" && req.q("show").is_none() {
        here = [here, format!("show={show}")].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("&");
    }
    let data = json!({
        "groups": groups, "show": show, "counts": counts, "awaiting_final": awaiting_final, "awaiting_pager": awaiting_pager, "is_staff": is_staff,
        "batch_max": BATCH_REVIEW_MAX, "conclusions": REVIEW_CONCLUSIONS, "lf": filter.view(units_pg(ctx)?), "pager": page.view(req, BASE, "list", "条"), "here": here,
    });
    Ok(ctx.render("flags_review.html", data, flash))
}

/// 动作完成后回到哪个视图（表单里的隐藏字段 show）。
fn show_of(req: &Req) -> String {
    let show = req.f("show");
    if show.is_empty() { req.q("show").unwrap_or("pending").to_string() } else { show }
}

/// 结构化复核结论（规格说明 Q3 口径）：快捷项必选，说明选填，存成「快捷项：说明」。
fn conclusion_of(req: &Req) -> Result<String, &'static str> {
    let conclusion = req.f("conclusion");
    if !REVIEW_CONCLUSIONS.contains(&conclusion.as_str()) {
        return Err("请选择复核结论");
    }
    let note = req.f("note");
    Ok(if note.is_empty() { conclusion } else { format!("{conclusion}：{note}") })
}

/// 抽查表单里的隐藏字段：页面上看到的那次复核结论的闭环时刻（模板 flags_review.html 写出，下同）。
const FIELD_SEEN_REVIEWED_AT: &str = "seen_reviewed_at";
/// 抽查表单里的隐藏字段：页面上看到的那次结论的抽查认可时刻（空 = 看到时还没人抽查）。
const FIELD_SEEN_SPOT_CHECKED_AT: &str = "seen_spot_checked_at";

/// 抽查前核对：设备部门在页面上看到的那次复核结论，是不是库里现在的这一次（工单 #78①）。
/// 页面打开之后、点「抽查」之前，这条可能已被别人退回并由设备员重新复核（结论换了），或已被别人抽查认可；
/// 那样的话他要认可或退回的并不是眼前这次结论，当场说明原因、不抽查，让他看过最新状态再定。
/// 表单没带这两个字段的（不是从本页表单提交的请求）不核对，按请求到达时读到的结论抽查，仍由条件更新把关。
fn check_conclusion_seen_on_page(req: &Req, flag: &flag_review::Flag) -> Result<(), String> {
    let seen_reviewed_at = req.f(FIELD_SEEN_REVIEWED_AT);
    if seen_reviewed_at.is_empty() {
        return Ok(());
    }
    let seen_spot_checked_at = Some(req.f(FIELD_SEEN_SPOT_CHECKED_AT)).filter(|moment| !moment.is_empty());
    if flag.reviewed_at.as_deref() == Some(seen_reviewed_at.as_str()) && flag.spot_checked_at == seen_spot_checked_at {
        return Ok(());
    }
    Err(flag_review::pg::conclusion_changed_reason(&seen_reviewed_at, Some(flag)))
}

/// 单条标红的动作：复核 / 抽查 / 争议保留。越权（别的事业部）404。
fn flag_action(ctx: &Ctx<'_>, req: &Req, flag_id: i64, action: &str) -> PageResult {
    let permission = if action == "spot-check" { "spot_check_flags" } else { "review_flags" };
    if !ctx.account.can(permission) {
        return Ok(ctx.forbidden());
    }
    // 锁外先读（只读，不占写锁）；读到的状态只用来定提示，真正的「还没被处理」在事务里由条件更新把关
    let Some(flag) = flag_review::pg::load_flag(&mut *ctx.db()?, flag_id)?.filter(|f| ctx.account.can_see_division(&f.division)) else {
        return Ok(ctx.not_found());
    };
    let show = show_of(req);
    let who = actor(ctx);
    let role = ctx.account.role.as_str();
    let subject = format!("{} {}", flag.device_code, flag.kind);
    let note = req.f("note");
    let outcome: anyhow::Result<String> = match action {
        "review" => match conclusion_of(req) {
            Err(text) => Err(Refused(text.into()).into()),
            Ok(conclusion) => ctx.write("标红复核", |tx| {
                flag_review::pg::review(tx, &flag, role, &who, &conclusion, 1).map(|stage| format!("{subject}：{}", stage_message(stage))).map_err(tx_error)
            }),
        },
        "spot-check" => {
            let accepted = req.f("decision") != "reopen";
            match check_conclusion_seen_on_page(req, &flag) {
                Err(text) => Err(Refused(text).into()),
                Ok(()) => ctx.write("标红抽查", |tx| {
                    flag_review::pg::spot_check(tx, &flag, &who, role, accepted, &note)
                        .map(|_| format!("{subject}：{}", if accepted { "抽查认可" } else { "已退回，重新进待复核清单" }))
                        .map_err(tx_error)
                }),
            }
        }
        _ => {
            let hold = req.f("hold") == "1";
            ctx.write("标红争议保留", |tx| {
                flag_review::pg::set_flag_dispute(tx, &flag, hold, &who, &note).map_err(tx_error)?;
                Ok(if hold {
                    format!("{subject}：已标争议保留，关联照片原图到期也不清理")
                } else {
                    let days = crate::photo_rotation::RotationPolicy::from_env().hold_release_days;
                    format!("{subject}：已解除争议保留，关联照片原图在 {days} 天后按期清理")
                })
            })
        }
    };
    match refusal(outcome)? {
        Ok(text) => flags_page(ctx, req, &show, Some(("ok", text))),
        Err(text) => flags_page(ctx, req, &show, Some(("error", text))),
    }
}

/// 同原因批量复核（#11 第 3 条）：勾选同一原因的多条，写一句结论一次处理；不同原因不许混批，一次最多 200 条。
fn flag_batch_review(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("review_flags") {
        return Ok(ctx.forbidden());
    }
    let show = show_of(req);
    let mut chosen = Vec::new();
    {
        let db = &mut *ctx.db()?;
        for value in req.f_all("flag_ids") {
            let Ok(flag_id) = value.parse::<i64>() else { continue };
            // 越权的（别的事业部）不在可选范围内，按没勾处理
            if let Some(flag) = flag_review::pg::load_flag(db, flag_id)?.filter(|f| ctx.account.can_see_division(&f.division)) {
                chosen.push(flag);
            }
        }
    }
    let note = match conclusion_of(req) {
        Ok(note) => note,
        Err(text) => return flags_page(ctx, req, &show, Some(("error", format!("未批量复核：{text}")))),
    };
    // 一个短写事务逐条条件更新：被别人抢先处理的逐条跳过（计入 skipped），不算错
    let who = actor(ctx);
    let outcome = ctx.write("标红同原因批量复核", |tx| flag_review::pg::review_batch(tx, &chosen, &ctx.account.role, &who, &note).map_err(tx_error));
    let outcome = match refusal(outcome)? {
        Ok(outcome) => outcome,
        Err(text) => return flags_page(ctx, req, &show, Some(("error", format!("未批量复核：{text}")))),
    };
    let done: Vec<String> = outcome.counts.iter().map(|(stage, count)| format!("{} {count} 条", stage_message(stage))).collect();
    let mut text = format!("同原因批量复核「{}」：{}", chosen[0].kind, if done.is_empty() { "没有可处理的".to_string() } else { done.join("，") });
    if let Some((code, reason)) = outcome.skipped.first() {
        text.push_str(&format!("；跳过 {} 条（{code}：{reason}{}）", outcome.skipped.len(), if outcome.skipped.len() > 1 { " 等" } else { "" }));
    }
    flags_page(ctx, req, &show, Some((if outcome.skipped.is_empty() { "ok" } else { "warn" }, text)))
}

/// 异常事件标/解除争议保留（#4 第 7 条）：关联故障原图跳过到期轮换，解除满 30 天后再删。
fn event_dispute(ctx: &Ctx<'_>, req: &Req, event_id: i64) -> PageResult {
    if !ctx.account.can("maintain_abnormal_events") {
        return Ok(ctx.forbidden());
    }
    let division: Option<String> = ctx.db()?.query_opt("SELECT division FROM abnormal_events WHERE id=$1", &[&event_id])?.map(|row| row.get(0));
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(ctx.not_found());
    }
    let hold = req.f("hold") == "1";
    let (who, note) = (actor(ctx), req.f("note"));
    // 碰事件行：set_event_dispute 第一步锁该设备（与事件链重算互斥）
    ctx.write("异常事件争议保留", |tx| flag_review::pg::set_event_dispute(tx, event_id, hold, &who, &note))?;
    let text = if hold { "已标争议保留：关联故障照原图到期也不清理" } else { "已解除争议保留" };
    super::events_page(ctx, req, Some(("ok", text.to_string())))
}
