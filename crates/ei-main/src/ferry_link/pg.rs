//! 摆渡链路心跳与断流保护的 PostgreSQL 版（工单 #42）：记心跳、水位线、链路状态。
//!
//! 口径与 SQLite 版（`crate::ferry_link`）逐条一致：心跳解析与检查、水位线只进不退、链路状态文字都用上一级的同一份代码，
//! 逐条记账与中断恢复调 `workbench::pg::log_heartbeat`。
//!
//! 并发口径：`ferry_link` 只有一行（全厂共用）。SQLite 单写者时「先读旧水位线、再写新水位线」天然不会交错；PostgreSQL 下两条心跳
//! 同时处理时，两边各读到同一个旧值、后提交的一方可能把水位线拉回去。所以记心跳先确保这一行存在、再 `SELECT … FOR UPDATE`
//! 锁住它，再比较、写入：同时到的心跳在这一行上排队，水位线只进不退照样成立。这个事务不锁设备、只碰链路相关的行，很短。
//! 读水位线、读链路状态只是普通查询，不被这把行锁挡住。

use super::{LinkStatus, advanced_watermark, health_alarms, heartbeat_summary, parse_heartbeat, status_of};
use crate::store::pg::{audit, notify};
use crate::store::{NOTICE_COLLECTOR_WEB_DOWN, now_text};
use ei_core::contract::CollectorHealth;
use ei_core::calendar::{FactoryTime, factory_now, parse_moment};
use postgres::{GenericClient, Transaction};

/// 处理一个心跳包：内容不合约定返回 Err（按拒收包处理）。在导入车道的写事务里调用（事务体重跑也只是重做这几条库操作）。
pub fn record_heartbeat(tx: &mut Transaction<'_>, payload: &serde_json::Value) -> anyhow::Result<String> {
    let (heartbeat, sent_at, watermark) = parse_heartbeat(payload)?;
    // 第一次心跳时这一行还不存在：先补上空行（同时插入的另一方等前一方提交后什么也不做），再锁住它
    tx.execute("INSERT INTO ferry_link(id) VALUES (1) ON CONFLICT (id) DO NOTHING", &[])?;
    let row = tx.query_one("SELECT watermark, collector_sent_at, web_down_since FROM ferry_link WHERE id=1 FOR UPDATE", &[])?;
    let (previous, last_sent, web_down_since): (Option<String>, Option<String>, Option<String>) = (row.get(0), row.get(1), row.get(2));
    let watermark_text = advanced_watermark(previous, &watermark, &heartbeat.watermark);
    tx.execute(
        "UPDATE ferry_link SET last_heartbeat_at=$1, collector_sent_at=$2, watermark=$3, unpacked_records=$4 WHERE id=1",
        &[&now_text(), &heartbeat.sent_at, &watermark_text, &heartbeat.unpacked_records],
    )?;
    // 采集端自检（工单 #65）：乱序晚到的旧心跳不改自检结果
    if last_sent.as_deref().and_then(parse_moment).is_none_or(|last| last <= sent_at) {
        record_health(tx, heartbeat.health.as_ref(), web_down_since.as_deref(), &heartbeat.sent_at)?;
    }
    // 三期：心跳逐条记账、中断恢复记账（见 workbench.rs「摆渡链路告警」）
    crate::workbench::pg::log_heartbeat(tx, &sent_at, heartbeat.unpacked_records, &watermark_text, &factory_now())?;
    Ok(heartbeat_summary(&sent_at, heartbeat.unpacked_records))
}

/// 记下心跳捎来的自检结果；网页由好变坏时发一次通知并留痕，由坏变好时留痕。已在链路状态行的锁下。
fn record_health(tx: &mut Transaction<'_>, health: Option<&CollectorHealth>, down_since: Option<&str>, sent_at: &str) -> anyhow::Result<()> {
    // 没检查（None）时不知道好坏：保留原来的开始时刻，不当成恢复
    let web = health.and_then(|health| health.web_problem.as_deref());
    let since = match web {
        None => down_since,
        Some("") => None,
        Some(_) => Some(down_since.unwrap_or(sent_at)),
    };
    let text = health.map(serde_json::to_string).transpose()?;
    tx.execute("UPDATE ferry_link SET health_json=$1, web_down_since=$2 WHERE id=1", &[&text, &since])?;
    match (down_since, since) {
        (None, Some(since)) => {
            let detail = format!("采集端自检：网页打不开（{}）。操作者扫码填不了表，请到外网机上处理", web.unwrap_or_default());
            notify(tx, NOTICE_COLLECTOR_WEB_DOWN, "采集端网页打不开", &detail, None, None, Some(&format!("collector-web-down:{since}")))?;
            audit(tx, "系统", "采集端网页打不开", &detail)
        }
        (Some(since), None) => audit(tx, "系统", "采集端网页恢复", &format!("自 {since} 起打不开，{sent_at} 恢复")),
        _ => Ok(()),
    }
}

/// 摆渡水位线；从没收到过心跳返回 None。
pub fn watermark(db: &mut impl GenericClient) -> anyhow::Result<Option<FactoryTime>> {
    let text: Option<String> = db.query_opt("SELECT watermark FROM ferry_link WHERE id=1", &[])?.and_then(|row| row.get(0));
    Ok(text.as_deref().and_then(parse_moment))
}

/// 包到达时刻的余量：两端时钟会差一点，包里最晚一条的收到时刻可能略晚于主系统记的到达时刻。
const ARRIVAL_MARGIN_MINUTES: i64 = 10;

/// 已到主系统、还没导入成（待处理、处理中、失败待重试）的记录包各自盖住的时间段：（包内最早收到时刻, 到达时刻），首尾相接的已合并
/// （工单 #64，用法见 `ShiftLedger::maybe_in_ferry`）。最早收到时刻取自文件名，包读不出来也知道；到达时刻取登记导入任务的时刻。
/// 只读，走 `idx_task_queue_pick`。
pub fn waiting_packages(db: &mut impl GenericClient) -> anyhow::Result<Vec<(FactoryTime, FactoryTime)>> {
    let rows = db.query(
        "SELECT payload_json, enqueued_at FROM task_queue WHERE kind=$1 AND state IN ('pending','running','failed') AND subject LIKE '%_batch_%'",
        &[&crate::ferry_import::TASK_IMPORT_PACKAGE],
    )?;
    let mut spans: Vec<(FactoryTime, FactoryTime)> = rows
        .iter()
        .filter_map(|row| {
            let payload: serde_json::Value = serde_json::from_str(row.get(0)).ok()?;
            let (first, kind) = ei_core::ferry_package::parse_filename(payload["filename"].as_str()?)?;
            let arrived = parse_moment(row.get(1))? + chrono::Duration::minutes(ARRIVAL_MARGIN_MINUTES);
            (kind == ei_core::ferry_package::Kind::Batch).then(|| (ei_core::calendar::to_factory(&first), arrived))
        })
        .collect();
    spans.sort_unstable();
    let mut merged: Vec<(FactoryTime, FactoryTime)> = Vec::new();
    for (first, arrived) in spans {
        match merged.last_mut() {
            Some(last) if first <= last.1 => last.1 = last.1.max(arrived),
            _ => merged.push((first, arrived)),
        }
    }
    Ok(merged)
}

/// 当前链路状态（页面用）。
pub fn status(db: &mut impl GenericClient) -> anyhow::Result<LinkStatus> {
    let skew_alarm = crate::workbench::pg::clock_skew_alarm(db)?;
    let row = db.query_opt("SELECT last_heartbeat_at, unpacked_records, health_json, web_down_since FROM ferry_link WHERE id=1", &[])?;
    let mut status = status_of(row.as_ref().map(|row| (row.get(0), row.get(1))), skew_alarm);
    // 链路断了就只报断流：自检结果是断之前的，不作数
    if status.state == "ok" {
        let health: Option<CollectorHealth> = row.as_ref().and_then(|row| row.get::<_, Option<&str>>(2)).and_then(|text| serde_json::from_str(text).ok());
        if let (Some(health), Some(row)) = (health, &row) {
            let last_config: Option<String> = db.query_opt("SELECT published_at FROM config_publications ORDER BY id DESC LIMIT 1", &[])?.map(|row| row.get(0));
            (status.web_alarm, status.collector_alarms) =
                health_alarms(&health, row.get(3), last_config.as_deref().and_then(parse_moment), &factory_now());
        }
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pg::sqlite_copy::copy_rows;
    use crate::pg::testing::TestDb;
    use crate::pg::write_tx;
    use crate::tests::fixture;
    use chrono::Duration;
    use ei_core::calendar::moment_text;
    use std::sync::{Arc, Barrier};

    fn heartbeat(sent_at: &FactoryTime, watermark: &FactoryTime, backlog: i64) -> serde_json::Value {
        serde_json::json!({ "sent_at": moment_text(sent_at), "watermark": moment_text(watermark), "unpacked_records": backlog })
    }

    fn link_row_pg(client: &mut postgres::Client) -> (Option<String>, Option<String>, i64) {
        let row = client.query_one("SELECT collector_sent_at, watermark, unpacked_records FROM ferry_link WHERE id=1", &[]).unwrap();
        (row.get(0), row.get(1), row.get(2))
    }

    fn link_row_sqlite(connection: &rusqlite::Connection) -> (Option<String>, Option<String>, i64) {
        connection
            .query_row("SELECT collector_sent_at, watermark, unpacked_records FROM ferry_link WHERE id=1", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
    }

    #[test]
    fn 记心跳_水位线只进不退_状态与告警_与sqlite版一致() {
        let Some(db) = TestDb::create() else { return };
        let fx = fixture();
        let mut client = db.app_client();
        assert_eq!(watermark(&mut client).unwrap(), None);
        assert_eq!(status(&mut client).unwrap().state, "unknown");
        assert_eq!(status(&mut client).unwrap().text, crate::ferry_link::status(&fx.connection).unwrap().text);
        let now = factory_now();
        // 依次：正常、乱序晚到的旧心跳（水位线不能后退）、采集端时钟偏快 5 分钟（触发时钟偏移告警）
        let beats = [
            heartbeat(&(now - Duration::minutes(10)), &(now - Duration::minutes(20)), 3),
            heartbeat(&(now - Duration::minutes(30)), &(now - Duration::minutes(40)), 7),
            heartbeat(&(now + Duration::minutes(5)), &(now - Duration::minutes(1)), 0),
        ];
        for beat in &beats {
            let expected = crate::ferry_link::record_heartbeat(&fx.connection, beat).unwrap();
            let got = write_tx(&mut client, "测试心跳", |tx| record_heartbeat(tx, beat)).unwrap();
            assert_eq!(got, expected);
            assert_eq!(link_row_pg(&mut client), link_row_sqlite(&fx.connection));
            assert_eq!(watermark(&mut client).unwrap(), crate::ferry_link::watermark(&fx.connection).unwrap());
            let (pg_status, sqlite_status) = (status(&mut client).unwrap(), crate::ferry_link::status(&fx.connection).unwrap());
            assert_eq!((pg_status.state, pg_status.text, pg_status.skew_alarm), (sqlite_status.state, sqlite_status.text, sqlite_status.skew_alarm));
        }
        assert!(status(&mut client).unwrap().skew_alarm.is_some(), "采集端快 5 分钟要告警");
        let bad = serde_json::json!({ "sent_at": "不是时间", "watermark": "x", "unpacked_records": 0 });
        assert!(write_tx(&mut client, "坏心跳", |tx| record_heartbeat(tx, &bad)).is_err());
        // 链路状态「中断」：把最近一次心跳的处理时刻抄成一小时前
        fx.connection.execute("UPDATE ferry_link SET last_heartbeat_at=?", [moment_text(&(now - Duration::hours(1)))]).unwrap();
        client.execute("DELETE FROM ferry_link", &[]).unwrap();
        copy_rows(&fx.connection, &mut db.migrator_client(), "ferry_link", "");
        let (pg_status, sqlite_status) = (status(&mut client).unwrap(), crate::ferry_link::status(&fx.connection).unwrap());
        assert_eq!(pg_status.state, "down");
        assert_eq!((pg_status.state, pg_status.text), (sqlite_status.state, sqlite_status.text));
    }

    #[test]
    fn 多条心跳同时到_水位线取最大_链路行只有一行() {
        let Some(db) = TestDb::create() else { return };
        let now = factory_now();
        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|i| {
                let (barrier, mut client) = (barrier.clone(), db.app_client());
                let beat = heartbeat(&(now - Duration::minutes(i as i64)), &(now - Duration::minutes(60 - i as i64)), i as i64);
                std::thread::spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "并发心跳", |tx| record_heartbeat(tx, &beat)).unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        let mut client = db.app_client();
        let expected = parse_moment(&moment_text(&(now - Duration::minutes(60 - (threads as i64 - 1))))).unwrap();
        assert_eq!(watermark(&mut client).unwrap(), Some(expected), "不论先后，水位线停在最新的那个");
        let count = |client: &mut postgres::Client, sql: &str| -> i64 { client.query_one(sql, &[]).unwrap().get(0) };
        assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_link"), 1);
        assert_eq!(count(&mut client, "SELECT COUNT(*) FROM ferry_heartbeats"), threads as i64);
    }
}
