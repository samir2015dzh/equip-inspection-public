//! 工单 #74①：点检月汇总包、封账与期后修订（业务规格 第 7、10 条，#4 第 2 条⑥、第 5 条，#15，#24）。
//!
//! 现行版原先只有「与旧版逐格一致」的对拍、并发用例和页面用例；这里直接断言：汇总包内容与页面同源、封账判定、
//! 自动出包时机、修订版只计入说明页列出的调整、存盘失败不写库不留残件、期后修订单、封账版等摆渡数据到齐、备份带上汇总包目录。
//! 业务日期取「去年同期」那个早已封账的点检月，跟着此刻走、不写死日历日期（做法同工单 #81①）。

use crate::corrections::CorrectionRefused;
use crate::devices::Device;
use crate::ledger::{self, ShiftState};
use crate::monthly_package::{self, ACTOR_AUTO_SEAL, Settlement, WantedItem, is_month_sealed, month_sealed_at, pg};
use crate::pg::write_tx;
use crate::tests_pgweb::{PgFixture, pg_first_item_name, pg_fixture, pg_submission};
use calamine::{Data, Range, Reader};
use chrono::{Datelike, Duration, Months, NaiveDate, NaiveTime};
use ei_core::calendar::{FactoryTime, InspectionMonth, Shift, at, factory_now, inspection_month_of, moment_text, shift_times};
use ei_core::item_rules::Status;
use std::collections::HashMap;

/// 业务月离此刻多少个点检月：要早已封账（至少隔一个完整点检月），又要晚于设备建档（见 [`DEVICE_BACKDATE_DAYS`]）。
const BUSINESS_MONTHS_BACK: u32 = 12;

/// 把样例设备建档时间往前推的天数（建档前已结束的班次不算应检）；远大于 12 个点检月。
const DEVICE_BACKDATE_DAYS: i64 = 800;

/// 月统计页合计行里各数字所在的列（从 0 数）。
const COLUMN_ON_TIME: u32 = 1;
const COLUMN_MISSING: u32 = 4;
const COLUMN_FERRY_FAILED: u32 = 5;
const COLUMN_ON_TIME_RATE: u32 = 9;
/// 月统计页第 3 行（从 0 数是 2）第一格：摆渡数据是否到齐的说明。
const FERRY_NOTE_CELL: (u32, u32) = (2, 0);
/// 期后调整说明页：前两行是标题与表头，调整从第 3 行起；各列含义。
const NOTES_FIRST_ROW: u32 = 2;
const NOTES_COLUMN_KIND: u32 = 1;
const NOTES_COLUMN_DETAIL: u32 = 2;
const NOTES_COLUMN_FIRST_VERSION: u32 = 4;

/// 业务月：此刻所在点检月往前数 [`BUSINESS_MONTHS_BACK`] 个点检月。整个测试进程只取一次此刻。
fn business_month() -> InspectionMonth {
    static MONTH: std::sync::OnceLock<InspectionMonth> = std::sync::OnceLock::new();
    *MONTH.get_or_init(|| {
        let this_month_last_day = inspection_month_of(factory_now().date_naive()).last_day;
        inspection_month_of(this_month_last_day.checked_sub_months(Months::new(BUSINESS_MONTHS_BACK)).expect("合法日期"))
    })
}

/// 业务日期：业务月截止月的 10 日。
fn business_day() -> NaiveDate {
    business_month().last_day.with_day(10).expect("每个月都有 10 日")
}

/// 封账版汇总包应有的文件名（按命名规则在测试里另写一遍）：点检月汇总_<截止月>（<首日>-<末日>）.xlsx。
fn sealed_package_name(month: &InspectionMonth) -> String {
    format!("点检月汇总_{}（{}-{}）.xlsx", month.last_day.format("%Y-%m"), month.first_day.format("%m%d"), month.last_day.format("%m%d"))
}

fn business_month_label() -> String {
    let month = business_month();
    format!("{} ~ {}", month.first_day.format("%Y-%m-%d"), month.last_day.format("%Y-%m-%d"))
}

/// 业务月末日之后第 `days` 天的某个钟点。
fn after_month_end(days: i64, hour: u32, minute: u32) -> FactoryTime {
    at(business_month().last_day + Duration::days(days), NaiveTime::from_hms_opt(hour, minute, 0).expect("钟点"))
}

/// 业务月末日（20 日）的某个钟点。
fn last_day_at(hour: u32, minute: u32) -> FactoryTime {
    after_month_end(0, hour, minute)
}

/// 封账日（21 日）的某个钟点。
fn seal_day_at(hour: u32, minute: u32) -> FactoryTime {
    after_month_end(1, hour, minute)
}

/// 封账后一小时。
fn after_seal() -> FactoryTime {
    month_sealed_at(&business_month()) + Duration::hours(1)
}

/// 给 101-01 在业务日早班导入一条记录（可让第一项异常），返回（设备编号, 记录编号）。
fn seed_record(fx: &PgFixture, uuid: &str, first_abnormal: bool) -> (i64, i64) {
    let device = fx.backdate(&fx.device("101-01"), DEVICE_BACKDATE_DAYS);
    let first = pg_first_item_name(fx, &device);
    let received = shift_times(business_day(), Shift::Early).starts_at + Duration::minutes(10);
    let abnormal: Vec<&str> = if first_abnormal { vec![first.as_str()] } else { Vec::new() };
    fx.import(&pg_submission(fx, &device, uuid, business_day(), Shift::Early, received, &abnormal));
    let id = fx.client().query_one("SELECT id FROM submissions WHERE submission_uuid=$1", &[&uuid]).expect("已入账").get(0);
    (device.id, id)
}

fn generate(fx: &PgFixture, actor: &str, now: &FactoryTime) -> (String, i64) {
    pg::generate_monthly_package(&fx.config, &mut fx.client(), business_month(), actor, now).expect("生成").expect("出了一版")
}

/// 后台定时检查「上一点检月的汇总包要不要出」。
fn check(fx: &PgFixture, now: &FactoryTime) -> Option<String> {
    pg::ensure_previous_month_package(&fx.config, &mut fx.client(), now).expect("检查")
}

fn record_change(fx: &PgFixture, kind: &str, detail: &str, now: &FactoryTime) -> bool {
    write_tx(&mut fx.client(), "登记期后调整", |tx| pg::record_month_change(tx, business_day(), kind, detail, "测试", now)).expect("登记")
}

fn freeze(fx: &PgFixture, now: &FactoryTime) -> usize {
    ledger::pg::freeze_missed_shifts(&mut fx.client(), now).expect("冻结")
}

/// 采集端心跳：摆渡水位线推进到 `watermark`。
fn heartbeat(fx: &PgFixture, watermark: &FactoryTime) {
    let payload = serde_json::json!({ "sent_at": moment_text(watermark), "watermark": moment_text(watermark), "unpacked_records": 0 });
    write_tx(&mut fx.client(), "记心跳", |tx| crate::ferry_link::pg::record_heartbeat(tx, &payload)).expect("记心跳");
}

/// 封账版此刻在等什么（不在等就让用例失败）。
fn waiting_reason(fx: &PgFixture, now: &FactoryTime) -> String {
    match pg::month_settlement(&fx.config, &mut fx.client(), &business_month(), now).expect("检查") {
        Settlement::Waiting(reason) => reason,
        Settlement::Ready => panic!("应在等"),
    }
}

fn open_book(fx: &PgFixture, filename: &str) -> calamine::Sheets<std::io::BufReader<std::fs::File>> {
    calamine::open_workbook_auto(monthly_package::monthly_dir(&fx.config).join(filename)).expect("能打开汇总包")
}

fn cell(range: &Range<Data>, row: u32, column: u32) -> String {
    range.get_value((row, column)).map(|d| d.to_string()).unwrap_or_default()
}

/// 第一格等于 `key` 的那一行。
fn row_starting(range: &Range<Data>, key: &str) -> Option<u32> {
    (0..range.end().map(|e| e.0 + 1).unwrap_or(0)).find(|row| cell(range, *row, 0) == key)
}

/// 月统计页合计行的漏检数。
fn total_missing(stats: &Range<Data>) -> String {
    cell(stats, row_starting(stats, "全部").expect("有合计行"), COLUMN_MISSING)
}

fn all_devices(fx: &PgFixture) -> Vec<Device> {
    crate::devices::pg::all_devices(&mut fx.client()).expect("设备")
}

/// 第 7 条：汇总包文件名带点检月（封账版不带版本后缀）；月统计、异常事件清单、逐台矩阵的关键格与页面用的统计函数同源。
#[test]
fn 汇总包内容_统计异常矩阵关键格与页面同源_文件名带点检月与版本() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let (device_id, _) = seed_record(&fx, "uuid-t74-monthly-content-1", true);
    let now = after_seal();
    let month = business_month();
    let (filename, version) = generate(&fx, "测试", &now);
    assert_eq!((filename.as_str(), version), (sealed_package_name(&month).as_str(), 1), "文件名带点检月（封账版不带后缀）");
    let mut book = open_book(&fx, &filename);
    let names = book.sheet_names();
    assert_eq!(&names[..2], ["月统计", "异常事件清单"], "封账版没有期后调整说明页：{names:?}");
    // 月统计：合计行的数字 = 统计函数直接算（日/周/月报与只读 API 同一个统计函数）
    let tally = ledger::pg::tally_period(&mut client, all_devices(&fx), month.first_day, month.last_day, &now).expect("统计");
    let stats = book.worksheet_range("月统计").expect("月统计页");
    assert!(cell(&stats, 0, 0).contains(&month.label()), "标题写明点检月");
    let total = row_starting(&stats, "全部").expect("有合计行");
    assert_eq!(cell(&stats, total, COLUMN_ON_TIME), tally.overall.on_time.to_string(), "按时");
    assert_eq!(cell(&stats, total, COLUMN_MISSING), tally.overall.missing.to_string(), "漏检");
    assert_eq!(cell(&stats, total, COLUMN_FERRY_FAILED), tally.overall.ferry_failed.to_string(), "摆渡失败待核");
    assert_eq!(cell(&stats, total, COLUMN_ON_TIME_RATE), tally.overall.on_time_rate_text(), "按时率");
    assert!(tally.overall.on_time >= 1 && tally.overall.missing >= 1, "业务月里既有按时也有漏检：{:?}", (tally.overall.on_time, tally.overall.missing));
    let rows_below_total = stats.end().map(|e| e.0 + 1).unwrap_or(0);
    assert!((total..rows_below_total).any(|r| cell(&stats, r, 0).starts_with("101-01 ")), "有漏检的设备列进明细");
    // 异常事件清单：开在业务月里的异常事件
    let events = book.worksheet_range("异常事件清单").expect("异常清单页");
    assert_eq!(cell(&events, 0, 3), "异常项");
    let device = crate::devices::pg::get_device(&mut client, device_id).expect("查").expect("有");
    assert_eq!(cell(&events, 1, 0), "101-01");
    assert_eq!(cell(&events, 1, 3), pg_first_item_name(&fx, &device));
    // 矩阵：一台设备一页，版式与矩阵页同一个函数；业务日早班第一项读固化判定为「✗」
    let month_ledger = ledger::pg::load(&mut client, vec![device.clone()], month.first_day, month.last_day).expect("台账");
    let matrix = crate::reporting::pg::build_matrix_from_ledger(&mut client, &month_ledger, &device, month, &now, &crate::pilot::ShiftView::everything()).expect("矩阵");
    let sheet_name = names.iter().find(|n| n.starts_with("101-01")).expect("101-01 有一页矩阵").clone();
    let page = book.worksheet_range(&sheet_name).expect("矩阵页");
    let (header_row, first_item_row) = (3, 4);
    assert_eq!(cell(&page, header_row, 1), "早", "每天三子列：早/中/晚");
    assert_eq!(cell(&page, header_row, 3), "晚");
    assert_eq!(cell(&page, first_item_row, 0), matrix.rows[0].item_name);
    let day_index = (business_day() - month.first_day).num_days() as u32;
    let sub_columns_per_day = 3;
    let early_column = 1 + day_index * sub_columns_per_day; // 早班是三子列的第一列
    assert_eq!(cell(&page, first_item_row, early_column), crate::reporting::MARK_ABNORMAL);
    assert_eq!(cell(&page, first_item_row, early_column), matrix.rows[0].days[day_index as usize][0].text, "与矩阵页同源");
    let sheets_before_matrix = 2;
    assert_eq!(names.len(), sheets_before_matrix + all_devices(&fx).len(), "每台设备一页");
}

/// 第 7 条：点检月在下一点检月首日 06:00 封账，只看时刻；封账后拒绝后台更正并指向期后修订单；
/// 未封账月的变动不记期后调整，已封账月的记一条。
#[test]
fn 封账判定只看时刻_未封账月不记期后调整() {
    let Some(fx) = pg_fixture() else { return };
    let on = business_day();
    let seal = after_month_end(1, 6, 0);
    let just_before = seal - Duration::seconds(1);
    assert_eq!(month_sealed_at(&business_month()), seal, "下一点检月首日 06:00 封账");
    assert!(!is_month_sealed(on, &just_before));
    assert!(is_month_sealed(on, &seal));
    let message = monthly_package::ensure_month_open(on, &seal, "后台更正").expect_err("已封账");
    assert!(message.contains("不能后台更正") && message.contains("期后修订单"), "{message}");
    assert!(monthly_package::ensure_month_open(on, &just_before, "后台更正").is_ok());
    assert!(!record_change(&fx, "测试", "未封账", &just_before));
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments"), 0, "未封账什么都不做");
    assert!(record_change(&fx, "测试", "已封账", &seal));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM post_close_adjustments WHERE month_label='{}'", business_month_label())), 1);
}

/// #4 第 5 条：封账后才摆渡到的点检记录照常入账，同时记一条期后调整、把该月汇总包标为「待出修订版」。
#[test]
fn 摆渡晚到_已封账月记期后调整并标待出修订版() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-late-1", false);
    generate(&fx, "测试", &after_seal());
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    // 封账后才到的点检记录（另一班）：经导入同一入口
    let device = fx.device("101-01");
    let received = shift_times(business_day(), Shift::Mid).starts_at + Duration::minutes(5);
    let outcome = fx.import(&pg_submission(&fx, &device, "uuid-t74-monthly-late-2", business_day(), Shift::Mid, received, &[]));
    assert!(matches!(outcome, crate::ferry_import::Outcome::Imported(..)), "晚到的记录照常入账：{outcome:?}");
    // 首条在出 v1 之前就到了（v1 数据已含，随 v1 记为计入 v1）；晚到的那条未计入，待出修订版
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后到达的点检记录' AND package_version=1"), 1, "首条计入 v1");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后到达的点检记录' AND package_version IS NULL"), 1, "晚到的一条");
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包待出修订版");
}

/// #15 与第 7 条：出包分「只读段」（读快照、生成工作簿、先落盘为 .part）和「写库段」；只读段不写库、不挡别人写；
/// 修订版只计入说明页实际列出的调整，生成期间新到的保持未计入、下一次检查再出一版；封账版文件保留不覆盖。
#[test]
fn 修订版_说明页只计入列出的调整_生成期间新到的保持未计入_写库在存盘之后() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-rev-1", false);
    let month = business_month();
    let now = after_seal();
    let (v1_name, _) = generate(&fx, "测试", &now);
    assert!(record_change(&fx, "测试调整", "第一件事", &now));
    let listed_before = fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version IS NULL");
    // 只读段：.part 已写好、库里还没有 v2 的任何登记；此刻别的连接照常能写
    let prepared = pg::prepare_package(&fx.config, &mut fx.client(), month, &now).expect("只读段");
    assert_eq!(prepared.version, 2);
    assert!(prepared.part_path.is_file(), "工作簿先落盘为 .part");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1, "存盘之前没有写库");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'"), 1);
    assert!(record_change(&fx, "生成期间新到", "第二件事", &now), "只读段期间别人照常能写");
    // 写库段：只把说明页列出的计入 v2
    let (v2_name, version) = pg::commit_package(&fx.config, &mut fx.client(), prepared, "测试").expect("写库段").expect("v2");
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
    let kinds: Vec<String> = (NOTES_FIRST_ROW..NOTES_FIRST_ROW + listed_before as u32).map(|r| cell(&notes, r, NOTES_COLUMN_KIND)).collect();
    assert!(kinds.contains(&"测试调整".to_string()) && !kinds.contains(&"生成期间新到".to_string()), "{kinds:?}");
    assert_eq!(cell(&notes, NOTES_FIRST_ROW, NOTES_COLUMN_FIRST_VERSION), "v2", "首次计入版本");
    // 后台下一次检查出 v3，把剩下的计入，不再待出
    let generated = check(&fx, &after_month_end(12, 0, 0));
    assert!(generated.is_some_and(|n| n.ends_with("_修订版v3.xlsx")));
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 3, "v1、v2、v3 都在");
    // 期后调整计入某一版之后不许再改
    fx.client().execute("UPDATE post_close_adjustments SET package_version=9", &[]).expect_err("计入版本只许补写一次");
}

/// #15 与第 7 条：汇总包先存盘、后写库——只读段存盘失败（工作簿落不了盘）时库里一条都不登记、不留痕，也不留 .part 残件。
#[test]
fn 存盘失败不写库_不留残件() {
    let Some(fx) = pg_fixture() else { return };
    let month = business_month();
    let now = after_seal();
    // 汇总包目录的位置被一个文件占了：工作簿落不了盘
    let directory = monthly_package::monthly_dir(&fx.config);
    if directory.exists() {
        std::fs::remove_dir_all(&directory).expect("清目录");
    }
    std::fs::create_dir_all(directory.parent().expect("上级目录")).expect("上级目录");
    std::fs::write(&directory, b"not a directory").expect("占位文件");
    assert!(pg::generate_monthly_package(&fx.config, &mut fx.client(), month, "测试", &now).is_err());
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_packages") + fx.count("SELECT COUNT(*) FROM monthly_package_files"), 0, "一条都没登记");
    assert_eq!(fx.count("SELECT COUNT(*) FROM audit_log WHERE action='生成点检月汇总包'"), 0);
    // 占位挪走之后照常出包，目录里只有正式文件，没有残件
    std::fs::remove_file(&directory).expect("挪走占位");
    let (filename, version) = generate(&fx, "测试", &now);
    assert_eq!((filename.as_str(), version), (sealed_package_name(&month).as_str(), 1));
    let files: Vec<String> = std::fs::read_dir(&directory).expect("目录").map(|e| e.expect("项").file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(files, vec![filename], "目录里只有正式文件");
}

/// #15 的现行版做法（`monthly_package::pg` 模块说明）：写库段先提交登记、之后才把 .part 改名为正式文件。
/// 改名这一步失败时：报错写明临时文件在哪，已生成的工作簿原样留在临时名（不丢），库里这一版已经登记。
///
/// 注意这与旧 SQLite 版不同——旧版是先改名后提交，改名失败则不写库并删掉 .part。差异已写进工单 #74 的报告请项目方定夺；
/// 这里按现行版写明的做法守住「文件不丢、报错指得到它」，口径若改，这条用例随之改。
#[test]
fn 写库段改名失败_现行版已登记_临时文件留着_报错写明位置() {
    let Some(fx) = pg_fixture() else { return };
    let month = business_month();
    let prepared = pg::prepare_package(&fx.config, &mut fx.client(), month, &after_seal()).expect("只读段");
    // 正式文件名的位置被一个目录占了：改名必然失败
    std::fs::create_dir_all(monthly_package::monthly_dir(&fx.config).join(&prepared.filename)).expect("占位目录");
    let part = prepared.part_path.clone();
    let error = pg::commit_package(&fx.config, &mut fx.client(), prepared, "测试").expect_err("改名失败要报错");
    let text = format!("{error:#}");
    assert!(text.contains("已登记") && text.contains(&part.display().to_string()), "报错写明已登记与临时文件位置：{text}");
    assert!(part.is_file(), "已生成的工作簿留在临时名，不丢");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files WHERE version=1"), 1, "这一版已登记");
}

/// 第 7 条：封账时刻（21 日 06:00）之前不出；收件箱里还有没导入的包先等导入完；
/// 停机错过 21 日，开机后第一次检查补出，仍是封账版 v1、生成人记系统自动；没有期后调整不重复出。
#[test]
fn 自动生成_21日6点前不出_6点后出封账版v1_停机后开机补出仍是v1_不重复出() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-auto-1", false);
    // 先让漏检冻结追上（生产里末日最后一班 21 日 02:00 就冻结完了）：这样 05:59 还不出，靠的只能是「没到封账时刻」这一条，
    // 而不是碰巧还有班次没冻结
    freeze(&fx, &seal_day_at(5, 59));
    assert_eq!(check(&fx, &seal_day_at(5, 59)), None, "封账时刻前不出");
    // 收件箱里还有没导入的包：先等导入完
    let payload = serde_json::json!({ "records": [] });
    let (_, pending, data) = ei_core::ferry_package::build_package(ei_core::ferry_package::Kind::Batch, &payload, &fx.config.passphrase, chrono::Utc::now());
    ei_core::ferry_package::write_atomically(&fx.config.ferry_inbox, &pending, &data).expect("写收件箱");
    assert_eq!(check(&fx, &seal_day_at(6, 0)), None, "有待导入的包时不出");
    std::fs::remove_file(fx.config.ferry_inbox.join(&pending)).expect("移走");
    // 停机错过 21 日：业务月末日之后第 14 天开机
    let restarted = after_month_end(14, 10, 0);
    assert_eq!(check(&fx, &restarted), Some(sealed_package_name(&business_month())));
    let row = fx.client().query_one("SELECT version, generated_by FROM monthly_packages", &[]).expect("登记");
    let (version, by): (i64, String) = (row.get(0), row.get(1));
    assert_eq!((version, by.as_str()), (1, ACTOR_AUTO_SEAL));
    assert_eq!(check(&fx, &restarted), None, "没有期后调整不重复出");
}

/// #15：后台与网页同时给同一个月出包，各自的只读段都算出同一个版本号；后提交的一方判重放弃、删掉自己的文件，不出重复版本。
#[test]
fn 同月并发生成_后提交的一方判重放弃_不出重复版本() {
    let Some(fx) = pg_fixture() else { return };
    let month = business_month();
    let now = after_seal();
    let (mut background, mut web) = (fx.client(), fx.client());
    let first = pg::prepare_package(&fx.config, &mut background, month, &now).expect("后台只读段");
    let second = pg::prepare_package(&fx.config, &mut web, month, &now).expect("网页只读段");
    assert_eq!((first.version, second.version), (1, 1));
    let second_part = second.part_path.clone();
    assert!(pg::commit_package(&fx.config, &mut background, first, ACTOR_AUTO_SEAL).expect("写库").is_some());
    assert!(pg::commit_package(&fx.config, &mut web, second, "网页").expect("写库").is_none(), "判重放弃");
    assert!(!second_part.exists(), "放弃的一方删掉自己的文件");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1);
    let files = std::fs::read_dir(monthly_package::monthly_dir(&fx.config)).expect("目录").count();
    assert_eq!(files, 1, "目录里只有一个正式文件");
}

/// #4 第 2 条⑥：期后修订单只对已封账的点检月开放、原因必填；提交后生成新版本（来源「期后修订」）、旧版留在版本链上，
/// 记一条期后调整并把汇总包标为待出修订版；异常改回正常重置复核、事件链重算；只能以当前版为底，没改动不出版本。
#[test]
fn 期后修订单_仅已封账月_原因必填_生成修订版本并记期后调整_留痕只追加() {
    let Some(fx) = pg_fixture() else { return };
    let mut client = fx.client();
    let (device_id, record_id) = seed_record(&fx, "uuid-t74-monthly-revise-1", true);
    let now = after_seal();
    generate(&fx, "测试", &now);
    let first_item: i64 = client.query_one("SELECT item_id FROM submission_items WHERE submission_id=$1 ORDER BY id LIMIT 1", &[&record_id]).expect("第一项").get(0);
    let wanted = HashMap::from([(first_item, WantedItem { status: Status::Normal, value: String::new(), note: "误判".into() })]);
    let mut submit = |base: i64, reason: &str, at: &FactoryTime| pg::submit_post_close_revision(&mut client, base, &wanted, reason, "测试修订人", at);
    let refused = |result: anyhow::Result<i64>| result.expect_err("应拒绝").downcast::<CorrectionRefused>().expect("业务拒绝而非系统错误").0;
    // 封账前（封账时刻前一分钟）不许走修订单；原因必填
    let before_seal = month_sealed_at(&business_month()) - Duration::minutes(1);
    let text = refused(submit(record_id, "核实", &before_seal));
    assert!(text.contains("还没封账"), "{text}");
    let text = refused(submit(record_id, "  ", &now));
    assert!(text.contains("原因"), "{text}");
    let revision = submit(record_id, "经班组长核实为误判", &now).expect("修订");
    // 以被取代的旧版为底不许再修；没有改动不出版本
    refused(submit(record_id, "再改", &now));
    let row = fx.client().query_one("SELECT revised_submission_id, changes FROM post_close_revisions WHERE id=$1", &[&revision]).expect("修订单");
    let (new_id, changes): (i64, String) = (row.get(0), row.get(1));
    refused(submit(new_id, "没改动", &now));
    assert!(changes.contains("异常 → 正常（误判）"), "{changes}");
    let row = fx.client().query_one("SELECT version, record_state, source FROM submissions WHERE id=$1", &[&new_id]).expect("新版本");
    let (version, state, source): (i64, String, String) = (row.get(0), row.get(1), row.get(2));
    assert_eq!((version, state.as_str(), source.as_str()), (2, "current", monthly_package::SOURCE_POST_CLOSE_REVISION));
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM submissions WHERE id={record_id} AND record_state='superseded'")), 1, "旧版本保留");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_revisions"), 1, "被拒的几次都没留修订单");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='期后修订单' AND detail LIKE '%经班组长核实为误判%'"), 1);
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包待出修订版");
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM flags WHERE submission_id={new_id} AND detail LIKE '期后修订把%'")), 1, "异常改回正常：本班复核状态重置");
    assert_eq!(
        fx.count(&format!("SELECT COUNT(*) FROM abnormal_events WHERE device_id={device_id} AND item_id={first_item} AND state='open'")),
        0,
        "异常事件链按修订重算"
    );
}

/// 第 7 条：备份带上汇总包目录；恢复回到备份点时，库里的版本登记与目录里的文件一起回去（备份点之后出的修订版不留）。
#[test]
fn 备份包含汇总包目录_恢复回到备份点() {
    let Some(fx) = pg_fixture() else { return };
    let now = after_seal();
    let (v1, _) = generate(&fx, "测试", &now);
    let pg_config = fx.pg_config();
    let side = crate::main_side::PgMainSide { config: &fx.config, pg: &pg_config };
    let backup = crate::backup::pg::PgBackup { config: &fx.config, pg: &pg_config, side: &side };
    let point = backup.create_backup(crate::backup::TRIGGER_MANUAL, "测试", true, &[]).expect("备份");
    assert!(point.ok, "{}", point.summary);
    let location = crate::backup::default_backup_dir(&fx.config);
    let entries = crate::backup::read_tree_entries(&crate::backup::snapshot_dir(&location, &point.backup_id)).expect("文件清单");
    assert!(entries.iter().any(|e| e.tree == "monthly" && e.path == v1), "汇总包进了备份：{entries:?}");
    // 备份点之后出了 v2；恢复回到备份点
    record_change(&fx, "测试调整", "备份后", &now);
    let (v2, _) = generate(&fx, "测试", &now);
    let outcome = crate::restore::pg::restore_backup(&backup, &point.backup_id, "测试管理员", None).expect("恢复");
    assert!(outcome.ok, "{}", outcome.summary);
    let directory = monthly_package::monthly_dir(&fx.config);
    assert!(directory.join(&v1).is_file() && !directory.join(&v2).exists());
    assert_eq!(fx.count("SELECT version FROM monthly_packages"), 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_package_files"), 1);
}

/// #24：封账时刻摆渡水位线还没到最后一班的冻结时点（还有「待摆渡确认」的班次）就不出封账版；
/// 水位线到齐后还要等漏检冻结追上；封账后才冻结的漏检随 v1 一并计入，不会紧接着再出修订版；月统计页写明摆渡数据已到齐。
#[test]
fn 封账时刻有待摆渡确认班次不出v1_水位线到齐且漏检冻结追上后出v1_说明页写明到齐() {
    let Some(fx) = pg_fixture() else { return };
    let (device_id, _) = seed_record(&fx, "uuid-t74-monthly-ferry-1", false);
    let month = business_month();
    let last_freeze = monthly_package::month_last_freeze_at(&month);
    assert_eq!(last_freeze, seal_day_at(2, 0), "最后一班 = 20 日中班 24:00 下班 + 2 小时迟交护栏");
    // 人工摆渡：最后一次摆渡停在 20 日 20:00，20 日晚上的班次还在「待摆渡确认」
    heartbeat(&fx, &last_day_at(20, 0));
    assert!(freeze(&fx, &seal_day_at(3, 0)) > 0, "水位线之前的漏检照常冻结");
    let device = all_devices(&fx).into_iter().find(|d| d.id == device_id).expect("101-01");
    let last_shift_state = |now: &FactoryTime| ledger::pg::load(&mut fx.client(), vec![device.clone()], month.last_day, month.last_day).expect("账").state(&device, month.last_day, Shift::Mid, now);
    let sealed = seal_day_at(6, 0);
    assert_eq!(last_shift_state(&sealed), ShiftState::AwaitingFerry);
    // 21 日 06:00 封账：收件箱是空的，但水位线没到最后一班的冻结时点 → 不出 v1
    assert!(is_month_sealed(month.last_day, &sealed));
    assert_eq!(check(&fx, &sealed), None, "摆渡没到齐不出封账版");
    let reason = waiting_reason(&fx, &sealed);
    let (watermark_text, last_freeze_text) = (last_day_at(20, 0).format("%m-%d %H:%M"), last_freeze.format("%m-%d %H:%M"));
    assert!(reason.contains(&format!("水位线 {watermark_text}")) && reason.contains(&last_freeze_text.to_string()), "{reason}");
    assert_eq!(fx.count("SELECT COUNT(*) FROM monthly_packages"), 0);
    // 下一趟摆渡到了（水位线过了 02:00），但冻结还没跑——仍等，免得 v1 数过的漏检之后再冻结又出一版
    heartbeat(&fx, &seal_day_at(5, 30));
    let after_ferry = seal_day_at(6, 30);
    assert_eq!(check(&fx, &after_ferry), None);
    assert!(waiting_reason(&fx, &after_ferry).contains("还没冻结结论"));
    // 冻结追上：这几班是封账后才冻结的，逐班记期后调整（此时还没有汇总包，出 v1 时一并计入 v1）
    let frozen = freeze(&fx, &after_ferry);
    assert!(frozen >= 1);
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), frozen as i64, "逐班一条");
    let at_generation = seal_day_at(6, 40);
    assert_eq!(check(&fx, &at_generation), Some(sealed_package_name(&month)));
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE package_version IS NULL"), 0, "出 v1 前到的调整都计入 v1");
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0, "不会紧接着再出修订版");
    // v1 的漏检数含最后一天的漏检，月统计页写明摆渡数据已到齐
    let tally = ledger::pg::tally_period(&mut fx.client(), all_devices(&fx), month.first_day, month.last_day, &at_generation).expect("统计");
    assert_eq!(last_shift_state(&at_generation), ShiftState::Missing, "最后一班已有结论");
    assert!(tally.by_device.get(&device_id).expect("101-01").details.iter().any(|d| d.biz_date == month.last_day.to_string() && d.state == "missing"));
    let stats = open_book(&fx, &sealed_package_name(&month)).worksheet_range("月统计").expect("月统计页");
    let ferry_note = cell(&stats, FERRY_NOTE_CELL.0, FERRY_NOTE_CELL.1);
    let last_freeze_full_text = format!("{} 02:00", month.last_day + Duration::days(1));
    assert!(ferry_note.starts_with("摆渡数据已到齐") && ferry_note.contains(&last_freeze_full_text), "{ferry_note}");
    assert_eq!(total_missing(&stats), tally.overall.missing.to_string());
    assert_eq!(check(&fx, &seal_day_at(7, 0)), None, "不重复出");
}

/// #24：封账版出过之后才冻结出来的漏检，逐班记期后调整并标待出修订版（同一轮冻结不重复记）；
/// 下一次检查出修订版，说明页逐条列出，月统计漏检数相应变多，封账版文件保留；未封账月的冻结不记期后调整。
#[test]
fn 封账后才冻结的漏检_记期后调整_出修订版并在说明页列出() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-ferry-2", false);
    let month = business_month();
    heartbeat(&fx, &last_day_at(20, 0));
    freeze(&fx, &seal_day_at(3, 0));
    // 封账版在 20 日晚班次还待摆渡确认时就出了（如手动强出），之后数据到齐才冻结出漏检
    let (v1, _) = generate(&fx, ACTOR_AUTO_SEAL, &seal_day_at(6, 0));
    let v1_stats = open_book(&fx, &v1).worksheet_range("月统计").expect("月统计页");
    let v1_note = cell(&v1_stats, FERRY_NOTE_CELL.0, FERRY_NOTE_CELL.1);
    assert!(v1_note.starts_with("注意：出本版时摆渡数据尚未到齐"), "{v1_note}");
    let v1_missing = total_missing(&v1_stats);
    heartbeat(&fx, &seal_day_at(9, 0));
    let later = seal_day_at(10, 0);
    let frozen = freeze(&fx, &later);
    assert!(frozen >= 1, "最后一天晚上的班次判出漏检");
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检' AND package_version IS NULL"), frozen as i64);
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 1, "该月汇总包标为待出修订版");
    // 冻结与期后调整同一个事务：再冻一轮不重复记
    assert_eq!(freeze(&fx, &later), 0);
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), frozen as i64);
    // 后台下一次检查出修订版 v2
    let v2 = check(&fx, &seal_day_at(10, 10)).expect("出 v2");
    assert!(v2.ends_with("_修订版v2.xlsx"), "{v2}");
    assert!(monthly_package::monthly_dir(&fx.config).join(&v1).is_file(), "封账版保留");
    let mut book = open_book(&fx, &v2);
    let notes = book.worksheet_range("期后调整说明").expect("说明页");
    let kinds: Vec<String> = (NOTES_FIRST_ROW..NOTES_FIRST_ROW + frozen as u32).map(|r| cell(&notes, r, NOTES_COLUMN_KIND)).collect();
    assert!(kinds.iter().all(|k| k == "封账后判出的漏检"), "{kinds:?}");
    let first_detail = cell(&notes, NOTES_FIRST_ROW, NOTES_COLUMN_DETAIL);
    assert!(first_detail.starts_with("101-01 ") && first_detail.contains(&month.last_day.to_string()), "{first_detail}");
    let stats = book.worksheet_range("月统计").expect("月统计页");
    let missing_added = total_missing(&stats).parse::<i64>().expect("数") - v1_missing.parse::<i64>().expect("数");
    assert_eq!(missing_added, frozen as i64, "修订版补上封账后判出的漏检");
    assert!(cell(&stats, FERRY_NOTE_CELL.0, FERRY_NOTE_CELL.1).starts_with("摆渡数据已到齐"));
    assert_eq!(fx.count("SELECT stale FROM monthly_packages"), 0);
    assert_eq!(fx.count(&format!("SELECT COUNT(*) FROM post_close_adjustments WHERE month_label<>'{}'", business_month_label())), 0, "未封账月的冻结不记期后调整");
}

/// #24：从没收到过采集端心跳时没有水位线可看，只等收件箱导入完与漏检冻结追上；出的封账版写明「无法凭水位线确认」。
#[test]
fn 从没收到过心跳_维持原口径_冻结追上即出v1并写明无法凭水位线确认() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-ferry-3", false);
    let sealed = seal_day_at(6, 0);
    assert!(waiting_reason(&fx, &sealed).contains("还没冻结结论"));
    freeze(&fx, &seal_day_at(2, 30));
    assert_eq!(fx.count("SELECT COUNT(*) FROM post_close_adjustments WHERE kind='封账后判出的漏检'"), 0, "封账前冻结不记期后调整");
    let generated = check(&fx, &sealed).expect("出 v1");
    let stats = open_book(&fx, &generated).worksheet_range("月统计").expect("月统计页");
    let ferry_note = cell(&stats, FERRY_NOTE_CELL.0, FERRY_NOTE_CELL.1);
    assert!(ferry_note.contains("从没收到过采集端心跳"), "{ferry_note}");
}

/// #24：业务月里摆渡链路中断过、已恢复但断流后的漏检补判还没做完，封账版要等补判做完再出。
#[test]
fn 本月里中断过且还没补判的摆渡链路_封账版等补判做完() {
    let Some(fx) = pg_fixture() else { return };
    seed_record(&fx, "uuid-t74-monthly-ferry-4", false);
    heartbeat(&fx, &seal_day_at(5, 0));
    freeze(&fx, &seal_day_at(5, 10));
    // 业务月末日前 5 天断流、封账日 04:00 恢复，补判还没做
    let outage_day = business_month().last_day - Duration::days(5);
    let (down_since, detected_at) = (at(outage_day, NaiveTime::MIN), at(outage_day, NaiveTime::from_hms_opt(1, 0, 0).expect("钟点")));
    fx.client()
        .execute(
            "INSERT INTO ferry_link_outages(down_since, detected_at, recovered_at) VALUES ($1,$2,$3)",
            &[&moment_text(&down_since), &moment_text(&detected_at), &moment_text(&seal_day_at(4, 0))],
        )
        .expect("断流记录");
    let sealed = seal_day_at(6, 0);
    assert!(waiting_reason(&fx, &sealed).contains("恢复后的漏检补判还没做完"));
    assert_eq!(check(&fx, &sealed), None);
    fx.client().execute("UPDATE ferry_link_outages SET rejudged_at=$1", &[&moment_text(&sealed)]).expect("补判完");
    assert!(check(&fx, &seal_day_at(6, 10)).is_some());
}
