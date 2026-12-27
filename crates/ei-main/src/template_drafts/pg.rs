//! 点检模板草稿的读写库实现（PostgreSQL，工单 #43；旧 SQLite 版实现已删，工单 #74②③）。
//!
//! 业务口径见上一级模块说明：校验（`normalize_items`）、编号对位（`plan_item_ids`）、变更摘要（`change_summary`）、留痕文字全用上一级的同一份代码，
//! 这里只换读写库的写法。写函数都只收 `postgres::Transaction`，在 `crate::pg::write_tx` 的事务体里调用；
//! 返回「被拒」（`Rejected`/`Blocked`/`DraftProblem`）时一定还没写过库，调用方照常提交也不会留下半截改动。
//!
//! 并发口径（写操作规矩）：
//!   - 发布先锁草稿行（`FOR UPDATE`），同一草稿两人同时点发布只有一个成，另一个看到「已发布」被拒；
//!     再锁模板行取现行版本号：核对期间别人发布过（含种子 `templates_store::pg::publish_version`）就拒绝，版本号不会重号；
//!     新模板用 `INSERT … ON CONFLICT (name) DO NOTHING RETURNING`，两份同名新模板草稿同时发布只有一个建成，另一个按「核对期间已被发布」拒绝；
//!   - 发布不锁任何设备（只动模板、点检项、草稿三张表），与免检批次、摆渡导入等按设备上锁的写操作没有交叉锁序，不会互相死锁；
//!   - 删项护栏的两种处置都会改某台设备的事件链，先 `lock_device` 再按「仍未关闭」重读事件，关闭走带条件更新看行数。

use super::{
    DRAFT_DISCARDED, DRAFT_OPEN, DRAFT_PUBLISHED, Draft, DraftItem, DraftProblem, LIMIT_NAME, NOTICE_ITEM_REMOVAL_CLOSE, OpenEvent, PublishOutcome,
    SOURCE_CURRENT, SOURCE_EXCEL, VERSION_SOURCE_EDIT, BlockingEvent, change_summary, clip, migration_detail, normalize_items, plan_item_ids, problem, reason_text,
    removal_close_detail,
};
use crate::events::CLOSED_ON_ITEM_REMOVAL;
use crate::pg::{lock_device, update_one};
use crate::store::now_text;
use crate::store::pg::{audit, notify};
use crate::templates_store::{self, ItemDef};
use postgres::{GenericClient, Row, Transaction};
use std::collections::{BTreeMap, BTreeSet};

const DRAFT_COLUMNS: &str =
    "id, template_name, template_id, base_version, source, source_file, state, published_version, created_by, created_at, updated_at, items_json";

fn draft_from_row(row: &Row) -> anyhow::Result<Draft> {
    Ok(Draft {
        id: row.try_get(0)?,
        template_name: row.try_get(1)?,
        template_id: row.try_get(2)?,
        base_version: row.try_get(3)?,
        source: row.try_get(4)?,
        source_file: row.try_get(5)?,
        state: row.try_get(6)?,
        published_version: row.try_get(7)?,
        created_by: row.try_get(8)?,
        created_at: row.try_get(9)?,
        updated_at: row.try_get(10)?,
        items: serde_json::from_str(&row.try_get::<_, String>(11)?)?,
    })
}

/// 读草稿；不存在返回 None。
pub fn load_draft(db: &mut impl GenericClient, draft_id: i64) -> anyhow::Result<Option<Draft>> {
    db.query_opt(&format!("SELECT {DRAFT_COLUMNS} FROM template_drafts WHERE id=$1"), &[&draft_id])?.map(|row| draft_from_row(&row)).transpose()
}

fn template_id_by_name(db: &mut impl GenericClient, name: &str) -> anyhow::Result<Option<i64>> {
    Ok(db.query_opt("SELECT id FROM templates WHERE name=$1", &[&name])?.map(|row| row.try_get(0)).transpose()?)
}

/// 新建草稿，返回草稿编号。导入同名模板时挂到已有模板上，逐项按名称对上现行版本的原编号（核对页显示「沿用/新增」）。
pub fn create_draft(
    tx: &mut Transaction<'_>,
    name: &str,
    items: &[ItemDef],
    actor: &str,
    source: &str,
    source_file: &str,
    template_id: Option<i64>,
) -> anyhow::Result<Result<i64, DraftProblem>> {
    let name = clip(name, LIMIT_NAME);
    if name.is_empty() {
        return Ok(problem("模板名称不能为空"));
    }
    if let Some(text) = super::too_many_items(items.len()) {
        return Ok(problem(text));
    }
    let template_id = match template_id {
        Some(id) => Some(id),
        None => template_id_by_name(tx, &name)?,
    };
    let (base_version, current) = match template_id {
        Some(id) => (templates_store::pg::current_version(tx, id)?, templates_store::pg::current_items(tx, id)?.unwrap_or_default()),
        None => (None, Vec::new()),
    };
    let by_name: BTreeMap<&str, i64> = current.iter().map(|i| (i.name.as_str(), i.id)).collect();
    let drafted: Vec<DraftItem> = items
        .iter()
        .map(|item| {
            let mut row = DraftItem::from_def(item);
            if row.item_id.is_none() {
                row.item_id = by_name.get(item.name.as_str()).copied();
            }
            row
        })
        .collect();
    let moment = now_text();
    let draft_id: i64 = tx
        .query_one(
            "INSERT INTO template_drafts(template_name, template_id, base_version, items_json, source, source_file, created_by, created_at, updated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id",
            &[&name, &template_id, &base_version, &serde_json::to_string(&drafted)?, &source, &source_file, &actor, &moment, &moment],
        )?
        .try_get(0)?;
    audit(tx, actor, "起草点检模板", &format!("{name}（{source}，{} 项，草稿 #{draft_id}）", drafted.len()))?;
    Ok(Ok(draft_id))
}

/// Excel 上传：解析成草稿（#10 第 6 条：不再上传即发布）。返回（草稿编号, 模板名, 项数）。
pub fn draft_from_excel(tx: &mut Transaction<'_>, bytes: &[u8], filename: &str, actor: &str) -> anyhow::Result<Result<(i64, String, usize), DraftProblem>> {
    let fallback_title = filename.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(filename);
    let (name, items) = match templates_store::parse_template(bytes, fallback_title) {
        Ok(parsed) => parsed,
        Err(error) => return Ok(problem(error.0)),
    };
    Ok(create_draft(tx, &name, &items, actor, SOURCE_EXCEL, filename, None)?.map(|id| (id, name, items.len())))
}

/// 以模板现行版本为底起草（在线修改模板）。
pub fn draft_from_current(tx: &mut Transaction<'_>, template_id: i64, actor: &str) -> anyhow::Result<Result<i64, DraftProblem>> {
    let name: Option<String> = tx.query_opt("SELECT name FROM templates WHERE id=$1", &[&template_id])?.map(|row| row.try_get(0)).transpose()?;
    let Some(name) = name else { return Ok(problem("模板不存在")) };
    let Some(items) = templates_store::pg::current_items(tx, template_id)? else {
        return Ok(problem("该模板还没有发布过任何版本"));
    };
    create_draft(tx, &name, &items, actor, SOURCE_CURRENT, "", Some(template_id))
}

/// 保存核对修改（不校验、不发布）。返回是否存进去了：`seen_at` 是打开核对页时草稿的最近保存时刻，
/// 之后别人又存过、或草稿已发布已放弃的都不动——整张表是一次提交的，照存会把别人刚改的几行悄悄改回去。
pub fn save_draft_items(tx: &mut Transaction<'_>, draft_id: i64, items: &[DraftItem], seen_at: &str, actor: &str) -> anyhow::Result<bool> {
    update_one(
        tx,
        "UPDATE template_drafts SET items_json=$1, updated_by=$2, updated_at=$3 WHERE id=$4 AND state=$5 AND updated_at=$6",
        &[&serde_json::to_string(items)?, &actor, &now_text(), &draft_id, &DRAFT_OPEN, &seen_at],
    )
}

/// 放弃草稿。返回是否真的放弃了（条件更新：已发布/已放弃的、或同时被别人发布了的都不动）。
pub fn discard_draft(tx: &mut Transaction<'_>, draft_id: i64, actor: &str) -> anyhow::Result<bool> {
    let name: Option<String> = tx
        .query_opt(
            "UPDATE template_drafts SET state=$1, updated_by=$2, updated_at=$3 WHERE id=$4 AND state=$5 RETURNING template_name",
            &[&DRAFT_DISCARDED, &actor, &now_text(), &draft_id, &DRAFT_OPEN],
        )?
        .map(|row| row.try_get(0))
        .transpose()?;
    let Some(name) = name else { return Ok(false) };
    audit(tx, actor, "放弃点检模板草稿", &format!("{name}（草稿 #{draft_id}）"))?;
    Ok(true)
}

/// 待核对的草稿（新到旧），一条语句取齐。
pub fn open_drafts(db: &mut impl GenericClient) -> anyhow::Result<Vec<Draft>> {
    db.query(&format!("SELECT {DRAFT_COLUMNS} FROM template_drafts WHERE state=$1 ORDER BY id DESC"), &[&DRAFT_OPEN])?.iter().map(draft_from_row).collect()
}

/// 草稿发布后将被删除的现行点检项。
pub fn removed_items(db: &mut impl GenericClient, draft: &Draft) -> anyhow::Result<Vec<ItemDef>> {
    let Some(template_id) = draft.template_id else { return Ok(Vec::new()) };
    let kept = draft.kept_ids();
    Ok(templates_store::pg::current_items(db, template_id)?.unwrap_or_default().into_iter().filter(|i| !kept.contains(&i.id)).collect())
}

/// 草稿保留的现行点检项（迁移目标只能是它们）。
pub fn kept_items(db: &mut impl GenericClient, draft: &Draft) -> anyhow::Result<Vec<ItemDef>> {
    let Some(template_id) = draft.template_id else { return Ok(Vec::new()) };
    let kept = draft.kept_ids();
    Ok(templates_store::pg::current_items(db, template_id)?.unwrap_or_default().into_iter().filter(|i| kept.contains(&i.id)).collect())
}

/// 要删的项上还没关闭的异常事件（按设备编号、开始时刻排，字节序）。
pub fn blocking_events(db: &mut impl GenericClient, removed_ids: &BTreeSet<i64>) -> anyhow::Result<Vec<BlockingEvent>> {
    if removed_ids.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = removed_ids.iter().copied().collect();
    db.query(
        "SELECT e.id, e.device_id, d.code, d.name, e.item_id, e.item_name, e.opened_at, e.division FROM abnormal_events e \
         JOIN devices d ON d.id=e.device_id WHERE e.state='open' AND e.item_id = ANY($1) ORDER BY d.code, e.opened_at",
        &[&ids],
    )?
    .iter()
    .map(|row| {
        Ok(BlockingEvent {
            id: row.try_get(0)?,
            device_id: row.try_get(1)?,
            device_code: row.try_get(2)?,
            device_name: row.try_get(3)?,
            item_id: row.try_get(4)?,
            item_name: row.try_get(5)?,
            opened_at: row.try_get(6)?,
            division: row.try_get(7)?,
        })
    })
    .collect()
}

/// 草稿当前挡住发布的事件。
pub fn draft_blocking_events(db: &mut impl GenericClient, draft: &Draft) -> anyhow::Result<Vec<BlockingEvent>> {
    let removed: BTreeSet<i64> = removed_items(db, draft)?.iter().map(|i| i.id).collect();
    blocking_events(db, &removed)
}

/// 草稿发布成新版本（#10 第 6 条：确认后才发布生效；锁序：草稿行 → 模板行，见模块说明）。
pub fn publish_draft(tx: &mut Transaction<'_>, draft_id: i64, actor: &str) -> anyhow::Result<PublishOutcome> {
    let Some(draft) = tx.query_opt(&format!("SELECT {DRAFT_COLUMNS} FROM template_drafts WHERE id=$1 FOR UPDATE"), &[&draft_id])? else {
        return Ok(PublishOutcome::Rejected("草稿不存在".into()));
    };
    let draft = draft_from_row(&draft)?;
    if !draft.is_open() {
        return Ok(PublishOutcome::Rejected("草稿已发布或已放弃，不能再发布".into()));
    }
    let mut items = match normalize_items(&draft.items) {
        Ok(items) => items,
        Err(error) => return Ok(PublishOutcome::Rejected(error.0)),
    };
    let changed_meanwhile = |version: Option<i64>| {
        PublishOutcome::Rejected(format!(
            "在你核对期间，模板「{}」已被发布成 v{}；请放弃本草稿，按现行版本重新起草后再核对",
            draft.template_name,
            version.unwrap_or(0)
        ))
    };
    // 锁模板行再读现行版本（新模板按名称再查一次：核对期间可能有人建了同名模板）
    let template_id = match draft.template_id {
        Some(id) => Some(id),
        None => template_id_by_name(tx, &draft.template_name)?,
    };
    let current_version: Option<i64> = match template_id {
        Some(id) => tx.query_opt("SELECT current_version FROM templates WHERE id=$1 FOR UPDATE", &[&id])?.map(|row| row.try_get(0)).transpose()?.flatten(),
        None => None,
    };
    if current_version != draft.base_version {
        return Ok(changed_meanwhile(current_version));
    }
    let existing: BTreeMap<i64, String> = match template_id {
        Some(id) => tx
            .query("SELECT id, name FROM template_items WHERE template_id=$1", &[&id])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<anyhow::Result<_>>()?,
        None => BTreeMap::new(),
    };
    if let Err(error) = plan_item_ids(&existing, &mut items) {
        return Ok(PublishOutcome::Rejected(error.0));
    }
    let previous = match template_id {
        Some(id) => templates_store::pg::current_items(tx, id)?,
        None => None,
    };
    let kept: BTreeSet<i64> = items.iter().filter(|i| i.id > 0).map(|i| i.id).collect();
    let removed: BTreeSet<i64> = previous.iter().flatten().map(|i| i.id).filter(|id| !kept.contains(id)).collect();
    let blocking = blocking_events(tx, &removed)?;
    if !blocking.is_empty() {
        return Ok(PublishOutcome::Blocked(blocking));
    }

    // 到这里不会再被拒：以下才开始写库
    let moment = now_text();
    let template_id = match template_id {
        Some(id) => id,
        None => {
            let created = tx.query_opt(
                "INSERT INTO templates(name, created_at) VALUES ($1,$2) ON CONFLICT (name) DO NOTHING RETURNING id",
                &[&draft.template_name, &moment],
            )?;
            match created {
                Some(row) => row.try_get(0)?,
                None => {
                    // 同名新模板刚被别人建成并提交（ON CONFLICT 已等到对方提交）：按核对期间已被发布处理
                    let version = tx.query_one("SELECT current_version FROM templates WHERE name=$1", &[&draft.template_name])?.try_get(0)?;
                    return Ok(changed_meanwhile(version));
                }
            }
        }
    };
    // 改名：先挪到临时名再改成新名，两项互换名称时也不撞「模板内名称唯一」
    let renamed: Vec<(i64, String)> =
        items.iter().filter(|i| i.id > 0 && existing.get(&i.id) != Some(&i.name)).map(|i| (i.id, i.name.clone())).collect();
    for (id, _) in &renamed {
        tx.execute("UPDATE template_items SET name=$1 WHERE id=$2", &[&format!("\u{1}改名中#{id}"), id])?;
    }
    for (id, name) in &renamed {
        tx.execute("UPDATE template_items SET name=$1 WHERE id=$2", &[name, id])?;
    }
    for item in items.iter_mut().filter(|i| i.id == 0) {
        item.id = tx.query_one("INSERT INTO template_items(template_id, name) VALUES ($1,$2) RETURNING id", &[&template_id, &item.name])?.try_get(0)?;
    }
    let version = current_version.unwrap_or(0) + 1;
    let summary = change_summary(previous.as_deref(), &items);
    let source = if draft.source == SOURCE_EXCEL { format!("{SOURCE_EXCEL}（{}）", draft.source_file) } else { VERSION_SOURCE_EDIT.to_string() };
    tx.execute(
        "INSERT INTO template_versions(template_id, version, items_json, change_summary, source, published_by, published_at) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        &[&template_id, &version, &serde_json::to_string(&items)?, &summary, &source, &actor, &moment],
    )?;
    tx.execute("UPDATE templates SET current_version=$1 WHERE id=$2", &[&version, &template_id])?;
    tx.execute(
        "UPDATE template_drafts SET state=$1, published_version=$2, template_id=$3, updated_by=$4, updated_at=$5 WHERE id=$6",
        &[&DRAFT_PUBLISHED, &version, &template_id, &actor, &moment, &draft_id],
    )?;
    audit(tx, actor, "发布模板版本", &format!("{} v{version}（{} 项，{source}，草稿 #{draft_id}）：{summary}", draft.template_name, items.len()))?;
    Ok(PublishOutcome::Published { template_id, version, summary })
}

fn open_event(db: &mut impl GenericClient, event_id: i64) -> anyhow::Result<Option<OpenEvent>> {
    db.query_opt(
        "SELECT id, device_id, item_id, item_name, opened_at, opened_submission_id, division, team, erp_order FROM abnormal_events WHERE id=$1 AND state='open'",
        &[&event_id],
    )?
    .map(|row| {
        Ok(OpenEvent {
            id: row.try_get(0)?,
            device_id: row.try_get(1)?,
            item_id: row.try_get(2)?,
            item_name: row.try_get(3)?,
            opened_at: row.try_get(4)?,
            opened_submission_id: row.try_get(5)?,
            division: row.try_get(6)?,
            team: row.try_get(7)?,
            erp_order: row.try_get(8)?,
        })
    })
    .transpose()
}

/// 取待核对草稿与它要删的项上的一条未关闭事件；先锁事件所在设备再按「仍未关闭」重读（同设备的重算、关闭在锁上排队）。
fn draft_and_event(tx: &mut Transaction<'_>, draft_id: i64, event_id: i64) -> anyhow::Result<Result<(Draft, OpenEvent), DraftProblem>> {
    let Some(draft) = load_draft(tx, draft_id)?.filter(Draft::is_open) else {
        return Ok(problem("草稿不存在或已发布/放弃"));
    };
    let device_id: Option<i64> = tx.query_opt("SELECT device_id FROM abnormal_events WHERE id=$1", &[&event_id])?.map(|row| row.try_get(0)).transpose()?;
    let Some(device_id) = device_id else { return Ok(problem("该异常事件不存在或已关闭")) };
    lock_device(tx, device_id)?;
    let Some(event) = open_event(tx, event_id)? else { return Ok(problem("该异常事件不存在或已关闭")) };
    if !removed_items(tx, &draft)?.iter().any(|i| i.id == event.item_id) {
        return Ok(problem("只能在这里处置本草稿要删除的点检项上的事件；其他事件请由设备部门/设备员在「异常事件」页处理"));
    }
    Ok(Ok((draft, event)))
}

/// 处置②：把要删的项上一条未关闭事件迁移到本草稿保留的另一项（#10 第 4 条，裁定第 2 条口径）。返回接续事件编号。
///
/// - 原事件标 retracted（留档不计，避免与接续事件重复计数），关闭方式写明迁到哪一项，迁移本身记只追加留痕表；
/// - 目标项的事件链里插入一次「异常」观察：时刻 = 原事件开始时刻，并且「钉住」到迁移时刻——迁移时刻之前目标项自己的
///   「正常」观察不关它（迁移前两项分开点检，目标项正常不代表原项恢复）；迁移之后目标项点检恢复正常或人工关闭才关闭
///   （规则落在 events::pg::rebuild_item_events）；
/// - 接续事件开始时刻不变、持续时长不断开；ERP 单号随之带过去（接续事件原本没有单号时）；
/// - 这台设备的原项从此不再单独重算事件链（项已删，避免重算把原事件又开出来）。
pub fn migrate_event(tx: &mut Transaction<'_>, draft_id: i64, event_id: i64, to_item_id: i64, actor: &str, reason: &str) -> anyhow::Result<Result<i64, DraftProblem>> {
    let (draft, event) = match draft_and_event(tx, draft_id, event_id)? {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let reason = match reason_text(reason, "请填写迁移原因") {
        Ok(reason) => reason,
        Err(error) => return Ok(Err(error)),
    };
    let Some(target) = kept_items(tx, &draft)?.into_iter().find(|i| i.id == to_item_id) else {
        return Ok(problem("只能迁移到本草稿里保留的原有点检项"));
    };
    if tx.query_opt("SELECT 1 FROM item_event_migrations WHERE device_id=$1 AND from_item_id=$2", &[&event.device_id, &event.item_id])?.is_some() {
        return Ok(problem("这台设备的这一项已经迁移过"));
    }
    let moment = now_text();
    tx.execute(
        "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id, opened_at, \
         opened_submission_id, division, team, draft_id, migrated_by, migrated_at, reason) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)",
        &[
            &event.device_id, &event.item_id, &event.item_name, &target.id, &target.name, &event.id, &event.opened_at,
            &event.opened_submission_id, &event.division, &event.team, &draft_id, &actor, &moment, &reason,
        ],
    )?;
    let retracted = update_one(
        tx,
        "UPDATE abnormal_events SET state='retracted', close_mode=$1, closed_at=$2, closed_by=$3, close_note=$4 WHERE id=$5 AND state='open'",
        &[&format!("删项迁移至「{}」", target.name), &moment, &actor, &reason, &event.id],
    )?;
    anyhow::ensure!(retracted, "异常事件 {} 在迁移时已不是未关闭状态", event.id);
    crate::events::pg::rebuild_item_events(tx, event.device_id, target.id, &target.name, actor, None)?;
    let successor = tx.query_opt(
        "SELECT id, erp_order FROM abnormal_events WHERE device_id=$1 AND item_id=$2 AND state<>'retracted' AND opened_at <= $3 \
         ORDER BY opened_at DESC LIMIT 1",
        &[&event.device_id, &target.id, &event.opened_at],
    )?;
    let Some(successor) = successor else {
        anyhow::bail!("迁移后没有在「{}」上找到接续事件", target.name);
    };
    let (successor_id, successor_erp): (i64, String) = (successor.try_get(0)?, successor.try_get(1)?);
    if successor_erp.is_empty() && !event.erp_order.is_empty() {
        tx.execute("UPDATE abnormal_events SET erp_order=$1 WHERE id=$2", &[&event.erp_order, &successor_id])?;
    }
    audit(tx, actor, "删项前迁移异常事件", &migration_detail(&event, &target.name, successor_id, draft_id, &reason))?;
    Ok(Ok(successor_id))
}

/// 处置③：管理员在核对页「因删项行政关闭」被删项上的未关闭事件（#10 待裁定项裁定第 3 条）。返回设备编号（给页面提示用）。
///
/// - 只许关本草稿要删除的项上的事件；必填原因；关闭方式记「因删项行政关闭」，关闭说明写原因——不是现场恢复确认
///   （设备部门/设备员的「确认恢复」权限不变）；持续时长算到关闭时刻；
/// - 重算事件链时作为人工关闭保留（events::MANUAL_CLOSE_MODES 含本方式）；
/// - 留痕，并通知挂事件固化归属的事业部：该事业部设备员与设备部门（看全部）都在「通知」页看到。
pub fn close_for_item_removal(tx: &mut Transaction<'_>, draft_id: i64, event_id: i64, actor: &str, reason: &str) -> anyhow::Result<Result<String, DraftProblem>> {
    let (draft, event) = match draft_and_event(tx, draft_id, event_id)? {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let reason = match reason_text(reason, "请写明行政关闭的原因（如「该点检项随模板改版删除，设备已改用新项点检」）") {
        Ok(reason) => reason,
        Err(error) => return Ok(Err(error)),
    };
    let moment = now_text();
    let closed = update_one(
        tx,
        "UPDATE abnormal_events SET state='closed', closed_at=$1, close_mode=$2, closed_by=$3, close_note=$4 WHERE id=$5 AND state='open'",
        &[&moment, &CLOSED_ON_ITEM_REMOVAL, &actor, &reason, &event.id],
    )?;
    anyhow::ensure!(closed, "异常事件 {} 在关闭时已不是未关闭状态", event.id);
    let row = tx.query_one("SELECT code, name FROM devices WHERE id=$1", &[&event.device_id])?;
    let (code, name): (String, String) = (row.try_get(0)?, row.try_get(1)?);
    let detail = removal_close_detail(&code, &name, &event, &draft.template_name, actor, &reason);
    audit(tx, actor, CLOSED_ON_ITEM_REMOVAL, &detail)?;
    notify(
        tx,
        NOTICE_ITEM_REMOVAL_CLOSE,
        &format!("{code} 异常事件因删项被行政关闭"),
        &detail,
        Some(event.device_id),
        Some(&event.division),
        Some(&format!("item-removal-close:{}", event.id)),
    )?;
    Ok(Ok(code))
}
