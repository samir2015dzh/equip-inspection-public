//! 取包时间对账（工单 #56）：主系统用自己的取包时刻核对采集端记的「收到时间」。
//!
//! 背景：业务规格 第 2 条以「服务器收到时间」为权威，但这个时间是外网采集端写的。外网机一旦被攻破，攻击者手里有摆渡口令，
//! 可以造一条「收到时间」写成过去某个时刻的记录（比如补上一个已漏检的班次），主系统单看记录本身分辨不出来。
//! 主系统手里有两样外网改不了的东西：自己处理每个包、每条心跳的时刻（主系统时钟），和按这些时刻排好的心跳水位线。
//!
//! 两条对账，都只标红进待复核，从不拒收、不拦截（业务规格 第 2 条：自动校验一律事后、不挡提交）：
//!   1. **旧时间晚到**：采集端心跳报的水位线意思是「在它之前收到的记录都已封包送出」。取包时刻往前推
//!      `FERRY_PICKUP_SLACK_MINUTES`（默认 30 分钟，留给同一轮摆渡里包与心跳先后到达的余量）之前主系统已处理过的最近一条心跳，
//!      它的水位线叫「已确认水位线」。一条记录的收到时间早于已确认水位线，却到现在才取到，说明它不是按正常顺序送来的：
//!      可能是外网机上被人补造的旧时间记录，也可能是包被退回后人工重投、采集端从备份恢复后重发，请人核对。
//!      外网机想让补造的记录躲过这一条，就得让水位线停着不动，而水位线停住本身会触发已有的链路积压超时告警（#30）。
//!   2. **收到时间在未来**：收到时间比主系统取到它的时刻还晚，摆渡延迟不可能是负数。允许的偏差 = 时钟差告警阈值
//!      `FERRY_CLOCK_SKEW_SECONDS`（默认 60 秒）+ 最近心跳测得的采集端偏快量，所以采集端时钟整体偏快时不会把每条记录都标红
//!      （那种情况由已有的时钟偏移告警提示）。
//!
//! 不对账的情形：拦截区放行（人工晚放行，本来就晚）、整库恢复后的重放包（心跳流水已回到备份时刻）、还没收到过心跳。
//! 免检申报没有标红机制（flags 只挂提交），本单不覆盖。
//!
//! 并发：对账要用的两个数（已确认水位线、偏快量）每个包在事务外查一次，逐条记录的写事务里只做比较和插标红，不多读库、不加锁。

use chrono::Duration;
use ei_core::calendar::FactoryTime;

/// 默认余量（分钟）：取包时刻往前推这么久之前处理的心跳才算「已确认」。
pub const DEFAULT_PICKUP_SLACK_MINUTES: i64 = 30;

/// 一个包的对账依据（导入车道在读包后、逐条事务前查好）。
#[derive(Debug, Clone)]
pub struct PickupCheck {
    /// 包文件名（通知去重用：一个包只通知一次）
    pub package: String,
    /// 主系统开始处理这个包的时刻（主系统时钟）
    pub picked_at: FactoryTime,
    /// 已确认水位线：（那条心跳的主系统处理时刻, 它的水位线）；还没有足够早的心跳时为 None
    pub confirmed: Option<(FactoryTime, FactoryTime)>,
    /// 「收到时间在未来」允许的偏差
    pub future_allowance: Duration,
}

/// 余量分钟数（FERRY_PICKUP_SLACK_MINUTES，默认 30，不小于 0）。
pub fn pickup_slack_minutes() -> i64 {
    std::env::var("FERRY_PICKUP_SLACK_MINUTES")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v: &i64| *v >= 0)
        .unwrap_or(DEFAULT_PICKUP_SLACK_MINUTES)
}

/// 「收到时间在未来」允许的偏差：时钟差告警阈值 + 采集端偏快量（心跳测得的下界，负数按 0 算）。
pub fn future_allowance(recent_skew_low_seconds: Option<f64>) -> Duration {
    let limit = crate::workbench::clock_skew_limit_seconds().max(0.0);
    let fast = recent_skew_low_seconds.unwrap_or(0.0).max(0.0);
    Duration::milliseconds(((limit + fast) * 1000.0).round() as i64)
}

/// 对一条记录的收到时间对账，对不上返回标红说明。
pub fn mismatch(check: &PickupCheck, received_at: &FactoryTime) -> Option<String> {
    let picked = check.picked_at.format("%m-%d %H:%M");
    let received = received_at.format("%m-%d %H:%M");
    if *received_at > check.picked_at + check.future_allowance {
        let ahead = (*received_at - check.picked_at).num_seconds();
        return Some(format!(
            "采集端记的收到时间 {received} 比主系统取到这条记录的时刻 {picked} 还晚 {ahead} 秒（允许 {} 秒，已算上双端时钟偏差），\
             摆渡不会倒着走：可能是采集端时钟被改过，也可能是记录被人造过，请核对",
            check.future_allowance.num_seconds()
        ));
    }
    let (heartbeat_at, watermark) = check.confirmed.as_ref()?;
    if received_at < watermark {
        return Some(format!(
            "采集端记的收到时间 {received} 早于已确认的摆渡水位线 {}（主系统 {} 处理的心跳报：此前收到的记录都已送出），\
             这条记录却到 {picked} 才取到。可能是外网机上被人补造了旧时间的记录，也可能是包被退回后人工重投、采集端从备份恢复后重发，请核对",
            watermark.format("%m-%d %H:%M"),
            heartbeat_at.format("%m-%d %H:%M")
        ));
    }
    None
}

/// 对账标红后发给设备部门的通知（一个包只发一次）：（标题, 正文, 去重键）。
pub fn notice(check: &PickupCheck) -> (String, String, String) {
    (
        "摆渡包里有收到时间对不上的记录".to_string(),
        format!(
            "摆渡包 {} 里有记录的收到时间与主系统取包时间对不上，已标红「{}」进待复核。若外网采集端近期有人工重投、从备份恢复，可据此核销；\
             否则请检查外网机是否被人改动过。",
            check.package,
            crate::store::FLAG_PICKUP_MISMATCH
        ),
        format!("pickup-mismatch:{}", check.package),
    )
}

/// PostgreSQL 版：查一个包的对账依据（只读，在事务外调用）。
pub mod pg;

#[cfg(test)]
mod tests {
    use super::*;
    use ei_core::calendar::factory_now;

    fn check(now: FactoryTime, watermark: Option<FactoryTime>) -> PickupCheck {
        PickupCheck {
            package: "p.pkg".into(),
            picked_at: now,
            confirmed: watermark.map(|w| (now - Duration::minutes(40), w)),
            future_allowance: Duration::seconds(60),
        }
    }

    #[test]
    fn 正常顺序送来的记录不标红() {
        let now = factory_now();
        let c = check(now, Some(now - Duration::minutes(45)));
        assert_eq!(
            mismatch(&c, &(now - Duration::minutes(44))),
            None,
            "晚于已确认水位线"
        );
        assert_eq!(
            mismatch(&c, &(now - Duration::minutes(45))),
            None,
            "恰好等于水位线（就是那时最早没封包的一条）"
        );
        assert_eq!(
            mismatch(&c, &(now + Duration::seconds(59))),
            None,
            "允许范围内的时钟偏差"
        );
    }

    #[test]
    fn 早于已确认水位线的旧时间记录标红() {
        let now = factory_now();
        let c = check(now, Some(now - Duration::minutes(45)));
        let detail = mismatch(&c, &(now - Duration::hours(6))).expect("要标红");
        assert!(detail.contains("早于已确认的摆渡水位线"), "{detail}");
    }

    #[test]
    fn 还没有足够早的心跳时只查未来时间() {
        let now = factory_now();
        let c = check(now, None);
        assert_eq!(mismatch(&c, &(now - Duration::days(3))), None);
        assert!(
            mismatch(&c, &(now + Duration::minutes(5)))
                .unwrap()
                .contains("还晚")
        );
    }

    #[test]
    fn 采集端整体偏快时允许偏差跟着放宽() {
        let now = factory_now();
        let mut c = check(now, None);
        c.future_allowance = future_allowance(Some(300.0));
        assert!(c.future_allowance >= Duration::seconds(360));
        assert_eq!(mismatch(&c, &(now + Duration::minutes(5))), None);
        assert_eq!(
            future_allowance(Some(-30.0)),
            future_allowance(None),
            "偏慢不放宽也不收紧"
        );
    }
}
