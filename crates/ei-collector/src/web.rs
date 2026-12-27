//! 采集端页面与接口：扫码填表、收妥收据、修改凭证、补充上报、免检申报。
//!
//! 在双端架构里的位置：采集端（外网）的网页服务。请求线程只做「检查 → 照片落盘 → 记录 + 登记打包任务（同一事务）」，
//! 加密打包、投递摆渡由后台进程做（worker.rs，#2 收妥口径）。数据库与磁盘动作在阻塞线程池里跑，不占异步线程。
//!
//! 填表页上的规则：
//!   - 时刻一律按服务器时间（业务规格 第 2 条第①层、第 6 条），手机时间不参与；
//!   - 班次由操作者自选（Q7，项目方 2026-12-11 定版）：只许选当前班、迟交护栏内的上一班、提前护栏内的下一班；
//!     默认落到下一班时先弹二次确认；页面顶部显式展示完整归属标签；
//!   - 扫码打开表单时服务端记下打开时刻与当时可选的班次（form_opens），提交时据此校验；超过所选班次迟交护栏的
//!     不再算原班次，内容原样保留、请操作者按当前班次确认再交；
//!   - 同设备同班次以首次提交建记录；再提交先明确提醒「本班已由（姓名）于（时间）提交过」，勾选确认后按修改处理
//!     （生成新版本，不生成并列记录）；改单沿用本班首次提交的铭牌照、不要求重拍（业务规格 第 5 条）；
//!   - 「正常↔异常」类改动必须填原因，可注明实际发现时间（第 5 条）；
//!   - 两档改单（#9 第 2 条）：本班首次提交下发修改凭证（HttpOnly Cookie，库里只存摘要），只有持凭证的原终端能改；
//!     没有凭证的终端只能「追加异常补充上报」，不能覆盖原记录、不能把异常改成正常；
//!     提交已收妥而响应丢了的原终端：原页面带原提交编号重发时补发凭证；页面已刷新的，凭本机草稿里的同一个提交编号
//!     取回（工单 #79③，见 [`recover_edit`]）；
//!   - 「异常补充上报」是可开关模块（#21 第 2 条，默认关，开关在主系统、随配置包下发；#35 起按设备所属事业部各管各的）：
//!     本事业部关着时入口隐藏、直接访问或
//!     直接提交一律 403 并提示联系设备员；已收下的补充上报收据、本机记录照常可看；点检表里逐项选「异常」不受影响；
//!   - 故障快捷标签（#21 第 1 条）：主系统按事业部维护、随配置包下发；没维护过的事业部沿用 COLLECTOR_FAULT_TAGS 初始默认；
//!   - 限流（#9 第 1 条，令牌维度）：单令牌每小时收下条数与照片张数硬限额，超限当场明确提示（429）并留痕。

use crate::form::{AUTO_JUDGED_FIELD_PREFIX, FormData, FormError, MULTIPART_OVERHEAD_BYTES, UploadLimits, read_small_form};
use crate::guard;
use crate::in_flight::InFlightReceipt;
use crate::ledger::{Anchor, Hit, Ledger, event_once};
use crate::ops::SiteOptions;
use crate::pool::{Pool, Pooled};
use crate::store::{self, Device, Item, LocalRecord};
use crate::{Clock, CollectorConfig, pages};
use axum::{RequestExt, Router};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, Query, RawPathParams, Request, State};
use axum::middleware::Next;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{
    FactoryTime, Relation, Shift, ShiftChoice, classify_timing, late_submission_grace, moment_text, parse_moment,
    parse_shift_choice_value, selectable_shifts, shift_label, shift_times,
};
use ei_core::contract::{
    ConfigOpenItem, ConfigRecentShift, ExceptionRecord, Record, ResultEntry, SubmissionRecord, SupplementItem, SupplementRecord,
};
use ei_core::item_rules::{FillKind, Status, judge_status, range_text, value_out_of_range};
use ei_core::task_queue::{PRIORITY_NORMAL, enqueue};
use rand::RngCore;
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// 打包任务种类（后台进程「打包」车道独占，见 worker.rs）。
pub const TASK_PACKAGE_RECORDS: &str = "package_records";
/// 修改凭证 Cookie 名前缀：edit_<归属日期>_<班次>（#9 第 2 条）。
const EDIT_COOKIE_PREFIX: &str = "edit_";
/// 修改凭证随机字节数（16 字节 = 32 个十六进制字符，猜不中；库里只存 SHA-256 摘要）。
const EDIT_TOKEN_BYTES: usize = 16;
/// 修改凭证有效期：本班迟交护栏结束后本班已不能再改，凭证再留 1 小时即过期。
const EDIT_COOKIE_EXTRA_HOURS: i64 = 1;
/// 页面脚本上传时带这个请求头（值 async）：接口回 JSON，由页面原地显示结果；不带则按普通表单处理。
const SUBMIT_MODE_HEADER: &str = "x-submit-mode";
/// 每个异常项最多几张故障照（#12 第 6 条：1–3 张）。
const FAULT_PHOTO_SLOTS: usize = 3;
/// 免检申报原因（业务规格 第 8 条②）。
pub const EXCEPTION_REASONS: [&str; 4] = ["本班未开机", "停机维修", "操作者请假无人替", "其他"];
/// 闲置/封存/停运期间自动免检（业务规格 第 8 条①）：扫码不给常规填表，只给「临时试车点检」入口（#12 第 8 条）。
const EXEMPT_DEVICE_STATUSES: [&str; 3] = ["闲置", "封存", "停运"];
/// 故障备注上方的快捷标签的初始默认（#12 第 6 条，可用 COLLECTOR_FAULT_TAGS 配置，逗号分隔）。
/// #21 起只是初始默认：主系统「采集端设置」里维护过某事业部的标签后，以配置包为准（见 `fault_tags_for`）。
const DEFAULT_FAULT_TAGS: &str = "漏油,异响,松动,超温,缺件";
/// 签名、原因等文本字段的字数上限（防超长输入撑库）：签名 50 字、说明 300 字、实测值 50 字。
const SIGNER_MAX_CHARS: usize = 50;
const NOTE_MAX_CHARS: usize = 300;
const VALUE_MAX_CHARS: usize = 50;

mod hours;

/// 每小时硬限额的滑动窗口（#9 第 1 条）。
const HOURLY_WINDOW_MINUTES: i64 = 60;

/// 令牌维度的每小时硬限额（#9 第 1 条）。
#[derive(Debug, Clone, Copy)]
pub struct RateLimits {
    /// 单令牌每小时最多收下的记录条数：正常一台设备每班 1 条、加上改单与补报一小时也就 1–3 条，默认 12 留足余量
    pub records_per_hour: i64,
    /// 单令牌每小时最多收下的照片张数：正常一条 1 张铭牌照 + 少量故障照，默认 30
    pub photos_per_hour: i64,
}

impl RateLimits {
    /// 从环境变量读（COLLECTOR_TOKEN_SUBMITS_PER_HOUR、COLLECTOR_TOKEN_PHOTOS_PER_HOUR）。
    pub fn from_env() -> RateLimits {
        let read = |name: &str, default: i64| std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        RateLimits {
            records_per_hour: read("COLLECTOR_TOKEN_SUBMITS_PER_HOUR", 12),
            photos_per_hour: read("COLLECTOR_TOKEN_PHOTOS_PER_HOUR", 30),
        }
    }
}

/// 外网入口防护阈值（#26 问题②，环境变量可配）：小表单请求体上限、单请求超时、全局并发上限。
#[derive(Debug, Clone, Copy)]
pub struct IngressLimits {
    /// 不带照片的小表单路由请求体上限（默认 64 KB，COLLECTOR_SMALL_BODY_KB；滑块轨迹最多 2 万字，足够覆盖）
    pub small_body_bytes: usize,
    /// 单个 HTTP 请求处理超时（默认 120 秒，COLLECTOR_REQUEST_TIMEOUT_SECS；挡慢速占连接攻击）。
    /// 带照片的提交不按总时长掐（工单 #65 第 7 条，见 [`enforce_timeout`]），这个数只管「传完之后服务器处理多久」
    pub request_timeout: std::time::Duration,
    /// 带照片的提交总时长上限（默认 15 分钟，COLLECTOR_UPLOAD_MAX_SECS）：一直在传就不掐，到这个数才停
    pub upload_max: std::time::Duration,
    /// 同一张二维码最多几份带照片的提交同时在传（默认 8，COLLECTOR_MAX_UPLOADS_PER_DEVICE；工单 #89 ①）：一台设备一个班也就一两个人交，
    /// 8 份够用；超过的当场回「忙」，不让一张码占满全部上传名额
    pub max_uploads_per_device: usize,
    /// 全局最大并发请求数（默认 128，COLLECTOR_MAX_CONCURRENT_REQUESTS；满时立即 503，不排队撑爆内存）
    pub max_concurrent_requests: usize,
}

impl Default for IngressLimits {
    fn default() -> Self {
        IngressLimits {
            small_body_bytes: 64 * 1024,
            request_timeout: std::time::Duration::from_secs(120),
            upload_max: std::time::Duration::from_secs(900),
            max_uploads_per_device: 8,
            max_concurrent_requests: 128,
        }
    }
}

impl IngressLimits {
    /// 从环境变量读（COLLECTOR_SMALL_BODY_KB、COLLECTOR_REQUEST_TIMEOUT_SECS、COLLECTOR_UPLOAD_MAX_SECS、
    /// COLLECTOR_MAX_UPLOADS_PER_DEVICE、COLLECTOR_MAX_CONCURRENT_REQUESTS）。
    pub fn from_env() -> IngressLimits {
        let defaults = IngressLimits::default();
        let small_kb = std::env::var("COLLECTOR_SMALL_BODY_KB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 4)
            .unwrap_or(defaults.small_body_bytes / 1024);
        let timeout_secs = std::env::var("COLLECTOR_REQUEST_TIMEOUT_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|v| *v > 0.0)
            .unwrap_or(defaults.request_timeout.as_secs_f64());
        let upload_max = std::env::var("COLLECTOR_UPLOAD_MAX_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v >= 60)
            .map_or(defaults.upload_max, std::time::Duration::from_secs);
        let max_concurrent = std::env::var("COLLECTOR_MAX_CONCURRENT_REQUESTS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 1)
            .unwrap_or(defaults.max_concurrent_requests);
        let per_device = std::env::var("COLLECTOR_MAX_UPLOADS_PER_DEVICE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|v| *v >= 1)
            .unwrap_or(defaults.max_uploads_per_device);
        IngressLimits {
            max_uploads_per_device: per_device,
            small_body_bytes: small_kb.saturating_mul(1024),
            request_timeout: std::time::Duration::from_secs_f64(timeout_secs),
            upload_max,
            max_concurrent_requests: max_concurrent,
        }
    }
}

/// 网页服务的共享状态。
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

/// 共享状态内容。
pub struct Inner {
    /// 配置
    pub config: CollectorConfig,
    /// 本机库连接池
    pub pool: Arc<Pool>,
    /// 攒批写库的小账（防滥用计数与留痕、表单打开锚点）
    pub ledger: Arc<Ledger>,
    /// 出过的滑块题
    challenges: guard::Challenges,
    /// 模板环境
    pub pages: minijinja::Environment<'static>,
    /// 时钟
    pub clock: Clock,
    /// 上传上限
    pub upload: UploadLimits,
    /// 每小时限额
    pub rate: RateLimits,
    /// 故障快捷标签的初始默认（#21：主系统维护过的事业部以配置包为准）
    pub fault_tags: Vec<String>,
    /// 滑块阈值、运维口令、网页内直拍开关（#20 三期，见 ops.rs）
    pub options: SiteOptions,
    /// 外网入口防护阈值（#26 问题②：小表单上限、请求超时、全局并发上限）
    pub ingress: IngressLimits,
    /// 全局并发请求信号量（与 `ingress.max_concurrent_requests` 对应）
    concurrency: Arc<Semaphore>,
    /// 带照片的提交最多占用的并发名额（全局上限的四分之三，工单 #65）
    upload_slots: Arc<Semaphore>,
    /// 每张二维码正在上传的份数（工单 #89 ①）
    upload_share: Arc<crate::upload_share::UploadShare>,
    /// #31 第 4 条：当 trusted_proxy_hops=0 却收到带转发头的请求时，只记一次启动告警（防刷屏）
    warned_untrusted_proxy: std::sync::atomic::AtomicBool,
}

impl AppState {
    /// 建状态（建库/升级表结构、加载模板）。
    pub fn new(config: CollectorConfig, clock: Clock) -> anyhow::Result<AppState> {
        AppState::with_limits(config, clock, UploadLimits::from_env(), RateLimits::from_env())
    }

    /// 指定上限建状态（测试用小限额）；滑块阈值、运维口令等按环境变量。
    pub fn with_limits(config: CollectorConfig, clock: Clock, upload: UploadLimits, rate: RateLimits) -> anyhow::Result<AppState> {
        AppState::with_options(config, clock, upload, rate, SiteOptions::from_env())
    }

    /// 全部参数显式给出建状态（测试用：指定滑块阈值、运维口令）。
    pub fn with_options(config: CollectorConfig, clock: Clock, upload: UploadLimits, rate: RateLimits, options: SiteOptions) -> anyhow::Result<AppState> {
        AppState::with_ingress(config, clock, upload, rate, options, IngressLimits::from_env())
    }

    /// 指定外网入口防护阈值建状态（#26 测试用：注入小请求体上限、短超时、低并发上限）。
    pub fn with_ingress(
        config: CollectorConfig,
        clock: Clock,
        upload: UploadLimits,
        rate: RateLimits,
        options: SiteOptions,
        ingress: IngressLimits,
    ) -> anyhow::Result<AppState> {
        config.initialize()?;
        let fault_tags = std::env::var("COLLECTOR_FAULT_TAGS")
            .unwrap_or_else(|_| DEFAULT_FAULT_TAGS.into())
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        let concurrency = Arc::new(Semaphore::new(ingress.max_concurrent_requests.max(1)));
        let upload_slots = Arc::new(Semaphore::new((ingress.max_concurrent_requests * 3 / 4).max(1)));
        let pool = Arc::new(Pool::new(config.clone()));
        Ok(AppState(Arc::new(Inner {
            ledger: Arc::new(Ledger::new(pool.clone())),
            pool,
            challenges: guard::Challenges::default(),
            config,
            pages: pages::environment()?,
            clock,
            upload,
            rate,
            fault_tags,
            options,
            ingress,
            concurrency,
            upload_slots,
            upload_share: Arc::default(),
            warned_untrusted_proxy: std::sync::atomic::AtomicBool::new(false),
        })))
    }

    /// 共享状态内容（运维页等其它模块用）。
    pub fn inner(&self) -> &Inner {
        &self.0
    }

    /// 是否已触发「COLLECTOR_TRUSTED_PROXY_HOPS=0 却收到转发头」告警（#31 测试与自检用）。
    pub fn untrusted_proxy_header_seen(&self) -> bool {
        self.0.warned_untrusted_proxy.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// 路由清单（#26 问题②：带照片上传的大表单路由与不带照片的小表单路由分设请求体上限，外层挂全局并发与超时防护；
/// 最外层是响应压缩，工单 #71②）。
pub fn router(state: AppState) -> Router {
    // 带照片提交的路由请求体上限：整表上限再留 1 MB 给表单文字与分隔符
    let upload_body_limit = state.0.upload.max_form_bytes.saturating_add(MULTIPART_OVERHEAD_BYTES);
    let small_body_limit = state.0.ingress.small_body_bytes;
    let upload_routes = Router::new()
        .route("/f/{token}/submit", axum::routing::post(submit))
        .route("/f/{token}/supplement", axum::routing::post(supplement_submit))
        .layer(DefaultBodyLimit::max(upload_body_limit));
    let small_routes = Router::new()
        .route("/", get(index))
        .route("/healthz", get(healthz))
        .route("/f/{token}", get(fill_page))
        .route("/f/{token}/r/{uuid}", get(receipt))
        .route("/f/{token}/supplement", get(supplement_page))
        .route("/f/{token}/s/{uuid}", get(supplement_receipt))
        .route("/f/{token}/exception", get(exception_page).post(exception_submit))
        .route("/f/{token}/e/{uuid}", get(exception_receipt))
        .route("/f/{token}/hours", get(hours::page).post(hours::submit))
        .route("/f/{token}/h/{uuid}", get(hours::receipt))
        .route("/f/{token}/history", get(history_page))
        .route("/f/{token}/recover-edit", axum::routing::post(recover_edit))
        .route("/guard/slider/challenge", axum::routing::post(slider_challenge))
        .route("/guard/slider/verify", axum::routing::post(slider_verify))
        .merge(crate::ops::routes())
        .layer(DefaultBodyLimit::max(small_body_limit));
    Router::new()
        .merge(upload_routes)
        .merge(small_routes)
        // #20 上传耗时可测化：两种带照片的提交计时（只记时长/体积/并发/结果，见 upload_timing.rs）
        .layer(axum::middleware::from_fn_with_state(crate::upload_timing::UploadTiming::new(state.0.ledger.clone()), crate::upload_timing::measure))
        // #26 问题②：请求超时与全局并发上限，挡慢速占连接与突发洪峰
        .layer(axum::middleware::from_fn_with_state(state.clone(), enforce_timeout))
        .layer(axum::middleware::from_fn_with_state(state.clone(), limit_concurrency))
        .layer(axum::middleware::from_fn_with_state(state.clone(), stamp_client_ip))
        .layer(response_compression())
        .with_state(state)
}

/// 响应压缩（工单 #71②）：浏览器声明收 gzip（请求头 Accept-Encoding）时，网页与 JSON 响应压缩后再下发——
/// 11 个点检项的样例填表页约 70 KB，压缩后约 15 KB，每次扫码少传约 55 KB（数字见 tests/ticket71.rs 的 t71_2 用例）。
/// 压缩档位取 3（默认 6）：样例页只大 2%（约 0.3 KB），压缩省四成处理器时间——出一张填表页，一大半时间花在压缩上。
/// 用 tower-http 现成的压缩层，其余按默认规则：没声明收 gzip 的客户端照常拿未压缩内容；图片、不到 32 字节的小响应不压；
/// 压缩过的响应带 `Content-Encoding: gzip` 与 `Vary: Accept-Encoding`，其余响应头原样保留——
/// 表单页的 `Cache-Control: no-store`（#28⑥）、修改凭证等 Cookie 都不受影响。
///
/// 这一层只动响应、不碰请求：只读一眼请求头，请求体原样往里传，带照片提交的读取进展、超时判断与上传计时（工单 #65、#20）都不经它。
/// 它必须挂在最外层（[`router`] 里最后一个 `.layer`）：里层的上传计时中间件要读未压缩的 JSON 应答来判断收妥结果（upload_timing.rs）。
///
/// 被压缩的只有响应正文。修改凭证、滑块通过凭证、运维会话都是 HttpOnly Cookie，在响应头里、不在正文里，
/// 所以不存在「压缩后的长度泄露正文里的凭证」这类问题；以后若要往页面正文里放凭证类内容，先回来重新评估这一层。
fn response_compression() -> tower_http::compression::CompressionLayer {
    tower_http::compression::CompressionLayer::new().quality(tower_http::CompressionLevel::Precise(3))
}

/// 健康检查（工单 #65）：不只看进程在不在，还看收得下点检——本机库读得动、暂存目录在。后台进程每半分钟查一次、随心跳带进内网。
async fn healthz(State(state): State<AppState>) -> Response {
    let checked = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
        use anyhow::Context;
        let connection = state.0.pool.get().context("本机库打不开")?;
        let _: i64 = connection.query_row("SELECT COUNT(*) FROM config_state", [], |row| row.get(0)).context("本机库读不了")?;
        std::fs::create_dir_all(state.0.config.spool_dir()).context("照片暂存目录用不了")?;
        Ok(())
    })
    .await;
    match checked {
        Ok(Ok(())) => "ok".into_response(),
        Ok(Err(error)) => (StatusCode::SERVICE_UNAVAILABLE, format!("{error:#}")).into_response(),
        Err(_) => (StatusCode::SERVICE_UNAVAILABLE, "自检程序出错").into_response(),
    }
}

/// 全局并发请求上限中间件（#26 问题②）：超过上限立即回 503，不排队占内存。
async fn limit_concurrency(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let json_mode = request.headers().get(SUBMIT_MODE_HEADER).and_then(|v| v.to_str().ok()) == Some("async");
    let Ok(_permit) = state.0.concurrency.clone().try_acquire_owned() else {
        return busy_response(json_mode);
    };
    next.run(request).await
}

/// 带照片的提交多久没收到一个字节算断了（秒）。
const UPLOAD_IDLE_SECONDS: u64 = 60;
/// 平均速度下限（字节/秒）：传满一分钟后还低于它的停掉。1 KB/s 连一张压缩过的照片都要十几分钟，正常弱网不会这么慢，专挡一点点挤字节占连接的。
const UPLOAD_MIN_BYTES_PER_SECOND: f64 = 1024.0;
/// 看一眼上传进展的间隔。
const UPLOAD_CHECK: std::time::Duration = std::time::Duration::from_millis(50);

/// 请求超时中间件（#26 问题②）：卡住超过阈值即中止，回 408 并提示重试。
///
/// 带照片的提交（工单 #65 第 7 条）不按总时长掐——弱网下几张照片传两三分钟很正常，原来到 120 秒就断、重试又从头传，永远传不完。
/// 改成看有没有在传：一分钟没收到一个字节、平均速度低得不像在传照片、或总共超过 `upload_max` 才停；传完以后的处理仍按 `request_timeout`。
/// 慢速上传占得久了，所以带照片的提交最多用四分之三的并发名额，剩下的留给别人扫码开页面；同一张码另有上限（工单 #89 ①）。
async fn enforce_timeout(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let json_mode = request.headers().get(SUBMIT_MODE_HEADER).and_then(|v| v.to_str().ok()) == Some("async");
    if crate::upload_timing::is_upload(request.method(), request.uri().path()) {
        // 令牌按解码后的认：换个写法（%54 代替 T）还是同一张码
        let token = match request.extract_parts::<RawPathParams>().await {
            Ok(params) => params.iter().find(|(name, _)| *name == "token").map(|(_, value)| value.to_string()).unwrap_or_default(),
            Err(rejection) => return rejection.into_response(),
        };
        let Some(_seat) = state.0.upload_share.enter(&token, state.0.ingress.max_uploads_per_device) else {
            return refuse_busy(json_mode, "这台设备同时在提交的人太多，内容没有提交成功。请稍等几秒后重试。");
        };
        let Ok(_slot) = state.0.upload_slots.clone().try_acquire_owned() else {
            return busy_response(json_mode);
        };
        let progress = crate::form::UploadProgress::start();
        request.extensions_mut().insert(progress.clone());
        let limits = state.0.ingress;
        let idle = limits.request_timeout.min(std::time::Duration::from_secs(UPLOAD_IDLE_SECONDS));
        let running = next.run(request);
        tokio::pin!(running);
        loop {
            tokio::select! {
                response = &mut running => return response,
                () = tokio::time::sleep(UPLOAD_CHECK) => {
                    if let Some(message) = progress.verdict(idle, limits.upload_max, limits.request_timeout, UPLOAD_MIN_BYTES_PER_SECOND) {
                        return timeout_response(json_mode, message);
                    }
                }
            }
        }
    }
    match tokio::time::timeout(state.0.ingress.request_timeout, next.run(request)).await {
        Ok(response) => response,
        Err(_) => timeout_response(json_mode, "请求超时，内容没有提交成功。请检查网络后点「重试提交」。"),
    }
}

fn timeout_response(json_mode: bool, message: &str) -> Response {
    if json_mode {
        Answer::json(StatusCode::REQUEST_TIMEOUT, json!({"ok": false, "retry": true, "problem": message})).into_response()
    } else {
        (StatusCode::REQUEST_TIMEOUT, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], format!("<p>{message}</p>")).into_response()
    }
}

fn busy_response(json_mode: bool) -> Response {
    refuse_busy(json_mode, "当前提交人数过多，服务器忙，内容没有提交成功。请稍等几秒后重试。")
}

fn refuse_busy(json_mode: bool, message: &str) -> Response {
    if json_mode {
        Answer::json(StatusCode::SERVICE_UNAVAILABLE, json!({"ok": false, "retry": true, "problem": message})).into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], format!("<p>{message}</p>")).into_response()
    }
}

/// 内部请求头：中间件算好的手机出口 IP 放在这里交给各处理函数（外来的同名头先删掉，防伪造）。
pub(crate) const CLIENT_IP_HEADER: &str = "x-ei-client-ip";

/// 本次请求下发给浏览器的 Cookie（修改凭证、滑块通过凭证、运维会话）是否加 `Secure` 属性（#31 第 4 条）：
/// 显式开启 `COLLECTOR_SECURE_COOKIES=1`，或在配置了可信反向代理（`COLLECTOR_TRUSTED_PROXY_HOPS > 0`）且代理声明 `X-Forwarded-Proto: https` 时启用。
pub(crate) fn request_is_secure(state: &AppState, headers: &HeaderMap) -> bool {
    if state.0.options.secure_cookies {
        return true;
    }
    state.0.options.guard.trusted_proxy_hops > 0
        && headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|proto| proto.split(',').next().is_some_and(|p| p.trim().eq_ignore_ascii_case("https")))
}

/// 每个请求先算出手机的出口 IP（#9 第 1 条按 IP 计数，口径见 guard::client_ip）。
/// #31 第 4 条：若 COLLECTOR_TRUSTED_PROXY_HOPS=0 却收到带 X-Forwarded-For / Forwarded 的请求，打一次告警提醒运维检查代理层数。
async fn stamp_client_ip(State(state): State<AppState>, mut request: Request, next: Next) -> Response {
    let hops = state.0.options.guard.trusted_proxy_hops;
    if hops == 0
        && (request.headers().contains_key("x-forwarded-for") || request.headers().contains_key("forwarded"))
        && !state.0.warned_untrusted_proxy.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!(
            "[采集端] 收到携带 X-Forwarded-For / Forwarded 转发头的请求，但 COLLECTOR_TRUSTED_PROXY_HOPS=0：\
             防滥用按 IP 计数将忽略转发头并把反向代理当成全厂唯一 IP；若前端确有反向代理，请配置 \
             COLLECTOR_TRUSTED_PROXY_HOPS=<代理层数>（HTTPS 部署同时设 COLLECTOR_SECURE_COOKIES=1）。"
        );
    }
    let peer = request.extensions().get::<ConnectInfo<std::net::SocketAddr>>().map(|info| info.0);
    let ip = guard::client_ip(peer, request.headers(), hops);
    request.headers_mut().remove(CLIENT_IP_HEADER);
    if let Ok(value) = HeaderValue::from_str(&ip) {
        request.headers_mut().insert(CLIENT_IP_HEADER, value);
    }
    next.run(request).await
}

// ------------------------------------------------------------------ 应答

enum Reply {
    Html(StatusCode, String),
    Json(StatusCode, Value),
    Redirect(String),
}

/// 一次应答：内容 + 要设置的 Cookie + 是否禁止浏览器缓存（#28⑥ 防收据页按返回读到旧 submit_id）。
struct Answer {
    reply: Reply,
    cookies: Vec<String>,
    no_store: bool,
}

impl Answer {
    fn html(status: StatusCode, body: String) -> Answer {
        Answer { reply: Reply::Html(status, body), cookies: Vec::new(), no_store: false }
    }
    fn json(status: StatusCode, value: Value) -> Answer {
        Answer { reply: Reply::Json(status, value), cookies: Vec::new(), no_store: false }
    }
    /// 禁止浏览器/往返缓存存下表单页（#28⑥：避免从收据页按返回带着旧 submit_id 重交被当作重发丢弃）。
    fn no_store(mut self) -> Answer {
        self.no_store = true;
        self
    }
}

impl IntoResponse for Answer {
    fn into_response(self) -> Response {
        let mut response = match self.reply {
            Reply::Html(status, body) => (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response(),
            Reply::Json(status, value) => (status, axum::Json(value)).into_response(),
            // 普通表单提交成功：303 跳到收据页（刷新收据页不会重复提交）
            Reply::Redirect(url) => (StatusCode::SEE_OTHER, [(header::LOCATION, url)]).into_response(),
        };
        if self.no_store {
            response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        }
        for cookie in self.cookies {
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().append(header::SET_COOKIE, value);
            }
        }
        response
    }
}

fn server_error(error: anyhow::Error) -> Answer {
    tracing::error!("[采集端] 处理请求出错：{error:#}");
    Answer::html(StatusCode::INTERNAL_SERVER_ERROR, "<p>服务器出错了，请稍后重试。</p>".into())
}

/// 请求上下文：一次请求在阻塞线程里需要的全部输入。
#[derive(Clone)]
struct Ctx {
    state: AppState,
    token: String,
    /// 网址里令牌的摘要（#53：本机只按摘要查设备、记限流计数；请求进来先在事务外算好）
    token_hash: String,
    cookies: HashMap<String, String>,
    json_mode: bool,
    /// 手机出口 IP（中间件 stamp_client_ip 算好，防滥用计数用）
    client_ip: String,
    /// 下发修改凭证与滑块凭证 Cookie 时是否加 Secure（#31 第 4 条）
    secure_cookies: bool,
    query: HashMap<String, String>,
    now: FactoryTime,
}

impl Ctx {
    fn new(state: AppState, token: String, headers: &HeaderMap, query: HashMap<String, String>) -> Ctx {
        let cookies = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(';'))
            .filter_map(|pair| pair.trim().split_once('=').map(|(k, v)| (k.trim().to_string(), v.trim().to_string())))
            .collect();
        let json_mode = headers.get(SUBMIT_MODE_HEADER).and_then(|v| v.to_str().ok()) == Some("async");
        let client_ip = headers.get(CLIENT_IP_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        let secure_cookies = request_is_secure(&state, headers);
        let now = (state.0.clock)();
        let token_hash = ei_core::ferry_package::qr_token_digest(&token);
        Ctx { state, token, token_hash, cookies, json_mode, client_ip, secure_cookies, query, now }
    }

    fn config(&self) -> &CollectorConfig {
        &self.state.0.config
    }

    /// 借一条本机库连接。
    fn db(&self) -> anyhow::Result<Pooled> {
        self.state.0.pool.get()
    }

    /// 记一条防滥用留痕（攒批写库，#9 第 1 条）。
    fn log_event(&self, device_code: &str, kind: &'static str, detail: String) -> anyhow::Result<()> {
        self.state.0.ledger.event(event_once(&self.client_ip, &self.token, device_code, kind, detail, self.now))
    }

    /// 这次访问的一笔防滥用计数。
    fn hit(&self, kind: &'static str) -> Hit {
        Hit { client_ip: self.client_ip.clone(), token_hash: self.token_hash.clone(), kind, at: self.now }
    }

    /// 只记「打开」计数（不出表单、没有锚点的页面；工单 #71③）。
    fn count_open(&self) -> anyhow::Result<()> {
        self.state.0.ledger.opened(Some(self.hit(guard::HIT_OPEN)), None)
    }

    fn render(&self, status: StatusCode, name: &str, mut context: Value) -> Answer {
        // 微信内置浏览器引导改由页面脚本识别并按「本机记住 7 天」弹出（#12 第 13 条，见 guides.html），服务端不再判 UA
        if let Some(object) = context.as_object_mut() {
            object.insert("token".into(), json!(self.token));
            object.insert("in_page_camera".into(), json!(self.state.0.options.in_page_camera));
        }
        match pages::render(&self.state.0.pages, name, context) {
            Ok(body) => Answer::html(status, body),
            Err(error) => server_error(error),
        }
    }

    fn message(&self, status: StatusCode, title: &str, message: &str) -> Answer {
        self.render(status, "message.html", json!({"title": title, "message": message}))
    }

    /// 这台设备眼下不能按常规提交（未绑模板 / 免检状态，#12 第 8 条）：明确告知、不再重试。
    fn answer_final(&self, problem: &str) -> Answer {
        if self.json_mode {
            return Answer::json(StatusCode::CONFLICT, json!({"ok": false, "final": true, "problem": problem}));
        }
        self.message(StatusCode::CONFLICT, "这次内容没有提交", problem)
    }

    fn trial_requested(&self, form: Option<&FormData>) -> bool {
        // 「临时试车点检」：打开页面带 ?trial=1，提交时表单里带同名隐藏字段（#12 第 8 条）
        self.query.get("trial").map(String::as_str) == Some("1") || form.is_some_and(|f| f.checked("trial"))
    }

    /// 防滥用分级（#9 第 1 条）：浏览器带着有效的滑块通过凭证就不用过；否则按 guard 的分级规则判断，
    /// 要过的话留痕并返回触发原因，不用过返回 None。
    fn slider_gate(&self, connection: &Connection, for_submit: bool, device_code: &str) -> anyhow::Result<Option<String>> {
        let pass = self.cookies.get(guard::PASS_COOKIE).map(String::as_str);
        if guard::has_valid_pass(connection, &self.client_ip, pass, &self.now)? {
            return Ok(None);
        }
        let state = &self.state.0;
        let reason = guard::slider_reason(connection, &state.ledger, &state.options.guard, &self.client_ip, &self.token_hash, &self.now, for_submit)?;
        if let Some(reason) = &reason {
            self.log_event(device_code, guard::EVENT_SLIDER_REQUIRED, reason.clone())?;
        }
        Ok(reason)
    }

    /// 要先过滑块：页面脚本上传时回 JSON（页面弹出滑块，通过后自动重发这次提交，照片和内容都不用重填）；
    /// 打开页面（或无脚本的普通表单提交）时给一个只有滑块的页面，通过后回到 continue_url。
    fn slider_required(&self, continue_url: &str) -> Answer {
        let message = "这台手机（或同一网络出口）短时间内操作比较频繁，请先拖动滑块完成验证，通过后会自动继续。";
        if self.json_mode {
            return Answer::json(StatusCode::TOO_MANY_REQUESTS, json!({"ok": false, "slider": true, "problem": message}));
        }
        self.render(StatusCode::TOO_MANY_REQUESTS, "slider_page.html", json!({"message": message, "continue_url": continue_url}))
    }

    /// 本设备某页的地址，带上这次打开时的班次与试车参数（滑块通过后回原页用）；参数只留安全字符，防拼出别的地址。
    fn page_url(&self, suffix: &str) -> String {
        let safe = |v: &String| v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        let params: Vec<String> =
            ["shift", "trial"].iter().filter_map(|k| self.query.get(*k).filter(|v| safe(v)).map(|v| format!("{k}={v}"))).collect();
        let query = if params.is_empty() { String::new() } else { format!("?{}", params.join("&")) };
        format!("/f/{}{suffix}{query}", self.token)
    }
}

async fn blocking(work: impl FnOnce() -> anyhow::Result<Answer> + Send + 'static) -> Answer {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => server_error(error),
        Err(error) => server_error(anyhow::anyhow!("处理线程异常：{error}")),
    }
}

// ------------------------------------------------------------------ 设备查找

/// 按令牌找设备。找不到时：是已作废令牌的给明确提示（410），否则「二维码无效」（404）。
/// #6：旧标签扫码不许静默失败、不许跳到别的设备；回显设备编号与名称（标签上本就印着）。
fn find_device(ctx: &Ctx, connection: &Connection) -> anyhow::Result<Result<Device, Answer>> {
    if let Some(device) = store::device_by_token_hash(connection, &ctx.token_hash)? {
        return Ok(Ok(device));
    }
    if let Some(revoked) = store::revoked_token_by_hash(connection, &ctx.token_hash)? {
        let device_text = format!("{} {}", revoked.device_code, revoked.device_name).trim().to_string();
        let revoked_day: String = revoked.revoked_at.chars().take(10).collect();
        let (title, message) = if revoked.kind == "retired" {
            (
                "该设备已停用".to_string(),
                format!("设备 {device_text} 已于 {revoked_day} 停用（报废），不需要再点检，这次填写的内容没有提交。如设备实际仍在使用，请联系本事业部设备员。"),
            )
        } else {
            (
                "该标签已作废，请使用新标签".to_string(),
                format!("这张二维码标签（设备 {device_text}）已于 {revoked_day} 作废，扫它填写的内容不会被记录。请扫设备上新贴的标签；设备上还没有新标签的，请联系本事业部设备员补打。"),
            )
        };
        // 410 Gone：「这个地址曾经有效、现已作废」，与「从来没有这个码」的 404 区分开
        if ctx.json_mode {
            return Ok(Err(Answer::json(StatusCode::GONE, json!({"ok": false, "final": true, "problem": format!("{title}。{message}")}))));
        }
        return Ok(Err(ctx.message(StatusCode::GONE, &title, &message)));
    }
    // #9 第 1 条：扫到不存在的码记一笔（同一 IP 大量扫不存在的码 = 遍历猜令牌，之后要先过滑块）；作废的旧标签上面已回 410，不算。
    // 已经到阈值的来源不再逐笔记：提交这几个地址不经滑块，外网拿无效码反复打的就是这里
    let state = &ctx.state.0;
    if !guard::unknown_limit_reached(connection, &state.ledger, &state.options.guard, &ctx.client_ip, &ctx.now)? {
        state.ledger.opened(Some(ctx.hit(guard::HIT_UNKNOWN)), None)?;
    }
    Ok(Err(ctx.message(StatusCode::NOT_FOUND, "二维码无效", "没有找到这张二维码对应的设备。请确认扫的是设备上贴的点检二维码，或联系本事业部设备员。")))
}

// ------------------------------------------------------------------ 设备状态（配置包白名单③④⑤）

#[derive(Serialize, Clone)]
struct OpenItemView {
    item_id: i64,
    item_name: String,
    opened_text: String,
    duration_text: String,
}

#[derive(Serialize)]
struct DeviceState {
    status: String,
    status_since: String,
    status_until: String,
    exempt: bool,
    open_items: Vec<OpenItemView>,
    recent: Vec<Value>,
}

/// 本机当前状态：设备状态、未关闭异常项与持续时长（按此刻现算，不依赖配置包生成时刻）、最近班次收到情况。
fn device_state(device: &Device, now: &FactoryTime) -> DeviceState {
    let open: Vec<ConfigOpenItem> = serde_json::from_str(&device.open_abnormal_json).unwrap_or_default();
    let open_items = open
        .into_iter()
        .filter_map(|entry| {
            let opened = parse_moment(&entry.opened_at)?;
            let hours = ((*now - opened).num_seconds().max(0) as f64) / 3600.0;
            // 两天以内按小时说，更久按天说（现场读得快）
            let duration_text = if hours < 48.0 { format!("{hours:.0} 小时") } else { format!("{:.1} 天", hours / 24.0) };
            Some(OpenItemView {
                item_id: entry.item_id,
                item_name: entry.item_name,
                opened_text: opened.format("%m-%d %H:%M").to_string(),
                duration_text,
            })
        })
        .collect();
    let recent_entries: Vec<ConfigRecentShift> = serde_json::from_str(&device.recent_shifts_json).unwrap_or_default();
    let recent = recent_entries
        .into_iter()
        .filter_map(|entry| {
            let day = ei_core::calendar::parse_date(&entry.biz_date)?;
            let shift = Shift::from_key(&entry.shift_key)?;
            Some(json!({"label": shift_label(day, shift), "received_text": entry.received_text, "hint": entry.hint}))
        })
        .collect();
    let status = if device.status == "在用" { String::new() } else { device.status.clone() };
    DeviceState {
        exempt: EXEMPT_DEVICE_STATUSES.contains(&status.as_str()),
        status,
        status_since: device.status_since.clone(),
        status_until: device.status_until.clone(),
        open_items,
        recent,
    }
}

/// 把未关闭异常项对到本模板的点检项上（#12 第 1 条）：先按编号对，对不上按名称对。
fn open_by_item(items: &[Item], state: &DeviceState) -> HashMap<i64, OpenItemView> {
    let mut matched = HashMap::new();
    for item in items {
        let entry = state
            .open_items
            .iter()
            .find(|e| e.item_id == item.id)
            .or_else(|| state.open_items.iter().find(|e| e.item_name == item.name));
        if let Some(entry) = entry {
            matched.insert(item.id, entry.clone());
        }
    }
    matched
}

// ------------------------------------------------------------------ 表单值

#[derive(Serialize, Default, Clone, Debug)]
struct ItemValue {
    status: String,
    value: String,
    note: String,
    confirm_recovered: bool,
    misfiled: bool,
    abnormal: bool,
    /// 数值项的结论是系统按正常范围自动判的、不是操作者亲手选的（工单 #79②）。
    /// 填表页据此决定改数值时要不要跟着改结论：自动判的跟着改，操作者选的不动。
    auto_judged: bool,
}

#[derive(Serialize, Default, Clone, Debug)]
struct Values {
    signer: String,
    edit_reason: String,
    discovered_at: String,
    items: BTreeMap<i64, ItemValue>,
}

/// 收集填表页的表单值（出错回填用，已填内容原样保留）。
fn collect_values(form: &FormData, items: &[Item]) -> Values {
    let mut values = Values {
        signer: form.text("signer", SIGNER_MAX_CHARS),
        edit_reason: form.text("edit_reason", NOTE_MAX_CHARS),
        discovered_at: form.text("discovered_at", 40),
        items: BTreeMap::new(),
    };
    for item in items {
        let status = form.text(&format!("status_{}", item.id), 20);
        values.items.insert(
            item.id,
            ItemValue {
                // #12 第 2 条：没点选就是空（不再默认正常），提交时逐项列出哪几项没选
                status: if status == "normal" || status == "abnormal" { status } else { String::new() },
                value: form.text(&format!("value_{}", item.id), VALUE_MAX_CHARS),
                note: form.text(&format!("note_{}", item.id), NOTE_MAX_CHARS),
                confirm_recovered: form.checked(&format!("confirm_recovered_{}", item.id)),
                misfiled: form.checked(&format!("misfiled_{}", item.id)),
                abnormal: form.checked(&format!("abnormal_{}", item.id)),
                // 工单 #79②：页面带回的「结论是系统自动判的」标记，出错回填时原样带回页面
                auto_judged: form.checked(&format!("{AUTO_JUDGED_FIELD_PREFIX}{}", item.id)),
            },
        );
    }
    values
}

fn previous_statuses(record: Option<&LocalRecord>) -> HashMap<i64, String> {
    let Some(record) = record else { return HashMap::new() };
    let entries: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
    entries
        .into_iter()
        .filter_map(|e| Some((e.get("item_id")?.as_i64()?, e.get("status")?.as_str()?.to_string())))
        .collect()
}

// ------------------------------------------------------------------ 表单打开锚点与班次校验

/// 这张表单页是怎么出来的（工单 #71③）：决定记表单打开锚点时要不要顺带记一次防滥用「打开」计数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageOpening {
    /// 扫码（或点班次切换）打开页面：算一次「打开」（#9 第 1 条，同 IP 同设备打开次数是滑块分级的依据之一）
    Scanned,
    /// 提交没收下、带着提示重出页面：只换一个新锚点；提交不算「打开页面」，不记打开计数
    Redisplayed,
}

/// 服务端记下这次打开表单的时刻与当时可选的班次（Q7 锚点），返回打开编号。扫码打开的同时记一次防滥用「打开」计数。
///
/// 口径（工单 #71③）：
///   - 计数：一次打开记一条 `open`（时刻取服务器此刻、出口 IP、令牌摘要）；提交出错重出页面不记；
///   - 锚点：每出一张带表单的页面记一条（随机打开编号、设备、服务器此刻、此刻可选的班次）；
///   - 不出表单的页面（未绑模板 / 免检状态的兜底页、「确认给下一班填写」二次确认页）只记计数、不记锚点（[`Ctx::count_open`]）；
///     被滑块拦下、码不存在或已作废的，两样都不记。
///
/// 两样都攒批写库（ledger.rs）：打开页面不用任何凭证，不能一次打开就占一次写锁、刷一次盘。
fn record_form_open(ctx: &Ctx, device: &Device, choices: &[ShiftChoice], opening: PageOpening) -> anyhow::Result<String> {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let open_id = hex::encode(bytes);
    let values: Vec<String> = choices.iter().map(ShiftChoice::value).collect();
    let anchor = Anchor::new(open_id.clone(), device.device_id, &ctx.now, serde_json::to_string(&values)?);
    ctx.state.0.ledger.opened((opening == PageOpening::Scanned).then(|| ctx.hit(guard::HIT_OPEN)), Some(anchor))?;
    Ok(open_id)
}

/// 当前时刻下的「回落班次」：默认项落到下一班时回落到当前班（不替操作者选下一班）。
fn fallback_choice(now: &FactoryTime) -> ShiftChoice {
    let (choices, default) = selectable_shifts(now);
    if default.relation != Relation::Next {
        return default;
    }
    choices.into_iter().find(|c| c.relation == Relation::Current).unwrap_or(default)
}

/// 提交所选的班次不能用、内容被切回当前班次时的提示，分成两半（工单 #79①）：
/// 「原班次为什么不算了」对谁都一样；「接下来怎么办」要看切回的班次这台手机能不能填——能填的照旧保留内容、请操作者确认后再交；
/// 切回的班次已由别的手机提交而这台没有修改凭证的（#9 第 2 条），后半句换成「只有那部手机能修改」（见 [`switched_to_others_shift_problem`]）。
struct ShiftSwitched {
    /// 原班次为什么不算了（含「内容没有提交」）
    why: String,
    /// 这台手机可以填切回的班次时的后半句：内容已保留，确认后再提交
    keep_and_resubmit: String,
}

/// 校验提交所选的班次（Q7）。返回（所选班次, 表单打开时刻, 切回提示）；切回提示不为空时所选班次已换成当前默认班次。
/// 锚点是服务端记录的表单打开时刻：打开时可选的班次才算数（不由手机自报）；找不到打开记录按「此刻打开」处理。
fn resolve_chosen_shift(ctx: &Ctx, connection: &Connection, device: &Device, form: &FormData) -> anyhow::Result<(ShiftChoice, FactoryTime, Option<ShiftSwitched>)> {
    let (now, open_id) = (&ctx.now, form.text("open_id", 64));
    let opened: Option<(String, String)> = ctx.state.0.ledger.anchor(&open_id, device.device_id).or_else(|| {
        let sql = "SELECT opened_at, choices_json FROM form_opens WHERE open_id=? AND device_id=?";
        store::one(connection, sql, params![open_id, device.device_id], |row| Ok((row.get(0)?, row.get(1)?))).ok()
    });
    let (opened_at, allowed): (FactoryTime, Vec<String>) = match opened.and_then(|(at, choices)| Some((parse_moment(&at)?, choices))) {
        Some((at, choices)) => (at, serde_json::from_str(&choices).unwrap_or_default()),
        None => (*now, selectable_shifts(now).0.iter().map(ShiftChoice::value).collect()),
    };
    let fallback = fallback_choice(now);
    let picked = format!("{}.{}", form.text("biz_date", 20), form.text("shift_key", 20));
    let Some((day, shift)) = parse_shift_choice_value(&picked).filter(|_| allowed.contains(&picked)) else {
        let switched = ShiftSwitched { why: "所选班次不在可选范围，内容没有提交。".into(), keep_and_resubmit: "已按当前班次保留你填的内容，请确认班次后再提交。".into() };
        return Ok((fallback, opened_at, Some(switched)));
    };
    let chosen = ShiftChoice { day, shift, relation: Relation::Current };
    let guard_end = shift_times(day, shift).late_guard_ends_at;
    if *now > guard_end {
        // 业务规格 第 6、7 条 + Q7：超过本班迟交护栏的提交不再算原班次
        let hours = late_submission_grace().num_minutes() as f64 / 60.0;
        return Ok((
            fallback,
            opened_at,
            Some(ShiftSwitched {
                why: format!(
                    "{}已过班后 {} 小时迟交护栏（{}），不能再算原班次，刚才的内容没有提交。",
                    shift_label(day, shift),
                    ei_core::item_rules::show_number(hours),
                    guard_end.format("%m-%d %H:%M")
                ),
                keep_and_resubmit: format!("下面已按{}保留你填的内容，请确认无误、重新拍铭牌后再提交。", shift_label(fallback.day, fallback.shift)),
            }),
        ));
    }
    Ok((chosen, opened_at, None))
}

// ------------------------------------------------------------------ 修改凭证（#9 第 2 条）

fn edit_cookie_name(day: &str, shift_key: &str) -> String {
    format!("{EDIT_COOKIE_PREFIX}{day}_{shift_key}")
}

fn digest(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// 这次请求的浏览器是否持有本班的修改凭证。本班还没有记录、或记录没有凭证摘要的，不要求凭证。
fn holds_edit_token(ctx: &Ctx, record: Option<&LocalRecord>) -> bool {
    let Some(record) = record else { return true };
    let Some(hash) = &record.edit_token_hash else { return true };
    ctx.cookies
        .get(&edit_cookie_name(&record.biz_date, &record.shift_key))
        .is_some_and(|given| !given.is_empty() && digest(given) == *hash)
}

fn new_edit_token() -> String {
    let mut bytes = [0u8; EDIT_TOKEN_BYTES];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// 修改凭证 Cookie：HttpOnly（页面脚本读不到）、只随这台设备的填表地址发送、本班迟交护栏后 1 小时过期；
/// HTTPS 部署（COLLECTOR_SECURE_COOKIES=1 或可信代理 X-Forwarded-Proto: https）追加 Secure 属性（#31 第 4 条）。
fn edit_cookie(token: &str, day: NaiveDate, shift: Shift, value: &str, secure: bool) -> String {
    let expires = shift_times(day, shift).late_guard_ends_at + Duration::hours(EDIT_COOKIE_EXTRA_HOURS);
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{}={value}; Path=/f/{token}; Expires={}; HttpOnly; SameSite=Lax{secure_attr}",
        edit_cookie_name(&day.to_string(), shift.key()),
        expires.with_timezone(&chrono::Utc).format("%a, %d %b %Y %H:%M:%S GMT")
    )
}

/// 重发命中已收下的提交时补发修改凭证：第一次的响应（连同凭证 Cookie）可能丢在路上，能拿出同一个提交编号的
/// 只有当初那个页面，所以换一个新凭证给它、作废旧的（本班所有版本一起换），原终端不会因为弱网丢了修改权。
/// 原页面已经不在了（操作者刷新了、页面被系统关了）的，凭这台手机草稿里存着的同一个提交编号走 [`recover_edit`]（工单 #79③），
/// 换发用的也是这个函数。
/// 两次重发同时到时只有一次真换成：没换成的不发凭证，免得手机里刚拿到的有效凭证被一个库里没有的盖掉。
fn reissue_edit_token(ctx: &Ctx, connection: &Connection, record: &LocalRecord) -> anyhow::Result<Option<String>> {
    let Some(old_hash) = &record.edit_token_hash else { return Ok(None) };
    if holds_edit_token(ctx, Some(record)) {
        return Ok(None);
    }
    let value = new_edit_token();
    let changed = connection.execute(
        "UPDATE records SET edit_token_hash=? WHERE device_id=? AND biz_date=? AND shift_key=? AND edit_token_hash=?",
        params![digest(&value), record.device_id, record.biz_date, record.shift_key, old_hash],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    let (Some(day), Some(shift)) = (ei_core::calendar::parse_date(&record.biz_date), Shift::from_key(&record.shift_key)) else {
        return Ok(None);
    };
    Ok(Some(edit_cookie(&ctx.token, day, shift, &value, ctx.secure_cookies)))
}

// ------------------------------------------------------------------ 刷新后取回修改凭证（工单 #79③）

/// 凭它取回修改凭证的提交编号至少这么长：页面用 crypto.randomUUID（36 个字符，122 位随机）或 crypto.getRandomValues
/// 取 16 字节（32 个十六进制字符，128 位随机）生成的编号都够；两样都没有的老浏览器退回「时间戳 + Math.random」，
/// 那种编号不到 32 个字符、也不是密码学随机数，原页面重发照旧认（幂等，#2），但不拿它换凭证。
const RECOVERY_SUBMIT_ID_MIN_CHARS: usize = 32;

/// 没换到修改凭证时的应答：不论哪一种原因（编号没收过、是别的设备的、那一班已经锁定、不是点检提交、来源要先过滑块），
/// 一律是同一句、不带任何凭证——除了「这个编号换不到」不透露别的。
fn edit_not_recovered() -> Answer {
    Answer::json(StatusCode::OK, json!({"ok": false})).no_store()
}

/// 取回本班修改凭证（工单 #79③，项目方 2026-12-23 裁定；#9 第 2 条修改凭证两档的补充）。
///
/// 要解决的事：提交其实已经收妥、响应（连同修改凭证 Cookie）丢在路上，操作者看到「网络中断」后习惯性刷新——
/// 刷新是不带凭证的打开，服务器分不清它和「别的手机」，只给补充上报页；原页面没了，带着原提交编号重发补发凭证的那条路
/// （[`answer_resent_submission`]）也就走不了，这台手机既看不到收据也改不了单。
///
/// 做法：这台手机的草稿里存着它发出去的那个提交编号（scripts.html）。刷新后落到补充上报页，页面脚本拿这个编号来这里换：
/// 核对与「原页面重发」是同一套——按（二维码对应的设备, 提交编号）找本机已收妥的记录（[`store::record_by_client_submit_id`]），
/// 找到就按同一个 [`reissue_edit_token`] 换发本班凭证（旧的作废；已经拿着凭证的不换）。比重发那条路只多不少的限制：
///   - 只认点检提交（补充上报、免检申报的编号换不到）；
///   - 只限还能改的班次：那条记录的班次此刻仍在可选范围（当前班、迟交护栏内的上一班、已到提前护栏的下一班；
///     业务规格 第 5 条「本班结束后锁定」）。过了就当没有凭证，照旧只能补充上报或找设备员；
///   - 编号要够长（[`RECOVERY_SUBMIT_ID_MIN_CHARS`]）。
///
/// 为什么不会变成别的手机拿凭证的口子：
///   - 提交编号是页面在这台手机上随机生成的（122 位以上），只存在这台手机的浏览器里，随那一次提交的请求体上传；
///     不出现在任何页面、收据、地址或日志里，别的手机无从得知，也猜不出来；
///   - 只收 POST、编号在请求体里（地址里带的不认）：不会留在浏览器历史、代理与访问日志里；
///   - 换到的仍是 HttpOnly 的 Cookie（页面脚本读不到），应答里只有那次提交的收据地址与本班填表地址；
///   - 按来源的现有限额照常生效（#9 第 1 条）：来源要先过滑块的不给换；每次没换到，给这个来源在这台设备上记一次「打开」，
///     试到同一来源同一设备的打开阈值（默认 10 分钟 30 次）就得先过滑块，对的编号也不给，并在防滥用留痕页留一笔。
///
/// 不带脚本的浏览器不会来这里，照旧停在补充上报页（路径不变）。本接口不改任何记录内容，换到时只换凭证摘要（同重发补发）。
async fn recover_edit(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap, request: Request) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    // 无效或已作废的二维码先拒掉、不读请求体（同各提交路由，#26 问题②）
    let device = match resolve_device_before_body(&ctx).await {
        Ok(device) => device,
        Err(answer) => return answer,
    };
    let Ok(form) = read_small_form(request, ctx.state.0.ingress.small_body_bytes).await else {
        return edit_not_recovered();
    };
    blocking(move || recover_edit_logic(&ctx, &device, &form)).await
}

fn recover_edit_logic(ctx: &Ctx, device: &Device, form: &FormData) -> anyhow::Result<Answer> {
    let connection = ctx.db()?;
    // 来源要先过滑块的（含试错试到了阈值的）：不给换，留痕由 slider_gate 记
    if ctx.slider_gate(&connection, false, &device.code)?.is_some() {
        return Ok(edit_not_recovered());
    }
    let Some(record) = recoverable_submission(ctx, &connection, device, form)? else {
        // 没换到：记一次「打开」，让反复试编号的来源撞上现有的滑块阈值
        ctx.count_open()?;
        return Ok(edit_not_recovered());
    };
    let cookie = reissue_edit_token(ctx, &connection, &record)?;
    if cookie.is_some() {
        tracing::info!("[采集端] 设备 {} {} {}：刷新后的原手机凭提交编号取回了修改凭证", device.code, record.biz_date, record.shift_key);
    }
    let reply = Reply::Json(
        StatusCode::OK,
        json!({"ok": true,
               "receipt_url": format!("/f/{}/r/{}", ctx.token, record.submission_uuid),
               "edit_url": format!("/f/{}?shift={}.{}", ctx.token, record.biz_date, record.shift_key)}),
    );
    Ok(Answer { reply, cookies: cookie.into_iter().collect(), no_store: true })
}

/// 这个提交编号能换回修改凭证的那条记录：本设备已收妥的点检提交、带修改凭证、班次此刻仍可改；否则 None。
fn recoverable_submission(ctx: &Ctx, connection: &Connection, device: &Device, form: &FormData) -> anyhow::Result<Option<LocalRecord>> {
    let Some(submit_id) = valid_submit_id(form).filter(|id| id.len() >= RECOVERY_SUBMIT_ID_MIN_CHARS) else {
        return Ok(None);
    };
    // 与原页面重发同一个查法：提交编号只在本设备的记录里找，别的设备的编号、别的设备的二维码都对不上
    let Some(record) = store::record_by_client_submit_id(connection, device.device_id, &submit_id)? else {
        return Ok(None);
    };
    if record.record_kind != "submission" || record.edit_token_hash.is_none() {
        return Ok(None);
    }
    let still_open = selectable_shifts(&ctx.now).0.iter().any(|choice| choice.day.to_string() == record.biz_date && choice.shift.key() == record.shift_key);
    Ok(still_open.then_some(record))
}

// ------------------------------------------------------------------ 首页

async fn index(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, String::new(), &headers, HashMap::new());
    ctx.render(StatusCode::OK, "index.html", json!({}))
}

// ------------------------------------------------------------------ 填表页

async fn fill_page(State(state): State<AppState>, Path(token): Path<String>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, query);
    blocking(move || fill_page_logic(&ctx)).await.no_store()
}

/// 打开填表页。?shift=日期.班次 为操作者主动选的班次（不弹窗）；不带时用系统默认，默认落到下一班时先弹二次确认（Q7 补充⑤）。
fn fill_page_logic(ctx: &Ctx) -> anyhow::Result<Answer> {
    let connection = ctx.db()?;
    // #9 第 1 条：先过防滥用分级（在查设备之前：遍历猜令牌的脚本先撞上滑块，而不是先分辨出码的真假）
    if ctx.slider_gate(&connection, false, "")?.is_some() {
        return Ok(ctx.slider_required(&ctx.page_url("")));
    }
    let device = match find_device(ctx, &connection)? {
        Ok(device) => device,
        Err(answer) => return Ok(answer),
    };
    // 工单 #71③：到这里就算一次「打开」（#9 第 1 条）。出表单的页面，这笔计数与表单打开锚点一起记
    // （render_for_shift → record_form_open）；不出表单的两种页面（兜底页、下一班二次确认页）没有锚点，就地单独记这一笔。
    let items = store::template_items(&connection, &device)?;
    let trial = ctx.trial_requested(None);
    if let Some(answer) = fallback_page(ctx, &device, &items, trial) {
        ctx.count_open()?;
        return Ok(answer);
    }
    let (choices, default) = selectable_shifts(&ctx.now);
    if let Some(requested) = ctx.query.get("shift") {
        let found = parse_shift_choice_value(requested).and_then(|(d, s)| choices.iter().find(|c| c.day == d && c.shift == s).copied());
        return match found {
            Some(chosen) => render_for_shift(ctx, &connection, &device, &items, chosen, None, "", trial, StatusCode::OK),
            // 工单 #79①：地址里的班次已不在可选范围（留在浏览器里的旧地址很常见）时切回当前班次，
            // 切回之后同样过凭证判断（#9 第 2 条）——当前班次已由别的手机提交、这台没有修改凭证的只给补充上报页，
            // 不能直接出预填了别人签名与数值的改单表；「已切回当前班次」这句提示两种页面都当场显示。
            None => render_for_shift(
                ctx,
                &connection,
                &device,
                &items,
                fallback_choice(&ctx.now),
                None,
                "所选班次已不在可选范围（只能选当前班、迟交护栏内的上一班、提前护栏内的下一班），已切回当前班次，请重新确认",
                trial,
                StatusCode::OK,
            ),
        };
    }
    if default.relation == Relation::Next {
        // 二次确认页（Q7 补充⑤）只问「是不是给下一班填」，不读任何记录、不出表单，所以不必过凭证判断、也没有锚点可记；
        // 点了「是 / 不是」之后带 ?shift= 再进来，走上面的 render_for_shift（工单 #79① 逐个核对过）
        ctx.count_open()?;
        return Ok(render_confirm_next(ctx, &device, default, trial));
    }
    render_for_shift(ctx, &connection, &device, &items, default, None, "", trial, StatusCode::OK)
}

/// 扫码打开某个班次的页面：本班已有记录、而这台手机没有修改凭证，只给「追加异常补充上报」页（#9 第 2 条）；否则给填表页。
/// 两种页面都带表单：「打开」计数随表单打开锚点一起记（[`PageOpening::Scanned`]，工单 #71③）。
#[allow(clippy::too_many_arguments)]
fn render_for_shift(ctx: &Ctx, connection: &Connection, device: &Device, items: &[Item], chosen: ShiftChoice, values: Option<&Values>, problem: &str, trial: bool, status: StatusCode) -> anyhow::Result<Answer> {
    let previous = store::latest_submission(connection, device.device_id, chosen.day, chosen.shift)?;
    if previous.is_some() && !holds_edit_token(ctx, previous.as_ref()) {
        return render_supplement(ctx, connection, device, items, chosen, None, problem, PageOpening::Scanned, status);
    }
    render_fill(ctx, connection, device, items, chosen, previous, values, problem, PageOpening::Scanned, trial, status)
}

/// 本设备所属事业部的故障快捷标签（#21 第 1 条）：主系统「采集端设置」维护过就以配置包为准（可以是空清单 = 不显示），
/// 没维护过沿用环境变量 COLLECTOR_FAULT_TAGS 的初始默认。
fn fault_tags_for(ctx: &Ctx, connection: &Connection, device: &Device) -> rusqlite::Result<Vec<String>> {
    Ok(store::configured_fault_tags(connection, &device.division)?.unwrap_or_else(|| ctx.state.0.fault_tags.clone()))
}

/// 本班已提交、这次打开的浏览器没有修改凭证时的说法（#88 ①）。系统只知道「凭证不在这个浏览器里」，分不清是不是换了手机，
/// 所以把几种情形都说到，不再一口咬定是另一部手机——同一部手机换个浏览器、清过数据的人会以为系统弄错了。
pub(crate) const NO_EDIT_RIGHT_HINT: &str = "原记录只能在当时提交的那个手机浏览器里改，换了手机、换了浏览器或清过浏览器数据都改不了。";

/// 「异常补充上报」模块关闭时的统一说法（#21 第 2 条）。
const SUPPLEMENT_CLOSED_HINT: &str = "本厂暂未开通「异常补充上报」，请直接联系本事业部设备员（或原提交人）处理。";

/// 模块关闭时直接访问 / 直接提交补充上报：403 拦下并提示（#21 第 2 条）。JSON 模式带 final，页面脚本不再重试。
fn supplement_closed(ctx: &Ctx) -> Answer {
    if ctx.json_mode {
        return Answer::json(StatusCode::FORBIDDEN, json!({"ok": false, "final": true, "problem": SUPPLEMENT_CLOSED_HINT}));
    }
    ctx.message(StatusCode::FORBIDDEN, "补充上报未开通", SUPPLEMENT_CLOSED_HINT)
}

/// 设备兜底态（#12 第 8 条）：未绑模板只提示不出空表；闲置/封存/停运先看状态，只给临时试车点检入口。
fn fallback_page(ctx: &Ctx, device: &Device, items: &[Item], trial: bool) -> Option<Answer> {
    if items.is_empty() {
        return Some(ctx.render(StatusCode::OK, "fallback.html", json!({"kind": "no_template", "device": device})));
    }
    let state = device_state(device, &ctx.now);
    if state.exempt && !trial {
        return Some(ctx.render(StatusCode::OK, "fallback.html", json!({"kind": "exempt", "device": device, "state": state})));
    }
    None
}

fn choice_views(choices: &[ShiftChoice], chosen: &ShiftChoice) -> Vec<Value> {
    choices
        .iter()
        .map(|c| {
            let relation = match c.relation {
                Relation::Previous => "上一班",
                Relation::Current => "当前班",
                Relation::Next => "下一班",
            };
            json!({"value": c.value(), "relation": relation, "name": c.shift.name(), "span": c.shift.span_text(),
                   "on": c.day == chosen.day && c.shift == chosen.shift})
        })
        .collect()
}

#[derive(Serialize)]
struct ItemView {
    id: i64,
    seq: i64,
    name: String,
    standard: String,
    method: String,
    fill_kind: String,
    numeric: bool,
    text: bool,
    required: bool,
    safety_critical: bool,
    range_text: String,
    range_low: Option<f64>,
    range_high: Option<f64>,
    low_inclusive: u8,
    high_inclusive: u8,
    range_unit: String,
    quick: bool,
    why: String,
    open_entry: Option<OpenItemView>,
    /// 运行、维修时间：可以先空着，下班前再补（#68）
    later: bool,
    previous_abnormal: bool,
    previous_status: String,
    v: ItemValue,
}

#[derive(Serialize)]
struct GroupView {
    part: String,
    members: Vec<ItemView>,
    quick_count: usize,
}

/// 点检项按设备部位分组（#12 第 2 条）：组的先后按该部位第一次出现的序号；没写部位的归「其他」。
fn group_items(items: &[Item], values: &Values, open: &HashMap<i64, OpenItemView>, previous: &HashMap<i64, String>, fresh: bool, hours_later: bool) -> Vec<GroupView> {
    let mut groups: Vec<GroupView> = Vec::new();
    for item in items {
        let part = if item.part.trim().is_empty() { "其他".to_string() } else { item.part.trim().to_string() };
        let open_entry = open.get(&item.id).cloned();
        let mut v = values.items.get(&item.id).cloned().unwrap_or_default();
        // #12 第 1 条：有未关闭异常的项本班首次填写时预选「异常」
        if fresh && open_entry.is_some() && v.status.is_empty() {
            v.status = "abnormal".into();
        }
        let numeric = item.is_numeric();
        // 「本组全部正常」只覆盖打勾/文字项；数值项、关键安全项、有未关闭异常的项须逐项处理（#12 第 2 条）
        let quick = !(numeric || item.safety_critical || open_entry.is_some());
        let why = if numeric {
            "数值项"
        } else if item.safety_critical {
            "关键安全项"
        } else if open_entry.is_some() {
            "有未关闭异常"
        } else {
            ""
        };
        let view = ItemView {
            id: item.id,
            seq: item.seq,
            name: item.name.clone(),
            standard: item.standard.clone(),
            method: item.method.clone(),
            fill_kind: item.fill_kind.clone(),
            numeric,
            text: item.fill_kind == FillKind::Text.key(),
            required: item.required,
            safety_critical: item.safety_critical,
            range_text: range_text(item.rule().range.as_ref()),
            range_low: item.range_low,
            range_high: item.range_high,
            low_inclusive: u8::from(item.low_inclusive),
            high_inclusive: u8::from(item.high_inclusive),
            range_unit: item.range_unit.clone(),
            quick,
            why: why.into(),
            open_entry,
            later: hours_later && hours::is_hour_item(item),
            previous_abnormal: previous.get(&item.id).map(String::as_str) == Some("abnormal"),
            previous_status: previous.get(&item.id).cloned().unwrap_or_default(),
            v,
        };
        match groups.iter_mut().find(|g| g.part == part) {
            Some(group) => {
                group.quick_count += usize::from(view.quick);
                group.members.push(view);
            }
            None => groups.push(GroupView { part, quick_count: usize::from(view.quick), members: vec![view] }),
        }
    }
    groups
}

/// 渲染「确认给下一班填写」二次确认框（Q7 补充⑤）：只问一句、不出表单，所以不读记录、不记表单打开锚点。
fn render_confirm_next(ctx: &Ctx, device: &Device, next: ShiftChoice, trial: bool) -> Answer {
    let current = fallback_choice(&ctx.now);
    let trial_query = if trial { "&trial=1" } else { "" };
    ctx.render(
        StatusCode::OK,
        "fill.html",
        json!({"confirm_next": {"label": next.label(), "value": next.value(), "current_label": current.label(), "current_value": current.value()},
               "device": device, "trial_query": trial_query}),
    )
}

/// 渲染填表页。previous：本班最新一版（没交过为空）。opening：扫码打开的还是提交出错后重出的（决定记锚点时带不带「打开」计数，工单 #71③）。
#[allow(clippy::too_many_arguments)]
fn render_fill(
    ctx: &Ctx,
    connection: &Connection,
    device: &Device,
    items: &[Item],
    chosen: ShiftChoice,
    previous: Option<LocalRecord>,
    values: Option<&Values>,
    problem: &str,
    opening: PageOpening,
    trial: bool,
    status: StatusCode,
) -> anyhow::Result<Answer> {
    let (choices, _) = selectable_shifts(&ctx.now);
    let state = device_state(device, &ctx.now);
    let first = match &previous {
        Some(_) => store::first_submission(connection, device.device_id, chosen.day, chosen.shift)?,
        None => None,
    };
    let open = open_by_item(items, &state);
    let previous_status = previous_statuses(previous.as_ref());
    let fresh = values.is_none();
    // 改单：预填本班上一版的签名与逐项结论/实测值/说明，持凭证的原手机不用从头重填
    let mut prefilled = previous_values(previous.as_ref());
    if previous.is_some() {
        hours::overlay(connection, device, items, &chosen, &mut prefilled)?;
    }
    let values = values.unwrap_or(&prefilled);
    let hours_later = store::shift_work_hours(connection)?.is_some();
    let groups = group_items(items, values, &open, &previous_status, fresh && previous.is_none(), hours_later);
    let times = shift_times(chosen.day, chosen.shift);
    let timing = classify_timing(chosen.day, chosen.shift, &ctx.now);
    let open_id = record_form_open(ctx, device, &choices, opening)?;
    let grace_hours = late_submission_grace().num_minutes() as f64 / 60.0;
    let trial_query = if trial { "&trial=1" } else { "" };
    Ok(ctx.render(
        status,
        "fill.html",
        json!({
            "device": device, "state": state, "trial": trial, "trial_query": trial_query,
            "choices": choice_views(&choices, &chosen), "belong_label": chosen.label(),
            "biz_date": chosen.day.to_string(), "shift_key": chosen.shift.key(), "shift_value": chosen.value(),
            "now_text": ctx.now.format("%H:%M").to_string(), "timing_preview": timing.name(),
            "window_text": times.window_closes_at.format("%m-%d %H:%M").to_string(),
            "ends_text": times.ends_at.format("%m-%d %H:%M").to_string(),
            "grace_hours": ei_core::item_rules::show_number(grace_hours),
            "problem": problem,
            "previous": previous.as_ref().map(|p| json!({"version": p.version})),
            "first": first.as_ref().map(|f| json!({"signer": f.signer, "time": f.received().map(|t| t.format("%H:%M").to_string()).unwrap_or_default()})),
            "groups": groups, "values": values, "open_id": open_id,
            "hours": hours::hint(ctx, connection, device, items, chosen.day, chosen.shift)?,
            "fault_tags": fault_tags_for(ctx, connection, device)?, "fault_slots": [1, 2, 3],
            "photo_mb": ctx.state.0.upload.photo_mb(),
            // #12 第 12 条：零培训 3 步引导卡只在填表页可能弹出（本机无提交成功记录时，由页面脚本判断）
            "show_first_guide": true,
        }),
    ))
}

/// 本班上一版的填写内容（改单预填用）：签名与逐项结论、实测值、说明。
/// 工单 #79②：上一版的结论是系统自动判的，这个标记一并带回页面——首版把 0.5 错填成 0.7 被自动判了异常，
/// 改单时把数值改回范围内，结论要能跟着回到「正常」，不必操作者自己想起来点回去。
/// 标记取本机记录里的 auto_judged。
fn previous_values(record: Option<&LocalRecord>) -> Values {
    let Some(record) = record else { return Values::default() };
    let entries: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
    let text = |entry: &Value, key: &str| entry.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    Values {
        signer: record.signer.clone(),
        items: entries
            .iter()
            .filter_map(|entry| {
                let id = entry.get("item_id")?.as_i64()?;
                let auto_judged = entry.get("auto_judged").and_then(Value::as_bool).unwrap_or(false);
                Some((id, ItemValue { status: text(entry, "status"), value: text(entry, "value"), note: text(entry, "note"), auto_judged, ..ItemValue::default() }))
            })
            .collect(),
        ..Values::default()
    }
}

// ------------------------------------------------------------------ 提交

/// 在读取请求体之前先按路径里的令牌查设备（#26 问题②）：
/// 无效令牌（404）或已作废令牌（410）当场拒掉，不读一字节请求体，防止外网任意人拿大包占内存。
async fn resolve_device_before_body(ctx: &Ctx) -> Result<Device, Answer> {
    let check_ctx = ctx.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<Result<Device, Answer>> {
        let connection = check_ctx.db()?;
        find_device(&check_ctx, &connection)
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(server_error(error)),
        Err(error) => Err(server_error(anyhow::anyhow!("处理线程异常：{error}"))),
    }
}

async fn submit(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap, request: Request) -> Answer {
    let mut ctx = Ctx::new(state, token, &headers, HashMap::new());
    let device = match resolve_device_before_body(&ctx).await {
        Ok(device) => device,
        Err(answer) => return answer,
    };
    let mut form = match crate::upload_timing::read_form_timed(request, ctx.state.0.upload).await {
        Ok(form) => form,
        Err(error) => return rejected_form(ctx, error).await,
    };
    let in_flight = fix_received_time(&mut ctx);
    blocking(move || {
        let _in_flight = in_flight; // 处理完（入库或没收下）才放下在办登记（工单 #79④）
        submit_logic(&ctx, device, &mut form)
    })
    .await
}

/// 取定这次提交的收妥时刻，并登记「在办」。返回的登记要一直拿到这次提交处理完。
///   - #28⑦（业务规格 第 2 条①）：以请求体收完后的服务器时刻为收妥时刻，
///     消除慢上传期间发出的心跳水位线早于 received_at 的竞态窗口；
///   - 工单 #79④：取定之后到入库之前（检查、写照片、等写锁）这一段，库里还看不到这条记录，心跳靠在办登记知道
///     「有一笔收妥时刻已定的提交还没入库」，水位线不越过它。先后不能换：先按一个时刻建登记，再取收妥时刻
///     （收妥时刻不早于登记上的时刻，规则全文见 in_flight.rs）。
///
/// 建登记只是在数据目录下建一个空文件（不刷盘、不碰库），直接在这里做、不进线程池排队——
/// 排队等线程会把收妥时刻往后拖，高峰时正好违背 #28⑦。
fn fix_received_time(ctx: &mut Ctx) -> InFlightReceipt {
    let in_flight = InFlightReceipt::register(ctx.config(), &(ctx.state.0.clock)());
    ctx.now = (ctx.state.0.clock)();
    in_flight
}

/// 表单读不进来：整表超过大小上限的先留痕（#9 第 1 条，防滥用留痕页可查），再给明确提示。
async fn rejected_form(ctx: Ctx, error: FormError) -> Answer {
    if !matches!(error, FormError::TooLarge) {
        return form_error(&ctx, error);
    }
    blocking(move || {
        ctx.log_event("", guard::EVENT_OVERSIZE, format!("单次提交超过 {} MB", ctx.state.0.upload.form_mb()))?;
        Ok(form_error(&ctx, error))
    })
    .await
}

fn form_error(ctx: &Ctx, error: FormError) -> Answer {
    match error {
        FormError::TooLarge => {
            let message = format!("这次上传的照片总共超过了 {} MB 上限，内容没有提交。请少带几张故障照或改用「拍照」重拍后再提交。", ctx.state.0.upload.form_mb());
            if ctx.json_mode {
                return Answer::json(StatusCode::PAYLOAD_TOO_LARGE, json!({"ok": false, "problem": message}));
            }
            ctx.message(StatusCode::PAYLOAD_TOO_LARGE, "上传内容过大", &message)
        }
        FormError::Malformed(detail) => {
            tracing::warn!("[采集端] 表单无法解析：{detail}");
            ctx.message(StatusCode::BAD_REQUEST, "提交内容不完整", "提交内容在传输中不完整，内容没有提交，请重试。")
        }
    }
}

/// 表单检查不过的问题（表没填完整一类），带着提示回到填表页，已填内容原样保留。
struct FormProblem(String);

/// 收下的照片：（暂存文件名, 字节）。
type Photos = Vec<(String, Vec<u8>)>;

/// 提交的有效页面提交编号：只收字母数字与连字符，8–64 位（浏览器 crypto.randomUUID 生成的就是这种）。
fn valid_submit_id(form: &FormData) -> Option<String> {
    let id = form.text("submit_id", 80);
    (id.len() >= 8 && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then_some(id)
}

/// 收下一次提交：检查 → 限流 → 照片落盘 → 记录 + 登记打包任务（同一事务）→ 收据。
fn submit_logic(ctx: &Ctx, device: Device, form: &mut FormData) -> anyhow::Result<Answer> {
    let mut connection = ctx.db()?;
    let submit_id = valid_submit_id(form);
    let content_digest = form.content_digest();
    if let Some(id) = &submit_id {
        // 同一份提交的重发（第一次其实已收妥，只是响应在路上丢了）：直接给收据，不生成重复版本；
        // 改过内容再发的（#62①）不能回「提交成功」，补发修改凭证并请操作者确认按修改处理
        if let Some(already) = store::record_by_client_submit_id(&connection, device.device_id, id)? {
            return answer_resent_submission(ctx, &connection, &device, &already, form, &content_digest);
        }
    }
    let items = store::template_items(&connection, &device)?;
    let state = device_state(&device, &ctx.now);
    let trial = ctx.trial_requested(Some(form));
    // #12 第 8 条：没绑模板、或免检状态下不是临时试车的，不收（页面是在设备状态变更前打开的）
    if items.is_empty() {
        return Ok(ctx.answer_final(&format!("设备 {} 尚未配置点检模板，这次内容没有提交。请联系事业部设备员。", device.code)));
    }
    if state.exempt && !trial {
        return Ok(ctx.answer_final(&format!(
            "设备 {} 当前为「{}」状态（期间免检），常规点检已停用，这次内容没有提交。确需试车，请重新扫码后点「临时试车点检」。",
            device.code, state.status
        )));
    }
    let values = collect_values(form, &items);
    let (chosen, opened_at, switched) = resolve_chosen_shift(ctx, &connection, &device, form)?;
    if let Some(switched) = switched {
        // 工单 #79①：所选班次不能用、内容被切回当前班次——切回之后同样过凭证判断（#9 第 2 条）。
        // 当前班次已由别的手机提交、这台没有修改凭证的，不能回一张带「确认按修改处理」的改单表（照着交只会再吃一次 409），
        // 当场说明两件事并给补充上报页；其余情况照旧保留内容、请操作者确认班次后再交。
        let current = store::latest_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
        if !holds_edit_token(ctx, current.as_ref()) {
            let problem = switched_to_others_shift_problem(&connection, &device, chosen, &switched.why)?;
            return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::CONFLICT, trial, true);
        }
        let problem = format!("{}{}", switched.why, switched.keep_and_resubmit);
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::OK, trial, false);
    }
    let previous = store::latest_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
    if !holds_edit_token(ctx, previous.as_ref()) {
        // #9 第 2 条：本班已由别的手机提交，这台没有修改凭证，不能覆盖
        let first = store::first_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
        let (signer, time) = signer_and_time(first.as_ref());
        let problem = if store::abnormal_report_enabled(&connection, &device.division)? {
            format!(
                "本班已由 {signer} 于 {time} 提交过，这次内容没有提交。{NO_EDIT_RIGHT_HINT}如发现了新的异常，请刷新本页改用「追加异常补充上报」（不改动原记录，会直接通知设备员）。"
            )
        } else {
            // #21 第 2 条：补充上报模块关闭时不再引导去补充上报
            format!("本班已由 {signer} 于 {time} 提交过，这次内容没有提交。{NO_EDIT_RIGHT_HINT}如发现了新的异常，{SUPPLEMENT_CLOSED_HINT}")
        };
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::CONFLICT, trial, true);
    }
    if previous.is_some() && !form.checked("confirm_modify") {
        // 业务规格 第 5 条：再提交先明确提醒「本班已提交过」，确认后才按修改处理
        let first = store::first_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
        let (signer, time) = signer_and_time(first.as_ref());
        let problem = format!("本班已由 {signer} 于 {time} 提交过。如要修改，请勾选「确认按修改处理」后再提交（生成新版本留痕，不会另起一条记录）。");
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::OK, trial, false);
    }
    if !form.oversize.is_empty() {
        let problem = format!("有照片超过单张 {} MB 上限，内容没有提交。请改用「拍照」重拍（手机相机拍的照片一般不会超限）。", ctx.state.0.upload.photo_mb());
        ctx.state.0.pool.write_tx(&mut connection, |tx| -> rusqlite::Result<()> {
            store::record_token_hit(tx, &ctx.token_hash, "refused", 0, &ctx.now, "照片超过单张上限")?;
            guard::log_event_in(tx, &event_once(&ctx.client_ip, &ctx.token, &device.code, guard::EVENT_OVERSIZE, problem.clone(), ctx.now))
        })?;
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::OK, trial, false);
    }
    if let Some(problem) = form.not_photo_problem() {
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::OK, trial, false);
    }
    let template_version = device.template_id.map(|id| store::template_version(&connection, id)).transpose()?.flatten().unwrap_or(0);
    let hours_later = store::shift_work_hours(&connection)?.is_some();
    let built = match build_submission(&device, &ctx.token, &items, &values, form, chosen, &ctx.now, previous.as_ref(), &opened_at, &state, trial, template_version, hours_later) {
        Ok(built) => built,
        Err(FormProblem(problem)) => {
            return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::OK, trial, false);
        }
    };
    if let Some(problem) = check_rate_limit(ctx, &mut connection, built.photos.len() as i64, &device.code)? {
        return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::TOO_MANY_REQUESTS, trial, false);
    }
    if ctx.slider_gate(&connection, true, &device.code)?.is_some() {
        return Ok(ctx.slider_required(&format!("/f/{}", ctx.token)));
    }
    // 修改凭证：首次提交新发；本班后续版本沿用首次的凭证摘要（明文已在原手机上）
    let edit_value = previous.is_none().then(new_edit_token);
    let edit_hash = match &edit_value {
        Some(value) => Some(digest(value)),
        None => previous.as_ref().and_then(|p| p.edit_token_hash.clone()),
    };
    let submission_uuid = ei_core::ferry_package::new_id();
    // 本机记录摘要（收据页与改单预填用，不出采集端）。auto_judged 是工单 #79② 加的「结论是系统自动判的」，改单预填时带回页面
    let summary = json!(built.record.results.iter().map(|r| json!({"item_id": r.item_id, "item_name": r.item_name, "status": r.status, "auto_abnormal": r.auto_abnormal,
                                                                    "auto_judged": built.auto_judged_items.contains(&r.item_id),
                                                                    "value": r.value, "note": r.note})).collect::<Vec<_>>());
    let task = json!({"submission_uuid": submission_uuid, "record": Record::Submission { submission_uuid: submission_uuid.clone(), data: built.record.clone() },
                      "photos": photo_manifest(&built.photos)});
    let subject = format!("{} {} {} 第 {} 版", device.code, chosen.day, chosen.shift.name(), built.record.version);
    let stored = accept_record(
        ctx,
        &mut connection,
        &AcceptedRecord {
            uuid: &submission_uuid,
            kind: "submission",
            device: &device,
            day: chosen.day,
            shift: chosen.shift,
            version: built.record.version,
            signer: &built.record.signer,
            summary: &summary,
            submit_id: submit_id.as_deref(),
            edit_hash: edit_hash.as_deref(),
            content_digest: &content_digest,
            photos: &built.photos,
            task: &task,
            subject: &subject,
        },
    )?;
    match stored {
        Stored::Ok => {}
        Stored::Duplicate => {
            // 同一提交编号的两次重发同时到达：另一份已经入库，给同一张收据
            if let Some(already) = submit_id.as_deref().map(|id| store::record_by_client_submit_id(&connection, device.device_id, id)).transpose()?.flatten() {
                return answer_resent_submission(ctx, &connection, &device, &already, form, &content_digest);
            }
            return Ok(storage_failure(ctx));
        }
        Stored::ShiftConflict => {
            // #28②（业务规格 第 5 条、#37 借鉴 trier-os）：两部手机同时首次提交或并发改单撞上同一版本号，
            // 在 IMMEDIATE 写事务内复查/唯一索引拦下后，重读已入库记录并给出明确提示，绝不生成两条 version=1。
            let latest = store::latest_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
            let first = store::first_submission(&connection, device.device_id, chosen.day, chosen.shift)?;
            let (signer, time) = signer_and_time(first.as_ref());
            if !holds_edit_token(ctx, latest.as_ref()) {
                let problem = if store::abnormal_report_enabled(&connection, &device.division)? {
                    format!(
                        "本班已由 {signer} 于 {time} 提交过，这次内容没有提交。{NO_EDIT_RIGHT_HINT}如发现了新的异常，请刷新本页改用「追加异常补充上报」（不改动原记录，会直接通知设备员）。"
                    )
                } else {
                    format!("本班已由 {signer} 于 {time} 提交过，这次内容没有提交。{NO_EDIT_RIGHT_HINT}如发现了新的异常，{SUPPLEMENT_CLOSED_HINT}")
                };
                return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::CONFLICT, trial, true);
            }
            let problem = format!("本班已由 {signer} 于 {time} 提交过。如要修改，请勾选「确认按修改处理」后再提交（生成新版本留痕，不会另起一条记录）。");
            return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::CONFLICT, trial, false);
        }
        Stored::Limited(problem) => return answer_problem(ctx, &connection, &device, &items, chosen, &values, &problem, StatusCode::TOO_MANY_REQUESTS, trial, false),
        Stored::Failed => return Ok(storage_failure(ctx)),
    }
    let cookie = edit_value.map(|value| edit_cookie(&ctx.token, chosen.day, chosen.shift, &value, ctx.secure_cookies));
    Ok(answer_received(ctx, &submission_uuid, cookie, "r", trial))
}

/// 工单 #79①：提交的班次被切回当前班次（原因见 why），而当前班次已由别的手机提交、这台手机没有修改凭证（#9 第 2 条）时的提示：
/// 先说原班次为什么不算了，再说当前班次只有那部手机能改、发现新异常该怎么办（补充上报模块关着时改说联系设备员，#21 第 2 条）。
fn switched_to_others_shift_problem(connection: &Connection, device: &Device, current: ShiftChoice, why: &str) -> anyhow::Result<String> {
    let first = store::first_submission(connection, device.device_id, current.day, current.shift)?;
    let (signer, time) = signer_and_time(first.as_ref());
    let what_next = if store::abnormal_report_enabled(connection, &device.division)? {
        "请刷新本页改用「追加异常补充上报」（不改动原记录，会直接通知设备员）。"
    } else {
        SUPPLEMENT_CLOSED_HINT
    };
    Ok(format!("{why}而当前班次（{}）已由 {signer} 于 {time} 用另一部手机提交，只有那部手机能修改。如发现了新的异常，{what_next}", current.label()))
}

fn signer_and_time(record: Option<&LocalRecord>) -> (String, String) {
    match record {
        Some(r) => (r.signer.clone(), r.received().map(|t| t.format("%H:%M").to_string()).unwrap_or_default()),
        None => ("（未知）".into(), String::new()),
    }
}

/// 表单有问题：JSON 模式只回提示（页面上的照片与填写内容原地保留，班次换了同时回新的班次与打开编号、这一班该开的表）；
/// 普通表单模式重新渲染页面（已填内容原样保留）。supplement=true 时重新渲染补充上报页。
#[allow(clippy::too_many_arguments)]
fn answer_problem(ctx: &Ctx, connection: &Connection, device: &Device, items: &[Item], chosen: ShiftChoice, values: &Values, problem: &str, status: StatusCode, trial: bool, supplement: bool) -> anyhow::Result<Answer> {
    if ctx.json_mode {
        let (choices, _) = selectable_shifts(&ctx.now);
        let open_id = record_form_open(ctx, device, &choices, PageOpening::Redisplayed)?;
        let mut body = json!({"ok": false, "problem": problem, "biz_date": chosen.day.to_string(), "shift_key": chosen.shift.key(),
                              "shift_label": chosen.label(), "open_id": open_id});
        if !supplement {
            // 首次填表页与改单页是两张表（一张有拍铭牌、一张有「确认按修改处理」）：页面据此看手里这张还对不对得上，对不上就换（scripts.html）
            body["has_record"] = json!(store::latest_submission(connection, device.device_id, chosen.day, chosen.shift)?.is_some());
            body["reopen"] = json!(format!("/f/{}?shift={}{}", ctx.token, chosen.value(), if trial { "&trial=1" } else { "" }));
        }
        return Ok(Answer::json(status, body));
    }
    if supplement {
        return render_supplement(ctx, connection, device, items, chosen, None, problem, PageOpening::Redisplayed, status);
    }
    let previous = store::latest_submission(connection, device.device_id, chosen.day, chosen.shift)?;
    render_fill(ctx, connection, device, items, chosen, previous, Some(values), problem, PageOpening::Redisplayed, trial, status)
}

/// 点检提交的提交编号已经收过（弱网重发，或两次重发同时到达）：
///   - 内容一样：补发修改凭证、给原来那张收据（原口径）；
///   - 内容改过（#62①）：上次的已收妥，这次改的还没存，绝不能回「提交成功」。补发修改凭证，页面换新的提交编号，
///     操作者确认后按修改处理（业务规格 第 5 条：首次提交建记录，再次提交先提醒、确认后留痕）。
fn answer_resent_submission(ctx: &Ctx, connection: &Connection, device: &Device, already: &LocalRecord, form: &FormData, digest: &str) -> anyhow::Result<Answer> {
    let cookie = reissue_edit_token(ctx, connection, already)?;
    if already.same_content(digest) {
        return Ok(answer_received(ctx, &already.submission_uuid, cookie, "r", false));
    }
    let same_shift = form.text("biz_date", 20) == already.biz_date && form.text("shift_key", 20) == already.shift_key;
    let (signer, time) = signer_and_time(Some(already));
    let label = record_shift_label(already);
    let mut problem = format!("上一次提交其实已经收妥（{label}，{signer} {time}），但你之后改过的内容还没有保存。");
    problem.push_str(if same_shift {
        "要保存这次的修改，请点「按修改提交」；有「正常↔异常」改动的先填修改原因。"
    } else {
        "你这次选的是另一个班次，请核对班次后再点「重试提交」。"
    });
    if ctx.json_mode {
        let mut answer = Answer::json(
            StatusCode::CONFLICT,
            json!({"ok": false, "problem": problem, "content_changed": true, "confirm_modify": same_shift}),
        );
        answer.cookies.extend(cookie);
        return Ok(answer);
    }
    // 没有脚本的浏览器：给说明页，回填表页即是改单表（凭证已补发）
    let mut answer = ctx.message(
        StatusCode::CONFLICT,
        "修改还没有保存",
        &format!("设备 {}：{problem}请返回点检表核对后重新提交。", device.code),
    );
    answer.cookies.extend(cookie);
    Ok(answer)
}

/// 本机记录的班次归属文字（如「12-21 早班」一类的完整标签）。
fn record_shift_label(record: &LocalRecord) -> String {
    match (ei_core::calendar::parse_date(&record.biz_date), Shift::from_key(&record.shift_key)) {
        (Some(day), Some(shift)) => shift_label(day, shift),
        _ => String::new(),
    }
}

/// 补充上报、免检申报的提交编号已收过、但内容改过（#62①）的提示：上次的已收妥，这次的没有存。
fn resent_changed_problem(already: &LocalRecord, what: &str) -> String {
    let (signer, time) = signer_and_time(Some(already));
    format!(
        "上一次{what}其实已经收妥（{}，{signer} {time}），但你之后改过的内容还没有保存。确实要再报一次，请核对后重新提交；上一次的不用重报。",
        record_shift_label(already)
    )
}

fn storage_failure(ctx: &Ctx) -> Answer {
    // 服务器这边没存住（磁盘满、数据库忙等）：明确告诉操作者「没提交成功」，JSON 模式回 503 让页面提供重试
    let message = "服务器暂时没能保存这次提交，内容没有提交成功。照片和填写内容仍在本页，请稍等几秒后点「重试提交」。";
    if ctx.json_mode {
        return Answer::json(StatusCode::SERVICE_UNAVAILABLE, json!({"ok": false, "retry": true, "problem": message}));
    }
    ctx.message(StatusCode::SERVICE_UNAVAILABLE, "没有提交成功", "服务器暂时没能保存这次提交，内容没有提交成功，请返回上一页重新提交。")
}

/// 已收妥：给收据（JSON 模式回收据地址，普通表单 303 跳收据页），顺带放修改凭证 Cookie。
fn answer_received(ctx: &Ctx, uuid: &str, cookie: Option<String>, route: &str, trial: bool) -> Answer {
    let receipt_url = format!("/f/{}/{route}/{uuid}{}", ctx.token, if trial { "?trial=1" } else { "" });
    let reply = if ctx.json_mode { Reply::Json(StatusCode::OK, json!({"ok": true, "receipt_url": receipt_url})) } else { Reply::Redirect(receipt_url) };
    Answer { reply, cookies: cookie.into_iter().collect(), no_store: false }
}

/// 令牌维度每小时硬限额（#9 第 1 条）：超限返回给操作者看的提示，并留痕（令牌计数表 + 防滥用留痕页）。
/// 写照片之前先查一次，省得白落盘；几份同时到的都可能在这里判过「没超」，[`accept_record`] 在写事务里还要再查一次。
fn check_rate_limit(ctx: &Ctx, connection: &mut Connection, photos: i64, device_code: &str) -> anyhow::Result<Option<String>> {
    let Some(limited) = over_hourly_limit(ctx, connection, photos)? else { return Ok(None) };
    Ok(Some(ctx.state.0.pool.write_tx(connection, |tx| log_limited(ctx, tx, limited, photos, device_code))?))
}

/// 这台设备近一小时收下的加上这次的超没超限（只读）。
fn over_hourly_limit(ctx: &Ctx, connection: &Connection, photos: i64) -> rusqlite::Result<Option<Limited>> {
    let since = ctx.now - Duration::minutes(HOURLY_WINDOW_MINUTES);
    let hits: Vec<(FactoryTime, i64)> = store::token_accepted_since(connection, &ctx.token_hash, &since)?
        .into_iter()
        .filter_map(|(at, count)| parse_moment(&at).map(|moment| (moment, count)))
        .collect();
    Ok(hourly_limit_problem(&hits, photos, ctx.state.0.rate))
}

/// 超限留痕（在调用方的写事务里），返回给操作者看的提示。
fn log_limited(ctx: &Ctx, tx: &Connection, (event, problem): Limited, photos: i64, device_code: &str) -> rusqlite::Result<String> {
    store::record_token_hit(tx, &ctx.token_hash, "refused", photos, &ctx.now, &problem)?;
    guard::log_event_in(tx, &event_once(&ctx.client_ip, &ctx.token, device_code, event, problem.clone(), ctx.now))?;
    Ok(problem)
}

/// 超限：（留痕事件, 给操作者看的提示）。
type Limited = (&'static str, String);

/// 按近一小时逐笔收下的（时刻, 照片张数）判断这次是否超限，超限返回（留痕事件, 给操作者看的提示）。
/// 口径（#9 第 1 条）：提示里写明几点以后可再交（厂区时间 HH:MM）——
/// 近一小时最早那次收下满一小时后窗口里就腾出一个名额；照片超限时从最早的一条起累计腾出的张数，找到够放下这次照片的那一刻。
fn hourly_limit_problem(hits: &[(FactoryTime, i64)], photos: i64, rate: RateLimits) -> Option<Limited> {
    let window = Duration::minutes(HOURLY_WINDOW_MINUTES);
    let free_at = |index: usize| (hits[index].0 + window).format("%H:%M").to_string();
    let records = hits.len() as i64;
    if records > 0 && records >= rate.records_per_hour {
        // 腾出名额的是倒数第「上限」条（上限配成 0 或负数时取最近一条，防越界）
        let moment = free_at(((records - rate.records_per_hour).max(0) as usize).min(hits.len() - 1));
        return Some((
            guard::EVENT_RECORD_LIMIT,
            format!(
                "这台设备一小时内已收到 {records} 次提交，达到每小时 {} 次的上限，这次内容没有提交。请 {moment} 以后再交；确有紧急情况请直接联系本事业部设备员。",
                rate.records_per_hour
            ),
        ));
    }
    let used: i64 = hits.iter().map(|hit| hit.1).sum();
    if records > 0 && photos > 0 && used + photos > rate.photos_per_hour {
        let (mut freed, mut index) = (0, 0);
        while index < hits.len() && used - freed + photos > rate.photos_per_hour {
            freed += hits[index].1;
            index += 1;
        }
        let moment = free_at(index.saturating_sub(1));
        return Some((
            guard::EVENT_PHOTO_LIMIT,
            format!(
                "这台设备一小时内已收到 {used} 张照片，再加这次的 {photos} 张会超过每小时 {} 张的上限，这次内容没有提交。可以减少故障照片后重试，或 {moment} 以后再交。",
                rate.photos_per_hour
            ),
        ));
    }
    None
}

struct BuiltSubmission {
    record: SubmissionRecord,
    photos: Photos,
    /// 结论是系统自动判的点检项编号（工单 #79②，只记进本机记录摘要，不进摆渡包）
    auto_judged_items: Vec<i64>,
}

fn read_plate(form: &mut FormData) -> Option<Vec<u8>> {
    // 「拍照」与「选原图文件」两个入口（业务规格 第 2 条 EXIF 对策）：哪个有就收哪个，拍照优先；
    // #26 问题②：直接移出字节，去掉整张照片的多余拷贝。
    form.take_file("plate_camera").or_else(|| form.take_file("plate_file"))
}

/// 某项的故障照 1–3 张（#12 第 6 条）：fault_<项>、fault_<项>_2、fault_<项>_3。
fn read_fault_photos(form: &mut FormData, item_id: i64) -> Vec<Vec<u8>> {
    (1..=FAULT_PHOTO_SLOTS)
        .filter_map(|slot| {
            let name = if slot == 1 { format!("fault_{item_id}") } else { format!("fault_{item_id}_{slot}") };
            form.take_file(&name)
        })
        .collect()
}

/// 解析「实际发现时间」：选填；填了的不能晚于现在、不能早于本班可以开始填写的时刻（业务规格 第 5 条）。
///
/// 下界取「本班最早可提前填写的时刻」（上班时刻 − 提前护栏，Q7 补充②），不取上班时刻（工单 #79 顺带核实的小毛刺）：
/// 提前给下一班填了表、在那一班开始之前改单或补充上报时，「不早于上班时刻」与「不晚于现在」没有交集，填什么都被退回。
/// 操作者从可以提前填的那一刻起就可能在设备跟前发现故障，早于那一刻的才不属于这一班。
/// **主系统导入时按同一个下界把越界的截到边界（ei-main `ferry_import.rs` 的 `clamp_discovered`），两处口径须一致**，改一处要同时改另一处。
fn parse_discovered_at(text: &str, chosen: &ShiftChoice, now: &FactoryTime) -> Result<String, FormProblem> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let moment = parse_moment(text).ok_or_else(|| FormProblem("实际发现时间格式不对".into()))?;
    if moment > *now {
        return Err(FormProblem("实际发现时间不能晚于现在".into()));
    }
    let earliest = shift_times(chosen.day, chosen.shift).early_opens_at;
    if moment < earliest {
        return Err(FormProblem(format!("实际发现时间不能早于本班可以开始填写的时刻（{}）", earliest.format("%m-%d %H:%M"))));
    }
    Ok(moment_text(&moment))
}

/// 检查表单并组装记录；有问题返回 FormProblem（不拦截任何「事后校验」类问题，业务规格 第 2 条）。
#[allow(clippy::too_many_arguments)]
fn build_submission(
    device: &Device,
    token: &str,
    items: &[Item],
    values: &Values,
    form: &mut FormData,
    chosen: ShiftChoice,
    now: &FactoryTime,
    previous: Option<&LocalRecord>,
    opened_at: &FactoryTime,
    state: &DeviceState,
    trial: bool,
    template_version: i64,
    hours_later: bool,
) -> Result<BuiltSubmission, FormProblem> {
    // 业务规格 第 3 条：最后一栏签自己的姓名（自报、不核验）
    if values.signer.is_empty() {
        return Err(FormProblem("请在最后一栏签上你的姓名".into()));
    }
    // #68：运行、维修时间下班前还能补，交表时空着不拦、不算漏填
    let later = |item: &Item| hours_later && hours::is_hour_item(item);
    // #12 第 2 条：每项都要有结论——没点选正常/异常的逐项列出来（数值项填了值的按范围自动判，不算没选）
    let unanswered: Vec<String> = items
        .iter()
        .filter(|item| {
            let v = &values.items[&item.id];
            v.status.is_empty() && !(item.is_numeric() && !v.value.is_empty()) && !later(item)
        })
        .map(|item| format!("「{}」", item.name))
        .collect();
    if !unanswered.is_empty() {
        return Err(FormProblem(format!(
            "还有 {} 项没选「正常/异常」：{}。请逐项点选（没有异常的可用每组底部的「本组全部正常」）",
            unanswered.len(),
            unanswered.join("、")
        )));
    }
    let mut photos: Photos = Vec::new();
    // 改单沿用本班首次提交的铭牌照、不要求重拍（业务规格 第 5 条、#4 第 9 条）
    let plate = if previous.is_none() { read_plate(form) } else { None };
    if plate.is_none() && previous.is_none() {
        return Err(FormProblem("本班第一次提交必须拍设备标识牌（铭牌）照片".into()));
    }
    if let Some(plate) = plate {
        photos.push(("plate".into(), plate));
    }
    let open = open_by_item(items, state);
    let previous_status = previous_statuses(previous);
    let (mut results, mut flipped, mut unconfirmed) = (Vec::new(), Vec::new(), Vec::new());
    let mut auto_judged_items = Vec::new();
    for item in items {
        let entry = &values.items[&item.id];
        let fill_kind = FillKind::from_key(&item.fill_kind);
        // 管理员设为必填的数值/文字项（#10 第 6 条）：没填值属于表没填完整，当场提示
        if item.required && fill_kind != FillKind::Check && entry.value.is_empty() && !later(item) {
            let wanted = if fill_kind == FillKind::Numeric { "实测值" } else { "记录内容" };
            return Err(FormProblem(format!("「{}」是必填项，请填写{wanted}", item.name)));
        }
        let rule = item.rule();
        if fill_kind == FillKind::Numeric && !entry.value.is_empty() && rule.range.is_some() && value_out_of_range(&rule, &entry.value).is_none() {
            return Err(FormProblem(format!("「{}」的实测值请填数字", item.name)));
        }
        // 数值超出正常范围（按开闭口径）自动判异常（业务规格「原型范围」、#10 第 5 条），主系统导入时按记录固化的
        // 模板版本再判一次；数值项没点选、但填了值：先按「正常」，超出范围的自动判异常（#12 第 2 条）
        let chosen_status = if entry.status == "abnormal" { Status::Abnormal } else { Status::Normal };
        let (status, _basis) = judge_status(&rule, chosen_status, &entry.value);
        let auto_abnormal = status == Status::Abnormal && entry.status != "abnormal";
        // 工单 #79②：这一项的结论是不是系统自动判的（改单预填时带回页面，决定改数值时结论跟不跟着变）。算自动判的三种情况：
        //   服务端按范围判了异常而表单没选异常（auto_abnormal）；数值项填了值、没点选结论（按范围判）；
        //   页面脚本替操作者选的结论（表单带回标记）。后两种都要求是填了值的数值项，且结论确实等于按范围判出来的——
        //   标记是手机带来的，只在与服务端自己算的对得上时才认；对不上的（如值在范围内却选了异常）一律当操作者选的，
        //   宁可让操作者多点一下，也不让手选的「异常」被自动改回「正常」。
        let judged_by_range = judge_status(&rule, Status::Normal, &entry.value).0;
        let left_to_system = fill_kind == FillKind::Numeric && !entry.value.is_empty() && (entry.status.is_empty() || entry.auto_judged) && status == judged_by_range;
        if auto_abnormal || left_to_system {
            auto_judged_items.push(item.id);
        }
        let before = previous_status.get(&item.id);
        if before.is_some_and(|b| b != status.key()) {
            flipped.push(item.name.clone());
        }
        // #12 第 1 条：主系统记着这项的异常还没关闭，这次改报「正常」——必须勾「确认已修好」；
        // 本班上一版已经报过正常的（下发的清单还没更新）不再重复要求
        if let Some(open_entry) = open.get(&item.id) {
            if status == Status::Normal && !entry.confirm_recovered && before.map(String::as_str) != Some("normal") {
                unconfirmed.push(format!("「{}」（{} 起，已持续 {}）", item.name, open_entry.opened_text, open_entry.duration_text));
            }
        }
        // 「误填」只对本次把异常改回正常的项有意义（#4 第 6 条①：主系统自动进设备员待确认作废列表）
        let misfiled = entry.misfiled && before.map(String::as_str) == Some("abnormal") && status == Status::Normal;
        let faults = if status == Status::Abnormal { read_fault_photos(form, item.id) } else { Vec::new() };
        for (slot, data) in faults.into_iter().enumerate() {
            photos.push((format!("fault_{}_{}", item.id, slot + 1), data));
        }
        results.push(ResultEntry {
            item_id: item.id,
            item_name: item.name.clone(),
            status: status.key().into(),
            value: entry.value.clone(),
            note: entry.note.clone(),
            auto_abnormal,
            misfiled,
            fault_photos: Vec::new(), // 照片在暂存区，后台打包时再装进包里
        });
    }
    if !unconfirmed.is_empty() {
        return Err(FormProblem(format!(
            "{}上一班报的异常还没关闭，改为「正常」前请确认设备确已修好：在该项下勾选「确认已修好」后再提交；没修好请保持「异常」",
            unconfirmed.join("、")
        )));
    }
    // 业务规格 第 5 条：「正常↔异常」类改动须填原因
    if !flipped.is_empty() && values.edit_reason.is_empty() {
        return Err(FormProblem(format!("「{}」由正常/异常互改，请填写修改原因", flipped.join("、"))));
    }
    let discovered_at = parse_discovered_at(&values.discovered_at, &chosen, now)?;
    Ok(BuiltSubmission {
        record: SubmissionRecord {
            device_code: device.code.clone(),
            device_id: device.device_id,
            // #53：本机只有摘要；记录里的令牌取扫码网址里的（已按摘要核对过是这台设备），随记录封进加密包
            qr_token: token.to_string(),
            biz_date: chosen.day.to_string(),
            shift_key: chosen.shift.key().into(),
            version: previous.map(|p| p.version).unwrap_or(0) + 1,
            signer: values.signer.clone(),
            received_at: moment_text(now),
            form_opened_at: moment_text(opened_at),
            edit_reason: values.edit_reason.clone(),
            discovered_at,
            template_id: device.template_id.unwrap_or(0),
            template_version,
            // #12 第 8 条：闲置/封存/停运期间的临时试车点检，主系统标黄并通知设备员确认是否恢复在用
            trial_run: state.exempt && trial,
            plate_photo: None,
            results,
        },
        photos,
        auto_judged_items,
    })
}

/// 暂存区照片清单（写进打包任务，后台据此把照片装进包里）。
fn photo_manifest(photos: &Photos) -> Value {
    json!(photos.iter().map(|(name, _)| name).collect::<Vec<_>>())
}

struct AcceptedRecord<'a> {
    uuid: &'a str,
    kind: &'a str,
    device: &'a Device,
    day: NaiveDate,
    shift: Shift,
    version: i64,
    signer: &'a str,
    summary: &'a Value,
    submit_id: Option<&'a str>,
    edit_hash: Option<&'a str>,
    /// 填写内容摘要（#62①）
    content_digest: &'a str,
    photos: &'a Photos,
    task: &'a Value,
    subject: &'a str,
}

enum Stored {
    Ok,
    Duplicate,
    /// 同设备同班次并发提交撞上已有版本（#28② / #37 借鉴 trier-os）
    ShiftConflict,
    /// 写事务里复查时已到每小时上限（几份同时提交，#9 第 1 条）：给操作者看的提示
    Limited(String),
    Failed,
}

/// 收妥：先把照片逐张 fsync 落到暂存区并对暂存目录与父目录 fsync（#26 问题①），再在同一个 BEGIN IMMEDIATE 写事务里
/// 复查每小时上限（#9 第 1 条）与同班版本（#28② / #37 借鉴 trier-os）、写本机记录、登记打包任务、记一次「收下」计数（#2 收妥口径）。
/// 先写照片再写库：库里一旦有这条记录，照片必然已经在暂存区且目录项已落盘；库没写成或撞并发冲突，暂存照片当场删除。
fn accept_record(ctx: &Ctx, connection: &mut Connection, record: &AcceptedRecord<'_>) -> anyhow::Result<Stored> {
    let spool = ctx.config().spool_dir().join(record.uuid);
    if !record.photos.is_empty() {
        let written = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&spool)?;
            for (name, data) in record.photos {
                let mut file = std::fs::File::create(spool.join(name))?;
                file.write_all(data)?;
                file.sync_all()?;
            }
            ei_core::ferry_package::sync_dir(&spool)?;
            ei_core::ferry_package::sync_dir(&ctx.config().spool_dir())?;
            Ok(())
        })();
        if let Err(error) = written {
            tracing::error!("[采集端] 照片暂存失败（{}）：{error}", record.device.code);
            let _ = std::fs::remove_dir_all(&spool);
            return Ok(Stored::Failed);
        }
    }
    let outcome = ctx.state.0.pool.write_tx(connection, |transaction| -> rusqlite::Result<Stored> {
        // 1) 同一次提交的重发（弱网并发到达）：在写锁下先判 client_submit_id
        if let Some(sid) = record.submit_id {
            if store::record_by_client_submit_id(transaction, record.device.device_id, sid)?.is_some() {
                return Ok(Stored::Duplicate);
            }
        }
        // 2) 每小时上限（#9 第 1 条、业务规格「2026-12-12 补充口径」第 1 条）：写锁下复查，几份同时提交也冲不过上限
        let photos = record.photos.len() as i64;
        if let Some(limited) = over_hourly_limit(ctx, transaction, photos)? {
            return Ok(Stored::Limited(log_limited(ctx, transaction, limited, photos, &record.device.code)?));
        }
        // 3) #28②（#37 借鉴 trier-os）：写锁下复查本班最新版本，防止两部手机同时过事务外预查后双写 version=1
        if record.kind == "submission" {
            let current_max: i64 = transaction.query_row(
                "SELECT COALESCE(MAX(version), 0) FROM records WHERE device_id=? AND biz_date=? AND shift_key=? AND record_kind='submission'",
                params![record.device.device_id, record.day.to_string(), record.shift.key()],
                |row| row.get(0),
            )?;
            if record.version != current_max + 1 {
                return Ok(Stored::ShiftConflict);
            }
        }
        transaction.execute(
            "INSERT INTO records(submission_uuid, record_kind, device_id, device_code, biz_date, shift_key, version, signer,
             received_at, results_json, client_submit_id, edit_token_hash, content_digest) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                record.uuid,
                record.kind,
                record.device.device_id,
                record.device.code,
                record.day.to_string(),
                record.shift.key(),
                record.version,
                record.signer,
                moment_text(&ctx.now),
                record.summary.to_string(),
                record.submit_id,
                record.edit_hash,
                record.content_digest
            ],
        )?;
        enqueue(transaction, TASK_PACKAGE_RECORDS, record.task, PRIORITY_NORMAL, record.subject)?;
        store::record_token_hit(transaction, &ctx.token_hash, "accepted", photos, &ctx.now, "")?;
        // #9 第 1 条滑块分级的「收下」计数（按 IP + 令牌），与记录同生共死
        guard::insert_hit(transaction, &ctx.client_ip, &ctx.token_hash, guard::HIT_ACCEPTED, &ctx.now, photos)?;
        Ok(Stored::Ok)
    });
    match outcome {
        Ok(Stored::Ok) => Ok(Stored::Ok),
        Ok(other) => {
            let _ = std::fs::remove_dir_all(&spool);
            Ok(other)
        }
        Err(error) => {
            let _ = std::fs::remove_dir_all(&spool);
            if let rusqlite::Error::SqliteFailure(failure, message) = &error {
                if failure.code == rusqlite::ErrorCode::ConstraintViolation {
                    if message.as_deref().is_some_and(|m| m.contains("device_id") && m.contains("version")) {
                        return Ok(Stored::ShiftConflict);
                    }
                    return Ok(Stored::Duplicate);
                }
            }
            tracing::error!("[采集端] 记录入库失败（{}）：{error}", record.device.code);
            Ok(Stored::Failed)
        }
    }
}

// ------------------------------------------------------------------ 收据

async fn receipt(State(state): State<AppState>, Path((token, uuid)): Path<(String, String)>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, query);
    blocking(move || receipt_logic(&ctx, &uuid)).await
}

/// 收据页：只有这条记录确实已在本机落库（照片已落盘）才显示「提交成功」。
fn receipt_logic(ctx: &Ctx, uuid: &str) -> anyhow::Result<Answer> {
    let connection = ctx.db()?;
    let device = match find_device(ctx, &connection)? {
        Ok(device) => device,
        Err(answer) => return Ok(answer),
    };
    let Some(record) = store::record_by_uuid(&connection, device.device_id, uuid)?.filter(|r| r.record_kind == "submission") else {
        return Ok(ctx.message(StatusCode::NOT_FOUND, "没有这条提交", "没有找到这条提交记录。"));
    };
    let (Some(day), Some(shift), Some(received)) =
        (ei_core::calendar::parse_date(&record.biz_date), Shift::from_key(&record.shift_key), record.received())
    else {
        anyhow::bail!("本机记录 {uuid} 的班次或时刻无法解析");
    };
    let timing = classify_timing(day, shift, &received);
    let results: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
    let names = |filter: &dyn Fn(&Value) -> bool| -> Vec<String> {
        results.iter().filter(|r| filter(r)).filter_map(|r| r["item_name"].as_str().map(String::from)).collect()
    };
    let hours = hours::hint(ctx, &connection, &device, &store::template_items(&connection, &device)?, day, shift)?;
    let abnormal = names(&|r| r["status"] == "abnormal");
    let auto = names(&|r| r["auto_abnormal"] == true);
    Ok(ctx.render(
        StatusCode::OK,
        "submitted.html",
        json!({
            "device": device, "belong_label": shift_label(day, shift), "version": record.version,
            "timing_text": timing.name(), "timing": timing.key(), "abnormal_names": abnormal, "auto_abnormal": auto,
            "received_text": received.format("%Y-%m-%d %H:%M:%S").to_string(),
            "packaged": record.packaged_at.is_some(),
            "edit_until": shift_times(day, shift).late_guard_ends_at.format("%m-%d %H:%M").to_string(),
            "edit_bound": record.edit_token_hash.is_some(), "hours": hours,
            "supplement_enabled": store::abnormal_report_enabled(&connection, &device.division)?,
            "trial": ctx.query.get("trial").map(String::as_str) == Some("1"),
            "shift_value": format!("{}.{}", record.biz_date, record.shift_key),
            // 工单 #79③：此刻还能填的班次——收据页清本机草稿时，这些班次的草稿留着（见 submitted.html）
            "open_shifts": selectable_shifts(&ctx.now).0.iter().map(ShiftChoice::value).collect::<Vec<_>>(),
        }),
    ))
}

// ------------------------------------------------------------------ 追加异常补充上报（#9 第 2 条）

async fn supplement_page(State(state): State<AppState>, Path(token): Path<String>, Query(query): Query<HashMap<String, String>>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, query);
    blocking(move || {
        let connection = ctx.db()?;
        // #21 第 2 条：模块关着时直接打开一律拦下（先于滑块，免得让人过完验证才知道没开通）。
        // #35 起按事业部：一个事业部都没开时照旧直接拦；码对得上设备时按设备所属事业部判断（只查本机库，不记扫码计数）
        let switches = store::abnormal_report_switches(&connection)?;
        if !switches.any_enabled() {
            return Ok(supplement_closed(&ctx));
        }
        if let Some(device) = store::device_by_token_hash(&connection, &ctx.token_hash)? {
            if !switches.enabled_for(&device.division) {
                return Ok(supplement_closed(&ctx));
            }
        }
        if ctx.slider_gate(&connection, false, "")?.is_some() {
            return Ok(ctx.slider_required(&ctx.page_url("/supplement")));
        }
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        let items = store::template_items(&connection, &device)?;
        if let Some(answer) = fallback_page(&ctx, &device, &items, false) {
            // 兜底页不出表单、没有锚点：这次「打开」单独记一笔（工单 #71③，口径同填表页）
            ctx.count_open()?;
            return Ok(answer);
        }
        let (choices, _) = selectable_shifts(&ctx.now);
        let chosen = ctx
            .query
            .get("shift")
            .and_then(|s| parse_shift_choice_value(s))
            .and_then(|(d, s)| choices.iter().find(|c| c.day == d && c.shift == s).copied())
            .unwrap_or_else(|| fallback_choice(&ctx.now));
        // 出表单：「打开」计数随表单打开锚点一起记（工单 #71③）
        render_supplement(&ctx, &connection, &device, &items, chosen, None, "", PageOpening::Scanned, StatusCode::OK)
    })
    .await
    .no_store()
}

/// 渲染「追加异常补充上报」页：只能报「发现了异常」（勾选项 + 说明 + 可选故障照），不能把原记录的异常改成正常、
/// 不能改别的内容；提交后另起一条关联本班的补充记录，主系统直接开异常事件并通知设备员。页面上没有 id="fill-form" 的改单表。
/// opening：扫码打开的还是提交出错后重出的（决定记锚点时带不带「打开」计数，工单 #71③，见 [`record_form_open`]）。
#[allow(clippy::too_many_arguments)]
fn render_supplement(ctx: &Ctx, connection: &Connection, device: &Device, items: &[Item], chosen: ShiftChoice, values: Option<&Values>, problem: &str, opening: PageOpening, status: StatusCode) -> anyhow::Result<Answer> {
    let (choices, _) = selectable_shifts(&ctx.now);
    // #21 第 2 条：补充上报模块关闭时，另一部手机扫到已提交的班次只看到「本班已提交」的说明与班次切换，没有补充上报表单
    let enabled = store::abnormal_report_enabled(connection, &device.division)?;
    let base = store::latest_submission(connection, device.device_id, chosen.day, chosen.shift)?;
    let first = store::first_submission(connection, device.device_id, chosen.day, chosen.shift)?;
    let base_status = previous_statuses(base.as_ref());
    let empty = Values::default();
    let values = values.unwrap_or(&empty);
    let rows: Vec<Value> = items
        .iter()
        .map(|item| {
            let v = values.items.get(&item.id).cloned().unwrap_or_default();
            json!({"id": item.id, "seq": item.seq, "name": item.name, "standard": item.standard, "part": item.part,
                   "base_status": base_status.get(&item.id).cloned().unwrap_or_default(), "v": v})
        })
        .collect();
    let open_id = record_form_open(ctx, device, &choices, opening)?;
    let (signer, time) = signer_and_time(first.as_ref());
    Ok(ctx.render(
        status,
        "supplement.html",
        json!({"device": device, "belong_label": chosen.label(), "biz_date": chosen.day.to_string(), "shift_key": chosen.shift.key(),
               "has_base": base.is_some(), "first_signer": signer, "first_time": time, "items": rows, "values": values,
               "problem": problem, "open_id": open_id, "fault_slots": [1, 2, 3], "state": device_state(device, &ctx.now),
               "choices": choice_views(&choices, &chosen), "fault_tags": fault_tags_for(ctx, connection, device)?,
               "supplement_enabled": enabled, "closed_hint": SUPPLEMENT_CLOSED_HINT, "no_edit_right_hint": NO_EDIT_RIGHT_HINT,
               "hours": hours::hint(ctx, connection, device, items, chosen.day, chosen.shift)?}),
    ))
}

async fn supplement_submit(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap, request: Request) -> Answer {
    let mut ctx = Ctx::new(state, token, &headers, HashMap::new());
    let device = match resolve_device_before_body(&ctx).await {
        Ok(device) => device,
        Err(answer) => return answer,
    };
    let mut form = match crate::upload_timing::read_form_timed(request, ctx.state.0.upload).await {
        Ok(form) => form,
        Err(error) => return rejected_form(ctx, error).await,
    };
    let in_flight = fix_received_time(&mut ctx);
    blocking(move || {
        let _in_flight = in_flight; // 同点检提交：处理完才放下在办登记（工单 #79④）
        supplement_logic(&ctx, device, &mut form)
    })
    .await
}

fn supplement_logic(ctx: &Ctx, device: Device, form: &mut FormData) -> anyhow::Result<Answer> {
    let mut connection = ctx.db()?;
    let submit_id = valid_submit_id(form);
    let content_digest = form.content_digest();
    if let Some(id) = &submit_id {
        if let Some(already) = store::record_by_client_submit_id(&connection, device.device_id, id)? {
            return Ok(answer_resent_supplement(ctx, &already, &content_digest));
        }
    }
    // #21 第 2 条：模块关闭时直接提交一律拦下（已收下的同一次提交重发在上面照常回收据，不算新提交）；#35 起按设备所属事业部
    if !store::abnormal_report_enabled(&connection, &device.division)? {
        return Ok(supplement_closed(ctx));
    }
    let items = store::template_items(&connection, &device)?;
    if items.is_empty() {
        return Ok(ctx.answer_final(&format!("设备 {} 尚未配置点检模板，这次内容没有提交。请联系事业部设备员。", device.code)));
    }
    let values = collect_values(form, &items);
    let (chosen, _opened_at, switched) = resolve_chosen_shift(ctx, &connection, &device, form)?;
    let again = |connection: &Connection, problem: &str, status: StatusCode| -> anyhow::Result<Answer> {
        if ctx.json_mode {
            return answer_problem(ctx, connection, &device, &items, chosen, &values, problem, status, false, true);
        }
        render_supplement(ctx, connection, &device, &items, chosen, Some(&values), problem, PageOpening::Redisplayed, status)
    };
    if let Some(switched) = switched {
        // 补充上报不改原记录、不要修改凭证，切回当前班次后照旧保留内容请操作者确认（提示文字与改动前逐字相同）
        return again(&connection, &format!("{}{}", switched.why, switched.keep_and_resubmit), StatusCode::OK);
    }
    if store::latest_submission(&connection, device.device_id, chosen.day, chosen.shift)?.is_none() {
        return again(&connection, "本班还没有点检记录，补充上报只用于给已提交的记录追加异常。请返回点检表直接填写本班点检。", StatusCode::OK);
    }
    if values.signer.is_empty() {
        return again(&connection, "请签上你的姓名", StatusCode::OK);
    }
    let picked: Vec<&Item> = items.iter().filter(|item| values.items[&item.id].abnormal).collect();
    if picked.is_empty() {
        return again(&connection, "请至少勾选一项发现的异常，并写明情况", StatusCode::OK);
    }
    if let Some(item) = picked.iter().find(|item| values.items[&item.id].note.is_empty()) {
        return again(&connection, &format!("请写明「{}」的异常情况", item.name), StatusCode::OK);
    }
    if !form.oversize.is_empty() {
        return again(&connection, &format!("有照片超过单张 {} MB 上限，内容没有提交。", ctx.state.0.upload.photo_mb()), StatusCode::OK);
    }
    if let Some(problem) = form.not_photo_problem() {
        return again(&connection, &problem, StatusCode::OK);
    }
    let discovered_at = match parse_discovered_at(&values.discovered_at, &chosen, &ctx.now) {
        Ok(text) => text,
        Err(FormProblem(problem)) => return again(&connection, &problem, StatusCode::OK),
    };
    let mut photos: Photos = Vec::new();
    let mut supplement_items = Vec::new();
    for item in &picked {
        for (slot, data) in read_fault_photos(form, item.id).into_iter().enumerate() {
            photos.push((format!("fault_{}_{}", item.id, slot + 1), data));
        }
        supplement_items.push(SupplementItem {
            item_id: item.id,
            item_name: item.name.clone(),
            note: values.items[&item.id].note.clone(),
            fault_photos: Vec::new(),
        });
    }
    if let Some(problem) = check_rate_limit(ctx, &mut connection, photos.len() as i64, &device.code)? {
        return again(&connection, &problem, StatusCode::TOO_MANY_REQUESTS);
    }
    if ctx.slider_gate(&connection, true, &device.code)?.is_some() {
        return Ok(ctx.slider_required(&format!("/f/{}", ctx.token)));
    }
    let uuid = ei_core::ferry_package::new_id();
    let record = SupplementRecord {
        device_code: device.code.clone(),
        device_id: device.device_id,
        qr_token: ctx.token.clone(),
        biz_date: chosen.day.to_string(),
        shift_key: chosen.shift.key().into(),
        signer: values.signer.clone(),
        received_at: moment_text(&ctx.now),
        discovered_at,
        items: supplement_items.clone(),
    };
    let summary = json!(supplement_items.iter().map(|i| json!({"item_id": i.item_id, "item_name": i.item_name, "status": "abnormal", "note": i.note})).collect::<Vec<_>>());
    let task = json!({"submission_uuid": uuid, "record": Record::Supplement { submission_uuid: uuid.clone(), data: record }, "photos": photo_manifest(&photos)});
    let subject = format!("{} {} {} 异常补充上报", device.code, chosen.day, chosen.shift.name());
    let stored = accept_record(
        ctx,
        &mut connection,
        &AcceptedRecord {
            uuid: &uuid,
            kind: "supplement",
            device: &device,
            day: chosen.day,
            shift: chosen.shift,
            version: 0, // 补充上报不进本班版本链
            signer: &values.signer,
            summary: &summary,
            submit_id: submit_id.as_deref(),
            edit_hash: None,
            content_digest: &content_digest,
            photos: &photos,
            task: &task,
            subject: &subject,
        },
    )?;
    match stored {
        Stored::Ok => Ok(answer_received(ctx, &uuid, None, "s", false)),
        // 同一提交编号的两次重发同时到达：另一份已经入库，按重发处理（原先这里误回「没有提交成功」）
        Stored::Duplicate => {
            let already = submit_id.as_deref().map(|id| store::record_by_client_submit_id(&connection, device.device_id, id)).transpose()?.flatten();
            Ok(already.map_or_else(|| storage_failure(ctx), |already| answer_resent_supplement(ctx, &already, &content_digest)))
        }
        Stored::Limited(problem) => again(&connection, &problem, StatusCode::TOO_MANY_REQUESTS),
        Stored::ShiftConflict | Stored::Failed => Ok(storage_failure(ctx)),
    }
}

/// 补充上报的提交编号已收过：内容一样给原收据；改过的（#62①）说明上次已收妥、这次没存，再提交另起一条。
fn answer_resent_supplement(ctx: &Ctx, already: &LocalRecord, digest: &str) -> Answer {
    if already.same_content(digest) {
        return answer_received(ctx, &already.submission_uuid, None, "s", false);
    }
    let problem = resent_changed_problem(already, "补充上报");
    if ctx.json_mode {
        return Answer::json(StatusCode::CONFLICT, json!({"ok": false, "problem": problem, "content_changed": true, "confirm_modify": false}));
    }
    ctx.message(StatusCode::CONFLICT, "这次改的内容还没有保存", &problem)
}

async fn supplement_receipt(State(state): State<AppState>, Path((token, uuid)): Path<(String, String)>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    blocking(move || {
        let connection = ctx.db()?;
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        let Some(record) = store::record_by_uuid(&connection, device.device_id, &uuid)?.filter(|r| r.record_kind == "supplement") else {
            return Ok(ctx.message(StatusCode::NOT_FOUND, "没有这条补充上报", "没有找到这条补充上报记录。"));
        };
        let label = match (ei_core::calendar::parse_date(&record.biz_date), Shift::from_key(&record.shift_key)) {
            (Some(day), Some(shift)) => shift_label(day, shift),
            _ => String::new(),
        };
        let results: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
        Ok(ctx.render(
            StatusCode::OK,
            "supplement_submitted.html",
            json!({"device": device, "belong_label": label, "signer": record.signer, "results": results,
                   "received_text": record.received().map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()}),
        ))
    })
    .await
}

// ------------------------------------------------------------------ 班次免检申报（业务规格 第 8 条②；#28⑤ 幂等 + PRG 303 收据）

async fn exception_page(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    blocking(move || {
        let connection = ctx.db()?;
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        Ok(render_exception(&ctx, &device, &FormData::default(), "", StatusCode::OK))
    })
    .await
    .no_store()
}

/// 采集端只能申报当班例外（#4 第 3 条④：事后补报只在内网后台），按当前班次（不替操作者选下一班）。
fn render_exception(ctx: &Ctx, device: &Device, form: &FormData, problem: &str, status: StatusCode) -> Answer {
    let chosen = fallback_choice(&ctx.now);
    let submit_id = valid_submit_id(form).unwrap_or_else(ei_core::ferry_package::new_id);
    ctx.render(
        status,
        "exception.html",
        json!({"device": device, "belong_label": chosen.label(), "reasons": EXCEPTION_REASONS, "problem": problem,
               "submit_id": submit_id, "biz_date": chosen.day.to_string(), "shift_key": chosen.shift.key(),
               "reason": form.text("reason", 20), "detail": form.text("detail", NOTE_MAX_CHARS), "declarer": form.text("declarer", SIGNER_MAX_CHARS)}),
    )
    .no_store()
}

async fn exception_submit(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap, request: Request) -> Answer {
    let mut ctx = Ctx::new(state, token, &headers, HashMap::new());
    let device = match resolve_device_before_body(&ctx).await {
        Ok(device) => device,
        Err(answer) => return answer,
    };
    let form = match read_small_form(request, ctx.state.0.ingress.small_body_bytes).await {
        Ok(form) => form,
        Err(error) => return rejected_form(ctx, error).await,
    };
    // 工单 #79④：免检申报也是一条有收妥时刻的记录，同点检提交一样在读完请求体后取定收妥时刻并登记在办
    let in_flight = fix_received_time(&mut ctx);
    blocking(move || {
        let _in_flight = in_flight;
        let mut connection = ctx.db()?;
        // #28⑤：免检申报幂等——带同一 submit_id 重发/双击直接跳同一张收据，不生成重复申报；改过内容的（#62①）不冒充成功
        let submit_id = valid_submit_id(&form);
        let content_digest = form.content_digest();
        let resent = |already: &LocalRecord| {
            if already.same_content(&content_digest) {
                return answer_received(&ctx, &already.submission_uuid, None, "e", false);
            }
            let mut renewed = form.clone();
            renewed.fields.remove("submit_id"); // 换新的提交编号，核对后可以再报
            render_exception(&ctx, &device, &renewed, &resent_changed_problem(already, "免检申报"), StatusCode::CONFLICT)
        };
        if let Some(id) = &submit_id {
            if let Some(already) = store::record_by_client_submit_id(&connection, device.device_id, id)? {
                return Ok(resent(&already));
            }
        }
        // #62②：页面写明给哪个班申报，提交时已经换班的不落库、当场说明——否则会悄悄记到下一班，上一班照样判漏检。
        // 采集端只收当班申报（#4 第 3 条④），刚结束的班请设备员在后台补报
        let chosen = fallback_choice(&ctx.now);
        let (shown_day, shown_shift) = (form.text("biz_date", 20), form.text("shift_key", 20));
        if !shown_day.is_empty() && (shown_day != chosen.day.to_string() || shown_shift != chosen.shift.key()) {
            let shown = match (ei_core::calendar::parse_date(&shown_day), Shift::from_key(&shown_shift)) {
                (Some(day), Some(shift)) => shift_label(day, shift),
                _ => "上一班".into(),
            };
            let problem = format!(
                "这次没有提交：打开本页时是{shown}，现在已经是{}。下面已换成现在这一班，确实要给现在这一班申报再点提交；要给{shown}申报，请联系事业部设备员在后台补报。",
                chosen.label()
            );
            return Ok(render_exception(&ctx, &device, &form, &problem, StatusCode::OK));
        }
        let reason = form.text("reason", 20);
        let detail = form.text("detail", NOTE_MAX_CHARS);
        let declarer = form.text("declarer", SIGNER_MAX_CHARS);
        if !EXCEPTION_REASONS.contains(&reason.as_str()) {
            return Ok(render_exception(&ctx, &device, &form, "请选择免检原因", StatusCode::OK));
        }
        if reason == "其他" && detail.is_empty() {
            return Ok(render_exception(&ctx, &device, &form, "选「其他」时请填写补充说明", StatusCode::OK));
        }
        if declarer.is_empty() {
            return Ok(render_exception(&ctx, &device, &form, "请填写申报人姓名", StatusCode::OK));
        }
        if let Some(problem) = check_rate_limit(&ctx, &mut connection, 0, &device.code)? {
            return Ok(render_exception(&ctx, &device, &form, &problem, StatusCode::TOO_MANY_REQUESTS));
        }
        // #9 第 1 条：免检申报同样计入收下条数，要过滑块时给滑块页，通过后回到申报页
        if ctx.slider_gate(&connection, true, &device.code)?.is_some() {
            return Ok(ctx.slider_required(&ctx.page_url("/exception")));
        }
        let full_reason = if detail.is_empty() { reason.clone() } else { format!("{reason}：{detail}") };
        let uuid = ei_core::ferry_package::new_id();
        let record = ExceptionRecord {
            device_code: device.code.clone(),
            device_id: device.device_id,
            qr_token: ctx.token.clone(),
            biz_date: chosen.day.to_string(),
            shift_key: chosen.shift.key().into(),
            reason: full_reason.clone(),
            declarer: declarer.clone(),
            declared_at: moment_text(&ctx.now),
        };
        let task = json!({"submission_uuid": uuid, "record": Record::Exception { submission_uuid: uuid.clone(), data: record }, "photos": []});
        // 本机记录页（/f/<令牌>/history）与收据页（/f/<令牌>/e/<uuid>）显示免检原因
        let summary = json!([{"reason": full_reason}]);
        let photos: Photos = Vec::new();
        let subject = format!("{} {} {} 免检申报", device.code, chosen.day, chosen.shift.name());
        let stored = accept_record(
            &ctx,
            &mut connection,
            &AcceptedRecord {
                uuid: &uuid,
                kind: "exception",
                device: &device,
                day: chosen.day,
                shift: chosen.shift,
                version: 0,
                signer: &declarer,
                summary: &summary,
                submit_id: submit_id.as_deref(),
                edit_hash: None,
                content_digest: &content_digest,
                photos: &photos,
                task: &task,
                subject: &subject,
            },
        )?;
        match stored {
            Stored::Ok => Ok(answer_received(&ctx, &uuid, None, "e", false)),
            Stored::Duplicate => {
                if let Some(already) = submit_id.as_deref().map(|id| store::record_by_client_submit_id(&connection, device.device_id, id)).transpose()?.flatten() {
                    return Ok(resent(&already));
                }
                Ok(storage_failure(&ctx))
            }
            Stored::Limited(problem) => Ok(render_exception(&ctx, &device, &form, &problem, StatusCode::TOO_MANY_REQUESTS)),
            Stored::ShiftConflict | Stored::Failed => Ok(storage_failure(&ctx)),
        }
    })
    .await
}

/// 免检申报收据页（#28⑤ PRG 落地页：刷新收据页不会重复提交免检申报）。
async fn exception_receipt(State(state): State<AppState>, Path((token, uuid)): Path<(String, String)>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    blocking(move || {
        let connection = ctx.db()?;
        let device = match find_device(&ctx, &connection)? {
            Ok(device) => device,
            Err(answer) => return Ok(answer),
        };
        let Some(record) = store::record_by_uuid(&connection, device.device_id, &uuid)?.filter(|r| r.record_kind == "exception") else {
            return Ok(ctx.message(StatusCode::NOT_FOUND, "没有这条免检申报", "没有找到这条免检申报记录。"));
        };
        let label = match (ei_core::calendar::parse_date(&record.biz_date), Shift::from_key(&record.shift_key)) {
            (Some(day), Some(shift)) => shift_label(day, shift),
            _ => String::new(),
        };
        let reason = serde_json::from_str::<Vec<Value>>(&record.results_json)
            .ok()
            .and_then(|arr| arr.first().and_then(|v| v.get("reason")).and_then(Value::as_str).map(String::from))
            .unwrap_or_default();
        Ok(ctx.message(
            StatusCode::OK,
            "免检申报已提交",
            &format!("{}（{}）{}：{}。有例外申报的班次不算漏检，设备员会事后抽查。", device.name, device.code, label, reason),
        ))
    })
    .await
}

// ------------------------------------------------------------------ 本机记录（#8 第 1 条定死边界）

async fn history_page(State(state): State<AppState>, Path(token): Path<String>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, token, &headers, HashMap::new());
    blocking(move || history_logic(&ctx)).await
}

/// 本机记录页：只看本班（按服务器此刻所在的班次）已填内容——各版本逐项结果、补充上报、免检申报——与本机当前状态；
/// 历史点检记录只在内网主系统查，外网既不显示也不长期保存（本机记录 2 天后由例行清理删除）。
fn history_logic(ctx: &Ctx) -> anyhow::Result<Answer> {
    let connection = ctx.db()?;
    let device = match find_device(ctx, &connection)? {
        Ok(device) => device,
        Err(answer) => return Ok(answer),
    };
    let (day, shift) = ei_core::calendar::shift_of(&ctx.now);
    let records = store::shift_records(&connection, device.device_id, day, shift)?;
    let view = |record: &LocalRecord| -> Value {
        let results: Vec<Value> = serde_json::from_str(&record.results_json).unwrap_or_default();
        json!({"version": record.version, "signer": record.signer, "results": results,
               "time": record.received().map(|t| t.format("%H:%M").to_string()).unwrap_or_default()})
    };
    let pick = |kind: &str| -> Vec<Value> { records.iter().filter(|r| r.record_kind == kind).map(view).collect() };
    Ok(ctx.render(
        StatusCode::OK,
        "history.html",
        json!({"device": device, "belong_label": shift_label(day, shift), "state": device_state(&device, &ctx.now),
               "versions": pick("submission"), "supplements": pick("supplement"), "exceptions": pick("exception"),
               "hours": records.iter().filter(|r| r.record_kind == "hours")
                   .map(|r| json!({"signer": r.signer, "time": r.received().map(|t| t.format("%H:%M").to_string()).unwrap_or_default(), "text": hours::entry_text(r)}))
                   .collect::<Vec<_>>()}),
    ))
}

// ------------------------------------------------------------------ 滑块验证（#9 第 1 条，规则见 guard.rs）

/// 出一道滑块题（页面打开滑块时现取）。同一 IP 申请太多题回 429 并留痕。
async fn slider_challenge(State(state): State<AppState>, headers: HeaderMap) -> Answer {
    let ctx = Ctx::new(state, String::new(), &headers, HashMap::new());
    blocking(move || {
        let state = &ctx.state.0;
        let Some(challenge) = state.challenges.issue(&state.options.guard, &ctx.client_ip, &ctx.now) else {
            ctx.log_event("", guard::EVENT_CHALLENGE_FLOOD, "同一 IP 短时间内申请滑块题目过多".into())?;
            return Ok(Answer::json(StatusCode::TOO_MANY_REQUESTS, json!({"ok": false, "problem": "验证太频繁，请过几分钟再试"})));
        };
        Ok(Answer::json(StatusCode::OK, json!({"ok": true, "challenge_id": challenge.challenge_id, "target": challenge.target})))
    })
    .await
}

/// 核对作答。通过后把通过凭证放进 Cookie（HttpOnly，全站有效），之后一段时间内本浏览器（同一 IP）不再出题。
async fn slider_verify(State(state): State<AppState>, headers: HeaderMap, request: Request) -> Answer {
    let ctx = Ctx::new(state, String::new(), &headers, HashMap::new());
    let form = match read_small_form(request, ctx.state.0.ingress.small_body_bytes).await {
        Ok(form) => form,
        Err(error) => return rejected_form(ctx, error).await,
    };
    blocking(move || {
        let settings = ctx.state.0.options.guard;
        let verdict = ctx.state.0.challenges.verify(&ctx.client_ip, &form.text("challenge_id", 64), &form.text("position", 32), &form.text("trail", 20_000), &ctx.now);
        if let Some(value) = &verdict.pass_value {
            guard::store_pass(&*ctx.db()?, &settings, &ctx.client_ip, value, &ctx.now)?;
        }
        let kind = if verdict.passed { guard::EVENT_SLIDER_PASSED } else { guard::EVENT_SLIDER_FAILED };
        ctx.log_event("", kind, verdict.message.clone())?;
        let problem = if verdict.passed { String::new() } else { verdict.message.clone() };
        let mut answer = Answer::json(StatusCode::OK, json!({"ok": verdict.passed, "problem": problem, "renew": verdict.renew}));
        if let Some(value) = verdict.pass_value {
            let secure_attr = if ctx.secure_cookies { "; Secure" } else { "" };
            answer.cookies.push(format!(
                "{}={value}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{secure_attr}",
                guard::PASS_COOKIE,
                settings.pass_minutes * 60
            ));
        }
        Ok(answer)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{RateLimits, hourly_limit_problem};
    use crate::guard;
    use ei_core::calendar::{FactoryTime, parse_moment};

    fn at(text: &str) -> FactoryTime {
        parse_moment(text).expect("合法时刻")
    }

    #[test]
    fn 每小时限额超限提示写明几点以后可再交() {
        // 条数超限按倒数第「上限」条满一小时；照片按累计腾出够放下这次的那一刻
        let rate = RateLimits { records_per_hour: 2, photos_per_hour: 5 };
        let hits = [(at("2026-12-21T09:05:00+08:00"), 2), (at("2026-12-21T09:20:00+08:00"), 2)];
        let (event, text) = hourly_limit_problem(&hits, 1, rate).expect("条数超限");
        assert_eq!(event, guard::EVENT_RECORD_LIMIT);
        assert!(text.contains("一小时内已收到 2 次提交，达到每小时 2 次的上限") && text.contains("请 10:05 以后再交"), "{text}");
        // 照片：已收 4 张，再交 3 张超 5 张；腾出第一条的 2 张就够 → 第一条满一小时
        let rate = RateLimits { records_per_hour: 12, photos_per_hour: 5 };
        let (event, text) = hourly_limit_problem(&hits, 3, rate).expect("照片超限");
        assert_eq!(event, guard::EVENT_PHOTO_LIMIT);
        assert!(text.contains("已收到 4 张照片，再加这次的 3 张会超过每小时 5 张的上限") && text.contains("或 10:05 以后再交"), "{text}");
        // 再交 5 张：两条都腾出才够 → 第二条满一小时
        let (_, text) = hourly_limit_problem(&hits, 5, rate).expect("照片超限");
        assert!(text.contains("或 10:20 以后再交"), "{text}");
        // 时刻按厂区时间显示（库里存别的偏移也换成厂区时间）
        let utc_hits = [(at("2026-12-21T01:05:00+00:00"), 0), (at("2026-12-21T01:20:00+00:00"), 0)];
        let (_, text) = hourly_limit_problem(&utc_hits, 0, RateLimits { records_per_hour: 2, photos_per_hour: 5 }).expect("条数超限");
        assert!(text.contains("请 10:05 以后再交"), "{text}");
        // 没超、或近一小时还没收过（没有记录就放行）
        assert!(hourly_limit_problem(&hits, 1, rate).is_none());
        assert!(hourly_limit_problem(&[], 9, rate).is_none());
    }
}
