//! 工单 #79②、#71①、#79③：填表页页面脚本（数值项自动判定、提交前预检、刷新后取回修改凭证）的浏览器级检查——手动运行，不进 CI。
//!
//! 填表页的内联脚本（templates/fill.html、scripts.html）只在浏览器里跑，流程测试（flows.rs，只发 HTTP 请求）测不到。
//! 这里用测试夹具的虚构设备在本机临时端口起一个真的采集端网页服务，再调仓库里的 Playwright 脚本
//! `scripts/check_fill_page_browser.js`，让无头 Chromium 按操作者的手法把几组步骤走一遍（各组做什么见脚本文件头）。
//!
//! 不进 CI 的原因：仓库没有前端依赖清单，CI 与多数开发机上没有 Playwright；所以标了 `#[ignore]`，`cargo test` 默认不跑。
//! 手动运行（本机要有 Node 与 Playwright 连同它的 Chromium；`NODE` 环境变量可指定 node 程序）：
//!   cargo test -p ei-collector --test ticket79_browser -- --ignored --nocapture
//!
//! 时间口径：这一条用真实时钟，不注入固定时刻——修改凭证 Cookie 的到期时间按服务器时刻算，浏览器按真实时间判过期，
//! 注入一个过去的时刻浏览器会当场丢掉凭证，改单页就打不开了。脚本自己处理「每班最后一小时先出下一班二次确认页」，
//! 整个检查只要十几秒；恰好跨在换班的那一刻跑会失败，重跑即可。

use ei_collector::CollectorConfig;
use ei_collector::form::UploadLimits;
use ei_collector::guard::GuardSettings;
use ei_collector::ops::SiteOptions;
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::apply_config;
use ei_core::contract::*;
use ei_core::ferry_package::qr_token_digest;
use std::net::SocketAddr;
use std::path::PathBuf;

/// 只打开不提交的那台设备的二维码令牌（虚构）。
const TOKEN_OPEN_ONLY: &str = "tok-browser-a";
/// 会真的提交本班记录的那台设备的二维码令牌（虚构）。
const TOKEN_SUBMIT: &str = "tok-browser-b";
/// 提交前预检（工单 #71①）那一组用的设备的二维码令牌（虚构）：也会真的提交本班记录，单独一台免得与上一台的记录互相影响。
const TOKEN_PRECHECK: &str = "tok-browser-c";
/// 刷新后取回修改凭证（工单 #79③）那一组用的设备的二维码令牌（虚构）：会真的提交三版本班记录。
const TOKEN_RECOVER: &str = "tok-browser-d";

/// 本检查里同一来源同一台设备收下这么多条之后再交才要过滑块（脚本最多连交三版）。
const SUBMITS_BEFORE_SLIDER: i64 = 5;

fn device(id: i64, code: &str, token: &str) -> ConfigDevice {
    ConfigDevice {
        device_id: id,
        code: code.into(),
        name: format!("测试机{code}"),
        division: "精密加工事业部".into(),
        team: "甲班组".into(),
        template_id: Some(1),
        qr_token_hash: qr_token_digest(token),
        shift_plan_names: "早班、中班、晚班".into(),
        status: "在用".into(),
        status_since: "2026-12-01".into(),
        status_until: String::new(),
        recent_shifts: vec![],
        open_abnormal_items: vec![],
    }
}

fn check_item(id: i64, seq: i64, part: &str, name: &str, safety_critical: bool) -> ConfigItem {
    ConfigItem {
        id,
        seq,
        part: part.into(),
        name: name.into(),
        standard: "目视无异常".into(),
        method: "目视".into(),
        fill_kind: "check".into(),
        range_low: None,
        range_high: None,
        low_inclusive: true,
        high_inclusive: true,
        range_unit: String::new(),
        required: false,
        safety_critical,
    }
}

/// 与 flows.rs 同一份虚构模板：打勾项、数值项（液压油压 0.4–0.6 MPa）、关键安全项各一个。
fn browser_config() -> ConfigPayload {
    let oil_pressure = ConfigItem {
        fill_kind: "numeric".into(),
        range_low: Some(0.4),
        range_high: Some(0.6),
        range_unit: "MPa".into(),
        ..check_item(12, 2, "液压系统", "液压系统油压", false)
    };
    ConfigPayload {
        generated_at: "2026-12-11T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 2,
            items: vec![check_item(11, 1, "主轴系统", "主轴运转声音", false), oil_pressure, check_item(13, 3, "安全装置", "急停按钮功能", true)],
        }],
        devices: vec![device(21, "D-21", TOKEN_OPEN_ONLY), device(22, "D-22", TOKEN_SUBMIT), device(23, "D-23", TOKEN_PRECHECK), device(24, "D-24", TOKEN_RECOVER)],
        revoked_tokens: vec![],
        // 没在主系统维护过快捷标签：页面用内置默认（漏油、异响……），脚本的「点快捷标签」一步用得上
        fault_tags: vec![],
        abnormal_report_enabled: ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "浏览器级检查，要本机有 Node 与 Playwright，手动运行：cargo test -p ei-collector --test ticket79_browser -- --ignored --nocapture"]
async fn t79_2_浏览器里走一遍数值项自动判定_提交前预检_取回修改凭证() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: "test-pass".into(),
        bind: "127.0.0.1:0".into(),
    };
    let upload = UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let rate = RateLimits { records_per_hour: 12, photos_per_hour: 30 };
    // 「取回修改凭证」那一组要在同一台设备上连交三版：把「同一来源同一台设备收下几条后再交要过滑块」的阈值（默认 2）放宽，
    // 免得第三版被滑块拦下——滑块不在这项检查的范围里
    let guard = GuardSettings { ip_token_submits: SUBMITS_BEFORE_SLIDER, ..GuardSettings::default() };
    let options = SiteOptions { guard, ..SiteOptions::default() };
    let state = AppState::with_options(config.clone(), ei_collector::system_clock(), upload, rate, options).expect("建状态");
    apply_config(&mut config.connect().expect("连库"), &browser_config()).expect("导入配置");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("绑定端口");
    let base_url = format!("http://{}", listener.local_addr().expect("地址"));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, ei_collector::router(state).into_make_service_with_connect_info::<SocketAddr>()).await;
    });

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../scripts/check_fill_page_browser.js");
    let node = std::env::var("NODE").unwrap_or_else(|_| "node".into());
    let status = tokio::task::spawn_blocking(move || std::process::Command::new(node).arg(script).args([base_url.as_str(), TOKEN_OPEN_ONLY, TOKEN_SUBMIT, TOKEN_PRECHECK, TOKEN_RECOVER]).status())
        .await
        .expect("线程")
        .expect("启动 node 失败：本机要先装好 Node 与 Playwright");
    server.abort();
    let _ = server.await;
    assert!(status.success(), "浏览器检查有不符的步骤，逐步结果见上面脚本的输出");
}
