//! 采集端流程测试：从 HTTP 入口驱动（与手机走同一条路），覆盖扫码、班次自选、收妥、两档改单、补充上报、限流、
//! 后台封包与心跳、配置包导入。
//!
//! 时间口径：网页时钟一律注入固定时刻（厂区 +08:00），断言不依赖跑测时的真实钟点——不会因为在换班附近跑测而飘红。

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use chrono::Utc;
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::{FixedPackSettings, apply_config, import_config_packages, package_pending, send_heartbeat};
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::{FactoryTime, parse_moment};
use ei_core::contract::*;
use ei_core::ferry_package::{self, INBOUND_KINDS, Kind, qr_token_digest};
use http_body_util::BodyExt;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const PASS: &str = "test-pass";

struct Env {
    _dir: tempfile::TempDir,
    config: CollectorConfig,
    now: Arc<Mutex<FactoryTime>>,
    app: Router,
}

fn moment(text: &str) -> FactoryTime {
    parse_moment(text).expect("合法时刻")
}

fn item(id: i64, seq: i64, part: &str, name: &str, kind: &str, range: Option<(f64, f64)>, safety: bool) -> ConfigItem {
    ConfigItem {
        id,
        seq,
        part: part.into(),
        name: name.into(),
        standard: "目视无异常".into(),
        method: "目视".into(),
        fill_kind: kind.into(),
        range_low: range.map(|r| r.0),
        range_high: range.map(|r| r.1),
        low_inclusive: true,
        high_inclusive: true,
        range_unit: if range.is_some() { "MPa".into() } else { String::new() },
        required: false,
        safety_critical: safety,
    }
}

fn device(id: i64, code: &str, token: &str, template: Option<i64>, status: &str) -> ConfigDevice {
    ConfigDevice {
        device_id: id,
        code: code.into(),
        name: format!("测试机{code}"),
        division: "精密加工事业部".into(),
        team: "甲班组".into(),
        template_id: template,
        qr_token_hash: ei_core::ferry_package::qr_token_digest(token),
        shift_plan_names: "早班、中班、晚班".into(),
        status: status.into(),
        status_since: "2026-12-01".into(),
        status_until: String::new(),
        recent_shifts: vec![],
        open_abnormal_items: vec![],
    }
}

fn sample_config(generated_at: &str) -> ConfigPayload {
    ConfigPayload {
        generated_at: generated_at.into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 2,
            items: vec![
                item(11, 1, "主轴系统", "主轴运转声音", "check", None, false),
                item(12, 2, "液压系统", "液压系统油压", "numeric", Some((0.4, 0.6)), false),
                item(13, 3, "安全装置", "急停按钮功能", "check", None, true),
            ],
        }],
        devices: vec![
            device(7, "D-01", "tok-1", Some(1), "在用"),
            device(8, "D-02", "tok-2", Some(1), "封存"),
            device(9, "D-03", "tok-3", None, "在用"),
        ],
        revoked_tokens: vec![ConfigRevokedToken {
            token_hash: qr_token_digest("old-1"),
            device_code: "D-01".into(),
            device_name: "测试机D-01".into(),
            kind: "reissued".into(),
            revoked_at: "2026-12-10T10:00:00+08:00".into(),
        }],
        // #21：现有用例按「补充上报已打开、快捷标签未在主系统维护」的部署来测；关着的情形见 flows.rs 的 #21 用例
        fault_tags: vec![],
        abnormal_report_enabled: ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

fn setup_with(now: &str, rate: RateLimits) -> Env {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    let clock_time = Arc::new(Mutex::new(moment(now)));
    let shared = clock_time.clone();
    let clock: Clock = Arc::new(move || *shared.lock().expect("时钟锁"));
    let upload = ei_collector::form::UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let state = AppState::with_limits(config.clone(), clock, upload, rate).expect("建状态");
    let mut connection = config.connect().expect("连库");
    apply_config(&mut connection, &sample_config("2026-12-11T08:00:00+08:00")).expect("导入配置");
    Env { _dir: dir, config, now: clock_time, app: ei_collector::router(state) }
}

fn setup(now: &str) -> Env {
    setup_with(now, RateLimits { records_per_hour: 12, photos_per_hour: 30 })
}

/// 配置包乱序到达：比本地更早生成的包后到时跳过，不把本地较新的设备与模板盖回去；包照样从收件箱移走。
#[tokio::test]
async fn 更早生成的配置包后到_不覆盖本地较新的配置() {
    let env = setup("2026-12-11T09:00:00+08:00");
    let mut connection = env.config.connect().expect("连库");
    let mut stale = sample_config("2026-12-11T07:59:59+08:00");
    stale.devices.clear();
    let created = moment("2026-12-11T08:30:00+08:00").with_timezone(&chrono::Utc);
    let (_, filename, data) = ferry_package::build_package(ferry_package::Kind::Config, &stale, PASS, created);
    ferry_package::write_atomically(&env.config.config_inbox, &filename, &data).expect("放进收件箱");
    assert_eq!(import_config_packages(&env.config, &mut connection).expect("收配置"), 0, "旧包不算生效");
    assert!(ferry_package::list_ready_packages(&env.config.config_inbox).is_empty(), "旧包也从收件箱移走");
    assert_eq!(connection.query_row("SELECT COUNT(*) FROM devices", [], |row| row.get::<_, i64>(0)).expect("数设备"), 3);
}

struct Resp {
    status: StatusCode,
    body: String,
    location: String,
    cookies: Vec<String>,
}

impl Resp {
    /// 把 Set-Cookie 换成请求用的 Cookie 头（只取名=值）。
    fn cookie(&self) -> String {
        self.cookies.iter().map(|c| c.split(';').next().unwrap_or_default().to_string()).collect::<Vec<_>>().join("; ")
    }
}

async fn send(app: &Router, request: Request<Body>) -> Resp {
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let location = response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let cookies = response.headers().get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()).map(String::from).collect();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body, location, cookies }
}

async fn get(app: &Router, path: &str, cookie: &str) -> Resp {
    let mut builder = Request::get(path);
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(app, builder.body(Body::empty()).expect("请求")).await
}

const BOUNDARY: &str = "----eiTestBoundary";

fn multipart(fields: &[(&str, &str)], files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    for (name, data) in files {
        body.extend_from_slice(
            format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

async fn post(app: &Router, path: &str, fields: &[(&str, &str)], files: &[(&str, Vec<u8>)], cookie: &str, json_mode: bool) -> Resp {
    let mut builder = Request::post(path).header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"));
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    if json_mode {
        builder = builder.header("X-Submit-Mode", "async");
    }
    send(app, builder.body(Body::from(multipart(fields, files))).expect("请求")).await
}

/// 从页面里取隐藏字段的值。
fn hidden(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面里没有 {name}")) + marker.len();
    page[start..].split('"').next().unwrap_or_default().to_string()
}

fn plate() -> Vec<u8> {
    ei_core::photo::sample_jpeg(1, Some(&moment("2026-12-21T09:20:00+08:00")))
}

/// 打开填表页并按页面上的隐藏字段提交一份完整的点检（item 12 填 value）。
async fn submit_full(env: &Env, cookie: &str, value: &str, extra: &[(&str, &str)], with_plate: bool) -> Resp {
    let page = get(&env.app, "/f/tok-1", cookie).await;
    let (open_id, biz_date, shift_key) = (hidden(&page.body, "open_id"), hidden(&page.body, "biz_date"), hidden(&page.body, "shift_key"));
    let mut fields = vec![
        ("open_id", open_id.as_str()),
        ("biz_date", biz_date.as_str()),
        ("shift_key", shift_key.as_str()),
        ("signer", "张三"),
        ("status_11", "normal"),
        ("value_12", value),
        ("status_13", "normal"),
    ];
    fields.extend_from_slice(extra);
    let files = if with_plate { vec![("plate_file", plate())] } else { vec![] };
    post(&env.app, "/f/tok-1/submit", &fields, &files, cookie, false).await
}

fn count(env: &Env, sql: &str) -> i64 {
    env.config.connect().expect("连库").query_row(sql, [], |row| row.get(0)).expect("查询")
}

#[tokio::test]
async fn 首页与健康检查() {
    let env = setup("2026-12-21T09:30:00+08:00");
    assert!(get(&env.app, "/", "").await.body.contains("扫描设备上的二维码"));
    let health = get(&env.app, "/healthz", "").await;
    assert_eq!((health.status, health.body.as_str()), (StatusCode::OK, "ok"));
}

#[tokio::test]
async fn 扫码_无效令牌404_作废令牌410() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let missing = get(&env.app, "/f/nope", "").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(missing.body.contains("二维码无效"));
    let revoked = get(&env.app, "/f/old-1", "").await;
    assert_eq!(revoked.status, StatusCode::GONE);
    assert!(revoked.body.contains("该标签已作废，请使用新标签") && revoked.body.contains("D-01"));
}

#[tokio::test]
async fn 班次自选_当前班与下一班二次确认与范围外() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("正在填写：12 月 21 日 早班（08:30–16:30）"));
    assert!(page.body.contains("id=\"fill-form\"") && page.body.contains("data-fill-kind=\"numeric\""));
    assert!(page.body.contains("name=\"status_11\"") && page.body.contains("本组全部正常"));
    // 上一班（晚班 08:30 下班，迟交护栏到 10:30）仍可选
    assert!(page.body.contains("?shift=2026-12-21.night"));
    let outside = get(&env.app, "/f/tok-1?shift=2026-12-20.early", "").await;
    assert!(outside.body.contains("已不在可选范围"));
    // 23:15：已进入次日晚班提前护栏，默认落下一班，先弹二次确认
    *env.now.lock().expect("锁") = moment("2026-12-21T23:15:00+08:00");
    let confirm = get(&env.app, "/f/tok-1", "").await;
    assert!(confirm.body.contains("确认给下一班填写") && confirm.body.contains("?shift=2026-12-22.night"));
    assert!(!confirm.body.contains("id=\"fill-form\""));
    let chosen = get(&env.app, "/f/tok-1?shift=2026-12-22.night", "").await;
    assert!(chosen.body.contains("正在填写：12 月 22 日 晚班（00:00–08:30）"));
}

#[tokio::test]
async fn 超过迟交护栏不算原班次_内容保留() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1?shift=2026-12-21.night", "").await;
    let open_id = hidden(&page.body, "open_id");
    // 10:45 才提交：晚班迟交护栏 10:30 已过
    *env.now.lock().expect("锁") = moment("2026-12-21T10:45:00+08:00");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "night"),
        ("signer", "李四"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert!(response.body.contains("迟交护栏") && response.body.contains("李四"));
    assert!(response.body.contains("正在填写：12 月 21 日 早班"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 0);
}

#[tokio::test]
async fn 首次提交收妥_入库登记任务照片落盘_收据() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let response = submit_full(&env, "", "0.7", &[], true).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.location.starts_with("/f/tok-1/r/"));
    assert!(response.cookies.iter().any(|c| c.starts_with("edit_2026-12-21_early=") && c.contains("HttpOnly") && c.contains("Path=/f/tok-1")));
    let uuid = response.location.rsplit('/').next().expect("编号").to_string();
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='submission' AND version=1"), 1);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM task_queue WHERE kind='package_records' AND state='pending'"), 1);
    assert!(env.config.spool_dir().join(&uuid).join("plate").is_file());
    let hash: String = env.config.connect().expect("连库").query_row("SELECT edit_token_hash FROM records", [], |r| r.get(0)).expect("查");
    assert_eq!(hash.len(), 64, "库里只存凭证摘要");
    let receipt = get(&env.app, &response.location, "").await;
    assert!(receipt.body.contains("提交成功") && receipt.body.contains("自动判为异常") && receipt.body.contains("第 1 版"));
}

#[tokio::test]
async fn 表没填完整当场提示且保留内容() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let base = [("open_id", open_id.as_str()), ("biz_date", "2026-12-21"), ("shift_key", "early")];
    // 没签名
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("status_11", "normal"), ("value_12", "0.55"), ("status_13", "normal"), ("note_11", "备注甲")]);
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert!(response.body.contains("请在最后一栏签上你的姓名") && response.body.contains("0.55") && response.body.contains("备注甲"));
    // 漏选一项
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("signer", "王五"), ("status_11", "normal"), ("value_12", "0.5")]);
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert!(response.body.contains("还有 1 项没选") && response.body.contains("急停按钮功能") && response.body.contains("王五"));
    // 首次没拍铭牌
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("signer", "王五"), ("status_11", "normal"), ("value_12", "0.5"), ("status_13", "normal")]);
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[], "", false).await;
    assert!(response.body.contains("必须拍设备标识牌"));
    // 数值项填的不是数字
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("signer", "王五"), ("status_11", "normal"), ("value_12", "abc"), ("status_13", "normal")]);
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert!(response.body.contains("请填数字"));
    // JSON 模式：只回提示与新的打开编号
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("status_11", "normal"), ("value_12", "0.5"), ("status_13", "normal")]);
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", true).await;
    let body: serde_json::Value = serde_json::from_str(&response.body).expect("JSON");
    assert_eq!(body["ok"], false);
    assert!(body["open_id"].as_str().is_some_and(|v| !v.is_empty()));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 0);
}

#[tokio::test]
async fn 再提交先提醒_确认后按修改_互改须填原因() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit_full(&env, "", "0.5", &[], true).await;
    let cookie = first.cookie();
    // 持凭证的原终端：没勾确认 → 提醒
    let again = submit_full(&env, &cookie, "0.5", &[], false).await;
    assert!(again.body.contains("本班已由 张三 于 09:30 提交过") && again.body.contains("确认按修改处理"));
    // 勾了确认、把 11 由正常改异常、没填原因 → 拦下，签名保留
    let page = get(&env.app, "/f/tok-1", &cookie).await;
    assert!(page.body.contains("id=\"fill-form\""), "原终端仍看到改单表");
    let open_id = hidden(&page.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("signer", "张三改"),
        ("confirm_modify", "1"),
        ("status_11", "abnormal"),
        ("note_11", "异响"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[], &cookie, false).await;
    assert!(response.body.contains("请填写修改原因") && response.body.contains("张三改"));
    let mut with_reason = fields.to_vec();
    with_reason.push(("edit_reason", "运行中发现异响"));
    let response = post(&env.app, "/f/tok-1/submit", &with_reason, &[], &cookie, false).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    assert!(response.cookies.is_empty(), "改单沿用首次凭证，不再新发");
    assert_eq!(count(&env, "SELECT MAX(version) FROM records WHERE record_kind='submission'"), 2);
    // 改单不重拍铭牌：第 2 版任务的照片清单里没有铭牌
    let photos: String = env
        .config
        .connect()
        .expect("连库")
        .query_row("SELECT payload_json FROM task_queue ORDER BY id DESC LIMIT 1", [], |r| r.get(0))
        .expect("查");
    assert!(!photos.contains("\"plate\""));
}

#[tokio::test]
async fn 无凭证终端只能补充上报_直接改单409() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[], true).await;
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(other.body.contains("追加异常补充上报") && !other.body.contains("id=\"fill-form\""));
    let open_id = hidden(&other.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("signer", "赵六"),
        ("confirm_modify", "1"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let refused = post(&env.app, "/f/tok-1/submit", &fields, &[], "", false).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(refused.body.contains("原记录只能在当时提交的那个手机浏览器里改"));
    // 补充上报：不勾任何项被拦；勾一项带说明与故障照收妥
    let base = [("open_id", open_id.as_str()), ("biz_date", "2026-12-21"), ("shift_key", "early"), ("signer", "赵六")];
    let none = post(&env.app, "/f/tok-1/supplement", &base, &[], "", false).await;
    assert!(none.body.contains("请至少勾选一项"));
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("abnormal_11", "1"), ("note_11", "补报：主轴异响")]);
    let ok = post(&env.app, "/f/tok-1/supplement", &fields, &[("fault_11", ei_core::photo::sample_jpeg(5, None))], "", false).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    assert!(ok.location.contains("/s/"));
    let receipt = get(&env.app, &ok.location, "").await;
    assert!(receipt.body.contains("异常补充上报已提交") && receipt.body.contains("补报：主轴异响"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='supplement' AND version=0"), 1);
}

/// 工单 #77①：签字人、备注里夹着 NUL 等控制字符的，收表单时去掉——不进本机库，也就不会进摆渡包
/// （主系统的 PostgreSQL 文本列不收 0x00，放进去一条会牵连同包的记录）。
#[tokio::test]
async fn 文字里的控制字符收表单时去掉_不进库() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    let (open_id, biz_date, shift_key) = (hidden(&page.body, "open_id"), hidden(&page.body, "biz_date"), hidden(&page.body, "shift_key"));
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", biz_date.as_str()),
        ("shift_key", shift_key.as_str()),
        ("signer", "张\u{0}三\u{7}"),
        ("status_11", "abnormal"),
        ("note_11", "主轴\u{0}异响\u{1b}"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let done = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate()), ("fault_11", ei_core::photo::sample_jpeg(5, None))], "", false).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "去掉看不见的字符后照常收下：{}", done.body);
    let connection = env.config.connect().expect("连库");
    let (signer, results): (String, String) = connection.query_row("SELECT signer, results_json FROM records", [], |row| Ok((row.get(0)?, row.get(1)?))).expect("记录");
    assert_eq!(signer, "张三");
    assert!(results.contains("主轴异响") && !results.contains("\\u0000") && !results.contains("\\u001b"), "{results}");
    assert!(!results.chars().any(|c| c.is_control()), "库里不留控制字符");
}

/// 工单 #79①（#9 第 2 条修改凭证两档）：地址里带着已不在可选范围的 `?shift=`（每班最后一小时扫码会经二次确认页带上，
/// 留在浏览器里的旧地址很常见）时切回当前班次——切回之后同样要过凭证判断：本班已由别的手机提交、这台没有凭证的，
/// 只给「追加异常补充上报」页，不给预填了别人签名与数值的改单表；「已切回当前班次」的提示照样当场给出。
#[tokio::test]
async fn t79_1_过期班次参数切回当前班_无凭证终端仍只给补充上报() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 手机甲交了早班，实测值填的是 0.55（页面上别处不会出现的数，用来认「预填了别人的内容」）
    let first = submit_full(&env, "", "0.55", &[], true).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    // 手机乙（没有修改凭证）带着昨天早班的旧地址打开
    let stale = get(&env.app, "/f/tok-1?shift=2026-12-20.early", "").await;
    assert_eq!(stale.status, StatusCode::OK);
    assert!(stale.body.contains("追加异常补充上报"), "无凭证手机应看到补充上报页");
    assert!(!stale.body.contains("id=\"fill-form\""), "无凭证手机不该拿到改单表");
    assert!(!stale.body.contains("name=\"confirm_modify\"") && !stale.body.contains("value=\"0.55\""), "不该带「确认按修改处理」，也不该预填别人填的数值");
    assert!(stale.body.contains("已不在可选范围") && stale.body.contains("已切回当前班次"), "切回当前班次要当场说明");
    assert_eq!(hidden(&stale.body, "shift_key"), "early");
    assert_eq!(hidden(&stale.body, "biz_date"), "2026-12-21");
    // 乱写的班次参数同样切回当前班次、同样过凭证判断
    let garbled = get(&env.app, "/f/tok-1?shift=abc", "").await;
    assert!(garbled.body.contains("追加异常补充上报") && !garbled.body.contains("id=\"fill-form\"") && garbled.body.contains("已切回当前班次"));
    // 持凭证的原手机带同一个旧地址：仍是改单表（预填上一版），提示照给
    let owner = get(&env.app, "/f/tok-1?shift=2026-12-20.early", &first.cookie()).await;
    assert!(owner.body.contains("id=\"fill-form\"") && owner.body.contains("name=\"confirm_modify\"") && owner.body.contains("value=\"0.55\""));
    assert!(owner.body.contains("已切回当前班次"));
    // 本班还没人交过时带旧地址：照旧是空白填表页加提示（原行为不变）
    let empty = setup("2026-12-21T09:30:00+08:00");
    let fresh = get(&empty.app, "/f/tok-1?shift=2026-12-20.early", "").await;
    assert!(fresh.body.contains("id=\"fill-form\"") && fresh.body.contains("已切回当前班次") && !fresh.body.contains("name=\"confirm_modify\""));
}

/// 工单 #79①：默认落到下一班时的二次确认页不读任何记录（不带别人的签名与数值），点「是」后带 `?shift=` 进来照样过凭证判断。
#[tokio::test]
async fn t79_1_下一班二次确认页不带已交内容_确认后无凭证终端只给补充上报() {
    // 23:15 已进次日晚班的提前护栏，默认项是下一班；手机甲先确认给下一班填并交了
    let env = setup("2026-12-21T23:15:00+08:00");
    let page = get(&env.app, "/f/tok-1?shift=2026-12-22.night", "").await;
    let open_id = hidden(&page.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-22"),
        ("shift_key", "night"),
        ("signer", "张三"),
        ("status_11", "normal"),
        ("value_12", "0.55"),
        ("status_13", "normal"),
    ];
    let first = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    // 手机乙扫码：先是二次确认页，页面上没有甲的签名与数值，也没有表单
    let confirm = get(&env.app, "/f/tok-1", "").await;
    assert!(confirm.body.contains("确认给下一班填写") && !confirm.body.contains("id=\"fill-form\""));
    assert!(!confirm.body.contains("张三") && !confirm.body.contains("0.55"));
    // 点「是，给下一班填」：下一班已由甲提交，乙没有凭证，只给补充上报页
    let chosen = get(&env.app, "/f/tok-1?shift=2026-12-22.night", "").await;
    assert!(chosen.body.contains("追加异常补充上报") && !chosen.body.contains("id=\"fill-form\""));
}

/// 工单 #79①：提交时所选班次已不能用（过了迟交护栏、或不在打开表单时的可选范围），内容被切回当前班次——
/// 切回之后同样过凭证判断（#9 第 2 条）：当前班次已由别的手机提交、这台没有凭证的，不能回一张带「确认按修改处理」的改单表，
/// 而是当场说明两件事（原班次为什么不算了、当前班次只有那部手机能改）并给补充上报页；内容一律没有入库。
#[tokio::test]
async fn t79_1_提交时班次被切回当前班_无凭证终端不给改单表() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 手机乙 09:30 打开的是上一班（晚班，迟交护栏到 10:30）
    let page = get(&env.app, "/f/tok-1?shift=2026-12-21.night", "").await;
    let open_id = hidden(&page.body, "open_id");
    // 手机甲 09:30 交了当前班（早班）
    assert_eq!(submit_full(&env, "", "0.5", &[], true).await.status, StatusCode::SEE_OTHER);
    // 手机乙拖到 10:45 才提交：晚班迟交护栏已过，被切回早班；早班是甲交的，乙没有凭证
    *env.now.lock().expect("锁") = moment("2026-12-21T10:45:00+08:00");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "night"),
        ("signer", "李四"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let response = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    assert!(response.body.contains("迟交护栏") && response.body.contains("只有那部手机能修改"), "两件事都要当场说明");
    assert!(response.body.contains("追加异常补充上报") && !response.body.contains("id=\"fill-form\"") && !response.body.contains("name=\"confirm_modify\""));
    assert!(!response.body.contains("保留你填的内容"), "补充上报页上没有保留填写内容，不能照旧说「已保留」");
    // 页面脚本走的 JSON 模式：同一句提示，班次与打开编号换成当前班次的
    let json = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", true).await;
    assert_eq!(json.status, StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_str(&json.body).expect("JSON");
    assert_eq!((body["ok"].as_bool(), body["shift_key"].as_str()), (Some(false), Some("early")));
    let problem = body["problem"].as_str().unwrap_or_default();
    assert!(problem.contains("迟交护栏") && problem.contains("只有那部手机能修改") && !problem.contains("保留你填的内容"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1, "乙的内容没有入库");
    // 班次参数不在打开表单时的可选范围（手工拼的）：同样处理
    let mut outside = fields.to_vec();
    outside[1] = ("biz_date", "2026-12-20");
    outside[2] = ("shift_key", "early");
    let response = post(&env.app, "/f/tok-1/submit", &outside, &[("plate_file", plate())], "", false).await;
    assert_eq!(response.status, StatusCode::CONFLICT);
    assert!(response.body.contains("所选班次不在可选范围") && response.body.contains("只有那部手机能修改"));
    assert!(response.body.contains("追加异常补充上报") && !response.body.contains("id=\"fill-form\""));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1);
}

/// 工单 #79②：首版提交后，持凭证的原手机打开改单页，数值项「结论是系统自动判的」标记（隐藏字段 auto_judged_12）是什么。
/// first_fields 是首版表单里液压油压这一项的字段（其余项、签名、铭牌照照常）。
async fn auto_judged_mark_after_first(first_fields: &[(&str, &str)]) -> (String, String) {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let mut fields = vec![("open_id", open_id.as_str()), ("biz_date", "2026-12-21"), ("shift_key", "early"), ("signer", "张三"), ("status_11", "normal"), ("status_13", "normal")];
    fields.extend_from_slice(first_fields);
    let first = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "首版应收妥：{first_fields:?}");
    let edit = get(&env.app, "/f/tok-1", &first.cookie()).await;
    assert!(edit.body.contains("id=\"fill-form\""), "原手机看到改单表");
    // 改单页上这一项预选的结论：找出带 checked 的那个单选
    let chosen = ["normal", "abnormal"]
        .into_iter()
        .find(|status| edit.body.contains(&format!("name=\"status_12\" value=\"{status}\" checked")))
        .unwrap_or_default();
    (hidden(&edit.body, "auto_judged_12"), chosen.to_string())
}

/// 工单 #79②（业务规格「原型范围」数值超限自动判异常、#12 第 2 条）：改单页预填要把「上一版的结论是系统自动判的」带回页面，
/// 这样把首版的笔误（0.5 错填成 0.7）改回范围内时，页面脚本会让结论跟着回到「正常」；操作者亲手选的结论不带标记，改数值不动它。
#[tokio::test]
async fn t79_2_改单页预填带回自动判定标记_操作者手选的不带() {
    let mark = |fields: &'static [(&'static str, &'static str)]| auto_judged_mark_after_first(fields);
    // 没有脚本的浏览器：只填了 0.7、没点选结论，服务端按范围判异常 —— 自动判的
    assert_eq!(mark(&[("value_12", "0.7")]).await, ("1".to_string(), "abnormal".to_string()));
    // 真实页面：脚本替操作者选了「异常」并带回标记（结论与按范围判的一致）—— 自动判的
    assert_eq!(mark(&[("value_12", "0.7"), ("status_12", "abnormal"), ("auto_judged_12", "1")]).await, ("1".to_string(), "abnormal".to_string()));
    // 脚本替操作者选了「正常」（值在范围内）—— 自动判的；之后改单把值改到超限，结论也会跟着变
    assert_eq!(mark(&[("value_12", "0.5"), ("status_12", "normal"), ("auto_judged_12", "1")]).await, ("1".to_string(), "normal".to_string()));
    assert_eq!(mark(&[("value_12", "0.5")]).await, ("1".to_string(), "normal".to_string()));
    // 操作者手选了「正常」而值超限：服务端判异常（权威在服务端）—— 这个异常是系统判的
    assert_eq!(mark(&[("value_12", "0.7"), ("status_12", "normal")]).await, ("1".to_string(), "abnormal".to_string()));
    // 操作者亲手选的「异常」（页面已清掉标记）：值在范围内或超限都不带标记，改数值不许动它
    assert_eq!(mark(&[("value_12", "0.5"), ("status_12", "abnormal")]).await, (String::new(), "abnormal".to_string()));
    assert_eq!(mark(&[("value_12", "0.7"), ("status_12", "abnormal")]).await, (String::new(), "abnormal".to_string()));
    // 操作者亲手选的「正常」（值在范围内）：不带标记
    assert_eq!(mark(&[("value_12", "0.5"), ("status_12", "normal")]).await, (String::new(), "normal".to_string()));
    // 标记是手机带来的，与服务端按范围算的对不上就不认：值在范围内却报「异常 + 自动判」，按操作者选的算
    assert_eq!(mark(&[("value_12", "0.5"), ("status_12", "abnormal"), ("auto_judged_12", "1")]).await, (String::new(), "abnormal".to_string()));
}

/// 工单 #79②：标记是页面状态、不是填写内容——出错回填时原样带回；只有标记不同的重发仍算「原样重发」（#62① 的内容摘要不含它）。
#[tokio::test]
async fn t79_2_自动判定标记出错回填保留_不算填写内容() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    assert_eq!(hidden(&page.body, "auto_judged_12"), "", "空白填表页没有标记");
    let open_id = hidden(&page.body, "open_id");
    let base = [("open_id", open_id.as_str()), ("biz_date", "2026-12-21"), ("shift_key", "early"), ("status_11", "normal"), ("status_13", "normal")];
    // 没签名被拦下：页面重新渲染，脚本自动选的结论与标记都还在
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("value_12", "0.7"), ("status_12", "abnormal"), ("auto_judged_12", "1")]);
    let refused = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert!(refused.body.contains("请在最后一栏签上你的姓名"));
    assert_eq!(hidden(&refused.body, "auto_judged_12"), "1");
    assert!(refused.body.contains("name=\"status_12\" value=\"abnormal\" checked"));
    // 签上名收妥；回执丢了，操作者只是点了一下已选中的「异常」（标记由 1 变空）再重试：内容没变，照旧给原来那张收据
    fields.extend_from_slice(&[("signer", "张三"), ("submit_id", "page-0079-auto")]);
    let first = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    let mut resent: Vec<(&str, &str)> = fields.iter().filter(|(name, _)| *name != "auto_judged_12").copied().collect();
    resent.push(("auto_judged_12", ""));
    let again = post(&env.app, "/f/tok-1/submit", &resent, &[("plate_file", plate())], "", true).await;
    let body: serde_json::Value = serde_json::from_str(&again.body).expect("JSON");
    assert_eq!((body["ok"].as_bool(), body["receipt_url"].as_str()), (Some(true), Some(first.location.as_str())));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1);
}

/// 工单 #79④ 用例的环境：网页时钟用真实时钟（心跳的「此刻」只认真实时钟，两边要在同一条时间线上），
/// 并且开关打开期间每取一次时刻就紧跟着发一个心跳——提交处理里读完请求体后取定收妥时刻的那一次也在内，
/// 这个心跳正好落在「收妥时刻已定、记录还没入库」的窗口里。
struct BeatingEnv {
    _dir: tempfile::TempDir,
    config: CollectorConfig,
    app: Router,
    beat_after_each_reading: Arc<std::sync::atomic::AtomicBool>,
}

fn setup_beating() -> BeatingEnv {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    let beat_after_each_reading = Arc::new(AtomicBool::new(false));
    let (switch, beat_config) = (beat_after_each_reading.clone(), config.clone());
    let clock: Clock = Arc::new(move || {
        let reading = ei_core::calendar::factory_now();
        if switch.load(Ordering::SeqCst) {
            // 隔 2 毫秒再发：心跳的「此刻」确实晚于刚取的时刻
            std::thread::sleep(std::time::Duration::from_millis(2));
            let mut connection = beat_config.connect().expect("连库");
            send_heartbeat(&beat_config, &mut connection).expect("心跳");
        }
        reading
    });
    let upload = ei_collector::form::UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let state = AppState::with_limits(config.clone(), clock, upload, RateLimits { records_per_hour: 12, photos_per_hour: 30 }).expect("建状态");
    apply_config(&mut config.connect().expect("连库"), &sample_config("2026-12-11T08:00:00+08:00")).expect("导入配置");
    BeatingEnv { _dir: dir, config, app: ei_collector::router(state), beat_after_each_reading }
}

impl BeatingEnv {
    /// 发件箱里现有的心跳包名。
    fn heartbeats(&self) -> Vec<String> {
        ferry_package::list_ready_packages(&self.config.ferry_outbox).into_iter().filter(|name| name.contains("_heartbeat_")).collect()
    }

    /// 开着开关发一次请求，返回（应答, 这次请求期间发出的各个心跳的水位线）。
    async fn send_while_beating(&self, request: Request<Body>) -> (Resp, Vec<FactoryTime>) {
        use std::sync::atomic::Ordering;
        let before = self.heartbeats();
        self.beat_after_each_reading.store(true, Ordering::SeqCst);
        let response = send(&self.app, request).await;
        self.beat_after_each_reading.store(false, Ordering::SeqCst);
        let watermarks = self
            .heartbeats()
            .into_iter()
            .filter(|name| !before.contains(name))
            .map(|name| {
                let data = std::fs::read(self.config.ferry_outbox.join(&name)).expect("读包");
                let beat: HeartbeatPayload = serde_json::from_value(ferry_package::open_package(&name, &data, PASS, &INBOUND_KINDS).expect("解包").1).expect("心跳");
                moment(&beat.watermark)
            })
            .collect();
        (response, watermarks)
    }

    /// 刚收下的那条记录的收妥时刻。
    fn received_at(&self, kind: &str) -> FactoryTime {
        let text: String = self
            .config
            .connect()
            .expect("连库")
            .query_row("SELECT received_at FROM records WHERE record_kind=? ORDER BY rowid DESC LIMIT 1", [kind], |r| r.get(0))
            .expect("收妥时刻");
        moment(&text)
    }

    /// 在办登记目录里还剩几个文件（请求处理完应为 0）。
    fn in_flight_left(&self) -> usize {
        std::fs::read_dir(self.config.in_flight_dir()).map(|entries| entries.count()).unwrap_or(0)
    }

    /// 把已收下的记录全部封包（之后库里没有积压，水位线又回到「此刻」）。
    fn package_all(&self) {
        let mut connection = self.config.connect().expect("连库");
        package_pending(&self.config, &mut connection, &FixedPackSettings { records: 10, bytes: 1 }).expect("封包");
        assert_eq!(connection.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NULL", [], |r| r.get::<_, i64>(0)).expect("查询"), 0);
    }
}

fn multipart_post(path: &str, fields: &[(&str, &str)], files: &[(&str, Vec<u8>)]) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .body(Body::from(multipart(fields, files)))
        .expect("请求")
}

/// 这次请求期间发出的心跳（都在记录入库之前）：水位线一个都不许晚于这条记录的收妥时刻。
fn assert_watermarks_not_past(watermarks: &[FactoryTime], received: FactoryTime, what: &str) {
    assert!(watermarks.len() >= 2, "{what}：处理期间至少取过两次时刻（进门一次、读完请求体一次），各跟一个心跳，实际 {} 个", watermarks.len());
    let latest = watermarks.iter().max().expect("有心跳");
    assert!(*latest <= received, "{what}：心跳水位线 {latest} 越过了收妥时刻已定、还没入库的记录（收妥 {received}）");
}

/// 工单 #79④（#28⑦、业务规格 第 2 条①、#8 第 4 条心跳水位线）：收妥时刻在读完请求体时取定，之后还要写照片、等写锁才入库。
/// 水位线的意思是「此前收妥的记录都已封包送出」，所以这中间发出的心跳，水位线不能晚于这条记录的收妥时刻——
/// 否则主系统会把这条记录当成「早于已确认水位线才送到」，卡在迟交护栏前后时还可能短暂误判漏检。
/// 点检提交、补充上报、免检申报三条收妥路径都要守住；没收下的提交（表没填完整）处理完不留在办登记。
#[tokio::test]
async fn t79_4_收妥时刻已定还没入库时发的心跳_水位线不越过这条记录() {
    use ei_core::calendar::{Relation, factory_now, selectable_shifts};
    let env = setup_beating();
    // 不经填表页、直接给当前班次提交（没有打开编号按「此刻打开」算）：每班最后一小时填表页会先出下一班的二次确认，这里用不着
    let current = selectable_shifts(&factory_now()).0.into_iter().find(|c| c.relation == Relation::Current).expect("当前班次");
    let (biz_date, shift_key) = (current.day.to_string(), current.shift.key());
    let shift = [("biz_date", biz_date.as_str()), ("shift_key", shift_key)];

    // 没签名、没收下的提交：处理完在办登记已经放下，不会一直拖住水位线
    let mut unsigned = shift.to_vec();
    unsigned.extend_from_slice(&[("status_11", "normal"), ("value_12", "0.5"), ("status_13", "normal")]);
    let (refused, _) = env.send_while_beating(multipart_post("/f/tok-1/submit", &unsigned, &[("plate_file", plate())])).await;
    assert!(refused.body.contains("请在最后一栏签上你的姓名"));
    assert_eq!(env.in_flight_left(), 0, "没收下的提交不留在办登记");

    // 点检提交
    let mut fields = unsigned.clone();
    fields.push(("signer", "张三"));
    let (done, watermarks) = env.send_while_beating(multipart_post("/f/tok-1/submit", &fields, &[("plate_file", plate())])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "点检提交应收妥：{}", done.body);
    assert_watermarks_not_past(&watermarks, env.received_at("submission"), "点检提交");
    assert_eq!(env.in_flight_left(), 0, "入库后在办登记已放下");

    // 补充上报（先把上一条封包送走，库里没有积压，水位线才会回到「此刻」）
    env.package_all();
    let mut supplement = shift.to_vec();
    supplement.extend_from_slice(&[("signer", "赵六"), ("abnormal_11", "1"), ("note_11", "补报：主轴异响")]);
    let (done, watermarks) = env.send_while_beating(multipart_post("/f/tok-1/supplement", &supplement, &[])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "补充上报应收妥：{}", done.body);
    assert_watermarks_not_past(&watermarks, env.received_at("supplement"), "补充上报");
    assert_eq!(env.in_flight_left(), 0);

    // 免检申报（另起一套环境：本班还没有任何记录）
    let env = setup_beating();
    let request = Request::post("/f/tok-1/exception")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("reason=%E5%81%9C%E6%9C%BA%E7%BB%B4%E4%BF%AE&detail=&declarer=%E5%BC%A0%E4%B8%89&submit_id=exc-flow-0079"))
        .expect("请求");
    let (done, watermarks) = env.send_while_beating(request).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "免检申报应收妥：{}", done.body);
    assert_watermarks_not_past(&watermarks, env.received_at("exception"), "免检申报");
    assert_eq!(env.in_flight_left(), 0);

    // 下班前补工时（#68）：原来漏了这一条路。先交一份点检、封包送走，再补
    let env = setup_beating();
    let mut with_hours = sample_config("2026-12-12T08:00:00+08:00");
    with_hours.templates[0].items.push(item(14, 4, "整机", "运行时间（h）", "numeric", None, false));
    with_hours.shift_work_hours = Some(ei_core::work_hours::ShiftWorkHours { early: 7.5, mid: 7.0, night: 8.0 });
    apply_config(&mut env.config.connect().expect("连库"), &with_hours).expect("导入配置");
    let (done, _) = env.send_while_beating(multipart_post("/f/tok-1/submit", &fields, &[("plate_file", plate())])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "点检提交应收妥：{}", done.body);
    env.package_all();
    let mut hours = shift.to_vec();
    hours.extend_from_slice(&[("run", "6"), ("signer", "赵六")]);
    let (done, watermarks) = env.send_while_beating(multipart_post("/f/tok-1/hours", &hours, &[])).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "补工时应收妥：{}", done.body);
    assert_watermarks_not_past(&watermarks, env.received_at("hours"), "补工时");
    assert_eq!(env.in_flight_left(), 0);
}

#[tokio::test]
async fn 提交编号重发幂等_补发凭证() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit_full(&env, "", "0.5", &[("submit_id", "page-0001-abcd")], true).await;
    // 响应丢了（浏览器没拿到 Cookie），页面原样重发同一提交编号
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("submit_id", "page-0001-abcd"),
        ("signer", "张三"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let again = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", true).await;
    let body: serde_json::Value = serde_json::from_str(&again.body).expect("JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["receipt_url"].as_str(), Some(first.location.as_str()));
    assert!(again.cookies.iter().any(|c| c.starts_with("edit_2026-12-21_early=")), "补发修改凭证");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1);
    // 新凭证生效、旧凭证作废
    let new_cookie = again.cookie();
    assert!(get(&env.app, "/f/tok-1", &new_cookie).await.body.contains("id=\"fill-form\""));
    assert!(!get(&env.app, "/f/tok-1", &first.cookie()).await.body.contains("id=\"fill-form\""));
}

// ------------------------------------------------------------------ 工单 #79③：刷新后凭提交编号取回本班修改凭证

/// 页面生成的提交编号的样子（虚构的 UUID）：取回修改凭证只认这种够长的随机编号。
const SUBMIT_ID_PHONE_A: &str = "0f8b6c1e-5d2a-4c3b-9e7f-1a2b3c4d5e6f";
/// 另一个同样格式、但服务器没收过的编号。
const SUBMIT_ID_NEVER_SENT: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

/// 页面脚本取回修改凭证时发的请求：提交编号放在请求体里（不进地址）。
async fn recover_edit(app: &Router, token: &str, submit_id: &str, cookie: &str) -> Resp {
    let mut builder = Request::post(format!("/f/{token}/recover-edit")).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(app, builder.body(Body::from(format!("submit_id={submit_id}"))).expect("请求")).await
}

/// 没换到时的应答：不带凭证，内容只有一句「没换到」。
fn assert_not_recovered(answer: &Resp, why: &str) {
    assert_eq!(answer.status, StatusCode::OK, "{why}");
    assert_eq!(answer.body, r#"{"ok":false}"#, "{why}：没换到的应答一律相同，不说是哪一种");
    assert!(answer.cookies.is_empty(), "{why}：不发任何凭证");
}

/// 提交已收妥、响应丢了，操作者一刷新（不带凭证）落到补充上报页——这台手机凭自己那次提交的提交编号换回本班修改凭证。
#[tokio::test]
async fn t79_3_刷新后凭提交编号取回本班修改凭证() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit_full(&env, "", "0.5", &[("submit_id", SUBMIT_ID_PHONE_A)], true).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    // 响应丢了：浏览器没拿到凭证。刷新看到的是补充上报页，页面带着取回入口（提交编号不在页面里，在这台手机的草稿里）
    let refreshed = get(&env.app, "/f/tok-1", "").await;
    assert!(refreshed.body.contains("追加异常补充上报") && !refreshed.body.contains("id=\"fill-form\""));
    assert!(refreshed.body.contains("id=\"edit-recovery\"") && refreshed.body.contains("data-action=\"/f/tok-1/recover-edit\""));
    assert!(!refreshed.body.contains(SUBMIT_ID_PHONE_A), "提交编号不能出现在别的手机也看得到的页面里");

    let recovered = recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, "").await;
    assert_eq!(recovered.status, StatusCode::OK);
    let body: serde_json::Value = serde_json::from_str(&recovered.body).expect("JSON");
    assert_eq!(body["ok"], true);
    assert_eq!(body["receipt_url"].as_str(), Some(first.location.as_str()), "给的是那次提交的收据");
    assert_eq!(body["edit_url"].as_str(), Some("/f/tok-1?shift=2026-12-21.early"));
    let cookie_line = recovered.cookies.iter().find(|c| c.starts_with("edit_2026-12-21_early=")).expect("发下本班修改凭证");
    assert!(cookie_line.contains("HttpOnly") && cookie_line.contains("Path=/f/tok-1"), "凭证仍是页面脚本读不到、只随本设备地址发送的 Cookie");
    // 新凭证生效：改单页回来了；第一次那份没送到的旧凭证作废（与原页面重发补发凭证同一口径）
    let new_cookie = recovered.cookie();
    let edit_page = get(&env.app, "/f/tok-1", &new_cookie).await;
    assert!(edit_page.body.contains("id=\"fill-form\"") && edit_page.body.contains("name=\"confirm_modify\""));
    assert!(!get(&env.app, "/f/tok-1", &first.cookie()).await.body.contains("id=\"fill-form\""));
    // 已经拿着凭证再来换：照样说换到了，但不再换发（手里的凭证继续有效）
    let again = recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, &new_cookie).await;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&again.body).expect("JSON")["ok"], true);
    assert!(again.cookies.is_empty());
    assert!(get(&env.app, "/f/tok-1", &new_cookie).await.body.contains("id=\"fill-form\""));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1, "取回凭证不生成任何记录");
    // 落地页：收据页与改单页都带「已找回修改权」的提示位；收据页拿到此刻还能填的班次（清本机草稿时这些班次的留着）——
    // 09:30 时晚班（00:00–08:30）还在迟交护栏内，可选的是晚班与早班
    let receipt = get(&env.app, &first.location, "").await;
    assert!(receipt.body.contains("id=\"edit-recovered\" data-key=\"tok-1:fill:2026-12-21.early\""));
    assert!(receipt.body.contains("data-open-shifts=\"2026-12-21.night,2026-12-21.early\""));
    assert!(edit_page.body.contains("id=\"edit-recovered\" data-key=\"tok-1:fill:2026-12-21.early\""));
    // 首次填表页（本班还没有记录）没有这个提示位
    assert!(!get(&env.app, "/f/tok-1?shift=2026-12-21.night", "").await.body.contains("id=\"edit-recovered\""));
}

/// 取不回的各种情形一律当没有凭证处理，应答彼此一模一样。
#[tokio::test]
async fn t79_3_编号不对_别的设备_过了本班_都取不回() {
    let env = setup("2026-12-21T09:30:00+08:00");
    reapply(&env, "2026-12-12T08:00:00+08:00", |config| config.devices.push(device(10, "D-04", "tok-4", Some(1), "在用")));
    submit_full(&env, "", "0.5", &[("submit_id", SUBMIT_ID_PHONE_A)], true).await;

    assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_NEVER_SENT, "").await, "服务器没收过的编号");
    assert_not_recovered(&recover_edit(&env.app, "tok-1", "", "").await, "没带编号");
    assert_not_recovered(&recover_edit(&env.app, "tok-1", "..%2F..%2Fetc", "").await, "不像编号的东西");
    // 别的设备的码 + 这台设备的编号；这台设备的码 + 别的设备的编号
    assert_not_recovered(&recover_edit(&env.app, "tok-4", SUBMIT_ID_PHONE_A, "").await, "拿别的设备的二维码来换");
    let other_page = get(&env.app, "/f/tok-4", "").await;
    let open_id = hidden(&other_page.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("submit_id", SUBMIT_ID_NEVER_SENT),
        ("signer", "李四"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    assert_eq!(post(&env.app, "/f/tok-4/submit", &fields, &[("plate_file", plate())], "", false).await.status, StatusCode::SEE_OTHER);
    assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_NEVER_SENT, "").await, "别的设备那次提交的编号");
    // 不存在的二维码：与别的路由一样按无效码处理
    assert_eq!(recover_edit(&env.app, "tok-nobody", SUBMIT_ID_PHONE_A, "").await.status, StatusCode::NOT_FOUND);
    // 地址里带编号不算数（只认请求体；GET 没有这条路由）
    let in_query = send(&env.app, Request::post(format!("/f/tok-1/recover-edit?submit_id={SUBMIT_ID_PHONE_A}")).body(Body::empty()).expect("请求")).await;
    assert_not_recovered(&in_query, "编号放在地址里");
    assert_eq!(get(&env.app, &format!("/f/tok-1/recover-edit?submit_id={SUBMIT_ID_PHONE_A}"), "").await.status, StatusCode::METHOD_NOT_ALLOWED);

    // 过了本班：早班 16:30 下班、迟交护栏到 18:30，之后这一班已锁定，编号再对也不给
    *env.now.lock().expect("锁") = moment("2026-12-21T18:31:00+08:00");
    assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, "").await, "过了本班迟交护栏");
    // 护栏内（上一班仍可改）还换得回
    *env.now.lock().expect("锁") = moment("2026-12-21T18:29:00+08:00");
    let in_guard = recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, "").await;
    assert!(in_guard.cookies.iter().any(|c| c.starts_with("edit_2026-12-21_early=")), "迟交护栏内仍是可改的班次");
}

/// 只认点检提交、只认够长的随机编号；补充上报、免检申报的编号换不到凭证。
#[tokio::test]
async fn t79_3_短编号与别种记录的编号取不回() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 老浏览器生成不了随机编号时退回的短编号：原页面重发照旧认（#2），但不拿它换凭证
    submit_full(&env, "", "0.5", &[("submit_id", "page-0001-abcd")], true).await;
    assert_not_recovered(&recover_edit(&env.app, "tok-1", "page-0001-abcd", "").await, "不够长的编号");
    // 别的手机在本班的补充上报：它的编号换不到本班的修改凭证
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("submit_id", SUBMIT_ID_NEVER_SENT),
        ("signer", "赵六"),
        ("abnormal_11", "1"),
        ("note_11", "补报：主轴异响"),
    ];
    assert_eq!(post(&env.app, "/f/tok-1/supplement", &fields, &[], "", false).await.status, StatusCode::SEE_OTHER);
    assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_NEVER_SENT, "").await, "补充上报的编号");
}

/// 按来源的现有限额照常生效：同一来源对同一台设备换不到的次数记进「打开」计数，到了滑块阈值就不再给换（对的编号也不给），并留痕。
#[tokio::test]
async fn t79_3_反复试编号触发滑块阈值后一律不给换() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[("submit_id", SUBMIT_ID_PHONE_A)], true).await;
    let opens_before = count(&env, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'");
    // 默认阈值：同一 IP 同一台设备 10 分钟内「打开」30 次要过滑块
    let slider_threshold = ei_collector::guard::GuardSettings::default().ip_token_opens;
    for attempt in opens_before..slider_threshold {
        assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_NEVER_SENT, "").await, &format!("第 {attempt} 次试错"));
    }
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'"), slider_threshold, "每次没换到记一次");
    assert_not_recovered(&recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, "").await, "到了滑块阈值，对的编号也不给换");
    assert!(count(&env, "SELECT COUNT(*) FROM guard_events WHERE kind='触发滑块验证'") >= 1, "防滥用留痕页查得到");
    // 换到的那一次不记「打开」：过了窗口再来，凭对的编号换回
    *env.now.lock().expect("锁") = moment("2026-12-21T09:41:00+08:00");
    let later = recover_edit(&env.app, "tok-1", SUBMIT_ID_PHONE_A, "").await;
    assert!(later.cookies.iter().any(|c| c.starts_with("edit_2026-12-21_early=")));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'"), slider_threshold);
}

/// 工单 #79 顺带核实的小毛刺：提前给下一班填的表，在那一班开始之前改单时填「实际发现时间」——原来既不许早于那一班开始、
/// 又不许晚于现在，填什么都被退回。下界改为那一班最早可以开始填写的时刻（上班前的提前护栏开启时刻）。
#[tokio::test]
async fn t79_提前给下一班填的表_班前改单可以填实际发现时间() {
    // 15:45：早班（08:30–16:30）最后一小时，中班（16:30 起）已到提前护栏（15:30 起可提前填）
    let env = setup("2026-12-21T15:45:00+08:00");
    let submit = |cookie: String, extra: Vec<(&'static str, &'static str)>, with_plate: bool| {
        let app = env.app.clone();
        async move {
            let page = get(&app, "/f/tok-1?shift=2026-12-21.mid", &cookie).await;
            let open_id = hidden(&page.body, "open_id");
            let mut fields = vec![
                ("open_id", open_id.as_str()),
                ("biz_date", "2026-12-21"),
                ("shift_key", "mid"),
                ("signer", "张三"),
                ("status_11", "normal"),
                ("value_12", "0.5"),
                ("status_13", "normal"),
            ];
            fields.extend(extra);
            let files = if with_plate { vec![("plate_file", plate())] } else { vec![] };
            post(&app, "/f/tok-1/submit", &fields, &files, &cookie, false).await
        }
    };
    let first = submit(String::new(), vec![], true).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "提前给中班填的首版收妥");
    let cookie = first.cookie();
    // 16:10（中班还没开始）改单：发现时间 16:00 在「可以开始填」与「现在」之间，收下
    *env.now.lock().expect("锁") = moment("2026-12-21T16:10:00+08:00");
    let too_early = submit(cookie.clone(), vec![("confirm_modify", "1"), ("discovered_at", "2026-12-21T15:20")], false).await;
    assert_eq!(too_early.status, StatusCode::OK);
    assert!(too_early.body.contains("实际发现时间不能早于本班可以开始填写的时刻（12-21 15:30）"), "早于提前护栏开启时刻的仍不收，并说明下界");
    let in_future = submit(cookie.clone(), vec![("confirm_modify", "1"), ("discovered_at", "2026-12-21T16:20")], false).await;
    assert!(in_future.body.contains("实际发现时间不能晚于现在"));
    let accepted = submit(cookie.clone(), vec![("confirm_modify", "1"), ("discovered_at", "2026-12-21T16:00")], false).await;
    assert_eq!(accepted.status, StatusCode::SEE_OTHER, "班前改单填的发现时间落在可填时段内，应收下");
    let record: String = env
        .config
        .connect()
        .expect("连库")
        .query_row("SELECT payload_json FROM task_queue ORDER BY id DESC LIMIT 1", [], |row| row.get(0))
        .expect("最新一条打包任务");
    assert!(record.contains("\"discovered_at\":\"2026-12-21T16:00:00.000000+08:00\""), "发现时间原样记进记录");
}

#[tokio::test]
async fn 令牌每小时限额超限429并留痕() {
    let env = setup_with("2026-12-21T09:30:00+08:00", RateLimits { records_per_hour: 2, photos_per_hour: 30 });
    let first = submit_full(&env, "", "0.5", &[], true).await;
    let cookie = first.cookie();
    assert_eq!(submit_full(&env, &cookie, "0.5", &[("confirm_modify", "1")], false).await.status, StatusCode::SEE_OTHER);
    let third = submit_full(&env, &cookie, "0.5", &[("confirm_modify", "1")], false).await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(third.body.contains("每小时 2 次的上限") && third.body.contains("请 10:30 以后再交"), "超限提示写明几点以后可再交（厂区时间）");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM token_hits WHERE outcome='refused'"), 1);
    // 一小时后额度恢复
    *env.now.lock().expect("锁") = moment("2026-12-21T10:31:00+08:00");
    assert_eq!(submit_full(&env, &cookie, "0.5", &[("confirm_modify", "1")], false).await.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn 设备兜底_未绑模板_免检状态_临时试车() {
    let env = setup("2026-12-21T09:30:00+08:00");
    assert!(get(&env.app, "/f/tok-3", "").await.body.contains("尚未配置点检模板"));
    let exempt = get(&env.app, "/f/tok-2", "").await;
    assert!(exempt.body.contains("期间免检") && exempt.body.contains("临时试车点检") && !exempt.body.contains("id=\"fill-form\""));
    let trial = get(&env.app, "/f/tok-2?trial=1", "").await;
    assert!(trial.body.contains("id=\"fill-form\"") && trial.body.contains("name=\"trial\" value=\"1\""));
    let open_id = hidden(&trial.body, "open_id");
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("trial", "1"),
        ("signer", "试车员"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let ok = post(&env.app, "/f/tok-2/submit", &fields, &[("plate_file", plate())], "", false).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);
    let payload: String = env.config.connect().expect("连库").query_row("SELECT payload_json FROM task_queue", [], |r| r.get(0)).expect("查");
    assert!(payload.contains("\"trial_run\":true"));
    // 不带试车标记直接提交：明确告知不收
    let mut plain = fields.to_vec();
    plain.retain(|(k, _)| *k != "trial");
    let refused = post(&env.app, "/f/tok-2/submit", &plain, &[("plate_file", plate())], "", false).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn 免检申报收妥() {
    let env = setup("2026-12-21T09:30:00+08:00");
    assert!(get(&env.app, "/f/tok-1/exception", "").await.body.contains("本班免检申报"));
    let request = Request::post("/f/tok-1/exception")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("reason=%E5%81%9C%E6%9C%BA%E7%BB%B4%E4%BF%AE&detail=&declarer=%E5%BC%A0%E4%B8%89&submit_id=exc-flow-0001"))
        .expect("请求");
    let response = send(&env.app, request).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER, "免检申报收妥应 303 跳收据页防刷新重交");
    let receipt = get(&env.app, &response.location, "").await;
    assert!(receipt.body.contains("免检申报已提交"), "{}", receipt.body);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='exception'"), 1);
}

#[tokio::test]
async fn 后台一轮_切分封包_记录内容完整_心跳() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit_full(&env, "", "0.7", &[], true).await;
    let cookie = first.cookie();
    // 0.7（超限自动判异常）改成 0.5：正常↔异常互改须填原因
    let second = submit_full(&env, &cookie, "0.5", &[("confirm_modify", "1"), ("edit_reason", "看错表了")], false).await;
    assert_eq!(second.status, StatusCode::SEE_OTHER);
    let mut connection = env.config.connect().expect("连库");
    // 每包最多 1 条：两条记录切成两个包
    let written = package_pending(&env.config, &mut connection, &FixedPackSettings { records: 10, bytes: 1 }).expect("封包");
    assert_eq!(written, 2);
    let packages = ferry_package::list_ready_packages(&env.config.ferry_outbox);
    assert_eq!(packages.len(), 2);
    let mut versions = Vec::new();
    for name in &packages {
        let data = std::fs::read(env.config.ferry_outbox.join(name)).expect("读包");
        let (header, payload) = ferry_package::open_package(name, &data, PASS, &INBOUND_KINDS).expect("解包");
        assert_eq!(header.kind, "batch");
        let batch: BatchPayload = serde_json::from_value(payload).expect("batch");
        for value in batch.records {
            let Record::Submission { data, .. } = serde_json::from_value::<Record>(value).expect("记录") else { panic!("应为点检提交") };
            if data.version == 1 {
                assert_eq!(data.plate_photo.as_ref().and_then(|p| p.bytes()), Some(plate()));
                assert!(data.results.iter().any(|r| r.item_id == 12 && r.status == "abnormal" && r.auto_abnormal));
                assert_eq!((data.template_id, data.template_version, data.device_id), (1, 2, 7));
            } else {
                assert!(data.plate_photo.is_none());
            }
            versions.push(data.version);
        }
    }
    versions.sort();
    assert_eq!(versions, vec![1, 2]);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE packaged_at IS NULL"), 0);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM task_queue WHERE state='done'"), 2);
    assert!(std::fs::read_dir(env.config.spool_dir()).expect("暂存区").next().is_none(), "封包后暂存照片已删");
    // 收据页显示已打包
    assert!(get(&env.app, &first.location, "").await.body.contains("已加密打包"));
    // 心跳
    send_heartbeat(&env.config, &mut connection).expect("心跳");
    let heartbeat = ferry_package::list_ready_packages(&env.config.ferry_outbox).into_iter().find(|n| n.contains("_heartbeat_")).expect("有心跳包");
    let data = std::fs::read(env.config.ferry_outbox.join(&heartbeat)).expect("读包");
    let (_, payload) = ferry_package::open_package(&heartbeat, &data, PASS, &INBOUND_KINDS).expect("解包");
    let beat: HeartbeatPayload = serde_json::from_value(payload).expect("心跳");
    assert_eq!(beat.unpacked_records, 0);
}

#[test]
fn 配置包导入_只收更新的() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let mut connection = env.config.connect().expect("连库");
    let write = |config: &ConfigPayload| {
        let (_, name, data) = ferry_package::build_package(Kind::Config, &serde_json::to_value(config).expect("JSON"), PASS, Utc::now());
        ferry_package::write_atomically(&env.config.config_inbox, &name, &data).expect("写包");
    };
    let mut newer = sample_config("2026-12-12T08:00:00+08:00");
    newer.devices[0].name = "新名称".into();
    write(&newer);
    assert_eq!(import_config_packages(&env.config, &mut connection).expect("导入"), 1);
    let mut older = sample_config("2026-12-01T08:00:00+08:00");
    older.devices[0].name = "旧名称".into();
    write(&older);
    assert_eq!(import_config_packages(&env.config, &mut connection).expect("导入"), 0);
    let name: String = connection.query_row("SELECT name FROM devices WHERE device_id=7", [], |r| r.get(0)).expect("查");
    assert_eq!(name, "新名称");
    assert!(ferry_package::list_ready_packages(&env.config.config_inbox).is_empty(), "处理过的包都移走了");
    // 篡改包进隔离区
    std::fs::create_dir_all(&env.config.config_inbox).expect("建目录");
    std::fs::write(env.config.config_inbox.join("x_config_bad.pkg"), b"garbage").expect("写");
    assert_eq!(import_config_packages(&env.config, &mut connection).expect("导入"), 0);
    assert!(env.config.data_dir.join("config-rejected").join("x_config_bad.pkg").is_file());
}

// ------------------------------------------------------------------ #21 收官补遗批

/// 主系统重发一份配置包（比当前新），按需改快捷标签与补充上报开关。
fn reapply(env: &Env, generated_at: &str, change: impl FnOnce(&mut ConfigPayload)) {
    let mut payload = sample_config(generated_at);
    change(&mut payload);
    let mut connection = env.config.connect().expect("连库");
    assert!(apply_config(&mut connection, &payload).expect("导入配置"), "比本地新的配置包应当应用");
}

#[tokio::test]
async fn 工单21_快捷标签以配置包为准_没维护的事业部沿用初始默认() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 主系统还没维护：沿用初始默认（COLLECTOR_FAULT_TAGS 未设时为内置默认）
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("data-tag=\"漏油\""), "没维护时应显示初始默认标签");
    // 设备员在主系统维护了本事业部的标签：配置包送到后以配置包为准
    reapply(&env, "2026-12-11T09:00:00+08:00", |p| {
        p.fault_tags = vec![ConfigFaultTags { division: "精密加工事业部".into(), tags: vec!["油位低".into(), "皮带松".into()] }];
    });
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("data-tag=\"油位低\"") && page.body.contains("data-tag=\"皮带松\""));
    assert!(!page.body.contains("data-tag=\"漏油\""), "维护过以后不再混入初始默认");
    // 别的事业部维护了、本事业部没维护：本事业部仍沿用初始默认
    reapply(&env, "2026-12-11T10:00:00+08:00", |p| {
        p.fault_tags = vec![ConfigFaultTags { division: "重型装配事业部".into(), tags: vec!["液压渗漏".into()] }];
    });
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("data-tag=\"漏油\"") && !page.body.contains("液压渗漏"));
    // 维护成空清单：明确不用快捷标签，标签按钮整排不出
    reapply(&env, "2026-12-11T11:00:00+08:00", |p| {
        p.fault_tags = vec![ConfigFaultTags { division: "精密加工事业部".into(), tags: vec![] }];
    });
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(!page.body.contains("data-tag="), "空清单 = 不显示快捷标签");
}

#[tokio::test]
async fn 工单21_补充上报开关关_入口隐藏_直接访问拦下_已收记录照看() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[], true).await;
    // 开着时先补报一条，作为「已有的异常补充上报」
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(other.body.contains("id=\"supplement-form\""));
    let open_id = hidden(&other.body, "open_id");
    let base = [("open_id", open_id.as_str()), ("biz_date", "2026-12-21"), ("shift_key", "early"), ("signer", "赵六")];
    let mut fields = base.to_vec();
    fields.extend_from_slice(&[("abnormal_11", "1"), ("note_11", "补报：主轴异响")]);
    let ok = post(&env.app, "/f/tok-1/supplement", &fields, &[], "", false).await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER);

    // 主系统关掉模块，配置包送到
    reapply(&env, "2026-12-11T09:00:00+08:00", |p| p.abnormal_report_enabled = ConfigAbnormalReport::Whole(false));
    // 另一部手机再扫：没有补充上报表单，只有说明
    let other = get(&env.app, "/f/tok-1", "").await;
    assert_eq!(other.status, StatusCode::OK);
    assert!(!other.body.contains("id=\"supplement-form\"") && !other.body.contains("id=\"fill-form\""));
    assert!(other.body.contains("暂未开通「异常补充上报」"));
    // 直接打开 / 直接提交补充上报：403 拦下并提示
    let page = get(&env.app, "/f/tok-1/supplement", "").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(page.body.contains("暂未开通「异常补充上报」"));
    let mut again = base.to_vec();
    again.extend_from_slice(&[("abnormal_12", "1"), ("note_12", "再补一条")]);
    let refused = post(&env.app, "/f/tok-1/supplement", &again, &[], "", false).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    let refused = post(&env.app, "/f/tok-1/supplement", &again, &[], "", true).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(refused.body.contains("\"final\":true"), "页面脚本据此不再重试");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='supplement'"), 1, "关着时一条也没收");
    // 无凭证直接改单的冲突提示不再引导去补充上报
    let conflict = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("signer", "赵六"),
        ("confirm_modify", "1"),
        ("status_11", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    let conflict = post(&env.app, "/f/tok-1/submit", &conflict, &[], "", true).await;
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    assert!(conflict.body.contains("暂未开通") && !conflict.body.contains("改用「追加异常补充上报」"));
    // 已收下的补充上报：收据、本机记录照常可看
    let receipt = get(&env.app, &ok.location, "").await;
    assert_eq!(receipt.status, StatusCode::OK);
    assert!(receipt.body.contains("补报：主轴异响"));
    let history = get(&env.app, "/f/tok-1/history", "").await;
    assert!(history.body.contains("本班异常补充上报") && history.body.contains("补报：主轴异响"));

    // 再打开：入口回来（同一网络出口短时间操作多了会先要滑块，补报全链路已在上面和「无凭证终端只能补充上报」用例里测过）
    reapply(&env, "2026-12-11T10:00:00+08:00", |p| p.abnormal_report_enabled = ConfigAbnormalReport::Whole(true));
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(other.body.contains("id=\"supplement-form\""));
}

#[tokio::test]
async fn 工单21_老版本配置包没有开关键_补充上报按关() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[], true).await;
    // #21 之前的主系统发出的配置包没有这两个键：解析为空标签清单 + 开关关
    let mut value = serde_json::to_value(sample_config("2026-12-11T09:00:00+08:00")).expect("转 JSON");
    let object = value.as_object_mut().expect("对象");
    object.remove("fault_tags");
    object.remove("abnormal_report_enabled");
    let payload: ConfigPayload = serde_json::from_value(value).expect("老格式也能解析");
    let mut connection = env.config.connect().expect("连库");
    assert!(apply_config(&mut connection, &payload).expect("导入"));
    let page = get(&env.app, "/f/tok-1/supplement", "").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    let fill = get(&env.app, "/f/tok-1", "").await;
    assert!(fill.body.contains("暂未开通"));
}

#[tokio::test]
async fn 工单35_补充上报开关按事业部_开的事业部有入口_关的隐藏且直接访问拦下() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[], true).await;
    let open_id = hidden(&get(&env.app, "/f/tok-1", "").await.body, "open_id");
    let switches = |pairs: &[(&str, bool)]| {
        ConfigAbnormalReport::ByDivision(pairs.iter().map(|(d, e)| ConfigDivisionSwitch { division: (*d).into(), enabled: *e }).collect())
    };
    // 新主系统发来按事业部的清单：本设备（精密加工）关、重型装配开 → 本设备入口隐藏、直接访问 403
    reapply(&env, "2026-12-11T09:00:00+08:00", |p| p.abnormal_report_enabled = switches(&[("精密加工事业部", false), ("重型装配事业部", true)]));
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(!other.body.contains("id=\"supplement-form\"") && other.body.contains("暂未开通「异常补充上报」"));
    let page = get(&env.app, "/f/tok-1/supplement", "").await;
    assert_eq!(page.status, StatusCode::FORBIDDEN);
    assert!(page.body.contains("暂未开通「异常补充上报」"));
    let fields = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("signer", "赵六"),
        ("abnormal_11", "1"),
        ("note_11", "补报：主轴异响"),
    ];
    let refused = post(&env.app, "/f/tok-1/supplement", &fields, &[], "", true).await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='supplement'"), 0);
    // 清单里没有本事业部（新事业部）= 关
    reapply(&env, "2026-12-11T10:00:00+08:00", |p| p.abnormal_report_enabled = switches(&[("重型装配事业部", true)]));
    assert_eq!(get(&env.app, "/f/tok-1/supplement", "").await.status, StatusCode::FORBIDDEN);
    // 同一份清单，设备划到开着的事业部：入口出现
    reapply(&env, "2026-12-11T11:00:00+08:00", |p| {
        p.abnormal_report_enabled = switches(&[("精密加工事业部", false), ("重型装配事业部", true)]);
        p.devices[0].division = "重型装配事业部".into();
    });
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(other.body.contains("id=\"supplement-form\""), "开着的事业部有补充上报入口");
    // 本事业部打开：入口出现
    reapply(&env, "2026-12-11T12:00:00+08:00", |p| p.abnormal_report_enabled = switches(&[("精密加工事业部", true)]));
    let other = get(&env.app, "/f/tok-1", "").await;
    assert!(other.body.contains("id=\"supplement-form\""));
}

// ------------------------------------------------------------------ #62 手机端防错

/// 填表字段（#62 用例共用）：11 项的结论与说明可变，其余固定。
fn retry_fields<'a>(open_id: &'a str, submit_id: &'a str, status_11: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("open_id", open_id),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("submit_id", submit_id),
        ("signer", "张三"),
        ("status_11", status_11),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    fields.extend_from_slice(extra);
    fields
}

#[tokio::test]
async fn t62_1_回执丢了又改过内容再重试_不冒充成功_确认后按修改入库() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let first = retry_fields(&open_id, "page-0001-abcd", "normal", &[]);
    let lost = post(&env.app, "/f/tok-1/submit", &first, &[("plate_file", plate())], "", true).await;
    assert!(lost.body.contains("\"ok\":true"), "{}", lost.body);

    // 操作者没看到回执，把第 11 项改成异常再点重试：编号没变、内容变了
    let changed = retry_fields(&open_id, "page-0001-abcd", "abnormal", &[("note_11", "主轴异响")]);
    let answer = post(&env.app, "/f/tok-1/submit", &changed, &[("plate_file", plate())], "", true).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    let body: serde_json::Value = serde_json::from_str(&answer.body).expect("JSON");
    assert_eq!((body["ok"].as_bool(), body["content_changed"].as_bool(), body["confirm_modify"].as_bool()), (Some(false), Some(true), Some(true)));
    assert!(body["problem"].as_str().unwrap().contains("改过的内容还没有保存"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1, "没确认之前不落库");
    let cookie = answer.cookie();
    assert!(cookie.contains("edit_2026-12-21_early="), "补发修改凭证，否则接下来改不了");

    // 页面换新编号、按修改提交：没填原因拦下；填了才存成第 2 版，异响进打包任务
    let confirm = retry_fields(&open_id, "page-0002-abcd", "abnormal", &[("note_11", "主轴异响"), ("confirm_modify", "1")]);
    let no_reason = post(&env.app, "/f/tok-1/submit", &confirm, &[("plate_file", plate())], &cookie, true).await;
    assert!(no_reason.body.contains("请填写修改原因"), "{}", no_reason.body);
    let mut with_reason = confirm.clone();
    with_reason.push(("edit_reason", "漏听了异响"));
    let saved = post(&env.app, "/f/tok-1/submit", &with_reason, &[("plate_file", plate())], &cookie, true).await;
    assert!(saved.body.contains("\"ok\":true"), "{}", saved.body);
    assert_eq!(count(&env, "SELECT MAX(version) FROM records WHERE record_kind='submission'"), 2);
    let task: String =
        env.config.connect().expect("连库").query_row("SELECT payload_json FROM task_queue ORDER BY id DESC LIMIT 1", [], |r| r.get(0)).expect("查");
    assert!(task.contains("主轴异响") && task.contains("漏听了异响"));
}

#[tokio::test]
async fn t62_1_只换一张照片也算改过内容() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let fields = retry_fields(&open_id, "page-0001-abcd", "normal", &[]);
    let first = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", plate())], "", true).await;
    assert!(first.body.contains("\"ok\":true"));
    let other_photo = ei_core::photo::sample_jpeg(77, None);
    let answer = post(&env.app, "/f/tok-1/submit", &fields, &[("plate_file", other_photo)], "", true).await;
    assert!(answer.body.contains("\"content_changed\":true"), "{}", answer.body);
}

#[tokio::test]
async fn t62_1_补充上报改过内容再重试_不冒充成功() {
    let env = setup("2026-12-21T09:30:00+08:00");
    submit_full(&env, "", "0.5", &[], true).await;
    let page = get(&env.app, "/f/tok-1", "").await;
    let open_id = hidden(&page.body, "open_id");
    let base = [
        ("open_id", open_id.as_str()),
        ("biz_date", "2026-12-21"),
        ("shift_key", "early"),
        ("submit_id", "supp-0001-abcd"),
        ("signer", "赵六"),
        ("abnormal_11", "1"),
    ];
    let with_note = |note: &'static str| {
        let mut fields = base.to_vec();
        fields.push(("note_11", note));
        fields
    };
    assert!(post(&env.app, "/f/tok-1/supplement", &with_note("异响"), &[], "", true).await.body.contains("\"ok\":true"));
    assert!(post(&env.app, "/f/tok-1/supplement", &with_note("异响"), &[], "", true).await.body.contains("\"ok\":true"), "原样重发照旧幂等");
    let changed = post(&env.app, "/f/tok-1/supplement", &with_note("异响、漏油"), &[], "", true).await;
    assert_eq!(changed.status, StatusCode::CONFLICT);
    assert!(changed.body.contains("\"content_changed\":true") && changed.body.contains("上一次补充上报其实已经收妥"), "{}", changed.body);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='supplement'"), 1);
}

#[tokio::test]
async fn t62_2_免检申报跨班提交_不落库并说明_重新确认才记到新的一班() {
    let env = setup("2026-12-21T16:28:00+08:00");
    let page = get(&env.app, "/f/tok-1/exception", "").await.body;
    assert_eq!((hidden(&page, "biz_date").as_str(), hidden(&page, "shift_key").as_str()), ("2026-12-21", "early"));
    let declare = |page: &str| {
        let form = format!(
            "submit_id={}&biz_date={}&shift_key={}&reason=停机维修&declarer=王工",
            hidden(page, "submit_id"),
            hidden(page, "biz_date"),
            hidden(page, "shift_key")
        );
        Request::post("/f/tok-1/exception").header(header::CONTENT_TYPE, "application/x-www-form-urlencoded").body(Body::from(form)).expect("请求")
    };
    *env.now.lock().expect("锁") = moment("2026-12-21T16:31:00+08:00");
    let crossed = send(&env.app, declare(&page)).await;
    assert_eq!(crossed.status, StatusCode::OK);
    assert!(crossed.body.contains("这次没有提交") && crossed.body.contains("早班") && crossed.body.contains("中班"), "{}", crossed.body);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 0, "跨班的不落库");
    assert_eq!(hidden(&crossed.body, "shift_key"), "mid", "页面已换成现在这一班");
    let confirmed = send(&env.app, declare(&crossed.body)).await;
    assert_eq!(confirmed.status, StatusCode::SEE_OTHER);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE shift_key='mid' AND record_kind='exception'"), 1);
}

/// #88 ①：同一部手机换个浏览器（没有修改凭证）时不再说「用另一部手机提交」，把几种情形都说到、说清去哪儿改。
/// #88 ⑥：两种填表页的草稿键都以「业务日.班次」结尾，页面脚本靠它认出早就过去的班次的草稿并清掉。
#[tokio::test]
async fn 工单88_没有修改凭证时说清去哪改_草稿键带班次日期() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("data-draft-key=\"tok-1:fill:2026-12-21.early\""));
    assert!(page.body.contains("DRAFT_KEEP_DAYS=7"));
    submit_full(&env, "", "0.5", &[], true).await;
    let page = get(&env.app, "/f/tok-1", "").await;
    assert!(page.body.contains("data-draft-key=\"tok-1:supplement:2026-12-21.early\""));
    assert!(page.body.contains("提交过") && page.body.contains("换了手机、换了浏览器或清过浏览器数据都改不了"));
    assert!(!page.body.contains("另一部手机提交"));
}
