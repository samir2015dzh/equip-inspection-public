//! #20 三期「标红复核分级协同、争议保留、照片轮换」测试（主系统，内网）。
//!
//! 覆盖：定级表（#11 第 3 条）、高危两级闭环、中/低危一级闭环（#11 裁定②）与部门抽查退回重开、同原因批量复核（≤200、混原因拒绝）、
//! 争议保留（标红与异常事件）、复核留痕只追加、照片到期轮换（业务规格 第 2 条：到期删原图、跳过未关闭事件与争议保留、
//! 事件关闭满 30 天后删、指纹保留、工作副本按年保留、孤儿文件清理）、只读 API 的复核字段、页面授权与当场提示。
//! 时间一律用厂区时区的显式时刻或从记录里取的日期推算，不依赖本机时区与当前钟点。

use crate::flag_review::{self, BATCH_REVIEW_MAX, ReviewError};
use crate::identity::{ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::photo_rotation::{self, Hold, RotationPolicy};
use crate::store;
use crate::tests::{Fixture, api_get, fixture, issue, submission, submission_with_plate};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use chrono::{Months, NaiveDate};
use ei_core::calendar::factory_now;
use ei_core::contract::{PhotoBlob, Record};

/// 测试表单的 CSRF 口令（Cookie 与表单同值）。
const CSRF: &str = "abcdefabcdefabcdef";

/// 导入一条当班提交，返回记录编号。
fn new_submission(fx: &Fixture, code: &str, uuid: &str) -> i64 {
    let device = fx.device(code);
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    fx.import(&submission(fx, &device, uuid, day, shift, now, &[]));
    fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid=?", [uuid], |r| r.get(0)).expect("记录")
}

/// 给一条记录加一个标红，返回标红编号。
fn add_flag(fx: &Fixture, submission_id: i64, kind: &str, detail: &str) -> i64 {
    let device_id: i64 = fx.connection.query_row("SELECT device_id FROM submissions WHERE id=?", [submission_id], |r| r.get(0)).expect("设备");
    store::add_flag(&fx.connection, submission_id, device_id, kind, detail).expect("标红");
    fx.connection.last_insert_rowid()
}

fn flag(fx: &Fixture, flag_id: i64) -> flag_review::Flag {
    flag_review::load_flag(&fx.connection, flag_id).expect("查").expect("有")
}

fn refused<T: std::fmt::Debug>(result: Result<T, ReviewError>) -> String {
    match result {
        Err(ReviewError::Refused(text)) => text,
        other => panic!("应被拒绝，实际 {other:?}"),
    }
}

/// 导入一条当班提交，返回记录编号（PostgreSQL 版）。
fn pg_new_submission(fx: &PgFixture, code: &str, uuid: &str) -> i64 {
    let device = fx.device(code);
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    fx.import(&pg_submission(fx, &device, uuid, day, shift, now, &[]));
    fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("记录").get(0)
}

/// 给一条记录加一个标红，返回标红编号（PostgreSQL 版）。
fn pg_add_flag(fx: &PgFixture, submission_id: i64, kind: &str, detail: &str) -> i64 {
    let mut client = fx.client();
    let device_id: i64 = client.query_one("SELECT device_id FROM submissions WHERE id=$1", &[&submission_id]).expect("设备").get(0);
    crate::pg::write_tx(&mut client, "加标红", |tx| store::pg::add_flag(tx, submission_id, device_id, kind, detail)).expect("标红");
    client.query_one("SELECT MAX(id) FROM flags", &[]).expect("标红编号").get(0)
}

fn reviews_of(fx: &Fixture, flag_id: i64) -> i64 {
    fx.connection.query_row("SELECT COUNT(*) FROM flag_reviews WHERE flag_id=?", [flag_id], |r| r.get(0)).expect("计数")
}

#[test]
fn 定级表_产生时即定级_与python口径一致() {
    use store::{
        FLAG_ABNORMAL_TO_NORMAL, FLAG_BEFORE_EARLY_GUARD, FLAG_BEYOND_GUARD, FLAG_DUPLICATE_PHOTO, FLAG_EXIF_TIME, FLAG_FORMAT_PENDING_REVIEW,
        FLAG_PLATE_OTHER_DEVICE, FLAG_PLATE_UNREADABLE, FLAG_UNREADABLE_PHOTO, classify_risk,
    };
    let table = [
        (FLAG_DUPLICATE_PHOTO, "文件哈希完全一致：与 2026-12-01 早班 的铭牌照疑似同一张照片", "high"),
        (FLAG_DUPLICATE_PHOTO, "感知哈希高度相似（相差 3 位）：与 2026-12-01 早班 的铭牌照疑似同一张照片", "medium"),
        (FLAG_PLATE_OTHER_DEVICE, "", "high"),
        (FLAG_ABNORMAL_TO_NORMAL, "", "high"),
        (FLAG_EXIF_TIME, "", "medium"),
        (FLAG_UNREADABLE_PHOTO, "", "medium"),
        (FLAG_FORMAT_PENDING_REVIEW, "", "medium"),
        (FLAG_BEYOND_GUARD, "", "medium"),
        (FLAG_BEFORE_EARLY_GUARD, "", "medium"),
        (FLAG_PLATE_UNREADABLE, "", "low"),
        ("未列明的新种类", "", "medium"),
    ];
    for (kind, detail, risk) in table {
        assert_eq!(classify_risk(kind, detail), risk, "{kind} {detail}");
    }
    // 产生时即写进 flags.risk
    let fx = fixture();
    let submission_id = new_submission(&fx, "101-01", "uuid-risk-000001");
    let id = add_flag(&fx, submission_id, FLAG_DUPLICATE_PHOTO, "文件哈希完全一致：测试");
    assert_eq!(flag(&fx, id).risk, "high");
}

#[test]
fn 高危两级闭环_设备员只能初核_部门终核才闭环() {
    let fx = fixture();
    let submission_id = new_submission(&fx, "101-01", "uuid-high-000001");
    let id = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试");
    let stage = flag_review::review(&fx.connection, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：已核对", 1).expect("初核");
    assert_eq!(stage, flag_review::STAGE_STAFF_FIRST);
    let after = flag(&fx, id);
    assert!(after.reviewed_at.is_none() && after.staff_reviewed_at.is_some(), "初核后仍未闭环");
    assert_eq!(flag_review::stage_text(&after.risk, after.reviewed_at.as_deref(), after.staff_reviewed_at.as_deref()), "待部门终核");
    assert!(refused(flag_review::review(&fx.connection, &after, ROLE_DIVISION_STAFF, "设备员乙", "再核", 1)).contains("等设备部门终核"));
    assert!(refused(flag_review::review(&fx.connection, &after, ROLE_DEPARTMENT, "部门", "  ", 1)).contains("请写一句复核结论"));
    assert!(refused(flag_review::review(&fx.connection, &after, crate::identity::ROLE_ADMIN, "管理员", "看看", 1)).contains("只有设备部门与事业部设备员"));
    let stage = flag_review::review(&fx.connection, &after, ROLE_DEPARTMENT, "部门", "确认造假：同一张旧图", 1).expect("终核");
    assert_eq!(stage, flag_review::STAGE_DEPT_FINAL);
    let closed = flag(&fx, id);
    assert!(closed.reviewed_at.is_some(), "部门终核即闭环");
    assert!(refused(flag_review::review(&fx.connection, &closed, ROLE_DEPARTMENT, "部门", "再来", 1)).contains("已经复核闭环"));
    assert!(refused(flag_review::spot_check(&fx.connection, &closed, "部门", ROLE_DEPARTMENT, true, "抽")).contains("低危/中危"), "高危不走抽查");
    let stages: Vec<String> = flag_review::review_history(&fx.connection, id).expect("留痕").into_iter().map(|s| s.stage).collect();
    assert_eq!(stages, vec![flag_review::STAGE_STAFF_FIRST, flag_review::STAGE_DEPT_FINAL]);
    // 设备部门也可不等初核直接终核
    let direct = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试二");
    assert_eq!(flag_review::review(&fx.connection, &flag(&fx, direct), ROLE_DEPARTMENT, "部门", "确认造假", 1).expect("直接终核"), flag_review::STAGE_DEPT_FINAL);
}

#[test]
fn 中低危设备员复核即闭环_部门抽查认可或退回重开() {
    let fx = fixture();
    let submission_id = new_submission(&fx, "101-01", "uuid-medium-00001");
    for (kind, expect_risk) in [(store::FLAG_EXIF_TIME, "medium"), (store::FLAG_PLATE_UNREADABLE, "low")] {
        let id = add_flag(&fx, submission_id, kind, "测试");
        assert_eq!(flag(&fx, id).risk, expect_risk);
        let stage = flag_review::review(&fx.connection, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报", 1).expect("复核");
        assert_eq!(stage, flag_review::STAGE_STAFF_CLOSE, "#11 裁定②：设备员复核即闭环");
        assert!(flag(&fx, id).reviewed_at.is_some());
    }
    let id: i64 = fx.connection.query_row("SELECT id FROM flags WHERE kind=?", [store::FLAG_EXIF_TIME], |r| r.get(0)).expect("标红");
    assert!(refused(flag_review::spot_check(&fx.connection, &flag(&fx, id), "设备员甲", ROLE_DIVISION_STAFF, true, "抽")).contains("设备部门"));
    assert!(refused(flag_review::spot_check(&fx.connection, &flag(&fx, id), "部门", ROLE_DEPARTMENT, true, "")).contains("抽查意见"));
    assert_eq!(flag_review::spot_check(&fx.connection, &flag(&fx, id), "部门", ROLE_DEPARTMENT, true, "认可").expect("认可"), flag_review::STAGE_SPOT_OK);
    assert!(flag(&fx, id).reviewed_at.is_some(), "认可不改闭环状态");
    assert_eq!(flag_review::spot_check(&fx.connection, &flag(&fx, id), "部门", ROLE_DEPARTMENT, false, "照片看不清，重核").expect("退回"), flag_review::STAGE_SPOT_REOPEN);
    assert!(flag(&fx, id).reviewed_at.is_none(), "退回即重新进待复核");
    assert_eq!(reviews_of(&fx, id), 3, "复核、抽查认可、抽查退回逐次留痕");
    // 退回后可再复核
    flag_review::review(&fx.connection, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：重核无误", 1).expect("重核");
    assert_eq!(reviews_of(&fx, id), 4);
    // 只追加：复核留痕改不了、删不掉
    assert!(fx.connection.execute("UPDATE flag_reviews SET note='改' WHERE flag_id=?", [id]).is_err());
    assert!(fx.connection.execute("DELETE FROM flag_reviews WHERE flag_id=?", [id]).is_err());
}

#[test]
fn 同原因批量复核_上限200_混原因拒绝_已处理的逐条跳过() {
    let fx = fixture();
    let submission_id = new_submission(&fx, "101-01", "uuid-batch-000001");
    let mut ids = Vec::new();
    for index in 0..=BATCH_REVIEW_MAX {
        ids.push(add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, &format!("第 {index} 条")));
    }
    let all: Vec<_> = ids.iter().map(|id| flag(&fx, *id)).collect();
    assert!(refused(flag_review::review_batch(&fx.connection, &all, ROLE_DIVISION_STAFF, "设备员甲", "现场误报")).contains("一次最多批量复核 200 条"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM flags WHERE reviewed_at IS NOT NULL"), 0, "超上限整批不动");
    let other = add_flag(&fx, submission_id, store::FLAG_BEYOND_GUARD, "护栏外");
    let mixed = vec![flag(&fx, ids[0]), flag(&fx, other)];
    assert!(refused(flag_review::review_batch(&fx.connection, &mixed, ROLE_DIVISION_STAFF, "设备员甲", "现场误报")).contains("同一原因"));
    assert!(refused(flag_review::review_batch(&fx.connection, &[], ROLE_DIVISION_STAFF, "设备员甲", "现场误报")).contains("没有勾选"));
    // 正好 200 条同原因：其中一条先单独闭环，批量时跳过它
    flag_review::review(&fx.connection, &flag(&fx, ids[0]), ROLE_DIVISION_STAFF, "设备员甲", "现场误报", 1).expect("单条");
    let batch: Vec<_> = ids[..BATCH_REVIEW_MAX].iter().map(|id| flag(&fx, *id)).collect();
    let outcome = flag_review::review_batch(&fx.connection, &batch, ROLE_DIVISION_STAFF, "设备员甲", "现场误报：批量").expect("批量");
    assert_eq!(outcome.counts, vec![(flag_review::STAGE_STAFF_CLOSE, BATCH_REVIEW_MAX - 1)]);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM flag_reviews WHERE batch_size=200"), (BATCH_REVIEW_MAX - 1) as i64, "批量留痕记批量条数");
    // 高危的批量只是批量初核
    let highs: Vec<_> = (0..3).map(|_| add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "高危")).map(|id| flag(&fx, id)).collect();
    let outcome = flag_review::review_batch(&fx.connection, &highs, ROLE_DIVISION_STAFF, "设备员甲", "现场误报").expect("批量初核");
    assert_eq!(outcome.counts, vec![(flag_review::STAGE_STAFF_FIRST, 3)]);
    assert_eq!(fx.count("SELECT COUNT(*) FROM flags WHERE kind='异常改回正常' AND reviewed_at IS NULL"), 3);
}

#[test]
fn 复核页按风险原因分档_批量与单条当场提示_越权404() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = pg_new_submission(&fx, "101-01", "uuid-page-000001");
    let medium = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "EXIF 测试");
    let medium2 = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "EXIF 测试二");
    let high = pg_add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "改回测试");
    let low = pg_add_flag(&fx, submission_id, store::FLAG_PLATE_UNREADABLE, "读不清测试");
    let (status, page) = pg_visit(&fx, Some("staff_jj"), "GET", "/flags", None, None);
    assert_eq!(status, StatusCode::OK);
    let (h, m, l) = (page.find("高危 · 异常改回正常").expect("高危档"), page.find("中危 · 照片拍摄时间异常").expect("中危档"), page.find("低危 · 铭牌编号读不清").expect("低危档"));
    assert!(h < m && m < l, "高危在前、低危在后");
    // 中危另有导入时就标出的「照片无法识别（铭牌照片缺失）」1 条（测试记录不带铭牌照）
    assert!(page.contains("高危 1 条") && page.contains("中危 3 条") && page.contains("低危 1 条"));
    assert!(page.contains(">初核</button>"), "设备员对高危只给初核按钮");
    // 别的事业部设备员：清单里没有、动作 404
    let (_, other) = pg_visit(&fx, Some("staff_zp"), "GET", "/flags", None, None);
    assert!(!other.contains("EXIF 测试"));
    let form = format!("csrf_token={CSRF}&conclusion=现场误报&note=");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("/flags/{medium}/review"), Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND);
    // 混原因批量被拒并当场提示
    let form = format!("csrf_token={CSRF}&flag_ids={medium}&flag_ids={high}&conclusion=现场误报&note=");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/flags/batch-review", Some(&form), Some(CSRF));
    assert!(body.contains("未批量复核：批量复核只能是同一原因"), "混原因拒绝");
    // 同原因批量
    let form = format!("csrf_token={CSRF}&flag_ids={medium}&flag_ids={medium2}&conclusion=现场误报&note=光线问题");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", "/flags/batch-review", Some(&form), Some(CSRF));
    assert!(body.contains("同原因批量复核「照片拍摄时间异常」：已复核闭环 2 条"), "当场提示结果");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id IN ({medium},{medium2}) AND review_note='现场误报：光线问题'")), 2);
    // 结论快捷项必选
    let form = format!("csrf_token={CSRF}&conclusion=随便&note=");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/flags/{low}/review"), Some(&form), Some(CSRF));
    assert!(body.contains("请选择复核结论"));
    // 高危单条初核 → 进「待部门终核」
    let form = format!("csrf_token={CSRF}&conclusion=现场误报&note=核过");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/flags/{high}/review"), Some(&form), Some(CSRF));
    assert!(body.contains("已初核（高危），等设备部门终核后闭环") && body.contains("已初核、待设备部门终核（高危）"));
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/flags/{high}/review"), Some(&form), Some(CSRF));
    assert!(body.contains("已终核闭环"));
    // 抽查：设备员没有权限（403），部门退回后回到待复核
    let form = format!("csrf_token={CSRF}&decision=reopen&note=再看看");
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "POST", &format!("/flags/{medium}/spot-check"), Some(&form), Some(CSRF)).0, StatusCode::FORBIDDEN);
    let (_, spot) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=spot", None, None);
    assert!(spot.contains("EXIF 测试二") && spot.contains("抽查认可"));
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/flags/{medium}/spot-check"), Some(&form), Some(CSRF));
    assert!(body.contains("已退回，重新进待复核清单"));
    let (_, all) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=all", None, None);
    assert!(all.contains("复核留痕") && all.contains("部门抽查退回") && all.contains("同原因批量 2 条"), "复核过程可见");
}

#[test]
fn 争议保留_标红须写原因_异常事件可标可解_都留痕() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = pg_new_submission(&fx, "101-01", "uuid-dispute-0001");
    let id = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "测试");
    let loaded = flag_review::pg::load_flag(&mut fx.client(), id).expect("查").expect("有");
    let outcome = crate::pg::write_tx(&mut fx.client(), "争议保留", |tx| Ok(flag_review::pg::set_flag_dispute(tx, &loaded, true, "部门", " ")));
    assert!(matches!(outcome.expect("库"), Err(flag_review::pg::ReviewError::Refused(text)) if text.contains("写明原因")));
    let form = format!("csrf_token={CSRF}&hold=1&note=操作者申诉");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/flags/{id}/dispute"), Some(&form), Some(CSRF));
    assert!(body.contains("已标争议保留") && body.contains("争议保留中"));
    assert_eq!(fx.count(&format!("SELECT dispute_hold FROM flags WHERE id={id}")), 1);
    let form = format!("csrf_token={CSRF}&hold=0");
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/flags/{id}/dispute"), Some(&form), Some(CSRF));
    assert!(body.contains("已解除争议保留"));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={id} AND dispute_hold=0 AND dispute_released_at IS NOT NULL AND dispute_note='操作者申诉'")), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('标红争议保留','解除标红争议保留')"), 2);
    // 异常事件
    let device = fx.device("101-01");
    let item = pg_first_item_name(&fx, &device);
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    fx.import(&pg_submission(&fx, &device, "uuid-dispute-0002", day, shift, now, &[item.as_str()]));
    let event_id: i64 = fx.count("SELECT id FROM abnormal_events");
    let form = format!("csrf_token={CSRF}&hold=1&note=待厂家鉴定");
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "POST", &format!("/events/{event_id}/dispute"), Some(&form), Some(CSRF)).0, StatusCode::NOT_FOUND);
    let (_, body) = pg_visit(&fx, Some("staff_jj"), "POST", &format!("/events/{event_id}/dispute"), Some(&form), Some(CSRF));
    // 先看库里落了（结果页是异常事件页，归 pages.rs）
    assert_eq!(fx.count(&format!("SELECT dispute_hold FROM abnormal_events WHERE id={event_id}")), 1);
    assert!(body.contains("已标争议保留") && body.contains("争议保留中") && body.contains("解除争议保留"));
    let form = format!("csrf_token={CSRF}&hold=0");
    pg_visit(&fx, Some("staff_jj"), "POST", &format!("/events/{event_id}/dispute"), Some(&form), Some(CSRF));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE id={event_id} AND dispute_hold=0 AND dispute_released_at IS NOT NULL")), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action IN ('异常事件争议保留','解除异常事件争议保留')"), 2);
}

#[tokio::test]
async fn 只读api_flags_给出争议保留与两级复核字段() {
    let fx = fixture();
    let submission_id = new_submission(&fx, "101-01", "uuid-api-0000001");
    let id = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试");
    flag_review::review(&fx.connection, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：初核", 1).expect("初核");
    flag_review::set_flag_dispute(&fx.connection, &flag(&fx, id), true, "设备员甲", "申诉中").expect("争议保留");
    let (_, token) = issue(&fx, &["lists"], None);
    let (status, body) = api_get(&fx, "/flags", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = body["data"].as_array().expect("数组").iter().find(|r| r["id"] == id).expect("这条").clone();
    assert_eq!(row["dispute_hold"], true);
    assert_eq!(row["review_stage"], "待部门终核");
    assert_eq!(row["staff_reviewer"], "设备员甲");
    assert_eq!(row["staff_review_note"], "现场误报：初核");
    assert!(row["staff_reviewed_at"].is_string() && row["reviewed_at"].is_null());
    flag_review::review(&fx.connection, &flag(&fx, id), ROLE_DEPARTMENT, "部门", "确认造假", 1).expect("终核");
    let (_, body) = api_get(&fx, "/flags?state=all", Some(&token)).await;
    let row = body["data"].as_array().expect("数组").iter().find(|r| r["id"] == id).expect("这条").clone();
    assert_eq!(row["review_stage"], "已闭环");
    assert_eq!(row["reviewer"], "部门");
}

// ---------------------------------------------------------------------------------------------
// 照片到期轮换
// ---------------------------------------------------------------------------------------------

/// 一张照片的登记（名字, 分区）。
fn photo_of(fx: &Fixture, kind: &str, submission_id: i64) -> (String, String) {
    fx.connection
        .query_row("SELECT name, partition FROM photo_files WHERE kind=? AND submission_id=?", rusqlite::params![kind, submission_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("照片登记")
}

/// 分区原图到期后的第一天（分区截止日 + 2 个月 + 1 天）。
fn first_expired_day(partition: &str) -> NaiveDate {
    let (year, month) = partition.split_once('-').expect("分区名");
    NaiveDate::from_ymd_opt(year.parse().expect("年"), month.parse().expect("月"), 20).expect("截止日").checked_add_months(Months::new(2)).expect("加月") + chrono::Duration::days(1)
}

fn purged(fx: &Fixture, name: &str) -> bool {
    fx.connection.query_row("SELECT original_purged_at IS NOT NULL FROM photo_files WHERE name=?", [name], |r| r.get(0)).expect("登记")
}

#[test]
fn 照片轮换_到期删原图_指纹与工作副本保留_孤儿清理_删除留痕() {
    let fx = fixture();
    let device = fx.device("101-01");
    fx.import(&submission_with_plate(&fx, &device, "uuid-rotate-000001", 7));
    let submission_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-000001'", [], |r| r.get(0)).expect("记录");
    let mut worker = store::open_main(&fx.config).expect("库");
    crate::worker::drain_lane(&fx.config, &mut worker, &crate::worker::PHOTO_LANE).expect("照片处理");
    // 这里只验轮换本身：照片处理产生的标红先闭环（未闭环的标红会保护照片，另有测试）
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    let original = crate::photos::original_path(&fx.config, &partition, &name);
    let work = crate::photos::work_path(&fx.config, &partition, &name);
    assert!(original.is_file() && work.is_file(), "原图与工作副本都在");
    let orphan = original.with_file_name("ffffffffffffffffffffffffffffffff.jpg");
    std::fs::write(&orphan, b"orphan").expect("孤儿文件");
    let expire = first_expired_day(&partition);
    let policy = RotationPolicy::default();
    let mut connection = store::open_main(&fx.config).expect("库");
    // 到期前一天不动
    assert!(photo_rotation::rotate_expired(&fx.config, &mut connection, expire - chrono::Duration::days(1), &policy).expect("轮换").is_empty());
    assert!(original.is_file());
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换");
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].contains("原图分区") && done[0].contains("删除 1 张") && done[0].contains("孤儿文件 1 个"), "{done:?}");
    assert!(!original.exists() && !orphan.exists(), "原图与孤儿文件删掉");
    assert!(purged(&fx, &name));
    assert!(work.is_file(), "工作副本按年保留（默认 3 年）");
    let fingerprints = store::open_fingerprints(&fx.config).expect("指纹库");
    let kept: i64 = fingerprints.query_row("SELECT COUNT(*) FROM photo_fingerprints WHERE photo_name=?", [&name], |r| r.get(0)).expect("指纹");
    assert_eq!(kept, 1, "指纹库不删");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE actor='系统定时任务' AND action='照片到期轮换清理'"), 1, "删除留痕");
    // 再跑一轮不重复留痕
    assert!(photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换").is_empty());
    // 页面下载原图：已清理如实说明；看图只给工作副本，照常可看（#55）
    assert_eq!(crate::photos::read_original(&fx.config, &fx.connection, &name).expect("读").map(|r| r.0), Some(crate::photos::OriginalFile::Purged));
    assert!(matches!(crate::photos::read_for_view(&fx.config, &fx.connection, &name).expect("读"), Some((crate::photos::PhotoView::Copy(_), _))));
    // 工作副本到 3 年才删
    let work_expire = first_expired_day(&partition).checked_add_months(Months::new(34)).expect("加月");
    photo_rotation::rotate_expired(&fx.config, &mut connection, work_expire, &policy).expect("轮换");
    assert!(!work.exists(), "工作副本到期删除");
}

#[test]
fn 照片轮换_待复核与争议保留的记录照片跳过_解除满30天后删() {
    let fx = fixture();
    let device = fx.device("101-01");
    fx.import(&submission_with_plate(&fx, &device, "uuid-rotate-000002", 8));
    let submission_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-000002'", [], |r| r.get(0)).expect("记录");
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    let flag_id = add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "测试");
    let expire = first_expired_day(&partition);
    let policy = RotationPolicy::default();
    let mut connection = store::open_main(&fx.config).expect("库");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "plate", device.id, 30).expect("判断"), Hold::Indefinite("关联记录待复核"));
    photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换");
    assert!(!purged(&fx, &name), "待复核跳过");
    flag_review::review(&fx.connection, &flag(&fx, flag_id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报", 1).expect("复核");
    flag_review::set_flag_dispute(&fx.connection, &flag(&fx, flag_id), true, "设备员甲", "申诉").expect("保留");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "plate", device.id, 30).expect("判断"), Hold::Indefinite("关联记录被标争议保留"));
    photo_rotation::rotate_expired(&fx.config, &mut connection, expire + chrono::Duration::days(400), &policy).expect("轮换");
    assert!(!purged(&fx, &name), "争议保留无限期跳过");
    // 解除：解除日（与复核日）+ 30 天后才删
    flag_review::set_flag_dispute(&fx.connection, &flag(&fx, flag_id), false, "设备员甲", "").expect("解除");
    // 钉住复核与解除时刻（相对分区到期日，不依赖当前日期）：取两者中较晚的解除日起算 30 天
    let (reviewed, released) = (expire + chrono::Duration::days(3), expire + chrono::Duration::days(10));
    fx.connection
        .execute(
            "UPDATE flags SET reviewed_at=?, dispute_released_at=? WHERE id=?",
            rusqlite::params![format!("{reviewed}T09:00:00+08:00"), format!("{released}T09:00:00+08:00"), flag_id],
        )
        .expect("钉住时刻");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "plate", device.id, 30).expect("判断"), Hold::Until(released + chrono::Duration::days(30)));
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, released + chrono::Duration::days(29), &policy).expect("轮换");
    assert!(!purged(&fx, &name) && done.is_empty(), "未满 30 天不删、也不写留痕");
    photo_rotation::rotate_expired(&fx.config, &mut connection, released + chrono::Duration::days(30), &policy).expect("轮换");
    assert!(purged(&fx, &name), "解除满 30 天后删");
}

#[test]
fn 照片轮换_故障原图跟随异常事件_未关闭与争议保留跳过_关闭满30天后删() {
    let fx = fixture();
    let device = fx.device("101-01");
    let item = crate::tests::first_item_name(&fx, &device);
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let mut record = submission(&fx, &device, "uuid-rotate-000003", day, shift, now, &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut record {
        for result in data.results.iter_mut().filter(|r| r.item_name == item) {
            result.fault_photos = vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(9, None))];
        }
    }
    fx.import(&record);
    let submission_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-000003'", [], |r| r.get(0)).expect("记录");
    let (name, partition) = photo_of(&fx, "fault", submission_id);
    // 这条测试记录不带铭牌照，导入时标出「照片缺失」：先闭环，只看异常事件这一层保护
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    let event_id: i64 = fx.connection.query_row("SELECT id FROM abnormal_events WHERE state='open'", [], |r| r.get(0)).expect("事件");
    let expire = first_expired_day(&partition);
    let policy = RotationPolicy::default();
    let mut connection = store::open_main(&fx.config).expect("库");
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换");
    assert!(!purged(&fx, &name) && done.is_empty(), "关联异常事件未关闭：跳过");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "fault", device.id, 30).expect("判断"), Hold::Indefinite("关联异常事件未关闭"));
    crate::events::close_manually(&fx.connection, event_id, "设备员甲", "已修好").expect("关闭");
    flag_review::set_event_dispute(&fx.connection, event_id, true, "设备员甲", "待鉴定").expect("保留");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "fault", device.id, 30).expect("判断"), Hold::Indefinite("关联异常事件被标争议保留"));
    flag_review::set_event_dispute(&fx.connection, event_id, false, "设备员甲", "").expect("解除");
    // 钉住关闭与解除时刻：关闭满 30 天之前不删、满了删
    let closed = expire + chrono::Duration::days(5);
    fx.connection
        .execute(
            "UPDATE abnormal_events SET closed_at=?1, dispute_released_at=?1 WHERE id=?2",
            rusqlite::params![format!("{closed}T10:00:00+08:00"), event_id],
        )
        .expect("钉住时刻");
    // 事件关闭日期须覆盖照片所在记录的日期才算关联：关闭在后，满足
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "fault", device.id, 30).expect("判断"), Hold::Until(closed + chrono::Duration::days(30)));
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, closed + chrono::Duration::days(29), &policy).expect("轮换");
    assert!(!purged(&fx, &name) && done.is_empty());
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, closed + chrono::Duration::days(30), &policy).expect("轮换");
    assert!(purged(&fx, &name), "事件关闭满 30 天后删：{done:?}");
}

/// 一张照片登记的（判定日, 重判日）。
fn recheck_of(fx: &Fixture, name: &str) -> (Option<String>, Option<String>) {
    fx.connection
        .query_row("SELECT hold_checked_on, hold_recheck_on FROM photo_files WHERE name=?", [name], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("登记")
}

#[test]
fn 照片轮换_分批短事务删除_每批一个事务_整轮只留一条痕() {
    // #23：批量上限 1 张时，3 张照片分 3 个写事务登记清理，照样全删、留痕只一条、本轮最长写事务有记录
    let fx = fixture();
    let mut names = Vec::new();
    for (index, code) in ["101-01", "101-02", "101-03"].iter().enumerate() {
        let device = fx.device(code);
        let uuid = format!("uuid-rotate-batch-{index:02}");
        fx.import(&submission_with_plate(&fx, &device, &uuid, 20 + index as u32));
        let submission_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid=?", [&uuid], |r| r.get(0)).expect("记录");
        names.push(photo_of(&fx, "plate", submission_id));
    }
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    let partition = names[0].1.clone();
    let policy = RotationPolicy { batch_size: 1, batch_pause: std::time::Duration::ZERO, ..RotationPolicy::default() };
    let mut connection = store::open_main(&fx.config).expect("库");
    let done = photo_rotation::rotate_expired(&fx.config, &mut connection, first_expired_day(&partition), &policy).expect("轮换");
    assert_eq!(done.len(), 1, "{done:?}");
    assert!(done[0].contains("删除 3 张"), "{done:?}");
    for (name, _) in &names {
        assert!(purged(&fx, name));
        assert!(!crate::photos::original_path(&fx.config, &partition, name).exists(), "提交之后删文件");
    }
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='照片到期轮换清理'"), 1, "分批不分留痕");
    assert!(photo_rotation::longest_write_tx_of_last_round() > std::time::Duration::ZERO, "记下本轮最长写事务");
}

#[test]
fn 照片轮换_被保护的照片记重判日_到日子前不重判_时钟回拨照判() {
    // #23：被保护跳过的照片记下判定日与重判日，到重判日之前的各轮不再逐张判（不进写事务、不扫库）
    let fx = fixture();
    let device = fx.device("101-01");
    fx.import(&submission_with_plate(&fx, &device, "uuid-rotate-recheck1", 31));
    let submission_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-recheck1'", [], |r| r.get(0)).expect("记录");
    let (name, partition) = photo_of(&fx, "plate", submission_id);
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    let flag_id = add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "测试");
    let expire = first_expired_day(&partition);
    let policy = RotationPolicy::default();
    let mut connection = store::open_main(&fx.config).expect("库");
    // 第一轮：待复核 → 无限期保留，次日再判
    assert!(photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换").is_empty());
    assert_eq!(recheck_of(&fx, &name), (Some(expire.to_string()), Some((expire + chrono::Duration::days(1)).to_string())));
    // 复核闭环（钉在到期日当天）：照片保留到闭环后 30 天
    fx.connection
        .execute("UPDATE flags SET reviewed_at=?, reviewer='测试', review_note='测试' WHERE id=?", rusqlite::params![format!("{expire}T09:00:00+08:00"), flag_id])
        .expect("闭环");
    // 当天再跑：未到重判日，不重判（重判日不变）
    photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换");
    assert_eq!(recheck_of(&fx, &name).1, Some((expire + chrono::Duration::days(1)).to_string()), "未到重判日不重判");
    // 次日：重判 → 保留到闭环后 30 天，重判日改为那天
    let until = expire + chrono::Duration::days(30);
    photo_rotation::rotate_expired(&fx.config, &mut connection, expire + chrono::Duration::days(1), &policy).expect("轮换");
    assert_eq!(recheck_of(&fx, &name).1, Some(until.to_string()));
    // 时钟回拨（今天早于上次判定日）：照判，不被重判日挡住
    photo_rotation::rotate_expired(&fx.config, &mut connection, expire, &policy).expect("轮换");
    assert_eq!(recheck_of(&fx, &name).0, Some(expire.to_string()), "回拨后按今天重判并改写判定日");
    // 到日子删
    assert!(!purged(&fx, &name));
    photo_rotation::rotate_expired(&fx.config, &mut connection, until, &policy).expect("轮换");
    assert!(purged(&fx, &name), "保留期满删除");
}

#[test]
fn 照片轮换_改单沿用的故障照_后一版待复核同样保护() {
    // #23：故障照不再 instr 扫全表，改为经登记表找到所在班次、在这一班的版本链里找引用；改单沿用到第 2 版的也要算上
    let fx = fixture();
    let device = fx.device("101-01");
    let item = crate::tests::first_item_name(&fx, &device);
    let now = factory_now();
    let (day, shift) = ei_core::calendar::shift_of(&now);
    let mut first = submission(&fx, &device, "uuid-rotate-inherit-1", day, shift, now, &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut first {
        for result in data.results.iter_mut().filter(|r| r.item_name == item) {
            result.fault_photos = vec![PhotoBlob::from_bytes(&ei_core::photo::sample_jpeg(41, None))];
        }
    }
    fx.import(&first);
    // 第 2 版：仍异常、没重拍故障照 → 沿用第 1 版的故障照
    let mut second = submission(&fx, &device, "uuid-rotate-inherit-2", day, shift, now + chrono::Duration::seconds(30), &[item.as_str()]);
    if let Record::Submission { data, .. } = &mut second {
        data.version = 2;
        data.edit_reason = "补充说明".into();
    }
    fx.import(&second);
    let first_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-inherit-1'", [], |r| r.get(0)).expect("记录");
    let second_id: i64 = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid='uuid-rotate-inherit-2'", [], |r| r.get(0)).expect("记录");
    let (name, _) = photo_of(&fx, "fault", first_id);
    let inherited: i64 = fx.connection.query_row("SELECT fault_inherited FROM submission_items WHERE submission_id=? AND fault_files LIKE ?", rusqlite::params![second_id, format!("%{name}%")], |r| r.get(0)).expect("沿用");
    assert_eq!(inherited, 1, "第 2 版沿用了第 1 版的故障照");
    // 只看标红这一层：先把所有标红闭环、把事件关掉（钉在很久以前），再给第 2 版加一个待复核标红
    fx.connection.execute("UPDATE flags SET reviewed_at='2000-01-01T00:00:00+08:00', reviewer='测试', review_note='测试'", []).expect("闭环");
    fx.connection.execute("UPDATE abnormal_events SET state='closed', closed_at=opened_at", []).expect("关事件");
    add_flag(&fx, second_id, store::FLAG_EXIF_TIME, "测试");
    assert_eq!(photo_rotation::photo_hold(&fx.connection, &name, "fault", device.id, 30).expect("判断"), Hold::Indefinite("关联记录待复核"));
}
