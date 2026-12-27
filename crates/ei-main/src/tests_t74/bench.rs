//! 工单 #74①：工作台提醒、摆渡链路中断与断流后补判、采集端配置包（业务规格 #8 第 4 条、#20 四期、#21）。
//!
//! 现行版原先只有「与旧版逐项一致」的对拍；这里直接断言各条规则的边界值。

use super::{JJ, set_exemption};
use crate::collector_settings;
use crate::config_publish;
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_fixture};
use crate::workbench::{self, pg};
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{FactoryTime, Shift, at, factory_now, moment_text, shift_of, shift_times};
use ei_core::contract::check_config_whitelist;

/// 把链路行写成「最近一次心跳在 `last`、采集端积压 `backlog` 条」。
fn set_last_heartbeat(fx: &PgFixture, last: &FactoryTime, backlog: i64) {
    fx.client()
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,$1,$1,$1,$2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=$1, collector_sent_at=$1, watermark=$1, unpacked_records=$2",
            &[&moment_text(last), &backlog],
        )
        .expect("链路行");
}

/// 往心跳流水里记一条（`at` 时刻收到、报积压 `backlog` 条）。
fn insert_heartbeat(fx: &PgFixture, at: &FactoryTime, backlog: i64) {
    fx.client()
        .execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES ($1,$1,$2,$1,0)", &[&moment_text(at), &backlog])
        .expect("心跳");
}

/// 记一次已恢复的链路中断（一小时前恢复）。
fn insert_recovered_outage(fx: &PgFixture, down_since: &FactoryTime, now: &FactoryTime) {
    fx.client()
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES ($1,$1,$2)",
            &[&moment_text(down_since), &moment_text(&(*now - Duration::hours(1)))],
        )
        .expect("中断");
}

/// #20 四期工作台「班次提醒」卡：本班窗口已过仍未填的列「未按时·待补填」，上一班已过迟交护栏仍未填的列漏检。
#[test]
fn 本班未按时与上一班漏检_钉住时刻() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 5);
    let yesterday = factory_now().date_naive() - Duration::days(1);
    // 钉在昨天中班结束前一分钟：本班窗口已过、还没结束；上一班（早班）已过迟交护栏
    let now = shift_times(yesterday, Shift::Mid).ends_at - Duration::minutes(1);
    assert_eq!(shift_of(&now), (yesterday, Shift::Mid));
    let reminders = pg::shift_reminders(&mut fx.client(), vec![device.clone()], &now).expect("提醒");
    assert_eq!(reminders.late.iter().map(|d| d.id).collect::<Vec<_>>(), vec![device.id], "本班窗口已过仍未填");
    assert_eq!(reminders.missing.iter().map(|d| d.id).collect::<Vec<_>>(), vec![device.id], "上一班漏检");
    assert!(reminders.current_label.ends_with("中班") && reminders.previous_label.ends_with("早班"));
}

/// #20 四期工作台「免检到期」卡：有止期的免检到期前 24 小时内才提醒（含恰好 24 小时），到点即不再提醒；
/// 没设止期的长期免检不提醒；确认按期结束后不再提醒。
#[test]
fn 免检到期前24小时才提醒_长期免检不提醒_确认后不再提醒() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let (dated, open_ended) = (fx.device("101-01"), fx.device("101-02"));
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).expect("日期");
    let first_day = last_day - Duration::days(20);
    let period_id = set_exemption(&fx, dated.id, "闲置", first_day, Some(last_day));
    set_exemption(&fx, open_ended.id, "封存", first_day, None);
    let devices = vec![dated.clone(), open_ended.clone()];
    let ends_at = at(last_day + Duration::days(1), NaiveTime::MIN);
    assert_eq!(workbench::exemption_ends_at(last_day), ends_at, "止期次日 00:00 恢复考核");
    let mut expiring = |now: FactoryTime| pg::expiring_exemptions(&mut client, &devices, &now).expect("提醒");
    assert!(expiring(ends_at - Duration::hours(25)).is_empty(), "距结束 25 小时：还不提醒");
    let inside = expiring(ends_at - Duration::hours(23));
    assert_eq!(inside.len(), 1, "距结束 23 小时：提醒，且没设止期的长期免检不提醒");
    assert_eq!((inside[0].period_id, inside[0].hours_left, inside[0].ends_at.as_str()), (period_id, 23, "06-11 00:00"));
    assert_eq!(expiring(ends_at - Duration::hours(24)).len(), 1, "恰好 24 小时：进提醒");
    assert!(expiring(ends_at).is_empty(), "已到结束时刻：不再提醒（已自动恢复考核）");
    let mut client = fx.client();
    let period = pg::active_dated_exemption(&mut client, dated.id, period_id, last_day).expect("查").expect("有");
    write_tx(&mut client, "确认", |tx| pg::confirm_exemption_end(tx, &period, &dated.code, "测试员")).expect("确认");
    assert!(pg::expiring_exemptions(&mut client, &devices, &(ends_at - Duration::hours(2))).expect("提醒").is_empty(), "已确认：不再提醒");
}

/// #8 第 4 条：心跳超时判摆渡链路中断——从没收到过心跳不判、没超时不判；同一次中断只记一次（通知按去重键只发一条）；
/// 收到心跳记恢复并留痕；之后再断是新的一次中断，另记一条、另发一条通知。
#[test]
fn 链路中断只记一次通知去重_收到心跳记恢复_再断另记() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let mut check = |now: FactoryTime| write_tx(&mut client, "判中断", |tx| pg::check_link(tx, &now)).expect("判");
    let last = at(NaiveDate::from_ymd_opt(2030, 3, 1).expect("日期"), NaiveTime::from_hms_opt(8, 0, 0).expect("时刻"));
    assert!(!check(last), "从没收到过心跳：不判中断");
    set_last_heartbeat(&fx, &last, 0);
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    assert!(!check(last + Duration::minutes(timeout)), "没超时不判");
    let later = last + Duration::minutes(timeout + 5);
    assert!(check(later), "超时判中断");
    assert!(!check(later + Duration::minutes(30)), "同一次中断不重复记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'"), 1, "通知去重");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_link_outages WHERE recovered_at IS NULL"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='摆渡链路中断'"), 1);
    // 收到心跳：记恢复并留痕
    let back = later + Duration::minutes(60);
    write_tx(&mut fx.client(), "心跳", |tx| pg::log_heartbeat(tx, &back, 0, &moment_text(&back), &back)).expect("心跳");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_link_outages WHERE recovered_at IS NOT NULL"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='摆渡链路恢复'"), 1);
    // 之后再断：新的一次中断
    set_last_heartbeat(&fx, &back, 0);
    assert!(check(back + Duration::minutes(timeout + 1)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'"), 2);
}

/// #8 第 4 条：断流恢复后，要等采集端积压导完（最新心跳报 0）且主系统没有排着的导入任务，才补判断流期间的漏检；
/// 补判结果写在中断记录上并留痕，同一次中断只补判一次。
#[test]
fn 断流恢复且积压导完后补判漏检并留痕_积压未清不补判() {
    const BACKLOG_LEFT: i64 = 3;
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    fx.backdate(&fx.device("101-01"), 4);
    let now = factory_now();
    insert_recovered_outage(&fx, &(now - Duration::hours(30)), &now);
    // 恢复后的心跳还报积压：不补判
    set_last_heartbeat(&fx, &now, BACKLOG_LEFT);
    insert_heartbeat(&fx, &(now - Duration::minutes(30)), BACKLOG_LEFT);
    assert!(pg::outages_ready_to_rejudge(&mut client).expect("查").is_empty(), "采集端还有积压：先不补判");
    // 积压导完，但主系统还有排着的导入任务：仍不补判
    insert_heartbeat(&fx, &(now - Duration::minutes(5)), 0);
    crate::worker::queue::enqueue(&mut client, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").expect("排任务");
    assert!(pg::outages_ready_to_rejudge(&mut client).expect("查").is_empty(), "还有导入任务排着：先不补判");
    client.execute("DELETE FROM task_queue", &[]).expect("清任务");
    let frozen = pg::freeze_with_rejudge(&mut client, &now).expect("补判");
    assert!(frozen > 0, "断流期间的漏检冻结下来");
    let detail: String = client.query_one("SELECT rejudge_detail FROM ferry_link_outages", &[]).expect("补判结果").get(0);
    assert!(detail.contains(&format!("冻结漏检结论 {frozen} 条")), "{detail}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='断流后补跑漏检判定'"), 1, "补判留痕");
    assert_eq!(pg::freeze_with_rejudge(&mut client, &now).expect("再跑"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='断流后补跑漏检判定'"), 1, "同一次中断只补判一次");
}

/// #8 第 4 条：断流比默认回看天数还长时，补判往回看到断流开始那天（不止默认回看天数），断流开始之前的不在本次范围。
#[test]
fn 断流超过回看天数_补判回看到断流开始那天() {
    const DAYS_BEYOND_DEFAULT_LOOKBACK: i64 = 5;
    let Some(fx) = pg_fixture() else { return };
    let outage_days = crate::ledger::FREEZE_LOOKBACK_DAYS + DAYS_BEYOND_DEFAULT_LOOKBACK;
    let device = fx.backdate(&fx.device("101-01"), outage_days + 10);
    let now = factory_now();
    let down_since = now - Duration::days(outage_days);
    insert_recovered_outage(&fx, &down_since, &now);
    set_last_heartbeat(&fx, &now, 0);
    insert_heartbeat(&fx, &(now - Duration::minutes(5)), 0);
    let frozen_before = |day: NaiveDate| fx.count(&format!("SELECT COUNT(*) FROM missed_shift_verdicts WHERE device_id={} AND biz_date<'{day}'", device.id));
    let default_first = now.date_naive() - Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS);
    assert!(pg::freeze_with_rejudge(&mut fx.client(), &now).expect("补判") > 0);
    assert!(frozen_before(default_first) > 0, "超出默认回看天数、断流期间的班次也补出结论");
    assert_eq!(frozen_before(down_since.date_naive()), 0, "断流开始之前不在本次补判范围");
}

/// #20 四期：心跳包导入时逐条记进心跳流水（带采集端报的积压条数），工作台的链路曲线与补判条件都靠它。
#[test]
fn 心跳包导入时逐条记账() {
    const REPORTED_BACKLOG: i64 = 2;
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let payload = serde_json::json!({"sent_at": moment_text(&now), "watermark": moment_text(&now), "unpacked_records": REPORTED_BACKLOG});
    write_tx(&mut fx.client(), "心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &payload)).expect("心跳");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM ferry_heartbeats WHERE backlog={REPORTED_BACKLOG}")), 1);
}

/// #21、#35：下发给采集端的配置包——没维护过故障标签就不带（采集端沿用初始默认），补充上报开关默认关；
/// 维护标签、打开开关后配置包带上，并且过得了采集端的字段白名单自检。
#[test]
fn 配置包带标签与开关_过白名单_默认开关关() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let config = config_publish::pg::build_config(&mut client, &factory_now()).expect("配置包");
    assert!(config.fault_tags.is_empty(), "没维护过：不带任何事业部的标签");
    assert!(!config.abnormal_report_enabled.any_enabled(), "补充上报默认关");
    write_tx(&mut client, "标签", |tx| collector_settings::pg::save_division_tags(tx, JJ, "漏油、皮带松", "测试")).expect("库").expect("合规");
    write_tx(&mut client, "开关", |tx| collector_settings::pg::set_abnormal_report(tx, JJ, true, "试点车间开用", "测试")).expect("库").expect("合规");
    let config = config_publish::pg::build_config(&mut client, &factory_now()).expect("配置包");
    assert_eq!(config.fault_tags.len(), 1);
    assert_eq!(config.fault_tags[0].division, JJ);
    assert_eq!(config.fault_tags[0].tags, vec!["漏油".to_string(), "皮带松".to_string()]);
    assert!(config.abnormal_report_enabled.any_enabled());
    check_config_whitelist(&serde_json::to_value(&config).expect("转 JSON")).expect("封包前自检通过");
}
