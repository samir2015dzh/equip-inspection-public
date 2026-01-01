//! 导出与打印审计、只追加留痕（主系统，内网；#11 第 1 条，#20 三期「平台治理」块）。
//!
//! 在双端架构里的位置：主系统内部的留痕层。所有批量导出（月度矩阵、异常清单、点检月汇总包下载、导入错误表、
//! 纸电对账报告）与二维码批量打印都要经 `record_export` 记一笔：谁、何时、什么范围、多少条。
//! 「强制」怎么保证：导出类处理先调 `record_export`、写入成功后才把文件交出去——审计写不进去（库锁、磁盘满），
//! 文件也不给，宁可让用户重试，也不出现「导出了但没留痕」（与 Python main/audit_trail.py 同口径）。
//!
//! 只追加（#11 第 1 条）：操作留痕 audit_log、API 调用审计 api_access_log、停用恢复留痕 device_restorations、
//! 导出审计 export_audit、后台更正留痕 record_corrections 由库里的触发器直接拒绝 UPDATE/DELETE——任何角色（含管理员）
//! 在应用里都改不了、删不掉，不只是页面上不给按钮，哪段代码写错了也改不动。两张「一次性补写」的表用 WHEN 条件精确放行：
//!   - qr_token_history：发出时只写发放信息；作废时补写一次作废四列（revoked_*），作废重发时补写一次 replaced_by_id；
//!     补写过的不能再改，发放信息永远不能改，整行不能删（与 Python device_registry 的作废/重发流程一致）；
//!   - record_queries（「有疑问」标记）：跟进时补写一次 resolved_*，之后不能再改；疑问本身不能改、不能删。
//! 整库恢复（#7，按备份点整体替换数据库文件）不经过这些触发器，那是运维层面的「回到某个时间点」，不是改写历史。
//! 「操作留痕」页（web/pages_audit.rs）只读展示，不提供任何修改入口。

use crate::store::now_text;
use rusqlite::{Connection, params};

/// 导出种类（export_audit.kind），与 Python 版文案一致。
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

/// 留痕页每张表最多列出的条数（新的在前；与 Python 版 limit=300 同口径，更早的按筛选条件查）。
pub const AUDIT_PAGE_LIMIT: i64 = 300;

/// 触发器拒绝改删时的报错文字（页面与日志里看到的就是这句）。
pub const APPEND_ONLY_MESSAGE: &str = "只追加留痕表，不许改删";

/// 本块的库迁移（第 4 版，见 schema::main_migrations）；只追加，发布后不改写。
pub const SCHEMA: &str = "
CREATE TABLE export_audit(                   -- 导出与打印审计（#11 第 1 条，只追加）
    id INTEGER PRIMARY KEY,
    ts TEXT NOT NULL, actor TEXT NOT NULL,
    kind TEXT NOT NULL,                     -- 导出种类（见 EXPORT_*）
    scope TEXT NOT NULL,                    -- 数据范围说明（账号范围 + 筛选条件，最长 500 字）
    row_count INTEGER NOT NULL, unit TEXT NOT NULL,  -- 条数与单位（条/台/张/行）
    filename TEXT
);
CREATE TABLE record_corrections(             -- 后台更正 / 期后修订留痕（业务规格 第 5 条，#4 第 2 条②⑥；只追加）
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL,         -- 更正生成的新版本
    previous_submission_id INTEGER NOT NULL,-- 被更正的版本（更正时的当前版）
    device_id INTEGER NOT NULL, biz_date TEXT NOT NULL, shift_key TEXT NOT NULL,
    kind TEXT NOT NULL,                     -- 后台更正 / 期后修订
    corrector TEXT NOT NULL, reason TEXT NOT NULL, corrected_at TEXT NOT NULL,
    changes TEXT NOT NULL                   -- 逐项「点检项：原值 → 新值」，换行分隔
);
CREATE INDEX idx_record_corrections_shift ON record_corrections(device_id, biz_date, shift_key);
CREATE TABLE record_queries(                 -- 「有疑问」标记（#4 第 2 条③，不阻塞统计；疑问只增不删，跟进结论只补写一次）
    id INTEGER PRIMARY KEY,
    submission_id INTEGER NOT NULL, device_id INTEGER NOT NULL,
    note TEXT NOT NULL, raised_by TEXT NOT NULL, raised_at TEXT NOT NULL,
    resolved_by TEXT, resolved_at TEXT, resolution TEXT   -- 为空 = 未跟进
);
CREATE INDEX idx_record_queries_submission ON record_queries(submission_id);

-- 只追加触发器（#11 第 1 条）：整表禁止改删
CREATE TRIGGER audit_log_append_only_update BEFORE UPDATE ON audit_log
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER audit_log_append_only_delete BEFORE DELETE ON audit_log
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER api_access_log_append_only_update BEFORE UPDATE ON api_access_log
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER api_access_log_append_only_delete BEFORE DELETE ON api_access_log
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER device_restorations_append_only_update BEFORE UPDATE ON device_restorations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER device_restorations_append_only_delete BEFORE DELETE ON device_restorations
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER export_audit_append_only_update BEFORE UPDATE ON export_audit
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER export_audit_append_only_delete BEFORE DELETE ON export_audit
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER record_corrections_append_only_update BEFORE UPDATE ON record_corrections
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER record_corrections_append_only_delete BEFORE DELETE ON record_corrections
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;

-- 二维码令牌留痕（#6 第 1 条）：整行不能删；发放信息不能改；作废四列只许由空补写一次；新旧对应只许由空补写一次
CREATE TRIGGER qr_token_history_append_only_delete BEFORE DELETE ON qr_token_history
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER qr_token_history_append_only_update BEFORE UPDATE ON qr_token_history
WHEN NOT (
    NEW.id IS OLD.id AND NEW.device_id IS OLD.device_id AND NEW.token_hash IS OLD.token_hash
    AND NEW.token_hint IS OLD.token_hint AND NEW.issued_at IS OLD.issued_at AND NEW.issued_by IS OLD.issued_by
    AND NEW.issue_note IS OLD.issue_note
    AND (
        (NEW.revoked_at IS OLD.revoked_at AND NEW.revoked_by IS OLD.revoked_by
         AND NEW.revoke_kind IS OLD.revoke_kind AND NEW.revoke_reason IS OLD.revoke_reason)
        OR (OLD.revoked_at IS NULL AND OLD.revoked_by IS NULL AND OLD.revoke_kind IS NULL AND OLD.revoke_reason IS NULL
            AND NEW.revoked_at IS NOT NULL)
    )
    AND (NEW.replaced_by_id IS OLD.replaced_by_id OR OLD.replaced_by_id IS NULL)
)
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;

-- 「有疑问」标记：整行不能删；疑问本身不能改；跟进结论只许由空补写一次
CREATE TRIGGER record_queries_append_only_delete BEFORE DELETE ON record_queries
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
CREATE TRIGGER record_queries_append_only_update BEFORE UPDATE ON record_queries
WHEN NOT (
    NEW.id IS OLD.id AND NEW.submission_id IS OLD.submission_id AND NEW.device_id IS OLD.device_id
    AND NEW.note IS OLD.note AND NEW.raised_by IS OLD.raised_by AND NEW.raised_at IS OLD.raised_at
    AND OLD.resolved_at IS NULL AND OLD.resolved_by IS NULL AND OLD.resolution IS NULL
    AND NEW.resolved_at IS NOT NULL
)
BEGIN SELECT RAISE(ABORT, '只追加留痕表，不许改删'); END;
";

/// 记一笔导出/打印审计。调用方在同一连接上写入成功后才交出文件（见模块说明）；返回审计行 id。
pub fn record_export(
    connection: &Connection,
    actor: &str,
    kind: &str,
    scope: &str,
    row_count: i64,
    unit: &str,
    filename: Option<&str>,
) -> rusqlite::Result<i64> {
    let scope: String = scope.chars().take(SCOPE_TEXT_MAX_CHARS).collect();
    connection.execute(
        "INSERT INTO export_audit(ts, actor, kind, scope, row_count, unit, filename) VALUES (?,?,?,?,?,?,?)",
        params![now_text(), actor, kind, scope, row_count, unit, filename],
    )?;
    Ok(connection.last_insert_rowid())
}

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

/// 导出审计（新的在前），可按种类、操作人筛选；最多 limit 条。
pub fn export_rows(connection: &Connection, kind: Option<&str>, actor: Option<&str>, limit: i64) -> rusqlite::Result<Vec<ExportRow>> {
    let mut statement = connection.prepare(
        "SELECT id, ts, actor, kind, scope, row_count, unit, filename FROM export_audit \
         WHERE (?1 IS NULL OR kind=?1) AND (?2 IS NULL OR actor=?2) ORDER BY id DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![kind, actor, limit], |row| {
        Ok(ExportRow {
            id: row.get(0)?,
            ts: row.get(1)?,
            actor: row.get(2)?,
            kind: row.get(3)?,
            scope: row.get(4)?,
            row_count: row.get(5)?,
            unit: row.get(6)?,
            filename: row.get(7)?,
        })
    })?;
    rows.collect()
}

/// 操作留痕（新的在前），可按动作/详情关键字、操作人筛选；最多 limit 条。
pub fn audit_rows(connection: &Connection, keyword: Option<&str>, actor: Option<&str>, limit: i64) -> rusqlite::Result<Vec<AuditRow>> {
    let pattern = keyword.map(like_pattern);
    let mut statement = connection.prepare(
        "SELECT id, ts, actor, action, detail FROM audit_log \
         WHERE (?1 IS NULL OR action LIKE ?1 ESCAPE '\\' OR detail LIKE ?1 ESCAPE '\\') AND (?2 IS NULL OR actor=?2) \
         ORDER BY id DESC LIMIT ?3",
    )?;
    let rows = statement.query_map(params![pattern, actor, limit], |row| {
        Ok(AuditRow { id: row.get(0)?, ts: row.get(1)?, actor: row.get(2)?, action: row.get(3)?, detail: row.get(4)? })
    })?;
    rows.collect()
}

/// PostgreSQL 版（#43；迁移期间与本文件并存）。
pub mod pg;
