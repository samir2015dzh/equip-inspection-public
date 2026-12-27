//! 设备档案的 PostgreSQL 版（工单 #43）。
//!
//! 业务口径见上级模块文件头；这里是存储：
//!   - 只读函数收 `&mut impl GenericClient`（事务里外都能调）；会写的收 `&mut Transaction<'_>`，只在 `pg::write_tx` 的事务体里调；
//!   - 写某台设备档案、令牌、班次、状态的事务，调用方须在事务第一步 `pg::lock_devices` 锁住这台设备（写操作规矩三）。
//!     本模块的写函数不自己加锁，免得一个事务里分两次拿锁（规矩五：一次锁齐）；`create_device` 建的是新行，不用锁；
//!   - `last_insert_rowid` 改 `INSERT … RETURNING id`；SQLite 的 `EXISTS(...)` 取 0/1，PostgreSQL 取布尔。

use super::{
    DEVICE_COLUMNS, Device, EXEMPT_STATUSES, NewDevice, REVOKE_KIND_REISSUED, REVOKE_KIND_RETIRED, RESTORE_REASON_MAX_CHARS, STATUS_IN_USE,
    STATUS_RETIRED, TokenRecord, hint_of,
};
use crate::store::pg::audit;
use crate::store::{now_text, random_token};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{ALL_SHIFT_KEYS_TEXT, moment_text};
use ei_core::ferry_package::qr_token_digest;
use postgres::{GenericClient, Row, Transaction};
use std::collections::HashMap;

/// 由查询行构造设备（列序见 `DEVICE_COLUMNS`）。
pub fn device_from_row(row: &Row) -> anyhow::Result<Device> {
    Ok(Device {
        id: row.try_get(0)?,
        code: row.try_get(1)?,
        name: row.try_get(2)?,
        division: row.try_get(3)?,
        team: row.try_get(4)?,
        category: row.try_get(5)?,
        template_id: row.try_get(6)?,
        qr_token: row.try_get(7)?,
        created_at: row.try_get(8)?,
        retired_at: row.try_get(9)?,
    })
}

/// 按主键取设备。
pub fn get_device(db: &mut impl GenericClient, id: i64) -> anyhow::Result<Option<Device>> {
    db.query_opt(&format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE id=$1"), &[&id])?.as_ref().map(device_from_row).transpose()
}

/// 全部设备（含报废的），按编号排序。
/// 排序口径：编号按字节序（库的排序规则见 pg::migrate）。
pub fn all_devices(db: &mut impl GenericClient) -> anyhow::Result<Vec<Device>> {
    db.query(&format!("SELECT {DEVICE_COLUMNS} FROM devices ORDER BY code, id"), &[])?.iter().map(device_from_row).collect()
}

/// 某事业部下是否已建这个班组。
pub fn team_exists(db: &mut impl GenericClient, division: &str, team: &str) -> anyhow::Result<bool> {
    Ok(db.query_one("SELECT EXISTS(SELECT 1 FROM teams WHERE division=$1 AND name=$2)", &[&division, &team])?.try_get(0)?)
}

/// 按编号找非报废设备（#11 第 5 条：编号的对位只看非报废设备）。
pub fn find_active_by_code(db: &mut impl GenericClient, code: &str) -> anyhow::Result<Option<Device>> {
    db.query_opt(&format!("SELECT {DEVICE_COLUMNS} FROM devices WHERE code=$1 AND retired_at IS NULL"), &[&code])?
        .as_ref()
        .map(device_from_row)
        .transpose()
}

/// 建档：生成令牌并留痕、登记应检班次（生效日 = 建档当天）、模板绑定、初始状态。返回档案主键。
/// 并发两人同时建同编号：`devices` 上「非报废设备编号唯一」的部分唯一索引兜底，后到的报唯一冲突、整事务回滚。
pub fn create_device(tx: &mut Transaction<'_>, new: &NewDevice, actor: &str, today: NaiveDate) -> anyhow::Result<i64> {
    let code = new.code.trim();
    anyhow::ensure!(!code.is_empty(), "设备编号不能为空");
    anyhow::ensure!(!new.division.trim().is_empty(), "缺少事业部");
    anyhow::ensure!(find_active_by_code(tx, code)?.is_none(), "设备编号 {code} 已存在（在用档案）");
    let token = random_token();
    let now = now_text();
    let device_id: i64 = tx
        .query_one(
            "INSERT INTO devices(code, name, division, team, category, template_id, qr_token, created_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[&code, &new.name.trim(), &new.division.trim(), &new.team.trim(), &new.category.trim(), &new.template_id, &token, &now],
        )?
        .try_get(0)?;
    record_token(tx, device_id, &token, actor, "建档首发")?;
    let plan = new.shift_plan.clone().unwrap_or_else(|| ALL_SHIFT_KEYS_TEXT.into());
    tx.execute(
        "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) VALUES ($1,$2,$3,$4,$5,'建档')",
        &[&device_id, &today.to_string(), &plan, &actor, &now],
    )?;
    tx.execute(
        "INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by, changed_at, note) VALUES ($1,$2,NULL,$3,$4,'建档')",
        &[&device_id, &new.template_id, &actor, &now],
    )?;
    if let Some(status) = new.status.as_deref().filter(|s| *s != STATUS_IN_USE) {
        set_status(tx, device_id, status, today, None, "建档时的状态", actor)?;
    }
    audit(tx, actor, "新增设备", &format!("{code}（{}，{}）", new.name.trim(), new.division.trim()))?;
    Ok(device_id)
}

fn record_token(tx: &mut Transaction<'_>, device_id: i64, token: &str, actor: &str, note: &str) -> anyhow::Result<i64> {
    Ok(tx
        .query_one(
            "INSERT INTO qr_token_history(device_id, token_hash, token_hint, issued_at, issued_by, issue_note) VALUES ($1,$2,$3,$4,$5,$6) RETURNING id",
            &[&device_id, &qr_token_digest(token), &hint_of(token), &now_text(), &actor, &note],
        )?
        .try_get(0)?)
}

/// 按令牌明文找留痕（按摘要查）。
pub fn find_token_record(db: &mut impl GenericClient, token: &str) -> anyhow::Result<Option<TokenRecord>> {
    let row = db.query_opt(
        "SELECT device_id, token_hint, revoked_at, revoke_kind FROM qr_token_history WHERE token_hash=$1",
        &[&qr_token_digest(token)],
    )?;
    row.map(|row| {
        Ok(TokenRecord { device_id: row.try_get(0)?, token_hint: row.try_get(1)?, revoked_at: row.try_get(2)?, revoke_kind: row.try_get(3)? })
    })
    .transpose()
}

/// 生成一个从未发出过的令牌（按留痕表摘要查一遍，兑现「旧令牌永不复用」）。
fn issue_unique_token(tx: &mut Transaction<'_>) -> anyhow::Result<String> {
    loop {
        let token = random_token();
        let used: bool = tx.query_one("SELECT EXISTS(SELECT 1 FROM qr_token_history WHERE token_hash=$1)", &[&qr_token_digest(&token)])?.try_get(0)?;
        if !used {
            return Ok(token);
        }
    }
}

/// 把设备名下尚未作废的令牌全部作废，返回被作废的（留痕行号, 前 6 位）。一条语句改完并取回，不再先查后改。
fn revoke_current_tokens(tx: &mut Transaction<'_>, device_id: i64, actor: &str, kind: &str, reason: &str, at: &str) -> anyhow::Result<Vec<(i64, String)>> {
    let rows = tx.query(
        "UPDATE qr_token_history SET revoked_at=$1, revoked_by=$2, revoke_kind=$3, revoke_reason=$4 \
         WHERE device_id=$5 AND revoked_at IS NULL RETURNING id, token_hint",
        &[&at, &actor, &kind, &reason, &device_id],
    )?;
    let mut revoked: Vec<(i64, String)> = rows.iter().map(|r| Ok((r.try_get(0)?, r.try_get(1)?))).collect::<anyhow::Result<_>>()?;
    revoked.sort_unstable();
    Ok(revoked)
}

/// 作废重发（#6 第 1 条）。调用方先锁这台设备。返回新令牌。
pub fn reissue_token(tx: &mut Transaction<'_>, device_id: i64, reason: &str, actor: &str) -> anyhow::Result<String> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "请选择作废原因（标签污损 / 标签遗失 / 设备转移 / 其他）");
    let device = get_device(tx, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不能再发新二维码");
    let now = now_text();
    let old = revoke_current_tokens(tx, device_id, actor, REVOKE_KIND_REISSUED, reason, &now)?;
    let new_token = issue_unique_token(tx)?;
    let new_id = record_token(tx, device_id, &new_token, actor, "作废重发")?;
    let old_ids: Vec<i64> = old.iter().map(|(id, _)| *id).collect();
    tx.execute("UPDATE qr_token_history SET replaced_by_id=$1 WHERE id = ANY($2)", &[&new_id, &old_ids])?;
    tx.execute("UPDATE devices SET qr_token=$1 WHERE id=$2", &[&new_token, &device_id])?;
    let old_hints = if old.is_empty() { "（无记录）".to_string() } else { old.iter().map(|(_, h)| h.as_str()).collect::<Vec<_>>().join("、") };
    audit(
        tx,
        actor,
        "二维码令牌作废重发",
        &format!("{} {}：旧令牌 {old_hints}… 作废 → 新令牌 {}…（原因：{reason}）", device.code, device.name, hint_of(&new_token)),
    )?;
    Ok(new_token)
}

/// 停用（报废）设备（#4 第 8 条）。调用方先锁这台设备（停用关事件与导入重算同设备事件链要串行）。
pub fn retire_device(tx: &mut Transaction<'_>, device_id: i64, first_day: NaiveDate, reason: &str, close_events: bool, actor: &str) -> anyhow::Result<()> {
    let reason = reason.trim();
    anyhow::ensure!(!reason.is_empty(), "请填写停用（报废）原因");
    let device = get_device(tx, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    anyhow::ensure!(device.retired_at.is_none(), "设备已经停用");
    // 停用一办就作废二维码、不再下发，写成将来的日子会让这中间的班次没人能填却照判漏检（工单 #99）
    let today = ei_core::calendar::factory_now().date_naive();
    anyhow::ensure!(first_day <= today, "停用起始日不能晚于今天：停用当场生效（二维码随即作废），要等到那天再办");
    let now = now_text();
    tx.execute(
        "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES ($1,$2,$3,NULL,$4,$5,$6)",
        &[&device_id, &STATUS_RETIRED, &first_day.to_string(), &format!("停用（报废）：{reason}"), &actor, &now],
    )?;
    revoke_current_tokens(tx, device_id, actor, REVOKE_KIND_RETIRED, &format!("设备停用（报废）：{reason}"), &now)?;
    let placeholder = issue_unique_token(tx)?;
    let placeholder_id = record_token(tx, device_id, &placeholder, actor, "停用占位")?;
    tx.execute(
        "UPDATE qr_token_history SET revoked_at=$1, revoked_by=$2, revoke_kind=$3, revoke_reason='停用占位，从未下发' WHERE id=$4",
        &[&now, &actor, &REVOKE_KIND_RETIRED, &placeholder_id],
    )?;
    // 条件更新：只改仍在用的档案（规矩四）；改到 0 行说明别人刚停用了它
    let changed = tx.execute(
        "UPDATE devices SET retired_at=$1, retired_by=$2, retire_reason=$3, qr_token=$4 WHERE id=$5 AND retired_at IS NULL",
        &[&now, &actor, &reason, &placeholder, &device_id],
    )?;
    anyhow::ensure!(changed == 1, "设备已经停用");
    let closed_mode = crate::events::CLOSED_ON_RETIRE;
    let open_events: i64 = if close_events {
        tx.execute(
            "UPDATE abnormal_events SET state='closed', closed_at=GREATEST($1, opened_at), close_mode=$2, closed_by=$3, close_note=$4 WHERE device_id=$5 AND state='open'",
            &[&now, &closed_mode, &actor, &format!("（设备停用：{reason}）"), &device_id],
        )? as i64
    } else {
        tx.query_one("SELECT COUNT(*) FROM abnormal_events WHERE device_id=$1 AND state='open'", &[&device_id])?.try_get(0)?
    };
    if open_events > 0 {
        audit(
            tx,
            actor,
            "停用时处置未关闭异常事件",
            &format!("{}：{open_events} 条{}", device.code, if close_events { "随停用关闭（时长算到停用时刻）" } else { "保持进行中" }),
        )?;
    }
    audit(tx, actor, "设备停用（报废）", &format!("{} 自 {first_day} 起停用，二维码令牌已作废：{reason}", device.code))?;
    Ok(())
}

/// 停用（报废）设备的恢复入口（#11 第 7 条：防误停用无救，管理员侧）。调用方先锁这台设备。返回新令牌明文。
///   - 只有已停用的设备能恢复；同编号已被另一台在用设备复用时拒绝（#11 第 5 条：编号复用后两份档案各自独立）；
///   - 状态自 today 起改回在用（报废区间、停用前没到期的闲置/封存区间都收口到前一天；当天生效口径同 #4 第 1 条，已出结论的不追溯）；
///   - 必须重新生成二维码令牌：停用时的令牌与占位令牌都已作废、永不复用，恢复须发新令牌、打新标签；
///   - 留痕：device_restorations 记下恢复前的停用信息与恢复原因，令牌留痕记「停用恢复重发」，另写操作留痕。
pub fn restore_device(tx: &mut Transaction<'_>, device_id: i64, reason: &str, today: NaiveDate, actor: &str) -> anyhow::Result<String> {
    let reason: String = reason.trim().chars().take(RESTORE_REASON_MAX_CHARS).collect();
    let device = get_device(tx, device_id)?.ok_or_else(|| anyhow::anyhow!("设备不存在"))?;
    let Some(retired_at) = device.retired_at.clone() else { anyhow::bail!("设备没有停用，不需要恢复") };
    anyhow::ensure!(!reason.is_empty(), "请填写恢复原因（如「误停用」）");
    if let Some(holder) = find_active_by_code(tx, &device.code)? {
        anyhow::bail!("编号 {} 已由另一台在用设备（档案 {}）使用，不能恢复成同编号；如确需恢复，请先处理那台设备的编号", device.code, holder.id);
    }
    let row = tx.query_one("SELECT retired_by, retire_reason FROM devices WHERE id=$1", &[&device_id])?;
    let (retired_by, retire_reason): (Option<String>, Option<String>) = (row.try_get(0)?, row.try_get(1)?);
    let now = now_text();
    // 停用之前就登记着的闲置、封存区间一并收口：恢复了却仍在封存里，等于还不用点检，与「恢复在用」不符
    back_in_use(tx, device_id, today, &reason, actor)?;
    let token = issue_unique_token(tx)?;
    record_token(tx, device_id, &token, actor, "停用恢复重发")?;
    let changed = tx.execute(
        "UPDATE devices SET retired_at=NULL, retired_by=NULL, retire_reason=NULL, qr_token=$1 WHERE id=$2 AND retired_at IS NOT NULL",
        &[&token, &device_id],
    )?;
    anyhow::ensure!(changed == 1, "设备没有停用，不需要恢复");
    tx.execute(
        "INSERT INTO device_restorations(device_id, previous_retired_at, previous_retired_by, previous_retire_reason, reason, restored_by, restored_at, new_token_hint) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8)",
        &[&device_id, &retired_at, &retired_by, &retire_reason, &reason, &actor, &now, &hint_of(&token)],
    )?;
    audit(
        tx,
        actor,
        "停用设备恢复",
        &format!(
            "{} {}（档案 {device_id}）自 {today} 起恢复在用，重新生成二维码令牌 {}…（原停用于 {}：{}）；恢复原因：{reason}",
            device.code,
            device.name,
            hint_of(&token),
            retired_at.chars().take(16).collect::<String>().replace('T', " "),
            retire_reason.unwrap_or_default()
        ),
    )?;
    Ok(token)
}

/// 某天生效的应检班次（一条都没登记过时返回空串）。
pub fn shift_plan_on(db: &mut impl GenericClient, device_id: i64, day: NaiveDate) -> anyhow::Result<String> {
    Ok(db
        .query_opt(
            "SELECT shift_plan FROM device_shift_plans WHERE device_id=$1 AND effective_date<=$2 ORDER BY effective_date DESC, id DESC LIMIT 1",
            &[&device_id, &day.to_string()],
        )?
        .map(|row| row.try_get(0))
        .transpose()?
        .unwrap_or_default())
}

/// 一批设备某天生效的应检班次：一条语句取齐，代替逐台调 [`shift_plan_on`]（工单 #70②，配置比对每 10 秒一轮、原先每台各查一次）。
/// 口径与 [`shift_plan_on`] 逐台相同——每台取生效日不晚于那天的最后一条、同一生效日取登记在后的（排序写法照抄，不换排序规则）；
/// 一条都没登记过的设备不在返回里，调用方按空串处理（同 [`shift_plan_on`] 的缺省）。只读。
pub fn shift_plans_on(db: &mut impl GenericClient, device_ids: &[i64], day: NaiveDate) -> anyhow::Result<HashMap<i64, String>> {
    db.query(
        "SELECT DISTINCT ON (device_id) device_id, shift_plan FROM device_shift_plans WHERE device_id = ANY($1) AND effective_date<=$2 \
         ORDER BY device_id, effective_date DESC, id DESC",
        &[&device_ids, &day.to_string()],
    )?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

/// 变更应检班次：只对生效日之后（含）的班次生效，不追溯（业务规格 第 9 条）。调用方先锁这台设备。
pub fn set_shift_plan(tx: &mut Transaction<'_>, device_id: i64, plan: &str, effective: NaiveDate, actor: &str, note: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!plan.is_empty(), "至少选一个应检班次");
    let before = shift_plan_on(tx, device_id, effective)?;
    tx.execute(
        "INSERT INTO device_shift_plans(device_id, effective_date, shift_plan, changed_by, changed_at, note) VALUES ($1,$2,$3,$4,$5,$6)",
        &[&device_id, &effective.to_string(), &plan, &actor, &now_text(), &note],
    )?;
    audit(
        tx,
        actor,
        "变更应检班次",
        &format!(
            "设备 {device_id} 自 {effective} 起：{} → {}",
            ei_core::calendar::shift_plan_names(&before),
            ei_core::calendar::shift_plan_names(plan)
        ),
    )?;
    Ok(())
}

/// 某天的设备状态（现行口径）。
pub fn status_on(db: &mut impl GenericClient, device_id: i64, day: NaiveDate) -> anyhow::Result<String> {
    let text = day.to_string();
    Ok(db
        .query_opt(
            "SELECT status FROM device_status_periods WHERE device_id=$1 AND first_day<=$2 AND (last_day IS NULL OR last_day>=$2) ORDER BY id DESC LIMIT 1",
            &[&device_id, &text],
        )?
        .map(|row| row.try_get(0))
        .transpose()?
        .unwrap_or_else(|| STATUS_IN_USE.to_string()))
}

/// 从 `first_day` 起改回在用：收口盖住这天及以后的免检、报废区间。返回有没有改动（本来就在用的没有）。
///
/// 早先已经收过口、但收在 `first_day` 之后的区间（如昨天登记了「下周一恢复」，今天又提前恢复）不能再改它的止日：
/// 判定靠「收口时刻 + 收口前的原止期」还原当时已知的状态（ledger::device_status_on），再改一次就把前一次的记录盖掉了。
/// 这种另登记一段「在用」盖在它后半截上面——几段都盖住同一天时以最后登记的为准。
fn back_in_use(tx: &mut Transaction<'_>, device_id: i64, first_day: NaiveDate, reason: &str, actor: &str) -> anyhow::Result<bool> {
    let (now, first) = (now_text(), first_day.to_string());
    let ended_later: Option<String> = tx
        .query_one(
            "SELECT MAX(p.last_day) FROM device_status_periods p WHERE p.device_id=$1 AND p.status<>$2 AND p.closed_at IS NOT NULL AND p.last_day>=$3 \
             AND NOT EXISTS (SELECT 1 FROM device_status_periods q WHERE q.device_id=$1 AND q.id>p.id AND q.status=$2 AND q.first_day<=$3 AND q.last_day>=p.last_day)",
            &[&device_id, &STATUS_IN_USE, &first],
        )?
        .try_get(0)?;
    if let Some(last_day) = &ended_later {
        tx.execute(
            "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            &[&device_id, &STATUS_IN_USE, &first, last_day, &reason, &actor, &now],
        )?;
    }
    let closed = tx.execute(
        "UPDATE device_status_periods SET planned_last_day=last_day, last_day=$1, closed_by=$2, closed_at=$3 \
         WHERE device_id=$4 AND status<>$6 AND closed_at IS NULL AND (last_day IS NULL OR last_day>=$5)",
        &[&(first_day - Duration::days(1)).to_string(), &actor, &now, &device_id, &first, &STATUS_IN_USE],
    )?;
    Ok(closed > 0 || ended_later.is_some())
}

/// 设为闲置/封存/停运之前，把盖住 `first_day` 的旧免检区间截到前一天（工单 #99）。
///
/// 不截的话，旧的长期闲置还在，新状态到期后设备又落回免检、再也不会判漏检，而页面说的是到期恢复点检。
/// 早先收过口、但止日还在 `first_day` 及之后的，同 [`back_in_use`]：不改它的行，补一段「在用」盖住后半截；
/// 起始日更晚、另外排好的区间不动，这段「在用」也只补到它的前一天。
fn end_older_exemptions(tx: &mut Transaction<'_>, device_id: i64, first_day: NaiveDate, reason: &str, actor: &str) -> anyhow::Result<()> {
    let (now, first) = (now_text(), first_day.to_string());
    let ended_later: Option<String> = tx
        .query_one(
            "SELECT MAX(last_day) FROM device_status_periods WHERE device_id=$1 AND status<>$2 AND closed_at IS NOT NULL AND first_day<=$3 AND last_day>=$3",
            &[&device_id, &STATUS_IN_USE, &first],
        )?
        .try_get(0)?;
    tx.execute(
        "UPDATE device_status_periods SET planned_last_day=last_day, last_day=$1, closed_by=$2, closed_at=$3 \
         WHERE device_id=$4 AND status<>$6 AND closed_at IS NULL AND first_day<=$5 AND (last_day IS NULL OR last_day>=$5)",
        &[&(first_day - Duration::days(1)).to_string(), &actor, &now, &device_id, &first, &STATUS_IN_USE],
    )?;
    let Some(ended_later) = ended_later else { return Ok(()) };
    let next_start: Option<String> = tx
        .query_one(
            "SELECT MIN(first_day) FROM device_status_periods WHERE device_id=$1 AND status<>$2 AND closed_at IS NULL AND first_day>$3",
            &[&device_id, &STATUS_IN_USE, &first],
        )?
        .try_get(0)?;
    let before_next = next_start.as_deref().and_then(ei_core::calendar::parse_date).map(|day| (day - Duration::days(1)).to_string());
    let last_day = before_next.map_or(ended_later.clone(), |limit| ended_later.min(limit));
    tx.execute(
        "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&device_id, &STATUS_IN_USE, &first, &last_day, &reason, &actor, &now],
    )?;
    Ok(())
}

/// 设定设备状态（业务规格 第 8 条①）。调用方先锁这台设备。改回在用时本来就在用的，报错说明没有改动，不谎报「已恢复」。
/// 已停用（报废）的设备不能在这里改状态：恢复走 [`restore_device`]（要重发二维码）。
pub fn set_status(
    tx: &mut Transaction<'_>,
    device_id: i64,
    status: &str,
    first_day: NaiveDate,
    last_day: Option<NaiveDate>,
    reason: &str,
    actor: &str,
) -> anyhow::Result<()> {
    let now = now_text();
    let retired: bool = tx.query_one("SELECT retired_at IS NOT NULL FROM devices WHERE id=$1", &[&device_id])?.try_get(0)?;
    anyhow::ensure!(!retired, "设备已停用（报废），不能改状态；误停用请由管理员用「恢复」");
    if status == STATUS_IN_USE {
        anyhow::ensure!(back_in_use(tx, device_id, first_day, reason, actor)?, "这台设备自 {first_day} 起本来就是在用，没有改动");
    } else {
        anyhow::ensure!(EXEMPT_STATUSES.contains(&status), "状态只能是 在用/闲置/封存/停运");
        end_older_exemptions(tx, device_id, first_day, reason, actor)?;
        tx.execute(
            "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
            &[&device_id, &status, &first_day.to_string(), &last_day.map(|d| d.to_string()), &reason, &actor, &now],
        )?;
    }
    audit(tx, actor, "设定设备状态", &format!("设备 {device_id}：自 {first_day} 起 {status}（{reason}）"))?;
    Ok(())
}

/// 当前未收口的免检区间（状态、起始日、止期）——配置包与详情页用。
pub fn current_status_period(db: &mut impl GenericClient, device_id: i64, today: NaiveDate) -> anyhow::Result<Option<(String, String, String)>> {
    let text = today.to_string();
    let covering: Option<(String, String, String)> = db.query_opt(
        "SELECT status, first_day, COALESCE(last_day,'') FROM device_status_periods WHERE device_id=$1 AND first_day<=$2 \
         AND (last_day IS NULL OR last_day>=$2) ORDER BY id DESC LIMIT 1",
        &[&device_id, &text],
    )?
    .map(|row| anyhow::Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?)))
    .transpose()?;
    Ok(covering.filter(|(status, ..)| status != STATUS_IN_USE))
}

/// 一批设备当前未收口的免检区间（状态、起始日、止期）：一条语句取齐，代替逐台调 [`current_status_period`]（工单 #70②）。
/// 口径与 [`current_status_period`] 逐台相同——每台取覆盖当天的区间里登记在最后的一条；没有覆盖当天的区间的设备不在返回里
/// （调用方按「在用」处理）。只读。
pub fn current_status_periods(db: &mut impl GenericClient, device_ids: &[i64], today: NaiveDate) -> anyhow::Result<HashMap<i64, (String, String, String)>> {
    db.query(
        "SELECT DISTINCT ON (device_id) device_id, status, first_day, COALESCE(last_day,'') FROM device_status_periods \
         WHERE device_id = ANY($1) AND first_day<=$2 AND (last_day IS NULL OR last_day>=$2) ORDER BY device_id, id DESC",
        &[&device_ids, &today.to_string()],
    )?
    .iter()
    .map(|row| Ok((row.try_get(0)?, (row.try_get(1)?, row.try_get(2)?, row.try_get(3)?))))
    .filter(|row| !row.as_ref().is_ok_and(|(_, (status, _, _)): &(i64, (String, String, String))| status == STATUS_IN_USE))
    .collect()
}

/// 改班组归属（#11 裁定①：班组只能在后台由设备员改）。调用方先锁这台设备。
pub fn set_team(tx: &mut Transaction<'_>, device_id: i64, team: &str, actor: &str) -> anyhow::Result<()> {
    tx.execute("UPDATE devices SET team=$1 WHERE id=$2", &[&team.trim(), &device_id])?;
    audit(tx, actor, "改班组归属", &format!("设备 {device_id} → {}", if team.trim().is_empty() { "（无）" } else { team.trim() }))?;
    Ok(())
}

/// 改模板绑定（留痕）。调用方先锁这台设备（锁住后读到的旧绑定就是改前的，不会被并发改掉）。
pub fn bind_template(tx: &mut Transaction<'_>, device_id: i64, template_id: Option<i64>, actor: &str) -> anyhow::Result<()> {
    let previous: Option<i64> = tx.query_one("SELECT template_id FROM devices WHERE id=$1", &[&device_id])?.try_get(0)?;
    tx.execute("UPDATE devices SET template_id=$1 WHERE id=$2", &[&template_id, &device_id])?;
    tx.execute(
        "INSERT INTO device_template_bindings(device_id, template_id, previous_template_id, changed_by, changed_at) VALUES ($1,$2,$3,$4,$5)",
        &[&device_id, &template_id, &previous, &actor, &now_text()],
    )?;
    audit(tx, actor, "改模板绑定", &format!("设备 {device_id}：{previous:?} → {template_id:?}"))?;
    Ok(())
}

/// 改名称/类别（名单导入更新基础字段用）。
pub fn update_basic(tx: &mut Transaction<'_>, device_id: i64, name: &str, category: &str) -> anyhow::Result<()> {
    tx.execute("UPDATE devices SET name=$1, category=$2 WHERE id=$3", &[&name, &category, &device_id])?;
    Ok(())
}

/// 把建档时刻改早（测试与种子回溯用；正式页面不调用）。
pub fn backdate_created_at(tx: &mut Transaction<'_>, device_id: i64, moment: &ei_core::calendar::FactoryTime) -> anyhow::Result<()> {
    tx.execute("UPDATE devices SET created_at=$1 WHERE id=$2", &[&moment_text(moment), &device_id])?;
    tx.execute(
        "UPDATE device_shift_plans SET effective_date=$1, changed_at=$2 WHERE device_id=$3 AND note='建档'",
        &[&moment.date_naive().to_string(), &moment_text(moment), &device_id],
    )?;
    Ok(())
}
