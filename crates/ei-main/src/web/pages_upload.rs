//! 上传耗时分布页 /upload-stats 与明细导出（#20 三期第 5 块，#17 余项；口径来自 #13 单线程瓶颈普查第 3 条）。
//!
//! 在双端架构里的位置：主系统（内网）管理端页面。数据来自采集端随心跳摆渡进来的请求体接收样本（upload_metrics.rs）。
//! 给谁看：权限 view_upload_stats（管理员、设备部门）；样本不分事业部，只看全厂分布。没有权限的（事业部设备员）一律 404，
//! 不暴露页面存在与否（#20 通用口径「越权一律 404」）。
//! 页面内容：近期（默认 7 天，可选 1/7/30 天）样本数、P50/P90/P99/最大接收时长、按体积分档与按并发占用分档的分布表、
//! 按小时（厂区时间）的峰值并发；「导出明细（Excel）」先记导出审计（EXPORT_UPLOAD_TIMINGS）、记成功才交文件（#11 第 1 条）。
//! 怎么用这些数代入普查公式定性：见 docs/concurrency-audit.md「上传耗时现场定性方法」。

use super::{Ctx, PageResult, Req, actor, bytes};
use crate::audit_trail::{self, EXPORT_UPLOAD_TIMINGS};
use crate::upload_metrics::{self, WINDOW_DAYS};
use chrono::Utc;
use ei_core::calendar::factory_now;
use serde_json::json;

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("upload_stats.html", include_str!("../../templates/upload_stats.html"))];

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    match (post, segments) {
        (false, ["upload-stats"]) => Some(guarded(ctx, || stats_page(ctx, req, None))),
        (false, ["upload-stats.xlsx"]) => Some(guarded(ctx, || export(ctx, req))),
        _ => None,
    }
}

/// 权限把关：没有 view_upload_stats 的一律 404（不暴露页面存在与否）。
fn guarded(ctx: &Ctx<'_>, then: impl FnOnce() -> PageResult) -> PageResult {
    if !ctx.account.can("view_upload_stats") {
        return Ok(ctx.not_found());
    }
    then()
}

/// 分布页。
fn stats_page(ctx: &Ctx<'_>, req: &Req, flash: Option<(&str, String)>) -> PageResult {
    let days = upload_metrics::window_days(req.q("days"));
    let rows = upload_metrics::pg::rows_in_window(&mut *ctx.db()?, days, &Utc::now())?;
    let stats = upload_metrics::stats(&rows, days);
    Ok(ctx.render("upload_stats.html", json!({"stats": stats, "days": days, "window_days": WINDOW_DAYS}), flash))
}

/// 明细导出：先记导出审计，记成功才交文件；记不进去就回到分布页顶部提示（宁可重试，不出现「导出了但没留痕」）。
fn export(ctx: &Ctx<'_>, req: &Req) -> PageResult {
    let days = upload_metrics::window_days(req.q("days"));
    let rows = upload_metrics::pg::rows_in_window(&mut *ctx.db()?, days, &Utc::now())?;
    let data = upload_metrics::export_workbook(&rows)?;
    let filename = format!("上传耗时明细-近{days}天-{}.xlsx", factory_now().format("%Y%m%d-%H%M"));
    let scope = format!("{}；近 {days} 天", ctx.account.scope_text());
    let actor = actor(ctx);
    let audited = ctx.write("上传耗时明细导出审计", |tx| Ok(audit_trail::pg::record_export(tx, &actor, EXPORT_UPLOAD_TIMINGS, &scope, rows.len() as i64, "条", Some(&filename))?));
    if let Err(error) = audited {
        tracing::error!("上传耗时明细导出审计写入失败：{error}");
        return stats_page(ctx, req, Some(("error", "导出没有完成：导出审计暂时记不进去（数据库忙），请稍后重试。".into())));
    }
    Ok(bytes("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", data, Some(&filename)))
}
