//! 「采集端设置」管理端页面 /collector-settings（主系统，内网；工单 #21 收官补遗批）。
//!
//! 在双端架构里的位置：只做「取数 → 交给模板」与「校验表单 → 调 collector_settings 的业务函数 → 当场在本页顶部给结果」；
//! 设置随配置包下发采集端（白名单⑥⑦），页面上写明最近一次配置包何时发出、有没有待发的重发任务，让改的人知道何时生效。
//!   - 故障快捷标签（权限 maintain_fault_tags：管理员、设备部门、事业部设备员）：按事业部各一份；事业部设备员只列、只能改
//!     本事业部（可兼管多个），改别的事业部一律 404（#20 通用口径「越权一律 404」）；
//!   - 「异常补充上报」模块开关（权限 switch_collector_modules：管理员、设备部门、事业部设备员）：#35 起各事业部各一个
//!     （项目方 2026-12-12「8各管各的」）；事业部设备员只列、只能开关本事业部，改别的事业部一律 404；设备部门与管理员开关全部；
//!     原因必填，每次变更记留痕（谁、哪个事业部、改前改后、原因）；
//!   - 两项都没有权限的账号访问本页一律 404。
//!
//! 路由挂点：pages::route 先依次问三期各块与本块的 `route`，返回 None 表示该请求不归本块。

use super::{Ctx, PageResult, Req, actor, query_json_pg, visible_divisions_pg};
use crate::collector_settings::{self, AUDIT_FAULT_TAGS, AUDIT_SWITCH, MAX_TAG_CHARS, MAX_TAGS_PER_DIVISION};
use crate::config_publish::TASK_PUBLISH_CONFIG;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("collector_settings.html", include_str!("../../templates/collector_settings.html"))];

/// 页面上列出的最近留痕条数。
const HISTORY_LIMIT: i64 = 30;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let result = match (post, segments) {
        (false, ["collector-settings"]) => guarded(ctx, || settings_page(ctx, None)),
        (true, ["collector-settings", "fault-tags"]) => guarded(ctx, || save_tags(ctx, req)),
        (true, ["collector-settings", "abnormal-report"]) => guarded(ctx, || switch_abnormal_report(ctx, req)),
        _ => return None,
    };
    Some(result)
}

/// 权限把关：两项权限都没有的一律 404（不暴露页面存在与否）。
fn guarded(ctx: &Ctx<'_>, then: impl FnOnce() -> PageResult) -> PageResult {
    if !ctx.account.can("maintain_fault_tags") && !ctx.account.can("switch_collector_modules") {
        return Ok(ctx.not_found());
    }
    then()
}

/// 当前账号能维护标签的事业部：事业部设备员 = 本事业部（可兼管多个）；全厂范围 = 在用设备的事业部 + 已维护过的事业部。
fn editable_divisions(ctx: &Ctx<'_>) -> anyhow::Result<Vec<String>> {
    if !ctx.account.can("maintain_fault_tags") {
        return Ok(Vec::new());
    }
    let scope = Scope::of_account(&ctx.account);
    let mut divisions = visible_divisions_pg(ctx)?;
    if scope.is_whole_factory() {
        for entry in collector_settings::pg::all_fault_tags(&mut *ctx.db()?)? {
            if !divisions.contains(&entry.division) {
                divisions.push(entry.division);
            }
        }
        divisions.sort();
    }
    Ok(divisions)
}

/// 当前账号能开关「异常补充上报」的事业部（#35）：事业部设备员 = 本事业部；全厂范围 = 在用设备的事业部 + 已有开关行的事业部
/// （设备都停用了但开关还开着的事业部也要能看见、能关）。
fn switch_divisions(ctx: &Ctx<'_>) -> anyhow::Result<Vec<String>> {
    if !ctx.account.can("switch_collector_modules") {
        return Ok(Vec::new());
    }
    let scope = Scope::of_account(&ctx.account);
    let mut divisions = visible_divisions_pg(ctx)?;
    if scope.is_whole_factory() {
        for division in collector_settings::pg::switched_divisions(&mut *ctx.db()?)? {
            if !divisions.contains(&division) {
                divisions.push(division);
            }
        }
        divisions.sort();
    }
    Ok(divisions)
}

/// 设置页。
fn settings_page(ctx: &Ctx<'_>, flash: Option<(&str, String)>) -> PageResult {
    let divisions = editable_divisions(ctx)?;
    let switchable = switch_divisions(ctx)?;
    let whole_factory = Scope::of_account(&ctx.account).is_whole_factory();
    // 只读：整页取数借一次连接，渲染前放回（render 里还要再借）
    let mut db = ctx.db()?;
    // 各事业部的维护记录一条语句取齐，不逐个往返
    let maintained: std::collections::HashMap<String, (String, String, String)> = db
        .query("SELECT division, tags_json, updated_by, updated_at FROM fault_tag_lists WHERE division = ANY($1)", &[&divisions])?
        .iter()
        .map(|r| (r.get(0), (r.get(1), r.get(2), r.get(3))))
        .collect();
    let mut tag_rows = Vec::new();
    for division in &divisions {
        let entry = match maintained.get(division) {
            Some((tags_json, by, at)) => {
                let tags: Vec<String> = serde_json::from_str(tags_json).unwrap_or_default();
                json!({"division": division, "maintained": true, "tags": tags, "tags_text": tags.join("、"), "updated_by": by, "updated_at": at})
            }
            None => json!({"division": division, "maintained": false, "tags": [], "tags_text": ""}),
        };
        tag_rows.push(entry);
    }
    // 各事业部的补充上报开关一条语句取齐（#35）
    let states = collector_settings::pg::abnormal_report_states(&mut *db, &switchable)?;
    let switch_rows: Vec<Value> = switchable
        .iter()
        .map(|division| match states.get(division) {
            Some((enabled, by, at)) => json!({"division": division, "enabled": enabled, "updated_by": by, "updated_at": at}),
            None => json!({"division": division, "enabled": false, "updated_by": "", "updated_at": ""}),
        })
        .collect();
    // 留痕：开关变更全厂范围的账号都看，标签变更看能维护的事业部；事业部设备员两样都只看本事业部的（留痕文字以「事业部：」开头）。
    // 先按事业部筛再取最近 30 条——先取 30 条再筛的话，别的事业部改得勤，本事业部的就一条都看不到。
    let of_division = |divisions: &[String]| -> Vec<String> { divisions.iter().map(|d| format!("{d}：")).collect() };
    let switches_seen = if whole_factory { None } else { Some(of_division(&switchable)) };
    let mut args = SqlArgs::new();
    let (switch, tags) = (args.push(AUDIT_SWITCH.to_string()), args.push(AUDIT_FAULT_TAGS.to_string()));
    let (switch_prefixes, tag_prefixes, limit) = (args.push(switches_seen), args.push(of_division(&divisions)), args.push(HISTORY_LIMIT));
    let recent = |action: &str, prefixes: &str| {
        format!(
            "(SELECT id, ts, actor, action, detail FROM audit_log a WHERE action={action} \
              AND ({prefixes}::text[] IS NULL OR EXISTS (SELECT 1 FROM unnest({prefixes}::text[]) AS p WHERE starts_with(a.detail, p))) \
              ORDER BY id DESC LIMIT {limit})"
        )
    };
    let sql = format!("SELECT * FROM ({} UNION ALL {}) h ORDER BY id DESC LIMIT {limit}", recent(&switch, &switch_prefixes), recent(&tags, &tag_prefixes));
    let history = query_json_pg(&mut *db, &sql, &args)?;
    let last_published: Option<String> =
        db.query_opt("SELECT published_at FROM config_publications ORDER BY id DESC LIMIT 1", &[])?.map(|r| r.get(0));
    let publish_pending: i64 = db
        .query_one("SELECT count(*) FROM task_queue WHERE kind=$1 AND state IN ('pending','running')", &[&TASK_PUBLISH_CONFIG])?
        .get(0);
    drop(db);
    let data = json!({
        "tag_rows": tag_rows,
        "max_tags": MAX_TAGS_PER_DIVISION,
        "max_tag_chars": MAX_TAG_CHARS,
        "switch_rows": switch_rows,
        "history": history,
        "last_published": last_published,
        "publish_pending": publish_pending > 0,
    });
    Ok(ctx.render("collector_settings.html", data, flash))
}

/// 保存或恢复默认某事业部的快捷标签。事业部不在本账号维护范围内的一律 404。
fn save_tags(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("maintain_fault_tags") {
        return Ok(ctx.not_found());
    }
    let division = req.f("division").trim().to_string();
    if !editable_divisions(ctx)?.contains(&division) {
        return Ok(ctx.not_found());
    }
    let who = actor(ctx);
    let flash = if req.f("action") == "reset" {
        if ctx.write("恢复默认快捷标签", |tx| collector_settings::pg::reset_division_tags(tx, &division, &who))? {
            ("ok", format!("「{division}」的快捷标签已恢复为采集端初始默认。已安排重发配置包，下一次摆渡送到采集端后生效。"))
        } else {
            ("warn", format!("「{division}」本来就没有在这里维护过，采集端用的就是初始默认，没有改动。"))
        }
    } else {
        let text = req.f("tags");
        match ctx.write("保存快捷标签", |tx| collector_settings::pg::save_division_tags(tx, &division, &text, &who))? {
            Ok(tags) if tags.is_empty() => (
                "ok",
                format!("已保存：「{division}」不用快捷标签（采集端不再显示标签按钮）。已安排重发配置包，下一次摆渡送到采集端后生效。"),
            ),
            Ok(tags) => (
                "ok",
                format!("已保存「{division}」的快捷标签：{}。已安排重发配置包，下一次摆渡送到采集端后生效。", tags.join("、")),
            ),
            Err(refused) => ("error", format!("没有保存：{}", refused.0)),
        }
    };
    settings_page(ctx, Some(flash))
}

/// 开 / 关某事业部的「异常补充上报」（#35；原因必填）。没有开关权限、事业部不在本账号范围内的一律 404。
fn switch_abnormal_report(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("switch_collector_modules") {
        return Ok(ctx.not_found());
    }
    let division = req.f("division").trim().to_string();
    if !switch_divisions(ctx)?.contains(&division) {
        return Ok(ctx.not_found());
    }
    let enabled = match req.f("enabled").as_str() {
        "1" => true,
        "0" => false,
        _ => return settings_page(ctx, Some(("error", "没有改动：请选择开或关".into()))),
    };
    let word = if enabled { "打开" } else { "关闭" };
    let (reason, who) = (req.f("reason"), actor(ctx));
    let flash = match ctx.write("开关异常补充上报", |tx| collector_settings::pg::set_abnormal_report(tx, &division, enabled, &reason, &who))? {
        Ok(true) => (
            "ok",
            format!(
                "已{word}「{division}」的「异常补充上报」，已记操作留痕。已安排重发配置包，下一次摆渡送到采集端后生效{}。",
                if enabled { "（本事业部设备在采集端出现补充上报入口）" } else { "（本事业部设备在采集端隐藏入口、直接访问被拦下；已上报的异常照常处理）" }
            ),
        ),
        Ok(false) => ("warn", format!("「{division}」的「异常补充上报」本来就是{}的，没有改动。", if enabled { "开" } else { "关" })),
        Err(refused) => ("error", format!("没有改动：{}", refused.0)),
    };
    settings_page(ctx, Some(flash))
}
