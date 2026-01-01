//! 设备治理批量动作（主系统，内网；#20 三期「devgov」块）：批量免检申报与提前终止、后台批量申报例外、事后补报与
//! 补报超限通知、批量设应检班次与批量归属班组、名单导入错误行与设备名单 Excel 导出。
//!
//! 在双端架构里的位置：都是内网后台的「一次动很多台」入口。判定引擎（ledger.rs）按「设备 × 班次」读 shift_exceptions
//! （只读 revoked_at 为空的），本模块只是一次生成/撤销很多条，判定口径不变：批量生成的免检照常被采用，被提前终止
//! （标撤销留档）的不再被采用。页面在 web/pages_devgov.rs。行为以 Python 版 main/exemption_batches.py、main/backfill.py、
//! main/views_review.py（班次例外）、main/views_admin.py（批量设置、导入错误行）为标尺逐条移植。
//!
//! 口径要点：
//!   - 批量免检（#11 第 4 条，业务规格 第 8 条②、第 10 条「全厂性停工走例外批量申报」）：按全厂（账号范围）/事业部/班组/
//!     多选设备 + 起止班次一键生成，记批次号；只能申报尚未结束的班次（已结束的走事后补报）；与逐条申报并存（#11 裁定⑤）。
//!   - 提前终止：按整批或批次内某台设备，自所选未结束班次（含）起撤销，被撤销的例外不删、标 revoked_* 留档；
//!     已结束的班次不追溯改写（业务规格 第 9 条原则）。批次与终止记录进只追加留痕表。
//!   - 事后补报（#4 第 3 条，Q8）：只针对已结束的班次；一次提交的多个班次任一不能补报则整批不生效（原子）；
//!     补报截止为该点检月封账前（monthly_package::ensure_month_open）；单台设备一个点检月内达到阈值进系统内通知，去重键防重复。
//!   - 批量设应检班次（业务规格 第 9 条）：按事业部/类别/模板/班组/多选设备，只对生效日（含）之后生效、不追溯。

use crate::devices::{self, Device};
use crate::ledger::{EXCEPTION_SOURCE_BACKEND, EXCEPTION_SOURCE_BACKFILL, ShiftLedger, ShiftState, overturn_verdict};
use crate::store::{audit, now_text, notify};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, days_between, inspection_month_of, neighbor_shift, shift_plan_names, shift_times};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// 一次批量免检最多覆盖的天数：春节停工一般 1–3 周；与后台批量申报同一上限，防手滑一次免检一整年（同 Python MAX_BATCH_DAYS）。
pub const MAX_BATCH_DAYS: i64 = 31;
/// 后台「多台 × 多天 × 多班」批量申报例外一次最多覆盖的天数（同 Python views_review.MAX_EXCEPTION_DAYS）。
pub const MAX_EXCEPTION_DAYS: i64 = 31;
/// 单台设备一个点检月内事后补报达到这个次数就通知设备管理部门复核（#4 第 3 条③，Q8；维护方拟定默认 3 次）。
/// 同 Python backfill.BACKFILL_ALERT_THRESHOLD：环境变量 BACKFILL_ALERT_THRESHOLD 可配，取值为任意整数（Python 不设上下限，
/// ≤1 即每次补报都通知），不设时取默认值。只读 API 的补报统计「超阈值」标记用的也是它。
pub const BACKFILL_ALERT_THRESHOLD_DEFAULT: i64 = 3;
/// 补报超限通知阈值的环境变量名（与 Python 同名）。
pub const BACKFILL_ALERT_THRESHOLD_ENV: &str = "BACKFILL_ALERT_THRESHOLD";

/// 当前生效的事后补报超限通知阈值（读环境变量 BACKFILL_ALERT_THRESHOLD，见 backfill_alert_threshold_from）。
pub fn backfill_alert_threshold() -> i64 {
    backfill_alert_threshold_from(std::env::var(BACKFILL_ALERT_THRESHOLD_ENV).ok().as_deref())
}

/// 由环境变量原值得出阈值：不设取默认 3；设了按整数解析（同 Python int()，允许首尾空白）。
/// Python 遇到非整数会在启动时直接报错退出；Rust 版不让主系统因此起不来，非整数按默认值处理。
pub fn backfill_alert_threshold_from(raw: Option<&str>) -> i64 {
    raw.and_then(|value| value.trim().parse().ok()).unwrap_or(BACKFILL_ALERT_THRESHOLD_DEFAULT)
}
/// 例外事由最多保留 200 字：与采集端申报经摆渡导入时的截断同一上限，也与后台各处「一句话说明」口径一致；
/// 只防异常长文本撑大清单与导出，不是业务规则（同 Python backfill.REASON_MAX_CHARS）。
pub const REASON_MAX_CHARS: usize = 200;
/// 多选设备范围写进批次说明时最多列出的设备编号个数，再多以「…」收尾（同 Python）。
const SCOPE_TEXT_MAX_CODES: usize = 20;
/// 批次概览最多列出的批次数（新的在前，同 Python batch_overview 的 LIMIT 50）。
const OVERVIEW_MAX_BATCHES: i64 = 50;

/// 班次例外原因（业务规格 第 8 条②，与采集端一致；后台多一个「全厂性停工」），选「其他」须写明。
pub const EXCEPTION_REASONS: [&str; 5] = ["本班未开机", "停机维修", "操作者请假无人替", "全厂性停工", "其他"];

/// 批量范围：全厂（账号范围内全部在用设备）。
pub const SCOPE_ALL: &str = "all";
/// 批量范围：事业部。
pub const SCOPE_DIVISION: &str = "division";
/// 批量范围：班组。
pub const SCOPE_TEAM: &str = "team";
/// 批量范围：多选设备。
pub const SCOPE_DEVICES: &str = "devices";
/// 批量范围：设备类别（只用于批量设应检班次/班组）。
pub const SCOPE_CATEGORY: &str = "category";
/// 批量范围：绑定模板（只用于批量设应检班次/班组）。
pub const SCOPE_TEMPLATE: &str = "template";

/// 范围种类的中文名。
pub fn scope_name(kind: &str) -> &'static str {
    match kind {
        SCOPE_ALL => "全厂（账号范围内全部在用设备）",
        SCOPE_DIVISION => "事业部",
        SCOPE_TEAM => "班组",
        SCOPE_CATEGORY => "设备类别",
        SCOPE_TEMPLATE => "模板",
        _ => "多选设备",
    }
}

/// 本块的库迁移（第 6 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
ALTER TABLE shift_exceptions ADD COLUMN batch_id INTEGER;      -- 批量免检批次号（逐条申报为空，#11 第 4 条）
ALTER TABLE shift_exceptions ADD COLUMN revoked_by TEXT;       -- 撤销人（提前终止时记，原例外不删）
ALTER TABLE shift_exceptions ADD COLUMN revoke_note TEXT;      -- 撤销说明
CREATE INDEX idx_exceptions_batch ON shift_exceptions(batch_id);
CREATE TABLE exemption_batches(              -- 批量免检批次（#11 第 4 条，只追加）
    id INTEGER PRIMARY KEY,
    scope_kind TEXT NOT NULL,               -- all / division / team / devices
    scope_text TEXT NOT NULL,               -- 范围说明（事业部名、班组、设备编号清单）
    first_date TEXT NOT NULL, first_shift TEXT NOT NULL,   -- 起班次（含）
    last_date TEXT NOT NULL, last_shift TEXT NOT NULL,     -- 止班次（含）
    reason TEXT NOT NULL,
    device_count INTEGER NOT NULL,          -- 范围内在用设备台数
    shift_count INTEGER NOT NULL,           -- 实际生成的免检条数（已有例外的不重复生成）
    skipped_count INTEGER NOT NULL,         -- 已有例外跳过的条数
    created_by TEXT NOT NULL, created_at TEXT NOT NULL
);
CREATE TABLE exemption_terminations(         -- 批量免检提前终止（#11 第 4 条，只追加）
    id INTEGER PRIMARY KEY,
    batch_id INTEGER NOT NULL REFERENCES exemption_batches(id),
    device_id INTEGER,                      -- 为空 = 整批终止
    from_date TEXT NOT NULL, from_shift TEXT NOT NULL,     -- 自此班次（含）起恢复应检
    revoked_count INTEGER NOT NULL, note TEXT NOT NULL,
    terminated_by TEXT NOT NULL, terminated_at TEXT NOT NULL
);
CREATE TRIGGER exemption_batches_no_update BEFORE UPDATE ON exemption_batches
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER exemption_batches_no_delete BEFORE DELETE ON exemption_batches
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER exemption_terminations_no_update BEFORE UPDATE ON exemption_terminations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER exemption_terminations_no_delete BEFORE DELETE ON exemption_terminations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
";

// ---------------------------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------------------------

/// 批量动作失败：`Refused` 是不合要求（消息给页面顶部当场显示，什么都没改）；`Database` 是库错误（页面转 500）。
#[derive(Debug)]
pub enum BatchError {
    /// 不合要求（规则拒绝）
    Refused(String),
    /// 库错误
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for BatchError {
    fn from(error: rusqlite::Error) -> Self {
        BatchError::Database(error)
    }
}

impl std::fmt::Display for BatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BatchError::Refused(text) => f.write_str(text),
            BatchError::Database(error) => write!(f, "库错误：{error}"),
        }
    }
}

impl std::error::Error for BatchError {}

fn refuse<T>(text: impl Into<String>) -> Result<T, BatchError> {
    Err(BatchError::Refused(text.into()))
}

// ---------------------------------------------------------------------------------------------
// 共用小工具
// ---------------------------------------------------------------------------------------------

/// 「2026-12-14 早班」式的班次文字。
pub fn shift_label_text(day: NaiveDate, shift: Shift) -> String {
    format!("{day} {}", shift.name())
}

/// 表单里的原因（固定选项）+ 说明 → 完整事由（同 Python _reason_from_form）：没选或选「其他」没写明都拒绝。
pub fn compose_reason(choice: &str, detail: &str) -> Result<String, String> {
    let detail = detail.trim();
    if !EXCEPTION_REASONS.contains(&choice) {
        return Err("请选择原因".into());
    }
    if choice == "其他" && detail.is_empty() {
        return Err("选「其他」时请写明原因".into());
    }
    let full = if detail.is_empty() { choice.to_string() } else { format!("{choice}：{detail}") };
    Ok(full.chars().take(REASON_MAX_CHARS).collect())
}

/// 起止班次（含两端）之间按时刻先后的全部班次。止早于起、跨度超过 MAX_BATCH_DAYS 天都拒绝。
pub fn shifts_between(first: (NaiveDate, Shift), last: (NaiveDate, Shift)) -> Result<Vec<(NaiveDate, Shift)>, BatchError> {
    let start = shift_times(first.0, first.1).starts_at;
    let end = shift_times(last.0, last.1).starts_at;
    if end < start {
        return refuse("止班次早于起班次");
    }
    if end - start > Duration::days(MAX_BATCH_DAYS) {
        return refuse(format!("一次最多申报 {MAX_BATCH_DAYS} 天"));
    }
    let mut shifts = Vec::new();
    let mut current = first;
    while shift_times(current.0, current.1).starts_at <= end {
        shifts.push(current);
        current = neighbor_shift(current.0, current.1, 1);
    }
    Ok(shifts)
}

/// 该设备该班次是否已有有效（未撤销）的例外。
fn has_active_exception(connection: &Connection, device_id: i64, day: NaiveDate, shift: Shift) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM shift_exceptions WHERE device_id=? AND biz_date=? AND shift_key=? AND revoked_at IS NULL)",
        params![device_id, day.to_string(), shift.key()],
        |row| row.get(0),
    )
}

/// 插一条班次例外（固化申报当时的事业部/班组归属，#4 第 8 条）。
fn insert_exception(
    connection: &Connection,
    device: &Device,
    day: NaiveDate,
    shift: Shift,
    reason: &str,
    actor: &str,
    source: &str,
    batch_id: Option<i64>,
) -> rusqlite::Result<i64> {
    connection.execute(
        "INSERT INTO shift_exceptions(device_id, biz_date, shift_key, reason, declarer, declared_at, source, division, team, batch_id) \
         VALUES (?,?,?,?,?,?,?,?,?,?)",
        params![device.id, day.to_string(), shift.key(), reason, actor, now_text(), source, device.division, device.team, batch_id],
    )?;
    Ok(connection.last_insert_rowid())
}

/// 在保存点里执行：成功释放、失败整段回滚（调用方是否已开事务都成立）——批量动作「任一失败整批不生效」靠它。
fn atomically<T>(connection: &Connection, work: impl FnOnce() -> Result<T, BatchError>) -> Result<T, BatchError> {
    connection.execute_batch("SAVEPOINT devgov_batch")?;
    match work() {
        Ok(value) => {
            connection.execute_batch("RELEASE devgov_batch")?;
            Ok(value)
        }
        Err(error) => {
            connection.execute_batch("ROLLBACK TO devgov_batch; RELEASE devgov_batch")?;
            Err(error)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 批量范围
// ---------------------------------------------------------------------------------------------

/// 从账号可见的在用设备里按范围挑设备（业务规格 第 9 条批量维度；#11 第 4 条批量免检范围）。
/// 越权（别的事业部、看不见的设备）由页面在调用前按 404 处理；这里只做筛选。返回（设备, 范围说明）。
pub fn select_devices(visible: &[Device], kind: &str, value: &str, chosen_ids: &[i64], scope_label: &str) -> (Vec<Device>, String) {
    let pick = |keep: &dyn Fn(&Device) -> bool| visible.iter().filter(|d| keep(d)).cloned().collect::<Vec<_>>();
    match kind {
        SCOPE_ALL => (pick(&|_| true), format!("全厂（{scope_label}）")),
        SCOPE_DIVISION => (pick(&|d| d.division == value), format!("事业部：{value}")),
        SCOPE_TEAM => {
            let (division, team) = value.split_once('|').unwrap_or((value, ""));
            (pick(&|d| d.division == division && d.team == team && !team.is_empty()), format!("班组：{division}/{team}"))
        }
        SCOPE_CATEGORY => (pick(&|d| d.category == value), format!("类别：{value}")),
        SCOPE_TEMPLATE => (pick(&|d| d.template_id.map(|id| id.to_string()).as_deref() == Some(value)), format!("模板：{value}")),
        _ => {
            let devices = pick(&|d| chosen_ids.contains(&d.id));
            let codes: Vec<&str> = devices.iter().take(SCOPE_TEXT_MAX_CODES).map(|d| d.code.as_str()).collect();
            let more = if devices.len() > SCOPE_TEXT_MAX_CODES { "…" } else { "" };
            (devices.clone(), format!("多选设备：{}{more}", codes.join("、")))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 批量免检申报与提前终止（#11 第 4 条）
// ---------------------------------------------------------------------------------------------

/// 一次批量免检的结果。
#[derive(Debug, Clone, Serialize)]
pub struct BatchCreated {
    /// 批次号
    pub batch_id: i64,
    /// 范围内在用设备台数
    pub device_count: usize,
    /// 起止之间的班次个数
    pub shift_span: usize,
    /// 生成的免检条数
    pub created: i64,
    /// 已有例外跳过的条数
    pub skipped: i64,
}

/// 生成一批免检（规则见模块说明）。在保存点里执行，被拒绝时什么都不留。
#[allow(clippy::too_many_arguments)]
pub fn create_batch(
    connection: &Connection,
    devices: &[Device],
    scope_kind: &str,
    scope_text: &str,
    first: (NaiveDate, Shift),
    last: (NaiveDate, Shift),
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<BatchCreated, BatchError> {
    let (devices, shifts) = check_create(devices, first, last, reason, now)?;
    atomically(connection, || {
        // 先算出要生成/跳过的条数，批次行一次写定（批次表只追加，不回头改计数）
        let mut plan = Vec::new();
        let mut skipped = 0;
        for device in &devices {
            for (day, shift) in &shifts {
                if has_active_exception(connection, device.id, *day, *shift)? {
                    skipped += 1;
                } else {
                    plan.push((*device, *day, *shift));
                }
            }
        }
        let created = plan.len() as i64;
        connection.execute(
            "INSERT INTO exemption_batches(scope_kind, scope_text, first_date, first_shift, last_date, last_shift, reason, \
             device_count, shift_count, skipped_count, created_by, created_at) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                scope_kind,
                scope_text,
                first.0.to_string(),
                first.1.key(),
                last.0.to_string(),
                last.1.key(),
                reason,
                devices.len() as i64,
                created,
                skipped,
                actor,
                now_text()
            ],
        )?;
        let batch_id = connection.last_insert_rowid();
        for (device, day, shift) in plan {
            insert_exception(connection, device, day, shift, reason, actor, EXCEPTION_SOURCE_BACKEND, Some(batch_id))?;
        }
        audit(connection, actor, "批量免检申报", &create_detail(batch_id, scope_text, devices.len(), first, last, shifts.len(), created, skipped, reason))?;
        Ok(BatchCreated { batch_id, device_count: devices.len(), shift_span: shifts.len(), created, skipped })
    })
}

/// 批量免检的入参检查（两版共用，不碰库）：只留在用设备，原因必填，起止合法，不含已结束的班次。返回（在用设备, 班次）。
pub(crate) fn check_create<'a>(
    devices: &'a [Device],
    first: (NaiveDate, Shift),
    last: (NaiveDate, Shift),
    reason: &str,
    now: &FactoryTime,
) -> Result<(Vec<&'a Device>, Vec<(NaiveDate, Shift)>), BatchError> {
    let devices: Vec<&Device> = devices.iter().filter(|d| d.retired_at.is_none()).collect();
    if devices.is_empty() {
        return refuse("所选范围内没有在用设备");
    }
    if reason.trim().is_empty() {
        return refuse("请写明免检原因");
    }
    let shifts = shifts_between(first, last)?;
    // 已结束的班次不能批量免检：走「事后补报」，单独标注、分开计数（#4 第 3 条①）
    if let Some((day, shift)) = shifts.iter().find(|(day, shift)| shift_times(*day, *shift).ends_at <= *now) {
        return refuse(format!(
            "所选时段含已结束的班次（如 {}）：已结束的班次请用「事后补报」，补报会单独标注、分开计数",
            shift_label_text(*day, *shift)
        ));
    }
    Ok((devices, shifts))
}

/// 批量免检申报的留痕文字（两版共用）。
#[allow(clippy::too_many_arguments)]
fn create_detail(
    batch_id: i64,
    scope_text: &str,
    device_count: usize,
    first: (NaiveDate, Shift),
    last: (NaiveDate, Shift),
    shift_count: usize,
    created: i64,
    skipped: i64,
    reason: &str,
) -> String {
    format!(
        "批次 {batch_id}：{scope_text}，{device_count} 台 × {} ~ {}（{shift_count} 个班次），生成 {created} 条免检、已有例外跳过 {skipped} 条：{reason}",
        shift_label_text(first.0, first.1),
        shift_label_text(last.0, last.1),
    )
}

/// 批次里涉及的设备编号（去重）。
pub fn batch_device_ids(connection: &Connection, batch_id: i64) -> rusqlite::Result<Vec<i64>> {
    let mut statement = connection.prepare("SELECT DISTINCT device_id FROM shift_exceptions WHERE batch_id=? ORDER BY device_id")?;
    let rows = statement.query_map([batch_id], |row| row.get(0))?;
    rows.collect()
}

/// 批次是否存在。
pub fn batch_exists(connection: &Connection, batch_id: i64) -> rusqlite::Result<bool> {
    connection.query_row("SELECT EXISTS(SELECT 1 FROM exemption_batches WHERE id=?)", [batch_id], |row| row.get(0))
}

/// 提前终止（产线提前复工）：自 from（含）起撤销该批次（device_id 给定时只撤这一台）的免检，返回撤销条数。
/// 被撤销的例外不删，标 revoked_* 留档，判定引擎不再采用；已结束的班次不追溯改写。
pub fn terminate(
    connection: &Connection,
    batch_id: i64,
    device_id: Option<i64>,
    from: (NaiveDate, Shift),
    note: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<i64, BatchError> {
    if !batch_exists(connection, batch_id)? {
        return refuse("批次不存在");
    }
    let note = check_terminate(note, from, now)?;
    let rows: Vec<(i64, String, String)> = {
        let mut sql = "SELECT id, biz_date, shift_key FROM shift_exceptions WHERE batch_id=? AND revoked_at IS NULL".to_string();
        let mut args = vec![batch_id];
        if let Some(device_id) = device_id {
            sql.push_str(" AND device_id=?");
            args.push(device_id);
        }
        let mut statement = connection.prepare(&sql)?;
        let rows = statement.query_map(params_from_iter(args.iter()), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let targets = terminate_targets(rows, from)?;
    atomically(connection, || {
        let moment = now_text();
        let revoke_note = format!("{REVOKE_NOTE_PREFIX}{note}");
        for id in &targets {
            connection.execute(
                "UPDATE shift_exceptions SET revoked_at=?, revoked_by=?, revoke_note=? WHERE id=?",
                params![moment, actor, revoke_note, id],
            )?;
        }
        connection.execute(
            "INSERT INTO exemption_terminations(batch_id, device_id, from_date, from_shift, revoked_count, note, terminated_by, terminated_at) \
             VALUES (?,?,?,?,?,?,?,?)",
            params![batch_id, device_id, from.0.to_string(), from.1.key(), targets.len() as i64, note, actor, moment],
        )?;
        audit(connection, actor, "批量免检提前终止", &terminate_detail(batch_id, device_id, from, targets.len(), note))?;
        Ok(targets.len() as i64)
    })
}

/// 被提前终止的免检的撤销说明前缀（两版共用）。
const REVOKE_NOTE_PREFIX: &str = "批量免检提前终止：";

/// 提前终止的入参检查（两版共用）：原因必填，起点班次尚未结束。返回去掉首尾空白的原因。
fn check_terminate<'a>(note: &'a str, from: (NaiveDate, Shift), now: &FactoryTime) -> Result<&'a str, BatchError> {
    let note = note.trim();
    if note.is_empty() {
        return refuse("请写明提前终止的原因（如「产线提前复工」）");
    }
    if shift_times(from.0, from.1).ends_at <= *now {
        return refuse(format!("{} 已结束，已出结论的班次不追溯改写；请从尚未结束的班次起终止", shift_label_text(from.0, from.1)));
    }
    Ok(note)
}

/// 从（例外号, 业务日, 班次键）里挑出起点班次（含）之后的（两版共用）；一条都没有时拒绝。
fn terminate_targets(rows: Vec<(i64, String, String)>, from: (NaiveDate, Shift)) -> Result<Vec<i64>, BatchError> {
    let from_start = shift_times(from.0, from.1).starts_at;
    let targets: Vec<i64> = rows
        .into_iter()
        .filter(|(_, day, key)| match (ei_core::calendar::parse_date(day), Shift::from_key(key)) {
            (Some(day), Some(shift)) => shift_times(day, shift).starts_at >= from_start,
            _ => false,
        })
        .map(|(id, ..)| id)
        .collect();
    if targets.is_empty() {
        return refuse("自所选班次起没有可终止的免检（可能已终止过，或时段已过）");
    }
    Ok(targets)
}

/// 提前终止的留痕文字（两版共用）。
fn terminate_detail(batch_id: i64, device_id: Option<i64>, from: (NaiveDate, Shift), revoked: usize, note: &str) -> String {
    let who = match device_id {
        None => "整批".to_string(),
        Some(id) => format!("设备 device_id={id}"),
    };
    format!("批次 {batch_id}（{who}）自 {} 起恢复应检，撤销 {revoked} 条免检：{note}", shift_label_text(from.0, from.1))
}

/// 批次概览里的一台设备。
#[derive(Debug, Clone, Serialize)]
pub struct BatchDevice {
    /// 档案主键
    pub id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
}

/// 批次概览里的一次终止。
#[derive(Debug, Clone, Serialize)]
pub struct Termination {
    /// 单台终止的设备编号（整批为空）
    pub device_code: Option<String>,
    /// 自哪个班次起
    pub from_label: String,
    /// 撤销条数
    pub revoked_count: i64,
    /// 原因
    pub note: String,
    /// 终止人
    pub terminated_by: String,
    /// 终止时刻
    pub terminated_at: String,
}

/// 一个批次的概览（只统计当前账号可见的设备）。
#[derive(Debug, Clone, Serialize)]
pub struct BatchOverview {
    /// 批次号
    pub id: i64,
    /// 范围种类中文名
    pub scope_name: String,
    /// 范围说明
    pub scope_text: String,
    /// 起班次
    pub first_label: String,
    /// 止班次
    pub last_label: String,
    /// 起班次日期（终止表单默认值）
    pub first_date: String,
    /// 事由
    pub reason: String,
    /// 范围内台数
    pub device_count: i64,
    /// 生成条数
    pub shift_count: i64,
    /// 已有例外跳过条数
    pub skipped_count: i64,
    /// 申报人
    pub created_by: String,
    /// 申报时刻
    pub created_at: String,
    /// 仍有效的免检条数（可见设备）
    pub active: i64,
    /// 已撤销条数（可见设备）
    pub revoked: i64,
    /// 涉及设备（可见设备）
    pub devices: Vec<BatchDevice>,
    /// 终止记录
    pub terminations: Vec<Termination>,
}

fn stored_shift_label(day: &str, key: &str) -> String {
    format!("{day} {}", Shift::from_key(key).map(|s| s.name()).unwrap_or(key))
}

/// 当前账号可见设备涉及的批次（新的在前），带每批的有效/已撤销条数、涉及设备与终止记录。
pub fn batch_overview(connection: &Connection, device_ids: &[i64]) -> rusqlite::Result<Vec<BatchOverview>> {
    if device_ids.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; device_ids.len()].join(",");
    let batch_rows: Vec<(i64, String, String, String, String, String, String, String, i64, i64, i64, String, String)> = {
        let mut statement = connection.prepare(&format!(
            "SELECT b.id, b.scope_kind, b.scope_text, b.first_date, b.first_shift, b.last_date, b.last_shift, b.reason, \
             b.device_count, b.shift_count, b.skipped_count, b.created_by, b.created_at FROM exemption_batches b \
             WHERE b.id IN (SELECT batch_id FROM shift_exceptions WHERE device_id IN ({marks}) AND batch_id IS NOT NULL) \
             ORDER BY b.id DESC LIMIT {OVERVIEW_MAX_BATCHES}"
        ))?;
        let rows = statement.query_map(params_from_iter(device_ids.iter()), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    let mut overview = Vec::new();
    for (id, kind, scope_text, first_date, first_shift, last_date, last_shift, reason, device_count, shift_count, skipped_count, created_by, created_at) in batch_rows {
        let mut args: Vec<i64> = vec![id];
        args.extend_from_slice(device_ids);
        let (active, revoked): (i64, i64) = connection.query_row(
            &format!(
                "SELECT COALESCE(SUM(revoked_at IS NULL), 0), COALESCE(SUM(revoked_at IS NOT NULL), 0) FROM shift_exceptions \
                 WHERE batch_id=? AND device_id IN ({marks})"
            ),
            params_from_iter(args.iter()),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let devices: Vec<BatchDevice> = {
            let mut statement = connection.prepare(&format!(
                "SELECT DISTINCT d.id, d.code, d.name FROM shift_exceptions e JOIN devices d ON d.id=e.device_id \
                 WHERE e.batch_id=? AND e.device_id IN ({marks}) ORDER BY d.code"
            ))?;
            let rows = statement.query_map(params_from_iter(args.iter()), |r| Ok(BatchDevice { id: r.get(0)?, code: r.get(1)?, name: r.get(2)? }))?;
            rows.collect::<Result<_, _>>()?
        };
        let terminations: Vec<Termination> = {
            let mut statement = connection.prepare(
                "SELECT d.code, t.from_date, t.from_shift, t.revoked_count, t.note, t.terminated_by, t.terminated_at \
                 FROM exemption_terminations t LEFT JOIN devices d ON d.id=t.device_id WHERE t.batch_id=? ORDER BY t.id",
            )?;
            let rows = statement.query_map([id], |r| {
                Ok(Termination {
                    device_code: r.get(0)?,
                    from_label: stored_shift_label(&r.get::<_, String>(1)?, &r.get::<_, String>(2)?),
                    revoked_count: r.get(3)?,
                    note: r.get(4)?,
                    terminated_by: r.get(5)?,
                    terminated_at: r.get(6)?,
                })
            })?;
            rows.collect::<Result<_, _>>()?
        };
        overview.push(BatchOverview {
            id,
            scope_name: scope_name(&kind).to_string(),
            scope_text,
            first_label: stored_shift_label(&first_date, &first_shift),
            last_label: stored_shift_label(&last_date, &last_shift),
            first_date,
            reason,
            device_count,
            shift_count,
            skipped_count,
            created_by,
            created_at,
            active,
            revoked,
            devices,
            terminations,
        });
    }
    Ok(overview)
}

// ---------------------------------------------------------------------------------------------
// 后台「多台 × 多天 × 多班」批量申报例外（业务规格 第 10 条：全厂性停工走例外批量申报）
// ---------------------------------------------------------------------------------------------

/// 后台批量申报尚未结束的班次例外（同 Python views_review.exceptions_declare）：返回（生成条数, 已有例外跳过条数）。
/// 已结束的班次一律拒绝，请走事后补报（#4 第 3 条：单独标注、分开计数、超限通知）。在保存点里执行。
#[allow(clippy::too_many_arguments)]
pub fn declare_many(
    connection: &Connection,
    devices: &[Device],
    first_day: NaiveDate,
    last_day: NaiveDate,
    shifts: &[Shift],
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<(i64, i64), BatchError> {
    let days = check_declare_many(devices, first_day, last_day, shifts, now)?;
    atomically(connection, || {
        let (mut created, mut skipped) = (0, 0);
        for device in devices {
            for day in &days {
                for shift in shifts {
                    // 同一班已有有效例外的不重复生成（判定只认一条，重复只会让清单变脏）
                    if has_active_exception(connection, device.id, *day, *shift)? {
                        skipped += 1;
                        continue;
                    }
                    insert_exception(connection, device, *day, *shift, reason, actor, EXCEPTION_SOURCE_BACKEND, None)?;
                    created += 1;
                }
            }
        }
        audit(connection, actor, "后台申报班次例外", &declare_detail(devices.len(), first_day, last_day, shifts, reason, created, skipped))?;
        Ok((created, skipped))
    })
}

/// 后台批量申报的入参检查（两版共用，不碰库）：返回起止之间的业务日。
fn check_declare_many(devices: &[Device], first_day: NaiveDate, last_day: NaiveDate, shifts: &[Shift], now: &FactoryTime) -> Result<Vec<NaiveDate>, BatchError> {
    if devices.is_empty() {
        return refuse("没有选中任何设备");
    }
    if last_day < first_day {
        return refuse("日期不对");
    }
    if last_day - first_day > Duration::days(MAX_EXCEPTION_DAYS - 1) {
        return refuse(format!("一次最多申报 {MAX_EXCEPTION_DAYS} 天"));
    }
    if shifts.is_empty() {
        return refuse("至少选一个班次");
    }
    let days = days_between(first_day, last_day);
    for day in &days {
        for shift in shifts {
            if shift_times(*day, *shift).ends_at <= *now {
                return refuse(format!(
                    "所选范围含已结束的班次（如 {}）：已结束的班次请用下方「事后补报」，补报会单独标注、分开计数",
                    shift_label_text(*day, *shift)
                ));
            }
        }
    }
    Ok(days)
}

/// 后台批量申报的留痕文字（两版共用）。
fn declare_detail(device_count: usize, first_day: NaiveDate, last_day: NaiveDate, shifts: &[Shift], reason: &str, created: i64, skipped: i64) -> String {
    let names: Vec<&str> = shifts.iter().map(|s| s.name()).collect();
    format!("{device_count} 台 × {first_day}~{last_day} × {}：{reason}（生成 {created} 条，已有例外跳过 {skipped} 条）", names.join("/"))
}

// ---------------------------------------------------------------------------------------------
// 事后补报与补报超限通知（#4 第 3 条，Q8）
// ---------------------------------------------------------------------------------------------

/// 一次事后补报的结果。
#[derive(Debug, Clone, Serialize)]
pub struct BackfillOutcome {
    /// 补报的班次文字
    pub labels: Vec<String>,
    /// 本点检月该设备累计事后补报次数
    pub month_count: i64,
    /// 本次是否新发了超限通知（之前已通知过的为 false）
    pub notified: bool,
}

/// 某设备某点检月内的事后补报次数（按班次归属日期落在点检月内计，同 Python backfill_count）。
pub fn backfill_count(connection: &Connection, device_id: i64, day: NaiveDate) -> rusqlite::Result<i64> {
    let month = inspection_month_of(day);
    connection.query_row(
        "SELECT COUNT(*) FROM shift_exceptions WHERE device_id=? AND source=? AND biz_date BETWEEN ? AND ?",
        params![device_id, EXCEPTION_SOURCE_BACKFILL, month.first_day.to_string(), month.last_day.to_string()],
        |row| row.get(0),
    )
}

/// 补报超限通知的去重键：同一台设备同一点检月只通知一次。
pub fn backfill_notice_key(device_id: i64, day: NaiveDate) -> String {
    format!("backfill:{device_id}:{}", inspection_month_of(day).file_label())
}

/// 事后补报一台设备一天里选中的已结束班次（规则见模块说明，逐条同 Python backfill.backfill_exception）。
/// 任一个班次不能补报，整批不生效（保存点回滚）；全部成立后按点检月累计次数判断是否通知设备管理部门。
pub fn backfill_exceptions(
    connection: &Connection,
    device: &Device,
    day: NaiveDate,
    shifts: &[Shift],
    reason: &str,
    actor: &str,
    now: &FactoryTime,
) -> Result<BackfillOutcome, BatchError> {
    let reason = check_backfill_input(shifts, reason)?;
    atomically(connection, || {
        let mut labels = Vec::new();
        for shift in shifts {
            let label = backfill_precheck(device, day, *shift, now)?;
            let ledger = ShiftLedger::load(connection, vec![device.clone()], day, day)?;
            let state = ledger.state(device, day, *shift, now);
            backfill_state_check(&label, state)?;
            if state == ShiftState::Missing || state == ShiftState::FerryFailed {
                let verdict_state = if state == ShiftState::FerryFailed {
                    crate::ledger::VERDICT_STATE_FERRY_FAILED
                } else {
                    crate::ledger::VERDICT_STATE_MISSING
                };
                // 先把原结论（漏检或摆渡失败待核）冻结留下来，再改记（#4 第 3 条② / #30②：原结论不删，改记过程留痕可查）
                connection.execute(
                    "INSERT OR IGNORE INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division, team, state) VALUES (?,?,?,?,?,?,?)",
                    params![device.id, day.to_string(), shift.key(), now_text(), device.division, device.team, verdict_state],
                )?;
            }
            insert_exception(connection, device, day, *shift, &reason, actor, EXCEPTION_SOURCE_BACKFILL, None)?;
            overturn_verdict(connection, device.id, &day.to_string(), *shift, ShiftState::ExemptBackfilled.label().0, &backfill_overturn_detail(actor, &reason), actor)?;
            audit(connection, actor, "事后补报班次例外", &format!("{label}：{reason}"))?;
            labels.push(shift_label_text(day, *shift));
        }
        let month_count = backfill_count(connection, device.id, day)?;
        let mut notified = false;
        let threshold = backfill_alert_threshold();
        if month_count >= threshold {
            let (title, body) = over_limit_notice(device, day, month_count, threshold, &labels, &reason);
            notify(
                connection,
                crate::store::NOTICE_BACKFILL_OVER_LIMIT,
                &title,
                &body,
                Some(device.id),
                Some(&device.division),
                Some(&backfill_notice_key(device.id, day)),
            )?;
            // 去重键已存在时 INSERT OR IGNORE 不插入：changes()=0 表示此前已通知过
            notified = connection.changes() > 0;
        }
        Ok(BackfillOutcome { labels, month_count, notified })
    })
}

/// 事后补报的入参检查（两版共用）：至少一个班次，事由必填（截到 REASON_MAX_CHARS 字）。返回整理后的事由。
fn check_backfill_input(shifts: &[Shift], reason: &str) -> Result<String, BatchError> {
    if shifts.is_empty() {
        return refuse("请选择设备、日期和至少一个班次");
    }
    let reason: String = reason.trim().chars().take(REASON_MAX_CHARS).collect();
    if reason.is_empty() {
        return refuse("请选择补报事由");
    }
    Ok(reason)
}

/// 单个班次补报前不碰库的检查（两版共用）：班次已结束、所属点检月未封账。返回提示里用的「编号 日期 班次」。
fn backfill_precheck(device: &Device, day: NaiveDate, shift: Shift, now: &FactoryTime) -> Result<String, BatchError> {
    let label = format!("{} {day} {}", device.code, shift.name());
    if *now < shift_times(day, shift).ends_at {
        return refuse(format!("{label} 还没结束：当班例外请由操作者扫码申报或用上方「后台申报」，事后补报只针对已结束的班次"));
    }
    // 补报截止为该点检月封账前（下一点检月 21 日 06:00 前），超期锁死，不许跨月补报洗掉上月漏检（#4 第 3 条④）
    if let Err(sealed) = crate::monthly_package::ensure_month_open(day, now, "事后补报") {
        return refuse(format!("{label}：{sealed}（事后补报截止于封账前，超期锁死）"));
    }
    Ok(label)
}

/// 按判定结果决定这一班能否补报（两版共用）：只有「漏检」、「摆渡失败待核」（#30②）与「窗口已过」可以。
fn backfill_state_check(label: &str, state: ShiftState) -> Result<(), BatchError> {
    if state == ShiftState::AwaitingFerry {
        return refuse(format!(
            "{label} 的摆渡数据还没确认到齐（摆渡链路中断或积压中），暂不下漏检结论，也不能补报；待数据到齐后如仍是漏检再补报"
        ));
    }
    if state != ShiftState::Missing && state != ShiftState::FerryFailed && state != ShiftState::WindowPassed {
        return refuse(format!("{label} 当前是「{}」，不需要也不能事后补报", state.label().0));
    }
    Ok(())
}

/// 漏检改判为「免检（事后补报）」时的说明（两版共用）。
fn backfill_overturn_detail(actor: &str, reason: &str) -> String {
    format!("{actor} 事后补报：{reason}")
}

/// 补报超限通知的标题与正文（两版共用）。
fn over_limit_notice(device: &Device, day: NaiveDate, month_count: i64, threshold: i64, labels: &[String], reason: &str) -> (String, String) {
    let month = inspection_month_of(day);
    (
        format!("{} {} 点检月 {} 事后补报已达 {month_count} 次", device.code, device.name, month.label()),
        format!(
            "单台设备一个点检月内事后补报达到 {threshold} 次，请设备管理部门复核是否把例外当成了逃检通道\
             （事业部：{}；最近一次：{} {}，{reason}）",
            device.division,
            device.code,
            labels.last().cloned().unwrap_or_default()
        ),
    )
}

/// 点检月内事后补报次数统计：（按设备 [(设备, 次数)]，按事业部/班组（固化归属）[(事业部, 班组, 次数)]），多的在前。
pub fn backfill_statistics(connection: &Connection, visible: &[Device], day: NaiveDate) -> rusqlite::Result<(Vec<(Device, i64)>, Vec<(String, String, i64)>)> {
    let month = inspection_month_of(day);
    let devices: HashMap<i64, &Device> = visible.iter().map(|d| (d.id, d)).collect();
    let mut statement = connection.prepare(
        "SELECT device_id, division, team, COUNT(*) FROM shift_exceptions WHERE source=? AND biz_date BETWEEN ? AND ? GROUP BY device_id, division, team",
    )?;
    let rows: Vec<(i64, String, String, i64)> = statement
        .query_map(params![EXCEPTION_SOURCE_BACKFILL, month.first_day.to_string(), month.last_day.to_string()], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(aggregate_backfill(&devices, rows))
}

/// 事后补报统计的汇总（两版共用）：只计可见设备，按设备、按固化的事业部/班组各合计，多的在前。
#[allow(clippy::type_complexity)]
fn aggregate_backfill(devices: &HashMap<i64, &Device>, rows: Vec<(i64, String, String, i64)>) -> (Vec<(Device, i64)>, Vec<(String, String, i64)>) {
    let mut by_device: BTreeMap<i64, i64> = BTreeMap::new();
    let mut by_group: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (device_id, division, team, count) in rows.into_iter().filter(|(id, ..)| devices.contains_key(id)) {
        *by_device.entry(device_id).or_default() += count;
        *by_group.entry((division, team)).or_default() += count;
    }
    let mut by_device: Vec<(Device, i64)> = by_device.into_iter().map(|(id, n)| (devices[&id].clone(), n)).collect();
    by_device.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.code.cmp(&b.0.code)));
    let mut by_group: Vec<(String, String, i64)> = by_group.into_iter().map(|((d, t), n)| (d, t, n)).collect();
    by_group.sort_by(|a, b| b.2.cmp(&a.2));
    (by_device, by_group)
}

// ---------------------------------------------------------------------------------------------
// 批量设应检班次与批量归属班组（业务规格 第 9 条）
// ---------------------------------------------------------------------------------------------

/// 批量设应检班次：逐台登记变更（逐台留痕），只对生效日（含）之后的班次生效，不追溯改写已生成的统计。返回台数。
pub fn batch_set_shift_plan(
    connection: &Connection,
    devices: &[Device],
    scope_text: &str,
    plan: &str,
    effective: NaiveDate,
    today: NaiveDate,
    note: &str,
    actor: &str,
) -> Result<usize, BatchError> {
    let note = check_shift_plan(devices, scope_text, plan, effective, today, note)?;
    atomically(connection, || {
        for device in devices {
            devices::set_shift_plan(connection, device.id, plan, effective, actor, &note).map_err(|e| BatchError::Refused(e.to_string()))?;
        }
        audit(connection, actor, "批量设置应检班次", &shift_plan_detail(scope_text, devices.len(), effective, plan))?;
        Ok(devices.len())
    })
}

/// 批量设应检班次的入参检查（两版共用）：返回逐台留痕用的变更说明。
fn check_shift_plan(devices: &[Device], scope_text: &str, plan: &str, effective: NaiveDate, today: NaiveDate, note: &str) -> Result<String, BatchError> {
    if devices.is_empty() {
        return refuse("没有选中任何设备");
    }
    if plan.is_empty() {
        return refuse("至少选一个应检班次");
    }
    if effective < today {
        return refuse("生效日不能早于今天（不追溯改写已生成的漏检统计）");
    }
    Ok(match note.trim() {
        "" => format!("批量设置（{scope_text}）"),
        extra => format!("批量设置（{scope_text}）：{extra}"),
    })
}

/// 批量设应检班次的留痕文字（两版共用）。
fn shift_plan_detail(scope_text: &str, count: usize, effective: NaiveDate, plan: &str) -> String {
    format!("{scope_text}：{count} 台自 {effective} 起改为 {}", shift_plan_names(plan))
}

/// 批量归属/改归属班组（team 为空 = 取消归属）：班组须在每台设备所属事业部下已建好，否则整批不改。返回台数。
pub fn batch_set_team(connection: &Connection, devices: &[Device], scope_text: &str, team: &str, actor: &str) -> Result<usize, BatchError> {
    if devices.is_empty() {
        return refuse("没有选中任何设备");
    }
    let team = team.trim();
    let mut wrong = Vec::new();
    for device in devices {
        let exists: bool = team.is_empty()
            || connection.query_row("SELECT EXISTS(SELECT 1 FROM teams WHERE name=? AND division=?)", params![team, device.division], |r| r.get(0))?;
        if !exists {
            wrong.push(device.code.clone());
        }
    }
    if !wrong.is_empty() {
        return refuse(team_missing_text(team, &wrong));
    }
    atomically(connection, || {
        for device in devices {
            // 逐台留痕由 devices::set_team 记（改班组归属）
            devices::set_team(connection, device.id, team, actor).map_err(|e| BatchError::Refused(e.to_string()))?;
        }
        audit(connection, actor, "批量归属班组", &team_detail(scope_text, devices.len(), team))?;
        Ok(devices.len())
    })
}

/// 班组不存在时的提示（两版共用）。
fn team_missing_text(team: &str, codes: &[String]) -> String {
    format!("班组「{team}」在这些设备所属事业部下不存在，请先建班组：{}", codes.join("、"))
}

/// 批量归属班组的留痕文字（两版共用）。
fn team_detail(scope_text: &str, count: usize, team: &str) -> String {
    format!("{scope_text}：{count} 台归入「{}」", if team.is_empty() { "（无班组）" } else { team })
}

// ---------------------------------------------------------------------------------------------
// 名单导入错误行下载与设备名单导出（Excel）
// ---------------------------------------------------------------------------------------------

/// 设备名单导出的表头：与名单导入模板同列（device_import::parse_rows 认这些列名），导出的表改完可直接回导。
/// 末五列是 #61 加的出表用列。
pub const DEVICE_LIST_HEADERS: [&str; 13] = [
    "设备编号", "设备名称", "事业部", "班组", "类别", "应检班次", "状态", "绑定模板", "专项维保", "型号规格", "制造国厂", "制造日期", "数控",
];
/// Excel 原因列宽（字符），错误原因一句话放得下。
const REASON_COLUMN_WIDTH: f64 = 80.0;

/// 预检错误行下载表（同 Python device_import.error_workbook）：Excel 行号、设备编号、错误原因。返回（字节, 错误行数）。
pub fn import_errors_workbook(rows: &[crate::device_import::RowCheck]) -> anyhow::Result<(Vec<u8>, i64)> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("错误行")?;
    for (column, header) in ["Excel 行号", "设备编号", "错误原因"].iter().enumerate() {
        sheet.write_string(0, column as u16, *header)?;
    }
    sheet.set_column_width(2, REASON_COLUMN_WIDTH)?;
    let errors: Vec<_> = rows.iter().filter(|r| r.action == crate::device_import::ACTION_ERROR).collect();
    for (index, row) in errors.iter().enumerate() {
        let line = index as u32 + 1;
        sheet.write_number(line, 0, row.line as f64)?;
        sheet.write_string(line, 1, &row.code)?;
        sheet.write_string(line, 2, row.error.as_deref().unwrap_or_default())?;
    }
    Ok((workbook.save_to_buffer()?, errors.len() as i64))
}

/// 设备名单导出（列同导入模板）：应检班次、状态取 today 的现行值，绑定模板写模板名。返回 Excel 字节。
pub fn device_list_workbook(connection: &Connection, devices: &[Device], today: NaiveDate) -> anyhow::Result<Vec<u8>> {
    let names: HashMap<i64, String> = {
        let mut statement = connection.prepare("SELECT id, name FROM templates")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut rows = Vec::with_capacity(devices.len());
    for device in devices {
        rows.push(device_list_row(device, &devices::shift_plan_on(connection, device.id, today)?, devices::status_on(connection, device.id, today)?, &names, &Default::default()));
    }
    device_list_bytes(&rows)
}

/// 设备名单导出的一行（两版共用，列同 DEVICE_LIST_HEADERS）。
fn device_list_row(
    device: &Device,
    plan: &str,
    status: String,
    template_names: &HashMap<i64, String>,
    profile: &crate::device_profile::DeviceProfile,
) -> [String; 13] {
    let [special_care, model, maker, made_on, cnc] = profile.sheet_cells();
    [
        device.code.clone(),
        device.name.clone(),
        device.division.clone(),
        device.team.clone(),
        device.category.clone(),
        // 没登记过应检班次的写空（导入时空值按三班全检），不写「（无）」以免回导认不出
        if plan.is_empty() { String::new() } else { shift_plan_names(plan) },
        status,
        device.template_id.and_then(|id| template_names.get(&id).cloned()).unwrap_or_default(),
        special_care,
        model,
        maker,
        made_on,
        cnc,
    ]
}

/// 设备名单导出写成 Excel 字节（两版共用）。
fn device_list_bytes(rows: &[[String; 13]]) -> anyhow::Result<Vec<u8>> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.set_name("设备名单")?;
    for (column, header) in DEVICE_LIST_HEADERS.iter().enumerate() {
        sheet.write_string(0, column as u16, *header)?;
    }
    for (index, cells) in rows.iter().enumerate() {
        let line = index as u32 + 1;
        for (column, cell) in cells.iter().enumerate() {
            sheet.write_string(line, column as u16, cell)?;
        }
    }
    Ok(workbook.save_to_buffer()?)
}

/// 导入批次的发起人（不存在返回 None）。
pub fn import_batch_creator(connection: &Connection, batch_id: i64) -> rusqlite::Result<Option<(String, String)>> {
    connection
        .query_row("SELECT created_by, filename FROM device_import_batches WHERE id=?", [batch_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
