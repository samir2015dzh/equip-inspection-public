//! 后台清单的分页与公共筛选（主系统管理端，内网；工单 #67 ①）。
//!
//! 所有清单都由服务器分页：每页固定行数、给出总数与页码（样式按设计稿：上一页/页码/下一页，页多时可以直接跳页），
//! 不再只取前 300 行、超出的看不见。筛选条（归属、设备、日期）与页码都写在网址里：翻页不丢筛选，处理完一条仍回到原来那一页。
//! 几百台设备按「事业部 → 班组」选，不平铺。本文件只算页码、拼网址与 SQL 条件，不碰库。

use super::Req;
use crate::devices::Device;
use crate::scope::pg::SqlArgs;
use chrono::NaiveDate;
use ei_core::calendar::parse_date;
use serde_json::{Value, json};

/// 普通清单每页行数。
pub const PAGE_SIZE: i64 = 50;
/// 页数超过这个数时给「跳到第几页」。
const JUMP_FROM_PAGES: i64 = 5;
/// 归属下拉里「未分班组」的取值（事业部|）。
const TEAM_SEPARATOR: char = '|';

/// 一份清单的当前页。同一页面有几份清单时各用各的页码参数（param），互不影响。
#[derive(Debug, Clone)]
pub struct Page {
    /// 第几页（从 1 数；超出范围按最后一页）
    pub number: i64,
    /// 每页行数
    pub size: i64,
    /// 总行数
    pub total: i64,
    param: &'static str,
}

impl Page {
    /// 从网址里读页码；页码不对或超出范围时落到最近的一页（处理完最后一条后不会停在空页）。
    pub fn new(req: &Req, param: &'static str, size: i64, total: i64) -> Page {
        let asked = req.q(param).and_then(|p| p.trim().parse::<i64>().ok()).unwrap_or(1);
        let pages = pages_of(total, size);
        Page { number: asked.clamp(1, pages), size, total, param }
    }

    /// 总页数（没有数据也算 1 页）。
    pub fn pages(&self) -> i64 {
        pages_of(self.total, self.size)
    }

    /// 跳过多少行。
    pub fn offset(&self) -> i64 {
        (self.number - 1) * self.size
    }

    /// SQL 的取行片段（数字由程序算出，不含用户输入）。
    pub fn sql(&self) -> String {
        format!(" LIMIT {} OFFSET {}", self.size, self.offset())
    }

    /// 已全部在内存里的清单取当前页。
    pub fn slice<T>(&self, rows: Vec<T>) -> Vec<T> {
        rows.into_iter().skip(self.offset() as usize).take(self.size as usize).collect()
    }

    /// 给模板 pager.html 的数据。base：清单页地址（处理动作之后也回到这里）；anchor：清单所在位置，翻页后直接停在清单上。
    pub fn view(&self, req: &Req, base: &str, anchor: &str, unit: &str) -> Value {
        let kept = kept_pairs(req, &[self.param]);
        let href = |number: i64| {
            let mut pairs = kept.clone();
            if number > 1 {
                pairs.push((self.param.to_string(), number.to_string()));
            }
            format!("{}#{anchor}", with_query(base, &pairs))
        };
        let pages = self.pages();
        let mut numbers: Vec<i64> = [1, self.number - 1, self.number, self.number + 1, pages].into_iter().filter(|n| (1..=pages).contains(n)).collect();
        numbers.sort_unstable();
        numbers.dedup();
        let mut last = 0;
        let links: Vec<Value> = numbers
            .into_iter()
            .map(|n| {
                let gap = n - last > 1;
                last = n;
                json!({"n": n, "href": href(n), "on": n == self.number, "gap": gap})
            })
            .collect();
        json!({
            "total": self.total, "pages": pages, "page": self.number, "unit": unit, "links": links,
            "prev": (self.number > 1).then(|| href(self.number - 1)), "next": (self.number < pages).then(|| href(self.number + 1)),
            "jump": pages > JUMP_FROM_PAGES, "param": self.param, "action": format!("{base}#{anchor}"),
            "hidden": kept.iter().map(|(k, v)| json!({"k": k, "v": v})).collect::<Vec<_>>(),
        })
    }
}

fn pages_of(total: i64, size: i64) -> i64 {
    ((total + size - 1) / size).max(1)
}

/// 网址里现有的参数去掉 without 里的（空值、第 1 页不写，网址短一点）。
fn kept_pairs(req: &Req, without: &[&str]) -> Vec<(String, String)> {
    req.query.iter().filter(|(k, v)| !v.is_empty() && !without.contains(&k.as_str())).cloned().collect()
}

/// 当前网址的查询串（不含问号）：行内动作的表单地址带着它，处理完回到同一页、同一筛选。
pub fn current_query(req: &Req) -> String {
    encode_pairs(&kept_pairs(req, &[]))
}

/// 地址 + 查询串。
fn with_query(base: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() { base.to_string() } else { format!("{base}?{}", encode_pairs(pairs)) }
}

/// 拼查询串（值做百分号编码）。
pub fn encode_pairs(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", percent(k), percent(v))).collect::<Vec<_>>().join("&")
}

/// 百分号编码（中文事业部名放进网址用）。
pub fn percent(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// 公共筛选：归属（事业部或班组）、设备（编号/名称里含）、日期起止。各清单按自己的列套用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ListFilter {
    /// 事业部（空 = 账号范围内全部）
    pub division: String,
    /// 班组（None = 不限；空串 = 未分班组的）
    pub team: Option<String>,
    /// 编号/名称关键字
    pub keyword: String,
    /// 从哪天（含）
    pub first: Option<NaiveDate>,
    /// 到哪天（含）
    pub last: Option<NaiveDate>,
}

/// 一份清单里各筛选项对应的列（程序写死，不含用户输入）；date 是「YYYY-MM-DD」文字列或表达式。
pub struct FilterColumns<'a> {
    /// 事业部列
    pub division: &'a str,
    /// 班组列
    pub team: &'a str,
    /// 日期列
    pub date: &'a str,
    /// 关键字查哪些列
    pub keyword: &'a [&'a str],
}

impl ListFilter {
    /// 从网址读：unit =「事业部」或「事业部|班组」（页面下拉），也认单独的 division、team；日期认 from/to，也认单日 date。
pub fn from_req(req: &Req) -> ListFilter {
        ListFilter::from_query(|key| req.q(key).map(str::to_string))
    }

    /// 从任意来源的查询参数读（后台导出任务存着登记时的参数）；空值当没填。
    pub fn from_query(get: impl Fn(&str) -> Option<String>) -> ListFilter {
        let (division, team) = match get("unit") {
            Some(unit) => match unit.split_once(TEAM_SEPARATOR) {
                Some((division, team)) => (division.to_string(), Some(team.to_string())),
                None => (unit, None),
            },
            None => (get("division").unwrap_or_default(), get("team")),
        };
        let day = |key: &str| get(key).and_then(|text| parse_date(text.trim()));
        let single = day("date");
        let (mut first, mut last) = (day("from").or(single), day("to").or(single));
        if let (Some(a), Some(b)) = (first, last)
            && a > b
        {
            // 起止填反了就换过来，不让人看到一张空表
            (first, last) = (Some(b), Some(a));
        }
        ListFilter { division, team, keyword: get("q").unwrap_or_default().trim().to_string(), first, last }
    }

    /// 筛选条件的 SQL 片段（「 AND …」，参数追加进 args）。账号的事业部范围由调用方另加，这里只会再缩小。
    pub fn sql(&self, columns: &FilterColumns<'_>, args: &mut SqlArgs) -> String {
        let mut sql = String::new();
        if !self.division.is_empty() {
            let mark = args.push(self.division.clone());
            sql.push_str(&format!(" AND {}={mark}", columns.division));
        }
        if let Some(team) = &self.team {
            let mark = args.push(team.clone());
            sql.push_str(&format!(" AND {}={mark}", columns.team));
        }
        if !self.keyword.is_empty() {
            let mark = args.push(like_pattern(&self.keyword));
            let any: Vec<String> = columns.keyword.iter().map(|column| format!("{column} ILIKE {mark}")).collect();
            sql.push_str(&format!(" AND ({})", any.join(" OR ")));
        }
        if let Some(first) = self.first {
            let mark = args.push(first.to_string());
            sql.push_str(&format!(" AND {}>={mark}", columns.date));
        }
        if let Some(last) = self.last {
            let mark = args.push(last.to_string());
            sql.push_str(&format!(" AND {}<={mark}", columns.date));
        }
        sql
    }

    /// 归属与关键字是否对得上（已在内存里的行用）。
    pub fn matches(&self, division: &str, team: &str, code: &str, name: &str) -> bool {
        (self.division.is_empty() || self.division == division)
            && self.team.as_deref().is_none_or(|wanted| wanted == team)
            && (self.keyword.is_empty() || {
                let wanted = self.keyword.to_lowercase();
                code.to_lowercase().contains(&wanted) || name.to_lowercase().contains(&wanted)
            })
    }

    /// 设备是否对得上。
    pub fn matches_device(&self, device: &Device) -> bool {
        self.matches(&device.division, &device.team, &device.code, &device.name)
    }

    /// 归属下拉的当前取值。
    pub fn unit(&self) -> String {
        match &self.team {
            Some(team) => format!("{}{TEAM_SEPARATOR}{team}", self.division),
            None => self.division.clone(),
        }
    }

    /// 归属与关键字的文字说明（导出审计的数据范围用）。
    pub fn text(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if !self.division.is_empty() {
            parts.push(match self.team.as_deref() {
                Some("") => format!("{}·未分班组", self.division),
                Some(team) => format!("{}·{team}", self.division),
                None => self.division.clone(),
            });
        }
        if !self.keyword.is_empty() {
            parts.push(format!("设备含「{}」", self.keyword));
        }
        match (self.first, self.last) {
            (Some(a), Some(b)) => parts.push(format!("{a} 至 {b}")),
            (Some(a), None) => parts.push(format!("{a} 起")),
            (None, Some(b)) => parts.push(format!("到 {b} 为止")),
            (None, None) => {}
        }
        parts
    }

    /// 带回筛选的查询串（导出链接用）。
    pub fn query_string(&self) -> String {
        let day = |d: Option<NaiveDate>| d.map(|d| d.to_string()).unwrap_or_default();
        let pairs = [("unit", self.unit()), ("q", self.keyword.clone()), ("from", day(self.first)), ("to", day(self.last))];
        encode_pairs(&pairs.into_iter().filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.to_string(), v)).collect::<Vec<_>>())
    }

    /// 给模板 list_filter.html 的数据。units：可选的事业部与班组（见 [`units_of`]）。
    pub fn view(&self, units: Value) -> Value {
        json!({
            "unit": self.unit(), "units": units, "q": self.keyword,
            "from": self.first.map(|d| d.to_string()).unwrap_or_default(), "to": self.last.map(|d| d.to_string()).unwrap_or_default(),
            "active": !self.text().is_empty(),
        })
    }
}

/// 「里面含有这几个字」的 LIKE 条件。
pub fn like_pattern(text: &str) -> String {
    format!("%{}%", like_escape(text))
}

/// LIKE 里的通配符按普通字符查（搜「100%」不会变成搜全部）。
fn like_escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

/// 归属下拉的选项：事业部 → 班组（行须已按事业部、班组排好）。
pub fn units_of(pairs: impl IntoIterator<Item = (String, String)>) -> Value {
    let mut units: Vec<Value> = Vec::new();
    for (division, team) in pairs {
        if units.last().is_none_or(|unit| unit["division"] != division.as_str()) {
            units.push(json!({"division": division, "teams": []}));
        }
        if let Some(teams) = units.last_mut().and_then(|unit| unit["teams"].as_array_mut()) {
            teams.push(json!(team));
        }
    }
    // 只有「未分班组」一种时不用再列一层
    for unit in &mut units {
        if unit["teams"] == json!([""]) {
            unit["teams"] = json!([]);
        }
    }
    Value::Array(units)
}

/// 单选设备的输入框（编号可手打、有候选）：填的是「编号」或「编号 名称」，对得上唯一一台才算；对不上返回给人看的说明。
pub fn pick_device<'a>(devices: &'a [Device], typed: &str) -> Result<&'a Device, String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err("请填设备编号".into());
    }
    if let Some(device) = devices.iter().find(|d| d.code == typed || format!("{} {}", d.code, d.name) == typed) {
        return Ok(device);
    }
    let wanted = typed.to_lowercase();
    let mut near = devices.iter().filter(|d| d.code.to_lowercase().contains(&wanted) || d.name.to_lowercase().contains(&wanted));
    match (near.next(), near.next()) {
        (Some(only), None) => Ok(only),
        (Some(_), Some(_)) => Err(format!("「{typed}」对得上不止一台设备，请填完整编号")),
        _ => Err(format!("没有找到设备「{typed}」（只能选账号范围内在用的）")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(query: &[(&str, &str)]) -> Req {
        Req::for_test(query)
    }

    #[test]
    fn 页码超出范围落到最后一页_翻页带着筛选() {
        let request = req(&[("erp", "empty"), ("page", "99"), ("q", "")]);
        let page = Page::new(&request, "page", 50, 101);
        assert_eq!((page.number, page.pages(), page.offset()), (3, 3, 100));
        let view = page.view(&request, "/events", "list", "条");
        assert_eq!(view["prev"], "/events?erp=empty&page=2#list");
        assert_eq!(view["next"], Value::Null);
        assert_eq!(view["links"][0]["href"], "/events?erp=empty#list", "第 1 页不写页码");
        assert_eq!(view["jump"], false);
        assert_eq!(Page::new(&req(&[("page", "-3")]), "page", 50, 0).number, 1);
        // 页多时只列首尾与相邻几页，中间断开处标省略
        let wide = Page::new(&req(&[("page", "10")]), "page", 50, 5000).view(&req(&[("page", "10")]), "/x", "l", "台");
        let numbers: Vec<i64> = wide["links"].as_array().unwrap().iter().map(|l| l["n"].as_i64().unwrap()).collect();
        assert_eq!(numbers, vec![1, 9, 10, 11, 100]);
        assert_eq!((wide["links"][1]["gap"].clone(), wide["links"][4]["gap"].clone(), wide["jump"].clone()), (json!(true), json!(true), json!(true)));
    }

    #[test]
    fn 筛选_归属认班组_日期填反换过来_通配符当普通字符() {
        let filter = ListFilter::from_req(&req(&[("unit", "精密加工事业部|一班组"), ("from", "2026-12-20"), ("to", "2026-12-01"), ("q", "10%_")]));
        assert_eq!((filter.division.as_str(), filter.team.as_deref()), ("精密加工事业部", Some("一班组")));
        assert!(filter.first < filter.last);
        let mut args = SqlArgs::new();
        let sql = filter.sql(&FilterColumns { division: "d.division", team: "d.team", date: "s.biz_date", keyword: &["d.code", "d.name"] }, &mut args);
        assert_eq!(sql, " AND d.division=$1 AND d.team=$2 AND (d.code ILIKE $3 OR d.name ILIKE $3) AND s.biz_date>=$4 AND s.biz_date<=$5");
        assert_eq!(like_escape("10%_"), "10\\%\\_");
        assert!(filter.matches("精密加工事业部", "一班组", "A-10%_", "") && !filter.matches("精密加工事业部", "二班组", "A-10%_", ""));
        assert_eq!(ListFilter::from_req(&req(&[("date", "2026-12-02")])).text(), vec!["2026-12-02 至 2026-12-02".to_string()]);
    }

    #[test]
    fn 归属选项按事业部归拢班组() {
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        let units = units_of([pair("甲", ""), pair("甲", "一班"), pair("乙", "")]);
        assert_eq!(units, json!([{"division": "甲", "teams": ["", "一班"]}, {"division": "乙", "teams": []}]));
    }
}
