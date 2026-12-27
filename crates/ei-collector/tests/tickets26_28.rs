//! 工单 #26（采集端收妥持久性与外网入口防护）与 #28（采集端可靠性与现场体验补漏）集成测试。
//!
//! 在双端架构里的位置：外网采集端（ei-collector）的端到端 HTTP 与后台进程测试，覆盖：
//!   - #26：synchronous=FULL 强持久、无效令牌大请求读体前拒（404 而非 413）、小表单路由超限 413、
//!          慢速请求超时 408、全局并发上限 503；
//!   - #28：配置包应用报错隔离不堵后续包、同设备同班首次提交并发竞态（UNIQUE + IMMEDIATE 复查）、
//!          后台封包按需逐条读照片控内存峰值、免检申报幂等与 303 收据、上传耗时异步写库不拖慢回执。

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ei_collector::CollectorConfig;
use ei_collector::form::UploadLimits;
use ei_collector::guard::GuardSettings;
use ei_collector::ops::SiteOptions;
use ei_collector::web::{AppState, IngressLimits, RateLimits};
use ei_collector::worker::{apply_config, import_config_packages};
use ei_core::calendar::{FactoryTime, parse_moment};
use ei_core::contract::{ConfigDevice, ConfigItem, ConfigPayload, ConfigTemplate};
use ei_core::ferry_package::{Kind, build_package, write_atomically};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const PASS: &str = "test-ferry-pass-26-28";
const TOKEN: &str = "tok-device-26";
const OPS_KEY: &str = "ops-secret-26";

fn at(text: &str) -> FactoryTime {
    parse_moment(text).expect("合法时刻")
}

fn config_payload(generated_at: &str) -> ConfigPayload {
    ConfigPayload {
        generated_at: generated_at.into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "车床日检".into(),
            version: 1,
            items: vec![ConfigItem {
                id: 101,
                seq: 1,
                part: "主轴".into(),
                name: "油位".into(),
                standard: "中线以上".into(),
                method: "目视".into(),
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
            code: "EQ-26".into(),
            name: "测试车床".into(),
            division: "一事业部".into(),
            team: "甲班".into(),
            template_id: Some(1),
            qr_token_hash: ei_core::ferry_package::qr_token_digest(TOKEN),
            shift_plan_names: "早、中、晚".into(),
            status: "在用".into(),
            status_since: "2026-12-01".into(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        }],
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ei_core::contract::ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

fn setup_with_ingress(now: &str, ingress: IngressLimits) -> (tempfile::TempDir, CollectorConfig, axum::Router) {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    let moment = at(now);
    let clock = Arc::new(move || moment);
    let upload = UploadLimits { max_photo_bytes: 256 * 1024, max_form_bytes: 512 * 1024 };
    let rate = RateLimits { records_per_hour: 12, photos_per_hour: 30 };
    let options = SiteOptions { guard: GuardSettings::default(), ops_key: OPS_KEY.into(), in_page_camera: false, secure_cookies: false };
    let state = AppState::with_ingress(config.clone(), clock, upload, rate, options, ingress).expect("建状态");
    let mut conn = config.connect().expect("连库");
    apply_config(&mut conn, &config_payload("2026-12-21T08:00:00+08:00")).expect("应用配置");
    let app = ei_collector::router(state);
    (dir, config, app)
}

#[tokio::test]
async fn t26_采集端连接开启synchronous_full() {
    let (_dir, config, _app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    let conn = config.connect().expect("连库");
    let mode: i64 = conn.pragma_query_value(None, "synchronous", |r| r.get(0)).expect("查 synchronous");
    assert_eq!(mode, 2, "采集端本机库必须开启 synchronous=FULL（2）");
}

#[tokio::test]
async fn t26_无效令牌大请求在读请求体前被404拒收() {
    // 整表上限 512 KB + 1 MB = 1.5 MB；发一个 3 MB 请求到无效令牌，若先读请求体会得 413，
    // 先查令牌再读体必须立刻 404 且不消费请求体。
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    let huge = vec![b'A'; 3 * 1024 * 1024];
    let req = Request::builder()
        .method("POST")
        .uri("/f/invalid-token-xyz/submit")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=BOUND")
        .body(Body::from(huge))
        .expect("构造请求");
    let resp = app.oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "无效令牌大请求应在读请求体前被 404 拒绝，而非读完再 413");
}

#[tokio::test]
async fn t26_小表单路由超限回413() {
    let ingress = IngressLimits {
        small_body_bytes: 4 * 1024,
        request_timeout: Duration::from_secs(10),
        max_concurrent_requests: 32,
        ..IngressLimits::default()
    };
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", ingress);
    let big_small_form = format!("challenge_id=abc&position=0.5&trail={}", "x".repeat(8 * 1024));
    // 1) 滑块校验路由
    let req = Request::builder()
        .method("POST")
        .uri("/guard/slider/verify")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(big_small_form.clone()))
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "滑块校验超小表单上限应回 413");
    // 2) 免检申报路由（有效令牌 + 超小表单上限）
    let req = Request::builder()
        .method("POST")
        .uri(format!("/f/{TOKEN}/exception"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("reason=其他&declarer=张三&detail={}", "a".repeat(8 * 1024))))
        .expect("请求");
    let resp = app.clone().oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "免检申报超小表单上限应回 413");
    // 3) 运维重试路由
    let req = Request::builder()
        .method("POST")
        .uri("/ops/queue/1/retry")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("key={OPS_KEY}&pad={}", "z".repeat(8 * 1024))))
        .expect("请求");
    let resp = app.oneshot(req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE, "运维重试超小表单上限应回 413");
}

#[tokio::test]
async fn t26_慢速请求触发超时回408() {
    use std::io::{Read, Write};
    let ingress = IngressLimits {
        small_body_bytes: 64 * 1024,
        request_timeout: Duration::from_millis(120),
        max_concurrent_requests: 32,
        ..IngressLimits::default()
    };
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", ingress);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let addr = listener.local_addr().expect("地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // 模拟弱网/慢速攻击：发完请求头与半截 multipart 请求体后停止发送，触发服务端请求超时
    let text = tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).expect("连接");
        stream.set_read_timeout(Some(Duration::from_secs(2))).expect("读超时");
        let raw = format!(
            "POST /f/{TOKEN}/submit HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=SLOWBOUND\r\nX-Submit-Mode: async\r\nContent-Length: 4096\r\n\r\n--SLOWBOUND\r\n"
        );
        stream.write_all(raw.as_bytes()).expect("写请求头");
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        String::from_utf8_lossy(&response).into_owned()
    })
    .await
    .expect("线程");
    assert!(text.starts_with("HTTP/1.1 408"), "慢速请求超过阈值应回 408，实际：{text}");
    assert!(text.contains("\"retry\":true"), "JSON 模式超时应提示可重试：{text}");
    server.abort();
}

#[tokio::test]
async fn t26_全局并发超限立即回503() {
    use std::io::Write;
    let ingress = IngressLimits {
        small_body_bytes: 64 * 1024,
        request_timeout: Duration::from_secs(5),
        max_concurrent_requests: 1,
        ..IngressLimits::default()
    };
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", ingress);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let addr = listener.local_addr().expect("地址");
    let app_for_second = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    // 第一个请求挂在读请求体上，占住唯一的并发名额
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let mut slow = std::net::TcpStream::connect(addr).expect("连接");
        let raw = format!(
            "POST /f/{TOKEN}/submit HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=CONCBOUND\r\nContent-Length: 4096\r\n\r\n--CONCBOUND\r\n"
        );
        slow.write_all(raw.as_bytes()).expect("写请求头");
        let _ = done_rx.recv();
    });
    tokio::time::sleep(Duration::from_millis(80)).await;
    // 第二个请求立刻被 503 拒掉，不排队
    let second_req = Request::builder().method("GET").uri("/healthz").body(Body::empty()).expect("请求");
    let resp = app_for_second.oneshot(second_req).await.expect("应答");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE, "并发达到上限时新请求应立刻 503");
    let _ = done_tx.send(());
    let _ = holder.await;
    server.abort();
}

#[test]
fn t26_目录fsync与摆渡包原子写入() {
    let dir = tempfile::tempdir().expect("临时目录");
    let (_, name, bytes) = build_package(Kind::Config, &serde_json::to_value(config_payload("2026-12-21T08:00:00+08:00")).unwrap(), PASS, chrono::Utc::now());
    let path = write_atomically(dir.path(), &name, &bytes).expect("原子写+目录fsync");
    assert!(path.exists());
    // 顺手确认可正常导入
    let _ = import_config_packages;
}

/// 构造一张合法 JPEG（极简头尾 + 可选填充字节，用于触发真实图片校验与封包）。
fn fake_jpeg(pad: usize) -> Vec<u8> {
    let mut data = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00];
    data.resize(data.len() + pad, 0x22);
    data.extend_from_slice(&[0xFF, 0xD9]);
    data
}

const T28_BOUNDARY: &str = "----eiT28Boundary";

fn build_multipart(fields: &[(&str, &str)], files: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{T28_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    for (name, data) in files {
        body.extend_from_slice(
            format!("--{T28_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{T28_BOUNDARY}--\r\n").as_bytes());
    body
}

#[test]
fn t28_1_毒配置包隔离且不阻断后续正常配置包() {
    let (_dir, config, _app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    // 最新的配置包是毒包（收件箱从最新的看起，旧于现行配置的不落库、直接归档）：两台设备共用同一个 qr_token（违反 UNIQUE 约束）
    let mut poison = config_payload("2026-12-21T09:15:00+08:00");
    let mut dup = poison.devices[0].clone();
    dup.device_id = 2;
    dup.code = "EQ-26-DUP".into();
    poison.devices.push(dup);
    let (_, poison_name, poison_bytes) = build_package(
        Kind::Config,
        &serde_json::to_value(&poison).unwrap(),
        PASS,
        parse_moment("2026-12-21T09:15:00+08:00").unwrap().with_timezone(&chrono::Utc),
    );
    write_atomically(&config.config_inbox, &poison_name, &poison_bytes).expect("写毒包");

    // 早一点的那个完全合法：设备名更新为「新名称」
    let mut good = config_payload("2026-12-21T09:10:00+08:00");
    good.devices[0].name = "新名称车床".into();
    let (_, good_name, good_bytes) = build_package(
        Kind::Config,
        &serde_json::to_value(&good).unwrap(),
        PASS,
        parse_moment("2026-12-21T09:10:00+08:00").unwrap().with_timezone(&chrono::Utc),
    );
    write_atomically(&config.config_inbox, &good_name, &good_bytes).expect("写好包");

    let mut conn = config.connect().expect("连库");
    let applied = import_config_packages(&config, &mut conn).expect("导入配置不应因毒包中断");
    assert_eq!(applied, 1, "合法的配置包必须成功生效");
    assert!(config.data_dir.join("config-rejected").join(&poison_name).exists(), "毒包应移入 config-rejected 隔离目录");
    assert!(config.data_dir.join("config-archive").join(&good_name).exists(), "好包应移入 config-archive");
    let name: String = conn.query_row("SELECT name FROM devices WHERE device_id=1", [], |r| r.get(0)).expect("查设备名");
    assert_eq!(name, "新名称车床");
}

#[tokio::test]
async fn t28_2_同设备同班首次提交并发竞态只收一条() {
    let (_dir, config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    let make_req = |submit_id: &str| {
        let body = build_multipart(
            &[
                ("submit_id", submit_id),
                ("biz_date", "2026-12-21"),
                ("shift_key", "early"),
                ("signer", "张工"),
                ("status_101", "normal"),
            ],
            &[("plate_file", fake_jpeg(128))],
        );
        Request::builder()
            .method("POST")
            .uri(format!("/f/{TOKEN}/submit"))
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={T28_BOUNDARY}"))
            .header("x-submit-mode", "async")
            .body(Body::from(body))
            .expect("请求")
    };
    let (r1, r2) = tokio::join!(app.clone().oneshot(make_req("race-sub-a")), app.clone().oneshot(make_req("race-sub-b")));
    let (r1, r2) = (r1.expect("应答1"), r2.expect("应答2"));
    let s1 = r1.status();
    let s2 = r2.status();
    let b1 = String::from_utf8_lossy(&http_body_util::BodyExt::collect(r1.into_body()).await.unwrap().to_bytes()).into_owned();
    let b2 = String::from_utf8_lossy(&http_body_util::BodyExt::collect(r2.into_body()).await.unwrap().to_bytes()).into_owned();
    let ok_count = [&b1, &b2].iter().filter(|b| b.contains("\"ok\":true")).count();
    let conflict_count = [s1, s2].iter().filter(|s| **s == StatusCode::CONFLICT).count();
    assert_eq!(ok_count, 1, "并发首次提交必须恰好 1 条收妥：r1=({s1},{b1}) r2=({s2},{b2})");
    assert_eq!(conflict_count, 1, "另一条必须因同班已有记录被 409 拦回确认改单：r1=({s1},{b1}) r2=({s2},{b2})");
    let conn = config.connect().expect("连库");
    let versions: Vec<i64> = conn
        .prepare("SELECT version FROM records WHERE device_id=1 AND biz_date='2026-12-21' AND shift_key='early' AND record_kind='submission'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(versions, vec![1], "库里只允许有一条 version=1 的记录");
}

#[tokio::test]
async fn t28_3_按元数据切分封包且缺失照片只失败单条不卡同批() {
    use ei_collector::worker::{FixedPackSettings, package_pending};
    let (_dir, config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    // 放 3 台设备，各自提交 1 条带 10 KB 铭牌照的本班点检
    let mut cfg = config_payload("2026-12-21T08:30:00+08:00");
    for (id, code, tok) in [(2, "EQ-27", "tok-device-27"), (3, "EQ-28", "tok-device-28")] {
        let mut d = cfg.devices[0].clone();
        d.device_id = id;
        d.code = code.into();
        d.qr_token_hash = ei_core::ferry_package::qr_token_digest(tok);
        cfg.devices.push(d);
    }
    let mut conn = config.connect().expect("连库");
    apply_config(&mut conn, &cfg).expect("写入3台设备");
    for (idx, tok) in [TOKEN, "tok-device-27", "tok-device-28"].iter().enumerate() {
        let sid = format!("pack-sub-{idx}");
        let body = build_multipart(
            &[("submit_id", &sid), ("biz_date", "2026-12-21"), ("shift_key", "early"), ("signer", "李工"), ("status_101", "normal")],
            &[("plate_file", fake_jpeg(10 * 1024))],
        );
        let req = Request::builder()
            .method("POST")
            .uri(format!("/f/{tok}/submit"))
            .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={T28_BOUNDARY}"))
            .body(Body::from(body))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    }
    // 故意删掉第 2 条记录的暂存目录，验证 metadata 预估阶段标单条失败但不阻塞第 1、3 条分别按体积切包
    let uuids: Vec<String> = conn
        .prepare("SELECT submission_uuid FROM records ORDER BY device_id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(uuids.len(), 3);
    std::fs::remove_dir_all(config.spool_dir().join(&uuids[1])).expect("模拟第 2 条暂存照片缺失");

    // 设单包体积上限 16 KB（每条 base64 后约 14 KB），第 1、3 条各成一包
    let written = package_pending(&config, &mut conn, &FixedPackSettings { records: 20, bytes: 16 * 1024 }).expect("封包");
    assert_eq!(written, 2, "缺失照片的第 2 条单独退避失败，第 1 与第 3 条按体积切分成 2 个摆渡包");
    let packaged: i64 = conn.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NOT NULL", [], |r| r.get(0)).unwrap();
    assert_eq!(packaged, 2);
}

#[test]
fn t28_4_弱网上传脚本包含超时中止与取消按钮() {
    let script = include_str!("../templates/scripts.html");
    // #65：不再按总时长掐，改成一段时间没有进展才中止
    assert!(!script.contains("xhr.timeout"), "不许按总时长掐断弱网上传");
    assert!(script.contains("STALL_MS") && script.contains("upload.onprogress=function(e){watch(STALL_MS)"), "有进展就重新计时，没进展才中止");
    assert!(script.contains("onabort"), "脚本必须处理 onabort");
    assert!(script.contains("取消上传"), "上传期间必须允许用户手动取消");
}

#[tokio::test]
async fn t28_5_免检申报幂等且303跳转收据页() {
    let (_dir, config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    let post_exception = |submit_id: &str| {
        Request::builder()
            .method("POST")
            .uri(format!("/f/{TOKEN}/exception"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("submit_id={submit_id}&biz_date=2026-12-21&shift_key=early&reason=停机维修&declarer=王工")))
            .unwrap()
    };
    let r1 = app.clone().oneshot(post_exception("exc-dup-1")).await.unwrap();
    assert_eq!(r1.status(), StatusCode::SEE_OTHER, "首次免检申报应 303 PRG 跳到收据页");
    let loc1 = r1.headers().get(header::LOCATION).unwrap().to_str().unwrap().to_string();
    assert!(loc1.starts_with(&format!("/f/{TOKEN}/e/")), "应跳到 /f/{{token}}/e/{{uuid}}，实际：{loc1}");

    // 同一 submit_id 重复提交（模拟弱网重发或双击）：幂等返回同一个收据地址，不重复插行
    let r2 = app.clone().oneshot(post_exception("exc-dup-1")).await.unwrap();
    assert_eq!(r2.status(), StatusCode::SEE_OTHER);
    let loc2 = r2.headers().get(header::LOCATION).unwrap().to_str().unwrap().to_string();
    assert_eq!(loc1, loc2, "同 submit_id 重提交必须跳向同一张收据");

    let conn = config.connect().expect("连库");
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM records WHERE record_kind='exception'", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 1, "同 submit_id 重复提交库里只能有一条免检记录");

    // 打开收据页应 200 并展示收妥信息
    let receipt = app.oneshot(Request::get(&loc1).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(receipt.status(), StatusCode::OK);
    let html = String::from_utf8_lossy(&http_body_util::BodyExt::collect(receipt.into_body()).await.unwrap().to_bytes()).into_owned();
    assert!(html.contains("免检申报已提交"), "收据页应展示免检已提交：{html}");
}

#[tokio::test]
async fn t28_6_表单页禁止bfcache缓存且脚本轮换submit_id() {
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", IngressLimits::default());
    for path in [format!("/f/{TOKEN}"), format!("/f/{TOKEN}/supplement"), format!("/f/{TOKEN}/exception")] {
        let resp = app.clone().oneshot(Request::get(&path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path} 应返回 200");
        let cc = resp.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()).unwrap_or("");
        assert!(cc.contains("no-store"), "{path} 必须返回 Cache-Control: no-store，实际：{cc}");
    }
    let script = include_str!("../templates/scripts.html");
    assert!(script.contains("pageshow") && script.contains("persisted"), "脚本需在 bfcache 恢复（pageshow persisted）时轮换 submit_id");
    assert!(script.contains("newSubmitId"), "脚本需在提交成功后轮换 submit_id");
}


// ---------------------------------------------------------------- #65 第 7 条：弱网照片传得久不掐断

/// 起一个真服务，按给定间隔一小块一小块地发请求体，返回应答全文。
async fn drip_upload(ingress: IngressLimits, chunks: usize, pause: Duration) -> String {
    use std::io::{Read, Write};
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", ingress);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let addr = listener.local_addr().expect("地址");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let text = tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(addr).expect("连接");
        stream.set_read_timeout(Some(Duration::from_secs(5))).expect("读超时");
        let head = "--DRIP\r\nContent-Disposition: form-data; name=\"pad\"\r\n\r\n";
        let tail = "\r\n--DRIP--\r\n";
        let piece = vec![b'x'; 1024];
        let length = head.len() + chunks * piece.len() + tail.len();
        let _ = write!(
            stream,
            "POST /f/{TOKEN}/submit HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: multipart/form-data; boundary=DRIP\r\nX-Submit-Mode: async\r\nContent-Length: {length}\r\n\r\n{head}"
        );
        for _ in 0..chunks {
            if stream.write_all(&piece).is_err() {
                break; // 服务器已经停掉这次上传
            }
            std::thread::sleep(pause);
        }
        let _ = stream.write_all(tail.as_bytes());
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response);
        String::from_utf8_lossy(&response).into_owned()
    })
    .await
    .expect("线程");
    server.abort();
    text
}

#[tokio::test]
async fn t65_一直在传就不掐断_总时长到上限才停() {
    // 单请求超时 2 秒；上传要 3 秒以上，但每 50 毫秒都有字节到 → 不掐，收完按正常表单处理（缺签名等，回可改的提示）。
    // 时限不能再短：收完之后的处理也算在这 2 秒里，400 毫秒时机器一忙就偶发变红
    let ingress = IngressLimits { request_timeout: Duration::from_secs(2), ..IngressLimits::default() };
    let text = drip_upload(ingress, 60, Duration::from_millis(50)).await;
    assert!(!text.is_empty() && !text.starts_with("HTTP/1.1 408"), "还在传就不该掐断：{text}");
    assert!(text.contains("problem"), "收完后照常检查内容：{text}");
    // 同样在传，但超过总时长上限 → 停
    let ingress = IngressLimits { upload_max: Duration::from_millis(500), ..ingress };
    let text = drip_upload(ingress, 40, Duration::from_millis(50)).await;
    assert!(text.is_empty() || (text.starts_with("HTTP/1.1 408") && text.contains("网络太慢")), "到总时长上限要停：{text}");
}

/// #89 ①：一张二维码同时在传的份数有上限，占满了只挡它自己，别的码照常；断开后位置马上让出来。
#[tokio::test]
async fn 工单89_单张二维码占不满上传名额_换个写法也算同一张() {
    use std::io::Write;
    let ingress = IngressLimits { max_uploads_per_device: 2, max_concurrent_requests: 32, ..IngressLimits::default() };
    let (_dir, _config, app) = setup_with_ingress("2026-12-21T09:00:00+08:00", ingress);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let addr = listener.local_addr().expect("地址");
    let served = app.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, served).await;
    });
    let slow = |path: String| {
        let mut stream = std::net::TcpStream::connect(addr).expect("连接");
        let raw = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: multipart/form-data; boundary=B\r\nContent-Length: 4096\r\n\r\n--B\r\n");
        stream.write_all(raw.as_bytes()).expect("写请求头");
        stream
    };
    let held = vec![slow(format!("/f/{TOKEN}/submit")), slow(format!("/f/{TOKEN}/submit"))];
    let ask = |path: String| {
        let app = app.clone();
        async move {
            let request = Request::builder().method("POST").uri(path).header("X-Submit-Mode", "async").header("Content-Type", "multipart/form-data; boundary=B").body(Body::from("--B--\r\n")).expect("请求");
            let answer = app.oneshot(request).await.expect("应答");
            let status = answer.status();
            (status, String::from_utf8_lossy(&axum::body::to_bytes(answer.into_body(), 1 << 20).await.expect("应答体")).into_owned())
        }
    };
    let full = |(status, body): &(StatusCode, String)| *status == StatusCode::SERVICE_UNAVAILABLE && body.contains("这台设备同时在提交的人太多") && body.contains("\"retry\":true");
    // 先等两份都占上位置再交第三份：抢在前面交会把位置占掉，反倒是慢的那份被挡
    tokio::time::sleep(Duration::from_millis(500)).await;
    let refused = ask(format!("/f/{TOKEN}/submit")).await;
    assert!(full(&refused), "第三份当场回忙、页面会自己重试：{refused:?}");
    let first = TOKEN.as_bytes()[0];
    assert!(full(&ask(format!("/f/%{first:02X}{}/submit", &TOKEN[1..])).await), "令牌换个写法还是同一张码");
    assert_ne!(ask("/f/another-token/submit".into()).await.0, StatusCode::SERVICE_UNAVAILABLE, "别的码不受影响");
    drop(held);
    let mut after = ask(format!("/f/{TOKEN}/submit")).await;
    for _ in 0..100 {
        if after.0 != StatusCode::SERVICE_UNAVAILABLE {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        after = ask(format!("/f/{TOKEN}/submit")).await;
    }
    assert_ne!(after.0, StatusCode::SERVICE_UNAVAILABLE, "手机断开后位置让出来");
    server.abort();
}
