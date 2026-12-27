//! 设备名单里出表用的附加列：专项维保（出表时编号带星号）、型号规格、制造国厂、制造日期、数控（工单 #61，主系统，内网）。
//!
//! 在双端架构里的位置：主系统设备主数据的一部分（业务规格「设备主数据单独维护」），只供内网出表，不下发采集端。
//! 来源（项目方 2026-12-22 定「设备名单加几列」）：名单 Excel 导入带这几列，或在设备详情页逐台改。
//! 本文件是表格文字与字段的互转和比对；读写库在 `pg`。单独成一个结构、不并进 `devices::Device`：点检主流程用不到这些列。

use serde::{Deserialize, Serialize};

/// 每项文字最多几个字（型号规格里带尺寸、配置，留足；防误粘整段文字）。
pub const MAX_TEXT_CHARS: usize = 100;

/// 「制造日期」列的表头。这一列是原文照存的文字（厂里习惯写「2008.5」），名单导入读它时要分清 Excel 里是文本格、
/// 数值格还是日期格（工单 #78③，见 `device_import::made_on_number_cell_note`）。
pub const HEADER_MADE_ON: &str = "制造日期";
/// 名单导入/导出里这几列的表头（顺序即导出顺序）。
pub const HEADERS: [&str; 5] = ["专项维保", "型号规格", "制造国厂", HEADER_MADE_ON, "数控"];

/// 一台设备的附加列现值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DeviceProfile {
    /// 专项维保设备
    pub special_care: bool,
    /// 型号规格
    pub model: String,
    /// 制造国厂
    pub maker: String,
    /// 制造日期（原文）
    pub made_on: String,
    /// 数控设备
    pub cnc: bool,
}

/// 是/否写进名单表的文字：否写空，表面干净，导回来仍是否。
fn flag_text(flag: bool) -> String {
    if flag { "是".into() } else { String::new() }
}

impl DeviceProfile {
    /// 名单导出的五格（顺序同 HEADERS）。
    pub fn sheet_cells(&self) -> [String; 5] {
        [
            flag_text(self.special_care),
            self.model.clone(),
            self.maker.clone(),
            self.made_on.clone(),
            flag_text(self.cnc),
        ]
    }
}

/// 一次改动：None = 表里没有这一列，不改现值。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileEdit {
    /// 专项维保设备
    pub special_care: Option<bool>,
    /// 型号规格
    pub model: Option<String>,
    /// 制造国厂
    pub maker: Option<String>,
    /// 制造日期（原文）
    pub made_on: Option<String>,
    /// 数控设备
    pub cnc: Option<bool>,
}

/// 是/否列的认法：空、否 = 否；是、√、星号，以及专项明细表「数控」列里用的「数」「数控」= 是；其它报错，不猜。
fn parse_flag(header: &str, text: &str) -> Result<bool, String> {
    match text.trim() {
        "" | "否" => Ok(false),
        "是" | "√" | "*" | "＊" | "★" => Ok(true),
        "数" | "数控" if header == "数控" => Ok(true),
        other => Err(format!("「{header}」只能填 是 / 否（空着按否），表里写的是「{other}」")),
    }
}

fn checked_text(header: &str, text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("「{header}」最多 {MAX_TEXT_CHARS} 个字"));
    }
    Ok(text.to_string())
}

impl ProfileEdit {
    /// 由表格一行取值：get(表头) 返回 None 表示表里没有这一列。
    pub fn from_columns(get: impl Fn(&str) -> Option<String>) -> Result<ProfileEdit, String> {
        let flag = |header: &str| get(header).map(|t| parse_flag(header, &t)).transpose();
        let text = |header: &str| get(header).map(|t| checked_text(header, &t)).transpose();
        Ok(ProfileEdit {
            special_care: flag(HEADERS[0])?,
            model: text(HEADERS[1])?,
            maker: text(HEADERS[2])?,
            made_on: text(HEADERS[3])?,
            cnc: flag(HEADERS[4])?,
        })
    }

    /// 五列都没给（老的导入表）。
    pub fn is_empty(&self) -> bool {
        *self == ProfileEdit::default()
    }

    /// 改动落到现值上得出新值。
    pub fn apply(&self, current: &DeviceProfile) -> DeviceProfile {
        DeviceProfile {
            special_care: self.special_care.unwrap_or(current.special_care),
            model: self.model.clone().unwrap_or_else(|| current.model.clone()),
            maker: self.maker.clone().unwrap_or_else(|| current.maker.clone()),
            made_on: self.made_on.clone().unwrap_or_else(|| current.made_on.clone()),
            cnc: self.cnc.unwrap_or(current.cnc),
        }
    }

    /// 与现值不同的列（表头, 原值, 新值），给导入预检与操作留痕。
    pub fn changes(&self, current: &DeviceProfile) -> Vec<(String, String, String)> {
        let (before, after) = (current.sheet_cells(), self.apply(current).sheet_cells());
        HEADERS
            .iter()
            .zip(before.into_iter().zip(after))
            .filter(|(_, (old, new))| old != new)
            .map(|(header, (old, new))| (header.to_string(), old, new))
            .collect()
    }
}

/// PostgreSQL 读写。
pub mod pg;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 是否列只认约定写法_没有的列不改() {
        let edit = ProfileEdit::from_columns(|h| match h {
            "专项维保" => Some("*".into()),
            "数控" => Some("数".into()),
            "型号规格" => Some(" CK6140 ".into()),
            _ => None,
        })
        .expect("认得");
        assert_eq!((edit.special_care, edit.cnc, edit.model.as_deref()), (Some(true), Some(true), Some("CK6140")));
        assert_eq!(edit.maker, None, "表里没有的列不改");
        let current = DeviceProfile { maker: "某厂".into(), ..Default::default() };
        assert_eq!(edit.apply(&current).maker, "某厂");
        assert_eq!(edit.changes(&current).len(), 3);
        assert!(edit.changes(&edit.apply(&current)).is_empty(), "改过之后再导同一张表没有变化");
        let why = ProfileEdit::from_columns(|h| (h == "专项维保").then(|| "大概".into())).unwrap_err();
        assert!(why.contains("只能填 是 / 否"), "{why}");
    }
}
