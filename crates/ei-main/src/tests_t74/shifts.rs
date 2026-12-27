//! 工单 #74①：记录入账（强幂等、拒收、作废令牌拦截）与班次判定（漏检冻结与改判、应检班次、设备状态免检、免检申报）
//! （业务规格 第 7、8、9 条，#4 第 3 条，#8 第 2、3 条）。
//!
//! 现行版原先主要靠「与旧版逐条一致」的对拍；这里直接写死期望值。

use super::{declare, set_exemption, shift_state};
use crate::devices;
use crate::ferry_import::Outcome;
use crate::ledger::{self, EXCEPTION_SOURCE_BACKEND, EXCEPTION_SOURCE_BACKFILL, ShiftState};
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, shift_of, shift_times};

/// 判漏检要把设备建档时间往前推的天数。
const BACKDATE_DAYS: i64 = 5;

fn reissue(fx: &PgFixture, device_id: i64, reason: &str) -> String {
    write_tx(&mut fx.client(), "作废重发", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        devices::pg::reissue_token(tx, device_id, reason, "测试")
    })
    .expect("作废重发")
}

/// 某台某班的漏检冻结结论（没有冻结记录时为空串）。
fn verdict(fx: &PgFixture, device_id: i64, on: NaiveDate, shift: Shift) -> String {
    fx.client()
        .query_opt("SELECT state FROM missed_shift_verdicts WHERE device_id=$1 AND biz_date=$2 AND shift_key=$3", &[&device_id, &on.to_string(), &shift.key()])
        .expect("查")
        .map(|row| row.get(0))
        .unwrap_or_default()
}

/// #8 第 3 条：同一记录编号重复到达只入账一次（强幂等）。
#[test]
fn 同一记录编号重复到达只入账一次() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    let record = pg_submission(&fx, &device, "uuid-t74-dup-0001", on, shift, now, &[]);
    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
    assert_eq!(fx.import(&record), Outcome::Duplicate, "记录编号强幂等");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1);
}

/// #8 第 3 条：记录编号格式不合、或设备编号在名单里对不上的记录只拒收这一条，不入账。
#[test]
fn 编号格式不合或设备对不上的记录只拒收这一条() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    assert!(matches!(fx.import(&pg_submission(&fx, &device, "bad id!", on, shift, now, &[])), Outcome::Rejected(_)));
    let mut wrong = device.clone();
    wrong.code = "不存在的编号".into();
    wrong.id = 0; // 不带档案主键，只凭编号认
    assert!(matches!(fx.import(&pg_submission(&fx, &wrong, "uuid-t74-wrong-device", on, shift, now, &[])), Outcome::Rejected(_)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0);
}

/// #8 第 2 条：令牌作废之后才收妥的旧令牌提交在导入层拦截——不入正式账、进拦截区、发通知；再到达按重复处理；
/// 设备员核实放行后按原样入账。
#[test]
fn 作废之后才收妥的旧令牌提交进拦截区_放行后入账() {
    let Some(fx) = pg_fixture() else { return };
    let old = fx.device("101-02");
    reissue(&fx, old.id, "标签污损");
    let now = factory_now() + Duration::seconds(5); // 作废时刻之后才收妥
    let (on, shift) = shift_of(&now);
    let record = pg_submission(&fx, &old, "uuid-t74-held-0001", on, shift, now, &[]);
    assert!(matches!(fx.import(&record), Outcome::Held(_)), "导入层拦截");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0, "被拦截的不入正式账");
    assert_eq!(fx.count("SELECT COUNT(*) FROM held_records WHERE state='pending'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='作废令牌拦截'"), 1, "通知设备部门与事业部设备员");
    assert_eq!(fx.import(&record), Outcome::Duplicate, "已在拦截区的再到达按重复处理");
    let held_id = fx.count("SELECT id FROM held_records");
    crate::ferry_import::pg::release_held(&fx.config, &mut fx.client(), held_id, "测试设备员", "核实为本人现场填写").expect("放行");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "放行后按原样入账");
    assert_eq!(fx.count("SELECT COUNT(*) FROM held_records WHERE state='released'"), 1);
}

/// #8 第 2 条：令牌作废之前就已在采集端收妥的旧令牌提交，摆渡晚到也照常入账（按收妥时刻判，不按到达时刻）。
#[test]
fn 作废之前已收妥的旧令牌提交照常入账() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-02"), 1);
    let received_before_revoke = factory_now() - Duration::minutes(10);
    reissue(&fx, device.id, "设备转移");
    let (on, shift) = shift_of(&received_before_revoke);
    let outcome = fx.import(&pg_submission(&fx, &device, "uuid-t74-before-revoke", on, shift, received_before_revoke, &[]));
    assert!(matches!(outcome, Outcome::Imported(..)), "{outcome:?}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM held_records"), 0);
}

/// 第 7 条：过了迟交护栏仍未填才冻结为漏检，当前班次不冻结；护栏内收妥的迟交因摆渡延迟在冻结之后才到主系统时，
/// 改判为逾期补填，原冻结记录留痕不删。
#[test]
fn 过了迟交护栏仍未填才冻结漏检_合格迟交晚到时改判留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), BACKDATE_DAYS); // 三班全检
    let now = factory_now();
    let yesterday = now.date_naive() - Duration::days(1);
    assert!(ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结") > 0);
    assert_eq!(verdict(&fx, device.id, yesterday, Shift::Early), "missing", "昨天早班早已过迟交护栏，冻结为漏检");
    let (current_day, current_shift) = shift_of(&now);
    assert_eq!(verdict(&fx, device.id, current_day, current_shift), "", "当前班次不判漏检");
    // 班后 1 小时（护栏内）收妥的迟交，冻结之后才到主系统
    let late_at = shift_times(yesterday, Shift::Early).ends_at + Duration::hours(1);
    assert!(matches!(fx.import(&pg_submission(&fx, &device, "uuid-t74-late-0001", yesterday, Shift::Early, late_at, &[])), Outcome::Imported(..)));
    assert_eq!(verdict(&fx, device.id, yesterday, Shift::Early), "overturned", "冻结记录改判留痕，不删");
    assert_eq!(shift_state(&fx, &device, yesterday, Shift::Early, &now), ShiftState::Late);
}

/// 第 9 条：按设备的应检班次判——不在应检班次里的班不判漏检。
#[test]
fn 应检班次之外的班不判漏检() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-04"), BACKDATE_DAYS); // 样例名单：仅早班
    let now = factory_now();
    let yesterday = now.date_naive() - Duration::days(1);
    assert_eq!(shift_state(&fx, &device, yesterday, Shift::Night, &now), ShiftState::NotRequired);
    assert_eq!(shift_state(&fx, &device, yesterday, Shift::Early, &now), ShiftState::Missing);
}

/// 第 8 条①：设备封存期间自动免检；但设状态之前就已出结论（已过冻结时点）的班次按当时已知的状态判，
/// 事后补设的封存不追溯改写。
#[test]
fn 设备封存期间自动免检_已出结论的班次不追溯() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), BACKDATE_DAYS);
    let now = factory_now();
    let today = now.date_naive();
    // 封存区间从 3 天前起（事后补设）、长期
    set_exemption(&fx, device.id, "封存", today - Duration::days(3), None);
    let tomorrow = today + Duration::days(1);
    assert_eq!(shift_state(&fx, &device, tomorrow, Shift::Early, &now), ShiftState::ExemptDeviceStatus, "封存期间自动免检");
    // 设状态按真实时钟留痕，所以「已出结论」的班次取前天中班：厂区零点后一段时间里昨天中班还没到冻结时点
    let concluded_day = today - Duration::days(2);
    assert_eq!(shift_state(&fx, &device, concluded_day, Shift::Mid, &now), ShiftState::Missing, "已出结论的班次不追溯");
}

/// #4 第 3 条：班次已结束才报的免检是「事后补报」，单列计数，并把已冻结的漏检改判（冻结记录留痕不删）；
/// 同一班不许重复申报；还没开始的班可提前报（来源「后台申报」），但不能报太远。
#[test]
fn 免检申报_班后补报单列计数并改判已冻结的漏检() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), BACKDATE_DAYS);
    let now = factory_now();
    let two_days_ago = now.date_naive() - Duration::days(2);
    ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结");
    assert_eq!(declare(&fx, &device, two_days_ago, Shift::Mid, "停机维修", &now), EXCEPTION_SOURCE_BACKFILL, "班次已结束 = 事后补报");
    assert_eq!(shift_state(&fx, &device, two_days_ago, Shift::Mid, &now), ShiftState::ExemptBackfilled);
    assert_eq!(verdict(&fx, device.id, two_days_ago, Shift::Mid), "overturned", "冻结记录改判留痕，不删");
    let try_declare = |on: NaiveDate, shift: Shift, reason: &str| write_tx(&mut fx.client(), "申报", |tx| ledger::pg::declare_exception(tx, &device, on, shift, reason, "测试", &now));
    assert!(try_declare(two_days_ago, Shift::Mid, "重复").is_err(), "同一班不许重复申报");
    let tomorrow = now.date_naive() + Duration::days(1);
    assert_eq!(try_declare(tomorrow, Shift::Early, "计划停机").expect("提前申报"), EXCEPTION_SOURCE_BACKEND);
    assert!(try_declare(tomorrow + Duration::days(5), Shift::Early, "太远").is_err(), "不能报太远的班");
    // 统计里事后补报与当班申报分开计数
    let tally = ledger::pg::tally_period(&mut fx.client(), vec![device.clone()], two_days_ago, two_days_ago, &now).expect("统计");
    assert_eq!((tally.overall.exempt_backfilled, tally.overall.exempt_declared), (1, 0));
}
