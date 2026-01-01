//! 工单 #31 采集端上线前加固专项测试：
//!   1. 采集端 Cookie（修改凭证 edit_*、滑块凭证 slider_pass、运维会话 ops_session）在 COLLECTOR_SECURE_COOKIES=1
//!      或可信代理 + X-Forwarded-Proto: https 下必须带 Secure 属性；
//!   2. COLLECTOR_TRUSTED_PROXY_HOPS=0 却收到带 X-Forwarded-For / Forwarded 的请求时触发告警标志且忽略伪造头；
//!   3. /ops/* 拒绝 URL ?key=，支持 X-Ops-Key 请求头与 POST /ops/login 短期会话，失败计入 guard 并在达阈值后锁定 429，
//!      退出 /ops/logout 后会话立即失效。

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use ei_collector::form::UploadLimits;
use ei_collector::guard::{self, GuardSettings};
use ei_collector::ops::{OPS_KEY_HEADER, SiteOptions};
use ei_collector::web::{AppState, RateLimits, router};
use ei_collector::worker::apply_config;
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::parse_moment;
use ei_core::contract::{ConfigDevice, ConfigItem, ConfigPayload, ConfigTemplate};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const OPS_KEY: &str = "prod-ops-key-9f3a7c1e";
const TOKEN: &str = "tok-sec-31";
const CLIENT_IP: &str = "10.31.0.9:50000";

fn test_config_payload() -> ConfigPayload {
    ConfigPayload {
        generated_at: "2026-12-21T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "测试模板".into(),
            version: 1,
            items: vec![ConfigItem {
                id: 101,
                seq: 1,
                part: "主轴".into(),
                name: "温升".into(),
                standard: "正常".into(),
                method: "手测".into(),
                fill_kind: "check".into(),
                range_low: None,
                range_high: None,
                low_inclusive: true,
                high_inclusive: true,
                range_unit: String::new(),
                required: false,
                safety_critical: false,
            }],
        }],
        devices: vec![ConfigDevice {
            device_id: 1,
            code: "SEC-01".into(),
            name: "加固测试机".into(),
            division: "测试事业部".into(),
            team: "一班".into(),
            template_id: Some(1),
            qr_token_hash: ei_core::ferry_package::qr_token_digest(TOKEN),
            shift_plan_names: "早班".into(),
            status: "在用".into(),
            status_since: "2026-12-01".into(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        }],
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ei_core::contract::ConfigAbnormalReport::Whole(false),
        shift_work_hours: None,
    }
}

fn setup(options: SiteOptions) -> (tempfile::TempDir, CollectorConfig, AppState, axum::Router) {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: "test-passphrase-for-ticket31".into(),
        bind: "127.0.0.1:0".into(),
    };
    let now = Arc::new(Mutex::new(parse_moment("2026-12-21T09:30:00+08:00").expect("时刻")));
    let clock: Clock = {
        let now = now.clone();
        Arc::new(move || *now.lock().expect("锁"))
    };
    let state = AppState::with_options(config.clone(), clock, UploadLimits::from_env(), RateLimits::from_env(), options).expect("建状态");
    let mut conn = config.connect().expect("连库");
    apply_config(&mut conn, &test_config_payload()).expect("应用配置");
    let app = router(state.clone());
    (dir, config, state, app)
}

fn extract_input(html: &str, name: &str) -> String {
    let marker = format!(r#"name="{name}" value=""#);
    let after = html.split_once(&marker).expect("找到隐藏输入").1;
    after.split_once('"').expect("提取值").0.to_string()
}

fn build_multipart(fields: &[(&str, &str)], file: Option<(&str, &str, &[u8])>) -> (String, Vec<u8>) {
    let boundary = "----ei31boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    if let Some((field, name, bytes)) = file {
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn t31_proxy_hops为0收到转发头触发告警() {
    let (_dir, _cfg, state, app) = setup(SiteOptions {
        guard: GuardSettings { trusted_proxy_hops: 0, ..GuardSettings::default() },
        ops_key: OPS_KEY.into(),
        in_page_camera: false,
        secure_cookies: false,
    });
    assert!(!state.untrusted_proxy_header_seen());
    let req = Request::builder()
        .method("GET")
        .uri("/healthz")
        .header("x-forwarded-for", "203.0.113.55")
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    let resp = app.oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(state.untrusted_proxy_header_seen(), "trusted_proxy_hops=0 且收到 X-Forwarded-For 应触发告警标志");
}

#[tokio::test]
async fn t31_采集端cookie开启secure开关后带secure属性() {
    let (_dir, _cfg, _state, app) = setup(SiteOptions {
        guard: GuardSettings { trusted_proxy_hops: 1, ..GuardSettings::default() },
        ops_key: OPS_KEY.into(),
        in_page_camera: false,
        secure_cookies: true,
    });
    // 1) 打开填表页并提交 -> 修改凭证 Cookie 必带 Secure
    let req = Request::builder()
        .method("GET")
        .uri(format!("/f/{TOKEN}"))
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    let page = String::from_utf8(
        axum::body::to_bytes(app.clone().oneshot(req).await.expect("应答").into_body(), usize::MAX)
            .await
            .expect("体")
            .to_vec(),
    )
    .expect("utf8");
    let open_id = extract_input(&page, "open_id");
    let plate = ei_core::photo::sample_jpeg(7, None);
    let (ct, body) = build_multipart(
        &[
            ("open_id", &open_id),
            ("biz_date", "2026-12-21"),
            ("shift_key", "early"),
            ("signer", "张三"),
            ("submit_id", "sub-sec-31"),
            ("status_101", "normal"),
        ],
        Some(("plate_file", "plate.jpg", &plate)),
    );
    let req = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, ct)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(body))
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let edit_cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("edit_"))
        .expect("应下发修改凭证 Cookie");
    assert!(edit_cookie.contains("; Secure"), "开启 COLLECTOR_SECURE_COOKIES 后修改凭证 Cookie 必须含 Secure：{edit_cookie}");

    // 2) POST /ops/login -> ops_session 必带 HttpOnly + SameSite=Strict + Secure
    let req = Request::builder()
        .method("POST")
        .uri("/ops/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(format!("key={OPS_KEY}")))
        .expect("请求");
    let resp = app.oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let ops_cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("ops_session="))
        .expect("应下发 ops_session");
    assert!(
        ops_cookie.contains("HttpOnly") && ops_cookie.contains("SameSite=Strict") && ops_cookie.contains("; Secure"),
        "ops_session 应含 HttpOnly/SameSite=Strict/Secure：{ops_cookie}"
    );
}

#[tokio::test]
async fn t31_运维口令连续失败接入guard锁定429与登出失效() {
    let (_dir, cfg, _state, app) = setup(SiteOptions {
        guard: GuardSettings { ops_auth_max_failures: 3, ..GuardSettings::default() },
        ops_key: OPS_KEY.into(),
        in_page_camera: false,
        secure_cookies: false,
    });
    // 1) 正常登录 + 登出后会话立即失效
    let login = Request::builder()
        .method("POST")
        .uri("/ops/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::from(format!("key={OPS_KEY}")))
        .expect("请求");
    let resp = app.clone().oneshot(login).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let cookie_pair = resp
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("cookie")
        .split(';')
        .next()
        .expect("kv")
        .to_string();

    let logout = Request::builder()
        .method("POST")
        .uri("/ops/logout")
        .header(header::COOKIE, &cookie_pair)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    assert_eq!(app.clone().oneshot(logout).await.expect("应答").status(), StatusCode::SEE_OTHER);

    let after_logout = Request::builder()
        .method("GET")
        .uri("/ops/queue")
        .header(header::COOKIE, &cookie_pair)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    assert_eq!(app.clone().oneshot(after_logout).await.expect("应答").status(), StatusCode::NOT_FOUND, "退出后旧 ops_session 应失效");

    // 2) 连续输错 3 次运维口令（X-Ops-Key 错 2 次 + URL ?key= 1 次）→ 第 3 次触发 429 锁定
    for attempt in 1..=3 {
        let req = if attempt < 3 {
            Request::builder()
                .method("GET")
                .uri("/ops/queue.json")
                .header(OPS_KEY_HEADER, "bad-key")
                .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
                .body(Body::empty())
                .expect("请求")
        } else {
            Request::builder()
                .method("GET")
                .uri(format!("/ops/queue?key={OPS_KEY}"))
                .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
                .body(Body::empty())
                .expect("请求")
        };
        let status = app.clone().oneshot(req).await.expect("应答").status();
        if attempt < 3 {
            assert_eq!(status, StatusCode::NOT_FOUND, "第 {attempt} 次失败回 404");
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "达到失败上限应立即锁定 429");
        }
    }
    // 3) 锁定后即便给出正确口令也被 429 拒收
    let blocked = Request::builder()
        .method("GET")
        .uri("/ops/queue.json")
        .header(OPS_KEY_HEADER, OPS_KEY)
        .extension(ConnectInfo(CLIENT_IP.parse::<SocketAddr>().expect("IP")))
        .body(Body::empty())
        .expect("请求");
    assert_eq!(app.clone().oneshot(blocked).await.expect("应答").status(), StatusCode::TOO_MANY_REQUESTS);

    // 4) guard_events 里能查到失败与锁定两类留痕
    let conn = cfg.connect().expect("连库");
    let failed_events: i64 = conn
        .query_row("SELECT COALESCE(SUM(times),0) FROM guard_events WHERE kind=?", [guard::EVENT_OPS_AUTH_FAILED], |r| r.get(0))
        .expect("查失败留痕");
    let locked_events: i64 = conn
        .query_row("SELECT COALESCE(SUM(times),0) FROM guard_events WHERE kind=?", [guard::EVENT_OPS_AUTH_LOCKED], |r| r.get(0))
        .expect("查锁定留痕");
    assert_eq!(failed_events, 3);
    assert!(locked_events >= 1);
}
