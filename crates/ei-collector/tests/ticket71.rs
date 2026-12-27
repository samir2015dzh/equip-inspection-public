//! 工单 #71 集成测试（采集端手机填表）：
//!   ① 提交前预检：页面带着预检入口；服务端那四项校验（改单没勾确认、没签名、有项没选、首次没拍铭牌）原样保留，
//!      不带脚本的普通表单照旧由服务端退回并说明。页面脚本本身的行为在浏览器里才测得到，见 tests/ticket79_browser.rs；
//!   ② 网页与 JSON 响应开压缩：声明收 gzip 的客户端拿到压缩内容且能解回原文，不声明的照常拿未压缩内容；
//!      表单页不许缓存（#28⑥）与上传计时的收妥判断不受影响；样例填表页压缩前后的字节数；
//!   ③ 打开填表页的防滥用「打开」计数与表单打开锚点并进一个短写事务——一次打开只提交一次、两者内容与改动前逐字段相同。
//!
//! 从 HTTP 入口驱动（与手机走同一条路）；网页时钟注入固定时刻（厂区 +08:00），断言不依赖跑测时的真实钟点。

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use ei_collector::form::UploadLimits;
use ei_collector::guard::GuardSettings;
use ei_collector::ops::SiteOptions;
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::apply_config;
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::parse_moment;
use ei_core::contract::*;
use ei_core::ferry_package::qr_token_digest;
use http_body_util::BodyExt;
use rusqlite::Connection;
use std::sync::Arc;
use tower::ServiceExt;

/// 测试用的固定「此刻」：12 月 21 日早班（08:30–16:30）里，上一班（晚班）还在迟交护栏内。
const NOW: &str = "2026-12-21T09:30:00+08:00";
/// 同一时刻在本机库里的写法（`ei_core::calendar::moment_text`：带微秒）。
const NOW_IN_DB: &str = "2026-12-21T09:30:00.000000+08:00";
/// 在用、绑了模板的那台设备（虚构）。
const TOKEN: &str = "tok-71";
/// 封存中的那台设备（虚构）：扫码只出兜底页，不出表单。
const TOKEN_SEALED: &str = "tok-71-sealed";

struct Env {
    _dir: tempfile::TempDir,
    config: CollectorConfig,
    app: Router,
    /// 整个用例期间一直开着的库连接：有它在，网页请求用完自己的连接关库时 SQLite 不会把预写日志并回主库并删掉，
    /// 用例才数得到这期间的提交次数（见 [`committed_transactions`]）
    watcher: Connection,
}

fn check_item(id: i64, seq: i64, name: &str) -> ConfigItem {
    ConfigItem {
        id,
        seq,
        part: "主轴系统".into(),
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
        safety_critical: false,
    }
}

fn device(id: i64, code: &str, token: &str, status: &str) -> ConfigDevice {
    ConfigDevice {
        device_id: id,
        code: code.into(),
        name: format!("测试机{code}"),
        division: "精密加工事业部".into(),
        team: "甲班组".into(),
        template_id: Some(1),
        qr_token_hash: qr_token_digest(token),
        shift_plan_names: "早班、中班、晚班".into(),
        status: status.into(),
        status_since: "2026-12-01".into(),
        status_until: String::new(),
        recent_shifts: vec![],
        open_abnormal_items: vec![],
    }
}

fn sample_config() -> ConfigPayload {
    ConfigPayload {
        generated_at: "2026-12-11T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 1,
            items: vec![check_item(11, 1, "主轴运转声音"), check_item(12, 2, "急停按钮功能")],
        }],
        devices: vec![device(71, "D-71", TOKEN, "在用"), device(72, "D-72", TOKEN_SEALED, "封存")],
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

fn setup_with(now: &str, guard: GuardSettings) -> Env {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: "test-pass-71".into(),
        bind: "127.0.0.1:0".into(),
    };
    let fixed = parse_moment(now).expect("合法时刻");
    let clock: Clock = Arc::new(move || fixed);
    let upload = UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let rate = RateLimits { records_per_hour: 12, photos_per_hour: 30 };
    let options = SiteOptions { guard, ..SiteOptions::default() };
    let state = AppState::with_options(config.clone(), clock, upload, rate, options).expect("建状态");
    let mut watcher = config.connect().expect("连库");
    apply_config(&mut watcher, &sample_config()).expect("导入配置");
    Env { _dir: dir, config, app: ei_collector::router(state), watcher }
}

fn setup() -> Env {
    setup_with(NOW, GuardSettings::default())
}

struct Resp {
    status: StatusCode,
    body: String,
}

async fn get(app: &Router, path: &str) -> Resp {
    let response = app.clone().oneshot(Request::get(path).body(Body::empty()).expect("请求")).await.expect("请求");
    let status = response.status();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body }
}

const BOUNDARY: &str = "----eiTestBoundary71";

/// 按普通表单方式（没有页面脚本）提交一份只有文字字段的 multipart 表单。
async fn post_plain(app: &Router, path: &str, fields: &[(&str, &str)]) -> Resp {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    let request = Request::post(path).header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}")).body(Body::from(body)).expect("请求");
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body }
}

/// 从页面里取隐藏字段的值。
fn hidden(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面里没有 {name}")) + marker.len();
    page[start..].split('"').next().unwrap_or_default().to_string()
}

// ------------------------------------------------------------------ 数提交次数：读预写日志

/// SQLite 预写日志（WAL）文件头的字节数（见 SQLite 文档「WAL-mode File Format」）。
const WAL_HEADER_BYTES: usize = 32;
/// 每一帧帧头的字节数；帧头后面跟一页数据。
const WAL_FRAME_HEADER_BYTES: usize = 24;

fn big_endian_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().expect("4 字节"))
}

/// 把预写日志并回主库并截成空文件：之后日志里的每一个提交帧都是用例自己引出来的。
fn start_counting(env: &Env) {
    env.watcher.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).expect("并回预写日志");
    assert_eq!(committed_transactions(env), 0, "截短之后预写日志里不该还有提交");
}

/// 自 [`start_counting`] 以来本机库一共提交了几次写事务（不靠程序自报，直接数预写日志里的提交帧）。
///
/// 依据（SQLite WAL 文件格式）：WAL 模式下每次提交写事务，都往日志里追加若干帧，其中最后一帧是「提交帧」——
/// 帧头第 4–7 字节（提交后的库页数）不为 0；采集端库是强持久（synchronous=FULL），每个提交帧对应一次落盘。
/// 只改了零行的语句不产生帧、只读事务不产生帧，所以数到几个提交帧就是真改了库的事务提交了几次。
/// 帧头里的两个盐值要与文件头一致才是这一代日志的帧；用例开头截短过，这里只是稳妥起见照格式核对。
fn committed_transactions(env: &Env) -> usize {
    let wal = std::fs::read(env.config.data_dir.join("collector.db-wal")).unwrap_or_default();
    if wal.len() < WAL_HEADER_BYTES {
        return 0;
    }
    let page_bytes = big_endian_u32(&wal, 8) as usize;
    let salts = &wal[16..24];
    wal[WAL_HEADER_BYTES..]
        .chunks_exact(WAL_FRAME_HEADER_BYTES + page_bytes)
        .take_while(|frame| &frame[8..16] == salts)
        .filter(|frame| big_endian_u32(frame, 4) != 0)
        .count()
}

/// 防滥用计数表里的全部登记：（时刻, 出口 IP, 令牌摘要, 种类, 照片数），按登记先后。
fn guard_hits(env: &Env) -> Vec<(String, String, String, String, i64)> {
    let mut statement = env.watcher.prepare("SELECT at, client_ip, token_hash, kind, photos FROM guard_hits ORDER BY id").expect("查询");
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))).expect("查询");
    rows.collect::<Result<_, _>>().expect("读行")
}

/// 表单打开锚点表里的全部锚点：（打开编号, 设备, 打开时刻, 当时可选的班次）。
fn form_opens(env: &Env) -> Vec<(String, i64, String, String)> {
    let mut statement = env.watcher.prepare("SELECT open_id, device_id, opened_at, choices_json FROM form_opens ORDER BY rowid").expect("查询");
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).expect("查询");
    rows.collect::<Result<_, _>>().expect("读行")
}

fn count(env: &Env, sql: &str) -> i64 {
    env.watcher.query_row(sql, [], |row| row.get(0)).expect("查询")
}

/// 打开计数的预期内容：时刻 = 服务器此刻，没有反向代理、测试请求不带对端地址所以出口 IP 为空，令牌只存摘要，照片数 0。
fn open_hit(token: &str) -> (String, String, String, String, i64) {
    (NOW_IN_DB.into(), String::new(), qr_token_digest(token), "open".into(), 0)
}

// ------------------------------------------------------------------ ③ 打开页面的两笔写盘并成一个短写事务

#[tokio::test]
async fn t71_3_打开填表页只提交一次写事务_计数与锚点内容不变() {
    let env = setup();
    start_counting(&env);
    let page = get(&env.app, &format!("/f/{TOKEN}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("id=\"fill-form\""), "打开的是填表页");
    assert_eq!(committed_transactions(&env), 1, "一次打开：计数与锚点同一个写事务，只落盘一次");
    // 计数：一条「打开」，各字段与改动前相同
    assert_eq!(guard_hits(&env), vec![open_hit(TOKEN)]);
    // 锚点：打开编号就是页面隐藏字段里那个；设备、打开时刻、当时可选的班次（上一班晚班还在迟交护栏内 + 当前早班）
    let opens = form_opens(&env);
    assert_eq!(opens, vec![(hidden(&page.body, "open_id"), 71, NOW_IN_DB.into(), r#"["2026-12-21.night","2026-12-21.early"]"#.into())]);
    assert_eq!(opens[0].0.len(), 32, "打开编号是 16 个随机字节的十六进制");

    // 带 ?shift= 主动选班次再打开一次：同样一次提交，各记一条
    let again = get(&env.app, &format!("/f/{TOKEN}?shift=2026-12-21.night")).await;
    assert!(again.body.contains("正在填写：12 月 21 日 晚班"));
    assert_eq!(committed_transactions(&env), 2);
    assert_eq!(guard_hits(&env), vec![open_hit(TOKEN), open_hit(TOKEN)]);
    assert_eq!(form_opens(&env).len(), 2);
    assert_ne!(hidden(&again.body, "open_id"), hidden(&page.body, "open_id"), "每次打开一个新的打开编号");
}

#[tokio::test]
async fn t71_3_补充上报页同样一次提交_计数与锚点各一条() {
    let env = setup();
    start_counting(&env);
    let page = get(&env.app, &format!("/f/{TOKEN}/supplement")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("id=\"supplement-form\""), "打开的是补充上报页");
    assert_eq!(committed_transactions(&env), 1);
    assert_eq!(guard_hits(&env), vec![open_hit(TOKEN)]);
    assert_eq!(form_opens(&env), vec![(hidden(&page.body, "open_id"), 71, NOW_IN_DB.into(), r#"["2026-12-21.night","2026-12-21.early"]"#.into())]);
}

#[tokio::test]
async fn t71_3_不出表单的页面只记计数不记锚点() {
    // 兜底页（设备封存中，#12 第 8 条）：算一次打开，但页面上没有表单，不记锚点
    let env = setup();
    start_counting(&env);
    let sealed = get(&env.app, &format!("/f/{TOKEN_SEALED}")).await;
    assert!(sealed.body.contains("封存") && !sealed.body.contains("id=\"fill-form\""));
    assert_eq!(committed_transactions(&env), 1);
    assert_eq!(guard_hits(&env), vec![open_hit(TOKEN_SEALED)]);
    assert!(form_opens(&env).is_empty());

    // 「确认给下一班填写」二次确认页（Q7 补充⑤）：同样算一次打开、不记锚点；点了「是/不是」带班次再进来才出表单、记锚点
    let env = setup_with("2026-12-21T23:15:00+08:00", GuardSettings::default());
    start_counting(&env);
    let confirm = get(&env.app, &format!("/f/{TOKEN}")).await;
    assert!(confirm.body.contains("确认给下一班填写") && !confirm.body.contains("id=\"fill-form\""));
    assert_eq!(committed_transactions(&env), 1);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'"), 1);
    assert!(form_opens(&env).is_empty());
    let chosen = get(&env.app, &format!("/f/{TOKEN}?shift=2026-12-22.night")).await;
    assert!(chosen.body.contains("id=\"fill-form\""));
    assert_eq!(committed_transactions(&env), 2);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'"), 2);
    assert_eq!(form_opens(&env).len(), 1);
}

#[tokio::test]
async fn t71_3_要过滑块时不记打开计数也不记锚点_只留痕() {
    // 同 IP 同设备窗口内打开满 2 次，第 3 次起要先过滑块（#9 第 1 条）
    let env = setup_with(NOW, GuardSettings { ip_token_opens: 2, ..GuardSettings::default() });
    for _ in 0..2 {
        assert!(get(&env.app, &format!("/f/{TOKEN}")).await.body.contains("id=\"fill-form\""));
    }
    start_counting(&env);
    let blocked = get(&env.app, &format!("/f/{TOKEN}")).await;
    assert_eq!(blocked.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(blocked.body.contains("拖动滑块"));
    assert_eq!(committed_transactions(&env), 1, "被拦下的这次只写一笔留痕");
    assert_eq!(guard_hits(&env).len(), 2, "被滑块拦下的这次不算打开");
    assert_eq!(form_opens(&env).len(), 2, "被滑块拦下的这次没有锚点");
    assert_eq!(count(&env, "SELECT COUNT(*) FROM guard_events WHERE kind='触发滑块验证'"), 1);
}

#[tokio::test]
async fn t71_3_不存在的码只记一笔扫错码_提交出错重出页面只换锚点不算打开() {
    let env = setup();
    start_counting(&env);
    assert_eq!(get(&env.app, "/f/no-such-code").await.status, StatusCode::NOT_FOUND);
    assert_eq!(committed_transactions(&env), 1);
    assert_eq!(guard_hits(&env), vec![(NOW_IN_DB.into(), String::new(), qr_token_digest("no-such-code"), "unknown".into(), 0)]);
    assert!(form_opens(&env).is_empty());

    // 普通表单方式提交一张没签名的表：重出填表页并换一个新锚点，但提交不算「打开页面」
    let env = setup();
    let page = get(&env.app, &format!("/f/{TOKEN}")).await;
    let (open_id, biz_date, shift_key) = (hidden(&page.body, "open_id"), hidden(&page.body, "biz_date"), hidden(&page.body, "shift_key"));
    start_counting(&env);
    let fields = [("open_id", open_id.as_str()), ("biz_date", biz_date.as_str()), ("shift_key", shift_key.as_str()), ("status_11", "normal"), ("status_12", "normal")];
    let refused = post_plain(&env.app, &format!("/f/{TOKEN}/submit"), &fields).await;
    assert!(refused.body.contains("请在最后一栏签上你的姓名"));
    // 上传耗时样本是应答之后另外写的一笔（#28④），等它写完再数，否则先后不定、时过时不过
    while count(&env, "SELECT COUNT(*) FROM upload_timings") == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(committed_transactions(&env), 2, "只有新锚点与上传耗时样本两笔");
    assert_eq!(guard_hits(&env), vec![open_hit(TOKEN)], "还是打开页面时那一条");
    assert_eq!(form_opens(&env).len(), 2);
    assert_ne!(hidden(&refused.body, "open_id"), open_id);
}

// ------------------------------------------------------------------ ② 页面压缩与内联样式

/// 样例设备（虚构）：绑的模板照仓库 sample/样例点检表模板-数控机床.xlsx 的 11 个日检项（3 个数值项带正常范围）。
const TOKEN_SAMPLE: &str = "tok-71-sample";

/// 数值项的正常范围：（下限, 上限, 单位）。
type SampleRange = (f64, f64, &'static str);
/// 样例模板的一个点检项：（部位, 项目, 标准, 方法, 正常范围——只有数值项有）。
type SampleItem = (&'static str, &'static str, &'static str, &'static str, Option<SampleRange>);

/// 仓库样例模板的 11 个点检项。
const SAMPLE_ITEMS: [SampleItem; 11] = [
    ("主轴系统", "主轴运转声音", "运转平稳，无异常噪声、振动", "听诊、目视", None),
    ("润滑系统", "润滑油油位", "油位在油标上下刻度线之间", "目视", None),
    ("润滑系统", "导轨润滑油膜", "导轨面油膜均匀，无干摩擦痕迹", "目视", None),
    ("液压系统", "液压系统油压", "压力表读数稳定，无明显波动", "仪表读取", Some((0.4, 0.6, "MPa"))),
    ("气动系统", "气源处理压力", "三联件压力表读数在规定范围", "仪表读取", Some((0.5, 0.7, "MPa"))),
    ("电气系统", "电气柜内温度", "柜内通风良好，温度在规定范围", "温度计", Some((15.0, 40.0, "℃"))),
    ("冷却系统", "冷却液液位", "液位不低于下限刻度，冷却液无变质", "目视", None),
    ("防护装置", "防护门安全联锁", "开门即停机，联锁动作可靠", "试动作", None),
    ("安全装置", "急停按钮功能", "按下急停设备立即停止，复位正常", "试动作", None),
    ("排屑系统", "排屑器运转", "运转正常，无卡滞、异响", "目视", None),
    ("紧固状态", "地脚螺栓紧固", "地脚螺栓无松动，设备无异常晃动", "目视、手感", None),
];

/// 把样例模板与样例设备导进本机库（比现有配置新，整体替换）。
fn apply_sample_template(env: &mut Env) {
    let items = SAMPLE_ITEMS
        .iter()
        .enumerate()
        .map(|(index, (part, name, standard, method, range))| ConfigItem {
            id: 101 + index as i64,
            seq: 1 + index as i64,
            part: (*part).into(),
            name: (*name).into(),
            standard: (*standard).into(),
            method: (*method).into(),
            fill_kind: if range.is_some() { "numeric" } else { "check" }.into(),
            range_low: range.map(|r| r.0),
            range_high: range.map(|r| r.1),
            low_inclusive: true,
            high_inclusive: true,
            range_unit: range.map(|r| r.2.to_string()).unwrap_or_default(),
            required: false,
            safety_critical: *name == "急停按钮功能",
        })
        .collect();
    let payload = ConfigPayload {
        generated_at: "2026-12-12T08:00:00+08:00".into(),
        templates: vec![ConfigTemplate { id: 1, name: "数控机床日常点检表（样例模板）".into(), version: 1, items }],
        devices: vec![device(73, "D-73", TOKEN_SAMPLE, "在用")],
        ..sample_config()
    };
    assert!(apply_config(&mut env.watcher, &payload).expect("导入样例模板"));
}

/// 发一个 GET，可带 Accept-Encoding；返回（状态, 响应头, 原始响应体字节）。
async fn get_raw(app: &Router, path: &str, accept_encoding: Option<&str>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut builder = Request::get(path);
    if let Some(value) = accept_encoding {
        builder = builder.header(header::ACCEPT_ENCODING, value);
    }
    let response = app.clone().oneshot(builder.body(Body::empty()).expect("请求")).await.expect("请求");
    let (status, headers) = (response.status(), response.headers().clone());
    let body = response.into_body().collect().await.expect("读体").to_bytes().to_vec();
    (status, headers, body)
}

fn gunzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(bytes).read_to_end(&mut plain).expect("响应体是合法的 gzip");
    plain
}

/// 工单 #71 改动前，样例填表页（11 个点检项）未压缩的字节数（当时不压缩，下发的就是这么多）。
const BYTES_BEFORE_TICKET_71: usize = 71_196;
/// 样例填表页压缩后下发字节数的预算。
///
/// 压出来多大取决于链进来的是哪个 deflate 实现，而这由整个构建里的依赖一起决定：只编采集端（`cargo test -p ei-collector`）
/// 时是 miniz_oxide，实测 17,748 字节；整个工作区一起编（`cargo test --workspace`，CI 这样跑；正式的 ei-app 二进制也带着
/// 主系统读写 Excel 用的 zip 库，它打开了 zlib-rs）时是 zlib-rs，实测 18,318 字节。预算要两种都容得下——原先的 18,000
/// 是只按前一种量的，整个工作区一起跑时过不了。
const COMPRESSED_BYTES_BUDGET: usize = 19_000;

/// 每次打开页面都换一个随机的表单打开编号：比对两次打开的页面前先把它抹成同一个占位。
fn without_open_id(page: &[u8]) -> String {
    let page = String::from_utf8(page.to_vec()).expect("页面是 UTF-8");
    let open_id = hidden(&page, "open_id");
    page.replace(&open_id, "（打开编号）")
}

/// 一份带铭牌照、填写完整的页面脚本方式（回 JSON）点检提交。
fn full_submission(page: &str, accept_encoding: Option<&str>) -> Request<Body> {
    let (open_id, biz_date, shift_key) = (hidden(page, "open_id"), hidden(page, "biz_date"), hidden(page, "shift_key"));
    let fields = [("open_id", open_id.as_str()), ("biz_date", biz_date.as_str()), ("shift_key", shift_key.as_str()), ("signer", "张三"), ("status_11", "normal"), ("status_12", "normal")];
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"plate_file\"; filename=\"p.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
    body.extend_from_slice(&ei_core::photo::sample_jpeg(1, None));
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let mut builder = Request::post(format!("/f/{TOKEN}/submit"))
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .header(header::CONTENT_LENGTH, body.len())
        .header("X-Submit-Mode", "async");
    if let Some(value) = accept_encoding {
        builder = builder.header(header::ACCEPT_ENCODING, value);
    }
    builder.body(Body::from(body)).expect("请求")
}

/// 上传耗时样本是应答发出后在后台线程里写库的：等它落库（最多 5 秒），返回（收妥结果, 请求体字节数）。
async fn upload_timing_sample(env: &Env) -> (String, i64) {
    for _ in 0..100 {
        let found = env.watcher.query_row("SELECT outcome, body_bytes FROM upload_timings", [], |row| Ok((row.get(0)?, row.get(1)?)));
        if let Ok(sample) = found {
            return sample;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("5 秒内没等到上传耗时样本");
}

#[tokio::test]
async fn t71_2_声明收gzip的客户端拿到压缩的填表页_解回原文一致_字节数有数() {
    let mut env = setup();
    apply_sample_template(&mut env);
    let path = format!("/f/{TOKEN_SAMPLE}");

    // 不声明收压缩的客户端（老浏览器、脚本）：照常拿未压缩的页面
    let (status, plain_headers, plain) = get_raw(&env.app, &path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(plain_headers.get(header::CONTENT_ENCODING).is_none(), "没声明收压缩就不压");
    assert!(String::from_utf8_lossy(&plain).contains("id=\"fill-form\""));
    // 明说不收 gzip 的也一样
    for refuses in ["identity", "gzip;q=0", "br"] {
        let (_, headers, body) = get_raw(&env.app, &path, Some(refuses)).await;
        assert!(headers.get(header::CONTENT_ENCODING).is_none(), "Accept-Encoding: {refuses} 不该拿到 gzip");
        assert_eq!(without_open_id(&body), without_open_id(&plain));
    }

    // 手机浏览器的写法：声明收 gzip —— 响应带压缩头，解回来与未压缩的页面逐字节相同（只有每次打开都换的打开编号不同）
    let (status, headers, compressed) = get_raw(&env.app, &path, Some("gzip, deflate, br")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"));
    assert!(headers.get(header::VARY).and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")), "中间缓存要按 Accept-Encoding 分开存");
    assert_eq!(headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()), Some("text/html; charset=utf-8"));
    assert_eq!(without_open_id(&gunzip(&compressed)), without_open_id(&plain));
    // #28⑥：表单页不许缓存，压不压都一样
    for headers in [&plain_headers, &headers] {
        assert_eq!(headers.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("no-store"));
    }

    // 字节数（工单 #71②）：改动前这张样例页未压缩 71,196 字节、不压缩下发。
    // 内联样式收成样式类后未压缩 63,977 字节、压缩后 15,512 字节；之后工单 #71① 的提交前预检脚本又加回约 4.5 千字节
    // （压缩后约 1.6 千字节）。这里只卡住「比改动前小」与压缩后的量级，免得页面不知不觉又长回去
    eprintln!("样例填表页（11 个点检项）：未压缩 {} 字节，gzip 压缩后实际下发 {} 字节", plain.len(), compressed.len());
    assert!(plain.len() < BYTES_BEFORE_TICKET_71, "未压缩的页面应小于改动前的 {BYTES_BEFORE_TICKET_71} 字节，实际 {}", plain.len());
    assert!(compressed.len() < COMPRESSED_BYTES_BUDGET, "压缩后应在 {COMPRESSED_BYTES_BUDGET} 字节以内，实际 {}", compressed.len());
    // 故障照上传位不再逐个带内联样式
    let page = String::from_utf8_lossy(&plain);
    assert_eq!(page.matches("class=\"photo-pick system-pick\">").count(), 33, "11 个点检项各 3 个故障照上传位");
    assert!(!page.contains("style=\"display:block;border:2px dashed"));
}

#[tokio::test]
async fn t71_2_json应答同样压缩_上传计时照常判断收妥() {
    let env = setup();
    let page = get(&env.app, &format!("/f/{TOKEN}")).await;
    // 页面脚本方式提交（回 JSON），浏览器声明收 gzip
    let response = env.app.clone().oneshot(full_submission(&page.body, Some("gzip"))).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(header::CONTENT_ENCODING).and_then(|v| v.to_str().ok()), Some("gzip"));
    assert!(response.headers().get_all(header::SET_COOKIE).iter().any(|v| v.to_str().is_ok_and(|v| v.starts_with("edit_"))), "修改凭证 Cookie 照常下发");
    let body = response.into_body().collect().await.expect("读体").to_bytes();
    let answer: serde_json::Value = serde_json::from_slice(&gunzip(&body)).expect("解回来是 JSON");
    assert_eq!(answer["ok"], true);
    assert!(answer["receipt_url"].as_str().is_some_and(|url| url.starts_with(&format!("/f/{TOKEN}/r/"))));
    // 压缩层在最外面：里层的上传计时读到的仍是未压缩的 JSON，「已收妥」判得出来；请求体照常计字节
    let (outcome, body_bytes) = upload_timing_sample(&env).await;
    assert_eq!(outcome, "received");
    assert!(body_bytes > 0);
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records WHERE record_kind='submission'"), 1);
}

// ------------------------------------------------------------------ ① 提交前预检

/// 不带脚本的普通表单提交（可带 Cookie）：返回（状态, 页面）。
async fn post_form(app: &Router, fields: &[(&str, &str)], cookie: Option<&str>) -> Resp {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    let mut builder = Request::post(format!("/f/{TOKEN}/submit")).header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"));
    if let Some(cookie) = cookie {
        builder = builder.header(header::COOKIE, cookie);
    }
    let response = app.clone().oneshot(builder.body(Body::from(body)).expect("请求")).await.expect("请求");
    let status = response.status();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body }
}

/// 服务端退回页面里的问题提示（id="problem" 那一块；模板把「/」转义成了 `&#x2f;`，这里还原）。
fn problem_of(page: &str) -> String {
    let marker = "id=\"problem\">";
    let start = page.find(marker).unwrap_or_else(|| panic!("页面里没有问题提示")) + marker.len();
    page[start..].split("</div>").next().unwrap_or_default().replace("&#x2f;", "/")
}

#[tokio::test]
async fn t71_1_页面带着预检入口_服务端四项校验原样保留() {
    let env = setup();
    let page = get(&env.app, &format!("/f/{TOKEN}")).await;
    // 页面：填表页登记了提交前预检，共用的提交脚本在发送前调它，汇总区在提交按钮上方
    assert!(page.body.contains("window.submitPrecheck=function"), "填表页要登记提交前预检");
    assert!(page.body.contains("!window.submitPrecheck||window.submitPrecheck()"), "共用提交脚本发送前要调预检");
    assert!(page.body.contains("id=\"precheck-summary\""));

    // 服务端：不带脚本的普通表单，四项照旧由服务端退回并说明（页面预检照的就是这几条口径）
    let (open_id, biz_date, shift_key) = (hidden(&page.body, "open_id"), hidden(&page.body, "biz_date"), hidden(&page.body, "shift_key"));
    let base = [("open_id", open_id.as_str()), ("biz_date", biz_date.as_str()), ("shift_key", shift_key.as_str())];
    let with = |extra: &[(&'static str, &'static str)]| -> Vec<(&str, &str)> { base.iter().copied().chain(extra.iter().copied()).collect() };

    // 没签名（空着；只有空白——半角、全角空格与 U+0085 都算空白）
    for signer in ["", " \u{3000} ", "\u{85}"] {
        let answer = post_form(&env.app, &with(&[("signer", signer), ("status_11", "normal"), ("status_12", "normal")]), None).await;
        assert_eq!(answer.status, StatusCode::OK);
        assert_eq!(problem_of(&answer.body), "请在最后一栏签上你的姓名", "签名 {signer:?}");
    }
    // 有项没选
    let answer = post_form(&env.app, &with(&[("signer", "张三"), ("status_11", "normal")]), None).await;
    assert_eq!(problem_of(&answer.body), "还有 1 项没选「正常/异常」：「急停按钮功能」。请逐项点选（没有异常的可用每组底部的「本组全部正常」）");
    // 首次提交没拍铭牌（U+FEFF 不在服务端的空白字符集里：这样的签名服务端当它签了，页面预检也就不拦）
    for signer in ["张三", "\u{feff}"] {
        let answer = post_form(&env.app, &with(&[("signer", signer), ("status_11", "normal"), ("status_12", "normal")]), None).await;
        assert_eq!(problem_of(&answer.body), "本班第一次提交必须拍设备标识牌（铭牌）照片", "签名 {signer:?}");
    }
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 0, "退回的都没有入库");

    // 交上首版，拿到修改凭证
    let response = env.app.clone().oneshot(full_submission(&page.body, None)).await.expect("请求");
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("edit_"))
        .and_then(|v| v.split(';').next())
        .expect("修改凭证 Cookie")
        .to_string();
    // 改单没勾确认：原手机再交，不勾「确认按修改处理」
    let edit_page = get(&env.app, &format!("/f/{TOKEN}")).await;
    let (open_id, biz_date, shift_key) = (hidden(&edit_page.body, "open_id"), hidden(&edit_page.body, "biz_date"), hidden(&edit_page.body, "shift_key"));
    let fields = [("open_id", open_id.as_str()), ("biz_date", biz_date.as_str()), ("shift_key", shift_key.as_str()), ("signer", "张三"), ("status_11", "normal"), ("status_12", "normal")];
    let answer = post_form(&env.app, &fields, Some(&cookie)).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(problem_of(&answer.body).contains("如要修改，请勾选「确认按修改处理」后再提交"), "{}", problem_of(&answer.body));
    assert_eq!(count(&env, "SELECT COUNT(*) FROM records"), 1, "没勾确认的这次没有生成新版本");
}
