//! 导出与打印审计、操作留痕查询的 PostgreSQL 版（工单 #43）。
//!
//! 「强制留痕」口径不变：导出类处理先调 `record_export`，所在写事务提交成功后才把文件交出去（#11 第 1 条）。
//! 只追加由 PostgreSQL 版建表脚本里的触发器与应用账号权限保证（`pg/schema_v1.sql`，#41），这里只管写与查。
//! 关键字筛选：用 ILIKE，对英文字母不分大小写（切换前 SQLite 的 LIKE 就是这样，结果不变）；通配符照字面转义。

use super::{AuditRow, ExportRow, SCOPE_TEXT_MAX_CHARS, like_pattern};
use crate::store::now_text;
use postgres::{GenericClient, Transaction};

/// 记一笔导出/打印审计；返回审计行 id。调用方在本事务提交成功后才交出文件。
pub fn record_export(
    tx: &mut Transaction<'_>,
    actor: &str,
    kind: &str,
    scope: &str,
    row_count: i64,
    unit: &str,
    filename: Option<&str>,
) -> Result<i64, postgres::Error> {
    let scope: String = scope.chars().take(SCOPE_TEXT_MAX_CHARS).collect();
    tx.query_one(
        "INSERT INTO export_audit(ts, actor, kind, scope, row_count, unit, filename) VALUES ($1,$2,$3,$4,$5,$6,$7) RETURNING id",
        &[&now_text(), &actor, &kind, &scope, &row_count, &unit, &filename],
    )?
    .try_get(0)
}

/// 导出审计（新的在前），可按种类、操作人筛选；从第 offset 条起取 limit 条。
pub fn export_rows(db: &mut impl GenericClient, kind: Option<&str>, actor: Option<&str>, limit: i64, offset: i64) -> Result<Vec<ExportRow>, postgres::Error> {
    db.query(
        "SELECT id, ts, actor, kind, scope, row_count, unit, filename FROM export_audit \
         WHERE ($1::text IS NULL OR kind=$1) AND ($2::text IS NULL OR actor=$2) ORDER BY id DESC LIMIT $3 OFFSET $4",
        &[&kind, &actor, &limit, &offset],
    )?
    .iter()
    .map(|row| {
        Ok(ExportRow {
            id: row.try_get(0)?,
            ts: row.try_get(1)?,
            actor: row.try_get(2)?,
            kind: row.try_get(3)?,
            scope: row.try_get(4)?,
            row_count: row.try_get(5)?,
            unit: row.try_get(6)?,
            filename: row.try_get(7)?,
        })
    })
    .collect()
}

/// 符合筛选的导出审计条数。
pub fn export_total(db: &mut impl GenericClient, kind: Option<&str>, actor: Option<&str>) -> Result<i64, postgres::Error> {
    db.query_one("SELECT COUNT(*) FROM export_audit WHERE ($1::text IS NULL OR kind=$1) AND ($2::text IS NULL OR actor=$2)", &[&kind, &actor])?.try_get(0)
}

/// 符合筛选的操作留痕条数。
pub fn audit_total(db: &mut impl GenericClient, keyword: Option<&str>, actor: Option<&str>) -> Result<i64, postgres::Error> {
    db.query_one(
        "SELECT COUNT(*) FROM audit_log \
         WHERE ($1::text IS NULL OR action ILIKE $1 ESCAPE '\\' OR detail ILIKE $1 ESCAPE '\\') AND ($2::text IS NULL OR actor=$2)",
        &[&keyword.map(like_pattern), &actor],
    )?
    .try_get(0)
}

/// 操作留痕（新的在前），可按动作/详情关键字、操作人筛选；从第 offset 条起取 limit 条。
pub fn audit_rows(db: &mut impl GenericClient, keyword: Option<&str>, actor: Option<&str>, limit: i64, offset: i64) -> Result<Vec<AuditRow>, postgres::Error> {
    let pattern = keyword.map(like_pattern);
    db.query(
        "SELECT id, ts, actor, action, detail FROM audit_log \
         WHERE ($1::text IS NULL OR action ILIKE $1 ESCAPE '\\' OR detail ILIKE $1 ESCAPE '\\') AND ($2::text IS NULL OR actor=$2) \
         ORDER BY id DESC LIMIT $3 OFFSET $4",
        &[&pattern, &actor, &limit, &offset],
    )?
    .iter()
    .map(|row| Ok(AuditRow { id: row.try_get(0)?, ts: row.try_get(1)?, actor: row.try_get(2)?, action: row.try_get(3)?, detail: row.try_get(4)? }))
    .collect()
}
