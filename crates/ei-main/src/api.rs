//! 对外只读 API（/api/v1/，JSON；主系统，内网）——#19 二期，对 #5 口径（共 15 个接口）。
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
use crate::api_tokens::{self, ApiToken, RateLimiter, SET_LISTS, SET_MASTER, SET_NOTIFICATIONS, SET_PHOTO_LINKS, SET_RECORDS, SET_REPORTS};
use crate::devices::Device;
use crate::ledger::{CompletionTally, ShiftLedger};
use crate::reporting::{self, EventFilter};
use crate::scope::Scope;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use ei_core::calendar::{FactoryTime, Shift, at, inspection_month_of, moment_text, parse_date, parse_moment};
use serde_json::{Map, Value, json};

/// 接口前缀。
pub const API_PREFIX: &str = "/api/v1";
/// 不给日期范围时默认取最近 7 天（含今天），省得对方漏传参数就拉一大片。
const DEFAULT_QUERY_DAYS: i64 = 7;
/// 事后补报次数达到几次在统计里标「超阈值」（#4 第 3 条③：补报次数过多要引起注意；默认 3）。
/// 与补报超限通知同一个阈值，定义在 exemption_batches（#20 三期）。
pub use crate::exemption_batches::backfill_alert_threshold;
/// 队列最老一条等待超过 5 分钟算积压（正常情况下导入几秒内就被取走）。
pub const QUEUE_BACKLOG_ALERT_SECONDS: f64 = 300.0;
/// 照片盘占用告警阈值（百分比）：默认 85，环境变量 DISK_ALERT_PERCENT 可调；页面顶部的照片盘、备份盘告警同一个值（#66）。
pub(crate) fn disk_alert_percent() -> f64 {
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

/// 一次调用里与库无关的部分：参数、令牌、范围、时刻（`api::pg` 用）。
struct CallBase<'a> {
    config: &'a MainConfig,
    token: &'a ApiToken,
    scope: Scope,
    query: &'a [(String, String)],
    now: FactoryTime,
}

impl CallBase<'_> {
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

    /// 按 division / team / device_id 参数筛设备（候选由调用方按令牌范围取好）。
    fn filter_devices(&self, mut devices: Vec<Device>) -> Result<Vec<Device>, ApiError> {
        if let Some(division) = self.q("division") {
            devices.retain(|d| d.division == division);
        }
        if let Some(team) = self.q("team") {
            devices.retain(|d| d.team == team);
        }
        self.only_device(devices)
    }

    /// 带了 device_id 参数的只留那一台，不在候选里报 404；没带的原样返回。
    fn only_device(&self, mut devices: Vec<Device>) -> Result<Vec<Device>, ApiError> {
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

/// 一行查询结果的取值（「行转 JSON」写在本文件，取值由 `api::pg` 实现）。
trait Cells {
    fn int(&self, index: usize) -> Result<i64, ApiError>;
    fn opt_int(&self, index: usize) -> Result<Option<i64>, ApiError>;
    fn text(&self, index: usize) -> Result<String, ApiError>;
    fn opt_text(&self, index: usize) -> Result<Option<String>, ApiError>;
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
        "ferry_failed": tally.ferry_failed,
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

/// 处理结果转应答：（应答, 返回条数, 审计备注）。
fn respond(outcome: ApiResult, remaining: Option<usize>) -> (Response, Option<i64>, String) {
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
    (response, count, note)
}

pub(crate) fn error_response(status: StatusCode, code: &str, message: &str, extra: &[(&str, String)]) -> Response {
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

/// /api/v1/ 之后的路径段。
fn path_segments(request: &ApiRequest) -> Vec<&str> {
    let rest = request.path.strip_prefix(API_PREFIX).unwrap_or("");
    rest.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect()
}

/// 是照片签名链接就给出照片名。
fn photo_name<'r>(request: &ApiRequest, segments: &[&'r str]) -> Option<&'r str> {
    match segments {
        ["photos", name] if request.path.starts_with(&format!("{API_PREFIX}/")) => Some(name),
        _ => None,
    }
}

/// 令牌已认过之后的放行检查：限流 → 只接受 GET → 接口存在 → 接口集。
fn admit(limiter: &RateLimiter, request: &ApiRequest, segments: &[&str], token: &ApiToken, token_slot: &mut Option<ApiToken>, remaining: &mut Option<usize>) -> Result<(), ApiError> {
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
    let Some(needed) = endpoint_set(segments) else { return Err(not_found("接口不存在，接口清单见 docs/api.md")) };
    if let Some(set) = needed {
        if !token.has_set(set) {
            let description = api_tokens::ENDPOINT_SETS.iter().find(|(k, _)| *k == set).map(|(_, d)| *d).unwrap_or_default();
            return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", format!("本令牌未授权接口集「{set}」（{description}）")));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// 令牌自查与报表（需求§7、§10）
// ---------------------------------------------------------------------------------------------

fn meta(call: &CallBase<'_>) -> ApiResult {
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

/// 报表 JSON 主体：汇总、按事业部、按班组、有问题设备（分页）与口径注脚。
fn report_data(call: &CallBase<'_>, report: reporting::PeriodReport) -> Result<(reporting::PeriodReport, Map<String, Value>, Value), ApiError> {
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
                    "late": t.late, "missing": t.missing, "ferry_failed": t.ferry_failed, "exempt_backfilled": t.exempt_backfilled, "details": t.details,
                })
            })
            .collect(),
    );
    data.insert("notes".into(), json!(REPORT_NOTES));
    let total = report.problem_devices.len() as i64;
    Ok((report, data, page_info(page, size, total)))
}

/// 报表类型与锚定日 → （锚定日, 首日, 末日, 标题）。
fn report_period(call: &CallBase<'_>, kind: &str) -> Result<(NaiveDate, NaiveDate, NaiveDate, String), ApiError> {
    let mode = match kind {
        "daily" => "day",
        "weekly" => "week",
        "monthly" => "month",
        _ => return Err(not_found("报表类型只有 daily / weekly / monthly")),
    };
    let anchor = call.date_param("date")?.unwrap_or(call.now.date_naive());
    let (first, last, title) = reporting::report_period(mode, anchor);
    Ok((anchor, first, last, title))
}

/// 报表应答：期间说明（月报带封账口径）+ 报表主体。
fn report_finish(call: &CallBase<'_>, kind: &str, anchor: NaiveDate, (first, last, title): (NaiveDate, NaiveDate, String), mut data: Map<String, Value>, page: Value) -> ApiResult {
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

/// 完成统计应答：去掉有问题设备，换成逐台（分页）。
fn completion_finish(call: &CallBase<'_>, (first, last): (NaiveDate, NaiveDate), report: reporting::PeriodReport, mut data: Map<String, Value>, device_count: i64) -> ApiResult {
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
    call.ok(Value::Object(body), Some(page_info(page, size, device_count)), Some(chosen.len() as i64))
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

/// 一条记录的表头（SUBMISSION_COLUMNS 的各列；`api::pg` 取数后交给 [`submission_value`]）。
struct SubmissionHead {
    id: i64,
    device_id: i64,
    code: String,
    name: String,
    division: String,
    team: String,
    biz_date: String,
    shift_key: String,
    version: i64,
    record_state: String,
    source: String,
    timing: String,
    signer: String,
    received_at: String,
    edit_reason: String,
    discovered_at: Option<String>,
    evidence_level: Option<String>,
    plate: Option<String>,
}

/// 一个点检项：（项名, 状态, 数值, 备注, 故障照文件名）。
type ItemRow = (String, String, String, String, Vec<String>);

impl SubmissionHead {
}

/// 本班工时（工单 #68）：与报表同一个数，下班前补填的已经合进来；两项都没填的 status 为 unfilled，报表单列「工时未填」、不算停运。
/// None（被取代的旧版、补充上报、表里没有工时项）给 null。
fn shift_hours_value(hours: Option<crate::sheets::hours::RecordHours>) -> Value {
    let Some((run, repair)) = hours else { return Value::Null };
    json!({"status": if run.is_some() || repair.is_some() { "filled" } else { "unfilled" }, "run_hours": run, "repair_hours": repair})
}

/// 一条记录转 JSON（字段白名单，口径见 docs/api.md 5.4）。
fn submission_value(call: &CallBase<'_>, head: &SubmissionHead, items: &[ItemRow], hours: Option<crate::sheets::hours::RecordHours>) -> Result<Value, ApiError> {
    let fault_count: usize = items.iter().map(|i| i.4.len()).sum();
    let mut item_values = Vec::new();
    for (name, status, value, note, files) in items {
        let extra: Vec<Value> = files.iter().skip(1).map(|f| call.photo_link(Some(f))).collect::<Result<_, _>>()?;
        item_values.push(json!({
            "item_name": name, "status": status, "value": value, "note": note, "has_fault_photo": !files.is_empty(),
            "fault_photo_link": call.photo_link(files.first().map(String::as_str))?,
            // #12 第 6 条：第 2、3 张故障照的链接（没有则为空列表；未授权照片链接时各项为 null）
            "extra_fault_photo_links": extra,
        }));
    }
    let mut photos = json!({"plate": head.plate.is_some(), "fault_count": fault_count});
    if call.token.has_set(SET_PHOTO_LINKS) {
        photos["plate_link"] = call.photo_link(head.plate.as_deref())?;
    }
    Ok(json!({
        "id": head.id, "device": device_brief(head.device_id, &head.code, &head.name),
        "division": head.division, "team": head.team, "biz_date": head.biz_date,
        "shift_key": head.shift_key, "shift_name": shift_name(&head.shift_key), "version": head.version,
        "record_state": head.record_state, "source": head.source,
        "timing_name": crate::corrections::timing_name(&head.timing), "timing": head.timing,
        "signer": head.signer, "received_at": head.received_at, "edit_reason": head.edit_reason,
        "discovered_at": head.discovered_at.clone().unwrap_or_default(),
        "evidence_level": head.evidence_level.clone().unwrap_or_else(|| "校验中".into()),
        "abnormal_item_count": items.iter().filter(|i| i.1 == "abnormal").count(), "photos": photos, "items": item_values,
        "shift_hours": shift_hours_value(hours),
    }))
}

/// 同一班次的各版本。
fn version_value(id: i64, version: i64, record_state: String, source: String, signer: String, received_at: String) -> Value {
    json!({"id": id, "version": version, "record_state": record_state, "source": source, "signer": signer, "received_at": received_at})
}

/// 后台更正/期后修订留痕（changes 按行拆成列表）。
fn correction_value(kind: String, corrector: String, reason: String, corrected_at: String, changes: String) -> Value {
    json!({"kind": kind, "corrector": corrector, "reason": reason, "corrected_at": corrected_at, "changes": changes.lines().collect::<Vec<_>>()})
}

// ---------------------------------------------------------------------------------------------
// 清单：异常事件、标红、免检与事后补报、设备状态（需求§2、§4、§8）
// ---------------------------------------------------------------------------------------------

/// 异常事件清单的筛选条件。
fn event_filter(call: &CallBase<'_>) -> Result<EventFilter, ApiError> {
    let (first, last) = call.date_range()?;
    let state = call.choice("state", &["all", "open", "closed"], "all")?;
    Ok(EventFilter {
        only_open: state == "open",
        only_closed: state == "closed",
        device_id: call.int_param("device_id", None, 1, i64::MAX)?,
        period: Some((first, last)),
        include_voided: call.q("include_voided") == Some("1"),
        ..Default::default()
    })
}

/// 异常事件清单应答：chosen 为本页事件，exempt_counts 为各自的免检班次数。
fn events_finish(call: &CallBase<'_>, total: i64, chosen: &[reporting::EventRow], exempt_counts: &[i64]) -> ApiResult {
    let (page, size) = call.paging()?;
    let data: Vec<Value> = chosen
        .iter()
        .zip(exempt_counts)
        .map(|(row, exempt)| {
            json!({
                "id": row.id, "device": device_brief(row.device_id, &row.code, &row.name), "division": row.division, "team": row.team,
                "item_name": row.item_name, "opened_at": row.opened_at, "last_seen_at": row.last_seen_at, "closed_at": row.closed_at,
                "duration_minutes": row.duration_minutes, "duration_text": row.duration_text, "state": row.state, "state_text": row.state_text,
                "close_mode": row.close_mode, "void_state": row.void_state, "erp_no": row.erp_order,
                "exempt_shifts": exempt,
            })
        })
        .collect();
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

/// 标红清单的列与表（排序、分页、占位符各版自拼）。
const FLAG_COLUMNS: &str = "f.id, f.device_id, d.code, d.name, COALESCE(s.division, d.division), f.submission_id, f.kind, f.detail, f.created_at, f.reviewed_at, \
     f.reviewer, f.review_note, f.risk, f.dispute_hold, f.staff_reviewed_at, f.staff_reviewer, f.staff_review_note";
const FLAG_FROM: &str = "FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id";

/// 标红清单的复核状态条件。
fn flag_state_clause(call: &CallBase<'_>) -> Result<&'static str, ApiError> {
    Ok(match call.choice("state", &["pending", "reviewed", "all"], "pending")? {
        "pending" => " AND f.reviewed_at IS NULL",
        "reviewed" => " AND f.reviewed_at IS NOT NULL",
        _ => "",
    })
}

/// 一条标红转 JSON（列序见 FLAG_COLUMNS）。
fn flag_value(r: &dyn Cells) -> Result<Value, ApiError> {
    let reviewed = r.opt_text(9)?;
    let (risk, staff_reviewed) = (r.text(12)?, r.opt_text(14)?);
    Ok(json!({
        "id": r.int(0)?, "device": device_brief(r.int(1)?, &r.text(2)?, &r.text(3)?),
        "division": r.text(4)?, "submission_id": r.int(5)?, "kind": r.text(6)?, "detail": r.text(7)?,
        // #11 第 3 条：复核阶段（高危须设备部门终核才闭环，事业部初核意见单列在 staff_*）与争议保留
        "created_at": r.text(8)?,
        "review_stage": crate::flag_review::stage_text(&risk, reviewed.as_deref(), staff_reviewed.as_deref()), "reviewed_at": reviewed,
        "reviewer": r.opt_text(10)?, "review_note": r.opt_text(11)?, "risk": risk,
        "dispute_hold": r.int(13)? != 0, "staff_reviewed_at": staff_reviewed, "staff_reviewer": r.opt_text(15)?,
        "staff_review_note": r.opt_text(16)?,
    }))
}

const EXCEPTION_COLUMNS: &str = "e.id, e.device_id, d.code, d.name, e.division, e.team, e.biz_date, e.shift_key, e.reason, e.declarer, e.declared_at, e.source, e.batch_id";
const EXCEPTION_FROM: &str = "FROM shift_exceptions e JOIN devices d ON d.id=e.device_id";

/// 免检清单的来源条件。
fn exception_source_clause(call: &CallBase<'_>) -> Result<&'static str, ApiError> {
    Ok(match call.choice("source", &["all", "on_shift", "backfill"], "all")? {
        "on_shift" => " AND e.source IN ('采集端申报','后台申报')",
        "backfill" => " AND e.source='事后补报'",
        _ => "",
    })
}

/// 一条免检转 JSON（列序见 EXCEPTION_COLUMNS）。
fn exception_value(r: &dyn Cells) -> Result<Value, ApiError> {
    let source = r.text(11)?;
    let shift = r.text(7)?;
    Ok(json!({
        "id": r.int(0)?, "device": device_brief(r.int(1)?, &r.text(2)?, &r.text(3)?),
        "division": r.text(4)?, "team": r.text(5)?, "biz_date": r.text(6)?,
        "shift_name": shift_name(&shift), "shift_key": shift, "reason": r.text(8)?,
        "declarer": r.text(9)?, "declared_at": r.text(10)?, "backfilled": source == "事后补报", "source": source,
        // 批量免检申报的批次号（#11 第 4 条）；逐条申报、采集端申报与事后补报为 null
        "batch_id": r.opt_int(12)?,
    }))
}

/// 事后补报统计应答：rows 为本点检月有效的事后补报（设备, 固化事业部, 固化班组），只算 devices 范围内的。
fn backfill_finish(call: &CallBase<'_>, month: ei_core::calendar::InspectionMonth, devices: Vec<Device>, rows: Vec<(i64, String, String)>) -> ApiResult {
    let devices: std::collections::HashMap<i64, Device> = devices.into_iter().map(|d| (d.id, d)).collect();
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

const STATUS_PERIOD_COLUMNS: &str = "p.id, p.device_id, d.code, d.name, d.division, p.status, p.first_day, p.last_day, p.set_by, p.set_at, p.reason";

/// 一段设备状态转 JSON（列序见 STATUS_PERIOD_COLUMNS）。
fn status_period_value(r: &dyn Cells) -> Result<Value, ApiError> {
    Ok(json!({
        "id": r.int(0)?, "device": device_brief(r.int(1)?, &r.text(2)?, &r.text(3)?), "division": r.text(4)?,
        "status": r.text(5)?, "first_day": r.text(6)?, "last_day": r.opt_text(7)?,
        "set_by": r.text(8)?, "set_at": r.text(9)?, "note": r.text(10)?,
    }))
}

// ---------------------------------------------------------------------------------------------
// 基础数据
// ---------------------------------------------------------------------------------------------

/// 设备清单应答：chosen 为本页设备，ledger 覆盖它们的今天，templates 为模板编号到名称。
fn devices_finish(call: &CallBase<'_>, total: i64, chosen: &[Device], ledger: &ShiftLedger, templates: &std::collections::HashMap<i64, String>) -> ApiResult {
    let (page, size) = call.paging()?;
    let today = call.now.date_naive();
    let data: Vec<Value> = chosen
        .iter()
        .map(|d| {
            let plan = ledger.shift_plan_on(d.id, today, None);
            json!({
                "id": d.id, "code": d.code, "name": d.name, "division": d.division, "team": d.team, "category": d.category,
                "template": d.template_id.and_then(|id| templates.get(&id).cloned()).unwrap_or_default(),
                "status": if d.retired_at.is_some() { crate::devices::STATUS_RETIRED } else { ledger.device_status_on(d.id, today, None) },
                "shift_plan": plan.split(',').filter(|k| !k.is_empty()).map(|k| json!({"shift_key": k, "shift_name": shift_name(k)})).collect::<Vec<_>>(),
                "created_at": d.created_at, "retired_at": d.retired_at,
            })
        })
        .collect();
    call.ok(Value::Array(data), Some(page_info(page, size, total)), None)
}

const TEAM_COLUMNS: &str =
    "t.id, t.name, t.division, t.leader, (SELECT COUNT(*) FROM devices d WHERE d.team=t.name AND d.division=t.division AND d.retired_at IS NULL)";

/// 一个班组转 JSON（列序见 TEAM_COLUMNS）。
fn team_value(r: &dyn Cells) -> Result<Value, ApiError> {
    Ok(json!({"id": r.int(0)?, "name": r.text(1)?, "division": r.text(2)?, "leader": r.text(3)?, "device_count": r.int(4)?}))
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

// 通知流四个来源的取列（含 FROM）与行转条目。
const NOTICE_COLUMNS: &str = "n.id, n.created_at, n.kind, n.division, n.device_id, d.code, d.name, n.title, n.body, n.handled_at, n.handled_by, n.handle_note \
     FROM notifications n LEFT JOIN devices d ON d.id=n.device_id";
const FLAG_FEED_COLUMNS: &str = "f.id, f.created_at, COALESCE(s.division, d.division), f.device_id, d.code, d.name, f.kind, f.detail, f.risk, f.reviewed_at, f.reviewer, \
     f.review_note, f.submission_id FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id";
const MISSED_COLUMNS: &str = "v.id, v.frozen_at, v.division, v.device_id, d.code, d.name, v.biz_date, v.shift_key, v.state, v.overturned_at, v.overturned_to, \
     v.overturn_detail FROM missed_shift_verdicts v JOIN devices d ON d.id=v.device_id";
const QUEUE_COLUMNS: &str = "id, finished_at, kind, subject, attempts FROM task_queue";

fn notice_item(r: &dyn Cells) -> Result<Option<(FeedKey, Value)>, ApiError> {
    let device = match r.opt_int(4)? {
        Some(id) => device_brief(id, &r.opt_text(5)?.unwrap_or_default(), &r.opt_text(6)?.unwrap_or_default()),
        None => Value::Null,
    };
    let handled = r.opt_text(9)?;
    Ok(feed_item("notice", r.int(0)?, &r.text(1)?, false, object(json!({
        "kind": r.text(2)?, "division": r.opt_text(3)?, "device": device, "title": r.text(7)?,
        "detail": r.text(8)?, "status": if handled.is_some() { "handled" } else { "open" }, "handled_at": handled,
        "handled_by": r.opt_text(10)?, "handle_note": r.opt_text(11)?,
    }))))
}

fn flag_item(r: &dyn Cells) -> Result<Option<(FeedKey, Value)>, ApiError> {
    let (code, name) = (r.text(4)?, r.text(5)?);
    let reviewed = r.opt_text(9)?;
    Ok(feed_item("flag", r.int(0)?, &r.text(1)?, false, object(json!({
        "kind": "标红", "division": r.text(2)?, "device": device_brief(r.int(3)?, &code, &name),
        "title": format!("{code} {name} 标红：{}", r.text(6)?), "detail": r.text(7)?, "risk": r.text(8)?,
        "status": if reviewed.is_some() { "handled" } else { "open" }, "handled_at": reviewed, "handled_by": r.opt_text(10)?,
        "handle_note": r.opt_text(11)?, "submission_id": r.int(12)?,
    }))))
}

fn missed_item(r: &dyn Cells) -> Result<Option<(FeedKey, Value)>, ApiError> {
    let (code, name, day, shift) = (r.text(4)?, r.text(5)?, r.text(6)?, r.text(7)?);
    let state = r.text(8)?;
    let overturned = state == crate::ledger::VERDICT_STATE_OVERTURNED;
    let ferry_failed = state == crate::ledger::VERDICT_STATE_FERRY_FAILED;
    let to = r.opt_text(10)?;
    let kind = if ferry_failed { "摆渡失败待核" } else { "漏检" };
    let detail = if overturned {
        format!("已改记为「{}」：{}", to.clone().unwrap_or_default(), r.opt_text(11)?.unwrap_or_default())
    } else if ferry_failed {
        "摆渡积压或永久失败超时强判「摆渡失败待核」，不混入漏检；点检送到后自动改判，数据到齐仍没有点检的改判漏检".to_string()
    } else {
        "本班结束 + 迟交护栏后仍无有效提交，已冻结判定漏检".to_string()
    };
    Ok(feed_item("missed", r.int(0)?, &r.text(1)?, false, object(json!({
        "kind": kind, "division": r.text(2)?, "device": device_brief(r.int(3)?, &code, &name),
        "title": format!("{code} {name} {day} {} {kind}", shift_name(&shift)),
        "detail": detail,
        "status": if overturned { "handled" } else { "open" }, "handled_at": r.opt_text(9)?, "handled_by": Value::Null,
        "handle_note": to, "biz_date": day, "shift_key": shift,
    }))))
}

fn queue_item(r: &dyn Cells) -> Result<Option<(FeedKey, Value)>, ApiError> {
    // 失败原因（last_error）可能含服务器内部路径，不对外给；到系统内「队列」页看
    Ok(feed_item("queue", r.int(0)?, &r.text(1)?, true, object(json!({
        "kind": "队列告警", "division": Value::Null, "device": Value::Null,
        "title": format!("后台任务失败待重试：{} {}", r.text(2)?, r.text(3)?),
        "detail": format!("已连续失败 {} 次，自动重试已停止，请到主系统「队列」页查看原因并重试", r.int(4)?),
        "status": "open", "handled_at": Value::Null, "handled_by": Value::Null, "handle_note": Value::Null,
    }))))
}

/// 厂区某日 00:00 的 UTC 时刻。
fn day_start_utc(day: NaiveDate) -> DateTime<Utc> {
    at(day, chrono::NaiveTime::MIN).with_timezone(&Utc)
}

/// 通知流应答：窗口、游标、来源与分页在这里定，取数交给 fetch（来源, 只取未处理, 下界, 游标, 上界, 条数上限）。
fn notifications_with(
    call: &CallBase<'_>,
    mut fetch: impl FnMut(&[&str], bool, &DateTime<Utc>, Option<&FeedKey>, &DateTime<Utc>, i64) -> Result<Vec<(FeedKey, Value)>, ApiError>,
) -> ApiResult {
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
    let mut items = fetch(&sources, open_only, &lower, cursor.as_ref(), &upper, size + 1)?;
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

/// 当前告警只给全厂范围的令牌。
fn alerts_check(call: &CallBase<'_>) -> Result<(), ApiError> {
    if !call.scope.is_whole_factory() {
        return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", "当前告警涉及全厂运维状态，只有全厂范围的令牌可取"));
    }
    Ok(())
}

/// 当前告警应答：队列积压与照片盘占用。
fn alerts_finish(call: &CallBase<'_>, stats: ei_core::task_queue::QueueStats) -> ApiResult {
    let threshold = disk_alert_percent();
    let percent = ei_core::disk::space(&call.config.data_dir).map(|(total, available)| if total == 0 { 0.0 } else { ((total - available) as f64 * 1000.0 / total as f64).round() / 10.0 });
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

/// 校验照片链接的签名与到期，返回签发令牌的编号。
fn photo_signature(config: &MainConfig, request: &ApiRequest, name: &str) -> Result<i64, ApiError> {
    let query = |key: &str| request.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()).unwrap_or_default();
    let (token_id, expires) = (query("t").parse::<i64>().ok(), query("e").parse::<i64>().ok());
    let secret = api_tokens::link_secret(config)?;
    let (Some(token_id), Some(expires)) = (token_id, expires) else {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "照片链接无效或已过期，请重新调接口取新链接"));
    };
    if !valid_photo_name(name) || !api_tokens::check_photo_signature(&secret, token_id, name, expires, &query("s")) {
        return Err(api_error(StatusCode::FORBIDDEN, "link_invalid", "照片链接无效或已过期，请重新调接口取新链接"));
    }
    Ok(token_id)
}

/// 照片链接的限流与接口集检查。
fn photo_admit(limiter: &RateLimiter, token: &ApiToken, token_slot: &mut Option<ApiToken>, remaining: &mut Option<usize>) -> Result<(), ApiError> {
    *token_slot = Some(token.clone());
    match limiter.admit(token.id) {
        Ok(left) => *remaining = Some(left),
        Err(code) => return Err(api_error(StatusCode::TOO_MANY_REQUESTS, code, "调用过于频繁，请稍后再试")),
    }
    if !token.has_set(SET_PHOTO_LINKS) {
        return Err(api_error(StatusCode::FORBIDDEN, "scope_denied", "签发该链接的令牌已无「照片链接」接口集"));
    }
    Ok(())
}

/// 给压缩副本。永不给原图：副本还没生成时 409，已过保留期 410。
fn photo_finish(config: &MainConfig, name: &str, partition: &str, processed_at: Option<&str>, pending_review: i64) -> ApiResult {
    if pending_review != 0 {
        return Err(api_error(StatusCode::UNPROCESSABLE_ENTITY, "photo_format_pending_review", "照片格式无法解码，已原样保存待人工核查，没有压缩副本（API 不提供原图）"));
    }
    match std::fs::read(crate::photos::work_path(config, partition, name)) {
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

pub mod pg;
