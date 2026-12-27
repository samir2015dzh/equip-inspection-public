//! #20 三期「工作台」块测试：设备员一屏待办（#12 第 9 条）、长期免检到期提醒与确认/延期（#12 第 10 条）、
//! 异常清单 ERP 单号行内补录与筛选导出审计（#12 第 11 条）、摆渡「立即导入」与 /queue.json、链路中断通知去重、
//! 断流恢复补判、双端时钟偏移告警与旧心跳清理（#8 第 4 条）。
//!
//! 时间口径：到期窗口、链路超时、时钟差都用显式时刻（钉住 now）断言，不依赖本机时区与当前钟点；
//! 经页面的动作只用「止期 = 今天」这种对任意钟点都成立的设定（结束时刻 = 明天 00:00，必在 24 小时内）。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/bench.rs`）；本文件留下的用例照旧。

use crate::tests::GATEWAY_SECRET;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::workbench::{self, EventListFilter};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{at, factory_now, moment_text};
use tower::ServiceExt;

const CSRF: &str = "abcdefabcdefabcdef";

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

/// 按筛选取异常事件行（页面、导出、总条数同一份 SQL），顺带核对总条数对得上。
fn pg_filtered_rows(fx: &PgFixture, filter: &EventListFilter, scope: &crate::scope::Scope, now: &ei_core::calendar::FactoryTime) -> Vec<i64> {
    let wanted = filter.base_filter(true, now.date_naive());
    let rows = crate::reporting::pg::event_rows(&mut fx.client(), scope, &wanted, now, None).expect("取数");
    assert_eq!(crate::reporting::pg::event_count(&mut fx.client(), scope, &wanted, now).expect("总数"), rows.len() as i64);
    rows.into_iter().map(|row| row.id).collect()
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

// ---------------------------------------------------------------------------------------------
// 长期免检到期提醒（#12 第 10 条）
// ---------------------------------------------------------------------------------------------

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
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("{base}/extend"), Some(&format!("days=3&seen_last_day={today}&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::NOT_FOUND);
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=5&seen_last_day={today}&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("延期天数不对"), "只许 1/3/7 天，结果当场提示");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=3&seen_last_day={today}&csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    let new_last = today + Duration::days(3);
    assert!(body.contains(&format!("延期 3 天，至 {new_last}")), "延期结果当场提示");
    let row = fx.client().query_one("SELECT last_day, planned_last_day FROM device_status_periods WHERE id=$1", &[&period_id]).expect("区间");
    let (last_day, planned): (String, String) = (row.get(0), row.get(1));
    assert_eq!((last_day.as_str(), planned.as_str()), (new_last.to_string().as_str(), new_last.to_string().as_str()));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM audit_log WHERE action='免检一键延期' AND detail LIKE '%{today} → {new_last}%'")), 1, "留痕原止期 → 新止期");
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='publish_config' AND state='pending'"), 1, "延期排了一条配置重发任务（导入车道做）");

    // 确认按期恢复：记确认人与时刻、留痕；之后不再提醒（新止期还在 24 小时外，提醒本就消失；这里直接查列）
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/confirm-end"), Some(&format!("seen_last_day={new_last}&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("次日 00:00 起恢复点检（已确认）"), "{}", body.chars().take(400).collect::<String>());
    let confirmed: Option<String> =
        fx.client().query_one("SELECT end_confirmed_by FROM device_status_periods WHERE id=$1", &[&period_id]).expect("列").get(0);
    assert!(confirmed.is_some_and(|who| who.contains("staff_jj")));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='确认免检按期结束'"), 1);
    // 再点一次确认（两人先后点）：条件更新没改到，当场提示已被处理，不重复留痕
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/confirm-end"), Some(&format!("seen_last_day={new_last}&csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("没有确认") && body.contains("已确认过"), "{}", body.chars().take(400).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='确认免检按期结束'"), 1);
    // 已收口（改回在用）的区间不能再操作
    pg_set_exemption(&fx, device.id, "在用", today, None);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &format!("{base}/extend"), Some(&format!("days=1&seen_last_day={new_last}&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::NOT_FOUND);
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
    let filter = EventListFilter { erp: "empty".into(), state: "open".into(), min_days: 2, ..Default::default() };
    assert_eq!(filter.text(), "未填 ERP 单号、进行中、持续超过 2 天");
    assert_eq!(filter.query_string(), "erp=empty&state=open&min_days=2");

    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/events?erp=empty", None, None);
    assert!(page.contains("101-02") && !page.contains(">101-01<"), "页面按「未填单号」筛选");
    assert!(page.contains(r#"href="/events.xlsx?erp=empty""#), "导出链接沿用筛选");
    let (status, _) = crate::tests_pgweb::pg_report_file(&fx, "it_admin", "/events.xlsx?erp=filled&min_days=3");
    assert_eq!(status, StatusCode::OK);
    let row = fx.client().query_one("SELECT kind, scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (kind, scope_text, rows): (String, String, i64) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(kind, crate::audit_trail::EXPORT_ABNORMAL);
    assert!(scope_text.contains("全厂") && scope_text.contains("已填 ERP 单号、持续超过 3 天"), "{scope_text}");
    assert_eq!(rows, 1, "导出条数按筛选后的");
}

/// 工单 #86：筛选与分页改在库里做之后，与「整张取回、逐条在程序里挑」的结果逐条一致。
/// 造 180 条事件，单号（没填、只有空格、已填）、状态、误报作废、持续时长（卡在整天前后一分钟）、归属都岔开；
/// 每一种筛选组合都用用例里另写的一份口径挑出期望，再核对总数与按每页 50 条翻到底拼起来的结果。
#[test]
fn t86_异常清单在库里筛选分页_总数与逐页拼起来的结果_与逐条挑出来的一致() {
    let Some(fx) = pg_fixture() else { return };
    const EVENTS: i64 = 180;
    const PAGE: i64 = 50;
    let now = ei_core::calendar::factory_now();
    let today = now.date_naive();
    let devices = [fx.device("101-01"), fx.device("101-02"), fx.device("201-01")];
    /// 一条造好的事件：编号、设备下标、开始、关闭、单号
    type Made = (i64, usize, ei_core::calendar::FactoryTime, Option<ei_core::calendar::FactoryTime>, &'static str);
    let mut made: Vec<Made> = Vec::new();
    let mut client = fx.client();
    for n in 0..EVENTS {
        let device = (n % 3) as usize;
        let erp = ["", "WX-1", "  "][(n / 3 % 3) as usize];
        // 持续时长：整 1–8 天，再依次少一分钟、不多不少、多一分钟；关闭时刻往回错开，最早的在 100 多天前就关了
        let lasted = Duration::days(1 + n % 8) + Duration::minutes(n / 8 % 3 - 1);
        let closed = (n % 4 != 0).then(|| now - Duration::days(n * 2 / 3) - Duration::minutes(1));
        let opened = closed.unwrap_or(now) - lasted;
        let void = if n % 11 == 0 { "voided" } else { "" };
        let state = if closed.is_some() { "closed" } else { "open" };
        let id: i64 = client
            .query_one(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, closed_at, state, division, team, erp_order, void_state) \
                 VALUES ($1,1,'项',$2,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
                &[&devices[device].id, &moment_text(&opened), &closed.map(|t| moment_text(&t)), &state, &devices[device].division, &devices[device].team, &erp, &void],
            )
            .expect("造事件")
            .get(0);
        made.push((id, device, opened, closed, erp));
    }
    client.execute("INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, state, division) VALUES ($1,1,'撤销的',$2,$2,'retracted',$3)", &[&devices[0].id, &moment_text(&now), &devices[0].division]).expect("撤销的");
    // 清单的先后：没恢复的在前，各自按开始时刻从晚到早，同一时刻编号大的在前
    made.sort_by_key(|(id, _, opened, closed, _)| (closed.is_some(), std::cmp::Reverse(moment_text(opened)), std::cmp::Reverse(*id)));
    let whole = crate::scope::Scope::whole_factory();
    let division = crate::web::ListFilter { division: devices[2].division.clone(), ..Default::default() };
    let device = crate::web::ListFilter { keyword: "101-0".into(), ..Default::default() };
    let old_days = crate::web::ListFilter { first: Some(today - Duration::days(90)), last: Some(today - Duration::days(60)), ..Default::default() };
    let until = crate::web::ListFilter { last: Some(today - Duration::days(60)), ..Default::default() };
    let (mut seen_empty, mut seen_paged) = (false, false);
    for unit in [Default::default(), division, device, old_days, until] {
        for erp in ["", "empty", "filled"] {
            for state in ["", "open", "closed"] {
                for min_days in [0, 1, 3, 9] {
                    let filter = EventListFilter { erp: erp.into(), state: state.into(), min_days, unit: unit.clone() };
                    // 期望：没选日期看近 31 天（没恢复的都算）；选了就看与那段日子有交集的
                    let first = if unit.last.is_none() { Some(today - Duration::days(31)) } else { unit.first };
                    let expected: Vec<i64> = made
                        .iter()
                        .filter(|(_, device, opened, closed, order)| {
                            let filled = !order.trim().is_empty();
                            let whole_minutes = (closed.unwrap_or(now) - *opened).num_minutes();
                            (erp.is_empty() || (erp == "filled") == filled)
                                && (state.is_empty() || (state == "closed") == closed.is_some())
                                && whole_minutes >= min_days * 24 * 60
                                && (unit.division.is_empty() || devices[*device].division == unit.division)
                                && devices[*device].code.contains(&unit.keyword)
                                && unit.last.is_none_or(|last| opened.date_naive() <= last)
                                && first.is_none_or(|first| closed.is_none_or(|closed| closed.date_naive() >= first))
                        })
                        .map(|(id, ..)| *id)
                        .collect();
                    let wanted = filter.base_filter(true, today);
                    let total = crate::reporting::pg::event_count(&mut client, &whole, &wanted, &now).expect("总数");
                    assert_eq!(total, expected.len() as i64, "总数：{filter:?}");
                    let mut listed = Vec::new();
                    let mut offset = 0;
                    loop {
                        let page = crate::reporting::pg::event_rows(&mut client, &whole, &wanted, &now, Some((PAGE, offset))).expect("一页");
                        assert_eq!(page.len() as i64, (total - offset).clamp(0, PAGE), "第 {offset} 条起的一页：{filter:?}");
                        if page.is_empty() {
                            break;
                        }
                        listed.extend(page.into_iter().map(|row| row.id));
                        offset += PAGE;
                    }
                    assert_eq!(listed, expected, "逐页拼起来：{filter:?}");
                    seen_empty |= total == 0;
                    seen_paged |= total > PAGE;
                }
            }
        }
    }
    assert!(seen_empty && seen_paged, "组合里既有一条都没有的、也有要翻页的");
}

/// 工单 #86：没选日期时页面默认看近 31 天并当场写明，早先恢复的要选日期才列；一直没恢复的不论多久都在。导出同一口径，审计里写明。
#[test]
fn t86_异常清单没选日期默认近31天_页面写明_没恢复的不论多久都列_导出一致() {
    let Some(fx) = pg_fixture() else { return };
    let today = factory_now().date_naive();
    let device = fx.device("101-01");
    let day = |days: i64| format!("{}T09:00:00.000000+08:00", today - Duration::days(days));
    // （项, 几天前开始, 几天前恢复）：31 天前恢复的刚好在内，32 天前的不在
    for (item, opened, closed) in [("一直没好", 200, None), ("早就好了", 90, Some(32)), ("刚好卡线", 90, Some(31)), ("昨天好的", 2, Some(1))] {
        fx.client()
            .execute(
                "INSERT INTO abnormal_events(device_id, item_id, item_name, opened_at, last_seen_at, closed_at, close_mode, state, division) VALUES ($1,1,$2,$3,$3,$4,'人工关闭',$5,$6)",
                &[&device.id, &item, &day(opened), &closed.map(day), &if closed.is_some() { "closed" } else { "open" }, &device.division],
            )
            .expect("造事件");
    }
    let page_of = |path: &str| pg_visit(&fx, Some("it_admin"), "GET", path, None, None).1;
    let page = page_of("/events");
    assert!(page.contains("共 3 条（筛选：不筛选）") && page.contains("没选日期：只列还没恢复的，以及近 31 天内恢复的"));
    assert!(page.contains("一直没好") && page.contains("刚好卡线") && page.contains("昨天好的") && !page.contains("早就好了"));
    assert!(page_of("/events?state=closed").contains("没选日期：只列近 31 天内恢复的"));
    let open = page_of("/events?state=open");
    assert!(open.contains("一直没好") && !open.contains("没选日期"), "只看进行中的不受默认日期影响，不用提示");
    let all = page_of(&format!("/events?from={}", today - Duration::days(60)));
    assert!(all.contains("早就好了") && !all.contains("没选日期"), "选了日期就能看更早的");
    for (path, count) in [("/events.xlsx".to_string(), 3), (format!("/events.xlsx?from={}", today - Duration::days(60)), 4)] {
        assert_eq!(crate::tests_pgweb::pg_report_file(&fx, "it_admin", &path).0, StatusCode::OK);
        let row = fx.client().query_one("SELECT scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
        let (scope, rows): (String, i64) = (row.get(0), row.get(1));
        assert_eq!((rows, scope.contains("没选日期，只含还没恢复的，以及近 31 天内恢复的")), (count, count == 3), "{scope}");
    }
}

#[test]
fn 异常清单导出不含误报作废_页面照列并标误报作废() {
    // 页面默认含误报作废的、导出不含（#4 第 6 条①）
    let Some(fx) = pg_fixture() else { return };
    let kept = pg_open_event(&fx, "101-01", "uuid-bench-v-1", 1);
    let voided = pg_open_event(&fx, "101-02", "uuid-bench-v-2", 1);
    fx.client().execute("UPDATE abnormal_events SET void_state='voided', void_note='误填' WHERE id=$1", &[&voided]).expect("作废");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/events", None, None);
    assert!(page.contains("101-01") && page.contains("101-02") && page.contains("误报作废"), "页面照列误报作废并标出");
    let (status, _) = crate::tests_pgweb::pg_report_file(&fx, "it_admin", "/events.xlsx");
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
