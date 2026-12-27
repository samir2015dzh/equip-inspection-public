//! 标红分级复核与争议保留的读写库实现（PostgreSQL，工单 #43；旧 SQLite 版实现已删，工单 #74③）。
//!
//! 口径（#11 第 3 条、#11 裁定②，业务规格 第 2 条、#4 第 7 条）见上一级模块说明；常量、`Flag`、`stage_text` 用 `super::`。
//! 抽查按「看到的那次结论」处理（工单 #78①，见下面「抽查针对的是哪一次结论」）。
//! 并发（#43 范围「标红复核：先查后改改条件更新」）：
//!   - 复核、初核、终核：一律 `UPDATE … WHERE 还没闭环/还没初核` 并看行数，两人同时复核同一条只成一份，
//!     后到的拿到明确的拒绝，复核留痕（flag_reviews，只追加）只多一条；
//!   - 抽查：认可与退回都以「看到的那次结论」为条件，见下面「抽查针对的是哪一次结论」；
//!   - 异常事件的争议保留：先锁这台设备再改（与事件链重算互斥，避免重算换掉事件行时保留标记落空）。
//! 只读函数收 `&mut impl GenericClient`；写函数收 `&mut Transaction<'_>`，在 `pg::write_tx` 事务体里调。
//!
//! 抽查针对的是哪一次结论（工单 #78①；#11 第 3 条、裁定②「设备部门可抽查，退回即重新进待复核」）：
//!   一条标红可以被复核闭环不止一次（闭环 → 抽查退回 → 重新闭环，或记录被改回正常时复核重置 → 重新闭环，#4 第 9 条）。
//!   每次闭环是一次新结论，用闭环时刻 `flags.reviewed_at` 认（微秒精度，每闭环一次取一个新值）。
//!   抽查三列跟着当前这次结论走：闭环时清空（[`close`]），认可时写上；所以「待抽查」=「已闭环、非高危、抽查时刻为空」，
//!   退回后重新闭环的自然回到抽查清单，可以再认可。#78① 之前重新闭环不清这三列，上一次的退回意见挂在新结论上，
//!   清单与认可又都要求「从未抽查过」，这条就再也抽查不了。
//!   认可与退回都是条件更新：`WHERE 闭环时刻 = 看到的那次 AND 抽查时刻 = 看到的那样`，命中零行就拒绝并按现状说明原因。
//!   条件只用这一行自己的列，两个事务抢同一行时后到的会等先到的提交、再对最新的行重新判断，所以：
//!     - 两人同时认可同一次结论：先到的成；后到的发现已有人认可，被拒。认可留痕只有一条。
//!     - 一人认可、一人退回同一次结论：只成先到的那个。退回先到，认可的发现结论已撤回，被拒；认可先到，退回的发现
//!       「刚被别人认可」，被拒——看过这条新情况仍要退回的，再提交一次即可（已认可的结论仍然可以退回）。留痕只有一条。
//!     - 认可（或退回）时设备员恰好又重新复核：能发生的先后只有「结论甲 → 被人退回 → 设备员重新闭环成结论乙」，
//!       拿着结论甲来抽查的，闭环时刻对不上，被拒并提示去看最新结论；结论乙留在抽查清单里等人看过再抽查。
//!       不会出现「没看过结论乙就把它认可了」。
//!   「看到的那次」由调用方放在传进来的 `Flag` 里：页面动作用抽查表单随带的两个隐藏字段核对过（`web/pages_review.rs`
//!   的 `check_conclusion_seen_on_page`，防的是「打开页面之后、点按钮之前」结论已换）；条件更新再防「读到之后、写入之前」。
//!   两次闭环取到同一个微秒时刻只可能是系统时钟回拨后恰好撞上，不考虑。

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
        "SELECT f.id, d.code, f.kind, f.risk, COALESCE(s.division, d.division), f.reviewed_at, f.staff_reviewed_at, f.spot_checked_at \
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
        spot_checked_at: row.try_get(7)?,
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

/// 按角色复核一条标红，返回所处的复核阶段（STAGE_*）；不合规则时返回 Refused（消息给页面当场显示）。规则见模块说明；状态变化一律条件更新。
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
/// 同时清空抽查三列（工单 #78①）：里面是上一次结论被抽查退回时的意见（或复核重置前那次结论的认可），都不属于这次新结论；
/// 新结论还没人抽查过，要回到抽查清单。退回、认可的原话在 flag_reviews 留痕里，不受影响。
fn close(tx: &mut Transaction<'_>, flag_id: i64, moment: &str, actor: &str, note: &str) -> Result<(), ReviewError> {
    let changed = tx.execute(
        "UPDATE flags SET reviewed_at=$1, reviewer=$2, review_note=$3, spot_checked_at=NULL, spot_checker=NULL, spot_check_note=NULL \
         WHERE id=$4 AND reviewed_at IS NULL",
        &[&moment, &actor, &note, &flag_id],
    )?;
    if changed == 0 {
        return refused("这条已经复核闭环了");
    }
    Ok(())
}

/// 同原因批量复核（#11 第 3 条）。flags 必须同一种类、不超过 BATCH_REVIEW_MAX 条；逐条按 `review` 的规则处理，
/// 已闭环、已初核等逐条跳过不算错。逐条条件更新，被别人抢先处理的也逐条跳过不算错。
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

/// 设备部门抽查已由事业部闭环的低/中危标红（#11 第 3 条、裁定②）：认可留痕；退回则撤回当前结论、重新进待复核。
/// `flag` 里的闭环时刻、抽查时刻是调用方「看到的那次结论」，条件更新以它们为准（口径与并发见文件头；工单 #78①）。
pub fn spot_check(tx: &mut Transaction<'_>, flag: &Flag, actor: &str, role: &str, accepted: bool, note: &str) -> Result<&'static str, ReviewError> {
    let note = note.trim();
    if role != ROLE_DEPARTMENT {
        return refused("抽查由设备部门做");
    }
    if note.is_empty() {
        return refused("请写一句抽查意见");
    }
    let Some(seen_reviewed_at) = flag.reviewed_at.as_deref().filter(|_| flag.risk != RISK_HIGH) else {
        return refused("只能抽查已由事业部复核闭环的低危/中危标红");
    };
    if accepted && flag.spot_checked_at.is_some() {
        return refused("这次复核结论已经抽查认可过了，不用重复认可；要推翻请选「退回重核」");
    }
    let moment = now_text();
    // 两种动作的条件相同：还是看到的那次结论（闭环时刻没变），抽查状态也还是看到的那样（没被别人抢先认可）
    const STILL_AS_SEEN: &str = "id=$4 AND reviewed_at=$5 AND spot_checked_at IS NOT DISTINCT FROM $6::text";
    let (changes, stage) = if accepted {
        ("spot_checked_at=$1, spot_checker=$2, spot_check_note=$3", STAGE_SPOT_OK)
    } else {
        // 退回：撤回当前结论；抽查三列改记这次退回的意见，留给重新复核的人看，重新闭环时清空（见 `close`）
        ("reviewed_at=NULL, reviewer=NULL, review_note=NULL, spot_checked_at=$1, spot_checker=$2, spot_check_note=$3", STAGE_SPOT_REOPEN)
    };
    let changed = tx.execute(&format!("UPDATE flags SET {changes} WHERE {STILL_AS_SEEN}"), &[&moment, &actor, &note, &flag.id, &seen_reviewed_at, &flag.spot_checked_at])?;
    if changed == 0 {
        let current = load_flag(tx, flag.id)?;
        return refused(conclusion_changed_reason(seen_reviewed_at, current.as_ref()));
    }
    log(tx, flag.id, stage, actor, role, note, 1)?;
    audit(tx, actor, &format!("标红{stage}"), &format!("{} {}：{note}", flag.device_code, flag.kind))?;
    Ok(stage)
}

/// 抽查时发现这条标红已经不是「看到的那次结论」的样子：按现状说明原因，给页面当场显示（工单 #78①）。
/// `seen_reviewed_at` 是看到的那次结论的闭环时刻，`current` 是库里现在的状态（None = 标红已不在）。
pub fn conclusion_changed_reason(seen_reviewed_at: &str, current: Option<&Flag>) -> String {
    let Some(current) = current else {
        return "没有抽查：这条标红已经不在了（记录有改动），请看下面的最新清单".into();
    };
    match current.reviewed_at.as_deref() {
        None => "没有抽查：这条的复核结论已被撤回（别人刚抽查退回，或记录改动后重新进了待复核），等事业部重新复核闭环后再抽查".into(),
        Some(now) if now != seen_reviewed_at => "没有抽查：在你看到的那次结论之后，这条被退回并重新复核过，结论已经换了；请看过下面最新的复核结论再抽查".into(),
        Some(_) if current.spot_checked_at.is_some() => "没有抽查：这次复核结论刚被别人抽查认可了；看过之后仍要退回的，请再提交一次".into(),
        Some(_) => "没有抽查：这条刚被别人处理过，请看过下面的最新状态再抽查".into(),
    }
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

/// 一批标红各自的全部复核动作（清单页一次取齐，按先后）。
pub fn review_histories(db: &mut impl GenericClient, flag_ids: &[i64]) -> anyhow::Result<std::collections::HashMap<i64, Vec<ReviewStep>>> {
    let mut found: std::collections::HashMap<i64, Vec<ReviewStep>> = std::collections::HashMap::new();
    if flag_ids.is_empty() {
        return Ok(found);
    }
    for row in db.query(
        "SELECT stage, actor, COALESCE(role, ''), note, batch_size, created_at, flag_id FROM flag_reviews WHERE flag_id=ANY($1) ORDER BY id",
        &[&flag_ids],
    )? {
        found.entry(row.try_get(6)?).or_default().push(ReviewStep {
            stage: row.try_get(0)?,
            actor: row.try_get(1)?,
            role: row.try_get(2)?,
            note: row.try_get(3)?,
            batch_size: row.try_get(4)?,
            created_at: row.try_get(5)?,
        });
    }
    Ok(found)
}

fn clip(text: &str) -> String {
    text.trim().chars().take(DISPUTE_NOTE_MAX_CHARS).collect()
}

/// 标红标/解除「争议保留」（#4 第 7 条）：标的时候必须写原因；
/// 保留期间关联照片原图到期也不清理，解除后满 30 天才清理。留痕进 audit_log。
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

/// 异常事件标/解除「争议保留」（#4 第 7 条）：关联故障原图跳过到期轮换，
/// 解除后满 30 天才清理。留痕进 audit_log。先锁事件所属设备（与事件链重算互斥）。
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
