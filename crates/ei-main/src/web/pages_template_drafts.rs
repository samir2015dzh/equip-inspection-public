//! 模板导入可视化核对页（#10 第 6 条、第 4 条删项护栏，#20 三期）：管理端页面。
//!
//! 在双端架构里的位置：主系统（内网）管理端。业务规则全在 crate::template_drafts，这里只做「表单 → 草稿行」的还原、
//! 调业务函数、把结果当场显示在动作所在的页面顶部（易用性口径）。
//! 路由挂点：pages::route 先依次问三期各块的 `route`，返回 None 表示该请求不归本块，再走一二期路由。
//!
//! 本块的路由：
//!   - POST /templates/upload                         上传 Excel → 解析成草稿 → 直接显示核对页（不再上传即发布）
//!   - POST /templates/{模板}/edit                      以现行版本为底起草
//!   - GET  /templates/drafts/{草稿}                    核对编辑页（左边逐项可改，右边手机预览）
//!   - POST /templates/drafts/{草稿}                    action=save 保存 / publish 发布为新版本 / discard 放弃
//!   - POST /templates/drafts/{草稿}/migrate-event      删项护栏处置②：迁移到保留项
//!   - POST /templates/drafts/{草稿}/close-event        删项护栏处置③：因删项行政关闭
//!
//! 授权：查看核对页与模板清单同口径（登录即可看）；一切改动要 manage_templates（管理员），没有一律 403。
//!
//! 接 PostgreSQL（工单 #43）：核对页只读，用 `ctx.db()` 不开事务；每个动作一个 `ctx.write` 短写事务（并发口径见
//! `template_drafts::pg`：发布先锁草稿行再锁模板行，同一草稿两人同时发布只成一个；放弃是条件更新；删项护栏两种处置先锁设备）。
//! 「被拒」（DraftProblem / Rejected / Blocked）时业务函数保证还没写过库，事务照常提交不会留下半截改动。
//! 上传的 Excel 在事务体里只解析内存里的字节，不落盘，事务被重跑也没有外部副作用。

use super::{Ctx, PageResult, Req};
use crate::template_drafts::{
    self as drafts, BlockingEvent, Draft, DraftItem, KIND_OPTIONS, LIMIT_METHOD, LIMIT_NAME, LIMIT_PART, LIMIT_STANDARD,
    LIMIT_UNIT, PublishOutcome,
};
use axum::http::StatusCode;
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("template_draft.html", include_str!("../../templates/template_draft.html"))];

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |text: &str| text.parse::<i64>().ok();
    Some(match (post, segments) {
        (true, ["templates", "upload"]) => upload(ctx, req),
        (true, ["templates", template, "edit"]) => match id(template) {
            Some(template_id) => edit_current(ctx, template_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["templates", "drafts", draft]) => match id(draft) {
            Some(draft_id) => draft_page(ctx, draft_id, None),
            None => Ok(ctx.not_found()),
        },
        (true, ["templates", "drafts", draft]) => match id(draft) {
            Some(draft_id) => draft_action(ctx, req, draft_id),
            None => Ok(ctx.not_found()),
        },
        (true, ["templates", "drafts", draft, "migrate-event"]) => match id(draft) {
            Some(draft_id) => migrate_event(ctx, req, draft_id),
            None => Ok(ctx.not_found()),
        },
        (true, ["templates", "drafts", draft, "close-event"]) => match id(draft) {
            Some(draft_id) => close_event(ctx, req, draft_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 页面顶部提示（种类 ok/error/warn, 文字）。
type Flash = Option<(&'static str, String)>;

/// 核对页的打开方式：普通打开 / 点了发布被拦下（列出挡发布的事件，409）/ 内容不合规（400）。
enum PageMode {
    Normal,
    Blocked(Vec<BlockingEvent>),
    Rejected,
    /// 保存时发现别人在这期间又存过（409）：页面上仍放提交上来的这份内容，不让人白填
    Conflict(Vec<DraftItem>),
}

fn can_manage(ctx: &Ctx<'_>) -> bool {
    ctx.account.can("manage_templates")
}

/// 上传 Excel：解析成草稿，直接显示核对页（#10 第 6 条：上传不再立即生效）。
fn upload(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !can_manage(ctx) {
        return Ok(ctx.forbidden());
    }
    let Some((filename, data)) = req.file("file") else {
        return super::templates_page(ctx, Some(("error", "请先选择 Excel 模板文件（.xlsx）".into())));
    };
    let who = super::actor(ctx);
    let (draft_id, name, count) = match ctx.write("上传模板成草稿", |tx| drafts::pg::draft_from_excel(tx, data, filename, &who))? {
        Ok(created) => created,
        Err(problem) => return super::templates_page(ctx, Some(("error", format!("解析失败：{problem}")))),
    };
    let flash = format!(
        "已解析「{name}」共 {count} 个点检项，尚未生效：请逐项核对填法、范围与开闭、是否必填和排序，对照右侧手机预览确认无误后点「发布为新版本」"
    );
    draft_page(ctx, draft_id, Some(("ok", flash)))
}

/// 以现行版本为底起草（在线修改模板），起草后直接显示核对页。
fn edit_current(ctx: &Ctx<'_>, template_id: i64) -> PageResult {
    if !can_manage(ctx) {
        return Ok(ctx.forbidden());
    }
    let who = super::actor(ctx);
    match ctx.write("按现行版本起草", |tx| drafts::pg::draft_from_current(tx, template_id, &who))? {
        Ok(draft_id) => {
            draft_page(ctx, draft_id, Some(("ok", "已按现行版本起草，修改后点「发布为新版本」才生效；采集端在发布前仍用现行版本".into())))
        }
        Err(problem) => super::templates_page(ctx, Some(("error", problem.0))),
    }
}

fn draft_page(ctx: &Ctx<'_>, draft_id: i64, flash: Flash) -> PageResult {
    render_draft(ctx, draft_id, PageMode::Normal, flash)
}

/// 渲染核对编辑页：左边逐项可改，右边手机预览；打开即列出挡发布的事件与三种处置（#10 裁定第 3 条落码时一并要求）。
fn render_draft(ctx: &Ctx<'_>, draft_id: i64, mode: PageMode, flash: Flash) -> PageResult {
    // 取数在一段连接借用里做完（渲染时导航条还要再借）
    let mut guard = ctx.db()?;
    let db = &mut *guard;
    let Some(mut draft) = drafts::pg::load_draft(db, draft_id)? else {
        drop(guard);
        return Ok(ctx.not_found());
    };
    let editable = draft.is_open() && can_manage(ctx);
    let current = match draft.template_id {
        Some(template_id) => crate::templates_store::pg::current_items(db, template_id)?.unwrap_or_default(),
        None => Vec::new(),
    };
    let (status, attempted, blocking) = match mode {
        PageMode::Blocked(events) => (StatusCode::CONFLICT, true, events),
        PageMode::Rejected => (StatusCode::BAD_REQUEST, false, open_blocking(db, &draft)?),
        PageMode::Conflict(submitted) => {
            draft.items = submitted;
            (StatusCode::CONFLICT, false, open_blocking(db, &draft)?)
        }
        PageMode::Normal => (StatusCode::OK, false, open_blocking(db, &draft)?),
    };
    let rows: Vec<Value> = draft
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            // 改名的项带着原编号：显示原名，提醒管理员这是改名不是删项
            let old_name = item.item_id.and_then(|id| current.iter().find(|c| c.id == id)).map(|c| c.name.clone()).filter(|n| *n != item.name);
            let kinds: Vec<Value> =
                KIND_OPTIONS.iter().map(|(key, label)| json!({"key": key, "label": label, "selected": *key == item.fill_kind})).collect();
            // 工单 #76①：原文里写了数字却没认出范围（如「不能低于 5」「不应少于 3」），上下限又都空着——当场提示手填，
            // 免得这个数值项悄悄变成「不自动判」。管理员填了任一侧边界后提示自动消失。
            let range_unread =
                item.range_low.trim().is_empty() && item.range_high.trim().is_empty() && ei_core::item_rules::range_source_unrecognized(&item.range_source);
            json!({"p": format!("r{index}_"), "order": index + 1, "item": item, "kinds": kinds, "old_name": old_name, "range_unread": range_unread})
        })
        .collect();
    let removed = if draft.is_open() { drafts::pg::removed_items(db, &draft)? } else { Vec::new() };
    let targets = drafts::pg::kept_items(db, &draft)?;
    drop(guard);
    let state_text = match draft.state.as_str() {
        drafts::DRAFT_OPEN => "待核对（未生效）".to_string(),
        drafts::DRAFT_PUBLISHED => format!("已发布为 v{}", draft.published_version.unwrap_or(0)),
        _ => "已放弃".to_string(),
    };
    let data = json!({
        "draft": draft, "rows": rows, "state_text": state_text, "editable": editable,
        "removed": removed.iter().map(|i| json!({"id": i.id, "name": i.name})).collect::<Vec<_>>(),
        "targets": targets.iter().map(|i| json!({"id": i.id, "name": i.name})).collect::<Vec<_>>(),
        "blocking": blocking, "attempted": attempted,
        "kinds_json": serde_json::to_string(&KIND_OPTIONS)?,
        "limits": {"part": LIMIT_PART, "name": LIMIT_NAME, "standard": LIMIT_STANDARD, "method": LIMIT_METHOD, "unit": LIMIT_UNIT},
    });
    Ok(ctx.render_status(status, "template_draft.html", data, flash))
}

fn open_blocking(db: &mut postgres::Client, draft: &Draft) -> anyhow::Result<Vec<BlockingEvent>> {
    if draft.is_open() { drafts::pg::draft_blocking_events(db, draft) } else { Ok(Vec::new()) }
}

/// 表单里最多认多少行：比 [`drafts::DRAFT_MAX_ITEMS`] 宽，超出那个数的读得出来才能告诉人；再往上只可能是灌进来的。
const FORM_MAX_ROWS: usize = 2000;

/// 把核对页表单还原成草稿逐项内容：行顺序按「序」号（号相同按页面原顺序），勾了「删」或名称空的行去掉。
fn items_from_form(req: &Req) -> Vec<DraftItem> {
    let count = req.f("row_count").parse::<usize>().unwrap_or(0).min(FORM_MAX_ROWS);
    let mut rows: Vec<(f64, usize, DraftItem)> = Vec::new();
    for index in 0..count {
        let field = |name: &str| req.f(&format!("r{index}_{name}"));
        let checked = |name: &str| field(name) == "1";
        if checked("delete") || field("name").is_empty() {
            continue;
        }
        let order = field("order").parse::<f64>().ok().filter(|o| o.is_finite()).unwrap_or(index as f64 + 1.0);
        rows.push((
            order,
            index,
            DraftItem {
                item_id: field("item_id").parse::<i64>().ok().filter(|id| *id > 0),
                part: field("part"),
                name: field("name"),
                standard: field("standard"),
                method: field("method"),
                fill_kind: field("fill_kind"),
                range_low: field("range_low"),
                range_high: field("range_high"),
                low_inclusive: checked("low_inclusive"),
                high_inclusive: checked("high_inclusive"),
                range_unit: field("range_unit"),
                range_source: field("range_source"),
                required: checked("required"),
                safety_critical: checked("safety_critical"),
            },
        ));
    }
    rows.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    rows.into_iter().map(|(_, _, item)| item).collect()
}

/// 核对页的三个按钮：保存核对修改 / 发布为新版本 / 放弃草稿。
fn draft_action(ctx: &Ctx<'_>, req: &Req, draft_id: i64) -> PageResult {
    if !can_manage(ctx) {
        return Ok(ctx.forbidden());
    }
    let Some(draft) = drafts::pg::load_draft(&mut *ctx.db()?, draft_id)? else { return Ok(ctx.not_found()) };
    if !draft.is_open() {
        return draft_page(ctx, draft_id, Some(("error", "这份草稿已发布或已放弃，不能再改".into())));
    }
    let who = super::actor(ctx);
    let already_closed = || draft_page(ctx, draft_id, Some(("error", "这份草稿刚被别人发布或放弃，不能再改".into())));
    if req.f("action") == "discard" {
        // 条件更新：只放弃仍待核对的草稿；没改到 = 期间已被别人发布或放弃
        if !ctx.write("放弃模板草稿", |tx| drafts::pg::discard_draft(tx, draft_id, &who))? {
            return already_closed();
        }
        return super::templates_page(ctx, Some(("ok", format!("已放弃草稿「{}」，现行模板不受影响", draft.template_name))));
    }
    let items = items_from_form(req);
    if let Some(text) = drafts::too_many_items(items.len()) {
        return render_draft(ctx, draft_id, PageMode::Conflict(items), Some(("error", format!("没有保存：{text}"))));
    }
    let publish = req.f("action") == "publish";
    // 保存与发布在同一个短写事务里：发布被拦（Blocked/Rejected）时核对修改照样保存；没存进去（别人刚改过）就不往下发布
    let saved = ctx.write(if publish { "发布模板草稿" } else { "保存模板草稿" }, |tx| {
        if !drafts::pg::save_draft_items(tx, draft_id, &items, &req.f("seen_at"), &who)? {
            return Ok(None);
        }
        Ok(Some(if publish { Some(drafts::pg::publish_draft(tx, draft_id, &who)?) } else { None }))
    })?;
    let Some(outcome) = saved else {
        if !drafts::pg::load_draft(&mut *ctx.db()?, draft_id)?.is_some_and(|draft| draft.is_open()) {
            return already_closed();
        }
        let flash = "没有保存：你打开这一页之后，别人又保存过这份草稿。下面仍是你填的内容；要看对方改了什么，请另开一页打开这份草稿对照，\
                     确认以你这份为准的话再点一次保存或发布";
        return render_draft(ctx, draft_id, PageMode::Conflict(items), Some(("error", flash.into())));
    };
    let Some(outcome) = outcome else {
        return draft_page(ctx, draft_id, Some(("ok", "已保存核对修改（尚未发布，采集端仍用现行版本）".into())));
    };
    match outcome {
        PublishOutcome::Published { template_id, version, summary } => {
            let flash = format!(
                "模板「{}」已发布为 v{version} 并立即生效：已绑定该模板的设备下一次打开填表页即用新版本（配置包由后台自动下发采集端）。历史记录仍按各自固化的版本解释，不会重算。变更：{summary}",
                draft.template_name
            );
            super::template_versions(ctx, template_id, Some(("ok", flash)))
        }
        PublishOutcome::Blocked(events) => {
            // 核对修改照样保存（已随事务提交），只是没发布
            let flash = format!(
                "未发布：要删除的点检项上还有 {} 条未关闭的异常事件。请先处置：设备部门/事业部设备员在「异常事件」页确认恢复，或在下方迁移到保留的点检项，或在下方由管理员「因删项行政关闭」（留痕并通知），再发布。",
                events.len()
            );
            render_draft(ctx, draft_id, PageMode::Blocked(events), Some(("error", flash)))
        }
        PublishOutcome::Rejected(problem) => {
            render_draft(ctx, draft_id, PageMode::Rejected, Some(("error", format!("未发布：{problem}"))))
        }
    }
}

/// 删项护栏处置②：把挡发布的事件迁移到本草稿保留的另一项（按设备逐条迁移、留痕）。
fn migrate_event(ctx: &Ctx<'_>, req: &Req, draft_id: i64) -> PageResult {
    if !can_manage(ctx) {
        return Ok(ctx.forbidden());
    }
    let event_id = req.f("event_id").parse::<i64>().unwrap_or(0);
    let to_item_id = req.f("to_item_id").parse::<i64>().unwrap_or(0);
    let (who, reason) = (super::actor(ctx), req.f("reason"));
    // 改设备的事件链：template_drafts::pg::migrate_event 第一步锁设备，锁下按「仍未关闭」重读事件
    let flash = match ctx.write("删项护栏迁移事件", |tx| drafts::pg::migrate_event(tx, draft_id, event_id, to_item_id, &who, &reason))? {
        Ok(successor) => {
            ("ok", format!("已把该设备的未关闭异常事件迁移到保留项（接续事件 #{successor}，开始时刻与 ERP 单号不变），原事件留档不计"))
        }
        Err(problem) => ("error", format!("未迁移：{problem}")),
    };
    draft_page(ctx, draft_id, Some(flash))
}

/// 删项护栏处置③：管理员因删项行政关闭（必填原因，只限本草稿要删的项；留痕并通知）。
fn close_event(ctx: &Ctx<'_>, req: &Req, draft_id: i64) -> PageResult {
    if !can_manage(ctx) {
        return Ok(ctx.forbidden());
    }
    let event_id = req.f("event_id").parse::<i64>().unwrap_or(0);
    let (who, reason) = (super::actor(ctx), req.f("reason"));
    // 改设备的事件链：先锁设备，关闭走条件更新看行数（两人同时关只关一次）
    let flash = match ctx.write("删项护栏行政关闭事件", |tx| drafts::pg::close_for_item_removal(tx, draft_id, event_id, &who, &reason))? {
        Ok(code) => {
            ("ok", format!("已因删项行政关闭 {code} 的这条异常事件（不是现场恢复确认），已通知所属事业部设备员与设备部门"))
        }
        Err(problem) => ("error", format!("未关闭：{problem}")),
    };
    draft_page(ctx, draft_id, Some(flash))
}
