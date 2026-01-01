//! 点检模板：Excel 解析、版本发布与固化、按记录取所用版本（主系统，内网）。
//!
//! 在双端架构里的位置：模板在内网维护，现行版本经配置包下发采集端；采集端提交时回带填表所用的模板编号与版本号，
//! 摆渡导入时据此固化记录所用的版本（#10 第 2 条），数值超限按【该版本】的阈值与开闭重判，事后改模板不重算历史。
//!
//! 模板口径（业务规格 已定口径第 1 条）：按现有 Excel 模板数字化；表头前 10 行内含「点检项目」；逐项推断填法
//! （有「填法」列按列值；否则「正常范围」能解析出范围的判数值项，其余打勾项）；模板里所有项都是每班要填的日检项
//! （第 10 条：「周期」列写了周检/月检也一律按日检，不做到期校验）。
//! #20 三期起管理端上传只生成草稿，核对后才发布（template_drafts，#10 第 6 条）；本文件的 publish_version 只留给种子直接发布。

use calamine::{Data, Reader};
use ei_core::calendar::FactoryTime;
use ei_core::item_rules::{FillKind, ItemRule, NormalRange, parse_normal_range};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

/// 表头最多在前几行里找：真实模板常有 1–3 行标题/说明，留足余量（Python 版同为 10）。
const TEMPLATE_HEADER_SEARCH_ROWS: usize = 10;
/// 设备名单表头最多在前几行里找（Python 版同为 5）。
pub const DEVICE_HEADER_SEARCH_ROWS: usize = 5;
/// 「必填」「关键安全项」列认作「是」的写法。
const YES_WORDS: [&str; 7] = ["是", "必填", "Y", "y", "1", "√", "✓"];

/// 模板里一个点检项的完整定义（版本快照里存的就是它）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemDef {
    /// 稳定编号（发布时按名称对位分配；解析阶段为 0）
    pub id: i64,
    /// 序号
    pub seq: i64,
    /// 部位
    pub part: String,
    /// 名称（模板内唯一键）
    pub name: String,
    /// 点检标准
    pub standard: String,
    /// 点检方法
    pub method: String,
    /// 填法
    pub fill_kind: FillKind,
    /// 正常范围（只数值项有）
    pub range: Option<NormalRange>,
    /// 必填（数值/文字项没填值不收，#10 第 6 条）
    pub required: bool,
    /// 关键安全项（#12 第 2 条）
    pub safety_critical: bool,
    /// 「正常范围」原文
    pub range_source: String,
}

impl ItemDef {
    /// 判定规则。
    pub fn rule(&self) -> ItemRule {
        ItemRule { fill_kind: self.fill_kind, range: self.range.clone() }
    }
}

/// Excel 格式不符合约定，内容直接展示给导入人。
#[derive(Debug)]
pub struct ExcelFormatError(pub String);

impl std::fmt::Display for ExcelFormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ExcelFormatError {}

/// 读出第一个工作表的全部行（单元格转成去空白的文本）。
pub fn read_first_sheet(bytes: &[u8]) -> Result<Vec<Vec<String>>, ExcelFormatError> {
    let mut workbook = calamine::open_workbook_auto_from_rs(Cursor::new(bytes.to_vec()))
        .map_err(|e| ExcelFormatError(format!("无法读取 Excel 文件（需要 .xlsx 格式）：{e}")))?;
    let range = workbook
        .worksheet_range_at(0)
        .ok_or_else(|| ExcelFormatError("Excel 文件里没有工作表".into()))?
        .map_err(|e| ExcelFormatError(format!("无法读取 Excel 工作表：{e}")))?;
    Ok(range
        .rows()
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    Data::Empty => String::new(),
                    Data::Float(value) if value.fract() == 0.0 => format!("{}", *value as i64),
                    other => other.to_string().trim().to_string(),
                })
                .collect()
        })
        .collect())
}

fn column_map(header: &[String]) -> std::collections::HashMap<String, usize> {
    header.iter().enumerate().filter(|(_, t)| !t.is_empty()).map(|(i, t)| (t.clone(), i)).collect()
}

fn cell(row: &[String], columns: &std::collections::HashMap<String, usize>, name: &str) -> String {
    columns.get(name).and_then(|i| row.get(*i)).cloned().unwrap_or_default()
}

/// 解析点检表模板，返回（模板名, 点检项列表）。规则见模块说明。
pub fn parse_template(bytes: &[u8], fallback_title: &str) -> Result<(String, Vec<ItemDef>), ExcelFormatError> {
    let rows = read_first_sheet(bytes)?;
    let mut title = None;
    let mut header = None;
    for (index, row) in rows.iter().take(TEMPLATE_HEADER_SEARCH_ROWS).enumerate() {
        if title.is_none() {
            title = row.iter().find(|t| t.contains("点检表")).cloned();
        }
        if row.iter().any(|t| t == "点检项目") {
            header = Some(index);
            break;
        }
    }
    let header = header.ok_or_else(|| ExcelFormatError("未找到表头行（前 10 行内需要有一行包含「点检项目」）".into()))?;
    let columns = column_map(&rows[header]);
    let mut items = Vec::new();
    for row in &rows[header + 1..] {
        let name = cell(row, &columns, "点检项目");
        if name.is_empty() {
            continue;
        }
        let range_source = cell(row, &columns, "正常范围");
        let normal_range = parse_normal_range(&range_source);
        let fill_kind = FillKind::from_chinese(&cell(row, &columns, "填法"))
            .unwrap_or(if normal_range.is_some() { FillKind::Numeric } else { FillKind::Check });
        items.push(ItemDef {
            id: 0,
            seq: items.len() as i64 + 1,
            part: cell(row, &columns, "点检部位"),
            name,
            standard: cell(row, &columns, "点检标准"),
            method: cell(row, &columns, "点检方法"),
            fill_kind,
            range: if fill_kind == FillKind::Numeric { normal_range } else { None },
            required: YES_WORDS.contains(&cell(row, &columns, "必填").as_str()),
            safety_critical: YES_WORDS.contains(&cell(row, &columns, "关键安全项").as_str()),
            range_source,
        });
    }
    if items.is_empty() {
        return Err(ExcelFormatError("表头下面没有读到任何点检项".into()));
    }
    let mut names: Vec<&str> = items.iter().map(|i| i.name.as_str()).collect();
    names.sort();
    let duplicated: Vec<&str> = names.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]).collect();
    if !duplicated.is_empty() {
        // 点检项名称是模板内的唯一键（改版时靠它保留历史记录的对应关系），不能重名
        return Err(ExcelFormatError(format!("点检项目名称重复：{}", duplicated.join("、"))));
    }
    Ok((title.unwrap_or_else(|| fallback_title.to_string()), items))
}

/// 发布结果。
pub struct Published {
    /// 模板编号
    pub template_id: i64,
    /// 版本号
    pub version: i64,
    /// 是否真的生成了新版本（seed 遇到内容相同时不生成）
    pub created: bool,
    /// 变更说明
    pub change_summary: String,
}

/// 按名称对位分配点检项稳定编号（同一模板内改版不换编号）。
fn assign_item_ids(connection: &Connection, template_id: i64, items: &mut [ItemDef]) -> rusqlite::Result<()> {
    for item in items.iter_mut() {
        connection.execute("INSERT OR IGNORE INTO template_items(template_id, name) VALUES (?,?)", params![template_id, item.name])?;
        item.id = connection.query_row(
            "SELECT id FROM template_items WHERE template_id=? AND name=?",
            params![template_id, item.name],
            |row| row.get(0),
        )?;
    }
    Ok(())
}

/// 发布一个模板版本（不存在就建模板）。only_if_changed=true 时内容与现行版本相同就不生成新版本（种子可重复执行）。
pub fn publish_version(
    connection: &Connection,
    name: &str,
    mut items: Vec<ItemDef>,
    actor: &str,
    source: &str,
    only_if_changed: bool,
) -> anyhow::Result<Published> {
    connection.execute(
        "INSERT OR IGNORE INTO templates(name, created_at) VALUES (?,?)",
        params![name, crate::store::now_text()],
    )?;
    let template_id: i64 = connection.query_row("SELECT id FROM templates WHERE name=?", [name], |row| row.get(0))?;
    assign_item_ids(connection, template_id, &mut items)?;
    let previous = current_items(connection, template_id)?;
    let current_version: Option<i64> =
        connection.query_row("SELECT current_version FROM templates WHERE id=?", [template_id], |row| row.get(0))?;
    if only_if_changed && previous.as_ref() == Some(&items) {
        return Ok(Published { template_id, version: current_version.unwrap_or(1), created: false, change_summary: "内容未变".into() });
    }
    let change_summary = match &previous {
        None => format!("首版，{} 个点检项", items.len()),
        Some(before) => change_summary(before, &items),
    };
    let version = current_version.unwrap_or(0) + 1;
    connection.execute(
        "INSERT INTO template_versions(template_id, version, items_json, change_summary, source, published_by, published_at) VALUES (?,?,?,?,?,?,?)",
        params![template_id, version, serde_json::to_string(&items)?, change_summary, source, actor, crate::store::now_text()],
    )?;
    connection.execute("UPDATE templates SET current_version=? WHERE id=?", params![version, template_id])?;
    crate::store::audit(connection, actor, "发布模板版本", &format!("{name} v{version}：{change_summary}"))?;
    Ok(Published { template_id, version, created: true, change_summary })
}

/// 两个版本的差异说明（新增/删除/改动的点检项）。
pub fn change_summary(before: &[ItemDef], after: &[ItemDef]) -> String {
    let added: Vec<&str> = after.iter().filter(|a| !before.iter().any(|b| b.id == a.id)).map(|a| a.name.as_str()).collect();
    let removed: Vec<&str> = before.iter().filter(|b| !after.iter().any(|a| a.id == b.id)).map(|b| b.name.as_str()).collect();
    let changed: Vec<&str> = after
        .iter()
        .filter(|a| before.iter().any(|b| b.id == a.id && *b != **a))
        .map(|a| a.name.as_str())
        .collect();
    let mut parts = Vec::new();
    if !added.is_empty() {
        parts.push(format!("新增 {}", added.join("、")));
    }
    if !removed.is_empty() {
        parts.push(format!("删除 {}", removed.join("、")));
    }
    if !changed.is_empty() {
        parts.push(format!("改动 {}", changed.join("、")));
    }
    if parts.is_empty() { "内容与上一版相同（重新发布）".into() } else { parts.join("；") }
}

/// 某模板某版本的点检项；不存在返回 None。
pub fn version_items(connection: &Connection, template_id: i64, version: i64) -> anyhow::Result<Option<Vec<ItemDef>>> {
    let json: Option<String> = connection
        .query_row(
            "SELECT items_json FROM template_versions WHERE template_id=? AND version=?",
            params![template_id, version],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match json {
        Some(text) => Some(serde_json::from_str(&text)?),
        None => None,
    })
}

/// 模板现行版本的点检项；还没有发布过返回 None。
pub fn current_items(connection: &Connection, template_id: i64) -> anyhow::Result<Option<Vec<ItemDef>>> {
    let version: Option<i64> = connection
        .query_row("SELECT current_version FROM templates WHERE id=?", [template_id], |row| row.get(0))
        .optional()?
        .flatten();
    match version {
        Some(v) => version_items(connection, template_id, v),
        None => Ok(None),
    }
}

/// 现行版本号。
pub fn current_version(connection: &Connection, template_id: i64) -> rusqlite::Result<Option<i64>> {
    Ok(connection
        .query_row("SELECT current_version FROM templates WHERE id=?", [template_id], |row| row.get(0))
        .optional()?
        .flatten())
}

/// 取一条记录应固化的模板版本（#10 第 2 条）：采集端回带的模板与版本在库里查得到就用它；
/// 对不上（老包、版本号错）时按设备现绑模板在收到时刻已发布的最新版本，再没有就用现行版本。
/// 返回（模板编号, 版本号, 该版本点检项）；设备没绑模板且包里也对不上时返回 None。
pub fn frozen_version_for(
    connection: &Connection,
    device_template_id: Option<i64>,
    payload_template_id: i64,
    payload_version: i64,
    received_at: &FactoryTime,
) -> anyhow::Result<Option<(i64, i64, Vec<ItemDef>)>> {
    if let Some(items) = version_items(connection, payload_template_id, payload_version)? {
        return Ok(Some((payload_template_id, payload_version, items)));
    }
    let Some(template_id) = device_template_id else { return Ok(None) };
    let mut statement = connection.prepare("SELECT version, published_at FROM template_versions WHERE template_id=? ORDER BY version")?;
    let versions: Vec<(i64, String)> =
        statement.query_map([template_id], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?;
    let chosen = versions
        .iter()
        .filter(|(_, at)| ei_core::calendar::parse_moment(at).is_some_and(|t| t <= *received_at))
        .next_back()
        .or(versions.last());
    match chosen {
        Some((version, _)) => Ok(version_items(connection, template_id, *version)?.map(|items| (template_id, *version, items))),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 rust_xlsxwriter 造一份模板 Excel。
    pub fn template_xlsx(rows: &[[&str; 7]]) -> Vec<u8> {
        let mut workbook = rust_xlsxwriter::Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.write_string(0, 0, "数控车床日常点检表").expect("写");
        for (c, h) in ["序号", "点检部位", "点检项目", "点检标准", "点检方法", "周期", "正常范围"].iter().enumerate() {
            sheet.write_string(1, c as u16, *h).expect("写");
        }
        for (r, row) in rows.iter().enumerate() {
            for (c, v) in row.iter().enumerate() {
                sheet.write_string(r as u32 + 2, c as u16, *v).expect("写");
            }
        }
        workbook.save_to_buffer().expect("保存")
    }

    #[test]
    fn 模板解析推断填法与范围() {
        let bytes = template_xlsx(&[
            ["1", "主轴", "主轴运转声音", "无异响", "耳听", "日检", ""],
            ["2", "液压", "液压系统压力", "压力稳定", "看表", "周检", "0.4–0.6 MPa"],
        ]);
        let (title, items) = parse_template(&bytes, "x").expect("解析");
        assert_eq!(title, "数控车床日常点检表");
        assert_eq!(items[0].fill_kind, FillKind::Check);
        assert_eq!(items[1].fill_kind, FillKind::Numeric);
        assert_eq!(items[1].range.as_ref().and_then(|r| r.high), Some(0.6));
        assert!(parse_template(b"not excel", "x").is_err());
    }
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
