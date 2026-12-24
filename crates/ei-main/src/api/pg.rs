//! 对外只读 API 的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `api.rs` 并存，一次切换时并回）。
//!
//! 两版共用（在母模块里，只写一份）：鉴权顺序与放行检查（`admit`）、应答外形与审计备注（`respond`）、参数解析与分页
//! （`CallBase`）、各接口「行转 JSON」（`flag_value`、`exception_value` 等，经 `Cells` 取值）、报表与清单的应答拼装
//! （`report_finish`、`events_finish`、`devices_finish`、`notifications_with` 等）、照片签名校验与给副本（`photo_*`）。
//! 本模块只换取数：同样的列、同样的条件，占位符改 `$n`，事业部范围改 `Scope::pg_filter`（`= ANY($n)`）。
//!
//! 写法口径：
//!   - 取数全在网页池（`Db::web`）的一条连接上开一个只读事务（REPEATABLE READ, READ ONLY）：一次调用里报表、清单、
//!     分页总数看的是同一个快照，不占写锁，也不会因并发写被打断；
//!   - 调用审计（api_access_log）在只读事务结束后另走 `pg::write_tx` 写一行，写失败只记日志、不影响应答（同 SQLite 版）；
//!   - 本函数是同步阻塞的，调用方放在阻塞线程池里执行（同 SQLite 版 `api::handle`），不在 tokio 异步线程上用同步连接；
//!   - 时刻、日期都是文本，比较与排序一律 `COLLATE "C"`（字节序，与 SQLite 的二进制比较一致，不随库的区域设置变）；
//!   - 记录列表的点检项一条语句按 `submission_id = ANY($1)` 一次取齐再分组，不逐条查；
//!   - 异常事件的免检班次数按设备分组，每台设备载一次判定账（`reporting::pg::event_exempt_shift_counts`）。
//!
//! 对外契约（字段、顺序、分页、错误码）与 SQLite 版逐字段相同，见 docs/api.md；用例 `tests_pg43_api` 两版逐个请求对拍。

use super::{
    ApiError, ApiRequest, ApiResult, CallBase, Cells, EXCEPTION_COLUMNS, EXCEPTION_FROM, FEED_SOURCES, FLAG_COLUMNS, FLAG_FEED_COLUMNS, FLAG_FROM, FeedKey,
    ItemRow, MISSED_COLUMNS, NOTICE_COLUMNS, QUEUE_COLUMNS, STATUS_PERIOD_COLUMNS, SUBMISSION_COLUMNS, SubmissionHead, TEAM_COLUMNS, admit, alerts_check,
    alerts_finish, api_error, backfill_finish, bearer, completion_finish, correction_value, devices_finish, error_response, event_filter, events_finish,
    exception_source_clause, exception_value, factory_text, fault_files, feed_rank, flag_item, flag_state_clause, flag_value, meta, missed_item, not_found,
    notice_item, notifications_with, page_info, paginate, path_segments, photo_admit, photo_finish, photo_name, photo_signature, queue_item, queue_text,
    report_data, report_finish, report_period, respond, status_period_value, submission_value, team_value, version_value,
};
use crate::MainConfig;
use crate::api::Success;
use crate::api_tokens::{self, ApiToken, CallRecord, RateLimiter};
use crate::devices::Device;
use crate::pg::{Db, write_tx};
use crate::reporting;
use crate::scope::pg::SqlArgs;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use ei_core::calendar::{factory_now, inspection_month_of, parse_date};
use postgres::{IsolationLevel, Row, Transaction};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Instant;

impl From<postgres::Error> for ApiError {
    fn from(error: postgres::Error) -> Self {
        tracing::error!("只读 API 查库失败（PostgreSQL）：{error:#}");
        api_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "服务器处理出错，请稍后重试")
    }
}

impl Cells for Row {
    fn int(&self, index: usize) -> Result<i64, ApiError> {
        Ok(self.try_get(index)?)
    }
    fn opt_int(&self, index: usize) -> Result<Option<i64>, ApiError> {
        Ok(self.try_get(index)?)
    }
    fn text(&self, index: usize) -> Result<String, ApiError> {
        Ok(self.try_get(index)?)
    }
    fn opt_text(&self, index: usize) -> Result<Option<String>, ApiError> {
        Ok(self.try_get(index)?)
    }
}

/// 跑一条查询，逐行交给 build（PostgreSQL 版的 `sqlite_rows`）。
fn pg_rows<T>(db: &mut Transaction<'_>, sql: &str, args: &SqlArgs, build: impl Fn(&dyn Cells) -> Result<T, ApiError>) -> Result<Vec<T>, ApiError> {
    db.query(sql, &args.as_params())?.iter().map(|row| build(row)).collect()
}

fn count(db: &mut Transaction<'_>, sql: &str, args: &SqlArgs) -> Result<i64, ApiError> {
    Ok(db.query_one(sql, &args.as_params())?.try_get(0)?)
}

// ---------------------------------------------------------------------------------------------
// 入口：鉴权、限流、分派、审计
// ---------------------------------------------------------------------------------------------

/// 处理一个 /api/ 请求（PostgreSQL 版；同步阻塞，调用方放在阻塞线程池里执行）。
pub fn handle(config: &MainConfig, limiter: &RateLimiter, db: &Db, request: ApiRequest) -> Response {
    let started = Instant::now();
    if let Some(text) = crate::restore::maintenance_message(config) {
        // 正在恢复数据：不查库、不记审计，请对方稍后再取（同 SQLite 版）
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "maintenance", &text, &[("Retry-After", "60".into())]);
    }
    let mut client = match db.web() {
        Ok(client) => client,
        Err(error) => {
            tracing::error!("只读 API 取数据库连接失败：{error:#}");
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "数据库暂时打不开，请稍后重试", &[]);
        }
    };
    let mut token: Option<ApiToken> = None;
    let mut remaining: Option<usize> = None;
    let outcome = match client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
    {
        Ok(mut transaction) => {
            let outcome = dispatch(config, limiter, &mut transaction, &request, &mut token, &mut remaining);
            // 只读事务：提交与回滚没有区别，提交失败也不影响已取到的结果
            if let Err(error) = transaction.commit() {
                tracing::warn!("只读 API 结束只读事务失败：{error:#}");
            }
            outcome
        }
        Err(error) => Err(ApiError::from(error)),
    };
    let (response, count, note) = respond(outcome, remaining);
    let record = CallRecord {
        token: token.as_ref(),
        remote_addr: &request.remote_addr,
        method: &request.method,
        path: &request.path,
        query: &request.raw_query,
        status: response.status().as_u16(),
        result_count: count,
        duration_ms: started.elapsed().as_millis() as i64,
        note: &note,
    };
    if let Err(error) = write_tx(&mut client, "只读 API 调用审计", |tx| Ok(api_tokens::pg::record_call(tx, &record)?)) {
        tracing::error!("只读 API 审计写入失败：{error:#}");
    }
    response
}

fn dispatch(
    config: &MainConfig,
    limiter: &RateLimiter,
    db: &mut Transaction<'_>,
    request: &ApiRequest,
    token_slot: &mut Option<ApiToken>,
    remaining: &mut Option<usize>,
) -> ApiResult {
    let segments = path_segments(request);
    if let Some(name) = photo_name(request, &segments) {
        // 照片签名链接：自带签名鉴权，不走 Bearer 令牌
        return photo(config, limiter, db, request, name, token_slot, remaining);
    }
    let token = match api_tokens::pg::verify_token(db, &bearer(request))? {
        Ok(token) => token,
        Err((code, message)) => return Err(api_error(StatusCode::UNAUTHORIZED, code, message)),
    };
    admit(limiter, request, &segments, &token, token_slot, remaining)?;
    let call = CallBase {
        config,
        scope: token.scope(),
        token: &token,
        query: &request.query,
        now: factory_now(),
    };
    let result = match segments.as_slice() {
        ["meta"] => meta(&call),
        ["reports", kind] => report(&call, db, kind),
        ["stats", "completion"] => completion(&call, db),
        ["submissions"] => submissions(&call, db),
        ["submissions", id] => submission_detail(&call, db, id),
        ["abnormal-events"] => abnormal_events(&call, db),
        ["flags"] => flags(&call, db),
        ["exceptions"] => exceptions(&call, db),
        ["exceptions", "backfill-statistics"] => backfill_statistics(&call, db),
        ["device-status-periods"] => device_status_periods(&call, db),
        ["devices"] => devices(&call, db),
        ["teams"] => teams(&call, db),
        ["notifications"] => notifications(&call, db),
        ["alerts", "current"] => current_alerts(&call, db),
        _ => Err(not_found("接口不存在，接口清单见 docs/api.md")),
    };
    with_retention_notice(&call, db, &segments, result)
}

/// 按日期查的接口：查询起日落在已过保留期清理的日子里时，应答加 `retention_notice`（#36），告诉对方查不到记录不是漏检。
fn with_retention_notice(call: &CallBase<'_>, db: &mut Transaction<'_>, segments: &[&str], mut result: ApiResult) -> ApiResult {
    let first = match segments {
        ["reports", kind] => report_period(call, kind).ok().map(|(_, first, _, _)| first),
        ["stats", "completion"] | ["submissions"] | ["abnormal-events"] | ["flags"] | ["exceptions"] | ["device-status-periods"] => {
            call.date_range().ok().map(|(first, _)| first)
        }
        _ => None,
    };
    let notice = match (first, &result) {
        (Some(first), Ok(Success::Json(Value::Object(_), _))) => crate::retention::pg::notice_for(db, first)?,
        _ => None,
    };
    if let (Some(notice), Ok(Success::Json(Value::Object(body), _))) = (notice, &mut result) {
        body.insert("retention_notice".into(), Value::String(notice));
    }
    result
}

/// 报表与完成统计的设备：令牌范围内期间里曾经在用的（#63②，与报表页、点检月汇总包同口径），再按 division / team / device_id 参数筛。
fn devices_in_period(call: &CallBase<'_>, db: &mut Transaction<'_>, first: NaiveDate) -> Result<Vec<Device>, ApiError> {
    call.filter_devices(reporting::pg::devices_in_period(db, &call.scope, first)?)
}

/// 令牌范围内的设备，再按 division / team / device_id 参数筛（同 SQLite 版 `Call::selected_devices`）。
fn selected_devices(call: &CallBase<'_>, db: &mut Transaction<'_>, include_retired: bool) -> Result<Vec<Device>, ApiError> {
    let devices: Vec<Device> = if include_retired {
        crate::devices::pg::all_devices(db)?
            .into_iter()
            .filter(|d| call.scope.can_see(&d.division))
            .collect()
    } else {
        reporting::pg::visible_devices(db, &call.scope)?
    };
    call.filter_devices(devices)
}

// ---------------------------------------------------------------------------------------------
// 报表
// ---------------------------------------------------------------------------------------------

fn report_body(
    call: &CallBase<'_>,
    db: &mut Transaction<'_>,
    devices: Vec<Device>,
    first: NaiveDate,
    last: NaiveDate,
) -> Result<(reporting::PeriodReport, serde_json::Map<String, Value>, Value), ApiError> {
    let report = reporting::pg::period_report(db, &call.scope, devices, first, last, &call.now)?;
    report_data(call, report)
}

fn report(call: &CallBase<'_>, db: &mut Transaction<'_>, kind: &str) -> ApiResult {
    let (anchor, first, last, title) = report_period(call, kind)?;
    let devices = devices_in_period(call, db, first)?;
    let (_, data, page) = report_body(call, db, devices, first, last)?;
    report_finish(call, kind, anchor, (first, last, title), data, page)
}

fn completion(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let devices = devices_in_period(call, db, first)?;
    let device_count = devices.len() as i64;
    let (report, data, _) = report_body(call, db, devices, first, last)?;
    completion_finish(call, (first, last), report, data, device_count)
}

// ---------------------------------------------------------------------------------------------
// 点检记录明细
// ---------------------------------------------------------------------------------------------

fn head_from_row(row: &Row) -> Result<SubmissionHead, ApiError> {
    Ok(SubmissionHead {
        id: row.try_get(0)?,
        device_id: row.try_get(1)?,
        code: row.try_get(2)?,
        name: row.try_get(3)?,
        division: row.try_get(4)?,
        team: row.try_get(5)?,
        biz_date: row.try_get(6)?,
        shift_key: row.try_get(7)?,
        version: row.try_get(8)?,
        record_state: row.try_get(9)?,
        source: row.try_get(10)?,
        timing: row.try_get(11)?,
        signer: row.try_get(12)?,
        received_at: row.try_get(13)?,
        edit_reason: row.try_get(14)?,
        discovered_at: row.try_get(15)?,
        evidence_level: row.try_get(16)?,
        plate: row.try_get(17)?,
    })
}

/// 一批记录的点检项：一条语句按 ANY 取齐，按记录分组（各记录内按项的行号，同 SQLite 版）。
fn items_of(db: &mut Transaction<'_>, ids: &[i64]) -> Result<HashMap<i64, Vec<ItemRow>>, ApiError> {
    let mut grouped: HashMap<i64, Vec<ItemRow>> = HashMap::new();
    if ids.is_empty() {
        return Ok(grouped);
    }
    for row in db.query(
        "SELECT submission_id, item_name, status, value, note, fault_files FROM submission_items WHERE submission_id = ANY($1) ORDER BY submission_id, id",
        &[&ids],
    )? {
        let files: String = row.try_get(5)?;
        grouped
            .entry(row.try_get(0)?)
            .or_default()
            .push((row.try_get(1)?, row.try_get(2)?, row.try_get(3)?, row.try_get(4)?, fault_files(&files)));
    }
    Ok(grouped)
}

fn submissions(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let mut args = SqlArgs::new();
    let mut sql = format!(
        " WHERE s.biz_date COLLATE \"C\" BETWEEN {} AND {}",
        args.push(first.to_string()),
        args.push(last.to_string())
    );
    sql.push_str(&call.scope.pg_filter("s.division", &mut args));
    if call.choice("versions", &["current", "all"], "current")? == "current" {
        sql.push_str(" AND s.record_state='current'");
    }
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(&format!(" AND s.device_id={}", args.push(device_id)));
    }
    if let Some(division) = call.q("division") {
        sql.push_str(&format!(" AND s.division={}", args.push(division.to_string())));
    }
    if let Some(team) = call.q("team") {
        sql.push_str(&format!(" AND s.team={}", args.push(team.to_string())));
    }
    if call.q("shift").is_some() {
        let shift = call.choice("shift", &["night", "early", "mid"], "night")?;
        sql.push_str(&format!(" AND s.shift_key={}", args.push(shift.to_string())));
    }
    if call.q("abnormal_only") == Some("1") {
        sql.push_str(" AND EXISTS (SELECT 1 FROM submission_items i WHERE i.submission_id=s.id AND i.status='abnormal')");
    }
    let (page, size) = call.paging()?;
    let total = count(
        db,
        &format!("SELECT COUNT(*) FROM submissions s JOIN devices d ON d.id=s.device_id{sql}"),
        &args,
    )?;
    let (limit, offset) = (args.push(size), args.push((page - 1) * size));
    let rows = db.query(
        &format!(
            "SELECT {SUBMISSION_COLUMNS} FROM submissions s JOIN devices d ON d.id=s.device_id{sql} \
             ORDER BY s.biz_date COLLATE \"C\" DESC, s.received_at COLLATE \"C\" DESC, s.id DESC LIMIT {limit} OFFSET {offset}"
        ),
        &args.as_params(),
    )?;
    let heads: Vec<SubmissionHead> = rows.iter().map(head_from_row).collect::<Result<_, _>>()?;
    let ids: Vec<i64> = heads.iter().map(|h| h.id).collect();
    let mut items = items_of(db, &ids)?;
    let devices: Vec<i64> = heads.iter().map(|h| h.device_id).collect();
    // 只取这一页里出现的日子（按归属日期倒序，首尾就是范围）
    let span = heads.last().zip(heads.first()).and_then(|(a, b)| Some((parse_date(&a.biz_date)?, parse_date(&b.biz_date)?)));
    let hours = match span {
        Some((from, to)) => crate::sheets::pg::record_hours(db, &devices, from, to)?,
        None => HashMap::new(),
    };
    let mut data = Vec::new();
    for head in &heads {
        data.push(submission_value(call, head, &items.remove(&head.id).unwrap_or_default(), hours.get(&head.id).copied())?);
    }
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn submission_detail(call: &CallBase<'_>, db: &mut Transaction<'_>, id_text: &str) -> ApiResult {
    let Ok(submission_id) = id_text.parse::<i64>() else {
        return Err(not_found("记录不存在，或不在本令牌的事业部范围内"));
    };
    let mut args = SqlArgs::new();
    let id_mark = args.push(submission_id);
    let clause = call.scope.pg_filter("s.division", &mut args);
    let Some(row) = db.query_opt(
        &format!("SELECT {SUBMISSION_COLUMNS} FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.id={id_mark}{clause}"),
        &args.as_params(),
    )?
    else {
        return Err(not_found("记录不存在，或不在本令牌的事业部范围内"));
    };
    let head = head_from_row(&row)?;
    let items = items_of(db, &[head.id])?.remove(&head.id).unwrap_or_default();
    let hours = match parse_date(&head.biz_date) {
        Some(day) => crate::sheets::pg::record_hours(db, &[head.device_id], day, day)?.get(&head.id).copied(),
        None => None,
    };
    let mut data = submission_value(call, &head, &items, hours)?;
    let key: [&(dyn postgres::types::ToSql + Sync); 3] = [&head.device_id, &head.biz_date, &head.shift_key];
    let versions: Vec<Value> = db
        .query("SELECT id, version, record_state, source, signer, received_at FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 ORDER BY version, id", &key)?
        .iter()
        .map(|r| Ok(version_value(r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?, r.try_get(4)?, r.try_get(5)?)))
        .collect::<Result<_, ApiError>>()?;
    data["versions"] = Value::Array(versions);
    let corrections: Vec<Value> = db
        .query(
            "SELECT kind, corrector, reason, corrected_at, changes FROM record_corrections WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 ORDER BY id",
            &key,
        )?
        .iter()
        .map(|r| Ok(correction_value(r.try_get(0)?, r.try_get(1)?, r.try_get(2)?, r.try_get(3)?, r.try_get(4)?)))
        .collect::<Result<_, ApiError>>()?;
    data["corrections"] = Value::Array(corrections);
    call.ok(data, None, Some(1))
}

// ---------------------------------------------------------------------------------------------
// 清单：异常事件、标红、免检与事后补报、设备状态
// ---------------------------------------------------------------------------------------------

fn abnormal_events(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let rows = reporting::pg::event_rows(db, &call.scope, &event_filter(call)?, &call.now)?;
    let (page, size) = call.paging()?;
    let chosen = paginate(&rows, page, size);
    let counts = reporting::pg::event_exempt_shift_counts(db, &chosen, &call.now)?;
    events_finish(call, rows.len() as i64, &chosen, &counts)
}

fn flags(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let mut args = SqlArgs::new();
    let mut sql = format!(
        " WHERE substr(f.created_at,1,10) COLLATE \"C\" BETWEEN {} AND {}",
        args.push(first.to_string()),
        args.push(last.to_string())
    );
    sql.push_str(&call.scope.pg_filter("COALESCE(s.division, d.division)", &mut args));
    sql.push_str(flag_state_clause(call)?);
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(&format!(" AND f.device_id={}", args.push(device_id)));
    }
    let (page, size) = call.paging()?;
    let total = count(db, &format!("SELECT COUNT(*) {FLAG_FROM}{sql}"), &args)?;
    let (limit, offset) = (args.push(size), args.push((page - 1) * size));
    let data = pg_rows(
        db,
        &format!("SELECT {FLAG_COLUMNS} {FLAG_FROM}{sql} ORDER BY f.created_at COLLATE \"C\" DESC, f.id DESC LIMIT {limit} OFFSET {offset}"),
        &args,
        flag_value,
    )?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn exceptions(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let mut args = SqlArgs::new();
    let mut sql = format!(
        " WHERE e.biz_date COLLATE \"C\" BETWEEN {} AND {} AND e.revoked_at IS NULL",
        args.push(first.to_string()),
        args.push(last.to_string())
    );
    sql.push_str(&call.scope.pg_filter("e.division", &mut args));
    sql.push_str(exception_source_clause(call)?);
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(&format!(" AND e.device_id={}", args.push(device_id)));
    }
    let (page, size) = call.paging()?;
    let total = count(db, &format!("SELECT COUNT(*) {EXCEPTION_FROM}{sql}"), &args)?;
    let (limit, offset) = (args.push(size), args.push((page - 1) * size));
    let data = pg_rows(
        db,
        &format!(
            "SELECT {EXCEPTION_COLUMNS} {EXCEPTION_FROM}{sql} ORDER BY e.biz_date COLLATE \"C\" DESC, e.declared_at COLLATE \"C\" DESC, e.id DESC LIMIT {limit} OFFSET {offset}"
        ),
        &args,
        exception_value,
    )?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn backfill_statistics(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let month = inspection_month_of(call.date_param("date")?.unwrap_or(call.now.date_naive()));
    let devices = reporting::pg::visible_devices(db, &call.scope)?;
    let rows: Vec<(i64, String, String)> = db
        .query(
            "SELECT device_id, division, team FROM shift_exceptions WHERE source='事后补报' AND revoked_at IS NULL AND biz_date COLLATE \"C\" BETWEEN $1 AND $2",
            &[&month.first_day.to_string(), &month.last_day.to_string()],
        )?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?, r.try_get(2)?)))
        .collect::<Result<_, ApiError>>()?;
    backfill_finish(call, month, devices, rows)
}

fn device_status_periods(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let mut args = SqlArgs::new();
    let (last_mark, first_mark) = (args.push(last.to_string()), args.push(first.to_string()));
    let clause = call.scope.pg_filter("d.division", &mut args);
    let base = format!(
        "FROM device_status_periods p JOIN devices d ON d.id=p.device_id \
         WHERE p.first_day COLLATE \"C\"<={last_mark} AND (p.last_day IS NULL OR p.last_day COLLATE \"C\">={first_mark}){clause}"
    );
    let (page, size) = call.paging()?;
    let total = count(db, &format!("SELECT COUNT(*) {base}"), &args)?;
    let (limit, offset) = (args.push(size), args.push((page - 1) * size));
    let data = pg_rows(
        db,
        &format!("SELECT {STATUS_PERIOD_COLUMNS} {base} ORDER BY p.first_day COLLATE \"C\" DESC, p.id DESC LIMIT {limit} OFFSET {offset}"),
        &args,
        status_period_value,
    )?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

// ---------------------------------------------------------------------------------------------
// 基础数据
// ---------------------------------------------------------------------------------------------

fn devices(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let rows = selected_devices(call, db, call.q("include_retired") == Some("1"))?;
    let (page, size) = call.paging()?;
    let chosen = paginate(&rows, page, size);
    let today = call.now.date_naive();
    let ledger = crate::ledger::pg::load(db, chosen.clone(), today, today)?;
    let templates: HashMap<i64, String> = db
        .query("SELECT id, name FROM templates", &[])?
        .iter()
        .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
        .collect::<Result<_, ApiError>>()?;
    devices_finish(call, rows.len() as i64, &chosen, &ledger, &templates)
}

fn teams(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    let mut args = SqlArgs::new();
    let base = format!("FROM teams t WHERE TRUE{}", call.scope.pg_filter("t.division", &mut args));
    let (page, size) = call.paging()?;
    let total = count(db, &format!("SELECT COUNT(*) {base}"), &args)?;
    let (limit, offset) = (args.push(size), args.push((page - 1) * size));
    let data = pg_rows(
        db,
        &format!("SELECT {TEAM_COLUMNS} {base} ORDER BY t.division COLLATE \"C\", t.name COLLATE \"C\" LIMIT {limit} OFFSET {offset}"),
        &args,
        team_value,
    )?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

// ---------------------------------------------------------------------------------------------
// 通知拉取（排序键、游标、窗口口径见母模块说明）
// ---------------------------------------------------------------------------------------------

/// 某个来源的时间窗口条件（PostgreSQL 版 `feed_window`）：发生时刻 ≥ lower、< upper，且排在游标之后。
#[allow(clippy::too_many_arguments)]
fn feed_window(
    column: &str,
    id_column: &str,
    rank: i64,
    to_text: fn(&DateTime<Utc>) -> String,
    lower: &DateTime<Utc>,
    cursor: Option<&FeedKey>,
    upper: &DateTime<Utc>,
    args: &mut SqlArgs,
) -> String {
    let at = format!("{column} COLLATE \"C\"");
    let mut sql = format!(" AND {at}>={} AND {at}<{}", args.push(to_text(lower)), args.push(to_text(upper)));
    if let Some((moment, cursor_rank, cursor_id)) = cursor {
        let (same_second, next_second) = (to_text(moment), to_text(&(*moment + Duration::seconds(1))));
        if rank > *cursor_rank {
            sql.push_str(&format!(" AND {at}>={}", args.push(same_second)));
        } else if rank == *cursor_rank {
            let (next, same, next_again, id) = (
                args.push(next_second.clone()),
                args.push(same_second),
                args.push(next_second),
                args.push(*cursor_id),
            );
            sql.push_str(&format!(" AND ({at}>={next} OR ({at}>={same} AND {at}<{next_again} AND {id_column}>{id}))"));
        } else {
            sql.push_str(&format!(" AND {at}>={}", args.push(next_second)));
        }
    }
    sql
}

#[allow(clippy::too_many_arguments)]
fn feed_rows(
    call: &CallBase<'_>,
    db: &mut Transaction<'_>,
    sources: &[&str],
    open_only: bool,
    lower: &DateTime<Utc>,
    cursor: Option<&FeedKey>,
    upper: &DateTime<Utc>,
    limit: i64,
) -> Result<Vec<(FeedKey, Value)>, ApiError> {
    let mut items = Vec::new();
    if sources.contains(&"notice") {
        let mut args = SqlArgs::new();
        let clause = call.scope.pg_filter("n.division", &mut args);
        let window = feed_window("n.created_at", "n.id", feed_rank("notice"), factory_text, lower, cursor, upper, &mut args);
        let open = if open_only { " AND n.handled_at IS NULL" } else { "" };
        let sql = format!(
            "SELECT {NOTICE_COLUMNS} WHERE TRUE{clause}{window}{open} ORDER BY n.created_at COLLATE \"C\", n.id LIMIT {}",
            args.push(limit)
        );
        items.extend(pg_rows(db, &sql, &args, notice_item)?.into_iter().flatten());
    }
    if sources.contains(&"flag") {
        let mut args = SqlArgs::new();
        let clause = call.scope.pg_filter("COALESCE(s.division, d.division)", &mut args);
        let window = feed_window("f.created_at", "f.id", feed_rank("flag"), factory_text, lower, cursor, upper, &mut args);
        let open = if open_only { " AND f.reviewed_at IS NULL" } else { "" };
        let sql = format!(
            "SELECT {FLAG_FEED_COLUMNS} WHERE TRUE{clause}{window}{open} ORDER BY f.created_at COLLATE \"C\", f.id LIMIT {}",
            args.push(limit)
        );
        items.extend(pg_rows(db, &sql, &args, flag_item)?.into_iter().flatten());
    }
    if sources.contains(&"missed") {
        let mut args = SqlArgs::new();
        let clause = call.scope.pg_filter("v.division", &mut args);
        let window = feed_window("v.frozen_at", "v.id", feed_rank("missed"), factory_text, lower, cursor, upper, &mut args);
        let open = if open_only { " AND v.state IN ('missing','ferry_failed')" } else { "" };
        let sql = format!(
            "SELECT {MISSED_COLUMNS} WHERE TRUE{clause}{window}{open} ORDER BY v.frozen_at COLLATE \"C\", v.id LIMIT {}",
            args.push(limit)
        );
        items.extend(pg_rows(db, &sql, &args, missed_item)?.into_iter().flatten());
    }
    if sources.contains(&"queue") && call.scope.is_whole_factory() {
        let mut args = SqlArgs::new();
        let window = feed_window("finished_at", "id", feed_rank("queue"), queue_text, lower, cursor, upper, &mut args);
        let sql = format!(
            "SELECT {QUEUE_COLUMNS} WHERE state='failed'{window} ORDER BY finished_at COLLATE \"C\", id LIMIT {}",
            args.push(limit)
        );
        items.extend(pg_rows(db, &sql, &args, queue_item)?.into_iter().flatten());
    }
    items.sort_by_key(|item| item.0);
    Ok(items)
}

fn notifications(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    debug_assert_eq!(FEED_SOURCES.len(), 4);
    notifications_with(call, |sources, open_only, lower, cursor, upper, limit| {
        feed_rows(call, db, sources, open_only, lower, cursor, upper, limit)
    })
}

fn current_alerts(call: &CallBase<'_>, db: &mut Transaction<'_>) -> ApiResult {
    alerts_check(call)?;
    alerts_finish(call, crate::worker::queue::stats(db)?)
}

// ---------------------------------------------------------------------------------------------
// 照片短时效签名链接
// ---------------------------------------------------------------------------------------------

/// 打开签名链接（口径同 SQLite 版 `photo`）：校验签名与到期 → 令牌仍有效且带「照片链接」接口集 → 照片在令牌事业部范围内 → 给压缩副本。
fn photo(
    config: &MainConfig,
    limiter: &RateLimiter,
    db: &mut Transaction<'_>,
    request: &ApiRequest,
    name: &str,
    token_slot: &mut Option<ApiToken>,
    remaining: &mut Option<usize>,
) -> ApiResult {
    let token_id = photo_signature(config, request, name)?;
    let Some(token) = api_tokens::pg::find_usable_token(db, token_id)? else {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "签发该链接的令牌已吊销或过期"));
    };
    photo_admit(limiter, &token, token_slot, remaining)?;
    let Some(stored) = db.query_opt("SELECT partition, processed_at, format_pending_review FROM photo_files WHERE name=$1", &[&name])? else {
        return Err(not_found("照片不存在，或不在本令牌的事业部范围内"));
    };
    let (partition, processed_at, pending_review): (String, Option<String>, i64) = (stored.try_get(0)?, stored.try_get(1)?, stored.try_get(2)?);
    // 范围：照片所属记录（铭牌照或任一故障照）在令牌事业部范围内（记录生成时固化的事业部）
    let mut args = SqlArgs::new();
    let (plate, fault) = (args.push(name.to_string()), args.push(format!("%\"{name}\"%")));
    let clause = token.scope().pg_filter("s.division", &mut args);
    let owner = db.query_opt(
        &format!("SELECT s.id FROM submissions s WHERE (s.plate_file={plate} OR s.id IN (SELECT submission_id FROM submission_items WHERE fault_files LIKE {fault})){clause} LIMIT 1"),
        &args.as_params(),
    )?;
    if owner.is_none() {
        return Err(not_found("照片不存在，或不在本令牌的事业部范围内"));
    }
    photo_finish(config, name, &partition, processed_at.as_deref(), pending_review)
}
