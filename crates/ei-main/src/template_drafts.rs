//! 点检模板草稿：Excel 导入与在线修改先成草稿、核对后才发布新版本，删项护栏的三种处置（主系统，内网）。
//!
//! 在双端架构里的位置：模板只在主系统维护。本模块管「模板怎么改」——#10 第 6 条：Excel 上传只生成草稿
//! （template_drafts），管理员在核对编辑页（web/pages_template_drafts.rs）逐项核对、边看手机预览边改，确认后才
//! 发布成新版本（template_versions，版本快照格式与 templates_store 一致）；发布即生效，配置包由后台按内容变化
//! 自动重发采集端。种子（lib.rs::seed）仍走 templates_store::publish_version 直接发布，不经草稿。
//!
//! 口径（逐条移植 Python main/template_versions.py 与 main/views_admin.py 核对页部分）：
//!   - 稳定编号（#10 第 1 条）：同一模板内同名项沿用原编号；核对页改名的项带着原编号走，改名不算删项；
//!     新版本里没有的项从快照里消失（template_items 里的编号保留，日后同名恢复时沿用）；
//!   - 并发（#10 第 1 条）：草稿记下起草时的现行版本号；发布时现行版本已不是它（别人在核对期间发布过）就拒绝，
//!     请放弃本草稿、按现行版本重新起草；
//!   - 必填默认（#10 待裁定项裁定第 4 条）：Excel 无「必填」列一律不必填，数值项同样不默认必填，由管理员在核对页逐项勾定；
//!     打勾项的正常/异常开关本身就必选，「必填」只对数值/文字项有意义，打勾项一律存为不必填；
//!   - 删项护栏（#10 第 4 条）：要删的项上有未关闭异常事件时拒绝发布并逐条列出；三种处置（#10 裁定第 3 条）：
//!     ①设备部门/事业部设备员在「异常事件」页确认恢复；②管理员迁移到本草稿保留的项（migrate_event）；
//!     ③管理员「因删项行政关闭」（close_for_item_removal）。

use crate::events::{self, CLOSED_ON_ITEM_REMOVAL};
use crate::store::{audit, notify, now_text};
use crate::templates_store::{self, ItemDef};
use ei_core::item_rules::{FillKind, NormalRange, range_text};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 本块的库迁移（第 7 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
CREATE TABLE template_drafts(                -- 模板草稿（#10 第 6 条：导入与在线修改先成草稿，核对后才发布）
    id INTEGER PRIMARY KEY,
    template_name TEXT NOT NULL,
    template_id INTEGER REFERENCES templates(id),  -- 挂到的已有模板；新模板为空，发布后回填
    base_version INTEGER,                   -- 起草时模板的现行版本号（新模板为空），发布时据此判断核对期间有没有人发布过
    items_json TEXT NOT NULL,               -- 核对页上的逐项内容（原样保存管理员的输入，发布时才校验规整）
    source TEXT NOT NULL,                   -- Excel 导入 / 编辑现行版本
    source_file TEXT NOT NULL DEFAULT '',   -- Excel 导入时的文件名
    state TEXT NOT NULL DEFAULT 'draft',    -- draft 待核对 / published 已发布 / discarded 已放弃
    published_version INTEGER,
    created_by TEXT NOT NULL, created_at TEXT NOT NULL,
    updated_by TEXT, updated_at TEXT NOT NULL
);
CREATE TABLE item_event_migrations(          -- 删项前把未关闭异常事件迁移到保留项的留痕（#10 第 4 条、裁定第 2 条）
    id INTEGER PRIMARY KEY,
    device_id INTEGER NOT NULL,
    from_item_id INTEGER NOT NULL, from_item_name TEXT NOT NULL,
    to_item_id INTEGER NOT NULL, to_item_name TEXT NOT NULL,
    event_id INTEGER NOT NULL,              -- 原事件（迁移后标 retracted 留档不计）
    opened_at TEXT NOT NULL,                -- 原事件开始时刻：接续事件沿用它，持续时长不断开
    opened_submission_id INTEGER,
    division TEXT NOT NULL, team TEXT NOT NULL DEFAULT '',
    draft_id INTEGER,
    migrated_by TEXT NOT NULL, migrated_at TEXT NOT NULL,
    reason TEXT NOT NULL
);
CREATE INDEX idx_item_event_migrations_to ON item_event_migrations(device_id, to_item_id);
CREATE INDEX idx_item_event_migrations_from ON item_event_migrations(device_id, from_item_id);
CREATE TRIGGER item_event_migrations_no_update BEFORE UPDATE ON item_event_migrations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER item_event_migrations_no_delete BEFORE DELETE ON item_event_migrations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
";

/// 草稿来源：Excel 导入。
pub const SOURCE_EXCEL: &str = "Excel 导入";
/// 草稿来源：以现行版本为底在线修改。
pub const SOURCE_CURRENT: &str = "编辑现行版本";
/// 版本来源：经核对编辑页发布的在线修改（Excel 导入的草稿发布后来源记「Excel 导入（文件名）」）。
pub const VERSION_SOURCE_EDIT: &str = "核对编辑";

/// 草稿状态。
pub const DRAFT_OPEN: &str = "draft";
/// 已发布。
pub const DRAFT_PUBLISHED: &str = "published";
/// 已放弃。
pub const DRAFT_DISCARDED: &str = "discarded";

/// 核对页「填法」下拉的取值：打勾 / 数值（不设范围，不自动判定）/ 数值带范围（超限自动判异常）/ 文字（#10 第 5、6 条）。
pub const KIND_CHECK: &str = "check";
/// 数值（不设范围）。
pub const KIND_NUMERIC: &str = "numeric";
/// 数值带范围。
pub const KIND_NUMERIC_RANGE: &str = "numeric_range";
/// 文字。
pub const KIND_TEXT: &str = "text";
/// 下拉选项（取值, 中文名），核对页与预览脚本同一套。
pub const KIND_OPTIONS: [(&str, &str); 4] =
    [(KIND_CHECK, "打勾"), (KIND_NUMERIC, "数值"), (KIND_NUMERIC_RANGE, "数值带范围"), (KIND_TEXT, "文字")];

/// 一张草稿最多多少行（防止表单被灌入超大行数；Python 版 DRAFT_MAX_ITEMS 同为 200）。
pub const DRAFT_MAX_ITEMS: usize = 200;
/// 点检项文字字段的长度上限（核对页输入框同口径，Python ITEM_TEXT_LIMITS；防止一次粘贴把整段说明塞进点检项）。
pub const LIMIT_PART: usize = 50;
/// 名称上限。
pub const LIMIT_NAME: usize = 100;
/// 标准上限。
pub const LIMIT_STANDARD: usize = 300;
/// 方法上限。
pub const LIMIT_METHOD: usize = 100;
/// 单位上限。
pub const LIMIT_UNIT: usize = 20;
/// 「正常范围」原文上限。
const LIMIT_RANGE_SOURCE: usize = 100;
/// 迁移/行政关闭原因的长度上限（与 Python 版同为 200 字）。
pub const REASON_MAX_CHARS: usize = 200;

/// 核对页上的一行，原样保存管理员的输入（文字未校验）；发布时经 normalize_items 规整成 ItemDef。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DraftItem {
    /// 原点检项编号（沿用）；None = 新增
    pub item_id: Option<i64>,
    /// 部位
    pub part: String,
    /// 名称
    pub name: String,
    /// 点检标准
    pub standard: String,
    /// 点检方法
    pub method: String,
    /// 填法（KIND_* 之一）
    pub fill_kind: String,
    /// 下限（文字，空 = 不限）
    pub range_low: String,
    /// 上限（文字，空 = 不限）
    pub range_high: String,
    /// 含下限
    pub low_inclusive: bool,
    /// 含上限
    pub high_inclusive: bool,
    /// 单位
    pub range_unit: String,
    /// Excel「正常范围」原文（给管理员对照解析结果）
    pub range_source: String,
    /// 必填
    pub required: bool,
    /// 关键安全项（#12 第 2 条）
    pub safety_critical: bool,
}

fn show_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 { format!("{}", value as i64) } else { format!("{value}") }
}

impl DraftItem {
    /// 由一个已有定义（Excel 解析结果或现行版本的一项）生成草稿行。
    pub fn from_def(item: &ItemDef) -> DraftItem {
        let range = item.range.clone().unwrap_or(NormalRange {
            low: None,
            high: None,
            low_inclusive: true,
            high_inclusive: true,
            unit: String::new(),
        });
        let has_bound = range.low.is_some() || range.high.is_some();
        let fill_kind = match item.fill_kind {
            FillKind::Check => KIND_CHECK,
            FillKind::Text => KIND_TEXT,
            FillKind::Numeric if has_bound => KIND_NUMERIC_RANGE,
            FillKind::Numeric => KIND_NUMERIC,
        };
        DraftItem {
            item_id: (item.id > 0).then_some(item.id),
            part: item.part.clone(),
            name: item.name.clone(),
            standard: item.standard.clone(),
            method: item.method.clone(),
            fill_kind: fill_kind.into(),
            range_low: range.low.map(show_number).unwrap_or_default(),
            range_high: range.high.map(show_number).unwrap_or_default(),
            low_inclusive: range.low_inclusive,
            high_inclusive: range.high_inclusive,
            range_unit: range.unit,
            range_source: item.range_source.clone(),
            required: item.required,
            safety_critical: item.safety_critical,
        }
    }
}

/// 草稿内容不合规或状态不允许（名称空、重名、范围颠倒、核对期间他人已发布等），文字直接展示给管理员。
#[derive(Debug, Clone, PartialEq)]
pub struct DraftProblem(pub String);

impl std::fmt::Display for DraftProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DraftProblem {}

fn problem<T>(text: impl Into<String>) -> Result<T, DraftProblem> {
    Err(DraftProblem(text.into()))
}

fn clip(text: &str, limit: usize) -> String {
    text.trim().chars().take(limit).collect()
}

fn number_or_none(text: &str, label: &str, item_name: &str) -> Result<Option<f64>, DraftProblem> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(Some(value)),
        _ => problem(format!("「{item_name}」的{label}「{text}」不是数字")),
    }
}

/// 把草稿里的一行规整成标准定义（校验并截断），不合规返回 DraftProblem。编号沿用 item_id（新增为 0）。
pub fn normalize_item(raw: &DraftItem) -> Result<ItemDef, DraftProblem> {
    let name = clip(&raw.name, LIMIT_NAME);
    if name.is_empty() {
        return problem("有点检项没填名称");
    }
    let fill_kind = match raw.fill_kind.as_str() {
        KIND_CHECK => FillKind::Check,
        KIND_NUMERIC | KIND_NUMERIC_RANGE => FillKind::Numeric,
        KIND_TEXT => FillKind::Text,
        _ => return problem(format!("「{name}」的填法不对（只能是 打勾/数值/数值带范围/文字）")),
    };
    let range = if fill_kind == FillKind::Numeric {
        let unit = clip(&raw.range_unit, LIMIT_UNIT);
        if raw.fill_kind == KIND_NUMERIC {
            // 「数值」= 只记读数、不设范围、不自动判定；单位照样保留给操作者看
            (!unit.is_empty()).then(|| NormalRange { low: None, high: None, low_inclusive: true, high_inclusive: true, unit })
        } else {
            let low = number_or_none(&raw.range_low, "下限", &name)?;
            let high = number_or_none(&raw.range_high, "上限", &name)?;
            if low.is_none() && high.is_none() {
                return problem(format!("「{name}」选了「数值带范围」却没填上下限：不设范围请改选「数值」"));
            }
            if let (Some(l), Some(h)) = (low, high) {
                if l > h {
                    return problem(format!("「{name}」的下限大于上限"));
                }
                if l == h && !(raw.low_inclusive && raw.high_inclusive) {
                    return problem(format!("「{name}」的上下限相同却不含边界，任何值都会判异常"));
                }
            }
            // 开闭区间默认含边界（闭区间，#10 第 5 条）；只填一侧时另一侧的开闭无意义，按含边界存
            Some(NormalRange {
                low,
                high,
                low_inclusive: if low.is_some() { raw.low_inclusive } else { true },
                high_inclusive: if high.is_some() { raw.high_inclusive } else { true },
                unit,
            })
        }
    } else {
        // 打勾/文字项没有数值范围：文字项不从文字里判异常（#10 第 5 条），清空免得误用
        None
    };
    Ok(ItemDef {
        id: raw.item_id.filter(|id| *id > 0).unwrap_or(0),
        seq: 0,
        part: clip(&raw.part, LIMIT_PART),
        name,
        standard: clip(&raw.standard, LIMIT_STANDARD),
        method: clip(&raw.method, LIMIT_METHOD),
        fill_kind,
        range,
        // 打勾项的正常/异常开关本身就必选，「必填」只对要填值的数值/文字项有意义（Python normalize_item 同口径）
        required: raw.required && fill_kind != FillKind::Check,
        safety_critical: raw.safety_critical,
        range_source: clip(&raw.range_source, LIMIT_RANGE_SOURCE),
    })
}

/// 规整一整张草稿：逐项校验、检查重名，序号按列表顺序重排为 1、2、3…
pub fn normalize_items(raw_items: &[DraftItem]) -> Result<Vec<ItemDef>, DraftProblem> {
    if raw_items.is_empty() {
        return problem("模板里至少要有一个点检项");
    }
    let mut items = raw_items.iter().map(normalize_item).collect::<Result<Vec<_>, _>>()?;
    let mut seen = BTreeSet::new();
    let duplicated: BTreeSet<&str> = items.iter().filter(|i| !seen.insert(i.name.as_str())).map(|i| i.name.as_str()).collect();
    if !duplicated.is_empty() {
        // 点检项名称是模板内的唯一键（改版时靠它对位历史记录），不能重名
        return problem(format!("点检项目名称重复：{}", duplicated.into_iter().collect::<Vec<_>>().join("、")));
    }
    let mut ids = BTreeSet::new();
    if items.iter().filter(|i| i.id > 0).any(|i| !ids.insert(i.id)) {
        return problem("同一个原点检项出现了两次，请删掉多余的一行");
    }
    for (index, item) in items.iter_mut().enumerate() {
        item.seq = index as i64 + 1;
    }
    Ok(items)
}

/// 一张草稿（库行 + 逐项内容）。
#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    /// 草稿编号
    pub id: i64,
    /// 模板名称
    pub template_name: String,
    /// 挂到的已有模板
    pub template_id: Option<i64>,
    /// 起草时的现行版本号
    pub base_version: Option<i64>,
    /// 来源
    pub source: String,
    /// Excel 文件名
    pub source_file: String,
    /// 状态
    pub state: String,
    /// 发布成的版本号
    pub published_version: Option<i64>,
    /// 起草人
    pub created_by: String,
    /// 起草时刻
    pub created_at: String,
    /// 逐项内容
    pub items: Vec<DraftItem>,
}

impl Draft {
    /// 待核对（还能改、能发布）。
    pub fn is_open(&self) -> bool {
        self.state == DRAFT_OPEN
    }

    /// 本草稿保留的原有点检项编号。
    pub fn kept_ids(&self) -> BTreeSet<i64> {
        self.items.iter().filter_map(|i| i.item_id).collect()
    }
}

/// 读草稿；不存在返回 None。
pub fn load_draft(connection: &Connection, draft_id: i64) -> anyhow::Result<Option<Draft>> {
    let row = connection
        .query_row(
            "SELECT id, template_name, template_id, base_version, source, source_file, state, published_version, created_by, created_at, items_json \
             FROM template_drafts WHERE id=?",
            [draft_id],
            |row| {
                Ok((
                    Draft {
                        id: row.get(0)?,
                        template_name: row.get(1)?,
                        template_id: row.get(2)?,
                        base_version: row.get(3)?,
                        source: row.get(4)?,
                        source_file: row.get(5)?,
                        state: row.get(6)?,
                        published_version: row.get(7)?,
                        created_by: row.get(8)?,
                        created_at: row.get(9)?,
                        items: Vec::new(),
                    },
                    row.get::<_, String>(10)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((mut draft, json)) => {
            draft.items = serde_json::from_str(&json)?;
            Some(draft)
        }
        None => None,
    })
}

fn template_id_by_name(connection: &Connection, name: &str) -> rusqlite::Result<Option<i64>> {
    connection.query_row("SELECT id FROM templates WHERE name=?", [name], |row| row.get(0)).optional()
}

/// 新建草稿，返回草稿编号。导入同名模板时挂到已有模板上，逐项按名称对上现行版本的原编号（核对页显示「沿用/新增」）。
pub fn create_draft(
    connection: &Connection,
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
    let template_id = match template_id {
        Some(id) => Some(id),
        None => template_id_by_name(connection, &name)?,
    };
    let (base_version, current) = match template_id {
        Some(id) => (templates_store::current_version(connection, id)?, templates_store::current_items(connection, id)?.unwrap_or_default()),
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
    connection.execute(
        "INSERT INTO template_drafts(template_name, template_id, base_version, items_json, source, source_file, created_by, created_at, updated_at) \
         VALUES (?,?,?,?,?,?,?,?,?)",
        params![name, template_id, base_version, serde_json::to_string(&drafted)?, source, source_file, actor, moment, moment],
    )?;
    let draft_id = connection.last_insert_rowid();
    audit(connection, actor, "起草点检模板", &format!("{name}（{source}，{} 项，草稿 #{draft_id}）", drafted.len()))?;
    Ok(Ok(draft_id))
}

/// Excel 上传：解析成草稿（#10 第 6 条：不再上传即发布）。返回（草稿编号, 模板名, 项数）。
pub fn draft_from_excel(connection: &Connection, bytes: &[u8], filename: &str, actor: &str) -> anyhow::Result<Result<(i64, String, usize), DraftProblem>> {
    let fallback_title = filename.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(filename);
    let (name, items) = match templates_store::parse_template(bytes, fallback_title) {
        Ok(parsed) => parsed,
        Err(error) => return Ok(problem(error.0)),
    };
    Ok(create_draft(connection, &name, &items, actor, SOURCE_EXCEL, filename, None)?.map(|id| (id, name, items.len())))
}

/// 以模板现行版本为底起草（在线修改模板）。
pub fn draft_from_current(connection: &Connection, template_id: i64, actor: &str) -> anyhow::Result<Result<i64, DraftProblem>> {
    let name: Option<String> = connection.query_row("SELECT name FROM templates WHERE id=?", [template_id], |row| row.get(0)).optional()?;
    let Some(name) = name else { return Ok(problem("模板不存在")) };
    let Some(items) = templates_store::current_items(connection, template_id)? else {
        return Ok(problem("该模板还没有发布过任何版本"));
    };
    create_draft(connection, &name, &items, actor, SOURCE_CURRENT, "", Some(template_id))
}

/// 保存核对修改（不校验、不发布；采集端仍用现行版本）。
pub fn save_draft_items(connection: &Connection, draft_id: i64, items: &[DraftItem], actor: &str) -> anyhow::Result<()> {
    connection.execute(
        "UPDATE template_drafts SET items_json=?, updated_by=?, updated_at=? WHERE id=? AND state=?",
        params![serde_json::to_string(items)?, actor, now_text(), draft_id, DRAFT_OPEN],
    )?;
    Ok(())
}

/// 放弃草稿（现行模板不受影响）。返回是否真的放弃了（已发布/已放弃的不动）。
pub fn discard_draft(connection: &Connection, draft_id: i64, actor: &str) -> anyhow::Result<bool> {
    let Some(draft) = load_draft(connection, draft_id)? else { return Ok(false) };
    if !draft.is_open() {
        return Ok(false);
    }
    connection.execute(
        "UPDATE template_drafts SET state=?, updated_by=?, updated_at=? WHERE id=?",
        params![DRAFT_DISCARDED, actor, now_text(), draft_id],
    )?;
    audit(connection, actor, "放弃点检模板草稿", &format!("{}（草稿 #{draft_id}）", draft.template_name))?;
    Ok(true)
}

/// 待核对的草稿（新到旧），模板清单页列出。
pub fn open_drafts(connection: &Connection) -> anyhow::Result<Vec<Draft>> {
    let mut statement = connection.prepare("SELECT id FROM template_drafts WHERE state=? ORDER BY id DESC")?;
    let ids: Vec<i64> = statement.query_map([DRAFT_OPEN], |row| row.get(0))?.collect::<Result<_, _>>()?;
    let mut drafts = Vec::new();
    for id in ids {
        drafts.extend(load_draft(connection, id)?);
    }
    Ok(drafts)
}

// ---------------------------------------------------------------------------------------------
// 删项护栏（#10 第 4 条）
// ---------------------------------------------------------------------------------------------

/// 挡住发布的一条未关闭异常事件。
#[derive(Debug, Clone, Serialize)]
pub struct BlockingEvent {
    /// 事件编号
    pub id: i64,
    /// 设备
    pub device_id: i64,
    /// 设备编号
    pub device_code: String,
    /// 设备名称
    pub device_name: String,
    /// 点检项（将删除）
    pub item_id: i64,
    /// 点检项名称
    pub item_name: String,
    /// 异常开始时刻
    pub opened_at: String,
    /// 事件固化的归属事业部
    pub division: String,
}

/// 草稿发布后将被删除的现行点检项（现行版本里有、草稿里没有保留的）。
pub fn removed_items(connection: &Connection, draft: &Draft) -> anyhow::Result<Vec<ItemDef>> {
    let Some(template_id) = draft.template_id else { return Ok(Vec::new()) };
    let kept = draft.kept_ids();
    Ok(templates_store::current_items(connection, template_id)?.unwrap_or_default().into_iter().filter(|i| !kept.contains(&i.id)).collect())
}

/// 草稿保留的现行点检项（迁移目标只能是它们：有编号、发布后仍在用）。
pub fn kept_items(connection: &Connection, draft: &Draft) -> anyhow::Result<Vec<ItemDef>> {
    let Some(template_id) = draft.template_id else { return Ok(Vec::new()) };
    let kept = draft.kept_ids();
    Ok(templates_store::current_items(connection, template_id)?.unwrap_or_default().into_iter().filter(|i| kept.contains(&i.id)).collect())
}

/// 要删的项上还没关闭的异常事件（按设备编号、开始时刻排）。
pub fn blocking_events(connection: &Connection, removed_ids: &BTreeSet<i64>) -> anyhow::Result<Vec<BlockingEvent>> {
    if removed_ids.is_empty() {
        return Ok(Vec::new());
    }
    let marks = vec!["?"; removed_ids.len()].join(",");
    let mut statement = connection.prepare(&format!(
        "SELECT e.id, e.device_id, d.code, d.name, e.item_id, e.item_name, e.opened_at, e.division FROM abnormal_events e \
         JOIN devices d ON d.id=e.device_id WHERE e.state='open' AND e.item_id IN ({marks}) ORDER BY d.code, e.opened_at"
    ))?;
    let rows = statement
        .query_map(rusqlite::params_from_iter(removed_ids.iter()), |row| {
            Ok(BlockingEvent {
                id: row.get(0)?,
                device_id: row.get(1)?,
                device_code: row.get(2)?,
                device_name: row.get(3)?,
                item_id: row.get(4)?,
                item_name: row.get(5)?,
                opened_at: row.get(6)?,
                division: row.get(7)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// 草稿当前挡住发布的事件（打开核对页时预先列出，不必先点一次「发布」被拦才看到）。
pub fn draft_blocking_events(connection: &Connection, draft: &Draft) -> anyhow::Result<Vec<BlockingEvent>> {
    let removed: BTreeSet<i64> = removed_items(connection, draft)?.iter().map(|i| i.id).collect();
    blocking_events(connection, &removed)
}

// ---------------------------------------------------------------------------------------------
// 发布
// ---------------------------------------------------------------------------------------------

/// 发布的结果。
#[derive(Debug)]
pub enum PublishOutcome {
    /// 已发布：（模板编号, 版本号, 变更摘要）
    Published { template_id: i64, version: i64, summary: String },
    /// 要删的项上有未关闭异常事件，什么都没改（#10 第 4 条）
    Blocked(Vec<BlockingEvent>),
    /// 内容不合规、核对期间他人已发布、草稿已不是待核对等，什么都没改
    Rejected(String),
}

/// 给草稿里每一项定下点检项编号（不写库）：先认带原编号的（改名也沿用），再按名称对位模板里已有的项，都没有为 0（新增）。
/// 返回 Err 表示改名撞上该模板以前用过、本版没用到的另一项的名称（库里名称唯一）。
fn plan_item_ids(existing: &BTreeMap<i64, String>, items: &mut [ItemDef]) -> Result<(), DraftProblem> {
    let by_name: BTreeMap<&str, i64> = existing.iter().map(|(id, name)| (name.as_str(), *id)).collect();
    let mut taken = BTreeSet::new();
    for item in items.iter_mut() {
        if item.id > 0 && existing.contains_key(&item.id) && taken.insert(item.id) {
            continue;
        }
        item.id = 0;
    }
    for item in items.iter_mut().filter(|i| i.id == 0) {
        if let Some(id) = by_name.get(item.name.as_str()) {
            if taken.insert(*id) {
                item.id = *id;
            }
        }
    }
    for item in items.iter() {
        if let Some(holder) = by_name.get(item.name.as_str()) {
            if *holder != item.id && !taken.contains(holder) {
                return problem(format!(
                    "「{}」与该模板以前用过的点检项重名：要恢复那一项请删掉本行的原编号关联（重新导入时按名称自动对位），或换个名称",
                    item.name
                ));
            }
        }
    }
    Ok(())
}

/// 草稿发布成新版本（#10 第 6 条：确认后才发布生效）。库里的改动由调用方的事务提交。
pub fn publish_draft(connection: &Connection, draft_id: i64, actor: &str) -> anyhow::Result<PublishOutcome> {
    let Some(draft) = load_draft(connection, draft_id)? else { return Ok(PublishOutcome::Rejected("草稿不存在".into())) };
    if !draft.is_open() {
        return Ok(PublishOutcome::Rejected("草稿已发布或已放弃，不能再发布".into()));
    }
    let mut items = match normalize_items(&draft.items) {
        Ok(items) => items,
        Err(error) => return Ok(PublishOutcome::Rejected(error.0)),
    };
    // 并发：草稿挂的模板（新模板按名称再查一次——核对期间可能有人建了同名模板）现行版本须仍是起草时那一版
    let template_id = match draft.template_id {
        Some(id) => Some(id),
        None => template_id_by_name(connection, &draft.template_name)?,
    };
    let current_version = match template_id {
        Some(id) => templates_store::current_version(connection, id)?,
        None => None,
    };
    if current_version != draft.base_version {
        return Ok(PublishOutcome::Rejected(format!(
            "在你核对期间，模板「{}」已被发布成 v{}；请放弃本草稿，按现行版本重新起草后再核对",
            draft.template_name,
            current_version.unwrap_or(0)
        )));
    }
    let existing: BTreeMap<i64, String> = match template_id {
        Some(id) => {
            let mut statement = connection.prepare("SELECT id, name FROM template_items WHERE template_id=?")?;
            let rows = statement.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?.collect::<Result<_, _>>()?;
            rows
        }
        None => BTreeMap::new(),
    };
    if let Err(error) = plan_item_ids(&existing, &mut items) {
        return Ok(PublishOutcome::Rejected(error.0));
    }
    let previous = match template_id {
        Some(id) => templates_store::current_items(connection, id)?,
        None => None,
    };
    let kept: BTreeSet<i64> = items.iter().filter(|i| i.id > 0).map(|i| i.id).collect();
    let removed: BTreeSet<i64> = previous.iter().flatten().map(|i| i.id).filter(|id| !kept.contains(id)).collect();
    let blocking = blocking_events(connection, &removed)?;
    if !blocking.is_empty() {
        return Ok(PublishOutcome::Blocked(blocking));
    }

    let moment = now_text();
    let template_id = match template_id {
        Some(id) => id,
        None => {
            connection.execute("INSERT INTO templates(name, created_at) VALUES (?,?)", params![draft.template_name, moment])?;
            connection.last_insert_rowid()
        }
    };
    // 改名：先挪到临时名再改成新名，两项互换名称时也不撞库里的「模板内名称唯一」
    let renamed: Vec<(i64, String)> =
        items.iter().filter(|i| i.id > 0 && existing.get(&i.id) != Some(&i.name)).map(|i| (i.id, i.name.clone())).collect();
    for (id, _) in &renamed {
        connection.execute("UPDATE template_items SET name=? WHERE id=?", params![format!("\u{1}改名中#{id}"), id])?;
    }
    for (id, name) in &renamed {
        connection.execute("UPDATE template_items SET name=? WHERE id=?", params![name, id])?;
    }
    for item in items.iter_mut().filter(|i| i.id == 0) {
        connection.execute("INSERT INTO template_items(template_id, name) VALUES (?,?)", params![template_id, item.name])?;
        item.id = connection.last_insert_rowid();
    }
    let version = current_version.unwrap_or(0) + 1;
    let summary = change_summary(previous.as_deref(), &items);
    let source = if draft.source == SOURCE_EXCEL { format!("{SOURCE_EXCEL}（{}）", draft.source_file) } else { VERSION_SOURCE_EDIT.to_string() };
    connection.execute(
        "INSERT INTO template_versions(template_id, version, items_json, change_summary, source, published_by, published_at) VALUES (?,?,?,?,?,?,?)",
        params![template_id, version, serde_json::to_string(&items)?, summary, source, actor, moment],
    )?;
    connection.execute("UPDATE templates SET current_version=? WHERE id=?", params![version, template_id])?;
    connection.execute(
        "UPDATE template_drafts SET state=?, published_version=?, template_id=?, updated_by=?, updated_at=? WHERE id=?",
        params![DRAFT_PUBLISHED, version, template_id, actor, moment, draft_id],
    )?;
    audit(
        connection,
        actor,
        "发布模板版本",
        &format!("{} v{version}（{} 项，{source}，草稿 #{draft_id}）：{summary}", draft.template_name, items.len()),
    )?;
    Ok(PublishOutcome::Published { template_id, version, summary })
}

fn describe_item(item: &ItemDef) -> String {
    let mut text = item.fill_kind.name().to_string();
    let range = range_text(item.range.as_ref());
    if !range.is_empty() {
        text.push_str(&format!(" {range}"));
    } else if let Some(unit) = item.range.as_ref().map(|r| r.unit.as_str()).filter(|u| !u.is_empty()) {
        text.push_str(&format!("（{unit}）"));
    }
    if item.required {
        text.push_str(" 必填");
    }
    if item.safety_critical {
        text.push_str(" 关键安全项");
    }
    format!("{text}；标准：{}", if item.standard.is_empty() { "—" } else { &item.standard })
}

/// 两版点检项的差异（按编号对位，与 Python change_summary 同口径），各条用「；」连接。before 为 None 表示首版。
pub fn change_summary(before: Option<&[ItemDef]>, after: &[ItemDef]) -> String {
    let Some(before) = before else { return format!("首版，共 {} 项", after.len()) };
    let old: BTreeMap<i64, &ItemDef> = before.iter().map(|i| (i.id, i)).collect();
    let new: BTreeSet<i64> = after.iter().map(|i| i.id).collect();
    let mut lines: Vec<String> =
        after.iter().filter(|i| !old.contains_key(&i.id)).map(|i| format!("新增「{}」（{}）", i.name, describe_item(i))).collect();
    lines.extend(before.iter().filter(|i| !new.contains(&i.id)).map(|i| format!("删除「{}」", i.name)));
    for item in after {
        let Some(was) = old.get(&item.id) else { continue };
        if was.name != item.name {
            lines.push(format!("改名「{}」→「{}」", was.name, item.name));
        }
        if describe_item(was) != describe_item(item) || was.part != item.part || was.method != item.method {
            lines.push(format!("改动「{}」：{} → {}", item.name, describe_item(was), describe_item(item)));
        }
    }
    let old_order: Vec<i64> = before.iter().map(|i| i.id).filter(|id| new.contains(id)).collect();
    let new_order: Vec<i64> = after.iter().map(|i| i.id).filter(|id| old.contains_key(id)).collect();
    if old_order != new_order {
        lines.push("调整了排序".into());
    }
    if lines.is_empty() { "内容无变化（重新发布）".into() } else { lines.join("；") }
}

// ---------------------------------------------------------------------------------------------
// 删项护栏的两种管理员处置（第三种是设备部门/设备员在「异常事件」页确认恢复，见 events::close_manually）
// ---------------------------------------------------------------------------------------------

struct OpenEvent {
    id: i64,
    device_id: i64,
    item_id: i64,
    item_name: String,
    opened_at: String,
    opened_submission_id: Option<i64>,
    division: String,
    team: String,
    erp_order: String,
}

fn open_event(connection: &Connection, event_id: i64) -> rusqlite::Result<Option<OpenEvent>> {
    connection
        .query_row(
            "SELECT id, device_id, item_id, item_name, opened_at, opened_submission_id, division, team, erp_order FROM abnormal_events WHERE id=? AND state='open'",
            [event_id],
            |row| {
                Ok(OpenEvent {
                    id: row.get(0)?,
                    device_id: row.get(1)?,
                    item_id: row.get(2)?,
                    item_name: row.get(3)?,
                    opened_at: row.get(4)?,
                    opened_submission_id: row.get(5)?,
                    division: row.get(6)?,
                    team: row.get(7)?,
                    erp_order: row.get(8)?,
                })
            },
        )
        .optional()
}

/// 迁移留痕的说明文字（SQLite/PostgreSQL 两版共用）。
fn migration_detail(event: &OpenEvent, target_name: &str, successor_id: i64, draft_id: i64, reason: &str) -> String {
    format!(
        "设备 {}「{}」{} 起的异常事件迁移至「{target_name}」（接续事件 #{successor_id}，草稿 #{draft_id}）：{reason}",
        event.device_id,
        event.item_name,
        event.opened_at.chars().take(16).collect::<String>().replace('T', " "),
    )
}

/// 因删项行政关闭的留痕/通知文字（两版共用）。
fn removal_close_detail(code: &str, name: &str, event: &OpenEvent, template_name: &str, actor: &str, reason: &str) -> String {
    format!(
        "{code} {name}「{}」自 {} 起的未关闭异常事件，因模板「{template_name}」删除该点检项，由管理员 {actor} 行政关闭：{reason}。这不是现场恢复确认，设备实际状况请设备员现场核实",
        event.item_name,
        event.opened_at.chars().take(16).collect::<String>().replace('T', " "),
    )
}

fn reason_text(reason: &str, missing: &str) -> Result<String, DraftProblem> {
    let reason = clip(reason, REASON_MAX_CHARS);
    if reason.is_empty() { problem(missing) } else { Ok(reason) }
}

/// 取待核对草稿与它要删的项上的一条未关闭事件；任何一步对不上都给出管理员看得懂的原因。
fn draft_and_event(connection: &Connection, draft_id: i64, event_id: i64) -> anyhow::Result<Result<(Draft, OpenEvent, Vec<ItemDef>), DraftProblem>> {
    let Some(draft) = load_draft(connection, draft_id)?.filter(Draft::is_open) else {
        return Ok(problem("草稿不存在或已发布/放弃"));
    };
    let Some(event) = open_event(connection, event_id)? else { return Ok(problem("该异常事件不存在或已关闭")) };
    let removed = removed_items(connection, &draft)?;
    if !removed.iter().any(|i| i.id == event.item_id) {
        return Ok(problem("只能在这里处置本草稿要删除的点检项上的事件；其他事件请由设备部门/设备员在「异常事件」页处理"));
    }
    Ok(Ok((draft, event, removed)))
}

/// 处置②：把要删的项上一条未关闭事件迁移到本草稿保留的另一项（#10 第 4 条，裁定第 2 条口径）。返回接续事件编号。
///
/// - 原事件标 retracted（留档不计，避免与接续事件重复计数），关闭方式写明迁到哪一项，迁移本身记只追加留痕表；
/// - 目标项的事件链里插入一次「异常」观察：时刻 = 原事件开始时刻，并且「钉住」到迁移时刻——迁移时刻之前目标项自己的
///   「正常」观察不关它（迁移前两项分开点检，目标项正常不代表原项恢复）；迁移之后目标项点检恢复正常或人工关闭才关闭
///   （规则落在 events::rebuild_item_events）；
/// - 接续事件开始时刻不变、持续时长不断开；ERP 单号随之带过去（接续事件原本没有单号时）；
/// - 这台设备的原项从此不再单独重算事件链（项已删，避免重算把原事件又开出来）。
pub fn migrate_event(
    connection: &Connection,
    draft_id: i64,
    event_id: i64,
    to_item_id: i64,
    actor: &str,
    reason: &str,
) -> anyhow::Result<Result<i64, DraftProblem>> {
    let (draft, event, _) = match draft_and_event(connection, draft_id, event_id)? {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let reason = match reason_text(reason, "请填写迁移原因") {
        Ok(reason) => reason,
        Err(error) => return Ok(Err(error)),
    };
    let Some(target) = kept_items(connection, &draft)?.into_iter().find(|i| i.id == to_item_id) else {
        return Ok(problem("只能迁移到本草稿里保留的原有点检项"));
    };
    let already: Option<i64> = connection
        .query_row("SELECT 1 FROM item_event_migrations WHERE device_id=? AND from_item_id=?", params![event.device_id, event.item_id], |row| row.get(0))
        .optional()?;
    if already.is_some() {
        return Ok(problem("这台设备的这一项已经迁移过"));
    }
    let moment = now_text();
    connection.execute(
        "INSERT INTO item_event_migrations(device_id, from_item_id, from_item_name, to_item_id, to_item_name, event_id, opened_at, \
         opened_submission_id, division, team, draft_id, migrated_by, migrated_at, reason) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            event.device_id, event.item_id, event.item_name, target.id, target.name, event.id, event.opened_at,
            event.opened_submission_id, event.division, event.team, draft_id, actor, moment, reason
        ],
    )?;
    connection.execute(
        "UPDATE abnormal_events SET state='retracted', close_mode=?, closed_at=?, closed_by=?, close_note=? WHERE id=?",
        params![format!("删项迁移至「{}」", target.name), moment, actor, reason, event.id],
    )?;
    events::rebuild_item_events(connection, event.device_id, target.id, &target.name, actor, None)?;
    let successor: Option<(i64, String)> = connection
        .query_row(
            "SELECT id, erp_order FROM abnormal_events WHERE device_id=? AND item_id=? AND state!='retracted' AND opened_at<=? ORDER BY opened_at DESC LIMIT 1",
            params![event.device_id, target.id, event.opened_at],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((successor_id, successor_erp)) = successor else {
        anyhow::bail!("迁移后没有在「{}」上找到接续事件", target.name);
    };
    if successor_erp.is_empty() && !event.erp_order.is_empty() {
        connection.execute("UPDATE abnormal_events SET erp_order=? WHERE id=?", params![event.erp_order, successor_id])?;
    }
    audit(
        connection,
        actor,
        "删项前迁移异常事件",
        &migration_detail(&event, &target.name, successor_id, draft_id, &reason),
    )?;
    Ok(Ok(successor_id))
}

/// 通知种类：异常事件因删项被行政关闭。
pub const NOTICE_ITEM_REMOVAL_CLOSE: &str = "异常事件因删项行政关闭";

/// 处置③：管理员在核对页「因删项行政关闭」被删项上的未关闭事件（#10 待裁定项裁定第 3 条）。返回设备编号（给页面提示用）。
///
/// - 只许关本草稿要删除的项上的事件；必填原因；关闭方式记「因删项行政关闭」，关闭说明写原因——不是现场恢复确认
///   （设备部门/设备员的「确认恢复」权限不变）；持续时长算到关闭时刻；
/// - 重算事件链时作为人工关闭保留（events::MANUAL_CLOSE_MODES 含本方式）；
/// - 留痕，并通知挂事件固化归属的事业部：该事业部设备员与设备部门（看全部）都在「通知」页看到。
pub fn close_for_item_removal(connection: &Connection, draft_id: i64, event_id: i64, actor: &str, reason: &str) -> anyhow::Result<Result<String, DraftProblem>> {
    let (draft, event, _) = match draft_and_event(connection, draft_id, event_id)? {
        Ok(found) => found,
        Err(error) => return Ok(Err(error)),
    };
    let reason = match reason_text(reason, "请写明行政关闭的原因（如「该点检项随模板改版删除，设备已改用新项点检」）") {
        Ok(reason) => reason,
        Err(error) => return Ok(Err(error)),
    };
    let moment = now_text();
    connection.execute(
        "UPDATE abnormal_events SET state='closed', closed_at=?, close_mode=?, closed_by=?, close_note=? WHERE id=?",
        params![moment, CLOSED_ON_ITEM_REMOVAL, actor, reason, event.id],
    )?;
    let (code, name): (String, String) =
        connection.query_row("SELECT code, name FROM devices WHERE id=?", [event.device_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let detail = removal_close_detail(&code, &name, &event, &draft.template_name, actor, &reason);
    audit(connection, actor, CLOSED_ON_ITEM_REMOVAL, &detail)?;
    notify(
        connection,
        NOTICE_ITEM_REMOVAL_CLOSE,
        &format!("{code} 异常事件因删项被行政关闭"),
        &detail,
        Some(event.device_id),
        Some(&event.division),
        Some(&format!("item-removal-close:{}", event.id)),
    )?;
    Ok(Ok(code))
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
