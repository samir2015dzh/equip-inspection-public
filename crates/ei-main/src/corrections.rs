//! 跨班后台更正、「有疑问」标记（主系统，内网；业务规格 第 5 条，#4 第 2 条，#10 第 2 条；#20 三期「审计」块）。
//!
//! 在双端架构里的位置：退回机制取消后（操作者无账号，退回单触达不了本人），跨班后发现记录填错，由内网后台直接更正——
//! 本模块是主系统里唯一能改已有点检记录内容的地方，页面入口在记录详情页（web/pages_audit.rs）。与 Python
//! main/corrections.py 逐条同口径：
//!   ① 本班内（含班后迟交护栏内）操作者扫码自改，生成新版本（采集端）；后台不插手，避免两边同时改同一班次；
//!   ② 迟交护栏过后，事业部设备员（本事业部）/设备部门/管理员可在后台更正：生成一个新版本（来源「后台更正」），
//!      原值/新值/更正人/原因全部留痕（record_corrections，只追加），旧版本全部保留（版本链），月度矩阵上该格
//!      照旧带「被修改过」标记；班次时效仍以操作者第 1 份提交为准，更正版本不参与时效判定（ledger 只认采集端来源）；
//!   ③ 设备员对存疑记录可打「有疑问」标记 + 备注，供复核跟进，不阻塞任何统计；
//!   ④ 更正涉及「正常↔异常」时，该点检项的异常事件链按业务时间整体重算（events::rebuild_item_events 以最后一次
//!      更正为准）；把「异常」改回「正常」的同时重置该班次的复核状态（#4 第 9 条）。「以更正版为准」只对被更正过的项
//!      成立（工单 #76②，业务规格 第 4 条）：这次没改、此前也没被更正过的项，更正版里只是照抄底版，事件链仍按
//!      采集端各版的真实先后来算，重算结果与更正前相同（口径与「被更正过」的定义见 events 模块说明与 `item_corrected_column`）；
//!   ⑤ 禁止后台凭空补录：只能更正已有记录；已判漏检的班次没有记录可改，只能走事后补报；
//!   ⑥ 点检月封账后原记录锁定，后台更正被拒绝，只能由设备部门/管理员提交「期后修订单」（汇总包块实现入口，
//!      复用本模块的 `apply_correction`，kind 传 `KIND_POST_CLOSE_REVISION`，会另记一条期后调整说明）；
//!   ⑦ #10 第 2 条：更正版本沿用原记录固化的模板版本，数值超限按【原记录固化的阈值与开闭】重判——
//!      更正的是「当时填错了」，判定标准仍是当时那一版，不用现行模板。

use crate::events::rebuild_item_events;
use crate::monthly_package::{ensure_month_open, record_month_change};
use crate::store::{audit, now_text, random_hex};
use ei_core::calendar::{FactoryTime, Shift, parse_date, shift_times};
use ei_core::item_rules::{FillKind, ItemRule, NormalRange, Status, judge_status, value_out_of_range};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

/// 更正种类：后台更正（record_corrections.kind，同时是新版本的 submissions.source）。
pub const KIND_BACKEND_CORRECTION: &str = "后台更正";
/// 更正种类：期后修订（封账后的唯一修改通道，入口在汇总包块）。
pub const KIND_POST_CLOSE_REVISION: &str = "期后修订";
/// 更正版本的时效键（submissions.timing）：不参与班次时效判定（与 Python TIMING_CORRECTION 同名）。
pub const TIMING_CORRECTION: &str = "correction";
/// 更正版本的时效中文名。
pub const TIMING_CORRECTION_NAME: &str = "后台更正";
/// 实测值最多保留的字数（与采集端、导入同口径）。
const VALUE_MAX_CHARS: usize = 50;
/// 说明 / 原因 / 疑问内容最多保留的字数。
const NOTE_MAX_CHARS: usize = 300;

/// 时效键 → 中文名：采集端时效认不出的，更正版本显示「后台更正」，其余原样。
pub fn timing_name(key: &str) -> String {
    match ei_core::calendar::Timing::from_key(key) {
        Some(timing) => timing.name().to_string(),
        None if key == TIMING_CORRECTION => TIMING_CORRECTION_NAME.to_string(),
        None => key.to_string(),
    }
}

/// 不允许这次更正 / 标记（本班内、已封账、没有改动、没写原因等），文字直接展示给操作人。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionRefused(pub String);

impl std::fmt::Display for CorrectionRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CorrectionRefused {}

fn refuse<T>(text: impl Into<String>) -> anyhow::Result<T> {
    Err(CorrectionRefused(text.into()).into())
}

/// 更正表单里一个点检项的新值。
#[derive(Debug, Clone, PartialEq)]
pub struct ItemInput {
    pub status: Status,
    pub value: String,
    pub note: String,
}

/// 被更正版本的头信息（判时间窗口与写留痕用）。
#[derive(Debug, Clone)]
pub struct SubmissionHead {
    pub id: i64,
    pub device_id: i64,
    pub biz_date: String,
    pub shift_key: String,
    pub record_state: String,
    pub template_version: Option<i64>,
}

/// 读一条记录的头信息；不存在返回 None。
pub fn submission_head(connection: &Connection, submission_id: i64) -> rusqlite::Result<Option<SubmissionHead>> {
    connection
        .query_row(
            "SELECT id, device_id, biz_date, shift_key, record_state, template_version FROM submissions WHERE id=?",
            [submission_id],
            |row| {
                Ok(SubmissionHead {
                    id: row.get(0)?,
                    device_id: row.get(1)?,
                    biz_date: row.get(2)?,
                    shift_key: row.get(3)?,
                    record_state: row.get(4)?,
                    template_version: row.get(5)?,
                })
            },
        )
        .optional()
}

/// 这条记录现在能否走后台更正：返回不能的原因（直接展示），能则返回 None。
/// 规则：只能以当前版为底；本班（含班后迟交护栏）内由操作者扫码自改（第①条）；点检月已封账走期后修订单（第⑥条）。
pub fn correction_window_problem(head: &SubmissionHead, now: &FactoryTime) -> Option<String> {
    if head.record_state != "current" {
        return Some("只能以当前版为底更正".into());
    }
    let (Some(day), Some(shift)) = (parse_date(&head.biz_date), Shift::from_key(&head.shift_key)) else {
        return Some("记录的日期或班次认不出，不能更正".into());
    };
    let times = shift_times(day, shift);
    if *now < times.late_guard_ends_at {
        return Some(format!(
            "本班（含班后 {} 小时迟交护栏）内由操作者扫码自改，{} 之后才能后台更正",
            (times.late_guard_ends_at - times.ends_at).num_hours(),
            times.late_guard_ends_at.format("%m-%d %H:%M")
        ));
    }
    ensure_month_open(day, now, KIND_BACKEND_CORRECTION).err()
}

/// 后台更正（第②条）：先查时间窗口，再以当前版为底生成更正版本。返回新版本 id；拒绝时 Err 是 `CorrectionRefused`。
pub fn correct_record(
    connection: &Connection,
    submission_id: i64,
    new_values: &BTreeMap<i64, ItemInput>,
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> anyhow::Result<i64> {
    let Some(head) = submission_head(connection, submission_id)? else { return refuse("记录不存在") };
    if let Some(problem) = correction_window_problem(&head, now) {
        return refuse(problem);
    }
    apply_correction(connection, &head, new_values, reason, actor, KIND_BACKEND_CORRECTION, now)
}

/// 一行原逐项结果（更正前）。
struct OldItem {
    row_id: i64,
    item_id: Option<i64>,
    item_name: String,
    status: String,
    value: String,
    note: String,
    fault_files: String,
    rule: ItemRule,
    has_range: bool,
}

/// 由固化列还原判定规则（#10 第 2 条：用原记录这一项固化的填法、阈值与开闭，不查现行模板）。
fn frozen_rule(fill_kind: Option<String>, low: Option<f64>, high: Option<f64>, low_inclusive: Option<bool>, high_inclusive: Option<bool>, unit: Option<String>) -> ItemRule {
    let range = (low.is_some() || high.is_some()).then(|| NormalRange {
        low,
        high,
        // 固化时有范围就一定写了开闭（ferry_import::frozen_columns）；万一缺失按含边界处理（最不易误判异常）
        low_inclusive: low_inclusive.unwrap_or(true),
        high_inclusive: high_inclusive.unwrap_or(true),
        unit: unit.unwrap_or_default(),
    });
    ItemRule { fill_kind: FillKind::from_key(fill_kind.as_deref().unwrap_or_default()), range }
}

fn clip(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// 「异常 5（说明）」式的一项描述（留痕里原值/新值的写法，与 Python _describe 同口径）。
fn describe(status: &str, value: &str, note: &str) -> String {
    let mut text = if status == Status::Abnormal.key() { "异常".to_string() } else { "正常".to_string() };
    if !value.is_empty() {
        text.push_str(&format!(" {value}"));
    }
    if !note.is_empty() {
        text.push_str(&format!("（{note}）"));
    }
    text
}

/// 更正计划里的一项：（原行, 新结论, 新值, 新说明, 判定依据）。
struct PlannedItem<'a> {
    item: &'a OldItem,
    status: Status,
    value: String,
    note: String,
    basis: String,
}

/// 逐项比对、超限重判后的更正计划（SQLite 版与 PostgreSQL 版共用，写库前算好；算不出就拒绝，库里什么都不写）。
struct CorrectionPlan<'a> {
    /// 「点检项：原值 → 新值」
    changes: Vec<String>,
    /// 由异常改回正常的项名（要重置该班次复核状态）
    flipped_to_normal: Vec<String>,
    rows: Vec<PlannedItem<'a>>,
}

/// 第②⑦条：按原记录固化的阈值与开闭重判，算出逐项新值与留痕文字；没有任何改动或数值不是数字时拒绝。
fn plan_correction<'a>(head: &SubmissionHead, old_items: &'a [OldItem], new_values: &BTreeMap<i64, ItemInput>, kind: &str) -> anyhow::Result<CorrectionPlan<'a>> {
    let template_version = head.template_version.map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    let mut changes = Vec::new();
    let mut flipped_to_normal = Vec::new();
    let mut rows = Vec::new();
    for item in old_items {
        let wanted = item.item_id.and_then(|id| new_values.get(&id));
        let chosen = wanted.map(|w| w.status).unwrap_or(Status::from_key(&item.status));
        let value = clip(wanted.map(|w| w.value.as_str()).unwrap_or(&item.value), VALUE_MAX_CHARS);
        let note = clip(wanted.map(|w| w.note.as_str()).unwrap_or(&item.note), NOTE_MAX_CHARS);
        // 数值超出正常范围照样自动判异常（与导入同一口径），更正人不能把超限数值记成正常；
        // 阈值与开闭取原记录这一项固化的定义（#10 第 2 条：不按现行模板重算）
        if item.rule.fill_kind == FillKind::Numeric && !value.is_empty() && item.has_range && value_out_of_range(&item.rule, &value).is_none() {
            return refuse(format!("「{}」的实测值请填数字", item.item_name));
        }
        let (status, basis) = judge_status(&item.rule, chosen, &value);
        let basis = format!("{basis}（{kind}，按原记录固化的模板 v{template_version} 判定）");
        let before = describe(&item.status, &item.value, &item.note);
        let after = describe(status.key(), &value, &note);
        if before != after {
            changes.push(format!("{}：{before} → {after}", item.item_name));
            if item.status == Status::Abnormal.key() && status == Status::Normal {
                flipped_to_normal.push(item.item_name.clone());
            }
        }
        rows.push(PlannedItem { item, status, value, note, basis });
    }
    if changes.is_empty() {
        return refuse("没有任何改动，未生成更正版本");
    }
    Ok(CorrectionPlan { changes, flipped_to_normal, rows })
}

/// 仍是异常的项沿用故障照（1–3 张，#12 第 6 条）；改成正常的不再挂故障照。返回（故障照 JSON, 是否沿用）。
fn kept_fault_files(item: &OldItem, status: Status) -> (&str, bool) {
    let keep = status == Status::Abnormal && item.fault_files != "[]" && !item.fault_files.is_empty();
    (if keep { item.fault_files.as_str() } else { "[]" }, keep)
}

/// 在保存点里执行一组写入：成功则提交到外层（或自动提交），失败则整体回滚，不留半截更正。
fn in_savepoint<T>(connection: &Connection, work: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    connection.execute_batch("SAVEPOINT record_correction")?;
    match work() {
        Ok(value) => {
            connection.execute_batch("RELEASE record_correction")?;
            Ok(value)
        }
        Err(error) => {
            connection.execute_batch("ROLLBACK TO record_correction; RELEASE record_correction")?;
            Err(error)
        }
    }
}

/// 以 head（必须是该班次的当前版）为底生成一个更正版本（第②④⑥⑦条）。
///
/// new_values：{点检项编号: 新值}，没列出的项保持原值。调用方先做权限、范围与时间窗口检查（后台更正用 `correct_record`；
/// 期后修订由汇总包块查封账后调用）；本函数负责超限重判、留痕、事件链重算、复核状态重置、期后调整登记。
/// 返回新版本 id；拒绝时 Err 是 `CorrectionRefused`（库里什么都没写）。
pub fn apply_correction(
    connection: &Connection,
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
    if head.record_state != "current" {
        return refuse("只能以该班次的当前版为底更正，请回到当前版再操作");
    }
    let old_items: Vec<OldItem> = {
        let mut statement = connection.prepare(
            "SELECT id, item_id, item_name, status, value, note, fault_files, fill_kind, range_low, range_high, low_inclusive, high_inclusive, range_unit \
             FROM submission_items WHERE submission_id=? ORDER BY id",
        )?;
        statement
            .query_map([head.id], |row| {
                let low: Option<f64> = row.get(8)?;
                let high: Option<f64> = row.get(9)?;
                Ok(OldItem {
                    row_id: row.get(0)?,
                    item_id: row.get(1)?,
                    item_name: row.get(2)?,
                    status: row.get(3)?,
                    value: row.get(4)?,
                    note: row.get(5)?,
                    fault_files: row.get(6)?,
                    has_range: low.is_some() || high.is_some(),
                    rule: frozen_rule(row.get(7)?, low, high, row.get(10)?, row.get(11)?, row.get(12)?),
                })
            })?
            .collect::<Result<_, _>>()?
    };
    let plan = plan_correction(head, &old_items, new_values, kind)?;
    let CorrectionPlan { changes, flipped_to_normal, rows } = &plan;
    let shift = Shift::from_key(&head.shift_key);
    let shift_label = shift.map(|s| s.name().to_string()).unwrap_or_else(|| head.shift_key.clone());
    in_savepoint(connection, || {
        let version: i64 = connection.query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM submissions WHERE device_id=? AND biz_date=? AND shift_key=?",
            params![head.device_id, head.biz_date, head.shift_key],
            |row| row.get(0),
        )?;
        connection.execute(
            "UPDATE submissions SET record_state='superseded' WHERE device_id=? AND biz_date=? AND shift_key=? AND record_state='current'",
            params![head.device_id, head.biz_date, head.shift_key],
        )?;
        // 新版本沿用原版本的签名（操作者自报的电子签名不变）、铭牌照与证据等级、固化归属与模板版本；更正人记在留痕表里。
        // 试车标记随班次内容沿用（它说明的是这一班是试车点检，与谁更正无关）。
        let prefix = if kind == KIND_BACKEND_CORRECTION { "correction" } else { "revision" };
        let edit_reason = clip(&format!("{kind}（{actor}）：{reason}"), NOTE_MAX_CHARS);
        let stamp = now_text();
        connection.execute(
            "INSERT INTO submissions(submission_uuid, device_id, biz_date, shift_key, version, record_state, signer, received_at, timing, edit_reason, \
             discovered_at, form_opened_at, plate_file, plate_sha256, plate_average_hash, plate_exif_at, plate_inherited, evidence_level, plate_hint, \
             imported_at, source, division, team, template_id, template_version, trial_run) \
             SELECT ?, device_id, biz_date, shift_key, ?, 'current', signer, ?, ?, ?, discovered_at, form_opened_at, plate_file, plate_sha256, \
             plate_average_hash, plate_exif_at, 1, evidence_level, plate_hint, ?, ?, division, team, template_id, template_version, trial_run \
             FROM submissions WHERE id=?",
            params![format!("{prefix}-{}", random_hex(16)), version, stamp, TIMING_CORRECTION, edit_reason, stamp, kind, head.id],
        )?;
        let new_id = connection.last_insert_rowid();
        for PlannedItem { item, status, value, note, basis } in rows {
            let (fault_files, keep_faults) = kept_fault_files(item, *status);
            connection.execute(
                "INSERT INTO submission_items(submission_id, item_id, item_name, status, value, note, fault_files, fault_inherited, misfiled, \
                 fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, judge_basis) \
                 SELECT ?, item_id, item_name, ?, ?, ?, ?, ?, 0, fill_kind, standard, range_low, range_high, low_inclusive, high_inclusive, range_unit, ? \
                 FROM submission_items WHERE id=?",
                params![new_id, status.key(), value, note, fault_files, keep_faults, basis, item.row_id],
            )?;
        }
        connection.execute(
            "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
             VALUES (?,?,?,?,?,?,?,?,?,?)",
            params![new_id, head.id, head.device_id, head.biz_date, head.shift_key, kind, actor, reason, stamp, changes.join("\n")],
        )?;
        let label = format!("{} {shift_label}", head.biz_date);
        audit(connection, actor, kind, &format!("设备 {} {label} 第 {version} 版：{}；原因：{reason}", head.device_id, changes.join("；")))?;
        // 第④条：重算该记录各点检项的事件链；整链重算，被更正过的项以最后一次更正为准。
        // 没被更正过的项一并重算省得漏：它的观察序列没变（更正版不算它的观察，工单 #76②），重算结果与更正前相同
        for PlannedItem { item, .. } in rows {
            if let Some(item_id) = item.item_id {
                rebuild_item_events(connection, head.device_id, item_id, &item.item_name, actor, None)?;
            }
        }
        if let (false, Some(shift)) = (flipped_to_normal.is_empty(), shift) {
            crate::ferry_import::reset_shift_review(
                connection,
                head.device_id,
                &head.biz_date,
                shift,
                new_id,
                &format!("{kind}把「{}」由异常改回正常", flipped_to_normal.join("、")),
            )?;
        }
        if kind == KIND_POST_CLOSE_REVISION {
            if let Some(day) = parse_date(&head.biz_date) {
                record_month_change(
                    connection,
                    day,
                    "期后修订单",
                    &format!("设备 {} {label}：{}；原因：{reason}", head.device_id, changes.join("；")),
                    actor,
                    now,
                )?;
            }
        }
        Ok(new_id)
    })
}

// ---------------------------------------------------------------- 「有疑问」标记（第③条）

/// 对一条记录标「有疑问」+ 说明（不阻塞任何统计，留痕）。返回疑问 id。
pub fn raise_query(connection: &Connection, head: &SubmissionHead, note: &str, actor: &str) -> anyhow::Result<i64> {
    let note = clip(note, NOTE_MAX_CHARS);
    if note.is_empty() {
        return refuse("请写一句疑问内容（如：数值与上一班差异太大，请班组长核实）");
    }
    connection.execute(
        "INSERT INTO record_queries(submission_id, device_id, note, raised_by, raised_at) VALUES (?,?,?,?,?)",
        params![head.id, head.device_id, note, actor, now_text()],
    )?;
    let query_id = connection.last_insert_rowid();
    let shift = Shift::from_key(&head.shift_key).map(|s| s.name().to_string()).unwrap_or_else(|| head.shift_key.clone());
    audit(connection, actor, "标记有疑问", &format!("设备 {} {} {shift}：{note}", head.device_id, head.biz_date))?;
    Ok(query_id)
}

/// 跟进一条疑问（写跟进结论，只能写一次；留痕）。
pub fn resolve_query(connection: &Connection, query_id: i64, resolution: &str, actor: &str) -> anyhow::Result<()> {
    let resolution = clip(resolution, NOTE_MAX_CHARS);
    if resolution.is_empty() {
        return refuse("请写一句跟进结论");
    }
    let changed = connection.execute(
        "UPDATE record_queries SET resolved_by=?, resolved_at=?, resolution=? WHERE id=? AND resolved_at IS NULL",
        params![actor, now_text(), resolution, query_id],
    )?;
    if changed == 0 {
        return refuse("这条疑问已经跟进过了");
    }
    audit(connection, actor, "疑问已跟进", &format!("疑问 {query_id}：{resolution}"))?;
    Ok(())
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
