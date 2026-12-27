//! 管理端网页框架：请求收集、身份认证、CSRF、页面渲染（主系统，内网）。
//!
//! 在双端架构里的位置：管理端只经网关（nginx + Authelia）进入；本层先认身份（identity，每请求实时查库），
//! 再把请求交给 pages 里的处理函数。数据库操作是同步的（postgres 同步驱动），整段处理放进 tokio 的阻塞线程池执行，
//! 不占用异步工作线程。页面服务端渲染（minijinja，模板嵌入二进制、HTML 自动转义）。
//!
//! 易用性口径（需求文档常驻规则）：任何动作的成败/状态提示必须在动作发生的界面当场呈现——POST 处理完直接渲染结果页，
//! 页面顶部给出成功/失败说明，不靠跳转后再找。
//! CSRF：双提交口令——GET 页面时下发 Cookie `ei_csrf`，表单隐藏字段 `csrf_token` 必须与之相同（multipart 同样校验）。
//!
//! 数据库（工单 #43 接线切换）：主系统业务库是 PostgreSQL。`AppState` 带着 `pg::Db`，每个请求从网页连接池取一条连接放进
//! `Ctx`（[`Ctx::db`] 读、[`Ctx::write`] 走 `pg::write_tx` 写事务入口，遇死锁、序列化失败、等锁超时自动整段重跑），
//! 请求结束归还。身份认证、全部页面、只读 API 都走 PostgreSQL；没接上数据库时一律回「服务器暂时不可用」。
//! 同步连接一律在阻塞线程池里用，不上 tokio 异步线程。

mod assets;
mod nav;
mod pages;
mod paging;
pub use paging::{FilterColumns, ListFilter};
#[cfg(test)]
pub(crate) use pages::PHOTO_ORIGINAL_AUDIT_ACTION;

use crate::MainConfig;
use crate::identity::{Account, AuthOutcome, GATEWAY_SECRET_HEADER, USER_HEADER};
use crate::store::random_hex;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use minijinja::Environment;
use serde_json::{Value, json};
use std::sync::Arc;

/// 管理端上传上限：只上传 Excel，留足余量（网关同样限制 25 MB）。
const MAX_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
/// 本地纯 HTTP 调试用的 CSRF Cookie 名（无 Secure，仅供本地冒烟/开发）。
const CSRF_COOKIE_HTTP: &str = "ei_csrf";
/// HTTPS / 正式网关部署用的 CSRF Cookie 名（#31 第 4 条：`__Host-` 前缀强制 Secure + Path=/ + 无 Domain，防子域 Cookie 注入）。
const CSRF_COOKIE_HOST: &str = "__Host-ei_csrf";
/// 强制开启管理端 Secure + `__Host-` CSRF Cookie 的环境变量（设 1 强制开启；设 0 强制关闭；不设时按 X-Forwarded-Proto: https 自动启用）。
const MAIN_SECURE_COOKIES_ENV: &str = "MAIN_SECURE_COOKIES";

/// 网页进程共享状态。
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
    /// 数据库健康检查用的监控句柄（#46，MAIN_PG_MONITOR_URL；不设为 None，运维页提示未配置）
    db_monitor: Option<crate::pg::health::Monitor>,
    /// 主系统 PostgreSQL（网页池、后台池）；正式进程由 serve 接上，没接上时页面与 API 一律回 503
    db: Option<crate::pg::Db>,
}

struct Inner {
    config: MainConfig,
    env: Environment<'static>,
    /// 只读 API 的限流计数（进程内滑动窗口，见 api_tokens::RateLimiter）
    limiter: crate::api_tokens::RateLimiter,
}

macro_rules! templates {
    ($env:expr, $($name:literal),* $(,)?) => {
        $( $env.add_template($name, include_str!(concat!("../../templates/", $name))).expect(concat!("模板语法正确：", $name)); )*
    };
}

impl AppState {
    /// 建状态：加载全部页面模板。
    pub fn new(config: MainConfig) -> AppState {
        let mut env = Environment::new();
        // 输出转义只转 & < > " '，不转 /（minijinja 默认连 / 也转，链接文字会变成 &#x2f;）；
        // 空值（数据库 NULL）渲染为空白，不显示成 none。
        env.set_formatter(|out, state, value| {
            if value.is_none() || value.is_undefined() {
                return Ok(());
            }
            if state.auto_escape() == minijinja::AutoEscape::Html && !value.is_safe() {
                let text = value.as_str().map(str::to_string).unwrap_or_else(|| value.to_string());
                out.write_str(&escape(&text).replace('\'', "&#39;"))?;
                return Ok(());
            }
            minijinja::escape_formatter(out, state, value)
        });
        // 时刻显示：库里存的是带时区的 RFC 3339 文本（厂区时区），页面统一显示到分钟「YYYY-MM-DD HH:MM」
        env.add_filter("t", |text: Option<String>| -> String {
            text.map(|t| t.chars().take(16).collect::<String>().replace('T', " ")).unwrap_or_default()
        });
        // 样式、脚本、图标的网址（带内容指纹，浏览器长期缓存，见 assets.rs）
        for (key, name) in [("asset_css", "app.css"), ("asset_js", "app.js"), ("asset_icons", "icons.svg")] {
            env.add_global(key, assets::url(name));
        }
        templates!(
            env,
            "base.html",
            "pager.html",
            "list_filter.html",
            "device_picker.html",
            "message.html",
            "dashboard.html",
            "identities.html",
            "templates.html",
            "template_versions.html",
            "devices.html",
            "device_new.html",
            "device_detail.html",
            "device_import.html",
            "teams.html",
            "records.html",
            "record_detail.html",
            "events.html",
            "missing.html",
            "reports.html",
            "matrix.html",
            "imports.html",
            "held.html",
            "queue.html",
            "notifications.html",
            "labels.html",
            "api_tokens.html",
            "backup.html",
            "backup_restore_confirm.html",
            "device_retire.html",
        );
        // #20 三期各块页面模板（各块在自己的页面子模块里登记）
        for (name, source) in pages::phase3_templates() {
            env.add_template(name, source).unwrap_or_else(|error| panic!("模板语法正确：{name}：{error}"));
        }
        let db_monitor = crate::pg::health::Monitor::from_env().unwrap_or_else(|error| {
            tracing::warn!("数据库健康检查未启用：{error:#}");
            None
        });
        AppState { inner: Arc::new(Inner { config, env, limiter: crate::api_tokens::RateLimiter::default() }), db_monitor, db: None }
    }

    /// 接上主系统 PostgreSQL（serve 启动时连好；测试用 `pg::testing::TestDb::db()`）。
    pub fn with_db(mut self, db: crate::pg::Db) -> AppState {
        self.db = Some(db);
        self
    }

    /// 主系统 PostgreSQL 句柄。
    pub fn db(&self) -> Option<&crate::pg::Db> {
        self.db.as_ref()
    }

    /// 换监控句柄（测试用；正式由 MAIN_PG_MONITOR_URL 决定）。
    pub fn with_db_monitor(mut self, monitor: Option<crate::pg::health::Monitor>) -> AppState {
        self.db_monitor = monitor;
        self
    }

    /// 监控句柄。
    pub fn db_monitor(&self) -> Option<&crate::pg::health::Monitor> {
        self.db_monitor.as_ref()
    }

    /// 配置。
    pub fn config(&self) -> &MainConfig {
        &self.inner.config
    }
}

/// 管理端路由：/healthz 与静态样式脚本免认证（不含业务数据，不查库），其余一律经 `handle`。
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .route("/static/{name}", axum::routing::get(assets::serve))
        .fallback(handle)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_UPLOAD_BYTES))
        .with_state(state)
}

/// 一次请求收集到的内容（同步处理函数用）。
pub struct Req {
    /// 方法
    pub method: Method,
    /// 路径
    pub path: String,
    /// 查询参数
    pub query: Vec<(String, String)>,
    /// 表单字段
    pub form: Vec<(String, String)>,
    /// 上传文件：（字段名, 文件名, 内容）
    pub files: Vec<(String, String, Vec<u8>)>,
    headers: HeaderMap,
}

impl Req {
    /// 只带查询参数的请求（单元测试用）。
    #[cfg(test)]
    pub(crate) fn for_test(query: &[(&str, &str)]) -> Req {
        let query = query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Req { method: Method::GET, path: "/".into(), query, form: Vec::new(), files: Vec::new(), headers: HeaderMap::new() }
    }

    /// 查询参数。
    pub fn q(&self, key: &str) -> Option<&str> {
        self.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }

    /// 表单字段（没有为空串，已去首尾空白）。
    pub fn f(&self, key: &str) -> String {
        self.form.iter().find(|(k, _)| k == key).map(|(_, v)| v.trim().to_string()).unwrap_or_default()
    }

    /// 同名表单字段全部取值（多选）。
    pub fn f_all(&self, key: &str) -> Vec<String> {
        self.form.iter().filter(|(k, _)| k == key).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty()).collect()
    }

    /// 上传文件（文件名, 内容）。
    pub fn file(&self, key: &str) -> Option<(&str, &[u8])> {
        self.files.iter().find(|(k, _, data)| k == key && !data.is_empty()).map(|(_, name, data)| (name.as_str(), data.as_slice()))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn cookie(&self, name: &str) -> Option<String> {
        self.headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|pair| {
            let (k, v) = pair.trim().split_once('=')?;
            (k == name).then(|| v.to_string())
        })
    }
}

/// 处理函数的上下文：库连接、账号、页面公共数据。
pub struct Ctx<'a> {
    /// 共享状态
    pub state: &'a AppState,
    /// 主系统 PostgreSQL 连接（网页池取出，请求结束归还）
    pg: std::cell::RefCell<crate::pg::PooledClient>,
    /// 当前账号
    pub account: Account,
    /// 请求路径（左侧导航标当前页用）
    path: String,
    csrf: String,
    new_csrf: bool,
    /// 本次提交的表单字段（只有 POST 有）：没办成时随页面带回，由脚本填回原表单（工单 #99，见 `refill_json`）
    submitted: Vec<(String, String)>,
}

/// 没办成的页面带回的表单内容：{"path": 提交地址, "fields": [[名, 值]…]}，放在 `<script type="application/json">` 里，
/// 由 static/app.js 的 refill 填回同一张表单。防跨站令牌不带；`<`、`>`、`&` 写成转义，内容里有「</script>」也不会跑出标签。
fn refill_json(path: &str, submitted: &[(String, String)]) -> String {
    let fields: Vec<&(String, String)> = submitted.iter().filter(|(name, _)| name != "csrf_token").collect();
    let text = json!({"path": path, "fields": fields}).to_string();
    text.replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026")
}

impl Ctx<'_> {
    /// 配置。
    pub fn config(&self) -> &MainConfig {
        self.state.config()
    }

    /// PostgreSQL 连接（读用；同一时刻只借一次，借出的要在下一次借之前放掉）。
    /// 用法：`devices::pg::get_device(&mut *ctx.db()?, id)`。
    pub fn db(&self) -> anyhow::Result<std::cell::RefMut<'_, postgres::Client>> {
        let pooled = self.pg.try_borrow_mut().map_err(|_| anyhow::anyhow!("同一请求里重复借用数据库连接（程序错误）"))?;
        Ok(std::cell::RefMut::map(pooled, |c| &mut **c))
    }

    /// 写事务入口：整段在 `pg::write_tx` 里执行（事务体可能被重跑，里面不做不可逆的外部动作）。
    pub fn write<T>(&self, label: &str, body: impl FnMut(&mut postgres::Transaction<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
        crate::pg::write_tx(&mut *self.db()?, label, body)
    }

    /// 导航上的待办条数（每次渲染一条语句取齐）。取不出按 0，不耽误页面打开。
    fn pending_counts(&self, client: &mut impl postgres::GenericClient) -> nav::Pending {
        let mut args = crate::scope::pg::SqlArgs::new();
        let held = pages::scope_pg(self, "division", &mut args);
        let notices = if self.account.can("handle_notifications") { pages::scope_pg(self, "division", &mut args) } else { " AND false".into() };
        let sql = format!(
            "SELECT (SELECT count(*) FROM held_records WHERE state='pending'{held}), (SELECT count(*) FROM notifications WHERE handled_at IS NULL{notices})"
        );
        match client.query_one(&sql, &args.as_params()) {
            Ok(row) => nav::Pending { held: row.get(0), notices: row.get(1) },
            Err(error) => {
                tracing::warn!("导航待办条数没数出来：{error}");
                nav::Pending::default()
            }
        }
    }

    /// 渲染页面：合并公共数据（账号、导航权限、CSRF、链路状态、提示）。flash：（ok/error/warn, 文字）。
    pub fn render(&self, template: &str, data: Value, flash: Option<(&str, String)>) -> Response {
        self.render_status(StatusCode::OK, template, data, flash)
    }

    /// 带状态码渲染。
    pub fn render_status(&self, status: StatusCode, template: &str, mut data: Value, flash: Option<(&str, String)>) -> Response {
        let mut background_alarms = Vec::new();
        let mut backup_watch = crate::backup::BackupWatch::default();
        let (link, pending) = match self.db() {
            Ok(mut client) => {
                // 后台停了、任务失败只告诉能处理的人（工单 #64）
                if self.account.can("view_queue") {
                    background_alarms = crate::watchdog::alarms(&mut *client).unwrap_or_default();
                    backup_watch = crate::watchdog::backup_watch(&mut *client).unwrap_or_default();
                }
                (
                    crate::ferry_link::pg::status(&mut *client).ok(),
                    self.pending_counts(&mut *client),
                )
            }
            Err(_) => (None, nav::Pending::default()),
        };
        let permissions = [
            "manage_templates", "maintain_device_list", "set_shift_plan", "set_device_status", "manage_teams", "manage_qr_codes",
            "review_flags", "maintain_abnormal_events", "handle_held_records", "declare_shift_exceptions", "handle_notifications", "publish_config", "view_ferry_log",
            "view_queue", "manage_identities", "manage_api_tokens", "manage_backup", "restore_device",
            // #20 三期
            "correct_records", "query_records", "post_close_revision", "transfer_device", "grant_device_history", "monthly_package",
            "view_audit", "spot_check_flags", "set_plate_waiver", "manage_pilot", "pilot_reconcile", "view_upload_stats",
            // #21
            "maintain_fault_tags", "switch_collector_modules",
            // #38
            "report_maintenance_plans", "manage_maintenance_quotas",
            // #55
            "download_original_photos",
            // #61
            "manage_shift_hours",
        ];
        let can: serde_json::Map<String, Value> = permissions.iter().map(|p| (p.to_string(), Value::Bool(self.account.can(p)))).collect();
        if let Value::Object(map) = &mut data {
            map.insert("account".into(), serde_json::to_value(&self.account).unwrap_or(Value::Null));
            map.insert("scope_text".into(), Value::String(self.account.scope_text()));
            map.insert("can".into(), Value::Object(can));
            map.insert("csrf".into(), Value::String(self.csrf.clone()));
            map.insert("link".into(), serde_json::to_value(link).unwrap_or(Value::Null));
            map.insert("nav".into(), nav::view(&self.account, &self.path, pending));
            map.insert("background_alarms".into(), json!(background_alarms));
            map.insert("backup_watch".into(), json!(backup_watch)); // 磁盘余量与备份情况（#66 ①），看不了队列的账号为空
            map.insert("logout_url".into(), Value::String(self.config().logout_url.clone()));
            if let Some((kind, text)) = flash {
                if kind == "error" && !self.submitted.is_empty() {
                    map.insert("refill_json".into(), Value::String(refill_json(&self.path, &self.submitted)));
                }
                map.insert("flash".into(), json!({"kind": kind, "text": text}));
            }
        }
        let body = match self.state.inner.env.get_template(template).and_then(|t| t.render(minijinja::Value::from_serialize(&data))) {
            Ok(body) => body,
            Err(error) => {
                tracing::error!("页面 {template} 渲染失败：{error:#}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "页面渲染失败，请联系管理员").into_response();
            }
        };
        html(status, body)
    }

    /// 提示页（无权限、找不到、操作失败等）。
    pub fn message(&self, status: StatusCode, title: &str, text: &str) -> Response {
        self.render_status(status, "message.html", json!({"title": title, "text": text}), None)
    }

    /// 无权限（403）。
    pub fn forbidden(&self) -> Response {
        self.message(StatusCode::FORBIDDEN, "无权限", "当前账号没有这项操作的权限。")
    }

    /// 找不到（404，越权访问别的事业部设备同样回 404，不暴露存在与否）。
    pub fn not_found(&self) -> Response {
        self.message(StatusCode::NOT_FOUND, "找不到", "没有这条记录，或不在当前账号的事业部范围内。")
    }
}

/// HTML 应答。
pub fn html(status: StatusCode, body: String) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    response
}

/// 二进制下载/图片应答。
pub fn bytes(content_type: &'static str, data: Vec<u8>, filename: Option<&str>) -> Response {
    let mut response = (StatusCode::OK, data).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(name) = filename {
        // 文件名可能含中文：按 RFC 5987 百分号编码
        let encoded: String = name.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect();
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded}")) {
            response.headers_mut().insert(header::CONTENT_DISPOSITION, value);
        }
    }
    response
}

fn plain_page(status: StatusCode, title: &str, text: &str) -> Response {
    html(
        status,
        format!(
            "<!doctype html><html lang=\"zh\"><head><meta charset=\"utf-8\"><title>{title}</title></head><body style=\"font-family:sans-serif;padding:24px\"><h2>{title}</h2><p>{text}</p></body></html>"
        ),
    )
}

/// 统一入口：收集请求 → 阻塞线程里认证、校验 CSRF、分派。
async fn handle(State(state): State<AppState>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    if path == "/api" || path.starts_with("/api/") {
        // 对外只读 API：只认 Bearer 令牌，不认网关身份头与会话（#5），不经下面的页面认证与 CSRF
        let remote = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip().to_string())
            .unwrap_or_default();
        // 经网关转发时记下网关给的原始来源（网关对 /api/v1/ 会覆盖写 X-Forwarded-For），两者都记，便于追查
        let forwarded = request.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok()).map(str::to_string);
        let api_request = crate::api::ApiRequest {
            method: method.to_string(),
            path,
            raw_query: request.uri().query().unwrap_or_default().to_string(),
            query: request.uri().query().map(serde_urlencoded_pairs).unwrap_or_default(),
            authorization: request.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::to_string),
            remote_addr: match forwarded {
                Some(original) => format!("{original}（经 {remote}）"),
                None => remote,
            },
        };
        return match tokio::task::spawn_blocking(move || match state.db() {
            Some(db) => crate::api::pg::handle(state.config(), &state.inner.limiter, db, api_request),
            None => crate::api::error_response(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "主系统数据库没有接上，请稍后重试", &[]),
        })
        .await
        {
            Ok(response) => response,
            Err(_) => plain_page(StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误", "请稍后重试。"),
        };
    }
    let query: Vec<(String, String)> = request
        .uri()
        .query()
        .map(|q| serde_urlencoded_pairs(q))
        .unwrap_or_default();
    let headers = request.headers().clone();
    let mut form = Vec::new();
    let mut files = Vec::new();
    if method == Method::POST {
        let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if content_type.starts_with("multipart/form-data") {
            let mut multipart = match Multipart::from_request(request, &state).await {
                Ok(m) => m,
                Err(_) => return plain_page(StatusCode::BAD_REQUEST, "上传格式不对", "请重新选择文件后提交。"),
            };
            loop {
                match multipart.next_field().await {
                    Ok(Some(field)) => {
                        let name = field.name().unwrap_or("").to_string();
                        let filename = field.file_name().map(str::to_string);
                        let Ok(data) = field.bytes().await else {
                            return plain_page(StatusCode::BAD_REQUEST, "上传中断", "文件没有传完整，请重试。");
                        };
                        match filename {
                            Some(filename) => files.push((name, filename, data.to_vec())),
                            None => form.push((name, String::from_utf8_lossy(&data).to_string())),
                        }
                    }
                    Ok(None) => break,
                    Err(_) => return plain_page(StatusCode::PAYLOAD_TOO_LARGE, "文件太大或上传中断", "上传上限 25 MB，请检查文件后重试。"),
                }
            }
        } else {
            match axum::Form::<Vec<(String, String)>>::from_request(request, &state).await {
                Ok(axum::Form(pairs)) => form = pairs,
                Err(_) => return plain_page(StatusCode::BAD_REQUEST, "表单格式不对", "请刷新页面后重试。"),
            }
        }
    }
    let req = Req { method, path, query, form, files, headers };
    match tokio::task::spawn_blocking(move || dispatch(&state, req)).await {
        Ok(response) => response,
        Err(_) => plain_page(StatusCode::INTERNAL_SERVER_ERROR, "服务器内部错误", "请稍后重试。"),
    }
}

/// 解析查询串（百分号解码）。
fn serde_urlencoded_pairs(query: &str) -> Vec<(String, String)> {
    axum::extract::Query::<Vec<(String, String)>>::try_from_uri(&format!("/?{query}").parse().unwrap_or_default())
        .map(|q| q.0)
        .unwrap_or_default()
}

fn dispatch(state: &AppState, req: Req) -> Response {
    if let Some(text) = crate::restore::maintenance_message(state.config()) {
        // 恢复中（#7 第 4 条「恢复期间暂停其他页面」）：备份页照常可看进度，其余页面一律显示维护说明，防止恢复途中有人写入
        if !req.path.starts_with("/backup") {
            let mut response = plain_page(StatusCode::SERVICE_UNAVAILABLE, "正在恢复数据", &format!("{}。请稍候几分钟再刷新本页；管理员可在「备份与恢复」页看进度。", escape(&text)));
            response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("30"));
            return response;
        }
    }
    let pg = match state.db().map(|db| db.web()) {
        None => {
            tracing::error!("网页进程没有接上 PostgreSQL（MAIN_PG_URL）");
            return plain_page(StatusCode::SERVICE_UNAVAILABLE, "服务器暂时不可用", "数据库没有接上，请联系管理员。");
        }
        Some(Ok(client)) => std::cell::RefCell::new(client),
        Some(Err(error)) => {
            tracing::error!("从网页连接池取连接失败：{error:#}");
            return plain_page(StatusCode::SERVICE_UNAVAILABLE, "服务器暂时不可用", "数据库暂时连不上，请稍后重试。");
        }
    };
    let outcome = crate::identity::pg::authenticate(&mut **pg.borrow_mut(), &state.config().gateway_secret, req.header(USER_HEADER), req.header(GATEWAY_SECRET_HEADER));
    let account = match outcome {
        Ok(AuthOutcome::Allowed(account)) => account,
        Ok(AuthOutcome::Unauthenticated) => {
            return plain_page(StatusCode::UNAUTHORIZED, "未经统一认证", "管理端只能经统一认证（Authelia）网关访问，请从门户登录。");
        }
        Ok(AuthOutcome::NoMapping(user)) => {
            return plain_page(
                StatusCode::FORBIDDEN,
                "还没有开通",
                &format!("账号 {} 已通过统一认证，但还没有开通主系统权限（或已停用）。请联系管理员在「身份映射」里开通。", escape(&user)),
            );
        }
        Err(error) => {
            tracing::error!("身份映射查询失败：{error:#}");
            return plain_page(StatusCode::SERVICE_UNAVAILABLE, "服务器暂时不可用", "请稍后重试。");
        }
    };
    let secure_cookie = use_secure_csrf(&req);
    let cookie_name = if secure_cookie { CSRF_COOKIE_HOST } else { CSRF_COOKIE_HTTP };
    let (csrf, new_csrf) = match req.cookie(cookie_name).filter(|c| c.len() >= 16) {
        Some(token) => (token, false),
        None => (random_hex(16), true),
    };
    if req.method == Method::POST {
        let given = req.f("csrf_token");
        if new_csrf || given.is_empty() || !crate::identity::constant_time_eq(given.as_bytes(), csrf.as_bytes()) {
            return plain_page(StatusCode::BAD_REQUEST, "页面已过期", "表单校验失败（CSRF），请刷新页面后重新提交。");
        }
    }
    let submitted = if req.method == Method::POST { req.form.clone() } else { Vec::new() };
    let ctx = Ctx { state, pg, account, path: req.path.clone(), csrf, new_csrf, submitted };
    let new_cookie = ctx.new_csrf.then(|| ctx.csrf.clone());
    let mut response = pages::route(ctx, &req);
    if let Some(token) = new_cookie {
        let cookie_header = if secure_cookie {
            format!("{CSRF_COOKIE_HOST}={token}; Path=/; HttpOnly; SameSite=Lax; Secure")
        } else {
            format!("{CSRF_COOKIE_HTTP}={token}; Path=/; HttpOnly; SameSite=Lax")
        };
        if let Ok(value) = HeaderValue::from_str(&cookie_header) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
    }
    response
}

/// 本次请求是否启用 `__Host-` 前缀 + `Secure` 的 CSRF Cookie（#31 第 4 条）：
///   - `MAIN_SECURE_COOKIES=1`：强制启用；
///   - `MAIN_SECURE_COOKIES=0`：强制关闭（仅排障/本地 HTTP）；
///   - 未设时：请求携带网关转发的 `X-Forwarded-Proto: https` 即自动启用，纯 HTTP 本地冒烟回落为普通 `ei_csrf`。
fn use_secure_csrf(req: &Req) -> bool {
    match std::env::var(MAIN_SECURE_COOKIES_ENV).ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => req
            .header("x-forwarded-proto")
            .is_some_and(|proto| proto.split(',').next().is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))),
    }
}

/// 最小 HTML 转义（不经模板的纯文本页用）。
pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// 应答体（测试用）。
pub async fn body_text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap_or_default();
    String::from_utf8_lossy(&bytes).to_string()
}

#[allow(dead_code)]
fn empty() -> Body {
    Body::empty()
}
