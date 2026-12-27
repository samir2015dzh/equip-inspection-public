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
//!
//! 接 PostgreSQL（工单 #43）：读用 `ctx.db()`（只读查询不开事务）；更正、疑问、跟进各走一个 `ctx.write` 短写事务，
//! 并发口径在 `corrections::pg`：更正锁设备、锁下重读底版仍是当前版（两人同时更正同一版只成一份）；跟进是条件更新只成一次。
//! 业务拒绝（CorrectionRefused）从事务体里以错误返回，事务整体回滚，页面再取出说明当场提示。

use super::{PAGE_SIZE, Page, Ctx, PageResult, Req, actor, query_json_pg, record_detail};
use crate::audit_trail::EXPORT_KINDS;
use crate::corrections::{self, CorrectionRefused, ItemInput, SubmissionHead};
use crate::scope::pg::SqlArgs;
use ei_core::calendar::factory_now;
use ei_core::item_rules::Status;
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
    let (keyword_filter, who_filter) = (non_empty(&keyword), non_empty(&who));
    let (keyword_filter, who_filter) = (keyword_filter.as_deref(), who_filter.as_deref());
    let (audit, audit_page, exports, export_page) = {
        let db = &mut *ctx.db()?;
        let audit_page = Page::new(req, "page", PAGE_SIZE, crate::audit_trail::pg::audit_total(db, keyword_filter, who_filter)?);
        let export_page = Page::new(req, "epage", PAGE_SIZE, crate::audit_trail::pg::export_total(db, kind_filter, who_filter)?);
        (
            crate::audit_trail::pg::audit_rows(db, keyword_filter, who_filter, PAGE_SIZE, audit_page.offset())?,
            audit_page,
            crate::audit_trail::pg::export_rows(db, kind_filter, who_filter, PAGE_SIZE, export_page.offset())?,
            export_page,
        )
    };
    let data = json!({
        "audit": audit, "exports": exports, "keyword": keyword, "actor": who, "kind": kind, "kinds": EXPORT_KINDS,
        "pager": audit_page.view(req, "/audit", "audit", "条"), "export_pager": export_page.view(req, "/audit", "exports", "条"),
    });
    Ok(ctx.render("audit.html", data, None))
}

/// 取记录头信息并校验范围：不存在或不在本账号事业部范围内都回 None（调用方回 404）。
fn visible_submission(ctx: &Ctx<'_>, submission_id: i64) -> anyhow::Result<Option<SubmissionHead>> {
    let db = &mut *ctx.db()?;
    let division: Option<String> = db.query_opt("SELECT division FROM submissions WHERE id=$1", &[&submission_id])?.map(|row| row.get(0));
    if !division.is_some_and(|d| ctx.account.can_see_division(&d)) {
        return Ok(None);
    }
    corrections::pg::submission_head(db, submission_id)
}

/// 把业务拒绝（CorrectionRefused）转成页面提示文字；其它错误照常上抛（500）。
fn refusal_text(error: anyhow::Error) -> anyhow::Result<String> {
    match error.downcast::<CorrectionRefused>() {
        Ok(refused) => Ok(refused.0),
        Err(other) => Err(other),
    }
}

/// 把更正表单（status_<编号>、value_<编号>、note_<编号>）读成新值；表单里没有的项保持原值。
fn parse_correction_form(ctx: &Ctx<'_>, req: &Req, submission_id: i64) -> anyhow::Result<BTreeMap<i64, ItemInput>> {
    let field = |key: String| req.form.iter().find(|(k, _)| *k == key).map(|(_, v)| v.trim().to_string());
    let items: Vec<(i64, String, String)> = ctx
        .db()?
        .query("SELECT item_id, value, note FROM submission_items WHERE submission_id=$1 AND item_id IS NOT NULL ORDER BY id", &[&submission_id])?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
        .collect::<anyhow::Result<_>>()?;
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
    let (reason, who, now) = (req.f("reason"), actor(ctx), factory_now());
    // 一个短写事务：corrections::pg::correct_record 第一步锁设备，锁下重读底版仍是当前版才生成新版本
    let outcome = ctx.write("后台更正", |tx| corrections::pg::correct_record(tx, submission_id, &new_values, &reason, &who, &now));
    match outcome {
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
    let (note, who) = (req.f("note"), actor(ctx));
    // 标疑问只追加一行疑问与留痕，不碰点检账与事件链，不锁设备
    match ctx.write("标记有疑问", |tx| corrections::pg::raise_query(tx, &head, &note, &who)) {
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
        ctx.db()?.query_opt("SELECT submission_id FROM record_queries WHERE id=$1", &[&query_id])?.map(|row| row.get(0));
    let Some(submission_id) = submission_id else { return Ok(ctx.not_found()) };
    if visible_submission(ctx, submission_id)?.is_none() {
        return Ok(ctx.not_found());
    }
    let (resolution, who) = (req.f("resolution"), actor(ctx));
    // 跟进是条件更新（只补写一次）：两人同时跟进只成一份，后到的拿到「已经跟进过了」
    match ctx.write("疑问跟进", |tx| corrections::pg::resolve_query(tx, query_id, &resolution, &who)) {
        Ok(()) => record_detail(ctx, submission_id, Some(("ok", "疑问已跟进完毕".into()))),
        Err(error) => record_detail(ctx, submission_id, Some(("error", refusal_text(error)?))),
    }
}

/// 记录详情页的附加数据（放在 audit 键下）：本班更正留痕、本班疑问、能否后台更正及不能的原因。
/// 本函数自己取 `ctx.db()`：调用方（pages::record_detail）调它之前须已放回自己手里的连接借用。
pub(super) fn record_detail_extras(ctx: &Ctx<'_>, submission_id: i64) -> anyhow::Result<Value> {
    let db = &mut *ctx.db()?;
    let Some(head) = corrections::pg::submission_head(db, submission_id)? else { return Ok(Value::Null) };
    let mut shift_keys = SqlArgs::new();
    shift_keys.push(head.device_id);
    shift_keys.push(head.biz_date.clone());
    shift_keys.push(head.shift_key.clone());
    let corrections_rows = query_json_pg(
        db,
        "SELECT kind, corrector, reason, corrected_at, changes FROM record_corrections WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 ORDER BY id",
        &shift_keys,
    )?;
    let queries = query_json_pg(
        db,
        "SELECT id, note, raised_by, raised_at, resolved_by, resolved_at, resolution FROM record_queries WHERE submission_id IN \
         (SELECT id FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3) ORDER BY id",
        &shift_keys,
    )?;
    Ok(json!({
        "corrections": corrections_rows,
        "queries": queries,
        "is_current": head.record_state == "current",
        "correction_problem": corrections::correction_window_problem(&head, &factory_now()),
    }))
}
