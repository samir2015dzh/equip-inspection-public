//! 主系统任务队列的 PostgreSQL 版（工单 #42）：多个执行者同时领取也不会领重。
//!
//! 与 `ei_core::task_queue`（SQLite 版）的关系：类型与口径共用（`Lane`、`Task`、`QueueStats`、优先级、重试上限与退避、保留天数），
//! 存储各自实现——采集端继续用 SQLite 版（2026-12-13 项目方定），本文件只给主系统用，SQLite 版一行不改。
//!
//! 与 SQLite 版不同的三处（#34 第 3 条、写操作规矩四）：
//!   1. **领取**：`FOR UPDATE SKIP LOCKED` 一条语句「挑 + 标处理中」。同一车道开几个执行者（线程或进程）都行：
//!      别人已锁住的行直接跳过，同一任务不会被领两次，也不会互相排队等。
//!   2. **租约代替「每条车道只有一个执行者」**：领取时记 `claimed_by`（执行者编号）与 `lease_until`（库时钟 + 租期）；
//!      执行者处理途中由 [`LeaseKeeper`] 定期续租。进程死了，租约到期后任何执行者在下一轮领取前用 [`reclaim_expired`] 放回待处理。
//!      SQLite 版启动时「把本车道所有处理中的放回」的回收法在多执行者下会把别人正在跑的任务也放回，这里不用。
//!   3. **完成与记失败认执行者**：都带 `claimed_by = 本执行者 AND state = 'running'` 条件。租约过期被别人接手后，
//!      旧执行者的「完成」改到零行 → 报 [`LeaseLost`]，业务写入随写事务一起回滚，不会两边各记一遍。
//!
//! 时刻：队列里的时刻一律取**库的时钟**（`ei_utc_text(now())`，见 pg/schema_v1.sql），格式同 SQLite 版的 UTC 文本，按字符串比先后；
//! 多台机器上的后台进程不必对表。
//! 连接：同步驱动，只在后台线程或 `spawn_blocking` 里调用；后台进程用 `crate::pg::Db::background()` 的连接。

use crate::pg::{update_one, write_tx};
use ei_core::task_queue::{KEEP_FINISHED_DAYS, MAX_ATTEMPTS};
pub use ei_core::task_queue::{Lane, PRIORITY_HIGH, PRIORITY_LOW, PRIORITY_NORMAL, QueueStats, Task};
use postgres::{Client, GenericClient, Transaction};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 库时钟的「现在」（UTC 文本）。
const NOW: &str = "ei_utc_text(now())";

/// 退避：第 n 次失败后等 min(5×2^n, 300) 秒。
const RETRY_BASE_SECONDS: i64 = 5;
const RETRY_MAX_SECONDS: i64 = 300;

/// 默认租期（秒）：环境变量 MAIN_TASK_LEASE_SECONDS 可改。续租每 1/3 租期一次，
/// 所以执行者卡死或进程被杀后，最迟一个租期后任务回到待处理。
pub const DEFAULT_LEASE_SECONDS: u64 = 300;

/// 租约已失效：任务已被回收或被别的执行者接手，本执行者不能再完成或记失败它。
#[derive(Debug)]
pub struct LeaseLost {
    /// 任务编号
    pub task_id: i64,
    /// 本执行者
    pub executor: String,
}

impl std::fmt::Display for LeaseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "任务 {} 的租约已失效（执行者 {} 处理太久或被判中断，任务已回收或由别的执行者接手），本次结果不入库", self.task_id, self.executor)
    }
}

impl std::error::Error for LeaseLost {}

/// 一个执行者（车道里的一个线程）：编号全局唯一，租期可配。
#[derive(Debug, Clone)]
pub struct Executor {
    /// 执行者编号：进程号-车道-序号-随机串，`pg_stat_activity` 之外在任务表里也看得出是谁领的
    pub id: String,
    /// 租期
    pub lease: Duration,
}

impl Executor {
    /// 新建：`lane` 车道的第 `index` 个执行者。
    pub fn new(lane: &Lane, index: usize) -> Executor {
        let lease = std::env::var("MAIN_TASK_LEASE_SECONDS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|seconds| *seconds >= 3)
            .unwrap_or(DEFAULT_LEASE_SECONDS);
        Executor::with_lease(lane, index, Duration::from_secs(lease))
    }

    /// 新建并指定租期（测试用）。
    pub fn with_lease(lane: &Lane, index: usize, lease: Duration) -> Executor {
        Executor { id: format!("{}-{}-{}-{}", std::process::id(), lane.name, index, crate::store::random_hex(3)), lease }
    }

    fn lease_seconds(&self) -> f64 {
        self.lease.as_secs_f64()
    }
}

fn kinds(lane: &Lane) -> Vec<String> {
    lane.kinds.iter().map(|k| k.to_string()).collect()
}

fn subject_text(subject: &str) -> String {
    subject.chars().take(200).collect()
}

/// 登记一个任务。在调用方的写事务里执行，与业务数据一起提交。返回任务编号。
pub fn enqueue(tx: &mut impl GenericClient, kind: &str, payload: &Value, priority: i64, subject: &str) -> anyhow::Result<i64> {
    let row = tx.query_one(
        &format!("INSERT INTO task_queue(kind, priority, subject, payload_json, enqueued_at, available_at) VALUES ($1,$2,$3,$4,{NOW},{NOW}) RETURNING id"),
        &[&kind, &priority, &subject_text(subject), &payload.to_string()],
    )?;
    Ok(row.get(0))
}

/// 同一对象是否已有未了结（待处理/处理中/失败待重试）的同类任务。
pub fn has_open_task(client: &mut impl GenericClient, kind: &str, subject: &str) -> anyhow::Result<bool> {
    Ok(client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM task_queue WHERE kind=$1 AND subject=$2 AND state IN ('pending','running','failed'))",
            &[&kind, &subject_text(subject)],
        )?
        .get(0))
}

/// 同一对象没有未了结的同类任务时才登记（收件箱收件这类「看一眼再登记」）：返回新任务编号，已有则 None。
/// 「先查后插」在多个执行者同时收件时会登记重复，所以先拿一把按（种类, 对象）取的**事务级**咨询锁（随事务结束自动释放，漏不了），
/// 同一对象的两次登记串行，不同对象互不挡。在调用方的写事务里执行。
pub fn enqueue_unique(tx: &mut Transaction<'_>, kind: &str, payload: &Value, priority: i64, subject: &str) -> anyhow::Result<Option<i64>> {
    let subject = subject_text(subject);
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&ENQUEUE_LOCK_SPACE, &format!("{kind}\u{1f}{subject}")])?;
    if has_open_task(tx, kind, &subject)? {
        return Ok(None);
    }
    enqueue(tx, kind, payload, priority, &subject).map(Some)
}

/// 登记去重咨询锁的键空间（两段式咨询锁的第一段，别处不要用这个数）。
const ENQUEUE_LOCK_SPACE: i32 = 0x4551_0042;

fn task_from_row(row: &postgres::Row) -> Task {
    Task {
        id: row.get("id"),
        kind: row.get("kind"),
        subject: row.get("subject"),
        payload: serde_json::from_str(row.get::<_, &str>("payload_json")).unwrap_or(Value::Null),
        attempts: row.get("attempts"),
    }
}

/// 领取本车道最多 `limit` 个可处理任务并标为处理中（自成一个短事务）。返回的任务按优先级、编号排好。
/// `FOR UPDATE SKIP LOCKED`：别的执行者正在领的行直接跳过，不排队、不重复。
///
/// 规则（工单 #82）：**要 `limit` 个，最多只领 `limit` 个**。「挑哪几个」必须只算一次，所以挑选写在
/// `WITH picked AS MATERIALIZED (…)` 里——先物化的公共表表达式整条语句只执行一遍，结果存下来再与任务表连接。
/// 不能写回 `UPDATE … FROM (SELECT … LIMIT n FOR UPDATE SKIP LOCKED) AS picked WHERE t.id = picked.id`：
/// 统计信息认为任务表几乎是空的时候（PostgreSQL 16 上实测：上次收集统计信息时表里恰好 1 行，之后又进来好几条——
/// 新装的库头一阵、任务表几乎空着时做的整库恢复之后都可能这样），PostgreSQL 会把这个子查询放到嵌套循环的内层，
/// 外层每扫一行就把它重算一遍；重算时本语句刚改过的行被跳过，于是每次挑出来的是「下一批」，
/// `LIMIT` 形同虚设，本车道全部待处理任务都被标成处理中，而调用方只处理它要的那几个，
/// 其余的白占一次尝试次数，等租约到期才被回收（恢复后的摆渡包重放因此漏补）。
/// `MATERIALIZED` 不许省：不写的话是否物化由 PostgreSQL 自己决定，这里要的是写死的保证。
pub fn claim(client: &mut Client, lane: &Lane, executor: &Executor, limit: usize) -> anyhow::Result<Vec<Task>> {
    let limit = limit.max(1) as i64;
    let rows = client.query(
        &format!(
            "WITH picked AS MATERIALIZED ( \
               SELECT id FROM task_queue WHERE state='pending' AND kind = ANY($3) AND available_at <= {NOW} \
               ORDER BY priority, id LIMIT $4 FOR UPDATE SKIP LOCKED) \
             UPDATE task_queue AS t SET state='running', attempts=t.attempts+1, started_at={NOW}, claimed_by=$1, \
               lease_until=ei_utc_text(now() + make_interval(secs => $2)) \
             FROM picked \
             WHERE t.id = picked.id \
             RETURNING t.id, t.kind, t.subject, t.payload_json, t.attempts, t.priority"
        ),
        &[&executor.id, &executor.lease_seconds(), &kinds(lane), &limit],
    )?;
    let mut tasks: Vec<(i64, Task)> = rows.iter().map(|row| (row.get::<_, i64>("priority"), task_from_row(row))).collect();
    tasks.sort_by_key(|(priority, task)| (*priority, task.id));
    Ok(tasks.into_iter().map(|(_, task)| task).collect())
}

/// 领取本车道下一个可处理的任务；没有返回 None。
pub fn claim_next(client: &mut Client, lane: &Lane, executor: &Executor) -> anyhow::Result<Option<Task>> {
    Ok(claim(client, lane, executor, 1)?.into_iter().next())
}

/// 在调用方的写事务里把任务标为已完成（与业务数据同一事务提交）。租约已失效时报 [`LeaseLost`]，整笔写事务随之回滚。
pub fn complete(tx: &mut Transaction<'_>, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    let done = update_one(
        tx,
        &format!(
            "UPDATE task_queue SET state='done', finished_at={NOW}, last_error=NULL, lease_until=NULL \
             WHERE id=$1 AND state='running' AND claimed_by=$2"
        ),
        &[&task.id, &executor.id],
    )?;
    if !done {
        return Err(LeaseLost { task_id: task.id, executor: executor.id.clone() }.into());
    }
    Ok(())
}

/// 开一个写事务跑 `work`，并把任务标为已完成，一起提交：「业务数据 + 任务完成」要么都成、要么都不发生。
/// 事务体遇死锁等会被整段重跑（`crate::pg::write_tx`），所以里面只做库操作；重活（读文件、解码、解密）放在调用前做完。
pub fn run_in_write_tx<T>(
    client: &mut Client,
    task: &Task,
    executor: &Executor,
    label: &str,
    mut work: impl FnMut(&mut Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    write_tx(client, label, |tx| {
        let value = work(tx)?;
        complete(tx, task, executor)?;
        Ok(value)
    })
}

/// 处理函数没经写事务完成任务时（例如已处理过、直接跳过）补记完成；已完成或租约已失效的不动。返回是否补记了。
pub fn finish_if_running(client: &mut impl GenericClient, task: &Task, executor: &Executor) -> anyhow::Result<bool> {
    let changed = client.execute(
        &format!(
            "UPDATE task_queue SET state='done', finished_at=COALESCE(finished_at, {NOW}), last_error=NULL, lease_until=NULL \
             WHERE id=$1 AND state='running' AND claimed_by=$2"
        ),
        &[&task.id, &executor.id],
    )?;
    Ok(changed == 1)
}

/// 记一次失败：未到上限则退避后自动重试，到上限转 failed 等人工重试。只改本执行者还持有租约的任务，返回是否记上了。
pub fn mark_failed(client: &mut impl GenericClient, task: &Task, executor: &Executor, error_text: &str) -> anyhow::Result<bool> {
    let error_text: String = error_text.chars().take(1000).collect();
    let changed = if task.attempts >= MAX_ATTEMPTS {
        client.execute(
            &format!(
                "UPDATE task_queue SET state='failed', finished_at={NOW}, last_error=$3, lease_until=NULL \
                 WHERE id=$1 AND state='running' AND claimed_by=$2"
            ),
            &[&task.id, &executor.id, &error_text],
        )?
    } else {
        let delay = (RETRY_BASE_SECONDS << task.attempts.clamp(0, 10)).min(RETRY_MAX_SECONDS) as f64;
        client.execute(
            "UPDATE task_queue SET state='pending', available_at=ei_utc_text(now() + make_interval(secs => $3)), last_error=$4, \
               claimed_by=NULL, lease_until=NULL \
             WHERE id=$1 AND state='running' AND claimed_by=$2",
            &[&task.id, &executor.id, &delay, &error_text],
        )?
    };
    Ok(changed == 1)
}

/// 记一次环境故障（工单 #64）：放回待处理、本次不算进尝试次数，隔 `fault::ENVIRONMENT_RETRY_SECONDS` 秒再试，永不转人工。
/// 只改本执行者还持有租约的任务，返回是否记上了。
pub fn postpone(client: &mut impl GenericClient, task: &Task, executor: &Executor, error_text: &str) -> anyhow::Result<bool> {
    let error_text: String = error_text.chars().take(1000).collect();
    let changed = client.execute(
        "UPDATE task_queue SET state='pending', attempts=GREATEST(attempts-1, 0), \
           available_at=ei_utc_text(now() + make_interval(secs => $3)), last_error=$4, claimed_by=NULL, lease_until=NULL \
         WHERE id=$1 AND state='running' AND claimed_by=$2",
        &[&task.id, &executor.id, &(ei_core::fault::ENVIRONMENT_RETRY_SECONDS as f64), &error_text],
    )?;
    Ok(changed == 1)
}

/// 错误链里有没有环境故障（磁盘满、目录没权限、库连不上或正在重启……）。库错误按 SQLSTATE 前两位分：
/// 08 连接、53 资源不足（含磁盘满、连接数满）、57P 管理员停库/崩溃恢复、58 系统错误、40 死锁与串行化、55P03 等锁超时。
/// 语句超时（57014）不算：同一条语句多半每次都超时，要人看。
pub fn is_environment(error: &anyhow::Error) -> bool {
    ei_core::fault::is_environment(error)
        || error.chain().any(|cause| {
            cause.downcast_ref::<r2d2::Error>().is_some()
                || cause.downcast_ref::<postgres::Error>().is_some_and(|error| {
                    error.is_closed()
                        || error.code().is_some_and(|state| {
                            let code = state.code();
                            ["08", "53", "57P", "58", "40"].iter().any(|prefix| code.starts_with(prefix)) || code == "55P03"
                        })
                })
        })
}

/// 续租：把本执行者名下仍在处理中的这些任务的租约顺延一个租期，返回续上的条数。
pub fn renew(client: &mut impl GenericClient, executor: &Executor, task_ids: &[i64]) -> anyhow::Result<u64> {
    if task_ids.is_empty() {
        return Ok(0);
    }
    Ok(client.execute(
        "UPDATE task_queue SET lease_until=ei_utc_text(now() + make_interval(secs => $3)) \
         WHERE id = ANY($1) AND state='running' AND claimed_by=$2",
        &[&task_ids, &executor.id, &executor.lease_seconds()],
    )?)
}

/// 回收本车道租约已到期的处理中任务（执行者进程死了、卡死没续租），放回待处理、立刻可领，返回条数。
/// 任何执行者都可以调，多个执行者同时调也只会放回一次（条件更新）；正在续租的任务租约不会到期，不会被误收。
/// 已到重试上限的不再放回，直接转 failed（重复中断的任务多半是一碰就让进程崩的，留给人看）。
pub fn reclaim_expired(client: &mut impl GenericClient, lane: &Lane) -> anyhow::Result<u64> {
    let kinds = kinds(lane);
    let failed = client.execute(
        &format!(
            "UPDATE task_queue SET state='failed', finished_at={NOW}, claimed_by=NULL, lease_until=NULL, \
               last_error='执行中断（租约到期未续）且已到重试上限，请人工核查后重试' \
             WHERE state='running' AND kind = ANY($1) AND lease_until < {NOW} AND attempts >= $2"
        ),
        &[&kinds, &MAX_ATTEMPTS],
    )?;
    let back = client.execute(
        &format!(
            "UPDATE task_queue SET state='pending', available_at={NOW}, claimed_by=NULL, lease_until=NULL \
             WHERE state='running' AND kind = ANY($1) AND lease_until < {NOW}"
        ),
        &[&kinds],
    )?;
    Ok(failed + back)
}

/// 人工重试一个失败任务：放回待处理、尝试次数清零。返回是否真的放回了（条件更新：两人同时点只放回一次）。
pub fn retry_failed(client: &mut impl GenericClient, task_id: i64) -> anyhow::Result<bool> {
    let changed = client.execute(
        &format!(
            "UPDATE task_queue SET state='pending', attempts=0, available_at={NOW}, finished_at=NULL, claimed_by=NULL, lease_until=NULL \
             WHERE id=$1 AND state='failed'"
        ),
        &[&task_id],
    )?;
    Ok(changed == 1)
}

/// 把全部失败任务一次放回待处理（队列页「全部重试」，工单 #64），返回放回条数。
pub fn retry_all_failed(client: &mut impl GenericClient) -> anyhow::Result<u64> {
    Ok(client.execute(
        &format!(
            "UPDATE task_queue SET state='pending', attempts=0, available_at={NOW}, finished_at=NULL, claimed_by=NULL, lease_until=NULL \
             WHERE state='failed'"
        ),
        &[],
    )?)
}

/// 清理早于保留天数完成的任务记录（只清已完成的），返回清理条数。
pub fn purge_finished(client: &mut impl GenericClient) -> anyhow::Result<u64> {
    Ok(client.execute(
        "DELETE FROM task_queue WHERE state='done' AND finished_at < ei_utc_text(now() - make_interval(days => $1))",
        &[&(KEEP_FINISHED_DAYS as i32)],
    )?)
}

/// 取队列状态（队列页用）。
pub fn stats(client: &mut impl GenericClient) -> anyhow::Result<QueueStats> {
    let counts = client.query_one(
        "SELECT COUNT(*) FILTER (WHERE state='pending'), COUNT(*) FILTER (WHERE state='running'), \
                COUNT(*) FILTER (WHERE state='done'), COUNT(*) FILTER (WHERE state='failed'), \
                MIN(enqueued_at) FILTER (WHERE state IN ('pending','running')), \
                COUNT(*) FILTER (WHERE state='pending' AND last_error IS NOT NULL) \
         FROM task_queue",
        &[],
    )?;
    let oldest: Option<String> = counts.get(4);
    let oldest_wait_seconds = oldest
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_milliseconds() as f64 / 1000.0)
        .unwrap_or(0.0)
        .max(0.0);
    let failed_tasks = client
        .query("SELECT id, kind, subject, attempts, COALESCE(last_error,'') FROM task_queue WHERE state='failed' ORDER BY id DESC LIMIT 50", &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    let retrying_tasks = client
        .query("SELECT id, kind, subject, last_error FROM task_queue WHERE state='pending' AND last_error IS NOT NULL ORDER BY id LIMIT 20", &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
        .collect();
    let waiting_by_kind = client
        .query("SELECT kind, COUNT(*) FROM task_queue WHERE state IN ('pending','running') GROUP BY kind ORDER BY kind", &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    Ok(QueueStats {
        pending: counts.get(0),
        running: counts.get(1),
        done: counts.get(2),
        failed: counts.get(3),
        oldest_wait_seconds: (oldest_wait_seconds * 10.0).round() / 10.0,
        failed_tasks,
        retrying: counts.get(5),
        retrying_tasks,
        waiting_by_kind,
    })
}

/// 续租员：一个后台进程一个，替本进程所有执行者手上的任务定期续租（每 1/3 租期一次），
/// 处理函数不用自己操心续租；进程一死续租就停，租约到期后任务被回收。
#[derive(Clone, Default)]
pub struct LeaseKeeper {
    held: Arc<Mutex<HashSet<(String, i64)>>>,
}

/// 持有期间替这条任务续租，离开作用域即停止续租。
pub struct LeaseGuard {
    keeper: LeaseKeeper,
    key: (String, i64),
}

impl Drop for LeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut held) = self.keeper.held.lock() {
            held.remove(&self.key);
        }
    }
}

impl LeaseKeeper {
    /// 新建（还没起续租线程，见 [`LeaseKeeper::spawn`]）。
    pub fn new() -> LeaseKeeper {
        LeaseKeeper::default()
    }

    /// 开始替这条任务续租。
    pub fn hold(&self, executor: &Executor, task: &Task) -> LeaseGuard {
        let key = (executor.id.clone(), task.id);
        if let Ok(mut held) = self.held.lock() {
            held.insert(key.clone());
        }
        LeaseGuard { keeper: self.clone(), key }
    }

    /// 把当前持有的任务按执行者分组各续一次租，返回续上的条数。
    pub fn renew_all(&self, client: &mut impl GenericClient, lease: Duration) -> anyhow::Result<u64> {
        let snapshot: Vec<(String, i64)> = match self.held.lock() {
            Ok(held) => held.iter().cloned().collect(),
            Err(_) => return Ok(0),
        };
        let mut by_executor: std::collections::BTreeMap<String, Vec<i64>> = Default::default();
        for (executor, task_id) in snapshot {
            by_executor.entry(executor).or_default().push(task_id);
        }
        let mut renewed = 0;
        for (id, task_ids) in by_executor {
            renewed += renew(client, &Executor { id, lease }, &task_ids)?;
        }
        Ok(renewed)
    }

    /// 起续租线程：每 1/3 租期从后台连接池取一个连接续一轮；续租失败只记日志（下轮再续，租期留有两轮余量）。
    pub fn spawn(&self, db: crate::pg::Db, lease: Duration) -> std::thread::JoinHandle<()> {
        self.spawn_until(db, lease, Arc::new(std::sync::atomic::AtomicBool::new(false)))
    }

    /// 同 [`LeaseKeeper::spawn`]，`stop` 置位后线程收场（后台进程收场与测试用）。
    pub fn spawn_until(&self, db: crate::pg::Db, lease: Duration, stop: Arc<std::sync::atomic::AtomicBool>) -> std::thread::JoinHandle<()> {
        use std::sync::atomic::Ordering;
        let keeper = self.clone();
        std::thread::spawn(move || {
            let step = Duration::from_millis(200).min(lease / 3);
            let mut waited = Duration::ZERO;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(step);
                waited += step;
                if waited < lease / 3 {
                    continue;
                }
                waited = Duration::ZERO;
                let round = db.background().and_then(|mut client| keeper.renew_all(&mut *client, lease));
                if let Err(error) = round {
                    tracing::warn!("[续租] 本轮续租失败，下轮再续：{error:#}");
                }
            }
        })
    }
}

/// 处理函数：拿到连接、任务与执行者，自己决定重活与写事务的边界（写库请经 [`run_in_write_tx`]）。
pub type Handler<'a> = &'a dyn Fn(&mut Client, &Task, &Executor) -> anyhow::Result<()>;

/// 领本车道的任务逐个处理，直到没有可处理的（或处理够 max_tasks 个），返回处理（含失败）的任务数。
/// 每领一个前先回收到期租约。处理函数出错记一次失败（退避重试）；租约已失效的不再记（任务已在别人手里）；未知种类直接记失败。
/// 处理函数崩溃（panic）也按失败记，执行者不倒；遇到环境故障本轮就停，任务不占次数、隔一会儿自动再试（工单 #64）。
pub fn process_available(
    client: &mut Client,
    lane: &Lane,
    executor: &Executor,
    keeper: &LeaseKeeper,
    dispatch: Handler<'_>,
    max_tasks: Option<usize>,
) -> anyhow::Result<usize> {
    process_until(client, lane, executor, keeper, dispatch, max_tasks, &|| false)
}

/// 同 [`process_available`]，另在每次领任务之前看一次 `should_stop`：返回 true 就不再领，手上的做完即止。
/// 常驻后台靠它在恢复数据开始时停手——不能等「处理到空」，积压多时那可能是几十分钟以后。
pub fn process_until(
    client: &mut Client,
    lane: &Lane,
    executor: &Executor,
    keeper: &LeaseKeeper,
    dispatch: Handler<'_>,
    max_tasks: Option<usize>,
    should_stop: &dyn Fn() -> bool,
) -> anyhow::Result<usize> {
    let mut processed = 0;
    while max_tasks.is_none_or(|limit| processed < limit) && !should_stop() {
        let reclaimed = reclaim_expired(client, lane)?;
        if reclaimed > 0 {
            tracing::info!("[{}车道] 回收租约到期的中断任务 {reclaimed} 条", lane.name);
        }
        let Some(task) = claim_next(client, lane, executor)? else {
            break;
        };
        processed += 1;
        let guard = keeper.hold(executor, &task);
        crate::watchdog::touch(&format!("任务 {}（{} {}）", task.id, task.kind, task.subject));
        let outcome = ei_core::fault::guard("处理任务", || dispatch(client, &task, executor));
        match outcome {
            Ok(()) => {
                finish_if_running(client, &task, executor)?;
            }
            Err(error) if error.chain().any(|cause| cause.downcast_ref::<LeaseLost>().is_some()) => {
                tracing::warn!("[{}车道] {error:#}", lane.name);
            }
            Err(error) if is_environment(&error) => {
                let detail = format!("{error:#}");
                tracing::warn!("[{}车道] 任务 {}（{} {}）遇到环境故障，稍后自动再试：{detail}", lane.name, task.id, task.kind, task.subject);
                postpone(client, &task, executor, &detail)?;
                break;
            }
            Err(error) => {
                let detail = format!("{error:#}");
                tracing::warn!("[{}车道] 任务 {}（{} {}）第 {} 次失败：{detail}", lane.name, task.id, task.kind, task.subject, task.attempts);
                mark_failed(client, &task, executor, &detail)?;
            }
        }
        drop(guard);
    }
    Ok(processed)
}

#[cfg(test)]
mod tests;
