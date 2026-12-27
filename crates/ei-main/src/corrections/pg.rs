//! 跨班后台更正、「有疑问」标记的 PostgreSQL 版（工单 #43）。
//!
//! 口径见 业务规格 第 5 条、#4 第 2 条；逐项比对与超限重判用上一级的同一份（`super::plan_correction`）。
//! 并发口径（#43 范围）：疑问跟进是「只补写一次」的条件更新，两人同时跟进只成一份、后到的明确拒绝。
//! 生成更正版本（apply_correction）：事务第一步锁设备，锁下重读底版仍是当前版才生成（两人同时以同一版为底更正只成一份，
//! 后到的明确拒绝）；版本号在锁下取；底版改「已被替代」用条件更新并核对行数；事件链重算（#42 `events::pg`）与
//! 复核状态重置（#42 `ferry_import::pg::reset_shift_review`）都在同一把设备锁下。

use super::{
    CorrectionPlan, CorrectionRefused, ItemInput, KIND_BACKEND_CORRECTION, KIND_POST_CLOSE_REVISION, NOTE_MAX_CHARS, OldItem, PlannedItem, SubmissionHead,
    TIMING_CORRECTION, clip, frozen_rule, kept_fault_files, plan_correction,
};
use crate::store::random_hex;
use ei_core::calendar::{FactoryTime, parse_date};
use std::collections::BTreeMap;
use crate::store::now_text;
use crate::store::pg::audit;
use ei_core::calendar::Shift;
use postgres::{GenericClient, Transaction};

fn refuse<T>(text: impl Into<String>) -> anyhow::Result<T> {
    Err(CorrectionRefused(text.into()).into())
}

/// 读一条记录的头信息；不存在返回 None。
pub fn submission_head(db: &mut impl GenericClient, submission_id: i64) -> anyhow::Result<Option<SubmissionHead>> {
    let Some(row) = db.query_opt("SELECT id, device_id, biz_date, shift_key, record_state, template_version FROM submissions WHERE id=$1", &[&submission_id])? else {
        return Ok(None);
    };
    Ok(Some(SubmissionHead {
        id: row.try_get(0)?,
        device_id: row.try_get(1)?,
        biz_date: row.try_get(2)?,
        shift_key: row.try_get(3)?,
        record_state: row.try_get(4)?,
        template_version: row.try_get(5)?,
    }))
}

/// 对一条记录标「有疑问」+ 说明（不阻塞任何统计，留痕）。返回疑问 id。不碰点检账与事件链，不锁设备。
pub fn raise_query(tx: &mut Transaction<'_>, head: &SubmissionHead, note: &str, actor: &str) -> anyhow::Result<i64> {
    let note = clip(note, NOTE_MAX_CHARS);
    if note.is_empty() {
        return refuse("请写一句疑问内容（如：数值与上一班差异太大，请班组长核实）");
    }
    let query_id: i64 = tx
        .query_one(
            "INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at) VALUES ($1,$2,$3,$4,$5) RETURNING id",
            &[&head.id, &head.device_id, &note, &actor, &now_text()],
        )?
        .try_get(0)?;
    let shift = Shift::from_key(&head.shift_key).map(|s| s.name().to_string()).unwrap_or_else(|| head.shift_key.clone());
    audit(tx, actor, "标记有疑问", &format!("设备 {} {} {shift}：{note}", head.device_id, head.biz_date))?;
    Ok(query_id)
}

/// 跟进一条疑问（写跟进结论，只能写一次；留痕）。条件更新：已跟进过的行数为 0，拒绝。
pub fn resolve_query(tx: &mut Transaction<'_>, query_id: i64, resolution: &str, actor: &str) -> anyhow::Result<()> {
    let resolution = clip(resolution, NOTE_MAX_CHARS);
    if resolution.is_empty() {
        return refuse("请写一句跟进结论");
    }
    let changed = tx.execute(
        "UPDATE record_queries SET resolved_by=$1, resolved_at=$2, resolution=$3 WHERE id=$4 AND resolved_at IS NULL",
        &[&actor, &now_text(), &resolution, &query_id],
    )?;
    if changed == 0 {
        return refuse("这条疑问已经跟进过了");
    }
    audit(tx, actor, "疑问已跟进", &format!("疑问 {query_id}：{resolution}"))?;
    Ok(())
}

/// 后台更正（#4 第 2 条②）：先查时间窗口，再以当前版为底生成更正版本。返回新版本 id；拒绝时 Err 是 `CorrectionRefused`。
pub fn correct_record(
    tx: &mut Transaction<'_>,
    submission_id: i64,
    new_values: &BTreeMap<i64, ItemInput>,
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<i64> {
    let Some(head) = submission_head(tx, submission_id)? else { return refuse("记录不存在") };
    if let Some(problem) = super::correction_window_problem(&head, now) {
        return refuse(problem);
    }
    apply_correction(tx, &head, new_values, reason, actor, KIND_BACKEND_CORRECTION, now)
}

/// 这一班的观察最早可能落在什么时刻：上班时刻；填过「实际发现时间」的以更早的为准（发现时间不限在班内）。
/// 班次认不出来时返回 None，调用方按整链重算。
fn shift_observed_from(tx: &mut Transaction<'_>, head: &SubmissionHead, shift: Option<Shift>) -> anyhow::Result<Option<FactoryTime>> {
    let (Some(shift), Some(day)) = (shift, parse_date(&head.biz_date)) else { return Ok(None) };
    let starts_at = ei_core::calendar::shift_times(day, shift).starts_at;
    let discovered = tx.query(
        "SELECT discovered_at FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND discovered_at IS NOT NULL",
        &[&head.device_id, &head.biz_date, &head.shift_key],
    )?;
    let earliest = discovered.iter().filter_map(|row| ei_core::calendar::parse_moment(row.get(0))).min();
    Ok(Some(earliest.map_or(starts_at, |moment| moment.min(starts_at))))
}

/// 以当前版为底生成更正版本（#4 第 2 条②④⑥⑦：原值/新值/更正人/原因全部留痕，异常改回正常重置复核，
/// 期后修订登记到点检月汇总包的变更里）。返回新版本的记录 id。只在 `pg::write_tx` 的事务体里调。
/// new_values：{点检项编号: 新值}，没列出的项保持原值。调用方先做权限、范围与时间窗口检查（后台更正用 [`correct_record`]；
/// 期后修订由汇总包块查封账后调用）；本函数负责超限重判、留痕、事件链重算、复核状态重置、期后调整登记。
pub fn apply_correction(
    tx: &mut Transaction<'_>,
    head: &SubmissionHead,
    new_values: &BTreeMap<i64, ItemInput>,
    reason: &str,
    actor: &str,
    kind: &str,
    now: &FactoryTime,
) -> anyhow::Result<i64> {
    let reason = clip(reason, NOTE_MAX_CHARS);
    if reason.is_empty() {
        return refuse("请填写更正原因（原值/新值/更正人/原因全部留痕）");
    }
    // 第一步锁设备：同一台设备的导入、更正、事件链重算由这把锁串行
    crate::pg::lock_device(tx, head.device_id)?;
    // 锁下重读底版状态：调用方手里的 head 可能是锁前读的（别人刚以同一版为底更正过）
    let state: Option<String> = tx.query_opt("SELECT record_state FROM submissions WHERE id=$1", &[&head.id])?.map(|r| r.get(0));
    if state.as_deref() != Some("current") {
        return refuse("只能以该班次的当前版为底更正，请回到当前版再操作");
    }
    let old_items: Vec<OldItem> = tx
        .query(
            "SELECT id, item_id, item_name, status, value, note, fault_files, fill_kind, range_low, range_high, low_inclusive, high_inclusive, range_unit \
             FROM submission_items WHERE submission_id=$1 ORDER BY id",
            &[&head.id],
        )?
        .iter()
        .map(|row| -> anyhow::Result<OldItem> {
            let low: Option<f64> = row.try_get(8)?;
            let high: Option<f64> = row.try_get(9)?;
            let flag = |index: usize| -> anyhow::Result<Option<bool>> { Ok(row.try_get::<_, Option<i64>>(index)?.map(|v| v != 0)) };
            Ok(OldItem {
                row_id: row.try_get(0)?,
                item_id: row.try_get(1)?,
                item_name: row.try_get(2)?,
                status: row.try_get(3)?,
                value: row.try_get(4)?,
                note: row.try_get(5)?,
                fault_files: row.try_get(6)?,
                has_range: low.is_some() || high.is_some(),
                rule: frozen_rule(row.try_get(7)?, low, high, flag(10)?, flag(11)?, row.try_get(12)?),
            })
        })
        .collect::<anyhow::Result<_>>()?;
    let current = SubmissionHead { record_state: "current".into(), ..head.clone() };
    let plan = plan_correction(&current, &old_items, new_values, kind)?;
    let CorrectionPlan { changes, flipped_to_normal, rows } = &plan;
    let shift = Shift::from_key(&head.shift_key);
    let shift_label = shift.map(|s| s.name().to_string()).unwrap_or_else(|| head.shift_key.clone());
    let version: i64 = tx
        .query_one(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM submissions WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3",
            &[&head.device_id, &head.biz_date, &head.shift_key],
        )?
        .try_get(0)?;
    let superseded = tx.execute(
        "UPDATE submissions SET record_state='superseded' WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3 AND record_state='current'",
        &[&head.device_id, &head.biz_date, &head.shift_key],
    )?;
    anyhow::ensure!(superseded == 1, "设备 {} {} {} 的当前版不止一条（{superseded}），数据异常", head.device_id, head.biz_date, head.shift_key);
    // 新版本沿用原版本的签名、铭牌照与证据等级、固化归属与模板版本、试车标记；更正人记在留痕表里
    let prefix = if kind == KIND_BACKEND_CORRECTION { "correction" } else { "revision" };
    let edit_reason = clip(&format!("{kind}（{actor}）：{reason}"), NOTE_MAX_CHARS);
    let stamp = now_text();
    let new_id: i64 = tx
        .query_one(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, edit_reason, \
             discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash, plate_exif_at, plate_inherited, evidence_level, plate_hint, \
             imported_at, source, division, team, template_id, template_version, trial_run) \
             SELECT $1, device_id, biz_date, shift_key, $2, 'current', signer, $3, $4, $5, discovered_at, form_opened_at, plate_file, plate_sha256, \
             plate_average_hash, plate_exif_at, 1, evidence_level, plate_hint, $3, $6, division, team, template_id, template_version, trial_run \
             FROM submissions WHERE id=$7 RETURNING id",
            &[&format!("{prefix}-{}", random_hex(16)), &version, &stamp, &TIMING_CORRECTION, &edit_reason, &kind, &head.id],
        )?
        .try_get(0)?;
    for PlannedItem { item, status, value, note, basis } in rows {
        let (fault_files, keep_faults) = kept_fault_files(item, *status);
        tx.execute(
            "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fault_inherited, misfiled, \
             fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, judge_basis) \
             SELECT $1, item_id, item_name, $2, $3, $4, $5, $6, 0, fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, $7 \
             FROM submission_items WHERE id=$8",
            &[&new_id, &status.key(), value, note, &fault_files, &(keep_faults as i64), basis, &item.row_id],
        )?;
    }
    tx.execute(
        "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
        &[&new_id, &head.id, &head.device_id, &head.biz_date, &head.shift_key, &kind, &actor, &reason, &stamp, &changes.join("\n")],
    )?;
    let label = format!("{} {shift_label}", head.biz_date);
    audit(tx, actor, kind, &format!("设备 {} {label} 第 {version} 版：{}；原因：{reason}", head.device_id, changes.join("；")))?;
    // 重算该记录各点检项的事件链，被更正过的项以最后一次更正为准；已在设备锁下。
    // 没被更正过的项（这次没改、本班此前的更正也没改过）观察序列没变——更正版不算它的观察（工单 #76②，业务规格 第 4 条），
    // 重算结果与更正前相同、不写库；一并重算是为了不在这里另判一遍「哪些项被更正过」（判定只在 events 的观察查询一处）。
    // 工单 #65（第 11 条）：更正只改这一班的观察，从这一班的最早观察时刻起重算就够，不必整链重放（老设备整链要几百毫秒，都占着写锁）；
    // 结果与整链重算一致由用例「更正按窗口重算与整链重算结果一致」守住。
    let since = shift_observed_from(tx, head, shift)?;
    for PlannedItem { item, .. } in rows {
        if let Some(item_id) = item.item_id {
            crate::events::pg::rebuild_item_events(tx, head.device_id, item_id, &item.item_name, actor, since)?;
        }
    }
    if let (false, Some(shift)) = (flipped_to_normal.is_empty(), shift) {
        crate::ferry_import::pg::reset_shift_review(
            tx,
            head.device_id,
            &head.biz_date,
            shift,
            new_id,
            &format!("{kind}把「{}」由异常改回正常", flipped_to_normal.join("、")),
        )?;
    }
    if kind == KIND_POST_CLOSE_REVISION {
        if let Some(day) = parse_date(&head.biz_date) {
            crate::monthly_package::pg::record_month_change(
                tx,
                day,
                crate::monthly_package::ADJUSTMENT_REVISION,
                &format!("设备 {} {label}：{}；原因：{reason}", head.device_id, changes.join("；")),
                actor,
                now,
            )?;
        }
    }
    Ok(new_id)
}
