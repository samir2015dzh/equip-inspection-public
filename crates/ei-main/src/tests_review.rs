//! #20 三期「标红复核分级协同、争议保留、照片轮换」测试（主系统，内网）。
//!
//! 覆盖：定级表（#11 第 3 条）、高危两级闭环、中/低危一级闭环（#11 裁定②）与部门抽查退回重开、同原因批量复核（≤200、混原因拒绝）、
//! 争议保留（标红与异常事件）、复核留痕只追加、照片到期轮换（业务规格 第 2 条：到期删原图、跳过未关闭事件与争议保留、
//! 事件关闭满 30 天后删、指纹保留、工作副本按年保留、孤儿文件清理）、只读 API 的复核字段、页面授权与当场提示。
//! 时间一律用厂区时区的显式时刻或从记录里取的日期推算，不依赖本机时区与当前钟点。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/review.rs、tests_t74/rotation.rs`）；本文件留下的用例照旧。

use crate::flag_review;
use crate::store;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use ei_core::calendar::factory_now;

/// 测试表单的 CSRF 口令（Cookie 与表单同值）。
const CSRF: &str = "abcdefabcdefabcdef";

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

/// 设备员复核闭环一条标红（页面动作），返回结果页。
fn pg_staff_review(fx: &PgFixture, flag_id: i64, note: &str) -> String {
    let form = format!("csrf_token={CSRF}&conclusion=现场误报&note={note}");
    pg_visit(fx, Some("staff_jj"), "POST", &format!("/flags/{flag_id}/review"), Some(&form), Some(CSRF)).1
}

/// 设备部门抽查一条标红（页面动作），返回结果页（「全部」视图，认可过的也看得到）。`seen` 是抽查表单随带的
/// 「页面上看到的那次结论」隐藏字段（[`pg_seen_fields`] 从页面取；空串 = 不带，按请求到达时库里的结论抽查）。
fn pg_spot_check(fx: &PgFixture, flag_id: i64, decision: &str, note: &str, seen: &str) -> String {
    let form = format!("csrf_token={CSRF}&show=all&decision={decision}&note={note}{seen}");
    pg_visit(fx, Some("dept_lead"), "POST", &format!("/flags/{flag_id}/spot-check"), Some(&form), Some(CSRF)).1
}

/// 从清单页里取某条标红的抽查表单随带的两个隐藏字段，拼成表单串（时刻里的加号按表单规矩编码成 %2B，与浏览器一致）。
fn pg_seen_fields(page: &str, flag_id: i64) -> String {
    let form = page.split(&format!("action=\"/flags/{flag_id}/spot-check")).nth(1).expect("这条有抽查表单");
    let form = form.split("</form>").next().expect("表单结束");
    let value_of = |name: &str| {
        let after = form.split(&format!("name=\"{name}\" value=\"")).nth(1).unwrap_or_else(|| panic!("抽查表单带 {name}"));
        after.split('"').next().expect("取值").replace('+', "%2B")
    };
    format!("&seen_reviewed_at={}&seen_spot_checked_at={}", value_of("seen_reviewed_at"), value_of("seen_spot_checked_at"))
}

/// 某条标红的复核留痕（按先后）：「阶段：原话」。
fn pg_review_trail(fx: &PgFixture, flag_id: i64) -> Vec<String> {
    fx.client().query("SELECT stage || '：' || note FROM flag_reviews WHERE flag_id=$1 ORDER BY id", &[&flag_id]).expect("留痕").iter().map(|row| row.get(0)).collect()
}

/// 工单 #78①：标红被设备部门抽查退回、设备员重新复核闭环后，要回到抽查清单、可以「抽查认可」；
/// 前一次退回在复核留痕里仍看得到（#11 第 3 条：每次复核动作留痕）。修复前：清单里没有这条，点认可被拒。
#[test]
fn t78_1_抽查退回后重新复核闭环_回到抽查清单可认可_前一次退回留痕仍在() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = pg_new_submission(&fx, "101-01", "uuid-t78-1-000001");
    let flag_id = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "退回重核测试");
    assert!(pg_staff_review(&fx, flag_id, "第一次核过").contains("已复核闭环"));
    assert!(pg_spot_check(&fx, flag_id, "reopen", "再看看", "").contains("已退回，重新进待复核清单"));
    assert!(pg_staff_review(&fx, flag_id, "第二次核过").contains("已复核闭环"));
    // 重新闭环的是一次新结论，还没人抽查过：回到抽查清单，带着新结论
    let (_, spot) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=spot", None, None);
    assert!(spot.contains("退回重核测试") && spot.contains("现场误报：第二次核过"), "重新闭环后回到抽查清单");
    // 认可成功，结果当场提示
    let body = pg_spot_check(&fx, flag_id, "accept", "看过可以", "");
    assert!(body.contains("101-01 照片拍摄时间异常：抽查认可"), "认可成功并当场提示");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={flag_id} AND reviewed_at IS NOT NULL AND spot_check_note='看过可以'")), 1);
    // 认可过的不再留在抽查清单里
    let (_, spot) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=spot", None, None);
    assert!(!spot.contains("退回重核测试"), "已认可的不再待抽查");
    // 复核留痕四条俱在：复核 → 退回 → 复核 → 认可
    assert_eq!(pg_review_trail(&fx, flag_id), ["事业部复核：现场误报：第一次核过", "部门抽查退回：再看看", "事业部复核：现场误报：第二次核过", "部门抽查认可：看过可以"]);
    let (_, all) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=all", None, None);
    assert!(all.contains("部门抽查退回 · ") && all.contains("：再看看") && all.contains("部门抽查认可 · "), "前一次退回在复核留痕里仍看得到");
}

/// 工单 #78①：抽查针对的是设备部门在页面上看到的那一次结论。打开页面之后这条被别人退回、设备员又重新复核（结论换了），
/// 或已被别人抽查认可，再点「抽查」不许落到没看过的新状态上：当场说明原因，结果页就是最新状态，看过再提交才成。
#[test]
fn t78_1_页面上看到的结论已被换掉或已被别人抽查_当场说明不抽查() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = pg_new_submission(&fx, "101-01", "uuid-t78-1-000002");
    let flag_id = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "旧页面测试");
    pg_staff_review(&fx, flag_id, "第一次核过");
    // 甲打开抽查清单，看到的是第一次结论
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=spot", None, None);
    let seen_first = pg_seen_fields(&page, flag_id);
    assert!(seen_first.contains("seen_reviewed_at=20") && seen_first.ends_with("seen_spot_checked_at="), "表单带着看到的那次结论：{seen_first}");
    // 这期间另一位退回，设备员重新复核——结论换了
    pg_spot_check(&fx, flag_id, "reopen", "再看看", "");
    // 退回后、重新复核前，甲拿着旧页面认可：结论已撤回，被拒
    let body = pg_spot_check(&fx, flag_id, "accept", "看过可以", &seen_first);
    assert!(body.contains("复核结论已被撤回") && body.contains("部门抽查退回：演示设备部门"), "退回后待复核：当场说明，退回意见给重新复核的人看得到");
    pg_staff_review(&fx, flag_id, "第二次核过");
    // 重新复核后，甲拿着旧页面认可：不许落到他没看过的第二次结论上
    let body = pg_spot_check(&fx, flag_id, "accept", "看过可以", &seen_first);
    assert!(body.contains("没有抽查：在你看到的那次结论之后，这条被退回并重新复核过，结论已经换了"), "当场说明原因");
    assert!(body.contains("现场误报：第二次核过"), "结果页就是最新状态");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={flag_id} AND reviewed_at IS NOT NULL AND spot_checked_at IS NULL")), 1, "第二次结论仍待抽查");
    assert_eq!(pg_review_trail(&fx, flag_id).len(), 3, "被拒的抽查不留痕");
    // 看过最新结论（结果页表单里带的是第二次结论）再认可：成
    let seen_second = pg_seen_fields(&body, flag_id);
    assert_ne!(seen_second, seen_first);
    assert!(pg_spot_check(&fx, flag_id, "accept", "看过可以", &seen_second).contains("：抽查认可"));
    // 乙还停在「未抽查」时的页面，想退回：先告诉他刚被别人认可了；看过仍要退回，再提交一次（已认可的只给「退回重核」）
    let body = pg_spot_check(&fx, flag_id, "reopen", "还是不对", &seen_second);
    assert!(body.contains("没有抽查：这次复核结论刚被别人抽查认可了") && body.contains("部门抽查认可：演示设备部门"), "当场说明并看得到是谁认可的");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={flag_id} AND reviewed_at IS NOT NULL")), 1, "没有退回");
    let accepted_form = body.split(&format!("action=\"/flags/{flag_id}/spot-check")).nth(1).expect("已认可的仍可退回").split("</form>").next().expect("表单");
    assert!(!accepted_form.contains("value=\"accept\"") && accepted_form.contains("value=\"reopen\""), "已认可的不再给「抽查认可」");
    assert!(pg_spot_check(&fx, flag_id, "reopen", "还是不对", &pg_seen_fields(&body, flag_id)).contains("已退回，重新进待复核清单"));
    assert_eq!(pg_review_trail(&fx, flag_id).last().map(String::as_str), Some("部门抽查退回：还是不对"));
}

/// 工单 #78① 同一个毛病的另一条路：抽查认可之后，这个班的记录被改回正常，已复核的标红按 #4 第 9 条重置、重新进待复核；
/// 设备员重新复核闭环的是一次新结论，上一次结论的认可不许挂在它上面——要回到抽查清单。
#[test]
fn t78_1_认可后复核被重置_重新闭环的是新结论_回到抽查清单() {
    let Some(fx) = pg_fixture() else { return };
    let submission_id = pg_new_submission(&fx, "101-01", "uuid-t78-1-000003");
    let flag_id = pg_add_flag(&fx, submission_id, store::FLAG_EXIF_TIME, "重置测试");
    pg_staff_review(&fx, flag_id, "第一次核过");
    assert!(pg_spot_check(&fx, flag_id, "accept", "看过可以", "").contains("：抽查认可"));
    // 复核重置（与摆渡导入「异常改回正常」的版本入账时走的是同一个函数）
    let (device_id, biz_date, shift_key): (i64, String, String) = {
        let row = fx.client().query_one("SELECT device_id, biz_date, shift_key FROM submissions WHERE id=$1", &[&submission_id]).expect("记录");
        (row.get(0), row.get(1), row.get(2))
    };
    let shift = ei_core::calendar::Shift::from_key(&shift_key).expect("班次");
    crate::pg::write_tx(&mut fx.client(), "复核重置", |tx| {
        crate::pg::lock_device(tx, device_id)?;
        crate::ferry_import::pg::reset_shift_review(tx, device_id, &biz_date, shift, submission_id, "测试项 由异常改回正常")
    })
    .expect("重置");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE id={flag_id} AND reviewed_at IS NULL")), 1, "重置后重新待复核");
    pg_staff_review(&fx, flag_id, "第二次核过");
    let (_, spot) = pg_visit(&fx, Some("dept_lead"), "GET", "/flags?show=spot", None, None);
    assert!(spot.contains("现场误报：第二次核过") && !spot.contains("部门抽查认可：演示设备部门"), "新结论待抽查，上一次的认可不挂在它上面");
    assert!(pg_review_trail(&fx, flag_id).contains(&"部门抽查认可：看过可以".to_string()), "上一次的认可仍在留痕里");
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

// ---------------------------------------------------------------------------------------------
// 照片到期轮换
// ---------------------------------------------------------------------------------------------
