//! 工单 #61 出表/导出版式补交付的主系统测试（PostgreSQL）：设备名单新增列的导入、导出与逐台改；每班工作时间设置按点检月生效、改动留痕；
//! 停运时间 = 班次数 × 每班工作时间 − 运行 − 维修，漏检没填的单列；五张表的内容、星号写法、范围过滤、权限与导出审计。
//!
//! 公式的算出值不在这里比（写文件时不带算好的数，要表格软件打开才算），这里比原始数与公式文字。
//! 演示账号同 tests_maintenance：staff_jj 精密加工事业部（101-xx）、staff_zp 重型装配事业部（201-xx）、dept_lead 设备部门、it_admin 管理员。

use crate::device_import::pg as import_pg;
use crate::devices::Device;
use crate::maintenance_plans::{KIND_LEVEL1, KIND_LEVEL2, KIND_PRECISION};
use crate::pg::write_tx;
use crate::scope::Scope;
use crate::sheets::hours::ShiftHours;
use crate::sheets::pg as sheets_pg;
use crate::templates_store::{self, ItemDef};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_report_job, pg_send, pg_submission, pg_visit};
use axum::http::StatusCode;
use calamine::{Data, Reader, Xlsx};
use chrono::{Datelike, Duration};
use ei_core::calendar::{InspectionMonth, SHIFTS_IN_ORDER, Shift, factory_now, inspection_month_of, shift_times};
use ei_core::contract::Record;
use ei_core::item_rules::FillKind;
use std::io::Cursor;

const CSRF: &str = "abcdefabcdefabcdef";
const JJ: &str = "精密加工事业部";
const ZP: &str = "重型装配事业部";

fn encode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() || b == b'-' { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn post(fx: &PgFixture, user: &str, path: &str, fields: &[(&str, &str)]) -> (StatusCode, String) {
    let mut form: Vec<String> = fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
    form.push(format!("csrf_token={CSRF}"));
    pg_visit(fx, Some(user), "POST", path, Some(&form.join("&")), Some(CSRF))
}

/// 下载一个当场生成的 Excel。
fn download(fx: &PgFixture, user: &str, path: &str) -> Xlsx<Cursor<Vec<u8>>> {
    let (status, _, data) = pg_send(fx, Some(user), "GET", path, None, None);
    assert_eq!(status, StatusCode::OK, "{path}");
    Xlsx::new(Cursor::new(data)).expect("是 Excel")
}

/// 登记报表任务、跑后台、下载结果。
fn job_download(fx: &PgFixture, user: &str, path: &str) -> Xlsx<Cursor<Vec<u8>>> {
    let (task_id, page) = pg_report_job(fx, user, "GET", path, None, None).expect("登记任务");
    assert!(page.contains("已完成"), "{}", page.chars().take(800).collect::<String>());
    download(fx, user, &format!("/report-jobs/{task_id}/download"))
}

fn cell(book: &mut Xlsx<Cursor<Vec<u8>>>, sheet: &str, row: u32, column: u32) -> String {
    book.worksheet_range(sheet).expect(sheet).get_value((row, column)).map(ToString::to_string).unwrap_or_default()
}

fn all_text(book: &mut Xlsx<Cursor<Vec<u8>>>, sheet: &str) -> String {
    let range = book.worksheet_range(sheet).expect(sheet);
    range.cells().filter(|(_, _, c)| **c != Data::Empty).map(|(_, _, c)| c.to_string()).collect::<Vec<_>>().join("|")
}

/// 上一个点检月（已经过完，算出来的数不随测试时刻变）。
fn last_month() -> InspectionMonth {
    inspection_month_of(inspection_month_of(factory_now().date_naive()).first_day - Duration::days(1))
}

/// 给样例模板加上「运行时间」「维修时间」两个数值项并发布。
fn add_hour_items(fx: &PgFixture, device: &Device) {
    let mut client = fx.client();
    let template_id = device.template_id.expect("绑定模板");
    let name: String = client.query_one("SELECT name FROM templates WHERE id=$1", &[&template_id]).unwrap().get(0);
    let mut items = templates_store::pg::current_items(&mut client, template_id).unwrap().unwrap();
    for (offset, item_name) in ["运行时间（h）", "维修时间(h)"].iter().enumerate() {
        items.push(ItemDef {
            id: 0,
            seq: items.len() as i64 + 1 + offset as i64,
            part: "工时".into(),
            name: item_name.to_string(),
            standard: String::new(),
            method: String::new(),
            fill_kind: FillKind::Numeric,
            range: None,
            required: false,
            safety_critical: false,
            range_source: String::new(),
        });
    }
    write_tx(&mut client, "发布", |tx| templates_store::pg::publish_version(tx, &name, items.clone(), "测试", "种子", false)).unwrap();
}

/// 导入一条填了工时的记录。
fn fill(fx: &PgFixture, device: &Device, uuid: &str, day: chrono::NaiveDate, shift: Shift, run: &str, repair: &str) {
    let mut record = pg_submission(fx, device, uuid, day, shift, shift_times(day, shift).starts_at + Duration::minutes(10), &[]);
    if let Record::Submission { data, .. } = &mut record {
        for result in &mut data.results {
            match crate::sheets::hours::hour_kind(&result.item_name) {
                Some(crate::sheets::hours::HourKind::Run) => result.value = run.into(),
                Some(crate::sheets::hours::HourKind::Repair) => result.value = repair.into(),
                None => {}
            }
        }
    }
    let outcome = fx.import(&record);
    assert!(matches!(outcome, crate::ferry_import::Outcome::Imported(..)), "{outcome:?}");
}

/// 把设备的应检班次改成从很早以前就是三班（样例设备班次各不相同，算数时先统一）。
fn all_shifts(fx: &PgFixture, device: &Device) {
    let keys: Vec<&str> = SHIFTS_IN_ORDER.iter().map(|s| s.key()).collect();
    fx.exec(&format!(
        "UPDATE device_shift_plans SET shift_plan='{}', effective_date='2020-01-01', changed_at='2020-01-01T00:00:00.000000+08:00' WHERE device_id={}",
        keys.join(","),
        device.id
    ));
}

#[test]
fn 设备名单新增列_导入带列才改_不带列不动_导出能原样导回_逐台改留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let (status, page) = post(&fx, "staff_jj", &format!("/devices/{}/profile", device.id), &[("special_care", "是"), ("model", "CK6150"), ("maker", "某国某厂"), ("made_on", "2008.5")]);
    assert!(status == StatusCode::OK && page.contains("已保存型号规格等出表信息") && page.contains("value=\"CK6150\""));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='修改设备出表信息' AND detail LIKE '%型号规格「」→「CK6150」%'"), 1);
    // 再存一次同样的：没有变化、不留痕
    let (_, page) = post(&fx, "staff_jj", &format!("/devices/{}/profile", device.id), &[("special_care", "是"), ("model", "CK6150"), ("maker", "某国某厂"), ("made_on", "2008.5")]);
    assert!(page.contains("没有变化"));
    // 别的事业部的设备 404；设备部门没有名单维护权限
    assert_eq!(post(&fx, "staff_zp", &format!("/devices/{}/profile", device.id), &[("model", "X")]).0, StatusCode::NOT_FOUND);
    assert_eq!(post(&fx, "dept_lead", &format!("/devices/{}/profile", device.id), &[("model", "X")]).0, StatusCode::FORBIDDEN);

    // 导出带新列；原样导回没有一行要改
    let (status, _, exported) = pg_send(&fx, Some("staff_jj"), "GET", "/devices.xlsx", None, None);
    assert_eq!(status, StatusCode::OK);
    let today = factory_now().date_naive();
    let mut client = fx.client();
    let parsed = crate::device_import::parse_rows(&exported).expect("认得导出的表");
    let rows = import_pg::precheck(&mut client, parsed, &|_| true, today).expect("预检");
    assert!(!rows.is_empty() && rows.iter().all(|r| r.changes.is_empty() && r.error.is_none()), "导出的表原样导回没有变化");

    // 老导入表（没有新列）不动现值；带了列的按表改
    let sheet = |headers: &[&str], cells: &[&str]| {
        let mut book = rust_xlsxwriter::Workbook::new();
        let page = book.add_worksheet();
        for (column, (header, value)) in headers.iter().zip(cells).enumerate() {
            page.write_string(0, column as u16, *header).unwrap();
            page.write_string(1, column as u16, *value).unwrap();
        }
        book.save_to_buffer().unwrap()
    };
    let old = sheet(&["设备编号", "设备名称", "事业部"], &["101-01", device.name.as_str(), JJ]);
    let rows = import_pg::precheck(&mut client, crate::device_import::parse_rows(&old).unwrap(), &|_| true, today).unwrap();
    assert!(rows[0].changes.is_empty(), "{:?}", rows[0].changes);
    let new = sheet(&["设备编号", "设备名称", "事业部", "型号规格", "数控"], &["101-01", device.name.as_str(), JJ, "CK6160", "数"]);
    let rows = import_pg::precheck(&mut client, crate::device_import::parse_rows(&new).unwrap(), &|_| true, today).unwrap();
    let fields: Vec<&str> = rows[0].changes.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(fields, ["型号规格", "数控"]);
    let batch = write_tx(&mut client, "预检", |tx| import_pg::save_preview(tx, "名单.xlsx", &rows, "测试")).unwrap();
    let form = format!("csrf_token={CSRF}");
    pg_report_job(&fx, "it_admin", "POST", &format!("/devices/import/{batch}/commit"), Some(&form), Some(CSRF)).expect("确认导入");
    let profile = crate::device_profile::pg::load(&mut client, device.id).unwrap();
    assert_eq!((profile.model.as_str(), profile.cnc, profile.special_care, profile.maker.as_str()), ("CK6160", true, true, "某国某厂"));
    // 认不出的是/否当场报错，不猜
    let bad = sheet(&["设备编号", "设备名称", "事业部", "专项维保"], &["101-01", device.name.as_str(), JJ, "大概"]);
    let rows = import_pg::precheck(&mut client, crate::device_import::parse_rows(&bad).unwrap(), &|_| true, today).unwrap();
    assert!(rows[0].error.as_deref().is_some_and(|e| e.contains("只能填 是 / 否")), "{:?}", rows[0].error);

    // 新增设备页也能填
    let fields = [("code", "101-77"), ("name", "新机床"), ("division", JJ), ("shift_plan", "early"), ("model", "M7130"), ("special_care", "是")];
    let (status, page) = post(&fx, "staff_jj", "/devices/new", &fields);
    assert!(status == StatusCode::OK && page.contains("已新增设备 101-77"), "{}", page.chars().take(500).collect::<String>());
    let added = crate::device_profile::pg::load(&mut client, fx.device("101-77").id).unwrap();
    assert_eq!((added.model.as_str(), added.special_care, added.cnc), ("M7130", true, false));
}

#[test]
fn 每班工作时间_按点检月生效_改动留痕_没权限不能改() {
    let Some(fx) = pg_fixture() else { return };
    let path = "/reports/shift-hours";
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", path, None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(post(&fx, "staff_jj", path, &[("month", "2026-10"), ("early", "8"), ("mid", "8"), ("night", "8")]).0, StatusCode::FORBIDDEN);
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", path, None, None);
    assert!(status == StatusCode::OK && page.contains("7.5") && page.contains("8.5"), "没设过显示班次时长");
    let (_, page) = post(&fx, "dept_lead", path, &[("month", "2026-10"), ("early", "25"), ("mid", "7"), ("night", "7")]);
    assert!(page.contains("没有保存"));
    let (_, page) = post(&fx, "dept_lead", path, &[("month", "2026-10"), ("early", "7"), ("mid", "7"), ("night", "7")]);
    assert!(page.contains("已保存"), "{}", page.chars().take(500).collect::<String>());
    post(&fx, "it_admin", path, &[("month", "2026-10"), ("early", "7.5"), ("mid", "7"), ("night", "7")]);
    let rows = sheets_pg::shift_hours_rows(&mut fx.client()).unwrap();
    assert_eq!(rows.len(), 1, "同一个月再存是改，不是加一行");
    let of = |label: &str| sheets_pg::hours_for(&rows, &InspectionMonth::from_file_label(label).unwrap());
    assert_eq!(of("2026-09"), ShiftHours::default(), "生效月之前不变");
    assert_eq!((of("2026-10").early, of("2027-03").early), (7.5, 7.5));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设每班工作时间'"), 2);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='设每班工作时间' AND detail LIKE '%早 7、中 7、晚 7 小时 → 早 7.5%'"), 1);
    // 报表页上有入口
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/reports", None, None);
    assert!(page.contains("/reports/shift-hours") && page.contains("/reports/year.xlsx"));
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/reports", None, None);
    assert!(!page.contains("/reports/shift-hours") && page.contains("/reports/year.xlsx"));
}

#[test]
fn 年度点检汇总_停运时间不含漏检没填的班次_单列并点名_范围过滤() {
    let Some(fx) = pg_fixture() else { return };
    let month = last_month();
    let device = fx.backdate(&fx.device("101-01"), 90);
    all_shifts(&fx, &device);
    add_hour_items(&fx, &device);
    write_tx(&mut fx.client(), "设工时", |tx| {
        sheets_pg::save_shift_hours(tx, &month.file_label(), &ShiftHours { early: 8.0, mid: 7.0, night: 6.0 }, "测试")
    })
    .unwrap();
    fill(&fx, &device, "uuid-t61-0001", month.first_day, Shift::Early, "6.5", "1");
    fill(&fx, &device, "uuid-t61-0002", month.first_day, Shift::Mid, "7", "0");
    fill(&fx, &device, "uuid-t61-0003", month.last_day, Shift::Night, "5", "");
    // 交了点检但两项工时都没填：算「未填班次」，不算漏检也不算停运
    fill(&fx, &device, "uuid-t61-0004", month.last_day, Shift::Early, "", "");
    // 另一台整月封存：停运格写「停运」；第三台建档早但没填过：留空并在说明里点名
    let sealed = fx.backdate(&fx.device("101-02"), 90);
    all_shifts(&fx, &sealed);
    fx.exec(&format!(
        "INSERT INTO device_status_periods(device_id, status, first_day, last_day, reason, set_by, set_at) \
         VALUES ({}, '封存', '2020-01-01', NULL, '测试', '测试', '2020-01-01T00:00:00.000000+08:00')",
        sealed.id
    ));

    let year = month.last_day.year();
    let mut book = job_download(&fx, "staff_jj", &format!("/reports/year.xlsx?year={year}"));
    assert_eq!(book.sheet_names(), [JJ, "汇总统计", "年度统计", "漏检未填班次", "填报说明"], "设备员只有本事业部");
    // 明细：101-01 在第 3 行（从 0 数第 2 行），该月三列从 H 列起每月三列
    let column = 7 + (month.last_day.month() - 1) * 3;
    assert_eq!(cell(&mut book, JJ, 2, 1), "101-01");
    assert_eq!(cell(&mut book, JJ, 2, column), "18.5");
    assert_eq!(cell(&mut book, JJ, 2, column + 1), "1");
    // 填了的三班应有 8 + 7 + 6 = 21 小时，填了 19.5
    assert_eq!(cell(&mut book, JJ, 2, column + 2), "1.5", "停运只按填了工时的班次算");
    let (days, unfilled) = (month.days().len(), "漏检未填班次");
    let block = 3 + (month.last_day.month() - 1) * 3;
    assert_eq!(cell(&mut book, unfilled, 2, 1), "101-01");
    assert_eq!(cell(&mut book, unfilled, 2, block), format!("{}", days * 3 - 4), "漏检班次");
    assert_eq!(cell(&mut book, unfilled, 2, block + 1), "1", "交了点检没填工时的班次");
    assert_eq!(cell(&mut book, unfilled, 2, block + 2), format!("{}", days as f64 * 21.0 - 21.0), "折合工时");
    assert!(!all_text(&mut book, unfilled).contains("101-02"), "整月封存是免检，不算没填");
    assert_eq!((cell(&mut book, JJ, 3, column).as_str(), cell(&mut book, JJ, 3, column + 2).as_str()), ("0", "停运"));
    let notes = all_text(&mut book, "填报说明");
    assert!(notes.contains("要核对的情况") && !notes.contains("101-02"), "整月封存的不算没填：{notes}");
    // 公式：汇总统计引用明细，年度统计引用汇总统计
    let formulas = book.worksheet_formula("汇总统计").unwrap();
    let block = 1 + (month.last_day.month() - 1) * 10;
    let text = formulas.get_value((2, block + 4)).cloned().unwrap_or_default();
    assert!(text.contains(JJ), "{text}");
    assert!(book.worksheet_formula("年度统计").unwrap().get_value((3, 14)).is_some_and(|f| f.contains("汇总统计")));
    // 台数：当月应检 4 台里封存 1 台；真有点检记录的只有 1 台（不能照抄考核台数，否则完成率恒为 100%）
    // 明细从第 2 行起 4 台，接合计行、空行（两块合计相加）、空行、台数表头
    let count_row = 2 + 4 + 4;
    assert_eq!(cell(&mut book, JJ, count_row, column), "1", "点检台数");
    let assessed = book.worksheet_formula(JJ).unwrap().get_value((count_row, column + 1)).cloned().unwrap_or_default();
    assert!(assessed.starts_with("4-") || assessed.starts_with("2-"), "考核台数：{assessed}");
    // 全厂账号两个事业部都有；导出审计在下载那一刻记
    let mut book = job_download(&fx, "dept_lead", &format!("/reports/year.xlsx?year={year}"));
    assert!(book.sheet_names().contains(&ZP.to_string()));
    assert!(!all_text(&mut book, "汇总统计").contains("#REF"));
    assert_eq!(export_count(&fx, "年度点检汇总表导出"), 2);
}

/// 导出审计里某类的条数。
fn export_count(fx: &PgFixture, kind: &str) -> i64 {
    crate::audit_trail::pg::export_rows(&mut fx.client(), Some(kind), None, 50).unwrap().len() as i64
}

#[test]
fn 点检表印刷版_日期按点检月_记号签名工时与月度汇总_越权404() {
    let Some(fx) = pg_fixture() else { return };
    let month = last_month();
    let device = fx.backdate(&fx.device("101-01"), 90);
    all_shifts(&fx, &device);
    add_hour_items(&fx, &device);
    fill(&fx, &device, "uuid-t61-1001", month.first_day, Shift::Early, "6", "1");
    let path = format!("/matrix-form.xlsx?device_id={}&month={}", device.id, month.file_label());
    assert_eq!(pg_send(&fx, Some("staff_zp"), "GET", &path, None, None).0, StatusCode::NOT_FOUND);
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/matrix?device_id={}&month={}", device.id, month.file_label()), None, None);
    assert!(page.contains("导出点检表印刷版"));
    let mut book = job_download(&fx, "staff_jj", &path);
    let sheet = format!("点检表{}", month.file_label());
    assert_eq!(cell(&mut book, &sheet, 2, 3), "21", "日期列从 21 日起");
    assert_eq!(cell(&mut book, &sheet, 3, 3), "√", "第一项首日白班正常");
    assert_eq!(cell(&mut book, &sheet, 3, 2), "白班");
    let text = all_text(&mut book, &sheet);
    assert!(!text.contains("运行时间（h）|") && !text.contains("维修时间(h)|"), "工时两项不在点检项里重复");
    assert!(text.contains("测试签名"));
    let planned = month.days().len() as f64 * 24.0;
    let expected = format!("正常排班时间： {planned} h;正常运行时间： 6 h;停运时间： 1 h;非计划停机时间： 1 h");
    assert!(text.contains(&expected), "{expected}\n{text}");
    let unfilled = format!("另有漏检、未填工时 {} 班 {} h", month.days().len() * 3 - 1, planned - 8.0);
    assert!(text.contains(&unfilled), "{unfilled}\n{text}");
    assert_eq!(export_count(&fx, "点检表印刷版导出"), 1);
}

#[test]
fn 计划表与保养统计_撤回重复不出_专项带星号_范围过滤_记审计() {
    let Some(fx) = pg_fixture() else { return };
    let month = crate::maintenance_plans::next_month_of(factory_now().date_naive());
    let device = fx.device("101-01");
    post(&fx, "staff_jj", &format!("/devices/{}/profile", device.id), &[("special_care", "是"), ("model", "CK6150"), ("made_on", "10/6")]);
    let report = |user: &str, code: &str, kind: &str, confirm: &str| {
        let date = format!("{month}-10");
        let (status, page) = post(&fx, user, "/maintenance-plans/report", &[("device_code", code), ("kind", kind), ("plan_date", &date), ("note", ""), ("confirm", confirm)]);
        assert!(status == StatusCode::OK && !page.contains("没有上报"), "{code} {kind}");
    };
    report("staff_jj", "101-01", KIND_LEVEL1, "");
    report("staff_jj", "101-01", KIND_LEVEL1, "1");
    report("staff_jj", "101-02", KIND_LEVEL1, "");
    report("staff_jj", "101-02", KIND_PRECISION, "");
    report("staff_zp", "201-01", KIND_LEVEL2, "");
    let id: i64 = fx.client().query_one("SELECT id FROM maintenance_plans WHERE kind=$1", &[&KIND_PRECISION]).unwrap().get(0);
    post(&fx, "staff_jj", &format!("/maintenance-plans/{id}/withdraw"), &[("reason", "改期"), ("month", &month)]);

    let table = sheets_pg::plan_divisions(&mut fx.client(), &Scope::whole_factory(), &[JJ.into(), ZP.into()], &month).unwrap();
    let jj = table.iter().find(|d| d.division == JJ).unwrap();
    assert_eq!((jj.level1.clone(), jj.precision.len()), (vec!["101-01*".to_string(), "101-02".to_string()], 0), "重复的一台只列一次，撤回的不出");

    let mut book = download(&fx, "dept_lead", &format!("/maintenance-plans/sheet.xlsx?month={month}"));
    let names = book.sheet_names();
    assert!(names[0].ends_with("(计划)") && names[1] == "一保考核评分表", "{names:?}");
    let text = all_text(&mut book, &names[0]);
    assert!(text.contains("101-01*   101-02") && text.contains("201-01") && text.contains("设备计划性维保与年检"), "{text}");
    let mut book = download(&fx, "staff_zp", &format!("/maintenance-plans/sheet.xlsx?month={month}"));
    assert!(!all_text(&mut book, &names[0]).contains("101-01"), "设备员只看本事业部");
    assert_eq!(pg_send(&fx, Some("dept_lead"), "GET", "/maintenance-plans/sheet.xlsx?month=abc", None, None).0, StatusCode::NOT_FOUND);

    let year = &month[..4];
    let number: u32 = month[5..].parse().unwrap();
    let mut book = download(&fx, "dept_lead", &format!("/maintenance-plans/stats.xlsx?year={year}"));
    assert_eq!((cell(&mut book, "Sheet1", 0, 0), cell(&mut book, "Sheet1", 0, 1)), ("101-01".into(), number.to_string()), "一保底表：编号不带星号");
    assert_eq!(cell(&mut book, "Sheet2", 0, 0), "201-01");
    assert_eq!(cell(&mut book, JJ, 1, 3), "CK6150");
    assert!(book.worksheet_formula(JJ).unwrap().get_value((1, 5)).is_some_and(|f| f.contains("VLOOKUP(B2,Sheet1!A:F,2,FALSE)")));

    let mut book = download(&fx, "staff_jj", "/devices/special-care.xlsx");
    let names = book.sheet_names();
    let text = all_text(&mut book, &names[0]);
    assert!(text.contains("101-01") && text.contains("10/6") && !text.contains("101-02"), "只列专项维保设备：{text}");
    let mut book = download(&fx, "staff_zp", "/devices/special-care.xlsx");
    assert!(!all_text(&mut book, &names[0]).contains("101-01"));
    for (kind, count) in [("月度预排计划表导出", 2), ("一二级保养统计表导出", 1), ("专项维保设备明细导出", 2)] {
        assert_eq!(export_count(&fx, kind), count, "{kind}");
    }
    // 页面上有入口
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/maintenance-plans", None, None);
    assert!(page.contains("/maintenance-plans/sheet.xlsx?month=") && page.contains("/maintenance-plans/stats.xlsx?year="));
    let (_, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/devices", None, None);
    assert!(page.contains("/devices/special-care.xlsx"));
}
