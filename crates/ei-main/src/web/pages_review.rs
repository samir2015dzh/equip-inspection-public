//! 标红待复核页与复核动作、争议保留（主系统管理端，内网；业务规格 第 2 条，#11 第 3 条与裁定②，#4 第 7 条；#20 三期）。
//!
//! 在双端架构里的位置：采集端（外网）送来的记录经摆渡导入与照片事后校验产生标红（产生时即定风险等级），这里给设备部门与
//! 本事业部设备员看清单并复核；复核规则（谁能闭环、高危两级、抽查退回、同原因批量）全在 crate::flag_review，本文件只做
//! 「取数 → 交给模板」与「校验表单 → 调业务函数 → 当场在本页顶部给结果」。移植自 Python main/views_review.py 的标红与争议保留部分。
//!
//! 路由（接管一二期的 /flags，pages::route 先问本块）：
//!   GET  /flags[?show=pending|spot|all]   按「风险 × 原因」分档的清单（默认 pending = 当前账号要处理的）
//!   POST /flags/{id}/review               复核一条（结构化结论：确认造假 / 现场误报 快捷项 + 自由文本）
//!   POST /flags/batch-review              同原因批量复核（≤200 条，混原因拒绝）
//!   POST /flags/{id}/spot-check           设备部门抽查事业部已闭环的低/中危（认可 / 退回重核）
//!   POST /flags/{id}/dispute              标红标/解除争议保留
//!   POST /events/{id}/dispute             异常事件标/解除争议保留（异常事件页上的按钮）
//! 授权：动作按权限表；单条越权（别的事业部）一律 404。
//!
//! 接 PostgreSQL（工单 #43）：清单与复核留痕只读，用 `ctx.db()` 不开事务；每个动作一个 `ctx.write` 短写事务。
//! 并发口径在 `flag_review::pg`：复核、初核、终核、抽查都是「条件更新 + 看行数」，两人同时复核同一条只成一份、留痕一条，
//! 后到的拿到「已经有人处理过了」之类的明确提示。标红复核只改标红表，不碰点检账与事件链，不锁设备（少占写锁）；
//! 异常事件的争议保留会碰事件行，`set_event_dispute` 第一步锁该设备。被拒在事务体里作为错误返回，整体回滚后当场提示。

use super::{Ctx, Flash, PageResult, Req, actor, put, query_json_pg, scope_pg, shift_name, text_of};
use crate::flag_review::pg::ReviewError;
use crate::flag_review::{self, BATCH_REVIEW_MAX, REVIEW_CONCLUSIONS, RISK_HIGH, RISK_ORDER};
use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::scope::pg::SqlArgs;
use serde_json::{Map, Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("flags_review.html", include_str!("../../templates/flags_review.html"))];

/// 清单最多列出的条数（与一二期列表页一致；更多的先处理掉或按「全部」分页再看）。
const FLAG_LIST_LIMIT: i64 = 300;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["flags"]) => flags_page(ctx, req.q("show").unwrap_or("pending"), None),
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

/// 复核动作完成后的当场提示（文案沿用 Python _STAGE_MESSAGES）。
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
const FLAG_SELECT: &str = "SELECT f.*, d.code, d.name, COALESCE(s.division, d.division) AS division, s.biz_date, s.shift_key, s.signer \
     FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id";

/// 给一行补上页面要的派生字段：班次名、风险名、复核阶段、复核留痕，以及当前账号对它能做什么。
fn decorate(ctx: &Ctx<'_>, row: &mut Value) -> anyhow::Result<()> {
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
    let history = flag_review::pg::review_history(&mut *ctx.db()?, row.get("id").and_then(Value::as_i64).unwrap_or_default())?;
    let shift = shift_name(&text_of(row, "shift_key"));
    put(row, "shift_name", Value::String(shift));
    put(row, "risk_name", Value::String(crate::store::risk_name(&risk).into()));
    put(row, "stage", Value::String(flag_review::stage_text(&risk, reviewed.as_deref(), staff_reviewed.as_deref()).into()));
    put(row, "can_review", Value::Bool(can_review));
    put(row, "can_spot", Value::Bool(can_spot));
    put(row, "review_label", Value::String(review_label.into()));
    put(row, "history", serde_json::to_value(history).unwrap_or(Value::Null));
    Ok(())
}

/// 标红待复核清单（业务规格 第 2 条；#11 第 3 条按风险分档、同原因可批量复核）。
/// show=pending（默认）：当前账号要处理的——设备员看本事业部未闭环的（高危已初核的另列「待部门终核」），设备部门看全部未闭环的；
/// show=spot：设备部门抽查事业部已闭环的低/中危；show=all：全部（含已闭环）。
fn flags_page(ctx: &Ctx<'_>, show: &str, flash: Flash) -> PageResult {
    let mut parameters = SqlArgs::new();
    let clause = scope_pg(ctx, "COALESCE(s.division, d.division)", &mut parameters);
    let is_staff = ctx.account.role == ROLE_DIVISION_STAFF;
    let mut awaiting_final = Vec::new();
    let (show, state_clause) = match show {
        "spot" => ("spot", " AND f.reviewed_at IS NOT NULL AND f.risk!='high' AND f.spot_checked_at IS NULL".to_string()),
        "all" => ("all", String::new()),
        _ => {
            let mut state = " AND f.reviewed_at IS NULL".to_string();
            if is_staff {
                awaiting_final = query_json_pg(
                    &mut *ctx.db()?,
                    &format!(
                        "{FLAG_SELECT} WHERE f.reviewed_at IS NULL AND f.risk='high' AND f.staff_reviewed_at IS NOT NULL{clause} \
                         ORDER BY f.created_at COLLATE \"C\" DESC LIMIT {FLAG_LIST_LIMIT}"
                    ),
                    &parameters,
                )?;
                state.push_str(" AND NOT (f.risk='high' AND f.staff_reviewed_at IS NOT NULL)");
            }
            ("pending", state)
        }
    };
    // 排序与 SQLite 版一致：原因、时刻按字节序（COLLATE "C"）
    let rows = query_json_pg(
        &mut *ctx.db()?,
        &format!(
            "{FLAG_SELECT} WHERE 1=1{state_clause}{clause} ORDER BY f.reviewed_at IS NOT NULL, {RISK_RANK_SQL}, f.kind COLLATE \"C\", \
             f.created_at COLLATE \"C\" DESC LIMIT {FLAG_LIST_LIMIT}"
        ),
        &parameters,
    )?;
    // 按「风险 × 原因」分组（行已按风险、原因排好）：每组一个同原因批量复核表单（#11 第 3 条）
    let mut groups: Vec<Value> = Vec::new();
    let mut counts: Map<String, Value> = RISK_ORDER.iter().map(|risk| (risk.to_string(), json!(0))).collect();
    for mut row in rows {
        decorate(ctx, &mut row)?;
        let (risk, kind) = (text_of(&row, "risk"), text_of(&row, "kind"));
        if let Some(count) = counts.get_mut(&risk) {
            *count = json!(count.as_i64().unwrap_or(0) + 1);
        }
        let same_group = groups.last().is_some_and(|g| text_of(g, "risk") == risk && text_of(g, "kind") == kind);
        if !same_group {
            let index = groups.len() + 1;
            groups.push(json!({"index": index, "risk": risk, "risk_name": crate::store::risk_name(&risk), "kind": kind, "rows": [], "reviewable": 0}));
        }
        let group = groups.last_mut().expect("刚放进去");
        if row["can_review"] == Value::Bool(true) {
            group["reviewable"] = json!(group["reviewable"].as_i64().unwrap_or(0) + 1);
        }
        group["rows"].as_array_mut().expect("数组").push(row);
    }
    for row in &mut awaiting_final {
        decorate(ctx, row)?;
    }
    let data = json!({
        "groups": groups, "show": show, "counts": counts, "awaiting_final": awaiting_final, "is_staff": is_staff,
        "batch_max": BATCH_REVIEW_MAX, "conclusions": REVIEW_CONCLUSIONS,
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
            ctx.write("标红抽查", |tx| {
                flag_review::pg::spot_check(tx, &flag, &who, role, accepted, &note)
                    .map(|_| format!("{subject}：{}", if accepted { "抽查认可" } else { "已退回，重新进待复核清单" }))
                    .map_err(tx_error)
            })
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
        Ok(text) => flags_page(ctx, &show, Some(("ok", text))),
        Err(text) => flags_page(ctx, &show, Some(("error", text))),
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
            // 越权的（别的事业部）不在可选范围内，按没勾处理（与 Python 按范围查询同口径）
            if let Some(flag) = flag_review::pg::load_flag(db, flag_id)?.filter(|f| ctx.account.can_see_division(&f.division)) {
                chosen.push(flag);
            }
        }
    }
    let note = match conclusion_of(req) {
        Ok(note) => note,
        Err(text) => return flags_page(ctx, &show, Some(("error", format!("未批量复核：{text}")))),
    };
    // 一个短写事务逐条条件更新：被别人抢先处理的逐条跳过（计入 skipped），不算错
    let who = actor(ctx);
    let outcome = ctx.write("标红同原因批量复核", |tx| flag_review::pg::review_batch(tx, &chosen, &ctx.account.role, &who, &note).map_err(tx_error));
    let outcome = match refusal(outcome)? {
        Ok(outcome) => outcome,
        Err(text) => return flags_page(ctx, &show, Some(("error", format!("未批量复核：{text}")))),
    };
    let done: Vec<String> = outcome.counts.iter().map(|(stage, count)| format!("{} {count} 条", stage_message(stage))).collect();
    let mut text = format!("同原因批量复核「{}」：{}", chosen[0].kind, if done.is_empty() { "没有可处理的".to_string() } else { done.join("，") });
    if let Some((code, reason)) = outcome.skipped.first() {
        text.push_str(&format!("；跳过 {} 条（{code}：{reason}{}）", outcome.skipped.len(), if outcome.skipped.len() > 1 { " 等" } else { "" }));
    }
    flags_page(ctx, &show, Some((if outcome.skipped.is_empty() { "ok" } else { "warn" }, text)))
}

/// 异常事件标/解除争议保留（#4 第 7 条，Python views_review.abnormal_dispute）：关联故障原图跳过到期轮换，解除满 30 天后再删。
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
