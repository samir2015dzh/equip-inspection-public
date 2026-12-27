//! 工作台的 PostgreSQL 版（工单 #42）：工作台五张卡（[`build`] 及各卡取数）、免检到期提醒的确认与一键延期、
//! ERP 单号行内补录、摆渡链路告警（心跳记账、断流判定、补判、定时职责）。
//!
//! 口径见上一级 `crate::workbench`：到期换算、提醒判定、各种留痕与通知文字、时钟差、保留期都用上一级的同一份代码
//! （`super::` 的纯函数），这里只换读写库的写法。时刻、日期都是定长文本，按字节序比较即按先后（库的排序规则见 pg::migrate）。
//!
//! 并发口径（写操作规矩三、四、九）：
//!   - 链路中断的「恢复」与补判记录都是条件更新（`WHERE id=$ AND recovered_at IS NULL` / `rejudged_at IS NULL`），看改到几行判断成败——
//!     两条心跳同时到只记一次恢复，两个执行者同时补判只记一次；
//!   - 判链路中断（[`check_link`]）先 `SELECT … FOR UPDATE` 锁住全厂唯一的链路行（记心跳 `ferry_link::pg::record_heartbeat` 也锁这一行），
//!     在锁下再看「超时了没有、有没有未恢复的中断」，两个执行者同时判只开一段，判与心跳也不会交错；
//!   - 免检确认/延期改设备名下的区间行：先锁设备，再按「止期没变、没收口（确认的还要求没确认过）」条件更新，并发只成一个；
//!   - ERP 单号补录：锁设备后再读原值、比较、写，「原值 → 新值」留痕链不乱。

use super::{
    DatedExemption, ExpiringExemption, FerryAndQueue, NOTICE_FERRY_LINK_DOWN, Outage, PUBLISH_AFTER_EXTEND_SUBJECT, SYSTEM_ACTOR, ShiftReminders, Workbench,
    by_duration, confirm_texts, dated_exemption_of, erp_order_input, erp_order_texts, expiring_of, extend_detail, extended_last_day, ferry_and_queue_of,
    heartbeat_cutoff, link_down_notice, link_timed_out, open_event_filter, publish_payload, recovery_detail, rejudge_first_day, rejudge_texts,
    reminders_from_ledger, shift_reminder_span, skew_alarm_of, skew_low_seconds, staff_flag_exclusion, workbench_of,
};
use crate::devices::{Device, EXEMPT_STATUSES};
use crate::pg::{lock_device, update_one, write_tx};
use crate::reporting::EventRow;
use crate::scope::Scope;
use crate::scope::pg::SqlArgs;
use crate::store::now_text;
use crate::store::pg::{audit, notify};
use chrono::NaiveDate;
use ei_core::calendar::{FactoryTime, moment_text};
use postgres::{Client, GenericClient, Transaction};

/// 记一次心跳（导入车道处理心跳包时由 `ferry_link::pg::record_heartbeat` 在同一写事务里调用）：逐条记账；
/// 有未恢复的中断就记恢复（恢复时刻与这次心跳的处理时刻取同一个值）。恢复是条件更新，并发两条心跳只记一次恢复。
pub fn log_heartbeat(tx: &mut Transaction<'_>, sent_at: &FactoryTime, backlog: i64, watermark: &str, now: &FactoryTime) -> anyhow::Result<()> {
    let received = moment_text(now);
    tx.execute(
        "INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES ($1,$2,$3,$4,$5)",
        &[&moment_text(sent_at), &received, &backlog, &watermark, &skew_low_seconds(sent_at, now)],
    )?;
    let outage = tx.query_opt("SELECT id, down_since FROM ferry_link_outages WHERE recovered_at IS NULL ORDER BY id LIMIT 1", &[])?;
    if let Some(row) = outage {
        let (id, down_since): (i64, String) = (row.get(0), row.get(1));
        if update_one(tx, "UPDATE ferry_link_outages SET recovered_at=$1 WHERE id=$2 AND recovered_at IS NULL", &[&received, &id])? {
            audit(tx, SYSTEM_ACTOR, "摆渡链路恢复", &recovery_detail(&down_since))?;
        }
    }
    Ok(())
}

/// 双端时钟偏移告警（#8 第 4 条④）：按最近一次心跳的时钟差下界判断，超过阈值即告警。
pub fn clock_skew_alarm(db: &mut impl GenericClient) -> anyhow::Result<Option<String>> {
    let low: Option<f64> =
        db.query_opt("SELECT skew_low_seconds FROM ferry_heartbeats ORDER BY received_at DESC, id DESC LIMIT 1", &[])?.map(|row| row.get(0));
    Ok(skew_alarm_of(low))
}

/// 清理旧心跳：删掉早于 30 天的心跳记录，但总保留最新一条（时钟比对与链路状态要用）。返回删除条数。
/// 只删心跳流水表、不碰别的行，事务短；由后台定时线程在 `write_tx` 里调用。
pub fn purge_old_heartbeats(tx: &mut Transaction<'_>, now: &FactoryTime) -> anyhow::Result<usize> {
    let deleted = tx.execute(
        "DELETE FROM ferry_heartbeats WHERE received_at < $1 \
         AND id NOT IN (SELECT id FROM ferry_heartbeats ORDER BY received_at DESC, id DESC LIMIT 1)",
        &[&heartbeat_cutoff(now)],
    )?;
    Ok(deleted as usize)
}

// ---------------------------------------------------------------------------------------------
// 一、工作台五张卡与免检到期提醒
// ---------------------------------------------------------------------------------------------

/// SQL 片段：本设备「此刻生效、没被收口、设了止期」的免检区间，
/// 同一设备有更新的生效区间时以最新一条为准（`devices::pg::status_on` 同口径：按 id 倒序取第一条）。`today` 是「今天」参数的占位符（同一个参数用四次）。
fn active_dated_exemption_sql(today: &str) -> String {
    format!(
        "p.first_day <= {today} AND p.last_day IS NOT NULL AND p.last_day >= {today} AND p.closed_at IS NULL \
         AND NOT EXISTS (SELECT 1 FROM device_status_periods q WHERE q.device_id=p.device_id AND q.id>p.id AND q.first_day <= {today} \
         AND (q.last_day IS NULL OR q.last_day >= {today}))"
    )
}

/// ⑤ 即将到期的免检（#12 第 10 条）：此刻生效、设了止期、结束时刻在 24 小时内、设备员还没确认按期恢复的区间。按结束时刻先后排。只读。
pub fn expiring_exemptions(db: &mut impl GenericClient, devices: &[Device], now: &FactoryTime) -> anyhow::Result<Vec<ExpiringExemption>> {
    if devices.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<i64> = devices.iter().map(|d| d.id).collect();
    let statuses: Vec<&str> = EXEMPT_STATUSES.to_vec();
    let sql = format!(
        "SELECT p.id, p.device_id, d.code, d.name, p.status, p.first_day, p.last_day FROM device_status_periods p \
         JOIN devices d ON d.id=p.device_id WHERE p.device_id = ANY($1) AND p.status = ANY($2) \
         AND {} AND p.end_confirmed_at IS NULL AND d.retired_at IS NULL ORDER BY p.last_day, d.code",
        active_dated_exemption_sql("$3")
    );
    let today = now.date_naive().to_string();
    Ok(db
        .query(&sql, &[&ids, &statuses, &today])?
        .iter()
        .filter_map(|row| expiring_of((row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5), row.get(6)), now))
        .collect())
}

/// 到期提醒里两个按钮的操作对象：本设备、此刻生效、还没结束（止期不早于今天）、设了止期的免检区间；否则 None（页面回 404）。只读。
pub fn active_dated_exemption(db: &mut impl GenericClient, device_id: i64, period_id: i64, today: NaiveDate) -> anyhow::Result<Option<DatedExemption>> {
    let sql = format!(
        "SELECT p.id, p.device_id, p.status, p.first_day, p.last_day FROM device_status_periods p WHERE p.id=$1 AND p.device_id=$2 AND {}",
        active_dated_exemption_sql("$3")
    );
    let row = db.query_opt(&sql, &[&period_id, &device_id, &today.to_string()])?;
    Ok(row.and_then(|row| dated_exemption_of((row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))))
}

/// 「按期恢复在用（确认）」（#12 第 10 条）：止期不变，记下谁何时确认过（end_confirmed_by/at），工作台不再提醒；写操作留痕。
/// 到期后次日 00:00 起自动恢复点检（判定引擎按止期判，不需要再改状态）。返回给人看的结果说明。
///
/// 先锁设备，再条件更新：只有「止期仍是页面上看到的那个、没被收口、还没确认过」才记确认人与时刻并留痕；
/// 两人同时点确认（或确认与延期同时点）只成一个，另一个报「已被处理」（重复确认不会再记一次）。
pub fn confirm_exemption_end(tx: &mut Transaction<'_>, period: &DatedExemption, device_code: &str, actor: &str) -> anyhow::Result<String> {
    lock_device(tx, period.device_id)?;
    let changed = update_one(
        tx,
        "UPDATE device_status_periods SET end_confirmed_by=$1, end_confirmed_at=$2 \
         WHERE id=$3 AND device_id=$4 AND last_day=$5 AND closed_at IS NULL AND end_confirmed_at IS NULL",
        &[&actor, &now_text(), &period.id, &period.device_id, &period.last_day.to_string()],
    )?;
    anyhow::ensure!(changed, "这条免检区间已确认过或刚被别人改过（延期、改状态），请刷新后再看");
    let (detail, message) = confirm_texts(period, device_code);
    audit(tx, actor, "确认免检按期结束", &detail)?;
    Ok(message)
}

/// 「一键延期」（#12 第 10 条）：把还没结束的免检区间止期往后推 days 天（只许 EXTEND_DAY_CHOICES），返回新止期。
/// 只动未来：止期本就不早于今天，延长部分全在今天之后，已出结论的班次不受影响（业务规格 第 8 条①「状态变更留痕」、不追溯）；
/// 设定当时的止期 planned_last_day 一并更新（它是「当前这次设定」的止期）；延期后清掉「已确认」，到新止期前 24 小时再提醒。
/// 写操作留痕（原止期 → 新止期），并往导入车道排一条配置重发任务（采集端扫码页显示新止期；不在网页线程里生成配置包）。
///
/// 先锁设备，再条件更新：只有「止期仍是页面上看到的那个、没被收口」才延期——两人同时点延期，只延一次（不会叠成两次），
/// 另一个报「已被处理」。留痕后用 `worker::queue::enqueue_unique` 登记配置重发任务（同对象有未了结的就不重复登记）。
pub fn extend_exemption(tx: &mut Transaction<'_>, period: &DatedExemption, days: i64, device_code: &str, actor: &str) -> anyhow::Result<NaiveDate> {
    let new_last = extended_last_day(period, days)?;
    lock_device(tx, period.device_id)?;
    let changed = update_one(
        tx,
        "UPDATE device_status_periods SET last_day=$1, planned_last_day=$1, end_confirmed_by=NULL, end_confirmed_at=NULL \
         WHERE id=$2 AND device_id=$3 AND last_day=$4 AND closed_at IS NULL",
        &[&new_last.to_string(), &period.id, &period.device_id, &period.last_day.to_string()],
    )?;
    anyhow::ensure!(changed, "这条免检区间刚被别人改过（已延期或已收口），请刷新后再看");
    audit(tx, actor, "免检一键延期", &extend_detail(period, new_last, days, device_code))?;
    request_config_publish(tx, PUBLISH_AFTER_EXTEND_SUBJECT)?;
    Ok(new_last)
}

/// 往导入车道排一条配置重发任务（有未了结的同对象任务就不重复排）。`enqueue_unique` 先拿按（种类, 对象）的事务级咨询锁，
/// 多个执行者同时排也只排一条。在调用方的写事务里调用。
pub fn request_config_publish(tx: &mut Transaction<'_>, subject: &str) -> anyhow::Result<()> {
    use crate::worker::queue::{PRIORITY_NORMAL, enqueue_unique};
    enqueue_unique(tx, crate::config_publish::TASK_PUBLISH_CONFIG, &publish_payload(), PRIORITY_NORMAL, subject)?;
    Ok(())
}

/// ① 待复核标红：(待处理总数, 其中高危数)，按标红所属记录的事业部（记录没有时按设备）过滤，与标红待复核页同口径。只读。
pub fn flag_counts(db: &mut impl GenericClient, scope: &Scope) -> anyhow::Result<(i64, i64)> {
    let mut args = SqlArgs::new();
    let clause = scope.pg_filter("COALESCE(s.division, d.division)", &mut args);
    let sql = format!(
        "SELECT COUNT(*), COUNT(*) FILTER (WHERE f.risk='high') FROM flags f JOIN devices d ON d.id=f.device_id \
         LEFT JOIN submissions s ON s.id=f.submission_id WHERE f.reviewed_at IS NULL{clause}{}",
        staff_flag_exclusion(scope)
    );
    let row = db.query_one(&sql, &args.as_params())?;
    Ok((row.get(0), row.get(1)))
}

/// ② 本班「未按时·待补填」与上一班漏检（业务规格 第 6、7 条：窗口关闭只提醒，本班结束 + 迟交护栏后才判漏检）。只读。
pub fn shift_reminders(db: &mut impl GenericClient, devices: Vec<Device>, now: &FactoryTime) -> anyhow::Result<ShiftReminders> {
    let (first, last) = shift_reminder_span(now);
    let ledger = crate::ledger::pg::load(db, devices, first, last)?;
    Ok(reminders_from_ledger(&ledger, now))
}

/// ③ 进行中的异常事件（不含误报作废与待确认作废），按持续时长从长到短（业务规格 第 4 条）。只读。
pub fn open_events_by_duration(db: &mut impl GenericClient, scope: &Scope, now: &FactoryTime) -> anyhow::Result<Vec<EventRow>> {
    Ok(by_duration(crate::reporting::pg::event_rows(db, scope, &open_event_filter(), now, None)?))
}

/// ④ 摆渡链路与后台队列（#2、#8）：链路中断/未知、采集端积压、主系统队列失败；队列数只给能看队列的角色，用 `worker::queue::stats` 取。只读。
pub fn ferry_and_queue(db: &mut impl GenericClient, now: &FactoryTime, with_queue: bool) -> anyhow::Result<FerryAndQueue> {
    let row = db.query_opt("SELECT last_heartbeat_at, unpacked_records FROM ferry_link WHERE id=1", &[])?.map(|row| (row.get(0), row.get(1)));
    let stats = if with_queue { Some(crate::worker::queue::stats(db)?) } else { None };
    Ok(ferry_and_queue_of(row, now, stats.as_ref()))
}

/// 首页一屏待办（#12 第 9、10 条）：始终按「此刻」算；devices = 当前账号可见的在用设备，scope 同账号范围。只读；要五张卡出自同一快照，调用方可传一个只读的可重复读事务。
pub fn build(db: &mut impl GenericClient, scope: &Scope, devices: Vec<Device>, now: &FactoryTime, with_queue: bool) -> anyhow::Result<Workbench> {
    let (first, last) = shift_reminder_span(now);
    let ledger = crate::ledger::pg::load(db, devices, first, last)?;
    build_from_ledger(db, scope, &ledger, now, with_queue)
}

/// 同 `build`，判定数据由调用方载好（日期须盖住 `shift_reminder_span`）：首页的完成情况也要同一份，只载一次（工单 #70 ③）。
pub fn build_from_ledger(db: &mut impl GenericClient, scope: &Scope, ledger: &crate::ledger::ShiftLedger, now: &FactoryTime, with_queue: bool) -> anyhow::Result<Workbench> {
    let flags = flag_counts(db, scope)?;
    let expiring = expiring_exemptions(db, &ledger.devices, now)?;
    let shifts = reminders_from_ledger(ledger, now);
    let open_events = open_events_by_duration(db, scope, now)?;
    let ferry = ferry_and_queue(db, now, with_queue)?;
    Ok(workbench_of(flags, shifts, open_events, ferry, expiring))
}

// ---------------------------------------------------------------------------------------------
// 二、ERP 单号行内补录
// ---------------------------------------------------------------------------------------------

/// 行内补录 ERP 单号（#12 第 11 条；业务规格 第 4 条：选填，供部门去 ERP 对照核查）：清空 = 删除；有改动才写，留痕「原值 → 新值」（空值写「（空）」）。返回（是否有改动, 保存后的单号, 给人看的说明）。
///
/// 留痕要「原值 → 新值」，所以没有直接调 `events::pg::set_erp_order`（那个留痕只记新值）。
/// 异常事件是设备名下的行：先锁设备，在锁下再读原值、比较、写（规矩三、九），两人同时补录各自的「原值」都是真实的上一个值，
/// 同时填同一个单号只记一次改动。
pub fn save_erp_order(tx: &mut Transaction<'_>, event_id: i64, input: &str, actor: &str) -> anyhow::Result<(bool, String, String)> {
    const SQL: &str = "SELECT e.device_id, d.code, e.item_name, e.erp_order FROM abnormal_events e JOIN devices d ON d.id=e.device_id \
         WHERE e.id=$1 AND e.state<>'retracted'";
    let missing = || anyhow::anyhow!("没有这条异常事件");
    let device_id: i64 = tx.query_opt(SQL, &[&event_id])?.ok_or_else(missing)?.get(0);
    lock_device(tx, device_id)?;
    let row = tx.query_opt(SQL, &[&event_id])?.ok_or_else(missing)?;
    let (code, item_name, old): (String, String, String) = (row.get(1), row.get(2), row.get(3));
    let new = erp_order_input(input);
    if new == old {
        return Ok((false, new, "没有改动".into()));
    }
    tx.execute("UPDATE abnormal_events SET erp_order=$1 WHERE id=$2", &[&new, &event_id])?;
    let (detail, message) = erp_order_texts(event_id, &code, &item_name, &old, &new);
    audit(tx, actor, "补录 ERP 单号", &detail)?;
    Ok((true, new, message))
}

// ---------------------------------------------------------------------------------------------
// 三、摆渡链路告警
// ---------------------------------------------------------------------------------------------

/// 判链路中断或持续提醒前的只读预查（不占锁）：
/// - 最近一次心跳已超时且没有未恢复的中断 → true（需开段并首次告警）；
/// - 已有未恢复的中断且距上次提醒（或首次检出）已满 `FERRY_OUTAGE_REMIND_HOURS`（默认 24 小时）→ true（需发持续提醒，#30①）；
/// 平常的轮次返回 false，一个写事务也不开。
pub fn link_down_suspected(db: &mut impl GenericClient, now: &FactoryTime) -> anyhow::Result<bool> {
    let last: Option<String> = db.query_opt("SELECT last_heartbeat_at FROM ferry_link WHERE id=1", &[])?.and_then(|row| row.get(0));
    if last.as_deref().and_then(|text| link_timed_out(text, now)).is_none() {
        return Ok(false);
    }
    let open = db.query_opt(
        "SELECT detected_at, last_reminded_at FROM ferry_link_outages WHERE recovered_at IS NULL ORDER BY id LIMIT 1",
        &[],
    )?;
    match open {
        None => Ok(true),
        Some(row) => {
            let detected_at: String = row.get(0);
            let last_reminded_at: Option<String> = row.get(1);
            Ok(super::outage_reminder_due(&detected_at, last_reminded_at.as_deref(), now))
        }
    }
}

/// 后台定时调用：超时没收到心跳就记一条链路中断、发系统内通知「摆渡链路中断」并留痕；每次中断只记一次
/// （有未恢复的中断不再记；通知按最后一次心跳时刻去重），从没收到过心跳不判；
/// 若已有未恢复的中断且距上次提醒满 24 小时（#30①），按条件更新记下 `last_reminded_at`/`remind_count` 并再发一条持续提醒。
/// 返回本次是否发出了中断告警或持续提醒。
///
/// 先 `SELECT … FOR UPDATE` 锁住链路行（全厂唯一一行，记心跳也锁它），在锁下重读最后心跳时刻、再查有没有未恢复的中断，
/// 两个执行者同时判只开一段、同时到点提醒只发一次；心跳与判中断排队，不会出现「刚收到心跳又判中断」。
pub fn check_link(tx: &mut Transaction<'_>, now: &FactoryTime) -> anyhow::Result<bool> {
    let last: Option<String> = tx.query_opt("SELECT last_heartbeat_at FROM ferry_link WHERE id=1 FOR UPDATE", &[])?.and_then(|row| row.get(0));
    let Some(last_text) = last else { return Ok(false) };
    let Some((last_at, timeout)) = link_timed_out(&last_text, now) else { return Ok(false) };
    let open = tx.query_opt(
        "SELECT id, down_since, detected_at, last_reminded_at, remind_count FROM ferry_link_outages WHERE recovered_at IS NULL ORDER BY id LIMIT 1",
        &[],
    )?;
    if let Some(row) = open {
        let (id, down_since, detected_at, last_reminded_at, remind_count): (i64, String, String, Option<String>, i64) =
            (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
        if !super::outage_reminder_due(&detected_at, last_reminded_at.as_deref(), now) {
            return Ok(false);
        }
        let next_count = remind_count + 1;
        let updated = update_one(
            tx,
            "UPDATE ferry_link_outages SET last_reminded_at=$1, remind_count=$2 WHERE id=$3 AND recovered_at IS NULL AND remind_count=$4",
            &[&moment_text(now), &next_count, &id, &remind_count],
        )?;
        if !updated {
            return Ok(false);
        }
        let notice = super::link_down_reminder_notice(&down_since, now, next_count);
        notify(tx, NOTICE_FERRY_LINK_DOWN, "摆渡链路持续中断提醒", &notice.body, None, None, Some(&notice.dedupe_key))?;
        audit(tx, SYSTEM_ACTOR, "摆渡链路中断持续提醒", &notice.audit_detail)?;
        return Ok(true);
    }
    tx.execute("INSERT INTO ferry_link_outages(down_since, detected_at) VALUES ($1,$2)", &[&last_text, &moment_text(now)])?;
    let notice = link_down_notice(&last_text, &last_at, timeout);
    notify(tx, NOTICE_FERRY_LINK_DOWN, "摆渡链路中断", &notice.body, None, None, Some(&notice.dedupe_key))?;
    audit(tx, SYSTEM_ACTOR, "摆渡链路中断", &notice.audit_detail)?;
    Ok(true)
}

/// 主系统队列里还有没了结的摆渡导入任务。失败待重试的也算（工单 #64）：它的包还没入账，这时补判漏检、出封账版都为时过早。只读。
pub(crate) fn import_tasks_waiting(db: &mut impl GenericClient) -> anyhow::Result<bool> {
    Ok(db
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM task_queue WHERE kind=$1 AND state IN ('pending','running','failed'))",
            &[&crate::ferry_import::TASK_IMPORT_PACKAGE],
        )?
        .get(0))
}

/// 可以补判的中断（#8 第 4 条）：已恢复、还没补判，且恢复之后收到的最新心跳报采集端已无积压、主系统没有排着的导入任务
/// （积压全部导入完）。补判本身就是一次漏检冻结（`ledger::pg::freeze_missed_shifts_since`，往回看到断流开始那天）。只读。
pub fn outages_ready_to_rejudge(db: &mut impl GenericClient) -> anyhow::Result<Vec<Outage>> {
    if import_tasks_waiting(db)? {
        return Ok(Vec::new());
    }
    Ok(db
        .query(
            "SELECT o.id, o.down_since FROM ferry_link_outages o WHERE o.recovered_at IS NOT NULL AND o.rejudged_at IS NULL \
             AND (SELECT h.backlog FROM ferry_heartbeats h WHERE h.received_at >= o.recovered_at \
                  ORDER BY h.received_at DESC, h.id DESC LIMIT 1)=0 ORDER BY o.id",
            &[],
        )?
        .iter()
        .map(|row| Outage { id: row.get(0), down_since: row.get(1) })
        .collect())
}

/// 记下补判结果并留痕「断流后补跑漏检判定」。条件更新（`rejudged_at IS NULL`）：
/// 两个执行者同时补判同一次中断，只有一个记得上、只留一条痕。返回这次是否记上了。
pub fn mark_rejudged(tx: &mut Transaction<'_>, outage: &Outage, frozen: usize) -> anyhow::Result<bool> {
    let (detail, audit_detail) = rejudge_texts(outage, frozen);
    let changed = update_one(
        tx,
        "UPDATE ferry_link_outages SET rejudged_at=$1, rejudge_detail=$2 WHERE id=$3 AND rejudged_at IS NULL",
        &[&now_text(), &detail, &outage.id],
    )?;
    if changed {
        audit(tx, SYSTEM_ACTOR, "断流后补跑漏检判定", &audit_detail)?;
    }
    Ok(changed)
}

/// 漏检冻结（含断流恢复后的补判）：先找出可以补判的中断，再冻结一轮，把这一轮的冻结条数记到这些中断上并留痕；返回冻结条数。
/// 有可补判的中断时，往回看到其中最早的断流开始那天（#8 第 4 条：
/// 断流再久，期间到点的班次也都要补出结论），否则只看默认的 FREEZE_LOOKBACK_DAYS 天。
///
/// 冻结与补判记录不在同一个写事务里：冻结调 `ledger::pg::freeze_missed_shifts_since`，
/// 它自己按设备分小批、每批一个短写事务（所以本函数收连接、**不能放在别的写事务里**），冻结全部完成后再另开一个短事务
/// 用条件更新记补判（[`mark_rejudged`]）。这样拆开不会出错：冻结本身幂等（`ON CONFLICT DO NOTHING`，重跑不多冻），
/// 补判记录若没记上（进程中途退出、事务失败），中断仍是「已恢复、未补判」，下一轮会再补判一次并记上，结论不重复；
/// 两个执行者同时跑，补判记录只记一次（记下的冻结条数是记上那一方这一轮冻结的条数）。
pub fn freeze_with_rejudge(client: &mut Client, now: &FactoryTime) -> anyhow::Result<usize> {
    let ready = outages_ready_to_rejudge(client)?;
    let frozen = crate::ledger::pg::freeze_missed_shifts_since(client, now, rejudge_first_day(&ready))?;
    if !ready.is_empty() {
        write_tx(client, "断流补判记录", |tx| {
            for outage in &ready {
                mark_rejudged(tx, outage, frozen)?;
            }
            Ok(())
        })?;
    }
    Ok(frozen)
}

/// 后台定时线程的链路告警一轮：判链路中断、清理旧心跳。
/// 事务外先只读预查（[`link_down_suspected`]），要判中断时才开一个短写事务；清理旧心跳另一个短写事务。收连接，自己开事务。
pub fn link_duties(client: &mut Client, now: &FactoryTime) -> anyhow::Result<()> {
    if link_down_suspected(client, now)? && write_tx(client, "判摆渡链路中断", |tx| check_link(tx, now))? {
        tracing::warn!("[定时] 摆渡链路中断：超时没收到采集端心跳");
    }
    write_tx(client, "清理旧心跳", |tx| purge_old_heartbeats(tx, now))?;
    Ok(())
}

#[cfg(test)]
mod tests;
