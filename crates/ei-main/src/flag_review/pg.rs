//! 标红分级复核与争议保留的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `flag_review.rs` 并存，一次切换时并回）。
//!
//! 口径同 SQLite 版（#11 第 3 条、#11 裁定②，业务规格 第 2 条、#4 第 7 条）；常量、`Flag`、`stage_text` 用 `super::`。
//! 并发（#43 范围「标红复核：先查后改改条件更新」）：
//!   - 复核、初核、终核：一律 `UPDATE … WHERE 还没闭环/还没初核` 并看行数，两人同时复核同一条只成一份，
//!     后到的拿到明确的拒绝（文字同 SQLite 版），复核留痕（flag_reviews，只追加）只多一条；
//!   - 抽查：认可与退回都以读到的当前结论为条件（结论被别人退回或已被别人抽查过就拒绝），不会重复留痕；
//!   - 异常事件的争议保留：先锁这台设备再改（与事件链重算互斥，避免重算换掉事件行时保留标记落空）。
//! 只读函数收 `&mut impl GenericClient`；写函数收 `&mut Transaction<'_>`，在 `pg::write_tx` 事务体里调。

use super::{DISPUTE_NOTE_MAX_CHARS, Flag, RISK_HIGH, STAGE_DEPT_CLOSE, STAGE_DEPT_FINAL, STAGE_SPOT_OK, STAGE_SPOT_REOPEN, STAGE_STAFF_CLOSE, STAGE_STAFF_FIRST, ReviewStep, BATCH_REVIEW_MAX, BatchOutcome};
use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::store::pg::audit;
use crate::store::{now_text, risk_name};
use postgres::{GenericClient, Transaction};

/// 复核被拒（消息给页面当场显示）或库出错。
#[derive(Debug)]
pub enum ReviewError {
    /// 这条（或这批）不能由当前角色这样复核
    Refused(String),
    /// 库错误
    Db(anyhow::Error),
}

impl std::fmt::Display for ReviewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReviewError::Refused(text) => f.write_str(text),
            ReviewError::Db(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for ReviewError {}

impl From<anyhow::Error> for ReviewError {
    fn from(error: anyhow::Error) -> Self {
        ReviewError::Db(error)
    }
}

impl From<postgres::Error> for ReviewError {
    fn from(error: postgres::Error) -> Self {
        ReviewError::Db(error.into())
    }
}

fn refused<T>(text: impl Into<String>) -> Result<T, ReviewError> {
    Err(ReviewError::Refused(text.into()))
}

/// 取一条标红（不做范围校验，调用方按 division 判断越权）。
pub fn load_flag(db: &mut impl GenericClient, flag_id: i64) -> anyhow::Result<Option<Flag>> {
    let Some(row) = db.query_opt(
        "SELECT f.id, d.code, f.kind, f.risk, COALESCE(s.division, d.division), f.reviewed_at, f.staff_reviewed_at \
         FROM flags f JOIN devices d ON d.id=f.device_id LEFT JOIN submissions s ON s.id=f.submission_id WHERE f.id=$1",
        &[&flag_id],
    )?
    else {
        return Ok(None);
    };
    Ok(Some(Flag {
        id: row.try_get(0)?,
        device_code: row.try_get(1)?,
        kind: row.try_get(2)?,
        risk: row.try_get(3)?,
        division: row.try_get(4)?,
        reviewed_at: row.try_get(5)?,
        staff_reviewed_at: row.try_get(6)?,
    }))
}

/// 记一次复核动作（只追加）。
fn log(tx: &mut Transaction<'_>, flag_id: i64, stage: &str, actor: &str, role: &str, note: &str, batch_size: usize) -> anyhow::Result<()> {
    tx.execute(
        "INSERT INTO flag_reviews(flag_id, stage, actor, role, note, batch_size, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&flag_id, &stage, &actor, &role, &note, &(batch_size as i64), &now_text()],
    )?;
    Ok(())
}

/// 按角色复核一条标红，返回所处的复核阶段（STAGE_*）。规则同 SQLite 版 `review`；状态变化一律条件更新。
pub fn review(tx: &mut Transaction<'_>, flag: &Flag, role: &str, actor: &str, note: &str, batch_size: usize) -> Result<&'static str, ReviewError> {
    let note = note.trim();
    if note.is_empty() {
        return refused("请写一句复核结论");
    }
    if flag.reviewed_at.is_some() {
        return refused("这条已经复核闭环了");
    }
    let high = flag.risk == RISK_HIGH;
    let moment = now_text();
    let stage = if role == ROLE_DIVISION_STAFF {
        if high {
            // 高危：事业部设备员只能初核，须设备部门终核才闭环（#11 第 3 条）
            if flag.staff_reviewed_at.is_some() {
                return refused("这条高危标红已初核，等设备部门终核");
            }
            let changed = tx.execute(
                "UPDATE flags SET staff_reviewed_at=$1, staff_reviewer=$2, staff_review_note=$3 WHERE id=$4 AND reviewed_at IS NULL AND staff_reviewed_at IS NULL",
                &[&moment, &actor, &note, &flag.id],
            )?;
            if changed == 0 {
                return refused("这条已经有人处理过了，请刷新再看");
            }
            STAGE_STAFF_FIRST
        } else {
            // 中/低危：事业部设备员复核即闭环（#11 裁定②）
            close(tx, flag.id, &moment, actor, note)?;
            STAGE_STAFF_CLOSE
        }
    } else if role == ROLE_DEPARTMENT {
        close(tx, flag.id, &moment, actor, note)?;
        if high { STAGE_DEPT_FINAL } else { STAGE_DEPT_CLOSE }
    } else {
        return refused("只有设备部门与事业部设备员能复核标红");
    };
    log(tx, flag.id, stage, actor, role, note, batch_size)?;
    let batch = if batch_size > 1 { format!("（同原因批量 {batch_size} 条）") } else { String::new() };
    audit(tx, actor, &format!("标红{stage}"), &format!("{} {}（{}）{batch}：{note}", flag.device_code, flag.kind, risk_name(&flag.risk)))?;
    Ok(stage)
}

/// 闭环：写当前结论（条件更新，已闭环的不覆盖）。
fn close(tx: &mut Transaction<'_>, flag_id: i64, moment: &str, actor: &str, note: &str) -> Result<(), ReviewError> {
    let changed = tx.execute("UPDATE flags SET reviewed_at=$1, reviewer=$2, review_note=$3 WHERE id=$4 AND reviewed_at IS NULL", &[&moment, &actor, &note, &flag_id])?;
    if changed == 0 {
        return refused("这条已经复核闭环了");
    }
    Ok(())
}

/// 同原因批量复核（规则同 SQLite 版 `review_batch`）。逐条条件更新，被别人抢先处理的逐条跳过不算错。
pub fn review_batch(tx: &mut Transaction<'_>, flags: &[Flag], role: &str, actor: &str, note: &str) -> Result<BatchOutcome, ReviewError> {
    if flags.is_empty() {
        return refused("没有勾选任何标红");
    }
    if flags.len() > BATCH_REVIEW_MAX {
        return refused(format!("一次最多批量复核 {BATCH_REVIEW_MAX} 条（本次勾了 {} 条），请分批", flags.len()));
    }
    let kinds: std::collections::BTreeSet<&str> = flags.iter().map(|f| f.kind.as_str()).collect();
    if kinds.len() > 1 {
        let listed: Vec<&str> = kinds.into_iter().collect();
        return refused(format!("批量复核只能是同一原因的标红（本次勾了 {}），请按原因分开处理", listed.join("、")));
    }
    if note.trim().is_empty() {
        return refused("请写一句复核结论");
    }
    let mut outcome = BatchOutcome::default();
    for flag in flags {
        match review(tx, flag, role, actor, note, flags.len()) {
            Ok(stage) => match outcome.counts.iter_mut().find(|(s, _)| *s == stage) {
                Some((_, count)) => *count += 1,
                None => outcome.counts.push((stage, 1)),
            },
            Err(ReviewError::Refused(reason)) => outcome.skipped.push((flag.device_code.clone(), reason)),
            Err(error) => return Err(error),
        }
    }
    Ok(outcome)
}

/// 设备部门抽查（规则同 SQLite 版 `spot_check`）。以页面看到的结论为条件：期间被别人退回、或已被别人抽查过，就拒绝。
pub fn spot_check(tx: &mut Transaction<'_>, flag: &Flag, actor: &str, role: &str, accepted: bool, note: &str) -> Result<&'static str, ReviewError> {
    let note = note.trim();
    if role != ROLE_DEPARTMENT {
        return refused("抽查由设备部门做");
    }
    if note.is_empty() {
        return refused("请写一句抽查意见");
    }
    let Some(reviewed_at) = flag.reviewed_at.as_deref().filter(|_| flag.risk != RISK_HIGH) else {
        return refused("只能抽查已由事业部复核闭环的低危/中危标红");
    };
    let moment = now_text();
    let (sql, stage) = if accepted {
        ("UPDATE flags SET spot_checked_at=$1, spot_checker=$2, spot_check_note=$3 WHERE id=$4 AND reviewed_at=$5 AND spot_checked_at IS NULL", STAGE_SPOT_OK)
    } else {
        (
            "UPDATE flags SET reviewed_at=NULL, reviewer=NULL, review_note=NULL, spot_checked_at=$1, spot_checker=$2, spot_check_note=$3 WHERE id=$4 AND reviewed_at=$5",
            STAGE_SPOT_REOPEN,
        )
    };
    if tx.execute(sql, &[&moment, &actor, &note, &flag.id, &reviewed_at])? == 0 {
        return refused("这条的结论已被别人抽查或退回过了，请刷新再看");
    }
    log(tx, flag.id, stage, actor, role, note, 1)?;
    audit(tx, actor, &format!("标红{stage}"), &format!("{} {}：{note}", flag.device_code, flag.kind))?;
    Ok(stage)
}

/// 某条标红的全部复核动作（按先后）。
pub fn review_history(db: &mut impl GenericClient, flag_id: i64) -> anyhow::Result<Vec<ReviewStep>> {
    db.query("SELECT stage, actor, COALESCE(role, ''), note, batch_size, created_at FROM flag_reviews WHERE flag_id=$1 ORDER BY id", &[&flag_id])?
        .iter()
        .map(|row| {
            Ok(ReviewStep {
                stage: row.try_get(0)?,
                actor: row.try_get(1)?,
                role: row.try_get(2)?,
                note: row.try_get(3)?,
                batch_size: row.try_get(4)?,
                created_at: row.try_get(5)?,
            })
        })
        .collect()
}

fn clip(text: &str) -> String {
    text.trim().chars().take(DISPUTE_NOTE_MAX_CHARS).collect()
}

/// 标红标/解除「争议保留」（规则同 SQLite 版 `set_flag_dispute`）。
pub fn set_flag_dispute(tx: &mut Transaction<'_>, flag: &Flag, hold: bool, actor: &str, note: &str) -> Result<(), ReviewError> {
    let note = clip(note);
    if hold && note.is_empty() {
        return refused("标争议保留请写明原因");
    }
    let moment = now_text();
    let note_value = (!note.is_empty()).then_some(note.as_str());
    let released = (!hold).then_some(moment.as_str());
    tx.execute(
        "UPDATE flags SET dispute_hold=$1, dispute_note=COALESCE($2, dispute_note), dispute_set_by=$3, dispute_set_at=$4, dispute_released_at=$5 WHERE id=$6",
        &[&(hold as i64), &note_value, &actor, &moment, &released, &flag.id],
    )?;
    let action = if hold { "标红争议保留" } else { "解除标红争议保留" };
    let suffix = if note.is_empty() { String::new() } else { format!("：{note}") };
    audit(tx, actor, action, &format!("{} {}{suffix}", flag.device_code, flag.kind))?;
    Ok(())
}

/// 异常事件标/解除「争议保留」（规则同 SQLite 版 `set_event_dispute`）。先锁事件所属设备（与事件链重算互斥）。
pub fn set_event_dispute(tx: &mut Transaction<'_>, event_id: i64, hold: bool, actor: &str, note: &str) -> anyhow::Result<()> {
    let device_id: i64 = tx
        .query_opt("SELECT device_id FROM abnormal_events WHERE id=$1", &[&event_id])?
        .ok_or_else(|| anyhow::anyhow!("异常事件不存在"))?
        .try_get(0)?;
    crate::pg::lock_device(tx, device_id)?;
    let note = clip(note);
    let moment = now_text();
    let note_value = (!note.is_empty()).then_some(note.as_str());
    let released = (!hold).then_some(moment.as_str());
    let item_name: String = tx
        .query_opt(
            "UPDATE abnormal_events SET dispute_hold=$1, dispute_note=COALESCE($2, dispute_note), dispute_set_by=$3, dispute_set_at=$4, dispute_released_at=$5 \
             WHERE id=$6 RETURNING item_name",
            &[&(hold as i64), &note_value, &actor, &moment, &released, &event_id],
        )?
        .ok_or_else(|| anyhow::anyhow!("异常事件不存在"))?
        .try_get(0)?;
    let action = if hold { "异常事件争议保留" } else { "解除异常事件争议保留" };
    let suffix = if note.is_empty() { String::new() } else { format!("：{note}") };
    audit(tx, actor, action, &format!("设备 {device_id} 「{item_name}」{suffix}"))
}

/// 当前被标争议保留的异常事件编号。
pub fn disputed_event_ids(db: &mut impl GenericClient) -> anyhow::Result<Vec<i64>> {
    db.query("SELECT id FROM abnormal_events WHERE dispute_hold=1 ORDER BY id", &[])?.iter().map(|row| Ok(row.try_get(0)?)).collect()
}
