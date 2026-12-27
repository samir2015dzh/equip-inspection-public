//! 工单 #68：下班前补工时。交表时运行、维修时间可空着；交完表后任何一部扫了码的手机都能补，到下班后 2 小时为止；
//! 补过再补按修改处理；填多了当场提示；主系统没升级（配置包没带每班工作时间）时入口不开。

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::{FixedPackSettings, apply_config, package_pending};
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::parse_moment;
use ei_core::contract::*;
use ei_core::ferry_package::{self, INBOUND_KINDS, qr_token_digest};
use ei_core::work_hours::ShiftWorkHours;
use http_body_util::BodyExt;
use std::path::Path;
use std::sync::Arc;
use tower::ServiceExt;

const PASS: &str = "test-pass-68";
const TOKEN: &str = "Tk68aQ7mZp0LxR2vNw8cYb4dHs6eJu1F";

fn config_in(dir: &Path) -> CollectorConfig {
    let config = CollectorConfig {
        data_dir: dir.join("data"),
        ferry_outbox: dir.join("outbox"),
        config_inbox: dir.join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    config.initialize().expect("建库");
    config
}

fn app(config: &CollectorConfig, now: &str) -> Router {
    let fixed = parse_moment(now).expect("合法时刻");
    let clock: Clock = Arc::new(move || fixed);
    let upload = ei_collector::form::UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    ei_collector::router(AppState::with_limits(config.clone(), clock, upload, RateLimits { records_per_hour: 50, photos_per_hour: 50 }).expect("建状态"))
}

fn item(id: i64, name: &str, fill_kind: &str) -> ConfigItem {
    ConfigItem {
        id,
        seq: id,
        part: "整机".into(),
        name: name.into(),
        standard: "—".into(),
        method: String::new(),
        fill_kind: fill_kind.into(),
        range_low: None,
        range_high: None,
        low_inclusive: true,
        high_inclusive: true,
        range_unit: String::new(),
        required: fill_kind != "check",
        safety_critical: false,
    }
}

/// 一台设备；`with_hours` = 模板里有运行、维修时间两项；`shift_work_hours` = 主系统带没带每班工作时间。
fn settle(config: &CollectorConfig, with_hours: bool, shift_work_hours: Option<ShiftWorkHours>) {
    let mut items = vec![item(11, "主轴运转声音", "check")];
    if with_hours {
        items.extend([item(12, "运行时间（h）", "numeric"), item(13, "维修时间（h）", "numeric")]);
    }
    let payload = ConfigPayload {
        generated_at: "2026-12-21T06:00:00+08:00".into(),
        templates: vec![ConfigTemplate { id: 1, name: "数控机床日常点检表".into(), version: 1, items }],
        devices: vec![ConfigDevice {
            device_id: 7,
            code: "D-68".into(),
            name: "测试机D-68".into(),
            division: "精密加工事业部".into(),
            team: "甲班组".into(),
            template_id: Some(1),
            qr_token_hash: qr_token_digest(TOKEN),
            shift_plan_names: "早班、中班、晚班".into(),
            status: "在用".into(),
            status_since: "2026-12-01".into(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        }],
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ConfigAbnormalReport::Whole(false),
        shift_work_hours,
    };
    check_config_whitelist(&serde_json::to_value(&payload).expect("转 JSON")).expect("过白名单");
    assert!(apply_config(&mut config.connect().expect("连库"), &payload).expect("收配置"));
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, String, String) {
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let head = |name| response.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
    let (location, cookie) = (head(header::LOCATION), head(header::SET_COOKIE).split(';').next().unwrap_or_default().to_string());
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    (status, body, location, cookie)
}

async fn get(app: &Router, path: &str, cookie: &str) -> (StatusCode, String) {
    let (status, body, _, _) = send(app, Request::get(path).header(header::COOKIE, cookie).body(Body::empty()).expect("请求")).await;
    (status, body)
}

fn hidden(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面里没有 {name}：{page}")) + marker.len();
    page[start..].split('"').next().unwrap_or_default().to_string()
}

/// 交一份点检表（带铭牌照），返回（状态码, 页面, 收据地址, 修改凭证 Cookie）。
async fn submit(app: &Router, cookie: &str, extra: &[(&str, &str)]) -> (StatusCode, String, String, String) {
    let (_, page) = get(app, &format!("/f/{TOKEN}"), cookie).await;
    let boundary = "----ei68Boundary";
    let mut fields = vec![("open_id", hidden(&page, "open_id")), ("biz_date", hidden(&page, "biz_date")), ("shift_key", hidden(&page, "shift_key"))];
    fields.extend([("signer", "张三".to_string()), ("status_11", "normal".to_string())]);
    fields.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"plate_file\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(&ei_core::photo::sample_jpeg(1, parse_moment("2026-12-21T09:20:00+08:00").as_ref()));
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::post(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={boundary}"))
        .header(header::COOKIE, cookie)
        .body(Body::from(body))
        .expect("请求");
    send(app, request).await
}

/// 交一次补填；换一部手机（不带任何 Cookie）。
async fn fill(app: &Router, fields: &[(&str, &str)]) -> (StatusCode, String, String) {
    let body = fields.iter().map(|(k, v)| format!("{k}={}", urlencode(v))).collect::<Vec<_>>().join("&");
    let request = Request::post(format!("/f/{TOKEN}/hours"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .expect("请求");
    let (status, body, location, _) = send(app, request).await;
    (status, body, location)
}

fn urlencode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

const EARLY: [(&str, &str); 2] = [("biz_date", "2026-12-21"), ("shift_key", "early")];

#[tokio::test]
async fn t68_交表时工时可空着_别的手机下班前能补_再补按修改处理_封包送进内网() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    settle(&config, true, Some(ShiftWorkHours::default()));
    let morning = app(&config, "2026-12-21T09:30:00+08:00");
    // 还没交表：补填页说明先交表，不给格子；硬交也不收
    let (status, page) = get(&morning, &format!("/f/{TOKEN}/hours"), "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("还没有交点检表") && !page.contains("name=\"run\""), "{page}");
    let (_, page, location) = fill(&morning, &[EARLY[0], EARLY[1], ("run", "7"), ("signer", "李四")]).await;
    assert!(location.is_empty() && page.contains("还没有交点检表"));
    // 模板里把两项设成必填也不拦：空着照样交得了，收据页提醒下班前补
    let (status, page, receipt, cookie) = submit(&morning, "", &[]).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let (_, page) = get(&morning, &receipt, "").await;
    assert!(page.contains("还没填运行时间、维修时间") && page.contains("hours?shift=2026-12-21.early"), "{page}");
    // 下班前换一部手机补（没有修改凭证）
    let evening = app(&config, "2026-12-21T16:20:00+08:00");
    let (_, page) = get(&evening, &format!("/f/{TOKEN}?shift=2026-12-21.early"), "").await;
    assert!(page.contains("原记录只能在当时提交的那个手机浏览器里改") && page.contains("现在就补"), "别的手机也看得到入口：{page}");
    let (_, page) = get(&evening, &format!("/f/{TOKEN}/hours"), "").await;
    let submit_id = hidden(&page, "submit_id");
    let fields = [EARLY[0], EARLY[1], ("run", "7"), ("repair", "0.5"), ("signer", "李四"), ("submit_id", submit_id.as_str())];
    let (status, page, first) = fill(&evening, &fields).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    // 双击、弱网重发：同一张收据，不多出一条
    assert_eq!(fill(&evening, &fields).await.2, first);
    let (_, page) = get(&evening, &first, "").await;
    assert!(page.contains("运行 7 小时、维修 0.5 小时") && page.contains("李四"), "{page}");
    // 再补：预填上次的，看得到补填历史；只改运行时间，维修时间空着不动
    let (_, page) = get(&evening, &format!("/f/{TOKEN}/hours?shift=2026-12-21.early"), "").await;
    assert!(page.contains("已补填 1 次") && page.contains("name=\"run\" value=\"7\"") && page.contains("name=\"repair\" value=\"0.5\""), "{page}");
    let (status, _, _) = fill(&evening, &[EARLY[0], EARLY[1], ("run", "7.5"), ("repair", ""), ("signer", "王五")]).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, page, _) = fill(&evening, &[EARLY[0], EARLY[1], ("run", "7.5"), ("signer", "王五")]).await;
    assert!(page.contains("和已经填的一样"), "没变化的不重复记");
    // 原手机改别的项：工时格预填的是补过的数，不会把旧数又交上来
    let (_, page) = get(&evening, &format!("/f/{TOKEN}?shift=2026-12-21.early"), &cookie).await;
    assert!(page.contains("name=\"value_12\" data-fill-kind=\"numeric\" placeholder=\"可以先空着\" value=\"7.5\""), "{page}");
    // 封包：点检一条 + 补填两条
    let mut connection = config.connect().expect("连库");
    package_pending(&config, &mut connection, &FixedPackSettings { records: 10, bytes: 50 * 1024 * 1024 }).expect("封包");
    let mut kinds = Vec::new();
    for name in ferry_package::list_ready_packages(&config.ferry_outbox).into_iter().filter(|n| n.contains("_batch_")) {
        let data = std::fs::read(config.ferry_outbox.join(&name)).expect("读包");
        let (_, payload) = ferry_package::open_package(&name, &data, PASS, &INBOUND_KINDS).expect("解包");
        for record in payload["records"].as_array().expect("记录") {
            let record: Record = serde_json::from_value(record.clone()).expect("合约定");
            if let Record::Hours { data, .. } = &record {
                assert_eq!((data.shift_key.as_str(), data.device_id, data.qr_token.as_str()), ("early", 7, TOKEN));
            }
            kinds.push(record.kind_name());
        }
    }
    kinds.sort_unstable();
    assert_eq!(kinds, ["点检提交", "补填工时", "补填工时"]);
}

#[tokio::test]
async fn t68_填多了和填错了当场提示_过了下班后两小时不能补() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    settle(&config, true, Some(ShiftWorkHours { early: 8.0, mid: 7.5, night: 8.5 }));
    assert_eq!(submit(&app(&config, "2026-12-21T09:30:00+08:00"), "", &[]).await.0, StatusCode::SEE_OTHER);
    // 早班 16:30 下班，18:00 已是中班、仍在护栏内：默认落在还没填工时的早班
    let after = app(&config, "2026-12-21T18:00:00+08:00");
    let (_, page) = get(&after, &format!("/f/{TOKEN}/hours"), "").await;
    assert_eq!(hidden(&page, "shift_key"), "early", "{page}");
    for (run, repair, signer, wanted) in [
        ("七", "0", "李四", "运行时间要填"),
        ("7", "30", "李四", "维修时间要填"),
        ("", "", "李四", "还没填小时数"),
        ("7", "0", "", "请签上你的姓名"),
        ("7.5", "1", "李四", "超过了早班的 8 小时"),
    ] {
        let (status, page, _) = fill(&after, &[EARLY[0], EARLY[1], ("run", run), ("repair", repair), ("signer", signer)]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains(wanted) && page.contains(&format!("name=\"run\" value=\"{run}\"")), "填的内容留着，当场说明：{wanted}\n{page}");
        assert_eq!(page.contains("confirm_over"), wanted.starts_with("超过"), "只有填多了才出勾选框");
    }
    // 核对过没填错的，勾上就收（加班的情况）
    let over = [EARLY[0], EARLY[1], ("run", "7.5"), ("repair", "1"), ("signer", "李四"), ("confirm_over", "1")];
    assert_eq!(fill(&after, &over).await.0, StatusCode::SEE_OTHER);
    // 18:30 之后护栏关了
    let late = app(&config, "2026-12-21T18:31:00+08:00");
    let (_, page, location) = fill(&late, &[EARLY[0], EARLY[1], ("run", "6"), ("signer", "李四")]).await;
    assert!(location.is_empty() && page.contains("已过下班后的补填时间"), "{page}");
    let count: i64 = config.connect().expect("连库").query_row("SELECT count(*) FROM records WHERE record_kind='hours'", [], |r| r.get(0)).expect("数");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn t68_模板没有工时项_或主系统还没升级_不出入口() {
    for (with_hours, work_hours) in [(false, Some(ShiftWorkHours::default())), (true, None)] {
        let dir = tempfile::tempdir().expect("临时目录");
        let config = config_in(dir.path());
        settle(&config, with_hours, work_hours);
        let app = app(&config, "2026-12-21T09:30:00+08:00");
        if with_hours {
            // 补不了的时候，必填还是必填
            let (status, page, _, _) = submit(&app, "", &[("status_12", "normal"), ("status_13", "normal")]).await;
            assert!(status == StatusCode::OK && page.contains("是必填项"), "{page}");
        }
        let (status, page, receipt, _) = submit(&app, "", &[("value_12", "7"), ("value_13", "0")]).await;
        assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
        let (_, page) = get(&app, &receipt, "").await;
        assert!(!page.contains("hours-hint"), "收据页不出入口");
        assert_eq!(get(&app, &format!("/f/{TOKEN}/hours"), "").await.0, StatusCode::NOT_FOUND);
        assert_eq!(fill(&app, &[EARLY[0], EARLY[1], ("run", "7"), ("signer", "李四")]).await.0, StatusCode::NOT_FOUND, "直接交也不收");
    }
}
