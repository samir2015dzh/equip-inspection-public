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
//!
//! 「新增」行的班组（工单 #78④，项目方 2026-12-23 定）：表里填了班组、本事业部又还没建这个班组的，这一行按错误行拒绝，
//! 提示「请先到班组页新建」（与手工新增设备同一句话，`devices::team_not_found_text`），导入不自动建班组；没填班组的照常新增。
//! 预检与确认两步都核：预检之后班组没有了（被删、改名），确认时这一行明确失败、其余行照常。
//! 「更新」行不看、不改班组的口径不变（#11 裁定①）；调拨时自动建班组的做法（`pilot`）也不变。
//!
//! 「制造日期」这一列按 Excel 里的格子种类读（工单 #78③，项目方 2026-12-23 定）：日期格读成 `2015-06-01` 这样的完整日期
//! （之前存成序列号 42156）；数值格存不住末尾的 0（填 2008.10 存成 2008.1，读不回来），预检页在这一行当场提示
//! 「请把这一列设成文本后重新上传」。读表在 `templates_store::read_first_sheet_cells`。

use crate::devices::{Device, team_not_found_text};
use crate::device_profile::{DeviceProfile, HEADER_MADE_ON, ProfileEdit};
use crate::templates_store::{CellKind, DEVICE_HEADER_SEARCH_ROWS, ExcelFormatError, SheetCell, read_first_sheet_cells};
use chrono::NaiveDate;
use ei_core::calendar::{parse_shift_plan, shift_plan_names};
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
    /// 出表用的附加列（#61）
    pub profile: ProfileEdit,
    /// 读表时就看得出、这一行真要写入时得让导入人知道的话（工单 #78③：「制造日期」是数值格）。
    /// 预检把它放进这一行的「说明」
    pub sheet_notes: Vec<String>,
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

/// 「制造日期」这一格是数值格时给导入人的提示（工单 #78③，项目方 2026-12-23 定：预检页当场提示）；不是数值格返回 None。
/// 数值格里 Excel 存的是数，不是键入的字：键入 2008.10（10 月）存下的是 2008.1，末尾的 0 在文件里已经没有了，
/// 系统读不回来，只能把读到的值摆出来、说清原因和办法，由导入人核对。日期格读成完整日期、文本格原样读，都不用提示。
fn made_on_number_cell_note(cell: &SheetCell) -> Option<String> {
    (cell.kind == CellKind::Number).then(|| {
        format!(
            "「{HEADER_MADE_ON}」这一格是数值格式，读到的是「{}」。数值格式存不住末尾的 0（填 2008.10 会被 Excel 存成 2008.1），\
             请把这一列设成文本后重新上传；读到的值本来就对的可以直接提交",
            cell.text
        )
    })
}

/// 逐行解析设备名单：坏行逐行给出原因，找不到表头整表报错（前 5 行内需有「设备编号」）。编号为空的行跳过。
pub fn parse_rows(bytes: &[u8]) -> Result<Vec<(usize, String, Result<SheetDevice, String>)>, ExcelFormatError> {
    let rows = read_first_sheet_cells(bytes)?;
    let header = rows
        .iter()
        .take(DEVICE_HEADER_SEARCH_ROWS)
        .position(|row| row.iter().any(|cell| cell.text == "设备编号"))
        .ok_or_else(|| ExcelFormatError("未找到表头行（前 5 行内需要有一行包含「设备编号」）".into()))?;
    let columns: HashMap<String, usize> = rows[header].iter().enumerate().filter(|(_, cell)| !cell.text.is_empty()).map(|(i, cell)| (cell.text.clone(), i)).collect();
    let get = |row: &Vec<SheetCell>, name: &str| -> Option<String> { columns.get(name).map(|i| row.get(*i).map(|cell| cell.text.clone()).unwrap_or_default()) };
    let made_on_cell = |row: &Vec<SheetCell>| -> Option<SheetCell> { columns.get(HEADER_MADE_ON).and_then(|i| row.get(*i)).cloned() };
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
                sheet_notes: made_on_cell(row).as_ref().and_then(made_on_number_cell_note).into_iter().collect(),
            })
        })();
        parsed.push((line, code, result));
    }
    Ok(parsed)
}

/// 预检要查的库（实现在 `device_import::pg`，预检逻辑只有 `precheck_with` 一份）。
trait Lookup {
    type Error;
    fn template_id(&mut self, name: &str) -> Result<Option<i64>, Self::Error>;
    fn active_by_code(&mut self, code: &str) -> Result<Option<crate::devices::Device>, Self::Error>;
    fn shift_plan_on(&mut self, device_id: i64, day: NaiveDate) -> Result<String, Self::Error>;
    fn status_on(&mut self, device_id: i64, day: NaiveDate) -> Result<String, Self::Error>;
    /// 出表用的附加列现值；None = 这个库没有这些列，不比对。
    fn profile(&mut self, device_id: i64) -> Result<Option<DeviceProfile>, Self::Error>;
    /// 这个事业部下是否已建这个班组（工单 #78④：新增行的班组要先建好）。
    fn team_exists(&mut self, division: &str, team: &str) -> Result<bool, Self::Error>;
}

/// 新增行要归到的班组（没填、填空都是「不归班组」，返回 None）。
pub(crate) fn team_to_join(device: &SheetDevice) -> Option<&str> {
    device.team.as_deref().filter(|team| !team.is_empty())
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
            // 工单 #78④：新增行的班组得是本事业部已经建好的；没建的拒绝这一行、请先到班组页新建，导入不自动建班组
            if let Some(team) = team_to_join(&device)
                && !lookup.team_exists(&device.division, team)?
            {
                row.error = Some(team_not_found_text(&device.division, team));
                rows.push(row);
                continue;
            }
            row.action = ACTION_ADD.into();
            row.template_id = template_id;
            if template_id.is_none() {
                row.notes.push("未绑定模板：建档后采集端扫码会提示「尚未配置点检模板」，请尽快在设备详情页绑定".into());
            }
            // 新增行表里的值都会写进新档案：读表时备下的提示（「制造日期」是数值格，工单 #78③）当场给出
            row.notes.extend(device.sheet_notes.iter().cloned());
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
        let profile = if device.profile.is_empty() { None } else { lookup.profile(existing.id)? };
        row.changes = update_changes(&device, &existing, profile.as_ref());
        // 「制造日期」是数值格的提示（工单 #78③）只在这一格真要改现档时给：读到的值与现档相同的行不打扰导入人
        if row.changes.iter().any(|(field, _, _)| field == HEADER_MADE_ON) {
            row.notes.extend(device.sheet_notes.iter().cloned());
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

/// 更新行要改的列（列名, 原值, 新值）：预检列给人看，确认提交时在锁下再算一遍来比（工单 #99：预检之后别人改过的，不能盖掉）。
/// 基础字段只有名称、类别（#11 裁定①：班组不在基础字段内），加出表用的附加列。
fn update_changes(device: &SheetDevice, existing: &Device, profile: Option<&crate::device_profile::DeviceProfile>) -> Vec<(String, String, String)> {
    let mut changes = Vec::new();
    for (field, wanted, current) in [("设备名称", &device.name, &existing.name), ("类别", &device.category, &existing.category)] {
        if let Some(wanted) = wanted.as_ref().filter(|wanted| *wanted != current) {
            changes.push((field.to_string(), current.clone(), wanted.clone()));
        }
    }
    if let Some(current) = profile {
        changes.extend(device.profile.changes(current));
    }
    changes
}

/// {动作: 行数}。
pub fn summarize(rows: &[RowCheck]) -> HashMap<String, usize> {
    let mut counts: HashMap<String, usize> = [ACTION_ADD, ACTION_UPDATE, ACTION_UNCHANGED, ACTION_ERROR].iter().map(|a| (a.to_string(), 0)).collect();
    for row in rows {
        *counts.entry(row.action.clone()).or_default() += 1;
    }
    counts
}

/// 确认提交时班组已经不在了（预检之后被删、改名）给导入人的话：
/// 原因与办法同预检（[`team_not_found_text`]），再说明这一行怎么补。
pub(crate) fn team_gone_text(division: &str, team: &str) -> String {
    format!("{}；这一行没有导入，建好班组后请重新上传预检", team_not_found_text(division, team))
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
