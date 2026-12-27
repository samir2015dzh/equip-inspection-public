//! #20 三期「点检月汇总包、封账与期后修订」测试（业务规格 第 7、10 条，#4 第 2 条⑥、第 5 条，#15）。
//!
//! 覆盖：汇总包内容（矩阵/统计/异常清单/说明页关键格，与页面同源）、21 日 06:00 自动生成时机与停机补出、版本递增与并发去重、
//! 封账判定、期后调整与修订版（只计入说明页列出的调整）、写锁不长占（只读段不占写锁、写库在存盘之后）、存盘失败不写库不留残件、
//! 期后修订单（原因必填、只追加留痕）、页面授权与下载记审计、备份包含汇总包目录且恢复回到备份点；
//! #24：封账版等摆渡数据到齐（水位线、断流补判、冻结追上）再出、页面与手动补出同口径，封账后才冻结的漏检出修订版。
//! 时间一律用厂区时区的显式时刻，不依赖本机时区与当前钟点；业务日期取「去年同期」那个早已封账的点检月，
//! 跟着此刻走、不写死日历日期（工单 #81①，见 [`BUSINESS_MONTHS_BACK`]）。
//!
//! 工单 #74：原先直接在旧 SQLite 版上测业务规则的用例已删，等价用例写在现行版上（`tests_t74/monthly.rs`）；本文件留下的用例照旧。

use crate::monthly_package;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use chrono::{Datelike, Duration, Months, NaiveDate, NaiveTime};
use ei_core::calendar::{InspectionMonth, Shift, at, factory_now, inspection_month_of, shift_times};

/// 业务月离此刻多少个点检月（工单 #81①，做法同 #80：与夹具用同一个钟，不写死日历日期）。
///
/// 为什么不能写死：`seed_record` 把设备建档时间推到「此刻往前 [`DEVICE_BACKDATE_DAYS`] 天」，判定引擎不认建档之前就结束的班次。
/// 业务月原先写死 2026 年 1 月，真实时钟走过「业务月 + 800 天」（2028 年 3 月底）之后，设备变成晚于业务月才建档，
/// 业务月里再也造不出漏检，靠漏检数断言的几条用例必红。改成跟着此刻走：业务月 = 此刻所在点检月往前数 12 个点检月
/// （去年同期），立单当天（2026-12-23）算出来正好还是原先写死的 2026 年 1 月（`同源时钟推出的业务月_立单当天就是原先写死的2026年1月` 守着）。
///
/// 12 这个数两头都有余量：
///   - 不能太近（至少隔一个完整点检月）：有的用例走真实此刻（摆渡导入判是否封账、网页请求），业务月必须早已封账
///     （业务规格 第 7 条：下一点检月首日 06:00 封账）；手动补出那条还要求业务月末日早于漏检冻结回看窗口
///     （`ledger::FREEZE_LOOKBACK_DAYS`，7 天），否则封账版要先等冻结追上；
///   - 不能太远：整个业务月要晚于设备建档。12 个点检月前的月首离此刻最多 13 个月出头（不到 430 天），远小于 800 天。
const BUSINESS_MONTHS_BACK: u32 = 12;

/// `seed_record` 把设备建档时间往前推的天数（判漏检用：建档前已结束的班次不算应检）。
const DEVICE_BACKDATE_DAYS: i64 = 800;

/// today 所在点检月往前数 [`BUSINESS_MONTHS_BACK`] 个点检月（不碰时钟，便于用显式日期验证）。
/// 点检月末日恒为 20 日（业务规格 第 10 条），按月往前推不会遇到「那个月没有这一天」。
fn business_month_as_of(today: NaiveDate) -> InspectionMonth {
    let this_month_last_day = inspection_month_of(today).last_day;
    inspection_month_of(this_month_last_day.checked_sub_months(Months::new(BUSINESS_MONTHS_BACK)).expect("合法日期"))
}

/// 业务月：早已封账的点检月，由此刻推出（见 [`BUSINESS_MONTHS_BACK`]）。整个测试进程只取一次此刻、之后一直沿用，
/// 一条用例里前后几次取到的是同一个月（哪怕恰好跑在 21 日零点前后）。
fn business_month() -> InspectionMonth {
    static MONTH: std::sync::OnceLock<InspectionMonth> = std::sync::OnceLock::new();
    *MONTH.get_or_init(|| business_month_as_of(factory_now().date_naive()))
}

/// 业务日期：业务月截止月的 10 日（原先写死的 2026-01-10 就是 2026 年 1 月这个点检月的这一天）。
fn business_day() -> NaiveDate {
    business_month().last_day.with_day(10).expect("每个月都有 10 日")
}

/// 业务月封账版汇总包应有的文件名：点检月汇总_<截止月 YYYY-MM>（<首日 MMDD>-<末日 MMDD>）.xlsx，
/// 如 2026 年 1 月是「点检月汇总_2026-01（1221-0120）.xlsx」。断言用：按命名规则在测试里另写一遍，
/// 不调产品代码的 `monthly_package_filename`（那样成了自己比自己）。
fn sealed_package_name(month: &InspectionMonth) -> String {
    format!("点检月汇总_{}（{}-{}）.xlsx", month.last_day.format("%Y-%m"), month.first_day.format("%m%d"), month.last_day.format("%m%d"))
}

/// 业务月截止月的短标签（下载网址里用），如「2026-01」。
fn business_month_key() -> String {
    business_month().last_day.format("%Y-%m").to_string()
}

/// 同 [`seed_record`]（PostgreSQL 夹具版，网页用例用）。
fn pg_seed_record(fx: &PgFixture, uuid: &str, first_abnormal: bool) -> (i64, i64) {
    let device = fx.backdate(&fx.device("101-01"), DEVICE_BACKDATE_DAYS);
    let first = pg_first_item_name(fx, &device);
    let received = shift_times(business_day(), Shift::Early).starts_at + Duration::minutes(10);
    let abnormal: Vec<&str> = if first_abnormal { vec![first.as_str()] } else { Vec::new() };
    fx.import(&pg_submission(fx, &device, uuid, business_day(), Shift::Early, received, &abnormal));
    let id = fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("已入账").get(0);
    (device.id, id)
}

/// 工单 #81①：业务月由时钟推出之后，立单当天的取值与原先写死的完全一样（断言口径没有变），
/// 时钟走到 2028 年以后业务月跟着往后走、始终落在设备建档（此刻往前 800 天）之后。用显式日期验证，不依赖真实此刻。
#[test]
fn 同源时钟推出的业务月_立单当天就是原先写死的2026年1月_往后始终晚于设备建档() {
    let day = |year: i32, month: u32, day: u32| NaiveDate::from_ymd_opt(year, month, day).expect("日期");
    // 立单当天：与原先写死的业务月、文件名逐字相同
    let on_ticket_day = business_month_as_of(day(2026, 12, 23));
    assert_eq!((on_ticket_day.first_day, on_ticket_day.last_day), (day(2025, 12, 21), day(2026, 1, 20)));
    assert_eq!(sealed_package_name(&on_ticket_day), "点检月汇总_2026-01（1221-0120）.xlsx");
    // 21 日跨点检月：20 日还在上一个点检月
    assert_eq!(business_month_as_of(day(2026, 12, 20)).last_day, day(2025, 12, 20));
    assert_eq!(business_month_as_of(day(2026, 12, 21)).last_day, day(2026, 1, 20));
    // 2026-12-23 起逐日走十年：业务月早已封账、月末早于冻结回看窗口，并且整个月晚于设备建档
    let mut today = day(2026, 12, 23);
    while today < day(2036, 12, 23) {
        let month = business_month_as_of(today);
        assert_eq!((month.first_day.day(), month.last_day.day()), (21, 20), "{today}");
        assert!(month.last_day + Duration::days(crate::ledger::FREEZE_LOOKBACK_DAYS) < today, "{today}：业务月末日早于冻结回看窗口");
        assert!(month.first_day > today - Duration::days(DEVICE_BACKDATE_DAYS), "{today}：业务月晚于设备建档");
        today += Duration::days(1);
    }
}

#[test]
fn 页面_权限_手动补出口径_下载先记审计_期后修订单无权403不存在404() {
    let Some(fx) = pg_fixture() else { return };
    let (_, record_id) = pg_seed_record(&fx, "uuid-monthly-page-1", false);
    let cookie = "abcdefabcdefabcdef";
    assert_eq!(pg_visit(&fx, Some("staff_jj"), "GET", "/monthly", None, None).0, StatusCode::FORBIDDEN, "事业部设备员没有汇总包权限");
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/monthly", None, None);
    assert!(status == StatusCode::OK && page.contains("还没有汇总包"));
    // 未封账的点检月（今天所在）不出包（汇总包 = 封账归档件）
    let today = ei_core::calendar::factory_now().date_naive();
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&format!("date={today}&csrf_token={cookie}")), Some(cookie));
    assert!(body.contains("还没封账"), "{}", body.chars().take(300).collect::<String>());
    // 补出是后台报表任务（#43 第 5 条）：发起跳到任务页，后台做完任务页显示结论
    let form = format!("date={}&csrf_token={cookie}", business_day());
    let (_, body) = crate::tests_pgweb::pg_report_job(&fx, "dept_lead", "POST", "/monthly", Some(&form), Some(cookie)).expect("登记补出任务");
    let package_name = sealed_package_name(&business_month());
    assert!(body.contains(&format!("已生成 {package_name}（v1）")), "{}", body.chars().take(600).collect::<String>());
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&format!("date={}&csrf_token={cookie}", business_day())), Some(cookie));
    assert!(body.contains("已是最新版 v1"), "没有新的期后调整不重复出");
    // 下载：先记导出审计再交文件
    let before = fx.count("SELECT COUNT(*) FROM export_audit WHERE kind='点检月汇总包下载'");
    let (status, file) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/monthly/download/{}?version=1", business_month_key()), None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(file.starts_with("PK"), "xlsx 文件");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM export_audit WHERE kind='点检月汇总包下载' AND filename='{package_name}'")), before + 1);
    assert_eq!(
        pg_visit(&fx, Some("dept_lead"), "GET", &format!("/monthly/download/{}?version=7", business_month_key()), None, None).0,
        StatusCode::NOT_FOUND
    );
    // 期后修订单页：其他事业部设备员 404（越权一律 404）；设备员没有修订权限 403；设备部门可提交
    assert_eq!(pg_visit(&fx, Some("staff_zp"), "GET", &format!("/records/{record_id}/revise"), None, None).0, StatusCode::FORBIDDEN);
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", &format!("/records/{record_id}/revise"), None, None);
    assert!(status == StatusCode::OK && page.contains("提交期后修订单"), "{}", page.chars().take(300).collect::<String>());
    let item_id: i64 =
        fx.client().query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 ORDER BY id LIMIT 1", &[&record_id]).expect("项").get(0);
    let form = format!("status_{item_id}=abnormal&reason=&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/records/{record_id}/revise"), Some(&form), Some(cookie));
    assert!(body.contains("未修订") && body.contains("原因"), "原因必填，当场提示");
    let form = format!("status_{item_id}=abnormal&note_{item_id}=leak&reason=checked&csrf_token={cookie}");
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/records/{record_id}/revise"), Some(&form), Some(cookie));
    assert!(body.contains("已生效"), "{}", body.chars().take(400).collect::<String>());
    // 以已被取代的旧版为底再提交一次（页面点了两次）：锁下重读底版已不是当前版，被拒，不多生成版本
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", &format!("/records/{record_id}/revise"), Some(&form), Some(cookie));
    assert!(body.contains("未修订") && body.contains("当前版"), "{}", body.chars().take(400).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_revisions"), 1);
    let (_, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/monthly", None, None);
    assert!(page.contains("有期后调整，修订版生成中") && page.contains("期后修订单"), "列表显示期后调整与待出修订版");
    let missing = 999_999;
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", &format!("/records/{missing}/revise"), None, None).0, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------------------------
// #24：封账版等摆渡数据到齐；封账后才冻结的漏检出修订版
// ---------------------------------------------------------------------------------------------

/// now 时最近一个已封账的点检月（工单 #98）：封账在下一点检月首日（21 日）06:00，21 日 00:00–06:00 这段时间里
/// 「上一点检月」已经翻篇、却还没封账，最近封账的是再往前一个月。
fn latest_sealed_month(now: &ei_core::calendar::FactoryTime) -> InspectionMonth {
    let previous = monthly_package::previous_inspection_month(now.date_naive());
    if *now >= at(previous.last_day + Duration::days(1), NaiveTime::from_hms_opt(6, 0, 0).expect("合法钟点")) {
        previous
    } else {
        monthly_package::previous_inspection_month(previous.first_day)
    }
}

/// 上面的取月规则在 21 日凌晨前后的取值，用显式时刻验证，不依赖真实此刻。
#[test]
fn 最近已封账的点检月_21日六点前是再往前一个月() {
    let last_day = |month: u32, day: u32, hour: u32, minute: u32| {
        let day = NaiveDate::from_ymd_opt(2027, month, day).expect("日期");
        latest_sealed_month(&at(day, NaiveTime::from_hms_opt(hour, minute, 0).expect("钟点"))).last_day.to_string()
    };
    assert_eq!(last_day(1, 20, 23, 59), "2026-12-20");
    assert_eq!(last_day(1, 21, 0, 0), "2026-12-20", "1 月的点检月刚结束、还没封账");
    assert_eq!(last_day(1, 21, 5, 59), "2026-12-20");
    assert_eq!(last_day(1, 21, 6, 0), "2027-01-20", "六点封账");
}

/// 工单 #98：网页走真实此刻，21 日 00:00–06:00 之间上一点检月还没封账，原来这条用例每月 21 日凌晨必红。
/// 现在两种情况各按页面当时该有的样子断言：封了账，页面说明在等什么；没封账，页面不能说在等、手动补出要说明还没封账。
/// 「已封账、等摆渡，手动补出也不出」用最近一个已封账的点检月验证，什么时候跑都成立。
#[test]
fn 页面_上一点检月封账版等摆渡时显示在等什么_手动补出也不出() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    let now = factory_now();
    let (previous, sealed) = (monthly_package::previous_inspection_month(now.date_naive()), latest_sealed_month(&now));
    // 水位线停在最近已封账那个点检月的首日：最后一班的数据还没摆渡过来
    let watermark = ei_core::calendar::moment_text(&at(sealed.first_day, NaiveTime::MIN));
    let payload = serde_json::json!({"sent_at": watermark, "watermark": watermark, "unpacked_records": 0});
    crate::pg::write_tx(&mut fx.client(), "记心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &payload)).expect("记心跳");
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/monthly", None, None);
    assert_eq!(status, StatusCode::OK);
    if sealed == previous {
        assert!(page.contains("封账版等摆渡数据到齐后自动生成") && page.contains("摆渡数据还没到齐"), "{}", page.chars().take(600).collect::<String>());
    } else {
        assert!(!page.contains("封账版等摆渡数据到齐后自动生成"), "上一点检月还没封账，不能说封账版在等摆渡");
        let form = format!("date={}&csrf_token={cookie}", previous.last_day);
        let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&form), Some(cookie));
        assert!(body.contains("还没封账"), "{}", body.chars().take(600).collect::<String>());
    }
    let form = format!("date={}&csrf_token={cookie}", sealed.last_day);
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&form), Some(cookie));
    assert!(body.contains("的封账版要等摆渡数据到齐才出"), "{}", body.chars().take(600).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 0, "没出包");
}
