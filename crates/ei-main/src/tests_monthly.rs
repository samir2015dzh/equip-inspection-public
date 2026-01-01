//! #20 三期「点检月汇总包、封账与期后修订」测试（业务规格 第 7、10 条，#4 第 2 条⑥、第 5 条，#15）。
//!
//! 覆盖：汇总包内容（矩阵/统计/异常清单/说明页关键格，与页面同源）、21 日 06:00 自动生成时机与停机补出、版本递增与并发去重、
//! 封账判定、期后调整与修订版（只计入说明页列出的调整）、写锁不长占（只读段不占写锁、写库在存盘之后）、存盘失败不写库不留残件、
//! 期后修订单（原因必填、只追加留痕）、页面授权与下载记审计、备份包含汇总包目录且恢复回到备份点；
//! #24：封账版等摆渡数据到齐（水位线、断流补判、冻结追上）再出、页面与手动补出同口径，封账后才冻结的漏检出修订版。
//! 时间一律用厂区时区的显式时刻，不依赖本机时区与当前钟点；业务日期取 2026 年 1 月（早已封账的点检月）。

use crate::monthly_package::{
    self, ACTOR_AUTO_SEAL, RevisionError, WantedItem, commit_package, ensure_previous_month_package, generate_monthly_package, is_month_sealed,
    month_sealed_at, prepare_package, record_month_change,
};
use crate::tests::{Fixture, ferry_in, first_item_name, fixture, submission};
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission, pg_visit};
use axum::http::StatusCode;
use calamine::{Data, Range, Reader};
use chrono::{Duration, NaiveDate, NaiveTime};
use ei_core::calendar::{FactoryTime, InspectionMonth, Shift, at, inspection_month_of, shift_times};
use ei_core::item_rules::Status;
use std::collections::HashMap;

/// 业务日期：2026-01-10，所在点检月 2025-12-21 ~ 2026-01-20，封账时刻 2026-01-21 06:00。
fn business_day() -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 1, 10).expect("日期")
}

fn business_month() -> InspectionMonth {
    inspection_month_of(business_day())
}

/// 封账之后一小时（显式时刻）。
fn after_seal() -> FactoryTime {
    month_sealed_at(&business_month()) + Duration::hours(1)
}

/// 101-01 建档前推到业务月之前，并在业务日早班导入一条记录（first_abnormal：第一项判异常）。返回（设备编号主键, 记录编号）。
fn seed_record(fx: &Fixture, uuid: &str, first_abnormal: bool) -> (i64, i64) {
    let device = fx.backdate(&fx.device("101-01"), 800);
    let first = first_item_name(fx, &device);
    let received = shift_times(business_day(), Shift::Early).starts_at + Duration::minutes(10);
    let abnormal: Vec<&str> = if first_abnormal { vec![first.as_str()] } else { Vec::new() };
    fx.import(&submission(fx, &device, uuid, business_day(), Shift::Early, received, &abnormal));
    let id = fx.connection.query_row("SELECT id FROM submissions WHERE submission_uuid=?", [uuid], |r| r.get(0)).expect("已入账");
    (device.id, id)
}

/// 同 [`seed_record`]（PostgreSQL 夹具版，网页用例用）。
fn pg_seed_record(fx: &PgFixture, uuid: &str, first_abnormal: bool) -> (i64, i64) {
    let device = fx.backdate(&fx.device("101-01"), 800);
    let first = pg_first_item_name(fx, &device);
    let received = shift_times(business_day(), Shift::Early).starts_at + Duration::minutes(10);
    let abnormal: Vec<&str> = if first_abnormal { vec![first.as_str()] } else { Vec::new() };
    fx.import(&pg_submission(fx, &device, uuid, business_day(), Shift::Early, received, &abnormal));
    let id = fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("已入账").get(0);
    (device.id, id)
}

fn open_book(fx: &Fixture, filename: &str) -> calamine::Sheets<std::io::BufReader<std::fs::File>> {
    calamine::open_workbook_auto(monthly_package::monthly_dir(&fx.config).join(filename)).expect("能打开汇总包")
}

fn cell(range: &Range<Data>, row: u32, column: u32) -> String {
    range.get_value((row, column)).map(|d| d.to_string()).unwrap_or_default()
}

/// 第一列等于 key 的那一行（月统计里找「全部」等）。
fn row_starting(range: &Range<Data>, key: &str) -> Option<u32> {
    (0..range.end().map(|e| e.0 + 1).unwrap_or(0)).find(|row| cell(range, *row, 0) == key)
}

#[test]
fn 汇总包内容_统计异常矩阵关键格与页面同源_文件名带点检月与版本() {
    let fx = fixture();
    let (device_id, _) = seed_record(&fx, "uuid-monthly-content-1", true);
    let now = after_seal();
    let month = business_month();
    let (filename, version) = generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).expect("生成").expect("出了 v1");
    assert_eq!((filename.as_str(), version), ("点检月汇总_2026-01（1221-0120）.xlsx", 1), "文件名带点检月与版本（封账版不带后缀）");
    let mut book = open_book(&fx, &filename);
    let names = book.sheet_names();
    assert_eq!(&names[..2], ["月统计", "异常事件清单"], "封账版没有期后调整说明页：{names:?}");
    // 月统计：合计行的数字 = ledger::tally_period 直接算（日/周/月报与只读 API 同一个统计函数）
    let devices = crate::devices::all_devices(&fx.connection).expect("设备");
    let tally = crate::ledger::tally_period(&fx.connection, devices, month.first_day, month.last_day, &now).expect("统计");
    let stats = book.worksheet_range("月统计").expect("月统计页");
    assert!(cell(&stats, 0, 0).contains(&month.label()), "标题写明点检月");
    let total = row_starting(&stats, "全部").expect("有合计行");
    assert_eq!(cell(&stats, total, 1), tally.overall.on_time.to_string(), "按时");
    assert_eq!(cell(&stats, total, 4), tally.overall.missing.to_string(), "漏检");
    assert_eq!(cell(&stats, total, 5), tally.overall.ferry_failed.to_string(), "摆渡失败待核");
    assert_eq!(cell(&stats, total, 9), tally.overall.on_time_rate_text(), "按时率");
    assert!(tally.overall.on_time >= 1 && tally.overall.missing >= 1, "业务月里既有按时也有漏检：{:?}", (tally.overall.on_time, tally.overall.missing));
    assert!((total..total + 80).any(|r| cell(&stats, r, 0).starts_with("101-01 ")), "有漏检的设备列进明细");
    // 异常事件清单：开在业务月里的异常事件
    let events = book.worksheet_range("异常事件清单").expect("异常清单页");
    assert_eq!(cell(&events, 0, 3), "异常项");
    let device = crate::devices::get_device(&fx.connection, device_id).expect("查").expect("有");
    assert_eq!(cell(&events, 1, 0), "101-01");
    assert_eq!(cell(&events, 1, 3), first_item_name(&fx, &device));
    // 矩阵：一台设备一页，版式与矩阵导出同一个函数；业务日早班第一项读固化判定为「✗」
    let matrix = crate::reporting::build_matrix(&fx.connection, &device, month, &now).expect("矩阵");
    let sheet_name = names.iter().find(|n| n.starts_with("101-01")).expect("101-01 有一页矩阵").clone();
    let page = book.worksheet_range(&sheet_name).expect("矩阵页");
    assert_eq!(cell(&page, 3, 1), "早", "每天三子列：早/中/晚");
    assert_eq!(cell(&page, 3, 3), "晚");
    assert_eq!(cell(&page, 4, 0), matrix.rows[0].item_name);
    let day_index = (business_day() - month.first_day).num_days() as u32;
    let column = 1 + day_index * 3; // 早班是三子列的第一列
    assert_eq!(cell(&page, 4, column), crate::reporting::MARK_ABNORMAL);
    assert_eq!(cell(&page, 4, column), matrix.rows[0].days[day_index as usize][0].text, "与矩阵页同源");
    assert_eq!(names.len(), 2 + crate::devices::all_devices(&fx.connection).expect("设备").len(), "每台设备一页");
}

#[test]
fn 封账判定只看时刻_未封账月不记期后调整() {
    let fx = fixture();
    let day = business_day();
    let seal = at(NaiveDate::from_ymd_opt(2026, 1, 21).expect("日期"), NaiveTime::from_hms_opt(6, 0, 0).expect("钟点"));
    assert_eq!(month_sealed_at(&business_month()), seal, "下一点检月首日 06:00 封账");
    assert!(!is_month_sealed(day, &(seal - Duration::seconds(1))));
    assert!(is_month_sealed(day, &seal));
    let message = monthly_package::ensure_month_open(day, &seal, "后台更正").expect_err("已封账");
    assert!(message.contains("不能后台更正") && message.contains("期后修订单"), "{message}");
    assert!(monthly_package::ensure_month_open(day, &(seal - Duration::seconds(1)), "后台更正").is_ok());
    assert!(!record_month_change(&fx.connection, day, "测试", "未封账", "测试", &(seal - Duration::minutes(1))).expect("登记"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments"), 0, "未封账什么都不做");
    assert!(record_month_change(&fx.connection, day, "测试", "已封账", "测试", &seal).expect("登记"));
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE month_label='2025-12-21 ~ 2026-01-20'"), 1);
}

#[test]
fn 摆渡晚到_已封账月记期后调整并标待出修订版() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-late-1", false);
    generate_monthly_package(&fx.config, &fx.connection, business_month(), "测试", &after_seal()).expect("生成").expect("v1");
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    // 封账后才到的点检记录（同一班第 2 版）：经摆渡导入同一入口，记期后调整、汇总包标 stale
    let device = fx.device("101-01");
    let mut late = submission(&fx, &device, "uuid-monthly-late-2", business_day(), Shift::Mid, shift_times(business_day(), Shift::Mid).starts_at, &[]);
    if let ei_core::contract::Record::Submission { data, .. } = &mut late {
        data.received_at = ei_core::calendar::moment_text(&(shift_times(business_day(), Shift::Mid).starts_at + Duration::minutes(5)));
    }
    ferry_in(&fx, &[late]);
    // 首条在出 v1 之前就到了（v1 数据已含，#24 起随 v1 记为计入 v1）；晚到的那条未计入，待出修订版
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后到达的点检记录' AND package_version=1"), 1, "首条计入 v1");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后到达的点检记录' AND package_version IS NULL"), 1, "晚到的一条");
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包待出修订版");
}

#[test]
fn 修订版_说明页只计入列出的调整_生成期间新到的保持未计入_写库在存盘之后() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-rev-1", false);
    let month = business_month();
    let now = after_seal();
    let (v1_name, _) = generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).expect("生成").expect("v1");
    assert!(record_month_change(&fx.connection, business_day(), "测试调整", "第一件事", "测试", &now).expect("登记"));
    let listed_before = fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version IS NULL");
    // 只读段：.part 已写好、库里还没有 v2 的任何登记，另一个连接此刻能拿到写锁（只读段不占写锁，#15）
    let prepared = prepare_package(&fx.config, &fx.connection, month, &now).expect("只读段");
    assert_eq!(prepared.version, 2);
    assert!(prepared.part_path.is_file(), "工作簿先落盘为 .part");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1, "存盘之前没有写库");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'"), 1);
    let other = crate::store::open_main(&fx.config).expect("另一个连接");
    other.execute_batch("BEGIN IMMEDIATE").expect("只读段期间写锁空闲");
    assert!(record_month_change(&other, business_day(), "生成期间新到", "第二件事", "测试", &now).expect("登记"));
    other.execute_batch("COMMIT").expect("提交");
    // 写库段：只把说明页列出的计入 v2；生成期间新到的保持未计入，stale 仍为 1
    let (v2_name, version) = commit_package(&fx.config, &fx.connection, prepared, "测试").expect("写库段").expect("v2");
    assert_eq!(version, 2);
    assert!(v2_name.ends_with("_修订版v2.xlsx"), "{v2_name}");
    assert!(monthly_package::monthly_dir(&fx.config).join(&v1_name).is_file(), "封账版文件保留不覆盖");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version=2"), listed_before);
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version IS NULL AND kind='生成期间新到'"), 1);
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "还有未计入的调整：仍待出修订版");
    let mut book = open_book(&fx, &v2_name);
    assert_eq!(book.sheet_names()[0], "期后调整说明", "修订版最前是期后调整说明页");
    let notes = book.worksheet_range("期后调整说明").expect("说明页");
    assert!(cell(&notes, 0, 0).starts_with("修订版 v2"));
    let kinds: Vec<String> = (2..2 + listed_before as u32).map(|r| cell(&notes, r, 1)).collect();
    assert!(kinds.contains(&"测试调整".to_string()) && !kinds.contains(&"生成期间新到".to_string()), "{kinds:?}");
    assert_eq!(cell(&notes, 2, 4), "v2", "首次计入版本");
    // 后台下一次检查出 v3，把剩下的计入，stale 归零
    let generated = ensure_previous_month_package(&fx.config, &fx.connection, &at(NaiveDate::from_ymd_opt(2026, 2, 1).expect("日期"), NaiveTime::MIN))
        .expect("检查");
    assert!(generated.is_some_and(|n| n.ends_with("_修订版v3.xlsx")));
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 3, "v1、v2、v3 都在");
    // 只追加：期后调整计入后不许再改、不许删；版本登记不许改删
    assert!(fx.connection.execute("UPDATE post_close_adjustments SET package_version=9", []).is_err());
    assert!(fx.connection.execute("DELETE FROM post_close_adjustments", []).is_err());
    assert!(fx.connection.execute("DELETE FROM monthly_package_files", []).is_err());
}

#[test]
fn 存盘失败不写库_不留残件() {
    let fx = fixture();
    let month = business_month();
    let now = after_seal();
    // 写库段改名失败（正式文件名的位置被目录占了）：不写库、.part 删掉
    let prepared = prepare_package(&fx.config, &fx.connection, month, &now).expect("只读段");
    let directory = monthly_package::monthly_dir(&fx.config);
    std::fs::create_dir_all(directory.join(&prepared.filename)).expect("占位目录");
    let part = prepared.part_path.clone();
    assert!(commit_package(&fx.config, &fx.connection, prepared, "测试").is_err());
    assert!(!part.exists(), ".part 残件当场删掉");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_packages") + fx.count("SELECT COUNT(*) FROM monthly_package_files"), 0, "一条都没登记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'"), 0);
    std::fs::remove_dir(directory.join(monthly_package::monthly_package_filename(&month, 1))).expect("清占位");
    // 只读段存盘失败（汇总包目录位置是个文件）：同样不写库
    std::fs::remove_dir_all(&directory).expect("清目录");
    std::fs::write(&directory, b"not a directory").expect("占位文件");
    assert!(generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).is_err());
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 0);
}

#[test]
fn 自动生成_21日6点前不出_6点后出封账版v1_停机后开机补出仍是v1_不重复出() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-auto-1", false);
    let seal_day = NaiveDate::from_ymd_opt(2026, 1, 21).expect("日期");
    let before = at(seal_day, NaiveTime::from_hms_opt(5, 59, 0).expect("钟点"));
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &before).expect("检查"), None, "封账时刻前不出");
    // 收件箱里还有没导入的包：先等导入完（摆渡宽限以数据导入完成为准）
    let payload = serde_json::json!({ "records": [] });
    let (_, pending, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &pending, &data).expect("写收件箱");
    let sealed = at(seal_day, NaiveTime::from_hms_opt(6, 0, 0).expect("钟点"));
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &sealed).expect("检查"), None, "有待导入的包时不出");
    std::fs::remove_file(fx.config.ferry_inbox.join(&pending)).expect("移走");
    // 停机错过 21 日：开机后（2 月 3 日）第一次检查补出，仍是封账版 v1，生成人记「系统自动（21日封账）」
    let restarted = at(NaiveDate::from_ymd_opt(2026, 2, 3).expect("日期"), NaiveTime::from_hms_opt(10, 0, 0).expect("钟点"));
    let generated = ensure_previous_month_package(&fx.config, &fx.connection, &restarted).expect("检查").expect("补出");
    assert_eq!(generated, "点检月汇总_2026-01（1221-0120）.xlsx");
    let (version, by): (i64, String) =
        fx.connection.query_row("SELECT version, generated_by FROM monthly_packages", [], |r| Ok((r.get(0)?, r.get(1)?))).expect("登记");
    assert_eq!((version, by.as_str()), (1, ACTOR_AUTO_SEAL));
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &restarted).expect("再查"), None, "没有期后调整不重复出");
}

#[test]
fn 同月并发生成_后提交的一方判重放弃_不出重复版本() {
    let fx = fixture();
    let month = business_month();
    let now = after_seal();
    let other = crate::store::open_main(&fx.config).expect("另一个连接（如网页进程）");
    let first = prepare_package(&fx.config, &fx.connection, month, &now).expect("后台只读段");
    let second = prepare_package(&fx.config, &other, month, &now).expect("网页只读段");
    assert_eq!((first.version, second.version), (1, 1));
    let second_part = second.part_path.clone();
    assert!(commit_package(&fx.config, &fx.connection, first, ACTOR_AUTO_SEAL).expect("写库").is_some());
    assert!(commit_package(&fx.config, &other, second, "网页").expect("写库").is_none(), "判重放弃");
    assert!(!second_part.exists(), "放弃的一方删掉自己的文件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1);
    let files = std::fs::read_dir(monthly_package::monthly_dir(&fx.config)).expect("目录").count();
    assert_eq!(files, 1, "目录里只有一个正式文件");
}

#[test]
fn 期后修订单_仅已封账月_原因必填_生成修订版本并记期后调整_留痕只追加() {
    let fx = fixture();
    let (device_id, record_id) = seed_record(&fx, "uuid-monthly-revise-1", true);
    let now = after_seal();
    generate_monthly_package(&fx.config, &fx.connection, business_month(), "测试", &now).expect("生成").expect("v1");
    let first_item: i64 = fx
        .connection
        .query_row("SELECT item_id FROM submission_items WHERE submission_id=? ORDER BY id LIMIT 1", [record_id], |r| r.get(0))
        .expect("第一项");
    let mut wanted = HashMap::new();
    wanted.insert(first_item, WantedItem { status: Status::Normal, value: String::new(), note: "误判".into() });
    // 封账前（封账时刻前一分钟）不许走修订单
    let early = month_sealed_at(&business_month()) - Duration::minutes(1);
    match monthly_package::submit_post_close_revision(&fx.connection, record_id, &wanted, "核实", "测试", &early) {
        Err(RevisionError::Refused(text)) => assert!(text.contains("还没封账"), "{text}"),
        other => panic!("应拒绝：{other:?}"),
    }
    match monthly_package::submit_post_close_revision(&fx.connection, record_id, &wanted, "  ", "测试", &now) {
        Err(RevisionError::Refused(text)) => assert!(text.contains("原因"), "{text}"),
        other => panic!("原因必填：{other:?}"),
    }
    let revision = monthly_package::submit_post_close_revision(&fx.connection, record_id, &wanted, "经班组长核实为误判", "测试修订人", &now).expect("修订");
    let (new_id, changes): (i64, String) = fx
        .connection
        .query_row("SELECT revised_submission_id, changes FROM post_close_revisions WHERE id=?", [revision], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("修订单");
    assert!(changes.contains("异常 → 正常（误判）"), "{changes}");
    let (version, state, source): (i64, String, String) =
        fx.connection.query_row("SELECT version, record_state, source FROM submissions WHERE id=?", [new_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).expect("新版本");
    assert_eq!((version, state.as_str(), source.as_str()), (2, "current", monthly_package::SOURCE_POST_CLOSE_REVISION));
    let old_state: String = fx.connection.query_row("SELECT record_state FROM submissions WHERE id=?", [record_id], |r| r.get(0)).expect("旧版");
    assert_eq!(old_state, "superseded", "旧版本保留");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='期后修订单' AND detail LIKE '%经班组长核实为误判%'"), 1);
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包待出修订版");
    assert!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE submission_id={new_id} AND detail LIKE '期后修订把%'")) == 1, "异常改回正常：本班复核状态重置");
    assert_eq!(
        fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={device_id} AND item_id={first_item} AND state='open'")),
        0,
        "异常事件链按修订重算"
    );
    // 以被取代的旧版为底不许再修；没有改动不出版本
    assert!(matches!(monthly_package::submit_post_close_revision(&fx.connection, record_id, &wanted, "再改", "测试", &now), Err(RevisionError::Refused(_))));
    assert!(matches!(monthly_package::submit_post_close_revision(&fx.connection, new_id, &wanted, "没改动", "测试", &now), Err(RevisionError::Refused(_))));
    assert!(fx.connection.execute("UPDATE post_close_revisions SET reason='改'", []).is_err(), "修订单只追加");
    assert!(fx.connection.execute("DELETE FROM post_close_revisions", []).is_err());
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
    assert!(body.contains("已生成 点检月汇总_2026-01（1221-0120）.xlsx（v1）"), "{}", body.chars().take(600).collect::<String>());
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&format!("date={}&csrf_token={cookie}", business_day())), Some(cookie));
    assert!(body.contains("已是最新版 v1"), "没有新的期后调整不重复出");
    // 下载：先记导出审计再交文件
    let before = fx.count("SELECT COUNT(*) FROM export_audit WHERE kind='点检月汇总包下载'");
    let (status, file) = pg_visit(&fx, Some("dept_lead"), "GET", "/monthly/download/2026-01?version=1", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(file.starts_with("PK"), "xlsx 文件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM export_audit WHERE kind='点检月汇总包下载' AND filename='点检月汇总_2026-01（1221-0120）.xlsx'"), before + 1);
    assert_eq!(pg_visit(&fx, Some("dept_lead"), "GET", "/monthly/download/2026-01?version=7", None, None).0, StatusCode::NOT_FOUND);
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

#[test]
fn 备份包含汇总包目录_恢复回到备份点() {
    let fx = fixture();
    let month = business_month();
    let now = after_seal();
    let (v1, _) = generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).expect("生成").expect("v1");
    let point = crate::backup::create_backup(&fx.config, crate::backup::TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(point.ok, "{}", point.summary);
    let location = crate::tests::backup_location(&fx);
    let entries = crate::backup::read_tree_entries(&crate::backup::snapshot_dir(&location, &point.backup_id)).expect("文件清单");
    assert!(entries.iter().any(|e| e.tree == "monthly" && e.path == v1), "汇总包进了备份：{entries:?}");
    // 备份点之后出了 v2；恢复回到备份点：主库登记与汇总包目录一起回去（目录镜像恢复）
    record_month_change(&fx.connection, business_day(), "测试调整", "备份后", "测试", &now).expect("登记");
    let (v2, _) = generate_monthly_package(&fx.config, &fx.connection, month, "测试", &now).expect("生成").expect("v2");
    let outcome = crate::restore::restore_backup(&fx.config, &point.backup_id, "测试管理员", None).expect("恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    let directory = monthly_package::monthly_dir(&fx.config);
    assert!(directory.join(&v1).is_file() && !directory.join(&v2).exists());
    let connection = crate::store::open_main(&fx.config).expect("库");
    let version: i64 = connection.query_row("SELECT version FROM monthly_packages", [], |r| r.get(0)).expect("登记");
    assert_eq!(version, 1);
}

// ---------------------------------------------------------------------------------------------
// #24：封账版等摆渡数据到齐；封账后才冻结的漏检出修订版
// ---------------------------------------------------------------------------------------------

/// 采集端心跳（与摆渡导入同一入口 ferry_link::record_heartbeat）：水位线报到 watermark。
fn heartbeat(fx: &Fixture, watermark: &FactoryTime) {
    let payload = serde_json::json!({
        "sent_at": ei_core::calendar::moment_text(watermark),
        "watermark": ei_core::calendar::moment_text(watermark),
        "unpacked_records": 0,
    });
    crate::ferry_link::record_heartbeat(&fx.connection, &payload).expect("记心跳");
}

/// 业务月最后一天（2026-01-20）的某个钟点。
fn last_day_at(hour: u32, minute: u32) -> FactoryTime {
    at(business_month().last_day, NaiveTime::from_hms_opt(hour, minute, 0).expect("钟点"))
}

/// 2026-01-21（封账日）的某个钟点。
fn seal_day_at(hour: u32, minute: u32) -> FactoryTime {
    at(business_month().last_day + Duration::days(1), NaiveTime::from_hms_opt(hour, minute, 0).expect("钟点"))
}

fn waiting_reason(fx: &Fixture, now: &FactoryTime) -> String {
    match monthly_package::month_settlement(&fx.config, &fx.connection, &business_month(), now).expect("检查") {
        monthly_package::Settlement::Waiting(reason) => reason,
        monthly_package::Settlement::Ready => panic!("应在等"),
    }
}

#[test]
fn 封账时刻有待摆渡确认班次不出v1_水位线到齐且漏检冻结追上后出v1_说明页写明到齐() {
    let fx = fixture();
    let (device_id, _) = seed_record(&fx, "uuid-monthly-ferry-1", false);
    let month = business_month();
    let last_freeze = monthly_package::month_last_freeze_at(&month);
    assert_eq!(last_freeze, seal_day_at(2, 0), "最后一班 = 20 日中班 24:00 下班 + 2 小时迟交护栏");
    // 人工摆渡：最后一次摆渡停在 20 日 20:00，20 日晚上的班次还在「待摆渡确认」
    heartbeat(&fx, &last_day_at(20, 0));
    assert!(crate::ledger::freeze_missed_shifts(&fx.connection, &seal_day_at(3, 0)).expect("冻结") > 0, "水位线之前的漏检照常冻结");
    let devices = crate::devices::all_devices(&fx.connection).expect("设备");
    let device = devices.iter().find(|d| d.id == device_id).expect("101-01").clone();
    let ledger = crate::ledger::ShiftLedger::load(&fx.connection, vec![device.clone()], month.last_day, month.last_day).expect("账");
    assert_eq!(ledger.state(&device, month.last_day, Shift::Mid, &seal_day_at(6, 0)), crate::ledger::ShiftState::AwaitingFerry);
    // 21 日 06:00 封账：收件箱是空的，但水位线没到最后一班的冻结时点 → 不出 v1（记录照样锁定）
    let sealed = seal_day_at(6, 0);
    assert!(is_month_sealed(month.last_day, &sealed));
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &sealed).expect("检查"), None, "摆渡没到齐不出封账版");
    let reason = waiting_reason(&fx, &sealed);
    assert!(reason.contains("水位线 01-20 20:00") && reason.contains("01-21 02:00"), "{reason}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_packages"), 0);
    // 下一趟摆渡到了（水位线过了 02:00）：判定引擎此刻判这几班漏检，但冻结还没跑——仍等，免得 v1 数过的漏检之后再冻结又出一版
    heartbeat(&fx, &seal_day_at(5, 30));
    let after_ferry = seal_day_at(6, 30);
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &after_ferry).expect("检查"), None);
    assert!(waiting_reason(&fx, &after_ferry).contains("还没冻结结论"));
    // 定时线程冻结追上：这几班是封账后才冻结的，记期后调整（此时还没有汇总包，出 v1 时一并计入 v1）
    let frozen = crate::ledger::freeze_missed_shifts(&fx.connection, &after_ferry).expect("冻结");
    assert!(frozen >= 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), frozen as i64, "逐班一条");
    let generated = ensure_previous_month_package(&fx.config, &fx.connection, &seal_day_at(6, 40)).expect("检查").expect("出 v1");
    assert_eq!(generated, "点检月汇总_2026-01（1221-0120）.xlsx");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version IS NULL"), 0, "出 v1 前到的调整都计入 v1");
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0, "不会紧接着再出修订版");
    // v1 的漏检数含最后一天的漏检（不再因待摆渡确认少算），月统计页写明摆渡数据已到齐
    let tally = crate::ledger::tally_period(&fx.connection, devices, month.first_day, month.last_day, &seal_day_at(6, 40)).expect("统计");
    let ledger = crate::ledger::ShiftLedger::load(&fx.connection, vec![device.clone()], month.last_day, month.last_day).expect("账");
    assert_eq!(ledger.state(&device, month.last_day, Shift::Mid, &seal_day_at(6, 40)), crate::ledger::ShiftState::Missing, "最后一班已有结论");
    assert!(tally.by_device.get(&device_id).expect("101-01").details.iter().any(|d| d.biz_date == "2026-01-20" && d.state == "missing"));
    let mut book = open_book(&fx, &generated);
    let stats = book.worksheet_range("月统计").expect("月统计页");
    assert!(cell(&stats, 2, 0).starts_with("摆渡数据已到齐") && cell(&stats, 2, 0).contains("2026-01-21 02:00"), "{}", cell(&stats, 2, 0));
    let total = row_starting(&stats, "全部").expect("合计行");
    assert_eq!(cell(&stats, total, 4), tally.overall.missing.to_string());
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &seal_day_at(7, 0)).expect("再查"), None, "不重复出");
}

#[test]
fn 封账后才冻结的漏检_记期后调整_出修订版并在说明页列出() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-ferry-2", false);
    let month = business_month();
    heartbeat(&fx, &last_day_at(20, 0));
    crate::ledger::freeze_missed_shifts(&fx.connection, &seal_day_at(3, 0)).expect("冻结");
    // 封账版在 20 日晚班次还待摆渡确认时就出了（如 #24 之前的版本、或手动强出），之后数据到齐才冻结出漏检
    let (v1, _) = generate_monthly_package(&fx.config, &fx.connection, month, ACTOR_AUTO_SEAL, &seal_day_at(6, 0)).expect("生成").expect("v1");
    let v1_stats = open_book(&fx, &v1).worksheet_range("月统计").expect("月统计页");
    assert!(cell(&v1_stats, 2, 0).starts_with("注意：出本版时摆渡数据尚未到齐"), "{}", cell(&v1_stats, 2, 0));
    let v1_missing = cell(&v1_stats, row_starting(&v1_stats, "全部").expect("合计"), 4);
    heartbeat(&fx, &seal_day_at(9, 0));
    let later = seal_day_at(10, 0);
    let frozen = crate::ledger::freeze_missed_shifts(&fx.connection, &later).expect("冻结");
    assert!(frozen >= 1, "最后一天晚上的班次判出漏检");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检' AND package_version IS NULL"), frozen as i64);
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包标为待出修订版");
    // 冻结与期后调整同一个事务：再冻一轮不重复记
    assert_eq!(crate::ledger::freeze_missed_shifts(&fx.connection, &later).expect("再冻"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), frozen as i64);
    // 后台下一次检查出修订版 v2：说明页逐条列出，月统计漏检数变多，v1 文件保留
    let v2 = ensure_previous_month_package(&fx.config, &fx.connection, &seal_day_at(10, 10)).expect("检查").expect("出 v2");
    assert!(v2.ends_with("_修订版v2.xlsx"), "{v2}");
    assert!(monthly_package::monthly_dir(&fx.config).join(&v1).is_file(), "封账版保留");
    let mut book = open_book(&fx, &v2);
    let notes = book.worksheet_range("期后调整说明").expect("说明页");
    let kinds: Vec<String> = (2..2 + frozen as u32).map(|r| cell(&notes, r, 1)).collect();
    assert!(kinds.iter().all(|k| k == "封账后判出的漏检"), "{kinds:?}");
    assert!(cell(&notes, 2, 2).starts_with("101-01 ") && cell(&notes, 2, 2).contains("2026-01-20"), "{}", cell(&notes, 2, 2));
    let stats = book.worksheet_range("月统计").expect("月统计页");
    let v2_missing = cell(&stats, row_starting(&stats, "全部").expect("合计"), 4);
    assert_eq!(v2_missing.parse::<i64>().expect("数") - v1_missing.parse::<i64>().expect("数"), frozen as i64, "修订版补上封账后判出的漏检");
    assert!(cell(&stats, 2, 0).starts_with("摆渡数据已到齐"));
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    // 未封账月的冻结不记期后调整（封账前出包自然包含）
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE month_label<>'2025-12-21 ~ 2026-01-20'"), 0);
}

#[test]
fn 从没收到过心跳_维持原口径_冻结追上即出v1并写明无法凭水位线确认() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-ferry-3", false);
    let sealed = seal_day_at(6, 0);
    // 没有水位线可看：只等收件箱导入完与冻结追上（冻结每 10 秒一轮，正常 02:00 后就冻完了）
    assert!(waiting_reason(&fx, &sealed).contains("还没冻结结论"));
    crate::ledger::freeze_missed_shifts(&fx.connection, &seal_day_at(2, 30)).expect("冻结");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), 0, "封账前冻结不记期后调整");
    let generated = ensure_previous_month_package(&fx.config, &fx.connection, &sealed).expect("检查").expect("出 v1");
    let stats = open_book(&fx, &generated).worksheet_range("月统计").expect("月统计页");
    assert!(cell(&stats, 2, 0).contains("从没收到过采集端心跳"), "{}", cell(&stats, 2, 0));
}

#[test]
fn 本月里中断过且还没补判的摆渡链路_封账版等补判做完() {
    let fx = fixture();
    seed_record(&fx, "uuid-monthly-ferry-4", false);
    heartbeat(&fx, &seal_day_at(5, 0));
    crate::ledger::freeze_missed_shifts(&fx.connection, &seal_day_at(5, 10)).expect("冻结");
    // 15 日断流、已恢复但积压还没导入完（补判没做）
    fx.connection
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES (?,?,?)",
            rusqlite::params![
                ei_core::calendar::moment_text(&at(NaiveDate::from_ymd_opt(2026, 1, 15).expect("日期"), NaiveTime::MIN)),
                ei_core::calendar::moment_text(&at(NaiveDate::from_ymd_opt(2026, 1, 15).expect("日期"), NaiveTime::from_hms_opt(1, 0, 0).expect("钟点"))),
                ei_core::calendar::moment_text(&seal_day_at(4, 0)),
            ],
        )
        .expect("断流记录");
    let sealed = seal_day_at(6, 0);
    assert!(waiting_reason(&fx, &sealed).contains("恢复后的漏检补判还没做完"));
    assert_eq!(ensure_previous_month_package(&fx.config, &fx.connection, &sealed).expect("检查"), None);
    fx.connection.execute("UPDATE ferry_link_outages SET rejudged_at=?", [ei_core::calendar::moment_text(&sealed)]).expect("补判完");
    assert!(ensure_previous_month_package(&fx.config, &fx.connection, &seal_day_at(6, 10)).expect("检查").is_some());
}

#[test]
fn 页面_上一点检月封账版等摆渡时显示在等什么_手动补出也不出() {
    let Some(fx) = pg_fixture() else { return };
    let cookie = "abcdefabcdefabcdef";
    let previous = monthly_package::previous_inspection_month(ei_core::calendar::factory_now().date_naive());
    // 水位线停在上一点检月首日：最后一班的数据还没摆渡过来
    let watermark = ei_core::calendar::moment_text(&at(previous.first_day, NaiveTime::MIN));
    let payload = serde_json::json!({"sent_at": watermark, "watermark": watermark, "unpacked_records": 0});
    crate::pg::write_tx(&mut fx.client(), "记心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &payload)).expect("记心跳");
    let (status, page) = pg_visit(&fx, Some("dept_lead"), "GET", "/monthly", None, None);
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("封账版等摆渡数据到齐后自动生成") && page.contains("摆渡数据还没到齐"), "{}", page.chars().take(600).collect::<String>());
    let form = format!("date={}&csrf_token={cookie}", previous.last_day);
    let (_, body) = pg_visit(&fx, Some("dept_lead"), "POST", "/monthly", Some(&form), Some(cookie));
    assert!(body.contains("的封账版要等摆渡数据到齐才出"), "{}", body.chars().take(600).collect::<String>());
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 0, "没出包");
}
