//! 主系统（内网）单元与流程测试：摆渡导入、判定引擎、异常事件、免检、名单导入、管理端页面与授权。
//!
//! 每个测试在临时目录里建一套独立的主系统数据（种子导入样例模板、样例设备名单与演示身份映射），互不影响。
//! 时间一律用厂区时区的显式时刻（ei_core::calendar），不依赖本机时区。
//! 与 Python 版的对照：本文件覆盖 Python tests/ 里主系统侧的核心规则断言；端到端链路由 ei-smoke 覆盖。

use crate::devices::{self, Device};
use crate::ferry_import::{Outcome, import_record_savepoint};
use crate::ledger::{self, EXCEPTION_SOURCE_BACKEND, EXCEPTION_SOURCE_BACKFILL, ShiftLedger, ShiftState};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::{MainConfig, device_import, events, store, templates_store};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::Duration;
use ei_core::calendar::{FactoryTime, Shift, factory_now, moment_text, shift_times};
use ei_core::contract::{Record, ResultEntry, SubmissionRecord};
use rusqlite::Connection;
use std::path::PathBuf;
use tower::ServiceExt;

/// 网关共享口令（测试用）。
pub(crate) const GATEWAY_SECRET: &str = "test-gateway-secret";

/// 一套临时主系统：配置、库连接、临时目录（随结构体释放而删除）。
pub(crate) struct Fixture {
    pub(crate) config: MainConfig,
    pub(crate) connection: Connection,
    pub(crate) _dir: tempfile::TempDir,
}

pub(crate) fn sample_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sample")
}

/// 建一套主系统并跑种子（样例模板 + 样例设备 8 台 + 演示身份映射）。
/// 用例的「此刻」：真实时钟与当天厂区 12:00 取晚的那个。厂区零点到早班交接后护栏结束这段，
/// 昨天的夜班乃至中班还没出结论，按真实时钟断言「昨天某班已冻结为漏检」会失败；
/// 取不早于正午，昨天三班总已出结论，也不早于夹具按真实时钟建的数据。
pub(crate) fn test_now() -> FactoryTime {
    use chrono::TimeZone;
    let real = factory_now();
    let noon = real.date_naive().and_hms_opt(12, 0, 0).expect("正午是合法时刻");
    let noon = ei_core::calendar::factory_offset().from_local_datetime(&noon).single().expect("固定偏移没有歧义");
    real.max(noon)
}

pub(crate) fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("临时目录");
    let config = MainConfig {
        data_dir: dir.path().join("main"),
        ferry_inbox: dir.path().join("bus/inbox"),
        config_outbox: dir.path().join("bus/config-outbox"),
        passphrase: "test-ferry-passphrase".into(),
        bind: "127.0.0.1:0".into(),
        gateway_secret: GATEWAY_SECRET.into(),
        collector_public_url: "http://collector.example".into(),
        logout_url: "#".into(),
    };
    crate::seed(&config, &sample_dir(), true).expect("种子");
    let connection = store::open_main(&config).expect("打开库");
    Fixture { config, connection, _dir: dir }
}

impl Fixture {
    pub(crate) fn device(&self, code: &str) -> Device {
        devices::find_active_by_code(&self.connection, code).expect("查设备").expect("样例设备存在")
    }

    /// 把设备建档时间往前推，让过去的班次也算应检（判漏检用）。返回改过之后的设备档案
    /// （判定引擎按档案里的建档时刻判断「建档前已结束的班次不算应检」，所以后续要用新取的档案）。
    pub(crate) fn backdate(&self, device: &Device, days: i64) -> Device {
        devices::backdate_created_at(&self.connection, device.id, &(factory_now() - Duration::days(days))).expect("改建档时间");
        self.device(&device.code)
    }

    /// 导入一条记录（与后台导入任务同一入口，按令牌校验）。
    pub(crate) fn import(&self, record: &Record) -> Outcome {
        let mut written = Vec::new();
        import_record_savepoint(&self.config, &self.connection, record, &mut written, true).expect("导入不出库错误")
    }

    pub(crate) fn count(&self, sql: &str) -> i64 {
        self.connection.query_row(sql, [], |row| row.get(0)).expect("计数")
    }
}

/// 造一条点检提交：abnormal_items 里列出的点检项判异常，其余正常；数值项填空。
pub(crate) fn submission(fx: &Fixture, device: &Device, uuid: &str, day: chrono::NaiveDate, shift: Shift, received_at: FactoryTime, abnormal_items: &[&str]) -> Record {
    let template_id = device.template_id.expect("样例设备绑定了样例模板");
    let version = templates_store::current_version(&fx.connection, template_id).expect("查版本").expect("有现行版本");
    let items = templates_store::current_items(&fx.connection, template_id).expect("查点检项").expect("有点检项");
    let results = items
        .iter()
        .map(|item| ResultEntry {
            item_id: item.id,
            item_name: item.name.clone(),
            status: if abnormal_items.contains(&item.name.as_str()) { "abnormal".into() } else { "normal".into() },
            value: String::new(),
            note: String::new(),
            auto_abnormal: false,
            misfiled: false,
            fault_photos: Vec::new(),
        })
        .collect();
    Record::Submission {
        submission_uuid: uuid.into(),
        data: SubmissionRecord {
            device_code: device.code.clone(),
            device_id: device.id,
            qr_token: device.qr_token.clone(),
            biz_date: day.to_string(),
            shift_key: shift.key().into(),
            version: 1,
            signer: "测试签名".into(),
            received_at: moment_text(&received_at),
            form_opened_at: moment_text(&(received_at - Duration::minutes(3))),
            edit_reason: String::new(),
            discovered_at: String::new(),
            template_id,
            template_version: version,
            trial_run: false,
            plate_photo: None,
            results,
        },
    }
}

/// 第一个打勾项的名称（判异常用）。
pub(crate) fn first_item_name(fx: &Fixture, device: &Device) -> String {
    let items = templates_store::current_items(&fx.connection, device.template_id.expect("绑定模板")).expect("查").expect("有");
    items[0].name.clone()
}

// ---------------------------------------------------------------------------------------------
// 种子与名单导入
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 种子按名称前缀把样例设备绑定到样例模板() {
    let fx = fixture();
    // 名单写「数控机床日常点检表」，模板标题带括注「（样例模板）」：前缀唯一匹配即绑定（同 Python find_template_id）
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE template_id IS NULL"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices"), 8);
    // 种子可重复执行，不重复建档、不重复发版本
    crate::seed(&fx.config, &sample_dir(), true).expect("再跑一次种子");
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices"), 8);
    assert_eq!(fx.count("SELECT COUNT(*) FROM template_versions"), 1);
}

#[test]
pub(crate) fn 名单导入班组受保护_表里班组不同也只列已忽略() {
    let fx = fixture();
    let device = fx.device("101-01");
    devices::set_team(&fx.connection, device.id, "后台改过的班组", "测试").expect("改班组");
    let bytes = std::fs::read(sample_dir().join("样例设备名单.xlsx")).expect("读样例名单");
    let parsed = device_import::parse_rows(&bytes).expect("解析");
    let rows = device_import::precheck(&fx.connection, parsed, &|_| true, factory_now().date_naive()).expect("预检");
    let row = rows.iter().find(|r| r.code == "101-01").expect("有这一行");
    assert_eq!(row.action, device_import::ACTION_UNCHANGED, "班组不同不算更新（#11 裁定①）");
    assert!(row.ignored.iter().any(|text| text.contains("班组")), "预检页注明班组已忽略：{:?}", row.ignored);
    assert_eq!(fx.device("101-01").team, "后台改过的班组", "预检不落库");
}

// ---------------------------------------------------------------------------------------------
// 摆渡导入：强幂等、作废令牌拦截
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 同一记录编号重复到达只入账一次() {
    let fx = fixture();
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let record = submission(&fx, &device, "uuid-dup-0001", day, shift, now, &[]);
    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
    assert_eq!(fx.import(&record), Outcome::Duplicate, "submission_uuid 强幂等（#8 第 3 条）");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1);
}

#[test]
pub(crate) fn 编号格式不合或设备对不上的记录只拒收这一条() {
    let fx = fixture();
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    assert!(matches!(fx.import(&submission(&fx, &device, "bad id!", day, shift, now, &[])), Outcome::Rejected(_)));
    let mut wrong = device.clone();
    wrong.code = "不存在的编号".into();
    assert!(matches!(fx.import(&submission(&fx, &wrong, "uuid-wrong-device", day, shift, now, &[])), Outcome::Rejected(_)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0);
}

#[test]
pub(crate) fn 作废之后才收妥的旧令牌提交进拦截区_放行后入账() {
    let fx = fixture();
    let device = fx.device("101-02");
    let old = device.clone();
    devices::reissue_token(&fx.connection, device.id, "标签污损", "测试").expect("作废重发");
    let now = factory_now() + Duration::seconds(5); // 作废时刻之后才收妥
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let record = submission(&fx, &old, "uuid-held-0001", day, shift, now, &[]);
    assert!(matches!(fx.import(&record), Outcome::Held(_)), "导入层拦截（#8 第 2 条）");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0, "被拦截的不入正式账");
    assert_eq!(fx.count("SELECT COUNT(*) FROM held_records WHERE state='pending'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='作废令牌拦截'"), 1, "通知设备部门与事业部设备员");
    assert_eq!(fx.import(&record), Outcome::Duplicate, "已在拦截区的再到达按重复处理");
    let held_id = fx.count("SELECT id FROM held_records");
    let mut connection = store::open_main(&fx.config).expect("连接");
    crate::ferry_import::release_held(&fx.config, &mut connection, held_id, "测试设备员", "核实为本人现场填写").expect("放行");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "放行后按原样入账");
    assert_eq!(fx.count("SELECT COUNT(*) FROM held_records WHERE state='released'"), 1);
}

#[test]
pub(crate) fn 作废之前已收妥的旧令牌提交照常入账() {
    let fx = fixture();
    let device = fx.device("101-02");
    let device = fx.backdate(&device, 1);
    let before = factory_now() - Duration::minutes(10);
    devices::reissue_token(&fx.connection, device.id, "设备转移", "测试").expect("作废重发");
    let (day, shift) = ei_core::calendar::shift_of(&before);
    assert!(matches!(fx.import(&submission(&fx, &device, "uuid-before-revoke", day, shift, before, &[])), Outcome::Imported(..)));
}

// ---------------------------------------------------------------------------------------------
// 判定引擎：漏检冻结、迟交改判、免检
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 过了迟交护栏仍未填才冻结漏检_合格迟交晚到时改判留痕() {
    let fx = fixture();
    let device = fx.device("101-01"); // 三班全检
    let device = fx.backdate(&device, 5);
    let now = factory_now();
    let yesterday = now.date_naive() - Duration::days(1);
    let frozen = ledger::freeze_missed_shifts(&fx.connection, &now).expect("冻结");
    assert!(frozen > 0);
    let verdict = |day: chrono::NaiveDate, shift: Shift| -> String {
        fx.connection
            .query_row(
                "SELECT state FROM missed_shift_verdicts WHERE device_id=? AND biz_date=? AND shift_key=?",
                rusqlite::params![device.id, day.to_string(), shift.key()],
                |row| row.get(0),
            )
            .unwrap_or_default()
    };
    assert_eq!(verdict(yesterday, Shift::Early), "missing", "昨天早班早已过迟交护栏，冻结为漏检（第 7 条）");
    // 还在窗口内/未到点的班次不冻结
    let (today_day, today_shift) = ei_core::calendar::shift_of(&now);
    assert_eq!(verdict(today_day, today_shift), "", "当前班次不判漏检");
    // 摆渡延迟：班后 1 小时（护栏内）收妥的迟交，冻结之后才到主系统 → 改判为逾期补填，冻结记录留痕不删
    let late_at = shift_times(yesterday, Shift::Early).ends_at + Duration::hours(1);
    assert!(matches!(fx.import(&submission(&fx, &device, "uuid-late-0001", yesterday, Shift::Early, late_at, &[])), Outcome::Imported(..)));
    assert_eq!(verdict(yesterday, Shift::Early), "overturned");
    let ledger = ShiftLedger::load(&fx.connection, vec![fx.device("101-01")], yesterday, yesterday).expect("台账");
    assert_eq!(ledger.state(&fx.device("101-01"), yesterday, Shift::Early, &now), ShiftState::Late);
}

#[test]
pub(crate) fn 应检班次之外的班不判漏检() {
    let fx = fixture();
    let device = fx.device("101-04"); // 样例名单：仅早班
    let device = fx.backdate(&device, 5);
    let now = factory_now();
    let yesterday = now.date_naive() - Duration::days(1);
    let ledger = ShiftLedger::load(&fx.connection, vec![device.clone()], yesterday, yesterday).expect("台账");
    assert_eq!(ledger.state(&device, yesterday, Shift::Night, &now), ShiftState::NotRequired, "第 9 条：按应检班次判");
    assert_eq!(ledger.state(&device, yesterday, Shift::Early, &now), ShiftState::Missing);
}

#[test]
pub(crate) fn 设备封存期间自动免检_已出结论的班次不追溯() {
    let fx = fixture();
    let device = fx.device("101-01");
    let device = fx.backdate(&device, 5);
    let now = factory_now();
    let first = now.date_naive() - Duration::days(3);
    devices::set_status(&fx.connection, device.id, "封存", first, None, "测试封存", "测试").expect("设状态");
    // 设状态按真实时钟留痕，所以「已出结论」的班次取前天中班：厂区零点后一段时间里昨天中班还没到冻结时点，取昨天会偶发失败
    let concluded_day = now.date_naive() - Duration::days(2);
    let tomorrow = now.date_naive() + Duration::days(1);
    let ledger = ShiftLedger::load(&fx.connection, vec![device.clone()], concluded_day, tomorrow).expect("台账");
    assert_eq!(ledger.state(&device, tomorrow, Shift::Early, &now), ShiftState::ExemptDeviceStatus, "第 8 条①：封存期间自动免检");
    // 前天中班在设状态之前就已过冻结时点（出了结论）：按当时已知的状态判，事后补设的封存不追溯改写
    assert_eq!(ledger.state(&device, concluded_day, Shift::Mid, &now), ShiftState::Missing);
}

#[test]
pub(crate) fn 免检申报_班后补报单列计数并改判已冻结的漏检() {
    let fx = fixture();
    let device = fx.device("101-01");
    let device = fx.backdate(&device, 5);
    let now = factory_now();
    let two_days_ago = now.date_naive() - Duration::days(2);
    ledger::freeze_missed_shifts(&fx.connection, &now).expect("冻结");
    let source = ledger::declare_exception(&fx.connection, &device, two_days_ago, Shift::Mid, "停机维修", "测试设备员", &now).expect("补报");
    assert_eq!(source, EXCEPTION_SOURCE_BACKFILL, "班次已结束 = 事后补报（#4 第 3 条）");
    let ledger_view = ShiftLedger::load(&fx.connection, vec![device.clone()], two_days_ago, two_days_ago).expect("台账");
    assert_eq!(ledger_view.state(&device, two_days_ago, Shift::Mid, &now), ShiftState::ExemptBackfilled);
    let state: String = fx
        .connection
        .query_row(
            "SELECT state FROM missed_shift_verdicts WHERE device_id=? AND biz_date=? AND shift_key='mid'",
            rusqlite::params![device.id, two_days_ago.to_string()],
            |row| row.get(0),
        )
        .expect("有冻结记录");
    assert_eq!(state, "overturned", "冻结记录改判留痕，不删");
    // 同一班不许重复申报；明天的班可提前报，来源是后台申报
    assert!(ledger::declare_exception(&fx.connection, &device, two_days_ago, Shift::Mid, "重复", "测试", &now).is_err());
    let tomorrow = now.date_naive() + Duration::days(1);
    let source = ledger::declare_exception(&fx.connection, &device, tomorrow, Shift::Early, "计划停机", "测试", &now).expect("提前申报");
    assert_eq!(source, EXCEPTION_SOURCE_BACKEND);
    assert!(ledger::declare_exception(&fx.connection, &device, tomorrow + Duration::days(5), Shift::Early, "太远", "测试", &now).is_err());
    // 统计里事后补报与当班申报分开计数
    let tally = ledger::tally_period(&fx.connection, vec![device], two_days_ago, two_days_ago, &now).expect("统计");
    assert_eq!(tally.overall.exempt_backfilled, 1);
    assert_eq!(tally.overall.exempt_declared, 0);
}

// ---------------------------------------------------------------------------------------------
// 异常事件生命周期（业务规格 第 4 条）
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 异常事件_出现即开_仍异常保持_恢复正常即关闭() {
    let fx = fixture();
    let device = fx.device("101-01");
    let device = fx.backdate(&device, 5);
    let item = first_item_name(&fx, &device);
    let day = factory_now().date_naive() - Duration::days(2);
    let at = |shift: Shift| shift_times(day, shift).starts_at + Duration::minutes(30);
    let open_events = || fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='open'");
    fx.import(&submission(&fx, &device, "uuid-event-early", day, Shift::Early, at(Shift::Early), &[&item]));
    assert_eq!(open_events(), 1, "出现异常即开事件");
    fx.import(&submission(&fx, &device, "uuid-event-mid", day, Shift::Mid, at(Shift::Mid), &[&item]));
    assert_eq!(open_events(), 1, "下一班仍异常：同一事件保持打开，不另开");
    fx.import(&submission(&fx, &device, "uuid-event-next", day + Duration::days(1), Shift::Early, shift_times(day + Duration::days(1), Shift::Early).starts_at + Duration::minutes(30), &[]));
    assert_eq!(open_events(), 0, "恢复正常即关闭");
    let (mode, opened, closed): (String, String, String) = fx
        .connection
        .query_row("SELECT close_mode, opened_at, closed_at FROM abnormal_events", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("事件");
    assert_eq!(mode, events::CLOSED_BY_INSPECTION);
    assert!(closed > opened, "持续时长 = 开启到关闭");
}

/// #22：随停用关闭的事件（关闭方式、关闭时刻、关闭人）。
fn retire_closed_event(fx: &Fixture, device: &Device) -> (i64, String, String, String) {
    fx.connection
        .query_row(
            "SELECT id, state, close_mode, closed_at FROM abnormal_events WHERE device_id=? AND close_mode=?",
            rusqlite::params![device.id, events::CLOSED_ON_RETIRE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("有随停用关闭的事件")
}

/// #22：导入一条异常事件、设备停用时选「随停用关闭」，返回（设备, 判异常的点检项, 异常那天, 随停用关闭的事件）。
fn device_with_event_closed_on_retire(fx: &Fixture) -> (Device, String, chrono::NaiveDate, (i64, String, String, String)) {
    let device = fx.backdate(&fx.device("101-01"), 5);
    let item = first_item_name(fx, &device);
    let day = factory_now().date_naive() - Duration::days(2);
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&submission(fx, &device, "uuid-retire-early", day, Shift::Early, received, &[&item]));
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='open'"), 1, "早班异常开了事件");
    devices::retire_device(&fx.connection, device.id, factory_now().date_naive(), "报废拆除", true, "测试设备员").expect("停用");
    let closed = retire_closed_event(fx, &device);
    assert_eq!((closed.1.as_str(), closed.2.as_str()), ("closed", events::CLOSED_ON_RETIRE), "随停用关闭");
    (device, item, day, closed)
}

#[test]
pub(crate) fn 随停用关闭的事件_停用前收妥的记录晚到导入_整链重算后仍关闭() {
    let fx = fixture();
    let (device, item, day, closed) = device_with_event_closed_on_retire(&fx);
    // 停用前（中班）已在采集端收妥、停用后才摆渡到的记录，仍报异常：since 落在事件开-关之间 → 整链重算
    let received = shift_times(day, Shift::Mid).starts_at + Duration::minutes(30);
    let outcome = fx.import(&submission(&fx, &device, "uuid-retire-late-mid", day, Shift::Mid, received, &[&item]));
    assert!(matches!(outcome, Outcome::Imported(..)), "停用前收妥的旧令牌记录照常入账：{outcome:?}");
    assert_eq!(retire_closed_event(&fx, &device), closed, "事件仍是随停用关闭，关闭时刻不变（业务规格 第 4 条）");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='open'"), 0, "不被重开");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='retracted'"), 0, "也不撤销重建");
}

#[test]
pub(crate) fn 随停用关闭的事件_后台更正触发重算_不重开() {
    let fx = fixture();
    let (device, item, day, closed) = device_with_event_closed_on_retire(&fx);
    let received = shift_times(day, Shift::Mid).starts_at + Duration::minutes(30);
    fx.import(&submission(&fx, &device, "uuid-retire-late-mid", day, Shift::Mid, received, &[&item]));
    // 后台更正早班：异常 → 正常。事件开始时刻挪到中班，但关闭仍是随停用关闭（整链重算，since=None）
    let early: i64 =
        fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-retire-early'", [], |r| r.get(0)).expect("早班记录");
    let item_id: i64 = fx
        .connection
        .query_row("SELECT item_id FROM submission_items WHERE submission_id=? AND item_name=?", rusqlite::params![early, item], |r| r.get(0))
        .expect("有这一项");
    let to_normal = std::collections::BTreeMap::from([(
        item_id,
        crate::corrections::ItemInput { status: ei_core::item_rules::Status::Normal, value: String::new(), note: String::new() },
    )]);
    let now = shift_times(day, Shift::Early).late_guard_ends_at + Duration::hours(1);
    crate::corrections::correct_record(&fx.connection, early, &to_normal, "核实早班误填", "测试设备员", &now).expect("后台更正");
    let (id, state, mode, closed_at) = retire_closed_event(&fx, &device);
    assert_eq!((id, state.as_str(), mode.as_str(), closed_at.as_str()), (closed.0, "closed", events::CLOSED_ON_RETIRE, closed.3.as_str()), "仍随停用关闭");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='open'"), 0, "后台更正重算不重开");
}

#[test]
pub(crate) fn 随停用关闭的事件_停用恢复后再报异常_另开新事件_原事件不动() {
    let fx = fixture();
    let (device, item, _, closed) = device_with_event_closed_on_retire(&fx);
    let today = factory_now().date_naive();
    devices::restore_device(&fx.connection, device.id, "误停用", today, "测试").expect("恢复");
    let restored = fx.device(&device.code);
    let received = factory_now();
    let (biz_day, shift) = ei_core::calendar::shift_of(&received);
    let outcome = fx.import(&submission(&fx, &restored, "uuid-retire-after-restore", biz_day, shift, received, &[&item]));
    assert!(matches!(outcome, Outcome::Imported(..)), "恢复后用新令牌点检入账：{outcome:?}");
    assert_eq!(retire_closed_event(&fx, &device), closed, "原事件仍随停用关闭，时长不被拉长");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={} AND state='open'", device.id)), 1, "复发另开新事件，独立计数");
}

#[test]
pub(crate) fn 持续时长文字() {
    assert_eq!(events::format_duration(45), "45 分");
    assert_eq!(events::format_duration(200), "3 小时 20 分");
    assert_eq!(events::format_duration(3 * 1440 + 125), "3 天 2 小时");
    assert_eq!(events::format_duration(-5), "0 分");
}

// ---------------------------------------------------------------------------------------------
// 管理端页面与授权
// ---------------------------------------------------------------------------------------------

#[test]
pub(crate) fn 管理员能打开全部一期页面_模板都能渲染() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let item = pg_first_item_name(&fx, &device);
    fx.import(&pg_submission(&fx, &device, "uuid-pages-0001", day, shift, now, &[&item]));
    let record_id = fx.count("SELECT id FROM submissions");
    let template_id = fx.count("SELECT MIN(id) FROM templates");
    let month = ei_core::calendar::inspection_month_of(day).file_label();
    let pages = [
        "/".to_string(),
        "/identities".into(),
        "/templates".into(),
        format!("/templates/{template_id}/versions"),
        "/devices".into(),
        "/devices?q=101".into(),
        "/devices/new".into(),
        format!("/devices/{}", device.id),
        "/teams".into(),
        "/records".into(),
        format!("/records/{record_id}"),
        "/events".into(),
        "/events?state=open".into(),
        "/events.xlsx".into(),
        "/flags".into(),
        "/flags?reviewed=1".into(),
        "/missing".into(),
        "/reports?mode=day".into(),
        "/reports?mode=week".into(),
        "/reports?mode=month".into(),
        "/matrix".into(),
        format!("/matrix?device_id={}&month={month}", device.id),
        "/report-jobs".into(),
        "/imports".into(),
        "/held".into(),
        "/queue".into(),
        "/notifications".into(),
        // #19 二期页面
        "/labels".into(),
        format!("/labels?device_id={}", device.id),
        format!("/devices/{}/retire", device.id),
        "/api-tokens".into(),
        "/backup".into(),
    ];
    for page in &pages {
        let (status, body) = pg_visit(&fx, Some("it_admin"), "GET", page, None, None);
        assert_eq!(status, StatusCode::OK, "{page} 应能打开：{}", body.chars().take(300).collect::<String>());
    }
    // 矩阵导出与标签 PDF 是后台报表任务（#43 第 5 条）：发起跳到任务页，后台做完可下载
    for (path, head) in [
        (format!("/matrix.xlsx?device_id={}&month={month}", device.id), b"PK".as_slice()),
        (format!("/labels.pdf?device_id={}&layout=a4-21&start_cell=5", device.id), b"%PDF".as_slice()),
    ] {
        let (status, data) = crate::tests_pgweb::pg_report_file(&fx, "it_admin", &path);
        assert!(status == StatusCode::OK && data.starts_with(head), "{path} 经报表任务可下载");
    }
    let (_, events_page) = pg_visit(&fx, Some("it_admin"), "GET", "/events", None, None);
    assert!(events_page.contains("101-01") && events_page.contains("进行中"), "异常事件页列出进行中的事件");
    let (_, detail) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/devices/{}", device.id), None, None);
    assert!(detail.contains(&format!("http://collector.example/f/{}", device.qr_token)), "填表链接不被转义成 &#x2f;");
}

#[test]
pub(crate) fn 管理端认证与授权() {
    let Some(fx) = pg_fixture() else { return };
    assert_eq!(pg_visit(&fx, None, "GET", "/", None, None).0, StatusCode::UNAUTHORIZED, "没有网关身份头");
    let (status, body) = pg_visit(&fx, Some("newcomer"), "GET", "/", None, None);
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body.contains("还没有开通"), "已认证但没有映射：只给无权限页");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/identities", None, None).0, StatusCode::FORBIDDEN);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/queue", None, None).0, StatusCode::FORBIDDEN);
    // 事业部隔离：重型装配的设备员看精密加工的设备一律 404（不暴露存在与否）
    let other = fx.device("101-01");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/devices/{}", other.id), None, None).0, StatusCode::NOT_FOUND);
    let (_, list) = pg_visit(&fx, Some("staff_zp"), "GET", "/devices", None, None);
    assert!(list.contains("201-01") && !list.contains("101-01"), "设备员只看本事业部设备");
    let (_, list) = pg_visit(&fx, Some("staff_multi"), "GET", "/devices", None, None);
    assert!(list.contains("201-01") && list.contains("101-01"), "兼管两个事业部的设备员两边都能看");
}

#[test]
pub(crate) fn 表单要过csrf校验_动作结果当场显示() {
    let Some(fx) = pg_fixture() else { return };
    let form = "name=测试班组&division=精密加工事业部&leader=&csrf_token=abcdefabcdefabcdef";
    let (status, _) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), None);
    assert_eq!(status, StatusCode::BAD_REQUEST, "没有 CSRF Cookie 的提交被拒");
    let (status, _) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("0000000000000000000"));
    assert_eq!(status, StatusCode::BAD_REQUEST, "表单口令与 Cookie 不符被拒");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("abcdefabcdefabcdef"));
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已新建班组「测试班组」"), "成功提示在动作所在页面当场呈现");
    // 设备员不能在别的事业部建班组
    let form = "name=越权班组&division=重型装配事业部&csrf_token=abcdefabcdefabcdef";
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/teams/new", Some(form), Some("abcdefabcdefabcdef"));
    assert!(body.contains("只能在本账号管辖的事业部"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM teams WHERE name='越权班组'"), 0);
}

#[test]
pub(crate) fn 设备详情页改应检班次只对生效日之后生效() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let today = factory_now().date_naive();
    let cookie = "abcdefabcdefabcdef";
    let yesterday = today - Duration::days(1);
    let form = format!("shift_plan=early&effective_date={yesterday}&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/devices/{}/shift_plan", device.id), Some(&form), Some(cookie));
    assert!(body.contains("生效日不能早于今天"), "不追溯改写已生成的统计（第 9 条）");
    let tomorrow = today + Duration::days(1);
    let form = format!("shift_plan=early&effective_date={tomorrow}&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/devices/{}/shift_plan", device.id), Some(&form), Some(cookie));
    assert!(body.contains(&format!("应检班次自 {tomorrow} 起改为 早班")), "{}", body.chars().take(200).collect::<String>());
    assert_eq!(devices::pg::shift_plan_on(&mut fx.client(), device.id, today).expect("查"), "night,early,mid", "今天仍按原计划");
    assert_eq!(devices::pg::shift_plan_on(&mut fx.client(), device.id, tomorrow).expect("查"), "early");
}

// =============================================================================================
// #19 二期：二维码令牌管理与标签、停用恢复、对外只读 API、备份与恢复
// =============================================================================================

/// 带 Bearer 令牌调一次只读 API（接 PostgreSQL 的夹具），返回（状态码, JSON）。同步函数，用法同 `api_get`
/// （同步的 PostgreSQL 客户端不能在 tokio 运行时线程里用，这里临时起一个运行时发请求，同 `tests_pgweb::pg_visit`）。
pub(crate) fn pg_api_get(fx: &PgFixture, path: &str, token: Option<&str>) -> (StatusCode, serde_json::Value) {
    let mut builder = Request::builder().method("GET").uri(format!("/api/v1{path}"));
    if let Some(token) = token {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(builder.body(Body::empty()).expect("请求")).await.expect("应答");
        let status = response.status();
        let text = crate::web::body_text(response).await;
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    })
}

/// 经路由发一个原始请求（接 PostgreSQL 的夹具），返回（状态码, 应答头, 应答体字节）。同步函数，做法同 `pg_api_get`
/// （非 GET 请求、照片链接这类不走 `/api/v1` 前缀拼接或要看应答头 / 原始字节的场合用）。
pub(crate) fn pg_api_raw(fx: &PgFixture, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let headers = response.headers().clone();
        (status, headers, axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("体").to_vec())
    })
}

/// 在 PostgreSQL 测试库里签发一个令牌（直接调业务函数）。divisions 为 None = 全厂。
pub(crate) fn pg_issue(fx: &PgFixture, sets: &[&str], divisions: Option<Vec<&str>>) -> (i64, String) {
    let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
    let divisions: Option<Vec<String>> = divisions.map(|d| d.into_iter().map(String::from).collect());
    crate::pg::write_tx(&mut fx.client(), "签发测试令牌", |tx| crate::api_tokens::pg::issue_token(tx, "测试对接系统", divisions.clone(), &sets, 30, "测试")).expect("签发")
}

/// 带 Bearer 令牌调一次只读 API，返回（状态码, JSON）。
pub(crate) async fn api_get(fx: &Fixture, path: &str, token: Option<&str>) -> (StatusCode, serde_json::Value) {
    // SQLite 版只读 API 模块（crate::api）的领域用例：网页路由已只接 PostgreSQL，这里直接调 SQLite 版处理函数
    let (path, raw_query) = path.split_once('?').unwrap_or((path, ""));
    let query = raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (key.to_string(), value.to_string())
        })
        .collect();
    let request = crate::api::ApiRequest {
        method: "GET".into(),
        path: format!("/api/v1{path}"),
        raw_query: raw_query.into(),
        query,
        authorization: token.map(|t| format!("Bearer {t}")),
        remote_addr: "127.0.0.1".into(),
    };
    let response = crate::api::handle(&fx.config, &crate::api_tokens::RateLimiter::default(), request);
    let status = response.status();
    let text = crate::web::body_text(response).await;
    (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
}

/// 签发一个令牌（直接调业务函数）。divisions 为 None = 全厂。
pub(crate) fn issue(fx: &Fixture, sets: &[&str], divisions: Option<Vec<&str>>) -> (i64, String) {
    let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
    crate::api_tokens::issue_token(&fx.connection, "测试对接系统", divisions.map(|d| d.into_iter().map(String::from).collect()), &sets, 30, "测试").expect("签发")
}

/// 带铭牌照的提交（照片是带 EXIF 的样例 JPEG）。
pub(crate) fn submission_with_plate(fx: &Fixture, device: &Device, uuid: &str, seed: u32) -> Record {
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let mut record = submission(fx, device, uuid, day, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(ei_core::contract::PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(seed, None)));
    }
    record
}

#[test]
pub(crate) fn 作废重发_原因四选一强制_旧令牌永不复用_新旧对应留痕() {
    let fx = fixture();
    let device = fx.device("101-01");
    assert!(devices::compose_reissue_reason("", "").is_err(), "不选原因不许作废");
    assert!(devices::compose_reissue_reason("随便写", "").is_err(), "原因只能四选一");
    assert!(devices::compose_reissue_reason("其他", "").is_err(), "选「其他」须写说明");
    let reason = devices::compose_reissue_reason("标签污损", "油污盖住").expect("合规原因");
    assert_eq!(reason, "标签污损：油污盖住");
    let old = device.qr_token.clone();
    let new = devices::reissue_token(&fx.connection, device.id, &reason, "测试").expect("作废重发");
    assert_ne!(new, old);
    let (revoked_at, kind, why, replaced): (Option<String>, Option<String>, Option<String>, Option<i64>) = fx
        .connection
        .query_row(
            "SELECT revoked_at, revoke_kind, revoke_reason, replaced_by_id FROM qr_token_history WHERE token_hash=?",
            [ei_core::ferry_package::qr_token_digest(&old)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("旧令牌留痕");
    assert!(revoked_at.is_some() && kind.as_deref() == Some("reissued") && why.as_deref() == Some("标签污损：油污盖住"));
    let new_id: i64 = fx
        .connection
        .query_row("SELECT id FROM qr_token_history WHERE token_hash=?", [ei_core::ferry_package::qr_token_digest(&new)], |r| r.get(0))
        .expect("新令牌留痕");
    assert_eq!(replaced, Some(new_id), "新旧对应");
    assert_eq!(fx.count("SELECT COUNT(*) FROM qr_token_history WHERE length(token_hint)!=6"), 0, "只存摘要 + 前 6 位");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='二维码令牌作废重发'"), 1);
    // 旧令牌在主系统即刻作废：作废后才收妥的旧码提交进拦截区、不入账（#6 两层生效第①层）
    let mut stale = submission(&fx, &device, "uuid-reissue-0001", factory_now().date_naive(), Shift::Early, factory_now(), &[]);
    if let Record::Submission { data, .. } = &mut stale {
        data.qr_token = old.clone();
    }
    assert!(matches!(fx.import(&stale), Outcome::Held(_)), "作废后的旧令牌提交被拦截");
}

#[test]
pub(crate) fn 停用占位令牌与停用恢复重发() {
    let fx = fixture();
    let device = fx.backdate(&fx.device("101-02"), 3);
    let today = factory_now().date_naive();
    devices::retire_device(&fx.connection, device.id, today, "设备报废拆除", true, "测试").expect("停用");
    let retired = devices::get_device(&fx.connection, device.id).expect("查").expect("档案保留");
    assert!(retired.retired_at.is_some());
    assert_ne!(retired.qr_token, device.qr_token, "令牌换成占位值");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM qr_token_history WHERE device_id={} AND revoked_at IS NULL", device.id)), 0, "现行令牌与占位令牌都已作废");
    assert_eq!(devices::status_on(&fx.connection, device.id, today).expect("查"), devices::STATUS_RETIRED);
    // 同编号可被新设备复用（#11 第 5 条）；复用后旧档案不能恢复成同编号
    let new_device = devices::NewDevice {
        code: device.code.clone(),
        name: "复用编号的新设备".into(),
        division: device.division.clone(),
        team: String::new(),
        category: String::new(),
        template_id: device.template_id,
        shift_plan: None,
        status: None,
    };
    let reuse = devices::create_device(&fx.connection, &new_device, "测试", today).expect("复用编号建档");
    let refused = devices::restore_device(&fx.connection, device.id, "误停用", today, "测试");
    assert!(refused.is_err_and(|e| e.to_string().contains("已由另一台在用设备")), "编号已被复用时拒绝恢复");
    // 新设备也停用后，旧档案可以恢复：重新发令牌、留痕、当天恢复在用
    devices::retire_device(&fx.connection, reuse, today, "建错了", false, "测试").expect("停用新设备");
    assert!(devices::restore_device(&fx.connection, device.id, "", today, "测试").is_err(), "恢复原因必填");
    let token = devices::restore_device(&fx.connection, device.id, "误停用", today, "测试").expect("恢复");
    let restored = devices::get_device(&fx.connection, device.id).expect("查").expect("在");
    assert!(restored.retired_at.is_none() && restored.qr_token == token);
    assert_eq!(devices::status_on(&fx.connection, device.id, today).expect("查"), devices::STATUS_IN_USE, "今天起恢复在用");
    assert_eq!(fx.count("SELECT COUNT(*) FROM device_restorations"), 1);
    let note: String = fx
        .connection
        .query_row("SELECT issue_note FROM qr_token_history WHERE token_hash=?", [ei_core::ferry_package::qr_token_digest(&token)], |r| r.get(0))
        .expect("新令牌留痕");
    assert_eq!(note, "停用恢复重发");
}

/// 精密加工事业部（百分号编码，放进查询串）。
pub(crate) const JJ_ENCODED: &str = "%E7%B2%BE%E5%AF%86%E5%8A%A0%E5%B7%A5%E4%BA%8B%E4%B8%9A%E9%83%A8";

#[test]
pub(crate) fn 标签打印与作废重发页面_越权404_打印留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let cookie = "abcdefabcdefabcdef";
    // 其他事业部设备员：单台补打与指定别的事业部都 404（#6 第 3 条）
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/labels.pdf?device_id={}", device.id), None, None).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/labels?division={JJ_ENCODED}"), None, None).0, StatusCode::NOT_FOUND);
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/labels", None, None);
    assert!(status == StatusCode::OK && page.contains("101-01") && !page.contains("201-01"), "设备员只列本事业部");
    let before = fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'");
    for layout in ["a4-21", "thermal-60x40"] {
        let (status, pdf) = crate::tests_pgweb::pg_report_file(&fx, "dept_lead", &format!("/labels.pdf?division={JJ_ENCODED}&layout={layout}"));
        assert_eq!(status, StatusCode::OK);
        assert!(pdf.starts_with(b"%PDF"), "版式 {layout} 生成 PDF");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='打印二维码标签'"), before + 2, "每次打印都记留痕");
    // 作废重发：不选原因被当场拦下；选了原因成功，详情页留痕表显示原因
    let path = format!("/devices/{}/reissue", device.id);
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("没有保存") && body.contains("请选择作废原因"));
    let form = format!("reason=%E6%A0%87%E7%AD%BE%E6%B1%A1%E6%8D%9F&detail=%E6%B2%B9%E6%B1%A1&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&form), Some(cookie));
    assert!(body.contains("旧二维码已作废") && body.contains("标签污损：油污"), "{}", body.chars().take(300).collect::<String>());
    assert_ne!(fx.device("101-01").qr_token, device.qr_token);
}

#[test]
pub(crate) fn 设备停用要二次确认_停用恢复仅管理员() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-03");
    let cookie = "abcdefabcdefabcdef";
    let path = format!("/devices/{}/retire", device.id);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", &path, None, None).0, StatusCode::OK, "停用确认页");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=x&confirm_code=WRONG&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("再输一遍设备编号"));
    assert!(fx.device("101-03").retired_at.is_none(), "编号没输对不停用");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&format!("reason=x&confirm_code=101-03&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("已停用（报废）"), "{}", body.chars().take(300).collect::<String>());
    let restore = format!("/devices/{}/restore", device.id);
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &restore, Some(&format!("reason=y&csrf_token={cookie}")), Some(cookie)).0, StatusCode::FORBIDDEN);
    let (_, body) = pg_visit(&fx, Some("it_admin"), "POST", &restore, Some(&format!("reason=y&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("已恢复在用") && body.contains("重新生成了二维码"));
}

#[test]
pub(crate) fn 只读api_鉴权顺序与错误码_调用全量审计() {
    let Some(fx) = pg_fixture() else { return };
    let (status, body) = pg_api_get(&fx, "/reports/daily", None);
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("token_missing")));
    assert_eq!(pg_api_get(&fx, "/meta", Some("eia_wrong")).1["error"]["code"], "token_invalid");
    let (id, token) = pg_issue(&fx, &["reports", "master"], None);
    assert!(token.starts_with("eia_") && token.len() == 4 + 43);
    let stored = fx.count(&format!("SELECT COUNT(*) FROM api_tokens WHERE token_hash='{}'", crate::api_tokens::token_digest(&token)));
    assert_eq!(stored, 1, "库里只存摘要");
    let (status, body) = pg_api_get(&fx, "/meta", Some(&token));
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"]["token"]["divisions"].is_null(), "全厂令牌");
    assert_eq!(pg_api_get(&fx, "/flags", Some(&token)).1["error"]["code"], "scope_denied", "未授权的接口集 403");
    assert_eq!(pg_api_get(&fx, "/nope", Some(&token)).0, StatusCode::NOT_FOUND);
    assert_eq!(pg_api_get(&fx, "/stats/completion?from=2026-01-01&to=2026-12-31", Some(&token)).1["error"]["code"], "span_too_large");
    assert_eq!(pg_api_get(&fx, "/devices?page_size=999", Some(&token)).1["error"]["code"], "bad_param", "page_size 超上限");
    let (status, body) = pg_api_get(&fx, "/devices?page_size=3", Some(&token));
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["page"]["total"], 8);
    assert_eq!(body["data"].as_array().map(Vec::len), Some(3), "强制分页");
    assert!(!body.to_string().contains(&fx.device("101-01").qr_token), "不对外给二维码令牌");
    let request = Request::builder().method("POST").uri("/api/v1/meta").header("Authorization", format!("Bearer {token}")).body(Body::empty()).expect("请求");
    let (status, headers, _) = pg_api_raw(&fx, request);
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "只读 API 只接受 GET");
    assert_eq!(headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
    // 过期与吊销立即生效
    fx.client().execute("UPDATE api_tokens SET expires_at='2020-01-01T00:00:00.000000+08:00' WHERE id=$1", &[&id]).expect("改过期");
    assert_eq!(pg_api_get(&fx, "/meta", Some(&token)).1["error"]["code"], "token_expired");
    fx.client().execute("UPDATE api_tokens SET expires_at='2099-01-01T00:00:00.000000+08:00' WHERE id=$1", &[&id]).expect("改回");
    crate::pg::write_tx(&mut fx.client(), "吊销测试令牌", |tx| crate::api_tokens::pg::revoke_token(tx, id, "测试", "收尾")).expect("吊销");
    assert_eq!(pg_api_get(&fx, "/meta", Some(&token)).1["error"]["code"], "token_revoked");
    // #29②（项目方 2026-12-14 裁定）：7 次已鉴权调用进 api_access_log 明细，4 次未鉴权/无效/过期/吊销调用按 IP×分钟聚合进 api_rejected_agg
    assert_eq!(fx.count("SELECT COUNT(*) FROM api_access_log"), 7, "已鉴权调用 7 次进明细表");
    assert_eq!(fx.count("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg"), 4, "未鉴权/无效/过期/吊销 4 次进拒收聚合表");
    assert_eq!(fx.count("SELECT COALESCE(SUM(hits), 0)::BIGINT FROM api_rejected_agg WHERE error_code='token_missing'"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('签发 API 令牌','吊销 API 令牌')"), 2, "签发/吊销写操作留痕");
}

/// 页面报表「合计」行的（按时, 其中提前, 逾期补填, 漏检）。
pub(crate) fn page_totals(page: &str) -> (i64, i64, i64, i64) {
    let pattern = regex::Regex::new(r#"<tr><td>合计</td><td><b>[^<]*</b></td><td>(\d+)</td><td>(\d+)</td><td class="orange">(\d+)</td><td class="red">(\d+)</td>"#).expect("正则");
    let found = pattern.captures(page).expect("页面有合计行");
    (found[1].parse().unwrap(), found[2].parse().unwrap(), found[3].parse().unwrap(), found[4].parse().unwrap())
}

pub(crate) fn api_totals(body: &serde_json::Value) -> (i64, i64, i64, i64) {
    let overall = &body["data"]["overall"];
    let get = |key: &str| overall[key].as_i64().unwrap_or(-1);
    (get("on_time"), get("early"), get("late"), get("missing"))
}

#[test]
pub(crate) fn 只读api_与页面报表同源_三方比对() {
    let Some(fx) = pg_fixture() else { return };
    // 造数：两台设备（两个事业部）往回四天建档，有按时、有漏检、有事后补报
    let now = factory_now();
    let device = fx.backdate(&fx.device("101-01"), 4);
    let other = fx.backdate(&fx.device("201-01"), 4);
    let day = now.date_naive() - Duration::days(2);
    fx.import(&pg_submission(&fx, &device, "uuid-same-source-1", day, Shift::Early, shift_times(day, Shift::Early).starts_at + Duration::minutes(10), &[]));
    fx.import(&pg_submission(&fx, &other, "uuid-same-source-2", day, Shift::Mid, shift_times(day, Shift::Mid).starts_at + Duration::minutes(5), &[]));
    crate::pg::write_tx(&mut fx.client(), "事后补报", |tx| ledger::pg::declare_exception(tx, &device, day, Shift::Mid, "停机", "测试", &now)).expect("事后补报");
    ledger::pg::freeze_missed_shifts(&mut fx.client(), &now).expect("冻结漏检");
    let (_, token) = pg_issue(&fx, &["reports"], None);
    let whole = crate::scope::Scope::whole_factory();
    for (mode, kind) in [("day", "daily"), ("week", "weekly"), ("month", "monthly")] {
        let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/reports?mode={mode}&date={day}"), None, None);
        let (status, body) = pg_api_get(&fx, &format!("/reports/{kind}?date={day}"), Some(&token));
        assert_eq!(status, StatusCode::OK);
        // 第三方：直接调判定引擎的计算
        let (first, last, _) = crate::reporting::report_period(mode, day);
        let mut client = fx.client();
        let devices = crate::reporting::pg::visible_devices(&mut client, &whole).expect("设备");
        let direct = ledger::pg::tally_period(&mut client, devices, first, last, &factory_now()).expect("计算").overall;
        assert_eq!(page_totals(&page), api_totals(&body), "{kind}：页面 = API");
        assert_eq!(api_totals(&body), (direct.on_time, direct.early, direct.late, direct.missing), "{kind}：API = 直接计算");
        assert_eq!(body["data"]["overall"]["exempt_backfilled"].as_i64(), Some(direct.exempt_backfilled));
    }
    let daily = pg_api_get(&fx, &format!("/reports/daily?date={day}"), Some(&token)).1;
    assert!(api_totals(&daily).3 > 0 && api_totals(&daily).0 > 0, "造的数里有按时也有漏检：{daily}");
    // 事业部范围的令牌：只统计范围内设备，与该事业部设备员看页面一致
    let (_, scoped) = pg_issue(&fx, &["reports"], Some(vec!["重型装配事业部"]));
    let (_, page) = pg_visit(&fx, Some("staff_zp"), "GET", &format!("/reports?mode=week&date={day}"), None, None);
    let body = pg_api_get(&fx, &format!("/reports/weekly?date={day}"), Some(&scoped)).1;
    assert_eq!(page_totals(&page), api_totals(&body), "事业部令牌 = 事业部设备员页面");
    // 任意期间完成统计 = 逐日直接计算之和
    let body = pg_api_get(&fx, &format!("/stats/completion?from={}&to={day}", day - Duration::days(1)), Some(&token)).1;
    let mut sum = 0;
    for single in [day - Duration::days(1), day] {
        let mut client = fx.client();
        let devices = crate::reporting::pg::visible_devices(&mut client, &whole).expect("设备");
        sum += ledger::pg::tally_period(&mut client, devices, single, single, &factory_now()).expect("计算").overall.missing;
    }
    assert_eq!(body["data"]["overall"]["missing"].as_i64(), Some(sum));
    assert_eq!(body["page"]["total"], 8, "by_device 分页总数 = 范围内设备数");
}

#[test]
pub(crate) fn 只读api_事业部范围_明细不给照片_签名链接只给压缩副本() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    // 带铭牌照的提交（同 `submission_with_plate`：照片是带 EXIF 的样例 JPEG）
    let mut record = pg_submission(&fx, &device, "uuid-api-photo-01", day, shift, now, &[]);
    if let Record::Submission { data, .. } = &mut record {
        data.plate_photo = Some(ei_core::contract::PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(3, None)));
    }
    assert!(matches!(fx.import(&record), Outcome::Imported(..)));
    let submission_id = fx.count("SELECT id FROM submissions");
    let (_, plain) = pg_issue(&fx, &["records"], None);
    let body = pg_api_get(&fx, &format!("/submissions?from={}&to={day}&versions=all", day - Duration::days(1)), Some(&plain)).1;
    let row = &body["data"][0];
    assert_eq!(row["photos"]["plate"], true, "{body}");
    assert!(row["photos"].get("plate_link").is_none(), "未授权照片链接：不给任何链接");
    // 其他事业部的令牌：取不到这条（404，与不存在不区分）
    let (_, scoped) = pg_issue(&fx, &["records", "master"], Some(vec!["重型装配事业部"]));
    assert_eq!(pg_api_get(&fx, &format!("/submissions/{submission_id}"), Some(&scoped)).0, StatusCode::NOT_FOUND);
    let devices = pg_api_get(&fx, "/devices?page_size=200", Some(&scoped)).1;
    assert!(devices["data"].as_array().expect("列表").iter().all(|d| d["division"] == "重型装配事业部"));
    // 带照片链接：给相对路径；照片还没压缩（照片任务未跑）→ 409，不退回原图
    let (token_id, with_photos) = pg_issue(&fx, &["records", "photo_links"], None);
    let body = pg_api_get(&fx, &format!("/submissions/{submission_id}"), Some(&with_photos)).1;
    let link = body["data"]["photos"]["plate_link"]["path"].as_str().expect("有链接").to_string();
    assert!(link.starts_with("/api/v1/photos/"));
    let open = |path: String| {
        let (status, _, bytes) = pg_api_raw(&fx, Request::builder().uri(path).body(Body::empty()).expect("请求"));
        (status, bytes)
    };
    assert_eq!(open(link.clone()).0, StatusCode::CONFLICT, "压缩副本还在生成：409");
    fx.run_worker(); // 后台一轮（含照片车道）
    let (status, bytes) = open(link.clone());
    assert_eq!(status, StatusCode::OK);
    assert!(bytes.starts_with(&[0xFF, 0xD8]), "给的是 JPEG 压缩副本");
    assert_eq!(open(link.replace("&s=", "&s=0")).0, StatusCode::FORBIDDEN, "签名被改即失效");
    crate::pg::write_tx(&mut fx.client(), "吊销测试令牌", |tx| crate::api_tokens::pg::revoke_token(tx, token_id, "测试", "收尾")).expect("吊销");
    assert_eq!(open(link).0, StatusCode::FORBIDDEN, "签发令牌吊销后链接立即失效");
}

#[test]
pub(crate) fn 通知流_按游标翻页不重不漏() {
    let Some(fx) = pg_fixture() else { return };
    for index in 0..5 {
        let detail = format!("第 {index} 条");
        crate::pg::write_tx(&mut fx.client(), "测试通知", |tx| store::pg::notify(tx, "测试通知", &detail, "", None, Some("精密加工事业部"), None)).expect("通知");
    }
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-feed-000001", day, shift, now, &[]));
    let submission_id = fx.count("SELECT id FROM submissions");
    for _ in 0..3 {
        crate::pg::write_tx(&mut fx.client(), "测试标红", |tx| store::pg::add_flag(tx, submission_id, device.id, store::FLAG_EXIF_TIME, "测试标红")).expect("标红");
    }
    let expected = fx.count("SELECT COUNT(*) FROM notifications") + fx.count("SELECT COUNT(*) FROM flags");
    let (_, token) = pg_issue(&fx, &["notifications"], None);
    let mut seen = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..30 {
        let path = match &cursor {
            Some(c) => format!("/notifications?after={c}&page_size=2&sources=notice,flag"),
            None => format!("/notifications?from={}&to={}&page_size=2&sources=notice,flag", day - Duration::days(1), day + Duration::days(1)),
        };
        let body = pg_api_get(&fx, &path, Some(&token)).1;
        let items = body["data"].as_array().expect("条目").clone();
        for item in &items {
            assert!(seen.insert(item["id"].as_str().expect("编号").to_string()), "不重：{item}");
        }
        cursor = body["page"]["next_cursor"].as_str().map(str::to_string);
        if items.is_empty() || cursor.is_none() {
            break;
        }
    }
    assert_eq!(seen.len() as i64, expected, "不漏：{seen:?}");
    // 当前告警只给全厂令牌
    let (_, scoped) = pg_issue(&fx, &["notifications"], Some(vec!["重型装配事业部"]));
    assert_eq!(pg_api_get(&fx, "/alerts/current", Some(&scoped)).1["error"]["code"], "scope_denied");
    let body = pg_api_get(&fx, "/alerts/current", Some(&token)).1;
    assert!(body["data"]["disk"]["percent"].is_number() && body["data"]["queue"]["waiting"].is_number(), "{body}");
    assert_eq!(pg_api_get(&fx, "/notifications?after=xyz", Some(&token)).1["error"]["code"], "bad_param");
}

/// 把若干记录打成 batch 包放进收件箱，跑一轮主系统后台（导入车道 + 照片车道）——与真实摆渡同一入口。
pub(crate) fn ferry_in(fx: &Fixture, records: &[Record]) {
    let records: Vec<serde_json::Value> = records.iter().map(|r| serde_json::to_value(r).expect("序列化")).collect();
    let payload = serde_json::json!({ "records": records });
    let (_, filename, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &filename, &data).expect("写收件箱");
    crate::run_worker(&fx.config, true).expect("后台一轮");
}

pub(crate) fn backup_location(fx: &Fixture) -> PathBuf {
    let ops = crate::backup::open_ops(&fx.config).expect("备份操作库");
    crate::backup::load_settings(&ops, &fx.config).expect("设置").backup_dir
}

#[test]
pub(crate) fn 备份_生成即校验_增量不重复复制_完整校验查出损坏_过期清理保留最新() {
    let fx = fixture();
    let device = fx.device("101-01");
    ferry_in(&fx, &[submission_with_plate(&fx, &device, "uuid-backup-00001", 5)]);
    let first = crate::backup::create_backup(&fx.config, crate::backup::TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(first.ok, "{}", first.summary);
    let location = backup_location(&fx);
    let directory = crate::backup::snapshot_dir(&location, &first.backup_id);
    assert!(directory.join("main.db").is_file() && directory.join("fingerprints.db").is_file(), "主库与指纹库同等优先级都在");
    let entries = crate::backup::read_tree_entries(&directory).expect("文件清单");
    assert_eq!(entries.len(), 2, "原图 + 压缩副本：{entries:?}");
    // 第二次备份照片不再复制（按内容去重的增量同步）
    let second = crate::backup::create_backup(&fx.config, crate::backup::TRIGGER_MANUAL, "测试", true, &[]).expect("再备份");
    let ops = crate::backup::open_ops(&fx.config).expect("备份操作库");
    let new_bytes: i64 = ops.query_row("SELECT new_bytes FROM backup_runs WHERE id=?", [&second.backup_id], |r| r.get(0)).expect("增量");
    let snapshot_dir = crate::backup::snapshot_dir(&location, &second.backup_id);
    // 快照本身 = 备份点目录里除 manifest.json（说明文件不计入数据量）以外的全部文件
    let snapshot_bytes: u64 = walk_size(&snapshot_dir) - std::fs::metadata(snapshot_dir.join("manifest.json")).expect("说明").len();
    assert_eq!(new_bytes as u64, snapshot_bytes, "本次新写入只有快照本身，照片一张没复制");
    assert!(crate::backup::verify_backup(&fx.config, &first.backup_id, true).expect("校验").is_empty());
    // 改坏一个照片对象（长度不变）：普通校验只看大小发现不了，完整校验逐个重算 SHA-256 能查出
    let object = crate::backup::object_path(&location, &entries[0].sha256);
    let mut bytes = std::fs::read(&object).expect("读对象");
    bytes[10] ^= 0xFF;
    // 内容区对象复制自只读的原图归档，也是只读的（防误改）；模拟存储损坏要先去掉只读
    let mut permissions = std::fs::metadata(&object).expect("对象").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(&object, permissions).expect("去掉只读");
    std::fs::write(&object, bytes).expect("写坏");
    assert!(crate::backup::verify_backup(&fx.config, &first.backup_id, false).expect("校验").is_empty());
    assert!(!crate::backup::verify_backup(&fx.config, &first.backup_id, true).expect("校验").is_empty(), "完整校验查出损坏");
    // 过期清理：把第一份的开始时刻改到 40 天前（保留 30 天）→ 删第一份；最新一份永不删
    ops.execute("UPDATE backup_runs SET started_epoch=started_epoch-40*86400 WHERE id=?", [&first.backup_id]).expect("改时刻");
    let settings = crate::backup::load_settings(&ops, &fx.config).expect("设置");
    let removed = crate::backup::prune_expired(&fx.config, &settings, &[]).expect("清理");
    assert_eq!(removed, vec![first.backup_id.clone()]);
    assert!(!directory.exists() && snapshot_dir.exists());
    assert!(!crate::backup::alert_status(&ops).expect("告警").alert, "没有连续失败不告警");
}

pub(crate) fn walk_size(directory: &std::path::Path) -> u64 {
    crate::backup::walk_files(directory).iter().map(|(_, path)| std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)).sum()
}

#[test]
pub(crate) fn 恢复_回到备份点_恢复前自动备份_重放归档包按条去重对账_干净环境可恢复() {
    let fx = fixture();
    let device = fx.device("101-01");
    let now = factory_now();
    let today = now.date_naive();
    ferry_in(&fx, &[submission(&fx, &device, "uuid-before-backup-1", today, Shift::Night, now, &[])]);
    let point = crate::backup::create_backup(&fx.config, crate::backup::TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(point.ok, "{}", point.summary);
    std::thread::sleep(std::time::Duration::from_millis(1100)); // 归档时刻确实晚于备份点开始时刻
    // 备份点之后：两条经摆渡入账（一包），一台设备在主系统上直接新建（不在摆渡包里）
    let after = [
        submission(&fx, &device, "uuid-after-backup-01", today, Shift::Early, now, &[]),
        submission(&fx, &fx.device("101-02"), "uuid-after-backup-02", today, Shift::Early, now, &[]),
    ];
    ferry_in(&fx, &after);
    let new_device = devices::NewDevice {
        code: "AFTER-1".into(),
        name: "备份点之后新建".into(),
        division: "精密加工事业部".into(),
        team: String::new(),
        category: String::new(),
        template_id: None,
        shift_plan: None,
        status: None,
    };
    devices::create_device(&fx.connection, &new_device, "测试", today).expect("新建");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 3);
    let outcome = crate::restore::restore_backup(&fx.config, &point.backup_id, "测试管理员", None).expect("恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    assert!(outcome.safety_backup_id.is_some(), "恢复前自动备份了当前状态");
    assert_eq!(outcome.expected, 2, "对账基准：备份点之后入账 2 条");
    assert_eq!(outcome.replay.imported, 2, "重放新导入 2 条：{}", outcome.summary);
    assert!(outcome.missing.is_empty(), "全部补回：{:?}", outcome.missing);
    let connection = store::open_main(&fx.config).expect("库");
    let count = |sql: &str| -> i64 { connection.query_row(sql, [], |r| r.get(0)).expect("计数") };
    assert_eq!(count("SELECT COUNT(*) FROM submissions"), 3, "备份点 1 条 + 重放补回 2 条");
    assert_eq!(count("SELECT COUNT(*) FROM devices WHERE code='AFTER-1'"), 0, "主系统上直接做的改动回到备份点状态");
    assert_eq!(count("SELECT COUNT(*) FROM audit_log WHERE action='恢复数据'"), 1, "主库审计");
    assert!(crate::restore::maintenance_message(&fx.config).is_none(), "恢复完解除维护标记");
    let ops = crate::backup::open_ops(&fx.config).expect("备份操作库");
    let (state, missing): (String, i64) = ops.query_row("SELECT state, replay_missing FROM restore_log", [], |r| Ok((r.get(0)?, r.get(1)?))).expect("留痕");
    assert_eq!((state.as_str(), missing), ("ok", 0), "恢复留痕（独立于主库）");
    // 再重放一次全部归档包：按 submission_uuid 逐条去重，只记重复、不重复入账
    let again = crate::restore::replay_archived_packages(&fx.config, 0.0).expect("重放");
    assert_eq!((again.imported, again.duplicate), (0, 3));
    assert_eq!(count("SELECT COUNT(*) FROM submissions"), 3);
    // 干净环境：只拿备份目录，同一流程恢复到同一备份点
    let location = backup_location(&fx);
    let clean_dir = tempfile::tempdir().expect("临时目录");
    let clean = MainConfig {
        data_dir: clean_dir.path().join("main"),
        ferry_inbox: clean_dir.path().join("inbox"),
        config_outbox: clean_dir.path().join("outbox"),
        ..fx.config.clone()
    };
    crate::backup::sync_catalog(&clean, Some(&location)).expect("挂上已有备份");
    let outcome = crate::restore::restore_backup(&clean, &point.backup_id, "命令行", None).expect("干净环境恢复");
    assert!(outcome.ok && outcome.safety_backup_id.is_none(), "{}", outcome.summary);
    let restored = store::open_main(&clean).expect("库");
    let submissions: i64 = restored.query_row("SELECT COUNT(*) FROM submissions", [], |r| r.get(0)).expect("计数");
    assert_eq!(submissions, 1, "与备份点一致");
}

#[test]
pub(crate) fn 备份页仅管理员_请求排队防连点_恢复二次确认_恢复期间暂停页面() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/backup", None, None).0, StatusCode::FORBIDDEN, "设备部门看不到");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/backup", None, None).0, StatusCode::FORBIDDEN);
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(status == StatusCode::OK && page.contains("备份服务从未运行过"), "明示备份服务状态");
    let run = Some(format!("csrf_token={cookie}"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/run", run.as_deref(), Some(cookie));
    assert!(page.contains("已提交「立即备份」"));
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/run", run.as_deref(), Some(cookie));
    assert!(page.contains("不用重复点"));
    fx.run_backup_worker();
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(page.contains("备份服务运行中") && page.contains("已完成") && page.contains("生成后自动校验通过"), "{}", page.split("<body").nth(1).unwrap_or("").chars().take(3000).collect::<String>());
    let ops = crate::backup::open_ops(&fx.config).expect("备份操作库");
    let backup_id: String = ops.query_row("SELECT id FROM backup_runs WHERE state='ok'", [], |r| r.get(0)).expect("备份点");
    // 设置：时间改完即生效；不合格式当场拦下
    let bad = format!("enabled=1&frequency=daily&weekday=0&time=25:99&retention_days=30&archive_retention_days=14&backup_dir=&csrf_token={cookie}");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/settings", Some(&bad), Some(cookie));
    assert!(page.contains("没有保存") && page.contains("时:分"));
    let good = format!("enabled=1&frequency=weekly&weekday=2&time=03:30&retention_days=20&archive_retention_days=7&backup_dir=&csrf_token={cookie}");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "POST", "/backup/settings", Some(&good), Some(cookie));
    assert!(page.contains("已保存，立即生效") && page.contains("每周 周三 03:30"), "{}", page.chars().take(400).collect::<String>());
    // 恢复：不勾选/编号不对被拦下；对了才登记
    let path = format!("/backup/{backup_id}/restore");
    assert!(pg_visit(&fx, Some("it_admin"), "GET", &path, None, None).1.contains("恢复前系统先把"));
    let wrong = format!("understood=1&confirm_id=wrong&csrf_token={cookie}");
    assert!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&wrong), Some(cookie)).1.contains("没有恢复"));
    let right = format!("understood=1&confirm_id={backup_id}&csrf_token={cookie}");
    assert!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&right), Some(cookie)).1.contains("已提交「恢复」"));
    // 恢复期间（维护标记在）：其他页面暂停，备份页照常可看进度
    crate::restore::set_maintenance_flag(&fx.config, "正在恢复（测试）").expect("立标记");
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/", None, None).0, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None).0, StatusCode::OK);
    crate::restore::clear_maintenance_flag(&fx.config);
    fx.run_backup_worker();
    let (state, safety): (String, Option<String>) = ops.query_row("SELECT state, safety_backup_id FROM restore_log", [], |r| Ok((r.get(0)?, r.get(1)?))).expect("留痕");
    assert!(state == "ok" && safety.is_some(), "恢复成功且恢复前自动备份");
}

/// #25 问题①：恢复在主库写回之后失败（需人工处置）时维护态保持，管理员在备份页写明处置情况才解除。
#[test]
pub(crate) fn 恢复需人工处置时维护态保持_管理员写明处置后解除() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    let ops = crate::backup::open_ops(&fx.config).expect("运维库");
    ops.execute(
        "INSERT INTO restore_log(backup_id, requested_by, started_at, state, db_written, detail) VALUES ('20261213-020000-scheduled','管理员','t','attention',1,'重放失败')",
        [],
    )
    .expect("留痕");
    crate::restore::pg::sync_maintenance_flag(&fx.config, &ops).expect("维护标记");
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "维护态下其他页面暂停"
    );
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", "/backup", None, None);
    assert!(
        page.contains("需人工处置") && page.contains("处置完，解除维护"),
        "备份页给出解除入口"
    );
    let empty = format!("csrf_token={cookie}&note=");
    let (_, page) = pg_visit(
        &fx,
        Some("it_admin"),
        "POST",
        "/backup/restores/1/release",
        Some(&empty),
        Some(cookie),
    );
    assert!(page.contains("没有解除"), "处置说明必填");
    assert!(crate::restore::maintenance_message(&fx.config).is_some());
    let form = format!("csrf_token={cookie}&note=%E5%B7%B2%E9%87%8D%E6%96%B0%E6%81%A2%E5%A4%8D");
    let (_, page) = pg_visit(
        &fx,
        Some("it_admin"),
        "POST",
        "/backup/restores/1/release",
        Some(&form),
        Some(cookie),
    );
    assert!(
        page.contains("服务已恢复") && page.contains("已重新恢复"),
        "{}",
        page.chars().take(800).collect::<String>()
    );
    assert!(crate::restore::maintenance_message(&fx.config).is_none());
    let (status, _) = pg_visit(&fx, Some("it_admin"), "GET", "/", None, None);
    assert_eq!(status, StatusCode::OK);
}
