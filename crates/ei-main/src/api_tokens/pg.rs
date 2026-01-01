//! 对外只读 API 令牌与调用审计的 PostgreSQL 版（工单 #43；迁移期间与 SQLite 版 `api_tokens.rs` 并存）。
//!
//! 口径同 SQLite 版：签发校验与生成共用 `super::IssuePlan`，状态判断共用 `ApiToken::status`，限流器、照片签名不碰库不用改。
//! 并发：吊销是条件更新（`revoked_at IS NULL`），两人同时吊销同一个令牌只有一个成功、只留痕一条；
//! 验证令牌、写调用审计不加任何行锁（审计只追加，id 由序列发，多个请求线程同时写互不等待）。

use super::{AUDIT_NOTE_MAX_CHARS, AUDIT_PATH_MAX_CHARS, AUDIT_QUERY_MAX_CHARS, ApiToken, CallRecord, IssuePlan, TOKEN_COLUMNS, TokenRejected, token_digest};
use crate::store::now_text;
use crate::store::pg::audit;
use postgres::{GenericClient, Row, Transaction};

fn token_from_row(row: &Row) -> Result<ApiToken, postgres::Error> {
    let divisions: String = row.try_get(3)?;
    let sets: String = row.try_get(4)?;
    Ok(ApiToken {
        id: row.try_get(0)?,
        name: row.try_get(1)?,
        token_hint: row.try_get(2)?,
        divisions: serde_json::from_str(&divisions).unwrap_or(Some(Vec::new())),
        endpoint_sets: serde_json::from_str(&sets).unwrap_or_default(),
        created_by: row.try_get(5)?,
        created_at: row.try_get(6)?,
        expires_at: row.try_get(7)?,
        revoked_by: row.try_get(8)?,
        revoked_at: row.try_get(9)?,
        revoke_reason: row.try_get(10)?,
    })
}

/// 全部令牌（未吊销的在前，新的在前）。
pub fn list_tokens(db: &mut impl GenericClient) -> Result<Vec<ApiToken>, postgres::Error> {
    db.query(&format!("SELECT {TOKEN_COLUMNS} FROM api_tokens ORDER BY revoked_at IS NOT NULL, id DESC"), &[])?.iter().map(token_from_row).collect()
}

/// 签发一个令牌，返回（令牌编号, 明文）。规则同 SQLite 版 `issue_token`。
pub fn issue_token(
    tx: &mut Transaction<'_>,
    name: &str,
    divisions: Option<Vec<String>>,
    endpoint_sets: &[String],
    valid_days: i64,
    actor: &str,
) -> anyhow::Result<(i64, String)> {
    let plan = IssuePlan::new(name, divisions, endpoint_sets, valid_days)?;
    let id: i64 = tx
        .query_one(
            "INSERT INTO api_tokens(name, token_hash, token_hint, divisions_json, endpoint_sets_json, created_by, created_at, expires_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[&plan.name, &token_digest(&plan.plain), &plan.hint(), &plan.divisions_json()?, &plan.sets_json()?, &actor, &now_text(), &plan.expires_at],
        )?
        .try_get(0)?;
    audit(tx, actor, "签发 API 令牌", &plan.audit_detail(id, valid_days))?;
    Ok((id, plan.plain))
}

/// 吊销一个令牌（条件更新：已吊销的不重复处理、不重复留痕）。返回是否吊销了。
pub fn revoke_token(tx: &mut Transaction<'_>, token_id: i64, actor: &str, reason: &str) -> anyhow::Result<bool> {
    let changed = tx.execute(
        "UPDATE api_tokens SET revoked_by=$1, revoked_at=$2, revoke_reason=$3 WHERE id=$4 AND revoked_at IS NULL",
        &[&actor, &now_text(), &reason, &token_id],
    )?;
    if changed > 0 {
        audit(tx, actor, "吊销 API 令牌", &format!("#{token_id}：{reason}"))?;
    }
    Ok(changed > 0)
}

/// 应急：吊销全部未吊销的令牌。返回吊销个数。
pub fn revoke_all_tokens(tx: &mut Transaction<'_>, actor: &str, reason: &str) -> anyhow::Result<usize> {
    let changed = tx.execute("UPDATE api_tokens SET revoked_by=$1, revoked_at=$2, revoke_reason=$3 WHERE revoked_at IS NULL", &[&actor, &now_text(), &reason])?;
    audit(tx, actor, "吊销全部 API 令牌", &format!("共 {changed} 个：{reason}"))?;
    Ok(changed as usize)
}

/// 按明文找令牌并确认可用；每次调用都查库，吊销立即生效。
pub fn verify_token(db: &mut impl GenericClient, plain: &str) -> Result<Result<ApiToken, TokenRejected>, postgres::Error> {
    if plain.is_empty() {
        return Ok(Err(("token_missing", "未带 API 令牌：请在请求头写 Authorization: Bearer <令牌>")));
    }
    let Some(row) = db.query_opt(&format!("SELECT {TOKEN_COLUMNS} FROM api_tokens WHERE token_hash=$1"), &[&token_digest(plain)])? else {
        return Ok(Err(("token_invalid", "API 令牌无效")));
    };
    let token = token_from_row(&row)?;
    Ok(match token.status() {
        "已吊销" => Err(("token_revoked", "API 令牌已吊销")),
        "已过期" => Err(("token_expired", "API 令牌已过期，请联系管理员重新签发")),
        _ => Ok(token),
    })
}

/// 按编号取令牌并确认仍可用（照片签名链接打开时复查用），不可用返回 None。
pub fn find_usable_token(db: &mut impl GenericClient, token_id: i64) -> Result<Option<ApiToken>, postgres::Error> {
    Ok(db
        .query_opt(&format!("SELECT {TOKEN_COLUMNS} FROM api_tokens WHERE id=$1"), &[&token_id])?
        .map(|row| token_from_row(&row))
        .transpose()?
        .filter(|t| t.status() == "有效"))
}

/// 已鉴权 API 调用明细默认保留天数（#29② 项目方 2026-12-14 裁定：180 天后按批归档 JSONL.gz 再清）。
pub const DEFAULT_API_ACCESS_RETENTION_DAYS: i64 = 180;
/// 未鉴权/无效令牌聚合表默认保留天数（#29② 项目方 2026-12-14 裁定：30 天轮换清理）。
pub const DEFAULT_API_REJECTED_RETENTION_DAYS: i64 = 30;
/// 每轮归档清理单批最大行数（短写事务 <200ms，不堵在线请求）。
pub const DEFAULT_ARCHIVE_BATCH_SIZE: i64 = 500;
/// 归档文件存放子目录（位于 MainConfig::data_dir 下）。
pub const API_ARCHIVE_SUBDIR: &str = "archives/api_access_log";

/// 读取已鉴权调用明细保留天数（环境变量 API_ACCESS_LOG_RETENTION_DAYS，默认 180）。
pub fn api_access_retention_days() -> i64 {
    std::env::var("API_ACCESS_LOG_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(DEFAULT_API_ACCESS_RETENTION_DAYS)
}

/// 读取未鉴权拒收聚合表保留天数（环境变量 API_REJECTED_AGG_RETENTION_DAYS，默认 30）。
pub fn api_rejected_retention_days() -> i64 {
    std::env::var("API_REJECTED_AGG_RETENTION_DAYS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(DEFAULT_API_REJECTED_RETENTION_DAYS)
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// 写一行 API 调用审计（#29②）：
/// - 已鉴权调用（token 为 Some）：记入 `api_access_log` 明细（180 天后归档再清）；
/// - 未鉴权/无效令牌/无效签名链接调用（token 为 None）：按 IP×分钟×状态码×错误码聚合进可轮换表 `api_rejected_agg`（保留 30 天），
///   防止未鉴权扫描把只追加审计表无限撑爆。
pub fn record_call(tx: &mut Transaction<'_>, call: &CallRecord<'_>) -> Result<(), postgres::Error> {
    let now = chrono::Utc::now();
    let ts = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    if let Some(token) = call.token {
        tx.execute(
            "INSERT INTO api_access_log(ts, token_id, token_name, remote_addr, method, path, query, status, result_count, duration_ms, note) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)",
            &[
                &ts,
                &Some(token.id),
                &Some(token.name.clone()),
                &call.remote_addr,
                &call.method,
                &clip(call.path, AUDIT_PATH_MAX_CHARS),
                &clip(call.query, AUDIT_QUERY_MAX_CHARS),
                &i64::from(call.status),
                &call.result_count,
                &call.duration_ms,
                &clip(call.note, AUDIT_NOTE_MAX_CHARS),
            ],
        )?;
    } else {
        let bucket_minute = now.format("%Y-%m-%dT%H:%MZ").to_string();
        let error_code = clip(call.note, AUDIT_NOTE_MAX_CHARS);
        let last_path = clip(call.path, AUDIT_PATH_MAX_CHARS);
        tx.execute(
            "INSERT INTO api_rejected_agg(bucket_minute, remote_addr, status, error_code, hits, last_path, last_seen_at) \
             VALUES ($1,$2,$3,$4,1,$5,$6) \
             ON CONFLICT (bucket_minute, remote_addr, status, error_code) \
             DO UPDATE SET hits = api_rejected_agg.hits + 1, last_path = EXCLUDED.last_path, last_seen_at = EXCLUDED.last_seen_at",
            &[&bucket_minute, &call.remote_addr, &i64::from(call.status), &error_code, &last_path, &ts],
        )?;
    }
    Ok(())
}

/// 最近的调用审计（管理员页面看最近 100 条）；字段与 SQLite 版逐个相同。
pub fn recent_calls(db: &mut impl GenericClient, limit: i64) -> Result<Vec<serde_json::Value>, postgres::Error> {
    db.query(
        "SELECT ts, token_id, COALESCE(token_name,''), COALESCE(remote_addr,''), method, path, query, status, result_count, duration_ms, note \
         FROM api_access_log ORDER BY id DESC LIMIT $1",
        &[&limit],
    )?
    .iter()
    .map(|r| {
        Ok(serde_json::json!({
            "ts": r.try_get::<_, String>(0)?, "token_id": r.try_get::<_, Option<i64>>(1)?, "token_name": r.try_get::<_, String>(2)?,
            "remote_addr": r.try_get::<_, String>(3)?, "method": r.try_get::<_, String>(4)?, "path": r.try_get::<_, String>(5)?, "query": r.try_get::<_, String>(6)?,
            "status": r.try_get::<_, i64>(7)?, "result_count": r.try_get::<_, Option<i64>>(8)?, "duration_ms": r.try_get::<_, i64>(9)?, "note": r.try_get::<_, String>(10)?,
        }))
    })
    .collect()
}

/// 最近的未鉴权/无效令牌拒收聚合（#29②，按 IP×分钟聚合，保留 30 天），供管理端「API 令牌」页展示。
pub fn recent_rejected(db: &mut impl GenericClient, limit: i64) -> Result<Vec<serde_json::Value>, postgres::Error> {
    db.query(
        "SELECT bucket_minute, remote_addr, status, error_code, hits, last_path, last_seen_at \
         FROM api_rejected_agg ORDER BY bucket_minute COLLATE \"C\" DESC, last_seen_at COLLATE \"C\" DESC LIMIT $1",
        &[&limit],
    )?
    .iter()
    .map(|r| {
        Ok(serde_json::json!({
            "bucket_minute": r.try_get::<_, String>(0)?,
            "remote_addr": r.try_get::<_, String>(1)?,
            "status": r.try_get::<_, i64>(2)?,
            "error_code": r.try_get::<_, String>(3)?,
            "hits": r.try_get::<_, i64>(4)?,
            "last_path": r.try_get::<_, String>(5)?,
            "last_seen_at": r.try_get::<_, String>(6)?,
        }))
    })
    .collect()
}

/// 一轮 API 日志归档清理的产出摘要（#29②）。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ApiLogMaintenance {
    /// 本轮归档到 JSONL.gz 并从 api_access_log 清理的行数
    pub archived_rows: usize,
    /// 本轮从 api_rejected_agg 清理的过期聚合行数
    pub deleted_rejected_rows: usize,
    /// 本轮落盘的归档文件名（位于 `<data_dir>/archives/api_access_log/`）
    pub archive_files: Vec<String>,
}

/// 按保留期归档并清理 API 日志（#29②，严格遵循写事务规矩：文件 I/O 在事务外完成，短写事务内仅做按 ID 删行与留痕）：
///   1. 查出早于 `access_days` 天的最多 `batch_size` 条 `api_access_log` 明细；
///   2. 在事务外按月写出 `<YYYY-MM>-ids-<最小id>-<最大id>.jsonl.gz`（临时文件写完 sync_all → rename → sync_dir，崩溃幂等）；
///   3. 短写事务内开启 `SET LOCAL ei.api_log_archive_purge = 'on'` 放行触发器，按精确 ID 集合删除并记操作留痕；
///   4. 另开短写事务清理早于 `rejected_days` 天的 `api_rejected_agg` 聚合桶。
pub fn archive_and_purge_logs(
    config: &crate::MainConfig,
    client: &mut postgres::Client,
    now: &chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<ApiLogMaintenance> {
    archive_and_purge_logs_with(config, client, now, api_access_retention_days(), api_rejected_retention_days(), DEFAULT_ARCHIVE_BATCH_SIZE)
}

/// 可注入保留天数与批大小的归档清理入口（测试用）。
pub fn archive_and_purge_logs_with(
    config: &crate::MainConfig,
    client: &mut postgres::Client,
    now: &chrono::DateTime<chrono::Utc>,
    access_days: i64,
    rejected_days: i64,
    batch_size: i64,
) -> anyhow::Result<ApiLogMaintenance> {
    use anyhow::Context;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::collections::BTreeMap;
    use std::io::Write;

    let mut report = ApiLogMaintenance::default();
    let access_cutoff = (*now - chrono::Duration::days(access_days)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rejected_cutoff = (*now - chrono::Duration::days(rejected_days)).format("%Y-%m-%dT%H:%MZ").to_string();

    // ① 事务外读取本批到期明细
    let rows = client.query(
        "SELECT id, ts, token_id, token_name, remote_addr, method, path, query, status, result_count, duration_ms, note \
         FROM api_access_log WHERE ts COLLATE \"C\" < $1 ORDER BY ts COLLATE \"C\", id LIMIT $2",
        &[&access_cutoff, &batch_size],
    )?;

    if !rows.is_empty() {
        let mut by_month: BTreeMap<String, Vec<(i64, serde_json::Value)>> = BTreeMap::new();
        let mut ids: Vec<i64> = Vec::with_capacity(rows.len());
        for row in &rows {
            let id: i64 = row.try_get(0)?;
            let ts: String = row.try_get(1)?;
            let month = if ts.len() >= 7 { ts[..7].to_string() } else { "unknown".to_string() };
            let entry = serde_json::json!({
                "id": id,
                "ts": ts,
                "token_id": row.try_get::<_, Option<i64>>(2)?,
                "token_name": row.try_get::<_, Option<String>>(3)?,
                "remote_addr": row.try_get::<_, Option<String>>(4)?,
                "method": row.try_get::<_, String>(5)?,
                "path": row.try_get::<_, String>(6)?,
                "query": row.try_get::<_, String>(7)?,
                "status": row.try_get::<_, i64>(8)?,
                "result_count": row.try_get::<_, Option<i64>>(9)?,
                "duration_ms": row.try_get::<_, i64>(10)?,
                "note": row.try_get::<_, String>(11)?,
            });
            ids.push(id);
            by_month.entry(month).or_default().push((id, entry));
        }

        // ② 事务外原子写出 JSONL.gz 并 fsync + 目录 fsync
        let archive_dir = config.data_dir.join(API_ARCHIVE_SUBDIR);
        std::fs::create_dir_all(&archive_dir).with_context(|| format!("创建 API 日志归档目录 {}", archive_dir.display()))?;
        for (month, items) in &by_month {
            let min_id = items.iter().map(|(id, _)| *id).min().unwrap_or(0);
            let max_id = items.iter().map(|(id, _)| *id).max().unwrap_or(0);
            let filename = format!("{month}-ids-{min_id}-{max_id}.jsonl.gz");
            let target = archive_dir.join(&filename);
            let tmp = archive_dir.join(format!(".{filename}.{}.tmp", std::process::id()));
            {
                let file = std::fs::File::create(&tmp).with_context(|| format!("创建临时归档文件 {}", tmp.display()))?;
                let mut encoder = GzEncoder::new(file, Compression::default());
                for (_, item) in items {
                    serde_json::to_writer(&mut encoder, item)?;
                    encoder.write_all(b"\n")?;
                }
                let file = encoder.finish()?;
                file.sync_all()?;
            }
            std::fs::rename(&tmp, &target).with_context(|| format!("归档文件改名到位 {}", target.display()))?;
            ei_core::ferry_package::sync_dir(&archive_dir)?;
            report.archive_files.push(filename);
        }

        // ③ 短写事务内按精确 ID 删除已安全落盘归档的行，并记审计留痕
        let files_summary = report.archive_files.join("、");
        let deleted = crate::pg::write_tx(client, "归档清理 API 调用明细", |tx| {
            tx.execute("SET LOCAL ei.api_log_archive_purge = 'on'", &[])?;
            let removed = tx.execute("DELETE FROM api_access_log WHERE id = ANY($1)", &[&ids])? as usize;
            if removed > 0 {
                audit(
                    tx,
                    "系统",
                    "归档清理 API 调用日志",
                    &format!("已归档 {removed} 条早于 {access_days} 天的调用明细到 {files_summary} 并清理"),
                )?;
            }
            Ok(removed)
        })?;
        report.archived_rows = deleted;
    }

    // ④ 短写事务清理超期未鉴权拒收聚合桶（默认保留 30 天）
    let deleted_rejected = crate::pg::write_tx(client, "清理过期 API 拒收聚合", |tx| {
        Ok(tx.execute("DELETE FROM api_rejected_agg WHERE bucket_minute COLLATE \"C\" < $1", &[&rejected_cutoff])? as usize)
    })?;
    report.deleted_rejected_rows = deleted_rejected;

    Ok(report)
}

