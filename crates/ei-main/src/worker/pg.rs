//! 主系统后台进程的 PostgreSQL 版（工单 #42）：车道执行者接 `pg::Db` 的后台连接池，执行者数可配。
//!
//! 与原先 SQLite 版后台进程（单进程、每条车道一个执行者；已删，工单 #74③）的区别：
//!   - **每条车道可开多个执行者**（#34 第 3 条）：导入车道 MAIN_IMPORT_WORKERS 个（默认 2）、照片车道 MAIN_PHOTO_WORKERS 个
//!     （默认 2）、报表车道 MAIN_REPORT_WORKERS 个（默认 1；矩阵导出、标签 PDF 等重活，见 report_jobs），各一个线程，各自从任务队列 `FOR UPDATE SKIP LOCKED` 领取，不会领重（worker::queue）。同一台设备的记录靠设备锁
//!     串行、不同设备并行，所以多个导入执行者的账面与一个执行者一致（ferry_import::pg 的多执行者用例守着）。
//!   - **中断回收按执行者租约**：不再「启动时把本车道的执行中全部放回」（那个假设每条车道只有一个执行者）；每个执行者领任务前回收
//!     租约到期的，一个进程一个续租线程替本进程手上的任务续租（LeaseKeeper），进程死了租约到期后由别的执行者接手。
//!   - **定时工作拆成三个线程**（工单第 5 条）：①漏检冻结与断流补判、链路判定、豁免到期、配置比对重发、清理已完成任务
//!     （清理是低频的，每 10 分钟一次，工单 #72①）；
//!     ②照片到期轮换；③点检月汇总包。各自取连接、各自开短事务，慢的不推迟快的。冻结本身按设备号升序分小批写（ledger::pg）。
//!   - 每一轮现取连接、用完归还（不长期占着池里的连接；库重启后下一轮自然换新连接）。
//!
//! 连接数：后台池（MAIN_PG_BACKGROUND_POOL，默认 10）要容得下「全部执行者 + 三个定时线程 + 续租线程」，启动时核对，不够就报错
//! 说明要调哪个变量，免得执行者排队等连接、把租约等过期。
//!
//! 恢复期间（restore.rs 的维护标记在）各执行者与定时线程整轮跳过；一轮做到一半恢复才开始的，做完手上这一件就停
//! （每领一个任务、定时线程每做一项、照片轮换每一批之前各看一次标记，见 [`restoring`]）。
//! 调用约定：同步驱动，只在普通线程里跑，不要在 tokio 异步线程上调用或丢弃持有连接池的对象。

use super::queue::{Executor, Handler, LeaseKeeper, Task, process_until, purge_finished};
use super::{IMPORT_LANE, PHOTO_LANE, interval, periodic_interval};
use crate::MainConfig;
use crate::config_publish::TASK_PUBLISH_CONFIG;
use crate::ferry_import::TASK_IMPORT_PACKAGE;
use crate::pg::Db;
use crate::photos::TASK_PROCESS_PHOTO;
use crate::report_jobs::REPORT_LANE;
use crate::watchdog::{Board, PROCESS_WORKER, Pulse};
use ei_core::calendar::factory_now;
use ei_core::task_queue::Lane;
use postgres::Client;
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 导入车道执行者数（MAIN_IMPORT_WORKERS，默认 2，至少 1）。
pub fn import_workers() -> usize {
    workers_from_env("MAIN_IMPORT_WORKERS", 2)
}

/// 照片车道执行者数（MAIN_PHOTO_WORKERS，默认 2，至少 1）。
pub fn photo_workers() -> usize {
    workers_from_env("MAIN_PHOTO_WORKERS", 2)
}

/// 报表车道执行者数（MAIN_REPORT_WORKERS，默认 1，至少 1）。
pub fn report_workers() -> usize {
    workers_from_env("MAIN_REPORT_WORKERS", 1)
}

fn workers_from_env(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default).max(1)
}

/// 三个定时线程、续租线程、报到（工单 #64）各要一个连接。
pub const NON_EXECUTOR_CONNECTIONS: usize = 5;

/// 后台池至少要多大（执行者全部同时取连接时不排队）。
pub fn connections_needed(import: usize, photo: usize, report: usize) -> usize {
    import + photo + report + NON_EXECUTOR_CONNECTIONS
}

/// 按任务种类分派给各模块的 PostgreSQL 版处理函数。
pub fn dispatch(config: &MainConfig, client: &mut Client, task: &Task, executor: &Executor) -> anyhow::Result<()> {
    match task.kind.as_str() {
        TASK_IMPORT_PACKAGE => crate::ferry_import::pg::import_package(config, client, task, executor),
        TASK_PUBLISH_CONFIG => {
            crate::config_publish::pg::publish_if_changed(config, client, &factory_now(), task.payload["force"].as_bool().unwrap_or(false))?;
            Ok(())
        }
        TASK_PROCESS_PHOTO => crate::photos::pg::process_photo(config, client, task, executor),
        kind if REPORT_LANE.kinds.contains(&kind) => crate::report_jobs::pg::run(config, client, task, executor),
        other => anyhow::bail!("没有处理「{other}」任务的程序"),
    }
}

/// 恢复数据是不是已经开始（维护标记在不在）。后台每做一件会写库、动文件的事之前看一次，在就不再往下做。
/// 只在一轮开头看不够：积压多时一轮要跑很久，恢复开始之后那一轮还在往马上要被换掉的库里写。
fn restoring(config: &MainConfig) -> bool {
    crate::restore::maintenance_message(config).is_some()
}

/// 一个执行者的一轮：（导入车道 0 号执行者先收件）领本车道任务处理到空或处理够 `max_tasks` 个，返回处理数。
/// 恢复数据一开始就不再领新任务。
pub fn lane_round(
    config: &MainConfig,
    client: &mut Client,
    lane: &Lane,
    executor: &Executor,
    keeper: &LeaseKeeper,
    collects_inbox: bool,
    max_tasks: Option<usize>,
) -> anyhow::Result<usize> {
    if collects_inbox {
        crate::ferry_import::pg::collect_inbox(config, client)?;
    }
    let processed = {
        let handler = |client: &mut Client, task: &Task, executor: &Executor| dispatch(config, client, task, executor);
        let handler: Handler<'_> = &handler;
        process_until(client, lane, executor, keeper, handler, max_tasks, &|| restoring(config))?
    };
    // 导入完却删不掉的包（工单 #64）：活照干，但这一轮报错，连着十分钟删不掉就上首页告警
    match crate::ferry_import::pg::undeletable_message(&config.ferry_inbox) {
        Some(message) if collects_inbox => anyhow::bail!("{message}"),
        _ => Ok(processed),
    }
}

/// 定时线程①里「清理已完成任务」隔多久做一次（工单 #72①）。
///
/// 已完成的任务留 7 天供排查（`ei_core::task_queue::KEEP_FINISHED_DAYS`），清理晚十分钟没有任何影响；
/// 原来跟着定时线程每 10 秒清一次，一天八千多次、几乎都删不到东西，白占一条连接来回一趟。与采集端例行清理的间隔取齐
/// （ei-collector 的 `ops::HOUSEKEEPING_INTERVAL_SECONDS`，同为 10 分钟）。保留期口径不变。
pub const PURGE_FINISHED_INTERVAL: Duration = Duration::from_secs(600);

/// 定时线程①跨轮次记着的东西。
#[derive(Default)]
pub struct PeriodicState {
    /// 上一次清理已完成任务成功是哪一轮（那一轮的开始时刻）；还没清过为空——进程启动后的第一轮先清一次（与采集端后台主循环同一口径）
    last_purge: Option<Instant>,
}

/// 定时线程①的一轮（一次性运行用：`run_once`、冒烟）：没有「上一次」，低频的清理也当场做一次。常驻运行走 [`periodic_round`]。
pub fn periodic(config: &MainConfig, client: &mut Client) -> anyhow::Result<usize> {
    periodic_round(config, client, &mut PeriodicState::default(), Instant::now())
}

/// 定时线程①的一轮：漏检冻结（含断流补判）、链路判定与旧心跳清理、摆渡流水心跳行清理、豁免到期补记、配置比对重发、清理已完成任务与到期报表文件。
/// 每项各自开短事务（各模块的 PG 版自己分批），一项失败不挡后面的；恢复数据开始了就不再做剩下的。返回本轮冻结的漏检条数。
/// 有失败的项，全部做完一遍之后合成一个错误返回：看护据此认出「连续出错」并在页面告警（一直没做成却只在日志里，没人会看到）。
///
/// 「清理已完成任务」不是每轮都做（工单 #72①）：启动后第一轮清一次，之后隔 [`PURGE_FINISHED_INTERVAL`] 一次；清理失败的那一轮不算数，
/// 下一轮接着试。`round_started` 是这一轮开始的时刻（单调时钟），只用来判断清理到没到间隔，由调用方给出，测试可以注入。
pub fn periodic_round(config: &MainConfig, client: &mut Client, state: &mut PeriodicState, round_started: Instant) -> anyhow::Result<usize> {
    let now = factory_now();
    let mut frozen = 0;
    // 工单 #77④：「登记了却没放进发件箱」的配置包靠它的暂存文件认出来，所以半截文件要排在配置比对之后清，
    // 并且配置比对本轮失败（比如库暂时连不上）就先不清——否则停机超过一小时后重启，暂存文件会在补发之前被当成垃圾删掉。
    let publish_checked = Cell::new(false);
    type Step<'a> = (&'static str, &'a mut dyn FnMut(&mut Client) -> anyhow::Result<()>);
    let steps: [Step<'_>; 9] = [
        ("冻结漏检", &mut |client| {
            // 冻结之前先把收件箱里新到的包登记上（工单 #64）：登记了的包没导完，它可能装着的班次就不判漏检，免得数据已经到了却先判了漏检；
            // 所以登记不成这一轮就不冻结
            crate::ferry_import::pg::collect_inbox(config, client)?;
            frozen = crate::workbench::pg::freeze_with_rejudge(client, &now)?;
            if frozen > 0 {
                tracing::info!("[定时] 冻结漏检 {frozen} 条");
            }
            Ok(())
        }),
        ("链路判定", &mut |client| crate::workbench::pg::link_duties(client, &now)),
        ("清理摆渡流水心跳行", &mut |client| crate::ferry_import::pg::purge_heartbeat_imports(client, &now).map(|_| ())),
        ("豁免到期", &mut |client| crate::plate_waivers::pg::expire_due_waivers(client, &now).map(|_| ())),
        ("配置比对重发", &mut |client| {
            crate::config_publish::pg::publish_if_changed(config, client, &now, false)?;
            publish_checked.set(true);
            Ok(())
        }),
        ("清理已完成任务", &mut |client| {
            let due = state.last_purge.is_none_or(|last| round_started.saturating_duration_since(last) >= PURGE_FINISHED_INTERVAL);
            if due {
                purge_finished(client)?;
                state.last_purge = Some(round_started);
            }
            Ok(())
        }),
        ("清理发件箱半截文件", &mut |_| {
            if publish_checked.get() {
                ei_core::ferry_package::sweep_partials(&config.config_outbox);
            }
            Ok(())
        }),
        ("清理到期报表文件", &mut |client| crate::report_jobs::pg::purge_expired(config, client).map(|_| ())),
        ("归档清理 API 日志", &mut |client| crate::api_tokens::pg::archive_and_purge_logs(config, client, &chrono::Utc::now()).map(|_| ())),
    ];
    let mut failures = Vec::new();
    for (name, step) in steps {
        if restoring(config) {
            break;
        }
        crate::watchdog::touch(name);
        if let Err(error) = step(client) {
            failures.push(format!("{name}：{error:#}"));
        }
    }
    anyhow::ensure!(failures.is_empty(), "{}", failures.join("；"));
    Ok(frozen)
}

/// 后台进程的启动参数。
#[derive(Clone, Debug)]
pub struct WorkerPlan {
    pub import_workers: usize,
    pub photo_workers: usize,
    pub report_workers: usize,
    pub lease: Duration,
}

impl WorkerPlan {
    /// 按环境变量定执行者数与租期（MAIN_TASK_LEASE_SECONDS，见 worker::queue）。
    pub fn from_env() -> WorkerPlan {
        WorkerPlan { import_workers: import_workers(), photo_workers: photo_workers(), report_workers: report_workers(), lease: Executor::new(&IMPORT_LANE, 0).lease }
    }
}

/// 收拾上次中断留下的暂存照片（已登记的挪回正式位置，没登记的过期暂存删掉），启动时做一次。
fn recover_staged(config: &MainConfig, db: &Db) {
    let round = db.background().and_then(|mut client| crate::ferry_import::pg::recover_staged_photos(config, &mut *client));
    match round {
        Ok((moved, removed)) if moved + removed > 0 => tracing::info!("[启动] 暂存照片：归位 {moved} 张、清掉 {removed} 张"),
        Ok(_) => {}
        Err(error) => tracing::warn!("[启动] 收拾暂存照片失败（下次启动再收拾）：{error:#}"),
    }
}

/// 一次跑完（冒烟与测试用）：收件 → 三条车道各一个执行者处理到空 → 定时工作一轮 → 照片轮换一轮。汇总包不查。
pub fn run_once(config: &MainConfig, db: &Db) -> anyhow::Result<()> {
    if let Some(message) = crate::restore::maintenance_message(config) {
        tracing::info!("[后台] {message}，本轮跳过");
        return Ok(());
    }
    recover_staged(config, db);
    let keeper = LeaseKeeper::new();
    let mut client = db.background()?;
    lane_round(config, &mut client, &IMPORT_LANE, &Executor::new(&IMPORT_LANE, 0), &keeper, true, None)?;
    lane_round(config, &mut client, &PHOTO_LANE, &Executor::new(&PHOTO_LANE, 0), &keeper, false, None)?;
    lane_round(config, &mut client, &REPORT_LANE, &Executor::new(&REPORT_LANE, 0), &keeper, false, None)?;
    periodic(config, &mut client)?;
    crate::photo_rotation::pg::run_if_due(config, &mut client)?;
    Ok(())
}

/// 常驻运行：起续租线程、各车道执行者线程、三个定时线程，直到 `stop` 置位（正式进程从不置位；测试用它收场）。
/// 任一线程（含续租线程）意外退出立刻返回错误、整个进程退出（由进程管理器拉起来，租约到期后中断的任务被重新领取），
/// 不按登记顺序干等前面的线程；运行期间每 30 秒报到一次，页面据此告警（工单 #64，见 watchdog.rs）。
pub fn run(config: &MainConfig, db: &Db, plan: &WorkerPlan, stop: Arc<AtomicBool>) -> anyhow::Result<()> {
    recover_staged(config, db);
    let keeper = LeaseKeeper::new();
    let mut board = Board::new(PROCESS_WORKER);
    let mut handles: Vec<(String, std::thread::JoinHandle<()>)> =
        vec![("续租线程".into(), keeper.spawn_until(db.clone(), plan.lease, stop.clone()))];
    for (lane, count) in [(IMPORT_LANE, plan.import_workers), (PHOTO_LANE, plan.photo_workers), (REPORT_LANE, plan.report_workers)] {
        for index in 0..count {
            let executor = Executor::with_lease(&lane, index, plan.lease);
            let (config, db, keeper, stop, lane) = (config.clone(), db.clone(), keeper.clone(), stop.clone(), lane);
            let collects_inbox = lane.name == IMPORT_LANE.name && index == 0;
            let name = format!("{}车道执行者 {index}", lane.name);
            let pulse = board.thread(&name, interval());
            handles.push((
                name,
                std::thread::spawn(move || {
                    every(&config, &stop, interval(), &pulse, || {
                        let mut client = db.background()?;
                        lane_round(&config, &mut client, &lane, &executor, &keeper, collects_inbox, None).map(|_| ())
                    });
                }),
            ));
        }
    }
    {
        let (config, db, stop, pulse) = (config.clone(), db.clone(), stop.clone(), board.thread("定时线程", periodic_interval()));
        handles.push((
            "定时线程".into(),
            std::thread::spawn(move || {
                let mut state = PeriodicState::default();
                every(&config, &stop, periodic_interval(), &pulse, || {
                    periodic_round(&config, &mut *db.background()?, &mut state, Instant::now()).map(|_| ())
                });
            }),
        ));
    }
    {
        let (config, db, stop, pulse) = (config.clone(), db.clone(), stop.clone(), board.thread("照片轮换线程", periodic_interval()));
        handles.push((
            "照片轮换线程".into(),
            std::thread::spawn(move || {
                every(&config, &stop, periodic_interval(), &pulse, || {
                    crate::photo_rotation::pg::run_if_due(&config, &mut *db.background()?).map(|_| ())
                });
            }),
        ));
    }
    {
        let pause = crate::monthly_package::MONTHLY_CHECK_INTERVAL;
        let (config, db, stop, pulse) = (config.clone(), db.clone(), stop.clone(), board.thread("汇总包线程", pause));
        handles.push((
            "汇总包线程".into(),
            std::thread::spawn(move || {
                every(&config, &stop, pause, &pulse, || {
                    crate::monthly_package::pg::run_monthly_check(&config, &mut *db.background()?)
                });
            }),
        ));
    }
    tracing::info!(
        "主系统后台进程（PostgreSQL）已启动：导入执行者 {} 个、照片执行者 {} 个、报表执行者 {} 个、定时线程、照片轮换线程、汇总包线程",
        plan.import_workers,
        plan.photo_workers,
        plan.report_workers
    );
    supervise(handles, &stop, || {
        // 恢复数据期间库正在被换，不报到
        if crate::restore::maintenance_message(config).is_none() {
            let beat = |board: &Board| db.background().and_then(|mut client| board.beat(&mut client));
            board.beat_if_due(beat);
        }
    })
}

/// 看着这些线程直到收场：每 200 毫秒看一眼，`tick` 顺带做报到。`stop` 没置位就有线程没了 → 立刻报错返回（调用方随之退出整个进程）；
/// `stop` 置位后等全部线程收尾。
pub(crate) fn supervise(handles: Vec<(String, std::thread::JoinHandle<()>)>, stop: &AtomicBool, mut tick: impl FnMut()) -> anyhow::Result<()> {
    while !stop.load(Ordering::Relaxed) {
        if let Some((name, _)) = handles.iter().find(|(_, handle)| handle.is_finished()) {
            // 收场时线程可能先于这里看到 stop，再确认一次
            if !stop.load(Ordering::Relaxed) {
                anyhow::bail!("{name}意外退出，后台进程整个退出、等进程管理器重新拉起");
            }
        }
        tick();
        std::thread::sleep(Duration::from_millis(200));
    }
    for (name, handle) in handles {
        anyhow::ensure!(handle.join().is_ok(), "{name}异常退出");
    }
    Ok(())
}

/// 循环：恢复数据期间整轮跳过；每轮出错或崩溃只记日志与动静、下轮再来；两轮之间睡 `pause`（分段睡，`stop` 置位后很快收场）。
fn every(config: &MainConfig, stop: &AtomicBool, pause: Duration, pulse: &Arc<Pulse>, mut round: impl FnMut() -> anyhow::Result<()>) {
    crate::watchdog::attach(pulse);
    while !stop.load(Ordering::Relaxed) {
        let outcome = if crate::restore::maintenance_message(config).is_none() {
            pulse.doing("一轮例行工作");
            ei_core::fault::guard("例行工作", &mut round)
        } else {
            Ok(())
        };
        // 同样的错误只在头一次打日志，后面靠报到告警，免得每 2 秒刷一条
        if pulse.round_done(&outcome) {
            if let Err(error) = &outcome {
                tracing::warn!("[{}] 本轮失败，下轮重试：{error:#}", pulse.name());
            }
        }
        let mut slept = Duration::ZERO;
        while slept < pause && !stop.load(Ordering::Relaxed) {
            let step = (pause - slept).min(Duration::from_millis(200));
            std::thread::sleep(step);
            slept += step;
        }
    }
}

/// 主系统后台进程入口（PostgreSQL 版）：连库（`pg::Db::connect`，设了迁移账号则先迁移）、核对后台池够用，然后常驻或跑一轮。
pub fn run_worker(config: &MainConfig, pg_config: &crate::pg::PgConfig, once: bool) -> anyhow::Result<()> {
    let plan = WorkerPlan::from_env();
    check_pool(pg_config.background_pool_size as usize, &plan)?;
    let db = Db::connect(pg_config)?;
    if once {
        return run_once(config, &db);
    }
    run(config, &db, &plan, Arc::new(AtomicBool::new(false)))
}

/// 核对后台池够全部执行者、定时线程与续租线程同时各取一个连接；不够就报错说明要调哪个变量。
pub fn check_pool(pool_size: usize, plan: &WorkerPlan) -> anyhow::Result<()> {
    let needed = connections_needed(plan.import_workers, plan.photo_workers, plan.report_workers);
    anyhow::ensure!(
        pool_size >= needed,
        "后台连接池 {pool_size} 个不够：导入执行者 {} 个 + 照片执行者 {} 个 + 报表执行者 {} 个 + 定时、续租与报到 {NON_EXECUTOR_CONNECTIONS} 个 = {needed}，\
         请调大 MAIN_PG_BACKGROUND_POOL 或调小 MAIN_IMPORT_WORKERS / MAIN_PHOTO_WORKERS / MAIN_REPORT_WORKERS",
        plan.import_workers,
        plan.photo_workers,
        plan.report_workers
    );
    Ok(())
}

#[cfg(test)]
mod tests;
