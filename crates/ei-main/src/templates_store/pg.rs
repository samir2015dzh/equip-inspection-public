//! 点检表模板与版本的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `templates_store.rs` 并存，一次切换时并回）。
//!
//! 业务口径同 SQLite 版（模板改版不换点检项编号、记录按收到时刻固化模板版本，#10 第 2 条）。并发口径：
//!   - 发布新版本先 `SELECT … FOR UPDATE` 锁模板行再取现行版本号加一：两人同时发布同一模板时排队，版本号不重号；
//!   - 点检项编号按名称对位：`INSERT … ON CONFLICT DO NOTHING` 后再取编号，两个事务同时登记同名点检项也只得一个编号。

use super::{ItemDef, Published, change_summary};
use crate::store::now_text;
use ei_core::calendar::FactoryTime;
use postgres::{GenericClient, Transaction};

/// 按名称对位分配点检项稳定编号（同一模板内改版不换编号）。
fn assign_item_ids(tx: &mut Transaction<'_>, template_id: i64, items: &mut [ItemDef]) -> anyhow::Result<()> {
    for item in items.iter_mut() {
        tx.execute("INSERT INTO template_items(template_id, name) VALUES ($1,$2) ON CONFLICT DO NOTHING", &[&template_id, &item.name])?;
        item.id = tx.query_one("SELECT id FROM template_items WHERE template_id=$1 AND name=$2", &[&template_id, &item.name])?.try_get(0)?;
    }
    Ok(())
}

/// 发布一个模板版本（不存在就建模板）。only_if_changed=true 时内容与现行版本相同就不生成新版本（种子可重复执行）。
pub fn publish_version(
    tx: &mut Transaction<'_>,
    name: &str,
    mut items: Vec<ItemDef>,
    actor: &str,
    source: &str,
    only_if_changed: bool,
) -> anyhow::Result<Published> {
    tx.execute("INSERT INTO templates(name, created_at) VALUES ($1,$2) ON CONFLICT (name) DO NOTHING", &[&name, &now_text()])?;
    // 锁模板行：同一模板的发布排队，下面「现行版本号 + 1」不会两边算出同一个号
    let row = tx.query_one("SELECT id, current_version FROM templates WHERE name=$1 FOR UPDATE", &[&name])?;
    let (template_id, current_version): (i64, Option<i64>) = (row.try_get(0)?, row.try_get(1)?);
    assign_item_ids(tx, template_id, &mut items)?;
    let previous = current_items(tx, template_id)?;
    if only_if_changed && previous.as_ref() == Some(&items) {
        return Ok(Published { template_id, version: current_version.unwrap_or(1), created: false, change_summary: "内容未变".into() });
    }
    let summary = match &previous {
        None => format!("首版，{} 个点检项", items.len()),
        Some(before) => change_summary(before, &items),
    };
    let version = current_version.unwrap_or(0) + 1;
    tx.execute(
        "INSERT INTO template_versions(template_id, version, items_json, change_summary, source, published_by, published_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&template_id, &version, &serde_json::to_string(&items)?, &summary, &source, &actor, &now_text()],
    )?;
    tx.execute("UPDATE templates SET current_version=$1 WHERE id=$2", &[&version, &template_id])?;
    crate::store::pg::audit(tx, actor, "发布模板版本", &format!("{name} v{version}：{summary}"))?;
    Ok(Published { template_id, version, created: true, change_summary: summary })
}

/// 某模板某版本的点检项；不存在返回 None。
pub fn version_items(db: &mut impl GenericClient, template_id: i64, version: i64) -> anyhow::Result<Option<Vec<ItemDef>>> {
    let row = db.query_opt("SELECT items_json FROM template_versions WHERE template_id=$1 AND version=$2", &[&template_id, &version])?;
    match row {
        Some(row) => Ok(Some(serde_json::from_str(&row.try_get::<_, String>(0)?)?)),
        None => Ok(None),
    }
}

/// 模板现行版本的点检项；还没有发布过返回 None。
pub fn current_items(db: &mut impl GenericClient, template_id: i64) -> anyhow::Result<Option<Vec<ItemDef>>> {
    match current_version(db, template_id)? {
        Some(version) => version_items(db, template_id, version),
        None => Ok(None),
    }
}

/// 现行版本号。
pub fn current_version(db: &mut impl GenericClient, template_id: i64) -> anyhow::Result<Option<i64>> {
    Ok(db.query_opt("SELECT current_version FROM templates WHERE id=$1", &[&template_id])?.map(|row| row.try_get(0)).transpose()?.flatten())
}

/// 取一条记录应固化的模板版本（#10 第 2 条，口径同 SQLite 版）。返回（模板编号, 版本号, 该版本点检项）。
pub fn frozen_version_for(
    db: &mut impl GenericClient,
    device_template_id: Option<i64>,
    payload_template_id: i64,
    payload_version: i64,
    received_at: &FactoryTime,
) -> anyhow::Result<Option<(i64, i64, Vec<ItemDef>)>> {
    if let Some(items) = version_items(db, payload_template_id, payload_version)? {
        return Ok(Some((payload_template_id, payload_version, items)));
    }
    let Some(template_id) = device_template_id else { return Ok(None) };
    let versions: Vec<(i64, String)> = db
        .query("SELECT version, published_at FROM template_versions WHERE template_id=$1 ORDER BY version", &[&template_id])?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<anyhow::Result<_>>()?;
    let chosen = versions
        .iter()
        .filter(|(_, at)| ei_core::calendar::parse_moment(at).is_some_and(|t| t <= *received_at))
        .next_back()
        .or(versions.last());
    match chosen {
        Some((version, _)) => Ok(version_items(db, template_id, *version)?.map(|items| (template_id, *version, items))),
        None => Ok(None),
    }
}
