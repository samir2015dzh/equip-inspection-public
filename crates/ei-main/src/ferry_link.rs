//! 摆渡链路心跳与断流保护（主系统，内网）——#8 第 4 条。
//!
//! 在双端架构里的位置：采集端后台进程定时往摆渡发件箱投心跳包（没有点检数据也发）；主系统导入车道认出心跳包后交给本模块：
//!   1. 记链路状态（最近一次心跳的处理时刻、采集端发出时刻、积压条数）；
//!   2. 水位线：心跳报「最早一条还没封包的记录的收到时刻」，没有积压时就是心跳发出时刻——在它之前于采集端收到的记录
//!      都已封包送出。判定引擎只对「冻结时刻早于水位线」的班次下漏检结论（ledger 的「待摆渡确认」）：
//!      摆渡静默断流时水位线停住，之后到点的班次一律挂起，不会因数据过不来而全厂误报漏检；
//!   3. 超过 FERRY_HEARTBEAT_TIMEOUT_MINUTES（默认 30 分钟）没收到心跳 → 页面红条「摆渡链路中断」。
//! 还没收到过任何心跳时：不挂起漏检判定、不报中断，只提示「尚未收到采集端心跳」。
//! 三期补强（#20 工作台块，规则与表在 workbench.rs）：心跳逐条记账（保留 30 天）、超时记链路中断并发通知「摆渡链路中断」
//! （去重）、收到心跳记恢复、恢复且积压导入完后补判断流期间的漏检并留痕；双端时钟偏移告警按心跳的采集端发出时刻算
//! （发出 − 处理 = 时钟差下界，超过 FERRY_CLOCK_SKEW_SECONDS 默认 60 秒告警；配置包回显字段不在契约里，只能发现采集端偏快）。

use crate::store::now_text;
use ei_core::calendar::{FactoryTime, factory_now, parse_moment};
use ei_core::contract::HeartbeatPayload;
use rusqlite::{Connection, OptionalExtension, params};

/// 超过这么久没收到心跳判链路中断（#8 第 4 条默认 30 分钟，可配置）。
pub fn heartbeat_timeout_minutes() -> i64 {
    std::env::var("FERRY_HEARTBEAT_TIMEOUT_MINUTES").ok().and_then(|v| v.parse().ok()).unwrap_or(30)
}

/// 处理一个心跳包：内容不合约定返回 Err（按拒收包处理）。
pub fn record_heartbeat(connection: &Connection, payload: &serde_json::Value) -> anyhow::Result<String> {
    let heartbeat: HeartbeatPayload =
        serde_json::from_value(payload.clone()).map_err(|e| anyhow::anyhow!("心跳内容不合约定：{e}"))?;
    let sent_at = parse_moment(&heartbeat.sent_at).ok_or_else(|| anyhow::anyhow!("心跳发出时刻不是合法时间"))?;
    let watermark = parse_moment(&heartbeat.watermark).ok_or_else(|| anyhow::anyhow!("心跳水位线不是合法时间"))?;
    anyhow::ensure!(heartbeat.unpacked_records >= 0, "心跳积压条数不合法");
    // 水位线只前移不后退：乱序晚到的旧心跳不能把水位线拉回去
    let previous = watermark_text(connection)?;
    let watermark_text = match previous.as_deref().and_then(parse_moment) {
        Some(before) if before > watermark => previous.clone().unwrap_or_default(),
        _ => heartbeat.watermark.clone(),
    };
    connection.execute(
        "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,?,?,?,?) \
         ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=excluded.last_heartbeat_at, collector_sent_at=excluded.collector_sent_at, \
         watermark=excluded.watermark, unpacked_records=excluded.unpacked_records",
        params![now_text(), heartbeat.sent_at, watermark_text, heartbeat.unpacked_records],
    )?;
    // 三期：心跳逐条记账、中断恢复记账（见 workbench.rs「摆渡链路告警」）
    crate::workbench::log_heartbeat(connection, &sent_at, heartbeat.unpacked_records, &watermark_text, &factory_now())?;
    Ok(format!("采集端心跳（发出 {}，积压 {} 条）", sent_at.format("%m-%d %H:%M"), heartbeat.unpacked_records))
}

fn watermark_text(connection: &Connection) -> rusqlite::Result<Option<String>> {
    Ok(connection.query_row("SELECT watermark FROM ferry_link WHERE id=1", [], |row| row.get(0)).optional()?.flatten())
}

/// 摆渡水位线；从没收到过心跳返回 None。
pub fn watermark(connection: &Connection) -> rusqlite::Result<Option<FactoryTime>> {
    Ok(watermark_text(connection)?.as_deref().and_then(parse_moment))
}

/// 链路状态（页面用）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct LinkStatus {
    /// unknown 尚未收到心跳 / ok 链路通畅 / down 中断
    pub state: String,
    /// 给人看的说明
    pub text: String,
    /// 双端时钟偏移告警（三期，见 workbench::clock_skew_alarm）；没有告警为空
    pub skew_alarm: Option<String>,
}

/// 当前链路状态。
pub fn status(connection: &Connection) -> rusqlite::Result<LinkStatus> {
    let skew_alarm = crate::workbench::clock_skew_alarm(connection)?;
    let row: Option<(Option<String>, i64)> = connection
        .query_row("SELECT last_heartbeat_at, unpacked_records FROM ferry_link WHERE id=1", [], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((Some(last), unpacked)) = row else {
        return Ok(LinkStatus { state: "unknown".into(), text: "尚未收到采集端心跳（刚部署或采集端未启动），暂不判断链路状态".into(), skew_alarm });
    };
    let Some(last_at) = parse_moment(&last) else {
        return Ok(LinkStatus { state: "unknown".into(), text: "心跳时刻无法解析".into(), skew_alarm });
    };
    let silent = (factory_now() - last_at).num_minutes();
    if silent > heartbeat_timeout_minutes() {
        return Ok(LinkStatus {
            state: "down".into(),
            text: format!(
                "摆渡链路中断：已 {silent} 分钟没收到采集端心跳（超过 {} 分钟即告警，最后一次 {}）。中断期间暂停判漏检，链路恢复、积压导入完后自动补判。",
                heartbeat_timeout_minutes(),
                last_at.format("%m-%d %H:%M")
            ),
            skew_alarm,
        });
    }
    Ok(LinkStatus {
        state: "ok".into(),
        text: format!("链路通畅：最近一次心跳 {}，采集端积压 {unpacked} 条", last_at.format("%m-%d %H:%M")),
        skew_alarm,
    })
}
