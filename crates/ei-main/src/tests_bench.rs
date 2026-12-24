//! #20 三期「工作台」块测试：设备员一屏待办（#12 第 9 条）、长期免检到期提醒与确认/延期（#12 第 10 条）、
//! 异常清单 ERP 单号行内补录与筛选导出审计（#12 第 11 条）、摆渡「立即导入」与 /queue.json、链路中断通知去重、
//! 断流恢复补判、双端时钟偏移告警与旧心跳清理（#8 第 4 条）。
//!
//! 时间口径：到期窗口、链路超时、时钟差都用显式时刻（钉住 now）断言，不依赖本机时区与当前钟点；
//! 经页面的动作只用「止期 = 今天」这种对任意钟点都成立的设定（结束时刻 = 明天 00:00，必在 24 小时内）。

use crate::tests::{GATEWAY_SECRET, Fixture, fixture};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::workbench::{self, EventListFilter};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{at, factory_now, moment_text, shift_of};
use tower::ServiceExt;

const CSRF: &str = "abcdefabcdefabcdef";

/// 给设备设一个免检区间（直接写库，与 devices::set_status 同口径），返回区间编号。
fn set_exemption(fx: &Fixture, device_id: i64, status: &str, first_day: NaiveDate, last_day: Option<NaiveDate>) -> i64 {
    crate::devices::set_status(&fx.connection, device_id, status, first_day, last_day, "测试", "测试").expect("设状态");
    // set_status 之后还写了留痕，last_insert_rowid 不是区间编号：取本设备最新一条区间
    fx.connection.query_row("SELECT MAX(id) FROM device_status_periods WHERE device_id=?", [device_id], |row| row.get(0)).expect("区间")
}

/// 同 [`set_exemption`]（PostgreSQL 夹具版）：先锁设备再设状态（与正式写路径同口径），返回区间编号。
fn pg_set_exemption(fx: &PgFixture, device_id: i64, status: &str, first_day: NaiveDate, last_day: Option<NaiveDate>) -> i64 {
    let mut client = fx.client();
    crate::pg::write_tx(&mut client, "设状态", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        crate::devices::pg::set_status(tx, device_id, status, first_day, last_day, "测试", "测试")
    })
    .expect("设状态");
    client.query_one("SELECT MAX(id) FROM device_status_periods WHERE device_id=$1", &[&device_id]).expect("区间").get(0)
}

/// 以页内脚本同样的方式发一次后台请求（带 X-Requested-With: fetch），返回（状态码, JSON）。同步函数，同 `pg_visit` 的写法。
fn pg_fetch_post(fx: &PgFixture, user: &str, path: &str, form: &str) -> (StatusCode, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("Remote-User", user)
        .header("X-Auth-Gateway-Secret", GATEWAY_SECRET)
        .header("Cookie", format!("ei_csrf={CSRF}"))
        .header("X-Requested-With", "fetch")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .expect("请求");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let text = crate::web::body_text(response).await;
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    })
}

/// 造一条进行中的异常事件（经导入，与真实链路同一入口），返回事件编号。
fn pg_open_event(fx: &PgFixture, code: &str, uuid: &str, days_ago: i64) -> i64 {
    let device = fx.backdate(&fx.device(code), days_ago + 2);
    let item = pg_first_item_name(fx, &device);
    let day = factory_now().date_naive() - Duration::days(days_ago);
    let received = ei_core::calendar::shift_times(day, ei_core::calendar::Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&pg_submission(fx, &device, uuid, day, ei_core::calendar::Shift::Early, received, &[&item]));
    fx.client()
        .query_one("SELECT id FROM abnormal_events WHERE device_id=$1 AND state='open' ORDER BY id DESC LIMIT 1", &[&device.id])
        .expect("事件")
        .get(0)
}

/// 按筛选取异常事件行（PostgreSQL 版取数 + 同一份筛选口径 `EventListFilter::keeps`）。
fn pg_filtered_rows(fx: &PgFixture, filter: &EventListFilter, scope: &crate::scope::Scope, now: &ei_core::calendar::FactoryTime) -> Vec<i64> {
    crate::reporting::pg::event_rows(&mut fx.client(), scope, &filter.base_filter(true), now)
        .expect("取数")
        .into_iter()
        .filter(|row| filter.keeps(row))
        .map(|row| row.id)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 工作台五张卡（#12 第 9 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 工作台五卡数据按事业部范围_进行中异常按持续时长倒序() {
    let Some(fx) = pg_fixture() else { return };
    let jj_old = pg_open_event(&fx, "101-01", "uuid-bench-ev-1", 3);
    let jj_new = pg_open_event(&fx, "101-02", "uuid-bench-ev-2", 1);
    pg_open_event(&fx, "201-01", "uuid-bench-ev-3", 2);
    let jj = fx.device("101-01");
    let zp = fx.device("201-01");
    // 标红：导入时自带的不动（先记底数），再造精密加工一条高危一条中危、重型装配一条高危、一条已复核（不计）
    let jj_scope = crate::scope::Scope::divisions(vec!["精密加工事业部".into()]);
    let whole_scope = crate::scope::Scope::whole_factory();
    let mut client = fx.client();
    let (jj_base, jj_base_high) = workbench::pg::flag_counts(&mut client, &jj_scope).expect("底数");
    let (all_base, all_base_high) = workbench::pg::flag_counts(&mut client, &whole_scope).expect("底数");
    for (device_id, risk, reviewed) in [(jj.id, "high", false), (jj.id, "medium", false), (zp.id, "high", false), (jj.id, "high", true)] {
        client
            .execute(
                "INSERT INTO flags(submission_id, device_id, kind, detail, created_at, risk, reviewed_at) VALUES (0,$1,$2,$3,$4,$5,$6)",
                &[&device_id, &"测试标红", &"测试", &moment_text(&factory_now()), &risk, &reviewed.then(|| moment_text(&factory_now()))],
            )
            .expect("标红");
    }
    let now = factory_now();
    let devices = crate::reporting::pg::visible_devices(&mut client, &jj_scope).expect("设备");
    let board = workbench::pg::build(&mut client, &jj_scope, devices, &now, false).expect("工作台");
    assert_eq!((board.flags_total - jj_base, board.flags_high - jj_base_high), (2, 1), "设备员只计本事业部未复核的标红，高危单独突出");
    assert_eq!(board.open_event_total, 2, "只计本事业部进行中的异常");
    assert_eq!(board.open_events.iter().map(|e| e.id).collect::<Vec<_>>(), vec![jj_old, jj_new], "按持续时长从长到短");
    assert!(board.ferry.waiting.is_none(), "看不了队列的角色不给队列数");
    assert!(board.ferry.problems.iter().any(|p| p.contains("还没收到过采集端心跳")));
    let whole_devices = crate::reporting::pg::visible_devices(&mut client, &whole_scope).expect("设备");
    let whole = workbench::pg::build(&mut client, &whole_scope, whole_devices, &now, true).expect("工作台");
    assert_eq!((whole.flags_total - all_base, whole.flags_high - all_base_high, whole.open_event_total), (3, 2, 3), "设备部门/管理员看全厂");
    assert!(whole.ferry.waiting.is_some());

    // 页面：首页出现五张卡，进行中异常卡直达「只看进行中」；设备员看不到别的事业部的异常
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/", None, None);
    assert_eq!(status, StatusCode::OK);
    for card in ["todo-flags", "todo-shifts", "todo-events", "todo-ferry", "todo-expiring", "今日完成情况"] {
        assert!(page.contains(card), "首页缺 {card}");
    }
    assert!(page.contains(r#"href="/events?state=open""#), "进行中异常卡直达「只看进行中」");
    assert!(page.contains(&format!("其中高危 {} 条", jj_base_high + 1)));
    assert!(page.contains("101-01") && !page.contains("201-01 "), "设备员的工作台只列本事业部");
}

#[test]
fn 本班未按时与上一班漏检_钉住时刻() {
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 5);
    let day = factory_now().date_naive() - Duration::days(1);
    // 钉在昨天中班开始后很久（窗口已过、本班还没结束）：本班「未按时·待补填」，上一班（早班）已过迟交护栏判漏检
    let times = ei_core::calendar::shift_times(day, ei_core::calendar::Shift::Mid);
    let now = times.ends_at - Duration::minutes(1);
    assert_eq!(shift_of(&now), (day, ei_core::calendar::Shift::Mid));
    let reminders = workbench::shift_reminders(&fx.connection, vec![device.clone()], &now).expect("提醒");
    assert_eq!(reminders.late.iter().map(|d| d.id).collect::<Vec<_>>(), vec![device.id], "本班窗口已过仍未填");
    assert_eq!(reminders.missing.iter().map(|d| d.id).collect::<Vec<_>>(), vec![device.id], "上一班漏检");
    assert!(reminders.current_label.ends_with("中班") && reminders.previous_label.ends_with("早班"));
}

// ---------------------------------------------------------------------------------------------
// 长期免检到期提醒（#12 第 10 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 免检到期前24小时才提醒_长期免检不提醒_确认后不再提醒() {
    let fx = fixture();
    let dated = fx.device("101-01");
    let open_ended = fx.device("101-02");
    let last_day = NaiveDate::from_ymd_opt(2030, 6, 10).expect("日期");
    let first_day = last_day - Duration::days(20);
    let period_id = set_exemption(&fx, dated.id, "闲置", first_day, Some(last_day));
    set_exemption(&fx, open_ended.id, "封存", first_day, None);
    let devices = vec![dated.clone(), open_ended.clone()];
    let ends_at = at(last_day + Duration::days(1), NaiveTime::MIN);
    assert_eq!(workbench::exemption_ends_at(last_day), ends_at, "止期次日 00:00 恢复考核");
    let expiring = |now| workbench::expiring_exemptions(&fx.connection, &devices, &now).expect("提醒");
    assert!(expiring(ends_at - Duration::hours(25)).is_empty(), "距结束 25 小时：还不提醒");
    let inside = expiring(ends_at - Duration::hours(23));
    assert_eq!(inside.len(), 1, "距结束 23 小时：提醒，且没设止期的长期免检不提醒");
    assert_eq!((inside[0].period_id, inside[0].hours_left, inside[0].ends_at.as_str()), (period_id, 23, "06-11 00:00"));
    assert_eq!(expiring(ends_at - Duration::hours(24)).len(), 1, "恰好 24 小时：进提醒");
    assert!(expiring(ends_at).is_empty(), "已到结束时刻：不再提醒（已自动恢复考核）");
    // 确认按期恢复后不再提醒；同一设备改回在用（区间收口）也不提醒
    let period = workbench::active_dated_exemption(&fx.connection, dated.id, period_id, last_day).expect("查").expect("有");
    workbench::confirm_exemption_end(&fx.connection, &period, &dated.code, "测试员").expect("确认");
    assert!(expiring(ends_at - Duration::hours(2)).is_empty(), "已确认：不再提醒");
}

#[test]
fn 到期提醒行上确认与一键延期_留痕_延期触发配置重发_越权404() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    let period_id = pg_set_exemption(&fx, device.id, "停运", today - Duration::days(3), Some(today));
    let (_, home) = pg_visit(&fx, Some("staff_jj"), "GET", "/", None, None);
    assert!(home.contains("expiring-exemptions") && home.contains(&format!("/status-periods/{period_id}/extend")), "止期是今天：工作台提醒并给出延期按钮");

    let base = format!("/devices/{}/status-periods/{period_id}", device.id);
    // 别的事业部设备员：404；没有设状态权限：403
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("{base}/extend"), Some(&format!("days=3&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::NOT_FOUND);
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=5&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("延期天数不对"), "只许 1/3/7 天，结果当场提示");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=3&csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    let new_last = today + Duration::days(3);
    assert!(body.contains(&format!("延期 3 天，至 {new_last}")), "延期结果当场提示");
    let row = fx.client().query_one("SELECT last_day, planned_last_day FROM device_status_periods WHERE id=$1", &[&period_id]).expect("区间");
    let (last_day, planned): (String, String) = (row.get(0), row.get(1));
    assert_eq!((last_day.as_str(), planned.as_str()), (new_last.to_string().as_str(), new_last.to_string().as_str()));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='免检一键延期' AND detail LIKE '%{today} → {new_last}%'")), 1, "留痕原止期 → 新止期");
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='publish_config' AND state='pending'"), 1, "延期排了一条配置重发任务（导入车道做）");

    // 确认按期恢复：记确认人与时刻、留痕；之后不再提醒（新止期还在 24 小时外，提醒本就消失；这里直接查列）
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/confirm-end"), Some(&format!("csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("次日 00:00 起恢复点检（已确认）"), "{}", body.chars().take(400).collect::<String>());
    let confirmed: Option<String> =
        fx.client().query_one("SELECT end_confirmed_by FROM device_status_periods WHERE id=$1", &[&period_id]).expect("列").get(0);
    assert!(confirmed.is_some_and(|who| who.contains("staff_jj")));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='确认免检按期结束'"), 1);
    // 再点一次确认（两人先后点）：条件更新没改到，当场提示已被处理，不重复留痕
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/confirm-end"), Some(&format!("csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("没有确认") && body.contains("已确认过"), "{}", body.chars().take(400).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='确认免检按期结束'"), 1);
    // 已收口（改回在用）的区间不能再操作
    pg_set_exemption(&fx, device.id, "在用", today, None);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=1&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------------------------
// 异常清单 ERP 单号行内补录、筛选与导出审计（#12 第 11 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn erp单号行内补录_回json_留痕原值到新值_清空即删除_越权404() {
    let Some(fx) = pg_fixture() else { return };
    let event_id = pg_open_event(&fx, "101-01", "uuid-bench-erp-1", 1);
    let path = format!("/events/{event_id}/erp?erp=empty");
    let (status, reply) = pg_fetch_post(&fx, "staff_jj", &path, &format!("erp_order=+WX-2026-001+&csrf_token={CSRF}"));
    assert_eq!(status, StatusCode::OK);
    assert_eq!((reply["ok"].as_bool(), reply["erp_order"].as_str()), (Some(true), Some("WX-2026-001")), "{reply}");
    assert!(reply["message"].as_str().unwrap_or_default().contains("已保存 101-01"));
    let (_, reply) = pg_fetch_post(&fx, "staff_jj", &path, &format!("erp_order=WX-2026-002&csrf_token={CSRF}"));
    assert_eq!(reply["erp_order"], "WX-2026-002");
    let (_, reply) = pg_fetch_post(&fx, "staff_jj", &path, &format!("erp_order=WX-2026-002&csrf_token={CSRF}"));
    assert_eq!(reply["message"], "没有改动");
    let (_, reply) = pg_fetch_post(&fx, "staff_jj", &path, &format!("erp_order=&csrf_token={CSRF}"));
    assert!(reply["message"].as_str().unwrap_or_default().contains("已清空"), "清空回车 = 删除");
    let trail: Vec<String> =
        fx.client().query("SELECT detail FROM audit_log WHERE action='补录 ERP 单号' ORDER BY id", &[]).expect("查").iter().map(|row| row.get(0)).collect();
    assert_eq!(trail.len(), 3, "没改动不留痕");
    assert!(trail[0].ends_with("（空） → WX-2026-001") && trail[1].ends_with("WX-2026-001 → WX-2026-002") && trail[2].ends_with("WX-2026-002 → （空）"), "{trail:?}");
    // 越权：别的事业部 404（JSON），没有维护权限的账号 403
    let (status, reply) = pg_fetch_post(&fx, "staff_zp", &path, &format!("erp_order=X&csrf_token={CSRF}"));
    assert_eq!((status, reply["ok"].as_bool()), (StatusCode::NOT_FOUND, Some(false)));
    // 没有脚本时整页提交：回到原筛选下的清单，顶部提示
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("erp_order=WX-9&csrf_token={CSRF}")), Some(CSRF));
    // 先看库里落了（结果页是异常事件页，归 pages.rs）
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE erp_order='WX-9'"), 1);
    assert!(page.contains("已保存 101-01") && page.contains("筛选：未填 ERP 单号"), "整页提交保留筛选并当场提示");
}

#[test]
fn 异常清单按单号状态持续天数筛选_导出沿用筛选并写进审计范围() {
    let Some(fx) = pg_fixture() else { return };
    let long = pg_open_event(&fx, "101-01", "uuid-bench-f-1", 4);
    let short = pg_open_event(&fx, "101-02", "uuid-bench-f-2", 0);
    crate::pg::write_tx(&mut fx.client(), "补录", |tx| workbench::pg::save_erp_order(tx, long, "WX-1", "测试")).expect("补录");
    let now = factory_now();
    let scope = crate::scope::Scope::whole_factory();
    let ids = |query: &[(&str, &str)]| -> Vec<i64> {
        let filter = EventListFilter::from_query(|key| query.iter().find(|(k, _)| *k == key).map(|(_, v)| v.to_string()));
        pg_filtered_rows(&fx, &filter, &scope, &now)
    };
    assert_eq!(ids(&[("erp", "filled")]), vec![long]);
    assert_eq!(ids(&[("erp", "empty")]), vec![short]);
    assert_eq!(ids(&[("min_days", "3")]), vec![long], "持续超过 3 天");
    assert!(ids(&[("state", "closed")]).is_empty());
    assert_eq!(ids(&[("erp", "bogus"), ("min_days", "-2")]).len(), 2, "不认识的值按「全部」");
    let filter = EventListFilter { erp: "empty".into(), state: "open".into(), min_days: 2 };
    assert_eq!(filter.text(), "未填 ERP 单号、进行中、持续超过 2 天");
    assert_eq!(filter.query_string(), "erp=empty&state=open&min_days=2");

    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/events?erp=empty", None, None);
    assert!(page.contains("101-02") && !page.contains(">101-01<"), "页面按「未填单号」筛选");
    assert!(page.contains(r#"href="/events.xlsx?erp=empty""#), "导出链接沿用筛选");
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/events.xlsx?erp=filled&min_days=3", None, None);
    assert_eq!(status, StatusCode::OK);
    let row = fx.client().query_one("SELECT kind, scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (kind, scope_text, rows): (String, String, i64) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(kind, crate::audit_trail::EXPORT_ABNORMAL);
    assert!(scope_text.contains("全厂") && scope_text.contains("已填 ERP 单号、持续超过 3 天"), "{scope_text}");
    assert_eq!(rows, 1, "导出条数按筛选后的");
}

#[test]
fn 异常清单导出不含误报作废_页面照列并标误报作废() {
    // 同 Python views_review.abnormal（页面 include_voided 默认含）与 abnormal_export（include_voided=False），#4 第 6 条①
    let Some(fx) = pg_fixture() else { return };
    let kept = pg_open_event(&fx, "101-01", "uuid-bench-v-1", 1);
    let voided = pg_open_event(&fx, "101-02", "uuid-bench-v-2", 1);
    fx.client().execute("UPDATE abnormal_events SET void_state='voided', void_note='误填' WHERE id=$1", &[&voided]).expect("作废");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/events", None, None);
    assert!(page.contains("101-01") && page.contains("101-02") && page.contains("误报作废"), "页面照列误报作废并标出");
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/events.xlsx", None, None);
    assert_eq!(status, StatusCode::OK);
    let row = fx.client().query_one("SELECT scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (scope_text, rows): (String, i64) = (row.get(0), row.get(1));
    assert!(scope_text.contains("未作废异常事件"), "{scope_text}");
    assert_eq!(rows, 1, "误报作废的 {voided} 不计入，只导出 {kept}");
}

// ---------------------------------------------------------------------------------------------
// 监控补齐：立即导入、/queue.json（#2）
// ---------------------------------------------------------------------------------------------

#[test]
fn 立即导入只把收件箱的包排进导入车道_queue_json() {
    let Some(fx) = pg_fixture() else { return };
    let (_, filename, data) = ei_core::ferry_package::build_package(
        ei_core::ferry_package::Kind::Batch,
        &serde_json::json!({"records": []}),
        &fx.config.passphrase,
        chrono::Utc::now(),
    );
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/ferry/import-now", Some(&format!("csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已收件 1 个新包"), "结果当场提示");
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='import_package' AND state='pending'"), 1, "排进导入车道");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_imports"), 0, "网页请求里不做导入");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/ferry/import-now", Some(&format!("csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("已收件 0 个新包"), "已登记的包不重复排");

    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/queue.json", None, None).0, StatusCode::FORBIDDEN);
    let (status, text) = pg_visit(&fx, Some("it_admin"), "GET", "/queue.json", None, None);
    assert_eq!(status, StatusCode::OK);
    let json: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(json["pending"], 1);
    assert!(json["imported_records"].is_number() && json["unprocessed_photos"].is_number() && json["imported_packages"].is_number(), "{json}");
}

// ---------------------------------------------------------------------------------------------
// 摆渡链路告警（#8 第 4 条）
// ---------------------------------------------------------------------------------------------

/// 把链路状态行写成「最近一次心跳在 last」。
fn set_last_heartbeat(fx: &Fixture, last: &ei_core::calendar::FactoryTime, backlog: i64) {
    fx.connection
        .execute(
            "INSERT INTO ferry_link(id, last_heartbeat_at, collector_sent_at, watermark, unpacked_records) VALUES (1,?1,?1,?1,?2) \
             ON CONFLICT(id) DO UPDATE SET last_heartbeat_at=?1, collector_sent_at=?1, watermark=?1, unpacked_records=?2",
            rusqlite::params![moment_text(last), backlog],
        )
        .expect("链路行");
}

#[test]
fn 链路中断只记一次通知去重_收到心跳记恢复_再断另记() {
    let fx = fixture();
    let last = at(NaiveDate::from_ymd_opt(2030, 3, 1).expect("日期"), NaiveTime::from_hms_opt(8, 0, 0).expect("时刻"));
    assert!(!workbench::check_link(&fx.connection, &last).expect("判"), "从没收到过心跳：不判中断");
    set_last_heartbeat(&fx, &last, 0);
    let timeout = crate::ferry_link::heartbeat_timeout_minutes();
    assert!(!workbench::check_link(&fx.connection, &(last + Duration::minutes(timeout))).expect("判"), "没超时不判");
    let later = last + Duration::minutes(timeout + 5);
    assert!(workbench::check_link(&fx.connection, &later).expect("判"), "超时判中断");
    assert!(!workbench::check_link(&fx.connection, &(later + Duration::minutes(30))).expect("判"), "同一次中断不重复记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'"), 1, "通知去重");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_link_outages WHERE recovered_at IS NULL"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='摆渡链路中断'"), 1);
    // 收到心跳：记恢复并留痕
    let back = later + Duration::minutes(60);
    workbench::log_heartbeat(&fx.connection, &back, 0, &moment_text(&back), &back).expect("心跳");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_link_outages WHERE recovered_at IS NOT NULL"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='摆渡链路恢复'"), 1);
    // 之后再断：是新的一次中断，另记一条、另发一条通知
    set_last_heartbeat(&fx, &back, 0);
    assert!(workbench::check_link(&fx.connection, &(back + Duration::minutes(timeout + 1))).expect("判"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='摆渡链路中断'"), 2);
}

#[test]
fn 断流恢复且积压导完后补判漏检并留痕_积压未清不补判() {
    let fx = fixture();
    fx.backdate(&fx.device("101-01"), 4);
    let now = factory_now();
    let down_since = moment_text(&(now - Duration::hours(30)));
    fx.connection
        .execute("INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES (?,?,?)", rusqlite::params![down_since, down_since, moment_text(&(now - Duration::hours(1)))])
        .expect("中断");
    // 恢复后的心跳还报积压：不补判
    set_last_heartbeat(&fx, &now, 3);
    fx.connection
        .execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,3,?1,0)", [moment_text(&(now - Duration::minutes(30)))])
        .expect("心跳");
    assert!(workbench::outages_ready_to_rejudge(&fx.connection).expect("查").is_empty(), "采集端还有积压：先不补判");
    // 积压导完（最新心跳报 0）、主系统没有排着的导入任务：补判
    fx.connection
        .execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,0,?1,0)", [moment_text(&(now - Duration::minutes(5)))])
        .expect("心跳");
    ei_core::task_queue::enqueue(&fx.connection, crate::ferry_import::TASK_IMPORT_PACKAGE, &serde_json::json!({}), 10, "包").expect("排任务");
    assert!(workbench::outages_ready_to_rejudge(&fx.connection).expect("查").is_empty(), "还有导入任务排着：先不补判");
    fx.connection.execute("DELETE FROM task_queue", []).expect("清任务");
    let frozen = workbench::freeze_with_rejudge(&fx.connection, &now).expect("补判");
    assert!(frozen > 0, "断流期间的漏检冻结下来");
    let detail: String = fx.connection.query_row("SELECT rejudge_detail FROM ferry_link_outages", [], |row| row.get(0)).expect("补判结果");
    assert!(detail.contains(&format!("冻结漏检结论 {frozen} 条")));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='断流后补跑漏检判定'"), 1, "补判留痕");
    assert_eq!(workbench::freeze_with_rejudge(&fx.connection, &now).expect("再跑"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='断流后补跑漏检判定'"), 1, "同一次中断只补判一次");
}

#[test]
fn 断流超过回看天数_补判回看到断流开始那天() {
    // 同 Python worker.run_missed_freeze：补判往回看到断流开始那天（与默认 FREEZE_LOOKBACK_DAYS 天前取较早的），#8 第 4 条
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-01"), 20);
    let now = factory_now();
    let outage_days = crate::ledger::FREEZE_LOOKBACK_DAYS + 5;
    let down_since = now - Duration::days(outage_days);
    let down_day = down_since.date_naive();
    fx.connection
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES (?1,?1,?2)",
            rusqlite::params![moment_text(&down_since), moment_text(&(now - Duration::hours(1)))],
        )
        .expect("中断");
    set_last_heartbeat(&fx, &now, 0);
    fx.connection
        .execute("INSERT INTO ferry_heartbeats(sent_at, received_at, backlog, watermark, skew_low_seconds) VALUES (?1,?1,0,?1,0)", [moment_text(&(now - Duration::minutes(5)))])
        .expect("心跳");
    let frozen_before = |day: NaiveDate| {
        fx.count(&format!("SELECT COUNT(*) FROM missed_shift_verdicts WHERE device_id={} AND biz_date<'{day}'", device.id))
    };
    let default_first = now.date_naive() - Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS);
    assert!(workbench::freeze_with_rejudge(&fx.connection, &now).expect("补判") > 0);
    assert!(frozen_before(default_first) > 0, "超出默认回看天数、断流期间的班次也补出结论");
    assert_eq!(frozen_before(down_day), 0, "断流开始之前不在本次补判范围");
}

#[test]
fn 双端时钟偏移超阈值告警_摆渡延迟不误报_旧心跳清理保留最新() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = at(NaiveDate::from_ymd_opt(2030, 3, 1).expect("日期"), NaiveTime::from_hms_opt(9, 0, 0).expect("时刻"));
    let limit = workbench::clock_skew_limit_seconds() as i64;
    // 摆渡延迟 2 小时：发出早于处理很多，时钟差下界为负 → 不告警
    crate::pg::write_tx(&mut client, "心跳", |tx| workbench::pg::log_heartbeat(tx, &(now - Duration::hours(2)), 0, &moment_text(&now), &now)).expect("心跳");
    assert!(workbench::pg::clock_skew_alarm(&mut client).expect("查").is_none(), "摆渡延迟再长也不误报");
    // 采集端发出时刻比主系统处理时刻还晚（超阈值）：采集端时钟偏快 → 告警
    let later = now + Duration::minutes(5);
    crate::pg::write_tx(&mut client, "心跳", |tx| workbench::pg::log_heartbeat(tx, &(later + Duration::seconds(limit + 30)), 0, &moment_text(&later), &later)).expect("心跳");
    let alarm = workbench::pg::clock_skew_alarm(&mut client).expect("查").expect("应告警");
    assert!(alarm.contains(&format!("快至少 {} 秒", limit + 30)), "{alarm}");
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/events", None, None);
    assert!(page.contains("双端时钟偏移告警"), "所有页面顶部显示时钟偏移红条");
    // 刚好在阈值内：不告警
    let latest = later + Duration::minutes(5);
    crate::pg::write_tx(&mut client, "心跳", |tx| workbench::pg::log_heartbeat(tx, &(latest + Duration::seconds(limit)), 0, &moment_text(&latest), &latest)).expect("心跳");
    assert!(workbench::pg::clock_skew_alarm(&mut client).expect("查").is_none());
    // 30 天前的心跳清掉，最新一条始终保留
    let far = latest + Duration::days(workbench::HEARTBEAT_RETENTION_DAYS + 1);
    assert_eq!(crate::pg::write_tx(&mut client, "清理", |tx| workbench::pg::purge_old_heartbeats(tx, &far)).expect("清理"), 2);
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_heartbeats"), 1, "最新一条保留");
}

#[test]
fn 心跳包导入时逐条记账() {
    let fx = fixture();
    let now = factory_now();
    let payload = serde_json::json!({"sent_at": moment_text(&now), "watermark": moment_text(&now), "unpacked_records": 2});
    crate::ferry_link::record_heartbeat(&fx.connection, &payload).expect("心跳");
    assert_eq!(fx.count("SELECT COUNT(*) FROM ferry_heartbeats WHERE backlog=2"), 1);
}
