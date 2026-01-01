//! 运维页「数据库健康」/db-health（工单 #46 第 4 条）：主系统 PostgreSQL 的连接数、长事务、等锁、死锁计数、WAL 归档、
//! 库与 WAL 占用、表膨胀、配置基线、大版本支持期。检查逻辑在 `pg::health`，与巡检命令 `main pg health` 同一份。
//!
//! 在双端架构里的位置：主系统（内网）管理端页面。连库用监控账号（MAIN_PG_MONITOR_URL），不用应用账号；
//! 不设监控连接时页面只给配置提示。迁移期间（集成分支 pg-migration）业务仍跑 SQLite，本页只看 PostgreSQL。
//! 给谁看：与「队列」同一权限 view_queue（管理员、设备部门）；没有权限的一律 404（三期通用口径）。

use super::{Ctx, PageResult, Req};
use serde_json::json;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("db_health.html", include_str!("../../templates/db_health.html"))];

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, _req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    match (post, segments) {
        (false, ["db-health"]) => Some(page(ctx)),
        _ => None,
    }
}

fn page(ctx: &Ctx<'_>) -> PageResult {
    if !ctx.account.can("view_queue") {
        return Ok(ctx.not_found());
    }
    // 处理函数本就在阻塞线程池里跑，可以直接用同步驱动
    let report = ctx.state.db_monitor().map(|monitor| monitor.report());
    Ok(ctx.render("db_health.html", json!({ "report": report }), None))
}
