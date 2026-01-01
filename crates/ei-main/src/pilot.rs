//! 设备身份、试点标签与纸电双轨对账、设备跨事业部调拨与调拨前历史可见权（主系统，内网；#11 第 5、8 条，#4 第 8 条）。
//!
//! 在双端架构里的位置：主系统是设备档案的唯一维护点。本模块只做数据层规则，不渲染页面（页面在 web/pages_pilot.rs，
//! 权限与事业部范围由页面层先查）。同块的另两个模块：plate_waivers（铭牌损毁豁免期，#11 第 6 条）、
//! trial_purge（试运行清库命令行，#11 第 8 条）。Python 参照：main/database.py 设备触发器、main/device_registry.py 调拨、
//! main/pilot_reconciliation.py 对账、main/views_admin.py 500–610 与 main/web_support.py 的记录范围口径。
//!
//! 口径：
//!   - 设备身份（#11 第 5 条）：devices.id 是系统生成、永不复用的档案主键（AUTOINCREMENT）；库里触发器禁止改 id、禁止删设备
//!     （只许停用）；编号唯一只约束非报废设备（V1 的 idx_devices_code_active）。报废后同编号新建的是独立档案，
//!     配置包与采集端提交回带 device_id，摆渡导入按 device_id → 令牌 → 在用编号认档案（ferry_import::find_device），不串账；
//!   - 调拨（#4 第 8 条）：点检记录、漏检、异常事件在生成时已固化归属（submissions.division 等），统计不随调拨回溯漂移；
//!     调拨后新事业部设备员默认只看调拨之后的记录，调拨前的历史要管理员在设备详情页显式授权（device_history_grants）；
//!   - 试点双轨对账（#11 第 8 条）：并行试点期【考核以纸表为准】，系统只出纸电差异供并行验收；只读判定与记录，不改业务数据，
//!     对账结果另存 pilot_reconciliations。

use crate::devices::Device;
use crate::ledger::{ShiftLedger, ShiftState};
use crate::scope::Scope;
use crate::store::{audit, now_text};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift, days_between};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// 本块的库迁移（第 11 版，见 schema::main_migrations）；只追加，发布后不改写。
/// 设备触发器用 IF NOT EXISTS：与其它块合并时即使有人也建了同名触发器，迁移也不会失败。
pub const SCHEMA: &str = "
CREATE TRIGGER IF NOT EXISTS devices_id_immutable BEFORE UPDATE OF id ON devices WHEN NEW.id IS NOT OLD.id
BEGIN SELECT RAISE(ABORT, 'device_id 不可变（#11 第 5 条）'); END;
CREATE TRIGGER IF NOT EXISTS devices_no_delete BEFORE DELETE ON devices
BEGIN SELECT RAISE(ABORT, '设备档案只许停用、不许删除（#4 第 8 条）'); END;
ALTER TABLE devices ADD COLUMN pilot_tag TEXT;    -- 试点标签（#11 第 8 条）：纸电对账与试运行清库按它圈定范围；空 = 不在试点
CREATE TABLE plate_waivers(                  -- 铭牌损毁临时豁免期（#11 第 6 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    starts_at TEXT NOT NULL, ends_at TEXT NOT NULL,   -- 豁免起止时刻（厂区时区），止 - 起 ≤ 7 天
    reason TEXT NOT NULL, set_by TEXT NOT NULL, set_at TEXT NOT NULL,
    ended_at TEXT,                          -- 结束留痕时刻；为空 = 尚未登记结束（到期后由后台补记「到期自动恢复」）
    end_kind TEXT,                          -- 到期自动恢复 / 提前撤销
    ended_by TEXT, end_note TEXT
);
CREATE INDEX idx_plate_waivers_device ON plate_waivers(device_id, starts_at);
CREATE TABLE pilot_reconciliations(          -- 试点双轨对账（#11 第 8 条）：考核以纸表为准，系统出差异
    id INTEGER PRIMARY KEY,
    scope_text TEXT NOT NULL, first_day TEXT NOT NULL, last_day TEXT NOT NULL,
    filename TEXT,                          -- 上传的纸表登记 Excel 文件名
    summary_json TEXT NOT NULL,             -- 各类差异条数
    rows_json TEXT NOT NULL,                -- 逐「设备×班次」的对账结果（只存有差异或有内容的）
    created_by TEXT NOT NULL, created_at TEXT NOT NULL
);
CREATE TABLE trial_purges(                   -- 试运行数据清理执行记录（#11 第 8 条，裁定④），只追加
    id INTEGER PRIMARY KEY,
    scope_text TEXT NOT NULL,               -- 清理范围：设备编号清单或试点标签
    device_ids_json TEXT NOT NULL,
    counts_json TEXT NOT NULL,              -- 各表删除条数、照片文件数、指纹条数
    executed_by TEXT NOT NULL, executed_at TEXT NOT NULL, note TEXT
);
CREATE TRIGGER trial_purges_append_only_update BEFORE UPDATE ON trial_purges BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER trial_purges_append_only_delete BEFORE DELETE ON trial_purges BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE device_transfers(               -- 设备跨事业部调拨（#4 第 8 条），只追加
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    from_division TEXT NOT NULL, from_team TEXT NOT NULL DEFAULT '',
    to_division TEXT NOT NULL, to_team TEXT NOT NULL DEFAULT '',
    transferred_at TEXT NOT NULL, transferred_by TEXT NOT NULL, reason TEXT NOT NULL
);
CREATE TRIGGER device_transfers_append_only_update BEFORE UPDATE ON device_transfers BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER device_transfers_append_only_delete BEFORE DELETE ON device_transfers BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TABLE device_history_grants(          -- 调拨后新事业部查看调拨前历史的显式授权（管理员配置，#4 第 8 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL REFERENCES devices(id),
    division TEXT NOT NULL,
    granted_by TEXT NOT NULL, granted_at TEXT NOT NULL,
    revoked_by TEXT, revoked_at TEXT        -- 撤销只填这两列，授权行本身保留（谁何时授权、何时撤销都可查）
);
CREATE INDEX idx_history_grants_device ON device_history_grants(device_id, division);
";

// ---------------------------------------------------------------------------------------------
// 试点标签（#11 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 试点标签最长字数：够写「首批试点（精密加工）」之类，设备名单一列放得下。
pub const PILOT_TAG_MAX_CHARS: usize = 30;

/// 设备现在的试点标签（没有为 None）。
pub fn pilot_tag_of(connection: &Connection, device_id: i64) -> rusqlite::Result<Option<String>> {
    Ok(connection
        .query_row("SELECT pilot_tag FROM devices WHERE id=?", [device_id], |row| row.get::<_, Option<String>>(0))
        .optional()?
        .flatten()
        .filter(|tag| !tag.is_empty()))
}

/// 设/清试点标签（留空即移出试点），留痕。返回新标签。调用方提交。
pub fn set_pilot_tag(connection: &Connection, device: &Device, tag: &str, actor: &str) -> rusqlite::Result<Option<String>> {
    let new_tag = clip_pilot_tag(tag);
    let previous = pilot_tag_of(connection, device.id)?;
    connection.execute("UPDATE devices SET pilot_tag=? WHERE id=?", params![new_tag, device.id])?;
    audit(connection, actor, "设试点标签", &pilot_tag_detail(device, previous.as_deref(), new_tag.as_deref()))?;
    Ok(new_tag)
}

/// 整理输入的试点标签（两版共用）：去首尾空白、截到 PILOT_TAG_MAX_CHARS 字，空即移出试点。
fn clip_pilot_tag(tag: &str) -> Option<String> {
    Some(tag.trim().chars().take(PILOT_TAG_MAX_CHARS).collect::<String>()).filter(|t| !t.is_empty())
}

/// 设试点标签的留痕文字（两版共用）。
fn pilot_tag_detail(device: &Device, previous: Option<&str>, new_tag: Option<&str>) -> String {
    format!("{}（device_id={}）：{} → {}", device.code, device.id, previous.unwrap_or("无"), new_tag.unwrap_or("无"))
}

/// 已在用的全部试点标签（对账页下拉用）。
pub fn pilot_tags(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare("SELECT DISTINCT pilot_tag FROM devices WHERE pilot_tag IS NOT NULL AND pilot_tag<>'' ORDER BY pilot_tag")?;
    statement.query_map([], |row| row.get(0))?.collect()
}

/// 带某试点标签的在用设备（对账范围）。
pub fn devices_with_tag(connection: &Connection, tag: &str) -> rusqlite::Result<Vec<i64>> {
    let mut statement = connection.prepare("SELECT id FROM devices WHERE pilot_tag=? AND retired_at IS NULL ORDER BY code")?;
    statement.query_map([tag], |row| row.get(0))?.collect()
}

// ---------------------------------------------------------------------------------------------
// 调拨与调拨前历史可见权（#4 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 调拨原因、授权说明的字数上限（与其他留痕说明同一上限）。
pub const TRANSFER_REASON_MAX_CHARS: usize = 200;

/// 调拨到另一个事业部（设备部门/管理员，权限 transfer_device）。不合要求返回 Err（文字当场显示）。调用方提交。
///
/// 已有记录的归属是生成时固化的（submissions.division 等），统计不随调拨回溯漂移；
/// 调拨后新事业部默认只看调拨之后的记录，调拨前历史由管理员显式授权（grant_history）。
pub fn transfer_device(connection: &Connection, device: &Device, to_division: &str, to_team: &str, reason: &str, actor: &str) -> anyhow::Result<()> {
    let (to_division, to_team, reason) = check_transfer(device, to_division, to_team, reason)?;
    connection.execute(
        "INSERT INTO device_transfers(device_id, from_division, from_team, to_division, to_team, transferred_at, transferred_by, reason) \
         VALUES (?,?,?,?,?,?,?,?)",
        params![device.id, device.division, device.team, to_division, to_team, now_text(), actor, reason],
    )?;
    if !to_team.is_empty() {
        // 调入事业部还没有这个班组就一并建上（班组只是分组与统计维度，业务规格 第 9 条）
        connection.execute(
            "INSERT OR IGNORE INTO teams(name, division, leader, created_by, created_at) VALUES (?,?,'',?,?)",
            params![to_team, to_division, actor, now_text()],
        )?;
    }
    connection.execute("UPDATE devices SET division=?, team=? WHERE id=?", params![to_division, to_team, device.id])?;
    audit(connection, actor, "设备调拨", &transfer_detail(device, to_division, to_team, &reason))?;
    Ok(())
}

/// 调拨的入参检查（两版共用）：返回去掉首尾空白的（调入事业部, 调入班组, 原因）。
fn check_transfer<'a>(device: &Device, to_division: &'a str, to_team: &'a str, reason: &str) -> anyhow::Result<(&'a str, &'a str, String)> {
    let to_division = to_division.trim();
    let to_team = to_team.trim();
    let reason: String = reason.trim().chars().take(TRANSFER_REASON_MAX_CHARS).collect();
    anyhow::ensure!(!to_division.is_empty() && !reason.is_empty(), "调入事业部与调拨原因必填");
    anyhow::ensure!(device.retired_at.is_none(), "设备已停用（报废），不能调拨");
    anyhow::ensure!(!(to_division == device.division && to_team == device.team), "调入事业部/班组与现在相同");
    Ok((to_division, to_team, reason))
}

/// 调拨的留痕文字（两版共用）。
fn transfer_detail(device: &Device, to_division: &str, to_team: &str, reason: &str) -> String {
    format!(
        "{}：{}/{} → {}/{}（{reason}）",
        device.code,
        device.division,
        if device.team.is_empty() { "无班组" } else { &device.team },
        to_division,
        if to_team.is_empty() { "无班组" } else { to_team }
    )
}

/// 授权某事业部查看该设备调拨前的历史记录（管理员，权限 grant_device_history）。调用方提交。
pub fn grant_history(connection: &Connection, device: &Device, division: &str, actor: &str) -> anyhow::Result<()> {
    let division = division.trim();
    anyhow::ensure!(!division.is_empty(), "请选择事业部");
    let already: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE device_id=? AND division=? AND revoked_at IS NULL)",
        params![device.id, division],
        |row| row.get(0),
    )?;
    anyhow::ensure!(!already, "{division} 已有查看 {} 调拨前历史的授权", device.code);
    connection.execute(
        "INSERT INTO device_history_grants(device_id, division, granted_by, granted_at) VALUES (?,?,?,?)",
        params![device.id, division, actor, now_text()],
    )?;
    audit(connection, actor, "授权调拨前历史可见", &format!("{}（device_id={}）→ {division}", device.code, device.id))?;
    Ok(())
}

/// 撤销一条调拨前历史可见授权（管理员）。调用方提交。
pub fn revoke_history_grant(connection: &Connection, device: &Device, grant_id: i64, actor: &str) -> anyhow::Result<String> {
    let division: Option<String> = connection
        .query_row(
            "SELECT division FROM device_history_grants WHERE id=? AND device_id=? AND revoked_at IS NULL",
            params![grant_id, device.id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(division) = division else { anyhow::bail!("这条授权已撤销或不存在") };
    connection.execute("UPDATE device_history_grants SET revoked_by=?, revoked_at=? WHERE id=?", params![actor, now_text(), grant_id])?;
    audit(connection, actor, "撤销调拨前历史可见权", &format!("{}（device_id={}）：{division}", device.code, device.id))?;
    Ok(division)
}

/// 「生成时固化了归属」的数据（点检记录、照片等）按记录归属过滤（#4 第 8 条，与 Python web_support.record_scope_sql 同口径）：
/// 设备员看得到：固化归属在本人事业部范围内的记录；或该设备已由管理员授权本事业部查看调拨前历史。
/// 设备调拨后，调拨前的记录仍归原事业部（原事业部设备员照样能查），新事业部默认只看调拨之后的。
/// 返回 (SQL 片段, 参数)；全厂为空串。
pub fn record_scope_sql(scope: &Scope, division_column: &str, device_column: &str) -> (String, Vec<SqlValue>) {
    match &scope.divisions {
        None => (String::new(), Vec::new()),
        Some(list) if list.is_empty() => (" AND 0".into(), Vec::new()),
        Some(list) => {
            let marks = vec!["?"; list.len()].join(",");
            let values: Vec<SqlValue> = list.iter().map(|d| SqlValue::Text(d.clone())).collect();
            (
                format!(
                    " AND ({division_column} IN ({marks}) OR EXISTS (SELECT 1 FROM device_history_grants g \
                     WHERE g.device_id={device_column} AND g.revoked_at IS NULL AND g.division IN ({marks})))"
                ),
                [values.clone(), values].concat(),
            )
        }
    }
}

/// 某条固化归属为 division 的记录（设备 device_id）在 scope 下是否可见（单条访问用，口径同 record_scope_sql）。
pub fn record_visible(connection: &Connection, scope: &Scope, division: &str, device_id: i64) -> rusqlite::Result<bool> {
    let Some(list) = &scope.divisions else { return Ok(true) };
    if list.iter().any(|d| d == division) {
        return Ok(true);
    }
    for mine in list {
        let granted: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE device_id=? AND division=? AND revoked_at IS NULL)",
            params![device_id, mine],
            |row| row.get(0),
        )?;
        if granted {
            return Ok(true);
        }
    }
    Ok(false)
}

/// {设备 id: 最早可见日期}（同 Python web_support.visible_from_map，#4 第 8 条）：事业部设备员（或限定事业部的 API 令牌）
/// 看从别的事业部调拨进本人范围的设备，默认只看调拨日（厂区日期）及之后——点检月矩阵里更早的格子显示「调」、
/// 日/周/月报与首页完成情况、班次提醒不算调拨日之前的班次。管理员授权了本事业部查看调拨前历史的，
/// 以及全厂范围（设备部门/管理员/全厂令牌），不受限（不在返回值里）。多次调拨取最近一次调入本人范围的那次。
pub fn visible_from_map(connection: &Connection, scope: &Scope, devices: &[Device]) -> rusqlite::Result<HashMap<i64, NaiveDate>> {
    let mut result = HashMap::new();
    let Some(list) = &scope.divisions else { return Ok(result) };
    if list.is_empty() {
        return Ok(result);
    }
    let marks = vec!["?"; list.len()].join(",");
    let mine: Vec<SqlValue> = list.iter().map(|d| SqlValue::Text(d.clone())).collect();
    let transfer_sql = format!(
        "SELECT transferred_at FROM device_transfers WHERE device_id=? AND to_division IN ({marks}) \
         AND from_division NOT IN ({marks}) ORDER BY id DESC LIMIT 1"
    );
    let grant_sql = format!("SELECT EXISTS(SELECT 1 FROM device_history_grants WHERE device_id=? AND revoked_at IS NULL AND division IN ({marks}))");
    for device in devices {
        let transfer: Option<String> = connection
            .query_row(&transfer_sql, rusqlite::params_from_iter([vec![SqlValue::Integer(device.id)], mine.clone(), mine.clone()].concat()), |row| row.get(0))
            .optional()?;
        let Some(since) = transfer.as_deref().and_then(|at| ei_core::calendar::parse_date(at.get(..10).unwrap_or_default())) else { continue };
        let granted: bool =
            connection.query_row(&grant_sql, rusqlite::params_from_iter([vec![SqlValue::Integer(device.id)], mine.clone()].concat()), |row| row.get(0))?;
        if !granted {
            result.insert(device.id, since);
        }
    }
    Ok(result)
}

// ---------------------------------------------------------------------------------------------
// 试点纸电双轨对账（#11 第 8 条，业务规格「推进方式」：试点与纸表并行一个月再铺开）
// ---------------------------------------------------------------------------------------------
//
// 纸表登记：设备员把纸表的填写情况录成一张 Excel——列「设备编号 / 日期 / 班次（早/中/晚）/ 纸表已填（是/否，空=是）/
// 纸表异常项（可空，多个用顿号或逗号分隔）」，一行一个「设备 × 班次」。
// 每个「设备 × 班次」归一类（五类）：
//   一致·已填：纸表已填，系统已检（按时/提前/逾期补填）；
//   纸有电无：纸表已填，系统没有计入完成的提交（漏扫码/漏提交，或系统判免检）；
//   电有纸无：系统已检，纸表没填；
//   双方都未填：纸表没填，系统判漏检；
//   异常项不一致：双方都已填，但纸表异常项与系统当前版的异常项对不上；
// 系统侧为「本班不检 / 设备状态免检 / 已申报免检 / 未到班次」而纸表也没填的，不进报告。

/// 一致·已填。
pub const CATEGORY_MATCH: &str = "一致·已填";
/// 纸有电无。
pub const CATEGORY_PAPER_ONLY: &str = "纸有电无";
/// 电有纸无。
pub const CATEGORY_SYSTEM_ONLY: &str = "电有纸无";
/// 双方都未填。
pub const CATEGORY_BOTH_MISSING: &str = "双方都未填";
/// 异常项不一致。
pub const CATEGORY_ABNORMAL_MISMATCH: &str = "异常项不一致";
/// 五类（汇总表的顺序）。
pub const CATEGORIES: [&str; 5] = [CATEGORY_MATCH, CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_BOTH_MISSING, CATEGORY_ABNORMAL_MISMATCH];
/// 算「差异」的三类（结果页默认只列这三类）。
pub const DISCREPANCIES: [&str; 3] = [CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY, CATEGORY_ABNORMAL_MISMATCH];
/// 页面与报告上写明的口径（#11 第 8 条：考核以纸表为准）。
pub const ASSESSMENT_NOTE: &str = "并行试点期考核以纸表为准；本报告只列系统与纸表的差异，供并行验收核对";

/// 对账一次最多的天数：一个点检月最长 31 天（试点并行期按一个月口径）。
pub const MAX_RECONCILE_DAYS: i64 = 31;
/// 纸表表头只在前 5 行内找。
const PAPER_HEADER_SEARCH_ROWS: usize = 5;
/// 「纸表已填」认作「是」的写法（空 = 是）。
const FILLED_YES: [&str; 8] = ["是", "Y", "y", "1", "√", "✓", "已填", ""];
/// 「纸表已填」认作「否」的写法。
const FILLED_NO: [&str; 6] = ["否", "N", "n", "0", "×", "未填"];
/// 纸表异常项的分隔符：逗号、顿号、分号（中英文）与空白。
const ITEM_SEPARATORS: [char; 6] = [',', '，', '、', ';', '；', ' '];
/// Excel 日期序列号的起点（1900 日期系统：序列号 1 = 1900-01-01，含 Excel 的 1900 闰年误差，按惯例从 1899-12-30 起算）。
const EXCEL_EPOCH: (i32, u32, u32) = (1899, 12, 30);

/// 纸表登记读不了（缺列、整表格式不对、范围超限）；逐行的问题不报错，记进「没有参与对账的行」。
#[derive(Debug)]
pub struct PaperSheetProblem(pub String);

impl std::fmt::Display for PaperSheetProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PaperSheetProblem {}

/// 纸表一行（一个「设备 × 班次」）。
#[derive(Debug, Clone, PartialEq)]
pub struct PaperRow {
    /// 纸表已填
    pub filled: bool,
    /// 纸表异常项
    pub abnormal: BTreeSet<String>,
}

/// 纸表登记：（设备编号, 日期, 班次键）→ 那一行。
pub type PaperSheet = HashMap<(String, String, String), PaperRow>;

/// 单元格文本：日期单元格转 yyyy-mm-dd，整数不带小数点，其余去空白。
fn cell_text(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::Empty => String::new(),
        Data::DateTime(serial) => {
            let (y, m, d) = EXCEL_EPOCH;
            NaiveDate::from_ymd_opt(y, m, d)
                .and_then(|epoch| epoch.checked_add_signed(chrono::Duration::days(serial.as_f64().floor() as i64)))
                .map(|day| day.to_string())
                .unwrap_or_default()
        }
        Data::DateTimeIso(text) => text.chars().take(10).collect(),
        Data::Float(value) if value.fract() == 0.0 => format!("{}", *value as i64),
        other => other.to_string().trim().to_string(),
    }
}

/// 读纸表登记 Excel，返回（纸表登记, 没有参与对账的行说明）。
pub fn parse_paper_sheet(bytes: &[u8]) -> Result<(PaperSheet, Vec<String>), PaperSheetProblem> {
    use calamine::Reader;
    let mut workbook = calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes.to_vec()))
        .map_err(|e| PaperSheetProblem(format!("读不了这个 Excel 文件：{e}")))?;
    let range = workbook
        .worksheet_range_at(0)
        .ok_or_else(|| PaperSheetProblem("Excel 文件里没有工作表".into()))?
        .map_err(|e| PaperSheetProblem(format!("读不了这个 Excel 文件：{e}")))?;
    let rows: Vec<Vec<String>> = range.rows().map(|row| row.iter().map(cell_text).collect()).collect();
    let header_index = rows
        .iter()
        .take(PAPER_HEADER_SEARCH_ROWS)
        .position(|row| row.iter().any(|t| t == "设备编号"))
        .ok_or_else(|| PaperSheetProblem("前 5 行内找不到表头（需要「设备编号 / 日期 / 班次」列）".into()))?;
    let columns: HashMap<&str, usize> = rows[header_index].iter().enumerate().filter(|(_, t)| !t.is_empty()).map(|(i, t)| (t.as_str(), i)).collect();
    for required in ["设备编号", "日期", "班次"] {
        if !columns.contains_key(required) {
            return Err(PaperSheetProblem(format!("缺少「{required}」列")));
        }
    }
    let mut records = PaperSheet::new();
    let mut problems = Vec::new();
    for (offset, row) in rows.iter().enumerate().skip(header_index + 1) {
        let line = offset + 1; // Excel 行号从 1 起
        let get = |name: &str| columns.get(name).and_then(|i| row.get(*i)).cloned().unwrap_or_default();
        let code = get("设备编号");
        if code.is_empty() {
            continue;
        }
        let date_text = get("日期");
        let Some(day) = date_text.get(..10).and_then(ei_core::calendar::parse_date) else {
            problems.push(format!("第 {line} 行（{code}）日期「{date_text}」认不出"));
            continue;
        };
        // 早/中/晚、早班/中班/晚班 都认（与设备名单的应检班次同一套写法）
        let Some(shift) = Shift::from_chinese(&get("班次")) else {
            problems.push(format!("第 {line} 行（{code}）班次「{}」认不出（只能写 早/中/晚）", get("班次")));
            continue;
        };
        let filled_text = get("纸表已填");
        if !FILLED_YES.contains(&filled_text.as_str()) && !FILLED_NO.contains(&filled_text.as_str()) {
            problems.push(format!("第 {line} 行（{code}）「纸表已填」写的是「{filled_text}」，只能写 是/否"));
            continue;
        }
        let abnormal: BTreeSet<String> =
            get("纸表异常项").split(|c: char| ITEM_SEPARATORS.contains(&c) || c.is_whitespace()).filter(|s| !s.is_empty()).map(String::from).collect();
        records.insert((code, day.to_string(), shift.key().to_string()), PaperRow { filled: !FILLED_NO.contains(&filled_text.as_str()), abnormal });
    }
    Ok((records, problems))
}

/// 逐「设备 × 班次」的对账结果（存进 rows_json、页面与报告逐条列出）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReconcileRow {
    /// 设备档案主键
    pub device_id: i64,
    /// 设备编号
    pub code: String,
    /// 设备名称
    pub name: String,
    /// 日期
    pub biz_date: String,
    /// 班次键
    pub shift_key: String,
    /// 五类之一
    pub category: String,
    /// 系统判定（中文）
    pub system_state: String,
    /// 纸表已填
    pub paper_filled: bool,
    /// 纸表异常项
    pub paper_abnormal: Vec<String>,
    /// 系统当前版异常项
    pub system_abnormal: Vec<String>,
}

/// 汇总：类别 → 条数（五类都在，没有的为 0）。
pub type Summary = BTreeMap<String, i64>;

fn system_abnormal_items(connection: &Connection, submission_id: Option<i64>) -> rusqlite::Result<BTreeSet<String>> {
    let Some(submission_id) = submission_id else { return Ok(BTreeSet::new()) };
    let mut statement = connection.prepare_cached("SELECT item_name FROM submission_items WHERE submission_id=? AND status='abnormal'")?;
    statement.query_map([submission_id], |row| row.get(0))?.collect()
}

/// 逐「设备 × 班次」对账，返回（汇总, 逐条结果）。只读，不落库。
pub fn reconcile(
    connection: &Connection,
    devices: Vec<Device>,
    first_day: NaiveDate,
    last_day: NaiveDate,
    paper: &PaperSheet,
    now: &FactoryTime,
) -> Result<(Summary, Vec<ReconcileRow>), anyhow::Error> {
    check_reconcile_span(first_day, last_day)?;
    let ledger = ShiftLedger::load(connection, devices, first_day, last_day)?;
    reconcile_ledger(&ledger, first_day, last_day, paper, now, |submission_id| Ok(system_abnormal_items(connection, submission_id)?))
}

/// 对账天数上限检查（两版共用）。
fn check_reconcile_span(first_day: NaiveDate, last_day: NaiveDate) -> anyhow::Result<()> {
    if (last_day - first_day).num_days() + 1 > MAX_RECONCILE_DAYS {
        return Err(PaperSheetProblem(format!("一次最多对账 {MAX_RECONCILE_DAYS} 天")).into());
    }
    Ok(())
}

/// 逐「设备 × 班次」对账的计算（两版共用）：台账已读好，系统那边某条记录的异常项由 `items` 取。
fn reconcile_ledger(
    ledger: &ShiftLedger,
    first_day: NaiveDate,
    last_day: NaiveDate,
    paper: &PaperSheet,
    now: &FactoryTime,
    mut items_of: impl FnMut(Option<i64>) -> anyhow::Result<BTreeSet<String>>,
) -> anyhow::Result<(Summary, Vec<ReconcileRow>)> {
    let mut summary: Summary = CATEGORIES.iter().map(|c| (c.to_string(), 0)).collect();
    let mut rows = Vec::new();
    for device in &ledger.devices {
        for day in days_between(first_day, last_day) {
            for shift in SHIFTS_IN_ORDER {
                let paper_row = paper.get(&(device.code.clone(), day.to_string(), shift.key().to_string()));
                let state = ledger.state(device, day, shift, now);
                let system_done = state.is_done();
                let paper_filled = paper_row.is_some_and(|p| p.filled);
                let current = ledger.record(device.id, day, shift).and_then(|r| r.current_submission_id);
                let (category, system_items) = if paper_filled && system_done {
                    let items = items_of(current)?;
                    let same = paper_row.is_some_and(|p| p.abnormal == items);
                    (if same { CATEGORY_MATCH } else { CATEGORY_ABNORMAL_MISMATCH }, items)
                } else if paper_filled {
                    (CATEGORY_PAPER_ONLY, BTreeSet::new())
                } else if system_done {
                    (CATEGORY_SYSTEM_ONLY, items_of(current)?)
                } else if state == ShiftState::Missing {
                    (CATEGORY_BOTH_MISSING, BTreeSet::new())
                } else {
                    continue; // 系统不检/免检/未到班次、纸表也没填：不进报告
                };
                *summary.entry(category.to_string()).or_default() += 1;
                rows.push(ReconcileRow {
                    device_id: device.id,
                    code: device.code.clone(),
                    name: device.name.clone(),
                    biz_date: day.to_string(),
                    shift_key: shift.key().to_string(),
                    category: category.to_string(),
                    system_state: state.label().0.to_string(),
                    paper_filled,
                    paper_abnormal: paper_row.map(|p| p.abnormal.iter().cloned().collect()).unwrap_or_default(),
                    system_abnormal: system_items.into_iter().collect(),
                });
            }
        }
    }
    Ok((summary, rows))
}

/// 纸表里有、但不在对账范围设备里的编号（多半是编号写错或设备不在试点范围），页面提示用。
pub fn unmatched_paper_codes(paper: &PaperSheet, devices: &[Device]) -> Vec<String> {
    let codes: BTreeSet<&str> = devices.iter().map(|d| d.code.as_str()).collect();
    paper.keys().map(|(code, _, _)| code.as_str()).filter(|code| !codes.contains(code)).collect::<BTreeSet<_>>().into_iter().map(String::from).collect()
}

/// 存一次对账结果并留痕，返回对账编号。调用方提交。
#[allow(clippy::too_many_arguments)] // 对账的范围、日期、文件、结果与操作人缺一不可，拆结构体只为凑参数个数反而难读
pub fn save_run(
    connection: &Connection,
    scope_text: &str,
    first_day: NaiveDate,
    last_day: NaiveDate,
    filename: &str,
    summary: &Summary,
    rows: &[ReconcileRow],
    actor: &str,
) -> anyhow::Result<i64> {
    connection.execute(
        "INSERT INTO pilot_reconciliations(scope_text, first_day, last_day, filename, summary_json, rows_json, created_by, created_at) \
         VALUES (?,?,?,?,?,?,?,?)",
        params![
            scope_text,
            first_day.to_string(),
            last_day.to_string(),
            filename,
            serde_json::to_string(summary)?,
            serde_json::to_string(rows)?,
            actor,
            now_text()
        ],
    )?;
    let run_id = connection.last_insert_rowid();
    audit(connection, actor, "纸电双轨对账", &run_detail(run_id, scope_text, first_day, last_day, summary))?;
    Ok(run_id)
}

/// 对账留痕文字（两版共用）。
fn run_detail(run_id: i64, scope_text: &str, first_day: NaiveDate, last_day: NaiveDate, summary: &Summary) -> String {
    let counts: Vec<String> = CATEGORIES.iter().map(|c| format!("{c} {}", summary.get(*c).copied().unwrap_or_default())).collect();
    format!("对账 {run_id}：{scope_text}，{first_day}~{last_day}，{}", counts.join("、"))
}

/// 一次对账（结果页、报告用）。
#[derive(Debug, Clone, Serialize)]
pub struct ReconcileRun {
    /// 对账编号
    pub id: i64,
    /// 范围说明
    pub scope_text: String,
    /// 起止日期
    pub first_day: String,
    /// 止
    pub last_day: String,
    /// 纸表文件名
    pub filename: String,
    /// 对账人
    pub created_by: String,
    /// 对账时刻
    pub created_at: String,
}

/// 取一次对账（不存在返回 None）。
pub fn load_run(connection: &Connection, run_id: i64) -> anyhow::Result<Option<(ReconcileRun, Summary, Vec<ReconcileRow>)>> {
    let row = connection
        .query_row(
            "SELECT id, scope_text, first_day, last_day, COALESCE(filename, ''), created_by, created_at, summary_json, rows_json \
             FROM pilot_reconciliations WHERE id=?",
            [run_id],
            |row| {
                Ok((
                    ReconcileRun {
                        id: row.get(0)?,
                        scope_text: row.get(1)?,
                        first_day: row.get(2)?,
                        last_day: row.get(3)?,
                        filename: row.get(4)?,
                        created_by: row.get(5)?,
                        created_at: row.get(6)?,
                    },
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                ))
            },
        )
        .optional()?;
    let Some((run, summary, rows)) = row else { return Ok(None) };
    Ok(Some((run, serde_json::from_str(&summary)?, serde_json::from_str(&rows)?)))
}

/// 班次键 → 中文名。
fn shift_name(key: &str) -> &'static str {
    Shift::from_key(key).map(|s| s.name()).unwrap_or("")
}

/// 并行验收报告（Excel）：首页汇总（注明考核以纸表为准），第二页逐条结果。返回字节。
pub fn report_workbook(run: &ReconcileRun, summary: &Summary, rows: &[ReconcileRow]) -> anyhow::Result<Vec<u8>> {
    use rust_xlsxwriter::{Format, Workbook};
    let mut workbook = Workbook::new();
    let bold = Format::new().set_bold();
    let head = workbook.add_worksheet();
    head.set_name("汇总")?;
    head.write_string_with_format(0, 0, "试点纸电双轨对账（并行验收报告）", &bold)?;
    let facts = [
        ("口径", ASSESSMENT_NOTE.to_string()),
        ("范围", run.scope_text.clone()),
        ("日期", format!("{} ~ {}", run.first_day, run.last_day)),
        ("对账人 / 时间", format!("{} {}", run.created_by, run.created_at)),
    ];
    for (index, (label, value)) in facts.iter().enumerate() {
        head.write_string(1 + index as u32, 0, *label)?;
        head.write_string(1 + index as u32, 1, value)?;
    }
    head.write_string_with_format(6, 0, "类别", &bold)?;
    head.write_string_with_format(6, 1, "条数", &bold)?;
    for (index, name) in CATEGORIES.iter().enumerate() {
        head.write_string(7 + index as u32, 0, *name)?;
        head.write_number(7 + index as u32, 1, summary.get(*name).copied().unwrap_or_default() as f64)?;
    }
    let detail = workbook.add_worksheet();
    detail.set_name("逐条结果")?;
    let header = ["设备编号", "设备名称", "日期", "班次", "类别", "系统判定", "纸表已填", "纸表异常项", "系统异常项"];
    for (column, title) in header.iter().enumerate() {
        detail.write_string_with_format(0, column as u16, *title, &bold)?;
    }
    for (index, row) in rows.iter().enumerate() {
        let line = 1 + index as u32;
        let cells = [
            row.code.clone(),
            row.name.clone(),
            row.biz_date.clone(),
            shift_name(&row.shift_key).to_string(),
            row.category.clone(),
            row.system_state.clone(),
            if row.paper_filled { "是" } else { "否" }.to_string(),
            row.paper_abnormal.join("、"),
            row.system_abnormal.join("、"),
        ];
        for (column, value) in cells.iter().enumerate() {
            detail.write_string(line, column as u16, value)?;
        }
    }
    Ok(workbook.save_to_buffer()?)
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
