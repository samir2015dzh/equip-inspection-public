//! 2026-12-30 通读采集端代码查出的一批缺陷，每条一个复现（都是虚构数据）。
//!
//! 并发类的复现不靠碰运气：测试先用另一条连接占住全库写锁，几份请求都走到「等写锁」那一步再放开，先后就固定了。

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use chrono::Duration;
use ei_collector::form::UploadLimits;
use ei_collector::guard::GuardSettings;
use ei_collector::ops::SiteOptions;
use ei_collector::web::{AppState, RateLimits};
use ei_collector::worker::{apply_config, import_config_packages};
use ei_collector::{Clock, CollectorConfig, backup};
use ei_core::calendar::{FactoryTime, factory_now, moment_text, parse_moment};
use ei_core::contract::*;
use ei_core::ferry_package::{self, Kind, qr_token_digest};
use http_body_util::BodyExt;
use rusqlite::Connection;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

const TOKEN: &str = "tok-review";
const PASS: &str = "test-pass-review";
const BOUNDARY: &str = "----reviewBoundary";
/// 早班上班一小时：上一班（晚班）还在迟交护栏内。
const NOW: &str = "2026-12-21T09:30:00+08:00";

fn config_in(dir: &Path) -> CollectorConfig {
    CollectorConfig {
        data_dir: dir.join("data"),
        ferry_outbox: dir.join("outbox"),
        config_inbox: dir.join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    }
}

fn payload(generated_at: &str, device_name: &str) -> ConfigPayload {
    ConfigPayload {
        generated_at: generated_at.into(),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "数控机床日常点检表".into(),
            version: 1,
            items: vec![ConfigItem {
                id: 11,
                seq: 1,
                part: "主轴系统".into(),
                name: "主轴运转声音".into(),
                standard: "无异响".into(),
                method: "听".into(),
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
            device_id: 7,
            code: "D-07".into(),
            name: device_name.into(),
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
        abnormal_report_enabled: ConfigAbnormalReport::Whole(true),
        shift_work_hours: None,
    }
}

struct Env {
    _dir: tempfile::TempDir,
    config: CollectorConfig,
    state: AppState,
    now: Arc<Mutex<FactoryTime>>,
    app: Router,
}

impl Env {
    /// 把服务器时钟拨到某个时刻，返回同一个应用。
    fn at(&self, now: &str) -> Router {
        *self.now.lock().expect("时钟锁") = parse_moment(now).expect("合法时刻");
        self.app.clone()
    }
}

/// 时刻固定在 `now`；每小时限额 `records` 条；滑块的提交阈值调高（这里不测滑块）。
fn setup(now: &str, records: i64) -> Env {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let now = Arc::new(Mutex::new(parse_moment(now).expect("合法时刻")));
    let shared = now.clone();
    let clock: Clock = Arc::new(move || *shared.lock().expect("时钟锁"));
    let upload = UploadLimits { max_photo_bytes: 1024 * 1024, max_form_bytes: 8 * 1024 * 1024 };
    let rate = RateLimits { records_per_hour: records, photos_per_hour: 30 };
    let options = SiteOptions { guard: GuardSettings { ip_token_submits: 1000, ..GuardSettings::default() }, ..SiteOptions::default() };
    let state = AppState::with_options(config.clone(), clock, upload, rate, options).expect("建状态");
    apply_config(&mut config.connect().expect("连库"), &payload("2026-12-20T08:00:00+08:00", "测试机D-07")).expect("收配置");
    Env { _dir: dir, app: ei_collector::router(state.clone()), state, now, config }
}

struct Resp {
    status: StatusCode,
    body: String,
    cookie: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("应是 JSON：{}", self.body))
    }
}

async fn send(app: &Router, mut request: Request<Body>) -> Resp {
    request.extensions_mut().insert(ConnectInfo("10.0.0.5:40000".parse::<std::net::SocketAddr>().expect("地址")));
    let response = app.clone().oneshot(request).await.expect("请求");
    let status = response.status();
    let cookie = response.headers().get(header::SET_COOKIE).and_then(|v| v.to_str().ok()).and_then(|v| v.split(';').next()).unwrap_or_default().to_string();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.expect("读体").to_bytes()).to_string();
    Resp { status, body, cookie }
}

async fn get(app: &Router, path: &str, cookie: &str) -> Resp {
    send(app, Request::get(path).header(header::COOKIE, cookie).body(Body::empty()).expect("请求")).await
}

/// 页面脚本方式（回 JSON）提交带照片的表单。
async fn post(app: &Router, path: &str, fields: &[(&str, &str)], files: &[(&str, Vec<u8>)], cookie: &str) -> Resp {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    for (name, data) in files {
        body.extend_from_slice(format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"p.jpg\"\r\n\r\n").as_bytes());
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    let request = Request::post(path)
        .header(header::CONTENT_TYPE, format!("multipart/form-data; boundary={BOUNDARY}"))
        .header(header::COOKIE, cookie)
        .header("X-Submit-Mode", "async")
        .body(Body::from(body))
        .expect("请求");
    send(app, request).await
}

fn plate() -> Vec<u8> {
    ei_core::photo::sample_jpeg(1, parse_moment("2026-12-21T09:20:00+08:00").as_ref())
}

/// 给某个班次的一份点检（全部正常）。
fn check<'a>(biz_date: &'a str, shift_key: &'a str, submit_id: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![("biz_date", biz_date), ("shift_key", shift_key), ("submit_id", submit_id), ("signer", "张三"), ("status_11", "normal")]
}

fn count(config: &CollectorConfig, sql: &str) -> i64 {
    config.connect().expect("连库").query_row(sql, [], |row| row.get(0)).expect("查询")
}

/// 占住全库写锁，等 `requests` 份请求都排到写锁跟前再放开，返回各自的应答。
async fn released_together(env: &Env, requests: Vec<Request<Body>>) -> Vec<Resp> {
    let holder = env.config.connect().expect("连库");
    holder.execute_batch("BEGIN IMMEDIATE").expect("占写锁");
    let running: Vec<_> = requests
        .into_iter()
        .map(|request| {
            let app = env.app.clone();
            tokio::spawn(async move { send(&app, request).await })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    holder.execute_batch("ROLLBACK").expect("放开写锁");
    let mut done = Vec::new();
    for task in running {
        done.push(task.await.expect("请求"));
    }
    done
}

/// 业务规格「2026-12-12 补充口径」第 1 条：每台设备每小时 12 次提交。几份同时到、都在写入之前各自判过「没超」的，不能一起冲过上限。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 每小时限额_并发提交冲不过上限() {
    let env = setup(NOW, 2);
    let requests = (0..6)
        .map(|index| {
            Request::post(format!("/f/{TOKEN}/exception"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("submit_id=race-limit-{index}&reason=%E5%81%9C%E6%9C%BA%E7%BB%B4%E4%BF%AE&declarer=A")))
                .expect("请求")
        })
        .collect();
    let answers = released_together(&env, requests).await;
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM records"), 2, "上限是 2 条");
    assert_eq!(answers.iter().filter(|a| a.status == StatusCode::SEE_OTHER).count(), 2);
    let refused: Vec<_> = answers.iter().filter(|a| a.status == StatusCode::TOO_MANY_REQUESTS).collect();
    assert_eq!(refused.len(), 4);
    assert!(refused.iter().all(|a| a.body.contains("达到每小时 2 次的上限")), "超限的当场说清：{}", refused[0].body);
    assert_eq!(count(&env.config, "SELECT COALESCE(SUM(times),0) FROM guard_events WHERE kind='超出每小时提交上限'"), 4, "每一次超限都留痕");
}

/// 工单 #79③：同一份提交两次重发同时到，只有一次真换成了凭证；没换成的不能把一个库里没有的凭证发给手机（会盖掉有效的那个）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 补发修改凭证_同时重发两次_发出去的都是有效凭证() {
    let env = setup(NOW, 50);
    let fields = check("2026-12-21", "early", "resend-11111111-2222-3333-4444-555555");
    let first = post(&env.app, &format!("/f/{TOKEN}/submit"), &fields, &[("plate_file", plate())], "").await;
    assert_eq!(first.json()["ok"], true, "{}", first.body);
    let resend = |_| {
        Request::post(format!("/f/{TOKEN}/recover-edit"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("submit_id=resend-11111111-2222-3333-4444-555555"))
            .expect("请求")
    };
    let answers = released_together(&env, (0..2).map(resend).collect()).await;
    let kept: String = env.config.connect().expect("连库").query_row("SELECT edit_token_hash FROM records", [], |r| r.get(0)).expect("摘要");
    let issued: Vec<&str> = answers.iter().filter_map(|a| a.cookie.split_once('=').map(|(_, value)| value)).collect();
    assert!(!issued.is_empty(), "至少一次换到了凭证");
    for value in issued {
        assert_eq!(qr_token_digest(value), kept, "发给手机的凭证要与库里的对得上");
    }
}

/// #28②、业务规格 第 5 条：主系统那边时钟偏快过、又校准回来——偏快时生成的配置包不能把之后的新配置挡在外面。
#[test]
fn 主系统时钟偏快后校准_新配置照收() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    config.initialize().expect("建库");
    let mut connection = config.connect().expect("连库");
    let device = |connection: &Connection| connection.query_row("SELECT name FROM devices", [], |r| r.get::<_, String>(0)).expect("设备");
    let ahead = moment_text(&(factory_now() + Duration::hours(2)));
    assert!(apply_config(&mut connection, &payload(&ahead, "偏快两小时时发的")).expect("收配置"));
    let corrected = moment_text(&(factory_now() + Duration::milliseconds(1)));
    assert!(apply_config(&mut connection, &payload(&corrected, "校准之后发的")).expect("收配置"), "校准之后发的更新，不该等两小时");
    assert_eq!(device(&connection), "校准之后发的");
    // 正常情形的口径不变：同一份再来一遍、比它旧的都不收
    assert!(!apply_config(&mut connection, &payload(&corrected, "同一份")).expect("收配置"));
    assert!(!apply_config(&mut connection, &payload("2026-12-01T08:00:00+08:00", "旧的")).expect("收配置"));
    assert_eq!(device(&connection), "校准之后发的");
}

/// 配置包积压（摆渡断了几天又通）：只落库最新的一份，其余照常归档；最新那份是坏包时用次新的。
#[test]
fn 配置包积压_只应用最新的有效一份_其余归档() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    config.initialize().expect("建库");
    let write = |generated_at: &str, name: &str| {
        let mut content = payload(generated_at, name);
        if name == "坏包" {
            content.devices.push(content.devices[0].clone()); // 设备编号重复，落库时撞主键
        }
        let at = parse_moment(generated_at).expect("时刻").with_timezone(&chrono::Utc);
        let (_, file, data) = ferry_package::build_package(Kind::Config, &serde_json::to_value(content).expect("JSON"), PASS, at);
        ferry_package::write_atomically(&config.config_inbox, &file, &data).expect("写包");
    };
    for (hour, name) in [(1, "第一份"), (2, "第二份"), (3, "第三份"), (4, "坏包")] {
        write(&format!("2026-12-21T0{hour}:00:00+08:00"), name);
    }
    let mut connection = config.connect().expect("连库");
    assert_eq!(import_config_packages(&config, &mut connection).expect("收配置"), 1, "整表只重写一次");
    let name: String = connection.query_row("SELECT name FROM devices", [], |r| r.get(0)).expect("设备");
    assert_eq!(name, "第三份");
    assert!(ferry_package::list_ready_packages(&config.config_inbox).is_empty());
    assert_eq!(ferry_package::list_ready_packages(&config.data_dir.join("config-archive")).len(), 3);
    assert_eq!(ferry_package::list_ready_packages(&config.data_dir.join("config-rejected")).len(), 1);
}

/// 业务规格 第 5 条：本班第一次提交必须有铭牌照。直拍失败时页面塞进来的 4 字节 "null" 不是照片，不能当铭牌照收下。
#[tokio::test]
async fn 不是图片的文件不当照片收() {
    let env = setup(NOW, 50);
    let path = format!("/f/{TOKEN}/submit");
    let refused = post(&env.app, &path, &check("2026-12-21", "early", "null-photo-1"), &[("plate_camera", b"null".to_vec())], "").await;
    assert_eq!(refused.json()["ok"], false);
    assert!(refused.body.contains("不是照片"), "{}", refused.body);
    // 故障照同样看
    let mut abnormal = check("2026-12-21", "early", "null-photo-2");
    abnormal.retain(|(name, _)| *name != "status_11");
    abnormal.extend([("status_11", "abnormal"), ("note_11", "异响")]);
    let refused = post(&env.app, &path, &abnormal, &[("plate_file", plate()), ("fault_11", b"null".to_vec())], "").await;
    assert!(refused.body.contains("不是照片"), "{}", refused.body);
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM records"), 0);
    // 主系统解不开的 HEIC（iPhone 原图）仍照收、事后标「格式待人工核查」（业务规格 第 2 条：自动校验一律不拦截）
    let heic = b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00mif1heic".to_vec();
    let kept = post(&env.app, &path, &check("2026-12-21", "early", "heic-photo-1"), &[("plate_file", heic)], "").await;
    assert_eq!(kept.json()["ok"], true, "{}", kept.body);
}

/// 业务规格 第 5、6 条：改单页开过了迟交护栏，提交被切回当前班次。当前班次还没人交过，要拍铭牌——改单页上没有拍照入口，
/// 应答里要告诉页面「换一张表」，否则怎么点都是「必须拍铭牌」。
#[tokio::test]
async fn 改单页过了护栏_应答告诉页面当前班次有没有记录与该开哪张表() {
    let env = setup("2026-12-21T09:30:00+08:00", 50);
    let path = format!("/f/{TOKEN}/submit");
    let first = post(&env.app, &path, &check("2026-12-21", "night", "over-guard-1"), &[("plate_file", plate())], "").await;
    assert_eq!(first.json()["ok"], true, "{}", first.body);
    // 过了晚班的迟交护栏（10:30）再交改单
    let later = env.at("2026-12-21T10:40:00+08:00");
    let mut change = check("2026-12-21", "night", "over-guard-2");
    change.push(("confirm_modify", "1"));
    let switched = post(&later, &path, &change, &[], &first.cookie).await.json();
    assert_eq!((switched["shift_key"].as_str(), switched["has_record"].as_bool()), (Some("early"), Some(false)), "{switched}");
    let reopen = switched["reopen"].as_str().expect("该开的表").to_string();
    // 照页面原来的做法只换班次再交，永远缺铭牌；开了该开的那张表就有拍照入口
    let mut stuck = check("2026-12-21", "early", "over-guard-3");
    stuck.push(("confirm_modify", "1"));
    assert!(post(&later, &path, &stuck, &[], &first.cookie).await.body.contains("必须拍设备标识牌"));
    let page = get(&later, &reopen, &first.cookie).await;
    assert!(page.body.contains("name=\"plate_camera\"") && !page.body.contains("name=\"confirm_modify\""));
}

/// 收下一条记录（带暂存照片），返回记录编号。
async fn accepted(env: &Env, submit_id: &'static str) -> String {
    let done = post(&env.app, &format!("/f/{TOKEN}/submit"), &check("2026-12-21", "early", submit_id), &[("plate_file", plate())], "").await;
    assert_eq!(done.json()["ok"], true, "{}", done.body);
    env.config.connect().expect("连库").query_row("SELECT submission_uuid FROM records", [], |r| r.get(0)).expect("编号")
}

/// 工单 #58：恢复备份时现有库里还有没送走的点检，默认不许恢复；明确说了不要，照片与旧库一起挪走、不删。
#[tokio::test]
async fn 恢复备份_有没送走的记录先拒绝_明确不要时照片随旧库挪走() {
    let env = setup(NOW, 50);
    let backups = env.config.data_dir.with_file_name("backups");
    let id = backup::run(&env.config.data_dir, &backups).expect("备份").id;
    let uuid = accepted(&env, "restore-unsent-1").await;
    let refused = backup::restore(&env.config.data_dir, &backups, &id, false).unwrap_err().to_string();
    assert!(refused.contains("1 条") && refused.contains("--discard-unsent"), "{refused}");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM records"), 1, "拒绝时库没动");
    assert!(env.config.spool_dir().join(&uuid).join("plate").exists(), "拒绝时照片没动");

    let (_, replaced) = backup::restore(&env.config.data_dir, &backups, &id, true).expect("恢复");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM records"), 0);
    assert!(!env.config.spool_dir().join(&uuid).exists(), "恢复后的库里没有这条，照片不留在暂存区等着被当无主删掉");
    assert_eq!(std::fs::read(replaced.expect("旧库目录").join("spool").join(&uuid).join("plate")).expect("照片还在"), plate());
}

/// 工单 #58、#8 第 4 条：备份之后已经送走的记录，照片早删了；恢复回来不能又当成「还没送」——封不了包，心跳水位线会一直停在它的收妥时刻。
#[tokio::test]
async fn 恢复备份_备份之后已送走的记录_恢复回来仍算送走() {
    let env = setup(NOW, 50);
    let backups = env.config.data_dir.with_file_name("backups");
    accepted(&env, "restore-sent-1").await;
    let id = backup::run(&env.config.data_dir, &backups).expect("备份").id;
    let mut connection = env.config.connect().expect("连库");
    let pack = |connection: &mut Connection| {
        let settings = ei_collector::worker::FixedPackSettings { records: 10, bytes: 1 << 20 };
        ei_collector::worker::package_pending(&env.config, connection, &settings).expect("封包")
    };
    assert_eq!(pack(&mut connection), 1);
    drop(connection);
    backup::restore(&env.config.data_dir, &backups, &id, false).expect("都送走了可以恢复");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM records WHERE packaged_at IS NULL"), 0);
    assert_eq!(pack(&mut env.config.connect().expect("连库")), 0, "没有要重新封的包");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM task_queue WHERE state<>'done'"), 0);
}

/// 工单 #58：恢复做到一半断电（旧库已挪走、新库还没就位），服务不能自己建一个空库接着跑；重跑恢复能接着做完。
#[test]
fn 恢复做到一半断电_服务不起空库_重跑恢复即可() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = config_in(dir.path());
    let backups = dir.path().join("backups");
    config.initialize().expect("建库");
    apply_config(&mut config.connect().expect("连库"), &payload("2026-12-20T08:00:00+08:00", "测试机D-07")).expect("收配置");
    let id = backup::run(&config.data_dir, &backups).expect("备份").id;
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(config.data_dir.join(format!("collector.db{suffix}")));
    }
    std::fs::write(config.data_dir.join("collector.db.restore-part"), b"x").expect("半截");
    assert!(config.initialize().unwrap_err().to_string().contains("恢复"), "要说清是恢复没做完");
    assert!(!config.database_path().exists());
    backup::restore(&config.data_dir, &backups, &id, false).expect("重跑恢复");
    config.initialize().expect("照常启动");
    assert_eq!(count(&config, "SELECT COUNT(*) FROM devices"), 1);
}

/// 外网不用凭证就能触发的几样（打开页面、扫无效码、要滑块题、被滑块拦下）只进内存：别人占着写锁时照样当场应答，
/// 判断要不要过滑块时没落库的也算数，落库以后一笔不少（#9 第 1 条、业务规格「2026-12-12 补充口径」第 5 条）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 乱刷不占写锁_计数与留痕照样准() {
    let env = setup(NOW, 50);
    env.state.inner().ledger.run_in_background();
    let holder = env.config.connect().expect("连库");
    holder.execute_batch("BEGIN IMMEDIATE").expect("占写锁");
    let started = std::time::Instant::now();
    let page = get(&env.app, &format!("/f/{TOKEN}"), "").await;
    assert_eq!(page.status, StatusCode::OK);
    // 提交地址不经滑块：到了阈值（30）不再逐笔记，照样回「二维码无效」
    for index in 0..40 {
        assert_eq!(post(&env.app, &format!("/f/bad-{index}/submit"), &[], &[], "").await.status, StatusCode::NOT_FOUND);
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "写锁被占着也不用等：{:?}", started.elapsed());
    holder.execute_batch("ROLLBACK").expect("放开写锁");
    // 同一来源再打开什么都要先过滑块；连着要题，要到上限为止
    for _ in 0..5 {
        assert_eq!(get(&env.app, &format!("/f/{TOKEN}"), "").await.status, StatusCode::TOO_MANY_REQUESTS);
    }
    let mut refused = 0;
    for _ in 0..60 {
        let answer = send(&env.app, Request::post("/guard/slider/challenge").body(Body::empty()).expect("请求")).await;
        refused += i64::from(answer.status == StatusCode::TOO_MANY_REQUESTS);
    }
    assert_eq!(refused, 10, "同一来源窗口内最多 50 道题");

    env.state.inner().ledger.flush().expect("落库");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM guard_hits WHERE kind='unknown'"), 30);
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM guard_hits WHERE kind='open'"), 1);
    assert_eq!(count(&env.config, "SELECT times FROM guard_events WHERE kind='触发滑块验证'"), 5, "一分钟内合并成一条，次数一次不少");
    assert_eq!(count(&env.config, "SELECT times FROM guard_events WHERE kind='滑块题目申请过频'"), 10);
}

/// Q7：表单打开锚点还没落库时就交了表，照样按打开那一刻算。
#[tokio::test]
async fn 打开锚点还没落库就提交_照样认得出() {
    let env = setup(NOW, 50);
    env.state.inner().ledger.run_in_background();
    let holder = env.config.connect().expect("连库");
    holder.execute_batch("BEGIN IMMEDIATE").expect("占写锁"); // 占着写锁，锚点落不了库
    let page = get(&env.app, &format!("/f/{TOKEN}?shift=2026-12-21.night"), "").await;
    let open_id = page.body.split("name=\"open_id\" value=\"").nth(1).and_then(|rest| rest.split('"').next()).expect("打开编号").to_string();
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM form_opens"), 0);
    // 迟交护栏过后再交：认得出锚点，说得出是过了护栏；认不出时只会说「不在可选范围」
    let later = env.at("2026-12-21T10:40:00+08:00");
    let mut fields = check("2026-12-21", "night", "anchor-0001");
    fields.push(("open_id", &open_id));
    let answer = post(&later, &format!("/f/{TOKEN}/submit"), &fields, &[], "").await;
    assert!(answer.body.contains("迟交护栏"), "{}", answer.body);
    holder.execute_batch("ROLLBACK").expect("放开写锁");
    env.state.inner().ledger.flush().expect("落库");
    assert_eq!(count(&env.config, "SELECT COUNT(*) FROM form_opens WHERE opened_at LIKE '2026-12-21T09:30%'"), 1);
}
