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
//! 另有页面开关 SiteOptions：网页内直拍（#9 第 4 条预留，默认关）与运维口令、滑块阈值，启动时从环境变量读一次。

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
use ei_core::task_queue;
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
/// 网页内直拍开关的环境变量名（#9 第 4 条预留，值为 1 才开）。
pub const IN_PAGE_CAMERA_ENV: &str = "COLLECTOR_IN_PAGE_CAMERA";

/// 页面与防滥用开关（启动时从环境变量读一次；测试直接构造）。
#[derive(Debug, Clone, Default)]
pub struct SiteOptions {
    /// 分级滑块阈值与代理层数
    pub guard: GuardSettings,
    /// 运维口令（空 = 运维页不开放）
    pub ops_key: String,
    /// 网页内直拍（默认关；开了照片没有 EXIF，证据等级最高到「中」）
    pub in_page_camera: bool,
}

impl SiteOptions {
    /// 从环境变量读。
    pub fn from_env() -> SiteOptions {
        SiteOptions {
            guard: GuardSettings::from_env(),
            ops_key: std::env::var(OPS_KEY_ENV).unwrap_or_default().trim().to_string(),
            in_page_camera: std::env::var(IN_PAGE_CAMERA_ENV).is_ok_and(|v| v.trim() == "1"),
        }
    }
}

// ------------------------------------------------------------------ 运维页

/// 运维页路由（合并进 web::router）。
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/ops/queue", get(queue_page))
        .route("/ops/queue.json", get(queue_json))
        .route("/ops/queue/{task_id}/retry", post(queue_retry))
        .route("/ops/guard", get(guard_page))
}

/// 口令比较：逐字节异或累计，耗时不随第几个字符不同而变（防按响应时间逐位猜口令）。
fn same_key(given: &str, expected: &str) -> bool {
    let (a, b) = (given.as_bytes(), expected.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// 运维口令核对：没配口令、或给的不对，一律当这页不存在（404，不暴露外网采集端的内部状态）。
fn ops_allowed(state: &AppState, given: Option<&String>) -> bool {
    let expected = &state.inner().options.ops_key;
    !expected.is_empty() && given.is_some_and(|key| same_key(key, expected))
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], "<p>没有这个页面。</p>").into_response()
}

fn html(state: &AppState, name: &str, context: serde_json::Value) -> Response {
    match pages::render(&state.inner().pages, name, context) {
        Ok(body) => (StatusCode::OK, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response(),
        Err(error) => server_error(error),
    }
}

fn server_error(error: anyhow::Error) -> Response {
    tracing::error!("[采集端运维页] 出错：{error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "服务器出错了，请稍后重试。").into_response()
}

async fn on_db<T: Send + 'static>(state: &AppState, work: impl FnOnce(&Connection) -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    let config = state.inner().config.clone();
    tokio::task::spawn_blocking(move || work(&config.connect()?)).await?
}

/// 打包队列状态页（#2 范围 1）：待处理、最老一条等待、失败列表与重试；顶部显示重试结果。
async fn queue_page(State(state): State<AppState>, Query(query): Query<HashMap<String, String>>) -> Response {
    if !ops_allowed(&state, query.get("key")) {
        return not_found();
    }
    match on_db(&state, |c| Ok(task_queue::stats(c)?)).await {
        Ok(stats) => html(&state, "ops_queue.html", json!({"stats": stats, "key": query.get("key"), "notice": query.get("notice")})),
        Err(error) => server_error(error),
    }
}

/// 打包队列状态（机读）。
async fn queue_json(State(state): State<AppState>, Query(query): Query<HashMap<String, String>>) -> Response {
    if !ops_allowed(&state, query.get("key")) {
        return not_found();
    }
    match on_db(&state, |c| Ok(task_queue::stats(c)?)).await {
        Ok(stats) => axum::Json(stats).into_response(),
        Err(error) => server_error(error),
    }
}

/// 失败任务重试：放回待处理，303 回队列页并在顶部说明结果（失败任务的数据与照片都还在本机）。
async fn queue_retry(State(state): State<AppState>, Path(task_id): Path<i64>, request: Request) -> Response {
    let form = match crate::form::read_form(request, state.inner().upload).await {
        Ok(form) => form,
        Err(_) => return not_found(),
    };
    let key = form.text("key", 200);
    if !ops_allowed(&state, Some(&key)) {
        return not_found();
    }
    let done = match on_db(&state, move |c| Ok(task_queue::retry_failed(c, task_id)?)).await {
        Ok(done) => done,
        Err(error) => return server_error(error),
    };
    let notice = if done { format!("任务 {task_id} 已放回待处理，后台进程会马上重试") } else { format!("任务 {task_id} 不是失败状态，无需重试") };
    let location = format!("/ops/queue?key={}&notice={}", percent_encode(&key), percent_encode(&notice));
    (StatusCode::SEE_OTHER, [(header::LOCATION, location)]).into_response()
}

/// 防滥用留痕页（#9 第 1 条）：现行阈值、近 24 小时各类事件次数、最近的留痕明细。
async fn guard_page(State(state): State<AppState>, Query(query): Query<HashMap<String, String>>) -> Response {
    if !ops_allowed(&state, query.get("key")) {
        return not_found();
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

/// URL 查询参数的百分号编码（口令与中文提示放进跳转地址用）。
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
    /// 清掉的防滥用计数、留痕、题目、凭证与令牌限流计数行数
    pub guard_rows: usize,
}

/// 跑一轮例行清理。now 为服务器此刻（测试注入）；暂存目录的闲置判定按目录修改时间与 now 比。
pub fn run_housekeeping(config: &CollectorConfig, connection: &Connection, now: &FactoryTime) -> anyhow::Result<Housekeeping> {
    let mut report = Housekeeping { orphan_spools: clean_orphan_spools(config, connection, now)?, ..Housekeeping::default() };
    let cutoff = moment_text(&(*now - Duration::days(LOCAL_RETENTION_DAYS)));
    report.form_opens = connection.execute("DELETE FROM form_opens WHERE opened_at<?", [&cutoff])?;
    report.local_records = purge_old_local_records(config, connection, &cutoff)?;
    report.config_archives = prune_config_archives(config);
    report.guard_rows = guard::purge(connection, now)?;
    let token_cutoff = moment_text(&(*now - Duration::hours(TOKEN_HIT_RETENTION_HOURS)));
    report.guard_rows += connection.execute("DELETE FROM token_hits WHERE at<?", [token_cutoff])?;
    Ok(report)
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

/// 清掉 2 天前、且已封包送走的本机记录（点检提交、补充上报、免检申报）。暂存目录还在的（照片还没打包）一律不动。
fn purge_old_local_records(config: &CollectorConfig, connection: &Connection, cutoff: &str) -> anyhow::Result<usize> {
    let mut statement = connection.prepare("SELECT submission_uuid FROM records WHERE received_at<? AND packaged_at IS NOT NULL")?;
    let candidates: Vec<String> = statement.query_map([cutoff], |row| row.get(0))?.collect::<Result<_, _>>()?;
    let mut removed = 0;
    for uuid in candidates {
        if config.spool_dir().join(&uuid).is_dir() {
            continue;
        }
        removed += connection.execute("DELETE FROM records WHERE submission_uuid=?", params![uuid])?;
    }
    Ok(removed)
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
