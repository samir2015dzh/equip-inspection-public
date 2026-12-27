//! 工单 #74①：异常事件的开与关、随设备停用关闭的事件（#22）、二维码令牌作废重发与停用恢复（业务规格 第 4 条，#6，#11 第 5 条）。
//!
//! 现行版原先主要靠「与旧版一致」的对拍和页面用例；这里直接写死期望值。

use crate::devices::{self, Device};
use crate::events;
use crate::ferry_import::Outcome;
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{Shift, factory_now, shift_of, shift_times};
use ei_core::contract::Record;
use ei_core::ferry_package::qr_token_digest;

/// 判漏检、开事件要把设备建档时间往前推的天数。
const BACKDATE_DAYS: i64 = 5;
/// 令牌留痕里只存摘要与明文前几位（供人工辨认）。
const TOKEN_HINT_LENGTH: i64 = 6;

/// 某班上班后半小时（班内正常填报的时刻）。
fn in_shift(on: NaiveDate, shift: Shift) -> ei_core::calendar::FactoryTime {
    shift_times(on, shift).starts_at + Duration::minutes(30)
}

fn open_events(fx: &PgFixture) -> i64 {
    fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='open'")
}

/// 在设备锁下对设备档案做一件事（停用、恢复、作废重发都要先锁设备）。
fn with_device_lock<T>(fx: &PgFixture, device_id: i64, work: impl Fn(&mut postgres::Transaction<'_>) -> anyhow::Result<T>) -> anyhow::Result<T> {
    write_tx(&mut fx.client(), "设备档案操作", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        work(tx)
    })
}

fn retire(fx: &PgFixture, device_id: i64, reason: &str, close_events: bool) {
    let today = factory_now().date_naive();
    with_device_lock(fx, device_id, |tx| devices::pg::retire_device(tx, device_id, today, reason, close_events, "测试设备员")).expect("停用");
}

fn restore(fx: &PgFixture, device_id: i64, reason: &str) -> anyhow::Result<String> {
    let today = factory_now().date_naive();
    with_device_lock(fx, device_id, |tx| devices::pg::restore_device(tx, device_id, reason, today, "测试"))
}

/// 随停用关闭的那条事件：（编号, 状态, 关闭方式, 关闭时刻）。
fn retire_closed_event(fx: &PgFixture, device: &Device) -> (i64, String, String, String) {
    let row = fx
        .client()
        .query_one("SELECT id, state, close_mode, closed_at FROM abnormal_events WHERE device_id=$1 AND close_mode=$2", &[&device.id, &events::CLOSED_ON_RETIRE])
        .expect("有随停用关闭的事件");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

/// 造场景：前天早班报异常开了事件，今天停用设备时选「随停用关闭」。返回（设备, 判异常的点检项, 异常那天, 随停用关闭的事件）。
fn device_with_event_closed_on_retire(fx: &PgFixture) -> (Device, String, NaiveDate, (i64, String, String, String)) {
    let device = fx.backdate(&fx.device("101-01"), BACKDATE_DAYS);
    let item = pg_first_item_name(fx, &device);
    let on = factory_now().date_naive() - Duration::days(2);
    fx.import(&pg_submission(fx, &device, "uuid-t74-retire-early", on, Shift::Early, in_shift(on, Shift::Early), &[&item]));
    assert_eq!(open_events(fx), 1, "早班异常开了事件");
    retire(fx, device.id, "报废拆除", true);
    let closed = retire_closed_event(fx, &device);
    assert_eq!((closed.1.as_str(), closed.2.as_str()), ("closed", events::CLOSED_ON_RETIRE), "随停用关闭");
    (device, item, on, closed)
}

/// 第 4 条：某项出现异常即开事件；下一班仍异常，同一事件保持打开、不另开；之后恢复正常即关闭，关闭方式记「点检恢复正常」。
#[test]
fn 异常事件_出现即开_仍异常保持_恢复正常即关闭() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.backdate(&fx.device("101-01"), BACKDATE_DAYS);
    let item = pg_first_item_name(&fx, &device);
    let on = factory_now().date_naive() - Duration::days(2);
    let next_day = on + Duration::days(1);
    fx.import(&pg_submission(&fx, &device, "uuid-t74-event-early", on, Shift::Early, in_shift(on, Shift::Early), &[&item]));
    assert_eq!(open_events(&fx), 1, "出现异常即开事件");
    fx.import(&pg_submission(&fx, &device, "uuid-t74-event-mid", on, Shift::Mid, in_shift(on, Shift::Mid), &[&item]));
    assert_eq!(open_events(&fx), 1, "下一班仍异常：同一事件保持打开，不另开");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events"), 1);
    fx.import(&pg_submission(&fx, &device, "uuid-t74-event-next", next_day, Shift::Early, in_shift(next_day, Shift::Early), &[]));
    assert_eq!(open_events(&fx), 0, "恢复正常即关闭");
    let row = fx.client().query_one("SELECT close_mode, opened_at, closed_at FROM abnormal_events", &[]).expect("事件");
    let (mode, opened, closed): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!(mode, events::CLOSED_BY_INSPECTION);
    assert!(closed > opened, "持续时长 = 开启到关闭");
}

/// #22：随停用关闭的事件，停用前已在采集端收妥、停用后才摆渡到的记录（仍报异常）导入后整链重算，
/// 事件仍是随停用关闭、关闭时刻不变，不被重开、也不撤销重建。
#[test]
fn 随停用关闭的事件_停用前收妥的记录晚到导入_整链重算后仍关闭() {
    let Some(fx) = pg_fixture() else { return };
    let (device, item, on, closed) = device_with_event_closed_on_retire(&fx);
    let outcome = fx.import(&pg_submission(&fx, &device, "uuid-t74-retire-late-mid", on, Shift::Mid, in_shift(on, Shift::Mid), &[&item]));
    assert!(matches!(outcome, Outcome::Imported(..)), "停用前收妥的旧令牌记录照常入账：{outcome:?}");
    assert_eq!(retire_closed_event(&fx, &device), closed, "事件仍是随停用关闭，关闭时刻不变");
    assert_eq!(open_events(&fx), 0, "不被重开");
    assert_eq!(fx.count("SELECT COUNT(*) FROM abnormal_events WHERE state='retracted'"), 0, "也不撤销重建");
}

/// #22：随停用关闭的事件，之后后台更正触发整链重算（事件开始时刻可以挪），关闭仍是随停用关闭，不重开。
#[test]
fn 随停用关闭的事件_后台更正触发重算_不重开() {
    let Some(fx) = pg_fixture() else { return };
    let (device, item, on, closed) = device_with_event_closed_on_retire(&fx);
    fx.import(&pg_submission(&fx, &device, "uuid-t74-retire-late-mid", on, Shift::Mid, in_shift(on, Shift::Mid), &[&item]));
    // 后台更正早班：异常 → 正常
    let mut client = fx.client();
    let early: i64 = client.query_one("SELECT id FROM submissions WHERE submission_uuid='uuid-t74-retire-early'", &[]).expect("早班记录").get(0);
    let item_id: i64 = client.query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&early, &item]).expect("有这一项").get(0);
    let to_normal = std::collections::BTreeMap::from([(item_id, crate::corrections::ItemInput { status: ei_core::item_rules::Status::Normal, value: String::new(), note: String::new() })]);
    let after_guard = shift_times(on, Shift::Early).late_guard_ends_at + Duration::hours(1);
    write_tx(&mut client, "后台更正", |tx| crate::corrections::pg::correct_record(tx, early, &to_normal, "核实早班误填", "测试设备员", &after_guard)).expect("后台更正");
    let (id, state, mode, closed_at) = retire_closed_event(&fx, &device);
    assert_eq!((id, state.as_str(), mode.as_str(), closed_at.as_str()), (closed.0, "closed", events::CLOSED_ON_RETIRE, closed.3.as_str()), "仍随停用关闭");
    assert_eq!(open_events(&fx), 0, "后台更正重算不重开");
}

/// #22：设备停用恢复后同一项再报异常，另开一条新事件独立计数；原先随停用关闭的事件不动（时长不被拉长）。
#[test]
fn 随停用关闭的事件_停用恢复后再报异常_另开新事件_原事件不动() {
    let Some(fx) = pg_fixture() else { return };
    let (device, item, _, closed) = device_with_event_closed_on_retire(&fx);
    restore(&fx, device.id, "误停用").expect("恢复");
    let restored = fx.device(&device.code);
    let received = factory_now();
    let (on, shift) = shift_of(&received);
    let outcome = fx.import(&pg_submission(&fx, &restored, "uuid-t74-retire-after-restore", on, shift, received, &[&item]));
    assert!(matches!(outcome, Outcome::Imported(..)), "恢复后用新令牌点检入账：{outcome:?}");
    assert_eq!(retire_closed_event(&fx, &device), closed, "原事件仍随停用关闭，时长不被拉长");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={} AND state='open'", device.id)), 1, "复发另开新事件，独立计数");
}

/// #6：作废重发的原因四选一、选「其他」须写说明；旧令牌作废留痕并指向接替它的新令牌，留痕只存摘要与前 6 位；
/// 旧令牌在主系统即刻作废——作废后才收妥的旧码提交进拦截区。
#[test]
fn 作废重发_原因四选一强制_旧令牌永不复用_新旧对应留痕() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.device("101-01");
    assert!(devices::compose_reissue_reason("", "").is_err(), "不选原因不许作废");
    assert!(devices::compose_reissue_reason("随便写", "").is_err(), "原因只能四选一");
    assert!(devices::compose_reissue_reason("其他", "").is_err(), "选「其他」须写说明");
    let reason = devices::compose_reissue_reason("标签污损", "油污盖住").expect("合规原因");
    assert_eq!(reason, "标签污损：油污盖住");
    let old = device.qr_token.clone();
    let new = with_device_lock(&fx, device.id, |tx| devices::pg::reissue_token(tx, device.id, &reason, "测试")).expect("作废重发");
    assert_ne!(new, old);
    let row = client
        .query_one("SELECT revoked_at, revoke_kind, revoke_reason, replaced_by_id FROM qr_token_history WHERE token_hash=$1", &[&qr_token_digest(&old)])
        .expect("旧令牌留痕");
    let (revoked_at, kind, why, replaced): (Option<String>, Option<String>, Option<String>, Option<i64>) = (row.get(0), row.get(1), row.get(2), row.get(3));
    assert!(revoked_at.is_some() && kind.as_deref() == Some("reissued") && why.as_deref() == Some("标签污损：油污盖住"));
    let new_id: i64 = client.query_one("SELECT id FROM qr_token_history WHERE token_hash=$1", &[&qr_token_digest(&new)]).expect("新令牌留痕").get(0);
    assert_eq!(replaced, Some(new_id), "新旧对应");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM qr_token_history WHERE length(token_hint)!={TOKEN_HINT_LENGTH}")), 0, "只存摘要 + 前 6 位");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='二维码令牌作废重发'"), 1);
    // 作废后才收妥的旧码提交被拦截、不入账
    let mut stale = pg_submission(&fx, &device, "uuid-t74-reissue-0001", factory_now().date_naive(), Shift::Early, factory_now() + Duration::seconds(5), &[]);
    if let Record::Submission { data, .. } = &mut stale {
        data.qr_token = old.clone();
    }
    assert!(matches!(fx.import(&stale), Outcome::Held(_)), "作废后的旧令牌提交被拦截");
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 0);
}

/// #11 第 5 条：设备停用后档案保留、令牌换成占位值（现行令牌与占位令牌都记作废）；同编号可被新设备复用，
/// 编号被在用设备占着时旧档案不能恢复；恢复原因必填；恢复时重新发令牌并留痕（发放说明「停用恢复重发」），当天起恢复在用。
#[test]
fn 停用占位令牌与停用恢复重发() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.backdate(&fx.device("101-02"), 3);
    let today = factory_now().date_naive();
    retire(&fx, device.id, "设备报废拆除", true);
    let retired = devices::pg::get_device(&mut client, device.id).expect("查").expect("档案保留");
    assert!(retired.retired_at.is_some());
    assert_ne!(retired.qr_token, device.qr_token, "令牌换成占位值");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM qr_token_history WHERE device_id={} AND revoked_at IS NULL", device.id)), 0, "现行令牌与占位令牌都已作废");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM qr_token_history WHERE device_id={} AND revoke_kind='retired'", device.id)), 2, "两条都补写了「随停用作废」");
    assert_eq!(devices::pg::status_on(&mut client, device.id, today).expect("查"), devices::STATUS_RETIRED);
    // 同编号被新设备复用后，旧档案不能恢复成同编号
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
    let reuse = write_tx(&mut client, "建档", |tx| devices::pg::create_device(tx, &new_device, "测试", today)).expect("复用编号建档");
    assert!(restore(&fx, device.id, "误停用").is_err_and(|e| format!("{e:#}").contains("已由另一台在用设备")), "编号已被复用时拒绝恢复");
    // 新设备也停用后，旧档案可以恢复
    retire(&fx, reuse, "建错了", false);
    assert!(restore(&fx, device.id, "").is_err(), "恢复原因必填");
    let token = restore(&fx, device.id, "误停用").expect("恢复");
    let restored = devices::pg::get_device(&mut client, device.id).expect("查").expect("在");
    assert!(restored.retired_at.is_none() && restored.qr_token == token);
    assert_eq!(devices::pg::status_on(&mut client, device.id, today).expect("查"), devices::STATUS_IN_USE, "今天起恢复在用");
    assert_eq!(fx.count("SELECT COUNT(*) FROM device_restorations"), 1);
    let note: String = client.query_one("SELECT issue_note FROM qr_token_history WHERE token_hash=$1", &[&qr_token_digest(&token)]).expect("新令牌留痕").get(0);
    assert_eq!(note, "停用恢复重发");
}
