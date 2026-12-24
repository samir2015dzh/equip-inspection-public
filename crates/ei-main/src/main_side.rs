//! 备份进程要调的主系统后台侧动作的正式实现（工单 #43 接线切换）：把 `backup::pg::MainSide` 接到各模块的 PostgreSQL 版上，
//! 供 `main backup-worker`（备份车道独立进程）与 `main backup` 命令行使用。
//!
//! 在双端架构里的位置：只在主系统（内网）备份进程与备份命令行里用。备份、校验、恢复的编排在 `backup::pg`、`restore::pg`（#44），
//! 这里只负责它们要的四件事，每件都不在备份车道自己的事务里：
//!   - 通知：一个短写事务写主系统通知（store::pg::notify，按去重键只发一次）；给了处置说明就直接记为已处理。写不进只记日志。
//!   - 写回后：整库写回后，备份点里停在「执行中」的任务放回待处理（条件更新），写「恢复数据」审计（业务规格 第 2 条留痕）。
//!   - 重放归档包：把归档时刻不早于基准的已导入摆渡包复制到重放暂存区、登记导入任务（同名重放任务已开着就不重复登记），
//!     再由导入车道的一个执行者处理到空（worker::pg::lane_round，与正式导入同一入口、同一套设备锁与条件更新），按条计数。
//!     恢复期间维护标记在，常驻后台各车道整轮跳过，所以这里亲自处理导入车道；不收件箱新包，免得把恢复后新到的包算进重放计数。
//!   - 下发配置：配置包有变化才发（config_publish::pg::publish_if_changed，强制比对一次）。
//! 调用约定：同步驱动，只在普通线程里用；每件事现连现用，用完即放（备份进程长期空闲，不占连接）。

use crate::MainConfig;
use crate::pg::{PgConfig, write_tx};
use crate::watchdog::{Board, PROCESS_BACKUP};
use crate::restore::{ARCHIVE_DIR, REPLAY_DIR, ReplayCounts, archived_packages};
use crate::worker::queue::{Executor, LeaseKeeper, enqueue_unique};
use postgres::Client;

/// 主系统后台侧动作（PostgreSQL 版）。
pub struct PgMainSide<'a> {
    /// 主系统配置
    pub config: &'a MainConfig,
    /// 数据库连接参数（用应用账号）
    pub pg: &'a PgConfig,
}

impl PgMainSide<'_> {
    /// 应用账号的一条后台口径连接（等锁上限同后台池）。
    fn client(&self, purpose: &str) -> anyhow::Result<Client> {
        connect_app(self.pg, purpose)
    }
}

/// 用应用账号连一条后台口径的连接（命令行、备份进程用；不建池）。
pub fn connect_app(pg: &PgConfig, purpose: &str) -> anyhow::Result<Client> {
    use anyhow::Context;
    let mut config = pg.app.clone();
    let mut settings = pg.background.clone();
    settings.application_name = format!("equip-main-{purpose}");
    crate::pg::apply_session(&mut config, &settings);
    config.connect(postgres::NoTls).with_context(|| format!("连 PostgreSQL（{purpose}）"))
}

impl crate::backup::pg::MainSide for PgMainSide<'_> {
    fn notify(&self, kind: &str, title: &str, detail: &str, dedupe_key: &str, handled_note: Option<&str>) {
        let outcome = self.client("notify").and_then(|mut client| {
            write_tx(&mut client, "备份通知", |tx| {
                crate::store::pg::notify(tx, kind, title, detail, None, None, Some(dedupe_key))?;
                if let Some(note) = handled_note {
                    tx.execute(
                        "UPDATE notifications SET handled_by='系统', handled_at=$1, handle_note=$2 WHERE dedupe_key=$3 AND handled_at IS NULL",
                        &[&crate::store::now_text(), &note, &dedupe_key],
                    )?;
                }
                Ok(())
            })
        });
        if let Err(error) = outcome {
            tracing::warn!("[备份] 通知写不进主库：{error:#}");
        }
    }

    fn after_database_restored(&self, actor: &str, audit_detail: &str) -> anyhow::Result<()> {
        let mut client = self.client("after-restore")?;
        write_tx(&mut client, "恢复后放回任务并留痕", |tx| {
            // 备份点里停在「执行中」的任务：领它的执行者早已不在，放回待处理、立刻可领（条件更新，只动执行中的）
            tx.execute(
                "UPDATE task_queue SET state='pending', available_at=ei_utc_text(now()), claimed_by=NULL, lease_until=NULL WHERE state='running'",
                &[],
            )?;
            crate::store::pg::audit(tx, actor, "恢复数据", audit_detail)?;
            Ok(())
        })
    }

    fn replay_archived(&self, since_epoch: f64) -> anyhow::Result<ReplayCounts> {
        let config = self.config;
        let mut client = self.client("replay")?;
        let first_new_row: i64 = client.query_one("SELECT COALESCE(MAX(id),0)::BIGINT FROM ferry_records", &[])?.get(0);
        let first_new_import: i64 = client.query_one("SELECT COALESCE(MAX(id),0)::BIGINT FROM ferry_imports", &[])?.get(0);
        let staging = config.data_dir.join(REPLAY_DIR);
        std::fs::create_dir_all(&staging)?;
        let mut counts = ReplayCounts::default();
        for (name, _) in archived_packages(config, Some(since_epoch)) {
            // 先复制到暂存区（事务外的文件动作），再登记任务
            std::fs::copy(config.data_dir.join(ARCHIVE_DIR).join(&name), staging.join(&name))?;
            let subject = format!("重放:{name}");
            let payload = serde_json::json!({"filename": name, "source": crate::ferry_import::SOURCE_REPLAY});
            write_tx(&mut client, "登记重放任务", |tx| {
                enqueue_unique(tx, crate::ferry_import::TASK_IMPORT_PACKAGE, &payload, ei_core::task_queue::PRIORITY_HIGH, &subject)?;
                Ok(())
            })?;
            counts.candidates += 1;
        }
        let lane = crate::worker::IMPORT_LANE;
        let executor = Executor::new(&lane, 0);
        crate::worker::pg::lane_round(config, &mut client, &lane, &executor, &LeaseKeeper::new(), false, None)?;
        for row in client.query("SELECT result, COUNT(*)::BIGINT FROM ferry_records WHERE id>$1 GROUP BY result", &[&first_new_row])? {
            let (result, number): (String, i64) = (row.get(0), row.get(1));
            let number = number as usize;
            match result.as_str() {
                "入账" => counts.imported += number,
                "重复" => counts.duplicate += number,
                "拦截" => counts.held += number,
                _ => counts.rejected += number,
            }
        }
        // 整包读不开（格式、完整性、口令不过）的包没有逐条结果：包级拒收各记 1 条（同 SQLite 版）
        let package_rejects: i64 = client
            .query_one(
                "SELECT COUNT(*)::BIGINT FROM ferry_imports WHERE id>$1 AND result='拒收' AND filename NOT IN (SELECT filename FROM ferry_records WHERE id>$2)",
                &[&first_new_import, &first_new_row],
            )?
            .get(0);
        counts.rejected += package_rejects as usize;
        Ok(counts)
    }

    fn publish_collector_config(&self) -> anyhow::Result<()> {
        let mut client = self.client("publish-config")?;
        crate::config_publish::pg::publish_if_changed(self.config, &mut client, &ei_core::calendar::factory_now(), true)?;
        Ok(())
    }
}

/// 备份车道独立进程（PostgreSQL 版，`main backup-worker`）：启动时回收上次中断留下的「执行中」，之后每轮报心跳 → 执行页面请求 →
/// 核对清单与备份目录 → 清理过期归档包 → 定时备份是否到点（编排在 backup::pg::PgBackup）。once=true 跑一轮后返回（冒烟与测试用）。
pub fn run_backup_worker(config: &MainConfig, pg: &PgConfig, once: bool) -> anyhow::Result<()> {
    let side = PgMainSide { config, pg };
    let backup = crate::backup::pg::PgBackup { config, pg, side: &side };
    backup.recover_interrupted()?;
    tracing::info!("备份车道独立进程已启动（PostgreSQL）");
    // 点检数据满保留期的到期清理（#36）：要用迁移账号删留痕表，放在本来就持有迁移账号的备份进程里，单独一个线程
    if once {
        return backup.run_backup_duties();
    }
    // 备份一轮可能要几个小时，报到（工单 #64）放在主线程、备份放在自己的线程里；两条线程任一条没了，整个进程退出等进程管理器拉起
    let mut board = Board::new(PROCESS_BACKUP);
    let mut handles = Vec::new();
    if let Some(handle) = crate::retention::pg::spawn_in_backup_worker(config, pg) {
        handles.push(("到期清理线程".to_string(), handle));
    }
    let pulse = board.thread("备份线程", worker_interval());
    let (duty_config, duty_pg, duty_pulse) = (config.clone(), pg.clone(), pulse);
    handles.push((
        "备份线程".to_string(),
        std::thread::spawn(move || {
            let side = PgMainSide { config: &duty_config, pg: &duty_pg };
            let backup = crate::backup::pg::PgBackup { config: &duty_config, pg: &duty_pg, side: &side };
            loop {
                duty_pulse.doing("一轮备份职责");
                let outcome = ei_core::fault::guard("备份", || backup.run_backup_duties());
                if duty_pulse.round_done(&outcome) {
                    if let Err(error) = &outcome {
                        tracing::warn!("[备份车道] 本轮失败，下轮重试：{error:#}");
                    }
                }
                std::thread::sleep(worker_interval());
            }
        }),
    ));
    let never = std::sync::atomic::AtomicBool::new(false);
    crate::worker::pg::supervise(handles, &never, || {
        if crate::restore::maintenance_message(config).is_none() {
            board.beat_if_due(|board| {
                let mut client = side.client("beat")?;
                // 看磁盘与备份情况失败（如操作库打不开）不耽误报到
                match crate::backup::watch(config, &ei_core::calendar::factory_now()) {
                    Ok(watch) => board.beat_with(&mut client, &watch),
                    Err(error) => {
                        tracing::warn!("[看护] 磁盘与备份情况没看成：{error:#}");
                        board.beat(&mut client)
                    }
                }
            });
        }
    })
}

/// 备份进程每轮间隔：与后台同一个变量 MAIN_WORKER_INTERVAL（秒，默认 2）。
fn worker_interval() -> std::time::Duration {
    let seconds: f64 = std::env::var("MAIN_WORKER_INTERVAL").ok().and_then(|v| v.parse().ok()).unwrap_or(2.0);
    std::time::Duration::from_millis((seconds * 1000.0) as u64)
}
