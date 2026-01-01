//! 对外只读 API（/api/v1/，JSON；主系统，内网）——#19 二期，对 #5 口径（接口面与 Python 版对齐，共 15 个接口）。
//!
//! 在双端架构里的位置：只在内网主系统。项目方 2026-12-11 定：标红/漏检等通知目前只在系统内看，但要留 API 接口
//! 方便以后接入其他系统；日报、周报、月报以及里面的数据都要能通过 API 获取。本模块就是这组接口：
//!   - 令牌自查：/meta；
//!   - 报表：/reports/{daily|weekly|monthly}、/stats/completion；
//!   - 明细与清单：/submissions、/submissions/{id}、/abnormal-events、/flags、/exceptions、/exceptions/backfill-statistics、
//!     /device-status-periods；
//!   - 基础数据：/devices、/teams；
//!   - 通知拉取：/notifications（标红、漏检、系统内通知、后台任务失败合并成一条按时间排序的通知流，游标增量拉取）、
//!     /alerts/current（当前告警状态）；本系统不做任何外推（微信/短信/邮件/webhook 都不做）；
//!   - 照片短时效签名链接：/photos/{name}。
//! 完整接口清单、参数与返回字段见 docs/api.md（随代码入库，改接口必须同步改文档）。
//!
//! 口径同源（#5 第 1 条）：报表与完成统计直接调页面用的 reporting::period_report（底层 ledger::tally_period），
//! 异常清单调 reporting::event_rows，设备范围调 reporting::visible_devices，事业部范围过滤用 scope::Scope——
//! 与页面是同一组函数。本模块只做「取参数 → 调现成函数 → 转 JSON（字段白名单）」，不另写任何统计口径。
//!
//! 鉴权与防护（#5 第 3、6 条，令牌规则见 api_tokens.rs）：
//!   - 只认请求头 Authorization: Bearer <令牌>；不认网关身份头、不认地址栏里的令牌，没有匿名可读路径；
//!   - 顺序：认令牌（无/无效/过期/吊销 → 401）→ 限流（→ 429）→ 只接受 GET（→ 405）→ 接口存在（→ 404）→ 接口集（→ 403）；
//!     未匹配的地址也要先过令牌，免得未认证就能探出有哪些接口；
//!   - 强制分页（page_size 默认 50、最大 200）；单次查询日期跨度上限默认 92 天（≈3 个月，API_MAX_QUERY_DAYS 可配）；
//!   - 默认不返回照片；令牌带「照片链接」接口集时明细附短时效签名链接，只给压缩副本、永不给原图；
//!   - 每次调用（含被拒的）写 api_access_log 审计；应答带 Cache-Control: no-store。
//! 字段白名单：二维码令牌、照片文件名与指纹、服务器内部路径、任务失败原因等一律不对外。

use crate::MainConfig;
use crate::api_tokens::{self, ApiToken, CallRecord, RateLimiter, SET_LISTS, SET_MASTER, SET_NOTIFICATIONS, SET_PHOTO_LINKS, SET_RECORDS, SET_REPORTS};
use crate::devices::Device;
use crate::ledger::{CompletionTally, ShiftLedger};
use crate::reporting::{self, EventFilter};
use crate::scope::Scope;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use ei_core::calendar::{FactoryTime, Shift, at, factory_now, inspection_month_of, moment_text, parse_date, parse_moment};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde_json::{Map, Value, json};
use std::time::Instant;

/// 接口前缀。
pub const API_PREFIX: &str = "/api/v1";
/// 不给日期范围时默认取最近 7 天（含今天），省得对方漏传参数就拉一大片。
const DEFAULT_QUERY_DAYS: i64 = 7;
/// 事后补报次数达到几次在统计里标「超阈值」（#4 第 3 条③：补报次数过多要引起注意；默认 3，同 Python 版）。
/// 与补报超限通知同一个阈值，定义在 exemption_batches（#20 三期）。
pub use crate::exemption_batches::backfill_alert_threshold;
/// 队列最老一条等待超过 5 分钟算积压（同 Python 版队列页口径：正常情况下导入几秒内就被取走）。
pub const QUEUE_BACKLOG_ALERT_SECONDS: f64 = 300.0;
/// 照片盘占用告警阈值（百分比）：默认 85，环境变量 DISK_ALERT_PERCENT 可调（同 Python 版）。
fn disk_alert_percent() -> f64 {
    std::env::var("DISK_ALERT_PERCENT").ok().and_then(|v| v.parse().ok()).unwrap_or(85.0)
}

fn env_number(name: &str, default: i64) -> i64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).filter(|v: &i64| *v > 0).unwrap_or(default)
}

/// 单次查询日期跨度上限（天）：默认 92，覆盖任意连续 3 个月（安全评审 P2-15「默认 3 个月，做成配置项」）。
pub fn max_query_days() -> i64 {
    env_number("API_MAX_QUERY_DAYS", 92)
}

/// 分页默认条数。
pub fn default_page_size() -> i64 {
    env_number("API_DEFAULT_PAGE_SIZE", 50)
}

/// 分页最大条数。
pub fn max_page_size() -> i64 {
    env_number("API_MAX_PAGE_SIZE", 200)
}

/// 报表口径注脚（与页面一致，接口里随 notes 返回）。
const REPORT_NOTES: [&str; 5] = [
    "按时率 = 按时 ÷（按时 + 逾期补填 + 漏检），按时含提前填写；免检班次与尚未出结论的班次不计入（需求§7，工单 #4 Q7）。",
    "日报 = 当天；周报 = 自然周（周一至周日，周日收口）；月报 = 点检月（上月 21 日至本月 20 日）（需求§10）。",
    "漏检在本班结束 + 迟交护栏（默认 2 小时）后才判定；窗口关闭只出提醒，不判漏检（需求§7，工单 #4 第 5 条）。",
    "事业部/班组按每个班次结论生成时固化的归属汇总，设备调拨不回溯改写（工单 #4 第 8 条）。",
    "与主系统「日/周/月报」页面是同一计算函数（reporting::period_report），数字应完全一致。",
];

/// 一次 API 请求（web/mod.rs 收集好交过来）。
pub struct ApiRequest {
    /// 方法
    pub method: String,
    /// 路径
    pub path: String,
    /// 原始查询串（审计用）
    pub raw_query: String,
    /// 查询参数
    pub query: Vec<(String, String)>,
    /// Authorization 请求头
    pub authorization: Option<String>,
    /// 来源地址
    pub remote_addr: String,
}

/// 接口错误：转成 JSON 错误应答。
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

fn api_error(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError { status, code, message: message.into() }
}

fn bad_param(message: impl Into<String>) -> ApiError {
    api_error(StatusCode::BAD_REQUEST, "bad_param", message)
}

fn not_found(message: &str) -> ApiError {
    api_error(StatusCode::NOT_FOUND, "not_found", message)
}

impl From<rusqlite::Error> for ApiError {
    fn from(error: rusqlite::Error) -> Self {
        tracing::error!("只读 API 查库失败：{error:#}");
        api_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "服务器处理出错，请稍后重试")
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        tracing::error!("只读 API 处理失败：{error:#}");
        api_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "服务器处理出错，请稍后重试")
    }
}

/// 处理结果：成功的 JSON 体与返回条数，或照片二进制。
enum Success {
    Json(Value, Option<i64>),
    Photo(Vec<u8>),
}

type ApiResult = Result<Success, ApiError>;

/// 一次调用的上下文。
struct Call<'a> {
    config: &'a MainConfig,
    conn: &'a Connection,
    token: &'a ApiToken,
    scope: Scope,
    query: &'a [(String, String)],
    now: FactoryTime,
}

impl Call<'_> {
    fn q(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    fn date_param(&self, name: &str) -> Result<Option<NaiveDate>, ApiError> {
        match self.q(name) {
            None => Ok(None),
            Some(text) => parse_date(text).map(Some).ok_or_else(|| bad_param(format!("参数 {name} 须为 YYYY-MM-DD 格式的日期"))),
        }
    }

    /// from/to（含两端，厂区日期）。都不给 = 最近 7 天；只给一端按 7 天补另一端；跨度超上限 400。
    fn date_range(&self) -> Result<(NaiveDate, NaiveDate), ApiError> {
        let today = self.now.date_naive();
        let (first, last) = match (self.date_param("from")?, self.date_param("to")?) {
            (None, None) => (today - Duration::days(DEFAULT_QUERY_DAYS - 1), today),
            (Some(first), None) => (first, first + Duration::days(DEFAULT_QUERY_DAYS - 1)),
            (None, Some(last)) => (last - Duration::days(DEFAULT_QUERY_DAYS - 1), last),
            (Some(first), Some(last)) => (first, last),
        };
        if first > last {
            return Err(bad_param("参数 from 不能晚于 to"));
        }
        if (last - first).num_days() + 1 > max_query_days() {
            return Err(api_error(StatusCode::BAD_REQUEST, "span_too_large", format!("单次查询日期跨度不能超过 {} 天，请分段查询", max_query_days())));
        }
        Ok((first, last))
    }

    fn int_param(&self, name: &str, default: Option<i64>, minimum: i64, maximum: i64) -> Result<Option<i64>, ApiError> {
        match self.q(name) {
            None => Ok(default),
            Some(text) => {
                let value: i64 = text.parse().map_err(|_| bad_param(format!("参数 {name} 须为整数")))?;
                if value < minimum || value > maximum {
                    return Err(bad_param(format!("参数 {name} 须在 {minimum} 至 {maximum} 之间")));
                }
                Ok(Some(value))
            }
        }
    }

    fn choice<'c>(&self, name: &str, choices: &[&'c str], default: &'c str) -> Result<&'c str, ApiError> {
        let value = self.q(name).unwrap_or(default);
        choices.iter().find(|c| **c == value).copied().ok_or_else(|| bad_param(format!("参数 {name} 只能是 {}", choices.join(" / "))))
    }

    /// 强制分页：page 从 1 起；page_size 默认 50，最大 200。
    fn paging(&self) -> Result<(i64, i64), ApiError> {
        Ok((
            self.int_param("page", Some(1), 1, 1_000_000)?.unwrap_or(1),
            self.int_param("page_size", Some(default_page_size()), 1, max_page_size())?.unwrap_or(50),
        ))
    }

    /// 成功应答的统一外形：{"ok": true, "data": ..., "page": {...}, "query": {...}}。
    fn ok(&self, data: Value, page: Option<Value>, count: Option<i64>) -> ApiResult {
        let mut body = Map::new();
        body.insert("ok".into(), Value::Bool(true));
        let count = count.or_else(|| data.as_array().map(|a| a.len() as i64));
        body.insert("data".into(), data);
        if let Some(page) = page {
            body.insert("page".into(), page);
        }
        body.insert("query".into(), Value::Object(self.query.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect()));
        Ok(Success::Json(Value::Object(body), count))
    }

    /// 令牌范围内的在用设备，再按 division / team / device_id 参数筛（按设备当前归属挑设备；统计仍按固化归属汇总）。
    fn selected_devices(&self, include_retired: bool) -> Result<Vec<Device>, ApiError> {
        let mut devices: Vec<Device> = if include_retired {
            crate::devices::all_devices(self.conn)?.into_iter().filter(|d| self.scope.can_see(&d.division)).collect()
        } else {
            reporting::visible_devices(self.conn, &self.scope)?
        };
        if let Some(division) = self.q("division") {
            devices.retain(|d| d.division == division);
        }
        if let Some(team) = self.q("team") {
            devices.retain(|d| d.team == team);
        }
        if let Some(device_id) = self.int_param("device_id", None, 1, i64::MAX)? {
            devices.retain(|d| d.id == device_id);
            if devices.is_empty() {
                return Err(not_found("设备不存在，或不在本令牌的事业部范围内"));
            }
        }
        Ok(devices)
    }

    /// 照片短时效签名链接（只在令牌带「照片链接」接口集时给）。给相对路径：对方拿调接口用的入口地址拼上即可。
    fn photo_link(&self, name: Option<&str>) -> Result<Value, ApiError> {
        let Some(name) = name.filter(|n| !n.is_empty()) else { return Ok(Value::Null) };
        if !self.token.has_set(SET_PHOTO_LINKS) {
            return Ok(Value::Null);
        }
        let secret = api_tokens::link_secret(self.config)?;
        let expires = Utc::now().timestamp() + api_tokens::photo_link_seconds();
        let signature = api_tokens::sign_photo_link(&secret, self.token.id, name, expires);
        let expires_at = DateTime::from_timestamp(expires, 0).unwrap_or_default().to_rfc3339_opts(chrono::SecondsFormat::Millis, false);
        Ok(json!({"path": format!("{API_PREFIX}/photos/{name}?t={}&e={expires}&s={signature}", self.token.id), "expires_at": expires_at, "variant": "压缩副本"}))
    }
}

fn page_info(page: i64, size: i64, total: i64) -> Value {
    json!({"page": page, "page_size": size, "total": total, "has_more": page * size < total})
}

fn paginate<T: Clone>(rows: &[T], page: i64, size: i64) -> Vec<T> {
    rows.iter().skip(((page - 1) * size) as usize).take(size as usize).cloned().collect()
}

fn device_brief(id: i64, code: &str, name: &str) -> Value {
    json!({"id": id, "code": code, "name": name})
}

fn shift_name(key: &str) -> String {
    Shift::from_key(key).map(|s| s.name().to_string()).unwrap_or_else(|| key.to_string())
}

/// 一组「设备×班次」计数转 JSON（字段口径见 docs/api.md 5.2）。
fn tally_json(tally: &CompletionTally) -> Map<String, Value> {
    let value = json!({
        "on_time": tally.on_time, "early": tally.early, "late": tally.late, "missing": tally.missing,
        "exempt_declared": tally.exempt_declared, "exempt_backfilled": tally.exempt_backfilled, "exempt_device_status": tally.exempt_device_status,
        "concluded": tally.concluded(), "on_time_rate": tally.on_time_rate(), "on_time_rate_text": tally.on_time_rate_text(),
    });
    value.as_object().cloned().unwrap_or_default()
}

fn with(mut base: Map<String, Value>, extra: Map<String, Value>) -> Value {
    base.extend(extra);
    Value::Object(base)
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// 入口：鉴权、限流、分派、审计
// ---------------------------------------------------------------------------------------------

/// 处理一个 /api/ 请求（在阻塞线程池里执行）。
pub fn handle(config: &MainConfig, limiter: &RateLimiter, request: ApiRequest) -> Response {
    let started = Instant::now();
    if let Some(text) = crate::restore::maintenance_message(config) {
        // 正在恢复数据：主库可能正被写回，不查库、不记审计，请对方稍后再取
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "maintenance", &text, &[("Retry-After", "60".into())]);
    }
    let connection = match crate::store::open_main(config) {
        Ok(c) => c,
        Err(error) => {
            tracing::error!("只读 API 打开主库失败：{error:#}");
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "数据库暂时打不开，请稍后重试", &[]);
        }
    };
    let mut token: Option<ApiToken> = None;
    let mut remaining: Option<usize> = None;
    let outcome = dispatch(config, limiter, &connection, &request, &mut token, &mut remaining);
    let (mut response, count, note) = match outcome {
        Ok(Success::Json(body, count)) => ((StatusCode::OK, axum::Json(body)).into_response(), count, String::new()),
        Ok(Success::Photo(bytes)) => {
            let mut response = (StatusCode::OK, bytes).into_response();
            // 只给压缩工作副本（统一 JPEG），永不给原图
            response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            (response, Some(1), String::new())
        }
        Err(error) => {
            let mut extra: Vec<(&str, String)> = Vec::new();
            if error.status == StatusCode::UNAUTHORIZED {
                extra.push(("WWW-Authenticate", "Bearer realm=\"equip-inspection-readonly-api\"".into()));
            }
            if error.status == StatusCode::TOO_MANY_REQUESTS {
                extra.push(("Retry-After", "60".into()));
            }
            (error_response(error.status, error.code, &error.message, &extra), None, error.code.to_string())
        }
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(left) = remaining {
        response.headers_mut().insert("X-RateLimit-Limit", HeaderValue::from(api_tokens::rate_limit_per_minute()));
        response.headers_mut().insert("X-RateLimit-Remaining", HeaderValue::from(left));
    }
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
    if let Err(error) = api_tokens::record_call(&connection, &record) {
        tracing::error!("只读 API 审计写入失败：{error:#}");
    }
    response
}

fn error_response(status: StatusCode, code: &str, message: &str, extra: &[(&str, String)]) -> Response {
    let mut response = (status, axum::Json(json!({"ok": false, "error": {"code": code, "message": message}}))).into_response();
    for (name, value) in extra {
        if let (Ok(name), Ok(value)) = (axum::http::HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            response.headers_mut().insert(name, value);
        }
    }
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn bearer(request: &ApiRequest) -> String {
    let header = request.authorization.clone().unwrap_or_default();
    match header.split_once(' ') {
        Some((scheme, value)) if scheme.eq_ignore_ascii_case("bearer") => value.trim().to_string(),
        _ => String::new(),
    }
}

/// 接口 → 所属接口集（None 表示任何有效令牌都可调，如 /meta）。
fn endpoint_set(segments: &[&str]) -> Option<Option<&'static str>> {
    Some(match segments {
        ["meta"] => None,
        ["reports", _] | ["stats", "completion"] => Some(SET_REPORTS),
        ["submissions"] | ["submissions", _] => Some(SET_RECORDS),
        ["abnormal-events"] | ["flags"] | ["exceptions"] | ["exceptions", "backfill-statistics"] | ["device-status-periods"] => Some(SET_LISTS),
        ["devices"] | ["teams"] => Some(SET_MASTER),
        ["notifications"] | ["alerts", "current"] => Some(SET_NOTIFICATIONS),
        _ => return None,
    })
}

fn dispatch(
    config: &MainConfig,
    limiter: &RateLimiter,
    connection: &Connection,
    request: &ApiRequest,
    token_slot: &mut Option<ApiToken>,
    remaining: &mut Option<usize>,
) -> ApiResult {
    let rest = request.path.strip_prefix(API_PREFIX).unwrap_or("");
    let segments: Vec<&str> = rest.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if request.path.starts_with(&format!("{API_PREFIX}/")) && matches!(segments.as_slice(), ["photos", _]) {
        // 照片签名链接：自带签名鉴权，不走 Bearer 令牌（链接要能直接被对方系统下载）
        return photo(config, limiter, connection, request, segments[1], token_slot, remaining);
    }
    let token = match api_tokens::verify_token(connection, &bearer(request))? {
        Ok(token) => token,
        Err((code, message)) => return Err(api_error(StatusCode::UNAUTHORIZED, code, message)),
    };
    *token_slot = Some(token.clone());
    match limiter.admit(token.id) {
        Ok(left) => *remaining = Some(left),
        Err("rate_limited") => {
            return Err(api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", format!("本令牌每分钟最多调用 {} 次，请稍后再试", api_tokens::rate_limit_per_minute())));
        }
        Err(_) => return Err(api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited_global", "只读 API 当前调用量已达总上限，请稍后再试")),
    }
    if request.method != "GET" {
        return Err(api_error(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "只读 API 只接受 GET"));
    }
    if !request.path.starts_with(&format!("{API_PREFIX}/")) {
        return Err(not_found("接口不存在：只读 API 的地址以 /api/v1/ 开头"));
    }
    let Some(needed) = endpoint_set(&segments) else { return Err(not_found("接口不存在，接口清单见 docs/api.md")) };
    if let Some(set) = needed {
        if !token.has_set(set) {
            let description = api_tokens::ENDPOINT_SETS.iter().find(|(k, _)| *k == set).map(|(_, d)| *d).unwrap_or_default();
            return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", format!("本令牌未授权接口集「{set}」（{description}）")));
        }
    }
    let call = Call { config, conn: connection, scope: token.scope(), token: &token, query: &request.query, now: factory_now() };
    match segments.as_slice() {
        ["meta"] => meta(&call),
        ["reports", kind] => report(&call, kind),
        ["stats", "completion"] => completion(&call),
        ["submissions"] => submissions(&call),
        ["submissions", id] => submission_detail(&call, id),
        ["abnormal-events"] => abnormal_events(&call),
        ["flags"] => flags(&call),
        ["exceptions"] => exceptions(&call),
        ["exceptions", "backfill-statistics"] => backfill_statistics(&call),
        ["device-status-periods"] => device_status_periods(&call),
        ["devices"] => devices(&call),
        ["teams"] => teams(&call),
        ["notifications"] => notifications(&call),
        ["alerts", "current"] => current_alerts(&call),
        _ => Err(not_found("接口不存在，接口清单见 docs/api.md")),
    }
}

// ---------------------------------------------------------------------------------------------
// 令牌自查与报表（需求§7、§10）
// ---------------------------------------------------------------------------------------------

fn meta(call: &Call<'_>) -> ApiResult {
    let token = call.token;
    call.ok(
        json!({
            "api_version": "v1",
            "token": {"id": token.id, "name": token.name, "expires_at": token.expires_at, "divisions": token.divisions, "endpoint_sets": token.endpoint_sets},
            "limits": {
                "max_query_days": max_query_days(), "default_page_size": default_page_size(), "max_page_size": max_page_size(),
                "rate_limit_per_minute": api_tokens::rate_limit_per_minute(), "photo_link_seconds": api_tokens::photo_link_seconds(),
            },
            "server_time": call.now.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        }),
        None,
        Some(1),
    )
}

/// 报表汇总 + 有问题设备（分页）。调的是页面同一个 reporting::period_report。
fn report_body(call: &Call<'_>, devices: Vec<Device>, first: NaiveDate, last: NaiveDate) -> Result<(reporting::PeriodReport, Map<String, Value>, Value), ApiError> {
    let report = reporting::period_report(call.conn, &call.scope, devices, first, last, &call.now)?;
    let (page, size) = call.paging()?;
    let chosen = paginate(&report.problem_devices, page, size);
    let mut data = Map::new();
    data.insert("overall".into(), Value::Object(tally_json(&report.overall)));
    data.insert("by_division".into(), report.by_division.iter().map(|(division, t)| with(object(json!({"division": division})), tally_json(t))).collect());
    data.insert(
        "by_team".into(),
        report.by_team.iter().map(|((division, team), t)| with(object(json!({"division": division, "team": team})), tally_json(t))).collect(),
    );
    data.insert(
        "problem_devices".into(),
        chosen
            .iter()
            .map(|(device, t)| {
                json!({
                    "device": device_brief(device.id, &device.code, &device.name), "division": device.division, "team": device.team,
                    "late": t.late, "missing": t.missing, "exempt_backfilled": t.exempt_backfilled, "details": t.details,
                })
            })
            .collect(),
    );
    data.insert("notes".into(), json!(REPORT_NOTES));
    let total = report.problem_devices.len() as i64;
    Ok((report, data, page_info(page, size, total)))
}

fn report(call: &Call<'_>, kind: &str) -> ApiResult {
    let mode = match kind {
        "daily" => "day",
        "weekly" => "week",
        "monthly" => "month",
        _ => return Err(not_found("报表类型只有 daily / weekly / monthly")),
    };
    let anchor = call.date_param("date")?.unwrap_or(call.now.date_naive());
    let (first, last, title) = reporting::report_period(mode, anchor);
    let (_, mut data, page) = report_body(call, call.selected_devices(false)?, first, last)?;
    let mut period = json!({"kind": kind, "first_day": first.to_string(), "last_day": last.to_string(), "title": title});
    if kind == "monthly" {
        // 封账口径（业务规格 第 7 条：次月 21 日 06:00 出上月汇总）：过了这个时刻，该点检月的数字不再变化
        let month = inspection_month_of(anchor);
        let sealed_at = at(month.last_day + Duration::days(1), chrono::NaiveTime::from_hms_opt(6, 0, 0).unwrap_or_default());
        period["month_label"] = json!(month.label());
        period["sealed"] = json!(call.now >= sealed_at);
        period["sealed_at"] = json!(sealed_at.format("%Y-%m-%dT%H:%M:%S%:z").to_string());
    }
    let count = data["problem_devices"].as_array().map(|a| a.len() as i64);
    let mut body = object(json!({"period": period}));
    body.append(&mut data);
    call.ok(Value::Object(body), Some(page), count)
}

fn completion(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let devices = call.selected_devices(false)?;
    let (report, mut data, _) = report_body(call, devices.clone(), first, last)?;
    data.remove("problem_devices");
    let (page, size) = call.paging()?;
    let chosen = paginate(&report.by_device, page, size);
    let by_device: Vec<Value> = chosen
        .iter()
        .map(|(device, t)| {
            with(
                object(json!({"device": device_brief(device.id, &device.code, &device.name), "division": device.division, "team": device.team})),
                {
                    let mut m = tally_json(t);
                    m.insert("details".into(), json!(t.details));
                    m
                },
            )
        })
        .collect();
    let mut body = object(json!({"period": {"first_day": first.to_string(), "last_day": last.to_string()}}));
    body.append(&mut data);
    body.insert("by_device".into(), Value::Array(by_device));
    call.ok(Value::Object(body), Some(page_info(page, size, devices.len() as i64)), Some(chosen.len() as i64))
}

// ---------------------------------------------------------------------------------------------
// 点检记录明细（需求§5）
// ---------------------------------------------------------------------------------------------

/// 记录查询列（s = submissions，d = devices）。
const SUBMISSION_COLUMNS: &str = "s.id, s.device_id, d.code, d.name, s.division, s.team, s.biz_date, s.shift_key, s.version, s.record_state, s.source, \
    s.timing, s.signer, s.received_at, s.edit_reason, s.discovered_at, s.evidence_level, s.plate_file";

fn fault_files(text: &str) -> Vec<String> {
    serde_json::from_str(text).unwrap_or_default()
}

/// 一条记录转 JSON（字段白名单，口径见 docs/api.md 5.4）。
fn submission_json(call: &Call<'_>, row: &rusqlite::Row<'_>) -> Result<Value, ApiError> {
    let id: i64 = row.get(0)?;
    let timing: String = row.get(11)?;
    let plate: Option<String> = row.get(17)?;
    let mut statement = call.conn.prepare("SELECT item_name, status, value, note, fault_files FROM submission_items WHERE submission_id=? ORDER BY id")?;
    let items: Vec<(String, String, String, String, Vec<String>)> = statement
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, fault_files(&r.get::<_, String>(4)?))))?
        .collect::<Result<_, _>>()?;
    let fault_count: usize = items.iter().map(|i| i.4.len()).sum();
    let mut item_values = Vec::new();
    for (name, status, value, note, files) in &items {
        let extra: Vec<Value> = files.iter().skip(1).map(|f| call.photo_link(Some(f))).collect::<Result<_, _>>()?;
        item_values.push(json!({
            "item_name": name, "status": status, "value": value, "note": note, "has_fault_photo": !files.is_empty(),
            "fault_photo_link": call.photo_link(files.first().map(String::as_str))?,
            // #12 第 6 条：第 2、3 张故障照的链接（没有则为空列表；未授权照片链接时各项为 null）
            "extra_fault_photo_links": extra,
        }));
    }
    let mut photos = json!({"plate": plate.is_some(), "fault_count": fault_count});
    if call.token.has_set(SET_PHOTO_LINKS) {
        photos["plate_link"] = call.photo_link(plate.as_deref())?;
    }
    Ok(json!({
        "id": id, "device": device_brief(row.get(1)?, &row.get::<_, String>(2)?, &row.get::<_, String>(3)?),
        "division": row.get::<_, String>(4)?, "team": row.get::<_, String>(5)?, "biz_date": row.get::<_, String>(6)?,
        "shift_key": row.get::<_, String>(7)?, "shift_name": shift_name(&row.get::<_, String>(7)?), "version": row.get::<_, i64>(8)?,
        "record_state": row.get::<_, String>(9)?, "source": row.get::<_, String>(10)?,
        "timing_name": crate::corrections::timing_name(&timing), "timing": timing,
        "signer": row.get::<_, String>(12)?, "received_at": row.get::<_, String>(13)?, "edit_reason": row.get::<_, String>(14)?,
        "discovered_at": row.get::<_, Option<String>>(15)?.unwrap_or_default(),
        "evidence_level": row.get::<_, Option<String>>(16)?.unwrap_or_else(|| "校验中".into()),
        "abnormal_item_count": items.iter().filter(|i| i.1 == "abnormal").count(), "photos": photos, "items": item_values,
    }))
}

fn submissions(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let (clause, mut parameters) = call.scope.sql("s.division");
    let mut sql = format!(" WHERE s.biz_date BETWEEN ? AND ?{clause}");
    parameters.insert(0, SqlValue::Text(last.to_string()));
    parameters.insert(0, SqlValue::Text(first.to_string()));
    if call.choice("versions", &["current", "all"], "current")? == "current" {
        sql.push_str(" AND s.record_state='current'");
    }
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(" AND s.device_id=?");
        parameters.push(SqlValue::Integer(device_id));
    }
    if let Some(division) = call.q("division") {
        sql.push_str(" AND s.division=?");
        parameters.push(SqlValue::Text(division.into()));
    }
    if let Some(team) = call.q("team") {
        sql.push_str(" AND s.team=?");
        parameters.push(SqlValue::Text(team.into()));
    }
    if call.q("shift").is_some() {
        sql.push_str(" AND s.shift_key=?");
        parameters.push(SqlValue::Text(call.choice("shift", &["night", "early", "mid"], "night")?.into()));
    }
    if call.q("abnormal_only") == Some("1") {
        sql.push_str(" AND EXISTS (SELECT 1 FROM submission_items i WHERE i.submission_id=s.id AND i.status='abnormal')");
    }
    let (page, size) = call.paging()?;
    let total: i64 = call.conn.query_row(&format!("SELECT COUNT(*) FROM submissions s JOIN devices d ON d.id=s.device_id{sql}"), params_from_iter(parameters.iter()), |r| r.get(0))?;
    parameters.push(SqlValue::Integer(size));
    parameters.push(SqlValue::Integer((page - 1) * size));
    let mut statement = call.conn.prepare(&format!(
        "SELECT {SUBMISSION_COLUMNS} FROM submissions s JOIN devices d ON d.id=s.device_id{sql} ORDER BY s.biz_date DESC, s.received_at DESC, s.id DESC LIMIT ? OFFSET ?"
    ))?;
    let mut rows = statement.query(params_from_iter(parameters.iter()))?;
    let mut data = Vec::new();
    while let Some(row) = rows.next()? {
        data.push(submission_json(call, row)?);
    }
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn submission_detail(call: &Call<'_>, id_text: &str) -> ApiResult {
    let Ok(submission_id) = id_text.parse::<i64>() else { return Err(not_found("记录不存在，或不在本令牌的事业部范围内")) };
    let (clause, mut parameters) = call.scope.sql("s.division");
    parameters.insert(0, SqlValue::Integer(submission_id));
    let mut statement = call.conn.prepare(&format!("SELECT {SUBMISSION_COLUMNS} FROM submissions s JOIN devices d ON d.id=s.device_id WHERE s.id=?{clause}"))?;
    let mut rows = statement.query(params_from_iter(parameters.iter()))?;
    let Some(row) = rows.next()? else { return Err(not_found("记录不存在，或不在本令牌的事业部范围内")) };
    let mut data = submission_json(call, row)?;
    let (device_id, biz_date, shift_key): (i64, String, String) = (row.get(1)?, row.get(6)?, row.get(7)?);
    let mut statement = call.conn.prepare("SELECT id, version, record_state, source, signer, received_at FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY version, id")?;
    let versions: Vec<Value> = statement
        .query_map(rusqlite::params![device_id, biz_date, shift_key], |r| {
            Ok(json!({"id": r.get::<_, i64>(0)?, "version": r.get::<_, i64>(1)?, "record_state": r.get::<_, String>(2)?, "source": r.get::<_, String>(3)?,
                      "signer": r.get::<_, String>(4)?, "received_at": r.get::<_, String>(5)?}))
        })?
        .collect::<Result<_, _>>()?;
    data["versions"] = Value::Array(versions);
    // 后台更正/期后修订留痕（业务规格 第 5 条，#20 三期；口径同 Python api_v1：changes 按行拆成列表）
    let mut statement = call.conn.prepare(
        "SELECT kind, corrector, reason, corrected_at, changes FROM record_corrections WHERE device_id=? AND biz_date=? AND shift_key=? ORDER BY id",
    )?;
    let corrections: Vec<Value> = statement
        .query_map(rusqlite::params![device_id, biz_date, shift_key], |r| {
            let changes: String = r.get(4)?;
            Ok(json!({"kind": r.get::<_, String>(0)?, "corrector": r.get::<_, String>(1)?, "reason": r.get::<_, String>(2)?,
                      "corrected_at": r.get::<_, String>(3)?, "changes": changes.lines().collect::<Vec<_>>()}))
        })?
        .collect::<Result<_, _>>()?;
    data["corrections"] = Value::Array(corrections);
    call.ok(data, None, Some(1))
}

// ---------------------------------------------------------------------------------------------
// 清单：异常事件、标红、免检与事后补报、设备状态（需求§2、§4、§8）
// ---------------------------------------------------------------------------------------------

fn abnormal_events(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let state = call.choice("state", &["all", "open", "closed"], "all")?;
    let filter = EventFilter {
        only_open: state == "open",
        only_closed: state == "closed",
        device_id: call.int_param("device_id", None, 1, i64::MAX)?,
        period: Some((first, last)),
        include_voided: call.q("include_voided") == Some("1"),
    };
    // 与页面、导出同一个取数函数（reporting::event_rows）
    let rows = reporting::event_rows(call.conn, &call.scope, &filter, &call.now)?;
    let (page, size) = call.paging()?;
    let mut data = Vec::new();
    for row in paginate(&rows, page, size) {
        data.push(json!({
            "id": row.id, "device": device_brief(row.device_id, &row.code, &row.name), "division": row.division, "team": row.team,
            "item_name": row.item_name, "opened_at": row.opened_at, "last_seen_at": row.last_seen_at, "closed_at": row.closed_at,
            "duration_minutes": row.duration_minutes, "duration_text": row.duration_text, "state": row.state, "state_text": row.state_text,
            "close_mode": row.close_mode, "void_state": row.void_state, "erp_no": row.erp_order,
            "exempt_shifts": reporting::event_exempt_shift_count(call.conn, &row, &call.now)?,
        }));
    }
    call.ok(Value::Array(data), Some(page_info(page, size, rows.len() as i64)), None)
}

fn flags(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    // 范围口径与「标红待复核」页相同：按记录生成时固化的事业部（没有记录的按设备当前事业部）
    let (clause, mut parameters) = call.scope.sql("COALESCE(s.division, d.division)");
    let mut sql = format!(" WHERE substr(f.created_at,1,10) BETWEEN ? AND ?{clause}");
    parameters.insert(0, SqlValue::Text(last.to_string()));
    parameters.insert(0, SqlValue::Text(first.to_string()));
    match call.choice("state", &["pending", "reviewed", "all"], "pending")? {
        "pending" => sql.push_str(" AND f.reviewed_at IS NULL"),
        "reviewed" => sql.push_str(" AND f.reviewed_at IS NOT NULL"),
        _ => {}
    }
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(" AND f.device_id=?");
        parameters.push(SqlValue::Integer(device_id));
    }
    let base = "FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id";
    let (page, size) = call.paging()?;
    let total: i64 = call.conn.query_row(&format!("SELECT COUNT(*) {base}{sql}"), params_from_iter(parameters.iter()), |r| r.get(0))?;
    parameters.push(SqlValue::Integer(size));
    parameters.push(SqlValue::Integer((page - 1) * size));
    let mut statement = call.conn.prepare(&format!(
        "SELECT f.id, f.device_id, d.code, d.name, COALESCE(s.division, d.division), f.submission_id, f.kind, f.detail, f.created_at, f.reviewed_at, f.reviewer, \
         f.review_note, f.risk, f.dispute_hold, f.staff_reviewed_at, f.staff_reviewer, f.staff_review_note {base}{sql} ORDER BY f.created_at DESC, f.id DESC LIMIT ? OFFSET ?"
    ))?;
    let data: Vec<Value> = statement
        .query_map(params_from_iter(parameters.iter()), |r| {
            let reviewed: Option<String> = r.get(9)?;
            let (risk, staff_reviewed): (String, Option<String>) = (r.get(12)?, r.get(14)?);
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "device": device_brief(r.get(1)?, &r.get::<_, String>(2)?, &r.get::<_, String>(3)?),
                "division": r.get::<_, String>(4)?, "submission_id": r.get::<_, i64>(5)?, "kind": r.get::<_, String>(6)?, "detail": r.get::<_, String>(7)?,
                // #11 第 3 条：复核阶段（高危须设备部门终核才闭环，事业部初核意见单列在 staff_*）与争议保留，口径同 Python api_v1
                "created_at": r.get::<_, String>(8)?,
                "review_stage": crate::flag_review::stage_text(&risk, reviewed.as_deref(), staff_reviewed.as_deref()), "reviewed_at": reviewed,
                "reviewer": r.get::<_, Option<String>>(10)?, "review_note": r.get::<_, Option<String>>(11)?, "risk": risk,
                "dispute_hold": r.get::<_, i64>(13)? != 0, "staff_reviewed_at": staff_reviewed, "staff_reviewer": r.get::<_, Option<String>>(15)?,
                "staff_review_note": r.get::<_, Option<String>>(16)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn exceptions(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let (clause, mut parameters) = call.scope.sql("e.division");
    let mut sql = format!(" WHERE e.biz_date BETWEEN ? AND ? AND e.revoked_at IS NULL{clause}");
    parameters.insert(0, SqlValue::Text(last.to_string()));
    parameters.insert(0, SqlValue::Text(first.to_string()));
    match call.choice("source", &["all", "on_shift", "backfill"], "all")? {
        "on_shift" => sql.push_str(" AND e.source IN ('采集端申报','后台申报')"),
        "backfill" => sql.push_str(" AND e.source='事后补报'"),
        _ => {}
    }
    if let Some(device_id) = call.int_param("device_id", None, 1, i64::MAX)? {
        sql.push_str(" AND e.device_id=?");
        parameters.push(SqlValue::Integer(device_id));
    }
    let base = "FROM shift_exceptions e JOIN devices d ON d.id=e.device_id";
    let (page, size) = call.paging()?;
    let total: i64 = call.conn.query_row(&format!("SELECT COUNT(*) {base}{sql}"), params_from_iter(parameters.iter()), |r| r.get(0))?;
    parameters.push(SqlValue::Integer(size));
    parameters.push(SqlValue::Integer((page - 1) * size));
    let mut statement = call.conn.prepare(&format!(
        "SELECT e.id, e.device_id, d.code, d.name, e.division, e.team, e.biz_date, e.shift_key, e.reason, e.declarer, e.declared_at, e.source, e.batch_id \
         {base}{sql} ORDER BY e.biz_date DESC, e.declared_at DESC, e.id DESC LIMIT ? OFFSET ?"
    ))?;
    let data: Vec<Value> = statement
        .query_map(params_from_iter(parameters.iter()), |r| {
            let source: String = r.get(11)?;
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "device": device_brief(r.get(1)?, &r.get::<_, String>(2)?, &r.get::<_, String>(3)?),
                "division": r.get::<_, String>(4)?, "team": r.get::<_, String>(5)?, "biz_date": r.get::<_, String>(6)?,
                "shift_key": r.get::<_, String>(7)?, "shift_name": shift_name(&r.get::<_, String>(7)?), "reason": r.get::<_, String>(8)?,
                "declarer": r.get::<_, String>(9)?, "declared_at": r.get::<_, String>(10)?, "backfilled": source == "事后补报", "source": source,
                // 批量免检申报的批次号（#11 第 4 条）；逐条申报、采集端申报与事后补报为 null
                "batch_id": r.get::<_, Option<i64>>(12)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

fn backfill_statistics(call: &Call<'_>) -> ApiResult {
    let month = inspection_month_of(call.date_param("date")?.unwrap_or(call.now.date_naive()));
    let devices: std::collections::HashMap<i64, Device> = reporting::visible_devices(call.conn, &call.scope)?.into_iter().map(|d| (d.id, d)).collect();
    let mut statement = call.conn.prepare("SELECT device_id, division, team FROM shift_exceptions WHERE source='事后补报' AND revoked_at IS NULL AND biz_date BETWEEN ? AND ?")?;
    let rows: Vec<(i64, String, String)> = statement
        .query_map([month.first_day.to_string(), month.last_day.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut by_device: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    let mut by_group: std::collections::BTreeMap<(String, String), i64> = std::collections::BTreeMap::new();
    for (device_id, division, team) in rows.into_iter().filter(|(id, ..)| devices.contains_key(id)) {
        *by_device.entry(device_id).or_default() += 1;
        *by_group.entry((division, team)).or_default() += 1;
    }
    let mut ranked: Vec<(i64, i64)> = by_device.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(devices[&a.0].code.cmp(&devices[&b.0].code)));
    let (page, size) = call.paging()?;
    let chosen = paginate(&ranked, page, size);
    let threshold = backfill_alert_threshold();
    let data = json!({
        "month_label": month.label(), "threshold": threshold,
        "by_group": by_group.iter().map(|((division, team), count)| json!({"division": division, "team": team, "count": count})).collect::<Vec<_>>(),
        "by_device": chosen.iter().map(|(id, count)| {
            let device = &devices[id];
            json!({"device": device_brief(device.id, &device.code, &device.name), "count": count, "over_threshold": *count >= threshold})
        }).collect::<Vec<_>>(),
    });
    call.ok(data, Some(page_info(page, size, ranked.len() as i64)), Some(chosen.len() as i64))
}

fn device_status_periods(call: &Call<'_>) -> ApiResult {
    let (first, last) = call.date_range()?;
    let (clause, mut parameters) = call.scope.sql("d.division");
    parameters.insert(0, SqlValue::Text(first.to_string()));
    parameters.insert(0, SqlValue::Text(last.to_string()));
    let base = format!("FROM device_status_periods p JOIN devices d ON d.id=p.device_id WHERE p.first_day<=? AND (p.last_day IS NULL OR p.last_day>=?){clause}");
    let (page, size) = call.paging()?;
    let total: i64 = call.conn.query_row(&format!("SELECT COUNT(*) {base}"), params_from_iter(parameters.iter()), |r| r.get(0))?;
    parameters.push(SqlValue::Integer(size));
    parameters.push(SqlValue::Integer((page - 1) * size));
    let mut statement = call.conn.prepare(&format!(
        "SELECT p.id, p.device_id, d.code, d.name, d.division, p.status, p.first_day, p.last_day, p.set_by, p.set_at, p.reason {base} \
         ORDER BY p.first_day DESC, p.id DESC LIMIT ? OFFSET ?"
    ))?;
    let data: Vec<Value> = statement
        .query_map(params_from_iter(parameters.iter()), |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?, "device": device_brief(r.get(1)?, &r.get::<_, String>(2)?, &r.get::<_, String>(3)?), "division": r.get::<_, String>(4)?,
                "status": r.get::<_, String>(5)?, "first_day": r.get::<_, String>(6)?, "last_day": r.get::<_, Option<String>>(7)?,
                "set_by": r.get::<_, String>(8)?, "set_at": r.get::<_, String>(9)?, "note": r.get::<_, String>(10)?,
            }))
        })?
        .collect::<Result<_, _>>()?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

// ---------------------------------------------------------------------------------------------
// 基础数据
// ---------------------------------------------------------------------------------------------

fn devices(call: &Call<'_>) -> ApiResult {
    let rows = call.selected_devices(call.q("include_retired") == Some("1"))?;
    let (page, size) = call.paging()?;
    let chosen = paginate(&rows, page, size);
    let today = call.now.date_naive();
    let ledger = ShiftLedger::load(call.conn, chosen.clone(), today, today)?;
    let templates: std::collections::HashMap<i64, String> = {
        let mut statement = call.conn.prepare("SELECT id, name FROM templates")?;
        statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?
    };
    let data: Vec<Value> = chosen
        .iter()
        .map(|d| {
            let plan = ledger.shift_plan_on(d.id, today, None);
            json!({
                "id": d.id, "code": d.code, "name": d.name, "division": d.division, "team": d.team, "category": d.category,
                "template": d.template_id.and_then(|id| templates.get(&id).cloned()).unwrap_or_default(),
                "status": if d.retired_at.is_some() { crate::devices::STATUS_RETIRED.to_string() } else { ledger.device_status_on(d.id, today, None) },
                "shift_plan": plan.split(',').filter(|k| !k.is_empty()).map(|k| json!({"shift_key": k, "shift_name": shift_name(k)})).collect::<Vec<_>>(),
                "created_at": d.created_at, "retired_at": d.retired_at,
            })
        })
        .collect();
    call.ok(Value::Array(data), Some(page_info(page, size, rows.len() as i64)), None)
}

fn teams(call: &Call<'_>) -> ApiResult {
    let (clause, mut parameters) = call.scope.sql("t.division");
    let base = format!("FROM teams t WHERE 1=1{clause}");
    let (page, size) = call.paging()?;
    let total: i64 = call.conn.query_row(&format!("SELECT COUNT(*) {base}"), params_from_iter(parameters.iter()), |r| r.get(0))?;
    parameters.push(SqlValue::Integer(size));
    parameters.push(SqlValue::Integer((page - 1) * size));
    let mut statement = call.conn.prepare(&format!(
        "SELECT t.id, t.name, t.division, t.leader, (SELECT COUNT(*) FROM devices d WHERE d.team=t.name AND d.division=t.division AND d.retired_at IS NULL) \
         {base} ORDER BY t.division, t.name LIMIT ? OFFSET ?"
    ))?;
    let data: Vec<Value> = statement
        .query_map(params_from_iter(parameters.iter()), |r| {
            Ok(json!({"id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "division": r.get::<_, String>(2)?, "leader": r.get::<_, String>(3)?, "device_count": r.get::<_, i64>(4)?}))
        })?
        .collect::<Result<_, _>>()?;
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

// ---------------------------------------------------------------------------------------------
// 通知拉取（#5 第 2 条）
//
// 通知流 = 四个来源按发生时刻合并：
//   notice 系统内通知表（备份失败、补充上报、作废令牌拦截等） 发生=生成时刻  未处理=未标已处理
//   flag   事后校验标红（需求§2）                           发生=标红时刻  未处理=未复核
//   missed 冻结的漏检结论（需求§7）                          发生=冻结时刻  未处理=仍是漏检（被迟交改判即算已处理）
//   queue  后台任务失败待重试                                 发生=失败时刻  只列当前仍失败的；只有全厂范围的令牌能看到
// 排序键 = (发生时刻取整到秒（UTC）, 来源序号, 行号)，严格递增、不重不漏；游标就是上一页最后一条的排序键（base64）。
// 外部系统保存 next_cursor，下次带 after=<游标> 拉增量。API 只读，不改系统内的「已处理」状态。
// ---------------------------------------------------------------------------------------------

const FEED_SOURCES: [&str; 4] = ["notice", "flag", "missed", "queue"];
/// 「这一秒的所有来源都已读完」用的哨兵序号。
const RANK_AFTER_ALL: i64 = FEED_SOURCES.len() as i64 + 1;

fn feed_rank(source: &str) -> i64 {
    FEED_SOURCES.iter().position(|s| *s == source).map(|p| p as i64 + 1).unwrap_or(RANK_AFTER_ALL)
}

type FeedKey = (DateTime<Utc>, i64, i64);

fn encode_cursor(key: &FeedKey) -> String {
    let raw = json!([key.0.format("%Y-%m-%dT%H:%M:%S+00:00").to_string(), key.1, key.2]).to_string();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn decode_cursor(text: &str) -> Result<FeedKey, ApiError> {
    let invalid = || bad_param("参数 after 不是本接口给出的游标");
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text.trim_end_matches('=')).map_err(|_| invalid())?;
    let value: Value = serde_json::from_slice(&raw).map_err(|_| invalid())?;
    let moment = value[0].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).ok_or_else(invalid)?.with_timezone(&Utc);
    Ok((moment, value[1].as_i64().ok_or_else(invalid)?, value[2].as_i64().ok_or_else(invalid)?))
}

/// 厂区时刻列的比较文本（与 moment_text 同格式，可与库里的时刻字符串直接比较）。
fn factory_text(moment: &DateTime<Utc>) -> String {
    moment_text(&ei_core::calendar::to_factory(moment))
}

/// 任务队列时刻列的比较文本（UTC 毫秒 + Z，见 ei_core::task_queue）。
fn queue_text(moment: &DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// 某个来源的时间窗口条件：发生时刻 ≥ lower、< upper，且排在游标之后（见上方排序键说明）。
fn feed_window(column: &str, id_column: &str, rank: i64, to_text: fn(&DateTime<Utc>) -> String, lower: &DateTime<Utc>, cursor: Option<&FeedKey>, upper: &DateTime<Utc>) -> (String, Vec<SqlValue>) {
    let mut sql = format!(" AND {column}>=? AND {column}<?");
    let mut parameters = vec![SqlValue::Text(to_text(lower)), SqlValue::Text(to_text(upper))];
    if let Some((moment, cursor_rank, cursor_id)) = cursor {
        let (same_second, next_second) = (to_text(moment), to_text(&(*moment + Duration::seconds(1))));
        if rank > *cursor_rank {
            sql.push_str(&format!(" AND {column}>=?"));
            parameters.push(SqlValue::Text(same_second));
        } else if rank == *cursor_rank {
            sql.push_str(&format!(" AND ({column}>=? OR ({column}>=? AND {column}<? AND {id_column}>?))"));
            parameters.extend([SqlValue::Text(next_second), SqlValue::Text(same_second), SqlValue::Text(to_text(&(*moment + Duration::seconds(1)))), SqlValue::Integer(*cursor_id)]);
        } else {
            sql.push_str(&format!(" AND {column}>=?"));
            parameters.push(SqlValue::Text(next_second));
        }
    }
    (sql, parameters)
}

fn second_of(text: &str, utc_column: bool) -> Option<DateTime<Utc>> {
    let moment = if utc_column { DateTime::parse_from_rfc3339(text).ok()?.with_timezone(&Utc) } else { parse_moment(text)?.with_timezone(&Utc) };
    moment.with_nanosecond(0)
}

use chrono::Timelike;

fn feed_item(source: &str, row_id: i64, occurred: &str, utc_column: bool, mut fields: Map<String, Value>) -> Option<(FeedKey, Value)> {
    let key_moment = second_of(occurred, utc_column)?;
    // 发生时刻对外一律给厂区时间（带偏移，到秒）
    fields.insert("id".into(), json!(format!("{source}-{row_id}")));
    fields.insert("source".into(), json!(source));
    fields.insert("occurred_at".into(), json!(ei_core::calendar::to_factory(&key_moment).format("%Y-%m-%dT%H:%M:%S%:z").to_string()));
    Some(((key_moment, feed_rank(source), row_id), Value::Object(fields)))
}

fn feed_rows(call: &Call<'_>, sources: &[&str], open_only: bool, lower: &DateTime<Utc>, cursor: Option<&FeedKey>, upper: &DateTime<Utc>, limit: i64) -> Result<Vec<(FeedKey, Value)>, ApiError> {
    let mut items = Vec::new();
    let run = |sql: String, parameters: Vec<SqlValue>, build: &dyn Fn(&rusqlite::Row<'_>) -> rusqlite::Result<Option<(FeedKey, Value)>>| -> Result<Vec<(FeedKey, Value)>, ApiError> {
        let mut statement = call.conn.prepare(&sql)?;
        let mut rows = statement.query(params_from_iter(parameters.iter()))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            if let Some(item) = build(row)? {
                found.push(item);
            }
        }
        Ok(found)
    };
    if sources.contains(&"notice") {
        let (clause, mut parameters) = call.scope.sql("n.division");
        let (window, window_parameters) = feed_window("n.created_at", "n.id", feed_rank("notice"), factory_text, lower, cursor, upper);
        parameters.extend(window_parameters);
        parameters.push(SqlValue::Integer(limit));
        // 事业部为空的通知（备份、恢复等全厂运维事项）只给全厂范围的令牌——与页面「事业部为空 = 只给设备部门/管理员」同口径
        let sql = format!(
            "SELECT n.id, n.created_at, n.kind, n.division, n.device_id, d.code, d.name, n.title, n.body, n.handled_at, n.handled_by, n.handle_note \
             FROM notifications n LEFT JOIN devices d ON d.id=n.device_id WHERE 1=1{clause}{window}{} ORDER BY n.created_at, n.id LIMIT ?",
            if open_only { " AND n.handled_at IS NULL" } else { "" }
        );
        items.extend(run(sql, parameters, &|r| {
            let device = match r.get::<_, Option<i64>>(4)? {
                Some(id) => device_brief(id, &r.get::<_, Option<String>>(5)?.unwrap_or_default(), &r.get::<_, Option<String>>(6)?.unwrap_or_default()),
                None => Value::Null,
            };
            let handled: Option<String> = r.get(9)?;
            Ok(feed_item("notice", r.get(0)?, &r.get::<_, String>(1)?, false, object(json!({
                "kind": r.get::<_, String>(2)?, "division": r.get::<_, Option<String>>(3)?, "device": device, "title": r.get::<_, String>(7)?,
                "detail": r.get::<_, String>(8)?, "status": if handled.is_some() { "handled" } else { "open" }, "handled_at": handled,
                "handled_by": r.get::<_, Option<String>>(10)?, "handle_note": r.get::<_, Option<String>>(11)?,
            }))))
        })?);
    }
    if sources.contains(&"flag") {
        let (clause, mut parameters) = call.scope.sql("COALESCE(s.division, d.division)");
        let (window, window_parameters) = feed_window("f.created_at", "f.id", feed_rank("flag"), factory_text, lower, cursor, upper);
        parameters.extend(window_parameters);
        parameters.push(SqlValue::Integer(limit));
        let sql = format!(
            "SELECT f.id, f.created_at, COALESCE(s.division, d.division), f.device_id, d.code, d.name, f.kind, f.detail, f.risk, f.reviewed_at, f.reviewer, f.review_note, f.submission_id \
             FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id WHERE 1=1{clause}{window}{} ORDER BY f.created_at, f.id LIMIT ?",
            if open_only { " AND f.reviewed_at IS NULL" } else { "" }
        );
        items.extend(run(sql, parameters, &|r| {
            let (code, name): (String, String) = (r.get(4)?, r.get(5)?);
            let reviewed: Option<String> = r.get(9)?;
            Ok(feed_item("flag", r.get(0)?, &r.get::<_, String>(1)?, false, object(json!({
                "kind": "标红", "division": r.get::<_, String>(2)?, "device": device_brief(r.get(3)?, &code, &name),
                "title": format!("{code} {name} 标红：{}", r.get::<_, String>(6)?), "detail": r.get::<_, String>(7)?, "risk": r.get::<_, String>(8)?,
                "status": if reviewed.is_some() { "handled" } else { "open" }, "handled_at": reviewed, "handled_by": r.get::<_, Option<String>>(10)?,
                "handle_note": r.get::<_, Option<String>>(11)?, "submission_id": r.get::<_, i64>(12)?,
            }))))
        })?);
    }
    if sources.contains(&"missed") {
        let (clause, mut parameters) = call.scope.sql("v.division");
        let (window, window_parameters) = feed_window("v.frozen_at", "v.id", feed_rank("missed"), factory_text, lower, cursor, upper);
        parameters.extend(window_parameters);
        parameters.push(SqlValue::Integer(limit));
        let sql = format!(
            "SELECT v.id, v.frozen_at, v.division, v.device_id, d.code, d.name, v.biz_date, v.shift_key, v.state, v.overturned_at, v.overturned_to, v.overturn_detail \
             FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id WHERE 1=1{clause}{window}{} ORDER BY v.frozen_at, v.id LIMIT ?",
            if open_only { " AND v.state='missing'" } else { "" }
        );
        items.extend(run(sql, parameters, &|r| {
            let (code, name, day, shift): (String, String, String, String) = (r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?);
            let overturned = r.get::<_, String>(8)? != "missing";
            let to: Option<String> = r.get(10)?;
            Ok(feed_item("missed", r.get(0)?, &r.get::<_, String>(1)?, false, object(json!({
                "kind": "漏检", "division": r.get::<_, String>(2)?, "device": device_brief(r.get(3)?, &code, &name),
                "title": format!("{code} {name} {day} {} 漏检", shift_name(&shift)),
                "detail": if overturned { format!("已改记为「{}」：{}", to.clone().unwrap_or_default(), r.get::<_, Option<String>>(11)?.unwrap_or_default()) } else { "本班结束 + 迟交护栏后仍无有效提交，已冻结判定漏检".to_string() },
                "status": if overturned { "handled" } else { "open" }, "handled_at": r.get::<_, Option<String>>(9)?, "handled_by": Value::Null,
                "handle_note": to, "biz_date": day, "shift_key": shift,
            }))))
        })?);
    }
    if sources.contains(&"queue") && call.scope.is_whole_factory() {
        let (window, mut parameters) = feed_window("finished_at", "id", feed_rank("queue"), queue_text, lower, cursor, upper);
        parameters.push(SqlValue::Integer(limit));
        let sql = format!("SELECT id, finished_at, kind, subject, attempts FROM task_queue WHERE state='failed'{window} ORDER BY finished_at, id LIMIT ?");
        items.extend(run(sql, parameters, &|r| {
            // 失败原因（last_error）可能含服务器内部路径，不对外给；到系统内「队列」页看
            Ok(feed_item("queue", r.get(0)?, &r.get::<_, String>(1)?, true, object(json!({
                "kind": "队列告警", "division": Value::Null, "device": Value::Null,
                "title": format!("后台任务失败待重试：{} {}", r.get::<_, String>(2)?, r.get::<_, String>(3)?),
                "detail": format!("已连续失败 {} 次，自动重试已停止，请到主系统「队列」页查看原因并重试", r.get::<_, i64>(4)?),
                "status": "open", "handled_at": Value::Null, "handled_by": Value::Null, "handle_note": Value::Null,
            }))))
        })?);
    }
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(items)
}

/// 厂区某日 00:00 的 UTC 时刻。
fn day_start_utc(day: NaiveDate) -> DateTime<Utc> {
    at(day, chrono::NaiveTime::MIN).with_timezone(&Utc)
}

fn notifications(call: &Call<'_>) -> ApiResult {
    let now = Utc::now();
    let after = call.q("after").map(str::to_string);
    let cursor = after.as_deref().map(decode_cursor).transpose()?;
    let (lower, upper) = match (&cursor, call.q("from")) {
        (Some(key), None) => {
            let mut upper = (now + Duration::seconds(1)).min(key.0 + Duration::days(max_query_days()));
            if let Some(last) = call.date_param("to")? {
                upper = upper.min(day_start_utc(last + Duration::days(1)));
            }
            (key.0, upper)
        }
        _ => {
            let (first, last) = call.date_range()?;
            (day_start_utc(first), day_start_utc(last + Duration::days(1)))
        }
    };
    let sources_text = call.q("sources").map(str::to_string).unwrap_or_else(|| FEED_SOURCES.join(","));
    let sources: Vec<&str> = sources_text.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if sources.is_empty() || sources.iter().any(|s| !FEED_SOURCES.contains(s)) {
        return Err(bad_param(format!("参数 sources 只能取 {} 中的若干个", FEED_SOURCES.join(","))));
    }
    let open_only = call.choice("state", &["all", "open"], "all")? == "open";
    let size = call.int_param("page_size", Some(default_page_size()), 1, max_page_size())?.unwrap_or(50);
    let mut items = feed_rows(call, &sources, open_only, &lower, cursor.as_ref(), &upper, size + 1)?;
    let mut has_more = items.len() as i64 > size;
    items.truncate(size as usize);
    let next_cursor = if let Some((key, _)) = items.last() {
        Some(encode_cursor(key))
    } else if cursor.is_some() && upper <= now {
        // 增量模式下这段窗口里没有了、但窗口没到现在：把游标推进到窗口末尾，下次从那里接着看
        has_more = true;
        Some(encode_cursor(&(upper - Duration::seconds(1), RANK_AFTER_ALL, 0)))
    } else {
        after
    };
    let data: Vec<Value> = items
        .into_iter()
        .map(|(key, mut item)| {
            item["cursor"] = json!(encode_cursor(&key));
            item
        })
        .collect();
    call.ok(Value::Array(data), Some(json!({"page_size": size, "has_more": has_more, "next_cursor": next_cursor})), None)
}

/// 数据目录所在磁盘：(总字节, 可用字节)。取不到返回 None。
fn disk_space(path: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let text = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY：text 是以 0 结尾的路径，stat 是本函数栈上的输出缓冲
        if unsafe { libc::statvfs(text.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        let unit = stat.f_frsize as u64;
        Some((stat.f_blocks as u64 * unit, stat.f_bavail as u64 * unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY：wide 以 0 结尾；三个输出参数都是本函数栈上的 u64
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
        (ok != 0).then_some((total, available))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

fn current_alerts(call: &Call<'_>) -> ApiResult {
    if !call.scope.is_whole_factory() {
        return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", "当前告警涉及全厂运维状态，只有全厂范围的令牌可取"));
    }
    let stats = ei_core::task_queue::stats(call.conn)?;
    let threshold = disk_alert_percent();
    let percent = disk_space(&call.config.data_dir).map(|(total, available)| if total == 0 { 0.0 } else { ((total - available) as f64 * 1000.0 / total as f64).round() / 10.0 });
    call.ok(
        json!({
            "queue": {
                "waiting": stats.pending + stats.running, "failed": stats.failed, "oldest_wait_seconds": stats.oldest_wait_seconds,
                "backlog_alert": stats.oldest_wait_seconds > QUEUE_BACKLOG_ALERT_SECONDS, "backlog_alert_seconds": QUEUE_BACKLOG_ALERT_SECONDS,
            },
            "disk": {"percent": percent, "threshold": threshold, "alert": percent.is_some_and(|p| p >= threshold)},
            "checked_at": call.now.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        }),
        None,
        Some(1),
    )
}

// ---------------------------------------------------------------------------------------------
// 照片短时效签名链接（#5 第 6 条）
// ---------------------------------------------------------------------------------------------

/// 照片文件名格式（与页面查看照片同一规则）：32 位十六进制 + 扩展名，防路径穿越。
fn valid_photo_name(name: &str) -> bool {
    match name.split_once('.') {
        Some((stem, extension)) => {
            stem.len() == 32 && stem.chars().all(|c| c.is_ascii_hexdigit()) && (2..=4).contains(&extension.len()) && extension.chars().all(|c| c.is_ascii_lowercase())
        }
        None => false,
    }
}

/// 打开签名链接：校验签名与到期 → 令牌仍有效且带「照片链接」接口集 → 照片在令牌事业部范围内 → 给压缩副本。
/// 永不给原图：副本还没生成（照片处理排队中）时返回 409 让对方稍后再取，不退回原图。
fn photo(
    config: &MainConfig,
    limiter: &RateLimiter,
    connection: &Connection,
    request: &ApiRequest,
    name: &str,
    token_slot: &mut Option<ApiToken>,
    remaining: &mut Option<usize>,
) -> ApiResult {
    let query = |key: &str| request.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let (token_id, expires) = (query("t").parse::<i64>().ok(), query("e").parse::<i64>().ok());
    let secret = api_tokens::link_secret(config)?;
    let (Some(token_id), Some(expires)) = (token_id, expires) else {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "照片链接无效或已过期，请重新调接口取新链接"));
    };
    if !valid_photo_name(name) || !api_tokens::check_photo_signature(&secret, token_id, name, expires, &query("s")) {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "照片链接无效或已过期，请重新调接口取新链接"));
    }
    let Some(token) = api_tokens::find_usable_token(connection, token_id)? else {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "签发该链接的令牌已吊销或过期"));
    };
    *token_slot = Some(token.clone());
    match limiter.admit(token.id) {
        Ok(left) => *remaining = Some(left),
        Err(code) => return Err(api_error(StatusCode::TOO_MANY_REQUESTS, code, "调用过于频繁，请稍后再试")),
    }
    if !token.has_set(SET_PHOTO_LINKS) {
        return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", "签发该链接的令牌已无「照片链接」接口集"));
    }
    let stored: Option<(i64, String, Option<String>, i64)> = connection
        .query_row("SELECT device_id, partition, processed_at, format_pending_review FROM photo_files WHERE name=?", [name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    let Some((_, partition, processed_at, pending_review)) = stored else { return Err(not_found("照片不存在，或不在本令牌的事业部范围内")) };
    // 范围：照片所属记录（铭牌照或任一故障照）在令牌事业部范围内（与明细同一口径：记录生成时固化的事业部）
    let (clause, mut parameters) = token.scope().sql("s.division");
    parameters.insert(0, SqlValue::Text(format!("%\"{name}\"%")));
    parameters.insert(0, SqlValue::Text(name.into()));
    let owner: Option<i64> = connection
        .query_row(
            &format!("SELECT s.id FROM submissions s WHERE (s.plate_file=? OR s.id IN (SELECT submission_id FROM submission_items WHERE fault_files LIKE ?)){clause} LIMIT 1"),
            params_from_iter(parameters.iter()),
            |r| r.get(0),
        )
        .optional()?;
    if owner.is_none() {
        return Err(not_found("照片不存在，或不在本令牌的事业部范围内"));
    }
    if pending_review != 0 {
        return Err(api_error(StatusCode::UNPROCESSABLE_ENTITY, "photo_format_pending_review", "照片格式无法解码，已原样保存待人工核查，没有压缩副本（API 不提供原图）"));
    }
    match std::fs::read(crate::photos::work_path(config, &partition, name)) {
        Ok(bytes) => Ok(Success::Photo(bytes)),
        Err(_) if processed_at.is_some() => Err(api_error(StatusCode::GONE, "photo_purged", "照片压缩副本已过保留期清理")),
        Err(_) => Err(api_error(StatusCode::CONFLICT, "photo_processing", "照片压缩副本还在生成，请稍后重试（API 不提供原图）")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 游标编解码往返() {
        let key: FeedKey = (DateTime::parse_from_rfc3339("2026-12-12T01:02:03Z").unwrap().with_timezone(&Utc), 2, 17);
        assert_eq!(decode_cursor(&encode_cursor(&key)).ok().map(|k| (k.1, k.2)), Some((2, 17)));
        assert!(decode_cursor("不是游标").is_err());
    }

    #[test]
    fn 窗口文本与库里时刻同格式可直接比较() {
        let moment = DateTime::parse_from_rfc3339("2026-12-12T01:02:03Z").unwrap().with_timezone(&Utc);
        assert_eq!(factory_text(&moment), "2026-12-12T09:02:03.000000+08:00");
        assert_eq!(queue_text(&moment), "2026-12-12T01:02:03.000Z");
        assert!("2026-12-12T09:02:03.500000+08:00" >= factory_text(&moment).as_str());
    }

    #[test]
    fn 照片名校验防路径穿越() {
        assert!(valid_photo_name("0123456789abcdef0123456789abcdef.jpg"));
        assert!(!valid_photo_name("../main.db"));
        assert!(!valid_photo_name("0123456789abcdef0123456789abcdef.jpg/../x"));
    }
}
