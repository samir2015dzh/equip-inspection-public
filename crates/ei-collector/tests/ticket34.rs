//! 工单 #34 采集端并发与写锁普查落地专项测试：
//!   1. 多线程混合并发压测（并发提交 + 防滥用留痕/滑块出题核对 + 上传耗时埋点 + 配置包整表替换 + 封包 + 例行清理 + 独立心跳线程）：
//!      验证在 `WAL + synchronous=FULL + 统一 BEGIN IMMEDIATE 写事务` 口径下零 `SQLITE_BUSY` / `database is locked`，全部记录无损封包；
//!   2. 独立心跳线程验证（#34 第 6 条）：封包主循环持续繁忙积压期间，独立心跳线程按时投递心跳包不被拖慢，停止后干净退出。

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use chrono::{Duration as CalendarSpan, NaiveTime, Utc};
use ei_collector::form::UploadLimits;
use ei_collector::ledger::event_once;
use ei_collector::guard::{self, GuardSettings};
use ei_collector::ops::{SiteOptions, run_housekeeping};
use ei_collector::upload_timing;
use ei_collector::web::{AppState, RateLimits, router};
use ei_collector::worker::{FixedPackSettings, apply_config, package_pending, spawn_heartbeat_thread};
use ei_collector::{Clock, CollectorConfig};
use ei_core::calendar::{FactoryTime, at, factory_now, moment_text};
use ei_core::contract::{ConfigDevice, ConfigItem, ConfigPayload, ConfigTemplate, HeartbeatPayload, UploadTimingSample};
use ei_core::ferry_package::{INBOUND_KINDS, list_ready_packages, open_package};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const PASS: &str = "passphrase-ticket34-concurrency";

/// 等心跳的最长时间（工单 #91）：只在心跳真的发不出来时才会等到头。必须小于写锁等待上限 30 秒
/// （`ei_core::db::LOCK_WAIT`），否则「心跳排在写锁后面」的毛病会等到锁超时后蒙混过关。
const HEARTBEAT_WAIT_LIMIT: Duration = Duration::from_secs(15);

/// 发件箱里的心跳包文件名。
fn heartbeats_in(config: &CollectorConfig) -> Vec<String> {
    list_ready_packages(&config.ferry_outbox).into_iter().filter(|name| name.contains("_heartbeat_")).collect()
}

/// 压测全程共用的「此刻」：真实此刻之前最近的一个早班 09:30（#80）。
///
/// 不写死日历日期：例行清理会删掉 2 天前已封包的本机记录（`ops::run_housekeeping`），写死的日期过两天就被当成旧记录删掉；
/// 这里取的时刻离真实此刻不超过 24 小时。
/// 也不直接用真实此刻：每班最后 1 小时（提前护栏内）打开填表页会先问「是否填下一班」（业务规格 Q7 补充②），
/// 用例会随运行钟点时好时坏；早班 09:30 稳定落在早班填写窗口（08:30–12:00）内。
fn recent_early_shift_moment() -> FactoryTime {
    let real_now = factory_now();
    let today = at(real_now.date_naive(), NaiveTime::from_hms_opt(9, 30, 0).expect("合法钟点"));
    if today <= real_now { today } else { today - CalendarSpan::days(1) }
}

fn build_config_payload(device_count: usize, generated_at: &FactoryTime) -> ConfigPayload {
    // 设备 20 天前起在用
    let status_since = (*generated_at - CalendarSpan::days(20)).date_naive().to_string();
    let devices = (1..=device_count)
        .map(|i| ConfigDevice {
            device_id: i as i64,
            code: format!("T34-{i:03}"),
            name: format!("并发测试机 {i}"),
            division: "总装事业部".into(),
            team: "一班".into(),
            template_id: Some(1),
            qr_token_hash: ei_core::ferry_package::qr_token_digest(&format!("tok-t34-{i:03}")),
            shift_plan_names: "早班".into(),
            status: "在用".into(),
            status_since: status_since.clone(),
            status_until: String::new(),
            recent_shifts: vec![],
            open_abnormal_items: vec![],
        })
        .collect();
    ConfigPayload {
        generated_at: moment_text(generated_at),
        templates: vec![ConfigTemplate {
            id: 1,
            name: "并发模板".into(),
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
        devices,
        revoked_tokens: vec![],
        fault_tags: vec![],
        abnormal_report_enabled: ei_core::contract::ConfigAbnormalReport::Whole(false),
        shift_work_hours: None,
    }
}

fn extract_input(html: &str, name: &str) -> String {
    let marker = format!(r#"name="{name}" value=""#);
    let after = html.split_once(&marker).expect("找到隐藏输入").1;
    after.split_once('"').expect("提取值").0.to_string()
}

fn build_multipart(fields: &[(&str, &str)], file: (&str, &str, &[u8])) -> (String, Vec<u8>) {
    let boundary = "----ei34boundary";
    let mut body = Vec::new();
    for (k, v) in fields {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n").as_bytes());
    }
    let (field, name, bytes) = file;
    body.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{name}\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[test]
fn t34_采集端多线程并发压测零锁冲突() {
    const THREADS: usize = 8;
    const PER_THREAD: usize = 5;
    const TOTAL_RECORDS: usize = THREADS * PER_THREAD;

    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    // 提交、留痕、配置包与例行清理共用这一个时刻（#80）
    let fixed_now = recent_early_shift_moment();
    let biz_date = fixed_now.date_naive().to_string();
    // 初配在 08:00 生成，压测期间的整表替换依次晚 1 分钟（只有更新的配置包才会应用）
    let config_generated_at = fixed_now - CalendarSpan::minutes(90);
    let clock: Clock = Arc::new(move || fixed_now);
    let options = SiteOptions {
        guard: GuardSettings {
            ip_distinct_tokens: 10_000,
            ip_token_submits: 10_000,
            ip_token_opens: 10_000,
            trusted_proxy_hops: 0,
            ..GuardSettings::default()
        },
        ops_key: "ops-t34".into(),
        in_page_camera: false,
        secure_cookies: false,
    };
    let state = AppState::with_options(
        config.clone(),
        clock,
        UploadLimits::from_env(),
        RateLimits { records_per_hour: 10_000, photos_per_hour: 10_000 },
        options,
    )
    .expect("建状态");
    {
        let mut conn = config.connect().expect("连库");
        apply_config(&mut conn, &build_config_payload(TOTAL_RECORDS, &config_generated_at)).expect("初配");
    }
    let ledger = state.inner().ledger.clone();
    let challenges = Arc::new(guard::Challenges::default());
    let app = router(state);
    let plate = Arc::new(ei_core::photo::sample_jpeg(34, None));

    let rt = Arc::new(tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("runtime"));
    let stop = Arc::new(AtomicBool::new(false));
    let busy_errors = Arc::new(AtomicUsize::new(0));
    let other_errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let barrier = Arc::new(Barrier::new(THREADS + 3));

    // 启动独立心跳线程（每 80 ms 一拍）
    let heartbeat_guard = spawn_heartbeat_thread(config.clone(), Duration::from_millis(80)).expect("起独立心跳线程");

    let mut handles = Vec::new();

    // 1. 8 个并发提交 + 防滥用写线程
    for t in 0..THREADS {
        let app = app.clone();
        let (ledger, challenges) = (ledger.clone(), challenges.clone());
        let cfg = config.clone();
        let rt = rt.clone();
        let plate = plate.clone();
        let biz_date = biz_date.clone();
        let barrier = barrier.clone();
        let busy_errors = busy_errors.clone();
        let other_errors = other_errors.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let ip: SocketAddr = format!("10.34.0.{}:50000", t + 1).parse().expect("IP");
            let conn = cfg.connect().expect("连库");
            let guard_cfg = GuardSettings::default();
            for j in 0..PER_THREAD {
                let dev_idx = t * PER_THREAD + j + 1;
                let token = format!("tok-t34-{dev_idx:03}");
                let res: anyhow::Result<()> = rt.block_on(async {
                    let get_req = Request::builder()
                        .method("GET")
                        .uri(format!("/f/{token}"))
                        .extension(ConnectInfo(ip))
                        .body(Body::empty())?;
                    let get_resp = app.clone().oneshot(get_req).await?;
                    anyhow::ensure!(get_resp.status() == StatusCode::OK, "打开填表页失败: {}", get_resp.status());
                    let html = String::from_utf8(axum::body::to_bytes(get_resp.into_body(), usize::MAX).await?.to_vec())?;
                    let open_id = extract_input(&html, "open_id");
                    let (ct, body) = build_multipart(
                        &[
                            ("open_id", &open_id),
                            ("submit_id", &format!("t34-sub-{dev_idx}")),
                            ("biz_date", &biz_date),
                            ("shift_key", "early"),
                            ("signer", &format!("工友{dev_idx}")),
                            ("status_101", "normal"),
                        ],
                        ("plate_file", "plate.jpg", &plate),
                    );
                    let post_req = Request::builder()
                        .method("POST")
                        .uri(format!("/f/{token}/submit"))
                        .header(header::CONTENT_TYPE, ct)
                        .header(header::CONTENT_LENGTH, body.len())
                        .extension(ConnectInfo(ip))
                        .body(Body::from(body))?;
                    let post_resp = app.clone().oneshot(post_req).await?;
                    let status = post_resp.status();
                    if status != StatusCode::SEE_OTHER {
                        let body_text = String::from_utf8_lossy(&axum::body::to_bytes(post_resp.into_body(), usize::MAX).await?).to_string();
                        anyhow::bail!("提交失败: {status} | {body_text}");
                    }
                    Ok(())
                });
                if let Err(err) = res {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("submit[{dev_idx}]: {msg}"));
                }
                // 混合防滥用留痕、滑块出题/核对、上传耗时样本写入
                if let Err(err) = ledger.event(event_once(&ip.ip().to_string(), &token, &format!("T34-{dev_idx:03}"), guard::EVENT_OVERSIZE, "并发压测留痕".into(), fixed_now)) {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("log_event: {msg}"));
                }
                if let Some(ch) = challenges.issue(&guard_cfg, &ip.ip().to_string(), &fixed_now) {
                    let trail = format!("[[0,0.0],[120,0.2],[240,0.4],[360,{}]]", ch.target);
                    let verdict = challenges.verify(&ip.ip().to_string(), &ch.challenge_id, &ch.target.to_string(), &trail, &fixed_now);
                    // 缺口恰好落在轨迹已有的位置附近时算不同位置不够，判不过；那种不用存凭证
                    let stored = verdict.pass_value.map_or(Ok(()), |pass| guard::store_pass(&conn, &guard_cfg, &ip.ip().to_string(), &pass, &fixed_now));
                    if let Err(err) = stored {
                        let msg = format!("{err:#}");
                        if msg.contains("locked") || msg.contains("busy") {
                            busy_errors.fetch_add(1, Ordering::SeqCst);
                        }
                        other_errors.lock().unwrap().push(format!("store_pass: {msg}"));
                    }
                }
                let sample = UploadTimingSample {
                    sample_id: format!("t34-sample-{dev_idx}"),
                    kind: "submit".into(),
                    started_at: upload_timing::utc_text(&Utc::now()),
                    receive_ms: 42,
                    body_bytes: 12_345,
                    concurrent: 4,
                    outcome: "received".into(),
                };
                if let Err(err) = upload_timing::insert_sample(&conn, &sample) {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("upload_timing: {msg}"));
                }
            }
        }));
    }

    // 2. 并发配置包整表替换线程
    {
        let cfg = config.clone();
        let barrier = barrier.clone();
        let busy_errors = busy_errors.clone();
        let other_errors = other_errors.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut conn = cfg.connect().expect("连库");
            for round in 1..=8 {
                let generated_at = config_generated_at + CalendarSpan::minutes(round);
                if let Err(err) = apply_config(&mut conn, &build_config_payload(TOTAL_RECORDS, &generated_at)) {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("apply_config[{round}]: {msg}"));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }));
    }

    // 3. 并发例行清理线程
    {
        let cfg = config.clone();
        let barrier = barrier.clone();
        let stop = stop.clone();
        let busy_errors = busy_errors.clone();
        let other_errors = other_errors.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut conn = cfg.connect().expect("连库");
            while !stop.load(Ordering::Relaxed) {
                // 例行清理与提交用同一个时刻，刚提交的记录不会被当成 2 天前的旧记录删掉（#80）；
                // 暂存目录的磁盘修改时间晚于这个时刻，按「未闲置」处理，不会误删（见 ops::clean_orphan_spools）
                if let Err(err) = run_housekeeping(&cfg, &mut conn, &fixed_now) {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("housekeeping: {msg}"));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }));
    }

    // 4. 并发封包线程（全程持续封包）
    {
        let cfg = config.clone();
        let barrier = barrier.clone();
        let stop = stop.clone();
        let busy_errors = busy_errors.clone();
        let other_errors = other_errors.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut conn = cfg.connect().expect("连库");
            let pack = FixedPackSettings { records: 5, bytes: 50 * 1024 * 1024 };
            while !stop.load(Ordering::Relaxed) {
                if let Err(err) = package_pending(&cfg, &mut conn, &pack) {
                    let msg = format!("{err:#}");
                    if msg.contains("locked") || msg.contains("busy") {
                        busy_errors.fetch_add(1, Ordering::SeqCst);
                    }
                    other_errors.lock().unwrap().push(format!("package_pending: {msg}"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }));
    }

    // 等所有提交与配置替换线程完成，再通知后台线程收尾
    for handle in handles.drain(..THREADS + 1) {
        handle.join().expect("提交/配置线程不 panic");
    }
    // 清理与封包线程还在抢写锁的时候就要发够 2 拍，发够了才让它们停（#91：不拿压测跑了多久去推该有几拍，机器快慢都成立）
    let waiting = Instant::now();
    while heartbeats_in(&config).len() < 2 && waiting.elapsed() < HEARTBEAT_WAIT_LIMIT {
        std::thread::sleep(Duration::from_millis(10));
    }
    let heartbeats = heartbeats_in(&config).len();
    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("清理/封包线程不 panic");
    }

    // 把最后剩余尚未封包的记录封完
    {
        let mut conn = config.connect().expect("连库");
        let pack = FixedPackSettings { records: 20, bytes: 50 * 1024 * 1024 };
        while package_pending(&config, &mut conn, &pack).expect("收尾封包") > 0 {}
    }
    heartbeat_guard.stop();

    assert_eq!(busy_errors.load(Ordering::SeqCst), 0, "并发压测期间不得出现任何 SQLITE_BUSY / database is locked");
    let errs = other_errors.lock().unwrap();
    assert!(errs.is_empty(), "并发压测期间出现错误：{errs:?}");

    let conn = config.connect().expect("连库");
    let total_rec: i64 = conn.query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0)).expect("查 records");
    let unpacked: i64 = conn.query_row("SELECT COUNT(*) FROM records WHERE packaged_at IS NULL", [], |r| r.get(0)).expect("查未封包");
    let done_tasks: i64 = conn.query_row("SELECT COUNT(*) FROM task_queue WHERE state='done'", [], |r| r.get(0)).expect("查任务");
    let failed_tasks: i64 = conn.query_row("SELECT COUNT(*) FROM task_queue WHERE state='failed'", [], |r| r.get(0)).expect("查失败");
    assert_eq!(total_rec, TOTAL_RECORDS as i64, "全部 40 条记录必须落库");
    assert_eq!(unpacked, 0, "全部记录必须封包完成");
    assert_eq!(done_tasks, TOTAL_RECORDS as i64);
    assert_eq!(failed_tasks, 0);

    let pkgs = list_ready_packages(&config.ferry_outbox);
    let batches = pkgs.iter().filter(|n| n.contains("_batch_")).count();
    assert!(heartbeats >= 2, "并发压测期间独立心跳线程应持续发包，实际 {heartbeats}");
    assert!(batches >= 1, "并发压测期间应产出摆渡包，实际 {batches}");
}

#[test]
fn t34_独立心跳线程在封包繁忙积压期间按时发出() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    config.initialize().expect("建库");

    // 启动独立心跳线程：每 80 ms 一拍
    let guard = spawn_heartbeat_thread(config.clone(), Duration::from_millis(80)).expect("启动独立心跳线程");

    // 模拟封包主线程一直被重活占着：至少忙 420 ms，并且一直忙到 3 拍心跳都发出来为止。
    // 若是旧版单线程循环，主线程不停手就一拍都发不出来，会等到上限、按失败算。
    // 工单 #91：原来固定忙 420 ms 就数拍数，等于还假定了「发一拍花不了多久」；磁盘同步一次要 60 ms 的机器上只来得及发 2 拍，时好时坏。
    let started = Instant::now();
    let mut main_conn = config.connect().expect("主线程连库");
    let pack = FixedPackSettings { records: 20, bytes: 50 * 1024 * 1024 };
    while started.elapsed() < Duration::from_millis(420) || (heartbeats_in(&config).len() < 3 && started.elapsed() < HEARTBEAT_WAIT_LIMIT) {
        let _ = package_pending(&config, &mut main_conn, &pack).expect("空轮封包");
        let _ = run_housekeeping(&config, &mut main_conn, &factory_now()).expect("清理");
        std::thread::sleep(Duration::from_millis(60));
    }

    let beats_during_busy = heartbeats_in(&config);
    assert!(
        beats_during_busy.len() >= 3,
        "封包主线程持续繁忙期间，独立心跳线程应至少发出 3 拍心跳，忙了 {:?} 实际 {} 拍",
        started.elapsed(),
        beats_during_busy.len()
    );
    for name in &beats_during_busy {
        let data = std::fs::read(config.ferry_outbox.join(name)).expect("读心跳包");
        let (_, payload) = open_package(name, &data, PASS, &INBOUND_KINDS).expect("验心跳包");
        let beat: HeartbeatPayload = serde_json::from_value(payload).expect("解析心跳");
        assert!(!beat.sent_at.is_empty() && !beat.watermark.is_empty());
    }

    // 停止独立心跳线程并确认干净退出，不再继续发包
    let stop_begin = Instant::now();
    guard.stop();
    assert!(stop_begin.elapsed() < Duration::from_millis(500), "停止心跳线程应迅速响应退出");
    let count_after_stop = heartbeats_in(&config).len();
    std::thread::sleep(Duration::from_millis(180));
    let count_later = heartbeats_in(&config).len();
    assert_eq!(count_after_stop, count_later, "心跳线程停止后不得再产生新心跳包");
}

/// 工单 #91：本机库的写锁一直被别人占着（封包、清理、提交都要写库），心跳照样按时发。
/// 原来每拍发出之前都要先执行一次「清理过期样本」的删除，哪怕没有可删的也要排队等写锁，写锁不放就一拍都发不出来。
#[test]
fn t91_写锁一直被占着时心跳照样发出() {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = CollectorConfig {
        data_dir: dir.path().join("data"),
        ferry_outbox: dir.path().join("outbox"),
        config_inbox: dir.path().join("config-inbox"),
        passphrase: PASS.into(),
        bind: "127.0.0.1:0".into(),
    };
    config.initialize().expect("建库");
    let mut writer = config.connect().expect("连库");
    let held = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).expect("占住写锁");
    let guard = spawn_heartbeat_thread(config.clone(), Duration::from_millis(80)).expect("启动独立心跳线程");
    let started = Instant::now();
    while heartbeats_in(&config).len() < 3 && started.elapsed() < HEARTBEAT_WAIT_LIMIT {
        std::thread::sleep(Duration::from_millis(10));
    }
    let beats = heartbeats_in(&config).len();
    drop(held);
    guard.stop();
    assert!(beats >= 3, "写锁被占着的 {:?} 里应至少发出 3 拍心跳，实际 {beats} 拍", started.elapsed());
}
