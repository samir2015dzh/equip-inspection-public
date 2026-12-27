//! 持久化任务队列（采集端与主系统共用）：库表 + 后台进程，不引入外部中间件。
//!
//! 在双端架构里的位置：
//!   - 采集端：提交接口只做「收下 → 照片落盘 → 记一条打包任务」就返回；加密打包、放进摆渡发件箱由采集端后台进程做。
//!   - 主系统：后台进程把收件箱里的包登记成「导入」任务，导入后再为每张照片登记「照片处理」任务。
//!   网页请求线程从不做这些重活。任务表放在各端自己的业务库里，「写业务数据 + 登记任务」在同一个事务里提交。
//!
//! 【#16 口径在 Rust 侧的直接落法：任务按「车道」分派，回收按任务种类限定】
//!   每种任务属于且只属于一条车道（`Lane`）；每条车道由一个后台执行者（线程或独立进程）独占消费：
//!     - 取任务（`claim_next`）只取本车道的种类；
//!     - 启动回收（`recover_interrupted`）只把【本车道种类】里停在「处理中」的任务放回待处理——
//!       另一车道的执行者可能正在跑它自己的任务，绝不能被别的进程启动时误判为「中断」而重复执行。
//!   主系统车道：导入车道（摆渡包导入、配置重发，高优先级）与照片车道（照片处理，低优先级）在主系统后台进程里
//!   各占一个线程，照片处理再慢也不挡导入；备份车道（备份、恢复这类重活）从一开始就规划为【独立进程】
//!   （`equip-inspection main backup-worker`），不与导入/照片共用进程，不重蹈「单线程串行全部重活」。
//!   备份与恢复的处理函数属二期范围，一期只立车道与进程骨架。
//!
//! 任务状态：pending 待处理（含退避等待重试的）/ running 处理中 / done 已完成（保留 7 天）/ failed 失败待人工重试。
//! 时间口径：任务表里的时刻一律用 UTC 文本（可直接按字符串比较先后），与本机时区无关。

use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::Value;

/// 优先级：数字越小越先处理。
pub const PRIORITY_HIGH: i64 = 10;
/// 普通优先级。
pub const PRIORITY_NORMAL: i64 = 50;
/// 低优先级（照片处理垫后，#2 范围 3）。
pub const PRIORITY_LOW: i64 = 90;

/// 自动重试：同一任务最多尝试 5 次；第 n 次失败后等 min(5×2^n, 300) 秒再试，用来扛过「库一时被锁」
/// 「磁盘一时写不进」这类暂时性故障；超过 5 次转 failed，等人工点重试（任务内容与关联文件都还在）。
/// 工单 #64：已经认出是环境故障（磁盘满、目录没权限、库连不上，见 `crate::fault`）的不占次数，每 60 秒再试，环境好了自己接着跑。
pub const MAX_ATTEMPTS: i64 = 5;
const RETRY_BASE_SECONDS: i64 = 5;
const RETRY_MAX_SECONDS: i64 = 300;
/// 已完成任务保留 7 天供排查，之后清理，避免任务表无限增长；失败任务不自动清理。
pub const KEEP_FINISHED_DAYS: i64 = 7;

/// 队列表结构。采集端基准表结构（ei-collector 的 schema.rs）里有同样一段，由那边的测试核对两处一致。
pub const QUEUE_SCHEMA: &str = "
CREATE TABLE task_queue(
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL,                   -- 任务种类；种类决定所属车道（见 Lane）
    priority INTEGER NOT NULL,            -- 数字越小越先处理
    subject TEXT NOT NULL DEFAULT '',     -- 给人看的处理对象（设备编号、包文件名、照片名），队列页显示用
    payload_json TEXT NOT NULL,           -- 处理所需的参数（JSON）；照片等大文件只存路径，不存内容
    state TEXT NOT NULL DEFAULT 'pending',
    attempts INTEGER NOT NULL DEFAULT 0,  -- 已尝试次数
    enqueued_at TEXT NOT NULL,            -- 登记时刻（UTC），「最老一条等待时长」按它算
    available_at TEXT NOT NULL,           -- 最早可被取走的时刻（UTC），失败退避用
    started_at TEXT, finished_at TEXT,
    last_error TEXT                       -- 最近一次失败的原因
);
CREATE INDEX idx_task_queue_pick ON task_queue(state, kind, priority, available_at, id);
";

/// 一条车道：名称 + 独占的任务种类。
#[derive(Debug, Clone, Copy)]
pub struct Lane {
    /// 车道名（日志与队列页用）
    pub name: &'static str,
    /// 本车道独占的任务种类
    pub kinds: &'static [&'static str],
}

/// 取出待处理的一条任务。
#[derive(Debug, Clone)]
pub struct Task {
    /// 任务编号
    pub id: i64,
    /// 种类
    pub kind: String,
    /// 给人看的对象
    pub subject: String,
    /// 参数
    pub payload: Value,
    /// 含本次在内的尝试次数
    pub attempts: i64,
}

fn utc_text(moment: DateTime<Utc>) -> String {
    moment.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// 登记一个任务。不提交事务：由调用方与业务数据一起提交（见模块说明「同一个事务」）。返回任务编号。
pub fn enqueue(connection: &Connection, kind: &str, payload: &Value, priority: i64, subject: &str) -> rusqlite::Result<i64> {
    let now = utc_text(Utc::now());
    let subject: String = subject.chars().take(200).collect();
    connection.execute(
        "INSERT INTO task_queue(kind, priority, subject, payload_json, enqueued_at, available_at) VALUES (?,?,?,?,?,?)",
        params![kind, priority, subject, payload.to_string(), now, now],
    )?;
    Ok(connection.last_insert_rowid())
}

/// 同一对象是否已有未了结（待处理/处理中/失败待重试）的同类任务，用于避免重复登记。
pub fn has_open_task(connection: &Connection, kind: &str, subject: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_queue WHERE kind=? AND subject=? AND state IN ('pending','running','failed'))",
        params![kind, subject],
        |row| row.get(0),
    )
}

/// 取走本车道下一个可处理的任务并标为处理中；没有返回 None。
pub fn claim_next(connection: &mut Connection, lane: &Lane) -> rusqlite::Result<Option<Task>> {
    Ok(claim_batch(connection, lane, 1)?.pop())
}

/// 一次取走本车道最多 limit 个可处理任务（采集端切分封包用：几条记录封进同一个包，任务一起取、一起完成）。
/// 先只读看一眼有没有活，没有就不碰写锁——后台每 2 秒来一次，绝大多数时候没活（业务规格「2026-12-12 补充口径」第 5 条）；
/// 有活才用 BEGIN IMMEDIATE 先拿写锁再查再改，即使误开了两个同车道执行者，同一任务也不会被取走两次。
pub fn claim_batch(connection: &mut Connection, lane: &Lane, limit: usize) -> rusqlite::Result<Vec<Task>> {
    let now = utc_text(Utc::now());
    let sql = format!(
        "SELECT id, kind, subject, payload_json, attempts FROM task_queue WHERE state='pending' AND available_at<=? \
         AND kind IN ({}) ORDER BY priority, id LIMIT ?",
        placeholders(lane.kinds.len())
    );
    let pick = |connection: &Connection, limit: usize| -> rusqlite::Result<Vec<Task>> {
        let limit = limit as i64;
        let mut values: Vec<&dyn rusqlite::ToSql> = vec![&now];
        for kind in lane.kinds {
            values.push(kind);
        }
        values.push(&limit);
        let mut statement = connection.prepare_cached(&sql)?;
        let rows = statement.query_map(values.as_slice(), |row| {
            Ok(Task {
                id: row.get(0)?,
                kind: row.get(1)?,
                subject: row.get(2)?,
                payload: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or(Value::Null),
                attempts: row.get::<_, i64>(4)? + 1,
            })
        })?;
        rows.collect()
    };
    if pick(connection, 1)?.is_empty() {
        return Ok(Vec::new());
    }
    crate::db::write_tx(connection, |transaction| {
        let tasks = pick(transaction, limit)?;
        for task in &tasks {
            transaction.execute("UPDATE task_queue SET state='running', attempts=attempts+1, started_at=? WHERE id=?", params![now, task.id])?;
        }
        Ok(tasks)
    })
}

/// 在调用方的写事务里把任务标为已完成（与业务数据同一事务提交，见 `run_in_write_tx`）。
pub fn complete(connection: &Connection, task_id: i64) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE task_queue SET state='done', finished_at=?, last_error=NULL WHERE id=?",
        params![utc_text(Utc::now()), task_id],
    )?;
    Ok(())
}

/// 开一个写事务执行 `work`，并把任务标为已完成，一起提交：「业务数据 + 任务完成」要么都成、要么都不发生。
/// 重活（读文件、解码图片、解密）请放在调用本函数之前做完，写事务只包住真正的库写入，缩短写锁占用（#15 教训）。
pub fn run_in_write_tx<T>(
    connection: &mut Connection,
    task_id: i64,
    work: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let value = work(&transaction)?;
    complete(&transaction, task_id)?;
    transaction.commit()?;
    Ok(value)
}

/// 记一次失败：未到上限则退避后自动重试，到上限转 failed 等人工重试。
pub fn mark_failed(connection: &Connection, task: &Task, error_text: &str) -> rusqlite::Result<()> {
    let now = Utc::now();
    let error_text: String = error_text.chars().take(1000).collect();
    if task.attempts >= MAX_ATTEMPTS {
        connection.execute(
            "UPDATE task_queue SET state='failed', finished_at=?, last_error=? WHERE id=?",
            params![utc_text(now), error_text, task.id],
        )?;
    } else {
        let delay = (RETRY_BASE_SECONDS << task.attempts.min(10)).min(RETRY_MAX_SECONDS);
        connection.execute(
            "UPDATE task_queue SET state='pending', available_at=?, last_error=? WHERE id=?",
            params![utc_text(now + Duration::seconds(delay)), error_text, task.id],
        )?;
    }
    Ok(())
}

/// 记一次环境故障（工单 #64）：放回待处理、本次不算进尝试次数，隔 `fault::ENVIRONMENT_RETRY_SECONDS` 秒再试，永不转人工。
pub fn postpone(connection: &Connection, task: &Task, error_text: &str) -> rusqlite::Result<()> {
    let error_text: String = error_text.chars().take(1000).collect();
    connection.execute(
        "UPDATE task_queue SET state='pending', attempts=MAX(attempts-1, 0), available_at=?, last_error=? WHERE id=?",
        params![utc_text(Utc::now() + Duration::seconds(crate::fault::ENVIRONMENT_RETRY_SECONDS)), error_text, task.id],
    )?;
    Ok(())
}

/// 按错误种类记失败：环境故障走 [`postpone`]，数据问题走 [`mark_failed`]。返回是不是环境故障。
pub fn record_failure(connection: &Connection, task: &Task, error: &anyhow::Error) -> rusqlite::Result<bool> {
    let environment = crate::fault::is_environment(error);
    let detail = format!("{error:#}");
    if environment { postpone(connection, task, &detail)? } else { mark_failed(connection, task, &detail)? }
    Ok(environment)
}

/// 把全部失败任务一次放回待处理（队列页「全部重试」，工单 #64），返回放回条数。
pub fn retry_all_failed(connection: &Connection) -> rusqlite::Result<usize> {
    connection.execute(
        "UPDATE task_queue SET state='pending', attempts=0, available_at=?, finished_at=NULL WHERE state='failed'",
        params![utc_text(Utc::now())],
    )
}

/// 人工重试一个失败任务：放回待处理、尝试次数清零。返回是否真的放回了。
pub fn retry_failed(connection: &Connection, task_id: i64) -> rusqlite::Result<bool> {
    let changed = connection.execute(
        "UPDATE task_queue SET state='pending', attempts=0, available_at=?, finished_at=NULL WHERE id=? AND state='failed'",
        params![utc_text(Utc::now()), task_id],
    )?;
    Ok(changed > 0)
}

/// 车道执行者启动时调用：上次中断时停在「处理中」的【本车道】任务放回待处理续跑，返回放回的条数。
/// 只回收本车道种类（#16）：别的车道的执行者（例如独立的备份进程）此刻可能正在处理它自己的任务。
/// 前提：每条车道只有一个执行者；各处理函数都写成可重复执行，中断的任务重跑一遍不会产生重复数据。
pub fn recover_interrupted(connection: &Connection, lane: &Lane) -> rusqlite::Result<usize> {
    let sql = format!(
        "UPDATE task_queue SET state='pending', available_at=? WHERE state='running' AND kind IN ({})",
        placeholders(lane.kinds.len())
    );
    let now = utc_text(Utc::now());
    let mut values: Vec<&dyn rusqlite::ToSql> = vec![&now];
    for kind in lane.kinds {
        values.push(kind);
    }
    connection.execute(&sql, values.as_slice())
}

/// 清理早于保留天数完成的任务记录（只清已完成的），返回清理条数。
/// 这是一条删除语句：哪怕一行都删不到，SQLite 也要先拿到全库唯一的写锁——所以别放进高频循环里（工单 #72①），
/// 跟着各端的低频整理一起做。
pub fn purge_finished(connection: &Connection) -> rusqlite::Result<usize> {
    purge_finished_as_of(connection, Utc::now())
}

/// 同 [`purge_finished`]，「此刻」由调用方给（采集端例行清理的时钟是注入的；可以传写事务，并进调用方已有的事务里）。
pub fn purge_finished_as_of(connection: &Connection, now: DateTime<Utc>) -> rusqlite::Result<usize> {
    let cutoff = utc_text(now - Duration::days(KEEP_FINISHED_DAYS));
    connection.execute("DELETE FROM task_queue WHERE state='done' AND finished_at<?", [cutoff])
}

/// 队列状态（队列页用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct QueueStats {
    /// 待处理条数
    pub pending: i64,
    /// 处理中条数
    pub running: i64,
    /// 已完成（保留期内）条数
    pub done: i64,
    /// 失败待重试条数
    pub failed: i64,
    /// 最老一条未完成任务的等待秒数
    pub oldest_wait_seconds: f64,
    /// 失败任务（最近 50 条）：编号、种类、对象、次数、原因
    pub failed_tasks: Vec<(i64, String, String, i64, String)>,
    /// 出过错、正在自动重试的任务条数（不用人点，工单 #64）
    pub retrying: i64,
    /// 正在自动重试的任务（最早登记的 20 条）：编号、种类、对象、最近一次原因
    pub retrying_tasks: Vec<(i64, String, String, String)>,
    /// 按种类的未完成条数
    pub waiting_by_kind: Vec<(String, i64)>,
}

/// 取队列状态。
pub fn stats(connection: &Connection) -> rusqlite::Result<QueueStats> {
    let count = |state: &str| -> rusqlite::Result<i64> {
        connection.query_row("SELECT COUNT(*) FROM task_queue WHERE state=?", [state], |row| row.get(0))
    };
    let oldest: Option<String> = connection
        .query_row("SELECT MIN(enqueued_at) FROM task_queue WHERE state IN ('pending','running')", [], |row| row.get(0))?;
    let oldest_wait_seconds = oldest
        .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
        .map(|t| (Utc::now() - t.with_timezone(&Utc)).num_milliseconds() as f64 / 1000.0)
        .unwrap_or(0.0);
    let mut statement = connection.prepare(
        "SELECT id, kind, subject, attempts, COALESCE(last_error,'') FROM task_queue WHERE state='failed' ORDER BY id DESC LIMIT 50",
    )?;
    let failed_tasks = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))?
        .collect::<Result<_, _>>()?;
    let retrying = connection.query_row("SELECT COUNT(*) FROM task_queue WHERE state='pending' AND last_error IS NOT NULL", [], |row| row.get(0))?;
    let mut statement = connection.prepare(
        "SELECT id, kind, subject, last_error FROM task_queue WHERE state='pending' AND last_error IS NOT NULL ORDER BY id LIMIT 20",
    )?;
    let retrying_tasks =
        statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?.collect::<Result<_, _>>()?;
    let mut statement =
        connection.prepare("SELECT kind, COUNT(*) FROM task_queue WHERE state IN ('pending','running') GROUP BY kind ORDER BY kind")?;
    let waiting_by_kind = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?;
    Ok(QueueStats {
        pending: count("pending")?,
        running: count("running")?,
        done: count("done")?,
        failed: count("failed")?,
        oldest_wait_seconds: (oldest_wait_seconds * 10.0).round() / 10.0,
        failed_tasks,
        retrying,
        retrying_tasks,
        waiting_by_kind,
    })
}

/// 处理函数：拿到连接与任务，自己决定重活与写事务的边界（写库请经 `run_in_write_tx`）。
pub type Handler = fn(&mut Connection, &Task) -> anyhow::Result<()>;

/// 取本车道的任务逐个处理，直到没有可处理的（或处理够 max_tasks 个），返回处理（含失败）的任务数。
/// handlers：（种类, 处理函数）。处理函数出错或崩溃时整体回滚并记一次失败（自动退避重试）；未知种类直接记失败，不会被悄悄丢掉。
/// 遇到环境故障（工单 #64）本轮就停：别的任务多半一样做不成，不必挨个撞一遍，下一轮再试。
pub fn process_available(connection: &mut Connection, lane: &Lane, handlers: &[(&str, Handler)], max_tasks: Option<usize>) -> anyhow::Result<usize> {
    let mut processed = 0;
    while max_tasks.is_none_or(|limit| processed < limit) {
        let Some(task) = claim_next(connection, lane)? else { break };
        processed += 1;
        let handler = handlers.iter().find(|(kind, _)| *kind == task.kind).map(|(_, h)| *h);
        let outcome = match handler {
            Some(handler) => crate::fault::guard("处理任务", || handler(connection, &task)),
            None => Err(anyhow::anyhow!("没有处理「{}」任务的程序", task.kind)),
        };
        match outcome {
            Ok(()) => {
                // 处理函数没经 run_in_write_tx 写库（例如已处理过、直接跳过）时在这里补记完成；已完成的不受影响
                connection.execute(
                    "UPDATE task_queue SET state='done', finished_at=COALESCE(finished_at, ?), last_error=NULL WHERE id=? AND state='running'",
                    params![utc_text(Utc::now()), task.id],
                )?;
            }
            Err(error) => {
                let detail = format!("{error:#}");
                tracing::warn!("[{}车道] 任务 {}（{} {}）第 {} 次失败：{detail}", lane.name, task.id, task.kind, task.subject, task.attempts);
                if record_failure(connection, &task, &error)? {
                    break;
                }
            }
        }
    }
    Ok(processed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const IMPORT: Lane = Lane { name: "导入", kinds: &["import_package"] };
    const BACKUP: Lane = Lane { name: "备份", kinds: &["backup_run"] };

    fn queue() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().expect("临时目录");
        let mut connection = crate::db::open(&dir.path().join("q.db")).expect("打开");
        crate::db::migrate(&mut connection, &[crate::db::Migration { version: 1, name: "队列", sql: QUEUE_SCHEMA }]).expect("迁移");
        (dir, connection)
    }

    #[test]
    fn 车道只取本车道种类() {
        let (_dir, mut connection) = queue();
        enqueue(&connection, "backup_run", &json!({}), PRIORITY_HIGH, "备份").expect("登记");
        enqueue(&connection, "import_package", &json!({}), PRIORITY_LOW, "包").expect("登记");
        let task = claim_next(&mut connection, &IMPORT).expect("取").expect("有任务");
        assert_eq!(task.kind, "import_package");
        assert!(claim_next(&mut connection, &IMPORT).expect("取").is_none());
    }

    #[test]
    fn 回收按任务种类限定_不误收别的车道正在跑的任务() {
        let (_dir, mut connection) = queue();
        enqueue(&connection, "backup_run", &json!({}), PRIORITY_NORMAL, "备份").expect("登记");
        enqueue(&connection, "import_package", &json!({}), PRIORITY_NORMAL, "包").expect("登记");
        // 备份进程取走备份任务（处理中），导入执行者也取走导入任务后「中断」
        claim_next(&mut connection, &BACKUP).expect("取").expect("有任务");
        claim_next(&mut connection, &IMPORT).expect("取").expect("有任务");
        // 导入执行者重启回收：只放回导入任务，备份任务仍是处理中
        assert_eq!(recover_interrupted(&connection, &IMPORT).expect("回收"), 1);
        let backup_state: String =
            connection.query_row("SELECT state FROM task_queue WHERE kind='backup_run'", [], |r| r.get(0)).expect("查");
        assert_eq!(backup_state, "running");
    }

    /// 没活时取任务不碰写锁：别人正占着写锁（操作者在提交）也当场返回，不排队（业务规格「2026-12-12 补充口径」第 5 条）。
    #[test]
    fn 没活时取任务不占写锁() {
        let (dir, mut connection) = queue();
        let writer = crate::db::open(&dir.path().join("q.db")).expect("打开");
        writer.execute_batch("BEGIN IMMEDIATE").expect("占写锁");
        connection.busy_timeout(std::time::Duration::ZERO).expect("不等");
        assert!(claim_batch(&mut connection, &IMPORT, 40).expect("没活").is_empty());
        assert!(claim_next(&mut connection, &IMPORT).expect("没活").is_none());
        writer.execute_batch("ROLLBACK").expect("放开");
        enqueue(&connection, "import_package", &json!({}), PRIORITY_NORMAL, "包").expect("登记");
        assert_eq!(claim_batch(&mut connection, &IMPORT, 40).expect("取").len(), 1);
    }

    #[test]
    fn 失败退避与上限转人工() {
        let (_dir, mut connection) = queue();
        enqueue(&connection, "import_package", &json!({}), PRIORITY_NORMAL, "包").expect("登记");
        fn boom(_: &mut Connection, _: &Task) -> anyhow::Result<()> {
            anyhow::bail!("模拟故障")
        }
        assert_eq!(process_available(&mut connection, &IMPORT, &[("import_package", boom)], None).expect("处理"), 1);
        let (state, error): (String, String) = connection
            .query_row("SELECT state, last_error FROM task_queue", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("查");
        assert_eq!((state.as_str(), error.as_str()), ("pending", "模拟故障"));
        connection.execute("UPDATE task_queue SET attempts=?, available_at='2000-01-01T00:00:00.000Z'", [MAX_ATTEMPTS - 1]).expect("改");
        process_available(&mut connection, &IMPORT, &[("import_package", boom)], None).expect("处理");
        let task_id: i64 = connection.query_row("SELECT id FROM task_queue WHERE state='failed'", [], |r| r.get(0)).expect("转失败");
        assert!(retry_failed(&connection, task_id).expect("重试"));
    }

    #[test]
    fn t64_环境故障不占次数也不转人工_程序崩溃按失败记_可全部重试() {
        let (_dir, mut connection) = queue();
        for name in ["包一", "包二"] {
            enqueue(&connection, "import_package", &json!({}), PRIORITY_NORMAL, name).expect("登记");
        }
        fn disk_full(_: &mut Connection, _: &Task) -> anyhow::Result<()> {
            Err(anyhow::Error::from(std::io::Error::from_raw_os_error(28)).context("写盘失败"))
        }
        for _ in 0..MAX_ATTEMPTS + 3 {
            connection.execute("UPDATE task_queue SET available_at='2000-01-01T00:00:00.000Z'", []).expect("改");
            assert_eq!(process_available(&mut connection, &IMPORT, &[("import_package", disk_full)], None).expect("处理"), 1, "碰到环境故障本轮就停");
        }
        let (pending, attempts): (i64, i64) = connection
            .query_row("SELECT COUNT(*), MAX(attempts) FROM task_queue WHERE state='pending'", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("查");
        assert_eq!((pending, attempts), (2, 0), "一直在自动重试，没有转人工");
        assert_eq!(stats(&connection).expect("统计").retrying, 1);
        // 处理程序崩溃：执行者不倒，按失败记，到上限转人工
        fn crash(_: &mut Connection, _: &Task) -> anyhow::Result<()> {
            panic!("算错下标")
        }
        connection.execute("UPDATE task_queue SET attempts=?, available_at='2000-01-01T00:00:00.000Z'", [MAX_ATTEMPTS - 1]).expect("改");
        assert_eq!(process_available(&mut connection, &IMPORT, &[("import_package", crash)], None).expect("处理"), 2);
        let after = stats(&connection).expect("统计");
        assert_eq!(after.failed, 2);
        assert!(after.failed_tasks[0].4.contains("程序崩溃：算错下标"));
        assert_eq!(retry_all_failed(&connection).expect("全部重试"), 2);
        assert_eq!(stats(&connection).expect("统计").failed, 0);
    }

    #[test]
    fn 写事务与任务完成一起提交() {
        let (_dir, mut connection) = queue();
        connection.execute_batch("CREATE TABLE biz(v TEXT);").expect("建表");
        enqueue(&connection, "import_package", &json!({}), PRIORITY_NORMAL, "包").expect("登记");
        fn ok(connection: &mut Connection, task: &Task) -> anyhow::Result<()> {
            run_in_write_tx(connection, task.id, |tx| {
                tx.execute("INSERT INTO biz VALUES ('x')", [])?;
                Ok(())
            })
        }
        process_available(&mut connection, &IMPORT, &[("import_package", ok)], None).expect("处理");
        let state: String = connection.query_row("SELECT state FROM task_queue", [], |r| r.get(0)).expect("查");
        assert_eq!(state, "done");
        assert_eq!(stats(&connection).expect("统计").done, 1);
    }
}
