//! 后台看护（工单 #64，梳理清单第 6 条）：后台线程崩了、卡了、整个进程没起来，都要有人知道。
//!
//! 三道：
//!   1. **单个任务崩溃不带倒线程**：处理函数包在 `ei_core::fault::guard` 里，崩溃按失败记（worker::queue）；
//!   2. **线程意外退出就整个进程退出**：主线程轮流看每条线程还在不在（worker::pg::run、main_side::run_backup_worker），
//!      少了一条就带错误退出，由进程管理器（compose 的 restart）拉起来，不会「进程在、活没人干」；
//!   3. **报到**：每条线程在内存里记最近一次有动静的时刻与连续出错的起点（[`Pulse`]），进程每 [`BEAT_SECONDS`] 秒把汇总写进
//!      `background_processes` 一行。网页顶部按它告警（[`alarms`]）：进程多久没报到、哪条线程卡住、哪条连续出错、有多少任务失败待处理。
//!
//! 备份进程报到时另外捎上磁盘余量与备份情况（工单 #66 ①，`backup::watch`），首页与页面顶部由 [`backup_watch`] 读出来。
//!
//! 写库负担：一个进程 30 秒一条单行更新，不随线程数、任务数增加；线程自己的记录只在内存里，不碰库、不占写锁。

use crate::backup::BackupWatch;
use crate::pg::write_tx;
use postgres::{Client, GenericClient};
use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 主系统后台进程（main worker）的报到名。
pub const PROCESS_WORKER: &str = "主系统后台进程（main worker）";
/// 备份进程（main backup-worker）的报到名。
pub const PROCESS_BACKUP: &str = "备份进程（main backup-worker）";
/// 多久报到一次（秒）。
pub const BEAT_SECONDS: u64 = 30;
/// 多久没报到算停了（秒）：连着漏报四次以上，避开重启、短暂连不上库。
const SILENT_SECONDS: f64 = 150.0;
/// 线程多久没动静算卡住：最大的包、最慢的报表也用不了这么久。
pub const STUCK_AFTER: Duration = Duration::from_secs(30 * 60);
/// 连续出错多久才告警：短暂故障会自己好，不打扰人。
const ERROR_ALARM_AFTER: Duration = Duration::from_secs(10 * 60);
/// 任务自动重试了多久还没成才告警（分钟）。
const RETRYING_ALARM_MINUTES: i32 = 10;

struct PulseState {
    last: Instant,
    doing: String,
    error: Option<(Instant, String)>,
}

/// 一条线程的动静。线程自己更新，报到时汇总。
pub struct Pulse {
    name: String,
    stuck_after: Duration,
    state: Mutex<PulseState>,
}

impl Pulse {
    /// `pause` 是这条线程两轮之间睡多久：睡着不算卡住。
    pub fn new(name: &str, pause: Duration) -> Arc<Pulse> {
        Arc::new(Pulse {
            name: name.to_string(),
            stuck_after: STUCK_AFTER + pause,
            state: Mutex::new(PulseState { last: Instant::now(), doing: "启动".into(), error: None }),
        })
    }

    /// 线程名。
    pub fn name(&self) -> &str {
        &self.name
    }

    fn with(&self, change: impl FnOnce(&mut PulseState)) {
        // 持锁期间只改几个字段，不会崩；真被别处崩溃弄坏了也照用里面的值
        change(&mut self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    }

    /// 开始做一件事（一轮、一个任务）。
    pub fn doing(&self, what: &str) {
        self.with(|state| {
            state.last = Instant::now();
            state.doing = what.to_string();
        });
    }

    /// 一轮做完：成了清掉出错记录，没成记下从什么时候开始连续出错。返回这个错误是不是新的（同样的错误不必每轮打一条日志）。
    pub fn round_done(&self, outcome: &anyhow::Result<()>) -> bool {
        let mut fresh = false;
        self.with(|state| {
            state.last = Instant::now();
            state.doing = "等下一轮".into();
            match outcome {
                Ok(()) => state.error = None,
                Err(error) => {
                    let text = format!("{error:#}");
                    fresh = state.error.as_ref().is_none_or(|(_, earlier)| *earlier != text);
                    let since = state.error.as_ref().map_or_else(Instant::now, |(since, _)| *since);
                    state.error = Some((since, text));
                }
            }
        });
        fresh
    }

    fn problem(&self, now: Instant) -> Option<String> {
        let mut found = None;
        self.with(|state| {
            let quiet = now.saturating_duration_since(state.last);
            if quiet >= self.stuck_after {
                found = Some(format!("「{}」已 {} 分钟没有动静（正在做：{}）", self.name, quiet.as_secs() / 60, state.doing));
            } else if let Some((since, text)) = &state.error {
                let lasting = now.saturating_duration_since(*since);
                if lasting >= ERROR_ALARM_AFTER {
                    let text: String = text.chars().take(200).collect();
                    found = Some(format!("「{}」连续出错 {} 分钟：{text}", self.name, lasting.as_secs() / 60));
                }
            }
        });
        found
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Pulse>>> = const { RefCell::new(None) };
}

/// 把本线程的动静记到 `pulse`（线程开头调一次）。
pub fn attach(pulse: &Arc<Pulse>) {
    CURRENT.with(|current| *current.borrow_mut() = Some(pulse.clone()));
}

/// 本线程又做起一件事（任务循环里每件调一次）；没有 [`attach`] 过的线程（测试、一次性命令）什么都不做。
pub fn touch(what: &str) {
    CURRENT.with(|current| {
        if let Some(pulse) = current.borrow().as_ref() {
            pulse.doing(what);
        }
    });
}

/// 本线程记动静的地方；分出去的帮手线程先拿到它再 [`attach`]，帮手干活也算本线程的动静。
pub fn current() -> Option<Arc<Pulse>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// 一个进程的全部线程动静 + 报到。
pub struct Board {
    process: &'static str,
    pulses: Vec<Arc<Pulse>>,
    /// 起进程时就查出、不改配置不会好的毛病（如某条线程因配置不对没启动），每次报到都带上
    standing: Vec<String>,
    last_beat: Option<Instant>,
    started: bool,
}

impl Board {
    /// 新建一块看板；`process` 用 [`PROCESS_WORKER`] / [`PROCESS_BACKUP`]。
    pub fn new(process: &'static str) -> Board {
        Board { process, pulses: Vec::new(), standing: Vec::new(), last_beat: None, started: false }
    }

    /// 登记一条线程，返回它的动静记录。
    pub fn thread(&mut self, name: &str, pause: Duration) -> Arc<Pulse> {
        let pulse = Pulse::new(name, pause);
        self.pulses.push(pulse.clone());
        pulse
    }

    /// 记一条不改配置不会好的毛病。
    pub fn standing_problem(&mut self, text: String) {
        self.standing.push(text);
    }

    /// 此刻查出的毛病。
    pub fn problems(&self) -> Vec<String> {
        let now = Instant::now();
        self.standing.iter().cloned().chain(self.pulses.iter().filter_map(|pulse| pulse.problem(now))).collect()
    }

    /// 到点就报到一次；没到点什么都不做。连不上库只记日志，下次再报。
    pub fn beat_if_due(&mut self, beat: impl FnOnce(&Board) -> anyhow::Result<()>) {
        if self.last_beat.is_some_and(|at| at.elapsed() < Duration::from_secs(BEAT_SECONDS)) {
            return;
        }
        self.last_beat = Some(Instant::now());
        match beat(self) {
            Ok(()) => self.started = true,
            Err(error) => tracing::warn!("[看护] 报到没写进库，{BEAT_SECONDS} 秒后再报：{error:#}"),
        }
    }

    /// 写一次报到（一条单行更新，短写事务）。
    pub fn beat(&self, client: &mut Client) -> anyhow::Result<()> {
        write_beat(client, self.process, &self.problems(), None, !self.started)
    }

    /// 同 [`Board::beat`]，另外捎上备份进程看到的磁盘余量与备份情况。
    pub fn beat_with(&self, client: &mut Client, watch: &BackupWatch) -> anyhow::Result<()> {
        write_beat(client, self.process, &self.problems(), Some(watch), !self.started)
    }
}

fn write_beat(client: &mut Client, process: &str, problems: &[String], watch: Option<&BackupWatch>, just_started: bool) -> anyhow::Result<()> {
    let problems = serde_json::to_string(problems)?;
    let facts = watch.map(serde_json::to_string).transpose()?;
    write_tx(client, "后台报到", |tx| {
        tx.execute(
            "INSERT INTO background_processes(name, started_at, beat_at, problems_json, facts_json) VALUES ($1, ei_utc_text(now()), ei_utc_text(now()), $2, $4) \
             ON CONFLICT (name) DO UPDATE SET beat_at=EXCLUDED.beat_at, problems_json=EXCLUDED.problems_json, facts_json=EXCLUDED.facts_json, \
               started_at=CASE WHEN $3 THEN EXCLUDED.started_at ELSE background_processes.started_at END",
            &[&process, &problems, &just_started, &facts],
        )?;
        Ok(())
    })
}

/// 页面顶部要给管理员看的后台告警（整句，没有毛病返回空）。只读，两条按主键/索引走的小查询。
pub fn alarms(db: &mut impl GenericClient) -> anyhow::Result<Vec<String>> {
    let rows = db.query(
        "SELECT name, EXTRACT(EPOCH FROM now() - beat_at::timestamptz)::DOUBLE PRECISION, problems_json FROM background_processes",
        &[],
    )?;
    let mut found = Vec::new();
    for (process, effect) in [
        (PROCESS_WORKER, "摆渡包不导入、照片不处理、漏检不判定"),
        (PROCESS_BACKUP, "备份不会自动做"),
    ] {
        match rows.iter().find(|row| row.get::<_, &str>(0) == process) {
            None => found.push(format!("{process}还没有报到过：{effect}。请确认它已经启动")),
            Some(row) => {
                let silent: f64 = row.get(1);
                if silent >= SILENT_SECONDS {
                    found.push(format!("{process}已 {} 没有报到，可能停了：{effect}。请到服务器上看它是否在运行", duration_text(silent)));
                } else {
                    let problems: Vec<String> = serde_json::from_str(row.get(2)).unwrap_or_default();
                    found.extend(problems.into_iter().map(|text| format!("{process}{text}")));
                }
            }
        }
    }
    let row = db.query_one(
        "SELECT (SELECT COUNT(*) FROM task_queue WHERE state='failed'), \
                (SELECT COUNT(*) FROM task_queue WHERE state='pending' AND last_error IS NOT NULL \
                   AND enqueued_at < ei_utc_text(now() - make_interval(mins => $1)))",
        &[&RETRYING_ALARM_MINUTES],
    )?;
    let (failed, retrying): (i64, i64) = (row.get(0), row.get(1));
    if failed > 0 {
        found.push(format!("后台有 {failed} 个任务失败，要人到队列页看原因、点重试"));
    }
    if retrying > 0 {
        found.push(format!("后台有 {retrying} 个任务超过 {RETRYING_ALARM_MINUTES} 分钟还没做成，系统在自动重试；原因见队列页，常见的是磁盘满或目录没权限"));
    }
    Ok(found)
}

/// 数据库基础备份多少小时没有成功的就告警（每天一次，留半天余量）；「数据库健康」与页面顶部同一口径。
pub const BASE_BACKUP_OVERDUE_HOURS: f64 = 36.0;

/// 基础备份流水的概况：(最近一次成功是几小时前, 最近一次是不是失败的及其说明)；一次都没记过为 None。
pub fn base_backup_state(db: &mut impl GenericClient) -> anyhow::Result<Option<(Option<f64>, Option<String>)>> {
    let row = db.query_one(
        "SELECT (SELECT EXTRACT(EPOCH FROM now() - MAX(finished_at)::timestamptz)::DOUBLE PRECISION / 3600 FROM base_backup_runs WHERE ok), \
                (SELECT ok FROM base_backup_runs ORDER BY id DESC LIMIT 1), (SELECT detail FROM base_backup_runs ORDER BY id DESC LIMIT 1)",
        &[],
    )?;
    let last: Option<bool> = row.get(1);
    Ok(last.map(|ok| (row.get(0), (!ok).then(|| row.get::<_, Option<String>>(2).unwrap_or_default()))))
}

/// 首页「磁盘与备份」与页面顶部的备份告警（工单 #66 ①②）。备份进程停了时它报的情况是旧的，只由 [`alarms`] 说它停了。
/// 基础备份一次都没记过的不在这里告警（演示环境不做），「数据库健康」页会标「注意」。
pub fn backup_watch(db: &mut impl GenericClient) -> anyhow::Result<BackupWatch> {
    let facts: Option<String> = db
        .query_opt(
            "SELECT facts_json FROM background_processes WHERE name=$1 AND beat_at::timestamptz > now() - make_interval(secs => $2)",
            &[&PROCESS_BACKUP, &SILENT_SECONDS],
        )?
        .and_then(|row| row.get(0));
    let mut watch: BackupWatch = facts.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    if let Some((last_ok, failure)) = base_backup_state(db)? {
        let ago = last_ok.map(|hours| duration_text(hours * 3600.0));
        watch.lines.push(("数据库基础备份".into(), ago.as_ref().map_or_else(|| "还没有成功过".into(), |ago| format!("{ago}前"))));
        if let Some(reason) = failure {
            watch.alarms.push(format!("数据库基础备份最近一次没做成：{reason}。请到库服务器上看"));
        } else if last_ok.is_none_or(|hours| hours > BASE_BACKUP_OVERDUE_HOURS) {
            watch.alarms.push(format!("数据库基础备份已 {} 没做，定时任务可能停了，请到库服务器上看", ago.unwrap_or_default()));
        }
    }
    Ok(watch)
}

fn duration_text(seconds: f64) -> String {
    let minutes = (seconds / 60.0) as i64;
    match minutes {
        0..=119 => format!("{minutes} 分钟"),
        120..=2879 => format!("{} 小时", minutes / 60),
        _ => format!("{} 天", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg::testing::TestDb;

    #[test]
    fn 线程卡住或连续出错才算毛病_恢复后清掉() {
        let pulse = Pulse::new("导入车道执行者 0", Duration::from_secs(2));
        pulse.doing("任务 7");
        let now = Instant::now();
        assert_eq!(pulse.problem(now), None);
        let stuck = pulse.problem(now + STUCK_AFTER + Duration::from_secs(60)).expect("卡住要报");
        assert!(stuck.contains("正在做：任务 7"), "{stuck}");
        let failed: anyhow::Result<()> = Err(anyhow::anyhow!("磁盘满"));
        assert!(pulse.round_done(&failed), "头一次出这个错");
        assert!(!pulse.round_done(&failed), "同样的错不重复打日志");
        assert_eq!(pulse.problem(now + Duration::from_secs(60)), None, "刚出错不打扰人");
        let lasting = pulse.problem(now + ERROR_ALARM_AFTER + Duration::from_secs(61)).expect("连续出错要报");
        assert!(lasting.contains("连续出错") && lasting.contains("磁盘满"), "{lasting}");
        pulse.round_done(&Ok(()));
        assert_eq!(pulse.problem(now + ERROR_ALARM_AFTER + Duration::from_secs(61)), None);
    }

    #[test]
    fn 没报到_超时_自报毛病_任务失败都会告警() {
        let Some(db) = TestDb::create() else { return };
        let mut client = db.app_client();
        let text = |client: &mut Client| alarms(client).unwrap().join("\n");
        let fresh = text(&mut client);
        assert!(fresh.contains("main worker）还没有报到过") && fresh.contains("main backup-worker）还没有报到过"), "{fresh}");
        for process in [PROCESS_WORKER, PROCESS_BACKUP] {
            write_beat(&mut client, process, &[], None, true).unwrap();
        }
        assert_eq!(text(&mut client), "", "都在报到就没有告警");
        write_beat(&mut client, PROCESS_WORKER, &["「定时」连续出错 12 分钟：磁盘满".into()], None, false).unwrap();
        assert!(text(&mut client).contains("main worker）「定时」连续出错 12 分钟：磁盘满"));
        client.execute("UPDATE background_processes SET beat_at=ei_utc_text(now() - interval '3 hours')", &[]).unwrap();
        assert!(text(&mut client).contains("main worker）已 3 小时 没有报到"));
        for process in [PROCESS_WORKER, PROCESS_BACKUP] {
            write_beat(&mut client, process, &[], None, false).unwrap();
        }
        client
            .batch_execute(
                "INSERT INTO task_queue(kind, priority, subject, payload_json, state, last_error, enqueued_at, available_at) VALUES \
                 ('x', 1, 'a', '{}', 'failed', '坏包', ei_utc_text(now()), ei_utc_text(now())), \
                 ('x', 1, 'b', '{}', 'pending', '磁盘满', ei_utc_text(now()), ei_utc_text(now())), \
                 ('x', 1, 'c', '{}', 'pending', '磁盘满', ei_utc_text(now() - interval '1 hour'), ei_utc_text(now()))",
            )
            .unwrap();
        let queue = text(&mut client);
        assert!(queue.contains("1 个任务失败") && queue.contains("1 个任务超过 10 分钟"), "{queue}");
    }
}
