//! 备份进程每轮做什么：执行页面请求、核对清单、清过期归档包、抄新归档包、到点就备份。
//!
//! 在双端架构里的位置：常驻的 `main backup-worker` 每两秒调一轮（main_side.rs），调之前已拿到独占（`exclusive.rs`）。
//!
//! 哪些事每轮做、哪些隔一会儿做：
//!   - 每轮：看有没有页面请求、到没到备份时刻——都是查一下操作库，人点了「立即备份」几秒内就要动起来；
//!     看归档目录有没有新包——只看目录的修改时间，有变化才列目录去抄，所以仍是随到随抄；
//!   - 每分钟（[`HOUSEKEEPING_INTERVAL`]）：核对备份目录与清单（每个备份点都要读签名文件）、清过期归档包（上万个文件逐个看时刻）。
//!     这些晚一分钟没有影响，每两秒做一遍却会让备份盘一直转。

use super::pg::{PgBackup, RefusedSnapshots};
use super::*;
use std::time::{Instant, SystemTime};

/// 核对清单、清过期归档包隔多久做一次。
const HOUSEKEEPING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// 备份进程跨轮记着的东西；进程重启从头来过，不影响结果，只是第一轮全做一遍。
#[derive(Default)]
pub struct DutyState {
    /// 上一次核对清单、清归档的时刻
    housekept: Option<Instant>,
    /// 上一次抄归档包时归档目录的修改时间；没变就说明没有新包
    archive_seen: Option<SystemTime>,
    /// 签名不认、没登记的备份点：同一个原因只打一次日志
    refused: RefusedSnapshots,
}

impl DutyState {
    /// 到没到核对清单、清归档的时候；到了就记下这次。
    fn housekeeping_due(&mut self) -> bool {
        let due = self.housekept.is_none_or(|last| last.elapsed() >= HOUSEKEEPING_INTERVAL);
        if due {
            self.housekept = Some(Instant::now());
        }
        due
    }
}

/// 自动补备份没做成时多久再试（秒）。
const AUTO_FILL_RETRY_SECONDS: f64 = 3600.0;

/// 要不要不等定时、马上补一份（#66 ③）：定时备份开着，清单里有「不能恢复」或校验不通过的、却一份能恢复的都没有（升级换了签名方式后就是这样）。
/// 全新安装、还没备过的不算——首次备份照定时来，页面顶部会提示。要补就先记下时刻，没做成隔一小时再试。
fn auto_fill_due(ops: &Connection, settings: &BackupSettings) -> anyhow::Result<bool> {
    let (usable, unusable): (i64, i64) = ops.query_row(
        "SELECT COALESCE(SUM(state=?1 AND COALESCE(verify_state,'')!=?3),0), COALESCE(SUM(state=?2 OR (state=?1 AND verify_state=?3)),0) FROM backup_runs",
        params![RUN_OK, RUN_UNUSABLE, VERIFY_FAILED],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !settings.enabled || usable > 0 || unusable == 0 {
        return Ok(false);
    }
    let last = get_state(ops, STATE_LAST_AUTO_FILL)?.and_then(|text| text.parse::<f64>().ok());
    let now = epoch_now();
    if last.is_some_and(|last| now - last < AUTO_FILL_RETRY_SECONDS) {
        return Ok(false);
    }
    set_state(ops, STATE_LAST_AUTO_FILL, &now.to_string())?;
    Ok(true)
}

impl PgBackup<'_> {
    /// 单独跑一轮（`--once`、冒烟与测试用）：没有「上一轮」，该做的都做一遍。
    pub fn run_backup_duties(&self) -> anyhow::Result<()> {
        self.duty_round(&mut DutyState::default())
    }

    /// 备份进程的一轮：有页面请求就只做请求，否则例行核对与清理 → 抄新归档包 → 该备份就备份。
    pub fn duty_round(&self, state: &mut DutyState) -> anyhow::Result<()> {
        let ops = open_ops(self.config)?;
        heartbeat(&ops)?;
        if self.run_pending_request()? {
            return Ok(());
        }
        let settings = load_settings(&ops, self.config)?;
        let housekeeping = state.housekeeping_due();
        if housekeeping {
            self.sync_catalog_noting(Some(&settings.backup_dir), &mut state.refused)?;
            crate::restore::purge_expired_archives(self.config, settings.archive_retention_days)?;
        }
        let disk_ready = disk::problem(&ops, &settings.backup_dir)?.is_none();
        if disk_ready {
            self.mirror_new_archives(&settings, state, housekeeping);
        }
        if auto_fill_due(&ops, &settings)? {
            tracing::warn!("[备份] 清单里的备份都不能恢复了（换过签名方式或密钥），现在补做一份");
        } else if !scheduled_backup_due(&ops, &settings, disk_ready)? {
            return Ok(());
        }
        self.create_backup(TRIGGER_SCHEDULED, SYSTEM_ACTOR, true, &[])?;
        Ok(())
    }

    /// 归档目录有变化（或每分钟兜底一次）就把新包抄到备份目录。先记目录时刻再抄：抄的当口又来了新包，下一轮看得出来。
    /// 抄失败（如备份盘满）只记日志、等下一分钟再试：不耽误定时备份，盘的问题由页面顶部的余量告警提醒。
    fn mirror_new_archives(&self, settings: &BackupSettings, state: &mut DutyState, housekeeping: bool) {
        let modified = std::fs::metadata(self.config.data_dir.join(crate::restore::ARCHIVE_DIR)).and_then(|m| m.modified()).ok();
        if !housekeeping && modified == state.archive_seen {
            return;
        }
        state.archive_seen = modified;
        if let Err(error) = crate::restore::mirror_archives(self.config, &settings.backup_dir, settings.archive_retention_days) {
            tracing::warn!("[备份] 归档包没抄到备份目录，稍后再试：{error:#}");
        }
    }
}

/// 该不该现在做定时备份：到点了，或者上次到点时备份盘没挂上、欠着一份而现在盘好了。要做就先把这个时刻记成处理过。
/// 到点而盘没挂上时也返回 true：`create_backup` 不会往里写，但会记一条失败、发一条通知；同时记下欠着一份，盘一挂好就补，不让这一天空着。
fn scheduled_backup_due(ops: &Connection, settings: &BackupSettings, disk_ready: bool) -> anyhow::Result<bool> {
    let owed = settings.enabled && disk_ready && get_state(ops, STATE_OWED_BACKUP)?.as_deref() == Some("1");
    let slot = due_slot(ops, settings, &factory_now())?;
    if let Some(slot) = &slot {
        set_state(ops, STATE_LAST_SLOT, &moment_text(slot))?;
    }
    if slot.is_none() && !owed {
        return Ok(false);
    }
    set_state(ops, STATE_OWED_BACKUP, if disk_ready { "0" } else { "1" })?;
    Ok(true)
}
