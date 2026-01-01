//! 「采集端设置」管理端页面 /collector-settings（主系统，内网；工单 #21 收官补遗批）。
//!
//! 在双端架构里的位置：只做「取数 → 交给模板」与「校验表单 → 调 collector_settings 的业务函数 → 当场在本页顶部给结果」；
//! 设置随配置包下发采集端（白名单⑥⑦），页面上写明最近一次配置包何时发出、有没有待发的重发任务，让改的人知道何时生效。
//!   - 故障快捷标签（权限 maintain_fault_tags：管理员、设备部门、事业部设备员）：按事业部各一份；事业部设备员只列、只能改
//!     本事业部（可兼管多个），改别的事业部一律 404（#20 通用口径「越权一律 404」）；
//!   - 「异常补充上报」模块开关（权限 switch_collector_modules：管理员、设备部门）：全厂一个，原因必填；
//!     没有开关权限的人页面上只看到当前状态，看不到开关按钮；
//!   - 两项都没有权限的账号访问本页一律 404。
//!
//! 路由挂点：pages::route 先依次问三期各块与本块的 `route`，返回 None 表示该请求不归本块。

use super::{Ctx, PageResult, Req, actor, query_json};
use crate::collector_settings::{self, AUDIT_FAULT_TAGS, AUDIT_SWITCH, MAX_TAG_CHARS, MAX_TAGS_PER_DIVISION};
use crate::config_publish::TASK_PUBLISH_CONFIG;
use crate::reporting::visible_divisions;
use crate::scope::Scope;
use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlValue;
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
fn editable_divisions(ctx: &Ctx<'_>) -> rusqlite::Result<Vec<String>> {
    if !ctx.account.can("maintain_fault_tags") {
        return Ok(Vec::new());
    }
    let scope = Scope::of_account(&ctx.account);
    let mut divisions = visible_divisions(&ctx.conn, &scope)?;
    if scope.is_whole_factory() {
        for entry in collector_settings::all_fault_tags(&ctx.conn)? {
            if !divisions.contains(&entry.division) {
                divisions.push(entry.division);
            }
        }
        divisions.sort();
    }
    Ok(divisions)
}

/// 设置页。
fn settings_page(ctx: &Ctx<'_>, flash: Option<(&str, String)>) -> PageResult {
    let divisions = editable_divisions(ctx)?;
    let mut tag_rows = Vec::new();
    for division in &divisions {
        let row: Option<(String, String, String)> = ctx
            .conn
            .query_row("SELECT tags_json, updated_by, updated_at FROM fault_tag_lists WHERE division=?", [division], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let entry = match row {
            Some((tags_json, by, at)) => {
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                json!({"division": division, "maintained": true, "tags": tags, "tags_text": tags.join("、"), "updated_by": by, "updated_at": at})
            }
            None => json!({"division": division, "maintained": false, "tags": [], "tags_text": ""}),
        };
        tag_rows.push(entry);
    }
    let (enabled, switched_by, switched_at) = collector_settings::abnormal_report_state(&ctx.conn)?;
    // 留痕：开关变更全厂都看；标签变更只看自己能维护的事业部（留痕文字以「事业部：」开头）
    let history: Vec<Value> = query_json(
        &ctx.conn,
        "SELECT ts, actor, action, detail FROM audit_log WHERE action IN (?, ?) ORDER BY id DESC LIMIT ?",
        &[SqlValue::Text(AUDIT_SWITCH.into()), SqlValue::Text(AUDIT_FAULT_TAGS.into()), SqlValue::Integer(HISTORY_LIMIT)],
    )?
    .into_iter()
    .filter(|row| {
        let action = row["action"].as_str().unwrap_or_default();
        let detail = row["detail"].as_str().unwrap_or_default();
        action == AUDIT_SWITCH || divisions.iter().any(|d| detail.starts_with(&format!("{d}：")))
    })
    .collect();
    let last_published: Option<String> =
        ctx.conn.query_row("SELECT published_at FROM config_publications ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).optional()?;
    let publish_pending: i64 = ctx.conn.query_row(
        "SELECT COUNT(*) FROM task_queue WHERE kind=? AND state IN ('pending','running')",
        [TASK_PUBLISH_CONFIG],
        |r| r.get(0),
    )?;
    let data = json!({
        "tag_rows": tag_rows,
        "max_tags": MAX_TAGS_PER_DIVISION,
        "max_tag_chars": MAX_TAG_CHARS,
        "abnormal_report": {"enabled": enabled, "updated_by": switched_by, "updated_at": switched_at},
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
    let flash = if req.f("action") == "reset" {
        if collector_settings::reset_division_tags(&ctx.conn, &division, &actor(ctx))? {
            ("ok", format!("「{division}」的快捷标签已恢复为采集端初始默认。已安排重发配置包，下一次摆渡送到采集端后生效。"))
        } else {
            ("warn", format!("「{division}」本来就没有在这里维护过，采集端用的就是初始默认，没有改动。"))
        }
    } else {
        match collector_settings::save_division_tags(&ctx.conn, &division, &req.f("tags"), &actor(ctx))? {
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

/// 开 / 关「异常补充上报」模块（原因必填）。
fn switch_abnormal_report(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    if !ctx.account.can("switch_collector_modules") {
        return Ok(ctx.forbidden());
    }
    let enabled = match req.f("enabled").as_str() {
        "1" => true,
        "0" => false,
        _ => return settings_page(ctx, Some(("error", "没有改动：请选择开或关".into()))),
    };
    let word = if enabled { "打开" } else { "关闭" };
    let flash = match collector_settings::set_abnormal_report(&ctx.conn, enabled, &req.f("reason"), &actor(ctx))? {
        Ok(true) => (
            "ok",
            format!(
                "已{word}「异常补充上报」，已记操作留痕。已安排重发配置包，下一次摆渡送到采集端后生效{}。",
                if enabled { "（采集端出现补充上报入口）" } else { "（采集端隐藏入口、直接访问被拦下；已上报的异常照常处理）" }
            ),
        ),
        Ok(false) => ("warn", format!("「异常补充上报」本来就是{}的，没有改动。", if enabled { "开" } else { "关" })),
        Err(refused) => ("error", format!("没有改动：{}", refused.0)),
    };
    settings_page(ctx, Some(flash))
}
