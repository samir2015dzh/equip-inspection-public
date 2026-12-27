//! 工单 #78③④ 验收测试（主系统，内网）。
//!
//! #78④：名单导入的「新增」行，班组在本事业部还没建的，预检页当场拒绝这一行、请先到班组页新建，提示与手工新增设备
//! 一个说法（页面走一遍的用例在本文件末尾；预检与确认两步的函数级用例在 tests_pg43「名单导入」一组旁）。
//!
//! #78③：读 Excel 时分清「日期格」与「数值格」。
//! 读表函数 `templates_store::read_first_sheet_cells` 三处在用，各有用例：
//!   - 设备名单导入：「制造日期」是日期格时读成日期文本（修复前存成序列号 42156）；是数值格时预检页当场提示
//!     「数值格式存不住末尾的 0……请把这一列设成文本后重新上传」；
//!   - 点检模板导入：数值格（0.5）读出来不变；「正常范围」被 Excel 自动改成日期的格子不许被当成范围解析；
//!   - 「上次精度检测时间」导入：日期格照认；日期格式的格子里只键了年份的不许折成 1905 年。
//!
//! 造表一律用 rust_xlsxwriter 写真正的日期格、数值格（不是文本），数据全部虚构。
//! 演示账号同 tests_maintenance：staff_jj 精密加工事业部（101-xx）。

use crate::templates_store::{CellKind, read_first_sheet, read_first_sheet_cells};
use crate::tests::GATEWAY_SECRET;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_report_job, pg_visit};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::NaiveDate;
use tower::ServiceExt;
use Cell::{Date, Number, NumberShownAsDate, Text};

const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";
/// 预检页上「制造日期是数值格」那句提示里的办法（项目方 2026-12-23 定的措辞）。
const HINT_SET_COLUMN_TEXT: &str = "请把这一列设成文本后重新上传";

/// 测试表里一个格子的写法。
#[derive(Clone, Copy)]
enum Cell<'a> {
    /// 文本格
    Text(&'a str),
    /// 数值格（常规格式）
    Number(f64),
    /// 日期格：数值 + 日期格式（在 Excel 里键入 2015-6-1 默认就是这种）
    Date(u16, u8, u8),
    /// 设成了日期格式的格子里键了一个数（如只键年份 2008）：存的是这个数，带日期格式
    NumberShownAsDate(f64),
}

/// 按行列造一张 xlsx（第一个工作表）。
fn xlsx(rows: &[&[Cell<'_>]]) -> Vec<u8> {
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    let date_format = rust_xlsxwriter::Format::new().set_num_format("yyyy-mm-dd");
    for (r, row) in rows.iter().enumerate() {
        for (c, cell) in row.iter().enumerate() {
            let (r, c) = (r as u32, c as u16);
            match *cell {
                Cell::Text(text) => sheet.write_string(r, c, text).map(|_| ()),
                Cell::Number(value) => sheet.write_number(r, c, value).map(|_| ()),
                Cell::Date(year, month, day) => {
                    let date = rust_xlsxwriter::ExcelDateTime::from_ymd(year, month, day).expect("日期");
                    sheet.write_datetime_with_format(r, c, &date, &date_format).map(|_| ())
                }
                Cell::NumberShownAsDate(value) => sheet.write_number_with_format(r, c, value, &date_format).map(|_| ()),
            }
            .expect("写格子");
        }
    }
    workbook.save_to_buffer().expect("保存")
}

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("日期")
}

/// 以 multipart 上传一个文件（同 tests_pilot 的写法），返回（状态码, 页面文字）。
fn upload(fx: &PgFixture, user: &str, path: &str, data: Vec<u8>) -> (StatusCode, String) {
    let boundary = "----t78-test-boundary";
    let mut body = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"csrf_token\"\r\n\r\n{CSRF}\r\n").into_bytes();
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"名单.xlsx\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes());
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
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体");
        (status, String::from_utf8_lossy(&bytes).to_string())
    })
}

/// 预检页（或批次页）上某个编号那一行的 HTML。
fn page_row<'a>(page: &'a str, code: &str) -> &'a str {
    let marker = format!("<td>{code}</td>");
    let start = page.find(&marker).unwrap_or_else(|| panic!("页面上没有 {code} 这一行"));
    let rest = &page[start..];
    &rest[..rest.find("</tr>").unwrap_or(rest.len())]
}

/// 预检页上「确认提交」要用的批次编号。
fn batch_on_page(page: &str) -> i64 {
    let rest = page.split("/devices/import/").nth(1).expect("预检页带批次地址");
    rest.chars().take_while(char::is_ascii_digit).collect::<String>().parse().expect("批次编号")
}

/// 读成文本：日期格是日期（修复前是序列号 42156），数值格、文本格照旧。
#[test]
fn t78_3_读表_日期格读成日期文本_数值格与文本格照旧() {
    let bytes = xlsx(&[&[Date(2015, 6, 1), Number(0.5), Number(12.0), Number(2008.10), Text(" 2008.10 "), NumberShownAsDate(2008.0)]]);
    let rows = read_first_sheet(&bytes).map_err(|e| e.0).expect("读表");
    assert_eq!(rows[0], ["2015-06-01", "0.5", "12", "2008.1", "2008.10", "2008"]);
    // 每一格是哪种格子也读得出：日期格式的格子里只键了年份的不是日期，按数值格读
    let kinds: Vec<CellKind> = read_first_sheet_cells(&bytes).map_err(|e| e.0).expect("读表")[0].iter().map(|cell| cell.kind).collect();
    assert_eq!(kinds, [CellKind::Date(day("2015-06-01")), CellKind::Number, CellKind::Number, CellKind::Number, CellKind::Text, CellKind::Number]);
}

/// 设备名单导入（页面走一遍）：「制造日期」是日期格的存成 2015-06-01；是数值格的，预检页在那一行当场提示、说清原因和办法；
/// 文本格、读到的值与现档相同的行不提示。确认提交后档案里是读到的值。
#[test]
fn t78_3_名单导入_制造日期是日期格读成日期_是数值格预检页当场提示() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    // 101-02 现档的制造日期已是「2008.1」：表里数值格读到的也是 2008.1，没有要改的，不打扰导入人
    let kept = fx.device("101-02");
    crate::pg::write_tx(&mut client, "备现档", |tx| {
        let mut profile = crate::device_profile::pg::load(tx, kept.id)?;
        profile.made_on = "2008.1".into();
        crate::device_profile::pg::save(tx, kept.id, &profile)
    })
    .expect("备现档");
    let existing = fx.device("101-01");
    let header: &[Cell<'_>] = &[Text("设备编号"), Text("设备名称"), Text("事业部"), Text("制造日期")];
    let bytes = xlsx(&[
        header,
        &[Text("T78-DATE"), Text("日期格新设备"), Text(JJ), Date(2015, 6, 1)],
        &[Text("T78-NUM"), Text("数值格新设备"), Text(JJ), Number(2008.10)],
        &[Text("T78-TEXT"), Text("文本格新设备"), Text(JJ), Text("2008.10")],
        &[Text("101-01"), Text(existing.name.as_str()), Text(JJ), Number(2008.5)],
        &[Text("101-02"), Text(kept.name.as_str()), Text(JJ), Number(2008.10)],
    ]);
    let (status, page) = upload(&fx, "staff_jj", "/devices/import", bytes);
    assert_eq!(status, StatusCode::OK, "{}", page.chars().take(600).collect::<String>());
    assert!(page.contains("预检结果") && page.contains("新增 3 · 更新 1 · 无变化 1 · 错误 0"), "{}", page.split("预检结果").nth(1).unwrap_or(&page).chars().take(600).collect::<String>());
    // 数值格：当场提示，带读到的值、原因、办法
    let numeric_new = page_row(&page, "T78-NUM");
    assert!(numeric_new.contains("读到的是「2008.1」") && numeric_new.contains("存不住末尾的 0") && numeric_new.contains(HINT_SET_COLUMN_TEXT), "{numeric_new}");
    let numeric_update = page_row(&page, "101-01");
    assert!(numeric_update.contains("制造日期： → 2008.5") && numeric_update.contains(HINT_SET_COLUMN_TEXT), "{numeric_update}");
    // 日期格、文本格、没有要改的行：不提示
    for quiet in ["T78-DATE", "T78-TEXT", "101-02"] {
        assert!(!page_row(&page, quiet).contains(HINT_SET_COLUMN_TEXT), "{quiet} 不该提示：{}", page_row(&page, quiet));
    }
    assert_eq!(page.matches(HINT_SET_COLUMN_TEXT).count(), 2, "只在两行数值格上提示");

    // 确认提交：日期格存成完整日期（修复前是 42156），文本格原样，数值格是读到的值
    let batch = batch_on_page(&page);
    let form = format!("csrf_token={CSRF}");
    let (_, job) = pg_report_job(&fx, "staff_jj", "POST", &format!("/devices/import/{batch}/commit"), Some(&form), Some(CSRF)).expect("确认导入");
    assert!(job.contains("失败 0 行"), "{}", job.chars().take(800).collect::<String>());
    let made_on = |code: &str| crate::device_profile::pg::load(&mut fx.client(), fx.device(code).id).expect("读出表信息").made_on;
    assert_eq!(made_on("T78-DATE"), "2015-06-01");
    assert_eq!(made_on("T78-TEXT"), "2008.10");
    assert_eq!(made_on("T78-NUM"), "2008.1");
    assert_eq!(made_on("101-01"), "2008.5");
    // 提交后回批次页，提示还在预检那一栏，事后查得到
    let (_, batch_page) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/devices/import/{batch}"), None, None);
    assert!(page_row(&batch_page, "T78-NUM").contains(HINT_SET_COLUMN_TEXT));
    // 导入说明里写明这一列怎么填
    let (_, devices_page) = pg_visit(&fx, Some("staff_jj"), "GET", "/devices", None, None);
    assert!(devices_page.contains("「制造日期」这一列请在 Excel 里设成文本格式再填"), "导入说明");
}

/// 名单导出的表原样导回：没有一格是数值格，没有一行要提示（导出时「制造日期」列设成了文本格式，接着填 2008.10 不会被 Excel 改成数）。
#[test]
fn t78_3_名单导出原样导回_制造日期不是数值格_不提示() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    crate::pg::write_tx(&mut fx.client(), "备现档", |tx| {
        let mut profile = crate::device_profile::pg::load(tx, device.id)?;
        profile.made_on = "2008.10".into();
        crate::device_profile::pg::save(tx, device.id, &profile)
    })
    .expect("备现档");
    let (status, _, exported) = crate::tests_pgweb::pg_send(&fx, Some("staff_jj"), "GET", "/devices.xlsx", None, None);
    assert_eq!(status, StatusCode::OK);
    let parsed = crate::device_import::parse_rows(&exported).expect("认得导出的表");
    let sheet_device = |code: &str| parsed.iter().find(|(_, c, _)| c == code).and_then(|(_, _, row)| row.clone().ok()).expect("有这一行");
    assert_eq!(sheet_device("101-01").profile.changes(&Default::default()).iter().find(|c| c.0 == "制造日期").map(|c| c.2.clone()), Some("2008.10".into()), "末尾的 0 还在");
    assert!(parsed.iter().all(|(_, _, row)| row.as_ref().is_ok_and(|device| device.sheet_notes.is_empty())), "导出的表没有数值格");
}

/// 点检模板导入：数值格读出来不变（0.5 还是 0.5）；「正常范围」被 Excel 自动改成日期的格子（键入 1-3 变成当年 1 月 3 日）
/// 不许被当成范围，也不许悄悄变成别的数——原文写明是 Excel 日期格，核对页照「没认出范围」提示手填。
#[test]
fn t78_3_模板导入_数值格读出来不变_被改成日期的范围格不当范围() {
    let header: &[Cell<'_>] = &[Text("点检部位"), Text("点检项目"), Text("点检标准"), Text("正常范围")];
    let bytes = xlsx(&[
        &[Text("虚构设备日常点检表")],
        header,
        &[Text("液压"), Text("系统压力"), Number(0.5), Text("0.4-0.6 MPa")],
        &[Text("液压"), Text("油位"), Text("不低于刻度"), Number(0.5)],
        &[Text("主轴"), Text("间隙"), Text("按说明书"), Date(2026, 1, 3)],
    ]);
    let (title, items) = crate::templates_store::parse_template(&bytes, "备用标题").map_err(|e| e.0).expect("解析");
    assert_eq!(title, "虚构设备日常点检表");
    assert_eq!(items[0].standard, "0.5", "数值格 0.5 读出来不变");
    assert_eq!(items[0].range.as_ref().map(|r| (r.low, r.high)), Some((Some(0.4), Some(0.6))), "文本格的范围照认");
    assert_eq!(items[1].range_source, "0.5", "数值格 0.5 读出来不变");
    let from_date_cell = &items[2];
    assert_eq!(from_date_cell.range_source, "2026年1月3日（Excel 日期格）");
    assert!(from_date_cell.range.is_none(), "日期格不当范围：{:?}", from_date_cell.range);
    assert!(ei_core::item_rules::range_source_unrecognized(&from_date_cell.range_source), "核对页会提示手填上下限");
}

/// 「上次精度检测时间」导入：日期格照认（带时刻的也认日期，早于 2000 年的也认——是明写的日期）；常规数值格里合理区间的
/// 序列号照认（#78②）；设成日期格式的格子里只键了年份的，不是日期——#78 之前会折成 1905 年。
#[test]
fn t78_3_上次精度检测时间导入_日期格照认_日期格式里只键年份的认不出() {
    let today = day("2026-12-14");
    let header: &[Cell<'_>] = &[Text("设备编号"), Text("上次精度检测日期")];
    let bytes = xlsx(&[
        header,
        &[Text("T78-A"), Date(2026, 3, 15)],
        &[Text("T78-B"), Number(46096.0)],
        &[Text("T78-C"), NumberShownAsDate(2026.0)],
        &[Text("T78-D"), NumberShownAsDate(46096.75)],
        &[Text("T78-E"), Text("2026/3/15")],
        &[Text("T78-F"), Date(1998, 5, 1)],
    ]);
    let lines = crate::maintenance_plans::parse_last_tests(&bytes, today).map_err(|e| e.0).expect("解析");
    let recognized = Ok((day("2026-03-15"), String::new()));
    assert_eq!(lines[0].parsed, recognized, "日期格");
    assert_eq!(lines[1].parsed, recognized, "常规数值格里的序列号");
    let reason = lines[2].parsed.clone().expect_err("日期格式里只键了年份 2026，不是日期");
    assert!(reason.contains("「2026」") && reason.contains("完整日期"), "{reason}");
    assert_eq!(lines[3].parsed, recognized, "带时刻的日期格只取日期");
    assert_eq!(lines[4].parsed, recognized, "文本格");
    // 日期格是明写的年月日，不是猜序列号：不受「序列号只认 2000 年以后」的限制（修复前读成 35916，按序列号认不出）
    assert_eq!(lines[5].parsed, Ok((day("1998-05-01"), String::new())), "日期格里的老日期");
}

fn encode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b'-' { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn post(fx: &PgFixture, user: &str, path: &str, fields: &[(&str, &str)]) -> (StatusCode, String) {
    let mut form: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
    form.push(format!("csrf_token={CSRF}"));
    pg_visit(fx, Some(user), "POST", path, Some(&form.join("&")), Some(CSRF))
}

/// 工单 #78④（页面走一遍）：上传的名单里，新增行的班组在本事业部还没建——预检页当场把这一行标成错误、说清去哪里建，
/// 说法与手工新增设备那一页相同；不自动建班组。到班组页建好再上传同一张表，这一行就能新增。
/// 班组已建的新增行、已有设备的行（班组照旧只列「已忽略」，#11 裁定①）不受影响。
#[test]
fn t78_4_名单导入_新增行班组没建_预检页当场提示去班组页新建_建好后重传通过() {
    let Some(fx) = pg_fixture() else { return };
    let (status, page) = post(&fx, "staff_jj", "/teams/new", &[("name", "建好的班组"), ("division", JJ)]);
    assert!(status == StatusCode::OK && page.contains("已新建班组「建好的班组」"), "{}", page.chars().take(400).collect::<String>());
    let existing = fx.device("101-01");
    let header: &[Cell<'_>] = &[Text("设备编号"), Text("设备名称"), Text("事业部"), Text("班组")];
    let bytes = xlsx(&[
        header,
        &[Text("T78-TEAM-OK"), Text("班组已建的新设备"), Text(JJ), Text("建好的班组")],
        &[Text("T78-TEAM-NO"), Text("班组没建的新设备"), Text(JJ), Text("没建的班组")],
        &[Text("101-01"), Text(existing.name.as_str()), Text(JJ), Text("没建的班组")],
    ]);
    let missing_team_text = format!("{JJ} 下没有班组「没建的班组」，请先到班组页新建");
    let (status, page) = upload(&fx, "staff_jj", "/devices/import", bytes.clone());
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("新增 1 · 更新 0 · 无变化 1 · 错误 1"), "{}", page.split("预检结果").nth(1).unwrap_or(&page).chars().take(600).collect::<String>());
    let refused = page_row(&page, "T78-TEAM-NO");
    assert!(refused.contains("class=\"red\">错误") && refused.contains(&missing_team_text), "{refused}");
    assert!(page_row(&page, "T78-TEAM-OK").contains("新增"));
    let kept = page_row(&page, "101-01");
    assert!(kept.contains("无变化") && kept.contains("班组") && !kept.contains("请先到班组页新建"), "已有设备的班组只列已忽略：{kept}");
    // 与手工新增设备那一页是同一句话
    let (_, manual) = post(&fx, "staff_jj", "/devices/new", &[("code", "T78-MANUAL"), ("name", "手工新增"), ("division", JJ), ("team", "没建的班组"), ("shift_plan", "early")]);
    assert!(manual.contains(&missing_team_text), "{}", manual.chars().take(600).collect::<String>());

    // 确认提交：只建班组已建的那台；被拒的行不建档，班组也没有被自动建出来
    let form = format!("csrf_token={CSRF}");
    let (_, job) = pg_report_job(&fx, "staff_jj", "POST", &format!("/devices/import/{}/commit", batch_on_page(&page)), Some(&form), Some(CSRF)).expect("确认导入");
    assert!(job.contains("已提交：成功 1 行，失败 0 行"), "{}", job.chars().take(800).collect::<String>());
    assert_eq!(fx.device("T78-TEAM-OK").team, "建好的班组");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code='T78-TEAM-NO'"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM teams WHERE name='没建的班组'"), 0, "不自动建班组");
    assert_eq!(fx.device("101-01").team, existing.team, "已有设备的班组不随导入改");

    // 照提示到班组页建好，再上传同一张表：这一行可以新增了
    post(&fx, "staff_jj", "/teams/new", &[("name", "没建的班组"), ("division", JJ)]);
    let (_, page) = upload(&fx, "staff_jj", "/devices/import", bytes);
    assert!(page_row(&page, "T78-TEAM-NO").contains("新增") && !page.contains("请先到班组页新建"), "{}", page_row(&page, "T78-TEAM-NO"));
}
