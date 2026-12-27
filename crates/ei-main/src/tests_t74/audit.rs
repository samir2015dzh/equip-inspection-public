//! 工单 #74①：后台更正与「有疑问」（业务规格 #11 第 1、2 条，#20 二期）。
//!
//! 现行版原先只有「与旧版逐项一致」的对拍和页面用例；这里直接断言：更正的时间窗口、封账后拒绝、版本链与留痕、
//! 事件链重算、按原记录固化的阈值重判，以及疑问说明必填、只跟进一次。

use super::{day, moment};
use crate::corrections::{CorrectionRefused, ItemInput, KIND_BACKEND_CORRECTION, TIMING_CORRECTION, pg};
use crate::devices::Device;
use crate::pg::write_tx;
use crate::templates_store;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, shift_times};
use ei_core::item_rules::{FillKind, NormalRange, Status};
use std::collections::BTreeMap;

/// 显式业务日：点检月 2026-11-21 ~ 2026-12-20 之内，封账时刻 2026-12-21 06:00。
pub(crate) fn business_day() -> NaiveDate {
    day("2026-12-01")
}

/// 导入一条早班记录（`abnormal` 列出的项判异常），返回记录编号。
pub(crate) fn import_early(fx: &PgFixture, device: &Device, uuid: &str, on: NaiveDate, abnormal: &[&str]) -> i64 {
    let received = shift_times(on, Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&pg_submission(fx, device, uuid, on, Shift::Early, received, abnormal));
    fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("已入账").get(0)
}

/// 本班迟交护栏过后一小时：记录已锁定、可以后台更正的时刻。
pub(crate) fn after_guard(on: NaiveDate) -> FactoryTime {
    shift_times(on, Shift::Early).late_guard_ends_at + Duration::hours(1)
}

/// 把某项改成指定结论（其余项保持原值）。
pub(crate) fn change(fx: &PgFixture, submission_id: i64, item_name: &str, status: Status, value: &str) -> BTreeMap<i64, ItemInput> {
    let row = fx
        .client()
        .query_one("SELECT item_id, note FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&submission_id, &item_name])
        .expect("有这一项");
    BTreeMap::from([(row.get(0), ItemInput { status, value: value.into(), note: row.get(1) })])
}

fn correct(fx: &PgFixture, base: i64, values: &BTreeMap<i64, ItemInput>, reason: &str, actor: &str, at: &FactoryTime) -> anyhow::Result<i64> {
    write_tx(&mut fx.client(), "后台更正", |tx| pg::correct_record(tx, base, values, reason, actor, at))
}

/// 取出业务拒绝的那句话；系统错误让用例失败。
fn refusal(result: anyhow::Result<i64>) -> String {
    result.expect_err("应被拒绝").downcast::<CorrectionRefused>().expect("业务拒绝而非系统错误").0
}

/// #11 第 2 条①⑥：本班（含迟交护栏）内后台不插手；点检月封账后拒绝并指向期后修订单；原因必填、没改动不生成版本。
/// 更正生成新版本（来源「后台更正」、不参与时效），旧版留在版本链上，留痕记原值新值，事件链按最后一次更正重算，
/// 异常改回正常要重置复核；只能以当前版为底。
#[test]
fn 后台更正_窗口与封账拒绝_生成新版本留痕_事件链重算() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    let on = business_day();
    let original = import_early(&fx, &device, "uuid-t74-correct-0001", on, &[&item]);
    let open_events = || fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={} AND state!='retracted'", device.id));
    assert_eq!(open_events(), 1, "原记录异常开了事件");
    let to_normal = change(&fx, original, &item, Status::Normal, "");

    let in_shift = shift_times(on, Shift::Early).ends_at;
    let text = refusal(correct(&fx, original, &to_normal, "核实误填", "设备员", &in_shift));
    assert!(text.contains("迟交护栏") && text.contains("之后才能后台更正"), "{text}");
    let sealed = moment("2026-12-21T07:00:00+08:00");
    let text = refusal(correct(&fx, original, &to_normal, "核实误填", "设备员", &sealed));
    assert!(text.contains("封账") && text.contains("期后修订单"), "{text}");
    let now = after_guard(on);
    assert!(refusal(correct(&fx, original, &to_normal, "  ", "设备员", &now)).contains("请填写更正原因"));
    assert!(refusal(correct(&fx, original, &BTreeMap::new(), "没改", "设备员", &now)).contains("没有任何改动"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "拒绝时什么都没写");

    // 异常 → 正常：生成第 2 版
    let corrected = correct(&fx, original, &to_normal, "经班组长核实为误填", "设备员甲", &now).expect("更正成功");
    let row = fx.client().query_one("SELECT version, record_state, source, timing, signer FROM submissions WHERE id=$1", &[&corrected]).expect("新版本");
    let (version, state, source, timing, signer): (i64, String, String, String, String) = (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4));
    assert_eq!((version, state.as_str(), source.as_str(), timing.as_str()), (2, "current", KIND_BACKEND_CORRECTION, TIMING_CORRECTION));
    assert_eq!(signer, "测试签名", "电子签名沿用操作者的，更正人记在留痕表");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE id={original} AND record_state='superseded'")), 1, "旧版本保留（版本链）");
    let row = fx
        .client()
        .query_one("SELECT previous_submission_id, corrector, reason, changes FROM record_corrections WHERE submission_id=$1", &[&corrected])
        .expect("更正留痕");
    let (previous, corrector, reason, changes): (i64, String, String, String) = (row.get(0), row.get(1), row.get(2), row.get(3));
    assert_eq!((previous, corrector.as_str(), reason.as_str()), (original, "设备员甲", "经班组长核实为误填"));
    assert!(changes.contains(&format!("{item}：异常 → 正常")), "原值/新值留痕：{changes}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='后台更正'"), 1);
    assert_eq!(open_events(), 0, "以最后一次更正为准：原异常观察作废，事件重算撤销");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE submission_id={corrected} AND kind='异常改回正常'")), 1, "异常改回正常重置复核");
    // 本班时效仍以操作者第 1 份提交为准：更正不改变按时结论
    let ledger = crate::ledger::pg::load(&mut fx.client(), vec![device.clone()], on, on).expect("判定");
    let record = ledger.record(device.id, on, Shift::Early).expect("有记录");
    assert_eq!(record.version_count, 2, "矩阵该格带「被修改过」标记（多个版本）");
    assert_eq!(record.current_submission_id, Some(corrected));
    assert_eq!(record.first_timing.map(|t| t.key()), Some("ontime"), "更正版本不参与时效判定");

    // 旧版本不能作底；正常 → 异常再更正：事件重新打开
    assert!(refusal(correct(&fx, original, &to_normal, "再改", "设备员", &now)).contains("只能以当前版为底"));
    let to_abnormal = change(&fx, corrected, &item, Status::Abnormal, "");
    correct(&fx, corrected, &to_abnormal, "复查确有异常", "设备员乙", &now).expect("再次更正");
    assert_eq!(open_events(), 1, "正常 → 异常：事件链重算后重新开事件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_corrections"), 2);
}

/// #11 第 2 条：后台更正按记录入账时固化的模板阈值重判，不按现行模板——
/// 记录固化之后模板放宽了范围，更正人仍不能把超出原阈值的数值记成正常；数值项填的不是数字当场拒绝。
#[test]
fn 后台更正按原记录固化的阈值重判_不按现行模板() {
    const PRESSURE_ITEM: &str = "液压系统压力（测试）";
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.device("101-01");
    let template_id = device.template_id.expect("绑定模板");
    let name: String = client.query_one("SELECT name FROM templates WHERE id=$1", &[&template_id]).expect("模板名").get(0);
    let numeric = |low: f64, high: f64| templates_store::ItemDef {
        id: 0,
        seq: 99,
        part: "液压".into(),
        name: PRESSURE_ITEM.into(),
        standard: "压力稳定".into(),
        method: "看表".into(),
        fill_kind: FillKind::Numeric,
        range: Some(NormalRange { low: Some(low), high: Some(high), low_inclusive: true, high_inclusive: true, unit: "MPa".into() }),
        required: false,
        safety_critical: false,
        range_source: format!("{low}–{high} MPa"),
    };
    let mut items = templates_store::pg::current_items(&mut client, template_id).expect("查").expect("有");
    items.push(numeric(0.4, 0.6));
    let frozen = write_tx(&mut client, "发布", |tx| templates_store::pg::publish_version(tx, &name, items.clone(), "测试", "测试", false)).expect("发布").version;
    let on = business_day();
    let record = import_early(&fx, &device, "uuid-t74-threshold-0001", on, &[]);
    // 记录固化之后模板放宽了范围：更正仍按记录固化的 0.4–0.6 判
    items.pop();
    items.push(numeric(0.0, 10.0));
    write_tx(&mut client, "改版", |tx| templates_store::pg::publish_version(tx, &name, items.clone(), "测试", "测试", false)).expect("改版");
    let now = after_guard(on);
    let text = refusal(correct(&fx, record, &change(&fx, record, PRESSURE_ITEM, Status::Normal, "很高"), "补数", "设备员", &now));
    assert!(text.contains("实测值请填数字"), "{text}");
    let within_new_range_only = "5";
    let corrected = correct(&fx, record, &change(&fx, record, PRESSURE_ITEM, Status::Normal, within_new_range_only), "补录实测值", "设备员", &now).expect("更正");
    let row = client
        .query_one("SELECT status, judge_basis FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&corrected, &PRESSURE_ITEM])
        .expect("逐项");
    let (status, basis): (String, String) = (row.get(0), row.get(1));
    assert_eq!(status, "abnormal", "超出固化阈值自动判异常，更正人不能把超限数值记成正常");
    assert!(basis.contains("超出正常范围") && basis.contains(&format!("按原记录固化的模板 v{frozen} 判定")), "{basis}");
}

/// #11 第 1 条、#20 二期：「有疑问」说明必填、跟进结论必填、只能跟进一次，标记与跟进各留一条痕；
/// 疑问本身不能改、不能删，跟进结论补写之后不能再改（库层护栏）。
#[test]
fn 有疑问_标记与跟进_留痕_说明必填_只跟进一次() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = fx.device("101-01");
    let record = import_early(&fx, &device, "uuid-t74-query-0001", business_day(), &[]);
    let head = pg::submission_head(&mut client, record).expect("查").expect("有");
    let refused = write_tx(&mut client, "标记", |tx| pg::raise_query(tx, &head, " ", "设备员")).expect_err("空说明");
    assert!(format!("{refused:#}").contains("请写一句疑问内容"), "{refused:#}");
    let query_id = write_tx(&mut client, "标记", |tx| pg::raise_query(tx, &head, "油压与上一班差异大", "设备员")).expect("标记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='标记有疑问'"), 1);
    client.execute("UPDATE record_queries SET note='改过' WHERE id=$1", &[&query_id]).expect_err("疑问内容不能改");
    let empty = write_tx(&mut client, "跟进", |tx| pg::resolve_query(tx, query_id, "", "设备员")).expect_err("空结论");
    assert!(format!("{empty:#}").contains("请写一句跟进结论"), "{empty:#}");
    write_tx(&mut client, "跟进", |tx| pg::resolve_query(tx, query_id, "班组长已核实", "设备员")).expect("跟进");
    let again = write_tx(&mut client, "跟进", |tx| pg::resolve_query(tx, query_id, "再跟进", "设备员")).expect_err("重复");
    assert!(format!("{again:#}").contains("已经跟进过"), "{again:#}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='疑问已跟进'"), 1);
    client.execute("UPDATE record_queries SET resolution='改结论' WHERE id=$1", &[&query_id]).expect_err("跟进结论只许补写一次");
    client.execute("DELETE FROM record_queries", &[]).expect_err("疑问不能删");
    let resolution: String = client.query_one("SELECT resolution FROM record_queries WHERE id=$1", &[&query_id]).expect("查").get(0);
    assert_eq!(resolution, "班组长已核实");
}
