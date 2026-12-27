//! 工单 #74①：标红复核的分级闭环与各种拒绝情形（业务规格 #11 第 3 条定级表、#11 裁定②、#20 三期）。
//!
//! 现行版原先只有并发、页面和对拍用例；这里对着复核入口直接断言——工单点名的四处都在这里：
//! 没写复核结论被拒、只有设备部门能终核、批量上限 200 条、低危/中危与高危的分级闭环。

use crate::flag_review::pg::{self as review, ReviewError};
use crate::flag_review::{self, BATCH_REVIEW_MAX, Flag};
use crate::identity::{ROLE_ADMIN, ROLE_DEPARTMENT, ROLE_DIVISION_STAFF};
use crate::pg::write_tx;
use crate::store;
use crate::tests::{pg_api_get, pg_issue};
use crate::tests_pgweb::{PgFixture, pg_fixture, pg_submission};
use axum::http::StatusCode;
use ei_core::calendar::{factory_now, shift_of};

/// 导入一条当班提交，返回记录编号。
fn new_submission(fx: &PgFixture, code: &str, uuid: &str) -> i64 {
    let device = fx.device(code);
    let now = factory_now();
    let (on, shift) = shift_of(&now);
    fx.import(&pg_submission(fx, &device, uuid, on, shift, now, &[]));
    fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("记录").get(0)
}

/// 给一条记录加一个标红，返回标红编号。
fn add_flag(fx: &PgFixture, submission_id: i64, kind: &str, detail: &str) -> i64 {
    let mut client = fx.client();
    let device_id: i64 = client.query_one("SELECT device_id FROM submissions WHERE id=$1", &[&submission_id]).expect("设备").get(0);
    write_tx(&mut client, "加标红", |tx| {
        store::pg::add_flag(tx, submission_id, device_id, kind, detail)?;
        Ok(tx.query_one("SELECT MAX(id) FROM flags WHERE submission_id=$1", &[&submission_id])?.get(0))
    })
    .expect("标红")
}

fn flag(fx: &PgFixture, flag_id: i64) -> Flag {
    review::load_flag(&mut fx.client(), flag_id).expect("查").expect("有")
}

/// 单条复核（批量条数记 1）。
fn review_one(fx: &PgFixture, flag: &Flag, role: &str, actor: &str, note: &str) -> anyhow::Result<&'static str> {
    write_tx(&mut fx.client(), "复核", |tx| review::review(tx, flag, role, actor, note, 1).map_err(anyhow::Error::from))
}

fn review_batch(fx: &PgFixture, flags: &[Flag], note: &str) -> anyhow::Result<flag_review::BatchOutcome> {
    write_tx(&mut fx.client(), "批量复核", |tx| review::review_batch(tx, flags, ROLE_DIVISION_STAFF, "设备员甲", note).map_err(anyhow::Error::from))
}

fn spot_check(fx: &PgFixture, flag: &Flag, actor: &str, role: &str, accepted: bool, note: &str) -> anyhow::Result<&'static str> {
    write_tx(&mut fx.client(), "抽查", |tx| review::spot_check(tx, flag, actor, role, accepted, note).map_err(anyhow::Error::from))
}

/// 应被业务规则拒绝：取出当场提示的原话。
fn refused<T: std::fmt::Debug>(result: anyhow::Result<T>) -> String {
    match result {
        Err(error) => match error.downcast_ref::<ReviewError>() {
            Some(ReviewError::Refused(text)) => text.clone(),
            _ => panic!("应被业务规则拒绝，实际是别的错误：{error:#}"),
        },
        Ok(value) => panic!("应被拒绝，实际成功：{value:?}"),
    }
}

fn reviews_of(fx: &PgFixture, flag_id: i64) -> i64 {
    fx.count(&format!("SELECT COUNT(*) FROM flag_reviews WHERE flag_id={flag_id}"))
}

/// #11 第 3 条定级表：每种标红产生时即定级（未列明的新种类按中危）；定级结果写进标红。
#[test]
fn 定级表_产生时即定级() {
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
    // 产生时即写进标红的风险等级
    let Some(fx) = pg_fixture() else { return };
    let submission_id = new_submission(&fx, "101-01", "uuid-t74-risk-000001");
    for (kind, detail, risk) in [(FLAG_DUPLICATE_PHOTO, "文件哈希完全一致：测试", "high"), (FLAG_EXIF_TIME, "测试", "medium"), (FLAG_PLATE_UNREADABLE, "测试", "low")] {
        assert_eq!(flag(&fx, add_flag(&fx, submission_id, kind, detail)).risk, risk, "{kind}");
    }
}

/// #11 第 3 条：高危标红两级闭环——事业部设备员只能初核（初核后仍未闭环、不能再核）；复核结论必填；
/// 只有设备部门与事业部设备员能复核；设备部门终核才闭环（也可不等初核直接终核）；闭环后不能再复核；高危不走抽查。
#[test]
fn 高危两级闭环_设备员只能初核_部门终核才闭环() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = new_submission(&fx, "101-01", "uuid-t74-high-000001");
    let id = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试");
    assert_eq!(review_one(&fx, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：已核对").expect("初核"), flag_review::STAGE_STAFF_FIRST);
    let after = flag(&fx, id);
    assert!(after.reviewed_at.is_none() && after.staff_reviewed_at.is_some(), "初核后仍未闭环");
    assert_eq!(flag_review::stage_text(&after.risk, after.reviewed_at.as_deref(), after.staff_reviewed_at.as_deref()), "待部门终核");
    assert!(refused(review_one(&fx, &after, ROLE_DIVISION_STAFF, "设备员乙", "再核")).contains("等设备部门终核"), "设备员不能终核");
    assert!(refused(review_one(&fx, &after, ROLE_DEPARTMENT, "部门", "  ")).contains("请写一句复核结论"), "复核结论必填");
    assert!(refused(review_one(&fx, &after, ROLE_ADMIN, "管理员", "看看")).contains("只有设备部门与事业部设备员"), "别的角色不能复核");
    assert!(flag(&fx, id).reviewed_at.is_none() && reviews_of(&fx, id) == 1, "被拒的复核什么都不改");
    assert_eq!(review_one(&fx, &after, ROLE_DEPARTMENT, "部门", "确认造假：同一张旧图").expect("终核"), flag_review::STAGE_DEPT_FINAL);
    let closed = flag(&fx, id);
    assert!(closed.reviewed_at.is_some(), "部门终核即闭环");
    assert!(refused(review_one(&fx, &closed, ROLE_DEPARTMENT, "部门", "再来")).contains("已经复核闭环"));
    assert!(refused(spot_check(&fx, &closed, "部门", ROLE_DEPARTMENT, true, "抽")).contains("低危/中危"), "高危不走抽查");
    let stages: Vec<String> = review::review_history(&mut fx.client(), id).expect("留痕").into_iter().map(|s| s.stage).collect();
    assert_eq!(stages, vec![flag_review::STAGE_STAFF_FIRST, flag_review::STAGE_DEPT_FINAL]);
    // 设备部门也可不等初核直接终核
    let direct = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试二");
    assert_eq!(review_one(&fx, &flag(&fx, direct), ROLE_DEPARTMENT, "部门", "确认造假").expect("直接终核"), flag_review::STAGE_DEPT_FINAL);
}

/// #11 裁定②：中危、低危标红由事业部设备员复核即闭环；设备部门可抽查——抽查由设备部门做、抽查意见必填，
/// 认可不改闭环状态，退回即重新进待复核、可再复核；每一步逐次留痕，留痕只追加（改不了、删不掉）。
#[test]
fn 中低危设备员复核即闭环_部门抽查认可或退回重开() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = new_submission(&fx, "101-01", "uuid-t74-medium-00001");
    let mut medium_flag = 0;
    for (kind, expect_risk) in [(store::FLAG_EXIF_TIME, "medium"), (store::FLAG_PLATE_UNREADABLE, "low")] {
        let id = add_flag(&fx, submission_id, kind, "测试");
        assert_eq!(flag(&fx, id).risk, expect_risk);
        assert_eq!(review_one(&fx, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报").expect("复核"), flag_review::STAGE_STAFF_CLOSE, "设备员复核即闭环");
        assert!(flag(&fx, id).reviewed_at.is_some());
        if kind == store::FLAG_EXIF_TIME {
            medium_flag = id;
        }
    }
    let id = medium_flag;
    assert!(refused(spot_check(&fx, &flag(&fx, id), "设备员甲", ROLE_DIVISION_STAFF, true, "抽")).contains("设备部门"), "抽查由设备部门做");
    assert!(refused(spot_check(&fx, &flag(&fx, id), "部门", ROLE_DEPARTMENT, true, "")).contains("抽查意见"), "抽查意见必填");
    assert_eq!(spot_check(&fx, &flag(&fx, id), "部门", ROLE_DEPARTMENT, true, "认可").expect("认可"), flag_review::STAGE_SPOT_OK);
    assert!(flag(&fx, id).reviewed_at.is_some(), "认可不改闭环状态");
    assert_eq!(spot_check(&fx, &flag(&fx, id), "部门", ROLE_DEPARTMENT, false, "照片看不清，重核").expect("退回"), flag_review::STAGE_SPOT_REOPEN);
    assert!(flag(&fx, id).reviewed_at.is_none(), "退回即重新进待复核");
    assert_eq!(reviews_of(&fx, id), 3, "复核、抽查认可、抽查退回逐次留痕");
    review_one(&fx, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：重核无误").expect("退回后可再复核");
    assert_eq!(reviews_of(&fx, id), 4);
    // 只追加：复核留痕改不了、删不掉
    fx.client().execute("UPDATE flag_reviews SET note='改' WHERE flag_id=$1", &[&id]).expect_err("留痕不许改");
    fx.client().execute("DELETE FROM flag_reviews WHERE flag_id=$1", &[&id]).expect_err("留痕不许删");
    assert_eq!(reviews_of(&fx, id), 4);
}

/// #20 三期批量复核：一次最多 200 条，超了整批不动；只许同一原因；没勾选被拒；批里已处理过的逐条跳过；
/// 批量留痕记下这一批的条数；高危的批量只是批量初核、不闭环。
#[test]
fn 同原因批量复核_上限200_混原因拒绝_已处理的逐条跳过() {
    const HIGH_RISK_BATCH: usize = 3;
    let Some(fx) = pg_fixture() else { return };
    let submission_id = new_submission(&fx, "101-01", "uuid-t74-batch-000001");
    // 比上限多一条
    let ids: Vec<i64> = (0..=BATCH_REVIEW_MAX).map(|index| add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, &format!("第 {index} 条"))).collect();
    let all: Vec<Flag> = ids.iter().map(|id| flag(&fx, *id)).collect();
    assert!(refused(review_batch(&fx, &all, "现场误报")).contains(&format!("一次最多批量复核 {BATCH_REVIEW_MAX} 条")));
    assert_eq!(fx.count("SELECT COUNT(*) FROM flags WHERE reviewed_at IS NOT NULL"), 0, "超上限整批不动");
    assert_eq!(fx.count("SELECT COUNT(*) FROM flag_reviews"), 0);
    let other = add_flag(&fx, submission_id, store::FLAG_BEYOND_GUARD, "护栏外");
    assert!(refused(review_batch(&fx, &[flag(&fx, ids[0]), flag(&fx, other)], "现场误报")).contains("同一原因"));
    assert!(refused(review_batch(&fx, &[], "现场误报")).contains("没有勾选"));
    assert!(refused(review_batch(&fx, &all[..2], " ")).contains("请写一句复核结论"), "批量同样要写复核结论");
    // 正好 200 条同原因：其中一条先单独闭环，批量时跳过它
    review_one(&fx, &flag(&fx, ids[0]), ROLE_DIVISION_STAFF, "设备员甲", "现场误报").expect("单条");
    let batch: Vec<Flag> = ids[..BATCH_REVIEW_MAX].iter().map(|id| flag(&fx, *id)).collect();
    let outcome = review_batch(&fx, &batch, "现场误报：批量").expect("批量");
    assert_eq!(outcome.counts, vec![(flag_review::STAGE_STAFF_CLOSE, BATCH_REVIEW_MAX - 1)]);
    assert_eq!(outcome.skipped.len(), 1);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flag_reviews WHERE batch_size={BATCH_REVIEW_MAX}")), (BATCH_REVIEW_MAX - 1) as i64, "批量留痕记批量条数");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={} AND reviewed_at IS NULL", ids[BATCH_REVIEW_MAX])), 1, "没勾选的那条不动");
    // 高危的批量只是批量初核
    let highs: Vec<Flag> = (0..HIGH_RISK_BATCH).map(|_| add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "高危")).map(|id| flag(&fx, id)).collect();
    let outcome = review_batch(&fx, &highs, "现场误报").expect("批量初核");
    assert_eq!(outcome.counts, vec![(flag_review::STAGE_STAFF_FIRST, HIGH_RISK_BATCH)]);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE kind='{}' AND reviewed_at IS NULL", store::FLAG_ABNORMAL_TO_NORMAL)), HIGH_RISK_BATCH as i64);
}

/// #20 三期只读 API：标红清单给出争议保留标记与两级复核字段（初核人、初核结论、初核时刻；终核后的复核人与闭环状态）。
#[test]
fn 只读api_flags_给出争议保留与两级复核字段() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = new_submission(&fx, "101-01", "uuid-t74-api-0000001");
    let id = add_flag(&fx, submission_id, store::FLAG_ABNORMAL_TO_NORMAL, "测试");
    review_one(&fx, &flag(&fx, id), ROLE_DIVISION_STAFF, "设备员甲", "现场误报：初核").expect("初核");
    write_tx(&mut fx.client(), "争议保留", |tx| review::set_flag_dispute(tx, &flag(&fx, id), true, "设备员甲", "申诉中").map_err(anyhow::Error::from)).expect("争议保留");
    let (_, token) = pg_issue(&fx, &["lists"], None);
    let row_of = |path: &str| {
        let (status, body) = pg_api_get(&fx, path, Some(&token));
        assert_eq!(status, StatusCode::OK, "{body}");
        body["data"].as_array().expect("数组").iter().find(|r| r["id"] == id).expect("这条").clone()
    };
    let row = row_of("/flags");
    assert_eq!(row["dispute_hold"], true);
    assert_eq!(row["review_stage"], "待部门终核");
    assert_eq!(row["staff_reviewer"], "设备员甲");
    assert_eq!(row["staff_review_note"], "现场误报：初核");
    assert!(row["staff_reviewed_at"].is_string() && row["reviewed_at"].is_null());
    review_one(&fx, &flag(&fx, id), ROLE_DEPARTMENT, "部门", "确认造假").expect("终核");
    let row = row_of("/flags?state=all");
    assert_eq!(row["review_stage"], "已闭环");
    assert_eq!(row["reviewer"], "部门");
}
