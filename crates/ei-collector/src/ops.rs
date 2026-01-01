//! 采集端「三期·易用性对齐与防滥用、运维页、例行清理」（#20 三期，采集端块）。
//!
//! 在双端架构里的位置：采集端（外网）。本文件管三件事：
//!   1. 本机库第 3 版迁移（SCHEMA）：防滥用计数、留痕与滑块数据表（规则见 guard.rs，#9 第 1 条）；
//!   2. 运维页（行为以 Python 版 collector/app.py 1213-1265 为标尺）：/ops/queue 打包队列状态、/ops/queue.json、
//!      失败任务重试、/ops/guard 防滥用留痕。只对持运维口令（COLLECTOR_OPS_KEY）的人开放；没配口令或口令不对一律 404——
//!      采集端在外网，不能让任何人看到内部状态；
//!   3. 例行清理（Python 版 collector/worker.py run_housekeeping）：由后台进程定时调用——无主暂存目录、2 天前的表单打开锚点
//!      与已送走的本机记录、配置包归档修剪、防滥用计数与过期题目/凭证、令牌限流计数。
//!
//! 另有页面开关 SiteOptions：网页内直拍（#9 第 4 条开关，#35 起默认开）与运维口令、滑块阈值，启动时从环境变量读一次。

use crate::guard::{self, GuardSettings};
use crate::web::AppState;
use crate::{CollectorConfig, pages};
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, moment_text};
use ei_core::{ferry_package, task_queue};
use rusqlite::{Connection, params};
use serde_json::json;
use std::collections::HashMap;
use std::time::SystemTime;

/// 本块的本机库迁移（第 3 版，见 store::MIGRATIONS）；只追加，发布后不改写。
/// guard_events 是防滥用留痕：同一 IP 同种事件 1 分钟内合并计次（只许改 times/last_at/detail），30 天后由例行清理删除
/// （Python 版定版口径：留痕保留 30 天）；所以触发器只禁改「谁、何时、何事」这些身份列，不禁按保留期删除。
pub const SCHEMA: &str = "
CREATE TABLE guard_hits(                  -- #9 第 1 条：滑块分级的计数登记（滑动窗口，保留 2 小时）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL,                     -- 采集端服务器时间
    client_ip TEXT NOT NULL,
    token_hash TEXT NOT NULL,             -- 二维码令牌的 SHA-256（不存明文；不存在的令牌也只记摘要）
    kind TEXT NOT NULL,                   -- open 打开填表页 / accepted 收下一条记录 / unknown 不存在的令牌
    photos INTEGER NOT NULL DEFAULT 0     -- 收下的这条记录带的照片张数
);
CREATE INDEX idx_guard_hits_ip ON guard_hits(client_ip, at);
CREATE INDEX idx_guard_hits_token ON guard_hits(token_hash, at);
CREATE TABLE guard_events(                -- 超限、滑块触发与结果的留痕（保留 30 天，运维页 /ops/guard 可查）
    id INTEGER PRIMARY KEY,
    at TEXT NOT NULL, last_at TEXT NOT NULL,   -- 首次与最近一次发生的时刻（1 分钟内同 IP 同种事件合并成一条）
    times INTEGER NOT NULL DEFAULT 1,     -- 合并的次数
    client_ip TEXT NOT NULL DEFAULT '', token_hint TEXT NOT NULL DEFAULT '',  -- 令牌只留前 6 位提示
    device_code TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, detail TEXT NOT NULL DEFAULT ''
);
CREATE INDEX idx_guard_events_at ON guard_events(last_at);
CREATE TRIGGER guard_events_identity_fixed BEFORE UPDATE ON guard_events
WHEN NEW.at IS NOT OLD.at OR NEW.client_ip IS NOT OLD.client_ip OR NEW.token_hint IS NOT OLD.token_hint
  OR NEW.device_code IS NOT OLD.device_code OR NEW.kind IS NOT OLD.kind OR NEW.times < OLD.times
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE slider_challenges(           -- 滑块题目（2 分钟有效、最多答 3 次、答对即作废）
    challenge_id TEXT PRIMARY KEY, client_ip TEXT NOT NULL,
    target REAL NOT NULL,                 -- 缺口位置（占滑轨宽度的比例）
    issued_at TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, solved INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_slider_challenges_ip ON slider_challenges(client_ip, issued_at);
CREATE TABLE slider_passes(               -- 滑块通过凭证（Cookie 明文只在手机上，库里只存摘要）
    pass_hash TEXT PRIMARY KEY, client_ip TEXT NOT NULL, expires_at TEXT NOT NULL
);
";

/// 运维口令的环境变量名（与 Python 版同名）。不设则运维页不开放（404）。
pub const OPS_KEY_ENV: &str = "COLLECTOR_OPS_KEY";
/// 运维口令请求头名（#31 第 5 条：脚本与机读接口改用请求头，不再把口令放进 URL 查询串）。
pub const OPS_KEY_HEADER: &str = "x-ops-key";
/// 运维页短期会话 Cookie 名（POST /ops/login 签发，HttpOnly + SameSite=Strict，库里只存 SHA-256 摘要）。
pub const OPS_SESSION_COOKIE: &str = "ops_session";
/// 运维短期会话有效分钟数（30 分钟，过期需重新 POST /ops/login）。
const OPS_SESSION_TTL_MINUTES: i64 = 30;
/// 运维会话随机字节数（32 字节 = 64 位十六进制）。
const OPS_SESSION_BYTES: usize = 32;
/// 网页内直拍开关的环境变量名（#9 第 4 条开关；#35 起默认开，显式设 `0` 才关——项目方 2026-12-12「7默认开」）。
pub const IN_PAGE_CAMERA_ENV: &str = "COLLECTOR_IN_PAGE_CAMERA";
/// 采集端 Cookie（修改凭证、滑块通过凭证、运维会话）强制加 Secure 属性的开关（#31 第 4 条，HTTPS 部署设为 1）。
pub const SECURE_COOKIES_ENV: &str = "COLLECTOR_SECURE_COOKIES";

/// 页面与防滥用开关（启动时从环境变量读一次；测试直接构造）。
#[derive(Debug, Clone, Default)]
pub struct SiteOptions {
    /// 分级滑块阈值与代理层数
    pub guard: GuardSettings,
    /// 运维口令（空 = 运维页不开放）
    pub ops_key: String,
    /// 网页内直拍（部署默认开，见 [`in_page_camera_from`]；直拍照片没有 EXIF，证据等级最高到「中」）
    pub in_page_camera: bool,
    /// 是否强制给采集端 Cookie 加 Secure 属性（COLLECTOR_SECURE_COOKIES=1，HTTPS 反向代理下也会随 X-Forwarded-Proto 自动开启）
    pub secure_cookies: bool,
}

impl SiteOptions {
    /// 从环境变量读。
    pub fn from_env() -> SiteOptions {
        SiteOptions {
            guard: GuardSettings::from_env(),
            ops_key: std::env::var(OPS_KEY_ENV).unwrap_or_default().trim().to_string(),
            in_page_camera: in_page_camera_from(std::env::var(IN_PAGE_CAMERA_ENV).ok().as_deref()),
            secure_cookies: std::env::var(SECURE_COOKIES_ENV).is_ok_and(|v| v.trim() == "1"),
        }
    }
}

/// 网页内直拍开关的取值口径（#35）：不设、设空或设别的值都算开，只有显式设 `0` 才关
/// （正式立项时保密部门可要求关闭，部署时设 `COLLECTOR_IN_PAGE_CAMERA=0`）。
pub fn in_page_camera_from(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

// ------------------------------------------------------------------ 运维页

/// 运维页路由（合并进 web::router；#31 第 5 条：新增 /ops/login 与 /ops/logout，不再接受 URL ?key=...）。
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/ops/login", get(login_page).post(login_submit))
        .route("/ops/logout", post(logout_submit))
        .route("/ops/queue", get(queue_page))
        .route("/ops/queue.json", get(queue_json))
        .route("/ops/queue/{task_id}/retry", post(queue_retry))
        .route("/ops/queue/retry-all", post(queue_retry_all))
        .route("/ops/guard", get(guard_page))
}

/// 口令比较：逐字节异或累计，耗时不随第几个字符不同而变（防按响应时间逐位猜口令）。
fn same_key(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn ops_enabled(state: &AppState) -> bool {
    !state.inner().options.ops_key.is_empty()
}

fn key_matches(state: &AppState, given: &str) -> bool {
    let expected = &state.inner().options.ops_key;
    !expected.is_empty() && same_key(given.trim(), expected)
}

fn sha256_hex(value: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn new_ops_session_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; OPS_SESSION_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn extract_client_ip(headers: &axum::http::HeaderMap) -> String {
    headers
        .get(crate::web::CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}

fn extract_cookie(headers: &axum::http::HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k.trim() == name).then(|| v.trim().to_string())
        })
        .filter(|v| !v.is_empty())
}

fn ops_session_cookie(token: &str, secure: bool, clear: bool) -> String {
    let max_age = if clear { 0 } else { OPS_SESSION_TTL_MINUTES * 60 };
    let val = if clear { "" } else { token };
    let secure_attr = if secure { "; Secure" } else { "" };
    format!("{OPS_SESSION_COOKIE}={val}; Path=/ops; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure_attr}")
}

fn safe_next_path(raw: &str) -> &'static str {
    match raw.trim() {
        "/ops/guard" => "/ops/guard",
        _ => "/ops/queue",
    }
}

/// 运维接口鉴权结果。
enum OpsAuth {
    Allowed,
    Locked,
    Denied,
}

/// 统一运维鉴权（#31 第 5 条）：
///   1. 没配 COLLECTOR_OPS_KEY 一律 404；
///   2. IP 已被 guard 锁定（连续输错运维口令达上限）一律 429；
///   3. 带 `X-Ops-Key` 请求头：核对口令，错则记入 guard 失败计数；
///   4. 否则核对 `ops_session` 短期会话 Cookie（绑定 IP + 未过期）；
///   5. 若试图通过 URL 查询串 `?key=...` 传口令：明确拒绝并记入 guard 失败计数，防口令落入访问日志与浏览器历史。
async fn authorize_ops(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    has_query_key: bool,
) -> Result<OpsAuth, anyhow::Error> {
    if !ops_enabled(state) {
        return Ok(OpsAuth::Denied);
    }
    let client_ip = extract_client_ip(headers);
    let header_key = headers.get(OPS_KEY_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
    let session_cookie = extract_cookie(headers, OPS_SESSION_COOKIE);
    let now = (state.inner().clock)();
    let settings = state.inner().options.guard;
    let state_clone = state.clone();
    on_db(state, move |c| {
        if guard::ops_auth_locked(c, &settings, &client_ip, &now)? {
            return Ok(OpsAuth::Locked);
        }
        if let Some(given) = header_key {
            if key_matches(&state_clone, &given) {
                return Ok(OpsAuth::Allowed);
            }
            let locked = guard::record_ops_auth_failure(c, &settings, &client_ip, "请求头 X-Ops-Key 口令不对", &now)?;
            return Ok(if locked { OpsAuth::Locked } else { OpsAuth::Denied });
        }
        if let Some(token) = session_cookie {
            let row: Option<(String, String)> = c
                .query_row(
                    "SELECT client_ip, expires_at FROM ops_sessions WHERE session_hash=?",
                    [sha256_hex(&token)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            let valid = row.is_some_and(|(ip, expires)| {
                ip == client_ip && ei_core::calendar::parse_moment(&expires).is_some_and(|at| at > now)
            });
            if valid {
                return Ok(OpsAuth::Allowed);
            }
        }
        if has_query_key {
            let locked = guard::record_ops_auth_failure(c, &settings, &client_ip, "禁止在 URL 查询串传递运维口令", &now)?;
            return Ok(if locked { OpsAuth::Locked } else { OpsAuth::Denied });
        }
        Ok(OpsAuth::Denied)
    })
    .await
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], "<p>没有这个页面。</p>").into_response()
}

fn locked_response() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<p>运维口令连续验证失败次数过多，已暂停受理，请稍后再试。</p>",
    )
        .into_response()
}

fn html(state: &AppState, name: &str, context: serde_json::Value) -> Response {
    html_status(state, StatusCode::OK, name, context)
}

fn html_status(state: &AppState, status: StatusCode, name: &str, context: serde_json::Value) -> Response {
    match pages::render(&state.inner().pages, name, context) {
        Ok(body) => (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response(),
        Err(error) => server_error(error),
    }
}

fn server_error(error: anyhow::Error) -> Response {
    tracing::error!("[采集端运维页] 出错：{error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "服务器出错了，请稍后重试。").into_response()
}

async fn on_db<T: Send + 'static>(state: &AppState, work: impl FnOnce(&mut Connection) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let config = state.inner().config.clone();
    tokio::task::spawn_blocking(move || {
        let mut conn = config.connect()?;
        work(&mut conn)
    })
    .await?
}

/// 运维登录页（#31 第 5 条）：浏览器用 POST 输入口令换短期会话 Cookie；未配置 COLLECTOR_OPS_KEY 时一律 404。
async fn login_page(State(state): State<AppState>, Query(query): Query<HashMap<String, String>>) -> Response {
    if !ops_enabled(&state) {
        return not_found();
    }
    let next = safe_next_path(query.get("next").map(String::as_str).unwrap_or(""));
    html(&state, "ops_login.html", json!({"next": next, "error": serde_json::Value::Null}))
}

/// 运维登录提交：校验口令 → 签发 30 分钟 HttpOnly SameSite=Strict 会话 Cookie；失败计入 guard（#34① 统一 BEGIN IMMEDIATE 写事务）。
async fn login_submit(State(state): State<AppState>, request: Request) -> Response {
    if !ops_enabled(&state) {
        return not_found();
    }
    let headers = request.headers().clone();
    let client_ip = extract_client_ip(&headers);
    let secure = crate::web::request_is_secure(&state, &headers);
    let form = match crate::form::read_small_form(request, state.inner().ingress.small_body_bytes).await {
        Ok(form) => form,
        Err(crate::form::FormError::TooLarge) => return (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大").into_response(),
        Err(_) => return not_found(),
    };
    let key = form.text("key", 200);
    let next = safe_next_path(&form.text("next", 64));
    let now = (state.inner().clock)();
    let settings = state.inner().options.guard;
    let ok_key = key_matches(&state, &key);
    let outcome = on_db(&state, move |c| {
        ei_core::db::write_tx(c, |tx| -> anyhow::Result<Result<String, bool>> {
            if guard::ops_auth_locked(tx, &settings, &client_ip, &now)? {
                return Ok(Err(true));
            }
            if !ok_key {
                let locked = guard::record_ops_auth_failure_in(tx, &settings, &client_ip, "运维登录页口令不对", &now)?;
                return Ok(Err(locked));
            }
            let token = new_ops_session_token();
            let expires = moment_text(&(now + Duration::minutes(OPS_SESSION_TTL_MINUTES)));
            tx.execute(
                "INSERT INTO ops_sessions(session_hash, client_ip, expires_at) VALUES (?,?,?)",
                params![sha256_hex(&token), client_ip, expires],
            )?;
            Ok(Ok(token))
        })
    })
    .await;
    match outcome {
        Ok(Ok(token)) => {
            let mut resp = (StatusCode::SEE_OTHER, [(header::LOCATION, next)]).into_response();
            if let Ok(val) = axum::http::HeaderValue::from_str(&ops_session_cookie(&token, secure, false)) {
                resp.headers_mut().append(header::SET_COOKIE, val);
            }
            resp
        }
        Ok(Err(true)) => locked_response(),
        Ok(Err(false)) => html_status(
            &state,
            StatusCode::UNAUTHORIZED,
            "ops_login.html",
            json!({"next": next, "error": "运维口令不对，请核对后重试（连续失败将暂时锁定）。"}),
        ),
        Err(error) => server_error(error),
    }
}

/// 退出运维会话：删除服务端会话记录并清除 Cookie。
async fn logout_submit(State(state): State<AppState>, request: Request) -> Response {
    if !ops_enabled(&state) {
        return not_found();
    }
    let headers = request.headers().clone();
    let secure = crate::web::request_is_secure(&state, &headers);
    if let Some(token) = extract_cookie(&headers, OPS_SESSION_COOKIE) {
        let _ = on_db(&state, move |c| {
            ei_core::db::write_tx(c, |tx| -> anyhow::Result<()> {
                tx.execute("DELETE FROM ops_sessions WHERE session_hash=?", [sha256_hex(&token)])?;
                Ok(())
            })
        })
        .await;
    }
    let mut resp = (StatusCode::SEE_OTHER, [(header::LOCATION, "/ops/login")]).into_response();
    if let Ok(val) = axum::http::HeaderValue::from_str(&ops_session_cookie("", secure, true)) {
        resp.headers_mut().append(header::SET_COOKIE, val);
    }
    resp
}

/// 打包队列状态页（#2 范围 1、#31 第 5 条）：待处理、最老一条等待、失败列表与重试；顶部显示重试结果。
async fn queue_page(State(state): State<AppState>, headers: axum::http::HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    match authorize_ops(&state, &headers, query.contains_key("key")).await {
        Ok(OpsAuth::Allowed) => {}
        Ok(OpsAuth::Locked) => return locked_response(),
        Ok(OpsAuth::Denied) => return not_found(),
        Err(error) => return server_error(error),
    }
    match on_db(&state, |c| Ok(task_queue::stats(c)?)).await {
        Ok(stats) => html(&state, "ops_queue.html", json!({"stats": stats, "notice": query.get("notice")})),
        Err(error) => server_error(error),
    }
}

/// 打包队列状态（机读）：凭 X-Ops-Key 请求头或 ops_session 会话访问。
async fn queue_json(State(state): State<AppState>, headers: axum::http::HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    match authorize_ops(&state, &headers, query.contains_key("key")).await {
        Ok(OpsAuth::Allowed) => {}
        Ok(OpsAuth::Locked) => return locked_response(),
        Ok(OpsAuth::Denied) => return not_found(),
        Err(error) => return server_error(error),
    }
    match on_db(&state, |c| Ok(task_queue::stats(c)?)).await {
        Ok(stats) => axum::Json(stats).into_response(),
        Err(error) => server_error(error),
    }
}

/// 失败任务重试：放回待处理，303 回队列页并在顶部说明结果（失败任务的数据与照片都还在本机；Location 不带口令）。
async fn queue_retry(State(state): State<AppState>, Path(task_id): Path<i64>, request: Request) -> Response {
    retry_with(state, request, move |c| {
        let done = task_queue::retry_failed(c, task_id)?;
        Ok(if done { format!("任务 {task_id} 已放回待处理，后台进程会马上重试") } else { format!("任务 {task_id} 不是失败状态，无需重试") })
    })
    .await
}

/// 全部失败任务一次放回（工单 #64）：磁盘满、摆渡目录写不进之后不用一条条点。
async fn queue_retry_all(State(state): State<AppState>, request: Request) -> Response {
    retry_with(state, request, |c| {
        let count = task_queue::retry_all_failed(c)?;
        Ok(if count > 0 { format!("{count} 个失败任务已放回待处理，后台进程会依次重试") } else { "没有失败任务，不用重试".to_string() })
    })
    .await
}

/// 两种重试共用：查请求体上限与运维会话 → 执行 → 303 回队列页、顶部显示结果。
async fn retry_with(state: AppState, request: Request, retry: impl FnOnce(&mut Connection) -> anyhow::Result<String> + Send + 'static) -> Response {
    let headers = request.headers().clone();
    let has_query_key = request.uri().query().is_some_and(|q| q.split('&').any(|kv| kv == "key" || kv.starts_with("key=")));
    // 先检查请求体上限（保持与 #26 小表单上限测试一致，先消费并校验请求体大小）
    if let Err(error) = crate::form::read_small_form(request, state.inner().ingress.small_body_bytes).await {
        return match error {
            crate::form::FormError::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "请求体过大").into_response(),
            _ => not_found(),
        };
    }
    match authorize_ops(&state, &headers, has_query_key).await {
        Ok(OpsAuth::Allowed) => {}
        Ok(OpsAuth::Locked) => return locked_response(),
        Ok(OpsAuth::Denied) => return not_found(),
        Err(error) => return server_error(error),
    }
    let notice = match on_db(&state, retry).await {
        Ok(notice) => notice,
        Err(error) => return server_error(error),
    };
    let location = format!("/ops/queue?notice={}", percent_encode(&notice));
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

/// 防滥用留痕页（#9 第 1 条、#31 第 5 条）：现行阈值、近 24 小时各类事件次数、最近的留痕明细。
async fn guard_page(State(state): State<AppState>, headers: axum::http::HeaderMap, Query(query): Query<HashMap<String, String>>) -> Response {
    match authorize_ops(&state, &headers, query.contains_key("key")).await {
        Ok(OpsAuth::Allowed) => {}
        Ok(OpsAuth::Locked) => return locked_response(),
        Ok(OpsAuth::Denied) => return not_found(),
        Err(error) => return server_error(error),
    }
    let now = (state.inner().clock)();
    let loaded = on_db(&state, move |c| Ok((guard::event_counts(c, &now)?, guard::recent_events(c)?))).await;
    let (counts, events) = match loaded {
        Ok(found) => found,
        Err(error) => return server_error(error),
    };
    let inner = state.inner();
    let thresholds = guard::current_thresholds(
        &inner.options.guard,
        inner.rate.records_per_hour,
        inner.rate.photos_per_hour,
        &inner.upload.photo_mb(),
        &inner.upload.form_mb(),
    );
    html(&state, "ops_guard.html", json!({"thresholds": thresholds, "counts": counts, "events": events}))
}

/// URL 查询参数的百分号编码（中文提示放进跳转地址用）。
fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

// ------------------------------------------------------------------ 例行清理（后台进程调用）

/// 后台进程跑例行清理的间隔：10 分钟（Python 版 HOUSEKEEPING_SECONDS）。
pub const HOUSEKEEPING_INTERVAL_SECONDS: u64 = 600;
/// 暂存目录闲置超过 1 小时、且库里没有对应记录，才算无主（请求线程先写照片后写库，刚写的目录不能误删）。
const ORPHAN_SPOOL_IDLE_SECONDS: u64 = 3600;
/// 表单打开锚点与已送走的本机记录保留 2 天：够覆盖本班修改、班后迟交护栏、网络重发认出「已收过」；
/// 更早的历史只在内网主系统查（#8 第 1 条：外网不留历史点检明细）。
const LOCAL_RETENTION_DAYS: i64 = 2;
/// 已处理配置包的归档（含拒收隔离）只留最近 50 个（排查用），更早的删掉，免得外网磁盘上堆满旧配置。
const KEEP_CONFIG_PACKAGE_FILES: usize = 50;
/// 令牌维度每小时限额的计数（token_hits）只需覆盖 1 小时窗口，留 2 小时。
const TOKEN_HIT_RETENTION_HOURS: i64 = 2;

/// 一次例行清理的结果（日志与测试用）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Housekeeping {
    /// 删掉的无主暂存目录数
    pub orphan_spools: usize,
    /// 删掉的表单打开锚点数
    pub form_opens: usize,
    /// 删掉的本机记录数
    pub local_records: usize,
    /// 删掉的旧配置包归档文件数
    pub config_archives: usize,
    /// 清掉的防滥用计数、留痕、题目、凭证、过期运维会话与令牌限流计数行数
    pub guard_rows: usize,
    /// WAL 是否已并回主库并截成 0 字节（有人正在读写时跳过，下一轮再来；#53）
    pub wal_truncated: bool,
}

/// 跑一轮例行清理（#34①：磁盘扫描与目录删改在事务外执行，全部库表清理合并为一次短 `BEGIN IMMEDIATE` 写事务，不长时间占写锁）。
/// now 为服务器此刻（测试注入）；暂存目录的闲置判定按目录修改时间与 now 比。
pub fn run_housekeeping(config: &CollectorConfig, connection: &mut Connection, now: &FactoryTime) -> anyhow::Result<Housekeeping> {
    let orphan_spools = clean_orphan_spools(config, connection, now)?;
    let cutoff = moment_text(&(*now - Duration::days(LOCAL_RETENTION_DAYS)));
    // 先在事务外挑出「已封包且暂存目录已清理」的旧记录编号（避免持写锁扫磁盘）
    let removable_records = collect_removable_local_records(config, connection, &cutoff)?;
    let config_archives = prune_config_archives(config);
    // 断电、进程被杀时留在发件箱里的半截文件（工单 #64）
    ferry_package::sweep_partials(&config.ferry_outbox);
    let now_str = moment_text(now);
    let token_cutoff = moment_text(&(*now - Duration::hours(TOKEN_HIT_RETENTION_HOURS)));
    let (form_opens, local_records, guard_rows) = ei_core::db::write_tx(connection, |tx| -> anyhow::Result<(usize, usize, usize)> {
        let form_opens = tx.execute("DELETE FROM form_opens WHERE opened_at<?", [&cutoff])?;
        let mut local_records = 0;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM records WHERE submission_uuid=?")?;
            for uuid in &removable_records {
                local_records += stmt.execute(params![uuid])?;
            }
        }
        let mut guard_rows = guard::purge(tx, now)?;
        guard_rows += tx.execute("DELETE FROM ops_sessions WHERE expires_at<?", [&now_str])?;
        guard_rows += tx.execute("DELETE FROM token_hits WHERE at<?", [&token_cutoff])?;
        Ok((form_opens, local_records, guard_rows))
    })?;
    // #53：写事务之外把 WAL 并回主库并截短（本机库开着 secure_delete，抹掉的令牌明文并回后即被 0 覆盖）
    let wal_truncated = crate::store::truncate_wal(connection)?;
    Ok(Housekeeping { orphan_spools, form_opens, local_records, config_archives, guard_rows, wal_truncated })
}

/// 删掉无主暂存目录：库里没有对应记录（入库失败后没删干净）、且已闲置 1 小时以上。
/// 库里有记录的暂存目录一律不动——那是还在排队或打包失败待重试的数据，删了就丢照片。
fn clean_orphan_spools(config: &CollectorConfig, connection: &Connection, now: &FactoryTime) -> anyhow::Result<usize> {
    let Ok(entries) = std::fs::read_dir(config.spool_dir()) else { return Ok(0) };
    let now = SystemTime::from(now.with_timezone(&chrono::Utc));
    let mut removed = 0;
    for entry in entries.flatten() {
        let idle = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age.as_secs() >= ORPHAN_SPOOL_IDLE_SECONDS);
        if !idle {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let owned: i64 = connection.query_row("SELECT COUNT(*) FROM records WHERE submission_uuid=?", [&name], |row| row.get(0))?;
        if owned == 0 {
            let _ = std::fs::remove_dir_all(entry.path());
            tracing::info!("[采集端后台] 清理无主暂存目录 {name}");
            removed += 1;
        }
    }
    Ok(removed)
}

/// 找出 2 天前、已封包送走且暂存目录已不存在的本机记录编号（磁盘检查在写事务外做，见 `run_housekeeping`）。
fn collect_removable_local_records(config: &CollectorConfig, connection: &Connection, cutoff: &str) -> anyhow::Result<Vec<String>> {
    let mut statement = connection.prepare("SELECT submission_uuid FROM records WHERE received_at<? AND packaged_at IS NOT NULL")?;
    let candidates: Vec<String> = statement.query_map([cutoff], |row| row.get(0))?.collect::<Result<_, _>>()?;
    Ok(candidates.into_iter().filter(|uuid| !config.spool_dir().join(uuid).is_dir()).collect())
}

/// 已处理配置包的归档与拒收隔离各只留最近 50 个（文件名按生成时间排序）。返回删除个数。
fn prune_config_archives(config: &CollectorConfig) -> usize {
    let mut removed = 0;
    for directory in [config.data_dir.join("config-archive"), config.data_dir.join("config-rejected")] {
        let names = ei_core::ferry_package::list_ready_packages(&directory);
        let surplus = names.len().saturating_sub(KEEP_CONFIG_PACKAGE_FILES);
        for name in &names[..surplus] {
            if std::fs::remove_file(directory.join(name)).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_comparison_and_encoding() {
        assert!(same_key("abc", "abc"));
        assert!(!same_key("abd", "abc"));
        assert!(!same_key("ab", "abc"));
        assert_eq!(percent_encode("a b/任"), "a%20b%2F%E4%BB%BB");
    }
}
