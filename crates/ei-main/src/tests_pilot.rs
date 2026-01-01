//! #20 三期「设备身份、铭牌豁免、试点对账与清库、调拨」测试（#11 第 5、6、8 条与裁定③④，#4 第 8 条）。
//!
//! 每个测试在临时目录里建一套独立的主系统（crate::tests::fixture：样例模板 + 样例设备 8 台 + 演示身份映射）。
//! 时间一律用厂区时区的显式时刻或「前天」这类已出结论的班次，不依赖本机时区与当前钟点。
//! 演示账号：it_admin 管理员、dept_lead 设备部门、staff_jj 精密加工事业部设备员、staff_zp 重型装配事业部设备员。

use crate::devices::{self, Device};
use crate::ferry_import::Outcome;
use crate::pilot::{self, CATEGORY_ABNORMAL_MISMATCH, CATEGORY_BOTH_MISSING, CATEGORY_MATCH, CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY};
use crate::plate_waivers::{self, END_EXPIRED, END_REVOKED};
use crate::store::{self, FLAG_DUPLICATE_PHOTO, FLAG_PLATE_OTHER_DEVICE, FLAG_PLATE_UNREADABLE};
use crate::tests::{Fixture, GATEWAY_SECRET, first_item_name, fixture, submission};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::trial_purge;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, at, factory_now, neighbor_shift, shift_of, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use tower::ServiceExt;

/// 表单 CSRF 双提交口令（测试用，Cookie 与隐藏字段相同即可）。
const CSRF: &str = "abcdefabcdefabcdef";
const DIVISION_JJ: &str = "精密加工事业部";
const DIVISION_ZP: &str = "重型装配事业部";

/// 带铭牌照的提交（指定班次与收到时刻；seed 不同照片不同）。
fn plate_submission(fx: &Fixture, device: &Device, uuid: &str, day: NaiveDate, shift: Shift, received_at: FactoryTime, seed: u32) -> Record {
    let mut record = submission(fx, device, uuid, day, shift, received_at, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
    }
    record
}

/// 用给定的铭牌编号识别函数把照片车道上的任务全部处理完（正式运行用桩，测试给替身）。
fn process_photos_with(fx: &Fixture, ocr: fn(&[u8]) -> Option<String>) {
    let mut connection = store::open_main(&fx.config).expect("库");
    while let Some(task) = ei_core::task_queue::claim_next(&mut connection, &crate::worker::PHOTO_LANE).expect("取任务") {
        crate::photos::process_photo_with_ocr(&fx.config, &mut connection, &task, ocr).expect("处理照片");
    }
}

/// 替身识别函数：读不清。
fn ocr_unreadable(_: &[u8]) -> Option<String> {
    Some(String::new())
}

/// 替身识别函数：读成别的设备编号（错拍他机）。
fn ocr_other_device(_: &[u8]) -> Option<String> {
    Some("999-99".into())
}

/// 替身识别函数：读对（大小写与空格不稳也算对）。
fn ocr_reads_101_03(_: &[u8]) -> Option<String> {
    Some(" 101-03 ".into())
}

fn flags_of(fx: &Fixture, device: &Device, kind: &str) -> i64 {
    fx.connection
        .query_row("SELECT COUNT(*) FROM flags WHERE device_id=? AND kind=?", rusqlite::params![device.id, kind], |r| r.get(0))
        .expect("计数")
}

fn post(path: String, form: String) -> (String, String) {
    (path, format!("{form}&csrf_token={CSRF}"))
}

// ---------------------------------------------------------------------------------------------
// 设备身份（#11 第 5 条）
// ---------------------------------------------------------------------------------------------

#[test]
fn 设备档案主键不可变_设备不许删除_编号唯一只约束非报废() {
    let fx = fixture();
    let device = fx.device("101-01");
    let changed = fx.connection.execute("UPDATE devices SET id=id+1000 WHERE id=?", [device.id]);
    assert!(changed.is_err_and(|e| e.to_string().contains("device_id 不可变")), "触发器禁止改 id");
    let deleted = fx.connection.execute("DELETE FROM devices WHERE id=?", [device.id]);
    assert!(deleted.is_err_and(|e| e.to_string().contains("只许停用")), "触发器禁止删设备");
    assert!(fx.connection.execute("UPDATE devices SET name='改名' WHERE id=?", [device.id]).is_ok(), "其他字段照常可改");
    // 编号唯一只约束非报废：在用设备同编号不能再建
    let copy = devices::NewDevice {
        code: device.code.clone(),
        name: "同编号".into(),
        division: device.division.clone(),
        team: String::new(),
        category: String::new(),
        template_id: device.template_id,
        shift_plan: None,
        status: None,
    };
    let today = factory_now().date_naive();
    assert!(devices::create_device(&fx.connection, &copy, "测试", today).is_err(), "在用设备编号唯一");
    devices::retire_device(&fx.connection, device.id, today, "报废拆除", true, "测试").expect("停用");
    let reused = devices::create_device(&fx.connection, &copy, "测试", today).expect("报废后同编号可新建");
    assert!(reused > device.id, "新档案是新的、更大的主键（AUTOINCREMENT 永不复用）");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code='101-01'"), 2, "新旧两份档案并存");
}

#[test]
fn 报废后同编号新建独立档案_配置包与导入按device_id认档案不串账() {
    let fx = fixture();
    let old = fx.backdate(&fx.device("101-02"), 3);
    let (day, shift) = shift_of(&factory_now());
    let received = factory_now();
    // 报废前的一条记录归旧档案
    assert!(matches!(fx.import(&submission(&fx, &old, "uuid-ident-0001", day, shift, received, &[])), Outcome::Imported(..)));
    let today = factory_now().date_naive();
    devices::retire_device(&fx.connection, old.id, today, "报废拆除", true, "测试").expect("停用");
    let new_id = devices::create_device(
        &fx.connection,
        &devices::NewDevice {
            code: old.code.clone(),
            name: "复用编号的新设备".into(),
            division: old.division.clone(),
            team: String::new(),
            category: String::new(),
            template_id: old.template_id,
            shift_plan: None,
            status: None,
        },
        "测试",
        today,
    )
    .expect("同编号新建");
    let new = devices::get_device(&fx.connection, new_id).expect("查").expect("在");
    // 配置包带 device_id：采集端拿到的是新档案主键
    let config = crate::config_publish::build_config(&fx.connection, &factory_now()).expect("配置包");
    let entry = config.devices.iter().find(|d| d.code == old.code).expect("配置包有这个编号");
    assert_eq!(entry.device_id, new_id, "配置包下发的是新档案的 device_id");
    // 新设备的提交按 device_id 记在新档案下
    let (next_day, next_shift) = neighbor_shift(day, shift, 1);
    assert!(matches!(fx.import(&submission(&fx, &new, "uuid-ident-0002", next_day, next_shift, received, &[])), Outcome::Imported(..)));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={new_id}")), 1, "新档案只有自己的记录");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={}", old.id)), 1, "旧档案的记录不串到新档案");
    // device_id 与编号对不上：整条拒收
    let mut mismatched = submission(&fx, &new, "uuid-ident-0003", next_day, next_shift, received, &[]);
    if let Record::Submission { data, .. } = &mut mismatched {
        data.device_id = fx.device("101-01").id;
    }
    assert!(matches!(fx.import(&mismatched), Outcome::Rejected(reason) if reason.contains("对不上")), "对不上整条拒收");
    // 没带 device_id（0）：按令牌认档案 → 新档案
    let (third_day, third_shift) = neighbor_shift(day, shift, 2);
    let mut by_token = submission(&fx, &new, "uuid-ident-0004", third_day, third_shift, received, &[]);
    if let Record::Submission { data, .. } = &mut by_token {
        data.device_id = 0;
    }
    assert!(matches!(fx.import(&by_token), Outcome::Imported(..)));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={new_id}")), 2, "按令牌认到新档案");
    // 没带 device_id、旧令牌、报废之后才收妥：令牌留痕指向旧档案（编号相同）→ 认旧档案，随后作废令牌被拦截，不入新档案的账
    let after_retire = factory_now() + Duration::seconds(1);
    let mut stale = submission(&fx, &new, "uuid-ident-0005", third_day, third_shift, after_retire, &[]);
    if let Record::Submission { data, .. } = &mut stale {
        data.device_id = 0;
        data.qr_token = old.qr_token.clone();
    }
    assert!(matches!(fx.import(&stale), Outcome::Held(_)), "报废档案的旧令牌提交进拦截区");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM held_records WHERE device_id={}", old.id)), 1, "拦截记在旧档案名下");
    // 没带 device_id、令牌也认不出：按在用编号认（新档案），令牌不属于它照样拦截
    let mut unknown = submission(&fx, &new, "uuid-ident-0006", third_day, third_shift, received, &[]);
    if let Record::Submission { data, .. } = &mut unknown {
        data.device_id = 0;
        data.qr_token = "never-issued-token".into();
    }
    assert!(matches!(fx.import(&unknown), Outcome::Held(_)));
    // 名单里没有的编号：整条拒收
    let mut ghost = submission(&fx, &new, "uuid-ident-0007", third_day, third_shift, received, &[]);
    if let Record::Submission { data, .. } = &mut ghost {
        data.device_id = 0;
        data.device_code = "000-00".into();
    }
    assert!(matches!(fx.import(&ghost), Outcome::Rejected(reason) if reason.contains("不在主系统设备名单里")));
}

// ---------------------------------------------------------------------------------------------
// 铭牌损毁临时豁免期（#11 第 6 条）与 OCR 结论处理（裁定③：替身识别函数）
// ---------------------------------------------------------------------------------------------

#[test]
fn 铭牌豁免期_1到7天_原因必填_同时只许一个_撤销与到期都留痕() {
    let fx = fixture();
    let device = fx.device("101-01");
    let set_at = at(NaiveDate::from_ymd_opt(2026, 12, 1).expect("日期"), chrono::NaiveTime::from_hms_opt(9, 15, 30).expect("钟点"));
    assert!(plate_waivers::set_waiver(&fx.connection, &device, 0, "铭牌脱落", "测试", &set_at).is_err(), "至少 1 天");
    assert!(plate_waivers::set_waiver(&fx.connection, &device, 8, "铭牌脱落", "测试", &set_at).is_err(), "最多 7 天");
    assert!(plate_waivers::set_waiver(&fx.connection, &device, 3, "  ", "测试", &set_at).is_err(), "原因必填");
    let waiver_id = plate_waivers::set_waiver(&fx.connection, &device, 3, "铭牌被油污覆盖", "测试", &set_at).expect("设定");
    assert!(plate_waivers::set_waiver(&fx.connection, &device, 2, "再设一次", "测试", &(set_at + Duration::hours(1))).is_err(), "同时只许一个生效中的豁免");
    // 生效区间 [起, 止)：到点即失效，不依赖后台补记
    assert!(plate_waivers::active_waiver(&fx.connection, device.id, &(set_at + Duration::days(3) - Duration::seconds(1))).expect("查").is_some());
    assert!(plate_waivers::active_waiver(&fx.connection, device.id, &(set_at + Duration::days(3))).expect("查").is_none(), "到期自动失效");
    assert!(plate_waivers::active_waiver(&fx.connection, device.id, &(set_at - Duration::seconds(1))).expect("查").is_none());
    // 后台补记「到期自动恢复」留痕：没到期不补，到期补一次，重复跑不重复补
    assert_eq!(plate_waivers::expire_due_waivers(&fx.connection, &(set_at + Duration::days(2))).expect("补记"), 0);
    assert_eq!(plate_waivers::expire_due_waivers(&fx.connection, &(set_at + Duration::days(4))).expect("补记"), 1);
    assert_eq!(plate_waivers::expire_due_waivers(&fx.connection, &(set_at + Duration::days(5))).expect("补记"), 0);
    let waiver = &plate_waivers::waivers_of(&fx.connection, device.id).expect("查")[0];
    assert_eq!((waiver.id, waiver.end_kind.as_deref(), waiver.ended_by.as_deref()), (waiver_id, Some(END_EXPIRED), Some("系统")));
    assert_eq!(waiver.ended_at.as_deref(), Some(waiver.ends_at.as_str()), "结束时刻记豁免本来的止期");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='铭牌损毁豁免期到期' AND actor='系统'"), 1);
    // 提前撤销：写说明、留痕；撤销后即不再生效
    let again_at = set_at + Duration::days(6);
    let second = plate_waivers::set_waiver(&fx.connection, &device, 7, "铭牌字迹磨损", "测试", &again_at).expect("重设");
    assert!(plate_waivers::revoke_waiver(&fx.connection, &device, second, "测试", "", &(again_at + Duration::hours(2))).is_err(), "撤销要写原因");
    plate_waivers::revoke_waiver(&fx.connection, &device, second, "测试", "铭牌已补做", &(again_at + Duration::hours(2))).expect("撤销");
    assert!(plate_waivers::active_waiver(&fx.connection, device.id, &(again_at + Duration::hours(3))).expect("查").is_none(), "撤销后不再生效");
    assert!(plate_waivers::active_waiver(&fx.connection, device.id, &(again_at + Duration::hours(1))).expect("查").is_some(), "撤销前的时段仍算豁免期");
    assert!(plate_waivers::revoke_waiver(&fx.connection, &device, second, "测试", "再撤", &(again_at + Duration::hours(4))).is_err(), "已结束的不能再撤");
    let revoked = &plate_waivers::waivers_of(&fx.connection, device.id).expect("查")[0];
    assert_eq!(revoked.end_kind.as_deref(), Some(END_REVOKED));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('设铭牌损毁豁免期','撤销铭牌损毁豁免期')"), 3);
    // 停用设备不需要设豁免
    devices::retire_device(&fx.connection, device.id, factory_now().date_naive(), "报废", true, "测试").expect("停用");
    let retired = devices::get_device(&fx.connection, device.id).expect("查").expect("在");
    assert!(plate_waivers::set_waiver(&fx.connection, &retired, 1, "铭牌脱落", "测试", &factory_now()).is_err());
}

#[test]
fn 后台定时工作补记豁免到期留痕() {
    let fx = fixture();
    let device = fx.device("101-02");
    // 三天前设的 1 天豁免：早已到期（相对任何时刻的「现在」都成立，不依赖钟点）
    plate_waivers::set_waiver(&fx.connection, &device, 1, "铭牌脱落", "测试", &(factory_now() - Duration::days(3))).expect("设豁免");
    let mut connection = store::open_main(&fx.config).expect("库");
    crate::worker::periodic(&fx.config, &mut connection).expect("定时工作一轮");
    let waiver = &plate_waivers::waivers_of(&fx.connection, device.id).expect("查")[0];
    assert_eq!(waiver.end_kind.as_deref(), Some(END_EXPIRED), "worker 定时工作补记了到期自动恢复");
}

#[test]
fn ocr三种结论_豁免期内读不清只提示不标红_错拍他机与指纹查重照常() {
    let fx = fixture();
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    let (previous_day, previous_shift) = neighbor_shift(day, shift, -1);
    let previous_received = shift_times(previous_day, previous_shift).starts_at + Duration::minutes(30);
    // ① 不在豁免期、读不清 → 低危标红「铭牌编号读不清」，证据待复核
    let plain = fx.backdate(&fx.device("101-01"), 3);
    fx.import(&plate_submission(&fx, &plain, "uuid-ocr-0001", day, shift, now, 1));
    process_photos_with(&fx, ocr_unreadable);
    assert_eq!(flags_of(&fx, &plain, FLAG_PLATE_UNREADABLE), 1, "没有豁免：读不清照常标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND evidence_level='待复核'", plain.id)), 1);
    // ② 豁免期内读不清 → 只提示不标红；指纹查重（同一张照片在另一班次再用）照常标红
    let waived = fx.backdate(&fx.device("101-02"), 3);
    plate_waivers::set_waiver(&fx.connection, &waived, 2, "铭牌被油污覆盖", "测试", &(previous_received - Duration::hours(1))).expect("设豁免");
    fx.import(&plate_submission(&fx, &waived, "uuid-ocr-0002", previous_day, previous_shift, previous_received, 7));
    process_photos_with(&fx, ocr_unreadable);
    fx.import(&plate_submission(&fx, &waived, "uuid-ocr-0003", day, shift, now, 7));
    process_photos_with(&fx, ocr_unreadable);
    assert_eq!(flags_of(&fx, &waived, FLAG_PLATE_UNREADABLE), 0, "豁免期内读不清不标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND plate_hint LIKE '%铭牌损毁豁免期%'", waived.id)), 2, "记录上留提示");
    assert_eq!(flags_of(&fx, &waived, FLAG_DUPLICATE_PHOTO), 1, "指纹查重不在豁免之列");
    // ③ 豁免期内读成别的编号（错拍他机，高危）→ 照常标红
    let other = fx.backdate(&fx.device("101-04"), 3);
    plate_waivers::set_waiver(&fx.connection, &other, 7, "铭牌脱落", "测试", &(now - Duration::hours(1))).expect("设豁免");
    fx.import(&plate_submission(&fx, &other, "uuid-ocr-0004", day, shift, now, 11));
    process_photos_with(&fx, ocr_other_device);
    assert_eq!(flags_of(&fx, &other, FLAG_PLATE_OTHER_DEVICE), 1, "错拍他机照常标红");
    let risk: String = fx
        .connection
        .query_row("SELECT risk FROM flags WHERE device_id=? AND kind=?", rusqlite::params![other.id, FLAG_PLATE_OTHER_DEVICE], |r| r.get(0))
        .expect("风险");
    assert_eq!(risk, "high", "错拍他机是高危");
    // ④ 读对（空格、大小写不稳也算对）→ 不标红、不降证据
    let right = fx.backdate(&fx.device("101-03"), 3);
    fx.import(&plate_submission(&fx, &right, "uuid-ocr-0005", day, shift, now, 13));
    process_photos_with(&fx, ocr_reads_101_03);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE device_id={}", right.id)), 0, "读对不标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND evidence_level='中'", right.id)), 1);
    // ⑤ 正式运行的桩（引擎未接入，裁定③）：不标红、不判失败
    assert_eq!(crate::photos::read_plate_code(b"anything"), None);
}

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

/// 两台试点设备、前天的六个班次（早已出结论，与当前钟点无关）：五类各造出来。
fn reconcile_scene(fx: &Fixture) -> (NaiveDate, Vec<u8>) {
    let a = fx.backdate(&fx.device("101-01"), 5);
    let b = fx.backdate(&fx.device("101-02"), 5);
    for device in [&a, &b] {
        pilot::set_pilot_tag(&fx.connection, device, "首批试点", "测试").expect("设标签");
    }
    let day = factory_now().date_naive() - Duration::days(2);
    let in_shift = |shift: Shift| shift_times(day, shift).starts_at + Duration::hours(1);
    let item = first_item_name(fx, &a);
    fx.import(&submission(fx, &a, "uuid-pilot-0001", day, Shift::Night, in_shift(Shift::Night), &[]));
    fx.import(&submission(fx, &a, "uuid-pilot-0002", day, Shift::Mid, in_shift(Shift::Mid), &[]));
    fx.import(&submission(fx, &b, "uuid-pilot-0003", day, Shift::Night, in_shift(Shift::Night), &[&item]));
    let text = day.to_string();
    let sheet = paper_xlsx(&[
        ("101-01", &text, "晚", "是", ""),              // 系统已检、异常项一致 → 一致·已填
        ("101-01", &text, "早班", "", ""),              // 纸表已填（空=是），系统没有 → 纸有电无
        ("101-02", &text, "晚", "是", "别的异常项"),    // 双方都填、异常项不同 → 异常项不一致
        ("101-02", &text, "中", "否", ""),              // 纸表没填、系统漏检 → 双方都未填
        ("101-02", &text, "夜班", "是", ""),            // 班次认不出 → 不参与对账
        ("999-99", &text, "早", "是", ""),              // 不在对账范围的编号
    ]);
    (day, sheet)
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
fn 纸电对账出五类差异_认不出的行与范围外编号单列() {
    let fx = fixture();
    let (day, sheet) = reconcile_scene(&fx);
    let (paper, problems) = pilot::parse_paper_sheet(&sheet).expect("读纸表");
    assert_eq!(problems.len(), 1, "班次认不出的行记进问题清单：{problems:?}");
    assert!(problems[0].contains("夜班"));
    let tagged = pilot::devices_with_tag(&fx.connection, "首批试点").expect("查");
    let devices: Vec<Device> = tagged.iter().map(|id| devices::get_device(&fx.connection, *id).expect("查").expect("在")).collect();
    assert_eq!(pilot::unmatched_paper_codes(&paper, &devices), vec!["999-99".to_string()]);
    let (summary, rows) = pilot::reconcile(&fx.connection, devices, day, day, &paper, &factory_now()).expect("对账");
    let count = |c: &str| summary.get(c).copied().unwrap_or_default();
    assert_eq!(count(CATEGORY_MATCH), 1);
    assert_eq!(count(CATEGORY_PAPER_ONLY), 1);
    assert_eq!(count(CATEGORY_SYSTEM_ONLY), 1, "101-01 中班系统已检、纸表没登记");
    assert_eq!(count(CATEGORY_BOTH_MISSING), 2, "101-02 早班、中班双方都没有");
    assert_eq!(count(CATEGORY_ABNORMAL_MISMATCH), 1);
    let mismatch = rows.iter().find(|r| r.category == CATEGORY_ABNORMAL_MISMATCH).expect("有");
    assert_eq!(mismatch.paper_abnormal, vec!["别的异常项".to_string()]);
    assert_eq!(mismatch.system_abnormal.len(), 1, "系统侧列出当前版的异常项");
    // 一次最多 31 天
    let too_long = pilot::reconcile(&fx.connection, Vec::new(), day - Duration::days(31), day, &paper, &factory_now());
    assert!(too_long.is_err_and(|e| e.to_string().contains("一次最多对账 31 天")));
    // 表头缺列整表不认
    let bad = paper_xlsx(&[]);
    let mut workbook = rust_xlsxwriter::Workbook::new();
    workbook.add_worksheet().write_string(0, 0, "设备编号").expect("写");
    let missing_columns = workbook.save_to_buffer().expect("存");
    assert!(pilot::parse_paper_sheet(&missing_columns).is_err_and(|e| e.0.contains("缺少「日期」列")));
    assert!(pilot::parse_paper_sheet(&bad).is_ok(), "只有表头没有数据行也能读");
    assert!(pilot::parse_paper_sheet(b"not an excel").is_err());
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

#[test]
fn 试运行清库_确认词与dry_run_只清点检数据不清留痕_禁用开关后拒绝() {
    let fx = fixture();
    let a = fx.backdate(&fx.device("101-01"), 3);
    let b = fx.backdate(&fx.device("101-02"), 3);
    let control = fx.backdate(&fx.device("201-01"), 3);
    for device in [&a, &b] {
        pilot::set_pilot_tag(&fx.connection, device, "首批试点", "测试").expect("设标签");
    }
    let (day, shift) = shift_of(&factory_now());
    let item = first_item_name(&fx, &b);
    fx.import(&plate_submission(&fx, &a, "uuid-purge-0001", day, shift, factory_now(), 3));
    fx.import(&submission(&fx, &b, "uuid-purge-0002", day, shift, factory_now(), &[&item]));
    fx.import(&plate_submission(&fx, &control, "uuid-purge-0003", day, shift, factory_now(), 5));
    process_photos_with(&fx, crate::photos::read_plate_code);
    let photo: (String, String) = fx
        .connection
        .query_row("SELECT name, partition FROM photo_files WHERE device_id=?", [a.id], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("照片");
    let original = crate::photos::original_path(&fx.config, &photo.1, &photo.0);
    assert!(original.exists());
    let audit_before = fx.count("SELECT COUNT(*) FROM audit_log");
    let args = |extra: &[&str]| -> Vec<String> { ["--pilot-tag", "首批试点", "--operator", "运维员"].iter().chain(extra.iter()).map(|s| s.to_string()).collect() };
    // --dry-run 只统计不清；不给确认词不清；没写执行人不执行
    trial_purge::cli(&fx.config, &args(&["--dry-run"])).expect("dry-run");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id IN ({},{})", a.id, b.id)), 2, "dry-run 不清");
    let refused = trial_purge::cli(&fx.config, &args(&["--confirm", "随便"]));
    assert!(refused.is_err_and(|e| e.to_string().contains("确认词不符")));
    assert!(trial_purge::cli(&fx.config, &["--pilot-tag".to_string(), "首批试点".to_string()]).is_err_and(|e| e.to_string().contains("--operator")));
    assert!(trial_purge::cli(&fx.config, &["--devices".into(), "000-00".into(), "--operator".into(), "运维员".into()]).is_err_and(|e| e.to_string().contains("不在设备名单里")));
    let fingerprints = store::open_fingerprints(&fx.config).expect("指纹库");
    let counts = trial_purge::count_targets(&fx.connection, &fingerprints, &[a.id, b.id]).expect("计数");
    assert!(counts.iter().any(|(t, n)| t == "submissions" && *n == 2) && counts.iter().any(|(t, n)| t == "photo_fingerprints" && *n == 1));
    // 正式执行
    trial_purge::cli(&fx.config, &args(&["--confirm", trial_purge::CONFIRM_WORD])).expect("清理");
    for table in ["submissions", "flags", "abnormal_events", "photo_files", "shift_exceptions", "missed_shift_verdicts"] {
        assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM {table} WHERE device_id IN ({},{})", a.id, b.id)), 0, "{table} 已清");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM submission_items WHERE submission_id NOT IN (SELECT id FROM submissions)"), 0, "逐项结果随记录清掉");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={}", control.id)), 1, "范围外设备不动");
    let left: i64 = fingerprints.query_row(&format!("SELECT COUNT(*) FROM photo_fingerprints WHERE device_id={}", a.id), [], |r| r.get(0)).expect("计数");
    assert_eq!(left, 0, "关联指纹一并清");
    assert!(!original.exists(), "照片文件删除");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM devices WHERE id IN ({},{})", a.id, b.id)), 2, "设备档案本身不清");
    // 裁定④：只追加留痕表一律不清，清库本身记 trial_purges 与 audit_log
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log"), audit_before + 1, "操作留痕只多不少");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='试运行数据清理' AND actor='运维员'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM trial_purges WHERE scope_text='试点标签「首批试点」'"), 1);
    assert!(fx.connection.execute("DELETE FROM trial_purges", []).is_err(), "清库留痕只追加");
    assert!(fx.connection.execute("UPDATE trial_purges SET note='改'", []).is_err());
    // 正式投产禁用开关：设上后一律拒绝（含 --dry-run）。本测试是全仓唯一读写这个环境变量的地方。
    // SAFETY：只在本测试线程里设置并立即恢复，其他测试不读这个变量。
    unsafe { std::env::set_var(trial_purge::DISABLE_ENV, "1") };
    let disabled = trial_purge::cli(&fx.config, &args(&["--dry-run"]));
    unsafe { std::env::remove_var(trial_purge::DISABLE_ENV) };
    assert!(disabled.is_err_and(|e| e.to_string().contains("TRIAL_PURGE_DISABLED=1")), "禁用开关后拒绝执行");
}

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
fn 调拨进来的设备_新事业部矩阵调拨日前显示调_报表不算调拨日前班次_授权后放开() {
    // 同 Python web_support.visible_from_map + reporting.build_device_matrix / inspection_status.tally_period 的 visible_from（#4 第 8 条）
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
    assert_eq!(pilot::pg::visible_from_map(&mut fx.client(), &zp, std::slice::from_ref(&device)).expect("算").get(&device.id), Some(&since));
    assert!(pilot::pg::visible_from_map(&mut fx.client(), &whole, std::slice::from_ref(&device)).expect("算").is_empty(), "全厂范围不受限");
    let jj = crate::scope::Scope::divisions(vec![DIVISION_JJ.to_string()]);
    assert!(pilot::pg::visible_from_map(&mut fx.client(), &jj, std::slice::from_ref(&device)).expect("算").is_empty(), "调出方不在此列");
    // 报表：新事业部只算调拨日及之后的班次
    let (first, last) = (today - Duration::days(8), today - Duration::days(1));
    let tally_of = |scope: &crate::scope::Scope| {
        crate::reporting::pg::period_report(&mut fx.client(), scope, vec![device.clone()], first, last, &now).expect("报表").by_device[0].1.clone()
    };
    let missing_of = |scope: &crate::scope::Scope| tally_of(scope).missing;
    assert!(tally_of(&zp).details.iter().all(|d| d.biz_date >= since.to_string()), "问题明细里没有调拨日之前的班次");
    let (all_missing, zp_missing) = (missing_of(&whole), missing_of(&zp));
    assert!(zp_missing > 0 && zp_missing < all_missing, "新事业部不算调拨日之前的漏检：{zp_missing} / {all_missing}");
    // 矩阵：调拨日之前的格子显示「调」
    let month = ei_core::calendar::inspection_month_of(since);
    let visible = pilot::pg::visible_from_map(&mut fx.client(), &zp, std::slice::from_ref(&device)).expect("算").get(&device.id).copied();
    let ledger = crate::ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).expect("判定账");
    let matrix = crate::reporting::pg::build_matrix_from_ledger(&mut client, &ledger, &device, month, &now, visible).expect("矩阵");
    let days = month.days();
    for row in &matrix.rows {
        for (index, cells) in row.days.iter().enumerate() {
            let hidden = days[index] < since;
            assert!(cells.iter().all(|c| (c.text == crate::reporting::MARK_BEFORE_TRANSFER) == hidden), "{} 第 {index} 天", row.item_name);
        }
    }
    let path = format!("/matrix?device_id={}&month={}", device.id, month.file_label());
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &path, None, None);
    let hidden_any = days.iter().any(|d| *d < since);
    assert_eq!(page.contains(r#"title="调拨前（未授权查看）""#), hidden_any, "新事业部设备员的矩阵页");
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &path, None, None);
    assert!(!page.contains(r#"title="调拨前（未授权查看）""#), "设备部门不受限");
    // 管理员授权本事业部看调拨前历史后放开
    crate::pg::write_tx(&mut client, "授权调拨前历史", |tx| pilot::pg::grant_history(tx, &device, DIVISION_ZP, "it_admin")).expect("授权");
    assert!(pilot::pg::visible_from_map(&mut fx.client(), &zp, std::slice::from_ref(&device)).expect("算").is_empty());
    assert_eq!(missing_of(&zp), all_missing, "授权后与全厂口径一致");
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &path, None, None);
    assert!(!page.contains(r#"title="调拨前（未授权查看）""#), "授权后矩阵不再遮挡");
}

#[test]
fn 名单导入里换事业部的行指向调拨入口() {
    let fx = fixture();
    let device = fx.device("101-01");
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    for (column, title) in ["设备编号", "设备名称", "事业部"].iter().enumerate() {
        sheet.write_string(0, column as u16, *title).expect("写");
    }
    for (column, value) in [device.code.as_str(), device.name.as_str(), DIVISION_ZP].iter().enumerate() {
        sheet.write_string(1, column as u16, *value).expect("写");
    }
    let bytes = workbook.save_to_buffer().expect("存");
    let parsed = crate::device_import::parse_rows(&bytes).expect("解析");
    let rows = crate::device_import::precheck(&fx.connection, parsed, &|_| true, factory_now().date_naive()).expect("预检");
    let error = rows[0].error.clone().unwrap_or_default();
    assert!(error.contains("按调拨办理") && error.contains(&format!("/devices/{}", device.id)), "错误行指向设备详情页的调拨入口：{error}");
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
