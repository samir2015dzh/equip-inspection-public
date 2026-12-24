//! 应用账号授权（工单 #41 第 4 条）：迁移账号建表、是库与表的主人；应用账号只读写数据。
//!
//! 应用账号拿不到的：建表改表（不是主人、库与 schema 上没有 CREATE）、关触发器或删触发器（只有表主人能做）、
//! 改删只追加留痕表（不授 UPDATE/DELETE，或只授允许补写的那几列的 UPDATE）。
//! 留痕表的触发器对所有账号生效（含表主人），授权是第二道。每次迁移后由迁移账号重跑一遍（幂等：先全收回再按清单授）。

use anyhow::Context;

/// 整行只追加：只授 SELECT、INSERT。
pub const APPEND_ONLY: &[&str] = &[
    "audit_log",
    "device_restorations",
    "export_audit",
    "record_corrections",
    "flag_reviews",
    "exemption_batches",
    "exemption_terminations",
    "item_event_migrations",
    "monthly_package_files",
    "post_close_revisions",
    "trial_purges",
    "device_transfers",
    "device_import_row_results",
    "shift_hour_entries",
];

/// 只许补写指定列：授 SELECT、INSERT 与这几列的 UPDATE（补写一次的口径由触发器管），不授 DELETE。
pub const FILL_ONCE: &[(&str, &[&str])] = &[
    ("qr_token_history", &["revoked_at", "revoked_by", "revoke_kind", "revoke_reason", "replaced_by_id"]),
    ("record_queries", &["resolved_by", "resolved_at", "resolution"]),
    ("post_close_adjustments", &["package_version"]),
];

/// 不许改：授 SELECT、INSERT、DELETE（上传耗时样本与已归档的 API 调用明细入库后不改，按保留期清理；api_access_log 另由触发器只对归档清理事务放行 DELETE，#29②）。
pub const NO_UPDATE: &[&str] = &["upload_metrics", "api_access_log"];

/// 不许删：授 SELECT、INSERT、UPDATE（设备档案只停用不删除；保养与精度检测计划只撤回不删除，#38）。
pub const NO_DELETE: &[&str] = &["devices", "maintenance_plans"];

/// 只读：只授 SELECT（搬数据登记由迁移账号写，应用账号启动时只读它判断能不能开门，#45；
/// 到期清理登记由迁移账号的清理程序写，管理端页面、报表与只读 API 只读它给「已过保留期清理」提示，#36；
/// 基础备份流水由库服务器上的脚本用超级账号写，#66）。
pub const READ_ONLY: &[&str] = &["base_backup_runs", "data_moves", "retention_purges", "retention_purge_devices", "retention_trail_purges"];

/// 监控账号唯一看得到的本系统表：基础备份流水（#66 ②，巡检要查它）。授给系统自带的 pg_monitor 角色，监控账号（bootstrap.sql 建的
/// equip_monitor）是它的成员；这张表里只有时刻、成败与说明，没有业务数据。
const MONITOR_GRANT: &str = "GRANT SELECT ON base_backup_runs TO pg_monitor;";

/// 账号名只许小写字母、数字、下划线（拼进授权语句，防注入）。
fn checked_role(role: &str) -> anyhow::Result<&str> {
    let valid = !role.is_empty()
        && role.len() <= 63
        && role.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && role.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    anyhow::ensure!(valid, "应用账号名「{role}」只能用小写字母、数字、下划线，且不以数字开头");
    Ok(role)
}

/// 按清单给应用账号授权（迁移账号执行，幂等）。可在调用方事务里调（整库恢复 #44 与装数同一事务提交）。
pub fn grant_app(client: &mut impl postgres::GenericClient, app_role: &str) -> anyhow::Result<()> {
    let role = checked_role(app_role)?;
    let mut sql = format!(
        "REVOKE CREATE ON SCHEMA public FROM PUBLIC;
         GRANT USAGE ON SCHEMA public, fingerprints TO {role};
         REVOKE ALL ON ALL TABLES IN SCHEMA public, fingerprints FROM {role};
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public, fingerprints TO {role};
         GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public, fingerprints TO {role};
         REVOKE INSERT, UPDATE, DELETE ON schema_migrations FROM {role};"
    );
    for table in APPEND_ONLY {
        sql.push_str(&format!("REVOKE UPDATE, DELETE ON {table} FROM {role};"));
    }
    for (table, columns) in FILL_ONCE {
        sql.push_str(&format!("REVOKE UPDATE, DELETE ON {table} FROM {role}; GRANT UPDATE ({}) ON {table} TO {role};", columns.join(", ")));
    }
    for table in NO_UPDATE {
        sql.push_str(&format!("REVOKE UPDATE ON {table} FROM {role};"));
    }
    for table in NO_DELETE {
        sql.push_str(&format!("REVOKE DELETE ON {table} FROM {role};"));
    }
    for table in READ_ONLY {
        sql.push_str(&format!("REVOKE INSERT, UPDATE, DELETE ON {table} FROM {role};"));
    }
    sql.push_str(MONITOR_GRANT);
    let mut transaction = client.transaction()?;
    transaction.batch_execute(&sql).with_context(|| format!("给应用账号 {role} 授权"))?;
    transaction.commit()?;
    Ok(())
}
