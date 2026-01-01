//! #20 三期「审计只追加、导出审计、后台更正与有疑问标记」测试（#11 第 1 条，业务规格 第 5 条，#4 第 2 条，#10 第 2 条）。
//!
//! 时间口径：业务函数（后台更正窗口、封账判定）一律用显式时刻驱动；经页面走的用例按「此刻」推算预期（页面用服务器时刻），
//! 不依赖本机时区。与 Python 版对照：tests/test_audit_trail.py、tests/test_corrections.py 的核心断言。

use crate::audit_trail::{APPEND_ONLY_MESSAGE, EXPORT_ABNORMAL, EXPORT_LABELS, EXPORT_MATRIX, record_export};
use crate::corrections::{self, CorrectionRefused, ItemInput, KIND_BACKEND_CORRECTION, TIMING_CORRECTION};
use crate::devices::Device;
use crate::tests::{Fixture, first_item_name, fixture, submission};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use crate::{devices, store, templates_store};
use axum::http::StatusCode;
use chrono::{Duration, NaiveDate};
use ei_core::calendar::{FactoryTime, Shift, at, factory_now, shift_of, shift_times};
use ei_core::item_rules::{FillKind, NormalRange, Status};
use std::collections::BTreeMap;

/// 测试用 CSRF 双提交口令。
const CSRF: &str = "abcdefabcdefabcdef";

/// 断言一条写语句被只追加触发器拒绝。
fn assert_rejected(fx: &Fixture, sql: &str) {
    let error = fx.connection.execute(sql, []).expect_err(sql);
    assert!(error.to_string().contains(APPEND_ONLY_MESSAGE), "{sql} 应被只追加触发器拒绝：{error}");
}

/// 显式业务日（点检月 2026-11-21 ~ 2026-12-20 之内，封账时刻 2026-12-21 06:00）。
pub(crate) fn business_day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, 1).expect("合法日期")
}

/// 导入一条早班记录（items 列出的项判异常），返回记录 id。
pub(crate) fn import_early(fx: &Fixture, device: &Device, uuid: &str, day: NaiveDate, abnormal: &[&str]) -> i64 {
    let received = shift_times(day, Shift::Early).starts_at + Duration::minutes(30);
    fx.import(&submission(fx, device, uuid, day, Shift::Early, received, abnormal));
    fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid=?", [uuid], |r| r.get(0)).expect("已入账")
}

/// 本班迟交护栏过后一小时（已锁定、可后台更正的时刻）。
pub(crate) fn after_guard(day: NaiveDate) -> FactoryTime {
    shift_times(day, Shift::Early).late_guard_ends_at + Duration::hours(1)
}

/// 把某项改成指定结论（其余项保持原值）。
pub(crate) fn change(fx: &Fixture, submission_id: i64, item_name: &str, status: Status, value: &str) -> BTreeMap<i64, ItemInput> {
    let (item_id, note): (i64, String) = fx
        .connection
        .query_row("SELECT item_id, note FROM submission_items WHERE submission_id=? AND item_name=?", rusqlite::params![submission_id, item_name], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("有这一项");
    BTreeMap::from([(item_id, ItemInput { status, value: value.into(), note })])
}

fn refusal(result: anyhow::Result<i64>) -> String {
    result.expect_err("应被拒绝").downcast::<CorrectionRefused>().expect("业务拒绝而非系统错误").0
}

#[test]
pub(crate) fn 只追加触发器拒改删_一次性补写精确放行() {
    let fx = fixture();
    store::audit(&fx.connection, "测试", "测试动作", "详情").expect("写留痕");
    record_export(&fx.connection, "测试", EXPORT_MATRIX, "全厂", 1, "台设备", Some("x.xlsx")).expect("写导出审计");
    fx.connection
        .execute("INSERT INTO api_access_log(ts, method, path, status, duration_ms) VALUES ('2026-12-01T00:00:00Z','GET','/api/v1/x',200,1)", [])
        .expect("写 API 审计");
    fx.connection
        .execute(
            "INSERT INTO device_restorations(device_id, reason, restored_by, restored_at, new_token_hint) VALUES (1,'误停用','测试','2026-12-01T08:00:00+08:00','abcdef')",
            [],
        )
        .expect("写恢复留痕");
    fx.connection
        .execute(
            "INSERT INTO record_corrections(submission_id, previous_submission_id, device_id, biz_date, shift_key, kind, corrector, reason, corrected_at, changes) \
             VALUES (2,1,1,'2026-12-01','early','后台更正','测试','原因','2026-12-01T12:00:00+08:00','甲：正常 → 异常')",
            [],
        )
        .expect("写更正留痕");
    for table in ["audit_log", "export_audit", "api_access_log", "device_restorations", "record_corrections"] {
        assert_rejected(&fx, &format!("UPDATE {table} SET id=id"));
        assert_rejected(&fx, &format!("DELETE FROM {table}"));
    }
    // 管理员也不例外：页面上没有任何修改入口，库层直接拒绝（#11 第 1 条）
    assert!(fx.count("SELECT COUNT(*) FROM audit_log") >= 1);

    // 二维码令牌留痕：作废重发、停用照常（一次性补写放行），补写之后再改、改发放信息、删除都被拒
    let device = fx.device("101-01");
    let old_token = device.qr_token.clone();
    devices::reissue_token(&fx.connection, device.id, "标签污损：测试", "测试").expect("作废重发照常");
    let old_hash = ei_core::ferry_package::qr_token_digest(&old_token);
    assert_rejected(&fx, &format!("UPDATE qr_token_history SET revoke_reason='改写原因' WHERE token_hash='{old_hash}'"));
    assert_rejected(&fx, &format!("UPDATE qr_token_history SET replaced_by_id=replaced_by_id+1 WHERE token_hash='{old_hash}'"));
    assert_rejected(&fx, "UPDATE qr_token_history SET issued_by='冒名'");
    assert_rejected(&fx, "DELETE FROM qr_token_history");
    devices::retire_device(&fx.connection, fx.device("101-02").id, business_day(), "报废拆除", true, "测试").expect("停用照常");
    assert_eq!(fx.count("SELECT COUNT(*) FROM qr_token_history WHERE revoke_kind='retired'"), 2, "现行令牌与占位令牌都补写了作废");

    // 「有疑问」：跟进结论只补写一次，疑问本身不能改、不能删
    let record_id = import_early(&fx, &device_after_reissue(&fx), "uuid-audit-trig-0001", business_day(), &[]);
    let head = corrections::submission_head(&fx.connection, record_id).expect("查").expect("有");
    let query_id = corrections::raise_query(&fx.connection, &head, "数值可疑", "设备员").expect("标记");
    assert_rejected(&fx, &format!("UPDATE record_queries SET note='改过' WHERE id={query_id}"));
    corrections::resolve_query(&fx.connection, query_id, "已核实无误", "设备员").expect("跟进");
    assert_rejected(&fx, &format!("UPDATE record_queries SET resolution='改结论' WHERE id={query_id}"));
    assert_rejected(&fx, "DELETE FROM record_queries");
}

/// 作废重发后的设备档案（令牌已换）。
fn device_after_reissue(fx: &Fixture) -> Device {
    fx.device("101-01")
}

#[test]
pub(crate) fn 矩阵_异常清单_标签打印都先记导出审计() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let month = ei_core::calendar::inspection_month_of(factory_now().date_naive()).file_label();
    let exports = [
        (format!("/matrix.xlsx?device_id={}&month={month}", device.id), EXPORT_MATRIX),
        ("/events.xlsx".to_string(), EXPORT_ABNORMAL),
        (format!("/labels.pdf?device_id={}&layout=a4-21", device.id), EXPORT_LABELS),
    ];
    for (path, kind) in exports {
        // 矩阵与标签是后台报表任务（#43 第 5 条）：审计在下载那一刻记；异常清单仍是当场导出
        let status = if kind == EXPORT_ABNORMAL {
            pg_visit(&fx, Some("it_admin"), "GET", &path, None, None).0
        } else {
            crate::tests_pgweb::pg_report_file(&fx, "it_admin", &path).0
        };
        assert_eq!(status, StatusCode::OK, "{path}");
        let row = fx
            .client()
            .query_opt("SELECT actor, filename, scope FROM export_audit WHERE kind=$1 ORDER BY id DESC LIMIT 1", &[&kind])
            .expect("查导出审计")
            .unwrap_or_else(|| panic!("{kind} 记了导出审计"));
        let (actor, filename, scope): (String, Option<String>, String) = (row.get(0), row.get(1), row.get(2));
        assert!(actor.contains("it_admin") && filename.is_some_and(|f| !f.is_empty()) && !scope.is_empty(), "{kind}：操作人、文件、范围都留痕");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit"), 3, "每次导出各记一笔");
}

#[test]
pub(crate) fn 操作留痕页只读_管理员与设备部门可看_设备员403() {
    let Some(fx) = pg_fixture() else { return };
    crate::pg::write_tx(&mut fx.client(), "造留痕", |tx| {
        crate::audit_trail::pg::record_export(tx, "导出人甲", EXPORT_MATRIX, "全厂；点检月 测试", 1, "台设备", Some("矩阵.xlsx"))?;
        crate::audit_trail::pg::record_export(tx, "导出人乙", EXPORT_LABELS, "精密加工事业部", 3, "张标签", Some("标签.pdf"))?;
        crate::store::pg::audit(tx, "操作人丙", "发布模板版本", "数控车床 v9")
    })
    .expect("写");
    let (status, page) = pg_visit(&fx, Some("it_admin"), "GET", "/audit", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("只追加") && page.contains("矩阵.xlsx") && page.contains("数控车床 v9"));
    assert!(!page.contains("method=\"post\""), "留痕页没有任何修改入口");
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/audit", None, None).0, StatusCode::OK, "设备部门可看");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/audit", None, None).0, StatusCode::FORBIDDEN, "事业部设备员无权查看");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?kind={}", urlencode(EXPORT_LABELS)), None, None);
    assert!(page.contains("标签.pdf") && !page.contains("矩阵.xlsx"), "按导出种类筛");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?actor={}", urlencode("导出人甲")), None, None);
    assert!(page.contains("矩阵.xlsx") && !page.contains("标签.pdf"), "按操作人筛");
    let (_, page) = pg_visit(&fx, Some("it_admin"), "GET", &format!("/audit?q={}", urlencode("数控车床")), None, None);
    assert!(page.contains("数控车床 v9"), "按关键字筛操作留痕");
}

/// 查询串里的中文按 UTF-8 百分号编码。
fn urlencode(text: &str) -> String {
    text.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[test]
pub(crate) fn 后台更正_窗口与封账拒绝_生成新版本留痕_事件链重算() {
    let fx = fixture();
    let device = fx.device("101-01");
    let item = first_item_name(&fx, &device);
    let day = business_day();
    let original = import_early(&fx, &device, "uuid-correct-0001", day, &[&item]);
    let open_events = |fx: &Fixture| fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={} AND state!='retracted'", device.id));
    assert_eq!(open_events(&fx), 1, "原记录异常开了事件");
    let to_normal = change(&fx, original, &item, Status::Normal, "");

    // 第①条：本班（含迟交护栏）内由操作者扫码自改，后台不插手
    let in_shift = shift_times(day, Shift::Early).ends_at;
    let text = refusal(corrections::correct_record(&fx.connection, original, &to_normal, "核实误填", "设备员", &in_shift));
    assert!(text.contains("迟交护栏") && text.contains("之后才能后台更正"), "{text}");
    // 第⑥条：点检月已封账，拒绝并提示走期后修订单
    let sealed = at(NaiveDate::from_ymd_opt(2026, 12, 21).expect("日期"), chrono::NaiveTime::from_hms_opt(7, 0, 0).expect("钟点"));
    let text = refusal(corrections::correct_record(&fx.connection, original, &to_normal, "核实误填", "设备员", &sealed));
    assert!(text.contains("封账") && text.contains("期后修订单"), "{text}");
    let now = after_guard(day);
    assert!(refusal(corrections::correct_record(&fx.connection, original, &to_normal, "  ", "设备员", &now)).contains("请填写更正原因"));
    assert!(refusal(corrections::correct_record(&fx.connection, original, &BTreeMap::new(), "没改", "设备员", &now)).contains("没有任何改动"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "拒绝时什么都没写");

    // 异常 → 正常：生成第 2 版（来源后台更正、不参与时效），旧版保留，留痕齐全，事件链重算，复核状态重置
    let corrected = corrections::correct_record(&fx.connection, original, &to_normal, "经班组长核实为误填", "设备员甲", &now).expect("更正成功");
    let (version, state, source, timing, signer): (i64, String, String, String, String) = fx
        .connection
        .query_row("SELECT version, record_state, source, timing, signer FROM submissions WHERE id=?", [corrected], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .expect("新版本");
    assert_eq!((version, state.as_str(), source.as_str(), timing.as_str()), (2, "current", KIND_BACKEND_CORRECTION, TIMING_CORRECTION));
    assert_eq!(signer, "测试签名", "电子签名沿用操作者的，更正人记在留痕表");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE id={original} AND record_state='superseded'")), 1, "旧版本保留（版本链）");
    let (previous, corrector, reason, changes): (i64, String, String, String) = fx
        .connection
        .query_row("SELECT previous_submission_id, corrector, reason, changes FROM record_corrections WHERE submission_id=?", [corrected], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .expect("更正留痕");
    assert_eq!((previous, corrector.as_str(), reason.as_str()), (original, "设备员甲", "经班组长核实为误填"));
    assert!(changes.contains(&format!("{item}：异常 → 正常")), "原值/新值留痕：{changes}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='后台更正'"), 1);
    assert_eq!(open_events(&fx), 0, "以最后一次更正为准：原异常观察作废，事件重算撤销");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE submission_id={corrected} AND kind='异常改回正常'")), 1, "异常改回正常重置复核");
    // 本班时效仍以操作者第 1 份提交为准：更正不改变按时结论
    let ledger = crate::ledger::ShiftLedger::load(&fx.connection, vec![device.clone()], day, day).expect("判定");
    let record = ledger.record(device.id, day, Shift::Early).expect("有记录");
    assert_eq!(record.version_count, 2, "矩阵该格带「被修改过」标记（多个版本）");
    assert_eq!(record.current_submission_id, Some(corrected));
    assert_eq!(record.first_timing.map(|t| t.key()), Some("ontime"), "更正版本不参与时效判定");

    // 旧版本不能作底；正常 → 异常再更正：事件重新打开
    assert!(refusal(corrections::correct_record(&fx.connection, original, &to_normal, "再改", "设备员", &now)).contains("只能以当前版为底"));
    let to_abnormal = change(&fx, corrected, &item, Status::Abnormal, "");
    corrections::correct_record(&fx.connection, corrected, &to_abnormal, "复查确有异常", "设备员乙", &now).expect("再次更正");
    assert_eq!(open_events(&fx), 1, "正常 → 异常：事件链重算后重新开事件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_corrections"), 2);
}

#[test]
pub(crate) fn 后台更正按原记录固化的阈值重判_不按现行模板() {
    let fx = fixture();
    let device = fx.device("101-01");
    let template_id = device.template_id.expect("绑定模板");
    let name: String = fx.connection.query_row("SELECT name FROM templates WHERE id=?", [template_id], |r| r.get(0)).expect("模板名");
    let numeric = |low: f64, high: f64| templates_store::ItemDef {
        id: 0,
        seq: 99,
        part: "液压".into(),
        name: "液压系统压力（测试）".into(),
        standard: "压力稳定".into(),
        method: "看表".into(),
        fill_kind: FillKind::Numeric,
        range: Some(NormalRange { low: Some(low), high: Some(high), low_inclusive: true, high_inclusive: true, unit: "MPa".into() }),
        required: false,
        safety_critical: false,
        range_source: format!("{low}–{high} MPa"),
    };
    let mut items = templates_store::current_items(&fx.connection, template_id).expect("查").expect("有");
    items.push(numeric(0.4, 0.6));
    let frozen = templates_store::publish_version(&fx.connection, &name, items.clone(), "测试", "测试", false).expect("发布").version;
    let day = business_day();
    let record = import_early(&fx, &device, "uuid-threshold-0001", day, &[]);
    // 记录固化之后模板放宽了范围：更正仍按记录固化的 0.4–0.6 判
    items.pop();
    items.push(numeric(0.0, 10.0));
    templates_store::publish_version(&fx.connection, &name, items, "测试", "测试", false).expect("改版");
    let now = after_guard(day);
    let text = refusal(corrections::correct_record(&fx.connection, record, &change(&fx, record, "液压系统压力（测试）", Status::Normal, "很高"), "补数", "设备员", &now));
    assert!(text.contains("实测值请填数字"), "{text}");
    let corrected = corrections::correct_record(&fx.connection, record, &change(&fx, record, "液压系统压力（测试）", Status::Normal, "5"), "补录实测值", "设备员", &now)
        .expect("更正");
    let (status, basis): (String, String) = fx
        .connection
        .query_row("SELECT status, judge_basis FROM submission_items WHERE submission_id=? AND item_name='液压系统压力（测试）'", [corrected], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .expect("逐项");
    assert_eq!(status, "abnormal", "超出固化阈值自动判异常，更正人不能把超限数值记成正常");
    assert!(basis.contains("超出正常范围") && basis.contains(&format!("按原记录固化的模板 v{frozen} 判定")), "{basis}");
}

#[test]
pub(crate) fn 有疑问_标记与跟进_留痕_说明必填_只跟进一次() {
    let fx = fixture();
    let device = fx.device("101-01");
    let record = import_early(&fx, &device, "uuid-query-0001", business_day(), &[]);
    let head = corrections::submission_head(&fx.connection, record).expect("查").expect("有");
    let refused = corrections::raise_query(&fx.connection, &head, " ", "设备员").expect_err("空说明");
    assert!(refused.to_string().contains("请写一句疑问内容"));
    let query_id = corrections::raise_query(&fx.connection, &head, "油压与上一班差异大", "设备员").expect("标记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='标记有疑问'"), 1);
    assert!(corrections::resolve_query(&fx.connection, query_id, "", "设备员").expect_err("空结论").to_string().contains("请写一句跟进结论"));
    corrections::resolve_query(&fx.connection, query_id, "班组长已核实", "设备员").expect("跟进");
    assert!(corrections::resolve_query(&fx.connection, query_id, "再跟进", "设备员").expect_err("重复").to_string().contains("已经跟进过"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='疑问已跟进'"), 1);
}

#[test]
pub(crate) fn 有疑问页面_权限_越权404_列表可筛() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let now = factory_now();
    let (day, shift) = shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-query-web-0001", day, shift, now, &[]));
    let record: i64 = fx.count("SELECT id FROM submissions");
    let path = format!("/records/{record}/query");
    let form = format!("note={}&csrf_token={CSRF}", urlencode("数值可疑请核实"));
    assert_eq!(pg_visit(&fx, Some("it_admin"), "POST", &path, Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN, "管理员没有「有疑问」权限");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &path, Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND, "别的事业部设备员 404");
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &path, Some(&form), Some(CSRF));
    // 先看库里落了（结果页是记录详情页，归 pages.rs）
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_queries"), 1, "疑问已登记");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("已标记「有疑问」") && body.contains("数值可疑请核实"), "动作结果当场显示");
    let (_, list) = pg_visit(&fx, Some("staff_jj"), "GET", "/records?queried=1", None, None);
    assert!(list.contains(&format!("/records/{record}")) && list.contains("有疑问"), "列表可筛有疑问");
    let query_id = fx.count("SELECT id FROM record_queries");
    let form = format!("resolution={}&csrf_token={CSRF}", urlencode("已核实"));
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/queries/{query_id}/resolve"), Some(&form), Some(CSRF));
    assert!(body.contains("疑问已跟进完毕") && body.contains("跟进结论：已核实"));
    // 同一条再跟进一次：条件更新没改到，当场提示已跟进过，不多留痕
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/queries/{query_id}/resolve"), Some(&form), Some(CSRF));
    assert!(body.contains("这条疑问已经跟进过了"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='疑问已跟进'"), 1);
    let (_, list) = pg_visit(&fx, Some("staff_jj"), "GET", "/records?queried=1", None, None);
    assert!(!list.contains(&format!("/records/{record}\"")), "跟进完毕后不再列为有疑问");
}

#[test]
pub(crate) fn 后台更正页面_本班内当场提示_跨班可更正_api带更正留痕() {
    let Some(fx) = pg_fixture() else { return };
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    let now = factory_now();
    // 本班内的记录：后台更正当场提示须在采集端扫码自改
    let (day, shift) = shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-correct-web-0001", day, shift, now, &[&item]));
    let current: i64 = fx.count("SELECT id FROM submissions");
    let form = format!("reason={}&csrf_token={CSRF}", urlencode("核实误填"));
    let (status, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{current}/correct"), Some(&form), Some(CSRF));
    assert_eq!(fx.count("SELECT COUNT(*) FROM submissions"), 1, "本班内不生成新版本");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("未更正：本班（含班后") && body.contains("内由操作者扫码自改"), "{}", body.chars().take(300).collect::<String>());
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("/records/{current}/correct"), Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND);

    // 一天前的记录：已过迟交护栏；按此刻所在点检月是否已封账推算预期（页面用服务器时刻）
    let earlier = now - Duration::days(1);
    let (old_day, old_shift) = shift_of(&earlier);
    let device2 = fx.device("101-02");
    let item2 = pg_first_item_name(&fx, &device2);
    fx.import(&pg_submission(&fx, &device2, "uuid-correct-web-0002", old_day, old_shift, earlier, &[&item2]));
    let old: i64 = fx.count("SELECT id FROM submissions WHERE submission_uuid='uuid-correct-web-0002'");
    let (_, detail) = pg_visit(&fx, Some("staff_jj"), "GET", &format!("/records/{old}"), None, None);
    assert!(detail.contains("后台更正") && detail.contains("有疑问"), "记录详情页有后台更正与有疑问两块");
    let item_id: i64 =
        fx.client().query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 AND item_name=$2", &[&old, &item2]).expect("项").get(0);
    let form = format!("status_{item_id}=normal&reason={}&csrf_token={CSRF}", urlencode("经核实为误填"));
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{old}/correct"), Some(&form), Some(CSRF));
    if crate::monthly_package::is_month_sealed(old_day, &factory_now()) {
        assert!(body.contains("未更正") && body.contains("期后修订单"), "已封账：提示走期后修订单");
        return;
    }
    assert!(body.contains("已更正：生成了新版本") && body.contains("后台更正 / 期后修订留痕") && body.contains("经核实为误填"), "成功提示与更正历史当场显示");
    let new_id: i64 = fx.count("SELECT submission_id FROM record_corrections");
    // 同一底版再提交一次（页面上点了两次）：底版已被取代，拒绝，不再生成新版本
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/records/{old}/correct"), Some(&form), Some(CSRF));
    assert!(body.contains("未更正") && body.contains("当前版"), "以旧版为底再更正被拒");
    assert_eq!(fx.count("SELECT COUNT(*) FROM record_corrections"), 1);
    let token = pg_issue(&fx, &["records"]);
    let (status, json) = pg_api_get(&fx, &format!("/submissions/{new_id}"), &token);
    assert_eq!(status, StatusCode::OK);
    let corrections = json["data"]["corrections"].as_array().cloned().unwrap_or_default();
    assert_eq!(corrections.len(), 1, "API corrections 填真实留痕：{json}");
    assert_eq!(corrections[0]["kind"], "后台更正");
    assert!(corrections[0]["changes"][0].as_str().is_some_and(|c| c.contains("异常 → 正常")));
    assert_eq!(json["data"]["timing_name"], "后台更正");
}

/// 在 PostgreSQL 测试库里签发一个全厂令牌，返回明文。
fn pg_issue(fx: &PgFixture, sets: &[&str]) -> String {
    let sets: Vec<String> = sets.iter().map(|s| s.to_string()).collect();
    crate::pg::write_tx(&mut fx.client(), "签发测试令牌", |tx| crate::api_tokens::pg::issue_token(tx, "测试对接系统", None, &sets, 30, "测试"))
        .expect("签发")
        .1
}

/// 带 Bearer 令牌经网页路由调一次只读 API（PostgreSQL 版），返回（状态码, JSON）。同步函数，同 `pg_visit` 的写法。
fn pg_api_get(fx: &PgFixture, path: &str, token: &str) -> (StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("运行时");
    runtime.block_on(async {
        let request = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/api/v1{path}"))
            .header("Authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .expect("请求");
        let response = crate::router(fx.state()).oneshot(request).await.expect("应答");
        let status = response.status();
        let text = crate::web::body_text(response).await;
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text)))
    })
}
