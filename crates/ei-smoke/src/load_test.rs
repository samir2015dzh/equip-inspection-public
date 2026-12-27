//! Rust + PostgreSQL 版交班峰值压测（工单 #2 范围 5、工单 #32 ①）：
//! 模拟 N 名操作者在 T 秒内从同一出口 IP 向采集端提交带照片的点检（默认 300 人 / 10 分钟、每人 1 张约 3.5 MB 铭牌照），
//! 统计首次成功率、含重试最终成功率、提交接口响应时间分位、两端队列峰值与消化时长、防滥用误拦次数（应为 0），
//! 并拉取主系统 `/upload-stats` 页面数据按 `docs/concurrency-audit.md` 第六节现场定性公式对照输出 Markdown 报告。
//!
//! 在双端架构里的位置：外部 HTTP 压测客户端（与真人操作走同一条路径，不调用任何业务代码）。
//! 采集端运维队列采样走 `X-Ops-Key` 请求头（工单 #31 第 5 条，不再走 URL `?key=`）。
//!
//! 用法：
//!   1) 对运行中的 docker compose 环境：
//!        ei-smoke --load-test --collector-url http://collector:5001 \
//!          --main-url https://admin.equip-demo.example.com:8443 \
//!          --auth-url https://auth.equip-demo.example.com:8443 --insecure \
//!          --ops-key <COLLECTOR_OPS_KEY> --users 300 --duration 600 \
//!          --report /out/load-report.md --json /out/load-results.json
//!   2) 本地自起全套（Rust + PostgreSQL 18，验证生产默认防滥用阈值下 300 人零误拦）：
//!        ei-smoke --load-test --local --bin target/release/equip-inspection --sample-dir sample \
//!          --users 300 --duration 600 [--report load-report.md] [--json load-results.json]

use super::{
    AUTHELIA_DEMO_PASSWORD, AuthMode, Browser, LOCAL_GATEWAY_SECRET, Run, XLSX_MIME, arg_value, file_part,
    first_capture, free_port, html_unescape, input_value, local_env, local_pg, run_logged, sample_dir,
    start_processes, wait_until,
};
use anyhow::{Context, anyhow, bail};
use image::{ImageBuffer, Rgb, imageops};
use rand::rngs::StdRng;
use rand::{Rng, RngCore, SeedableRng};
use regex::Regex;
use reqwest::blocking::{Client, multipart};
use rust_xlsxwriter::Workbook;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 虚构压测事业部（不混入真实厂区或样例事业部数据）。
const LOAD_DIVISION: &str = "压测事业部";
/// 失败后像采集页「重试提交」一样用同一 submit_id 最多重试次数。
const MAX_RETRIES: usize = 2;
/// 压测期间采样两端队列深度的间隔（秒）。
const MONITOR_INTERVAL_SECS: u64 = 2;
/// 采集端防滥用拦下（要求过滑块或超出限额）时的 HTTP 状态码（#9）。
const GUARD_REFUSED_STATUS: u16 = 429;
/// 本地压测专用的采集端运维口令（通过 X-Ops-Key 请求头传给 /ops/queue.json）。
const LOCAL_LOAD_OPS_KEY: &str = "smoke-only-load-ops-key";

/// 压测命令行参数。
pub(crate) struct LoadConfig {
    pub users: usize,
    pub duration_secs: u64,
    pub photo_mb: f64,
    pub concurrency: usize,
    pub ops_key: String,
    pub drain_timeout_secs: u64,
    pub min_success_pct: f64,
    pub report_path: Option<PathBuf>,
    pub json_path: Option<PathBuf>,
    pub environment_note: String,
}

impl LoadConfig {
    pub fn from_args(args: &[String]) -> anyhow::Result<Self> {
        let parse_usize = |flag: &str, default: usize| -> anyhow::Result<usize> {
            match arg_value(args, flag) {
                Some(v) => v.parse().with_context(|| format!("{flag} 须为正整数")),
                None => Ok(default),
            }
        };
        let parse_u64 = |flag: &str, default: u64| -> anyhow::Result<u64> {
            match arg_value(args, flag) {
                Some(v) => v.parse().with_context(|| format!("{flag} 须为正整数")),
                None => Ok(default),
            }
        };
        let parse_f64 = |flag: &str, default: f64| -> anyhow::Result<f64> {
            match arg_value(args, flag) {
                Some(v) => v.parse().with_context(|| format!("{flag} 须为数字")),
                None => Ok(default),
            }
        };
        let users = parse_usize("--users", 300)?.max(1);
        let duration_secs = parse_u64("--duration", 600)?.max(1);
        let photo_mb = parse_f64("--photo-mb", 3.5)?;
        let concurrency = parse_usize("--concurrency", 300)?.max(1);
        let ops_key = arg_value(args, "--ops-key")
            .or_else(|| std::env::var("COLLECTOR_OPS_KEY").ok())
            .unwrap_or_default();
        let drain_timeout_secs = parse_u64("--drain-timeout", 1800)?.max(30);
        let min_success_pct = parse_f64("--min-success", 100.0)?;
        let report_path = arg_value(args, "--report").filter(|s| !s.is_empty()).map(PathBuf::from);
        let json_path = arg_value(args, "--json").filter(|s| !s.is_empty()).map(PathBuf::from);
        let environment_note = arg_value(args, "--environment-note")
            .unwrap_or_else(|| "Rust + PostgreSQL 18（本地 / compose 全栈）".into());
        Ok(Self {
            users,
            duration_secs,
            photo_mb,
            concurrency,
            ops_key,
            drain_timeout_secs,
            min_success_pct,
            report_path,
            json_path,
            environment_note,
        })
    }
}

/// 入口：根据是否带 `--local` 启动本地全栈或连接已运行环境执行压测。
pub(crate) fn run_cli(args: &[String]) -> anyhow::Result<()> {
    let mut cfg = LoadConfig::from_args(args)?;
    let local = args.iter().any(|a| a == "--local");
    let keep = args.iter().any(|a| a == "--keep");
    if local {
        let binary = PathBuf::from(arg_value(args, "--bin").ok_or_else(|| anyhow!("--load-test --local 需要 --bin"))?);
        if cfg.ops_key.is_empty() {
            cfg.ops_key = LOCAL_LOAD_OPS_KEY.into();
        }
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%S").to_string();
        let root = std::env::current_dir()?.join(".smoke-run").join(format!("load-{stamp}"));
        std::fs::create_dir_all(&root)?;
        let backup_dir = root.join("backup");
        let ports = (free_port()?, free_port()?);
        let database = local_pg::SmokeDb::create(keep)?;
        println!("  主系统库：{}", database.name());
        let mut env = local_env(&root, ports.0, ports.1, Some(&database.app_url), &backup_dir);
        // 压测按生产默认滑块阈值（同 IP 同设备 2 条、同 IP 不同设备 600 台）验证 300 人共用一出口零误拦
        env.retain(|(k, _)| *k != "COLLECTOR_SLIDER_IP_TOKEN_SUBMITS");
        env.push(("COLLECTOR_OPS_KEY", cfg.ops_key.clone()));
        let migrate_url = Some(database.migrate_url.as_str());
        let (ok, _) = run_logged(&binary, &root, &env, migrate_url, "pg-migrate", &["main", "pg", "migrate"])?;
        if !ok {
            bail!("主系统库迁移失败，见 {}", root.join("pg-migrate.log").display());
        }
        let sample = sample_dir();
        let (ok, _) = run_logged(&binary, &root, &env, migrate_url, "seed", &["main", "seed", &sample.display().to_string()])?;
        if !ok {
            bail!("种子初始化失败，见 {}", root.join("seed.log").display());
        }
        let local_pg = Some((database.app_url.clone(), database.migrate_url.clone()));
        let (mut stack, run) = start_processes(&binary, &root, &env, migrate_url, ports, keep, local_pg)?;
        stack.database = Some(database);
        let res = execute(&run, &cfg);
        if res.is_err() {
            super::dump_logs(&stack);
        }
        drop(stack);
        res
    } else {
        let collector_url = arg_value(args, "--collector-url").unwrap_or_else(|| "http://localhost:5001".into());
        let main_url = arg_value(args, "--main-url").unwrap_or_else(|| "http://localhost:5002".into());
        let auth = match arg_value(args, "--auth-url").filter(|s| !s.is_empty()) {
            Some(url) => AuthMode::Authelia { auth_url: url },
            None => AuthMode::Gateway {
                secret: std::env::var("AUTH_GATEWAY_SECRET").unwrap_or_else(|_| LOCAL_GATEWAY_SECRET.into()),
            },
        };
        let run = Run {
            run_id: chrono::Utc::now().format("%H%M%S").to_string(),
            collector_url: collector_url.trim_end_matches('/').to_string(),
            main_url: main_url.trim_end_matches('/').to_string(),
            insecure: args.iter().any(|a| a == "--insecure"),
            auth,
            local_inbox: None,
            local_pg: None,
        };
        execute(&run, &cfg)
    }
}

/// 生成接近手机原图的 4000×3000 噪点 JPEG（小图生成随机噪点再放大，压缩后体积接近目标大小）。
fn make_sample_photo(target_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let (width, height) = (4000u32, 3000u32);
    let (sw, sh) = (width / 4, height / 4);
    let mut rng = StdRng::seed_from_u64(20261211);
    let mut raw = vec![0u8; (sw * sh * 3) as usize];
    rng.fill_bytes(&mut raw);
    let small: ImageBuffer<Rgb<u8>, Vec<u8>> =
        ImageBuffer::from_raw(sw, sh, raw).ok_or_else(|| anyhow!("构造样例噪点图失败"))?;
    let large = imageops::resize(&small, width, height, imageops::FilterType::Nearest);
    let mut best = Vec::new();
    for quality in [95u8, 90, 85, 80, 75, 70, 60, 50] {
        let mut buf = Cursor::new(Vec::new());
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        encoder.encode_image(&large)?;
        best = buf.into_inner();
        if best.len() <= ((target_bytes as f64) * 1.15) as usize {
            return Ok(best);
        }
    }
    Ok(best)
}

/// 在 JPEG 结束标记后追加批次序号字节：图像像素不变、文件 SHA-256 各不相同，避免触发「精确哈希重复」。
fn unique_photo(base: &[u8], index: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len() + 16);
    out.extend_from_slice(base);
    out.extend_from_slice(format!("LOAD-{index:05}").as_bytes());
    out
}

/// 通过主系统两步导入（预检 → 确认提交 → 等后台报表任务做完）建 users 台虚构压测设备，返回 `(设备编号, 二维码令牌)` 列表。
fn prepare_devices(run: &Run, admin: &Browser, batch: &str, users: usize) -> anyhow::Result<Vec<(String, String)>> {
    let (status, tpl_page) = admin.get("/templates")?;
    if status != 200 {
        bail!("打开 /templates 失败（状态 {status}）");
    }
    let template_name = first_capture(r"<tr><td>([^<]+)</td><td>v\d+</td>", &tpl_page)
        .ok_or_else(|| anyhow!("主系统 /templates 里找不到已发布的样例模板"))?;
    let template_name = html_unescape(&template_name);

    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    for (col, title) in ["设备编号", "设备名称", "事业部", "绑定模板"].iter().enumerate() {
        sheet.write_string(0, col as u16, *title)?;
    }
    let mut codes = Vec::with_capacity(users);
    for idx in 1..=users {
        let code = format!("LOAD-{batch}-{idx:03}");
        sheet.write_string(idx as u32, 0, &code)?;
        sheet.write_string(idx as u32, 1, "压测设备")?;
        sheet.write_string(idx as u32, 2, LOAD_DIVISION)?;
        sheet.write_string(idx as u32, 3, &template_name)?;
        codes.push(code);
    }
    let xlsx_bytes = workbook.save_to_buffer()?;

    let form = multipart::Form::new()
        .text("csrf_token", admin.csrf("/devices")?)
        .part("file", file_part(xlsx_bytes, "load_devices.xlsx", XLSX_MIME)?);
    let (status, body, _) = admin.post_form("/devices/import", form)?;
    if status != 200 || !body.contains("预检结果") {
        bail!("压测设备导入预检失败（状态 {status}）");
    }
    let commit_path = first_capture(r#"(/devices/import/\d+/commit)"#, &body)
        .ok_or_else(|| anyhow!("预检页找不到确认提交路径"))?;
    let csrf = input_value(&body, "csrf_token").ok_or_else(|| anyhow!("预检页找不到 CSRF 令牌"))?;
    let (_, body, _) = admin.post_form(&commit_path, multipart::Form::new().text("csrf_token", csrf))?;
    let (_, job_page) = admin
        .wait_report_job(&body)?
        .ok_or_else(|| anyhow!("压测设备确认提交未进入报表任务页"))?;
    if !job_page.contains("已提交：成功") {
        bail!("压测设备导入后台任务未成功：{}", job_page.chars().take(300).collect::<String>());
    }

    let row_re = Regex::new(&format!(r#"href="/devices/(\d+)"[^>]*>\s*(LOAD-{}-\d+)\s*<"#, regex::escape(batch)))?;
    let mut ids: HashMap<String, String> = HashMap::new();
    // 设备名单一页 50 台（#67）：按本批编号筛，翻到够数或没有下一页为止
    for page in 1.. {
        let (_, listing) = admin.get(&format!("/devices?division={LOAD_DIVISION}&q=LOAD-{batch}-&page={page}"))?;
        ids.extend(row_re.captures_iter(&listing).map(|cap| (cap[2].to_string(), cap[1].to_string())));
        if ids.len() >= users || !listing.contains("rel=\"next\"") {
            break;
        }
    }
    if ids.len() < users {
        bail!("设备名单里只找到 {} 台压测设备，应为 {users}", ids.len());
    }

    // 并发拉设备详情页提取二维码令牌（8 线程，各用独立已登录会话）
    let mut tokens = Vec::with_capacity(users);
    let workers = 8usize.min(users);
    let chunk_size = users.div_ceil(workers);
    let user = std::env::var("LOAD_ADMIN_USER").unwrap_or_else(|_| "it_admin".into());
    let pass = std::env::var("LOAD_ADMIN_PASSWORD").unwrap_or_else(|_| AUTHELIA_DEMO_PASSWORD.into());
    std::thread::scope(|scope| -> anyhow::Result<()> {
        let mut handles = Vec::new();
        for chunk in codes.chunks(chunk_size) {
            let chunk: Vec<(String, String)> = chunk
                .iter()
                .map(|c| (c.clone(), ids.get(c).cloned().unwrap_or_default()))
                .collect();
            let user = user.clone();
            let pass = pass.clone();
            handles.push(scope.spawn(move || -> anyhow::Result<Vec<(String, String)>> {
                let mut b = run.admin_browser()?;
                if !b.login(&user, &pass)? {
                    bail!("并发拉取设备令牌时管理员登录失败");
                }
                let mut part = Vec::with_capacity(chunk.len());
                for (code, id) in chunk {
                    let (_, detail) = b.get(&format!("/devices/{id}"))?;
                    let token = first_capture(r"/f/([A-Za-z0-9_-]{16,})", &detail)
                        .ok_or_else(|| anyhow!("设备 {code} 详情页找不到填表链接"))?;
                    part.push((code, token));
                }
                Ok(part)
            }));
        }
        for h in handles {
            let part = h.join().map_err(|_| anyhow!("拉取令牌线程异常退出"))??;
            tokens.extend(part);
        }
        Ok(())
    })?;
    Ok(tokens)
}

#[derive(Debug, Clone)]
struct OperatorResult {
    attempts: usize,
    first_ok: bool,
    ok: bool,
    latencies: Vec<f64>,
    errors: Vec<String>,
    upload_bytes: usize,
    guard_refused: usize,
    finished_at: Option<Instant>,
}

/// 一名虚拟操作者：到点后打开填表页 → 填全部「正常」→ 带铭牌照异步提交；失败用同一 submit_id 重试最多 2 次。
fn run_operator(
    collector_url: &str,
    token: &str,
    photo: Vec<u8>,
    start_offset: f64,
    test_started: Instant,
) -> OperatorResult {
    let target = test_started + Duration::from_secs_f64(start_offset);
    let now = Instant::now();
    if target > now {
        std::thread::sleep(target - now);
    }
    let mut res = OperatorResult {
        attempts: 0,
        first_ok: false,
        ok: false,
        latencies: Vec::new(),
        errors: Vec::new(),
        upload_bytes: 0,
        guard_refused: 0,
        finished_at: None,
    };
    let client = match Client::builder()
        .cookie_store(true)
        .timeout(Duration::from_secs(180))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            res.errors.push(format!("建客户端失败：{e}"));
            return res;
        }
    };

    let form_url = format!("{collector_url}/f/{token}");
    let (mut status, mut page) = match client.get(&form_url).send() {
        Ok(r) => (r.status().as_u16(), r.text().unwrap_or_default()),
        Err(e) => {
            res.errors.push(format!("打开填表页网络错：{e}"));
            return res;
        }
    };
    if status == GUARD_REFUSED_STATUS {
        res.guard_refused += 1;
    }
    if status == 200 && page.contains("不是，我填当前班") {
        if let Some(next_path) = first_capture(r#"href="(/f/[^"]+)">不是，我填当前班"#, &page) {
            let next_url = format!("{collector_url}{}", html_unescape(&next_path));
            match client.get(&next_url).send() {
                Ok(r) => {
                    status = r.status().as_u16();
                    page = r.text().unwrap_or_default();
                }
                Err(e) => {
                    res.errors.push(format!("切回当前班网络错：{e}"));
                    return res;
                }
            }
        }
    }
    if status != 200 {
        res.errors.push(format!("打开填表页状态 {status}"));
        return res;
    }

    let biz_date = input_value(&page, "biz_date").unwrap_or_default();
    let shift_key = input_value(&page, "shift_key").unwrap_or_default();
    let open_id = input_value(&page, "open_id").unwrap_or_default();
    let submit_id = uuid::Uuid::new_v4().to_string();
    let mut item_ids: Vec<String> = Regex::new(r#"name="status_(\d+)""#)
        .unwrap()
        .captures_iter(&page)
        .map(|c| c[1].to_string())
        .collect();
    item_ids.sort();
    item_ids.dedup();
    let value_ids: Vec<String> = Regex::new(r#"name="value_(\d+)""#)
        .unwrap()
        .captures_iter(&page)
        .map(|c| c[1].to_string())
        .collect();

    res.upload_bytes = photo.len() + 1024;
    let submit_url = format!("{collector_url}/f/{token}/submit");

    for attempt in 0..=MAX_RETRIES {
        res.attempts = attempt + 1;
        let mut form = multipart::Form::new()
            .text("biz_date", biz_date.clone())
            .text("shift_key", shift_key.clone())
            .text("open_id", open_id.clone())
            .text("signer", "压测")
            .text("submit_id", submit_id.clone());
        for id in &item_ids {
            form = form.text(format!("status_{id}"), "normal");
        }
        for id in &value_ids {
            form = form.text(format!("value_{id}"), "");
        }
        let part = match multipart::Part::bytes(photo.clone())
            .file_name("plate.jpg")
            .mime_str("image/jpeg")
        {
            Ok(p) => p,
            Err(e) => {
                res.errors.push(format!("构造照片分段失败：{e}"));
                return res;
            }
        };
        form = form.part("plate_camera", part);

        let started = Instant::now();
        let sent = client
            .post(&submit_url)
            .header("X-Submit-Mode", "async")
            .multipart(form)
            .send();
        let elapsed = started.elapsed().as_secs_f64();
        res.latencies.push(elapsed);

        match sent {
            Ok(resp) => {
                let code = resp.status().as_u16();
                let body = resp.text().unwrap_or_default();
                let ok = code == 200
                    && serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v["ok"].as_bool())
                        .unwrap_or(false);
                if ok {
                    res.ok = true;
                    res.first_ok = attempt == 0;
                    res.finished_at = Some(Instant::now());
                    return res;
                }
                res.errors.push(format!(
                    "第 {} 次：状态 {code} {}",
                    attempt + 1,
                    body.chars().take(120).collect::<String>()
                ));
                if code == GUARD_REFUSED_STATUS {
                    res.guard_refused += 1;
                    return res;
                }
            }
            Err(e) => {
                res.errors.push(format!("第 {} 次网络错：{e}", attempt + 1));
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    res
}

#[derive(Debug, Default, Clone)]
struct QueuePeaks {
    collector_waiting: Option<i64>,
    collector_oldest: Option<f64>,
    main_waiting: Option<i64>,
    main_oldest: Option<f64>,
}

fn fetch_collector_queue(client: &Client, collector_url: &str, ops_key: &str) -> Option<Value> {
    if ops_key.is_empty() {
        return None;
    }
    let resp = client
        .get(format!("{collector_url}/ops/queue.json"))
        .header("X-Ops-Key", ops_key)
        .send()
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    resp.json().ok()
}

fn fetch_main_queue(admin: &Browser) -> Option<Value> {
    let (status, text) = admin.get("/queue.json").ok()?;
    if status != 200 {
        return None;
    }
    serde_json::from_str(&text).ok()
}

fn queue_waiting(v: &Value) -> i64 {
    v["waiting"]
        .as_i64()
        .unwrap_or_else(|| v["pending"].as_i64().unwrap_or(0) + v["running"].as_i64().unwrap_or(0))
}

#[derive(Debug, Default, Clone)]
struct UploadStatsSummary {
    samples: usize,
    p50: String,
    p90: String,
    p99: String,
    max: String,
    uplink_mbps_p50: String,
    peak_concurrent: usize,
}

fn fetch_upload_stats(admin: &Browser) -> Option<UploadStatsSummary> {
    let (status, page) = admin.get("/upload-stats?days=1").ok()?;
    if status != 200 {
        return None;
    }
    let re = Regex::new(
        r"<tr><td><b>(\d+)</b></td><td>([^<]*)</td><td>([^<]*)</td><td>([^<]*)</td><td>([^<]*)</td><td>([^<]*)</td><td>(\d+)</td></tr>",
    )
    .ok()?;
    let cap = re.captures(&page)?;
    Some(UploadStatsSummary {
        samples: cap[1].parse().ok()?,
        p50: cap[2].trim().to_string(),
        p90: cap[3].trim().to_string(),
        p99: cap[4].trim().to_string(),
        max: cap[5].trim().to_string(),
        uplink_mbps_p50: cap[6].trim().to_string(),
        peak_concurrent: cap[7].parse().ok()?,
    })
}

fn percentile(values: &[f64], fraction: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let idx = ((fraction * (sorted.len() - 1) as f64).round() as usize).min(sorted.len() - 1);
    Some(sorted[idx])
}

fn fmt_secs(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{v:.2} 秒"),
        None => "—".into(),
    }
}

fn execute(run: &Run, cfg: &LoadConfig) -> anyhow::Result<()> {
    let mut admin = run.admin_browser()?;
    let user = std::env::var("LOAD_ADMIN_USER").unwrap_or_else(|_| "it_admin".into());
    let pass = std::env::var("LOAD_ADMIN_PASSWORD").unwrap_or_else(|_| AUTHELIA_DEMO_PASSWORD.into());
    if !admin.login(&user, &pass)? {
        bail!("主系统管理员登录失败");
    }

    let batch = chrono::Utc::now().format("%m%d%H%M").to_string();
    println!("① 导入 {} 台压测设备（批次 {batch}）", cfg.users);
    let devices = prepare_devices(run, &admin, &batch, cfg.users)?;

    println!("② 等待配置包经摆渡下发到采集端");
    let probe_client = Client::builder().timeout(Duration::from_secs(30)).build()?;
    let last_token = devices.last().map(|(_, t)| t.clone()).unwrap_or_default();
    wait_until("采集端收到压测设备配置包", || {
        let ok = probe_client
            .get(format!("{}/f/{last_token}", run.collector_url))
            .send()
            .ok()
            .is_some_and(|r| r.status().as_u16() == 200);
        Ok(ok.then_some(()))
    })?;

    let baseline_imported = fetch_main_queue(&admin)
        .and_then(|v| v["imported_records"].as_i64())
        .unwrap_or(0);
    let base_photo = make_sample_photo((cfg.photo_mb * 1048576.0) as usize)?;
    println!(
        "③ 开始压测：{} 人 / {} 秒，铭牌照 {:.2} MB（4000×3000 JPEG），并发上限 {}",
        cfg.users,
        cfg.duration_secs,
        base_photo.len() as f64 / 1048576.0,
        cfg.concurrency
    );

    let mut schedule_rng = StdRng::seed_from_u64(42);
    let mut offsets: Vec<f64> = (0..devices.len())
        .map(|_| schedule_rng.gen_range(0.0..(cfg.duration_secs as f64)))
        .collect();
    offsets.sort_by(|a, b| a.total_cmp(b));

    let stop_monitor = Arc::new(AtomicBool::new(false));
    let peaks = Arc::new(Mutex::new(QueuePeaks::default()));
    let monitor_handle = {
        let stop = stop_monitor.clone();
        let peaks = peaks.clone();
        let collector_url = run.collector_url.clone();
        let ops_key = cfg.ops_key.clone();
        let mut mon_admin = run.admin_browser()?;
        let _ = mon_admin.login(&user, &pass);
        std::thread::spawn(move || {
            let c = Client::builder().timeout(Duration::from_secs(15)).build().unwrap();
            while !stop.load(Ordering::Relaxed) {
                if let Some(cs) = fetch_collector_queue(&c, &collector_url, &ops_key) {
                    let w = queue_waiting(&cs);
                    let o = cs["oldest_wait_seconds"].as_f64().unwrap_or(0.0);
                    let mut g = peaks.lock().unwrap();
                    g.collector_waiting = Some(g.collector_waiting.map_or(w, |cur| cur.max(w)));
                    g.collector_oldest = Some(g.collector_oldest.map_or(o, |cur| cur.max(o)));
                }
                if let Some(ms) = fetch_main_queue(&mon_admin) {
                    let w = queue_waiting(&ms);
                    let o = ms["oldest_wait_seconds"].as_f64().unwrap_or(0.0);
                    let mut g = peaks.lock().unwrap();
                    g.main_waiting = Some(g.main_waiting.map_or(w, |cur| cur.max(w)));
                    g.main_oldest = Some(g.main_oldest.map_or(o, |cur| cur.max(o)));
                }
                std::thread::sleep(Duration::from_secs(MONITOR_INTERVAL_SECS));
            }
        })
    };

    let test_started = Instant::now();
    let results_mutex: Arc<Mutex<Vec<OperatorResult>>> = Arc::new(Mutex::new(Vec::with_capacity(devices.len())));
    let semaphore = Arc::new((Mutex::new(0usize), std::sync::Condvar::new()));
    let max_conc = cfg.concurrency;
    let collector_url = run.collector_url.clone();
    let base_photo_arc = Arc::new(base_photo);

    let total_devices = devices.len();
    std::thread::scope(|scope| {
        for (idx, ((_, token), offset)) in devices.iter().zip(offsets.iter()).enumerate() {
            let sem = semaphore.clone();
            let results = results_mutex.clone();
            let collector_url = collector_url.clone();
            let photo_base = base_photo_arc.clone();
            let token = token.clone();
            let offset = *offset;
            scope.spawn(move || {
                // 等待并发配额
                {
                    let (lock, cvar) = &*sem;
                    let mut active = lock.lock().unwrap();
                    while *active >= max_conc {
                        active = cvar.wait(active).unwrap();
                    }
                    *active += 1;
                }
                let photo = unique_photo(&photo_base, idx);
                let r = run_operator(&collector_url, &token, photo, offset, test_started);
                {
                    let mut list = results.lock().unwrap();
                    list.push(r);
                    let done = list.len();
                    if done % 50 == 0 || done == total_devices {
                        let ok = list.iter().filter(|x| x.ok).count();
                        println!("  进度：{done}/{total_devices}（成功 {ok}）");
                    }
                }
                let (lock, cvar) = &*sem;
                let mut active = lock.lock().unwrap();
                *active -= 1;
                cvar.notify_one();
            });
        }
    });

    let results = results_mutex.lock().unwrap().clone();
    let last_finished = results
        .iter()
        .filter_map(|r| r.finished_at)
        .max()
        .unwrap_or_else(Instant::now);
    let submit_window = last_finished.duration_since(test_started).as_secs_f64();
    let succeeded = results.iter().filter(|r| r.ok).count();

    println!("④ 全部提交结束，等待两端队列消化完");
    let drain_deadline = Instant::now() + Duration::from_secs(cfg.drain_timeout_secs);
    let mut collector_drained: Option<f64> = None;
    let mut main_imported: Option<f64> = None;
    let mut main_drained: Option<f64> = None;
    let mut drain_error: Option<String> = None;

    if !cfg.ops_key.is_empty() {
        while Instant::now() < drain_deadline {
            if let Some(cs) = fetch_collector_queue(&probe_client, &run.collector_url, &cfg.ops_key) {
                if queue_waiting(&cs) == 0 && cs["failed"].as_i64().unwrap_or(0) == 0 {
                    collector_drained = Some(Instant::now().duration_since(last_finished).as_secs_f64());
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if collector_drained.is_none() {
            drain_error = Some(format!("采集端队列 {} 秒内未消化完", cfg.drain_timeout_secs));
        }
    }

    if drain_error.is_none() {
        let target_imported = baseline_imported + succeeded as i64;
        while Instant::now() < drain_deadline {
            if let Some(ms) = fetch_main_queue(&admin) {
                if ms["imported_records"].as_i64().unwrap_or(0) >= target_imported {
                    main_imported = Some(Instant::now().duration_since(last_finished).as_secs_f64());
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if main_imported.is_none() {
            drain_error = Some(format!("主系统导入 {} 秒内未全部到达", cfg.drain_timeout_secs));
        }
    }

    if drain_error.is_none() {
        while Instant::now() < drain_deadline {
            if let Some(ms) = fetch_main_queue(&admin) {
                if queue_waiting(&ms) == 0 && ms["failed"].as_i64().unwrap_or(0) == 0 {
                    main_drained = Some(Instant::now().duration_since(last_finished).as_secs_f64());
                    break;
                }
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if main_drained.is_none() {
            drain_error = Some(format!("主系统照片处理队列 {} 秒内未消化完", cfg.drain_timeout_secs));
        }
    }

    stop_monitor.store(true, Ordering::Relaxed);
    let _ = monitor_handle.join();
    let peaks = peaks.lock().unwrap().clone();

    // 等心跳把 /upload-stats 样本捎到主系统（最多等 75 秒），以便在报告里做现场定性方法对照
    println!("⑤ 拉取主系统 /upload-stats 做现场定性对照");
    let stats_deadline = Instant::now() + Duration::from_secs(75);
    let mut upload_stats: Option<UploadStatsSummary> = None;
    while Instant::now() < stats_deadline {
        if let Some(s) = fetch_upload_stats(&admin) {
            let enough = s.samples >= succeeded;
            upload_stats = Some(s);
            if enough {
                break;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }

    // 汇总与输出报告
    let first_latencies: Vec<f64> = results.iter().filter_map(|r| r.latencies.first().copied()).collect();
    let first_ok = results.iter().filter(|r| r.first_ok).count();
    let guard_refused: usize = results.iter().map(|r| r.guard_refused).sum();
    let avg_upload_mb = if results.is_empty() {
        0.0
    } else {
        results.iter().map(|r| r.upload_bytes as f64).sum::<f64>() / results.len() as f64 / 1048576.0
    };
    let avg_lat = if first_latencies.is_empty() {
        None
    } else {
        Some(first_latencies.iter().sum::<f64>() / first_latencies.len() as f64)
    };
    let min_lat = first_latencies.iter().copied().reduce(f64::min);
    let max_lat = first_latencies.iter().copied().reduce(f64::max);

    let mut lines = vec![
        format!("### Rust 版交班峰值压测结果（{} UTC）", chrono::Utc::now().format("%Y-%m-%d %H:%M")),
        String::new(),
        format!("- 环境：{}", cfg.environment_note),
        format!(
            "- 口径：{} 人在 {} 秒内提交（提交时刻均匀随机，固定种子 42），每份带 1 张铭牌照 {:.2} MB（4000×3000 JPEG），整请求平均 {:.2} MB",
            cfg.users,
            cfg.duration_secs,
            base_photo_arc.len() as f64 / 1048576.0,
            avg_upload_mb
        ),
        format!("- 实际提交窗口：第一份到最后一份收妥 {:.1} 秒", submit_window),
        String::new(),
        "| 指标 | 数值 |".into(),
        "| --- | --- |".into(),
        format!(
            "| 首次提交成功率 | {first_ok}/{}（{:.1}%） |",
            results.len(),
            first_ok as f64 * 100.0 / results.len().max(1) as f64
        ),
        format!(
            "| 最终成功率（含页面式重试，最多 {MAX_RETRIES} 次） | {succeeded}/{}（{:.1}%） |",
            results.len(),
            succeeded as f64 * 100.0 / results.len().max(1) as f64
        ),
        format!(
            "| 提交接口响应时间 p50 / p90 / p95 / p99 | {} / {} / {} / {} |",
            fmt_secs(percentile(&first_latencies, 0.50)),
            fmt_secs(percentile(&first_latencies, 0.90)),
            fmt_secs(percentile(&first_latencies, 0.95)),
            fmt_secs(percentile(&first_latencies, 0.99)),
        ),
        format!(
            "| 提交接口响应时间 最短 / 平均 / 最长 | {} / {} / {} |",
            fmt_secs(min_lat),
            fmt_secs(avg_lat),
            fmt_secs(max_lat),
        ),
        format!(
            "| 采集端队列峰值积压 / 最老等待峰值 | {} 条 / {} |",
            peaks.collector_waiting.map_or("—".into(), |v| v.to_string()),
            fmt_secs(peaks.collector_oldest)
        ),
        format!(
            "| 主系统队列峰值积压 / 最老等待峰值 | {} 条 / {} |",
            peaks.main_waiting.map_or("—".into(), |v| v.to_string()),
            fmt_secs(peaks.main_oldest)
        ),
        format!("| 最后一份收妥 → 采集端打包消化完 | {} |", fmt_secs(collector_drained)),
        format!("| 最后一份收妥 → 主系统全部导入 | {} |", fmt_secs(main_imported)),
        format!("| 最后一份收妥 → 主系统照片全部处理完 | {} |", fmt_secs(main_drained)),
        format!("| 被防滥用拦下（滑块或限额，工单 #9；同出口交接班应为 0） | {guard_refused} 次 |"),
        String::new(),
        "#### 与 `/upload-stats` 现场定性方法对照（`docs/concurrency-audit.md` 第六节）".into(),
        String::new(),
    ];

    let lambda = cfg.users as f64 / cfg.duration_secs.max(1) as f64;
    if let Some(us) = &upload_stats {
        let w_p90 = us.p90.parse::<f64>().unwrap_or(0.0);
        let n_est = lambda * w_p90;
        let mem_est_mb = (us.peak_concurrent as f64) * 6.0 * 2.0;
        lines.push("| 现场定性项（6.3 节） | 本次压测 `/upload-stats` 实测值 |".into());
        lines.push("| --- | --- |".into());
        lines.push(format!("| 已随心跳入库样本数 | {} 条 |", us.samples));
        lines.push(format!("| 采集端接收时长 P50 / P90 / P99 / 最大 | {} / {} / {} / {} 秒 |", us.p50, us.p90, us.p99, us.max));
        lines.push(format!("| 上行速率中位数 | {} Mbit/s |", us.uplink_mbps_p50));
        lines.push(format!("| 到达率 λ（{}/{} 秒） | {:.2} 条/秒 |", cfg.users, cfg.duration_secs, lambda));
        lines.push(format!("| Little 定律推算并发 N推 = λ × W(P90) | {:.2} |", n_est));
        lines.push(format!("| 采集端实测最大并发占用 N实测 | {} |", us.peak_concurrent));
        lines.push(format!("| 6.4 节内存占用估算（N实测 × 6 MB × 2） | 约 {:.0} MB（Rust 异步读体不占线程，仅按在途并发占内存） |", mem_est_mb));
    } else {
        lines.push("（等待窗口内未拉到 `/upload-stats` 样本，请待下一次心跳后在管理端 `/upload-stats` 查看。）".into());
    }

    let failures: Vec<&OperatorResult> = results.iter().filter(|r| !r.ok).collect();
    if !failures.is_empty() {
        lines.push(String::new());
        lines.push(format!("失败明细（前 10 条，共 {} 条）：", failures.len()));
        for f in failures.iter().take(10) {
            lines.push(format!("- {}", f.errors.join("; ")));
        }
    }
    let report = lines.join("\n") + "\n";
    println!("\n{report}");

    if let Some(path) = &cfg.report_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, &report)?;
    }
    if let Some(path) = &cfg.json_path {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let payload = json!({
            "users": cfg.users,
            "duration": cfg.duration_secs,
            "photo_bytes": base_photo_arc.len(),
            "submit_window_secs": submit_window,
            "first_ok": first_ok,
            "succeeded": succeeded,
            "guard_refused": guard_refused,
            "p50": percentile(&first_latencies, 0.50),
            "p90": percentile(&first_latencies, 0.90),
            "p95": percentile(&first_latencies, 0.95),
            "p99": percentile(&first_latencies, 0.99),
            "collector_waiting_peak": peaks.collector_waiting,
            "collector_oldest_peak": peaks.collector_oldest,
            "main_waiting_peak": peaks.main_waiting,
            "main_oldest_peak": peaks.main_oldest,
            "collector_drained_secs": collector_drained,
            "main_imported_secs": main_imported,
            "main_drained_secs": main_drained,
            "upload_stats": upload_stats.as_ref().map(|u| json!({
                "samples": u.samples,
                "p50": u.p50,
                "p90": u.p90,
                "p99": u.p99,
                "max": u.max,
                "uplink_mbps_p50": u.uplink_mbps_p50,
                "peak_concurrent": u.peak_concurrent,
            })),
        });
        std::fs::write(path, serde_json::to_string_pretty(&payload)?)?;
    }

    let rate = succeeded as f64 * 100.0 / results.len().max(1) as f64;
    if rate < cfg.min_success_pct {
        bail!("压测最终成功率 {rate:.1}% 低于要求 {:.1}%", cfg.min_success_pct);
    }
    if guard_refused > 0 {
        bail!("压测期间有 {guard_refused} 次被采集端防滥用拦下（同出口 300 人交接班应为 0）");
    }
    if let Some(err) = drain_error {
        bail!("{err}");
    }
    Ok(())
}
