//! 上传耗时可测化·采集端埋点（#20 三期第 5 块，#17 余项；口径来自 #13 单线程瓶颈普查第 3 条「需现场实测上传时长定性」）。
//!
//! 在双端架构里的位置：采集端（外网）。
//!   【手机 ─提交（带照片）→ 采集端网页服务：本模块计时 → 本机库 upload_timings】
//!     ─后台心跳顺带捎上样本→ 摆渡 ─→ 主系统 upload_metrics 入库（按样本编号幂等）→ 管理端 /upload-stats 看分布
//!
//! 记什么（每次提交请求一条：点检提交 /f/{令牌}/submit——含铭牌照、故障照——与异常补充上报 /f/{令牌}/supplement）：
//!   - 请求体接收时长：从开始读请求体到读完（毫秒）。手机上行慢、照片大，这段就长；它就是普查公式里的「单次上传时长」；
//!   - 请求体字节数（取请求头声明的长度，没有时按收到的字段与文件累加）；
//!   - 并发占用：本次接收期间「同时在接收请求体的请求数」的峰值（含自身），进程内计数，不跨进程；
//!   - 请求种类、收妥结果（按应答判断，见 `outcome_of_status`）、开始时刻（UTC）。
//! 不记令牌、设备、签名、IP、UA 等任何能对上人或设备的信息（只要分布，不要明细归属）。
//!
//! 怎么接进网页服务（尽量不动提交处理本身的结构）：
//!   - 路由上挂一层中间件 `measure`：只认上面两种 POST，往请求里放一个「计时探针」，等处理函数给出应答后判断收妥结果并写库；
//!   - 提交处理里读请求体的那一句由 `read_form` 换成 `read_form_timed`（同参数同返回）：有探针就计时，没有就原样读。
//! 写样本失败只记日志，绝不影响操作者的提交结果（埋点不能变成新的故障点）。
//!
//! 送出与清理：后台进程发心跳时（worker::send_heartbeat）调 `attach_to_heartbeat` 把还没送出的样本捎进心跳包、
//! 投递成功后 `mark_shipped`；同一时机按保留期 `RETENTION_DAYS` 清掉过期样本。

use crate::CollectorConfig;
use crate::form::{FormData, FormError, UploadLimits, read_form};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use ei_core::contract::{HEARTBEAT_UPLOAD_TIMINGS_KEY, UploadTimingSample};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

/// 本块的本机库迁移（第 4 版，见 store::MIGRATIONS）；只追加，发布后不改写。
pub const SCHEMA: &str = "
CREATE TABLE upload_timings(              -- 提交请求的请求体接收样本（#20 三期，#17 余项；不含令牌与任何个人信息）
    sample_id TEXT PRIMARY KEY,           -- 样本编号（UUID），主系统按它幂等入库
    kind TEXT NOT NULL,                   -- submit 点检提交（含铭牌照/故障照）/ supplement 异常补充上报
    started_at TEXT NOT NULL,             -- 开始读请求体的时刻（UTC，RFC 3339 到毫秒，如 2026-12-12T01:02:03.456Z）
    receive_ms INTEGER NOT NULL,          -- 开始读请求体到读完的时长（毫秒）
    body_bytes INTEGER NOT NULL,          -- 请求体字节数
    concurrent INTEGER NOT NULL,          -- 本次接收期间同时在接收请求体的请求数峰值（含自身）
    outcome TEXT NOT NULL,                -- 收妥结果（见 ei_core::contract::UPLOAD_OUTCOMES）
    shipped_at TEXT                       -- 随心跳包送出的时刻（UTC）；为空 = 还没送出
);
CREATE INDEX idx_upload_timings_started ON upload_timings(started_at);
CREATE INDEX idx_upload_timings_unshipped ON upload_timings(shipped_at, started_at);
";

/// 本机样本保留期 14 天：样本随下一次心跳（默认 60 秒一次）就送去主系统，主系统那边是长期留存的正本；
/// 本机留两周只为摆渡长时间中断时不丢样本、也便于现场直接查本机库。过期的不论送没送出一律删。
pub const RETENTION_DAYS: i64 = 14;

/// 一个心跳包最多捎带的样本数：交班峰值约 0.5 条/秒 × 60 秒心跳 ≈ 30 条，500 条留足余量；
/// 摆渡中断恢复后积压的样本分几次心跳送完，单个心跳包控制在约 100 KB。
pub const MAX_SAMPLES_PER_HEARTBEAT: usize = 500;

/// 收妥判断时读 JSON 应答的上限：页面脚本模式的应答只有一两百字节，1 MB 足够。
const JSON_ANSWER_MAX_BYTES: usize = 1024 * 1024;

/// 样本时刻的统一文本格式（UTC、毫秒、Z 结尾）：格式统一，库里按文本比较先后就是按时间比较。
pub fn utc_text(moment: &DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

// ------------------------------------------------------------------ 并发占用计数

/// 「同时在接收请求体的请求数」计数器（进程内，一个网页服务进程一个）。
/// 当前值用原子计数（`current` 无锁可读）；每个在接收的请求另记自己接收期间见到的峰值，进出时在锁里一起更新。
#[derive(Default)]
pub struct ReceivingGauge {
    receiving: AtomicI64,
    peaks: Mutex<ActivePeaks>,
}

/// 正在接收的请求：编号 → 该请求接收期间见到的并发峰值。
#[derive(Default)]
struct ActivePeaks {
    next_id: u64,
    active: HashMap<u64, i64>,
}

impl ReceivingGauge {
    /// 此刻正在接收请求体的请求数。
    pub fn current(&self) -> i64 {
        self.receiving.load(Ordering::SeqCst)
    }

    fn peaks(&self) -> MutexGuard<'_, ActivePeaks> {
        // 计数只用于统计：某个持锁线程崩了也照样接着用，不让埋点牵连提交
        self.peaks.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 开始接收：计数 +1，并把新的并发数记进所有正在接收的请求的峰值里。
    fn enter(&self) -> u64 {
        let mut peaks = self.peaks();
        let now = self.receiving.fetch_add(1, Ordering::SeqCst) + 1;
        for peak in peaks.active.values_mut() {
            *peak = (*peak).max(now);
        }
        let id = peaks.next_id;
        peaks.next_id += 1;
        peaks.active.insert(id, now);
        id
    }

    /// 接收结束：计数 -1，返回本请求接收期间见到的并发峰值。
    fn leave(&self, id: u64) -> i64 {
        let mut peaks = self.peaks();
        self.receiving.fetch_sub(1, Ordering::SeqCst);
        peaks.active.remove(&id).unwrap_or(1)
    }
}

/// 进入接收状态的凭据：正常读完由 `finish` 退出；请求中途被取消（手机断线、连接关闭）时随 Drop 退出，计数不会漏减。
struct Entered<'a> {
    gauge: &'a ReceivingGauge,
    id: u64,
    left: bool,
}

impl Entered<'_> {
    fn finish(mut self) -> i64 {
        self.left = true;
        self.gauge.leave(self.id)
    }
}

impl Drop for Entered<'_> {
    fn drop(&mut self) {
        if !self.left {
            self.gauge.leave(self.id);
        }
    }
}

/// 一次请求体接收的计时结果。
#[derive(Debug, Clone)]
pub struct Reception {
    /// 开始读请求体的时刻（UTC）
    pub started_at: DateTime<Utc>,
    /// 开始读到读完的毫秒数
    pub receive_ms: i64,
    /// 接收期间同时在接收的请求数峰值（含自身）
    pub concurrent: i64,
}

/// 把「读请求体」这段工作包起来计时并计入并发占用。
pub async fn measure_reception<T>(gauge: &ReceivingGauge, reading: impl Future<Output = T>) -> (T, Reception) {
    let started_at = Utc::now();
    let clock = Instant::now();
    let entered = Entered { gauge, id: gauge.enter(), left: false };
    let output = reading.await;
    let concurrent = entered.finish();
    let receive_ms = i64::try_from(clock.elapsed().as_millis()).unwrap_or(i64::MAX);
    (output, Reception { started_at, receive_ms, concurrent })
}

// ------------------------------------------------------------------ 网页服务接入：中间件 + 读表单包装

/// 后台异步写埋点样本的最大并发写入数（#28④）：库忙时绝不拖慢操作者收据，也不无限堆积写线程。
const MAX_PENDING_TIMING_WRITES: usize = 16;

/// 中间件状态：本机库配置 + 并发计数器 + 后台异步写埋点限流信号量（随路由建一份，一个网页服务进程共用）。
#[derive(Clone)]
pub struct UploadTiming {
    config: CollectorConfig,
    gauge: Arc<ReceivingGauge>,
    writer_slots: Arc<tokio::sync::Semaphore>,
}

impl UploadTiming {
    /// 建中间件状态。
    pub fn new(config: CollectorConfig) -> UploadTiming {
        UploadTiming {
            config,
            gauge: Arc::new(ReceivingGauge::default()),
            writer_slots: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_TIMING_WRITES)),
        }
    }

    /// 并发计数器（测试与运维查看用）。
    pub fn gauge(&self) -> &Arc<ReceivingGauge> {
        &self.gauge
    }
}

/// 读完的计时结果 + 字节数。
#[derive(Debug, Clone)]
struct Reading {
    reception: Reception,
    body_bytes: i64,
}

/// 计时探针：中间件放进请求扩展里，`read_form_timed` 读完请求体后把结果填进来，中间件在应答出来后取走。
#[derive(Clone)]
struct ReceptionProbe {
    gauge: Arc<ReceivingGauge>,
    reading: Arc<Mutex<Option<Reading>>>,
}

impl ReceptionProbe {
    fn slot(&self) -> MutexGuard<'_, Option<Reading>> {
        self.reading.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 哪些请求要计时：只认两种带照片的提交 POST（/f/{令牌}/submit、/f/{令牌}/supplement），其余原样放行。
/// 是不是带照片的提交（超时与并发另有口径，见 web.rs）。
pub(crate) fn is_upload(method: &Method, path: &str) -> bool {
    upload_kind(method, path).is_some()
}

fn upload_kind(method: &Method, path: &str) -> Option<&'static str> {
    if method != Method::POST {
        return None;
    }
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segments.as_slice() {
        ["f", _, "submit"] => Some("submit"),
        ["f", _, "supplement"] => Some("supplement"),
        _ => None,
    }
}

/// 请求头声明的请求体字节数。
fn declared_length(headers: &HeaderMap) -> Option<i64> {
    headers.get(header::CONTENT_LENGTH)?.to_str().ok()?.trim().parse().ok()
}

/// 没有声明长度时的兜底：收到的字段与文件字节数之和（比真实请求体略小，少了 multipart 分隔符）。
fn form_bytes(form: &FormData) -> i64 {
    let fields: usize = form.fields.iter().map(|(name, value)| name.len() + value.len()).sum();
    let files: usize = form.files.iter().map(|(name, data)| name.len() + data.len()).sum();
    i64::try_from(fields + files).unwrap_or(i64::MAX)
}

/// 读请求体（与 form::read_form 同参数同返回）：请求带计时探针时计时并计入并发占用，否则原样读。
pub async fn read_form_timed(request: Request, limits: UploadLimits) -> Result<FormData, FormError> {
    let Some(probe) = request.extensions().get::<ReceptionProbe>().cloned() else {
        return read_form(request, limits).await;
    };
    let declared = declared_length(request.headers());
    let (result, reception) = measure_reception(&probe.gauge, read_form(request, limits)).await;
    let body_bytes = declared.or_else(|| result.as_ref().ok().map(form_bytes)).unwrap_or(0);
    *probe.slot() = Some(Reading { reception, body_bytes });
    result
}

/// 按应答状态码判断收妥结果（普通表单模式）。收妥口径同采集端（#2）：收下、落盘、入本机库才给收据（303 跳收据页）。
pub fn outcome_of_status(status: StatusCode) -> &'static str {
    match status.as_u16() {
        303 => "received",
        // 200 回到填表页 = 表没填完整等问题退回；409 = 本班已有人提交需确认、或这台设备眼下不能按常规提交
        200 | 409 => "returned",
        413 => "too_large",
        400 => "broken",
        429 => "rate_limited",
        500..=599 => "failed",
        // 404 二维码无效、410 二维码已作废，及其余 4xx
        _ => "refused",
    }
}

/// 判断收妥结果：页面脚本模式（JSON 应答，200）看应答里的 ok；其余按状态码。JSON 应答读出来判断后原样放回。
async fn classify(response: Response) -> (Response, &'static str) {
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if response.status() != StatusCode::OK || !is_json {
        let outcome = outcome_of_status(response.status());
        return (response, outcome);
    }
    let (parts, body) = response.into_parts();
    match axum::body::to_bytes(body, JSON_ANSWER_MAX_BYTES).await {
        Ok(bytes) => {
            let ok = serde_json::from_slice::<serde_json::Value>(&bytes).ok().and_then(|v| v.get("ok").and_then(|ok| ok.as_bool()));
            (Response::from_parts(parts, Body::from(bytes)), if ok == Some(true) { "received" } else { "returned" })
        }
        Err(error) => {
            // 采集端自己生成的 JSON 应答不会读不出来；真读不出来也只影响这条样本，应答照常放行（内容已丢，按失败记）
            tracing::warn!("[采集端] 上传耗时埋点读应答失败：{error}");
            (Response::from_parts(parts, Body::empty()), "failed")
        }
    }
}

/// 中间件：给两种提交请求挂计时探针，应答出来后判断收妥结果、后台异步写一条样本（#28④：绝不阻塞操作者收据返回）。
/// 写样本失败或积压满时只记日志/丢弃该条统计样本，不影响应答。
pub async fn measure(State(timing): State<UploadTiming>, mut request: Request, next: Next) -> Response {
    let Some(kind) = upload_kind(request.method(), request.uri().path()) else {
        return next.run(request).await;
    };
    let probe = ReceptionProbe { gauge: timing.gauge.clone(), reading: Arc::new(Mutex::new(None)) };
    request.extensions_mut().insert(probe.clone());
    let response = next.run(request).await;
    let Some(reading) = probe.slot().take() else {
        return response; // 无效令牌在读请求体前已拒收（#26），或未读请求体：没有可记的
    };
    let (response, outcome) = classify(response).await;
    let sample = UploadTimingSample {
        sample_id: uuid::Uuid::new_v4().to_string(),
        kind: kind.into(),
        started_at: utc_text(&reading.reception.started_at),
        receive_ms: reading.reception.receive_ms,
        body_bytes: reading.body_bytes,
        concurrent: reading.reception.concurrent,
        outcome: outcome.into(),
    };
    // #28④：异步投递到阻塞线程池写库，立刻把收据交还操作者，避免 SQLite 忙时拖慢收妥回执
    if let Ok(permit) = timing.writer_slots.clone().try_acquire_owned() {
        let config = timing.config.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            match config.connect().and_then(|conn| insert_sample(&conn, &sample)) {
                Ok(()) => {}
                Err(error) => tracing::warn!("[采集端] 上传耗时样本没存住（不影响提交）：{error:#}"),
            }
        });
    } else {
        tracing::debug!("[采集端] 上传耗时埋点写入队列满，跳过本条样本以保护提交回执");
    }
    response
}

// ------------------------------------------------------------------ 本机库：写入、清理、随心跳送出

/// 写一条样本。
pub fn insert_sample(connection: &Connection, sample: &UploadTimingSample) -> anyhow::Result<()> {
    connection.execute(
        "INSERT INTO upload_timings(sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome) VALUES (?,?,?,?,?,?,?)",
        params![sample.sample_id, sample.kind, sample.started_at, sample.receive_ms, sample.body_bytes, sample.concurrent, sample.outcome],
    )?;
    Ok(())
}

/// 清掉开始时刻早于「now − 保留期」的样本（不论送没送出），返回删除条数。
pub fn purge_expired(connection: &Connection, now: &DateTime<Utc>) -> rusqlite::Result<usize> {
    let cutoff = utc_text(&(*now - Duration::days(RETENTION_DAYS)));
    connection.execute("DELETE FROM upload_timings WHERE started_at < ?", [cutoff])
}

/// 还没送出的样本（按开始时刻从早到晚，最多 limit 条）。
pub fn unshipped(connection: &Connection, limit: usize) -> rusqlite::Result<Vec<UploadTimingSample>> {
    let mut statement = connection.prepare(
        "SELECT sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome FROM upload_timings \
         WHERE shipped_at IS NULL ORDER BY started_at, sample_id LIMIT ?",
    )?;
    let rows = statement.query_map([i64::try_from(limit).unwrap_or(i64::MAX)], |row| {
        Ok(UploadTimingSample {
            sample_id: row.get(0)?,
            kind: row.get(1)?,
            started_at: row.get(2)?,
            receive_ms: row.get(3)?,
            body_bytes: row.get(4)?,
            concurrent: row.get(5)?,
            outcome: row.get(6)?,
        })
    })?;
    rows.collect()
}

/// 发心跳前调用：先按保留期清理，再把还没送出的样本（最多 `MAX_SAMPLES_PER_HEARTBEAT` 条）捎进心跳 payload 的
/// `upload_timings` 键，返回捎上的样本编号（心跳投递成功后交给 `mark_shipped`）。
/// 任何出错只记日志、返回空：心跳本身（链路判断、水位线）绝不能因为埋点出错而发不出去。
pub fn attach_to_heartbeat(connection: &Connection, payload: &mut serde_json::Value, now: &DateTime<Utc>) -> Vec<String> {
    if let Err(error) = purge_expired(connection, now) {
        tracing::warn!("[采集端后台] 清理过期上传耗时样本出错：{error}");
    }
    let samples = match unshipped(connection, MAX_SAMPLES_PER_HEARTBEAT) {
        Ok(samples) => samples,
        Err(error) => {
            tracing::warn!("[采集端后台] 读上传耗时样本出错（本次心跳不捎带）：{error}");
            return Vec::new();
        }
    };
    let (Some(object), false) = (payload.as_object_mut(), samples.is_empty()) else {
        return Vec::new();
    };
    let ids = samples.iter().map(|s| s.sample_id.clone()).collect();
    match serde_json::to_value(&samples) {
        Ok(list) => {
            object.insert(HEARTBEAT_UPLOAD_TIMINGS_KEY.into(), list);
            ids
        }
        Err(error) => {
            tracing::warn!("[采集端后台] 上传耗时样本序列化出错（本次心跳不捎带）：{error}");
            Vec::new()
        }
    }
}

/// 心跳包已投进摆渡发件箱：把捎上的样本在单个 `BEGIN IMMEDIATE` 写事务里批量标为已送出（#34①：在 synchronous=FULL 下
/// 把最多 500 次逐条 fsync 合并为 1 次，减少与交班提交的写锁竞争；主系统按样本编号幂等，万一失败下次心跳会重送）。
pub fn mark_shipped(connection: &mut Connection, sample_ids: &[String], now: &DateTime<Utc>) {
    if sample_ids.is_empty() {
        return;
    }
    let shipped_at = utc_text(now);
    let result = ei_core::db::write_tx(connection, |tx| -> rusqlite::Result<()> {
        let mut stmt = tx.prepare_cached("UPDATE upload_timings SET shipped_at=? WHERE sample_id=?")?;
        for id in sample_ids {
            stmt.execute(params![shipped_at, id])?;
        }
        Ok(())
    });
    if let Err(error) = result {
        tracing::warn!("[采集端后台] 标记上传耗时样本已送出出错（下次心跳会重送，主系统幂等）：{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::post;
    use chrono::TimeZone;
    use ei_core::contract::check_upload_timing_whitelist;
    use tower::ServiceExt;

    fn config(dir: &tempfile::TempDir) -> CollectorConfig {
        let config = CollectorConfig {
            data_dir: dir.path().join("data"),
            ferry_outbox: dir.path().join("outbox"),
            config_inbox: dir.path().join("config-inbox"),
            passphrase: "test-pass".into(),
            bind: "127.0.0.1:0".into(),
        };
        config.initialize().expect("建库");
        config
    }

    fn sample(id: &str, started_at: &str) -> UploadTimingSample {
        UploadTimingSample {
            sample_id: id.into(),
            kind: "submit".into(),
            started_at: started_at.into(),
            receive_ms: 1200,
            body_bytes: 3_800_000,
            concurrent: 2,
            outcome: "received".into(),
        }
    }

    fn count(connection: &Connection) -> i64 {
        connection.query_row("SELECT COUNT(*) FROM upload_timings", [], |row| row.get(0)).expect("计数")
    }

    fn multipart(boundary: &str, photo_bytes: usize) -> Vec<u8> {
        let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"signer\"\r\n\r\n张三\r\n").into_bytes();
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"plate_file\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(std::iter::repeat_n(0xFFu8, photo_bytes));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        body
    }

    fn upload_request(path: &str, body: Vec<u8>) -> axum::http::Request<Body> {
        let boundary = "XyZboundary";
        axum::http::Request::builder()
            .method("POST")
            .uri(path)
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
            .header(header::CONTENT_LENGTH, body.len())
            .body(Body::from(body))
            .expect("请求")
    }

    /// 只读请求体、按指定状态码应答的最小路由（隔离掉提交处理本身，专测埋点层）。
    fn probe_router(timing: UploadTiming, status: StatusCode) -> Router {
        let limits = UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 4 * 1024 * 1024 };
        let handler = move |request: Request| async move {
            let _ = read_form_timed(request, limits).await;
            Response::builder().status(status).body(Body::empty()).expect("应答")
        };
        Router::new()
            .route("/f/{token}/submit", post(handler))
            .route("/f/{token}/supplement", post(handler))
            .route("/f/{token}/exception", post(handler))
            .layer(axum::middleware::from_fn_with_state(timing, measure))
    }

    #[tokio::test]
    async fn 并发接收时每个请求都记到同时在接收的峰值_结束后计数归零() {
        const SIMULTANEOUS: usize = 5;
        let gauge = Arc::new(ReceivingGauge::default());
        let barrier = Arc::new(tokio::sync::Barrier::new(SIMULTANEOUS));
        let mut tasks = Vec::new();
        for _ in 0..SIMULTANEOUS {
            let (gauge, barrier) = (gauge.clone(), barrier.clone());
            // 每个请求都要等到 5 个全进入接收状态才读完：模拟交班时 5 部手机同时在上传
            tasks.push(tokio::spawn(async move { measure_reception(&gauge, barrier.wait()).await.1 }));
        }
        for task in tasks {
            assert_eq!(task.await.expect("任务").concurrent, SIMULTANEOUS as i64);
        }
        assert_eq!(gauge.current(), 0, "全部读完后计数归零");
    }

    #[tokio::test]
    async fn 先后重叠的请求各记各的峰值_中途取消的请求计数不漏减() {
        let gauge = ReceivingGauge::default();
        let (release_a, wait_a) = tokio::sync::oneshot::channel::<()>();
        let long = measure_reception(&gauge, async {
            let _ = wait_a.await;
        });
        tokio::pin!(long);
        // A 先进入接收；B 在 A 接收期间进出一次 → 两者峰值都是 2
        assert!(futures_poll_once(long.as_mut()).await.is_none());
        assert_eq!(gauge.current(), 1);
        let (_, short) = measure_reception(&gauge, async {}).await;
        assert_eq!(short.concurrent, 2);
        release_a.send(()).expect("放行 A");
        let (_, first) = long.await;
        assert_eq!(first.concurrent, 2);
        // C 单独来：峰值 1
        assert_eq!(measure_reception(&gauge, async {}).await.1.concurrent, 1);
        // D 读到一半被取消（手机断线）：计数照样减回去
        let stuck = tokio::time::timeout(std::time::Duration::from_millis(20), measure_reception(&gauge, std::future::pending::<()>())).await;
        assert!(stuck.is_err());
        assert_eq!(gauge.current(), 0);
    }

    /// 把 future 推进一次（没完成返回 None），用来让它停在「接收中」。
    async fn futures_poll_once<F: Future + Unpin>(future: F) -> Option<F::Output> {
        let mut future = future;
        std::future::poll_fn(|cx| std::task::Poll::Ready(match std::pin::Pin::new(&mut future).poll(cx) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }))
        .await
    }

    #[tokio::test]
    async fn 中间层只给两种提交计时_记下时长字节并发与收妥结果() {
        let dir = tempfile::tempdir().expect("临时目录");
        let config = config(&dir);
        let timing = UploadTiming::new(config.clone());
        let body = multipart("XyZboundary", 200_000);
        let length = body.len() as i64;
        let response = probe_router(timing.clone(), StatusCode::SEE_OTHER).oneshot(upload_request("/f/tok/submit", body.clone())).await.expect("应答");
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        probe_router(timing.clone(), StatusCode::OK).oneshot(upload_request("/f/tok/supplement", body.clone())).await.expect("应答");
        // 免检申报不带照片，不在本次计时口径内
        probe_router(timing.clone(), StatusCode::OK).oneshot(upload_request("/f/tok/exception", body)).await.expect("应答");
        let connection = config.connect().expect("连库");
        // #28④：埋点落库改为后台异步，短轮询等待两条样本落盘后再断言
        let mut samples = Vec::new();
        for _ in 0..40 {
            samples = unshipped(&connection, 10).expect("样本");
            if samples.len() >= 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert_eq!(samples.len(), 2);
        let by_kind = |kind: &str| samples.iter().find(|s| s.kind == kind).expect("有样本").clone();
        let submit = by_kind("submit");
        assert_eq!((submit.outcome.as_str(), submit.body_bytes, submit.concurrent), ("received", length, 1));
        assert!(submit.receive_ms >= 0 && submit.started_at.ends_with('Z'), "开始时刻按 UTC 记");
        assert_eq!(by_kind("supplement").outcome, "returned");
        assert_eq!(timing.gauge().current(), 0);
        // 不记令牌：本机库这张表里根本没有令牌一类的列
        let columns: Vec<String> = connection
            .prepare("SELECT name FROM pragma_table_info('upload_timings')")
            .expect("列")
            .query_map([], |row| row.get(0))
            .expect("列")
            .collect::<Result<_, _>>()
            .expect("列");
        assert!(!columns.iter().any(|c| c.contains("token") || c.contains("device") || c.contains("signer")));
    }

    #[tokio::test]
    async fn 真实提交路由_无效令牌提前拒不读体_有效令牌记样本_页面脚本模式按应答ok判收妥() {
        let dir = tempfile::tempdir().expect("临时目录");
        let config = config(&dir);
        let state = crate::web::AppState::new(config.clone(), crate::system_clock()).expect("建状态");
        let app = crate::router(state);
        // #26 问题②：无效令牌在读请求体前即 404 拒收，不读一字节请求体，因此也不产生上传耗时样本
        let response = app.clone().oneshot(upload_request("/f/no-such-token/submit", multipart("XyZboundary", 1000))).await.expect("应答");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let samples = unshipped(&config.connect().expect("连库"), 10).expect("样本");
        assert_eq!(samples.len(), 0);
        // 写入一台有效设备后，读请求体阶段正常记入上传耗时样本
        let conn = config.connect().expect("连库");
        conn.execute(
            "INSERT INTO devices(device_id, code, name, division, team, template_id, qr_token_hash, shift_plan_names, status, status_since, status_until, recent_shifts_json, open_abnormal_json) \
             VALUES (1, 'EQ-01', '测试机', '一车间', '', NULL, ?1, '早、中、晚', '在用', '2026-12-01', '', '[]', '[]')",
            [ei_core::ferry_package::qr_token_digest("tok-valid")],
        )
        .expect("写设备");
        let response = app.clone().oneshot(upload_request("/f/tok-valid/submit", multipart("XyZboundary", 1000))).await.expect("应答");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        // #28④：埋点已改为后台异步落库（不阻塞回执），短轮询等待后台线程写完再断言
        let mut samples = Vec::new();
        for _ in 0..40 {
            samples = unshipped(&config.connect().expect("连库"), 10).expect("样本");
            if !samples.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        }
        assert_eq!(samples.len(), 1);
        assert_eq!((samples[0].kind.as_str(), samples[0].outcome.as_str()), ("submit", "returned"));
        // 页面脚本模式：200 + {"ok": true} 才算收妥，内容原样交回给页面
        let json_answer = |ok: bool| {
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::json!({"ok": ok}).to_string()))
                .expect("应答")
        };
        let (answer, outcome) = classify(json_answer(true)).await;
        assert_eq!(outcome, "received");
        let text = axum::body::to_bytes(answer.into_body(), usize::MAX).await.expect("应答体");
        assert_eq!(text.as_ref(), br#"{"ok":true}"#);
        assert_eq!(classify(json_answer(false)).await.1, "returned");
        for (status, outcome) in [(413, "too_large"), (400, "broken"), (429, "rate_limited"), (410, "refused"), (503, "failed"), (409, "returned")] {
            assert_eq!(outcome_of_status(StatusCode::from_u16(status).expect("状态码")), outcome);
        }
    }

    #[test]
    fn 按保留期清理_过期的不论送没送出都删() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut connection = config(&dir).connect().expect("连库");
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).single().expect("时刻");
        insert_sample(&connection, &sample("old-shipped", "2026-12-05T23:59:59.999Z")).expect("写");
        insert_sample(&connection, &sample("old-unshipped", "2026-12-01T08:00:00.000Z")).expect("写");
        insert_sample(&connection, &sample("keep", "2026-12-06T00:00:00.000Z")).expect("写");
        mark_shipped(&mut connection, &["old-shipped".into()], &now);
        assert_eq!(purge_expired(&connection, &now).expect("清理"), 2, "早于 14 天前的两条删掉");
        assert_eq!(count(&connection), 1);
    }

    #[test]
    fn 心跳捎带未送出样本_字段在白名单内_送出后不再重复捎带() {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut connection = config(&dir).connect().expect("连库");
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 0, 0, 0).single().expect("时刻");
        let mut empty = serde_json::json!({"sent_at": "x"});
        assert!(attach_to_heartbeat(&connection, &mut empty, &now).is_empty());
        assert!(empty.get(HEARTBEAT_UPLOAD_TIMINGS_KEY).is_none(), "没有样本时心跳与老版本一模一样");
        insert_sample(&connection, &sample("s-1", "2026-12-19T23:00:00.000Z")).expect("写");
        insert_sample(&connection, &sample("s-2", "2026-12-19T23:01:00.000Z")).expect("写");
        let mut payload = serde_json::json!({"sent_at": "x"});
        let ids = attach_to_heartbeat(&connection, &mut payload, &now);
        assert_eq!(ids, vec!["s-1".to_string(), "s-2".to_string()]);
        for entry in payload[HEARTBEAT_UPLOAD_TIMINGS_KEY].as_array().expect("样本数组") {
            check_upload_timing_whitelist(entry).expect("字段都在白名单内");
        }
        mark_shipped(&mut connection, &ids, &now);
        let mut again = serde_json::json!({});
        assert!(attach_to_heartbeat(&connection, &mut again, &now).is_empty(), "已送出的不再捎带");
    }
}
