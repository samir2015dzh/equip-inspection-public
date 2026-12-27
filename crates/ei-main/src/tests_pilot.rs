//! #20 三期「设备身份、铭牌豁免、试点对账与清库、调拨」测试（#11 第 5、6、8 条与裁定③④，#4 第 8 条）。
//!
//! 每个测试在临时目录里建一套独立的主系统（crate::tests_pgweb::pg_fixture：样例模板 + 样例设备 8 台 + 演示身份映射）。
//! 时间一律用厂区时区的显式时刻或「前天」这类已出结论的班次，不依赖本机时区与当前钟点。
//! 演示账号：it_admin 管理员、dept_lead 设备部门、staff_jj 精密加工事业部设备员、staff_zp 重型装配事业部设备员。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/pilot.rs`）；本文件留下的用例照旧。

use crate::devices::{self, Device};
use crate::pilot::{self, CATEGORY_ABNORMAL_MISMATCH, CATEGORY_PAPER_ONLY};
use crate::tests::GATEWAY_SECRET;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::trial_purge;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, neighbor_shift, shift_of, shift_times};
use tower::ServiceExt;

/// 表单 CSRF 双提交口令（测试用，Cookie 与隐藏字段相同即可）。
const CSRF: &str = "abcdefabcdefabcdef";
const DIVISION_JJ: &str = "精密加工事业部";
const DIVISION_ZP: &str = "重型装配事业部";

fn post(path: String, form: String) -> (String, String) {
    (path, format!("{form}&csrf_token={CSRF}"))
}

// ---------------------------------------------------------------------------------------------
// 设备身份（#11 第 5 条）
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 铭牌损毁临时豁免期（#11 第 6 条）与 OCR 结论处理（裁定③：替身识别函数）
// ---------------------------------------------------------------------------------------------

#[test]
fn 设备详情页设铭牌豁免_当场提示与留痕可见_按权限与事业部范围() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let path = format!("/devices/{}/plate-waiver", device.id);
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("days=3&reason=铭牌被油污覆盖&csrf_token={CSRF}")), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已设铭牌损毁豁免 3 天"), "成功提示当场在设备详情页顶部");
    assert!(body.contains("生效中") && body.contains("铭牌被油污覆盖"), "卡片上看得到生效中的豁免与原因");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设铭牌损毁豁免期'"), 1, "留痕");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("days=2&reason=再设&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("未生效") && body.contains("已有生效中的铭牌豁免"), "失败原因当场提示");
    let waiver_id = fx.count("SELECT id FROM plate_waivers");
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &path, Some(&format!("revoke={waiver_id}&note=铭牌已补做&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("已撤销铭牌豁免") && body.contains("提前撤销"), "撤销结果与留痕在页面上可见");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &path, Some(&format!("days=3&reason=x&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::NOT_FOUND, "别的事业部 404");
    assert_eq!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&format!("days=3&reason=x&csrf_token={CSRF}")), Some(CSRF)).0, StatusCode::FORBIDDEN, "权限表里管理员没有设豁免权");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("days=9&reason=x&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("豁免天数只能是 1–7 天"));
    let (_, detail) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/devices/{}", device.id), None, None);
    assert!(detail.contains(&format!("档案号 device_id：<b>{}</b>", device.id)), "设备详情页显示不可变的档案号");
}

// ---------------------------------------------------------------------------------------------
// 试点标签与纸电双轨对账（#11 第 8 条）
// ---------------------------------------------------------------------------------------------

/// 造一张纸表登记 Excel。rows：（设备编号, 日期, 班次, 纸表已填, 纸表异常项）。
fn paper_xlsx(rows: &[(&str, &str, &str, &str, &str)]) -> Vec<u8> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    sheet.write_string(0, 0, "试点纸表登记").expect("写");
    for (column, title) in ["设备编号", "日期", "班次", "纸表已填", "纸表异常项"].iter().enumerate() {
        sheet.write_string(1, column as u16, *title).expect("写");
    }
    for (index, row) in rows.iter().enumerate() {
        for (column, value) in [row.0, row.1, row.2, row.3, row.4].iter().enumerate() {
            sheet.write_string(2 + index as u32, column as u16, *value).expect("写");
        }
    }
    workbook.save_to_buffer().expect("存")
}

/// 以 multipart 上传（字段 + 一个文件），返回（状态码, 页面文字）。网页接 PostgreSQL 测试库；
/// 同步函数（同 tests_pgweb::pg_visit：同步 PostgreSQL 客户端不能在 tokio 运行时线程里用，这里临时起运行时发请求）。
fn upload(fx: &PgFixture, user: &str, path: &str, fields: &[(&str, &str)], file: (&str, &str, Vec<u8>)) -> (StatusCode, String) {
    let boundary = "----pilot-test-boundary";
    let mut body = Vec::new();
    for (name, value) in fields.iter().chain([("csrf_token", CSRF)].iter()) {
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
    }
    let (field, filename, data) = file;
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
    body.extend(data);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header("Remote-User", user)
        .header("X-Auth-Gateway-Secret", GATEWAY_SECRET)
        .header("Cookie", format!("ei_csrf={CSRF}"))
        .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
        .body(Body::from(body))
        .expect("请求");
    let (status, bytes) = send_raw(fx, request);
    (status, String::from_utf8_lossy(&bytes).to_string())
}

/// 发一个请求给接 PostgreSQL 的网页，返回（状态码, 应答体原始字节）（下载 Excel 等二进制用）。
fn send_raw(fx: &PgFixture, request: Request<Body>) -> (StatusCode, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        (status, axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体").to_vec())
    })
}

/// 同 `reconcile_scene`，造在 PostgreSQL 测试库里（网页用例用）。
fn reconcile_scene_pg(fx: &PgFixture) -> (NaiveDate, Vec<u8>) {
    let a = fx.backdate(&fx.device("101-01"), 5);
    let b = fx.backdate(&fx.device("101-02"), 5);
    for device in [&a, &b] {
        crate::pg::write_tx(&mut fx.client(), "设试点标签", |tx| pilot::pg::set_pilot_tag(tx, device, "首批试点", "测试")).expect("设标签");
    }
    let day = factory_now().date_naive() - Duration::days(2);
    let in_shift = |shift: Shift| shift_times(day, shift).starts_at + Duration::hours(1);
    let item = pg_first_item_name(fx, &a);
    fx.import(&pg_submission(fx, &a, "uuid-pilot-0001", day, Shift::Night, in_shift(Shift::Night), &[]));
    fx.import(&pg_submission(fx, &a, "uuid-pilot-0002", day, Shift::Mid, in_shift(Shift::Mid), &[]));
    fx.import(&pg_submission(fx, &b, "uuid-pilot-0003", day, Shift::Night, in_shift(Shift::Night), &[&item]));
    let text = day.to_string();
    let sheet = paper_xlsx(&[
        ("101-01", &text, "晚", "是", ""),
        ("101-01", &text, "早班", "", ""),
        ("101-02", &text, "晚", "是", "别的异常项"),
        ("101-02", &text, "中", "否", ""),
        ("101-02", &text, "夜班", "是", ""),
        ("999-99", &text, "早", "是", ""),
    ]);
    (day, sheet)
}

#[test]
fn 试点对账页_上传出报告_写明考核以纸表为准_导出先记审计() {
    let Some(fx) = pg_fixture() else { return };
    let (day, sheet) = reconcile_scene_pg(&fx);
    let text = day.to_string();
    let fields = [("pilot_tag", "首批试点"), ("first_day", text.as_str()), ("last_day", text.as_str())];
    let (status, body) = upload(&fx, "dept_lead", "/pilot", &fields, ("file", "纸表.xlsx", sheet.clone()));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("考核以纸表为准"), "结果页写明口径");
    assert!(body.contains("已完成对账") && body.contains("999-99") && body.contains("夜班"), "没参与对账的行当场提示");
    assert!(body.contains(CATEGORY_PAPER_ONLY) && body.contains(CATEGORY_ABNORMAL_MISMATCH));
    let run_id = fx.count("SELECT id FROM pilot_reconciliations");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='纸电双轨对账'"), 1);
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/pilot", None, None);
    assert!(page.contains("考核以纸表为准") && page.contains(&format!("/pilot/{run_id}")), "对账页列出历次对账");
    let (_, filtered) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/pilot/{run_id}?category=%E4%B8%80%E8%87%B4%C2%B7%E5%B7%B2%E5%A1%AB"), None, None);
    assert!(filtered.contains("一致·已填（1 条）"), "按类别筛选");
    // 报告导出：先记导出审计，再给文件；报告首页写明口径
    let request = Request::builder()
        .uri(format!("/pilot/{run_id}/report.xlsx"))
        .header("Remote-User", "dept_lead")
        .header("X-Auth-Gateway-Secret", GATEWAY_SECRET)
        .body(Body::empty())
        .expect("请求");
    let (status, bytes) = send_raw(&fx, request);
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM export_audit WHERE kind='{}' AND row_count=6", crate::audit_trail::EXPORT_PILOT_REPORT)), 1, "导出审计记了条数");
    let rows = crate::templates_store::read_first_sheet(&bytes).expect("读报告");
    assert!(rows.iter().flatten().any(|cell| cell.contains("考核以纸表为准")), "报告首页写明考核以纸表为准");
    // 失败当场提示：日期范围不对、范围下没有设备
    let (_, body) = upload(&fx, "dept_lead", "/pilot", &[("first_day", text.as_str()), ("last_day", "2000-01-01")], ("file", "纸表.xlsx", sheet.clone()));
    assert!(body.contains("请填对日期范围"));
    // 授权：事业部设备员没有对账权限
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/pilot", None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", &format!("/pilot/{run_id}/report.xlsx"), None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit"), 1, "被拒的导出不记审计、不给文件");
}

#[test]
fn 试点标签仅管理员可设_留空移出试点_留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("201-01");
    let (path, form) = post(format!("/devices/{}/pilot-tag", device.id), "pilot_tag=首批试点".into());
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "POST", &path, Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN);
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(CSRF));
    assert!(body.contains("试点标签已设为「首批试点」"));
    assert_eq!(pilot::pg::pilot_tag_of(&mut fx.client(), device.id).expect("查").as_deref(), Some("首批试点"));
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&format!("pilot_tag=&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("已移出试点"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设试点标签'"), 2);
}

// ---------------------------------------------------------------------------------------------
// 试运行清库（#11 第 8 条，裁定④）
// ---------------------------------------------------------------------------------------------

// ---------------------------------------------------------------------------------------------
// 跨事业部调拨与调拨前历史可见权（#4 第 8 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 调拨后历史归属固化_新事业部默认看不到调拨前历史_管理员授权后可见_撤销后又不可见() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 3);
    let (day, shift) = shift_of(&factory_now());
    fx.import(&pg_submission(&fx, &device, "uuid-transfer-0001", day, shift, factory_now(), &[]));
    let record_id = fx.count("SELECT id FROM submissions");
    let record_path = format!("/records/{record_id}");
    let transfer_path = format!("/devices/{}/transfer", device.id);
    // 设备员没有调拨权；同事业部同班组不算调拨；原因必填
    let form = format!("to_division={DIVISION_ZP}&to_team=二班&reason=产线调整&csrf_token={CSRF}");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &transfer_path, Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN);
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &transfer_path, Some(&format!("to_division={DIVISION_JJ}&to_team={}&reason=x&csrf_token={CSRF}", device.team)), Some(CSRF));
    assert!(body.contains("调入事业部/班组与现在相同"));
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &transfer_path, Some(&format!("to_division={DIVISION_ZP}&reason=&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains("调拨原因必填"));
    let (status, body) = pg_visit(&fx, Some("dept_lead"), "POST", &transfer_path, Some(&form), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已调拨到") && body.contains("调拨前的记录仍记在原事业部名下"), "成功当场提示");
    let moved = devices::pg::get_device(&mut fx.client(), device.id).expect("查").expect("在");
    assert_eq!((moved.division.as_str(), moved.team.as_str()), (DIVISION_ZP, "二班"));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM teams WHERE division='{DIVISION_ZP}' AND name='二班'")), 1, "调入事业部没有的班组一并建上");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE division='{DIVISION_JJ}'")), 1, "已有记录的归属不随调拨漂移");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设备调拨'"), 1);
    assert!(fx.client().execute("DELETE FROM device_transfers", &[]).is_err(), "调拨记录只追加");
    // 新事业部设备员：设备归他管了，但调拨前的记录默认看不到
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/{}", device.id), None, None).0, StatusCode::OK);
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &record_path, None, None).0, StatusCode::NOT_FOUND, "调拨前历史默认不可见");
    let (_, list) = pg_visit(&fx, Some("staff_zp"), "GET", "/records", None, None);
    assert!(!list.contains(&format!("href=\"{record_path}\"")), "记录列表里也没有");
    let (_, detail) = pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/{}", device.id), None, None);
    assert!(!detail.contains(&format!("href=\"{record_path}\"")), "设备详情页近期记录里也没有");
    // 原事业部设备员照样能查调拨前的记录
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", &record_path, None, None).0, StatusCode::OK);
    // 授权仅管理员
    let grant_path = format!("/devices/{}/history-grant", device.id);
    let grant_form = format!("division={DIVISION_ZP}&csrf_token={CSRF}");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "POST", &grant_path, Some(&grant_form), Some(CSRF)).0, StatusCode::FORBIDDEN);
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &grant_path, Some(&grant_form), Some(CSRF));
    assert!(body.contains(&format!("已授权 {DIVISION_ZP} 查看")), "授权结果当场提示");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &record_path, None, None).0, StatusCode::OK, "授权后可见");
    let (_, list) = pg_visit(&fx, Some("staff_zp"), "GET", "/records", None, None);
    assert!(list.contains(&format!("href=\"{record_path}\"")));
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &grant_path, Some(&grant_form), Some(CSRF));
    assert!(body.contains("已有查看"), "重复授权当场提示");
    let grant_id = fx.count("SELECT id FROM device_history_grants");
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &grant_path, Some(&format!("revoke={grant_id}&csrf_token={CSRF}")), Some(CSRF));
    assert!(body.contains(&format!("已撤销 {DIVISION_ZP} 查看")), "撤销结果当场提示");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &record_path, None, None).0, StatusCode::NOT_FOUND, "撤销后又不可见");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('授权调拨前历史可见','撤销调拨前历史可见权')"), 2, "授权与撤销都留痕");
}

#[test]
fn 调拨过的设备_新旧事业部的报表和矩阵各列各的那一段_相加等于全厂_授权后新事业部也看得到以前的() {
    // 矩阵、期间报表、接口按同一条「这一班归哪个事业部」过滤（#4 第 8 条；用户 2026-12-30 定：设备调走后，原事业部过去的报表照列）
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), 12);
    let now = factory_now();
    let today = now.date_naive();
    let since = today - Duration::days(3);
    // 3 天前调拨到重型装配（调拨表只追加，直接按历史时刻落一条）
    let mut client = fx.client();
    client
        .execute(
            "INSERT INTO device_transfers(device_id, from_division, from_team, to_division, to_team, transferred_at, transferred_by, reason) VALUES ($1,$2,$3,$4,'',$5,'dept_lead','产线调整')",
            &[&device.id, &DIVISION_JJ, &device.team, &DIVISION_ZP, &ei_core::calendar::moment_text(&(now - Duration::days(3)))],
        )
        .expect("调拨");
    client.execute("UPDATE devices SET division=$1, team='' WHERE id=$2", &[&DIVISION_ZP, &device.id]).expect("改归属");
    let device = devices::pg::get_device(&mut client, device.id).expect("查").expect("在");
    let zp = crate::scope::Scope::divisions(vec![DIVISION_ZP.to_string()]);
    let whole = crate::scope::Scope::whole_factory();
    let jj = crate::scope::Scope::divisions(vec![DIVISION_JJ.to_string()]);
    // 报表：新事业部只算调拨日及之后的班次，原事业部只算调拨日之前的，两边相加正好是全厂的
    let (first, last) = (today - Duration::days(8), today - Duration::days(1));
    let tally_of = |scope: &crate::scope::Scope| {
        let view = pilot::pg::shift_view(&mut fx.client(), scope).expect("范围");
        crate::reporting::pg::period_report(&mut fx.client(), &view, vec![device.clone()], first, last, &now).expect("报表").by_device[0].1.clone()
    };
    let missing_of = |scope: &crate::scope::Scope| tally_of(scope).missing;
    assert!(tally_of(&zp).details.iter().all(|d| d.biz_date >= since.to_string()), "问题明细里没有调拨日之前的班次");
    let (all_missing, zp_missing) = (missing_of(&whole), missing_of(&zp));
    assert!(zp_missing > 0 && zp_missing < all_missing, "新事业部不算调拨日之前的漏检：{zp_missing} / {all_missing}");
    assert!(tally_of(&jj).details.iter().all(|d| d.biz_date < since.to_string()), "原事业部不再列调走之后的班次");
    assert_eq!(zp_missing + missing_of(&jj), all_missing, "两个事业部相加等于全厂");
    // 整张报表：原事业部的设备名单里还有它；期间从调走之后算起就没有了
    let listed = |scope: &crate::scope::Scope, first: NaiveDate| {
        let mut client = fx.client();
        let devices = crate::reporting::pg::devices_in_period(&mut client, scope, first).expect("设备");
        let view = pilot::pg::shift_view(&mut client, scope).expect("范围");
        let report = crate::reporting::pg::period_report(&mut client, &view, devices, first, last, &now).expect("报表");
        assert_eq!(report.by_division.iter().map(|(_, t)| t.missing).sum::<i64>(), report.overall.missing, "各事业部相加等于合计");
        (report.by_device.iter().any(|(d, _)| d.id == device.id), report.overall.missing)
    };
    assert!(listed(&jj, first).0, "原事业部过去的报表照列");
    assert!(!listed(&jj, since + Duration::days(1)).0, "调走之后的日子不再列");
    assert_eq!(listed(&jj, first).1 + listed(&zp, first).1, listed(&whole, first).1, "全部设备也是两边相加等于全厂");
    // 只读接口带 division 参数查，与该事业部自己看到的是同一个数
    let (_, token) = crate::tests::pg_issue(&fx, &["reports"], None);
    let missing_by_api = |query: &str| {
        let path = format!("/stats/completion?from={first}&to={last}{query}");
        let (status, body) = crate::tests::pg_api_get(&fx, &path, Some(&token));
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"]["overall"]["missing"].as_i64().expect("漏检数")
    };
    assert_eq!(missing_by_api(&format!("&division={}", crate::tests_collector::urlencode(DIVISION_JJ))), listed(&jj, first).1);
    assert_eq!(missing_by_api(&format!("&division={}", crate::tests_collector::urlencode(DIVISION_ZP))), listed(&zp, first).1);
    assert_eq!(missing_by_api(""), listed(&whole, first).1);
    // 年度汇总：全厂那张里这台设备在新旧事业部名下各一行，各算各的班次；事业部自己导出的就是其中自己那一行
    let year_rows = |scope: &crate::scope::Scope| -> Vec<(String, usize)> {
        // 点检年从 12 月 21 日起算，建档到今天这十几天可能跨两个年度：两年都出，按事业部加起来
        let year_of = |day: NaiveDate| -> i32 { ei_core::calendar::inspection_month_of(day).file_label()[..4].parse().expect("年份") };
        let mut shifts: std::collections::BTreeMap<String, usize> = Default::default();
        for year in year_of(today - Duration::days(12))..=year_of(today) {
            for division in crate::sheets::pg::summary_divisions(&mut fx.client(), scope, year, &now).expect("年度汇总") {
                for row in division.devices.iter().filter(|row| row.device.id == device.id) {
                    *shifts.entry(division.division.clone()).or_default() += row.months.iter().flatten().map(|month| month.shifts).sum::<usize>();
                }
            }
        }
        shifts.into_iter().collect()
    };
    let (yearly, jj_year, zp_year) = (year_rows(&whole), year_rows(&jj), year_rows(&zp));
    assert!(jj_year.len() == 1 && zp_year.len() == 1 && jj_year[0].1 > 0 && zp_year[0].1 > 0, "{jj_year:?} {zp_year:?}");
    assert!(yearly.len() == 2 && yearly.contains(&jj_year[0]) && yearly.contains(&zp_year[0]), "{yearly:?}");
    // 矩阵：调拨日之前的格子显示「调」
    let month = ei_core::calendar::inspection_month_of(since);
    let view = pilot::pg::shift_view(&mut fx.client(), &zp).expect("范围");
    let ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).expect("判定账");
    let matrix = crate::reporting::pg::build_matrix_from_ledger(&mut client, &ledger, &device, month, &now, &view).expect("矩阵");
    let days = month.days();
    for row in &matrix.rows {
        for (index, cells) in row.days.iter().enumerate() {
            let hidden = days[index] < since;
            assert!(cells.iter().all(|c| (c.text == crate::reporting::MARK_TRANSFERRED) == hidden), "{} 第 {index} 天", row.item_name);
        }
    }
    let path = format!("/matrix?device_id={}&month={}", device.id, month.file_label());
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &path, None, None);
    let hidden_any = days.iter().any(|d| *d < since);
    assert_eq!(page.contains(r#"title="设备调拨：那天不在本事业部名下（未授权查看）""#), hidden_any, "新事业部设备员的矩阵页");
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &path, None, None);
    assert!(!page.contains(r#"title="设备调拨：那天不在本事业部名下（未授权查看）""#), "设备部门不受限");
    // 原事业部设备员仍能打开这台设备的矩阵，看到的是调走之前那段；没管过它的事业部打不开
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", &path, None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(r#"title="设备调拨：那天不在本事业部名下（未授权查看）""#), "调走之后的日子显示「调」");
    let other = crate::scope::Scope::divisions(vec!["冲压事业部".into()]);
    assert!(pilot::pg::device_for_matrix(&mut fx.client(), &other, device.id).expect("查").is_none());
    // 管理员授权本事业部看调拨前历史后放开
    crate::pg::write_tx(&mut client, "授权调拨前历史", |tx| pilot::pg::grant_history(tx, &device, DIVISION_ZP, "it_admin")).expect("授权");
    assert_eq!(missing_of(&zp), all_missing, "授权后与全厂口径一致");
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &path, None, None);
    assert!(!page.contains(r#"title="设备调拨：那天不在本事业部名下（未授权查看）""#), "授权后矩阵不再遮挡");
}

// ---------------------------------------------------------------------------------------------
// 二期页面（标签、停用确认页、API 令牌、备份页留痕）改接 PostgreSQL 的冒烟（工单 #43）：
// 只验本组改过的取数与写事务能跑通、同一请求里不重复借用连接；完整业务口径的用例在 tests.rs
// ---------------------------------------------------------------------------------------------

#[test]
fn 二期页面接_postgresql_标签打印留痕_停用确认页_api令牌签发吊销() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    // 标签页与 PDF：下载 PDF 前记操作留痕与导出审计（同一个短写事务）；越权 404
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/labels", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(DIVISION_JJ) && !page.contains(DIVISION_ZP), "设备员只看到本事业部的班组");
    // 标签 PDF 是后台报表任务（#43 第 5 条）：发起 → 后台排版 → 下载；留痕与审计在下载那一刻记
    let (status, pdf) = crate::tests_pgweb::pg_report_file(&fx, "staff_jj", &format!("/labels.pdf?device_id={}", device.id));
    assert_eq!(status, StatusCode::OK);
    assert!(pdf.starts_with(b"%PDF"), "交出 PDF");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'"), 1);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM export_audit WHERE kind='{}' AND row_count=1", crate::audit_trail::EXPORT_LABELS)), 1);
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/labels.pdf?device_id={}", device.id), None, None).0, StatusCode::NOT_FOUND);
    // 停用确认页（经 with_device_pg）：别的事业部 404
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/devices/{}/retire", device.id), None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&device.code));
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/{}/retire", device.id), None, None).0, StatusCode::NOT_FOUND);
    // API 令牌：签发（明文只显示这一次）→ 吊销 → 重复吊销提示 → 全部吊销
    let form = format!("name=对接测试&divisions={}&endpoint_sets=lists&valid_days=30&csrf_token={CSRF}", urlencode(DIVISION_JJ));
    let (status, page) = pg_visit(&fx, Some("it_admin"), "POST", "/api-tokens", Some(&form), Some(CSRF));
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("已签发令牌 #1"), "{}", page.chars().take(300).collect::<String>());
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/api-tokens", Some(&format!("name=&csrf_token={CSRF}")), Some(CSRF));
    assert!(page.contains("没有签发"), "不合要求当场提示");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/api-tokens/1/revoke", Some(&format!("reason=测试&csrf_token={CSRF}")), Some(CSRF));
    assert!(page.contains("令牌 #1 已吊销"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/api-tokens/1/revoke", Some(&format!("reason=测试&csrf_token={CSRF}")), Some(CSRF));
    assert!(page.contains("已经是吊销状态"), "重复吊销不重复处理");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/api-tokens/revoke-all", Some(&format!("confirm=1&csrf_token={CSRF}")), Some(CSRF));
    assert!(page.contains("已吊销全部令牌 0 个"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='签发 API 令牌'"), 1);
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/api-tokens", None, None).0, StatusCode::FORBIDDEN);
    // 备份页（操作库照旧在备份车道）：管理员能打开
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None).0, StatusCode::OK);
}

/// 工单 #77③（项目方 2026-12-23 定：试运行数据清理后从清理时刻起算应检，之前的班次不判、不计入分母）。
/// 清理前近三天早班都点检了、其余班次漏检已冻结；清理后再跑漏检冻结，被清的设备一条漏检都不许写回来。
#[test]
fn t77_3_试运行清理后_清理前的班次不再判漏检_不计入分母_没清的设备照常判() {
    let Some(fx) = pg_fixture() else { return };
    let cleared = fx.backdate(&fx.device("101-01"), 20);
    let kept = fx.backdate(&fx.device("101-02"), 20);
    let now = factory_now();
    let today = now.date_naive();
    for back in 1..=3 {
        let day = today - Duration::days(back);
        let received_at = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
        fx.import(&pg_submission(&fx, &cleared, &format!("t77-3-0000000000000000000000000{back}"), day, Shift::Early, received_at, &[]));
    }
    let verdicts = |device: &Device| fx.count(&format!("SELECT COUNT(*) FROM missed_shift_verdicts WHERE device_id={}", device.id));
    crate::ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结");
    let (cleared_before, kept_before) = (verdicts(&cleared), verdicts(&kept));
    assert!(cleared_before > 0 && kept_before > cleared_before, "清理前两台都有漏检，点检过三个早班的那台少三条：{cleared_before} / {kept_before}");

    let targets = vec![trial_purge::Target { id: cleared.id, code: cleared.code.clone() }];
    trial_purge::pg::purge(&fx.config, &mut fx.test_db.migrator_client(), &targets, "设备编号：101-01", "运维员", "试点结束").expect("清理");
    assert_eq!(verdicts(&cleared), 0, "清理把漏检结论删干净");

    // 后台下一轮漏检冻结（回看 7 天）：被清的设备不写回任何漏检；没清的设备不受影响
    let later = factory_now();
    crate::ledger::pg::freeze_missed_shifts(&mut fx.client(), &later).expect("再冻结");
    assert_eq!(verdicts(&cleared), 0, "清理前的班次（含点检过的三个早班）不许被重新判成漏检");
    assert_eq!(verdicts(&kept), kept_before, "没清的设备照常");

    // 判定与分母：清理前已结束的班次不算应检；清理时正在进行的班次没有记录也不算应检
    let mut client = fx.client();
    let (first, last) = (today - Duration::days(6), today + Duration::days(1));
    let ledger = crate::ledger::pg::load(&mut client, vec![cleared.clone()], first, last).expect("台账");
    assert_eq!(ledger.state(&cleared, today - Duration::days(1), Shift::Early, &later), crate::ledger::ShiftState::NotRequired);
    let (current_day, current_shift) = shift_of(&later);
    assert_eq!(ledger.state(&cleared, current_day, current_shift, &later), crate::ledger::ShiftState::NotRequired, "清理时正在进行的班次不强求重交");
    let (next_day, next_shift) = neighbor_shift(current_day, current_shift, 1);
    assert_ne!(ledger.state(&cleared, next_day, next_shift, &later), crate::ledger::ShiftState::NotRequired, "清理之后开始的班次照常应检");
    let tally = crate::ledger::pg::tally_period(&mut client, vec![cleared.clone()], first, today - Duration::days(1), &later).expect("汇总").overall;
    assert_eq!((tally.on_time, tally.late, tally.missing), (0, 0, 0), "清理前的班次不计入分母");

    // 清理之后在当前班次交了的，照常按时刻判
    fx.import(&pg_submission(&fx, &cleared, "t77-3-00000000000000000000000009", current_day, current_shift, factory_now(), &[]));
    let ledger = crate::ledger::pg::load(&mut client, vec![cleared.clone()], first, last).expect("台账");
    assert_ne!(ledger.state(&cleared, current_day, current_shift, &factory_now()), crate::ledger::ShiftState::NotRequired, "清理后交的记录照常算");
}

/// 表单值的百分号编码（中文事业部名放进表单用）。
fn urlencode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
