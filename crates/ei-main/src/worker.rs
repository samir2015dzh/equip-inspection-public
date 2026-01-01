//! 主系统后台进程：按车道消费任务队列（主系统，内网）。
//!
//! 在双端架构里的位置：网页进程只做收妥/查看，重活全在这里。车道划分（#16 口径在 Rust 侧的直接落法，见 ei_core::task_queue）：
//!   - 导入车道（独立线程）：收件箱 → 登记导入任务 → 摆渡包导入；手动/变更触发的配置重发；
//!   - 照片车道（独立线程）：照片处理（低优先级），照片再慢也不挡导入；
//!   - 定时线程：漏检冻结（业务规格 第 7 条；含断流恢复后的补判）、摆渡链路中断判定与旧心跳清理（#8 第 4 条）、
//!     配置变化比对重发（#8 第 1 条③④⑤随导入变化）、清理已完成任务、铭牌豁免到期补记（#11 第 6 条）、
//!     照片到期轮换（photo_rotation，每小时一轮）；
//!   - 汇总包线程（#24 起独立）：点检月汇总包（21 日 06:00 后摆渡到齐出封账版、期后调整出修订版，monthly_package.rs）。
//!     出包要过一遍全月判定、写整本工作簿，耗时随设备数增长；单开一个线程，出包再慢也不推迟漏检冻结与断流告警
//!     （#34 第 4 条「定时线程串行做长短两类活」里汇总包这一项）。出包只读段不占写锁（#15），两个线程互不挡。
//!   - 备份车道：独立进程 `run_backup_worker`（#19 二期落地）：定时/立即备份、完整校验、恢复与摆渡包重放、归档清理。
//!     备份类请求登记在备份操作库（不在主库的任务队列里：恢复会把主库换回备份点，见 backup.rs 模块说明）。
//! 每条车道启动时只回收本车道种类的中断任务；每条车道只能有一个执行者（不要多开后台进程）。
//! 恢复期间（restore.rs 立的维护标记在）各车道与定时线程整轮跳过，不取任务、不收件，恢复途中没有人写主库。

use crate::MainConfig;
use crate::config_publish::{TASK_PUBLISH_CONFIG, publish_if_changed};
use crate::ferry_import::{TASK_IMPORT_PACKAGE, collect_inbox, import_package};
use crate::photos::{TASK_PROCESS_PHOTO, process_photo};
use crate::store::open_main;
use ei_core::calendar::factory_now;
use ei_core::task_queue::{Lane, Task, claim_next, mark_failed, recover_interrupted};
use rusqlite::Connection;
use std::time::Duration;

/// 导入车道：摆渡包导入、配置重发。
pub const IMPORT_LANE: Lane = Lane { name: "导入", kinds: &[TASK_IMPORT_PACKAGE, TASK_PUBLISH_CONFIG] };
/// 照片车道：照片处理。
pub const PHOTO_LANE: Lane = Lane { name: "照片", kinds: &[TASK_PROCESS_PHOTO] };
/// 备份车道（独立进程）在队列页上的说明：它的请求不在主库任务队列里，进度在「备份与恢复」页看。
pub const BACKUP_LANE_NOTE: &str = "立即备份、完整校验、恢复（独立进程 main backup-worker；请求登记在备份操作库，进度见「备份与恢复」页）";

fn interval() -> Duration {
    let seconds: f64 = std::env::var("MAIN_WORKER_INTERVAL").ok().and_then(|v| v.parse().ok()).unwrap_or(2.0);
    Duration::from_millis((seconds * 1000.0) as u64)
}

/// 定时线程的间隔（秒，默认 10）：漏检冻结与配置比对不必每 2 秒做一次。
fn periodic_interval() -> Duration {
    let seconds: f64 = std::env::var("MAIN_PERIODIC_SECONDS").ok().and_then(|v| v.parse().ok()).unwrap_or(10.0);
    Duration::from_millis((seconds * 1000.0) as u64)
}

/// 处理一条车道到空，返回处理数（含失败）。处理函数出错记失败（退避重试），不中断后续任务。
pub fn drain_lane(config: &MainConfig, connection: &mut Connection, lane: &Lane) -> anyhow::Result<usize> {
    let mut processed = 0;
    while let Some(task) = claim_next(connection, lane)? {
        processed += 1;
        let outcome = dispatch(config, connection, &task);
        match outcome {
            Ok(()) => {
                // 处理函数没经写事务完成任务时（例如已处理过、直接跳过）在这里补记完成
                connection.execute(
                    "UPDATE task_queue SET state='done', finished_at=COALESCE(finished_at, ?), last_error=NULL WHERE id=? AND state='running'",
                    rusqlite::params![chrono::Utc::now().to_rfc3339(), task.id],
                )?;
            }
            Err(error) => {
                let detail = format!("{error:#}");
                tracing::warn!("[{}车道] 任务 {}（{} {}）第 {} 次失败：{detail}", lane.name, task.id, task.kind, task.subject, task.attempts);
                mark_failed(connection, &task, &detail)?;
            }
        }
    }
    Ok(processed)
}

fn dispatch(config: &MainConfig, connection: &mut Connection, task: &Task) -> anyhow::Result<()> {
    match task.kind.as_str() {
        TASK_IMPORT_PACKAGE => import_package(config, connection, task),
        TASK_PUBLISH_CONFIG => {
            publish_if_changed(config, connection, &factory_now(), task.payload["force"].as_bool().unwrap_or(false))?;
            Ok(())
        }
        TASK_PROCESS_PHOTO => process_photo(config, connection, task),
        other => anyhow::bail!("没有处理「{other}」任务的程序（二期落地）"),
    }
}

/// 定时工作：漏检冻结、配置变化比对重发、清理已完成任务。
pub fn periodic(config: &MainConfig, connection: &mut Connection) -> anyhow::Result<()> {
    let now = factory_now();
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // 三期（#8 第 4 条）：漏检冻结连带断流恢复后的补判留痕；链路中断判定与通知、旧心跳清理（见 workbench.rs）
    let frozen = crate::workbench::freeze_with_rejudge(&transaction, &now)?;
    crate::workbench::link_duties(&transaction, &now)?;
    // 铭牌损毁豁免期到期补记留痕（#11 第 6 条；豁免本身到点即失效，这里只补「到期自动恢复」记录）
    crate::plate_waivers::expire_due_waivers(&transaction, &now)?;
    transaction.commit()?;
    if frozen > 0 {
        tracing::info!("[定时] 冻结漏检 {frozen} 条");
    }
    publish_if_changed(config, connection, &now, false)?;
    ei_core::task_queue::purge_finished(connection)?;
    // 照片到期轮换（业务规格 第 2 条，#20 三期）：每小时最多一轮，在定时线程里做、不占导入车道；失败只记日志、下轮重试
    if let Err(error) = crate::photo_rotation::run_if_due(config, connection) {
        tracing::warn!("[定时] 照片到期轮换本轮失败，下轮重试：{error:#}");
    }
    Ok(())
}

/// 主系统后台进程（见模块说明）。once=true：收件 + 各车道处理到空 + 定时工作一轮后返回（冒烟与测试用）。
pub fn run_worker(config: &MainConfig, once: bool) -> anyhow::Result<()> {
    let mut connection = open_main(config)?;
    if once {
        for lane in [&IMPORT_LANE, &PHOTO_LANE] {
            recover_interrupted(&connection, lane)?;
        }
        collect_inbox(config, &connection)?;
        drain_lane(config, &mut connection, &IMPORT_LANE)?;
        drain_lane(config, &mut connection, &PHOTO_LANE)?;
        periodic(config, &mut connection)?;
        return Ok(());
    }
    drop(connection);
    let mut handles = Vec::new();
    {
        let config = config.clone();
        handles.push(std::thread::spawn(move || lane_loop(&config, &IMPORT_LANE, true)));
    }
    {
        let config = config.clone();
        handles.push(std::thread::spawn(move || lane_loop(&config, &PHOTO_LANE, false)));
    }
    {
        let config = config.clone();
        handles.push(std::thread::spawn(move || -> anyhow::Result<()> {
            let mut connection = open_main(&config)?;
            loop {
                if crate::restore::maintenance_message(&config).is_some() {
                    std::thread::sleep(periodic_interval()); // 正在恢复数据：本轮不做
                    continue;
                }
                if let Err(error) = periodic(&config, &mut connection) {
                    tracing::warn!("[定时] 本轮失败，下轮重试：{error:#}");
                }
                std::thread::sleep(periodic_interval());
            }
        }));
    }
    {
        let config = config.clone();
        handles.push(std::thread::spawn(move || monthly_loop(&config)));
    }
    tracing::info!("主系统后台进程已启动：导入车道、照片车道、定时线程、汇总包线程");
    for handle in handles {
        match handle.join() {
            Ok(Err(error)) => return Err(error),
            Err(_) => anyhow::bail!("后台线程异常退出"),
            Ok(Ok(())) => {}
        }
    }
    Ok(())
}

/// 汇总包线程（#24）：点检月汇总包检查（业务规格 第 7 条：21 日 06:00 后自动出上一点检月汇总包、摆渡到齐才出封账版；
/// 期后调整出修订版）。启动即查一次（停机错过 21 日的开机补出），之后每 MONTHLY_CHECK_INTERVAL 查一次；恢复数据期间整轮跳过。
/// 用自己的库连接：出包只读段在读事务里做（WAL 下不挡写），写库段只占毫秒级写锁（#15）。--once 模式不查（与 Python --until-idle 同）。
fn monthly_loop(config: &MainConfig) -> anyhow::Result<()> {
    let connection = open_main(config)?;
    loop {
        if crate::restore::maintenance_message(config).is_some() {
            std::thread::sleep(periodic_interval()); // 正在恢复数据：本轮不做，恢复完立刻再查
            continue;
        }
        if let Err(error) = crate::monthly_package::run_monthly_check(config, &connection) {
            tracing::warn!("[汇总包] 点检月汇总包检查失败，下轮重试：{error:#}");
        }
        std::thread::sleep(crate::monthly_package::MONTHLY_CHECK_INTERVAL);
    }
}

fn lane_loop(config: &MainConfig, lane: &Lane, collects_inbox: bool) -> anyhow::Result<()> {
    let mut connection = open_main(config)?;
    let recovered = recover_interrupted(&connection, lane)?;
    if recovered > 0 {
        tracing::info!("[{}车道] 放回中断任务 {recovered} 条续跑", lane.name);
    }
    loop {
        if crate::restore::maintenance_message(config).is_some() {
            std::thread::sleep(interval()); // 正在恢复数据：本轮不取任务、不收件（恢复与重放由备份进程做）
            continue;
        }
        let round = (|| -> anyhow::Result<()> {
            if collects_inbox {
                collect_inbox(config, &connection)?;
            }
            drain_lane(config, &mut connection, lane)?;
            Ok(())
        })();
        if let Err(error) = round {
            tracing::warn!("[{}车道] 本轮失败，下轮重试：{error:#}", lane.name);
        }
        std::thread::sleep(interval());
    }
}

/// 备份车道独立进程（#16 设计口径、#19 落地）：备份、校验、恢复这类重活不与导入/照片处理共用进程或线程。
/// 启动时把上次中断留下的「执行中」记为失败、清掉半截目录与维护标记；之后每轮：报心跳 → 执行页面请求 →
/// 核对清单与备份目录 → 清理过期归档包 → 定时备份是否到点。once=true 跑一轮后返回（测试与命令行用）。
pub fn run_backup_worker(config: &MainConfig, once: bool) -> anyhow::Result<()> {
    crate::backup::recover_interrupted(config)?;
    tracing::info!("备份车道独立进程已启动");
    loop {
        if let Err(error) = crate::backup::run_backup_duties(config) {
            tracing::warn!("[备份车道] 本轮失败，下轮重试：{error:#}");
            if once {
                return Err(error);
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(interval());
    }
}

/// 主系统任务队列的 PostgreSQL 版（#42）：多个执行者同时领取不领重、执行者租约与到期回收。
pub mod queue;
pub mod pg;
