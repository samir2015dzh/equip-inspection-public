//! 导出与打印审计、只追加留痕（主系统，内网；#11 第 1 条，#20 三期「平台治理」块）。
//!
//! 在双端架构里的位置：主系统内部的留痕层。所有批量导出（月度矩阵、异常清单、点检月汇总包下载、导入错误表、
//! 纸电对账报告）与二维码批量打印都要经 `record_export` 记一笔：谁、何时、什么范围、多少条。
//! 「强制」怎么保证：导出类处理先调 `record_export`、写入成功后才把文件交出去——审计写不进去（库锁、磁盘满），
//! 文件也不给，宁可让用户重试，也不出现「导出了但没留痕」。
//!
//! 只追加（#11 第 1 条）：操作留痕 audit_log、API 调用审计 api_access_log、停用恢复留痕 device_restorations、
//! 导出审计 export_audit、后台更正留痕 record_corrections 由库里的触发器直接拒绝 UPDATE/DELETE——任何角色（含管理员）
//! 在应用里都改不了、删不掉，不只是页面上不给按钮，哪段代码写错了也改不动。两张「一次性补写」的表用 WHEN 条件精确放行：
//!   - qr_token_history：发出时只写发放信息；作废时补写一次作废四列（revoked_*），作废重发时补写一次 replaced_by_id；
//!     补写过的不能再改，发放信息永远不能改，整行不能删；
//!   - record_queries（「有疑问」标记）：跟进时补写一次 resolved_*，之后不能再改；疑问本身不能改、不能删。
//! 整库恢复（#7，按备份点整体替换数据库文件）不经过这些触发器，那是运维层面的「回到某个时间点」，不是改写历史。
//! 「操作留痕」页（web/pages_audit.rs）只读展示，不提供任何修改入口。


/// 导出种类（export_audit.kind），文案即页面与库里的写法。
pub const EXPORT_MATRIX: &str = "月度矩阵导出";
pub const EXPORT_ABNORMAL: &str = "异常清单导出";
pub const EXPORT_MONTHLY_PACKAGE: &str = "点检月汇总包下载";
pub const EXPORT_LABELS: &str = "二维码标签打印";
pub const EXPORT_IMPORT_ERRORS: &str = "导入错误表下载";
pub const EXPORT_PILOT_REPORT: &str = "纸电对账报告导出";
pub const EXPORT_UPLOAD_TIMINGS: &str = "上传耗时明细导出";
pub const EXPORT_DEVICE_LIST: &str = "设备名单导出";
pub const EXPORT_LAST_TESTS_SHEET: &str = "上次精度检测时间填报表下载";
pub const EXPORT_PLAN_SHEET: &str = "月度预排计划表导出";
pub const EXPORT_CARE_STATS: &str = "一二级保养统计表导出";
pub const EXPORT_SPECIAL_CARE: &str = "专项维保设备明细导出";
pub const EXPORT_CHECK_FORM: &str = "点检表印刷版导出";
pub const EXPORT_YEAR_SUMMARY: &str = "年度点检汇总表导出";

/// 全部导出种类（留痕页的种类筛选下拉框按此列出；筛选值不在其中的按「全部」处理）。
pub const EXPORT_KINDS: [&str; 14] = [
    EXPORT_MATRIX,
    EXPORT_ABNORMAL,
    EXPORT_MONTHLY_PACKAGE,
    EXPORT_LABELS,
    EXPORT_IMPORT_ERRORS,
    EXPORT_PILOT_REPORT,
    EXPORT_UPLOAD_TIMINGS,
    EXPORT_DEVICE_LIST,
    EXPORT_LAST_TESTS_SHEET,
    EXPORT_PLAN_SHEET,
    EXPORT_CARE_STATS,
    EXPORT_SPECIAL_CARE,
    EXPORT_CHECK_FORM,
    EXPORT_YEAR_SUMMARY,
];

/// 范围说明最多保留的字数：够写「账号范围 + 筛选条件 + 前若干个设备编号」，审计页一个单元格看得完。
pub const SCOPE_TEXT_MAX_CHARS: usize = 500;

/// 留痕页每张表最多列出的条数（新的在前；更早的按筛选条件查）。
pub const AUDIT_PAGE_LIMIT: i64 = 300;

/// 导出审计一行（留痕页展示用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExportRow {
    pub id: i64,
    pub ts: String,
    pub actor: String,
    pub kind: String,
    pub scope: String,
    pub row_count: i64,
    pub unit: String,
    pub filename: Option<String>,
}

/// 操作留痕一行。
#[derive(Debug, Clone, serde::Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub ts: String,
    pub actor: String,
    pub action: String,
    pub detail: String,
}

/// LIKE 匹配用：把用户输入里的通配符转义（关键字按字面匹配）。
fn like_pattern(keyword: &str) -> String {
    format!("%{}%", keyword.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"))
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
