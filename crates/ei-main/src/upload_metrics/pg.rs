//! 上传耗时样本入库与取数的 PostgreSQL 版（工单 #42；迁移期间与 SQLite 版 `upload_metrics.rs` 并存，一次切换时并回）。
//!
//! 口径与 SQLite 版逐条一致：白名单与取值校验（`heartbeat_samples`）、导入流水说明的计数文字（`absorbed_text`）、窗口起点
//! （`window_start`）、分布统计与导出（`stats`、`percentile`、`export_workbook`，直接对本模块取出的 `MetricRow` 用）都是上一级的同一份代码。
//!
//! 并发口径：
//!   - 样本按采集端样本编号幂等：`INSERT … ON CONFLICT (sample_id) DO NOTHING`。同一批样本被两个导入同时收（摆渡重送、两个执行者）时，
//!     后到的那条插入会等先到的事务提交，再按「已存在」跳过，只记一次；
//!   - 一包里的样本一条语句插完（`unnest` 展开成多行），按样本编号字节序插入：两个事务插同一批重叠样本时拿唯一索引条目的顺序一致，
//!     不会互等成死锁环；万一撞上，写事务入口整段重跑，事务体里没有别的副作用；
//!   - 样本表不涉及设备点检账，不拿设备锁；时刻文本比较与排序一律 `COLLATE "C"`（与 SQLite 一致）。

use super::{HeartbeatSamples, MetricRow, absorbed_text, heartbeat_samples, not_array_text, window_start};
use crate::store::now_text;
use chrono::{DateTime, Utc};
use postgres::{GenericClient, Transaction};

/// 心跳包已按链路状态记妥后调用（同一导入写事务内）：收下包里捎带的上传耗时样本，返回在导入流水说明后补上计数的文字。
/// 口径同 SQLite 版：不合约定的只拒这一条；按样本编号去重，重复到达（含同一包里重复）计「重复」、不重复入库。
pub fn absorb_heartbeat(tx: &mut Transaction<'_>, payload: &serde_json::Value, summary: String) -> anyhow::Result<String> {
    let entries = match heartbeat_samples(payload) {
        HeartbeatSamples::Absent => return Ok(summary),
        HeartbeatSamples::NotArray => return Ok(not_array_text(summary)),
        HeartbeatSamples::Entries(entries) => entries,
    };
    let mut rejected = Vec::new();
    let mut samples = Vec::new();
    for checked in entries {
        match checked {
            Ok(sample) => samples.push(sample),
            Err(reason) => rejected.push(reason),
        }
    }
    let valid = samples.len();
    let added = if samples.is_empty() {
        0
    } else {
        samples.sort_by(|a, b| a.sample_id.cmp(&b.sample_id));
        let ids: Vec<&str> = samples.iter().map(|s| s.sample_id.as_str()).collect();
        let kinds: Vec<&str> = samples.iter().map(|s| s.kind.as_str()).collect();
        let started: Vec<&str> = samples.iter().map(|s| s.started_at.as_str()).collect();
        let receive: Vec<i64> = samples.iter().map(|s| s.receive_ms).collect();
        let bytes: Vec<i64> = samples.iter().map(|s| s.body_bytes).collect();
        let concurrent: Vec<i64> = samples.iter().map(|s| s.concurrent).collect();
        let outcomes: Vec<&str> = samples.iter().map(|s| s.outcome.as_str()).collect();
        tx.query(
            "INSERT INTO upload_metrics(sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome, imported_at) \
             SELECT u.sample_id, u.kind, u.started_at, u.receive_ms, u.body_bytes, u.concurrent, u.outcome, $8 \
             FROM unnest($1::text[], $2::text[], $3::text[], $4::bigint[], $5::bigint[], $6::bigint[], $7::text[]) \
                  WITH ORDINALITY AS u(sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome, n) \
             ORDER BY u.n ON CONFLICT (sample_id) DO NOTHING RETURNING sample_id",
            &[&ids, &kinds, &started, &receive, &bytes, &concurrent, &outcomes, &now_text()],
        )?
        .len()
    };
    Ok(absorbed_text(summary, added, valid - added, &rejected))
}

/// 窗口内的样本（开始时刻在 now − days 之后），按开始时刻从早到晚，口径同 SQLite 版。
pub fn rows_in_window(db: &mut impl GenericClient, days: i64, now: &DateTime<Utc>) -> anyhow::Result<Vec<MetricRow>> {
    db.query(
        "SELECT sample_id, kind, started_at, receive_ms, body_bytes, concurrent, outcome, imported_at FROM upload_metrics \
         WHERE started_at COLLATE \"C\" >= $1 ORDER BY started_at COLLATE \"C\", sample_id COLLATE \"C\"",
        &[&window_start(days, now)],
    )?
    .iter()
    .map(|row| {
        Ok(MetricRow {
            sample_id: row.try_get(0)?,
            kind: row.try_get(1)?,
            started_at: row.try_get(2)?,
            receive_ms: row.try_get(3)?,
            body_bytes: row.try_get(4)?,
            concurrent: row.try_get(5)?,
            outcome: row.try_get(6)?,
            imported_at: row.try_get(7)?,
        })
    })
    .collect()
}

#[cfg(test)]
mod tests;
