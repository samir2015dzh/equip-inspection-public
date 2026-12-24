//! 运维页「到期清理」/retention（工单 #36）：点检数据保留年数与执行时段、留痕表与操作留痕总账的保留期（缺省永久，
//! 项目方 2026-12-14 定可选）、清理前的备份关、已到期待清与接下来要到期的点检月、历次清理登记（各表条数、扣下的班次与原因、耗时、执行人）。
//! 保留年数只在部署配置里改，本页只显示（免得在管理端一键缩短留痕期就把日志删了）。
//!
//! 在双端架构里的位置：主系统（内网）管理端页面，只读。真正的删除在备份进程的清理线程里用迁移账号做（`retention::pg`），
//! 网页进程的应用账号对留痕表没有删除权限，本页也不提供「立即清理」按钮（手动清理走命令行 `main retention run`）。
//! 给谁看：与「队列」「数据库健康」同一权限 view_queue（管理员、设备部门）；没有权限的一律 404（三期通用口径）。

use super::{Ctx, PageResult, Req};
use crate::retention::{self, RetentionPolicy};
use ei_core::calendar::factory_now;
use serde_json::json;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("retention.html", include_str!("../../templates/retention.html"))];

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, _req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    match (post, segments) {
        (false, ["retention"]) => Some(page(ctx)),
        _ => None,
    }
}

fn page(ctx: &Ctx<'_>) -> PageResult {
    if !ctx.account.can("view_queue") {
        return Ok(ctx.not_found());
    }
    // 网页进程读到的设置仅供参考：清理线程按备份进程自己的环境变量执行，两边应配成一样
    let (policy, policy_error) = match RetentionPolicy::from_env() {
        Ok(policy) => (policy, None),
        Err(error) => (RetentionPolicy::default(), Some(format!("{error:#}"))),
    };
    let today = factory_now().date_naive();
    let gate = match retention::pg::backup_gate(ctx.state.config(), policy.backup_max_age_hours)? {
        Ok(text) => json!({ "ok": true, "text": text }),
        Err(text) => json!({ "ok": false, "text": text }),
    };
    let mut db = ctx.db()?;
    let forecast = retention::pg::forecast(&mut *db, &policy, today, 12, 3)?;
    let history = retention::pg::history(&mut *db, 36)?;
    let through = retention::pg::purged_through(&mut *db)?.map(|d| d.to_string());
    let trail_history = retention::trail::history(&mut *db, 24)?;
    Ok(ctx.render(
        "retention.html",
        json!({
            "years": policy.years,
            "trail_years": retention::years_text(policy.trail_years),
            "audit_years": retention::years_text(policy.audit_years),
            "trail_history": trail_history,
            "enabled": policy.enabled,
            "window": policy.window_text(),
            "batch_shifts": policy.batch_shifts,
            "pause_ms": policy.pause.as_millis() as u64,
            "threads": policy.threads,
            "backup_max_hours": policy.backup_max_age_hours,
            "policy_error": policy_error,
            "cutoff": retention::cutoff_day(today, policy.years).to_string(),
            "gate": gate,
            "forecast": forecast,
            "history": history,
            "purged_through": through,
        }),
        None,
    ))
}
