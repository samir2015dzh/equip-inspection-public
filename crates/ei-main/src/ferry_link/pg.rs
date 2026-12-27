//! 摆渡链路心跳与断流保护的 PostgreSQL 版（工单 #42）：记心跳、水位线、链路状态。
//!
//! 口径见上一级 `crate::ferry_link`：心跳解析与检查、水位线只进不退、链路状态文字都用上一级的同一份代码，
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
use ei_core::calendar::{FactoryTime, factory_now, moment_text, parse_moment};
use postgres::{GenericClient, Transaction};

/// 处理一个心跳包：内容不合约定返回 Err（按拒收包处理）。在导入车道的写事务里调用（事务体重跑也只是重做这几条库操作）。
pub fn record_heartbeat(tx: &mut Transaction<'_>, payload: &serde_json::Value) -> anyhow::Result<String> {
    let (heartbeat, sent_at, watermark) = parse_heartbeat(payload)?;
    // 第一次心跳时这一行还不存在：先补上空行（同时插入的另一方等前一方提交后什么也不做），再锁住它
    tx.execute("INSERT INTO ferry_link(id) VALUES (1) ON CONFLICT (id) DO NOTHING", &[])?;
    let row = tx.query_one("SELECT watermark, collector_sent_at, web_down_since FROM ferry_link WHERE id=1 FOR UPDATE", &[])?;
    let (previous, last_sent, web_down_since): (Option<String>, Option<String>, Option<String>) = (row.get(0), row.get(1), row.get(2));
    let now = factory_now();
    let watermark_text = moment_text(&advanced_watermark(previous.as_deref().and_then(parse_moment), watermark, now));
    tx.execute(
        "UPDATE ferry_link SET last_heartbeat_at=$1, collector_sent_at=$2, watermark=$3, unpacked_records=$4 WHERE id=1",
        &[&now_text(), &heartbeat.sent_at, &watermark_text, &heartbeat.unpacked_records],
    )?;
    // 采集端自检（工单 #65）：乱序晚到的旧心跳不改自检结果；上一个的发出时刻在将来，是采集端的钟偏快过，不拿它比
    if last_sent.as_deref().and_then(parse_moment).is_none_or(|last| last <= sent_at || last > now) {
        record_health(tx, heartbeat.health.as_ref(), web_down_since.as_deref(), &heartbeat.sent_at)?;
    }
    // 三期：心跳逐条记账、中断恢复记账（见 workbench.rs「摆渡链路告警」）
    crate::workbench::pg::log_heartbeat(tx, &sent_at, heartbeat.unpacked_records, &watermark_text, &now)?;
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

/// 一个记录包盖住的时间段：（包内最早收到时刻, 到达时刻加余量）；不是记录包、认不出文件名的为 None。
fn batch_span(filename: &str, arrived_at: &str) -> Option<(FactoryTime, FactoryTime)> {
    let (first, kind) = ei_core::ferry_package::parse_filename(filename)?;
    let arrived = parse_moment(arrived_at)? + chrono::Duration::minutes(ARRIVAL_MARGIN_MINUTES);
    (kind == ei_core::ferry_package::Kind::Batch).then(|| (ei_core::calendar::to_factory(&first), arrived))
}

/// 已到主系统、里面的点检却还没落地的记录包各自盖住的时间段，首尾相接的已合并。一个班次的数据「到齐」没有，
/// 除了水位线就看这里（用户 2026-12-30 定，业务规格「2026-12-30 补充口径」第 1 条；用法见 [`crate::ledger::maybe_in_ferry`]）。
/// 第一次下结论（该判漏检还是接着等）和待核以后的改判都用这一份，两处认的「到齐」才是同一个意思。
///
/// 先读排队的、再读拒收的：导入任务办完与拒收流水是同一个事务，包在这中间被拒收的话，两边至少有一边看得见。
pub fn undelivered_packages(db: &mut impl GenericClient) -> anyhow::Result<Vec<(FactoryTime, FactoryTime)>> {
    let mut spans = waiting_packages(db)?;
    spans.extend(rejected_packages(db)?);
    Ok(merge_spans(spans))
}

/// 合并首尾相接的时间段。口令配错时一连几百个包都被拒收，不合并的话每判一班都要逐个比一遍。
fn merge_spans(mut spans: Vec<(FactoryTime, FactoryTime)>) -> Vec<(FactoryTime, FactoryTime)> {
    spans.sort_unstable();
    let mut merged: Vec<(FactoryTime, FactoryTime)> = Vec::new();
    for (first, arrived) in spans {
        match merged.last_mut() {
            Some(last) if first <= last.1 => last.1 = last.1.max(arrived),
            _ => merged.push((first, arrived)),
        }
    }
    merged
}

/// 被整包拒收、之后没有同名包导入成功的记录包：（文件名, 最后一次被拒的时刻）。
const REJECTED_BATCHES: &str = "SELECT r.filename, MAX(r.imported_at) FROM ferry_imports r WHERE r.result='拒收' AND r.filename LIKE '%_batch_%' \
     AND NOT EXISTS (SELECT 1 FROM ferry_imports o WHERE o.filename=r.filename AND o.filename LIKE '%_batch_%' AND o.result IN ('导入','部分导入','重复')) \
     GROUP BY r.filename";

/// 整包拒收（签名不对、包坏了）、之后也没有同名包导入成功的记录包（重新投递时文件名不变：包头与文件名对不上的包会被拒收）。
/// 每次读台账都要查，两层都走 `idx_ferry_imports_batch`：流水只增不删，不能扫整表。
fn rejected_packages(db: &mut impl GenericClient) -> anyhow::Result<Vec<(FactoryTime, FactoryTime)>> {
    let rows = db.query(REJECTED_BATCHES, &[])?;
    Ok(rows.iter().filter_map(|row| batch_span(row.get(0), row.get(1))).collect())
}

/// 还没导入成（待处理、处理中、失败待重试）的记录包（工单 #64）。最早收到时刻取自文件名，包读不出来也知道；到达时刻取登记导入任务的时刻。
/// 只读，走 `idx_task_queue_pick`。
fn waiting_packages(db: &mut impl GenericClient) -> anyhow::Result<Vec<(FactoryTime, FactoryTime)>> {
    let rows = db.query(
        "SELECT payload_json, enqueued_at FROM task_queue WHERE kind=$1 AND state IN ('pending','running','failed') AND subject LIKE '%_batch_%'",
        &[&crate::ferry_import::TASK_IMPORT_PACKAGE],
    )?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let payload: serde_json::Value = serde_json::from_str(row.get(0)).ok()?;
            batch_span(payload["filename"].as_str()?, row.get(1))
        })
        .collect())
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
    use crate::pg::testing::TestDb;
    use crate::pg::write_tx;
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

    /// 记心跳的口径（业务规格 第 8 条摆渡链路与水位线、第 8 条第 4 款④双端时钟偏移告警；原工单 #42）：
    /// 链路行记最近一次心跳的发出时刻与积压；水位线只进不退；状态文字写明最近一次心跳的处理时刻与积压；
    /// 采集端发出时刻比主系统处理时刻还晚、超过 60 秒就告警；超过 30 分钟没心跳判「中断」。
    /// （原先与旧 SQLite 版逐步对拍，旧版删除前两版结果相同，已固化成写明的期望值，#74④。）
    #[test]
    fn 记心跳_水位线只进不退_状态文字与时钟偏移告警_超时判中断() {
        let Some(db) = TestDb::create() else { return };
        let mut client = db.app_client();
        assert_eq!(watermark(&mut client).unwrap(), None);
        let unknown = status(&mut client).unwrap();
        assert_eq!((unknown.state.as_str(), unknown.text.as_str()), ("unknown", "尚未收到采集端心跳（刚部署或采集端未启动），暂不判断链路状态"));
        let now = factory_now();
        let minutes_ago = |minutes: i64| now - Duration::minutes(minutes);
        let short = |moment: &FactoryTime| moment.format("%m-%d %H:%M").to_string();
        /// 一条心跳与记完之后该有的样子
        struct Beat {
            sent_at: FactoryTime,
            watermark: FactoryTime,
            backlog: i64,
            /// 记完后的水位线
            watermark_after: FactoryTime,
            /// 是否触发时钟偏移告警
            skew_alarm: bool,
        }
        // 依次：正常；乱序晚到的旧心跳（水位线不能后退，仍是上一条的）；采集端时钟偏快 5 分钟（触发时钟偏移告警）
        let beats = [
            Beat { sent_at: minutes_ago(10), watermark: minutes_ago(20), backlog: 3, watermark_after: minutes_ago(20), skew_alarm: false },
            Beat { sent_at: minutes_ago(30), watermark: minutes_ago(40), backlog: 7, watermark_after: minutes_ago(20), skew_alarm: false },
            Beat { sent_at: now + Duration::minutes(5), watermark: minutes_ago(1), backlog: 0, watermark_after: minutes_ago(1), skew_alarm: true },
        ];
        for beat in &beats {
            let got = write_tx(&mut client, "测试心跳", |tx| record_heartbeat(tx, &heartbeat(&beat.sent_at, &beat.watermark, beat.backlog))).unwrap();
            assert_eq!(got, format!("采集端心跳（发出 {}，积压 {} 条）", short(&beat.sent_at), beat.backlog), "返回的说明");
            // 链路行：发出时刻、积压照最近处理的这条记（哪怕它是晚到的旧心跳），水位线取到过的最大值
            assert_eq!(link_row_pg(&mut client), (Some(moment_text(&beat.sent_at)), Some(moment_text(&beat.watermark_after)), beat.backlog));
            assert_eq!(watermark(&mut client).unwrap(), parse_moment(&moment_text(&beat.watermark_after)));
            let handled_at: String = client.query_one("SELECT last_heartbeat_at FROM ferry_link WHERE id=1", &[]).unwrap().get(0);
            let handled_at = parse_moment(&handled_at).expect("处理时刻");
            assert!(handled_at >= now - Duration::seconds(1) && handled_at <= now + Duration::minutes(1), "处理时刻就是记的那一刻：{handled_at}");
            let link = status(&mut client).unwrap();
            assert_eq!(link.state, "ok");
            assert_eq!(link.text, format!("链路通畅：最近一次心跳 {}，采集端积压 {} 条", short(&handled_at), beat.backlog));
            match (&link.skew_alarm, beat.skew_alarm) {
                (None, false) => {}
                (Some(alarm), true) => {
                    // 时钟差下界 = 发出时刻 − 处理时刻：发出时刻比此刻晚 300 秒，处理又花了一点时间，所以略小于 300
                    let seconds: f64 = alarm
                        .strip_prefix("双端时钟偏移告警：采集端时钟比主系统快至少 ")
                        .and_then(|rest| rest.strip_suffix(" 秒（允许 ±60 秒），按时/逾期判定可能受影响，请校准两端服务器时间。"))
                        .and_then(|number| number.parse().ok())
                        .unwrap_or_else(|| panic!("告警文字不对：{alarm}"));
                    assert!((240.0..=300.0).contains(&seconds), "告警里的秒数：{alarm}");
                }
                (alarm, expected) => panic!("时钟偏移告警该{}，实际 {alarm:?}", if expected { "有" } else { "没有" }),
            }
        }
        // 采集端的钟偏快两小时：报来的水位线在将来，只记到此刻；校准之后的心跳接着往前走，不停在那个「将来」上
        let (ahead, before) = (now + Duration::hours(2), factory_now());
        write_tx(&mut client, "偏快的心跳", |tx| record_heartbeat(tx, &heartbeat(&ahead, &ahead, 0))).unwrap();
        let capped = watermark(&mut client).unwrap().expect("水位线");
        assert!(capped >= before && capped <= factory_now(), "偏快时水位线 {capped}");
        db.migrator_client().execute("UPDATE ferry_link SET watermark=$1", &[&moment_text(&ahead)]).unwrap(); // 改之前已经存进去的
        write_tx(&mut client, "校准后的心跳", |tx| record_heartbeat(tx, &heartbeat(&capped, &capped, 0))).unwrap();
        assert_eq!(watermark(&mut client).unwrap(), Some(capped));
        let bad = serde_json::json!({ "sent_at": "不是时间", "watermark": "x", "unpacked_records": 0 });
        assert!(write_tx(&mut client, "坏心跳", |tx| record_heartbeat(tx, &bad)).is_err());
        // 链路状态「中断」：把最近一次心跳的处理时刻改成一小时前
        let hour_ago = now - Duration::hours(1);
        db.migrator_client().execute("UPDATE ferry_link SET last_heartbeat_at=$1", &[&moment_text(&hour_ago)]).unwrap();
        let down = status(&mut client).unwrap();
        assert_eq!(down.state, "down");
        assert_eq!(
            down.text,
            format!("摆渡链路中断：已 60 分钟没收到采集端心跳（超过 30 分钟即告警，最后一次 {}）。中断期间暂停判漏检，链路恢复、积压导入完后自动补判。", short(&hour_ago))
        );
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

    /// 没落地的包怎么算：排队的、拒收的都算，拒收后同名重新投递成功的不算，心跳包不算；首尾相接的合成一段。
    /// 流水只增不删，而每次出报表、判漏检都要查这里：三年的流水里也只该翻几页，不能扫整表。
    #[test]
    fn 没落地的包_排队和拒收的都算_重送成功的不算_流水再多也只翻几页() {
        let Some(db) = TestDb::create() else { return };
        let (mut client, mut owner) = (db.app_client(), db.migrator_client());
        let name = |stamp: &str, kind: &str| format!("202612{stamp}0000000000Z_{kind}_ab12{}", ei_core::ferry_package::PACKAGE_SUFFIX);
        let mut log = |filename: &str, result: &str, at: &str| {
            owner
                .execute("INSERT INTO ferry_imports(filename, result, detail, imported_at) VALUES ($1,$2,'测试',$3)", &[&filename, &result, &format!("2026-12-{at}:00.000000+08:00")])
                .unwrap();
        };
        // 文件名里是世界时：01T00 就是厂里 1 日 08:00
        log(&name("01T00", "batch"), "拒收", "01T09:00");
        log(&name("01T01", "batch"), "拒收", "01T10:00"); // 与上一个接上（到达另留 10 分钟余量）
        log(&name("05T00", "batch"), "拒收", "05T09:00");
        log(&name("05T00", "batch"), "部分导入", "06T09:00"); // 重新投递成功
        log(&name("07T00", "heartbeat"), "拒收", "07T09:00");
        let queued = name("09T00", "batch");
        client
            .execute(
                "INSERT INTO task_queue(kind, priority, subject, payload_json, state, enqueued_at, available_at) VALUES ($1,1,$2,$3,'failed',$4,$4)",
                &[&crate::ferry_import::TASK_IMPORT_PACKAGE, &queued, &serde_json::json!({ "filename": queued }).to_string(), &"2026-12-09T09:00:00.000000+08:00"],
            )
            .unwrap();
        let shown = |spans: Vec<(FactoryTime, FactoryTime)>| -> Vec<String> {
            spans.iter().map(|(first, arrived)| format!("{} 到 {}", first.format("%d %H:%M"), arrived.format("%d %H:%M"))).collect()
        };
        let expected = ["01 08:00 到 01 10:10", "09 08:00 到 09 09:10"];
        assert_eq!(shown(undelivered_packages(&mut client).unwrap()), expected);

        // 三年的量：10 万个导入成功的记录包、13 万条心跳（心跳只留 90 天）
        let mut owner = db.migrator_client();
        for (kind, result, rows) in [("batch", "导入", 100_000), ("heartbeat", "心跳", 130_000)] {
            owner
                .execute(
                    "INSERT INTO ferry_imports(filename, pkg_id, kind, result, detail, imported_at) \
                     SELECT '20250101T000000000000Z_' || $1::text || '_' || n, n::text, $1::text, $2::text, '测试', '2025-01-01T08:00:00.000000+08:00' FROM generate_series(1, $3::int) n",
                    &[&kind, &result, &rows],
                )
                .unwrap();
        }
        owner.batch_execute("VACUUM ANALYZE ferry_imports").unwrap();
        assert_eq!(shown(undelivered_packages(&mut client).unwrap()), expected);
        let plan: Vec<String> = client.query(&format!("EXPLAIN (ANALYZE, BUFFERS) {REJECTED_BATCHES}"), &[]).unwrap().iter().map(|row| row.get(0)).collect();
        let pages: i64 = plan
            .iter()
            .find(|line| line.trim_start().starts_with("Buffers:"))
            .map(|line| line.split_whitespace().filter_map(|word| word.strip_prefix("hit=").or(word.strip_prefix("read="))).filter_map(|n| n.parse::<i64>().ok()).sum())
            .expect("读了几页");
        assert!(pages <= 40, "读了 {pages} 页：{plan:#?}");
    }
}
