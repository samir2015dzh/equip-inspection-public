//! 写事务唯一入口（写操作规矩一、二、四）。
//!
//! PostgreSQL 多个写事务可以同时跑，代价是会出现 SQLite 单写者时没有的三种「换个时机再来一次就好」的失败：
//!   - 40P01 死锁：两个事务互相等对方的行锁，库会挑一个回滚；
//!   - 40001 序列化失败：可串行化隔离下检测到冲突（READ COMMITTED 下也可能由 `FOR UPDATE` 遇到并发更新触发）；
//!   - 55P03 等锁超时：等锁超过连接的 `lock_timeout`。
//! 这里把「开事务 → 事务体 → 提交」包成一个函数，遇这三种整体回滚、随机退避后重跑事务体，最多重试 [`MAX_RETRIES`] 次；
//! 重试与慢事务都记日志与计数（[`tx_stats`]，#46 的监控巡检取这里的数）。
//!
//! 事务体会被重跑，所以里面只许做库操作：照片落盘、发文件、调外部接口放在事务外（先暂存、提交后再挪正）。
//!
//! 提交那一刻连接断了，库里可能已经提交、也可能没有，程序这边无从得知（[`commit_unknown`]）。事务外准备了文件的调用方遇到它
//! **不能删自己的暂存文件**——万一已经登记了，文件一删就账上有、盘上没有；留着，由各自的收拾步骤按库里实际有没有登记来归位或清掉。

use postgres::error::SqlState;
use postgres::{Client, Transaction};
use rand::Rng;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// 最多重试次数（不含第一次）。
pub const MAX_RETRIES: u32 = 3;
/// 慢事务门槛：超过记日志与计数（规矩二：单次写事务不超过 200 ms）。
pub const SLOW_TX: Duration = Duration::from_millis(200);

/// 记进「较慢写事务」清单的门槛：超过它的按类别（标签）记最长耗时与次数（压测与 #47 验收用，见 [`notable_tx`]）。
pub const NOTABLE_TX: Duration = Duration::from_millis(20);

/// 本进程提交过的最长写事务（纳秒），无锁记录。
static LONGEST_NANOS: AtomicU64 = AtomicU64::new(0);

/// 超过 [`NOTABLE_TX`] 的写事务按标签记（最长耗时, 次数）。只有慢事务才进这把锁，快事务只碰上面的原子数。
static NOTABLE: std::sync::Mutex<std::collections::BTreeMap<String, (Duration, u64)>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// 本进程提交过的最长写事务耗时。
pub fn longest_tx() -> Duration {
    Duration::from_nanos(LONGEST_NANOS.load(Ordering::Relaxed))
}

/// 超过 [`NOTABLE_TX`] 的写事务，按标签给出（标签, 最长耗时, 次数），最长的在前。
pub fn notable_tx() -> Vec<(String, Duration, u64)> {
    let map = NOTABLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut list: Vec<_> = map.iter().map(|(label, (longest, count))| (label.clone(), *longest, *count)).collect();
    list.sort_by(|a, b| b.1.cmp(&a.1));
    list
}

/// 清零最长写事务与较慢清单（压测分段统计用）。
pub fn reset_notable_tx() {
    LONGEST_NANOS.store(0, Ordering::Relaxed);
    NOTABLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clear();
}

fn record_duration(label: &str, elapsed: Duration) {
    LONGEST_NANOS.fetch_max(u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX), Ordering::Relaxed);
    if elapsed > NOTABLE_TX {
        let mut map = NOTABLE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = map.entry(label.to_string()).or_insert((Duration::ZERO, 0));
        entry.0 = entry.0.max(elapsed);
        entry.1 += 1;
    }
}

thread_local! {
    static SLOWEST: std::cell::RefCell<Option<(Duration, String)>> = const { std::cell::RefCell::new(None) };
}

/// 取出本线程自上次取出以来提交得最慢的写事务（耗时、标签）并清零。压测与「单次写事务 ≤ 200 ms」验收用：
/// 按线程记，几个测试同时跑互不干扰。
pub fn take_slowest_on_this_thread() -> Option<(Duration, String)> {
    SLOWEST.with(|slowest| slowest.borrow_mut().take())
}

/// 写事务计数（进程内累计）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TxStats {
    /// 已提交的写事务
    pub committed: u64,
    /// 因死锁重试的次数
    pub deadlock_retries: u64,
    /// 因序列化失败重试的次数
    pub serialization_retries: u64,
    /// 因等锁超时重试的次数
    pub lock_timeout_retries: u64,
    /// 重试用尽仍失败的写事务
    pub exhausted: u64,
    /// 超过 200 ms 才提交的写事务
    pub slow: u64,
}

static COMMITTED: AtomicU64 = AtomicU64::new(0);
static DEADLOCK: AtomicU64 = AtomicU64::new(0);
static SERIALIZATION: AtomicU64 = AtomicU64::new(0);
static LOCK_TIMEOUT: AtomicU64 = AtomicU64::new(0);
static EXHAUSTED: AtomicU64 = AtomicU64::new(0);
static SLOW: AtomicU64 = AtomicU64::new(0);

/// 取本进程的写事务计数快照。
pub fn tx_stats() -> TxStats {
    TxStats {
        committed: COMMITTED.load(Ordering::Relaxed),
        deadlock_retries: DEADLOCK.load(Ordering::Relaxed),
        serialization_retries: SERIALIZATION.load(Ordering::Relaxed),
        lock_timeout_retries: LOCK_TIMEOUT.load(Ordering::Relaxed),
        exhausted: EXHAUSTED.load(Ordering::Relaxed),
        slow: SLOW.load(Ordering::Relaxed),
    }
}

/// 错误链里是否有可重试的库错误，有就返回它的 SQLSTATE。
pub fn retryable_state(error: &anyhow::Error) -> Option<SqlState> {
    error.chain().find_map(|cause| {
        let code = cause.downcast_ref::<postgres::Error>()?.code()?;
        [SqlState::T_R_DEADLOCK_DETECTED, SqlState::T_R_SERIALIZATION_FAILURE, SqlState::LOCK_NOT_AVAILABLE]
            .into_iter()
            .find(|c| c == code)
    })
}

/// 提交时连接断了，不知道库里提交成了没有。
#[derive(Debug)]
struct CommitUnknown;

impl std::fmt::Display for CommitUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("提交时与数据库的连接断开，不确定这次改动有没有写进去")
    }
}

/// 这个错误是不是「不知道提交成了没有」（见模块说明）。
pub fn commit_unknown(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CommitUnknown>().is_some()
}

/// 提交失败时库有没有明确答复「没提交成」：有答复的（违反延迟约束等）肯定已回滚；连接断了、库正在关闭（57P01 一类）时说不准。
fn mark_unknown_commit(error: postgres::Error) -> anyhow::Error {
    let answered = error.code().is_some_and(|code| !code.code().starts_with("57P") && !code.code().starts_with("08"));
    let error = anyhow::Error::from(error);
    if answered { error } else { error.context(CommitUnknown) }
}

fn describe(state: &SqlState) -> &'static str {
    if *state == SqlState::T_R_DEADLOCK_DETECTED {
        "死锁"
    } else if *state == SqlState::T_R_SERIALIZATION_FAILURE {
        "序列化失败"
    } else {
        "等锁超时"
    }
}

fn count_retry(state: &SqlState) {
    let counter = if *state == SqlState::T_R_DEADLOCK_DETECTED {
        &DEADLOCK
    } else if *state == SqlState::T_R_SERIALIZATION_FAILURE {
        &SERIALIZATION
    } else {
        &LOCK_TIMEOUT
    };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// 退避：第 n 次重试等 n × (20–80) 毫秒的随机时长，错开同时撞上的事务。
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis(u64::from(attempt) * rand::thread_rng().gen_range(20..=80))
}

/// 跑一个写事务：成功返回事务体的结果，遇可重试错误按上面的口径重试。`label` 写进日志，说明是哪类写操作。
pub fn write_tx<T>(client: &mut Client, label: &str, body: impl FnMut(&mut Transaction<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
    write_tx_counted(client, label, body).map(|(value, _)| value)
}

/// 同 [`write_tx`]，另外返回这次重试了几次（测试与压测用）。
pub fn write_tx_counted<T>(
    client: &mut Client,
    label: &str,
    mut body: impl FnMut(&mut Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<(T, u32)> {
    let mut retries = 0;
    loop {
        let started = Instant::now();
        let outcome = (|| {
            let mut transaction = client.transaction()?;
            let value = body(&mut transaction)?;
            transaction.commit().map_err(mark_unknown_commit)?;
            anyhow::Ok(value)
        })();
        match outcome {
            Ok(value) => {
                COMMITTED.fetch_add(1, Ordering::Relaxed);
                let elapsed = started.elapsed();
                record_duration(label, elapsed);
                SLOWEST.with(|slowest| {
                    let mut slowest = slowest.borrow_mut();
                    if slowest.as_ref().is_none_or(|(longest, _)| elapsed > *longest) {
                        *slowest = Some((elapsed, label.to_string()));
                    }
                });
                if elapsed > SLOW_TX {
                    SLOW.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(label, elapsed_ms = elapsed.as_millis() as u64, "写事务超过 200 ms");
                }
                return Ok((value, retries));
            }
            Err(error) => {
                let Some(state) = retryable_state(&error) else {
                    return Err(error);
                };
                if retries >= MAX_RETRIES {
                    EXHAUSTED.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(label, code = state.code(), retries, "写事务重试用尽仍失败");
                    return Err(error.context(format!(
                        "写事务「{label}」遇{}（SQLSTATE {}），重试 {MAX_RETRIES} 次仍失败，请稍后再试",
                        describe(&state),
                        state.code()
                    )));
                }
                retries += 1;
                count_retry(&state);
                tracing::warn!(label, code = state.code(), attempt = retries, "写事务遇{}，整体回滚后重试", describe(&state));
                std::thread::sleep(backoff(retries));
            }
        }
    }
}

/// 条件更新（规矩四）：`UPDATE … WHERE id=$1 AND state='旧状态'` 这类只该命中一行的语句。
/// 命中一行返回 true；命中零行（状态已被别人改了）返回 false，由调用方按「已被处理」口径回话；命中多行是写法错误，报错回滚。
pub fn update_one(transaction: &mut Transaction<'_>, sql: &str, params: &[&(dyn postgres::types::ToSql + Sync)]) -> anyhow::Result<bool> {
    let rows = transaction.execute(sql, params)?;
    anyhow::ensure!(rows <= 1, "条件更新应只命中一行，实际命中 {rows} 行：{sql}");
    Ok(rows == 1)
}
