//! #43 第 5 条验收用例（PostgreSQL）：重活移到后台报表车道后，网页只登记任务、看进度、下载。
//! 覆盖：名单导入同一批两人各点确认只处理一次（另一件结论为不能重复提交）、同一人连点只登记一件；
//! 任务页与下载只给发起人；下载时范围已变的拿不到文件；排队期间情况变了（汇总包已出）后台拒做不重试。
//! 需要 PostgreSQL（EI_TEST_PG_URL），没配时跳过（CI 里 EI_REQUIRE_PG=1 不许跳过）。

use crate::tests_pgweb::{PgFixture, pg_fixture, pg_report_job, pg_send, pg_visit};
use axum::http::StatusCode;

const COOKIE: &str = "abcdefabcdefabcdef";

/// 存一批待确认的名单（两行新增，事业部为精密加工），返回批次号。
fn roster_batch(fx: &PgFixture) -> i64 {
    use crate::device_import::{SheetDevice, pg};
    let today = ei_core::calendar::factory_now().date_naive();
    let sheet = |code: &str| SheetDevice {
        code: code.into(),
        name: Some(format!("{code} 新设备")),
        division: "精密加工事业部".into(),
        team: None,
        category: Some("车床".into()),
        shift_plan: None,
        status: None,
        template_name: String::new(),
        profile: Default::default(),
        sheet_notes: Vec::new(),
    };
    let parsed = vec![(3, "RJ-001".to_string(), Ok(sheet("RJ-001"))), (4, "RJ-002".to_string(), Ok(sheet("RJ-002")))];
    let mut client = fx.client();
    let rows = pg::precheck(&mut client, parsed, &|_| true, today).expect("预检");
    crate::pg::write_tx(&mut client, "预检", |tx| pg::save_preview(tx, "名单.xlsx", &rows, "测试")).expect("存批次")
}

#[test]
fn 名单导入确认_两人各点一次只处理一次_同一人连点只登记一件() {
    let Some(fx) = pg_fixture() else { return };
    let batch = roster_batch(&fx);
    let path = format!("/devices/import/{batch}/commit");
    let form = format!("csrf_token={COOKIE}");
    // 同一人连点两次：第二次返回原任务（还没做），不排两件
    let first = pg_send(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(COOKIE));
    let again = pg_send(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(COOKIE));
    assert_eq!((first.0, again.0), (StatusCode::SEE_OTHER, StatusCode::SEE_OTHER));
    assert_eq!(first.1, again.1, "同一人连点只登记一件");
    // 另一个人也点了确认（第一件还没做）：登记成另一件
    let other = pg_send(&fx, Some("staff_jj"), "POST", &path, Some(&form), Some(COOKIE));
    assert_eq!(other.0, StatusCode::SEE_OTHER);
    assert_ne!(other.1, first.1);
    fx.run_worker();
    let (_, mine) = pg_visit(&fx, Some("it_admin"), "GET", first.1.as_deref().unwrap(), None, None);
    let (_, theirs) = pg_visit(&fx, Some("staff_jj"), "GET", other.1.as_deref().unwrap(), None, None);
    let done = [&mine, &theirs].iter().filter(|page| page.contains("已提交：成功 2 行，失败 0 行")).count();
    let refused = [&mine, &theirs].iter().filter(|page| page.contains("没有做") && page.contains("不能重复提交")).count();
    assert_eq!((done, refused), (1, 1), "只处理一次，另一件明确拒做：\n{mine}\n{theirs}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code IN ('RJ-001','RJ-002')"), 2, "两台各建一份");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设备名单导入提交'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='report_roster_confirm' AND state='failed'"), 0, "拒做不重试、不算失败");
    // 再点确认：当场说明已提交过，不登记任务；批次页能看逐行结果
    let (status, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(COOKIE));
    assert!(status == StatusCode::OK && body.contains("该批次已提交过"), "{}", body.chars().take(300).collect::<String>());
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert!(status == StatusCode::OK && page.contains("提交结果（逐行）") && page.contains("RJ-002"));
}

#[test]
fn 报表任务页与下载只给发起人_下载时范围不在了拿不到() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let path = format!("/labels.pdf?device_id={}", device.id);
    let (task_id, page) = pg_report_job(&fx, "staff_jj", "GET", &path, None, None).expect("登记标签任务");
    assert!(page.contains("已完成") && page.contains("下载"), "{}", page.chars().take(600).collect::<String>());
    let download = format!("/report-jobs/{task_id}/download");
    // 别人看不到这件任务，也下载不了（404，不暴露有没有）
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", &format!("/report-jobs/{task_id}"), None, None).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_send(&fx, Some("dept_lead"), "GET", &download, None, None).0, StatusCode::NOT_FOUND);
    // 列表页只列自己的
    let (_, list) = pg_visit(&fx, Some("staff_jj"), "GET", "/report-jobs", None, None);
    assert!(list.contains(&format!("/report-jobs/{task_id}")));
    let (_, list) = pg_visit(&fx, Some("dept_lead"), "GET", "/report-jobs", None, None);
    assert!(!list.contains(&format!("/report-jobs/{task_id}")));
    // 还没下载：审计一条没记；下载一次记一次
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'"), 0);
    let (status, _, pdf) = pg_send(&fx, Some("staff_jj"), "GET", &download, None, None);
    assert!(status == StatusCode::OK && pdf.starts_with(b"%PDF"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'"), 1);
    // 设备员被调离精密加工：范围不在了，拿不到文件
    fx.exec("UPDATE identity_mapping_divisions SET division='重型装配事业部' WHERE username='staff_jj'");
    let (status, _, _) = pg_send(&fx, Some("staff_jj"), "GET", &download, None, None);
    assert_eq!(status, StatusCode::NOT_FOUND, "范围不在了拿不到");
}

#[test]
fn 补出汇总包_排队期间后台已出过_后台拒做不重试() {
    let Some(fx) = pg_fixture() else { return };
    // 2026-01 点检月（早已封账，没有数据，摆渡检查不挡）：登记补出，先不跑后台
    let previous = ei_core::calendar::inspection_month_of(chrono::NaiveDate::from_ymd_opt(2026, 1, 10).unwrap());
    let form = format!("date={}&csrf_token={COOKIE}", previous.first_day);
    let (status, location, body) = pg_send(&fx, Some("dept_lead"), "POST", "/monthly", Some(&form), Some(COOKIE));
    assert_eq!(status, StatusCode::SEE_OTHER, "{}", String::from_utf8_lossy(&body).chars().take(300).collect::<String>());
    // 排队期间别处（后台定时）已出了这一版
    let now = ei_core::calendar::factory_now();
    crate::monthly_package::pg::generate_monthly_package(&fx.config, &mut fx.client(), previous, "后台", &now).expect("出包").expect("出了 v1");
    fx.run_worker();
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", location.as_deref().unwrap(), None, None);
    assert!(page.contains("没有做") && page.contains("已是最新版 v1"), "{}", page.chars().take(600).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1, "没有重复出版本");
    assert_eq!(fx.count("SELECT COUNT(*) FROM task_queue WHERE kind='report_monthly_resend' AND state='failed'"), 0);
}

#[test]
fn t49_名单导入跨事业部越权查看确认与下载错误行一律404() {
    let Some(fx) = pg_fixture() else { return };
    // 精密加工事业部的批次
    let batch = roster_batch(&fx);
    let form = format!("csrf_token={COOKIE}");
    // 重型装配事业部设备员（staff_zp）：查看批次、确认提交、导出错误行一律 404，不暴露他部批次是否存在
    let (get_st, _) = pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert_eq!(get_st, StatusCode::NOT_FOUND, "跨事业部查看导入批次必须 404");
    let (commit_st, _, _) = pg_send(&fx, Some("staff_zp"), "POST", &format!("/devices/import/{batch}/commit"), Some(&form), Some(COOKIE));
    assert_eq!(commit_st, StatusCode::NOT_FOUND, "跨事业部确认导入批次必须 404");
    let (err_st, _, _) = pg_send(&fx, Some("staff_zp"), "GET", &format!("/devices/import/{batch}/errors.xlsx"), None, None);
    assert_eq!(err_st, StatusCode::NOT_FOUND, "跨事业部下载错误行必须 404");
    // 同事业部设备员（staff_jj）仍可正常查看与确认
    let (ok_st, _) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert_eq!(ok_st, StatusCode::OK, "同事业部设备员应可查看本事业部导入批次");
}
