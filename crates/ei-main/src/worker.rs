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
//!   - 备份车道：独立进程 `main_side::run_backup_worker`（#19 二期落地）：定时/立即备份、完整校验、恢复与摆渡包重放、归档清理。
//!     备份类请求登记在备份操作库（不在主库的任务队列里：恢复会把主库换回备份点，见 backup.rs 模块说明）。
//! 每条车道启动时只回收本车道种类的中断任务；每条车道只能有一个执行者（不要多开后台进程）。
//! 恢复期间（restore.rs 立的维护标记在）各车道与定时线程整轮跳过，不取任务、不收件，恢复途中没有人写主库。
//!
//! 进程入口与各线程在 `pg.rs`（`worker::pg::run_worker`，任务队列在 `queue.rs`）。本文件留车道定义与轮询间隔。

use crate::config_publish::TASK_PUBLISH_CONFIG;
use crate::ferry_import::TASK_IMPORT_PACKAGE;
use crate::photos::TASK_PROCESS_PHOTO;
use ei_core::task_queue::Lane;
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

/// 主系统任务队列的 PostgreSQL 版（#42）：多个执行者同时领取不领重、执行者租约与到期回收。
pub mod queue;
pub mod pg;
