//! 报表任务的网页侧（工单 #43 第 5 条「重活移到后台」；车道与框架见 `report_jobs`，具体做法见 `report_jobs::handlers`）：
//! 矩阵导出、标签 PDF、补出汇总包、名单导入确认不在请求线程里做，网页只登记一件报表任务、跳到任务页看进度，做完在任务页下载或看结论。
//!
//! 页面：
//!   - `/report-jobs`：本人最近发起的报表任务（新的在前）；
//!   - `/report-jobs/<编号>`：一件任务的状态与进度，没做完时每 3 秒自动刷新；做完有文件的给下载链接，没有文件的显示结论；
//!   - `/report-jobs/<编号>/download`：下载结果文件。
//!
//! 授权：任务页与下载只给发起人本人（别人一律 404，不暴露有没有这件）；下载时再按登记时的事业部范围核一遍
//! （发起后被调走范围的设备员拿不到文件）。
//!
//! 导出审计（#11 第 1 条）：文件交到人手里那一刻才记（登记时组好的审计口径放在任务参数 `audit` 里），
//! 下载先开短写事务记审计，提交成功才交文件；每下载一次记一次。
//!
//! 并发：登记在网页的短写事务里（`report_jobs::pg::enqueue_job`，同一人同一参数没做完的直接返回原任务，连点不排两件）；
//! 页面与下载只读，不开写事务（下载的审计除外）。

use super::{Ctx, PageResult, Req, actor, bytes};
use crate::web::html;
use crate::report_jobs::handlers::{PDF, XLSX};
use crate::report_jobs::pg::{self as jobs, JobState, JobStatus};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use ei_core::calendar::{moment_text, parse_moment};
use serde_json::{Value, json};

/// 本块页面模板（文件名, 内容）；由 web::AppState::new 统一注册。
pub(super) const TEMPLATES: &[(&str, &str)] = &[("report_jobs.html", include_str!("../../templates/report_jobs.html"))];

/// 列表页最多显示几件。
const LIST_JOBS: i64 = 50;

/// 本块路由：不归本块返回 None。
pub(super) fn route(ctx: &Ctx<'_>, _req: &Req, segments: &[&str], post: bool) -> Option<PageResult> {
    let id = |index: usize| segments.get(index).and_then(|s| s.parse::<i64>().ok());
    Some(match (post, segments) {
        (false, ["report-jobs"]) => list_page(ctx),
        (false, ["report-jobs", _]) => match id(1) {
            Some(task_id) => job_page(ctx, task_id),
            None => Ok(ctx.not_found()),
        },
        (false, ["report-jobs", _, "download"]) => match id(1) {
            Some(task_id) => download(ctx, task_id),
            None => Ok(ctx.not_found()),
        },
        _ => return None,
    })
}

/// 登记一件报表任务并跳到它的任务页（303）。params 里除各任务自己的参数外，网页侧还放：
/// `back`/`back_label`（任务页上「回到哪里」的链接）、`divisions`（下载时核对的事业部范围，可空）、`audit`（下载时记的导出审计口径，可空；
/// 登记时还不知道条数的不填 `rows`，由处理函数把条数写成总进度，下载时按它记）。
pub(super) fn enqueue(ctx: &Ctx<'_>, kind: &str, params: Value, title: &str) -> PageResult {
    let requested_by = ctx.account.username.clone();
    let enqueued = ctx.write("登记报表任务", |tx| jobs::enqueue_job(tx, kind, &params, &requested_by, title))?;
    Ok(see_other(&format!("/report-jobs/{}", enqueued.task_id)))
}

/// 303 跳转（应答体里也放一个链接，不跟跳转的客户端能看到去处）。
fn see_other(location: &str) -> Response {
    let mut response = html(StatusCode::SEE_OTHER, format!("<!doctype html><meta charset=\"utf-8\"><a href=\"{location}\">{location}</a>"));
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// 发起人本人的一件任务；别人的、没有的都给 None。
fn own_job(ctx: &Ctx<'_>, task_id: i64) -> anyhow::Result<Option<JobStatus>> {
    Ok(jobs::job_status(&mut *ctx.db()?, task_id)?.filter(|job| job.requested_by == ctx.account.username))
}

fn params_of(ctx: &Ctx<'_>, task_id: i64) -> anyhow::Result<Value> {
    let text: Option<String> = ctx.db()?.query_opt("SELECT params_json FROM report_jobs WHERE task_id=$1", &[&task_id])?.map(|r| r.try_get(0)).transpose()?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null))
}

/// 库里的 UTC 时刻文字 → 厂区时刻文字（页面再经 `t` 过滤器显示到分钟）。
fn factory_text(text: &str) -> String {
    parse_moment(text).map(|m| moment_text(&m)).unwrap_or_else(|| text.to_string())
}

/// 状态 → （显示文字, 颜色类, 是否已到终态）。
fn state_view(state: &JobState) -> (String, &'static str, bool) {
    match state {
        JobState::Queued { ahead: 0 } => ("排队中，下一件就是它".into(), "orange", false),
        JobState::Queued { ahead } => (format!("排队中，前面还有 {ahead} 件"), "orange", false),
        JobState::Running => ("处理中".into(), "orange", false),
        JobState::Retrying { last_error } => (format!("上次没做成，稍后自动重试（{last_error}）"), "orange", false),
        JobState::Done => ("已完成".into(), "green", true),
        JobState::Refused { reason } => (format!("没有做：{reason}"), "red", true),
        JobState::Failed { last_error } => (format!("失败：{last_error}（可请管理员在队列页重试，或重新发起）"), "red", true),
        JobState::Lost => ("任务已丢失，请重新发起".into(), "red", true),
    }
}

fn job_json(job: &JobStatus, params: &Value) -> Value {
    let (state_text, state_class, finished) = state_view(&job.state);
    let has_file = job.state == JobState::Done && job.file_name.is_some();
    json!({
        "task_id": job.task_id, "title": job.title, "requested_at": factory_text(&job.requested_at),
        "finished_at": job.finished_at.as_deref().map(factory_text), "state_text": state_text, "state_class": state_class,
        "finished": finished, "has_file": has_file, "file_name": job.file_name, "file_size_kb": job.file_size.map(|s| (s + 1023) / 1024),
        "summary": job.summary, "progress_done": job.progress_done, "progress_total": job.progress_total, "progress_note": job.progress_note,
        "back": params["back"], "back_label": params["back_label"],
    })
}

fn list_page(ctx: &Ctx<'_>) -> PageResult {
    let rows: Vec<Value> = jobs::jobs_of(&mut *ctx.db()?, &ctx.account.username, LIST_JOBS)?.iter().map(|job| job_json(job, &Value::Null)).collect();
    let busy = rows.iter().any(|r| r["finished"] == false);
    Ok(ctx.render("report_jobs.html", json!({"jobs": rows, "busy": busy, "keep_hours": crate::report_jobs::keep_hours()}), None))
}

fn job_page(ctx: &Ctx<'_>, task_id: i64) -> PageResult {
    let Some(job) = own_job(ctx, task_id)? else { return Ok(ctx.not_found()) };
    let params = params_of(ctx, task_id)?;
    let view = job_json(&job, &params);
    let busy = view["finished"] == false;
    Ok(ctx.render("report_jobs.html", json!({"job": view, "busy": busy, "keep_hours": crate::report_jobs::keep_hours()}), None))
}

/// 下载：本人、已完成、有文件、范围仍在；先记导出审计（短写事务），提交成功才交文件。
fn download(ctx: &Ctx<'_>, task_id: i64) -> PageResult {
    let Some(job) = own_job(ctx, task_id)? else { return Ok(ctx.not_found()) };
    if job.state != JobState::Done {
        return job_page(ctx, task_id);
    }
    let params = params_of(ctx, task_id)?;
    let divisions: Vec<&str> = params["divisions"].as_array().map(|list| list.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    if !divisions.iter().all(|d| ctx.account.can_see_division(d)) {
        return Ok(ctx.not_found());
    }
    let (Some(path), Some(file_name)) = (jobs::result_file(ctx.config(), &job), job.file_name.clone()) else { return Ok(ctx.not_found()) };
    let Ok(data) = std::fs::read(&path) else { return Ok(ctx.not_found()) };
    let audit = &params["audit"];
    if let Some(kind) = audit["export_kind"].as_str() {
        let who = actor(ctx);
        let (scope, rows, unit) = (audit["scope"].as_str().unwrap_or_default(), audit["rows"].as_i64().unwrap_or(job.progress_total), audit["unit"].as_str().unwrap_or_default());
        let (action, detail) = (audit["action"].as_str(), audit["detail"].as_str().unwrap_or_default());
        ctx.write("报表下载审计", |tx| {
            if let Some(action) = action {
                crate::store::pg::audit(tx, &who, action, detail)?;
            }
            crate::audit_trail::pg::record_export(tx, &who, kind, scope, rows, unit, Some(&file_name))?;
            Ok(())
        })?;
    }
    let content_type = match job.content_type.as_deref() {
        Some(XLSX) => XLSX,
        Some(PDF) => PDF,
        _ => "application/octet-stream",
    };
    Ok(bytes(content_type, data, Some(&file_name)))
}
