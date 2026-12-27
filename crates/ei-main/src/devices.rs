//! 设备档案：建档、二维码令牌（含作废重发留痕）、应检班次、设备状态区间、班组、模板绑定（主系统，内网）。
//!
//! 在双端架构里的位置：设备主数据只在内网维护（业务规格「设备主数据单独维护」），经配置包下发采集端。
//! 规则出处：
//!   - 应检班次按生效日生效、变更留痕、不追溯改写已出结论的统计（业务规格 第 9 条；Q1 当天生效）；新设备默认三班全检；
//!   - 闲置/封存/停运由设备员设定起止期，期间自动免检，改回在用即恢复点检，状态变更留痕（第 8 条①）；
//!   - 二维码只含随机令牌，可单独作废重发（「其他已讨论要点」；#6）：留痕表只存摘要，旧令牌永不复用，
//!     作废即刻在主系统生效（导入层拦截，见 ferry_import），采集端随配置包生效（旧标签扫码 410 明确提示）。

use ei_core::calendar::parse_moment;

/// 设备状态：在用。
pub const STATUS_IN_USE: &str = "在用";
/// 期间自动免检的三种长期状态（业务规格 第 8 条①）。
pub const EXEMPT_STATUSES: [&str; 3] = ["闲置", "封存", "停运"];

/// 设备档案行。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Device {
    /// 档案主键
    pub id: i64,
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 类别
    pub category: String,
    /// 绑定模板
    pub template_id: Option<i64>,
    /// 现行令牌
    pub qr_token: String,
    /// 建档时刻
    pub created_at: String,
    /// 报废时刻
    pub retired_at: Option<String>,
}

/// 设备表查询列（与 `device_from_row` 对应）。
pub const DEVICE_COLUMNS: &str = "id, code, name, division, team, category, template_id, qr_token, created_at, retired_at";

/// 新设备要归到的班组在这个事业部下还没建时，给操作人的话：班组只在班组页由人新建，建档不顺手建班组。
/// 手工新增设备与名单导入的「新增」行共用这一句（工单 #78④，项目方 2026-12-23 定），两处说法保持一致。
pub fn team_not_found_text(division: &str, team: &str) -> String {
    format!("{division} 下没有班组「{team}」，请先到班组页新建")
}

/// 新建设备所需字段。
pub struct NewDevice {
    /// 编号
    pub code: String,
    /// 名称
    pub name: String,
    /// 事业部
    pub division: String,
    /// 班组
    pub team: String,
    /// 类别
    pub category: String,
    /// 绑定模板
    pub template_id: Option<i64>,
    /// 应检班次键串；None = 三班全检
    pub shift_plan: Option<String>,
    /// 初始状态（None 或「在用」= 在用）
    pub status: Option<String>,
}

/// 令牌留痕行。
#[derive(Debug, Clone)]
pub struct TokenRecord {
    /// 发给哪份档案
    pub device_id: i64,
    /// 前 6 位
    pub token_hint: String,
    /// 作废时刻（为空 = 现行）
    pub revoked_at: Option<String>,
    /// reissued / retired
    pub revoke_kind: Option<String>,
}

/// 页面上显示的令牌前几位（#6：够核对新旧标签，不足以还原令牌）。
pub const TOKEN_HINT_LENGTH: usize = 6;
/// 作废原因四选一（#6 第 1 条列举的情形，强制选择）；选「其他」须写明说明。
pub const REISSUE_REASONS: [&str; 4] = ["标签污损", "标签遗失", "设备转移", "其他"];
/// 作废说明输入框上限（页面 maxlength 取它）。与下面的总上限是一套口径：原因最长 4 字 +「：」= 5 字，
/// 150 + 5 = 155 < 200，正常从页面提交永远不会被截断；200 只兜住绕过页面直接发请求的超长内容。
pub const REISSUE_DETAIL_MAX_CHARS: usize = 150;
/// 作废原因拼好后入留痕的总上限（留痕页单元格能完整显示）。
pub const REISSUE_TEXT_MAX_CHARS: usize = 200;
/// 停用恢复原因上限（同上，留痕页一格显示得下）。
pub const RESTORE_REASON_MAX_CHARS: usize = 200;
/// 令牌作废种类：作废重发（设备照常在用，换新标签）。
pub const REVOKE_KIND_REISSUED: &str = "reissued";
/// 令牌作废种类：设备停用（报废），令牌随设备作废，不再发新标签。
pub const REVOKE_KIND_RETIRED: &str = "retired";
/// 停用（报废）状态：终态，期间按非在用免检（#4 第 8 条；只许停用、不许物理删除）。
pub const STATUS_RETIRED: &str = "报废";

/// 把页面选的原因与补充说明拼成留痕文字（#6 第 1 条：原因四选一强制；选「其他」须写说明）。
pub fn compose_reissue_reason(choice: &str, detail: &str) -> anyhow::Result<String> {
    let (choice, detail) = (choice.trim(), detail.trim());
    anyhow::ensure!(REISSUE_REASONS.contains(&choice), "请选择作废原因（标签污损 / 标签遗失 / 设备转移 / 其他）");
    anyhow::ensure!(choice != "其他" || !detail.is_empty(), "原因选「其他」时请写明具体情况");
    let text = if detail.is_empty() { choice.to_string() } else { format!("{choice}：{detail}") };
    Ok(text.chars().take(REISSUE_TEXT_MAX_CHARS).collect())
}

/// 令牌前 6 位。
pub fn hint_of(token: &str) -> String {
    token.chars().take(TOKEN_HINT_LENGTH).collect()
}

/// 建档时刻（判定引擎「建档之前就已结束的班次不算应检」用）。
pub fn created_at(device: &Device) -> ei_core::calendar::FactoryTime {
    parse_moment(&device.created_at).unwrap_or_else(|| parse_moment("1970-01-01T00:00:00+08:00").expect("合法时刻"))
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
