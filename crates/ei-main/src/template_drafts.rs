//! 点检模板草稿：Excel 导入与在线修改先成草稿、核对后才发布新版本，删项护栏的三种处置（主系统，内网）。
//!
//! 在双端架构里的位置：模板只在主系统维护。本模块管「模板怎么改」——#10 第 6 条：Excel 上传只生成草稿
//! （template_drafts），管理员在核对编辑页（web/pages_template_drafts.rs）逐项核对、边看手机预览边改，确认后才
//! 发布成新版本（template_versions，版本快照格式与 templates_store 一致）；发布即生效，配置包由后台按内容变化
//! 自动重发采集端。种子（lib.rs::seed）仍走 templates_store::publish_version 直接发布，不经草稿。
//!
//! 口径：
//!   - 稳定编号（#10 第 1 条）：同一模板内同名项沿用原编号；核对页改名的项带着原编号走，改名不算删项；
//!     新版本里没有的项从快照里消失（template_items 里的编号保留，日后同名恢复时沿用）；
//!   - 并发（#10 第 1 条）：草稿记下起草时的现行版本号；发布时现行版本已不是它（别人在核对期间发布过）就拒绝，
//!     请放弃本草稿、按现行版本重新起草；
//!   - 必填默认（#10 待裁定项裁定第 4 条）：Excel 无「必填」列一律不必填，数值项同样不默认必填，由管理员在核对页逐项勾定；
//!     打勾项的正常/异常开关本身就必选，「必填」只对数值/文字项有意义，打勾项一律存为不必填；
//!   - 删项护栏（#10 第 4 条）：要删的项上有未关闭异常事件时拒绝发布并逐条列出；三种处置（#10 裁定第 3 条）：
//!     ①设备部门/事业部设备员在「异常事件」页确认恢复；②管理员迁移到本草稿保留的项（pg::migrate_event）；
//!     ③管理员「因删项行政关闭」（pg::close_for_item_removal）。
//!
//! 读写库的实现在 `pg.rs`。本文件留不碰库的校验（normalize_items）、编号对位（plan_item_ids）、变更摘要（change_summary）
//! 与留痕文字。

use crate::templates_store::ItemDef;
use ei_core::item_rules::{FillKind, NormalRange, range_text};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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

/// 一张草稿最多多少行（防止表单被灌入超大行数）。超过的导入、保存都拒绝并说明，不能只取前 200 行：少掉的行一发布就成了删项。
pub const DRAFT_MAX_ITEMS: usize = 200;

/// 行数超过上限时给人看的说明。
pub fn too_many_items(count: usize) -> Option<String> {
    (count > DRAFT_MAX_ITEMS).then(|| format!("点检项有 {count} 行，一个模板最多 {DRAFT_MAX_ITEMS} 行，请拆成几个模板"))
}
/// 点检项文字字段的长度上限（核对页输入框同口径；防止一次粘贴把整段说明塞进点检项）。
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
/// 迁移/行政关闭原因的长度上限（200 字）。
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
        // 打勾项的正常/异常开关本身就必选，「必填」只对要填值的数值/文字项有意义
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
    /// 最近一次保存时刻；核对页带着它提交，据此认出「打开页面之后别人又存过」
    pub updated_at: String,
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

/// 两版点检项的差异（按编号对位），各条用「；」连接。before 为 None 表示首版。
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

/// 迁移留痕的说明文字。
fn migration_detail(event: &OpenEvent, target_name: &str, successor_id: i64, draft_id: i64, reason: &str) -> String {
    format!(
        "设备 {}「{}」{} 起的异常事件迁移至「{target_name}」（接续事件 #{successor_id}，草稿 #{draft_id}）：{reason}",
        event.device_id,
        event.item_name,
        event.opened_at.chars().take(16).collect::<String>().replace('T', " "),
    )
}

/// 因删项行政关闭的留痕/通知文字。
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

/// 通知种类：异常事件因删项被行政关闭。
pub const NOTICE_ITEM_REMOVAL_CLOSE: &str = "异常事件因删项行政关闭";

/// 现行实现（PostgreSQL，#43）。
pub mod pg;
