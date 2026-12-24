//! 点检项判定口径：数值范围的解析（含开闭区间）、超限判定、范围的文字表述。
//!
//! 在双端架构里的位置：两端共用的纯函数。
//!   - 主系统（内网）：模板导入解析、摆渡导入时按【记录固化的模板版本】重判数值超限；
//!   - 采集端（外网）：提交时的自动判异常；填表页实时飘红的页面脚本是同口径的一份 JS
//!     （ei-collector 的 fill.html 里 `outOfRange`），改这里的口径必须同步改那里。
//!
//! 判定口径（业务规格 已定口径第 1 条「逐项推断填法：打勾/数值/数值带范围/文字」，#10 第 5 条补强）：
//!   - 数值范围显式记录开闭：只写「0.4–0.6」「15~40」这类区间时默认闭区间（含边界值）；
//!   - 可以只有一侧边界（如「≤ 80 ℃」），没写的一侧不限；
//!   - 只有数值项才自动判定：值落在范围外 → 判异常；值不是数字 → 不自动判定，以操作者自选为准；
//!   - 文字项一律不从文字里判异常：文字只作备注，正常/异常由独立开关决定；打勾项只有正常/异常开关。

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// 点检项填法（业务规格 第 1 条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FillKind {
    /// 打勾：只选 正常/异常
    Check,
    /// 数值：填实测值；带正常范围时超限自动判异常
    Numeric,
    /// 文字：文字只作备注，正常/异常靠独立开关
    Text,
}

impl FillKind {
    /// 库里存的键。
    pub fn key(self) -> &'static str {
        match self {
            FillKind::Check => "check",
            FillKind::Numeric => "numeric",
            FillKind::Text => "text",
        }
    }

    /// 中文名。
    pub fn name(self) -> &'static str {
        match self {
            FillKind::Check => "打勾",
            FillKind::Numeric => "数值",
            FillKind::Text => "文字",
        }
    }

    /// 由键还原，认不出的按打勾项（最保守：不自动判定）。
    pub fn from_key(key: &str) -> FillKind {
        match key {
            "numeric" => FillKind::Numeric,
            "text" => FillKind::Text,
            _ => FillKind::Check,
        }
    }

    /// 由模板「填法」列的中文还原。
    pub fn from_chinese(text: &str) -> Option<FillKind> {
        match text.trim() {
            "打勾" => Some(FillKind::Check),
            "数值" => Some(FillKind::Numeric),
            "文字" => Some(FillKind::Text),
            _ => None,
        }
    }
}

/// 正常范围（开闭显式记录）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct NormalRange {
    /// 下限；None = 不限
    pub low: Option<f64>,
    /// 上限；None = 不限
    pub high: Option<f64>,
    /// 下限是否含边界
    pub low_inclusive: bool,
    /// 上限是否含边界
    pub high_inclusive: bool,
    /// 单位（如 MPa、℃）
    pub unit: String,
}

/// 判定所需的点检项规则（模板版本里固化的那一份）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemRule {
    /// 填法
    pub fill_kind: FillKind,
    /// 正常范围（只对数值项有意义）
    pub range: Option<NormalRange>,
}

/// 点检结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// 正常
    Normal,
    /// 异常
    Abnormal,
}

impl Status {
    /// 库里存的键。
    pub fn key(self) -> &'static str {
        match self {
            Status::Normal => "normal",
            Status::Abnormal => "abnormal",
        }
    }

    /// 由键还原：只有明确的 abnormal 才是异常。
    pub fn from_key(key: &str) -> Status {
        if key == "abnormal" { Status::Abnormal } else { Status::Normal }
    }
}

const NUMBER: &str = r"[-+]?\d+(?:\.\d+)?";

fn bracket_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    // 显式区间写法：[0.4, 0.6]、(0.4,0.6]、［15，40）——方括号含边界、圆括号不含（全角括号、逗号同样认）
    PATTERN.get_or_init(|| {
        Regex::new(&format!(r"([\[\(［（【])\s*({NUMBER})\s*[,，、;；]\s*({NUMBER})\s*([\]\)］）】])\s*(.*)")).expect("正则合法")
    })
}

fn tolerance_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    // 中心值 ± 偏差：50±2 ℃ → [48, 52]，闭区间
    PATTERN.get_or_init(|| Regex::new(&format!(r"({NUMBER})\s*(?:±|\+/-|\+-)\s*(\d+(?:\.\d+)?)\s*(.*)")).expect("正则合法"))
}

fn span_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    // 两端区间：0.4–0.6 MPa、15~40 ℃（分隔符 -、–、—、~、～、至、到），默认闭区间
    PATTERN.get_or_init(|| Regex::new(&format!(r"({NUMBER})\s*(?:[-–—~～]|至|到)\s*({NUMBER})\s*(.*)")).expect("正则合法"))
}

/// 单侧边界词：（词, 是上限, 是否含边界）。先列长的词，「不大于」不能被「大于」抢先匹配。
const ONE_SIDE_WORDS: [(&str, bool, bool); 17] = [
    ("<=", true, true),
    ("≤", true, true),
    ("不大于", true, true),
    ("不超过", true, true),
    ("不高于", true, true),
    ("小于等于", true, true),
    ("<", true, false),
    ("小于", true, false),
    ("低于", true, false),
    (">=", false, true),
    ("≥", false, true),
    ("不小于", false, true),
    ("不低于", false, true),
    ("大于等于", false, true),
    (">", false, false),
    ("大于", false, false),
    ("高于", false, false),
];

fn number(text: &str) -> f64 {
    text.parse::<f64>().unwrap_or(0.0)
}

/// 解析「正常范围」文本；解析不了返回 None。
/// 两端区间默认闭区间（含边界值）；下限大于上限时自动对调（模板笔误），开闭随边界一起对调。
pub fn parse_normal_range(text: &str) -> Option<NormalRange> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(c) = bracket_pattern().captures(text) {
        let low_inclusive = matches!(&c[1], "[" | "［" | "【");
        let high_inclusive = matches!(&c[4], "]" | "］" | "】");
        return Some(ordered(NormalRange {
            low: Some(number(&c[2])),
            high: Some(number(&c[3])),
            low_inclusive,
            high_inclusive,
            unit: c[5].trim().to_string(),
        }));
    }
    if let Some(c) = tolerance_pattern().captures(text) {
        let (center, deviation) = (number(&c[1]), number(&c[2]));
        // 四舍五入到 10 位小数，消除 50.0-0.1 这类浮点尾差
        let round = |v: f64| (v * 1e10).round() / 1e10;
        return Some(NormalRange {
            low: Some(round(center - deviation)),
            high: Some(round(center + deviation)),
            low_inclusive: true,
            high_inclusive: true,
            unit: c[3].trim().to_string(),
        });
    }
    if let Some(c) = span_pattern().captures(text) {
        return Some(ordered(NormalRange {
            low: Some(number(&c[1])),
            high: Some(number(&c[2])),
            low_inclusive: true,
            high_inclusive: true,
            unit: c[3].trim().to_string(),
        }));
    }
    for (word, is_high, inclusive) in ONE_SIDE_WORDS {
        let pattern = Regex::new(&format!(r"{}\s*({NUMBER})\s*(.*)", regex::escape(word))).expect("正则合法");
        if let Some(c) = pattern.captures(text) {
            let value = number(&c[1]);
            let unit = c[2].trim().to_string();
            return Some(if is_high {
                NormalRange { low: None, high: Some(value), low_inclusive: true, high_inclusive: inclusive, unit }
            } else {
                NormalRange { low: Some(value), high: None, low_inclusive: inclusive, high_inclusive: true, unit }
            });
        }
    }
    None
}

fn ordered(mut range: NormalRange) -> NormalRange {
    if let (Some(low), Some(high)) = (range.low, range.high) {
        if low > high {
            range.low = Some(high);
            range.high = Some(low);
            std::mem::swap(&mut range.low_inclusive, &mut range.high_inclusive);
        }
    }
    range
}

/// 数值项的实测值是否超出正常范围：Some(true) 超限 / Some(false) 在范围内 /
/// None 不判定（不是数值项、没有范围、没填值、填的不是数字——由操作者自选的正常/异常为准）。
pub fn value_out_of_range(rule: &ItemRule, value_text: &str) -> Option<bool> {
    if rule.fill_kind != FillKind::Numeric {
        return None;
    }
    let range = rule.range.as_ref()?;
    if range.low.is_none() && range.high.is_none() {
        return None;
    }
    let text = value_text.trim();
    if text.is_empty() {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    if let Some(low) = range.low {
        if value < low || (value == low && !range.low_inclusive) {
            return Some(true);
        }
    }
    if let Some(high) = range.high {
        if value > high || (value == high && !range.high_inclusive) {
            return Some(true);
        }
    }
    Some(false)
}

/// 数字的简洁写法：整数不带小数点。
pub fn show_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 { format!("{}", value as i64) } else { format!("{value}") }
}

/// 正常范围的文字表述，开闭写明白：「0.4 ≤ 值 ≤ 0.6 MPa」「值 < 80 ℃」。没有范围返回空串。
pub fn range_text(range: Option<&NormalRange>) -> String {
    let Some(range) = range else { return String::new() };
    if range.low.is_none() && range.high.is_none() {
        return String::new();
    }
    let mut text = String::new();
    if let Some(low) = range.low {
        text.push_str(&format!("{} {} ", show_number(low), if range.low_inclusive { "≤" } else { "<" }));
    }
    text.push('值');
    if let Some(high) = range.high {
        text.push_str(&format!(" {} {}", if range.high_inclusive { "≤" } else { "<" }, show_number(high)));
    }
    if !range.unit.is_empty() {
        text.push(' ');
        text.push_str(&range.unit);
    }
    text
}

/// 按点检项规则得出本项判定：返回（结论, 判定依据）。
///
/// 数值项超限一律判异常（操作者选了正常也不行）；其余情况以人工选择为准。
/// 判定依据写进记录固化下来（#10 第 2 条），事后改模板不影响已有记录。
pub fn judge_status(rule: &ItemRule, chosen: Status, value_text: &str) -> (Status, String) {
    match value_out_of_range(rule, value_text) {
        Some(true) => (
            Status::Abnormal,
            format!("实测值 {} 超出正常范围（{}），自动判异常", value_text.trim(), range_text(rule.range.as_ref())),
        ),
        Some(false) => (
            chosen,
            format!(
                "实测值在正常范围内（{}）{}",
                range_text(rule.range.as_ref()),
                if chosen == Status::Abnormal { "，操作者选异常" } else { "" }
            ),
        ),
        None if rule.fill_kind == FillKind::Text => (chosen, "文字项：按操作者选的正常/异常开关，文字只作备注".to_string()),
        None => (chosen, "按操作者选的正常/异常".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(text: &str) -> ItemRule {
        ItemRule { fill_kind: FillKind::Numeric, range: parse_normal_range(text) }
    }

    #[test]
    fn 两端区间默认闭区间() {
        let range = parse_normal_range("0.4–0.6 MPa").expect("能解析");
        assert_eq!((range.low, range.high, range.low_inclusive, range.high_inclusive), (Some(0.4), Some(0.6), true, true));
        assert_eq!(range.unit, "MPa");
        assert_eq!(range_text(Some(&range)), "0.4 ≤ 值 ≤ 0.6 MPa");
    }

    #[test]
    fn 显式开闭与单侧边界() {
        let range = parse_normal_range("(15, 40] ℃").expect("能解析");
        assert!(!range.low_inclusive && range.high_inclusive);
        let range = parse_normal_range("不大于80℃").expect("能解析");
        assert_eq!((range.low, range.high, range.high_inclusive), (None, Some(80.0), true));
        let range = parse_normal_range("<80").expect("能解析");
        assert!(!range.high_inclusive);
        let range = parse_normal_range("50±2 ℃").expect("能解析");
        assert_eq!((range.low, range.high), (Some(48.0), Some(52.0)));
        // 下限大于上限自动对调，开闭随边界对调
        let range = parse_normal_range("(0.6, 0.4]").expect("能解析");
        assert_eq!((range.low, range.high, range.low_inclusive, range.high_inclusive), (Some(0.4), Some(0.6), true, false));
        assert!(parse_normal_range("目视无异常").is_none());
    }

    #[test]
    fn 超限判定按开闭() {
        let rule = numeric("0.4–0.6 MPa");
        assert_eq!(value_out_of_range(&rule, "0.6"), Some(false));
        assert_eq!(value_out_of_range(&rule, "0.61"), Some(true));
        assert_eq!(value_out_of_range(&rule, "abc"), None);
        assert_eq!(value_out_of_range(&rule, ""), None);
        let open = numeric("(0.4, 0.6)");
        assert_eq!(value_out_of_range(&open, "0.6"), Some(true));
    }

    #[test]
    fn 判定依据与文字项() {
        let rule = numeric("15~40 ℃");
        let (status, basis) = judge_status(&rule, Status::Normal, "45");
        assert_eq!(status, Status::Abnormal);
        assert!(basis.contains("自动判异常"));
        let text = ItemRule { fill_kind: FillKind::Text, range: None };
        let (status, basis) = judge_status(&text, Status::Normal, "有异响");
        assert_eq!(status, Status::Normal);
        assert!(basis.contains("文字只作备注"));
    }
}
