//! 工单 #74①：设备档案身份、铭牌损毁豁免期、铭牌编号核对、试点纸电对账、试运行数据清理（业务规格 #20 五期、#11 第 3 条）。
//!
//! 现行版原先只有「与旧版逐条一致」的对拍、并发用例和页面用例；这里直接断言各条规则。

use super::ZP;
use crate::devices::{self, Device};
use crate::ferry_import::Outcome;
use crate::pg::write_tx;
use crate::pilot::{self, CATEGORY_ABNORMAL_MISMATCH, CATEGORY_BOTH_MISSING, CATEGORY_MATCH, CATEGORY_PAPER_ONLY, CATEGORY_SYSTEM_ONLY};
use crate::plate_waivers::{END_EXPIRED, END_REVOKED, pg as waivers};
use crate::store::{FLAG_DUPLICATE_PHOTO, FLAG_PLATE_OTHER_DEVICE, FLAG_PLATE_UNREADABLE};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use crate::trial_purge;
use crate::worker::PHOTO_LANE;
use crate::worker::queue::{Executor, LeaseKeeper, Task, process_available};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, at, factory_now, neighbor_shift, shift_of, shift_times};
use ei_core::contract::{PhotoBlob, Record};
use postgres::Client;

/// 试点标签（样例）。
const PILOT_TAG: &str = "首批试点";
/// 豁免期天数的上下限（#20 五期：1 到 7 天）。
const WAIVER_MIN_DAYS: i64 = 1;
const WAIVER_MAX_DAYS: i64 = 7;
/// 判漏检要把设备建档时间往前推的天数。
const BACKDATE_DAYS: i64 = 3;

/// 与某台设备同编号的一份新建档资料。
fn same_code_as(device: &Device, name: &str) -> devices::NewDevice {
    devices::NewDevice {
        code: device.code.clone(),
        name: name.into(),
        division: device.division.clone(),
        team: String::new(),
        category: String::new(),
        template_id: device.template_id,
        shift_plan: None,
        status: None,
    }
}

fn create(fx: &PgFixture, new: &devices::NewDevice, today: NaiveDate) -> anyhow::Result<i64> {
    write_tx(&mut fx.client(), "建档", |tx| devices::pg::create_device(tx, new, "测试", today))
}

fn retire(fx: &PgFixture, device_id: i64, today: NaiveDate) {
    write_tx(&mut fx.client(), "停用", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        devices::pg::retire_device(tx, device_id, today, "报废拆除", true, "测试")
    })
    .expect("停用");
}

/// 带铭牌照的提交（`photo_seed` 不同照片不同）。
fn plate_submission(fx: &PgFixture, device: &Device, uuid: &str, on: NaiveDate, shift: Shift, received_at: FactoryTime, photo_seed: u32) -> Record {
    let mut record = pg_submission(fx, device, uuid, on, shift, received_at, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(photo_seed, None)));
    }
    record
}

/// 用给定的铭牌编号识别函数把照片车道上的任务全部处理完（正式运行用桩，测试给替身）。
fn process_photos_with(fx: &PgFixture, ocr: fn(&[u8]) -> Option<String>) {
    let executor = Executor::with_lease(&PHOTO_LANE, 0, std::time::Duration::from_secs(60));
    let keeper = LeaseKeeper::new();
    let handler = |client: &mut Client, task: &Task, executor: &Executor| crate::photos::pg::process_photo_with_ocr(&fx.config, client, task, executor, ocr);
    process_available(&mut fx.client(), &PHOTO_LANE, &executor, &keeper, &handler, None).expect("处理照片");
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

fn flags_of(fx: &PgFixture, device: &Device, kind: &str) -> i64 {
    fx.client().query_one("SELECT COUNT(*) FROM flags WHERE device_id=$1 AND kind=$2", &[&device.id, &kind]).expect("计数").get(0)
}

fn set_waiver(fx: &PgFixture, device: &Device, days: i64, reason: &str, now: &FactoryTime) -> anyhow::Result<i64> {
    write_tx(&mut fx.client(), "设豁免", |tx| waivers::set_waiver(tx, device, days, reason, "测试", now))
}

/// #11 第 3 条：设备档案主键不可变、设备不许删除（只许停用）；编号唯一只约束在用设备——报废后同编号可以新建，新旧两份档案并存。
#[test]
fn 设备档案主键不可变_设备不许删除_编号唯一只约束非报废() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.device("101-01");
    let changed = client.execute("UPDATE devices SET id=id+1000 WHERE id=$1", &[&device.id]).expect_err("禁止改主键");
    assert!(changed.as_db_error().is_some_and(|e| e.message().contains("不可变")), "{changed}");
    client.execute("DELETE FROM devices WHERE id=$1", &[&device.id]).expect_err("禁止删设备");
    client.execute("UPDATE devices SET name='改名' WHERE id=$1", &[&device.id]).expect("其他字段照常可改");
    let copy = same_code_as(&device, "同编号");
    let today = factory_now().date_naive();
    assert!(create(&fx, &copy, today).is_err(), "在用设备编号唯一");
    retire(&fx, device.id, today);
    let reused = create(&fx, &copy, today).expect("报废后同编号可新建");
    assert!(reused > device.id, "新档案是新的、更大的主键");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE code='101-01'"), 2, "新旧两份档案并存");
}

/// #20 五期：报废后同编号新建的是独立档案——配置包下发新档案的 device_id；导入按 device_id 认档案，新旧记录不串账；
/// device_id 与编号对不上整条拒收；没带 device_id 时先按令牌、再按在用编号认；报废档案的旧令牌提交进拦截区、记在旧档案名下。
#[test]
fn 报废后同编号新建独立档案_配置包与导入按device_id认档案不串账() {
    let Some(fx) = pg_fixture() else { return };
    let old = fx.backdate(&fx.device("101-02"), BACKDATE_DAYS);
    let received = factory_now();
    let (on, shift) = shift_of(&received);
    // 报废前的一条记录归旧档案
    assert!(matches!(fx.import(&pg_submission(&fx, &old, "uuid-t74-ident-0001", on, shift, received, &[])), Outcome::Imported(..)));
    let today = received.date_naive();
    retire(&fx, old.id, today);
    let new_id = create(&fx, &same_code_as(&old, "复用编号的新设备"), today).expect("同编号新建");
    let new = devices::pg::get_device(&mut fx.client(), new_id).expect("查").expect("在");
    let config = crate::config_publish::pg::build_config(&mut fx.client(), &factory_now()).expect("配置包");
    let entry = config.devices.iter().find(|d| d.code == old.code).expect("配置包有这个编号");
    assert_eq!(entry.device_id, new_id, "配置包下发的是新档案的 device_id");
    let submissions_of = |device_id: i64| fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={device_id}"));
    // 新设备的提交按 device_id 记在新档案下
    let (next_day, next_shift) = neighbor_shift(on, shift, 1);
    assert!(matches!(fx.import(&pg_submission(&fx, &new, "uuid-t74-ident-0002", next_day, next_shift, received, &[])), Outcome::Imported(..)));
    assert_eq!(submissions_of(new_id), 1, "新档案只有自己的记录");
    assert_eq!(submissions_of(old.id), 1, "旧档案的记录不串到新档案");
    // 以下几条都从「新档案第三班的提交」改一两个字段而来
    let (third_day, third_shift) = neighbor_shift(on, shift, 2);
    let altered = |uuid: &str, received_at: FactoryTime, alter: &dyn Fn(&mut ei_core::contract::SubmissionRecord)| {
        let mut record = pg_submission(&fx, &new, uuid, third_day, third_shift, received_at, &[]);
        if let Record::Submission { data, .. } = &mut record {
            alter(data);
        }
        fx.import(&record)
    };
    let other_device_id = fx.device("101-01").id;
    let mismatched = altered("uuid-t74-ident-0003", received, &|data| data.device_id = other_device_id);
    assert!(matches!(&mismatched, Outcome::Rejected(reason) if reason.contains("对不上")), "device_id 与编号对不上整条拒收：{mismatched:?}");
    // 没带 device_id（0）：按令牌认档案 → 新档案
    assert!(matches!(altered("uuid-t74-ident-0004", received, &|data| data.device_id = 0), Outcome::Imported(..)));
    assert_eq!(submissions_of(new_id), 2, "按令牌认到新档案");
    // 没带 device_id、旧令牌、报废之后才收妥：令牌留痕指向旧档案 → 认旧档案，作废令牌被拦截，不入新档案的账
    let after_retire = factory_now() + Duration::seconds(1);
    let stale = altered("uuid-t74-ident-0005", after_retire, &|data| {
        data.device_id = 0;
        data.qr_token = old.qr_token.clone();
    });
    assert!(matches!(stale, Outcome::Held(_)), "报废档案的旧令牌提交进拦截区：{stale:?}");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM held_records WHERE device_id={}", old.id)), 1, "拦截记在旧档案名下");
    // 没带 device_id、令牌也认不出：按在用编号认（新档案），令牌不属于它照样拦截
    let unknown = altered("uuid-t74-ident-0006", received, &|data| {
        data.device_id = 0;
        data.qr_token = "never-issued-token".into();
    });
    assert!(matches!(unknown, Outcome::Held(_)), "{unknown:?}");
    // 名单里没有的编号：整条拒收
    let ghost = altered("uuid-t74-ident-0007", received, &|data| {
        data.device_id = 0;
        data.device_code = "000-00".into();
    });
    assert!(matches!(&ghost, Outcome::Rejected(reason) if reason.contains("不在主系统设备名单里")), "{ghost:?}");
    assert_eq!(submissions_of(new_id), 2, "被拦截、被拒收的都没入新档案的账");
}

/// #20 五期：铭牌损毁豁免期 1 到 7 天、原因必填、同一台同时只许一个生效；生效区间是 [起, 止)，到点即失效；
/// 到期由后台补记「到期自动恢复」留痕（只补一次）；提前撤销要写原因并留痕，已结束的不能再撤；停用设备不设豁免。
#[test]
fn 铭牌豁免期_1到7天_原因必填_同时只许一个_撤销与到期都留痕() {
    const WAIVER_DAYS: i64 = 3;
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.device("101-01");
    let set_at = at(NaiveDate::from_ymd_opt(2026, 12, 1).expect("日期"), chrono::NaiveTime::from_hms_opt(9, 15, 30).expect("钟点"));
    assert!(set_waiver(&fx, &device, WAIVER_MIN_DAYS - 1, "铭牌脱落", &set_at).is_err(), "至少 1 天");
    assert!(set_waiver(&fx, &device, WAIVER_MAX_DAYS + 1, "铭牌脱落", &set_at).is_err(), "最多 7 天");
    assert!(set_waiver(&fx, &device, WAIVER_DAYS, "  ", &set_at).is_err(), "原因必填");
    let waiver_id = set_waiver(&fx, &device, WAIVER_DAYS, "铭牌被油污覆盖", &set_at).expect("设定");
    assert!(set_waiver(&fx, &device, 2, "再设一次", &(set_at + Duration::hours(1))).is_err(), "同时只许一个生效中的豁免");
    // 生效区间 [起, 止)
    let ends_at = set_at + Duration::days(WAIVER_DAYS);
    let mut active = |moment: FactoryTime| waivers::active_waiver(&mut client, device.id, &moment).expect("查").is_some();
    assert!(active(ends_at - Duration::seconds(1)));
    assert!(!active(ends_at), "到期自动失效，不依赖后台补记");
    assert!(!active(set_at - Duration::seconds(1)));
    // 后台补记「到期自动恢复」：没到期不补，到期补一次，重复跑不重复补
    let expire = |now: FactoryTime| waivers::expire_due_waivers(&mut fx.client(), &now).expect("补记");
    assert_eq!(expire(ends_at - Duration::days(1)), 0);
    assert_eq!(expire(ends_at + Duration::days(1)), 1);
    assert_eq!(expire(ends_at + Duration::days(2)), 0);
    let waiver = &waivers::waivers_of(&mut fx.client(), device.id).expect("查")[0];
    assert_eq!((waiver.id, waiver.end_kind.as_deref(), waiver.ended_by.as_deref()), (waiver_id, Some(END_EXPIRED), Some("系统")));
    assert_eq!(waiver.ended_at.as_deref(), Some(waiver.ends_at.as_str()), "结束时刻记豁免本来的止期");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='铭牌损毁豁免期到期' AND actor='系统'"), 1);
    // 提前撤销
    let again_at = ends_at + Duration::days(3);
    let second = set_waiver(&fx, &device, WAIVER_MAX_DAYS, "铭牌字迹磨损", &again_at).expect("重设");
    let revoked_at = again_at + Duration::hours(2);
    let revoke = |note: &str, now: &FactoryTime| write_tx(&mut fx.client(), "撤销", |tx| waivers::revoke_waiver(tx, &device, second, "测试", note, now));
    assert!(revoke("", &revoked_at).is_err(), "撤销要写原因");
    revoke("铭牌已补做", &revoked_at).expect("撤销");
    let mut client = fx.client();
    assert!(waivers::active_waiver(&mut client, device.id, &(revoked_at + Duration::hours(1))).expect("查").is_none(), "撤销后不再生效");
    assert!(waivers::active_waiver(&mut client, device.id, &(revoked_at - Duration::hours(1))).expect("查").is_some(), "撤销前的时段仍算豁免期");
    assert!(revoke("再撤", &(revoked_at + Duration::hours(2))).is_err(), "已结束的不能再撤");
    assert_eq!(waivers::waivers_of(&mut client, device.id).expect("查")[0].end_kind.as_deref(), Some(END_REVOKED));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('设铭牌损毁豁免期','撤销铭牌损毁豁免期')"), 3, "两次设定、一次撤销");
    // 停用设备不需要设豁免
    retire(&fx, device.id, factory_now().date_naive());
    let retired = devices::pg::get_device(&mut client, device.id).expect("查").expect("在");
    assert!(set_waiver(&fx, &retired, WAIVER_MIN_DAYS, "铭牌脱落", &factory_now()).is_err());
}

/// #20 五期：豁免到期的留痕由后台定时工作补记（不用人点）。
#[test]
fn 后台定时工作补记豁免到期留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-02");
    // 三天前设的 1 天豁免：早已到期（相对任何时刻的「现在」都成立）
    set_waiver(&fx, &device, WAIVER_MIN_DAYS, "铭牌脱落", &(factory_now() - Duration::days(3))).expect("设豁免");
    crate::worker::pg::periodic(&fx.config, &mut fx.client()).expect("定时工作一轮");
    let waiver = &waivers::waivers_of(&mut fx.client(), device.id).expect("查")[0];
    assert_eq!(waiver.end_kind.as_deref(), Some(END_EXPIRED), "后台定时工作补记了到期自动恢复");
}

/// #20 五期铭牌编号核对：读不清 → 低危标红、证据待复核；豁免期内读不清只在记录上留提示、不标红，
/// 但指纹查重与「读成别的编号（错拍他机，高危）」不在豁免之列；读对不标红；识别引擎没接入时的桩不下结论。
#[test]
fn ocr三种结论_豁免期内读不清只提示不标红_错拍他机与指纹查重照常() {
    let Some(fx) = pg_fixture() else { return };
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    let (previous_day, previous_shift) = neighbor_shift(on, shift, -1);
    let previous_received = shift_times(previous_day, previous_shift).starts_at + Duration::minutes(30);
    let backdated = |code: &str| fx.backdate(&fx.device(code), BACKDATE_DAYS);
    // ① 不在豁免期、读不清
    let plain = backdated("101-01");
    fx.import(&plate_submission(&fx, &plain, "uuid-t74-ocr-0001", on, shift, now, 1));
    process_photos_with(&fx, ocr_unreadable);
    assert_eq!(flags_of(&fx, &plain, FLAG_PLATE_UNREADABLE), 1, "没有豁免：读不清照常标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND evidence_level='待复核'", plain.id)), 1);
    // ② 豁免期内读不清 → 只提示不标红；同一张照片在另一班次再用，指纹查重照常标红
    let waived = backdated("101-02");
    let same_photo_seed = 7;
    set_waiver(&fx, &waived, 2, "铭牌被油污覆盖", &(previous_received - Duration::hours(1))).expect("设豁免");
    fx.import(&plate_submission(&fx, &waived, "uuid-t74-ocr-0002", previous_day, previous_shift, previous_received, same_photo_seed));
    process_photos_with(&fx, ocr_unreadable);
    fx.import(&plate_submission(&fx, &waived, "uuid-t74-ocr-0003", on, shift, now, same_photo_seed));
    process_photos_with(&fx, ocr_unreadable);
    assert_eq!(flags_of(&fx, &waived, FLAG_PLATE_UNREADABLE), 0, "豁免期内读不清不标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND plate_hint LIKE '%铭牌损毁豁免期%'", waived.id)), 2, "记录上留提示");
    assert_eq!(flags_of(&fx, &waived, FLAG_DUPLICATE_PHOTO), 1, "指纹查重不在豁免之列");
    // ③ 豁免期内读成别的编号（错拍他机，高危）→ 照常标红
    let other = backdated("101-04");
    set_waiver(&fx, &other, WAIVER_MAX_DAYS, "铭牌脱落", &(now - Duration::hours(1))).expect("设豁免");
    fx.import(&plate_submission(&fx, &other, "uuid-t74-ocr-0004", on, shift, now, 11));
    process_photos_with(&fx, ocr_other_device);
    assert_eq!(flags_of(&fx, &other, FLAG_PLATE_OTHER_DEVICE), 1, "错拍他机照常标红");
    let risk: String = fx.client().query_one("SELECT risk FROM flags WHERE device_id=$1 AND kind=$2", &[&other.id, &FLAG_PLATE_OTHER_DEVICE]).expect("风险").get(0);
    assert_eq!(risk, "high", "错拍他机是高危");
    // ④ 读对 → 不标红、不降证据
    let right = backdated("101-03");
    fx.import(&plate_submission(&fx, &right, "uuid-t74-ocr-0005", on, shift, now, 13));
    process_photos_with(&fx, ocr_reads_101_03);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE device_id={}", right.id)), 0, "读对不标红");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={} AND evidence_level='中'", right.id)), 1);
    // ⑤ 正式运行的桩（识别引擎未接入）：不下结论
    assert_eq!(crate::photos::read_plate_code(b"anything"), None);
}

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

/// #20 五期试点纸电对账：按设备 × 班次比对纸表与系统，出五类结论（一致、仅纸表有、仅系统有、双方都没有、异常项不一致）；
/// 班次认不出的行进问题清单，范围外的编号单列；一次最多 31 天；表头缺列整表不认。
#[test]
fn 纸电对账出五类差异_认不出的行与范围外编号单列() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let a = fx.backdate(&fx.device("101-01"), 5);
    let b = fx.backdate(&fx.device("101-02"), 5);
    for device in [&a, &b] {
        write_tx(&mut client, "设试点标签", |tx| pilot::pg::set_pilot_tag(tx, device, PILOT_TAG, "测试")).expect("设标签");
    }
    let on = factory_now().date_naive() - Duration::days(2);
    let in_shift = |shift: Shift| shift_times(on, shift).starts_at + Duration::hours(1);
    let item = pg_first_item_name(&fx, &a);
    fx.import(&pg_submission(&fx, &a, "uuid-t74-pilot-0001", on, Shift::Night, in_shift(Shift::Night), &[]));
    fx.import(&pg_submission(&fx, &a, "uuid-t74-pilot-0002", on, Shift::Mid, in_shift(Shift::Mid), &[]));
    fx.import(&pg_submission(&fx, &b, "uuid-t74-pilot-0003", on, Shift::Night, in_shift(Shift::Night), &[&item]));
    let text = on.to_string();
    let sheet = paper_xlsx(&[
        ("101-01", &text, "晚", "是", ""),
        ("101-01", &text, "早班", "", ""),
        ("101-02", &text, "晚", "是", "别的异常项"),
        ("101-02", &text, "中", "否", ""),
        ("101-02", &text, "夜班", "是", ""),
        ("999-99", &text, "早", "是", ""),
    ]);
    let (paper, problems) = pilot::parse_paper_sheet(&sheet).expect("读纸表");
    assert_eq!(problems.len(), 1, "班次认不出的行记进问题清单：{problems:?}");
    assert!(problems[0].contains("夜班"));
    let tagged = pilot::pg::devices_with_tag(&mut client, PILOT_TAG).expect("查");
    let devices: Vec<Device> = tagged.iter().map(|id| devices::pg::get_device(&mut client, *id).expect("查").expect("在")).collect();
    assert_eq!(pilot::unmatched_paper_codes(&paper, &devices), vec!["999-99".to_string()]);
    let (summary, rows) = pilot::pg::reconcile(&mut client, devices, on, on, &paper, &factory_now()).expect("对账");
    let count = |category: &str| summary.get(category).copied().unwrap_or_default();
    assert_eq!(count(CATEGORY_MATCH), 1, "101-01 晚班双方都有");
    assert_eq!(count(CATEGORY_PAPER_ONLY), 1, "101-01 早班纸表有、系统没有");
    assert_eq!(count(CATEGORY_SYSTEM_ONLY), 1, "101-01 中班系统已检、纸表没登记");
    assert_eq!(count(CATEGORY_BOTH_MISSING), 2, "101-02 早班、中班双方都没有");
    assert_eq!(count(CATEGORY_ABNORMAL_MISMATCH), 1, "101-02 晚班异常项对不上");
    let mismatch = rows.iter().find(|r| r.category == CATEGORY_ABNORMAL_MISMATCH).expect("有");
    assert_eq!(mismatch.paper_abnormal, vec!["别的异常项".to_string()]);
    assert_eq!(mismatch.system_abnormal.len(), 1, "系统侧列出当前版的异常项");
    let too_long = pilot::pg::reconcile(&mut client, Vec::new(), on - Duration::days(31), on, &paper, &factory_now());
    assert!(too_long.is_err_and(|e| e.to_string().contains("一次最多对账 31 天")));
    // 表头缺列整表不认；只有表头没有数据行也能读
    let mut workbook = rust_xlsxwriter::Workbook::new();
    workbook.add_worksheet().write_string(0, 0, "设备编号").expect("写");
    let missing_columns = workbook.save_to_buffer().expect("存");
    assert!(pilot::parse_paper_sheet(&missing_columns).is_err_and(|e| e.0.contains("缺少「日期」列")));
    assert!(pilot::parse_paper_sheet(&paper_xlsx(&[])).is_ok(), "只有表头没有数据行也能读");
    assert!(pilot::parse_paper_sheet(b"not an excel").is_err());
}

/// #20 五期试运行数据清理（命令行）：`--dry-run` 只统计不清；确认词不符、没写执行人、编号不在名单里都拒绝；
/// 正式执行只清范围内设备的点检数据（连同照片文件与指纹），设备档案与留痕不清，清理本身留痕；设了禁用开关后一律拒绝。
#[test]
fn 试运行清库_确认词与dry_run_只清点检数据不清留痕_禁用开关后拒绝() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let backdated = |code: &str| fx.backdate(&fx.device(code), BACKDATE_DAYS);
    let (a, b, control) = (backdated("101-01"), backdated("101-02"), backdated("201-01"));
    for device in [&a, &b] {
        write_tx(&mut client, "设试点标签", |tx| pilot::pg::set_pilot_tag(tx, device, PILOT_TAG, "测试")).expect("设标签");
    }
    let (on, shift) = shift_of(&factory_now());
    let item = pg_first_item_name(&fx, &b);
    fx.import(&plate_submission(&fx, &a, "uuid-t74-purge-0001", on, shift, factory_now(), 3));
    fx.import(&pg_submission(&fx, &b, "uuid-t74-purge-0002", on, shift, factory_now(), &[&item]));
    fx.import(&plate_submission(&fx, &control, "uuid-t74-purge-0003", on, shift, factory_now(), 5));
    process_photos_with(&fx, crate::photos::read_plate_code);
    let row = client.query_one("SELECT name, partition FROM photo_files WHERE device_id=$1", &[&a.id]).expect("照片");
    let original = crate::photos::original_path(&fx.config, &row.get::<_, String>(1), &row.get::<_, String>(0));
    assert!(original.exists());
    let in_scope = format!("device_id IN ({},{})", a.id, b.id);
    let audit_before = fx.count("SELECT COUNT(*) FROM audit_log");
    // 清理要用表主人（迁移账号）跑
    let mut owner = fx.test_db.migrator_client();
    let mut run = |args: &[&str]| trial_purge::pg::cli_with(&fx.config, &mut owner, &args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let scoped = |extra: &[&'static str]| -> Vec<&'static str> { ["--pilot-tag", PILOT_TAG, "--operator", "运维员"].iter().chain(extra).copied().collect() };
    run(&scoped(&["--dry-run"])).expect("dry-run");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE {in_scope}")), 2, "dry-run 不清");
    assert!(run(&scoped(&["--confirm", "随便"])).is_err_and(|e| e.to_string().contains("确认词不符")));
    assert!(run(&["--pilot-tag", PILOT_TAG]).is_err_and(|e| e.to_string().contains("--operator")));
    assert!(run(&["--devices", "000-00", "--operator", "运维员"]).is_err_and(|e| e.to_string().contains("不在设备名单里")));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE {in_scope}")), 2, "被拒绝的几次都没清");
    let counts = trial_purge::pg::count_targets(&mut client, &[a.id, b.id]).expect("计数");
    assert!(counts.iter().any(|(t, n)| t == "submissions" && *n == 2) && counts.iter().any(|(t, n)| t == "photo_fingerprints" && *n == 1), "{counts:?}");
    // 正式执行
    run(&scoped(&["--confirm", trial_purge::CONFIRM_WORD])).expect("清理");
    // 照片指纹在同库的 fingerprints 模式下，与主库各表同一个事务清
    for table in ["submissions", "flags", "abnormal_events", "photo_files", "shift_exceptions", "missed_shift_verdicts", "fingerprints.photo_fingerprints"] {
        assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM {table} WHERE {in_scope}")), 0, "{table} 已清");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM submission_items WHERE submission_id NOT IN (SELECT id FROM submissions)"), 0, "逐项结果随记录清掉");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE device_id={}", control.id)), 1, "范围外设备不动");
    assert!(!original.exists(), "照片文件删除");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM devices WHERE id IN ({},{})", a.id, b.id)), 2, "设备档案本身不清");
    // 只追加留痕表一律不清，清理本身记 trial_purges 与 audit_log
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log"), audit_before + 1, "操作留痕只多不少");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='试运行数据清理' AND actor='运维员'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM trial_purges WHERE scope_text='试点标签「首批试点」'"), 1);
    // 正式投产禁用开关：设上后一律拒绝（含 --dry-run）。
    // SAFETY：环境变量是整个测试进程共用的。这里设上之后只做一次立即返回的调用就恢复；
    // 读这个变量的只有试运行清理本身（别的清理用例若恰好撞进这一瞬间会被拒绝，属已知的极小窗口）。
    unsafe { std::env::set_var(trial_purge::DISABLE_ENV, "1") };
    let disabled = run(&scoped(&["--dry-run"]));
    unsafe { std::env::remove_var(trial_purge::DISABLE_ENV) };
    assert!(disabled.is_err_and(|e| e.to_string().contains("TRIAL_PURGE_DISABLED=1")), "禁用开关后拒绝执行");
}

/// #20 五期：设备名单导入不许顺手换事业部——换事业部的行预检报错，并指向设备详情页的调拨入口。
#[test]
fn 名单导入里换事业部的行指向调拨入口() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let mut workbook = rust_xlsxwriter::Workbook::new();
    let sheet = workbook.add_worksheet();
    for (column, title) in ["设备编号", "设备名称", "事业部"].iter().enumerate() {
        sheet.write_string(0, column as u16, *title).expect("写");
    }
    for (column, value) in [device.code.as_str(), device.name.as_str(), ZP].iter().enumerate() {
        sheet.write_string(1, column as u16, *value).expect("写");
    }
    let bytes = workbook.save_to_buffer().expect("存");
    let parsed = crate::device_import::parse_rows(&bytes).expect("解析");
    let rows = crate::device_import::pg::precheck(&mut fx.client(), parsed, &|_| true, factory_now().date_naive()).expect("预检");
    let error = rows[0].error.clone().unwrap_or_default();
    assert!(error.contains("按调拨办理") && error.contains(&format!("/devices/{}", device.id)), "错误行指向设备详情页的调拨入口：{error}");
}
