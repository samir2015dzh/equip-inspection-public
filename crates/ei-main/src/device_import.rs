//! 设备名单 Excel 导入的两步预检（主系统，内网；#11 第 2 条，#11 裁定①）。
//!
//! 在双端架构里的位置：主系统维护设备主数据（业务规格「设备主数据单独维护」：支持 Excel 导入/导出与逐台增删改），
//! 导入改完后由页面登记一次配置重发，经摆渡下发采集端。
//!
//! 两步：
//!   ① 预检：上传后只解析、比对、不落库，逐行给出「新增 / 更新 / 无变化 / 错误」与具体改动，汇总新增/更新/错误条数；
//!   ② 确认提交：只提交非错误行，逐行各自成败（每行一个保存点：一行失败只回滚这一行），结果逐行可查——
//!      不许整批静默回滚、也不许静默成功。提交时按当时的库重新核一遍（预检到提交之间别人可能改过）。
//!
//! 已存在编号只增量更新【基础字段】：名称、类别，以及 #61 加的专项维保、型号规格、制造国厂、制造日期、数控
//! （表里有这一列且值不同才改；表里没有的列不动现档）。
//! **班组受保护（项目方 2026-12-12 #11 裁定①，Rust 重写基线）**：导入不再更新班组，与应检班次、绑定模板、设备状态、
//! 二维码令牌同级——这些列即使与现档不同也一律忽略，预检里逐行注明「已忽略」；班组归属只能在设备详情页由设备员改。
//! 事业部与现档不同按错误行处理：换事业部是调拨，不许借导入改。编号的对位只看非报废设备（#11 第 5 条）。

use crate::devices::{NewDevice, create_device, find_active_by_code, shift_plan_on, status_on, update_basic};
use crate::device_profile::{DeviceProfile, ProfileEdit};
use crate::store::{audit, now_text};
use crate::templates_store::{DEVICE_HEADER_SEARCH_ROWS, ExcelFormatError, read_first_sheet};
use chrono::NaiveDate;
use ei_core::calendar::{parse_shift_plan, shift_plan_names};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// 设备状态的合法取值（业务规格 第 8 条①）。
const DEVICE_STATUSES: [&str; 4] = ["在用", "闲置", "封存", "停运"];

/// 表里一行解析出的设备（None = 表里没有这一列，表示「不改」）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SheetDevice {
    /// 编号
    pub code: String,
    /// 名称
    pub name: Option<String>,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: Option<String>,
    /// 类别
    pub category: Option<String>,
    /// 应检班次键串
    pub shift_plan: Option<String>,
    /// 状态
    pub status: Option<String>,
    /// 绑定模板名
    pub template_name: String,
    /// 出表用的附加列（#61）；#61 之前存下的待确认批次没有这一段，按「不改」读
    #[serde(default)]
    pub profile: ProfileEdit,
}

/// 预检逐行结果（可 JSON 存储）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RowCheck {
    /// Excel 行号
    pub line: usize,
    /// 编号
    pub code: String,
    /// 新增 / 更新 / 无变化 / 错误
    pub action: String,
    /// 改动（字段名, 原值, 新值）
    pub changes: Vec<(String, String, String)>,
    /// 已忽略的受保护列说明
    pub ignored: Vec<String>,
    /// 提示
    pub notes: Vec<String>,
    /// 错误原因
    pub error: Option<String>,
    /// 设备内容
    pub device: Option<SheetDevice>,
    /// 已有档案主键（更新时）
    pub device_id: Option<i64>,
    /// 绑定模板编号（新增时）
    pub template_id: Option<i64>,
}

/// 动作：新增。
pub const ACTION_ADD: &str = "新增";
/// 动作：更新。
pub const ACTION_UPDATE: &str = "更新";
/// 动作：无变化。
pub const ACTION_UNCHANGED: &str = "无变化";
/// 动作：错误。
pub const ACTION_ERROR: &str = "错误";

/// 逐行解析设备名单：坏行逐行给出原因，找不到表头整表报错（前 5 行内需有「设备编号」）。编号为空的行跳过。
pub fn parse_rows(bytes: &[u8]) -> Result<Vec<(usize, String, Result<SheetDevice, String>)>, ExcelFormatError> {
    let rows = read_first_sheet(bytes)?;
    let header = rows
        .iter()
        .take(DEVICE_HEADER_SEARCH_ROWS)
        .position(|row| row.iter().any(|t| t == "设备编号"))
        .ok_or_else(|| ExcelFormatError("未找到表头行（前 5 行内需要有一行包含「设备编号」）".into()))?;
    let columns: HashMap<String, usize> = rows[header].iter().enumerate().filter(|(_, t)| !t.is_empty()).map(|(i, t)| (t.clone(), i)).collect();
    let get = |row: &Vec<String>, name: &str| -> Option<String> { columns.get(name).map(|i| row.get(*i).cloned().unwrap_or_default()) };
    let mut parsed = Vec::new();
    for (offset, row) in rows[header + 1..].iter().enumerate() {
        let line = header + 2 + offset;
        let code = get(row, "设备编号").unwrap_or_default();
        if code.is_empty() {
            continue;
        }
        let result = (|| {
            let status = get(row, "状态").filter(|s| !s.is_empty());
            if let Some(status) = &status {
                if !DEVICE_STATUSES.contains(&status.as_str()) {
                    return Err(format!("状态「{status}」无法识别（只能是 {}）", DEVICE_STATUSES.join("/")));
                }
            }
            let division = get(row, "事业部").unwrap_or_default();
            if division.is_empty() {
                return Err("缺少事业部".to_string());
            }
            let shift_plan = match get(row, "应检班次").filter(|s| !s.is_empty()) {
                Some(text) => Some(parse_shift_plan(&text)?),
                None => None,
            };
            Ok(SheetDevice {
                code: code.clone(),
                name: get(row, "设备名称"),
                division,
                team: get(row, "班组"),
                category: get(row, "类别"),
                shift_plan,
                status,
                template_name: get(row, "绑定模板").unwrap_or_default(),
                profile: ProfileEdit::from_columns(|name| get(row, name))?,
            })
        })();
        parsed.push((line, code, result));
    }
    Ok(parsed)
}

/// 按名称找模板（同 Python device_registry.find_template_id）：先精确匹配；没有再找「以该名称开头」的唯一模板——
/// 设备名单里常省略模板名后面的括注（如名单写「数控机床日常点检表」，模板标题是「数控机床日常点检表（样例模板）」）。
/// 找不到或前缀匹配到多个时返回 None，由调用方提示导入人。
pub fn find_template_id(connection: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    if name.is_empty() {
        return Ok(None);
    }
    if let Some(id) = connection.query_row("SELECT id FROM templates WHERE name=?", [name], |row| row.get(0)).optional()? {
        return Ok(Some(id));
    }
    // LIKE 的通配符要转义（转义符用 !），名称里的 % 与 _ 按字面匹配
    let pattern = format!("{}%", name.replace('!', "!!").replace('%', "!%").replace('_', "!_"));
    let mut statement = connection.prepare("SELECT id FROM templates WHERE name LIKE ? ESCAPE '!' LIMIT 2")?;
    let candidates: Vec<i64> = statement.query_map([pattern], |row| row.get(0))?.collect::<Result<_, _>>()?;
    Ok(if candidates.len() == 1 { Some(candidates[0]) } else { None })
}

/// 预检（不落库）。allowed(事业部) 判断账号能否操作该事业部。
pub fn precheck(
    connection: &Connection,
    parsed: Vec<(usize, String, Result<SheetDevice, String>)>,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
) -> rusqlite::Result<Vec<RowCheck>> {
    precheck_with(&mut SqliteLookup(connection), parsed, allowed, today)
}

/// 预检要查的库（SQLite 版与 PostgreSQL 版各自实现，预检逻辑只有 `precheck_with` 一份）。
trait Lookup {
    type Error;
    fn template_id(&mut self, name: &str) -> Result<Option<i64>, Self::Error>;
    fn active_by_code(&mut self, code: &str) -> Result<Option<crate::devices::Device>, Self::Error>;
    fn shift_plan_on(&mut self, device_id: i64, day: NaiveDate) -> Result<String, Self::Error>;
    fn status_on(&mut self, device_id: i64, day: NaiveDate) -> Result<String, Self::Error>;
    /// 出表用的附加列现值；None = 这个库没有这些列（已封存的 SQLite 版），不比对。
    fn profile(&mut self, device_id: i64) -> Result<Option<DeviceProfile>, Self::Error>;
}

struct SqliteLookup<'a>(&'a Connection);

impl Lookup for SqliteLookup<'_> {
    type Error = rusqlite::Error;
    fn template_id(&mut self, name: &str) -> rusqlite::Result<Option<i64>> {
        find_template_id(self.0, name)
    }
    fn active_by_code(&mut self, code: &str) -> rusqlite::Result<Option<crate::devices::Device>> {
        find_active_by_code(self.0, code)
    }
    fn shift_plan_on(&mut self, device_id: i64, day: NaiveDate) -> rusqlite::Result<String> {
        shift_plan_on(self.0, device_id, day)
    }
    fn status_on(&mut self, device_id: i64, day: NaiveDate) -> rusqlite::Result<String> {
        status_on(self.0, device_id, day)
    }
    fn profile(&mut self, _device_id: i64) -> rusqlite::Result<Option<DeviceProfile>> {
        Ok(None)
    }
}

fn precheck_with<L: Lookup>(
    lookup: &mut L,
    parsed: Vec<(usize, String, Result<SheetDevice, String>)>,
    allowed: &dyn Fn(&str) -> bool,
    today: NaiveDate,
) -> Result<Vec<RowCheck>, L::Error> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut rows = Vec::new();
    for (line, code, result) in parsed {
        let mut row = RowCheck { line, code: code.clone(), action: ACTION_ERROR.into(), ..Default::default() };
        let device = match result {
            Err(error) => {
                row.error = Some(error);
                rows.push(row);
                continue;
            }
            Ok(device) => device,
        };
        row.device = Some(device.clone());
        if let Some(first) = seen.get(&code) {
            row.error = Some(format!("编号与第 {first} 行重复（同一张表里一个编号只能出现一次）"));
            rows.push(row);
            continue;
        }
        seen.insert(code.clone(), line);
        if !allowed(&device.division) {
            row.error = Some(format!("属于{}，不在本账号范围", device.division));
            rows.push(row);
            continue;
        }
        let template_id = lookup.template_id(&device.template_name)?;
        if !device.template_name.is_empty() && template_id.is_none() {
            row.error = Some(format!("绑定模板「{}」找不到", device.template_name));
            rows.push(row);
            continue;
        }
        let Some(existing) = lookup.active_by_code(&code)? else {
            row.action = ACTION_ADD.into();
            row.template_id = template_id;
            if template_id.is_none() {
                row.notes.push("未绑定模板：建档后采集端扫码会提示「尚未配置点检模板」，请尽快在设备详情页绑定".into());
            }
            rows.push(row);
            continue;
        };
        if !allowed(&existing.division) {
            row.error = Some(format!("现属{}，不在本账号范围", existing.division));
            rows.push(row);
            continue;
        }
        if device.division != existing.division {
            row.error = Some(format!(
                "事业部与现档不同（现属{}，表里写{}）：换事业部是调拨，请在设备详情页（/devices/{}）「调拨与历史可见」按调拨办理，本行不导入",
                existing.division, device.division, existing.id
            ));
            rows.push(row);
            continue;
        }
        row.device_id = Some(existing.id);
        // 基础字段：只有名称、类别（#11 裁定①：班组不在基础字段内）
        if let Some(name) = &device.name {
            if *name != existing.name {
                row.changes.push(("设备名称".into(), existing.name.clone(), name.clone()));
            }
        }
        if let Some(category) = &device.category {
            if *category != existing.category {
                row.changes.push(("类别".into(), existing.category.clone(), category.clone()));
            }
        }
        if !device.profile.is_empty() {
            if let Some(current) = lookup.profile(existing.id)? {
                row.changes.extend(device.profile.changes(&current));
            }
        }
        // 受保护列：与现档不同也不改，逐项注明已忽略
        if let Some(team) = &device.team {
            if *team != existing.team {
                row.ignored.push(format!(
                    "班组（表里「{team}」，现为「{}」；班组受保护，请在设备详情页由设备员改）",
                    if existing.team.is_empty() { "无" } else { &existing.team }
                ));
            }
        }
        if let Some(plan) = &device.shift_plan {
            let current = lookup.shift_plan_on(existing.id, today)?;
            if *plan != current {
                row.ignored.push(format!("应检班次（表里「{}」，现行「{}」）", shift_plan_names(plan), shift_plan_names(&current)));
            }
        }
        if template_id.is_some() && template_id != existing.template_id {
            row.ignored.push(format!("绑定模板（表里「{}」）", device.template_name));
        }
        if let Some(status) = &device.status {
            let current = lookup.status_on(existing.id, today)?;
            if *status != current {
                row.ignored.push(format!("设备状态（表里「{status}」，现为「{current}」）"));
            }
        }
        row.action = if row.changes.is_empty() { ACTION_UNCHANGED.into() } else { ACTION_UPDATE.into() };
        rows.push(row);
    }
    Ok(rows)
}

/// {动作: 行数}。
pub fn summarize(rows: &[RowCheck]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = [ACTION_ADD, ACTION_UPDATE, ACTION_UNCHANGED, ACTION_ERROR].iter().map(|a| (a.to_string(), 0)).collect();
    for row in rows {
        *counts.entry(row.action.clone()).or_default() += 1;
    }
    counts
}

/// 存成待确认批次，返回批次编号。
pub fn save_preview(connection: &Connection, filename: &str, rows: &[RowCheck], actor: &str) -> anyhow::Result<i64> {
    connection.execute(
        "INSERT INTO device_import_batches(filename, created_by, created_at, rows_json) VALUES (?,?,?,?)",
        params![filename, actor, now_text(), serde_json::to_string(rows)?],
    )?;
    let id = connection.last_insert_rowid();
    let counts = summarize(rows);
    audit(
        connection,
        actor,
        "设备名单导入预检",
        &format!("批次 {id}（{filename}）：新增 {}、更新 {}、无变化 {}、错误 {}，尚未提交", counts[ACTION_ADD], counts[ACTION_UPDATE], counts[ACTION_UNCHANGED], counts[ACTION_ERROR]),
    )?;
    Ok(id)
}

/// 批次：（状态, 预检逐行, 提交逐行）。
pub fn load_batch(connection: &Connection, id: i64) -> anyhow::Result<Option<(String, Vec<RowCheck>, Option<Vec<(usize, String, bool, String)>>)>> {
    let row: Option<(String, String, Option<String>)> = connection
        .query_row("SELECT state, rows_json, results_json FROM device_import_batches WHERE id=?", [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    let Some((state, rows_json, results_json)) = row else { return Ok(None) };
    let results = match results_json {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    };
    Ok(Some((state, serde_json::from_str(&rows_json)?, results)))
}

/// 确认提交：只提交非错误行，逐行保存点各自成败。返回逐行结果（行号, 编号, 成功, 说明）。
pub fn commit_batch(connection: &Connection, id: i64, actor: &str, allowed: &dyn Fn(&str) -> bool, today: NaiveDate) -> anyhow::Result<Vec<(usize, String, bool, String)>> {
    let (state, rows, _) = load_batch(connection, id)?.ok_or_else(|| anyhow::anyhow!("批次不存在"))?;
    anyhow::ensure!(state == "previewed", "该批次已提交过，不能重复提交");
    let mut results = Vec::new();
    for row in rows.iter().filter(|r| r.action == ACTION_ADD || r.action == ACTION_UPDATE) {
        let Some(device) = &row.device else { continue };
        connection.execute_batch("SAVEPOINT import_row")?;
        let outcome: anyhow::Result<String> = (|| {
            anyhow::ensure!(allowed(&device.division), "不在本账号范围");
            if row.action == ACTION_ADD {
                // 提交时按当时的库重新核一遍：预检后别人可能已建了同编号设备
                anyhow::ensure!(find_active_by_code(connection, &device.code)?.is_none(), "编号已被他人新增，请重新预检");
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
                create_device(connection, &new, actor, today)?;
                Ok("已新增".into())
            } else {
                let existing = find_active_by_code(connection, &device.code)?.ok_or_else(|| anyhow::anyhow!("设备已不在（可能已报废），请重新预检"))?;
                anyhow::ensure!(existing.division == device.division, "事业部已变化，请重新预检");
                let name = device.name.clone().unwrap_or(existing.name.clone());
                let category = device.category.clone().unwrap_or(existing.category.clone());
                update_basic(connection, existing.id, &name, &category)?;
                audit(connection, actor, "名单导入更新", &format!("{}：{:?}", device.code, row.changes))?;
                Ok("已更新".into())
            }
        })();
        match outcome {
            Ok(text) => {
                connection.execute_batch("RELEASE import_row")?;
                results.push((row.line, row.code.clone(), true, text));
            }
            Err(error) => {
                connection.execute_batch("ROLLBACK TO import_row; RELEASE import_row")?;
                results.push((row.line, row.code.clone(), false, format!("{error}")));
            }
        }
    }
    connection.execute(
        "UPDATE device_import_batches SET state='committed', committed_by=?, committed_at=?, results_json=? WHERE id=?",
        params![actor, now_text(), serde_json::to_string(&results)?, id],
    )?;
    let ok = results.iter().filter(|r| r.2).count();
    audit(connection, actor, "设备名单导入提交", &format!("批次 {id}：成功 {ok}、失败 {}", results.len() - ok))?;
    Ok(results)
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
