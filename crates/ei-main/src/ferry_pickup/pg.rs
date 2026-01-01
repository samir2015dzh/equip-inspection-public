//! 取包时间对账的 PostgreSQL 查询（工单 #56）：每个包在事务外查一次，两条都走心跳表按处理时刻（字节序）的索引（迁移第 11 版）。

use super::{PickupCheck, future_allowance, pickup_slack_minutes};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, moment_text, parse_moment};
use postgres::GenericClient;

/// 偏快量取最近这么多条心跳里测得的最大值（心跳默认每分钟一条，约一小时）。
const RECENT_HEARTBEATS: i64 = 60;

/// 查一个包的对账依据。`picked_at` 是主系统开始处理这个包的时刻。
pub fn pickup_check(
    db: &mut impl GenericClient,
    package: &str,
    picked_at: FactoryTime,
) -> anyhow::Result<PickupCheck> {
    let cutoff = moment_text(&(picked_at - Duration::minutes(pickup_slack_minutes())));
    let confirmed = db
        .query_opt(
            "SELECT received_at, watermark FROM ferry_heartbeats WHERE received_at COLLATE \"C\" <= $1 \
             ORDER BY received_at COLLATE \"C\" DESC, id DESC LIMIT 1",
            &[&cutoff],
        )?
        .and_then(|row| {
            let (at, watermark): (String, String) = (row.get(0), row.get(1));
            Some((parse_moment(&at)?, parse_moment(&watermark)?))
        });
    let skew: Option<f64> = db
        .query_one(
            "SELECT MAX(skew_low_seconds) FROM (SELECT skew_low_seconds FROM ferry_heartbeats \
             ORDER BY received_at COLLATE \"C\" DESC, id DESC LIMIT $1) recent",
            &[&RECENT_HEARTBEATS],
        )?
        .get(0);
    Ok(PickupCheck {
        package: package.to_string(),
        picked_at,
        confirmed,
        future_allowance: future_allowance(skew),
    })
}
