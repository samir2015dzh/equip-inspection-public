//! 工单 #74①：批量免检、后台批量申报、事后补报、批量设应检班次与归属班组（业务规格 #11 第 4 条、#20 三期）。
//!
//! 这些规则原先只在旧 SQLite 版上写死过期望值，现行版只有「与旧版逐项一致」的对拍和页面用例；这里在现行版上直接断言。
//! 业务时刻一律显式钉住（2026-12-12 10:00，点检月 2026-11-21 ~ 2026-12-20，尚未封账），不依赖本机钟点。

use super::{JJ, ZP, backdated_devices, day, declare, moment, shift_state};
use crate::devices;
use crate::exemption_batches::{self as batches, SCOPE_DIVISION, backfill_alert_threshold, pg};
use crate::ledger::{EXCEPTION_SOURCE_BACKFILL, ShiftState};
use crate::tests::{pg_api_get, pg_issue};
use crate::tests_pgweb::pg_fixture;
use axum::http::StatusCode;
use ei_core::calendar::{FactoryTime, SHIFTS_IN_ORDER, Shift};

/// 一天的班次个数（晚、早、中）。
const SHIFTS_PER_DAY: usize = SHIFTS_IN_ORDER.len();

fn pinned_now() -> FactoryTime {
    moment("2026-12-12T10:00:00+08:00")
}

/// 取出「按规则拒绝」的那句话；不是规则拒绝（库错误等）就让用例失败。
fn refused_text<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    let error = result.expect_err("应被规则拒绝");
    pg::refusal(&error).unwrap_or_else(|| panic!("应是规则拒绝，实际：{error:#}")).to_string()
}

/// #11 第 4 条：按事业部批量免检，每条免检带批次号、来源仍记「后台申报」；判定采用；
/// 整批提前终止后，终止点之后的班次恢复应检、之前的仍免检，被撤销的留档不删；已出结论的班次不追溯，终止原因必填。
#[test]
fn 批量免检_按事业部生成带批次号_判定采用_整批提前终止后恢复应检() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = pinned_now();
    let jj = backdated_devices(&fx, JJ);
    let device_count = jj.len() as i64;
    let (first, last) = ((day("2026-12-14"), Shift::Night), (day("2026-12-15"), Shift::Mid));
    let done = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "事业部：精密加工事业部", first, last, "全厂性停工", "测试部门", &now).expect("生成批次");
    let two_days_of_shifts = 2 * SHIFTS_PER_DAY;
    assert_eq!(done.shift_span, two_days_of_shifts, "起止班次含两端：两天 × 三班");
    assert_eq!(done.created, two_days_of_shifts as i64 * device_count);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM shift_exceptions WHERE batch_id={}", done.batch_id)), done.created, "每条免检记批次号");
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions WHERE batch_id IS NOT NULL AND source='后台申报'"), done.created, "来源仍记后台申报");
    // 判定引擎采用批量免检
    let device = &jj[0];
    assert_eq!(shift_state(&fx, device, day("2026-12-14"), Shift::Early, &now), ShiftState::ExemptDeclared);
    assert_eq!(shift_state(&fx, device, day("2026-12-15"), Shift::Early, &now), ShiftState::ExemptDeclared);
    // 整批自 12-15 晚班起提前终止（12-15 的三班都在终止点之后）
    let terminated_shifts = SHIFTS_PER_DAY as i64;
    let revoked = pg::terminate(&mut client, done.batch_id, None, (day("2026-12-15"), Shift::Night), "产线提前复工", "测试部门", &now).expect("提前终止");
    assert_eq!(revoked, terminated_shifts * device_count);
    assert_eq!(shift_state(&fx, device, day("2026-12-15"), Shift::Early, &now), ShiftState::NotStarted, "终止后判定不再采用");
    assert_eq!(shift_state(&fx, device, day("2026-12-14"), Shift::Mid, &now), ShiftState::ExemptDeclared, "终止点之前的仍免检");
    assert_eq!(
        fx.count("SELECT COUNT(*) FROM shift_exceptions WHERE revoked_at IS NOT NULL AND revoke_note LIKE '批量免检提前终止：%' AND revoked_by='测试部门'"),
        revoked,
        "撤销留档（不删）"
    );
    // 同一班次起再终止：没有可终止的；已结束的班次不能终止（不追溯改写）；原因必填
    let again = pg::terminate(&mut client, done.batch_id, None, (day("2026-12-15"), Shift::Night), "再来一次", "测试部门", &now);
    assert!(refused_text(again).contains("没有可终止的免检"));
    let ended = pg::terminate(&mut client, done.batch_id, None, (day("2026-12-12"), Shift::Night), "复工", "测试部门", &now);
    assert!(refused_text(ended).contains("已出结论的班次不追溯改写"));
    let no_note = pg::terminate(&mut client, done.batch_id, None, (day("2026-12-14"), Shift::Mid), " ", "测试部门", &now);
    assert!(refused_text(no_note).contains("请写明提前终止的原因"));
    // 全程留痕：终止记录一条，申报与终止的操作留痕各一条（被拒的三次不留）
    assert_eq!(fx.count("SELECT COUNT(*) FROM exemption_terminations"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('批量免检申报','批量免检提前终止')"), 2);
    // 批次概览：有效/已撤销条数与终止记录
    let ids: Vec<i64> = jj.iter().map(|d| d.id).collect();
    let overview = pg::batch_overview(&mut client, &ids, 50, 0).expect("概览");
    assert_eq!(overview.len(), 1);
    assert_eq!((overview[0].active, overview[0].revoked), (done.created - revoked, revoked));
    assert_eq!(overview[0].terminations.len(), 1);
    assert!(overview[0].terminations[0].device_code.is_none(), "整批终止");
}

/// #11 第 4 条与裁定⑤：已结束的班次、超 31 天、止早于起、没写原因的批量免检整批拒绝且什么都不留；
/// 逐条已报的班次批量不重复生成；按设备终止只撤这台批量生成的，不动逐条申报，也不动同批其他设备。
#[test]
fn 批量免检_已结束班次与超期拒绝_已有例外跳过_与逐条申报并存_按设备终止() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = pinned_now();
    let jj = backdated_devices(&fx, JJ);
    let device = &jj[0];
    let ended = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", (day("2026-12-12"), Shift::Night), (day("2026-12-13"), Shift::Mid), "停工", "t", &now);
    assert!(refused_text(ended).contains("事后补报"));
    let too_long = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", (day("2026-12-13"), Shift::Night), (day("2027-01-20"), Shift::Mid), "停工", "t", &now);
    assert!(refused_text(too_long).contains("一次最多申报 31 天"));
    let reversed = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", (day("2026-12-14"), Shift::Night), (day("2026-12-13"), Shift::Mid), "停工", "t", &now);
    assert!(refused_text(reversed).contains("止班次早于起班次"));
    let no_reason = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", (day("2026-12-13"), Shift::Night), (day("2026-12-13"), Shift::Mid), " ", "t", &now);
    assert!(refused_text(no_reason).contains("请写明免检原因"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM exemption_batches"), 0, "被拒绝时什么都不留");
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions"), 0, "被拒绝时什么都不留");
    // 与逐条申报并存
    declare(&fx, device, day("2026-12-13"), Shift::Early, "计划停机", &now);
    let done = pg::create_batch(&mut client, &jj, SCOPE_DIVISION, "x", (day("2026-12-13"), Shift::Night), (day("2026-12-13"), Shift::Mid), "停工", "t", &now).expect("批量");
    assert_eq!(done.skipped, 1, "已有例外跳过");
    assert_eq!(done.created, (SHIFTS_PER_DAY * jj.len()) as i64 - done.skipped);
    let revoked = pg::terminate(&mut client, done.batch_id, Some(device.id), (day("2026-12-13"), Shift::Night), "复工", "t", &now).expect("按设备终止");
    assert_eq!(revoked, SHIFTS_PER_DAY as i64 - 1, "这台一天三班里只有两条是批量生成的");
    assert_eq!(shift_state(&fx, device, day("2026-12-13"), Shift::Early, &now), ShiftState::ExemptDeclared, "逐条申报的免检不受批量终止影响");
    assert_eq!(shift_state(&fx, device, day("2026-12-13"), Shift::Mid, &now), ShiftState::NotStarted);
    assert_eq!(shift_state(&fx, &jj[1], day("2026-12-13"), Shift::Mid, &now), ShiftState::ExemptDeclared, "同批其他设备不受影响");
}

/// #20 三期：后台批量申报多台 × 多天 × 多班；已有例外的不重复申报；含已结束班次、超 31 天、没选班次的整批拒绝、一条不写。
#[test]
fn 后台批量申报_多台多天多班_已结束班次整批拒绝() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = pinned_now();
    let jj = backdated_devices(&fx, JJ);
    let two = &jj[..2];
    let (created, skipped) = pg::declare_many(&mut client, two, day("2026-12-13"), day("2026-12-14"), &[Shift::Early, Shift::Mid], "停机维修", "t", &now).expect("申报");
    assert_eq!((created, skipped), (8, 0), "2 台 × 2 天 × 2 班");
    let (created, skipped) = pg::declare_many(&mut client, two, day("2026-12-14"), day("2026-12-14"), &[Shift::Night, Shift::Mid], "停机维修", "t", &now).expect("申报");
    assert_eq!((created, skipped), (2, 2), "2 台 × 1 天：晚班新报，中班已有例外不重复申报");
    let ended = pg::declare_many(&mut client, two, day("2026-12-12"), day("2026-12-13"), &[Shift::Night], "停机维修", "t", &now);
    assert!(refused_text(ended).contains("事后补报"));
    let too_long = pg::declare_many(&mut client, two, day("2026-12-13"), day("2027-01-13"), &[Shift::Night], "停机维修", "t", &now);
    assert!(refused_text(too_long).contains("一次最多申报 31 天"));
    assert!(refused_text(pg::declare_many(&mut client, two, day("2026-12-13"), day("2026-12-13"), &[], "x", "t", &now)).contains("至少选一个班次"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions"), 8 + 2, "被拒绝的一条都没写");
    // 原因下拉与补充说明的拼法（两处申报入口共用）
    assert_eq!(batches::compose_reason("其他", ""), Err("选「其他」时请写明原因".to_string()));
    assert_eq!(batches::compose_reason("停机维修", "主轴"), Ok("停机维修：主轴".to_string()));
}

/// #20 三期：事后补报是原子的——任一班次不能补报，整批不生效（连同顺带冻结的漏检结论一起回滚）；
/// 没结束的班次不能补报；补报成功时原漏检结论留档、改记「免检（事后补报）」；同一班不能补报第二次。
#[test]
fn 事后补报_任一班次不能补报整批不生效_原漏检改记留痕() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = pinned_now();
    let device = backdated_devices(&fx, JJ).remove(0);
    // 12-11 早班事先已有当班申报：与晚班一起补报时，早班不能补报 → 整批不生效，晚班也不留
    declare(&fx, &device, day("2026-12-11"), Shift::Early, "计划停机", &moment("2026-12-11T07:00:00+08:00"));
    let mixed = pg::backfill_exceptions(&mut client, &device, day("2026-12-11"), &[Shift::Night, Shift::Early], "停机维修", "t", &now);
    assert!(refused_text(mixed).contains("当前是「免检（已申报）」"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM shift_exceptions WHERE source='事后补报'"), 0, "原子：任一失败整批不生效");
    assert_eq!(fx.count("SELECT COUNT(*) FROM missed_shift_verdicts"), 0, "回滚连同冻结记录");
    let open = pg::backfill_exceptions(&mut client, &device, day("2026-12-12"), &[Shift::Mid], "停机维修", "t", &now);
    assert!(refused_text(open).contains("还没结束"));
    // 正常补报：原漏检先冻结再改判
    let done = pg::backfill_exceptions(&mut client, &device, day("2026-12-11"), &[Shift::Night, Shift::Mid], "停机维修", "测试设备员", &now).expect("补报");
    assert_eq!(done.month_count, 2);
    assert!(!done.notified);
    assert_eq!(shift_state(&fx, &device, day("2026-12-11"), Shift::Night, &now), ShiftState::ExemptBackfilled);
    assert_eq!(fx.count("SELECT COUNT(*) FROM missed_shift_verdicts WHERE state='overturned' AND overturned_to='免检（事后补报）'"), 2, "原漏检结论留痕不删");
    let again = pg::backfill_exceptions(&mut client, &device, day("2026-12-11"), &[Shift::Night], "停机维修", "t", &now);
    assert!(refused_text(again).contains("免检（事后补报）"));
}

/// #20 三期：事后补报截止于该班所在点检月封账之前；到封账时刻（次月 21 日 06:00）即锁死。
#[test]
fn 事后补报_截止为该点检月封账前_超期锁死() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let device = backdated_devices(&fx, JJ).remove(0);
    // 2026-11-19 属点检月 2026-10-21 ~ 2026-11-20，封账时刻 2026-11-21 06:00
    let sealed = pg::backfill_exceptions(&mut client, &device, day("2026-11-19"), &[Shift::Mid], "停机维修", "t", &pinned_now());
    let text = refused_text(sealed);
    assert!(text.contains("封账") && text.contains("事后补报截止于封账前"), "{text}");
    let just_before = moment("2026-11-21T05:59:00+08:00");
    pg::backfill_exceptions(&mut client, &device, day("2026-11-19"), &[Shift::Mid], "停机维修", "t", &just_before).expect("封账前可补报");
    let at_seal = moment("2026-11-21T06:00:00+08:00");
    let late = pg::backfill_exceptions(&mut client, &device, day("2026-11-19"), &[Shift::Early], "停机维修", "t", &at_seal);
    assert!(refused_text(late).contains("封账"), "到封账时刻即锁死");
}

/// #20 三期：单台设备单个点检月的事后补报次数达到阈值时通知一次（去重键防重复），之后不再通知；各台各自计数。
#[test]
fn 补报超限通知_单台单点检月达到阈值通知一次_去重键防重复() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let now = pinned_now();
    let jj = backdated_devices(&fx, JJ);
    let (device, other) = (&jj[0], &jj[1]);
    // 同一点检月里补报四班：前三班在 12-09，第四班在 12-10
    let backfilled = [(day("2026-12-09"), Shift::Night), (day("2026-12-09"), Shift::Early), (day("2026-12-09"), Shift::Mid), (day("2026-12-10"), Shift::Night)];
    for (index, (on, shift)) in backfilled.iter().enumerate() {
        let outcome = pg::backfill_exceptions(&mut client, device, *on, &[*shift], "停机维修", "t", &now).expect("补报");
        assert_eq!(outcome.month_count, index as i64 + 1);
        assert_eq!(outcome.notified, outcome.month_count == backfill_alert_threshold(), "第 {} 次", index + 1);
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM notifications WHERE kind='事后补报超限'"), 1, "同一台同一点检月只通知一次");
    let row = client.query_one("SELECT division, dedupe_key FROM notifications WHERE kind='事后补报超限'", &[]).expect("通知");
    let (division, key): (String, String) = (row.get(0), row.get(1));
    assert_eq!(division, JJ, "设备部门全部可见，本事业部设备员也看得到");
    assert_eq!(key, batches::backfill_notice_key(device.id, day("2026-12-09")));
    // 另一台设备各自计数
    let outcome = pg::backfill_exceptions(&mut client, other, day("2026-12-09"), &[Shift::Night], "停机维修", "t", &now).expect("补报");
    assert_eq!(outcome.month_count, 1);
    let own_count = backfilled.len() as i64;
    assert_eq!(pg::backfill_count(&mut client, device.id, day("2026-12-09")).expect("计数"), own_count);
    let (by_device, by_group) = pg::backfill_statistics(&mut client, &jj, day("2026-12-09")).expect("统计");
    assert_eq!(by_device[0].1, own_count, "按设备：补报最多的排最前");
    assert_eq!(by_group[0].2, own_count + 1, "按班组：两台合计");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM shift_exceptions WHERE source='{EXCEPTION_SOURCE_BACKFILL}'")), own_count + 1);
}

/// #20 三期：批量设应检班次按生效日生效、不追溯（生效日不能早于今天），逐台留痕；
/// 批量归属班组须先在对应事业部建班组，有一台对不上整批不改。
#[test]
fn 批量设应检班次_按生效日生效不追溯_批量归属班组须先建班组() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let jj = backdated_devices(&fx, JJ);
    let (today, tomorrow) = (day("2026-12-12"), day("2026-12-13"));
    let (chosen, scope_text) = batches::select_devices(&jj, SCOPE_DIVISION, JJ, &[], "全厂");
    assert_eq!(chosen.len(), jj.len());
    let before: Vec<String> = jj.iter().map(|d| devices::pg::shift_plan_on(&mut client, d.id, today).expect("查")).collect();
    let back = pg::batch_set_shift_plan(&mut client, &chosen, &scope_text, "early", day("2026-12-11"), today, "", "t");
    assert!(refused_text(back).contains("生效日不能早于今天"), "不追溯改写已生成的统计");
    let count = pg::batch_set_shift_plan(&mut client, &chosen, &scope_text, "early,mid", tomorrow, today, "两班倒", "t").expect("批量设置");
    assert_eq!(count, jj.len());
    for (device, before) in jj.iter().zip(&before) {
        assert_eq!(&devices::pg::shift_plan_on(&mut client, device.id, today).expect("查"), before, "生效日之前仍按原计划");
        assert_eq!(devices::pg::shift_plan_on(&mut client, device.id, tomorrow).expect("查"), "early,mid");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM device_shift_plans WHERE note='批量设置（事业部：精密加工事业部）：两班倒'"), jj.len() as i64, "逐台留痕");
    // 班组：别的事业部下没有这个班组 → 整批不改；只选建了班组的事业部则批量归属
    client.execute("INSERT INTO teams(name, division, created_by, created_at) VALUES ('一班', $1, 't', '2026-12-12T10:00:00+08:00')", &[&JJ]).expect("建班组");
    let mut mixed = jj.clone();
    mixed.push(backdated_devices(&fx, ZP).remove(0));
    let wrong = pg::batch_set_team(&mut client, &mixed, "勾选设备", "一班", "t");
    assert!(refused_text(wrong).contains("请先建班组"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE team='一班'"), 0);
    assert_eq!(pg::batch_set_team(&mut client, &jj, "事业部：精密加工事业部", "一班", "t").expect("批量归属"), jj.len());
    assert_eq!(fx.count("SELECT COUNT(*) FROM devices WHERE team='一班'"), jj.len() as i64);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='批量归属班组'"), 1);
}

/// #20 三期：只读 API 的免检清单带批次号——批量生成的带批次号，逐条申报的为 null。
#[test]
fn 只读api_免检清单带批次号() {
    let Some(fx) = pg_fixture() else { return };
    let now = pinned_now();
    let jj = backdated_devices(&fx, JJ);
    let batch_day = (day("2026-12-14"), Shift::Early);
    let done = pg::create_batch(&mut fx.client(), &jj[..1], batches::SCOPE_DEVICES, "多选设备", batch_day, batch_day, "停工", "t", &now).expect("批次");
    declare(&fx, &jj[0], day("2026-12-13"), Shift::Early, "计划停机", &now);
    let (_, token) = pg_issue(&fx, &["lists"], None);
    let (status, body) = pg_api_get(&fx, "/exceptions?from=2026-12-13&to=2026-12-14", Some(&token));
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = body["data"].as_array().expect("清单");
    assert_eq!(data.len(), 2);
    let by_date = |d: &str| data.iter().find(|r| r["biz_date"] == d).expect("有这一天").clone();
    assert_eq!(by_date("2026-12-14")["batch_id"].as_i64(), Some(done.batch_id));
    assert!(by_date("2026-12-13")["batch_id"].is_null(), "逐条申报为 null");
}
