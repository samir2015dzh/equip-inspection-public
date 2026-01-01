//! 操作留痕页、记录详情页的后台更正与「有疑问」（主系统管理端，内网；#11 第 1 条，业务规格 第 5 条；#20 三期「审计」块）。
//!
//! 在双端架构里的位置：管理端页面层。业务规则在 crate::audit_trail（留痕查询、导出审计）与 crate::corrections
//! （后台更正、有疑问），这里只做授权、范围校验、表单解析与当场提示。
//!   - GET  /audit                      操作留痕（audit_log）+ 导出审计（export_audit），只读，权限 view_audit；
//!   - POST /records/<id>/correct       后台更正，权限 correct_records（本事业部设备员 / 设备部门 / 管理员）；
//!   - POST /records/<id>/query         标「有疑问」，权限 query_records（设备部门 / 设备员）；
//!   - POST /queries/<id>/resolve       疑问跟进完毕，权限 query_records；
//!   - 记录详情页（pages::record_detail）经 `record_detail_extras` 取更正留痕、疑问与更正窗口；
//!     点检记录列表（pages::records_page）经 `OPEN_QUERY_FILTER` 筛「有疑问（未跟进）」。
//! 越权一律 404（记录不在本账号事业部范围内，不暴露存在与否）；没有该项权限 403。
//!
//! 路由挂点：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。

use super::{Ctx, PageResult, Req, actor, query_json, record_detail};
use crate::audit_trail::{AUDIT_PAGE_LIMIT, EXPORT_KINDS, audit_rows, export_rows};
use crate::corrections::{self, CorrectionRefused, ItemInput, SubmissionHead};
use ei_core::calendar::factory_now;
use ei_core::item_rules::Status;
use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlValue;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[
    ("audit.html", include_str!("../../templates/audit.html")),
    ("record_audit_part.html", include_str!("../../templates/record_audit_part.html")),
];

/// 点检记录列表「只看有疑问（未跟进）」的筛选条件（s = submissions）。
pub(super) const OPEN_QUERY_FILTER: &str = " AND EXISTS (SELECT 1 FROM record_queries q WHERE q.submission_id=s.id AND q.resolved_at IS NULL)";
/// 点检记录列表每行「有疑问」标记的取值列。
pub(super) const OPEN_QUERY_COLUMN: &str = "EXISTS (SELECT 1 FROM record_queries q WHERE q.submission_id=s.id AND q.resolved_at IS NULL) AS open_query";

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    match (post, segments) {
        (false, ["audit"]) => Some(audit_page(ctx, req)),
        (true, ["records", _, "correct"]) => id(1).map(|submission_id| correct(ctx, req, submission_id)),
        (true, ["records", _, "query"]) => id(1).map(|submission_id| raise_query(ctx, req, submission_id)),
        (true, ["queries", _, "resolve"]) => id(1).map(|query_id| resolve_query(ctx, req, query_id)),
        _ => None,
    }
}

/// 操作留痕页（#11 第 1 条）：只读，不提供任何修改入口。
fn audit_page(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("view_audit") {
        return Ok(ctx.forbidden());
    }
    let keyword = req.q("q").map(str::trim).unwrap_or_default().to_string();
    let who = req.q("actor").map(str::trim).unwrap_or_default().to_string();
    let kind = req.q("kind").unwrap_or_default().to_string();
    let kind_filter = EXPORT_KINDS.contains(&kind.as_str()).then_some(kind.as_str());
    let non_empty = |text: &str| (!text.is_empty()).then(|| text.to_string());
    let audit = audit_rows(&ctx.conn, non_empty(&keyword).as_deref(), non_empty(&who).as_deref(), AUDIT_PAGE_LIMIT)?;
    let exports = export_rows(&ctx.conn, kind_filter, non_empty(&who).as_deref(), AUDIT_PAGE_LIMIT)?;
    let data = json!({
        "audit": audit, "exports": exports, "keyword": keyword, "actor": who, "kind": kind, "kinds": EXPORT_KINDS,
        "limit": AUDIT_PAGE_LIMIT,
    });
    Ok(ctx.render("audit.html", data, None))
}

/// 取记录头信息并校验范围：不存在或不在本账号事业部范围内都回 None（调用方回 404）。
fn visible_submission(ctx: &Ctx<'_>, submission_id: i64) -> anyhow::Result<Option<SubmissionHead>> {
    let division: Option<String> =
        ctx.conn.query_row("SELECT division FROM submissions WHERE id=?", [submission_id], |row| row.get(0)).optional()?;
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(None);
    }
    Ok(corrections::submission_head(&ctx.conn, submission_id)?)
}

/// 把业务拒绝（CorrectionRefused）转成页面提示文字；其它错误照常上抛（500）。
fn refusal_text(error: anyhow::Error) -> anyhow::Result<String> {
    match error.downcast::<CorrectionRefused>() {
        Ok(refused) => Ok(refused.0),
        Err(other) => Err(other),
    }
}

/// 把更正表单（status_<编号>、value_<编号>、note_<编号>）读成新值；表单里没有的项保持原值（与 Python parse_correction_form 同口径）。
fn parse_correction_form(ctx: &Ctx<'_>, req: &Req, submission_id: i64) -> anyhow::Result<BTreeMap<i64, ItemInput>> {
    let field = |key: String| req.form.iter().find(|(k, _)| *k == key).map(|(_, v)| v.trim().to_string());
    let mut statement = ctx.conn.prepare("SELECT item_id, value, note FROM submission_items WHERE submission_id=? AND item_id IS NOT NULL ORDER BY id")?;
    let items: Vec<(i64, String, String)> = statement.query_map([submission_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_, _>>()?;
    Ok(items
        .into_iter()
        .map(|(item_id, value, note)| {
            let status = if field(format!("status_{item_id}")).as_deref() == Some(Status::Abnormal.key()) { Status::Abnormal } else { Status::Normal };
            let input = ItemInput {
                status,
                value: field(format!("value_{item_id}")).unwrap_or(value),
                note: field(format!("note_{item_id}")).unwrap_or(note),
            };
            (item_id, input)
        })
        .collect())
}

/// 后台更正（业务规格 第 5 条）：成功跳到新版本详情并当场提示；拒绝回原记录详情并当场提示原因。
fn correct(ctx: &Ctx<'_>, req: &Req, submission_id: i64) -> PageResult {
    if !ctx.account.can("correct_records") {
        return Ok(ctx.forbidden());
    }
    if visible_submission(ctx, submission_id)?.is_none() {
        return Ok(ctx.not_found());
    }
    let new_values = parse_correction_form(ctx, req, submission_id)?;
    match corrections::correct_record(&ctx.conn, submission_id, &new_values, &req.f("reason"), &actor(ctx), &factory_now()) {
        Ok(new_id) => record_detail(
            ctx,
            new_id,
            Some(("ok", "已更正：生成了新版本，原值/新值/更正人/原因已留痕；涉及正常↔异常的项已重算异常事件".into())),
        ),
        Err(error) => record_detail(ctx, submission_id, Some(("error", format!("未更正：{}", refusal_text(error)?)))),
    }
}

/// 标「有疑问」（#4 第 2 条③）：不阻塞统计，供复核跟进。
fn raise_query(ctx: &Ctx<'_>, req: &Req, submission_id: i64) -> PageResult {
    if !ctx.account.can("query_records") {
        return Ok(ctx.forbidden());
    }
    let Some(head) = visible_submission(ctx, submission_id)? else { return Ok(ctx.not_found()) };
    match corrections::raise_query(&ctx.conn, &head, &req.f("note"), &actor(ctx)) {
        Ok(_) => record_detail(ctx, submission_id, Some(("ok", "已标记「有疑问」，可在点检记录页「只看有疑问」里跟进".into()))),
        Err(error) => record_detail(ctx, submission_id, Some(("error", refusal_text(error)?))),
    }
}

/// 疑问跟进完毕：写跟进结论（只能写一次）。
fn resolve_query(ctx: &Ctx<'_>, req: &Req, query_id: i64) -> PageResult {
    if !ctx.account.can("query_records") {
        return Ok(ctx.forbidden());
    }
    let submission_id: Option<i64> =
        ctx.conn.query_row("SELECT submission_id FROM record_queries WHERE id=?", [query_id], |row| row.get(0)).optional()?;
    let Some(submission_id) = submission_id else { return Ok(ctx.not_found()) };
    if visible_submission(ctx, submission_id)?.is_none() {
        return Ok(ctx.not_found());
    }
    match corrections::resolve_query(&ctx.conn, query_id, &req.f("resolution"), &actor(ctx)) {
        Ok(()) => record_detail(ctx, submission_id, Some(("ok", "疑问已跟进完毕".into()))),
        Err(error) => record_detail(ctx, submission_id, Some(("error", refusal_text(error)?))),
    }
}

/// 记录详情页的附加数据（放在 audit 键下）：本班更正留痕、本班疑问、能否后台更正及不能的原因。
pub(super) fn record_detail_extras(ctx: &Ctx<'_>, submission_id: i64) -> anyhow::Result<Value> {
    let Some(head) = corrections::submission_head(&ctx.conn, submission_id)? else { return Ok(Value::Null) };
    let shift_keys = [SqlValue::Integer(head.device_id), SqlValue::Text(head.biz_date.clone()), SqlValue::Text(head.shift_key.clone())];
    let corrections_rows = query_json(
        &ctx.conn,
        "SELECT kind, corrector, reason, corrected_at, changes FROM record_corrections WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY id",
        &shift_keys,
    )?;
    let queries = query_json(
        &ctx.conn,
        "SELECT id, note, raised_by, raised_at, resolved_by, resolved_at, resolution FROM record_queries WHERE submission_id IN \
         (SELECT id FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=?) ORDER BY id",
        &shift_keys,
    )?;
    Ok(json!({
        "corrections": corrections_rows,
        "queries": queries,
        "is_current": head.record_state == "current",
        "correction_problem": corrections::correction_window_problem(&head, &factory_now()),
    }))
}
