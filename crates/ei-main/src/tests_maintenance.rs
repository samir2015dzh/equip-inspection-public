//! 工单 #38 保养与精度检测计划主系统测试（PostgreSQL）：查重提示后还能报、标红并提醒设备部门；精度检测间隔超阈值标红不拦截；
//! 二级保养月度达标；一级保养年度指标可改留痕、进度落后提醒；上次精度检测时间批量导入（整表校验、范围、填报表原样导回）；
//! 权限与范围（设备员只看只动本事业部、越权 404）；并发（同设备两人同时上报只落一条、两人同时撤回只撤一次）；计划只撤回不删除。
//!
//! 演示账号：it_admin 管理员、dept_lead 设备部门、staff_jj 精密加工事业部设备员（101-xx）、staff_zp 重型装配事业部设备员（201-xx）。

use crate::maintenance_plans::pg::{self as plans_pg, ALREADY_WITHDRAWN, ReportOutcome};
use crate::maintenance_plans::{
    self as plans, AUDIT_QUOTA, AUDIT_SETTINGS, KIND_LEVEL1, KIND_LEVEL2, KIND_PRECISION,
    NOTICE_DUPLICATE, checked_new_plan, next_month_of,
};
use crate::pg::write_tx;
use crate::scope::Scope;
use crate::tests::GATEWAY_SECRET;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_send, pg_visit};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Datelike, Duration, NaiveDate};
use ei_core::calendar::factory_now;
use postgres::error::SqlState;
use std::sync::{Arc, Barrier};
use tower::ServiceExt;

/// 测试用 CSRF 双提交口令。
const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";
const ZP: &str = "重型装配事业部";

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn today() -> NaiveDate {
    factory_now().date_naive()
}

/// 下个月（本月要报的那个月）与其中某一天。
fn next_month() -> String {
    next_month_of(today())
}

fn next_day(day: u32) -> String {
    format!("{}-{day:02}", next_month())
}

fn post(fx: &PgFixture, user: &str, path: &str, fields: &[(&str, &str)]) -> (StatusCode, String) {
    let mut form: Vec<String> = fields
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencode(v)))
        .collect();
    form.push(format!("csrf_token={CSRF}"));
    pg_visit(
        fx,
        Some(user),
        "POST",
        path,
        Some(&form.join("&")),
        Some(CSRF),
    )
}

fn report(
    fx: &PgFixture,
    user: &str,
    code: &str,
    kind: &str,
    date: &str,
    confirm: bool,
) -> (StatusCode, String) {
    let confirm = if confirm { "1" } else { "" };
    post(
        fx,
        user,
        "/maintenance-plans/report",
        &[
            ("device_code", code),
            ("kind", kind),
            ("plan_date", date),
            ("note", ""),
            ("confirm", confirm),
        ],
    )
}

fn month_page(fx: &PgFixture, user: &str) -> String {
    let (status, page) = pg_visit(
        fx,
        Some(user),
        "GET",
        &format!("/maintenance-plans?month={}", next_month()),
        None,
        None,
    );
    assert_eq!(status, StatusCode::OK);
    page
}

fn plan_count(fx: &PgFixture) -> i64 {
    fx.count("SELECT count(*) FROM maintenance_plans")
}

fn set_last_test(fx: &PgFixture, code: &str, date: NaiveDate) {
    let line = plans::LastTestLine {
        line: 2,
        code: code.into(),
        parsed: Ok((date, String::new())),
    };
    let outcome =
        plans_pg::import_last_tests(&mut fx.client(), &Scope::whole_factory(), &[line], "测试")
            .expect("导入");
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
}

fn sheet(rows: &[&[&str]]) -> Vec<u8> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    for (r, row) in rows.iter().enumerate() {
        for (c, text) in row.iter().enumerate() {
            sheet.write_string(r as u32, c as u16, *text).unwrap();
        }
    }
    workbook.save_to_buffer().unwrap()
}

/// 以 multipart 上传一个文件（同 tests_pilot 的写法），返回（状态码, 页面文字）。
fn upload(fx: &PgFixture, user: &str, path: &str, data: Vec<u8>) -> (StatusCode, String) {
    let boundary = "----maintenance-test-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{CSRF}\r\n"
    )
    .into_bytes();
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"t.xlsx\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
    body.extend(data);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("Remote-User", user)
        .header("X-Auth-Gateway-Secret", GATEWAY_SECRET)
        .header("Cookie", format!("ei_csrf={CSRF}"))
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(body))
        .expect("请求");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state())
            .oneshot(request)
            .await
            .expect("应答");
        let status = response.status();
        (
            status,
            String::from_utf8_lossy(
                &axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .expect("体"),
            )
            .to_string(),
        )
    })
}

#[test]
fn 同设备同类型同月份重复_先提示_确认后照样上报_标红并提醒设备部门() {
    let Some(fx) = pg_fixture() else { return };
    let (status, page) = report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(5), false);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已上报 101-01"), "{page}");
    // 同月同类再报：先提示，不写
    let (_, page) = report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(20), false);
    assert!(
        page.contains("确认重复上报") && page.contains("确认仍要上报"),
        "命中查重当场提示"
    );
    assert_eq!(plan_count(&fx), 1, "没确认不写");
    // 不同类型、不同设备不算重复
    assert!(
        report(&fx, "staff_jj", "101-01", KIND_LEVEL1, &next_day(20), false)
            .1
            .contains("已上报")
    );
    assert!(
        report(&fx, "staff_jj", "101-02", KIND_LEVEL2, &next_day(20), false)
            .1
            .contains("已上报")
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM notifications WHERE kind='计划重复上报'"),
        0
    );
    // 确认后照样上报：记「提示后坚持上报」，给设备部门发通知（事业部为空 = 只给设备部门与管理员）
    let (_, page) = report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(20), true);
    assert!(
        page.contains("这是同月重复的计划") && page.contains("已提醒设备部门"),
        "{page}"
    );
    assert_eq!(plan_count(&fx), 4);
    assert_eq!(
        fx.count("SELECT count(*) FROM maintenance_plans WHERE dup_confirmed=1"),
        1
    );
    assert_eq!(fx.count(&format!("SELECT count(*) FROM notifications WHERE kind='{NOTICE_DUPLICATE}' AND division IS NULL")), 1);
    assert_eq!(fx.count("SELECT count(*) FROM audit_log WHERE action='上报保养与精度检测计划' AND detail LIKE '%提示后坚持上报%'"), 1);
    // 计划表上这一组标红；设备部门看全厂
    let page = month_page(&fx, "dept_lead");
    assert!(page.contains("重复上报：同月同类共 2 条"), "后台标红");
    assert!(page.contains("重复上报 2 条"));
    // 撤回一条后不再算重复，撤回的划掉显示、不计数
    let duplicate_id: i64 = fx
        .client()
        .query_one(
            "SELECT max(id) FROM maintenance_plans WHERE dup_confirmed=1",
            &[],
        )
        .unwrap()
        .get(0);
    let (_, page) = post(
        &fx,
        "staff_jj",
        &format!("/maintenance-plans/{duplicate_id}/withdraw"),
        &[("reason", "重复上报"), ("month", &next_month())],
    );
    assert!(page.contains("已撤回这条计划"), "{page}");
    let page = month_page(&fx, "dept_lead");
    assert!(!page.contains("重复上报：同月同类共"));
    assert!(page.contains("已撤回：重复上报"));
    // 再撤一次：已撤回
    let (_, page) = post(
        &fx,
        "staff_jj",
        &format!("/maintenance-plans/{duplicate_id}/withdraw"),
        &[("reason", "再撤"), ("month", &next_month())],
    );
    assert!(page.contains(ALREADY_WITHDRAWN), "{page}");
    // 撤回的不参与查重：同月同类再报一条不提示
    let first_id: i64 = fx
        .client()
        .query_one("SELECT min(id) FROM maintenance_plans", &[])
        .unwrap()
        .get(0);
    post(
        &fx,
        "dept_lead",
        &format!("/maintenance-plans/{first_id}/withdraw"),
        &[("reason", "改期"), ("month", &next_month())],
    );
    assert!(
        report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(25), false)
            .1
            .contains("已上报 101-01")
    );
}

#[test]
fn 范围与权限_设备员只看只报本事业部_越权404_管理员不报计划() {
    let Some(fx) = pg_fixture() else { return };
    report(&fx, "staff_jj", "101-01", KIND_LEVEL1, &next_day(3), false);
    report(&fx, "staff_zp", "201-01", KIND_LEVEL1, &next_day(3), false);
    let page = month_page(&fx, "staff_jj");
    assert!(
        page.contains("101-01") && !page.contains("201-01"),
        "设备员只看本事业部"
    );
    assert!(
        month_page(&fx, "dept_lead").contains("201-01"),
        "设备部门看全厂"
    );
    // 报别的事业部的设备：当场拒绝，不写
    let (_, page) = report(&fx, "staff_jj", "201-02", KIND_LEVEL1, &next_day(3), false);
    assert!(page.contains("不在你管的事业部"), "{page}");
    assert_eq!(plan_count(&fx), 2);
    // 撤回别的事业部的计划：404
    let zp_plan: i64 = fx
        .client()
        .query_one("SELECT id FROM maintenance_plans WHERE division=$1", &[&ZP])
        .unwrap()
        .get(0);
    assert_eq!(
        post(
            &fx,
            "staff_jj",
            &format!("/maintenance-plans/{zp_plan}/withdraw"),
            &[("reason", "x")]
        )
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM maintenance_plans WHERE withdrawn_at IS NOT NULL"),
        0
    );
    // 管理员没有上报权限：403；能看
    assert_eq!(
        report(&fx, "it_admin", "101-03", KIND_LEVEL1, &next_day(3), false).0,
        StatusCode::FORBIDDEN
    );
    assert!(month_page(&fx, "it_admin").contains("101-01"));
    // 日期校验：过去的月份、太远、格式不对
    let last_month = plans::shift_month(&plans::month_of(today()), -1).unwrap();
    assert!(
        report(
            &fx,
            "staff_jj",
            "101-03",
            KIND_LEVEL1,
            &format!("{last_month}-01"),
            false
        )
        .1
        .contains("已经过去")
    );
    assert!(
        report(
            &fx,
            "staff_jj",
            "101-03",
            KIND_LEVEL1,
            &format!("{}-01-01", today().year() + 2),
            false
        )
        .1
        .contains("太远")
    );
    assert!(
        report(&fx, "staff_jj", "101-03", "三级保养", &next_day(3), false)
            .1
            .contains("计划类型只能是")
    );
    assert_eq!(plan_count(&fx), 2);
    // 指标与设置页：设备员 404
    assert_eq!(
        pg_visit(
            &fx,
            Some("staff_jj"),
            "GET",
            "/maintenance-plans/settings",
            None,
            None
        )
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(
            &fx,
            "staff_jj",
            "/maintenance-plans/quota",
            &[("division", JJ), ("year", "2027"), ("target", "5")]
        )
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(fx.count("SELECT count(*) FROM maintenance_quotas"), 0);
    // 导航里有入口
    assert!(month_page(&fx, "staff_jj").contains("href=\"/maintenance-plans\""));
}

#[test]
fn 精度检测间隔超阈值标红不拦截_缺上次检测时间提示_阈值可改() {
    let Some(fx) = pg_fixture() else { return };
    let plan_day = NaiveDate::parse_from_str(&next_day(10), "%Y-%m-%d").unwrap();
    set_last_test(&fx, "101-01", plan_day - Duration::days(400));
    set_last_test(&fx, "101-03", plan_day - Duration::days(200));
    let (_, page) = report(
        &fx,
        "staff_jj",
        "101-01",
        KIND_PRECISION,
        &next_day(10),
        false,
    );
    assert!(
        page.contains("已上报 101-01") && page.contains("400 天，超过 365 天"),
        "超阈值照常上报并当场提醒：{page}"
    );
    let (_, page) = report(
        &fx,
        "staff_jj",
        "101-02",
        KIND_PRECISION,
        &next_day(10),
        false,
    );
    assert!(page.contains("没有上次精度检测时间"), "缺起点提示去导入");
    report(
        &fx,
        "staff_jj",
        "101-03",
        KIND_PRECISION,
        &next_day(10),
        false,
    );
    assert_eq!(plan_count(&fx), 3, "都不拦截");
    let page = month_page(&fx, "staff_jj");
    assert!(
        page.contains("精度检测间隔超期 1 条") && page.contains("缺上次检测时间 1 条"),
        "{page}"
    );
    // 年度精度检测计划页同样标出
    let year = plan_day.year();
    let (_, page) = pg_visit(
        &fx,
        Some("staff_jj"),
        "GET",
        &format!("/maintenance-plans/precision?year={year}"),
        None,
        None,
    );
    assert!(
        page.contains("间隔超期 1 条") && page.contains("200 天"),
        "{page}"
    );
    // 同一台设备当年更早已排一次：起点取较晚的已排检测
    let earlier = plan_day - Duration::days(30);
    if earlier >= NaiveDate::from_ymd_opt(today().year(), today().month(), 1).unwrap() {
        let plan = checked_new_plan(KIND_PRECISION, &earlier.to_string(), "", today()).unwrap();
        let device = fx.device("101-01");
        write_tx(&mut fx.client(), "测试", |tx| {
            plans_pg::report_plan(tx, &Scope::whole_factory(), &device, &plan, true, "测试")
        })
        .unwrap();
        let settings = plans_pg::settings(&mut fx.client()).unwrap();
        let rows = plans_pg::plans_in_months(
            &mut fx.client(),
            &Scope::whole_factory(),
            &[next_month()],
            Some(KIND_PRECISION),
            settings.interval_days,
        )
        .unwrap();
        let check = rows
            .iter()
            .find(|p| p.device_id == device.id && p.plan_date == next_day(10))
            .unwrap()
            .interval
            .clone()
            .unwrap();
        assert_eq!(
            (check.base_kind, check.days, check.over),
            (Some("已排检测"), Some(30), false)
        );
    }
    // 阈值改成 500 天：不再超期；改动留痕写旧值与新值
    let (_, page) = post(
        &fx,
        "dept_lead",
        "/maintenance-plans/settings",
        &[
            ("interval_days", "500"),
            ("publish_day", "20"),
            ("year", ""),
        ],
    );
    assert!(page.contains("已保存"), "{page}");
    assert_eq!(fx.count(&format!("SELECT count(*) FROM audit_log WHERE action='{AUDIT_SETTINGS}' AND detail LIKE '%365 → 500%'")), 1);
    let page = month_page(&fx, "staff_jj");
    assert!(!page.contains("精度检测间隔超期"), "阈值改大后不再标红");
    // 不合规的设置当场拒绝
    let (_, page) = post(
        &fx,
        "dept_lead",
        "/maintenance-plans/settings",
        &[("interval_days", "5"), ("publish_day", "20")],
    );
    assert!(page.contains("没有保存"));
    assert_eq!(
        plans_pg::settings(&mut fx.client()).unwrap().interval_days,
        500
    );
}

#[test]
fn 二级保养月度达标_一级保养指标可改留痕_进度落后提醒() {
    let Some(fx) = pg_fixture() else { return };
    report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(8), false);
    // 同一台同月报两次只算一台
    report(&fx, "staff_jj", "101-01", KIND_LEVEL2, &next_day(9), true);
    let counts =
        plans_pg::level2_counts(&mut fx.client(), &Scope::whole_factory(), &next_month()).unwrap();
    assert_eq!(counts.get(JJ), Some(&1));
    let page = month_page(&fx, "dept_lead");
    assert!(
        page.contains("二级保养未达标 1 个事业部") && page.contains("未排，至少要排一台"),
        "重型装配没排"
    );
    // 一级保养指标：设、改都留痕（旧值 → 新值）
    let year = NaiveDate::parse_from_str(&next_day(1), "%Y-%m-%d")
        .unwrap()
        .year()
        .to_string();
    let (_, page) = post(
        &fx,
        "dept_lead",
        "/maintenance-plans/quota",
        &[("division", ZP), ("year", &year), ("target", "24")],
    );
    assert!(page.contains("已保存"), "{page}");
    post(
        &fx,
        "it_admin",
        "/maintenance-plans/quota",
        &[("division", ZP), ("year", &year), ("target", "12")],
    );
    assert_eq!(fx.count(&format!("SELECT count(*) FROM audit_log WHERE action='{AUDIT_QUOTA}' AND detail LIKE '%未设 → 24%'")), 1);
    assert_eq!(fx.count(&format!("SELECT count(*) FROM audit_log WHERE action='{AUDIT_QUOTA}' AND detail LIKE '%24 → 12%'")), 1);
    let (_, page) = post(
        &fx,
        "dept_lead",
        "/maintenance-plans/quota",
        &[("division", ZP), ("year", &year), ("target", "-1")],
    );
    assert!(page.contains("没有保存"));
    // 重型装配到下月一台没排，指标 12：落后提醒
    let page = month_page(&fx, "staff_zp");
    assert!(page.contains("落后") || page.contains("还差"), "{page}");
    // 排上后进度按已上报计划数累计
    report(&fx, "staff_zp", "201-01", KIND_LEVEL1, &next_day(3), false);
    let overview = plans_pg::level1_overview(
        &mut fx.client(),
        &Scope::divisions(vec![ZP.into()]),
        &[ZP.into()],
        &next_month(),
    )
    .unwrap();
    assert_eq!((overview[0].target, overview[0].done), (Some(12), 1));
    // 设置页留痕可见
    let (status, page) = pg_visit(
        &fx,
        Some("dept_lead"),
        "GET",
        &format!("/maintenance-plans/settings?year={year}"),
        None,
        None,
    );
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("24 → 12"));
}

#[test]
fn 上次精度检测时间批量导入_整表校验_范围_填报表原样导回() {
    let Some(fx) = pg_fixture() else { return };
    let header: &[&str] = &["设备编号", "设备名称", "上次精度检测日期", "备注"];
    // 越权、不存在、重复、日期不对：整表不写，逐行给原因
    let bad = sheet(&[
        header,
        &["101-01", "", "2026-03-15", ""],
        &["201-01", "", "2026-03-15", ""],
        &["999-99", "", "2026-03-15", ""],
        &["101-01", "", "2026-04-01", ""],
        &["101-02", "", "明年", ""],
    ]);
    let (status, page) = upload(&fx, "staff_jj", "/maintenance-plans/last-tests/import", bad);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("整表都没有写入"), "{page}");
    for reason in [
        "不在你管的事业部",
        "设备名单里没有这个编号",
        "与第 2 行编号重复",
        "认不出来",
    ] {
        assert!(page.contains(reason), "缺原因：{reason}");
    }
    assert_eq!(fx.count("SELECT count(*) FROM precision_last_tests"), 0);
    // 正确的表：写入；再导一次不改
    let good = sheet(&[
        header,
        &["101-01", "", "2026/3/15", "外委"],
        &["101-02", "", "2025-12-01", ""],
    ]);
    let (_, page) = upload(
        &fx,
        "staff_jj",
        "/maintenance-plans/last-tests/import",
        good.clone(),
    );
    assert!(
        page.contains("已导入 2 台设备") && page.contains("新增或改动 2 台"),
        "{page}"
    );
    let (_, page) = upload(
        &fx,
        "staff_jj",
        "/maintenance-plans/last-tests/import",
        good,
    );
    assert!(page.contains("新增或改动 0 台"), "与现有值相同的不改");
    assert_eq!(
        fx.count("SELECT count(*) FROM audit_log WHERE action='导入上次精度检测时间'"),
        2
    );
    // 管理员没有导入权限
    assert_eq!(
        upload(
            &fx,
            "it_admin",
            "/maintenance-plans/last-tests/import",
            sheet(&[header])
        )
        .0,
        StatusCode::FORBIDDEN
    );
    // 填报表：只列本事业部，带现有值，记导出审计，原样导回能过
    let (status, _, data) = pg_send(
        &fx,
        Some("staff_jj"),
        "GET",
        "/maintenance-plans/last-tests.xlsx",
        None,
        None,
    );
    assert_eq!(status, StatusCode::OK);
    let lines = plans::parse_last_tests(&data, today()).unwrap();
    assert!(
        lines.iter().all(|l| l.code.starts_with("101-")),
        "只列本事业部"
    );
    assert_eq!(
        lines.iter().find(|l| l.code == "101-01").unwrap().parsed,
        Ok((NaiveDate::from_ymd_opt(2026, 3, 15).unwrap(), "外委".into()))
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM export_audit WHERE kind='上次精度检测时间填报表下载'"),
        1
    );
    // 页面：设备员只看本事业部；还缺几台
    let (_, page) = pg_visit(
        &fx,
        Some("staff_jj"),
        "GET",
        "/maintenance-plans/last-tests",
        None,
        None,
    );
    assert!(page.contains("2026-03-15") && !page.contains("201-01"));
    assert!(page.contains("还缺 2 台"), "101-03、101-04 没导入");
}

/// 工单 #78②：日期列只写了年份、「年.月」的，修复前被当成 Excel 日期序列号存成 1905 年、页面还提示「已导入」。
/// 现在整表不写，页面上当场逐行说明填的是什么、该怎么写；合理区间里的序列号（数值格的日期）照常导入。
#[test]
fn t78_2_上次精度检测时间导入_只写年份或年点月_页面逐行说明_不入库() {
    let Some(fx) = pg_fixture() else { return };
    let header: &[&str] = &["设备编号", "上次精度检测日期"];
    let bad = sheet(&[header, &["101-01", "2026"], &["101-02", "2026.3"]]);
    let (status, page) = upload(&fx, "staff_jj", "/maintenance-plans/last-tests/import", bad);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("整表都没有写入"), "{page}");
    for reason in [
        "日期「2026」认不出来：只有一个数字",
        "日期「2026.3」认不出来：只有一个数字",
        "请写成 2026-03-15 这样的完整日期",
    ] {
        assert!(page.contains(reason), "缺原因：{reason}");
    }
    assert_eq!(fx.count("SELECT count(*) FROM precision_last_tests"), 0);
    assert!(
        page.contains("只写年份 2026 或年月 2026.3 认不出"),
        "导入说明里写明"
    );
    // 数值格里的日期序列号（46000 = 2025-12-09）照常导入
    let good = sheet(&[header, &["101-01", "46000"]]);
    let (_, page) = upload(
        &fx,
        "staff_jj",
        "/maintenance-plans/last-tests/import",
        good,
    );
    assert!(page.contains("已导入 1 台设备"), "{page}");
    assert_eq!(
        fx.count("SELECT count(*) FROM precision_last_tests WHERE last_date='2025-12-09'"),
        1
    );
}

#[test]
fn 并发_同设备两人同时上报只落一条_另一人得到查重提示_两人同时撤回只撤一次() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-04");
    let plan = checked_new_plan(KIND_LEVEL1, &next_day(12), "", today()).unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let outcomes: Vec<ReportOutcome> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|index| {
                let (barrier, device, plan) = (barrier.clone(), device.clone(), plan.clone());
                let mut client = fx.client();
                scope.spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "并发上报", |tx| {
                        plans_pg::report_plan(
                            tx,
                            &Scope::whole_factory(),
                            &device,
                            &plan,
                            false,
                            &format!("人{index}"),
                        )
                    })
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(
                o,
                ReportOutcome::Saved {
                    duplicate: false,
                    ..
                }
            ))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, ReportOutcome::NeedsConfirm(_)))
            .count(),
        1,
        "后到的看见先到的，提示查重"
    );
    assert_eq!(plan_count(&fx), 1);
    let plan_id: i64 = fx
        .client()
        .query_one("SELECT id FROM maintenance_plans", &[])
        .unwrap()
        .get(0);
    let barrier = Arc::new(Barrier::new(2));
    let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let barrier = barrier.clone();
                let mut client = fx.client();
                scope.spawn(move || {
                    barrier.wait();
                    write_tx(&mut client, "并发撤回", |tx| {
                        Ok(plans_pg::withdraw_plan(
                            tx,
                            &Scope::whole_factory(),
                            plan_id,
                            "重复",
                            "测试",
                        )
                        .map_err(|e| e.to_string()))
                    })
                    .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| r.as_ref().is_err_and(|e| e == ALREADY_WITHDRAWN))
            .count(),
        1
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM audit_log WHERE action='撤回保养与精度检测计划'"),
        1
    );
}

#[test]
fn 计划只撤回不删除_应用账号删不了() {
    let Some(fx) = pg_fixture() else { return };
    report(&fx, "staff_jj", "101-01", KIND_LEVEL1, &next_day(6), false);
    let error = fx
        .client()
        .batch_execute("DELETE FROM maintenance_plans")
        .unwrap_err();
    assert_eq!(
        error.code(),
        Some(&SqlState::INSUFFICIENT_PRIVILEGE),
        "{error}"
    );
    assert_eq!(plan_count(&fx), 1);
    // 指标、设置、上次检测时间照常可改
    fx.exec("UPDATE maintenance_plans SET note='改备注'");
}

#[test]
fn 表结构版本号有空档也能恢复_只要从第1版起递增且都认得() {
    use crate::backup::pg::schema_problem;
    use crate::pg::migrate::{PgMigration, checksum};
    let migrations = [
        PgMigration {
            version: 1,
            name: "一",
            sql: "SELECT 1",
        },
        PgMigration {
            version: 2,
            name: "二",
            sql: "SELECT 2",
        },
        PgMigration {
            version: 3,
            name: "三（空档里后合入的）",
            sql: "SELECT 3",
        },
        PgMigration {
            version: 4,
            name: "四",
            sql: "SELECT 4",
        },
    ];
    let stored = |versions: &[i64]| -> Vec<(i64, String)> {
        versions
            .iter()
            .map(|v| (*v, checksum(migrations[*v as usize - 1].sql)))
            .collect()
    };
    assert_eq!(
        schema_problem(&stored(&[1, 2, 4]), &migrations),
        None,
        "先合入第 4 版、第 3 版后补：备份照样能恢复"
    );
    assert_eq!(schema_problem(&stored(&[1, 2, 3, 4]), &migrations), None);
    assert!(
        schema_problem(&stored(&[2, 4]), &migrations)
            .unwrap()
            .contains("顺序不对")
    );
    assert!(
        schema_problem(&stored(&[1, 4, 2]), &migrations)
            .unwrap()
            .contains("顺序不对")
    );
    assert!(
        schema_problem(&[(1, checksum("SELECT 1")), (5, "x".into())], &migrations)
            .unwrap()
            .contains("更新的程序")
    );
    assert!(
        schema_problem(&[(1, "改过".into())], &migrations)
            .unwrap()
            .contains("校验和")
    );
}
