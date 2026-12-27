//! #20 三期采集端块流程测试：从 HTTP 入口驱动（与手机走同一条路），覆盖 #12 采集端逐条对齐的服务端可测部分
//! （兜底 409、改「正常」须勾确认、收据页连扫与完成台数标记、最近姓名快捷切换标记、吸顶核对条与 3 步引导卡、改单预填）、
//! #9 分级滑块（触发 / 验证 / 放行、题目绑定 IP、交接班不误触发）、运维页口令、本机记录页范围与例行清理。
//!
//! 时间口径：网页时钟一律注入固定时刻（厂区 +08:00），断言不依赖跑测时的真实钟点；例行清理里「暂存目录闲置多久」
//! 按目录修改时间比，那一处以真实此刻为基准做相对比较（不依赖钟点与时区）。
//! 手机出口 IP 用请求扩展里的 ConnectInfo 模拟（与生产 into_make_service_with_connect_info 同一来源）。

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use chrono::Duration;
use ei_collector::guard::GuardSettings;
use ei_collector::ops::{SiteOptions, run_housekeeping};
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::apply_config;
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::{FactoryTime, factory_now, moment_text, parse_moment};
use ei_core::contract::*;
use http_body_util::BodyExt;
use rusqlite::params;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const OPS_KEY: &str = "test-ops-key";
const PHONE_IP: &str = "10.0.0.5";
const OTHER_IP: &str = "10.2.2.2";
const BOUNDARY: &str = "----ticket20Boundary";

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

fn device(id: i64, code: &str, token: &str, template: Option<i64>, status: &str, open: Vec<ConfigOpenItem>) -> ConfigDevice {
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
        status_until: if status == "封存" { "2027-01-31".into() } else { String::new() },
        recent_shifts: vec![],
        open_abnormal_items: open,
    }
}

fn sample_config() -> ConfigPayload {
    let open = ConfigOpenItem { item_id: 11, item_name: "主轴运转声音".into(), opened_at: "2026-12-20T10:00:00+08:00".into() };
    ConfigPayload {
        generated_at: "2026-12-11T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 2,
            items: vec![
                item(11, 1, "主轴系统", "主轴运转声音", "check", None, false),
                item(14, 2, "主轴系统", "主轴润滑油位", "check", None, false),
                item(12, 3, "液压系统", "液压系统油压", "numeric", Some((0.4, 0.6)), false),
                item(13, 4, "安全装置", "急停按钮功能", "check", None, true),
            ],
        }],
        devices: vec![
            device(7, "D-01", "tok-1", Some(1), "在用", vec![open]),
            device(8, "D-02", "tok-2", Some(1), "封存", vec![]),
            device(9, "D-03", "tok-3", None, "在用", vec![]),
            device(10, "D-04", "tok-4", Some(1), "在用", vec![]),
        ],
        revoked_tokens: vec![],
        // #21：现有用例按「补充上报已打开、快捷标签未在主系统维护」的部署来测；关着的情形见 flows.rs 的 #21 用例
        fault_tags: vec![],
        abnormal_report_enabled: ei_core::contract::ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

fn setup_with(now: &str, options: SiteOptions) -> Env {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: "test-pass".into(),
        bind: "127.0.0.1:0".into(),
    };
    let clock_time = Arc::new(Mutex::new(moment(now)));
    let shared = clock_time.clone();
    let clock: Clock = Arc::new(move || *shared.lock().expect("时钟锁"));
    let upload = ei_collector::form::UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let rate = RateLimits { records_per_hour: 12, photos_per_hour: 30 };
    let state = AppState::with_options(config.clone(), clock, upload, rate, options).expect("建状态");
    let mut connection = config.connect().expect("连库");
    apply_config(&mut connection, &sample_config()).expect("导入配置");
    Env { _dir: dir, config, now: clock_time, app: ei_collector::router(state) }
}

fn options() -> SiteOptions {
    SiteOptions { guard: GuardSettings::default(), ops_key: OPS_KEY.into(), in_page_camera: false, secure_cookies: false }
}

fn setup(now: &str) -> Env {
    setup_with(now, options())
}

struct Resp {
    status: StatusCode,
    body: String,
    location: String,
    cookies: Vec<String>,
}

impl Resp {
    fn cookie(&self) -> String {
        self.cookies.iter().map(|c| c.split(';').next().unwrap_or_default().to_string()).collect::<Vec<_>>().join("; ")
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("JSON 应答")
    }
}

/// 发一个请求；ip 为手机出口 IP（放进 ConnectInfo）。
async fn send(app: &Router, mut request: Request<Body>, ip: &str) -> Resp {
    let addr: SocketAddr = format!("{ip}:40000").parse().expect("地址");
    request.extensions_mut().insert(ConnectInfo(addr));
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let location = response.headers().get(header::LOCATION).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let cookies = response.headers().get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()).map(String::from).collect();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body, location, cookies }
}

async fn get(app: &Router, path: &str, cookie: &str, ip: &str) -> Resp {
    let mut builder = Request::get(path);
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    send(app, builder.body(Body::empty()).expect("请求"), ip).await
}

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

async fn post(app: &Router, path: &str, fields: &[(&str, &str)], files: &[(&str, Vec<u8>)], cookie: &str, json_mode: bool, ip: &str) -> Resp {
    let mut builder = Request::post(path).header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"));
    if !cookie.is_empty() {
        builder = builder.header(header::COOKIE, cookie);
    }
    if json_mode {
        builder = builder.header("X-Submit-Mode", "async");
    }
    send(app, builder.body(Body::from(multipart(fields, files))).expect("请求"), ip).await
}

fn hidden(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面里没有 {name}")) + marker.len();
    page[start..].split('"').next().unwrap_or_default().to_string()
}

fn plate() -> Vec<u8> {
    ei_core::photo::sample_jpeg(1, Some(&moment("2026-12-21T09:20:00+08:00")))
}

/// 打开某台设备的填表页并按页面隐藏字段提交一份全部正常的点检（extra 覆盖/追加字段）。
async fn submit(env: &Env, token: &str, cookie: &str, ip: &str, extra: &[(&str, &str)], with_plate: bool, json_mode: bool) -> Resp {
    let page = get(&env.app, &format!("/f/{token}"), cookie, ip).await;
    assert_eq!(page.status, StatusCode::OK, "填表页应能打开：{}", page.body.chars().take(200).collect::<String>());
    let (open_id, biz_date, shift_key) = (hidden(&page.body, "open_id"), hidden(&page.body, "biz_date"), hidden(&page.body, "shift_key"));
    let mut fields: Vec<(&str, &str)> = vec![
        ("open_id", open_id.as_str()),
        ("biz_date", biz_date.as_str()),
        ("shift_key", shift_key.as_str()),
        ("signer", "张三"),
        ("status_11", "normal"),
        ("status_14", "normal"),
        ("value_12", "0.5"),
        ("status_13", "normal"),
    ];
    for (key, value) in extra {
        fields.retain(|(k, _)| k != key);
        fields.push((key, value));
    }
    let files = if with_plate { vec![("plate_file", plate())] } else { vec![] };
    post(&env.app, &format!("/f/{token}/submit"), &fields, &files, cookie, json_mode, ip).await
}

fn count(env: &Env, sql: &str) -> i64 {
    env.config.connect().expect("连库").query_row(sql, [], |row| row.get(0)).expect("查询")
}

fn join_cookies(parts: &[&str]) -> String {
    parts.iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("; ")
}

/// 拖动轨迹：7 个采样点、全程 0.6 秒、一路挪到 target（像人拖的）。
fn human_trail(target: f64) -> String {
    let points: Vec<Value> = (0..7).map(|i| serde_json::json!([i * 100, target * f64::from(i) / 6.0])).collect();
    serde_json::to_string(&points).expect("轨迹")
}

// ------------------------------------------------------------------ #12 采集端逐条对齐

/// #12 第 3、4、5、6、7、12、13 条在填表页上的标记：吸顶核对条、动作顺序 ①②③④ 与铭牌「已暂存」提示、
/// 3 步引导卡与微信引导（排队弹）、数值框 inputmode=decimal 且单位在框旁、故障照缩略图位与快捷标签、最近姓名快捷切换、本机记录入口。
#[tokio::test]
async fn 填表页_吸顶核对条_动作顺序_引导卡与易用性标记() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-4", "", PHONE_IP).await.body;
    assert!(page.contains(r#"id="device-bar""#) && page.contains("D-04") && page.contains("精密加工事业部｜班组：甲班组"));
    let order: Vec<usize> = ["确认班次", "拍设备标识牌（铭牌）照片", "逐项点检", "点检人签名"]
        .iter()
        .map(|mark| page.find(mark).unwrap_or_else(|| panic!("缺少步骤「{mark}」")))
        .collect();
    assert!(order.windows(2).all(|w| w[0] < w[1]), "动作顺序须为 ①确认班次 → ②拍铭牌 → ③逐项点检 → ④签名提交");
    assert!(page.contains(r#"id="plate-saved""#) && page.contains("已暂存在这部手机上"));
    assert!(page.contains(r#"id="first-guide""#) && page.contains("3 步填完点检") && page.contains("跳过，以后不再显示"));
    assert!(page.contains(r#"id="wechat-guide""#) && page.contains("WECHAT_TIP_REPEAT_DAYS=7"));
    assert!(page.contains(r#"inputmode="decimal""#) && page.contains(r#"<span class="unit">MPa</span>"#));
    assert!(page.contains("data-fault-photos") && page.contains("删除这张") && page.contains(r#"name="fault_14_3""#));
    assert!(page.contains(r#"data-tag="漏油""#) && page.contains(r#"data-tag="缺件""#));
    assert!(page.contains(r#"id="signer-chips""#) && page.contains("recent_signers"));
    assert!(page.contains("/f/tok-4/history"));
    // 网页内直拍关着（测试夹具显式设关；部署默认开见 网页内直拍开关_不设为开_设0为关）
    assert!(!page.contains("inpage-cam") && !page.contains("网页内直拍"));
    // 收据页、补充上报页、免检申报页同样有吸顶核对条；补充上报与免检申报的签名栏也有最近姓名快捷切换
    let exception = get(&env.app, "/f/tok-4/exception", "", PHONE_IP).await.body;
    assert!(exception.contains(r#"id="device-bar""#) && exception.contains(r#"id="signer-chips""#));
}

/// #12 第 2 条：「本组全部正常」只覆盖打勾/文字项；整组都是数值项、关键安全项或有未关闭异常的项时不出按钮并说明。
#[tokio::test]
async fn 本组全部正常_不可一键的组不出按钮并说明() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-4", "", PHONE_IP).await.body;
    // 主轴系统组（两个打勾项）有按钮；液压系统（数值项）与安全装置（关键安全项）两组没有按钮、写明须逐项确认
    assert_eq!(page.matches(r#"class="plain group-ok""#).count(), 1);
    assert_eq!(page.matches("本组都是数值项、关键安全项或有未关闭异常的项").count(), 2);
    assert!(page.contains(r#"data-name="急停按钮功能" data-quick="0" data-why="关键安全项""#));
    assert!(page.contains(r#"data-name="液压系统油压" data-quick="0" data-why="数值项""#));
}

/// #12 第 1 条：未关闭异常接班高亮、本班首次填写预选「异常」；改报「正常」不勾「确认已修好」服务端不收，勾了才收。
#[tokio::test]
async fn 未关闭异常_高亮预选_改正常不勾确认不收() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let page = get(&env.app, "/f/tok-1", "", PHONE_IP).await.body;
    assert!(page.contains(r#"id="open-abnormal-summary""#) && page.contains("接班请留意"));
    assert!(page.contains("上一班报异常：主轴运转声音") && page.contains("confirm_recovered_11"));
    assert!(page.contains(r#"name="status_11" value="abnormal" checked"#), "有未关闭异常的项预选「异常」");
    assert!(page.contains(r#"data-open-abnormal="12-20 10:00 起"#));
    let refused = submit(&env, "tok-1", "", PHONE_IP, &[], true, false).await;
    assert!(refused.body.contains("确认已修好") && refused.body.contains("上一班报的异常还没关闭"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 0, "不勾确认不收");
    let accepted = submit(&env, "tok-1", "", PHONE_IP, &[("confirm_recovered_11", "1")], true, false).await;
    assert_eq!(accepted.status, StatusCode::SEE_OTHER);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1);
}

/// #12 第 8 条：未绑模板只提示不出空表、提交 409；闲置/封存/停运展示状态与起止期，常规提交 409，「临时试车点检」可交。
#[tokio::test]
async fn 兜底态_未绑模板与免检状态提交409_临时试车可交() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let no_template = get(&env.app, "/f/tok-3", "", PHONE_IP).await.body;
    assert!(no_template.contains("尚未配置点检模板") && no_template.contains(r#"id="device-bar""#) && !no_template.contains("fill-form"));
    let fields = [("signer", "张三"), ("biz_date", "2026-12-21"), ("shift_key", "early")];
    let refused = post(&env.app, "/f/tok-3/submit", &fields, &[], "", false, PHONE_IP).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert!(refused.body.contains("尚未配置点检模板"));
    let exempt = get(&env.app, "/f/tok-2", "", PHONE_IP).await.body;
    assert!(exempt.contains("本设备当前「封存」，期间免检") && exempt.contains("2026-12-01 起") && exempt.contains("至 <b>2027-01-31</b>"));
    assert!(exempt.contains("/f/tok-2?trial=1") && exempt.contains("临时试车点检"));
    let refused = post(&env.app, "/f/tok-2/submit", &fields, &[], "", true, PHONE_IP).await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.json()["final"], true);
    // 临时试车：打开 ?trial=1 的表照常提交
    let page = get(&env.app, "/f/tok-2?trial=1", "", PHONE_IP).await.body;
    assert!(page.contains("devbar trial") && page.contains(r#"name="trial" value="1""#));
    let fields = [
        ("open_id", hidden(&page, "open_id")),
        ("biz_date", hidden(&page, "biz_date")),
        ("shift_key", hidden(&page, "shift_key")),
        ("trial", "1".into()),
        ("signer", "张三".into()),
        ("status_11", "normal".into()),
        ("status_14", "normal".into()),
        ("value_12", "0.5".into()),
        ("status_13", "normal".into()),
    ];
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let accepted = post(&env.app, "/f/tok-2/submit", &fields, &[("plate_file", plate())], "", false, PHONE_IP).await;
    assert_eq!(accepted.status, StatusCode::SEE_OTHER);
    assert!(accepted.location.ends_with("?trial=1"));
}

/// #12 第 5 条：收据页大号「继续扫下一台」（只认本系统设备码，不支持时给扫一扫指引）+「本班这部手机已完成 N 台」；
/// 第 12 条：提交成功即记下本机已有提交（之后不再弹 3 步引导卡）。台数按这部手机本班收妥的设备去重，存在手机浏览器里。
#[tokio::test]
async fn 收据页_继续扫下一台_已完成台数_本机已有提交标记() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let response = submit(&env, "tok-4", "", PHONE_IP, &[], true, false).await;
    assert_eq!(response.status, StatusCode::SEE_OTHER);
    let receipt = get(&env.app, &response.location, "", PHONE_IP).await.body;
    assert!(receipt.contains("提交成功") && receipt.contains(r#"id="device-bar""#));
    assert!(receipt.contains(r#"id="scan-next""#) && receipt.contains("继续扫下一台"));
    assert!(receipt.contains("BarcodeDetector") && receipt.contains(r"/^\/f\/[^\/]+$/"), "网页内扫码只认本系统的设备码");
    assert!(receipt.contains(r#"id="scan-tip""#) && receipt.contains("微信「扫一扫」"));
    assert!(receipt.contains("本班这部手机已完成") && receipt.contains(r#"id="done-number""#));
    assert!(receipt.contains(r#"data-shift="2026-12-21.early""#) && receipt.contains(r#"data-code="D-04""#));
    assert!(receipt.contains("first_submit_done"));
}

/// 改单（持凭证的原手机）预填本班上一版的签名与逐项结论、实测值、说明，不用从头重填。
#[tokio::test]
async fn 改单预填上一版内容() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit(&env, "tok-4", "", PHONE_IP, &[("value_12", "0.55"), ("signer", "赵六")], true, false).await;
    let page = get(&env.app, "/f/tok-4", &first.cookie(), PHONE_IP).await.body;
    assert!(page.contains("本班已由 赵六 于") && page.contains("确认按修改处理"));
    assert!(page.contains(r#"value="赵六""#) && page.contains(r#"value="0.55""#));
    assert!(page.contains(r#"name="status_14" value="normal" checked"#));
}

// ------------------------------------------------------------------ #9 分级滑块

/// 同 IP 同设备 10 分钟内第 3 次提交要过滑块（JSON 模式回 slider=true，页面弹滑块后自动重发）；
/// 瞬移轨迹不通过，像人拖的通过；通过后这次提交照常收下；触发、未通过、通过都留痕。
#[tokio::test]
async fn 滑块_同出口同设备第3次提交触发_验证通过后放行() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let first = submit(&env, "tok-4", "", PHONE_IP, &[], true, true).await;
    assert_eq!(first.json()["ok"], true);
    let edit = first.cookie();
    let second = submit(&env, "tok-4", &edit, PHONE_IP, &[("confirm_modify", "1")], false, true).await;
    assert_eq!(second.json()["ok"], true);
    let third = submit(&env, "tok-4", &edit, PHONE_IP, &[("confirm_modify", "1"), ("note_11", "第三次")], false, true).await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(third.json()["slider"], true);
    assert!(third.json()["problem"].as_str().is_some_and(|p| p.contains("拖动滑块")));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 2, "要过滑块的这次没有收下");
    // 别的出口 IP 同一台设备不受影响（主维度是「同 IP + 同令牌」）——它没有凭证，只看得到补充上报页
    assert_eq!(get(&env.app, "/f/tok-4", "", OTHER_IP).await.status, StatusCode::OK);

    let challenge = post(&env.app, "/guard/slider/challenge", &[], &[], "", true, PHONE_IP).await.json();
    let (id, target) = (challenge["challenge_id"].as_str().expect("题号").to_string(), challenge["target"].as_f64().expect("缺口"));
    assert!((0.3..=0.9).contains(&target));
    let target_text = target.to_string();
    let teleport = post(&env.app, "/guard/slider/verify", &[("challenge_id", &id), ("position", &target_text), ("trail", "[[0,0],[10,0.5]]")], &[], "", true, PHONE_IP).await;
    assert_eq!(teleport.json()["ok"], false, "瞬移的轨迹不像人拖的");
    let passed = post(&env.app, "/guard/slider/verify", &[("challenge_id", &id), ("position", &target_text), ("trail", &human_trail(target))], &[], "", true, PHONE_IP).await;
    assert_eq!(passed.json()["ok"], true);
    let pass_cookie = passed.cookie();
    assert!(pass_cookie.starts_with("slider_pass=") && passed.cookies[0].contains("HttpOnly"));
    let again = submit(&env, "tok-4", &join_cookies(&[&edit, &pass_cookie]), PHONE_IP, &[("confirm_modify", "1"), ("note_11", "第三次")], false, true).await;
    assert_eq!(again.json()["ok"], true, "过了滑块后这次提交照常收下：{}", again.body);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 3);
    for kind in ["触发滑块验证", "滑块验证未通过", "滑块验证通过"] {
        assert_eq!(count(&env, &format!("SELECT COUNT(*) FROM guard_events WHERE kind='{kind}'")), 1, "{kind} 留痕");
    }
    // 留痕表身份列不许改（只追加口径）
    let tampered = env.config.connect().expect("连库").execute("UPDATE guard_events SET kind='改过' WHERE id=1", []);
    assert!(tampered.is_err());
}

/// 滑块题目绑定出题时的 IP、答对即作废；同一 IP 申请题目过多回 429 并留痕。
#[tokio::test]
async fn 滑块题目绑定出口_答对即作废() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let challenge = post(&env.app, "/guard/slider/challenge", &[], &[], "", true, PHONE_IP).await.json();
    let id = challenge["challenge_id"].as_str().expect("题号").to_string();
    let target = challenge["target"].as_f64().expect("缺口");
    let fields = [("challenge_id", id.as_str()), ("position", &target.to_string()), ("trail", &human_trail(target))];
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, *v)).collect();
    let elsewhere = post(&env.app, "/guard/slider/verify", &fields, &[], "", true, OTHER_IP).await.json();
    assert_eq!(elsewhere["ok"], false);
    assert_eq!(post(&env.app, "/guard/slider/verify", &fields, &[], "", true, PHONE_IP).await.json()["ok"], true);
    let reused = post(&env.app, "/guard/slider/verify", &fields, &[], "", true, PHONE_IP).await.json();
    assert_eq!((reused["ok"].clone(), reused["renew"].clone()), (Value::Bool(false), Value::Bool(true)));
    // 通过凭证只在同一 IP 有效
    let connection = env.config.connect().expect("连库");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM slider_passes"), 1);
    // 刷题：同一 IP 窗口内最多 50 道
    for _ in 0..49 {
        post(&env.app, "/guard/slider/challenge", &[], &[], "", true, PHONE_IP).await;
    }
    let flood = post(&env.app, "/guard/slider/challenge", &[], &[], "", true, PHONE_IP).await;
    assert_eq!(flood.status, StatusCode::TOO_MANY_REQUESTS);
    let flood_events: i64 = connection.query_row("SELECT COUNT(*) FROM guard_events WHERE kind='滑块题目申请过频'", [], |r| r.get(0)).expect("查");
    assert_eq!(flood_events, 1);
}

/// 给某 IP 直接登记打开计数（模拟窗口内已发生的访问）。
fn add_open_hits(env: &Env, ip: &str, tokens: impl Iterator<Item = String>, at: &FactoryTime) {
    let connection = env.config.connect().expect("连库");
    for token in tokens {
        ei_collector::guard::record_hit(&connection, ip, &token, ei_collector::guard::HIT_OPEN, at, 0).expect("登记");
    }
}

/// 300 人共用一个出口交接班（10 分钟内 300 台不同设备）不出滑块；遍历到 600 台才出（纯 IP 维度，整个 IP 要过）。
#[tokio::test]
async fn 交接班同一出口不触发_遍历600台才触发() {
    let env = setup("2026-12-21T09:30:00+08:00");
    let earlier = moment("2026-12-21T09:25:00+08:00");
    add_open_hits(&env, PHONE_IP, (0..299).map(|i| format!("other-device-{i}")), &earlier);
    let page = get(&env.app, "/f/tok-4", "", PHONE_IP).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains(r#"id="fill-form""#));
    add_open_hits(&env, PHONE_IP, (0..300).map(|i| format!("more-device-{i}")), &earlier);
    let page = get(&env.app, "/f/tok-4", "", PHONE_IP).await;
    assert_eq!(page.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(page.body.contains("拖动滑块") && page.body.contains(r#"id="slider-start""#) && !page.body.contains("fill-form"));
}

/// 同一 IP 扫了 30 个不存在的码 → 该 IP 之后要先过滑块；别的出口不受影响；作废的旧标签不算。
#[tokio::test]
async fn 扫不存在的码30个触发_别的出口不受影响() {
    let env = setup("2026-12-21T09:30:00+08:00");
    for index in 0..30 {
        assert_eq!(get(&env.app, &format!("/f/no-such-token-{index}"), "", PHONE_IP).await.status, StatusCode::NOT_FOUND);
    }
    assert_eq!(get(&env.app, "/f/tok-4", "", PHONE_IP).await.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(get(&env.app, "/f/tok-4", "", OTHER_IP).await.status, StatusCode::OK);
}

/// 同 IP 同设备 10 分钟内打开 30 次填表页 → 要过滑块；窗口过了就不再要求。
#[tokio::test]
async fn 同设备反复打开30次触发_窗口过后恢复() {
    let env = setup("2026-12-21T09:30:00+08:00");
    add_open_hits(&env, PHONE_IP, (0..30).map(|_| "tok-4".to_string()), &moment("2026-12-21T09:27:00+08:00"));
    assert_eq!(get(&env.app, "/f/tok-4?shift=2026-12-21.early", "", PHONE_IP).await.status, StatusCode::TOO_MANY_REQUESTS);
    *env.now.lock().expect("锁") = moment("2026-12-21T09:40:00+08:00");
    assert_eq!(get(&env.app, "/f/tok-4", "", PHONE_IP).await.status, StatusCode::OK);
}

// ------------------------------------------------------------------ 运维页

/// 运维页口令（COLLECTOR_OPS_KEY，#31 第 5 条硬化）：不再接受 URL 查询串 `?key=`；
/// 凭 `X-Ops-Key` 请求头或 `POST /ops/login` 短期会话 Cookie 鉴权；没配口令或未鉴权一律 404。
/// 队列页、JSON、失败任务重试（结果在页顶提示且跳转地址不含口令）、防滥用留痕页。
#[tokio::test]
async fn 运维页_口令把关_队列与重试_防滥用留痕() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 未带口令与 URL ?key=... 一律 404（注意只试 3 次，低于默认 5 次锁定阈值）
    for path in ["/ops/queue", "/ops/queue?key=wrong", "/ops/queue.json", &format!("/ops/queue?key={OPS_KEY}"), "/ops/guard"] {
        assert_eq!(get(&env.app, path, "", PHONE_IP).await.status, StatusCode::NOT_FOUND, "{path} 无口令或走 URL 查询串应 404");
    }
    submit(&env, "tok-4", "", PHONE_IP, &[], true, false).await;
    {
        let connection = env.config.connect().expect("连库");
        connection.execute("UPDATE task_queue SET state='failed', attempts=5, last_error='摆渡目录不可写'", []).expect("造失败任务");
    }
    // 1) POST /ops/login 换短期 HttpOnly 会话 Cookie
    let login = post(&env.app, "/ops/login", &[("key", OPS_KEY), ("next", "/ops/queue")], &[], "", false, PHONE_IP).await;
    assert_eq!(login.status, StatusCode::SEE_OTHER);
    assert_eq!(login.location, "/ops/queue");
    let ops_cookie = login
        .cookies
        .iter()
        .find(|c| c.starts_with("ops_session="))
        .expect("登录应下发 ops_session Cookie");
    assert!(ops_cookie.contains("HttpOnly") && ops_cookie.contains("SameSite=Strict"));
    let cookie_pair = ops_cookie.split(';').next().expect("键值对");

    let page = get(&env.app, "/ops/queue", cookie_pair, PHONE_IP).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("采集端打包队列") && page.body.contains("摆渡目录不可写") && page.body.contains("/ops/queue/1/retry"));
    assert!(!page.body.contains(OPS_KEY), "页面 HTML 里不得泄露运维口令");

    // 2) X-Ops-Key 请求头访问机读接口 /ops/queue.json
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/ops/queue.json")
        .header(ei_collector::ops::OPS_KEY_HEADER, OPS_KEY)
        .extension(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            PHONE_IP.parse::<std::net::IpAddr>().expect("IP"),
            50000,
        ))))
        .body(axum::body::Body::empty())
        .expect("请求");
    let resp = tower::ServiceExt::oneshot(env.app.clone(), req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX).await.expect("读体");
    let stats: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
    assert_eq!(stats["failed"], 1);

    // 3) 失败任务重试：无会话回 404；带 ops_session 成功且跳转地址不含口令
    let unauth = post(&env.app, "/ops/queue/1/retry", &[], &[], "", false, PHONE_IP).await;
    assert_eq!(unauth.status, StatusCode::NOT_FOUND);
    let retried = post(&env.app, "/ops/queue/1/retry", &[], &[], cookie_pair, false, PHONE_IP).await;
    assert_eq!(retried.status, StatusCode::SEE_OTHER);
    assert!(!retried.location.contains("key="), "重定向地址不得含运维口令：{}", retried.location);
    let after = get(&env.app, &retried.location, cookie_pair, PHONE_IP).await.body;
    assert!(after.contains("任务 1 已放回待处理"));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM task_queue WHERE state='pending' AND attempts=0"), 1);

    let guard_page = get(&env.app, "/ops/guard", cookie_pair, PHONE_IP).await.body;
    assert!(guard_page.contains("采集端防滥用") && guard_page.contains("600 台不同设备") && guard_page.contains("滑块通过后免验"));
    assert!(guard_page.contains("运维口令验证失败"), "前面 URL ?key= 尝试应已记入防滥用留痕");

    let closed = setup_with("2026-12-21T09:30:00+08:00", SiteOptions { ops_key: String::new(), ..options() });
    assert_eq!(get(&closed.app, "/ops/login", "", PHONE_IP).await.status, StatusCode::NOT_FOUND);
    assert_eq!(get(&closed.app, "/ops/queue", "", PHONE_IP).await.status, StatusCode::NOT_FOUND);
}

// ------------------------------------------------------------------ 本机记录页与例行清理

/// 本机记录页（#8 第 1 条）：只显示服务器此刻所在班次的已填内容（各版本逐项、补充上报、免检申报）与本机状态；别的班次不显示。
#[tokio::test]
async fn 本机记录页_只看本班() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 上一班（晚班，迟交护栏内）提交一份：不在本班范围
    let night = get(&env.app, "/f/tok-4?shift=2026-12-21.night", "", PHONE_IP).await.body;
    let fields = [
        ("open_id", hidden(&night, "open_id")),
        ("biz_date", "2026-12-21".to_string()),
        ("shift_key", "night".to_string()),
        ("signer", "夜班甲".to_string()),
        ("status_11", "normal".to_string()),
        ("status_14", "normal".to_string()),
        ("value_12", "0.5".to_string()),
        ("status_13", "normal".to_string()),
    ];
    let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(post(&env.app, "/f/tok-4/submit", &fields, &[("plate_file", plate())], "", false, OTHER_IP).await.status, StatusCode::SEE_OTHER);
    // 本班（早班）提交一份，带实测值与异常说明
    let early = submit(&env, "tok-4", "", PHONE_IP, &[("status_14", "abnormal"), ("note_14", "油位偏低"), ("value_12", "0.45")], true, false).await;
    assert_eq!(early.status, StatusCode::SEE_OTHER);
    let declared = post(&env.app, "/f/tok-4/exception", &[("reason", "停机维修"), ("declarer", "王五")], &[], "", false, PHONE_IP).await;
    assert_eq!(declared.status, StatusCode::SEE_OTHER);
    let receipt = get(&env.app, &declared.location, "", PHONE_IP).await;
    assert!(receipt.body.contains("免检申报已提交"));
    let history = get(&env.app, "/f/tok-4/history", "", PHONE_IP).await.body;
    assert!(history.contains("本班：12 月 21 日 早班") && history.contains(r#"id="device-bar""#));
    assert!(history.contains("第 1 版") && history.contains("签名 张三") && history.contains("0.45") && history.contains("油位偏低"));
    assert!(history.contains("本班免检申报") && history.contains("停机维修") && history.contains("王五"));
    assert!(!history.contains("夜班甲"), "别的班次的记录不在本机记录页显示");
    assert!(get(&env.app, "/f/no-such/history", "", PHONE_IP).await.status == StatusCode::NOT_FOUND);
}

/// 例行清理：无主暂存目录（闲置 1 小时以上）、2 天前的表单打开锚点与已送走的本机记录、
/// 配置包归档只留 50 个、防滥用计数与过期题目/凭证、令牌限流计数。还没送走的记录与它的暂存目录一律不动。
#[tokio::test]
async fn 例行清理_只清过期与无主的() {
    let env = setup("2026-12-21T09:30:00+08:00");
    // 以真实此刻为基准构造各条数据的时刻（暂存目录的修改时间是真实时间，判定是相对比较）
    let now = factory_now() + Duration::hours(2);
    let old = moment_text(&(now - Duration::days(3)));
    let recent = moment_text(&(now - Duration::hours(1)));
    let mut connection = env.config.connect().expect("连库");
    for (open_id, at) in [("old-open", &old), ("new-open", &recent)] {
        connection
            .execute("INSERT INTO form_opens(open_id, device_id, opened_at, choices_json) VALUES (?,10,?,'[]')", params![open_id, at])
            .expect("锚点");
    }
    let insert_record = |uuid: &str, version: i64, at: &str, packaged: Option<&str>| {
        connection
            .execute(
                "INSERT INTO records(submission_uuid, record_kind, device_id, device_code, biz_date, shift_key, version, signer, received_at, results_json, packaged_at)
                 VALUES (?, 'submission', 10, 'D-04', '2026-12-21', 'early', ?, '张三', ?, '[]', ?)",
                params![uuid, version, at, packaged],
            )
            .expect("记录");
    };
    insert_record("old-sent", 1, &old, Some(&old));
    insert_record("old-unsent", 2, &old, None);
    insert_record("old-sent-spooled", 3, &old, Some(&old));
    insert_record("new-sent", 4, &recent, Some(&recent));
    let spool = env.config.spool_dir();
    for name in ["orphan-dir", "old-unsent", "old-sent-spooled"] {
        std::fs::create_dir_all(spool.join(name)).expect("暂存目录");
    }
    let archive = env.config.data_dir.join("config-archive");
    std::fs::create_dir_all(&archive).expect("归档目录");
    for index in 0..52 {
        std::fs::write(archive.join(format!("config-{index:03}{}", ei_core::ferry_package::PACKAGE_SUFFIX)), b"x").expect("归档包");
    }
    ei_collector::guard::record_hit(&connection, PHONE_IP, "tok-4", ei_collector::guard::HIT_OPEN, &(now - Duration::hours(3)), 0).expect("旧计数");
    ei_collector::guard::record_hit(&connection, PHONE_IP, "tok-4", ei_collector::guard::HIT_OPEN, &now, 0).expect("新计数");
    ei_collector::store::record_token_hit(&connection, "tok-4", "accepted", 1, &(now - Duration::hours(3)), "").expect("旧令牌计数");

    // 先按真实此刻清一轮：暂存目录都是刚建的，不算闲置；再按 2 小时后清一轮：无主目录已闲置够久
    let fresh = run_housekeeping(&env.config, &mut connection, &factory_now()).expect("清理");
    assert_eq!(fresh.orphan_spools, 0, "刚写的暂存目录不能当无主删掉");
    assert!(spool.join("orphan-dir").exists());
    let report = run_housekeeping(&env.config, &mut connection, &now).expect("清理");
    // 「old-sent-spooled」是封包已提交、还没来得及删照片就断了电的样子：照片和记录都要收走，不能永久留在外网机上（#8 第 1 条）
    assert_eq!(report.orphan_spools, 2);
    assert!(!spool.join("orphan-dir").exists() && !spool.join("old-sent-spooled").exists() && spool.join("old-unsent").exists());
    assert_eq!(fresh.form_opens + report.form_opens, 1);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM form_opens WHERE open_id='new-open'"), 1);
    assert_eq!(fresh.local_records + report.local_records, 2, "只删 2 天前、已送走的记录");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE submission_uuid IN ('old-unsent','new-sent')"), 2);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 2);
    assert_eq!(fresh.config_archives + report.config_archives, 2);
    assert_eq!(ei_core::ferry_package::list_ready_packages(&archive).len(), 50);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_hits"), 1);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM token_hits"), 0);
}

/// 网页内直拍开关（#9 第 4 条）：开了出直拍入口并写明「没有 EXIF、证据等级最高到中」。
#[tokio::test]
async fn 网页内直拍开关_开了才出入口() {
    let env = setup_with("2026-12-21T09:30:00+08:00", SiteOptions { in_page_camera: true, ..options() });
    let page = get(&env.app, "/f/tok-4", "", PHONE_IP).await.body;
    assert!(page.contains(r#"data-target="plate_camera""#) && page.contains(r#"data-target="fault_14_2""#));
    assert!(page.contains("证据等级最高记为「中」"));
}

/// #35：网页内直拍部署默认开——不设环境变量为开，显式设 0 才关（项目方 2026-12-12「7默认开」）。
#[test]
fn 网页内直拍开关_不设为开_设0为关() {
    use ei_collector::ops::in_page_camera_from;
    assert!(in_page_camera_from(None), "不设环境变量 = 开");
    assert!(in_page_camera_from(Some("")) && in_page_camera_from(Some("1")), "设空或设 1 = 开");
    assert!(!in_page_camera_from(Some("0")) && !in_page_camera_from(Some(" 0 ")), "显式设 0 = 关");
}
