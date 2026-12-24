//! 上传耗时可测化·主系统入库与分布统计（#20 三期第 5 块，#17 余项；口径来自 #13 单线程瓶颈普查第 3 条）。
//!
//! 在双端架构里的位置：主系统（内网）。
//!   采集端每次提交的请求体接收样本（ei-collector upload_timing.rs）随心跳包摆渡进来 → 导入车道认出心跳包后，
//!   除了记链路状态（ferry_link），再交给本模块 `absorb_heartbeat`：逐条白名单校验 + 取值校验，按采集端样本编号幂等入
//!   upload_metrics 表 → 管理端 /upload-stats（web/pages_upload.rs）看近期分布、导出明细。
//!
//! 兼容：没有 `upload_timings` 键的心跳包（老版本采集端）照常只记链路状态；样本不合约定只拒这一条，不连累心跳与同包其他样本。
//! 统计口径（页面与 docs/concurrency-audit.md「上传耗时现场定性方法」一致）：
//!   - 分位数用「最近秩」法：把 n 个接收时长从小到大排，Pk 取第 ⌈k% × n⌉ 个（不插值，取到的一定是真实发生过的值）；
//!   - 窗口按样本开始读请求体的时刻（UTC）往回数 1/7/30 天；按小时分组时换算成厂区时间。

use crate::store::now_text;
use chrono::{DateTime, Duration, SecondsFormat, Timelike, Utc};
use ei_core::calendar::to_factory;
use ei_core::contract::{HEARTBEAT_UPLOAD_TIMINGS_KEY, UPLOAD_KINDS, UPLOAD_OUTCOMES, UploadTimingSample, check_upload_timing_whitelist};
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::BTreeMap;

/// 本块的库迁移（第 10 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
CREATE TABLE upload_metrics(              -- 采集端提交请求的请求体接收样本（#20 三期，#17 余项；不含令牌与任何个人信息）
    sample_id TEXT PRIMARY KEY,           -- 采集端样本编号（幂等键：同一样本重复到达只入一次）
    kind TEXT NOT NULL,                   -- submit 点检提交（含铭牌照/故障照）/ supplement 异常补充上报
    started_at TEXT NOT NULL,             -- 开始读请求体的时刻（UTC，RFC 3339 到毫秒，入库时统一格式，可按文本比较先后）
    receive_ms INTEGER NOT NULL,          -- 开始读请求体到读完的时长（毫秒）
    body_bytes INTEGER NOT NULL,          -- 请求体字节数
    concurrent INTEGER NOT NULL,          -- 该次接收期间采集端同时在接收请求体的请求数峰值（含自身）
    outcome TEXT NOT NULL,                -- 收妥结果（ei_core::contract::UPLOAD_OUTCOMES）
    imported_at TEXT NOT NULL             -- 主系统入库时刻
);
CREATE INDEX idx_upload_metrics_started ON upload_metrics(started_at);
-- 样本是现场实测原始数据：入库后不许改（要删只能整条删，留给日后的保留期清理）
CREATE TRIGGER upload_metrics_no_update BEFORE UPDATE ON upload_metrics
BEGIN SELECT RAISE(ABORT, '上传耗时样本入库后不许改'); END;
";

/// 页面可选的统计窗口（天）；默认 7 天（#17 余项口径：近期默认 7 天、可选 1/7/30 天）。
pub const WINDOW_DAYS: [i64; 3] = [1, 7, 30];
/// 默认统计窗口（天）。
pub const DEFAULT_WINDOW_DAYS: i64 = 7;

/// 取值合理性上限：接收时长超过一天必是时钟或程序错误（真实上传最长也就几分钟）。
const RECEIVE_MS_MAX: i64 = 24 * 3600 * 1000;
/// 请求体超过 1 GB 必是错误数据（采集端整表上限默认 60 MB）。
const BODY_BYTES_MAX: i64 = 1024 * 1024 * 1024;
/// 并发超过十万必是错误数据（采集端一个进程）。
const CONCURRENT_MAX: i64 = 100_000;
/// 样本编号长度（采集端生成的是 36 位 UUID；放宽到 8–64 位字母数字与连字符）。
const SAMPLE_ID_LEN: std::ops::RangeInclusive<usize> = 8..=64;

const BYTES_PER_MB: f64 = 1024.0 * 1024.0;

/// 时刻统一成 UTC 毫秒文本（与采集端同格式）。
fn utc_text(moment: &DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

// ------------------------------------------------------------------ 入库（随心跳包）

/// 一条样本的取值校验：通过则返回开始时刻规整成 UTC 毫秒文本后的样本。
fn validate(sample: UploadTimingSample) -> Result<UploadTimingSample, String> {
    let id_ok = SAMPLE_ID_LEN.contains(&sample.sample_id.len()) && sample.sample_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !id_ok {
        return Err("样本编号格式不对".into());
    }
    if !UPLOAD_KINDS.contains(&sample.kind.as_str()) {
        return Err(format!("请求种类「{}」不认识", sample.kind));
    }
    if !UPLOAD_OUTCOMES.contains(&sample.outcome.as_str()) {
        return Err(format!("收妥结果「{}」不认识", sample.outcome));
    }
    let started = DateTime::parse_from_rfc3339(&sample.started_at).map_err(|_| "开始时刻不是带时区的合法时间".to_string())?;
    if !(0..=RECEIVE_MS_MAX).contains(&sample.receive_ms) {
        return Err("接收时长超出合理范围".into());
    }
    if !(0..=BODY_BYTES_MAX).contains(&sample.body_bytes) {
        return Err("请求体字节数超出合理范围".into());
    }
    if !(1..=CONCURRENT_MAX).contains(&sample.concurrent) {
        return Err("并发占用超出合理范围".into());
    }
    Ok(UploadTimingSample { started_at: utc_text(&started.with_timezone(&Utc)), ..sample })
}

/// 心跳包里捎带的样本，逐条过完校验（纯计算，SQLite 版与 PostgreSQL 版共用）。
enum HeartbeatSamples {
    /// 没有这个键：老版本采集端或这一分钟没有提交，心跳照常
    Absent,
    /// 键在但不是数组：整组不收
    NotArray,
    /// 逐条结果（按包里顺序）：通过的是规整后的样本，不通过的是拒收原因
    Entries(Vec<Result<UploadTimingSample, String>>),
}

/// 取出心跳包里的样本：每条先过白名单（多出字段整条拒收）、再过取值校验。
fn heartbeat_samples(payload: &serde_json::Value) -> HeartbeatSamples {
    let Some(list) = payload.get(HEARTBEAT_UPLOAD_TIMINGS_KEY) else {
        return HeartbeatSamples::Absent;
    };
    let Some(entries) = list.as_array() else {
        return HeartbeatSamples::NotArray;
    };
    HeartbeatSamples::Entries(
        entries
            .iter()
            .map(|entry| {
                check_upload_timing_whitelist(entry)
                    .and_then(|()| serde_json::from_value::<UploadTimingSample>(entry.clone()).map_err(|e| format!("结构不合约定：{e}")))
                    .and_then(validate)
            })
            .collect(),
    )
}

/// 样本不是数组时导入流水说明补的文字（并记一条告警）。
fn not_array_text(summary: String) -> String {
    tracing::warn!("[导入] 心跳包上传耗时样本不是数组，整组不收");
    format!("{summary}；上传耗时样本格式不合约定，整组未收")
}

/// 收完样本后导入流水说明补的计数文字（有拒收时记一条告警，举第一条原因）。
fn absorbed_text(summary: String, added: usize, repeated: usize, rejected: &[String]) -> String {
    let mut text = format!("{summary}；上传耗时样本新增 {added} 条");
    if repeated > 0 {
        text.push_str(&format!("、重复 {repeated} 条"));
    }
    if let Some(first) = rejected.first() {
        tracing::warn!("[导入] 心跳包上传耗时样本拒收 {} 条，例：{first}", rejected.len());
        text.push_str(&format!("、拒收 {} 条（例：{first}）", rejected.len()));
    }
    text
}

/// 心跳包已按链路状态记妥后调用（同一导入事务内）：收下包里捎带的上传耗时样本，返回在导入流水说明后补上计数的文字。
/// 每条样本先过白名单（多出字段整条拒收）、再过取值校验，按样本编号 INSERT OR IGNORE（重复到达不重复入库）。
pub fn absorb_heartbeat(connection: &Connection, payload: &serde_json::Value, summary: String) -> anyhow::Result<String> {
    let entries = match heartbeat_samples(payload) {
        HeartbeatSamples::Absent => return Ok(summary),
        HeartbeatSamples::NotArray => return Ok(not_array_text(summary)),
        HeartbeatSamples::Entries(entries) => entries,
    };
    let (mut added, mut repeated, mut rejected) = (0usize, 0usize, Vec::<String>::new());
    let imported_at = now_text();
    for checked in entries {
        let sample = match checked {
            Ok(sample) => sample,
            Err(reason) => {
                rejected.push(reason);
                continue;
            }
        };
        let inserted = connection.execute(
            "INSERT OR IGNORE INTO upload_metrics(sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome, imported_at) \
             VALUES (?,?,?,?,?,?,?,?)",
            params![sample.sample_id, sample.kind, sample.started_at, sample.receive_ms, sample.body_bytes, sample.concurrent, sample.outcome, imported_at],
        )?;
        if inserted == 1 { added += 1 } else { repeated += 1 }
    }
    Ok(absorbed_text(summary, added, repeated, &rejected))
}

// ------------------------------------------------------------------ 取数与分布统计

/// 一条已入库样本。
#[derive(Debug, Clone, Serialize)]
pub struct MetricRow {
    /// 采集端样本编号
    pub sample_id: String,
    /// 请求种类
    pub kind: String,
    /// 开始时刻（UTC 文本）
    pub started_at: String,
    /// 接收时长（毫秒）
    pub receive_ms: i64,
    /// 请求体字节数
    pub body_bytes: i64,
    /// 并发占用
    pub concurrent: i64,
    /// 收妥结果
    pub outcome: String,
    /// 入库时刻
    pub imported_at: String,
}

/// 统计窗口：页面传的天数只认 1/7/30，其余（含没传）按默认 7 天。
pub fn window_days(requested: Option<&str>) -> i64 {
    requested.and_then(|v| v.trim().parse().ok()).filter(|d| WINDOW_DAYS.contains(d)).unwrap_or(DEFAULT_WINDOW_DAYS)
}

/// 窗口起点（UTC 毫秒文本）：开始时刻不早于它的样本算在窗口内。
fn window_start(days: i64, now: &DateTime<Utc>) -> String {
    utc_text(&(*now - Duration::days(days)))
}

/// 窗口内的样本（开始时刻在 now − days 之后），按开始时刻从早到晚。
pub fn rows_in_window(connection: &Connection, days: i64, now: &DateTime<Utc>) -> rusqlite::Result<Vec<MetricRow>> {
    let since = window_start(days, now);
    let mut statement = connection.prepare(
        "SELECT sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome, imported_at FROM upload_metrics \
         WHERE started_at >= ? ORDER BY started_at, sample_id",
    )?;
    let rows = statement.query_map([since], |row| {
        Ok(MetricRow {
            sample_id: row.get(0)?,
            kind: row.get(1)?,
            started_at: row.get(2)?,
            receive_ms: row.get(3)?,
            body_bytes: row.get(4)?,
            concurrent: row.get(5)?,
            outcome: row.get(6)?,
            imported_at: row.get(7)?,
        })
    })?;
    rows.collect()
}

/// 最近秩分位数：sorted 须已从小到大排好；Pk = 第 ⌈k/100 × n⌉ 个（n=0 返回 None）。
pub fn percentile(sorted: &[i64], k: u32) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = (u64::from(k) * sorted.len() as u64).div_ceil(100).max(1) as usize;
    sorted.get(rank.min(sorted.len()) - 1).copied()
}

/// 毫秒显示成秒（两位小数）；没有数据显示「—」。
fn seconds_text(ms: Option<i64>) -> String {
    ms.map(|ms| format!("{:.2}", ms as f64 / 1000.0)).unwrap_or_else(|| "—".into())
}

/// 一组样本的接收时长摘要（页面一行）。
#[derive(Debug, Clone, Serialize, Default)]
pub struct Summary {
    /// 分组名
    pub label: String,
    /// 样本数
    pub samples: usize,
    /// 占窗口内全部样本的百分比
    pub share: String,
    /// P50 / P90 / P99 / 最大接收时长（毫秒）
    pub p50_ms: Option<i64>,
    pub p90_ms: Option<i64>,
    pub p99_ms: Option<i64>,
    pub max_ms: Option<i64>,
    /// 同上，显示用（秒，两位小数）
    pub p50: String,
    pub p90: String,
    pub p99: String,
    pub max: String,
    /// 折合上行速率中位数（Mbit/s = 请求体比特数 ÷ 接收时长），反映现场手机真实上行
    pub uplink_mbps_p50: String,
}

fn summarize(label: &str, rows: &[&MetricRow], total: usize) -> Summary {
    let mut times: Vec<i64> = rows.iter().map(|r| r.receive_ms).collect();
    times.sort_unstable();
    // 速率按「千比特每秒」整数排序取中位，显示时换成 Mbit/s；接收时长 0 毫秒（本机/局域网瞬时收完）的不参与速率
    let mut rates: Vec<i64> = rows.iter().filter(|r| r.receive_ms > 0).map(|r| r.body_bytes.saturating_mul(8) / r.receive_ms).collect();
    rates.sort_unstable();
    let (p50, p90, p99, max) = (percentile(&times, 50), percentile(&times, 90), percentile(&times, 99), times.last().copied());
    Summary {
        label: label.into(),
        samples: rows.len(),
        share: if total == 0 { "—".into() } else { format!("{:.1}%", rows.len() as f64 * 100.0 / total as f64) },
        p50_ms: p50,
        p90_ms: p90,
        p99_ms: p99,
        max_ms: max,
        p50: seconds_text(p50),
        p90: seconds_text(p90),
        p99: seconds_text(p99),
        max: seconds_text(max),
        uplink_mbps_p50: percentile(&rates, 50).map(|kbps| format!("{:.2}", kbps as f64 / 1000.0)).unwrap_or_else(|| "—".into()),
    }
}

/// 按请求体体积分档（MB，左闭右开）：手机原图一般 3–10 MB（form.rs 单张上限注释），档位围着这个区间切。
pub const SIZE_BANDS_MB: [(f64, f64, &str); 5] =
    [(0.0, 1.0, "1 MB 以下"), (1.0, 3.0, "1–3 MB"), (3.0, 6.0, "3–6 MB"), (6.0, 10.0, "6–10 MB"), (10.0, f64::INFINITY, "10 MB 及以上")];

/// 按并发占用分档（闭区间）：32 是 #13 普查里 Python 版采集端的线程总数（4 进程 × 8 线程），单列一档便于对照。
pub const CONCURRENCY_BANDS: [(i64, i64, &str); 7] =
    [(1, 1, "1"), (2, 2, "2"), (3, 4, "3–4"), (5, 8, "5–8"), (9, 16, "9–16"), (17, 32, "17–32"), (33, i64::MAX, "33 及以上")];

/// 「最忙 10 分钟」的时段长度：#13 普查的交班峰值口径就是「300 人 / 10 分钟」。
const BUSY_SLOT_MINUTES: u32 = 10;

/// 按小时（厂区时间，0–23 点）一行：窗口内各天同一钟点合在一起看。
#[derive(Debug, Clone, Serialize)]
pub struct HourRow {
    /// 钟点文字（如「07:00–08:00」）
    pub hour: String,
    /// 样本数（窗口内各天合计）
    pub samples: usize,
    /// 峰值并发：该钟点内所有样本的并发占用最大值
    pub peak_concurrent: i64,
    /// 最忙 10 分钟的提交数（窗口内任一天、该钟点内任一 10 分钟时段的最大值）
    pub busiest_slot_samples: usize,
    /// 由此折算的峰值到达率（条/秒 = 最忙 10 分钟提交数 ÷ 600 秒）
    pub peak_rate_per_second: String,
    /// 该钟点的 P90 接收时长（秒）
    pub p90: String,
}

/// /upload-stats 页的全部数据。
#[derive(Debug, Clone, Serialize)]
pub struct UploadStats {
    /// 统计窗口（天）
    pub days: i64,
    /// 全部样本的摘要
    pub overall: Summary,
    /// 按收妥结果
    pub by_outcome: Vec<Summary>,
    /// 按体积分档
    pub by_size: Vec<Summary>,
    /// 按并发占用分档
    pub by_concurrency: Vec<Summary>,
    /// 按小时（厂区时间）的峰值并发
    pub by_hour: Vec<HourRow>,
    /// 窗口内最大并发占用
    pub peak_concurrent: i64,
}

/// 收妥结果中文名（页面与导出用）。
pub fn outcome_name(outcome: &str) -> &'static str {
    match outcome {
        "received" => "已收妥",
        "returned" => "退回本页（内容待补/需确认）",
        "too_large" => "超过上传上限",
        "broken" => "传输不完整",
        "rate_limited" => "超每小时限额",
        "refused" => "二维码无效或已作废",
        "failed" => "服务器没存住",
        _ => "其他",
    }
}

/// 请求种类中文名。
pub fn kind_name(kind: &str) -> &'static str {
    match kind {
        "submit" => "点检提交",
        "supplement" => "异常补充上报",
        _ => "其他",
    }
}

/// 算一个窗口的分布。
pub fn stats(rows: &[MetricRow], days: i64) -> UploadStats {
    let all: Vec<&MetricRow> = rows.iter().collect();
    let total = all.len();
    let by_outcome = UPLOAD_OUTCOMES
        .iter()
        .map(|outcome| summarize(outcome_name(outcome), &all.iter().copied().filter(|r| r.outcome == *outcome).collect::<Vec<_>>(), total))
        .filter(|s| s.samples > 0)
        .collect();
    let by_size = SIZE_BANDS_MB
        .iter()
        .map(|(low, high, label)| {
            let band: Vec<&MetricRow> = all
                .iter()
                .copied()
                .filter(|r| {
                    let mb = r.body_bytes as f64 / BYTES_PER_MB;
                    mb >= *low && mb < *high
                })
                .collect();
            summarize(label, &band, total)
        })
        .collect();
    let by_concurrency = CONCURRENCY_BANDS
        .iter()
        .map(|(low, high, label)| summarize(label, &all.iter().copied().filter(|r| r.concurrent >= *low && r.concurrent <= *high).collect::<Vec<_>>(), total))
        .collect();
    UploadStats {
        days,
        overall: summarize("全部", &all, total),
        by_outcome,
        by_size,
        by_concurrency,
        by_hour: hour_rows(&all),
        peak_concurrent: all.iter().map(|r| r.concurrent).max().unwrap_or(0),
    }
}

/// 按厂区钟点分组（只列有样本的钟点）。
fn hour_rows(rows: &[&MetricRow]) -> Vec<HourRow> {
    // 钟点 → （该钟点的样本，各「日期+10 分钟时段」的提交数）
    let mut hours: BTreeMap<u32, (Vec<&MetricRow>, BTreeMap<(String, u32), usize>)> = BTreeMap::new();
    for row in rows {
        let Ok(started) = DateTime::parse_from_rfc3339(&row.started_at) else { continue };
        let local = to_factory(&started);
        let entry = hours.entry(local.hour()).or_default();
        entry.0.push(row);
        *entry.1.entry((local.date_naive().to_string(), local.minute() / BUSY_SLOT_MINUTES)).or_default() += 1;
    }
    hours
        .into_iter()
        .map(|(hour, (samples, slots))| {
            let busiest = slots.values().copied().max().unwrap_or(0);
            let slot_seconds = f64::from(BUSY_SLOT_MINUTES * 60);
            HourRow {
                hour: format!("{hour:02}:00–{:02}:00", (hour + 1) % 24),
                samples: samples.len(),
                peak_concurrent: samples.iter().map(|r| r.concurrent).max().unwrap_or(0),
                busiest_slot_samples: busiest,
                peak_rate_per_second: format!("{:.3}", busiest as f64 / slot_seconds),
                p90: summarize("", &samples, 0).p90,
            }
        })
        .collect()
}

/// 明细导出（xlsx）：窗口内全部样本，一行一条。
pub fn export_workbook(rows: &[MetricRow]) -> anyhow::Result<Vec<u8>> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("上传耗时明细")?;
    let headers =
        ["样本编号", "请求种类", "开始时刻（厂区时间）", "开始时刻（UTC）", "接收时长（毫秒）", "请求体字节数", "并发占用", "收妥结果", "主系统入库时刻"];
    for (column, header) in headers.iter().enumerate() {
        sheet.write_string(0, column as u16, *header)?;
    }
    for (index, row) in rows.iter().enumerate() {
        let line = index as u32 + 1;
        let factory = DateTime::parse_from_rfc3339(&row.started_at).map(|t| to_factory(&t).format("%Y-%m-%d %H:%M:%S%.3f").to_string()).unwrap_or_default();
        sheet.write_string(line, 0, &row.sample_id)?;
        sheet.write_string(line, 1, kind_name(&row.kind))?;
        sheet.write_string(line, 2, &factory)?;
        sheet.write_string(line, 3, &row.started_at)?;
        sheet.write_number(line, 4, row.receive_ms as f64)?;
        sheet.write_number(line, 5, row.body_bytes as f64)?;
        sheet.write_number(line, 6, row.concurrent as f64)?;
        sheet.write_string(line, 7, outcome_name(&row.outcome))?;
        sheet.write_string(line, 8, &row.imported_at)?;
    }
    Ok(workbook.save_to_buffer()?)
}

/// PostgreSQL 版（迁移集成分支 pg-migration，#42）：校验、计数文字、统计、分位数、导出都用上面的同一份纯函数，只换读写库的写法
/// （按样本编号 `ON CONFLICT DO NOTHING` 幂等入库）。一次切换（#45/#47）前与 SQLite 版并存。
pub mod pg;
