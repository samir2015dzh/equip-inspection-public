//! 工单 #88 验收测试（主系统部分）：漏检清单直达补报、导航待办数按账号范围数、标签勾选打印、异常清单导出改后台任务。
//! 采集端的提示文案与草稿清理见 `ei-collector/tests/flows.rs` 的「工单88」用例。

use crate::tests_pgweb::{PgFixture, pg_fixture, pg_report_file, pg_submission, pg_visit};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, shift_times};

const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";

fn get(fx: &PgFixture, user: &str, path: &str) -> String {
    let (status, body) = pg_visit(fx, Some(user), "GET", path, None, None);
    assert_eq!(status, StatusCode::OK, "{user} {path}");
    body
}

fn verdict(fx: &PgFixture, code: &str, day: NaiveDate, shift: &str) {
    let device = fx.device(code);
    fx.client()
        .execute(
            "INSERT INTO missed_shift_verdicts(device_id, biz_date, shift_key, frozen_at, division) VALUES ($1,$2,$3,$4,$5)",
            &[&device.id, &day.to_string(), &shift, &factory_now().to_rfc3339(), &device.division],
        )
        .expect("漏检结论");
}

/// 导航里某一项的待办数；没有数字返回 None。
fn badge(page: &str, href: &str) -> Option<i64> {
    let at = page.find(&format!(r#"href="{href}""#))?;
    let item = &page[at..at + page[at..].find("</a>")?];
    let digits: String = item.rsplit('>').nth(1).unwrap_or_default().chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// 不在 `staff_jj` 范围里的一台设备。
fn other_device(fx: &PgFixture) -> crate::devices::Device {
    let code: String = fx.client().query_one("SELECT code FROM devices WHERE division<>$1 ORDER BY id LIMIT 1", &[&JJ]).expect("别的事业部的设备").get(0);
    fx.device(&code)
}

#[test]
fn 漏检清单直达补报_设备日期班次都带过去_封账的与没权限的不给入口() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let recent = factory_now().date_naive() - Duration::days(1);
    let sealed = recent - Duration::days(70);
    verdict(&fx, "101-01", recent, "mid");
    verdict(&fx, "101-01", sealed, "mid");
    let page = get(&fx, "staff_jj", &format!("/missing?first={sealed}&last={recent}"));
    let link = format!("/exemption-batches?tab=backfill&amp;device_id={}&amp;biz_date={recent}&amp;shift=mid#backfill", device.id);
    assert!(page.contains(&link), "漏检那一行直达补报");
    assert!(!page.contains(&format!("biz_date={sealed}")), "已封账的点检月补报锁死，不给入口");

    let target = format!("/exemption-batches?tab=backfill&device_id={}&biz_date={recent}&shift=mid", device.id);
    let form = get(&fx, "staff_jj", &target);
    assert!(form.contains(r#"name="device" list="device-list""#) && form.contains(&format!(r#"name="biz_date" value="{recent}""#)));
    assert!(form.contains(r#"placeholder="输入编号或名称" value="101-01"#), "设备已填好");
    assert!(form.contains(r#"value="mid" checked"#) && !form.contains(r#"value="early" checked"#), "只勾漏检的那一班");

    // 没补报成（选「其他」没写说明）：刚才填的留着，不用重来
    let body = format!("csrf_token={CSRF}&device=101-01&biz_date={recent}&shifts=mid&reason=%E5%85%B6%E4%BB%96&detail=");
    let (_, refused) = pg_visit(&fx, Some("staff_jj"), "POST", "/exemption-batches/backfill", Some(&body), Some(CSRF));
    assert!(refused.contains(&format!(r#"name="biz_date" value="{recent}""#)) && refused.contains(r#"value="mid" checked"#), "{}", &refused[..400]);

    // 别的事业部的设备编号带进来：不替他填，也不报出是哪台
    let foreign = other_device(&fx);
    let form = get(&fx, "staff_jj", &format!("/exemption-batches?tab=backfill&device_id={}", foreign.id));
    assert!(form.contains(r#"placeholder="输入编号或名称" value="" required"#) && !form.contains(&foreign.name));
}

#[test]
fn 导航待办数_只数看得到的事业部_通知只对能处理的人数() {
    let Some(fx) = pg_fixture() else { return };
    let mine = fx.device("101-01");
    let foreign = other_device(&fx);
    let mut client = fx.client();
    for (n, device) in [&mine, &foreign, &foreign].into_iter().enumerate() {
        client
            .execute(
                "INSERT INTO held_records(submission_uuid, record_kind, device_id, division, reason, record_json, held_at) VALUES ($1,'submission',$2,$3,'作废令牌','{}','t')",
                &[&format!("held-{n}"), &device.id, &device.division],
            )
            .expect("拦截记录");
        client
            .execute("INSERT INTO notifications(kind, title, body, device_id, division, created_at) VALUES ('测试','标题','内容',$1,$2,'t')", &[&device.id, &device.division])
            .expect("通知");
    }
    client.execute("INSERT INTO notifications(kind, title, body, created_at, handled_at) VALUES ('测试','已处理的','内容','t','t')", &[]).expect("已处理通知");

    let admin = get(&fx, "it_admin", "/notifications");
    assert_eq!((badge(&admin, "/held"), badge(&admin, "/notifications")), (Some(3), Some(3)), "已处理的不算");
    let staff = get(&fx, "staff_jj", "/notifications");
    assert_eq!(badge(&staff, "/held"), Some(1), "原来数的是全厂的条数，点进去却只看到自己的");
    assert_eq!(badge(&staff, "/notifications"), None, "处理不了的人不挂数字");
    assert!(staff.contains("通知由设备部门或管理员处理") && staff.contains("等设备部门处理"), "说清找谁");
    assert!(!admin.contains("等设备部门处理"));
}

#[test]
fn 标签只打勾选的几台_勾了范围外的不算() {
    let Some(fx) = pg_fixture() else { return };
    let page = get(&fx, "staff_jj", "/labels");
    assert!(page.contains("只打其中几台") && page.contains(r#"name="device_ids""#));
    let (one, two, foreign) = (fx.device("101-01"), fx.device("101-02"), other_device(&fx));
    let (status, pdf) = pg_report_file(&fx, "staff_jj", &format!("/labels.pdf?layout=a4-21&device_ids={}&device_ids={}&device_ids={}", one.id, two.id, foreign.id));
    assert_eq!(status, StatusCode::OK);
    assert!(pdf.starts_with(b"%PDF"));
    let row = fx.client().query_one("SELECT scope, row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计");
    let (scope, rows): (String, i64) = (row.get(0), row.get(1));
    assert_eq!(rows, 2, "只打勾选的两台");
    assert!(scope.contains("勾选2台") && scope.contains("101-01、101-02") && !scope.contains(&foreign.code), "{scope}");
    // 只勾了范围外的：不会退回「打全部」
    let (_, _, refused) = crate::tests_pgweb::pg_send(&fx, Some("staff_jj"), "GET", &format!("/labels.pdf?device_ids={}", foreign.id), None, None);
    assert!(String::from_utf8_lossy(&refused).contains("没有可打印标签的设备"));
}

#[test]
fn 异常清单导出在后台做_只含账号范围内的_空清单也能导() {
    let Some(fx) = pg_fixture() else { return };
    let audited = |fx: &PgFixture| -> i64 { fx.client().query_one("SELECT row_count FROM export_audit ORDER BY id DESC LIMIT 1", &[]).expect("导出审计").get(0) };
    let (status, _) = pg_report_file(&fx, "staff_jj", "/events.xlsx");
    assert_eq!((status, audited(&fx)), (StatusCode::OK, 0), "一条也没有：表头照出，审计记 0 条");

    let day = factory_now().date_naive() - Duration::days(1);
    for (n, code) in ["101-01".to_string(), other_device(&fx).code].iter().enumerate() {
        let device = fx.backdate(&fx.device(code), 5);
        let item = crate::tests_pgweb::pg_first_item_name(&fx, &device);
        let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
        fx.import(&pg_submission(&fx, &device, &format!("uuid-t88-{n}"), day, Shift::Early, received, &[&item]));
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events"), 2);
    let (status, sheet) = pg_report_file(&fx, "staff_jj", "/events.xlsx");
    assert!(status == StatusCode::OK && sheet.starts_with(b"PK"));
    assert_eq!(audited(&fx), 1, "后台生成也只取账号看得到的事业部");
    pg_report_file(&fx, "it_admin", "/events.xlsx?state=open");
    assert_eq!(audited(&fx), 2);
    pg_report_file(&fx, "it_admin", "/events.xlsx?state=closed");
    assert_eq!(audited(&fx), 0, "页面筛选带进了后台任务");
}
