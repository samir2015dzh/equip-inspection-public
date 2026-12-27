//! 报表车道的框架（PostgreSQL 版，#42）：登记、进度、结果落位、拒做与失败的区分、到期清理。具体做法在 [`super::handlers`]（#43）。
//!
//! 网页侧怎么用（#43）：
//!   1. 登记：在网页的写事务里调 [`enqueue_job`]（种类、参数 JSON、申请人、标题），拿回任务编号；同一人同一参数还没做完时
//!      返回原任务（`existing = true`），不重复登记。登记与业务写同一事务提交。
//!   2. 进度/结果：[`job_status`]（一条）、[`jobs_of`]（某人最近的若干条）。状态见 [`JobState`]：排队（第几个）、处理中、
//!      失败待重试、做完、做不了（拒做原因）、失败（重试到上限）、丢失（任务行已清理而没做完）。进度三项与一句话结果在 [`JobStatus`] 里。
//!   3. 下载：[`result_file`] 给出做完的结果文件的路径（不存在或未做完给 None）；网页按 `file_name`/`content_type` 回给浏览器。
//!      谁能下载由网页决定（申请人本人或管理员）。
//!
//! 后台侧：报表车道执行者领到任务后调 [`run`]：取登记行 → 清本任务的暂存目录 → 调处理函数 → 结果文件挪到
//! `数据目录/report_jobs/<任务编号>/` → 「登记行写结果 + 任务完成」同一写事务提交（租约失效则整笔不入库、挪好的文件删掉）。
//! 处理函数返回 [`JobRefused`] 时记「做不了」并完成任务（不重试）；其它错误交给任务队列退避重试。

use super::REPORT_LANE;
use crate::MainConfig;
use crate::worker::queue::{Executor, PRIORITY_NORMAL, Task, enqueue, run_in_write_tx};
use postgres::{Client, GenericClient, Transaction};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 库时钟的「现在」（UTC 文本，与任务队列同格式）。
const NOW: &str = "ei_utc_text(now())";

/// 登记去重咨询锁的键空间（两段式咨询锁的第一段，别处不要用这个数）。
const ENQUEUE_LOCK_SPACE: i32 = 0x4552_0042;

/// 进度最多每 0.5 秒写一次库（做完那一下总写）。
const PROGRESS_EVERY: Duration = Duration::from_millis(500);

/// 业务上做不了（参数不对、没有数据等）：不重试，页面显示这句话。
#[derive(Debug)]
pub struct JobRefused(pub String);

impl JobRefused {
    pub fn new(reason: impl Into<String>) -> JobRefused {
        JobRefused(reason.into())
    }
}

impl std::fmt::Display for JobRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for JobRefused {}

/// 处理函数交给框架的结果文件：已写在 [`JobContext::staging_dir`] 下的 `staged`。
#[derive(Debug, Clone)]
pub struct JobFile {
    /// 下载时给浏览器的文件名（框架去掉路径分隔符等不安全字符）
    pub file_name: String,
    /// MIME 类型，例如 application/pdf、application/vnd.openxmlformats-officedocument.spreadsheetml.sheet
    pub content_type: String,
    /// 暂存目录下的文件
    pub staged: PathBuf,
}

/// 处理函数的结果。
#[derive(Debug, Clone, Default)]
pub struct JobOutput {
    /// 给人看的一句话结果
    pub summary: String,
    /// 结果文件（没有文件的任务，如补出汇总包、名单确认，留空）
    pub file: Option<JobFile>,
}

impl JobOutput {
    /// 只有一句话结果。
    pub fn summary(summary: impl Into<String>) -> JobOutput {
        JobOutput { summary: summary.into(), file: None }
    }

    /// 一句话结果 + 一个文件。
    pub fn with_file(summary: impl Into<String>, file_name: impl Into<String>, content_type: impl Into<String>, staged: PathBuf) -> JobOutput {
        JobOutput { summary: summary.into(), file: Some(JobFile { file_name: file_name.into(), content_type: content_type.into(), staged }) }
    }
}

/// 处理函数手上的这件任务：参数、申请人、暂存目录、写进度。
pub struct JobContext {
    task_id: i64,
    kind: String,
    params: Value,
    requested_by: String,
    staging: PathBuf,
    last_progress: Option<Instant>,
}

impl JobContext {
    /// 任务编号（= 登记行编号）。
    pub fn task_id(&self) -> i64 {
        self.task_id
    }

    /// 任务种类（`super::TASK_REPORT_*`）。
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// 登记时的参数。
    pub fn params(&self) -> &Value {
        &self.params
    }

    /// 申请人（登录名）。
    pub fn requested_by(&self) -> &str {
        &self.requested_by
    }

    /// 本次执行的暂存目录（已建好、是空的；结果文件写在这里，交给框架挪走；失败时框架清掉）。
    pub fn staging_dir(&self) -> &Path {
        &self.staging
    }

    /// 写进度：做了 `done`，一共 `total`，`note` 一句说明。至多每 0.5 秒真正写一次库（`done >= total` 时总写）。
    /// 自成短事务，**不要在只读事务里调**（在两段工作之间调）。
    pub fn progress(&mut self, client: &mut impl GenericClient, done: i64, total: i64, note: &str) -> anyhow::Result<()> {
        let due = done >= total || self.last_progress.is_none_or(|at| at.elapsed() >= PROGRESS_EVERY);
        if !due {
            return Ok(());
        }
        let note: String = note.chars().take(200).collect();
        client.execute(
            &format!("UPDATE report_jobs SET progress_done=$2, progress_total=$3, progress_note=$4, progress_at={NOW} WHERE task_id=$1 AND finished_at IS NULL"),
            &[&self.task_id, &done, &total, &note],
        )?;
        self.last_progress = Some(Instant::now());
        Ok(())
    }
}

/// 登记的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Enqueued {
    /// 任务编号
    pub task_id: i64,
    /// true = 同一人同一参数已有没做完的任务，返回的是原任务
    pub existing: bool,
}

/// 参数规范化（键排序）后的摘要：种类 + 申请人 + 参数。
fn params_key(kind: &str, requested_by: &str, params: &Value) -> String {
    // serde_json 的 Map 默认按键排序（未开 preserve_order），to_string 即规范形式
    let canonical = format!("{kind}\u{1f}{requested_by}\u{1f}{params}");
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// 登记一件报表任务（在网页的写事务里调）。同一人同一参数还有排队或处理中的，返回原任务；
/// 原任务已失败到上限或已丢失的，把它记为结束（原因照抄）再登记新的。
pub fn enqueue_job(tx: &mut Transaction<'_>, kind: &str, params: &Value, requested_by: &str, title: &str) -> anyhow::Result<Enqueued> {
    anyhow::ensure!(REPORT_LANE.kinds.contains(&kind), "报表车道没有「{kind}」这种任务");
    let requested_by = requested_by.trim();
    anyhow::ensure!(!requested_by.is_empty(), "报表任务要记申请人");
    let key = params_key(kind, requested_by, params);
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&ENQUEUE_LOCK_SPACE, &key])?;
    let open = tx.query_opt(
        "SELECT r.task_id, t.state, t.last_error FROM report_jobs r LEFT JOIN task_queue t ON t.id = r.task_id \
         WHERE r.params_key = $1 AND r.finished_at IS NULL",
        &[&key],
    )?;
    if let Some(row) = open {
        let task_id: i64 = row.get(0);
        let state: Option<String> = row.get(1);
        if matches!(state.as_deref(), Some("pending" | "running")) {
            return Ok(Enqueued { task_id, existing: true });
        }
        let reason = match state {
            Some(_) => format!("失败：{}", row.get::<_, Option<String>>(2).unwrap_or_default()),
            None => "任务已丢失".to_string(),
        };
        tx.execute(&format!("UPDATE report_jobs SET finished_at={NOW}, refused=$2 WHERE task_id=$1 AND finished_at IS NULL"), &[&task_id, &reason])?;
    }
    let title: String = title.trim().chars().take(200).collect();
    let task_id = enqueue(tx, kind, params, PRIORITY_NORMAL, &title)?;
    tx.execute(
        &format!(
            "INSERT INTO report_jobs(task_id, kind, requested_by, params_json, params_key, title, requested_at) VALUES ($1,$2,$3,$4,$5,$6,{NOW})"
        ),
        &[&task_id, &kind, &requested_by, &params.to_string(), &key, &title],
    )?;
    Ok(Enqueued { task_id, existing: false })
}

/// 一件报表任务现在的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobState {
    /// 排队，前面还有 `ahead` 个（同车道、待处理）
    Queued { ahead: i64 },
    /// 处理中
    Running,
    /// 上一次失败，等退避后自动重试
    Retrying { last_error: String },
    /// 做完
    Done,
    /// 业务上做不了（不重试）
    Refused { reason: String },
    /// 重试到上限仍失败（管理员可在任务队列页重试）
    Failed { last_error: String },
    /// 任务行已清理而登记行没做完（极少见：进程长期不跑）
    Lost,
}

/// 页面看的一行。
#[derive(Debug, Clone)]
pub struct JobStatus {
    pub task_id: i64,
    pub kind: String,
    pub title: String,
    pub requested_by: String,
    /// 登记时刻（UTC 文本）
    pub requested_at: String,
    pub state: JobState,
    pub progress_done: i64,
    pub progress_total: i64,
    pub progress_note: String,
    pub summary: Option<String>,
    pub file_name: Option<String>,
    pub content_type: Option<String>,
    pub file_size: Option<i64>,
    /// 做完时刻（UTC 文本）
    pub finished_at: Option<String>,
}

const STATUS_COLUMNS: &str = "r.task_id, r.kind, r.title, r.requested_by, r.requested_at, r.progress_done, r.progress_total, r.progress_note, \
     r.summary, r.file_name, r.content_type, r.file_size, r.finished_at, r.refused, t.state, COALESCE(t.last_error,''), t.priority";

fn status_from_row(client: &mut impl GenericClient, row: &postgres::Row) -> anyhow::Result<JobStatus> {
    let task_id: i64 = row.get(0);
    let finished_at: Option<String> = row.get(12);
    let refused: Option<String> = row.get(13);
    let task_state: Option<String> = row.get(14);
    let last_error: String = row.get(15);
    let state = if finished_at.is_some() {
        match refused {
            Some(reason) => JobState::Refused { reason },
            None => JobState::Done,
        }
    } else {
        match task_state.as_deref() {
            Some("running") => JobState::Running,
            Some("pending") if !last_error.is_empty() => JobState::Retrying { last_error },
            Some("pending") => {
                let priority: i64 = row.get(16);
                let ahead: i64 = client
                    .query_one(
                        "SELECT COUNT(*) FROM task_queue WHERE state='pending' AND kind = ANY($1) AND (priority < $2 OR (priority = $2 AND id < $3))",
                        &[&lane_kinds(), &priority, &task_id],
                    )?
                    .get(0);
                JobState::Queued { ahead }
            }
            Some("failed") => JobState::Failed { last_error },
            // 'done' 而登记行没写结果：处理函数没经框架完成（不该出现），按丢失显示
            _ => JobState::Lost,
        }
    };
    Ok(JobStatus {
        task_id,
        kind: row.get(1),
        title: row.get(2),
        requested_by: row.get(3),
        requested_at: row.get(4),
        state,
        progress_done: row.get(5),
        progress_total: row.get(6),
        progress_note: row.get(7),
        summary: row.get(8),
        file_name: row.get(9),
        content_type: row.get(10),
        file_size: row.get(11),
        finished_at,
    })
}

fn lane_kinds() -> Vec<String> {
    REPORT_LANE.kinds.iter().map(|k| k.to_string()).collect()
}

/// 一件报表任务的状态；没有这件（或已清理）给 None。
pub fn job_status(client: &mut impl GenericClient, task_id: i64) -> anyhow::Result<Option<JobStatus>> {
    let row = client.query_opt(
        &format!("SELECT {STATUS_COLUMNS} FROM report_jobs r LEFT JOIN task_queue t ON t.id = r.task_id WHERE r.task_id = $1"),
        &[&task_id],
    )?;
    row.map(|row| status_from_row(client, &row)).transpose()
}

/// 某人最近登记的 `limit` 件（新的在前）。
pub fn jobs_of(client: &mut impl GenericClient, requested_by: &str, limit: i64) -> anyhow::Result<Vec<JobStatus>> {
    let rows = client.query(
        &format!(
            "SELECT {STATUS_COLUMNS} FROM report_jobs r LEFT JOIN task_queue t ON t.id = r.task_id \
             WHERE r.requested_by = $1 ORDER BY r.task_id DESC LIMIT $2"
        ),
        &[&requested_by, &limit],
    )?;
    rows.iter().map(|row| status_from_row(client, row)).collect()
}

/// 报表结果文件的总目录。
pub fn jobs_dir(config: &MainConfig) -> PathBuf {
    config.data_dir.join("report_jobs")
}

fn final_dir(config: &MainConfig, task_id: i64) -> PathBuf {
    jobs_dir(config).join(task_id.to_string())
}

fn staging_dir(config: &MainConfig, task: &Task) -> PathBuf {
    jobs_dir(config).join(".staging").join(format!("{}-{}", task.id, task.attempts))
}

/// 做完的任务的结果文件路径；没做完、没有文件或文件已不在给 None。
pub fn result_file(config: &MainConfig, status: &JobStatus) -> Option<PathBuf> {
    if status.state != JobState::Done {
        return None;
    }
    let path = final_dir(config, status.task_id).join(status.file_name.as_deref()?);
    path.is_file().then_some(path)
}

/// 下载文件名去掉路径分隔符、控制字符与开头的点，最长 120 字；剩空给「结果」。
fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
        .take(120)
        .collect();
    let cleaned = cleaned.trim().trim_start_matches('.').trim().to_string();
    if cleaned.is_empty() { "结果".to_string() } else { cleaned }
}

/// 报表车道执行者的处理入口：用 #43 的 [`super::handlers::handle`] 做。
pub fn run(config: &MainConfig, client: &mut Client, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    run_with(config, client, task, executor, super::handlers::handle)
}

/// 同 [`run`]，处理函数由调用方给（测试用）。
pub fn run_with(
    config: &MainConfig,
    client: &mut Client,
    task: &Task,
    executor: &Executor,
    handler: impl FnOnce(&MainConfig, &mut Client, &mut JobContext) -> anyhow::Result<JobOutput>,
) -> anyhow::Result<()> {
    let row = client.query_opt("SELECT kind, params_json, requested_by, finished_at FROM report_jobs WHERE task_id=$1", &[&task.id])?;
    let Some(row) = row else {
        tracing::warn!("[报表车道] 任务 {} 没有登记行（已清理？），直接了结", task.id);
        return Ok(());
    };
    if row.get::<_, Option<String>>(3).is_some() {
        return Ok(()); // 已经做完（上一次提交后进程才死）：交给调用方补记完成
    }
    let staging = staging_dir(config, task);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let mut job = JobContext {
        task_id: task.id,
        kind: row.get(0),
        params: serde_json::from_str(row.get::<_, &str>(1)).unwrap_or(Value::Null),
        requested_by: row.get(2),
        staging: staging.clone(),
        last_progress: None,
    };
    let outcome = handler(config, client, &mut job);
    let result = match outcome {
        Ok(output) => finish(config, client, task, executor, output),
        Err(error) => match error.chain().find_map(|cause| cause.downcast_ref::<JobRefused>()) {
            Some(refused) => {
                let reason: String = refused.0.chars().take(500).collect();
                run_in_write_tx(client, task, executor, "报表任务做不了", |tx| {
                    tx.execute(&format!("UPDATE report_jobs SET finished_at={NOW}, refused=$2 WHERE task_id=$1 AND finished_at IS NULL"), &[&task.id, &reason])?;
                    Ok(())
                })
            }
            None => Err(error),
        },
    };
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// 「登记行写结果 + 任务完成」同一事务；结果文件在这个事务里、确认任务仍归自己之后才挪到正式位置（工单 #99）。
/// 先挪后确认的话，租约已过期的执行者会把接手者已经交付的结果文件删掉。提交报错时文件留在原位：提交可能其实已成功；
/// 真没成的，下一个执行者就位前先清掉，登记行到期删除时目录也一起删。
fn finish(config: &MainConfig, client: &mut Client, task: &Task, executor: &Executor, output: JobOutput) -> anyhow::Result<()> {
    let summary: String = output.summary.chars().take(500).collect();
    let (mut name, mut content_type, mut size) = (None, None, None);
    if let Some(file) = &output.file {
        anyhow::ensure!(file.staged.is_file(), "处理函数交来的结果文件不存在：{}", file.staged.display());
        name = Some(safe_file_name(&file.file_name));
        content_type = Some(file.content_type.clone());
        size = Some(std::fs::metadata(&file.staged)?.len() as i64);
    }
    crate::pg::write_tx(client, "报表任务完成", |tx| {
        tx.execute(
            &format!(
                "UPDATE report_jobs SET finished_at={NOW}, summary=$2, file_name=$3, content_type=$4, file_size=$5, \
                 progress_done=GREATEST(progress_done, progress_total) WHERE task_id=$1 AND finished_at IS NULL"
            ),
            &[&task.id, &summary, &name, &content_type, &size],
        )?;
        // 租约已失效就在这里报错返回；没失效则任务行已被本事务锁住，挪文件期间别人接手不了
        crate::worker::queue::complete(tx, task, executor)?;
        if let (Some(file), Some(name)) = (&output.file, &name) {
            let dir = final_dir(config, task.id);
            let target = dir.join(name);
            // 事务体遇死锁会整段重跑：上一遍已经挪过去的就不再挪
            if file.staged.is_file() {
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir)?;
                std::fs::rename(&file.staged, &target)?;
            }
        }
        Ok(())
    })
}

/// 到期清理（定时线程①调）：做完超过保留时长的、以及没做完但任务已失败/丢失且登记超过保留时长的，连同文件一起删。
/// 一轮最多 200 件（自成短事务，先删行再删文件；行删了文件没删成的，下一轮按目录补删）。返回删掉的件数。
pub fn purge_expired(config: &MainConfig, client: &mut impl GenericClient) -> anyhow::Result<usize> {
    let hours = super::keep_hours() as i32;
    let removed: Vec<i64> = client
        .query(
            "DELETE FROM report_jobs WHERE task_id IN (\
               SELECT r.task_id FROM report_jobs r LEFT JOIN task_queue t ON t.id = r.task_id \
               WHERE (r.finished_at IS NOT NULL AND r.finished_at < ei_utc_text(now() - make_interval(hours => $1))) \
                  OR (r.finished_at IS NULL AND r.requested_at < ei_utc_text(now() - make_interval(hours => $1)) \
                      AND (t.id IS NULL OR t.state NOT IN ('pending','running'))) \
               ORDER BY r.task_id LIMIT 200) RETURNING task_id",
            &[&hours],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect();
    for task_id in &removed {
        let _ = std::fs::remove_dir_all(final_dir(config, *task_id));
    }
    sweep_orphan_dirs(config, client)?;
    Ok(removed.len())
}

/// 目录在、登记行不在的结果目录（删行后删文件前进程死了留下的），以及超过保留时长的暂存目录，补删。
fn sweep_orphan_dirs(config: &MainConfig, client: &mut impl GenericClient) -> anyhow::Result<()> {
    let Ok(entries) = std::fs::read_dir(jobs_dir(config)) else { return Ok(()) };
    let mut numbered = Vec::new();
    for entry in entries.flatten() {
        if let Some(id) = entry.file_name().to_str().and_then(|name| name.parse::<i64>().ok()) {
            numbered.push(id);
        }
    }
    if !numbered.is_empty() {
        let known: std::collections::HashSet<i64> =
            client.query("SELECT task_id FROM report_jobs WHERE task_id = ANY($1)", &[&numbered])?.iter().map(|row| row.get(0)).collect();
        for id in numbered.into_iter().filter(|id| !known.contains(id)) {
            let _ = std::fs::remove_dir_all(final_dir(config, id));
        }
    }
    let keep = Duration::from_secs(super::keep_hours() as u64 * 3600);
    if let Ok(staged) = std::fs::read_dir(jobs_dir(config).join(".staging")) {
        for entry in staged.flatten() {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age > keep);
            if old {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
