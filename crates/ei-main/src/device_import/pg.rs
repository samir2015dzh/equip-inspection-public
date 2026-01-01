//! 设备名单导入的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `device_import.rs` 并存，一次切换时并回）。
//!
//! 口径同 SQLite 版（#11 第 2 条、#11 裁定①）：解析、预检逻辑、汇总都用 SQLite 版的同一份（`super::precheck_with`），这里只换取数。
//!
//! 确认提交的并发写法（#43 验收：同一批两次确认只处理一次）：
//!   ① 认领：一个短事务把批次 `previewed → committing` 条件更新，行数为 0 即拒绝（已提交或正在提交），
//!      所以同一批同时点两次确认、或两个人同时确认，只有一个能往下走；
//!   ② 逐行：每行一个短事务（SQLite 版是一个连接上逐行保存点），一行失败只回滚这一行；更新已有设备先锁这台设备，
//!      新增靠「在用编号唯一」索引兜底——预检后别人抢先建了同编号，这行明确失败，不会建出两份；
//!      整批不在一个长事务里，导入几百台也不会长时间占着锁挡住摆渡导入；
//!   ③ 收尾：短事务写逐行结果、`committing → committed`，留痕。
//! 中途被打断（#57）：每行的改动与本行结果同一事务落库，批次记着认领方与进展时刻。同一件报表任务重做时接着做剩下的行；
//! 任务已放弃或升级前就卡住的，超过中断判定时长没有进展，有权确认的人再点确认即接续。不重复落库、不丢逐行结果，详见 [`commit_batch_as`]。
//! 这是会跑一阵的重活，按 #43 范围由页面登记后台任务执行（收后台池连接），页面看进度与逐行结果。

use super::{ACTION_ADD, ACTION_UPDATE, Lookup, RowCheck, SheetDevice, summarize, ACTION_ERROR, ACTION_UNCHANGED};
use crate::devices::{Device, NewDevice};
use crate::pg::{lock_device, write_tx};
use crate::store::now_text;
use crate::store::pg::audit;
use chrono::NaiveDate;
use postgres::{Client, GenericClient, Transaction};

/// 批次状态：待确认。
pub const STATE_PREVIEWED: &str = "previewed";
/// 批次状态：提交中（已被认领，逐行处理中）。
pub const STATE_COMMITTING: &str = "committing";
/// 批次状态：已提交。
pub const STATE_COMMITTED: &str = "committed";

/// 逐行提交结果：（Excel 行号, 编号, 成功, 说明）。
pub type RowResult = (usize, String, bool, String);

/// 按名称找模板（口径同 SQLite 版：先精确，再「以该名称开头」的唯一模板）。
pub fn find_template_id(db: &mut impl GenericClient, name: &str) -> anyhow::Result<Option<i64>> {
    if name.is_empty() {
        return Ok(None);
    }
    if let Some(row) = db.query_opt("SELECT id FROM templates WHERE name=$1", &[&name])? {
        return Ok(Some(row.try_get(0)?));
    }
    // LIKE 的通配符要转义（转义符用 !），名称里的 % 与 _ 按字面匹配
    let pattern = format!("{}%", name.replace('!', "!!").replace('%', "!%").replace('_', "!_"));
    let candidates: Vec<i64> = db
        .query("SELECT id FROM templates WHERE name LIKE $1 ESCAPE '!' LIMIT 2", &[&pattern])?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    Ok(if candidates.len() == 1 { Some(candidates[0]) } else { None })
}

struct PgLookup<'a, C: GenericClient>(&'a mut C);

impl<C: GenericClient> Lookup for PgLookup<'_, C> {
    type Error = anyhow::Error;
    fn template_id(&mut self, name: &str) -> anyhow::Result<Option<i64>> {
        find_template_id(self.0, name)
    }
    fn active_by_code(&mut self, code: &str) -> anyhow::Result<Option<Device>> {
        crate::devices::pg::find_active_by_code(self.0, code)
    }
    fn shift_plan_on(&mut self, device_id: i64, day: NaiveDate) -> anyhow::Result<String> {
        crate::devices::pg::shift_plan_on(self.0, device_id, day)
    }
    fn status_on(&mut self, device_id: i64, day: NaiveDate) -> anyhow::Result<String> {
        crate::devices::pg::status_on(self.0, device_id, day)
    }
    fn profile(&mut self, device_id: i64) -> anyhow::Result<Option<crate::device_profile::DeviceProfile>> {
        Ok(Some(crate::device_profile::pg::load(self.0, device_id)?))
    }
}

/// 预检（不落库，只读）。allowed(事业部) 判断账号能否操作该事业部。
pub fn precheck(
    db: &mut impl GenericClient,
    parsed: Vec<(usize, String, Result<SheetDevice, String>)>,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
) -> anyhow::Result<Vec<RowCheck>> {
    super::precheck_with(&mut PgLookup(db), parsed, allowed, today)
}

/// 存成待确认批次，返回批次编号。
pub fn save_preview(tx: &mut Transaction<'_>, filename: &str, rows: &[RowCheck], actor: &str) -> anyhow::Result<i64> {
    let id: i64 = tx
        .query_one(
            "INSERT INTO device_import_batches(filename, created_by, created_at, rows_json) VALUES ($1,$2,$3,$4) RETURNING id",
            &[&filename, &actor, &now_text(), &serde_json::to_string(rows)?],
        )?
        .try_get(0)?;
    let counts = summarize(rows);
    audit(
        tx,
        actor,
        "设备名单导入预检",
        &format!("批次 {id}（{filename}）：新增 {}、更新 {}、无变化 {}、错误 {}，尚未提交", counts[ACTION_ADD], counts[ACTION_UPDATE], counts[ACTION_UNCHANGED], counts[ACTION_ERROR]),
    )?;
    Ok(id)
}

/// 名单导入批次记录（含文件名与发起人，供页面与取数层第二道归属防线共用，#29①）。
pub struct BatchRecord {
    pub filename: String,
    pub created_by: String,
    pub state: String,
    pub rows: Vec<RowCheck>,
    pub results: Option<Vec<RowResult>>,
}

/// 批次：（状态, 预检逐行, 提交逐行）。内部/迁移测试用；管理端业务入口应调 [`load_batch_for`] 带归属校验。
pub fn load_batch(db: &mut impl GenericClient, id: i64) -> anyhow::Result<Option<(String, Vec<RowCheck>, Option<Vec<RowResult>>)>> {
    let Some(row) = db.query_opt("SELECT state, rows_json, results_json FROM device_import_batches WHERE id=$1", &[&id])? else { return Ok(None) };
    let (state, rows_json, results_json): (String, String, Option<String>) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
    let results = match results_json {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    };
    Ok(Some((state, serde_json::from_str(&rows_json)?, results)))
}

/// 名单导入批次归属与事业部范围判定（#29① + #49）：
///   1. 管理员（`is_admin`）或批次发起人本人（`created_by == actor`）：允许查看、下载错误行与确认；
///   2. 同事业部协同确认（#49，保留 #43「两人各点一次只处理一次」口径）：批次须非空，
///      且批次内**每一行**都已解析出非空事业部并落在调用者可见范围内——跨事业部、全厂混合批次，
///      或含归属未明解析错误行（`device == None`）的他建批次一律拒绝，绝不暴露他部设备明细。
pub fn batch_access_allowed(
    created_by: &str,
    actor: &str,
    is_admin: bool,
    rows: &[RowCheck],
    allowed: &dyn Fn(&str) -> bool,
) -> bool {
    if crate::scope::batch_owner_allowed(created_by, actor, is_admin) {
        return true;
    }
    !rows.is_empty()
        && rows.iter().all(|row| {
            row.device
                .as_ref()
                .is_some_and(|d| !d.division.is_empty() && allowed(&d.division))
        })
}

/// 按调用者归属与事业部范围取批次（#29① 第二道防线 + #49 同事业部协同）：
/// 允许发起人本人、管理员、或批次全部行均在调用者事业部范围内的设备员查看；越权或不存在一律返回 None（由页面回 404）。
pub fn load_batch_for(
    db: &mut impl GenericClient,
    id: i64,
    actor: &str,
    is_admin: bool,
    allowed: &dyn Fn(&str) -> bool,
) -> anyhow::Result<Option<BatchRecord>> {
    let Some(row) = db.query_opt(
        "SELECT filename, created_by, state, rows_json, results_json FROM device_import_batches WHERE id=$1",
        &[&id],
    )? else {
        return Ok(None);
    };
    let (filename, created_by, state, rows_json, results_json): (String, String, String, String, Option<String>) =
        (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?, row.try_get(3)?, row.try_get(4)?);
    let rows: Vec<RowCheck> = serde_json::from_str(&rows_json)?;
    if !batch_access_allowed(&created_by, actor, is_admin, &rows, allowed) {
        return Ok(None);
    }
    let results = match results_json {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    };
    Ok(Some(BatchRecord { filename, created_by, state, rows, results }))
}

/// 「提交中」多久没有进展算中断（分钟）：MAIN_IMPORT_COMMIT_STALE_MINUTES，默认 10，最少 1（#57）。
///
/// 只用在「换一个执行方接续」上：同一件报表任务重做（后台进程死了、租约到期，或临时故障退避重试）凭认领方直接接着做，不等这个时长。
/// 要等这个时长的是：任务重试用完已放弃、或升级前就卡住的批次，由有权确认的人再点一次确认来接续。
/// 正常提交每做完一行就刷新一次进展时刻，几百行的批次每行几毫秒到几十毫秒，10 分钟足够把「还在做」与「已经断了」分开；
/// 设得太短，慢库上正在做的批次可能被别人接走（接走后原执行方下一行写不进、自行停下，仍不会重复落库）。
pub fn stale_minutes() -> i64 {
    std::env::var("MAIN_IMPORT_COMMIT_STALE_MINUTES").ok().and_then(|v| v.trim().parse::<i64>().ok()).filter(|m| *m >= 1).unwrap_or(10)
}

/// 报表任务认领批次时用的认领方标识：同一件任务重做时凭它接着做（#57）。
pub fn task_owner(task_id: i64) -> String {
    format!("报表任务 {task_id}")
}

/// 业务上做不了的提交（没权限、已提交过、正在由别人提交、被别人接走）：报表任务据此判「拒做、不重试」（#57）。
/// 其它错误一律当临时故障，按任务队列口径重试，重试时同一件任务接着做。
#[derive(Debug)]
pub struct CommitRefused(pub String);

impl std::fmt::Display for CommitRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CommitRefused {}

/// 错误链里有没有 [`CommitRefused`]。
pub fn is_refusal(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.downcast_ref::<CommitRefused>().is_some())
}

fn refuse<T>(text: impl Into<String>) -> anyhow::Result<T> {
    Err(CommitRefused(text.into()).into())
}

/// 「提交中」批次的进展（批次页与确认入口用，#57）。
pub struct CommitProgress {
    /// 已做完（成功或失败都算）的行数
    pub done: usize,
    /// 要提交的行数（新增 + 更新）
    pub total: usize,
    /// 超过中断判定时长没有进展（或升级前就卡住）：有权确认的人可以接续
    pub stale: bool,
}

/// 读「提交中」批次的进展：已做完几行、是否已中断。逐行结果按行号排好一并返回（页面先给看已做完的行）。
pub fn commit_progress(db: &mut impl GenericClient, id: i64, rows: &[RowCheck]) -> anyhow::Result<(CommitProgress, Vec<RowResult>)> {
    let stale: bool = db
        .query_opt(
            "SELECT commit_heartbeat_at IS NULL OR commit_heartbeat_at < ei_utc_text(now() - make_interval(mins => $2::int)) \
             FROM device_import_batches WHERE id=$1",
            &[&id, &(stale_minutes() as i32)],
        )?
        .map(|row| row.try_get(0))
        .transpose()?
        .unwrap_or(false);
    let results = row_results(db, id)?;
    let total = rows.iter().filter(|r| (r.action == ACTION_ADD || r.action == ACTION_UPDATE) && r.device.is_some()).count();
    Ok((CommitProgress { done: results.len(), total, stale }, results))
}

/// 已登记的逐行结果，按行号排好。
fn row_results(db: &mut impl GenericClient, id: i64) -> anyhow::Result<Vec<RowResult>> {
    db.query("SELECT line, code, ok, message FROM device_import_row_results WHERE batch_id=$1 ORDER BY line", &[&id])?
        .iter()
        .map(|row| {
            let (line, code, ok, message): (i64, String, i64, String) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?, row.try_get(3)?);
            Ok((usize::try_from(line)?, code, ok == 1, message))
        })
        .collect()
}

/// 确认提交（无归属检查，供历史测试调用；管理端请走 [`commit_batch_for`]）。
pub fn commit_batch(client: &mut Client, id: i64, actor: &str, allowed: &dyn Fn(&str) -> bool, today: NaiveDate) -> anyhow::Result<Vec<RowResult>> {
    commit_batch_for(client, id, actor, true, allowed, today)
}

/// 带归属与事业部范围校验的确认提交，认领方用一次性标识（直接调用、测试用；报表任务走 [`commit_batch_as`] 带任务号）。
pub fn commit_batch_for(
    client: &mut Client,
    id: i64,
    actor: &str,
    is_admin: bool,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
) -> anyhow::Result<Vec<RowResult>> {
    let owner = format!("直接调用 {}", crate::store::random_hex(4));
    commit_batch_as(client, id, actor, is_admin, allowed, today, &owner)
}

/// 认领的结果。
enum Claim {
    /// 认领到（新认领、同一认领方接着做、或接续了已中断的批次）。`legacy_since`：接续的是升级前就卡住的旧批次时，旧认领时刻。
    Claimed { rows: Vec<RowCheck>, legacy_since: Option<String> },
    Denied,
    Busy,
    AlreadyCommitted,
}

/// 确认提交（#29① 第二道防线 + #49 同事业部协同确认 + #43 原子认领 + #57 中断可接续）。
///
/// 四步，每步都是短事务，不在一个长事务里做整批（导入几百台也不长时间占锁挡摆渡导入）：
///   ① 认领：`SELECT ... FOR UPDATE` 锁住批次行，校验归属/范围（即使绕过网页层也绝不会提交跨事业部批次）。
///      待确认 → 改成提交中、记认领方 `owner`；两人同时确认只放行先抢到锁的一方。
///      已是提交中：认领方就是 `owner`（同一件报表任务重做）→ 接着做；超过中断判定时长（[`stale_minutes`]）没有进展
///      → 改记新认领方、留痕「接续提交」后接着做；都不是 → 拒做（正在由别人提交）。
///   ② 读已登记的逐行结果，已做的行跳过。
///   ③ 逐行：每行一个短事务——改设备档案、记本行结果、刷新进展时刻**同一事务提交**。刷新进展时刻带条件「认领方还是我」：
///      被别人接走了就写不进，整行回滚、本次停下（不会两边各落一次）。锁顺序：先锁这台设备，批次行（共用行）最后。
///      一行业务上失败（编号被别人抢先建了、设备已报废等）只回滚本行改动，失败原因另用一个短事务记下。
///      连接断了之类的临时故障不记失败，整件交回任务队列重试，重试时从这行接着做。
///   ④ 收尾：提交中 → 已提交（条件更新、认领方还是我），逐行结果从表里按行号汇总写进 results_json，留痕。
///      已被另一个执行方收尾了（同一件任务被两个执行者同时做）就直接返回已登记的结果，不重复留痕。
pub fn commit_batch_as(
    client: &mut Client,
    id: i64,
    actor: &str,
    is_admin: bool,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
    owner: &str,
) -> anyhow::Result<Vec<RowResult>> {
    let stale = stale_minutes() as i32;
    // ① 认领
    let claim = write_tx(client, "名单导入认领", |tx| {
        let Some(row) = tx.query_opt(
            "SELECT created_by, state, rows_json, commit_owner, committed_by, committed_at, \
                    commit_heartbeat_at IS NULL OR commit_heartbeat_at < ei_utc_text(now() - make_interval(mins => $2::int)) \
             FROM device_import_batches WHERE id=$1 FOR UPDATE",
            &[&id, &stale],
        )? else {
            return Ok(Claim::Denied);
        };
        let (created_by, state, rows_json): (String, String, String) = (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let (current_owner, committed_by, committed_at, is_stale): (Option<String>, Option<String>, Option<String>, bool) =
            (row.try_get(3)?, row.try_get(4)?, row.try_get(5)?, row.try_get(6)?);
        let rows: Vec<RowCheck> = serde_json::from_str(&rows_json)?;
        if !batch_access_allowed(&created_by, actor, is_admin, &rows, allowed) {
            return Ok(Claim::Denied);
        }
        match state.as_str() {
            STATE_PREVIEWED => {
                tx.execute(
                    "UPDATE device_import_batches SET state=$1, committed_by=$2, committed_at=$3, commit_owner=$4, commit_heartbeat_at=ei_utc_text(now()) \
                     WHERE id=$5 AND state=$6",
                    &[&STATE_COMMITTING, &actor, &now_text(), &owner, &id, &STATE_PREVIEWED],
                )?;
                Ok(Claim::Claimed { rows, legacy_since: None })
            }
            STATE_COMMITTING if current_owner.as_deref() == Some(owner) => {
                tx.execute("UPDATE device_import_batches SET commit_heartbeat_at=ei_utc_text(now()) WHERE id=$1", &[&id])?;
                Ok(Claim::Claimed { rows, legacy_since: None })
            }
            STATE_COMMITTING if is_stale => {
                tx.execute(
                    "UPDATE device_import_batches SET committed_by=$2, commit_owner=$3, commit_heartbeat_at=ei_utc_text(now()) WHERE id=$1",
                    &[&id, &actor, &owner],
                )?;
                let before = committed_by.unwrap_or_default();
                audit(
                    tx,
                    actor,
                    "设备名单导入接续提交",
                    &format!("批次 {id}：上次由 {before} 确认后中断（超过 {stale} 分钟没有进展），接着提交剩下的行，已落库的行不重做"),
                )?;
                // 升级前的写法没有认领方，也没有逐行结果：已建的档案要认回来（见 commit_row）
                let legacy_since = current_owner.is_none().then(|| committed_at.unwrap_or_default());
                Ok(Claim::Claimed { rows, legacy_since })
            }
            STATE_COMMITTING => Ok(Claim::Busy),
            _ => Ok(Claim::AlreadyCommitted),
        }
    })?;
    let (rows, legacy_since) = match claim {
        Claim::Claimed { rows, legacy_since } => (rows, legacy_since),
        Claim::Denied => return refuse("批次不存在或无权操作"),
        Claim::Busy => {
            return refuse(format!(
                "该批次正在提交（可能是别人刚点了确认），不能重复提交；若超过 {stale} 分钟没有进展，可再点确认接着提交"
            ));
        }
        Claim::AlreadyCommitted => return refuse("该批次已提交过，不能重复提交"),
    };
    // ② 已做的行
    let done: std::collections::HashSet<usize> = row_results(client, id)?.into_iter().map(|r| r.0).collect();
    // ③ 逐行短事务
    let pending = rows.iter().filter(|r| (r.action == ACTION_ADD || r.action == ACTION_UPDATE) && !done.contains(&r.line));
    for (_done_now, row) in pending.enumerate() {
        let Some(device) = &row.device else { continue };
        // 测试故障点：本次做完 N 行后模拟进程死掉（只在单测编译）
        #[cfg(test)]
        if fail_point::hit(_done_now) {
            anyhow::bail!("测试故障点：做完 {_done_now} 行后中断");
        }
        let outcome = write_tx(client, "名单导入一行", |tx| {
            let text = commit_row(tx, row, device, actor, allowed, today, legacy_since.as_deref())?;
            record_row(tx, id, owner, row, true, &text)?;
            Ok(text)
        });
        let Err(error) = outcome else { continue };
        if already_recorded(&error) {
            // 同一件任务的另一个执行者刚做了这行（本行改动已随主键冲突回滚）
            continue;
        }
        if is_refusal(&error) || client.is_closed() {
            return Err(error);
        }
        let text = row_error_text(&error);
        let recorded = write_tx(client, "名单导入记一行失败", |tx| record_row(tx, id, owner, row, false, &text));
        if let Err(error) = recorded
            && !already_recorded(&error)
        {
            return Err(error);
        }
    }
    // ④ 收尾
    write_tx(client, "名单导入收尾", |tx| {
        let Some(row) = tx.query_opt("SELECT state, commit_owner FROM device_import_batches WHERE id=$1 FOR UPDATE", &[&id])? else {
            return refuse("批次不存在");
        };
        let (state, current_owner): (String, Option<String>) = (row.try_get(0)?, row.try_get(1)?);
        let results = row_results(tx, id)?;
        if state == STATE_COMMITTED {
            return Ok(results);
        }
        if state != STATE_COMMITTING || current_owner.as_deref() != Some(owner) {
            return refuse("该批次已被别人接续提交，本次停下（已落库的行不受影响）");
        }
        tx.execute(
            "UPDATE device_import_batches SET state=$1, committed_at=$2, results_json=$3 WHERE id=$4",
            &[&STATE_COMMITTED, &now_text(), &serde_json::to_string(&results)?, &id],
        )?;
        let ok = results.iter().filter(|r| r.2).count();
        audit(tx, actor, "设备名单导入提交", &format!("批次 {id}：成功 {ok}、失败 {}", results.len() - ok))?;
        Ok(results)
    })
}

/// 记一行结果并刷新进展时刻（在本行的事务里）。认领方已不是 `owner`（被别人接续了）就拒做，本行改动随之回滚。
/// 批次行是共用行，放在本行事务最后写（写操作规矩：设备 → 共用行）。
fn record_row(tx: &mut Transaction<'_>, id: i64, owner: &str, row: &RowCheck, ok: bool, text: &str) -> anyhow::Result<()> {
    let line = i64::try_from(row.line)?;
    tx.execute(
        "INSERT INTO device_import_row_results(batch_id, line, code, ok, message, done_by, done_at) VALUES ($1,$2,$3,$4,$5,$6,ei_utc_text(now()))",
        &[&id, &line, &row.code, &i64::from(ok), &text, &owner],
    )?;
    let still_mine = crate::pg::update_one(
        tx,
        "UPDATE device_import_batches SET commit_heartbeat_at=ei_utc_text(now()) WHERE id=$1 AND state=$2 AND commit_owner=$3",
        &[&id, &STATE_COMMITTING, &owner],
    )?;
    if !still_mine {
        return refuse("该批次已被别人接续提交，本次停下（已落库的行不受影响）");
    }
    Ok(())
}

/// 撞了逐行结果主键：这一行已由同一件任务的另一个执行者做过。
fn already_recorded(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<postgres::Error>())
        .filter_map(|e| e.as_db_error())
        .any(|e| e.code() == &postgres::error::SqlState::UNIQUE_VIOLATION && e.constraint() == Some("device_import_row_results_pkey"))
}

/// 提交一行（在本行自己的事务里）。新增不加锁（唯一索引兜底）；更新先锁这台设备再按当时的库核对。
///
/// `legacy_since`：接续升级前就卡住的旧批次时的旧认领时刻。旧写法逐行结果只在收尾时才记，中断前已建的档案没有结果可查，
/// 所以新增行碰到同编号在用档案时，若档案是认领之后建的、名称/事业部/类别与本行一致，认作「本批中断前已新增」，不报冲突、不再建。
fn commit_row(
    tx: &mut Transaction<'_>,
    row: &RowCheck,
    device: &SheetDevice,
    actor: &str,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
    legacy_since: Option<&str>,
) -> anyhow::Result<String> {
    anyhow::ensure!(allowed(&device.division), "不在本账号范围");
    if row.action == ACTION_ADD {
        // 提交时按当时的库重新核一遍：预检后别人可能已建了同编号设备
        if let Some(existing) = crate::devices::pg::find_active_by_code(tx, &device.code)? {
            let ours = legacy_since.is_some_and(|since| {
                existing.created_at.as_str() >= since
                    && existing.name == device.name.clone().unwrap_or_default().trim()
                    && existing.division == device.division.trim()
                    && existing.category == device.category.clone().unwrap_or_default().trim()
            });
            anyhow::ensure!(ours, "编号已被他人新增，请重新预检");
            return Ok("已新增（上次提交中断前已新增，本次核对一致）".into());
        }
        let new = NewDevice {
            code: device.code.clone(),
            name: device.name.clone().unwrap_or_default(),
            division: device.division.clone(),
            team: device.team.clone().unwrap_or_default(),
            category: device.category.clone().unwrap_or_default(),
            template_id: row.template_id,
            shift_plan: device.shift_plan.clone(),
            status: device.status.clone(),
        };
        let device_id = crate::devices::pg::create_device(tx, &new, actor, today)?;
        if !device.profile.is_empty() {
            crate::device_profile::pg::save(tx, device_id, &device.profile.apply(&Default::default()))?;
        }
        return Ok("已新增".into());
    }
    let found = crate::devices::pg::find_active_by_code(tx, &device.code)?.ok_or_else(|| anyhow::anyhow!("设备已不在（可能已报废），请重新预检"))?;
    lock_device(tx, found.id)?;
    // 锁住后再读一次：拿锁之前别人可能刚停用或调拨了这台
    let existing = crate::devices::pg::get_device(tx, found.id)?.filter(|d| d.retired_at.is_none()).ok_or_else(|| anyhow::anyhow!("设备已不在（可能已报废），请重新预检"))?;
    anyhow::ensure!(existing.division == device.division, "事业部已变化，请重新预检");
    let name = device.name.clone().unwrap_or(existing.name.clone());
    let category = device.category.clone().unwrap_or(existing.category.clone());
    crate::devices::pg::update_basic(tx, existing.id, &name, &category)?;
    if !device.profile.is_empty() {
        let current = crate::device_profile::pg::load(tx, existing.id)?;
        crate::device_profile::pg::save(tx, existing.id, &device.profile.apply(&current))?;
    }
    audit(tx, actor, "名单导入更新", &format!("{}：{:?}", device.code, row.changes))?;
    Ok("已更新".into())
}

/// 一行失败的说明：「在用编号唯一」索引挡下的并发新增，换成人话。
fn row_error_text(error: &anyhow::Error) -> String {
    let unique = error
        .chain()
        .filter_map(|e| e.downcast_ref::<postgres::Error>())
        .any(|e| e.code() == Some(&postgres::error::SqlState::UNIQUE_VIOLATION));
    if unique { "编号已被他人新增，请重新预检".into() } else { format!("{error}") }
}

/// 测试用故障点：逐行做到第 N 行之前「进程死掉」（只在单测编译，线程内有效）。
#[cfg(test)]
mod fail_point {
    use std::cell::Cell;
    thread_local! {
        pub static AFTER_ROWS: Cell<Option<usize>> = const { Cell::new(None) };
    }
    pub fn hit(index: usize) -> bool {
        AFTER_ROWS.with(|cell| cell.get() == Some(index))
    }
}

/// 测试用：本线程下一次逐行提交做完 `rows` 行后模拟中断；传 None 取消。
#[cfg(test)]
pub fn fail_after_rows_for_test(rows: Option<usize>) {
    fail_point::AFTER_ROWS.with(|cell| cell.set(rows));
}
