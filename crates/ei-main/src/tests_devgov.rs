//! #20 三期「devgov」块测试：批量免检申报与提前终止、后台批量申报、事后补报（原子性、封账截止、补报超限通知去重）、
//! 批量设应检班次与批量归属班组、名单导出与导入错误行下载（导出审计）、只读 API 的批次号。
//!
//! 业务函数测试一律用显式的厂区时刻（钉在 2026-12 的某天）并把设备建档时间钉到年初，不依赖本机时区与当前钟点；
//! 页面测试经网关走一遍真实路由（页面处理用当前时刻，所以只选「当前起若干天之后」的班次，结论与钟点无关）。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/devgov.rs`）；本文件留下的用例照旧。

use crate::devices::Device;
use crate::exemption_batches::{self as batches, backfill_alert_threshold_from};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_visit};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now};

/// 测试用 CSRF 口令（表单与 Cookie 双提交）。
const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";

/// 网页表单提交（PostgreSQL 夹具，带 CSRF 双提交）。
fn post(fx: &PgFixture, user: &str, path: &str, form: &str) -> (StatusCode, String) {
    let form = format!("{form}&csrf_token={CSRF}");
    pg_visit(fx, Some(user), "POST", path, Some(&form), Some(CSRF))
}

// ---------------------------------------------------------------------------------------------
// 批量免检申报与提前终止（#11 第 4 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 批量免检页面_设备员只能选本事业部_越权404_免检清单可见批次_按批次终止() {
    let Some(fx) = pg_fixture() else { return };
    let start = factory_now().date_naive() + Duration::days(2);
    let end = start + Duration::days(1);
    let batch_form_on = |kind: &str, value: &str, first: NaiveDate, last: NaiveDate| {
        format!("scope_kind={kind}&scope_value={value}&first_date={first}&first_shift=night&last_date={last}&last_shift=mid&reason=全厂性停工&detail=")
    };
    let batch_form = |kind: &str, value: &str| batch_form_on(kind, value, start, end);
    // 事业部设备员选别的事业部：404；管理员没有申报权限：403（页面本身可看）
    assert_eq!(post(&fx, "staff_zp", "/exemption-batches", &batch_form("division", JJ)).0, StatusCode::NOT_FOUND);
    let other = fx.device("101-01");
    let (status, _) = post(&fx, "staff_zp", "/exemption-batches", &format!("{}&device_ids={}", batch_form("devices", ""), other.id));
    assert_eq!(status, StatusCode::NOT_FOUND, "多选设备里夹了别的事业部的设备也 404");
    assert_eq!(post(&fx, "it_admin", "/exemption-batches", &batch_form("division", JJ)).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/exemption-batches", None, None).0, StatusCode::OK);
    assert_eq!(fx.count("SELECT COUNT(*) FROM exemption_batches"), 0);
    // 本事业部：当场提示批次已生效
    let (status, body) = post_confirmed(&fx, "staff_jj", &batch_form("division", JJ));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("批量免检批次 1 已生效"), "{}", body.chars().take(400).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(DISTINCT device_id) FROM shift_exceptions WHERE batch_id=1 AND division<>'精密加工事业部'"), 0);
    // 免检清单显示批次号与批次概览
    let (_, missing) = pg_visit(&fx, Some("staff_jj"), "GET", "/missing", None, None);
    assert!(missing.contains("批量免检批次") && missing.contains("批次 1"), "免检清单可见批次");
    // 设备部门发起全厂批次：设备员整批终止被拒（含别的事业部），按设备终止别的事业部设备 404
    let later = end + Duration::days(1);
    let (_, body) = post_confirmed(&fx, "dept_lead", &batch_form_on("all", "", later, later));
    assert!(body.contains("批量免检批次 2 已生效"), "全厂批次");
    let terminate_form = format!("device_id=&from_date={start}&from_shift=night&note=产线提前复工");
    let terminate_later = format!("device_id=&from_date={later}&from_shift=night&note=产线提前复工");
    let (_, body) = post(&fx, "staff_jj", "/exemption-batches/2/terminate", &terminate_later);
    assert!(body.contains("设备员只能按设备逐台终止本事业部的"));
    let zp_device = fx.device("201-01");
    let form = format!("device_id={}&from_date={later}&from_shift=night&note=复工", zp_device.id);
    assert_eq!(post(&fx, "staff_jj", "/exemption-batches/2/terminate", &form).0, StatusCode::NOT_FOUND);
    assert_eq!(post(&fx, "staff_zp", "/exemption-batches/1/terminate", &terminate_form).0, StatusCode::NOT_FOUND, "看不到的批次 404");
    // 按批次提前终止成功
    let (_, body) = post(&fx, "staff_jj", "/exemption-batches/1/terminate", &terminate_form);
    assert!(body.contains("已提前终止批次 1（整批）"), "{}", body.chars().take(400).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions WHERE batch_id=1 AND revoked_at IS NULL"), 0);
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches/2/terminate", &terminate_later);
    assert!(body.contains("已提前终止批次 2（整批）"));
}

/// 批量免检两步走（#63①）：第一次提交只出确认框，取出确认值再提交。
fn post_confirmed(fx: &PgFixture, user: &str, form: &str) -> (StatusCode, String) {
    let before = fx.count("SELECT COUNT(*) FROM exemption_batches");
    let (_, body) = post(fx, user, "/exemption-batches", form);
    assert!(body.contains("还没有生效"), "{}", body.chars().take(600).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM exemption_batches"), before, "确认之前不生效");
    let marker = "name=\"confirmed\" value=\"";
    let start = body.find(marker).expect("确认框") + marker.len();
    let token = &body[start..start + body[start..].find('"').expect("确认值")];
    post(fx, user, "/exemption-batches", &format!("{form}&confirmed={token}"))
}

#[test]
fn t63_1_批量免检默认多选设备_勾了设备却选全厂的拒绝_台数变了要重新确认() {
    let Some(fx) = pg_fixture() else { return };
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/exemption-batches", None, None);
    let first_option = page.split("name=\"scope_kind\">").nth(1).expect("范围下拉").trim_start().chars().take(24).collect::<String>();
    assert!(first_option.contains("value=\"devices\""), "默认范围是多选设备：{first_option}");
    let on = factory_now().date_naive() + Duration::days(2);
    let one = fx.device("101-01");
    let form = |kind: &str| {
        format!("scope_kind={kind}&scope_value=&first_date={on}&first_shift=night&last_date={on}&last_shift=mid&reason=停机维修&detail=换主轴&device_ids={}", one.id)
    };
    // 勾了 1 台、范围是全厂：拒绝，已填内容（勾选、说明）留在页面上
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches", &form("all"));
    assert!(body.contains("勾选了 1 台设备，但范围选的是"), "{}", body.chars().take(600).collect::<String>());
    assert!(body.contains(&format!("value=\"{}\" checked", one.id)) && body.contains("value=\"换主轴\""));
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions"), 0);
    // 多选设备：确认框写明台数与班次数，确认后只有这一台免检
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches", &form("devices"));
    assert!(body.contains("将免检 1 台设备 × 3 个班次，共 3 条"), "{}", body.chars().take(600).collect::<String>());
    // 确认值与现在的台数对不上（确认之后范围变了）：再确认一次，不生效
    let (_, body) = post(&fx, "dept_lead", "/exemption-batches", &format!("{}&confirmed=2x3", form("devices")));
    assert!(body.contains("还没有生效"));
    let (_, body) = post_confirmed(&fx, "dept_lead", &form("devices"));
    assert!(body.contains("已生效") && body.contains("1 台"));
    assert_eq!((fx.count("SELECT COUNT(*) FROM shift_exceptions"), fx.count("SELECT COUNT(DISTINCT device_id) FROM shift_exceptions")), (3, 1));
    // 后台申报：「全部」与逐台勾选同时给的也不猜
    let both = format!("all_devices=1&device_ids={}&first_day={on}&last_day={on}&shifts=mid&reason=停机维修&detail=", one.id);
    assert!(post(&fx, "dept_lead", "/exemption-batches/declare", &both).1.contains("请只留一样"));
}

// ---------------------------------------------------------------------------------------------
// 后台多台 × 多天 × 多班批量申报（业务规格 第 10 条）
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 事后补报：原子性、封账截止、超限通知去重（#4 第 3 条，Q8）
// ---------------------------------------------------------------------------------------------

#[test]
fn 补报超限阈值_环境变量可配_非整数按默认() {
    // 环境变量 BACKFILL_ALERT_THRESHOLD 不设时为 3
    assert_eq!(backfill_alert_threshold_from(None), 3, "不设取默认 3");
    assert_eq!(backfill_alert_threshold_from(Some("5")), 5);
    assert_eq!(backfill_alert_threshold_from(Some(" 2 ")), 2, "int() 允许首尾空白");
    assert_eq!(backfill_alert_threshold_from(Some("0")), 0, "不设下限");
    assert_eq!(backfill_alert_threshold_from(Some("abc")), 3, "非整数按默认，不让主系统起不来");
}

#[test]
fn 事后补报页面_越权404_成功当场提示() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 5);
    let two_days_ago = factory_now().date_naive() - Duration::days(2);
    let form = format!("device_id={}&biz_date={two_days_ago}&shifts=mid&reason=停机维修&detail=", device.id);
    assert_eq!(post(&fx, "staff_zp", "/exemption-batches/backfill", &form).0, StatusCode::NOT_FOUND);
    let (status, body) = post(&fx, "staff_jj", "/exemption-batches/backfill", &form);
    assert_eq!(status, StatusCode::OK);
    // 两天前若已封账（每月 21–22 日运行时）页面给封账说明，否则补报成功——两种都要当场在本页顶部说明
    assert!(body.contains("已事后补报 101-01") || body.contains("事后补报截止于封账前"), "{}", body.chars().take(400).collect::<String>());
}

// ---------------------------------------------------------------------------------------------
// 批量设应检班次与批量归属班组（业务规格 第 9 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 批量设置页面_设备员越权404_本事业部当场提示() {
    let Some(fx) = pg_fixture() else { return };
    let tomorrow = factory_now().date_naive() + Duration::days(1);
    let form = format!("dimension=division&dimension_value={JJ}&shift_plan=early&effective_date={tomorrow}&note=");
    assert_eq!(post(&fx, "staff_zp", "/devices/batch-shift-plan", &form).0, StatusCode::NOT_FOUND);
    let (_, body) = post(&fx, "staff_jj", "/devices/batch-shift-plan", &form);
    assert!(body.contains("台设备登记应检班次「早班」"), "{}", body.chars().take(400).collect::<String>());
    let (_, body) = post(&fx, "staff_jj", "/devices/batch-team", &format!("dimension=division&dimension_value={JJ}&team=不存在的班组"));
    assert!(body.contains("请先建班组"));
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/devices/batch", None, None).0, StatusCode::OK);
}

// ---------------------------------------------------------------------------------------------
// 名单导出与导入错误行下载：先记导出审计（#11 第 1 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 设备名单导出_列同导入模板可回导_记导出审计() {
    let Some(fx) = pg_fixture() else { return };
    let (status, _) = pg_visit(&fx, Some("staff_jj"), "GET", "/devices.xlsx", None, None);
    assert_eq!(status, StatusCode::OK);
    let jj_count = fx.count("SELECT COUNT(*) FROM devices WHERE division='精密加工事业部' AND retired_at IS NULL");
    let row = fx.client().query_one("SELECT kind, row_count, unit FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("有导出审计");
    let (kind, rows, unit): (String, i64, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!((kind.as_str(), rows, unit.as_str()), ("设备名单导出", jj_count, "台"), "设备员只导出本事业部");
    // 回导：导出的表直接上传预检，全部「无变化」
    let today = factory_now().date_naive();
    let mut client = fx.client();
    let devices = crate::reporting::pg::visible_devices(&mut client, &crate::scope::Scope::whole_factory()).expect("设备");
    let data = batches::pg::device_list_workbook(&mut client, &devices, today).expect("导出");
    let parsed = crate::device_import::parse_rows(&data).expect("能按导入模板解析");
    let checks = crate::device_import::pg::precheck(&mut client, parsed, &|_| true, today).expect("预检");
    assert_eq!(checks.len(), devices.len());
    assert!(checks.iter().all(|c| c.action == crate::device_import::ACTION_UNCHANGED && c.ignored.is_empty()), "{checks:?}");
}

#[test]
fn 导入错误行下载_仅发起人与管理员_先记导出审计() {
    let Some(fx) = pg_fixture() else { return };
    let rows = vec![
        crate::device_import::RowCheck { line: 2, code: "101-01".into(), action: crate::device_import::ACTION_UNCHANGED.into(), ..Default::default() },
        crate::device_import::RowCheck {
            line: 3,
            code: "X-9".into(),
            action: crate::device_import::ACTION_ERROR.into(),
            error: Some("缺少事业部".into()),
            ..Default::default()
        },
    ];
    let staff_actor = "演示设备员（精密加工）（staff_jj）";
    let batch_id = crate::pg::write_tx(&mut fx.client(), "存预检批次", |tx| crate::device_import::pg::save_preview(tx, "名单.xlsx", &rows, staff_actor))
        .expect("预检批次");
    let path = format!("/devices/import/{batch_id}/errors.xlsx");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &path, None, None).0, StatusCode::NOT_FOUND, "不是发起人");
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit"), 0);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", &path, None, None).0, StatusCode::OK);
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", &path, None, None).0, StatusCode::OK, "管理员可下载");
    let row = fx.client().query_one("SELECT kind, row_count, scope FROM export_audit ORDER BY id LIMIT 1", &[]).expect("导出审计");
    let (kind, count, scope): (String, i64, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!((kind.as_str(), count), ("导入错误表下载", 1));
    assert!(scope.contains(&format!("导入批次 {batch_id}（名单.xlsx）")));
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit"), 2);
    let (data, errors) = batches::import_errors_workbook(&rows).expect("错误行表");
    assert_eq!(errors, 1);
    let sheet = crate::templates_store::read_first_sheet(&data).expect("读回");
    assert_eq!(sheet[1], vec!["3".to_string(), "X-9".into(), "缺少事业部".into()]);
}

// ---------------------------------------------------------------------------------------------
// 只读 API：exceptions 的 batch_id 填真实批次号
// ---------------------------------------------------------------------------------------------

#[test]
fn 本块页面都能打开() {
    let Some(fx) = pg_fixture() else { return };
    for (user, page) in [("dept_lead", "/exemption-batches"), ("staff_jj", "/exemption-batches"), ("it_admin", "/devices/batch"), ("it_admin", "/devices.xlsx"), ("dept_lead", "/missing")] {
        let (status, body) = pg_visit(&fx, Some(user), "GET", page, None, None);
        assert_eq!(status, StatusCode::OK, "{user} {page}：{}", body.chars().take(300).collect::<String>());
    }
}

// ---------------------------------------------------------------------------------------------
// 报废设备的历史统计（#63②）
// ---------------------------------------------------------------------------------------------

#[test]
fn t63_2_设备报废后_报废前的漏检仍在报表与接口里_与月汇总包一致_报废前起就停用的不列() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let device = fx.backdate(&device, 20);
    let now = factory_now();
    let today = now.date_naive();
    let (first, last) = (today - Duration::days(10), today - Duration::days(5));
    let whole = crate::scope::Scope::whole_factory();
    let missing = |fx: &PgFixture| {
        let mut client = fx.client();
        let devices = crate::reporting::pg::devices_in_period(&mut client, &whole, first).expect("设备");
        let report = crate::reporting::pg::period_report(&mut client, &crate::pilot::ShiftView::everything(), devices, first, last, &now).expect("报表");
        let by_division: i64 = report.by_division.iter().map(|(_, t)| t.missing).sum();
        let all = crate::devices::pg::all_devices(&mut client).expect("全部设备");
        let package = crate::ledger::pg::tally_period(&mut client, all, first, last, &now).expect("汇总包口径").overall.missing;
        (report.overall.missing, by_division, package)
    };
    let before = missing(&fx);
    assert!(before.0 > 0 && before.0 == before.2, "{before:?}");
    crate::pg::tx::write_tx(&mut fx.client(), "测试报废", |tx| crate::devices::pg::retire_device(tx, device.id, today, "报废", true, "测试")).expect("报废");
    assert_eq!(missing(&fx), before, "报废不改历史数字，各事业部相加仍等于合计");
    // 页面走真实路由：日报那天的问题设备里仍有它
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/reports?mode=day&date={last}"), None, None);
    assert!(page.contains("101-01"), "日报仍列出这台设备");
    // 期间第一天就已停用的不列（否则报废多年的设备会一直占着报表）
    let later = crate::reporting::pg::devices_in_period(&mut fx.client(), &whole, today).expect("设备");
    assert!(later.iter().all(|d| d.id != device.id));
}

/// 工单 #76③（项目方 2026-12-23 定：列，与点检月汇总包一致）：办停用之前已经出了结论的班次，日报、接口照列。
/// 两种情形：停用当天晚班已按时点检；停用日填早了三天、那三天的漏检早已冻结。
#[test]
fn t76_3_停用当天已出结论的班次仍在日报里_与月汇总包一致_没有结论的照旧不列() {
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let today = now.date_naive();
    let whole = crate::scope::Scope::whole_factory();
    // （这台设备列没列, 报表按时, 报表漏检, 汇总包口径按时, 汇总包口径漏检）
    let numbers = |fx: &PgFixture, device_id: i64, first: NaiveDate, last: NaiveDate| {
        let mut client = fx.client();
        let devices: Vec<Device> = crate::reporting::pg::devices_in_period(&mut client, &whole, first).expect("设备").into_iter().filter(|d| d.id == device_id).collect();
        let listed = !devices.is_empty();
        let report = crate::reporting::pg::period_report(&mut client, &crate::pilot::ShiftView::everything(), devices, first, last, &now).expect("报表");
        let all: Vec<Device> = crate::devices::pg::all_devices(&mut client).expect("全部设备").into_iter().filter(|d| d.id == device_id).collect();
        let package = crate::ledger::pg::tally_period(&mut client, all, first, last, &now).expect("汇总包口径").overall;
        (listed, report.overall.on_time, report.overall.missing, package.on_time, package.missing)
    };
    let retire = |fx: &PgFixture, device_id: i64, first_day: NaiveDate| {
        crate::pg::tx::write_tx(&mut fx.client(), "测试报废", |tx| crate::devices::pg::retire_device(tx, device_id, first_day, "报废", true, "测试")).expect("报废");
    };

    // 情形一：今天晚班（零点起）按时点检，随后办停用，停用日 = 今天
    let checked = fx.backdate(&fx.device("101-01"), 20);
    let night = ei_core::calendar::shift_times(today, Shift::Night);
    fx.import(&crate::tests_pgweb::pg_submission(&fx, &checked, "t76-3-00000000000000000000000001", today, Shift::Night, night.starts_at + Duration::minutes(60), &[]));
    let before = numbers(&fx, checked.id, today, today);
    assert!(before.0 && before.1 == 1 && before.3 == 1, "停用前：{before:?}");
    retire(&fx, checked.id, today);
    let after = numbers(&fx, checked.id, today, today);
    assert_eq!(after, before, "当天已出结论的班次（按时的、已过冻结时刻漏检的）不因停用从日报里消失，与汇总包口径一致");
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/reports?mode=day&date={today}"), None, None);
    assert!(page.contains("按时"), "日报打得开");
    assert!(!numbers(&fx, checked.id, today + Duration::days(1), today + Duration::days(1)).0, "停用之后的期间不列");

    // 情形二：前三天一次没点检、漏检已冻结；今天办停用，停用日填成三天前
    let missed = fx.backdate(&fx.device("101-02"), 20);
    crate::ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结");
    let (first, last) = (today - Duration::days(3), today - Duration::days(1));
    let before = numbers(&fx, missed.id, first, last);
    assert!(before.0 && before.2 > 0 && before.2 == before.4, "停用前：{before:?}");
    retire(&fx, missed.id, first);
    assert_eq!(numbers(&fx, missed.id, first, last), before, "已冻结的漏检不因停用日填早而从报表里消失");

    // 没有任何结论的：停用日当天起就不列（t63_2 的口径不变）
    let idle = fx.device("201-01");
    retire(&fx, idle.id, today);
    assert!(!numbers(&fx, idle.id, today, today).0, "停用当天没有任何结论的照旧不列");
}

// ---------------------------------------------------------------------------------------------
// 工单 #64：后台停了页面看得见、失败任务一键全部重试
// ---------------------------------------------------------------------------------------------

#[test]
fn t64_后台没报到管理员每页都看得到_无关账号不显示_失败任务可全部重试() {
    let Some(fx) = pg_fixture() else { return };
    let (_, home) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    assert!(home.contains("main worker）还没有报到过") && home.contains("/queue"), "{home}");
    let (_, home) = pg_visit(&fx, Some("staff_jj"), "GET", "/", None, None);
    assert!(!home.contains("还没有报到过"), "事业部设备员处理不了，不显示");
    fx.exec(
        "INSERT INTO task_queue(kind, priority, subject, payload_json, state, last_error, enqueued_at, available_at) VALUES \
         ('import_package', 1, '包甲', '{}', 'failed', '坏包', ei_utc_text(now()), ei_utc_text(now())), \
         ('import_package', 1, '包乙', '{}', 'failed', '坏包', ei_utc_text(now()), ei_utc_text(now())), \
         ('import_package', 1, '包丙', '{}', 'pending', '磁盘满', ei_utc_text(now()), ei_utc_text(now()))",
    );
    let (_, queue) = pg_visit(&fx, Some("it_admin"), "GET", "/queue", None, None);
    assert!(queue.contains("全部重试（2 个）") && queue.contains("正在自动重试（1 个）") && queue.contains("2 个任务失败"), "{queue}");
    let (_, done) = post(&fx, "it_admin", "/queue/retry-all", "x=1");
    assert!(done.contains("2 个失败任务已重新排队"), "{done}");
    assert_eq!(fx.count("SELECT count(*) FROM task_queue WHERE state='failed'"), 0);
    assert_eq!(fx.count("SELECT count(*) FROM audit_log WHERE action='全部失败任务重试'"), 1);
    let (status, _) = post(&fx, "staff_jj", "/queue/retry-all", "x=1");
    assert_eq!(status, StatusCode::FORBIDDEN);
}
