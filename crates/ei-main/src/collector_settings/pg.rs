//! 采集端设置（故障快捷标签、模块开关）的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版并存，一次切换时并回）。
//! 口径同 SQLite 版：标签拆分、拒绝与留痕文字都调上一级的同一份代码。
//!
//! 写函数在调用方的写事务（`crate::pg::write_tx`）里执行，配置重发任务与设置一起提交。并发口径（写操作规矩三）：
//! 同一事业部的标签、同一事业部的模块开关（#35 起按事业部），「读改前 → 写 → 留痕」用一把按对象取的事务级咨询锁串起来
//! （没维护过时还没有行可锁），两人同时改同一个对象排队、各自的留痕「改前」都是真实的；不同事业部互不挡。

use std::collections::HashMap;

use ei_core::contract::{ConfigDivisionSwitch, ConfigFaultTags};
use postgres::{GenericClient, Transaction};

use super::{
    AUDIT_FAULT_TAGS, AUDIT_SWITCH, MODULE_ABNORMAL_REPORT, PUBLISH_SUBJECT, Refused, division_switch_detail, parse_tags, reset_detail, tags_detail,
};
use crate::store::now_text;
use crate::store::pg::audit;

/// 采集端设置串行化用的咨询锁键空间（两段式咨询锁的第一段，别处不要用这个数）。
const SETTINGS_LOCK_SPACE: i32 = 0x4551_0043;

/// 锁住某个设置对象（事业部标签或模块开关），随事务结束释放。
fn lock_setting(tx: &mut Transaction<'_>, key: &str) -> anyhow::Result<()> {
    tx.execute("SELECT pg_advisory_xact_lock($1, hashtext($2))", &[&SETTINGS_LOCK_SPACE, &key])?;
    Ok(())
}

/// 排一条配置重发任务（有未了结的同对象任务就不重复排；调 #42 的 `workbench::pg::request_config_publish`）。
fn request_config_publish(tx: &mut Transaction<'_>) -> anyhow::Result<()> {
    crate::workbench::pg::request_config_publish(tx, PUBLISH_SUBJECT)
}

/// 某事业部在管理端维护的标签；None = 从未维护（采集端沿用初始默认值）。
pub fn division_tags(db: &mut impl GenericClient, division: &str) -> anyhow::Result<Option<Vec<String>>> {
    let row = db.query_opt("SELECT tags_json FROM fault_tag_lists WHERE division=$1", &[&division])?;
    Ok(row.map(|r| r.try_get::<_, String>(0)).transpose()?.map(|t| serde_json::from_str(&t).unwrap_or_default()))
}

/// 已维护的全部事业部标签（配置包白名单⑥用，按事业部名字节序排序，与 SQLite 版一致，内容摘要稳定）。
pub fn all_fault_tags(db: &mut impl GenericClient) -> anyhow::Result<Vec<ConfigFaultTags>> {
    db.query("SELECT division, tags_json FROM fault_tag_lists ORDER BY division COLLATE \"C\"", &[])?
        .iter()
        .map(|row| {
            let tags: String = row.try_get(1)?;
            Ok(ConfigFaultTags { division: row.try_get(0)?, tags: serde_json::from_str(&tags).unwrap_or_default() })
        })
        .collect()
}

/// 各事业部的「异常补充上报」开关（配置包白名单⑦用，#35）：表里有行的事业部，按事业部名字节序排序，内容摘要稳定。
/// 表里没有行的事业部 = 关（采集端按「不在表里 = 关」解析）。
pub fn abnormal_report_switches(db: &mut impl GenericClient) -> anyhow::Result<Vec<ConfigDivisionSwitch>> {
    db.query(
        "SELECT division, enabled FROM collector_division_switches WHERE module=$1 ORDER BY division COLLATE \"C\"",
        &[&MODULE_ABNORMAL_REPORT],
    )?
    .iter()
    .map(|row| Ok(ConfigDivisionSwitch { division: row.try_get(0)?, enabled: row.try_get::<_, i64>(1)? != 0 }))
    .collect()
}

/// 某事业部的「异常补充上报」是否打开（没有行 = 默认关）。
pub fn abnormal_report_enabled(db: &mut impl GenericClient, division: &str) -> anyhow::Result<bool> {
    Ok(db
        .query_opt("SELECT enabled FROM collector_division_switches WHERE module=$1 AND division=$2", &[&MODULE_ABNORMAL_REPORT, &division])?
        .map(|r| r.try_get::<_, i64>(0))
        .transpose()?
        .is_some_and(|v| v != 0))
}

/// 一批事业部的开关状态与最近一次改动（页面显示用），一条语句取齐：事业部 → (是否打开, 改动人, 改动时刻)；
/// 从没改过的事业部不在返回里（= 默认关）。
pub fn abnormal_report_states(db: &mut impl GenericClient, divisions: &[String]) -> anyhow::Result<HashMap<String, (bool, String, String)>> {
    db.query(
        "SELECT division, enabled, updated_by, updated_at FROM collector_division_switches WHERE module=$1 AND division = ANY($2)",
        &[&MODULE_ABNORMAL_REPORT, &divisions],
    )?
    .iter()
    .map(|r| Ok((r.try_get(0)?, (r.try_get::<_, i64>(1)? != 0, r.try_get(2)?, r.try_get(3)?))))
    .collect()
}

/// 表里有开关行的事业部（全厂范围的页面列表用：已没有在用设备、但开关还开着的事业部也要能看见、能关）。
pub fn switched_divisions(db: &mut impl GenericClient) -> anyhow::Result<Vec<String>> {
    db.query("SELECT division FROM collector_division_switches WHERE module=$1", &[&MODULE_ABNORMAL_REPORT])?
        .iter()
        .map(|r| Ok(r.try_get(0)?))
        .collect()
}

/// 把还没拆过的全厂开关（#21 的老表）按当前值拆给每个已有事业部（#35；调 schema_v8.sql 里的同一个拆分函数），
/// 返回写了几行。迁移第 8 版末尾已调一次；从 SQLite 旧库搬数（#45）校验通过后在同一事务里再调一次。须由迁移账号执行。
pub fn split_legacy_switches(db: &mut impl GenericClient, at: &str, actor: &str) -> anyhow::Result<i64> {
    Ok(db.query_one("SELECT ei_split_collector_switches($1, $2)", &[&at, &actor])?.try_get(0)?)
}

/// 保存某事业部的标签清单（整份替换），写留痕并排配置重发。返回保存后的清单；不合要求返回 Ok(Err)。
pub fn save_division_tags(tx: &mut Transaction<'_>, division: &str, text: &str, actor: &str) -> anyhow::Result<Result<Vec<String>, Refused>> {
    let division = division.trim();
    if division.is_empty() {
        return Ok(Err(Refused("请选择事业部".into())));
    }
    let tags = match parse_tags(text) {
        Ok(tags) => tags,
        Err(refused) => return Ok(Err(refused)),
    };
    lock_setting(tx, &format!("fault_tags:{division}"))?;
    let before = division_tags(tx, division)?;
    tx.execute(
        "INSERT INTO fault_tag_lists(division, tags_json, updated_by, updated_at) VALUES ($1,$2,$3,$4) \
         ON CONFLICT (division) DO UPDATE SET tags_json=excluded.tags_json, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
        &[&division, &serde_json::to_string(&tags)?, &actor, &now_text()],
    )?;
    audit(tx, actor, AUDIT_FAULT_TAGS, &tags_detail(division, before.as_deref(), &tags))?;
    request_config_publish(tx)?;
    Ok(Ok(tags))
}

/// 恢复为采集端初始默认（删掉该事业部的维护记录），写留痕并排配置重发。返回是否真有记录被删
/// （`DELETE … RETURNING`：两人同时恢复只有一人删到、只留一条痕）。
pub fn reset_division_tags(tx: &mut Transaction<'_>, division: &str, actor: &str) -> anyhow::Result<bool> {
    let Some(row) = tx.query_opt("DELETE FROM fault_tag_lists WHERE division=$1 RETURNING tags_json", &[&division])? else { return Ok(false) };
    let before: Vec<String> = serde_json::from_str(row.get::<_, &str>(0)).unwrap_or_default();
    audit(tx, actor, AUDIT_FAULT_TAGS, &reset_detail(division, &before))?;
    request_config_publish(tx)?;
    Ok(true)
}

/// 改某事业部的「异常补充上报」开关（#35：各事业部各管各的）：原因必填；和现状一样时不改、不留痕。
/// 改了写留痕（谁、哪个事业部、改前改后、原因）并排配置重发。权限与事业部范围由页面层先查。
/// 返回 Ok(Ok(true)) = 已改，Ok(Ok(false)) = 本来就是这个状态（两人同时打开，后到的看见已开）。
/// 并发：按「模块 × 事业部」取咨询锁，同一事业部两人同时改排队、各自留痕的「改前」都是真实的；不同事业部互不挡。
pub fn set_abnormal_report(tx: &mut Transaction<'_>, division: &str, enabled: bool, reason: &str, actor: &str) -> anyhow::Result<Result<bool, Refused>> {
    let division = division.trim();
    if division.is_empty() {
        return Ok(Err(Refused("请选择事业部".into())));
    }
    let reason = reason.trim();
    if reason.is_empty() {
        return Ok(Err(Refused("请写明开关原因（会记进操作留痕）".into())));
    }
    lock_setting(tx, &format!("switch:{MODULE_ABNORMAL_REPORT}:{division}"))?;
    let before = abnormal_report_enabled(tx, division)?;
    if before == enabled {
        return Ok(Ok(false));
    }
    tx.execute(
        "INSERT INTO collector_division_switches(module, division, enabled, updated_by, updated_at) VALUES ($1,$2,$3,$4,$5) \
         ON CONFLICT (module, division) DO UPDATE SET enabled=excluded.enabled, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
        &[&MODULE_ABNORMAL_REPORT, &division, &i64::from(enabled), &actor, &now_text()],
    )?;
    audit(tx, actor, AUDIT_SWITCH, &division_switch_detail(division, before, enabled, reason))?;
    request_config_publish(tx)?;
    Ok(Ok(true))
}
