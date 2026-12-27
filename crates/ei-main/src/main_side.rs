//! 备份进程要调的主系统后台侧动作的正式实现（工单 #43 接线切换）：把 `backup::pg::MainSide` 接到各模块的 PostgreSQL 版上，
//! 供 `main backup-worker`（备份车道独立进程）与 `main backup` 命令行使用。
//!
//! 在双端架构里的位置：只在主系统（内网）备份进程与备份命令行里用。备份、校验、恢复的编排在 `backup::pg`、`restore::pg`（#44），
//! 这里只负责它们要的四件事，每件都不在备份车道自己的事务里：
//!   - 通知：一个短写事务写主系统通知（store::pg::notify，按去重键只发一次）；给了处置说明就直接记为已处理。写不进只记日志。
//!   - 写回后：整库写回后，备份点里停在「执行中」的任务放回待处理（条件更新），写「恢复数据」审计（业务规格 第 2 条留痕）。
//!   - 重放归档包：把归档时刻不早于基准的已导入摆渡包挂进重放暂存区、登记导入任务（同名重放任务已开着就不重复登记），
//!     再由导入车道的一个执行者处理到空（worker::pg::dispatch，与正式导入同一个处理函数、同一套设备锁与条件更新），按条计数。
//!     恢复期间维护标记在，常驻后台各车道都停着，所以这里亲自处理导入车道；不收件箱新包，免得把恢复后新到的包算进重放计数。
//!   - 下发配置：配置包有变化才发（config_publish::pg::publish_if_changed，强制比对一次）。
//! 调用约定：同步驱动，只在普通线程里用；每件事现连现用，用完即放（备份进程长期空闲，不占连接）。

use crate::MainConfig;
use crate::backup::duties::DutyState;
use crate::backup::exclusive;
use crate::backup::pg::PgBackup;
use crate::pg::{PgConfig, write_tx};
use crate::watchdog::{Board, PROCESS_BACKUP};
use crate::restore::{ARCHIVE_DIR, REPLAY_DIR, ReplayCounts, archived_packages};
use crate::worker::queue::{Executor, LeaseKeeper, Task, enqueue_unique, process_available};
use anyhow::Context;
use postgres::Client;
use std::path::Path;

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
    let mut config = pg.app.clone();
    let mut settings = pg.background.clone();
    settings.application_name = format!("equip-main-{purpose}");
    crate::pg::apply_session(&mut config, &settings);
    config.connect(postgres::NoTls).with_context(|| format!("连 PostgreSQL（{purpose}）"))
}

/// 把一个归档包放进重放暂存区。暂存区里已有同名包就不动：后台可能正在读它。
///
/// 用硬链接（同一个文件多挂一个名字），不复制内容：归档里可能有两周的包，整份再抄一遍既慢，又可能把数据盘写满。
/// 导入完删掉的只是暂存区里的名字，归档里的那份还在；归档那边恰好到期清掉了，暂存区这份也还读得到。
/// 盘上的文件系统不支持硬链接时才退回复制（先写临时名再改名，读的人不会看到半截）。
fn stage_for_replay(archived: &Path, staged: &Path) -> std::io::Result<()> {
    if staged.exists() || std::fs::hard_link(archived, staged).is_ok() {
        return Ok(());
    }
    let mut temporary = staged.as_os_str().to_owned();
    temporary.push(".part");
    std::fs::copy(archived, &temporary)?;
    std::fs::rename(&temporary, staged)
}

/// 把归档时刻不早于基准的包放进重放暂存区并各登记一个导入任务，返回包数。每个包一个短写事务，同名重放任务已开着就不重复登记。
fn enqueue_archived(config: &MainConfig, client: &mut Client, since_epoch: f64) -> anyhow::Result<usize> {
    let staging = config.data_dir.join(REPLAY_DIR);
    std::fs::create_dir_all(&staging)?;
    let packages = archived_packages(config, Some(since_epoch));
    for (name, _) in &packages {
        stage_for_replay(&config.data_dir.join(ARCHIVE_DIR).join(name), &staging.join(name))
            .with_context(|| format!("把归档包 {name} 放进重放暂存区 {}", staging.display()))?;
        let payload = serde_json::json!({"filename": name, "source": crate::ferry_import::SOURCE_REPLAY});
        write_tx(client, "登记重放任务", |tx| {
            enqueue_unique(tx, crate::ferry_import::TASK_IMPORT_PACKAGE, &payload, ei_core::task_queue::PRIORITY_HIGH, &format!("重放:{name}"))?;
            Ok(())
        })?;
    }
    Ok(packages.len())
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

    fn enqueue_replay(&self, since_epoch: f64, actor: &str) -> anyhow::Result<usize> {
        let mut client = self.client("replay")?;
        let packages = enqueue_archived(self.config, &mut client, since_epoch)?;
        write_tx(&mut client, "重放留痕", |tx| {
            crate::store::pg::audit(tx, actor, "重放归档包", &format!("共 {packages} 个包（起始时刻 Unix 秒 {since_epoch:.0}）"))?;
            Ok(())
        })?;
        Ok(packages)
    }

    fn replay_archived(&self, since_epoch: f64) -> anyhow::Result<ReplayCounts> {
        let config = self.config;
        let mut client = self.client("replay")?;
        let first_new_row: i64 = client.query_one("SELECT COALESCE(MAX(id),0)::BIGINT FROM ferry_records", &[])?.get(0);
        let first_new_import: i64 = client.query_one("SELECT COALESCE(MAX(id),0)::BIGINT FROM ferry_imports", &[])?.get(0);
        let mut counts = ReplayCounts { candidates: enqueue_archived(config, &mut client, since_epoch)?, ..ReplayCounts::default() };
        let lane = crate::worker::IMPORT_LANE;
        let executor = Executor::new(&lane, 0);
        // 不经 lane_round：那是常驻后台的一轮，看到维护标记就停手，而此刻的维护标记正是本次恢复自己立的
        let handler = |client: &mut Client, task: &Task, executor: &Executor| crate::worker::pg::dispatch(config, client, task, executor);
        process_available(&mut client, &lane, &executor, &LeaseKeeper::new(), &handler, None)?;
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
        // 整包读不开（格式、完整性、口令不过）的包没有逐条结果：包级拒收各记 1 条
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

/// 备份线程的一轮：拿到独占才做，做完就放。命令行正在备份、恢复时让这一轮过去，只报心跳——页面请求和到点的备份都还记着，下轮接着做。
/// 「中断留下的执行中」每次拿到独占都先处置：不光本进程启动时有，被掐断的恢复命令也会留下，不处置维护标记就一直挂着。
fn backup_round(backup: &PgBackup<'_>, state: &mut DutyState, starting: &mut bool) -> anyhow::Result<()> {
    let Some(_exclusive) = exclusive::try_take(&backup.config.data_dir)? else {
        return Ok(crate::backup::heartbeat(&crate::backup::open_ops(backup.config)?)?);
    };
    if *starting {
        backup.recover_interrupted()?;
        *starting = false; // 没做成就下一轮再做，不能带着没摆正的维护标记往下跑
    } else {
        backup.settle_interrupted()?;
    }
    backup.duty_round(state)
}

/// 备份车道独立进程（PostgreSQL 版，`main backup-worker`）：启动时回收上次中断留下的「执行中」，之后每轮做什么见 `backup::duties`。
/// once=true 跑一轮后返回（冒烟与测试用）。
pub fn run_backup_worker(config: &MainConfig, pg: &PgConfig, once: bool) -> anyhow::Result<()> {
    let side = PgMainSide { config, pg };
    tracing::info!("备份车道独立进程已启动（PostgreSQL）");
    if once {
        return backup_round(&PgBackup { config, pg, side: &side }, &mut DutyState::default(), &mut true);
    }
    // 备份一轮可能要几个小时，报到（工单 #64）放在主线程、备份放在自己的线程里；两条线程任一条没了，整个进程退出等进程管理器拉起
    let mut board = Board::new(PROCESS_BACKUP);
    let mut handles = Vec::new();
    // 点检数据满保留期的到期清理（#36）：要用迁移账号删留痕表，放在本来就持有迁移账号的备份进程里，单独一个线程
    match crate::retention::pg::spawn_in_backup_worker(config, pg, &mut board) {
        Ok(handle) => handles.push(("到期清理线程".to_string(), handle)),
        Err(error) => {
            tracing::error!("[到期清理] 清理线程没有启动：{error:#}");
            board.standing_problem(format!("「到期清理线程」没有启动，满保留期的数据不会清：{error:#}"));
        }
    }
    let pulse = board.thread("备份线程", worker_interval());
    let (duty_config, duty_pg, duty_pulse) = (config.clone(), pg.clone(), pulse);
    handles.push((
        "备份线程".to_string(),
        std::thread::spawn(move || {
            let side = PgMainSide { config: &duty_config, pg: &duty_pg };
            let backup = PgBackup { config: &duty_config, pg: &duty_pg, side: &side };
            let (mut state, mut starting) = (DutyState::default(), true);
            crate::watchdog::attach(&duty_pulse);
            loop {
                duty_pulse.doing("一轮备份职责");
                let outcome = ei_core::fault::guard("备份", || backup_round(&backup, &mut state, &mut starting));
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
