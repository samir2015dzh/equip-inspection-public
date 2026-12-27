//! 异常事件生命周期的 PostgreSQL 版（工单 #42）：重算事件链、人工关闭、误报作废、补录 ERP 单号。
//!
//! 口径见上一级 `crate::events`：重放、重放窗口、对位全用上一级的同一份代码（`plan_rebuild`、`match_event` 等），
//! 这里只换读写库的写法。写函数都只收 `postgres::Transaction`，在 `crate::pg::write_tx` 的事务体里调用。
//!
//! 并发口径（写操作规矩三、四）：
//!   - 重算是「先查后改」，同一台设备的两次重算若并行会各算一遍、各插一份事件。所以 `rebuild_item_events` 进门先锁设备
//!     （`lock_device`；调用方已锁过的再锁一次不额外等待），同设备的导入、更正、人工关闭、停用在这把锁上排队，不同设备互不相干；
//!   - 人工关闭、误报作废都是带条件的状态更新（`WHERE state='open'` / `void_state='pending'`），看改到几行判断成败，
//!     不靠「先读状态再改」；
//!   - 时刻、业务日都是文本，按字节序比较即按先后（库的排序规则见 pg::migrate）。

use super::{
    CLOSED_BY_STAFF, EpisodeRow, ExistingEvent, MigratedRow, Observation, ObservationRow, ReadWindow, RebuildPlan, match_event, migrated_from_rows,
    observations_from_rows, plan_manual_carry, plan_rebuild, read_floors, retract_detail,
};
use crate::ledger::SOURCE_COLLECTOR;
use crate::pg::{lock_device, update_one};
use crate::store::now_text;
use crate::store::pg::audit;
use ei_core::calendar::{FactoryTime, moment_text};
use postgres::{GenericClient, Transaction};
use std::collections::HashSet;

/// 取某台设备某一项的观察（#23：从设备出发，不按 item_id 扫全厂）：$1 设备、$2 项、$3 业务日下限、$4 迟到下限；下限空串 = 不限；
/// $5 采集端来源名。最后一列「这一版是否更正了这一项」（工单 #76②）用上一级的宏 `item_corrected_column`。
/// 第一段走 idx_submissions_shift 的设备前缀取下限之后的班次，第二段把「业务日更早、但接收时刻在窗口内」的迟到班次整班带上（整班所有版本都要，版本链才完整）。
const OBSERVATIONS_SQL: &str = concat!(
    "SELECT * FROM (SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version, ",
    item_corrected_column!("$5"),
    " AS item_corrected FROM submissions s JOIN submission_items i ON i.submission_id=s.id \
     WHERE s.device_id=$1 AND s.biz_date >= $3 AND i.item_id=$2 \
     UNION ALL \
     SELECT s.id, s.biz_date, s.shift_key, s.received_at, s.discovered_at, s.source, s.division, s.team, i.status, i.misfiled, s.version, ",
    item_corrected_column!("$5"),
    " FROM (SELECT DISTINCT biz_date, shift_key FROM submissions WHERE device_id=$1 AND received_at >= $4 AND biz_date < $3) late \
     JOIN submissions s ON s.device_id=$1 AND s.biz_date=late.biz_date AND s.shift_key=late.shift_key \
     JOIN submission_items i ON i.submission_id=s.id WHERE i.item_id=$2 \
     ) o ORDER BY biz_date, shift_key, version, id"
);

fn inspection_observations(db: &mut impl GenericClient, device_id: i64, item_id: i64, window: ReadWindow) -> anyhow::Result<Vec<Observation>> {
    let (date_floor, late_floor) = read_floors(window);
    let rows: Vec<ObservationRow> = db
        .query(OBSERVATIONS_SQL, &[&device_id, &item_id, &date_floor, &late_floor, &SOURCE_COLLECTOR])?
        .iter()
        // 第 10 列是版本号，只用于排序，不取
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6), row.get(7), row.get(8), row.get(9), row.get(11)))
        .collect();
    Ok(observations_from_rows(rows))
}

fn migrated_observations(db: &mut impl GenericClient, device_id: i64, item_id: i64) -> anyhow::Result<Vec<Observation>> {
    let rows: Vec<MigratedRow> = db
        .query(
            "SELECT opened_at, opened_submission_id, division, team, migrated_at FROM item_event_migrations WHERE device_id=$1 AND to_item_id=$2 ORDER BY id",
            &[&device_id, &item_id],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
        .collect();
    Ok(migrated_from_rows(rows))
}

/// 这一项的异常是否已随删项迁到别的项（#10 第 4 条）：迁走的原项不再开事件。
pub(crate) fn migrated_away(db: &mut impl GenericClient, device_id: i64, item_id: i64) -> anyhow::Result<bool> {
    Ok(db.query_opt("SELECT 1 FROM item_event_migrations WHERE device_id=$1 AND from_item_id=$2 LIMIT 1", &[&device_id, &item_id])?.is_some())
}

fn existing_events(db: &mut impl GenericClient, device_id: i64, item_id: i64) -> anyhow::Result<Vec<ExistingEvent>> {
    Ok(db
        .query(
            "SELECT id, opened_at, opened_submission_id, closed_at, close_mode, closed_by, void_state, \
                    erp_order, dispute_hold, dispute_note, dispute_set_by, dispute_set_at, dispute_released_at \
             FROM abnormal_events WHERE device_id=$1 AND item_id=$2 AND state<>'retracted' ORDER BY opened_at, id",
            &[&device_id, &item_id],
        )?
        .iter()
        .map(|row| ExistingEvent {
            id: row.get(0),
            opened_at: row.get(1),
            opened_submission_id: row.get(2),
            closed_at: row.get(3),
            close_mode: row.get(4),
            closed_by: row.get(5),
            void_state: row.get(6),
            erp_order: row.get(7),
            dispute_hold: row.get(8),
            dispute_note: row.get(9),
            dispute_set_by: row.get(10),
            dispute_set_at: row.get(11),
            dispute_released_at: row.get(12),
        })
        .collect())
}

/// 这些点检项里，哪些在 `since` 及以后还牵扯着异常事件（进行中的、那之后才关闭的、有删项迁移的）。
///
/// 一份点检十来项、绝大多数全正常：新来的一次「正常」观察，若这一项在那之后没有任何事件，重算出来必然原样，不用逐项去算。
/// 新来的是「异常」、或改了误填标记的，不管这里怎么说都要重算（由调用方加上）。
pub fn items_with_events_since(tx: &mut Transaction<'_>, device_id: i64, item_ids: &[i64], since: FactoryTime) -> anyhow::Result<HashSet<i64>> {
    Ok(tx
        .query(
            "SELECT item_id FROM abnormal_events WHERE device_id=$1 AND item_id = ANY($2) AND state<>'retracted' AND (closed_at IS NULL OR closed_at>=$3) \
             UNION SELECT to_item_id FROM item_event_migrations WHERE device_id=$1 AND to_item_id = ANY($2)",
            &[&device_id, &item_ids, &moment_text(&since)],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

/// 重算某设备某点检项的异常事件链并与库里已有事件对位（规则见 `crate::events` 模块说明）。返回（新开, 撤销）事件数。
/// 进门先锁这台设备（见模块说明），调用方在同一事务里已锁过的不会再等。
pub fn rebuild_item_events(
    tx: &mut Transaction<'_>,
    device_id: i64,
    item_id: i64,
    item_name: &str,
    actor: &str,
    since: Option<FactoryTime>,
) -> anyhow::Result<(usize, usize)> {
    lock_device(tx, device_id)?;
    if migrated_away(tx, device_id, item_id)? {
        return Ok((0, 0)); // #10 第 4 条：已删项迁走的原项不再单独重算
    }
    let existing = existing_events(tx, device_id, item_id)?;
    let migrated_in = migrated_observations(tx, device_id, item_id)?;
    let RebuildPlan { episodes, existing: mut unmatched } =
        plan_rebuild(existing, migrated_in, since, |window| inspection_observations(tx, device_id, item_id, window))?;
    let mut opened = 0;
    for episode in episodes {
        let row = EpisodeRow::of(&episode);
        let (event_id, void_state) = match match_event(&episode, &unmatched).cloned() {
            None => {
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, opened_submission_id, last_seen_at, closed_at, \
                         closed_submission_id, close_mode, closed_by, state, division, team) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING id",
                        &[
                            &device_id,
                            &item_id,
                            &item_name,
                            &row.opened_at,
                            &episode.opened_submission_id,
                            &row.last_seen_at,
                            &row.closed_at,
                            &episode.closed_submission_id,
                            &episode.close_mode,
                            &episode.closed_by,
                            &row.state,
                            &episode.division,
                            &episode.team,
                        ],
                    )?
                    .get(0);
                opened += 1;
                (id, String::new())
            }
            Some(kept) => {
                unmatched.remove(&kept.id);
                // 没变化的事件不写（工单 #65）：老设备一项几百条旧事件，逐条原样改写一遍既占写锁又产生一堆废行
                tx.execute(
                    "UPDATE abnormal_events SET opened_at=$1, opened_submission_id=$2, last_seen_at=$3, closed_at=$4, closed_submission_id=$5, \
                     close_mode=$6, closed_by=$7, state=$8 WHERE id=$9 \
                       AND (opened_at, opened_submission_id, last_seen_at, closed_at, closed_submission_id, close_mode, closed_by, state) \
                         IS DISTINCT FROM ($1, $2, $3, $4, $5, $6, $7, $8)",
                    &[
                        &row.opened_at,
                        &episode.opened_submission_id,
                        &row.last_seen_at,
                        &row.closed_at,
                        &episode.closed_submission_id,
                        &episode.close_mode,
                        &episode.closed_by,
                        &row.state,
                        &kept.id,
                    ],
                )?;
                let carry = plan_manual_carry(&kept, &episode, &unmatched);
                if let Some(erp) = carry.erp_order {
                    tx.execute("UPDATE abnormal_events SET erp_order=$1 WHERE id=$2", &[&erp, &kept.id])?;
                }
                if let Some((note, by, at, released)) = carry.dispute {
                    tx.execute(
                        "UPDATE abnormal_events SET dispute_hold=1, dispute_note=$1, dispute_set_by=$2, dispute_set_at=$3, dispute_released_at=$4 WHERE id=$5",
                        &[&note, &by, &at, &released, &kept.id],
                    )?;
                }
                (kept.id, kept.void_state)
            }
        };
        if let Some((moment, note)) = &episode.void_request {
            if void_state.is_empty() {
                tx.execute(
                    "UPDATE abnormal_events SET void_state='pending', void_requested_at=$1, void_note=$2 WHERE id=$3 AND void_state=''",
                    &[&moment_text(moment), note, &event_id],
                )?;
            }
        }
    }
    for event in unmatched.values() {
        tx.execute("UPDATE abnormal_events SET state='retracted' WHERE id=$1", &[&event.id])?;
        audit(tx, actor, "异常事件重算撤销", &retract_detail(device_id, item_name, event))?;
    }
    Ok((opened, unmatched.len()))
}

/// 人工关闭（设备员确认恢复，业务规格 第 4 条），随后重算（人工关闭作为一次「正常」观察保留）。
/// 先读出事件所属设备并锁设备，再做带条件的关闭（`state='open'` 才改得动）：与同设备的导入重算串行，
/// 两个人同时点「确认恢复」只有一个改得动，另一个得到「已不是进行中」。
/// 提前填写报的异常从本班上班时刻起算，上班前就确认恢复的话，关闭时刻取开始时刻：早于开始时刻的关闭在重算时算不到这条事件头上，
/// 会当场又变回「进行中」（工单 #99）。
pub fn close_manually(tx: &mut Transaction<'_>, event_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    let row = tx
        .query_opt("SELECT device_id, item_id, item_name, opened_at FROM abnormal_events WHERE id=$1", &[&event_id])?
        .ok_or_else(|| anyhow::anyhow!("没有这个异常事件"))?;
    let (device_id, item_id, item_name): (i64, i64, String) = (row.get(0), row.get(1), row.get(2));
    // 人工关闭只影响这条事件开始之后的事件链，从它的开始时刻起重算（工单 #65）
    let since = ei_core::calendar::parse_moment(row.get(3));
    lock_device(tx, device_id)?;
    // 提前填写的班次开出的事件，开始时刻是还没到的上班时刻：在那之前就确认恢复的，关闭时刻不能早于开始时刻，
    // 否则重算时这次「正常」排在「异常」前面，事件一到上班又开了
    let closed = update_one(
        tx,
        "UPDATE abnormal_events SET closed_at=GREATEST($1, opened_at), close_mode=$2, closed_by=$3, close_note=$4, state='closed' WHERE id=$5 AND state='open'",
        &[&now_text(), &CLOSED_BY_STAFF, &actor, &note, &event_id],
    )?;
    anyhow::ensure!(closed, "事件已不是进行中，无需关闭");
    audit(tx, actor, "确认异常恢复", &format!("事件 {event_id}「{item_name}」：{note}"))?;
    rebuild_item_events(tx, device_id, item_id, &item_name, actor, since)?;
    Ok(())
}

/// 确认误报作废（#4 第 6 条①）：带条件更新，只有待确认作废的改得动。只动这一行的作废字段，不碰事件链，不用锁设备。
pub fn void_as_false_alarm(tx: &mut Transaction<'_>, event_id: i64, actor: &str, note: &str) -> anyhow::Result<()> {
    let changed = update_one(
        tx,
        "UPDATE abnormal_events SET void_state='voided', voided_by=$1, voided_at=$2, void_note=COALESCE(void_note,'') || '；确认：' || $3 \
         WHERE id=$4 AND void_state='pending'",
        &[&actor, &now_text(), &note, &event_id],
    )?;
    anyhow::ensure!(changed, "该事件不在待确认作废列表里");
    audit(tx, actor, "异常事件误报作废", &format!("事件 {event_id}：{note}"))?;
    Ok(())
}

/// 补录 ERP 维修单号（选填，业务规格 第 4 条）。只动这一行的单号字段，重算对位时原地保留。
pub fn set_erp_order(tx: &mut Transaction<'_>, event_id: i64, order: &str, actor: &str) -> anyhow::Result<()> {
    tx.execute("UPDATE abnormal_events SET erp_order=$1 WHERE id=$2", &[&order.trim(), &event_id])?;
    audit(tx, actor, "补录 ERP 单号", &format!("事件 {event_id}：{}", order.trim()))?;
    Ok(())
}

#[cfg(test)]
mod tests;
