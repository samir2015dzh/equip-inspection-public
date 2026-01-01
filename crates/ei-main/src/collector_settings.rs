//! 采集端设置（主系统，内网；工单 #21 收官补遗批）：故障快捷标签由设备员维护、「异常补充上报」模块开关。
//!
//! 在双端架构里的位置：采集端（外网）不维护任何主数据，这两项设置都在主系统管理端改，存在主库，
//! 随配置包（config_publish，白名单⑥⑦）经摆渡下发到采集端；改完即往导入车道排一条配置重发任务，
//! 送达采集端的时效随摆渡频率。
//!
//! 第 1 件（#12 裁定②落码，项目方 2026-12-12：「让设备员也可以加」）——故障快捷标签：
//!   - 按事业部各维护一份清单：事业部设备员维护本事业部（可兼管多个），设备部门、管理员可维护全厂各事业部；
//!   - 表里有某事业部这一行 = 已在管理端维护过，采集端以配置包为准（清单为空也算维护过：本事业部不用快捷标签）；
//!     没有这一行 = 从未维护，采集端沿用环境变量 COLLECTOR_FAULT_TAGS 的初始默认值；「恢复为采集端默认」即删掉这一行；
//!   - 每次保存、恢复默认都写后台操作留痕（audit_log，只追加），写明改前改后。
//!
//! 第 2 件（项目方 2026-12-12 新定）——「异常补充上报」模块开关：
//!   - 管的是采集端的独立异常上报，即没有修改凭证的手机给本班已有记录追加异常（#9 第 2 条的「无凭证补充上报」）；
//!     点检表内逐项选「异常」是点检本体，不归这个开关管；
//!   - 默认关（表里没有行 = 关），需要时由设备部门或管理员打开；开关是全厂一个，不分事业部；
//!     **#35 起改为各事业部各一个**（项目方 2026-12-12「8各管各的」，PostgreSQL 版 [`pg`] 与迁移第 8 版）：事业部设备员开关本事业部，
//!     设备部门与管理员开关全部；升级时各事业部继承原全厂开关的值，之后新增的事业部默认关。本文件的 SQLite 版函数是切换前旧版
//!     （搬数的来源与测试造数），仍是全厂一个；
//!   - 关时采集端隐藏入口、直接访问补充上报地址被拦下并回提示（见 ei-collector 的 web.rs）；
//!   - 已经上报的异常事件、补充上报记录照常查看与处理，不受开关影响；关之前在采集端收下、关之后才摆渡进来的补充上报
//!     照常入账（那是开关开着时操作者已交妥的数据，不能因为后来关了就丢）；
//!   - 每次开关变更写后台操作留痕（谁、何时、改前改后、原因），原因必填。

use crate::store::{audit, now_text};
use crate::workbench::request_config_publish;
use ei_core::contract::ConfigFaultTags;
use rusqlite::{Connection, OptionalExtension, params};

/// 本模块的表（主库第 12 版迁移）。
pub const SCHEMA: &str = "
CREATE TABLE fault_tag_lists(                -- 故障快捷标签清单（#21 第 1 件）：每个事业部一行；有这一行 = 已在管理端维护，采集端以此为准
    division TEXT PRIMARY KEY,               -- 事业部（与设备档案同名）
    tags_json TEXT NOT NULL,                 -- 标签数组（JSON），按设备员排好的顺序；空数组 = 本事业部不用快捷标签
    updated_by TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE collector_switches(             -- 采集端可开关模块（#21 第 2 件）：每个模块一行，没有行 = 默认关
    module TEXT PRIMARY KEY,                 -- abnormal_report = 异常补充上报
    enabled INTEGER NOT NULL,                -- 1 开 / 0 关
    updated_by TEXT NOT NULL, updated_at TEXT NOT NULL
);
";

/// 模块键：「异常补充上报」（采集端无凭证手机给本班已有记录追加异常，#9 第 2 条）。
pub const MODULE_ABNORMAL_REPORT: &str = "abnormal_report";
/// 模块中文名（页面与留痕用）。
pub const MODULE_ABNORMAL_REPORT_NAME: &str = "异常补充上报";

/// 留痕动作名：保存快捷标签。
pub const AUDIT_FAULT_TAGS: &str = "维护故障快捷标签";
/// 留痕动作名：模块开关变更。
pub const AUDIT_SWITCH: &str = "采集端模块开关";

/// 配置重发任务的去重对象（同一对象有未了结的重发任务就不重复排）。
pub const PUBLISH_SUBJECT: &str = "采集端设置变更";

/// 一个事业部最多几个快捷标签：采集端每个点检项下都要排一行标签按钮，太多手机上一屏放不下、现场反而难找。
pub const MAX_TAGS_PER_DIVISION: usize = 12;
/// 单个标签最多几个字：标签是按钮上的短词（如「漏油」「异响」），长句请操作者在说明里写。
pub const MAX_TAG_CHARS: usize = 8;

/// 维护标签被规则拒绝（原因直接给页面显示）。
#[derive(Debug, PartialEq, Eq)]
pub struct Refused(pub String);

/// 把页面上输入的一串标签拆成清单：中英文逗号、顿号、分号、空白、换行都算分隔；去掉空的、去重（保留先出现的顺序）。
/// 超过个数或字数上限、或含尖括号等会被当成网页标记的字符时拒绝，并说明是哪一个。
pub fn parse_tags(text: &str) -> Result<Vec<String>, Refused> {
    let mut tags: Vec<String> = Vec::new();
    for raw in text.split(|c: char| matches!(c, ',' | '，' | '、' | ';' | '；') || c.is_whitespace()) {
        let tag = raw.trim();
        if tag.is_empty() || tags.iter().any(|t| t == tag) {
            continue;
        }
        if tag.chars().count() > MAX_TAG_CHARS {
            return Err(Refused(format!("标签「{tag}」超过 {MAX_TAG_CHARS} 个字。标签是按钮上的短词，较长的情况请操作者在说明里写")));
        }
        if tag.chars().any(|c| matches!(c, '<' | '>' | '"' | '\'' | '&')) {
            return Err(Refused(format!("标签「{tag}」含有 < > \" ' & 这类符号，请去掉")));
        }
        tags.push(tag.to_string());
    }
    if tags.len() > MAX_TAGS_PER_DIVISION {
        return Err(Refused(format!("最多 {MAX_TAGS_PER_DIVISION} 个标签（这次填了 {} 个），手机上一屏放得下才好用", tags.len())));
    }
    Ok(tags)
}

/// 某事业部在管理端维护的标签；None = 从未维护（采集端沿用初始默认值）。
pub fn division_tags(connection: &Connection, division: &str) -> rusqlite::Result<Option<Vec<String>>> {
    let text: Option<String> = connection.query_row("SELECT tags_json FROM fault_tag_lists WHERE division=?", [division], |r| r.get(0)).optional()?;
    Ok(text.map(|t| serde_json::from_str(&t).unwrap_or_default()))
}

/// 已维护的全部事业部标签（配置包白名单⑥用，按事业部名排序，内容摘要稳定）。
pub fn all_fault_tags(connection: &Connection) -> rusqlite::Result<Vec<ConfigFaultTags>> {
    let mut statement = connection.prepare("SELECT division, tags_json FROM fault_tag_lists ORDER BY division")?;
    let rows = statement.query_map([], |row| {
        let tags: String = row.get(1)?;
        Ok(ConfigFaultTags { division: row.get(0)?, tags: serde_json::from_str(&tags).unwrap_or_default() })
    })?;
    rows.collect()
}

/// 保存某事业部的标签清单（整份替换），写留痕并排配置重发。返回保存后的清单。
/// 权限与事业部范围由页面层先查（事业部设备员只能改本事业部）。
pub fn save_division_tags(connection: &Connection, division: &str, text: &str, actor: &str) -> anyhow::Result<Result<Vec<String>, Refused>> {
    let division = division.trim();
    if division.is_empty() {
        return Ok(Err(Refused("请选择事业部".into())));
    }
    let tags = match parse_tags(text) {
        Ok(tags) => tags,
        Err(refused) => return Ok(Err(refused)),
    };
    let before = division_tags(connection, division)?;
    connection.execute(
        "INSERT INTO fault_tag_lists(division, tags_json, updated_by, updated_at) VALUES (?,?,?,?)
         ON CONFLICT(division) DO UPDATE SET tags_json=excluded.tags_json, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
        params![division, serde_json::to_string(&tags)?, actor, now_text()],
    )?;
    audit(connection, actor, AUDIT_FAULT_TAGS, &tags_detail(division, before.as_deref(), &tags))?;
    request_config_publish(connection, PUBLISH_SUBJECT)?;
    Ok(Ok(tags))
}

/// 恢复为采集端初始默认（删掉该事业部的维护记录），写留痕并排配置重发。返回是否真有记录被删。
pub fn reset_division_tags(connection: &Connection, division: &str, actor: &str) -> anyhow::Result<bool> {
    let Some(before) = division_tags(connection, division)? else { return Ok(false) };
    connection.execute("DELETE FROM fault_tag_lists WHERE division=?", [division])?;
    audit(connection, actor, AUDIT_FAULT_TAGS, &reset_detail(division, &before))?;
    request_config_publish(connection, PUBLISH_SUBJECT)?;
    Ok(true)
}

/// 保存标签的留痕文字（两版共用）。
fn tags_detail(division: &str, before: Option<&[String]>, after: &[String]) -> String {
    format!("{division}：{} → {}", tags_text(before), tags_text(Some(after)))
}

/// 恢复默认的留痕文字（两版共用）。
fn reset_detail(division: &str, before: &[String]) -> String {
    format!("{division}：{} → 恢复为采集端初始默认", tags_text(Some(before)))
}

/// 改开关的留痕文字（两版共用）。
fn switch_detail(before: bool, enabled: bool, reason: &str) -> String {
    let word = |on: bool| if on { "开" } else { "关" };
    format!("{MODULE_ABNORMAL_REPORT_NAME}：{} → {}；原因：{reason}", word(before), word(enabled))
}

/// 按事业部改开关的留痕文字（#35，PostgreSQL 版）：以「事业部：」开头，页面按它只给事业部设备员看本事业部的。
fn division_switch_detail(division: &str, before: bool, enabled: bool, reason: &str) -> String {
    format!("{division}：{}", switch_detail(before, enabled, reason))
}

/// 留痕里的标签写法：「漏油、异响」/「（空：不用快捷标签）」/「（未维护：采集端初始默认）」。
fn tags_text(tags: Option<&[String]>) -> String {
    match tags {
        None => "（未维护：采集端初始默认）".into(),
        Some([]) => "（空：不用快捷标签）".into(),
        Some(list) => list.join("、"),
    }
}

/// 「异常补充上报」模块是否打开（没有行 = 默认关）。
pub fn abnormal_report_enabled(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .query_row("SELECT enabled FROM collector_switches WHERE module=?", [MODULE_ABNORMAL_REPORT], |r| r.get::<_, i64>(0))
        .optional()?
        .is_some_and(|v| v != 0))
}

/// 开关的当前状态与最近一次改动（页面显示用）：(是否打开, 改动人, 改动时刻)；从没改过时后两项为空。
pub fn abnormal_report_state(connection: &Connection) -> rusqlite::Result<(bool, String, String)> {
    let row: Option<(i64, String, String)> = connection
        .query_row(
            "SELECT enabled, updated_by, updated_at FROM collector_switches WHERE module=?",
            [MODULE_ABNORMAL_REPORT],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((enabled, by, at)) => (enabled != 0, by, at),
        None => (false, String::new(), String::new()),
    })
}

/// 改「异常补充上报」开关：原因必填；和现状一样时不改、不留痕。改了写留痕（改前改后、原因）并排配置重发。
/// 返回 Ok(true) = 已改，Ok(false) = 本来就是这个状态。
pub fn set_abnormal_report(connection: &Connection, enabled: bool, reason: &str, actor: &str) -> anyhow::Result<Result<bool, Refused>> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Ok(Err(Refused("请写明开关原因（会记进操作留痕）".into())));
    }
    let before = abnormal_report_enabled(connection)?;
    if before == enabled {
        return Ok(Ok(false));
    }
    connection.execute(
        "INSERT INTO collector_switches(module, enabled, updated_by, updated_at) VALUES (?,?,?,?)
         ON CONFLICT(module) DO UPDATE SET enabled=excluded.enabled, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
        params![MODULE_ABNORMAL_REPORT, enabled as i64, actor, now_text()],
    )?;
    audit(connection, actor, AUDIT_SWITCH, &switch_detail(before, enabled, reason))?;
    request_config_publish(connection, PUBLISH_SUBJECT)?;
    Ok(Ok(true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 标签拆分_多种分隔符_去重保序() {
        assert_eq!(parse_tags("漏油，异响、松动;超温 漏油\n缺件").expect("合法"), vec!["漏油", "异响", "松动", "超温", "缺件"]);
        assert_eq!(parse_tags("  ").expect("空也合法"), Vec::<String>::new());
    }

    #[test]
    fn 标签拆分_超字数_超个数_含标记符号都拒绝() {
        assert!(parse_tags("主轴运转时有明显异响").unwrap_err().0.contains("超过 8 个字"));
        let many: Vec<String> = (1..=13).map(|i| format!("标签{i}")).collect();
        assert!(parse_tags(&many.join(",")).unwrap_err().0.contains("最多 12 个"));
        assert!(parse_tags("<b>漏油").unwrap_err().0.contains("符号"));
    }
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
